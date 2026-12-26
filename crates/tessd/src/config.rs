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
//!
//! pane 租约 TTL（T9/D14/M3）：`tessd daemon --pane-lease-ttl <SECONDS>`
//! （默认 60s，范围 1..=86400——`Config.pane_lease_ttl`）——daemon 以该值
//! 接线 `lease::LeaseGateAdapter`（bridge 注入前租约检查）。
//!
//! 会话后端选择（T10）：`tessd daemon --backend <pty|tmux>`（默认 `pty`）
//! 与 `--tmux-session <NAME>`（默认 `tessd`，仅 `--backend tmux` 消费）。
//! `tmux` 后端 = attach 显式命名 tmux 会话（**仅 unix**：
//! `TmuxBackend::attach` control mode；Windows → 诚实错误 "tmux backend
//! requires unix (WSL)"——无静默回退 PtyBackend、无伪造成功）。CLI 配置
//! 非 IPC 变更（协议版本保持 2，R22）。

use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};

use protocol::ipc::ToolGroup;

use crate::agent_host::AgentCli;

/// per-pane scrollback 环默认帽：8 MiB（D11）。
pub const DEFAULT_RING_PER_PANE_BYTES: u64 = 8 * 1024 * 1024;
/// 全局 scrollback 环默认帽：64 MiB（M5）。
pub const DEFAULT_RING_GLOBAL_BYTES: u64 = 64 * 1024 * 1024;
/// 上下文 token 预算默认值（T5/D15；`--context-budget` 覆盖）。
pub const DEFAULT_CONTEXT_BUDGET: u64 = 4096;
/// pane 租约默认 TTL（T9/D14/M3；`--pane-lease-ttl` 覆盖）：60s——D14
/// 「超时自动释放」的缺省窗口（agent 崩溃/遗忘后 pane 在 1 分钟内回到
/// 竞争态；用户强占 `tess pane force-take` 为即时路径）。
pub const DEFAULT_PANE_LEASE_TTL: Duration = Duration::from_secs(60);
/// `--pane-lease-ttl` 上界（T9）：24h。`Instant` 算术溢出守护（极端 TTL +
/// 时钟回绕防御）+ 误配置检测（租约 TTL 超过一天 = 几乎必然是配置错误——
/// 诚实拒绝优于静默接受）。下界 1s 由 clap `range` 强制：`0` = 互斥保证
/// 静默失效（租约即刻过期 → 双 agent 同时"持有"）——安全语义拒绝退化。
pub const MAX_PANE_LEASE_TTL: Duration = Duration::from_secs(86_400);
/// `--context-budget` 上界（T5 fix round Minor 2）：保证 `ContextAssembled`
/// 序列化响应行 ≤ IPC 单行上限 `MAX_LINE_BYTES`（1 MiB——客户端 `take`
/// 限界；超限 → 读层截断 → 残缺 JSON → 协议错误）。
///
/// **推导（最坏情形，代码注释钉扎）**：
/// - 估计器字节/token 上界：CJK 1 字 = 1 token（≤ 3 UTF-8 字节）；非 CJK
///   4 字 = 1 token，每字 ≤ 4 UTF-8 字节（astral，如 emoji）→ **≤ 16 字节/
///   token**（取 astral 上界；CJK 3 字节/token 更低）。
/// - 行预算半留：512 KiB 留予 `slice.text`，512 KiB 留予 JSON 帧 + warnings
///   + 控制字符转义膨胀 + 审计邻接结构（裕量）。
/// - max = 512 KiB / 16 字节/token = **32768**（2^15）token。即便按最坏
///   转义膨胀（控制字符 → 24 字节/token）亦 32768 × 24 = 768 KiB < 1 MiB。
///
/// 默认 4096 的 8×——远超任何现实组装上下文需求（D15 预算本意即受限）。
pub const MAX_CONTEXT_BUDGET_TOKENS: u64 = 32_768;

/// 会话后端选择（T10；`--backend <pty|tmux>`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// PTY/ConPTY headless 会话（[`session::pty::PtyBackend`]；默认——
    /// Phase 0 Windows 先行路径，全平台可用）。
    #[default]
    Pty,
    /// tmux control-mode 会话（[`session::tmux::TmuxBackend`]；**仅 unix**——
    /// attach 显式命名会话；Windows → 诚实错误 "tmux backend requires unix
    /// (WSL)"，无静默回退）。
    Tmux,
}

