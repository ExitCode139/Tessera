//! T9 Step 1：bridge 注入前租约检查失败测试（RED first）——D14/M3 的
//! bridge 接线面（`LeaseGate` + `RequestError` + `force_take_lease`）。
//!
//! 钉扎（controller 继承项 2 + brief Step 1）：
//! - **注入前租约检查**：`request_permission(Inject)` 在审计/入队**之前**经
//!   `LeaseGate::ensure` 检查——他人持有 → 拒绝（`RequestError::Lease`）：
//!   无 pending 审批、无 Injection pending 审计、**拒绝事件写 ToolCall 审计**
//!   （与 ipc allow_injection 拒绝臂同一 P4 次序）；
//! - 空闲 pane → acquire（审批创建 + gate 记录持有）；当前持有者 → 放行（续租）；
//! - **force_take**（用户强占，D14 用户 > 持有者）：经 bridge 直通 gate；
//!   无 gate → 诚实错误；
//! - **FsWrite/Other 不受租约门**（非 pane 注入——租约仅 Inject）；
//! - **无 gate 接线**（`ApprovalBridge::new`——serve()/测试便利路径）：既有
//!   行为原样（审批照创建；租约强制 = 接线决策，daemon 生产路径恒接线）；
//! - 安全不变量保持：拒绝路径**绝不**触达后端（零 send_input）。
//!
//! mock 后端 + 临时审计文件模式与 `bridge_permission.rs` 一致。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{
    AgentSource, ApprovalBridge, LeaseError, LeaseGate, PermissionAction, RequestError,
};
use serde_json::Value;
use session::{PaneId, SessionBackend};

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
        let inputs = Arc::clone(&self.inputs);
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            inputs.lock().unwrap().push((pane, text));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// 测试 gate：最小 LeaseGate 实现（pane → holder 表 + force_take 记录）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TestGate {
    holders: Mutex<HashMap<PaneId, String>>,
    force_takes: Mutex<Vec<(PaneId, String)>>,
    ensures: AtomicUsize,
}

impl TestGate {
    fn with_holder(pane: &str, holder: &str) -> Self {
        let gate = Self::default();
        gate.holders
            .lock()
            .unwrap()
            .insert(pane.to_owned(), holder.to_owned());
        gate
    }
}

impl LeaseGate for TestGate {
    fn ensure(&self, pane: &str, holder: &str) -> Result<(), LeaseError> {
        self.ensures.fetch_add(1, Ordering::SeqCst);
        let mut holders = self.holders.lock().unwrap();
        match holders.get(pane) {
            None => {
                holders.insert(pane.to_owned(), holder.to_owned());
                Ok(())
            }
            Some(h) if h == holder => Ok(()),
            Some(h) => Err(LeaseError::Held { holder: h.clone() }),
        }
    }

    fn force_take(&self, pane: &str, holder: &str) {
        self.force_takes
            .lock()
            .unwrap()
            .push((pane.to_owned(), holder.to_owned()));
        self.holders
            .lock()
            .unwrap()
            .insert(pane.to_owned(), holder.to_owned());
    }
}

// ---------------------------------------------------------------------------
// 临时审计文件（真实磁盘，读回 JSONL 断言；EPERM 红线 = 唯一命名）
// ---------------------------------------------------------------------------

fn temp_audit_path(tag: &str) -> PathBuf {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    static NONCE_NS: OnceLock<u128> = OnceLock::new();
    let nonce = *NONCE_NS.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟不应回退到 epoch 之前")
            .as_nanos()
    });
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "tessera-t9l-{tag}-{}-{nonce:x}-{seq}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn read_jsonl(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("审计文件应存在 {}: {e}", path.display()))
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| panic!("JSONL 行非法 {line:?}: {e}"))
        })
        .collect()
}

fn source(agent: &str) -> AgentSource {
    AgentSource {
        agent: agent.to_owned(),
        session: Some("sess-lease-1".to_owned()),
    }
}

