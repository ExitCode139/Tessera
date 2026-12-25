//! 三层上下文组装（T5；设计基线 D15 token 预算 + D16 全拉取式静态/动态层）。
//!
//! # 三层中的两层（本模块）
//!
//! - **静态层**（[`ContextAssembler::assemble_static`]）：AGENTS.md **向上查找**
//!   （自 [`SessionEnv::cwd`] 沿祖先前进——T4B 授权：repo 根发现刻意穿越
//!   cwd 边界**向上**；任意路径读取**不**在此授权内）+ 环境元数据
//!   （shell/cwd/pane/branch + repo 根/HEAD/dirty 计数）。
//! - **动态层**（[`ContextAssembler::assemble_dynamic`]）：近期**失败**命令块
//!   （exit_code ≠ 0）→ 命令 token → [`RepoIndex::query_symbols`] /
//!   [`RepoIndex::query_files`] JIT 相关符号/文件（T3 API 原样消费——
//!   block spans 为事件粒度上界的交接注记见 task-3-report）。
//! - 持久层（archive/restore）见 [`crate::scratch`]。
//!
//! # token 预算（D15）
//!
//! [`ContextAssembler::enforce_budget`]：超限 → 前缀连续截断（char 边界安全），
//! 产出 `truncated=true` 与 warning（调用方——daemon 适配器——把 warning 发布到
//! 事件总线 + 写审计注记；本模块纯函数，无 IO）。
//!
//! # 估计器（确定性启发式；无外部 tokenizer——R13）
//!
//! [`ContextAssembler::estimate_tokens`]：CJK 字符 1 token/字 + 非 CJK 字符
//! `ceil(chars/4)`。**误差方向（文档钉扎）**：
//! - ASCII/拉丁文本：chars/4 对典型英文（~4.1-4.4 chars/token → 真实 token 数
//!   < 估计值）**保守高估**——偏差有界（~2-10%），截断触发略早（保守方向：
//!   宁早勿晚，不溢出预算）；
//! - CJK：1 token/字 对典型 BPE（~0.6-2 token/字）**低估**（最坏 ~2×）——
//!   CJK 密集内容的预算保护偏松（诚实记录；精确 tokenizer 属 Phase 2+）。
//!
//! 估计器纯确定性（无随机/时钟/网络）：同一输入 → 同一输出。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::index::RepoIndex;
use crate::joint::JointEvent;

/// 默认 token 预算（D15；config `--context-budget` 覆盖）。
pub const DEFAULT_BUDGET_TOKENS: u64 = 4096;

/// 会话环境（静态层元数据输入）。`branch` 由调用方提供**现场值**
/// （daemon 适配器经 [`crate::index::repo_state_at`] 读取——无缓存语义）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnv {
    /// 会话 shell（展示元数据）。
    pub shell: String,
    /// 会话 cwd（AGENTS.md 向上查找起点）。
    pub cwd: PathBuf,
    /// 会话 pane（展示元数据）。
    pub pane: String,
    /// 现场 git 分支（调用方提供；空 → 渲染 "(unknown)"）。
    pub branch: String,
}

/// 组装切片（三层拉取的统一返回形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledSlice {
    /// 文本载荷（markdown 渲染）。
    pub text: String,
    /// 估计 token 数（[`ContextAssembler::estimate_tokens`]；截断后为最终
    /// 文本——含截断标记——的估计）。
    pub tokens_estimate: u64,
    /// `true` = 经 [`ContextAssembler::enforce_budget`] 截断（诚实标记——
    /// 调用方透传 MCP/IPC 面 + 发布事件总线告警 + 审计注记）。
    pub truncated: bool,
    /// 警告（AGENTS.md 缺失/不可读、截断说明等——非空即诚实降级）。
    pub warnings: Vec<String>,
}

/// 上下文组装器：token 预算持有者（D15）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextAssembler {
    /// token 预算（`enforce_budget` 强制上限）。
    pub budget_tokens: u64,
}

impl Default for ContextAssembler {
    fn default() -> Self {
        Self::new()
    }
}

