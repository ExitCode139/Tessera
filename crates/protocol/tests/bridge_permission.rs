//! T4B Step 1：bridge 泛化失败测试（RED first）——`PermissionAction` +
//! `request_permission` + 决策广播。
//!
//! 钉扎（brief Step 1 + controller 审计 kind 映射，基线 D10 三 kind 保持）：
//! - `request_permission(Inject)` 委托既有注入路径：pending 审计 =
//!   `Injection{decision:None}`、pane FIFO、resolve(approve) → `send_input`；
//! - `request_permission(FsWrite/Other)`：pending 审计 =
//!   `PermissionDecision{decision:None}`（**非** Injection kind——非终端注入）；
//!   resolve 即执行（无 pane 队列）：决策审计 `PermissionDecision{decision:Some}`
//!   与审批消费（二次 resolve → unknown id）；**bridge 不执行文件写**（载荷无
//!   内容——宿主经决策广播履约）；`send_input` 零调用；
//! - 决策广播：resolve 后订阅者收到 `(ApprovalId, ApprovalDecision)`（Inject 与
//!   非 Inject 同发——宿主据此 respond_permission / 写文件）；
//! - pending 摘要（`tess approve list`）：非 Inject 行 pane = `"-"`（诚实 N/A）、
//!   command = 动作描述（路径 / description）。
//!
//! mock 后端 + 临时审计文件模式与 `bridge.rs` 一致（真实行为，非 mock 自身）。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::ApprovalDecision;
use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{AgentSource, ApprovalBridge, PermissionAction};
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
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inputs.lock().unwrap().push((pane, text));
            Ok(())
        })
    }
}

fn source(agent: &str) -> AgentSource {
    AgentSource {
        agent: agent.to_owned(),
        session: Some("sess-acp-1".to_owned()),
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
    static NONCE: OnceLock<u128> = OnceLock::new();
    let nonce = *NONCE.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时钟不应回退到 epoch 之前")
            .as_nanos()
    });
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "tessera-t4b-{tag}-{}-{nonce:x}-{seq}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

fn read_jsonl(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("审计文件应存在 {}: {e}", path.display()))
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| panic!("JSONL 行非法 {line:?}: {e}"))
        })
        .collect()
}

fn bridge(panes: Vec<PaneId>, tag: &str) -> (ApprovalBridge, InputLog, PathBuf) {
    let path = temp_audit_path(tag);
    let (backend, inputs) = MockBackend::new(panes);
    (
        ApprovalBridge::new(Box::new(backend), AuditChainLog::open_file(&path).unwrap()),
        inputs,
        path,
    )
}

// ---------------------------------------------------------------------------
// 1. Inject 委托：与 request_injection 同路径（审计 kind / FIFO / 执行）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn request_permission_inject_uses_injection_audit_and_fifo() {
    let (mut bridge, inputs, path) = bridge(vec!["pane-1".to_owned()], "perm-inject");

    let id = bridge
        .request_permission(
            PermissionAction::Inject {
                pane: "pane-1".to_owned(),
                text: "echo hi\n".to_owned(),
            },
            source("pi-acp"),
        )
        .unwrap();

    // pending：无注入抵达后端。
    assert!(inputs.lock().unwrap().is_empty());
    // pending 审计 = Injection{decision:None}（基线 D10：Inject 类走 Injection kind）。
    let entries = read_jsonl(&path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["kind"], "injection");
    assert_eq!(
        entries[0]["payload"]["injection"]["command"], "echo hi\n",
        "Inject action audits as Injection payload"
    );
    assert_eq!(
        entries[0]["payload"]["injection"]["decision"],
        Value::Null,
        "pending record: decision = null"
    );
    assert_eq!(entries[0]["agent_id"], "pi-acp");
    assert_eq!(entries[0]["session_id"], "sess-acp-1");
    assert_eq!(entries[0]["pane_id"], "pane-1");

    // resolve(approve)：队首执行 → send_input；决策审计 PermissionDecision{approve}。
    bridge.resolve(id, ApprovalDecision::Approve).await.unwrap();
    assert_eq!(
        *inputs.lock().unwrap(),
        vec![("pane-1".to_owned(), "echo hi\n".to_owned())],
        "approved Inject must execute via backend"
    );
    let entries = read_jsonl(&path);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1]["kind"], "permission_decision");
    assert_eq!(
        entries[1]["payload"]["permission_decision"]["decision"],
        "approve"
    );

    let _ = std::fs::remove_file(&path);
}

