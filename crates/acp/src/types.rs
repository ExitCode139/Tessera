//! T4A 公开 API 类型（brief `Interfaces` 节；SDK 无关的公开契约）。
//!
//! 线格式事实全部来自 T0 spike（`docs/plans/spike-results-phase1.md` §7）：
//! NDJSON 帧、`protocolVersion` 整数（v1 = 1）、`session/update` 判别字段
//! `sessionUpdate`、permission 响应 `{outcome:{outcome:"selected",optionId}}`。
//!
//! 载荷类型（`ContentBlock`/`SessionId`/`RequestId`/`PromptResponse`/fs 与
//! permission 参数）以类型别名复用官方 schema crate 的 v1 类型：零重复代码、
//! serde 线格式无损、字段与协议文档一一对应。若未来更换 SDK，别名是唯一需要
//! 改动的公开面（D8 决策记录于 `crates/acp/Cargo.toml`）。

use serde_json::Value;

/// T0 钉扎的协议版本：ACP v1 = 整数 `1`（spike §7.1；schema
/// `ProtocolVersion(u16)` 线格式为整数）。
pub const PROTOCOL_VERSION: i64 = 1;

/// T0 方法需求清单驱动的客户端能力子集（brief `Interfaces`）。
///
/// 映射到 schema `ClientCapabilities`：`fs_read` → `fs.readTextFile`，
/// `fs_write` → `fs.writeTextFile`，`terminal` → `terminal`（v1 恒 false 亦
/// 可声明；v2 才有 terminal/* 方法）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    /// 客户端支持 `fs/read_text_file`（agent 可请求读取文本文件）。
    pub fs_read: bool,
    /// 客户端支持 `fs/write_text_file`（agent 可请求写入文本文件）。
    pub fs_write: bool,
    /// 客户端支持 `terminal/*` 方法族（ACP v1 无此方法；为 v2 预留）。
    pub terminal: bool,
    /// **客户端本地 hold 策略（T4B；非协议通告能力）**：`true` 时
    /// `fs/write_text_file` 不自动履约，而是暂存 responder 并经
    /// [`AgentRequest::FsWrite`] 转发，由宿主经审批 bridge 决议后调用
    /// [`AcpClient::respond_fs_write`] 履约（写盘 + 应答）。`false`（默认）
    /// 保持 T4A 行为：能力通告即自动写盘应答。
    ///
    /// 仅在 `fs_write = true` 有意义（`fs_write = false` 时写请求已被 -32601
    /// 拒绝，hold 无从谈起）。T4B 宿主置 `true` 以走审批门；T4A 默认 `false`
    /// （既有自动履约测试零回归）。见 task-4B-report.md「解释性决策」。
    pub fs_write_approval: bool,
}

// ---------------------------------------------------------------------------
// schema 类型别名（公开 API 名称按 brief；线格式 = 官方 v1 schema）
// ---------------------------------------------------------------------------

/// ACP 会话 ID（schema `SessionId(Arc<str>)`，camelCase 线格式）。
pub type SessionId = agent_client_protocol::v1::schema::SessionId;
/// JSON-RPC 请求 ID（schema `RequestId`：null / 整数 / 字符串）。
pub type RequestId = agent_client_protocol::v1::schema::RequestId;
/// prompt / update 内容块（schema `ContentBlock`：text/image/audio/…）。
pub type ContentBlock = agent_client_protocol::v1::schema::ContentBlock;
/// `session/prompt` 响应（schema `PromptResponse`：`stopReason` + usage）。
pub type PromptResponse = agent_client_protocol::v1::schema::PromptResponse;
/// `session/prompt` 停止原因（schema `StopReason`：end_turn/max_tokens/…）。
pub type StopReason = agent_client_protocol::v1::schema::StopReason;
/// agent 侧能力通告（initialize 响应；schema `AgentCapabilities`）。
pub type AgentCapabilities = agent_client_protocol::v1::schema::AgentCapabilities;
/// `session/update` 载荷判别枚举（schema `SessionUpdate`，`#[non_exhaustive]`）。
pub type SessionUpdate = agent_client_protocol::v1::schema::SessionUpdate;
/// `session/update` 通知完整载荷（sessionId + update + _meta）。
pub type SessionNotification = agent_client_protocol::v1::schema::SessionNotification;

