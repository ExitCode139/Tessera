//! T4A Step 1/2 生命周期测试：fake agent 全链路（initialize → new_session →
//! prompt → updates → shutdown）+ 畸形帧 / 断连 / permission / fs / 版本协商 /
//! 未知 update 类型 / startup-info 过滤。
//!
//! brief Step 1 钉扎项：
//! - 全生命周期绿；
//! - 畸形帧 → 不 panic（流中存活）/ initialize 位置畸形 → AcpError::Protocol；
//! - agent 中途退出 → updates 关闭 + prompt 失败 + shutdown 干净；
//! - permission 请求送达 + respond_permission 往返。

mod common;

use acp::{
    AcpClient, AcpError, AgentRequest, ClientCapabilities, ContentBlock, ServerNotification,
    SessionUpdate, StopReason,
};

/// 与 fake-agent `startup_info` 场景逐字一致（fake_agent_bin/main.rs）。
const STARTUP_INFO: &str = "pi v1.11.0 fake\n---\n\n## Skills\n- fake skill A\n- fake skill B\n";

fn caps() -> ClientCapabilities {
    ClientCapabilities {
        fs_read: true,
        fs_write: true,
        terminal: false,
        // T4A 默认：自动履约 fs/write（hold 策略 = T4B opt-in，见 types.rs）。
        fs_write_approval: false,
    }
}

async fn spawn(scenario: &str) -> AcpClient {
    spawn_with(scenario, &[]).await
}

/// spawn + 额外 fake-agent flags（如 `--fs-dir`）。
async fn spawn_with(scenario: &str, extra_args: &[&str]) -> AcpClient {
    let mut args = vec![scenario];
    args.extend_from_slice(extra_args);
    AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &args,
        None,
        caps(),
    )
    .await
    .expect("spawn fake agent")
}

/// spawn + `fs_read_root`（fix round Important 2：scope 强制测试用）。
async fn spawn_with_root(
    scenario: &str,
    extra_args: &[&str],
    fs_read_root: Option<&std::path::Path>,
) -> AcpClient {
    let mut args = vec![scenario];
    args.extend_from_slice(extra_args);
    AcpClient::spawn_with_fs_read_root(
        &common::fake_agent_bin().display().to_string(),
        &args,
        None,
        caps(),
        fs_read_root.map(|p| p.to_path_buf()),
    )
    .await
    .expect("spawn fake agent")
}

///  Drain updates：提取 agent_message_chunk 文本（try_recv：prompt 返回后块
/// 已按 FIFO 入 channel）。
fn drain_chunk_texts(rx: &mut tokio::sync::mpsc::Receiver<ServerNotification>) -> Vec<String> {
    let mut texts = Vec::new();
    while let Ok(notif) = rx.try_recv() {
        if let ServerNotification::Update(n) = notif
            && let SessionUpdate::AgentMessageChunk(chunk) = n.update
            && let ContentBlock::Text(text) = chunk.content
        {
            texts.push(text.text);
        }
    }
    texts
}