/// `request_injection` 委托 `request_permission(Inject)`：审计形态与泛化路径
/// 逐字段一致（既有调用方零回归）。
#[tokio::test]
async fn request_injection_delegates_with_identical_audit() {
    let (mut bridge_a, _inputs_a, path_a) = bridge(vec!["p".to_owned()], "deleg-a");
    let (mut bridge_b, _inputs_b, path_b) = bridge(vec!["p".to_owned()], "deleg-b");

    bridge_a
        .request_injection("p".to_owned(), "cmd\n", source("mcp-agent"))
        .unwrap();
    bridge_b
        .request_permission(
            PermissionAction::Inject {
                pane: "p".to_owned(),
                text: "cmd\n".to_owned(),
            },
            source("mcp-agent"),
        )
        .unwrap();

    let a = read_jsonl(&path_a);
    let b = read_jsonl(&path_b);
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    // 除时间戳/哈希外逐字段一致（ts 秒级可能错开——只比身份与载荷字段）。
    for field in ["agent_id", "session_id", "pane_id", "kind"] {
        assert_eq!(a[0][field], b[0][field], "field {field} must match");
    }
    assert_eq!(
        a[0]["payload"]["injection"], b[0]["payload"]["injection"],
        "injection payload must match"
    );

    let _ = std::fs::remove_file(&path_a);
    let _ = std::fs::remove_file(&path_b);
}

// ---------------------------------------------------------------------------
// 2. FsWrite：pending = PermissionDecision{None}；resolve 即执行（无队列）；
//    bridge 不写文件（载荷无内容——宿主履约）；send_input 零调用。
// ---------------------------------------------------------------------------

#[tokio::test]
async fn request_permission_fs_write_pending_then_resolve() {
    let (mut bridge, inputs, path) = bridge(vec!["pane-1".to_owned()], "perm-fswrite");
    let target = PathBuf::from("/tmp/tessera-4b-fs/out.txt");

    let id = bridge
        .request_permission(
            PermissionAction::FsWrite {
                path: target.clone(),
            },
            source("opencode"),
        )
        .unwrap();

    // pending 审计 = PermissionDecision{decision:None}（非 Inject → 非 Injection kind）。
    let entries = read_jsonl(&path);
    assert_eq!(entries.len(), 1, "exactly one pending record");
    assert_eq!(entries[0]["kind"], "permission_decision");
    assert_eq!(
        entries[0]["payload"]["permission_decision"]["decision"],
        Value::Null,
        "pending record: decision = null"
    );
    assert_eq!(
        entries[0]["payload"]["permission_decision"]["approval_id"],
        id.as_u64(),
        "pending record carries the issued approval id"
    );
    assert_eq!(
        entries[0]["payload"]["permission_decision"]["action"],
        serde_json::Value::String(target.to_string_lossy().into_owned()),
        "action = target path"
    );
    assert_eq!(entries[0]["pane_id"], Value::Null, "no pane for FsWrite");

    // resolve(approve)：决策审计 + 消费（无 pane 队列——二次 resolve = unknown id）。
    bridge.resolve(id, ApprovalDecision::Approve).await.unwrap();
    let entries = read_jsonl(&path);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1]["kind"], "permission_decision");
    assert_eq!(
        entries[1]["payload"]["permission_decision"]["decision"],
        "approve"
    );

    // bridge 不执行文件写（内容不在载荷——宿主经广播履约）；终端注入零调用。
    assert!(
        inputs.lock().unwrap().is_empty(),
        "FsWrite resolve must NOT call send_input (bridge has no file-write mandate)"
    );
    assert!(
        !target.exists(),
        "bridge must not write the file itself (host fulfills on decision)"
    );
    let err = bridge
        .resolve(id, ApprovalDecision::Approve)
        .await
        .unwrap_err();
    assert!(
        err.contains("unknown approval id"),
        "FsWrite approval consumed on decision (no queue): {err}"
    );

    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn request_permission_other_reject_audits_and_consumes() {
    let (mut bridge, inputs, path) = bridge(vec!["pane-1".to_owned()], "perm-other");

    let id = bridge
        .request_permission(
            PermissionAction::Other {
                description: "fetch external data".to_owned(),
            },
            source("pi-acp"),
        )
        .unwrap();

    let entries = read_jsonl(&path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["kind"], "permission_decision");
    assert_eq!(
        entries[0]["payload"]["permission_decision"]["decision"],
        Value::Null
    );
    assert_eq!(
        entries[0]["payload"]["permission_decision"]["action"],
        "fetch external data"
    );

    bridge.resolve(id, ApprovalDecision::Reject).await.unwrap();
    let entries = read_jsonl(&path);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[1]["payload"]["permission_decision"]["decision"],
        "reject"
    );
    assert!(inputs.lock().unwrap().is_empty());

    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// 3. 决策广播：resolve → 订阅者收 (id, decision)；Inject 与非 Inject 同发。
