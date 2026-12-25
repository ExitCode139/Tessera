//! daemon workspace 接线集成测试（T3 Step 5）：`--workspace` → RepoIndex +
//! JointStore + collector 喂联合事件的全链路（R7 集成层）。
//!
//! 钉扎内容（brief Step 5 + 验收）：
//! - `spawn_hosting` 带 `--workspace`（fixture git 仓库）→ 后台 full_scan →
//!   IPC `IndexStatus` / `IndexQuery`（符号）/ `RepoState` 真实命中；
//! - 无 `--workspace` → 索引请求结构化错误 "workspace not configured"
//!   （诚实报告——端到端路径，protocol 层 index_tools.rs 已钉扎 dispatch，
//!   此处钉扎 daemon 接线默认 None）；
//! - collector 喂联合事件：bus `Output`（OSC 133 流，prompt cwd 在 workspace
//!   下）→ compose → JointStore（repo 现场状态融合）；cwd 不在 workspace 下
//!   / 退化块（cwd=None）→ 不入 store（诚实：不猜）；
//! - 非 git 目录 `--workspace` → fail-fast（DaemonError::Workspace，不占端点）。
//!
//! hermetic：唯一 socket/管道路径（per-nonce 专属子目录——EPERM 红线）+
//! 临时审计文件 + fixture 仓库 Drop 清理 + abort 确定性拆除。测试 1/3 用真实
//! PtyBackend（daemon_wiring 同模式）；测试 2 手动接线（bus + collector +
//! store，无后端——确定性，输出由测试合成）。
//!
//! fix round（Important 3）：`chunked_scan_and_collector_ingest_concurrently_
//! without_loss`——后台分块扫描线程 × collector paced 摄入并发（无永久丢失；
//! 钉扎范围与确定性停滞检测不可行的理由见该测试文档）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use clap::Parser;
use context::index::RepoIndex;
use context::joint::JointStore;
use protocol::ipc::{
    IndexHitDto, IndexQueryKind, IndexStatusDto, IpcClient, IpcError, IpcRequest, IpcResponse,
};
use session::SessionEvent;
use session::bus::EventBus;
use tessd::config::{Cli, Config};
use tessd::daemon::{DaemonError, spawn_hosting};
use tessd::scrollback::{JointFeed, ScrollbackStore, spawn_collector};

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 daemon_wiring.rs 同模式）
// ---------------------------------------------------------------------------

struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（bind_unix 0700 加固）+
/// 唯一 socket 文件；Windows = 命名管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t3w-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t3w-{nonce}"))
    }
}

/// hermetic 端点 + 审计的测试配置（`--socket` / `--audit-log` 覆盖）。
fn test_config(socket_path: &Path, audit_path: &Path, workspace: Option<&Path>) -> Config {
    let socket = socket_path.to_str().expect("socket 路径应为 UTF-8");
    let audit = audit_path.to_str().expect("audit 路径应为 UTF-8");
    let mut args: Vec<String> = vec![
        "tessd".to_owned(),
        "--socket".to_owned(),
        socket.to_owned(),
        "--audit-log".to_owned(),
        audit.to_owned(),
        "daemon".to_owned(),
    ];
    if let Some(ws) = workspace {
        args.push("--workspace".to_owned());
        args.push(ws.to_str().expect("workspace 路径应为 UTF-8").to_owned());
    }
    let cli = Cli::try_parse_from(args).expect("测试 CLI 应解析");
    Config::from_cli(&cli)
}

// ---------------------------------------------------------------------------
// fixture git 仓库（与 context/tests/index.rs 同模式）
// ---------------------------------------------------------------------------

/// hermetic（Minor 6）：`gitcfg` = 空全局配置（必须存在——git 对不存在的
/// GIT_CONFIG_GLOBAL 路径 fatal）+ GIT_CONFIG_NOSYSTEM=1。
struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t3w-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t3w-gitcfg-{}.empty", unique_nonce()));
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

// ---------------------------------------------------------------------------
// 测试 1：spawn_hosting 带 --workspace → 后台扫描 → IPC 索引查询真实命中
// ---------------------------------------------------------------------------

