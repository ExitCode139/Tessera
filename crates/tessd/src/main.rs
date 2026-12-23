//! `tessd` — Tessera 常驻守护进程（设计文档 §3.1）。
//!
//! Phase 0 骨架入口（实施计划见 docs/plans/）：
//! - clap 子命令 `daemon`：占位启动，打印启动信息后退出——Phase 0 尚无
//!   IPC 监听面（不做任何网络监听）；
//! - clap 子命令 `mcp`：stdio MCP 代理，连接守护进程 IPC（Task 7，
//!   见 [`tessd::mcp_proxy`]）；
//! - tracing 初始化：由 `RUST_LOG` 控制，输出只写 **stderr**——stdout 保留
//!   给 MCP stdio 通道，守护进程/代理不得向其写运营日志；
//! - 配置：平台特定默认路径 + CLI flag 覆盖（见 `tessd::config`）。

use clap::Parser;
use tessd::config::{Cli, Command, Config};
use tessd::host::{DEFAULT_CHANNEL_CAPACITY, EventBus, SessionHost};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    init_tracing();

    let config = Config::from_cli(&cli);
    match cli.command {
        Command::Daemon { .. } => run_daemon(&config),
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

/// 守护进程占位：构建事件总线与空后端注册表，打印启动信息后退出。
fn run_daemon(config: &Config) {
    let host = SessionHost::new(EventBus::new(DEFAULT_CHANNEL_CAPACITY));
    tracing::info!(
        socket_path = %config.socket_path.display(),
        audit_log_path = %config.audit_log_path.display(),
        allow_injection = config.allow_injection,
        backends = host.backends().len(),
        "tessd daemon placeholder started (Phase 0: no IPC listener yet); exiting"
    );
}
