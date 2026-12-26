//! `tess` — CLI 控制面板（设计文档 §3.1 Control Surface）。
//!
//! 职责（brief Task 8 接口 + Task 1 审计工具 + T3 索引工具）：
//! - `tess status`：守护进程存活 + 会话（pane）数；
//! - `tess approve list`：pending 审批表（id/agent/pane/命令）；
//! - `tess approve <id> yes|no`：对 pending 审批作出决策；
//! - `tess sessions`：pane 列表；
//! - `tess audit verify|tail`：审计链验证 / 只读展示（Task 1——本地文件
//!   工具，**不经 IPC**：verify 重算哈希链，tail 展示最后 N 条记录）；
//! - `tess index status|rebuild`：代码库索引状态 / 触发全量重建（T3——
//!   经 IPC，守护进程需存活且配置 `--workspace`；缺席 → 结构化错误）。
//! - `tess agent list|stop|prompt`：ACP agent 管理（T4B——经 IPC
//!   `AgentList`/`AgentStop`/`AgentPrompt`；stop 为投递语义，CLI 客户端侧
//!   轮询 list ~5s 帽求确定性输出；prompt 接受即返回——执行归宿主）。
//! - `tess pane force-take <pane>`：用户强占 pane 租约（T9/D14/M3——经 IPC
//!   `PaneForceTake`；holder 固定 `"user"`，立即生效；daemon 未接租约门 →
//!   诚实错误）。
//!
//! 全部 IPC 命令经 [`protocol::ipc::IpcClient`] 与 tessd 守护进程通信——
//! CLI 是**用户工具**，不是 agent。
//!
//! **安全不变量（全局）**：
//! - CLI **绝不直接注入**：`approve <id> yes|no` 发送
//!   [`IpcRequest::ResolveApproval`]——bridge 执行的是**已记录的决策**，
//!   不产生新的注入决策（§9.5 门控键于 MCP 代理路径，CLI 的 Resolve
//!   路径不经该门控）；
//! - 全部 CLI 调用经守护进程审计（P4）：`ListSessions` /
//!   `ListPendingApprovals` 由 IPC owning task 写 v2 ToolCall 记录
//!   （只读臂约定，fail-closed）；`ResolveApproval` 由 bridge 写
//!   PermissionDecision 记录（T7 约定：决策类调用不重复写 tool_call）；
//! - 无网络监听；`--socket` = 显式路径覆盖，**无隐式发现**。
//!
//! **Hello / agent 识别（controller note 3）**：CLI **不**发 Hello 握手
//! ——Hello 是 MCP 代理的 §9.5 工具注册门控路径（版本校验 +
//! `allow_injection` 读取）；CLI 无工具注册语义，Resolve 执行已记录
//! 决策。CLI 调用的审计 `agent` 为守护进程**实例级**
//! [`ServeOptions::agent`] 标签（T7 架构）——逐调用身份（peer credential）
//! 属 Phase 1（task-7 报告 §7/§8）。
//!
//! **lib + bin 拆分**：brief Files 行写"Modify: src/main.rs"，但进程内
//! 测试（`tests/cli.rs`，brief Step 1）需要可调用的 CLI 函数入口——
//! 二进制专属目标无法被测试导入。拆分同 tessd（lib + bin）；偏差已记录
//! （task-8 报告）。
//!
//! **输出**：纯文本表格（TUI 属后续阶段——§3.1 Control Surface，Phase 0
//! 退出标准不含 TUI）。表格列宽按**字符数**对齐（非显示宽度；CJK 对齐
//! 属 Phase 1 候选）；命令文本中的换行/制表符转义为字面序列（表格行
//! 稳定性优先——审计日志保留原文）。

use std::fmt;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use protocol::ApprovalDecision;
use protocol::bridge::PendingApprovalSummary;
use protocol::ipc::{
    AgentInfoDto, AgentStateDto, IndexStatusDto, IpcClient, IpcError, IpcRequest, IpcResponse,
    ScanStatsDto,
};

/// tess 命令行接口。
#[derive(Debug, Parser)]
#[command(name = "tess", version, about)]
pub struct Cli {
    /// 守护进程 IPC 端点覆盖（默认：平台默认路径，与 tessd 一致）。
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// 子命令。
    #[command(subcommand)]
    pub command: Command,
}

