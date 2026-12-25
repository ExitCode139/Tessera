use std::time::{SystemTime, UNIX_EPOCH};

use crate::CommandBlock;
use crate::osc133::{Osc133Parser, RawMark};
use session::SessionEvent;

/// 注入时钟类型：返回当前 [`SystemTime`]。测试注入可控时钟以确定性驱动
/// `duration_ms` / `timestamp` / 退化切片（设计点：clock injection）。
pub type Clock = Box<dyn Fn() -> SystemTime + Send + Sync>;

/// 退化切片阈值：未标记累积间隔 ≥ 此秒数 → 切成新的 `structured=false` 块
/// （brief Step 3："≥2s 无标记视为新块"；§4.5(5)）。
const DEGRADED_GAP_SECS: u64 = 2;

/// 命令块组装器：消费 [`RawMark`]（经 [`Osc133Parser`]）或 [`SessionEvent`]，
/// 流式组装 [`CommandBlock`](crate::CommandBlock)。
///
/// # Per-pane 实例化
///
/// **一个组装器对应一个 pane 的流**：`push`/`feed_all` 只持有一个
/// [`Osc133Parser`] 与一份 `current` 累积。若多个 pane 的 `Output` 事件交错喂入
/// 同一组装器，标记状态会互相混染（解析器状态机与块累积交叉污染）。Task 6 应
/// 为每个 pane 实例化独立的组装器。
///
/// # 两个入口
///
/// - [`feed_all`](Self::feed_all)：批量便捷入口（测试/scrollback 回放）——喂
///   整段字节，返回所有完成的块。
/// - [`push`](Self::push)：流式入口（**lossless**）——逐 [`SessionEvent`] 处理，
///   内部持有 [`Osc133Parser`]（跨事件保持增量状态），返回本次事件完成的**全部**
///   块（无完成块时为空 vec）。
///
/// # 块边界与退化（§4.5(5)）
///
/// - 有标记流：A→B→C→D 界定一个 `structured=true` 块；D 到达即发出。
/// - 无标记流：累积为退化块，`structured=false`；间隔 ≥ [`DEGRADED_GAP_SECS`]
///   秒（注入时钟判定，**仅 `push` 路径**）、遇到首个标记、或 `feed_all` 结束
///   → 发出。
///
/// # pane 归属
///
/// `push` 从 [`SessionEvent::Output`] 取 pane；`feed_all` 无事件可取，块的 pane
/// 取组装器当前值（缺省空串）。
pub struct BlockAssembler {
    clock: Clock,
    pane: String,
    /// `push` 路径的内部解析器（跨事件增量）。`feed_all` 用调用方传入的解析器。
    parser: Osc133Parser,
    current: Option<Current>,
}

/// 正在累积的块：未标记退化累积，或已见标记的结构化块。
enum Current {
    /// 纯文本累积（尚无标记）→ 退化为 `structured=false` 块。
    Unstructured { buf: Vec<u8>, started: SystemTime },
    /// 已见标记的结构化块。
    Structured(Structured),
}

/// 结构化块的累积数据（A→B prompt / B→C body / C→D tail）。
struct Structured {
    /// A→B 段：prompt 文本（含 cwd，可能含命令 echo）。
    prompt: Vec<u8>,
    /// B→C 段：合成模型下为命令、真实流下为输出。
    body: Vec<u8>,
    /// C→D 段：合成模型下为输出。
    tail: Vec<u8>,
    seen_b: bool,
    seen_c: bool,
    /// D 携带的退出码（`RawMark::ExitCode` 的内层值）。
    exit: Option<i32>,
    /// 计时锚点：**B（命令开始）时刻**（R11），驱动 `duration_ms` 与 `timestamp`。
    /// A 创建时的 `started` 仅为占位（A-without-B 畸形流的回退），被 B 覆写。
    started: SystemTime,
}

impl Structured {
    fn new(started: SystemTime) -> Self {
        Self {
            prompt: Vec::new(),
            body: Vec::new(),
            tail: Vec::new(),
            seen_b: false,
            seen_c: false,
            exit: None,
            started,
        }
    }
}

impl BlockAssembler {
    /// 以默认时钟（[`SystemTime::now`]）创建组装器。
    pub fn new() -> Self {
        Self::with_clock(SystemTime::now)
    }

