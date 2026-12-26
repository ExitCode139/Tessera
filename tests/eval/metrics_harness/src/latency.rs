//! 指标 2：MCP 往返 P95（设计文档 §8 Phase 0：< 300 ms；**T8 校准收紧至
//! < 200 ms**——brief Step 4）。
//!
//! 3 工具（`session.list` / `terminal.read_scrollback` / `terminal.send_input`）
//! 各 N≥100 次调用，统计 P95（nearest-rank）+ 中位数。传输 = 进程内全链路：
//! rmcp 客户端 → duplex 流 → 真实 `run_mcp_server_on`（rmcp server）→
//! [`IpcClient`] → **真实 socket** [`IpcServer`] → mock 后端——镜像
//! `crates/protocol/tests/mcp_tools.rs` harness（reuse ladder：复制方法而非
//! 文件，测试工具不导出）。
//!
//! 诚实说明（报告同步注明）：
//! - `terminal.read_scrollback` = Phase 0 **结构化错误**（R17：scrollback 源
//!   未接线）——错误响应也是有效往返，照计并注明；
//! - `terminal.send_input` 产生 pending 审批——harness 在**每次测量后**经
//!   审批 bridge resolve（计时窗口外；保持 bridge 状态有界，走完整生命周期）；
//! - 注入仅经审批 bridge（安全不变量）；harness 以 `allow_injection = true`
//!   运行（`send_input` 工具注册的前提，§9.5 门控——daemon 同语义）；
//! - 传输拓扑：真实部署另含 agent↔`tessd mcp` stdio 进程边界（未计入——
//!   进程边界外推为保守说明）；send_input 后端为 mock（真实 shell 写入未计入）。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use protocol::ApprovalDecision;
use protocol::audit_v2::AuditChainLog;
use protocol::ipc::{IpcClient, IpcRequest, IpcServer, ServeOptions};
use protocol::mcp::run_mcp_server_on;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};
use session::{PaneId, SessionBackend};

use crate::stats;

/// 退出标准阈值：P95 < 200 ms（设计文档 §8 Phase 0 基线 300 ms；**T8 Phase 1
/// 校准收紧至 200 ms**——brief Step 4 明文）。
pub const P95_THRESHOLD_MS: f64 = 200.0;

/// 退出标准最小调用数（N≥100）。
pub const MIN_CALLS: usize = 100;

/// harness 实例级审计标签（与 daemon 的 DAEMON_AGENT_LABEL 区分——测量基础设施）。
const HARNESS_AGENT: &str = "metrics-harness";

// ---------------------------------------------------------------------------
// mock 后端（与 protocol/tests/mcp_tools.rs 同模式）
// ---------------------------------------------------------------------------

/// 输入记录：`(pane, 注入文本)` 序列——resolve 后注入到达的唯一观测点。
type InputLog = Arc<Mutex<Vec<(PaneId, String)>>>;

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
// 临时资源（唯一命名 + Drop 清理；专属 socket 子目录——dcbbd30/53ff32b 教训）
// ---------------------------------------------------------------------------

struct TempFiles(Vec<PathBuf>);

impl Drop for TempFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            // 文件与目录各试一次（remove_file 对目录失败、remove_dir 对文件
            // 失败——均忽略）：socket 文件 + 专属目录一次清完。
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// 唯一 nonce：pid + 纳秒尾段 + 进程内序号（与 protocol/tests 同模式）。
fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// IPC 端点：unix = temp_dir 下**专属子目录**（bind_unix 对父目录 0700 加固；
/// 裸 /tmp 非属主用户 EPERM——dcbbd30/53ff32b）+ 唯一 socket 文件；
/// Windows = 命名管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-mh-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-mh-{nonce}"))
    }
}

// ---------------------------------------------------------------------------
// 全栈 harness（镜像 mcp_tools.rs：IpcServer + MCP server + rmcp 客户端）
// ---------------------------------------------------------------------------

struct Harness {
    /// rmcp 测试客户端（已 initialize）。
    client: RunningService<RoleClient, ()>,
    /// 原始 IPC 客户端：resolve 审批用（tess CLI 路径，非 MCP 工具面）。
    ipc: IpcClient,
    /// mock 后端输入记录（sanity：resolve 后注入应到达）。
    inputs: InputLog,
    _server: tokio::task::JoinHandle<()>,
    _mcp: tokio::task::JoinHandle<Result<(), protocol::mcp::RunMcpError>>,
    _temp: TempFiles,
}

