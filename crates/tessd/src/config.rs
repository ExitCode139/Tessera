//! `tessd` 配置：平台特定默认路径 + CLI flag 覆盖。
//!
//! 默认路径均指向用户私有目录：
//! - Unix：`$XDG_RUNTIME_DIR/tessera/tessd.sock`、`$XDG_DATA_HOME/tessera/audit.jsonl`，
//!   对应 XDG 变量缺失时回退 `~/.tessera/`；
//! - Windows：命名管道 `\\.\pipe\tessera-tessd`、`%LOCALAPPDATA%\tessera\audit.jsonl`。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// tessd 命令行接口。
#[derive(Debug, Parser)]
#[command(name = "tessd", version, about)]
pub struct Cli {
    /// 子命令。
    #[command(subcommand)]
    pub command: Command,
}

/// tessd 子命令。
#[derive(Debug, Subcommand)]
pub enum Command {
    /// 启动常驻守护进程（Phase 0 占位：尚无 IPC 监听）。
    Daemon {
        /// 允许注册输入注入工具（§9.5 最小权限，默认关闭）。
        #[arg(long)]
        allow_injection: bool,
    },
    /// 拉起 stdio MCP 代理：连接守护进程 IPC 端点后在标准流上服务 MCP。
    ///
    /// 工具集（只读 / 可注入）以守护进程的 `--allow-injection` 为准
    /// （IPC Hello 握手），本代理无注入 flag。
    Mcp,
}

/// 守护进程运行配置。
#[derive(Debug)]
pub struct Config {
    /// IPC 端点：Unix socket 路径或 Windows 命名管道路径。
    pub socket_path: PathBuf,
    /// 审计日志（JSONL；设计文档 §3.3 工具调用审计、§9.5）。
    pub audit_log_path: PathBuf,
    /// 是否允许输入注入工具。默认 `false`——§9.5 最小权限：注入工具注册
    /// 以此门控（Task 7 消费）。
    pub allow_injection: bool,
}

impl Config {
    /// 平台特定默认路径；`allow_injection` 恒为 `false`。
    pub fn default_paths() -> Self {
        Self {
            socket_path: default_socket_path(),
            audit_log_path: default_audit_log_path(),
            allow_injection: false,
        }
    }

    /// 解析进程实际命令行，并以 CLI flag 覆盖默认配置。
    pub fn from_args() -> Self {
        Self::from_cli(&Cli::parse())
    }

    /// 从已解析的 CLI 构建配置。可测试入口（见 `tests/config.rs`）。
    pub fn from_cli(cli: &Cli) -> Self {
        let mut config = Self::default_paths();
        match &cli.command {
            Command::Daemon { allow_injection } => {
                config.allow_injection = *allow_injection;
            }
            // MCP 代理：无 flag——allow_injection 以守护进程为准（IPC 握手）。
            Command::Mcp => {}
        }
        config
    }
}

/// 用户主目录：`HOME`（Unix 惯例）/ `USERPROFILE`（Windows）。
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("无法解析主目录；请设置 HOME 或 USERPROFILE")
}

/// Unix：`$XDG_RUNTIME_DIR/tessera/tessd.sock`；`XDG_RUNTIME_DIR` 缺失时
/// 回退 `~/.tessera/tessd.sock`。
#[cfg(unix)]
fn default_socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("tessera").join("tessd.sock"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("tessd.sock"))
}

/// Windows：命名管道路径（无文件系统路径语义）。
#[cfg(windows)]
fn default_socket_path() -> PathBuf {
    PathBuf::from(r"\\.\pipe\tessera-tessd")
}

/// Unix：`$XDG_DATA_HOME/tessera/audit.jsonl`；`XDG_DATA_HOME` 缺失时
/// 回退 `~/.tessera/audit.jsonl`。
#[cfg(unix)]
fn default_audit_log_path() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(|dir| PathBuf::from(dir).join("tessera").join("audit.jsonl"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("audit.jsonl"))
}

/// Windows：`%LOCALAPPDATA%\tessera\audit.jsonl`；`LOCALAPPDATA` 缺失时
/// 回退 `~\.tessera\`（仍为用户私有目录）。
#[cfg(windows)]
fn default_audit_log_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|dir| PathBuf::from(dir).join("tessera").join("audit.jsonl"))
        .unwrap_or_else(|| home_dir().join(".tessera").join("audit.jsonl"))
}
