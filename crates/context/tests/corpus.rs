//! 识别准确率语料（Task 5，brief Step 5；Task 10 复用）。
//!
//! 语料 = ≥20 组真实 bash/zsh 命令序列。每组以 Rust 字节字面量构造字节流
//! （`stream`）+ 期望块（`expected`）。本文件的测试：
//!
//! - [`corpus_identification_accuracy`]：对每组跑 `Osc133Parser` +
//!   `BlockAssembler::feed_all`，比对实际块与期望块（command/cwd/exit_code/
//!   structured），计算**真实**识别准确率并断言 ≥ 90%。
//! - [`generate_corpus_json`]（`#[ignore]`）：把同一语料序列化为 JSON 落盘到
//!   `tests/eval/command_sequences/`（Task 10 消费的交付物）。Rust 数据是
//!   source of truth；JSON 由本生成器派生（`cargo test -p context --test
//!   corpus -- --ignored` 重新生成）。
//!
//! 语料构造方法学：真实流遵循 Task 3 契约 + PTY 实际行为——命令 echo 落在
//! A→B prompt 段（以 `\r\n` 结尾），B→C 为命令输出，C→D 间无内容；prompt
//! 装饰 `<cwd> $ `（bash/zsh 集成 PS1）。详见 `tests/eval/command_sequences/
//! README.md`。

use std::path::Path;

use context::blocks::BlockAssembler;
use context::osc133::Osc133Parser;

// ---------------------------------------------------------------------------
// 字节流构造助手（与 Task 3 标记契约一致；BEL 终止）
// ---------------------------------------------------------------------------

/// 完整 BEL 终止标记（`kind` 须 `as char` 格式化，否则 u8 渲染成十进制）。
fn mark(kind: u8) -> Vec<u8> {
    format!("\x1b]133;{}\x07", kind as char).into_bytes()
}
fn mark_d(code: i32) -> Vec<u8> {
    format!("\x1b]133;D;{code}\x07").into_bytes()
}

/// 真实流命令块：`A <prompt> <cmd>\r\n B <output> C D;<rc>`。
/// `prompt` 为完整 prompt 段前缀（装饰 + echo 之前），如 `"/home/dev $ "`。
fn block(prompt: &str, cmd: &str, output: &str, rc: i32) -> Vec<u8> {
    let mut v = mark(b'A');
    v.extend(prompt.as_bytes());
    v.extend_from_slice(format!("{cmd}\r\n").as_bytes());
    v.extend_from_slice(&mark(b'B'));
    v.extend_from_slice(output.as_bytes());
    v.extend_from_slice(&mark(b'C'));
    v.extend_from_slice(&mark_d(rc));
    v
}

/// bash/zsh 用户 prompt 装饰：`<cwd> $ `。
fn user_prompt(cwd: &str) -> String {
    format!("{cwd} $ ")
}
/// root prompt 装饰：`<cwd> # `。
fn root_prompt(cwd: &str) -> String {
    format!("{cwd} # ")
}

// ---------------------------------------------------------------------------
// 语料定义
// ---------------------------------------------------------------------------

/// 期望块（识别字段：command/cwd/exit_code/structured）。
#[derive(Debug, Clone)]
struct Expected {
    command: String,
    cwd: Option<String>,
    exit_code: Option<i32>,
    structured: bool,
}

/// 语料条目：字节流 + 期望块序列。
struct Case {
    id: &'static str,
    description: &'static str,
    stream: Vec<u8>,
    expected: Vec<Expected>,
}

/// 结构化块期望的便捷构造。
fn ok(command: &str, cwd: &str, rc: i32) -> Expected {
    Expected {
        command: command.to_string(),
        cwd: Some(cwd.to_string()),
        exit_code: Some(rc),
        structured: true,
    }
}
/// 退化块期望（无命令/cwd/退出码）。
fn degraded() -> Expected {
    Expected {
        command: String::new(),
        cwd: None,
        exit_code: None,
        structured: false,
    }
}

