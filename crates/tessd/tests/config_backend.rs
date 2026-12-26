//! `tessd::config` 后端选择 flag 测试（T10 Step 1；R7 接口层——CLI 面）。
//!
//! 钉扎（brief Step 1「config parsing tests（flag default, invalid value）」）：
//! - `--backend` 默认 `pty`（[`tessd::config::BackendKind::Pty`]——全平台
//!   默认路径不变）；
//! - `--backend tmux` / `--backend pty` 解析 + Config 采纳；
//! - 非法值（`zellij` / 大小写 `PTY`）→ clap 解析错误（二进制 exit 2 路径
//!   ——无静默规范化/回退）；
//! - `--tmux-session` 覆盖（默认 [`tessd::config::DEFAULT_TMUX_SESSION`]）；
//! - 两 flag 均 daemon 子命令专属（`mcp` 代理无——解析错误，无静默忽略）；
//! - CLI 配置非 IPC 变更：协议版本常量不受影响（R22——版本留 2）。
//!
//! hermetic：纯解析，无进程/端点/文件副作用。

use clap::Parser;
use tessd::config::{BackendKind, Cli, Config, DEFAULT_TMUX_SESSION};

#[test]
fn backend_defaults_to_pty() {
    // 默认路径：BackendKind::Pty（Phase 0 全平台路径不变——additive）。
    assert_eq!(Config::default_paths().backend, BackendKind::Pty);
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.backend, BackendKind::Pty);
    // tmux 会话名默认钉扎（--backend tmux 自含——无需伴生 flag）。
    assert_eq!(config.tmux_session, DEFAULT_TMUX_SESSION);
    assert_eq!(DEFAULT_TMUX_SESSION, "tessd");
}

#[test]
fn backend_flag_parses_pty_and_tmux() {
    let cli = Cli::try_parse_from(["tessd", "daemon", "--backend", "tmux"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.backend, BackendKind::Tmux);
    // 其余配置不受影响（默认——flag 正交）。
    assert!(!config.allow_injection);
    assert_eq!(config.socket_path, Config::default_paths().socket_path);

    // 显式 pty（= 默认）同解析。
    let cli = Cli::try_parse_from(["tessd", "daemon", "--backend", "pty"]).unwrap();
    assert_eq!(Config::from_cli(&cli).backend, BackendKind::Pty);
}

#[test]
fn backend_flag_invalid_value_is_usage_error() {
    // 非法后端 → clap value_parser 错误（二进制 exit 2——R7；无静默回退）。
    // zellij = 已交付后端但**未**接线 daemon（T7 只读 + 内容捕获前置
    // ——T10 只接 tmux；诚实拒绝而非静默接受）。
    let err = Cli::try_parse_from(["tessd", "daemon", "--backend", "zellij"])
        .expect_err("zellij 后端未接线 daemon，应拒绝");
    assert!(
        err.to_string().contains("invalid backend"),
        "错误应说明合法值：{err}"
    );
    // 大小写敏感（无静默规范化）。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--backend", "PTY"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "daemon", "--backend", ""]).is_err());
}

#[test]
fn tmux_session_flag_overrides_default() {
    let cli = Cli::try_parse_from([
        "tessd",
        "daemon",
        "--backend",
        "tmux",
        "--tmux-session",
        "my-session",
    ])
    .unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.tmux_session, "my-session");
    assert_eq!(config.backend, BackendKind::Tmux);
}

#[test]
fn backend_flags_are_daemon_only() {
    // mcp 代理无后端选择（工具集/端点以守护进程为准——IPC Hello 握手；
    // 解析错误，无静默忽略）。
    assert!(Cli::try_parse_from(["tessd", "mcp", "--backend", "tmux"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "mcp", "--tmux-session", "x"]).is_err());
}

#[test]
fn backend_flag_does_not_touch_ipc_protocol_version() {
    // R22：CLI 配置非 IPC 变更——协议版本常量与后端选择正交（版本留 2）。
    assert_eq!(protocol::ipc::IPC_PROTOCOL_VERSION, 2);
}
