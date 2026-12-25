//! Task 1 Step 6：daemon 层审计 v2 集成测试（真实托管链路：
//! `spawn_hosting` → PtyBackend → IPC → bridge → [`AuditChainLog`]）。
//!
//! 钉扎（brief Step 6 + R15 fail-closed）：
//! - 注入闭环 → 链可验证：RequestInjection → approve → resolve 产生的
//!   v2 链经 `verify_chain` 验证完整（Dir 轮转模式 + File hermetic 模式
//!   双 sink；含段命名形状、记录载荷、prev_hash 链接断言）；
//! - 审计写失败 → 注入拒绝（R15）：unix 只读审计目录（惰性创建 → daemon
//!   正常启动，首写 EACCES）→ RequestInjection fail-closed 拒绝 + 无
//!   pending 残留；恢复可写后链从 genesis 干净延续（无 seq 空洞）；
//! - 审计 sink 不可打开 → 启动失败：sink 路径被常规文件占据（Dir / File
//!   双变体）→ `spawn_hosting` → `DaemonError::Serve`，且端点未被占用
//!   （bind 在审计打开**之后**——失败路径不残留 IPC 端点）。
//!
//! 平台说明：运行中写失败以 unix 只读目录钉扎（POSIX 权限语义；root 会
//! 绕过权限检查——测试内探针检测并跳过，避免假阴性）。Windows 无等价
//! 运行中拒绝场景（权限模型不同），其 fail-closed 覆盖 = 启动失败变体
//! （本文件）+ protocol 层 `AuditChainLog` 单元测试（tests/audit_v2.rs）。
//!
//! hermetic：唯一 socket/管道路径（unix = temp_dir 下专属子目录——EPERM
//! 红线）+ 临时审计目录/文件 + Drop 清理；真实 PtyBackend（unix
//! `/bin/sh`、Windows `cmd.exe`——daemon_wiring 同选择）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use clap::Parser;
use protocol::ApprovalDecision;
use protocol::audit_v2::verify_chain;
use protocol::ipc::{IpcClient, IpcRequest, IpcResponse};
use serde_json::{Value, json};
use tessd::config::{Cli, Config};
use tessd::daemon::{DaemonError, RunningDaemon, spawn_hosting};

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 daemon_wiring 同模式）
// ---------------------------------------------------------------------------

/// 测试结束清理的临时文件（审计日志、unix socket 文件 + 专属目录）。
struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            // 文件与目录各试一次（remove_file 对目录失败、remove_dir 对
            // 文件失败——均忽略）：socket 文件 + 专属目录一次清完。
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// 唯一 nonce：pid + 纳秒尾段 + 进程内序号。
fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（bind_unix 对 socket
/// 父目录 0700 加固的 hermetic 隔离）+ 唯一 socket 文件；Windows = 命名
/// 管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t1a-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t1a-{nonce}"))
    }
}

/// 构建测试配置：`--socket` + 审计 sink flag（`--audit-dir` /
/// `--audit-log`）+ `daemon [--allow-injection]`。
fn build_config(
    socket_path: &Path,
    audit_flag: &str,
    audit_path: &Path,
    allow_injection: bool,
) -> Config {
    let mut argv: Vec<String> = vec![
        "tessd".to_owned(),
        "--socket".to_owned(),
        socket_path
            .to_str()
            .expect("socket 路径应为 UTF-8")
            .to_owned(),
        audit_flag.to_owned(),
        audit_path
            .to_str()
            .expect("audit 路径应为 UTF-8")
            .to_owned(),
        "daemon".to_owned(),
    ];
    if allow_injection {
        argv.push("--allow-injection".to_owned());
    }
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let cli = Cli::try_parse_from(refs).expect("测试 CLI 应解析");
    Config::from_cli(&cli)
}

/// daemon 守卫：Drop 确定性 abort owning task（panic 路径兜底；happy
/// path 测试体内显式 abort + await）。声明序在 `_temp` **之后** → drop
/// 序在前（先 abort 再清理临时资源）。
struct DaemonGuard(Option<RunningDaemon>);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(daemon) = self.0.take() {
            daemon.handle.abort();
        }
    }
}

