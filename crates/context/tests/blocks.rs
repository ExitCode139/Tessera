use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use context::blocks::BlockAssembler;
use context::osc133::Osc133Parser;
use session::SessionEvent;

/// 可控时钟：以 Arc<AtomicU64>（纳秒，自 UNIX_EPOCH）为 backing，返回闭包 + 控制句柄。
fn controlled_clock() -> (
    impl Fn() -> SystemTime + Send + Sync + 'static,
    Arc<AtomicU64>,
) {
    let ns = Arc::new(AtomicU64::new(0));
    let ns2 = Arc::clone(&ns);
    (
        move || UNIX_EPOCH + Duration::from_nanos(ns2.load(Ordering::SeqCst)),
        ns,
    )
}

/// bash 风格 prompt 装饰：`<cwd> $ `（集成脚本 PS1='\w \$ '）。
fn prompt(cwd: &str) -> Vec<u8> {
    format!("{cwd} $ ").into_bytes()
}

/// 完整 BEL 终止标记。`kind` 为标记字母（`b'A'` 等）——须 `as char` 格式化，
/// 否则 u8 经 `{}` 渲染成十进制数（`66` 而非 `B`）。
fn mark(kind: u8) -> Vec<u8> {
    format!("\x1b]133;{}\x07", kind as char).into_bytes()
}
fn mark_d(code: i32) -> Vec<u8> {
    format!("\x1b]133;D;{code}\x07").into_bytes()
}

/// 组装一个"真实"命令块字节流（echo 在 A→B prompt 段内，B→C 为输出）：
/// A <cwd> $ <cmd>\r\n B <output> C D;<rc>
fn real_block(cwd: &str, cmd: &str, output: &str, rc: i32) -> Vec<u8> {
    let mut v = mark(b'A');
    v.extend(prompt(cwd));
    v.extend_from_slice(format!("{cmd}\r\n").as_bytes());
    v.extend_from_slice(&mark(b'B'));
    v.extend_from_slice(output.as_bytes());
    v.extend_from_slice(&mark(b'C'));
    v.extend_from_slice(&mark_d(rc));
    v
}

// ---------------------------------------------------------------------------
// brief Step 1 的四个测试（前三个逐字，第四个按注释实现）
// ---------------------------------------------------------------------------

/// brief Step 1（逐字）：单命令流 → 1 块，command="ls"，exit=Some(0)，structured。
#[test]
fn splits_marked_stream_into_one_block() {
    let stream =
        b"\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07f1\nf2\x1b]133;D;0\x07\x1b]133;A\x07$ "
            .to_vec();
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "ls");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert!(blocks[0].structured);
}

/// brief Step 1：同一字节流按 3 字节分块喂入，结果与整块一致（跨 chunk 安全，
/// 组装器层面）。比较结构字段（command/exit/structured），避开时钟相关的
/// duration/timestamp 非确定性。
#[test]
fn marker_split_across_chunks_is_safe() {
    let stream = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07f1\n\x1b]133;D;0\x07".to_vec();

    let whole = {
        let mut p = Osc133Parser::new();
        BlockAssembler::new().feed_all(&mut p, &stream)
    };
    let chunked = {
        let mut p = Osc133Parser::new();
        let mut asm = BlockAssembler::new();
        let mut acc = Vec::new();
        for chunk in stream.chunks(3) {
            acc.extend(asm.feed_all(&mut p, chunk));
        }
        acc
    };

    assert_eq!(whole.len(), chunked.len(), "chunking changed block count");
    for (w, c) in whole.iter().zip(&chunked) {
        assert_eq!(w.command, c.command);
        assert_eq!(w.exit_code, c.exit_code);
        assert_eq!(w.structured, c.structured);
    }
}

/// brief Step 1（逐字 + Review Focus 1）：无标记全屏 TUI 风格流（含 CSI 清屏/
/// 光标序列）→ 非空、全部 structured=false 退化块，绝不伪造结构（§4.5(5)）。
#[test]
fn unmarked_stream_degrades_to_unstructured() {
    let stream = b"vim file\x1b[2J\x1b[H\x1b[1;1H".to_vec(); // 全屏 TUI 风格输出
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert!(!blocks.is_empty());
    assert!(blocks.iter().all(|b| !b.structured)); // Review Focus 1
}

