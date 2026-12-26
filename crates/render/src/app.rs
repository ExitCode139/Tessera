//! App 接线（T7）：EventBus 消费者 → [`ByteQueue`] → [`RenderSurface`]。
//!
//! 线程模型：session 的 PTY 读循环在 tokio 任务里 `recv()` 事件，只把
//! Output bytes **push 进 queue**（不碰 Terminal——避开 Send 问题；锁临界区
//! 仅 queue，且从不跨 `.await` 持锁）。winit/主线程独占 [`RenderSurface`]
//! （持 FFI 裸句柄，非 Send），每帧 `drain(&queue)` 取走全部 bytes 逐个
//! `feed`（vt_write）再 `frame()`（update + extract）。
//!
//! lagged（失败模式 1，§12.2）：[`handle_event`] 对 `RecvError::Lagged(n)`
//! 诚实 eprintln（含丢失条数 n），不静默；可见 UI 指示属 T8/T9。
//!
//! 平台 cfg-gate（brief Global Constraints，load-bearing）：本模块经
//! Terminal/Extractor 调用 extern FFI，仅在 Windows 编译（lib.rs 声明处
//! `#[cfg(windows)]`；unix 不链接，§12.3）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use session::bus::EventBus;
use session::SessionEvent;

use crate::error::RenderError;
use crate::extract::Extractor;
use crate::ffi::GhosttyTerminal;
use crate::snapshot::FrameSnapshot;
use crate::terminal::Terminal;

/// 线程边界字节队列（**Send**）：消费任务 push，winit 线程 drain。
///
/// `std::sync::Mutex`：锁只在 push/drain 的短暂临界区持有，**从不跨
/// `.await`**。锁毒后 Vec 仍有效——经 `unwrap_or_else(|e| e.into_inner())`
/// 恢复（T5 FONT_ENV_LOCK 同款；silent-exec=0：产品路径不 `unwrap()`）。
pub type ByteQueue = Arc<Mutex<Vec<Vec<u8>>>>;

/// 锁毒恢复取锁（见 [`ByteQueue`] 文档）。
fn lock_queue(queue: &ByteQueue) -> std::sync::MutexGuard<'_, Vec<Vec<u8>>> {
    queue.lock().unwrap_or_else(|e| e.into_inner())
}

/// 处理一条 bus 事件（recv 的结果）：返回 `false` 表示循环应终止
/// （`Closed`），`true` 表示继续。纯函数式分支，集成测试可直构
/// `RecvError::Lagged` 验证（避免 flaky 的容量-1 突发构造，R38）。
///
/// - `Output` → bytes push 进 queue（本任务唯一职责；不碰 Terminal）。
/// - `CommandBlock` → 忽略（非渲染字节：OSC 133 命令块边界面向 blocks/
///   Context 管线；渲染面只消费原始 Output——数据语义，非吞错）。
/// - `ContextWarning` → 诚实 eprintln（token 预算降级信号，面向观测面；
///   session lib.rs：消费方不入存储管线，日志即其归宿）。
/// - `PaneDestroyed` → 记日志 + 置 `destroyed` 生命周期信号（T9-f / Review
///   Focus #4：[`spawn_bus_consumer`] 任务置位，`window::run` 的 ~60fps tick
///   渲染最后一帧后退出事件循环——shell 退出时窗口诚实结束，不 panic、
///   不在死 pane 上空转）。
///   **ConPTY caveat（U9-1）**：Windows ConPTY 下 session reader 永不见 EOF
///   → shell 退出时本臂**不触发**（frozen session-layer gap，follow-up 待
///   用户裁决；退出报告诚实缺口 #3）——接线正确且有单元测试（直接构造
///   `PaneDestroyed` 事件），但触发源在 ConPTY 下不存在。
/// - `Lagged(n)` → **诚实** eprintln（不静默，§12.2/Review Focus #1）：渲染
///   状态可能落后于 shell；循环继续追新事件。可见指示器属 T8/T9。
pub fn handle_event(
    result: Result<SessionEvent, RecvError>,
    queue: &ByteQueue,
    destroyed: &AtomicBool,
) -> bool {
    match result {
        Ok(SessionEvent::Output { bytes, .. }) => {
            lock_queue(queue).push(bytes);
        }
        Ok(SessionEvent::CommandBlock { .. }) => {}
        Ok(SessionEvent::ContextWarning { message }) => {
            eprintln!("render: context warning: {message}");
        }
        Ok(SessionEvent::PaneDestroyed { pane }) => {
            eprintln!("render: pane {pane} destroyed (window will close)");
            // T9-f / Review Focus #4：置生命周期信号——`window::run` 的 tick
            // 渲染最后一帧后退出事件循环（诚实结束，非 panic）。
            destroyed.store(true, Ordering::Relaxed);
        }
        Err(RecvError::Lagged(missed)) => {
            eprintln!(
                "render: event bus lagged, missed {missed} messages \
                 (render state may be stale)"
            );
        }
        Err(RecvError::Closed) => return false,
    }
    true
}

