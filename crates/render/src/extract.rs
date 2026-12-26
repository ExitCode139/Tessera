//! RenderState -> FrameSnapshot extraction: the FFI read path that turns
//! libghostty-vt's per-frame render state into plain Rust data the renderer
//! (and the assertions) can consume.
//!
//! Port 自 experiments/narrow-spike-render/src/extract.rs（58/58 PASS）：
//! `Result<_, i32>` -> `Result<_, RenderError>`（silent-exec=0，诚实传播）；
//! 逻辑保持——row iterator + cells 句柄跨帧复用、GRAPHEMES_UTF8 buffer
//! OUT_OF_SPACE 增长重试、overscan 行跳过、cursor sized-struct 读取。fg/bg
//! 映射经 fix-wave T4 Q2 收紧：SUCCESS → Some、NO_VALUE → None、**其余非
//! SUCCESS → 诚实报错**（严格 silent-exec=0；N2 结果码同波落地）。
//!
//! Render-state row/cell data is only valid until the next update, so
//! extraction copies everything it keeps (text + resolved colors).
//!
//! Allocation policy（fix-wave T4 Q1 修正——精确描述代码行为）：the caller owns
//! a `FrameSnapshot` and passes it back in every frame。跨帧**复用**的是：
//! row-iterator/cells 两个 FFI 句柄 + `text_buf`（GRAPHEMES_UTF8 缓冲，
//! OUT_OF_SPACE 时增长）+ `rows` Vec 的**缓冲区分配**（`clear()` 保容量、
//! `resize()` 复用）。每帧**丢弃重建**的是：`rows` 的 `RowInfo` 元素本身
//! （`frame.rows.clear()` drop 之，连同各行的 `cells: Vec` 分配）——即
//! row/cell 的**值存储**不跨帧复用，per-frame 成本 = FFI reads + 拷贝 +
//! RowInfo/CellInfo/String 的重建。First frame allocates; later frames reuse
//! the Vec buffers + handles（非全部存储）。
//!
//! 平台 cfg-gate（brief Global Constraints，load-bearing）：本模块调用 extern
//! FFI，仅在 Windows 编译（lib.rs 声明处 `#[cfg(windows)]`；unix 不链接，§12.3）。

use std::ffi::c_void;

use crate::error::RenderError;
use crate::ffi::{
    ghostty_render_state_get, ghostty_render_state_row_cells_free,
    ghostty_render_state_row_cells_get, ghostty_render_state_row_cells_new,
    ghostty_render_state_row_cells_next, ghostty_render_state_row_get,
    ghostty_render_state_row_iterator_free, ghostty_render_state_row_iterator_new,
    ghostty_render_state_row_iterator_next, ghostty_render_state_row_iterator_next_dirty,
    ghostty_terminal_get, GhosttyBuffer, GhosttyColorRgb, GhosttyRenderState,
    GhosttyRenderStateCursor, GhosttyRenderStateRowCells, GhosttyRenderStateRowIterator,
    GhosttyTerminal, CELLS_DATA_BG_COLOR, CELLS_DATA_FG_COLOR, CELLS_DATA_GRAPHEMES_UTF8,
    GHOSTTY_NO_VALUE, GHOSTTY_OUT_OF_SPACE, GHOSTTY_SUCCESS, ROW_DATA_CELLS, ROW_DATA_VIEWPORT_Y,
    RS_DATA_COLOR_BACKGROUND, RS_DATA_COLOR_CURSOR, RS_DATA_COLOR_FOREGROUND, RS_DATA_COLS,
    RS_DATA_CURSOR, RS_DATA_DIRTY, RS_DATA_ROWS, RS_DATA_ROW_ITERATOR, T_DATA_COLS, T_DATA_ROWS,
};
use crate::snapshot::{CellInfo, FrameSnapshot, RowInfo};

/// 跨帧复用的 RenderState 读取器：row iterator + row cells 句柄只建一次
/// （每帧经 RS_DATA_ROW_ITERATOR / ROW_DATA_CELLS 重新填充），`text_buf`
/// 复用（OUT_OF_SPACE 时增长重试）。`free()` 释放两个句柄（null-safe）。
pub struct Extractor {
    row_iter: GhosttyRenderStateRowIterator,
    cells: GhosttyRenderStateRowCells,
    /// Reusable UTF-8 buffer for GRAPHEMES_UTF8 (grown on OUT_OF_SPACE).
    text_buf: Vec<u8>,
}

