//! 守护进程 IPC：行协议 server/client（设计文档 §3.1 controller-first、§9.3）。
//!
//! **线协议**：serde JSON，一行一个对象，`\n` 分隔（[`IpcRequest`] /
//! [`IpcResponse`]，`type` 字段判别）。客户端同一连接上**同步**请求-响应
//! （写一行 → 读一行）；[`IpcClient`] 内部 [`Mutex`] 串行化，支持多任务
//! 共享（Clone + Send + Sync）。单行读取上限 [`MAX_LINE_BYTES`]（防御性
//! 边界；同用户进程属信任边界，§4.6 基线）。
//!
//! **传输**：Unix socket（CI ubuntu/macos 运行时验证）/ Windows 命名管道
//! （本地即运行；`\\.\pipe\tessera-tessd` 无每用户成分 + ACL 加固属
//! Phase 1，见 task-7 报告 R14）。socket 权限 `0600` + 用户私有目录
//! （brief IPC 安全）。**无网络监听**（§9.3：仅本地 IPC）。
//!
//! **并发模型（controller note 2，Task 7 架构决策）**：
//! - **单一 owning task** 持有 [`ApprovalBridge`]（内含后端 + 审计）：全部
//!   请求经有界 mpsc 通道路由到该任务**串行**处理——一个 bridge、一个审计
//!   日志、决策串行（安全不变量）。连接任务（每连接一个，Send）只读写
//!   流并经通道投递请求 / 接收响应（oneshot）。
//! - owning task 可 `tokio::spawn` 的前提是 [`SessionBackend`] 满足 `Send`
//!   supertrait（controller note 2b 的最小契约扩展；单拥有者模型，不要求
//!   `Sync`）。纯 note 2a（LocalSet + spawn_local）被否：嵌套 LocalSet 语义
//!   不确定且守护进程接线处负担重。
//! - 慢请求（如 resolve 等待注入）阻塞同一 bridge 上的后续请求——串行
//!   模型的固有代价，Phase 0 可接受（本地 IPC，P95 < 300 ms 余量充足）。
//!
//! **断开处理（Review Focus 4）**：客户端掉线 → 连接任务在下次读/写时
//! 感知并关闭；已投递到 owning task 的在途请求**运行至完成**（副作用已
//! 发生：pending 审批保留待决策），响应写入失败即丢弃——无死锁、无泄漏、
//! 总线不阻塞（T7 无总线交互）。在途请求的**取消**（断开即跳过未处理
//! 请求）需要取消信道，属 Phase 1 候选——已记录。
//!
//! **审计（P4 / §9.1，Task 1 v2）**：只读工具调用（`session.list` /
//! `terminal.read_scrollback` / `approval.list`）由 owning task 经
//! [`ApprovalBridge::log_tool_call`] 写 v2 ToolCall 记录（哈希链 + 脱敏）；
//! `terminal.send_input` 的审计由 bridge 的 pending / 决策记录覆盖
//! （不重复）。**单写者链**：serve 接收调用方打开的**唯一**
//! [`AuditChainLog`]（bridge 独占）——审批记录与工具调用记录同一日志串行
//! 写入，seq / 哈希不分叉。审计写失败 → fail-closed 拒绝调用（与 R15 同一
//! 哲学）。
//!
//! **allow_injection（§9.5）**：[`ServeOptions::allow_injection`] = false
//! 时 [`IpcRequest::RequestInjection`] 一律拒绝（defense in depth；MCP 侧
//! 另经 [`crate::mcp`] 的 Hello 握手不注册 send_input 工具）。
//!
//! **Hello 握手**：[`IpcRequest::Hello`] → [`IpcResponse::Hello`] 携带
//! IPC 协议版本与 `allow_injection`——MCP server 据此门控工具注册
//! （brief §9.5：注册以**守护进程**的 flag 为准，而非代理自身的 flag）。

use std::collections::HashSet;
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::ApprovalDecision;
use crate::audit_v2::AuditChainLog;
use crate::bridge::{
    AgentSource, ApprovalBridge, ApprovalId, PendingApprovalSummary, RequestError,
};
use session::SessionBackend;

/// IPC 线协议版本（Hello 握手交换；不匹配 → MCP server 拒绝启动）。
///
/// v2（T2，R22 先例：形状变更 = breaking，additive 臂不 bump）：
/// `Scrollback` 响应追加 `truncated`（淘汰诚实标记）+ `ReadScrollback`
/// 从结构化错误 stub 转为真实读取（R17 关闭）。树内客户端（tessd mcp /
/// tess CLI / 测试 harness）随本任务同批更新。
///
/// T9（pane 租约）：`PaneForceTake` / `PaneForceTaken` 变体为 **additive**
/// （新判别值，既有变体线字节不变）——版本保持 2（R22 先例同一约定）。
pub const IPC_PROTOCOL_VERSION: u32 = 2;

/// 请求通道容量：有界（背压）；owning task 串行消费，容量只影响排队深度。
const REQUEST_CHANNEL_CAPACITY: usize = 64;

/// 单行读取上限（1 MiB）：防御性边界——畸形/恶意超长行不会耗尽内存。
/// 覆盖 scrollback 响应（T2 兑现：dispatch 经 [`fit_scrollback_response`]
/// 将 Scrollback 响应封顶至本界限内——超限丢弃最旧行 + 诚实 truncated）。
const MAX_LINE_BYTES: u64 = 1024 * 1024;

/// 连接任务 → owning task 的消息：请求 + 响应回信道。
type IpcMessage = (IpcRequest, oneshot::Sender<IpcResponse>);

// ---------------------------------------------------------------------------
// 线协议类型
// ---------------------------------------------------------------------------

/// IPC 请求（client → daemon）。`type` 字段判别（snake_case）。
///
/// `ResolveApproval` / `ListPendingApprovals` 供 `tess` CLI 使用（Task 8）
/// ——MCP 工具面**无** resolve / pending 列表入口（brief：最小工具面）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    /// 握手：返回协议版本 + `allow_injection`（§9.5 门控依据）。
    Hello,
    /// 列出可见 pane（MCP `session.list`）。
    ListSessions,
    /// 读取 pane scrollback（MCP `terminal.read_scrollback`）。
    /// `range` = 末尾 N 行（`None` = 全部可用；`Some(0)` = 畸形 → Error）。
    /// T2/R17：经 [`ServeOptions::scrollback`] 真实读取（ring buffer）；
    /// 未知 pane → [`IpcResponse::Error`]。
    ReadScrollback { pane: String, range: Option<u64> },
    /// 请求注入（MCP `terminal.send_input`，经 bridge 审批，不直接注入）。
    RequestInjection { pane: String, text: String },
    /// 用户对审批作出决策（tess CLI 路径）。
    ResolveApproval { id: u64, decision: ApprovalDecision },
    /// 列出 pending 审批（tess CLI `approve list`，Task 8/R16）。只读；
    /// 审计约定与其余只读臂一致（owning task 经 bridge 写 v2 ToolCall
    /// 记录，fail-closed 次序）。brief 的 `approve list` 需求在 T7 线协议上
    /// 不可实现（无 list-pending 变体 + bridge pending 表私有）——本变体
    /// 为 controller 批准的最小协议扩展。
    ListPendingApprovals,
    /// 索引查询（T3；MCP `index.files` / `index.symbols` / `index.grep`）。
    /// `kind` 判别查询类型；`pattern` = 查询词（symbols/grep = 子串，files =
    /// glob）；`limit` = 命中上限（响应行预算保护）。经
    /// [`ServeOptions::index`]（源未配置 → 结构化错误）。
    IndexQuery {
        kind: IndexQueryKind,
        pattern: String,
        limit: usize,
    },
    /// 仓库状态现场查询（T3；MCP `index.repo_state` + tess CLI）。无缓存
    /// （Review Focus #4：dirty/commit/branch-switch 即时反映）。
    RepoState,
    /// 联合事件查询（T3；MCP `context.joint_events`）。`pane` / `since`
    /// 过滤（[`JointSource::query`]）。经 [`ServeOptions::joint`]。
    JointEvents {
        pane: Option<String>,
        since: Option<u64>,
    },
    /// 索引状态（tess CLI `index status`）：files/symbols/last_scan/root。
    IndexStatus,
    /// 索引全量重建（tess CLI `index rebuild`）：触发 full_scan，返回统计。
    IndexRebuild,
    /// 列出运行中 agent（T4B；tess CLI `agent list`）。经
    /// [`ServeOptions::agents`]（[`AgentControlSource`]）；无源 → 空列表
    /// （合法查询，零 agent——CLI "no agents"，非错误）。
    AgentList,
    /// 停止 agent（T4B；tess CLI `agent stop <id>`）。**异步**：停止请求
    /// 送达 agent 宿主即返回（[`IpcResponse::AgentStopped`]）；优雅关闭
    /// （ACP shutdown / 树 kill）由宿主任务执行。未知 id → 源错误映射
    /// [`IpcResponse::Error`]。
    AgentStop { id: String },
    /// 向 agent 发送 prompt（T4B；tess CLI `agent prompt <id> <text>` +
    /// e2e 驱动）。**异步**：接受即返回（[`IpcResponse::AgentPromptAccepted`]）；
    /// prompt 执行归 agent 宿主常驻任务（响应不等待 prompt 完成——owning
    /// task 串行语义不可被长任务阻塞）。审计内容边界（§9.2 保守）：
    /// prompt 文本**不进**工具调用审计（args 只携带 id）。
    AgentPrompt { id: String, text: String },
    /// 上下文组装（T5；MCP `context.assemble { layer }` + 静态 resource
    /// `tessera://context/static` 同源臂——D16 双通道）。`layer` 判别静态/
    /// 动态层。经 [`ServeOptions::context`]（[`ContextSource`]；未配置 →
    /// 结构化错误，**审计仍写**——fail-closed P4 含错误路径）。D15 预算：
    /// 源侧强制（[`ContextSource::assemble`] 返回 `truncated`）；dispatch
    /// 把截断标记写入 v2 ToolCall 审计注记（`budget_exceeded`）。
    ContextAssemble { layer: ContextLayerDto },
    /// 会话归档（T5；MCP `context.archive`——持久层）。源侧写盘（markdown +
    /// sidecar jsonl）→ [`IpcResponse::ContextArchived`]。审计先于盘写
    /// （fail-closed：审计写失败 → 无盘写、诚实错误）。
    ContextArchive,
    /// 归档恢复（T5；MCP `context.restore { path }`）。`path` = 归档 sidecar
    /// （或其父目录——源侧归一）。完整性校验经源侧 sha256 锚（库 API 语义；
    /// path-only 调用方的锚 = 文件自洽——见 task-5-report 诚实边界）。
    ContextRestore { path: String },
    /// 用户强占 pane 租约（T9/D14；tess CLI `tess pane force-take <pane>`）。
    /// holder 固定 `"user"`（CLI 无身份——用户优先级是设计决策，非请求
    /// 参数；dispatch 臂记录 ToolCall 审计）。**立即生效**：原持有者后续
    /// 注入请求被拒（[`crate::bridge::LeaseError::Held`]）；既有 pending
    /// 审批**不作废**（用户 approve 决策即用户意志）。daemon 未接租约门 →
    /// [`IpcResponse::Error`]（诚实：不伪造强占成功）。
    PaneForceTake { pane: String },
}

