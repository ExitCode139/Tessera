//! `tessd mcp` 子命令 UI 层测试（R7 红线：启动真实二进制）。
//!
//! Phase 0 现实：守护进程尚为占位（无 IPC 监听面），故 UI 层钉扎：
//! - `--help` 列出 `mcp` 子命令；`tessd mcp --help` 可用；
//! - 守护进程缺席时 `tessd mcp` → 明确错误（stderr）+ 非零退出码 +
//!   **stdout 保持为空**（stdout 保留给 MCP stdio 通道，全局约束）。
//!
//! stdin 置 null：即便未来守护进程在场，EOF 也会使 initialize 握手立即
//! 失败——测试不会悬挂。

use std::process::{Command, Output, Stdio};

fn tessd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tessd"))
}

fn run(args: &[&str]) -> Output {
    tessd()
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("启动 tessd 二进制")
}

#[test]
fn help_lists_mcp_subcommand() {
    let out = run(&["--help"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("mcp"), "--help 应列出 mcp 子命令：{stdout}");
}

#[test]
fn mcp_help_available() {
    let out = run(&["mcp", "--help"]);
    assert!(out.status.success(), "tessd mcp --help 应成功");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.to_lowercase().contains("daemon") || stdout.contains("守护"),
        "mcp --help 应说明连接守护进程：{stdout}"
    );
}

#[test]
fn mcp_without_daemon_fails_cleanly() {
    let out = run(&["mcp"]);
    assert!(!out.status.success(), "守护进程缺席时 tessd mcp 应非零退出");
    assert!(
        out.stdout.is_empty(),
        "stdout 保留给 MCP stdio 通道，错误路径必须为空：{:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("tessd mcp") || stderr.contains("daemon") || stderr.contains("tessera"),
        "stderr 应有明确错误信息：{stderr}"
    );
}
