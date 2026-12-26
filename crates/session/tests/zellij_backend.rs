//! `session::zellij::ZellijBackend` 集成测试（Task 7，brief Step 1/3）。
//!
//! 整个文件 `#![cfg(unix)]` 门控：真实 zellij 会话验证在 WSL/unix 腿（headless
//! 建会话需 pty——`setsid script -qec`，T0 §5 实证；Windows 腿编译为空，tmux
//! 测试同型）。需要 `zellij` + `script` + `setsid` 可执行文件：缺失时
//! [`zellij_stack_available`] skip 守卫干净跳过（tmux 测试 `tmux_available`
//! 同型；CI ubuntu 腿不预装 zellij → 跳过而非红）。
//!
//! **会话所有权（计划钉扎）**：每个测试创建自己的 `tess-t7-*` 会话（先清同名
//! 残留），结束 `kill-session` 清理；zellij 服务器按会话隔离（kill-session 不
//! 波及其他会话），但为确定性（进程 spawn 时序 + 资源争用）全部测试经
//! [`ZELLIJ_LOCK`] 串行化（tmux 测试同型）。
//!
//! **确定性（无 sleep-flake）**：会话创建 = 有界轮询 `list-sessions -s` 至出现
//! （deadline 15s）；pane 就绪前置 = 有界轮询 `list_panes()` 至非空（`wait_for_panes`，
//! deadline 15s——修复 T9 官方门实证竞态：会话出现后默认终端 pane 可能尚未注册进
//! events 首帧，CPU 争用下窗口扩大）；事件等待 = 有界 bus 接收（deadline 10s）；
//! attach 同步消费 events 首帧（initial_state）⇒ 返回后流必已连接 ⇒ 其后触发的会话
//! 事件必达 reader（免"attach 与事件触发竞态"）；只读拒绝的"无输入注入"钉扎 = 有界
//! 负向观察窗（5s 内 dump-screen 绝不出现注入标记——注入若发生必在 <1s 内显现）。

#![cfg(unix)]

use std::process::Command;
use std::time::{Duration, Instant};

use session::bus::EventBus;
use session::zellij::{READ_ONLY_REJECTION, ZellijBackend, ZellijError};
use session::{PaneId, SessionBackend, SessionEvent};

/// zellij 会话/进程 spawn 是共享资源时序敏感操作：串行化所有测试（确定性）。
/// tokio Mutex：跨 `.await` 持锁（std Mutex 触发 `clippy::await_holding_lock`），
/// 无中毒语义（tmux 测试同型）。
static ZELLIJ_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

async fn lock_zellij() -> tokio::sync::MutexGuard<'static, ()> {
    ZELLIJ_LOCK.lock().await
}

/// skip 守卫：zellij / script / setsid 任一缺失 → 干净跳过（eprintln + return，
/// 不 panic——tmux 测试 `tmux_available` 同型）。
fn zellij_stack_available() -> bool {
    Command::new("zellij").arg("--version").output().is_ok()
        && Command::new("script").arg("--version").output().is_ok()
        && Command::new("setsid").arg("--version").output().is_ok()
}

