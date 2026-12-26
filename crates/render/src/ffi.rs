//! Hand-written FFI subset for libghostty-vt 1.1.0 — terminal (parse layer,
//! same pattern as the S1 probe) + RENDER layer (RenderState, per-frame API)
//! + KEY layer (KeyEncoder/KeyEvent → escape sequences).
//!
//! Mirrors include/ghostty/vt/{types,terminal,render,color,build_info}.h and
//! key/{encoder,event}.h from the official 1.1.0 Windows prebuilt headers.
//! Linking is wired in build.rs (import lib ghostty-vt.lib; DLL copied next
//! to the exe).
//!
//! Result codes (types.h): SUCCESS=0, OUT_OF_MEMORY=-1, INVALID_VALUE=-2,
//! OUT_OF_SPACE=-3, NO_VALUE=-4, IO_ERROR=-5, LIMIT_EXCEEDED=-6,
//! REJECTED=-7, UNSUPPORTED=-8.
//!
//! 平台 cfg-gate（brief Global Constraints，load-bearing）：`extern "C"` 块
//! `#[cfg(windows)]`（unix 不链接，§12.3）；常量/类型/`result_name` 跨平台
//! 编译（供 unix 侧模块使用）。

#![allow(dead_code, non_camel_case_types)]

use std::ffi::c_void;

// ---- 句柄类型（均为不透明指针）----
pub type GhosttyTerminal = *mut c_void;
pub type GhosttyRenderState = *mut c_void;
pub type GhosttyRenderStateRowIterator = *mut c_void;
pub type GhosttyRenderStateRowCells = *mut c_void;
pub type GhosttyKeyEncoder = *mut c_void;
pub type GhosttyKeyEvent = *mut c_void;

// ---- GhosttyResult (types.h) ----
pub const GHOSTTY_SUCCESS: i32 = 0;
pub const GHOSTTY_OUT_OF_MEMORY: i32 = -1;
pub const GHOSTTY_INVALID_VALUE: i32 = -2;
pub const GHOSTTY_OUT_OF_SPACE: i32 = -3;
pub const GHOSTTY_NO_VALUE: i32 = -4;
pub const GHOSTTY_IO_ERROR: i32 = -5;
pub const GHOSTTY_LIMIT_EXCEEDED: i32 = -6;
pub const GHOSTTY_REJECTED: i32 = -7;
pub const GHOSTTY_UNSUPPORTED: i32 = -8;

// ---- GhosttyColorRgb (color.h): { uint8_t r, g, b; } ----
// Default derive（fix-wave derivable_impls）：u8 字段全零，与手写 impl 等价。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct GhosttyColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

// ---- GhosttyString (types.h): borrowed byte string（key event 文本用）----
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GhosttyString {
    pub ptr: *const u8,
    pub len: usize,
}

// ---- GhosttyBuffer (types.h): caller-provided byte buffer ----
// len = bytes written on SUCCESS; required capacity on OUT_OF_SPACE.
#[repr(C)]
pub struct GhosttyBuffer {
    pub ptr: *mut u8,
    pub cap: usize,
    pub len: usize,
}

// ---- GhosttyRenderStateCursor (render.h, sized struct) ----
// C layout on x86_64: size@0(8), viewport_has_value@8, viewport_x@10,
// viewport_y@12, wide_tail@14, visible@15, blinking@16, password_input@17,
// (pad 18..20), visual_style@20(4) => 24 bytes total.
#[repr(C)]
pub struct GhosttyRenderStateCursor {
    pub size: usize,
    pub viewport_has_value: bool,
    pub viewport_x: u16,
    pub viewport_y: u16,
    pub wide_tail: bool,
    pub visible: bool,
    pub blinking: bool,
    pub password_input: bool,
    pub visual_style: i32,
}