/// `--tmux-session` 默认会话名（T10）：`tessd`——与守护进程名一致；
/// `tessd daemon --backend tmux` 自含（attach 名为 `tessd` 的会话；缺失 →
/// 诚实错误 fail-fast）。用户以 `--tmux-session <NAME>` 覆盖。
pub const DEFAULT_TMUX_SESSION: &str = "tessd";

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
        /// opt-in 工具组（T5；可重复）。值：`index` | `context-archive`
        /// （snake `context_archive` 亦接受——与 Hello 线形态同组，Minor 8）。
        /// 非法值（含 `core`——Core 恒注册、非 opt-in）→ usage 错误
        /// （exit 2，clap value_parser）。缺席 → 默认工具集（Core 4 工具，
        /// R21 收窄——index.* 不再 ungated）。
        #[arg(
            long = "tool-group",
            value_name = "GROUP",
            value_parser = parse_tool_group
        )]
        tool_group: Vec<ToolGroup>,
        /// 上下文 token 预算（T5/D15；默认 4096，上界
        /// [`MAX_CONTEXT_BUDGET_TOKENS`]——超限 → usage 错误 exit 2，保证
        /// `ContextAssembled` 响应行 ≤ 1 MiB IPC 单行限）。超预算 → 静态/动态层
        /// 截断（诚实 `truncated` + 事件总线告警 + 审计注记
        /// `budget_exceeded`）。估计器 = 确定性启发式（无外部 tokenizer，
        /// R13——误差方向见 `context::assemble` 模块文档）。
        #[arg(long, value_name = "TOKENS", value_parser = parse_context_budget)]
        context_budget: Option<u64>,
        /// pane 租约 TTL（秒；T9/D14/M3，默认 60s）。范围
        /// `1..=86400`（[`MAX_PANE_LEASE_TTL`]）——`0` = 互斥保证静默失效
        /// （安全语义拒绝退化）与超限（`Instant` 溢出守护 + 误配置检测）均
        /// → usage 错误 exit 2（clap `range` value_parser）。daemon 以该值
        /// 接线 `LeaseGateAdapter`（bridge 注入前租约检查，D14 优先级：
        /// 用户 > 租约持有者 > 其他 agent）。
        #[arg(
            long,
            value_name = "SECONDS",
            value_parser = clap::value_parser!(u64).range(1..=MAX_PANE_LEASE_TTL.as_secs())
        )]
        pane_lease_ttl: Option<u64>,
        /// 会话后端（T10；默认 `pty`）。`tmux` = attach 显式命名 tmux 会话
        /// （**仅 unix**——`TmuxBackend::attach` control mode；Windows →
        /// 诚实错误 "tmux backend requires unix (WSL)"——无静默回退
        /// PtyBackend、无伪造成功）。非法值 → usage 错误 exit 2
        /// （clap value_parser）。CLI 配置非 IPC 变更（协议版本保持 2，
        /// R22）。
        #[arg(long, value_name = "KIND", value_parser = parse_backend, default_value = "pty")]
        backend: BackendKind,
        /// attach 的 tmux 会话名（T10；仅 `--backend tmux` 消费；默认
        /// [`DEFAULT_TMUX_SESSION`] = "tessd"）。TmuxBackend 仅 attach 显式
        /// 命名会话（会话所有权不变量）；会话缺失 → 诚实错误 fail-fast
        /// （不占端点）。pty 后端忽略此值。
        #[arg(long, value_name = "NAME", default_value = DEFAULT_TMUX_SESSION)]
        tmux_session: String,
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

/// clap `value_parser`：`--backend <KIND>` 解析（T10；非法 → usage 错误
/// exit 2——与 `--tool-group` 非法值同路径，R7）。大小写敏感（`PTY` 拒绝
/// ——无静默规范化）。
fn parse_backend(s: &str) -> Result<BackendKind, String> {
    match s {
        "pty" => Ok(BackendKind::Pty),
        "tmux" => Ok(BackendKind::Tmux),
        other => Err(format!("invalid backend '{other}' (expected: pty | tmux)")),
    }
}

/// clap `value_parser`：`--tool-group <GROUP>` 解析（T5；非法 → usage
/// 错误 exit 2）。`core` **拒绝**：Core 组恒注册、非 opt-in（无静默忽略——
/// 诚实错误提示用户该组无需启用）。kebab `context-archive`（CLI 惯例）与
/// snake `context_archive`（Hello 线形态）**同接受**——同组无歧义
/// （Minor 8：操作者拼写分歧消解）。
fn parse_tool_group(s: &str) -> Result<ToolGroup, String> {
    match s {
        "index" => Ok(ToolGroup::Index),
        "context-archive" | "context_archive" => Ok(ToolGroup::ContextArchive),
        "core" => Err("tool group 'core' is always enabled and cannot be opted into".to_owned()),
        other => Err(format!(
            "invalid tool group '{other}' (expected: index | context-archive)"
        )),
    }
}