/// 动态层：考虑的最近失败块数上界（JIT 相关性窗口——确定性）。
const MAX_FAILURES: usize = 5;
/// 动态层：每失败块提取的命令 token 数上界。
const MAX_TOKENS_PER_FAILURE: usize = 5;
/// 动态层：每 token 的符号/文件命中上界。
const HITS_PER_TOKEN: usize = 5;

impl ContextAssembler {
    /// 默认预算（[`DEFAULT_BUDGET_TOKENS`] = 4096，D15）组装器。
    pub fn new() -> Self {
        Self {
            budget_tokens: DEFAULT_BUDGET_TOKENS,
        }
    }

    /// 指定预算组装器（config `--context-budget` 消费入口）。
    pub fn with_budget(budget_tokens: u64) -> Self {
        Self { budget_tokens }
    }

    /// 确定性 token 估计（模块文档"估计器"节：CJK 1/字 + 非 CJK chars/4
    /// 向上取整；误差方向钉扎——ASCII 保守高估 ~2-10%（截断略早），
    /// CJK 低估最坏 ~2×）。
    pub fn estimate_tokens(text: &str) -> u64 {
        let mut cjk = 0u64;
        let mut other = 0u64;
        for ch in text.chars() {
            if is_cjk(ch) {
                cjk += 1;
            } else {
                other += 1;
            }
        }
        cjk + other.div_ceil(4)
    }

    /// 静态层组装（D16 主通道内容；MCP resource `tessera://context/static`
    /// 与兼容工具 `context.assemble{layer:static}` 同源——内容等价由协议层
    /// 测试钉扎）。**不**强制预算（调用方经 [`Self::enforce_budget`]）。
    pub fn assemble_static(&self, index: &RepoIndex, env: &SessionEnv) -> AssembledSlice {
        let mut warnings = Vec::new();

        // repo 元数据（现场——status 读索引计数，repo_state 为 git shell-out）。
        let (_files, _symbols, _last_scan, root) = index.status();
        let repo = index.repo_state();

        // AGENTS.md 向上查找（T4B：cwd → 祖先，首个命中即停——就近优先）。
        let (agents_path, agents_body) = find_agents_md(&env.cwd, &mut warnings);

        let branch = if env.branch.is_empty() {
            "(unknown)"
        } else {
            env.branch.as_str()
        };

        let mut text = String::new();
        text.push_str("# Tessera static context (layer=static)\n\n");
        text.push_str("## Environment\n\n");
        text.push_str(&format!("- shell: {}\n", env.shell));
        text.push_str(&format!("- cwd: {}\n", env.cwd.display()));
        text.push_str(&format!("- pane: {}\n", env.pane));
        text.push_str(&format!("- branch: {branch}\n"));
        text.push_str(&format!("- repo_root: {}\n", root.display()));
        text.push_str(&format!("- head: {}\n", or_unknown(&repo.head)));
        text.push_str(&format!("- dirty_files: {}\n", repo.dirty.len()));
        text.push_str("\n## AGENTS.md\n\n");
        match agents_path {
            Some(path) => {
                text.push_str(&format!("(source: {})\n\n", path.display()));
                text.push_str(&agents_body);
                if !agents_body.ends_with('\n') {
                    text.push('\n');
                }
            }
            None => {
                text.push_str(&format!(
                    "(no AGENTS.md found at or above {})\n",
                    env.cwd.display()
                ));
            }
        }

        let tokens_estimate = Self::estimate_tokens(&text);
        AssembledSlice {
            text,
            tokens_estimate,
            truncated: false,
            warnings,
        }
    }