/// brief Step 1：多行命令 → 单块，command 含换行（边界不切碎多行命令）。
#[test]
fn multiline_command_is_one_block() {
    // 合成模型：命令文本在 B→C 段（与 splits_marked_stream 一致），含换行。
    let cmd = "for i in 1 2; do\n echo $i\n done\n";
    let mut stream = Vec::new();
    stream.extend_from_slice(&mark(b'A'));
    stream.extend_from_slice(b"$ ");
    stream.extend_from_slice(&mark(b'B'));
    stream.extend_from_slice(cmd.as_bytes());
    stream.extend_from_slice(&mark(b'C'));
    stream.extend_from_slice(&mark_d(0));

    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks.len(), 1, "multiline command must stay one block");
    assert!(
        blocks[0].command.contains('\n'),
        "command must retain internal newlines: {:?}",
        blocks[0].command
    );
    assert!(blocks[0].structured);
}

// ---------------------------------------------------------------------------
// 双模型：真实流（echo 在 A→B 段内）
// ---------------------------------------------------------------------------

/// 真实流：命令 echo 在 A→B prompt 段（B 之前），B→C 为输出。组装器须识别
/// echo 为 command、B→C 为 output（Task 3 报告 §7#2："expect noise between
/// markers (PTY echo of typed input)"）。
#[test]
fn realistic_stream_echo_before_b_extracts_command() {
    let stream = real_block("/home/dev/proj", "git status", "On branch main\n", 0);
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "git status");
    assert_eq!(blocks[0].output, "On branch main\n");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert!(blocks[0].structured);
}

/// cwd 从 prompt 装饰提取（第一个 "$ " 之前、去尾随空白）。
#[test]
fn cwd_extracted_from_prompt_decoration() {
    let stream = real_block("/home/dev/proj", "ls", "f1\nf2\n", 0);
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks[0].cwd.as_deref(), Some("/home/dev/proj"));

    // ~ 缩写（zsh %~ / bash \w 在 home 下）。
    let stream = real_block("~/proj", "ls", "", 0);
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks[0].cwd.as_deref(), Some("~/proj"));
}

/// 含空格的 cwd 也能提取（"第一个 $ /# 之前" 启发式优于 "按空白切 token"）。
#[test]
fn cwd_with_spaces_extracted() {
    let stream = real_block("/home/my docs/proj", "ls", "", 0);
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks[0].cwd.as_deref(), Some("/home/my docs/proj"));
}

/// 非零退出码捕获。
#[test]
fn nonzero_exit_code_captured() {
    let stream = real_block("/tmp", "false", "", 1);
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks[0].exit_code, Some(1));

    let stream = real_block("/tmp", "kill -9 $$", "", 137);
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks[0].exit_code, Some(137));
}

/// cd 后执行：第二块的 cwd 反映新目录（cwd 变更）。
#[test]
fn cd_then_execute_cwd_updates() {
    let mut stream = real_block("/home/dev", "cd proj", "", 0);
    stream.extend_from_slice(&real_block("/home/dev/proj", "ls", "a\n", 0));
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].cwd.as_deref(), Some("/home/dev"));
    assert_eq!(blocks[1].cwd.as_deref(), Some("/home/dev/proj"));
}

/// 快速连续命令（Review Focus 2）：边界不粘连、不误切。两个命令背靠背 →
/// 恰好 2 块，command/output 各归其位。
#[test]
fn rapid_consecutive_commands_not_glued() {
    let mut stream = real_block("/tmp", "echo a", "a\n", 0);
    stream.extend_from_slice(&real_block("/tmp", "echo b", "b\n", 0));
    stream.extend_from_slice(&real_block("/tmp", "echo c", "c\n", 0));
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks.len(), 3, "consecutive commands must not glue");
    let cmds: Vec<&str> = blocks.iter().map(|b| b.command.as_str()).collect();
    assert_eq!(cmds, vec!["echo a", "echo b", "echo c"]);
    let outs: Vec<&str> = blocks.iter().map(|b| b.output.as_str()).collect();
    assert_eq!(outs, vec!["a\n", "b\n", "c\n"]);
}