impl GhosttyRenderStateCursor {
    /// GHOSTTY_INIT_SIZED equivalent (types.h): zero + size field set.
    pub fn sized_init() -> Self {
        Self {
            size: std::mem::size_of::<Self>(),
            viewport_has_value: false,
            viewport_x: 0,
            viewport_y: 0,
            wide_tail: false,
            visible: false,
            blinking: false,
            password_input: false,
            visual_style: 0,
        }
    }
}

// ---- GhosttyCursorStyle (types.h) ----
pub const CURSOR_STYLE_BAR: i32 = 0;
pub const CURSOR_STYLE_BLOCK: i32 = 1;
pub const CURSOR_STYLE_UNDERLINE: i32 = 2;
pub const CURSOR_STYLE_BLOCK_HOLLOW: i32 = 3;

// ---- GhosttyRenderStateDirty (render.h) ----
pub const DIRTY_FALSE: i32 = 0;
pub const DIRTY_PARTIAL: i32 = 1;
pub const DIRTY_FULL: i32 = 2;

// ---- GhosttyRenderStateData (render.h) ----
pub const RS_DATA_COLS: i32 = 1; // out: u16
pub const RS_DATA_ROWS: i32 = 2; // out: u16
pub const RS_DATA_DIRTY: i32 = 3; // out: i32 (GhosttyRenderStateDirty)
pub const RS_DATA_ROW_ITERATOR: i32 = 4; // out: *GhosttyRenderStateRowIterator
pub const RS_DATA_COLOR_BACKGROUND: i32 = 5; // out: GhosttyColorRgb
pub const RS_DATA_COLOR_FOREGROUND: i32 = 6; // out: GhosttyColorRgb
pub const RS_DATA_COLOR_CURSOR: i32 = 7; // out: GhosttyColorRgb (NO_VALUE if unset)
pub const RS_DATA_COLOR_CURSOR_HAS_VALUE: i32 = 8; // out: bool
pub const RS_DATA_COLOR_PALETTE: i32 = 9; // out: GhosttyColorRgb[256]
pub const RS_DATA_CURSOR_VISUAL_STYLE: i32 = 10; // out: i32
pub const RS_DATA_CURSOR_VISIBLE: i32 = 11; // out: bool
pub const RS_DATA_CURSOR_BLINKING: i32 = 12; // out: bool
pub const RS_DATA_CURSOR_VIEWPORT_HAS_VALUE: i32 = 14; // out: bool
pub const RS_DATA_CURSOR_VIEWPORT_X: i32 = 15; // out: u16
pub const RS_DATA_CURSOR_VIEWPORT_Y: i32 = 16; // out: u16
pub const RS_DATA_CURSOR: i32 = 18; // out: GhosttyRenderStateCursor (sized)

// ---- GhosttyRenderStateRowData (render.h) ----
pub const ROW_DATA_DIRTY: i32 = 1; // out: bool
pub const ROW_DATA_CELLS: i32 = 3; // out: *GhosttyRenderStateRowCells
pub const ROW_DATA_VIEWPORT_Y: i32 = 6; // out: i32

// ---- GhosttyRenderStateRowCellsData (render.h) ----
pub const CELLS_DATA_STYLE: i32 = 2;
pub const CELLS_DATA_GRAPHEMES_LEN: i32 = 3; // out: u32
pub const CELLS_DATA_BG_COLOR: i32 = 5; // out: GhosttyColorRgb (NO_VALUE => default)
pub const CELLS_DATA_FG_COLOR: i32 = 6; // out: GhosttyColorRgb (NO_VALUE => default)
pub const CELLS_DATA_SELECTED: i32 = 7; // out: bool
pub const CELLS_DATA_GRAPHEMES_UTF8: i32 = 9; // in/out: GhosttyBuffer

// ---- GhosttyTerminalData (terminal.h) ----
pub const T_DATA_COLS: i32 = 1; // out: u16
pub const T_DATA_ROWS: i32 = 2; // out: u16

// ---- build_info.h ----
pub const BUILD_INFO_FEATURE_RENDER_STATE: i32 = 15;

