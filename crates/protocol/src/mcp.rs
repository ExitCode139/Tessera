//! MCP server：最小工具集（rmcp，设计文档 §4.4、§9.5）。
//!
//! 工具面（Phase 0 静态注册，渐进披露——风险 3）：
//! - `session.list`（只读）：列出可见 pane；
//! - `terminal.read_scrollback`（只读）：读取 pane scrollback——T2 起为
//!   **真实读取**（daemon ring buffer，经 [`crate::ipc`] ScrollbackSource）；
//!   响应透传 `truncated`（淘汰诚实标记：曾有字节被淘汰 OR range 超出可用）；
//!   源未配置/未知 pane → 工具级错误（诚实报告，不伪造内容）；
//! - `terminal.send_input`（**仅 `--allow-injection` 时注册**，§9.5）：
//!   经 [`crate::ipc`] → bridge 创建 pending 审批——**不直接注入**；resolve
//!   走 tess CLI（IPC `resolve_approval`），MCP 工具面无 resolve 入口。
//!
//! 全部工具调用写审计（P4：只读调用由 IPC 层写 [`crate::audit::ToolCallEntry`]；
//! 注入调用由 bridge 写 pending / 决策记录）。
//!
//! **schema 版本声明（§4.4）**：每个工具的 `inputSchema` 携带
//! `"version": 1`（[`SCHEMA_VERSION`]）——JSON Schema 扩展关键字，校验器
//! 忽略，客户端可据此做版本协商。
//!
//! **allow_injection 门控（§9.5）**：启动时经 IPC Hello 握手读取**守护进程**
//! 的 flag（而非代理自身的 flag——brief：注册以 daemon 启动参数为准），
//! `false` → 不注册 send_input（只读工具集）。IPC 层另有 defense in depth
//! （[`crate::ipc`] 拒绝未授权注入）。
//!
//! **传输**：[`run_mcp_server`] 走 stdio（`tessd mcp` 子命令）；
//! [`run_mcp_server_on`] 接受任意 AsyncRead/Write 对（测试经 duplex 流
//! 驱动真实 server）。守护进程身份：`ServerHandler` 要求 Send + Sync——
//! [`IpcClient`] 为 Clone + Send + Sync（内部 Mutex 串行化），满足。

use std::borrow::Cow;
use std::sync::Arc;

use rmcp::handler::server::router::{Router, tool::ToolRoute};
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, Implementation, JsonObject, ListResourcesResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{RmcpError, ServerHandler, serve_server};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::ipc::{
    ContextLayerDto, IPC_PROTOCOL_VERSION, IndexHitDto, IndexQueryKind, IpcClient, IpcError,
    IpcRequest, IpcResponse, ServerHello, ToolGroup,
};

/// 工具 schema 版本（§4.4）：`inputSchema.version` 声明值。
pub const SCHEMA_VERSION: u32 = 1;

/// 静态上下文 resource URI（D16 主通道）：AGENTS.md + 环境元数据。
/// agent 经 resource 订阅/读取拉取；`context.assemble{layer:static}` 工具
/// 为兼容拉取路径（同内容——协议层测试钉扎等价）。
pub const STATIC_CONTEXT_URI: &str = "tessera://context/static";

/// MCP server 运行错误。
#[derive(Debug)]
pub enum RunMcpError {
    /// IPC Hello 握手失败（守护进程不可达 / 协议版本不匹配）。
    Ipc(IpcError),
    /// rmcp server 生命周期错误（initialize / 传输 / 任务）。
    /// Box：`RmcpError` 较大（clippy::large_enum_variant / result_large_err）。
    Rmcp(Box<RmcpError>),
}

impl std::fmt::Display for RunMcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ipc(e) => write!(f, "ipc handshake failed: {e}"),
            Self::Rmcp(e) => write!(f, "mcp server error: {e}"),
        }
    }
}

impl std::error::Error for RunMcpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ipc(e) => Some(e),
            Self::Rmcp(e) => Some(e.as_ref()),
        }
    }
}

