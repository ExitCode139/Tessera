//! 联合事件测试（T3 Step 1 RED → Step 3 GREEN；fix round：compose 签名
//! `(&CommandBlock, &RepoState)`——锁无关 repo 状态，Important 3）。
//!
//! 钉扎内容（brief Step 1/3 + controller rulings）：
//! - `compose(block, repo_state)`：block × repo_state × dirty_under_cwd
//!   （cwd 前缀过滤）；
//! - block.cwd = None → dirty_under_cwd 空（无法归属，诚实）；
//! - JointStore cap 10_000 + 诚实丢弃标记（dropped 计数 + 最旧淘汰）；
//! - query(pane, since)：pane 过滤 + since（摄入时刻）过滤。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use context::CommandBlock;
use context::index::{RepoIndex, RepoState};
use context::joint::{JointEvent, JointStore, compose};

// ---------------------------------------------------------------------------
// fixture：临时 git 仓库（与 tests/index.rs 同模式；测试工具不导出）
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

/// hermetic（Minor 6）：`gitcfg` = 空全局配置（必须存在——git 对不存在的
/// GIT_CONFIG_GLOBAL 路径 fatal）+ GIT_CONFIG_NOSYSTEM=1。
struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t3j-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t3j-gitcfg-{}.empty", unique_nonce()));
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

fn block(pane: &str, command: &str, cwd: Option<&str>) -> CommandBlock {
    CommandBlock {
        pane: pane.to_owned(),
        command: command.to_owned(),
        cwd: cwd.map(str::to_owned),
        exit_code: Some(0),
        output: String::new(),
        duration_ms: Some(12),
        timestamp: Some("2026-12-25T00:00:00Z".to_owned()),
        structured: true,
    }
}

/// 直接构造 JointEvent（绕过 compose/repo_state——cap/query 压力测试用；
/// compose 每事件 3 次 git shell-out，10k 事件合成测试不可行）。
fn joint_event(pane: &str, command: &str) -> JointEvent {
    JointEvent {
        block: block(pane, command, None),
        repo: RepoState {
            branch: "main".to_owned(),
            head: "0".repeat(40),
            dirty: Vec::new(),
        },
        dirty_under_cwd: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// compose：block × repo × dirty_under_cwd
// ---------------------------------------------------------------------------

#[test]
fn compose_joins_block_with_repo_state_and_dirty_under_cwd() {
    let repo = FixtureRepo::new("compose");
    repo.write("src/lib.rs", "fn lib_fn() {}\n");
    repo.commit("seed");
    // dirty：根文件 + 子目录文件。
    repo.write("root-dirty.rs", "fn d1() {}\n");
    repo.write("src/deep-dirty.rs", "fn d2() {}\n");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    let cwd = repo.path().to_str().expect("utf8 path").to_owned();
    let evt = compose(
        &block("pane-1", "cargo test", Some(&cwd)),
        &index.repo_state(),
    );

    // block 原样携带。
    assert_eq!(evt.block.pane, "pane-1");
    assert_eq!(evt.block.command, "cargo test");
    // repo_state 现场（branch/head 真实）。
    assert_eq!(evt.repo.branch, "main");
    assert_eq!(evt.repo.head.len(), 40);
    // dirty_under_cwd：cwd = repo 根 → 两个 dirty 文件都在（root 相对路径
    // 解析为绝对后前缀匹配）。
    let mut names: Vec<String> = evt
        .dirty_under_cwd
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            repo.path()
                .join("root-dirty.rs")
                .to_string_lossy()
                .into_owned(),
            repo.path()
                .join("src/deep-dirty.rs")
                .to_string_lossy()
                .into_owned()
        ],
        "dirty 文件应解析为绝对路径并全部位于 cwd 下"
    );
}

