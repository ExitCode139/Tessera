//! T4A Step 3：进程树 kill 钉扎测试（Review Focus #1 / Phase 0 minor #2）。
//!
//! - `tree_kill_after_shutdown_*`：fake agent 派生孙进程；`AcpClient::shutdown`
//!   后轮询孙进程消失（双平台）。Windows 路径 = `taskkill /T /F`（SDK 的
//!   Windows 路径只 kill 直接子进程——树语义缺口由本库补齐）。
//! - `naive_child_kill_leaves_tree_*`：判别测试——直接子进程 kill（naive）后
//!   孙进程仍存活，证明树 kill 必要性（Windows brief 点名；unix 同证）。

mod common;

use std::time::Duration;

use acp::{AcpClient, ClientCapabilities};

fn caps() -> ClientCapabilities {
    ClientCapabilities::default()
}

/// spawn fake agent `tree` 场景（孙进程 pid 写入 pid 文件），完成 initialize。
async fn spawn_tree_client(pid_file: &std::path::Path) -> AcpClient {
    let mut client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["tree", "--pid-file", &pid_file.display().to_string()],
        None,
        caps(),
    )
    .await
    .expect("spawn tree fake agent");
    client.initialize().await.expect("initialize");
    client
}

async fn grandchild_pid(pid_file: &std::path::Path) -> u32 {
    // 孙进程 pid 文件由 fake agent 启动时写入；轮询等待落盘。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(pid) = common::read_pid_file(pid_file) {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pid file not written in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn tree_kill_after_shutdown() {
    let dir = common::temp_dir("tree_unix");
    let pid_file = dir.join("grandchild.pid");
    let client = spawn_tree_client(&pid_file).await;
    let grandchild = grandchild_pid(&pid_file).await;
    assert!(
        common::pid_alive(grandchild),
        "grandchild must be alive before shutdown"
    );

    client.shutdown().await.expect("shutdown");

    // 孙进程（同进程组）必须被 killpg 覆盖。
    let gone = common::wait_until(|| !common::pid_alive(grandchild), Duration::from_secs(5)).await;
    assert!(
        gone,
        "grandchild {grandchild} must die after shutdown (killpg)"
    );
}

/// Important 1 钉扎（unix）：孙进程**忽略 SIGTERM**（trap "" TERM）+ child
/// **立即退出** → shutdown 走 `Ok(Ok(_))` 分支（child 宽限内退出）。修复前：
/// 该分支不 SIGKILL → trap 孙进程成永久孤儿（RED）。修复后：无条件
/// `killpg(SIGKILL)` 整组清扫 → 孙进程必死（GREEN）。
#[cfg(unix)]
#[tokio::test]
async fn trap_term_grandchild_dies_after_shutdown() {
    let dir = common::temp_dir("trap_unix");
    let pid_file = dir.join("grandchild.pid");
    let client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["trap_term", "--pid-file", &pid_file.display().to_string()],
        None,
        ClientCapabilities::default(),
    )
    .await
    .expect("spawn trap_term fake agent");
    let grandchild = grandchild_pid(&pid_file).await;
    assert!(
        common::pid_alive(grandchild),
        "trapping grandchild must be alive before shutdown"
    );

    client.shutdown().await.expect("shutdown");

    let gone = common::wait_until(|| !common::pid_alive(grandchild), Duration::from_secs(5)).await;
    assert!(
        gone,
        "SIGTERM-trapping grandchild {grandchild} must die (unconditional SIGKILL group sweep)"
    );
}

/// Minor 5：drop 未经 shutdown → Drop 兜底树 kill 必须清树（跨平台）。
/// `tree` 场景（child 存活至 drop；Windows taskkill /T 需 root 存活）。
#[tokio::test]
async fn drop_without_shutdown_kills_tree() {
    let dir = common::temp_dir("drop");
    let pid_file = dir.join("grandchild.pid");
    let client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["tree", "--pid-file", &pid_file.display().to_string()],
        None,
        ClientCapabilities::default(),
    )
    .await
    .expect("spawn tree fake agent");
    let grandchild = grandchild_pid(&pid_file).await;
    assert!(
        common::pid_alive(grandchild),
        "grandchild must be alive before drop"
    );

    drop(client); // 无 shutdown——Drop 兜底路径。

    let gone = common::wait_until(|| !common::pid_alive(grandchild), Duration::from_secs(10)).await;
    assert!(
        gone,
        "grandchild {grandchild} must die after drop (Drop sweep)"
    );
}

