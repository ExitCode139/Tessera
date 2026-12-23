# Tessera Phase 0 实施计划：Controller-First MVP

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 4–6 周内交付可用的 Tessera MVP：`tessd` 守护进程托管 tmux/PTY 会话，经 shell integration 结构化命令块，暴露 MCP 最小工具集，并与一个真实 coding agent 跑通"读上下文 → 建议 → 审批 → 注入 → 回流"闭环（设计文档 §8 Phase 0）。

**Architecture:** controller-first（设计文档 §3.1 方案 B）：`tessd` 为常驻守护进程，拥有全部会话状态；agent 经 stdio MCP 子进程（`tessd mcp`）连接，代理到守护进程的本地 IPC；一切输入注入经过审批 bridge（建议模式）并写入审计日志。SessionBackend 三实现共享最小契约，Phase 0 实现 Tmux + Pty 两个后端，PtyBackend 兼作风险 8 的兜底主路径候选。

**Tech Stack:** Rust（edition 2024，MSRV 1.88）；tokio（运行时/IPC）；portable-pty（PTY/ConPTY）；rmcp（MCP Rust SDK，钉版 `=3.17.0`）；serde/serde_json；clap（CLI）；tmux control mode 为手写行协议解析。全部依赖 MIT/Apache/BSD/ISC（许可边界，设计文档 §6）。

**Spec:** `docs/design/终端设计文档.md` v0.4。本计划实现其 §8 Phase 0；§3（数据流与不变量）、§4.3–4.6（分层）、§9（隐私）、§10（风险 8/5/3）配合阅读。立项书：`docs/立项书.md`。

**修订:** rev.2（2026-12-23）——立项审查补全：新增"测试策略"一节；Task 1 补配置/日志；Task 4 补会话所有权约定；Task 5 补 fuzz/property 测试；Task 6 补审计内容边界；Task 7 补最小权限（§9.5）、工具调用审计（P4）、IPC 安全边界；Task 10 补 crate 名定案与评测集用户依赖注记。

**修订:** rev.3（2026-12-23）——用户要求：三层自动化测试覆盖（UI→接口→逻辑），UI 层（CLI 真实二进制集成测试）升为一等公民、不得遗漏；全局约束、测试策略、Task 8 相应更新（台账 R7）。

**修订:** rev.4（2026-12-23）——R13 裁决：工作区 MSRV 1.85→1.88（rmcp 3.x MSRV 为 1.88；原 1.85 系控制器由 edition 2024 推导，非用户要求——用户拍板仅 D1 MIT / D2 Rust）；rmcp 精确钉版 `=3.17.0`（3.x MINOR 可含破坏性变更）。

## Global Constraints

- 许可 MIT；任何新依赖必须为 MIT/ISC/Apache/BSD，落库前复核许可证（设计文档 §6；Warp AGPL 代码零复制）。
- 不变量：一切进入终端的输入经过审批 bridge 并写入审计日志；agent 永不直接持有 PTY 句柄（§3.3）。silent-exec 事故 = 0。
- MCP 仅暴露最小工具集：`terminal.read_scrollback`、`terminal.send_input`、`session.list`；tool schema 带版本号（§4.4）。
- shell integration 仅 bash/zsh（fish/PowerShell 为 Phase 1，§7 非目标 5）。
- 无网络监听：MCP 走 stdio 代理；IPC 仅本地（unix socket / Windows named pipe）（§9.3）。
- 平台：Phase 0 运行时验证在 macOS/Linux（bash/zsh）；Windows 必须编译通过并过 CI（PtyBackend 经 ConPTY 编译期可用；运行时验证属 Phase 3）。
- 性能：MCP 工具调用往返 P95 < 300 ms（本地）；tessd 常驻内存 < 100 MB（1000 命令 scrollback 场景），Phase 0 实测记录（§8）。
- 范围防线（§8）：进度紧张按序裁剪 PtyBackend 高级能力 → 非 tmux 抽象预留；TmuxBackend 保持完整。**数据通路 spike（Task 0）与 MCP 闭环（Task 9）不可裁剪**——失败即触发路线复审，而非延期。
- 日志：`tessd` 用 `tracing` 结构化日志（RUST_LOG 控制）；daemon 不得向 stdout 写运行日志（stdout 保留给 MCP stdio 通道）。
- 三层自动化测试覆盖（rev.3，台账 R7）：UI（CLI）→ 接口（IPC/MCP/后端契约）→ 逻辑（单元），三层不得缺层；**UI 层不得遗漏**——每个用户可见的 CLI 行为（子命令、退出码、stdout/stderr 约定、错误路径、flag 覆盖）必须有启动真实二进制的集成测试；新增/修改用户可见行为的任务，同一提交内须含对应 UI 层测试。

## Review Focus