    /// 注入时钟创建组装器（测试确定性：`duration_ms`/`timestamp`/退化切片）。
    pub fn with_clock(clock: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        Self {
            clock: Box::new(clock),
            pane: String::new(),
            parser: Osc133Parser::new(),
            current: None,
        }
    }

    /// 批量入口：喂整段字节（经调用方解析器），返回所有完成的块。
    ///
    /// 结束时若仍有未标记累积（无标记流），发出为退化块——这使无标记流
    /// （全屏 TUI 等）至少产出一个 `structured=false` 块（Review Focus 1）。
    pub fn feed_all(&mut self, parser: &mut Osc133Parser, bytes: &[u8]) -> Vec<CommandBlock> {
        let mut out = Vec::new();
        for mark in parser.feed(bytes) {
            self.process_mark(mark, &mut out);
        }
        if let Some(block) = self.flush_unstructured() {
            out.push(block);
        }
        out
    }

    /// 流式入口（**lossless**）：处理一个 [`SessionEvent`]，返回本次完成的**全部**
    /// 块（无完成块时返回空 vec）。一次 `Output` 事件完成多块（如快速连续命令落在
    /// 同一 read）时全部返回、不丢失（R10）。
    ///
    /// `Output` 字节经内部解析器（跨事件增量）；间隔 ≥ [`DEGRADED_GAP_SECS`] 秒的
    /// 未标记累积先切成退化块。**A 已见但 D 未达的块仍被扣住**（不发出，保持
    /// brief test 1 语义：未完成块不发射）。
    pub fn push(&mut self, event: SessionEvent) -> Vec<CommandBlock> {
        match event {
            SessionEvent::Output { pane, bytes } => {
                self.pane = pane;
                let mut out = Vec::new();
                if let Some(block) = self.check_time_gap() {
                    out.push(block);
                }
                for mark in self.parser.feed(&bytes) {
                    self.process_mark(mark, &mut out);
                }
                out
            }
            // session 的简化 CommandBlock 事件：context 自字节组装完整块，忽略。
            SessionEvent::CommandBlock { .. } => Vec::new(),
            // pane 销毁：发出未标记累积（退化块），避免丢失。
            SessionEvent::PaneDestroyed { .. } => self.flush_unstructured().into_iter().collect(),
            // T5：上下文告警（预算截断等）——非块边界信号，忽略。
            SessionEvent::ContextWarning { .. } => Vec::new(),
        }
    }

    /// 处理单个 [`RawMark`]，把完成的块推入 `out`。
    fn process_mark(&mut self, mark: RawMark, out: &mut Vec<CommandBlock>) {
        match mark {
            RawMark::Text(bytes) => self.append_text(bytes),
            RawMark::PromptStart => {
                self.flush_unstructured_into(out);
                self.current = Some(Current::Structured(Structured::new((self.clock)())));
            }
            RawMark::CommandStart => {
                self.flush_unstructured_into(out);
                // R11：计时锚点 = B（命令开始）。覆写 A 时刻的占位 `started`；
                // B-before-A 畸形流下 structured_mut 自动创建的 started 同样在此覆写。
                let now = (self.clock)();
                let s = self.structured_mut();
                s.seen_b = true;
                s.started = now;
            }
            RawMark::OutputEnd => {
                self.flush_unstructured_into(out);
                self.structured_mut().seen_c = true;
            }
            RawMark::ExitCode(code) => {
                self.flush_unstructured_into(out);
                if matches!(self.current, Some(Current::Structured(_))) {
                    self.structured_mut().exit = code;
                    out.push(self.build_structured());
                }
                // current 为 None（D 之前无任何块）：畸形流，忽略。
            }
        }
    }

    /// 把 Text 字节追加到当前累积：未标记 → 退化缓冲；结构化 → 按已见标记
    /// 路由到 prompt（A→B）/ body（B→C）/ tail（C→D）。
    fn append_text(&mut self, bytes: Vec<u8>) {
        match &mut self.current {
            None => {
                self.current = Some(Current::Unstructured {
                    buf: bytes,
                    started: (self.clock)(),
                });
            }
            Some(Current::Unstructured { buf, .. }) => buf.extend_from_slice(&bytes),
            Some(Current::Structured(s)) => {
                if !s.seen_b {
                    s.prompt.extend_from_slice(&bytes);
                } else if !s.seen_c {
                    s.body.extend_from_slice(&bytes);
                } else {
                    s.tail.extend_from_slice(&bytes);
                }
            }
        }
    }

