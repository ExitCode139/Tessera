//! T5 上下文臂 IPC 集成测试（Step 1 RED → Step 4 GREEN）。
//!
//! 全栈进程内：真实 [`IpcServer`]（mock 后端 + 真实审计文件 + **mock
//! [`ContextSource`]**）+ 直接 [`IpcClient`] 请求。
//!
//! 钉扎内容（brief Step 3/4 + R15 fail-closed + D15 审计注记）：
//! - `ContextAssemble { layer }` → [`IpcResponse::ContextAssembled`]（静态/
//!   动态层同臂——layer 判别）；
//! - `ContextArchive` → [`IpcResponse::ContextArchived`]（ArchiveRef 透传）；
//! - `ContextRestore { path }` → [`IpcResponse::ContextRestored`]（计数 +
//!   blocks/joints + 行预算 truncated）；
//! - **源未配置 → 结构化错误 + 仍写审计**（fail-closed P4：含错误路径）；
//! - 源 Err → 结构化错误 + 审计；
//! - **budget-exceeded 审计注记**（D15）：truncated 切片 → v2 ToolCall
//!   `budget_exceeded=true`；非截断 → 字段缺席（additive——旧记录兼容）；
//! - Hello 加法字段 `tool_groups`（ToolPolicy 经握手传达——MCP 侧门控依据；
//!   协议版本保持 2，R22）；
//! - 畸形/未知请求变体 → 错误容忍保持（R7——既有行为守卫）。
//!
//! hermetic：per-nonce 专属子目录 socket（EPERM 红线）+ 临时审计文件 +
//! Drop 清理（与 mcp_tools.rs 同模式）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{
    ArchiveRefDto, AssembledSliceDto, CommandBlockDto, ContextLayerDto, ContextSource,
    IPC_PROTOCOL_VERSION, IpcClient, IpcError, IpcRequest, IpcResponse, IpcServer,
    RestoredContextDto, ServeOptions, ToolGroup, ToolPolicy,
};
use serde_json::Value;
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端 + mock 上下文源
// ---------------------------------------------------------------------------

struct MockBackend;

impl SessionBackend for MockBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        Box::pin(async move { vec!["pane-1".to_owned()] })
    }
    fn send_input(
        &self,
        _pane: &PaneId,
        _text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move { Ok(()) })
    }
}

/// mock 上下文源：可配置截断标记（budget 注记钉扎）+ 可选错误注入。
struct MockContext {
    truncated: bool,
    fail: Option<String>,
}

impl ContextSource for MockContext {
    fn assemble(&self, layer: ContextLayerDto) -> Result<AssembledSliceDto, String> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        Ok(AssembledSliceDto {
            text: format!("mock slice layer={layer:?}"),
            tokens_estimate: 12,
            truncated: self.truncated,
            warnings: Vec::new(),
        })
    }
    fn archive(&self) -> Result<ArchiveRefDto, String> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        Ok(ArchiveRefDto {
            path: "/tmp/mock-archive/context.jsonl".to_owned(),
            sha256: "ab".repeat(32),
            block_count: 3,
            event_count: 1,
        })
    }
    fn restore(&self, path: &str) -> Result<RestoredContextDto, String> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        if path.is_empty() {
            return Err("empty path".to_owned());
        }
        Ok(RestoredContextDto {
            blocks: vec![CommandBlockDto {
                pane: "pane-1".to_owned(),
                command: "cargo build".to_owned(),
                cwd: None,
                exit_code: Some(0),
                output: String::new(),
                duration_ms: None,
                timestamp: None,
                structured: true,
            }],
            joints: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// 临时资源 + harness（mcp_tools.rs 同模式）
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
            .join(format!("tessera-t5c-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t5c-{nonce}"))
    }
}

