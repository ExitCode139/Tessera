//! T4B：daemon ↔ agent 宿主集成测试（`AgentHost` + 共享 bridge + fake-agent）。
//!
//! 钉扎（brief Step 3 + 继承项裁决）：
//! 1. **审批统一全回路**（§4.6:262）：fake-agent prompt 中发出
//!    `session/request_permission`（kind=execute + rawInput.command）→ 宿主
//!    分类 Inject → bridge pending → `resolve(Approve)` → 注入落 mock 后端 +
//!    决策广播 → `respond_permission(allow_once)` → agent 收到（标记文件
//!    `resp-905.txt`——fake-agent tessd 副本增量）；Reject 对称（无注入）。
//! 2. **FsWrite hold 回路**：`fs` 场景 write 请求 hold → pending（pane "-"）
//!    → resolve(Approve) → 宿主写盘（文件内容断言）→ `respond_fs_write(Ok)`
//!    → agent 收到（标记 `resp-902.txt`）。
//! 3. **断连清理**：`perm_exit` 场景（permission 906 后进程立即退出）→
//!    pending auto-reject（审计记录：Injection{decision:null} +
//!    PermissionDecision{decision:"reject"}——文件即证据，无轮询竞态）+
//!    注册表移除（`host.list()` 空）。
//! 4. **Stop 树 kill**：`tree` 场景（孙进程 pid 文件）→ `host.stop` →
//!    注册表移除 + 孙进程死亡（无孤儿——AcpClient::shutdown 树 kill 复用）。
//! 5. **allow_injection 门**（§9.5 语义延伸）：无 flag 时 execute 类请求
//!    **不创建**审批——agent 收 "injection disabled" 错误应答（标记文件）；
//!    非 execute（Other）类**不受此门**（审批照创建）。
//!
//! harness：真实 [`ApprovalBridge`]（mock 后端 + 真实审计文件）+ 真实
//! [`AgentHost`] + fake-agent 子进程（`[[bin]]` 目标）。EPERM 红线 = 每测试
//! 唯一临时目录（`common::temp_dir`）。

mod common;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use protocol::ApprovalDecision;
use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{ApprovalBridge, PendingApprovalSummary};
use serde_json::Value;
use session::{PaneId, SessionBackend};
use tessd::agent_host::{AgentCli, AgentHost};

// ---------------------------------------------------------------------------
// mock 后端（记录每一次 send_input——注入执行的唯一观测点）
// ---------------------------------------------------------------------------

type InputLog = Arc<Mutex<Vec<(PaneId, String)>>>;

struct MockBackend {
    inputs: InputLog,
    panes: Vec<PaneId>,
    calls: AtomicUsize,
}

impl MockBackend {
    fn new(panes: Vec<PaneId>) -> (Self, InputLog) {
        let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                inputs: inputs.clone(),
                panes,
                calls: AtomicUsize::new(0),
            },
            inputs,
        )
    }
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
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inputs.lock().unwrap().push((pane, text));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

/// 测试夹具：bridge（mock 后端 + 审计）+ AgentHost + 每测试唯一临时目录。
struct Harness {
    host: AgentHost,
    bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
    inputs: InputLog,
    dir: PathBuf,
}

impl Harness {
    async fn new(allow_injection: bool) -> Self {
        let dir = common::temp_dir("agent");
        let (backend, inputs) = MockBackend::new(vec!["pane-1".to_owned()]);
        let bridge = Arc::new(tokio::sync::Mutex::new(ApprovalBridge::new(
            Box::new(backend),
            AuditChainLog::open_file(dir.join("audit.jsonl")).expect("open audit chain"),
        )));
        let host = AgentHost::new(Arc::clone(&bridge), allow_injection);
        Self {
            host,
            bridge,
            inputs,
            dir,
        }
    }

    /// fake-agent CLI（Custom——绕过 `AgentCli::parse` 的 `:` 命令段限制；
    /// `--fs-dir` 恒钉扎到每测试目录：标记文件隔离 + EPERM 红线）。
    fn fake_cli(&self, scenario: &str) -> AgentCli {
        AgentCli::Custom {
            command: common::fake_agent_bin().display().to_string(),
            args: vec![
                scenario.to_owned(),
                "--fs-dir".to_owned(),
                self.dir.display().to_string(),
            ],
        }
    }

