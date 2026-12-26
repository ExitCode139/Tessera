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

/// Windows 门控回归测试（T9 e2e 演示暴露的缺陷）：注入的命令必须真正在
/// cmd.exe 中**执行**（产生文件副作用），而非仅被 ConPTY 回显。
///
/// 背景：portable-pty 0.9 以 `PSEUDOCONSOLE_INHERIT_CURSOR` 创建 ConPTY，
/// ConPTY 启动时发 DSR 查询（ESC [ 6 n）并在 host 应答 CPR 之前**暂停处理
/// 输入**——host 不应答则注入字节被吞（命令永不执行）。`pty.rs` 读线程现
/// 应答 DSR（写 CPR），本测试钉扎该修复：若回归（不应答），注入命令不执行、
/// proof 文件缺失 → 测试失败。
///
/// 与 unix 回显测试的差异：回显（字节出现在 Output）在 stall 状态下也可能
/// 发生（ConPTY 回显但不投递），故本测试以**执行副作用**（proof 文件）为判据，
/// 而非回显。proof 路径用正斜杠绝对路径（cmd 接受；免反斜杠转义；cwd 无关——
/// portable-pty Windows 后端 cwd 缺省回退 USERPROFILE）。
#[tokio::test]
#[cfg(windows)]
async fn pty_injected_command_executes_on_windows() {
    use std::time::{Duration, Instant};

    use session::SessionEvent;

    let bus = EventBus::new(16);
    // 先订阅再 spawn：等待 cmd 启动输出（首个 Output 含启动 DSR），据此判定
    // 读线程已应答 CPR、ConPTY 恢复输入处理。
    let mut rx = bus.subscribe();
    let backend = PtyBackend::spawn("cmd.exe", &[], bus.clone()).unwrap();
    let pane = backend.list_panes().await.remove(0);

    let proof = std::env::temp_dir().join(format!(
        "tessera_pty_regression_{}_{}.txt",
        std::process::id(),
        rand_nonce()
    ));
    if proof.exists() {
        std::fs::remove_file(&proof).ok();
    }
    let proof_fwd = proof.to_string_lossy().replace('\\', "/");

    // 等待 cmd 启动输出（DSR + banner）；读线程在 publish 前已应答 DSR。
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Output { .. }) => break,
                Ok(_) => {}
                Err(e) => panic!("bus recv failed: {e:?}"),
            }
        }
    })
    .await;
    // CPR 经管道送达 ConPTY 的短暂延迟（DSR 在 ConPTY 创建时即发，应答极快）。
    tokio::time::sleep(Duration::from_millis(300)).await;

    backend
        .send_input(&pane, &format!("echo TESSERA_PTY_OK > {proof_fwd}\r"))
        .await
        .expect("send_input to live pane");

    // 轮询 proof 文件（cmd 异步执行）；5 秒期限。
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if proof.exists() {
            let content = std::fs::read_to_string(&proof).unwrap_or_default();
            std::fs::remove_file(&proof).ok();
            assert!(
                content.contains("TESSERA_PTY_OK"),
                "proof file content unexpected: {content:?}"
            );
            return; // 注入命令已执行——修复生效。
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "injected command did not execute (proof file {proof:?} absent after 5s) — \
         ConPTY input stall regression? (DSR/CPR handshake in pty.rs reader thread)"
    );
}