/// 索引查询类型（[`IpcRequest::IndexQuery`] 判别；T3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexQueryKind {
    /// 文件 glob 查询（`index.files`）。
    Files,
    /// 符号子串查询（`index.symbols`）。
    Symbols,
    /// 正文 grep（`index.grep`）。
    Grep,
}

/// IPC 响应（daemon → client）。`type` 字段判别。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    /// Hello 握手响应。`tool_groups`（T5，additive——R22 版本保持 2）=
    /// 守护进程 [`ToolPolicy`] 的 opt-in 组（Core 隐含不传达；MCP server
    /// 据此门控 index.* / context.archive/restore 注册）。`serde(default)`：
    /// 旧 daemon（无字段）→ 空集（容错读取）。
    Hello {
        version: u32,
        allow_injection: bool,
        #[serde(default)]
        tool_groups: Vec<ToolGroup>,
    },
    /// [`IpcRequest::ListSessions`] 成功：pane 列表。
    Panes { panes: Vec<String> },
    /// [`IpcRequest::ReadScrollback`] 成功：scrollback 行 + 诚实截断标记
    /// （T2 v2：`truncated` = 曾有字节被淘汰 OR range 超出可用；行预算封顶
    /// 见 [`fit_scrollback_response`]）。
    Scrollback { lines: Vec<String>, truncated: bool },
    /// [`IpcRequest::RequestInjection`] 成功：pending 审批 id（未注入）。
    ApprovalCreated { id: u64 },
    /// [`IpcRequest::ResolveApproval`] 成功。
    Resolved,
    /// [`IpcRequest::ListPendingApprovals`] 成功：pending 审批摘要
    /// （id 升序）。命令文本进入**响应**是合法的（CLI 需展示用户批准
    /// 什么）——审计内容边界（§9.2）由只读臂的 v2 ToolCall 记录约定
    /// 独立维持（审计记录绝不携带命令文本）。
    PendingApprovals {
        approvals: Vec<PendingApprovalSummary>,
    },
    /// [`IpcRequest::IndexQuery`] 成功（T3）：`kind` 决定 `hits` 载荷形态
    /// （Files → 路径串；Symbols → [`SymbolHitDto`]；Grep → [`LineHitDto`]）。
    /// 统一变体 + 判别字段（agent 按请求 kind 解读）。`truncated` = 响应经
    /// 行预算封顶（[`fit_index_results`] 自**首个命中**起保留至预算——索引
    /// 命中无时间序，FIRST-to-budget 确定性选择；诚实标记，仿
    /// [`IpcResponse::Scrollback`] / [`IpcResponse::JointEventsResponse`]）。
    IndexResults {
        kind: IndexQueryKind,
        hits: Vec<IndexHitDto>,
        /// 行预算封顶标记（fix round Important 2：超限丢弃更旧命中——
        /// additive 字段，协议版本保持 2（R22））。
        truncated: bool,
    },
    /// [`IpcRequest::RepoState`] 成功（T3）：现场仓库状态（无缓存）。
    RepoStateInfo { state: RepoStateDto },
    /// [`IpcRequest::JointEvents`] 成功（T3）：联合事件（升序）。`truncated`
    /// = 响应经行预算封顶（[`fit_joint_events_response`] 自最旧丢弃——诚实
    /// 标记，仿 [`IpcResponse::Scrollback`]）。
    JointEventsResponse {
        events: Vec<JointEventDto>,
        truncated: bool,
    },
    /// [`IpcRequest::IndexStatus`] 成功（tess CLI `index status`）。
    IndexStatusResponse { status: IndexStatusDto },
    /// [`IpcRequest::IndexRebuild`] 成功（tess CLI `index rebuild`）。
    IndexRebuildResponse { stats: ScanStatsDto },
    /// [`IpcRequest::AgentList`] 成功（T4B）：运行中 agent 摘要（id 升序由
    /// 源侧保证；daemon 接线 = 注册表快照）。
    AgentList { agents: Vec<AgentInfoDto> },
    /// [`IpcRequest::AgentStop`] 成功（T4B）：停止请求已送达宿主（异步——
    /// agent 退出由宿主任务执行；本响应不等待退出完成）。
    AgentStopped,
    /// [`IpcRequest::AgentPrompt`] 成功（T4B）：prompt 请求已接受（异步——
    /// 执行归宿主常驻任务；本响应不等待 prompt 完成）。
    AgentPromptAccepted,
    /// [`IpcRequest::ContextAssemble`] 成功（T5）：组装切片（D15 预算已在
    /// 源侧强制——`slice.truncated` 诚实标记透传；MCP resource 与
    /// `context.assemble` 工具同源等价）。
    ContextAssembled { slice: AssembledSliceDto },
    /// [`IpcRequest::ContextArchive`] 成功（T5）：归档引用（sidecar 路径 +
    /// sha256 + 计数——MCP `context.archive` 透传）。
    ContextArchived { archive: ArchiveRefDto },
    /// [`IpcRequest::ContextRestore`] 成功（T5）：恢复上下文（计数 +
    /// blocks/joints；行预算封顶 [`fit_restored_response`]——自最旧丢弃，
    /// 诚实 `truncated`，仿 [`IpcResponse::JointEventsResponse`]）。
    ContextRestored {
        block_count: u64,
        event_count: u64,
        blocks: Vec<CommandBlockDto>,
        joints: Vec<JointEventDto>,
        truncated: bool,
    },
    /// [`IpcRequest::PaneForceTake`] 成功（T9/D14）：用户已接管 `pane` 租约
    /// （holder = `"user"`；立即生效——原持有者后续请求被拒）。
    PaneForceTaken { pane: String },
    /// 操作被拒绝 / 失败（消息说明原因）。畸形请求行亦回此变体
    /// （服务器继续服务，R7）。
    Error { message: String },
}

/// agent 运行状态（[`AgentInfoDto::state`]；T4B）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStateDto {
    /// 运行中（initialize + new_session 完成，常驻循环活跃）。
    Running,
    /// 停止中（[`IpcRequest::AgentStop`] 已送达，宿主执行优雅关闭）。
    Stopping,
}

/// 运行中 agent 摘要（[`IpcResponse::AgentList`] 载荷；T4B）。
///
/// `command` = 解析后的命令行（命令 + 参数 join；展示用途——与审计内容
/// 边界无关：agent 控制臂的审计 args 只携带 id）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfoDto {
    /// agent 实例 id（daemon 注册表键；`tess agent stop <id>` 消费）。
    pub id: String,
    /// CLI 类别（`pi-acp` / `opencode` / `custom`）。
    pub cli: String,
    /// 解析后的命令行（展示）。
    pub command: String,
    /// ACP 会话 id（new_session 后）；未建立 → `None`。
    pub session: Option<String>,
    /// 运行状态。
    pub state: AgentStateDto,
}

/// agent 控制源（T4B）：daemon 侧 agent 宿主实现（tessd 的
/// `agent_host::AgentHost`——protocol 不依赖 tessd，经本 trait 解耦，
/// 与 [`ScrollbackSource`] / [`IndexSource`] 同一模式）；IPC server 经
/// [`ServeOptions::agents`] 持有，[`IpcRequest::AgentList`] /
/// [`IpcRequest::AgentStop`] / [`IpcRequest::AgentPrompt`] 时调用。
///
/// **同步方法**（与 [`ScrollbackSource`] / [`IndexSource`] / [`JointSource`]
/// 同一约定）：实现侧状态经 `Mutex` 守卫（临界区 = 注册表快照 / 命令投递，
/// 无 await 持有）；stop/prompt 为**投递语义**（unbounded mpsc 命令通道——
/// 宿主任务异步执行关闭/prompt），IPC owning task 不等待宿主完成（串行
/// 语义不被长任务阻塞）。`Send + Sync + 'static`：owning task 经 `Arc`
/// 持有（R9 单拥有者模型兼容）。
pub trait AgentControlSource: Send + Sync + 'static {
    /// 运行中 agent 摘要列表（注册表快照；空 = 无 agent）。
    fn list(&self) -> Vec<AgentInfoDto>;

    /// 请求停止 agent `id`（投递语义）。Err = 源拒绝（未知 id 等——
    /// dispatch 映射 [`IpcResponse::Error`]）。
    fn stop(&self, id: &str) -> Result<(), String>;

    /// 向 agent `id` 发送 prompt `text`（投递语义；执行归宿主）。Err =
    /// 源拒绝（未知 id / prompt 在途等——dispatch 映射
    /// [`IpcResponse::Error`]）。
    fn prompt(&self, id: &str, text: &str) -> Result<(), String>;
}

/// IPC 错误（client 侧）：传输 / 对端拒绝 / 线格式违例。
#[derive(Debug)]
pub enum IpcError {
    /// 传输 IO 失败（连接断开、读写失败等）。
    Io(io::Error),
    /// 对端返回 [`IpcResponse::Error`]（操作被拒绝 / 失败）。
    Remote(String),
    /// 线格式违例（无法解析的响应行等）。
    Protocol(String),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "ipc io error: {e}"),
            Self::Remote(m) => write!(f, "{m}"),
            Self::Protocol(p) => write!(f, "ipc protocol error: {p}"),
        }
    }
}

