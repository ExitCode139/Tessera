//! `tessd::agent_host` — T4B：ACP agent 托管 + 入站路由（审批统一）。
//!
//! 架构（brief `Interfaces` + 继承项裁决）：
//!
//! ```text
//! tessd daemon --agent <spec>
//!   → AgentHost::spawn_agent(cli)
//!       → AcpClient::spawn + initialize + new_session（各 30s 超时，继承项 #2）
//!       → 订阅决策广播（先于服务决策——broadcast 不回放历史）
//!       → tokio::spawn(run_agent) 常驻循环：
//!           select! {
//!             cmd_rx        → Prompt（prompt_owned 拥有型 future）/ Stop
//!             requests      → Permission 分类 → allow_injection 门 → bridge
//!                             → pending 路由表；FsRead 审计（lib 自动履约）；
//!                             FsWrite hold → bridge；Terminal/Other 观测
//!                             （lib 已 -32601）；None → agent 死亡清理
//!             updates       → 事件回流观测（tracing debug——e2e 证据通道）
//!             decisions     → bridge resolve 广播 → 映射回 ACP request_id
//!                             → respond_permission / 写盘 + respond_fs_write
//!             prompt_fut    → prompt 完成（stop_reason / 错误日志）
//!           }
//!       → 退出清理：pending auto-reject → 注册表移除 → 优雅 shutdown
//!   → IPC AgentList/AgentStop/AgentPrompt 经 AgentControlSource（投递语义）
//! ```
//!
//! **审批统一（§4.6:262）**：ACP 原生权限请求与 MCP 注入审批收敛同一
//! [`ApprovalBridge`]（daemon 经 `serve_with_bridge` 共享）+ 同一审计链。
//! 映射（T4B 决策记录）：toolCall `kind=Execute` → [`PermissionAction::Inject`]
//! （目标 = daemon 首个 pane；无 pane → 诚实拒绝）；其余 kind →
//! [`PermissionAction::Other`]（description = title/name/kind）。
//!
//! **allow_injection 门（§9.5 语义延伸，brief 行 32）**：daemon 无
//! `--allow-injection` 时 Inject 类 permission 请求**不创建**审批——agent 收
//! "injection disabled" JSON-RPC 错误（[`AcpClient::reject_permission`]）；
//! FsWrite/Other **不受此门**（非终端注入——决策记录在案）。
//!
//! **fail-closed（R15）**：审计写失败 → 不创建 pending——permission 路径
//! 以错误应答 agent；FsWrite 路径以 [`AcpClient::respond_fs_write`] Err
//! 应答（hold 的 responder 仍在）。
//!
//! **断连清理（brief Step 2）**：agent 进程死亡（requests channel 关闭）→
//! pending 审批 auto-reject（决策记录 = 系统侧拒绝；agent 归属不变——用户
//! 从未决策的诚实口径记录于 task-4B-report.md）→ 注册表移除 → 无孤儿
//! （[`AcpClient`] Drop / shutdown 树 kill，T4A 复用）。
//!
//! **与 brief 接口的偏差（记录于 task-4B-report.md）**：
//! - `spawn_agent` / `stop` 为 `async` / `&self`（brief 同步 `&mut self`
//!   草图）：ACP spawn/initialize/new_session/shutdown 皆 async；注册表经
//!   `Mutex` 内部可变（`&self` 足够——单拥有者模型不变）。
//! - `AgentSummary` = [`AgentInfoDto`]（protocol 线格式单一类型，避免重复）。
//! - prompt 驱动用 [`AcpClient::prompt_owned`]（拥有型 `'static + Send`
//!   future——常驻任务跨 select 分支持有；`prompt` 的借用 future 无法 box）。
//! - 单 prompt 不变量归宿主（继承项 #1）：prompt 在途时新 Prompt 命令 →
//!   warn + 忽略（v1 无排队）。
//! - FsRead scope = agent cwd 的**强制**未实施（T4A 库自动履约任意路径；
//!   agent 为同用户信任进程，§4.6 基线——Phase 1 候选加固，记录在案）。

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use acp::{
    AcpClient, AcpError, AgentRequest, ClientCapabilities, ContentBlock, PermissionOptionKind,
    PromptFuture, PromptResponse, RequestId, RequestPermissionParams, ServerNotification,
    SessionId, SessionUpdate, ToolKind,
};
use protocol::ApprovalDecision;
use protocol::bridge::{AgentSource, ApprovalBridge, ApprovalId, PermissionAction, RequestError};
use protocol::ipc::{AgentControlSource, AgentInfoDto, AgentStateDto};
use tokio::sync::{broadcast, mpsc};

/// 启动超时（继承项 #2）：spawn / initialize / new_session 各自宿主侧
/// 30s 上界（npx 冷启动下载覆盖于 initialize 超时；prompt **无**硬超时——
/// 可取消 + 进程死亡检测，暴露口径与 T8 watchdog 候选记录于 report）。
const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// ---------------------------------------------------------------------------
// AgentCli：--agent spec
// ---------------------------------------------------------------------------

/// agent CLI 类别（brief `Interfaces`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCli {
    /// `pi-acp`（T0 spike 启动命令：npx 包装）。
    PiAcp,
    /// `opencode`（Windows：bundled CLI，T0 handoff——不在 PATH；unix：PATH）。
    OpenCode,
    /// `custom:<cmd>:<args...>`（任意命令）。
    Custom {
        /// 可执行文件。
        command: String,
        /// 参数（按 `:` 分段）。
        args: Vec<String>,
    },
}

