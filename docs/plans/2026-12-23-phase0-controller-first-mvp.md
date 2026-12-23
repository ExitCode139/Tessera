# Tessera Phase 0 实施计划：Controller-First MVP

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 4–6 周内交付可用的 Tessera MVP：`tessd` 守护进程托管 tmux/PTY 会话，经 shell integration 结构化命令块，暴露 MCP 最小工具集，并与一个真实 coding agent 跑通"读上下文 → 建议 → 审批 → 注入 → 回流"闭环（设计文档 §8 Phase 0）。

**Architecture:** controller-first（设计文档 §3.1 方案 B）：`tessd` 为常驻守护进程，拥有全部会话状态；agent 经 stdio MCP 子进程（`tessd mcp`）连接，代理到守护进程的本地 IPC；一切输入注入经过审批 bridge（建议模式）并写入审计日志。SessionBackend 三实现共享最小契约，Phase 0 实现 Tmux + Pty 两个后端，PtyBackend 兼作风险 8 的兜底主路径候选。

**Tech Stack:** Rust（edition 2024，MSRV 1.85）；tokio（运行时/IPC）；portable-pty（PTY/ConPTY）；rmcp（MCP Rust SDK）；serde/serde_json；clap（CLI）；tmux control mode 为手写行协议解析。全部依赖 MIT/Apache/BSD/ISC（许可边界，设计文档 §6）。

**Spec:** `docs/design/终端设计文档.md` v0.4。本计划实现其 §8 Phase 0；§3（数据流与不变量）、§4.3–4.6（分层）、§9（隐私）、§10（风险 8/5/3）配合阅读。立项书：`docs/立项书.md`。

## Global Constraints

- 许可 MIT；任何新依赖必须为 MIT/ISC/Apache/BSD，落库前复核许可证（设计文档 §6；Warp AGPL 代码零复制）。
- 不变量：一切进入终端的输入经过审批 bridge 并写入审计日志；agent 永不直接持有 PTY 句柄（§3.3）。silent-exec 事故 = 0。
- MCP 仅暴露最小工具集：`terminal.read_scrollback`、`terminal.send_input`、`session.list`；tool schema 带版本号（§4.4）。
- shell integration 仅 bash/zsh（fish/PowerShell 为 Phase 1，§7 非目标 5）。
- 无网络监听：MCP 走 stdio 代理；IPC 仅本地（unix socket / Windows named pipe）（§9.3）。
- 平台：Phase 0 运行时验证在 macOS/Linux（bash/zsh）；Windows 必须编译通过并过 CI（PtyBackend 经 ConPTY 编译期可用；运行时验证属 Phase 3）。
- 性能：MCP 工具调用往返 P95 < 300 ms（本地）；tessd 常驻内存 < 100 MB（1000 命令 scrollback 场景），Phase 0 实测记录（§8）。
- 范围防线（§8）：进度紧张按序裁剪 PtyBackend 高级能力 → 非 tmux 抽象预留；TmuxBackend 保持完整。**数据通路 spike（Task 0）与 MCP 闭环（Task 9）不可裁剪**——失败即触发路线复审，而非延期。

## Review Focus

1. 全屏 TUI（vim/less/htop）输出无 OSC 133 标记 → 必须产出 `structured=false` 退化块，不得伪造结构（§4.5(5)）。→ Task 5 测试钉住。
2. 多行命令与快速连续命令 → 块边界不得粘连或误切（识别准确率 ≥ 90% 含多行命令、退出码、cwd 变更）。→ Task 5 语料测试钉住。
3. 用户审批前 agent 连续两次 `terminal.send_input` 同一 pane → 按 pane 串行排队，不覆盖、不乱序（§4.6 多 agent 并发注入）。→ Task 6 测试钉住。
4. MCP client 调用中途断开 → 无死锁、无泄漏的 pending 审批、事件总线不阻塞。→ Task 7 测试钉住。
5. tmux server 死亡或 pane 被手动关闭 → 后端产出错误/销毁事件，tessd 不 panic。→ Task 4 测试钉住。

## File Structure

