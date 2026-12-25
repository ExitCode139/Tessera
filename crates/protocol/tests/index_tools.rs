//! 索引 / 联合事件 IPC + MCP 集成测试（T3 Step 4）。
//!
//! 全栈进程内验证：真实 [`IpcServer`]（mock 后端 + 真实审计文件 + **真实
//! `context::index::RepoIndex` 适配器**指向 fixture git 仓库）+ 直接 [`IpcClient`]
//! 请求 + （一项）真实 MCP server 经 duplex 流。
//!
//! 钉扎内容（brief Step 4 + controller rulings）：
//! - `index.files` / `index.symbols` / `index.grep` 经 IPC 返回 fixture 仓库
//!   真实命中（git ls-files ∩ 语言 → tree-sitter 符号）；
//! - `index.repo_state` 现场仓库状态（无缓存，Review Focus #4）；
//! - `index.status` / `index.rebuild`（tess CLI 路径）；
//! - 源未配置（`--workspace` 缺席）→ 结构化错误 "workspace not configured"
//!   （诚实报告，不伪造）——**pin with test**（controller 钉扎）；
//! - 只读臂审计（P4：v2 ToolCall 记录，fail-closed）；
//! - `context.joint_events` 经 JointSource（collector 喂事件的存储侧）→
//!   结构化 events + truncated；
//! - MCP 工具面（`index.symbols`）经真实 server 返回 structured content。
//!
//! 架构注：protocol 生产依赖**不**含 context（线格式 = 本 crate DTO + 源
//! trait；daemon 侧适配器转换）。本测试经 **dev-dependency** context 用真实
//! RepoIndex + 测试局部适配器钉扎 "fixture 仓库经 IPC 查询"（brief 验收）。
//!
//! hermetic：唯一 socket/管道路径（per-nonce 专属子目录——EPERM 红线）+
//! 临时审计文件 + fixture 仓库 Drop 清理 + Harness Drop abort。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use context::CommandBlock;
use context::blocks::rfc3339;
use context::index::{RepoIndex, Symbol, SymbolKind};
use context::joint::{JointStore, compose};
use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{
    CommandBlockDto, IndexHitDto, IndexQueryKind, IndexSource, IndexStatusDto, IpcClient,
    IpcRequest, IpcResponse, IpcServer, JointEventDto, JointSource, RepoStateDto, ScanStatsDto,
    ServeOptions, SymbolDto, SymbolKindDto, ToolGroup, ToolPolicy,
};
use protocol::mcp::run_mcp_server_on;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端（与 mcp_tools.rs 同模式）
// ---------------------------------------------------------------------------

struct MockBackend;