// ---- key/event.h: GhosttyKeyAction ----
pub type GhosttyKeyAction = i32;
pub const GHOSTTY_KEY_ACTION_RELEASE: GhosttyKeyAction = 0;
pub const GHOSTTY_KEY_ACTION_PRESS: GhosttyKeyAction = 1;
pub const GHOSTTY_KEY_ACTION_REPEAT: GhosttyKeyAction = 2;

// ---- key/event.h: GhosttyMods（bitmask，typedef uint16_t）----
pub type GhosttyMods = u16;
pub const GHOSTTY_MODS_SHIFT: GhosttyMods = 1 << 0;
pub const GHOSTTY_MODS_CTRL: GhosttyMods = 1 << 1;
pub const GHOSTTY_MODS_ALT: GhosttyMods = 1 << 2;
pub const GHOSTTY_MODS_SUPER: GhosttyMods = 1 << 3;
pub const GHOSTTY_MODS_CAPS_LOCK: GhosttyMods = 1 << 4;
pub const GHOSTTY_MODS_NUM_LOCK: GhosttyMods = 1 << 5;
/// Right shift (only meaningful with GHOSTTY_MODS_SHIFT).
pub const GHOSTTY_MODS_SHIFT_SIDE: GhosttyMods = 1 << 6;
/// Right ctrl (only meaningful with GHOSTTY_MODS_CTRL).
pub const GHOSTTY_MODS_CTRL_SIDE: GhosttyMods = 1 << 7;
/// Right alt (only meaningful with GHOSTTY_MODS_ALT).
pub const GHOSTTY_MODS_ALT_SIDE: GhosttyMods = 1 << 8;
/// Right super (only meaningful with GHOSTTY_MODS_SUPER).
pub const GHOSTTY_MODS_SUPER_SIDE: GhosttyMods = 1 << 9;

