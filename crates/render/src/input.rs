//! 输入翻译（T6）：winit `KeyEvent` → `WinitKey`（winit-independent 中间表示）→
//! libghostty-vt key encoder → PTY 期望的字节（§12.1 本地键入路径）。
//!
//! 平台 cfg-gate（brief Global Constraints，load-bearing）：本模块调用 extern FFI
//! 且使用 winit，仅在 Windows 编译（lib.rs 声明处 `#[cfg(windows)]`；unix 不链接，§12.3）。
//!
//! Review Focus #3（诚实 UTF-8 报错）：编码产物非 UTF-8 时 `encoded_to_string`
//! 返回 `RenderError::EncodeUtf8`——不丢键、不 panic（T9 `send_input(&str)` 的拒收路径）。

use crate::error::RenderError;
use crate::ffi::{
    GHOSTTY_KEY_ACTION_PRESS, GHOSTTY_KEY_ACTION_RELEASE, GHOSTTY_KEY_ACTION_REPEAT,
    GHOSTTY_KEY_A, GHOSTTY_KEY_ALT_LEFT, GHOSTTY_KEY_ALT_RIGHT, GHOSTTY_KEY_ARROW_DOWN,
    GHOSTTY_KEY_ARROW_LEFT, GHOSTTY_KEY_ARROW_RIGHT, GHOSTTY_KEY_ARROW_UP, GHOSTTY_KEY_BACKQUOTE,
    GHOSTTY_KEY_BACKSLASH, GHOSTTY_KEY_BACKSPACE, GHOSTTY_KEY_B, GHOSTTY_KEY_BRACKET_LEFT,
    GHOSTTY_KEY_BRACKET_RIGHT, GHOSTTY_KEY_C, GHOSTTY_KEY_CAPS_LOCK, GHOSTTY_KEY_COMMA,
    GHOSTTY_KEY_CONTROL_LEFT, GHOSTTY_KEY_CONTROL_RIGHT, GHOSTTY_KEY_D, GHOSTTY_KEY_DELETE,
    GHOSTTY_KEY_DIGIT_0, GHOSTTY_KEY_DIGIT_1, GHOSTTY_KEY_DIGIT_2, GHOSTTY_KEY_DIGIT_3,
    GHOSTTY_KEY_DIGIT_4, GHOSTTY_KEY_DIGIT_5, GHOSTTY_KEY_DIGIT_6, GHOSTTY_KEY_DIGIT_7,
    GHOSTTY_KEY_DIGIT_8, GHOSTTY_KEY_DIGIT_9, GHOSTTY_KEY_END, GHOSTTY_KEY_ENTER, GHOSTTY_KEY_E,
    GHOSTTY_KEY_ESCAPE, GHOSTTY_KEY_EQUAL, GHOSTTY_KEY_F, GHOSTTY_KEY_F1, GHOSTTY_KEY_F10,
    GHOSTTY_KEY_F11, GHOSTTY_KEY_F12, GHOSTTY_KEY_F2, GHOSTTY_KEY_F3, GHOSTTY_KEY_F4,
    GHOSTTY_KEY_F5, GHOSTTY_KEY_F6, GHOSTTY_KEY_F7, GHOSTTY_KEY_F8, GHOSTTY_KEY_F9, GHOSTTY_KEY_G,
    GHOSTTY_KEY_H, GHOSTTY_KEY_HOME, GHOSTTY_KEY_INSERT, GHOSTTY_KEY_J, GHOSTTY_KEY_K,
    GHOSTTY_KEY_L, GHOSTTY_KEY_M, GHOSTTY_KEY_META_LEFT, GHOSTTY_KEY_META_RIGHT, GHOSTTY_KEY_MINUS,
    GHOSTTY_KEY_N, GHOSTTY_KEY_O, GHOSTTY_KEY_P, GHOSTTY_KEY_PAGE_DOWN, GHOSTTY_KEY_PAGE_UP,
    GHOSTTY_KEY_PERIOD, GHOSTTY_KEY_Q, GHOSTTY_KEY_QUOTE, GHOSTTY_KEY_S, GHOSTTY_KEY_SEMICOLON,
    GHOSTTY_KEY_SHIFT_LEFT, GHOSTTY_KEY_SHIFT_RIGHT, GHOSTTY_KEY_SLASH, GHOSTTY_KEY_SPACE,
    GHOSTTY_KEY_TAB, GHOSTTY_KEY_T, GHOSTTY_KEY_U, GHOSTTY_KEY_V, GHOSTTY_KEY_W, GHOSTTY_KEY_X,
    GHOSTTY_KEY_I, GHOSTTY_KEY_R, GHOSTTY_KEY_Y, GHOSTTY_KEY_Z, GHOSTTY_OUT_OF_SPACE,
    GhosttyKey, GhosttyKeyAction,
    GhosttyKeyEvent, GhosttyKeyEncoder, GhosttyMods, GhosttyString, GhosttyTerminal,
    ghostty_key_encoder_encode, ghostty_key_encoder_free, ghostty_key_encoder_new,
    ghostty_key_encoder_set_from_terminal, ghostty_key_event_free, ghostty_key_event_new,
    ghostty_key_event_set_action, ghostty_key_event_set_key, ghostty_key_event_set_mods,
    ghostty_key_event_set_utf8,
};

