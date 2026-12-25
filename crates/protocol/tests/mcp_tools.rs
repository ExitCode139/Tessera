//! MCP 最小工具集测试（Task 7，接口层）。
//!
//! 全栈进程内验证：真实 [`IpcServer`]（mock 后端 + 真实审计文件）+ 真实
//! [`protocol::mcp::run_mcp_server_on`]（rmcp server）+ rmcp 测试客户端
//! （经 duplex 流，驱动真实 initialize/tools/list/tools/call 协议）。
//!
//! 钉扎内容（brief Step 1 + controller notes 5/6 + Review Focus 4）：
//! - `session.list` 返回 pane 列表，且写工具调用审计（P4）；
//! - `terminal.send_input` 返回 pending 审批 id 且后端未注入；resolve 后
//!   注入发生（经 bridge，绝不直接注入）；reject 零注入；
//! - 默认（无 `--allow-injection`）工具列表**不含** `terminal.send_input`；
//!   启用后含之（两态钉扎）；IPC 层同样拒绝（defense in depth）；
//! - `read_scrollback` 调用后审计文件含工具调用条目（T2：源未配置 →
//!   结构化错误；配置后 `lines` + `truncated` 经 structured content 透传）；
//! - 工具 schema 带 `version: 1` 声明（§4.4）；
//! - R7 畸形输入：畸形 JSON 行 → 错误响应且继续服务；未知 IPC 请求变体
//!   → 错误；未知 MCP 工具名 → JSON-RPC method-not-found；
//! - Review Focus 4：MCP client 断开 → pending 审批保留待决策、服务健康、
//!   无死锁；
//! - （cfg(unix)）IPC socket 权限 `0600`。
//!
//! 平台：unix socket（CI ubuntu/macos）/ Windows 命名管道（本地即运行——
//! 比 brief "仅编译验证"更强的本地证据）。mock 后端与 `bridge.rs` 测试
//! 同模式；临时文件唯一命名（controller note 8 模式）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::ApprovalDecision;
use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{
    AssembledSliceDto, ContextLayerDto, ContextSource, IPC_PROTOCOL_VERSION, IpcClient, IpcError,
    IpcRequest, IpcResponse, IpcServer, ScrollbackLines, ScrollbackSource, ServeOptions, ToolGroup,
    ToolPolicy,
};
use protocol::mcp::run_mcp_server_on;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ErrorCode};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端（与 tests/bridge.rs 同模式；list_panes 返回受控 pane 列表）
// ---------------------------------------------------------------------------

/// 输入记录：`(pane, 注入文本)` 序列。
type InputLog = Arc<Mutex<Vec<(PaneId, String)>>>;

/// 记录每一次 `send_input` 调用：注入行为的唯一观测点。
struct MockBackend {
    inputs: InputLog,
    panes: Vec<PaneId>,
}

