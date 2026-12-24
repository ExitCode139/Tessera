//! [`TmuxBackend`]：tmux control-mode 持久化/无头会话后端（设计文档 §4.3，Task 4）。
//!
//! # 架构
//!
//! 每个后端实例持有一个 `tmux -C -u attach -t <session>` control-mode 子进程：
//!
//! - **输出捕获（D1 裁决）**：control-mode 的 `%output` 通知携带**所 attach
//!   会话全部窗口、全部 pane** 的输出（tmux 3.6 `control.c:
//!   control_write_output` 只检查 pane 的窗口是否链接到客户端会话；实证：非活跃
//!   pane 与非当前窗口的 pane 输出均回流，见 task-4 报告）。因此单个 control
//!   连接即可捕获所有 pane，无需 per-pane attach 或 pipe-pane；每行
//!   `%output %<pane-id> <value>` 自带 pane 标识，按行路由到
//!   [`SessionEvent::Output`]。
//! - **命令通道**：`list-panes` / `send-keys` 走独立 `tmux` CLI 调用
//!   （`std::process::Command`）而非 control stdin：结果同步、错误经退出码 +
//!   stderr 干净上报、无需关联异步协议块（control 协议无请求 id；CLI 规避
//!   关联复杂度）。偏差理由详见 task-4 报告。
//! - **reader 线程**：阻塞读子进程 stdout，逐行解析协议；`%output` 值经八进制
//!   解码（D2）后按序 publish 原始字节（T0 结论：`%output` 无损携带 OSC 133，
//!   线格式为八进制转义 `\ooo`；T5 解析器消费原始字节，T4 不解析 OSC、不做
//!   内容过滤——OSC 3008 噪音等忠实回流）。
//! - **pane 生命周期**：tmux 3.6 control mode **没有** pane 死亡专用通知
//!   （man page 通知列表无 `%pane-died`；实证 kill-pane 仅触发 `%layout-change`）。
//!   检测策略：`%layout-change` / `%window-close` / `%sessions-changed` → CLI
//!   重列 pane → 与注册表 diff → 消失者 publish [`SessionEvent::PaneDestroyed`]。
//!   control 连接丢失（服务器被杀/会话销毁/客户端退出 → `%exit` 或 stdout EOF）
//!   → 对全部已知 pane publish `PaneDestroyed` 并标记后端死亡（**不 panic**，
//!   Review Focus 5）。
//!
//! # D2：八进制解码 + carry buffer
//!
//! `%output` 值将 `< 0x20` 与 `0x5c`（`\`）字节转义为三位八进制 `\ooo`
//! （`control.c: control_append_data`）。一个值的多次 flush 可跨行（续行重复
//! `%output %<id>` 前缀）；tmux 3.6 的切分点对齐原始字节边界，故 `\ooo` 转义
//! 本身是原子的（45KB 突发实证 0 次 mid-escape 切分）——但解码器仍按 brief D2
//! 实现跨 feed carry buffer（per-pane，因多 pane 行可交错），不完整转义片段
//! 暂存待下一段补全。OSC 序列跨行拆分由 T5 的 chunk-safe 解析器消化；T4 只
//! 保证按序 emit 解码后的原始字节。
//!
//! # D3：pane 标识映射
//!
//! `PaneId` 即 tmux pane id 字符串（`%0`、`%1`、……）：`list-panes -F
//! '#{pane_id}'` 输出、`%output %<id>` 行、`send-keys -t <id>` 目标三者同一
//! 标识，无需翻译表。pane id 在服务器生命周期内单调分配；服务器重启后从 `%0`
//! 重来——但服务器重启意味着本后端 control 连接已断（标记死亡），不会误映。
//!
//! # 已知限制（Phase 0）
//!
//! - 仅捕获所 attach 会话的 pane；其他会话的 pane 不回流（control 客户端单
//!   会话 attach）。
//! - attach 时不回放屏幕现有内容（control 客户端 attach 后仅收新输出；
//!   T5 流解析不需要历史屏幕）。
//! - `send_input` 按 `\n` 分段：每段 `send-keys -l` 字面注入、每个 `\n` 一个
//!   `Enter` 键（用户键入语义，与 PtyBackend 字节直写一致）；不追加隐式
//!   Enter。
//! - CLI 调用在 future 内同步阻塞（每次注入 1–N 次 `tmux` 进程调用，毫秒级；
//!   与 PtyBackend 的阻塞写同级别）。大注入属 Phase 0 已知限制。
//! - 会话所有权不变量（计划钉扎）：仅 attach 显式命名的会话，演示/测试一律
//!   `tess-*` 前缀；本模块不在代码中强制前缀（Phase 0），调用方须遵守。

