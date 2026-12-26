//! `tessd daemon` 真实托管（T9 Step 0——T7 报告 §8.1 全量交接；T2 接线
//! scrollback collector + ring store；T3 接线 workspace 索引 + 联合事件；
//! T4B 接线 ACP agent 宿主——共享 bridge + `--agent` fail-fast spawn）。
//!
//! 占位 → 真实托管（brief 行 42-53 伪代码逐条 + T2/T3 增补）：
//!
//! ```text
//! tessd daemon
//!   → 构建事件总线（EventBus，容量 256）
//!   → 构建 scrollback store（config ring 帽：8 MiB/pane + 64 MiB 全局）
//!   → （T3）--workspace 给出 → init_workspace：RepoIndex::open（非 git →
//!     fail-fast）+ 后台**分块** full_scan（spawn_blocking；批间释放索引锁
//!     ——fix round Important 3）+ JointStore
//!   → spawn_collector 订阅总线（同步订阅先于后端 spawn——无丢事件窗口；
//!     T3：JointFeed 喂联合事件）
//!   → 构建后端（T10：`--backend <pty|tmux>`——`pty` = PtyBackend headless
//!     会话（默认，全平台）；`tmux` = TmuxBackend::attach control mode
//!     （仅 unix；Windows → 诚实错误 "tmux backend requires unix (WSL)"，
//!     无静默回退））
//!   → 打开审计链（config.audit sink：Dir = 轮转 / File = hermetic 单文件）
//!   → （T4B）ApprovalBridge 由本模块构造（daemon 自建——与 AgentHost 共享；
//!     serve_with_bridge 注入 IPC server）
//!   → （T4B）--agent 给出 → AgentHost::spawn_agent 逐一启动（spawn /
//!     initialize / new_session 各 30s 超时；**先于 bind**——fail-fast：
//!     任一失败 → stop_all 清理已启动 agent + 不占端点）
//!   → IpcServer::bind(config.socket_path)     // unix 0600 / Windows 命名管道
//!   → serve_with_bridge(bridge,
//!           ServeOptions { tool_policy: ToolPolicy { allow_injection, enabled },
//!                         agent: DAEMON_AGENT_LABEL,
//!                         scrollback: SharedScrollbackStore,
//!                         index: RepoIndexSource, joint: JointStoreSource,
//!                         agents: AgentHost, context: ContextDaemonSource })
//!   → 持有 JoinHandle；运行至进程终止（ctrl-c / SIGTERM）→ agents.stop_all
//!     → abort → 优雅退出
//! ```
//!
//! **接线注意（§8.1 逐条合规，详表见 task-9-step0-report；T4B 增补 item 1）**：
//! 1. serve 收 `Box<dyn SessionBackend>`（`: Send` 永久契约）与审计路径；
//!    **ApprovalBridge 由本模块构造**（T4B 起——`ApprovalBridge::new` 后包
//!    `Arc<tokio::sync::Mutex>`，与 [`AgentHost`] 共享，经 `serve_with_bridge`
//!    注入；§4.6:262 ACP 原生权限请求与 MCP 注入审批统一 bridge + 审计链。
//!    T4B 前由 serve 内部自建——`serve` 仍保留该便利入口，daemon 不再走）。
//! 2. `ServeOptions.allow_injection` 唯一来源 = `tessd daemon --allow-injection`
//!    （§9.5 门控；[`serve_options`] 直通，默认 `false`）。
//! 3. Hello 握手硬依赖：IPC server 正确响应（T7 实现，本接线不破坏——
//!    daemon_ui / daemon_ipc 测试钉扎握手链路）。
//! 4. Windows 命名管道 `first_pipe_instance(true)` 语义保留（T7 bind 实现）；
//!    bind 失败经 [`classify_bind_failure`] 映射为清晰 "already running"
//!    （镜像 unix 存活探测语义——跨平台一致的用户可见错误）。
//! 5. accept 循环失败 → `tracing::error!`（protocol 层 emit，本层订阅者渲染
//!    stderr——不静默；T7 占位注释已解除）。
//! 6. 停止机制 = [`tokio::task::JoinHandle::abort`]；abort 取消 owning task
//!    → bridge/backend drop → PTY master 句柄关闭 → shell 退出（优雅拆除）；
//!    终止路径 = ctrl-c（全平台）+ SIGTERM（unix，systemd/容器 stop）。
//!    collector 随 bus 关闭自行退出（backend drop → sender drop →
//!    `RecvError::Closed`）；[`run`] 仍显式 abort + await（确定性拆除）。
//! 7. `read_scrollback` 真实读取（T2/R17 关闭）：collector 摄入 bus 事件 →
//!    `ScrollbackStore`（ring buffer + 块索引）→ IPC 经
//!    [`SharedScrollbackStore`]（`protocol::ipc::ScrollbackSource`）读取。
//! 8. T3 workspace 接线：`--workspace` → [`init_workspace`]（RepoIndex::open
//!    校验 git 仓库——非 git fail-fast 不占端点；后台**分块** full_scan 经
//!    `spawn_blocking`（批间释放索引锁——fix round Important 3）——不阻塞
//!    daemon 启动）→ IPC 经 [`RepoIndexSource`] /
//!    [`JointStoreSource`] 服务 `index.*` / `context.joint_events`；collector
//!    完成块经 [`JointFeed`]（cwd workspace 前缀过滤 → 锁无关 repo_state →
//!    compose → push；不持索引锁）。
//!    无 `--workspace` → index/joint 源 None → 请求结构化错误（诚实报告）。
//! 9. T9 pane 租约门（D14/M3）：`LeaseGateAdapter`（`config.pane_lease_ttl`，
//!    默认 60s）经 `ApprovalBridge::with_lease_gate` 接线——bridge 注入前
//!    `ensure` 检查（他人持有 → fail-closed 拒绝）；常驻 sweeper 任务周期
//!    清除过期租约（interval = max(ttl/4, 1s)；acquire 侧惰性过期保证正确性
//!    不依赖 sweeper）；`run` 关停 abort + await（确定性拆除）。
//!
//! **安全不变量**：stdout 保留给 MCP stdio 通道（本模块运营日志一律经
//! tracing → stderr，见 main.rs `init_tracing`）；无网络监听（仅 unix
//! socket / Windows 命名管道，§9.3）；agent 永不直接持有 PTY 句柄（经
//! `tessd mcp` stdio → IPC → bridge → 后端）；silent-exec = 0（注入仅经
//! 审批 bridge + 审计，T7/T8 钉扎）。
//!
//! **SessionHost 决策（brief 行 68）**：不引入注册 API——serve 契约为单一
//! 拥有 `Box<dyn SessionBackend>`（T7 单拥有者模型），注册表交接引用须
//! take/clone API（投机复杂度）；Phase 0 每 daemon 恰一后端。daemon 直接
//! 构建后端传 serve；`host::SessionHost` 保持空壳（Phase 1 多后端托管候选）。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use context::blocks::rfc3339;
use context::index::{RepoIndex, RepoState, Symbol, SymbolKind};
use context::joint::JointStore;
use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{ApprovalBridge, LeaseGate};
use protocol::ipc::{
    AgentControlSource, CommandBlockDto, ContextSource, IndexSource, IndexStatusDto, IpcServer,
    JointEventDto, JointSource, RepoStateDto, ScanStatsDto, ScrollbackSource, ServeOptions,
    SymbolDto, SymbolKindDto, ToolPolicy,
};
use session::SessionBackend;
use session::bus::EventBus;
use session::pty::PtyBackend;
#[cfg(unix)]
use session::tmux::TmuxBackend;