// ---------------------------------------------------------------------------
// server handler + 路由
// ---------------------------------------------------------------------------

/// MCP server handler：持有 IPC 客户端（全部工具调用经它到守护进程——
/// agent 永不直接持有 PTY 句柄，§3.3）+ 静态 resource 服务（D16 主通道）。
struct TesseraMcpHandler {
    ipc: IpcClient,
}

impl ServerHandler for TesseraMcpHandler {
    fn get_info(&self) -> ServerConfig {
        // T5：tools + resources（静态上下文 resource——D16 主通道）。
        let mut config = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        );
        // 身份：tessd-mcp（默认 from_build_env 会报 rmcp 自身——错误身份）。
        // Implementation 为 #[non_exhaustive]：经构造器 + builder 设置。
        config.server_info = Implementation::new("tessd-mcp", env!("CARGO_PKG_VERSION"))
            .with_description("Tessera MCP proxy — terminal sessions via the tessd daemon IPC");
        config
    }

    /// resource 列表（D16）：静态上下文 resource 唯一项。
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new(STATIC_CONTEXT_URI, "tessera-static-context")
                .with_title("Tessera static context")
                .with_description(
                    "AGENTS.md (nearest upward from the session cwd) + session environment metadata. Pull channel for the static context layer (D16); the context.assemble tool with layer=static returns identical content.",
                )
                .with_mime_type("text/plain"),
        ]))
    }

    /// resource 读取（D16 主通道）：`tessera://context/static` → IPC
    /// `ContextAssemble{layer:static}`（与 `context.assemble` 工具同源——
    /// 等价由协议层测试钉扎）。未知 URI → resource-not-found（不伪造内容）；
    /// 守护进程错误（源未配置等）→ internal_error 透传。
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != STATIC_CONTEXT_URI {
            return Err(ErrorData::resource_not_found(
                format!("unknown resource: {}", request.uri),
                None,
            ));
        }
        match self
            .ipc
            .request(IpcRequest::ContextAssemble {
                layer: ContextLayerDto::Static,
            })
            .await
        {
            Ok(IpcResponse::ContextAssembled { slice }) => {
                Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
                    ResourceContents::text(slice.text, STATIC_CONTEXT_URI),
                ])))
            }
            Ok(other) => Err(ErrorData::internal_error(
                format!("unexpected response: {other:?}"),
                None,
            )),
            Err(e) => Err(ErrorData::internal_error(
                format!("daemon IPC error: {e}"),
                None,
            )),
        }
    }
}

/// 工具级错误结果（isError = true；JSON-RPC 层面成功——MCP 惯例）。
fn tool_error(message: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message.into())])
}

/// 解析工具参数（缺失/类型不符 → 工具级错误）。
fn parse_tool_args<T: DeserializeOwned>(arguments: Option<JsonObject>) -> Result<T, String> {
    let value = arguments.map_or(Value::Null, Value::Object);
    serde_json::from_value(value).map_err(|e| format!("invalid arguments: {e}"))
}

/// `inputSchema` JSON 对象 → `Arc<JsonObject>`（schema 为静态常量，不可能
/// 非对象）。
fn schema_arc(obj: Value) -> Arc<JsonObject> {
    let Value::Object(map) = obj else {
        unreachable!("tool schemas are JSON objects")
    };
    Arc::new(map)
}