    /// spawn agent（expect 失败 = 宿主启动路径回归）。
    async fn spawn(&self, scenario: &str) -> String {
        let cli = self.fake_cli(scenario);
        self.host
            .spawn_agent(cli)
            .await
            .unwrap_or_else(|e| panic!("spawn {scenario} agent: {e}"))
            .id
    }

    /// 轮询首个 pending 审批（bridge 锁内读取——异步谓词）。
    async fn wait_for_approval(&self, timeout: Duration) -> Option<PendingApprovalSummary> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let pending = self.bridge.lock().await.list_pending();
            if let Some(first) = pending.first() {
                return Some(first.clone());
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// pending 审批 id → bridge 决议（决策广播 → 宿主应答 agent）。
    async fn resolve(&self, id: u64, decision: ApprovalDecision) {
        self.bridge
            .lock()
            .await
            .resolve(protocol::bridge::ApprovalId::from_u64(id), decision)
            .await
            .unwrap_or_else(|e| panic!("resolve {id}: {e}"));
    }

    /// fake-agent 标记文件（`resp-<id>.txt` = 原始应答行）——**轮询等待**
    /// （应答落 agent → fake-agent 写标记是异步序列；立即读 = 竞态）。
    async fn wait_for_marker(&self, id: i64, timeout: Duration) -> String {
        let path = self.dir.join(format!("resp-{id}.txt"));
        assert!(
            common::wait_until(|| path.exists(), timeout).await,
            "marker resp-{id} must appear (agent received response)"
        );
        std::fs::read_to_string(&path).expect("read marker")
    }

    fn audit_lines(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.dir.join("audit.jsonl")).unwrap_or_default();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).expect("audit line must be JSON"))
            .collect()
    }
}

const TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// 1/2. 审批统一全回路（prompt 中 permission → resolve → 注入/应答）
// ---------------------------------------------------------------------------

/// Approve 回路：execute 类 permission → Inject pending → resolve →
/// `send_input("echo T4B_PROBE")` 落 mock 后端 + agent 收到 allow_once
/// （标记文件）+ 审批消费（pending 清空）。
#[tokio::test]
async fn permission_during_prompt_approve_injects_and_responds() {
    let h = Harness::new(true).await;
    let id = h.spawn("prompt_permission").await;

    // 注册表摘要（agent list 形态）。
    let agents = h.host.list();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].id, id);
    assert_eq!(agents[0].cli, "custom");
    assert_eq!(agents[0].session.as_deref(), Some("sess-1"));

    // prompt → 宿主 dispatch → fake-agent 发 permission（905）并阻塞等待。
    h.host.prompt(&id, "go").expect("prompt dispatch");
    let approval = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("permission approval should appear");
    // Inject 类：pane = 目标 pane（非 "-"）；command = 注入文本。
    assert_eq!(approval.pane, "pane-1");
    assert_eq!(approval.command, "echo T4B_PROBE");

    h.resolve(approval.id, ApprovalDecision::Approve).await;

    // 注入落 mock 后端（bridge resolve 执行）。
    assert!(
        common::wait_until(
            || h.inputs
                .lock()
                .unwrap()
                .contains(&("pane-1".to_owned(), "echo T4B_PROBE".to_owned())),
            TIMEOUT
        )
        .await,
        "injection must land in backend: {:?}",
        h.inputs.lock().unwrap()
    );
    // agent 收到 allow_once（标记文件 = 原始应答行）。
    let marker = h.wait_for_marker(905, TIMEOUT).await;
    assert!(marker.contains("allow_once"), "marker: {marker}");
    assert!(marker.contains("selected"), "marker: {marker}");
    // 审批消费（二次决策不可达——pending 清空）。
    assert!(
        h.wait_for_approval(Duration::from_millis(500))
            .await
            .is_none(),
        "approval must be consumed after resolve"
    );

    h.host.stop_all().await;
}

