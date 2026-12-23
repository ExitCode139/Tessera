//! 会话宿主骨架（设计文档 §3.1、§3.3 数据流）。
//!
//! R8：[`EventBus`] 已迁至 `session::bus`（事件传输与 SessionEvent 同属
//! session 契约 crate，避免 session↔tessd 依赖环）；本模块 re-export 以
//! 保持既有引用路径（`tessd::host::EventBus`）不变。

pub use session::bus::{BroadcastError, EventBus};

use session::SessionBackend;

/// 事件总线默认通道容量（守护进程入口使用）。
pub const DEFAULT_CHANNEL_CAPACITY: usize = 256;

/// 会话宿主：持有事件总线与已注册后端句柄列表（设计文档 §3.1）。
///
/// Phase 0 为空壳：尚无后端注册 API（后续任务填充）。
pub struct SessionHost {
    bus: EventBus,
    backends: Vec<Box<dyn SessionBackend>>,
}

impl SessionHost {
    /// 以给定事件总线创建空会话宿主（无后端）。
    pub fn new(bus: EventBus) -> Self {
        Self {
            bus,
            backends: Vec::new(),
        }
    }

    /// 事件总线：供后端与 CLI 订阅/发布会话事件。
    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    /// 已注册后端句柄列表。Phase 0 恒为空。
    pub fn backends(&self) -> &[Box<dyn SessionBackend>] {
        &self.backends
    }
}
