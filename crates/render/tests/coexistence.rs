//! T10 共存测试（设计 §12.4 / §11 准则⑥）：渲染面 + Context 面**同时**消费
//! 同一真实 EventBus，无冲突。
//!
//! RenderSurface 调用 extern FFI → 整个文件 `#![cfg(windows)]`（unix 门编译
//! 为空文件；brief Global Constraints 平台门）。
//!
//! # 诚实局限（先读此处——退出报告同步记录）
//!
//! - **局限一：context crate 无 bus-sink API**（核验：`context/src` 无
//!   EventBus/subscribe 集成；其真实处理面 =
//!   [`context::osc133::Osc133Parser::feed`] 与 `RawMark` 产出）。故可用的
//!   忠实共存形态 = **context 的真实解析器代码消费真实 bus 流**（优于 mock
//!   消费者）；产品级 sink 接线（tessd 侧把 Output 喂 context 管线）首增量
//!   不存在——本测试证「同一 bus 流可同时被两面消费」，不证产品接线（那属
//!   后续任务）。
//! - **局限二：源事件合成**：无 shell-integration 的真实 shell 不发 OSC 133
//!   （cmd.exe 不发；Phase 2 渲染面也不发）。bus（`session::bus::EventBus`）、
//!   渲染消费者（`spawn_bus_consumer`，T7 真实产品路径）、context 解析器
//!   （`Osc133Parser`，context 真实产品代码）皆真；**仅字节内容**为合成
//!   OSC 133 流。
//! - **局限三：「无冲突」判据** = 两消费者在 broadcast 通道上并发运行、都
//!   处理全部事件、bus 关闭时都干净退出（无 panic / 无挂起）；无事件丢失
//!   （broadcast 语义：每订阅者收全部；容量 256 vs 2 事件——无 Lagged 可能，
//!   lagged 诚实路径由 T7 集成测试直接构造 `RecvError::Lagged` 证明）。

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use context::osc133::{Osc133Parser, RawMark};
use render::app::{ByteQueue, RenderSurface, spawn_bus_consumer};
use render::snapshot::FrameSnapshot;
use session::bus::EventBus;
use session::SessionEvent;

/// 合成 OSC 133 流，切成**两个** bus 事件发布（exercises：解析器跨 bus 边界
/// 的 chunk 安全性 + 两消费者各见 2 个 chunk）。
///
/// 期望标记序列（仓库标记契约，osc133.rs:8-13；A=PromptStart、B=CommandStart、
/// C=OutputEnd、D;<code>=ExitCode）——恰 6 个：
/// `PromptStart, Text("$ echo hi\r\n"), CommandStart, Text("hi\r\n"),
/// OutputEnd, ExitCode(Some(0))`。
fn synthetic_events() -> (Vec<u8>, Vec<u8>) {
    (
        b"\x1b]133;A\x07$ echo hi\r\n".to_vec(),
        b"\x1b]133;B\x07hi\r\n\x1b]133;C\x07\x1b]133;D;0\x07".to_vec(),
    )
}

/// 行文本 = 该行各 cell 文本拼接（T7 同款 helper；单 grapheme cell 粒度）。
fn row_text(frame: &FrameSnapshot, y: i32) -> String {
    frame
        .rows
        .iter()
        .find(|r| r.y == y)
        .map(|r| r.cells.iter().map(|c| c.text.as_str()).collect())
        .unwrap_or_default()
}