impl SessionBackend for MockBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        let panes = self.panes.clone();
        Box::pin(async move { panes })
    }

    fn send_input(
        &self,
        pane: &PaneId,
        text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let pane = pane.clone();
        let text = text.to_owned();
        Box::pin(async move {
            self.inputs.lock().unwrap().push((pane, text));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理）
// ---------------------------------------------------------------------------

/// 测试结束清理的临时文件（审计日志、unix socket 文件 + 专属目录）。
struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            // 文件与目录各试一次（remove_file 对目录失败、remove_dir 对
            // 文件失败——均忽略）：socket 文件 + 专属目录一次清完。
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// 唯一 nonce：pid + 纳秒尾段 + 进程内序号（避免跨平台 socket 路径长度
/// 上限：紧凑格式）。
fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（bind_unix 会对 socket
/// 父目录做 0700 加固；直接放共享 /tmp 在非属主用户（CI runner）下 EPERM
/// ——与 daemon_wiring/daemon_ui 同约定）+ 唯一 socket 文件；Windows = 命名
/// 管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t-{nonce}"))
    }
}

// ---------------------------------------------------------------------------
// T2：mock scrollback 源（truncated 透传钉扎用）
// ---------------------------------------------------------------------------

/// 固定 scrollback 源：已知 pane 返回预设 lines + truncated；未知 pane →
/// None（daemon 映射 unknown pane 错误）。
struct FixedSource {
    lines: Vec<String>,
    truncated: bool,
}

impl ScrollbackSource for FixedSource {
    fn read(&self, pane: &str, _range: Option<u64>) -> Option<ScrollbackLines> {
        if pane == "pane-1" {
            Some(ScrollbackLines {
                lines: self.lines.clone(),
                truncated: self.truncated,
            })
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 全栈 harness：IpcServer + MCP server + rmcp 测试客户端
// ---------------------------------------------------------------------------

struct Harness {
    /// rmcp 测试客户端（已 initialize）。
    client: RunningService<RoleClient, ()>,
    /// 原始 IPC 客户端：resolve / defense-in-depth / 断开测试用。
    ipc: IpcClient,
    /// mock 后端输入记录。
    inputs: InputLog,
    audit_path: PathBuf,
    socket_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    _mcp: tokio::task::JoinHandle<Result<(), protocol::mcp::RunMcpError>>,
    _temp: TempFiles,
}

/// Fix Round 1 item 3：测试结束**确定性**清理——abort Harness 持有的两个
/// JoinHandle（owning task + MCP server 任务），使它们不活到 runtime 关闭
/// 为止（持有审计文件句柄 / 连接任务）。注意：`IpcServer::serve` 内部
/// spawn 的 accept 循环与 per-connection 任务句柄被丢弃，Harness 无法
/// abort——它们随 runtime 关闭终止（有界、无害；暴露句柄 = Phase 1 候选）。
///
/// Drop 次序说明：`Drop::drop` 先于字段析构运行；字段按声明序析构
/// （`_temp` 最后）。abort 是协作式的（任务在下一 await 点取消），故
/// `_temp::drop`（删审计文件）可能在 owning task 的审计句柄关闭**之前**
/// 运行——实测（Windows / Rust std）`remove_file` 对仍打开的 append 句柄
/// **成功**（std 以 FILE_SHARE_DELETE 打开 → delete-pending 语义：目录项
/// 立即消失，文件对象随最后句柄关闭销毁），故无临时文件残留，次序无关
/// 紧要。abort 的价值 = 任务不再存活 + 行为确定性。
impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
        self._mcp.abort();
    }
}

/// 搭建全栈（无 scrollback 源——ReadScrollback → 结构化错误；真实读取/
/// 透传钉扎见 `setup_with` + `read_scrollback_passes_through_truncated_flag`
/// 与 tessd/tests/daemon_ring.rs）。
async fn setup(allow_injection: bool) -> Harness {
    setup_with(allow_injection, None).await
}

/// 搭建全栈（可注入 scrollback 源）：bind IPC server（mock 后端 + 审计）→
/// 连接 IpcClient → duplex 流上拉起 run_mcp_server_on → rmcp 客户端连接。
async fn setup_with(
    allow_injection: bool,
    scrollback: Option<Arc<dyn ScrollbackSource>>,
) -> Harness {
    setup_full(ToolPolicy::new(allow_injection), scrollback, None).await
}

/// T5：完整控制 harness（ToolPolicy + scrollback + context 源均可注入）——
/// 门控双向测试（Review Focus 5）+ 静态 resource 等价测试的消费入口。
async fn setup_full(
    policy: ToolPolicy,
    scrollback: Option<Arc<dyn ScrollbackSource>>,
    context: Option<Arc<dyn ContextSource>>,
) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t-audit-{nonce}.jsonl"));

    let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
    let backend = MockBackend {
        inputs: inputs.clone(),
        panes: vec!["pane-1".into(), "pane-2".into()],
    };

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
        .serve(
            Box::new(backend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                tool_policy: policy,
                agent: TEST_AGENT.to_owned(),
                // T2：scrollback 源直通（setup 默认 None；透传测试注入 mock）。
                scrollback,
                // T3：索引/联合事件源——mcp_tools 测试不接线（None → 结构化
                // 错误；index_tools.rs 用真实源钉扎）。
                index: None,
                joint: None,
                agents: None,
                // T5：上下文源（门控/等价测试注入 mock；默认 None → 结构化错误）。
                context,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    let (server_transport, client_transport) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_transport);
    let mcp_handle = tokio::spawn(run_mcp_server_on(ipc.clone(), reader, writer));

    let client = ().serve(client_transport).await.expect("MCP client serve");

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        // 运行时判断（非 cfg 属性）：Windows 下命名管道无文件可清理，
        // remove_file 静默失败。
        temp.push(socket_path.clone());
        // 专属 socket 子目录（bind_unix 0700 加固）一并清理（daemon_ui 同模式）。
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Harness {
        client,
        ipc,
        inputs,
        audit_path,
        socket_path,
        _server: server_handle,
        _mcp: mcp_handle,
        _temp: TempFiles(temp),
    }
}

// ---------------------------------------------------------------------------
// 断言辅助
// ---------------------------------------------------------------------------

/// 审计文件 → JSONL 逐行解析（naive line reader：每行一个 JSON 对象）。
fn audit_lines(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("审计行必须是 JSON"))
        .collect()
}

/// 工具调用审计条目（v2：`kind == "tool_call"` 判别）。
fn tool_call_entries(lines: &[Value]) -> Vec<&Value> {
    lines
        .iter()
        .filter(|v| v.get("kind").and_then(Value::as_str) == Some("tool_call"))
        .collect()
}

/// `tools/list` 的工具名（排序）。
async fn tool_names(client: &RunningService<RoleClient, ()>) -> Vec<String> {
    let mut names: Vec<String> = client
        .peer()
        .list_tools(Default::default())
        .await
        .expect("tools/list")
        .tools
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    names.sort();
    names
}

/// 调用工具并解包 `CallToolResult`。
async fn call_tool(
    client: &RunningService<RoleClient, ()>,
    name: &str,
    args: Value,
) -> rmcp::model::CallToolResult {
    let arguments = args.as_object().cloned().unwrap_or_default();
    client
        .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(arguments))
        .await
        .expect("tools/call 应有响应（工具级错误以 isError 结果表达）")
}

