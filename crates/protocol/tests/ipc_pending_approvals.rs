//! IPC pending 审批列表测试（Task 8，R16 协议扩展）。
//!
//! 钉扎新增线协议变体（brief 缺陷裁决：`approve list` 在 T7 的 IPC 协议上
//! 不可实现——无 list-pending 请求变体、bridge pending 表私有）：
//! - [`IpcRequest::ListPendingApprovals`] → [`IpcResponse::PendingApprovals`]：
//!   pending 审批摘要（id/agent/pane/command）按 id 升序（= 请求顺序）；
//! - 只读调用约定：owning task 写 [`ToolCallEntry`]（tool=`approval.list`），
//!   fail-closed 次序（审计失败 → 拒绝调用）；**内容边界**：响应携带命令
//!   文本（CLI 需要展示给用户审批），但工具调用审计记录**绝不**携带；
//! - resolve 消费 pending（approve 后列表移除该项）；
//! - `allow_injection=false` 时被拒绝的注入尝试不进入 pending 列表；
//! - 线格式（serde tag 名）经原始字节连接钉扎。
//!
//! harness 模式与 `mcp_tools.rs` 相同（真实 IpcServer + mock 后端 + 真实
//! 审计文件；Drop abort owning task——controller note 10）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::ApprovalDecision;
use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{IpcClient, IpcRequest, IpcResponse, IpcServer, ServeOptions};
use serde_json::{Value, json};
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端（与 tests/bridge.rs / mcp_tools.rs 同模式）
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
// 临时资源（唯一命名 + Drop 清理；与 mcp_tools.rs 同模式）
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
            .join(format!("tessera-t-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t-{nonce}"))
    }
}

// ---------------------------------------------------------------------------
// harness：IpcServer + IpcClient（无 MCP 层——本文件只测 IPC 面）
// ---------------------------------------------------------------------------

struct Harness {
    /// IPC 客户端（创建 pending / 发请求）。
    ipc: IpcClient,
    /// mock 后端输入记录。
    inputs: InputLog,
    audit_path: PathBuf,
    socket_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

/// controller note 10（T7 评审教训）：测试结束**确定性**清理——abort
/// owning task，使审计句柄/连接任务不活到 runtime 关闭。
impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
    }
}

/// 搭建：bind IPC server（mock 后端 + 审计）→ 连接 IpcClient。
async fn setup(allow_injection: bool) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t-audit-{nonce}.jsonl"));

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
                // T5：注入门单一来源——原 allow_injection 并入 ToolPolicy。
                tool_policy: protocol::ipc::ToolPolicy::new(allow_injection),
                agent: TEST_AGENT.to_owned(),
                // T2：本测试面不接线 scrollback 源（见 mcp_tools.rs 同注）。
                scrollback: None,
                // T3：索引/联合事件源不接线（None → 结构化错误）。
                index: None,
                joint: None,
                agents: None,
                // T5：上下文源不接线（None → 结构化错误）。
                context: None,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    // 预热握手（Windows 命名管道竞态防护）：`ClientOptions::open` 对
    // ERROR_PIPE_BUSY **不重试**（tokio 文档行为）；accept 循环在接受上一
    // 连接之后才创建下一实例。请求往返只有在"下一实例已创建 + 连接任务
    // 已 spawn"之后才可能完成——预热保证后续新连接（RawConn / 重连）不会
    // 落入 busy 窗口。Hello 无审计副作用。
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
    /// 经 IPC 创建一个 pending 审批（allow_injection=true 的 server）。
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

/// 工具调用审计条目（v2：`kind == "tool_call"` 判别）。
fn tool_call_entries(lines: &[Value]) -> Vec<&Value> {
    lines
        .iter()
        .filter(|v| v.get("kind").and_then(Value::as_str) == Some("tool_call"))
        .collect()
}

