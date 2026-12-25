//! IPC agent 控制臂测试（T4B：`AgentList` / `AgentStop` / `AgentPrompt`）。
//!
//! 钉扎新增线协议变体（brief Step 3：`tess agent list|stop` + e2e prompt 驱动）：
//! - [`IpcRequest::AgentList`] → [`IpcResponse::AgentList`]：运行中 agent 摘要；
//! - [`IpcRequest::AgentStop`] → [`IpcResponse::AgentStopped`]：停止请求（异步
//!   ——agent 宿主任务执行优雅关闭；未知 id → 源错误映射 [`IpcResponse::Error`]）；
//! - [`IpcRequest::AgentPrompt`] → [`IpcResponse::AgentPromptAccepted`]：prompt
//!   请求已接受（执行异步；prompt 文本**不进审计**——内容边界 §9.2 保守）；
//! - 审计约定：三臂均先写 v2 ToolCall 记录（fail-closed，与只读臂同一次序）；
//!   `agent.stop`/`agent.prompt` args 摘要只携带 id（无内容）；
//! - 无源（`ServeOptions.agents = None`）：`AgentList` → 空列表（合法查询，
//!   零 agent）；`AgentStop`/`AgentPrompt` → 结构化错误（控制操作无对象）；
//! - 线格式（serde tag 名）经原始字节连接钉扎。
//!
//! harness 模式与 `ipc_pending_approvals.rs` 相同（真实 IpcServer + mock 后端 +
//! 真实审计文件 + mock agent 源；Drop abort owning task）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{
    AgentControlSource, AgentInfoDto, AgentStateDto, IpcClient, IpcError, IpcRequest, IpcResponse,
    IpcServer, ServeOptions,
};
use serde_json::{Value, json};
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端（与 ipc_pending_approvals.rs 同模式——本测试面不测注入）
// ---------------------------------------------------------------------------

struct MockBackend;

impl SessionBackend for MockBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        Box::pin(async { vec!["pane-1".into()] })
    }

    fn send_input(
        &self,
        _pane: &PaneId,
        _text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

// ---------------------------------------------------------------------------
// mock agent 控制源（记录调用；可配置失败）
// ---------------------------------------------------------------------------

/// [`AgentControlSource`] mock：调用记录（stop id / prompt (id, text)）+
/// list 调用计数；`fail_stop` = stop 返回 Err（未知 id 映射路径）。
struct MockAgentSource {
    agents: Vec<AgentInfoDto>,
    stopped: Arc<Mutex<Vec<String>>>,
    prompts: Arc<Mutex<Vec<(String, String)>>>,
    list_calls: AtomicUsize,
    fail_stop: AtomicBool,
}

impl MockAgentSource {
    fn new(agents: Vec<AgentInfoDto>) -> Self {
        Self {
            agents,
            stopped: Arc::new(Mutex::new(Vec::new())),
            prompts: Arc::new(Mutex::new(Vec::new())),
            list_calls: AtomicUsize::new(0),
            fail_stop: AtomicBool::new(false),
        }
    }
}

impl AgentControlSource for MockAgentSource {
    fn list(&self) -> Vec<AgentInfoDto> {
        self.list_calls.fetch_add(1, Ordering::Relaxed);
        self.agents.clone()
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        if self.fail_stop.load(Ordering::Relaxed) {
            return Err(format!("unknown agent: {id}"));
        }
        self.stopped.lock().unwrap().push(id.to_owned());
        Ok(())
    }

    fn prompt(&self, id: &str, text: &str) -> Result<(), String> {
        self.prompts
            .lock()
            .unwrap()
            .push((id.to_owned(), text.to_owned()));
        Ok(())
    }
}

fn sample_agents() -> Vec<AgentInfoDto> {
    vec![AgentInfoDto {
        id: "pi-acp-1".to_owned(),
        cli: "pi-acp".to_owned(),
        command: "npx -y --package=pi-acp pi-acp".to_owned(),
        session: Some("sess-1".to_owned()),
        state: AgentStateDto::Running,
    }]
}

// ---------------------------------------------------------------------------
// 临时资源 + harness（与 ipc_pending_approvals.rs 同模式）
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

struct Harness {
    ipc: IpcClient,
    source: Arc<MockAgentSource>,
    audit_path: PathBuf,
    socket_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
    }
}

