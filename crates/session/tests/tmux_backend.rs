//! `session::tmux::TmuxBackend` 集成测试（Task 4，brief Step 1/4 + Review Focus 5）。
//!
//! 整个文件 `#![cfg(unix)]` 门控：tmux 仅 unix（Windows 上编译为空，PtyBackend
//! 仍是 Windows 路径）。需要 `tmux` 可执行文件：CI ubuntu 腿由
//! `apt-get install -y zsh tmux` 保证（25c6b46）；macOS runner 不预装 →
//! [`tmux_available`] skip 守卫干净跳过（M1 fast-follow，task-4-review）。
//!
//! **会话所有权（计划钉扎）**：每个测试创建自己的 `tess-test-*` 会话，结束
//! `kill-session` 清理；server-kill 测试用 `tmux kill-server`（会波及同服务器
//! 上所有会话），故全部测试经 [`TMUX_LOCK`] 串行化，避免并行互杀。

#![cfg(unix)]

use std::process::Command;
use std::time::Duration;

use session::SessionBackend;
use session::bus::EventBus;
use session::tmux::TmuxBackend;

/// tmux 服务器是进程级共享资源：串行化所有测试（kill-server 测试会杀掉别的
/// 测试的会话）。用 tokio Mutex：跨 `.await` 持锁是其设计用途（std Mutex 会
/// 触发 `clippy::await_holding_lock`），且无中毒语义——某测试 panic 持锁时
/// guard 随栈展开释放，后续测试继续（本身已失败）。
static TMUX_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

async fn lock_tmux() -> tokio::sync::MutexGuard<'static, ()> {
    TMUX_LOCK.lock().await
}

/// M1 fast-follow skip 守卫：tmux 二进制缺失时干净跳过（zsh e2e 同型，
/// integration.rs 的 `/bin/zsh` 存在性检查）。GitHub macOS runner 不预装
/// tmux（ubuntu 腿由 CI `apt-get install -y zsh tmux` 保证）；[`tmux_ok`]
/// 的 `.expect` 在二进制缺失时 panic——无此守卫 macOS 腿会红（continue-on-
/// error 非阻塞但毁信号完整性）。
fn tmux_available() -> bool {
    Command::new("tmux").arg("-V").output().is_ok()
}