/// 解包 [`IpcResponse::PendingApprovals`]。
fn unwrap_approvals(resp: IpcResponse) -> Vec<Value> {
    match resp {
        IpcResponse::PendingApprovals { approvals } => approvals
            .into_iter()
            .map(|a| {
                json!({
                    "id": a.id,
                    "agent": a.agent,
                    "pane": a.pane,
                    "command": a.command,
                })
            })
            .collect(),
        other => panic!("expected PendingApprovals, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

/// 核心钉扎：pending 审批摘要（id/agent/pane/command）按 id 升序返回。
#[tokio::test]
async fn list_pending_approvals_returns_summaries_in_id_order() {
    let h = setup(true).await;
    let id1 = h.create_pending("pane-1", "ls -la\n").await;
    let id2 = h.create_pending("pane-2", "git status\n").await;

    let approvals = unwrap_approvals(
        h.ipc
            .request(IpcRequest::ListPendingApprovals)
            .await
            .expect("ListPendingApprovals 应成功"),
    );
    assert_eq!(approvals.len(), 2, "应返回两个 pending 审批：{approvals:?}");
    assert_eq!(
        approvals[0]["id"],
        json!(id1),
        "id 升序（= 请求顺序）：{approvals:?}"
    );
    assert_eq!(approvals[1]["id"], json!(id2));
    assert_eq!(approvals[0]["agent"], json!(TEST_AGENT));
    assert_eq!(approvals[0]["pane"], json!("pane-1"));
    assert_eq!(approvals[0]["command"], json!("ls -la\n"));
    assert_eq!(approvals[1]["pane"], json!("pane-2"));
    assert_eq!(approvals[1]["command"], json!("git status\n"));
    // 未注入（安全不变量 §3.3）。
    assert!(h.inputs.lock().unwrap().is_empty());
}

/// 无 pending 审批 → 空列表（不是错误）。
#[tokio::test]
async fn list_pending_approvals_empty_when_none_pending() {
    let h = setup(true).await;
    let approvals = unwrap_approvals(
        h.ipc
            .request(IpcRequest::ListPendingApprovals)
            .await
            .expect("ListPendingApprovals 应成功"),
    );
    assert!(
        approvals.is_empty(),
        "无 pending 时应为空列表：{approvals:?}"
    );
}

/// 只读调用约定：owning task 经 bridge 写 v2 ToolCall 记录（tool=
/// `approval.list`）；fail-closed 次序与其余只读臂一致；**内容边界**：
/// 工具调用审计绝不携带命令文本（响应携带是合法的——审计是另一回事）。
#[tokio::test]
async fn list_pending_approvals_call_is_audited_without_command_content() {
    let h = setup(true).await;
    h.create_pending("pane-1", "ls -la\n").await;

    h.ipc
        .request(IpcRequest::ListPendingApprovals)
        .await
        .expect("ListPendingApprovals 应成功");

    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    // 恰一条：本次 list 调用（RequestInjection 的审计是 bridge pending
    // 记录（Injection），不是 tool_call——T7 约定：注入类不写工具调用记录）。
    assert_eq!(entries.len(), 1, "list 调用应恰写一条 tool_call 审计");
    assert_eq!(entries[0]["kind"], json!("tool_call"));
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("approval.list")
    );
    assert_eq!(entries[0]["agent_id"], json!(TEST_AGENT));
    assert!(entries[0]["pane_id"].is_null(), "无 pane 上下文 → null");
    assert_eq!(
        entries[0]["payload"]["tool_call"]["args"],
        json!(""),
        "无参数 → 空摘要"
    );
    // 内容边界：tool_call 记录绝不携带命令文本。
    let raw = entries[0].to_string();
    assert!(
        !raw.contains("ls -la"),
        "tool_call 审计绝不含命令文本：{raw}"
    );
}

/// resolve 消费 pending：approve 后列表移除该项（注入发生）。
#[tokio::test]
async fn resolved_approval_disappears_from_pending_list() {
    let h = setup(true).await;
    let id = h.create_pending("pane-1", "whoami\n").await;

    h.ipc
        .request(IpcRequest::ResolveApproval {
            id,
            decision: ApprovalDecision::Approve,
        })
        .await
        .expect("resolve 应成功");

    let approvals = unwrap_approvals(
        h.ipc
            .request(IpcRequest::ListPendingApprovals)
            .await
            .expect("ListPendingApprovals 应成功"),
    );
    assert!(
        approvals.is_empty(),
        "已决策的审批应离开 pending 列表：{approvals:?}"
    );
    assert_eq!(
        h.inputs.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "whoami\n".to_owned())][..],
        "approve 后注入应发生"
    );
}