/// 测试内唯一后缀（防同进程并行测试 / 残留文件冲突）：纳秒时间戳。
#[cfg(windows)]
fn rand_nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// pane-exit 增量（brief 测试 1）：自退 shell → waiter 观察退出 → **恰一个**
/// [`SessionEvent::PaneDestroyed`] + pane 移除。跨平台运行——Windows 原生跑
/// 即本 fix 的证明：ConPTY 下 child 退出不产生 EOF，旧实现（读线程发布）该
/// 事件永不发布 → 本测试 5s deadline 超时失败。
///
/// 时序（brief M1）：windows 上 reader 永不置位 reader_done → waiter 消费满
/// 500ms drain-wait 后发布；unix 上 EOF（≈child 退出）即时置位 → 提前发布。
/// 断言全为 deadline + recv/轮询（R38，无固定 sleep）。
#[tokio::test]
async fn pane_destroyed_published_on_shell_exit() {
    use std::time::{Duration, Instant};

    use session::SessionEvent;

    let bus = EventBus::new(16);
    // 先 subscribe 再 spawn：总线无历史回放，避免错过销毁事件。
    let mut rx = bus.subscribe();
    #[cfg(windows)]
    let backend = PtyBackend::spawn("cmd.exe", &["/c", "exit 0"], bus.clone())
        .expect("spawn cmd.exe /c exit 0");
    #[cfg(unix)]
    let backend =
        PtyBackend::spawn("/bin/sh", &["-c", "exit 0"], bus.clone()).expect("spawn /bin/sh");

    // 5s deadline 内收 PaneDestroyed。
    let destroyed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::PaneDestroyed { pane }) => break pane,
                // 其他事件（Output 等）与本测试无关，跳过。
                Ok(_) => {}
                Err(e) => panic!("bus recv failed unexpectedly: {e:?}"),
            }
        }
    })
    .await
    .expect("PaneDestroyed within 5s of shell exit");
    assert_eq!(destroyed, "pane-1");

    // 收到后 500ms 观察窗：无第二个 PaneDestroyed（exactly-once，CAS 去重）。
    let mut extra = 0usize;
    let window_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < window_deadline {
        match rx.try_recv() {
            Ok(SessionEvent::PaneDestroyed { .. }) => extra += 1,
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("bus try_recv failed: {e:?}"),
        }
    }
    assert_eq!(extra, 0, "PaneDestroyed must be published exactly once");

    // pane 已移除（waiter 序：publish → retain → 信号；测试可能在 retain 前
    // 观察到事件 → 轮询至 deadline，非固定 sleep）。
    let deadline = Instant::now() + Duration::from_secs(5);
    while !backend.list_panes().await.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        backend.list_panes().await.is_empty(),
        "pane must be removed from the registry after PaneDestroyed"
    );
}

/// pane-exit 增量（brief 测试 2）：kill-on-drop——`drop(backend)` 终结长活
/// shell（cloned killer；waiter 自 spawn 起独占 child，take-from-slot 不可达）
/// → waiter 观察退出 → 发布 [`SessionEvent::PaneDestroyed`]；drop 本身有界
/// 返回（kill → waiter ≤500ms drain-wait → 信号 → join；测试完成即证）。
/// 跨平台运行。
#[tokio::test]
async fn kill_on_drop_terminates_child_and_publishes() {
    use std::time::Duration;

    use session::SessionEvent;

    let bus = EventBus::new(16);
    // 先 subscribe 再 spawn。
    let mut rx = bus.subscribe();
    #[cfg(windows)]
    let backend = PtyBackend::spawn("cmd.exe", &[], bus.clone()).expect("spawn cmd.exe");
    #[cfg(unix)]
    let backend = PtyBackend::spawn("/bin/sh", &[], bus.clone()).expect("spawn /bin/sh");

    // drop 有界：若 kill 机制回归（子进程未被终结），长活 shell 永不退出 →
    // 事件永不发布 → 下方 recv 超时失败；drop 自身亦不会 hang（信号等待
    // 5s 上限 + 仅信号成功后 join）。
    drop(backend);

    let destroyed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::PaneDestroyed { pane }) => break pane,
                Ok(_) => {}
                Err(e) => panic!("bus recv failed unexpectedly: {e:?}"),
            }
        }
    })
    .await
    .expect("PaneDestroyed within 5s of backend drop (kill-on-drop)");
    assert_eq!(destroyed, "pane-1");
}