/// 段名形状钉扎：`audit-<YYYY-MM-DD>-<NNN>.jsonl`（日期数字形状 + 索引
/// 零填充；精确日期值由 protocol 层测试钉扎——此处只验 daemon 产物形状）。
fn assert_segment_shape(name: &str, expected_index: u32) {
    let rest = name
        .strip_prefix("audit-")
        .and_then(|r| r.strip_suffix(".jsonl"))
        .unwrap_or_else(|| panic!("段名格式错误（前缀/后缀）: {name}"));
    let parts: Vec<&str> = rest.split('-').collect();
    assert_eq!(
        parts.len(),
        4,
        "段名应为 audit-YYYY-MM-DD-NNN.jsonl: {name}"
    );
    for (part, len) in [(parts[0], 4usize), (parts[1], 2), (parts[2], 2)] {
        assert!(
            part.len() == len && part.chars().all(|c| c.is_ascii_digit()),
            "段名日期部分应为数字: {name}"
        );
    }
    assert_eq!(
        parts[3],
        format!("{expected_index:03}"),
        "段索引应零填充 3 位: {name}"
    );
}

/// 审计文本 → JSONL 逐行解析（空行跳过）。
fn parse_audit_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("审计行必须是 JSON"))
        .collect()
}

// ---------------------------------------------------------------------------
// 注入闭环 → 链可验证（Dir 轮转模式 / File hermetic 模式）
// ---------------------------------------------------------------------------

