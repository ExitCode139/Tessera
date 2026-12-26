//! [`AcpClient`]：ACP v1 客户端（包装官方 SDK；T4A）。
//!
//! 映射设计（详见 task-4A-report.md「SDK API 映射」节）：
//! - SDK `connect_with` 是 run-to-completion 模型；本库把它放进一个驱动任务：
//!   闭包只交出连接句柄（`ConnectionTo<Agent>` clone）并驻留至入站 EOF，
//!   brief 的 pull 式 API（`updates()`/`agent_requests()`）由 builder 类型化
//!   handler → `tokio::mpsc` channel 实现。
//! - `initialize` 由调用方经交出的连接句柄发送（brief API 顺序：initialize →
//!   new_session → prompt）；未经 initialize 的 new_session/prompt → 协议错误。
//! - 进程树 kill 归本库（Review Focus #1）：unix `process_group(0)` +
//!   `killpg` SIGTERM→宽限→SIGKILL；Windows `taskkill /pid <child> /T /F`。
//!   `Drop` 兜底同样 kill 树（防孤儿；Windows 阻塞 taskkill，unix 发信号不
//!   reap——zombie 由父进程退出回收）。

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use agent_client_protocol::v1::{self as v1api, ConnectionTo, schema};
use agent_client_protocol::{Agent, ByteStreams, Client, UntypedMessage};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::error::AcpError;
use crate::types::{
    AgentRequest, ClientCapabilities, ContentBlock, InitializeResult, McpServerStdioSpec,
    PROTOCOL_VERSION, PromptResponse, RequestId, ServerNotification, SessionId,
};

/// shutdown 宽限期：SIGTERM 后等待子进程退出的最长时间，超时 → SIGKILL。
/// 对齐 SDK `AcpAgent` 的 SIGTERM→SIGKILL 窗口（2s）。仅 unix 路径使用。
#[cfg(unix)]
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// updates/requests channel 容量（brief 签名 = 有界 `mpsc::Receiver`）。
/// 消费方停滞时 handler 的 send 形成背压（dispatch 循环暂停）——容量取
/// 流式块积压的合理上界；T4B 消费循环应常驻。
const CHANNEL_CAPACITY: usize = 1024;

/// 入站请求应答句柄（`UntypedMessage::Response = serde_json::Value`）。
type ValueResponder = v1api::Responder<Value>;

/// ACP v1 客户端：子进程 + SDK 连接 + 入站 channel。
pub struct AcpClient {
    child: tokio::process::Child,
    pid: u32,
    /// spawn 时声明的能力（initialize 时映射到 schema ClientCapabilities）。
    caps: ClientCapabilities,
    /// SDK 连接句柄（initialize 时经 oneshot 取得并缓存）。
    conn: Option<ConnectionTo<Agent>>,
    conn_rx: Option<oneshot::Receiver<ConnectionTo<Agent>>>,
    updates_rx: Option<mpsc::Receiver<ServerNotification>>,
    requests_rx: Option<mpsc::Receiver<AgentRequest>>,
    /// 暂存的入站请求 responder（permission 等延迟应答；key = JSON-RPC id）。
    responders: Arc<Mutex<HashMap<RequestId, ValueResponder>>>,
    /// pi-acp startup-info 待过滤表（session/new `_meta.piAcp.startupInfo`）。
    startup_infos: Arc<Mutex<HashMap<SessionId, String>>>,
    driver: tokio::task::JoinHandle<()>,
    initialized: bool,
    reaped: bool,
}

/// 拥有型 prompt 请求 future（T4B）：`'static + Send`——宿主常驻任务
/// （`tokio::spawn`）可跨 `select!` 分支持有并驱动。[`AcpClient::prompt`]
/// 的 async fn future 借用 `&self`（非 `'static`），无法 box 为常驻任务
/// 状态；[`AcpClient::prompt_owned`] 内部克隆 SDK `ConnectionTo` 句柄，
/// 返回 future 不借用任何引用。
pub type PromptFuture = Pin<Box<dyn Future<Output = Result<PromptResponse, AcpError>> + Send>>;

impl AcpClient {
    /// spawn agent 子进程并建立 ACP 连接（不发送 initialize——见 [`Self::initialize`]）。
    ///
    /// fs_read 不限制 scope（T4A 兼容默认）——生产宿主应使用
    /// [`Self::spawn_with_fs_read_root`] 并传入 agent cwd。
    ///
    /// # Errors
    ///
    /// spawn 失败 → [`AcpError::Io`]；取管道失败 → [`AcpError::Protocol`]。
    pub async fn spawn(
        command: &str,
        args: &[&str],
        cwd: Option<&Path>,
        caps: ClientCapabilities,
    ) -> Result<AcpClient, AcpError> {
        Self::spawn_with_fs_read_root(command, args, cwd, caps, None).await
    }