/// tess 子命令。
#[derive(Debug, Subcommand)]
pub enum Command {
    /// 守护进程存活状态 + 会话（pane）数。
    Status,
    /// 列出可见 pane。
    Sessions,
    /// 审批 pending 输入请求：`tess approve list` 或 `tess approve <id> yes|no`。
    Approve {
        /// 审批 id（数字），或 `list` 显示 pending 审批表。
        target: String,
        /// id 的决策：`yes`（批准）或 `no`（拒绝）。
        decision: Option<String>,
    },
    /// 审计链工具（Task 1）：`verify` 验证哈希链 / `tail` 只读展示。
    /// 本地文件操作——不经 IPC，守护进程无需存活。
    Audit {
        /// verify / tail 子命令。
        #[command(subcommand)]
        action: AuditAction,
    },
    /// 代码库索引工具（T3）：`index status` 状态 / `index rebuild` 全量重建。
    /// 经 IPC——守护进程需存活且配置 `--workspace`（缺席 → 结构化错误）。
    Index {
        /// status / rebuild 子命令。
        #[command(subcommand)]
        action: IndexAction,
    },
    /// ACP agent 管理（T4B）：`agent list` / `agent stop <id>` /
    /// `agent prompt <id> <text>`。经 IPC——守护进程需存活（agent 宿主
    /// 恒接线：零 `--agent` 亦 `agent list` = 空表）。
    Agent {
        /// list / stop / prompt 子命令。
        #[command(subcommand)]
        action: AgentAction,
    },
    /// pane 操作（T9/D14/M3）：`tess pane force-take <pane>`——用户强占
    /// pane 租约（经 IPC `PaneForceTake`；daemon 未接租约门 → 诚实错误）。
    Pane {
        /// force-take 子命令。
        #[command(subcommand)]
        action: PaneAction,
    },
}

/// `tess pane` 子命令（T9/D14/M3）。
#[derive(Debug, Subcommand)]
pub enum PaneAction {
    /// 用户强占 pane `<pane>` 的租约（D14：用户 > 租约持有者 > 其他 agent
    /// ——立即生效；holder 固定 `"user"`——CLI 无身份，daemon dispatch 臂
    /// 记录 ToolCall 审计）。原持有者后续注入请求被拒；**既有 pending
    /// 审批不作废**（用户的 approve 决策即用户意志）。TTL 到期后回到竞争态。
    ForceTake {
        /// 目标 pane（`tess sessions` 的 PANE 列）。
        pane: String,
    },
}

/// `tess agent` 子命令（T4B）。
#[derive(Debug, Subcommand)]
pub enum AgentAction {
    /// 列出运行中 agent（daemon 注册表快照；空 → `no agents`——合法查询，
    /// 非错误）。
    List,
    /// 停止 agent `<id>`。停止为**投递语义**（宿主异步执行优雅关闭）；
    /// CLI 客户端侧轮询 list（~5s 帽）求确定性输出：消失 → `stopped`；
    /// 超时仍列 → `stopping`（诚实报告，不伪造完成）。未知 id → daemon
    /// 错误 → exit 1。
    Stop {
        /// agent id（`tess agent list` 的 ID 列）。
        id: String,
    },
    /// 向 agent `<id>` 发送 prompt（**异步**：接受即返回——执行归宿主常驻
    /// 任务；本命令不等待 prompt 完成）。prompt 文本不进工具调用审计
    /// （args 只携带 id——内容边界 §9.2 保守）。
    Prompt {
        /// agent id。
        id: String,
        /// prompt 文本。
        text: String,
    },
}

/// `tess index` 子命令（T3）。
#[derive(Debug, Subcommand)]
pub enum IndexAction {
    /// 索引状态：files/symbols/last_scan/root（守护进程现场索引）。
    Status,
    /// 触发守护进程侧全量索引重建 → 打印统计（成功 exit 0）。
    Rebuild,
}

/// `tess audit` 子命令（Task 1）。
#[derive(Debug, Subcommand)]
pub enum AuditAction {
    /// 验证哈希链完整性。退出码：0 = 链完整；1 = 断链或 IO 错误
    /// （报告 broken seq + 原因；main.rs 经 [`CliError`] 非 Usage → 1）。
    Verify {
        /// 审计源：v2 链文件 / 目录（段序列）/ legacy `audit.jsonl`
        /// （legacy 前缀按段报告）。默认 = 平台默认审计目录。
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },
    /// 只读展示最后 N 条 v2 记录（脱敏已在写入时生效；JSON 行输出）。
    /// 展示工具——不验证链完整性（用 `verify`）。
    Tail {
        /// 记录条数（默认 10）。
        #[arg(short = 'n', long, default_value = "10", value_name = "N")]
        count: usize,
        /// 审计源（同 `verify --file`）。默认 = 平台默认审计目录。
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },
}