// ---- key/event.h: GhosttyKey（物理键码，W3C UI Events code 基准）----
// C enum 按 int 传递；首增量覆盖 Latin/ASCII + 演示键集（§12.5，T6 映射所需）。
pub type GhosttyKey = i32;
pub const GHOSTTY_KEY_UNIDENTIFIED: GhosttyKey = 0;
// Writing System Keys (W3C §3.1.1)
pub const GHOSTTY_KEY_BACKQUOTE: GhosttyKey = 1;
pub const GHOSTTY_KEY_BACKSLASH: GhosttyKey = 2;
pub const GHOSTTY_KEY_BRACKET_LEFT: GhosttyKey = 3;
pub const GHOSTTY_KEY_BRACKET_RIGHT: GhosttyKey = 4;
pub const GHOSTTY_KEY_COMMA: GhosttyKey = 5;
pub const GHOSTTY_KEY_DIGIT_0: GhosttyKey = 6;
pub const GHOSTTY_KEY_DIGIT_1: GhosttyKey = 7;
pub const GHOSTTY_KEY_DIGIT_2: GhosttyKey = 8;
pub const GHOSTTY_KEY_DIGIT_3: GhosttyKey = 9;
pub const GHOSTTY_KEY_DIGIT_4: GhosttyKey = 10;
pub const GHOSTTY_KEY_DIGIT_5: GhosttyKey = 11;
pub const GHOSTTY_KEY_DIGIT_6: GhosttyKey = 12;
pub const GHOSTTY_KEY_DIGIT_7: GhosttyKey = 13;
pub const GHOSTTY_KEY_DIGIT_8: GhosttyKey = 14;
pub const GHOSTTY_KEY_DIGIT_9: GhosttyKey = 15;
pub const GHOSTTY_KEY_EQUAL: GhosttyKey = 16;
pub const GHOSTTY_KEY_A: GhosttyKey = 20;
pub const GHOSTTY_KEY_B: GhosttyKey = 21;
pub const GHOSTTY_KEY_C: GhosttyKey = 22;
pub const GHOSTTY_KEY_D: GhosttyKey = 23;
pub const GHOSTTY_KEY_E: GhosttyKey = 24;
pub const GHOSTTY_KEY_F: GhosttyKey = 25;
pub const GHOSTTY_KEY_G: GhosttyKey = 26;
pub const GHOSTTY_KEY_H: GhosttyKey = 27;
pub const GHOSTTY_KEY_I: GhosttyKey = 28;
pub const GHOSTTY_KEY_J: GhosttyKey = 29;
pub const GHOSTTY_KEY_K: GhosttyKey = 30;
pub const GHOSTTY_KEY_L: GhosttyKey = 31;
pub const GHOSTTY_KEY_M: GhosttyKey = 32;
pub const GHOSTTY_KEY_N: GhosttyKey = 33;
pub const GHOSTTY_KEY_O: GhosttyKey = 34;
pub const GHOSTTY_KEY_P: GhosttyKey = 35;
pub const GHOSTTY_KEY_Q: GhosttyKey = 36;
pub const GHOSTTY_KEY_R: GhosttyKey = 37;
pub const GHOSTTY_KEY_S: GhosttyKey = 38;
pub const GHOSTTY_KEY_T: GhosttyKey = 39;
pub const GHOSTTY_KEY_U: GhosttyKey = 40;
pub const GHOSTTY_KEY_V: GhosttyKey = 41;
pub const GHOSTTY_KEY_W: GhosttyKey = 42;
pub const GHOSTTY_KEY_X: GhosttyKey = 43;
pub const GHOSTTY_KEY_Y: GhosttyKey = 44;
pub const GHOSTTY_KEY_Z: GhosttyKey = 45;
pub const GHOSTTY_KEY_MINUS: GhosttyKey = 46;
pub const GHOSTTY_KEY_PERIOD: GhosttyKey = 47;
pub const GHOSTTY_KEY_QUOTE: GhosttyKey = 48;
pub const GHOSTTY_KEY_SEMICOLON: GhosttyKey = 49;
pub const GHOSTTY_KEY_SLASH: GhosttyKey = 50;
// Functional Keys (W3C §3.1.2)
pub const GHOSTTY_KEY_ALT_LEFT: GhosttyKey = 51;
pub const GHOSTTY_KEY_ALT_RIGHT: GhosttyKey = 52;
pub const GHOSTTY_KEY_BACKSPACE: GhosttyKey = 53;
pub const GHOSTTY_KEY_CAPS_LOCK: GhosttyKey = 54;
pub const GHOSTTY_KEY_CONTROL_LEFT: GhosttyKey = 56;
pub const GHOSTTY_KEY_CONTROL_RIGHT: GhosttyKey = 57;
pub const GHOSTTY_KEY_ENTER: GhosttyKey = 58;
pub const GHOSTTY_KEY_META_LEFT: GhosttyKey = 59;
pub const GHOSTTY_KEY_META_RIGHT: GhosttyKey = 60;
pub const GHOSTTY_KEY_SHIFT_LEFT: GhosttyKey = 61;
pub const GHOSTTY_KEY_SHIFT_RIGHT: GhosttyKey = 62;
pub const GHOSTTY_KEY_SPACE: GhosttyKey = 63;
pub const GHOSTTY_KEY_TAB: GhosttyKey = 64;
// Control Pad (W3C §3.2)
pub const GHOSTTY_KEY_DELETE: GhosttyKey = 68;
pub const GHOSTTY_KEY_END: GhosttyKey = 69;
pub const GHOSTTY_KEY_HOME: GhosttyKey = 71;
pub const GHOSTTY_KEY_INSERT: GhosttyKey = 72;
pub const GHOSTTY_KEY_PAGE_DOWN: GhosttyKey = 73;
pub const GHOSTTY_KEY_PAGE_UP: GhosttyKey = 74;
// Arrow Pad (W3C §3.3)
pub const GHOSTTY_KEY_ARROW_DOWN: GhosttyKey = 75;
pub const GHOSTTY_KEY_ARROW_LEFT: GhosttyKey = 76;
pub const GHOSTTY_KEY_ARROW_RIGHT: GhosttyKey = 77;
pub const GHOSTTY_KEY_ARROW_UP: GhosttyKey = 78;
// Function Section (W3C §3.5)
pub const GHOSTTY_KEY_ESCAPE: GhosttyKey = 120;
pub const GHOSTTY_KEY_F1: GhosttyKey = 121;
pub const GHOSTTY_KEY_F2: GhosttyKey = 122;
pub const GHOSTTY_KEY_F3: GhosttyKey = 123;
pub const GHOSTTY_KEY_F4: GhosttyKey = 124;
pub const GHOSTTY_KEY_F5: GhosttyKey = 125;
pub const GHOSTTY_KEY_F6: GhosttyKey = 126;
pub const GHOSTTY_KEY_F7: GhosttyKey = 127;
pub const GHOSTTY_KEY_F8: GhosttyKey = 128;
pub const GHOSTTY_KEY_F9: GhosttyKey = 129;
pub const GHOSTTY_KEY_F10: GhosttyKey = 130;
pub const GHOSTTY_KEY_F11: GhosttyKey = 131;
pub const GHOSTTY_KEY_F12: GhosttyKey = 132;