/// Reject 回路：resolve(Reject) → 无注入 + agent 收到 reject_once。
#[tokio::test]
async fn permission_during_prompt_reject_no_injection() {
    let h = Harness::new(true).await;
    let id = h.spawn("prompt_permission").await;
    h.host.prompt(&id, "go").expect("prompt dispatch");
    let approval = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("permission approval should appear");

    h.resolve(approval.id, ApprovalDecision::Reject).await;

    // agent 收到 reject_once（标记文件）。
    let marker = h.wait_for_marker(905, TIMEOUT).await;
    assert!(marker.contains("reject_once"), "marker: {marker}");
    // 无注入（reject → 丢弃，非 pane FIFO 执行）。
    assert!(
        h.inputs.lock().unwrap().is_empty(),
        "reject must not inject: {:?}",
        h.inputs.lock().unwrap()
    );

    h.host.stop_all().await;
}

// ---------------------------------------------------------------------------
// 1b/1c. fix round：approve 无 allow 类选项的诚实分离 + prompt 状态守卫
// ---------------------------------------------------------------------------

/// Important 1（fix round）：用户 **approve** + agent 仅提供 reject 类选项
/// → agent 收到**诚实错误应答**（不是被选中的 reject 选项——用户意图不得
/// 在 agent 侧反转为拒绝）；审计仍记录用户的 approve（决策与 agent 侧结果
/// 诚实分离）；无崩溃（prompt 正常收尾）。
/// RED（修复前）：`options.first()` 兜底 → agent 收到 reject_once **选中**
/// （标记文件含 outcome.optionId）。
#[tokio::test]
async fn approve_with_only_reject_options_yields_honest_error() {
    let h = Harness::new(true).await;
    let id = h.spawn("perm_reject_only").await;
    h.host.prompt(&id, "go").expect("prompt dispatch");
    let approval = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("permission approval should appear");
    // Inject 类（execute → pane-1）：审批创建不受选项类别影响。
    assert_eq!(approval.pane, "pane-1");

    h.resolve(approval.id, ApprovalDecision::Approve).await;

    // agent 收到 error 应答帧（标记文件 = 原始应答行）——非选项选中。
    let marker = h.wait_for_marker(907, TIMEOUT).await;
    assert!(
        marker.contains("\"error\""),
        "agent must receive an error response: {marker}"
    );
    assert!(
        !marker.contains("outcome"),
        "must NOT select any option (user intent must not invert): {marker}"
    );
    // 审计记录用户的实际决策（approve）——与 agent 侧结果诚实分离。
    let decided = h.audit_lines().iter().any(|v| {
        v["kind"] == "permission_decision"
            && v["payload"]["permission_decision"]["decision"] == "approve"
    });
    assert!(decided, "audit must record the user's approve decision");
    // 无崩溃：审批已消费（pending 清空）。
    assert!(
        h.wait_for_approval(Duration::from_millis(500))
            .await
            .is_none(),
        "approval must be consumed after resolve"
    );

    h.host.stop_all().await;
}

/// Minor 7（fix round）：prompt 投递给 **Stopping** 状态 agent → 诚实错误
/// （修复前无条件翻回 Running + Ok——CLI 会对已在关停的 agent 报告
/// "prompt accepted"，cosmetic race）。竞态窗口：常驻任务可能已退出并自
/// 移除 → `UnknownAgent` 同为诚实错误；两者皆可接受，唯 `Ok` 不可接受。
#[tokio::test]
async fn prompt_to_stopping_agent_is_rejected() {
    let h = Harness::new(true).await;
    let id = h.spawn("full").await;
    h.host.stop(&id).expect("stop dispatch");

    let result = h.host.prompt(&id, "too late");
    assert!(
        result.is_err(),
        "prompt to a stopping agent must be rejected, got {result:?}"
    );
    // 条目若仍在（常驻任务尚未退出），状态必须保持 Stopping（不得翻回）。
    if let Some(agent) = h.host.list().into_iter().find(|a| a.id == id) {
        assert!(
            matches!(agent.state, protocol::ipc::AgentStateDto::Stopping),
            "state must not flip back to Running: {:?}",
            agent.state
        );
    }

    h.host.stop_all().await;
}