    /// 动态层组装：近期失败 → 相关符号/文件 JIT（D16 工具通道——事件驱动，
    /// 无 resource）。`joints` 按时间序（旧→新；渲染**新→旧**——最近失败
    /// 优先）。**不**强制预算（调用方经 [`Self::enforce_budget`]）。
    pub fn assemble_dynamic(&self, joints: &[JointEvent], index: &RepoIndex) -> AssembledSlice {
        let failures: Vec<&JointEvent> = joints
            .iter()
            .filter(|e| e.block.exit_code.is_some_and(|c| c != 0))
            .rev()
            .take(MAX_FAILURES)
            .collect();

        let mut text = String::new();
        text.push_str("# Tessera dynamic context (layer=dynamic)\n\n");

        if failures.is_empty() {
            text.push_str(&format!(
                "No recent command failures in the considered window ({} joint events).\n",
                joints.len()
            ));
            let tokens_estimate = Self::estimate_tokens(&text);
            return AssembledSlice {
                text,
                tokens_estimate,
                truncated: false,
                warnings: Vec::new(),
            };
        }

        text.push_str("## Recent command failures (JIT relevance)\n");
        for evt in &failures {
            let b = &evt.block;
            text.push_str(&format!(
                "\n### {} [{}] `{}` (exit {})\n",
                b.timestamp.as_deref().unwrap_or("(no timestamp)"),
                b.pane,
                b.command,
                b.exit_code.map_or("?".to_owned(), |c| c.to_string()),
            ));
            if let Some(cwd) = &b.cwd {
                text.push_str(&format!("cwd: {cwd}\n"));
            }

            // 命令 token 提取 → 符号/文件 JIT。
            let tokens = extract_command_tokens(&b.command);
            let mut any_hit = false;
            for token in tokens.iter().take(MAX_TOKENS_PER_FAILURE) {
                let symbols = index.query_symbols(token);
                if !symbols.is_empty() {
                    any_hit = true;
                    text.push_str("Relevant symbols:\n");
                    for hit in symbols.iter().take(HITS_PER_TOKEN) {
                        text.push_str(&format!(
                            "- {} ({:?}) @ {}:{}\n",
                            hit.symbol.name,
                            hit.symbol.kind,
                            hit.path.display(),
                            hit.symbol.start_line,
                        ));
                    }
                }
                let files = index.query_files(&format!("*{token}*"));
                if !files.is_empty() {
                    any_hit = true;
                    text.push_str("Relevant files:\n");
                    for path in files.iter().take(HITS_PER_TOKEN) {
                        text.push_str(&format!("- {}\n", path.display()));
                    }
                }
            }
            if !any_hit {
                text.push_str("(no indexed symbols/files matched the command tokens)\n");
            }
        }

        let tokens_estimate = Self::estimate_tokens(&text);
        AssembledSlice {
            text,
            tokens_estimate,
            truncated: false,
            warnings: Vec::new(),
        }
    }

    /// 预算强制（D15）：`tokens_estimate > budget_tokens` → 前缀连续截断
    /// （char 边界安全）+ 截断标记 + `truncated=true` + warning（追加——
    /// 入参 warnings 保留）。未超限 → 原样返回。
    ///
    /// 边界（诚实钉扎）：`budget_tokens = 0` → 空文本 + truncated（原内容
    /// 非空时）；预算小于截断标记自身成本 → 仅标记（无法容纳前缀——warning
    /// 说明）。
    pub fn enforce_budget(&self, slice: AssembledSlice) -> AssembledSlice {
        if slice.tokens_estimate <= self.budget_tokens {
            return slice;
        }

        let mut warnings = slice.warnings;
        if self.budget_tokens == 0 {
            warnings.push(format!(
                "context truncated to token budget 0 ({} tokens omitted)",
                slice.tokens_estimate
            ));
            return AssembledSlice {
                text: String::new(),
                tokens_estimate: 0,
                truncated: !slice.text.is_empty(),
                warnings,
            };
        }

        // 标记成本预留：以**实际**全文 token 数为省略数上界（实际标记的
        // 位数 ≤ 该上界 → 估计单调 ≤ 预留 → 最终 ≤ 预算有保证）。
        let marker_template = format!("\n[... {} tokens omitted ...]", slice.tokens_estimate);
        let marker_cost = Self::estimate_tokens(&marker_template);
        let prefix_budget = self.budget_tokens.saturating_sub(marker_cost);

        // 单遍 char 扫描：增量估计（cjk/other 计数），最大前缀使
        // estimate(prefix) ≤ prefix_budget（估计单调不减 → 首超即停）。
        let mut cjk = 0u64;
        let mut other = 0u64;
        let mut keep = 0usize;
        for (i, ch) in slice.text.char_indices() {
            if is_cjk(ch) {
                cjk += 1;
            } else {
                other += 1;
            }
            let est = cjk + other.div_ceil(4);
            if est > prefix_budget {
                break;
            }
            keep = i + ch.len_utf8();
        }

        let prefix = &slice.text[..keep];
        let prefix_est = Self::estimate_tokens(prefix);
        let omitted = slice.tokens_estimate.saturating_sub(prefix_est);
        let marker = format!("\n[... {omitted} tokens omitted ...]");
        let text = format!("{prefix}{marker}");
        let tokens_estimate = Self::estimate_tokens(&text);

        if tokens_estimate > self.budget_tokens {
            // 标记自身超预算（budget < marker_cost）→ 仅标记（诚实下限：
            // 预算不足以容纳任何前缀 + 标记）。
            warnings.push(format!(
                "context truncated to token budget {}: only the truncation marker fits ({omitted} tokens omitted)",
                self.budget_tokens
            ));
            return AssembledSlice {
                text: marker,
                tokens_estimate,
                truncated: true,
                warnings,
            };
        }

        warnings.push(format!(
            "context truncated to token budget {}: estimated {tokens_estimate} tokens kept, {omitted} omitted",
            self.budget_tokens
        ));
        AssembledSlice {
            text,
            tokens_estimate,
            truncated: true,
            warnings,
        }
    }
}