use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead, Read};
use std::pin::Pin;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::bus::EventBus;
use crate::{PaneId, SessionBackend, SessionEvent};

/// [`TmuxBackend::attach`] 失败的错误类型。
#[derive(Debug)]
pub enum TmuxError {
    /// 目标会话不存在（或 tmux 服务器未运行/不可达）。
    SessionNotFound {
        /// 目标会话名。
        session: String,
        /// `tmux has-session` 报告的错误信息。
        detail: String,
    },
    /// `tmux` 子进程 spawn 失败（如 tmux 未安装）。
    Spawn {
        /// 底层 IO 错误。
        source: std::io::Error,
    },
}

impl std::fmt::Display for TmuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionNotFound { session, detail } => {
                write!(f, "tmux session {session:?} not found: {detail}")
            }
            Self::Spawn { source } => {
                write!(f, "failed to spawn tmux control-mode process: {source}")
            }
        }
    }
}

impl std::error::Error for TmuxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source } => Some(source),
            Self::SessionNotFound { .. } => None,
        }
    }
}

/// 判断字节是否为八进制数字（`0`–`7`）。
fn is_octal_digit(b: u8) -> bool {
    (b'0'..=b'7').contains(&b)
}

/// `%output` 线格式的八进制转义解码器（D2，per-pane carry buffer）。
///
/// tmux control mode 把 `< 0x20` 与 `0x5c` 字节转义为 `\ooo`（三位八进制）。
/// [`OctalDecoder::feed`] 接受任意分段的线格式字节，返回还原的原始字节；
/// 段尾不完整转义（如 `\03`）暂存于 `carry`，与下一段拼接后补全。
///
/// tmux 3.6 的 flush 切分点对齐原始字节边界，`\ooo` 转义实际不会跨行拆分
/// （45KB 突发实证）；carry 是 brief D2 要求的防御性设计（防未来 tmux 变更
/// flush 策略），并由单元测试钉扎跨段行为。
#[derive(Default)]
struct OctalDecoder {
    carry: Vec<u8>,
}

impl OctalDecoder {
    /// 喂入一段线格式字节，返回还原的原始字节（按序）。
    fn feed(&mut self, wire: &[u8]) -> Vec<u8> {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(wire);

        let mut out = Vec::with_capacity(buf.len());
        let mut i = 0;
        while i < buf.len() {
            if buf[i] == b'\\' {
                // 完整转义：`\` + 三位八进制数字。
                if buf.len() - i >= 4
                    && is_octal_digit(buf[i + 1])
                    && is_octal_digit(buf[i + 2])
                    && is_octal_digit(buf[i + 3])
                {
                    out.push(
                        (buf[i + 1] - b'0') << 6 | (buf[i + 2] - b'0') << 3 | (buf[i + 3] - b'0'),
                    );
                    i += 4;
                    continue;
                }
                // 段尾不完整转义（`\` + 0–2 位八进制数字）：暂存待补全。
                let tail = &buf[i..];
                if tail.len() < 4 && tail[1..].iter().all(|b| is_octal_digit(*b)) {
                    break;
                }
                // 其余反斜杠（tmux 不产生；防御）：按字面输出。
            }
            out.push(buf[i]);
            i += 1;
        }
        self.carry = buf[i..].to_vec();
        out
    }
}