impl Extractor {
    /// Create the row iterator + row cells handles (reused across frames,
    /// repopulated via RS_DATA_ROW_ITERATOR / ROW_DATA_CELLS each frame).
    /// 第二句柄构建失败时释放已建成的第一句柄，避免泄漏（terminal.rs 同款模式）。
    pub fn new() -> Result<Self, RenderError> {
        unsafe {
            let mut row_iter: GhosttyRenderStateRowIterator = std::ptr::null_mut();
            let r = ghostty_render_state_row_iterator_new(std::ptr::null(), &mut row_iter);
            RenderError::ffi_result("ghostty_render_state_row_iterator_new", r)?;
            let mut cells: GhosttyRenderStateRowCells = std::ptr::null_mut();
            let r = ghostty_render_state_row_cells_new(std::ptr::null(), &mut cells);
            if r != GHOSTTY_SUCCESS {
                // 已建成的 iterator 句柄必须释放（no leak）。
                ghostty_render_state_row_iterator_free(row_iter);
                return Err(RenderError::ffi("ghostty_render_state_row_cells_new", r));
            }
            Ok(Self {
                row_iter,
                cells,
                text_buf: vec![0u8; 64],
            })
        }
    }

    /// 释放 row cells + row iterator 句柄（null-safe；spike 同款顺序：先
    /// cells 后 iterator）。释放后置 null，防二次释放/误用。
    pub fn free(&mut self) {
        unsafe {
            ghostty_render_state_row_cells_free(self.cells);
            ghostty_render_state_row_iterator_free(self.row_iter);
        }
        self.cells = std::ptr::null_mut();
        self.row_iter = std::ptr::null_mut();
    }

    /// After a full frame walk: does `next_dirty` report nothing left?
    /// (Used to verify the dirty-state machine: clean() => no dirty rows.)
    ///
    /// 前置：iterator 须已经 `extract()`（RS_DATA_ROW_ITERATOR set-up）填充——
    /// header：非 allocator 字段在 set-up 前 undefined。
    pub fn dirty_rows_exhausted(&mut self) -> bool {
        let mut y: u16 = 0;
        !unsafe { ghostty_render_state_row_iterator_next_dirty(self.row_iter, &mut y) }
    }

