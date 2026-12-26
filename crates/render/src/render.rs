//! 软件光栅化渲染面（T5）：glyph 光栅化（ab_glyph）+ cell/cursor 绘制到
//! `0x00RRGGBB` u32 framebuffer（Windows 上即 softbuffer 原生格式，呈现为直拷）。
//!
//! Port 自 experiments/narrow-spike-render/src/render.rs（58/58 PASS 的已验证
//! 光栅化器）；数据模型改用 `crate::snapshot`（T3/T4）。纯 Rust + ab_glyph，
//! 只用 ffi 的跨平台类型/常量，无 extern 调用 → 跨平台编译（brief Global
//! Constraints 平台门）；依赖 Consolas 的测试 `#[cfg(windows)]`。
//!
//! 诚实简化（spike-grade——非 terminal-grade，首增量 §12.5 边界）：
//! - 每 cell 一个 codepoint（无 grapheme-cluster shaping；只取首字符）
//! - 无 bold/italic 合成、无 fallback 字体、无 ligature
//! - 等宽假设：glyph 按 cell 原点 blit，固定 cell 尺寸
//! - glyph 位图按 codepoint 缓存（真实终端同样缓存）

use std::collections::HashMap;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};

use crate::ffi::GhosttyColorRgb;
use crate::snapshot::FrameSnapshot;

/// One rasterized glyph: coverage bitmap + placement offset.
#[derive(Debug)]
pub struct GlyphBitmap {
    w: u32,
    h: u32,
    /// px_bounds.min (floor) — placement offset of the bitmap's (0,0) relative
    /// to the pen position.
    ox: i32,
    oy: i32,
    /// Coverage per pixel, row-major, 0.0..=1.0.
    cov: Vec<f32>,
}

/// Glyph raster cache. Keyed by codepoint.
pub struct GlyphCache {
    font: FontVec,
    scale: PxScale,
    map: HashMap<u32, Option<GlyphBitmap>>,
    pub rasterizations: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

impl GlyphCache {
    pub fn new(font_data: Vec<u8>, px_size: f32) -> Result<Self, ab_glyph::InvalidFont> {
        let font = FontVec::try_from_vec(font_data)?;
        Ok(Self {
            font,
            scale: PxScale::from(px_size),
            map: HashMap::new(),
            rasterizations: 0,
            cache_hits: 0,
            cache_misses: 0,
        })
    }

    /// Pixel ascent (baseline offset from the top of the line box).
    pub fn ascent_px(&self) -> f32 {
        self.font.as_scaled(self.scale).ascent()
    }

    #[allow(dead_code)]
    pub fn descent_px(&self) -> f32 {
        self.font.as_scaled(self.scale).descent()
    }

    fn rasterize(&mut self, cp: u32) -> Option<GlyphBitmap> {
        let c = char::from_u32(cp)?;
        let scaled = self.font.as_scaled(self.scale);
        let glyph = scaled.scaled_glyph(c);
        let outline = scaled.outline_glyph(glyph)?;
        let bounds = outline.px_bounds();
        // Match the library's own truncation (Rasterizer::new(w as usize, ...)).
        let w = bounds.width() as u32;
        let h = bounds.height() as u32;
        if w == 0 || h == 0 {
            return None;
        }
        let mut cov = vec![0f32; (w as usize) * (h as usize)];
        outline.draw(|x, y, coverage| {
            if x < w && y < h {
                cov[(y as usize) * (w as usize) + x as usize] = coverage;
            }
        });
        self.rasterizations += 1;
        Some(GlyphBitmap {
            w,
            h,
            ox: bounds.min.x.floor() as i32,
            oy: bounds.min.y.floor() as i32,
            cov,
        })
    }

    /// Ensure the codepoint's bitmap is rasterized (no-op on hit).
    /// Separate from `get` so draw loops can borrow `fb` mutably while
    /// holding an immutable reference into the cache (disjoint fields).
    pub fn ensure(&mut self, cp: u32) {
        if self.map.contains_key(&cp) {
            self.cache_hits += 1;
            return;
        }
        self.cache_misses += 1;
        let bmp = self.rasterize(cp);
        self.map.insert(cp, bmp);
    }