/// 结果首块文本。
fn first_text(result: &rmcp::model::CallToolResult) -> String {
    use rmcp::model::ContentBlock;
    result
        .content
        .first()
        .map(|b| match b {
            ContentBlock::Text(t) => t.text.clone(),
            other => panic!("expected text content, got {other:?}"),
        })
        .unwrap_or_default()
}

/// 经原始 IPC 客户端 resolve 审批（tess CLI 路径，非 MCP 工具面）。
async fn resolve_via_ipc(ipc: &IpcClient, id: u64, decision: ApprovalDecision) -> IpcResponse {
    ipc.request(IpcRequest::ResolveApproval { id, decision })
        .await
        .expect("resolve 应成功")
}

// ---------------------------------------------------------------------------
// brief Step 1：session.list / send_input 审批流
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_list_returns_panes_and_audits_the_call() {
    let h = setup(true).await;
    let result = call_tool(&h.client, "session.list", json!({})).await;

    // pane 列表来自后端（真实 list_panes 经 IPC → bridge）。
    let panes = result
        .structured_content
        .as_ref()
        .and_then(|v| v.get("panes").cloned());
    assert_eq!(panes, Some(json!(["pane-1", "pane-2"])));
    assert_ne!(result.is_error, Some(true));

    // P4：只读工具调用同样写审计（v2 ToolCall 载荷：tool、args 摘要、ts）。
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1, "session.list 应恰写一条工具调用审计");
    let entry = entries[0];
    assert_eq!(entry["kind"], json!("tool_call"));
    assert_eq!(entry["payload"]["tool_call"]["tool"], json!("session.list"));
    assert_eq!(entry["agent_id"], json!(TEST_AGENT));
    assert!(entry["ts"].as_str().is_some_and(|ts| ts.ends_with('Z')));
}

#[tokio::test]
async fn send_input_returns_pending_id_and_injection_happens_only_after_resolve() {
    let h = setup(true).await;
    let result = call_tool(
        &h.client,
        "terminal.send_input",
        json!({ "pane": "pane-1", "text": "ls\n" }),
    )
    .await;

    // 返回 pending 审批 id；后端未注入（安全不变量 §3.3）。
    let approval_id = result
        .structured_content
        .as_ref()
        .and_then(|v| v.get("approval_id").and_then(Value::as_u64))
        .expect("send_input 结果应携带 approval_id");
    assert_eq!(
        result
            .structured_content
            .as_ref()
            .and_then(|v| v.get("status"))
            .and_then(Value::as_str),
        Some("pending")
    );
    assert!(
        h.inputs.lock().unwrap().is_empty(),
        "未审批输入永不抵达后端：{:?}",
        h.inputs.lock().unwrap()
    );

    // 审计：pending 记录（v2 Injection 载荷，decision = null，命令文本原样）。
    let lines = audit_lines(&h.audit_path);
    let pending: Vec<&Value> = lines
        .iter()
        .filter(|v| v.get("kind").and_then(Value::as_str) == Some("injection"))
        .filter(|v| v["payload"]["injection"]["command"] == json!("ls\n"))
        .collect();
    assert_eq!(pending.len(), 1, "应恰有一条 pending 审计记录");
    assert!(
        pending[0]["payload"]["injection"]["decision"].is_null(),
        "pending = decision null"
    );

    // resolve（tess CLI 路径）→ 注入发生。
    resolve_via_ipc(&h.ipc, approval_id, ApprovalDecision::Approve).await;
    assert_eq!(
        h.inputs.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "ls\n".to_owned())][..],
        "approve 后注入应发生且内容原样"
    );
    // 审计：决策记录追加（v2 PermissionDecision 载荷，approve）。
    let lines = audit_lines(&h.audit_path);
    let decided: Vec<&Value> = lines
        .iter()
        .filter(|v| v.get("kind").and_then(Value::as_str) == Some("permission_decision"))
        .filter(|v| v["payload"]["permission_decision"]["decision"] == json!("approve"))
        .collect();
    assert_eq!(decided.len(), 1, "应追加一条 approve 决策记录");
}