use crate::agent_host::AgentHost;
use crate::config::{AuditSink, BackendKind, Config};
use crate::host::DEFAULT_CHANNEL_CAPACITY;
use crate::lease::LeaseGateAdapter;
use crate::scrollback::{JointFeed, ScrollbackStore, SharedScrollbackStore, spawn_collector};

/// 守护进程实例级审计标签（[`ServeOptions::agent`]）。
///
/// 决策（brief 行 64；T8 报告 §7.1 交接）：`agent` 是 IPC server **实例级**
/// 标签（逐调用身份 / peer credential 属 Phase 1）。取 `"tessd"`——与
/// 二进制/crate 名一致：Phase 0 单实例托管下，全部 CLI 调用与 MCP 工具调用
/// 的审计记录落在该标签下，审计消费者可无歧义归属到 tessd 守护进程实例。
pub const DAEMON_AGENT_LABEL: &str = "tessd";

/// 后台分块扫描批大小（fix round Important 3）：委托
/// [`context::index::DEFAULT_SCAN_BATCH`]（批间释放索引锁——查询/repo_state/
/// collector 可交错；见 [`init_workspace`] 交互注记）。
pub const SCAN_BATCH_FILES: usize = context::index::DEFAULT_SCAN_BATCH;

/// 守护进程托管错误。
#[derive(Debug)]
pub enum DaemonError {
    /// 后端构建失败（shell 不可用 / PTY 创建失败）。
    Backend(session::pty::PtyError),
    /// tmux 后端构建失败（T10：`--backend tmux`——目标会话不存在 / tmux
    /// 不可用 / control-mode spawn 失败；fail-fast，不占端点）。
    /// `#[cfg(unix)]`：`session::tmux` 模块仅 unix 编译（Windows 上 tmux
    /// 后端经 [`DaemonError::BackendUnsupported`] 诚实拒绝）。
    #[cfg(unix)]
    Tmux(session::tmux::TmuxError),
    /// 后端在本平台不支持（T10：Windows `--backend tmux`——tmux 需
    /// unix/WSL；诚实错误，无静默回退 PtyBackend、无伪造成功）。
    BackendUnsupported(&'static str),
    /// IPC 端点绑定失败（already running / 权限 / 路径无效）。
    Bind {
        /// 目标端点路径。
        path: PathBuf,
        /// 底层 IO 错误（Windows 经 [`classify_bind_failure`] 映射）。
        source: std::io::Error,
    },
    /// 审计链打开 / serve 失败（目录不可写、尾行损坏 fail-closed 等）。
    Serve(std::io::Error),
    /// workspace 索引初始化失败（T3：`--workspace` 指向非 git 仓库 / git
    /// 不可运行——fail-fast，不占端点；消息含根路径 + 底层原因）。
    Workspace(String),
    /// agent 启动失败（T4B：`--agent` spawn/initialize/new_session 任一失败
    /// ——fail-fast，不占端点；已启动 agent 全部 [`AgentHost::stop_all`]
    /// 清理后返回；消息含 agent id + 底层原因）。
    Agent(String),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(e) => write!(f, "hosting backend failed: {e}"),
            #[cfg(unix)]
            Self::Tmux(e) => write!(f, "tmux backend failed: {e}"),
            // 诚实错误消息逐字呈现（T10 brief 钉扎："tmux backend requires
            // unix (WSL)"——无包装前缀，操作者/测试可精确匹配）。
            Self::BackendUnsupported(msg) => write!(f, "{msg}"),
            Self::Bind { path, source } => {
                write!(f, "cannot bind IPC endpoint {}: {source}", path.display())
            }
            Self::Serve(e) => write!(f, "ipc serve failed: {e}"),
            Self::Workspace(msg) => write!(f, "workspace index failed: {msg}"),
            Self::Agent(msg) => write!(f, "agent host failed: {msg}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(e) => Some(e),
            #[cfg(unix)]
            Self::Tmux(e) => Some(e),
            Self::Bind { source, .. } => Some(source),
            Self::Serve(e) => Some(e),
            Self::BackendUnsupported(_) | Self::Workspace(_) | Self::Agent(_) => None,
        }
    }
}