// ---- key/encoder.h: GhosttyKeyEncoderOption ----
pub type GhosttyKeyEncoderOption = i32;
/// Not a real option; `ghostty_key_encoder_set` returns INVALID_VALUE for it.
pub const GHOSTTY_KEY_ENCODER_OPT_INVALID: GhosttyKeyEncoderOption = 0;
/// DEC mode 1: cursor key application mode (value: bool).
pub const GHOSTTY_KEY_ENCODER_OPT_CURSOR_KEY_APPLICATION: GhosttyKeyEncoderOption = 1;
/// DEC mode 66: keypad key application mode (value: bool).
pub const GHOSTTY_KEY_ENCODER_OPT_KEYPAD_KEY_APPLICATION: GhosttyKeyEncoderOption = 2;
/// DEC mode 1035: ignore keypad with numlock (value: bool).
pub const GHOSTTY_KEY_ENCODER_OPT_IGNORE_KEYPAD_WITH_NUMLOCK: GhosttyKeyEncoderOption = 3;
/// DEC mode 1036: alt sends escape prefix (value: bool).
pub const GHOSTTY_KEY_ENCODER_OPT_ALT_ESC_PREFIX: GhosttyKeyEncoderOption = 4;
/// xterm modifyOtherKeys mode 2 (value: bool).
pub const GHOSTTY_KEY_ENCODER_OPT_MODIFY_OTHER_KEYS_STATE_2: GhosttyKeyEncoderOption = 5;
/// Kitty keyboard protocol flags (value: u8 bitmask).
pub const GHOSTTY_KEY_ENCODER_OPT_KITTY_FLAGS: GhosttyKeyEncoderOption = 6;
/// macOS option-as-alt (value: i32 enum).
pub const GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT: GhosttyKeyEncoderOption = 7;
/// Backarrow key mode (value: bool): false → 0x7f, true → 0x08.
pub const GHOSTTY_KEY_ENCODER_OPT_BACKARROW_KEY_MODE: GhosttyKeyEncoderOption = 8;
/// win32-input-mode (value: bool).
pub const GHOSTTY_KEY_ENCODER_OPT_WIN32_INPUT: GhosttyKeyEncoderOption = 9;