// ---------------------------------------------------------------------------
// 3. FsWrite hold 回路
// ---------------------------------------------------------------------------

/// fs 场景：read（lib 自动履约）+ write（hold）→ pending（pane "-"，
/// command = 路径）→ resolve(Approve) → 宿主写盘（文件内容断言）→
/// `respond_fs_write(Ok)` → agent 收到（标记 resp-902）。
#[tokio::test]
async fn fs_write_held_then_approved_writes_file() {
    let h = Harness::new(true).await;
    let id = h.spawn("fs").await;
    h.host.prompt(&id, "go").expect("prompt dispatch");

    let approval = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("fs write approval should appear");
    // FsWrite 类：pane = "-"（诚实 N/A）；command = 目标路径。
    assert_eq!(approval.pane, "-", "FsWrite approval has no pane");
    assert!(
        approval.command.ends_with("out.txt"),
        "command = path: {}",
        approval.command
    );

    h.resolve(approval.id, ApprovalDecision::Approve).await;

    // 宿主履约写盘（bridge 不执行——载荷无内容）。
    let out_path = h.dir.join("out.txt");
    assert!(
        common::wait_until(|| out_path.exists(), TIMEOUT).await,
        "host must fulfill the write after approval"
    );
    assert_eq!(
        std::fs::read_to_string(&out_path).expect("read out.txt"),
        "fake wrote this"
    );
    // agent 收到成功应答（标记 resp-902 = 原始 result 行）。
    let marker = h.wait_for_marker(902, TIMEOUT).await;
    assert!(marker.contains("result"), "marker: {marker}");

    h.host.stop_all().await;
}

// ---------------------------------------------------------------------------
// 4. 断连清理（perm_exit：permission 后进程立即退出）
// ---------------------------------------------------------------------------

