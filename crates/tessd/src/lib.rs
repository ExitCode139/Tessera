//! `tessd` 库：事件总线、会话宿主骨架、守护进程配置。
//!
//! Phase 0（实施计划见 docs/plans/）提供守护进程骨架：
//! - [`host::EventBus`]：基于 tokio broadcast 的会话事件总线；
//! - [`host::SessionHost`]：后端注册表（空壳，Task 2 填充）；
//! - [`config::Config`]：平台特定默认路径 + CLI flag 覆盖。

pub mod config;
pub mod host;