// ---- Kitty keyboard protocol flags (key/encoder.h) ----
pub const GHOSTTY_KITTY_KEY_DISABLED: u8 = 0;
pub const GHOSTTY_KITTY_KEY_DISAMBIGUATE: u8 = 1 << 0;
pub const GHOSTTY_KITTY_KEY_REPORT_EVENTS: u8 = 1 << 1;
pub const GHOSTTY_KITTY_KEY_REPORT_ALTERNATES: u8 = 1 << 2;
pub const GHOSTTY_KITTY_KEY_REPORT_ALL: u8 = 1 << 3;
pub const GHOSTTY_KITTY_KEY_REPORT_ASSOCIATED: u8 = 1 << 4;

/// Result-code name for honest reporting. Module-doc 九码全命名（T2 N1：
/// IO_ERROR/LIMIT_EXCEEDED/REJECTED 于 fix-wave 补齐）。
pub fn result_name(r: i32) -> &'static str {
    match r {
        GHOSTTY_SUCCESS => "SUCCESS",
        GHOSTTY_OUT_OF_MEMORY => "OUT_OF_MEMORY",
        GHOSTTY_INVALID_VALUE => "INVALID_VALUE",
        GHOSTTY_OUT_OF_SPACE => "OUT_OF_SPACE",
        GHOSTTY_NO_VALUE => "NO_VALUE",
        GHOSTTY_IO_ERROR => "IO_ERROR",
        GHOSTTY_LIMIT_EXCEEDED => "LIMIT_EXCEEDED",
        GHOSTTY_REJECTED => "REJECTED",
        GHOSTTY_UNSUPPORTED => "UNSUPPORTED",
        _ => "UNKNOWN",
    }
}

