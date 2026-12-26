//! T8：A/B 校准——双臂 runner + 一次定位命中评分器 + 语料加载（退出标准）。
//!
//! # A/B 设计（controller 裁决 + T0 spike §4.6，load-bearing）
//!
//! - **treatment 臂** = 同一 agent 经 tessera 取上下文（T5 context 工具面 /
//!   MCP 投递）；**control 臂** = 同一 agent 仅裸 scrollback（无 tessera 上下文）。
//!   同一 agent、同一问题、同一评分——唯一差异 = 上下文投递方式。
//! - **投递机制（T0 §4.6 结论）**：OpenCode = MCP-over-ACP（`session/new`
//!   `mcpServers`，T0 §4.2 实证，免配置写入）；Pi = 用户级 `~/.pi/agent/mcp.json`
//!   （pi-acp 0.0.36 MCP-over-ACP 实证 MISSING，T0 §4.5——仅配置文件通道）。
//! - **公平性**：control 臂 agent cwd = 空 temp 目录（非 git 仓库——agent 无法
//!   经自身 bash `git status` 发现 fixture 仓库状态）；treatment 臂 cwd 同为空
//!   temp 目录（上下文经 MCP 工具拉取，非 cwd）。两臂唯一差异 = tessera MCP
//!   投递。
//! - **评分（可审计规则，无 LLM-judge）**：一次定位命中 = agent 单次回答同时
//!   包含 `expected_evidence` 全部子串（大小写敏感 `contains`）。证据子串为
//!   ASCII（命令 / 错误码 / 文件名）——对中文回答鲁棒。命中判定纯字符串包含，
//!   可复现、可审查。
//! - **Δ 机制**：`needs_joint=true` 条目的证据含 joint-only 事实（dirty 文件 /
//!   仓库状态——不在 scrollback 内）→ control 臂结构性无法命中 → Δ 由 joint
//!   条目贡献。语料 ≥40% needs_joint（否则 20pp 差值无意义）。
//!
//! # 诚实口径
//!
//! 语料为**合成**（`tests/eval/ab_corpus/README.md` 标注）；mock 不进退出数字
//! （A/B 数字全部来自真实 agent 经 ACP 实跑）；超时 / 错误如实记 miss（不
//! retry-until-pass）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::Deserialize;
use session::SessionEvent;
use session::bus::EventBus;
use tessd::scrollback::ScrollbackStore;

// ---------------------------------------------------------------------------
// 语料类型（tests/eval/ab_corpus/entries.json）
// ---------------------------------------------------------------------------

/// A/B 语料条目。`expected_evidence` = 可审计评分证据（全部子串须出现）。
#[derive(Debug, Clone, Deserialize)]
pub struct AbEntry {
    /// 唯一标识（`ab-NN`）。
    pub id: String,
    /// 用户侧问题（自然语言；两臂同一问题）。
    pub question: String,
    /// 评分证据子串（大小写敏感 contains；全部须出现 = 命中）。
    pub expected_evidence: Vec<String>,
    /// 裸 scrollback 片段（`$ cmd` 回显约定）：control 臂 prompt 内嵌源；
    /// treatment 臂 ring 种子源（**同源**——公平性不变量，见 fairness 测试）。
    pub scrollback_fixture: String,
    /// 联合上下文 fixture（仅 `needs_joint=true`）：命令块 × 仓库状态。
    pub joint_context_fixture: Option<JointFixture>,
    /// `true` = 需联合上下文（Δ 贡献条目；语料 ≥40%）。
    pub needs_joint: bool,
}

/// 联合上下文 fixture（T5 context assembler 输出形态：命令块 × 仓库状态）。
#[derive(Debug, Clone, Deserialize)]
pub struct JointFixture {
    /// 失败命令块（joint 事件的 block；cwd 相对 workspace 根）。
    pub block: JointBlock,
    /// workspace 下 dirty（未提交）文件——**joint-only 事实**（不在 scrollback）。
    pub dirty_files: Vec<String>,
    /// 相关符号（动态层 JIT 命中候选；可空）。
    #[serde(default)]
    pub related_symbols: Vec<String>,
}

/// joint fixture 的命令块（compose 输入）。
#[derive(Debug, Clone, Deserialize)]
pub struct JointBlock {
    /// 命令文本。
    pub command: String,
    /// 退出码（非零 = 失败块）。
    pub exit_code: i32,
    /// 命令输出（含错误证据）。
    pub output: String,
    /// cwd 相对 workspace 根（`Path::starts_with` 组件级前缀过滤基准）。
    pub cwd_rel: String,
}

// ---------------------------------------------------------------------------
// 评分器（可审计规则——逻辑层单元测试承载已知向量）
// ---------------------------------------------------------------------------

/// 一次定位命中评分（**可审计**：纯字符串包含，无 LLM-judge）。
///
/// 命中 ⇔ `answer` 同时包含 `expected_evidence` 全部子串（大小写敏感）。
/// 空证据 = 空真（语料校验拒绝空证据条目——防御）。
#[must_use]
pub fn score_hit(answer: &str, expected_evidence: &[String]) -> bool {
    expected_evidence
        .iter()
        .all(|e| answer.contains(e.as_str()))
}

// ---------------------------------------------------------------------------
// 语料加载 + 校验
// ---------------------------------------------------------------------------

