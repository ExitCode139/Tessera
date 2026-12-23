//! `tess` — CLI 控制面板入口（设计文档 §3.1 Control Surface）。
//!
//! clap 子命令树 + [`tess::run`]（lib 承载全部逻辑——进程内测试可直调，
//! 见 `crates/tess/src/lib.rs` 模块文档）。
//!
//! **退出码**：usage 错误（clap 解析 / [`CliError::Usage`] 参数校验）→
//! `2`（clap 惯例）；运行时错误（守护进程缺席 / IPC 失败 / 对端拒绝）→
//! `1`。错误一律 stderr——stdout 保留给表格输出。

use clap::Parser;
use tess::{Cli, CliError};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();
    let socket = cli.socket.unwrap_or_else(tess::default_socket_path);
    match tess::run(&socket, cli.command).await {
        Ok(()) => {}
        Err(e) => {
            eprintln!("tess: {e}");
            std::process::exit(match e {
                CliError::Usage(_) => 2,
                _ => 1,
            });
        }
    }
}
