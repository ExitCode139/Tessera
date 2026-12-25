//! 集成测试共享助手（fake-agent 定位、唯一临时目录、进程存活轮询）。
//!
//! T4B（daemon_agent.rs）；与 `crates/acp/tests/common/mod.rs` 同源模式——
//! pid_alive unix 路径经 `kill -s 0` 子进程探测（tessd 无 libc 依赖——
//! 不为一处探测新增依赖；acp 侧 libc 已是其 unix 依赖）。
//!
//! 注意：`tests/common/mod.rs` 不是 cargo 自动发现的测试目标（自动发现仅
//! `tests/*.rs` 与 `tests/*/main.rs`），经 `mod common;` 引入各测试文件。

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// fake-agent 二进制路径（本包 `[[bin]]` 目标 `tessd-fake-agent`）。
///
/// 运行时读 `CARGO_BIN_EXE_*`（cargo 为集成测试进程注入）；`--test <name>`
/// 过滤构建可能不含 bin，故回退到 target/<profile>/ 相对测试可执行文件定位。
///
/// bin 名带 `tessd-` 前缀：workspace 内与 acp 包的 `fake-agent` bin 同名会
/// 共享 target/debug 输出路径（最后构建者覆盖——acp lifecycle 场景丢失实证，
/// 见 Cargo.toml [[bin]] 注释）。
pub fn fake_agent_bin() -> PathBuf {
    for key in [
        "CARGO_BIN_EXE_tessd-fake-agent",
        "CARGO_BIN_EXE_tessd_fake_agent",
    ] {
        if let Ok(path) = std::env::var(key) {
            return PathBuf::from(path);
        }
    }
    let mut exe = std::env::current_exe().expect("current_exe");
    exe.pop(); // target/<profile>/deps/
    exe.pop(); // target/<profile>/
    exe.push(if cfg!(windows) {
        "tessd-fake-agent.exe"
    } else {
        "tessd-fake-agent"
    });
    exe
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// 唯一临时目录（并行测试安全；EPERM 红线 = 每测试唯一命名——`t4b-` 前缀
/// 与 acp 侧 `t4a-` 区分）。
pub fn temp_dir(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "t4b-{name}-{}-{n}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 进程存活探测：unix `kill -s 0 <pid>` 子进程（tessd 无 libc——不为一处
/// 探测新增依赖）；Windows `tasklist /FI`。zombie 对存活探测仍返回成功——
/// 孤儿孙进程 reparent 到 init、退出即回收，轮询语义正确（与 acp 侧一致）。
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-s", "0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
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