#[tokio::test]
async fn full_lifecycle() {
    let dir = common::temp_dir("full");
    let mut client = spawn("full").await;

    let init = client.initialize().await.expect("initialize");
    assert_eq!(init.protocol_version, acp::PROTOCOL_VERSION);
    assert_eq!(init.agent_name.as_deref(), Some("fake-agent"));
    assert_eq!(init.agent_version.as_deref(), Some("0.0.0"));

    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = client
        .prompt(&session, vec!["hello".into()])
        .await
        .expect("prompt");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let texts = drain_chunk_texts(&mut updates);
    assert!(texts.contains(&"Hello".to_string()), "got {texts:?}");
    assert!(texts.contains(&" world".to_string()), "got {texts:?}");

    // full 场景无入站请求；channel 仍开（连接存活）→ Empty。
    assert!(matches!(
        requests.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn startup_info_first_chunk_filtered() {
    // T0 handoff #1：pi-acp 启动信息首块（与 session/new _meta.piAcp.startupInfo
    // 逐字相等）必须被过滤；后续真实回答保留。
    let dir = common::temp_dir("startup");
    let mut client = spawn("startup_info").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let _requests = client.agent_requests();

    client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");

    let texts = drain_chunk_texts(&mut updates);
    assert!(
        !texts.iter().any(|t| t == STARTUP_INFO),
        "startup-info chunk must be filtered, got {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "real answer"), "got {texts:?}");

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn startup_info_guard_match_only_convention() {
    // T4B e2e 实证（run 3）：lib 首块过滤依赖 new_session meta 落存时序——
    // 真 pi-acp 于 session/new 返回后立即发 startup chunk（dist 钉扎
    // `sendStartupInfoIfPending`），若 chunk 先于响应处理到达，过滤 map 为空
    // → 块穿透（run 2 过滤 / run 3 穿透 = 竞态非确定）。宿主侧第二道防线：
    // new_session 返回后（确定性）经 match_startup_info 逐字比对抑制。
    //
    // **match-only 约定（fix round Minor 2）**：仅逐字 match 移除条目——
    // 前置的非 match/空块**不得**消耗条目（take-on-read 会解除防线：一个
    // 前置块即让后续 startup 块穿透）。与 lib 过滤 match-后移除同约定。
    // `startup_meta` 场景（_meta 有、chunk 无）→ 读取确定性（绕开竞态）。
    let dir = common::temp_dir("startup_guard");
    let mut client = spawn("startup_meta").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");

    // 前置非 match 块：不消耗条目（返回 false）。
    assert!(!client.match_startup_info(&session, "some other chunk"));
    // 前置空块：同样不消耗。
    assert!(!client.match_startup_info(&session, ""));
    // 逐字 match：返回 true + 移除条目。
    assert!(client.match_startup_info(&session, STARTUP_INFO));
    // 二次 match：条目已移除（单次抑制）。
    assert!(!client.match_startup_info(&session, STARTUP_INFO));

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn unknown_update_types_tolerated() {
    // T0 handoff #2：未知 sessionUpdate 判别类型 → 不 panic，落 UnknownUpdate。
    let dir = common::temp_dir("unknown");
    let mut client = spawn("unknown_updates").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let _requests = client.agent_requests();

    client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");

    let mut unknown_count = 0;
    let mut texts = Vec::new();
    while let Ok(notif) = updates.try_recv() {
        match notif {
            ServerNotification::UnknownUpdate(params) => {
                assert_eq!(params["update"]["sessionUpdate"], "tessera_future_update");
                assert_eq!(params["update"]["payload"], 42);
                unknown_count += 1;
            }
            ServerNotification::Update(n) => {
                if let SessionUpdate::AgentMessageChunk(chunk) = n.update
                    && let ContentBlock::Text(text) = chunk.content
                {
                    texts.push(text.text);
                }
            }
            other => panic!("unexpected notification: {other:?}"),
        }
    }
    assert_eq!(unknown_count, 1);
    assert_eq!(texts, vec!["alpha".to_string(), "beta".to_string()]);

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn malformed_frames_do_not_break_stream() {
    // brief Step 1：畸形 JSON 帧（非 JSON + 断裂 JSON）→ 不 panic、不断流。
    let dir = common::temp_dir("malformed");
    let mut client = spawn("malformed").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let _requests = client.agent_requests();

    let resp = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt survives malformed frames");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let texts = drain_chunk_texts(&mut updates);
    assert!(texts.contains(&"before".to_string()), "got {texts:?}");
    assert!(texts.contains(&"after".to_string()), "got {texts:?}");

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn malformed_initialize_response_is_protocol_error() {
    // initialize 位置畸形帧 + agent 退出 → AcpError::Protocol（不 panic）。
    let mut client = spawn("garbage_init").await;
    let err = client.initialize().await.expect_err("initialize must fail");
    assert!(matches!(err, AcpError::Protocol(_)), "got {err:?}");
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn agent_exit_mid_session() {
    // brief Step 1：agent 中途退出 → updates 关闭 + prompt 失败 + shutdown 干净。
    let dir = common::temp_dir("exit_mid");
    let mut client = spawn("exit_mid").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let _requests = client.agent_requests();

    let err = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect_err("prompt must fail on agent exit");
    assert!(matches!(err, AcpError::Protocol(_)), "got {err:?}");

    // 退出前的块仍送达（帧序保证：chunk 先于 EOF 处理）。
    let chunk = tokio::time::timeout(std::time::Duration::from_secs(2), updates.recv())
        .await
        .expect("chunk must arrive before close")
        .expect("update delivered");
    match chunk {
        ServerNotification::Update(n) => match n.update {
            SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
                ContentBlock::Text(text) => assert_eq!(text.text, "partial"),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected message chunk, got {other:?}"),
        },
        other => panic!("expected update, got {other:?}"),
    }
    // 驱动任务结束 → channel 关闭。
    assert!(
        updates.recv().await.is_none(),
        "updates channel must close after agent exit"
    );

    client.shutdown().await.expect("shutdown after agent exit");
}

#[tokio::test]
async fn permission_round_trip() {
    // brief Step 1：permission 请求送达 + respond_permission 往返。
    // fake agent 在 session/new 后主动发射（库 API &mut self 无法在 prompt
    // await 期间并发应答——见 report concerns）。
    let dir = common::temp_dir("permission");
    let mut client = spawn("permission").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let request = requests.recv().await.expect("permission request delivered");
    let (request_id, params) = match request {
        AgentRequest::Permission(id, params) => (id, params),
        other => panic!("expected Permission, got {other:?}"),
    };
    assert_eq!(params.options.len(), 2);
    let option_ids: Vec<_> = params
        .options
        .iter()
        .map(|o| o.option_id.0.as_ref().to_string())
        .collect();
    assert_eq!(
        option_ids,
        vec!["allow_once".to_string(), "reject_once".to_string()]
    );

    client
        .respond_permission(request_id, "allow_once")
        .await
        .expect("respond_permission");

    // fake agent 收到应答后回显 optionId（往返端到端证据）。
    let resp = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);
    let texts = drain_chunk_texts(&mut updates);
    assert!(
        texts.iter().any(|t| t == "permission:allow_once"),
        "permission outcome must echo back, got {texts:?}"
    );

    client.shutdown().await.expect("shutdown");
}

/// T4B 继承项 #1 钉扎：`respond_permission` 必须在 **prompt 仍 pending** 时
/// 并发可达（真 agent 的 `session/request_permission` 于 prompt 执行中发出；
/// 顺序驱动 = 死锁）。
///
/// 前置库改动（本报告「解释性决策」记录）：`respond_permission(&self)` +
/// `prompt(&self)`——两者皆不可变借用，可共存。旧 `&mut self` 下本测试**无法
/// 编译**（prompt future 持 `&mut client`，respond_permission 再借 → 冲突），
/// 即顺序死锁的编译期显影。
///
/// 时序（fake-agent `prompt_permission` 场景）：prompt 请求送达 → agent 在
/// prompt 响应**之前**发射 permission（id 905，toolCall kind=execute 富化）→
/// client 在 prompt pending 中应答 → agent 收应答后回执块 → prompt 完成。
#[tokio::test]
async fn respond_permission_during_prompt() {
    let dir = common::temp_dir("prompt_perm");
    let mut client = spawn("prompt_permission").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    // 块作用域：prompt future（持 `&client`）与 respond_permission（`&client`）
    // 共存；块末 future drop → 借用结束 → shutdown 可 consume。
    //
    // 并发驱动（关键）：创建 future ≠ 执行——必须先 poll `prompt_fut` 才会发出
    // `session/prompt`，fake agent 才会发射 permission。故用 `select!` 同时驱动
    // prompt 与 `requests.recv()`：permission 到达即返回（prompt 仍 pending），
    // 应答后再 `timeout(prompt_fut.as_mut())` 收束。`as_mut()` 再借用与 Unpin
    // 无关（Pin<&mut F> 恒可 poll）。
    let resp = {
        let prompt_fut = client.prompt(&session, vec!["hi".into()]);
        tokio::pin!(prompt_fut);

        // permission 请求须在 prompt 期间送达（fake agent 发射于 prompt 响应前）。
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                req = requests.recv() => req.expect("channel open"),
                // prompt 若先完成 = permission 未于期间发射（回归信号）。
                out = prompt_fut.as_mut() => {
                    panic!("prompt completed before permission request arrived: {out:?}")
                },
            }
        })
        .await
        .expect("permission request must arrive during prompt");
        let (request_id, params) = match request {
            AgentRequest::Permission(id, params) => (id, params),
            other => panic!("expected Permission, got {other:?}"),
        };
        assert_eq!(params.options.len(), 2);
        // 富化 toolCall 反序列化存活（宿主分类 Inject vs Other 依赖 kind/rawInput）。
        assert!(
            params.tool_call.fields.kind.is_some(),
            "toolCall kind must deserialize (execute)"
        );

        // 核心：prompt 仍 pending 时应答 permission（旧 &mut self 无法编译至此）。
        client
            .respond_permission(request_id, "allow_once")
            .await
            .expect("respond_permission during prompt");

        // permission 决议后 prompt 完成（带超时防死锁回归）。
        tokio::time::timeout(std::time::Duration::from_secs(5), prompt_fut.as_mut())
            .await
            .expect("prompt must complete after permission resolve")
            .expect("prompt")
    };
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    // fake agent 回显选定 optionId（往返端到端证据）。
    let texts = drain_chunk_texts(&mut updates);
    assert!(
        texts.iter().any(|t| t == "permission:allow_once"),
        "permission outcome must echo back, got {texts:?}"
    );

    client.shutdown().await.expect("shutdown");
}

/// T4B hold 模式：`fs_write_approval = true` → `fs/write_text_file` 不自动履约，
/// responder 暂存 + [`AgentRequest::FsWrite`] 转发；宿主经审批后
/// [`AcpClient::respond_fs_write`] 履约。
///
/// 判别力：hold 下库**不**写盘（`out.txt` 不出现——自动履约路径才写）；
/// `wrote` 回执块仅在 `respond_fs_write(Ok)` 后出现（fake agent 收到 `{}`）。
/// 读请求（fs_read=true）仍自动履约（观测副本跳过）。
#[tokio::test]
async fn fs_write_held_for_approval_when_fs_write_approval() {
    let dir = common::temp_dir("fs_hold");
    std::fs::write(dir.join("hello.txt"), "line one\nline two\n").expect("write fixture");
    let dir_arg = dir.display().to_string();
    let mut client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &["fs", "--fs-dir", &dir_arg],
        None,
        ClientCapabilities {
            fs_read: true,
            fs_write: true,
            terminal: false,
            fs_write_approval: true, // hold 模式
        },
    )
    .await
    .expect("spawn fake agent");
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = {
        let prompt_fut = client.prompt(&session, vec!["hi".into()]);
        tokio::pin!(prompt_fut);

        // 驱动 prompt 并等待被 hold 的 FsWrite（读自动履约，观测副本跳过）。
        let (write_id, write_params) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        req = requests.recv() => {
                            match req {
                                Some(AgentRequest::FsWrite(id, params)) => break (id, params),
                                Some(AgentRequest::FsRead(_, _, _)) => continue,
                                Some(other) => panic!("unexpected request: {other:?}"),
                                None => panic!("requests channel closed before FsWrite"),
                            }
                        }
                        out = prompt_fut.as_mut() => {
                            panic!("prompt completed before FsWrite: {out:?}")
                        }
                    }
                }
            })
            .await
            .expect("FsWrite must arrive during prompt");
        assert!(write_params.path.ends_with("out.txt"));
        assert_eq!(write_params.content, "fake wrote this");

        // hold 判别（履约前）：库未自动写盘。
        assert!(
            !dir.join("out.txt").exists(),
            "hold mode must NOT auto-write to disk"
        );

        // 宿主履约（此处模拟写盘成功）→ respond_fs_write 应答 `{}`。
        client
            .respond_fs_write(write_id, Ok(()))
            .await
            .expect("respond_fs_write");

        tokio::time::timeout(std::time::Duration::from_secs(5), prompt_fut.as_mut())
            .await
            .expect("prompt must complete after respond_fs_write")
            .expect("prompt")
    };
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let texts = drain_chunk_texts(&mut updates);
    assert!(
        texts.iter().any(|t| t == "wrote"),
        "agent must echo wrote after respond_fs_write, got {texts:?}"
    );
    // 库在 hold 模式下始终不写盘（写盘归宿主——daemon_agent.rs 覆盖）。
    assert!(
        !dir.join("out.txt").exists(),
        "library must not write in hold mode (host fulfills)"
    );

    client.shutdown().await.expect("shutdown");
}