/// Minor 5（unix）：drop + **trap 孙进程**——Drop 的 `killpg(SIGKILL)` 组语义
/// 不依赖 root 存活（child 已立即退出仍清到孤儿孙进程；Windows taskkill /T
/// 无此性质——平台差异记录于 report）。
#[cfg(unix)]
#[tokio::test]
async fn drop_with_trap_term_grandchild_is_swept() {
    let dir = common::temp_dir("drop_trap_unix");
    let pid_file = dir.join("grandchild.pid");
    let client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["trap_term", "--pid-file", &pid_file.display().to_string()],
        None,
        ClientCapabilities::default(),
    )
    .await
    .expect("spawn trap_term fake agent");
    let grandchild = grandchild_pid(&pid_file).await;

    drop(client);

    let gone = common::wait_until(|| !common::pid_alive(grandchild), Duration::from_secs(5)).await;
    assert!(
        gone,
        "trapping grandchild {grandchild} must die after drop (Drop killpg group sweep)"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn tree_kill_after_shutdown() {
    let dir = common::temp_dir("tree_win");
    let pid_file = dir.join("grandchild.pid");
    let client = spawn_tree_client(&pid_file).await;
    let grandchild = grandchild_pid(&pid_file).await;
    assert!(
        common::pid_alive(grandchild),
        "grandchild must be alive before shutdown"
    );

    client.shutdown().await.expect("shutdown");

    // taskkill /T /F 必须覆盖整树（cmd → ping）。
    let gone = common::wait_until(|| !common::pid_alive(grandchild), Duration::from_secs(10)).await;
    assert!(
        gone,
        "grandchild {grandchild} must die after shutdown (taskkill /T)"
    );
}

/// 判别测试（Windows，brief 点名）：naive 直接子进程 kill 后孙进程存活。
#[cfg(windows)]
#[tokio::test]
async fn naive_child_kill_leaves_tree() {
    let dir = common::temp_dir("naive_win");
    let pid_file = dir.join("grandchild.pid");
    let mut child = common::fake_agent_command("tree")
        .arg("--pid-file")
        .arg(pid_file.display().to_string())
        .spawn()
        .expect("spawn fake agent directly");

    let grandchild = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = common::read_pid_file(&pid_file) {
                break pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pid file not written"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(
        common::pid_alive(grandchild),
        "grandchild alive before naive kill"
    );

    // naive kill：只杀直接子进程（fake agent）。
    child.kill().expect("kill direct child");
    let _ = child.wait();

    // 孙进程必须存活——证明 /T（树 kill）必要；SDK Windows 路径即此语义。
    assert!(
        common::pid_alive(grandchild),
        "grandchild must SURVIVE naive child-kill (proves /T needed)"
    );

    // 清理：taskkill 孙进程树。
    let _ = tokio::process::Command::new("taskkill")
        .args(["/pid", &grandchild.to_string(), "/T", "/F"])
        .status()
        .await;
}

/// 判别测试（unix 同证）：kill(直接子进程) 后孙进程存活；killpg 才覆盖。
#[cfg(unix)]
#[tokio::test]
async fn naive_child_kill_leaves_tree() {
    let dir = common::temp_dir("naive_unix");
    let pid_file = dir.join("grandchild.pid");
    let mut child = common::fake_agent_command("tree")
        .arg("--pid-file")
        .arg(pid_file.display().to_string())
        .spawn()
        .expect("spawn fake agent directly");

    let grandchild = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = common::read_pid_file(&pid_file) {
                break pid;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pid file not written"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    assert!(
        common::pid_alive(grandchild),
        "grandchild alive before naive kill"
    );

    // naive kill：只杀 fake agent 本体。
    // SAFETY: kill 直接子进程 pid（本测试进程的子进程，存活已确认）。
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
    let _ = child.wait();

    assert!(
        common::pid_alive(grandchild),
        "grandchild must SURVIVE naive child-kill (proves killpg needed)"
    );

    // 清理。
    // SAFETY: 探测到的孙进程 pid。
    unsafe { libc::kill(grandchild as libc::pid_t, libc::SIGKILL) };
}
