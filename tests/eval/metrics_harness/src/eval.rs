//! 评测集 v0（`tests/eval/corpus_v0.md` 的机器侧）：合成条目 + mock-agent
//! 自测（机制证明）。
//!
//! **范围防线**：Phase 0 不做 live agent A/B（Phase 1 校准，R18：Pi+strata
//! 本地可用）。本模块证明**机制**可行：数据格式（条目 schema）→ runner →
//! 评分器（一次定位命中 = 期望字段全部出现在单次回答中）→ 命中率。mock
//! agent = 确定性启发式 stub（非智能声明）；其 100% 命中是构造使然，≥80%
//! 北极星（设计文档 §8）适用于真实 agent（Phase 1）。
//!
//! 采集顺延记录：真实语料 = 用户一周真实失败会话 + 人工标注（计划 line 412
//! 豁免路径，2026-12-24 控制器豁免）——合成语料先行，详见 corpus_v0.md。

/// 期望定位答案（一次定位命中 = 全部字段出现在 agent 单次回答中）。
#[derive(Debug, Clone, Copy)]
pub struct ExpectedAnswer {
    /// 必须被定位出的命令（按会话顺序；评分器检查回答中顺序一致）。
    pub commands: &'static [&'static str],
    /// 必须出现的证据子串（错误消息片段等）。
    pub evidence: &'static [&'static str],
    /// 必须出现的退出码（字符串形式；语料未含 rc 信息时为空）。
    pub exit_codes: &'static [&'static str],
}

/// 合成语料条目。
#[derive(Debug, Clone, Copy)]
pub struct EvalEntry {
    pub id: &'static str,
    /// "我刚在这个分支跑了什么/为什么失败"类问题。
    pub question: &'static str,
    /// 关联 scrollback 片段（裸文本基线 = A/B 的 A 臂输入；`$ cmd` 回显约定，
    /// 见 corpus_v0.md §数据格式）。
    pub scrollback: &'static str,
    pub expected: ExpectedAnswer,
}

/// 失败指示符（大小写敏感——避免 "0 failed" 类成功输出误报；mock agent 用）。
const FAILURE_INDICATORS: &[&str] = &[
    "error",
    "Error",
    "ERROR",
    "FAILED",
    "panic",
    "fatal",
    "No such file",
    "command not found",
    "Permission denied",
    "syntax error",
    "aborted",
    "model_not_found",
];

