//! OSC 133 增量解析器（设计文档 §4.5(1)，Task 5）。
//!
//! 消费 shell integration（`session::integration`，Task 3）发出的标记字节流，
//! 产出 [`RawMark`] 序列供 [`crate::blocks::BlockAssembler`] 组装命令块。
//!
//! # 标记契约（Task 3 钉死；本解析器消费同一格式）
//!
//! | 标记 | 字节 | [`RawMark`] |
//! |---|---|---|
//! | prompt 开始 | `ESC]133;A` + 终止符 | `PromptStart` |
//! | 命令开始 | `ESC]133;B` + 终止符 | `CommandStart` |
//! | 输出结束 | `ESC]133;C` + 终止符 | `OutputEnd` |
//! | 退出码 | `ESC]133;D;<code>` + 终止符 | `ExitCode(Some/None)` |
//!
//! 终止符支持 **BEL（`\x07`）与 ST（`ESC \` = `\x1b\x5c`）两种**——Task 3 脚本
//! 只发 BEL，但其它终端/应用用 ST；对不可信流保持鲁棒。
//!
//! # 增量 / 跨 chunk 安全
//!
//! [`Osc133Parser::feed`] 可被任意分块调用：标记被切断时，未确认的字节留在
//! 内部 pending 缓冲，待后续字节补全终止符再判定。标记间纯文本以
//! [`RawMark::Text`] 增量发出（同一 feed 内连续文本合并为一个 Text；跨 feed
//! 可能拆成多个 Text，由组装器拼接）。
//!
//! # 不可信流鲁棒性（R1）
//!
//! - OSC body 缓冲有上限（[`MAX_OSC_BODY`]）：恶意流（`ESC]` + 无终止海量字节）
//!   不会无界增长；超限的 OSC 在终止符处被判为非标记、丢弃。
//! - CSI 序列（`ESC[...<final>`）逐字节消费、不缓冲，超过 [`MAX_CSI_BYTES`]
//!   未见终止即 resync（防未终止 CSI 吞掉后续整条流）。
//! - 任何字节序列都不 panic（性质测试 `tests/osc133.rs` 钉死）。

/// OSC body 缓冲上限：合法 133 标记 body ≤ 约 16 字节；超过此限必非标记，
/// 丢弃以界定内存（R1 性质③）。
const MAX_OSC_BODY: usize = 64;

/// CSI 序列最大字节数：超过仍未见终止字节即视为畸形、resync 回 Normal。
const MAX_CSI_BYTES: usize = 64;

/// 解析器从字节流识别出的原始事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawMark {
    /// prompt 开始（`ESC]133;A`）。其后文本为 prompt（含 cwd）。
    PromptStart,
    /// 命令开始（`ESC]133;B`）。Enter 后、执行前。
    CommandStart,
    /// 命令输出结束（`ESC]133;C`）。
    OutputEnd,
    /// 退出码（`ESC]133;D;<code>`）。`None` = D 无参数或参数非数字（异常流）。
    ExitCode(Option<i32>),
    /// 标记之间的纯文本（非标记、非转义序列的原始字节）。
    Text(Vec<u8>),
}

/// 解析器内部状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// 常规字节（累积 Text）。
    Normal,
    /// 已见 `ESC`，待下一字节判定（`]`→OSC，`[`→CSI）。
    Esc,
    /// OSC body 累积中（`ESC]` 后、终止符前）。
    Osc,
    /// OSC 内已见 `ESC`，待 `\` 判定 ST。
    OscSt,
    /// CSI 参数/中间字节累积中（`ESC[` 后、终止字节前）。
    Csi,
}

/// OSC 133 增量解析器。`new()` 创建；[`feed`](Self::feed) 喂字节、返回标记。
#[derive(Debug, Clone)]
pub struct Osc133Parser {
    state: State,
    /// OSC body（`ESC]` 与终止符之间的字节），有界 [`MAX_OSC_BODY`]。
    osc_body: Vec<u8>,
    /// OSC body 是否已超限（超限者终止时判为非标记）。
    osc_overflow: bool,
    /// 当前连续 Text 字节（feed 内合并；见 marker/末尾时发出）。
    text_run: Vec<u8>,
    /// CSI 已消费字节数（resync 用）。
    csi_count: usize,
}

impl Default for Osc133Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Osc133Parser {
    /// 创建空解析器。
    pub fn new() -> Self {
        Self {
            state: State::Normal,
            osc_body: Vec::new(),
            osc_overflow: false,
            text_run: Vec::new(),
            csi_count: 0,
        }
    }