/// 轮询等待后台分块 full_scan **完成**（`last_scan` 仅在完成时设置——
/// fix round Important 3：分块扫描中 `files` 可能仍在增长，不能作为完成
/// 判据）。有界 10 s（D17① 校准：fixture 仓库 ≪ 1 s）。
async fn wait_index_status(ipc: &IpcClient, min_files: usize) -> IndexStatusDto {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(IpcResponse::IndexStatusResponse { status }) =
            ipc.request(IpcRequest::IndexStatus).await
            && status.last_scan.is_some()
        {
            return status;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待后台 full_scan 超时（last_scan 已设置；min_files={min_files}）"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn spawn_hosting_with_workspace_serves_index_queries() {
    let repo = FixtureRepo::new("hosting");
    repo.write(
        "src/lib.rs",
        "fn compute_delta(x: i32) -> i32 {\n    x * 2\n}\n\nstruct Ledger {\n    entries: Vec<u32>,\n}\n",
    );
    repo.commit("seed");

    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t3w-audit-{nonce}.jsonl"));
    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().unwrap().to_path_buf());
    }
    let _temp = TempFiles(temp);
    let config = test_config(&socket_path, &audit_path, Some(repo.path()));

    let daemon = spawn_hosting(&config).await.expect("spawn_hosting 应成功");
    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    // 后台 full_scan 完成 → 状态真实（files/symbols/last_scan/root）。
    let status = wait_index_status(&ipc, 1).await;
    assert_eq!(status.files, 1, "src/lib.rs 应入索引：{}", status.files);
    assert!(status.symbols >= 2, "符号总数：{}", status.symbols);
    assert!(status.last_scan.is_some(), "已扫描 → last_scan 有值");
    assert_eq!(
        Path::new(&status.root),
        repo.path(),
        "root 应为 --workspace 路径"
    );

    // 符号查询（大小写不敏感子串）。
    match ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Symbols,
            pattern: "DELTA".to_owned(),
            limit: 10,
        })
        .await
        .expect("IndexQuery")
    {
        IpcResponse::IndexResults {
            hits, truncated, ..
        } => {
            assert!(!truncated, "小结果集 → 不截断");
            assert!(
                hits.iter().any(|h| matches!(
                    h,
                    IndexHitDto::Symbol { symbol, .. } if symbol.name == "compute_delta"
                )),
                "DELTA 应命中 compute_delta：{hits:?}"
            );
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }

    // repo_state 现场（无缓存——Review Focus #4）。
    match ipc.request(IpcRequest::RepoState).await.expect("RepoState") {
        IpcResponse::RepoStateInfo { state } => {
            assert_eq!(state.branch, "main");
            assert_eq!(state.head.len(), 40, "HEAD sha：{}", state.head);
            assert!(state.dirty.is_empty(), "初始干净：{:?}", state.dirty);
        }
        other => panic!("expected RepoStateInfo, got {other:?}"),
    }

    // 确定性拆除（daemon_wiring 同模式）。
    daemon.handle.abort();
    let _ = daemon.handle.await;
    daemon.collector.abort();
    let _ = daemon.collector.await;
}

// ---------------------------------------------------------------------------
// 测试 2：collector 喂联合事件（cwd 前缀过滤 → compose → JointStore）
// ---------------------------------------------------------------------------