/// daemon 侧 IPC 源装配（T3）：scrollback / 索引 / 联合事件。[`serve_options`]
/// 直通 [`ServeOptions`]；`None` 源 → 对应请求结构化错误（诚实报告）。
///
/// 注：trait object 字段（`dyn ScrollbackSource` 等）非 Debug → 不派生
/// Debug（[`ServeOptions`] 同因）。
#[derive(Default)]
pub struct DaemonSources {
    /// scrollback 源（T2；[`SharedScrollbackStore`] 适配器）。
    pub scrollback: Option<Arc<dyn ScrollbackSource>>,
    /// 索引源（T3；[`RepoIndexSource`] 适配器，`--workspace` 接线）。
    pub index: Option<Arc<dyn IndexSource>>,
    /// 联合事件源（T3；[`JointStoreSource`] 适配器，`--workspace` 接线）。
    pub joint: Option<Arc<dyn JointSource>>,
    /// agent 控制源（T4B；[`crate::agent_host::AgentHost`]，`--agent` 接线）。
    pub agents: Option<Arc<dyn AgentControlSource>>,
    /// 上下文源（T5；[`crate::context_source::ContextDaemonSource`] 适配器，
    /// `--workspace` 接线）。`None` → context.* 请求结构化错误（诚实报告；
    /// 审计仍写——fail-closed P4）。
    pub context: Option<Arc<dyn ContextSource>>,
}

impl DaemonSources {
    /// 全部未接线（None → ReadScrollback / 索引 / 联合事件请求均结构化错误；
    /// 测试/特殊部署入口）。
    pub fn none() -> Self {
        Self::default()
    }
}

/// 构造 [`ServeOptions`]（逻辑层可测单元）：
/// - `tool_policy` 直通 config（§9.5 门控唯一来源 = daemon flag；T5：
///   `allow_injection` 并入 [`ToolPolicy`]，opt-in 组经 `--tool-group`）；
/// - `agent` = [`DAEMON_AGENT_LABEL`]（实例级审计标签）；
/// - `scrollback` / `index` / `joint` / `context` 直通 [`DaemonSources`]
///   （[`spawn_hosting`] 注入共享 store/索引/联合事件/上下文适配器；
///   测试/特殊部署可注入 `None` → 对应请求结构化错误）。
pub fn serve_options(config: &Config, sources: DaemonSources) -> ServeOptions {
    ServeOptions {
        tool_policy: ToolPolicy {
            enabled: config.tool_groups.iter().copied().collect(),
            allow_injection: config.allow_injection,
        },
        agent: DAEMON_AGENT_LABEL.to_owned(),
        scrollback: sources.scrollback,
        index: sources.index,
        joint: sources.joint,
        agents: sources.agents,
        context: sources.context,
    }
}

/// 平台默认 shell（PtyBackend headless 会话）：
/// - unix：`$SHELL`（回退 `/bin/sh`）；
/// - Windows：`$COMSPEC`（回退 `cmd.exe`）。
///
/// O2（brief 开放问题）：Windows 原生 shell 无 OSC 133 标记 → 原始输出
/// （结构化命令块属 WSL bash/zsh 路径）；`$COMSPEC`/cmd.exe 为最普遍可用
/// 选择。shell 不可用 → [`DaemonError::Backend`] fail-fast（不占端点）。
pub fn default_shell() -> String {
    #[cfg(unix)]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned())
    }
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned())
    }
}

/// 构建托管后端（T10：`--backend <pty|tmux>` 分支），输出事件发布到调用方
/// 传入的 `bus`（collector 订阅同一总线——T2）。
///
/// - [`BackendKind::Pty`]（默认）：一个 headless PTY 会话
///   （[`PtyBackend::spawn`]）——Phase 0 Windows 先行路径，全平台。
/// - [`BackendKind::Tmux`]：[`spawn_tmux_backend`]——unix attach 显式命名
///   tmux 会话（[`TmuxBackend::attach`] control mode）；Windows 诚实错误
///   （无静默回退）。
fn spawn_backend(bus: EventBus, config: &Config) -> Result<Box<dyn SessionBackend>, DaemonError> {
    match config.backend {
        BackendKind::Pty => {
            let shell = default_shell();
            let backend = PtyBackend::spawn(&shell, &[], bus).map_err(DaemonError::Backend)?;
            tracing::info!(shell = %shell, "hosting backend spawned (headless PTY session)");
            Ok(Box::new(backend))
        }
        BackendKind::Tmux => spawn_tmux_backend(bus, &config.tmux_session),
    }
}