/// 经 tmux CLI 列出 `session` 的全部 pane id；失败（会话/服务器不存在等）返回
/// `None`。
fn list_tmux_panes(session: &str) -> Option<Vec<PaneId>> {
    let out = Command::new("tmux")
        .args(["list-panes", "-t", session, "-F", "#{pane_id}"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// 经 tmux CLI 向 `pane` 注入按键。`literal` 为 `send-keys -l` 的字面文本
/// （`None` = 注入键名 `Enter`）。
fn send_keys_cli(pane: &str, literal: Option<&str>) -> Result<(), String> {
    let mut cmd = Command::new("tmux");
    cmd.args(["send-keys", "-t", pane]);
    match literal {
        // `--` 终止 flag 解析：文本以 `-` 开头时不被误判为 flag（实证）。
        Some(text) => {
            cmd.args(["-l", "--", text]);
        }
        None => {
            cmd.args(["Enter"]);
        }
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run tmux send-keys: {e}"))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!("tmux send-keys failed for pane {pane}: {detail}"));
    }
    Ok(())
}

/// 后端句柄与 reader 线程共享的状态。
struct Inner {
    state: Mutex<State>,
}

struct State {
    /// attach 的 tmux 会话名。
    session: String,
    /// 已知 pane 注册表（生命周期事件 diff 用；非输出路由依据——`%output`
    /// 行自带 pane id）。
    panes: Vec<PaneId>,
    /// control 连接已丢失（服务器被杀/会话销毁/客户端退出）。
    dead: bool,
}

/// 标记后端死亡：对全部已知 pane publish `PaneDestroyed`（幂等——`dead` 标志
/// 防重复），随后清空注册表。control 连接丢失（EOF/`%exit`/CLI 刷新失败）时
/// 调用。**不 panic**（Review Focus 5）。
fn mark_dead(inner: &Inner, bus: &EventBus) {
    let panes = {
        let mut state = inner.state.lock().unwrap();
        if state.dead {
            return;
        }
        state.dead = true;
        std::mem::take(&mut state.panes)
    };
    for pane in panes {
        let _ = bus.publish(SessionEvent::PaneDestroyed { pane });
    }
}

/// 布局/会话变化后重列 pane 并 diff 注册表：消失者 publish `PaneDestroyed`，
/// 新者加入。CLI 失败（会话/服务器已不在）→ 视为后端死亡。
fn refresh_panes(inner: &Inner, bus: &EventBus) {
    let session = { inner.state.lock().unwrap().session.clone() };
    let current = match list_tmux_panes(&session) {
        Some(panes) => panes,
        None => {
            mark_dead(inner, bus);
            return;
        }
    };
    let mut state = inner.state.lock().unwrap();
    if state.dead {
        return;
    }
    for gone in state.panes.iter().filter(|p| !current.contains(p)) {
        let _ = bus.publish(SessionEvent::PaneDestroyed { pane: gone.clone() });
    }
    state.panes.retain(|p| current.contains(p));
    // 先收集再 push：循环内不可变借用 `state.panes`（contains）与可变借用
    // （push）不能共存于同一 for 循环。
    let added: Vec<PaneId> = current
        .iter()
        .filter(|p| !state.panes.contains(p))
        .cloned()
        .collect();
    state.panes.extend(added);
}

/// 解析一行 control-mode 协议并派发事件。
fn handle_line(
    inner: &Inner,
    bus: &EventBus,
    decoders: &mut HashMap<PaneId, OctalDecoder>,
    line: &[u8],
) {
    if let Some(rest) = line.strip_prefix(b"%output ") {
        // 格式：`%output %<pane-id> <wire-value>`（值八进制转义、可含空格——
        // 仅按第一个空格切分 pane id）。
        let Some(sep) = rest.iter().position(|&b| b == b' ') else {
            return; // 畸形行（不应出现），忽略。
        };
        let pane_id = String::from_utf8_lossy(&rest[..sep]).into_owned();
        if !pane_id.starts_with('%') {
            return; // 防御：pane id 恒以 `%` 起。
        }
        let decoder = decoders.entry(pane_id.clone()).or_default();
        let bytes = decoder.feed(&rest[sep + 1..]);
        if !bytes.is_empty() {
            let _ = bus.publish(SessionEvent::Output {
                pane: pane_id,
                bytes,
            });
        }
        return;
    }
    if line.starts_with(b"%layout-change")
        || line.starts_with(b"%window-close")
        || line.starts_with(b"%sessions-changed")
    {
        // pane 死亡无专用通知（tmux 3.6；man page 通知列表无 %pane-died，
        // 实证 kill-pane 仅 %layout-change）：重列 diff 检测。
        refresh_panes(inner, bus);
        return;
    }
    if line.starts_with(b"%exit") {
        // 客户端立即退出（服务器被杀/会话销毁/detach）：等同 stdout EOF。
        mark_dead(inner, bus);
    }
    // 其余通知（%begin/%end/%error/%session-changed/%window-add/...）与非协议
    // 行：本后端不经 stdin 发命令，无命令输出需解析；忽略。
}

/// 启动 control-mode stdout 的 reader 线程：逐行解析协议、publish 事件；
/// EOF/读错误 → mark_dead + 收割子进程。阻塞读不需要 tokio（bus publish 是
/// 同步 `broadcast::send`），与 PtyBackend reader 线程同理由。
fn spawn_reader(
    inner: Arc<Inner>,
    stdout: impl Read + Send + 'static,
    mut child: Child,
    bus: EventBus,
) {
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut line: Vec<u8> = Vec::new();
        // per-pane 八进制解码器（D2 carry buffer；多 pane 行交错，carry 不混）。
        let mut decoders: HashMap<PaneId, OctalDecoder> = HashMap::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break, // EOF：control 客户端退出。
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // 读错误视同连接丢失：不 panic（Review Focus 5）。
                Err(_) => break,
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            handle_line(&inner, &bus, &mut decoders, &line);
        }
        mark_dead(&inner, &bus);
        // 收割子进程避免僵尸（退出状态无意义：连接已断）。
        let _ = child.wait();
    });
}

