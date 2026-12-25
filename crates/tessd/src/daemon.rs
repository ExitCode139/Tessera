//! `tessd daemon` 真实托管（T9 Step 0——T7 报告 §8.1 全量交接；T2 接线
//! scrollback collector + ring store）。
//!
//! 占位 → 真实托管（brief 行 42-53 伪代码逐条 + T2 增补）：
//!
//! ```text
//! tessd daemon
//!   → 构建事件总线（EventBus，容量 256）
//!   → 构建 scrollback store（config ring 帽：8 MiB/pane + 64 MiB 全局）
//!   → spawn_collector 订阅总线（同步订阅先于后端 spawn——无丢事件窗口）
//!   → 构建后端（Phase 0 Windows 先行：PtyBackend headless 会话）
//!   → 打开审计链（config.audit sink：Dir = 轮转 / File = hermetic 单文件）
//!   → IpcServer::bind(config.socket_path)     // unix 0600 / Windows 命名管道
//!   → serve(backend, audit_chain_log,
//!           ServeOptions { allow_injection, agent: DAEMON_AGENT_LABEL,
//!                         scrollback: SharedScrollbackStore })
//!   → 持有 JoinHandle；运行至进程终止（ctrl-c / SIGTERM）→ abort → 优雅退出
//! ```
//!
//! **接线注意（§8.1 逐条合规，详表见 task-9-step0-report）**：
//! 1. serve 收 `Box<dyn SessionBackend>`（`: Send` 永久契约）与审计路径；
//!    **ApprovalBridge 由 serve 内部自建**（ipc.rs `ApprovalBridge::new`）
//!    ——本模块**不**构造 bridge。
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

use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{IpcServer, ScrollbackSource, ServeOptions};
use session::SessionBackend;
use session::bus::EventBus;
use session::pty::PtyBackend;

use crate::config::{AuditSink, Config};
use crate::host::DEFAULT_CHANNEL_CAPACITY;
use crate::scrollback::{ScrollbackStore, SharedScrollbackStore, spawn_collector};

/// 守护进程实例级审计标签（[`ServeOptions::agent`]）。
///
/// 决策（brief 行 64；T8 报告 §7.1 交接）：`agent` 是 IPC server **实例级**
/// 标签（逐调用身份 / peer credential 属 Phase 1）。取 `"tessd"`——与
/// 二进制/crate 名一致：Phase 0 单实例托管下，全部 CLI 调用与 MCP 工具调用
/// 的审计记录落在该标签下，审计消费者可无歧义归属到 tessd 守护进程实例。
pub const DAEMON_AGENT_LABEL: &str = "tessd";

/// 守护进程托管错误。
#[derive(Debug)]
pub enum DaemonError {
    /// 后端构建失败（shell 不可用 / PTY 创建失败）。
    Backend(session::pty::PtyError),
    /// IPC 端点绑定失败（already running / 权限 / 路径无效）。
    Bind {
        /// 目标端点路径。
        path: PathBuf,
        /// 底层 IO 错误（Windows 经 [`classify_bind_failure`] 映射）。
        source: std::io::Error,
    },
    /// 审计链打开 / serve 失败（目录不可写、尾行损坏 fail-closed 等）。
    Serve(std::io::Error),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(e) => write!(f, "hosting backend failed: {e}"),
            Self::Bind { path, source } => {
                write!(f, "cannot bind IPC endpoint {}: {source}", path.display())
            }
            Self::Serve(e) => write!(f, "ipc serve failed: {e}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(e) => Some(e),
            Self::Bind { source, .. } => Some(source),
            Self::Serve(e) => Some(e),
        }
    }
}