/// tmux 后端构建（T10）：unix → [`TmuxBackend::attach`]（control-mode 子
/// 进程 + reader 线程；attach 显式命名会话——会话所有权不变量；会话缺失 /
/// tmux 不可用 → [`DaemonError::Tmux`] fail-fast，不占端点）。
///
/// **Output 载荷 = 真实终端字节**（`%output` 八进制解码后按序 emit——与
/// PtyBackend 同构；不同于 ZellijBackend 的事件 JSONL——TmuxBackend 无内容
/// 捕获前置条件，scrollback/context 消费者按终端内容处理字节成立）。
#[cfg(unix)]
fn spawn_tmux_backend(
    bus: EventBus,
    session: &str,
) -> Result<Box<dyn SessionBackend>, DaemonError> {
    let backend = TmuxBackend::attach(session, bus).map_err(DaemonError::Tmux)?;
    tracing::info!(session = %session, "hosting backend spawned (tmux control-mode attach)");
    Ok(Box::new(backend))
}

/// tmux 后端构建——Windows：诚实错误 "tmux backend requires unix (WSL)"
/// （T10 brief 钉扎；silent-exec=0 族——**无静默回退 PtyBackend、无伪造
/// 成功**；调用方 fail-fast，不占端点）。
#[cfg(windows)]
fn spawn_tmux_backend(
    _bus: EventBus,
    _session: &str,
) -> Result<Box<dyn SessionBackend>, DaemonError> {
    Err(DaemonError::BackendUnsupported(
        "tmux backend requires unix (WSL)",
    ))
}

/// 运行中的守护进程：owning task 句柄 + collector 句柄 + agent 宿主（停止
/// 机制 = [`JoinHandle::abort`]，§8.1 item 6；collector 亦随 bus 关闭自行
/// 退出——[`run`] 显式 abort + await 求确定性拆除；T4B：[`AgentHost`]
/// 关停经 [`AgentHost::stop_all`]——投递 Stop + await 常驻任务退出）。
///
/// 注：`Debug` 手工实现——[`AgentHost`]（持 bridge `Arc<Mutex>`）非 Debug；
/// `agents` 字段以 [`AgentHost::list`] 快照呈现（运行中 agent 摘要——调试
/// 有用；daemon_audit_v2 守卫仅持有 + Drop abort）。
impl fmt::Debug for RunningDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningDaemon")
            .field("handle", &self.handle)
            .field("collector", &self.collector)
            .field("agents", &self.agents.list())
            .field("lease_sweeper", &self.lease_sweeper)
            .finish()
    }
}

pub struct RunningDaemon {
    /// IPC server owning task 句柄（持有 bridge + 审计 + 后端）。
    pub handle: tokio::task::JoinHandle<()>,
    /// scrollback collector 句柄（T2；订阅 bus → store；T3 兼喂联合事件）。
    pub collector: tokio::task::JoinHandle<()>,
    /// agent 宿主（T4B；`--agent` 注册表——daemon 关停 [`AgentHost::stop_all`]）。
    pub agents: Arc<AgentHost>,
    /// pane 租约 sweeper 句柄（T9/D14/M3；周期清除过期租约——[`run`] 关停
    /// abort + await；acquire 侧惰性过期保证正确性不依赖此任务）。
    pub lease_sweeper: tokio::task::JoinHandle<()>,
}

/// workspace 源装配（T3）：索引 + 联合事件存储 + 根。
pub struct WorkspaceSources {
    /// 共享索引（IPC 查询/重建 + 后台分块扫描共用同一把锁；collector 摄入
    /// **不持**此锁——fix round Important 3，见 [`crate::scrollback::JointFeed`]）。
    pub index: Arc<Mutex<RepoIndex>>,
    /// 共享联合事件存储（collector 写 / IPC 读）。
    pub joint: Arc<Mutex<JointStore>>,
    /// workspace 根（collector cwd 前缀过滤 + repo_state_at 基准）。
    pub root: PathBuf,
}

