//! 协议层：MCP server + ACP client + Mediated Host Bridge（设计文档 §4.4）。
//!
//! 关键不变量（§3.3）：MCP server 与 ACP client 都通过 Mediated Host Bridge
//! 与终端核心交互，而不是直接访问 PTY 或渲染 surface。这既是安全边界，
//! 也是可替换性的保证。
//!
//! Phase 0 范围：
//! - MCP server 最小工具集：`terminal.read_scrollback`、`terminal.send_input`、
//!   `session.list`（命名刻意对齐 Intelligent Terminal WTA，§1.2/§4.4）
//! - 建议模式审批 bridge + 审计日志
//! - 工具 schema 版本化与渐进披露（风险 3 缓解）
//!
//! Phase 0 进展：审批 bridge + append-only 审计日志已实现（Task 6）；
//! MCP server 最小工具集见后续任务。

pub mod audit;
pub mod bridge;

use serde::Serialize;

/// 用户对 agent 发起操作的审批决策（建议模式，设计文档 §4.6）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalDecision {
    /// 用户确认，允许注入。
    Approve,
    /// 用户拒绝，不注入。
    Reject,
}
