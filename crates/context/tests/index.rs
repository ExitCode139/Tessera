//! 代码库索引集成测试（T3 Step 1 RED → Step 2 GREEN）。
//!
//! fixture = 临时 git 仓库（`git init -b main` + 提交；每提交传
//! `-c user.name=test -c user.email=test@test`——不依赖全局 git 配置；
//! controller 钉扎）。清理 = Drop remove_dir_all。
//!
//! 钉扎内容（brief Step 1 + controller rulings）：
//! - 符号提取已知向量：5 语言 × ≥2 符号（kind/名称/行号）；
//! - `incremental`：mtime+size diff（add/modify/delete）；
//! - `repo_state` 漂移诚实（Review Focus #4）：dirty → commit 清 → 切分支；
//! - query_symbols（大小写不敏感子串）/ query_files（glob）/ grep（行命中+limit）；
//! - 非 git 目录 → 诚实 Err（不 panic）；
//! - 未跟踪文件不入索引（git ls-files 语义，D9）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use context::index::{RepoIndex, SymbolKind};

// ---------------------------------------------------------------------------
// fixture：临时 git 仓库（唯一命名 + Drop 清理）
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

/// fixture git 仓库（Drop 清理）。`git init -b main`（分支确定性）。
///
/// hermetic（Minor 6）：`gitcfg` = 空全局配置文件（**必须存在**——git 对
/// 不存在的 `GIT_CONFIG_GLOBAL` 路径直接 fatal，实测钉扎）+ `GIT_CONFIG_NOSYSTEM=1`
/// → 宿主全局/系统配置（aliases、core.excludesFile、init.templatedir、
/// core.hooksPath 等）无法改变 fixture 行为；跨平台（Windows + WSL）。
struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t3-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t3-gitcfg-{}.empty", unique_nonce()));
        std::fs::write(&gitcfg, []).expect("write empty git config");
        run_git(&dir, &gitcfg, &["init", "-b", "main"]);
        Self { dir, gitcfg }
    }

    /// 写文件（相对 repo 根；父目录自动创建）。
    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, content).expect("write fixture file");
        path
    }

    /// 写**原始字节**（二进制垃圾 fixture——Minor 1 畸形输入测试）。
    fn write_raw(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, bytes).expect("write fixture file");
        path
    }

    /// `git add -A` + commit（每提交传 -c 身份——空全局配置下仍显式）。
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

    /// 新分支 + 切换。
    fn branch(&self, name: &str) {
        run_git(&self.dir, &self.gitcfg, &["checkout", "-b", name]);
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

fn run_git(dir: &Path, gitcfg: &Path, args: &[&str]) -> std::process::Output {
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
    out
}

/// 符号名集合（按 path 汇总）。
fn symbol_names(index: &RepoIndex) -> Vec<(String, String, SymbolKind)> {
    let mut out = Vec::new();
    for hit in index.query_symbols("") {
        out.push((
            hit.path.to_string_lossy().into_owned(),
            hit.symbol.name.clone(),
            hit.symbol.kind,
        ));
    }
    out.sort();
    out
}

fn has_symbol(index: &RepoIndex, name: &str, kind: SymbolKind) -> bool {
    index
        .query_symbols(name)
        .iter()
        .any(|h| h.symbol.name == name && h.symbol.kind == kind)
}

// ---------------------------------------------------------------------------
// 符号提取：5 语言 × ≥2 已知符号（brief Step 1 钉扎）
// ---------------------------------------------------------------------------

#[test]
fn extracts_known_symbols_from_rust_file() {
    let repo = FixtureRepo::new("rs");
    repo.write(
        "src/lib.rs",
        "fn compute_delta(x: i32) -> i32 {\n    x * 2\n}\n\nstruct Ledger {\n    entries: Vec<u32>,\n}\n\nenum Mode { Fast, Slow }\n\ntrait Sink {}\n\nimpl Ledger {}\n\nconst MAX_ENTRIES: u32 = 1024;\n",
    );
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    let stats = index.full_scan().expect("full_scan");
    assert_eq!(stats.files, 1, "ls-files ∩ 语言扩展名 → 1 个 .rs 文件");
    assert!(stats.symbols >= 6, "符号总数 ≥ 6：{}", stats.symbols);

    assert!(has_symbol(&index, "compute_delta", SymbolKind::Function));
    assert!(has_symbol(&index, "Ledger", SymbolKind::Struct));
    assert!(has_symbol(&index, "Mode", SymbolKind::Enum));
    assert!(has_symbol(&index, "Sink", SymbolKind::Trait));
    assert!(has_symbol(&index, "MAX_ENTRIES", SymbolKind::Const));
    // impl 无名（type 字段）——kind 存在即计入（名称 = 被 impl 类型）。
    assert!(
        index
            .query_symbols("Ledger")
            .iter()
            .any(|h| h.symbol.kind == SymbolKind::Impl),
        "impl Ledger 应产出 Impl 符号"
    );
}

#[test]
fn extracts_known_symbols_from_typescript_file() {
    let repo = FixtureRepo::new("ts");
    repo.write(
        "src/app.ts",
        "function loadConfig(path: string): Config {\n  return {} as Config;\n}\n\nclass Server {\n  port = 8080;\n}\n\nconst DEFAULT_PORT = 80;\n\nenum Direction { Up, Down }\n\ninterface Point { x: number; y: number; }\n",
    );
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    assert!(has_symbol(&index, "loadConfig", SymbolKind::Function));
    assert!(has_symbol(&index, "Server", SymbolKind::Class));
    assert!(has_symbol(&index, "DEFAULT_PORT", SymbolKind::Const));
    assert!(has_symbol(&index, "Direction", SymbolKind::Enum));
    // interface → Trait（最接近的 kind；映射表文档钉扎）。
    assert!(has_symbol(&index, "Point", SymbolKind::Trait));
}

#[test]
fn extracts_known_symbols_from_javascript_file() {
    let repo = FixtureRepo::new("js");
    repo.write(
        "scripts/tool.js",
        "function runTool(args) {\n  return args;\n}\n\nclass ToolRunner {\n  start() {}\n}\n\nconst TOOL_VERSION = \"1.0\";\n",
    );
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    assert!(has_symbol(&index, "runTool", SymbolKind::Function));
    assert!(has_symbol(&index, "ToolRunner", SymbolKind::Class));
    assert!(has_symbol(&index, "TOOL_VERSION", SymbolKind::Const));
}

#[test]
fn extracts_known_symbols_from_python_file() {
    let repo = FixtureRepo::new("py");
    repo.write(
        "pkg/main.py",
        "def fetch_rows(table: str):\n    return []\n\nclass Pipeline:\n    def run(self):\n        pass\n\nBATCH_SIZE = 64\n",
    );
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    assert!(has_symbol(&index, "fetch_rows", SymbolKind::Function));
    assert!(has_symbol(&index, "Pipeline", SymbolKind::Class));
    // 模块级常量 → Const（函数内局部赋值不提取——walk 文档钉扎）。
    assert!(has_symbol(&index, "BATCH_SIZE", SymbolKind::Const));
    // 方法（class 内 def）→ Function。
    assert!(has_symbol(&index, "run", SymbolKind::Function));
}

#[test]
fn extracts_known_symbols_from_bash_file() {
    let repo = FixtureRepo::new("sh");
    repo.write(
        "scripts/build.sh",
        "#!/usr/bin/env bash\n\nfunction build_all() {\n  echo building;\n}\n\ncompile_unit() {\n  echo compiling;\n}\n",
    );
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    assert!(has_symbol(&index, "build_all", SymbolKind::Function));
    assert!(has_symbol(&index, "compile_unit", SymbolKind::Function));
}

// ---------------------------------------------------------------------------
// incremental：mtime+size diff（add/modify/delete）
// ---------------------------------------------------------------------------

#[test]
fn incremental_detects_add_modify_delete() {
    let repo = FixtureRepo::new("incr");
    repo.write("a.rs", "fn alpha() {}\n");
    repo.write("b.rs", "fn beta() {}\n");
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");
    assert!(has_symbol(&index, "alpha", SymbolKind::Function));
    assert!(has_symbol(&index, "beta", SymbolKind::Function));

    // modify：a.rs 改名符号；add：c.rs；delete：b.rs（文件系统删除）。
    repo.write("a.rs", "fn alpha_renamed() {}\n");
    repo.write("c.rs", "fn gamma() {}\n");
    run_git(repo.path(), &repo.gitcfg, &["add", "c.rs"]);
    std::fs::remove_file(repo.path().join("b.rs")).expect("remove b.rs");

    let stats = index.incremental().expect("incremental");
    assert!(has_symbol(&index, "alpha_renamed", SymbolKind::Function));
    assert!(
        !index
            .query_symbols("alpha")
            .iter()
            .any(|h| h.symbol.name == "alpha"),
        "旧符号应随重解析消失"
    );
    assert!(has_symbol(&index, "gamma", SymbolKind::Function));
    assert!(
        !index
            .query_symbols("beta")
            .iter()
            .any(|h| h.symbol.name == "beta"),
        "已删除文件的符号应退出索引"
    );
    assert_eq!(stats.files, 2, "a.rs + c.rs（b.rs 已删）");
    assert!(stats.elapsed.as_millis() < 5_000, "增量应在 D17① 口径内");
}

#[test]
fn incremental_without_changes_keeps_index_intact() {
    let repo = FixtureRepo::new("incr-clean");
    repo.write("a.rs", "fn alpha() {}\nstruct Beta;\n");
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");
    let before = symbol_names(&index);

    let stats = index.incremental().expect("incremental");
    assert_eq!(symbol_names(&index), before, "无变更 → 索引不变");
    assert!(stats.files >= 1);
    assert!(stats.symbols >= 2);
}

// ---------------------------------------------------------------------------
// repo_state 漂移诚实（Review Focus #4 — MANDATORY）
// ---------------------------------------------------------------------------

#[test]
fn repo_state_reflects_dirty_commit_and_branch_switch() {
    let repo = FixtureRepo::new("drift");
    repo.write("tracked.rs", "fn stable() {}\n");
    repo.commit("initial");

    let index = RepoIndex::open(repo.path()).expect("open");

    // 初始：干净、分支 main、head = 提交 sha。
    let state = index.repo_state();
    assert_eq!(state.branch, "main", "初始分支 main");
    assert_eq!(state.head.len(), 40, "head 应为 40 位 sha：{}", state.head);
    assert!(state.dirty.is_empty(), "初始应干净：{:?}", state.dirty);

    // dirty 一个文件 → repo_state 反映。
    repo.write("tracked.rs", "fn stable() {}\nfn dirty_change() {}\n");
    let state = index.repo_state();
    assert!(
        state
            .dirty
            .iter()
            .any(|p| p.to_string_lossy().contains("tracked.rs")),
        "dirty 文件应出现：{:?}",
        state.dirty
    );

    // commit → dirty 清空、head 前进。
    let head_before = state.head.clone();
    repo.commit("dirty change");
    let state2 = index.repo_state();
    assert!(
        state2.dirty.is_empty(),
        "commit 后应干净：{:?}",
        state2.dirty
    );
    assert_ne!(state2.head, head_before, "head 应前进");

    // 切分支 → branch 反映。
    repo.branch("feature/t3");
    let state3 = index.repo_state();
    assert_eq!(state3.branch, "feature/t3", "切分支后 branch 应反映");
}

// ---------------------------------------------------------------------------
// query / grep
// ---------------------------------------------------------------------------

#[test]
fn query_symbols_is_case_insensitive_substring() {
    let repo = FixtureRepo::new("qs");
    repo.write("a.rs", "fn LoadConfig() {}\nfn helper() {}\n");
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    // 大小写不敏感子串：LOAD 命中 LoadConfig。
    let hits = index.query_symbols("load");
    assert!(
        hits.iter().any(|h| h.symbol.name == "LoadConfig"),
        "大小写不敏感子串应命中：{hits:?}"
    );
    // 无命中 → 空。
    assert!(index.query_symbols("zzz-no-such").is_empty());
}

#[test]
fn query_files_matches_glob() {
    let repo = FixtureRepo::new("qf");
    repo.write("src/a.rs", "fn a() {}\n");
    repo.write("src/deep/b.rs", "fn b() {}\n");
    repo.write("notes.md", "# notes\n");
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    let rs = index.query_files("*.rs");
    assert_eq!(rs.len(), 2, "*.rs 应命中 2 个文件：{rs:?}");
    assert!(rs.iter().all(|p| p.extension().is_some_and(|e| e == "rs")));

    // notes.md 已提交但非语言扩展名 → 不入索引（D9：ls-files ∩ 语言）。
    assert!(index.query_files("*.md").is_empty(), "非语言文件不入索引");
    assert!(index.query_files("*.go").is_empty(), "无 .go → 空");
}

#[test]
fn grep_returns_line_hits_with_limit() {
    let repo = FixtureRepo::new("grep");
    repo.write(
        "a.rs",
        "fn first() {}\n// NEEDLE here\nfn second() {}\n// NEEDLE again\n",
    );
    repo.write("b.txt", "NEEDLE in text\n");
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    // grep 只扫索引内文件（.rs；b.txt 非索引语言 → 不命中）。
    let hits = index.grep("NEEDLE", 10);
    assert_eq!(hits.len(), 2, "a.rs 两处 NEEDLE：{hits:?}");
    assert!(hits.iter().all(|h| h.text.contains("NEEDLE")));
    assert!(
        hits.iter()
            .all(|h| h.path.to_string_lossy().ends_with("a.rs"))
    );
    // 行号 1-based（grep -n 惯例）且递增。
    let lines: Vec<u32> = hits.iter().map(|h| h.line_no).collect();
    assert!(lines.windows(2).all(|w| w[0] < w[1]), "行号升序：{lines:?}");
    assert!(lines.iter().all(|&l| l >= 1), "行号 1-based");

    // limit 生效。
    let capped = index.grep("NEEDLE", 1);
    assert_eq!(capped.len(), 1, "limit=1 → 1 命中");
}

// ---------------------------------------------------------------------------
// 诚实边界：非 git 目录 / 未跟踪文件
// ---------------------------------------------------------------------------

#[test]
fn open_non_git_dir_returns_honest_error() {
    let dir = std::env::temp_dir().join(format!("tessera-t3-nogit-{}", unique_nonce()));
    std::fs::create_dir_all(&dir).expect("create dir");
    let err = RepoIndex::open(&dir).expect_err("非 git 目录应返回 Err");
    assert!(
        !err.to_string().is_empty(),
        "错误消息应非空（诚实报告，不 panic）"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn untracked_files_are_not_indexed() {
    let repo = FixtureRepo::new("untracked");
    repo.write("tracked.rs", "fn tracked_fn() {}\n");
    repo.commit("seed");
    // 未跟踪文件（不 add/commit）。
    repo.write("stray.rs", "fn stray_fn() {}\n");

    let mut index = RepoIndex::open(repo.path()).expect("open");
    index.full_scan().expect("full_scan");

    assert!(has_symbol(&index, "tracked_fn", SymbolKind::Function));
    assert!(
        !has_symbol(&index, "stray_fn", SymbolKind::Function),
        "未跟踪文件不入索引（git ls-files 语义，D9）"
    );
}

// ---------------------------------------------------------------------------
// T3 fix round — Important 1：.tsx/.jsx JSX-aware 语法（RED 先行）
// ---------------------------------------------------------------------------

/// `.tsx`（JSX-in-TS）必须用 **LANGUAGE_TSX** 语法解析（TypeScript 语法不
/// 覆盖 JSX——ERROR 节点 → 降级符号）；`.jsx` 用 tree-sitter-javascript
/// （原生覆盖 JSX）。钉扎：JSX 组件文件 → 组件/接口/常量符号正确提取。
#[test]
fn tsx_and_jsx_files_extract_symbols_with_jsx_grammar() {
    let repo = FixtureRepo::new("tsx");
    repo.write(
        "src/Panel.tsx",
        "export interface PanelProps {\n  title: string;\n}\n\nexport function Panel(props: PanelProps) {\n  return <section className=\"panel\"><h1>{props.title}</h1></section>;\n}\n\nconst Footer = () => <footer>foot</footer>;\n",
    );
    repo.write(
        "src/Card.jsx",
        "export function Button(props) {\n  return <button className=\"btn\">{props.label}</button>;\n}\n\nconst Card = () => <div className=\"card\">body</div>;\n",
    );
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    index.full_scan().expect("full_scan");

    // .tsx：interface → Trait；function 组件 → Function；箭头常量 → Const。
    assert!(
        has_symbol(&index, "PanelProps", SymbolKind::Trait),
        ".tsx interface 应提取（TSX 语法）：{:?}",
        symbol_names(&index)
    );
    assert!(
        has_symbol(&index, "Panel", SymbolKind::Function),
        ".tsx function 组件应提取（JSX 体不破坏声明）：{:?}",
        symbol_names(&index)
    );
    assert!(
        has_symbol(&index, "Footer", SymbolKind::Const),
        ".tsx 箭头 JSX 常量应提取：{:?}",
        symbol_names(&index)
    );
    // .jsx：tree-sitter-javascript 原生 JSX。
    assert!(
        has_symbol(&index, "Button", SymbolKind::Function),
        ".jsx function 组件应提取：{:?}",
        symbol_names(&index)
    );
    assert!(
        has_symbol(&index, "Card", SymbolKind::Const),
        ".jsx 箭头 JSX 常量应提取：{:?}",
        symbol_names(&index)
    );
}

// ---------------------------------------------------------------------------
// T3 fix round — Minor 3：扩展名映射钉扎（.mts/.cts/.mjs/.cjs/.bash）
// ---------------------------------------------------------------------------

/// 每个扩展名 → 预期语言语法 + 符号向量（至少 .mjs/.bash 有符号向量——
/// controller 要求；此处全量钉扎）。
#[test]
fn extension_mappings_extract_expected_symbols() {
    let repo = FixtureRepo::new("extmap");
    repo.write("src/a.mts", "export const VERSION_MTS = \"1\";\n");
    repo.write("src/b.cts", "const MODE_CTS = 2;\n");
    repo.write("src/c.mjs", "function runMjs(args) {\n  return args;\n}\n");
    repo.write("src/d.cjs", "const MOD_CJS = { exports: {} };\n");
    repo.write("scripts/e.bash", "deploy_app() {\n  echo deploying;\n}\n");
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    index.full_scan().expect("full_scan");

    // .mts / .cts → TypeScript 语法（variable_declarator → Const）。
    assert!(
        has_symbol(&index, "VERSION_MTS", SymbolKind::Const),
        ".mts 应提取：{:?}",
        symbol_names(&index)
    );
    assert!(
        has_symbol(&index, "MODE_CTS", SymbolKind::Const),
        ".cts 应提取：{:?}",
        symbol_names(&index)
    );
    // .mjs → JavaScript 语法（function_declaration → Function）。
    assert!(
        has_symbol(&index, "runMjs", SymbolKind::Function),
        ".mjs 应提取：{:?}",
        symbol_names(&index)
    );
    // .cjs → JavaScript 语法。
    assert!(
        has_symbol(&index, "MOD_CJS", SymbolKind::Const),
        ".cjs 应提取：{:?}",
        symbol_names(&index)
    );
    // .bash → Bash 语法（function_definition 节点跨语言复用——Minor 2）。
    assert!(
        has_symbol(&index, "deploy_app", SymbolKind::Function),
        ".bash 应提取（function_definition 复用）：{:?}",
        symbol_names(&index)
    );
}

// ---------------------------------------------------------------------------
// T3 fix round — Minor 1：畸形输入 parse-recovery（无 panic 钉扎）
// ---------------------------------------------------------------------------

/// 二进制垃圾 / 截断源码（Rust + C-family）→ 不 panic，诚实 best-effort
/// （空或部分符号）。钉扎"结构上无 panic"声明（tree-sitter 错误恢复 +
/// lossy 文本 + 深度帽）。
#[test]
fn malformed_input_parses_without_panic() {
    let repo = FixtureRepo::new("malformed");
    // 二进制垃圾（NUL + 高位字节 + 控制字符混排；非 UTF-8）。
    repo.write_raw(
        "src/garbage.rs",
        &[
            0x00, 0xFF, 0xD7, 0x7F, 0x01, 0xC3, 0x28, 0x00, b'f', b'n', 0x9B, 0x00, 0xFE,
        ],
    );
    // 截断 Rust 源码（未闭合括号/标识符中断）。
    repo.write("src/truncated.rs", "fn broken(\nstruct Incomplete {\n");
    // 截断 TypeScript（C-family；接口未闭合 + 类型注解中断）。
    repo.write("src/truncated.ts", "interface Half {\nfunction f(: {\n");
    repo.commit("seed");

    // 无 panic 即通过（full_scan 对每个文件走 extract_symbols 错误恢复路径）。
    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    let stats = index
        .full_scan()
        .expect("full_scan 不应 Err（畸形 → 空/部分符号）");
    // 三个畸形文件均入索引（stat 成功；符号 best-effort）。
    assert_eq!(
        stats.files, 3,
        "畸形文件仍入索引（stat 层）：{}",
        stats.files
    );
    // 诚实 best-effort：不伪造符号——truncated.rs 的 `fn broken(` 无完整
    // function_item → 不产生 Function 符号（错误恢复不猜名称）。
    assert!(
        !has_symbol(&index, "broken", SymbolKind::Function),
        "截断声明不应产生符号（不猜）：{:?}",
        symbol_names(&index)
    );
}

// ---------------------------------------------------------------------------
// T3 fix round — Important 3：分块扫描（批间释放索引锁——collector 可交错）
// ---------------------------------------------------------------------------

/// 分块全量扫描：批间进度可见（files 增长）、last_scan 仅在完成时设置、
/// 统计跨批聚合、最终态与 full_scan 等价。钉扎"锁释放窗口"语义的 API
/// 契约（daemon 后台循环每批调用一次 → 批间锁空闲）。
#[test]
fn chunked_scan_commits_progress_per_batch() {
    let repo = FixtureRepo::new("chunked");
    for i in 0..6 {
        repo.write(&format!("src/f{i}.rs"), &format!("fn sym_{i}() {{}}\n"));
    }
    repo.commit("seed");

    let mut index = RepoIndex::open(repo.path()).expect("open git repo");

    // 批 1（batch=2）：a/b 入索引；未完成；last_scan 仍 None（诚实：未扫完）。
    let p1 = index.scan_next_batch(2).expect("batch 1");
    assert_eq!(p1.processed, 2);
    assert!(!p1.done, "批 1 不应完成");
    assert!(p1.stats.is_none(), "未完成 → 无聚合统计");
    let (files, symbols, last_scan, _) = index.status();
    assert_eq!(files, 2, "批间进度可见（部分索引——诚实）：{files}");
    assert_eq!(symbols, 2);
    assert!(
        last_scan.is_none(),
        "扫描中 last_scan 应为 None（完成才设置）"
    );
    // 批间查询可见已提交部分。
    assert!(has_symbol(&index, "sym_0", SymbolKind::Function));

    // 批 2：c/d；仍未完成。
    let p2 = index.scan_next_batch(2).expect("batch 2");
    assert_eq!(p2.processed, 2);
    assert!(!p2.done);
    assert_eq!(index.status().0, 4);

    // 批 3：e/f → 完成 + 聚合统计（跨批）。
    let p3 = index.scan_next_batch(2).expect("batch 3");
    assert_eq!(p3.processed, 2);
    assert!(p3.done, "批 3 应完成");
    let stats = p3.stats.expect("完成 → 聚合统计");
    assert_eq!(stats.files, 6, "跨批聚合文件数");
    assert_eq!(stats.symbols, 6, "跨批聚合符号数");
    let (files, _, last_scan, _) = index.status();
    assert_eq!(files, 6);
    assert!(last_scan.is_some(), "完成 → last_scan 设置");

    // 完成后再次调用 → 开始新一轮扫描（幂等重启；daemon 循环以 done 退出）。
    let p4 = index.scan_next_batch(2).expect("restart");
    assert!(!p4.done, "新一轮扫描从头开始");
    assert_eq!(index.status().0, 2, "新轮次清空重建");

    // 等价性：分块最终态 == full_scan（整轮同步）。
    let full = index.full_scan().expect("full_scan");
    assert_eq!(full.files, 6);
    assert_eq!(full.symbols, 6);
    for i in 0..6 {
        assert!(has_symbol(
            &index,
            &format!("sym_{i}"),
            SymbolKind::Function
        ));
    }
}

// ---------------------------------------------------------------------------
// D17① 校准（#[ignore]——`cargo test -p context -- --ignored --nocapture`
// 显式运行；tessera 仓库自身 incremental 耗时记录进任务报告）。
// ---------------------------------------------------------------------------

#[test]
#[ignore = "D17① 校准：显式运行（--ignored），耗时记录进报告"]
fn calibration_incremental_on_tessera_repo() {
    // 仓库根 = 本测试运行时的 workspace（CARGO_MANIFEST_DIR 向上找 Cargo.lock）。
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        if root.join("Cargo.lock").exists() {
            break;
        }
        assert!(root.pop(), "未找到 workspace 根（Cargo.lock）");
    }
    let mut index = RepoIndex::open(&root).expect("tessera 应是 git 仓库");
    let full = index.full_scan().expect("full_scan");
    println!(
        "CALIBRATION full_scan: files={} symbols={} elapsed={:?}",
        full.files, full.symbols, full.elapsed
    );
    let incr = index.incremental().expect("incremental");
    println!(
        "CALIBRATION incremental(no-change): files={} symbols={} elapsed={:?}",
        incr.files, incr.symbols, incr.elapsed
    );
    // touch 一个索引内文件（mtime+size 不变 → 仍走 stat 快路径；size 变 → 重解析）。
    let target = root.join("crates/context/src/lib.rs");
    let original = std::fs::read_to_string(&target).expect("read lib.rs");
    std::fs::write(&target, format!("{original}\n")).expect("touch lib.rs");
    let t0 = std::time::Instant::now();
    let after = index.incremental().expect("incremental(modified)");
    let elapsed = t0.elapsed();
    std::fs::write(&target, original).expect("restore lib.rs");
    println!("CALIBRATION incremental(1 file modified): elapsed={elapsed:?}");
    assert!(
        elapsed.as_secs() < 5,
        "D17① 设计约束：增量 <5s（实测 {elapsed:?}）"
    );
    assert!(after.files >= full.files);
}
