//! 进程内会话事件总线（设计文档 §3.3 数据流）。
//!
//! R8：自 `tessd::host` 迁入——事件传输与 [`SessionEvent`]
//! 同属 session 契约 crate，避免 session↔tessd 依赖环（tessd 已依赖 session）。

use tokio::sync::broadcast;

use crate::SessionEvent;

/// [`EventBus::publish`] 返回的错误类型，与底层 `tokio::sync::broadcast`
/// 的发送错误一致。
pub type BroadcastError = broadcast::error::SendError<SessionEvent>;

/// 进程内会话事件总线：包装 `tokio::sync::broadcast`，把会话事件
/// 扇出给所有订阅者（如 MCP server、Context Engine）。
///
/// `Sender` 可克隆且克隆共享同一通道，因此总线本身可克隆
/// （后端与守护进程各持一份句柄）。
#[derive(Debug, Clone)]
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
    /// （见 `tests/bus.rs::late_subscriber_gets_no_history`）。该场景下
    /// tokio 的 `send` 返回 `Err(SendError)`，此处不视为失败；`Result` 保留
    /// 供未来错误路径（如总线关闭）扩展。
    pub fn publish(&self, evt: SessionEvent) -> Result<(), BroadcastError> {
        let _ = self.tx.send(evt);
        Ok(())
    }
}
