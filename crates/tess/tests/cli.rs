//! `tess` CLI 进程内层测试（Task 8，brief Step 1）。
//!
//! 真实 [`IpcServer`]（mock 后端 + 真实审计文件）+ CLI 函数
//! [`tess::run`]——钉扎 brief Step 1 的核心路径：创建一个 pending 审批
//! （allow_injection=true 的测试 server 经 RequestInjection），CLI
//! `approve(id, yes)` 返回成功且 bridge 收到 Resolve（注入发生）；
//! `approve(id, no)` 零注入。另钉扎：
//! - unknown id → 明确错误（非零退出的进程内等价：Err）；
//! - `sessions` / `status` / `approve list` 对真实 server 成功；
//! - 参数校验错误（Usage）在**连接之前**发生（无需守护进程）；
//! - 守护进程缺席 → [`CliError::Connect`]（UI 层等价：非零退出 + 明确信息）。
//!
//! UI 层（真实二进制，R7 红线）见 `tests/cli_bin.rs`。
//!
//! harness 模式与 protocol/tests/mcp_tools.rs 相同（Drop abort owning
//! task——controller note 10）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{IpcClient, IpcRequest, IpcResponse, IpcServer, ServeOptions};
use serde_json::Value;
use session::{PaneId, SessionBackend};
use tess::{CliError, Command};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端（与 protocol/tests/bridge.rs 同模式）
// ---------------------------------------------------------------------------

/// 输入记录：`(pane, 注入文本)` 序列。
type InputLog = Arc<Mutex<Vec<(PaneId, String)>>>;

/// 记录每一次 `send_input` 调用：注入行为的唯一观测点。
struct MockBackend {
    inputs: InputLog,
    panes: Vec<PaneId>,
}

impl SessionBackend for MockBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        let panes = self.panes.clone();
        Box::pin(async move { panes })
    }

    fn send_input(
        &self,
        pane: &PaneId,
        text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let pane = pane.clone();
        let text = text.to_owned();
        Box::pin(async move {
            self.inputs.lock().unwrap().push((pane, text));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理）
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

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（bind_unix 会对 socket
/// 父目录做 0700 加固；直接放共享 /tmp 在非属主用户（CI runner）下 EPERM
/// ——与 daemon_wiring/daemon_ui 同约定）+ 唯一 socket 文件；Windows = 命名
/// 管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t8-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t8-{nonce}"))
    }
}

/// 必然无守护进程的端点路径（连接失败测试）。
fn unreachable_socket_path() -> PathBuf {
    test_socket_path(&format!("unreachable-{}", unique_nonce()))
}

// ---------------------------------------------------------------------------
// harness：IpcServer + IpcClient
// ---------------------------------------------------------------------------

struct Harness {
    /// IPC 客户端（创建 pending 用——模拟 agent 侧）。
    ipc: IpcClient,
    /// mock 后端输入记录。
    inputs: InputLog,
    audit_path: PathBuf,
    socket_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

/// controller note 10：测试结束确定性清理——abort owning task。
impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
    }
}