/// clap `value_parser`：`--context-budget <TOKENS>` 解析（T5；非数字 →
/// clap 解析错误 exit 2；超上界 → usage 错误 exit 2——与 `--tool-group`
/// 非法值同路径，R7）。上界 [`MAX_CONTEXT_BUDGET_TOKENS`] 保证
/// `ContextAssembled` 序列化响应行 ≤ 1 MiB IPC 单行限（推导见常量注释；
/// Minor 2——无界预算 + 大 AGENTS.md → 超限响应 → 客户端读层截断 → 协议错误）。
fn parse_context_budget(s: &str) -> Result<u64, String> {
    let v: u64 = s
        .parse()
        .map_err(|e| format!("invalid context budget '{s}': {e}"))?;
    if v > MAX_CONTEXT_BUDGET_TOKENS {
        return Err(format!(
            "context budget {v} exceeds maximum {MAX_CONTEXT_BUDGET_TOKENS} \
             (serialized context response must stay under the 1 MiB IPC line limit)"
        ));
    }
    Ok(v)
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
    /// opt-in 工具组（T5；`--tool-group`，可重复，默认空 = 仅 Core）。
    /// 经 [`protocol::ipc::ToolPolicy::enabled`] 承载 → Hello 握手传达 →
    /// MCP 侧门控 index.* / context.archive/restore 注册（R21 行为变更）。
    pub tool_groups: Vec<ToolGroup>,
    /// 上下文 token 预算（T5/D15；`--context-budget`，默认
    /// [`DEFAULT_CONTEXT_BUDGET`] = 4096）。
    pub context_budget: u64,
    /// pane 租约 TTL（T9/D14/M3；`--pane-lease-ttl`，默认
    /// [`DEFAULT_PANE_LEASE_TTL`] = 60s）。daemon 以该值接线
    /// `lease::LeaseGateAdapter`（bridge 注入前租约检查——D14 互斥 +
    /// 超时自动释放窗口）。
    pub pane_lease_ttl: Duration,
    /// 会话后端（T10；`--backend`，默认 [`BackendKind::Pty`]）。
    /// `BackendKind::Tmux` → daemon [`crate::daemon`] 接线
    /// `session::tmux::TmuxBackend::attach`（仅 unix；Windows → 诚实错误）。
    pub backend: BackendKind,
    /// attach 的 tmux 会话名（T10；`--tmux-session`，默认
    /// [`DEFAULT_TMUX_SESSION`] = "tessd"）。仅
    /// [`Config::backend`] = [`BackendKind::Tmux`] 时消费。
    pub tmux_session: String,
    /// 归档目录（T5；`context.archive` 写盘点——每归档唯一子目录
    /// `archive-<millis>-<pid>-<counter>`）。无 CLI flag（brief 最小面；
    /// hermetic 测试经直接 Config 构造覆盖）。平台默认见
    /// [`default_archive_dir`]。
    pub archive_dir: PathBuf,
}

impl Config {
    /// 平台特定默认路径；`allow_injection` 恒为 `false`；ring 帽为
    /// [`DEFAULT_RING_PER_PANE_BYTES`] / [`DEFAULT_RING_GLOBAL_BYTES`]；
    /// `workspace_root` 恒为 `None`（T3：仅 `--workspace` 显式给出）；
    /// `tool_groups` 恒空（T5：仅 `--tool-group` 显式给出）；
    /// `context_budget` 恒 [`DEFAULT_CONTEXT_BUDGET`]（T5/D15）；
    /// `pane_lease_ttl` 恒 [`DEFAULT_PANE_LEASE_TTL`]（T9/D14/M3）；
    /// `backend` 恒 [`BackendKind::Pty`] + `tmux_session` 恒
    /// [`DEFAULT_TMUX_SESSION`]（T10：仅 flag 显式给出时改变）；
    /// `archive_dir` = [`default_archive_dir`]（T5）。
    pub fn default_paths() -> Self {
        Self {
            socket_path: default_socket_path(),
            audit: AuditSink::Dir(default_audit_dir()),
            allow_injection: false,
            ring_per_pane_bytes: DEFAULT_RING_PER_PANE_BYTES,
            ring_global_bytes: DEFAULT_RING_GLOBAL_BYTES,
            workspace_root: None,
            agents: Vec::new(),
            tool_groups: Vec::new(),
            context_budget: DEFAULT_CONTEXT_BUDGET,
            pane_lease_ttl: DEFAULT_PANE_LEASE_TTL,
            backend: BackendKind::Pty,
            tmux_session: DEFAULT_TMUX_SESSION.to_owned(),
            archive_dir: default_archive_dir(),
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
                tool_group,
                context_budget,
                pane_lease_ttl,
                backend,
                tmux_session,
            } => {
                config.allow_injection = *allow_injection;
                config.workspace_root = workspace.clone();
                config.agents = agent.clone();
                config.tool_groups = tool_group.clone();
                if let Some(budget) = context_budget {
                    config.context_budget = *budget;
                }
                if let Some(ttl) = pane_lease_ttl {
                    config.pane_lease_ttl = Duration::from_secs(*ttl);
                }
                config.backend = *backend;
                config.tmux_session = tmux_session.clone();
            }
            // MCP 代理：无 flag——allow_injection / tool_groups 以守护进程
            // 为准（IPC Hello 握手）。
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

/// Unix：`$XDG_STATE_HOME/tessera/archives/`；`XDG_STATE_HOME` 缺失时回退
/// `~/.tessera/archives/`（T5：归档状态 = XDG_STATE 语义归属，与 audit 同
/// 约定——每归档唯一子目录由写入方追加）。
#[cfg(unix)]
fn default_archive_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(|dir| PathBuf::from(dir).join("tessera").join("archives"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("archives"))
}

/// Windows：`%LOCALAPPDATA%\tessera\archives\`；`LOCALAPPDATA` 缺失时回退
/// `~\.tessera\archives\`（仍为用户私有目录；与 audit 同约定）。
#[cfg(windows)]
fn default_archive_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("tessera").join("archives"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("archives"))
}