/// 编码缓冲初始容量（T6-c）：演示键集全部转义序列 ≤ 8 字节（F5=`\x1b[15~`、
/// 方向键=`\x1b[A`），128 字节留足余量；OUT_OF_SPACE 时按 header 报告的所需
/// 容量增长重试（encoder.h：`out_written` 在 OUT_OF_SPACE 时 = 所需容量）。
const ENCODE_BUF_INIT: usize = 128;
/// 缓冲增长上限：超过视为异常事件，诚实报错（防无界增长；演示键集远不及此）。
const ENCODE_BUF_MAX: usize = 64 * 1024;

/// winit-independent 的键中间表示（brief Interfaces）：避免编码路径硬依赖 winit，
/// 便于单元测 + 跨平台复用。
///
/// 字段语义（T2-a carry-forward）：可打印键必须携带 `text`（winit `KeyEvent::text`）——
/// encoder 不从裸键码推断字符（T2 实测：0 字节）；控制组合（如 Ctrl-C）`text: None`，
/// encoder 从逻辑键 + mods 派生控制序列（Ctrl-C → 0x03）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinitKey {
    /// 物理键码（`GHOSTTY_KEY_*`，W3C 基准）。
    pub key: GhosttyKey,
    /// 修饰键位掩码（`GHOSTTY_MODS_*`）。
    pub mods: GhosttyMods,
    /// 键产生的布局相关文本（`None` = 无文本：控制组合 / 功能键）。
    pub text: Option<String>,
    /// 键动作（press / repeat / release）。
    pub action: GhosttyKeyAction,
}

/// 当前修饰键状态（T6-a）：winit 0.30 的 `KeyEvent` **没有** `modifiers` 字段
/// （修饰键状态经独立的 `ModifiersChanged` 事件到达），故由 app（T8/T9）维护本
/// 结构并在 `ModifiersChanged` 时更新；`from_winit` 把 `mods` 拷贝进 `WinitKey.mods`。
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyboardState {
    /// 当前修饰键位掩码（`GHOSTTY_MODS_*`）；默认 0 = 无修饰键。
    pub mods: GhosttyMods,
}

/// 编码产物 → String（Review Focus #3）：`from_utf8` 失败 → `RenderError::EncodeUtf8`
/// （诚实报错，不丢键、不 panic；§12.1 / 失败模式 3）。
pub fn encoded_to_string(bytes: &[u8]) -> Result<String, RenderError> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| RenderError::EncodeUtf8)
}

/// 单次编码尝试的结果（内部）。
enum EncodeOutcome {
    /// SUCCESS：写出 `written` 字节（0 = 该事件无产物，header 语义：
    /// "Not all key events produce output... out_written set to 0"）。
    Wrote(usize),
    /// OUT_OF_SPACE：`need` = 所需容量（header：OUT_OF_SPACE 时 `out_written`
    /// 被置为所需容量；缓冲内可能含半截序列，调用方丢弃重编）。
    OutOfSpace(usize),
}

/// libghostty-vt key encoder 包装（T6）：`ghostty_key_encoder_*` + 每次编码一对
/// `ghostty_key_event_*`（new → set_action/key/mods/utf8 → encode → free，header
/// input.md 文档模式）。
///
/// 显式 `free()`（T6-e：幂等 + null-safe）；**不实现 Drop**——RAII 决策推迟到 T7。
/// T7/T9 必须调用 `free()`（同 T4 Extractor 的教训）。`free()` 后使用返回
/// `INVALID_VALUE`（库的 NULL 句柄门控，header 文档），经 `RenderError::Ffi`
/// 诚实呈现，非 UB。
pub struct KeyEncoder {
    encoder: GhosttyKeyEncoder,
}

