//! `Terminal` —— libghostty-vt terminal + RenderState 的 RAII 包装（T3）。
//!
//! 拥有两个句柄（terminal 解析层 + render state），Drop 时释放（null-safe，
//! 先 state 后 terminal——spike 实测顺序）。`new` 中第二句柄构建失败时释放
//! 已建成的第一句柄，避免泄漏（spike main.rs 同款模式）。
//!
//! 平台 cfg-gate（brief Global Constraints，load-bearing）：本模块调用 extern
//! FFI，仅在 Windows 编译（lib.rs 声明处 `#[cfg(windows)]`；unix 不链接，§12.3）。

use crate::error::RenderError;
use crate::ffi::{
    GHOSTTY_SUCCESS, GhosttyColorRgb, GhosttyRenderState, GhosttyTerminal,
    RS_DATA_COLOR_PALETTE, ghostty_render_state_clean, ghostty_render_state_free,
    ghostty_render_state_get, ghostty_render_state_new, ghostty_render_state_update,
    ghostty_terminal_free, ghostty_terminal_new, ghostty_terminal_vt_write, ghostty_version,
};

/// libghostty-vt terminal + RenderState 的 RAII 包装：独占两个句柄，Drop 释放。
///
/// 不实现 Clone/Copy → 所有权唯一，Drop 恰执行一次（无双重释放）。`state()` /
/// `terminal()` 交出裸句柄供 T4/T7 直读——调用方不得使其越过本对象的生存期。
pub struct Terminal {
    terminal: GhosttyTerminal,
    state: GhosttyRenderState,
}

impl Terminal {
    /// 构建 terminal（cols×rows）+ render state。任一失败诚实报错；第二句柄
    /// 失败时释放已建成的第一句柄，避免泄漏（spike main.rs 同款模式）。
    ///
    /// 运行时版本门（U11-1，fix-wave）：`ghostty_version()` != 钉扎 1.1.0 →
    /// [`RenderError::VersionMismatch`]（不静默跑在未知 ABI 上）。所有 FFI
    /// 用户经 [`RenderSurface::new`](crate::app::RenderSurface::new) →
    /// `Terminal::new` 汇聚于此；检查先于句柄构建（fail before allocate）。
    pub fn new(cols: u16, rows: u16) -> Result<Self, RenderError> {
        unsafe {
            // 版本门：ghostty_version() 返回静态字符串（build_info.h）。
            // NULL / 非 UTF-8 → 诚实 Other（无法判定版本）；不符 →
            // VersionMismatch { found }（构造当前 reserved 变体）。
            let v = ghostty_version();
            if v.is_null() {
                return Err(RenderError::Other(
                    "ghostty_version() returned NULL".into(),
                ));
            }
            let found = std::ffi::CStr::from_ptr(v)
                .to_str()
                .map_err(|e| {
                    RenderError::Other(format!("ghostty_version() is not valid UTF-8: {e}"))
                })?;
            if found != "1.1.0" {
                return Err(RenderError::VersionMismatch {
                    found: found.to_owned(),
                });
            }
            let mut terminal: GhosttyTerminal = std::ptr::null_mut();
            let r = ghostty_terminal_new(std::ptr::null(), &mut terminal, cols, rows);
            RenderError::ffi_result("ghostty_terminal_new", r)?;
            let mut state: GhosttyRenderState = std::ptr::null_mut();
            let r = ghostty_render_state_new(std::ptr::null(), &mut state);
            if r != GHOSTTY_SUCCESS {
                // 已建成的 terminal 句柄必须释放（no leak）。
                ghostty_terminal_free(terminal);
                return Err(RenderError::ffi("ghostty_render_state_new", r));
            }
            Ok(Self { terminal, state })
        }
    }

    /// 写入 VT 字节到 terminal 解析层。FFI 签名为 void（无结果码）——该 API
    /// 本身不报告失败，无错误路径可传播（诚实注记，非吞错）。
    pub fn vt_write(&mut self, bytes: &[u8]) -> Result<(), RenderError> {
        unsafe {
            ghostty_terminal_vt_write(self.terminal, bytes.as_ptr(), bytes.len());
        }
        Ok(())
    }

    /// RenderState ← terminal 同步（每帧渲染前调用）。
    pub fn update(&mut self) -> Result<(), RenderError> {
        let r = unsafe { ghostty_render_state_update(self.state, self.terminal) };
        RenderError::ffi_result("ghostty_render_state_update", r)
    }

    /// 复位 dirty 状态（clean 后 DIRTY_FALSE，spike A.4 实测）。
    pub fn clean(&mut self) -> Result<(), RenderError> {
        let r = unsafe { ghostty_render_state_clean(self.state) };
        RenderError::ffi_result("ghostty_render_state_clean", r)
    }

    /// 裸 RenderState 句柄（T4 Extractor / T7 直读）。
    pub fn state(&self) -> GhosttyRenderState {
        self.state
    }

    /// 裸 terminal 句柄（T6/T7 直读，如 T_DATA_* / key encoder）。
    pub fn terminal(&self) -> GhosttyTerminal {
        self.terminal
    }