/// T4B allow_injection 门路径：[`AcpClient::reject_permission`] 以 JSON-RPC
/// 错误应答 pending permission（无选项选定）。fake agent 收错误（无 result）→
/// `option_id = cancelled` → 回执块 `permission:cancelled`（agent 观测到拒绝）。
#[tokio::test]
async fn reject_permission_sends_error_response() {
    let dir = common::temp_dir("perm_reject");
    let mut client = spawn("prompt_permission").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = {
        let prompt_fut = client.prompt(&session, vec!["hi".into()]);
        tokio::pin!(prompt_fut);

        let request = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                req = requests.recv() => req.expect("channel open"),
                out = prompt_fut.as_mut() => {
                    panic!("prompt completed before permission request arrived: {out:?}")
                }
            }
        })
        .await
        .expect("permission request must arrive during prompt");
        let (request_id, _params) = match request {
            AgentRequest::Permission(id, params) => (id, params),
            other => panic!("expected Permission, got {other:?}"),
        };

        // 门拒绝：JSON-RPC 错误应答（非选定选项）。
        client
            .reject_permission(request_id, "injection disabled by daemon policy")
            .await
            .expect("reject_permission");

        tokio::time::timeout(std::time::Duration::from_secs(5), prompt_fut.as_mut())
            .await
            .expect("prompt must complete after reject_permission")
            .expect("prompt")
    };
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let texts = drain_chunk_texts(&mut updates);
    assert!(
        texts.iter().any(|t| t == "permission:cancelled"),
        "agent must observe the rejection (error → no result → cancelled), got {texts:?}"
    );

    client.shutdown().await.expect("shutdown");
}

