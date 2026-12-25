//! [`AcpError`]：库的公开错误类型（brief `Interfaces`）。
//!
//! SDK 错误映射规则（task-4A-report.md「SDK API 映射」节记录）：
//! - JSON-RPC 错误码 `-32022`（v2 `unsupported_protocol_version`）→
//!   [`AcpError::Version`](-32022)——brief 注释钉扎的 agent 拒绝语义。
//! - SDK 本地错误 `incoming_transport_closed`（agent 断连/退出）→
//!   [`AcpError::Protocol`]。
//! - 其余（agent 返回的 JSON-RPC 错误响应等）→ [`AcpError::Agent`](message)。
//!
//! 版本协商备注：v1-only SDK（`unstable_protocol_v2` 关）在响应送达本库之前
//! 即以 -32600 拒绝非 v1 的 `initialize` 响应（SDK 内部版本闸）→ 落
//! [`AcpError::Agent`]。[`AcpClient::initialize`](crate::AcpClient) 内的
//! `Version(选定版本)` 检查为防御性代码（v2 opt-in 构建下可达）。

use std::fmt;

/// 库的统一错误类型（brief 字面契约）。
#[derive(Debug)]
pub enum AcpError {
    /// 进程 spawn / IO 失败。
    Io(std::io::Error),
    /// 协议层失败：连接中断、帧/响应不可解析、客户端状态错误等。
    Protocol(String),
    /// agent 返回的 JSON-RPC 错误响应（携带 message）。
    Agent(String),
    /// 版本协商失败：`i64` 为 agent 选定（或拒绝码）的版本/错误码。
    Version(i64),
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::Protocol(m) => write!(f, "protocol error: {m}"),
            Self::Agent(m) => write!(f, "agent error: {m}"),
            Self::Version(v) => write!(f, "protocol version {v} unsupported"),
        }
    }
}

impl std::error::Error for AcpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for AcpError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl AcpError {
    /// v2 `unsupported_protocol_version` 的 JSON-RPC 错误码（brief 注释钉扎）。
    pub const UNSUPPORTED_PROTOCOL_VERSION_CODE: i64 = -32022;

    /// 把 SDK 错误映射为 [`AcpError`]（规则见模块文档）。
    pub(crate) fn from_sdk(e: agent_client_protocol::Error) -> Self {
        // -32022 是 v2 专属码（v1 schema ErrorCode 无此变体），按整数码比较。
        if i32::from(e.code) == Self::UNSUPPORTED_PROTOCOL_VERSION_CODE as i32 {
            return Self::Version(Self::UNSUPPORTED_PROTOCOL_VERSION_CODE);
        }
        if agent_client_protocol::is_incoming_transport_closed(&e) {
            return Self::Protocol(format!("agent connection closed: {}", e.message));
        }
        // 其余按 agent 错误响应处理（错误码 + message 保留可诊断性）。
        Self::Agent(format!("[{}] {}", i32::from(e.code), e.message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_code_constant_matches_brief() {
        assert_eq!(AcpError::UNSUPPORTED_PROTOCOL_VERSION_CODE, -32022);
    }

    #[test]
    fn io_error_converts() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "nope");
        let e: AcpError = io.into();
        assert!(matches!(e, AcpError::Io(_)));
        assert!(e.to_string().contains("nope"));
    }

    #[test]
    fn display_covers_all_variants() {
        assert!(matches!(
            AcpError::Version(2).to_string().as_str(),
            s if s.contains('2')
        ));
        assert!(AcpError::Protocol("x".into()).to_string().contains('x'));
        assert!(AcpError::Agent("y".into()).to_string().contains('y'));
    }
}