```
crates/
  session/src/
    lib.rs            # SessionBackend 契约 + SessionEvent + PaneId（已有骨架）
    pty.rs            # PtyBackend：portable-pty 生成/捕获/注入（ConPTY 同一路径）
    tmux.rs           # TmuxBackend：control mode 连接、pipe-pane、pane 管理
    integration.rs    # shell integration 脚本（bash/zsh）生成与注入
  context/src/
    lib.rs            # CommandBlock（已有骨架）
    osc133.rs         # OSC 133 增量解析器（纯 Rust，无 FFI）
    blocks.rs         # 事件流 → CommandBlock 组装器（含退化策略）
  protocol/src/
    lib.rs            # ApprovalDecision（已有骨架）
    bridge.rs         # 审批 bridge：建议模式、pending 队列、按 pane 串行
    audit.rs          # append-only 审计日志（JSONL；哈希链为 Phase 1）
    ipc.rs            # 守护进程 IPC server/client（unix socket / named pipe）
    mcp.rs            # rmcp server：最小工具集 + schema 版本声明
  tessd/src/
    main.rs           # 入口：tokio runtime + 子命令（daemon / mcp）
    host.rs           # EventBus + SessionHost：后端注册、生命周期、事件聚合
    mcp_proxy.rs      # `tessd mcp`：stdio MCP 子进程 → IPC 代理
  tess/src/
    main.rs           # CLI：status / approve list|yes|no / sessions（clap）
tests/
  eval/               # 评测集 v0：命令序列语料 + 指标 harness（Task 10）
docs/plans/
  spike-results.md    # Task 0 spike 结论记录
```

**决策注记（builder 决定，与设计文档相容）：** §8 提到"可借助 libghostty-vt 的状态读取与 OSC 133 选区能力"——Phase 0 对 OSC 133 采用**纯 Rust 增量解析器**（标记协议简单：`ESC ] 133 ; A/B/C/D`），避免先引入 C ABI 构建复杂度；若 scrollback 读取被证明需要屏幕状态，libghostty-vt 绑定升级为 Phase 0 可选任务。与"可借助"的允许性措辞一致，且符合范围防线。

**依赖引入节奏：** Task 1 起按任务实际使用引入（tokio、serde、portable-pty、rmcp、clap），不预声明（避免 unused dependency 警告）。

---

### Task 0 (Spike)：tmux OSC 133 数据通路验证【风险 8，不可裁剪】

**Files:**
- Create: `docs/plans/spike-results.md`（一次性实验记录，非生产代码）

**目标：** 验证"注入 integration → tmux pane → OSC 133 标记存活 → control mode / pipe-pane 回读"全链路（§4.3 数据通路前置验证、§10 风险 8）。

- [ ] **Step 1: 环境准备** — 确认本机 tmux ≥ 3.x；手动启动一个测试 bash tmux 会话。
- [ ] **Step 2: 注入与捕获实验** — 写最小 bash integration 脚本（prompt 前 `ESC]133;A`、命令执行前 `ESC]133;B`、输出结束 `ESC]133;C` 并附退出码），用 `tmux send-keys` 注入 pane；运行 `ls` 等命令后用 `tmux capture-pane -p -e -J` 与 `pipe-pane -O -e` 捕获，检查标记是否存活。
- [ ] **Step 3: control mode 验证** — `tmux -C -u` 连接，`send-keys` 驱动命令，检查 `%output`/pipe-pane 流中 OSC 133 字节是否完整回读。
- [ ] **Step 4: 记录结论** — 写入 `docs/plans/spike-results.md`：通过 → TmuxBackend 走主路径；失败 → 记录失败点与证据，**触发路线复审**（设计文档 §8：PtyBackend 转主路径，TmuxBackend 降级或搁置）。
- [ ] **Step 5: Commit** — `git add docs/plans/spike-results.md && git commit -m "docs: phase 0 spike — OSC 133 x tmux data path verification"`

**退出标准：** 明确结论（通过/失败 + 可复现证据），不接受"看起来可行"。

---

### Task 1：事件总线 + 守护进程骨架

**Files:**
- Modify: `crates/tessd/Cargo.toml`（+tokio, +clap）
- Modify: `crates/tessd/src/main.rs`
- Create: `crates/tessd/src/host.rs`
- Test: `crates/tessd/tests/event_bus.rs`

