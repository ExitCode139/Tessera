//! # acp — ACP (Agent Client Protocol) v1 客户端库
//!
//! Task 4A（Tessera Phase 1）：包装官方 Rust SDK `agent-client-protocol`
//! （D8 定案：包装不手写；精确钉版 `=5.10.0`），stdio/NDJSON JSON-RPC 2.0，
//! v1 only（v2 隔离于 SDK 的 `unstable_protocol_v2` opt-in，本库不启用）。
//!
//! ## 架构
//!
//! - **子进程自管**：[`AcpClient::spawn`] 用 `tokio::process::Command` 启动
//!   agent（unix：`process_group(0)` 新进程组），SDK 传输层
//!   `ByteStreams` 桥接子进程管道（`tokio-util` compat）。不用 SDK 的
//!   `AcpAgent`——其 Windows 路径只 kill 直接子进程，进程树保证归本库
//!   （Review Focus #1 / Phase 0 minor #2）。
//! - **进程树 kill**：unix = `killpg` SIGTERM → 宽限 → **无条件** `killpg`
//!   SIGKILL 整组清扫（child 宽限内提前退出也清扫——忽略 SIGTERM 的
//!   descendant 不留孤儿窗口，Review Important 1）；Windows = `taskkill /pid
//!   <child> /T /F`（无新依赖）。`Drop` 兜底同样 kill 树（防孤儿）。
//! - **SDK 模型映射**：SDK `connect_with` 为 run-to-completion；本库在驱动
//!   任务里运行连接（闭包发 `initialize` 后驻留至 EOF），入站通知/请求经
//!   builder 类型化 handler 转发到 `tokio::mpsc` channel，形成 brief 的
//!   pull 式 `updates()` / `agent_requests()` API。
//!
//! ## 线格式事实（T0 spike 钉扎）
//!
//! NDJSON 帧；`protocolVersion` 整数（v1 = [`PROTOCOL_VERSION`]）；
//! `session/update` 判别字段 `sessionUpdate`；permission 响应
//! `{outcome:{outcome:"selected",optionId}}`；stopReason `end_turn`。
//!
//! **JSON-RPC id 必须逐字回显**：SDK 生成的请求 id 是 **UUID 字符串**
//! （非整数）；agent 端响应/通知必须把收到的 `id` 原样带回。整数强转
//! （如 `as_i64`）是悬挂陷阱——响应 id 不匹配 → 请求永久挂起（T4A 开发
//! 期实证，见 task-4A-report.md §5）。T4B/T8 写 fake/真实 agent 侧代码时
//! 以 id 值直传（serde `Value` 级别），勿做类型归一。
//!
//! ## fake-agent 复用契约（T4B / T8）
//!
//! 脚本化 ACP server 二进制 `fake-agent`（源码
//! `tests/common/fake_agent_bin/main.rs`，本包 `[[bin]]` 目标）：
//!
//! ```text
//! fake-agent <scenario> [--pid-file <path>] [--fs-dir <path>]
//! ```
//!
//! - 场景（argv[1]）：`full`（生命周期）、`startup_info`（pi-acp 式
//!   `_meta.piAcp.startupInfo` 首块）、`unknown_updates`（未知 `sessionUpdate`
//!   类型）、`permission`（session/new 后主动 permission 请求→等待应答→回执块）、
//!   `prompt_permission`（**prompt 进行中**发射 permission（id 905，toolCall
//!   kind=execute + rawInput.command 富化）→等待应答→回执块；T4B 继承项 #1
//!   死锁修复钉扎）、`perm_exit`（发射 permission（id 906）后**立即退出**（码
//!   3）——T4B 断连清理钉扎：宿主常驻循环观测 requests 关闭 → auto-reject
//!   pending + 清理）、`fs`（fs 读/写请求往返）、`malformed`（流中畸形 JSON 帧）、
//!   `garbage_init`（initialize 位置畸形帧 + 退出）、`exit_mid`（会话中途退出码
//!   3）、`bad_version`（initialize 响应 v2）、`version_error`（initialize 错误
//!   -32022）、`agent_error`（session/new 错误响应）、`exotic`（terminal/未知
//!   方法请求）、`tree`（派生孙进程 + 最小生命周期）、`trap_term`（**unix
//!   only**：派生忽略 SIGTERM 的孙进程且 child 立即退出——树 kill 无条件
//!   清扫钉扎；Windows 下退出码 2）、`mcp_echo`（**T8**：session/new 收到的
//!   `mcpServers` 经 `--mcp-echo <path>` 落盘——MCP-over-ACP 端到端线格式
//!   断言；仅本副本，tessd 副本无此场景）。
//! - 协议行为：stdio NDJSON；initialize/session/new/session/prompt 应答、
//!   `session/update` 流、`session/request_permission` / `fs/*` 请求发射；
//!   对未知客户端请求回 `-32601`；stdin EOF 后退出码 0。
//! - **复用方式**：
//!   - 本包集成测试：`env!("CARGO_BIN_EXE_fake-agent")`。
//!   - 跨包（T4B/T8）：`cargo build -p acp --bin fake-agent` 后按
//!     `${CARGO_TARGET_DIR:-target}/debug/fake-agent[.exe]` 定位；或依赖
//!     本库并在包内复制该二进制源码（脚本逻辑自包含、无库依赖，仅
//!     serde/serde_json）。
//!
//! ## R7 层次覆盖（brief 验收）
//!
//! 本任务覆盖 **逻辑层**（单元测试：error 映射、类型构造）与 **接口层**
//! （fake-agent 协议测试：生命周期/畸形/断连/permission/树 kill）。
//! **UI 层** = T4B 的 CLI 覆盖（库任务注明，见 task-4A-report.md）。

pub mod client;
pub mod error;
pub mod types;

pub use client::{AcpClient, PromptFuture};
pub use error::AcpError;
pub use types::{
    AgentCapabilities, AgentRequest, ClientCapabilities, ContentBlock, FsReadTextFileParams,
    FsWriteTextFileParams, InitializeResult, McpEnvVariable, McpServerStdioSpec, PROTOCOL_VERSION,
    PermissionOptionKind, PromptResponse, RequestId, RequestPermissionParams, ServerNotification,
    SessionId, SessionNotification, SessionUpdate, StopReason, ToolKind,
};