// ---------------------------------------------------------------------------
// 时钟注入 + 退化切片 + 时间戳
// ---------------------------------------------------------------------------

/// 注入时钟：duration_ms 与 timestamp 由时钟决定（确定性）。
/// R11 锚点：按 **B（命令开始）边界**分块——首段（A→B）在 t=0 喂入
/// （started=B=t0），尾段（C→D）在 t=1.5s 喂入 → duration = D − B = 1500ms。
#[test]
fn injected_clock_drives_duration_and_timestamp() {
    let (clock, ns) = controlled_clock();
    let mut asm = BlockAssembler::with_clock(clock);
    let mut p = Osc133Parser::new();

    // t=0：A + prompt + 命令 echo + B（命令开始）→ started = B = t0。
    let head = {
        let mut v = mark(b'A');
        v.extend(prompt("/tmp"));
        v.extend_from_slice(b"sleep 1\r\n");
        v.extend_from_slice(&mark(b'B'));
        v
    };
    let _ = asm.feed_all(&mut p, &head);

    ns.store(1_500_000_000, Ordering::SeqCst); // +1.5s

    // t=1.5s：输出 + C + D → 块完成，duration = D − B = 1500ms。
    let tail = {
        let mut v = b"done\n".to_vec();
        v.extend_from_slice(&mark(b'C'));
        v.extend_from_slice(&mark_d(0));
        v
    };
    let blocks = asm.feed_all(&mut p, &tail);

    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].duration_ms,
        Some(1500),
        "duration = D − B（注入时钟）"
    );
    // timestamp = 命令开始 B 时刻（t=0 = epoch 0）。
    assert_eq!(
        blocks[0].timestamp.as_deref(),
        Some("1970-01-01T00:00:00Z"),
        "timestamp = B（命令开始）时刻"
    );
}

/// R11：duration 锚点 = B（命令开始）→ D（退出），**排除 A→B 的用户键入延迟**。
/// A@t=0、B@t=1s（键入 1s）、C/D@t=1.8s → duration = D − B = 800ms
/// （若仍 A 锚点会得到 1800ms）。
#[test]
fn duration_anchored_at_b_excludes_typing_latency() {
    let (clock, ns) = controlled_clock();
    let mut asm = BlockAssembler::with_clock(clock);
    let mut p = Osc133Parser::new();

    // t=0：A（prompt 开始）——用户开始键入，键入延迟自此。
    let a_part = {
        let mut v = mark(b'A');
        v.extend(prompt("/tmp"));
        v
    };
    let _ = asm.feed_all(&mut p, &a_part);

    // t=1s：键入完成 → 命令 echo + B（命令开始）→ started = B = 1s。
    ns.store(1_000_000_000, Ordering::SeqCst);
    let b_part = {
        let mut v = b"sleep 1\r\n".to_vec();
        v.extend_from_slice(&mark(b'B'));
        v
    };
    let _ = asm.feed_all(&mut p, &b_part);

    // t=1.8s：执行完成 → C + D → duration = D − B = 800ms。
    ns.store(1_800_000_000, Ordering::SeqCst);
    let cd_part = {
        let mut v = b"done\n".to_vec();
        v.extend_from_slice(&mark(b'C'));
        v.extend_from_slice(&mark_d(0));
        v
    };
    let blocks = asm.feed_all(&mut p, &cd_part);

    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].duration_ms,
        Some(800),
        "duration = D.timestamp − B.timestamp = 800ms；A→B 键入延迟（1000ms）须排除（A 锚点会给 1800ms）"
    );
}

/// R11：退化/未结构化块**不宣称执行时长**（duration_ms=None）——无 B 标记，
/// "执行时长"对其无意义。时钟置 0 以区分 None 与 Some(0)（防回退到 elapsed）。
#[test]
fn degraded_block_has_no_duration() {
    let (clock, _ns) = controlled_clock(); // t=0：若回退 elapsed 会得 Some(0)
    let mut asm = BlockAssembler::with_clock(clock);
    let mut p = Osc133Parser::new();

    let blocks = asm.feed_all(&mut p, b"vim file\x1b[2J\x1b[H");
    assert_eq!(blocks.len(), 1);
    assert!(!blocks[0].structured);
    assert_eq!(blocks[0].duration_ms, None, "退化块不宣称执行时长（R11）");
}