impl AgentCli {
    /// 解析 `--agent <spec>`：`pi-acp` | `opencode` | `custom:<cmd>:<args...>`。
    ///
    /// `custom:` 后首个 `:` 分段 = 命令，其余 = 参数（空分段忽略）。
    /// **限制（记录）**：命令段不得含 `:`——Windows 盘符路径（`C:\...`）
    /// 请用 `opencode` 关键字或将可执行文件置于 PATH（brief 字面 spec；
    /// daemon_agent.rs 测试经相对路径规避）。
    pub fn parse(spec: &str) -> Result<Self, AgentHostError> {
        match spec {
            "pi-acp" => Ok(Self::PiAcp),
            "opencode" => Ok(Self::OpenCode),
            _ => {
                let rest = spec.strip_prefix("custom:").ok_or_else(|| {
                    AgentHostError::Spec(format!(
                        "invalid agent spec '{spec}': expected 'pi-acp', 'opencode', or 'custom:<cmd>:<args>'"
                    ))
                })?;
                let mut parts = rest.split(':');
                let command = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| {
                    AgentHostError::Spec(format!(
                        "invalid agent spec '{spec}': 'custom:' requires a command"
                    ))
                })?;
                let args = parts.filter(|s| !s.is_empty()).map(str::to_owned).collect();
                Ok(Self::Custom {
                    command: command.to_owned(),
                    args,
                })
            }
        }
    }

    /// CLI 标签（agent id 前缀；审计 `agent` 字段归属前缀）。
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::PiAcp => "pi-acp",
            Self::OpenCode => "opencode",
            Self::Custom { .. } => "custom",
        }
    }

    /// 解析为 (`command`, `args`)——[`AcpClient::spawn`] 输入。
    ///
    /// - `PiAcp` → `npx -y --package=pi-acp --package=@earendil-works/pi-coding-agent pi-acp`
    ///   （T0 spike §启动命令钉扎；npx 冷启动首次下载包——initialize 30s
    ///   超时覆盖；e2e 脚本预热 npx 缓存）。
    ///   **Windows 平台注记（e2e 实证）**：命令名 = `npx.cmd`——npm 的
    ///   `npx` 在 Windows 是批处理文件，`CreateProcess` 不按 PATHEXT 解析
    ///   裸名 `npx`（spawn 报 "program not found"；e2e_phase1_smoke 首跑
    ///   钉扎）。unix：`npx`（shell 包装脚本，execvp 直接可用）。
    /// - `OpenCode` → Windows：`%LOCALAPPDATA%\Programs\ai.opencode.desktop\
    ///   opencode-cli.exe acp`（T0 handoff：bundled CLI 不在 PATH；
    ///   LOCALAPPDATA 缺失 → 裸名 spawn 失败诚实报 IO 错误）；
    ///   unix：`opencode acp`（PATH）。
    /// - `Custom` → 原样。
    #[must_use]
    pub fn resolve(&self) -> (String, Vec<String>) {
        match self {
            Self::PiAcp => {
                // Windows：`npx.cmd`（批处理；CreateProcess 不解析 PATHEXT
                // 裸名——e2e 实证，见 resolve 文档）。unix：`npx`。
                #[cfg(windows)]
                let command = "npx.cmd";
                #[cfg(not(windows))]
                let command = "npx";
                (
                    command.to_owned(),
                    vec![
                        "-y".to_owned(),
                        "--package=pi-acp".to_owned(),
                        "--package=@earendil-works/pi-coding-agent".to_owned(),
                        "pi-acp".to_owned(),
                    ],
                )
            }
            Self::OpenCode => {
                #[cfg(windows)]
                {
                    let path = std::env::var_os("LOCALAPPDATA")
                        .map(|la| {
                            PathBuf::from(la)
                                .join("Programs")
                                .join("ai.opencode.desktop")
                                .join("opencode-cli.exe")
                        })
                        .unwrap_or_else(|| PathBuf::from("opencode-cli.exe"));
                    (path.to_string_lossy().into_owned(), vec!["acp".to_owned()])
                }
                #[cfg(unix)]
                {
                    ("opencode".to_owned(), vec!["acp".to_owned()])
                }
            }
            Self::Custom { command, args } => (command.clone(), args.clone()),
        }
    }

    /// 展示命令行（[`AgentInfoDto::command`]；命令 + 参数空格 join）。
    #[must_use]
    pub fn display_command(&self) -> String {
        let (command, args) = self.resolve();
        if args.is_empty() {
            command
        } else {
            format!("{command} {}", args.join(" "))
        }
    }
}

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

/// agent 宿主错误。
#[derive(Debug)]
pub enum AgentHostError {
    /// spec 解析失败（usage 错误——clap `value_parser` 路径，exit 2）。
    Spec(String),
    /// spawn / initialize / new_session 失败（agent id + 底层原因；daemon
    /// fail-fast——不占端点）。
    Startup {
        /// 已分配的 agent id。
        id: String,
        /// 失败原因（含底层错误）。
        cause: String,
    },
    /// 未知 agent id（stop / prompt；CLI exit 1 路径）。
    UnknownAgent(String),
    /// agent 正在停止（fix round Minor 7：prompt 投递给 Stopping 状态 agent
    /// → 诚实错误——修复前无条件翻回 Running，CLI 会对已在关停的 agent
    /// 报告 "prompt accepted"，cosmetic race）。
    AgentStopping {
        /// agent id。
        id: String,
    },
}

impl fmt::Display for AgentHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spec(msg) => write!(f, "{msg}"),
            Self::Startup { id, cause } => write!(f, "agent {id} startup failed: {cause}"),
            Self::UnknownAgent(id) => write!(f, "unknown agent: {id}"),
            Self::AgentStopping { id } => {
                write!(f, "agent {id} is stopping; prompt rejected")
            }
        }
    }
}

impl std::error::Error for AgentHostError {}

// ---------------------------------------------------------------------------
// 注册表（IPC 可见状态；std Mutex——临界区 = 纯内存操作，无 await 持有）
// ---------------------------------------------------------------------------

/// 宿主 → 常驻任务命令（投递语义——IPC owning task 不等待宿主执行）。
enum AgentCommand {
    /// 发送 prompt（prompt 在途 → 常驻任务 warn + 忽略）。
    Prompt {
        /// prompt 文本。
        text: String,
    },
    /// 优雅停止（ACP shutdown / 树 kill）。
    Stop,
}