fn inject(pane: &str, text: &str) -> PermissionAction {
    PermissionAction::Inject {
        pane: pane.to_owned(),
        text: text.to_owned(),
    }
}

/// bridge + gate + 审计路径 + 输入记录（每测试唯一）。
struct Fixture {
    bridge: ApprovalBridge,
    audit_path: PathBuf,
    inputs: InputLog,
}

impl Fixture {
    fn new(gate: Option<Arc<TestGate>>) -> Self {
        let (backend, inputs) = MockBackend::new(vec!["pane-1".to_owned()]);
        let audit_path = temp_audit_path("bridge-lease");
        let audit = AuditChainLog::open_file(&audit_path).expect("open audit chain");
        let bridge = match &gate {
            Some(g) => ApprovalBridge::with_lease_gate(
                Box::new(backend),
                audit,
                Arc::clone(g) as Arc<dyn LeaseGate>,
            ),
            None => ApprovalBridge::new(Box::new(backend), audit),
        };
        Self {
            bridge,
            audit_path,
            inputs,
        }
    }

    fn audit_lines(&self) -> Vec<Value> {
        read_jsonl(&self.audit_path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.audit_path);
    }
}

// ---------------------------------------------------------------------------
// 1. 注入前租约检查：他人持有 → 拒绝（无审批、无注入、拒绝审计在案）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inject_denied_when_lease_held_by_other_agent() {
    let gate = Arc::new(TestGate::with_holder("pane-1", "agent-a"));
    let mut f = Fixture::new(Some(Arc::clone(&gate)));

    let err = f
        .bridge
        .request_permission(inject("pane-1", "echo hi"), source("agent-b"))
        .expect_err("agent-b must be denied while agent-a holds pane-1");
    assert!(
        matches!(&err, RequestError::Lease(LeaseError::Held { holder }) if holder == "agent-a"),
        "denial must carry the holder identity: {err:?}"
    );

    // 无 pending 审批（拒绝 = 未创建）。
    assert!(
        f.bridge.list_pending().is_empty(),
        "denial must not create approval"
    );
    // 安全不变量：拒绝路径零注入（后端零调用）。
    assert!(
        f.inputs.lock().unwrap().is_empty(),
        "denial must not inject"
    );
    // 审计：无 Injection pending 记录；拒绝事件 = ToolCall 记录（P4 次序，
    // 与 ipc allow_injection 拒绝臂一致）。
    let lines = f.audit_lines();
    assert!(
        !lines.iter().any(|v| v["kind"] == "injection"),
        "denial must not write a pending injection record: {lines:?}"
    );
    let denial = lines
        .iter()
        .find(|v| v["kind"] == "tool_call")
        .expect("denial must write a tool_call audit record");
    assert_eq!(
        denial["payload"]["tool_call"]["tool"],
        "terminal.send_input"
    );
    assert_eq!(
        denial["agent_id"], "agent-b",
        "denial attributed to requester"
    );
    assert_eq!(denial["pane_id"], "pane-1");
}

// ---------------------------------------------------------------------------
// 2. 空闲 pane → acquire + 审批创建；当前持有者 → 放行（续租路径）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inject_on_free_pane_acquires_lease_and_creates_approval() {
    let gate = Arc::new(TestGate::default());
    let mut f = Fixture::new(Some(Arc::clone(&gate)));

    let id = f
        .bridge
        .request_permission(inject("pane-1", "echo hi"), source("agent-a"))
        .expect("holder-free acquire must succeed");
    assert!(id.as_u64() >= 1);
    // gate 记录了 acquire（持有者 = 请求方）。
    assert_eq!(
        gate.holders.lock().unwrap().get("pane-1"),
        Some(&"agent-a".to_owned())
    );
    // 审批创建（pending + Injection pending 审计）。
    assert_eq!(f.bridge.list_pending().len(), 1);
    let lines = f.audit_lines();
    assert!(lines.iter().any(|v| v["kind"] == "injection"));
}

