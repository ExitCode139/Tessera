//! T9：`tess pane force-take`（用户强占）——接口层测试（进程内 [`tess::run`]
//! + 真实 [`IpcServer`] dispatch）。
//!
//! 钉扎（controller 继承项 4/7——R7 接口层）：
//! - `tess pane force-take <pane>` → IPC `PaneForceTake` → bridge 直通
//!   `LeaseGate::force_take`（holder = `"user"`——CLI 无身份，D14 用户
//!   优先级）；
//! - 无 gate 接线（普通 `serve` 路径——daemon 未接租约）→ 诚实错误
//!   （不伪造强占成功）。
//!
//! UI 层（真实二进制，R7 红线）见 `tests/cli_bin_lease.rs`；gate 语义本身
//! 见 `crates/protocol/tests/bridge_lease.rs` + `crates/tessd/src/lease.rs`。
//! harness 模式与 `tests/cli.rs` 相同（Drop abort owning task）。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{ApprovalBridge, LeaseError, LeaseGate};
use protocol::ipc::{IpcClient, IpcError, IpcServer, ServeOptions, ToolPolicy};
use session::{PaneId, SessionBackend};
use tess::{CliError, Command, PaneAction};

const TEST_AGENT: &str = "test-agent";

// ---------------------------------------------------------------------------
// mock 后端（与 tests/cli.rs 同模式）
// ---------------------------------------------------------------------------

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
        let inputs = Arc::clone(&self.inputs);
        Box::pin(async move {
            inputs.lock().unwrap().push((pane, text));
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// 测试 lease gate（记录 force_take + 持有者表；tess 不依赖 tessd——测试面
// 自备最小实现，与 daemon_lease.rs TestGate 同模式）
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TestGate {
    holders: Mutex<HashMap<PaneId, String>>,
    force_takes: Mutex<Vec<(PaneId, String)>>,
}

impl LeaseGate for TestGate {
    fn ensure(&self, pane: &str, holder: &str) -> Result<(), LeaseError> {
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
// 临时资源（唯一命名 + Drop 清理；EPERM 红线 = 每测试唯一端点/审计）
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

/// 测试 IPC 端点：unix = temp_dir 下专属子目录（bind_unix 0700 加固——
/// 共享 /tmp 在非属主用户下 EPERM；与 cli.rs/daemon_ui 同约定）；Windows =
/// 命名管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t9l-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t9l-{nonce}"))
    }
}

// ---------------------------------------------------------------------------
// harness：IpcServer（可选租约 gate 接线）+ IpcClient
// ---------------------------------------------------------------------------

struct Harness {
    socket_path: PathBuf,
    _server: tokio::task::JoinHandle<()>,
    _temp: TempFiles,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self._server.abort();
    }
}

/// 搭建：bind IPC server（mock 后端 + 审计，allow_injection=true）；
/// `gate = Some` → `serve_with_bridge` + `with_lease_gate`（daemon 生产
/// 接线形态）；`None` → 普通 `serve`（无租约强制）。
async fn setup(gate: Option<Arc<TestGate>>) -> (Harness, Option<Arc<TestGate>>) {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t9l-audit-{nonce}.jsonl"));

    let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
    let backend = MockBackend {
        inputs,
        panes: vec!["pane-1".into(), "pane-2".into()],
    };
    let audit = AuditChainLog::open_file(&audit_path).expect("open audit chain");

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = match &gate {
        Some(g) => {
            let bridge = Arc::new(tokio::sync::Mutex::new(ApprovalBridge::with_lease_gate(
                Box::new(backend),
                audit,
                Arc::clone(g) as Arc<dyn LeaseGate>,
            )));
            server
                .serve_with_bridge(
                    bridge,
                    ServeOptions {
                        tool_policy: ToolPolicy::new(true),
                        agent: TEST_AGENT.to_owned(),
                        scrollback: None,
                        index: None,
                        joint: None,
                        agents: None,
                        context: None,
                    },
                )
                .expect("serve IPC server (with bridge)")
        }
        None => server
            .serve(
                Box::new(backend),
                audit,
                ServeOptions {
                    tool_policy: ToolPolicy::new(true),
                    agent: TEST_AGENT.to_owned(),
                    scrollback: None,
                    index: None,
                    joint: None,
                    agents: None,
                    context: None,
                },
            )
            .expect("serve IPC server"),
    };

    // 预热握手（Windows 命名管道竞态防护——cli.rs 同约定）。
    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    ipc.hello().await.expect("warmup handshake");
    drop(ipc);

    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        if let Some(dir) = socket_path.parent() {
            temp.push(dir.to_path_buf());
        }
    }
    (
        Harness {
            socket_path,
            _server: server_handle,
            _temp: TempFiles(temp),
        },
        gate,
    )
}

// ---------------------------------------------------------------------------
// 钉扎
// ---------------------------------------------------------------------------

/// `tess pane force-take <pane>` → IPC PaneForceTake → bridge 直通 gate
/// （holder = "user"——CLI 无身份，D14 用户优先级）。
#[tokio::test]
async fn pane_force_take_dispatches_to_lease_gate() {
    let (h, gate) = setup(Some(Arc::new(TestGate::default()))).await;
    let gate = gate.expect("gate wired");
    tess::run(
        &h.socket_path,
        Command::Pane {
            action: PaneAction::ForceTake {
                pane: "pane-1".to_owned(),
            },
        },
    )
    .await
    .expect("force-take against lease-wired server must succeed");
    assert_eq!(
        gate.force_takes.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "user".to_owned())][..],
        "dispatch must call gate.force_take with the user holder"
    );
}

/// 无 gate 接线（普通 `serve` 路径）→ 诚实错误（不伪造强占成功）。
#[tokio::test]
async fn pane_force_take_without_gate_reports_error() {
    let (h, _none) = setup(None).await;
    let err = tess::run(
        &h.socket_path,
        Command::Pane {
            action: PaneAction::ForceTake {
                pane: "pane-1".to_owned(),
            },
        },
    )
    .await
    .expect_err("force-take without a lease gate must error");
    match err {
        CliError::Ipc(IpcError::Remote(msg)) => {
            assert!(msg.contains("lease"), "error must mention lease: {msg}");
        }
        other => panic!("expected Remote ipc error, got {other:?}"),
    }
}

/// 守护进程缺席 → Connect 错误（与其他子命令同一约定）。
#[tokio::test]
async fn pane_force_take_without_daemon_maps_to_connect_error() {
    let dead = test_socket_path(&format!("unreachable-{}", unique_nonce()));
    let err = tess::run(
        &dead,
        Command::Pane {
            action: PaneAction::ForceTake {
                pane: "pane-1".to_owned(),
            },
        },
    )
    .await
    .expect_err("daemon absent must map to Connect");
    assert!(matches!(err, CliError::Connect(_, _)), "actual: {err:?}");
}
