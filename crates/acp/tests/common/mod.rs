//! 集成测试共享助手（fake-agent 定位、临时目录、进程存活轮询）。
//!
//! 注意：`tests/common/mod.rs` 不是 cargo 自动发现的测试目标（自动发现仅
//! `tests/*.rs` 与 `tests/*/main.rs`），经 `mod common;` 引入各测试文件。
//! 各测试二进制只用其中一部分助手 → 按二进制视角存在未使用项，统一 allow。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// fake-agent 二进制路径（本包 `[[bin]]` 目标）。
///
/// 运行时读 `CARGO_BIN_EXE_*`（cargo 为集成测试进程注入）；`--test <name>`
/// 过滤构建可能不含 bin，故回退到 target/<profile>/ 相对测试可执行文件定位。
pub fn fake_agent_bin() -> PathBuf {
    for key in ["CARGO_BIN_EXE_fake_agent", "CARGO_BIN_EXE_fake-agent"] {
        if let Ok(path) = std::env::var(key) {
            return PathBuf::from(path);
        }
    }
    let mut exe = std::env::current_exe().expect("current_exe");
    exe.pop(); // target/<profile>/deps/
    exe.pop(); // target/<profile>/
    exe.push(if cfg!(windows) {
        "fake-agent.exe"
    } else {
        "fake-agent"
    });
    exe
}

/// 直接 spawn fake-agent（不经 AcpClient；naive-kill 判别测试用）。
pub fn fake_agent_command(scenario: &str) -> Command {
    let mut cmd = Command::new(fake_agent_bin());
    cmd.arg(scenario)
        .stdout(std::process::Stdio::piped())
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    cmd
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// 唯一临时目录（并行测试安全）。
pub fn temp_dir(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("t4a-{name}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 进程存活探测：unix `kill(pid, 0)`；Windows `tasklist /FI`。
/// 注意 zombie 对 `kill(pid,0)` 仍返回 0——孙进程为孤儿（reparent 到 init），
/// 退出后由 init 回收，故轮询语义正确。
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill(pid, 0) 仅探测存活，不发送信号。
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(windows)]
    {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .is_ok_and(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                text.contains(&pid.to_string())
            })
    }
}

/// 轮询直到 `pred()` 为真或超时；返回是否达成。
pub async fn wait_until(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 读取 pid 文件（孙进程 pid；fake-agent `tree` 场景写入）。
pub fn read_pid_file(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}
