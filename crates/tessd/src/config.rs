//! `tessd` 配置：平台特定默认路径 + CLI flag 覆盖。
//!
//! 默认路径均指向用户私有目录：
//! - Unix：`$XDG_RUNTIME_DIR/tessera/tessd.sock`、`$XDG_STATE_HOME/tessera/audit/`
//!   （XDG 变量缺失时回退 `~/.tessera/`）；
//! - Windows：命名管道 `\\.\pipe\tessera-tessd`、`%LOCALAPPDATA%\tessera\audit\`。
//!
//! 审计 sink（Task 1 v2，controller 裁决 R23 双 flag）：`--audit-dir` =
//! 生产轮转模式（按日 + 64 MiB 帽，链跨文件）；`--audit-log` = hermetic
//! 单文件 v2 链（测试/特殊部署）。两者 `conflicts_with`——同时给出 =
//! usage 错误（无静默优先级）。legacy v1 `audit.jsonl` = 只读历史
//! （验证器消费，daemon 永不再写）。
//!
//! scrollback ring 帽（T2，设计基线 D11/M5）：`--ring-per-pane-bytes`
//! （默认 8 MiB/pane）与 `--ring-global-bytes`（默认全局 64 MiB，超额按
//! LRU pane 淘汰最旧字节）。环满淘汰的诚实性由 `read_scrollback` 的
//! `truncated` 标记承载（见 `tessd::scrollback`）。
//!
//! 代码库索引工作区（T3）：`tessd daemon --workspace <PATH>`（daemon
//! 子命令专属）——给出 → 索引 + 联合事件接线（`Config.workspace_root`）；
//! 缺席 → 索引/联合事件请求结构化错误（诚实报告）。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::agent_host::AgentCli;

/// per-pane scrollback 环默认帽：8 MiB（D11）。
pub const DEFAULT_RING_PER_PANE_BYTES: u64 = 8 * 1024 * 1024;
/// 全局 scrollback 环默认帽：64 MiB（M5）。
pub const DEFAULT_RING_GLOBAL_BYTES: u64 = 64 * 1024 * 1024;

/// tessd 命令行接口。
#[derive(Debug, Parser)]
#[command(name = "tessd", version, about)]
pub struct Cli {
    /// IPC 端点覆盖（Unix socket / Windows 命名管道路径）。
    ///
    /// hermetic 测试与多实例场景；默认 = 平台默认路径（与 `tess --socket`
    /// 镜像同一约定——T8 §7.1 同步义务）。
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// 审计目录（生产轮转模式：按日 + 64 MiB 帽，链跨文件延续）。
    /// 与 `--audit-log` 互斥（同时给出 = usage 错误）。
    #[arg(long, value_name = "PATH", conflicts_with = "audit_log")]
    pub audit_dir: Option<PathBuf>,
    /// 审计单文件（hermetic v2 链：无轮转）。测试/特殊部署用；生产默认
    /// `--audit-dir`。与 `--audit-dir` 互斥。
    #[arg(long, value_name = "PATH", conflicts_with = "audit_dir")]
    pub audit_log: Option<PathBuf>,
    /// per-pane scrollback 环帽（字节；默认 8 MiB，D11）。环满 → 最旧字节
    /// 淘汰，`read_scrollback` 诚实标记 `truncated`。`0` = 退化但诚实：
    /// 摄入即全淘汰（读取 = 空行集 + truncated；不崩不悬挂——tests/
    /// scrollback.rs 钉扎；无校验，brief 未钉扎 0 语义）。
    #[arg(long, value_name = "BYTES")]
    pub ring_per_pane_bytes: Option<u64>,
    /// 全局 scrollback 环帽（字节；默认 64 MiB，M5）。总量超额 → LRU pane
    /// （最旧 `last_ingest`）最旧字节循环淘汰。`0` = 退化但诚实：每次摄入
    /// 后掏空全部 pane（条目保留，读取 = 空行集 + truncated；同上钉扎）。
    #[arg(long, value_name = "BYTES")]
    pub ring_global_bytes: Option<u64>,
    /// 子命令。
    #[command(subcommand)]
    pub command: Command,
}