    /// 清空内部状态（复用于新流/新 pane）。
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// 当前为"未完成标记"缓冲的字节数（pending OSC body + 前缀；CSI 不缓冲
    /// 故不计）。供性质测试断言内存有界（R1 性质③）与调试。
    pub fn pending_marker_len(&self) -> usize {
        match self.state {
            State::Normal | State::Csi => 0,
            State::Esc => 1,
            State::Osc | State::OscSt => 2 + self.osc_body.len(),
        }
    }

    /// 喂入字节，返回本次识别出的 [`RawMark`]（增量、跨 chunk 安全）。
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<RawMark> {
        let mut out = Vec::new();
        for &b in bytes {
            // 内层循环处理"当前字节需重新判定状态"的情形（reprocess）。
            let mut pending = Some(b);
            while let Some(byte) = pending {
                match self.state {
                    State::Normal => {
                        if byte == 0x1b {
                            self.flush_text(&mut out);
                            self.state = State::Esc;
                        } else {
                            self.text_run.push(byte);
                        }
                        pending = None;
                    }
                    State::Esc => match byte {
                        b']' => {
                            self.osc_body.clear();
                            self.osc_overflow = false;
                            self.state = State::Osc;
                            pending = None;
                        }
                        b'[' => {
                            self.csi_count = 0;
                            self.state = State::Csi;
                            pending = None;
                        }
                        _ => {
                            // ESC 非 OSC/CSI 起始：作 Text 发出，当前字节按
                            // Normal 重新判定。
                            self.text_run.push(0x1b);
                            self.state = State::Normal;
                            // 继续内层循环（pending 保持 Some(byte)）。
                        }
                    },
                    State::Osc => {
                        if byte == 0x07 {
                            // BEL 终止。
                            self.finish_osc(&mut out);
                            self.state = State::Normal;
                            pending = None;
                        } else if byte == 0x1b {
                            // 可能是 ST（ESC \）的前导。
                            self.state = State::OscSt;
                            pending = None;
                        } else {
                            if self.osc_body.len() < MAX_OSC_BODY {
                                self.osc_body.push(byte);
                            } else {
                                self.osc_overflow = true;
                            }
                            pending = None;
                        }
                    }
                    State::OscSt => {
                        if byte == b'\\' {
                            // ST 终止。
                            self.finish_osc(&mut out);
                            self.state = State::Normal;
                            pending = None;
                        } else {
                            // 非 ST：当前 OSC 的 ESC 归入 body，字节按 Osc
                            // 重新判定。
                            if self.osc_body.len() < MAX_OSC_BODY {
                                self.osc_body.push(0x1b);
                            } else {
                                self.osc_overflow = true;
                            }
                            self.state = State::Osc;
                            // 继续内层循环（pending 保持 Some(byte)）。
                        }
                    }
                    State::Csi => {
                        self.csi_count += 1;
                        if (0x40..=0x7e).contains(&byte) {
                            // CSI 终止字节：序列结束、消费。
                            self.state = State::Normal;
                        } else if self.csi_count > MAX_CSI_BYTES {
                            // 畸形未终止 CSI：resync，防吞掉后续整条流。
                            self.state = State::Normal;
                        }
                        pending = None;
                    }
                }
            }
        }
        self.flush_text(&mut out);
        out
    }

    /// 发出累积的 Text 段（非空时）。
    fn flush_text(&mut self, out: &mut Vec<RawMark>) {
        if !self.text_run.is_empty() {
            out.push(RawMark::Text(std::mem::take(&mut self.text_run)));
        }
    }

    /// OSC 终止符到达：判定 body 是否 133 标记，发出对应 RawMark（非标记则
    /// 丢弃）。调用后清 OSC 状态。
    fn finish_osc(&mut self, out: &mut Vec<RawMark>) {
        if !self.osc_overflow {
            Self::emit_osc_body(&self.osc_body, out);
        }
        self.osc_body.clear();
        self.osc_overflow = false;
    }

    /// 解析 OSC body：`133;A/B/C/D[;<code>]` → 标记；其它（含非 133 OSC、
    /// 超限 body）→ 无输出。
    fn emit_osc_body(body: &[u8], out: &mut Vec<RawMark>) {
        let Some(rest) = body.strip_prefix(b"133;") else {
            return; // 非 133 OSC（标题等）：消费、不产标记。
        };
        match rest {
            b"A" => out.push(RawMark::PromptStart),
            b"B" => out.push(RawMark::CommandStart),
            b"C" => out.push(RawMark::OutputEnd),
            b"D" => out.push(RawMark::ExitCode(None)),
            _ => {
                if let Some(code) = rest.strip_prefix(b"D;") {
                    let parsed = std::str::from_utf8(code)
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok());
                    out.push(RawMark::ExitCode(parsed));
                }
                // 其它 133;<X>（如 133;E）：Phase 0 不识别，忽略。
            }
        }
    }
}
