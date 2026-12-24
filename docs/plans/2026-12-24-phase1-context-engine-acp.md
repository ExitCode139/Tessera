# Tessera Phase 1 实施计划：上下文引擎与 ACP

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 Phase 0 controller-first MVP 之上建造两大 wedge——Context Engine（代码库索引 × 会话事件融合、三层上下文拉取式生效）与 ACP 协议中立客户端（≥2 个本地 agent CLI 并行、审批统一）——并落地不可变审计日志与 scrollback ring buffer，达成 §7 Phase 1 退出标准（识别 ≥95% 含 fish、性能北极星全达标、A/B pooled ≥80%+Δ≥20pp、G1 评估产出）。

**Architecture:** 延续 controller-first：`tessd` 守护进程托管全部会话状态与新增基建（ring buffer、audit v2 哈希链、索引、ACP agent 宿主）；新 crate `crates/acp` 实现 ACP v1 client（stdio JSON-RPC 2.0，进程树 kill）；agent 上下文经**全拉取式** MCP 工具面（`index.*` / `context.*`，渐进披露门控）；ACP 原生权限请求与 MCP 注入审批**收敛于同一 ApprovalBridge**（§4.6:262）。依赖方向不变量：`acp`/`context` 不依赖 `tessd`；tessd 聚合二者；agent 永不直接持有 PTY 句柄。

**Tech Stack:** Rust edition 2024，MSRV 1.88；tokio；rmcp `=3.17.0`（钉版，R13）；serde/serde_json；clap；portable-pty；tmux control mode（既有）。新增（T0 许可审核后钉版）：`sha2`（audit 哈希链）、`regex`（脱敏规则，若锁树无现成）、`tree-sitter` + 5 语言语法包（索引符号提取）；ACP SDK 取舍待 T0（官方 Rust SDK 许可/MSRV 合格则包装，否则手写 JSON-RPC——本计划接口为 SDK 无关）。git 经二进制 shell-out（`ls-files`/`status`/`rev-parse`），**不引入 libgit2**。

**Spec:** `docs/design/phase1-设计基线.md`（决策 D6–D17 + builder M 堆，用户 2026-12-24 批准）；母设计 `docs/design/终端设计文档.md` v0.4（§4/§4.5/§4.6/§7/§8/§9/§10）；Phase 0 退出报告 `docs/plans/phase0-exit-report.md`；台账 R1–R20 `.superpowers/sdd/progress.md`。

**修订:** rev.1（2026-12-24）——初版。任务结构细化自设计基线 §7 草图：T4 拆为 T4A（client 库）/T4B（宿主+统一+真 agent）；T2/T3 接口按现有代码实况定名。

## Global Constraints

- 许可 MIT；任何新依赖必须为 MIT/ISC/Apache/BSD，落库前复核许可证并**精确钉版**（rmcp `=3.17.0` 先例，R13）。
- Rust edition 2024；MSRV 1.88（工作区 `rust-version`）；跨平台 Win/macOS/Linux 编译通过。
- 安全不变量（全部继承，违一即返工）：一切进入终端的输入经审批 bridge 并写入审计；agent 永不直接持有 PTY 句柄；`allow_injection` 默认 false（§9.5 主门）；无网络监听（MCP stdio / IPC 本地 socket / ACP stdio）；silent-exec 事故 = 0。
- 审计 fail-closed（R15）保持：审计写入失败 → 拒绝请求，绝不残留未审计状态。
- ACP 仅实现 v1（D6）；`initialize` 预留 protocolVersion 协商，v2 只跟踪。
- 零云登录（R18）：agent 一律本地跑 strata（`http://127.0.0.1:47831/v1`，模型 `qwen4-35b-a3b-ud-iq4_xs`）。
- IPC 线协议变更必须 bump `IPC_PROTOCOL_VERSION`（Hello 不匹配拒绝启动）；本计划 T2 触发 1→2。
- 三层自动化测试覆盖（R7）：UI（CLI 真实二进制）→ 接口（IPC/MCP/后端契约，含畸形输入与断连）→ 逻辑（单元），不得缺层；UI 层不得遗漏（用户可见 CLI 行为同提交内带 cli_bin 测试）。
- IPC socket 测试红线：一律 temp_dir 下专属 per-nonce 子目录（bind_unix 父目录 0700 加固 × 非 root = EPERM，dcbbd30/53ff32b 教训）。
- CI：`fmt --check` + `clippy -D warnings` + `test` 双平台门（Windows 原生 + WSL `/root/repro`）；macos 腿 = 已知拥塞非阻塞（R12）。
- 范围防线：裁剪顺序 T7（Zellij 只读）→ T6 PowerShell 半条（fish 保，≥95% 钉 fish）→ T3 语言集收窄（Rust/TS 保）。**T0/T1/T2/T4/T8 不可裁剪。**
- 运维：用户门 = 阶段末合并 + G1 决策；其余全程自治（用户指令"减少人工参与"）。PowerShell 把 git/cargo stderr 误报 NativeCommandError——以 exit code 判定。

## Review Focus

1. **ACP agent 崩溃/断连/会话超时** → tessd 不悬挂、pending 审批清理、**无孤儿进程树**（Windows `taskkill /T`、Unix killpg；Phase 0 minor #2 同款）。期望：干净 shutdown + pending 清理 + 孙进程消失。→ T4A tree-kill 钉扎测试 + T4B 断连清理测试。
2. **ring buffer 淘汰/全局 LRU 溢出** → `read_scrollback` 诚实标记 `truncated`，绝不假装完整；跨界块（起点被淘汰）元数据不虚报。→ T2 truncated/跨界块测试。
3. **审计链断裂**（崩溃尾截断/手工篡改）→ `verify` 精确报告断链 seq；fail-closed 不受影响（审计失败 → 注入拒绝，R15 保持）。→ T1 链验证 + fail-closed 测试。
4. **索引 vs git 状态漂移**（切分支/rebase/dirty 变化）→ `repo_state` 不虚报（branch/dirty/head 准确）；大仓库不阻塞交互热路径（增量低优先级，D17①）。→ T3 fixture 仓库漂移测试。
5. **工具披露门控双向失效** → `allow_injection=false` 时 send_input 绝不注册（安全向）；`--tool-group index` 时 index.* 可达（可用向）；默认工具集不含 index.*（D17③）。→ T5 门控双向测试。

## 测试策略

**分层（R7）：**