1. 全屏 TUI（vim/less/htop）输出无 OSC 133 标记 → 必须产出 `structured=false` 退化块，不得伪造结构（§4.5(5)）。→ Task 5 测试钉住。
2. 多行命令与快速连续命令 → 块边界不得粘连或误切（识别准确率 ≥ 90% 含多行命令、退出码、cwd 变更）。→ Task 5 语料测试钉住。
3. 用户审批前 agent 连续两次 `terminal.send_input` 同一 pane → 按 pane 串行排队，不覆盖、不乱序（§4.6 多 agent 并发注入）。→ Task 6 测试钉住。
4. MCP client 调用中途断开 → 无死锁、无泄漏的 pending 审批、事件总线不阻塞。→ Task 7 测试钉住。
5. tmux server 死亡或 pane 被手动关闭 → 后端产出错误/销毁事件，tessd 不 panic。→ Task 4 测试钉住。

## 测试策略

**分层：**

| 层 | 范围 | 工具/位置 | 对应任务 |
|---|---|---|---|
| 单元 | 纯逻辑：osc133 解析、块组装、审批桥队列、配置 | `cargo test`，各 crate `tests/` 与内联 `#[cfg(test)]` | T1/T5/T6 |
| 集成（接口层） | 后端 × EventBus、MCP server × IPC（进程内或回环）、畸形输入/断连路径 | `cargo test` 集成测试 | T2/T4/T7 |
| UI（CLI 集成） | `tess` CLI 真实二进制：全部子命令、退出码、输出约定、错误路径 | `assert_cmd` + `predicates`（MIT）或 `std::process::Command`，`crates/tess/tests/cli_bin.rs` | T8（强制） |
| E2E | 真实 agent（Claude Code/Codex）× 全链路 | `scripts/e2e_demo.sh` + 人工记录 | T9 |
| 评测 | 识别准确率语料、上下文质量 A/B、性能指标 | `tests/eval/` harness | T5/T10 |
| Spike | 数据通路验证（探索性） | 手动实验 + 证据记录 | T0 |

**规则：**
- Spike 豁免：Task 0 为探索性，不要求 TDD，但结论必须可复现（`spike-results.md` 记录命令与证据）。
- Fuzz 策略：OSC 133 解析器面对**不可信字节流**（pane 内恶意程序、ssh 远程输出），必须过 property/fuzz 测试（Task 5 Step 4b：手写确定性生成器或 `arbitrary`（Apache-2.0/MIT）；**不采用 proptest——MPL-2.0 超出许可边界**，台账 R1）；`cargo-fuzz` target 可选（`fuzz/` 目录，feature 门控，默认不启用）。
- 覆盖率：Phase 0 用 `cargo-llvm-cov` 建基线（只记录、不设门禁）；门禁设定属 Phase 1 考量。
- CI 门禁：`fmt --check` + `clippy -D warnings` + `test` × ubuntu/macos/windows（`ci.yml` 已就位）。
- 三层红线（R7）：UI→接口→逻辑不得缺层；UI 层测试必须启动真实 `tess` 二进制（不得以纯函数调用替代）；接口层必须含畸形输入与客户端断连路径（呼应 Review Focus 4）；CI 全量执行。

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
    main.rs           # 入口：tokio runtime + 子命令（daemon / mcp）+ tracing 初始化
    config.rs         # 默认路径（平台特定、用户私有）+ CLI 覆盖 + allow_injection 开关（§9.5）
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
- Modify: `crates/tessd/Cargo.toml`（+tokio, +clap, +tracing, +tracing-subscriber）
- Modify: `crates/tessd/src/main.rs`
- Create: `crates/tessd/src/host.rs`
- Create: `crates/tessd/src/config.rs`
- Test: `crates/tessd/tests/event_bus.rs`
- Test: `crates/tessd/tests/config.rs`

**Interfaces:**
- Consumes: `session::SessionEvent`、`session::PaneId`
- Produces: `tessd::host::EventBus`（`new(capacity: usize) -> EventBus`、`subscribe() -> broadcast::Receiver<SessionEvent>`、`publish(evt: SessionEvent) -> Result<(), BroadcastError>`）；`tessd::config::Config`（`from_args() -> Config`、`default_paths() -> Config`；字段：`socket_path`、`audit_log_path`、`allow_injection: bool`（默认 `false`——§9.5 最小权限：注入工具注册以此门控））；`SessionHost`（后端注册表，Task 2 填充）；`tessd` 子命令 `daemon`（占位启动；`--allow-injection` flag）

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