/// 初始化 workspace 源（T3）：[`RepoIndex::open`]（校验 git 仓库——非 git /
/// git 不可运行 → [`DaemonError::Workspace`] fail-fast，不占端点）+ 后台
/// **分块** full_scan（brief："启动时后台低优先级 full_scan"——
/// `spawn_blocking`，不阻塞 daemon 启动；扫描失败 → error 日志，索引保持
/// 空/部分——诚实退化，不阻塞服务）。
///
/// **分块扫描**（fix round Important 3）：后台循环 = 锁 →
/// `scan_next_batch(SCAN_BATCH_FILES)` → **释放锁** → yield → 重复，直至
/// `done`。批间锁空闲 → IPC 查询/repo_state/collector 摄入可交错，避免
/// 单锁持有整个扫描时长（→ bus 256 溢出 → `Lagged` → 永久 scrollback
/// 丢失）。交互注记（scan ↔ collector ↔ bus 容量）：
/// - collector 摄入路径**不持索引锁**（[`JointFeed`] 经 `repo_state_at`
///   锁无关——见 scrollback.rs）→ feed 永不排队于扫描批；
/// - 扫描批持锁窗口 ≈ batch × 单文件解析（D17① 均值 ~7 ms/文件 → 32 文件
///   ≈ ~200 ms 典型上界）→ 批间查询阻塞有界；
/// - **T8 校准场景**："大仓库负载下扫描——collector 停滞 / Lagged 率"
///   （任务报告 §Concerns 记录；确定性停滞检测端到端测试不可行的理由见
///   tests/daemon_workspace.rs 交错测试文档）。
///
/// 扫描窗口语义：IPC 查询阻塞在索引锁上（诚实等待；窗口 = 单批耗时——
/// 非整轮扫描）。后台任务 fire-and-forget（daemon 拆除后进程退出即终止；
/// 无文件句柄长期持有）。
///
/// # Panics
///
/// `spawn_blocking` 要求 tokio runtime 上下文（[`spawn_hosting`] 为 async，
/// 恒在 runtime 内）。
fn init_workspace(root: &Path) -> Result<WorkspaceSources, DaemonError> {
    let index = RepoIndex::open(root)
        .map_err(|e| DaemonError::Workspace(format!("{}: {e}", root.display())))?;
    let index = Arc::new(Mutex::new(index));
    {
        let idx = Arc::clone(&index);
        tokio::task::spawn_blocking(move || {
            // 分块循环（fix round Important 3）：批间释放索引锁。
            loop {
                let progress = {
                    let mut guard = idx.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.scan_next_batch(SCAN_BATCH_FILES) {
                        Ok(p) => p,
                        Err(e) => {
                            // 批失败（git 消失等）→ 诚实退化：索引保持空/部分。
                            tracing::error!(
                                error = %e,
                                "workspace scan batch failed; index stays empty/partial (honest degradation)"
                            );
                            return;
                        }
                    }
                }; // 锁释放（批间窗口——查询/repo_state/collector 可交错）。
                if progress.done {
                    if let Some(stats) = progress.stats {
                        tracing::info!(
                            files = stats.files,
                            symbols = stats.symbols,
                            elapsed_ms = stats.elapsed.as_millis() as u64,
                            "workspace index scanned"
                        );
                    }
                    break;
                }
                std::thread::yield_now();
            }
        });
    }
    Ok(WorkspaceSources {
        index,
        joint: Arc::new(Mutex::new(JointStore::new())),
        root: root.to_path_buf(),
    })
}

/// 接线序列（逻辑层可测入口）：总线/store/workspace → collector → 后端 →
/// 审计链 → bridge → agent 宿主（T4B：`--agent` spawn，fail-fast）→ bind →
/// serve。
///
/// 次序按 brief 伪代码 + T2/T3/T4B 增补：workspace 初始化（非 git fail-fast）
/// 先于 collector spawn；collector **同步订阅**先于后端 spawn
/// （[`spawn_collector`] 在 `tokio::spawn` 前注册订阅——无"后端已发布、
/// 订阅未注册"丢事件窗口）；后端构建失败先报（不占端点）；审计链打开失败
/// （目录不可写 / 尾行损坏 fail-closed 等）→ [`DaemonError::Serve`]（不占
/// 端点）；T4B：bridge 由本模块构造（[`ApprovalBridge::new`]——与
/// [`AgentHost`] 共享，`serve_with_bridge` 注入 IPC server；§4.6:262 两条
/// 审批流统一）；agent spawn **先于 bind**（fail-fast：任一失败 →
/// [`AgentHost::stop_all`] 清理已启动 agent + 不占端点）；bind 失败
/// （already running 等）→ [`DaemonError::Bind`]（Windows 经
/// [`classify_bind_failure`] 映射清晰消息）。collector spawn 之后的失败
/// 路径 → agent stop_all + abort **+ await** collector（与 [`run`] 关停路径
/// 对称——确定性拆除，无任务泄漏；fix round Minor 7）。
///
/// **async**：错误路径需 await collector / agent（同步 fn 无法在 async
/// 调用方上下文中安全 block——全部调用方本就在 tokio runtime 内）。
pub async fn spawn_hosting(config: &Config) -> Result<RunningDaemon, DaemonError> {
    let bus = EventBus::new(DEFAULT_CHANNEL_CAPACITY);
    let store = Arc::new(Mutex::new(ScrollbackStore::new(
        config.ring_per_pane_bytes,
        config.ring_global_bytes,
    )));
    // T3：workspace 源（--workspace）。None → 索引/联合事件请求结构化错误
    // （"workspace not configured"——诚实报告）；初始化失败（非 git 仓库）→
    // fail-fast（collector 尚未 spawn，无泄漏）。
    let workspace = match &config.workspace_root {
        Some(root) => Some(init_workspace(root)?),
        None => None,
    };
    // JointFeed 不持索引锁（fix round Important 3）：repo_state 经 root
    // 锁无关计算——collector 摄入不排队于后台分块扫描。
    let joint_feed = workspace.as_ref().map(|w| JointFeed {
        joint: Arc::clone(&w.joint),
        root: w.root.clone(),
    });
    let collector = spawn_collector(bus.clone(), Arc::clone(&store), joint_feed);

    // 失败路径清理（collector abort+await 在 hosting_after_collector 内统一
    // 执行；agent stop_all 在此——bridge 仍活，宿主 Arc 携带返回）。
    match hosting_after_collector(config, bus, store, workspace, collector).await {
        Ok(daemon) => Ok(daemon),
        Err((e, Some(host))) => {
            host.stop_all().await;
            Err(e)
        }
        Err((e, None)) => Err(e),
    }
}

