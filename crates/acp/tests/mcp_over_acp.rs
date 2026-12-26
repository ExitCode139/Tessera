//! T8：MCP-over-ACP 线格式集成测试（fake-agent `mcp_echo` 场景）。
//!
//! 钉扎 [`AcpClient::new_session_with_mcp`] 的线格式：`session/new` 请求的
//! `mcpServers` 数组（camelCase）经真实 JSON-RPC 通道到达 agent 侧，且
//! stdio 传输形态 = 无 `type` 标签的 `{name, command, args, env}` 对象
//! （schema `McpServer::Stdio` untagged；T0 §4.2 OpenCode 实证通道）。
//!
//! fake-agent `mcp_echo` 场景：把收到的 `params.mcpServers` 原样写入
//! `--mcp-echo <path>` 指定文件——测试断言文件内容 == 期望线格式（端到端
//! 序列化保真，而非仅 builder 单测）。

mod common;

use acp::{AcpClient, ClientCapabilities, McpServerStdioSpec};
use serde_json::{Value, json};

fn caps() -> ClientCapabilities {
    ClientCapabilities::default()
}

/// 端到端：`new_session_with_mcp` → fake-agent 落盘的 `mcpServers` == 期望线格式。
#[tokio::test]
async fn new_session_with_mcp_wire_format_end_to_end() {
    let dir = common::temp_dir("mcp-e2e");
    let echo_path = dir.join("mcp-servers.json");

    let mut client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["mcp_echo", "--mcp-echo", &echo_path.display().to_string()],
        None,
        caps(),
    )
    .await
    .expect("spawn fake agent");

    client.initialize().await.expect("initialize");

    let spec = McpServerStdioSpec {
        name: "tessera".to_owned(),
        command: "tessd".to_owned(),
        args: vec!["--socket".to_owned(), "abc123".to_owned(), "mcp".to_owned()],
        env: vec![],
    };
    let session = client
        .new_session_with_mcp(&dir, &[spec])
        .await
        .expect("new_session_with_mcp");
    assert!(!session.0.is_empty());

    // fake-agent 在 session/new 处理中同步落盘 → 读文件断言。
    let text = std::fs::read_to_string(&echo_path)
        .unwrap_or_else(|e| panic!("fake agent did not write echo file: {e}"));
    let received: Value = serde_json::from_str(&text).expect("echo file is valid JSON");

    let expected = json!([
        {
            "name": "tessera",
            "command": "tessd",
            "args": ["--socket", "abc123", "mcp"],
            "env": []
        }
    ]);
    assert_eq!(received, expected, "mcpServers wire format mismatch");
}

/// 空 servers 列表 = 与 `new_session` 一致的线形态（SDK 1.26.1 `mcp_servers`
/// 无 `skip_serializing_if` → `"mcpServers":[]`；fake-agent 落盘 `[]`）。
#[tokio::test]
async fn new_session_with_mcp_empty_list_is_bare_session() {
    let dir = common::temp_dir("mcp-empty");
    let echo_path = dir.join("mcp-servers.json");

    let mut client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["mcp_echo", "--mcp-echo", &echo_path.display().to_string()],
        None,
        caps(),
    )
    .await
    .expect("spawn fake agent");
    client.initialize().await.expect("initialize");

    let session = client
        .new_session_with_mcp(&dir, &[])
        .await
        .expect("new_session_with_mcp empty");
    assert!(!session.0.is_empty());

    let text = std::fs::read_to_string(&echo_path).expect("echo file");
    let received: Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(received, json!([]), "empty spec list must wire as []");
}

/// 未经 initialize → 协议错误（与 `new_session` 同契约）。
#[tokio::test]
async fn new_session_with_mcp_requires_initialize() {
    let dir = common::temp_dir("mcp-noinit");
    let mut client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["mcp_echo"],
        None,
        caps(),
    )
    .await
    .expect("spawn fake agent");

    let err = client
        .new_session_with_mcp(&dir, &[])
        .await
        .expect_err("must fail without initialize");
    assert!(
        matches!(err, acp::AcpError::Protocol(_)),
        "expected Protocol error, got {err:?}"
    );
}