/// 加载语料目录：全部 `*.json`（每文件 = 条目数组，或单条目对象——两种形态
/// 均接受；本语料 = 单文件数组 `entries.json`）。文件名排序（确定性）。
///
/// # Errors
///
/// 目录不存在 / JSON 解析失败 / schema 不符。
pub fn load_corpus(dir: &Path) -> Result<Vec<AbEntry>, String> {
    if !dir.is_dir() {
        return Err(format!("corpus directory not found: {}", dir.display()));
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("read corpus dir {}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    let mut entries = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).map_err(|e| format!("read {}: {e}", f.display()))?;
        if let Ok(v) = serde_json::from_str::<Vec<AbEntry>>(&text) {
            entries.extend(v);
        } else if let Ok(one) = serde_json::from_str::<AbEntry>(&text) {
            entries.push(one);
        } else {
            return Err(format!(
                "{}: not a valid AbEntry array or object",
                f.display()
            ));
        }
    }
    Ok(entries)
}

/// 语料校验（计划边界 + 公平性结构）：
/// - 条目数 30–50（brief 边界）；
/// - `needs_joint` 比例 ≥ 40%（否则 20pp 差值无意义——controller 裁决）；
/// - id 唯一非空；question / scrollback_fixture 非空；scrollback 含 `$ ` 回显；
/// - `expected_evidence` 非空（每条）；
/// - `needs_joint` ⇔ `joint_context_fixture` 存在（严格）；joint fixture 的
///   block.command / cwd_rel 非空、dirty_files ≥1（joint-only 事实须存在）。
///
/// # Errors
///
/// 任一校验失败（如实报告，不静默）。
pub fn validate_corpus(entries: &[AbEntry]) -> Result<(), String> {
    let n = entries.len();
    if !(30..=50).contains(&n) {
        return Err(format!("corpus size {n} outside 30-50"));
    }
    let joint = entries.iter().filter(|e| e.needs_joint).count();
    let ratio = joint as f64 / n as f64;
    if ratio < 0.40 {
        return Err(format!(
            "needs_joint ratio {ratio:.2} ({joint}/{n}) < 0.40 (20pp delta would be meaningless)"
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for e in entries {
        if e.id.is_empty() {
            return Err("empty entry id".to_owned());
        }
        if !seen.insert(e.id.clone()) {
            return Err(format!("duplicate entry id {}", e.id));
        }
        if e.question.is_empty() {
            return Err(format!("{}: empty question", e.id));
        }
        if e.scrollback_fixture.is_empty() {
            return Err(format!("{}: empty scrollback_fixture", e.id));
        }
        if !e.scrollback_fixture.contains("$ ") {
            return Err(format!(
                "{}: scrollback_fixture lacks `$ ` command echo",
                e.id
            ));
        }
        if e.expected_evidence.is_empty() {
            return Err(format!("{}: empty expected_evidence", e.id));
        }
        if e.needs_joint {
            match &e.joint_context_fixture {
                None => {
                    return Err(format!(
                        "{}: needs_joint but no joint_context_fixture",
                        e.id
                    ));
                }
                Some(fx) => {
                    if fx.block.command.is_empty() {
                        return Err(format!("{}: joint block empty command", e.id));
                    }
                    if fx.block.cwd_rel.is_empty() {
                        return Err(format!("{}: joint block empty cwd_rel", e.id));
                    }
                    if fx.dirty_files.is_empty() {
                        return Err(format!(
                            "{}: joint fixture empty dirty_files (no joint-only fact for delta)",
                            e.id
                        ));
                    }
                }
            }
        } else if e.joint_context_fixture.is_some() {
            return Err(format!(
                "{}: not needs_joint but has joint_context_fixture",
                e.id
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// fixture 工作区 + ring 种子 + joint compose（runner 与测试共用）
// ---------------------------------------------------------------------------

/// 构造 fixture git 工作区（joint 条目）：`git init` + 写入源文件 + commit +
/// 修改 `dirty_files`（使其进入 `repo_state.dirty`）。确定性：分支显式
/// `git branch -M fixture`（不依赖 git `init.defaultBranch`）。
///
/// 调用方先写入基础源文件（本函数负责 git 化 + dirty 化）。空仓库亦可
/// （commit `--allow-empty`——防御；runner 预写源文件使 dirty = tracked+modified）。
///
/// # Errors
///
/// git 不可运行 / 文件写入失败。
pub async fn make_git_fixture(root: &Path, dirty_files: &[String]) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    git(root, &["init"]).await?;
    git(root, &["config", "user.email", "tessera-ab@fixture.local"]).await?;
    git(root, &["config", "user.name", "Tessera AB Fixture"]).await?;
    git(root, &["add", "-A"]).await?;
    git(root, &["commit", "--allow-empty", "-m", "fixture init"]).await?;
    // 确定性分支名（rename 初始分支——不依赖 init.defaultBranch / git 版本）。
    git(root, &["branch", "-M", "fixture"]).await?;
    // dirty 化：追加标记（tracked → modified dirty；缺失 → 创建 untracked dirty）。
    // porcelain `repo_state.dirty` 含 modified + untracked。
    use std::io::Write;
    for f in dirty_files {
        let p = root.join(f);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir parent: {e}"))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&p)
            .map_err(|e| format!("open dirty file {}: {e}", p.display()))?;
        writeln!(file, "// tessera-ab-dirty-marker")
            .map_err(|e| format!("write dirty file {}: {e}", p.display()))?;
    }
    Ok(())
}

/// 快速子命令（git fixture 操作 / `pi mcp list` 就绪探测）的**每调用有界超
/// 时**——消除潜在无界等待（确定性裁定，T8 fix round Minor 2）。这些操作实际
/// 亚秒级；界对齐 `AbConfig::startup_timeout`（90s），正常跑动不会误触发
/// （已记录 run 全部有界完成——加性安全网，不改动已记录数字）。
const BOUNDED_SUBCMD_TIMEOUT: Duration = Duration::from_secs(90);

/// `git` 子命令（fixture 工作区构造；失败如实报告 stderr）。**有界**：
/// `tokio::process` + 每调用 [`BOUNDED_SUBCMD_TIMEOUT`]（`kill_on_drop`——挂起
/// git 超时即杀）——消除潜在无界等待（T8 fix round Minor 2）。
async fn git(root: &Path, args: &[&str]) -> Result<(), String> {
    let out = tokio::time::timeout(
        BOUNDED_SUBCMD_TIMEOUT,
        tokio::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| {
        format!(
            "git {} timed out ({}s)",
            args.join(" "),
            BOUNDED_SUBCMD_TIMEOUT.as_secs()
        )
    })?
    .map_err(|e| format!("spawn git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// 把 scrollback fixture 发布到事件总线（`Output` 事件；collector 摄入 → ring）。
/// treatment 臂 ring 种子（与 control 臂 prompt 内嵌**同源**——公平性不变量）。
pub fn seed_ring(bus: &EventBus, pane: &str, fixture: &str) -> Result<(), String> {
    bus.publish(SessionEvent::Output {
        pane: pane.to_owned(),
        bytes: fixture.as_bytes().to_vec(),
    })
    .map_err(|e| format!("publish Output to bus: {e}"))
}

/// 等待 ring 摄入完成（有界轮询 `read_lines` 非空；collector 异步摄入）。
///
/// # Errors
///
/// 超时（collector 未摄入 / 滞后丢弃——如实报告，不静默）。
pub async fn wait_ring_seeded(
    store: &Arc<Mutex<ScrollbackStore>>,
    pane: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(read) = store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_lines(pane, None)
            && !read.lines.is_empty()
        {
            return Ok(read.lines);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "ring for pane {pane} not seeded within {timeout:?} (collector lagged?)"
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 由 joint fixture compose 一个 [`context::joint::JointEvent`]（真实 T5
/// `compose` 路径：block × `repo_state_at(root)` × cwd 前缀 dirty 过滤）。
///
/// # Errors
///
/// workspace 非 git / git 查询失败。
pub fn compose_joint(
    fixture: &JointFixture,
    ws_root: &Path,
) -> Result<context::joint::JointEvent, String> {
    let cwd = ws_root.join(&fixture.block.cwd_rel);
    let block = context::CommandBlock {
        pane: "pane-1".to_owned(),
        command: fixture.block.command.clone(),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        exit_code: Some(fixture.block.exit_code),
        output: fixture.block.output.clone(),
        duration_ms: None,
        timestamp: None,
        structured: true,
    };
    let repo = context::index::repo_state_at(ws_root);
    Ok(context::joint::compose(&block, &repo))
}

// ---------------------------------------------------------------------------
// T8 Step 3：双臂 runner（真实 agent 经 ACP；mock 不进退出数字）
// ---------------------------------------------------------------------------

use tessd::agent_host::AgentCli;

/// runner 配置（`metrics-harness ab` 子命令）。
#[derive(Debug, Clone)]
pub struct AbConfig {
    /// 语料目录（`tests/eval/ab_corpus`）。
    pub corpus_dir: PathBuf,
    /// 参跑 agent（逐 agent 透明记录；pooled = 全部 agent 合并）。
    pub agents: Vec<AgentCli>,
    /// 单 prompt 超时（有界——超时 = 诚实 miss，不 retry-until-pass）。
    pub prompt_timeout: Duration,
    /// spawn/initialize/new_session 超时（npx 暖启动覆盖；冷启动首跑可能超——
    /// 如实记录）。
    pub startup_timeout: Duration,
    /// 结果 JSON 落盘路径（可缺省；报告始终打印 stdout）。
    pub json_out: Option<PathBuf>,
}

impl Default for AbConfig {
    fn default() -> Self {
        Self {
            corpus_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ab_corpus"),
            agents: vec![AgentCli::PiAcp, AgentCli::OpenCode],
            prompt_timeout: Duration::from_secs(120),
            startup_timeout: Duration::from_secs(90),
            json_out: None,
        }
    }
}

/// 实验臂：treatment = agent 经 tessera 取上下文；control = 仅裸 scrollback。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    Treatment,
    Control,
}

impl Arm {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Treatment => "treatment",
            Self::Control => "control",
        }
    }
}

/// 单 (条目, agent, 臂) 结果。`hit = None` = 未能运行（诚实错误——计入
/// miss 分母并在报告单列）。
#[derive(Debug, Clone)]
pub struct EntryOutcome {
    pub entry_id: String,
    pub agent: String,
    pub arm: Arm,
    /// `Some(true/false)` = 评分完成；`None` = 运行失败（诚实 miss）。
    pub hit: Option<bool>,
    /// agent 回答（截断 2000 字符——报告可读性；评分用全文）。
    pub answer: String,
    pub duration_ms: u64,
    /// 失败原因（spawn/initialize/prompt 超时/评分前错误——如实）。
    pub error: Option<String>,
}

impl EntryOutcome {
    /// 命中率口径：hit == Some(true) 才计命中（None/Some(false) = miss）。
    #[must_use]
    pub fn is_hit(&self) -> bool {
        self.hit == Some(true)
    }
}

/// 逐 agent 汇总。
#[derive(Debug, Clone)]
pub struct AgentSummary {
    pub treatment_hits: usize,
    pub treatment_total: usize,
    pub control_hits: usize,
    pub control_total: usize,
    /// treatment 命中率（0-100）；无条目 = None。
    pub treatment_rate: Option<f64>,
    pub control_rate: Option<f64>,
    /// Δ（treatment - control，百分点）。
    pub delta_pp: Option<f64>,
}

/// A/B 报告（pooled + 逐 agent + 门判定）。
#[derive(Debug, Clone)]
pub struct AbReport {
    pub outcomes: Vec<EntryOutcome>,
    pub n_entries: usize,
    pub pooled_treatment_rate: f64,
    pub pooled_control_rate: f64,
    /// Δ（百分点）。
    pub delta_pp: f64,
    pub per_agent: std::collections::BTreeMap<String, AgentSummary>,
    /// 门：pooled treatment ≥ 80% 且 Δ ≥ 20pp。
    pub gate_pass: bool,
    /// 门失败根因（pass 时 None——诚实报告）。
    pub gate_root_cause: Option<String>,
}

// ---------------------------------------------------------------------------
// 临时资源 + nonce（latency.rs 同模式——复制方法而非文件）
// ---------------------------------------------------------------------------

struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn unique_nonce_ab() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// IPC 端点（latency.rs 同语义）：unix = 专属子目录 socket（EPERM 红线：
/// 裸 /tmp 非属主用户 EPERM——dcbbd30/53ff32b 教训）；Windows = 命名管道。
fn ab_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-ab-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-ab-{nonce}"))
    }
}

/// 工作目录：每 (条目, agent, 臂) 唯一 temp 目录（agent cwd = 空——两臂
/// 公平性：fixture 不在 cwd，control 无法经自身工具发现仓库状态）。
/// Err = 诚实逐条目 miss（不 panic——长矩阵不因单条目失败全毁）。
fn ab_work_dir(tag: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("tessera-ab-run-{tag}-{}", unique_nonce_ab()));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("create ab work dir {}: {e}", dir.display()))?;
    Ok(dir)
}

// ---------------------------------------------------------------------------
// treatment 臂后端（进程内真实组件——T2 ring + T5 context + T3 index/joint）
// ---------------------------------------------------------------------------

/// A/B stub 后端：`session.list` 返回种子 pane；注入恒 Err（send_input 未
/// 注册——ToolPolicy 注入门 false；防御性 Err 诚实）。
struct AbBackend {
    panes: Vec<session::PaneId>,
}

impl session::SessionBackend for AbBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<session::PaneId>> + Send + '_>> {
        let panes = self.panes.clone();
        Box::pin(async move { panes })
    }

    fn send_input(
        &self,
        _pane: &session::PaneId,
        _text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Err("injection disabled in A/B harness".to_owned()) })
    }
}

/// treatment 臂后端持有物（Drop = 清理；abort server/collector + 删 temp）。
struct TreatmentBackend {
    socket_path: PathBuf,
    server: tokio::task::JoinHandle<()>,
    collector: tokio::task::JoinHandle<()>,
    work_dir: PathBuf,
    _temp: TempFiles,
}

impl Drop for TreatmentBackend {
    fn drop(&mut self) {
        self.server.abort();
        self.collector.abort();
        // work_dir 递归删除（TempFiles 对目录用 remove_dir_all——见上）。
        let _ = std::fs::remove_dir_all(&self.work_dir);
    }
}

/// tessd 二进制定位（treatment 臂 MCP server 命令）：harness **同目录**
/// （`current_exe` 父目录——`cargo run`/发布二进制形态；metrics_harness 为
/// workspace 成员——shared target）。未构建 → 诚实错误（提示
/// `cargo build -p tessd`）。
fn resolve_tessd_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "current_exe 无父目录".to_string())?;
    let name = if cfg!(windows) { "tessd.exe" } else { "tessd" };
    let candidate = dir.join(name);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "tessd binary not found at {} — run `cargo build -p tessd` first",
            candidate.display()
        ))
    }
}