/// `fs/read_text_file` 请求参数（brief 名；= schema `ReadTextFileRequest`：
/// sessionId/path/line?/limit?）。
pub type FsReadTextFileParams = agent_client_protocol::v1::schema::ReadTextFileRequest;
/// `fs/write_text_file` 请求参数（brief 名；= schema `WriteTextFileRequest`：
/// sessionId/path/content）。
pub type FsWriteTextFileParams = agent_client_protocol::v1::schema::WriteTextFileRequest;
/// `session/request_permission` 请求参数（brief 名；= schema
/// `RequestPermissionRequest`：sessionId/toolCall/options）。
pub type RequestPermissionParams = agent_client_protocol::v1::schema::RequestPermissionRequest;
/// 工具种类（schema `ToolKind`；T4B 宿主分类输入：`Execute` → 终端注入类
/// 权限请求）。线格式 snake_case；`#[non_exhaustive]` + 未知值落 `Other`。
pub type ToolKind = agent_client_protocol::v1::schema::ToolKind;
/// MCP stdio server 环境变量（schema `EnvVariable`：camelCase `{name, value}`
/// + 可选 `_meta`；T8 `McpServerStdioSpec::env` 元素）。
pub type McpEnvVariable = agent_client_protocol::v1::schema::EnvVariable;
/// 权限选项种类（schema `PermissionOptionKind`；T4B 决策映射：approve →
/// `AllowOnce`/`AllowAlways`，reject → `RejectOnce`/`RejectAlways`）。
pub type PermissionOptionKind = agent_client_protocol::v1::schema::PermissionOptionKind;

// ---------------------------------------------------------------------------
// 库自定义类型
// ---------------------------------------------------------------------------

/// `initialize` 成功结果（版本协商后）。
#[derive(Debug, Clone)]
pub struct InitializeResult {
    /// agent 选定的协议版本（本库只接受 [`PROTOCOL_VERSION`]；其余 →
    /// [`AcpError::Version`](crate::AcpError::Version)）。
    pub protocol_version: i64,
    /// agent 通告的名称（`agentInfo.name`；可缺省）。
    pub agent_name: Option<String>,
    /// agent 通告的版本（`agentInfo.version`；可缺省）。
    pub agent_version: Option<String>,
    /// agent 能力通告（load_session/prompt_capabilities/…）。
    pub agent_capabilities: AgentCapabilities,
}

/// MCP stdio server 规格（T8：[`AcpClient::new_session_with_mcp`] 输入）。
///
/// 线形态 = schema `McpServer::Stdio`（untagged `{name, command, args, env}`，
/// camelCase）；T0 spike §4.2 实证 OpenCode 经 `session/new` `mcpServers`
/// 接收 stdio MCP server（"All Agents MUST support this transport"）。
/// T8 A/B treatment 臂（OpenCode）经此投递 tessera MCP server。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStdioSpec {
    /// 人类可读名称（agent 侧工具命名空间前缀）。
    pub name: String,
    /// MCP server 可执行文件（绝对路径或 PATH 可解析名）。
    pub command: String,
    /// 命令行参数（如 `["--socket", "<nonce>", "mcp"]`）。
    pub args: Vec<String>,
    /// 环境变量（可空；schema `EnvVariable` 线形态 `{name, value}`）。
    pub env: Vec<McpEnvVariable>,
}

