//! `session::bus::EventBus` 集成测试：顺序投递、晚订阅无历史回放。
//!
//! R8：EventBus 自 `tessd::host` 迁至 `session::bus`（事件传输与
//! SessionEvent 同属 session 契约 crate，避免 session↔tessd 依赖环）。

use session::SessionEvent;
use session::bus::EventBus;

#[tokio::test]
async fn bus_delivers_events_in_order() {
    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    bus.publish(SessionEvent::Output {
        pane: "p1".into(),
        bytes: vec![1],
    })
    .unwrap();
    bus.publish(SessionEvent::CommandBlock {
        pane: "p1".into(),
        command: "ls".into(),
        exit_code: Some(0),
        structured: true,
    })
    .unwrap();
    assert!(matches!(
        rx.recv().await.unwrap(),
        SessionEvent::Output { .. }
    ));
    assert!(matches!(
        rx.recv().await.unwrap(),
        SessionEvent::CommandBlock { .. }
    ));
}

#[tokio::test]
async fn late_subscriber_gets_no_history() {
    let bus = EventBus::new(16);
    bus.publish(SessionEvent::Output {
        pane: "p1".into(),
        bytes: vec![1],
    })
    .unwrap();
    let mut rx = bus.subscribe();
    assert!(rx.try_recv().is_err());
}