/// 退化切片（≥2s 无标记 → 新块）：流式 push，间隔 ≥2s 把未标记累积切成
/// 多个 structured=false 块。
#[test]
fn degraded_slice_on_time_gap() {
    let (clock, ns) = controlled_clock();
    let mut asm = BlockAssembler::with_clock(clock);
    let pane = "pane-1".to_string();

    // t=0：喂未标记文本 → 累积，不发出。
    let b1 = asm.push(SessionEvent::Output {
        pane: pane.clone(),
        bytes: b"vim ".to_vec(),
    });
    assert!(b1.is_empty(), "still accumulating, no block yet");

    // 推进到 t=3s（≥2s 无标记）→ 再喂触发切片。
    ns.store(3_000_000_000, Ordering::SeqCst);
    let b2 = asm.push(SessionEvent::Output {
        pane: pane.clone(),
        bytes: b"file".to_vec(),
    });
    assert_eq!(b2.len(), 1, "gap >= 2s must flush degraded block");
    assert!(!b2[0].structured);
    assert_eq!(b2[0].pane, "pane-1");

    // t=3s 再喂（间隔 0 < 2s）→ 继续累积，不发出。
    let b3 = asm.push(SessionEvent::Output {
        pane,
        bytes: b" more".to_vec(),
    });
    assert!(b3.is_empty(), "gap < 2s must not flush");
}

/// 未标记累积遇到首个标记（A）→ 先前文本切成退化块，新块结构化。
#[test]
fn unmarked_text_before_marker_becomes_degraded_block() {
    let mut stream = b"boot noise\x1b[2J".to_vec();
    stream.extend_from_slice(&mark(b'A'));
    stream.extend_from_slice(b"$ ");
    stream.extend_from_slice(&mark(b'B'));
    stream.extend_from_slice(b"ls");
    stream.extend_from_slice(&mark(b'C'));
    stream.extend_from_slice(&mark_d(0));

    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    // 第一块：boot noise（退化）；第二块：ls（结构化）。
    assert_eq!(blocks.len(), 2);
    assert!(!blocks[0].structured, "boot noise degrades");
    assert!(blocks[1].structured, "ls is structured");
    assert_eq!(blocks[1].command, "ls");
}

/// pane 归属：push 路径下块的 pane 来自 Output 事件（feed_all 批量路径无
/// SessionEvent，pane 取组装器当前值，缺省空串——见 blocks.rs 文档）。
#[test]
fn pane_assigned_from_event() {
    let mut asm = BlockAssembler::new();
    let stream = real_block("/tmp", "ls", "x\n", 0);
    let blocks = asm.push(SessionEvent::Output {
        pane: "pane-42".to_string(),
        bytes: stream,
    });
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].pane, "pane-42");
}

/// R10（lossless）：单个 `Output` 事件完成**多块**（快速连续命令落在同一 read）
/// → push 返回**全部**块，不丢失（旧签名 `Option` 只返回最后一个，丢弃前面的块）。
#[test]
fn push_returns_all_completed_blocks() {
    let mut asm = BlockAssembler::new();
    // 一个事件内含两个完整命令块（echo a → echo b）。
    let mut stream = real_block("/tmp", "echo a", "a\n", 0);
    stream.extend_from_slice(&real_block("/tmp", "echo b", "b\n", 1));

    let blocks = asm.push(SessionEvent::Output {
        pane: "pane-1".to_string(),
        bytes: stream,
    });
    assert_eq!(
        blocks.len(),
        2,
        "push 必须返回全部完成块（lossless，R10）——旧 Option 签名会丢失第一块"
    );
    assert_eq!(blocks[0].command, "echo a");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert_eq!(blocks[1].command, "echo b");
    assert_eq!(blocks[1].exit_code, Some(1));
}