    /// Immutable lookup (call `ensure` first).
    pub fn get(&self, cp: u32) -> Option<&GlyphBitmap> {
        self.map.get(&cp).and_then(|v| v.as_ref())
    }
}

/// Software framebuffer, u32 pixels in `0x00RRGGBB` form
/// (softbuffer/Win32 DIB native format — top byte unused).
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0x0000_0000; (width as usize) * (height as usize)],
        }
    }

    #[inline]
    /// Pixel index of (x, y) — row-major.
    ///
    /// # Panics
    ///
    /// Debug builds panic if (x, y) is outside the framebuffer; release builds
    /// return the (out-of-range) index — callers indexing `pixels` with it must
    /// bounds-check first (see [`in_bounds`](Self::in_bounds)). Note: internal
    /// slice-end computation may legitimately pass `x == width` as an EXCLUSIVE
    /// end (never for indexing) — see [`fill_rect`](Self::fill_rect).
    pub fn idx(&self, x: u32, y: u32) -> usize {
        debug_assert!(
            (x as usize) < self.width as usize && (y as usize) < self.height as usize,
            "idx({x}, {y}) out of bounds for {}x{} framebuffer",
            self.width,
            self.height
        );
        (y as usize) * (self.width as usize) + x as usize
    }

    pub fn in_bounds(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && (x as u32) < self.width && (y as u32) < self.height
    }

    pub fn fill(&mut self, c: GhosttyColorRgb) {
        let v = ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32;
        for px in self.pixels.iter_mut() {
            *px = v;
        }
    }

    pub fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, c: GhosttyColorRgb) {
        let v = ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32;
        // Bounds-safe: clip to the framebuffer, skip fully-outside rects.
        if x >= self.width || y >= self.height {
            return;
        }
        let x_end = (x + w).min(self.width);
        let y_end = (y + h).min(self.height);
        for yy in y..y_end {
            let start = self.idx(x, yy);
            // 排他端点经 start 派生（x_end 可 == width——idx 的越界 debug_assert
            // 只约束索引语义；算式与 idx(x_end, yy) 恒等，release 行为不变）。
            let end = start + (x_end - x) as usize;
            if start < end {
                self.pixels[start..end].fill(v);
            }
        }
    }

    /// Pixel color at (x, y) as `(r, g, b)`.
    ///
    /// # Panics
    ///
    /// Debug builds panic if (x, y) is outside the framebuffer (release builds
    /// have undefined behavior on the `pixels` index) — callers must bounds-check
    /// first (see [`in_bounds`](Self::in_bounds)).
    pub fn get_rgb(&self, x: u32, y: u32) -> (u8, u8, u8) {
        debug_assert!(
            (x as usize) < self.width as usize && (y as usize) < self.height as usize,
            "get_rgb({x}, {y}) out of bounds for {}x{} framebuffer",
            self.width,
            self.height
        );
        let px = self.pixels[self.idx(x, y)];
        (
            ((px >> 16) & 0xff) as u8,
            ((px >> 8) & 0xff) as u8,
            (px & 0xff) as u8,
        )
    }
}

/// Blit a cached glyph bitmap at pen position (pen_x, baseline_y) with color fg.
fn blit_glyph(
    fb: &mut Framebuffer,
    g: &GlyphBitmap,
    pen_x: i32,
    baseline_y: i32,
    fg: (u8, u8, u8),
) {
    for gy in 0..g.h as i32 {
        for gx in 0..g.w as i32 {
            let cov = g.cov[(gy as usize) * (g.w as usize) + gx as usize];
            if cov <= 0.0 {
                continue;
            }
            let px = pen_x + g.ox + gx;
            let py = baseline_y + g.oy + gy;
            if !fb.in_bounds(px, py) {
                continue;
            }
            let (dr, dg, db) = fb.get_rgb(px as u32, py as u32);
            let a = cov.min(1.0);
            let r = (fg.0 as f32 * a + dr as f32 * (1.0 - a)).round() as u32;
            let gg = (fg.1 as f32 * a + dg as f32 * (1.0 - a)).round() as u32;
            let b = (fg.2 as f32 * a + db as f32 * (1.0 - a)).round() as u32;
            let i = fb.idx(px as u32, py as u32);
            fb.pixels[i] = (r << 16) | (gg << 8) | b;
        }
    }
}