/// Dir 模式（生产轮转）：注入闭环 3 条记录（Injection → PermissionDecision
/// → ToolCall）→ 链完整可验证 + 段命名 `audit-<date>-001.jsonl` + 惰性
/// 创建（启动后目录为空）。
#[tokio::test]
async fn daemon_injection_flow_produces_verifiable_chain_in_dir_mode() {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_dir = std::env::temp_dir().join(format!("tessera-t1a-dir-audit-{nonce}"));
    let mut temp = vec![audit_dir.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().expect("socket 有父目录").to_path_buf());
    }
    let _temp = TempFiles(temp);
    let config = build_config(&socket_path, "--audit-dir", &audit_dir, true);

    // 接线序列：后端 → 审计打开（目录缺失则创建）→ bind → serve。
    let daemon = spawn_hosting(&config).await.expect("spawn_hosting 应成功");
    let mut guard = DaemonGuard(Some(daemon));

    // 惰性创建：首条写入前目录无段文件残留（不产生空文件）。
    assert!(
        std::fs::read_dir(&audit_dir)
            .expect("读取审计目录")
            .next()
            .is_none(),
        "目录模式应惰性创建段文件（daemon 启动后目录为空）"
    );

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    let hello = ipc.hello().await.expect("hello 握手");
    assert!(hello.allow_injection, "--allow-injection 应直通 Hello");

    // 1) RequestInjection → pending（Injection 记录：decision = null）。
    let id = match ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".to_owned(),
            text: "echo hi\n".to_owned(),
        })
        .await
        .expect("RequestInjection")
    {
        IpcResponse::ApprovalCreated { id } => id,
        other => panic!("expected ApprovalCreated, got {other:?}"),
    };
    assert!(id >= 1);

    // 2) approve → PermissionDecision 记录 + 注入执行（真实后端）。
    match ipc
        .request(IpcRequest::ResolveApproval {
            id,
            decision: ApprovalDecision::Approve,
        })
        .await
        .expect("ResolveApproval")
    {
        IpcResponse::Resolved => {}
        other => panic!("expected Resolved, got {other:?}"),
    }

    // 3) ListPendingApprovals → ToolCall 记录；已决策审批已消费。
    match ipc
        .request(IpcRequest::ListPendingApprovals)
        .await
        .expect("ListPendingApprovals")
    {
        IpcResponse::PendingApprovals { approvals } => {
            assert!(approvals.is_empty(), "已决策审批应已消费: {approvals:?}");
        }
        other => panic!("expected PendingApprovals, got {other:?}"),
    }

    // 段命名：恰 1 个段，audit-<YYYY-MM-DD>-001.jsonl。
    let entries: Vec<_> = std::fs::read_dir(&audit_dir)
        .expect("读取审计目录")
        .collect::<std::result::Result<_, _>>()
        .expect("目录条目");
    assert_eq!(entries.len(), 1, "应恰 1 个段文件: {entries:?}");
    let name = entries[0].file_name().into_string().expect("utf8 段名");
    assert_segment_shape(&name, 1);

    // 链可验证：3 条记录完整（目录 = 全部段拼接）。
    let report = verify_chain(&audit_dir).expect("verify_chain");
    assert!(
        report.broken_at.is_none() && report.reason.is_none(),
        "链应完整: {report:?}"
    );
    assert_eq!(report.verified, 3);
    assert_eq!(report.legacy_records, 0);

    // 记录内容：injection → permission_decision → tool_call（approval.list）。
    let lines = parse_audit_lines(&std::fs::read_to_string(entries[0].path()).expect("读段"));
    assert_eq!(lines.len(), 3);

    let r1 = &lines[0];
    assert_eq!(r1["seq"], json!(1));
    assert_eq!(r1["kind"], json!("injection"));
    assert_eq!(r1["agent_id"], json!("tessd"), "daemon 实例级审计标签");
    assert_eq!(r1["session_id"], Value::Null);
    assert_eq!(r1["pane_id"], json!("pane-1"));
    assert_eq!(r1["prev_hash"], json!("0".repeat(64)), "首条 = genesis");
    assert_eq!(
        r1["payload"]["injection"]["command"],
        json!("echo hi\n"),
        "注入命令文本入审计（Phase 0 内容边界）"
    );
    assert!(
        r1["payload"]["injection"]["decision"].is_null(),
        "pending 记录 decision = null（决策经 PermissionDecision 承载）"
    );
    assert!(r1["payload"]["injection"]["exit_code"].is_null());
    assert!(r1["payload"]["injection"]["cwd"].is_null());
    let r1_hash = r1["hash"].as_str().expect("hash 字段");
    assert_eq!(r1_hash.len(), 64);
    assert!(
        r1_hash.chars().all(|c| c.is_ascii_hexdigit()),
        "hash 应为 hex: {r1_hash}"
    );

    let r2 = &lines[1];
    assert_eq!(r2["seq"], json!(2));
    assert_eq!(r2["kind"], json!("permission_decision"));
    assert_eq!(r2["prev_hash"], r1["hash"], "链接：prev_hash = 前驱 hash");
    assert_eq!(
        r2["payload"]["permission_decision"]["approval_id"],
        json!(id)
    );
    assert_eq!(
        r2["payload"]["permission_decision"]["decision"],
        json!("approve")
    );
    assert_eq!(
        r2["payload"]["permission_decision"]["action"],
        json!("echo hi\n"),
        "action = 被决策命令文本"
    );

    let r3 = &lines[2];
    assert_eq!(r3["seq"], json!(3));
    assert_eq!(r3["kind"], json!("tool_call"));
    assert_eq!(r3["prev_hash"], r2["hash"]);
    assert_eq!(r3["payload"]["tool_call"]["tool"], json!("approval.list"));
    assert_eq!(r3["payload"]["tool_call"]["args"], json!(""));
    assert!(r3["pane_id"].is_null());

    // 确定性拆除：abort → 等待取消 → 清理段文件（TempFiles 只删目录——
    // 非空目录需先移除文件，否则 remove_dir 失败残留）。
    let Some(daemon) = guard.0.take() else {
        unreachable!("daemon 句柄在守卫中");
    };
    daemon.handle.abort();
    let join_err = daemon
        .handle
        .await
        .expect_err("aborted task 应返回 cancelled");
    assert!(join_err.is_cancelled());
    for entry in std::fs::read_dir(&audit_dir).expect("读取审计目录") {
        let _ = std::fs::remove_file(entry.expect("目录条目").path());
    }
}

