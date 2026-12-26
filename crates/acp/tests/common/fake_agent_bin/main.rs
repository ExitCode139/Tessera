//! `fake-agent`：脚本化 ACP server 测试二进制（T4A brief Step 1/4；T4B/T8 复用）。
//!
//! 同步单线程 stdio NDJSON server：逐行读 stdin、按 method 分发；prompt 脚本
//! 内部阻塞读取客户端对 fake agent 所发请求的应答（单会话、确定性时序）。
//! 复用契约（场景表、flags、退出码）见 `crates/acp/src/lib.rs` 模块文档与
//! task-4A-report.md。
//!
//! **漂移警告（fix round Minor 5）**：本副本与 `crates/tessd/tests/common/
//! fake_agent_bin` 为**双份拷贝**（无共享源——全量共享重构 = 已记录的已知
//! 成本 / T8 候选）。新增场景须**同步两份**，否则消费方测试会跑到错包
//! fixture（T4B e2e run 3 实证：workspace [[bin]] 同名冲突即此形态的极端
//! 版本）。当前已知差异：本副本带 `fs_scope`（lib scope 判别测试消费）；
//! tessd 副本带 `await_result_marked` 标记文件增量（宿主集成测试消费）。
//!
//! 用法：`fake-agent <scenario> [--pid-file <path>] [--fs-dir <path>] [--mcp-echo <path>]`
//!
//! `--mcp-echo`（T8 `mcp_echo` 场景）：session/new 收到的 `mcpServers`
//! 数组原样写入该路径（端到端线格式断言用）。
//!
//! 退出码：0 = stdin EOF 干净退出；2 = 用法错误；3 = `exit_mid` 场景中途退出。

use std::io::{BufRead, Lines, StdinLock, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// `startup_info` 场景的 pi-acp 式启动信息（T0 spike §2 形态：session/new
/// 响应 `_meta.piAcp.startupInfo` + 首个 `agent_message_chunk` 文本逐字相等）。
const STARTUP_INFO: &str = "pi v1.11.0 fake\n---\n\n## Skills\n- fake skill A\n- fake skill B\n";

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let scenario = argv.first().cloned().unwrap_or_else(|| {
        eprintln!("usage: fake-agent <scenario> [--pid-file <path>] [--fs-dir <path>]");
        std::process::exit(2);
    });
    let pid_file = flag_value(&argv, "--pid-file").map(PathBuf::from);
    let fs_dir = flag_value(&argv, "--fs-dir")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    // T8：mcp_echo 场景——session/new 收到的 mcpServers 落盘路径。
    let mcp_echo = flag_value(&argv, "--mcp-echo").map(PathBuf::from);

    if scenario == "tree" {
        spawn_grandchild(pid_file.as_deref());
    }

    if scenario == "trap_term" {
        // Important 1 钉扎（unix only）：孙进程忽略 SIGTERM（SIG_IGN 跨 exec
        // 保持）；**child 自身立即退出**——shutdown 的 child.wait() 即刻返回
        // （Ok(Ok(_)) 分支），trap 孙进程存活 → 钉扎「无条件 SIGKILL 整组
        // 清扫」。Drop 路径同场景复用（组语义不依赖 root 存活）。
        #[cfg(unix)]
        {
            spawn_term_trapping_grandchild(pid_file.as_deref());
            std::process::exit(0);
        }
        #[cfg(not(unix))]
        {
            eprintln!("fake-agent: trap_term is unix-only");
            std::process::exit(2);
        }
    }

    Agent {
        scenario,
        fs_dir,
        mcp_echo,
    }
    .run();
}

/// 派生**忽略 SIGTERM** 的孙进程（Important 1 钉扎）：`trap "" TERM` 置
/// SIG_IGN，`exec sleep` 跨 execve 保持忽略——SIGTERM 杀不死，唯 SIGKILL。
#[cfg(unix)]
fn spawn_term_trapping_grandchild(pid_file: Option<&Path>) {
    let spawned = std::process::Command::new("sh")
        .args(["-c", "trap \"\" TERM; exec sleep 60"])
        .spawn();
    match spawned {
        Ok(child) => {
            if let Some(p) = pid_file
                && let Err(e) = std::fs::write(p, child.id().to_string())
            {
                eprintln!("fake-agent: cannot write pid file: {e}");
            }
        }
        Err(e) => eprintln!("fake-agent: grandchild spawn failed: {e}"),
    }
}

fn flag_value(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1).cloned())
}