/// [`spawn_hosting`] 内层（collector 已订阅）：后端 → 审计 → bridge →
/// agent 宿主（T4B：`--agent` spawn 先于 bind——fail-fast）→ bind → serve。
///
/// 全部失败路径 abort + await collector（与 [`run`] 关停路径对称——确定性
/// 拆除，无任务泄漏）；返回 `Err((DaemonError, Option<Arc<AgentHost>>))`——
/// `Option` 携带已构造的 agent 宿主（agent spawn / serve 失败路径：调用方
/// `stop_all` 清理部分启动的 agent；后端/审计失败路径：宿主尚未构造 →
/// `None`）。
async fn hosting_after_collector(
    config: &Config,
    bus: EventBus,
    store: Arc<Mutex<ScrollbackStore>>,
    workspace: Option<WorkspaceSources>,
    collector: tokio::task::JoinHandle<()>,
) -> Result<RunningDaemon, (DaemonError, Option<Arc<AgentHost>>)> {
    let backend = match spawn_backend(bus.clone(), config) {
        Ok(b) => b,
        Err(e) => {
            collector.abort();
            let _ = collector.await;
            return Err((e, None));
        }
    };
    let audit = match open_audit_sink(&config.audit) {
        Ok(a) => a,
        Err(e) => {
            collector.abort();
            let _ = collector.await;
            return Err((e, None));
        }
    };
    // T4B：bridge 由 daemon 构造（不再由 serve 内部自建）——与 AgentHost
    // 共享同一实例（ACP 原生权限请求与 MCP 注入审批收敛同一 bridge +
    // 同一审计链，§4.6:262）；`serve_with_bridge` 注入 IPC server。
    // T9（D14/M3）：pane 租约门恒接线（daemon 生产路径——`with_lease_gate`；
    // bridge 注入前 `ensure` 检查，他人持有 → fail-closed 拒绝）。
    let leases = Arc::new(LeaseGateAdapter::new(config.pane_lease_ttl));
    let bridge = Arc::new(tokio::sync::Mutex::new(ApprovalBridge::with_lease_gate(
        backend,
        audit,
        Arc::clone(&leases) as Arc<dyn LeaseGate>,
    )));
    let host = Arc::new(AgentHost::new(Arc::clone(&bridge), config.allow_injection));

    // T9：租约 sweeper 常驻任务——周期清除过期租约（事件经
    // `LeaseRegistry::sweep_expired` tracing + map 卫生；acquire 侧惰性过期
    // 保证正确性不依赖此任务时序）。interval = max(ttl/4, 1s)——过期检测
    // 延迟 ≤ 1/4 TTL（默认 60s → 15s 粒度）。
    let lease_sweeper = {
        let leases = Arc::clone(&leases);
        let interval = (config.pane_lease_ttl / 4).max(Duration::from_secs(1));
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                leases.sweep_expired();
            }
        })
    };

    // T4B：--agent spawn——**先于 bind**（fail-fast：任一失败 → stop_all
    // 清理已启动 agent + 不占端点；`DaemonError::Agent`）。
    for cli in &config.agents {
        if let Err(e) = host.spawn_agent(cli.clone()).await {
            collector.abort();
            let _ = collector.await;
            lease_sweeper.abort();
            let _ = lease_sweeper.await;
            return Err((DaemonError::Agent(e.to_string()), Some(host)));
        }
    }

    match hosting_inner(
        config,
        bus,
        store,
        workspace,
        bridge,
        Arc::clone(&host) as _,
    )
    .await
    {
        Ok(handle) => Ok(RunningDaemon {
            handle,
            collector,
            agents: host,
            lease_sweeper,
        }),
        Err(e) => {
            collector.abort();
            let _ = collector.await;
            lease_sweeper.abort();
            let _ = lease_sweeper.await;
            Err((e, Some(host)))
        }
    }
}

/// bind → serve（后端/bridge/agent 已就绪；T4B：`serve_with_bridge`——
/// daemon 构造的共享 bridge + AgentHost 控制源恒接线；T5：上下文源接线）。
#[allow(clippy::too_many_arguments)]
async fn hosting_inner(
    config: &Config,
    bus: EventBus,
    store: Arc<Mutex<ScrollbackStore>>,
    workspace: Option<WorkspaceSources>,
    bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
    agents: Arc<dyn AgentControlSource>,
) -> Result<tokio::task::JoinHandle<()>, DaemonError> {
    let server = IpcServer::bind(&config.socket_path).map_err(|source| DaemonError::Bind {
        path: config.socket_path.clone(),
        source: classify_bind_failure(&config.socket_path, source),
    })?;
    // T5：上下文源——共享 index/joint/store/bus（store 克隆先于移入
    // SharedScrollbackStore；workspace 各 Arc 克隆先于 T3 适配器 move）。
    let context = Arc::new(crate::context_source::ContextDaemonSource::new(
        workspace.as_ref().map(|w| Arc::clone(&w.index)),
        workspace.as_ref().map(|w| Arc::clone(&w.joint)),
        workspace.as_ref().map(|w| w.root.clone()),
        Arc::clone(&store),
        bus,
        context::assemble::ContextAssembler::with_budget(config.context_budget),
        config.archive_dir.clone(),
        default_shell(),
    )) as Arc<dyn ContextSource>;
    let scrollback = Arc::new(SharedScrollbackStore::new(store)) as Arc<dyn ScrollbackSource>;
    // T3：workspace 源 → IPC 适配器（无 --workspace → None → 结构化错误）。
    let (index, joint) = match workspace {
        Some(w) => (
            Some(
                Arc::new(RepoIndexSource::new(Arc::clone(&w.index), w.root.clone()))
                    as Arc<dyn IndexSource>,
            ),
            Some(Arc::new(JointStoreSource::new(w.joint)) as Arc<dyn JointSource>),
        ),
        None => (None, None),
    };
    server
        .serve_with_bridge(
            bridge,
            serve_options(
                config,
                DaemonSources {
                    scrollback: Some(scrollback),
                    index,
                    joint,
                    // T4B：agent 控制源恒接线（零 `--agent` 亦恒有源——
                    // `agent list` = 空列表；stop/prompt = 结构化错误路径
                    // 仅测试/特殊部署可达）。
                    agents: Some(agents),
                    // T5：上下文源恒接线（无 --workspace → assemble 结构化
                    // 错误；archive 仍可——store 块归档）。
                    context: Some(context),
                },
            ),
        )
        .map_err(DaemonError::Serve)
}