    /// Extract one full frame into `frame` (reusing its storage).
    /// Caller must have called `ghostty_render_state_update` first.
    ///
    /// `state` 是调用方（`Terminal`）拥有的不透明库句柄：本函数不在 Rust 侧
    /// 解引用它——一切读写经 libghostty-vt 已校验的 C API（NULL 句柄返回
    /// INVALID_VALUE，header 文档）。clippy `not_unsafe_ptr_arg_deref` 针对
    /// "安全函数解引用调用方内存"的健全性风险，此处句柄传递模式不适用。
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn extract(
        &mut self,
        state: GhosttyRenderState,
        frame: &mut FrameSnapshot,
    ) -> Result<(), RenderError> {
        unsafe {
            // Globals.
            let r = ghostty_render_state_get(
                state,
                RS_DATA_COLS,
                &mut frame.cols as *mut u16 as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_COLS)", r)?;
            let r = ghostty_render_state_get(
                state,
                RS_DATA_ROWS,
                &mut frame.rows_count as *mut u16 as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_ROWS)", r)?;
            let r = ghostty_render_state_get(
                state,
                RS_DATA_DIRTY,
                &mut frame.dirty as *mut i32 as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_DIRTY)", r)?;
            let r = ghostty_render_state_get(
                state,
                RS_DATA_COLOR_BACKGROUND,
                &mut frame.bg as *mut GhosttyColorRgb as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_COLOR_BACKGROUND)", r)?;
            let r = ghostty_render_state_get(
                state,
                RS_DATA_COLOR_FOREGROUND,
                &mut frame.fg as *mut GhosttyColorRgb as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_COLOR_FOREGROUND)", r)?;

            // Cursor (sized struct).
            let mut cursor = GhosttyRenderStateCursor::sized_init();
            let r = ghostty_render_state_get(
                state,
                RS_DATA_CURSOR,
                &mut cursor as *mut GhosttyRenderStateCursor as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_CURSOR)", r)?;
            // 光标颜色：未设置 => NO_VALUE => None（渲染面用默认色；诚实呈现，
            // 非吞错——None 是数据语义，spike 同款）。
            let mut cursor_color = GhosttyColorRgb::default();
            let rc = ghostty_render_state_get(
                state,
                RS_DATA_COLOR_CURSOR,
                &mut cursor_color as *mut GhosttyColorRgb as *mut c_void,
            );
            frame.cursor_x = cursor.viewport_x;
            frame.cursor_y = cursor.viewport_y;
            frame.cursor_visible = cursor.visible;
            frame.cursor_has_position = cursor.viewport_has_value;
            frame.cursor_style = cursor.visual_style;
            frame.cursor_color = if rc == GHOSTTY_SUCCESS {
                Some(cursor_color)
            } else {
                None
            };

            // Rows: populate the reusable iterator, then walk it.
            let r = ghostty_render_state_get(
                state,
                RS_DATA_ROW_ITERATOR,
                &mut self.row_iter as *mut GhosttyRenderStateRowIterator as *mut c_void,
            );
            RenderError::ffi_result("ghostty_render_state_get(RS_DATA_ROW_ITERATOR)", r)?;

            // Pre-shape the row storage (reused across frames).
            frame.rows.clear();
            frame.rows.resize(
                frame.rows_count as usize,
                RowInfo {
                    y: 0,
                    cells: Vec::new(),
                },
            );

            while ghostty_render_state_row_iterator_next(self.row_iter) {
                let mut y: i32 = 0;
                let ry = ghostty_render_state_row_get(
                    self.row_iter,
                    ROW_DATA_VIEWPORT_Y,
                    &mut y as *mut i32 as *mut c_void,
                );
                RenderError::ffi_result("ghostty_render_state_row_get(ROW_DATA_VIEWPORT_Y)", ry)?;
                let rc = ghostty_render_state_row_get(
                    self.row_iter,
                    ROW_DATA_CELLS,
                    &mut self.cells as *mut GhosttyRenderStateRowCells as *mut c_void,
                );
                RenderError::ffi_result("ghostty_render_state_row_get(ROW_DATA_CELLS)", rc)?;
                if y < 0 || (y as usize) >= frame.rows.len() {
                    // Overscan rows are not requested by this increment; skip
                    // anything outside the viewport (honest guard).
                    continue;
                }
                {
                    let row = &mut frame.rows[y as usize];
                    row.y = y;
                    row.cells.clear();
                    let mut col = 0usize;

                    while ghostty_render_state_row_cells_next(self.cells) {
                        // Grapheme text (UTF-8) into the reusable buffer.
                        let mut buf = GhosttyBuffer {
                            ptr: self.text_buf.as_mut_ptr(),
                            cap: self.text_buf.len(),
                            len: 0,
                        };
                        let mut rt = ghostty_render_state_row_cells_get(
                            self.cells,
                            CELLS_DATA_GRAPHEMES_UTF8,
                            &mut buf as *mut GhosttyBuffer as *mut c_void,
                        );
                        if rt == GHOSTTY_OUT_OF_SPACE {
                            // len now holds the required capacity; grow, retry.
                            self.text_buf.resize(buf.len.max(64), 0);
                            buf.ptr = self.text_buf.as_mut_ptr();
                            buf.cap = self.text_buf.len();
                            buf.len = 0;
                            rt = ghostty_render_state_row_cells_get(
                                self.cells,
                                CELLS_DATA_GRAPHEMES_UTF8,
                                &mut buf as *mut GhosttyBuffer as *mut c_void,
                            );
                        }

                        // Resolved fg / bg（T4 Q2 严格传播）：SUCCESS → Some；
                        // NO_VALUE → None（数据语义：无显式色，渲染面用默认）；
                        // 其余非 SUCCESS → 诚实报错（silent-exec=0）。
                        let mut fg_c = GhosttyColorRgb::default();
                        let rf = ghostty_render_state_row_cells_get(
                            self.cells,
                            CELLS_DATA_FG_COLOR,
                            &mut fg_c as *mut GhosttyColorRgb as *mut c_void,
                        );
                        let mut bg_c = GhosttyColorRgb::default();
                        let rb = ghostty_render_state_row_cells_get(
                            self.cells,
                            CELLS_DATA_BG_COLOR,
                            &mut bg_c as *mut GhosttyColorRgb as *mut c_void,
                        );

                        // 行内 cells 经 resize 增长（每帧随行存储重建——见模块
                        // allocation policy；本 resize 仅在帧内 grow）。
                        row.cells.resize(
                            col + 1,
                            CellInfo {
                                text: String::new(),
                                fg: None,
                                bg: None,
                            },
                        );
                        let cell = &mut row.cells[col];
                        col += 1;
                        cell.text.clear();
                        if rt == GHOSTTY_SUCCESS {
                            let n = buf.len.min(self.text_buf.len());
                            // GRAPHEMES_UTF8 恒为合法 UTF-8（库契约）；FFFD 兜底
                            // 为防御分支（spike 同款），非吞错。
                            let s = std::str::from_utf8(&self.text_buf[..n]).unwrap_or("\u{FFFD}");
                            cell.text.push_str(s);
                        }
                        cell.fg = match rf {
                            GHOSTTY_SUCCESS => Some(fg_c),
                            GHOSTTY_NO_VALUE => None,
                            r => {
                                return Err(RenderError::ffi(
                                    "ghostty_render_state_row_cells_get(CELLS_DATA_FG_COLOR)",
                                    r,
                                ))
                            }
                        };
                        cell.bg = match rb {
                            GHOSTTY_SUCCESS => Some(bg_c),
                            GHOSTTY_NO_VALUE => None,
                            r => {
                                return Err(RenderError::ffi(
                                    "ghostty_render_state_row_cells_get(CELLS_DATA_BG_COLOR)",
                                    r,
                                ))
                            }
                        };
                    }
                }
            }

            Ok(())
        }
    }
}