/// 搭建：bind IPC server（mock 后端 + 审计 + mock agent 源）→ 连接 IpcClient。
async fn setup(with_source: bool) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t-audit-{nonce}.jsonl"));

    let source = Arc::new(MockAgentSource::new(sample_agents()));
    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
        .serve(
            Box::new(MockBackend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                // T5：注入门单一来源（ToolPolicy）。
                tool_policy: protocol::ipc::ToolPolicy::new(false),
                agent: TEST_AGENT.to_owned(),
                scrollback: None,
                index: None,
                joint: None,
                agents: if with_source {
                    Some(Arc::clone(&source) as Arc<dyn AgentControlSource>)
                } else {
                    None
                },
                // T5：上下文源不接线。
                context: None,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    ipc.hello().await.expect("warmup handshake");

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Harness {
        ipc,
        source,
        audit_path,
        socket_path,
        _server: server_handle,
        _temp: TempFiles(temp),
    }
}

// ---------------------------------------------------------------------------
// 断言辅助
// ---------------------------------------------------------------------------

fn audit_lines(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("审计行必须是 JSON"))
        .collect()
}

fn tool_call_entries(lines: &[Value]) -> Vec<&Value> {
    lines
        .iter()
        .filter(|v| v.get("kind").and_then(Value::as_str) == Some("tool_call"))
        .collect()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

/// AgentList → mock 源的 agent 摘要（源 list 被调用）。
#[tokio::test]
async fn agent_list_returns_source_agents() {
    let h = setup(true).await;
    match h
        .ipc
        .request(IpcRequest::AgentList)
        .await
        .expect("AgentList 应成功")
    {
        IpcResponse::AgentList { agents } => {
            assert_eq!(agents.len(), 1);
            assert_eq!(agents[0].id, "pi-acp-1");
            assert_eq!(agents[0].cli, "pi-acp");
            assert_eq!(agents[0].session.as_deref(), Some("sess-1"));
            assert_eq!(agents[0].state, AgentStateDto::Running);
        }
        other => panic!("expected AgentList, got {other:?}"),
    }
    assert_eq!(h.source.list_calls.load(Ordering::Relaxed), 1);
}

/// 审计约定：AgentList 先写 v2 ToolCall（tool=`agent.list`，args 空）。
#[tokio::test]
async fn agent_list_call_is_audited() {
    let h = setup(true).await;
    h.ipc
        .request(IpcRequest::AgentList)
        .await
        .expect("AgentList 应成功");
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1, "AgentList 应恰写一条 tool_call 审计");
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("agent.list")
    );
    assert_eq!(entries[0]["agent_id"], json!(TEST_AGENT));
    assert_eq!(entries[0]["payload"]["tool_call"]["args"], json!(""));
}

/// AgentStop → 源收到 id（停止请求）；审计 tool=`agent.stop` args=`id=…`。
#[tokio::test]
async fn agent_stop_reaches_source_and_is_audited() {
    let h = setup(true).await;
    match h
        .ipc
        .request(IpcRequest::AgentStop {
            id: "pi-acp-1".to_owned(),
        })
        .await
        .expect("AgentStop 应成功")
    {
        IpcResponse::AgentStopped => {}
        other => panic!("expected AgentStopped, got {other:?}"),
    }
    assert_eq!(
        h.source.stopped.lock().unwrap().as_slice(),
        &["pi-acp-1".to_owned()][..],
        "源应收到停止请求"
    );
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("agent.stop")
    );
    assert_eq!(
        entries[0]["payload"]["tool_call"]["args"],
        json!("id=pi-acp-1")
    );
}