**Interfaces:**
- Consumes: `session::SessionEvent`、`session::PaneId`
- Produces: `tessd::host::EventBus`（`new(capacity: usize) -> EventBus`、`subscribe() -> broadcast::Receiver<SessionEvent>`、`publish(evt: SessionEvent) -> Result<(), BroadcastError>`）；`SessionHost`（后端注册表，Task 2 填充）；`tessd` 子命令 `daemon`（占位启动）

- [ ] **Step 1: 写失败测试** `event_bus.rs`：

```rust
use session::SessionEvent;
use tessd::host::EventBus;

#[tokio::test]
async fn bus_delivers_events_in_order() {
    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    bus.publish(SessionEvent::Output { pane: "p1".into(), bytes: vec![1] }).unwrap();
    bus.publish(SessionEvent::CommandBlock {
        pane: "p1".into(), command: "ls".into(), exit_code: Some(0), structured: true,
    }).unwrap();
    assert!(matches!(rx.recv().await.unwrap(), SessionEvent::Output { .. }));
    assert!(matches!(rx.recv().await.unwrap(), SessionEvent::CommandBlock { .. }));
}

#[tokio::test]
async fn late_subscriber_gets_no_history() {
    let bus = EventBus::new(16);
    bus.publish(SessionEvent::Output { pane: "p1".into(), bytes: vec![1] }).unwrap();
    let mut rx = bus.subscribe();
    assert!(rx.try_recv().is_err());
}
```

- [ ] **Step 2: 运行确认失败** — `cargo test -p tessd`：FAIL（`EventBus` 未定义）。
- [ ] **Step 3: 实现** — `host.rs`：`EventBus` 包装 `tokio::sync::broadcast`；`SessionHost` 持后端句柄列表与 `EventBus`（Phase 0 先空壳）。`main.rs`：clap 子命令 `daemon`（打印启动信息占位）+ tokio 入口。
- [ ] **Step 4: 运行确认通过** — `cargo test -p tessd` PASS；`cargo clippy --workspace -- -D warnings` 无警告。
- [ ] **Step 5: Commit** — `git commit -m "feat(tessd): event bus and daemon skeleton"`

---

### Task 2：PtyBackend（portable-pty）+ 契约 async 化

**Files:**
- Modify: `crates/session/Cargo.toml`（+portable-pty, +tokio）
- Modify: `crates/session/src/lib.rs`（`SessionBackend` 迁移为原生 `async fn`，edition 2024/MSRV 1.85 支持）
- Create: `crates/session/src/pty.rs`
- Test: `crates/session/tests/pty_backend.rs`

**Interfaces:**
- Consumes: `SessionBackend`、`SessionEvent`、`PaneId`
- Produces: `session::pty::PtyBackend::spawn(shell: &str, args: &[&str], bus: EventBus) -> Result<PtyBackend, PtyError>`；`list_panes() -> Vec<PaneId>`；`send_input(pane, text)`；输出字节经 `EventBus::publish(Output)` 回流。退出码检测不在本任务（依赖 Task 3 integration 标记）。

- [ ] **Step 1: 写失败测试**：

```rust
#[tokio::test]
async fn pty_echoes_injected_input() {
    let bus = EventBus::new(16);
    let backend = PtyBackend::spawn("/bin/sh", &[], bus.clone()).unwrap(); // Windows CI 上跳过：cfg(unix)
    let pane = backend.list_panes().await.remove(0);
    backend.send_input(&pane, "echo hello-tessera\n").await.unwrap();
    // 5 秒内从 bus 收到包含 b"hello-tessera" 的 Output 事件
}
```

Windows 上以 `#[cfg(unix)]` 门控（ConPTY 运行时验证属 Phase 3，编译期经 portable-pty 可用）。

- [ ] **Step 2: 运行确认失败** — `cargo test -p session` FAIL。
- [ ] **Step 3: 实现** — `pty.rs`：portable-pty `TaskSizeSpec`  spawn；读线程（`spawn_blocking`）把字节 publish 到 bus；`send_input` 写 pty master。pane id = 后端分配的稳定字符串。shell 退出 → publish 销毁事件并移除 pane。
- [ ] **Step 4: 运行确认通过** — `cargo test -p session` PASS。
- [ ] **Step 5: Commit** — `git commit -m "feat(session): PtyBackend via portable-pty"`