| 层 | 范围 | 工具/位置 | 任务 |
|---|---|---|---|
| 单元 | 链哈希/脱敏、ring 淘汰、符号提取、预算截断、归档往返 | 各 crate `tests/` + 内联 | T1/T2/T3/T5 |
| 集成（接口） | IPC/MCP × 新工具面、fake ACP agent × bridge、collector × store、断连/畸形路径 | `cargo test` 集成测试 | T1–T5 |
| UI（CLI 集成） | `tess audit/index/agent`、`tessd --agent/--tool-group/--ring-*` 真实二进制 | `assert_cmd`/`std::process::Command`，`crates/tess/tests/cli_bin.rs`、`crates/tessd/tests/` | T1/T3/T4B/T5（强制） |
| E2E | 真 agent（pi-acp / opencode）× 全链路冒烟 + A/B 校准 | `scripts/e2e_phase1_smoke.*` + `tests/eval/metrics_harness` | T4B/T8 |
| 评测 | 识别准确率（含 fish/PS 语料）、A/B 双臂、性能校准 | `tests/eval/` harness | T6/T8 |
| Spike | ACP SDK/双 agent/zellij/tree-sitter 验证（探索性） | 手动实验 + 证据记录 | T0 |

**规则：** T0 spike 豁免 TDD 但结论必须可复现（`docs/plans/spike-results-phase1.md` 记录命令与证据）。CI 全量执行双平台门。fake agent 测试二进制 = 协议合规与畸形路径的唯一真源（T4A 建，T4B/T8 复用）。

## File Structure

```
crates/
  acp/                        # 新 crate（T4A）：ACP v1 client
    src/lib.rs  types.rs  client.rs  error.rs
    tests/fake_agent.rs       # fake ACP agent 测试二进制（协议合规/畸形/断连）
    tests/lifecycle.rs  tree_kill.rs
  protocol/src/
    audit_v2.rs               # 新（T1）：哈希链日志 + 脱敏 + 链验证
    audit.rs                  # 改（T1）：legacy 常量 + 边界注释更新
    bridge.rs                 # 改（T1/T4B）：AuditChainLog 注入 + PermissionAction 泛化
    ipc.rs                    # 改（T2/T3/T4B/T5）：版本 2 + 新请求/响应臂
    mcp.rs                    # 改（T3/T5）：新工具 + ToolPolicy 门控
  context/src/
    index.rs                  # 新（T3）：git∩tree-sitter 索引
    joint.rs                  # 新（T3）：联合事件
    assemble.rs               # 新（T5）：三层组装 + token 预算
    scratch.rs                # 新（T5）：归档/恢复
  session/src/
    integration.rs            # 改（T6）：Shell += Fish/PowerShell + 脚本
    zellij.rs                 # 新（T7）：只读 backend
  tessd/src/
    scrollback.rs             # 新（T2）：ring buffer + collector
    agent_host.rs             # 新（T4B）：ACP 会话宿主
    lease.rs                  # 新（T9）：pane 租约
    config.rs  daemon.rs  host.rs  mcp_proxy.rs  # 改（T2/T3/T4B/T5/T9/T10）
  tess/src/lib.rs             # 改（T1/T3/T4B）：audit/index/agent 子命令
docs/
  plans/spike-results-phase1.md      # T0 产出
  design/phase1-pane-ownership.md    # T9 产出（未决问题 5 定案）
  plans/phase1-g1-assessment.md      # T9 产出（G1 决策门）
  plans/phase1-exit-report.md        # T10 产出
tests/eval/
  command_sequences/          # 改（T6/T8）：+fish/PS 条目（准确率 ≥95% 含 fish）
  ab_corpus/                  # 新（T8）：30–50 条 A/B 条目
  metrics_harness/src/ab.rs   # 新（T8）：A/B 双臂 runner
scripts/e2e_phase1_smoke.*    # 新（T4B）：真 agent 冒烟
```

---

### Task 0: 研究 spike（不可裁剪）

**Files:**
- Create: `docs/plans/spike-results-phase1.md`（命令 + 证据 + 结论）
- 不改产品代码（spike 豁免 TDD；结论可复现）

**Interfaces:**
- Produces: D8 定案（ACP SDK vs 手写）；D7 确认（pi-acp/opencode 实跑证据，或回退候选 vtcode/qwen-code）；**ACP client 端方法需求清单**（Pi/OpenCode 实际调用哪些 client 方法：fs read/write？terminal？permission——T4A/T4B 按此实现）；**两 agent 的 MCP server 支持验证**（决定 T5/T8 上下文投递机制：agent 配 MCP server vs ACP client 能力 vs 两者）；zellij 只读机制（T7）；tree-sitter 语法包许可/MSRV 清单（T3）；ACP v1 wire 细节钉扎（framing = 换行分隔 JSON？protocolVersion 类型？schema 快照版本号）。

- [ ] **Step 1: ACP SDK 调研**——crates.io 查 `agent-client-protocol`（Zed Rust SDK）：许可（须 MIT/Apache）、MSRV（须 ≤1.88）、版本、v1 支持度。结论：包装 SDK 或手写 JSON-RPC（记录理由）。
- [ ] **Step 2: pi-acp × 本地 Pi × strata 实跑**——`npx -y --package=pi-acp --package=@earendil-works/pi-coding-agent pi-acp`（或本地 Pi 等价接线）：initialize 握手 → session/new → prompt（"echo hello"）往返；记录 wire 帧样本（framing/protocolVersion/permission 请求形态）；确认 strata provider 接线。失败 → 回退候选验证 + 台账记录。
- [ ] **Step 3: `opencode acp` × strata 实跑**——同 Step 2（`opencode acp`）；确认 strata provider（本会话即 strata 实证）。
- [ ] **Step 4: 两 agent 的 MCP server 支持**——各自配置一个 stdio MCP server（可用 `tessd mcp`）验证 agent 能否发现并调用工具；记录机制（配置文件形态/参数）。**这决定 T5 上下文投递与 T8 treatment 臂接线。**
- [ ] **Step 5: zellij 只读机制**——WSL 装 zellij（`cargo binstall zellij` 或 apt）；验证 `zellij list-sessions`、`zellij action dump-screen`、pipe API（`zellij pipe`?）哪个可作只读事件源；记录版本与机制（T7 依据）。
- [ ] **Step 6: tree-sitter 语法包**——`tree-sitter` + `-rust/-typescript/-javascript/-python/-bash`：许可逐个审（须 MIT/Apache）、MSRV、crate 版本清单（T3 钉版依据）。
- [ ] **Step 7: 台账 + 基线回写**——`spike-results-phase1.md` 记录全部命令/证据/结论；D8 定案回写设计基线；任何 D7 回退在 progress.md 记录。

**验收：** 7 步全部有可复现证据；D8 定案；D7 确认或回退；ACP client 方法需求清单 + MCP 支持结论落盘（T4A/T4B/T5/T8 的输入）。

---

### Task 1: 不可变审计日志 v2（哈希链 + 脱敏）

