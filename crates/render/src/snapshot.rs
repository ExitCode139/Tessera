//! 帧数据模型 —— `CellInfo` / `RowInfo` / `FrameSnapshot`（T3）。
//!
//! Port 自 experiments/narrow-spike-render/src/render.rs 的数据部分（brief
//! Task 3 Produces，字段逐一对应）。Render-state 数据只在下次 update 前有效，
//! 故 T4 提取时把所需数据复制进这些类型。纯数据、无 extern 调用 → 跨平台
//! 编译（无 cfg gate；brief Global Constraints 平台门范围）。

use crate::ffi::GhosttyColorRgb;

/// One extracted cell (snapshot; render-state data is only valid until the
/// next update, so we copy what we need).
#[derive(Clone, Debug, Default)]
pub struct CellInfo {
    /// UTF-8 text of the cell ("" = empty).
    pub text: String,
    /// Resolved fg color (None = use default fg).
    pub fg: Option<GhosttyColorRgb>,
    /// Resolved bg color (None = use default bg).
    pub bg: Option<GhosttyColorRgb>,
}

/// One extracted row snapshot.
#[derive(Clone, Debug, Default)]
pub struct RowInfo {
    /// Viewport-relative y (0 = top row; overscan rows can be negative).
    pub y: i32,
    pub cells: Vec<CellInfo>,
}

/// Full frame snapshot extracted from a render state.
#[derive(Clone, Debug, Default)]
pub struct FrameSnapshot {
    pub cols: u16,
    /// Terminal viewport height in rows (DATA_ROWS). Distinct from `rows`
    /// (the extracted RowInfo storage).
    pub rows_count: u16,
    pub dirty: i32,
    pub bg: GhosttyColorRgb,
    pub fg: GhosttyColorRgb,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    pub cursor_has_position: bool,
    pub cursor_style: i32,
    pub cursor_color: Option<GhosttyColorRgb>,
    pub rows: Vec<RowInfo>,
}
