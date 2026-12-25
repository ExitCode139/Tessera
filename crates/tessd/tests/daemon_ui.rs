//! `tessd daemon` UI 层测试（R7 红线：启动**真实二进制**）。
//!
//! T9 Step 0 验收（brief 行 79-83，无需真实 agent）：
//! 1. daemon 启动 → IPC 监听（unix socket 0600 / Windows 命名管道）；
//! 2. `tess status` → `daemon: running`；`tess sessions` → pane 列表
//!    （PtyBackend spawn 的会话）；
//! 3. `tessd mcp` → Hello 握手成功 → 工具注册（allow_injection=false →
//!    只读工具集；=true → 含 `terminal.send_input`，仍经审批）；
//! 4. 重复启动 daemon → "already running" 清晰错误。
//!
//! 附加钉扎（安全不变量 + 审批闭环，无真实 agent）：
//! - daemon stdout 保持为空（运营日志只走 stderr——全局约束）；
//! - MCP `terminal.send_input`（--allow-injection daemon）→ pending 审批 →
//!   `tess approve <id> no` → rejected + 零注入（审批中介的端到端证据；
//!   注入执行机制属 T7/T8 mock 后端钉扎范围）。
//!
//! **hermetic（CI 红线）**：每个测试唯一 socket/管道路径（`--socket` 覆盖）、
//! 唯一临时审计/stdout/stderr 文件；Drop 清理（kill daemon + 删文件）；
//! 不依赖预运行 daemon；无 tmux/zsh（PtyBackend：unix `/bin/sh` 或
//! `$SHELL`、Windows `$COMSPEC`——daemon 内部选择，测试不感知）。
//!
//! 进程管理：daemon/mcp 子进程用 std::process（Drop 同步 kill+wait，无
//! 僵尸）；就绪探测用 protocol::ipc::IpcClient（异步，#[tokio::test]）；
//! 一次性 `tess` 调用用 assert_cmd + predicates（与 tess/tests/cli_bin.rs
//! 同模式；许可 MIT/Apache-2.0，T8 添加时已核验——workspace 既有版本）。

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use assert_cmd::Command as AssertCommand;
use predicates::prelude::*;
use protocol::ipc::IpcClient;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// 二进制定位
// ---------------------------------------------------------------------------

fn tessd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tessd"))
}

/// `tess` 二进制 = tessd 同目录 sibling（`cargo test --workspace` 构建全部
/// member；单独 `-p tessd` 未构建 tess 时给出清晰错误）。
fn tess_bin() -> PathBuf {
    let tessd = tessd_bin();
    let tess = tessd.with_file_name(if cfg!(windows) { "tess.exe" } else { "tess" });
    assert!(
        tess.exists(),
        "tess 二进制应已构建（cargo test --workspace 构建全部 member）：{}",
        tess.display()
    );
    tess
}

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 protocol/tests 同模式）
// ---------------------------------------------------------------------------

fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（避免 bind_unix 对共享
/// /tmp 的 0700 加固副作用——hermetic）+ 唯一 socket 文件；Windows = 命名
/// 管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t9u-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t9u-{nonce}"))
    }
}

fn temp_path(nonce: &str, suffix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("tessera-t9u-{nonce}.{suffix}"))
}

// ---------------------------------------------------------------------------
// daemon 子进程（真实二进制；Drop 同步清理）
// ---------------------------------------------------------------------------

struct DaemonProc {
    child: Child,
    socket_path: PathBuf,
    audit_path: PathBuf,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
}

impl Drop for DaemonProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for path in [&self.audit_path, &self.stdout_path, &self.stderr_path] {
            let _ = std::fs::remove_file(path);
        }
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.socket_path);
            // 专属 socket 目录（bind_unix 0700 加固）一并清理。
            if let Some(dir) = self.socket_path.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
}

impl DaemonProc {
    fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn stdout_text(&self) -> String {
        std::fs::read_to_string(&self.stdout_path).unwrap_or_default()
    }
}