/// tmux control-mode 后端（Task 4）。
///
/// 单拥有者模型（T7 契约）：状态经 `Arc<Inner>` + `Mutex` 共享，可安全移交
/// （`Send`；`ChildStdin: Sync` 经编译器验证，故捕获 `&self` 的 future 亦
/// `Send`）。不要求 `Sync` 之外的额外保证。
pub struct TmuxBackend {
    inner: Arc<Inner>,
    /// 保活 control 客户端的 stdin 管道：stdin EOF 会使客户端退出（实证），
    /// 故必须持有至后端 drop——drop 即关闭 control 连接，reader 线程随后收割
    /// 子进程。从不写入（命令走 CLI）。
    #[allow(dead_code)] // 仅借其 Drop 副作用保活管道；无读取点。
    stdin: ChildStdin,
}

impl TmuxBackend {
    /// attach 到 tmux 会话 `session_name`，返回后端句柄。
    ///
    /// 会话所有权不变量（计划钉扎）：仅 attach 用户显式命名的会话；演示/测试
    /// 一律 `tess-*` 前缀。本函数不强制前缀（Phase 0），调用方须遵守。
    ///
    /// # Errors
    ///
    /// - 会话不存在（含服务器未运行）→ [`TmuxError::SessionNotFound`]；
    /// - `tmux` 子进程 spawn 失败 → [`TmuxError::Spawn`]。
    pub fn attach(session_name: &str, bus: EventBus) -> Result<Self, TmuxError> {
        // 预检会话存在：缺失时 `tmux -C attach` 仅在 stdout 打印
        // `no sessions`/`%error`/`%exit` 后退出（实证）——预检给出清晰错误。
        let probe = Command::new("tmux")
            .args(["has-session", "-t", session_name])
            .stderr(Stdio::piped())
            .output()
            .map_err(|source| TmuxError::Spawn { source })?;
        if !probe.status.success() {
            return Err(TmuxError::SessionNotFound {
                session: session_name.to_owned(),
                detail: String::from_utf8_lossy(&probe.stderr).trim().to_owned(),
            });
        }

        // control-mode 子进程：stdout → reader 线程；stderr → null（协议错误
        // 走 stdout 的 `parse error`/`%error`；实证 stderr 为空）。
        let mut child = Command::new("tmux")
            .args(["-C", "-u", "attach", "-t", session_name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| TmuxError::Spawn { source })?;
        let stdin = child.stdin.take().expect("stdin 已 piped");
        let stdout = child.stdout.take().expect("stdout 已 piped");

        // 初始 pane 注册表（生命周期 diff 基准；失败则空——reader 线程会经
        // %exit/EOF 检测连接丢失）。
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                session: session_name.to_owned(),
                panes: list_tmux_panes(session_name).unwrap_or_default(),
                dead: false,
            }),
        });

        spawn_reader(Arc::clone(&inner), stdout, child, bus);

        Ok(Self { inner, stdin })
    }
}