/// 运行 zellij 命令并断言成功（测试夹具；失败即测试失败，stderr 入断言消息）。
fn zellij_ok(args: &[&str]) {
    let out = Command::new("zellij")
        .args(args)
        .output()
        .expect("failed to run zellij (is zellij installed?)");
    assert!(
        out.status.success(),
        "zellij {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 创建测试会话（headless：`setsid script -qec "zellij -s NAME" /dev/null` 提供
/// pty——T0 §5 实证；先清同名残留防前次运行泄漏）；有界轮询至会话出现
/// （deadline 15s，无固定 sleep）。
fn create_test_session(name: &str) {
    let _ = Command::new("zellij").args(["kill-session", name]).output();
    let client = format!("zellij -s {name}");
    // setsid + script 提供 pty（headless zellij 所需，T0 §5）；有意 detach：
    // 不阻塞 wait（会阻塞至会话死亡）。spawn 收割线程在会话 kill 后回收子
    // 进程，避免 zombie（clippy::zombie_processes 的诚实解——非 allow 豁免）。
    let mut child = Command::new("setsid")
        .args(["script", "-qec", &client, "/dev/null"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn setsid script (is util-linux installed?)");
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(out) = Command::new("zellij")
            .args(["list-sessions", "-s"])
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.lines().any(|l| l.trim() == name) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    panic!("session {name} did not appear within 15s");
}

fn kill_test_session(name: &str) {
    let _ = Command::new("zellij").args(["kill-session", name]).output();
}

/// panic 清理守卫（次要修复——T9 官方门实证泄漏）：测试在 `kill_test_session`
/// 之前 panic 会泄漏会话（实证：`tess-t7-readonly` 存活）。Drop = kill-session
/// ——正常返回与 panic 展开均执行；与测试末尾显式清理重复 kill 幂等（失败忽略）。
/// 约定：置于 `create_test_session` **之前**（连带覆盖"创建超时 panic"泄漏路径）。
struct SessionGuard(String);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        kill_test_session(&self.0);
    }
}

/// pane 就绪前置等待（有界轮询——flaky 修复，T9 官方门实证竞态）：
/// `create_test_session` 在"会话出现于 list-sessions"即返回，但默认终端 pane
/// 可能尚未注册进 events `initial_state.panes`（全套件 CPU 争用下窗口扩大——
/// `send_input_read_only_rejection` 实证空列表 → `remove(0)` panic；
/// `attach_lists_panes` 同竞态）。轮询 `list_panes()` 至非空（deadline 15s，
/// 与 create_test_session 对齐；250ms 间隔），超时 = 清晰断言失败（**非 skip**
/// ——静默跳过会掩盖竞态 + 弱化断言；**非无界重试**——有界）。产品侧
/// `list_panes()` pane 未就绪时返回空是诚实快照语义（非产品 bug——修复仅在
/// 测试侧等前置条件，产品代码零变更）。
async fn wait_for_panes(backend: &ZellijBackend) -> Vec<PaneId> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let panes = backend.list_panes().await;
        if !panes.is_empty() {
            return panes;
        }
        assert!(
            Instant::now() < deadline,
            "no terminal pane appeared within 15s after session creation (pane-registration race window exceeded deadline)"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// 在会话内起命令 pane（`zellij run`），返回 pane id（`terminal_<id>`，stdout）。
fn run_in_session(session: &str, command: &str) -> PaneId {
    let out = Command::new("zellij")
        .args([
            "--session",
            session,
            "run",
            "--cwd",
            "/tmp",
            "--",
            "bash",
            "-c",
            command,
        ])
        .output()
        .expect("failed to run zellij run");
    assert!(
        out.status.success(),
        "zellij run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// 关闭指定 pane（确定性 pane_closed 触发器；close-pane -p 探针实证）。
fn close_pane(session: &str, pane: &str) {
    zellij_ok(&["--session", session, "action", "close-pane", "-p", pane]);
}

/// dump-screen 捕获 pane 视口内容（只读观测原语）。
fn dump_screen(session: &str, pane: &str) -> String {
    let out = Command::new("zellij")
        .args([
            "--session",
            session,
            "action",
            "dump-screen",
            "--pane-id",
            pane,
        ])
        .output()
        .expect("failed to run zellij dump-screen");
    assert!(
        out.status.success(),
        "dump-screen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// brief Step 1/3：attach 后 `list_panes()` 非空且恰一个终端 pane（新会话 =
/// 默认 shell pane；插件 pane——bars/tab-bar/status-bar/about——被 `is_plugin`
/// 过滤，T7 探针实证）。pane id 为 zellij 终端 pane id（`terminal_` 前缀）。
#[tokio::test]
async fn attach_lists_panes() {
    if !zellij_stack_available() {
        eprintln!("skipping zellij e2e: zellij/script/setsid not present");
        return;
    }
    let _lock = lock_zellij().await;
    let session = "tess-t7-list";
    let _guard = SessionGuard(session.to_owned());
    create_test_session(session);

    let bus = EventBus::new(16);
    let backend = ZellijBackend::attach(session, bus).expect("attach to fresh session");

    // pane 就绪前置（wait_for_panes）：等默认 pane 注册后再断言恰一。
    let panes = wait_for_panes(&backend).await;
    assert_eq!(
        panes.len(),
        1,
        "fresh session has exactly one terminal pane: {panes:?}"
    );
    assert!(
        panes[0].starts_with("terminal_"),
        "pane id is a zellij terminal pane id: {}",
        panes[0]
    );

    kill_test_session(session);
}

/// 错误路径：attach 不存在的会话 → `SessionNotFound`（清晰错误，不 panic；
/// tmux `SessionNotFound` 同型）。
#[tokio::test]
async fn attach_nonexistent_session_errors() {
    if !zellij_stack_available() {
        eprintln!("skipping zellij e2e: zellij/script/setsid not present");
        return;
    }
    let _lock = lock_zellij().await;
    let session = "tess-t7-nonexistent";
    kill_test_session(session); // 防御：确保不存在。

    let bus = EventBus::new(16);
    // TmuxBackend 先例：后端不 derive Debug（无需求）；用绑定模式而非
    // unwrap_err（后者要求 T: Debug）。
    match ZellijBackend::attach(session, bus) {
        Err(err @ ZellijError::SessionNotFound { .. }) => {
            assert!(
                err.to_string().contains(session),
                "error should name the session: {err}"
            );
        }
        // 可用性守卫已排除 Spawn（zellij 存在）；仍出现 = 环境异常。
        Err(err) => panic!("unexpected zellij error: {err}"),
        Ok(_) => panic!("expected SessionNotFound for nonexistent session"),
    }
}

/// **只读拒绝钉扎（load-bearing 安全不变量）**：`send_input` 对真实 pane /
/// 未知 pane / 空文本一律返回精确错误 `"zellij backend is read-only (Phase 1)"`
/// ——绝不伪造成功。**无输入注入**的行为级钉扎：pane 内运行 `read x; echo
/// GOT_MARK:$x`（阻塞等待 stdin）；注入 `INJECT_ME\n` 后 5s 有界观察窗内
/// dump-screen 绝不出现 `GOT_MARK`/`INJECT_ME`（注入若发生必在 <1s 内回显）。
#[tokio::test]
async fn send_input_read_only_rejection() {
    if !zellij_stack_available() {
        eprintln!("skipping zellij e2e: zellij/script/setsid not present");
        return;
    }
    let _lock = lock_zellij().await;
    let session = "tess-t7-readonly";
    let _guard = SessionGuard(session.to_owned());
    create_test_session(session);

    let bus = EventBus::new(16);
    let backend = ZellijBackend::attach(session, bus).expect("attach");
    // pane 就绪前置（T9 门实证竞态点）：等默认 pane 注册后再 remove(0)。
    let pane = wait_for_panes(&backend).await.remove(0);

    // 精确错误字符串（真实 pane / 未知 pane / 空文本 / 任意文本——无条件拒绝）。
    for (target, text) in [
        (pane.clone(), "echo INJECTED\n"),
        ("%99".to_owned(), "x"),
        (pane.clone(), ""),
        (pane.clone(), "rm -rf /"),
    ] {
        let err = backend.send_input(&target, text).await.unwrap_err();
        assert_eq!(
            err, READ_ONLY_REJECTION,
            "exact rejection for {target:?}/{text:?}"
        );
        assert_eq!(err, "zellij backend is read-only (Phase 1)");
    }

    // 行为级钉扎：阻塞 read 的 pane——注入若发生必回显 GOT_MARK。
    let waiter = run_in_session(session, "read x; echo GOT_MARK:$x; sleep 300");
    let err = backend
        .send_input(&waiter, "INJECT_ME\n")
        .await
        .unwrap_err();
    assert_eq!(err, READ_ONLY_REJECTION);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut leaked = false;
    while Instant::now() < deadline {
        let screen = dump_screen(session, &waiter);
        if screen.contains("GOT_MARK") || screen.contains("INJECT_ME") {
            leaked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        !leaked,
        "INPUT LEAKED into pane despite read-only rejection — dump-screen shows it"
    );

    kill_test_session(session);
}

/// **事件流验收（T0 机制：`zellij events` JSONL）**：attach（首帧已消费 ⇒ 流
/// 已连接）后 `zellij run` 触发 `pane_opened` → bus 收到 `Output{pane, bytes}`，
/// bytes = 原始 JSONL 行（含 `"pane_opened"` 与该 pane id）。
#[tokio::test]
async fn event_stream_delivers_pane_opened() {
    if !zellij_stack_available() {
        eprintln!("skipping zellij e2e: zellij/script/setsid not present");
        return;
    }
    let _lock = lock_zellij().await;
    let session = "tess-t7-events";
    let _guard = SessionGuard(session.to_owned());
    create_test_session(session);

    let bus = EventBus::new(256);
    // 先订阅再 attach：总线无历史回放（但 attach 同步消费首帧 ⇒ 流连接先于
    // run 触发，pane_opened 必达——无竞态）。
    let mut rx = bus.subscribe();
    // `_backend` 必须持有至测试结束（RAII：drop → kill events 子进程 → 流断）；
    // 本测试只验事件回流，不解引用句柄。
    let _backend = ZellijBackend::attach(session, bus).expect("attach");

    let pane = run_in_session(session, "echo T7_EVT_STREAM; sleep 300");
    assert!(
        pane.starts_with("terminal_"),
        "run returned pane id: {pane}"
    );

    let mut bytes_seen = Vec::new();
    let complete = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Output { pane: p, bytes }) if p == pane => {
                    bytes_seen.extend_from_slice(&bytes);
                    if bytes_seen.windows(11).any(|w| w == b"pane_opened") {
                        break;
                    }
                }
                // 其他事件（initial_state 不发布；其他 pane 事件无关）：忽略。
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .is_ok();
    let found = bytes_seen.windows(11).any(|w| w == b"pane_opened");

    assert!(
        complete && found,
        "no pane_opened Output for {pane} within 10s; bytes: {:?}",
        String::from_utf8_lossy(&bytes_seen)
    );

    kill_test_session(session);
}

/// pane 生命周期（最小契约集，§3.3）：`close-pane` → `pane_closed` 事件 →
/// bus 收到 `PaneDestroyed{pane}`（+ 忠实回流的 `pane_closed` Output 行）；
/// `list_panes`（CLI 权威）不再含该 pane。
#[tokio::test]
async fn pane_closed_publishes_destroyed() {
    if !zellij_stack_available() {
        eprintln!("skipping zellij e2e: zellij/script/setsid not present");
        return;
    }
    let _lock = lock_zellij().await;
    let session = "tess-t7-close";
    let _guard = SessionGuard(session.to_owned());
    create_test_session(session);

    let bus = EventBus::new(256);
    let mut rx = bus.subscribe();
    let backend = ZellijBackend::attach(session, bus).expect("attach");

    let dying = run_in_session(session, "echo T7_CLOSE_ME; sleep 300");
    // 等 pane_opened 回流（确认 pane 已被流观测）再关闭——确定性顺序。
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Output { pane, bytes })
                    if pane == dying && bytes.windows(11).any(|w| w == b"pane_opened") =>
                {
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .expect("pane_opened not observed before close");

    close_pane(session, &dying);

    let mut got_destroyed = false;
    let mut got_closed_output = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Output { pane, bytes }) if pane == dying => {
                    got_closed_output |= bytes.windows(11).any(|w| w == b"pane_closed");
                }
                Ok(SessionEvent::PaneDestroyed { pane }) if pane == dying => {
                    got_destroyed = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .expect("PaneDestroyed not observed after close-pane");
    assert!(got_destroyed, "PaneDestroyed published for closed pane");
    assert!(
        got_closed_output,
        "pane_closed event line also relayed as Output"
    );

    // list_panes（CLI 权威）：有界轮询至消失（close 后服务端状态收敛）。
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut gone = false;
    while Instant::now() < deadline {
        if !backend.list_panes().await.contains(&dying) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(gone, "closed pane {dying} still listed by list_panes");

    kill_test_session(session);
}

/// 会话死亡（`kill-session` → events 流 EOF）→ 对已知 pane 发布
/// `PaneDestroyed`（已知 pane = run 创建 + pane_opened 注册确认——确定性，
/// flaky 修复）；后端**进程存活**（不 panic）：`list_panes` 空、`send_input`
/// 仍只读拒绝（tmux server-kill 测试同型）。
#[tokio::test]
async fn session_kill_marks_dead() {
    if !zellij_stack_available() {
        eprintln!("skipping zellij e2e: zellij/script/setsid not present");
        return;
    }
    let _lock = lock_zellij().await;
    let session = "tess-t7-kill";
    let _guard = SessionGuard(session.to_owned());
    create_test_session(session);

    let bus = EventBus::new(256);
    let mut rx = bus.subscribe();
    let backend = ZellijBackend::attach(session, bus).expect("attach");

    // 已知 pane = run 创建 + pane_opened 等待确认 reader 注册表（确定性——
    // flaky 修复：默认 pane 注册时机是 T9 门实证竞态源，且 CLI 列表非空不
    // 蕴含已 attach 流的注册表含该 pane（initial_state 可能早于注册）；run
    // pane 经 pane_opened 事件入册，与 pane_closed_publishes_destroyed 同路径）。
    let known = run_in_session(session, "echo T7_KILL_ME; sleep 300");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::Output { pane, bytes })
                    if pane == known && bytes.windows(11).any(|w| w == b"pane_opened") =>
                {
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .expect("pane_opened not observed for known pane before kill");

    kill_test_session(session);

    // 已知 pane 的销毁事件（reader 线程经 EOF → mark_dead）。
    let destroyed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match rx.recv().await {
                Ok(SessionEvent::PaneDestroyed { pane }) if pane == known => break true,
                Ok(_) => {}
                Err(_) => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        destroyed,
        "session kill should surface PaneDestroyed for known panes"
    );

    // 后端存活：list_panes 空（会话不在 → events spawn 失败 → 空；有界轮询
    // 收敛）、send_input 仍精确只读拒绝。
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut empty = false;
    while Instant::now() < deadline {
        if backend.list_panes().await.is_empty() {
            empty = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(empty, "dead session should list no panes");
    let err = backend.send_input(&known, "x").await.unwrap_err();
    assert_eq!(err, READ_ONLY_REJECTION, "rejection is unconditional");
}
