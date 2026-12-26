//! daemon × TmuxBackend 接线 e2e（T10 Step 1；R7 集成层——**真实 tmux 会话
//! 经 daemon 全链路**：spawn → attach → output 回流 → input echo →
//! scrollback 回读 → 审计覆盖）。
//!
//! 整个文件 `#![cfg(unix)]` 门控（tmux 后端仅 unix——Windows 诚实错误腿见
//! tests/daemon_backend.rs）。需要 `tmux` 可执行文件：[`tmux_available`]
//! skip 守卫干净跳过（session/tests/tmux_backend.rs 同型；WSL 腿 tmux 已装
//! ——守卫仅为 CI/极简环境完整性）。
//!
//! **全链路证明**（brief Step 1「a tmux session driven through the daemon
//! full chain (spawn → attach → output → input echo)」）：
//! 1. `tmux new-session -d` 创建专属会话（`tess-*` 前缀——会话所有权
//!    不变量）；
//! 2. `spawn_hosting`（`--backend tmux --tmux-session <name>`）→
//!    `TmuxBackend::attach`（control mode 子进程 + reader 线程）→ 审计 →
//!    bridge → bind → serve；
//! 3. Hello 握手（协议版本 2——R22：CLI 配置非 IPC 变更）；
//! 4. `ListSessions` → 真实 tmux pane id（`%` 前缀——D3 映射）；
//! 5. `RequestInjection` → pending 审批（**未注入**——注入仅经审批，
//!    silent-exec=0）→ `ResolveApproval(approve)` → bridge →
//!    `TmuxBackend::send_input`（`tmux send-keys`）→ pane shell 执行；
//! 6. 命令输出经 `%output` 八进制解码 → bus → collector → store →
//!    `ReadScrollback` 回读——**不可回显 marker 判别**：注入
//!    `printf 'tess-t10-out-%s\n' <nonce>`（格式串与参数分写——键入文本
//!    不含完整 marker `tess-t10-out-<nonce>`），scrollback 任何含完整
//!    marker 的行必为命令输出（tty 回显/prompt 回显/遥测均不可能产生）
//!    ——证明命令真实执行且输出回流，非仅输入回显。contains 匹配容忍
//!    输出行被 shell 集成 OSC 序列前缀（WSL root bash 实测：`]3008;
//!    type=command` 标记与输出同行粘连——整行精确匹配不可靠）。
//! 7. 审计覆盖：pending（`injection`）+ 决策（`permission_decision`，
//!    action = 命令文本）均在链。
//!
//! **Output 载荷保真**：TmuxBackend `Output` = 真实终端字节（与 PtyBackend
//! 同构）——不同于 ZellijBackend 的事件 JSONL（T7 移交：内容捕获 = 接线
//! 前置条件）；scrollback/context 消费者按终端内容处理字节成立（本 e2e
//! 即消费端证据）。
//!
//! hermetic：per-nonce socket 专属子目录（EPERM 红线）+ 临时审计文件 +
//! 会话守卫（Drop kill-session——panic 亦清理）+ 确定性拆除（abort +
//! await）。tmux 会话存活语义保留：daemon 拆除仅关 control 连接，
//! kill-session 显式清理（tmux 用户语义不替代——设计 §2.2）。

#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use clap::Parser;
use protocol::ApprovalDecision;
use protocol::ipc::{IPC_PROTOCOL_VERSION, IpcClient, IpcRequest, IpcResponse};
use tessd::config::{Cli, Config};
use tessd::daemon::spawn_hosting;

// ---------------------------------------------------------------------------
// tmux 夹具（与 session/tests/tmux_backend.rs 同模式）
// ---------------------------------------------------------------------------

/// skip 守卫：tmux 二进制缺失 → 干净跳过（eprintln + return，非静默）。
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

/// 会话守卫：Drop kill-session（panic 展开亦清理——T7 SessionGuard 同型；
/// 与显式清理幂等）。
struct SessionGuard(String);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["kill-session", "-t", &self.0])
            .output();
    }
}

