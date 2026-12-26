//! T7 集成测试：EventBus 消费者 → ByteQueue → RenderSurface（线程模型 + lagged）。
//!
//! RenderSurface/Terminal/Extractor 调用 extern FFI → 整个文件 `#![cfg(windows)]`
//! （unix 门编译为空文件，`--all-targets` 安全；brief Global Constraints 平台门）。
//!
//! 运行时裁决（T7-a，R38）：`spawn_bus_consumer` 用 `tokio::spawn`，测试跑在
//! multi_thread tokio runtime 里；**不用固定 sleep**——poll-with-timeout
//! （`yield_now` + `tokio::time::Instant` 5s deadline，超时 panic）。

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use render::app::{ByteQueue, RenderSurface, handle_event, spawn_bus_consumer};
use session::bus::EventBus;
use session::SessionEvent;
use tokio::sync::broadcast::error::RecvError;

fn empty_queue() -> ByteQueue {
    Arc::new(Mutex::new(Vec::new()))
}

fn queue_len(queue: &ByteQueue) -> usize {
    queue.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// 行文本 = 该行各 cell 文本拼接（提取粒度为单 grapheme cell，T4 实测：
/// "hello" => "h"/"e"/"l"/"l"/"o" 五个 cell，单 cell contains 会失败）。
fn row_text(frame: &render::snapshot::FrameSnapshot, y: i32) -> String {
    frame
        .rows
        .iter()
        .find(|r| r.y == y)
        .map(|r| r.cells.iter().map(|c| c.text.as_str()).collect())
        .unwrap_or_default()
}

/// brief Step 3 主测试（按 T7-a 裁决改造）：bus 发布 → 消费任务 push →
/// drain → feed → frame 断言。poll-with-timeout 取代固定 sleep。
#[tokio::test(flavor = "multi_thread")]
async fn bus_output_feeds_terminal_via_queue() {
    let bus = EventBus::new(64);
    let queue: ByteQueue = Arc::new(Mutex::new(Vec::new()));
    let destroyed = Arc::new(AtomicBool::new(false));
    // subscribe 在 spawn_bus_consumer 内同步完成（T7-e）——函数返回即已订阅，
    // 之后的 publish 不会丢（Review Focus #2 最小化）。
    let handle =
        spawn_bus_consumer(bus.clone(), queue.clone(), Arc::clone(&destroyed));
    bus.publish(SessionEvent::Output {
        pane: "p".into(),
        bytes: b"hello".to_vec(),
    })
    .unwrap();

    // poll-with-timeout（R38：非固定 sleep）：等消费任务把 bytes push 进 queue。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while queue_len(&queue) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "consumer task did not push within 5s"
        );
        tokio::task::yield_now().await;
    }

    let mut surface = RenderSurface::new(80, 24).unwrap();
    let n = surface.drain(&queue).unwrap(); // winit 线程侧 drain
    assert_eq!(n, 1);
    let frame = surface.frame().unwrap();
    assert!(
        row_text(&frame, 0).starts_with("hello"),
        "row0={:?}",
        row_text(&frame, 0)
    );
    // 输出后光标应停在 (col=5, row=0)（"hello" 之后，T3 同款语义）。
    assert_eq!((frame.cursor_x, frame.cursor_y), (5, 0));
    // Output 不应触发销毁信号（T9-f：仅 PaneDestroyed 置位）。
    assert!(!destroyed.load(Ordering::Relaxed));
    handle.abort();
}

/// drain 取出全部 chunk、逐个 feed、返回条数（不经 bus，确定性）。
#[test]
fn drain_takes_all_chunks_and_feeds_them() {
    let queue = empty_queue();
    {
        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push(b"hello\r\n".to_vec());
        q.push(b"world".to_vec());
    }
    let mut surface = RenderSurface::new(80, 24).unwrap();
    assert_eq!(surface.drain(&queue).unwrap(), 2);
    assert_eq!(queue_len(&queue), 0, "drain 应清空 queue");
    let frame = surface.frame().unwrap();
    assert!(row_text(&frame, 0).starts_with("hello"), "row0");
    assert!(row_text(&frame, 1).starts_with("world"), "row1");
}

/// frame() 反映最新写入：第二帧 extract 进同一 snapshot 存储、内容正确刷新
/// （存储复用细节在 extract.rs 内部，本测试不可观察——T7 U3 rename：原名
/// over-claim）。
#[test]
fn frame_reflects_latest_writes() {
    let mut surface = RenderSurface::new(80, 24).unwrap();
    surface.feed(b"first").unwrap();
    let f1 = surface.frame().unwrap();
    assert!(row_text(&f1, 0).starts_with("first"), "row0={:?}", row_text(&f1, 0));
    surface.feed(b"\r\nsecond").unwrap();
    let f2 = surface.frame().unwrap();
    assert!(row_text(&f2, 0).starts_with("first"), "row0");
    assert!(
        row_text(&f2, 1).starts_with("second"),
        "row1={:?}",
        row_text(&f2, 1)
    );
    // clean 传播错误路径存在且成功（DIRTY 复位，T3 实测语义）。
    surface.clean().unwrap();
}

/// handle_event：Output → push bytes；PaneDestroyed → 记日志不入队 + 置
/// destroyed 信号（T9-f）；Lagged → 诚实记录（eprintln，内容靠 code review）
/// 且循环继续（返回 true）；Closed → 返回 false（循环 break）。
/// RecvError::Lagged 可直接构造，无 flaky 集成构造（R38：容量 1 + 快速发布
/// 的 lagged 集成测试不加）。
#[test]
fn handle_event_branches_are_honest() {
    let queue = empty_queue();
    let destroyed = AtomicBool::new(false);
    // Output → push，循环继续。
    assert!(handle_event(
        Ok(SessionEvent::Output {
            pane: "p".into(),
            bytes: b"x".to_vec(),
        }),
        &queue,
        &destroyed
    ));
    assert_eq!(queue_len(&queue), 1);
    // PaneDestroyed → 不入队；置 destroyed 信号（T9-f：window::run 的 tick
    // 渲染最后一帧后退出事件循环），循环继续。
    assert!(handle_event(
        Ok(SessionEvent::PaneDestroyed { pane: "p".into() }),
        &queue,
        &destroyed
    ));
    assert!(destroyed.load(Ordering::Relaxed), "PaneDestroyed 应置销毁信号");
    assert_eq!(queue_len(&queue), 1);
    // Lagged → 不 panic、不入队、循环继续（诚实 eprintln 在函数内）。
    assert!(handle_event(Err(RecvError::Lagged(3)), &queue, &destroyed));
    assert_eq!(queue_len(&queue), 1);
    // Closed → 循环终止。
    assert!(!handle_event(Err(RecvError::Closed), &queue, &destroyed));
}