/// spawn 真实 `tessd daemon`（`--socket`/`--audit-log` 覆盖 → hermetic 端点；
/// stdout/stderr 捕获到唯一临时文件——stdout 空断言 + 失败诊断）。
fn spawn_daemon_on(socket_path: &Path, nonce: &str, extra: &[&str]) -> DaemonProc {
    let audit_path = temp_path(nonce, "jsonl");
    let stdout_path = temp_path(nonce, "out");
    let stderr_path = temp_path(nonce, "err");
    let socket = socket_path.to_str().expect("socket 路径应为 UTF-8");
    let audit = audit_path.to_str().expect("audit 路径应为 UTF-8");

    let mut cmd = Command::new(tessd_bin());
    cmd.args(["--socket", socket, "--audit-log", audit]);
    cmd.arg("daemon");
    // 子命令级 flag（如 `--allow-injection`）须在 `daemon` 之后。
    cmd.args(extra);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(
        std::fs::File::create(&stdout_path).expect("创建 stdout 捕获文件"),
    ));
    cmd.stderr(Stdio::from(
        std::fs::File::create(&stderr_path).expect("创建 stderr 捕获文件"),
    ));
    let child = cmd.spawn().expect("启动 tessd daemon 二进制");
    DaemonProc {
        child,
        socket_path: socket_path.to_path_buf(),
        audit_path,
        stdout_path,
        stderr_path,
    }
}

fn spawn_daemon(nonce: &str, extra: &[&str]) -> DaemonProc {
    spawn_daemon_on(&test_socket_path(nonce), nonce, extra)
}

// ---------------------------------------------------------------------------
// 就绪探测：connect + Hello 往返（监听 + owning task 双重确认）
// ---------------------------------------------------------------------------

async fn wait_for_daemon(d: &mut DaemonProc) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        // 提前退出（bind 失败 / 崩溃）→ 立即失败并附 stderr 诊断。
        match d.child.try_wait() {
            Ok(Some(status)) => panic!("daemon 提前退出：{status}\nstderr:\n{}", d.stderr_text()),
            Ok(None) => {}
            Err(e) => panic!("try_wait 失败：{e}"),
        }
        let probe = async {
            let ipc = IpcClient::connect(&d.socket_path).await?;
            ipc.hello().await.map(|_| ())
        };
        if matches!(
            tokio::time::timeout(Duration::from_millis(500), probe).await,
            Ok(Ok(()))
        ) {
            return; // 就绪：监听 + Hello 往返成功。
        }
        if tokio::time::Instant::now() > deadline {
            panic!("daemon 20s 内未就绪\nstderr:\n{}", d.stderr_text());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// MCP 子进程（真实 `tessd mcp`；stdio JSON-RPC 行协议）
// ---------------------------------------------------------------------------

struct McpProc {
    child: Child,
    stdin: std::process::ChildStdin,
    /// stdout 行读取线程 → 通道（recv_timeout = 超时语义，无悬挂）。
    rx: std::sync::mpsc::Receiver<String>,
    stderr_path: PathBuf,
}

impl Drop for McpProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.stderr_path);
    }
}

impl McpProc {
    fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn send(&mut self, msg: &Value) {
        let mut line = serde_json::to_string(msg).expect("MCP 消息序列化");
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).unwrap_or_else(|e| {
            panic!(
                "写 mcp stdin 失败（daemon 缺席？）：{e}\nstderr:\n{}",
                self.stderr_text()
            )
        });
        self.stdin.flush().expect("flush mcp stdin");
    }

    fn recv(&mut self, timeout: Duration) -> Value {
        let line = self
            .rx
            .recv_timeout(timeout)
            .unwrap_or_else(|e| panic!("等待 MCP 响应超时：{e}\nstderr:\n{}", self.stderr_text()));
        serde_json::from_str(&line).unwrap_or_else(|e| {
            panic!(
                "MCP 响应行畸形：{e}：{line}\nstderr:\n{}",
                self.stderr_text()
            )
        })
    }
}

fn spawn_mcp(d: &DaemonProc) -> McpProc {
    let socket = d.socket_path.to_str().expect("socket 路径应为 UTF-8");
    let stderr_path = temp_path(&unique_nonce(), "mcp-err");
    let mut cmd = Command::new(tessd_bin());
    cmd.args(["--socket", socket, "mcp"]);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::from(
        std::fs::File::create(&stderr_path).expect("创建 mcp stderr 文件"),
    ));
    let mut child = cmd.spawn().expect("启动 tessd mcp 二进制");
    let stdin = child.stdin.take().expect("mcp stdin piped");
    let stdout = child.stdout.take().expect("mcp stdout piped");

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break, // EOF：mcp 进程结束
                Ok(_) => {
                    if tx.send(line.clone()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    McpProc {
        child,
        stdin,
        rx,
        stderr_path,
    }
}

/// MCP initialize 握手（rmcp stdio：newline-delimited JSON-RPC）。
/// 返回 initialize 响应（断言无 error + serverInfo）。
fn mcp_initialize(mcp: &mut McpProc) -> Value {
    mcp.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "tessera-t9-ui", "version": "0.0.0" }
        }
    }));
    let resp = mcp.recv(Duration::from_secs(10));
    assert!(
        resp.get("result").is_some(),
        "initialize 应成功（IPC Hello 握手链路完整）：{resp}\nstderr:\n{}",
        mcp.stderr_text()
    );
    resp
}