#[tokio::test]
async fn send_input_rejection_injects_nothing() {
    let h = setup(true).await;
    let result = call_tool(
        &h.client,
        "terminal.send_input",
        json!({ "pane": "pane-1", "text": "rm -rf /\n" }),
    )
    .await;
    let approval_id = result
        .structured_content
        .as_ref()
        .and_then(|v| v.get("approval_id").and_then(Value::as_u64))
        .expect("approval_id");

    resolve_via_ipc(&h.ipc, approval_id, ApprovalDecision::Reject).await;
    assert!(
        h.inputs.lock().unwrap().is_empty(),
        "reject 零注入：{:?}",
        h.inputs.lock().unwrap()
    );
    let lines = audit_lines(&h.audit_path);
    let rejected = lines
        .iter()
        .filter(|v| {
            v.get("kind").and_then(Value::as_str) == Some("permission_decision")
                && v["payload"]["permission_decision"]["decision"] == json!("reject")
        })
        .count();
    assert_eq!(rejected, 1, "应追加一条 reject 决策记录");
}

// ---------------------------------------------------------------------------
// controller note 6：allow_injection 两态钉扎（§9.5）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_toolset_excludes_send_input() {
    let h = setup(false).await;
    let names = tool_names(&h.client).await;
    assert_eq!(
        names,
        vec![
            // T5（R21 行为变更）：默认工具集**收窄**——T3 的 ungated index.*
            // 移入 opt-in（ToolPolicy::Index 组）；Core = Phase0 三工具（send_input
            // 须 allow_injection）+ context.assemble + context.joint_events（只读取用）。
            "context.assemble".to_owned(),
            "context.joint_events".to_owned(),
            "session.list".to_owned(),
            "terminal.read_scrollback".to_owned(),
        ],
        "默认（无 --allow-injection、无 --tool-group）= Core 只读工具集（R21 收窄）"
    );

    // 调用未注册工具 → JSON-RPC method-not-found（R7：rmcp 默认行为验证）。
    let err = h
        .client
        .call_tool(CallToolRequestParams::new("terminal.send_input"))
        .await
        .expect_err("未注册工具应报错");
    match err {
        rmcp::ServiceError::McpError(e) => assert_eq!(
            e.code,
            ErrorCode::METHOD_NOT_FOUND,
            "未知工具应为 JSON-RPC method-not-found（-32601）：{e}"
        ),
        other => panic!("未知工具应为 JSON-RPC error，实际：{other:?}"),
    }

    // R21 双向钉扎（一）：默认 index.* **不可达**（T3 行为变更核心）。
    for tool in [
        "index.files",
        "index.symbols",
        "index.grep",
        "index.repo_state",
    ] {
        let err = h
            .client
            .call_tool(CallToolRequestParams::new(tool))
            .await
            .expect_err("默认工具集不应含 index.*");
        match err {
            rmcp::ServiceError::McpError(e) => assert_eq!(
                e.code,
                ErrorCode::METHOD_NOT_FOUND,
                "index.{tool} 默认应为 method-not-found：{e}"
            ),
            other => panic!("index.{tool} 应为 JSON-RPC error：{other:?}"),
        }
    }
}

#[tokio::test]
async fn injection_enabled_toolset_includes_send_input() {
    let h = setup(true).await;
    let names = tool_names(&h.client).await;
    assert!(
        names.contains(&"terminal.send_input".to_owned()),
        "启用 --allow-injection 后应注册 send_input：{names:?}"
    );
    // T5：Core 4（assemble/joint_events/session.list/read_scrollback）+ send_input = 5。
    assert_eq!(
        names.len(),
        5,
        "工具集应为 5 个（T5 Core + send_input）：{names:?}"
    );
}

// ---------------------------------------------------------------------------
// T5 Review Focus 5：ToolPolicy 门控双向钉扎
// ---------------------------------------------------------------------------

/// mock 上下文源（resource 等价测试：固定文本）。
struct FixedContextSource {
    text: String,
}

impl ContextSource for FixedContextSource {
    fn assemble(&self, _layer: ContextLayerDto) -> Result<AssembledSliceDto, String> {
        Ok(AssembledSliceDto {
            text: self.text.clone(),
            tokens_estimate: 8,
            truncated: false,
            warnings: Vec::new(),
        })
    }
    fn archive(&self) -> Result<protocol::ipc::ArchiveRefDto, String> {
        Err("not used in this test".to_owned())
    }
    fn restore(&self, _path: &str) -> Result<protocol::ipc::RestoredContextDto, String> {
        Err("not used in this test".to_owned())
    }
}