/// `allow_injection=false`：被拒绝的注入尝试不进入 pending 列表。
#[tokio::test]
async fn refused_injection_attempt_does_not_appear_in_pending_list() {
    let h = setup(false).await;
    h.ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".into(),
            text: "ls\n".into(),
        })
        .await
        .expect_err("allow_injection=false 时 IPC 层应拒绝注入");

    let approvals = unwrap_approvals(
        h.ipc
            .request(IpcRequest::ListPendingApprovals)
            .await
            .expect("ListPendingApprovals 应成功"),
    );
    assert!(
        approvals.is_empty(),
        "被拒绝的注入不产生 pending：{approvals:?}"
    );
}

/// 线格式钉扎（serde tag 名）：原始字节连接发送
/// `{"type":"list_pending_approvals"}` → 响应 `{"type":"pending_approvals",
/// "approvals":[...]}`。外部消费者（未来 CLI 之外的客户端）依赖此契约。
#[tokio::test]
async fn pending_approvals_wire_format_is_pinned() {
    let h = setup(true).await;
    let id = h.create_pending("pane-1", "ls -la\n").await;

    let mut raw = RawConn::connect(&h.socket_path).await.expect("raw connect");
    raw.write_line("{\"type\":\"list_pending_approvals\"}\n")
        .await
        .expect("write request");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], json!("pending_approvals"));
    let approvals = resp["approvals"].as_array().expect("approvals 数组");
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0]["id"], json!(id));
    assert_eq!(approvals[0]["agent"], json!(TEST_AGENT));
    assert_eq!(approvals[0]["pane"], json!("pane-1"));
    assert_eq!(approvals[0]["command"], json!("ls -la\n"));
}

// ---------------------------------------------------------------------------
// 原始字节级客户端（绕过 IpcClient 序列化——与 mcp_tools.rs 同模式，复制
// 方法而非文件：测试工具不导出，controller note 10）
// ---------------------------------------------------------------------------

#[cfg(unix)]
struct RawConn {
    reader: tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::UnixStream>>,
    writer: tokio::io::WriteHalf<tokio::net::UnixStream>,
}

#[cfg(windows)]
struct RawConn {
    reader:
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeClient>>,
    writer: tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeClient>,
}

impl RawConn {
    async fn connect(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(path).await?;
            let (r, w) = tokio::io::split(stream);
            Ok(Self {
                reader: tokio::io::BufReader::new(r),
                writer: w,
            })
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ClientOptions;
            let pipe = ClientOptions::new().open(path)?;
            let (r, w) = tokio::io::split(pipe);
            Ok(Self {
                reader: tokio::io::BufReader::new(r),
                writer: w,
            })
        }
    }

    async fn write_line(&mut self, payload: &str) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        match self {
            #[cfg(unix)]
            Self { writer, .. } => {
                writer.write_all(payload.as_bytes()).await?;
                writer.flush().await
            }
            #[cfg(windows)]
            Self { writer, .. } => {
                writer.write_all(payload.as_bytes()).await?;
                writer.flush().await
            }
        }
    }

    async fn read_line(&mut self) -> std::io::Result<String> {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        match self {
            #[cfg(unix)]
            Self { reader, .. } => {
                reader.read_line(&mut line).await?;
            }
            #[cfg(windows)]
            Self { reader, .. } => {
                reader.read_line(&mut line).await?;
            }
        }
        Ok(line)
    }
}