fn session_list_tool() -> Tool {
    Tool::new_with_raw(
        "session.list",
        Some(Cow::Borrowed("List the currently visible terminal panes.")),
        schema_arc(json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn read_scrollback_tool() -> Tool {
    Tool::new_with_raw(
        "terminal.read_scrollback",
        Some(Cow::Borrowed(
            "Read recent scrollback lines from a terminal pane. The result carries `truncated`: true when older history was lost to ring-buffer eviction or the requested range exceeds what the daemon retains.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "pane": { "type": "string", "description": "Target pane id." },
                "range": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Return at most the last N lines (omit: all available).",
                },
            },
            "required": ["pane"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn send_input_tool() -> Tool {
    Tool::new_with_raw(
        "terminal.send_input",
        Some(Cow::Borrowed(
            "Send text to a terminal pane as if typed by the user. Creates a pending approval — the input is NOT injected until the user approves it.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "pane": { "type": "string", "description": "Target pane id." },
                "text": { "type": "string", "description": "Text to inject (user keystroke semantics)." },
            },
            "required": ["pane", "text"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
}

#[derive(Deserialize)]
struct ReadScrollbackArgs {
    pane: String,
    #[serde(default)]
    range: Option<u64>,
}

#[derive(Deserialize)]
struct SendInputArgs {
    pane: String,
    text: String,
}

fn session_list_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        session_list_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                match ctx.service.ipc.request(IpcRequest::ListSessions).await {
                    Ok(IpcResponse::Panes { panes }) => {
                        Ok(CallToolResult::structured(json!({ "panes": panes })).into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(format!("daemon IPC error: {e}")).into()),
                }
            })
        },
    )
}

fn read_scrollback_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        read_scrollback_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: ReadScrollbackArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::ReadScrollback {
                        pane: args.pane,
                        range: args.range,
                    })
                    .await
                {
                    // T2：真实读取——`truncated` 透传（淘汰诚实标记，
                    // agent 据此判断历史完整性）；源未配置/未知 pane →
                    // daemon 结构化错误 → 工具级错误原样透传。
                    Ok(IpcResponse::Scrollback { lines, truncated }) => {
                        Ok(CallToolResult::structured(json!({
                            "lines": lines,
                            "truncated": truncated,
                        }))
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn send_input_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        send_input_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: SendInputArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                .service
                .ipc
                .request(IpcRequest::RequestInjection {
                    pane: args.pane,
                    text: args.text,
                })
                .await
            {
                // 审批已创建（pending）——**未注入**；resolve 走 tess CLI。
                Ok(IpcResponse::ApprovalCreated { id }) => Ok(CallToolResult::structured(json!({
                    "approval_id": id,
                    "status": "pending",
                    "message": "approval pending — input NOT injected until the user approves (tess approve <id> yes)",
                }))
                .into()),
                Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                Err(e) => Ok(tool_error(e.to_string()).into()),
            }
            })
        },
    )
}

// ---------------------------------------------------------------------------
// T3：index.* + context.joint_events（ungated 只读工具集；T5 ToolPolicy 后
// 移入 opt-in——行为变更由 T5 测试钉扎）
// ---------------------------------------------------------------------------

/// 索引查询默认 limit（响应行预算保护；schema 默认值与之对齐）。
const INDEX_DEFAULT_LIMIT: usize = 100;

/// 索引查询 limit schema 上界（fix round Important 2，纵深防御）：真实守卫 =
/// dispatch 的 [`protocol::ipc::fit_index_results`] 行预算封顶（诚实
/// `truncated`）；schema maximum 拒绝明显失控的请求（如 10^9）。
const INDEX_LIMIT_MAX: i64 = 1000;

fn index_files_tool() -> Tool {
    Tool::new_with_raw(
        "index.files",
        Some(Cow::Borrowed(
            "List files in the indexed repository whose basename matches a glob pattern (e.g. \"*.rs\"). Returns repo-root-relative paths. Index = git-tracked files intersected with supported languages.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern matched against file basenames (e.g. \"*.ts\")." },
                "limit": { "type": "integer", "minimum": 1, "maximum": INDEX_LIMIT_MAX, "description": "Max results (default 100, max 1000). Responses are line-budget capped server-side; the result carries an honest `truncated` flag when hits were dropped to fit." },
            },
            "required": ["pattern"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn index_symbols_tool() -> Tool {
    Tool::new_with_raw(
        "index.symbols",
        Some(Cow::Borrowed(
            "Search indexed code symbols (functions, structs, enums, traits, classes, constants) by case-insensitive substring. Returns path + symbol name/kind/line for each hit.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Case-insensitive substring matched against symbol names." },
                "limit": { "type": "integer", "minimum": 1, "maximum": INDEX_LIMIT_MAX, "description": "Max results (default 100, max 1000). Responses are line-budget capped server-side; the result carries an honest `truncated` flag when hits were dropped to fit." },
            },
            "required": ["pattern"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn index_grep_tool() -> Tool {
    Tool::new_with_raw(
        "index.grep",
        Some(Cow::Borrowed(
            "Grep indexed source files for a substring. Returns path + line number + line text for each hit (indexed files only).",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Substring to search for in file contents." },
                "limit": { "type": "integer", "minimum": 1, "maximum": INDEX_LIMIT_MAX, "description": "Max results (default 100, max 1000). Responses are line-budget capped server-side; the result carries an honest `truncated` flag when hits were dropped to fit." },
            },
            "required": ["pattern"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn index_repo_state_tool() -> Tool {
    Tool::new_with_raw(
        "index.repo_state",
        Some(Cow::Borrowed(
            "Get the live git state of the indexed repository: current branch, HEAD commit sha, and dirty files (including untracked). Queried on demand — always current, never cached.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn joint_events_tool() -> Tool {
    Tool::new_with_raw(
        "context.joint_events",
        Some(Cow::Borrowed(
            "List recent joint events: terminal command executions fused with the repository state (branch/HEAD/dirty) at execution time, plus dirty files under the command's cwd. Filter by pane and/or since (epoch milliseconds). The result carries `truncated`: true when older events were dropped to fit the response budget.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "pane": { "type": "string", "description": "Only events from this pane (omit: all panes)." },
                "since": { "type": "integer", "minimum": 0, "description": "Only events ingested at or after this epoch-millisecond timestamp (omit: all)." },
            },
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

#[derive(Deserialize)]
struct IndexQueryArgs {
    pattern: String,
    #[serde(default = "default_index_limit")]
    limit: usize,
}

fn default_index_limit() -> usize {
    INDEX_DEFAULT_LIMIT
}

#[derive(Deserialize)]
struct JointEventsArgs {
    #[serde(default)]
    pane: Option<String>,
    #[serde(default)]
    since: Option<u64>,
}

fn index_files_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        index_files_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: IndexQueryArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::IndexQuery {
                        kind: IndexQueryKind::Files,
                        pattern: args.pattern,
                        limit: args.limit,
                    })
                    .await
                {
                    Ok(IpcResponse::IndexResults {
                        hits, truncated, ..
                    }) => {
                        let files: Vec<&str> = hits
                            .iter()
                            .filter_map(|h| match h {
                                IndexHitDto::File { path } => Some(path.as_str()),
                                _ => None,
                            })
                            .collect();
                        Ok(CallToolResult::structured(
                            json!({ "files": files, "truncated": truncated }),
                        )
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn index_symbols_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        index_symbols_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: IndexQueryArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::IndexQuery {
                        kind: IndexQueryKind::Symbols,
                        pattern: args.pattern,
                        limit: args.limit,
                    })
                    .await
                {
                    Ok(IpcResponse::IndexResults {
                        hits, truncated, ..
                    }) => {
                        let symbols: Vec<Value> = hits
                            .iter()
                            .filter_map(|h| match h {
                                IndexHitDto::Symbol { path, symbol } => Some(json!({
                                    "path": path,
                                    "name": symbol.name,
                                    "kind": symbol.kind,
                                    "start_line": symbol.start_line,
                                    "start_col": symbol.start_col,
                                    "end_line": symbol.end_line,
                                })),
                                _ => None,
                            })
                            .collect();
                        Ok(CallToolResult::structured(
                            json!({ "symbols": symbols, "truncated": truncated }),
                        )
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn index_grep_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        index_grep_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: IndexQueryArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::IndexQuery {
                        kind: IndexQueryKind::Grep,
                        pattern: args.pattern,
                        limit: args.limit,
                    })
                    .await
                {
                    Ok(IpcResponse::IndexResults {
                        hits, truncated, ..
                    }) => {
                        let lines: Vec<Value> = hits
                            .iter()
                            .filter_map(|h| match h {
                                IndexHitDto::Line {
                                    path,
                                    line_no,
                                    text,
                                } => Some(json!({
                                    "path": path,
                                    "line_no": line_no,
                                    "text": text,
                                })),
                                _ => None,
                            })
                            .collect();
                        Ok(CallToolResult::structured(
                            json!({ "lines": lines, "truncated": truncated }),
                        )
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn index_repo_state_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        index_repo_state_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                match ctx.service.ipc.request(IpcRequest::RepoState).await {
                    Ok(IpcResponse::RepoStateInfo { state }) => {
                        Ok(CallToolResult::structured(json!({
                            "branch": state.branch,
                            "head": state.head,
                            "dirty": state.dirty,
                        }))
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn joint_events_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        joint_events_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: JointEventsArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::JointEvents {
                        pane: args.pane,
                        since: args.since,
                    })
                    .await
                {
                    Ok(IpcResponse::JointEventsResponse { events, truncated }) => {
                        Ok(CallToolResult::structured(json!({
                            "events": events,
                            "truncated": truncated,
                        }))
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

// ---------------------------------------------------------------------------
// T5：context.* 工具（assemble / archive / restore）
// ---------------------------------------------------------------------------

fn context_assemble_tool() -> Tool {
    Tool::new_with_raw(
        "context.assemble",
        Some(Cow::Borrowed(
            "Assemble a context layer. layer=static: AGENTS.md (nearest upward from the session cwd) + session environment metadata — identical content to the tessera://context/static resource (compat pull path; the resource is the primary D16 channel). layer=dynamic: recent failed commands JIT-linked to relevant indexed symbols/files. The result carries `truncated`: true when the token budget (D15) forced truncation.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "layer": {
                    "type": "string",
                    "enum": ["static", "dynamic"],
                    "description": "Context layer to assemble.",
                },
            },
            "required": ["layer"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

fn context_archive_tool() -> Tool {
    Tool::new_with_raw(
        "context.archive",
        Some(Cow::Borrowed(
            "Archive the current session context (command blocks + joint events) to the daemon's archive directory as human-readable markdown + a lossless JSONL sidecar. Returns the archive reference (sidecar path, sha256, counts) for later restoration via context.restore.",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    // 注：盘写语义——不标 read_only（与只读工具区分）。
}

fn context_restore_tool() -> Tool {
    Tool::new_with_raw(
        "context.restore",
        Some(Cow::Borrowed(
            "Restore a previously archived session context from the sidecar path (or its parent directory) returned by context.archive. Recomputes the sidecar's sha256 and checks it is self-consistent with the stored reference (a corrupted or truncated file fails the structural/sha check; a path-only reference cannot detect external tampering), then returns the blocks/joints (line-budget capped, honest `truncated`).",
        )),
        schema_arc(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Archive sidecar (context.jsonl) path or its parent directory.",
                },
            },
            "required": ["path"],
            "additionalProperties": false,
            "version": SCHEMA_VERSION,
        })),
    )
    .annotate(ToolAnnotations::new().read_only(true))
}

#[derive(Deserialize)]
struct ContextAssembleArgs {
    layer: ContextLayerDto,
}

#[derive(Deserialize)]
struct ContextRestoreArgs {
    path: String,
}

fn context_assemble_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        context_assemble_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: ContextAssembleArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::ContextAssemble { layer: args.layer })
                    .await
                {
                    // 源未配置/失败 → daemon Error → IpcError::Remote →
                    // 工具级错误（诚实报告；审计已在 daemon 侧写——P4）。
                    Ok(IpcResponse::ContextAssembled { slice }) => {
                        Ok(CallToolResult::structured(json!({
                            "text": slice.text,
                            "tokens_estimate": slice.tokens_estimate,
                            "truncated": slice.truncated,
                            "warnings": slice.warnings,
                        }))
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn context_archive_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        context_archive_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                match ctx.service.ipc.request(IpcRequest::ContextArchive).await {
                    Ok(IpcResponse::ContextArchived { archive }) => {
                        Ok(CallToolResult::structured(json!({
                            "path": archive.path,
                            "sha256": archive.sha256,
                            "block_count": archive.block_count,
                            "event_count": archive.event_count,
                        }))
                        .into())
                    }
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

fn context_restore_route() -> ToolRoute<TesseraMcpHandler> {
    ToolRoute::new_dyn(
        context_restore_tool(),
        |ctx: ToolCallContext<'_, TesseraMcpHandler>| {
            Box::pin(async move {
                let args: ContextRestoreArgs = match parse_tool_args(ctx.arguments) {
                    Ok(a) => a,
                    Err(e) => return Ok(tool_error(e).into()),
                };
                match ctx
                    .service
                    .ipc
                    .request(IpcRequest::ContextRestore { path: args.path })
                    .await
                {
                    Ok(IpcResponse::ContextRestored {
                        block_count,
                        event_count,
                        blocks,
                        joints,
                        truncated,
                    }) => Ok(CallToolResult::structured(json!({
                        "block_count": block_count,
                        "event_count": event_count,
                        "blocks": blocks,
                        "joints": joints,
                        "truncated": truncated,
                    }))
                    .into()),
                    Ok(other) => Ok(tool_error(format!("unexpected response: {other:?}")).into()),
                    Err(e) => Ok(tool_error(e.to_string()).into()),
                }
            })
        },
    )
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 校验 Hello 握手结果：协议版本必须匹配（Fix Round 1 item 2：从
/// [`run_mcp_server_on`] 提取为可单测函数）。不匹配 → 拒绝启动，错误
/// 消息标识双方版本。
pub(crate) fn check_hello(hello: &ServerHello) -> Result<(), IpcError> {
    if hello.version != IPC_PROTOCOL_VERSION {
        return Err(IpcError::Protocol(format!(
            "ipc protocol version mismatch: daemon {}, expected {IPC_PROTOCOL_VERSION}",
            hello.version
        )));
    }
    Ok(())
}

/// 在给定 AsyncRead/Write 对上运行 MCP server（测试经 duplex 流驱动真实
/// server；[`run_mcp_server`] 为 stdio 便捷入口）。
///
/// 流程：IPC Hello 握手（协议版本校验 + `allow_injection` 门控）→ 组装
/// 路由 → rmcp `serve_server`（initialize 协商）→ 等待 server 结束
/// （客户端断开 / 传输关闭）。
pub async fn run_mcp_server_on<R, W>(
    ipc: IpcClient,
    reader: R,
    writer: W,
) -> Result<(), RunMcpError>
where
    R: AsyncRead + Send + 'static + Unpin,
    W: AsyncWrite + Send + 'static + Unpin,
{
    let hello = ipc.hello().await.map_err(RunMcpError::Ipc)?;
    check_hello(&hello).map_err(RunMcpError::Ipc)?;

    let mut router = Router::new(TesseraMcpHandler { ipc });
    // R7（controller note 5）：未知工具名 → JSON-RPC method-not-found（-32601，
    // 落到 handler 默认 call_tool），而非 rmcp 默认的 invalid_params
    // "tool not found"（-32602）——透明穿透 = 语义更准确的错误码。
    router.tool_router.transparent_when_not_found = true;
    // T5（R21 行为变更）：Core 组**恒注册**（Phase0 三工具中除 send_input +
    // context.assemble + context.joint_events——只读取用）。原 T3 ungated
    // index.* 移入 opt-in（ToolPolicy::Index；daemon `--tool-group index`）——
    // 默认工具集收窄 7 → 4（双向钉扎：protocol/tests/mcp_tools.rs）。
    router = router
        .with_tool(context_assemble_route())
        .with_tool(joint_events_route())
        .with_tool(session_list_route())
        .with_tool(read_scrollback_route());
    // §9.5：send_input 仅在 ToolPolicy.allow_injection（单一来源——原
    // ServeOptions.allow_injection 并入）时注册。
    if hello.allow_injection {
        router = router.with_tool(send_input_route());
    }
    // T5 opt-in 组：index.*（Index）与 context.archive/restore
    // （ContextArchive）——Hello.tool_groups 传达（Core 隐含不传达）。
    let groups: Vec<ToolGroup> = hello.tool_groups.clone();
    if groups.contains(&ToolGroup::Index) {
        router = router
            .with_tool(index_files_route())
            .with_tool(index_symbols_route())
            .with_tool(index_grep_route())
            .with_tool(index_repo_state_route());
    }
    if groups.contains(&ToolGroup::ContextArchive) {
        router = router
            .with_tool(context_archive_route())
            .with_tool(context_restore_route());
    }

    let running = serve_server(router, (reader, writer))
        .await
        .map_err(|e| RunMcpError::Rmcp(Box::new(e.into())))?;
    running
        .waiting()
        .await
        .map_err(|e| RunMcpError::Rmcp(Box::new(e.into())))?;
    Ok(())
}

/// stdio 拉起 MCP server（`tessd mcp` 子命令入口）：连接守护进程 IPC 后
/// 在标准流上服务 MCP。stdout 保留给 MCP 协议——运营日志一律 stderr。
pub async fn run_mcp_server(ipc: IpcClient) -> Result<(), RunMcpError> {
    let (reader, writer) = rmcp::transport::io::stdio_pipes();
    run_mcp_server_on(ipc, reader, writer).await
}

// ---------------------------------------------------------------------------
// 单元测试（Fix Round 1 item 2）
// ---------------------------------------------------------------------------
//
// 选择：单测提取出的 [`check_hello`]（而非 fake daemon 发不匹配版本）
// ——版本校验是承重的全部逻辑；fake daemon 方案需要一套自定义版本的 IPC
// server，成本高于收益。happy path（当前版本）已由 mcp_tools.rs 的
// `ipc_hello_reports_protocol_version_and_injection_flag` 端到端钉扎。

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_hello_accepts_matching_version() {
        let hello = ServerHello {
            version: IPC_PROTOCOL_VERSION,
            allow_injection: false,
            tool_groups: Vec::new(),
        };
        assert!(check_hello(&hello).is_ok());
        // allow_injection / tool_groups 不影响版本校验（门控在路由组装处）。
        let hello_on = ServerHello {
            version: IPC_PROTOCOL_VERSION,
            allow_injection: true,
            tool_groups: vec![ToolGroup::Index, ToolGroup::ContextArchive],
        };
        assert!(check_hello(&hello_on).is_ok());
    }

    #[test]
    fn check_hello_rejects_mismatched_versions() {
        // 钉扎（Fix Round 1 item 2）：不匹配 → 拒绝启动（Err），且错误为
        // Protocol 类、消息标识 daemon 版本与期望版本。
        // v2（T2）：旧版本 1 亦在拒绝集（树内客户端同批升级——Hello 硬门）。
        for version in [0u32, 1, 3, u32::MAX] {
            let hello = ServerHello {
                version,
                allow_injection: true,
                tool_groups: Vec::new(),
            };
            let err = check_hello(&hello).expect_err("版本不匹配必须拒绝启动");
            match err {
                IpcError::Protocol(msg) => {
                    assert!(
                        msg.contains("version mismatch"),
                        "错误应说明版本问题：{msg}"
                    );
                    assert!(
                        msg.contains(&version.to_string()),
                        "错误应标识 daemon 版本 {version}：{msg}"
                    );
                    assert!(
                        msg.contains(&IPC_PROTOCOL_VERSION.to_string()),
                        "错误应标识期望版本 {IPC_PROTOCOL_VERSION}：{msg}"
                    );
                }
                other => panic!("版本不匹配应为 Protocol 错误，实际：{other:?}"),
            }
        }
    }
}