**Files:**
- Create: `crates/protocol/src/audit_v2.rs`
- Modify: `crates/protocol/src/audit.rs`（legacy 格式常量 + 模块注释指向 v2）、`crates/protocol/src/lib.rs`（`pub mod audit_v2`）、`crates/protocol/src/bridge.rs`（`ApprovalBridge::new` 改收 `AuditChainLog`；`request_injection`/`resolve` 写 v2 记录）、`crates/tessd/src/config.rs`（`audit_dir` + `--audit-dir`）、`crates/tessd/src/daemon.rs`（打开 AuditChainLog）、`crates/tess/src/lib.rs`（`audit verify|tail` 子命令）
- Test: `crates/protocol/tests/audit_v2.rs`（新）、`crates/tessd/tests/daemon_audit_v2.rs`（新）、`crates/tess/tests/cli_bin.rs`（扩展）

**Interfaces:**
- Consumes: 既有 `ApprovalDecision`、`now_rfc3339`（audit.rs）；R15 fail-closed 语义。
- Produces:
  ```rust
  pub enum AuditKind { Injection, ToolCall, PermissionDecision }        // serde snake_case
  pub enum AuditPayload {
      Injection { command: String, exit_code: Option<i32>, cwd: Option<String>, decision: Option<ApprovalDecision> },
      ToolCall { tool: String, args: String },
      PermissionDecision { approval_id: u64, decision: ApprovalDecision, action: String },
  }
  pub struct AuditRecordV2 { seq: u64, ts: String, agent_id: String, session_id: Option<String>, pane_id: Option<String>, kind: AuditKind, payload: AuditPayload, prev_hash: String, hash: String }
  pub struct Redactor { /* rules: Vec<RedactionRule{name, regex}> */ }
  impl Redactor { pub fn with_builtins() -> Self; pub fn redact(&self, text: &str) -> String }  // 命中 → "[REDACTED:<name>]"
  pub struct AuditChainLog { /* file, dir, head_hash, seq, redactor */ }
  impl AuditChainLog {
      pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self>;                    // 按日轮转 + 64MiB 帽（M1），链跨文件延续
      pub fn log(&mut self, kind: AuditKind, agent_id: &str, session_id: Option<&str>, pane_id: Option<&str>, payload: AuditPayload) -> std::io::Result<()>;  // 脱敏→哈希→append+flush
  }
  pub struct ChainReport { legacy_records: usize, verified: usize, broken_at: Option<u64>, reason: Option<String> }
  pub fn verify_chain(path: impl AsRef<Path>) -> std::io::Result<ChainReport>;        // legacy 前缀（无 seq 字段）按 legacy 段报告；v2 段全链重算
  ```