/// 构造 [`ServeOptions`]（逻辑层可测单元）：
/// - `allow_injection` 直通 config（§9.5 门控唯一来源 = daemon flag）；
/// - `agent` = [`DAEMON_AGENT_LABEL`]（实例级审计标签）；
/// - `scrollback` 直通调用方（[`spawn_hosting`] 注入共享 store 适配器；
///   测试/特殊部署可注入 `None` → ReadScrollback 结构化错误）。
pub fn serve_options(
    config: &Config,
    scrollback: Option<Arc<dyn ScrollbackSource>>,
) -> ServeOptions {
    ServeOptions {
        allow_injection: config.allow_injection,
        agent: DAEMON_AGENT_LABEL.to_owned(),
        scrollback,
        // T3 Step 5 接线（workspace_root → RepoIndex/JointStore 适配器）；
        // 此处暂 None 保编译（index/joint 请求 → 结构化错误）。
        index: None,
        joint: None,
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

/// 构建托管后端：一个 headless PTY 会话（[`PtyBackend::spawn`]），输出事件
/// 发布到调用方传入的 `bus`（collector 订阅同一总线——T2）。
///
/// Phase 0 Windows 先行路径（brief 行 48）；tmux 路径（TmuxBackend，T4）
/// 属 Phase 0-WSL / 后续任务——**未**在此接线（见报告 deferrals）。
fn spawn_backend(bus: EventBus) -> Result<Box<dyn SessionBackend>, DaemonError> {
    let shell = default_shell();
    let backend = PtyBackend::spawn(&shell, &[], bus).map_err(DaemonError::Backend)?;
    tracing::info!(shell = %shell, "hosting backend spawned (headless PTY session)");
    Ok(Box::new(backend))
}

/// 运行中的守护进程：owning task 句柄 + collector 句柄（停止机制 =
/// [`JoinHandle::abort`]，§8.1 item 6；collector 亦随 bus 关闭自行退出——
/// [`run`] 显式 abort + await 求确定性拆除）。
pub struct RunningDaemon {
    /// IPC server owning task 句柄（持有 bridge + 审计 + 后端）。
    pub handle: tokio::task::JoinHandle<()>,
    /// scrollback collector 句柄（T2；订阅 bus → store）。
    pub collector: tokio::task::JoinHandle<()>,
}

/// 接线序列（逻辑层可测入口）：总线/store/collector → 后端 → 审计链 →
/// bind → serve。
///
/// 次序按 brief 伪代码 + T2 增补：collector **同步订阅**先于后端 spawn
/// （[`spawn_collector`] 在 `tokio::spawn` 前注册订阅——无"后端已发布、
/// 订阅未注册"丢事件窗口）；后端构建失败先报（不占端点）；审计链打开失败
/// （目录不可写 / 尾行损坏 fail-closed 等）→ [`DaemonError::Serve`]（不占
/// 端点）；bind 失败（already running 等）→ [`DaemonError::Bind`]（Windows
/// 经 [`classify_bind_failure`] 映射清晰消息）。collector spawn 之后的失败
/// 路径 → abort **+ await** collector（与 [`run`] 关停路径对称——确定性
/// 拆除，无任务泄漏；fix round Minor 7）。
///
/// **async**：错误路径需 await collector（同步 fn 无法在 async 调用方上下
/// 文中安全 block——全部调用方本就在 tokio runtime 内）。
pub async fn spawn_hosting(config: &Config) -> Result<RunningDaemon, DaemonError> {
    let bus = EventBus::new(DEFAULT_CHANNEL_CAPACITY);
    let store = Arc::new(Mutex::new(ScrollbackStore::new(
        config.ring_per_pane_bytes,
        config.ring_global_bytes,
    )));
    let collector = spawn_collector(bus.clone(), Arc::clone(&store));
    match hosting_inner(config, bus, store) {
        Ok(handle) => Ok(RunningDaemon { handle, collector }),
        Err(e) => {
            collector.abort();
            // 与 run() 关停路径对称：abort + await（abort 后 await 立即返回
            // Err(cancelled)——确定性 join，无任务泄漏）。
            let _ = collector.await;
            Err(e)
        }
    }
}

/// [`spawn_hosting`] 内层（collector 已订阅）：后端 → 审计 → bind → serve。
fn hosting_inner(
    config: &Config,
    bus: EventBus,
    store: Arc<Mutex<ScrollbackStore>>,
) -> Result<tokio::task::JoinHandle<()>, DaemonError> {
    let backend = spawn_backend(bus)?;
    let audit = open_audit_sink(&config.audit)?;
    let server = IpcServer::bind(&config.socket_path).map_err(|source| DaemonError::Bind {
        path: config.socket_path.clone(),
        source: classify_bind_failure(&config.socket_path, source),
    })?;
    let scrollback = Arc::new(SharedScrollbackStore::new(store)) as Arc<dyn ScrollbackSource>;
    server
        .serve(backend, audit, serve_options(config, Some(scrollback)))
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
    tracing::info!("shutdown signal received; aborting IPC owning task");
    // abort → owning task 取消 → bridge/backend drop → PTY 拆除（§8.1 item 6）。
    daemon.handle.abort();
    // 等待取消完成（abort 是协作式的；确定性拆除后再退出）。
    let _ = daemon.handle.await;
    // collector（T2）：backend drop → bus sender drop → `RecvError::Closed`
    // 自行退出；显式 abort + await 求确定性（竞态窗口内未自退时取消之）。
    daemon.collector.abort();
    let _ = daemon.collector.await;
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
