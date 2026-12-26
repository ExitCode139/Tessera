//! T9：`--pane-lease-ttl`（D14/M3——pane 租约 TTL）配置测试。
//!
//! 钉扎：默认 60s（M3）；flag 覆盖；**0 = usage 错误**（租约即刻过期 →
//! 互斥保证静默失效——退化但诚实不适用于安全语义，拒绝）；**> 86400（24h）
//! = usage 错误**（Instant 算术溢出守护 + 误配置检测）；非法值 = usage
//! 错误；daemon 子命令专属（与 `--workspace` 同约定）。
//!
//! 模式与 `tests/config.rs` 相同（`Cli::try_parse_from` + `Config::from_cli`）。

use clap::Parser;
use tessd::config::{Cli, Config};

#[test]
fn pane_lease_ttl_defaults_to_60_seconds() {
    let cli = Cli::try_parse_from(["tessd", "daemon"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(
        config.pane_lease_ttl,
        std::time::Duration::from_secs(60),
        "M3 default"
    );
}

#[test]
fn pane_lease_ttl_flag_overrides_config() {
    let cli = Cli::try_parse_from(["tessd", "daemon", "--pane-lease-ttl", "30"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.pane_lease_ttl, std::time::Duration::from_secs(30));
}

#[test]
fn pane_lease_ttl_max_boundary_accepted() {
    // 上界含 86400（24h）——边界值合法。
    let cli = Cli::try_parse_from(["tessd", "daemon", "--pane-lease-ttl", "86400"]).unwrap();
    let config = Config::from_cli(&cli);
    assert_eq!(config.pane_lease_ttl, std::time::Duration::from_secs(86400));
}

#[test]
fn pane_lease_ttl_zero_is_usage_error() {
    // 0 = 互斥保证静默失效（租约即刻过期 → 双 agent 同时"持有"）→ usage 错误。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--pane-lease-ttl", "0"]).is_err());
}

#[test]
fn pane_lease_ttl_over_max_is_usage_error() {
    // > 24h 上界：Instant 算术溢出守护 + 误配置检测。
    assert!(Cli::try_parse_from(["tessd", "daemon", "--pane-lease-ttl", "86401"]).is_err());
}

#[test]
fn pane_lease_ttl_invalid_value_is_usage_error() {
    assert!(Cli::try_parse_from(["tessd", "daemon", "--pane-lease-ttl", "abc"]).is_err());
}

#[test]
fn pane_lease_ttl_flag_is_daemon_only() {
    // 与 --workspace 同约定：daemon 子命令专属（MCP 代理无此 flag）。
    assert!(Cli::try_parse_from(["tessd", "mcp", "--pane-lease-ttl", "30"]).is_err());
}