#[tokio::test]
async fn tool_group_index_makes_index_tools_reachable() {
    // R21 双向钉扎（二）：`--tool-group index` → index.* 可达。
    let h = setup_full(
        ToolPolicy::new(false).with_group(ToolGroup::Index),
        None,
        None,
    )
    .await;
    let names = tool_names(&h.client).await;
    for tool in [
        "index.files",
        "index.grep",
        "index.repo_state",
        "index.symbols",
    ] {
        assert!(
            names.contains(&tool.to_owned()),
            "Index 组启用后 {tool} 应注册：{names:?}"
        );
    }
    // Core 仍在（4 + 4 = 8）。
    assert_eq!(names.len(), 8, "Index 组：Core 4 + index 4 = 8：{names:?}");
    // send_input 仍缺席（allow_injection=false——主门不变）。
    assert!(
        !names.contains(&"terminal.send_input".to_owned()),
        "Index 组不打开注入门：{names:?}"
    );
}

#[tokio::test]
async fn tool_group_context_archive_makes_archive_tools_reachable() {
    let h = setup_full(
        ToolPolicy::new(false).with_group(ToolGroup::ContextArchive),
        None,
        Some(Arc::new(FixedContextSource {
            text: "fixture".to_owned(),
        })),
    )
    .await;
    let names = tool_names(&h.client).await;
    assert!(
        names.contains(&"context.archive".to_owned()),
        "ContextArchive 组启用后 context.archive 应注册：{names:?}"
    );
    assert!(
        names.contains(&"context.restore".to_owned()),
        "ContextArchive 组启用后 context.restore 应注册：{names:?}"
    );
    // Core 4 + archive/restore 2 = 6。
    assert_eq!(names.len(), 6, "ContextArchive 组：4 + 2 = 6：{names:?}");
}

#[tokio::test]
async fn archive_tools_absent_without_context_archive_group() {
    // 反向：无 ContextArchive 组 → archive/restore 不可达（即使源已接线）。
    let h = setup_full(
        ToolPolicy::new(false),
        None,
        Some(Arc::new(FixedContextSource {
            text: "fixture".to_owned(),
        })),
    )
    .await;
    let names = tool_names(&h.client).await;
    assert!(
        !names.contains(&"context.archive".to_owned()),
        "无 ContextArchive 组不应注册 archive：{names:?}"
    );
    let err = h
        .client
        .call_tool(CallToolRequestParams::new("context.restore"))
        .await
        .expect_err("未注册工具应报错");
    match err {
        rmcp::ServiceError::McpError(e) => assert_eq!(e.code, ErrorCode::METHOD_NOT_FOUND),
        other => panic!("应为 JSON-RPC error：{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// T5 D16：静态层双通道——resource 主通道 + assemble 工具兼容通道（同内容）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn static_resource_and_assemble_tool_return_identical_content() {
    let fixture_text = "# Tessera static context\n\n## Environment\n- shell: /bin/sh\n...";
    let h = setup_full(
        ToolPolicy::new(false),
        None,
        Some(Arc::new(FixedContextSource {
            text: fixture_text.to_owned(),
        })),
    )
    .await;

    // resource 列表：tessera://context/static 在列。
    let resources = h
        .client
        .peer()
        .list_resources(None)
        .await
        .expect("list_resources");
    let uris: Vec<String> = resources
        .resources
        .iter()
        .map(|r| r.uri.to_string())
        .collect();
    assert!(
        uris.contains(&"tessera://context/static".to_owned()),
        "静态 resource 应列出：{uris:?}"
    );

    // resource 读取 → 文本。
    let read = h
        .client
        .peer()
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            "tessera://context/static",
        ))
        .await
        .expect("read_resource");
    let resource_text: String = read
        .contents
        .iter()
        .filter_map(|c| match c {
            // ResourceContents 为 non_exhaustive 枚举——通配兜底（Blob 不预期）。
            rmcp::model::ResourceContents::TextResourceContents { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        resource_text, fixture_text,
        "resource 文本 = 静态层源文本（逐字节）"
    );

    // 兼容工具通道：context.assemble { layer: static } → 同内容（等价钉扎：
    // 两通道经同一 IPC 臂 ContextAssemble{layer:static}——D16 字面"同内容"）。
    let tool_result = call_tool(&h.client, "context.assemble", json!({ "layer": "static" })).await;
    assert_ne!(tool_result.is_error, Some(true), "assemble 工具应成功");
    let structured = tool_result
        .structured_content
        .as_ref()
        .expect("structured content");
    let tool_text = structured["text"].as_str().expect("slice text");
    assert_eq!(
        tool_text, resource_text,
        "resource 与 assemble 工具内容必须等价（D16 双通道同源）"
    );
    assert_eq!(tool_text, fixture_text);
}

#[tokio::test]
async fn dynamic_layer_has_no_resource() {
    // D16：动态层无 resource（事件驱动——工具通道 only）。静态 resource
    // 是唯一注册项；read 动态 URI → 错误（不伪造内容）。
    let h = setup_full(
        ToolPolicy::new(false),
        None,
        Some(Arc::new(FixedContextSource {
            text: "fixture".to_owned(),
        })),
    )
    .await;
    let err = h
        .client
        .peer()
        .read_resource(rmcp::model::ReadResourceRequestParams::new(
            "tessera://context/dynamic",
        ))
        .await
        .expect_err("动态层无 resource——读取应报错");
    let _ = err; // 任何 JSON-RPC 错误形态皆可（未知 URI）——不伪造内容即合格。
}

#[tokio::test]
async fn injection_disabled_rejects_request_injection_at_ipc_layer() {
    // defense in depth：即便 MCP 面未注册工具，IPC 层同样拒绝。
    let h = setup(false).await;
    let err = h
        .ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".into(),
            text: "ls\n".into(),
        })
        .await
        .expect_err("allow_injection=false 时 IPC 层应拒绝注入");
    match err {
        IpcError::Remote(msg) => assert!(
            msg.contains("allow-injection") || msg.contains("injection"),
            "拒绝消息应说明原因：{msg}"
        ),
        other => panic!("应为 Remote 错误：{other:?}"),
    }
    assert!(h.inputs.lock().unwrap().is_empty());

    // Fix Round 1 item 1：被拒绝的注入尝试是安全相关事件——拒绝前必须写
    // tool_call 审计（P4）。args 摘要 = pane（与只读臂一致；注入文本不进
    // 摘要通道——内容边界）。
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1, "被拒绝的注入应恰写一条工具调用审计");
    assert_eq!(entries[0]["kind"], json!("tool_call"));
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("terminal.send_input")
    );
    assert_eq!(entries[0]["pane_id"], json!("pane-1"));
    let args = entries[0]["payload"]["tool_call"]["args"]
        .as_str()
        .expect("args 摘要");
    assert!(args.contains("pane-1"), "args 应含 pane：{args}");
    assert!(
        !args.contains("ls"),
        "args 摘要绝不含注入文本（内容边界）：{args}"
    );
}