#[tokio::test]
async fn inject_by_current_holder_is_allowed() {
    let gate = Arc::new(TestGate::with_holder("pane-1", "agent-a"));
    let mut f = Fixture::new(Some(Arc::clone(&gate)));

    // 当前持有者再请求 → 放行（ensure 续租语义——gate 侧 Ok）。
    f.bridge
        .request_permission(inject("pane-1", "echo again"), source("agent-a"))
        .expect("current holder must pass the lease gate");
    assert_eq!(f.bridge.list_pending().len(), 1);
}

// ---------------------------------------------------------------------------
// 3. force_take（用户强占）：经 bridge 直通 gate；无 gate → 诚实错误
// ---------------------------------------------------------------------------

#[tokio::test]
async fn force_take_via_bridge_denies_previous_holder() {
    let gate = Arc::new(TestGate::with_holder("pane-1", "agent-a"));
    let mut f = Fixture::new(Some(Arc::clone(&gate)));

    f.bridge
        .force_take_lease("pane-1".to_owned(), "user")
        .expect("force-take with gate wired");
    assert_eq!(
        gate.force_takes.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "user".to_owned())][..],
        "gate must receive the force-take"
    );
    // 原持有者此后再请求 → 拒绝（Held{user}——D14 用户 > 持有者）。
    let err = f
        .bridge
        .request_permission(inject("pane-1", "echo hi"), source("agent-a"))
        .expect_err("previous holder must be denied after force-take");
    assert!(
        matches!(&err, RequestError::Lease(LeaseError::Held { holder }) if holder == "user"),
        "{err:?}"
    );
}

#[tokio::test]
async fn force_take_without_gate_reports_error() {
    let mut f = Fixture::new(None);
    let err = f
        .bridge
        .force_take_lease("pane-1".to_owned(), "user")
        .expect_err("force-take without gate must error honestly");
    assert!(
        err.contains("lease"),
        "error must mention the lease gate: {err}"
    );
}

// ---------------------------------------------------------------------------
// 4. FsWrite/Other 不受租约门（非 pane 注入）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fs_write_unaffected_by_lease_gate() {
    let gate = Arc::new(TestGate::with_holder("pane-1", "agent-a"));
    let mut f = Fixture::new(Some(Arc::clone(&gate)));

    // FsWrite 无 pane → 租约检查不适用（gate 零 ensure）。
    f.bridge
        .request_permission(
            PermissionAction::FsWrite {
                path: "/tmp/t9-lease".into(),
            },
            source("agent-b"),
        )
        .expect("FsWrite must bypass the pane lease gate");
    assert_eq!(gate.ensures.load(Ordering::SeqCst), 0);
    assert_eq!(f.bridge.list_pending().len(), 1);
}

#[tokio::test]
async fn other_action_unaffected_by_lease_gate() {
    let gate = Arc::new(TestGate::with_holder("pane-1", "agent-a"));
    let mut f = Fixture::new(Some(Arc::clone(&gate)));

    f.bridge
        .request_permission(
            PermissionAction::Other {
                description: "t9 probe".to_owned(),
            },
            source("agent-b"),
        )
        .expect("Other must bypass the pane lease gate");
    assert_eq!(gate.ensures.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// 5. 无 gate 接线（ApprovalBridge::new）：既有行为原样（接线决策记录）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_gate_wired_keeps_existing_injection_behavior() {
    let mut f = Fixture::new(None);
    // 无 gate → 无租约强制（serve()/测试便利路径；daemon 生产路径恒接线
    // with_lease_gate——见 bridge 模块文档与 task-9-report）。
    f.bridge
        .request_permission(inject("pane-1", "echo hi"), source("agent-a"))
        .expect("no-gate bridge must keep existing behavior");
    assert_eq!(f.bridge.list_pending().len(), 1);
}
