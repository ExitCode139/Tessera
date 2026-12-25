//! `tess` UI 层测试（Task 8，R7 红线：启动**真实二进制**）。
//!
//! assert_cmd + predicates（brief Files 行指定；许可 MIT/Apache-2.0，
//! 添加时已核验）。覆盖（brief Step 2 + controller note 4）：
//! - `--help` / `--version`；
//! - 守护进程未运行 → 明确错误信息 + 非零退出码（stdout 为空）；
//! - 对测试 IPC server：`approve list` / `sessions`（输出表格含
//!   id/agent/pane/命令字段——`sessions` 为 pane 列表，ListSessions 线
//!   契约只返回 pane id）；`status`（守护进程存活 + 会话数）；
//! - `approve <id> yes|no` 成功且 bridge 收到 Resolve（注入发生/零注入，
//!   测试进程内 mock 后端观测）；unknown id → 明确错误 + 非零退出；
//! - 非法子命令 / 缺参数 → usage 错误 + 非零退出码；
//! - **退出码契约钉扎（M2 fix round 1）**：usage=2（clap 惯例 + 手工校验）
//!   / runtime=1（守护进程缺席、对端拒绝）——`.code(2)`/`.code(1)` 精确
//!   断言钉扎，2↔1 互换或 usage 路径退出 0 的回归显式失败；
//! - `--socket` flag 覆盖生效（所有对测试 server 的调用都经 `--socket`
//!   指向非默认端点——覆盖即证明）；
//! - **审计工具（Task 1）**：`audit verify` 完整链 exit 0 / 篡改链 exit 1
//!   （报告 broken seq）/ 源缺失 exit 1（IO 错）；`audit tail -n N` 输出
//!   最后 N 条记录（JSON 行，时间序）。审计命令为本地文件工具——不经
//!   IPC，无需守护进程（plain `#[test]`，无 tokio runtime）。
//! - **agent 管理（T4B）**：`agent list`（无源 → "no agents" exit 0；有源
//!   → 表格）/ `agent stop`（已知 id → "stopped" exit 0；未知 id / 无源 →
//!   exit 1）/ `agent prompt`（accepted exit 0；缺参数 → usage exit 2）。
//!   控制源 = [`MockAgentSource`]（stop 即移除——轮询快速收敛）；真实
//!   agent 停止流程由 tessd/tests/daemon_agent.rs + e2e 覆盖（记录于
//!   task-4B-report.md）。
//!
//! 进程内层（CLI 函数直调）见 `tests/cli.rs`。
//!
//! 并发模型：测试进程持有 IpcServer（tokio 任务）；二进制调用经
//! `spawn_blocking` 阻塞等待子进程——当前线程 runtime 在 await 处让出，
//! server 任务照常推进（无死锁）。harness Drop abort owning task
//! （controller note 10）。

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use assert_cmd::Command;
use context::index::{RepoIndex, Symbol, SymbolKind};
use predicates::prelude::*;
use protocol::audit_v2::{
    AuditChainLog, AuditKind, AuditPayload, InjectionPayload, ToolCallPayload,
};
use protocol::ipc::{
    AgentControlSource, AgentInfoDto, AgentStateDto, IndexSource, IndexStatusDto, IpcClient,
    IpcRequest, IpcResponse, IpcServer, RepoStateDto, ScanStatsDto, ServeOptions, SymbolDto,
    SymbolKindDto,
};
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

/// 真实 `tess` 二进制。
fn tess() -> Command {
    Command::cargo_bin("tess").expect("tess 二进制应可定位")
}

// ---------------------------------------------------------------------------
// mock 后端（与 tests/cli.rs / protocol/tests/bridge.rs 同模式）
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
            .join(format!("tessera-t8b-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t8b-{nonce}"))
    }
}

/// 必然无守护进程的端点路径（守护进程缺席测试）。
fn unreachable_socket_path() -> PathBuf {
    test_socket_path(&format!("unreachable-{}", unique_nonce()))
}

// ---------------------------------------------------------------------------
// harness：测试进程内的 IpcServer（供真实二进制连接）
// ---------------------------------------------------------------------------

struct Harness {
    /// mock 后端输入记录。
    inputs: InputLog,
    /// IPC 客户端（创建 pending 用——模拟 agent 侧）。
    ipc: IpcClient,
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
    setup_with_index(None).await
}