- 哈希口径：`hash = hex(sha256(compact JSON of {seq,ts,agent_id,session_id,pane_id,kind,payload,prev_hash}))`，字段序 = 结构声明序（canonical 记录，文档钉扎）；首条 `prev_hash = "0"*64`。
- 新依赖：`sha2`（Apache-2.0/MIT）、`regex`（MIT，若锁树无现成）——T0 许可复核后精确钉版。
- 映射（基线 D10 三 kind 保持）：注入 pending = `Injection{decision:None}`；决策 = `PermissionDecision{decision:Some}`；工具调用 = `ToolCall`（200 字符摘要边界维持，绝不携带输出）。`exit_code` 请求时恒 None（字段前向兼容，文档注明）。
- CLI：`tess audit verify [--file P]`（exit 0 = 链完整 / 1 = 断链或 IO 错，报告 broken seq）；`tess audit tail [-n N] [--file P]`（只读展示，脱敏已在写入时生效）。
- 存储默认：`$XDG_STATE_HOME/tessera/audit/`（回退 `~/.tessera/audit/`）、Windows `%LOCALAPPDATA%\tessera\audit\`；文件权限 0600（Unix）；legacy `audit.jsonl` 路径常量供验证器。

- [ ] **Step 1: 写失败测试**——`audit_v2.rs` 单测：链确定性（同输入同 hash 已知向量）；脱敏内置规则（AWS key/GitHub token/JWT/私钥头/`sk-` 模式 → `[REDACTED:<name>]`）；轮转（按日 + 64MiB 帽 + prev_hash 跨文件）；legacy 前缀验证；尾截断 → `broken_at` 精确。运行确认 FAIL。
- [ ] **Step 2: 实现 `audit_v2.rs`**——按上述接口；`AuditChainLog::log` 顺序 = 脱敏 → canonical JSON → 哈希 → append+flush（fail-closed：任何 IO 失败 → Err，无残留）。
- [ ] **Step 3: 桥接改造**——`ApprovalBridge::new(backend, audit: AuditChainLog)`；`request_injection` 写 `Injection{decision:None}`（R15：审计失败 → Err，不插 pending）；`resolve` 写 `PermissionDecision`（审计失败 → 回滚决策，既有语义保持）；IPC server 工具调用日志改 `ToolCall`。运行既有 bridge/ipc 测试确认不破。
- [ ] **Step 4: daemon/config 接线**——`Config.audit_dir` + `--audit-dir`；daemon 打开 AuditChainLog（hermetic 测试经 flag）。
- [ ] **Step 5: CLI**——`tess audit verify|tail`（clap 子命令 + 退出码约定）；cli_bin 集成测试（verify 完整链 exit 0 / 篡改链 exit 1 / tail 输出）。
- [ ] **Step 6: 集成测试**——`daemon_audit_v2.rs`：真实 daemon 注入流 → 链记录落盘可验证；审计写入失败（只读目录模拟）→ 注入拒绝（fail-closed）。
- [ ] **Step 7: 双平台门 + commit**——fmt/clippy/test（win + WSL）；`git commit`（identity ExitCode139）。

**验收：** `tess audit verify` 对真实 daemon 注入流报告链完整；篡改/截断精确定位；fail-closed 测试绿；脱敏规则测试绿；R7 三层齐（单元/集成/CLI）。

---

### Task 2: scrollback ring buffer + `read_scrollback` 实装（关 R17）

**Files:**
- Create: `crates/tessd/src/scrollback.rs`
- Modify: `crates/tessd/src/{lib,config,daemon,host}.rs`（collector 接线 + 配置）、`crates/protocol/src/ipc.rs`（`IPC_PROTOCOL_VERSION` 1→2；`IpcResponse::Scrollback { lines, truncated }`）、`crates/protocol/src/mcp.rs`（read_scrollback 工具透传 truncated）、`crates/tessd/Cargo.toml`（+ context 依赖）
- Test: `crates/tessd/tests/scrollback.rs`（新）、`crates/tessd/tests/daemon_ring.rs`（新）、既有 `daemon_ipc.rs`（R17 structured-error 断言改真实读取）

**Interfaces:**
- Consumes: `session::bus::EventBus`（`SessionEvent::{Output, CommandBlock, PaneDestroyed}`）；`context::{Osc133Parser, BlockAssembler, CommandBlock}`。
- Produces:
  ```rust
  pub struct ScrollbackStore { /* per_pane_cap, global_cap, panes: HashMap<PaneId, PaneRing> */ }
  impl ScrollbackStore {
      pub fn new(per_pane_cap: u64, global_cap: u64) -> Self;
      pub fn ingest_event(&mut self, evt: &SessionEvent);                 // Output→原始字节入环+增量解析；CommandBlock→块索引；PaneDestroyed→移除
      pub fn read_lines(&self, pane: &str, range: Option<u64>) -> Option<ScrollbackRead>;
      pub fn stats(&self) -> ScrollbackStats;                              // per-pane bytes/blocks + global
  }
  pub struct ScrollbackRead { pub lines: Vec<String>, pub truncated: bool }
  pub fn spawn_collector(bus: EventBus, store: Arc<Mutex<ScrollbackStore>>) -> tokio::task::JoinHandle<()>;
  ```
- 淘汰语义：per-pane 帽 → 最旧字节弹出；`end_byte < 水位` 的块丢弃，**跨界块保留元数据**（output 已在 ingest 时解析）；全局帽（M5：64MiB）→ LRU pane 最旧字节循环淘汰；`truncated = true` 当且仅当（有字节被淘汰）或（range 超出可用）。
- 每 pane 增量解析态：`Osc133Parser + BlockAssembler` per pane（collector 持有，ingest 时喂）。
- IPC：`ReadScrollback { pane, range }` → 真实读取（R17 structured-error 缺口关闭）；未知 pane → `Error`；`Scrollback{lines, truncated}`。
- 配置：`ring_per_pane_bytes`（默认 8 MiB）、`ring_global_bytes`（默认 64 MiB）+ flags `--ring-per-pane-bytes` `--ring-global-bytes`。
- daemon 接线：`spawn_hosting` 内启动 collector（订阅 bus）；store 共享给 IPC server。

- [ ] **Step 1: 写失败测试**——`scrollback.rs` 单测：字节淘汰顺序；跨界块保留/全淘汰块丢弃；全局 LRU；`truncated` 真值表；stats。运行确认 FAIL。
- [ ] **Step 2: 实现 `ScrollbackStore` + collector**——按上述接口；ingest 路径喂解析器产出块索引。
- [ ] **Step 3: IPC 接线**——版本 bump 1→2；`Scrollback{lines,truncated}`；daemon 启动 collector；删除 structured-error stub。既有 `daemon_ipc.rs` R17 断言改真实读取（未知 pane 仍 Error）。
- [ ] **Step 4: 集成测试**——`daemon_ring.rs`：真实 bus 事件 → store；IPC ReadScrollback 返回真实行；truncated 标志；畸形（range=0/超大、未知 pane）→ Error 不崩。
- [ ] **Step 5: 配置 flag + hermetic 测试**——`--ring-*` 解析（tessd CLI 测试）。
- [ ] **Step 6: 双平台门 + commit**——fmt/clippy/test（win + WSL，IPC 测试专属子目录红线）；commit。

**验收：** `read_scrollback` 返回真实行（R17 关闭）；淘汰诚实（truncated）；全局帽生效；R15/R7 保持；内存重测留 T8（环满场景）。

---

### Task 3: 代码库索引 + 联合事件 v1

**Files:**
- Create: `crates/context/src/{index,joint}.rs`、`crates/context/tests/{index,joint}.rs`、`crates/protocol/tests/index_tools.rs`
- Modify: `crates/context/src/lib.rs`（mods）、`crates/context/Cargo.toml`（+ tree-sitter 系，T0 钉版）、`crates/protocol/src/{ipc,mcp}.rs`（`index.*` + `context.joint_events` 工具）、`crates/tessd/src/{config,daemon,host,scrollback}.rs`（workspace_root + JointStore + collector 喂联合事件）、`crates/tess/src/lib.rs`（`index status|rebuild`）

**Interfaces:**
- Consumes: T2 的 collector（CommandBlock 事件 → JointStore）；git 二进制（shell-out）。
- Produces:
  ```rust
  // context::index
  pub enum Lang { Rust, TypeScript, JavaScript, Python, Bash }
  pub enum SymbolKind { Function, Struct, Enum, Trait, Impl, Const, Class }
  pub struct Symbol { name: String, kind: SymbolKind, start_line: u32, start_col: u32, end_line: u32 }
  pub struct FileMeta { mtime: SystemTime, size: u64, lang: Option<Lang> }
  pub struct RepoIndex { root: PathBuf, files: BTreeMap<PathBuf, FileMeta>, symbols: BTreeMap<PathBuf, Vec<Symbol>>, last_scan: Option<SystemTime> }
  impl RepoIndex {
      pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self>;
      pub fn full_scan(&mut self) -> std::io::Result<ScanStats>;    // git ls-files ∩ lang 扩展名；tree-sitter 符号
      pub fn incremental(&mut self) -> std::io::Result<ScanStats>;  // mtime diff（D17①：<5s 校准目标，低优先级）
      pub fn query_symbols(&self, q: &str) -> Vec<SymbolHit>;       // 大小写不敏感子串
      pub fn query_files(&self, glob: &str) -> Vec<PathBuf>;
      pub fn grep(&self, q: &str, limit: usize) -> Vec<LineHit>;
      pub fn repo_state(&self) -> RepoState;                        // git rev-parse --abbrev-ref HEAD / rev-parse HEAD / status --porcelain -z
  }
  pub struct RepoState { branch: String, head: String, dirty: Vec<PathBuf> }
  pub struct ScanStats { files: usize, symbols: usize, elapsed: std::time::Duration }
  pub struct SymbolHit { path: PathBuf, symbol: Symbol }
  pub struct LineHit { path: PathBuf, line_no: u32, text: String }
  // context::joint
  pub struct JointEvent { block: CommandBlock, repo: RepoState, dirty_under_cwd: Vec<PathBuf> }
  pub fn compose(block: &CommandBlock, index: &RepoIndex) -> JointEvent;
  pub struct JointStore { /* events: Vec<JointEvent>, cap: 10_000 诚实丢弃标记 */ }
  impl JointStore { pub fn push(&mut self, evt: JointEvent); pub fn query(&self, pane: Option<&str>, since: Option<SystemTime>) -> Vec<&JointEvent>; }
  ```
- IPC/MCP：`IpcRequest::IndexQuery { kind: IndexQueryKind(Files|Symbols|Grep), pattern, limit }` / `RepoState` / `JointEvents { pane, since }` / `IndexStatus` / `IndexRebuild`；响应 `IndexResults{hits}` 等。MCP 工具（rmcp 模式 = `Tool::new_with_raw` + `ToolRoute::new_dyn` + `with_tool`，read_only 注解）：`index.files` `index.symbols` `index.grep` `index.repo_state` `context.joint_events`。**T3 阶段先 ungated 注册**（只读安全）；T5 引入 ToolPolicy 后移入 opt-in（行为变更由 T5 测试钉扎）。
- CLI：`tess index status`（files/symbols/last_scan/root）/ `tess index rebuild`（触发 IPC IndexRebuild，exit 0 + stats）。
- daemon：`Config.workspace_root: Option<PathBuf>` + `--workspace`；启动时后台低优先级 full_scan；collector 的 CommandBlock（cwd 在 workspace 下）→ `compose` → JointStore。

- [ ] **Step 1: 写失败测试**——fixture temp git 仓库（init + commit rs/ts/py 文件）：符号提取已知向量（每语言 ≥2 符号）；`incremental` touch 后更新；`repo_state` branch/dirty/head；query/grep；joint compose（fixture block + index）。运行确认 FAIL。
- [ ] **Step 2: 实现 `index.rs`**——git shell-out（`ls-files -z`/`status --porcelain -z`/`rev-parse`）+ tree-sitter 解析（每语言节点 kind 映射表）。
- [ ] **Step 3: 实现 `joint.rs`**——compose + JointStore（cap 诚实丢弃）。
- [ ] **Step 4: IPC/MCP 工具面**——新请求/响应臂 + 5 工具注册（ungated）；`index_tools.rs` 集成测试（fixture 仓库经 IPC 查询；joint events 经 collector）。
- [ ] **Step 5: daemon 接线 + CLI**——workspace_root/后台 scan/collector 喂 joint；`tess index status|rebuild` + cli_bin 测试（退出码/输出）。
- [ ] **Step 6: 双平台门 + commit**。

**验收：** 索引查询/联合事件经 IPC+MCP 可达；repo_state 漂移测试绿（Review Focus 4）；R7 三层齐；D17① 校准数据记录（tessera 仓库实测 incremental 耗时）。

---

### Task 4A: ACP client 库（`crates/acp`）

**Files:**
- Create: `crates/acp/`（`Cargo.toml` + `src/{lib,types,client,error}.rs` + `tests/{fake_agent,lifecycle,tree_kill}.rs` + `tests/common/fake_agent_bin`）；根 `Cargo.toml` member
- Modify: 无产品代码（新 crate 独立）

**Interfaces:**
- Consumes: T0 wire 细节（framing/protocolVersion/方法名钉扎）；SDK 决策（D8：包装官方 SDK 或手写——下列接口为 SDK 无关的公开 API）。
- Produces:
  ```rust
  pub const PROTOCOL_VERSION: i64 = 1;   // T0 钉扎（类型/值以 spike 证据为准）
  pub struct ClientCapabilities { pub fs_read: bool, pub fs_write: bool, pub terminal: bool }  // T0 方法需求清单驱动
  pub struct AcpClient { /* child, stdin/stdout, pending: HashMap<RequestId, oneshot> */ }
  pub async fn spawn(command: &str, args: &[&str], cwd: Option<&Path>, caps: ClientCapabilities) -> Result<AcpClient, AcpError>;
  impl AcpClient {
      pub async fn initialize(&mut self) -> Result<InitializeResult, AcpError>;       // 版本协商；agent 拒绝 → AcpError::Version(-32022)
      pub async fn new_session(&mut self, cwd: &Path) -> Result<SessionId, AcpError>;
      pub async fn prompt(&mut self, session: &SessionId, blocks: Vec<ContentBlock>) -> Result<PromptResponse, AcpError>;
      pub fn updates(&mut self) -> tokio::sync::mpsc::Receiver<ServerNotification>;    // session/update 流
      pub fn agent_requests(&mut self) -> tokio::sync::mpsc::Receiver<AgentRequest>;   // agent → client 入站（fs/permission/terminal/other）
      pub async fn respond_permission(&mut self, request_id: RequestId, option_id: &str) -> Result<(), AcpError>;
      pub async fn shutdown(self) -> Result<(), AcpError>;                            // 进程树 kill（见下）
  }
  pub enum AgentRequest { FsRead(FsReadTextFileParams), FsWrite(FsWriteTextFileParams), Permission(RequestPermissionParams), Terminal(Value), Other(String, Value) }
  pub enum AcpError { Io(std::io::Error), Protocol(String), Agent(String), Version(i64) }
  ```
- **进程树 kill**（Phase 0 minor #2 修复落点）：Unix = child 以新进程组启动（`process_group(0)`），shutdown = SIGTERM → 宽限 → `killpg(SIGKILL)`；Windows = `taskkill /pid <child> /T /F`（无新依赖）。孤儿钉扎测试 = fake agent 派生孙进程，shutdown 后轮询孙进程消失（双平台）。
- fake agent 测试二进制：脚本化 ACP server（initialize/new_session/prompt 应答、update 流、permission 请求发射、畸形 JSON 帧、会话中途退出）——T4B/T8 复用。

- [ ] **Step 1: crate 骨架 + 失败测试**——`Cargo.toml`（deps: serde/serde_json/tokio；T0 若选 SDK 加 SDK）；`lifecycle.rs`：fake agent 全生命周期（initialize→new_session→prompt→updates→shutdown）；畸形帧 → `AcpError::Protocol` 不 panic；agent 中途退出 → updates 关闭 + shutdown 干净；permission 请求 → `AgentRequest::Permission` 送达 + `respond_permission` 往返。运行确认 FAIL。
- [ ] **Step 2: 实现 types/client**——JSON-RPC 2.0 stdio（framing 按 T0 证据）；id 匹配；入站请求路由到 `agent_requests` channel。
- [ ] **Step 3: 进程树 kill + 钉扎测试**——`tree_kill.rs`（孙进程消失，双平台）。
- [ ] **Step 4: fake agent 二进制完善**——T4B/T8 复用形态固化。
- [ ] **Step 5: 双平台门 + commit**——clippy 含新 crate；win + WSL test。

**验收：** 生命周期/畸形/断连/permission/树 kill 测试全绿；fake agent 可被 T4B 复用；R7 逻辑+接口层齐（UI 层 = T4B CLI 覆盖，库任务注明）。

---

### Task 4B: ACP 宿主 + 审批统一 + 真 agent 接线

**Files:**
- Create: `crates/tessd/src/agent_host.rs`、`crates/tessd/tests/daemon_agent.rs`、`scripts/e2e_phase1_smoke.ps1` + `.sh`
- Modify: `crates/protocol/src/bridge.rs`（`PermissionAction` 泛化）、`crates/protocol/src/ipc.rs`（`AgentList`/`AgentStop` 臂）、`crates/tessd/src/{config,daemon,lib}.rs`（`--agent` flag + 宿主接线）、`crates/tess/src/lib.rs`（`agent list|stop`）、`crates/tessd/Cargo.toml`（+ acp 依赖）

**Interfaces:**
- Consumes: T4A `AcpClient`（spawn/updates/agent_requests/respond_permission/shutdown）；T1 `AuditChainLog`；既有 `ApprovalBridge`（pane FIFO 队列）。
- Produces:
  ```rust
  // protocol::bridge（泛化，§4.6:262 统一）
  pub enum PermissionAction {
      Inject { pane: PaneId, text: String },
      FsWrite { path: PathBuf },
      Other { description: String },
  }
  impl ApprovalBridge {
      pub fn request_injection(&mut self, pane, text, source) -> Result<ApprovalId, io::Error>;   // 保持（委托 Inject）
      pub fn request_permission(&mut self, action: PermissionAction, source: AgentSource) -> Result<ApprovalId, io::Error>;
      pub fn resolve(&mut self, id, decision) -> Result<(), String>;   // 保持：Inject 经 pane FIFO；FsWrite/Other 决策即执行（无 pane 队列）
  }
  // tessd::agent_host
  pub enum AgentCli { PiAcp, OpenCode, Custom { command: String, args: Vec<String> } }
  pub struct AgentHost { /* sessions: HashMap<SessionId, RunningAgent> */ }
  impl AgentHost {
      pub fn spawn_agent(&mut self, cli: AgentCli, caps: ClientCapabilities) -> Result<AgentSessionId, AgentHostError>;
      pub fn list(&self) -> Vec<AgentSummary>;
      pub fn stop(&mut self, id: &AgentSessionId) -> Result<(), AgentHostError>;   // AcpClient::shutdown（树 kill）
  }
  ```
- 入站路由（宿主 task）：`AgentRequest::Permission` → `bridge.request_permission`（source = agent 身份 + session_id）→ 用户经 `tess approve <id> yes|no`（IPC ResolveApproval）→ resolve → `respond_permission`。`FsRead` → 直接文件读（scope = agent cwd；审计 ToolCall）。`FsWrite` → `bridge.request_permission(FsWrite)` → resolve → 写。`Terminal`/`Other` → 按 T0 方法需求清单处理或诚实拒绝（记录）。
- **allow_injection 门（§9.5 语义延伸）**：daemon 无 `--allow-injection` 时，Inject 类 permission 请求**不创建**（agent 收到"injection disabled"错误响应）；FsWrite/Other 不受此门（非终端注入）。决策记录在案。
- M6 会话绑定（v1 简化，记录在案）：ACP 源记录携带 `session_id`；MCP 工具调用携带 agent 标签（IPC server 实例级）；完整 MCP 会话级绑定 = T0 若揭示干净机制（per-session socket alias）则采，否则记录为简化。
- CLI：`tessd daemon --agent <spec>`（可重复；spec = `pi-acp`/`opencode`/`custom:<cmd>:<args>`）；`tess agent list` / `tess agent stop <id>`（新 IPC 臂 AgentList/AgentStop）。
- e2e 冒烟（双平台）：`--allow-injection` daemon + pi-acp/opencode 各一：prompt → permission → `tess approve` → 注入落 pane → 事件回流；脚本记录证据。

- [ ] **Step 1: bridge 泛化 + 失败测试**——`PermissionAction` + `request_permission`；Inject 委托保持既有测试绿；FsWrite/Other resolve 即执行；审计 kind 映射（基线 D10 三 kind）。运行确认。
- [ ] **Step 2: AgentHost + 入站路由**——fake agent × bridge 集成测试（daemon_agent.rs）：permission→pending→CLI resolve→注入执行；FsWrite permission 流；断连→pending 清理+无孤儿（树 kill 复用 T4A）；allow_injection 门（false 时 Inject 请求不创建）。
- [ ] **Step 3: daemon/CLI 接线**——`--agent` flag；`tess agent list|stop` + cli_bin 测试（退出码/输出）。
- [ ] **Step 4: 真 agent 冒烟**——pi-acp + opencode（strata）e2e 脚本双平台跑通；证据记录（Review Focus 1 实证）。
- [ ] **Step 5: 双平台门 + commit**。

**验收：** 两条审批流（ACP permission + MCP send_input）收敛同一 bridge + 同一审计；孤儿进程树测试绿；真 agent 冒烟双平台；R7 三层齐。

---

### Task 5: 三层上下文组装（全拉取式 D16）+ 渐进披露 + token 预算

**Files:**
- Create: `crates/context/src/{assemble,scratch}.rs`、`crates/context/tests/{assemble,scratch}.rs`
- Modify: `crates/protocol/src/{ipc,mcp}.rs`（`context.*` 工具 + `ToolPolicy`）、`crates/tessd/src/{config,daemon}.rs`（`--tool-group` + `--context-budget`）、`crates/context/src/lib.rs`

**Interfaces:**
- Consumes: T3 `RepoIndex`/`JointStore`；T4B 工具面既有。
- Produces:
  ```rust
  // context::assemble
  pub struct SessionEnv { shell: String, cwd: PathBuf, pane: String, branch: String }
  pub struct AssembledSlice { text: String, tokens_estimate: u64, truncated: bool, warnings: Vec<String> }
  pub struct ContextAssembler { budget_tokens: u64 }   // 默认 4096（D15），config --context-budget
  impl ContextAssembler {
      pub fn assemble_static(&self, index: &RepoIndex, env: &SessionEnv) -> AssembledSlice;   // AGENTS.md 向上查找 + 环境元数据
      pub fn assemble_dynamic(&self, joints: &[JointEvent], index: &RepoIndex) -> AssembledSlice;  // 近期失败 → 相关符号/文件 JIT
      pub fn enforce_budget(&self, slice: AssembledSlice) -> AssembledSlice;  // 超限截断 + truncated + warning（告警走事件总线 + 审计）
  }
  // context::scratch
  pub struct ArchiveRef { path: PathBuf, sha256: String, block_count: u64, event_count: u64 }
  pub fn archive_session(blocks: &[CommandBlock], joints: &[JointEvent], dir: &Path) -> std::io::Result<ArchiveRef>;  // 可读 markdown + sidecar jsonl（恢复保真）
  pub struct RestoredContext { blocks: Vec<CommandBlock>, joints: Vec<JointEvent> }
  pub fn restore_archive(r: &ArchiveRef) -> std::io::Result<RestoredContext>;   // 无损：往返 diff 验证
  ```
- MCP 工具（`context.*`）：`context.assemble { layer: static|dynamic }`、`context.archive {}`、`context.restore { path }`（+ T3 的 `context.joint_events`）。IPC 臂：`ContextAssemble`/`ContextArchive`/`ContextRestore`。
- **静态层双通道（D16 字面）**：MCP **resource** 为主通道（rmcp resource 注册：`tessera://context/static` = AGENTS.md + 环境元数据，agent 经 resource 订阅/读取拉取）；`context.assemble{layer:static}` 工具为兼容拉取路径（同内容）。动态层无 resource（事件驱动，工具通道）。
- **ToolPolicy（D17③/M2，门控层）**：
  ```rust
  pub enum ToolGroup { Core, Index, ContextArchive }   // Core = Phase0 三工具 + context.assemble + context.joint_events（只读取用）
  pub struct ToolPolicy { enabled: HashSet<ToolGroup>, allow_injection: bool }
  // 注册规则：Core 恒注册；send_input 须 allow_injection（主门不变）；Index（index.*）须 Index 组；ContextArchive（archive/restore）须 ContextArchive 组
  ```
  daemon flags：`--tool-group <index|context-archive>`（可重复）。**行为变更**：T3 的 ungated index.* 移入 opt-in（默认工具集收窄）——T5 测试钉扎双向（Review Focus 5）。