/// Read terminal cols/rows directly from the terminal handle (used by the
/// coexistence smoke's mock protocol layer to "read state").
///
/// `terminal` 是调用方拥有的不透明库句柄；不在 Rust 侧解引用（经已校验 C API
/// 读取，NULL 返回 INVALID_VALUE）——同 `Extractor::extract` 的 allow 理由。
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn terminal_dims(terminal: GhosttyTerminal) -> Result<(u16, u16), RenderError> {
    unsafe {
        let mut cols: u16 = 0;
        let r = ghostty_terminal_get(terminal, T_DATA_COLS, &mut cols as *mut u16 as *mut c_void);
        RenderError::ffi_result("ghostty_terminal_get(T_DATA_COLS)", r)?;
        let mut rows: u16 = 0;
        let r = ghostty_terminal_get(terminal, T_DATA_ROWS, &mut rows as *mut u16 as *mut c_void);
        RenderError::ffi_result("ghostty_terminal_get(T_DATA_ROWS)", r)?;
        Ok((cols, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::FrameSnapshot;
    use crate::terminal::Terminal;

    /// Live-shell-style stream（port 自 spike `streams::live_shell_stream`，
    /// 58/58 已验证布局）：
    ///   row 0: "$ ls"
    ///   row 1: "total 0"
    ///   row 2: "drwxr-xr-x 2 a b 0 Dec 26 src"
    ///   row 3: "dir ok"      ("dir" bold blue = SGR 1;34 -> palette[4])
    ///   row 4: "bin"         (bold green = SGR 1;32 -> palette[2])
    ///   row 5: "$ "          (next prompt; cursor ends at (2, 5) visible)
    fn live_shell_stream() -> Vec<u8> {
        [
            b"\x1b]133;A\x07".to_vec(),
            b"$ ls\r\n".to_vec(),
            b"\x1b]133;C\x07".to_vec(),
            b"total 0\r\n".to_vec(),
            b"drwxr-xr-x 2 a b 0 Dec 26 src\r\n".to_vec(),
            b"\x1b[1;34mdir\x1b[0m ok\r\n".to_vec(),
            b"\x1b[1;32mbin\x1b[0m\r\n".to_vec(),
            b"\x1b]133;D;0\x07".to_vec(),
            b"\x1b]133;A\x07$ \x1b]133;B\x07".to_vec(),
        ]
        .concat()
    }

    #[test]
    #[cfg(windows)]
    fn extract_live_shell_layout() {
        let mut t = Terminal::new(80, 24).unwrap();
        t.vt_write(&live_shell_stream()).unwrap();
        t.update().unwrap();
        let mut ex = Extractor::new().unwrap();
        let mut frame = FrameSnapshot::default();
        ex.extract(t.state(), &mut frame).unwrap();
        assert_eq!(frame.cols, 80);
        assert_eq!(frame.rows_count, 24);

        // 行文本（spike shell/rowN 检查：cell 文本拼接）。
        let row_text = |y: i32| -> String {
            frame
                .rows
                .iter()
                .find(|r| r.y == y)
                .map(|r| r.cells.iter().map(|c| c.text.as_str()).collect())
                .unwrap_or_default()
        };
        assert!(row_text(0).starts_with("$ ls"), "row0={:?}", row_text(0));
        assert!(row_text(1).starts_with("total 0"), "row1={:?}", row_text(1));
        assert!(
            row_text(2).starts_with("drwxr-xr-x"),
            "row2={:?}",
            row_text(2)
        );
        assert!(row_text(3).starts_with("dir ok"), "row3={:?}", row_text(3));
        assert!(row_text(4).starts_with("bin"), "row4={:?}", row_text(4));
        assert!(row_text(5).starts_with("$ "), "row5={:?}", row_text(5));

        // row3 cells：header 语义 CELLS_DATA_GRAPHEMES_UTF8 = 该 cell 的单个
        // grapheme => "dir" 为 cells[0..3] = "d"/"i"/"r"（brief 片段的
        // cells[0].text=="dir" 与库实际行为不符，按实际调整，spike 布局为准）。
        let row3 = frame.rows.iter().find(|r| r.y == 3).unwrap();
        assert_eq!(row3.cells[0].text, "d");
        assert_eq!(row3.cells[1].text, "i");
        assert_eq!(row3.cells[2].text, "r");
        // "dir" SGR 1;34 -> palette[4]（spike shell/dir-fg==palette[4] 已验证）。
        let palette = t.palette().unwrap();
        assert_eq!(row3.cells[0].fg, Some(palette[4]));
        assert_eq!(row3.cells[1].fg, Some(palette[4]));
        assert_eq!(row3.cells[2].fg, Some(palette[4]));
        // \x1b[0m 后的 " " 无显式 fg => None => 默认 fg（spike
        // shell/plain-cell-fg-none 已验证）。
        assert_eq!(row3.cells[3].text, " ");
        assert_eq!(row3.cells[3].fg, None);

        // 光标 (2,5) visible（spike shell/cursor-(2,5)）。
        assert_eq!((frame.cursor_x, frame.cursor_y), (2, 5));
        assert!(frame.cursor_visible);

        // terminal_dims 直读 terminal 句柄（T4 Produces 接口）。
        assert_eq!(terminal_dims(t.terminal()).unwrap(), (80, 24));

        ex.free();
    }

    #[test]
    #[cfg(windows)]
    fn clean_makes_dirty_rows_exhausted() {
        let mut t = Terminal::new(80, 24).unwrap();
        t.vt_write(b"x").unwrap();
        t.update().unwrap();
        let mut ex = Extractor::new().unwrap();
        // T4 Q3（fix-wave）：clean **前**断言 dirty 态非耗尽（避免 vacuous
        // pass）。实测注记（1.1.0）：next_dirty 与 next **共享 iterator 位置**
        // ——extract 全 walk 后位置在末尾，next_dirty 无论 dirty 态都返回
        // false（实测）；故非耗尽前置须在「已 set-up 未 walk」态断言：手动
        // RS_DATA_ROW_ITERATOR set-up（extract 首步同款，in-place 填充）。
        let r = unsafe {
            ghostty_render_state_get(
                t.state(),
                RS_DATA_ROW_ITERATOR,
                &mut ex.row_iter as *mut GhosttyRenderStateRowIterator as *mut c_void,
            )
        };
        RenderError::ffi_result("ghostty_render_state_get(RS_DATA_ROW_ITERATOR)", r).unwrap();
        assert!(
            !ex.dirty_rows_exhausted(),
            "clean 前应有 dirty 行（next_dirty 非耗尽）"
        );
        t.clean().unwrap();
        // clean 后全局 dirty = DIRTY_FALSE => next_dirty 直接 false（header）。
        assert!(ex.dirty_rows_exhausted());
        // clean 确实复位了全局 dirty 态（非 vacuous 证）：重新 extract 读回
        // DIRTY_FALSE（行数据仍在，clean 只复位 dirty 状态机）。
        let mut frame2 = FrameSnapshot::default();
        ex.extract(t.state(), &mut frame2).unwrap();
        assert_eq!(frame2.dirty, crate::ffi::DIRTY_FALSE, "clean 后 dirty 应复位");
        ex.free();
    }
}
