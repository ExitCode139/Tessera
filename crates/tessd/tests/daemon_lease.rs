//! T9 Step 1：agent 宿主级 × pane 租约集成测试（`daemon_lease.rs`，
//! host-level integration——进程内 harness，**非进程级 e2e**：无 tessd
//! daemon 进程、无 IPC socket；socket 臂钉扎见 tess 侧 cli 测试）。
//!
//! 钉扎（brief Step 1「双 agent 同 pane」+ D14/M3 语义，宿主级集成层）：
//! 1. **双 agent 同 pane 串行**：agent-a（custom-1）prompt → execute 类
//!    permission → bridge 租约检查 acquire（pane-1）→ 审批创建；agent-b
//!    （custom-2）随后 prompt → permission → **拒绝**（Held{custom-1}——
//!    诚实错误应答含持有者 + force-take 提示；无第二审批；零注入）。
//! 2. **租约过期释放 → 第二 agent 获取**：短 TTL（300ms）适配器——a 持有
//!    审批后过期，b 的 permission 经 ensure 重新 acquire → 审批创建；
//!    **过期不作废既有 pending**（用户决策优先级——a 的审批仍可批准 →
//!    注入落地）。
//! 3. **用户强占接管**：force_take(user) 立即生效——b 的请求被拒
//!    （Held{user}）；**既有 pending 审批仍可经用户批准执行**（D14：
//!    用户 > 租约持有者 > 其他 agent——用户的 approve 决策即用户意志，
//!    注入执行）。
//!
//! harness：daemon_agent.rs 同模式（真实 ApprovalBridge + 真实 AgentHost +
//! fake-agent 子进程），增量 = bridge 经 `with_lease_gate` 接线
//! [`LeaseGateAdapter`]（TTL 可配置）+ **每 agent 独立 fs 目录**（标记文件
//! 隔离——两 agent 同发 905 号 permission）。EPERM 红线 = 每测试唯一临时
//! 目录（`common::temp_dir`）；**无 IPC/socket 绑定**（进程内 harness——
//! socket 臂钉扎见 tess tests/cli_bin.rs）。

mod common;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use protocol::ApprovalDecision;
use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{ApprovalBridge, LeaseGate, PendingApprovalSummary};
use session::{PaneId, SessionBackend};
use tessd::agent_host::{AgentCli, AgentHost};
use tessd::lease::LeaseGateAdapter;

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

/// 测试夹具：bridge（mock 后端 + 真实审计 + **租约 gate 接线**）+ AgentHost
/// + 每测试唯一临时目录（每 agent 独立 fs 子目录——标记文件隔离）。
struct Harness {
    host: AgentHost,
    bridge: Arc<tokio::sync::Mutex<ApprovalBridge>>,
    leases: Arc<LeaseGateAdapter>,
    inputs: InputLog,
    dir: PathBuf,
}

impl Harness {
    async fn new(ttl: Duration) -> Self {
        let dir = common::temp_dir("lease");
        let (backend, inputs) = MockBackend::new(vec!["pane-1".to_owned()]);
        let leases = Arc::new(LeaseGateAdapter::new(ttl));
        let bridge = Arc::new(tokio::sync::Mutex::new(ApprovalBridge::with_lease_gate(
            Box::new(backend),
            AuditChainLog::open_file(dir.join("audit.jsonl")).expect("open audit chain"),
            Arc::clone(&leases) as Arc<dyn LeaseGate>,
        )));
        let host = AgentHost::new(Arc::clone(&bridge), true);
        Self {
            host,
            bridge,
            leases,
            inputs,
            dir,
        }
    }

    /// fake-agent CLI（Custom；`--fs-dir` = 每 agent 独立子目录——两 agent
    /// 同发 905 号 permission 时标记文件不冲突；EPERM 红线 = 每测试唯一目录）。
    fn fake_cli(&self, scenario: &str, slot: &str) -> AgentCli {
        let fs_dir = self.dir.join(slot);
        std::fs::create_dir_all(&fs_dir).expect("create agent fs dir");
        AgentCli::Custom {
            command: common::fake_agent_bin().display().to_string(),
            args: vec![
                scenario.to_owned(),
                "--fs-dir".to_owned(),
                fs_dir.display().to_string(),
            ],
        }
    }