/// CLI 错误。
#[derive(Debug)]
pub enum CliError {
    /// 参数校验失败（usage 错误——**连接守护进程之前**发生，无需其存活）。
    Usage(String),
    /// 无法连接守护进程（未运行 / 端点不存在）。
    Connect(PathBuf, std::io::Error),
    /// IPC 协议 / 对端错误（守护进程侧拒绝：unknown id、审计 fail-closed 等）。
    Ipc(IpcError),
    /// 审计工具错误（Task 1：链断裂 / IO 失败——**均 exit 1**；消息含
    /// broken seq + 原因，或底层 IO 错误）。
    Audit(PathBuf, String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => write!(f, "{msg}"),
            Self::Connect(path, e) => write!(
                f,
                "cannot connect to tessd at {}: {e}\nis the daemon running? start it with: tessd daemon",
                path.display()
            ),
            Self::Ipc(e) => write!(f, "{e}"),
            Self::Audit(path, msg) => write!(f, "audit {} : {msg}", path.display()),
        }
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Usage(_) => None,
            Self::Connect(_, e) => Some(e),
            Self::Ipc(e) => Some(e),
            Self::Audit(_, _) => None,
        }
    }
}

impl From<IpcError> for CliError {
    fn from(e: IpcError) -> Self {
        Self::Ipc(e)
    }
}

// ---------------------------------------------------------------------------
// 默认端点
// ---------------------------------------------------------------------------

/// 用户主目录：`HOME`（Unix 惯例）/ `USERPROFILE`（Windows）。
/// 默认端点与默认审计目录路径使用。
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("无法解析主目录；请设置 HOME 或 USERPROFILE")
}