/// 同上 + 可选索引源（T3：`index status|rebuild` 成功路径——真实 fixture
/// 仓库经 [`TestIndexSource`] 接线；`None` → "workspace not configured"）。
async fn setup_with_index(index: Option<Arc<dyn IndexSource>>) -> Harness {
    setup_inner(index, None).await
}

/// 同上 + 可选 agent 控制源（T4B：`agent list|stop|prompt` 成功路径——
/// [`MockAgentSource`]；`None` → AgentList 空表 / stop+prompt 结构化错误）。
async fn setup_with_agents(agents: Option<Arc<dyn AgentControlSource>>) -> Harness {
    setup_inner(None, agents).await
}

async fn setup_inner(
    index: Option<Arc<dyn IndexSource>>,
    agents: Option<Arc<dyn AgentControlSource>>,
) -> Harness {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t8b-audit-{nonce}.jsonl"));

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
                // T3：索引源可注入（setup_with_index）；joint 不接线。
                index,
                joint: None,
                // T4B：agent 控制源可注入（setup_with_agents）。
                agents,
                // T5：上下文源不接线。
                context: None,
            },
        )
        .expect("serve IPC server");

    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");

    // 预热握手（Windows 命名管道竞态防护）：`ClientOptions::open` 对
    // ERROR_PIPE_BUSY **不重试**（tokio 文档行为）；accept 循环在接受上一
    // 连接之后才创建下一实例。请求往返只有在"下一实例已创建 + 连接任务
    // 已 spawn"之后才可能完成——预热保证真实二进制（及 create_pending）
    // 的后续连接不会落入 busy 窗口。Hello 无审计副作用。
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
        inputs,
        ipc,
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

    /// `--socket <本 harness 端点>` 参数对（覆盖默认路径——note 4 钉扎）。
    fn socket_args(&self) -> Vec<String> {
        vec![
            "--socket".to_owned(),
            self.socket_path
                .to_str()
                .expect("socket 路径应为 UTF-8")
                .to_owned(),
        ]
    }
}

/// `--socket <harness 端点>` + 子命令参数。
fn args_with_socket(h: &Harness, rest: &[&str]) -> Vec<String> {
    let mut args = h.socket_args();
    args.extend(rest.iter().map(|s| (*s).to_owned()));
    args
}

// ---------------------------------------------------------------------------
// 无守护进程参与：--help / --version / usage 错误 / 缺席错误
// ---------------------------------------------------------------------------

#[test]
fn help_lists_subcommands_and_socket_flag() {
    tess().args(["--help"]).assert().success().stdout(
        predicate::str::contains("status")
            .and(predicate::str::contains("sessions"))
            .and(predicate::str::contains("approve"))
            .and(predicate::str::contains("--socket")),
    );
}