/// 注册表条目：线格式摘要 + 命令通道 + 常驻任务句柄。
struct AgentEntry {
    info: AgentInfoDto,
    cmd_tx: mpsc::UnboundedSender<AgentCommand>,
    join: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
struct RegistryState {
    agents: HashMap<String, AgentEntry>,
    /// CLI 标签 → 已分配序号（id = `<label>-<n>`，每标签独立计数）。
    counters: HashMap<String, u32>,
}

/// agent 注册表：[`AgentHost`] 与常驻任务共享（`Arc`）；IPC 经
/// [`AgentControlSource`]（同步 trait——std Mutex 临界区无 await，与
/// `ScrollbackSource` 等同一约定）读取/投递。
#[derive(Default)]
struct AgentRegistry {
    state: std::sync::Mutex<RegistryState>,
}

impl AgentRegistry {
    /// 分配下一个 agent id（`<label>-<n>`；每标签独立计数）。
    fn next_id(&self, label: &str) -> String {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let counter = state.counters.entry(label.to_owned()).or_insert(0);
        *counter += 1;
        format!("{label}-{counter}")
    }

    fn insert(&self, id: String, entry: AgentEntry) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .agents
            .insert(id, entry);
    }

    /// 注册表快照（id 升序——确定性表格）。
    fn snapshot(&self) -> Vec<AgentInfoDto> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut infos: Vec<AgentInfoDto> = state
            .agents
            .values()
            .map(|entry| entry.info.clone())
            .collect();
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        infos
    }

    /// 投递命令 + 更新状态。常驻任务已退出（通道关闭竞态窗口）→ 清理
    /// 陈旧条目 + [`AgentHostError::UnknownAgent`]（诚实：agent 已不在）。
    fn send_command(
        &self,
        id: &str,
        command: AgentCommand,
        state: AgentStateDto,
    ) -> Result<(), AgentHostError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .agents
            .get_mut(id)
            .ok_or_else(|| AgentHostError::UnknownAgent(id.to_owned()))?;
        if entry.cmd_tx.send(command).is_err() {
            guard.agents.remove(id);
            return Err(AgentHostError::UnknownAgent(id.to_owned()));
        }
        entry.info.state = state;
        Ok(())
    }

    /// Prompt 投递（fix round Minor 7）：**Stopping** 状态 agent → 诚实错误
    /// （常驻任务已在退出路径；翻回 Running 是 cosmetic race）。竞态窗口：
    /// 常驻任务可能已退出并自移除 → `UnknownAgent`（同为诚实错误）。
    fn send_prompt(&self, id: &str, text: String) -> Result<(), AgentHostError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .agents
            .get_mut(id)
            .ok_or_else(|| AgentHostError::UnknownAgent(id.to_owned()))?;
        if matches!(entry.info.state, AgentStateDto::Stopping) {
            return Err(AgentHostError::AgentStopping { id: id.to_owned() });
        }
        if entry.cmd_tx.send(AgentCommand::Prompt { text }).is_err() {
            guard.agents.remove(id);
            return Err(AgentHostError::UnknownAgent(id.to_owned()));
        }
        entry.info.state = AgentStateDto::Running;
        Ok(())
    }

    /// 常驻任务自移除（退出清理）。
    fn remove(&self, id: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .agents
            .remove(id);
    }

    /// 取走全部条目（daemon 关停：[`AgentHost::stop_all`]）——(cmd_tx, join)。
    fn take_all(
        &self,
    ) -> Vec<(
        mpsc::UnboundedSender<AgentCommand>,
        tokio::task::JoinHandle<()>,
    )> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut guard.agents)
            .into_values()
            .map(|entry| (entry.cmd_tx, entry.join))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// AgentHost
// ---------------------------------------------------------------------------

/// agent 宿主：`--agent` 注册表 + spawn/stop/prompt + IPC 控制源。
///
/// 与 bridge 共享（daemon 经 `serve_with_bridge` 注入同一实例）：ACP 权限
/// 请求与 MCP 注入审批收敛同一 bridge + 同一审计链（§4.6:262）。
pub struct AgentHost {
    bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
    allow_injection: bool,
    registry: Arc<AgentRegistry>,
}

impl AgentHost {
    /// 构造：共享 bridge + `--allow-injection` 门状态（§9.5 语义延伸消费）。
    pub fn new(bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>, allow_injection: bool) -> Self {
        Self {
            bridge,
            allow_injection,
            registry: Arc::new(AgentRegistry::default()),
        }
    }