/// initialized 通知 + tools/list → 工具名（排序）。
fn mcp_tool_names(mcp: &mut McpProc) -> Vec<String> {
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    mcp.send(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
    }));
    let resp = mcp.recv(Duration::from_secs(10));
    let tools = resp["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list 应返回 tools 数组：{resp}"));
    let mut names: Vec<String> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name").to_owned())
        .collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// 验收 1：daemon 启动 → IPC 监听（unix socket 0600）
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn daemon_starts_listens_and_socket_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &[]);
    wait_for_daemon(&mut d).await;

    // socket 文件存在 + 权限 0600（brief IPC 安全）。
    let mode = std::fs::metadata(&d.socket_path)
        .expect("stat socket")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "socket 权限应为 0600，实际 {mode:o}");
    // 父目录 0700（bind_unix 加固）。
    let parent_mode = std::fs::metadata(d.socket_path.parent().unwrap())
        .expect("stat parent dir")
        .permissions()
        .mode();
    assert_eq!(
        parent_mode & 0o777,
        0o700,
        "socket 父目录权限应为 0700，实际 {parent_mode:o}"
    );
}

#[tokio::test]
async fn daemon_keeps_stdout_empty() {
    // 全局约束：stdout 保留给 MCP stdio 通道——daemon 运营日志只走 stderr。
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &[]);
    wait_for_daemon(&mut d).await;
    // 触发若干请求（审计写入不泄 stdout）。
    let ipc = IpcClient::connect(&d.socket_path).await.expect("connect");
    ipc.request(protocol::ipc::IpcRequest::ListSessions)
        .await
        .expect("list");
    drop(ipc);
    assert!(
        d.stdout_text().is_empty(),
        "daemon stdout 应保持为空（运营日志只走 stderr）：{:?}",
        d.stdout_text()
    );
}

// ---------------------------------------------------------------------------
// 验收 2：tess status / sessions → 真实 daemon
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tess_status_reports_daemon_running() {
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &[]);
    wait_for_daemon(&mut d).await;
    let socket = d.socket_path.to_str().expect("socket 路径应为 UTF-8");

    AssertCommand::new(tess_bin())
        .args(["--socket", socket, "status"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("daemon: running").and(predicate::str::contains("panes: 1")),
        );
    assert!(
        d.stdout_text().is_empty(),
        "daemon stdout 应保持为空：{:?}",
        d.stdout_text()
    );
}

#[tokio::test]
async fn tess_sessions_lists_ptybackend_pane() {
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &[]);
    wait_for_daemon(&mut d).await;
    let socket = d.socket_path.to_str().expect("socket 路径应为 UTF-8");

    // PtyBackend spawn 的 headless 会话 → pane-1（后端分配的稳定 id）。
    AssertCommand::new(tess_bin())
        .args(["--socket", socket, "sessions"])
        .assert()
        .success()
        .stdout(predicate::str::contains("PANE").and(predicate::str::contains("pane-1")));
}

// ---------------------------------------------------------------------------
// 验收 3：tessd mcp → Hello 握手 → 工具注册（两态）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tessd_mcp_hello_handshake_then_readonly_toolset() {
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &[]); // 无 --allow-injection
    wait_for_daemon(&mut d).await;
    let mut mcp = spawn_mcp(&d);

    let init = mcp_initialize(&mut mcp);
    assert_eq!(
        init["result"]["serverInfo"]["name"],
        json!("tessd-mcp"),
        "MCP server 身份应为 tessd-mcp：{init}"
    );

    // §9.5：默认（daemon 无 --allow-injection）= Core 只读工具集。
    // T5（R21 行为变更）：T3 的 ungated index.* 移入 opt-in（ToolPolicy::Index
    // 组；daemon `--tool-group index`）。默认工具集收窄 7 → 4：Core =
    // context.assemble + context.joint_events + session.list +
    // terminal.read_scrollback（双向钉扎另见 protocol/tests/mcp_tools.rs）。
    let names = mcp_tool_names(&mut mcp);
    assert_eq!(
        names,
        vec![
            "context.assemble".to_owned(),
            "context.joint_events".to_owned(),
            "session.list".to_owned(),
            "terminal.read_scrollback".to_owned(),
        ],
        "默认工具集 = Core 只读 4 工具（R21 收窄；不含 index.* / send_input）"
    );
}