/// 按 config sink 打开审计链（Task 1 v2）：Dir = 生产轮转模式；File =
/// hermetic 单文件。失败 → [`DaemonError::Serve`]（调用方映射；不占端点）。
fn open_audit_sink(sink: &AuditSink) -> Result<AuditChainLog, DaemonError> {
    match sink {
        AuditSink::Dir(dir) => AuditChainLog::open(dir).map_err(DaemonError::Serve),
        AuditSink::File(path) => AuditChainLog::open_file(path).map_err(DaemonError::Serve),
    }
}

// ---------------------------------------------------------------------------
// T3：IPC 源适配器（context 类型 → protocol DTO；daemon 侧持有）
// ---------------------------------------------------------------------------
//
// 架构注：protocol 生产依赖**不**含 context（线格式 = protocol 自有 DTO +
// 源 trait，见 `protocol::ipc` 模块文档）；本处适配器为依赖方向 tessd →
// context + tessd → protocol 的转换层。锁毒化恢复（`into_inner`）与
// [`SharedScrollbackStore`] 同策略（守护进程可用性优先）。

/// [`Symbol`] → [`SymbolDto`]（线形态转换；位置 0-based 原样）。
fn symbol_dto(s: Symbol) -> SymbolDto {
    SymbolDto {
        name: s.name,
        kind: match s.kind {
            SymbolKind::Function => SymbolKindDto::Function,
            SymbolKind::Struct => SymbolKindDto::Struct,
            SymbolKind::Enum => SymbolKindDto::Enum,
            SymbolKind::Trait => SymbolKindDto::Trait,
            SymbolKind::Impl => SymbolKindDto::Impl,
            SymbolKind::Const => SymbolKindDto::Const,
            SymbolKind::Class => SymbolKindDto::Class,
        },
        start_line: s.start_line,
        start_col: s.start_col,
        end_line: s.end_line,
    }
}

/// [`RepoState`] → [`RepoStateDto`]（路径 lossy——非 UTF-8 路径诚实降级为
/// 替换符，不 panic）。
///
/// `pub(crate)`（T5）：[`crate::context_source::ContextDaemonSource`] 复用。
pub(crate) fn repo_state_dto(s: RepoState) -> RepoStateDto {
    RepoStateDto {
        branch: s.branch,
        head: s.head,
        dirty: s
            .dirty
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    }
}

/// [`CommandBlock`] → [`CommandBlockDto`]（联合事件线形态）。
///
/// `pub(crate)`（T5）：[`crate::context_source::ContextDaemonSource`] 复用
/// （restore DTO 转换——同一映射，无重复实现）。
pub(crate) fn command_block_dto(b: &context::CommandBlock) -> CommandBlockDto {
    CommandBlockDto {
        pane: b.pane.clone(),
        command: b.command.clone(),
        cwd: b.cwd.clone(),
        exit_code: b.exit_code,
        output: b.output.clone(),
        duration_ms: b.duration_ms,
        timestamp: b.timestamp.clone(),
        structured: b.structured,
    }
}

/// 索引源适配器（T3）：包装 `Arc<Mutex<RepoIndex>>`（daemon 后台分块扫描 /
/// IPC 查询共用同一把锁；临界区 = 单批扫描/查询/重建，无 await 持有）。
/// 经 [`ServeOptions::index`] 注入 IPC server。
///
/// `root` 独立持有（fix round Important 3）：[`IndexSource::repo_state`] 经
/// [`context::index::repo_state_at`] **锁无关**计算（git shell-out 不读索引
/// 状态）→ 不排队于后台扫描批。
pub struct RepoIndexSource {
    index: Arc<Mutex<RepoIndex>>,
    /// workspace 根（repo_state 锁无关路径基准；构造时克隆）。
    root: PathBuf,
}

impl RepoIndexSource {
    /// 以共享索引句柄 + workspace 根创建。
    pub fn new(index: Arc<Mutex<RepoIndex>>, root: PathBuf) -> Self {
        Self { index, root }
    }
}

impl IndexSource for RepoIndexSource {
    fn query_symbols(&self, q: &str, limit: usize) -> Vec<(String, SymbolDto)> {
        self.index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_symbols(q)
            .into_iter()
            .take(limit)
            .map(|h| (h.path.to_string_lossy().into_owned(), symbol_dto(h.symbol)))
            .collect()
    }
    fn query_files(&self, glob: &str, limit: usize) -> Vec<String> {
        self.index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query_files(glob)
            .into_iter()
            .take(limit)
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }
    fn grep(&self, q: &str, limit: usize) -> Vec<(String, u32, String)> {
        self.index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grep(q, limit)
            .into_iter()
            .map(|h| (h.path.to_string_lossy().into_owned(), h.line_no, h.text))
            .collect()
    }
    fn repo_state(&self) -> RepoStateDto {
        // 锁无关（fix round Important 3）：repo_state 仅需 root（git
        // shell-out 不读索引状态）——不排队于后台分块扫描。
        repo_state_dto(context::index::repo_state_at(&self.root))
    }
    fn status(&self) -> IndexStatusDto {
        let (files, symbols, last_scan, root) = self
            .index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status();
        IndexStatusDto {
            files,
            symbols,
            last_scan: last_scan.map(rfc3339),
            root: root.to_string_lossy().into_owned(),
        }
    }
    fn rebuild(&self) -> Result<ScanStatsDto, String> {
        let stats = self
            .index
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .full_scan()
            .map_err(|e| e.to_string())?;
        Ok(ScanStatsDto {
            files: stats.files,
            symbols: stats.symbols,
            elapsed_ms: stats.elapsed.as_millis() as u64,
        })
    }
}