impl SessionBackend for MockBackend {
    fn list_panes(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<PaneId>> + Send + '_>> {
        Box::pin(std::future::ready(vec!["pane-1".into()]))
    }
    fn send_input(
        &self,
        _pane: &PaneId,
        _text: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

// ---------------------------------------------------------------------------
// fixture git 仓库（与 context/tests/index.rs 同模式；每提交传 -c 身份）
// ---------------------------------------------------------------------------

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// hermetic（Minor 6）：`gitcfg` = 空全局配置（必须存在——git 对不存在的
/// GIT_CONFIG_GLOBAL 路径 fatal）+ GIT_CONFIG_NOSYSTEM=1 → 宿主配置无法
/// 改变 fixture 行为；跨平台（Windows + WSL）。
struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t3i-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t3i-gitcfg-{}.empty", unique_nonce()));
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
// 测试局部源适配器（context 类型 → protocol DTO；daemon 侧适配器的测试镜像）
// ---------------------------------------------------------------------------

/// RepoIndex 适配器：实现 [`IndexSource`]（真实索引经 IPC 可达）。
struct RepoIndexSource {
    index: Mutex<RepoIndex>,
}

impl RepoIndexSource {
    fn new(index: RepoIndex) -> Self {
        Self {
            index: Mutex::new(index),
        }
    }
}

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

fn repo_state_dto(s: context::index::RepoState) -> RepoStateDto {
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

impl IndexSource for RepoIndexSource {
    fn query_symbols(&self, q: &str, limit: usize) -> Vec<(String, SymbolDto)> {
        self.index
            .lock()
            .unwrap()
            .query_symbols(q)
            .into_iter()
            .take(limit)
            .map(|h| (h.path.to_string_lossy().into_owned(), symbol_dto(h.symbol)))
            .collect()
    }
    fn query_files(&self, glob: &str, limit: usize) -> Vec<String> {
        self.index
            .lock()
            .unwrap()
            .query_files(glob)
            .into_iter()
            .take(limit)
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }
    fn grep(&self, q: &str, limit: usize) -> Vec<(String, u32, String)> {
        self.index
            .lock()
            .unwrap()
            .grep(q, limit)
            .into_iter()
            .map(|h| (h.path.to_string_lossy().into_owned(), h.line_no, h.text))
            .collect()
    }
    fn repo_state(&self) -> RepoStateDto {
        repo_state_dto(self.index.lock().unwrap().repo_state())
    }
    fn status(&self) -> IndexStatusDto {
        let (files, symbols, last_scan, root) = self.index.lock().unwrap().status();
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
            .unwrap()
            .full_scan()
            .map_err(|e| e.to_string())?;
        Ok(ScanStatsDto {
            files: stats.files,
            symbols: stats.symbols,
            elapsed_ms: stats.elapsed.as_millis() as u64,
        })
    }
}

/// JointStore 适配器：实现 [`JointSource`]（collector 喂事件的存储侧）。
struct JointStoreSource {
    store: Mutex<JointStore>,
}

fn joint_event_dto(e: &context::joint::JointEvent) -> JointEventDto {
    JointEventDto {
        block: CommandBlockDto {
            pane: e.block.pane.clone(),
            command: e.block.command.clone(),
            cwd: e.block.cwd.clone(),
            exit_code: e.block.exit_code,
            output: e.block.output.clone(),
            duration_ms: e.block.duration_ms,
            timestamp: e.block.timestamp.clone(),
            structured: e.block.structured,
        },
        repo: repo_state_dto(e.repo.clone()),
        dirty_under_cwd: e
            .dirty_under_cwd
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    }
}

impl JointSource for JointStoreSource {
    fn query(&self, pane: Option<&str>, since_ms: Option<u64>) -> Vec<JointEventDto> {
        let since = since_ms.map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
        self.store
            .lock()
            .unwrap()
            .query(pane, since)
            .into_iter()
            .map(joint_event_dto)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// harness：IpcServer（index/joint 源可注入）+ 直接 IpcClient
// ---------------------------------------------------------------------------

struct Harness {
    ipc: IpcClient,
    audit_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

struct TempFiles(Vec<PathBuf>);
impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t3i-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t3i-{nonce}"))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
    }
}

/// 搭建 IpcServer（mock 后端 + 审计；index/joint 源可注入）。
async fn setup(
    index: Option<Arc<dyn IndexSource>>,
    joint: Option<Arc<dyn JointSource>>,
) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t3i-audit-{nonce}.jsonl"));

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
        .serve(
            Box::new(MockBackend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                // T5：注入门单一来源（ToolPolicy）；上下文源不接线。
                tool_policy: ToolPolicy::new(false),
                agent: TEST_AGENT.to_owned(),
                scrollback: None,
                index,
                joint,
                agents: None,
                context: None,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Harness {
        ipc,
        audit_path,
        _server: server_handle,
        _temp: TempFiles(temp),
    }
}

fn audit_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("审计行必须是 JSON"))
        .collect()
}

/// 构造 fixture 仓库 + 已扫描索引的源对（多数测试共用）。
fn fixture_with_index(tag: &str) -> (FixtureRepo, Arc<RepoIndexSource>) {
    let repo = FixtureRepo::new(tag);
    repo.write(
        "src/lib.rs",
        "fn compute_delta(x: i32) -> i32 {\n    x * 2\n}\n\nstruct Ledger {\n    entries: Vec<u32>,\n}\n\nconst MAX_ENTRIES: u32 = 1024;\n// NEEDLE marker line\n",
    );
    repo.write(
        "scripts/tool.js",
        "function runTool(args) {\n  return args;\n}\n\nclass ToolRunner {}\n",
    );
    repo.commit("seed");
    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    index.full_scan().expect("full_scan");
    (repo, Arc::new(RepoIndexSource::new(index)))
}

// ---------------------------------------------------------------------------
// index.files / index.symbols / index.grep 经 IPC（真实 fixture 仓库）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_files_query_returns_real_paths() {
    let (_repo, source) = fixture_with_index("files");
    let h = setup(Some(source), None).await;

    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Files,
            pattern: "*.rs".to_owned(),
            limit: 100,
        })
        .await
        .expect("index.files 应成功");