#[test]
fn version_flag_prints_version() {
    tess()
        .args(["--version"])
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn invalid_subcommand_is_usage_error() {
    tess()
        .args(["frobnicate"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("error"));
}

#[test]
fn approve_without_args_is_usage_error() {
    tess()
        .args(["approve"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("error"));
}

#[test]
fn approve_id_without_decision_is_usage_error() {
    tess()
        .args(["approve", "1"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("decision"));
}

#[test]
fn status_without_daemon_fails_clearly() {
    let dead = unreachable_socket_path();
    let dead_str = dead.to_str().expect("路径应为 UTF-8");
    tess()
        .args(["--socket", dead_str, "status"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("connect").and(predicate::str::contains("tessd")));
}

// ---------------------------------------------------------------------------
// 对测试 IPC server：真实二进制端到端
// ---------------------------------------------------------------------------

/// 在 spawn_blocking 中运行二进制（测试线程不阻塞 runtime——见模块文档）。
fn run_binary(args: &[String]) -> std::io::Result<std::process::Output> {
    let mut cmd = tess();
    cmd.args(args);
    cmd.output()
}

#[tokio::test]
async fn approve_list_table_shows_id_agent_pane_command() {
    let h = setup().await;
    let id = h.create_pending("pane-1", "ls -la\n").await;

    let args = args_with_socket(&h, &["approve", "list"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "approve list 应成功：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // 表格字段（brief Step 2：id/agent/pane/命令）。
    for field in ["ID", "AGENT", "PANE", "COMMAND"] {
        assert!(stdout.contains(field), "表头应含 {field}：{stdout}");
    }
    assert!(
        stdout.contains(&id.to_string()),
        "应含审批 id {id}：{stdout}"
    );
    assert!(stdout.contains(TEST_AGENT), "应含 agent：{stdout}");
    assert!(stdout.contains("pane-1"), "应含 pane：{stdout}");
    assert!(stdout.contains("ls -la"), "应含命令：{stdout}");
}

#[tokio::test]
async fn sessions_table_lists_panes() {
    let h = setup().await;
    let args = args_with_socket(&h, &["sessions"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("pane-1"), "应列出 pane-1：{stdout}");
    assert!(stdout.contains("pane-2"), "应列出 pane-2：{stdout}");
}

#[tokio::test]
async fn status_reports_daemon_alive_and_session_count() {
    let h = setup().await;
    let args = args_with_socket(&h, &["status"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("running"), "应报告守护进程存活：{stdout}");
    assert!(stdout.contains("2"), "应报告会话（pane）数 2：{stdout}");
}

#[tokio::test]
async fn approve_yes_injects_via_bridge() {
    let h = setup().await;
    let id = h.create_pending("pane-1", "ls -la\n").await;

    let args = args_with_socket(&h, &["approve", &id.to_string(), "yes"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "approve yes 应成功：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("approved"),
        "应报告 approved"
    );
    assert_eq!(
        h.inputs.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "ls -la\n".to_owned())][..],
        "bridge 应收到 Resolve 且注入发生（CLI 绝不直接注入）"
    );
}

// ---------------------------------------------------------------------------
// 审计工具（Task 1）：audit verify / tail——本地文件工具，无 IPC 依赖
// ---------------------------------------------------------------------------

/// 唯一临时审计文件路径（不创建——调用方决定创建时机）。
fn audit_temp_path(tag: &str) -> PathBuf {
    let nonce = unique_nonce();
    let path = std::env::temp_dir().join(format!("tessera-t8b-{tag}-audit-{nonce}.jsonl"));
    let _ = std::fs::remove_file(&path);
    path
}

/// 构造 N 条 ToolCall 记录的 v2 链（hermetic 单文件）。
fn seed_audit_chain(path: &Path, count: usize) {
    let mut log = AuditChainLog::open_file(path).expect("open audit chain");
    for i in 0..count {
        log.log(
            AuditKind::ToolCall,
            TEST_AGENT,
            None,
            None,
            AuditPayload::ToolCall(ToolCallPayload {
                tool: "session.list".to_owned(),
                args: format!("i={i}"),
                // T5：默认无 budget-exceeded 注记。
                budget_exceeded: None,
            }),
        )
        .expect("log record");
    }
}

#[test]
fn audit_verify_intact_chain_exits_zero() {
    let path = audit_temp_path("verify-ok");
    seed_audit_chain(&path, 3);

    let out = tess()
        .args([
            "audit",
            "verify",
            "--file",
            path.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "完整链应 exit 0：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("intact"), "应报告链完整：{stdout}");
    assert!(stdout.contains("verified 3"), "应报告验证条数：{stdout}");

    let _ = std::fs::remove_file(&path);
}

#[test]
fn audit_verify_tampered_chain_exits_one() {
    let path = audit_temp_path("verify-tamper");
    {
        let mut log = AuditChainLog::open_file(&path).expect("open audit chain");
        for cmd in ["alpha", "bravo", "charlie"] {
            log.log(
                AuditKind::Injection,
                TEST_AGENT,
                None,
                None,
                AuditPayload::Injection(InjectionPayload {
                    command: cmd.to_owned(),
                    exit_code: None,
                    cwd: None,
                    decision: None,
                }),
            )
            .expect("log record");
        }
    }
    // 篡改中间记录（不重算哈希）。
    let text = std::fs::read_to_string(&path).expect("read");
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut v: serde_json::Value = serde_json::from_str(&lines[1]).expect("parse");
    v["payload"]["injection"]["command"] = serde_json::json!("TAMPERED");
    lines[1] = serde_json::to_string(&v).expect("ser");
    std::fs::write(&path, lines.join("\n") + "\n").expect("write tampered");

    let out = tess()
        .args([
            "audit",
            "verify",
            "--file",
            path.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("二进制应可启动");
    assert_eq!(
        out.status.code(),
        Some(1),
        "篡改链应 exit 1（brief：断链 → 1）：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("BROKEN at seq 2"),
        "应精确报告 broken seq：{stdout}"
    );

    let _ = std::fs::remove_file(&path);
}

/// Fix round Critical 1 镜像：**首条**记录篡改 → exit 1（端到端契约——
/// 伪造的最旧记录必须被 CLI 验证器捕获；机制钉扎见 protocol 层
/// tests/audit_v2.rs `verify_detects_tampered_first_record_payload`）。
#[test]
fn audit_verify_tampered_first_record_exits_one() {
    let path = audit_temp_path("verify-tamper-first");
    {
        let mut log = AuditChainLog::open_file(&path).expect("open audit chain");
        for cmd in ["alpha", "bravo", "charlie"] {
            log.log(
                AuditKind::Injection,
                TEST_AGENT,
                None,
                None,
                AuditPayload::Injection(InjectionPayload {
                    command: cmd.to_owned(),
                    exit_code: None,
                    cwd: None,
                    decision: None,
                }),
            )
            .expect("log record");
        }
    }
    // 篡改首条记录 payload（不重算哈希；seq/prev_hash/hash 保持原样）。
    let text = std::fs::read_to_string(&path).expect("read");
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut v: serde_json::Value = serde_json::from_str(&lines[0]).expect("parse");
    v["payload"]["injection"]["command"] = serde_json::json!("TAMPERED");
    lines[0] = serde_json::to_string(&v).expect("ser");
    std::fs::write(&path, lines.join("\n") + "\n").expect("write tampered");

    let out = tess()
        .args([
            "audit",
            "verify",
            "--file",
            path.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("二进制应可启动");
    assert_eq!(
        out.status.code(),
        Some(1),
        "首条篡改应 exit 1：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("BROKEN at seq 1"),
        "应精确报告 broken seq 1：{stdout}"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn audit_verify_missing_source_exits_one() {
    // 源不存在 → IO 错 → exit 1（CLI 契约：断链或 IO 错均 1）。
    let path = audit_temp_path("verify-missing"); // 不创建。
    let out = tess()
        .args([
            "audit",
            "verify",
            "--file",
            path.to_str().expect("utf8 path"),
        ])
        .output()
        .expect("二进制应可启动");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("audit"),
        "stderr 应说明审计源错误：{stderr}"
    );
}

#[test]
fn audit_tail_prints_last_n_records_chronological() {
    let path = audit_temp_path("tail");
    seed_audit_chain(&path, 5);

    let out = tess()
        .args([
            "audit",
            "tail",
            "--file",
            path.to_str().expect("utf8 path"),
            "-n",
            "2",
        ])
        .output()
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "tail 应成功：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 2, "tail -n 2 → 恰 2 行：{stdout}");
    // JSON 行（canonical），时间序：seq 4、5。
    let v4: serde_json::Value = serde_json::from_str(lines[0]).expect("json line 1");
    let v5: serde_json::Value = serde_json::from_str(lines[1]).expect("json line 2");
    assert_eq!(v4["seq"], serde_json::json!(4));
    assert_eq!(v5["seq"], serde_json::json!(5));
    assert_eq!(
        v5["payload"]["tool_call"]["args"],
        serde_json::json!("i=4"),
        "最后一条 = seq 5（args i=4）"
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn audit_tail_empty_source_reports_no_records() {
    let path = audit_temp_path("tail-empty");
    std::fs::write(&path, "").expect("write empty");
    let out = tess()
        .args(["audit", "tail", "--file", path.to_str().expect("utf8 path")])
        .output()
        .expect("二进制应可启动");
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("no audit records"),
        "空源应明确报告"
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn approve_no_injects_nothing() {
    let h = setup().await;
    let id = h.create_pending("pane-1", "rm -rf /\n").await;

    let args = args_with_socket(&h, &["approve", &id.to_string(), "no"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("rejected"),
        "应报告 rejected"
    );
    assert!(
        h.inputs.lock().unwrap().is_empty(),
        "reject 零注入：{:?}",
        h.inputs.lock().unwrap()
    );
}

#[tokio::test]
async fn approve_unknown_id_fails_clearly() {
    let h = setup().await;
    let args = args_with_socket(&h, &["approve", "999999", "yes"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(!out.status.success(), "unknown id 应非零退出");
    // M2 fix round 1：精确退出码钉扎——runtime 错误 = 1（与 usage=2 区分；
    // 2↔1 互换回归在此显式失败）。
    assert_eq!(
        out.status.code(),
        Some(1),
        "unknown id 应退出码 1（runtime 错误）"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown approval id"),
        "stderr 应说明 unknown approval id：{stderr}"
    );
}

// ---------------------------------------------------------------------------
// T3：`tess index status|rebuild`（真实二进制；fixture git 仓库经 IPC）
// ---------------------------------------------------------------------------

/// fixture git 仓库（与 context/tests/index.rs / protocol/tests/index_tools.rs
/// 同模式；每提交传 -c 身份）。
///
/// hermetic（Minor 6）：`gitcfg` = 空全局配置（必须存在——git 对不存在的
/// GIT_CONFIG_GLOBAL 路径 fatal）+ GIT_CONFIG_NOSYSTEM=1。
struct FixtureRepo {
    dir: PathBuf,
    gitcfg: PathBuf,
}

impl FixtureRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tessera-t8b-{tag}-{}", unique_nonce()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let gitcfg =
            std::env::temp_dir().join(format!("tessera-t8b-gitcfg-{}.empty", unique_nonce()));
        std::fs::write(&gitcfg, []).expect("write empty git config");
        run_git(&dir, &gitcfg, &["init", "-b", "main"]);
        Self { dir, gitcfg }
    }
    fn write(&self, rel: &str, content: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&path, content).expect("write fixture file");
    }
    fn commit(&self, msg: &str) {
        run_git(&self.dir, &self.gitcfg, &["add", "-A"]);
        run_git(
            &self.dir,
            &self.gitcfg,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@test",
                "commit",
                "-m",
                msg,
            ],
        );
    }
    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for FixtureRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_file(&self.gitcfg);
    }
}

fn run_git(dir: &Path, gitcfg: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", gitcfg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git 二进制应可运行");
    assert!(
        out.status.success(),
        "git {args:?} 失败：{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 测试局部索引源适配器（tessd daemon 适配器的测试镜像——context 类型 →
/// protocol DTO；tess 生产依赖不含 context，dev-dep 仅测试目标）。
struct TestIndexSource {
    index: Mutex<RepoIndex>,
}

fn symbol_dto(s: Symbol) -> SymbolDto {
    SymbolDto {
        name: s.name,
        kind: match s.kind {
            SymbolKind::Function => SymbolKindDto::Function,
            SymbolKind::Struct => SymbolKindDto::Struct,
            SymbolKind::Enum => SymbolKindDto::Enum,
            SymbolKind::Trait => SymbolKindDto::Trait,
            SymbolKind::Impl => SymbolKindDto::Impl,
            SymbolKind::Const => SymbolKindDto::Const,
            SymbolKind::Class => SymbolKindDto::Class,
        },
        start_line: s.start_line,
        start_col: s.start_col,
        end_line: s.end_line,
    }
}

impl IndexSource for TestIndexSource {
    fn query_symbols(&self, q: &str, limit: usize) -> Vec<(String, SymbolDto)> {
        self.index
            .lock()
            .unwrap()
            .query_symbols(q)
            .into_iter()
            .take(limit)
            .map(|h| (h.path.to_string_lossy().into_owned(), symbol_dto(h.symbol)))
            .collect()
    }
    fn query_files(&self, glob: &str, limit: usize) -> Vec<String> {
        self.index
            .lock()
            .unwrap()
            .query_files(glob)
            .into_iter()
            .take(limit)
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }
    fn grep(&self, q: &str, limit: usize) -> Vec<(String, u32, String)> {
        self.index
            .lock()
            .unwrap()
            .grep(q, limit)
            .into_iter()
            .map(|h| (h.path.to_string_lossy().into_owned(), h.line_no, h.text))
            .collect()
    }
    fn repo_state(&self) -> RepoStateDto {
        let s = self.index.lock().unwrap().repo_state();
        RepoStateDto {
            branch: s.branch,
            head: s.head,
            dirty: s
                .dirty
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        }
    }
    fn status(&self) -> IndexStatusDto {
        let (files, symbols, last_scan, root) = self.index.lock().unwrap().status();
        IndexStatusDto {
            files,
            symbols,
            last_scan: last_scan.map(context::blocks::rfc3339),
            root: root.to_string_lossy().into_owned(),
        }
    }
    fn rebuild(&self) -> Result<ScanStatsDto, String> {
        let stats = self
            .index
            .lock()
            .unwrap()
            .full_scan()
            .map_err(|e| e.to_string())?;
        Ok(ScanStatsDto {
            files: stats.files,
            symbols: stats.symbols,
            elapsed_ms: stats.elapsed.as_millis() as u64,
        })
    }
}

/// fixture 仓库 + 已扫描索引源（`index status|rebuild` 成功路径共用）。
fn fixture_with_index(tag: &str) -> (FixtureRepo, Arc<TestIndexSource>) {
    let repo = FixtureRepo::new(tag);
    repo.write(
        "src/lib.rs",
        "fn compute_delta(x: i32) -> i32 {\n    x * 2\n}\n\nstruct Ledger {\n    entries: Vec<u32>,\n}\n",
    );
    repo.write(
        "scripts/tool.js",
        "function runTool(args) {\n  return args;\n}\n",
    );
    repo.commit("seed");
    let mut index = RepoIndex::open(repo.path()).expect("open git repo");
    index.full_scan().expect("full_scan");
    (
        repo,
        Arc::new(TestIndexSource {
            index: Mutex::new(index),
        }),
    )
}

#[tokio::test]
async fn index_status_reports_files_symbols_scan_root() {
    let (_repo, source) = fixture_with_index("idx-status");
    let h = setup_with_index(Some(source)).await;

    let args = args_with_socket(&h, &["index", "status"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "index status 应 exit 0：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // 状态字段（brief：files/symbols/last_scan/root）。
    assert!(stdout.contains("files: 2"), "应报告文件数：{stdout}");
    assert!(stdout.contains("symbols: "), "应报告符号数：{stdout}");
    assert!(
        stdout.contains("last_scan: 2"),
        "应报告扫描时刻（RFC 3339）：{stdout}"
    );
    assert!(stdout.contains("root: "), "应报告索引根：{stdout}");
    // 符号总数 ≥ 4（lib.rs 2 + tool.js 1… 实际 ≥ 3；钉扎下界）。
    let symbols_line = stdout
        .lines()
        .find(|l| l.starts_with("symbols: "))
        .expect("symbols 行");
    let count: usize = symbols_line["symbols: ".len()..]
        .trim()
        .parse()
        .expect("symbols 数字");
    assert!(count >= 3, "符号总数 ≥ 3：{count}");
}

#[tokio::test]
async fn index_rebuild_reports_stats_and_exits_zero() {
    let (_repo, source) = fixture_with_index("idx-rebuild");
    let h = setup_with_index(Some(source)).await;

    let args = args_with_socket(&h, &["index", "rebuild"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "index rebuild 应 exit 0（brief：触发重建 + 统计）：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("rebuilt:"), "应报告重建：{stdout}");
    assert!(stdout.contains("files=2"), "应含文件数：{stdout}");
    assert!(stdout.contains("elapsed="), "应含耗时：{stdout}");
}

#[tokio::test]
async fn index_status_without_workspace_reports_unconfigured() {
    // 守护进程存活但未配置 --workspace（index=None）→ 结构化错误 + exit 1
    // （诚实报告，不伪造数据）。
    let h = setup().await;
    let args = args_with_socket(&h, &["index", "status"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert_eq!(
        out.status.code(),
        Some(1),
        "未配置 workspace 应 exit 1（runtime 错误）"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("workspace not configured"),
        "stderr 应说明 workspace 未配置：{stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "错误路径 stdout 应为空：{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[tokio::test]
async fn index_status_without_daemon_fails_clearly() {
    // 守护进程缺席 → connect 错误 + exit 1（与 status 同契约）。
    let dead = unreachable_socket_path();
    let dead_str = dead.to_str().expect("路径应为 UTF-8");
    tess()
        .args(["--socket", dead_str, "index", "status"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("connect").and(predicate::str::contains("tessd")));
}

// ---------------------------------------------------------------------------
// T4B：`agent list|stop|prompt`（真实二进制 + 测试 IPC server；退出码契约
// 钉扎：成功=0 / 对端拒绝=1 / usage=2）
// ---------------------------------------------------------------------------

/// agent 控制源 mock（T4B）：`stop` 从列表**移除**（CLI 客户端侧轮询快速
/// 收敛——首次轮询即消失 → "stopped"，无 5s 帽等待）；未知 id → Err
/// （→ [`IpcResponse::Error`] → exit 1）。
struct MockAgentSource {
    agents: Mutex<Vec<AgentInfoDto>>,
}

impl MockAgentSource {
    fn new() -> Self {
        Self {
            agents: Mutex::new(vec![AgentInfoDto {
                id: "pi-acp-1".to_owned(),
                cli: "pi-acp".to_owned(),
                command: "npx -y --package=pi-acp pi-acp".to_owned(),
                session: Some("sess-1".to_owned()),
                state: AgentStateDto::Running,
            }]),
        }
    }
}

impl AgentControlSource for MockAgentSource {
    fn list(&self) -> Vec<AgentInfoDto> {
        self.agents.lock().unwrap().clone()
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        let mut guard = self.agents.lock().unwrap();
        let pos = guard
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| format!("unknown agent: {id}"))?;
        guard.remove(pos);
        Ok(())
    }

    fn prompt(&self, _id: &str, _text: &str) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn agent_list_without_source_renders_no_agents() {
    // 无源（agents: None）→ 空表（合法查询——exit 0，非错误）。
    let h = setup().await;
    let args = args_with_socket(&h, &["agent", "list"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(out.status.success(), "agent list 应 exit 0：{:?}", out);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "no agents",
        "无源 → no agents"
    );
}

#[tokio::test]
async fn agent_list_renders_table() {
    let source = Arc::new(MockAgentSource::new());
    let h = setup_with_agents(Some(source)).await;
    let args = args_with_socket(&h, &["agent", "list"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for field in ["ID", "CLI", "SESSION", "STATE", "COMMAND"] {
        assert!(stdout.contains(field), "表头应含 {field}：{stdout}");
    }
    assert!(stdout.contains("pi-acp-1"), "应含 agent id：{stdout}");
    assert!(stdout.contains("running"), "应含状态：{stdout}");
    assert!(stdout.contains("sess-1"), "应含会话：{stdout}");
}

#[tokio::test]
async fn agent_stop_known_id_reports_stopped() {
    // stop 投递成功 + 轮询收敛（mock 源 stop 即移除）→ "stopped"，exit 0。
    let source = Arc::new(MockAgentSource::new());
    let h = setup_with_agents(Some(source)).await;
    let args = args_with_socket(&h, &["agent", "stop", "pi-acp-1"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "agent stop 应 exit 0：{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("agent pi-acp-1: stopped"),
        "应报告 stopped"
    );
}

#[tokio::test]
async fn agent_stop_unknown_id_exit_1() {
    // 源拒绝（未知 id）→ IpcResponse::Error → CliError::Ipc → exit 1。
    let source = Arc::new(MockAgentSource::new());
    let h = setup_with_agents(Some(source)).await;
    let args = args_with_socket(&h, &["agent", "stop", "nope-9"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        !out.status.success(),
        "未知 id 应失败：{:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(out.status.code(), Some(1), "对端拒绝 → exit 1");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nope-9"),
        "错误应含 id"
    );
}

#[tokio::test]
async fn agent_stop_without_source_exit_1() {
    // 无源（daemon 无 agent 宿主）→ 结构化错误 → exit 1。
    let h = setup().await;
    let args = args_with_socket(&h, &["agent", "stop", "x-1"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(!out.status.success());
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no agent control"),
        "错误应说明无 agent 宿主"
    );
}

#[tokio::test]
async fn agent_prompt_accepted_exit_0() {
    let source = Arc::new(MockAgentSource::new());
    let h = setup_with_agents(Some(source)).await;
    let args = args_with_socket(&h, &["agent", "prompt", "pi-acp-1", "hello"]);
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("agent pi-acp-1: prompt accepted"),
        "应报告 accepted"
    );
}

#[tokio::test]
async fn agent_prompt_usage_exit_2() {
    // 缺参数 → clap usage 错误 → exit 2（R7 退出码契约）。
    let h = setup().await;
    tess()
        .args(args_with_socket(&h, &["agent", "prompt"]))
        .assert()
        .failure()
        .code(2);
    tess()
        .args(args_with_socket(&h, &["agent", "prompt", "pi-acp-1"]))
        .assert()
        .failure()
        .code(2);
}