    /// spawn agent（expect 失败 = 宿主启动路径回归）。
    async fn spawn(&self, scenario: &str, slot: &str) -> String {
        let cli = self.fake_cli(scenario, slot);
        self.host
            .spawn_agent(cli)
            .await
            .unwrap_or_else(|e| panic!("spawn {scenario} agent ({slot}): {e}"))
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

    /// 轮询指定 agent 的 pending 审批（id 升序首个匹配）。
    async fn wait_for_approval_of(
        &self,
        agent: &str,
        timeout: Duration,
    ) -> Option<PendingApprovalSummary> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let pending = self.bridge.lock().await.list_pending();
            if let Some(hit) = pending.iter().find(|a| a.agent == agent) {
                return Some(hit.clone());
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
            .expect("resolve must succeed");
    }

    /// fake-agent 标记文件（`resp-<id>.txt` = 原始应答行；每 agent 独立
    /// fs 目录）——轮询等待（应答落 agent → 写标记是异步序列）。
    async fn wait_for_marker(&self, slot: &str, id: i64, timeout: Duration) -> String {
        let path = self.dir.join(slot).join(format!("resp-{id}.txt"));
        assert!(
            common::wait_until(|| path.exists(), timeout).await,
            "marker {slot}/resp-{id} must appear (agent received response)"
        );
        std::fs::read_to_string(&path).expect("read marker")
    }
}

const TIMEOUT: Duration = Duration::from_secs(15);
const LONG_TTL: Duration = Duration::from_secs(60);
/// 过期测试用短 TTL（D14 超时自动释放——真实时钟 + sleep）。
const SHORT_TTL: Duration = Duration::from_millis(300);

// ---------------------------------------------------------------------------
// 1. 双 agent 同 pane：第一持有 → 第二拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dual_agent_same_pane_second_denied_while_first_holds() {
    let h = Harness::new(LONG_TTL).await;

    // agent-a（custom-1）prompt → permission → acquire pane-1 → 审批创建。
    let id_a = h.spawn("prompt_permission", "a").await;
    assert_eq!(id_a, "custom-1");
    h.host.prompt(&id_a, "go").expect("prompt a");
    let approval = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("agent-a approval must appear (acquires pane lease)");
    assert_eq!(approval.pane, "pane-1");
    assert_eq!(approval.agent, "custom-1");
    assert_eq!(
        h.leases.holder("pane-1").as_deref(),
        Some("custom-1"),
        "agent-a must hold the pane lease"
    );

    // agent-b（custom-2）随后 prompt → permission → 拒绝（Held{custom-1}）。
    let id_b = h.spawn("prompt_permission", "b").await;
    assert_eq!(id_b, "custom-2");
    h.host.prompt(&id_b, "go").expect("prompt b");
    // agent-b 收到诚实错误应答（标记文件 = 原始应答行：error + 持有者 + 提示）。
    let marker = h.wait_for_marker("b", 905, TIMEOUT).await;
    assert!(
        marker.contains("\"error\""),
        "agent-b must receive an error response: {marker}"
    );
    assert!(
        marker.contains("custom-1"),
        "error must name the lease holder: {marker}"
    );
    assert!(
        marker.contains("force-take"),
        "error must carry the user force-take hint (D14): {marker}"
    );
    // 无第二审批（仅 agent-a 的）。
    let pending = h.bridge.lock().await.list_pending();
    assert_eq!(
        pending.len(),
        1,
        "denial must not create an approval: {pending:?}"
    );
    assert_eq!(pending[0].agent, "custom-1");
    // 零注入（拒绝路径不触达后端）。
    assert!(
        h.inputs.lock().unwrap().is_empty(),
        "denial must not inject"
    );