fn corpus() -> Vec<Case> {
    let mut cases = Vec::new();
    let mut add = |id, description, stream, expected| {
        cases.push(Case {
            id,
            description,
            stream,
            expected,
        });
    };

    // -- 简单命令 -----------------------------------------------------------
    add(
        "simple-ls",
        "ls in a project dir",
        block(&user_prompt("/home/dev/proj"), "ls", "f1\nf2\n", 0),
        vec![ok("ls", "/home/dev/proj", 0)],
    );
    add(
        "pwd",
        "pwd prints cwd",
        block(&user_prompt("/home/dev/proj"), "pwd", "/home/dev/proj\n", 0),
        vec![ok("pwd", "/home/dev/proj", 0)],
    );
    add(
        "git-status",
        "git status",
        block(
            &user_prompt("/home/dev/repo"),
            "git status",
            "On branch main\nnothing to commit\n",
            0,
        ),
        vec![ok("git status", "/home/dev/repo", 0)],
    );
    add(
        "make",
        "make with build output",
        block(
            &user_prompt("/home/dev/proj"),
            "make",
            "cc main.c -o main\ncc util.c -o util.o\n",
            0,
        ),
        vec![ok("make", "/home/dev/proj", 0)],
    );

    // -- 非零退出码 ---------------------------------------------------------
    add(
        "false-rc1",
        "false exits 1",
        block(&user_prompt("/tmp"), "false", "", 1),
        vec![ok("false", "/tmp", 1)],
    );
    add(
        "grep-no-match-rc1",
        "grep no match exits 1",
        block(&user_prompt("/tmp"), "grep foo empty.txt", "", 1),
        vec![ok("grep foo empty.txt", "/tmp", 1)],
    );
    add(
        "ls-missing-rc2",
        "ls on missing file exits 2 with stderr-ish output",
        block(
            &user_prompt("/tmp"),
            "ls nonexistent",
            "ls: cannot access 'nonexistent': No such file or directory\n",
            2,
        ),
        vec![ok("ls nonexistent", "/tmp", 2)],
    );
    add(
        "sigkill-rc137",
        "kill -9 exits 137",
        block(&user_prompt("/tmp"), "kill -9 4242", "", 137),
        vec![ok("kill -9 4242", "/tmp", 137)],
    );

    // -- cwd 变更 / cd 后执行 ----------------------------------------------
    add(
        "cd-then-ls",
        "cd proj then ls: two blocks, cwd updates",
        [
            block(&user_prompt("/home/dev"), "cd proj", "", 0),
            block(&user_prompt("/home/dev/proj"), "ls", "a\nb\n", 0),
        ]
        .concat(),
        vec![ok("cd proj", "/home/dev", 0), ok("ls", "/home/dev/proj", 0)],
    );
    add(
        "cd-up-then-pwd",
        "cd .. then pwd: cwd changes upward",
        [
            block(&user_prompt("/home/dev/proj"), "cd ..", "", 0),
            block(&user_prompt("/home/dev"), "pwd", "/home/dev\n", 0),
        ]
        .concat(),
        vec![ok("cd ..", "/home/dev/proj", 0), ok("pwd", "/home/dev", 0)],
    );

    // -- 多行命令 / heredoc -------------------------------------------------
    add(
        "multiline-for-loop",
        "multi-line for loop is one block, command keeps newlines",
        block(
            &user_prompt("/home/dev"),
            "for i in 1 2; do\n echo $i\n done",
            "1\n2\n",
            0,
        ),
        vec![ok("for i in 1 2; do\n echo $i\n done", "/home/dev", 0)],
    );
    add(
        "heredoc-cat",
        "heredoc: multi-line echo, one block",
        block(
            &user_prompt("/home/dev"),
            "cat <<EOF\nhello\nEOF",
            "hello\n",
            0,
        ),
        vec![ok("cat <<EOF\nhello\nEOF", "/home/dev", 0)],
    );

    // -- 快速连续命令 -------------------------------------------------------
    add(
        "rapid-three-commands",
        "three commands back-to-back: three blocks, not glued",
        [
            block(&user_prompt("/tmp"), "echo a", "a\n", 0),
            block(&user_prompt("/tmp"), "echo b", "b\n", 0),
            block(&user_prompt("/tmp"), "echo c", "c\n", 0),
        ]
        .concat(),
        vec![
            ok("echo a", "/tmp", 0),
            ok("echo b", "/tmp", 0),
            ok("echo c", "/tmp", 0),
        ],
    );

    // -- 其它真实命令 -------------------------------------------------------
    add(
        "mkdir-p",
        "mkdir -p nested",
        block(&user_prompt("/home/dev"), "mkdir -p a/b/c", "", 0),
        vec![ok("mkdir -p a/b/c", "/home/dev", 0)],
    );
    add(
        "cargo-build",
        "cargo build with output",
        block(
            &user_prompt("/home/dev/repo"),
            "cargo build",
            "   Compiling tessera v0.0.0\n    Finished dev profile\n",
            0,
        ),
        vec![ok("cargo build", "/home/dev/repo", 0)],
    );
    add(
        "echo-quoted",
        "echo with quotes",
        block(
            &user_prompt("/home/dev"),
            "echo \"hello world\"",
            "hello world\n",
            0,
        ),
        vec![ok("echo \"hello world\"", "/home/dev", 0)],
    );
    add(
        "pipeline",
        "piped command",
        block(
            &user_prompt("/home/dev"),
            "cat file | grep x | wc -l",
            "3\n",
            0,
        ),
        vec![ok("cat file | grep x | wc -l", "/home/dev", 0)],
    );
    add(
        "empty-output-cd",
        "cd produces no output",
        block(&user_prompt("/home/dev/proj"), "cd ..", "", 0),
        vec![ok("cd ..", "/home/dev/proj", 0)],
    );

    // -- zsh（~ 缩写 cwd）--------------------------------------------------
    add(
        "zsh-tilde-ls",
        "zsh prompt with ~ cwd",
        block(&user_prompt("~/proj"), "ls", "src\nCargo.toml\n", 0),
        vec![ok("ls", "~/proj", 0)],
    );
    add(
        "zsh-home-ls",
        "zsh at home (~ cwd)",
        block(&user_prompt("~"), "ls", "Downloads\nDocuments\n", 0),
        vec![ok("ls", "~", 0)],
    );
    add(
        "zsh-git-commit",
        "zsh git commit",
        block(
            &user_prompt("~/repo"),
            "git commit -m msg",
            "[main 1a2b3c4] msg\n 1 file changed\n",
            0,
        ),
        vec![ok("git commit -m msg", "~/repo", 0)],
    );

    // -- root prompt (#) ----------------------------------------------------
    add(
        "root-apt",
        "root prompt with # suffix",
        block(
            &root_prompt("/root"),
            "apt-get install -y curl",
            "Reading package lists\n",
            0,
        ),
        vec![ok("apt-get install -y curl", "/root", 0)],
    );

    // -- 全屏 TUI 退化（Review Focus 1）------------------------------------
    add(
        "tui-vim-degraded",
        "vim full-screen output, no markers -> degraded block",
        b"vim file\x1b[2J\x1b[H\x1b[1;1Hthe quick brown fox".to_vec(),
        vec![degraded()],
    );
    add(
        "tui-htop-degraded",
        "htop heavy CSI redraw, no markers -> degraded block",
        b"\x1b[2J\x1b[H\x1b[1;1H\x1b[K\x1b[?25lhtop ui\x1b[?25h\x1b[10;1H".to_vec(),
        vec![degraded()],
    );

    cases
}