- token 预算：assembler 强制 ≤ budget；超限 → `truncated` + 事件总线告警 + 审计（ToolCall payload 注记 `budget-exceeded`）。

- [ ] **Step 1: 写失败测试**——预算截断已知向量；AGENTS.md 向上查找 fixture；archive/restore 无损往返 diff；dynamic slice 相关性（失败块 → 相关符号）。运行确认 FAIL。
- [ ] **Step 2: 实现 assemble/scratch**——按接口。
- [ ] **Step 3: ToolPolicy + 工具面 + 静态 resource**——`context.*` 工具注册 + 门控；`tessera://context/static` resource 注册（rmcp resource）；双向测试（allow_injection=false 时 send_input 绝不注册；默认无 index.*；`--tool-group index` 后可达；resource 可达且内容与 assemble static 一致）。
- [ ] **Step 4: 集成测试**——context 工具经 IPC（assemble/archive/restore 全链路）；预算告警落事件+审计。
- [ ] **Step 5: 双平台门 + commit**。

**验收：** D16 三层全拉取面可达（static resource 经 assemble、dynamic 经 assemble、持久经 archive/restore）；门控双向绿（Review Focus 5）；预算钉扎；R7 齐。

---

### Task 6: fish + PowerShell shell integration（≥95% 含 fish）