// ---- extern "C" 绑定（仅 Windows 链接；unix 侧不链接，§12.3）----
#[cfg(windows)]
unsafe extern "C" {
    // -- library identity --
    pub fn ghostty_version() -> *const std::ffi::c_char;
    pub fn ghostty_build_info(data: i32, out: *mut c_void) -> i32;

    // -- terminal (parse layer; S1-proven subset) --
    pub fn ghostty_terminal_new(
        allocator: *const c_void,
        terminal: *mut GhosttyTerminal,
        cols: u16,
        rows: u16,
    ) -> i32;
    pub fn ghostty_terminal_free(terminal: GhosttyTerminal);
    pub fn ghostty_terminal_vt_write(terminal: GhosttyTerminal, data: *const u8, len: usize);
    pub fn ghostty_terminal_resize(
        terminal: GhosttyTerminal,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> i32;
    pub fn ghostty_terminal_get(terminal: GhosttyTerminal, data: i32, out: *mut c_void) -> i32;

    // -- render state lifecycle --
    pub fn ghostty_render_state_new(
        allocator: *const c_void,
        state: *mut GhosttyRenderState,
    ) -> i32;
    pub fn ghostty_render_state_free(state: GhosttyRenderState);

    // -- render state update --
    pub fn ghostty_render_state_update(state: GhosttyRenderState, terminal: GhosttyTerminal) -> i32;
    pub fn ghostty_render_state_clean(state: GhosttyRenderState) -> i32;

    // -- render state read --
    pub fn ghostty_render_state_get(
        state: GhosttyRenderState,
        data: i32,
        out: *mut c_void,
    ) -> i32;

    // -- row iterator --
    pub fn ghostty_render_state_row_iterator_new(
        allocator: *const c_void,
        out_iterator: *mut GhosttyRenderStateRowIterator,
    ) -> i32;
    pub fn ghostty_render_state_row_iterator_free(iterator: GhosttyRenderStateRowIterator);
    pub fn ghostty_render_state_row_iterator_next(iterator: GhosttyRenderStateRowIterator) -> bool;
    pub fn ghostty_render_state_row_iterator_next_dirty(
        iterator: GhosttyRenderStateRowIterator,
        out_y: *mut u16,
    ) -> bool;
    pub fn ghostty_render_state_row_get(
        iterator: GhosttyRenderStateRowIterator,
        data: i32,
        out: *mut c_void,
    ) -> i32;

    // -- row cells --
    pub fn ghostty_render_state_row_cells_new(
        allocator: *const c_void,
        out_cells: *mut GhosttyRenderStateRowCells,
    ) -> i32;
    pub fn ghostty_render_state_row_cells_free(cells: GhosttyRenderStateRowCells);
    pub fn ghostty_render_state_row_cells_next(cells: GhosttyRenderStateRowCells) -> bool;
    pub fn ghostty_render_state_row_cells_select(
        cells: GhosttyRenderStateRowCells,
        x: u16,
    ) -> i32;
    pub fn ghostty_render_state_row_cells_get(
        cells: GhosttyRenderStateRowCells,
        data: i32,
        out: *mut c_void,
    ) -> i32;

    // -- key encoder (key/encoder.h) --
    pub fn ghostty_key_encoder_new(
        allocator: *const c_void,
        encoder: *mut GhosttyKeyEncoder,
    ) -> i32;
    pub fn ghostty_key_encoder_free(encoder: GhosttyKeyEncoder);
    pub fn ghostty_key_encoder_set(
        encoder: GhosttyKeyEncoder,
        option: GhosttyKeyEncoderOption,
        value: *const c_void,
    ) -> i32;
    pub fn ghostty_key_encoder_set_from_terminal(
        encoder: GhosttyKeyEncoder,
        terminal: GhosttyTerminal,
    ) -> i32;
    pub fn ghostty_key_encoder_encode(
        encoder: GhosttyKeyEncoder,
        event: GhosttyKeyEvent,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> i32;

    // -- key event (key/event.h) --
    pub fn ghostty_key_event_new(
        allocator: *const c_void,
        event: *mut GhosttyKeyEvent,
    ) -> i32;
    pub fn ghostty_key_event_free(event: GhosttyKeyEvent);
    pub fn ghostty_key_event_set_action(event: GhosttyKeyEvent, action: GhosttyKeyAction) -> i32;
    pub fn ghostty_key_event_set_key(event: GhosttyKeyEvent, key: GhosttyKey) -> i32;
    pub fn ghostty_key_event_set_mods(event: GhosttyKeyEvent, mods: GhosttyMods) -> i32;
    pub fn ghostty_key_event_set_utf8(event: GhosttyKeyEvent, utf8: GhosttyString) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    /// T2 N1（fix-wave）：module-doc 九码全命名——含补齐的
    /// IO_ERROR/LIMIT_EXCEEDED/REJECTED；未知码诚实 UNKNOWN。
    /// result_name 跨平台（无 extern），测试不需 cfg(windows)。
    #[test]
    fn result_name_covers_all_nine_codes() {
        assert_eq!(result_name(GHOSTTY_SUCCESS), "SUCCESS");
        assert_eq!(result_name(GHOSTTY_OUT_OF_MEMORY), "OUT_OF_MEMORY");
        assert_eq!(result_name(GHOSTTY_INVALID_VALUE), "INVALID_VALUE");
        assert_eq!(result_name(GHOSTTY_OUT_OF_SPACE), "OUT_OF_SPACE");
        assert_eq!(result_name(GHOSTTY_NO_VALUE), "NO_VALUE");
        assert_eq!(result_name(GHOSTTY_IO_ERROR), "IO_ERROR");
        assert_eq!(result_name(GHOSTTY_LIMIT_EXCEEDED), "LIMIT_EXCEEDED");
        assert_eq!(result_name(GHOSTTY_REJECTED), "REJECTED");
        assert_eq!(result_name(GHOSTTY_UNSUPPORTED), "UNSUPPORTED");
        assert_eq!(result_name(999), "UNKNOWN");
    }

    #[test]
    #[cfg(windows)]
    fn version_is_pinned() {
        unsafe {
            let v = ghostty_version();
            assert!(!v.is_null(), "ghostty_version() returned NULL");
            let s = std::ffi::CStr::from_ptr(v).to_str().unwrap();
            assert_eq!(s, "1.1.0", "libghostty-vt 版本未钉扎");
        }
    }

    #[test]
    #[cfg(windows)]
    fn frozen_layouts() {
        // ABI pin 1.1.0（x86_64）：frozen-layout 结构尺寸断言。
        assert_eq!(std::mem::size_of::<GhosttyRenderStateCursor>(), 24);
        assert_eq!(std::mem::size_of::<GhosttyColorRgb>(), 3);
        assert_eq!(std::mem::size_of::<GhosttyBuffer>(), 24);
    }

    #[test]
    #[cfg(windows)]
    fn terminal_lifecycle_and_dims() {
        unsafe {
            let mut t: GhosttyTerminal = std::ptr::null_mut();
            assert_eq!(
                ghostty_terminal_new(std::ptr::null(), &mut t, 80, 24),
                GHOSTTY_SUCCESS
            );
            ghostty_terminal_vt_write(t, b"hello".as_ptr(), 5);
            let mut cols: u16 = 0;
            assert_eq!(
                ghostty_terminal_get(t, T_DATA_COLS, &mut cols as *mut u16 as *mut c_void),
                GHOSTTY_SUCCESS
            );
            assert_eq!(cols, 80);
            ghostty_terminal_free(t);
        }
    }

    #[test]
    #[cfg(windows)]
    fn key_encoder_encodes_ascii_and_ctrlc() {
        unsafe {
            let mut enc: GhosttyKeyEncoder = std::ptr::null_mut();
            assert_eq!(
                ghostty_key_encoder_new(std::ptr::null(), &mut enc),
                GHOSTTY_SUCCESS
            );
            let mut ev: GhosttyKeyEvent = std::ptr::null_mut();
            assert_eq!(
                ghostty_key_event_new(std::ptr::null(), &mut ev),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                ghostty_key_event_set_action(ev, GHOSTTY_KEY_ACTION_PRESS),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                ghostty_key_event_set_key(ev, GHOSTTY_KEY_A),
                GHOSTTY_SUCCESS
            );
            let mut buf = [0u8; 16];
            let mut n = 0usize;
            // 实测（2026-12-26）：无文本的裸物理键码编码为 0 字节（SUCCESS，
            // out_written=0）——encoder 不从键码推断字符；布局相关文本须按
            // header 文档经 set_utf8 传入（平台 WM_CHAR 路径）。
            assert_eq!(
                ghostty_key_encoder_encode(enc, ev, buf.as_mut_ptr(), 16, &mut n),
                GHOSTTY_SUCCESS
            );
            assert_eq!(n, 0, "裸键码（无文本）应编码为 0 字节");
            // 设置布局相关文本 "a" 后编码 => b"a"。
            let text = b"a";
            assert_eq!(
                ghostty_key_event_set_utf8(
                    ev,
                    GhosttyString {
                        ptr: text.as_ptr(),
                        len: text.len(),
                    }
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                ghostty_key_encoder_encode(enc, ev, buf.as_mut_ptr(), 16, &mut n),
                GHOSTTY_SUCCESS
            );
            assert_eq!(&buf[..n], b"a");
            // Ctrl-C：key C + mods CTRL => 0x03。控制键不携带文本（header：
            // 控制键传空串，encoder 从逻辑键 + mods 派生控制序列）。
            assert_eq!(
                ghostty_key_event_set_utf8(
                    ev,
                    GhosttyString {
                        ptr: std::ptr::null(),
                        len: 0,
                    }
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                ghostty_key_event_set_key(ev, GHOSTTY_KEY_C),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                ghostty_key_event_set_mods(ev, GHOSTTY_MODS_CTRL),
                GHOSTTY_SUCCESS
            );
            assert_eq!(
                ghostty_key_encoder_encode(enc, ev, buf.as_mut_ptr(), 16, &mut n),
                GHOSTTY_SUCCESS
            );
            assert_eq!(&buf[..n], &[0x03]);
            ghostty_key_event_free(ev);
            ghostty_key_encoder_free(enc);
        }
    }
}