/// T4B [`AcpClient::prompt_owned`]：拥有型 future（`'static + Send`）可移入
/// spawned task（宿主常驻任务形态）持有并驱动，同时 client 仍可在外部并发
/// 应答 permission（prompt pending 中——继承项 #1 的跨任务钉扎）。
///
/// 判别力：`prompt`（async fn）的 future 借用 `&self`（非 `'static`，无法
/// box 进常驻任务）；`prompt_owned` 克隆连接句柄——本测试若 future 借用
/// client，`tokio::spawn` 移动处即编译失败。
#[tokio::test]
async fn prompt_owned_drives_in_spawned_task_during_permission() {
    let dir = common::temp_dir("prompt_owned");
    let mut client = spawn("prompt_permission").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut requests = client.agent_requests();

    // 拥有型 future：不借用 client → 可移入 spawned task。
    let prompt_fut = client
        .prompt_owned(&session, vec!["hi".into()])
        .expect("prompt_owned");

    // spawned task 驱动 prompt（模拟宿主常驻循环的 prompt 分支）。
    let handle = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), prompt_fut)
            .await
            .expect("prompt must complete within timeout")
            .expect("prompt")
    });

    // prompt pending 中：permission 请求到达 → 外部并发应答（client 未被移走）。
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
        .await
        .expect("permission request must arrive during prompt")
        .expect("channel open");
    let (request_id, _params) = match request {
        AgentRequest::Permission(id, params) => (id, params),
        other => panic!("expected Permission, got {other:?}"),
    };
    client
        .respond_permission(request_id, "allow_once")
        .await
        .expect("respond_permission during prompt");

    let resp = handle.await.expect("spawned task join");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn respond_permission_unknown_id_is_protocol_error() {
    let dir = common::temp_dir("perm_unknown");
    let mut client = spawn("permission").await;
    client.initialize().await.expect("initialize");
    let _session = client.new_session(&dir).await.expect("new_session");
    let _requests = client.agent_requests();
    let err = client
        .respond_permission(acp::RequestId::Number(12345), "allow_once")
        .await
        .expect_err("unknown id must fail");
    assert!(matches!(err, AcpError::Protocol(_)), "got {err:?}");
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fs_requests_auto_served_and_observed() {
    // 库自动履约 fs（能力已通告）+ agent_requests 观测副本。
    let dir = common::temp_dir("fs");
    std::fs::write(
        dir.join("hello.txt"),
        "line one\nline two\nline three\nline four\n",
    )
    .expect("write fixture");
    // fake agent 的 fs 场景以 --fs-dir 为根请求/写入文件。
    let dir_arg = dir.display().to_string();
    let mut client = spawn_with("fs", &["--fs-dir", &dir_arg]).await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    // fake agent 收到 read 响应（line 2-3）与 write 响应后回显。
    let texts = drain_chunk_texts(&mut updates);
    assert!(
        texts.iter().any(|t| t == "read:line two\nline three"),
        "read must serve lines 2-3, got {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "wrote"), "got {texts:?}");

    // 观测副本送达。
    let mut seen_read = false;
    let mut seen_write = false;
    while let Ok(request) = requests.try_recv() {
        match request {
            AgentRequest::FsRead(_, params, scope_denial) => {
                assert!(scope_denial.is_none(), "no fs_read_root set = unrestricted");
                assert!(params.path.ends_with("hello.txt"));
                assert_eq!(params.line, Some(2));
                assert_eq!(params.limit, Some(2));
                seen_read = true;
            }
            AgentRequest::FsWrite(_, params) => {
                assert!(params.path.ends_with("out.txt"));
                assert_eq!(params.content, "fake wrote this");
                seen_write = true;
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }
    assert!(
        seen_read && seen_write,
        "read={seen_read} write={seen_write}"
    );

    // 自动写入真实落盘。
    assert_eq!(
        std::fs::read_to_string(dir.join("out.txt")).expect("out.txt"),
        "fake wrote this"
    );

    client.shutdown().await.expect("shutdown");
}

/// fix round Important 2（scope 判别）：`fs_read_root` 强制——越界读
/// （marker 内容预置）→ 错误应答，marker **不得**离箱；范围内读照常成功。
/// RED（修复前）：`spawn_with_fs_read_root` 不存在（E0599）；且无 scope 门
/// 时越界读成功回显 marker。
#[tokio::test]
async fn fs_read_scope_enforced_when_root_set() {
    let dir = common::temp_dir("fs_scope");
    let root = dir.join("agent_cwd");
    std::fs::create_dir_all(&root).expect("create root");
    // 越界文件 = root 上一级（fake-agent `fs_scope` 场景以 fs_dir.parent()
    // 定位）；marker 内容预置——若 scope 失效，内容将回显离箱。
    std::fs::write(dir.join("outside.txt"), "OUTSIDE_MARKER_4B").expect("write outside");
    std::fs::write(root.join("inside.txt"), "inside content").expect("write inside");

    let root_arg = root.display().to_string();
    let mut client =
        spawn_with_root("fs_scope", &["--fs-dir", &root_arg], Some(root.as_path())).await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&root).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let texts = drain_chunk_texts(&mut updates);
    assert!(
        texts.iter().any(|t| t == "outside:error"),
        "out-of-scope read must get an error response, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "inside:inside content"),
        "in-scope read must still succeed, got {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("OUTSIDE_MARKER_4B")),
        "marker content must NOT leave the box, got {texts:?}"
    );

    // 观测副本携带 scope 判定（宿主审计据此诚实记录 allow/deny）。
    let mut denied_seen = false;
    let mut allowed_seen = false;
    while let Ok(request) = requests.try_recv() {
        match request {
            AgentRequest::FsRead(_, params, denial) => {
                if params.path.ends_with("outside.txt") {
                    assert!(
                        denial.is_some(),
                        "out-of-scope read must carry a denial reason"
                    );
                    denied_seen = true;
                } else if params.path.ends_with("inside.txt") {
                    assert!(denial.is_none(), "in-scope read must not be denied");
                    allowed_seen = true;
                }
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }
    assert!(
        denied_seen && allowed_seen,
        "denied={denied_seen} allowed={allowed_seen}"
    );

    client.shutdown().await.expect("shutdown");
}

/// Minor 1 钉扎：能力未通告（fs_read/fs_write = false）→ fs 请求得 -32601，
/// 不读/写盘（fake agent 收到错误响应 → 回显 read:error / write:error；
/// 修复前 handler 无视 caps → read 成功回显 read:... 块、out.txt 落盘）。
#[tokio::test]
async fn fs_requests_rejected_when_capability_not_advertised() {
    let dir = common::temp_dir("fs_nocaps");
    // 读目标存在：若 handler 越权履约，read 会成功（判别力来源）。
    std::fs::write(dir.join("hello.txt"), "line one\nline two\n").expect("write fixture");
    let dir_arg = dir.display().to_string();
    let args = vec!["fs", "--fs-dir", &dir_arg];
    let mut client = AcpClient::spawn(
        &common::fake_agent_bin().display().to_string(),
        &args,
        None,
        ClientCapabilities::default(), // fs_read=false, fs_write=false
    )
    .await
    .expect("spawn fake agent");
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    // fake agent 收到错误响应 → 回显 error 块（而非 read 内容 / wrote）。
    let texts = drain_chunk_texts(&mut updates);
    assert!(texts.iter().any(|t| t == "read:error"), "got {texts:?}");
    assert!(texts.iter().any(|t| t == "write:error"), "got {texts:?}");
    assert!(
        !texts
            .iter()
            .any(|t| t.starts_with("read:line") || t == "wrote"),
        "fs must not be served when caps not advertised, got {texts:?}"
    );

    // 不写盘：out.txt 不得出现。
    assert!(
        !dir.join("out.txt").exists(),
        "write must not hit disk when fs_write not advertised"
    );

    // 越权请求仍转发观测（AgentRequest::Other，方法名可审计）。
    let mut seen_methods = Vec::new();
    while let Ok(request) = requests.try_recv() {
        if let AgentRequest::Other(_, method, _) = request {
            seen_methods.push(method);
        } else {
            panic!("fs request without capability must not surface as FsRead/FsWrite: {request:?}");
        }
    }
    assert!(
        seen_methods.contains(&"fs/read_text_file".to_string())
            && seen_methods.contains(&"fs/write_text_file".to_string()),
        "rejected fs requests must stay observable, got {seen_methods:?}"
    );

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn exotic_requests_forwarded_and_rejected() {
    // terminal/*（v1 无）与未知方法：转发观测 + -32601 应答（agent 不挂起）。
    let dir = common::temp_dir("exotic");
    let mut client = spawn("exotic").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let mut requests = client.agent_requests();

    let resp = client
        .prompt(&session, vec!["hi".into()])
        .await
        .expect("prompt");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let mut seen_terminal = false;
    let mut seen_other = false;
    while let Ok(request) = requests.try_recv() {
        match request {
            AgentRequest::Terminal(_, _) => seen_terminal = true,
            AgentRequest::Other(_, method, _) => {
                assert_eq!(method, "tessera/unknown_thing");
                seen_other = true;
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }
    assert!(seen_terminal && seen_other);
    let texts = drain_chunk_texts(&mut updates);
    assert!(texts.iter().any(|t| t == "exotic done"));

    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn version_selected_by_agent_is_rejected() {
    // agent 响应选定 v2：v1-only SDK（`unstable_protocol_v2` 关）在协商完成前
    // 即以 -32600 拒绝该响应（SDK 内部版本闸），库映射为 Agent——版本选择
    // 不可达本库的版本检查分支。brief 钉扎的 Version(n) 路径是 agent 以
    // -32022 显式拒绝（见 version_rejected_by_agent）。
    let mut client = spawn("bad_version").await;
    let err = client.initialize().await.expect_err("version mismatch");
    assert!(matches!(err, AcpError::Agent(_)), "got {err:?}");
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn version_rejected_by_agent() {
    // agent 以 -32022 拒绝 → AcpError::Version(-32022)（brief 钉扎）。
    let mut client = spawn("version_error").await;
    let err = client.initialize().await.expect_err("version rejection");
    assert!(
        matches!(err, AcpError::Version(v) if v == -32022),
        "got {err:?}"
    );
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn agent_error_response_maps_to_agent() {
    let dir = common::temp_dir("agent_error");
    let mut client = spawn("agent_error").await;
    client.initialize().await.expect("initialize");
    let err = client
        .new_session(&dir)
        .await
        .expect_err("session/new error");
    assert!(matches!(err, AcpError::Agent(_)), "got {err:?}");
    assert!(err.to_string().contains("invalid cwd"), "got {err}");
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn new_session_without_initialize_is_protocol_error() {
    // brief API 顺序：initialize 必须先于 new_session/prompt。
    let dir = common::temp_dir("order");
    let mut client = spawn("full").await;
    let err = client
        .new_session(&dir)
        .await
        .expect_err("must require initialize");
    assert!(matches!(err, AcpError::Protocol(_)), "got {err:?}");
    client.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn updates_channel_closes_on_driver_end() {
    // 驱动任务结束（agent 退出）→ updates receiver 关闭（recv → None）。
    let dir = common::temp_dir("close");
    let mut client = spawn("exit_mid").await;
    client.initialize().await.expect("initialize");
    let session = client.new_session(&dir).await.expect("new_session");
    let mut updates = client.updates();
    let _requests = client.agent_requests();
    let _ = client.prompt(&session, vec!["hi".into()]).await;
    // 排干后 channel 最终关闭。
    let mut closed = false;
    for _ in 0..50 {
        if updates.recv().await.is_none() {
            closed = true;
            break;
        }
    }
    assert!(closed, "updates channel must close");
    client.shutdown().await.expect("shutdown");
}