**Files:**
- Modify: `crates/session/src/integration.rs`（`Shell` += `Fish`/`PowerShell`；`fish_script()`/`powershell_script()`；`detect_shell`/`integration_script_path` 映射；cmd.exe `\r` 约定文档注记）
- Create: `tests/eval/command_sequences/` 新 fish/PS 条目（JSON 字节流 + OSC 133 标记）
- Test: `crates/session/tests/integration.rs`（扩展）、WSL fish e2e、Windows PS7 e2e、准确率语料重跑

**Interfaces:**
- Consumes: 既有 bash/zsh 脚本约定（OSC 133 A/B/C/D + cwd + exit code 标记序列）。
- Produces: `Shell::Fish`/`Shell::PowerShell` 变体 + 脚本生成（`integration_script_path` 可达）；fish/PS 语料条目（accuracy harness 消费）。
- fish 机制：`function --on-event fish_preexec`（A + B + cwd）/ `fish_postexec`（D，`$status`）；C 按 Phase 0 约定 best-effort。
- PS 机制：PS7 `prompt` 函数 override（A + cwd）+ PSReadLine 命令开始钩子（B）+ 命令后 `$LASTEXITCODE` 捕获（C/D）；钩子不可用 → 诚实退化 `structured=false`（不伪造）。实现期以 PSReadLine 文档钉扎具体钩子。
- cmd.exe `\r` 约定：integration.rs 文档注记（注入 cmd 序列须 CR/CRLF 终结）+ T8 harness 沿用 Phase 0 修复。

