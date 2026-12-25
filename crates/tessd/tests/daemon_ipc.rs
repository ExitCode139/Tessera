//! daemon IPC 面接口层测试（R7 接口层：bind/serve/Hello/重复启动拒绝 +
//! 畸形输入/断连——daemon 层集成；protocol 层已由 T7 钉扎，本文件以**真实
//! 后端**（PtyBackend）补 daemon 视角）。
//!
//! T9 Step 0 交接（T7 报告 §8.1）：serve 收 `Box<dyn SessionBackend>`
//! （: Send 永久契约）；ApprovalBridge 由 serve 内部自建（daemon 侧不构造）；
//! Hello 握手硬依赖；Windows `first_pipe_instance(true)` = "already running"
//! 检测。
//!
//! T2/R17：`read_scrollback` 从 Phase 0 结构化错误 stub 迁移为**真实读取**
//! ——harness 接线共享 `ScrollbackStore`（经 `SharedScrollbackStore` →
//! `ServeOptions.scrollback`）；测试直接 `ingest_event` 合成字节（确定性——
//! 真实 shell banner 非确定；bus → collector → store 全链路由
//! `daemon_ring.rs` 钉扎）。未知 pane → Error（保留）；审计约定（只读臂
//! 恰一条 ToolCall）原样维持。
//!
//! hermetic：唯一 socket/管道路径 + 临时审计文件 + Drop 清理（abort owning
//! task，controller note 10）；不依赖预运行 daemon；无 tmux/zsh。
//! 真实 PtyBackend：unix `/bin/sh`、Windows `cmd.exe`（与
//! session/tests/pty_backend.rs 同选择）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{
    IPC_PROTOCOL_VERSION, IpcClient, IpcError, IpcRequest, IpcResponse, IpcServer,
    ScrollbackSource, ServeOptions,
};
use session::SessionEvent;
use session::bus::EventBus;
use session::pty::PtyBackend;
use tessd::scrollback::{ScrollbackStore, SharedScrollbackStore};

const TEST_AGENT: &str = "tessd";

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 protocol/tests 同模式）
// ---------------------------------------------------------------------------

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

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（避免 bind_unix 对共享
/// /tmp 的 0700 加固副作用——hermetic）+ 唯一 socket 文件；Windows = 命名
/// 管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t9i-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t9i-{nonce}"))
    }
}

// ---------------------------------------------------------------------------
// harness：真实 PtyBackend + IpcServer（daemon IPC 面）
// ---------------------------------------------------------------------------

struct Harness {
    ipc: IpcClient,
    socket_path: PathBuf,
    audit_path: PathBuf,
    /// T2：共享 scrollback store（测试直接 ingest 合成字节；IPC 读取经
    /// `SharedScrollbackStore` 适配器走同一把锁）。
    store: Arc<Mutex<ScrollbackStore>>,
    _server: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

/// controller note 10：测试结束确定性清理——abort owning task。
impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
    }
}

/// 搭建：真实 PtyBackend（headless shell 会话）→ bind → serve（接线共享
/// store）→ 连接 + 预热握手（Windows 命名管道竞态防护，T7 harness 同模式）。
async fn setup(allow_injection: bool) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t9i-audit-{nonce}.jsonl"));

    let bus = EventBus::new(16);
    #[cfg(unix)]
    let backend = PtyBackend::spawn("/bin/sh", &[], bus).expect("spawn /bin/sh");
    #[cfg(windows)]
    let backend = PtyBackend::spawn("cmd.exe", &[], bus).expect("spawn cmd.exe");

    // T2：ring store（帽充足——淘汰语义由 tests/scrollback.rs 单元钉扎；
    // 本文件只钉扎 IPC 读取面）。不接 collector：合成摄入确定性（真实 shell
    // 输出非确定）；bus → collector → store 全链路见 daemon_ring.rs。
    let store = Arc::new(Mutex::new(ScrollbackStore::new(
        8 * 1024 * 1024,
        64 * 1024 * 1024,
    )));
    let scrollback =
        Arc::new(SharedScrollbackStore::new(Arc::clone(&store))) as Arc<dyn ScrollbackSource>;

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
        .serve(
            Box::new(backend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                // T5：注入门单一来源（ToolPolicy）。
                tool_policy: protocol::ipc::ToolPolicy::new(allow_injection),
                agent: TEST_AGENT.to_owned(),
                scrollback: Some(scrollback),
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
    ipc.hello().await.expect("warmup handshake");

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().unwrap().to_path_buf());
    }
    Harness {
        ipc,
        socket_path,
        audit_path,
        store,
        _server: server_handle,
        _temp: TempFiles(temp),
    }
}

// ---------------------------------------------------------------------------
// 断言辅助
// ---------------------------------------------------------------------------

