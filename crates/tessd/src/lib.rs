//! `tessd` 库：守护进程托管、事件总线、会话宿主骨架、配置、MCP 代理。
//!
//! Phase 0（实施计划见 docs/plans/）：
//! - [`daemon`]：`tessd daemon` 真实托管（T9 Step 0——IPC 监听 + PtyBackend
//!   会话 + 优雅终止；T7 报告 §8.1 交接）；
//! - [`host::EventBus`]：基于 tokio broadcast 的会话事件总线；
//! - [`host::SessionHost`]：后端注册表（空壳——daemon 直接构建后端传 serve，
//!   注册 API 属 Phase 1 候选，见 `daemon` 模块文档决策）；
//! - [`config::Config`]：平台特定默认路径 + CLI flag/覆盖；
//! - [`mcp_proxy`]：`tessd mcp` 子命令（stdio MCP 代理，Task 7）；
//! - [`scrollback`]：scrollback ring buffer + collector（T2，D11/M5——
//!   `read_scrollback` 真实读取，关 R17）；
//! - [`agent_host`]：ACP agent 托管 + 入站路由（T4B——审批统一 bridge、
//!   allow_injection 门、断连清理；`--agent` 接线见 `daemon`）。
//! - [`context_source`]：上下文源适配器（T5——`context` assemble/scratch →
//!   `protocol::ipc::ContextSource` DTO；D15 预算 + 事件总线告警）。

pub mod agent_host;
pub mod config;
pub mod context_source;
pub mod daemon;
pub mod host;
pub mod lease;
pub mod mcp_proxy;
pub mod scrollback;