/// Terminal renderer: owns framebuffer geometry + glyph cache; draws a
/// FrameSnapshot into the framebuffer.
pub struct Renderer {
    pub fb: Framebuffer,
    pub cell_w: u32,
    pub cell_h: u32,
    pub baseline: i32, // baseline y offset of row 0 (px from top)
    pub cache: GlyphCache,
}

impl Renderer {
    pub fn new(
        cols: u16,
        rows: u16,
        cell_w: u32,
        cell_h: u32,
        font_data: Vec<u8>,
        font_px: f32,
    ) -> Result<Self, ab_glyph::InvalidFont> {
        let cache = GlyphCache::new(font_data, font_px)?;
        let baseline = cache.ascent_px().ceil() as i32;
        Ok(Self {
            fb: Framebuffer::new(cols as u32 * cell_w, rows as u32 * cell_h),
            cell_w,
            cell_h,
            baseline,
            cache,
        })
    }

    /// Draw one codepoint glyph at cell origin (px, py).
    #[allow(dead_code)]
    fn draw_glyph_at(&mut self, cp: u32, px: i32, py: i32, fg: (u8, u8, u8)) {
        if cp == 0x20 || cp == 0 {
            return;
        }
        self.cache.ensure(cp);
        if let Some(g) = self.cache.get(cp) {
            blit_glyph(&mut self.fb, g, px, py, fg);
        }
    }

