//! daemon ring 集成测试（T2 Step 4）：真实 bus 事件 → collector → store →
//! IPC `read_scrollback` 真实读取全链路（R17 关闭的集成证据）。
//!
//! 钉扎内容（brief Step 4 + controller 要求）：
//! - bus `Output` 事件经 collector 摄入 store，IPC 读取返回真实行；
//! - per-pane 帽淘汰 → IPC 读取 `truncated=true`（淘汰诚实）；
//! - 全局帽 LRU 淘汰（经 bus 路径）→ 被淘汰 pane truncated、未淘汰 pane 不
//!   truncated（pane 级判定）；
//! - 未知 pane → Error（保留）；
//! - 畸形 range（0 / 超出 u64 的 JSON 数字）→ Error 不崩、服务器继续服务
//!   （R7）；超大合法 range（u64::MAX）→ 全部可用行 + truncated；
//! - collector 退出语义：bus 关闭（全部 sender drop）→ 任务干净退出
//!   （无悬挂、无 panic——controller 红线）。
//!
//! 单元层（淘汰顺序/LRU/真值表/stats/块索引）见 tests/scrollback.rs；
//! 本文件只钉扎**集成链路**（bus → collector → store → IPC）。
//!
//! hermetic：唯一 socket/管道路径（unix = temp_dir 专属子目录——bind_unix
//! 0700 加固红线，Phase 0 教训 dcbbd30/53ff32b）+ 临时审计文件 + Drop 清理
//! （abort owning task + collector，controller note 10）；mock 后端（无真实
//! shell——输出由测试经 bus 合成，确定性）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{
    IpcClient, IpcError, IpcRequest, IpcResponse, IpcServer, ScrollbackSource, ServeOptions,
};
use session::bus::EventBus;
use session::{PaneId, SessionBackend, SessionEvent};
use tessd::scrollback::{ScrollbackStore, SharedScrollbackStore, spawn_collector};

const TEST_AGENT: &str = "tessd-ring";

// ---------------------------------------------------------------------------
// mock 后端（与 protocol/tests/mcp_tools.rs 同模式；panes 受控）
// ---------------------------------------------------------------------------

struct MockBackend {
    panes: Vec<PaneId>,
}

impl SessionBackend for MockBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        let panes = self.panes.clone();
        Box::pin(async move { panes })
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
// 临时资源（唯一命名 + Drop 清理；与 daemon_ipc.rs 同模式）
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

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（bind_unix 对父目录 0700
/// 加固——共享 /tmp 非属主用户下 EPERM，Phase 0 教训）+ 唯一 socket 文件；
/// Windows = 命名管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t2r-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t2r-{nonce}"))
    }
}

// ---------------------------------------------------------------------------
// harness：bus + collector + store + IpcServer（mock 后端）
// ---------------------------------------------------------------------------

struct Harness {
    ipc: IpcClient,
    /// 事件总线（`Option`：退出测试 take 后 drop → 通道关闭 → collector 自退）。
    bus: Option<EventBus>,
    store: Arc<Mutex<ScrollbackStore>>,
    audit_path: PathBuf,
    socket_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    collector: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

/// controller note 10：测试结束确定性清理——abort owning task + collector。
impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
        self.collector.abort();
    }
}

impl Harness {
    /// 发布事件到总线（bus 已被 take 时 panic——测试顺序错误）。
    fn publish(&self, evt: SessionEvent) {
        self.bus
            .as_ref()
            .expect("bus 应存活（退出测试须先 close_bus）")
            .publish(evt)
            .expect("publish 不应失败");
    }

    /// 关闭总线（全部 sender drop）→ collector 应收
    /// [`tokio::sync::broadcast::error::RecvError::Closed`] 干净退出。
    fn close_bus(&mut self) {
        self.bus = None;
    }
}

/// 搭建：bus → collector（同步订阅）→ bind → serve（接线共享 store）→
/// 连接 + 预热握手（Windows 命名管道竞态防护）。
async fn setup(per_pane_cap: u64, global_cap: u64) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t2r-audit-{nonce}.jsonl"));

    let bus = EventBus::new(16);
    let store = Arc::new(Mutex::new(ScrollbackStore::new(per_pane_cap, global_cap)));
    let collector = spawn_collector(bus.clone(), Arc::clone(&store), None);

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let scrollback =
        Arc::new(SharedScrollbackStore::new(Arc::clone(&store))) as Arc<dyn ScrollbackSource>;
    let server_handle = server
        .serve(
            Box::new(MockBackend {
                panes: vec!["pane-1".into()],
            }),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                // T5：注入门单一来源（ToolPolicy）。
                tool_policy: protocol::ipc::ToolPolicy::new(false),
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
        bus: Some(bus),
        store,
        audit_path,
        socket_path,
        _server: server_handle,
        collector,
        _temp: TempFiles(temp),
    }
}