/// File 模式（hermetic 单文件）：即时创建（启动即有文件，空）+ 注入闭环
/// 2 条记录 → 链完整可验证。
#[tokio::test]
async fn daemon_injection_flow_produces_verifiable_chain_in_file_mode() {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_file = std::env::temp_dir().join(format!("tessera-t1a-file-audit-{nonce}.jsonl"));
    let mut temp = vec![audit_file.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().expect("socket 有父目录").to_path_buf());
    }
    let _temp = TempFiles(temp);
    let config = build_config(&socket_path, "--audit-log", &audit_file, true);

    let daemon = spawn_hosting(&config).await.expect("spawn_hosting 应成功");
    let mut guard = DaemonGuard(Some(daemon));

    // 文件模式：打开即创建（与目录模式的惰性创建相对）。
    assert!(audit_file.exists(), "文件模式应即时创建审计文件");
    assert_eq!(
        std::fs::metadata(&audit_file)
            .expect("审计文件元数据")
            .len(),
        0,
        "新文件应为空"
    );

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    ipc.hello().await.expect("hello 握手");

    let id = match ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".to_owned(),
            text: "ls -la\n".to_owned(),
        })
        .await
        .expect("RequestInjection")
    {
        IpcResponse::ApprovalCreated { id } => id,
        other => panic!("expected ApprovalCreated, got {other:?}"),
    };
    match ipc
        .request(IpcRequest::ResolveApproval {
            id,
            decision: ApprovalDecision::Approve,
        })
        .await
        .expect("ResolveApproval")
    {
        IpcResponse::Resolved => {}
        other => panic!("expected Resolved, got {other:?}"),
    }

    let report = verify_chain(&audit_file).expect("verify_chain");
    assert!(
        report.broken_at.is_none() && report.reason.is_none(),
        "链应完整: {report:?}"
    );
    assert_eq!(report.verified, 2);

    let lines = parse_audit_lines(&std::fs::read_to_string(&audit_file).expect("读文件"));
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["seq"], json!(1));
    assert_eq!(lines[0]["kind"], json!("injection"));
    assert_eq!(lines[0]["prev_hash"], json!("0".repeat(64)));
    assert_eq!(
        lines[0]["payload"]["injection"]["command"],
        json!("ls -la\n")
    );
    assert_eq!(lines[1]["seq"], json!(2));
    assert_eq!(lines[1]["kind"], json!("permission_decision"));
    assert_eq!(lines[1]["prev_hash"], lines[0]["hash"]);

    let Some(daemon) = guard.0.take() else {
        unreachable!("daemon 句柄在守卫中");
    };
    daemon.handle.abort();
    let join_err = daemon
        .handle
        .await
        .expect_err("aborted task 应返回 cancelled");
    assert!(join_err.is_cancelled());
}

// ---------------------------------------------------------------------------
// fail-closed：审计写失败 → 注入拒绝（R15）；sink 不可打开 → 启动失败
// ---------------------------------------------------------------------------

/// unix：只读审计目录 → daemon 正常启动（惰性创建——open 只读目录），
/// 首条审计写 EACCES → RequestInjection fail-closed 拒绝 + 无 pending
/// 残留；恢复可写后链从 genesis 干净延续（无 seq 空洞）。
///
/// root 绕过 POSIX 权限检查——探针检测（只读目录内建文件成功 = root）
/// 并跳过，避免假阴性。
#[tokio::test]
#[cfg(unix)]
async fn injection_refused_when_audit_write_fails_and_no_residue() {
    use std::os::unix::fs::PermissionsExt;

    use protocol::ipc::IpcError;

    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_dir = std::env::temp_dir().join(format!("tessera-t1a-ro-audit-{nonce}"));
    std::fs::create_dir_all(&audit_dir).expect("创建审计目录");
    let mut temp = vec![audit_dir.clone()];
    temp.push(socket_path.clone());
    temp.push(socket_path.parent().expect("socket 有父目录").to_path_buf());
    let _temp = TempFiles(temp);

    // 只读化（r-x：可读不可写）。chmod 失败 → 探针（下）检出写入成功 →
    // 诚实 SKIP（不会假阴/假阳）；故此处 `let _ =` 是语义诚实的静默。
    let _ = std::fs::set_permissions(&audit_dir, std::fs::Permissions::from_mode(0o555));
    if std::fs::File::create(audit_dir.join("probe")).is_ok() {
        let _ = std::fs::remove_file(audit_dir.join("probe"));
        std::fs::set_permissions(&audit_dir, std::fs::Permissions::from_mode(0o755))
            .expect("恢复审计目录可写权限");
        eprintln!("SKIP: 以 root 运行——只读目录不阻止写入，fail-closed 无法钉扎");
        return;
    }

    let config = build_config(&socket_path, "--audit-dir", &audit_dir, true);
    // daemon 应正常启动：open 只读目录（create_dir_all 对既有目录 OK；
    // 恢复只读段 → genesis；惰性创建 → 无文件操作）。
    let daemon = spawn_hosting(&config)
        .await
        .expect("daemon 应启动（惰性文件创建）");
    let mut guard = DaemonGuard(Some(daemon));

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    ipc.hello().await.expect("hello 握手");

    // 首条审计写失败（段创建 EACCES）→ 注入拒绝（R15：无 pending、绝不注入）。
    let err = ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".to_owned(),
            text: "echo hi\n".to_owned(),
        })
        .await
        .expect_err("审计写失败 → fail-closed 拒绝");
    match err {
        IpcError::Remote(msg) => {
            assert!(
                msg.contains("audit write failed"),
                "拒绝消息应说明审计失败: {msg}"
            );
            assert!(msg.contains("refused"), "拒绝消息应说明请求被拒: {msg}");
        }
        other => panic!("expected Remote error, got {other:?}"),
    }

    // 恢复可写：链从 genesis 干净延续（失败写不留 seq 空洞 / 半态）。
    // 恢复失败会使后续断言失效（ListPendingApprovals 必失败）→ expect。
    std::fs::set_permissions(&audit_dir, std::fs::Permissions::from_mode(0o755))
        .expect("恢复审计目录可写权限");
    match ipc
        .request(IpcRequest::ListPendingApprovals)
        .await
        .expect("ListPendingApprovals（恢复可写后应成功）")
    {
        IpcResponse::PendingApprovals { approvals } => {
            assert!(
                approvals.is_empty(),
                "被拒请求不应残留 pending: {approvals:?}"
            );
        }
        other => panic!("expected PendingApprovals, got {other:?}"),
    }
    // 恰 1 条记录（approval.list ToolCall，seq 1 = genesis 后继）→ 链完整。
    let report = verify_chain(&audit_dir).expect("verify_chain");
    assert!(
        report.broken_at.is_none() && report.reason.is_none(),
        "恢复后链应完整（无 seq 空洞）: {report:?}"
    );
    assert_eq!(report.verified, 1, "失败写不应消耗 seq");

    let Some(daemon) = guard.0.take() else {
        unreachable!("daemon 句柄在守卫中");
    };
    daemon.handle.abort();
    let _ = daemon.handle.await;
    for entry in std::fs::read_dir(&audit_dir).expect("读取审计目录") {
        let _ = std::fs::remove_file(entry.expect("目录条目").path());
    }
}