/// agent → client 入站请求（`agent_requests()` 流）。
///
/// 与 brief 字面枚举的偏差（已记录于 task-4A-report.md）：每个变体前置
/// `RequestId`——brief 的 `Permission(RequestPermissionParams)` 不含请求 ID，
/// 而 `respond_permission(request_id, …)` 必须拿到 ID 才能往返；ID 是 JSON-RPC
/// 信封层字段，schema 参数类型不携带。
///
/// 库侧行为（brief 未逐一定，见 report「解释性决策」）：
/// - `FsRead`/`FsWrite`：送达本流供观测，同时库自动执行文件 IO 并应答
///   （能力通告了 fs_read/fs_write 就必须真实履约，否则 agent 挂起）。
///   **FsRead scope 门（fix round Important 2）**：[`AcpClient::spawn_with_fs_read_root`]
///   设置 root 后，越界读 → 错误应答（不读盘），观测副本携带拒绝原因。
/// - `Permission`：送达本流，responder 暂存；由 `respond_permission` 应答。
/// - `Terminal`/`Other`：送达本流后以 `-32601 method not found` 应答
///   （v1 client 无对应处理方法；agent 不应期待结果）。
#[derive(Debug, Clone)]
// 变体尺寸由 schema DTO 决定（Permission ~472B vs 次大 ~168B）；枚举按值经
// channel 传递、频率低（入站请求级），boxing 会损害公共 API ergonomics 且
// 增加每请求分配——保持平铺。
#[allow(clippy::large_enum_variant)]
pub enum AgentRequest {
    /// `fs/read_text_file`（库已自动读取文件并应答；本条为观测副本）。
    /// 第三字段 = `fs_read_root` scope 判定（fix round Important 2）：
    /// `Some(reason)` = 越界（库以错误应答拒绝、**未读盘**——marker 内容
    /// 未离箱）；`None` = 范围内（或 root 未设置 = 不限制）。宿主审计据此
    /// 诚实记录 allow/deny。
    FsRead(RequestId, FsReadTextFileParams, Option<String>),
    /// `fs/write_text_file`（库已自动写入文件并应答；本条为观测副本）。
    FsWrite(RequestId, FsWriteTextFileParams),
    /// `session/request_permission`（待 `respond_permission` 应答）。
    Permission(RequestId, RequestPermissionParams),
    /// `terminal/*`（v1 未定义；已以 -32601 应答）。
    Terminal(RequestId, Value),
    /// 其他未知方法（method 名 + 原始 params；已以 -32601 应答）。
    Other(RequestId, String, Value),
}

impl AgentRequest {
    /// 入站请求的 JSON-RPC ID（`respond_permission` 等回调用）。
    #[must_use]
    pub fn request_id(&self) -> &RequestId {
        match self {
            Self::FsRead(id, _, _) => id,
            Self::FsWrite(id, _) => id,
            Self::Permission(id, _) => id,
            Self::Terminal(id, _) => id,
            Self::Other(id, _, _) => id,
        }
    }
}

/// agent → client 入站通知（`updates()` 流）。
///
/// T0 handoff 关注点 #2：未知 `sessionUpdate` 判别类型必须容忍、绝不 panic——
/// 解析失败的 `session/update` 落入 [`ServerNotification::UnknownUpdate`]。
#[derive(Debug, Clone)]
// 同 AgentRequest：Update 变体承载 schema SessionNotification（~592B），
// 尺寸由 schema 决定；channel 传递频率低，boxing 损害 ergonomics。
#[allow(clippy::large_enum_variant)]
pub enum ServerNotification {
    /// `session/update`，`sessionUpdate` 判别类型可解析（schema 已知变体）。
    Update(SessionNotification),
    /// `session/update`，`sessionUpdate` 判别类型未知（前向兼容）；携带原始
    /// params JSON。
    UnknownUpdate(Value),
    /// 其他方法的通知（如 `session/info` 扩展）；携带 method 名与原始 params。
    Other(String, Value),
}

impl ServerNotification {
    /// 本通知关联的会话 ID（无法解析时 `None`）。
    #[must_use]
    pub fn session_id(&self) -> Option<SessionId> {
        match self {
            Self::Update(n) => Some(n.session_id.clone()),
            Self::UnknownUpdate(params) => params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(SessionId::new),
            Self::Other(_, params) => params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(SessionId::new),
        }
    }
}