impl std::error::Error for IpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Remote(_) | Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for IpcError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Hello 握手结果（[`IpcClient::hello`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHello {
    /// IPC 线协议版本。
    pub version: u32,
    /// 守护进程是否以 `--allow-injection` 启动（§9.5 门控依据）。
    pub allow_injection: bool,
    /// 守护进程 [`ToolPolicy`] 的 opt-in 组（T5；MCP server 据此门控
    /// index.* / context.archive/restore 注册——R21 行为变更的握手承载）。
    /// `serde(default)`：旧 daemon 线（无字段）→ 空集（容错）。
    pub tool_groups: Vec<ToolGroup>,
}

// ---------------------------------------------------------------------------
// client
// ---------------------------------------------------------------------------

/// 客户端连接（平台特定流的读写半）。
enum Conn {
    #[cfg(unix)]
    Unix {
        reader: BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>,
        writer: tokio::io::WriteHalf<tokio::net::UnixStream>,
    },
    #[cfg(windows)]
    Windows {
        reader: BufReader<tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>>,
        writer: tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
    },
}

impl Conn {
    async fn write_line(&mut self, line: &str) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix { writer, .. } => {
                writer.write_all(line.as_bytes()).await?;
                writer.flush().await
            }
            #[cfg(windows)]
            Self::Windows { writer, .. } => {
                writer.write_all(line.as_bytes()).await?;
                writer.flush().await
            }
        }
    }

    /// 读一行（含 `\n`）；返回 0 = 对端关闭。上限 [`MAX_LINE_BYTES`]。
    async fn read_line(&mut self, buf: &mut String) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix { reader, .. } => reader.take(MAX_LINE_BYTES).read_line(buf).await,
            #[cfg(windows)]
            Self::Windows { reader, .. } => reader.take(MAX_LINE_BYTES).read_line(buf).await,
        }
    }
}

/// IPC 客户端：连接守护进程端点，同步请求-响应。
///
/// Clone 共享同一连接（[`Mutex`] 串行化）；Send + Sync——MCP 工具 handler
/// （rmcp 要求 Send + Sync）可持有。
#[derive(Clone)]
pub struct IpcClient {
    conn: Arc<Mutex<Conn>>,
}

#[cfg(unix)]
async fn connect_platform(path: &Path) -> io::Result<Conn> {
    let stream = tokio::net::UnixStream::connect(path).await?;
    let (read, write) = tokio::io::split(stream);
    Ok(Conn::Unix {
        reader: BufReader::new(read),
        writer: write,
    })
}

#[cfg(windows)]
async fn connect_platform(path: &Path) -> io::Result<Conn> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let pipe = ClientOptions::new().open(path)?;
    let (read, write) = tokio::io::split(pipe);
    Ok(Conn::Windows {
        reader: BufReader::new(read),
        writer: write,
    })
}

impl IpcClient {
    /// 连接 `path` 处的守护进程 IPC 端点（unix socket / Windows 命名管道）。
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let conn = connect_platform(path.as_ref()).await?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// 发送一个请求并等待响应（串行化：同一连接同一时刻一个在途请求）。
    ///
    /// 对端 [`IpcResponse::Error`] 映射为 [`IpcError::Remote`]；传输失败
    /// → [`IpcError::Io`]；响应行无法解析 → [`IpcError::Protocol`]。
    pub async fn request(&self, req: IpcRequest) -> Result<IpcResponse, IpcError> {
        let mut conn = self.conn.lock().await;
        let mut line = serde_json::to_string(&req)
            .map_err(|e| IpcError::Protocol(format!("serialize request: {e}")))?;
        line.push('\n');
        conn.write_line(&line).await?;

        let mut resp_line = String::new();
        let n = conn.read_line(&mut resp_line).await?;
        if n == 0 {
            return Err(IpcError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon closed the IPC connection",
            )));
        }
        let resp: IpcResponse = serde_json::from_str(resp_line.trim())
            .map_err(|e| IpcError::Protocol(format!("malformed response line: {e}")))?;
        match resp {
            IpcResponse::Error { message } => Err(IpcError::Remote(message)),
            other => Ok(other),
        }
    }

    /// Hello 握手：协议版本 + `allow_injection`（§9.5 门控依据）+
    /// `tool_groups`（T5 opt-in 组）。
    pub async fn hello(&self) -> Result<ServerHello, IpcError> {
        match self.request(IpcRequest::Hello).await? {
            IpcResponse::Hello {
                version,
                allow_injection,
                tool_groups,
            } => Ok(ServerHello {
                version,
                allow_injection,
                tool_groups,
            }),
            other => Err(IpcError::Protocol(format!(
                "expected Hello response, got {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// server
// ---------------------------------------------------------------------------

/// [`IpcServer::serve`] 选项。
#[derive(Clone)]
pub struct ServeOptions {
    /// 工具策略（T5——**注入门单一来源**：原 `allow_injection` 字段并入
    /// [`ToolPolicy::allow_injection`]；opt-in 组经 [`ToolPolicy::enabled`]
    /// 承载，Hello 握手传达，MCP 侧据此门控注册）。
    ///
    /// 注：本字段为 trait object → `ServeOptions` 不再派生 `Debug`
    /// （`dyn ScrollbackSource` 非 Debug；Clone 保留）。
    pub tool_policy: ToolPolicy,
    /// 审计 `agent` 标签（工具调用记录 + bridge 注入记录共用）。
    /// 实例级标签——逐调用身份（peer credential）属 Phase 1。
    pub agent: String,
    /// Scrollback 读取源（T2/R17）：daemon 接线 `tessd::scrollback` 的共享
    /// store（[`SharedScrollbackStore`] 适配器——protocol 不认识具体 store
    /// 类型，经本 trait 解耦）。`None` → [`IpcRequest::ReadScrollback`]
    /// 返回结构化错误（源未配置；诚实报告，不伪造内容）。
    pub scrollback: Option<Arc<dyn ScrollbackSource>>,
    /// 索引源（T3）：daemon 接线 `context::index::RepoIndex`（经 workspace_root
    /// 配置 + 适配器）。`None`（未配置 `--workspace`）→ 索引请求返回结构化
    /// 错误（"workspace not configured"——诚实报告，不伪造）。
    pub index: Option<Arc<dyn IndexSource>>,
    /// 联合事件源（T3）：daemon 接线 `context::joint::JointStore`（collector
    /// 喂事件）。`None` → [`IpcRequest::JointEvents`] 返回结构化错误。
    pub joint: Option<Arc<dyn JointSource>>,
    /// agent 控制源（T4B）：daemon 接线 `tessd::agent_host::AgentHost`
    /// （`--agent` 注册表）。`None` → [`IpcRequest::AgentList`] 返回空列表
    /// （合法查询，零 agent）；[`IpcRequest::AgentStop`] /
    /// [`IpcRequest::AgentPrompt`] 返回结构化错误（控制操作无对象）。
    pub agents: Option<Arc<dyn AgentControlSource>>,
    /// 上下文源（T5）：daemon 接线 `context::assemble::ContextAssembler` +
    /// `context::scratch`（经 workspace 索引/联合事件/scrollback 存储）。
    /// `None` → [`IpcRequest::ContextAssemble`] / [`IpcRequest::ContextArchive`]
    /// / [`IpcRequest::ContextRestore`] 返回结构化错误（**审计仍写**——
    /// fail-closed P4 含错误路径；诚实报告，不伪造内容）。
    pub context: Option<Arc<dyn ContextSource>>,
}

/// Scrollback 读取结果（[`ScrollbackSource::read`] 返回）：行集 + 诚实
/// 截断标记（真值表由 store 侧钉扎：曾有字节被淘汰 OR range 超出可用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollbackLines {
    /// 行集（store 侧行切分语义）。
    pub lines: Vec<String>,
    /// `true` = 读取不完整（淘汰/range 超出）——MCP 工具面透传。
    pub truncated: bool,
}

/// Scrollback 读取源（T2/R17）：scrollback 存储侧实现；IPC server 经
/// [`ServeOptions::scrollback`] 持有，[`IpcRequest::ReadScrollback`] 时调用。
///
/// 同步读取（store 经 `Mutex` 守卫，临界区 = 复制；无 await 持有）。
/// `Send + Sync + 'static`：owning task 经 `Arc` 持有（R9 单拥有者模型兼容；
/// 不要求 store 内部任何异步能力）。
pub trait ScrollbackSource: Send + Sync + 'static {
    /// 读取 `pane` 的行集（`range` = 末尾 N 行；`None` = 全部可用）。
    /// 返回 `None` = 未知 pane（dispatch 映射 [`IpcResponse::Error`]）。
    fn read(&self, pane: &str, range: Option<u64>) -> Option<ScrollbackLines>;
}

// ---------------------------------------------------------------------------
// T3：索引 / 联合事件线格式（DTO + 源 trait）
// ---------------------------------------------------------------------------
//
// 设计（仿 [`ScrollbackSource`] / [`ScrollbackLines`] 模式）：protocol 不依赖
// context（领域 crate），线格式为本 crate 持有的 DTO；daemon（tessd）侧实现
// 源 trait 并把 context 类型转换为 DTO。DTO 用 String（路径 lossy）/ u64
// （elapsed 毫秒）避开 `PathBuf` 非 UTF-8 与 `Duration` 不可 serde 的问题。

/// 符号种类（线形态；对应 `context::index::SymbolKind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKindDto {
    /// 函数（含方法）。
    Function,
    /// 结构体。
    Struct,
    /// 枚举。
    Enum,
    /// trait / interface。
    Trait,
    /// impl 块。
    Impl,
    /// 常量。
    Const,
    /// 类。
    Class,
}

/// 一个符号（线形态；位置 0-based）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDto {
    /// 符号名。
    pub name: String,
    /// 种类。
    pub kind: SymbolKindDto,
    /// 起始行（0-based）。
    pub start_line: u32,
    /// 起始列（0-based）。
    pub start_col: u32,
    /// 结束行（0-based）。
    pub end_line: u32,
}

/// 索引命中（[`IpcResponse::IndexResults`] 载荷；`kind` 判别形态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "hit", rename_all = "snake_case")]
pub enum IndexHitDto {
    /// 文件命中（`index.files`）：repo 根相对路径。
    File { path: String },
    /// 符号命中（`index.symbols`）。
    Symbol {
        /// 所在文件（repo 根相对路径）。
        path: String,
        /// 符号。
        symbol: SymbolDto,
    },
    /// grep 行命中（`index.grep`）。
    Line {
        /// 所在文件（repo 根相对路径）。
        path: String,
        /// 行号（1-based）。
        line_no: u32,
        /// 行文本。
        text: String,
    },
}

/// 仓库状态（线形态；对应 `context::index::RepoState`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStateDto {
    /// 当前分支（detached → `"HEAD"`；空仓库 → 空串）。
    pub branch: String,
    /// HEAD commit sha（空仓库 → 空串）。
    pub head: String,
    /// dirty 文件（**绝对路径**——`RepoState.dirty` = repo 根 join，含未跟踪；
    /// 线形态 lossy String）。
    pub dirty: Vec<String>,
}

