//! 三层上下文组装测试（T5 Step 1 RED → Step 2 GREEN）。
//!
//! 钉扎内容（brief Step 1 + 验收）：
//! - **预算截断已知向量**：`estimate_tokens` 确定性启发式（CJK 1 token/字 +
//!   非 CJK chars/4 向上取整——无外部 tokenizer）；`enforce_budget` 超限 →
//!   `truncated=true` + warning + `tokens_estimate ≤ budget`；未超限原样；
//! - **AGENTS.md 向上查找 fixture**：cwd 深度子目录 → 向上命中 repo 根
//!   AGENTS.md（T4B 授权：向上穿越 cwd 边界——repo 根发现）；就近优先；
//! - **dynamic slice 相关性**：失败块（exit_code ≠ 0）→ 相关符号 JIT
//!   （命令 token → `query_symbols` 命中进入切片）；无失败 → 诚实说明；
//! - 静态层环境元数据（shell/cwd/pane/branch + repo 元数据）。
//!
//! hermetic：fixture git 仓库（唯一命名 + Drop 清理；`GIT_CONFIG_NOSYSTEM`
//! + 空全局配置——与 tests/index.rs 同模式）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use context::CommandBlock;
use context::assemble::{ContextAssembler, SessionEnv};
use context::index::RepoIndex;
use context::index::repo_state_at;
use context::joint::compose;

// ---------------------------------------------------------------------------
// fixture：临时 git 仓库（与 tests/index.rs 同模式；hermetic git 配置）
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

struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t5a-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t5a-gitcfg-{}.empty", unique_nonce()));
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

    fn index(&self) -> RepoIndex {
        let mut idx = RepoIndex::open(&self.dir).expect("open fixture index");
        idx.full_scan().expect("full scan fixture");
        idx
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
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@test")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@test")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn env_for(repo: &FixtureRepo, rel_cwd: &str) -> SessionEnv {
    SessionEnv {
        shell: "/bin/sh".to_owned(),
        cwd: repo.dir.join(rel_cwd),
        pane: "pane-1".to_owned(),
        branch: "main".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// 预算估计器：已知向量（确定性启发式——无外部 tokenizer）
// ---------------------------------------------------------------------------

#[test]
fn estimator_known_vectors() {
    // 空文本 → 0。
    assert_eq!(ContextAssembler::estimate_tokens(""), 0);
    // 纯 ASCII：非 CJK 字符数 / 4 向上取整。"abcd" = 4 chars → 1 token。
    assert_eq!(ContextAssembler::estimate_tokens("abcd"), 1);
    assert_eq!(ContextAssembler::estimate_tokens("abc"), 1); // ceil(3/4)
    assert_eq!(ContextAssembler::estimate_tokens("abcde"), 2); // ceil(5/4)
    // CJK：1 token / 字（文档化方向：典型 BPE 1-2 token/字 → 轻度低估）。
    assert_eq!(ContextAssembler::estimate_tokens("你好世界"), 4);
    // 混合：CJK 逐字 + 其余 chars/4。"ab你好" → other=2 → ceil(2/4)=1 + 2 = 3。
    assert_eq!(ContextAssembler::estimate_tokens("ab你好"), 3);
    // 确定性：同一输入 → 同一输出（无随机/时钟）。
    let s = "the quick brown fox jumps over the lazy dog 你好";
    assert_eq!(
        ContextAssembler::estimate_tokens(s),
        ContextAssembler::estimate_tokens(s)
    );
}

// ---------------------------------------------------------------------------
// enforce_budget：截断已知向量
// ---------------------------------------------------------------------------

#[test]
fn enforce_budget_truncates_over_budget_with_warning() {
    let asm = ContextAssembler::with_budget(10);
    // 400 ASCII chars → estimate = 100 tokens ≫ 10 → 必须截断。
    let text = "a".repeat(400);
    let slice = context::assemble::AssembledSlice {
        text: text.clone(),
        tokens_estimate: ContextAssembler::estimate_tokens(&text),
        truncated: false,
        warnings: Vec::new(),
    };
    assert_eq!(slice.tokens_estimate, 100);
    let out = asm.enforce_budget(slice);
    assert!(out.truncated, "超限切片必须标记 truncated");
    assert!(
        out.tokens_estimate <= 10,
        "截断后估计 token 必须 ≤ 预算：{}",
        out.tokens_estimate
    );
    assert!(
        !out.warnings.is_empty(),
        "截断必须携带 warning（事件总线 + 审计通道消费）"
    );
    assert!(out.text.len() < text.len(), "文本必须实际缩短");
    // 截断文本以原内容开头（前缀连续——不伪造内容；尾部为截断标记）。
    assert!(
        "a".repeat(4) == out.text[..4.min(out.text.len())],
        "截断保留原前缀：{}",
        &out.text[..out.text.len().min(16)]
    );
}

#[test]
fn enforce_budget_keeps_under_budget_unchanged() {
    let asm = ContextAssembler::with_budget(10);
    // 4 chars → 1 token ≤ 10 → 原样返回（truncated=false、warnings 保留）。
    let slice = context::assemble::AssembledSlice {
        text: "abcd".to_owned(),
        tokens_estimate: 1,
        truncated: false,
        warnings: vec!["pre-existing".to_owned()],
    };
    let out = asm.enforce_budget(slice);
    assert!(!out.truncated);
    assert_eq!(out.text, "abcd");
    assert_eq!(out.tokens_estimate, 1);
    assert_eq!(out.warnings, vec!["pre-existing".to_owned()]);
}

#[test]
fn enforce_budget_zero_budget_is_honest() {
    let asm = ContextAssembler::with_budget(0);
    let slice = context::assemble::AssembledSlice {
        text: "non-empty".to_owned(),
        tokens_estimate: ContextAssembler::estimate_tokens("non-empty"),
        truncated: false,
        warnings: Vec::new(),
    };
    let out = asm.enforce_budget(slice);
    assert!(out.truncated);
    assert_eq!(out.tokens_estimate, 0);
    assert!(!out.warnings.is_empty());
}

#[test]
fn enforce_budget_marker_only_is_honest_floor() {
    // Minor 5 钉扎：budget ∈ [1, 标记成本) → 前缀 + 标记无法同容纳 →
    // **仅标记**（诚实下限：tokens_estimate > budget——标记自身超预算，
    // 不伪造、不静默压到预算内）。已知向量："x"×40 = 10 token；budget=3；
    // 标记 "\n[... 10 tokens omitted ...]" = 28 chars → ceil(28/4) = 7 > 3。
    let asm = ContextAssembler::with_budget(3);
    let text = "x".repeat(40);
    let est = ContextAssembler::estimate_tokens(&text);
    assert_eq!(est, 10, "前置：40 ASCII chars → 10 token");
    let slice = context::assemble::AssembledSlice {
        text,
        tokens_estimate: est,
        truncated: false,
        warnings: Vec::new(),
    };
    let out = asm.enforce_budget(slice);
    assert!(out.truncated, "必须标记 truncated");
    // 诚实下限：仅标记的估计**超过**预算（标记自身放不下——不压到预算内）。
    assert!(
        out.tokens_estimate > 3,
        "仅标记诚实下限必须 > 预算：{}",
        out.tokens_estimate
    );
    assert_eq!(
        out.tokens_estimate, 7,
        "标记已知向量：28 chars / 4 向上取整"
    );
    // 仅标记输出：无任何前缀幸存（前缀完全牺牲）。
    let expected_marker = format!("\n[... {} tokens omitted ...]", 10);
    assert_eq!(out.text, expected_marker, "仅标记输出（无前缀）");
    assert!(
        !out.text.contains('x'),
        "前缀必须完全牺牲（不伪造内容）：{}",
        out.text
    );
    // warning 必须解释仅标记降级（事件总线 + 审计通道消费）。
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("only the truncation marker fits")),
        "warning 必须说明仅标记降级：{:?}",
        out.warnings
    );
}