// Default 无法诚实传播构建失败（silent-exec=0：禁止 expect/unwrap 兜底），
// 故不实现 Default；new_without_default lint 在此有意抑制。
#[allow(clippy::new_without_default)]
impl KeyEncoder {
    /// 构建默认选项的 encoder（header `ghostty_key_encoder_new`：allocator 传
    /// NULL = 库默认分配器）。
    pub fn new() -> Result<Self, RenderError> {
        unsafe {
            let mut encoder: GhosttyKeyEncoder = std::ptr::null_mut();
            let r = ghostty_key_encoder_new(std::ptr::null(), &mut encoder);
            RenderError::ffi_result("ghostty_key_encoder_new", r)?;
            Ok(Self { encoder })
        }
    }

    /// 从终端状态同步编码选项（DEC 模式 1/66/1035/1036、backarrow、
    /// modifyOtherKeys、Kitty 标志——header `ghostty_key_encoder_set_from_terminal`）。
    ///
    /// `terminal` 是裸句柄（`Terminal::terminal()` 取得）：**终端必须比 encoder
    /// 的使用活得更久**（裸句柄逃生舱，同 T3 约定）。
    ///
    /// `terminal` 是调用方（`Terminal`）拥有的不透明库句柄：本函数不在 Rust 侧
    /// 解引用它——一切读写经 libghostty-vt 已校验的 C API（NULL 句柄返回
    /// INVALID_VALUE，header 文档）。clippy `not_unsafe_ptr_arg_deref` 针对
    /// "安全函数解引用调用方内存"的健全性风险，此处句柄传递模式不适用（同
    /// T4 `extract.rs` 的既定处理）。
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn sync_from_terminal(&self, terminal: GhosttyTerminal) -> Result<(), RenderError> {
        let r = unsafe { ghostty_key_encoder_set_from_terminal(self.encoder, terminal) };
        RenderError::ffi_result("ghostty_key_encoder_set_from_terminal", r)
    }

    /// 编码一个键事件为 PTY 期望的字节（§12.1）。
    ///
    /// T6-b（诚实映射）：encoder 写 0 字节（无文本裸键 / 纯修饰键 / RELEASE
    /// 动作——header 语义）→ `Ok(None)`；≥1 字节 → `Ok(Some(bytes))`。非错误。
    ///
    /// T6-c（缓冲策略）：静态 128B 缓冲 + OUT_OF_SPACE 增长重试（按 header
    /// 报告的所需容量，防御性地不低于倍增以防退化循环）；超过 `ENCODE_BUF_MAX`
    /// 诚实报错。不依赖 buf=NULL 容量查询。
    pub fn encode(&self, key: &WinitKey) -> Result<Option<Vec<u8>>, RenderError> {
        let mut buf = vec![0u8; ENCODE_BUF_INIT];
        loop {
            match self.encode_once(key, &mut buf)? {
                EncodeOutcome::Wrote(n) => {
                    return Ok(if n == 0 { None } else { Some(buf[..n].to_vec()) });
                }
                EncodeOutcome::OutOfSpace(need) => {
                    // 防御：库若报 0/异常值也不缩小到倍增以下，防无限循环。
                    let grow = need.max(buf.len() * 2);
                    if grow > ENCODE_BUF_MAX {
                        return Err(RenderError::Other(format!(
                            "key encoding needs {grow} bytes (> {ENCODE_BUF_MAX} cap)"
                        )));
                    }
                    buf.resize(grow, 0);
                }
            }
        }
    }

    /// 释放 encoder 句柄（T6-e：幂等 + null-safe——释放后置 null，二次调用无操作，
    /// 不双重释放）。
    pub fn free(&mut self) {
        if !self.encoder.is_null() {
            unsafe { ghostty_key_encoder_free(self.encoder) };
            self.encoder = std::ptr::null_mut();
        }
    }