/// 扫描统计（线形态；elapsed 毫秒——`Duration` 不可 serde）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanStatsDto {
    /// 索引内文件数。
    pub files: usize,
    /// 索引内符号总数。
    pub symbols: usize,
    /// 本次扫描耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 索引状态（tess CLI `index status`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStatusDto {
    /// 索引内文件数。
    pub files: usize,
    /// 索引内符号总数。
    pub symbols: usize,
    /// 最近扫描时刻（RFC 3339 UTC；未扫描 → None）。
    pub last_scan: Option<String>,
    /// 索引根（绝对路径）。
    pub root: String,
}

/// 命令块（线形态；对应 `context::CommandBlock`——联合事件的命令侧）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandBlockDto {
    /// 来源 pane。
    pub pane: String,
    /// 命令文本。
    pub command: String,
    /// 工作目录。
    pub cwd: Option<String>,
    /// 退出码。
    pub exit_code: Option<i32>,
    /// 命令输出。
    pub output: String,
    /// 执行时长（毫秒）。
    pub duration_ms: Option<u64>,
    /// 时间戳（RFC 3339）。
    pub timestamp: Option<String>,
    /// 是否结构化。
    pub structured: bool,
}

/// 联合事件（线形态；对应 `context::joint::JointEvent`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JointEventDto {
    /// 命令块。
    pub block: CommandBlockDto,
    /// 组合时刻仓库状态。
    pub repo: RepoStateDto,
    /// cwd 前缀下的 dirty 文件（绝对路径）。
    pub dirty_under_cwd: Vec<String>,
}

/// 索引源（T3）：daemon 侧实现（包装 `context::index::RepoIndex`），IPC
/// server 经 [`ServeOptions::index`] 持有。同步方法（index 经 `Mutex` 守卫，
/// 临界区 = 查询/重建；无 await 持有）。`Send + Sync + 'static`。
pub trait IndexSource: Send + Sync + 'static {
    /// 符号查询（大小写不敏感子串；`limit` 截断）。
    fn query_symbols(&self, q: &str, limit: usize) -> Vec<(String, SymbolDto)>;
    /// 文件 glob 查询（`limit` 截断）。
    fn query_files(&self, glob: &str, limit: usize) -> Vec<String>;
    /// 正文 grep（`limit` 截断）。
    fn grep(&self, q: &str, limit: usize) -> Vec<(String, u32, String)>;
    /// 仓库状态（现场，无缓存）。
    fn repo_state(&self) -> RepoStateDto;
    /// 索引状态。
    fn status(&self) -> IndexStatusDto;
    /// 全量重建 → 统计。Err = 重建失败（诚实报告）。
    fn rebuild(&self) -> Result<ScanStatsDto, String>;
}

/// 联合事件源（T3）：daemon 侧实现（包装 `context::joint::JointStore`）。
pub trait JointSource: Send + Sync + 'static {
    /// 查询联合事件：`pane` 过滤 + `since`（摄入时刻，epoch 毫秒）过滤。
    fn query(&self, pane: Option<&str>, since_ms: Option<u64>) -> Vec<JointEventDto>;
}

// ---------------------------------------------------------------------------
// T5：ToolPolicy（D17③/M2 门控层）+ 上下文线格式（DTO + 源 trait）
// ---------------------------------------------------------------------------
//
// 设计（仿 T3 DTO + 源 trait 模式）：protocol 不依赖 context；线格式为本
// crate 持有的 DTO；daemon（tessd）侧实现源 trait 并把 context 类型转换为
// DTO。ToolPolicy 为 MCP 工具注册的**门控数据**（Hello 握手传达 opt-in 组；
// `allow_injection` 为注入门单一来源——R21 行为变更：T3 ungated index.*
// 移入 Index 组 opt-in）。

/// 工具组（D17③/M2；Hello 握手 + MCP 注册门控）。serde snake_case 线格式：
/// `"core"` / `"index"` / `"context_archive"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGroup {
    /// 核心组：**恒注册**（Phase0 三工具中除 send_input + context.assemble +
    /// context.joint_events——只读取用）。`Core` 不进 [`ToolPolicy::enabled`]
    /// （隐含——[`ToolPolicy::allows`] 恒真）。
    Core,
    /// 索引组：`index.files` / `index.symbols` / `index.grep` /
    /// `index.repo_state`（T3 工具——R21：T5 起 opt-in，daemon
    /// `--tool-group index`）。
    Index,
    /// 上下文归档组：`context.archive` / `context.restore`（T5 持久层——
    /// daemon `--tool-group context-archive`）。
    ContextArchive,
}

/// 工具策略（MCP 工具注册门控；brief T5 接口钉扎）。
///
/// `enabled` = opt-in 组集合（`Core` 隐含不入集）；`allow_injection` =
/// 注入门（**单一来源**——原 [`ServeOptions::allow_injection`] 并入本字段；
/// daemon `--allow-injection` → [`ToolPolicy::new`]）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPolicy {
    /// opt-in 启用的工具组（`Core` 隐含——[`Self::allows`] 对 Core 恒真）。
    pub enabled: HashSet<ToolGroup>,
    /// 是否允许输入注入（§9.5 主门——send_input 注册 + IPC 层 defense in
    /// depth 共用同一来源）。
    pub allow_injection: bool,
}

impl ToolPolicy {
    /// 默认策略（仅 Core + 可选注入门）：`--tool-group` 缺席时的基线。
    pub fn new(allow_injection: bool) -> Self {
        Self {
            enabled: HashSet::new(),
            allow_injection,
        }
    }

    /// 追加一个 opt-in 组（builder；重复添加幂等——HashSet 语义）。
    pub fn with_group(mut self, group: ToolGroup) -> Self {
        self.enabled.insert(group);
        self
    }

    /// 组 `group` 是否启用（`Core` 恒真——注册规则"Core 恒注册"）。
    pub fn allows(&self, group: ToolGroup) -> bool {
        group == ToolGroup::Core || self.enabled.contains(&group)
    }

    /// opt-in 组线形态（Hello `tool_groups` 载荷；排除 `Core`——隐含不
    /// 传达；确定性排序：ContextArchive < Index，Debug 串序）。
    pub fn opt_in_groups(&self) -> Vec<ToolGroup> {
        let mut groups: Vec<ToolGroup> = self
            .enabled
            .iter()
            .copied()
            .filter(|g| *g != ToolGroup::Core)
            .collect();
        groups.sort_by_key(|g| format!("{g:?}"));
        groups
    }
}

/// 上下文层判别（[`IpcRequest::ContextAssemble`]；D16）。serde snake_case。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextLayerDto {
    /// 静态层（AGENTS.md + 环境元数据——resource 主通道 + 工具兼容通道）。
    Static,
    /// 动态层（近期失败 → 相关符号/文件 JIT——工具通道 only，事件驱动）。
    Dynamic,
}

/// 组装切片（线形态；对应 `context::assemble::AssembledSlice`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssembledSliceDto {
    /// 文本载荷（markdown 渲染）。
    pub text: String,
    /// 估计 token 数（启发式——误差方向见 `context::assemble` 模块文档）。
    pub tokens_estimate: u64,
    /// `true` = 超预算截断（D15 诚实标记——dispatch 写审计注记）。
    pub truncated: bool,
    /// 警告（AGENTS.md 缺失/截断说明等）。
    pub warnings: Vec<String>,
}

/// 归档引用（线形态；对应 `context::scratch::ArchiveRef`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveRefDto {
    /// sidecar jsonl 路径（lossy String——非 UTF-8 路径诚实降级）。
    pub path: String,
    /// sidecar 字节 sha256（hex 小写）。
    pub sha256: String,
    /// 归档命令块数。
    pub block_count: u64,
    /// 归档联合事件数。
    pub event_count: u64,
}

/// 恢复上下文载荷（[`ContextSource::restore`] 返回；dispatch 补计数 +
/// 行预算封顶后组装 [`IpcResponse::ContextRestored`]）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoredContextDto {
    /// 命令块（归档序）。
    pub blocks: Vec<CommandBlockDto>,
    /// 联合事件（归档序）。
    pub joints: Vec<JointEventDto>,
}

/// 上下文源（T5）：daemon 侧实现（包装 `context::assemble::ContextAssembler`
/// 与 `context::scratch` + workspace 索引/联合事件/scrollback 存储）。经
/// [`ServeOptions::context`] 注入 IPC server。同步方法（锁临界区 = 组装/
/// 归档 IO；无 await 持有——与 [`IndexSource`] 同一约定）。
pub trait ContextSource: Send + Sync + 'static {
    /// 组装一层上下文（layer 判别；D15 预算源侧强制——`truncated` 诚实）。
    /// Err = 源失败（未配置 workspace / IO 等——dispatch 映射
    /// [`IpcResponse::Error`]，**审计仍写**）。
    fn assemble(&self, layer: ContextLayerDto) -> Result<AssembledSliceDto, String>;

    /// 归档当前会话（blocks + joints → markdown + sidecar；返回引用）。
    /// Err = 盘写失败等（dispatch 映射 [`IpcResponse::Error`]）。
    fn archive(&self) -> Result<ArchiveRefDto, String>;

    /// 恢复归档（`path` = sidecar 或其父目录；sha256 完整性校验源侧）。
    /// Err = 路径无效/完整性失败/畸形（dispatch 映射 [`IpcResponse::Error`]）。
    fn restore(&self, path: &str) -> Result<RestoredContextDto, String>;
}