---

### Task 3：shell integration 注入组件（bash/zsh）

**Files:**
- Create: `crates/session/src/integration.rs`
- Modify: `crates/session/src/lib.rs`（导出 integration 模块）
- Test: `crates/session/tests/integration.rs`

**Interfaces:**
- Produces: `session::integration::bash_script() -> &'static str`、`zsh_script() -> &'static str`（输出带 OSC 133 标记 + 退出码 + cwd 的 PROMPT_COMMAND/precmd 脚本）；`integration::inject_into(pane, shell) -> Result<(), IntegrationError>`（经 `SessionBackend::send_input` 注入 `source` 引导命令）；`integration::detect_shell(pane) -> Option<Shell>`（Bash/Zsh/Unknown）。
- Consumes: Task 2 的 `PtyBackend`（Task 4 的 `TmuxBackend` 复用同一路径）。

**脚本要求（§4.5(1)）：** 每个命令块发出 `ESC]133;A`（prompt）、`ESC]133;B`（命令开始）、`ESC]133;C`（输出结束）标记；`ESC]133;D;<exit_code>` 退出码；prompt 中嵌入 cwd。标记用 `\a`（BEL）终止。

- [ ] **Step 1: 写失败测试** — 在 `PtyBackend` 中 spawn `/bin/bash`，注入 integration，发送 `pwd` 与 `false`（退出码 1），断言 bus 收到的字节流含 `]133;A`、`]133;B`、`]133;C`、`]133;D;1` 标记序列。
- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — `integration.rs`：脚本以 `PROMPT_COMMAND`（bash）/ `precmd`+`preexec`（zsh）实现；注入 = 发送 `test -f ~/.tessera/integration.bash && source ~/.tessera/integration.bash` 类引导命令（脚本内容先落盘到用户缓存目录）。
- [ ] **Step 4: 运行确认通过** — PASS。
- [ ] **Step 5: Commit** — `git commit -m "feat(session): bash/zsh shell integration injection"`

---

### Task 4：TmuxBackend（control mode）【依赖 Task 0 结论】

**Files:**
- Modify: `crates/session/Cargo.toml`（无新依赖：手写行协议）
- Create: `crates/session/src/tmux.rs`
- Test: `crates/session/tests/tmux_backend.rs`（需本机 tmux；CI 上 `#[cfg]` 门控或安装 tmux）

**Interfaces:**
- Produces: `session::tmux::TmuxBackend::attach(session_name: &str, bus: EventBus) -> Result<TmuxBackend, TmuxError>`（`tmux -C -u` 子进程 + control pipe）；`list_panes()`（解析 `%begin/%end` pane 列表）；`send_input(pane, text)`（`send-keys -t -l` + Enter）；输出捕获（`pipe-pane -O -e -t <pane>` 或 `%output` 订阅）。
- 若 Task 0 结论为失败：本任务改为**记录降级决定**（PtyBackend 主路径），仅实现最小 stub 并标注，不继续投入。

- [ ] **Step 1: 写失败测试** — 创建测试用 tmux 会话（新 session，非用户现有），attach 后 `list_panes()` 非空；`send_input` 注入 `echo tmux-hello`，bus 收到含该字符串的 Output。
- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — control mode 行解析（`%output`、`%layout-change`、`%pane-died`、`%begin/%end`）；pane 死亡 → publish 销毁事件（Review Focus 5：不 panic）。
- [ ] **Step 4: 运行确认通过** — PASS；附加测试：kill tmux server → tessd 侧收到错误事件、进程存活。
- [ ] **Step 5: Commit** — `git commit -m "feat(session): TmuxBackend via control mode"`

---

### Task 5：OSC 133 解析器 + 命令块组装器【退出标准核心】

**Files:**
- Modify: `crates/context/Cargo.toml`（+session 依赖）
- Create: `crates/context/src/osc133.rs`、`crates/context/src/blocks.rs`
- Test: `crates/context/tests/osc133.rs`、`crates/context/tests/blocks.rs`
- Create: `tests/eval/command_sequences/`（识别准确率语料，Task 10 复用）