impl SessionBackend for TmuxBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        Box::pin(async move {
            // CLI 列表为权威；成功时同步刷新注册表（生命周期 diff 基准）。
            // 失败（会话/服务器不在）返回空——reader 线程将经 %exit/EOF 标记死亡。
            let session = self.inner.state.lock().unwrap().session.clone();
            match list_tmux_panes(&session) {
                Some(panes) => {
                    self.inner.state.lock().unwrap().panes = panes.clone();
                    panes
                }
                None => Vec::new(),
            }
        })
    }

    fn send_input(
        &self,
        pane: &PaneId,
        text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        // 先克隆为 owned 值再装箱（同 PtyBackend：future 只捕获 &self + owned）。
        let pane = pane.clone();
        let text = text.to_owned();
        Box::pin(async move {
            {
                let state = self.inner.state.lock().unwrap();
                if state.dead {
                    let session = state.session.clone();
                    return Err(format!(
                        "tmux backend is dead: control connection to session {session} lost"
                    ));
                }
            }
            // 用户键入语义：按 `\n` 分段，每段 `send-keys -l` 字面注入，每个
            // `\n` 一个 `Enter` 键；不追加隐式 Enter（与 PtyBackend 字节直写
            // 语义一致）。`\n` 数 = 分段数 − 1 = Enter 键数。
            let lines: Vec<&str> = text.split('\n').collect();
            let enters = lines.len() - 1;
            for (i, seg) in lines.iter().enumerate() {
                if !seg.is_empty() {
                    send_keys_cli(&pane, Some(seg))?;
                }
                if i < enters {
                    send_keys_cli(&pane, None)?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::OctalDecoder;

    #[test]
    fn passes_printable_through() {
        let mut d = OctalDecoder::default();
        assert_eq!(d.feed(b"hello world"), b"hello world");
    }

    #[test]
    fn decodes_octal_escapes() {
        let mut d = OctalDecoder::default();
        // `\033]133;A\033\134` → ESC ] 1 3 3 ; A ESC \（T0 线格式）。
        assert_eq!(d.feed(b"\\033]133;A\\033\\134"), b"\x1b]133;A\x1b\\");
    }

    #[test]
    fn decodes_cr_lf_bel() {
        let mut d = OctalDecoder::default();
        assert_eq!(d.feed(b"a\\015\\012\\007b"), b"a\r\n\x07b");
    }

    #[test]
    fn carry_completes_split_escape() {
        let mut d = OctalDecoder::default();
        // D2：转义跨段拆分（`\03` + `3`）。
        assert_eq!(d.feed(b"x\\03"), b"x");
        assert_eq!(d.feed(b"3y"), b"\x1by");
    }

    #[test]
    fn carry_completes_split_escape_digit_by_digit() {
        let mut d = OctalDecoder::default();
        assert_eq!(d.feed(b"\\0"), b"");
        assert_eq!(d.feed(b"3"), b"");
        assert_eq!(d.feed(b"3z"), b"\x1bz");
    }

    #[test]
    fn lone_trailing_backslash_is_carried() {
        let mut d = OctalDecoder::default();
        assert_eq!(d.feed(b"q\\"), b"q");
        assert_eq!(d.feed(b"123"), b"S"); // `\123` = 'S'
    }

    #[test]
    fn malformed_backslash_is_literal() {
        let mut d = OctalDecoder::default();
        // tmux 不产生 `\x` 形式；防御：按字面输出反斜杠。
        assert_eq!(d.feed(b"\\x"), b"\\x");
        // `\03!`：第 3 位非八进制 → 字面反斜杠 + 后续字节。
        assert_eq!(d.feed(b"a\\03!"), b"a\\03!");
    }
}