/// 轮询等待联合事件数达标（collector 异步摄入）。有界 5 s。
async fn wait_joint_count(joint: &Mutex<JointStore>, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count = joint.lock().unwrap().query(None, None).len();
        if count >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待联合事件超时：expected={expected} count={count}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 真实流形态 OSC 133 块（prompt 装饰 = cwd；与 tests/scrollback.rs
/// OSC_BLOCK 同构——cwd 替换为指定路径）。
fn osc_block_with_cwd(cwd: &str, command: &str) -> Vec<u8> {
    format!(
        "\x1b]133;A\x07{cwd} $ {command}\r\n\x1b]133;B\x07file1\n\x1b]133;C\x07\x1b]133;D;0\x07"
    )
    .into_bytes()
}

#[tokio::test]
async fn collector_feeds_joint_events_only_for_workspace_cwd() {
    let repo = FixtureRepo::new("feed");
    repo.write("main.py", "def helper():\n    return 1\n");
    repo.commit("seed");

    let joint = Arc::new(Mutex::new(JointStore::new()));
    // fix round Important 3：JointFeed 不再持索引锁——repo_state 经 root
    // 锁无关计算（compose 不排队于后台扫描）。
    let feed = JointFeed {
        joint: Arc::clone(&joint),
        root: repo.path().to_path_buf(),
    };
    let bus = EventBus::new(16);
    let store = Arc::new(Mutex::new(ScrollbackStore::new(1024, 4096)));
    let collector = spawn_collector(bus.clone(), Arc::clone(&store), Some(feed));

    let root_str = repo.path().to_str().expect("utf8");

    // cwd 在 workspace 下 → 联合事件（repo 现场状态融合）。
    bus.publish(SessionEvent::Output {
        pane: "pane-1".to_owned(),
        bytes: osc_block_with_cwd(root_str, "ls"),
    })
    .expect("publish");
    wait_joint_count(&joint, 1).await;
    {
        let guard = joint.lock().unwrap();
        let events = guard.query(None, None);
        assert_eq!(events.len(), 1, "恰一个联合事件");
        let evt = events[0];
        assert_eq!(evt.block.command, "ls");
        assert_eq!(evt.block.pane, "pane-1");
        assert_eq!(evt.repo.branch, "main", "repo 现场状态融合");
        assert_eq!(evt.repo.head.len(), 40);
        assert!(
            evt.dirty_under_cwd.is_empty(),
            "干净仓库 → 空：{:?}",
            evt.dirty_under_cwd
        );
    }

    // cwd 在 workspace 外 → 不入 store（诚实：不猜归属）。
    let outside = std::env::temp_dir();
    bus.publish(SessionEvent::Output {
        pane: "pane-1".to_owned(),
        bytes: osc_block_with_cwd(outside.to_str().expect("utf8"), "pwd"),
    })
    .expect("publish");
    // 退化块（无标记流，cwd=None）→ 不入 store。
    bus.publish(SessionEvent::Output {
        pane: "pane-1".to_owned(),
        bytes: b"plain output\nno markers\n".to_vec(),
    })
    .expect("publish");
    // 有界等待：给 collector 摄入窗口（若误入 store 会在此显现）。
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        joint.lock().unwrap().query(None, None).len(),
        1,
        "workspace 外 cwd / 退化块不应产生联合事件"
    );

    // 拆除：bus drop → collector Closed 自退；显式 abort 兜底。
    drop(bus);
    collector.abort();
    let _ = tokio::time::timeout(Duration::from_secs(5), collector).await;
}

// ---------------------------------------------------------------------------
// T3 fix round — Important 3：分块扫描 × collector 摄入并发（无永久丢失）
// ---------------------------------------------------------------------------