// ---------------------------------------------------------------------------
// read_scrollback：审计覆盖 + 源未配置错误 + truncated 透传（T2）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_scrollback_unconfigured_source_errors_and_is_audited() {
    let h = setup(true).await;
    let result = call_tool(
        &h.client,
        "terminal.read_scrollback",
        json!({ "pane": "pane-1", "range": 50 }),
    )
    .await;

    // 源未配置（setup 默认 None）→ 结构化工具错误（诚实报告，不伪造内容；
    // T2 后 daemon 接线恒注入源——本测试钉扎 None 路径的诚实降级）。
    assert_eq!(result.is_error, Some(true), "未配置源应报工具级错误");
    assert!(
        first_text(&result).contains("scrollback"),
        "错误消息应说明 scrollback：{}",
        first_text(&result)
    );

    // P4：只读调用同样审计（v2 ToolCall 载荷：tool + args 摘要 + ts）。
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("terminal.read_scrollback")
    );
    assert_eq!(entries[0]["pane_id"], json!("pane-1"));
    assert!(
        entries[0]["payload"]["tool_call"]["args"]
            .as_str()
            .is_some_and(|a| a.contains("pane-1")),
        "args 摘要应含 pane：{}",
        entries[0]["payload"]["tool_call"]["args"]
    );
    // 内容边界：审计绝不含 scrollback 内容（此处无源可泄；钉扎字段集）。
    assert!(entries[0]["payload"]["tool_call"].get("output").is_none());
}

#[tokio::test]
async fn read_scrollback_passes_through_truncated_flag() {
    // T2：真实读取面——mock 源返回 lines + truncated=true → MCP 工具结果
    // structured content 透传两字段（agent 据此判断历史完整性）。
    let source = FixedSource {
        lines: vec!["l1".to_owned(), "l2".to_owned()],
        truncated: true,
    };
    let h = setup_with(true, Some(Arc::new(source) as Arc<dyn ScrollbackSource>)).await;
    let result = call_tool(
        &h.client,
        "terminal.read_scrollback",
        json!({ "pane": "pane-1", "range": 50 }),
    )
    .await;

    assert_ne!(result.is_error, Some(true), "已知 pane + 源 → 成功");
    let structured = result
        .structured_content
        .as_ref()
        .expect("成功结果应携带 structured content");
    assert_eq!(structured.get("lines"), Some(&json!(["l1", "l2"])));
    assert_eq!(
        structured.get("truncated"),
        Some(&json!(true)),
        "truncated 必须经 MCP 工具面透传"
    );
}