/// 创建测试会话（新会话，绝不复用/触碰用户会话）+ 等待 pane 就绪（有界轮
/// 询——T7 R38 pane 注册竞态教训；超时 = 清晰断言失败，非 skip）。返回
/// 首个 pane id（`%` 前缀——D3 映射）。
fn create_session_with_pane(name: &str) -> String {
    let _ = Command::new("tmux")
        .args(["kill-session", "-t", name])
        .output();
    tmux_ok(&["new-session", "-d", "-s", name, "-x", "80", "-y", "24"]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let out = Command::new("tmux")
            .args(["list-panes", "-t", name, "-F", "#{pane_id}"])
            .output()
            .expect("failed to run tmux list-panes");
        if out.status.success() {
            let panes: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect();
            if let Some(first) = panes.first() {
                return first.clone();
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane registration race window exceeded deadline (session {name})"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 daemon_wiring.rs 同模式）
// ---------------------------------------------------------------------------

struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// 测试 IPC 端点：temp_dir 下**专属子目录**（EPERM 红线——bind_unix 0700
/// 加固副作用隔离）+ 唯一 socket 文件。
fn test_socket_path(nonce: &str) -> PathBuf {
    std::env::temp_dir()
        .join(format!("tessera-t10e-{nonce}"))
        .join("tessd.sock")
}

// ---------------------------------------------------------------------------
// e2e：tmux 会话经 daemon 全链路
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tmux_session_driven_through_daemon_full_chain() {
    if !tmux_available() {
        eprintln!("skipping tmux daemon e2e: tmux binary not present");
        return;
    }
    let nonce = unique_nonce();
    let session = format!("tess-t10-{nonce}");
    // 会话守卫先行创建（覆盖后续 panic 展开的清理）。
    let pane = create_session_with_pane(&session);
    let _guard = SessionGuard(session.clone());
    assert!(
        pane.starts_with('%'),
        "tmux pane id 应为 D3 映射形态（% 前缀），实际：{pane:?}"
    );

    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t10e-audit-{nonce}.jsonl"));
    let mut temp = vec![audit_path.clone(), socket_path.clone()];
    temp.push(socket_path.parent().unwrap().to_path_buf());
    let _temp = TempFiles(temp);

    // CLI 配置（--backend tmux --tmux-session <name> --allow-injection）——
    // 与生产 daemon 同一路径（Config::from_cli → spawn_hosting）。
    let socket = socket_path.to_str().expect("socket 路径应为 UTF-8");
    let audit = audit_path.to_str().expect("audit 路径应为 UTF-8");
    let cli = Cli::try_parse_from([
        "tessd",
        "--socket",
        socket,
        "--audit-log",
        audit,
        "daemon",
        "--backend",
        "tmux",
        "--tmux-session",
        &session,
        "--allow-injection",
    ])
    .expect("测试 CLI 应解析");
    let config = Config::from_cli(&cli);

    // spawn → attach（control mode）→ 审计 → bridge → bind → serve。
    let daemon = spawn_hosting(&config)
        .await
        .expect("spawn_hosting 应成功（tmux 后端 attach 真实会话）");

    // Hello 握手：协议版本 2（R22——CLI 配置非 IPC 变更）+ 注入门直通。
    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    let hello = ipc.hello().await.expect("hello 握手");
    assert_eq!(hello.version, IPC_PROTOCOL_VERSION);
    assert!(hello.allow_injection);

    // ListSessions → 真实 tmux pane（attach 会话的 pane 经 CLI 列表权威）。
    let panes = match ipc
        .request(IpcRequest::ListSessions)
        .await
        .expect("ListSessions")
    {
        IpcResponse::Panes { panes } => panes,
        other => panic!("expected Panes, got {other:?}"),
    };
    assert_eq!(
        panes,
        vec![pane.clone()],
        "ListSessions 应返回 attach 会话的 tmux pane id"
    );

    // input echo 全链路：RequestInjection（pending，未注入）→ approve →
    // bridge → send_input（tmux send-keys）→ pane shell 执行。命令 =
    // `printf 'tess-t10-out-%s\n' <nonce>`——**键入文本不含完整 marker**
    // （格式串与参数分写）：scrollback 含完整 marker 的行必为命令输出，
    // tty 回显/prompt 回显判别排除由构造保证（非字符串匹配约定）。
    let marker = format!("tess-t10-out-{nonce}");
    let injection = format!("printf 'tess-t10-out-%s\\n' {nonce}\n");
    let approval_id = match ipc
        .request(IpcRequest::RequestInjection {
            pane: pane.clone(),
            text: injection,
        })
        .await
        .expect("RequestInjection")
    {
        IpcResponse::ApprovalCreated { id } => id,
        other => panic!("expected ApprovalCreated, got {other:?}"),
    };
    match ipc
        .request(IpcRequest::ResolveApproval {
            id: approval_id,
            decision: ApprovalDecision::Approve,
        })
        .await
        .expect("ResolveApproval")
    {
        IpcResponse::Resolved => {}
        other => panic!("expected Resolved, got {other:?}"),
    }

    // output 回流：轮询 ReadScrollback 至含完整 marker 的行出现（有界
    // 15s——超时 = 清晰断言失败，非 skip）。contains 匹配（非整行精确）：
    // shell 集成可能在输出行前粘 OSC 转义序列（WSL root bash 实测
    // `]3008;type=command` 标记与输出同行粘连）；marker 不可回显性由注入
    // 构造保证——任何含完整 marker 的行都证明命令真实执行且输出经
    // %output → bus → collector → store 回流（非仅输入回显）。
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let lines = match ipc
            .request(IpcRequest::ReadScrollback {
                pane: pane.clone(),
                range: None,
            })
            .await
            .expect("ReadScrollback")
        {
            IpcResponse::Scrollback { lines, .. } => lines,
            other => panic!("expected Scrollback, got {other:?}"),
        };
        if lines.iter().any(|l| l.contains(&marker)) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 tmux 输出回流超时：marker={marker} 未现于 scrollback（lines={lines:?}）"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    // 审计覆盖（§9.5 / T1 v2）：pending（injection）+ 决策（permission_
    // decision，action = 命令文本——含 nonce；脱敏不触及良性 printf）。
    let text = std::fs::read_to_string(&audit_path).unwrap_or_default();
    assert!(
        text.contains("\"injection\""),
        "pending 注入应写 injection 审计记录"
    );
    assert!(
        text.contains("\"permission_decision\""),
        "审批决策应写 permission_decision 审计记录"
    );
    assert!(
        text.contains(&nonce),
        "决策记录 action 应携带被决策命令文本（nonce 在场）"
    );

    // 确定性拆除（与 run() 关停路径同接线）：abort owning task →
    // bridge/backend drop → control 连接关闭（tmux 会话存活——用户语义
    // 保留；SessionGuard 显式 kill-session 清理）。collector / lease
    // sweeper abort + await（无任务泄漏）。
    daemon.agents.stop_all().await;
    daemon.handle.abort();
    let _ = daemon.handle.await;
    daemon.collector.abort();
    let _ = daemon.collector.await;
    daemon.lease_sweeper.abort();
    let _ = daemon.lease_sweeper.await;
}
