//! `tessd` — Tessera 常驻守护进程（设计文档 §3.1）。
//!
//! - clap 子命令 `daemon`：真实托管（T9 Step 0，[`tessd::daemon`]——
//!   PtyBackend headless 会话 + IPC 监听 + serve，运行至 ctrl-c/SIGTERM）；
//! - clap 子命令 `mcp`：stdio MCP 代理，连接守护进程 IPC（Task 7，
//!   见 [`tessd::mcp_proxy`]）；
//! - tracing 初始化：由 `RUST_LOG` 控制，输出只写 **stderr**——stdout 保留
//!   给 MCP stdio 通道，守护进程/代理不得向其写运营日志；
//! - 配置：平台特定默认路径 + CLI flag/覆盖（见 `tessd::config`）。

use clap::Parser;
use tessd::config::{Cli, Command, Config};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    init_tracing();

    let config = Config::from_cli(&cli);
    match cli.command {
        Command::Daemon { .. } => {
            if let Err(e) = tessd::daemon::run(&config).await {
                // stdout 保留给 MCP stdio 通道——错误一律 stderr + 非零退出。
                eprintln!("tessd daemon: {e}");
                std::process::exit(1);
            }
        }
        Command::Mcp => {
            if let Err(e) = tessd::mcp_proxy::run(&config).await {
                // stdout 保留给 MCP stdio 通道——错误一律 stderr + 非零退出。
                eprintln!("tessd mcp: {e}");
                std::process::exit(1);
            }
        }
    }
}

/// 初始化 tracing：`RUST_LOG` 控制过滤级别；writer 固定为 stderr，
/// 确保运营日志永不写入 stdout。
fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
}