/// IPC server：绑定端点（[`IpcServer::bind`]）后由 [`IpcServer::serve`]
/// 拉起单一 owning task（持有 bridge + 审计）与平台特定 accept 循环。
pub struct IpcServer {
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(windows)]
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(windows)]
    pipe_path: PathBuf,
}

impl IpcServer {
    /// 绑定 `path` 处的端点：unix socket（权限 `0600`，父目录 `0700`，
    /// 陈旧 socket 清理 + 存活探测）/ Windows 命名管道
    /// （`first_pipe_instance`：已有 server 实例 → 错误）。
    ///
    /// 失败语义：端点已被存活守护进程占用 → `AddressInUse`（unix）/
    /// OS 错误（windows）。
    pub fn bind(path: impl AsRef<Path>) -> io::Result<IpcServer> {
        bind_platform(path.as_ref())
    }

    /// 拉起 server：单一 owning task（bridge + 审计链，串行处理全部请求），
    /// 外加 accept 循环（每连接一个任务）。返回 owning task 的句柄
    /// （[`JoinHandle`]）——`abort()` 是停止机制；server 本体随进程生命周期。
    ///
    /// `audit` 为调用方打开的**唯一** [`AuditChainLog`]（Task 1 v2 单写者
    /// 链）：bridge 独占持有，审批记录（Injection / PermissionDecision）与
    /// 工具调用记录（ToolCall）经同一日志在 owning task 内串行写入——
    /// 无第二句柄、seq / 哈希不分叉。打开语义（目录轮转 / hermetic 单文件）
    /// 由调用方决定（daemon 经 config sink；测试经 `open_file`）。
    ///
    /// T4B：bridge 由本方法内部构造并包 `Arc<Mutex>`——需要与 agent 宿主
    /// 共享 bridge 的调用方（tessd daemon）改用 [`Self::serve_with_bridge`]。
    pub fn serve(
        self,
        backend: Box<dyn SessionBackend>,
        audit: AuditChainLog,
        opts: ServeOptions,
    ) -> io::Result<JoinHandle<()>> {
        let bridge = Arc::new(tokio::sync::Mutex::new(ApprovalBridge::new(backend, audit)));
        self.serve_with_bridge(bridge, opts)
    }

    /// 以**共享** bridge 拉起 server（T4B）：daemon 自建 bridge（与
    /// `tessd::agent_host` 共享同一实例——ACP 原生权限请求经同一 bridge
    /// `request_permission`、同一审计链决议执行；§4.6:262 两条审批流统一）。
    /// 其余语义与 [`Self::serve`] 完全一致（accept 循环 + owning task；
    /// 请求经 `Mutex` 串行——一个 bridge、一条审计链、决策串行）。
    pub fn serve_with_bridge(
        self,
        bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
        opts: ServeOptions,
    ) -> io::Result<JoinHandle<()>> {
        let (tx, rx) = mpsc::channel(REQUEST_CHANNEL_CAPACITY);
        // keepalive：owning task 持有一个 sender——全部连接断开时 rx 不关闭
        // （server 随进程生命周期存活；停止机制 = JoinHandle::abort）。
        // 在 cfg 块之前克隆：accept 循环会 move tx。
        let keepalive = tx.clone();

        #[cfg(unix)]
        {
            let IpcServer { listener } = self;
            // accept 失败 → tracing::error! 暴露（§8.1 item 5：不得静默——
            // T7 占位注释"Phase 0 无观测通道"由 T9 接线解除；tracing 为
            // facade：本层 emit，tessd main.rs 订阅者渲染至 stderr）。
            tokio::spawn(async move {
                if let Err(e) = accept_loop(listener, tx).await {
                    tracing::error!(error = %e, "ipc accept loop terminated");
                }
            });
        }
        #[cfg(windows)]
        {
            let IpcServer { pipe, pipe_path } = self;
            tokio::spawn(async move {
                if let Err(e) = accept_loop(pipe, pipe_path, tx).await {
                    tracing::error!(error = %e, "ipc accept loop terminated");
                }
            });
        }

        Ok(tokio::spawn(owning_task(bridge, rx, keepalive, opts)))
    }
}

#[cfg(unix)]
fn bind_platform(path: &Path) -> io::Result<IpcServer> {
    bind_unix(path)
}

#[cfg(windows)]
fn bind_platform(path: &Path) -> io::Result<IpcServer> {
    bind_windows(path)
}

#[cfg(unix)]
fn bind_unix(path: &Path) -> io::Result<IpcServer> {
    use std::os::unix::fs::PermissionsExt;
    // 用户私有父目录（brief IPC 安全：0600 socket + 用户私有目录）。
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    // 存活探测：有进程在监听 → "already running"；否则清理陈旧文件再 bind。
    // （探测-清理-bind 之间存在竞态窗口——Phase 0 同用户信任边界内可接受。）
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("daemon already running at {}", path.display()),
        ));
    }
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    // socket 权限 0600（brief Step 1 ③）。
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(IpcServer { listener })
}

#[cfg(windows)]
fn bind_windows(path: &Path) -> io::Result<IpcServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    // first_pipe_instance：已有 server 实例在运行 → OS 错误（"already
    // running" 检测）。ACL 加固（每用户成分）属 Phase 1（R14）。
    let pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .create(path)?;
    Ok(IpcServer {
        pipe,
        pipe_path: path.to_path_buf(),
    })
}

#[cfg(unix)]
async fn accept_loop(
    listener: tokio::net::UnixListener,
    tx: mpsc::Sender<IpcMessage>,
) -> io::Result<()> {
    loop {
        let (stream, _peer) = listener.accept().await?;
        let (read, write) = tokio::io::split(stream);
        tokio::spawn(handle_connection(read, write, tx.clone()));
    }
}

#[cfg(windows)]
async fn accept_loop(
    mut server: tokio::net::windows::named_pipe::NamedPipeServer,
    pipe_path: PathBuf,
    tx: mpsc::Sender<IpcMessage>,
) -> io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;
    loop {
        server.connect().await?;
        let connected = server;
        // 先构造下一实例再移交当前连接（tokio 命名管道惯例：避免客户端
        // 偶发 NotFound——始终至少有一个实例可用）。
        server = ServerOptions::new().create(&pipe_path)?;
        let (read, write) = tokio::io::split(connected);
        tokio::spawn(handle_connection(read, write, tx.clone()));
    }
}

/// 单一 owning task：串行处理全部 IPC 请求（一个 bridge、一条审计链、
/// 决策串行——安全不变量）。
///
/// T4B：bridge 经 `Arc<Mutex>` 共享（agent 宿主并发调用 `request_permission`
/// 等）；owning task 每请求取锁——串行语义不变（同一时刻恰一个 dispatch）。
/// 锁持有窗口 = dispatch 全程（与改造前 `&mut bridge` 跨请求持有等价——
/// 此前 bridge 为 owning task 独占值，现经 Mutex 中介；agent 宿主的 bridge
/// 调用排队于同一锁，无嵌套持锁路径——死锁自由见 task-4B-report.md）。
async fn owning_task(
    bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
    mut req_rx: mpsc::Receiver<IpcMessage>,
    keepalive: mpsc::Sender<IpcMessage>,
    opts: ServeOptions,
) {
    let _keepalive = keepalive;
    while let Some((req, tx)) = req_rx.recv().await {
        let mut guard = bridge.lock().await;
        let resp = dispatch(&mut guard, req, &opts).await;
        // 响应发送前释放锁（dispatch 已完成——缩短持有窗口；发送失败语义
        // 不变）。
        drop(guard);
        // 响应发送失败（连接已断开）：请求副作用已应用（pending 审批保留
        // 待决策）——Phase 0 断开语义（模块文档）。
        let _ = tx.send(resp);
    }
}

