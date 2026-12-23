//! 会话事件总线与会话宿主骨架（设计文档 §3.1、§3.3 数据流）。

use session::{SessionBackend, SessionEvent};
use tokio::sync::broadcast;

/// 事件总线默认通道容量（守护进程入口使用）。
pub const DEFAULT_CHANNEL_CAPACITY: usize = 256;

/// [`EventBus::publish`] 返回的错误类型，与底层 `tokio::sync::broadcast`
/// 的发送错误一致。
pub type BroadcastError = broadcast::error::SendError<SessionEvent>;

/// 进程内会话事件总线：包装 `tokio::sync::broadcast`，把会话事件
/// 扇出给所有订阅者（如 MCP server、Context Engine）。
#[derive(Debug)]
pub struct EventBus {
    tx: broadcast::Sender<SessionEvent>,
}

impl EventBus {
    /// 以给定通道容量创建事件总线。
    ///
    /// # Panics
    ///
    /// `capacity` 为 0 时 panic（tokio broadcast 的限制）。
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity);
        Self { tx }
    }

    /// 订阅事件总线。新订阅者只接收订阅**之后**发布的事件（无历史回放）。
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.tx.subscribe()
    }

    /// 向所有当前订阅者发布事件。
    ///
    /// Fire-and-forget 语义：没有订阅者时事件被丢弃并返回 `Ok(())`
    /// （见 `tests/event_bus.rs::late_subscriber_gets_no_history`）。该场景下
    /// tokio 的 `send` 返回 `Err(SendError)`，此处不视为失败；`Result` 保留
    /// 供未来错误路径（如总线关闭）扩展。
    pub fn publish(&self, evt: SessionEvent) -> Result<(), BroadcastError> {
        let _ = self.tx.send(evt);
        Ok(())
    }
}

/// 会话宿主：持有事件总线与已注册后端句柄列表（设计文档 §3.1）。
///
/// Phase 0 为空壳：尚无后端注册 API；Task 2 引入 `PtyBackend` 时填充。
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