// ---------------------------------------------------------------------------
// §4.4：工具 schema 版本声明
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_schemas_declare_version_1() {
    let h = setup(true).await;
    let tools = h
        .client
        .peer()
        .list_tools(Default::default())
        .await
        .expect("tools/list")
        .tools;
    // T5（R21 收窄）：`setup(true)` = 无 opt-in 组 + allow_injection →
    // Core 4（context.assemble / context.joint_events / session.list /
    // terminal.read_scrollback）+ send_input = 5。
    assert_eq!(tools.len(), 5);
    for tool in &tools {
        assert_eq!(
            tool.input_schema.get("version"),
            Some(&json!(1)),
            "工具 {} 的 schema 应声明 version: 1",
            tool.name
        );
    }
}

// ---------------------------------------------------------------------------
// IPC 握手 + 协议版本
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ipc_hello_reports_protocol_version_and_injection_flag() {
    let h = setup(false).await;
    match h.ipc.request(IpcRequest::Hello).await.expect("hello") {
        IpcResponse::Hello {
            version,
            allow_injection,
            tool_groups,
        } => {
            assert_eq!(version, IPC_PROTOCOL_VERSION);
            assert!(!allow_injection);
            // T5：默认策略无 opt-in 组（Core 隐含不传达）。
            assert!(
                tool_groups.is_empty(),
                "默认 Hello 无 opt-in 组：{tool_groups:?}"
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// R7：畸形输入 / 未知变体 / 断开（接口层红线）
// ---------------------------------------------------------------------------

/// 原始字节级 IPC 客户端（绕过 IpcClient 的序列化，发送畸形载荷）。
#[cfg(unix)]
struct RawConn {
    reader: tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>,
    writer: tokio::io::WriteHalf<tokio::net::UnixStream>,
}

#[cfg(windows)]
struct RawConn {
    reader:
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>>,
    writer: tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
}

impl RawConn {
    async fn connect(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(path).await?;
            let (r, w) = tokio::io::split(stream);
            Ok(Self {
                reader: tokio::io::BufReader::new(r),
                writer: w,
            })
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ClientOptions;
            let pipe = ClientOptions::new().open(path)?;
            let (r, w) = tokio::io::split(pipe);
            Ok(Self {
                reader: tokio::io::BufReader::new(r),
                writer: w,
            })
        }
    }

    async fn write_line(&mut self, payload: &str) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        match self {
            #[cfg(unix)]
            Self { writer, .. } => {
                writer.write_all(payload.as_bytes()).await?;
                writer.flush().await
            }
            #[cfg(windows)]
            Self { writer, .. } => {
                writer.write_all(payload.as_bytes()).await?;
                writer.flush().await
            }
        }
    }

    async fn read_line(&mut self) -> std::io::Result<String> {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        match self {
            #[cfg(unix)]
            Self { reader, .. } => {
                reader.read_line(&mut line).await?;
            }
            #[cfg(windows)]
            Self { reader, .. } => {
                reader.read_line(&mut line).await?;
            }
        }
        Ok(line)
    }
}

#[tokio::test]
async fn malformed_ipc_line_gets_error_response_and_server_keeps_serving() {
    let h = setup(true).await;
    let mut raw = RawConn::connect(&h.temp_socket_path())
        .await
        .expect("raw connect");

    // 畸形 JSON 行 → 错误响应（不崩溃、不断连）。
    raw.write_line("this is not json {{{\n")
        .await
        .expect("write malformed");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read error resp"))
        .expect("error response must be JSON");
    assert_eq!(resp["type"], json!("error"));
    assert!(resp["message"].as_str().is_some());

    // 同一连接继续服务：合法请求正常响应。
    raw.write_line("{\"type\":\"list_sessions\"}\n")
        .await
        .expect("write valid");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], json!("panes"));
    assert_eq!(resp["panes"], json!(["pane-1", "pane-2"]));

    // 服务器整体健康：新连接 + MCP 客户端仍可用。
    let result = call_tool(&h.client, "session.list", json!({})).await;
    assert!(result.structured_content.unwrap().get("panes").is_some());
}

#[tokio::test]
async fn unknown_ipc_request_variant_errors() {
    let h = setup(true).await;
    let mut raw = RawConn::connect(&h.temp_socket_path())
        .await
        .expect("raw connect");
    raw.write_line("{\"type\":\"frobnicate\",\"pane\":\"pane-1\"}\n")
        .await
        .expect("write unknown variant");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("error response must be JSON");
    assert_eq!(resp["type"], json!("error"));
    assert!(resp["message"].as_str().is_some());
}