    /// spawn agent：[`AcpClient::spawn`] + initialize + new_session（各
    /// [`STARTUP_TIMEOUT`]，继承项 #2）+ 常驻任务；成功后注册并返回摘要。
    ///
    /// 失败 → client drop（树 kill 兜底）+ [`AgentHostError::Startup`]
    /// （daemon fail-fast——不占端点；部分成功的 agent 由调用方
    /// [`Self::stop_all`] 清理）。
    ///
    /// agent 工作目录 = daemon 当前工作目录（e2e 脚本经启动 cwd 控制——
    /// opencode `permission=ask` 项目配置所在；`current_dir` 失败 → temp）。
    pub async fn spawn_agent(&self, cli: AgentCli) -> Result<AgentInfoDto, AgentHostError> {
        let (command, args) = cli.resolve();
        let label = cli.label();
        let id = self.registry.next_id(label);
        // T4B 宿主能力：fs_read（lib 自动履约 + 宿主审计）；fs_write +
        // fs_write_approval（hold → 审批 bridge → 宿主写盘）；terminal=false
        // （v1 无 terminal/*——T0 方法需求清单）。
        let caps = ClientCapabilities {
            fs_read: true,
            fs_write: true,
            terminal: false,
            fs_write_approval: true,
        };
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();

        // 启动三联（继承项 #2：宿主侧 30s 超时；npx 冷启动下载覆盖于
        // initialize）。失败 → client drop（树 kill）+ Startup（fail-fast）。
        // fs_read_root = agent cwd（fix round Important 2：lib scope 强制——
        // 越界 FsRead → 诚实错误应答、不读盘；生产恒 scoped）。
        let mut client = timeout_or(
            STARTUP_TIMEOUT,
            AcpClient::spawn_with_fs_read_root(
                &command,
                &arg_refs,
                Some(&cwd),
                caps,
                Some(cwd.clone()),
            ),
            &id,
            "spawn",
        )
        .await?;
        timeout_or(STARTUP_TIMEOUT, client.initialize(), &id, "initialize").await?;
        let session = timeout_or(
            STARTUP_TIMEOUT,
            client.new_session(&cwd),
            &id,
            "new_session",
        )
        .await?;
        // 会话 id 字符串先取（`session` move 进常驻任务后不可再借用）。
        let session_str = session.0.to_string();

        // 入站 channel（take 语义——常驻任务独占；`mut` 归 run_agent
        // destructure）+ 决策订阅（**先于服务决策**建立——broadcast 不回放
        // 历史；bridge 锁短持有）。
        let updates = client.updates();
        let requests = client.agent_requests();
        let decisions = self.bridge.lock().await.subscribe_decisions();

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let join = tokio::spawn(run_agent(RunArgs {
            id: id.clone(),
            client,
            session,
            registry: Arc::clone(&self.registry),
            bridge: Arc::clone(&self.bridge),
            allow_injection: self.allow_injection,
            cmd_rx,
            updates,
            requests,
            decisions,
        }));

        let info = AgentInfoDto {
            id: id.clone(),
            cli: label.to_owned(),
            command: cli.display_command(),
            session: Some(session_str),
            state: AgentStateDto::Running,
        };
        self.registry.insert(
            id.clone(),
            AgentEntry {
                info: info.clone(),
                cmd_tx,
                join,
            },
        );
        tracing::info!(
            agent = %id,
            cli = label,
            session = %info.session.as_deref().unwrap_or("-"),
            "agent spawned (ACP session established)"
        );
        Ok(info)
    }

    /// 运行中 agent 摘要（id 升序；brief `list`）。
    #[must_use]
    pub fn list(&self) -> Vec<AgentInfoDto> {
        self.registry.snapshot()
    }

    /// 停止请求（投递语义——brief `stop`）：常驻任务执行优雅 shutdown
    /// （ACP SIGTERM→宽限→SIGKILL 组清扫 / Windows taskkill /T /F；树 kill
    /// 复用 T4A——无孤儿）。状态 → `Stopping`（常驻任务退出时移除条目）。
    pub fn stop(&self, id: &str) -> Result<(), AgentHostError> {
        self.registry
            .send_command(id, AgentCommand::Stop, AgentStateDto::Stopping)
    }

    /// 发送 prompt（投递语义——e2e / `tess agent prompt` 驱动）。prompt
    /// 在途 → 常驻任务 warn + 忽略（单 prompt 不变量，v1 无排队）。
    /// **Stopping** 状态 → [`AgentHostError::AgentStopping`]（fix round
    /// Minor 7：诚实错误，不翻状态）。
    pub fn prompt(&self, id: &str, text: &str) -> Result<(), AgentHostError> {
        self.registry.send_prompt(id, text.to_owned())
    }

    /// daemon 关停：全部 agent 投递 Stop + await 常驻任务退出（确定性拆除；
    /// 每 agent 的 shutdown 内含无条件 SIGKILL 组清扫 / taskkill——无孤儿）。
    pub async fn stop_all(&self) {
        for (cmd_tx, join) in self.registry.take_all() {
            let _ = cmd_tx.send(AgentCommand::Stop);
            let _ = join.await;
        }
    }
}

impl AgentControlSource for AgentHost {
    fn list(&self) -> Vec<AgentInfoDto> {
        AgentHost::list(self)
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        AgentHost::stop(self, id).map_err(|e| e.to_string())
    }

    fn prompt(&self, id: &str, text: &str) -> Result<(), String> {
        AgentHost::prompt(self, id, text).map_err(|e| e.to_string())
    }
}

/// 30s 超时包装（继承项 #2）：超时 → [`AgentHostError::Startup`]（cause
/// 含阶段名）；内层 Err 同样映射 Startup（cause 含底层错误）——启动三联
/// 任一失败都是 fail-fast（daemon 不占端点），无"部分成功"中间态。
async fn timeout_or<T>(
    timeout: std::time::Duration,
    future: impl std::future::Future<Output = Result<T, acp::AcpError>>,
    id: &str,
    stage: &str,
) -> Result<T, AgentHostError> {
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(AgentHostError::Startup {
            id: id.to_owned(),
            cause: format!("{stage}: {e}"),
        }),
        Err(_) => Err(AgentHostError::Startup {
            id: id.to_owned(),
            cause: format!("{stage} timed out after {}s", timeout.as_secs()),
        }),
    }
}

// ---------------------------------------------------------------------------
// 常驻任务（入站路由核心）
// ---------------------------------------------------------------------------

/// 常驻任务参数（spawn 时组装；move 进任务）。
struct RunArgs {
    id: String,
    client: AcpClient,
    session: SessionId,
    registry: Arc<AgentRegistry>,
    bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
    allow_injection: bool,
    cmd_rx: mpsc::UnboundedReceiver<AgentCommand>,
    updates: mpsc::Receiver<ServerNotification>,
    requests: mpsc::Receiver<AgentRequest>,
    decisions: broadcast::Receiver<(ApprovalId, ApprovalDecision)>,
}

/// pending 路由表项：bridge 审批 id → ACP 请求应答载荷。
struct PendingItem {
    /// ACP 入站请求 id（respond_permission / respond_fs_write 消费）。
    request_id: RequestId,
    kind: PendingKind,
}