struct Harness {
    ipc: IpcClient,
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

async fn setup(policy: ToolPolicy, context: Option<Arc<dyn ContextSource>>) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t5c-audit-{nonce}.jsonl"));

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
        .serve(
            Box::new(MockBackend),
            AuditChainLog::open_file(&audit_path).expect("open audit chain"),
            ServeOptions {
                tool_policy: policy,
                agent: TEST_AGENT.to_owned(),
                scrollback: None,
                index: None,
                joint: None,
                agents: None,
                context,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Harness {
        ipc,
        audit_path,
        socket_path,
        _server: server_handle,
        _temp: TempFiles(temp),
    }
}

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
// ContextAssemble / ContextArchive / ContextRestore 臂
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_assemble_serves_both_layers_through_one_arm() {
    let h = setup(
        ToolPolicy::new(false),
        Some(Arc::new(MockContext {
            truncated: false,
            fail: None,
        })),
    )
    .await;

    // 静态层。
    let resp = h
        .ipc
        .request(IpcRequest::ContextAssemble {
            layer: ContextLayerDto::Static,
        })
        .await
        .expect("ContextAssemble static");
    match resp {
        IpcResponse::ContextAssembled { slice } => {
            assert!(slice.text.contains("layer=Static"), "{}", slice.text);
            assert!(!slice.truncated);
            assert_eq!(slice.tokens_estimate, 12);
        }
        other => panic!("应为 ContextAssembled：{other:?}"),
    }

    // 动态层（同臂——layer 判别）。
    let resp = h
        .ipc
        .request(IpcRequest::ContextAssemble {
            layer: ContextLayerDto::Dynamic,
        })
        .await
        .expect("ContextAssemble dynamic");
    match resp {
        IpcResponse::ContextAssembled { slice } => {
            assert!(slice.text.contains("layer=Dynamic"), "{}", slice.text);
        }
        other => panic!("应为 ContextAssembled：{other:?}"),
    }

    // 审计：每次调用恰一条 tool_call（tool=context.assemble）。
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 2, "两次 assemble 各写一条审计：{lines:?}");
    for e in &entries {
        assert_eq!(
            e["payload"]["tool_call"]["tool"],
            json_str("context.assemble")
        );
    }
}

fn json_str(s: &str) -> Value {
    Value::String(s.to_owned())
}

#[tokio::test]
async fn context_archive_and_restore_arms() {
    let h = setup(
        ToolPolicy::new(false),
        Some(Arc::new(MockContext {
            truncated: false,
            fail: None,
        })),
    )
    .await;

    let resp = h
        .ipc
        .request(IpcRequest::ContextArchive)
        .await
        .expect("archive");
    match resp {
        IpcResponse::ContextArchived { archive } => {
            assert_eq!(archive.block_count, 3);
            assert_eq!(archive.event_count, 1);
            assert_eq!(archive.sha256.len(), 64);
            assert!(!archive.path.is_empty());
        }
        other => panic!("应为 ContextArchived：{other:?}"),
    }

    let resp = h
        .ipc
        .request(IpcRequest::ContextRestore {
            path: "/tmp/mock-archive".to_owned(),
        })
        .await
        .expect("restore");
    match resp {
        IpcResponse::ContextRestored {
            block_count,
            event_count,
            blocks,
            joints,
            truncated,
        } => {
            assert_eq!(block_count, 1);
            assert_eq!(event_count, 0);
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].command, "cargo build");
            assert!(joints.is_empty());
            assert!(!truncated);
        }
        other => panic!("应为 ContextRestored：{other:?}"),
    }

    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0]["payload"]["tool_call"]["tool"],
        json_str("context.archive")
    );
    assert_eq!(
        entries[1]["payload"]["tool_call"]["tool"],
        json_str("context.restore")
    );
}

// ---------------------------------------------------------------------------
// fail-closed：源未配置 / 源 Err → 错误 + 审计（R15 P4）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_arms_fail_closed_when_source_unconfigured() {
    // 无 context 源（None）——三臂均：结构化错误 + 审计记录（含错误路径）。
    let h = setup(ToolPolicy::new(false), None).await;

    // daemon 的 IpcResponse::Error 经客户端映射为 IpcError::Remote。
    let err = h
        .ipc
        .request(IpcRequest::ContextAssemble {
            layer: ContextLayerDto::Static,
        })
        .await
        .expect_err("未配置源应报错");
    match err {
        IpcError::Remote(msg) => assert!(
            msg.contains("context") || msg.contains("workspace"),
            "错误应说明上下文源缺席：{msg}"
        ),
        other => panic!("应为 Remote 错误：{other:?}"),
    }

    let err = h
        .ipc
        .request(IpcRequest::ContextArchive)
        .await
        .expect_err("archive");
    assert!(matches!(err, IpcError::Remote(_)));
    let err = h
        .ipc
        .request(IpcRequest::ContextRestore {
            path: "/x".to_owned(),
        })
        .await
        .expect_err("restore");
    assert!(matches!(err, IpcError::Remote(_)));

    // 审计：三臂各恰一条（错误路径也审计——P4）。
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 3, "错误路径亦审计：{lines:?}");
}

#[tokio::test]
async fn context_arms_error_when_source_fails() {
    let h = setup(
        ToolPolicy::new(false),
        Some(Arc::new(MockContext {
            truncated: false,
            fail: Some("disk on fire".to_owned()),
        })),
    )
    .await;

    let err = h
        .ipc
        .request(IpcRequest::ContextArchive)
        .await
        .expect_err("源 Err 应透传");
    match err {
        IpcError::Remote(msg) => assert!(msg.contains("disk on fire"), "{msg}"),
        other => panic!("应为 Remote 错误：{other:?}"),
    }
    // 审计仍写（错误路径）。
    let lines = audit_lines(&h.audit_path);
    assert_eq!(tool_call_entries(&lines).len(), 1);
}