/// 超长行（> `MAX_LINE_BYTES` = 1 MiB，ipc.rs 私有常量——此处同值硬编码）：
/// `take` 限界读取 → serde 错误路径 → 错误响应，**无悬挂**；连接保持存活，
/// 后续合法请求最终成功（Fix Round 1 item 4）。
///
/// 钉扎当前语义：超限行的**残余字节**（payload_len - 1 MiB）会污染紧随其
/// 后的**一次**读取（该行以错误响应消化）。完整 resync（丢弃至行边界）属
/// Phase 1 候选——见 task-7-report Fix Round 1 节。
#[tokio::test]
async fn oversized_ipc_line_gets_error_response_and_server_keeps_serving() {
    const MAX_LINE_BYTES: usize = 1024 * 1024; // 与 ipc.rs 同值
    let h = setup(true).await;
    let mut raw = RawConn::connect(&h.temp_socket_path())
        .await
        .expect("raw connect");

    // 1 MiB + 1 字节、无换行：服务端 take 限界读满 1 MiB（无分隔符）→
    // serde 失败 → 错误响应（有界，不悬挂）。
    let oversized = "x".repeat(MAX_LINE_BYTES + 1);
    raw.write_line(&oversized).await.expect("write oversized");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read error resp"))
        .expect("error response must be JSON");
    assert_eq!(resp["type"], json!("error"));
    assert!(
        resp["message"]
            .as_str()
            .is_some_and(|m| m.contains("malformed")),
        "超限行应以 malformed 错误表达：{resp}"
    );

    // 残余 1 字节污染紧随的一次读取 → 该行也以错误消化（当前语义，钉扎）。
    raw.write_line("{\"type\":\"list_sessions\"}\n")
        .await
        .expect("write valid #1");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp #1"))
        .expect("response must be JSON");
    assert_eq!(
        resp["type"],
        json!("error"),
        "残余字节污染的一次读取应以错误消化"
    );

    // 同一连接继续服务：下一次合法请求正常响应（无悬挂、无断连）。
    raw.write_line("{\"type\":\"list_sessions\"}\n")
        .await
        .expect("write valid #2");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp #2"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], json!("panes"));
    assert_eq!(resp["panes"], json!(["pane-1", "pane-2"]));
}

#[tokio::test]
async fn client_disconnect_keeps_pending_approval_and_server_healthy() {
    // Review Focus 4：MCP client 中途断开 → 无死锁、pending 审批保留待
    // 决策、服务（IPC + bridge）不阻塞。
    let h = setup(true).await;
    let result = call_tool(
        &h.client,
        "terminal.send_input",
        json!({ "pane": "pane-1", "text": "whoami\n" }),
    )
    .await;
    let approval_id = result
        .structured_content
        .as_ref()
        .and_then(|v| v.get("approval_id").and_then(Value::as_u64))
        .expect("approval_id");

    // 断开：取消 MCP 客户端服务（duplex 关闭 → MCP server 任务结束）。
    // Harness 现实现 Drop（Fix Round 1 item 3）→ 字段不可 move-out，
    // 改用 rmcp 公开 API：cancellation_token(&self).cancel() 取消客户端
    // 服务任务 → 其持有的 duplex 流被丢弃 → 服务端感知 EOF（与 drop 等效）。
    let socket_path = h.temp_socket_path();
    h.client.cancellation_token().cancel();
    h._mcp.abort();

    // pending 审批保留：经原始 IPC（tess CLI 路径）resolve 仍成功并注入。
    resolve_via_ipc(&h.ipc, approval_id, ApprovalDecision::Approve).await;
    assert_eq!(
        h.inputs.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "whoami\n".to_owned())][..],
        "断开后 pending 审批应保留待决策且可 resolve"
    );

    // 服务器健康：新 IPC 连接仍可用。
    let fresh = IpcClient::connect(&socket_path).await.expect("reconnect");
    match fresh
        .request(IpcRequest::ListSessions)
        .await
        .expect("list after disconnect")
    {
        IpcResponse::Panes { panes } => assert_eq!(panes, vec!["pane-1", "pane-2"]),
        other => panic!("expected Panes, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// cfg(unix)：socket 权限 0600
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_permissions_are_0600() {
    use std::os::unix::fs::PermissionsExt;
    let nonce = unique_nonce();
    let path = test_socket_path(&nonce);
    let _server = IpcServer::bind(&path).expect("bind");
    let mode = std::fs::metadata(&path)
        .expect("stat socket")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "socket 权限应为 0600，实际 {mode:o}");
    let _ = std::fs::remove_file(&path);
    // 专属 socket 子目录一并清理（daemon_ui 同模式）。
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

// ---------------------------------------------------------------------------
// harness 辅助：暴露 socket 路径（断开测试复用连接）
// ---------------------------------------------------------------------------

impl Harness {
    fn temp_socket_path(&self) -> PathBuf {
        self.socket_path.clone()
    }
}