enum PendingKind {
    /// ACP permission：选项列表（option_id, kind）——决策时选 allow/reject
    /// 选项（无对应 kind → 错误应答，记录于 report）。
    Permission {
        options: Vec<(String, PermissionOptionKind)>,
    },
    /// fs/write_text_file hold：路径 + 内容（approve → 宿主写盘；bridge
    /// 不执行文件写——载荷无内容，protocol::bridge 文档钉扎）。
    FsWrite { path: PathBuf, content: String },
}

/// agent 常驻循环（继承项 #4：RESIDENT——消费循环不随单事件退出）。
///
/// 退出路径：Stop 命令 / 控制通道拆除 / 决策广播关闭（bridge drop =
/// daemon 拆除）→ graceful；requests channel 关闭（agent 进程死亡）→
/// 非 graceful。退出清理：pending auto-reject → 注册表移除 → 优雅 shutdown。
async fn run_agent(args: RunArgs) {
    let RunArgs {
        id,
        client,
        session,
        registry,
        bridge,
        allow_injection,
        mut cmd_rx,
        mut updates,
        mut requests,
        mut decisions,
    } = args;

    let mut pending: HashMap<u64, PendingItem> = HashMap::new();
    // prompt 在途（拥有型 future——'static，不借用 client；单 prompt
    // 不变量归宿主，继承项 #1）。
    let mut prompt_fut: Option<PromptFuture> = None;
    let mut graceful = true;

    loop {
        tokio::select! {
            // ── 控制通道（IPC AgentPrompt / AgentStop 投递）──
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(AgentCommand::Prompt { text }) => {
                        if prompt_fut.is_some() {
                            tracing::warn!(
                                agent = %id,
                                "prompt already in flight; new prompt ignored (one-prompt-at-a-time)"
                            );
                        } else {
                            match client.prompt_owned(&session, vec![text.as_str().into()]) {
                                Ok(fut) => {
                                    prompt_fut = Some(fut);
                                    tracing::info!(agent = %id, "prompt dispatched");
                                }
                                Err(e) => {
                                    tracing::error!(agent = %id, error = %e, "prompt dispatch failed");
                                }
                            }
                        }
                    }
                    // Stop 命令或宿主拆除（cmd_tx drop）→ 退出。
                    Some(AgentCommand::Stop) | None => break,
                }
            }
            // ── 入站请求（路由核心）──
            req = requests.recv() => {
                match req {
                    Some(AgentRequest::Permission(request_id, params)) => {
                        PermissionRouter {
                            client: &client,
                            bridge: &bridge,
                            agent: &id,
                            session: &session,
                            allow_injection,
                            pending: &mut pending,
                        }
                        .route(request_id, params)
                        .await;
                    }
                    Some(AgentRequest::FsRead(_, params, scope_denial)) => {
                        // T4A：lib 自动读取 + 应答（fs_read 能力通告）。
                        // fix round Important 2：lib 按 fs_read_root scope 门控
                        // （越界 → 错误应答、不读盘）；宿主审计**诚实记录
                        // scope 结果**（allow：path / deny：path + 原因）。
                        let summary = match scope_denial {
                            Some(reason) => format!(
                                "path={} (scope DENIED: {reason})",
                                params.path.display()
                            ),
                            None => format!("path={}", params.path.display()),
                        };
                        if let Err(e) =
                            bridge.lock().await.log_tool_call(&id, "fs.read_text_file", &summary, None)
                        {
                            tracing::error!(
                                agent = %id,
                                error = %e,
                                "fs.read audit failed (read already fulfilled by library; honest log)"
                            );
                        }
                    }
                    Some(AgentRequest::FsWrite(request_id, params)) => {
                        // hold 模式（fs_write_approval=true）：lib 不写盘、
                        // responder 暂存；宿主创建审批 → 决策广播 → 写盘 +
                        // respond_fs_write。fail-closed：审计失败 → Err 应答。
                        let action = PermissionAction::FsWrite {
                            path: params.path.clone(),
                        };
                        let source = AgentSource {
                            agent: id.clone(),
                            session: Some(session.0.to_string()),
                        };
                        match bridge.lock().await.request_permission(action, source) {
                            Ok(approval_id) => {
                                pending.insert(
                                    approval_id.as_u64(),
                                    PendingItem {
                                        request_id,
                                        kind: PendingKind::FsWrite {
                                            path: params.path.clone(),
                                            content: params.content.clone(),
                                        },
                                    },
                                );
                                tracing::info!(
                                    agent = %id,
                                    approval = approval_id.as_u64(),
                                    path = %params.path.display(),
                                    "fs write approval created (held)"
                                );
                            }
                            Err(RequestError::Audit(e)) => {
                                tracing::error!(
                                    agent = %id,
                                    error = %e,
                                    "audit write failed; refusing fs write (fail-closed)"
                                );
                                let _ = client
                                    .respond_fs_write(
                                        request_id,
                                        Err(format!("audit write failed (fail-closed): {e}")),
                                    )
                                    .await;
                            }
                            // T9：FsWrite 无 pane → 租约门结构上不可达拒绝；
                            // 防御性诚实分支（不声称审计失败——错误类别 honesty）。
                            Err(RequestError::Lease(e)) => {
                                tracing::error!(
                                    agent = %id,
                                    error = %e,
                                    "pane lease denial on fs write (structurally unreachable); refusing"
                                );
                                let _ = client
                                    .respond_fs_write(
                                        request_id,
                                        Err(format!("request refused (pane lease gate): {e}")),
                                    )
                                    .await;
                            }
                        }
                    }
                    // v1 client 无 terminal/* 处理：lib 已以 -32601 应答
                    // （T0 方法需求清单——诚实拒绝）；宿主仅观测。
                    Some(AgentRequest::Terminal(_, _))
                    | Some(AgentRequest::Other(_, _, _)) => {
                        tracing::debug!(
                            agent = %id,
                            "unsupported agent request (library responded -32601)"
                        );
                    }
                    None => {
                        // agent 进程死亡 / 连接丢失 → requests channel 关闭。
                        tracing::error!(
                            agent = %id,
                            "agent connection lost (process died?); cleaning up"
                        );
                        graceful = false;
                        break;
                    }
                }
            }
            // ── session/update 通知（事件回流观测）──
            upd = updates.recv() => {
                match upd {
                    Some(ServerNotification::Update(n)) => {
                        // 事件回流：文本块 → debug 日志（e2e 证据通道：daemon
                        // stderr → 脚本捕获）；其余 update 类型 → 判别日志。
                        match &n.update {
                            SessionUpdate::AgentMessageChunk(chunk) => {
                                if let ContentBlock::Text(text) = &chunk.content {
                                    // T4B e2e run 3 实证：lib 首块过滤存在 chunk/响应
                                    // 处理时序竞态（startup 块先于 new_session meta
                                    // 落存到达 → 穿透）。宿主侧第二道防线：宿主消费
                                    // updates 在 new_session 返回之后（确定性）——
                                    // match-only 抑制（fix round Minor 2：仅逐字
                                    // match 移除条目，前置非 match 块不解除防线；
                                    // 继承裁决 #5：startup-info 零泄漏用户面）。
                                    if client.match_startup_info(&n.session_id, &text.text) {
                                        tracing::debug!(
                                            agent = %id,
                                            "startup-info chunk suppressed (host-side race guard)"
                                        );
                                    } else {
                                        tracing::debug!(
                                            agent = %id,
                                            text = %text.text,
                                            "agent message chunk"
                                        );
                                    }
                                }
                            }
                            other => {
                                tracing::debug!(agent = %id, update = ?other, "session update");
                            }
                        }
                    }
                    Some(ServerNotification::UnknownUpdate(_)) => {
                        tracing::debug!(agent = %id, "unknown session update type (tolerated)");
                    }
                    Some(ServerNotification::Other(method, _)) => {
                        tracing::debug!(agent = %id, method = %method, "other notification");
                    }
                    // updates channel 关闭 = agent 死亡；requests 分支为主
                    // 信号（此处无需动作）。
                    None => {}
                }
            }
            // ── 决策广播（bridge resolve → 宿主应答 agent）──
            dec = decisions.recv() => {
                match dec {
                    Ok((approval_id, decision)) => {
                        // 广播跨全部 agent 共享——过滤：仅处理本 agent 的
                        // pending（他人审批 / 已消费 → 忽略）。
                        let Some(item) = pending.remove(&approval_id.as_u64()) else {
                            continue;
                        };
                        handle_decision(&client, item, decision).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        // 决策不可恢复（记录：与 prompt 无硬超时同一暴露
                        // 口径——T8 watchdog 候选）。
                        tracing::error!(
                            agent = %id,
                            lagged = n,
                            "decision broadcast lagged; pending decisions unrecoverable"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // bridge drop = daemon 拆除。
                        tracing::debug!(agent = %id, "decision broadcast closed (daemon teardown)");
                        break;
                    }
                }
            }
            // ── prompt 完成（拥有型 future 跨分支驱动）──
            res = async {
                match prompt_fut.as_mut() {
                    Some(fut) => fut.as_mut().await,
                    // 守卫分支（`if prompt_fut.is_some()`）保证不可达；类型
                    // 对齐需要——pending future 永不完成。
                    None => std::future::pending::<Result<PromptResponse, AcpError>>().await,
                }
            }, if prompt_fut.is_some() => {
                prompt_fut = None;
                match res {
                    Ok(resp) => {
                        tracing::info!(
                            agent = %id,
                            stop_reason = ?resp.stop_reason,
                            "prompt completed"
                        );
                    }
                    Err(e) => {
                        tracing::error!(agent = %id, error = %e, "prompt failed");
                    }
                }
            }
        }
    }

    // ── 退出清理（brief Step 2：断连 → pending 清理 + 无孤儿）──
    // 放弃在途 prompt（drop → SDK $/cancel_request；agent 已死亡 / 停止中）。
    drop(prompt_fut);
    // pending auto-reject：agent 已不在——审批永无法履约；系统侧拒绝
    // （决策记录 agent 归属不变；用户从未决策的诚实口径记录于 report）。
    for (approval_id, _) in pending.drain() {
        let _ = bridge
            .lock()
            .await
            .resolve(ApprovalId::from_u64(approval_id), ApprovalDecision::Reject)
            .await;
        tracing::warn!(
            agent = %id,
            approval = approval_id,
            "pending approval auto-rejected (agent exited)"
        );
    }
    registry.remove(&id);
    if graceful {
        // AcpClient::shutdown：SIGTERM → 宽限 → 无条件 SIGKILL 组清扫
        // （unix）/ taskkill /T /F（Windows）；消费 self → Drop 树 kill
        // 兜底（T4A 复用——无孤儿）。
        if let Err(e) = client.shutdown().await {
            tracing::warn!(
                agent = %id,
                error = %e,
                "agent shutdown reported error (tree-kill fallback still ran)"
            );
        }
    }
    tracing::info!(agent = %id, graceful, "agent host task exited");
}

