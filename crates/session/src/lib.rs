//! 会话/多路复用层：`SessionBackend` 统一契约（设计文档 §4.3）。
//!
//! 三个实现：
//! - `TmuxBackend`：持久化/无头会话（control mode，Task 4 已实现）
//! - `ZellijBackend`：交互式编排（pipe IPC、WASM 插件生态），Phase 1 只读接入
//! - `PtyBackend`：无多路复用器环境的最小默认后端；Windows 优先路径（ConPTY）
//!
//! 风险 4 缓解（设计文档 §10）：契约收敛到最小集（pane 生命周期、命令块事件、
//! 输入注入、布局查询），非共性能力放扩展接口。
//!
//! Phase 0 进展：`PtyBackend` 已实现（Task 2）；shell integration 注入
//! 组件已实现（Task 3）；`TmuxBackend` 已实现（Task 4，control mode）。
//! Phase 1 进展：`ZellijBackend` 已实现（Task 7，**只读观测**——`zellij events`
//! JSONL 事件流 + `list_panes`；`send_input` 诚实拒绝，注入属未来任务）。

pub mod bus;
pub mod integration;
pub mod pty;
#[cfg(unix)]
pub mod tmux;
pub mod zellij;

use std::future::Future;
use std::pin::Pin;

/// 会话/窗格的唯一标识，由后端分配。
pub type PaneId = String;

/// 会话事件总线上的事件（设计文档 §3.3 数据流）。
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// 命令块边界。`structured = true` 来自 OSC 133 标记；
    /// `false` 为"时间戳 + 原始输出切片"的退化块（设计文档 §4.5(5)）。
    CommandBlock {
        pane: PaneId,
        command: String,
        exit_code: Option<i32>,
        structured: bool,
    },
    /// 原始输出块（未结构化字节，由 Context Engine 消费）。
    Output { pane: PaneId, bytes: Vec<u8> },
    /// pane 销毁（如 shell 退出）。pane 生命周期事件属最小契约集
    /// （设计文档 §3.3：事件流含创建/退出）。
    PaneDestroyed { pane: PaneId },
    /// 上下文告警（T5/D15）：token 预算截断等诚实降级信号。daemon 上下文
    /// 源（`tessd`）经 [`crate::bus::EventBus`] 发布；消费方（scrollback
    /// collector / blocks 处理器）**忽略**——告警面向订阅观测面（日志/测试），
    /// 不进入存储管线。additive 变体（R22 精神：不破坏既有事件语义）。
    ContextWarning { message: String },
}

/// 会话后端最小契约。
///
/// R9：方法使用手动 boxed future（`Pin<Box<dyn Future + Send>>`）而非裸
/// `async fn`，以保持 trait 对象安全——`tessd::host::SessionHost` 持有
/// `Box<dyn SessionBackend>`，裸 `async fn` 会破坏对象安全。
///
/// `Send` supertrait（Task 7 契约扩展，controller note 2b）：IPC server 侧
/// （`protocol::ipc`）的单一 owning task 需要把后端移入 `tokio::spawn` 的
/// 任务（future 必须 Send），而 `Box<dyn SessionBackend>` 默认不泄漏
/// auto trait——不加 supertrait 则后端无法跨任务移交。单拥有者模型
/// （bridge 独占后端），故**不要求 `Sync`**。`PtyBackend` 经
/// `Arc<Mutex<Registry>>` 天然满足；未来后端应保证状态可安全移交（加锁
/// 或独占所有权）。
pub trait SessionBackend: Send {
    /// 列出当前可见的 pane。
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>>;

    /// 以用户键入语义注入文本。
    ///
    /// 不变量（设计文档 §3.3）：一切进入终端的输入必须经过审批 bridge
    /// 并写入审计日志——该强制在 protocol 层的 Mediated Host Bridge 实施，
    /// agent 永不直接持有 PTY 句柄。
    fn send_input(
        &self,
        pane: &PaneId,
        text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
}