- [ ] **Step 1: 写失败测试**——脚本渲染单测（fish/PS 脚本含预期 OSC 序列与钩子）；detect_shell 识别 fish/pwsh。运行确认 FAIL。
- [ ] **Step 2: 实现脚本 + 映射**——按机制；`bootstrap_command` 适配。
- [ ] **Step 3: 语料扩展**——fish/PS 字节流条目入 `command_sequences/`（含多行命令、退出码、cwd 变更）；accuracy 重跑 ≥95%（§8:327 口径含 fish）。
- [ ] **Step 4: runtime e2e**——WSL fish 真实会话 → 结构化块（M7）；Windows CI 腿 pwsh7 e2e；PS 5.1 best-effort 记录（M4，不钉退出）。
- [ ] **Step 5: 双平台门 + commit**。

**验收：** 识别准确率 ≥95% 含 fish 序列（退出标准）；fish/PS e2e 绿；退化诚实；R7 齐。

---

### Task 7: Zellij 只读 backend（可裁剪——裁剪顺序第一）

**Files:**
- Create: `crates/session/src/zellij.rs`、`crates/session/tests/zellij_backend.rs`
- Modify: `crates/session/src/lib.rs`（pub mod zellij）

**Interfaces:**
- Consumes: T0 zellij 机制结论（pipe API vs dump-screen 轮询）。
- Produces: `ZellijBackend` 实现 `SessionBackend`（R9 boxed future 契约）：`list_panes`（zellij CLI）+ 事件流（机制按 T0）；`send_input` → `Err("zellij backend is read-only (Phase 1)")`（诚实拒绝）。

- [ ] **Step 1: 失败测试**——list_panes 解析单测（mock CLI 输出）；read-only 拒绝断言。
- [ ] **Step 2: 实现**——按 T0 机制；事件 → `SessionEvent::Output`。
- [ ] **Step 3: 集成测试**——WSL 真实 zellij 会话（list_panes + 事件流）。
- [ ] **Step 4: 双平台门 + commit**（裁剪则跳过，台账记录裁决）。

**验收：** list_panes + 事件流对真实 zellij 绿；send_input 诚实拒绝；若裁剪 = 台账记录 + 基线 §7 更新。

---

### Task 8: A/B 校准 + 性能校准（不可裁剪——退出标准）

**Files:**
- Create: `tests/eval/ab_corpus/`（30–50 条目：`{id, question, expected_evidence: [str], scrollback_fixture, joint_context_fixture, needs_joint: bool}`；**≥40% 条目 needs_joint=true**——否则 20pp 差值无意义）、`tests/eval/metrics_harness/src/ab.rs`
- Modify: `tests/eval/metrics_harness/src/{main,latency,memory}.rs`（ab 子命令 + 事件总线 harness + 环满内存重测 + MCP 阈值 300→200）、`docs/plans/phase0-exit-report.md` 不动（Phase 1 数字入新报告 T10）