// ---------------------------------------------------------------------------
// D15：budget-exceeded 审计注记（additive 字段）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn budget_exceeded_annotation_in_audit() {
    // truncated 切片 → 注记 true。
    let h = setup(
        ToolPolicy::new(false),
        Some(Arc::new(MockContext {
            truncated: true,
            fail: None,
        })),
    )
    .await;
    h.ipc
        .request(IpcRequest::ContextAssemble {
            layer: ContextLayerDto::Static,
        })
        .await
        .expect("assemble");
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]["payload"]["tool_call"]["budget_exceeded"],
        Value::Bool(true),
        "truncated 调用必须注记 budget_exceeded=true"
    );
}

#[tokio::test]
async fn no_annotation_when_within_budget() {
    // 非截断 → 注记字段缺席（skip_serializing_if——旧记录线等价）。
    let h = setup(
        ToolPolicy::new(false),
        Some(Arc::new(MockContext {
            truncated: false,
            fail: None,
        })),
    )
    .await;
    h.ipc
        .request(IpcRequest::ContextAssemble {
            layer: ContextLayerDto::Dynamic,
        })
        .await
        .expect("assemble");
    let lines = audit_lines(&h.audit_path);
    let entries = tool_call_entries(&lines);
    assert_eq!(entries.len(), 1);
    assert!(
        entries[0]["payload"]["tool_call"]
            .get("budget_exceeded")
            .is_none(),
        "非截断调用不应携带注记字段：{}",
        entries[0]
    );
}

// ---------------------------------------------------------------------------
// Hello 加法字段 tool_groups（R22：版本保持 2）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hello_conveys_tool_policy_groups_and_version_stays_2() {
    let policy = ToolPolicy::new(false).with_group(ToolGroup::Index);
    let h = setup(policy, None).await;

    let hello = h.ipc.hello().await.expect("hello");
    assert_eq!(hello.version, IPC_PROTOCOL_VERSION);
    assert_eq!(IPC_PROTOCOL_VERSION, 2, "R22：协议版本保持 2");
    assert!(!hello.allow_injection);
    assert_eq!(
        hello.tool_groups,
        vec![ToolGroup::Index],
        "Hello 应传达 opt-in 工具组（Core 隐含不传达）"
    );
}

#[tokio::test]
async fn hello_default_policy_has_no_opt_in_groups() {
    let h = setup(ToolPolicy::new(true), None).await;
    let hello = h.ipc.hello().await.expect("hello");
    assert!(hello.allow_injection);
    assert!(
        hello.tool_groups.is_empty(),
        "默认策略无 opt-in 组：{:?}",
        hello.tool_groups
    );
}

// ---------------------------------------------------------------------------
// R7：畸形输入容忍保持（新臂不破坏既有语义）
// ---------------------------------------------------------------------------

/// Windows：命名管道客户端 + `ERROR_PIPE_BUSY`(231) 退避重试。
///
/// daemon accept 循环在 `connect()` 返回后才构造下一实例（ipc.rs 惯例），
/// 存在微小竞态窗口：客户端此刻 open → 全部既有实例忙碌 → BUSY。退避重试
/// 直至下一实例就绪（与 mcp_tools.rs RawConn 同红线，但显式重试消除 flake）。
#[cfg(windows)]
async fn open_pipe_with_retry(
    path: &std::path::Path,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let mut attempt = 0u32;
    loop {
        match ClientOptions::new().open(path) {
            Ok(pipe) => return Ok(pipe),
            Err(e) if e.raw_os_error() == Some(231) && attempt < 100 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[tokio::test]
async fn malformed_request_line_still_served() {
    let h = setup(ToolPolicy::new(false), None).await;
    // 直接写畸形行（绕过 IpcClient 类型安全）→ 错误响应 + 连接存活。
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(&h.socket_path)
        .await
        .expect("connect unix");
    #[cfg(windows)]
    let mut stream = open_pipe_with_retry(&h.socket_path)
        .await
        .expect("open pipe");
    stream
        .write_all(b"{not json\n")
        .await
        .expect("write malformed");
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await.expect("read error resp");
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(
        text.contains("malformed") || text.contains("Error"),
        "{text}"
    );
    // 连接存活：后续合法请求仍服务。
    let resp = h
        .ipc
        .request(IpcRequest::ListSessions)
        .await
        .expect("后续请求仍服务");
    assert!(matches!(resp, IpcResponse::Panes { .. }));
}