/// 搭建：bind IPC server（mock 后端 + 审计，allow_injection=true）→ 连接。
async fn setup() -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t8-audit-{nonce}.jsonl"));

    let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
    let backend = MockBackend {
        inputs: inputs.clone(),
        panes: vec!["pane-1".into(), "pane-2".into()],
    };

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
        .serve(
            Box::new(backend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                // T5：注入门单一来源（ToolPolicy）。
                tool_policy: protocol::ipc::ToolPolicy::new(true),
                agent: TEST_AGENT.to_owned(),
                // T2：CLI 测试面不接线 scrollback 源。
                scrollback: None,
                // T3：索引/联合事件源不接线（None → 结构化错误）。
                index: None,
                joint: None,
                agents: None,
                // T5：上下文源不接线。
                context: None,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    // 预热握手（Windows 命名管道竞态防护）：`ClientOptions::open` 对
    // ERROR_PIPE_BUSY **不重试**（tokio 文档行为）；accept 循环在接受上一
    // 连接**之后**才创建下一实例。请求往返只有在"下一实例已创建 + 连接
    // 任务已 spawn"之后才可能完成——预热保证后续新连接（CLI 自身的
    // connect）不会落入 busy 窗口。Hello 无审计副作用。
    ipc.hello().await.expect("warmup handshake");

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        // 专属 socket 子目录（bind_unix 0700 加固）一并清理（daemon_ui 同模式）。
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Harness {
        ipc,
        inputs,
        audit_path,
        socket_path,
        _server: server_handle,
        _temp: TempFiles(temp),
    }
}

impl Harness {
    /// 经 IPC 创建一个 pending 审批（agent 侧路径）。
    async fn create_pending(&self, pane: &str, text: &str) -> u64 {
        match self
            .ipc
            .request(IpcRequest::RequestInjection {
                pane: pane.to_owned(),
                text: text.to_owned(),
            })
            .await
            .expect("创建 pending 审批应成功")
        {
            IpcResponse::ApprovalCreated { id } => id,
            other => panic!("expected ApprovalCreated, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// 断言辅助
// ---------------------------------------------------------------------------

/// 审计文件 → JSONL 逐行解析。
fn audit_lines(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("审计行必须是 JSON"))
        .collect()
}

// ---------------------------------------------------------------------------
// brief Step 1：approve(id, yes/no) → bridge 收到 Resolve
// ---------------------------------------------------------------------------

/// 核心钉扎：CLI `approve <id> yes` → 返回成功，bridge 执行注入。
#[tokio::test]
async fn approve_yes_resolves_pending_and_injects() {
    let h = setup().await;
    let id = h.create_pending("pane-1", "ls -la\n").await;
    assert!(h.inputs.lock().unwrap().is_empty(), "创建后未注入");

    tess::run(
        &h.socket_path,
        Command::Approve {
            target: id.to_string(),
            decision: Some("yes".to_owned()),
        },
    )
    .await
    .expect("approve yes 应成功");

    assert_eq!(
        h.inputs.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "ls -la\n".to_owned())][..],
        "approve 后注入应发生且内容原样（经 bridge，绝不直接注入）"
    );
    // 审计：approve 决策记录（v2 PermissionDecision 载荷）。
    let lines = audit_lines(&h.audit_path);
    let decided: Vec<&Value> = lines
        .iter()
        .filter(|v| {
            v.get("kind").and_then(Value::as_str) == Some("permission_decision")
                && v["payload"]["permission_decision"]["decision"] == serde_json::json!("approve")
        })
        .collect();
    assert_eq!(decided.len(), 1, "应追加一条 approve 决策记录");
}

/// CLI `approve <id> no` → 返回成功，零注入，reject 决策记录。
#[tokio::test]
async fn approve_no_resolves_without_injection() {
    let h = setup().await;
    let id = h.create_pending("pane-1", "rm -rf /\n").await;

    tess::run(
        &h.socket_path,
        Command::Approve {
            target: id.to_string(),
            decision: Some("no".to_owned()),
        },
    )
    .await
    .expect("approve no 应成功");

    assert!(
        h.inputs.lock().unwrap().is_empty(),
        "reject 零注入：{:?}",
        h.inputs.lock().unwrap()
    );
    let lines = audit_lines(&h.audit_path);
    let rejected = lines
        .iter()
        .filter(|v| {
            v.get("kind").and_then(Value::as_str) == Some("permission_decision")
                && v["payload"]["permission_decision"]["decision"] == serde_json::json!("reject")
        })
        .count();
    assert_eq!(rejected, 1, "应追加一条 reject 决策记录");
}

/// unknown id → 明确错误（守护进程侧守卫；UI 层 = 非零退出）。
#[tokio::test]
async fn approve_unknown_id_errors_clearly() {
    let h = setup().await;
    let err = tess::run(
        &h.socket_path,
        Command::Approve {
            target: "999999".to_owned(),
            decision: Some("yes".to_owned()),
        },
    )
    .await
    .expect_err("unknown id 应报错");
    match err {
        CliError::Ipc(protocol::ipc::IpcError::Remote(msg)) => assert!(
            msg.contains("unknown approval id"),
            "错误应说明 unknown approval id：{msg}"
        ),
        other => panic!("应为 Ipc(Remote) 错误，实际：{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// sessions / status / approve list 对真实 server 成功
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sessions_status_and_approve_list_succeed_against_server() {
    let h = setup().await;
    h.create_pending("pane-1", "ls -la\n").await;

    tess::run(&h.socket_path, Command::Sessions)
        .await
        .expect("sessions 应成功");
    tess::run(&h.socket_path, Command::Status)
        .await
        .expect("status 应成功");
    tess::run(
        &h.socket_path,
        Command::Approve {
            target: "list".to_owned(),
            decision: None,
        },
    )
    .await
    .expect("approve list 应成功");
}

// ---------------------------------------------------------------------------
// 参数校验（Usage）：连接之前发生——无需守护进程
// ---------------------------------------------------------------------------

#[tokio::test]
async fn usage_errors_precede_connection() {
    let dead = unreachable_socket_path();

    // `list` 携带 decision → usage 错误。
    let err = tess::run(
        &dead,
        Command::Approve {
            target: "list".to_owned(),
            decision: Some("yes".to_owned()),
        },
    )
    .await
    .expect_err("list + decision 应为 usage 错误");
    assert!(matches!(err, CliError::Usage(_)), "实际：{err:?}");

    // 非数字、非 list 的 target → usage 错误。
    let err = tess::run(
        &dead,
        Command::Approve {
            target: "abc".to_owned(),
            decision: Some("yes".to_owned()),
        },
    )
    .await
    .expect_err("非法 target 应为 usage 错误");
    assert!(matches!(err, CliError::Usage(_)), "实际：{err:?}");

    // id 缺 decision → usage 错误。
    let err = tess::run(
        &dead,
        Command::Approve {
            target: "1".to_owned(),
            decision: None,
        },
    )
    .await
    .expect_err("缺 decision 应为 usage 错误");
    assert!(matches!(err, CliError::Usage(_)), "实际：{err:?}");

    // 非法 decision → usage 错误。
    let err = tess::run(
        &dead,
        Command::Approve {
            target: "1".to_owned(),
            decision: Some("maybe".to_owned()),
        },
    )
    .await
    .expect_err("非法 decision 应为 usage 错误");
    assert!(matches!(err, CliError::Usage(_)), "实际：{err:?}");
}

// ---------------------------------------------------------------------------
// 守护进程缺席 → Connect 错误（UI 层 = 非零退出 + 明确信息）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn connect_failure_maps_to_connect_error() {
    let dead = unreachable_socket_path();
    let err = tess::run(&dead, Command::Status)
        .await
        .expect_err("守护进程缺席应报 Connect 错误");
    match err {
        CliError::Connect(path, e) => {
            assert_eq!(path, dead);
            assert!(!e.to_string().is_empty(), "应携带底层 IO 错误");
        }
        other => panic!("应为 Connect 错误，实际：{other:?}"),
    }
}