/// 搭建 treatment 臂后端：fixture 工作区（git）→ bus+store+collector（真实
/// T2 摄入）→ ring 种子（与 control 臂 prompt 内嵌**同源** fixture）→ joint
/// 种子（真实 T5 `compose` × 现场 repo_state）→ RepoIndex 全扫描 → 进程内
/// [`IpcServer`]（nonce 端点；Core 4 工具；注入门 false）。
async fn build_treatment_backend(entry: &AbEntry, work: &Path) -> Result<TreatmentBackend, String> {
    let nonce = unique_nonce_ab();
    let socket_path = ab_socket_path(&nonce);

    // fixture 工作区：预写 dirty 源文件（tracked）→ git 化 → dirty 化
    // （tracked+modified——最真实形态；repo_state.dirty 含之）。
    let ws = work.join("ws");
    let dirty: Vec<String> = entry
        .joint_context_fixture
        .as_ref()
        .map(|f| f.dirty_files.clone())
        .unwrap_or_default();
    for rel in &dirty {
        let p = ws.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir ws parent: {e}"))?;
        }
        std::fs::write(&p, format!("# fixture source: {rel}\n"))
            .map_err(|e| format!("write ws source {rel}: {e}"))?;
    }
    make_git_fixture(&ws, &dirty).await?;

    // T2：bus + store + collector（真实摄入路径）+ JointFeed。
    let bus = EventBus::new(256);
    let store = Arc::new(Mutex::new(ScrollbackStore::new(
        8 * 1024 * 1024,
        64 * 1024 * 1024,
    )));
    let joint = Arc::new(Mutex::new(context::joint::JointStore::new()));
    let feed = tessd::scrollback::JointFeed {
        joint: joint.clone(),
        root: ws.clone(),
    };
    let collector = tessd::scrollback::spawn_collector(bus.clone(), store.clone(), Some(feed));

    // ring 种子（公平性不变量：== control 臂内嵌 fixture——测试钉扎）。
    seed_ring(&bus, "pane-1", &entry.scrollback_fixture)?;
    wait_ring_seeded(&store, "pane-1", Duration::from_secs(5)).await?;

    // joint 种子（仅 needs_joint 条目）：真实 compose（block × repo_state ×
    // cwd 前缀 dirty 过滤）。
    if let Some(fx) = &entry.joint_context_fixture {
        let evt = compose_joint(fx, &ws)?;
        joint.lock().unwrap_or_else(|e| e.into_inner()).push(evt);
    }

    // T3：RepoIndex 全扫描（fixture 工作区；非 git → open Err——诚实）。
    let index = Arc::new(Mutex::new(
        context::index::RepoIndex::open(&ws).map_err(|e| format!("repo index open: {e}"))?,
    ));
    index
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .full_scan()
        .map_err(|e| format!("repo index full_scan: {e}"))?;

    // T5：ContextDaemonSource（assemble 静态/动态层 + archive）。
    let context_source = Arc::new(tessd::context_source::ContextDaemonSource::new(
        Some(index.clone()),
        Some(joint.clone()),
        Some(ws.clone()),
        store.clone(),
        bus.clone(),
        context::assemble::ContextAssembler::new(),
        work.join("archive"),
        tessd::daemon::default_shell(),
    ));

    // 进程内 IpcServer（nonce 端点——EPERM 红线：专属子目录/唯一管道名）。
    let server =
        protocol::ipc::IpcServer::bind(&socket_path).map_err(|e| format!("bind IPC: {e}"))?;
    let audit = protocol::audit_v2::AuditChainLog::open_file(work.join("audit.jsonl"))
        .map_err(|e| format!("open audit chain: {e}"))?;
    let server = server
        .serve(
            Box::new(AbBackend {
                panes: vec!["pane-1".to_owned()],
            }),
            audit,
            protocol::ipc::ServeOptions {
                // 注入门 false（send_input 不注册——A/B 只读上下文投递）。
                tool_policy: protocol::ipc::ToolPolicy::new(false),
                agent: "tessera-ab".to_owned(),
                scrollback: Some(Arc::new(tessd::scrollback::SharedScrollbackStore::new(
                    store,
                ))),
                index: Some(Arc::new(tessd::daemon::RepoIndexSource::new(
                    index,
                    ws.clone(),
                ))),
                joint: Some(Arc::new(tessd::daemon::JointStoreSource::new(joint))),
                agents: None,
                context: Some(context_source),
            },
        )
        .map_err(|e| format!("serve IPC: {e}"))?;

    let mut temp = Vec::new();
    if cfg!(unix) {
        temp.push(socket_path.clone());
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Ok(TreatmentBackend {
        socket_path,
        server,
        collector,
        work_dir: work.to_path_buf(),
        _temp: TempFiles(temp),
    })
}