// ---------------------------------------------------------------------------
// 准确率测试（真实数字）
// ---------------------------------------------------------------------------

/// 一个实际块是否与期望块"识别一致"（command/cwd/exit_code/structured）。
fn block_matches(b: &context::CommandBlock, e: &Expected) -> bool {
    b.command == e.command
        && b.cwd == e.cwd
        && b.exit_code == e.exit_code
        && b.structured == e.structured
}

/// 对全语料跑解析 + 组装，计算真实识别准确率并断言 ≥ 90%。
#[test]
fn corpus_identification_accuracy() {
    let cases = corpus();
    assert!(
        cases.len() >= 20,
        "corpus must have >= 20 entries, got {}",
        cases.len()
    );

    let mut correct_entries = 0usize;
    let mut total_expected_blocks = 0usize;
    let mut correct_blocks = 0usize;
    let mut mismatches = Vec::new();

    for case in &cases {
        let mut parser = Osc133Parser::new();
        let mut asm = BlockAssembler::new();
        let actual = asm.feed_all(&mut parser, &case.stream);

        total_expected_blocks += case.expected.len();
        let count_ok = actual.len() == case.expected.len();
        let mut entry_ok = count_ok;
        for (a, e) in actual.iter().zip(&case.expected) {
            if block_matches(a, e) {
                correct_blocks += 1;
            } else {
                entry_ok = false;
            }
        }
        if count_ok && entry_ok {
            correct_entries += 1;
        } else {
            mismatches.push((
                case.id,
                case.expected.clone(),
                actual
                    .iter()
                    .map(|b| (b.command.clone(), b.cwd.clone(), b.exit_code, b.structured))
                    .collect::<Vec<_>>(),
            ));
        }
    }

    let entry_accuracy = correct_entries as f64 / cases.len() as f64;
    let block_accuracy = correct_blocks as f64 / total_expected_blocks as f64;
    eprintln!(
        "corpus: {} entries / {} expected blocks | ENTRY accuracy = {:.1}% | BLOCK accuracy = {:.1}%",
        cases.len(),
        total_expected_blocks,
        entry_accuracy * 100.0,
        block_accuracy * 100.0
    );
    for (id, exp, got) in &mismatches {
        eprintln!("  MISMATCH [{id}]\n    expected: {exp:?}\n    got:      {got:?}");
    }

    assert!(
        entry_accuracy >= 0.90,
        "entry identification accuracy {:.1}% < 90% ({} mismatches)",
        entry_accuracy * 100.0,
        mismatches.len()
    );
}