/// 源拒绝（未知 id）→ [`IpcResponse::Error`] → [`IpcError::Remote`]（CLI
/// exit 1 路径）。
#[tokio::test]
async fn agent_stop_unknown_id_maps_to_remote_error() {
    let h = setup(true).await;
    h.source.fail_stop.store(true, Ordering::Relaxed);
    let err = h
        .ipc
        .request(IpcRequest::AgentStop {
            id: "nope-9".to_owned(),
        })
        .await
        .expect_err("未知 id 应映射错误");
    match err {
        IpcError::Remote(msg) => assert!(msg.contains("nope-9"), "消息含 id：{msg}"),
        other => panic!("expected Remote error, got {other:?}"),
    }
}

/// AgentPrompt → 源收到 (id, text)；响应 accepted（执行异步）。
#[tokio::test]
async fn agent_prompt_reaches_source_with_text() {
    let h = setup(true).await;
    match h
        .ipc
        .request(IpcRequest::AgentPrompt {
            id: "pi-acp-1".to_owned(),
            text: "echo hello".to_owned(),
        })
        .await
        .expect("AgentPrompt 应成功")
    {
        IpcResponse::AgentPromptAccepted => {}
        other => panic!("expected AgentPromptAccepted, got {other:?}"),
    }
    assert_eq!(
        h.source.prompts.lock().unwrap().as_slice(),
        &[("pi-acp-1".to_owned(), "echo hello".to_owned())][..],
        "源应收到 prompt (id, text)"
    );
}

/// 内容边界（§9.2 保守）：prompt 文本**绝不**进入审计记录（args 只携带 id）。
#[tokio::test]
async fn agent_prompt_text_never_enters_audit() {
    let h = setup(true).await;
    h.ipc
        .request(IpcRequest::AgentPrompt {
            id: "pi-acp-1".to_owned(),
            text: "SECRET_PROMPT_TEXT".to_owned(),
        })
        .await
        .expect("AgentPrompt 应成功");
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json!("agent.prompt")
    );
    assert_eq!(
        entries[0]["payload"]["tool_call"]["args"],
        json!("id=pi-acp-1")
    );
    let raw = entries[0].to_string();
    assert!(
        !raw.contains("SECRET_PROMPT_TEXT"),
        "tool_call 审计绝不含 prompt 文本：{raw}"
    );
}

/// 无源：AgentList → 空列表（合法查询，零 agent——CLI "no agents"）；
/// AgentStop/AgentPrompt → 结构化错误（控制操作无对象）。
#[tokio::test]
async fn agent_arms_without_source() {
    let h = setup(false).await;
    match h
        .ipc
        .request(IpcRequest::AgentList)
        .await
        .expect("无源 AgentList 仍应成功（空列表）")
    {
        IpcResponse::AgentList { agents } => assert!(agents.is_empty()),
        other => panic!("expected AgentList, got {other:?}"),
    }
    h.ipc
        .request(IpcRequest::AgentStop {
            id: "x-1".to_owned(),
        })
        .await
        .expect_err("无源 AgentStop 应报错");
    h.ipc
        .request(IpcRequest::AgentPrompt {
            id: "x-1".to_owned(),
            text: "hi".to_owned(),
        })
        .await
        .expect_err("无源 AgentPrompt 应报错");
}

/// 线格式钉扎（serde tag 名）：原始字节连接。
#[tokio::test]
async fn agent_control_wire_format_is_pinned() {
    let h = setup(true).await;

    let mut raw = RawConn::connect(&h.socket_path).await.expect("raw connect");
    raw.write_line("{\"type\":\"agent_list\"}\n")
        .await
        .expect("write request");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], json!("agent_list"));
    let agents = resp["agents"].as_array().expect("agents 数组");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["id"], json!("pi-acp-1"));
    assert_eq!(agents[0]["state"], json!("running"));

    raw.write_line("{\"type\":\"agent_stop\",\"id\":\"pi-acp-1\"}\n")
        .await
        .expect("write request");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], json!("agent_stopped"));

    raw.write_line("{\"type\":\"agent_prompt\",\"id\":\"pi-acp-1\",\"text\":\"hi\"}\n")
        .await
        .expect("write request");
    let resp: Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], json!("agent_prompt_accepted"));
}

// ---------------------------------------------------------------------------
// 原始字节级客户端（与 ipc_pending_approvals.rs 同模式——复制方法而非文件）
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
