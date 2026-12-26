//! `RenderError` —— 渲染面统一诚实错误类型（hand-rolled，无新依赖）。
//!
//! FFI 结果码经 `crate::ffi::result_name` 呈现；lagged / 字体缺失 / UTF-8
//! 编码失败均诚实呈现（silent-exec=0，brief Global Constraints）。

/// 渲染面统一错误类型。
#[derive(Debug)]
pub enum RenderError {
    /// FFI 调用返回非 SUCCESS 结果码；`code` 经 `result_name` 呈现。
    Ffi { op: &'static str, code: i32 },
    /// `ghostty_version()` 非钉扎的 1.1.0（ABI pin：诚实报错，不静默）。
    VersionMismatch { found: String },
    /// 字体文件缺失（T5 加载）：诚实报错，非 panic、非空白窗（失败模式 5）。
    FontNotFound { path: String },
    /// `from_utf8` 失败：`send_input(&str)` 拒收非 UTF-8（失败模式 3，§2.1）。
    EncodeUtf8,
    /// EventBus lagged：渲染状态可能落后于 shell（失败模式 1，§2.2）。
    ///
    /// **Reserved**（U11-1 注记，fix-wave）：当前 `app::handle_event` 对
    /// `RecvError::Lagged` 直接诚实 eprintln（含丢失条数），不经 Result
    /// 通道传播——本变体无产品构造点，为 plan-enum 完整性保留；未来若需
    /// 把 lagged 作为错误传播（如可见指示器管线），在此构造。
    Lagged { missed: u64 },
    /// 其他错误。
    Other(String),
}

impl RenderError {
    /// 构造 FFI 错误。
    pub fn ffi(op: &'static str, code: i32) -> Self {
        Self::Ffi { op, code }
    }

    /// 检查 FFI 结果码：SUCCESS → `Ok(())`，否则诚实报错。
    pub fn ffi_result(op: &'static str, r: i32) -> Result<(), Self> {
        if r == crate::ffi::GHOSTTY_SUCCESS {
            Ok(())
        } else {
            Err(Self::ffi(op, r))
        }
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ffi { op, code } => write!(
                f,
                "FFI {op} failed: {} ({code})",
                crate::ffi::result_name(*code)
            ),
            Self::VersionMismatch { found } => {
                write!(f, "libghostty-vt version mismatch: found {found}, pinned 1.1.0")
            }
            Self::FontNotFound { path } => write!(f, "font not found: {path}"),
            Self::EncodeUtf8 => write!(f, "input text is not valid UTF-8"),
            Self::Lagged { missed } => write!(
                f,
                "event bus lagged: {missed} messages missed (render state may be stale)"
            ),
            Self::Other(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for RenderError {}
