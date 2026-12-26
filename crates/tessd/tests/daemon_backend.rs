//! daemon × 后端 flag 诚实错误测试（T10 Step 1；R7 集成层——fail-fast
//! 不占端点）。
//!
//! 钉扎（brief Step 1「Windows honest-error test：`--backend tmux` on
//! Windows returns the exact error, no PTY spawned」+ silent-exec=0 族）：
//! - **Windows**：`--backend tmux` → [`tessd::daemon::DaemonError::
//!   BackendUnsupported`]，消息**逐字** "tmux backend requires unix (WSL)"
//!   ——无静默回退 PtyBackend、无伪造成功；**无 PTY spawn**（结构性：
//!   [`tessd::daemon::spawn_hosting`] 在 `PtyBackend::spawn` **之前**经
//!   `spawn_backend` 分支返回 Err）+ **端点未占**（bind 之前失败——
//!   connect 断言判别）。
//! - **unix**：`--backend tmux` + 会话不存在 → `DaemonError::Tmux`
//!   （`TmuxError::SessionNotFound`——诚实错误，含会话名）+ 端点未占
//!   ——与 Windows 腿同族（fail-fast，不占端点；collector 已 abort——
//!   spawn_hosting 失败路径确定性拆除）。
//!
//! hermetic：唯一 socket/管道路径（unix = per-nonce 专属子目录——EPERM
//! 红线）+ 临时审计文件 + Drop 清理；不依赖预运行 daemon。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

use clap::Parser;
use protocol::ipc::IpcClient;
use tessd::config::{Cli, Config};
use tessd::daemon::{DaemonError, spawn_hosting};

// ---------------------------------------------------------------------------
// 临时资源（唯一命名 + Drop 清理；与 daemon_wiring.rs 同模式）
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

/// 测试 IPC 端点：unix = temp_dir 下**专属子目录**（EPERM 红线——bind_unix
/// 0700 加固副作用隔离）+ 唯一 socket 文件；Windows = 命名管道（唯一名）。
fn test_socket_path(nonce: &str) -> PathBuf {
    #[cfg(unix)]
    {
        std::env::temp_dir()
            .join(format!("tessera-t10b-{nonce}"))
            .join("tessd.sock")
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\tessera-t10b-{nonce}"))
    }
}

/// 以 `--socket` / `--audit-log` + 后端 flag 构建测试配置。
fn test_config(socket_path: &Path, audit_path: &Path, backend: &str, tmux_session: &str) -> Config {
    let socket = socket_path.to_str().expect("socket 路径应为 UTF-8");
    let audit = audit_path.to_str().expect("audit 路径应为 UTF-8");
    let cli = Cli::try_parse_from([
        "tessd",
        "--socket",
        socket,
        "--audit-log",
        audit,
        "daemon",
        "--backend",
        backend,
        "--tmux-session",
        tmux_session,
    ])
    .expect("测试 CLI 应解析");
    Config::from_cli(&cli)
}

/// 端点未占判别：connect 必须失败（bind 之前 fail-fast——错误路径未触
/// `IpcServer::bind`）。
async fn assert_endpoint_not_bound(socket_path: &Path) {
    assert!(
        IpcClient::connect(socket_path).await.is_err(),
        "诚实错误路径不应占用端点（bind 之前 fail-fast）"
    );
}

// ---------------------------------------------------------------------------
// Windows：tmux 后端诚实错误（brief 钉扎消息逐字）
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[tokio::test]
async fn tmux_backend_on_windows_is_honest_error_without_pty_or_endpoint() {
    let nonce = unique_nonce();
    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t10b-audit-{nonce}.jsonl"));
    let _temp = TempFiles(vec![audit_path.clone()]);
    let config = test_config(&socket_path, &audit_path, "tmux", "tess-t10-absent");

    let err = spawn_hosting(&config)
        .await
        .expect_err("Windows --backend tmux 应诚实错误（无静默回退）");
    match &err {
        DaemonError::BackendUnsupported(msg) => assert_eq!(
            *msg, "tmux backend requires unix (WSL)",
            "诚实错误消息逐字钉扎（brief）；实际：{msg:?}"
        ),
        other => panic!("expected BackendUnsupported, got {other:?}"),
    }
    // Display 逐字呈现（无包装前缀——操作者/测试可精确匹配）。
    assert_eq!(err.to_string(), "tmux backend requires unix (WSL)");

    // 无 PTY spawn / 端点未占：spawn_backend 在 PtyBackend::spawn 之前
    // 返回 Err（结构性）+ bind 之前失败（可观测判别）。
    assert_endpoint_not_bound(&socket_path).await;
    // 审计文件未创建（后端构建先于审计 sink 打开——fail-fast 序）。
    assert!(!audit_path.exists(), "后端构建失败路径不应打开审计 sink");
}

// ---------------------------------------------------------------------------
// unix：会话不存在诚实错误（同族 fail-fast；WSL 腿运行）
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn tmux_backend_missing_session_is_honest_error_without_endpoint() {
    if !tmux_available() {
        eprintln!("skipping: tmux binary not present");
        return;
    }
    let nonce = unique_nonce();
    let session = format!("tess-t10-absent-{nonce}");
    // 清理可能的同名残留（保证「不存在」前提）。
    let _ = std::process::Command::new("tmux")
        .args(["kill-session", "-t", &session])
        .output();

    let socket_path = test_socket_path(&nonce);
    let audit_path = std::env::temp_dir().join(format!("tessera-t10b-audit-{nonce}.jsonl"));
    let mut temp = vec![audit_path.clone(), socket_path.clone()];
    temp.push(socket_path.parent().unwrap().to_path_buf());
    let _temp = TempFiles(temp);
    let config = test_config(&socket_path, &audit_path, "tmux", &session);

    let err = spawn_hosting(&config)
        .await
        .expect_err("会话不存在应诚实错误（fail-fast）");
    match &err {
        DaemonError::Tmux(session::tmux::TmuxError::SessionNotFound { session: s, .. }) => {
            assert_eq!(s, &session, "错误应携带目标会话名");
        }
        other => panic!("expected Tmux(SessionNotFound), got {other:?}"),
    }

    // 端点未占（bind 之前 fail-fast；collector 已 abort——无任务泄漏）。
    assert_endpoint_not_bound(&socket_path).await;
}

/// skip 守卫：tmux 二进制缺失 → 干净跳过（session/tests/tmux_backend.rs
/// 同型；WSL 腿 tmux 已装——守卫仅为 CI/极简环境完整性）。
#[cfg(unix)]
fn tmux_available() -> bool {
    std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_ok()
}