// ---------------------------------------------------------------------------
// permission 路由（分类 → 门 → bridge）
// ---------------------------------------------------------------------------

/// permission 路由上下文（resident loop 借用集合——避免巨型函数参数）。
struct PermissionRouter<'a> {
    client: &'a AcpClient,
    bridge: &'a Arc<tokio::sync::Mutex<ApprovalBridge>>,
    agent: &'a str,
    session: &'a SessionId,
    allow_injection: bool,
    pending: &'a mut HashMap<u64, PendingItem>,
}

impl PermissionRouter<'_> {
    /// 路由一个 `session/request_permission`（分类 → allow_injection 门 →
    /// bridge 创建审批 → pending 路由表）。`&mut self`：`pending` 路由表
    /// 登记（borrow 自 resident loop 的 `&mut`）。
    async fn route(&mut self, request_id: RequestId, params: RequestPermissionParams) {
        let fields = &params.tool_call.fields;
        let kind = fields.kind;
        let options: Vec<(String, PermissionOptionKind)> = params
            .options
            .iter()
            .map(|o| (o.option_id.0.to_string(), o.kind))
            .collect();

        // 分类（T4B 映射）：kind=Execute → Inject（终端注入）；其余 → Other。
        if kind == Some(ToolKind::Execute) {
            let command = fields
                .raw_input
                .as_ref()
                .and_then(|v| v.get("command"))
                .and_then(|c| c.as_str());
            let Some(command) = command else {
                // execute 无 command → 无可注入文本 → 降级 Other（诚实：
                // description 承载决策）。
                let description =
                    permission_description(fields.title.as_deref(), fields.name.as_deref(), kind);
                self.create(PermissionAction::Other { description }, request_id, options)
                    .await;
                return;
            };
            // allow_injection 门（§9.5 语义延伸）：Inject 类请求无 flag
            // **不创建**——agent 收 "injection disabled" 错误（brief 行 32；
            // FsWrite/Other 不受此门——记录）。
            if !self.allow_injection {
                tracing::warn!(
                    agent = %self.agent,
                    "injection disabled: permission request refused (no approval created)"
                );
                if let Err(e) = self
                    .client
                    .reject_permission(
                        request_id,
                        "injection disabled: daemon started without --allow-injection",
                    )
                    .await
                {
                    tracing::error!(agent = %self.agent, error = %e, "reject_permission failed");
                }
                return;
            }
            // Inject 目标 = daemon 首个 pane（T4B 映射；多 pane 选择属
            // Phase 2+）。无 pane → 诚实拒绝（不创建审批）。
            let panes = self.bridge.lock().await.list_panes().await;
            let Some(pane) = panes.first() else {
                tracing::warn!(
                    agent = %self.agent,
                    "no terminal pane available; injection permission refused"
                );
                if let Err(e) = self
                    .client
                    .reject_permission(request_id, "no terminal pane available for injection")
                    .await
                {
                    tracing::error!(agent = %self.agent, error = %e, "reject_permission failed");
                }
                return;
            };
            self.create(
                PermissionAction::Inject {
                    pane: pane.clone(),
                    text: command.to_owned(),
                },
                request_id,
                options,
            )
            .await;
        } else {
            let description =
                permission_description(fields.title.as_deref(), fields.name.as_deref(), kind);
            self.create(PermissionAction::Other { description }, request_id, options)
                .await;
        }
    }

    /// 创建审批（bridge `request_permission`）+ pending 路由表登记。
    /// fail-closed（R15）：审计失败 → 错误应答 agent（无 pending）。
    /// T9（D14/M3）：租约拒绝 → **诚实错误应答**（不声称审计失败——携带
    /// 持有者 + force-take 修复提示；无 pending）。
    async fn create(
        &mut self,
        action: PermissionAction,
        request_id: RequestId,
        options: Vec<(String, PermissionOptionKind)>,
    ) {
        let source = AgentSource {
            agent: self.agent.to_owned(),
            session: Some(self.session.0.to_string()),
        };
        // T9：租约拒绝提示需要 pane（仅 Inject）——action 移入前取出。
        let pane_hint = match &action {
            PermissionAction::Inject { pane, .. } => Some(pane.clone()),
            PermissionAction::FsWrite { .. } | PermissionAction::Other { .. } => None,
        };
        match self.bridge.lock().await.request_permission(action, source) {
            Ok(approval_id) => {
                self.pending.insert(
                    approval_id.as_u64(),
                    PendingItem {
                        request_id,
                        kind: PendingKind::Permission { options },
                    },
                );
                tracing::info!(
                    agent = %self.agent,
                    approval = approval_id.as_u64(),
                    "permission approval created"
                );
            }
            Err(RequestError::Audit(e)) => {
                tracing::error!(
                    agent = %self.agent,
                    error = %e,
                    "audit write failed; refusing permission request (fail-closed)"
                );
                if let Err(e2) = self
                    .client
                    .reject_permission(request_id, "audit write failed (fail-closed)")
                    .await
                {
                    tracing::error!(
                            agent = %self.agent,
                            error = %e2,
                            "reject_permission failed after audit failure"
                    );
                }
            }
            Err(RequestError::Lease(e)) => {
                // T9（D14）：pane 租约被其他持有者占用 → 拒绝（无 pending）。
                // 诚实错误：错误类别 = 租约（非审计）；携带持有者（e 的
                // Display）+ 用户修复路径（force-take 提示——D14 用户优先级）。
                tracing::warn!(
                    agent = %self.agent,
                    error = %e,
                    "permission request refused by pane lease gate (fail-closed)"
                );
                let hint = pane_hint
                    .map(|pane| {
                        format!("; user can run 'tess pane force-take {pane}' to take over")
                    })
                    .unwrap_or_default();
                if let Err(e2) = self
                    .client
                    .reject_permission(
                        request_id,
                        &format!("request refused (pane lease gate): {e}{hint}"),
                    )
                    .await
                {
                    tracing::error!(
                        agent = %self.agent,
                        error = %e2,
                        "reject_permission failed after lease denial"
                    );
                }
            }
        }
    }
}