/// 派生孙进程（树 kill 钉扎测试用）：unix `sh -c 'exec sleep 60'`（exec 保持
/// pid 不变）；Windows `cmd /C ping`（CREATE_NO_WINDOW 避免测试控制台弹窗）。
/// 孙进程继承 fake agent 的进程组（unix）——client 以 `process_group(0)`
/// 启动 fake agent，故 killpg 覆盖孙进程；naive 直接子进程 kill 不覆盖。
fn spawn_grandchild(pid_file: Option<&Path>) {
    #[cfg(unix)]
    let spawned = std::process::Command::new("sh")
        .args(["-c", "exec sleep 60"])
        .spawn();
    #[cfg(windows)]
    let spawned = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "ping -n 60 127.0.0.1 >nul"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
    };
    match spawned {
        Ok(child) => {
            if let Some(p) = pid_file
                && let Err(e) = std::fs::write(p, child.id().to_string())
            {
                eprintln!("fake-agent: cannot write pid file: {e}");
            }
        }
        Err(e) => eprintln!("fake-agent: grandchild spawn failed: {e}"),
    }
}

struct Agent {
    scenario: String,
    fs_dir: PathBuf,
    /// T8 `mcp_echo` 场景：session/new 收到的 `mcpServers` 落盘路径（可缺省）。
    mcp_echo: Option<PathBuf>,
}

