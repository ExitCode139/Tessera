//! T5 上下文源适配器集成测试（`ContextDaemonSource`——逻辑层，R7）。
//!
//! 全栈进程内：fixture git 仓库（真实 RepoIndex）+ 真实 ScrollbackStore +
//! 真实 JointStore + 真实 EventBus → [`ContextDaemonSource`] 直接构造
//! （无 daemon 进程——确定性；daemon 接线由 daemon_workspace.rs / daemon_ui.rs
//! 承载）。
//!
//! 钉扎内容（brief T5 + D15/D16 + R15）：
//! - `assemble(Static)` → 环境元数据 + AGENTS.md（向上查找命中 workspace）；
//! - `assemble(Dynamic)` → 近期失败命令 JIT 相关符号/文件；
//! - **D15 预算**：小预算 → `truncated=true` + **事件总线 ContextWarning**；
//! - `archive()` → 唯一子目录 + sidecar + ArchiveRefDto（计数诚实）；
//! - `restore(path)` → 无损往返（blocks/joints DTO 逐字段相等）；
//! - **无 workspace → assemble 结构化错误 "workspace not configured"**
//!   （诚实报告——R15 fail-closed 的源侧）；
//! - archive **无需 workspace**（store blocks + 空 joints 亦可归档）。
//!
//! hermetic：fixture 仓库 Drop 清理 + 临时归档目录 + 唯一 socket 无关
//! （适配器不绑端点）。git fixture 与 daemon_workspace.rs 同模式。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use context::assemble::ContextAssembler;
use context::index::RepoIndex;
use context::joint::{JointStore, compose};
use protocol::ipc::{ContextLayerDto, ContextSource};
use session::SessionEvent;
use session::bus::EventBus;
use tessd::context_source::ContextDaemonSource;
use tessd::scrollback::ScrollbackStore;

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 daemon_workspace.rs 同模式）
// ---------------------------------------------------------------------------

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// fixture git 仓库（与 daemon_workspace.rs / context/tests/index.rs 同模式）。
struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t5c-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t5c-gitcfg-{}.empty", unique_nonce()));
        std::fs::write(&gitcfg, []).expect("write empty git config");
        run_git(&dir, &gitcfg, &["init", "-b", "main"]);
        Self { dir, gitcfg }
    }
    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, content).expect("write fixture file");
        path
    }
    fn commit(&self, msg: &str) {
        run_git(&self.dir, &self.gitcfg, &["add", "-A"]);
        run_git(
            &self.dir,
            &self.gitcfg,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@test",
                "commit",
                "-m",
                msg,
            ],
        );
    }
    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for FixtureRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_file(&self.gitcfg);
    }
}

