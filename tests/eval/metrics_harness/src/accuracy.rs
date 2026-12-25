//! 指标 1：命令块识别准确率（设计文档 §8：Phase 0 基线 ≥90%；T6 退出标准
//! = ≥95% 含 fish，§8:327——门禁阈值随之提至 95%，见 `main.rs`）。
//!
//! 消费 `tests/eval/command_sequences/*.json`（Task 5 Rust 语料的 JSON 派生，
//! source of truth = `crates/context/tests/corpus.rs`；T6 增 fish/PowerShell
//! 条目），对每条流跑 `Osc133Parser` + `BlockAssembler::feed_all`（与既有
//! `corpus_identification_accuracy` 测试同一解析路径），计算：
//!
//! - **ENTRY accuracy**：块数一致且全字段匹配的条目 / 总条目（既有测试口径）；
//! - **BLOCK accuracy**：匹配块 / 期望块总数（既有测试口径）；
//! - **块数命中率**：实际块数 == 期望块数的条目 / 总条目；
//! - **字段命中率**：command/cwd/exit_code/structured 分列（匹配块字段 /
//!   期望块总数；zip 对齐后缺失的实际块 = 该块全字段 miss）；
//! - **per-shell 分解**（T6）：按条目 id 前缀族聚合（与 corpus.rs `shell_of`
//!   同口径）——fish/PowerShell 识别质量单列可见。
//!
//! 交叉验证：同源语料 → 数字须与 `corpus_identification_accuracy` 一致
//! （100% / 100% @ 33 条目 / 39 块，2026-12-25 T6）；不一致 = 发现，报告之。

use std::path::Path;

use serde::Deserialize;

use context::blocks::BlockAssembler;
use context::osc133::Osc133Parser;

/// 期望块（识别字段，与 corpus.rs `Expected` 同构）。
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ExpectedBlock {
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub structured: bool,
}

/// 期望块序列。
#[derive(Debug, Clone, Deserialize)]
pub struct Expected {
    pub block_count: usize,
    pub blocks: Vec<ExpectedBlock>,
}

/// 语料条目（command_sequences/*.json 的机器侧）。
#[derive(Debug, Clone, Deserialize)]
pub struct CorpusEntry {
    pub id: String,
    #[serde(default)]
    pub description: String,
    pub stream: String,
    pub expected: Expected,
}

/// 字段命中率分列。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FieldHits {
    pub command: usize,
    pub cwd: usize,
    pub exit_code: usize,
    pub structured: usize,
}

/// per-shell 识别统计（条目维度；T6 分解，与 corpus.rs `ShellStats` 同口径）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ShellStats {
    pub entries: usize,
    pub correct: usize,
}

/// 语料条目的 shell 族（与 corpus.rs `shell_of` 同口径）：
/// `fish-*` → fish；`ps-*` → powershell；`zsh-*` → zsh；`tui-*` → tui-degraded；
/// 其余 → bash（既有 Phase 0 条目无前缀，默认 bash）。
///
/// fix round Minor 3：与 `crates/context/tests/corpus.rs::shell_of` 跨 crate
/// 重复（无共享模块）——改动需双边同步；新增 id 前缀时两处同改。
pub fn shell_of(id: &str) -> &'static str {
    if id.starts_with("fish-") {
        "fish"
    } else if id.starts_with("ps-") {
        "powershell"
    } else if id.starts_with("zsh-") {
        "zsh"
    } else if id.starts_with("tui-") {
        "tui-degraded"
    } else {
        "bash"
    }
}

/// 准确率报告。
#[derive(Debug, Clone)]
pub struct AccuracyReport {
    pub entries: usize,
    pub expected_blocks: usize,
    pub actual_blocks: usize,
    pub correct_entries: usize,
    pub correct_blocks: usize,
    /// 实际块数 == 期望块数的条目数。
    pub count_hit_entries: usize,
    pub field_hits: FieldHits,
    /// 不一致条目明细（id + 期望/实际摘要）。
    pub mismatches: Vec<String>,
    /// per-shell 分解（固定族序，仅保留有条目的族；T6）。
    pub per_shell: Vec<(&'static str, ShellStats)>,
}

impl AccuracyReport {
    /// ENTRY accuracy（全字段匹配且块数一致的条目占比）。
    pub fn entry_accuracy(&self) -> f64 {
        if self.entries == 0 {
            0.0
        } else {
            self.correct_entries as f64 / self.entries as f64
        }
    }

    /// BLOCK accuracy（匹配块 / 期望块总数）。
    pub fn block_accuracy(&self) -> f64 {
        if self.expected_blocks == 0 {
            0.0
        } else {
            self.correct_blocks as f64 / self.expected_blocks as f64
        }
    }

