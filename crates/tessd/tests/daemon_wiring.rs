//! `run_daemon` 接线单元测试（R7 逻辑层：配置 → bind → serve 调用序列；
//! ServeOptions 构造）。
//!
//! T9 Step 0（T7 报告 §8.1 全量交接）：`tessd::daemon` 模块承载托管接线
//! （main.rs 仅分发——二进制专属目标无法被测试导入，与 tess lib+bin 拆分
//! 同理由）。本文件钉扎：
//! - `serve_options`：`agent` 实例标签钉扎（T8 §7.1：CLI 调用审计 agent =
//!   此值）+ `allow_injection` 直通（§9.5 唯一来源 = daemon flag）；
//! - `spawn_hosting`：bind → serve 序列对真实后端（PtyBackend）可用——
//!   Hello 握手成功（当前协议版本，T2 = 2）、ListSessions 返回真实 pane；
//! - 停止机制（§8.1 item 6）：`JoinHandle::abort()` → owning task 取消 →
//!   新请求干净失败（连接关闭，非悬挂）；collector（T2）随 bus 关闭干净
//!   退出（无悬挂、无 panic）。
//!
//! hermetic：唯一 socket/管道路径 + 临时审计文件 + Drop 清理；不依赖预运行
//! daemon；无 tmux/zsh。真实 PtyBackend：unix `/bin/sh`、Windows `cmd.exe`
//! （与 session/tests/pty_backend.rs 同选择——确定性，不读 $SHELL/$COMSPEC）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use clap::Parser;
use protocol::ipc::{IPC_PROTOCOL_VERSION, IpcClient, IpcError, IpcRequest, IpcResponse};
use tessd::config::{Cli, Config};
use tessd::daemon::{DAEMON_AGENT_LABEL, DaemonSources, serve_options, spawn_hosting};

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 protocol/tests 同模式）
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

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（避免 bind_unix 对共享
/// /tmp 的 0700 加固副作用——hermetic）+ 唯一 socket 文件；Windows = 命名
/// 管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t9w-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t9w-{nonce}"))
    }
}

/// 以 `--socket` / `--audit-log` 覆盖构建测试配置（hermetic 端点）。
fn test_config(socket_path: &Path, audit_path: &Path) -> Config {
    let socket = socket_path.to_str().expect("socket 路径应为 UTF-8");
    let audit = audit_path.to_str().expect("audit 路径应为 UTF-8");
    let cli = Cli::try_parse_from(["tessd", "--socket", socket, "--audit-log", audit, "daemon"])
        .expect("测试 CLI 应解析");
    Config::from_cli(&cli)
}

// ---------------------------------------------------------------------------
// ServeOptions 构造（逻辑层：配置 → ServeOptions）
// ---------------------------------------------------------------------------

#[test]
fn serve_options_pins_daemon_agent_label() {
    // T8 §7.1 交接：`ServeOptions.agent` = 全部 CLI 调用 + MCP 工具调用的
    // 审计标签（实例级）。钉扎决策值 "tessd"（brief 行 64 建议之一）。
    let config = Config::default_paths();
    let opts = serve_options(&config, DaemonSources::none());
    assert_eq!(opts.agent, DAEMON_AGENT_LABEL);
    assert_eq!(opts.agent, "tessd", "agent 标签钉扎（评审可见的决策值）");
    // §9.5：默认（无 --allow-injection）= false（T5：经 ToolPolicy 承载）。
    assert!(
        !opts.tool_policy.allow_injection,
        "默认 allow_injection = false（§9.5）"
    );
    // T2：scrollback 源直通（None → ReadScrollback 结构化错误；daemon 接线
    // 注入 Some——真实读取面由 daemon_ring.rs / daemon_ipc.rs 钉扎）。
    assert!(opts.scrollback.is_none());
    // T3：索引/联合事件源直通（None → 结构化错误；daemon 接线经
    // --workspace 注入——daemon_workspace.rs 钉扎）。
    assert!(opts.index.is_none());
    assert!(opts.joint.is_none());
}

#[test]
fn serve_options_passes_through_allow_injection_flag() {
    // §9.5 门控唯一来源：`tessd daemon --allow-injection` → ServeOptions。
    let cli = Cli::try_parse_from(["tessd", "daemon", "--allow-injection"]).unwrap();
    let config = Config::from_cli(&cli);
    assert!(
        serve_options(&config, DaemonSources::none())
            .tool_policy
            .allow_injection
    );
}

// ---------------------------------------------------------------------------
// spawn_hosting：bind → serve 序列 + 停止机制（真实后端）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spawn_hosting_serves_real_backend_and_abort_stops_serving() {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t9w-audit-{nonce}.jsonl"));
    // 清理守卫先行创建：中途 panic 亦清理（审计 + unix socket 文件 + 专属目录）。
    let mut temp = vec![audit_path.clone()];
    if cfg!(unix) {
        temp.push(socket_path.clone());
        temp.push(socket_path.parent().unwrap().to_path_buf());
    }
    let _temp = TempFiles(temp);
    let config = test_config(&socket_path, &audit_path);

    // 接线序列：后端（真实 PtyBackend）→ bind → serve。
    let daemon = spawn_hosting(&config).await.expect("spawn_hosting 应成功");

    // Hello 握手（硬依赖，§8.1 item 3）：版本 1 + allow_injection 直通。
    let ipc = IpcClient::connect(&socket_path).await.expect("connect IPC");
    let hello = ipc.hello().await.expect("hello 握手");
    assert_eq!(hello.version, IPC_PROTOCOL_VERSION);
    assert!(!hello.allow_injection);

    // ListSessions：真实 PtyBackend → 后端分配的 pane id。
    match ipc
        .request(IpcRequest::ListSessions)
        .await
        .expect("ListSessions")
    {
        IpcResponse::Panes { panes } => assert_eq!(panes, vec!["pane-1".to_string()]),
        other => panic!("expected Panes, got {other:?}"),
    }

    // 停止机制（§8.1 item 6）：abort → owning task 取消（确定性等待）。
    daemon.handle.abort();
    let join_err = daemon
        .handle
        .await
        .expect_err("aborted task 应返回 cancelled");
    assert!(join_err.is_cancelled(), "应为协作式取消：{join_err:?}");

    // abort 后新请求干净失败：accept 循环仍存活（连接被接受），但 owning
    // task 已消失 → 连接任务投递失败 → 连接关闭 → 客户端读 EOF（非悬挂）。
    let ipc2 = IpcClient::connect(&socket_path)
        .await
        .expect("abort 后仍可 connect");
    let err = ipc2
        .request(IpcRequest::Hello)
        .await
        .expect_err("abort 后请求应失败");
    assert!(
        matches!(err, IpcError::Io(_)),
        "abort 后应为 IO 错误（连接关闭），实际：{err:?}"
    );

    // collector（T2）拆除：显式 abort + 有界等待（无悬挂）。注：后端 reader
    // 线程可能仍持有 bus sender（shell 未退出）→ collector 未必随 bus 关闭
    // 自退——abort 为确定性兜底（daemon::run 同接线；自退语义的强钉扎见
    // tests/scrollback.rs collector 测试与 daemon_ring.rs）。
    daemon.collector.abort();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), daemon.collector)
            .await
            .is_ok(),
        "collector 应在 abort 后终止（无悬挂）"
    );
}
