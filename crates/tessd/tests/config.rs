//! `tessd::config` 单测：平台特定默认路径 + `--allow-injection` 覆盖 +
//! T2 scrollback ring 帽 flag（`--ring-per-pane-bytes` / `--ring-global-bytes`）。
//!
//! 路径解析读取进程环境变量（与实现同源），测试内不修改进程环境，
//! 避免并行测试互相污染；Unix 断言 `$XDG_RUNTIME_DIR` 系路径，
//! Windows 为编译通过级 + `%LOCALAPPDATA%` 断言。

use std::path::PathBuf;

use clap::Parser;
use tessd::config::{AuditSink, Cli, Command, Config};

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

    // audit（Task 1 v2）：$XDG_STATE_HOME/tessera/audit/，缺失时回退
    // ~/.tessera/audit/（状态目录语义——轮转链段落在用户私有目录）。
    let expected_audit = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) => PathBuf::from(dir).join("tessera").join("audit"),
        None => {
            let home = std::env::var_os("HOME").expect("HOME is set on Unix");
            PathBuf::from(home).join(".tessera").join("audit")
        }
    };
    assert_eq!(config.audit, AuditSink::Dir(expected_audit));
}

#[test]
#[cfg(windows)]
fn default_paths_windows_uses_named_pipe_and_localappdata() {
    let config = Config::default_paths();

    // Windows IPC 端点为命名管道路径。
    assert_eq!(config.socket_path, PathBuf::from(r"\\.\pipe\tessera-tessd"));

    // audit：%LOCALAPPDATA%\tessera\audit\（目录模式，Task 1 v2）。
    let local = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA is set on Windows");
    assert_eq!(
        config.audit,
        AuditSink::Dir(PathBuf::from(local).join("tessera").join("audit"))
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
    let Command::Daemon {
        allow_injection, ..
    } = cli.command
    else {
        panic!("expected daemon subcommand");
    };
    assert!(!allow_injection);

    // 覆盖：`--allow-injection` 出现时为 true，且被 Config 采纳。
    let cli = Cli::try_parse_from(["tessd", "daemon", "--allow-injection"]).unwrap();
    let Command::Daemon {
        allow_injection, ..
    } = cli.command
    else {
        panic!("expected daemon subcommand");
    };
    assert!(allow_injection);
    assert!(Config::from_cli(&cli).allow_injection);
}

// ---------------------------------------------------------------------------
// T3：`--workspace`（代码库索引根；daemon 子命令专属）
// ---------------------------------------------------------------------------

#[test]
fn workspace_defaults_to_none() {
    // 默认：无 --workspace → workspace_root = None（索引/联合事件源不接线 →
    // 请求结构化错误——诚实报告）。
    assert!(Config::default_paths().workspace_root.is_none());
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    assert!(Config::from_cli(&cli).workspace_root.is_none());
}

#[test]
fn workspace_flag_overrides_config() {
    let cli = Cli::try_parse_from(["tessd", "daemon", "--workspace", "/tmp/t3-ws"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.workspace_root, Some(PathBuf::from("/tmp/t3-ws")));
    // 其余配置不受影响（默认）。
    assert!(!config.allow_injection);
    assert_eq!(config.socket_path, Config::default_paths().socket_path);
}

#[test]
fn workspace_flag_is_daemon_only() {
    // --workspace 属 daemon 子命令（索引接线唯一消费者）；mcp 代理无此
    // flag（解析错误——无静默忽略）。
    assert!(Cli::try_parse_from(["tessd", "mcp", "--workspace", "/tmp/t3-ws"]).is_err());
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
    // 审计 sink 不受影响（默认）。
    assert_eq!(config.audit, Config::default_paths().audit);
}

#[test]
fn audit_log_override_applies_to_config() {
    // hermetic 单文件模式（Task 1 v2 文件 sink）。
    let cli =
        Cli::try_parse_from(["tessd", "--audit-log", "/tmp/t9-audit.jsonl", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(
        config.audit,
        AuditSink::File(PathBuf::from("/tmp/t9-audit.jsonl"))
    );
    // socket 路径不受影响（默认）。
    assert_eq!(config.socket_path, Config::default_paths().socket_path);
}

#[test]
fn audit_dir_override_applies_to_config() {
    // 生产轮转模式（Task 1 v2 目录 sink）。
    let cli = Cli::try_parse_from(["tessd", "--audit-dir", "/tmp/t9-audit-dir", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(
        config.audit,
        AuditSink::Dir(PathBuf::from("/tmp/t9-audit-dir"))
    );
}

#[test]
fn audit_dir_and_audit_log_conflict_is_usage_error() {
    // controller 裁决 R23：双 flag 同时给出 = usage 错误（无静默优先级）。
    let err = Cli::try_parse_from([
        "tessd",
        "--audit-dir",
        "/tmp/t9-audit-dir",
        "--audit-log",
        "/tmp/t9-audit.jsonl",
        "daemon",
    ])
    .expect_err("conflicts_with 必须拒绝双 flag");
    assert!(
        err.to_string().contains("cannot be used with"),
        "clap 冲突错误消息：{err}"
    );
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
    assert_eq!(config.audit, Config::default_paths().audit);
    assert!(!config.allow_injection);
    // T2：ring 帽默认（D11：8 MiB/pane；M5：全局 64 MiB）。
    assert_eq!(
        config.ring_per_pane_bytes,
        Config::default_paths().ring_per_pane_bytes
    );
    assert_eq!(
        config.ring_global_bytes,
        Config::default_paths().ring_global_bytes
    );
}

// ---------------------------------------------------------------------------
// T2：scrollback ring 帽 flag（--ring-per-pane-bytes / --ring-global-bytes）
// ---------------------------------------------------------------------------

#[test]
fn ring_defaults_are_8mib_per_pane_and_64mib_global() {
    // 设计基线钉扎：D11 = 8 MiB/pane；M5 = 全局 64 MiB（builder 裁决）。
    let config = Config::default_paths();
    assert_eq!(config.ring_per_pane_bytes, 8 * 1024 * 1024);
    assert_eq!(config.ring_global_bytes, 64 * 1024 * 1024);
}

#[test]
fn ring_flags_override_config() {
    let cli = Cli::try_parse_from([
        "tessd",
        "--ring-per-pane-bytes",
        "1024",
        "--ring-global-bytes",
        "4096",
        "daemon",
    ])
    .unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.ring_per_pane_bytes, 1024);
    assert_eq!(config.ring_global_bytes, 4096);
    // 其余配置不受影响（默认）。
    assert!(!config.allow_injection);
    assert_eq!(config.socket_path, Config::default_paths().socket_path);
}

#[test]
fn ring_flag_partial_override_keeps_other_default() {
    // 单 flag 覆盖：另一帽保持默认（无静默联动）。
    let cli = Cli::try_parse_from(["tessd", "--ring-per-pane-bytes", "2048", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.ring_per_pane_bytes, 2048);
    assert_eq!(
        config.ring_global_bytes,
        Config::default_paths().ring_global_bytes
    );
}

#[test]
fn ring_flags_apply_to_mcp_subcommand_too() {
    // 顶层 flag 与子命令无关（mcp 子命令解析同一配置——镜像 --socket 约定）。
    let cli = Cli::try_parse_from(["tessd", "--ring-global-bytes", "8192", "mcp"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.ring_global_bytes, 8192);
}

#[test]
fn ring_flag_invalid_value_is_parse_error() {
    // 负数 / 非数字 → clap 解析错误（u64 value_parser；无静默回退）。
    assert!(Cli::try_parse_from(["tessd", "--ring-per-pane-bytes", "-1", "daemon"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "--ring-global-bytes", "abc", "daemon"]).is_err());
}

// ---------------------------------------------------------------------------
// T4B：`--agent`（托管 ACP agent；daemon 子命令专属，可重复）
// ---------------------------------------------------------------------------

#[test]
fn agent_defaults_to_empty() {
    // 无 --agent → 空列表（daemon 恒接线 AgentHost——`agent list` = 空）。
    assert!(Config::default_paths().agents.is_empty());
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    assert!(Config::from_cli(&cli).agents.is_empty());
}

#[test]
fn agent_flag_parses_known_and_custom_specs() {
    let cli = Cli::try_parse_from([
        "tessd",
        "daemon",
        "--agent",
        "pi-acp",
        "--agent",
        "opencode",
        "--agent",
        "custom:my-agent:--flag",
    ])
    .unwrap();
    let config = Config::from_cli(&cli);
    use tessd::agent_host::AgentCli;
    assert_eq!(
        config.agents,
        vec![
            AgentCli::PiAcp,
            AgentCli::OpenCode,
            AgentCli::Custom {
                command: "my-agent".to_owned(),
                args: vec!["--flag".to_owned()],
            },
        ]
    );
}

#[test]
fn agent_flag_invalid_spec_is_usage_error() {
    // 非法 spec → clap value_parser 错误（二进制 exit 2 路径——R7）。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--agent", "bogus"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "daemon", "--agent", "custom:"]).is_err());
}

#[test]
fn agent_flag_is_daemon_only() {
    // mcp 代理无 --agent（解析错误——无静默忽略）。
    assert!(Cli::try_parse_from(["tessd", "mcp", "--agent", "pi-acp"]).is_err());
}

// ---------------------------------------------------------------------------
// T5：`--tool-group`（opt-in 工具组；daemon 子命令专属，可重复）+
//      `--context-budget`（D15 token 预算）+ archive_dir 默认
// ---------------------------------------------------------------------------

#[test]
fn tool_group_defaults_to_empty() {
    // 无 --tool-group → 空（仅 Core——R21 收窄：index.* 不再 ungated）。
    use protocol::ipc::ToolGroup;
    assert!(Config::default_paths().tool_groups.is_empty());
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    assert_eq!(Config::from_cli(&cli).tool_groups, Vec::<ToolGroup>::new());
}

#[test]
fn tool_group_flag_parses_and_is_repeatable() {
    // 可重复 + 两组并存（确定性顺序 = 命令行序）。
    use protocol::ipc::ToolGroup;
    let cli = Cli::try_parse_from([
        "tessd",
        "daemon",
        "--tool-group",
        "index",
        "--tool-group",
        "context-archive",
    ])
    .unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(
        config.tool_groups,
        vec![ToolGroup::Index, ToolGroup::ContextArchive]
    );
}

#[test]
fn tool_group_single_flag() {
    use protocol::ipc::ToolGroup;
    let cli = Cli::try_parse_from(["tessd", "daemon", "--tool-group", "index"]).unwrap();
    assert_eq!(Config::from_cli(&cli).tool_groups, vec![ToolGroup::Index]);
}

#[test]
fn tool_group_invalid_value_is_usage_error() {
    // 非法值 → clap value_parser 错误（二进制 exit 2 路径——R7）。
    // 含 `core`（Core 恒注册、非 opt-in——拒绝而非静默忽略）。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--tool-group", "bogus"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "daemon", "--tool-group", "core"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "daemon", "--tool-group", "INDEX"]).is_err());
}

#[test]
fn tool_group_accepts_snake_case_alias() {
    // Minor 8：kebab `context-archive`（CLI 惯例）与 snake `context_archive`
    // （Hello 线形态）同接受——同组无歧义（操作者拼写分歧消解）。
    use protocol::ipc::ToolGroup;
    let cli = Cli::try_parse_from(["tessd", "daemon", "--tool-group", "context_archive"]).unwrap();
    assert_eq!(
        Config::from_cli(&cli).tool_groups,
        vec![ToolGroup::ContextArchive]
    );
    // kebab 形态保持（回归钉扎）。
    let cli = Cli::try_parse_from(["tessd", "daemon", "--tool-group", "context-archive"]).unwrap();
    assert_eq!(
        Config::from_cli(&cli).tool_groups,
        vec![ToolGroup::ContextArchive]
    );
}

#[test]
fn tool_group_is_daemon_only() {
    // mcp 代理无 --tool-group（解析错误——无静默忽略）。
    assert!(Cli::try_parse_from(["tessd", "mcp", "--tool-group", "index"]).is_err());
}

#[test]
fn context_budget_defaults_to_4096() {
    // D15 默认预算钉扎。
    use tessd::config::DEFAULT_CONTEXT_BUDGET;
    assert_eq!(DEFAULT_CONTEXT_BUDGET, 4096);
    assert_eq!(Config::default_paths().context_budget, 4096);
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    assert_eq!(Config::from_cli(&cli).context_budget, 4096);
}

#[test]
fn context_budget_flag_overrides() {
    let cli = Cli::try_parse_from(["tessd", "daemon", "--context-budget", "8192"]).unwrap();
    assert_eq!(Config::from_cli(&cli).context_budget, 8192);
}

#[test]
fn context_budget_invalid_value_is_parse_error() {
    // 负数 / 非数字 → clap u64 解析错误（无静默回退）。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--context-budget", "-1"]).is_err());
    assert!(Cli::try_parse_from(["tessd", "daemon", "--context-budget", "abc"]).is_err());
}

#[test]
fn context_budget_above_max_is_usage_error() {
    // Minor 2：超上界 → clap value_parser 错误（二进制 exit 2 路径——与
    // --tool-group 非法值同路）。上界保证 ContextAssembled 响应行 ≤ 1 MiB。
    use tessd::config::MAX_CONTEXT_BUDGET_TOKENS;
    let over = MAX_CONTEXT_BUDGET_TOKENS + 1;
    let err = Cli::try_parse_from(["tessd", "daemon", "--context-budget", &over.to_string()])
        .expect_err("超上界预算应拒绝");
    let msg = err.to_string();
    assert!(msg.contains("exceeds maximum"), "错误应说明上界：{msg}");
    // 远超上界（如 1_000_000）同拒绝。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--context-budget", "1000000"]).is_err());
}

#[test]
fn context_budget_at_max_accepted() {
    // 边界值（= 上界）接受；默认不受影响（4096 < 上界）。
    use tessd::config::{DEFAULT_CONTEXT_BUDGET, MAX_CONTEXT_BUDGET_TOKENS};
    let cli = Cli::try_parse_from([
        "tessd",
        "daemon",
        "--context-budget",
        &MAX_CONTEXT_BUDGET_TOKENS.to_string(),
    ])
    .expect("上界边界值应接受");
    assert_eq!(
        Config::from_cli(&cli).context_budget,
        MAX_CONTEXT_BUDGET_TOKENS
    );
    // 默认仍在界内（4096 ≤ 32768——编译期断言）。
    const { assert!(DEFAULT_CONTEXT_BUDGET <= MAX_CONTEXT_BUDGET_TOKENS) };
}

#[test]
fn archive_dir_default_is_user_private() {
    // T5 归档目录默认：平台用户私有目录（无 CLI flag——hermetic 测试经直接
    // Config 构造覆盖）。Unix = $XDG_STATE_HOME/tessera/archives（回退
    // ~/.tessera/archives）；Windows = %LOCALAPPDATA%/tessera/archives。
    let config = Config::default_paths();
    #[cfg(unix)]
    {
        let expected = match std::env::var_os("XDG_STATE_HOME") {
            Some(dir) => PathBuf::from(dir).join("tessera").join("archives"),
            None => {
                let home = std::env::var_os("HOME").expect("HOME is set on Unix");
                PathBuf::from(home).join(".tessera").join("archives")
            }
        };
        assert_eq!(config.archive_dir, expected);
    }
    #[cfg(windows)]
    {
        let local = std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA is set on Windows");
        assert_eq!(
            config.archive_dir,
            PathBuf::from(local).join("tessera").join("archives")
        );
    }
}