    /// 块数命中率（条目维度）。
    pub fn count_hit_rate(&self) -> f64 {
        if self.entries == 0 {
            0.0
        } else {
            self.count_hit_entries as f64 / self.entries as f64
        }
    }

    /// 单字段命中率（分母 = 期望块总数）。
    pub fn field_hit_rate(&self, hits: usize) -> f64 {
        if self.expected_blocks == 0 {
            0.0
        } else {
            hits as f64 / self.expected_blocks as f64
        }
    }
}

/// 从目录加载全部 `*.json` 语料（排序保证确定性）。
///
/// # Errors
///
/// 目录读取失败或任一条目 JSON 解析失败（携带文件名）。
pub fn load_corpus(dir: &Path) -> Result<Vec<CorpusEntry>, String> {
    let read_dir = std::fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    let mut paths: Vec<_> = read_dir
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    let mut entries = Vec::new();
    for path in paths {
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let entry: CorpusEntry =
            serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
        if entry.expected.block_count != entry.expected.blocks.len() {
            return Err(format!(
                "{}: block_count {} != blocks.len() {}",
                path.display(),
                entry.expected.block_count,
                entry.expected.blocks.len()
            ));
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// 一个实际块是否与期望块识别一致（四字段，与 corpus.rs `block_matches` 同语义）。
fn block_matches(b: &context::CommandBlock, e: &ExpectedBlock) -> bool {
    b.command == e.command
        && b.cwd == e.cwd
        && b.exit_code == e.exit_code
        && b.structured == e.structured
}

/// 对语料跑解析 + 组装 + 评分（与 `corpus_identification_accuracy` 同路径）。
pub fn evaluate(entries: &[CorpusEntry]) -> AccuracyReport {
    let mut correct_entries = 0usize;
    let mut correct_blocks = 0usize;
    let mut count_hit_entries = 0usize;
    let mut actual_blocks = 0usize;
    let mut field_hits = FieldHits::default();
    let mut mismatches = Vec::new();
    // per-shell 分解（T6）：固定族序保证输出确定性。
    let mut per_shell: Vec<(&'static str, ShellStats)> = vec![
        ("bash", ShellStats::default()),
        ("zsh", ShellStats::default()),
        ("fish", ShellStats::default()),
        ("powershell", ShellStats::default()),
        ("tui-degraded", ShellStats::default()),
    ];

    for entry in entries {
        // 与 corpus.rs 同一解析路径：Osc133Parser + BlockAssembler::feed_all。
        let mut parser = Osc133Parser::new();
        let mut asm = BlockAssembler::new();
        let actual = asm.feed_all(&mut parser, entry.stream.as_bytes());
        actual_blocks += actual.len();

        let count_ok = actual.len() == entry.expected.blocks.len();
        if count_ok {
            count_hit_entries += 1;
        }
        let mut entry_ok = count_ok;
        for (i, e) in entry.expected.blocks.iter().enumerate() {
            match actual.get(i) {
                Some(a) => {
                    if block_matches(a, e) {
                        correct_blocks += 1;
                    } else {
                        entry_ok = false;
                    }
                    // 字段分列：逐字段命中（缺失实际块不计命中——分母 = 期望块）。
                    if a.command == e.command {
                        field_hits.command += 1;
                    }
                    if a.cwd == e.cwd {
                        field_hits.cwd += 1;
                    }
                    if a.exit_code == e.exit_code {
                        field_hits.exit_code += 1;
                    }
                    if a.structured == e.structured {
                        field_hits.structured += 1;
                    }
                }
                None => entry_ok = false,
            }
        }

        if entry_ok {
            correct_entries += 1;
        } else {
            mismatches.push(format!(
                "[{}] expected {} blocks {:?} / actual {} blocks {:?}",
                entry.id,
                entry.expected.blocks.len(),
                entry
                    .expected
                    .blocks
                    .iter()
                    .map(|b| (b.command.clone(), b.cwd.clone(), b.exit_code, b.structured))
                    .collect::<Vec<_>>(),
                actual.len(),
                actual
                    .iter()
                    .map(|b| (b.command.clone(), b.cwd.clone(), b.exit_code, b.structured))
                    .collect::<Vec<_>>()
            ));
        }

        // per-shell 累计（T6，条目维度）。
        if let Some((_, stats)) = per_shell
            .iter_mut()
            .find(|(name, _)| *name == shell_of(&entry.id))
        {
            stats.entries += 1;
            if entry_ok {
                stats.correct += 1;
            }
        }
    }

    per_shell.retain(|(_, stats)| stats.entries > 0);

    AccuracyReport {
        entries: entries.len(),
        expected_blocks: entries.iter().map(|e| e.expected.blocks.len()).sum(),
        actual_blocks,
        correct_entries,
        correct_blocks,
        count_hit_entries,
        field_hits,
        mismatches,
        per_shell,
    }
}

// ---------------------------------------------------------------------------
// 逻辑层单元测试：mini 语料（手算可验证）
// ---------------------------------------------------------------------------
//
// mini-01：单块全对（stream 产出 1 块，期望 1 块全字段匹配）。
// mini-02：期望 2 块，stream 只产出 1 块（块 0 全匹配；块 1 缺失 → 全字段 miss）。
// mini-03：块数一致但 exit_code 错（期望 2，实际 0）→ 条目错、块错；
//          command/cwd/structured 命中，exit_code miss。
//
// 手算期望（3 条目 / 4 期望块）：
//   ENTRY = 1/3（仅 mini-01）；BLOCK = 2/4（mini-01 + mini-02 块 0）；
//   块数命中 = 2/3（mini-01 + mini-03）；
//   字段命中（分母 4）：command 3、cwd 3、exit_code 2、structured 3。

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(kind: u8) -> String {
        format!("\u{1b}]133;{}\u{7}", kind as char)
    }
    fn mark_d(code: i32) -> String {
        format!("\u{1b}]133;D;{code}\u{7}")
    }

    /// 真实模型块：`A <prompt> <cmd>\r\n B <output> C D;<rc>`（与 corpus.rs 同构）。
    fn block(prompt: &str, cmd: &str, output: &str, rc: i32) -> String {
        format!(
            "{}{prompt}{cmd}\r\n{}{output}{}{}",
            mark(b'A'),
            mark(b'B'),
            mark(b'C'),
            mark_d(rc)
        )
    }

    fn exp(command: &str, cwd: &str, rc: i32) -> ExpectedBlock {
        ExpectedBlock {
            command: command.to_owned(),
            cwd: Some(cwd.to_owned()),
            exit_code: Some(rc),
            structured: true,
        }
    }

    fn mini_corpus() -> Vec<CorpusEntry> {
        vec![
            CorpusEntry {
                id: "mini-01".into(),
                description: "single correct block".into(),
                stream: block("/tmp $ ", "ls", "a\n", 0),
                expected: Expected {
                    block_count: 1,
                    blocks: vec![exp("ls", "/tmp", 0)],
                },
            },
            CorpusEntry {
                id: "mini-02".into(),
                description: "expected 2 blocks, stream yields 1".into(),
                stream: block("/tmp $ ", "false", "", 1),
                expected: Expected {
                    block_count: 2,
                    blocks: vec![exp("false", "/tmp", 1), exp("ls", "/tmp", 0)],
                },
            },
            CorpusEntry {
                id: "mini-03".into(),
                description: "count matches, exit_code wrong".into(),
                stream: block("/w $ ", "pwd", "/w\n", 0),
                expected: Expected {
                    block_count: 1,
                    blocks: vec![exp("pwd", "/w", 2)],
                },
            },
        ]
    }

    #[test]
    fn mini_corpus_hand_computed_accuracy() {
        let report = evaluate(&mini_corpus());
        assert_eq!(report.entries, 3);
        assert_eq!(report.expected_blocks, 4);
        // 手算：ENTRY 1/3、BLOCK 2/4、块数命中 2/3、字段 3/3/2/3。
        assert_eq!(report.correct_entries, 1, "mini-01 only");
        assert_eq!(report.correct_blocks, 2, "mini-01 + mini-02 block 0");
        assert_eq!(report.count_hit_entries, 2, "mini-01 + mini-03");
        assert_eq!(
            report.field_hits,
            FieldHits {
                command: 3,
                cwd: 3,
                exit_code: 2,
                structured: 3,
            }
        );
        assert_eq!(report.mismatches.len(), 2, "mini-02 + mini-03");
    }

    #[test]
    fn accuracy_rates_are_consistent() {
        let report = evaluate(&mini_corpus());
        assert!((report.entry_accuracy() - 1.0 / 3.0).abs() < 1e-9);
        assert!((report.block_accuracy() - 0.5).abs() < 1e-9);
        assert!((report.count_hit_rate() - 2.0 / 3.0).abs() < 1e-9);
        assert!((report.field_hit_rate(report.field_hits.command) - 0.75).abs() < 1e-9);
        assert!((report.field_hit_rate(report.field_hits.exit_code) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn empty_corpus_is_zero_not_panic() {
        let report = evaluate(&[]);
        assert_eq!(report.entry_accuracy(), 0.0);
        assert_eq!(report.block_accuracy(), 0.0);
        assert_eq!(report.count_hit_rate(), 0.0);
    }
}