/// 分块扫描与 collector 摄入并发：后台线程以 daemon 同款循环（锁 →
/// `scan_next_batch` → 释放锁 → yield）扫描 300 文件仓库，**同时** paced
/// 发布 25 个完成块（bus 容量 4——collector 若停滞即 Lagged 丢失）→
/// 全部事件抵达 JointStore + 扫描以正确总量完成。
///
/// 钉扎范围（诚实边界）：本测试钉扎**并发活性**（分块扫描 + 摄入接线无
/// 死锁/无永久丢失）。确定性"停滞检测"端到端测试不可行——daemon 内部
/// 锁状态不可观察 + 扫描/摄入时长竞态；回归防护 = ① JointFeed 结构上
/// 不持索引锁（repo_state 经 root 锁无关——编译期保证）+ ② context 层
/// 分块语义钉扎（tests/index.rs::chunked_scan_commits_progress_per_batch：
/// 批间进度可见/锁释放窗口）。T8 校准场景注记："大仓库负载下扫描——
/// collector 停滞 / Lagged 率"（见任务报告）。
#[tokio::test]
async fn chunked_scan_and_collector_ingest_concurrently_without_loss() {
    // 300 文件仓库（每文件 1 符号）→ 分块扫描跨多批（batch=4 → 75 批）。
    let repo = FixtureRepo::new("interleave");
    for i in 0..300 {
        repo.write(
            &format!("src/f{i:03}.rs"),
            &format!("fn symbol_{i}() {{}}\n"),
        );
    }
    repo.commit("seed");

    let index = Arc::new(Mutex::new(
        RepoIndex::open(repo.path()).expect("open git repo"),
    ));
    let joint = Arc::new(Mutex::new(JointStore::new()));
    let feed = JointFeed {
        joint: Arc::clone(&joint),
        root: repo.path().to_path_buf(),
    };
    let bus = EventBus::new(4); // 小容量：collector 停滞 → Lagged 丢失（放大回归信号）
    let store = Arc::new(Mutex::new(ScrollbackStore::new(1 << 20, 1 << 20)));
    let collector = spawn_collector(bus.clone(), Arc::clone(&store), Some(feed));

    // 后台分块扫描线程（daemon init_workspace spawn_blocking 循环的测试镜像）。
    let scan_handle = std::thread::spawn(move || {
        loop {
            let progress = {
                let mut guard = index.lock().unwrap_or_else(|e| e.into_inner());
                guard.scan_next_batch(4).expect("scan batch")
            }; // 锁释放（批间窗口——collector/查询可交错）。
            if progress.done {
                return progress.stats;
            }
            std::thread::yield_now();
        }
    });

    // paced 发布：每事件等待抵达（collector 跟上 → bus 不溢出）。
    let root_str = repo.path().to_str().expect("utf8").to_owned();
    for i in 0..25u32 {
        bus.publish(SessionEvent::Output {
            pane: format!("pane-{i}"),
            bytes: osc_block_with_cwd(&root_str, &format!("cmd{i}")),
        })
        .expect("publish");
        wait_joint_count(&joint, i as usize + 1).await;
    }

    // 拆除：bus drop → collector Closed 自退；扫描线程 join。
    drop(bus);
    let _ = tokio::time::timeout(Duration::from_secs(5), collector).await;
    let stats = scan_handle
        .join()
        .expect("扫描线程不应 panic")
        .expect("扫描应完成并产出统计");
    assert_eq!(stats.files, 300, "分块扫描总量（并发摄入下）");
    assert_eq!(stats.symbols, 300);

    // 全部 25 事件抵达（无永久丢失——feed 锁无关，不排队于扫描）。
    let count = joint.lock().unwrap().query(None, None).len();
    assert_eq!(count, 25, "扫描窗口内摄入的事件应全部抵达：{count}");
}

// ---------------------------------------------------------------------------
// 测试 3：无 --workspace → 结构化错误（诚实报告）；非 git → fail-fast
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spawn_hosting_without_workspace_reports_unconfigured() {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t3w-audit-{nonce}.jsonl"));
    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().unwrap().to_path_buf());
    }
    let _temp = TempFiles(temp);
    let config = test_config(&socket_path, &audit_path, None);

    let daemon = spawn_hosting(&config).await.expect("spawn_hosting 应成功");
    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    // 索引请求 → "workspace not configured"（不伪造数据）。
    let err = ipc
        .request(IpcRequest::IndexStatus)
        .await
        .expect_err("未配置 workspace 应返回错误");
    match err {
        IpcError::Remote(msg) => assert!(
            msg.contains("workspace not configured"),
            "错误应说明 workspace 未配置：{msg}"
        ),
        other => panic!("expected Remote error, got {other:?}"),
    }
    // 联合事件请求 → 同源错误。
    let err = ipc
        .request(IpcRequest::JointEvents {
            pane: None,
            since: None,
        })
        .await
        .expect_err("未配置 joint 源应返回错误");
    match err {
        IpcError::Remote(msg) => assert!(
            msg.contains("joint events not configured"),
            "错误应说明 joint 未配置：{msg}"
        ),
        other => panic!("expected Remote error, got {other:?}"),
    }

    daemon.handle.abort();
    let _ = daemon.handle.await;
    daemon.collector.abort();
    let _ = daemon.collector.await;
}

#[tokio::test]
async fn spawn_hosting_with_non_git_workspace_fails_fast() {
    // 非 git 目录 → DaemonError::Workspace（fail-fast，不占端点）。
    let dir = std::env::temp_dir().join(format!("tessera-t3w-nogit-{}", unique_nonce()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t3w-audit-{nonce}.jsonl"));
    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().unwrap().to_path_buf());
    }
    let _temp = TempFiles(temp);
    let config = test_config(&socket_path, &audit_path, Some(&dir));

    let err = spawn_hosting(&config)
        .await
        .expect_err("非 git workspace 应 fail-fast");
    assert!(
        matches!(err, DaemonError::Workspace(_)),
        "应为 Workspace 错误：{err:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