    /// Draw a full frame (background fill -> cells -> cursor).
    pub fn draw_frame(&mut self, frame: &FrameSnapshot) {
        // 1. Background.
        self.fb.fill(frame.bg);

        // 2. Cells.
        for row in &frame.rows {
            if row.y < 0 {
                continue; // overscan above viewport: skip for first increment
            }
            let py = row.y as u32 * self.cell_h;
            if py + self.cell_h > self.fb.height {
                continue;
            }
            for (x, cell) in row.cells.iter().enumerate() {
                let px = x as u32 * self.cell_w;
                if px + self.cell_w > self.fb.width {
                    break;
                }
                // Cell background (only if it differs from the default).
                if let Some(bg) = cell.bg
                    && bg != frame.bg
                {
                    self.fb.fill_rect(px, py, self.cell_w, self.cell_h, bg);
                }
                // Cell text (first codepoint only — first-increment simplification).
                let fg = cell.fg.unwrap_or(frame.fg);
                if let Some(ch) = cell.text.chars().next() {
                    let cp = ch as u32;
                    if cp != 0x20 && cp != 0 {
                        self.cache.ensure(cp);
                        if let Some(g) = self.cache.get(cp) {
                            blit_glyph(
                                &mut self.fb,
                                g,
                                px as i32,
                                (py as i32) + self.baseline,
                                (fg.r, fg.g, fg.b),
                            );
                        }
                    }
                }
            }
        }

        // 3. Cursor (block/underline/bar; first-increment grade).
        if frame.cursor_visible && frame.cursor_has_position {
            let cx = frame.cursor_x as u32 * self.cell_w;
            let cy = frame.cursor_y as u32 * self.cell_h;
            if cx + self.cell_w <= self.fb.width && cy + self.cell_h <= self.fb.height {
                let cursor_color = frame.cursor_color.unwrap_or(frame.fg);
                match frame.cursor_style {
                    crate::ffi::CURSOR_STYLE_BAR => {
                        self.fb.fill_rect(cx, cy, 2, self.cell_h, cursor_color);
                    }
                    crate::ffi::CURSOR_STYLE_UNDERLINE => {
                        self.fb.fill_rect(
                            cx,
                            cy + self.cell_h.saturating_sub(2),
                            self.cell_w,
                            2,
                            cursor_color,
                        );
                    }
                    // BLOCK / BLOCK_HOLLOW / default: filled block (inverted look).
                    _ => {
                        self.fb.fill_rect(cx, cy, self.cell_w, self.cell_h, cursor_color);
                        // Redraw the cell's glyph on top in bg color so the
                        // character stays readable (inverted cursor).
                        if let Some(row) =
                            frame.rows.iter().find(|r| r.y == frame.cursor_y as i32)
                            && let Some(cell) = row.cells.get(frame.cursor_x as usize)
                            && let Some(ch) = cell.text.chars().next()
                        {
                            let cp = ch as u32;
                            if cp != 0x20 && cp != 0 {
                                self.cache.ensure(cp);
                                if let Some(g) = self.cache.get(cp) {
                                    blit_glyph(
                                        &mut self.fb,
                                        g,
                                        cx as i32,
                                        (cy as i32) + self.baseline,
                                        (frame.bg.r, frame.bg.g, frame.bg.b),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::error::RenderError;
    use crate::ffi::{CURSOR_STYLE_BLOCK, GhosttyColorRgb};
    use crate::font::{cell_size, load_system_font};
    use crate::snapshot::{CellInfo, RowInfo};
    use std::sync::Mutex;

    /// 触碰 `TESSERA_FONT` env 的测试串行化：cargo test 默认并行，env-变更
    /// 测试与所有 `load_system_font` 读者共用此锁，消除跨测试竞态
    /// （brief 控制器 ambiguity resolution）。`pub(crate)`：window.rs 的
    /// headless 测试（T8）同样读 `load_system_font`，共用此锁串行化。
    pub(crate) static FONT_ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn lock_font_env() -> std::sync::MutexGuard<'static, ()> {
        FONT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    #[cfg(windows)]
    fn rasterize_glyph_a_nonempty() {
        let _guard = lock_font_env();
        let data = load_system_font().expect("Consolas present on Windows");
        let mut cache = GlyphCache::new(data, 18.0).unwrap();
        cache.ensure('A' as u32);
        assert!(cache.get('A' as u32).is_some());
    }

    #[test]
    #[cfg(windows)]
    fn draw_frame_fills_bg_and_cursor() {
        let _guard = lock_font_env();
        let data = load_system_font().unwrap();
        let mut r = Renderer::new(80, 24, 10, 20, data, 18.0).unwrap();
        // struct-init（fix-wave field_reassign_with_default）：一次构造，无
        // initializer 外字段赋值。
        let frame = FrameSnapshot {
            bg: GhosttyColorRgb { r: 0, g: 0, b: 255 }, // 蓝底
            cursor_visible: true,
            cursor_has_position: true,
            cursor_x: 0,
            cursor_y: 0,
            cursor_style: CURSOR_STYLE_BLOCK,
            ..Default::default()
        };
        r.draw_frame(&frame);
        assert_eq!(r.fb.get_rgb(50, 50), (0, 0, 255)); // bg 填充
        // cursor block 在 (0,0)：该 cell 区域（0..10, 0..20）被 cursor_color
        // 覆盖（未设 cursor_color → frame.fg = 黑）。
        assert_eq!(r.fb.get_rgb(5, 5), (0, 0, 0));
        // cursor 之外仍是 bg。
        assert_eq!(r.fb.get_rgb(15, 25), (0, 0, 255));
    }

    #[test]
    fn font_missing_is_honest_error() {
        // env 指向不存在路径 => FontNotFound，非 panic（Review Focus #5）。
        let _guard = lock_font_env();
        // T5 R2（fix-wave）：恢复**先前值**而非删除——有原值则还原、无原值才
        // remove（不污染后续持锁测试；panic 展开同样经 Drop 恢复）。
        let prior = std::env::var("TESSERA_FONT").ok();
        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("TESSERA_FONT", v),
                        None => std::env::remove_var("TESSERA_FONT"),
                    }
                }
            }
        }
        let _restore = Restore(prior);
        unsafe { std::env::set_var("TESSERA_FONT", r"C:\nonexistent\x.ttf") };
        assert!(matches!(
            load_system_font(),
            Err(RenderError::FontNotFound { .. })
        ));
    }

    #[test]
    fn cell_size_matches_spike_grid() {
        // Consolas @ 18px：spike 验证过的 10×22 网格。
        assert_eq!(cell_size(18.0), (10, 22));
        assert_eq!(cell_size(12.0), (7, 15));
    }

    /// fix-wave2 回归覆盖（审查者 last-pixel 主张的实证）：`fill_rect` 触及
    /// framebuffer 最右/最底边缘（x_end == width、y_end == height）是**合法**
    /// 调用——`idx` 的越界 debug_assert 只约束索引语义，排他端点经 `start`
    /// 派生（fill_rect 内 `start + (x_end - x)`），恰填充最后一个像素且仅此
    /// 像素。debug 构建下 assert 不触发 = 主张对已提交代码不成立。
    #[test]
    fn fill_rect_last_pixel_is_exact() {
        let mut fb = Framebuffer::new(4, 3);
        fb.fill_rect(3, 2, 1, 1, GhosttyColorRgb {
            r: 255,
            g: 0,
            b: 0,
        });
        // 恰最后一个像素 (3,2)（index 11）被填充。
        assert_eq!(fb.get_rgb(3, 2), (255, 0, 0));
        // 全量扫描：其余像素仍为 0（恰 1 个非零）。
        assert_eq!(
            fb.pixels.iter().filter(|&&p| p != 0).count(),
            1,
            "应恰填充 1 个像素"
        );
        // 邻近像素未被波及（无越界写）。
        assert_eq!(fb.get_rgb(2, 2), (0, 0, 0));
        assert_eq!(fb.get_rgb(3, 1), (0, 0, 0));
    }

    /// fix-wave2 回归覆盖：draw_frame 产品路径渲染**最后一行 × 最后一列**
    /// 的 cell（80×24 网格的 (79, 23)）——边缘 fill_rect（x_end == width、
    /// y_end == height）在 debug 构建合法通过（idx debug_assert 不触发），
    /// 且像素精确落位（红块 = 最后 cell；邻行/邻列仍为帧 bg）。
    #[test]
    #[cfg(windows)]
    fn draw_frame_renders_last_row_last_col_cell() {
        let _guard = lock_font_env();
        let data = load_system_font().unwrap();
        let mut r = Renderer::new(80, 24, 10, 20, data, 18.0).unwrap();
        // 单行（y=23，最后一行）80 cell；最后一列（x=79）cell 带红 bg、
        // 无文本（纯 fill_rect 路径，像素断言精确）。
        let red = GhosttyColorRgb {
            r: 255,
            g: 0,
            b: 0,
        };
        let mut cells: Vec<CellInfo> = (0..80)
            .map(|_| CellInfo {
                text: String::new(),
                fg: None,
                bg: None,
            })
            .collect();
        cells[79].bg = Some(red);
        let frame = FrameSnapshot {
            bg: GhosttyColorRgb {
                r: 0,
                g: 0,
                b: 255,
            },
            rows: vec![RowInfo { y: 23, cells }],
            ..Default::default()
        };
        r.draw_frame(&frame);
        // 最后 cell 块（x 790..800 × y 460..480）被红填充：块左上角、
        // 块内、最右下角像素（fb 最后一像素 index 383999）。
        assert_eq!(r.fb.get_rgb(790, 460), (255, 0, 0));
        assert_eq!(r.fb.get_rgb(795, 470), (255, 0, 0));
        assert_eq!(r.fb.get_rgb(799, 479), (255, 0, 0));
        // 上一行（row 22）同列仍是帧 bg（蓝）——填充未越界。
        assert_eq!(r.fb.get_rgb(795, 459), (0, 0, 255));
        // 同行 x=78 cell（bg None）仍是帧 bg——块左缘精确。
        assert_eq!(r.fb.get_rgb(785, 470), (0, 0, 255));
    }
}
