//! `tessd::config` 单测：平台特定默认路径 + `--allow-injection` 覆盖。
//!
//! 路径解析读取进程环境变量（与实现同源），测试内不修改进程环境，
//! 避免并行测试互相污染；Unix 断言 `$XDG_RUNTIME_DIR` 系路径，
//! Windows 为编译通过级 + `%LOCALAPPDATA%` 断言。

use std::path::PathBuf;

use clap::Parser;
use tessd::config::{Cli, Command, Config};

#[test]
#[cfg(unix)]
fn default_paths_unix_respects_xdg_dirs() {
    let config = Config::default_paths();

    // socket：$XDG_RUNTIME_DIR/tessera/tessd.sock，缺失时回退 ~/.tessera/。
    let expected_socket = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir).join("tessera").join("tessd.sock"),
        None => {
            let home = std::env::var_os("HOME").expect("HOME is set on Unix");
            PathBuf::from(home).join(".tessera").join("tessd.sock")
        }
    };
    assert_eq!(config.socket_path, expected_socket);

    // audit：$XDG_DATA_HOME/tessera/audit.jsonl，缺失时回退 ~/.tessera/。
    let expected_audit = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) => PathBuf::from(dir).join("tessera").join("audit.jsonl"),
        None => {
            let home = std::env::var_os("HOME").expect("HOME is set on Unix");
            PathBuf::from(home).join(".tessera").join("audit.jsonl")
        }
    };
    assert_eq!(config.audit_log_path, expected_audit);
}

#[test]
#[cfg(windows)]
fn default_paths_windows_uses_named_pipe_and_localappdata() {
    let config = Config::default_paths();

    // Windows IPC 端点为命名管道路径。
    assert_eq!(config.socket_path, PathBuf::from(r"\\.\pipe\tessera-tessd"));

    // audit：%LOCALAPPDATA%\tessera\audit.jsonl。
    let local = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA is set on Windows");
    assert_eq!(
        config.audit_log_path,
        PathBuf::from(local).join("tessera").join("audit.jsonl")
    );
}

#[test]
fn allow_injection_defaults_to_false() {
    // §9.5 最小权限：默认关闭。
    let config = Config::default_paths();
    assert!(!config.allow_injection);
}

#[test]
fn allow_injection_flag_overrides_to_true() {
    // 缺省：flag 不出现时为 false。
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    let Command::Daemon { allow_injection } = cli.command else {
        panic!("expected daemon subcommand");
    };
    assert!(!allow_injection);

    // 覆盖：`--allow-injection` 出现时为 true，且被 Config 采纳。
    let cli = Cli::try_parse_from(["tessd", "daemon", "--allow-injection"]).unwrap();
    let Command::Daemon { allow_injection } = cli.command else {
        panic!("expected daemon subcommand");
    };
    assert!(allow_injection);
    assert!(Config::from_cli(&cli).allow_injection);
}

#[test]
fn mcp_subcommand_parses_and_keeps_default_config() {
    // MCP 代理（Task 7）无注入 flag：工具集以守护进程 `--allow-injection`
    // 为准（IPC Hello 握手），代理自身配置保持默认（allow_injection = false）。
    let cli = Cli::try_parse_from(["tessd", "mcp"]).unwrap();
    assert!(matches!(cli.command, Command::Mcp));
    let config = Config::from_cli(&cli);
    assert!(!config.allow_injection);
}

// ---------------------------------------------------------------------------
// T9 Step 0：端点 / 审计覆盖（hermetic 测试必需——唯一 socket/管道路径 +
// 临时审计文件；镜像 tess 的 `--socket` 顶层 flag 设计）
// ---------------------------------------------------------------------------

#[test]
fn socket_override_applies_to_config() {
    let cli = Cli::try_parse_from(["tessd", "--socket", "/tmp/t9-custom.sock", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.socket_path, PathBuf::from("/tmp/t9-custom.sock"));
    // 审计路径不受影响（默认）。
    assert_eq!(
        config.audit_log_path,
        Config::default_paths().audit_log_path
    );
}

#[test]
fn audit_log_override_applies_to_config() {
    let cli =
        Cli::try_parse_from(["tessd", "--audit-log", "/tmp/t9-audit.jsonl", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.audit_log_path, PathBuf::from("/tmp/t9-audit.jsonl"));
    // socket 路径不受影响（默认）。
    assert_eq!(config.socket_path, Config::default_paths().socket_path);
}

#[test]
fn overrides_apply_to_mcp_subcommand_too() {
    // `tessd mcp` 经同一覆盖连接测试 daemon 端点（UI 层测试必需）。
    let cli = Cli::try_parse_from(["tessd", "--socket", "/tmp/t9-x.sock", "mcp"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.socket_path, PathBuf::from("/tmp/t9-x.sock"));
    assert!(!config.allow_injection);
}

#[test]
fn defaults_unchanged_without_overrides() {
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.socket_path, Config::default_paths().socket_path);
    assert_eq!(
        config.audit_log_path,
        Config::default_paths().audit_log_path
    );
    assert!(!config.allow_injection);
}