/// 平台特定默认 IPC 端点——**镜像** `tessd::config::default_socket_path`。
///
/// tess 刻意**不依赖** tessd（依赖方向：tessd → protocol、tess →
/// protocol；tess → tessd 为分层倒置）。改一处必须改另一处（与
/// `protocol::audit` 复制 rfc3339 同一"注明出处"模式；
/// socket_path_consistency 测试运行时钉扎一致）。
pub fn default_socket_path() -> PathBuf {
    #[cfg(unix)]
    {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|dir| PathBuf::from(dir).join("tessera").join("tessd.sock"))
            .unwrap_or_else(|| home_dir().join(".tessera").join("tessd.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"\\.\pipe\tessera-tessd")
    }
}

/// 平台特定默认审计目录——**镜像** `tessd::config::default_audit_dir`
/// （同步义务同 [`default_socket_path`]；socket_path_consistency 测试钉扎）。
///
/// Unix：`$XDG_STATE_HOME/tessera/audit/`（回退 `~/.tessera/audit/`）；
/// Windows：`%LOCALAPPDATA%\tessera\audit\`（回退 `~\.tessera\audit\`）。
pub fn default_audit_dir() -> PathBuf {
    #[cfg(unix)]
    {
        std::env::var_os("XDG_STATE_HOME")
            .map(|dir| PathBuf::from(dir).join("tessera").join("audit"))
            .unwrap_or_else(|| home_dir().join(".tessera").join("audit"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|dir| PathBuf::from(dir).join("tessera").join("audit"))
            .unwrap_or_else(|| home_dir().join(".tessera").join("audit"))
    }
}

// ---------------------------------------------------------------------------
// 命令执行
// ---------------------------------------------------------------------------

/// 执行一条 CLI 命令（可测试入口：进程内测试直调，见 `tests/cli.rs`）。
///
/// 输出写 stdout；错误经 [`CliError`] 返回（main 写 stderr + 退出码：
/// Usage → 2，其余 → 1）。
pub async fn run(socket: &Path, command: Command) -> Result<(), CliError> {
    match command {
        Command::Status => {
            let panes = list_panes(socket).await?;
            println!("daemon: running");
            println!("panes: {}", panes.len());
            Ok(())
        }
        Command::Sessions => {
            let panes = list_panes(socket).await?;
            print!("{}", render_sessions(&panes));
            Ok(())
        }
        Command::Approve { target, decision } => {
            // 参数校验先于连接（usage 错误无需守护进程存活）。
            match parse_approve(&target, decision.as_deref())? {
                ApproveAction::List => {
                    let approvals = list_pending_approvals(socket).await?;
                    print!("{}", render_approvals(&approvals));
                    Ok(())
                }
                ApproveAction::Decide { id, decision } => {
                    // 先取展示词（match 无绑定 → 不移动 decision），再移交
                    // resolve_approval（按值消费）。
                    let word = match decision {
                        ApprovalDecision::Approve => "approved",
                        ApprovalDecision::Reject => "rejected",
                    };
                    resolve_approval(socket, id, decision).await?;
                    println!("approval {id}: {word}");
                    Ok(())
                }
            }
        }
        Command::Audit { action } => match action {
            // 本地文件工具——不经 IPC（守护进程无需存活）。
            AuditAction::Verify { file } => {
                let path = file.unwrap_or_else(default_audit_dir);
                verify_audit(&path)
            }
            AuditAction::Tail { count, file } => {
                let path = file.unwrap_or_else(default_audit_dir);
                tail_audit(&path, count)
            }
        },
        Command::Index { action } => match action {
            IndexAction::Status => {
                let client = connect(socket).await?;
                match client.request(IpcRequest::IndexStatus).await? {
                    IpcResponse::IndexStatusResponse { status } => {
                        print!("{}", render_index_status(&status));
                        Ok(())
                    }
                    other => Err(unexpected_response("index_status", other)),
                }
            }
            IndexAction::Rebuild => {
                let client = connect(socket).await?;
                match client.request(IpcRequest::IndexRebuild).await? {
                    IpcResponse::IndexRebuildResponse { stats } => {
                        print!("{}", render_rebuild_stats(&stats));
                        Ok(())
                    }
                    other => Err(unexpected_response("index_rebuild", other)),
                }
            }
        },
        Command::Agent { action } => match action {
            AgentAction::List => {
                let agents = list_agents(socket).await?;
                print!("{}", render_agents(&agents));
                Ok(())
            }
            AgentAction::Stop { id } => stop_agent(socket, &id).await,
            AgentAction::Prompt { id, text } => prompt_agent(socket, &id, &text).await,
        },
        Command::Pane { action } => match action {
            PaneAction::ForceTake { pane } => force_take_pane(socket, &pane).await,
        },
    }
}

/// `tess audit verify`：重算哈希链 → stdout 报告；断链 / IO 失败 →
/// [`CliError::Audit`]（main：exit 1；完整 → exit 0）。
///
/// Fix round Minor 8：无 `unreachable!()`——CLI  panic 是糟糕的失败模式。
/// 每个 (broken_at, reason) 组合都有正当的输出 + 退出码路径；
/// (Some, None) 走泛化 reason 兜底（verify_chain 今天保证 broken 必带
/// reason——此臂是防御性兜底，不是不变量断言）。
fn verify_audit(path: &Path) -> Result<(), CliError> {
    let report = protocol::audit_v2::verify_chain(path)
        .map_err(|e| CliError::Audit(path.to_path_buf(), e.to_string()))?;
    let detail: Option<String> = match (&report.broken_at, &report.reason) {
        (None, None) => {
            println!(
                "audit: intact (verified {}, legacy {})",
                report.verified, report.legacy_records
            );
            None
        }
        (Some(seq), Some(reason)) => {
            println!("audit: BROKEN at seq {seq}: {reason}");
            Some(format!("chain broken at seq {seq}: {reason}"))
        }
        (None, Some(reason)) => {
            println!("audit: BROKEN (no seq): {reason}");
            Some(reason.clone())
        }
        (Some(seq), None) => {
            println!("audit: BROKEN at seq {seq}（无 reason）");
            Some(format!("chain broken at seq {seq}"))
        }
    };
    match detail {
        None => Ok(()),
        Some(detail) => Err(CliError::Audit(path.to_path_buf(), detail)),
    }
}

/// `tess audit tail`：最后 N 条 v2 记录 → stdout（每行一条 canonical
/// JSON；脱敏已在写入时生效）。空 → `no audit records`。
fn tail_audit(path: &Path, count: usize) -> Result<(), CliError> {
    let records = protocol::audit_v2::tail_records(path, count)
        .map_err(|e| CliError::Audit(path.to_path_buf(), e.to_string()))?;
    if records.is_empty() {
        println!("no audit records");
        return Ok(());
    }
    for record in &records {
        let line = serde_json::to_string(record)
            .map_err(|e| CliError::Audit(path.to_path_buf(), e.to_string()))?;
        println!("{line}");
    }
    Ok(())
}

/// 索引状态 → 输出（T3：files/symbols/last_scan/root；`last_scan` None →
/// `never`——诚实：尚未扫描，不伪造时刻）。
fn render_index_status(status: &IndexStatusDto) -> String {
    format!(
        "files: {}\nsymbols: {}\nlast_scan: {}\nroot: {}\n",
        status.files,
        status.symbols,
        status.last_scan.as_deref().unwrap_or("never"),
        status.root,
    )
}

/// 重建统计 → 输出（T3：单行；elapsed 毫秒）。
fn render_rebuild_stats(stats: &ScanStatsDto) -> String {
    format!(
        "rebuilt: files={} symbols={} elapsed={}ms\n",
        stats.files, stats.symbols, stats.elapsed_ms
    )
}

/// `approve` 子命令解析结果（内部类型）。
#[derive(Debug)]
enum ApproveAction {
    /// `tess approve list`。
    List,
    /// `tess approve <id> yes|no`。
    Decide { id: u64, decision: ApprovalDecision },
}

/// 解析 `approve` 的 target/decision 原始字符串。
///
/// target = `list`（无 decision）→ 列表；target = 数字 + decision
/// `yes`/`no` → 决策。校验错误 → [`CliError::Usage`]（main：exit 2）。
fn parse_approve(target: &str, decision: Option<&str>) -> Result<ApproveAction, CliError> {
    if target == "list" {
        return match decision {
            Some(d) => Err(CliError::Usage(format!(
                "'list' takes no decision (got '{d}'); usage: tess approve list"
            ))),
            None => Ok(ApproveAction::List),
        };
    }
    let id: u64 = target.parse().map_err(|_| {
        CliError::Usage(format!(
            "expected approval id (number) or 'list', got '{target}'"
        ))
    })?;
    let decision = match decision {
        Some("yes") => ApprovalDecision::Approve,
        Some("no") => ApprovalDecision::Reject,
        Some(other) => {
            return Err(CliError::Usage(format!(
                "invalid decision '{other}': expected yes or no"
            )));
        }
        None => {
            return Err(CliError::Usage(format!(
                "approval {id} needs a decision: yes or no (usage: tess approve {id} yes|no)"
            )));
        }
    };
    Ok(ApproveAction::Decide { id, decision })
}

// ---------------------------------------------------------------------------
// IPC 调用（每个命令一次连接——CLI 生命周期短，无连接复用必要）
// ---------------------------------------------------------------------------

async fn connect(socket: &Path) -> Result<IpcClient, CliError> {
    IpcClient::connect(socket)
        .await
        .map_err(|e| CliError::Connect(socket.to_path_buf(), e))
}

/// `ListSessions` → pane 列表（`status` / `sessions` 共用）。
async fn list_panes(socket: &Path) -> Result<Vec<String>, CliError> {
    let client = connect(socket).await?;
    match client.request(IpcRequest::ListSessions).await? {
        IpcResponse::Panes { panes } => Ok(panes),
        other => Err(unexpected_response("panes", other)),
    }
}

/// `ListPendingApprovals` → pending 审批摘要（id 升序）。
async fn list_pending_approvals(socket: &Path) -> Result<Vec<PendingApprovalSummary>, CliError> {
    let client = connect(socket).await?;
    match client.request(IpcRequest::ListPendingApprovals).await? {
        IpcResponse::PendingApprovals { approvals } => Ok(approvals),
        other => Err(unexpected_response("pending_approvals", other)),
    }
}

/// `ResolveApproval` → bridge 执行已记录决策（approve → 注入；reject → 丢弃）。
async fn resolve_approval(
    socket: &Path,
    id: u64,
    decision: ApprovalDecision,
) -> Result<(), CliError> {
    let client = connect(socket).await?;
    match client
        .request(IpcRequest::ResolveApproval { id, decision })
        .await?
    {
        IpcResponse::Resolved => Ok(()),
        other => Err(unexpected_response("resolved", other)),
    }
}

/// `AgentList` → agent 摘要（T4B；daemon 注册表快照，id 升序由源保证）。
async fn list_agents(socket: &Path) -> Result<Vec<AgentInfoDto>, CliError> {
    let client = connect(socket).await?;
    match client.request(IpcRequest::AgentList).await? {
        IpcResponse::AgentList { agents } => Ok(agents),
        other => Err(unexpected_response("agent_list", other)),
    }
}

/// `AgentStop` → 宿主投递停止请求（T4B）；CLI 客户端侧轮询 list（同一连接
/// 顺序请求——[`IpcClient::request`] `&self`）~5s 帽求确定性输出：
/// agent 消失 → `stopped`；超时仍列 → `stopping`（诚实报告——宿主优雅
/// 关闭可能慢于帽，不伪造完成）。
///
/// 审计注记：每次轮询 = 一次 `agent.list` ToolCall 记录（只读臂约定，
/// fail-closed）——5s 帽 × 500ms 间隔 ≤ ~10 条；审计噪声可接受（追加日志，
/// 非正确性影响；记录于 task-4B-report.md）。
async fn stop_agent(socket: &Path, id: &str) -> Result<(), CliError> {
    let client = connect(socket).await?;
    match client
        .request(IpcRequest::AgentStop { id: id.to_owned() })
        .await?
    {
        IpcResponse::AgentStopped => {}
        other => return Err(unexpected_response("agent_stopped", other)),
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match client.request(IpcRequest::AgentList).await? {
            IpcResponse::AgentList { agents } => {
                if !agents.iter().any(|a| a.id == id) {
                    println!("agent {id}: stopped");
                    return Ok(());
                }
            }
            other => return Err(unexpected_response("agent_list", other)),
        }
        if tokio::time::Instant::now() >= deadline {
            println!("agent {id}: stopping (still listed after 5s)");
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// `AgentPrompt` → 宿主接受 prompt 投递（T4B；异步——执行归宿主常驻任务，
/// 本响应不等待 prompt 完成）。
async fn prompt_agent(socket: &Path, id: &str, text: &str) -> Result<(), CliError> {
    let client = connect(socket).await?;
    match client
        .request(IpcRequest::AgentPrompt {
            id: id.to_owned(),
            text: text.to_owned(),
        })
        .await?
    {
        IpcResponse::AgentPromptAccepted => {
            println!("agent {id}: prompt accepted");
            Ok(())
        }
        other => Err(unexpected_response("agent_prompt_accepted", other)),
    }
}

/// `PaneForceTake` → daemon 代用户强占 pane 租约（T9/D14：用户 > 租约持有者
/// ——立即生效；holder 固定 `"user"`，daemon dispatch 臂记录审计）。daemon
/// 未接租约门（`serve` 便利路径）→ 诚实错误（不伪造强占成功）。
async fn force_take_pane(socket: &Path, pane: &str) -> Result<(), CliError> {
    let client = connect(socket).await?;
    match client
        .request(IpcRequest::PaneForceTake {
            pane: pane.to_owned(),
        })
        .await?
    {
        IpcResponse::PaneForceTaken { pane } => {
            println!("pane {pane}: lease force-taken by user");
            Ok(())
        }
        other => Err(unexpected_response("pane_force_taken", other)),
    }
}

fn unexpected_response(expected: &str, got: IpcResponse) -> CliError {
    CliError::Ipc(IpcError::Protocol(format!(
        "expected {expected} response, got {got:?}"
    )))
}

// ---------------------------------------------------------------------------
// 输出渲染（纯文本表格；纯函数——单测钉扎）
// ---------------------------------------------------------------------------

/// pane 列表 → 表格（表头 `PANE` + 每行一个）。空 → `no panes`。
fn render_sessions(panes: &[String]) -> String {
    if panes.is_empty() {
        return "no panes\n".to_owned();
    }
    let mut out = String::from("PANE\n");
    for pane in panes {
        out.push_str(pane);
        out.push('\n');
    }
    out
}

/// pending 审批 → 表格（`ID`/`AGENT`/`PANE`/`COMMAND`，列宽按字符数对齐，
/// COMMAND 为末列）。空 → `no pending approvals`。
///
/// 命令文本经 [`sanitize_for_table`]（换行/制表符 → 字面序列：一行一审批，
/// 表格行稳定性优先；审计日志保留原文——内容边界不受影响）。
fn render_approvals(approvals: &[PendingApprovalSummary]) -> String {
    if approvals.is_empty() {
        return "no pending approvals\n".to_owned();
    }
    let id_w = "ID".len().max(
        approvals
            .iter()
            .map(|a| a.id.to_string().len())
            .max()
            .unwrap_or(0),
    );
    let agent_w = "AGENT".len().max(
        approvals
            .iter()
            .map(|a| a.agent.chars().count())
            .max()
            .unwrap_or(0),
    );
    let pane_w = "PANE".len().max(
        approvals
            .iter()
            .map(|a| a.pane.chars().count())
            .max()
            .unwrap_or(0),
    );

    let mut out = format!(
        "{:<id_w$}  {:<agent_w$}  {:<pane_w$}  COMMAND\n",
        "ID", "AGENT", "PANE"
    );
    for a in approvals {
        out.push_str(&format!(
            "{:<id_w$}  {:<agent_w$}  {:<pane_w$}  {}\n",
            a.id,
            a.agent,
            a.pane,
            sanitize_for_table(&a.command)
        ));
    }
    out
}

/// 表格单元格消毒：换行/回车/制表符 → 字面转义序列（`\n` 等两字符）。
fn sanitize_for_table(text: &str) -> String {
    text.replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// agent 状态标签（[`AgentStateDto`] → 展示词）。
fn agent_state_label(state: AgentStateDto) -> &'static str {
    match state {
        AgentStateDto::Running => "running",
        AgentStateDto::Stopping => "stopping",
    }
}

/// agent 摘要 → 表格（`ID`/`CLI`/`SESSION`/`STATE`/`COMMAND`，列宽按字符数
/// 对齐，COMMAND 为末列——与 [`render_approvals`] 同一约定）。空 →
/// `no agents`（合法查询——零 agent，非错误；CLI exit 0）。
fn render_agents(agents: &[AgentInfoDto]) -> String {
    if agents.is_empty() {
        return "no agents\n".to_owned();
    }
    let id_w = "ID".len().max(
        agents
            .iter()
            .map(|a| a.id.chars().count())
            .max()
            .unwrap_or(0),
    );
    let cli_w = "CLI".len().max(
        agents
            .iter()
            .map(|a| a.cli.chars().count())
            .max()
            .unwrap_or(0),
    );
    let session_w = "SESSION".len().max(
        agents
            .iter()
            .map(|a| a.session.as_deref().unwrap_or("-").chars().count())
            .max()
            .unwrap_or(0),
    );
    let state_w = "STATE".len().max(
        agents
            .iter()
            .map(|a| agent_state_label(a.state).chars().count())
            .max()
            .unwrap_or(0),
    );

    let mut out = format!(
        "{:<id_w$}  {:<cli_w$}  {:<session_w$}  {:<state_w$}  COMMAND\n",
        "ID", "CLI", "SESSION", "STATE"
    );
    for a in agents {
        out.push_str(&format!(
            "{:<id_w$}  {:<cli_w$}  {:<session_w$}  {:<state_w$}  {}\n",
            a.id,
            a.cli,
            a.session.as_deref().unwrap_or("-"),
            agent_state_label(a.state),
            sanitize_for_table(&a.command)
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// 单元测试（纯函数钉扎；集成行为见 tests/cli.rs / tests/cli_bin.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_sessions_table() {
        assert_eq!(render_sessions(&[]), "no panes\n");
        let panes = vec!["pane-1".to_owned(), "pane-2".to_owned()];
        assert_eq!(render_sessions(&panes), "PANE\npane-1\npane-2\n");
    }

    #[test]
    fn render_approvals_table_empty() {
        assert_eq!(render_approvals(&[]), "no pending approvals\n");
    }

    #[test]
    fn render_approvals_table_fields_and_order() {
        let approvals = vec![
            PendingApprovalSummary {
                id: 1,
                agent: "agent-a".to_owned(),
                pane: "pane-1".to_owned(),
                command: "ls -la\n".to_owned(),
            },
            PendingApprovalSummary {
                id: 2,
                agent: "agent-b".to_owned(),
                pane: "pane-2".to_owned(),
                command: "git status".to_owned(),
            },
        ];
        let out = render_approvals(&approvals);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "表头 + 两行：{out}");
        // 表头含四字段。
        assert!(lines[0].contains("ID") && lines[0].contains("AGENT"));
        assert!(lines[0].contains("PANE") && lines[0].contains("COMMAND"));
        // 行：id 升序、字段齐全、命令换行已转义（单行稳定性）。
        assert!(lines[1].contains('1') && lines[1].contains("agent-a"));
        assert!(lines[1].contains("pane-1") && lines[1].contains(r"ls -la\n"));
        assert!(lines[2].contains('2') && lines[2].contains("agent-b"));
        assert!(lines[2].contains("pane-2") && lines[2].contains("git status"));
        // 每行恰一个换行（无内嵌裸换行破坏表格）。
        assert!(!lines[1].contains('\n') && !lines[2].contains('\n'));
    }

    #[test]
    fn sanitize_for_table_escapes_control_chars() {
        assert_eq!(sanitize_for_table("a\nb\rc\td"), "a\\nb\\rc\\td");
        assert_eq!(sanitize_for_table("plain"), "plain");
    }

    #[test]
    fn render_index_status_fields() {
        // T3：files/symbols/last_scan/root 四字段（brief CLI 契约）。
        let status = IndexStatusDto {
            files: 2,
            symbols: 5,
            last_scan: Some("2026-12-25T00:00:00Z".to_owned()),
            root: "/repo".to_owned(),
        };
        assert_eq!(
            render_index_status(&status),
            "files: 2\nsymbols: 5\nlast_scan: 2026-12-25T00:00:00Z\nroot: /repo\n"
        );
        // last_scan None → "never"（诚实：尚未扫描）。
        let never = IndexStatusDto {
            last_scan: None,
            ..status
        };
        assert!(render_index_status(&never).contains("last_scan: never"));
    }

    #[test]
    fn render_rebuild_stats_single_line() {
        let stats = ScanStatsDto {
            files: 2,
            symbols: 5,
            elapsed_ms: 373,
        };
        assert_eq!(
            render_rebuild_stats(&stats),
            "rebuilt: files=2 symbols=5 elapsed=373ms\n"
        );
    }

    #[test]
    fn parse_approve_variants() {
        // list（无 decision）。
        assert!(matches!(
            parse_approve("list", None),
            Ok(ApproveAction::List)
        ));
        // id + yes / no。
        match parse_approve("7", Some("yes")).expect("yes") {
            ApproveAction::Decide { id, decision } => {
                assert_eq!(id, 7);
                assert_eq!(decision, ApprovalDecision::Approve);
            }
            other => panic!("expected Decide, got {other:?}"),
        }
        match parse_approve("8", Some("no")).expect("no") {
            ApproveAction::Decide { decision, .. } => {
                assert_eq!(decision, ApprovalDecision::Reject);
            }
            other => panic!("expected Decide, got {other:?}"),
        }
        // usage 错误：list + decision / 非法 id / 缺 decision / 非法 decision。
        assert!(matches!(
            parse_approve("list", Some("yes")),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(
            parse_approve("abc", None),
            Err(CliError::Usage(_))
        ));
        assert!(matches!(parse_approve("1", None), Err(CliError::Usage(_))));
        assert!(matches!(
            parse_approve("1", Some("maybe")),
            Err(CliError::Usage(_))
        ));
    }

    #[test]
    fn render_agents_table_empty() {
        // 零 agent = 合法查询（"no agents"——CLI exit 0，非错误）。
        assert_eq!(render_agents(&[]), "no agents\n");
    }

    #[test]
    fn render_agents_table_fields_and_order() {
        let agents = vec![
            AgentInfoDto {
                id: "pi-acp-1".to_owned(),
                cli: "pi-acp".to_owned(),
                command: "npx -y pi-acp".to_owned(),
                session: Some("sess-1".to_owned()),
                state: AgentStateDto::Running,
            },
            AgentInfoDto {
                id: "custom-2".to_owned(),
                cli: "custom".to_owned(),
                command: "agent --flag".to_owned(),
                session: None,
                state: AgentStateDto::Stopping,
            },
        ];
        let out = render_agents(&agents);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        // 表头：ID/CLI/SESSION/STATE/COMMAND（COMMAND 末列）。
        assert!(lines[0].starts_with("ID"));
        assert!(lines[0].contains("CLI"));
        assert!(lines[0].contains("SESSION"));
        assert!(lines[0].contains("STATE"));
        assert!(lines[0].ends_with("COMMAND"));
        // 行：session None → "-"；stopping 标签。
        assert!(lines[1].contains("pi-acp-1"));
        assert!(lines[1].contains("sess-1"));
        assert!(lines[1].contains("running"));
        assert!(lines[2].contains("-"));
        assert!(lines[2].contains("stopping"));
        // COMMAND 末列原样（换行消毒）。
        assert!(lines[1].ends_with("npx -y pi-acp"));
    }

    #[test]
    fn render_agents_command_newlines_sanitized() {
        let agents = vec![AgentInfoDto {
            id: "custom-1".to_owned(),
            cli: "custom".to_owned(),
            command: "agent\n--flag\tx".to_owned(),
            session: None,
            state: AgentStateDto::Running,
        }];
        let out = render_agents(&agents);
        // 表格行稳定性：换行/制表符 → 字面序列（一行一 agent）。
        assert_eq!(out.lines().count(), 2);
        assert!(out.contains(r"\n"));
        assert!(out.contains(r"\t"));
    }
}