    h.host.stop_all().await;
}

// ---------------------------------------------------------------------------
// 2. 租约过期释放 → 第二 agent 获取；既有 pending 不被过期作废
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lease_expiry_allows_second_agent_to_acquire() {
    let h = Harness::new(SHORT_TTL).await;

    // agent-a 获取租约 + 审批（短 TTL 300ms）。
    let id_a = h.spawn("prompt_permission", "a").await;
    h.host.prompt(&id_a, "go").expect("prompt a");
    let approval_a = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("agent-a approval must appear");
    assert_eq!(h.leases.holder("pane-1").as_deref(), Some("custom-1"));

    // 等待租约过期（真实时钟——D14 超时自动释放；惰性：acquire 侧过期视为空闲）。
    tokio::time::sleep(Duration::from_millis(450)).await;

    // agent-b 的 permission → ensure 重新 acquire → 审批创建。
    let id_b = h.spawn("prompt_permission", "b").await;
    h.host.prompt(&id_b, "go").expect("prompt b");
    let approval_b = h
        .wait_for_approval_of("custom-2", TIMEOUT)
        .await
        .expect("agent-b must acquire after expiry");
    assert_eq!(approval_b.pane, "pane-1");
    assert_eq!(
        h.leases.holder("pane-1").as_deref(),
        Some("custom-2"),
        "agent-b must hold the lease after acquiring"
    );

    // 过期**不作废**既有 pending：agent-a 的审批仍可批准 → 注入落地
    // （用户决策优先级——lease 门控请求时刻，非用户决议执行时刻）。
    h.resolve(approval_a.id, ApprovalDecision::Approve).await;
    assert!(
        common::wait_until(
            || h.inputs
                .lock()
                .unwrap()
                .contains(&("pane-1".to_owned(), "echo T4B_PROBE".to_owned())),
            TIMEOUT
        )
        .await,
        "user-approved pending injection must still execute: {:?}",
        h.inputs.lock().unwrap()
    );

    h.host.stop_all().await;
}

// ---------------------------------------------------------------------------
// 3. 用户强占接管：立即生效；既有 pending 仍可经用户批准执行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn force_take_blocks_holder_but_user_approval_still_executes() {
    let h = Harness::new(LONG_TTL).await;

    // agent-a 持有租约 + 审批。
    let id_a = h.spawn("prompt_permission", "a").await;
    h.host.prompt(&id_a, "go").expect("prompt a");
    let approval_a = h
        .wait_for_approval(TIMEOUT)
        .await
        .expect("agent-a approval must appear");
    assert_eq!(h.leases.holder("pane-1").as_deref(), Some("custom-1"));

    // 用户强占（D14：用户 > 租约持有者——立即生效）。
    LeaseGate::force_take(&*h.leases, "pane-1", "user");
    assert_eq!(h.leases.holder("pane-1").as_deref(), Some("user"));

    // agent-b 的请求 → 拒绝（Held{user}——强占立即对后续请求生效）。
    let id_b = h.spawn("prompt_permission", "b").await;
    h.host.prompt(&id_b, "go").expect("prompt b");
    let marker = h.wait_for_marker("b", 905, TIMEOUT).await;
    assert!(
        marker.contains("\"error\""),
        "agent-b must be denied: {marker}"
    );
    assert!(
        marker.contains("user"),
        "denial must name the new holder: {marker}"
    );

    // 既有 pending（agent-a）仍可经用户批准执行——force_take 门控**后续
    // 请求**，用户的 approve 决策即用户意志（优先级用户 > 持有者）。
    h.resolve(approval_a.id, ApprovalDecision::Approve).await;
    assert!(
        common::wait_until(
            || h.inputs
                .lock()
                .unwrap()
                .contains(&("pane-1".to_owned(), "echo T4B_PROBE".to_owned())),
            TIMEOUT
        )
        .await,
        "user-approved pending must execute after force-take: {:?}",
        h.inputs.lock().unwrap()
    );

    h.host.stop_all().await;
}
