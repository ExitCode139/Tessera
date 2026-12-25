//! fake-agent 复用契约钉扎（T4A brief Step 4）：不经 `AcpClient`，以裸
//! NDJSON 帧驱动 fake agent，验证其协议行为——T4B/T8 复用方据此依赖最小
//! 契约（initialize/session/new/session/prompt 应答形态、update 流、退出码）。

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

fn spawn_full() -> (Child, ChildStdin, std::io::Lines<BufReader<ChildStdout>>) {
    let mut child = Command::new(common::fake_agent_bin())
        .arg("full")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fake-agent full");
    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    (child, stdin, BufReader::new(stdout).lines())
}

fn write_frame(stdin: &mut ChildStdin, frame: Value) {
    let mut line = serde_json::to_string(&frame).unwrap();
    line.push('\n');
    stdin.write_all(line.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

#[test]
fn raw_handshake_lifecycle() {
    let (mut child, mut stdin, mut lines) = spawn_full();

    // initialize → v1 应答（agentInfo 钉扎）。
    write_frame(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
    );
    let msg: Value = serde_json::from_str(&lines.next().expect("init response").unwrap()).unwrap();
    assert_eq!(msg["id"], 1);
    assert_eq!(msg["result"]["protocolVersion"], 1);
    assert_eq!(msg["result"]["agentInfo"]["name"], "fake-agent");

    // session/new → sessionId。
    write_frame(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/tmp"}}),
    );
    let msg: Value = serde_json::from_str(&lines.next().expect("new response").unwrap()).unwrap();
    assert_eq!(msg["id"], 2);
    assert_eq!(msg["result"]["sessionId"], "sess-1");

    // session/prompt → 块流 + end_turn 响应（id 匹配）。
    write_frame(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {"sessionId": "sess-1", "prompt": [{"type": "text", "text": "hi"}]}}),
    );
    let mut texts = Vec::new();
    let mut stop_reason = None;
    for line in lines.by_ref() {
        let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if msg.get("method").is_some() {
            // session/update 通知。
            assert_eq!(msg["method"], "session/update");
            assert_eq!(msg["params"]["sessionId"], "sess-1");
            let update = &msg["params"]["update"];
            assert_eq!(update["sessionUpdate"], "agent_message_chunk");
            texts.push(update["content"]["text"].as_str().unwrap().to_string());
        } else if msg["id"] == 3 {
            stop_reason = Some(msg["result"]["stopReason"].as_str().unwrap().to_string());
            break;
        }
    }
    assert_eq!(texts, vec!["Hello".to_string(), " world".to_string()]);
    assert_eq!(stop_reason.as_deref(), Some("end_turn"));

    // stdin 关闭 → EOF 干净退出（码 0）。
    drop(stdin);
    let status = child.wait().expect("wait");
    assert!(
        status.success(),
        "fake-agent must exit 0 on EOF, got {status}"
    );
}

#[test]
fn unknown_method_gets_method_not_found() {
    let (mut child, mut stdin, mut lines) = spawn_full();
    write_frame(
        &mut stdin,
        json!({"jsonrpc": "2.0", "id": 9, "method": "tessera/nope", "params": {}}),
    );
    let msg: Value = serde_json::from_str(&lines.next().expect("error response").unwrap()).unwrap();
    assert_eq!(msg["id"], 9);
    assert_eq!(msg["error"]["code"], -32601);
    drop(stdin);
    let _ = child.wait();
}

#[test]
fn usage_error_exits_2() {
    let status = Command::new(common::fake_agent_bin())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn");
    assert_eq!(status.code(), Some(2), "no-arg invocation must exit 2");
}