#[test]
fn compose_filters_dirty_to_block_cwd_prefix() {
    let repo = FixtureRepo::new("prefix");
    repo.write("top.rs", "fn t() {}\n");
    repo.commit("seed");
    // dirty 仅在子目录。
    repo.write("sub/a-dirty.rs", "fn a() {}\n");
    repo.write("other/b-dirty.rs", "fn b() {}\n");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    // block cwd = sub/ → 仅 sub 下的 dirty。
    let sub = repo.path().join("sub");
    let evt = compose(
        &block("p", "ls", Some(sub.to_str().expect("utf8"))),
        &index.repo_state(),
    );
    let names: Vec<String> = evt
        .dirty_under_cwd
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "仅 cwd 前缀下的 dirty：{names:?}");
    assert!(names[0].contains("a-dirty.rs"), "{names:?}");

    // block cwd = None → 空（无法归属，诚实）。
    let evt2 = compose(&block("p", "ls", None), &index.repo_state());
    assert!(
        evt2.dirty_under_cwd.is_empty(),
        "cwd = None → 空 dirty_under_cwd"
    );
}

// ---------------------------------------------------------------------------
// JointStore：cap 诚实丢弃 + query
// ---------------------------------------------------------------------------

#[test]
fn joint_store_caps_at_10k_with_honest_drop_marking() {
    let mut store = JointStore::new();

    // cap = 10_000（brief 钉扎）：推 10_001 → 最旧淘汰、dropped = 1。
    // 用 joint_event 直接构造（compose 每事件 3 次 git shell-out，10k 事件
    // 合成测试不可行；cap/query 逻辑与 repo_state 无关——隔离钉扎）。
    for i in 0..10_001u32 {
        store.push(joint_event("p", &format!("cmd-{i}")));
    }
    assert_eq!(store.dropped(), 1, "诚实丢弃标记：恰 1 条被淘汰");
    assert_eq!(
        store.query(None, None).len(),
        10_000,
        "cap 10_000（保留最新）"
    );
    // 最旧（cmd-0）已淘汰；最新（cmd-10000）保留。
    let events = store.query(None, None);
    assert_eq!(events.last().unwrap().block.command, "cmd-10000");
    assert!(
        !events.iter().any(|e| e.block.command == "cmd-0"),
        "最旧事件应被淘汰"
    );
}

#[test]
fn joint_store_query_filters_by_pane_and_since() {
    let mut store = JointStore::new();
    let repo = FixtureRepo::new("query");
    repo.write("a.rs", "fn a() {}\n");
    repo.commit("seed");
    let index = RepoIndex::open(repo.path()).expect("open");
    let cwd = repo.path().to_str().expect("utf8").to_owned();

    store.push(compose(
        &block("pane-a", "one", Some(&cwd)),
        &index.repo_state(),
    ));
    tokio_time_sleep(5);
    let mark = SystemTime::now();
    tokio_time_sleep(5);
    store.push(compose(
        &block("pane-b", "two", Some(&cwd)),
        &index.repo_state(),
    ));
    store.push(compose(
        &block("pane-a", "three", Some(&cwd)),
        &index.repo_state(),
    ));

    // pane 过滤。
    let a = store.query(Some("pane-a"), None);
    assert_eq!(a.len(), 2, "pane-a 事件数：{}", a.len());
    assert!(a.iter().all(|e| e.block.pane == "pane-a"));
    let b = store.query(Some("pane-b"), None);
    assert_eq!(b.len(), 1);
    assert_eq!(b[0].block.command, "two");

    // since 过滤（摄入时刻 ≥ mark）：pane-b 的 "two" 与 pane-a 的 "three"。
    let recent = store.query(None, Some(mark));
    assert_eq!(recent.len(), 2, "mark 之后的事件：{}", recent.len());
    assert!(recent.iter().all(|e| e.block.command != "one"));

    // 组合：pane + since。
    let combo = store.query(Some("pane-a"), Some(mark));
    assert_eq!(combo.len(), 1);
    assert_eq!(combo[0].block.command, "three");
}

fn tokio_time_sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}