/// 运行 tmux 命令并断言成功（测试夹具；失败即测试失败）。
fn tmux_ok(args: &[&str]) {
    let out = Command::new("tmux")
        .args(args)
        .output()
        .expect("failed to run tmux (is tmux installed?)");
    assert!(
        out.status.success(),
        "tmux {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 创建测试会话（新会话，绝不复用/触碰用户会话）；先清掉可能的同名残留。
fn create_test_session(name: &str) {
    let _ = Command::new("tmux")
        .args(["kill-session", "-t", name])
        .output();
    tmux_ok(&["new-session", "-d", "-s", name, "-x", "80", "-y", "24"]);
}

fn kill_test_session(name: &str) {
    let _ = Command::new("tmux")
        .args(["kill-session", "-t", name])
        .output();
}

/// brief Step 1：attach 后 `list_panes()` 非空（新会话恰一个 pane，id 为 tmux
/// pane id，`%` 前缀——D3 映射）。
#[tokio::test]
async fn attach_lists_panes() {
    if !tmux_available() {
        eprintln!("skipping tmux e2e: tmux binary not present");
        return;
    }
    let _lock = lock_tmux().await;
    let session = "tess-test-list";
    create_test_session(session);

    let bus = EventBus::new(16);
    let backend = TmuxBackend::attach(session, bus).expect("attach to fresh session");

    let panes = backend.list_panes().await;
    assert_eq!(
        panes.len(),
        1,
        "fresh session has exactly one pane: {panes:?}"
    );
    assert!(
        panes[0].starts_with('%'),
        "pane id is a tmux pane id (D3): {}",
        panes[0]
    );

    kill_test_session(session);
}

/// brief Step 1 核心：`send_input` 注入 `echo tmux-hello`，bus 收到含该标记的
/// `Output{pane, bytes}`。附加端到端解码证明：流中必须出现原始 CR (0x0d)——
/// tmux 转义一切 < 0x20 字节（CRLF → `\015\012` 线格式），原始 CR 只可能来自
/// 解码，故该断言排除 no-op 解码器（标记本身是可打印字符，字面穿过，不能独立
/// 证明解码）。
#[tokio::test]
async fn send_input_echoes_output() {
    if !tmux_available() {
        eprintln!("skipping tmux e2e: tmux binary not present");
        return;
    }
    let _lock = lock_tmux().await;
    let session = "tess-test-echo";
    create_test_session(session);

    let bus = EventBus::new(256);
    // 先订阅再 attach：总线无历史回放，避免错过回显（同 pty_backend 测试）。
    let mut rx = bus.subscribe();
    let backend = TmuxBackend::attach(session, bus).expect("attach");

    let pane = backend.list_panes().await.remove(0);
    backend
        .send_input(&pane, "echo tmux-hello\n")
        .await
        .expect("send_input");

    const MARKER: &[u8] = b"tmux-hello";
    let mut received: Vec<u8> = Vec::new();
    let mut found_marker = false;
    let mut found_decoded_cr = false;
    let complete = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(session::SessionEvent::Output { bytes, .. }) => {
                    received.extend_from_slice(&bytes);
                    found_marker |= received
                        .windows(MARKER.len())
                        .any(|window| window == MARKER);
                    // 八进制解码的端到端证明：pane 输出含被 tmux 转义的控制
                    // 字符（回显/命令输出以 `\015\012` 线格式携带 CRLF）。tmux
                    // 把一切 < 0x20 字节转义，故原始 CR (0x0d) 不可能字面穿过——
                    // received 含 0x0d 当且仅当解码生效（no-op 解码器会留下
                    // `\015` 字面量而非 0x0d）。
                    found_decoded_cr |= received.contains(&0x0d);
                    if found_marker && found_decoded_cr {
                        break;
                    }
                }
                // 其他事件（PaneDestroyed 等）与本测试无关；Lagged/Closed 由
                // 外层 timeout 兜底，不 panic。
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .is_ok();

    assert!(
        complete && found_marker,
        "timed out waiting for Output containing {MARKER:?}; received so far: {:?}",
        String::from_utf8_lossy(&received)
    );
    assert!(
        found_decoded_cr,
        "no decoded CR (0x0d) in stream — octal decoding may be a no-op; received: {:?}",
        String::from_utf8_lossy(&received)
    );

    kill_test_session(session);
}

/// D1 验证：多 pane 会话中，每个 pane 的输出按 `%output %<pane-id>` 路由到
/// 正确的 `Output{pane}`（单个 control 连接捕获所有 pane，含非活跃 pane）。
#[tokio::test]
async fn multi_pane_output_routes_per_pane() {
    if !tmux_available() {
        eprintln!("skipping tmux e2e: tmux binary not present");
        return;
    }
    let _lock = lock_tmux().await;
    let session = "tess-test-multi";
    create_test_session(session);
    tmux_ok(&["split-window", "-h", "-t", session]); // 第二个 pane

    let bus = EventBus::new(256);
    let mut rx = bus.subscribe();
    let backend = TmuxBackend::attach(session, bus).expect("attach");

    let mut panes = backend.list_panes().await;
    panes.sort();
    assert_eq!(panes.len(), 2, "split session has two panes: {panes:?}");

    // 分别注入两个 pane（panes[0] 是 split 后的非活跃 pane——验证后台 pane
    // 输出同样回流）。
    backend
        .send_input(&panes[0], "echo tess-alpha\n")
        .await
        .unwrap();
    backend
        .send_input(&panes[1], "echo tess-beta\n")
        .await
        .unwrap();

    let mut buf0: Vec<u8> = Vec::new();
    let mut buf1: Vec<u8> = Vec::new();
    let mut got_alpha = false;
    let mut got_beta = false;
    let complete = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(session::SessionEvent::Output { pane, bytes }) => {
                    if pane == panes[0] {
                        buf0.extend_from_slice(&bytes);
                        got_alpha |= buf0.windows(10).any(|w| w == b"tess-alpha");
                    } else if pane == panes[1] {
                        buf1.extend_from_slice(&bytes);
                        got_beta |= buf1.windows(9).any(|w| w == b"tess-beta");
                    }
                    if got_alpha && got_beta {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .is_ok();

    assert!(
        complete && got_alpha && got_beta,
        "per-pane routing failed: alpha={} beta={} (complete={complete})",
        String::from_utf8_lossy(&buf0),
        String::from_utf8_lossy(&buf1),
    );

    kill_test_session(session);
}

/// Review Focus 5：pane 死亡 → 发布 `PaneDestroyed`，不 panic；存活 pane 仍在
/// 列表；对死 pane `send_input` 返回 Err（不 panic）。
#[tokio::test]
async fn pane_death_publishes_destroyed() {
    if !tmux_available() {
        eprintln!("skipping tmux e2e: tmux binary not present");
        return;
    }
    let _lock = lock_tmux().await;
    let session = "tess-test-death";
    create_test_session(session);
    tmux_ok(&["split-window", "-h", "-t", session]);

    let bus = EventBus::new(256);
    let mut rx = bus.subscribe();
    let backend = TmuxBackend::attach(session, bus).expect("attach");

    let mut panes = backend.list_panes().await;
    panes.sort();
    assert_eq!(panes.len(), 2);
    let dying = panes[1].clone();
    let survivor = panes[0].clone();

    tmux_ok(&["kill-pane", "-t", &dying]);

    let destroyed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(session::SessionEvent::PaneDestroyed { pane }) if pane == dying => break true,
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        destroyed,
        "no PaneDestroyed published for dead pane {dying}"
    );

    // list_panes 走 CLI（权威）：死 pane 已移除，存活 pane 仍在。
    let remaining = backend.list_panes().await;
    assert_eq!(remaining, vec![survivor], "surviving pane still listed");

    // 对死 pane 注入：错误路径，不 panic。
    let err = backend.send_input(&dying, "x").await.unwrap_err();
    assert!(
        err.contains(&dying),
        "error should name the dead pane: {err}"
    );

    kill_test_session(session);
}

/// Review Focus 5 / brief Step 4：kill tmux server → 后端发布销毁事件、
/// **进程存活**（不 panic、不退出）；后续 list_panes 为空、send_input 报错。
#[tokio::test]
async fn server_kill_keeps_process_alive() {
    if !tmux_available() {
        eprintln!("skipping tmux e2e: tmux binary not present");
        return;
    }
    let _lock = lock_tmux().await;
    let session = "tess-test-serverkill";
    create_test_session(session);

    let bus = EventBus::new(256);
    let mut rx = bus.subscribe();
    let backend = TmuxBackend::attach(session, bus).expect("attach");
    let panes = backend.list_panes().await;
    assert_eq!(panes.len(), 1);

    // 杀掉整个 tmux 服务器（测试已串行化，不波及其他测试的会话）。
    tmux_ok(&["kill-server"]);

    // 已知 pane 的销毁事件（reader 线程经 %sessions-changed → CLI 刷新失败
    // → mark_dead 发布）。
    let destroyed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(session::SessionEvent::PaneDestroyed { pane }) if pane == panes[0] => {
                    break true;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        destroyed,
        "server kill should surface PaneDestroyed for known panes"
    );

    // 后端仍存活（本测试继续执行到结尾即证明进程未崩溃）：
    // list_panes 为空、send_input 报错，均不 panic。
    assert!(
        backend.list_panes().await.is_empty(),
        "dead backend lists no panes"
    );
    let err = backend.send_input(&panes[0], "x").await.unwrap_err();
    assert!(!err.is_empty(), "send_input on dead backend must error");
}

/// 未知 pane 的输入注入走错误路径（不 panic），错误信息含 pane id。
#[tokio::test]
async fn send_input_unknown_pane_errors() {
    if !tmux_available() {
        eprintln!("skipping tmux e2e: tmux binary not present");
        return;
    }
    let _lock = lock_tmux().await;
    let session = "tess-test-unknown";
    create_test_session(session);

    let bus = EventBus::new(16);
    let backend = TmuxBackend::attach(session, bus).expect("attach");

    let unknown: session::PaneId = "%99".to_owned();
    let err = backend.send_input(&unknown, "x").await.unwrap_err();
    assert!(err.contains("%99"), "error should name the pane: {err}");

    kill_test_session(session);
}