// ---------------------------------------------------------------------------
// assemble_static：AGENTS.md 向上查找 + 环境元数据
// ---------------------------------------------------------------------------

#[test]
fn assemble_static_finds_agents_md_upward_from_deep_cwd() {
    let repo = FixtureRepo::new("static-up");
    // AGENTS.md 在 repo 根；cwd 为深度子目录——向上查找必须命中（T4B 授权）。
    repo.write("AGENTS.md", "# Repo instructions\n\nUse cargo fmt.\n");
    repo.write("src/lib.rs", "pub fn placeholder() {}\n");
    repo.commit("fixture with AGENTS.md");
    let idx = repo.index();

    let env = env_for(&repo, "src");
    let slice = ContextAssembler::new().assemble_static(&idx, &env);
    assert!(
        slice.text.contains("Repo instructions"),
        "静态层必须包含向上命中的 AGENTS.md 内容：{}",
        slice.text
    );
    assert!(
        slice.text.contains("Use cargo fmt."),
        "AGENTS.md 全文进入静态层：{}",
        slice.text
    );
    // 环境元数据。
    assert!(
        slice.text.contains("/bin/sh"),
        "shell 元数据：{}",
        slice.text
    );
    assert!(slice.text.contains("pane-1"), "pane 元数据：{}", slice.text);
    assert!(slice.text.contains("main"), "branch 元数据：{}", slice.text);
    // 命中的 AGENTS.md 路径（repo 根）。
    let expected = repo.dir.join("AGENTS.md");
    assert!(
        slice
            .text
            .contains(&expected.to_string_lossy().into_owned()),
        "静态层应标注命中的 AGENTS.md 路径 {}：{}",
        expected.display(),
        slice.text
    );
    // 有 AGENTS.md → 无 missing warning。
    assert!(
        slice.warnings.iter().all(|w| !w.contains("AGENTS.md")),
        "命中 AGENTS.md 时不应有 missing warning：{:?}",
        slice.warnings
    );
}

#[test]
fn assemble_static_nearest_agents_md_wins() {
    let repo = FixtureRepo::new("static-nearest");
    repo.write("AGENTS.md", "OUTER-ROOT-INSTRUCTIONS");
    repo.write("sub/AGENTS.md", "INNER-NEAREST-INSTRUCTIONS");
    repo.commit("two AGENTS.md");
    let idx = repo.index();

    // cwd = repo/sub → 就近（sub/AGENTS.md）命中，外层不进入。
    let env = env_for(&repo, "sub");
    let slice = ContextAssembler::new().assemble_static(&idx, &env);
    assert!(
        slice.text.contains("INNER-NEAREST-INSTRUCTIONS"),
        "就近 AGENTS.md 必须命中：{}",
        slice.text
    );
    assert!(
        !slice.text.contains("OUTER-ROOT-INSTRUCTIONS"),
        "更远的 AGENTS.md 不进入（就近优先）：{}",
        slice.text
    );
}

