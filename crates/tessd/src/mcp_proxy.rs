//! `tessd mcp` 子命令：stdio MCP 代理（Task 7）。
//!
//! 连接守护进程 IPC 端点（路径来自 Task 1 [`crate::config::Config`]），
//! 然后经 [`protocol::mcp::run_mcp_server`] 在标准流上服务 MCP。
//!
//! **stdout 保留给 MCP 协议通道**（全局约束）：本模块永不向 stdout 写
//! 任何内容——错误经 [`McpProxyError`] 返回，由 `main` 写 stderr 并以
//! 非零码退出。
//!
//! **allow_injection 门控（§9.5）**：代理自身**不**读取 CLI flag——
//! 工具注册以守护进程的 `--allow-injection` 为准（IPC Hello 握手，
//! 见 [`protocol::ipc`]）。即：`tessd mcp` 无 flag，只读/可注入工具集
//! 完全由 daemon 启动参数决定。

use std::fmt;
use std::path::PathBuf;

use protocol::ipc::IpcClient;
use protocol::mcp::{RunMcpError, run_mcp_server};

use crate::config::Config;

/// MCP 代理运行错误。
#[derive(Debug)]
pub enum McpProxyError {
    /// 无法连接守护进程 IPC 端点（daemon 未运行 / 路径错误）。
    Connect {
        /// 尝试连接的 IPC 端点路径。
        path: PathBuf,
        /// 底层传输 IO 错误。
        source: std::io::Error,
    },
    /// MCP server 生命周期错误（握手失败 / 传输 / 任务）。
    Run(RunMcpError),
}

impl fmt::Display for McpProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { path, source } => {
                write!(
                    f,
                    "cannot connect to tessd daemon IPC at {}: {source}",
                    path.display()
                )
            }
            Self::Run(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for McpProxyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect { source, .. } => Some(source),
            Self::Run(e) => Some(e),
        }
    }
}

/// 拉起 MCP 代理：连接守护进程 IPC，然后在 stdio 上服务 MCP。
///
/// 阻塞至 MCP server 结束（客户端断开 / 传输关闭）。错误返回给调用方
/// （`main` 写 stderr + 非零退出；stdout 永不写入）。
pub async fn run(config: &Config) -> Result<(), McpProxyError> {
    let ipc = IpcClient::connect(&config.socket_path)
        .await
        .map_err(|source| McpProxyError::Connect {
            path: config.socket_path.clone(),
            source,
        })?;
    run_mcp_server(ipc).await.map_err(McpProxyError::Run)
}