/// 请求分发：全部经 bridge / 审计链（Mediated Host Bridge，§3.3）。
async fn dispatch(
    bridge: &mut ApprovalBridge,
    req: IpcRequest,
    opts: &ServeOptions,
) -> IpcResponse {
    match req {
        IpcRequest::Hello => IpcResponse::Hello {
            version: IPC_PROTOCOL_VERSION,
            allow_injection: opts.tool_policy.allow_injection,
            tool_groups: opts.tool_policy.opt_in_groups(),
        },
        IpcRequest::ListSessions => {
            // P4：只读调用同样审计；fail-closed（审计失败 → 拒绝调用）。
            if let Err(e) = bridge.log_tool_call(&opts.agent, "session.list", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let panes = bridge.list_panes().await;
            IpcResponse::Panes { panes }
        }
        IpcRequest::ReadScrollback { pane, range } => {
            let summary = format!(
                "pane={pane} range={}",
                range.map_or_else(|| "all".to_owned(), |r| r.to_string())
            );
            // 只读臂约定（T2 原样维持）：先写 v2 ToolCall 审计，fail-closed
            // （审计写失败 → 拒绝调用）。
            if let Err(e) = bridge.log_tool_call(
                &opts.agent,
                "terminal.read_scrollback",
                &summary,
                Some(&pane),
            ) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            // R7：range=0 = 畸形参数 → 错误响应、不崩溃（MCP schema
            // minimum:1 之外的原始 IPC 客户端路径；服务器继续服务）。
            if range == Some(0) {
                return IpcResponse::Error {
                    message: "invalid range: must be at least 1".to_owned(),
                };
            }
            // T2/R17：真实读取（ring buffer，经 ScrollbackSource）。
            match opts.scrollback.as_deref() {
                None => IpcResponse::Error {
                    message:
                        "scrollback source not configured (daemon did not wire a scrollback store)"
                            .to_owned(),
                },
                Some(source) => match source.read(&pane, range) {
                    Some(outcome) => {
                        // 行预算封顶：序列化响应必须 ≤ MAX_LINE_BYTES
                        // （客户端 take 限界——超限响应会被读层截断成协议
                        // 错误；8 MiB 环全量读取可超）。超限 → 自最旧行
                        // 丢弃（保留最新尾部），诚实 truncated=true。
                        let (lines, truncated) =
                            fit_scrollback_response(&outcome.lines, outcome.truncated);
                        IpcResponse::Scrollback { lines, truncated }
                    }
                    None => IpcResponse::Error {
                        message: format!("unknown pane: {pane}"),
                    },
                },
            }
        }
        IpcRequest::RequestInjection { pane, text } => {
            // §9.5 defense in depth：MCP 面未注册工具之外，IPC 层同样拒绝
            // （门控单一来源 = ToolPolicy.allow_injection——T5 起经
            // ServeOptions.tool_policy 承载）。
            if !opts.tool_policy.allow_injection {
                // Fix Round 1 item 1：被拒绝的注入尝试是安全相关事件——
                // 拒绝**前**写 tool_call 审计（P4，与只读臂同一 fail-closed
                // 次序：审计写失败 → 以审计错误拒绝）。args 摘要 = pane
                // （与只读臂一致；注入文本不进摘要通道——内容边界 §9.2）。
                let summary = format!("pane={pane}");
                if let Err(e) =
                    bridge.log_tool_call(&opts.agent, "terminal.send_input", &summary, Some(&pane))
                {
                    return IpcResponse::Error {
                        message: format!("audit write failed (fail-closed): {e}"),
                    };
                }
                return IpcResponse::Error {
                    message:
                        "input injection disabled: daemon started without --allow-injection (§9.5)"
                            .to_owned(),
                };
            }
            // 注入必经 bridge（审批 + 审计）——绝不直接写后端（安全不变量）。
            match bridge.request_injection(
                pane.clone(),
                &text,
                AgentSource {
                    agent: opts.agent.clone(),
                    session: None,
                },
            ) {
                Ok(id) => IpcResponse::ApprovalCreated { id: id.as_u64() },
                // R15 fail-closed：审计失败 → 无 pending、绝不注入。
                Err(RequestError::Audit(e)) => IpcResponse::Error {
                    message: format!("audit write failed (fail-closed, request refused): {e}"),
                },
                // T9 租约拒绝（D14/M3）：诚实错误——不是审计失败；携带持有者
                // + 强占提示（用户修复路径）。MCP 路径 holder = 实例标签
                // （opts.agent）——逐调用身份属 Phase 2+（peer credential）。
                Err(RequestError::Lease(e)) => IpcResponse::Error {
                    message: format!(
                        "request refused (pane lease gate): {e}; \
                         user can run 'tess pane force-take {pane}' to take over"
                    ),
                },
            }
        }
        IpcRequest::ResolveApproval { id, decision } => {
            match bridge.resolve(ApprovalId::from_u64(id), decision).await {
                Ok(()) => IpcResponse::Resolved,
                Err(e) => IpcResponse::Error { message: e },
            }
        }
        IpcRequest::ListPendingApprovals => {
            // 只读调用约定（Task 8/R16）：先写 v2 ToolCall 记录（tool=
            // `approval.list`），fail-closed 次序与其余只读臂一致（审计写
            // 失败 → 拒绝调用）。args 摘要为空（无参数）；命令文本**不进**
            // 审计（内容边界 §9.2——响应携带合法，审计记录不携带）。
            if let Err(e) = bridge.log_tool_call(&opts.agent, "approval.list", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            IpcResponse::PendingApprovals {
                approvals: bridge.list_pending(),
            }
        }
        // -------------------------------------------------------------------------
        // T3：索引 / 联合事件臂（只读约定：先写 v2 ToolCall 审计，fail-closed）
        // -------------------------------------------------------------------------
        IpcRequest::IndexQuery {
            kind,
            pattern,
            limit,
        } => {
            let tool = match kind {
                IndexQueryKind::Files => "index.files",
                IndexQueryKind::Symbols => "index.symbols",
                IndexQueryKind::Grep => "index.grep",
            };
            let summary = format!("kind={tool} pattern={pattern} limit={limit}");
            if let Err(e) = bridge.log_tool_call(&opts.agent, tool, &summary, None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.index.as_deref() else {
                return IpcResponse::Error {
                    message: "workspace not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            let hits = match kind {
                IndexQueryKind::Files => source
                    .query_files(&pattern, limit)
                    .into_iter()
                    .map(|path| IndexHitDto::File { path })
                    .collect(),
                IndexQueryKind::Symbols => source
                    .query_symbols(&pattern, limit)
                    .into_iter()
                    .map(|(path, symbol)| IndexHitDto::Symbol { path, symbol })
                    .collect(),
                IndexQueryKind::Grep => source
                    .grep(&pattern, limit)
                    .into_iter()
                    .map(|(path, line_no, text)| IndexHitDto::Line {
                        path,
                        line_no,
                        text,
                    })
                    .collect(),
            };
            // 行预算封顶（fix round Important 2，仿 scrollback/joint）：序列化
            // 响应必须 ≤ MAX_LINE_BYTES（客户端 take 限界——超限响应被截断为
            // 残缺 JSON → 协议错误；minified 行单命中超预算 → 空集 + truncated）。
            let (hits, truncated) = fit_index_results(hits);
            IpcResponse::IndexResults {
                kind,
                hits,
                truncated,
            }
        }
        IpcRequest::RepoState => {
            if let Err(e) = bridge.log_tool_call(&opts.agent, "index.repo_state", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.index.as_deref() else {
                return IpcResponse::Error {
                    message: "workspace not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            IpcResponse::RepoStateInfo {
                state: source.repo_state(),
            }
        }
        IpcRequest::JointEvents { pane, since } => {
            let summary = format!(
                "pane={} since={}",
                pane.as_deref().unwrap_or("*"),
                since.map_or_else(|| "all".to_owned(), |s| s.to_string())
            );
            if let Err(e) = bridge.log_tool_call(
                &opts.agent,
                "context.joint_events",
                &summary,
                pane.as_deref(),
            ) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.joint.as_deref() else {
                return IpcResponse::Error {
                    message: "joint events not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            // 行预算封顶（仿 scrollback）：序列化响应必须 ≤ MAX_LINE_BYTES
            // （客户端 take 限界）。超限 → 自最旧丢弃，诚实 truncated=true。
            let (events, truncated) =
                fit_joint_events_response(source.query(pane.as_deref(), since));
            IpcResponse::JointEventsResponse { events, truncated }
        }
        IpcRequest::IndexStatus => {
            if let Err(e) = bridge.log_tool_call(&opts.agent, "index.status", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.index.as_deref() else {
                return IpcResponse::Error {
                    message: "workspace not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            IpcResponse::IndexStatusResponse {
                status: source.status(),
            }
        }
        IpcRequest::IndexRebuild => {
            if let Err(e) = bridge.log_tool_call(&opts.agent, "index.rebuild", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.index.as_deref() else {
                return IpcResponse::Error {
                    message: "workspace not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            match source.rebuild() {
                Ok(stats) => IpcResponse::IndexRebuildResponse { stats },
                Err(e) => IpcResponse::Error { message: e },
            }
        }
        // -------------------------------------------------------------------------
        // T4B：agent 控制臂（AgentList / AgentStop / AgentPrompt）。
        // 审计约定：三臂均先写 v2 ToolCall 记录（fail-closed，与其余臂同一
        // 次序）；args 摘要只携带 id（agent.prompt 的 prompt 文本**不进**
        // 审计——内容边界 §9.2 保守，与 Injection 审计不同通道）。
        // -------------------------------------------------------------------------
        IpcRequest::AgentList => {
            if let Err(e) = bridge.log_tool_call(&opts.agent, "agent.list", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            // 无源 = 零 agent（合法查询——CLI "no agents"，非错误；daemon
            // 接线恒有源，None 仅测试/特殊部署）。
            match opts.agents.as_ref() {
                Some(source) => IpcResponse::AgentList {
                    agents: source.list(),
                },
                None => IpcResponse::AgentList { agents: Vec::new() },
            }
        }
        IpcRequest::AgentStop { id } => {
            let summary = format!("id={id}");
            if let Err(e) = bridge.log_tool_call(&opts.agent, "agent.stop", &summary, None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.agents.as_ref() else {
                return IpcResponse::Error {
                    message: "no agent control configured (daemon has no agent host)".to_owned(),
                };
            };
            match source.stop(&id) {
                Ok(()) => IpcResponse::AgentStopped,
                Err(msg) => IpcResponse::Error { message: msg },
            }
        }
        IpcRequest::AgentPrompt { id, text } => {
            // args 只携带 id——prompt 文本不进审计（§9.2 内容边界保守）。
            let summary = format!("id={id}");
            if let Err(e) = bridge.log_tool_call(&opts.agent, "agent.prompt", &summary, None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.agents.as_ref() else {
                return IpcResponse::Error {
                    message: "no agent control configured (daemon has no agent host)".to_owned(),
                };
            };
            match source.prompt(&id, &text) {
                Ok(()) => IpcResponse::AgentPromptAccepted,
                Err(msg) => IpcResponse::Error { message: msg },
            }
        }
        // -------------------------------------------------------------------------
        // T5：上下文臂（ContextAssemble / ContextArchive / ContextRestore）。
        // 审计约定（R15 fail-closed + P4）：每臂响应前恰写一条 v2 ToolCall
        // 记录——**错误路径亦审计**（源未配置/源 Err 皆然）。
        // 次序注记（诚实文档）：assemble 臂"计算 → 审计 → 响应"——
        // budget_exceeded 注记须截断结果已知（D15）；archive 臂"审计 → 盘写"
        // ——审计写失败 → 无盘写（fail-closed）。
        // -------------------------------------------------------------------------
        IpcRequest::ContextAssemble { layer } => {
            let summary = format!("layer={layer:?}");
            let Some(source) = opts.context.as_deref() else {
                // 源未配置：审计（plain）→ 错误（审计写失败 → 审计错误优先）。
                if let Err(e) =
                    bridge.log_tool_call(&opts.agent, "context.assemble", &summary, None)
                {
                    return IpcResponse::Error {
                        message: format!("audit write failed (fail-closed): {e}"),
                    };
                }
                return IpcResponse::Error {
                    message: "context source not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            match source.assemble(layer) {
                Err(msg) => {
                    // 源失败：审计仍写（错误路径 P4），错误透传。
                    if let Err(e) =
                        bridge.log_tool_call(&opts.agent, "context.assemble", &summary, None)
                    {
                        return IpcResponse::Error {
                            message: format!("audit write failed (fail-closed): {e}"),
                        };
                    }
                    IpcResponse::Error { message: msg }
                }
                Ok(slice) => {
                    // D15 注记：truncated → budget_exceeded=true（additive
                    // 字段；非截断 → 字段缺席——旧记录线等价）。
                    if let Err(e) = bridge.log_tool_call_annotated(
                        &opts.agent,
                        "context.assemble",
                        &summary,
                        None,
                        slice.truncated.then_some(true),
                    ) {
                        return IpcResponse::Error {
                            message: format!("audit write failed (fail-closed): {e}"),
                        };
                    }
                    IpcResponse::ContextAssembled { slice }
                }
            }
        }
        IpcRequest::ContextArchive => {
            // 审计**先于盘写**（fail-closed：审计写失败 → 无盘写、诚实错误）。
            if let Err(e) = bridge.log_tool_call(&opts.agent, "context.archive", "", None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.context.as_deref() else {
                return IpcResponse::Error {
                    message: "context source not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            match source.archive() {
                Ok(archive) => IpcResponse::ContextArchived { archive },
                Err(msg) => IpcResponse::Error { message: msg },
            }
        }
        IpcRequest::ContextRestore { path } => {
            let summary = format!("path={path}");
            if let Err(e) = bridge.log_tool_call(&opts.agent, "context.restore", &summary, None) {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            let Some(source) = opts.context.as_deref() else {
                return IpcResponse::Error {
                    message: "context source not configured (daemon started without --workspace)"
                        .to_owned(),
                };
            };
            match source.restore(&path) {
                Err(msg) => IpcResponse::Error { message: msg },
                Ok(restored) => {
                    // 计数 = 归档总量（pre-fit——元数据诚实）；送达集经行预算
                    // 封顶（仿 joint：自最旧丢弃，诚实 truncated）。
                    let block_count = restored.blocks.len() as u64;
                    let event_count = restored.joints.len() as u64;
                    let (blocks, joints, truncated) =
                        fit_restored_response(restored.blocks, restored.joints);
                    IpcResponse::ContextRestored {
                        block_count,
                        event_count,
                        blocks,
                        joints,
                        truncated,
                    }
                }
            }
        }
        IpcRequest::PaneForceTake { pane } => {
            // T9/D14：用户强占（tess CLI `tess pane force-take`）——holder 固定
            // "user"（CLI 无身份；用户优先级是设计决策）。fail-closed：审计先
            // （P4——强占是租约写操作，ToolCall 记录；与只读臂同一次序）。
            let summary = format!("pane={pane}");
            if let Err(e) =
                bridge.log_tool_call(&opts.agent, "pane.force_take", &summary, Some(&pane))
            {
                return IpcResponse::Error {
                    message: format!("audit write failed (fail-closed): {e}"),
                };
            }
            match bridge.force_take_lease(pane.clone(), "user") {
                Ok(()) => IpcResponse::PaneForceTaken { pane },
                // 无租约门接线（serve() 路径）→ 诚实错误（不伪造强占成功）。
                Err(msg) => IpcResponse::Error { message: msg },
            }
        }
    }
}

/// Scrollback 响应行预算封顶（T2）：保证序列化响应行 ≤ [`MAX_LINE_BYTES`]
/// （客户端 `take(MAX_LINE_BYTES)` 限界——超限响应在客户端读层被截断为
/// 残缺 JSON → 协议错误；[`MAX_LINE_BYTES`] 文档"覆盖未来 scrollback
/// 响应"在此兑现）。
///
/// 语义：自**最新行**起累计（精确序列化成本：逐行 `serde_json::to_string`
/// 计长，含引号与转义膨胀），预算耗尽 → 丢弃更旧行（保留最新尾部，连续），
/// `truncated=true`（诚实：有内容未送达）。单行超预算 → 空行集 +
/// `truncated=true`（连续性优先；agent 可用 range 或接受封顶）。
fn fit_scrollback_response(lines: &[String], truncated: bool) -> (Vec<String>, bool) {
    /// 固定帧开销余量：`{"type":"scrollback","truncated":false}` + 换行 + 裕量。
    const FIXED_OVERHEAD: usize = 96;
    /// 每行分隔符（`,`）+ 裕量。
    const LINE_SEPARATOR: usize = 2;
    let mut remaining = (MAX_LINE_BYTES as usize).saturating_sub(FIXED_OVERHEAD);
    let mut truncated = truncated;
    // [start, len) 为保留尾部；自尾向前累计。
    let mut start = lines.len();
    while start > 0 {
        let line = &lines[start - 1];
        // String 序列化必成功；map_or 防御分支 = 最坏转义膨胀（控制字符
        // → \u00XX 6 倍）+ 引号。
        let cost =
            serde_json::to_string(line).map_or(line.len() * 6 + 2, |s| s.len()) + LINE_SEPARATOR;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start -= 1;
    }
    if start > 0 {
        truncated = true;
    }
    (lines[start..].to_vec(), truncated)
}

/// 联合事件响应行预算封顶（T3，仿 [`fit_scrollback_response`]）：保证序列化
/// 响应行 ≤ [`MAX_LINE_BYTES`]（客户端 `take` 限界）。语义：自**最新事件**起
/// 累计（精确序列化成本），预算耗尽 → 丢弃更旧事件（保留最新尾部），
/// `truncated=true`（诚实：有事件未送达）。单事件超预算 → 空集 + truncated。
///
/// **blackout 边界**（fix round Minor 10，文档注记——无行为变更）：若**最新
/// 单个事件**自身即超预算 → 所有查询返回空集 + `truncated=true`（总 blackout
/// ——诚实：内容存在但无法送达，不伪造部分）。逐事件截断（单事件部分送达，
/// 如 output 前缀保留）= T5/T8 候选，v1 不实施。
fn fit_joint_events_response(events: Vec<JointEventDto>) -> (Vec<JointEventDto>, bool) {
    /// 固定帧开销余量：`{"type":"joint_events_response","truncated":false}` + 换行 + 裕量。
    const FIXED_OVERHEAD: usize = 112;
    /// 每事件分隔符（`,`）+ 裕量。
    const EVENT_SEPARATOR: usize = 2;
    let mut remaining = (MAX_LINE_BYTES as usize).saturating_sub(FIXED_OVERHEAD);
    let mut truncated = false;
    // [start, len) 为保留尾部；自尾向前累计。
    let mut start = events.len();
    while start > 0 {
        let evt = &events[start - 1];
        // JointEventDto 序列化必成功；map_or 防御分支 = 最坏转义膨胀 + 引号。
        let cost = serde_json::to_string(evt).map_or(evt_serialized_len_fallback(evt), |s| s.len())
            + EVENT_SEPARATOR;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        start -= 1;
    }
    if start > 0 {
        truncated = true;
    }
    (events[start..].to_vec(), truncated)
}

/// 单事件序列化长度回退估计（防御分支：理论不可达，serde 对 String 必成功）。
fn evt_serialized_len_fallback(evt: &JointEventDto) -> usize {
    // 字段长度 + 控制字符转义膨胀上界（6 倍）+ JSON 结构引号/逗号裕量。
    let base = evt.block.command.len()
        + evt.block.output.len()
        + evt.block.pane.len()
        + evt.repo.branch.len()
        + evt.repo.head.len()
        + evt.dirty_under_cwd.iter().map(|p| p.len()).sum::<usize>()
        + evt.repo.dirty.iter().map(|p| p.len()).sum::<usize>();
    base * 6 + 256
}

/// 恢复上下文响应行预算封顶（T5，仿 [`fit_joint_events_response`]）：保证
/// 序列化响应行 ≤ [`MAX_LINE_BYTES`]（客户端 `take` 限界）。语义：blocks +
/// joints 合并预算池，各列表自**最新尾部**向前累计（精确序列化成本），预算
/// 耗尽 → 丢弃更旧条目（保留最新尾部）；`truncated=true`（诚实：有内容未
/// 送达）。单条目超预算 → 该列表清空 + truncated（连续性优先；不伪造部分）。
///
/// 丢弃次序（确定性）：**blocks 优先保留**（命令块 = 更基本单元，先 fit），
/// joints 用剩余预算 fit——预算紧张时 joints 先被牺牲（"先丢最旧 joints"），
/// blocks 仅在其自身超预算时丢弃。计数（block_count/event_count）由 dispatch
/// 以 **pre-fit 总量**携带（元数据诚实——送达集可能子集）。
fn fit_restored_response(
    blocks: Vec<CommandBlockDto>,
    joints: Vec<JointEventDto>,
) -> (Vec<CommandBlockDto>, Vec<JointEventDto>, bool) {
    /// 固定帧开销余量：`{"type":"context_restored","block_count":…,"truncated":false}` + 换行 + 裕量。
    const FIXED_OVERHEAD: usize = 160;
    /// 每条目分隔符（`,`）+ 裕量。
    const ITEM_SEPARATOR: usize = 2;
    let mut remaining = (MAX_LINE_BYTES as usize).saturating_sub(FIXED_OVERHEAD);
    let mut truncated = false;

    // blocks（优先保留）：[start, len) 为保留尾部；自尾向前累计。
    let mut block_start = blocks.len();
    while block_start > 0 {
        let b = &blocks[block_start - 1];
        // CommandBlockDto 序列化必成功；map_or 防御分支 = 最坏转义膨胀 + 引号。
        let cost = serde_json::to_string(b).map_or(block_serialized_len_fallback(b), |s| s.len())
            + ITEM_SEPARATOR;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        block_start -= 1;
    }
    if block_start > 0 {
        truncated = true;
    }

    // joints：用剩余预算自尾向前累计（保留最新尾部）。
    let mut joint_start = joints.len();
    while joint_start > 0 {
        let evt = &joints[joint_start - 1];
        let cost = serde_json::to_string(evt).map_or(evt_serialized_len_fallback(evt), |s| s.len())
            + ITEM_SEPARATOR;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        joint_start -= 1;
    }
    if joint_start > 0 {
        truncated = true;
    }

    (
        blocks[block_start..].to_vec(),
        joints[joint_start..].to_vec(),
        truncated,
    )
}

/// 单命令块序列化长度回退估计（防御分支：理论不可达——仿
/// [`evt_serialized_len_fallback`]）。
fn block_serialized_len_fallback(b: &CommandBlockDto) -> usize {
    let base =
        b.command.len() + b.output.len() + b.pane.len() + b.cwd.as_deref().map_or(0, |c| c.len());
    base * 6 + 256
}

/// 索引查询响应行预算封顶（fix round Important 2，仿
/// [`fit_joint_events_response`]）：保证序列化响应行 ≤ [`MAX_LINE_BYTES`]
/// （客户端 `take` 限界——超限响应被截断为残缺 JSON → 协议错误；MCP schema
/// 的 `limit` maximum 为纵深防御，本函数为真实守卫）。
///
/// 语义：自**首个命中**起累计（精确序列化成本），预算耗尽 → 丢弃后续命中
/// （保留**前部连续前缀**），`truncated=true`（诚实：有命中未送达）。
/// **FIRST-to-budget 选择依据**（review 钉扎）：索引命中无时间序（query
/// 序 = 文件序/符号序——确定性）→ 保留前缀与查询序语义一致；对比
/// scrollback/joint 的"保留最新尾部"（那两类命中有时间序）。
///
/// 单命中超预算（minified 行 > 1 MiB，limit=1 亦超）→ 空集 + `truncated=
/// true`（连续性优先；不伪造部分送达）。
fn fit_index_results(hits: Vec<IndexHitDto>) -> (Vec<IndexHitDto>, bool) {
    /// 固定帧开销余量：`{"type":"index_results","kind":"files","truncated":false}` + 换行 + 裕量。
    const FIXED_OVERHEAD: usize = 96;
    /// 每命中分隔符（`,`）+ 裕量。
    const HIT_SEPARATOR: usize = 2;
    let mut remaining = (MAX_LINE_BYTES as usize).saturating_sub(FIXED_OVERHEAD);
    let mut truncated = false;
    // [0, kept) 为保留前缀；自首向后累计。
    let mut kept = 0usize;
    for hit in &hits {
        // IndexHitDto 序列化必成功；map_or 防御分支 = 最坏转义膨胀 + 引号。
        let cost = serde_json::to_string(hit).map_or(hit_serialized_len_fallback(hit), |s| s.len())
            + HIT_SEPARATOR;
        if cost > remaining {
            break;
        }
        remaining -= cost;
        kept += 1;
    }
    if kept < hits.len() {
        truncated = true;
    }
    (hits.into_iter().take(kept).collect(), truncated)
}

/// 单命中序列化长度回退估计（防御分支：理论不可达，serde 对 String 必成功）。
fn hit_serialized_len_fallback(hit: &IndexHitDto) -> usize {
    // 字段长度 + 控制字符转义膨胀上界（6 倍）+ JSON 结构引号/逗号裕量。
    let base = match hit {
        IndexHitDto::File { path } => path.len(),
        IndexHitDto::Symbol { path, symbol } => path.len() + symbol.name.len() + 128,
        IndexHitDto::Line { path, text, .. } => path.len() + text.len(),
    };
    base * 6 + 256
}

/// 连接任务：行协议读写循环。畸形行 → 错误响应并**继续服务**（R7：不
/// 崩溃、不断连）；EOF / IO 错误 / owning task 消失 → 关闭连接。
async fn handle_connection<R, W>(read: R, mut write: W, tx: mpsc::Sender<IpcMessage>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(read);
    loop {
        let mut line = String::new();
        // `&mut reader`：take 消费接收者，循环内每轮借用（不 move）。
        match (&mut reader)
            .take(MAX_LINE_BYTES)
            .read_line(&mut line)
            .await
        {
            Ok(0) => break, // EOF：客户端断开
            Ok(_) => {}
            Err(_) => break, // IO 错误：关闭连接
        }
        let req: IpcRequest = match serde_json::from_str(line.trim()) {
            Ok(r) => r,
            Err(e) => {
                // R7：畸形/未知变体 → 错误响应，继续服务。
                let resp = IpcResponse::Error {
                    message: format!("malformed request line: {e}"),
                };
                if write_response(&mut write, &resp).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let (resp_tx, resp_rx) = oneshot::channel();
        if tx.send((req, resp_tx)).await.is_err() {
            break; // owning task 已消失 → 关闭
        }
        let resp = match resp_rx.await {
            Ok(r) => r,
            Err(_) => break, // owning task 已消失 → 关闭
        };
        if write_response(&mut write, &resp).await.is_err() {
            break;
        }
    }
}

/// 写一行响应（JSON + `\n`，写后 flush）。
async fn write_response<W: AsyncWrite + Unpin>(
    write: &mut W,
    resp: &IpcResponse,
) -> io::Result<()> {
    let mut line =
        serde_json::to_string(resp).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    write.write_all(line.as_bytes()).await?;
    write.flush().await
}

// ---------------------------------------------------------------------------
// 单元测试（T2：scrollback 响应行预算）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{IndexHitDto, MAX_LINE_BYTES, fit_index_results, fit_scrollback_response};

    #[test]
    fn fit_index_keeps_whole_result_when_within_budget() {
        let hits = vec![
            IndexHitDto::File {
                path: "src/a.rs".to_owned(),
            },
            IndexHitDto::File {
                path: "src/b.rs".to_owned(),
            },
        ];
        let (kept, truncated) = fit_index_results(hits);
        assert_eq!(kept.len(), 2, "预算内原样保留");
        assert!(!truncated, "未丢弃命中 → truncated=false");
    }

    #[test]
    fn fit_index_caps_to_first_prefix_and_marks_truncated() {
        // 单命中 ~600 KiB：预算（≈1 MiB - 96）容纳 ~1 个多 → 保留**前部**
        // 连续前缀（FIRST-to-budget——索引命中无时间序）、丢弃后续、
        // truncated=true。
        let big = "x".repeat(600 * 1024);
        let hits: Vec<IndexHitDto> = (0..4)
            .map(|i| IndexHitDto::Line {
                path: format!("src/f{i}.js"),
                line_no: i as u32 + 1,
                text: big.clone(),
            })
            .collect();
        let (kept, truncated) = fit_index_results(hits);
        assert!(truncated, "丢弃命中 → truncated=true（诚实）");
        assert!(!kept.is_empty(), "预算内应保留前部前缀");
        match &kept[0] {
            IndexHitDto::Line { line_no, .. } => {
                assert_eq!(*line_no, 1, "保留的是**首个**命中（前缀）");
            }
            other => panic!("expected Line hit, got {other:?}"),
        }
        // 序列化验证：响应行确实 ≤ MAX_LINE_BYTES（客户端可完整读取）。
        let resp = super::IpcResponse::IndexResults {
            kind: super::IndexQueryKind::Grep,
            hits: kept.clone(),
            truncated,
        };
        let serialized = serde_json::to_string(&resp).unwrap();
        assert!(
            serialized.len() < MAX_LINE_BYTES as usize,
            "封顶后响应必须可被客户端完整读取：{} > {MAX_LINE_BYTES}",
            serialized.len() + 1
        );
    }

    #[test]
    fn fit_index_huge_single_hit_yields_empty_and_truncated() {
        // 单命中超预算（minified 行 > 1 MiB，limit=1 亦超）：连续性优先 →
        // 空集 + truncated=true（fix round Important 2 钉扎）。
        let huge = "x".repeat(MAX_LINE_BYTES as usize + 1);
        let (kept, truncated) = fit_index_results(vec![IndexHitDto::Line {
            path: "bundle.js".to_owned(),
            line_no: 1,
            text: huge,
        }]);
        assert!(kept.is_empty(), "超预算命中应丢弃（空集）");
        assert!(truncated, "诚实 truncated=true");
    }

    #[test]
    fn fit_keeps_whole_response_when_within_budget() {
        let lines = vec!["hello".to_owned(), "world".to_owned()];
        let (kept, truncated) = fit_scrollback_response(&lines, false);
        assert_eq!(kept, lines, "预算内响应原样保留");
        assert!(!truncated, "未丢弃行 → truncated 不变");
    }

    #[test]
    fn fit_caps_to_newest_tail_and_marks_truncated() {
        // 单行 ~600 KiB：预算（≈1 MiB - 96）容纳 ~1 行多 → 保留最新尾部、
        // 丢弃更旧行、truncated=true。
        let big = "x".repeat(600 * 1024);
        let lines = vec![
            "old-1".to_owned(),
            "old-2".to_owned(),
            big.clone(),
            big.clone(),
        ];
        let (kept, truncated) = fit_scrollback_response(&lines, false);
        assert!(truncated, "丢弃行 → truncated=true（诚实）");
        assert!(!kept.is_empty(), "预算内应保留最新尾部");
        assert_eq!(kept.last().unwrap(), &big, "保留的是最新行");
        // 序列化验证：响应行确实 ≤ MAX_LINE_BYTES。
        let resp = super::IpcResponse::Scrollback {
            lines: kept.clone(),
            truncated,
        };
        let serialized = serde_json::to_string(&resp).unwrap();
        assert!(
            serialized.len() < MAX_LINE_BYTES as usize,
            "封顶后响应必须可被客户端完整读取：{} > {MAX_LINE_BYTES}",
            serialized.len() + 1
        );
    }

    #[test]
    fn fit_huge_single_line_yields_empty_and_truncated() {
        // 单行超预算（> 1 MiB）：连续性优先 → 空行集 + truncated=true。
        let huge = "x".repeat(MAX_LINE_BYTES as usize + 1);
        let (kept, truncated) = fit_scrollback_response(&[huge], false);
        assert!(kept.is_empty());
        assert!(truncated);
    }

    #[test]
    fn fit_respects_existing_truncated_flag() {
        // 预算内 + 已 truncated（store 侧淘汰标记）→ 保持 true（不降级）。
        let lines = vec!["a".repeat(100); 4];
        let (kept, truncated) = fit_scrollback_response(&lines, true);
        assert_eq!(kept.len(), 4);
        assert!(truncated);
    }
}