/// 审计文件 → JSONL 逐行解析。
fn audit_lines(path: &Path) -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("审计行必须是 JSON"))
        .collect()
}

// ---------------------------------------------------------------------------
// Hello 握手（硬依赖，§8.1 item 3）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hello_reports_protocol_version_and_injection_flag() {
    // 默认：只读（§9.5）。
    let h = setup(false).await;
    match h.ipc.request(IpcRequest::Hello).await.expect("hello") {
        IpcResponse::Hello {
            version,
            allow_injection,
            tool_groups,
        } => {
            assert_eq!(version, IPC_PROTOCOL_VERSION);
            assert!(!allow_injection);
            // T5：默认策略无 opt-in 组（R21——index.* 移入 opt-in）。
            assert!(
                tool_groups.is_empty(),
                "默认 Hello 无 opt-in 组：{tool_groups:?}"
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // --allow-injection 态：flag 直通（ServeOptions 唯一来源 = daemon flag）。
    let h2 = setup(true).await;
    match h2.ipc.request(IpcRequest::Hello).await.expect("hello") {
        IpcResponse::Hello {
            allow_injection, ..
        } => assert!(allow_injection),
        other => panic!("expected Hello, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// ListSessions：真实后端 pane
// ---------------------------------------------------------------------------

#[tokio::test]
async fn list_sessions_returns_real_ptybackend_pane() {
    let h = setup(false).await;
    match h.ipc.request(IpcRequest::ListSessions).await.expect("list") {
        IpcResponse::Panes { panes } => assert_eq!(panes, vec!["pane-1".to_string()]),
        other => panic!("expected Panes, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// read_scrollback 真实读取（T2/R17 关闭——合成摄入 + IPC 读取）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_scrollback_returns_real_lines_with_real_backend() {
    let h = setup(false).await;
    // 合成摄入（确定性内容；真实 shell banner 非确定，不混入断言）。
    h.store.lock().unwrap().ingest_event(&SessionEvent::Output {
        pane: "pane-1".to_owned(),
        bytes: b"hello\nworld\n".to_vec(),
    });
    match h
        .ipc
        .request(IpcRequest::ReadScrollback {
            pane: "pane-1".to_owned(),
            // range=2 = 恰好可用行数 → 不触发"range 超出"截断项
            //（超出路径由 tests/scrollback.rs 真值表 + daemon_ring 钉扎）。
            range: Some(2),
        })
        .await
        .expect("真实读取应成功（R17 关闭）")
    {
        IpcResponse::Scrollback { lines, truncated } => {
            assert_eq!(lines, vec!["hello".to_owned(), "world".to_owned()]);
            assert!(!truncated, "无淘汰 + range 未超出 → 不截断");
        }
        other => panic!("expected Scrollback, got {other:?}"),
    }
    // 只读臂审计约定原样维持：恰一条 ToolCall（内容边界：无输出泄入审计）。
    let lines = audit_lines(&h.audit_path);
    let entries: Vec<&serde_json::Value> = lines
        .iter()
        .filter(|v| v.get("kind").and_then(serde_json::Value::as_str) == Some("tool_call"))
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "read_scrollback 调用应恰写一条 tool_call 审计"
    );
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        serde_json::json!("terminal.read_scrollback")
    );
    assert!(entries[0]["payload"]["tool_call"].get("output").is_none());
}

#[tokio::test]
async fn read_scrollback_unknown_pane_errors_and_server_keeps_serving() {
    let h = setup(false).await;
    // 未知 pane → Error（保留 Phase 0 语义；R17 关闭的是"已知 pane 也错误"）。
    let err = h
        .ipc
        .request(IpcRequest::ReadScrollback {
            pane: "no-such-pane".to_owned(),
            range: None,
        })
        .await
        .expect_err("未知 pane 应返回错误");
    match err {
        IpcError::Remote(msg) => {
            assert!(msg.contains("unknown pane"), "错误应说明未知 pane：{msg}")
        }
        other => panic!("expected Remote error, got {other:?}"),
    }
    // 服务器继续服务（R7）：后续合法请求正常。
    match h
        .ipc
        .request(IpcRequest::ListSessions)
        .await
        .expect("list after unknown-pane error")
    {
        IpcResponse::Panes { panes } => assert_eq!(panes, vec!["pane-1".to_string()]),
        other => panic!("expected Panes, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 重复启动拒绝（§8.1 item 4：first_pipe_instance / unix 存活探测）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_bind_rejected_while_first_server_serves() {
    let h = setup(false).await;
    // 第一个 server 正在服务（harness 存活）→ 同端点第二次 bind 必须失败。
    // （IpcServer 无 Debug → match 而非 expect_err。）
    let err = match IpcServer::bind(&h.socket_path) {
        Ok(_) => panic!("端点被存活 daemon 占用时 bind 必须失败"),
        Err(e) => e,
    };
    #[cfg(unix)]
    assert!(
        err.to_string().contains("already running"),
        "unix 存活探测应给出 'already running' 清晰错误：{err}"
    );
    // Windows：OS 错误（first_pipe_instance(true) 冲突）——错误通道一致
    //（io::Error），清晰消息映射属 daemon 层（daemon.rs Bind 错误包装 +
    // UI 层 daemon_ui.rs 钉扎用户可见消息）。
    #[cfg(windows)]
    assert!(
        !err.to_string().is_empty(),
        "Windows bind 冲突应有非空错误消息：{err}"
    );
}

// ---------------------------------------------------------------------------
// 注入门控（§9.5 defense in depth，daemon IPC 面）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn injection_gated_by_allow_injection_at_ipc_layer() {
    // false：IPC 层拒绝（即便 MCP 面未注册工具）。
    let h = setup(false).await;
    let err = h
        .ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".to_owned(),
            text: "echo hi\n".to_owned(),
        })
        .await
        .expect_err("allow_injection=false 时 IPC 层应拒绝注入");
    match err {
        IpcError::Remote(msg) => assert!(msg.contains("injection"), "拒绝消息应说明原因：{msg}"),
        other => panic!("expected Remote error, got {other:?}"),
    }

    // true：创建 pending 审批（**未注入**——真实 shell 会话保持空闲；
    // 注入执行属 resolve 路径，T7/T8 已以 mock 后端钉扎）。
    let h2 = setup(true).await;
    match h2
        .ipc
        .request(IpcRequest::RequestInjection {
            pane: "pane-1".to_owned(),
            text: "echo hi\n".to_owned(),
        })
        .await
        .expect("RequestInjection")
    {
        IpcResponse::ApprovalCreated { id } => assert!(id >= 1),
        other => panic!("expected ApprovalCreated, got {other:?}"),
    }
    // pending 可见（tess approve list 路径）。
    match h2
        .ipc
        .request(IpcRequest::ListPendingApprovals)
        .await
        .expect("list pending")
    {
        IpcResponse::PendingApprovals { approvals } => {
            assert_eq!(approvals.len(), 1);
            assert_eq!(approvals[0].pane, "pane-1");
            assert_eq!(approvals[0].command, "echo hi\n");
            // 审计 agent = 实例标签（T8 §7.1：CLI/MCP 调用共用）。
            assert_eq!(approvals[0].agent, TEST_AGENT);
        }
        other => panic!("expected PendingApprovals, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 畸形输入 / 断连（R7 接口层红线，daemon 层集成）
// ---------------------------------------------------------------------------

/// 原始字节级 IPC 客户端（绕过 IpcClient 序列化——与 protocol/tests 同模式，
/// 复制方法而非文件：测试工具不导出，controller note 10）。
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

#[tokio::test]
async fn malformed_line_gets_error_response_and_server_keeps_serving() {
    let h = setup(false).await;
    let mut raw = RawConn::connect(&h.socket_path).await.expect("raw connect");

    // 畸形 JSON 行 → 错误响应（不崩溃、不断连）。
    raw.write_line("not json at all {{{\n")
        .await
        .expect("write malformed");
    let resp: serde_json::Value =
        serde_json::from_str(&raw.read_line().await.expect("read error resp"))
            .expect("error response must be JSON");
    assert_eq!(resp["type"], serde_json::json!("error"));
    assert!(resp["message"].as_str().is_some());

    // 同一连接继续服务：合法请求正常响应（真实后端 pane）。
    raw.write_line("{\"type\":\"list_sessions\"}\n")
        .await
        .expect("write valid");
    let resp: serde_json::Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], serde_json::json!("panes"));
    assert_eq!(resp["panes"], serde_json::json!(["pane-1"]));
}

#[tokio::test]
async fn client_disconnect_keeps_server_healthy() {
    let h = setup(false).await;
    // 连接 → Hello → 断开（drop raw conn）。
    let mut raw = RawConn::connect(&h.socket_path).await.expect("raw connect");
    raw.write_line("{\"type\":\"hello\"}\n")
        .await
        .expect("write hello");
    let _ = raw.read_line().await.expect("read hello resp");
    drop(raw);

    // 服务器健康：新连接 + 请求仍可用（断开不拖垮 daemon）。
    let fresh = IpcClient::connect(&h.socket_path).await.expect("reconnect");
    match fresh
        .request(IpcRequest::ListSessions)
        .await
        .expect("list after disconnect")
    {
        IpcResponse::Panes { panes } => assert_eq!(panes, vec!["pane-1".to_string()]),
        other => panic!("expected Panes, got {other:?}"),
    }
}