- [ ] **Step 1b: 写配置单测**（`crates/tessd/tests/config.rs`）：`default_paths()` 在 Unix/Windows 均返回用户私有目录下的平台特定路径（Unix 断言 `$XDG_RUNTIME_DIR` 系；Windows 编译通过级断言）；`--allow-injection` 默认 `false`、flag 覆盖为 `true`。
- [ ] **Step 2: 运行确认失败** — `cargo test -p tessd`：FAIL（`EventBus` 与 `Config` 未定义）。
- [ ] **Step 3: 实现** — `host.rs`：`EventBus` 包装 `tokio::sync::broadcast`；`SessionHost` 持后端句柄列表与 `EventBus`（Phase 0 先空壳）。`main.rs`：clap 子命令 `daemon`（打印启动信息占位）+ tokio 入口。另 `config.rs`：默认路径平台特定且用户私有（Unix：`$XDG_RUNTIME_DIR/tessera/tessd.sock`、`$XDG_DATA_HOME/tessera/audit.jsonl`，回退 `~/.tessera/`；Windows：named pipe + `%LOCALAPPDATA%\tessera\`，编译通过级）；CLI flag 覆盖；入口初始化 `tracing`（RUST_LOG 控制，daemon 不向 stdout 写日志）。
- [ ] **Step 4: 运行确认通过** — `cargo test -p tessd`（含 config 单测）PASS；`cargo clippy --workspace -- -D warnings` 无警告。
- [ ] **Step 5: Commit** — `git commit -m "feat(tessd): event bus and daemon skeleton"`

---

### Task 2：PtyBackend（portable-pty）+ 契约 async 化

**Files:**
- Create: `crates/session/src/bus.rs`（**R8 迁移**：EventBus 自 tessd::host 移入——事件传输与 SessionEvent 同属 session 契约 crate，避免 session↔tessd 正常依赖环；签名不变：new/subscribe/publish）
- Modify: `crates/session/Cargo.toml`（+portable-pty, +tokio）
- Modify: `crates/session/src/lib.rs`（`SessionBackend` 迁移为 async；**R9：用手动 std boxed future（`Pin<Box<dyn Future + Send>>`）保持对象安全**，或生命周期病态时用 async-trait（MIT）——trait 内裸 `async fn` 会使 tessd 的 `Box<dyn SessionBackend>` 非法）
- Create: `crates/session/src/pty.rs`
- Modify: `crates/tessd/src/host.rs`（EventBus 改为 `use session::bus::EventBus` 或 re-export；SessionHost 实质不变）
- Modify: `crates/tessd/tests/event_bus.rs`（随 EventBus 迁至 `crates/session/tests/bus.rs`）
- Test: `crates/session/tests/pty_backend.rs`

**Interfaces:**
- Consumes: `SessionBackend`、`SessionEvent`、`PaneId`
- Produces: `session::bus::EventBus`（R8 迁移，签名同 Task 1 产物）；`session::pty::PtyBackend::spawn(shell: &str, args: &[&str], bus: EventBus) -> Result<PtyBackend, PtyError>`（同步）；`list_panes()`、`send_input(pane, text)` 为 async（trait 迁移，R9 boxed future）；输出字节经 `EventBus::publish(Output)` 回流。退出码检测不在本任务（依赖 Task 3 integration 标记）。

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
- 会话所有权约定：仅 attach 用户显式命名的会话；演示与测试一律使用 `tess-*` 前缀的 tess 管理会话，**绝不触碰用户现有会话**。

- [ ] **Step 1: 写失败测试** — 创建测试用 tmux 会话（新 session，非用户现有），attach 后 `list_panes()` 非空；`send_input` 注入 `echo tmux-hello`，bus 收到含该字符串的 Output。
- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — control mode 行解析（`%output`、`%layout-change`、`%pane-died`、`%begin/%end`）；pane 死亡 → publish 销毁事件（Review Focus 5：不 panic）。
- [ ] **Step 4: 运行确认通过** — PASS；附加测试：kill tmux server → tessd 侧收到错误事件、进程存活。
- [ ] **Step 5: Commit** — `git commit -m "feat(session): TmuxBackend via control mode"`

---

### Task 5：OSC 133 解析器 + 命令块组装器【退出标准核心】

**Files:**
- Modify: `crates/context/Cargo.toml`（+session 依赖，+arbitrary dev-dependency 或零依赖手写生成器）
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
- [ ] **Step 4b: fuzz/property 测试（不可信字节流面）** — property 测试用 `arbitrary`（Apache-2.0/MIT，dev-dependency）或手写确定性字节流生成器（xorshift PRNG，零依赖）；不采用 proptest（MPL-2.0 超许可边界，台账 R1）。性质：① 任意随机字节流（0–4KB）按随机分块喂入 → 解析器**不 panic**；② 组装器只追加不回退（单调）；③ 解析器状态内存有界（无无界增长）。可选：`cargo-fuzz` target（`fuzz/` 目录，`fuzz` feature 门控，默认不启用）。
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
- 内容边界（Phase 0）：审计日志**只记命令文本与决策，不记命令输出**（避免敏感数据大规模落盘）；脱敏规则与静态加密属 Phase 1（设计文档 §9.2、风险 6）。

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
- 最小权限（§9.5）：`terminal.send_input` 仅在 daemon 以 `--allow-injection` 启动时注册（默认关闭 = 只读工具集）；启用后仍必经审批 bridge。
- 审计覆盖全部工具调用（P4）：`read_scrollback`/`session.list` 调用同样写审计（tool、args 摘要、ts）——构成 §9.1"上下文外发可见"的本地记录。
- IPC 安全：socket 权限 `0600` + 用户私有目录（路径来自 Task 1 `Config`）。残余风险（记录、不阻塞）：同用户进程属信任边界（与 §4.6 基线一致）；MCP 工具面无 resolve 入口；peer credential 加固（SO_PEERCRED / Windows token）属 Phase 1。
- 渐进披露（风险 3）：Phase 0 仅注册上述工具（按 `allow_injection` 动态子集），不做动态加载。

- [ ] **Step 1: 写失败测试** `mcp_tools.rs` — 用 rmcp 测试客户端（或手写 JSON-RPC over stdio）：`session.list` 返回 pane 列表；`terminal.send_input` 返回 pending 审批 id 且 backend 未注入；`resolve` 后注入发生。另加：① 默认（无 `--allow-injection`）工具列表**不含** `terminal.send_input`；② `read_scrollback` 调用后审计文件含工具调用条目；③（cfg(unix)）IPC socket 权限为 `0600`。
- [ ] **Step 2: 运行确认失败** — FAIL。
- [ ] **Step 3: 实现** — `ipc.rs` 行协议 server/client；`mcp.rs` rmcp server 装配（工具 handler 全部经 IPC → bridge）；`mcp_proxy.rs` 子命令。断开处理（Review Focus 4）：client 掉线 → 取消在途请求、pending 审批保留待决策、bus 不阻塞。
- [ ] **Step 4: 运行确认通过** — PASS；附加：中途断开测试。
- [ ] **Step 5: Commit** — `git commit -m "feat(protocol): MCP minimal toolset over IPC with approval bridge"`

---

### Task 8：`tess` CLI（审批与会话总览）

**Files:**
- Modify: `crates/tess/Cargo.toml`（+clap, +serde, +tokio；dev-deps: +assert_cmd, +predicates——均 MIT）
- Modify: `crates/tess/src/main.rs`
- Test: `crates/tess/tests/cli.rs`（进程内，对 IPC 层 mock/回环）；`crates/tess/tests/cli_bin.rs`（真实二进制 UI 集成，R7 红线）

**Interfaces:**
- Consumes: `protocol::ipc::IpcClient`（从 protocol crate 复用；`crates/tess/Cargo.toml` +protocol 依赖）
- Produces: `tess status`（守护进程存活 + 会话数）；`tess approve list`（pending 审批表：id/agent/pane/命令）；`tess approve <id> yes|no`；`tess sessions`（pane 列表）。

- [ ] **Step 1: 写失败测试（进程内层）** — 起一个测试 IpcServer + 一个 pending 审批，CLI 函数 `approve(id, yes)` 返回成功且 bridge 收到 Resolve。
- [ ] **Step 2: 写失败测试（UI 真实二进制层，R7 红线）** — `tests/cli_bin.rs` 启动真实 `tess` 二进制（assert_cmd），覆盖：`--help`/`--version`；daemon 未启动时 `tess status` → 明确错误信息 + 非零退出码；对测试 IPC server 的 `tess approve list` / `tess sessions`（输出表格含 id/agent/pane/命令字段）；`tess approve <id> yes|no` 成功且 bridge 收到 Resolve；非法子命令/缺参数 → usage 错误 + 非零退出码；`--socket` flag 覆盖生效。
- [ ] **Step 3: 运行确认失败** — FAIL。
- [ ] **Step 4: 实现** — clap 子命令树；输出为纯文本表格（TUI 属后续阶段，§3.1 Control Surface 的 TUI 不在 Phase 0 退出标准内）。
- [ ] **Step 5: 运行确认通过** — PASS（两层全绿）。
- [ ] **Step 6: Commit** — `git commit -m "feat(tess): approval and session CLI"`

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
- [ ] **Step 4: 评测集 v0 采集** — 按 `corpus_v0.md` 方法采集初始条目并标注（**用户依赖**：需用户提供一周真实失败会话；不可得时先用合成语料建 harness，采集顺延并记录）。
- [ ] **Step 4b: 发布 crate 名定案（D5）** — crates.io 检查候选名（`tessd`、`tessera-cli` 等；注意 `tessera`/`tess` 已被占用），定案后回写立项书 D5 与设计文档 §10 未决问题 7。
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