impl Drop for Harness {
    fn drop(&mut self) {
        // 确定性清理（mcp_tools.rs Fix Round 1 item 3 同模式）：abort 两个
        // owning task；IpcServer::serve 内部 spawn 的任务句柄被丢弃，随
        // runtime 关闭终止（有界、无害）。
        self._server.abort();
        self._mcp.abort();
    }
}

/// 搭建全栈：bind IPC server（mock 后端 + 真实审计文件）→ IpcClient →
/// duplex 流上拉起 run_mcp_server_on → rmcp 客户端连接。
/// `allow_injection = true`（send_input 工具注册前提；§9.5 门控语义同 daemon）。
async fn setup() -> Result<Harness, String> {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-mh-audit-{nonce}.jsonl"));

    let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
    let backend = MockBackend {
        inputs: inputs.clone(),
        panes: vec!["pane-1".into(), "pane-2".into()],
    };

    let server = IpcServer::bind(&socket_path).map_err(|e| format!("bind IPC 端点: {e}"))?;
    let server_handle = server
        .serve(
            Box::new(backend),
            AuditChainLog::open_file(&audit_path).map_err(|e| format!("open audit chain: {e}"))?,
            ServeOptions {
                // T5：注入门单一来源（ToolPolicy）。
                tool_policy: protocol::ipc::ToolPolicy::new(true),
                agent: HARNESS_AGENT.to_owned(),
                // T2：harness 不接线 scrollback 源。
                scrollback: None,
                // T3：索引/联合事件源不接线（None → 结构化错误）。
                index: None,
                joint: None,
                agents: None,
                // T5：上下文源不接线。
                context: None,
            },
        )
        .map_err(|e| format!("serve IPC server: {e}"))?;

    let ipc = IpcClient::connect(&socket_path)
        .await
        .map_err(|e| format!("connect IPC: {e}"))?;

    let (server_transport, client_transport) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_transport);
    let mcp_handle = tokio::spawn(run_mcp_server_on(ipc.clone(), reader, writer));

    let client = ().serve(client_transport).await.map_err(|e| format!("MCP client serve: {e}"))?;

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        // 运行时判断（非 cfg 属性）：Windows 命名管道无文件可清理。
        temp.push(socket_path.clone());
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    Ok(Harness {
        client,
        ipc,
        inputs,
        _server: server_handle,
        _mcp: mcp_handle,
        _temp: TempFiles(temp),
    })
}

// ---------------------------------------------------------------------------
// 测量
// ---------------------------------------------------------------------------

/// 单工具延迟统计。
#[derive(Debug, Clone)]
pub struct ToolLatency {
    pub tool: String,
    pub calls: usize,
    pub min_ms: f64,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

/// 延迟报告（3 工具 + 阈值 + 诚实说明）。
#[derive(Debug)]
pub struct LatencyReport {
    pub tools: Vec<ToolLatency>,
    pub threshold_ms: f64,
    pub notes: Vec<String>,
}

impl LatencyReport {
    /// 全工具 P95 < 阈值。
    pub fn all_pass(&self) -> bool {
        !self.tools.is_empty() && self.tools.iter().all(|t| t.p95_ms < self.threshold_ms)
    }
}

/// 调用工具并解包（工具级错误以 isError 结果表达——不在此失败）。
async fn call_tool(
    client: &RunningService<RoleClient, ()>,
    name: &str,
    args: Value,
) -> Result<rmcp::model::CallToolResult, String> {
    let arguments = args.as_object().cloned().unwrap_or_default();
    client
        .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(arguments))
        .await
        .map_err(|e| format!("{name}: {e}"))
}

/// send_input 结果中的 pending 审批 id。
fn approval_id(result: &rmcp::model::CallToolResult) -> Result<u64, String> {
    result
        .structured_content
        .as_ref()
        .and_then(|v| v.get("approval_id").and_then(Value::as_u64))
        .ok_or_else(|| format!("send_input 结果缺少 approval_id: {result:?}"))
}

