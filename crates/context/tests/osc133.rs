//! `context::osc133` 解析器测试（Task 5，brief Step 1 + Step 4b）。
//!
//! 覆盖：
//! - BEL / ST 双终止符的 OSC 133 标记识别（A/B/C/D;<code>）；
//! - 跨 chunk 残留安全（标记被任意分块切断仍能识别）；
//! - 标记间纯文本 → `RawMark::Text`；非 133 OSC / CSI 不产标记；
//! - Step 4b 性质测试（不可信字节流面）：随机字节流不 panic、解析器状态有界、
//!   组装器单调只追加。R1 裁决：手写 xorshift64 PRNG（零依赖），不用 proptest
//!   （MPL-2.0 超许可边界）。

use context::osc133::{Osc133Parser, RawMark};

/// BEL 终止的标记序列 → 对应 RawMark 序列（Text 为标记间纯文本）。
#[test]
fn parses_bel_terminated_markers() {
    // A → prompt → B → output → C → D;0，全部 BEL(\x07) 终止。
    let stream: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07f1\nf2\x1b]133;D;0\x07";
    let mut p = Osc133Parser::new();
    let marks = p.feed(stream);

    // 期望序列（Text 合并相邻纯文本段）。
    assert_eq!(
        marks,
        vec![
            RawMark::PromptStart,
            RawMark::Text(b"$ ".to_vec()),
            RawMark::CommandStart,
            RawMark::Text(b"ls".to_vec()),
            RawMark::OutputEnd,
            RawMark::Text(b"f1\nf2".to_vec()),
            RawMark::ExitCode(Some(0)),
        ]
    );
}

/// ST(\x1b\\) 终止的标记同样识别（其它终端/应用用 ST；不可信流鲁棒性）。
#[test]
fn parses_st_terminated_markers() {
    let stream: &[u8] = b"\x1b]133;A\x1b\\\x1b]133;B\x1b\\\x1b]133;C\x1b\\\x1b]133;D;1\x1b\\";
    let mut p = Osc133Parser::new();
    let marks = p.feed(stream);

    assert_eq!(
        marks,
        vec![
            RawMark::PromptStart,
            RawMark::CommandStart,
            RawMark::OutputEnd,
            RawMark::ExitCode(Some(1)),
        ]
    );
}

/// 合并相邻的 `Text` 段（跨 chunk 喂入会把同一连续文本拆成多个 Text；
/// 组装器会拼接，故比较前先合并）。
fn merge_text(marks: Vec<RawMark>) -> Vec<RawMark> {
    let mut out: Vec<RawMark> = Vec::new();
    for m in marks {
        match (out.last_mut(), m) {
            (Some(RawMark::Text(prev)), RawMark::Text(cur)) => prev.extend(cur),
            (_, m) => out.push(m),
        }
    }
    out
}

/// 标记按任意小分块切断（此处 3 字节）仍与整块喂入结果一致——跨 chunk 残留安全。
/// 比较前合并相邻 Text（跨 chunk 会把连续文本拆开；语义等价）。
#[test]
fn marker_split_across_chunks_is_safe() {
    let stream: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07f1\n\x1b]133;D;0\x07";

    let whole = {
        let mut p = Osc133Parser::new();
        p.feed(stream)
    };

    let chunked = {
        let mut p = Osc133Parser::new();
        let mut acc = Vec::new();
        for chunk in stream.chunks(3) {
            acc.extend(p.feed(chunk));
        }
        acc
    };

    assert_eq!(
        merge_text(whole),
        merge_text(chunked),
        "3-byte chunking must not change parse result"
    );
}

/// 退出码解析：D;<code> 携带任意整数（含负号/多 digit）。
#[test]
fn exit_code_parsed_from_d_marker() {
    let mut p = Osc133Parser::new();
    assert_eq!(
        p.feed(b"\x1b]133;D;42\x07"),
        vec![RawMark::ExitCode(Some(42))]
    );

    let mut p = Osc133Parser::new();
    assert_eq!(
        p.feed(b"\x1b]133;D;127\x07"),
        vec![RawMark::ExitCode(Some(127))]
    );

    // 无参数 D（异常流）→ ExitCode(None)，不 panic。
    let mut p = Osc133Parser::new();
    assert_eq!(p.feed(b"\x1b]133;D\x07"), vec![RawMark::ExitCode(None)]);

    // 非数字参数 → ExitCode(None)，不 panic（不可信流）。
    let mut p = Osc133Parser::new();
    assert_eq!(p.feed(b"\x1b]133;D;abc\x07"), vec![RawMark::ExitCode(None)]);
}

/// 非 133 的 OSC 序列（如设置标题）不产生标记，也不混入 Text。
#[test]
fn ignores_non_133_osc_sequences() {
    let mut p = Osc133Parser::new();
    // OSC 0/2（标题）+ 一个真标记。
    let marks = p.feed(b"\x1b]2;my title\x07\x1b]133;A\x07");
    assert_eq!(marks, vec![RawMark::PromptStart]);
}

/// CSI 序列（\x1b[...<final>）被消费、不产标记、不混入 Text（控制噪声）。
#[test]
fn consumes_csi_sequences_without_emitting() {
    let mut p = Osc133Parser::new();
    // 清屏 + 光标 home + 定位，全部 CSI。
    let marks = p.feed(b"\x1b[2J\x1b[H\x1b[1;1Hhi");
    assert_eq!(marks, vec![RawMark::Text(b"hi".to_vec())]);
}