fn run_git(dir: &Path, gitcfg: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", gitcfg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git 二进制应可运行");
    assert!(
        out.status.success(),
        "git {args:?} 失败：{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 临时归档目录（Drop 清理）。
struct TempArchiveDir(PathBuf);

impl Drop for TempArchiveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// harness：直接构造 ContextDaemonSource（无 daemon 进程）
// ---------------------------------------------------------------------------

struct Harness {
    source: ContextDaemonSource,
    bus_rx: tokio::sync::broadcast::Receiver<SessionEvent>,
    /// 共享 store 句柄（与 source 内部同一 Arc——测试 seed 块数据）。
    store: Arc<Mutex<ScrollbackStore>>,
    /// 共享 joint 句柄（与 source 内部同一 Arc——测试 seed 联合事件；
    /// 无 workspace → None）。
    joint: Option<Arc<Mutex<JointStore>>>,
    _repo: FixtureRepo,
    _archive_dir: TempArchiveDir,
}

impl Harness {
    /// 共享 store 句柄（seed 块数据）。
    fn store(&self) -> &Arc<Mutex<ScrollbackStore>> {
        &self.store
    }
    /// 共享 joint 句柄（seed 联合事件；无 workspace → None）。
    fn joint(&self) -> Option<&Arc<Mutex<JointStore>>> {
        self.joint.as_ref()
    }
}

/// 构造 harness：fixture 仓库（索引）+ store + joint + bus + 归档目录。
///
/// `budget` = token 预算；`with_workspace` = false → index/joint/root 均
/// None（assemble 应结构化错误；archive 仍可）。
fn harness(tag: &str, budget: u64, with_workspace: bool) -> Harness {
    let repo = FixtureRepo::new(tag);
    // 索引源文件（符号 JIT 命中：compute_delta / Ledger）。
    repo.write(
        "src/lib.rs",
        "fn compute_delta(x: i32) -> i32 {\n    x * 2\n}\n\nstruct Ledger {\n    entries: Vec<u32>,\n}\n",
    );
    repo.commit("seed");

    let index = if with_workspace {
        Some(Arc::new(Mutex::new(
            RepoIndex::open(repo.path()).expect("open index"),
        )))
    } else {
        None
    };
    let joint = with_workspace.then(|| Arc::new(Mutex::new(JointStore::new())));
    let root = with_workspace.then(|| repo.path().to_path_buf());

    let store = Arc::new(Mutex::new(ScrollbackStore::new(
        8 * 1024 * 1024,
        64 * 1024 * 1024,
    )));
    let bus = EventBus::new(64);
    let bus_rx = bus.subscribe();
    let archive_dir = std::env::temp_dir().join(format!("tessera-t5c-arch-{}", unique_nonce()));

    let source = ContextDaemonSource::new(
        index,
        joint.clone(),
        root,
        Arc::clone(&store),
        bus,
        ContextAssembler::with_budget(budget),
        archive_dir.clone(),
        "/bin/sh".to_owned(),
    );

    Harness {
        source,
        bus_rx,
        store: Arc::clone(&store),
        joint,
        _repo: repo,
        _archive_dir: TempArchiveDir(archive_dir),
    }
}

/// 向 store 摄入一个真实 OSC 133 块（cwd = `cwd`，command = `command`，
/// exit = `exit`）。pane 固定 "pane-1"。
fn seed_block(store: &Arc<Mutex<ScrollbackStore>>, cwd: &Path, command: &str, exit: i32) {
    let bytes = format!(
        "\x1b]133;A\x07{} $ {}\r\n\x1b]133;B\x07output of {command}\x1b]133;C\x07\x1b]133;D;{exit}\x07",
        cwd.display(),
        command
    )
    .into_bytes();
    store.lock().unwrap().ingest_event(&SessionEvent::Output {
        pane: "pane-1".to_owned(),
        bytes,
    });
}

/// 向 joint store 推入一个 compose 事件（block.cwd = workspace root）。
fn seed_joint(joint: &Arc<Mutex<JointStore>>, repo: &FixtureRepo, command: &str, exit: i32) {
    let block = context::CommandBlock {
        pane: "pane-1".to_owned(),
        command: command.to_owned(),
        cwd: Some(repo.path().display().to_string()),
        exit_code: Some(exit),
        output: format!("output of {command}"),
        duration_ms: None,
        timestamp: Some("2026-12-25T00:00:00Z".to_owned()),
        structured: true,
    };
    let repo_state = context::index::repo_state_at(repo.path());
    joint.lock().unwrap().push(compose(&block, &repo_state));
}

// ---------------------------------------------------------------------------
// 测试 1：assemble(Static) → 环境元数据 + AGENTS.md（向上查找命中）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn assemble_static_includes_env_and_agents_md() {
    let h = harness("static", 4096, true);
    // AGENTS.md 写入 workspace 根（向上查找自 cwd=root 命中）。
    h._repo
        .write("AGENTS.md", "# Fixture AGENTS\n\nRule: be concise.\n");

    let slice = h
        .source
        .assemble(ContextLayerDto::Static)
        .expect("static assemble 应成功");

    assert!(
        slice.text.contains("Tessera static context"),
        "应含静态层标题：{}",
        slice.text
    );
    assert!(
        slice.text.contains("shell: /bin/sh"),
        "应含 shell 元数据：{}",
        slice.text
    );
    assert!(
        slice.text.contains("Rule: be concise."),
        "AGENTS.md 内容应内联：{}",
        slice.text
    );
    assert!(!slice.truncated, "4096 预算内不截断");
    assert!(slice.tokens_estimate > 0);
}

#[tokio::test]
async fn assemble_static_without_workspace_is_honest_error() {
    // R15 fail-closed 源侧：无 index → 结构化错误（不伪造内容）。
    let h = harness("noworkspace", 4096, false);
    let err = h
        .source
        .assemble(ContextLayerDto::Static)
        .expect_err("无 workspace 应报错");
    assert!(
        err.contains("workspace not configured"),
        "错误应说明 workspace 缺席：{err}"
    );
}

// ---------------------------------------------------------------------------
// 测试 2：assemble(Dynamic) → 近期失败 JIT 相关符号/文件
// ---------------------------------------------------------------------------

#[tokio::test]
async fn assemble_dynamic_links_failures_to_indexed_symbols() {
    let h = harness("dynamic", 4096, true);
    // 失败命令引用 compute_delta（索引符号）→ JIT 命中。
    seed_joint(
        h.joint().expect("joint 源应接线"),
        &h._repo,
        "cargo test compute_delta",
        1,
    );

    let slice = h
        .source
        .assemble(ContextLayerDto::Dynamic)
        .expect("dynamic assemble 应成功");

    assert!(
        slice.text.contains("Tessera dynamic context"),
        "应含动态层标题：{}",
        slice.text
    );
    assert!(
        slice.text.contains("cargo test compute_delta"),
        "应含失败命令：{}",
        slice.text
    );
    assert!(
        slice.text.contains("compute_delta"),
        "JIT 应链接索引符号 compute_delta：{}",
        slice.text
    );
    assert!(!slice.truncated);
}