    /// 确保 current 为结构化块并返回可变引用（不存在则以当前时钟新建，
    /// `seen_a=false`——B/C 先于 A 的畸形流）。
    fn structured_mut(&mut self) -> &mut Structured {
        if !matches!(self.current, Some(Current::Structured(_))) {
            self.current = Some(Current::Structured(Structured::new((self.clock)())));
        }
        match &mut self.current {
            Some(Current::Structured(s)) => s,
            _ => unreachable!("structured_mut 已确保 Structured"),
        }
    }

    /// 取出当前结构化块、组装为 [`CommandBlock`]（current 置 None）。
    fn build_structured(&mut self) -> CommandBlock {
        let s = match self.current.take() {
            Some(Current::Structured(s)) => s,
            _ => unreachable!("build_structured 仅在 Structured 时调用"),
        };
        let now = (self.clock)();
        let (command, output, cwd) = extract_command_cwd_output(&s.prompt, &s.body, &s.tail);
        CommandBlock {
            pane: self.pane.clone(),
            command,
            cwd,
            exit_code: s.exit,
            output,
            duration_ms: elapsed_ms(s.started, now),
            timestamp: Some(rfc3339(s.started)),
            structured: true,
        }
    }

    /// 若 current 为未标记累积则发出为退化块（否则原样保留）。
    fn flush_unstructured(&mut self) -> Option<CommandBlock> {
        match self.current.take() {
            Some(Current::Unstructured { buf, started }) => {
                if buf.is_empty() {
                    None
                } else {
                    Some(self.build_degraded(buf, started))
                }
            }
            other => {
                self.current = other;
                None
            }
        }
    }

    /// `flush_unstructured` 并把结果推入 `out`（process_mark 用）。
    fn flush_unstructured_into(&mut self, out: &mut Vec<CommandBlock>) {
        if let Some(block) = self.flush_unstructured() {
            out.push(block);
        }
    }

    /// 组装退化块（`structured=false`，§4.5(5)）：无命令/cwd/退出码，output
    /// 为累积的原始文本。
    fn build_degraded(&mut self, buf: Vec<u8>, started: SystemTime) -> CommandBlock {
        CommandBlock {
            pane: self.pane.clone(),
            command: String::new(),
            cwd: None,
            exit_code: None,
            output: String::from_utf8_lossy(&buf).into_owned(),
            // R11：退化块无 B 标记、不宣称"执行时长" → None（timestamp 仍记录
            // 累积开始时刻）。
            duration_ms: None,
            timestamp: Some(rfc3339(started)),
            structured: false,
        }
    }

    /// 退化时间切片：未标记累积距现在 ≥ [`DEGRADED_GAP_SECS`] 秒 → 发出。
    fn check_time_gap(&mut self) -> Option<CommandBlock> {
        let gap_exceeded = match &self.current {
            Some(Current::Unstructured { started, .. }) => {
                let now = (self.clock)();
                now.duration_since(*started)
                    .map(|d| d.as_secs() >= DEGRADED_GAP_SECS)
                    .unwrap_or(false)
            }
            _ => false,
        };
        if gap_exceeded {
            self.flush_unstructured()
        } else {
            None
        }
    }
}

impl Default for BlockAssembler {
    fn default() -> Self {
        Self::new()
    }
}