**Interfaces:**
- Consumes: `session::SessionEvent`
- Produces: `context::osc133::Osc133Parser::new()` + `feed(&mut self, bytes: &[u8]) -> Vec<RawMark>`（增量、跨 chunk 安全）；`context::blocks::BlockAssembler::new()` + `push(event: SessionEvent) -> Option<CommandBlock>`（流式组装）+ `feed_all(&mut self, parser: &mut Osc133Parser, bytes: &[u8]) -> Vec<CommandBlock>`（批量便捷入口，测试用）；组装产物为 `CommandBlock{pane, command, cwd, exit_code, output, duration_ms, timestamp, structured}`；无标记流 → 时间戳切片退化块 `structured=false`（§4.5(5)）。

- [ ] **Step 1: 写失败测试** `osc133.rs`：

```rust
#[test]
fn splits_marked_stream_into_one_block() {
    let stream = b"\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07f1\nf2\x1b]133;D;0\x07\x1b]133;A\x07$ ".to_vec();
    let mut p = Osc133Parser::new();
    let blocks = BlockAssembler::new().feed_all(&mut p, &stream);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].command, "ls");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert!(blocks[0].structured);
}

#[test]
fn marker_split_across_chunks_is_safe() {
    // 把同一字节流按 3 字节分块喂入，断言结果与整块一致
}

#[test]
fn unmarked_stream_degrades_to_unstructured() {
    let stream = b"vim file\x1b[2J\x1b[H\x1b[1;1H".to_vec(); // 全屏 TUI 风格输出
    let blocks = /* assembler.feed_all */;
    assert!(!blocks.is_empty());
    assert!(blocks.iter().all(|b| !b.structured)); // Review Focus 1
}

#[test]
fn multiline_command_is_one_block() {
    // "for i in 1 2; do\n echo $i\n done\n" 多行命令 → 单块，command 含换行
}
```

- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — `osc133.rs` 增量状态机（处理 BEL/ST 终止、跨 chunk 残留）；`blocks.rs` 组装 + 退化切片（时间戳分块，≥2s 无标记视为新块）。
- [ ] **Step 4: 运行确认通过** — PASS。
- [ ] **Step 5: 建准确率语料** — `tests/eval/command_sequences/`：≥20 组真实 bash/zsh 命令序列（含多行、heredoc、退出码非零、cwd 变更、cd 后执行），期望块数与字段以 JSON 标注。
- [ ] **Step 6: Commit** — `git commit -m "feat(context): OSC 133 parser and command block assembler"`

---

### Task 6：审批 bridge + 审计日志【安全不变量】

**Files:**
- Modify: `crates/protocol/Cargo.toml`（+serde, +serde_json, +tokio）
- Create: `crates/protocol/src/bridge.rs`、`crates/protocol/src/audit.rs`
- Test: `crates/protocol/tests/bridge.rs`

**Interfaces:**
- Consumes: `session::SessionBackend`（注入执行者）、`ApprovalDecision`
- Produces: `protocol::bridge::ApprovalBridge::new(backend, audit) -> ApprovalBridge`；`request_injection(pane, text, source: AgentSource) -> ApprovalId`（**不直接注入**：创建 pending 审批，返回 id）；`resolve(approval_id, ApprovalDecision)`（批准 → 调 backend 注入；拒绝 → 丢弃）；同一 pane 的 pending 按 FIFO 串行（Review Focus 3）。`protocol::audit::AuditLog::open(path) -> AuditLog`；`log(entry: AuditEntry{ts, agent, session, pane, command, decision})`（append-only JSONL；哈希链 Phase 1，§4.6）。

- [ ] **Step 1: 写失败测试**：

```rust
#[tokio::test]
async fn unapproved_input_never_reaches_backend() {
    // request_injection 后，backend mock 未收到任何输入；audit 有 pending 记录
}

#[tokio::test]
async fn approvals_resolve_in_fifo_order_per_pane() {
    // 同一 pane 两次 request；先批准 #2 再批准 #1 → 注入顺序仍为 #1、#2（Review Focus 3）
}

#[tokio::test]
async fn rejection_writes_audit_and_injects_nothing() { /* Reject → 无注入 + decision=reject 审计 */ }
```

- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — `bridge.rs`：pending 队列（HashMap<PaneId, VecDeque<ApprovalId>>）；`resolve` 仅当队首可决策时执行。`audit.rs`：JSONL append + fsync 策略（每次写入 flush）。
- [ ] **Step 4: 运行确认通过** — PASS。
- [ ] **Step 5: Commit** — `git commit -m "feat(protocol): approval bridge and append-only audit log"`

---

### Task 7：MCP server（rmcp）+ IPC + `tessd mcp` 代理

**Files:**
- Modify: `crates/protocol/Cargo.toml`（+rmcp）；`crates/tessd/Cargo.toml`（+protocol, +serde_json）
- Create: `crates/protocol/src/ipc.rs`、`crates/protocol/src/mcp.rs`、`crates/tessd/src/mcp_proxy.rs`
- Test: `crates/protocol/tests/mcp_tools.rs`

**Interfaces:**
- Produces: `protocol::ipc::IpcServer::bind(path) -> IpcServer`（unix socket；Windows 用 named pipe，Phase 0 仅 Unix 运行时验证）+ `IpcClient::connect(path)`；请求枚举 `IpcRequest::{ListSessions, ReadScrollback{pane, range}, RequestInjection{pane, text}, ResolveApproval{id, decision}}`（serde JSON 行协议）。`protocol::mcp::run_mcp_server(ipc: IpcClient) -> Result<()>`：工具 `terminal.read_scrollback`、`terminal.send_input`、`session.list`（schema 带 `version: 1` 声明；`send_input` 经 bridge 走审批，**不直接注入**）。`tessd mcp` 子命令：stdio 拉起 MCP server 并连接守护进程 IPC。
- 渐进披露（风险 3）：Phase 0 仅注册上述 3 工具，不做动态加载。

- [ ] **Step 1: 写失败测试** `mcp_tools.rs` — 用 rmcp 测试客户端（或手写 JSON-RPC over stdio）：`session.list` 返回 pane 列表；`terminal.send_input` 返回 pending 审批 id 且 backend 未注入；`resolve` 后注入发生。
- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — `ipc.rs` 行协议 server/client；`mcp.rs` rmcp server 装配（工具 handler 全部经 IPC → bridge）；`mcp_proxy.rs` 子命令。断开处理（Review Focus 4）：client 掉线 → 取消在途请求、pending 审批保留待决策、bus 不阻塞。
- [ ] **Step 4: 运行确认通过** — PASS；附加：中途断开测试。
- [ ] **Step 5: Commit** — `git commit -m "feat(protocol): MCP minimal toolset over IPC with approval bridge"`

---

### Task 8：`tess` CLI（审批与会话总览）

**Files:**
- Modify: `crates/tess/Cargo.toml`（+clap, +serde, +tokio）
- Modify: `crates/tess/src/main.rs`
- Test: `crates/tess/tests/cli.rs`（对 IPC 层 mock/回环）

**Interfaces:**
- Consumes: `protocol::ipc::IpcClient`（从 protocol crate 复用；`crates/tess/Cargo.toml` +protocol 依赖）
- Produces: `tess status`（守护进程存活 + 会话数）；`tess approve list`（pending 审批表：id/agent/pane/命令）；`tess approve <id> yes|no`；`tess sessions`（pane 列表）。

- [ ] **Step 1: 写失败测试** — 起一个测试 IpcServer + 一个 pending 审批，CLI 函数 `approve(id, yes)` 返回成功且 bridge 收到 Resolve。
- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — clap 子命令树；输出为纯文本表格（TUI 属后续阶段，§3.1 Control Surface 的 TUI 不在 Phase 0 退出标准内）。
- [ ] **Step 4: 运行确认通过** — PASS。
- [ ] **Step 5: Commit** — `git commit -m "feat(tess): approval and session CLI"`

---

### Task 9：端到端闭环【不可裁剪】

**Files:**
- Create: `docs/plans/e2e-demo.md`（演示脚本与实测记录）
- Create: `scripts/e2e_demo.sh`（可复现演示）

**Interfaces:**
- Consumes: Task 1–8 全部产物。
- Produces: 可复现的闭环演示 + 实测记录。