/// Other 类权限的决策描述：title > name > kind 标签 > 兜底。
fn permission_description(
    title: Option<&str>,
    name: Option<&str>,
    kind: Option<ToolKind>,
) -> String {
    title
        .map(str::to_owned)
        .or_else(|| name.map(str::to_owned))
        .unwrap_or_else(|| match kind {
            Some(kind) => format!("permission request ({kind:?})"),
            None => "permission request".to_owned(),
        })
}

// ---------------------------------------------------------------------------
// 决策履约（respond_permission / 写盘 + respond_fs_write）
// ---------------------------------------------------------------------------

/// 决策广播 → agent 应答（prompt 路由表已映射回 ACP request_id + 载荷）。
async fn handle_decision(client: &AcpClient, item: PendingItem, decision: ApprovalDecision) {
    match item.kind {
        PendingKind::Permission { options } => {
            let option_id = match decision {
                // approve：AllowOnce > AllowAlways。**无 allow 类选项 → None**
                // （Important 1 / fix round：修复前 `options.first()` 兜底会在
                // agent 仅提供 reject 类选项时选中 reject——用户 approve 在
                // agent 侧变成拒绝，而审计记录 approve（意图反转）。现在落入
                // 下方诚实错误应答；审计仍记录用户实际决策）。
                ApprovalDecision::Approve => options
                    .iter()
                    .find(|(_, kind)| *kind == PermissionOptionKind::AllowOnce)
                    .or_else(|| {
                        options
                            .iter()
                            .find(|(_, kind)| *kind == PermissionOptionKind::AllowAlways)
                    }),
                // reject：RejectOnce > RejectAlways；无 reject 选项 →
                // None（错误应答——schema Cancelled 语义专用于 prompt
                // 取消，记录于 report）。
                ApprovalDecision::Reject => options
                    .iter()
                    .find(|(_, kind)| *kind == PermissionOptionKind::RejectOnce)
                    .or_else(|| {
                        options
                            .iter()
                            .find(|(_, kind)| *kind == PermissionOptionKind::RejectAlways)
                    }),
            };
            match option_id {
                Some((option_id, _)) => {
                    if let Err(e) = client.respond_permission(item.request_id, option_id).await {
                        tracing::error!(error = %e, "respond_permission failed");
                    }
                }
                None => {
                    // agent 未提供对应类别选项 → 诚实错误应答（记录于 report）。
                    // approve 无 allow 类（Important 1）与 reject 无 reject 类
                    // 同一机制：错误帧送达 agent，不伪造选项选中。
                    let reason = match decision {
                        ApprovalDecision::Approve => {
                            "agent offered no allow-class permission option (user approved; honest error to agent)"
                        }
                        ApprovalDecision::Reject => "agent offered no matching permission option",
                    };
                    tracing::warn!(decision = ?decision, "{reason}");
                    let _ = client.reject_permission(item.request_id, reason).await;
                }
            }
        }
        PendingKind::FsWrite { path, content } => match decision {
            // approve → 宿主履约写盘（bridge 不执行——载荷无内容）+ 应答。
            ApprovalDecision::Approve => match tokio::fs::write(&path, content.as_bytes()).await {
                Ok(()) => {
                    tracing::info!(path = %path.display(), "fs write fulfilled after approval");
                    let _ = client.respond_fs_write(item.request_id, Ok(())).await;
                }
                Err(e) => {
                    tracing::error!(
                        path = %path.display(),
                        error = %e,
                        "fs write failed after approval"
                    );
                    let _ = client
                        .respond_fs_write(item.request_id, Err(format!("write failed: {e}")))
                        .await;
                }
            },
            // reject → 错误应答（fs/write 无 "rejected" outcome——唯一
            // 机制；记录于 report）。
            ApprovalDecision::Reject => {
                tracing::info!(path = %path.display(), "fs write rejected by user");
                let _ = client
                    .respond_fs_write(item.request_id, Err("rejected by user".to_owned()))
                    .await;
            }
        },
    }
}