/// 从结构化块的三段字节提取 `(command, output, cwd)`——双模型（详见任务报告）：
///
/// - **真实流**（prompt 段含换行 = 命令 echo 在 A→B 内、以 Enter 结尾）：
///   command = prompt 段中 prompt 装饰（首个 `$ `/`# `）之后的 echo；
///   output = B→C 段；cwd = 装饰。
/// - **合成模型**（brief Step 1 测试；prompt 段无换行）：command = B→C 段；
///   output = C→D 段。
fn extract_command_cwd_output(
    prompt: &[u8],
    body: &[u8],
    tail: &[u8],
) -> (String, String, Option<String>) {
    let prompt_raw = String::from_utf8_lossy(prompt).into_owned();
    let clean = strip_ansi(&prompt_raw);
    // 判别子：prompt 段含 CR/LF → 命令 echo（以 Enter 结尾）在段内 → 真实流。
    //
    // 理论失效边界（唯一一处）：真实 PTY 流但 A→B 段**无任何换行**——在 Task 3
    // 的交互式 echo 契约下不可能（命令必以 Enter 结尾）；若未来有自动化**无 echo
    // 写入**（如脚本直接写标记流），会被误判为合成模型，command/output 静默对调。
    let real_stream = prompt_raw.contains(['\r', '\n']);

    // prompt 装饰结束：首个 `$ ` 或 `# `（bash/zsh 集成 PS1 的结尾）。
    let suffix = find_prompt_suffix(&clean);

    // cwd = 装饰（首个 `$ `/`# ` 之前）去尾随空白；空 → None。
    let cwd = suffix
        .map(|i| clean[..i].trim_end().to_string())
        .filter(|c| !c.is_empty());

    let (command, output) = if real_stream {
        let cmd = match suffix {
            Some(i) => clean[i + 2..].trim(),
            None => clean.trim(),
        };
        (
            normalize_newlines(cmd),
            String::from_utf8_lossy(body).into_owned(),
        )
    } else {
        (
            normalize_newlines(String::from_utf8_lossy(body).trim()),
            String::from_utf8_lossy(tail).into_owned(),
        )
    };
    (command.to_string(), output, cwd)
}

/// 首个 `$ ` 或 `# ` 的字节索引（prompt 装饰与命令 echo 的分界）。
fn find_prompt_suffix(s: &str) -> Option<usize> {
    let d = s.find("$ ");
    let h = s.find("# ");
    match (d, h) {
        (Some(d), Some(h)) => Some(d.min(h)),
        (Some(d), None) => Some(d),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    }
}

/// CRLF / lone CR 归一为 LF（命令文本比较用；output 保留原样）。
fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// 去除 ANSI 转义序列（CSI `ESC[...<final>`、OSC `ESC]...BEL/ST`、lone ESC），
/// 使带色 prompt 的 cwd 提取不受转义字节干扰。
fn strip_ansi(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b {
            if b.get(i + 1) == Some(&b'[') {
                // CSI：跳到终止字节（0x40–0x7e）。
                i += 2;
                while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                    i += 1;
                }
                i += 1;
            } else if b.get(i + 1) == Some(&b']') {
                // OSC：跳到 BEL 或 ST。
                i += 2;
                while i < b.len() {
                    if b[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if b[i] == 0x1b && b.get(i + 1) == Some(&b'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else {
                // lone ESC / ESC+其它：跳过 ESC。
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `now - started` 的毫秒数；时钟回拨（now < started）→ None。
fn elapsed_ms(started: SystemTime, now: SystemTime) -> Option<u64> {
    now.duration_since(started)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// [`SystemTime`] → RFC 3339（UTC，`YYYY-MM-DDTHH:MM:SSZ`）。无第三方依赖
/// （civil-from-days 用 Hinnant 算法）。pub（T3）：索引状态 `last_scan` 等
/// 时间戳格式化（daemon 适配器 / CLI 展示）复用——避免重复实现（audit.rs
/// 曾因本函数私有而复制；现单一来源）。
pub fn rfc3339(t: SystemTime) -> String {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 天数（自 1970-01-01）→ (年, 月, 日)。Howard Hinnant civil_from_days。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::rfc3339;
    use std::time::{Duration, UNIX_EPOCH};

    /// rfc3339 已知向量（审查项 #3）：epoch 0 + 跨年代/跨年份日期，钉死 Hinnant
    /// civil-from-days 实现（此前集成测试只断言 `.is_some()`）。
    #[test]
    fn rfc3339_known_vectors() {
        // epoch 0 → 1970-01-01T00:00:00Z。
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        // 946684800 → 2000-01-01T00:00:00Z（千禧年边界）。
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(946_684_800)),
            "2000-01-01T00:00:00Z"
        );
        // 1000000000 → 2001-09-09T01:46:40Z。
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
            "2001-09-09T01:46:40Z"
        );
        // 1700000000 → 2023-11-14T22:13:20Z。
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z"
        );
    }
}