    /// 256 色调色板（RS_DATA_COLOR_PALETTE）。spike 实测：render_state_new
    /// 后即读，无需先 update。
    pub fn palette(&self) -> Result<Vec<GhosttyColorRgb>, RenderError> {
        let mut palette = vec![GhosttyColorRgb::default(); 256];
        let r = unsafe {
            ghostty_render_state_get(
                self.state,
                RS_DATA_COLOR_PALETTE,
                palette.as_mut_ptr() as *mut std::ffi::c_void,
            )
        };
        RenderError::ffi_result("ghostty_render_state_get(RS_DATA_COLOR_PALETTE)", r)?;
        Ok(palette)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe {
            // 释放顺序：先 RenderState 后 terminal（spike 实测）；均 null-safe。
            if !self.state.is_null() {
                ghostty_render_state_free(self.state);
            }
            if !self.terminal.is_null() {
                ghostty_terminal_free(self.terminal);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::RenderError;
    use crate::ffi::{
        DIRTY_FALSE, DIRTY_FULL, GHOSTTY_SUCCESS, GhosttyColorRgb, GhosttyRenderStateCursor,
        RS_DATA_CURSOR, RS_DATA_DIRTY, T_DATA_COLS, T_DATA_ROWS, ghostty_render_state_get,
        ghostty_terminal_get,
    };
    use std::ffi::c_void;

    #[test]
    #[cfg(windows)]
    fn terminal_write_update_clean() {
        let mut t = Terminal::new(80, 24).unwrap();
        // 尺寸经 terminal 句柄可读（T_DATA_COLS/ROWS）。
        unsafe {
            let mut cols: u16 = 0;
            assert_eq!(
                ghostty_terminal_get(
                    t.terminal(),
                    T_DATA_COLS,
                    &mut cols as *mut u16 as *mut c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(cols, 80);
            let mut rows: u16 = 0;
            assert_eq!(
                ghostty_terminal_get(
                    t.terminal(),
                    T_DATA_ROWS,
                    &mut rows as *mut u16 as *mut c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(rows, 24);
        }
        t.vt_write(b"hello\r\nworld").unwrap();
        t.update().unwrap();
        // 提取后断言（T4 Extractor 就绪前，先用 render_state_get 读 CURSOR/DIRTY
        // 验证状态推进）：写入 "hello\r\nworld" 后光标停在第 1 行第 5 列，
        // dirty 不再是 FALSE（spike 实测语义）。
        unsafe {
            let mut dirty: i32 = 0;
            assert_eq!(
                ghostty_render_state_get(
                    t.state(),
                    RS_DATA_DIRTY,
                    &mut dirty as *mut i32 as *mut c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_ne!(dirty, DIRTY_FALSE, "vt_write + update 后状态应为 dirty");
            let mut cursor = GhosttyRenderStateCursor::sized_init();
            assert_eq!(
                ghostty_render_state_get(
                    t.state(),
                    RS_DATA_CURSOR,
                    &mut cursor as *mut GhosttyRenderStateCursor as *mut c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert!(
                cursor.viewport_has_value,
                "输出后光标应有 viewport 位置"
            );
            assert_eq!(
                (cursor.viewport_x, cursor.viewport_y),
                (5, 1),
                "\"hello\\r\\nworld\" 后光标应在 (col=5, row=1)"
            );
        }
        t.clean().unwrap();
        // clean() => DIRTY_FALSE（spike A.4 实测）。
        unsafe {
            let mut dirty: i32 = DIRTY_FULL;
            assert_eq!(
                ghostty_render_state_get(
                    t.state(),
                    RS_DATA_DIRTY,
                    &mut dirty as *mut i32 as *mut c_void
                ),
                GHOSTTY_SUCCESS
            );
            assert_eq!(dirty, DIRTY_FALSE, "clean() 后 dirty 应复位为 FALSE");
        }
    }

    #[test]
    #[cfg(windows)]
    fn palette_returns_256_entries() {
        let t = Terminal::new(80, 24).unwrap();
        // spike 实测：palette 在 render_state_new 后即读（无需先 update）。
        let palette = t.palette().unwrap();
        assert_eq!(palette.len(), 256);
        // 非全零：证明 get 真实填充（零填充 vec 会全为 default）。
        assert!(
            palette.iter().any(|c| *c != GhosttyColorRgb::default()),
            "palette 应含非黑色条目（非零填充占位）"
        );
    }

    #[test]
    fn render_error_displays_ffi_name() {
        let e = RenderError::ffi("test", -2);
        assert!(e.to_string().contains("INVALID_VALUE"));
    }

    /// U11-1（fix-wave）：版本门错误变体的诚实呈现。门本身无法单测（不能
    /// 换 DLL）——代码路径 `found != "1.1.0" => VersionMismatch { found }`
    /// 经推演核验（terminal.rs `Terminal::new` 版本门段）。
    #[test]
    fn version_mismatch_error_displays_honestly() {
        let e = RenderError::VersionMismatch {
            found: "1.2.0".to_string(),
        };
        let s = e.to_string();
        assert!(s.contains("1.2.0"), "应携带实际版本: {s}");
        assert!(s.contains("1.1.0"), "应携带钉扎版本: {s}");
    }
}