/// tessd 子命令。
#[derive(Debug, Subcommand)]
pub enum Command {
    /// 启动常驻守护进程（真实托管：IPC 监听 + PtyBackend 会话，T9 Step 0）。
    Daemon {
        /// 允许注册输入注入工具（§9.5 最小权限，默认关闭）。
        #[arg(long)]
        allow_injection: bool,
        /// 代码库索引工作区根（T3；git 仓库）。给出 → daemon 启动索引 +
        /// 联合事件接线（`index.*` / `context.joint_events` 工具可用）；
        /// 缺席 → 索引/联合事件请求返回结构化错误（诚实报告）。非 git 目录
        /// → fail-fast（不占端点）。
        #[arg(long, value_name = "PATH")]
        workspace: Option<PathBuf>,
        /// 托管 ACP agent（T4B；可重复）。spec：`pi-acp` | `opencode` |
        /// `custom:<cmd>:<args>`。非法 spec → usage 错误（exit 2，clap
        /// value_parser）。daemon 在 bind/serve **之前**逐一启动（fail-fast：
        /// 任一失败 → 已启动 agent 全部停止、不占端点）。
        #[arg(long, value_name = "SPEC", value_parser = parse_agent_spec)]
        agent: Vec<AgentCli>,
    },
    /// 拉起 stdio MCP 代理：连接守护进程 IPC 端点后在标准流上服务 MCP。
    ///
    /// 工具集（只读 / 可注入）以守护进程的 `--allow-injection` 为准
    /// （IPC Hello 握手），本代理无注入 flag。
    Mcp,
}

/// clap `value_parser`：`--agent <spec>` 解析（非法 → clap usage 错误，
/// 二进制 exit 2——R7 CLI 面）。
fn parse_agent_spec(spec: &str) -> Result<AgentCli, String> {
    AgentCli::parse(spec).map_err(|e| e.to_string())
}

/// 审计 sink（Task 1 v2）：生产轮转目录 vs hermetic 单文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditSink {
    /// 生产轮转模式：目录（`audit-<YYYY-MM-DD>-<NNN>.jsonl` 段序列，
    /// 按日 + 64 MiB 帽轮转，链跨文件延续）。
    Dir(PathBuf),
    /// hermetic 单文件 v2 链（无轮转）：测试 / 特殊部署。
    File(PathBuf),
}

/// 守护进程运行配置。
#[derive(Debug)]
pub struct Config {
    /// IPC 端点：Unix socket 路径或 Windows 命名管道路径。
    pub socket_path: PathBuf,
    /// 审计 sink（设计文档 §3.3 工具调用审计、§9.5；Task 1 v2 哈希链）。
    pub audit: AuditSink,
    /// 是否允许输入注入工具。默认 `false`——§9.5 最小权限：注入工具注册
    /// 以此门控（Task 7 消费）。
    pub allow_injection: bool,
    /// per-pane scrollback 环帽（字节；T2/D11，默认 8 MiB）。
    pub ring_per_pane_bytes: u64,
    /// 全局 scrollback 环帽（字节；T2/M5，默认 64 MiB）。
    pub ring_global_bytes: u64,
    /// 代码库索引工作区根（T3；`--workspace`，默认 `None`）。`Some` →
    /// daemon 接线 RepoIndex + JointStore（索引/联合事件工具与 CLI 可用）；
    /// `None` → 对应请求结构化错误（诚实报告）。
    pub workspace_root: Option<PathBuf>,
    /// 托管 ACP agent 列表（T4B；`--agent`，可重复，默认空）。daemon
    /// 逐一启动（fail-fast）；IPC `agent.*` 臂经 [`crate::agent_host::AgentHost`]
    /// 控制（daemon 恒接线 AgentHost——零 `--agent` 亦恒有源，`agent list`
    /// = 空列表）。
    pub agents: Vec<AgentCli>,
}