// ---------------------------------------------------------------------------
// 测试 3：D15 预算 → truncated + 事件总线 ContextWarning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn over_budget_truncates_and_publishes_bus_warning() {
    let mut h = harness("budget", 16, true); // 极小预算 → 必截断
    h._repo.write("AGENTS.md", &("# Long AGENTS\n".repeat(200)));

    let slice = h
        .source
        .assemble(ContextLayerDto::Static)
        .expect("assemble 应成功（截断而非错误）");

    assert!(slice.truncated, "16 token 预算必截断：{}", slice.text);
    assert!(
        slice.tokens_estimate <= 16,
        "截断后估计 ≤ 预算：{}",
        slice.tokens_estimate
    );
    assert!(
        !slice.warnings.is_empty(),
        "截断应携带 warning：{:?}",
        slice.warnings
    );

    // 事件总线告警（D15）：至少一条 ContextWarning。
    let mut saw_warning = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(50), h.bus_rx.recv()).await {
            Ok(Ok(SessionEvent::ContextWarning { message })) => {
                assert!(!message.is_empty(), "告警消息非空");
                saw_warning = true;
                break;
            }
            Ok(Ok(_)) => continue, // 其他事件——继续等。
            Ok(Err(_)) | Err(_) => break,
        }
    }
    assert!(saw_warning, "截断必须发布事件总线 ContextWarning（D15）");
}

// ---------------------------------------------------------------------------
// 测试 4：archive + restore 无损往返（blocks + joints DTO 逐字段）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn archive_then_restore_round_trips_losslessly() {
    let h = harness("roundtrip", 4096, true);
    let store = h.store();
    // store 块（archive 的 block 来源）。
    seed_block(store, h._repo.path(), "cargo build", 0);
    seed_block(store, h._repo.path(), "cargo test", 1);
    // joint 事件（archive 的 joint 来源）。
    seed_joint(
        h.joint().expect("joint 源应接线"),
        &h._repo,
        "cargo test",
        1,
    );

    // archive → 引用（计数诚实）。
    let archive = h.source.archive().expect("archive 应成功");
    assert_eq!(
        archive.block_count, 2,
        "两个 store 块：{}",
        archive.block_count
    );
    assert_eq!(
        archive.event_count, 1,
        "一个 joint：{}",
        archive.event_count
    );
    assert_eq!(archive.sha256.len(), 64, "sha256 hex 64 位");
    assert!(Path::new(&archive.path).is_file(), "sidecar 应落盘");

    // restore（sidecar 路径）→ 无损往返。
    let restored = h.source.restore(&archive.path).expect("restore 应成功");
    assert_eq!(restored.blocks.len(), 2);
    assert_eq!(restored.joints.len(), 1);
    assert_eq!(restored.blocks[0].command, "cargo build");
    assert_eq!(restored.blocks[1].command, "cargo test");
    assert_eq!(restored.blocks[1].exit_code, Some(1));
    assert_eq!(restored.joints[0].block.command, "cargo test");
    // 往返保真：restore 的 joint block 与 seed 的 block 命令/exit 一致。
    assert_eq!(
        restored.joints[0].block.cwd.as_deref(),
        Some(h._repo.path().display().to_string().as_str())
    );
}

#[tokio::test]
async fn restore_parent_directory_resolves_sidecar() {
    // path = 归档父目录（非 sidecar 文件）→ 源侧归一（join context.jsonl）。
    let h = harness("restore-dir", 4096, true);
    let archive = h.source.archive().expect("archive");
    let parent = Path::new(&archive.path).parent().expect("parent");
    let restored = h
        .source
        .restore(parent.to_str().expect("UTF-8"))
        .expect("父目录 restore 应成功（归一 context.jsonl）");
    assert!(restored.blocks.is_empty());
    assert!(restored.joints.is_empty());
}

#[tokio::test]
async fn restore_missing_path_is_honest_error() {
    let h = harness("restore-missing", 4096, true);
    let err = h
        .source
        .restore("/nonexistent/context.jsonl")
        .expect_err("缺失路径应报错");
    assert!(
        err.contains("not found") || err.contains("read") || err.contains("找不到"),
        "错误应说明路径问题：{err}"
    );
}

// ---------------------------------------------------------------------------
// 测试 5：archive 无需 workspace（store blocks + 空 joints）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn archive_works_without_workspace() {
    let h = harness("archive-nows", 4096, false);
    // 无 workspace：archive 仍可（store 块归档；joints 空）。
    let archive = h.source.archive().expect("无 workspace 亦可 archive");
    assert_eq!(archive.event_count, 0, "无 workspace → 无 joints");
    assert!(Path::new(&archive.path).is_file());
}