// ---------------------------------------------------------------------------
// 断言辅助
// ---------------------------------------------------------------------------

/// 轮询等待 collector 摄入完成（`bytes + evicted >= expected` = 全量
/// accounted；淘汰下 retained 可小于 expected）。pane 尚未入 stats
/// （collector 未及首摄入）→ 视为 0 继续等待。有界等待（5 s）。
async fn wait_ingested(store: &Mutex<ScrollbackStore>, pane: &str, expected: u64) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (bytes, evicted) = {
            let stats = store.lock().unwrap().stats();
            let p = stats.panes.iter().find(|p| p.pane == pane);
            p.map(|p| (p.bytes, p.evicted_bytes)).unwrap_or((0, 0))
        };
        if bytes + evicted >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 collector 摄入超时：pane={pane} expected={expected} bytes={bytes} evicted={evicted}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// IPC 读取并解包 Scrollback 响应。
async fn read_scrollback(h: &Harness, pane: &str, range: Option<u64>) -> (Vec<String>, bool) {
    match h
        .ipc
        .request(IpcRequest::ReadScrollback {
            pane: pane.to_owned(),
            range,
        })
        .await
        .expect("读取应成功")
    {
        IpcResponse::Scrollback { lines, truncated } => (lines, truncated),
        other => panic!("expected Scrollback, got {other:?}"),
    }
}

fn output(pane: &str, bytes: &[u8]) -> SessionEvent {
    SessionEvent::Output {
        pane: pane.to_owned(),
        bytes: bytes.to_vec(),
    }
}

// ---------------------------------------------------------------------------
// 全链路：bus → collector → store → IPC 真实读取
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bus_output_flows_to_ipc_real_read() {
    let h = setup(8 * 1024 * 1024, 64 * 1024 * 1024).await;
    h.publish(output("pane-1", b"hello\nworld\n"));
    wait_ingested(&h.store, "pane-1", 12).await;

    let (lines, truncated) = read_scrollback(&h, "pane-1", None).await;
    assert_eq!(
        lines,
        vec!["hello".to_owned(), "world".to_owned()],
        "IPC 读取应返回 bus 摄入的真实行（R17 关闭）"
    );
    assert!(!truncated);

    // 只读臂审计约定维持：恰一条 ToolCall。
    let text = std::fs::read_to_string(&h.audit_path).unwrap_or_default();
    let calls = text
        .lines()
        .filter(|l| l.contains("\"tool_call\"") && l.contains("terminal.read_scrollback"))
        .count();
    assert_eq!(calls, 1, "read_scrollback 应恰写一条 tool_call 审计");
}

#[tokio::test]
async fn per_pane_eviction_marks_truncated_via_ipc() {
    // per-pane 帽 64：摄入 100 字节 → 淘汰 36 → 读取 = 尾部 64 字节 +
    // truncated=true（淘汰诚实）。
    let h = setup(64, 4096).await;
    h.publish(output("pane-1", &[b'x'; 100]));
    wait_ingested(&h.store, "pane-1", 100).await;

    let (lines, truncated) = read_scrollback(&h, "pane-1", None).await;
    assert!(truncated, "有淘汰 → truncated=true");
    assert_eq!(lines, vec!["x".repeat(64)], "保留尾部（最新字节）");
}

#[tokio::test]
async fn global_cap_lru_eviction_via_bus() {
    // per-pane 帽充足（1000），全局帽 50：a 30 字节（旧）、b 30 字节（新，
    // 10 ms 错开）→ 总量 60 → LRU（a）弹出 10 → a=20（truncated）、b=30
    // （不 truncated——pane 级判定：b 的字节未被淘汰）。
    let h = setup(1000, 50).await;
    h.publish(output("a", &[b'a'; 30]));
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    h.publish(output("b", &[b'b'; 30]));
    wait_ingested(&h.store, "a", 30).await;
    wait_ingested(&h.store, "b", 30).await;

    let (lines_a, trunc_a) = read_scrollback(&h, "a", None).await;
    let (lines_b, trunc_b) = read_scrollback(&h, "b", None).await;
    assert!(trunc_a, "LRU pane（最旧 last_ingest）被淘汰 → truncated");
    assert!(!trunc_b, "未淘汰 pane → 不 truncated");
    assert_eq!(lines_a, vec!["a".repeat(20)]);
    assert_eq!(lines_b, vec!["b".repeat(30)]);
}