impl Config {
    /// 平台特定默认路径；`allow_injection` 恒为 `false`；ring 帽为
    /// [`DEFAULT_RING_PER_PANE_BYTES`] / [`DEFAULT_RING_GLOBAL_BYTES`]；
    /// `workspace_root` 恒为 `None`（T3：仅 `--workspace` 显式给出）。
    pub fn default_paths() -> Self {
        Self {
            socket_path: default_socket_path(),
            audit: AuditSink::Dir(default_audit_dir()),
            allow_injection: false,
            ring_per_pane_bytes: DEFAULT_RING_PER_PANE_BYTES,
            ring_global_bytes: DEFAULT_RING_GLOBAL_BYTES,
            workspace_root: None,
            agents: Vec::new(),
        }
    }

    /// 解析进程实际命令行，并以 CLI flag 覆盖默认配置。
    pub fn from_args() -> Self {
        Self::from_cli(&Cli::parse())
    }

    /// 从已解析的 CLI 构建配置。可测试入口（见 `tests/config.rs`）。
    ///
    /// `--socket` / `--audit-dir` / `--audit-log` / `--ring-*-bytes` 覆盖
    /// 优先于平台默认（T9 Step 0：hermetic 测试唯一端点/审计；镜像 tess
    /// `--socket` 约定；ring 帽 T2）。`--audit-dir` 与 `--audit-log` 互斥
    /// 由 clap `conflicts_with` 保证（同时给出 = usage 错误，无静默优先级）。
    pub fn from_cli(cli: &Cli) -> Self {
        let mut config = Self::default_paths();
        if let Some(socket) = &cli.socket {
            config.socket_path = socket.clone();
        }
        if let Some(dir) = &cli.audit_dir {
            config.audit = AuditSink::Dir(dir.clone());
        } else if let Some(file) = &cli.audit_log {
            config.audit = AuditSink::File(file.clone());
        }
        if let Some(bytes) = cli.ring_per_pane_bytes {
            config.ring_per_pane_bytes = bytes;
        }
        if let Some(bytes) = cli.ring_global_bytes {
            config.ring_global_bytes = bytes;
        }
        match &cli.command {
            Command::Daemon {
                allow_injection,
                workspace,
                agent,
            } => {
                config.allow_injection = *allow_injection;
                config.workspace_root = workspace.clone();
                config.agents = agent.clone();
            }
            // MCP 代理：无 flag——allow_injection 以守护进程为准（IPC 握手）。
            Command::Mcp => {}
        }
        config
    }
}

/// 用户主目录：`HOME`（Unix 惯例）/ `USERPROFILE`（Windows）。
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("无法解析主目录；请设置 HOME 或 USERPROFILE")
}

/// Unix：`$XDG_RUNTIME_DIR/tessera/tessd.sock`；`XDG_RUNTIME_DIR` 缺失时
/// 回退 `~/.tessera/tessd.sock`。
#[cfg(unix)]
fn default_socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("tessera").join("tessd.sock"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("tessd.sock"))
}

/// Windows：命名管道路径（无文件系统路径语义）。
#[cfg(windows)]
fn default_socket_path() -> PathBuf {
    PathBuf::from(r"\\.\pipe\tessera-tessd")
}

/// Unix：`$XDG_STATE_HOME/tessera/audit/`；`XDG_STATE_HOME` 缺失时回退
/// `~/.tessera/audit/`（Task 1 存储默认；audit 状态非用户数据——XDG_STATE
/// 语义归属）。**与 `tess::default_audit_dir` 镜像同一约定（改一处必须
/// 改另一处——socket_path_consistency 测试钉扎）。**
#[cfg(unix)]
fn default_audit_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(|dir| PathBuf::from(dir).join("tessera").join("audit"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("audit"))
}

/// Windows：`%LOCALAPPDATA%\tessera\audit\`；`LOCALAPPDATA` 缺失时回退
/// `~\.tessera\audit\`（仍为用户私有目录）。**与 `tess::default_audit_dir`
/// 镜像同一约定（改一处必须改另一处）。**
#[cfg(windows)]
fn default_audit_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("tessera").join("audit"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("audit"))
}
