//! 系统字体加载（T5）：Consolas 路径解析 + 读取；缺失 → 诚实报错。
//!
//! Port 自 experiments/narrow-spike-render/src/main.rs 的 `load_font`
//! （env 覆盖 + fs 读取），错误经 `RenderError::FontNotFound` 诚实传播
//! （Review Focus #5：字体缺失 = 报错，非 panic、非空白窗）。纯 std
//! （env/fs），无 extern 调用 → 跨平台编译（brief Global Constraints 平台门）；
//! 依赖 Consolas 的测试在 render.rs 侧 `#[cfg(windows)]`。

use crate::error::RenderError;

/// 默认字体路径（首增量固定 Consolas；§12.5 等宽假设，CJK/其他字体延迟）。
const DEFAULT_FONT_PATH: &str = r"C:\Windows\Fonts\consola.ttf";

/// env 覆盖变量：存在时替代默认路径（测试/诊断用）。
pub const FONT_ENV_VAR: &str = "TESSERA_FONT";

/// 加载系统字体字节：env [`FONT_ENV_VAR`] 可覆盖默认路径；缺失/不可读 →
/// [`RenderError::FontNotFound`]（诚实报错，携带实际尝试的路径）。
pub fn load_system_font() -> Result<Vec<u8>, RenderError> {
    let path =
        std::env::var(FONT_ENV_VAR).unwrap_or_else(|_| DEFAULT_FONT_PATH.to_string());
    std::fs::read(&path).map_err(|_| RenderError::FontNotFound { path })
}

/// 等宽 cell 尺寸估算（spike 做法）：Consolas 度量标定——advance ≈ 0.55em
/// （1126/2048），行盒 ≈ 1.22em（spike 18px → 22px 实测网格）。
/// [`cell_size`](self::cell_size)(18.0) == (10, 22)，与 spike 验证值一致。
/// 不解析字体文件、不覆盖 CJK 宽字符（§12.5 延迟）；最小 1×1 防零尺寸。
pub fn cell_size(px: f32) -> (u32, u32) {
    let w = (0.55 * px).ceil().max(1.0) as u32;
    let h = (1.22 * px).ceil().max(1.0) as u32;
    (w, h)
}