// ---------------------------------------------------------------------------
// 单元测试（AgentCli spec 解析 / 命令解析——纯函数面）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_clis() {
        assert_eq!(AgentCli::parse("pi-acp").expect("pi-acp"), AgentCli::PiAcp);
        assert_eq!(
            AgentCli::parse("opencode").expect("opencode"),
            AgentCli::OpenCode
        );
    }

    #[test]
    fn parse_custom_spec_splits_command_and_args() {
        let cli = AgentCli::parse("custom:my-agent:--flag:value").expect("custom spec");
        assert_eq!(
            cli,
            AgentCli::Custom {
                command: "my-agent".to_owned(),
                args: vec!["--flag".to_owned(), "value".to_owned()],
            }
        );
    }

    #[test]
    fn parse_custom_without_args() {
        let cli = AgentCli::parse("custom:my-agent").expect("custom no-args");
        assert_eq!(
            cli,
            AgentCli::Custom {
                command: "my-agent".to_owned(),
                args: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_rejects_bad_specs() {
        assert!(matches!(
            AgentCli::parse("bogus"),
            Err(AgentHostError::Spec(_))
        ));
        assert!(matches!(
            AgentCli::parse("custom:"),
            Err(AgentHostError::Spec(_))
        ));
        assert!(matches!(
            AgentCli::parse("custom::args"),
            Err(AgentHostError::Spec(_))
        ));
    }

    #[test]
    fn pi_acp_resolves_to_npx_spike_command() {
        let (command, args) = AgentCli::PiAcp.resolve();
        // Windows：`npx.cmd`（批处理文件；CreateProcess 不解析 PATHEXT 裸名
        // ——e2e_phase1_smoke 首跑 "program not found" 实证）。unix：`npx`。
        #[cfg(windows)]
        assert_eq!(command, "npx.cmd");
        #[cfg(not(windows))]
        assert_eq!(command, "npx");
        assert_eq!(
            args,
            vec![
                "-y",
                "--package=pi-acp",
                "--package=@earendil-works/pi-coding-agent",
                "pi-acp"
            ]
        );
    }

    #[test]
    fn display_command_joins_args() {
        let cli = AgentCli::Custom {
            command: "agent".to_owned(),
            args: vec!["--a".to_owned(), "b".to_owned()],
        };
        assert_eq!(cli.display_command(), "agent --a b");
        assert_eq!(AgentCli::PiAcp.label(), "pi-acp");
        assert_eq!(AgentCli::OpenCode.label(), "opencode");
        assert_eq!(
            AgentCli::Custom {
                command: "x".to_owned(),
                args: Vec::new()
            }
            .label(),
            "custom"
        );
    }
}