    /// spawn + `fs_read_root` scope 强制（fix round Important 2）。
    ///
    /// `fs_read_root = Some(root)` 时，`fs/read_text_file` 请求路径经
    /// canonicalize + 前缀检查（组件级——无字符串前缀误配；符号链接解析后
    /// 判定——指向 root 外的链接被拒）；越界 → **错误应答、不读盘**
    /// （marker 内容未离箱），观测副本 [`AgentRequest::FsRead`] 第三字段
    /// 携带拒绝原因（宿主审计诚实记录 allow/deny）。`None` = 不限制
    /// （T4A 兼容；[`Self::spawn`] 委托此形态）。
    ///
    /// # Errors
    ///
    /// spawn 失败 → [`AcpError::Io`]；取管道失败 → [`AcpError::Protocol`]。
    pub async fn spawn_with_fs_read_root(
        command: &str,
        args: &[&str],
        cwd: Option<&Path>,
        caps: ClientCapabilities,
        fs_read_root: Option<PathBuf>,
    ) -> Result<AcpClient, AcpError> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            // stderr 不入协议通道；Phase 1 不采集（诊断需要时 T4B 再议）。
            .stderr(std::process::Stdio::null())
            // 树 kill 归本库：SDK/tokio 的 kill-on-drop 只杀直接子进程。
            .kill_on_drop(false);
        #[cfg(unix)]
        // 新进程组：shutdown 的 killpg 覆盖 agent 及其全部 descendant。
        cmd.process_group(0);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn().map_err(AcpError::Io)?;
        let pid = child
            .id()
            .ok_or_else(|| AcpError::Protocol("spawned child has no pid".into()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Protocol("child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Protocol("child stdout unavailable".into()))?;

        let (updates_tx, updates_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (requests_tx, requests_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (conn_tx, conn_rx) = oneshot::channel();
        let responders: Arc<Mutex<HashMap<RequestId, ValueResponder>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let startup_infos: Arc<Mutex<HashMap<SessionId, String>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // 入站通知 → updates channel。未知 `sessionUpdate` 判别类型容忍
        // （T0 handoff #2：绝不 panic，落 UnknownUpdate）。
        let notif_tx = updates_tx.clone();
        let notif_startup = startup_infos.clone();
        // 入站请求 → agent_requests channel；fs 自动履约；permission 暂存
        // responder；terminal/other 转发后 -32601。
        let req_requests = requests_tx.clone();
        let req_responders = Arc::clone(&responders);
        // Minor 1：fs handler 必须按通告能力门控（caps 为 Copy，handler 捕获）。
        let req_caps = caps;
        // fix round Important 2：fs_read_root scope 门（Some = 强制；handler
        // 捕获——Option<PathBuf> 经 as_deref 只读访问，Fn 兼容）。
        let req_fs_read_root = fs_read_root;

        let builder = Client
            .v1()
            .on_receive_notification(
                move |notif: UntypedMessage, _cx| {
                    let notif_tx = notif_tx.clone();
                    let notif_startup = notif_startup.clone();
                    async move {
                        if notif.method == "session/update" {
                            match serde_json::from_value::<schema::SessionNotification>(
                                notif.params.clone(),
                            ) {
                                Ok(n) => {
                                    // T0 handoff #1：pi-acp 启动信息首块过滤——
                                    // 文本与 session/new `_meta.piAcp.startupInfo`
                                    // 逐字相等的块不投递（spike §2 钉扎：逐字相等）。
                                    if let schema::SessionUpdate::AgentMessageChunk(
                                        schema::ContentChunk {
                                            content: schema::ContentBlock::Text(text),
                                            ..
                                        },
                                    ) = &n.update
                                    {
                                        let mut infos =
                                            notif_startup.lock().unwrap_or_else(|e| e.into_inner());
                                        if infos
                                            .get(&n.session_id)
                                            .is_some_and(|info| info == &text.text)
                                        {
                                            infos.remove(&n.session_id);
                                            return Ok(());
                                        }
                                    }
                                    let _ = notif_tx.send(ServerNotification::Update(n)).await;
                                }
                                Err(_) => {
                                    let _ = notif_tx
                                        .send(ServerNotification::UnknownUpdate(notif.params))
                                        .await;
                                }
                            }
                        } else {
                            let _ = notif_tx
                                .send(ServerNotification::Other(
                                    notif.method.clone(),
                                    notif.params,
                                ))
                                .await;
                        }
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                move |req: UntypedMessage, responder: ValueResponder, _cx| {
                    let requests_tx = req_requests.clone();
                    let responders = req_responders.clone();
                    // per-call clone（fix round Important 2）：async move 块
                    // 捕获副本——外闭包保持 FnMut/Fn（否则 AsyncFnOnce）。
                    let req_fs_read_root = req_fs_read_root.clone();
                    async move {
                        let id = responder.id().clone();
                        let raw_params = req.params.clone();
                        match req.method.as_str() {
                            // Minor 1：能力未通告 → -32601（不读盘）；转发观测
                            // （越权请求审计）。fs/write 同构。
                            "fs/read_text_file" if !req_caps.fs_read => {
                                let _ = requests_tx
                                    .send(AgentRequest::Other(
                                        id.clone(),
                                        req.method.clone(),
                                        raw_params,
                                    ))
                                    .await;
                                let _ = responder.respond_with_error(
                                    agent_client_protocol::Error::method_not_found(),
                                );
                            }
                            "fs/read_text_file" => {
                                match serde_json::from_value::<schema::ReadTextFileRequest>(
                                    raw_params.clone(),
                                ) {
                                    Ok(params) => {
                                        // fix round Important 2：fs_read_root scope 门
                                        // （Some 时强制）——越界 → 诚实错误应答、
                                        // **不读盘**（marker 内容未离箱）；观测副本
                                        // 携带判定（宿主审计诚实记录 allow/deny）。
                                        let scope_denial =
                                            req_fs_read_root.as_deref().and_then(|root| {
                                                fs_read_scope_denial(root, &params.path)
                                            });
                                        let _ = requests_tx
                                            .send(AgentRequest::FsRead(
                                                id.clone(),
                                                params.clone(),
                                                scope_denial.clone(),
                                            ))
                                            .await;
                                        // 能力已通告 → 必须真实履约（否则 agent 挂起）。
                                        // Minor 2：阻塞磁盘 IO 经 spawn_blocking
                                        // （大文件不阻塞 driver worker 线程）。
                                        let result = match scope_denial {
                                            Some(reason) => {
                                                Err(agent_client_protocol::Error::invalid_params()
                                                    .data(format!(
                                                        "fs read denied by scope: {reason}"
                                                    )))
                                            }
                                            None => match tokio::task::spawn_blocking(move || {
                                                read_text_file(&params)
                                            })
                                            .await
                                            {
                                                Ok(Ok(content)) => Ok(json!({"content": content})),
                                                Ok(Err(e)) => Err(e),
                                                Err(e) => Err(
                                                    agent_client_protocol::Error::internal_error()
                                                        .data(format!("fs read task failed: {e}")),
                                                ),
                                            },
                                        };
                                        send_result_or_error(responder, result)?;
                                    }
                                    Err(e) => {
                                        let _ = requests_tx
                                            .send(AgentRequest::Other(
                                                id.clone(),
                                                req.method.clone(),
                                                raw_params,
                                            ))
                                            .await;
                                        let _ = responder.respond_with_error(
                                            agent_client_protocol::Error::invalid_params()
                                                .data(e.to_string()),
                                        );
                                    }
                                }
                            }
                            "fs/write_text_file" if !req_caps.fs_write => {
                                let _ = requests_tx
                                    .send(AgentRequest::Other(
                                        id.clone(),
                                        req.method.clone(),
                                        raw_params,
                                    ))
                                    .await;
                                let _ = responder.respond_with_error(
                                    agent_client_protocol::Error::method_not_found(),
                                );
                            }
                            // T4B hold 模式（fs_write_approval）：不自动履约——
                            // 暂存 responder + 转发 FsWrite，由宿主经审批 bridge
                            // 决议后 `respond_fs_write` 履约（写盘 + 应答）。
                            "fs/write_text_file" if req_caps.fs_write_approval => {
                                match serde_json::from_value::<schema::WriteTextFileRequest>(
                                    raw_params.clone(),
                                ) {
                                    Ok(params) => {
                                        let _ = requests_tx
                                            .send(AgentRequest::FsWrite(id.clone(), params))
                                            .await;
                                        // 暂存 responder：respond_fs_write 延迟应答
                                        // （与 permission 同机制；宿主履约后调用）。
                                        responders
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .insert(id, responder);
                                    }
                                    Err(e) => {
                                        let _ = requests_tx
                                            .send(AgentRequest::Other(
                                                id.clone(),
                                                req.method.clone(),
                                                raw_params,
                                            ))
                                            .await;
                                        let _ = responder.respond_with_error(
                                            agent_client_protocol::Error::invalid_params()
                                                .data(e.to_string()),
                                        );
                                    }
                                }
                            }
                            "fs/write_text_file" => {
                                match serde_json::from_value::<schema::WriteTextFileRequest>(
                                    raw_params.clone(),
                                ) {
                                    Ok(params) => {
                                        let _ = requests_tx
                                            .send(AgentRequest::FsWrite(id.clone(), params.clone()))
                                            .await;
                                        let result = match tokio::task::spawn_blocking(move || {
                                            write_text_file(&params)
                                        })
                                        .await
                                        {
                                            Ok(Ok(())) => Ok(json!({})),
                                            Ok(Err(e)) => Err(e),
                                            Err(e) => {
                                                Err(agent_client_protocol::Error::internal_error()
                                                    .data(format!("fs write task failed: {e}")))
                                            }
                                        };
                                        send_result_or_error(responder, result)?;
                                    }
                                    Err(e) => {
                                        let _ = requests_tx
                                            .send(AgentRequest::Other(
                                                id.clone(),
                                                req.method.clone(),
                                                raw_params,
                                            ))
                                            .await;
                                        let _ = responder.respond_with_error(
                                            agent_client_protocol::Error::invalid_params()
                                                .data(e.to_string()),
                                        );
                                    }
                                }
                            }
                            "session/request_permission" => {
                                match serde_json::from_value::<schema::RequestPermissionRequest>(
                                    raw_params,
                                ) {
                                    Ok(params) => {
                                        let _ = requests_tx
                                            .send(AgentRequest::Permission(id.clone(), params))
                                            .await;
                                        // 暂存 responder：由 respond_permission 延迟应答。
                                        responders
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .insert(id, responder);
                                    }
                                    Err(e) => {
                                        let _ = responder.respond_with_error(
                                            agent_client_protocol::Error::invalid_params()
                                                .data(e.to_string()),
                                        );
                                    }
                                }
                            }
                            method if method.starts_with("terminal/") => {
                                let _ = requests_tx
                                    .send(AgentRequest::Terminal(id.clone(), raw_params))
                                    .await;
                                let _ = responder.respond_with_error(
                                    agent_client_protocol::Error::method_not_found(),
                                );
                            }
                            method => {
                                let _ = requests_tx
                                    .send(AgentRequest::Other(
                                        id.clone(),
                                        method.to_string(),
                                        raw_params,
                                    ))
                                    .await;
                                let _ = responder.respond_with_error(
                                    agent_client_protocol::Error::method_not_found(),
                                );
                            }
                        }
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_request!(),
            );

        // SDK 传输：NDJSON over 子进程管道（ByteStreams 自带行分帧 + 非法
        // UTF-8 替换；tokio-util compat 桥接 IO trait）。
        let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let driver = tokio::spawn(async move {
            // 连接驻留至入站 EOF（agent 退出 / shutdown kill）。闭包交出的
            // cx clone 让调用方在连接外发送请求；handler 持有的 tx clone 随
            // 驱动任务结束 drop → updates/requests receiver 关闭。
            let _ = builder
                .connect_with(transport, async |cx: ConnectionTo<Agent>| {
                    if conn_tx.send(cx.clone()).is_err() {
                        return Ok(());
                    }
                    cx.incoming_closed().await;
                    Ok(())
                })
                .await;
        });

        Ok(Self {
            child,
            pid,
            caps,
            conn: None,
            conn_rx: Some(conn_rx),
            updates_rx: Some(updates_rx),
            requests_rx: Some(requests_rx),
            responders,
            startup_infos,
            driver,
            initialized: false,
            reaped: false,
        })
    }

    /// 版本协商：发送 `initialize`（[`PROTOCOL_VERSION`]），校验 agent 选定版本。
    ///
    /// agent 以 `-32022` 拒绝 → [`AcpError::Version`](-32022)（brief 钉扎）。
    /// agent 选定其他版本：v1-only SDK 在响应送达前即以 -32022 之外的版本闸
    /// 拒绝（→ [`AcpError::Agent`]）；本方法的 `Version(选定版本)` 检查为
    /// v2 opt-in 构建下的防御路径（见 [`AcpError`] 模块文档）。
    ///
    /// # 超时契约（T4B 继承项）
    ///
    /// 无内部超时：agent「保持连接但不回应」会使调用方永久挂起（断连/退出
    /// → [`AcpError::Protocol`] 已覆盖；静默不覆盖）。host 须以
    /// `tokio::time::timeout` 包裹本调用。超时即 drop `block_task` future：
    /// SDK 自动向 agent 发 `$/cancel_request`（`SentRequestCancellation`
    /// drop，`cancel_on_drop` 默认 true），迟到响应按每请求唯一 UUID id
    /// 匹配、不会误路由到新请求（SDK `jsonrpc.rs`：`block_task` 文档 +
    /// `SentRequest::drop` 语义；详见 task-4A-report.md Fix round
    /// Important 2）。
    ///
    /// # Errors
    ///
    /// 连接/传输失败 → [`AcpError::Protocol`]/[`AcpError::Agent`]；版本不符 →
    /// [`AcpError::Version`]。
    pub async fn initialize(&mut self) -> Result<InitializeResult, AcpError> {
        let cx = self.connection().await?;
        let mut client_caps = schema::ClientCapabilities::default();
        client_caps.fs.read_text_file = self.caps.fs_read;
        client_caps.fs.write_text_file = self.caps.fs_write;
        client_caps.terminal = self.caps.terminal;
        let request =
            schema::InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1)
                .client_capabilities(client_caps)
                .client_info(schema::Implementation::new(
                    "tessera-acp",
                    env!("CARGO_PKG_VERSION"),
                ));
        let response = cx
            .send_request(request)
            .block_task()
            .await
            .map_err(AcpError::from_sdk)?;
        let version = response.protocol_version.as_u16() as i64;
        if version != PROTOCOL_VERSION {
            // 协议：client SHOULD disconnect——连接随 shutdown/Drop 终止。
            return Err(AcpError::Version(version));
        }
        self.initialized = true;
        Ok(InitializeResult {
            protocol_version: version,
            agent_name: response.agent_info.as_ref().map(|info| info.name.clone()),
            agent_version: response
                .agent_info
                .as_ref()
                .map(|info| info.version.clone()),
            agent_capabilities: response.agent_capabilities,
        })
    }

    /// 新建会话（`session/new`）。
    ///
    /// # 超时契约
    ///
    /// 无内部超时——host 须以 `tokio::time::timeout` 包裹（同
    /// [`Self::initialize`]；drop 后 SDK 自动 `$/cancel_request`）。
    ///
    /// # Errors
    ///
    /// 未经 [`Self::initialize`] → [`AcpError::Protocol`]；agent 错误响应 →
    /// [`AcpError::Agent`]。
    pub async fn new_session(&mut self, cwd: &Path) -> Result<SessionId, AcpError> {
        // T8：委托 `new_session_with_mcp`（空 servers → `"mcpServers":[]`，
        // 与 SDK `NewSessionRequest::new` 默认线形态完全一致——reuse ladder
        // 第 1 级，单一实现，零 wire 变化）。
        self.new_session_with_mcp(cwd, &[]).await
    }

    /// 新建会话并携带 MCP servers（`session/new` `mcpServers`；T8）。
    ///
    /// T0 spike §4.2 实证通道：OpenCode 经 `session/new` `mcpServers` 接收
    /// stdio MCP server（SDK `NewSessionRequest::mcp_servers`；"All Agents
    /// MUST support this transport"）。T8 A/B treatment 臂（OpenCode）经此
    /// 投递 tessera MCP server（`tessd --socket <nonce> mcp`）。
    ///
    /// 空列表 = 与 [`Self::new_session`] 完全一致的线形态（SDK 1.26.1
    /// `mcp_servers` 无 `skip_serializing_if` → 两形态均携带 `"mcpServers":[]`）。
    ///
    /// # 超时契约
    ///
    /// 无内部超时——host 须以 `tokio::time::timeout` 包裹（同
    /// [`Self::initialize`]；drop 后 SDK 自动 `$/cancel_request`）。
    ///
    /// # Errors
    ///
    /// 未经 [`Self::initialize`] → [`AcpError::Protocol`]；agent 错误响应 →
    /// [`AcpError::Agent`]。
    pub async fn new_session_with_mcp(
        &mut self,
        cwd: &Path,
        mcp_servers: &[McpServerStdioSpec],
    ) -> Result<SessionId, AcpError> {
        self.require_initialized()?;
        // Minor 3：产品路径禁 expect——require_initialized 已保证 conn 就位，
        // 此处 ok_or_else 为不可达防御（违反契约时落 Protocol 而非 panic）。
        let cx = self
            .conn
            .as_ref()
            .ok_or_else(|| AcpError::Protocol("connection handle unavailable".into()))?
            .clone();
        let response = cx
            .send_request(
                schema::NewSessionRequest::new(cwd).mcp_servers(mcp_specs_to_schema(mcp_servers)),
            )
            .block_task()
            .await
            .map_err(AcpError::from_sdk)?;
        // T0 handoff #1：记录 pi-acp startup-info 供首块过滤。
        let startup_info = response
            .meta
            .as_ref()
            .and_then(|meta| serde_json::to_value(meta).ok())
            .and_then(|value| {
                value
                    .get("piAcp")
                    .and_then(|p| p.get("startupInfo"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        if let Some(info) = startup_info {
            self.startup_infos
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(response.session_id.clone(), info);
        }
        Ok(response.session_id)
    }

    /// 逐字比对 `session/new` 记录的 pi-acp startup-info（`_meta.piAcp.startupInfo`）。
    ///
    /// **宿主侧第二道防线（T4B e2e run 3 实证）**：lib 首块过滤（通知处理器
    /// 查本 map）与 [`Self::new_session`] 的 meta 落存存在**时序竞态**——真
    /// pi-acp 于 session/new 返回后立即发 startup chunk（pi-acp dist 钉扎
    /// `sendStartupInfoIfPending`），若 chunk 先于响应处理到达，map 为空 →
    /// 块穿透（run 2 过滤 / run 3 穿透 = 非确定）。宿主消费 updates 在
    /// `new_session` 返回**之后**（确定性）——经本方法逐字比对并抑制即闭环。
    ///
    /// **match-only 约定（fix round Minor 2）**：仅逐字 match 移除条目
    /// （单次抑制）——前置的非 match / 空块**不消耗**条目（take-on-read 会
    /// 解除防线：一个前置块即让后续 startup 块穿透）。与 lib 过滤 match-后
    /// 移除同约定；lib 已过滤的会话本方法恒 `false`（无二次抑制需求）。
    #[must_use]
    pub fn match_startup_info(&self, session: &SessionId, text: &str) -> bool {
        let mut infos = self.startup_infos.lock().unwrap_or_else(|e| e.into_inner());
        let matched = infos.get(session).is_some_and(|info| info == text);
        if matched {
            infos.remove(session);
        }
        matched
    }

    /// 发送 prompt（`session/prompt`），等待本轮 `stopReason`。
    ///
    /// **`&self`（T4B 继承项 #1，较 brief `&mut self` 的收敛变更）**：本方法
    /// 只读 `self.conn`（clone 句柄后经其 `send_request`），不改任何 client
    /// 结构字段——`&mut` 属过度保守。改 `&self` 后宿主可在 prompt pending 中
    /// 并发调用 [`Self::respond_permission`]（`&self`，同为不可变借用）：真
    /// agent 于 prompt 执行中发 `session/request_permission`，顺序驱动 = 死锁
    /// （`respond_permission_during_prompt` 钉扎）。**不变量移交宿主**：同一
    /// agent 同一时刻至多一个 in-flight prompt（宿主串行驱动；库不再以借用
    /// 强制）。
    ///
    /// # 超时契约
    ///
    /// 无内部超时——host 须以 `tokio::time::timeout` 包裹（同
    /// [`Self::initialize`]；drop 后 SDK 自动 `$/cancel_request`）。流式
    /// prompt 的耗时上界由 agent 决定，host 侧须自定预算。**T4B 继承项 #2**：
    /// prompt 不设硬超时（可取消 task + 进程死亡检测）；挂起暴露与 T8
    /// liveness-watchdog 候选记录于 task-4B-report.md。
    ///
    /// # Errors
    ///
    /// 未经 [`Self::initialize`] → [`AcpError::Protocol`]；agent 错误响应 →
    /// [`AcpError::Agent`]；断连 → [`AcpError::Protocol`]。
    pub async fn prompt(
        &self,
        session: &SessionId,
        blocks: Vec<ContentBlock>,
    ) -> Result<PromptResponse, AcpError> {
        self.require_initialized()?;
        // Minor 3：同上——不可达防御，落 Protocol 而非 panic。
        let cx = self
            .conn
            .as_ref()
            .ok_or_else(|| AcpError::Protocol("connection handle unavailable".into()))?
            .clone();
        let response = cx
            .send_request(schema::PromptRequest::new(session.clone(), blocks))
            .block_task()
            .await
            .map_err(AcpError::from_sdk)?;
        Ok(response)
    }

    /// 发出 `session/prompt` 请求，返回**拥有型** future（T4B；语义与
    /// [`Self::prompt`] 完全一致——同一 `require_initialized` 守卫、同一请求
    /// 线格式；差异仅在 future 的所有权形态，见 [`PromptFuture`]）。
    ///
    /// 响应错误 / 断连在 future 被 await 时浮现（[`AcpError::Agent`] /
    /// [`AcpError::Protocol`]）；future 被 drop（agent 死亡 / 任务拆除）→
    /// SDK 发 `$/cancel_request`（与 `prompt` 同语义）。
    ///
    /// # Errors
    ///
    /// 未经 [`Self::initialize`] → [`AcpError::Protocol`]；连接句柄不可用
    /// （不可达防御）→ [`AcpError::Protocol`]。
    pub fn prompt_owned(
        &self,
        session: &SessionId,
        blocks: Vec<ContentBlock>,
    ) -> Result<PromptFuture, AcpError> {
        self.require_initialized()?;
        let cx = self
            .conn
            .as_ref()
            .ok_or_else(|| AcpError::Protocol("connection handle unavailable".into()))?
            .clone();
        // 拥有型 session（`Arc<str>` 克隆）：async move 块捕获引用而非借用
        // 调用方——future 才能 `'static`（常驻任务跨 await 持有的前提）。
        let sid = SessionId::new(session.0.clone());
        // 拥有型 future：捕获克隆的连接句柄 + session（`'static + Send`）；
        // 错误映射在 await 时执行（与 `prompt` 同一 `AcpError::from_sdk` 路径）。
        Ok(Box::pin(async move {
            cx.send_request(schema::PromptRequest::new(sid, blocks))
                .block_task()
                .await
                .map_err(AcpError::from_sdk)
        }))
    }

    /// `session/update` 通知流（take 语义：第二次调用返回立即关闭的空接收端）。
    pub fn updates(&mut self) -> mpsc::Receiver<ServerNotification> {
        self.updates_rx.take().unwrap_or_else(closed_receiver)
    }

    /// agent → client 入站请求流（take 语义同上）。
    pub fn agent_requests(&mut self) -> mpsc::Receiver<AgentRequest> {
        self.requests_rx.take().unwrap_or_else(closed_receiver)
    }

    /// 应答 `session/request_permission`：选定 `option_id` 对应选项。
    ///
    /// 线格式（T0 spike §7.2 钉扎）：
    /// `{"outcome": {"outcome": "selected", "optionId": <option_id>}}`。
    ///
    /// **`&self`（T4B 继承项 #1）**：真 agent 于 prompt 执行中发出 permission
    /// 请求；顺序驱动（prompt await 完再应答）= 死锁。本方法只触
    /// `responders`（`Arc<Mutex<…>>`，内部可变），不改 client 结构字段 →
    /// `&self` 即可。与 `prompt(&self)` 同为不可变借用，宿主可在 prompt
    /// pending 中并发应答（`respond_permission_during_prompt` 钉扎）。
    ///
    /// # Errors
    ///
    /// 无该 id 的暂存请求 → [`AcpError::Protocol`]；应答发送失败 →
    /// [`AcpError::Agent`]/[`AcpError::Protocol`]。
    pub async fn respond_permission(
        &self,
        request_id: RequestId,
        option_id: &str,
    ) -> Result<(), AcpError> {
        let responder = self
            .responders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
        match responder {
            Some(responder) => {
                responder
                    .respond(json!({"outcome": {"outcome": "selected", "optionId": option_id}}))
                    .map_err(AcpError::from_sdk)?;
                Ok(())
            }
            None => Err(AcpError::Protocol(format!(
                "no pending permission request for id {request_id}"
            ))),
        }
    }

    /// 以 JSON-RPC 错误响应**拒绝** `session/request_permission`（T4B）。
    ///
    /// 与 [`Self::respond_permission`]（选定选项）相区分：本路径用于 daemon
    /// 策略拒绝创建审批（allow_injection 门——无选项可选定），agent 收到明确
    /// 错误（"injection disabled"）而非挂起。responder 从暂存移除（与
    /// respond_permission 同机制；`&self`，prompt pending 中可调用）。
    ///
    /// 决策记录（task-4B-report.md）：schema `RequestPermissionOutcome::Cancelled`
    /// 语义专用于 prompt 取消（`session/cancel`），故策略拒绝采用 JSON-RPC
    /// 错误响应（brief「错误响应」字面）；错误码 `INVALID_PARAMS` + 明确 message。
    ///
    /// # Errors
    ///
    /// 无该 id 的暂存请求 → [`AcpError::Protocol`]；应答发送失败 →
    /// [`AcpError::Agent`]/[`AcpError::Protocol`]。
    pub async fn reject_permission(
        &self,
        request_id: RequestId,
        message: &str,
    ) -> Result<(), AcpError> {
        let responder = self
            .responders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
        match responder {
            Some(responder) => responder
                .respond_with_error(agent_client_protocol::Error::new(
                    agent_client_protocol::ErrorCode::INVALID_PARAMS,
                    message.to_string(),
                ))
                .map_err(AcpError::from_sdk),
            None => Err(AcpError::Protocol(format!(
                "no pending permission request for id {request_id}"
            ))),
        }
    }

    /// 履约 hold 的 `fs/write_text_file`（T4B hold 模式，`fs_write_approval`）。
    ///
    /// 宿主经审批 bridge 决议后**已自行写盘**（宿主从 [`AgentRequest::FsWrite`]
    /// 持有 path/content；bridge 无内容不执行——见 protocol::bridge 文档），此
    /// 处把结果应答 agent：
    /// - `Ok(())` → `{}`（成功，与自动履约路径线格式一致）；
    /// - `Err(msg)` → JSON-RPC error（写盘失败）。
    ///
    /// `&self`（只触 `responders` 暂存表）；hold 的 responder 与 permission 同
    /// 表（RequestId 唯一，无碰撞）。
    ///
    /// # Errors
    ///
    /// 无该 id 的暂存请求（非 hold 模式 / 已应答）→ [`AcpError::Protocol`]；
    /// 应答发送失败 → [`AcpError::Agent`]/[`AcpError::Protocol`]。
    pub async fn respond_fs_write(
        &self,
        request_id: RequestId,
        write_result: Result<(), String>,
    ) -> Result<(), AcpError> {
        let responder = self
            .responders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
        match responder {
            Some(responder) => {
                let result = match write_result {
                    Ok(()) => Ok(json!({})),
                    Err(msg) => Err(agent_client_protocol::Error::internal_error().data(msg)),
                };
                send_result_or_error(responder, result).map_err(AcpError::from_sdk)
            }
            None => Err(AcpError::Protocol(format!(
                "no pending fs write request for id {request_id}"
            ))),
        }
    }

    /// 关闭：kill 整个进程树（unix SIGTERM→宽限→SIGKILL；Windows
    /// `taskkill /T /F`），回收子进程，终止驱动任务。
    ///
    /// # Errors
    ///
    /// 等待/回收失败 → [`AcpError::Io`]。
    pub async fn shutdown(mut self) -> Result<(), AcpError> {
        self.kill_tree().await?;
        self.driver.abort();
        Ok(())
    }

    /// 取得（并缓存）SDK 连接句柄。
    async fn connection(&mut self) -> Result<ConnectionTo<Agent>, AcpError> {
        if let Some(conn) = self.conn.as_ref() {
            return Ok(conn.clone());
        }
        let rx = self
            .conn_rx
            .take()
            .ok_or_else(|| AcpError::Protocol("connection handle unavailable".into()))?;
        let conn = rx
            .await
            .map_err(|_| AcpError::Protocol("connection ended before handle handoff".into()))?;
        self.conn = Some(conn.clone());
        Ok(conn)
    }

    fn require_initialized(&self) -> Result<(), AcpError> {
        if self.initialized {
            Ok(())
        } else {
            Err(AcpError::Protocol(
                "initialize must be called before new_session/prompt".into(),
            ))
        }
    }

    /// 进程树 kill（shutdown 路径：SIGTERM → 宽限 → SIGKILL / taskkill /T /F）。
    async fn kill_tree(&mut self) -> Result<(), AcpError> {
        if self.reaped {
            return Ok(());
        }
        #[cfg(unix)]
        {
            // SIGTERM 到进程组（child 为组首，descendant 同组）。
            unsafe { libc::killpg(self.pid as libc::pid_t, libc::SIGTERM) };
            let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
            match tokio::time::timeout_at(deadline, self.child.wait()).await {
                Ok(Ok(_status)) => {
                    // Review Important 1：child 宽限内退出 ≠ 组已清——忽略/
                    // 捕获 SIGTERM 的 descendant 会存活成永久孤儿（钉扎：
                    // trap_term 场景）。无条件 SIGKILL 整组清扫；空组 ESRCH
                    // 无害、幂等、无副作用。与 Drop 兜底路径同语义。
                    unsafe { libc::killpg(self.pid as libc::pid_t, libc::SIGKILL) };
                    self.reaped = true;
                    Ok(())
                }
                Ok(Err(e)) => Err(AcpError::Io(e)),
                Err(_) => {
                    // 宽限超时：SIGKILL 整组，回收。
                    unsafe { libc::killpg(self.pid as libc::pid_t, libc::SIGKILL) };
                    match self.child.wait().await {
                        Ok(_) => {
                            self.reaped = true;
                            Ok(())
                        }
                        Err(e) => Err(AcpError::Io(e)),
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            // taskkill /T /F：整树 kill（无新依赖；Review Focus #1——SDK 的
            // Windows 路径只 kill 直接子进程）。子进程已消失时 taskkill 退出
            // 非零——容忍（视为已 kill）。
            let _ = tokio::process::Command::new("taskkill")
                .args(["/pid", &self.pid.to_string(), "/T", "/F"])
                .status()
                .await?;
            match self.child.wait().await {
                Ok(_) => {
                    self.reaped = true;
                    Ok(())
                }
                Err(e) => Err(AcpError::Io(e)),
            }
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.driver.abort();
        if self.reaped {
            return;
        }
        // 兜底树 kill（调用方未 shutdown 时防孤儿）。Drop 不能 await：
        // unix 直接发 SIGKILL（不 reap——zombie 由父进程退出回收；killpg 对
        // 无存活成员的组返回 ESRCH，安全）；Windows 阻塞 taskkill。
        #[cfg(unix)]
        unsafe {
            libc::killpg(self.pid as libc::pid_t, libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("taskkill")
                .args(["/pid", &self.pid.to_string(), "/T", "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// fs_read_root scope 检查（fix round Important 2）：canonicalize + 组件级
/// 前缀（[`Path::starts_with`]——无字符串前缀误配，`C:\foo` vs `C:\foobar`
/// 判别正确）。相对路径按 root 解析（agent cwd 语义）；canonicalize 解析
/// 符号链接（指向 root 外的链接 → 拒绝）。canonicalize 失败（不存在 /
/// 不可读）→ **fail-closed 拒绝**（该读本来也会失败；scope 检查不得静默
/// 降级为不限制）。`None` = 范围内；`Some(reason)` = 越界（调用方错误应答、
/// 不读盘）。
fn fs_read_scope_denial(root: &Path, path: &Path) -> Option<String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let canonical = match std::fs::canonicalize(&joined) {
        Ok(canonical) => canonical,
        Err(e) => {
            return Some(format!(
                "path cannot be canonicalized (scope check fails closed): {e}"
            ));
        }
    };
    let canonical_root = match std::fs::canonicalize(root) {
        Ok(canonical) => canonical,
        Err(e) => {
            return Some(format!(
                "fs_read_root cannot be canonicalized (scope check fails closed): {e}"
            ));
        }
    };
    if canonical.starts_with(&canonical_root) {
        None
    } else {
        Some(format!(
            "path is outside the fs_read_root scope ({})",
            canonical_root.display()
        ))
    }
}

/// fs/read_text_file 履约：1-based `line` 起、最多 `limit` 行（`\n` 连接）。
fn read_text_file(
    params: &schema::ReadTextFileRequest,
) -> Result<String, agent_client_protocol::Error> {
    use std::io::BufRead;
    let file = std::fs::File::open(&params.path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            schema::Error::resource_not_found(Some(params.path.display().to_string())).into()
        } else {
            agent_client_protocol::Error::internal_error()
                .data(format!("cannot open {}: {e}", params.path.display()))
        }
    })?;
    let reader = std::io::BufReader::new(file);
    let start = params.line.unwrap_or(1).max(1) as usize;
    let limit = params.limit.map(|l| l as usize);
    let mut lines = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| {
            agent_client_protocol::Error::internal_error()
                .data(format!("cannot read {}: {e}", params.path.display()))
        })?;
        if index + 1 < start {
            continue;
        }
        if limit.is_some_and(|l| lines.len() >= l) {
            break;
        }
        lines.push(line);
    }
    Ok(lines.join("\n"))
}

/// fs/write_text_file 履约。
fn write_text_file(
    params: &schema::WriteTextFileRequest,
) -> Result<(), agent_client_protocol::Error> {
    std::fs::write(&params.path, &params.content).map_err(|e| {
        agent_client_protocol::Error::internal_error()
            .data(format!("cannot write {}: {e}", params.path.display()))
    })
}

/// 应答或错误（fs 自动履约路径）。
fn send_result_or_error(
    responder: ValueResponder,
    result: Result<Value, agent_client_protocol::Error>,
) -> Result<(), agent_client_protocol::Error> {
    match result {
        Ok(value) => responder.respond(value),
        Err(error) => responder.respond_with_error(error),
    }
}

fn closed_receiver<T>() -> mpsc::Receiver<T> {
    let (_tx, rx) = mpsc::channel(1);
    rx
}

/// T8：[`McpServerStdioSpec`] 列表 → schema `McpServer::Stdio` 列表（保序；
/// 线格式 = untagged `{name, command, args, env}` camelCase——单元测试
/// `mcp_wire_tests` 钉扎）。`#[non_exhaustive]` schema 类型经 builder 构造。
fn mcp_specs_to_schema(specs: &[McpServerStdioSpec]) -> Vec<schema::McpServer> {
    specs
        .iter()
        .map(|spec| {
            schema::McpServer::Stdio(
                schema::McpServerStdio::new(spec.name.clone(), spec.command.clone())
                    .args(spec.args.clone())
                    .env(spec.env.clone()),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// T8：MCP-over-ACP 线格式单元测试（逻辑层；已知向量）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod mcp_wire_tests {
    use super::*;
    use crate::types::McpServerStdioSpec;

    /// spec → schema 转换的线格式已知向量：camelCase 键、stdio untagged
    /// 形态（无 `type` 标签）、env 数组元素 `{name, value}`。
    #[test]
    fn mcp_spec_converts_to_wire_json() {
        let specs = vec![McpServerStdioSpec {
            name: "tessera".to_owned(),
            command: "tessd".to_owned(),
            args: vec!["--socket".to_owned(), "n1".to_owned(), "mcp".to_owned()],
            env: vec![schema::EnvVariable::new("TESSERA_HOME", "/tmp/x")],
        }];
        let servers = mcp_specs_to_schema(&specs);
        let request = schema::NewSessionRequest::new("/cwd").mcp_servers(servers);
        let value = serde_json::to_value(&request).expect("serialize");

        // NewSessionRequest camelCase：cwd + mcpServers。
        assert_eq!(value["cwd"], serde_json::json!("/cwd"));
        let expected = json!([
            {
                "name": "tessera",
                "command": "tessd",
                "args": ["--socket", "n1", "mcp"],
                "env": [{"name": "TESSERA_HOME", "value": "/tmp/x"}]
            }
        ]);
        assert_eq!(value["mcpServers"], expected);
    }

    /// 空列表 → `"mcpServers": []`（schema 1.26.1 `mcp_servers` 字段**无**
    /// `skip_serializing_if`——与 `additional_directories`/`config_options`
    /// 不同；源钉扎）。与 `new_session`（`NewSessionRequest::new` 默认空
    /// vec）线形态**完全一致**——委托零 wire 变化。
    #[test]
    fn empty_spec_list_wires_as_empty_array() {
        let servers = mcp_specs_to_schema(&[]);
        let request = schema::NewSessionRequest::new("/cwd").mcp_servers(servers);
        let value = serde_json::to_value(&request).expect("serialize");
        assert_eq!(
            value["mcpServers"],
            json!([]),
            "empty mcp_servers must wire as []: {value}"
        );
    }

    /// 多 server 保序（数组语义；agent 按序连接）。
    #[test]
    fn multiple_specs_keep_order() {
        let specs = vec![
            McpServerStdioSpec {
                name: "first".to_owned(),
                command: "a".to_owned(),
                args: vec![],
                env: vec![],
            },
            McpServerStdioSpec {
                name: "second".to_owned(),
                command: "b".to_owned(),
                args: vec!["x".to_owned()],
                env: vec![],
            },
        ];
        let servers = mcp_specs_to_schema(&specs);
        let request = schema::NewSessionRequest::new("/cwd").mcp_servers(servers);
        let value = serde_json::to_value(&request).expect("serialize");
        assert_eq!(value["mcpServers"][0]["name"], json!("first"));
        assert_eq!(value["mcpServers"][1]["name"], json!("second"));
    }
}