// ---------------------------------------------------------------------------
// 错误面：未知 pane / 畸形 range（R7 不崩）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_pane_returns_error() {
    let h = setup(1024, 4096).await;
    let err = h
        .ipc
        .request(IpcRequest::ReadScrollback {
            pane: "ghost".to_owned(),
            range: None,
        })
        .await
        .expect_err("未知 pane 应返回错误");
    match err {
        IpcError::Remote(msg) => assert!(msg.contains("unknown pane"), "消息：{msg}"),
        other => panic!("expected Remote error, got {other:?}"),
    }
}

#[tokio::test]
async fn zero_range_returns_error_and_server_keeps_serving() {
    let h = setup(1024, 4096).await;
    let err = h
        .ipc
        .request(IpcRequest::ReadScrollback {
            pane: "pane-1".to_owned(),
            range: Some(0),
        })
        .await
        .expect_err("range=0 应被拒绝");
    match err {
        IpcError::Remote(msg) => assert!(msg.contains("range"), "消息应说明 range：{msg}"),
        other => panic!("expected Remote error, got {other:?}"),
    }
    // 服务器继续服务（R7）。
    match h.ipc.request(IpcRequest::ListSessions).await.expect("list") {
        IpcResponse::Panes { panes } => assert_eq!(panes, vec!["pane-1".to_string()]),
        other => panic!("expected Panes, got {other:?}"),
    }
}

#[tokio::test]
async fn huge_legal_range_returns_all_and_truncates() {
    // u64::MAX = 合法超大 range：全部可用行 + truncated=true（range 超出
    // 可用）——不崩、不溢出 panic。
    let h = setup(1024, 4096).await;
    h.publish(output("pane-1", b"l1\nl2\n"));
    wait_ingested(&h.store, "pane-1", 6).await;
    let (lines, truncated) = read_scrollback(&h, "pane-1", Some(u64::MAX)).await;
    assert_eq!(lines, vec!["l1".to_owned(), "l2".to_owned()]);
    assert!(truncated);
}

/// 原始字节级 IPC 客户端（绕过 IpcClient 序列化——发送超出 u64 的 range
/// 数字；与 daemon_ipc.rs 同模式）。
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
async fn oversized_range_json_number_errors_without_crash() {
    // range 数字超出 u64（26 位）→ serde 溢出错误 → "malformed request
    // line" 错误响应；服务器继续服务（R7：畸形输入不崩、不断连）。
    let h = setup(1024, 4096).await;
    let mut raw = RawConn::connect(&h.socket_path).await.expect("raw connect");
    raw.write_line(
        "{\"type\":\"read_scrollback\",\"pane\":\"pane-1\",\"range\":99999999999999999999999999}\n",
    )
    .await
    .expect("write oversized range");
    let resp: serde_json::Value =
        serde_json::from_str(&raw.read_line().await.expect("read error resp"))
            .expect("error response must be JSON");
    assert_eq!(resp["type"], serde_json::json!("error"));
    assert!(
        resp["message"]
            .as_str()
            .is_some_and(|m| m.contains("malformed")),
        "超 u64 range 应以 malformed 错误表达：{resp}"
    );
    // 同一连接继续服务。
    raw.write_line("{\"type\":\"list_sessions\"}\n")
        .await
        .expect("write valid");
    let resp: serde_json::Value = serde_json::from_str(&raw.read_line().await.expect("read resp"))
        .expect("response must be JSON");
    assert_eq!(resp["type"], serde_json::json!("panes"));
}

// ---------------------------------------------------------------------------
// collector 退出语义（controller 红线：无悬挂、无 panic）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn collector_exits_cleanly_when_bus_closes() {
    let mut h = setup(1024, 4096).await;
    // 先摄入一条（collector 活跃路径走通）。
    h.publish(output("pane-1", b"bye\n"));
    wait_ingested(&h.store, "pane-1", 4).await;
    // 关闭总线（全部 sender drop）→ collector 收到 Closed → 干净退出。
    h.close_bus();
    match tokio::time::timeout(std::time::Duration::from_secs(5), &mut h.collector).await {
        Ok(join) => join.expect("collector 任务不应 panic"),
        Err(_) => panic!("bus 关闭后 collector 未退出（悬挂）"),
    }
}