    /// 单次编码：new event → set_action/key/mods/utf8 → encode → free event。
    ///
    /// 事件在所有路径都释放（闭包统一错误路径，无泄漏）。事件不拷贝文本：
    /// `key` 的借用覆盖整个调用，文本字节在事件释放前始终有效（header
    /// `ghostty_key_event_set_utf8`：bytes must stay valid until the event is
    /// freed）。
    fn encode_once(&self, key: &WinitKey, buf: &mut [u8]) -> Result<EncodeOutcome, RenderError> {
        unsafe {
            let mut ev: GhosttyKeyEvent = std::ptr::null_mut();
            RenderError::ffi_result(
                "ghostty_key_event_new",
                ghostty_key_event_new(std::ptr::null(), &mut ev),
            )?;
            let outcome = (|| {
                RenderError::ffi_result(
                    "ghostty_key_event_set_action",
                    ghostty_key_event_set_action(ev, key.action),
                )?;
                RenderError::ffi_result(
                    "ghostty_key_event_set_key",
                    ghostty_key_event_set_key(ev, key.key),
                )?;
                RenderError::ffi_result(
                    "ghostty_key_event_set_mods",
                    ghostty_key_event_set_mods(ev, key.mods),
                )?;
                // 可打印键携带文本（T2-a）；无文本传 null/0（header：len 0 清除
                // 文本，库不读指针）。
                let utf8 = match &key.text {
                    Some(t) => GhosttyString { ptr: t.as_ptr(), len: t.len() },
                    None => GhosttyString { ptr: std::ptr::null(), len: 0 },
                };
                RenderError::ffi_result(
                    "ghostty_key_event_set_utf8",
                    ghostty_key_event_set_utf8(ev, utf8),
                )?;
                let mut written: usize = 0;
                let r = ghostty_key_encoder_encode(
                    self.encoder,
                    ev,
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut written,
                );
                if r == GHOSTTY_OUT_OF_SPACE {
                    return Ok(EncodeOutcome::OutOfSpace(written));
                }
                RenderError::ffi_result("ghostty_key_encoder_encode", r)?;
                Ok(EncodeOutcome::Wrote(written))
            })();
            ghostty_key_event_free(ev);
            outcome
        }
    }
}

/// winit `KeyEvent` → `WinitKey`（T6-f；模块级 `#[cfg(windows)]` 已覆盖）。
///
/// 映射（T2-a carry-forward）：`physical_key`（`PhysicalKey::Code(KeyCode::X)`）→
/// `GhosttyKey`（演示键集，见 `map_key_code`）；`event.text` → `WinitKey.text`
/// （仅可打印文本——C0/DEL 控制字符按 `set_utf8` 契约过滤，encoder 从逻辑键派生
/// 规范序列：Enter→`\r`、Backspace→0x7f、Tab→`\t`、Escape→`\x1b`）；
/// `event.state` + `event.repeat` → action（Pressed+!repeat → PRESS、Pressed+repeat
/// → REPEAT、Released → RELEASE）；`state.mods` → `WinitKey.mods`。
///
/// 映射不到的键（`Unidentified` / 数字键盘 / 媒体键等）→ `None`（诚实降级，不
/// 静默回退；调用方 T8/T9 决定是否记日志）。本函数 T6 仅编译核验（构造真实
/// winit `KeyEvent` 困难），T8/T9 e2e 实跑。
pub fn from_winit(event: &winit::event::KeyEvent, state: &KeyboardState) -> Option<WinitKey> {
    let key = match event.physical_key {
        winit::keyboard::PhysicalKey::Code(code) => map_key_code(code)?,
        winit::keyboard::PhysicalKey::Unidentified(_) => return None,
    };
    let action = match event.state {
        winit::event::ElementState::Pressed if event.repeat => GHOSTTY_KEY_ACTION_REPEAT,
        winit::event::ElementState::Pressed => GHOSTTY_KEY_ACTION_PRESS,
        winit::event::ElementState::Released => GHOSTTY_KEY_ACTION_RELEASE,
    };
    Some(WinitKey {
        key,
        mods: state.mods,
        text: event.text.as_deref().and_then(printable_text),
        action,
    })
}

