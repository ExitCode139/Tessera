# Phase 1 定案：pane 所有权与注入排队（未决问题 5 关闭）

**状态**：定案（T9，2026-12-26 落盘；关闭《终端设计文档》§10 未决问题 5）
**依据**：设计基线 D14（pane 所有权 = 会话级串行 + pane 租约）+ M3（默认 TTL 60s）；
实现钉扎 = `crates/tessd/src/lease.rs` + `crates/protocol/src/bridge.rs`（注入前
租约检查）+ `crates/tessd/tests/daemon_lease.rs`（双 agent e2e）。

---

## 1. 决策

**同 pane 注入按会话串行（既有 bridge FIFO）+ 跨 agent 访问须 pane 租约
（带超时自动释放 + 用户强占）。** 打断优先级 = **用户 > 租约持有者 >
其他 agent**。

§10 未决问题 5 的三个候选中取**任务级租约**形态：

| 候选 | 裁决 | 理由 |
|---|---|---|
| 按会话串行 | **部分采用**（作为底座保留） | bridge 的 pane FIFO 队列（T4B 既有）已保证同 pane 注入严格按请求顺序串行——这是正确性底座，租约不替代它 |
| pane 独占锁 | **拒绝** | 锁无超时语义：agent 崩溃/遗忘释放 → pane 永久锁死；独占与"用户可强占"冲突（锁的持有者模型没有用户例外通道） |
| 任务级租约 | **采用** | agent 声明 pane → acquire（TTL 默认 60s，M3）→ 活动续租 → 超时自动释放 → 用户可强占（立即生效）。失败模式有界：最坏 = TTL 窗口内 pane 不可用，到期回到竞争态 |

租约门控的是**注入请求时刻**（agent 声明"我要向 pane X 注入"）；用户的
审批决策（approve/reject）不受租约影响——既有 pending 审批在租约过期或被
强占后**仍可批准执行**（用户的 approve 决策即用户意志，优先级用户 >
持有者；且注入文本已经用户决策通道）。

## 2. 理由（为什么不是别的）

1. **串行 ≠ 所有权**。FIFO 只决定"先请求者先注入"，不回答"谁拥有这个
   pane、谁能打断谁"。多 agent 场景（T4 实测：双 agent 同 pane 并发
   permission）需要显式所有权模型，否则两个 agent 的注入交替落地、用户
   无法预期 pane 状态。
2. **租约的超时语义是崩溃安全的关键**。独占锁的失败模式是死锁；租约的
   失败模式是"最坏 TTL 窗口"（默认 60s）+ 用户强占即时逃生。agent 进程
   退出**不需要**显式释放（TTL 兜底——记录为已知边界，见 §5）。
3. **用户优先级是硬约束**。iTerm2 安全模型基线（§4.6:260"每条命令都以
   键入文本注入、无 silent-exec"）与 D14 优先级一致：用户永远可以接管
   （force-take）或批准（approve 不受租约门控）。
4. **与 Phase 2 编排层的接口兼容**（§6）：租约是编排层"pane 分配"动词
   的自然底座——预分配（调度期 acquire）比冲突后仲裁便宜。

## 3. 实现钉扎（T9 落地形态）

### 3.1 注册表（`tessd::lease`）

- `PaneLease { pane: PaneId, holder: String, expires: Instant }`（brief 钉扎
  结构；`Instant` 单调——不受系统时钟调整影响）。
- `LeaseRegistry::acquire(pane, holder, ttl)`：空闲/过期 → 安装；同持有者
  → 续租；其他持有者 → `LeaseError::Held { holder }`（**拒绝不改变持有者**）。
- `renew(pane, holder)`：持有者 → 延至默认 TTL；其他 → `Held`；无活跃租约
  → `NotHeld`（诚实：过期条目无活跃租约可续）。
- `release(pane)`：无条件移除（签名钉扎无 holder——release = 放弃主张）；
  无租约 → `NotHeld`。
- `force_take(pane, holder)`：用户强占——无条件作废旧租约并安装（默认
  TTL）；无 `Result`（用户决策而非请求）。