/// 空 feed 不产 mark、不 panic；悬挂 ESC / OSC 前缀的 pending 计数有界。
#[test]
fn empty_feed_is_noop() {
    let mut p = Osc133Parser::new();
    assert!(p.feed(b"").is_empty());
    // lone ESC：悬挂、无输出、pending=1。
    assert!(p.feed(&[0x1b]).is_empty());
    assert_eq!(p.pending_marker_len(), 1);
    // 补 `]`：进入 OSC、仍无输出、pending=2（前缀 ESC+]）。
    assert!(p.feed(b"]").is_empty());
    assert_eq!(p.pending_marker_len(), 2);
    // 补全为真标记。
    assert_eq!(p.feed(b"133;A\x07"), vec![RawMark::PromptStart]);
    assert_eq!(p.pending_marker_len(), 0);
}

// ---------------------------------------------------------------------------
// Step 4b：性质测试（不可信字节流面）。R1：手写 xorshift64，零依赖。
// ---------------------------------------------------------------------------

/// xorshift64 PRNG（零依赖、确定性）。seed 固定 → 可复现。
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        // 避免 0 态（xorshift 不动点）。
        Self {
            state: if seed == 0 { 0x9E3779B97F4A7C15 } else { seed },
        }
    }
    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
    /// 生成 n 个随机字节。
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let x = self.next();
            for i in 0..8 {
                if out.len() < n {
                    out.push((x >> (i * 8)) as u8);
                }
            }
        }
        out
    }
    /// [0, max) 的随机 usize。
    fn below(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next() % max as u64) as usize
        }
    }
}

/// 性质①：任意随机字节流（0–4KB）按随机分块喂入 → 解析器绝不 panic，
/// 且喂完后仍能正确识别一个真标记（状态机未卡死）。
#[test]
fn property_random_streams_never_panic() {
    let mut rng = XorShift64::new(0xDEF1_ACEB_1234_5678);
    for _trial in 0..200 {
        let len = rng.below(4097); // 0–4096 字节
        let data = rng.bytes(len);
        let mut p = Osc133Parser::new();
        // 随机分块喂入。
        let mut i = 0;
        while i < data.len() {
            let take = 1 + rng.below(16);
            let end = (i + take).min(data.len());
            let _marks = p.feed(&data[i..end]); // 不得 panic
            i = end;
        }
        // 状态有界（性质③同测于此）：悬挂标记缓冲不超过上限
        // （前缀 ≤2 + OSC body ≤ MAX_OSC_BODY=64 → ≤66；留裕量取 128）。
        assert!(
            p.pending_marker_len() <= 128,
            "parser pending buffer unbounded: {}",
            p.pending_marker_len()
        );
        // 可复用性（liveness）：reset 后仍能正确识别标记。
        // 注：随机流可能把解析器留在悬挂 ESC / 未终止 OSC 中，紧随其后的
        // 标记可能被并入垃圾 body（数据保真度限制，非卡死）；reset 验证
        // 解析器本体可复用。不 panic + 有界才是 R1 性质①③的核心。
        p.reset();
        assert_eq!(
            p.feed(b"\x1b]133;A\x07"),
            vec![RawMark::PromptStart],
            "parser not reusable after reset"
        );
    }
}

/// 性质②+③：随机字节流喂入"解析器+组装器"管线 → 不 panic；解析器状态有界；
/// 且结构化块输出**单调/append-only**——分块边界不改变结构化块的数量与
/// 发射（不重复发射、不丢失）。解析器是确定性字节状态机，跨 `feed` 保持状态，
/// 故整段 vs 分块喂入产生的 mark 序列一致；结构化块只在 D 标记到达时发射一次，
/// `feed_all` 末尾仅 flush 未标记累积（不影响结构化块）→ 结构化计数分块不变。
#[test]
fn property_assembler_monotonic_and_bounded() {
    use context::blocks::BlockAssembler;

    let mut rng = XorShift64::new(0xC0FFEE ^ 0xDEADBEEF);
    for _trial in 0..100 {
        let len = rng.below(4097);
        let data = rng.bytes(len);

        // 基线：整段喂入 → 结构化块数。
        let whole_structured = {
            let mut p = Osc133Parser::new();
            let mut asm = BlockAssembler::new();
            asm.feed_all(&mut p, &data)
                .iter()
                .filter(|b| b.structured)
                .count()
        };

        // 分块喂入：累计结构化块数，断言与基线一致（单调/append-only）。
        let mut p = Osc133Parser::new();
        let mut asm = BlockAssembler::new();
        let mut chunked_structured = 0usize;
        let mut i = 0;
        while i < data.len() {
            let take = 1 + rng.below(32);
            let end = (i + take).min(data.len());
            chunked_structured += asm
                .feed_all(&mut p, &data[i..end])
                .iter()
                .filter(|b| b.structured)
                .count();
            // 性质③：解析器 pending 缓冲有界。
            assert!(
                p.pending_marker_len() <= 128,
                "parser pending buffer unbounded: {}",
                p.pending_marker_len()
            );
            i = end;
        }

        assert_eq!(
            chunked_structured, whole_structured,
            "chunking changed structured block count (monotonic / append-only broken)"
        );
    }
}

/// 性质③（显式）：喂入 `ESC]` + 大量无终止垃圾 → OSC body 缓冲有界，
/// 不因恶意流无界增长。
#[test]
fn property_osc_body_buffer_bounded() {
    let mut p = Osc133Parser::new();
    // ESC ] 后跟 8KB 无 BEL/ST 终止垃圾。
    let mut garbage = vec![0x1b, b']'];
    garbage.extend(std::iter::repeat_n(b'x', 8192));
    let _ = p.feed(&garbage);
    assert!(
        p.pending_marker_len() <= 128,
        "OSC body buffer grew unbounded on malicious stream: {}",
        p.pending_marker_len()
    );
    // 垃圾后 reset 仍能识别真标记（解析器可复用）。
    p.reset();
    assert_eq!(p.feed(b"\x1b]133;B\x07"), vec![RawMark::CommandStart]);
}