// ---------------------------------------------------------------------------
// JSON 交付物生成（Task 10 消费）——`#[ignore]`，手动运行：
//   cargo test -p context --test corpus -- --ignored
// ---------------------------------------------------------------------------

/// 把语料序列化为 per-case JSON 文件 + 写入目录。Rust 数据是 source of
/// truth；本生成器派生 JSON（与准确率测试同一数据，保证一致）。
#[test]
#[ignore = "generates the JSON corpus deliverable; run with --ignored"]
fn generate_corpus_json() {
    let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/eval/command_sequences");
    std::fs::create_dir_all(&out_dir).expect("create corpus dir");

    for case in corpus() {
        let stream = String::from_utf8_lossy(&case.stream);
        let mut json = String::new();
        json.push_str("{\n");
        json.push_str(&format!("  \"id\": {},\n", json_string(case.id)));
        json.push_str(&format!(
            "  \"description\": {},\n",
            json_string(case.description)
        ));
        json.push_str(&format!("  \"stream\": {},\n", json_string(&stream)));
        json.push_str("  \"expected\": {\n");
        json.push_str(&format!("    \"block_count\": {},\n", case.expected.len()));
        json.push_str("    \"blocks\": [\n");
        for (i, e) in case.expected.iter().enumerate() {
            json.push_str("      {\n");
            json.push_str(&format!(
                "        \"command\": {},\n",
                json_string(&e.command)
            ));
            json.push_str(&format!(
                "        \"cwd\": {},\n",
                match &e.cwd {
                    Some(c) => json_string(c),
                    None => "null".to_string(),
                }
            ));
            json.push_str(&format!(
                "        \"exit_code\": {},\n",
                match e.exit_code {
                    Some(rc) => rc.to_string(),
                    None => "null".to_string(),
                }
            ));
            json.push_str(&format!("        \"structured\": {}\n", e.structured));
            json.push_str(if i + 1 < case.expected.len() {
                "      },\n"
            } else {
                "      }\n"
            });
        }
        json.push_str("    ]\n");
        json.push_str("  }\n");
        json.push_str("}\n");

        let path = out_dir.join(format!("{}.json", case.id));
        std::fs::write(&path, json).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }
    eprintln!(
        "wrote {} corpus JSON files to {}",
        corpus().len(),
        out_dir.display()
    );
}

/// JSON 字符串字面量转义（控制字符 → `\uXXXX`；`"`/`\`/换行特判）。
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