- `sweep_expired() -> Vec<PaneId>`：清除全部过期租约（升序、tracing 事件）。
  **惰性过期**：`acquire`/`holder`/`lease` 视过期为空闲/无持有——正确性不
  依赖 sweeper 时序（sweeper = map 卫生 + 运营事件，增值不承重）。
- `LeaseGateAdapter`（`Mutex<LeaseRegistry>`）实现 `protocol::bridge::LeaseGate`
  ——bridge 经 `Arc<dyn LeaseGate>` 持有（依赖方向：protocol 不可依赖
  tessd，契约在 protocol 层，tessd 反向实现；`LeaseError` 同置 protocol）。

### 3.2 bridge 注入前检查（承重路径）

- `ApprovalBridge::with_lease_gate(backend, audit, gate)`——daemon 生产路径
  恒接线（`daemon.rs`）；`ApprovalBridge::new`（无 gate）保留给测试/特殊
  部署（强制与否 = 接线决策，文档明示）。
- `request_permission(Inject)` 在审计/入队**之前** `gate.ensure(pane,
  source.agent)`：空闲 → acquire；当前持有者 → 续租；其他 → **拒绝**
  （fail-closed：无审批创建、无注入、`next_id` 不推进无序号空洞；拒绝事件
  写 ToolCall 审计——与 ipc `allow_injection` 拒绝臂同一 deny-arm 次序；
  拒绝路径零后端调用——安全不变量 §3.3 不受影响）。
- `FsWrite`/`Other` 无 pane → 租约不适用（gate 零触达）。
- 错误类型 `RequestError { Audit(io::Error), Lease(LeaseError) }`：两类失败
  诚实区分——agent_host 对租约拒绝给出**持有者 + force-take 修复提示**
  （不声称 "audit write failed"）。
- 两条审批流（ACP 原生权限 / MCP 注入）收敛同一 bridge——检查在 bridge
  内即覆盖两流（owning task 锁内原子：检查 + 审批创建不可分割）。

### 3.3 daemon 接线 + sweeper

- `LeaseGateAdapter::new(config.pane_lease_ttl)` → `with_lease_gate`。
- 常驻 sweeper 任务：interval = `max(ttl/4, 1s)`（默认 60s → 15s 粒度）；
  `RunningDaemon.lease_sweeper` 句柄，关停 abort + await（确定性拆除）。

### 3.4 CLI 入口（实现期决策，brief Step 2 授权）

**`tess pane force-take <pane>`**（holder 固定 `"user"`——CLI 无身份；
D14 用户优先级是设计决策，非请求参数）。

- 命名理由：与注册表 API `force_take` 1:1（用户可见词 = 实现动词，无
  翻译损耗）；候选 `takeover` 被否——与 tmux attach/takeover 会话语义
  混淆（那是"接入会话"，不是"接管所有权"）。
- 路径：CLI → IPC `PaneForceTake { pane }`（additive 变体，协议版本保持
  2，R22 先例）→ dispatch 臂 ToolCall 审计（fail-closed）→
  `bridge.force_take_lease(pane, "user")` → `gate.force_take`。
- daemon 未接租约门（`serve` 便利路径）→ 诚实错误（不伪造强占成功）。
- R7 三层测试：UI 层真实二进制（`tests/cli_bin_lease.rs`：解析 + dispatch
  + 调用 force_take + usage exit 2）+ 接口层进程内（`tests/cli_lease.rs`）。

### 3.5 配置（M3）

`tessd daemon --pane-lease-ttl <SECONDS>`：默认 60s；范围 `1..=86400`
（clap `range` value_parser——`0` = 互斥保证静默失效，安全语义拒绝退化；
`> 24h` = `Instant` 算术溢出守护 + 误配置检测；均 usage 错误 exit 2）。
daemon 专属（与 `--workspace` 同约定；MCP 代理无此 flag）。

## 4. 测试钉扎（R7 三层，38 项全绿）

