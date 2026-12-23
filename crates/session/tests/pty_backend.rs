//! `session::pty::PtyBackend` 集成测试。
//!
//! 回显测试以 `#[cfg(unix)]` 门控（ConPTY 运行时验证属 Phase 3，见实施计划；
//! Windows 本地 SKIP，WSL/CI 上运行）。错误路径与 pane 分配为跨平台测试，
//! Windows 上同样执行。

use session::SessionBackend;
use session::bus::EventBus;
use session::pty::PtyBackend;

/// 错误路径：shell 不存在 → `spawn` 返回 `Err(PtyError)`，不 panic。
///
/// 跨平台运行（Windows 上 ConPTY 创建成功、spawn_command 失败）。
#[test]
fn spawn_with_nonexistent_shell_returns_error() {
    let bus = EventBus::new(16);
    let result = PtyBackend::spawn("tessera-definitely-not-a-shell", &[], bus);
    assert!(result.is_err(), "spawn of a nonexistent shell must fail");
}

/// pane 分配：spawn 成功后 `list_panes` 返回后端分配的稳定 id（"pane-1"）；
/// 对未知 pane `send_input` 返回 Err。跨平台运行。
#[tokio::test]
async fn spawn_assigns_stable_pane_id() {
    let bus = EventBus::new(16);
    #[cfg(unix)]
    let backend = PtyBackend::spawn("/bin/sh", &[], bus).expect("spawn /bin/sh");
    #[cfg(windows)]
    let backend = PtyBackend::spawn("cmd.exe", &[], bus).expect("spawn cmd.exe");

    assert_eq!(backend.list_panes().await, vec!["pane-1".to_string()]);

    // 未知 pane 的输入注入走错误路径（不 panic）。
    let err = backend
        .send_input(&"no-such-pane".to_string(), "x")
        .await
        .unwrap_err();
    assert!(
        err.contains("no-such-pane"),
        "error should name the pane: {err}"
    );
}

/// 回显测试（brief Step 1）：注入的输入在 5 秒内产生包含标记的 Output 事件。
///
/// Unix 门控：Windows 上 SKIP（ConPTY 运行时验证属 Phase 3）。
#[tokio::test]
#[cfg(unix)]
async fn pty_echoes_injected_input() {
    use std::time::Duration;

    use session::SessionEvent;

    const MARKER: &[u8] = b"hello-tessera";

    let bus = EventBus::new(16);
    // 先订阅再 spawn：总线无历史回放，避免错过回显输出。
    let mut rx = bus.subscribe();
    let backend = PtyBackend::spawn("/bin/sh", &[], bus.clone()).unwrap();

    let pane = backend.list_panes().await.remove(0);
    backend
        .send_input(&pane, "echo hello-tessera\n")
        .await
        .unwrap();

    // 累积 Output 字节（标记可能跨事件分片），5 秒内确认包含 MARKER。
    let mut received: Vec<u8> = Vec::new();
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Output { bytes, .. }) => {
                    received.extend_from_slice(&bytes);
                    if received
                        .windows(MARKER.len())
                        .any(|window| window == MARKER)
                    {
                        break;
                    }
                }
                // 其他事件（CommandBlock/PaneDestroyed）与本测试无关，跳过。
                Ok(_) => {}
                Err(e) => panic!("bus recv failed unexpectedly: {e:?}"),
            }
        }
    })
    .await
    .is_ok();

    assert!(
        found,
        "timed out waiting for Output containing {MARKER:?}; received so far: {:?}",
        String::from_utf8_lossy(&received)
    );
}