/// agent 死亡 → pending auto-reject（审计证据：Injection{decision:null} +
/// PermissionDecision{decision:"reject"}）+ 注册表移除（无孤儿）。
#[tokio::test]
async fn agent_death_auto_rejects_pending_and_cleans_registry() {
    let h = Harness::new(true).await;
    let id = h.spawn("perm_exit").await;
    h.host.prompt(&id, "go").expect("prompt dispatch");

    // agent 立即退出（码 3）→ 常驻任务观测 requests 关闭 → auto-reject +
    // 注册表移除。轮询注册表清空（auto-reject 经 bridge.resolve 写审计——
    // 先于 registry.remove，顺序确定）。
    assert!(
        common::wait_until(|| h.host.list().is_empty(), TIMEOUT).await,
        "registry must be cleaned after agent death"
    );
    assert!(
        h.bridge.lock().await.list_pending().is_empty(),
        "pending must be auto-rejected"
    );

    // 审计证据（文件即证据——无"pending 窗口"轮询竞态）：
    // pending Injection{decision:null} + auto-reject PermissionDecision{reject}。
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let lines = loop {
        let lines = h.audit_lines();
        let has_pending = lines.iter().any(|v| v["kind"] == "injection");
        let has_reject = lines.iter().any(|v| {
            v["kind"] == "permission_decision"
                && v["payload"]["permission_decision"]["decision"] == "reject"
        });
        if has_pending && has_reject {
            break lines;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "audit must record pending + auto-reject: {lines:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let pending = lines
        .iter()
        .find(|v| v["kind"] == "injection")
        .expect("pending injection record");
    assert_eq!(
        pending["payload"]["injection"]["decision"],
        Value::Null,
        "pending record decision = null"
    );
    assert_eq!(
        pending["payload"]["injection"]["command"],
        "echo T4B_EXIT_PROBE"
    );
    // auto-reject 决策记录携带被决策动作文本（action = 注入命令）。
    let reject = lines
        .iter()
        .find(|v| {
            v["kind"] == "permission_decision"
                && v["payload"]["permission_decision"]["decision"] == "reject"
        })
        .expect("auto-reject decision record");
    assert_eq!(
        reject["payload"]["permission_decision"]["action"],
        "echo T4B_EXIT_PROBE"
    );
}

// ---------------------------------------------------------------------------
// 5. Stop 树 kill（无孤儿）
// ---------------------------------------------------------------------------

/// `tree` 场景（孙进程 pid 文件）→ `host.stop` → 注册表移除 + 孙进程死亡
/// （AcpClient::shutdown 树 kill 复用——naive 直接子进程 kill 不覆盖孙进程）。
#[tokio::test]
async fn stop_terminates_process_tree() {
    let h = Harness::new(true).await;
    // tree 场景：fake-agent 派生孙进程并写 pid 文件。
    let pid_file = h.dir.join("grandchild.pid");
    let cli = AgentCli::Custom {
        command: common::fake_agent_bin().display().to_string(),
        args: vec![
            "tree".to_owned(),
            "--pid-file".to_owned(),
            pid_file.display().to_string(),
            "--fs-dir".to_owned(),
            h.dir.display().to_string(),
        ],
    };
    let id = h.host.spawn_agent(cli).await.expect("spawn tree agent").id;

    // 等孙进程 pid 落盘 + 存活确认。
    let grandchild = {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            if let Some(pid) = common::read_pid_file(&pid_file) {
                break pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pid file not written in time"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(
        common::pid_alive(grandchild),
        "grandchild must be alive before stop"
    );

    h.host.stop(&id).expect("stop dispatch");

    // 注册表移除（常驻任务退出 = shutdown 完成）。
    assert!(
        common::wait_until(|| h.host.list().is_empty(), TIMEOUT * 2).await,
        "registry must be cleaned after stop"
    );
    // 孙进程必须死（树 kill；naive kill 后它存活——T4A tree_kill 判别钉扎）。
    assert!(
        common::wait_until(|| !common::pid_alive(grandchild), TIMEOUT * 2).await,
        "grandchild {grandchild} must die after host stop (tree kill)"
    );
}

// ---------------------------------------------------------------------------
// 6/7. allow_injection 门（§9.5 语义延伸；FsWrite/Other 不受此门）
// ---------------------------------------------------------------------------

/// 无 flag：execute 类 permission **不创建**审批——agent 收 "injection
/// disabled" JSON-RPC 错误（标记文件 = 原始 error 行；agent 继续执行不挂起）。
#[tokio::test]
async fn allow_injection_gate_refuses_execute_permission() {
    let h = Harness::new(false).await;
    let id = h.spawn("prompt_permission").await;
    h.host.prompt(&id, "go").expect("prompt dispatch");

    // agent 收到拒绝应答（标记文件；错误 message 含 "injection disabled"）。
    let marker = h.wait_for_marker(905, TIMEOUT).await;
    assert!(
        marker.contains("injection disabled"),
        "gate refusal must reach agent: {marker}"
    );
    assert!(
        marker.contains("error"),
        "gate refusal is an error response: {marker}"
    );
    // 无审批创建（门在 bridge 之前——fail-closed 次序）。
    assert!(
        h.bridge.lock().await.list_pending().is_empty(),
        "gated permission must not create approval"
    );
    // 无注入。
    assert!(h.inputs.lock().unwrap().is_empty());

    h.host.stop_all().await;
}

/// 无 flag：非 execute（Other）类 permission **不受此门**——审批照创建
/// （session/new 后即发射，无需 prompt；kind 缺失 → Other 分类）。
#[tokio::test]
async fn other_kind_permission_not_gated() {
    let h = Harness::new(false).await;
    let id = h.spawn("permission").await;
    let _ = id;

    let approval = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("Other-class approval must be created without the flag");
    // Other 类：pane = "-"（诚实 N/A）；command = 描述（无 title/name/kind →
    // 兜底 "permission request"）。
    assert_eq!(approval.pane, "-");
    assert_eq!(approval.command, "permission request");

    // 决议可达（respond_permission 回路对 Other 类同样工作）。
    h.resolve(approval.id, ApprovalDecision::Approve).await;
    assert!(
        h.wait_for_approval(Duration::from_millis(500))
            .await
            .is_none(),
        "approval must be consumed after resolve"
    );

    h.host.stop_all().await;
}