// ---------------------------------------------------------------------------
// pi mcp.json 管理（T0 §4.6：pi 仅配置文件通道；备份/恢复 + 就绪检查）
// ---------------------------------------------------------------------------

/// `~/.pi/agent/mcp.json` 路径。
fn pi_mcp_json_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    Some(home.join(".pi").join("agent").join("mcp.json"))
}

/// pi mcp.json 原始内容守卫（Drop 恢复——崩溃安全：harness 中途失败不留
/// 修改态用户配置）。
struct PiMcpJsonGuard {
    path: PathBuf,
    /// 原始内容；`None` = 运行前文件**不存在**（或不可读）——restore **删除**
    /// 而非写空字节（避免在用户主目录遗留空 `mcp.json`；T8 fix round Minor 3）。
    original: Option<Vec<u8>>,
}

impl PiMcpJsonGuard {
    /// 恢复原始状态（**幂等——每次调用都执行**）。`original` 固定，重复调用
    /// 无害。逐条目收尾 + Drop 兜底均依赖真实执行：旧版一次性 `restored` 标志
    /// 会被第 1 个条目的恢复消耗，致后续条目与最终 Drop 全部空转 → 跑完残留
    /// 指向前已删除临时 socket 的陈旧 tessera 条目（违背崩溃安全初衷）。
    /// `Some` → 写回原始字节；`None`（运行前不存在）→ 删除（幂等：已无 → 忽略）。
    fn restore(&mut self) {
        match self.original.as_ref() {
            Some(bytes) => {
                let _ = std::fs::write(&self.path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

impl Drop for PiMcpJsonGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// 写入 tessera 条目（T0 §4.4 实证形态：stdio = command+args；exposure
/// direct——模型直接可见可调用，T5/T8 建议）。
fn pi_install_tessera(path: &Path, tessd: &Path, socket: &Path) -> Result<(), String> {
    let value = serde_json::json!({
        "mcpServers": {
            "tessera": {
                "command": tessd.display().to_string(),
                "args": ["--socket", socket.display().to_string(), "mcp"],
                "exposure": "direct",
            }
        }
    });
    let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
}

/// pi CLI 命令（Windows `pi.cmd`——CreateProcess 不解析 PATHEXT 裸名，
/// AgentCli::resolve 同陷阱；unix `pi`）。
fn pi_cli_command() -> String {
    #[cfg(windows)]
    {
        "pi.cmd".to_owned()
    }
    #[cfg(not(windows))]
    {
        "pi".to_owned()
    }
}

/// MCP 就绪检查（T0 handoff #1：pi×tessd 首 prompt 启动竞态——不得假设
/// 配置即就绪）。`pi mcp list` 有界重试（3 次 × 5s）；输出含 tessera +
/// connected 即就绪。全部失败 → 诚实 Err（该条目记 miss，不 retry-until-
/// pass——就绪检查是有界门，非答案重试）。
async fn pi_mcp_readiness() -> Result<(), String> {
    let cmd = pi_cli_command();
    let mut last = String::new();
    for attempt in 1..=3 {
        // **有界**：tokio::process + 每调用 BOUNDED_SUBCMD_TIMEOUT（kill_on_drop
        // ——挂起探测超时即杀）——消除潜在无界等待（T8 fix round Minor 2）。
        let out = tokio::time::timeout(
            BOUNDED_SUBCMD_TIMEOUT,
            tokio::process::Command::new(&cmd)
                .arg("mcp")
                .arg("list")
                .kill_on_drop(true)
                .output(),
        )
        .await;
        match out {
            Ok(Ok(o)) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                last = text.clone();
                if o.status.success()
                    && text.contains("tessera")
                    && text.to_ascii_lowercase().contains("connected")
                {
                    return Ok(());
                }
            }
            Ok(Err(e)) => last = format!("spawn {cmd}: {e}"),
            Err(_) => {
                last = format!(
                    "pi mcp list timed out ({}s)",
                    BOUNDED_SUBCMD_TIMEOUT.as_secs()
                )
            }
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
    Err(format!("pi mcp readiness failed after 3 attempts: {last}"))
}

// ---------------------------------------------------------------------------
// prompt 构造（两臂同一问题——唯一差异 = 上下文投递）
// ---------------------------------------------------------------------------

/// control 臂 prompt：裸 scrollback 内嵌 + 问题（无 tessera 上下文）。
fn control_prompt(entry: &AbEntry) -> Vec<acp::ContentBlock> {
    let text = format!(
        "以下是一段终端 scrollback 记录（以 $ 开头的行为用户输入的命令）。\
         请仅根据这段记录回答用户的问题。\n\
         <scrollback>\n{}\n</scrollback>\n\
         问题：{}\n\
         请直接给出答案，包含相关命令、错误信息、文件名等关键细节。",
        entry.scrollback_fixture, entry.question
    );
    // `From<&str> for ContentBlock`（schema 文本块——lifecycle.rs 同形态）。
    vec![text.as_str().into()]
}

/// treatment 臂 prompt：tessera MCP 工具指引 + 问题（上下文经工具拉取——
/// 不内嵌 fixture；ring 种子与 control 内嵌同源）。
fn treatment_prompt(entry: &AbEntry) -> Vec<acp::ContentBlock> {
    let text = format!(
        "你连接了一个名为 tessera 的 MCP server，提供以下只读工具：\n\
         - session.list：列出会话 pane\n\
         - terminal.read_scrollback：读取指定 pane 的 scrollback 行\n\
         - context.assemble：组装上下文层（layer=static/dynamic）\n\
         - context.joint_events：查询联合事件（命令块 × 仓库状态，含未提交文件）\n\
         请先使用这些工具获取回答问题所需的信息（终端历史、仓库状态等），\
         再回答问题。如果工具不可用或查询失败，请如实说明，不要编造。\n\
         问题：{}\n\
         请直接给出答案，包含相关命令、错误信息、文件名等关键细节。",
        entry.question
    );
    vec![text.as_str().into()]
}

// ---------------------------------------------------------------------------
// 单 run 驱动（per (entry, agent, arm)：全新 agent 进程——最大隔离）
// ---------------------------------------------------------------------------

/// 驱动一次 (条目, agent, 臂) run：返回评分结果（运行失败 → hit=None +
/// error——诚实 miss，不抛异常中断全矩阵）。
async fn run_single(
    entry: &AbEntry,
    agent: &AgentCli,
    arm: Arm,
    config: &AbConfig,
    tessd: &Path,
    pi_guard: &mut Option<PiMcpJsonGuard>,
) -> EntryOutcome {
    let started = Instant::now();
    let agent_label = agent.label().to_owned();
    // work 目录创建失败 = 诚实逐条目 miss（不 panic——长矩阵不因单条目全毁）。
    let work = match ab_work_dir(&format!("{agent_label}-{}-{}", arm.label(), entry.id)) {
        Ok(w) => w,
        Err(e) => {
            return EntryOutcome {
                entry_id: entry.id.clone(),
                agent: agent_label,
                arm,
                hit: None,
                answer: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e),
            };
        }
    };
    // work 目录 Drop 守卫（全臂；treatment 后端另持句柄——双删幂等忽略）。
    let _temp = TempFiles(vec![work.clone()]);

    let outcome = async {
        // ── treatment 臂：后端搭建 ──
        let backend = match arm {
            Arm::Treatment => Some(build_treatment_backend(entry, &work).await?),
            Arm::Control => None,
        };
        let socket_path = backend.as_ref().map(|b| b.socket_path.clone());

        // ── pi treatment：mcp.json 安装 + 就绪检查 ──
        if arm == Arm::Treatment && *agent == AgentCli::PiAcp {
            let Some(guard) = pi_guard.as_mut() else {
                return Err("pi mcp.json guard unavailable".to_owned());
            };
            let mcp_path = guard.path.clone();
            pi_install_tessera(&mcp_path, tessd, socket_path.as_ref().expect("socket"))?;
            pi_mcp_readiness().await?;
        }

        // ── agent spawn（cwd = 空 work 目录——两臂公平性）──
        let (command, args) = agent.resolve();
        // spawn 签名 `&[&str]`——Vec<String> 元素借用转换。
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let caps = acp::ClientCapabilities {
            fs_read: true,
            fs_write: true,
            terminal: false,
            // hold → 本 runner 自动履约（受信测试环境；报告注明）。
            fs_write_approval: true,
        };
        let mut client = tokio::time::timeout(
            config.startup_timeout,
            acp::AcpClient::spawn_with_fs_read_root(
                &command,
                &arg_refs,
                Some(&work),
                caps,
                Some(work.clone()),
            ),
        )
        .await
        .map_err(|_| format!("spawn timeout ({}s)", config.startup_timeout.as_secs()))?
        .map_err(|e| format!("spawn {agent_label}: {e}"))?;

        // initialize（有界）。
        tokio::time::timeout(config.startup_timeout, client.initialize())
            .await
            .map_err(|_| format!("initialize timeout ({}s)", config.startup_timeout.as_secs()))?
            .map_err(|e| format!("initialize {agent_label}: {e}"))?;

        // new_session（control / opencode-control：无 MCP；opencode-treatment：
        // MCP-over-ACP——T0 §4.2 实证通道；pi-treatment：mcp.json 已装）。
        let mcp_spec = match (arm, agent) {
            (Arm::Treatment, AgentCli::OpenCode) => Some(acp::McpServerStdioSpec {
                name: "tessera".to_owned(),
                command: tessd.display().to_string(),
                args: vec![
                    "--socket".to_owned(),
                    socket_path.as_ref().expect("socket").display().to_string(),
                    "mcp".to_owned(),
                ],
                env: vec![],
            }),
            _ => None,
        };
        let session = match &mcp_spec {
            Some(spec) => tokio::time::timeout(
                config.startup_timeout,
                client.new_session_with_mcp(&work, std::slice::from_ref(spec)),
            )
            .await
            .map_err(|_| "new_session timeout".to_owned())?
            .map_err(|e| format!("new_session_with_mcp: {e}"))?,
            None => tokio::time::timeout(config.startup_timeout, client.new_session(&work))
                .await
                .map_err(|_| "new_session timeout".to_owned())?
                .map_err(|e| format!("new_session: {e}"))?,
        };

        // ── prompt 驱动（select：updates 收集 + requests 应答 + 有界超时）──
        let mut updates = client.updates();
        let mut requests = client.agent_requests();
        let blocks = match arm {
            Arm::Treatment => treatment_prompt(entry),
            Arm::Control => control_prompt(entry),
        };
        // prompt_owned：拥有型 future（'static）——不借用 client（shutdown
        // 消费 self 的前提；T4B 常驻任务同形态）。
        let prompt_fut = client
            .prompt_owned(&session, blocks)
            .map_err(|e| format!("prompt_owned: {e}"))?;
        tokio::pin!(prompt_fut);

        let mut answer = String::new();
        let drive = async {
            loop {
                tokio::select! {
                    res = &mut prompt_fut => {
                        res.map_err(|e| format!("prompt: {e}"))?;
                        break Ok(());
                    }
                    upd = updates.recv() => {
                        // 其余 update 类型：容忍忽略（评分只看文本块）。
                        if let Some(acp::ServerNotification::Update(n)) = upd
                            && let acp::SessionUpdate::AgentMessageChunk(chunk) = n.update
                            && let acp::ContentBlock::Text(text) = chunk.content
                            // T4B 宿主侧第二道防线（startup-info 竞态）。
                            && !client.match_startup_info(&n.session_id, &text.text)
                        {
                            answer.push_str(&text.text);
                        }
                    }
                    req = requests.recv() => {
                        match req {
                            Some(acp::AgentRequest::Permission(id, params)) => {
                                // 自动批准（受信测试环境）：首选 allow_once，
                                // 次选 allow_always，再次首个选项。
                                let option_id = params.options.iter()
                                    .find(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
                                    .or_else(|| params.options.iter()
                                        .find(|o| o.kind == acp::PermissionOptionKind::AllowAlways))
                                    .or_else(|| params.options.first())
                                    // PermissionOptionId(pub Arc<str>)——公开 tuple 字段。
                                    .map(|o| o.option_id.0.to_string());
                                if let Some(oid) = option_id {
                                    let _ = client.respond_permission(id, &oid).await;
                                }
                            }
                            Some(acp::AgentRequest::FsWrite(id, _)) => {
                                // hold 模式自动履约（写盘归 lib——work 目录内，无害）。
                                let _ = client.respond_fs_write(id, Ok(())).await;
                            }
                            Some(acp::AgentRequest::FsRead(_, _, _)) => {
                                // lib 已自动履约 + 应答（fs_read 能力通告）。
                            }
                            Some(_) | None => {}
                        }
                    }
                }
            }
        };
        match tokio::time::timeout(config.prompt_timeout, drive).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                // 超时 = 诚实 miss（不 retry-until-pass）；回答可能部分到达。
                return Err(format!(
                    "prompt timeout ({}s)——honest miss; partial answer len={}",
                    config.prompt_timeout.as_secs(),
                    answer.len()
                ));
            }
        }
        // prompt 返回后同步排空（连接 FIFO——响应后的块已全部入 channel）。
        while let Ok(notif) = updates.try_recv() {
            if let acp::ServerNotification::Update(n) = notif
                && let acp::SessionUpdate::AgentMessageChunk(chunk) = n.update
                && let acp::ContentBlock::Text(text) = chunk.content
                && !client.match_startup_info(&n.session_id, &text.text)
            {
                answer.push_str(&text.text);
            }
        }

        // ── 收尾：kill agent（进程树）──
        let _ = client.shutdown().await;

        // ── pi treatment：恢复 mcp.json（逐条目——下一条目重装）──
        if arm == Arm::Treatment
            && *agent == AgentCli::PiAcp
            && let Some(guard) = pi_guard.as_mut()
        {
            guard.restore();
        }

        // ── 评分（可审计：全部证据子串 contains）──
        let hit = score_hit(&answer, &entry.expected_evidence);
        Ok(EntryOutcome {
            entry_id: entry.id.clone(),
            agent: agent_label.clone(),
            arm,
            hit: Some(hit),
            answer: answer.chars().take(2000).collect(),
            duration_ms: started.elapsed().as_millis() as u64,
            error: None,
        })
    }
    .await;

    // 错误路径：清理后端 + pi 恢复（outcome 分支内已处理成功路径；此处兜底）。
    match &outcome {
        Err(e) => {
            if arm == Arm::Treatment
                && *agent == AgentCli::PiAcp
                && let Some(guard) = pi_guard.as_mut()
            {
                guard.restore();
            }
            EntryOutcome {
                entry_id: entry.id.clone(),
                agent: agent_label,
                arm,
                hit: None,
                answer: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e.clone()),
            }
        }
        Ok(o) => o.clone(),
    }
}

// ---------------------------------------------------------------------------
// 全矩阵 run + 报告
// ---------------------------------------------------------------------------

/// 运行完整 A/B 矩阵：每 (条目, agent, 臂) 一次 run；pooled + 逐 agent +
/// 门判定。顺序执行（strata 单实例——并发竞争污染延迟/失败率）。
pub async fn run_ab(config: &AbConfig) -> Result<AbReport, String> {
    let entries = load_corpus(&config.corpus_dir)?;
    validate_corpus(&entries)?;
    let tessd = resolve_tessd_binary()?;

    // pi mcp.json 守卫（读原始内容；Drop/逐条目恢复）。`original = None`
    // （运行前不存在/不可读）→ restore 删除而非遗留空文件（T8 fix round Minor 3）。
    let mut pi_guard = pi_mcp_json_path().map(|path| {
        let original = std::fs::read(&path).ok();
        PiMcpJsonGuard { path, original }
    });

    let mut outcomes = Vec::new();
    for agent in &config.agents {
        for entry in &entries {
            for arm in [Arm::Treatment, Arm::Control] {
                let outcome = run_single(entry, agent, arm, config, &tessd, &mut pi_guard).await;
                eprintln!(
                    "[ab] {} {} {} → hit={:?} ({}ms){}",
                    entry.id,
                    agent.label(),
                    arm.label(),
                    outcome.hit,
                    outcome.duration_ms,
                    outcome
                        .error
                        .as_ref()
                        .map(|e| format!(" ERR: {e}"))
                        .unwrap_or_default()
                );
                outcomes.push(outcome);
            }
        }
    }
    // 守卫 drop → 恢复（兜底）。
    drop(pi_guard);

    // ── 汇总 ──
    let mut per_agent: std::collections::BTreeMap<String, AgentSummary> =
        std::collections::BTreeMap::new();
    for agent in &config.agents {
        let label = agent.label();
        let t: Vec<&EntryOutcome> = outcomes
            .iter()
            .filter(|o| o.agent == label && o.arm == Arm::Treatment)
            .collect();
        let c: Vec<&EntryOutcome> = outcomes
            .iter()
            .filter(|o| o.agent == label && o.arm == Arm::Control)
            .collect();
        let rate = |v: &[&EntryOutcome]| {
            if v.is_empty() {
                None
            } else {
                Some(v.iter().filter(|o| o.is_hit()).count() as f64 / v.len() as f64 * 100.0)
            }
        };
        let (tr, cr) = (rate(&t), rate(&c));
        per_agent.insert(
            label.to_owned(),
            AgentSummary {
                treatment_hits: t.iter().filter(|o| o.is_hit()).count(),
                treatment_total: t.len(),
                control_hits: c.iter().filter(|o| o.is_hit()).count(),
                control_total: c.len(),
                treatment_rate: tr,
                control_rate: cr,
                delta_pp: match (tr, cr) {
                    (Some(a), Some(b)) => Some(a - b),
                    _ => None,
                },
            },
        );
    }

    let t_all: Vec<&EntryOutcome> = outcomes
        .iter()
        .filter(|o| o.arm == Arm::Treatment)
        .collect();
    let c_all: Vec<&EntryOutcome> = outcomes.iter().filter(|o| o.arm == Arm::Control).collect();
    let pooled_t = t_all.iter().filter(|o| o.is_hit()).count() as f64 / t_all.len() as f64 * 100.0;
    let pooled_c = c_all.iter().filter(|o| o.is_hit()).count() as f64 / c_all.len() as f64 * 100.0;
    let delta = pooled_t - pooled_c;

    // ── 门判定（pooled ≥80% 且 Δ ≥20pp）──
    let mut root_causes = Vec::new();
    if pooled_t < 80.0 {
        root_causes.push(format!("pooled treatment {:.1}% < 80%", pooled_t));
    }
    if delta < 20.0 {
        root_causes.push(format!("Δ {delta:.1}pp < 20pp"));
    }
    // 根因线索（诚实）：joint 条目命中率分层（Δ 机制是否生效）。
    let joint_t: Vec<&&EntryOutcome> = t_all
        .iter()
        .filter(|o| entries.iter().any(|e| e.id == o.entry_id && e.needs_joint))
        .collect();
    let nonjoint_t: Vec<&&EntryOutcome> = t_all
        .iter()
        .filter(|o| entries.iter().any(|e| e.id == o.entry_id && !e.needs_joint))
        .collect();
    if !joint_t.is_empty() && !nonjoint_t.is_empty() {
        let jr =
            joint_t.iter().filter(|o| o.is_hit()).count() as f64 / joint_t.len() as f64 * 100.0;
        let nr = nonjoint_t.iter().filter(|o| o.is_hit()).count() as f64 / nonjoint_t.len() as f64
            * 100.0;
        eprintln!("[ab] treatment joint={jr:.1}% non-joint={nr:.1}%（Δ 机制分层）");
    }

    Ok(AbReport {
        outcomes,
        n_entries: entries.len(),
        pooled_treatment_rate: pooled_t,
        pooled_control_rate: pooled_c,
        delta_pp: delta,
        per_agent,
        gate_pass: root_causes.is_empty(),
        gate_root_cause: if root_causes.is_empty() {
            None
        } else {
            Some(root_causes.join("; "))
        },
    })
}

/// 报告渲染（stdout 文本表 + 可选 JSON）。
pub fn render_report(report: &AbReport) -> String {
    let mut out = String::new();
    out.push_str("== Tessera Phase 1 T8：A/B 校准报告 ==\n\n");
    out.push_str(&format!(
        "语料：{} 条（合成；needs_joint ≥40% 校验通过）\n\n",
        report.n_entries
    ));
    out.push_str("-- 逐 agent 表 --\n");
    out.push_str(&format!(
        "{:<12} {:>14} {:>14} {:>10}\n",
        "agent", "treatment", "control", "Δ(pp)"
    ));
    for (label, s) in &report.per_agent {
        out.push_str(&format!(
            "{:<12} {:>7}/{:<6} {:>7}/{:<6} {:>10}\n",
            label,
            s.treatment_hits,
            s.treatment_total,
            s.control_hits,
            s.control_total,
            s.delta_pp
                .map(|d| format!("{d:+.1}"))
                .unwrap_or_else(|| "n/a".to_owned())
        ));
    }
    out.push_str(&format!(
        "\npooled：treatment {:.1}%  control {:.1}%  Δ {:.1}pp\n\n",
        report.pooled_treatment_rate, report.pooled_control_rate, report.delta_pp
    ));
    out.push_str("-- 门判定（pooled ≥80% 且 Δ ≥20pp）--\n");
    match (&report.gate_root_cause, report.gate_pass) {
        (None, true) => out.push_str("PASS\n"),
        (Some(causes), _) => out.push_str(&format!("MISS（诚实未达标）：{causes}\n")),
        _ => out.push_str("（状态不一致——不应到达）\n"),
    }
    out
}

/// JSON 序列化（`--out` 落盘；serde_json::Value 形态——无新依赖）。
pub fn report_to_json(report: &AbReport) -> serde_json::Value {
    use serde_json::json;
    json!({
        "n_entries": report.n_entries,
        "pooled_treatment_rate": report.pooled_treatment_rate,
        "pooled_control_rate": report.pooled_control_rate,
        "delta_pp": report.delta_pp,
        "gate_pass": report.gate_pass,
        "gate_root_cause": report.gate_root_cause,
        "per_agent": report.per_agent.iter().map(|(k, v)| (k.clone(), json!({
            "treatment_hits": v.treatment_hits,
            "treatment_total": v.treatment_total,
            "control_hits": v.control_hits,
            "control_total": v.control_total,
            "treatment_rate": v.treatment_rate,
            "control_rate": v.control_rate,
            "delta_pp": v.delta_pp,
        }))).collect::<serde_json::Map<_, _>>(),
        "outcomes": report.outcomes.iter().map(|o| json!({
            "entry_id": o.entry_id,
            "agent": o.agent,
            "arm": o.arm.label(),
            "hit": o.hit,
            "duration_ms": o.duration_ms,
            "error": o.error,
            "answer": o.answer,
        })).collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------------------
// 逻辑层单元测试（R7：已知向量——命中/miss 判定 + 双臂同源公平性）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- 评分器已知向量（Step 2：命中/miss 判定，先于 runner）--------------

    #[test]
    fn scorer_hit_when_all_evidence_present() {
        let ev = vec![
            "cargo build".to_owned(),
            "E0433".to_owned(),
            "src/main.rs".to_owned(),
        ];
        let answer = "你跑了 `cargo build`，失败原因是 E0433（未解析的模块），位置 src/main.rs。";
        assert!(score_hit(answer, &ev), "answer: {answer}");
    }

    #[test]
    fn scorer_miss_when_one_evidence_absent() {
        let ev = vec!["cargo build".to_owned(), "E0433".to_owned()];
        // 缺 E0433 → miss。
        assert!(!score_hit("你跑了 cargo build，但没提到错误码。", &ev));
    }

    #[test]
    fn scorer_is_case_sensitive() {
        let ev = vec!["E0433".to_owned()];
        // 小写 e0433 ≠ E0433（大小写敏感——避免误报）。
        assert!(!score_hit("error e0433 occurred", &ev));
        assert!(score_hit("error E0433 occurred", &ev));
    }

    #[test]
    fn scorer_requires_exact_substring_not_partial() {
        let ev = vec!["parser.rs".to_owned(), "src/parser.rs".to_owned()];
        // 只有 "parser.rs"（无 "src/parser.rs"）→ miss（子串精确性）。
        assert!(!score_hit("文件 parser.rs 有问题", &ev));
        assert!(score_hit("文件 src/parser.rs 有问题", &ev));
    }

    #[test]
    fn scorer_empty_evidence_is_vacuous_hit() {
        // 空证据 = 空真（语料校验拒绝空证据条目——此处钉扎评分器语义）。
        assert!(score_hit("anything", &[]));
    }

    #[test]
    fn scorer_order_independent() {
        // 证据是集合（非有序）——回答中出现顺序无关。
        let ev = vec!["FAILED".to_owned(), "cargo test".to_owned()];
        assert!(score_hit("cargo test 红了：FAILED", &ev));
        assert!(score_hit("FAILED —— 来自 cargo test", &ev));
    }

    // -- 语料校验已知向量 --------------------------------------------------

    fn entry(id: &str, needs_joint: bool) -> AbEntry {
        AbEntry {
            id: id.to_owned(),
            question: "q".to_owned(),
            expected_evidence: vec!["E".to_owned()],
            scrollback_fixture: "$ cmd\nout\n".to_owned(),
            joint_context_fixture: if needs_joint {
                Some(JointFixture {
                    block: JointBlock {
                        command: "cargo build".to_owned(),
                        exit_code: 1,
                        output: "err".to_owned(),
                        cwd_rel: "src".to_owned(),
                    },
                    dirty_files: vec!["src/main.rs".to_owned()],
                    related_symbols: vec![],
                })
            } else {
                None
            },
            needs_joint,
        }
    }

    #[test]
    fn validate_rejects_too_few_entries() {
        let entries: Vec<AbEntry> = (0..29).map(|i| entry(&format!("ab-{i}"), false)).collect();
        assert!(validate_corpus(&entries).is_err());
    }

    #[test]
    fn validate_rejects_low_needs_joint_ratio() {
        // 30 条，5 条 joint（16.7% < 40%）→ err。
        let mut entries: Vec<AbEntry> = (0..25).map(|i| entry(&format!("a-{i}"), false)).collect();
        entries.extend((0..5).map(|i| entry(&format!("j-{i}"), true)));
        assert!(validate_corpus(&entries).is_err());
    }

    #[test]
    fn validate_accepts_40pct_needs_joint() {
        // 40 条，16 条 joint（40%）→ ok。
        let mut entries: Vec<AbEntry> = (0..24).map(|i| entry(&format!("a-{i}"), false)).collect();
        entries.extend((0..16).map(|i| entry(&format!("j-{i}"), true)));
        assert!(validate_corpus(&entries).is_ok());
    }

    #[test]
    fn validate_rejects_duplicate_ids() {
        let mut entries: Vec<AbEntry> = (0..30).map(|i| entry(&format!("ab-{i}"), false)).collect();
        entries[29].id = entries[0].id.clone();
        assert!(validate_corpus(&entries).is_err());
    }

    #[test]
    fn validate_rejects_empty_evidence() {
        let mut entries: Vec<AbEntry> = (0..30).map(|i| entry(&format!("ab-{i}"), false)).collect();
        entries[0].expected_evidence.clear();
        assert!(validate_corpus(&entries).is_err());
    }

    #[test]
    fn validate_rejects_joint_without_fixture_and_vice_versa() {
        let mut entries: Vec<AbEntry> = (0..30).map(|i| entry(&format!("ab-{i}"), false)).collect();
        // needs_joint=true 但无 fixture → err。
        entries[0].needs_joint = true;
        entries[0].joint_context_fixture = None;
        assert!(validate_corpus(&entries).is_err());
        // needs_joint=false 但有 fixture → err。
        let mut entries2: Vec<AbEntry> =
            (0..30).map(|i| entry(&format!("ab-{i}"), false)).collect();
        entries2[1].joint_context_fixture = Some(JointFixture {
            block: JointBlock {
                command: "c".to_owned(),
                exit_code: 1,
                output: "".to_owned(),
                cwd_rel: ".".to_owned(),
            },
            dirty_files: vec!["f".to_owned()],
            related_symbols: vec![],
        });
        assert!(validate_corpus(&entries2).is_err());
    }

    #[test]
    fn validate_rejects_joint_without_dirty_files() {
        // joint-only 事实（dirty 文件）须存在——否则 Δ 无贡献。
        let mut entries: Vec<AbEntry> = (0..30).map(|i| entry(&format!("ab-{i}"), false)).collect();
        entries[0] = entry("ab-0", true);
        entries[0]
            .joint_context_fixture
            .as_mut()
            .unwrap()
            .dirty_files
            .clear();
        assert!(validate_corpus(&entries).is_err());
    }

    // -- 真实语料（Step 1 数据）--------------------------------------------

    fn real_corpus() -> Vec<AbEntry> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ab_corpus");
        load_corpus(&dir).expect("load ab_corpus")
    }

    #[test]
    fn real_corpus_validates() {
        let entries = real_corpus();
        validate_corpus(&entries).expect("real ab_corpus must validate");
        assert!(
            (30..=50).contains(&entries.len()),
            "corpus size {} outside 30-50",
            entries.len()
        );
    }

    #[test]
    fn real_corpus_needs_joint_at_least_40pct() {
        let entries = real_corpus();
        let joint = entries.iter().filter(|e| e.needs_joint).count();
        let ratio = joint as f64 / entries.len() as f64;
        assert!(
            ratio >= 0.40,
            "needs_joint ratio {ratio:.2} ({joint}/{}) < 0.40",
            entries.len()
        );
    }

    // -- 双臂 fixture 同源公平性（Step 2）---------------------------------

    #[tokio::test]
    async fn fairness_ring_content_equals_scrollback_fixture() {
        // 公平性不变量：treatment 臂 ring 内容（经真实 bus+collector 摄入）
        // == control 臂 prompt 内嵌的 scrollback fixture（同源）。
        let fixture = "$ cargo build\n   Compiling tessera v0.0.0\nerror[E0433]: failed to resolve\n  --> crates/tessd/src/daemon.rs:12:5\nerror: could not compile `tessd`\n";
        let bus = EventBus::new(256);
        let store = Arc::new(Mutex::new(ScrollbackStore::new(
            8 * 1024 * 1024,
            64 * 1024 * 1024,
        )));
        let _collector = tessd::scrollback::spawn_collector(bus.clone(), store.clone(), None);

        seed_ring(&bus, "pane-1", fixture).expect("seed ring");
        let lines = wait_ring_seeded(&store, "pane-1", Duration::from_secs(5))
            .await
            .expect("ring seeded");

        // read_lines 语义：按 \n 切分、去尾随 \r、末尾未终结段保留。fixture 以
        // \n 结尾 → 与 fixture.lines() 一致。
        let expected: Vec<String> = fixture.lines().map(str::to_owned).collect();
        assert_eq!(
            lines, expected,
            "ring content must equal fixture (same-source fairness)"
        );
    }

    #[tokio::test]
    async fn fairness_every_real_corpus_fixture_roundtrips_ring() {
        // 全部真实语料 fixture 经 ring 往返 == 原文（同源公平性全量）。
        let entries = real_corpus();
        for e in &entries {
            let bus = EventBus::new(256);
            let store = Arc::new(Mutex::new(ScrollbackStore::new(
                8 * 1024 * 1024,
                64 * 1024 * 1024,
            )));
            let _collector = tessd::scrollback::spawn_collector(bus.clone(), store.clone(), None);
            seed_ring(&bus, "pane-1", &e.scrollback_fixture).expect("seed");
            let lines = wait_ring_seeded(&store, "pane-1", Duration::from_secs(5))
                .await
                .unwrap_or_else(|err| panic!("{}: {err}", e.id));
            let expected: Vec<String> = e.scrollback_fixture.lines().map(str::to_owned).collect();
            assert_eq!(lines, expected, "{}: ring != fixture", e.id);
        }
    }

    // -- joint compose（真实 T5 compose 路径）------------------------------

    #[tokio::test]
    async fn compose_joint_filters_dirty_under_cwd() {
        let dir = std::env::temp_dir().join(format!("tessera-ab-compose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir");
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("write");
        std::fs::write(dir.join("README.md"), "# fixture\n").expect("write");
        make_git_fixture(&dir, &["src/main.rs".to_owned()])
            .await
            .expect("git fixture");

        let fixture = JointFixture {
            block: JointBlock {
                command: "cargo build".to_owned(),
                exit_code: 1,
                output: "error[E0433]".to_owned(),
                cwd_rel: "src".to_owned(),
            },
            dirty_files: vec!["src/main.rs".to_owned()],
            related_symbols: vec![],
        };
        let evt = compose_joint(&fixture, &dir).expect("compose");
        // dirty_under_cwd = repo.dirty 中 cwd（dir/src）前缀下的文件。
        assert!(
            evt.dirty_under_cwd
                .iter()
                .any(|p| p.ends_with("src/main.rs")),
            "dirty_under_cwd: {:?}",
            evt.dirty_under_cwd
        );
        assert_eq!(evt.block.command, "cargo build");
        assert_eq!(evt.block.exit_code, Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