#[tokio::test]
async fn tessd_mcp_with_allow_injection_registers_send_input() {
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &["--allow-injection"]);
    wait_for_daemon(&mut d).await;
    let mut mcp = spawn_mcp(&d);

    mcp_initialize(&mut mcp);
    let names = mcp_tool_names(&mut mcp);
    assert!(
        names.contains(&"terminal.send_input".to_owned()),
        "--allow-injection daemon → 应注册 send_input：{names:?}"
    );
    // T5（R21）：Core 4 + send_input = 5（index.* 移入 opt-in——缺席）。
    assert_eq!(
        names.len(),
        5,
        "工具集应为 5 个（T5 Core 4 + send_input）：{names:?}"
    );
    assert!(
        !names.contains(&"index.files".to_owned()),
        "默认（无 --tool-group index）不应注册 index.*：{names:?}"
    );
}

// ---------------------------------------------------------------------------
// 审批闭环（无真实 agent）：MCP send_input → pending → tess approve no →
// rejected + 零注入（"仍经审批"的端到端证据）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_input_via_mcp_creates_pending_resolved_by_tess_cli() {
    let nonce = unique_nonce();
    let mut d = spawn_daemon(&nonce, &["--allow-injection"]);
    wait_for_daemon(&mut d).await;
    let socket = d.socket_path.to_str().expect("socket 路径应为 UTF-8");
    let mut mcp = spawn_mcp(&d);

    mcp_initialize(&mut mcp);
    // tools/call terminal.send_input → pending 审批（**未注入**）。
    mcp.send(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {
            "name": "terminal.send_input",
            "arguments": { "pane": "pane-1", "text": "echo tessera\n" }
        }
    }));
    let resp = mcp.recv(Duration::from_secs(10));
    let structured = &resp["result"]["structuredContent"];
    let approval_id = structured["approval_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("send_input 应返回 approval_id：{resp}"));
    assert_eq!(
        structured["status"],
        json!("pending"),
        "审批应 pending（未注入）：{resp}"
    );

    // tess approve list：pending 可见（id + pane + 命令）。
    AssertCommand::new(tess_bin())
        .args(["--socket", socket, "approve", "list"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains(approval_id.to_string())
                .and(predicate::str::contains("pane-1"))
                .and(predicate::str::contains("echo tessera")),
        );

    // reject → rejected + 零注入（列表清空）。
    AssertCommand::new(tess_bin())
        .args([
            "--socket",
            socket,
            "approve",
            &approval_id.to_string(),
            "no",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("rejected"));
    AssertCommand::new(tess_bin())
        .args(["--socket", socket, "approve", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no pending approvals"));
}

// ---------------------------------------------------------------------------
// 验收 4：重复启动 → "already running" 清晰错误
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_daemon_start_reports_already_running() {
    let nonce = unique_nonce();
    let mut d1 = spawn_daemon(&nonce, &[]);
    wait_for_daemon(&mut d1).await;

    // 同端点第二个 daemon（唯一审计/捕获文件——不干扰 d1）。
    let dup_nonce = unique_nonce();
    let mut d2 = spawn_daemon_on(&d1.socket_path, &dup_nonce, &[]);

    // 等待 d2 退出（bind 失败应立即退出；轮询而非阻塞 wait）。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let status = loop {
        match d2.child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {}
            Err(e) => panic!("try_wait 失败：{e}"),
        }
        if tokio::time::Instant::now() > deadline {
            panic!("重复启动的 daemon 未在 15s 内退出");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(!status.success(), "重复启动应非零退出，实际：{status}");
    let stderr = d2.stderr_text();
    assert!(
        stderr.contains("already running"),
        "应给出 'already running' 清晰错误（first_pipe_instance / unix 存活探测）：\n{stderr}"
    );
    assert!(
        stderr.contains(d1.socket_path.to_str().expect("UTF-8")),
        "错误应包含端点路径：\n{stderr}"
    );

    // d1 仍健康（重复启动不影响存活 daemon）。
    let ipc = IpcClient::connect(&d1.socket_path)
        .await
        .expect("d1 仍应可连");
    ipc.hello().await.expect("d1 Hello 应成功");
}