#[test]
fn assemble_static_reports_missing_agents_md_honestly() {
    // 无 AGENTS.md 的隔离目录链：cwd 之上全部无 AGENTS.md 时诚实 warning。
    // 注：向上查找至文件系统根（T4B）——若宿主目录链意外存在 AGENTS.md，
    // 本测试退化为命中路径（行为仍正确）；断言只钉扎"命中 or 诚实 warning"
    // 二选一，不钉扎宿主环境。
    let dir = std::env::temp_dir().join(format!("tessera-t5a-nested-{}", unique_nonce()));
    let deep = dir.join("a").join("b").join("c");
    std::fs::create_dir_all(&deep).expect("create nested dirs");
    let repo = FixtureRepo::new("static-missing");
    repo.write("src/main.rs", "fn main() {}\n");
    repo.commit("no AGENTS.md");
    let idx = repo.index();

    let asm = ContextAssembler::new();
    // 情形 1：隔离嵌套目录（通常无 AGENTS.md）→ warning 或命中皆合法。
    let env = SessionEnv {
        shell: "/bin/sh".to_owned(),
        cwd: deep.clone(),
        pane: "pane-1".to_owned(),
        branch: "main".to_owned(),
    };
    let slice = asm.assemble_static(&idx, &env);
    let has_agents = slice.text.contains("AGENTS.md");
    if !slice.text.contains("# Repo") {
        // 未命中 fixture AGENTS.md（预期情形）→ 必须有诚实标记。
        assert!(
            slice.warnings.iter().any(|w| w.contains("AGENTS.md"))
                || slice.text.contains("no AGENTS.md"),
            "未命中 AGENTS.md 必须诚实标记：warnings={:?} text={}",
            slice.warnings,
            slice.text
        );
    }
    let _ = has_agents;
    // 情形 2：fixture repo 内（有 AGENTS.md? 无——写入一个）→ 命中。
    repo.write("AGENTS.md", "FIXTURE-AGENTS");
    let env2 = env_for(&repo, ".");
    let slice2 = asm.assemble_static(&idx, &env2);
    assert!(slice2.text.contains("FIXTURE-AGENTS"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// assemble_dynamic：失败块 → 相关符号 JIT
// ---------------------------------------------------------------------------

#[test]
fn assemble_dynamic_links_failed_command_to_relevant_symbols() {
    let repo = FixtureRepo::new("dynamic");
    // fixture 符号：assemble_helper（Rust 源）。
    repo.write(
        "src/lib.rs",
        "pub fn assemble_helper() -> u64 {\n    4096\n}\n\npub fn other_symbol() {}\n",
    );
    repo.commit("symbols fixture");
    let idx = repo.index();

    // 失败块：命令引用 assemble_helper，exit 101。
    let block = CommandBlock {
        pane: "pane-1".to_owned(),
        command: "cargo test assemble_helper".to_owned(),
        cwd: Some(repo.dir.to_string_lossy().into_owned()),
        exit_code: Some(101),
        output: "test failed".to_owned(),
        duration_ms: Some(1200),
        timestamp: Some("2026-12-25T00:00:00Z".to_owned()),
        structured: true,
    };
    let repo_state = repo_state_at(&repo.dir);
    let joints = vec![compose(&block, &repo_state)];

    let slice = ContextAssembler::new().assemble_dynamic(&joints, &idx);
    assert!(
        slice.text.contains("assemble_helper"),
        "失败命令的相关符号必须进入动态层：{}",
        slice.text
    );
    assert!(
        slice.text.contains("exit 101") || slice.text.contains("101"),
        "失败退出码必须呈现：{}",
        slice.text
    );
    // 相关性 JIT：成功块的命令 token 不作为失败源（诚实——只关联失败）。
}

#[test]
fn assemble_dynamic_no_failures_is_honest() {
    let repo = FixtureRepo::new("dynamic-ok");
    repo.write("src/lib.rs", "pub fn assemble_helper() {}\n");
    repo.commit("ok fixture");
    let idx = repo.index();

    let block = CommandBlock {
        pane: "pane-1".to_owned(),
        command: "cargo build".to_owned(),
        cwd: Some(repo.dir.to_string_lossy().into_owned()),
        exit_code: Some(0),
        output: String::new(),
        duration_ms: Some(500),
        timestamp: Some("2026-12-25T00:00:00Z".to_owned()),
        structured: true,
    };
    let repo_state = repo_state_at(&repo.dir);
    let joints = vec![compose(&block, &repo_state)];

    let slice = ContextAssembler::new().assemble_dynamic(&joints, &idx);
    assert!(
        !slice.text.contains("assemble_helper"),
        "无失败块时不应 JIT 符号：{}",
        slice.text
    );
    let lowered = slice.text.to_lowercase();
    assert!(
        lowered.contains("no recent command failures") || lowered.contains("no failures"),
        "无失败必须诚实说明：{}",
        slice.text
    );
    // 空 joints → 同样诚实。
    let empty = ContextAssembler::new().assemble_dynamic(&[], &idx);
    assert!(
        empty
            .text
            .to_lowercase()
            .contains("no recent command failures")
    );
}