/// 联合事件源适配器（T3）：包装 `Arc<Mutex<JointStore>>`（collector 写 /
/// IPC 读，同一把锁）。经 [`ServeOptions::joint`] 注入 IPC server。
pub struct JointStoreSource {
    joint: Arc<Mutex<JointStore>>,
}

impl JointStoreSource {
    /// 以共享联合事件存储句柄创建。
    pub fn new(joint: Arc<Mutex<JointStore>>) -> Self {
        Self { joint }
    }
}

impl JointSource for JointStoreSource {
    fn query(&self, pane: Option<&str>, since_ms: Option<u64>) -> Vec<JointEventDto> {
        let since = since_ms.map(|ms| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms));
        self.joint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .query(pane, since)
            .into_iter()
            .map(|evt| JointEventDto {
                block: command_block_dto(&evt.block),
                repo: repo_state_dto(evt.repo.clone()),
                dirty_under_cwd: evt
                    .dirty_under_cwd
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            })
            .collect()
    }
}

/// Windows bind 失败分类（§8.1 item 4）：`first_pipe_instance(true)` 冲突的
/// OS 错误消息不具平台稳定性；探针——客户端能打开管道 → server 实例存在 →
/// "already running"（镜像 unix `bind_unix` 存活探测语义，跨平台一致的
/// 用户可见错误）。探针打开的连接由 daemon accept 后即被丢弃（连接任务见
/// EOF 退出，无副作用）。
///
/// 非 Windows / 探针失败（管道不存在等）→ 保留原始错误（真实 bind 失败：
/// 权限 / 路径无效）。
fn classify_bind_failure(path: &Path, source: std::io::Error) -> std::io::Error {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        if ClientOptions::new().open(path).is_ok() {
            return std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("daemon already running at {}", path.display()),
            );
        }
    }
    // 非 Windows：`path` 仅探针使用——抑制 unused（Windows 上为无害引用 drop）。
    let _ = path;
    source
}

/// 守护进程主循环：托管接线 → 等待终止信号 → abort → 优雅退出。
///
/// 运行至进程终止（ctrl-c / SIGTERM）；abort 取消 owning task → bridge /
/// 后端 drop → PTY master 句柄关闭 → shell 退出（优雅拆除）→ 进程退出。
pub async fn run(config: &Config) -> Result<(), DaemonError> {
    let daemon = spawn_hosting(config).await?;
    let audit_desc = match &config.audit {
        AuditSink::Dir(dir) => format!("dir:{}", dir.display()),
        AuditSink::File(path) => format!("file:{}", path.display()),
    };
    tracing::info!(
        socket_path = %config.socket_path.display(),
        audit_sink = %audit_desc,
        allow_injection = config.allow_injection,
        agent = DAEMON_AGENT_LABEL,
        "tessd daemon started (IPC listener up)"
    );
    shutdown_signal().await;
    tracing::info!("shutdown signal received; stopping agents + aborting IPC owning task");
    // T4B：agent 宿主先行关停（bridge 仍活——常驻任务退出清理的 pending
    // auto-reject 经 bridge 决议可达；每 agent 优雅 shutdown + 树 kill 兜底，
    // 无孤儿）。随后 owning task abort → bridge/backend drop → PTY 拆除
    // （§8.1 item 6）。
    daemon.agents.stop_all().await;
    // abort → owning task 取消 → bridge/backend drop → PTY 拆除（§8.1 item 6）。
    daemon.handle.abort();
    // 等待取消完成（abort 是协作式的；确定性拆除后再退出）。
    let _ = daemon.handle.await;
    // collector（T2）：backend drop → bus sender drop → `RecvError::Closed`
    // 自行退出；显式 abort + await 求确定性（竞态窗口内未自退时取消之）。
    daemon.collector.abort();
    let _ = daemon.collector.await;
    // T9：租约 sweeper 常驻循环（无自退路径）——显式 abort + await（与
    // collector 同一确定性拆除约定）。
    daemon.lease_sweeper.abort();
    let _ = daemon.lease_sweeper.await;
    tracing::info!("tessd daemon stopped");
    Ok(())
}

/// 终止信号：ctrl-c（全平台）+ SIGTERM（unix——systemd/容器 stop 路径）。
/// tokio "signal" feature（tessd/Cargo.toml）。SIGTERM 注册失败 → 降级
/// ctrl-c only（error 日志，不 panic——守护进程仍可用 ctrl-c 停止）。
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let ctrl_c = tokio::signal::ctrl_c();
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = ctrl_c => tracing::debug!("ctrl-c received"),
                    _ = sigterm.recv() => tracing::debug!("sigterm received"),
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "SIGTERM registration failed; ctrl-c only");
                if let Err(e) = ctrl_c.await {
                    tracing::error!(error = %e, "ctrl-c wait failed");
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %e, "ctrl-c registration failed");
        }
    }
}