/// AGENTS.md 向上查找：自 `cwd` 沿祖先前进，首个存在的 `AGENTS.md` 文件即
/// 命中（就近优先——T4B 授权向上穿越 cwd 边界）。读取失败（非 UTF-8 / IO）
/// → warning + 继续向上（诚实降级，不 panic）。
fn find_agents_md(cwd: &Path, warnings: &mut Vec<String>) -> (Option<PathBuf>, String) {
    for ancestor in cwd.ancestors() {
        let candidate = ancestor.join("AGENTS.md");
        if !candidate.is_file() {
            continue;
        }
        match std::fs::read_to_string(&candidate) {
            Ok(body) => return (Some(candidate), body),
            Err(e) => {
                warnings.push(format!(
                    "AGENTS.md at {} unreadable ({e}); continuing upward search",
                    candidate.display()
                ));
            }
        }
    }
    warnings.push(format!(
        "no AGENTS.md found at or above {} (upward search to filesystem root)",
        cwd.display()
    ));
    (None, String::new())
}

/// 命令 token 提取（动态层 JIT 相关性启发式）：按空白/引号/shell 元字符
/// 切分，保留 ≥3 字符且首字符为字母/数字/`_`/`.`/`/`/`-` 的 token（去重，
/// 保持出现序——确定性）。
fn extract_command_tokens(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in command
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | '>' | '<'))
    {
        let token = raw.trim_matches(|c: char| {
            matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | '=' | ':')
        });
        if token.len() < 3 {
            continue;
        }
        let mut chars = token.chars();
        let Some(first) = chars.next() else { continue };
        if !(first.is_alphanumeric() || matches!(first, '_' | '.' | '/' | '-')) {
            continue;
        }
        if !out.iter().any(|t| t == token) {
            out.push(token.to_owned());
        }
    }
    out
}

fn or_unknown(s: &str) -> &str {
    if s.is_empty() { "(unknown)" } else { s }
}

/// CJK 判定（估计器分派）：CJK 统一表意文字 + 扩展 A + 假名 + 兼容表意。
/// 保守集（覆盖主要中日韩场景；其余 Unicode 按"非 CJK" chars/4 处理）。
fn is_cjk(ch: char) -> bool {
    matches!(ch,
        '\u{4E00}'..='\u{9FFF}'     // CJK 统一表意文字
        | '\u{3400}'..='\u{4DBF}'   // 扩展 A
        | '\u{3040}'..='\u{30FF}'   // 假名
        | '\u{F900}'..='\u{FAFF}'   // 兼容表意
        | '\u{AC00}'..='\u{D7AF}'   // Hangul 音节
    )
}
