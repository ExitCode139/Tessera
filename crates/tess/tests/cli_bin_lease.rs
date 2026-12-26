//! T9：`tess pane force-take`（用户强占）——**UI 层**测试（R7 红线：启动
//! **真实二进制**；controller 继承项 4——新增 CLI 子命令须有 UI 层测试：
//! 子命令解析 + dispatch + 调用 force_take）。
//!
//! 钉扎：
//! - `tess pane force-take <pane>`（真实二进制）→ IPC dispatch → gate.
//!   force_take("user")；exit 0 + stdout 报告 pane；
//! - usage：`tess pane force-take`（缺 pane）/ `tess pane`（无子命令）→
//!   exit 2（clap 惯例——与 cli_bin.rs 同契约）。
//!
//! harness 模式与 `tests/cli_bin.rs` 相同（测试进程内 IpcServer + 真实
//! 二进制连接；spawn_blocking 运行二进制）。接口层见 `tests/cli_lease.rs`。

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use assert_cmd::Command as AssertCommand;
use protocol::audit_v2::AuditChainLog;
use protocol::bridge::{ApprovalBridge, LeaseError, LeaseGate};
use protocol::ipc::{IpcClient, IpcServer, ServeOptions, ToolPolicy};
use session::{PaneId, SessionBackend};

const TEST_AGENT: &str = "test-agent";

/// 真实 `tess` 二进制。
fn tess() -> AssertCommand {
    AssertCommand::cargo_bin("tess").expect("tess 二进制应可定位")
}

// ---------------------------------------------------------------------------
// mock 后端 + 测试 gate（与 cli_lease.rs 同模式）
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
// 临时资源 + harness（cli_bin.rs 同模式）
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
            .join(format!("tessera-t9lb-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t9lb-{nonce}"))
    }
}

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

/// 搭建：租约 gate 接线的 IpcServer（`serve_with_bridge`——daemon 生产
/// 接线形态；真实二进制经 IPC 连接）。
async fn setup_with_lease() -> (Harness, Arc<TestGate>) {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t9lb-audit-{nonce}.jsonl"));

    let inputs: InputLog = Arc::new(Mutex::new(Vec::new()));
    let backend = MockBackend {
        inputs,
        panes: vec!["pane-1".into(), "pane-2".into()],
    };
    let gate = Arc::new(TestGate::default());
    let bridge = Arc::new(tokio::sync::Mutex::new(ApprovalBridge::with_lease_gate(
        Box::new(backend),
        AuditChainLog::open_file(&audit_path).expect("open audit chain"),
        Arc::clone(&gate) as Arc<dyn LeaseGate>,
    )));

    let server = IpcServer::bind(&socket_path).expect("bind IPC 端点");
    let server_handle = server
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
        .expect("serve IPC server");

    // 预热握手（Windows 命名管道竞态防护——cli_bin.rs 同约定）。
    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    ipc.hello().await.expect("warmup handshake");
    drop(ipc);

    let mut temp = vec![audit_path];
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

/// 在 spawn_blocking 中运行二进制（测试线程不阻塞 runtime——cli_bin.rs
/// 同模式）。
fn run_binary(args: &[String]) -> std::io::Result<std::process::Output> {
    let mut cmd = tess();
    cmd.args(args);
    cmd.output()
}

// ---------------------------------------------------------------------------
// 钉扎
// ---------------------------------------------------------------------------

/// usage：`tess pane force-take`（缺 pane 参数）→ exit 2（clap）。
#[test]
fn pane_force_take_missing_pane_is_usage_error() {
    tess()
        .args(["pane", "force-take"])
        .assert()
        .failure()
        .code(2);
}

/// usage：`tess pane`（无子命令）→ exit 2（clap）。
#[test]
fn pane_subcommand_without_action_is_usage_error() {
    tess().args(["pane"]).assert().failure().code(2);
}

/// UI 层端到端：真实二进制 `tess pane force-take <pane>` → IPC dispatch →
/// gate.force_take("user")；exit 0 + stdout 报告 pane。
#[tokio::test]
async fn pane_force_take_end_to_end_via_binary() {
    let (h, gate) = setup_with_lease().await;
    let args = vec![
        "--socket".to_owned(),
        h.socket_path
            .to_str()
            .expect("socket 路径应为 UTF-8")
            .to_owned(),
        "pane".to_owned(),
        "force-take".to_owned(),
        "pane-1".to_owned(),
    ];
    let out = tokio::task::spawn_blocking(move || run_binary(&args))
        .await
        .expect("spawn_blocking")
        .expect("二进制应可启动");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("pane-1"),
        "stdout should report the pane: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(
        gate.force_takes.lock().unwrap().as_slice(),
        &[("pane-1".to_owned(), "user".to_owned())][..],
        "binary must dispatch force-take to the lease gate with user holder"
    );
}