    match resp {
        IpcResponse::IndexResults {
            kind,
            hits,
            truncated,
        } => {
            assert_eq!(kind, IndexQueryKind::Files);
            assert!(!truncated, "小结果集 → 不截断");
            let paths: Vec<&str> = hits
                .iter()
                .map(|h| match h {
                    IndexHitDto::File { path } => path.as_str(),
                    other => panic!("expected File hit, got {other:?}"),
                })
                .collect();
            assert!(paths.contains(&"src/lib.rs"), "应含 src/lib.rs：{paths:?}");
            // .js 不匹配 *.rs。
            assert!(
                !paths.iter().any(|p| p.ends_with(".js")),
                "*.rs 不应含 .js：{paths:?}"
            );
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }
}

#[tokio::test]
async fn index_symbols_query_returns_real_symbols() {
    let (_repo, source) = fixture_with_index("symbols");
    let h = setup(Some(source), None).await;

    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Symbols,
            pattern: "delta".to_owned(),
            limit: 100,
        })
        .await
        .expect("index.symbols 应成功");

    match resp {
        IpcResponse::IndexResults {
            kind,
            hits,
            truncated,
        } => {
            assert_eq!(kind, IndexQueryKind::Symbols);
            assert!(!truncated, "小结果集 → 不截断");
            assert!(!hits.is_empty(), "delta 应命中 compute_delta");
            let hit = &hits[0];
            match hit {
                IndexHitDto::Symbol { path, symbol } => {
                    assert_eq!(symbol.name, "compute_delta");
                    assert_eq!(symbol.kind, SymbolKindDto::Function);
                    assert_eq!(symbol.start_line, 0);
                    assert!(path.ends_with("lib.rs"), "path：{path}");
                }
                other => panic!("expected Symbol hit, got {other:?}"),
            }
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }

    // 大小写不敏感子串：LEDGER 命中 Ledger（struct）。
    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Symbols,
            pattern: "LEDGER".to_owned(),
            limit: 100,
        })
        .await
        .expect("symbols 大小写不敏感");
    match resp {
        IpcResponse::IndexResults { hits, .. } => {
            assert!(
                hits.iter().any(
                    |h| matches!(h, IndexHitDto::Symbol { symbol, .. } if symbol.name == "Ledger")
                ),
                "LEDGER 应命中 Ledger：{hits:?}"
            );
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }
}