/// 仅保留可打印文本（T2-a + `set_utf8` 契约）：含 C0 控制字符（U+0000–U+001F）
/// 或 DEL（U+007F）→ `None`。winit Windows 后端经 WM_CHAR 给 Enter/Tab/Backspace/
/// Escape 携带 C0 文本（`\r`/`\t`/`\x08`/`\x1b`），而 header 明文禁止把 C0 文本
/// 传给 `set_utf8`（"pass an empty string and the encoder will use the logical
/// key instead"）——过滤后 encoder 走逻辑键路径产出规范序列（实测见
/// `encode_enter_is_cr_without_text` / `encode_backspace_is_del_without_text`）。
fn printable_text(text: &str) -> Option<String> {
    if text.chars().any(|c| c < '\u{20}' || c == '\u{7f}') {
        None
    } else {
        Some(text.to_owned())
    }
}

/// winit `KeyCode` → `GhosttyKey` 映射表（演示键集，§12.5：Latin/ASCII + 功能键集；
/// W3C UI Events code 基准，两侧同名）。映射不到的键（数字键盘、IntlBackslash/
/// IntlYen、媒体键等）→ `None`（诚实降级）。
///
/// 注：winit 的 "Super"（Windows/Command 键）= W3C 的 "Meta" → `GHOSTTY_KEY_META_*`
/// （winit keyboard.rs 明文：spec 的 MetaLeft/MetaRight 在此命名 SuperLeft/SuperRight）。
fn map_key_code(code: winit::keyboard::KeyCode) -> Option<GhosttyKey> {
    use winit::keyboard::KeyCode;
    Some(match code {
        // Writing System Keys (W3C §3.1.1)
        KeyCode::Backquote => GHOSTTY_KEY_BACKQUOTE,
        KeyCode::Backslash => GHOSTTY_KEY_BACKSLASH,
        KeyCode::BracketLeft => GHOSTTY_KEY_BRACKET_LEFT,
        KeyCode::BracketRight => GHOSTTY_KEY_BRACKET_RIGHT,
        KeyCode::Comma => GHOSTTY_KEY_COMMA,
        KeyCode::Digit0 => GHOSTTY_KEY_DIGIT_0,
        KeyCode::Digit1 => GHOSTTY_KEY_DIGIT_1,
        KeyCode::Digit2 => GHOSTTY_KEY_DIGIT_2,
        KeyCode::Digit3 => GHOSTTY_KEY_DIGIT_3,
        KeyCode::Digit4 => GHOSTTY_KEY_DIGIT_4,
        KeyCode::Digit5 => GHOSTTY_KEY_DIGIT_5,
        KeyCode::Digit6 => GHOSTTY_KEY_DIGIT_6,
        KeyCode::Digit7 => GHOSTTY_KEY_DIGIT_7,
        KeyCode::Digit8 => GHOSTTY_KEY_DIGIT_8,
        KeyCode::Digit9 => GHOSTTY_KEY_DIGIT_9,
        KeyCode::Equal => GHOSTTY_KEY_EQUAL,
        KeyCode::KeyA => GHOSTTY_KEY_A,
        KeyCode::KeyB => GHOSTTY_KEY_B,
        KeyCode::KeyC => GHOSTTY_KEY_C,
        KeyCode::KeyD => GHOSTTY_KEY_D,
        KeyCode::KeyE => GHOSTTY_KEY_E,
        KeyCode::KeyF => GHOSTTY_KEY_F,
        KeyCode::KeyG => GHOSTTY_KEY_G,
        KeyCode::KeyH => GHOSTTY_KEY_H,
        KeyCode::KeyI => GHOSTTY_KEY_I,
        KeyCode::KeyJ => GHOSTTY_KEY_J,
        KeyCode::KeyK => GHOSTTY_KEY_K,
        KeyCode::KeyL => GHOSTTY_KEY_L,
        KeyCode::KeyM => GHOSTTY_KEY_M,
        KeyCode::KeyN => GHOSTTY_KEY_N,
        KeyCode::KeyO => GHOSTTY_KEY_O,
        KeyCode::KeyP => GHOSTTY_KEY_P,
        KeyCode::KeyQ => GHOSTTY_KEY_Q,
        KeyCode::KeyR => GHOSTTY_KEY_R,
        KeyCode::KeyS => GHOSTTY_KEY_S,
        KeyCode::KeyT => GHOSTTY_KEY_T,
        KeyCode::KeyU => GHOSTTY_KEY_U,
        KeyCode::KeyV => GHOSTTY_KEY_V,
        KeyCode::KeyW => GHOSTTY_KEY_W,
        KeyCode::KeyX => GHOSTTY_KEY_X,
        KeyCode::KeyY => GHOSTTY_KEY_Y,
        KeyCode::KeyZ => GHOSTTY_KEY_Z,
        KeyCode::Minus => GHOSTTY_KEY_MINUS,
        KeyCode::Period => GHOSTTY_KEY_PERIOD,
        KeyCode::Quote => GHOSTTY_KEY_QUOTE,
        KeyCode::Semicolon => GHOSTTY_KEY_SEMICOLON,
        KeyCode::Slash => GHOSTTY_KEY_SLASH,
        // Functional Keys (W3C §3.1.2)
        KeyCode::AltLeft => GHOSTTY_KEY_ALT_LEFT,
        KeyCode::AltRight => GHOSTTY_KEY_ALT_RIGHT,
        KeyCode::Backspace => GHOSTTY_KEY_BACKSPACE,
        KeyCode::CapsLock => GHOSTTY_KEY_CAPS_LOCK,
        KeyCode::ControlLeft => GHOSTTY_KEY_CONTROL_LEFT,
        KeyCode::ControlRight => GHOSTTY_KEY_CONTROL_RIGHT,
        KeyCode::Enter => GHOSTTY_KEY_ENTER,
        KeyCode::SuperLeft => GHOSTTY_KEY_META_LEFT,
        KeyCode::SuperRight => GHOSTTY_KEY_META_RIGHT,
        KeyCode::ShiftLeft => GHOSTTY_KEY_SHIFT_LEFT,
        KeyCode::ShiftRight => GHOSTTY_KEY_SHIFT_RIGHT,
        KeyCode::Space => GHOSTTY_KEY_SPACE,
        KeyCode::Tab => GHOSTTY_KEY_TAB,
        // Control Pad (W3C §3.2)
        KeyCode::Delete => GHOSTTY_KEY_DELETE,
        KeyCode::End => GHOSTTY_KEY_END,
        KeyCode::Home => GHOSTTY_KEY_HOME,
        KeyCode::Insert => GHOSTTY_KEY_INSERT,
        KeyCode::PageDown => GHOSTTY_KEY_PAGE_DOWN,
        KeyCode::PageUp => GHOSTTY_KEY_PAGE_UP,
        // Arrow Pad (W3C §3.3)
        KeyCode::ArrowDown => GHOSTTY_KEY_ARROW_DOWN,
        KeyCode::ArrowLeft => GHOSTTY_KEY_ARROW_LEFT,
        KeyCode::ArrowRight => GHOSTTY_KEY_ARROW_RIGHT,
        KeyCode::ArrowUp => GHOSTTY_KEY_ARROW_UP,
        // Function Section (W3C §3.5)
        KeyCode::Escape => GHOSTTY_KEY_ESCAPE,
        KeyCode::F1 => GHOSTTY_KEY_F1,
        KeyCode::F2 => GHOSTTY_KEY_F2,
        KeyCode::F3 => GHOSTTY_KEY_F3,
        KeyCode::F4 => GHOSTTY_KEY_F4,
        KeyCode::F5 => GHOSTTY_KEY_F5,
        KeyCode::F6 => GHOSTTY_KEY_F6,
        KeyCode::F7 => GHOSTTY_KEY_F7,
        KeyCode::F8 => GHOSTTY_KEY_F8,
        KeyCode::F9 => GHOSTTY_KEY_F9,
        KeyCode::F10 => GHOSTTY_KEY_F10,
        KeyCode::F11 => GHOSTTY_KEY_F11,
        KeyCode::F12 => GHOSTTY_KEY_F12,
        // 未映射（数字键盘、Intl*、媒体键等）：诚实降级 → None。
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::{
        GHOSTTY_KEY_A, GHOSTTY_KEY_ARROW_UP, GHOSTTY_KEY_BACKSPACE, GHOSTTY_KEY_C,
        GHOSTTY_KEY_ENTER, GHOSTTY_KEY_ACTION_PRESS, GHOSTTY_KEY_ACTION_RELEASE,
        GHOSTTY_MODS_CTRL,
    };

    #[test]
    #[cfg(windows)]
    fn encode_printable_a() {
        let mut enc = KeyEncoder::new().unwrap();
        let wk = WinitKey { key: GHOSTTY_KEY_A, mods: 0, text: Some("a".into()), action: GHOSTTY_KEY_ACTION_PRESS };
        assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&b"a"[..]));
        enc.free();
    }

    #[test]
    #[cfg(windows)]
    fn encode_ctrl_c_is_etx() {
        let mut enc = KeyEncoder::new().unwrap();
        let wk = WinitKey { key: GHOSTTY_KEY_C, mods: GHOSTTY_MODS_CTRL, text: None, action: GHOSTTY_KEY_ACTION_PRESS };
        assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&[0x03u8][..]));
        enc.free();
    }

    // 注：brief 原名 `encode_arrow_up_is_esc_A`（大写 A 指转义序列 `\x1b[A` 的
    // 字面字符）触发 Rust `non_snake_case` lint；改为 snake_case 保持构建零警告，
    // 断言值 `\x1b[A` 逐字不变。
    #[test]
    #[cfg(windows)]
    fn encode_arrow_up_is_esc_a() {
        let mut enc = KeyEncoder::new().unwrap();
        let wk = WinitKey { key: GHOSTTY_KEY_ARROW_UP, mods: 0, text: None, action: GHOSTTY_KEY_ACTION_PRESS };
        assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&b"\x1b[A"[..]));
        enc.free();
    }

    #[test]
    fn encoded_to_string_rejects_invalid_utf8() {
        assert!(matches!(encoded_to_string(&[0xff, 0xfe]), Err(RenderError::EncodeUtf8)));
    }

    #[test]
    #[cfg(windows)]
    fn encode_enter_is_cr_without_text() {
        // ENTER 无文本也从逻辑键派生 "\r"（PC-style 路径）——justify from_winit
        // 过滤 C0 文本（winit 对 Enter 给 Some("\r")，set_utf8 契约禁止 C0 文本）。
        let mut enc = KeyEncoder::new().unwrap();
        let wk = WinitKey { key: GHOSTTY_KEY_ENTER, mods: 0, text: None, action: GHOSTTY_KEY_ACTION_PRESS };
        assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&b"\r"[..]));
        enc.free();
    }

    #[test]
    #[cfg(windows)]
    fn encode_backspace_is_del_without_text() {
        // BACKSPACE 无文本 → 0x7f（默认 backarrow 模式），而非 winit 传的 C0 文本
        // 0x08——encoder 的规范序列优先（header: backarrow false → 0x7f）。
        let mut enc = KeyEncoder::new().unwrap();
        let wk = WinitKey { key: GHOSTTY_KEY_BACKSPACE, mods: 0, text: None, action: GHOSTTY_KEY_ACTION_PRESS };
        assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&[0x7fu8][..]));
        enc.free();
    }

    #[test]
    #[cfg(windows)]
    fn encode_release_produces_no_bytes() {
        // T6-b：RELEASE action → 0 字节 → Ok(None)（header："Not all key events
        // produce output... GHOSTTY_SUCCESS with out_written set to 0"；legacy
        // 编码只处理 press/repeat）。有/无文本皆然。
        let mut enc = KeyEncoder::new().unwrap();
        let release_arrow = WinitKey { key: GHOSTTY_KEY_ARROW_UP, mods: 0, text: None, action: GHOSTTY_KEY_ACTION_RELEASE };
        assert_eq!(enc.encode(&release_arrow).unwrap(), None);
        let release_a = WinitKey { key: GHOSTTY_KEY_A, mods: 0, text: Some("a".into()), action: GHOSTTY_KEY_ACTION_RELEASE };
        assert_eq!(enc.encode(&release_a).unwrap(), None);
        enc.free();
    }

    #[test]
    #[cfg(windows)]
    fn free_is_idempotent_and_post_free_encode_is_honest_error() {
        // T6-e：free() 幂等 + null-safe（释放后置 null，二次 free 不双重释放）。
        // free 后 encode → 库的 NULL 句柄门控（header：NULL returns
        // GHOSTTY_INVALID_VALUE）→ 诚实 Ffi 错误，非 UB。
        let mut enc = KeyEncoder::new().unwrap();
        enc.free();
        enc.free();
        let wk = WinitKey { key: GHOSTTY_KEY_A, mods: 0, text: Some("a".into()), action: GHOSTTY_KEY_ACTION_PRESS };
        assert!(matches!(enc.encode(&wk), Err(RenderError::Ffi { .. })));
    }
}