impl Agent {
    fn run(&mut self) {
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        let mut out = std::io::stdout();
        let mut session_id = String::new();

        while let Some(line) = lines.next() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("fake-agent: stdin read error: {e}");
                    std::process::exit(1);
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("fake-agent: unparseable inbound line ({e}): {line}");
                    // JSON-RPC parse error：无可用 id → null。
                    write_frame(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}),
                    );
                    continue;
                }
            };
            // 对 fake agent 所发请求的应答：脚本函数自行消费；此处兜底忽略。
            if msg.get("method").is_none() {
                continue;
            }
            let method = msg["method"].as_str().unwrap_or("");
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

            match method {
                "initialize" => self.on_initialize(id, &mut out),
                "session/new" => {
                    self.on_new_session(id, &params, &mut out, &mut session_id);
                    if self.scenario == "permission" {
                        // 主动 permission 请求（session/new 之后、prompt 之前）。
                        // 历史注记：T4A 时库 API 为 `&mut self`（prompt await
                        // 期间无法并发应答，故走此顺序路径）；fix round 更正——
                        // 裁决 #1 后 respond_permission 为 `&self`，并发形态由
                        // `prompt_permission` 场景钉扎（prompt 期间发射 + 并发应答）。
                        let perm_id = self.request(
                            &mut out,
                            900,
                            "session/request_permission",
                            json!({"sessionId": session_id, "toolCall": {"toolCallId": "tc-1"}, "options": [
                                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
                            ]}),
                        );
                        let option_id = self
                            .await_result(&mut lines, perm_id)
                            .and_then(|r| {
                                r.get("outcome")
                                    .and_then(|o| o.get("optionId"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            })
                            .unwrap_or_else(|| "cancelled".to_string());
                        self.chunk(&mut out, &session_id, &format!("permission:{option_id}"));
                    }
                }
                "session/prompt" => {
                    // id 逐字回显（SDK 生成 UUID 字符串 id——JSON-RPC id 可为
                    // 字符串；`as_i64` 强转会丢配 → 响应悬挂）。
                    self.on_prompt(id, &params, &mut lines, &mut out);
                }
                "$/cancel_request" => {}
                _ => {
                    write_frame(
                        &mut out,
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}}),
                    );
                }
            }
        }
        // stdin EOF：干净退出。
    }

    fn on_initialize(&self, id: Value, out: &mut std::io::Stdout) {
        match self.scenario.as_str() {
            "bad_version" => write_frame(
                out,
                json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 2, "agentCapabilities": {}, "authMethods": []}}),
            ),
            "version_error" => write_frame(
                out,
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32022, "message": "unsupported protocol version"}}),
            ),
            "garbage_init" => {
                // initialize 响应位置发畸形帧后立即退出：client 的 initialize
                // 经 EOF 失败 → AcpError::Protocol（T0 handoff：不 panic）。
                let _ = out.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":");
                let _ = out.flush();
                std::process::exit(0);
            }
            _ => write_frame(
                out,
                json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": {}, "authMethods": [], "agentInfo": {"name": "fake-agent", "version": "0.0.0"}}}),
            ),
        }
    }

    fn on_new_session(
        &self,
        id: Value,
        params: &Value,
        out: &mut std::io::Stdout,
        session_id: &mut String,
    ) {
        if self.scenario == "agent_error" {
            write_frame(
                out,
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "invalid cwd"}}),
            );
            return;
        }
        *session_id = "sess-1".to_string();
        let mut result = json!({"sessionId": *session_id});
        if self.scenario == "startup_info" || self.scenario == "startup_meta" {
            result["_meta"] = json!({"piAcp": {"startupInfo": STARTUP_INFO}});
        }
        // T8 mcp_echo：把收到的 mcpServers 原样落盘（键缺席 = 空列表——
        // 防御性归一；SDK 1.26.1 实际恒携带 mcpServers 键）。
        if self.scenario == "mcp_echo"
            && let Some(path) = &self.mcp_echo
        {
            let servers = params
                .get("mcpServers")
                .cloned()
                .unwrap_or_else(|| json!([]));
            if let Err(e) = std::fs::write(path, servers.to_string()) {
                eprintln!("fake-agent: cannot write mcp echo file: {e}");
            }
        }
        write_frame(out, json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// prompt 脚本：按场景发射 update 流 / 入站请求；阻塞读取对请求的应答；
    /// 最后发 prompt 响应（`exit_mid` 除外——中途退出码 3）。
    /// `req_id` 为入站请求 id 的逐字回显值（JSON Value：整数或字符串）。
    fn on_prompt(
        &mut self,
        req_id: Value,
        params: &Value,
        lines: &mut Lines<StdinLock<'_>>,
        out: &mut std::io::Stdout,
    ) {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("sess-1")
            .to_string();
        match self.scenario.as_str() {
            "exit_mid" => {
                self.chunk(out, &session_id, "partial");
                std::process::exit(3);
            }
            "malformed" => {
                // 流中畸形帧：非 JSON + 断裂 JSON（SDK 应容忍，不得断连/panic）。
                let _ = out.write_all(b"not json at all\n");
                let _ = out.write_all(b"{\"jsonrpc\":\"2.0\",\"metho\n");
                let _ = out.flush();
                self.chunk(out, &session_id, "before");
                let _ = out.write_all(b"{broken\n");
                let _ = out.flush();
                self.chunk(out, &session_id, "after");
            }
            "unknown_updates" => {
                self.chunk(out, &session_id, "alpha");
                write_frame(
                    out,
                    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session_id, "update": {"sessionUpdate": "tessera_future_update", "payload": 42}}}),
                );
                self.chunk(out, &session_id, "beta");
            }
            "startup_info" => {
                // 首块 = startupInfo 逐字（client 应过滤），次块为真实回答。
                self.chunk(out, &session_id, STARTUP_INFO);
                self.chunk(out, &session_id, "real answer");
            }
            "startup_meta" => {
                // T4B accessor 测试用：session/new 响应携带 _meta.piAcp.startupInfo
                // 但**不发** startup chunk——lib 过滤 map 永不被 match 移除，
                // match-only 约定（match_startup_info）读取确定性（绕开 run 3
                // 实证的 chunk/响应处理时序竞态）。
                self.chunk(out, &session_id, "real answer");
            }
            "fs" => {
                let hello = self.fs_dir.join("hello.txt");
                let out_path = self.fs_dir.join("out.txt");
                let read_id = self.request(
                    out,
                    901,
                    "fs/read_text_file",
                    json!({"sessionId": session_id, "path": hello, "line": 2, "limit": 2}),
                );
                let content = self
                    .await_result(lines, read_id)
                    .and_then(|r| r.get("content").and_then(Value::as_str).map(str::to_string));
                match content {
                    Some(c) => self.chunk(out, &session_id, &format!("read:{c}")),
                    None => self.chunk(out, &session_id, "read:error"),
                }
                let write_id = self.request(
                    out,
                    902,
                    "fs/write_text_file",
                    json!({"sessionId": session_id, "path": out_path, "content": "fake wrote this"}),
                );
                if self.await_result(lines, write_id).is_some() {
                    self.chunk(out, &session_id, "wrote");
                } else {
                    self.chunk(out, &session_id, "write:error");
                }
            }
            "exotic" => {
                // v1 client 无 terminal/未知方法处理：client 应转发并回 -32601
                // （fire-and-forget；应答行由主循环兜底忽略）。
                self.request(
                    out,
                    903,
                    "terminal/kill",
                    json!({"sessionId": session_id, "handle": 1}),
                );
                self.request(
                    out,
                    904,
                    "tessera/unknown_thing",
                    json!({"sessionId": session_id}),
                );
                self.chunk(out, &session_id, "exotic done");
            }
            "fs_scope" => {
                // fix round Important 2（scope 判别）：root = --fs-dir；
                // 越界文件 = root 上一级的 outside.txt（marker 内容由测试写入）。
                // 范围内读 → 成功回显内容；越界读 → 错误应答（库 scope 门
                // fail-closed：不读盘、marker 永不离箱）。
                let root = self.fs_dir.clone();
                let outside = root
                    .parent()
                    .expect("fs_dir must have a parent")
                    .join("outside.txt");
                let inside = root.join("inside.txt");
                let out_id = self.request(
                    out,
                    908,
                    "fs/read_text_file",
                    json!({"sessionId": session_id, "path": outside}),
                );
                let outside_content = self
                    .await_result(lines, out_id)
                    .and_then(|r| r.get("content").and_then(Value::as_str).map(str::to_string));
                match outside_content {
                    Some(c) => self.chunk(out, &session_id, &format!("outside:{c}")),
                    None => self.chunk(out, &session_id, "outside:error"),
                }
                let in_id = self.request(
                    out,
                    909,
                    "fs/read_text_file",
                    json!({"sessionId": session_id, "path": inside}),
                );
                let inside_content = self
                    .await_result(lines, in_id)
                    .and_then(|r| r.get("content").and_then(Value::as_str).map(str::to_string));
                match inside_content {
                    Some(c) => self.chunk(out, &session_id, &format!("inside:{c}")),
                    None => self.chunk(out, &session_id, "inside:error"),
                }
            }
            "prompt_permission" => {
                // T4B 继承项 #1 钉扎：permission 请求在 **prompt 进行中**发射
                // （prompt 响应之前）。client 必须在 prompt 仍 pending 时并发
                // 应答——证明 respond_permission(&self) + prompt(&self) 无顺序
                // 死锁（真 agent 的 session/request_permission 即此形态）。
                // toolCall 富化（kind=execute + rawInput.command）供宿主分类
                // Inject vs Other（task-4B 设计：execute → 终端注入）。
                let perm_id = self.request(
                    out,
                    905,
                    "session/request_permission",
                    json!({
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "tc-prompt-1",
                            "kind": "execute",
                            "title": "run command",
                            "rawInput": {"command": "echo T4B_PROBE"}
                        },
                        "options": [
                            {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
                        ]
                    }),
                );
                let option_id = self
                    .await_result(lines, perm_id)
                    .and_then(|r| {
                        r.get("outcome")
                            .and_then(|o| o.get("optionId"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "cancelled".to_string());
                self.chunk(out, &session_id, &format!("permission:{option_id}"));
            }
            "perm_exit" => {
                // T4B 断连清理钉扎：发射 permission（id 906，execute +
                // rawInput.command 富化）后**立即退出**（码 3，不应答等待）。
                // 宿主常驻循环观测 requests channel 关闭 → auto-reject pending
                // 审批 + 注册表清理（daemon_agent.rs 消费；帧先写后 exit，
                // flush 保证送达）。
                self.request(
                    out,
                    906,
                    "session/request_permission",
                    json!({
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "tc-exit-1",
                            "kind": "execute",
                            "title": "run command",
                            "rawInput": {"command": "echo T4B_EXIT_PROBE"}
                        },
                        "options": [
                            {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
                        ]
                    }),
                );
                std::process::exit(3);
            }
            "full" => {
                self.chunk(out, &session_id, "Hello");
                self.chunk(out, &session_id, " world");
            }
            // permission：往返已在 session/new 后完成（主动发射）。
            // tree：最小生命周期，无块。
            "tree" | "permission" => {}
            _ => {}
        }
        // prompt 响应（exit_mid 不会到达此处）。
        write_frame(
            out,
            json!({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}}),
        );
    }

    fn chunk(&self, out: &mut std::io::Stdout, session_id: &str, text: &str) {
        write_frame(
            out,
            json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session_id, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}}),
        );
    }

    /// 发入站请求，返回其 id（供 [`Agent::await_result`] 匹配）。
    fn request(&self, out: &mut std::io::Stdout, id: i64, method: &str, params: Value) -> i64 {
        write_frame(
            out,
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        id
    }

    /// 阻塞读取下一行并匹配请求 id，返回其 `result`（error/不匹配/EOF → None）。
    fn await_result(&self, lines: &mut Lines<StdinLock<'_>>, id: i64) -> Option<Value> {
        let line = lines.next()?.ok()?;
        let msg: Value = serde_json::from_str(&line).ok()?;
        if msg.get("id").and_then(Value::as_i64) != Some(id) {
            eprintln!("fake-agent: expected response id {id}, got: {line}");
            return None;
        }
        msg.get("result").cloned()
    }
}

fn write_frame(out: &mut std::io::Stdout, frame: Value) {
    let mut line = serde_json::to_string(&frame).expect("serialize frame");
    line.push('\n');
    out.write_all(line.as_bytes()).expect("write frame");
    out.flush().expect("flush frame");
}