#[tokio::test]
async fn index_grep_query_returns_line_hits() {
    let (_repo, source) = fixture_with_index("grep");
    let h = setup(Some(source), None).await;

    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Grep,
            pattern: "NEEDLE".to_owned(),
            limit: 100,
        })
        .await
        .expect("index.grep 应成功");

    match resp {
        IpcResponse::IndexResults {
            kind,
            hits,
            truncated,
        } => {
            assert_eq!(kind, IndexQueryKind::Grep);
            assert!(!truncated, "小结果集 → 不截断");
            assert_eq!(hits.len(), 1, "NEEDLE 恰一处：{hits:?}");
            match &hits[0] {
                IndexHitDto::Line {
                    path,
                    line_no,
                    text,
                } => {
                    assert!(path.ends_with("lib.rs"));
                    assert_eq!(*line_no, 10, "NEEDLE 在第 10 行（1-based）：{line_no}");
                    assert!(text.contains("NEEDLE"));
                }
                other => panic!("expected Line hit, got {other:?}"),
            }
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }

    // limit 生效。
    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Grep,
            pattern: "fn".to_owned(),
            limit: 1,
        })
        .await
        .expect("grep limit");
    match resp {
        IpcResponse::IndexResults { hits, .. } => {
            assert_eq!(hits.len(), 1, "limit=1 → 1 命中");
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// T3 fix round — Important 2：IndexResults 行预算封顶（fit_index_results）
// ---------------------------------------------------------------------------

/// 单条 >1MiB 压缩行（minified bundle，limit=1）→ 该命中超行预算 →
/// **空集 + truncated=true**；响应仍为合法 JSON（客户端 `take` 限界读取
/// 不产生协议错误——`request` 成功往返本身即证明；fix 前此路径 = 超限
/// 响应被客户端截断为残缺 JSON → IpcError::Protocol）。
#[tokio::test]
async fn index_grep_minified_line_truncates_honestly() {
    let repo = FixtureRepo::new("minified");
    // 1.1 MiB 单行（> MAX_LINE_BYTES = 1 MiB）+ NEEDLE 标记。
    let minified = format!("// NEEDLE {}\n", "x".repeat(1_100_000));
    repo.write("bundle.js", &minified);
    repo.commit("seed");
    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    index.full_scan().expect("full_scan");
    let source = Arc::new(RepoIndexSource::new(index));
    let h = setup(Some(source), None).await;

    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Grep,
            pattern: "NEEDLE".to_owned(),
            limit: 1,
        })
        .await
        .expect("minified-line grep 不应产生协议错误（fit 封顶保证）");
    match resp {
        IpcResponse::IndexResults {
            hits, truncated, ..
        } => {
            assert!(truncated, "单命中超预算 → 诚实 truncated=true");
            assert!(
                hits.is_empty(),
                "超预算命中应丢弃（空集）：{} 条",
                hits.len()
            );
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }
}

/// 大结果集（200 × ~8 KiB NEEDLE 行 ≈ 1.6 MiB > 预算）→ **自首个命中起
/// 保留至预算**（FIRST-to-budget——索引命中无时间序，确定性选择；与查询
/// 序语义一致）+ truncated=true；保留前缀仍为合法 JSON。
#[tokio::test]
async fn index_grep_large_result_set_drops_to_budget_with_truncated() {
    let repo = FixtureRepo::new("biggrep");
    let line = format!("// NEEDLE {}\n", "a".repeat(8_000));
    repo.write("big.rs", &line.repeat(200));
    repo.commit("seed");
    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    index.full_scan().expect("full_scan");
    let source = Arc::new(RepoIndexSource::new(index));
    let h = setup(Some(source), None).await;

    // limit=1000（>> 200 命中）：grep 全量返回 → fit 封顶裁剪。
    let resp = h
        .ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Grep,
            pattern: "NEEDLE".to_owned(),
            limit: 1000,
        })
        .await
        .expect("大结果集不应产生协议错误");
    match resp {
        IpcResponse::IndexResults {
            hits, truncated, ..
        } => {
            assert!(truncated, "超预算 → truncated=true");
            assert!(
                !hits.is_empty() && hits.len() < 200,
                "应保留预算内前缀（0 < n < 200）：{}",
                hits.len()
            );
            // FIRST-to-budget：保留的是**前部**命中（行号升序前缀）。
            match &hits[0] {
                IndexHitDto::Line { line_no, .. } => {
                    assert_eq!(*line_no, 1, "首命中应为第 1 行（前缀保留）：{line_no}");
                }
                other => panic!("expected Line hit, got {other:?}"),
            }
            let line_nos: Vec<u32> = hits
                .iter()
                .filter_map(|h| match h {
                    IndexHitDto::Line { line_no, .. } => Some(*line_no),
                    _ => None,
                })
                .collect();
            assert!(
                line_nos.windows(2).all(|w| w[0] < w[1]),
                "保留命中应为连续前缀（行号升序）"
            );
        }
        other => panic!("expected IndexResults, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// index.repo_state（现场，无缓存——Review Focus #4）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_repo_state_reflects_live_drift() {
    let repo = FixtureRepo::new("drift");
    repo.write("tracked.rs", "fn stable() {}\n");
    repo.commit("initial");
    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");
    let source = Arc::new(RepoIndexSource::new(index));
    let h = setup(Some(source), None).await;

    // 初始：干净、main、40 位 sha。
    let IpcResponse::RepoStateInfo { state } = h
        .ipc
        .request(IpcRequest::RepoState)
        .await
        .expect("repo_state")
    else {
        panic!("expected RepoStateInfo");
    };
    assert_eq!(state.branch, "main");
    assert_eq!(state.head.len(), 40);
    assert!(state.dirty.is_empty(), "初始干净：{:?}", state.dirty);

    // dirty 一个文件 → 反映（无缓存）。
    repo.write("tracked.rs", "fn stable() {}\nfn dirty() {}\n");
    let IpcResponse::RepoStateInfo { state } = h
        .ipc
        .request(IpcRequest::RepoState)
        .await
        .expect("repo_state dirty")
    else {
        panic!("expected RepoStateInfo");
    };
    assert!(
        state.dirty.iter().any(|p| p.contains("tracked.rs")),
        "dirty 应反映：{:?}",
        state.dirty
    );
}

// ---------------------------------------------------------------------------
// index.status / index.rebuild（tess CLI 路径）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_status_and_rebuild() {
    let (_repo, source) = fixture_with_index("status");
    let h = setup(Some(source), None).await;

    match h
        .ipc
        .request(IpcRequest::IndexStatus)
        .await
        .expect("index.status")
    {
        IpcResponse::IndexStatusResponse { status } => {
            assert_eq!(status.files, 2, "lib.rs + tool.js：{}", status.files);
            assert!(status.symbols >= 4, "符号总数：{}", status.symbols);
            assert!(status.last_scan.is_some(), "已扫描 → last_scan 有值");
            assert!(!status.root.is_empty(), "root 非空");
            assert!(
                !status.root.ends_with("lib.rs"),
                "root 是目录而非文件：{}",
                status.root
            );
        }
        other => panic!("expected IndexStatusResponse, got {other:?}"),
    }

    match h
        .ipc
        .request(IpcRequest::IndexRebuild)
        .await
        .expect("index.rebuild")
    {
        IpcResponse::IndexRebuildResponse { stats } => {
            assert_eq!(stats.files, 2);
            assert!(stats.symbols >= 4);
        }
        other => panic!("expected IndexRebuildResponse, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 源未配置 → "workspace not configured"（controller 钉扎：pin with test）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_tools_without_workspace_return_honest_error() {
    // index=None（未配置 --workspace）→ 索引请求结构化错误。
    let h = setup(None, None).await;
    for req in [
        IpcRequest::IndexQuery {
            kind: IndexQueryKind::Files,
            pattern: "*".to_owned(),
            limit: 10,
        },
        IpcRequest::RepoState,
        IpcRequest::IndexStatus,
        IpcRequest::IndexRebuild,
    ] {
        let err = h.ipc.request(req).await.expect_err("未配置源应返回错误");
        match err {
            protocol::ipc::IpcError::Remote(msg) => assert!(
                msg.contains("workspace not configured"),
                "错误应说明 workspace 未配置：{msg}"
            ),
            other => panic!("应为 Remote 错误：{other:?}"),
        }
    }

    // joint=None → joint events 结构化错误。
    let err = h
        .ipc
        .request(IpcRequest::JointEvents {
            pane: None,
            since: None,
        })
        .await
        .expect_err("未配置 joint 源应返回错误");
    match err {
        protocol::ipc::IpcError::Remote(msg) => assert!(
            msg.contains("joint events not configured"),
            "错误应说明 joint 未配置：{msg}"
        ),
        other => panic!("应为 Remote 错误：{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 只读臂审计（P4：v2 ToolCall 记录）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_query_is_audited_as_tool_call() {
    let (_repo, source) = fixture_with_index("audit");
    let h = setup(Some(source), None).await;

    h.ipc
        .request(IpcRequest::IndexQuery {
            kind: IndexQueryKind::Symbols,
            pattern: "delta".to_owned(),
            limit: 10,
        })
        .await
        .expect("query");

    let lines = audit_lines(&h.audit_path);
    let entries: Vec<&Value> = lines
        .iter()
        .filter(|v| v.get("kind").and_then(Value::as_str) == Some("tool_call"))
        .collect();
    assert_eq!(entries.len(), 1, "应恰写一条工具调用审计");
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("index.symbols")
    );
    assert_eq!(entries[0]["agent_id"], json!(TEST_AGENT));
    // 内容边界：审计 args 摘要含 pattern，绝不含命中内容。
    let args = entries[0]["payload"]["tool_call"]["args"]
        .as_str()
        .expect("args");
    assert!(args.contains("delta"), "args 应含 pattern：{args}");
}

// ---------------------------------------------------------------------------
// context.joint_events 经 JointSource（collector 喂事件的存储侧）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn joint_events_query_returns_composed_events() {
    let repo = FixtureRepo::new("joint");
    repo.write("src/lib.rs", "fn lib_fn() {}\n");
    repo.commit("seed");
    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    // collector 侧：compose 一个事件推入 store（cwd 在 workspace 下）。
    let cwd = repo.path().to_str().expect("utf8").to_owned();
    let block = CommandBlock {
        pane: "pane-1".to_owned(),
        command: "cargo test".to_owned(),
        cwd: Some(cwd.clone()),
        exit_code: Some(0),
        output: String::new(),
        duration_ms: Some(12),
        timestamp: Some("2026-12-25T00:00:00Z".to_owned()),
        structured: true,
    };
    let mut store = JointStore::new();
    store.push(compose(&block, &index.repo_state()));
    let source = Arc::new(JointStoreSource {
        store: Mutex::new(store),
    });
    let h = setup(None, Some(source)).await;

    let resp = h
        .ipc
        .request(IpcRequest::JointEvents {
            pane: None,
            since: None,
        })
        .await
        .expect("joint_events");
    match resp {
        IpcResponse::JointEventsResponse { events, truncated } => {
            assert!(!truncated, "单事件 → 不截断");
            assert_eq!(events.len(), 1);
            let evt = &events[0];
            assert_eq!(evt.block.command, "cargo test");
            assert_eq!(evt.block.pane, "pane-1");
            assert_eq!(evt.repo.branch, "main");
            assert_eq!(evt.repo.head.len(), 40);
        }
        other => panic!("expected JointEventsResponse, got {other:?}"),
    }

    // pane 过滤。
    let resp = h
        .ipc
        .request(IpcRequest::JointEvents {
            pane: Some("pane-x".to_owned()),
            since: None,
        })
        .await
        .expect("joint_events pane filter");
    match resp {
        IpcResponse::JointEventsResponse { events, .. } => {
            assert!(events.is_empty(), "pane-x 无事件：{events:?}");
        }
        other => panic!("expected JointEventsResponse, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// MCP 工具面：index.symbols 经真实 server 返回 structured content
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_index_symbols_tool_returns_structured_symbols() {
    let (_repo, source) = fixture_with_index("mcp");
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t3i-mcp-audit-{nonce}.jsonl"));

    let server = IpcServer::bind(&socket_path).expect("bind");
    let server_handle = server
        .serve(
            Box::new(MockBackend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                // T5（R21）：index.* 移入 opt-in——本测试钉扎 Index 组启用后
                // index.symbols 经 MCP 可达（门控双向之一）。
                tool_policy: ToolPolicy::new(false).with_group(ToolGroup::Index),
                agent: TEST_AGENT.to_owned(),
                scrollback: None,
                index: Some(source),
                joint: None,
                agents: None,
                context: None,
            },
        )
        .expect("serve");
    let ipc = IpcClient::connect(&socket_path).await.expect("connect");

    let (server_transport, client_transport) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_transport);
    let mcp_handle = tokio::spawn(run_mcp_server_on(ipc.clone(), reader, writer));
    let client: RunningService<RoleClient, ()> = ().serve(client_transport).await.expect("client");

    let result = client
        .call_tool(
            CallToolRequestParams::new("index.symbols")
                .with_arguments(serde_json::from_value(json!({ "pattern": "delta" })).unwrap()),
        )
        .await
        .expect("tools/call");

    assert_ne!(
        result.is_error,
        Some(true),
        "index.symbols 经 MCP 应成功（is_error={:?}）",
        result.is_error
    );
    let structured = result.structured_content.expect("structured content");
    let symbols = structured
        .get("symbols")
        .and_then(Value::as_array)
        .expect("symbols");
    assert!(!symbols.is_empty(), "delta 应命中：{symbols:?}");
    assert_eq!(symbols[0]["name"], json!("compute_delta"));
    assert_eq!(symbols[0]["kind"], json!("function"));

    // 清理：abort + 删文件。
    mcp_handle.abort();
    server_handle.abort();
    let _ = std::fs::remove_file(&audit_path);
    if cfg!(unix) {
        let _ = std::fs::remove_file(&socket_path);
        if let Some(dir) = socket_path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}