**Interfaces:**
- Consumes: T4B ACP client + 真 agent（pi-acp/opencode）；T5 context 工具面（treatment 臂）；T2 ring buffer（scrollback fixture 源）；T0 MCP 支持结论（treatment 臂上下文投递机制：agent MCP 配置 vs prompt 内嵌——按 spike 证据）。
- Produces: `metrics-harness ab` 子命令：双臂 runner（treatment = agent 经 tessd 上下文；control = 同一 agent 仅裸 scrollback）；评分 = 一次定位命中（expected_evidence 规则匹配，可审计）；输出 pooled + 逐 agent 表；exit 1 = pooled <80% 或 Δ<20pp（诚实）。事件总线 harness：注入→事件回流计时 P95 <100ms。内存：环满场景重测（D11）。

- [ ] **Step 1: 语料构建**——30–50 条（Phase 0 12 条合成类别扩展 + 联合上下文条目）；诚实标注合成口径。
- [ ] **Step 2: scorer 单测**——命中判定已知向量；双臂 fixture 同源公平性测试。
- [ ] **Step 3: ab runner**——双臂实跑（真实 agent 经 ACP）；pooled + 逐 agent 报告；exit 契约。
- [ ] **Step 4: 性能校准**——事件总线 P95 harness（<100ms）；MCP latency 重跑（阈值收紧 200ms）；内存环满重测（<100MB）。
- [ ] **Step 5: 双平台跑 + 数字落盘**——WSL + Windows 实测；逐 agent 透明记录；未达标如实（不弱化凑数）。

**验收：** A/B pooled ≥80% + Δ≥20pp（或诚实未达标 + 根因）；性能三项全测；评分规则可审计；mock 不进退出数字。

---

### Task 9: pane 所有权定案（未决问题 5）+ G1 评估

**Files:**
- Create: `crates/tessd/src/lease.rs`、`crates/tessd/tests/daemon_lease.rs`、`docs/design/phase1-pane-ownership.md`、`docs/plans/phase1-g1-assessment.md`
- Modify: `crates/tessd/src/{config,daemon,agent_host}.rs`（租约接线）、`crates/protocol/src/bridge.rs`（注入前租约检查）

**Interfaces:**
- Produces:
  ```rust
  pub struct PaneLease { pane: PaneId, holder: String, expires: Instant }
  pub struct LeaseRegistry { /* HashMap<PaneId, PaneLease> */ }
  impl LeaseRegistry {
      pub fn acquire(&mut self, pane: &str, holder: &str, ttl: std::time::Duration) -> Result<(), LeaseError>;  // 已持有 → LeaseError::Held
      pub fn renew(&mut self, pane: &str, holder: &str) -> Result<(), LeaseError>;
      pub fn release(&mut self, pane: &str) -> Result<(), LeaseError>;
      pub fn force_take(&mut self, pane: &str, holder: &str);   // 用户强占：立即生效
      pub fn sweep_expired(&mut self) -> Vec<PaneId>;           // 过期释放 + 事件
  }
  ```
- 语义（D14）：同 pane 注入按会话串行（bridge FIFO 既有）+ 跨 agent 访问须租约（agent 注入前 acquire，活动续租，TTL 默认 60s M3 config `--pane-lease-ttl`；过期释放；用户 force 强占）；打断优先级 = 用户 > 租约持有者 > 其他 agent。
- G1 文档：方案 A（自有渲染面）工作量与性能评估（libghostty-vt 范围修正 §3:123 + Ghostling 参考）+ 生态证据（T0/T4/T7 观察）+ 建议（默认 = 保持 controller 形态）；**决策归用户**（阶段末门）。

- [ ] **Step 1: 失败测试**——双 agent 同 pane 串行；租约过期释放→第二 agent 获取；用户强占接管；sweep 事件。
- [ ] **Step 2: 实现 LeaseRegistry + bridge/agent_host 接线**——注入路径 acquire/renew；`tess pane force-take <pane>`?（用户强占 CLI 入口 = 既有 approve 路径外新增？决策：`tess` 加 `pane takeover <pane>` 子命令或经 config——实现期定，记录）。
- [ ] **Step 3: 定案文档**——`phase1-pane-ownership.md`（§10 Q5：决策 + 理由 + Phase 2 接口影响）。
- [ ] **Step 4: G1 评估文档**——按上述内容；建议明确。
- [ ] **Step 5: 双平台门 + commit**。

**验收：** 租约测试绿（Review Focus 关联 §4.6:264）；定案文档 + G1 文档落盘；未决问题 5 关闭。

---

### Task 10: Phase 1 退出报告 + TmuxBackend 接线 + 收官

**Files:**
- Create: `docs/plans/phase1-exit-report.md`
- Modify: `crates/tessd/src/{config,daemon}.rs`（`--backend <pty|tmux>`）、`crates/tessd/tests/`（backend flag 测试）、`.superpowers/sdd/2026-12-24-phase1-context-engine-acp/progress.md`（Phase 1 台账收官）

**Interfaces:**
- Consumes: T1–T9 全部产出。
- Produces: `tessd daemon --backend tmux`（unix：`TmuxBackend::attach`；Windows：诚实错误"tmux backend requires unix (WSL)"）；退出报告（§8 表逐项映射 + 实测数字 + 环境块 + 诚实未达标/顺延）。

- [ ] **Step 1: TmuxBackend 接线**——`--backend` flag + daemon 分支；WSL e2e（tmux 会话经 daemon 全链路）；Windows 诚实错误测试。
- [ ] **Step 2: 退出报告**——§8 表逐项：识别 ≥95%（含 fish）/事件总线 <100ms/MCP <200ms/内存 <100MB（环满重测）/A/B pooled/安全（100% bridge + 审计覆盖 + silent-exec=0）/未决问题 5/G1；每项实测 + 测量方法 + 环境；未达标如实 + 原因（诚实退出先例）。
- [ ] **Step 3: 台账收官 + 阶段末合并提请**——progress.md（Phase 1 全任务 complete + 顺延项归档：真实语料采集/静态加密 D17②/macOS 3.2/北极星后续）；向用户提交合并 main 批准请求（R5）+ G1 决策请求（D13）。

**验收：** 退出报告数字全部可复现（harness 命令在案）；TmuxBackend WSL 绿；用户门（合并 + G1）提请。

---

## 执行模式（沿用 Phase 0 流水线）

控制器 = 本会话；实施者 = 串行子代理（同工作树，每任务独立 brief + report）；审查者 = 独立子代理（每任务审查包 = `git diff` base..head，先产包再派发）；控制器每任务核验（双平台门复跑 + 交付物抽查）后推送。台账 = `.superpowers/sdd/2026-12-24-phase1-context-engine-acp/progress.md`（R21 起续编号）。用户门 = 阶段末合并 + G1 决策。