**场景（§8 Phase 0 第 5 条）：** 用户在 tmux/PTY 会话中工作；Claude Code（或 Codex CLI）配置 `tessd mcp` 为 MCP server；agent 调 `terminal.read_scrollback` 读取"最近失败了什么"→ 提议修复命令 → `terminal.send_input` 产生 pending 审批 → 用户 `tess approve <id> yes` → 命令以键入语义注入 → 退出码与输出回流事件总线 → 审计日志记录全链路。

- [ ] **Step 1: 配置真实 agent** — 在测试机配置 Claude Code（或 Codex CLI）指向 `tessd mcp`。
- [ ] **Step 2: 跑通脚本场景** — 执行 `scripts/e2e_demo.sh`，记录每步结果到 `docs/plans/e2e-demo.md`（含 agent 读到的命令块样例、审批交互、注入后输出回流）。
- [ ] **Step 3: 安全核验** — 断言：未审批无任何注入（审计日志可证）；agent 进程无 PTY 句柄（代码路径审查：仅经 IPC）。
- [ ] **Step 4: Commit** — `git commit -m "test: end-to-end closed loop with real agent (phase 0 exit gate)"`

**退出标准（本任务）：** 闭环演示可复现；silent-exec = 0。

---

### Task 10：评测集 v0 + 指标 harness【退出标准度量】

**Files:**
- Create: `tests/eval/corpus_v0.md`（采集方法 + 初始条目）
- Create: `tests/eval/metrics_harness/`（指标脚本或 bin）
- Modify: 根 `Cargo.toml`（如 harness 为 workspace bin 则加 member）

**Interfaces:**
- Produces: 三项退出标准度量（§8 Phase 0）：
  1. **命令块识别准确率 ≥ 90%**：Task 5 语料（≥20 组 bash/zsh 序列，含多行/退出码/cwd）上块数与字段命中率；
  2. **MCP 往返 P95 < 300 ms**：本地 harness 对 3 工具各 N≥100 次调用，统计 P95；
  3. **内存 < 100 MB**：1000 命令 scrollback 场景下 tessd RSS 实测。
- 另产出 **评测集 v0 定义**（立项书跟进项 1）：从真实失败会话采集 10–20 条"我刚在这个分支跑了什么/为什么失败"类问题（采集方法：用户本人一周真实工作会话 + 人工标注期望答案），A/B 基线 = 裸 scrollback 文本；命中率度量 Phase 0 建立 harness，≥80% 达标线属北极星（Phase 1 校准）。

- [ ] **Step 1: 写失败测试/harness** — metrics_harness 对已知输入应报告准确率/延迟/内存三项指标（初始 FAIL：未实现）。
- [ ] **Step 2: 实现 harness** — 准确率：跑 Task 5 语料对比期望 JSON；延迟：tokio 计时统计；内存：`/proc` 或平台 API 采样 RSS。
- [ ] **Step 3: 运行并记录** — 三项指标实测值写入 `docs/plans/phase0-exit-report.md`（含未达标项与原因）。
- [ ] **Step 4: 评测集 v0 采集** — 按 `corpus_v0.md` 方法采集初始条目并标注。
- [ ] **Step 5: Commit** — `git commit -m "test: phase 0 exit metrics harness and eval corpus v0"`

---

## 时间线映射（4–6 周，2–3 名工程师假设）

| 周 | 任务 | 里程碑 |
|---|---|---|
| W1 | Task 0（spike）+ Task 1 | **数据通路结论**（风险 8 闭环）|
| W2 | Task 2 + Task 3 | PTY 会话可用，integration 注入生效 |
| W3 | Task 4 + Task 5 | 双后端 + 命令块结构化（准确率语料就位）|
| W4 | Task 6 + Task 7 | 审批 bridge + MCP 工具集 |
| W5 | Task 8 + Task 9 | CLI + **端到端闭环** |
| W6 | Task 10 + 缓冲 | **退出标准实测报告** |

裁剪顺序（§8 范围防线）：PtyBackend 高级能力（仅保留注入与读取）→ 非 tmux 抽象预留 → TmuxBackend 保持完整。Task 0 与 Task 9 不可裁剪。