/// 审计 sink 不可打开（路径被常规文件占据——Dir / File 双变体）→
/// `spawn_hosting` → `DaemonError::Serve`，且 IPC 端点未被占用（bind 在
/// 审计打开之后——失败路径不残留端点，重启可用同端点）。
#[tokio::test]
async fn daemon_start_fails_when_audit_sink_unopenable_and_endpoint_free() {
    let nonce = unique_nonce();
    // blocker：常规文件占据"目录"位置 → create_dir / 子路径打开均失败。
    let blocker = std::env::temp_dir().join(format!("tessera-t1a-blocker-{nonce}"));
    std::fs::write(&blocker, b"not a dir\n").expect("写 blocker 文件");
    let _temp = TempFiles(vec![blocker.clone()]);

    // 变体 1：Dir sink = blocker/audit-dir（create_dir_all 失败：父为文件）。
    let socket1 = test_socket_path(&format!("{nonce}-d"));
    let config1 = build_config(&socket1, "--audit-dir", &blocker.join("audit-dir"), true);
    let err = match spawn_hosting(&config1).await {
        Ok(_) => panic!("Dir sink 不可打开 → 应启动失败"),
        Err(e) => e,
    };
    assert!(
        matches!(err, DaemonError::Serve(_)),
        "应为 Serve 变体（审计打开失败），实际: {err:?}"
    );
    assert!(
        IpcClient::connect(&socket1).await.is_err(),
        "端点不应被占用（bind 未发生）"
    );

    // 变体 2：File sink = blocker/audit.jsonl（打开失败：父为文件）。
    let socket2 = test_socket_path(&format!("{nonce}-f"));
    let config2 = build_config(&socket2, "--audit-log", &blocker.join("audit.jsonl"), true);
    let err = match spawn_hosting(&config2).await {
        Ok(_) => panic!("File sink 不可打开 → 应启动失败"),
        Err(e) => e,
    };
    assert!(
        matches!(err, DaemonError::Serve(_)),
        "应为 Serve 变体（审计打开失败），实际: {err:?}"
    );
    assert!(
        IpcClient::connect(&socket2).await.is_err(),
        "端点不应被占用（bind 未发生）"
    );
}