| 层 | 文件 | 钉扎 |
|---|---|---|
| 逻辑 | `tessd/src/lease.rs`（14 单测） | acquire/renew/release/force_take/sweep_expired 全语义；双 agent 同 pane 串行（注册表层面）；过期 → 第二 agent 获取；惰性过期不依赖 sweeper |
| 接口 | `protocol/tests/bridge_lease.rs`（8） | 注入前检查（拒绝无审批/无注入/拒绝审计在案）；空闲 acquire；持有者放行；force_take 经 bridge；无 gate 直通；FsWrite/Other 不受门 |
| 接口 | `tessd/tests/config_lease.rs`（7）+ `tess/tests/cli_lease.rs`（3）+ `cli_bin_lease.rs`（3） | TTL 解析/默认/边界/拒绝；CLI dispatch（含无 gate 诚实错误、daemon 缺席 Connect）；真实二进制端到端 + usage exit 2 |
| 集成 | `tessd/tests/daemon_lease.rs`（3） | **双 agent 同 pane e2e**（fake-agent × 2：custom-1 持有 → custom-2 拒绝 = 诚实错误含持有者 + force-take 提示）；租约过期 → 第二 agent 获取 + 既有 pending 不被过期作废；force_take(user) → 后续请求拒绝 + **既有 pending 仍可用户批准执行** |

## 5. 已知边界（诚实记录）

1. **MCP 路径 holder = 实例标签**：IPC `RequestInjection` 的 `AgentSource.agent`
   = `ServeOptions.agent`（daemon 实例标签 `"tessd"`）——全部 MCP 调用方
   共享同一 holder（Phase 0 身份模型）。**跨 holder 竞争经 ACP agent id
   钉扎**（e2e：custom-1/custom-2 真实身份）；逐调用身份（peer credential）
   属 Phase 2+（task-7 报告 §7/§8 同一记录口径）。
2. **agent 退出不显式释放租约**：TTL 兜底（最坏 60s 窗口）。显式释放需要
   宿主在 agent 退出回调中调 `release`——收益 = 缩短崩溃窗口，成本 = 宿主
   生命周期钩子；Phase 2 编排层落地时一并评估（届时租约成为编排原语，
   释放语义自然归属编排器）。
3. **租约门控请求时刻，不门控用户决议时刻**：过期/强占后既有 pending 仍可
   批准执行（有意语义，§1；e2e 钉扎）。若 Phase 2 需要"强占即作废 pending"
   （更激进的用户接管），是编排层策略选项，不是 bridge 缺陷。
4. **sweeper 粒度**：过期检测延迟 ≤ ttl/4（默认 ≤15s）；但 acquire 侧惰性
   过期使**正确性**零延迟——sweeper 只影响 map 卫生与事件时效。

## 6. Phase 2 接口影响

1. **编排层（OFS 对齐，§4.6）**：租约注册表 = "pane 所有权"原语的直接底座。
   子代理编排（§4.6"独立 pane 或独立 worktree 并行"）可在任务派发期
   **预分配租约**（调度器 acquire → agent 启动时已持有）——冲突从"运行时
   仲裁"前移为"调度期分配"；`force_take` = 用户干预钩子（OFS governance
   接口的终端侧对应物）。
2. **M6 会话身份绑定**：holder 字段可从 agent id 升级为 `(agent, session)`
   对（M6 统一 session_id 落地时）——注册表结构不变（holder 是不透明
   String），升级在调用方。
3. **后端正交**：租约与 `SessionBackend` 选择正交（T10 消费面不受影响）——
   pane id 来自后端（PtyBackend/TmuxBackend/ZellijBackend 均可），租约
   只认 pane id 字符串。Zellij 的 `pane_id`（`terminal_<n>`）直接可用
   （T7 事件模型已证）。
4. **多 pane 扩展**：注册表天然多 pane（HashMap）；编排层"每 agent 一 pane"
   策略 = 派发期按 agent 分配不同 pane 租约（零冲突路径）。

## 7. 未决问题 5 关闭声明

《终端设计文档》§10 未决问题 5（"Pane 所有权与注入排队……应在 Phase 1
末定案"）由本文档 + T9 实现钉扎关闭：决策 = §1（会话级串行 + pane 租约，
D14 方向定案），理由 = §2，实现 = §3，测试 = §4，边界 = §5，Phase 2 影响
= §6。（《终端设计文档》正文的未决问题列表行内闭环标记属 controller 文档
管理 pass——brief Files 清单未含该文件，本任务不越界编辑。）