/// 订阅 bus 并 spawn 消费任务：循环 `recv()` → Output bytes push 进 queue
/// （见 [`handle_event`]）；`PaneDestroyed` 置 `destroyed` 信号（T9-f）。
/// 返回 `JoinHandle`（调用方可 `abort`）。
///
/// **先 subscribe 再返回**（T7-e/Review Focus #2）：`bus.subscribe()` 在
/// spawn **之前**同步执行——函数返回时订阅已生效，minimize 早期输出丢失
/// （bus 无历史回放，fire-and-forget）。`Receiver` 移入任务。
pub fn spawn_bus_consumer(
    bus: EventBus,
    queue: ByteQueue,
    destroyed: Arc<AtomicBool>,
) -> JoinHandle<()> {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        while handle_event(rx.recv().await, &queue, &destroyed) {}
    })
}

/// 渲染面（winit/主线程独占，**非 Send**——持 Terminal/Extractor 的
/// `*mut c_void` 句柄，故不入 `Arc<Mutex<>>`）：拥有 [`Terminal`] +
/// [`Extractor`] + 可复用 [`FrameSnapshot`] scratch。
///
/// snapshot 复用策略（T7-b 裁决）：每帧 `extract` 进 `self.snapshot`
/// （row/cell/String 存储跨帧 clear-不重分配，Extractor 的主要分配复用），
/// 再 `clone()` 返回 owned 副本——clone 成本对 demo 可接受，且保住存储复用。
pub struct RenderSurface {
    terminal: Terminal,
    extractor: Extractor,
    snapshot: FrameSnapshot,
}

impl RenderSurface {
    /// 构建 terminal + extractor。Extractor 失败时已建成的 Terminal 经其
    /// RAII Drop 自动释放（no leak，terminal.rs 同款模式），无需手动清理。
    pub fn new(cols: u16, rows: u16) -> Result<Self, RenderError> {
        let terminal = Terminal::new(cols, rows)?;
        let extractor = Extractor::new()?;
        Ok(Self {
            terminal,
            extractor,
            snapshot: FrameSnapshot::default(),
        })
    }

    /// 裸 terminal 句柄（T9-e：[`crate::input::KeyEncoder::sync_from_terminal`]
    /// 的同步源）。调用方不得使其越过本对象的生存期（[`Terminal::terminal`]
    /// 同款契约；T9 main 在 `window::run` 返回后、surface drop 前 `encoder.free()`）。
    pub fn terminal(&self) -> GhosttyTerminal {
        self.terminal.terminal()
    }

    /// 写入 VT 字节（= `Terminal::vt_write`）。
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), RenderError> {
        self.terminal.vt_write(bytes)
    }

    /// 一帧：`update`（RenderState ← terminal）+ `extract`（RenderState →
    /// 复用 snapshot）→ 返回 owned [`FrameSnapshot`]。
    pub fn frame(&mut self) -> Result<FrameSnapshot, RenderError> {
        self.terminal.update()?;
        self.extractor.extract(self.terminal.state(), &mut self.snapshot)?;
        Ok(self.snapshot.clone())
    }

    /// 取走 queue 全部 pending byte-vectors、逐个 `feed`，返回条数。
    /// 锁临界区仅「取出」（`drain(..)`），feed 在锁外——不与消费任务争锁。
    pub fn drain(&mut self, queue: &ByteQueue) -> Result<usize, RenderError> {
        let chunks = {
            let mut q = lock_queue(queue);
            let mut chunks = Vec::with_capacity(q.len());
            std::mem::swap(&mut chunks, &mut q); // 一次取走全部，锁早释放
            chunks
        };
        let n = chunks.len();
        for bytes in &chunks {
            self.feed(bytes)?;
        }
        Ok(n)
    }

    /// 复位 dirty 状态（= `Terminal::clean`）。FFI 错误诚实传播
    /// （silent-exec=0；调用方——T9 渲染循环——决定呈现方式）。
    pub fn clean(&mut self) -> Result<(), RenderError> {
        self.terminal.clean()
    }
}

impl Drop for RenderSurface {
    fn drop(&mut self) {
        // Extractor 无 Drop（T4：显式 free）——先释放其依赖 render state 的
        // 句柄（cells → iterator，null-safe 幂等）；Terminal 随后经自身 Drop
        // 释放（先 state 后 terminal）。不改 extract.rs，释放本地化于此处。
        self.extractor.free();
    }
}