/// 经原始 IPC 客户端 resolve 审批（tess CLI 路径）。
async fn resolve_via_ipc(ipc: &IpcClient, id: u64) -> Result<(), String> {
    ipc.request(IpcRequest::ResolveApproval {
        id,
        decision: ApprovalDecision::Approve,
    })
    .await
    .map(|_| ())
    .map_err(|e| format!("resolve {id}: {e}"))
}

/// 汇总统计（排序后：min/median/P95/max——nearest-rank P95 + 标准中位数）。
fn summarize(tool: &str, samples: &[f64]) -> ToolLatency {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    ToolLatency {
        tool: tool.to_owned(),
        calls: sorted.len(),
        min_ms: sorted.first().copied().unwrap_or(f64::NAN),
        median_ms: stats::median_ms(&sorted).unwrap_or(f64::NAN),
        p95_ms: stats::percentile_ms(&sorted, 95.0).unwrap_or(f64::NAN),
        max_ms: sorted.last().copied().unwrap_or(f64::NAN),
    }
}

/// 跑延迟测量：3 工具 × `calls` 次（预热 `warmup` 次不计入）。
///
/// # Errors
///
/// harness 搭建失败、调用失败、或 `calls < 100`（退出标准 N≥100）。
pub async fn run_latency(calls: usize, warmup: usize) -> Result<LatencyReport, String> {
    if calls < MIN_CALLS {
        return Err(format!(
            "exit criteria require N >= {MIN_CALLS} calls per tool, got {calls}"
        ));
    }
    let h = setup().await?;
    let mut notes = Vec::new();

    // -- 预热（不计入统计）--------------------------------------------------
    for _ in 0..warmup {
        call_tool(&h.client, "session.list", json!({})).await?;
        call_tool(
            &h.client,
            "terminal.read_scrollback",
            json!({ "pane": "pane-1", "range": 50 }),
        )
        .await?;
        let r = call_tool(
            &h.client,
            "terminal.send_input",
            json!({ "pane": "pane-1", "text": "echo warmup\n" }),
        )
        .await?;
        resolve_via_ipc(&h.ipc, approval_id(&r)?).await?;
    }

    let mut tools = Vec::new();

    // -- session.list --------------------------------------------------------
    let mut samples = Vec::with_capacity(calls);
    for _ in 0..calls {
        let t0 = Instant::now();
        call_tool(&h.client, "session.list", json!({})).await?;
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    tools.push(summarize("session.list", &samples));

    // -- terminal.read_scrollback（Phase 0 结构化错误 = 有效往返，R17）------
    let mut structured_errors = 0usize;
    let mut samples = Vec::with_capacity(calls);
    for _ in 0..calls {
        let t0 = Instant::now();
        let result = call_tool(
            &h.client,
            "terminal.read_scrollback",
            json!({ "pane": "pane-1", "range": 50 }),
        )
        .await?;
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        if result.is_error == Some(true) {
            structured_errors += 1;
        }
    }
    if structured_errors != calls {
        notes.push(format!(
            "read_scrollback: {structured_errors}/{calls} 返回 Phase 0 结构化错误（R17 预期全部——不一致 = 产品行为变化，核查）"
        ));
    }
    tools.push(summarize("terminal.read_scrollback", &samples));

    // -- terminal.send_input（pending 经 bridge resolve——计时窗口外）--------
    let mut samples = Vec::with_capacity(calls);
    for i in 0..calls {
        let t0 = Instant::now();
        let result = call_tool(
            &h.client,
            "terminal.send_input",
            json!({ "pane": "pane-1", "text": format!("echo latency-{i}\n") }),
        )
        .await?;
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        resolve_via_ipc(&h.ipc, approval_id(&result)?).await?;
    }
    tools.push(summarize("terminal.send_input", &samples));

    // -- sanity：所有已审批注入到达 mock 后端（bridge 全生命周期）-----------
    let injected = h.inputs.lock().unwrap().len();
    let expected_injections = calls + warmup;
    if injected != expected_injections {
        notes.push(format!(
            "mock 后端收到 {injected} 次注入（预期 {expected_injections}）——bridge 生命周期不一致，核查"
        ));
    }

    Ok(LatencyReport {
        tools,
        threshold_ms: P95_THRESHOLD_MS,
        notes,
    })
}