// ---------------------------------------------------------------------------

#[tokio::test]
async fn decision_broadcast_fires_for_inject_and_non_inject() {
    let (mut bridge, _inputs, path) = bridge(vec!["pane-1".to_owned()], "perm-broadcast");
    let mut decisions = bridge.subscribe_decisions();

    let inject_id = bridge
        .request_permission(
            PermissionAction::Inject {
                pane: "pane-1".to_owned(),
                text: "cmd\n".to_owned(),
            },
            source("a"),
        )
        .unwrap();
    let fs_id = bridge
        .request_permission(
            PermissionAction::FsWrite {
                path: PathBuf::from("/tmp/x.txt"),
            },
            source("a"),
        )
        .unwrap();

    // 请求时不广播（仅决策时）。
    bridge
        .resolve(inject_id, ApprovalDecision::Approve)
        .await
        .unwrap();
    let (got_id, got_decision) =
        tokio::time::timeout(std::time::Duration::from_secs(2), decisions.recv())
            .await
            .expect("decision broadcast must arrive")
            .expect("channel open");
    assert_eq!(got_id, inject_id);
    assert_eq!(got_decision, ApprovalDecision::Approve);

    bridge
        .resolve(fs_id, ApprovalDecision::Reject)
        .await
        .unwrap();
    let (got_id, got_decision) =
        tokio::time::timeout(std::time::Duration::from_secs(2), decisions.recv())
            .await
            .expect("decision broadcast must arrive")
            .expect("channel open");
    assert_eq!(got_id, fs_id);
    assert_eq!(got_decision, ApprovalDecision::Reject);

    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// 4. pending 摘要：非 Inject 行 pane = "-"、command = 动作描述。
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pending_summaries_mark_non_inject_actions() {
    let (mut bridge, _inputs, path) = bridge(vec!["pane-1".to_owned()], "perm-summary");

    bridge
        .request_permission(
            PermissionAction::Inject {
                pane: "pane-1".to_owned(),
                text: "cmd\n".to_owned(),
            },
            source("a"),
        )
        .unwrap();
    bridge
        .request_permission(
            PermissionAction::FsWrite {
                path: PathBuf::from("/tmp/out.txt"),
            },
            source("a"),
        )
        .unwrap();
    bridge
        .request_permission(
            PermissionAction::Other {
                description: "switch mode".to_owned(),
            },
            source("a"),
        )
        .unwrap();

    let summaries = bridge.list_pending();
    assert_eq!(summaries.len(), 3);
    // id 升序 = 请求顺序。
    assert!(summaries[0].id < summaries[1].id && summaries[1].id < summaries[2].id);
    // Inject 行不变（pane + 命令文本）。
    assert_eq!(summaries[0].pane, "pane-1");
    assert_eq!(summaries[0].command, "cmd\n");
    // FsWrite 行：pane 诚实 N/A；command = 路径。
    assert_eq!(summaries[1].pane, "-");
    assert_eq!(summaries[1].command, "/tmp/out.txt");
    // Other 行：command = description。
    assert_eq!(summaries[2].pane, "-");
    assert_eq!(summaries[2].command, "switch mode");

    let _ = std::fs::remove_file(&path);
}