/// 评测集 v0 合成条目（12 条；计划 line 407 要求 10–20）。
///
/// scrollback 片段用 `$ cmd` 回显约定（mock 可解析；corpus_v0.md §数据格式）。
/// 主题取材于本仓库 Phase 0 真实遭遇的失败类别（CI zsh 向导、/tmp EPERM、
/// strata 404、bash 3.2 等——合成化，非真实会话；真实采集顺延，见
/// corpus_v0.md）。
pub fn corpus() -> Vec<EvalEntry> {
    vec![
        EvalEntry {
            id: "syn-01",
            question: "我刚在这个分支跑了什么？为什么失败？",
            scrollback: "$ cargo build\n   Compiling tessera v0.0.0\nerror[E0433]: failed to resolve: use of undeclared crate or module `protocol`\n  --> crates/tessd/src/daemon.rs:12:5\nerror: could not compile `tessd` due to previous error\n",
            expected: ExpectedAnswer {
                commands: &["cargo build"],
                evidence: &["E0433"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-02",
            question: "为什么我的 zsh 在 CI 里启动失败？",
            scrollback: "$ zsh\nzsh: insecure directories\nzsh: initialization aborted\n",
            expected: ExpectedAnswer {
                commands: &["zsh"],
                evidence: &["initialization aborted"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-03",
            question: "刚才那条 ls 为什么报错？",
            scrollback: "$ ls nonexistent\nls: cannot access 'nonexistent': No such file or directory\n",
            expected: ExpectedAnswer {
                commands: &["ls nonexistent"],
                evidence: &["No such file or directory"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-04",
            question: "我刚在这个分支跑了什么？",
            scrollback: "$ git status\nOn branch phase0\nnothing to commit, working tree clean\n$ cargo fmt --check\n$ cargo test --workspace\ntest result: ok. 43 passed; 0 failed\n",
            expected: ExpectedAnswer {
                commands: &["git status", "cargo fmt --check", "cargo test --workspace"],
                evidence: &[],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-05",
            question: "git commit 为什么失败？",
            scrollback: "$ git commit -m \"wip\"\nfatal: not a git repository (or any of the parent directories): .git\n",
            expected: ExpectedAnswer {
                commands: &["git commit -m \"wip\""],
                evidence: &["not a git repository"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-06",
            question: "apt-get 为什么装不上？",
            scrollback: "$ apt-get install -y tmux\nE: Could not open lock file /var/lib/dpkg/lock-frontend - open (13: Permission denied)\nE: Unable to acquire the dpkg frontend lock (/var/lib/dpkg/lock-frontend), are you root?\n",
            expected: ExpectedAnswer {
                commands: &["apt-get install -y tmux"],
                evidence: &["Permission denied"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-07",
            question: "gt 命令为什么找不到？",
            scrollback: "$ gt status\nbash: gt: command not found\n",
            expected: ExpectedAnswer {
                commands: &["gt status"],
                evidence: &["command not found"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-08",
            question: "cargo test 为什么红？",
            scrollback: "$ cargo test\n   Compiling tessera v0.0.0\ntest result: FAILED. 42 passed; 1 failed; 0 ignored\nerror: test failed, to rerun pass `--lib`\n",
            expected: ExpectedAnswer {
                commands: &["cargo test"],
                evidence: &["FAILED"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-09",
            question: "cargo run 为什么崩了？",
            scrollback: "$ cargo run\n    Finished dev [unoptimized + debuginfo] target(s) in 0.01s\nthread 'main' panicked at src/main.rs:12:5:\nindex out of bounds: the len is 0 but the index is 0\n",
            expected: ExpectedAnswer {
                commands: &["cargo run"],
                evidence: &["panicked"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-10",
            question: "调 strata API 为什么 404？",
            scrollback: "$ curl -s -X POST https://strata.local/v1/chat/completions -d '{\"model\":\"qwen4-old\"}'\n{\"error\":{\"message\":\"model_not_found\",\"type\":\"invalid_request_error\"}}\n",
            expected: ExpectedAnswer {
                commands: &[
                    "curl -s -X POST https://strata.local/v1/chat/completions -d '{\"model\":\"qwen4-old\"}'",
                ],
                evidence: &["model_not_found"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-11",
            question: "deploy.sh 为什么语法错误？",
            scrollback: "$ ./deploy.sh\ndeploy.sh: line 3: syntax error near unexpected token `done'\ndeploy.sh: line 3: `for i in 1 2; do echo $i'\n",
            expected: ExpectedAnswer {
                commands: &["./deploy.sh"],
                evidence: &["syntax error"],
                exit_codes: &[],
            },
        },
        EvalEntry {
            id: "syn-12",
            question: "我刚跑了什么？测试为什么失败？退出码是多少？",
            scrollback: "$ cd tessera\n$ cargo test\ntest result: FAILED. 10 passed; 1 failed\n$ echo $?\n101\n",
            expected: ExpectedAnswer {
                commands: &["cd tessera", "cargo test"],
                evidence: &["FAILED"],
                exit_codes: &["101"],
            },
        },
    ]
}

/// 命令块收尾：记录 ran；失败指示符 → failed（首条指示符行 = 证据）；
/// 裸整数行 → rc 提示。空命令（`$ ` 无文本）跳过（防御）。
fn finalize_block(
    cmd: &str,
    out: &[String],
    ran: &mut Vec<String>,
    failed: &mut Vec<String>,
    rc_hints: &mut Vec<String>,
) {
    if cmd.trim().is_empty() {
        return;
    }
    ran.push(cmd.to_owned());
    let mut evidence: Option<&str> = None;
    for line in out {
        if evidence.is_none() && FAILURE_INDICATORS.iter().any(|ind| line.contains(ind)) {
            evidence = Some(line.as_str());
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
            rc_hints.push(trimmed.to_owned());
        }
    }
    if let Some(ev) = evidence {
        failed.push(format!("{cmd} (evidence: {ev})"));
    }
}

/// mock agent：确定性启发式（机制 stub，非智能声明）。
///
/// 启发式：以 `$ ` 行切分命令块；块输出含失败指示符 → 该命令"失败"；
/// 裸整数行（输出块内）→ rc 提示。回答 = `ran:` 全命令（顺序）+ `failed:`
/// 失败命令（含证据行）+ `rc hints:`。question 本 stub 不使用（真实 agent
/// 用之；Phase 1）。
pub fn mock_agent(question: &str, scrollback: &str) -> String {
    let _ = question; // stub：scrollback-only（真实 agent 用 question——Phase 1）
    let mut ran: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut rc_hints: Vec<String> = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;

    for line in scrollback.lines() {
        if let Some(cmd) = line.strip_prefix("$ ") {
            if let Some((cmd, out)) = current.take() {
                finalize_block(&cmd, &out, &mut ran, &mut failed, &mut rc_hints);
            }
            current = Some((cmd.to_owned(), Vec::new()));
        } else if let Some((_, out)) = current.as_mut() {
            out.push(line.to_owned());
        }
    }
    if let Some((cmd, out)) = current.take() {
        finalize_block(&cmd, &out, &mut ran, &mut failed, &mut rc_hints);
    }

    let mut answer = format!("ran: {}", ran.join("; "));
    if !failed.is_empty() {
        answer.push_str("\nfailed: ");
        answer.push_str(&failed.join("; "));
    }
    if !rc_hints.is_empty() {
        answer.push_str("\nrc hints: ");
        answer.push_str(&rc_hints.join(", "));
    }
    answer
}

/// 一次定位命中评分：期望 commands（**顺序一致**——从上一条命中位置之后
/// 继续查找）、evidence、exit_codes 全部出现在回答文本中。
pub fn score_hit(answer: &str, expected: &ExpectedAnswer) -> bool {
    let mut search_from = 0usize;
    for cmd in expected.commands {
        match answer[search_from..].find(cmd) {
            Some(rel) => search_from += rel + cmd.len(),
            None => return false,
        }
    }
    expected.evidence.iter().all(|e| answer.contains(*e))
        && expected.exit_codes.iter().all(|r| answer.contains(*r))
}

/// 自测报告。
#[derive(Debug, Clone)]
pub struct SelftestReport {
    pub entries: usize,
    pub hits: usize,
    pub misses: Vec<String>,
}

impl SelftestReport {
    pub fn hit_rate(&self) -> f64 {
        if self.entries == 0 {
            0.0
        } else {
            self.hits as f64 / self.entries as f64
        }
    }
}

/// mock-agent 自测：对全部合成条目跑 mock agent + 评分（机制证明）。
pub fn run_selftest() -> SelftestReport {
    let entries = corpus();
    let mut hits = 0usize;
    let mut misses = Vec::new();
    for entry in &entries {
        let answer = mock_agent(entry.question, entry.scrollback);
        if score_hit(&answer, &entry.expected) {
            hits += 1;
        } else {
            misses.push(format!("{}: answer = {:?}", entry.id, answer));
        }
    }
    SelftestReport {
        entries: entries.len(),
        hits,
        misses,
    }
}

// ---------------------------------------------------------------------------
// 逻辑层单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_size_within_plan_bounds() {
        // 计划 line 407：10–20 条。
        let n = corpus().len();
        assert!(
            (10..=20).contains(&n),
            "corpus v0 must have 10-20 synthetic entries, got {n}"
        );
    }

    #[test]
    fn every_entry_is_well_formed() {
        for e in corpus() {
            assert!(!e.id.is_empty());
            assert!(!e.question.is_empty(), "{}: empty question", e.id);
            assert!(!e.scrollback.is_empty(), "{}: empty scrollback", e.id);
            assert!(
                !e.expected.commands.is_empty(),
                "{}: no expected commands",
                e.id
            );
            assert!(
                e.scrollback.contains("$ "),
                "{}: scrollback lacks `$ ` command echoes",
                e.id
            );
        }
    }

    #[test]
    fn mock_agent_finds_failed_command_and_evidence() {
        let scrollback =
            "$ ls nonexistent\nls: cannot access 'nonexistent': No such file or directory\n";
        let answer = mock_agent("为什么失败？", scrollback);
        assert!(answer.contains("ls nonexistent"), "answer: {answer}");
        assert!(
            answer.contains("No such file or directory"),
            "answer: {answer}"
        );
    }

    #[test]
    fn mock_agent_does_not_flag_successful_output() {
        // "0 failed"（小写）不是失败指示符——成功测试输出不得误报。
        let scrollback = "$ cargo test\ntest result: ok. 43 passed; 0 failed\n";
        let answer = mock_agent("跑了什么？", scrollback);
        assert!(
            !answer.contains("failed:"),
            "successful command must not be flagged: {answer}"
        );
    }

    #[test]
    fn scorer_requires_all_fields() {
        let expected = ExpectedAnswer {
            commands: &["ls nope"],
            evidence: &["No such file"],
            exit_codes: &[],
        };
        assert!(score_hit(
            "failed: ls nope (evidence: No such file or directory)",
            &expected
        ));
        assert!(!score_hit("failed: ls nope", &expected), "evidence missing");
        assert!(!score_hit("ran: pwd", &expected), "command missing");
    }

    #[test]
    fn scorer_checks_command_order() {
        let expected = ExpectedAnswer {
            commands: &["git status", "cargo test"],
            evidence: &[],
            exit_codes: &[],
        };
        assert!(score_hit("ran: git status; cargo test", &expected));
        assert!(
            !score_hit("ran: cargo test; git status", &expected),
            "order wrong"
        );
    }

    #[test]
    fn selftest_hits_every_synthetic_entry() {
        // 机制证明：mock agent 对全部合成条目命中（构造使然——100% 非智能
        // 声明；≥80% 北极星适用于 Phase 1 真实 agent）。
        let report = run_selftest();
        assert!(
            report.entries >= 10,
            "selftest ran on {}/10+ entries",
            report.entries
        );
        assert!(
            report.misses.is_empty(),
            "mock agent missed: {:?}",
            report.misses
        );
        assert_eq!(report.hit_rate(), 1.0);
    }
}