/// 渲染面 + context 面并发消费同一真实 bus：两侧都处理全部事件、渲染面
/// framebuffer 断言、context 面 RawMark 序列断言、bus 关闭后两侧干净退出。
#[tokio::test(flavor = "multi_thread")]
async fn render_and_context_consume_bus_without_conflict() {
    let bus = EventBus::new(256);
    let queue: ByteQueue = Arc::new(Mutex::new(Vec::new()));
    let destroyed = Arc::new(AtomicBool::new(false));

    // 消费者 1（渲染面）：T7 真实路径——spawn_bus_consumer 内部**同步**
    // subscribe（函数返回即已订阅，Review Focus #2）；Output bytes push 进
    // queue（不碰 Terminal——线程模型见 app.rs）。
    let render_handle =
        spawn_bus_consumer(bus.clone(), queue.clone(), Arc::clone(&destroyed));

    // 消费者 2（context 面）：第二个真实订阅；context 真实解析器消费 Output
    // bytes；marks 收进共享状态（下方 poll-with-timeout）。锁临界区仅
    // extend/feed，绝不跨 .await（app.rs 同款锁纪律）。
    let mut rx_ctx = bus.subscribe();
    let marks: Arc<Mutex<Vec<RawMark>>> = Arc::new(Mutex::new(Vec::new()));
    let marks_for_task = Arc::clone(&marks);
    let ctx_handle = tokio::spawn(async move {
        let mut parser = Osc133Parser::new();
        while let Ok(evt) = rx_ctx.recv().await {
            if let SessionEvent::Output { bytes, .. } = evt {
                let mut guard = marks_for_task.lock().unwrap_or_else(|e| e.into_inner());
                guard.extend(parser.feed(&bytes));
            }
        }
        // Closed（bus 全部 sender drop）→ 循环结束，任务干净退出。
    });

    // 发布合成事件（两订阅都已生效——publish 在 subscribe 之后，无丢失）。
    let (evt1, evt2) = synthetic_events();
    bus
        .publish(SessionEvent::Output { pane: "p".into(), bytes: evt1 })
        .unwrap();
    bus
        .publish(SessionEvent::Output { pane: "p".into(), bytes: evt2 })
        .unwrap();

    // poll-with-timeout（R38：deadline + yield_now，非固定 sleep）：渲染面
    // queue 收到两个 chunk。T10 U10-3（fix-wave）：两循环**各自**新鲜
    // deadline——前循环耗时不挤占后循环的 5s 预算。
    let queue_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while queue.lock().unwrap_or_else(|e| e.into_inner()).len() < 2 {
        assert!(
            tokio::time::Instant::now() < queue_deadline,
            "渲染消费者 5s 内未收到两个事件 chunk"
        );
        tokio::task::yield_now().await;
    }
    // context 面：6 个标记全部产出（4 标记 + 2 文本段）。
    let marks_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while marks.lock().unwrap_or_else(|e| e.into_inner()).len() < 6 {
        assert!(
            tokio::time::Instant::now() < marks_deadline,
            "context 解析器 5s 内未产出全部标记"
        );
        tokio::task::yield_now().await;
    }

    // 渲染面断言：drain 两 chunk → feed → frame 已知布局（OSC 133 被
    // libghostty-vt 消费，无可见输出——live_shell_stream 同款语义）。
    let mut surface = RenderSurface::new(80, 24).unwrap();
    assert_eq!(surface.drain(&queue).unwrap(), 2);
    let frame = surface.frame().unwrap();
    assert!(
        row_text(&frame, 0).starts_with("$ echo hi"),
        "row0={:?}",
        row_text(&frame, 0)
    );
    assert!(row_text(&frame, 1).starts_with("hi"), "row1={:?}", row_text(&frame, 1));
    assert_eq!((frame.cursor_x, frame.cursor_y), (0, 2));

    // context 面断言：精确标记序列（broadcast 每接收者 FIFO + 解析器跨
    // chunk 安全——顺序确定性成立）。
    let got = marks.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        got,
        vec![
            RawMark::PromptStart,
            RawMark::Text(b"$ echo hi\r\n".to_vec()),
            RawMark::CommandStart,
            RawMark::Text(b"hi\r\n".to_vec()),
            RawMark::OutputEnd,
            RawMark::ExitCode(Some(0)),
        ],
    );

    // 未发布 PaneDestroyed（本测试不发布）→ 渲染生命周期信号保持 false。
    assert!(!destroyed.load(Ordering::Relaxed));

    // 干净退出（无冲突证据）：drop 全部 bus sender → 两 recv 循环得 Closed
    // → 任务退出（渲染面 handle_event 返回 false；context 面 while-let 终止）。
    // join 带 5s 超时：挂起 = 冲突/死锁证据；Err = panic 证据。
    drop(bus);
    for (name, h) in [("render", render_handle), ("context", ctx_handle)] {
        match tokio::time::timeout(Duration::from_secs(5), h).await {
            Err(_) => panic!("{name} 消费任务在 bus 关闭后 5s 内未退出（冲突/挂起）"),
            Ok(Err(e)) => panic!("{name} 消费任务 panic: {e}"),
            Ok(Ok(())) => {}
        }
    }
}
