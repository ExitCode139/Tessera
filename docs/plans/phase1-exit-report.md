# Phase 1 退出报告——§8 退出标准逐项实测（Task 10）

> 日期：2026-12-26 · 分支：`phase1` · 计划：`docs/plans/2026-12-24-phase1-context-engine-acp.md` Task 10
> 退出标准来源：设计文档 §8（`docs/design/终端设计文档.md:326-331,343-351`）Phase 1 退出标准 + 北极星指标；§10:405 未决问题 5（Phase 1 末定案）；§3.2 决策门 G1。
> 先例：`docs/plans/phase0-exit-report.md`（格式与诚实退出立场；该文件按裁决不改动）。
> harness：`tests/eval/metrics_harness/`（workspace member bin `metrics-harness`，`publish = false`）。
> 本任务（T10）同时交付 `tessd daemon --backend <pty|tmux>` 接线（§9 门禁表含其 WSL e2e 真实运行证据；细节见 SDD `task-10-report.md`）。

## 摘要

| # | 标准（§8:351 + 北极星） | 达标线 | 实测 | 判定 |
|---|---|---|---|---|
| 1 | 命令块识别（含 fish） | ≥ 95% | **ENTRY 100%（33/33）/ BLOCK 100%（39/39）**；fish 5/5 · powershell 4/4 | **PASS** |
| 2 | 事件总线端到端延迟 P95 | < 100 ms | **0.001 ms**（Win）/ **0.007 ms**（WSL），N=1000 | **PASS** |
| 3 | MCP 工具调用往返 P95 | < 200 ms（自 300 收紧） | **≤ 0.61 ms**（Win）/ **≤ 4.65 ms**（WSL），3 工具 × N=100 | **PASS** |
| 4 | tessd 常驻内存（环满重测，D11） | < 100 MB | **Win 环满峰值 41.6 MB + 淘汰直接证明**；WSL 基线 17.8 MB（VmHWM 17.8）；**WSL 环满场景不可复现（如实缺口，§10.1）** | **PASS**（Win 腿完整证明门禁） |
| 5 | 评测集 A/B（上下文质量北极星） | pooled ≥ 80% 且 Δ ≥ 20 pp | **97.5%（78/80）vs 48.75%（39/80），Δ +48.75 pp**（160 run 真实 agent） | **PASS** |
| 6 | 安全 | 注入 100% 经 bridge + 审计全覆盖 + silent-exec = 0 | 不变量全保持 + v2 哈希链审计 + 租约 fail-closed + 诚实退化零伪造 | **PASS** |
| 7 | 未决问题 5（pane 所有权，§10:405） | Phase 1 末定案 | **D14 = 会话级串行 + pane 租约（TTL 60s + 用户强占）**；定案文档 + 38 项测试 | **CLOSED** |
| 8 | 决策门 G1（方案 A spike） | 输出 Ghostling 参考的工作量与性能评估 | **评估文档落盘**（建议 = 保持 controller 形态）；**决策归用户（D13）** | **评估完成 / 决策待用户门** |

**Phase 1 退出标准：八项全部达标或按定义完成**（G1 决策按 D13 归用户，本报告不做决策；WSL 环满摄入缺口如实记录于 §10.1——内存有界性成立，环满条件未在 WSL 复现，Windows 腿已完整证明门禁）。诚实限定与顺延项集中于 §10。

---

## 1. 命令块识别准确率 ≥ 95%（含 fish）

**方法**：harness 消费 `tests/eval/command_sequences/*.json`（33 条目 / 39 期望块——T5 24 条 + T6 +9 条 fish/PS），跑 `Osc133Parser` + `BlockAssembler::feed_all`（**与 T2/T3 收集器同一解析路径**），逐块比对 command / cwd / exit_code / structured 四字段（zip 对齐；块数不一致 = 条目错 + 缺失块全字段 miss）。per-shell 分解按条目前缀族聚合（固定族序）。

**实测**（T6 报告 §5.4；Windows 与 WSL 一致——同一确定性解析器、同一语料）：

```text
条目: 33 | 期望块: 39
ENTRY accuracy: 100.0% (33/33)
BLOCK accuracy: 100.0% (39/39)
per-shell: bash 19/19 · zsh 3/3 · fish 5/5 · powershell 4/4 · tui-degraded 2/2
字段命中率（分母 39）: command / cwd / exit_code / structured 均 100%
```

**交叉验证**：`cargo test -p context --test corpus -- --nocapture` 与 harness 数字完全一致（task-6-report §5.4）。**≥ 95% 含 fish 门禁：PASS**（exit 0，阈值自 Phase 0 的 90% 提至 95%——T6 退出标准 §8:327）。

**诚实限定**：

- 语料 = **合成** OSC 133 标记流（bash/zsh/fish/PS 四 shell + 多行/heredoc/管道/非零 rc/cwd 变更/TUI 退化类别）；100% 反映**本语料覆盖**内的能力，非任意真实流的保证。
- fish 钉扎 **4.2.1**（兼容 3.x）：fish ≥ 4.3 原生无参数 B（prompt 末尾）与脚本 B 的判别 = 解析器侧处理，经裁决延期（T6 Important 2——`osc133.rs`/`blocks.rs` 稳定关键面，T6 划出；当前 fish 生态 4.9.x，如实）。
- PowerShell：pwsh 7.7.1 e2e 钉扎（A<B<C<D;1 按序）；PS 5.1 best-effort（不入门禁）；cmdlet 失败退出码 = 滞留 `$LASTEXITCODE`（best effort，M4 不钉 exit）；连续重复命令静默丢块（PSReadLine `HistoryNoDuplicates` 短路，alternate B source 延期——T6 Important 1，文档化）。
- 退化诚实：无标记流 → `structured=false`（PS 钩子不可用守卫先于一切标记发出路径）；绝不伪造块（silent-exec=0 族）。

**复现**：`cargo run -p metrics-harness -- accuracy`（门禁）+ `cargo test -p context --test corpus -- --nocapture`（交叉验证）。

## 2. 性能北极星 ①：事件总线端到端延迟 P95 < 100 ms

**方法**（T8 报告 §5.1/§7.2）：门禁口径 = `bus.publish` → 订阅者 `rx.recv()`（进程内真实 EventBus，N=1000，P50/P95/max）；**特征化**（测量不门禁）= ring 回流全路径（publish→collector→read_lines，T2 全链路）、Lagged 突发、大事件摄入、仓库扫描。

**实测**：

| | Windows | WSL | 门禁（< 100 ms） |
|---|---|---|---|
| 门禁 P95（N=1000） | **0.001 ms**（P50 0.001 / max 0.023） | **0.007 ms**（max 6.045） | **PASS**（余量 ~10⁴–10⁵×） |
| ring 回流特征化 P95 | 16.234 ms | 2.718 ms | —（全路径参考，含 collector 调度 + 增量解析 + 1ms 轮询量化） |
| Lagged 突发 | 发布 400 / 容量 256 / 丢弃 144 | 同左 | —（fire-and-forget 语义实证） |

**诚实限定**：门禁口径 = 总线自身职责 hop；真实部署另含 PTY 后端事件产生耗时（shell 节奏，非总线职责——未计入）。Lagged 丢弃 = 永久，可观测性仅 collector `tracing::warn!`（truncated 真值表不含此项——T8 交接 #5）。大事件摄入 100 MiB → 2237 ms（Win）为 T2 bulk-eviction 热点（O(evicted) 逐字节淘汰，交接候选，只测不修）。

**复现**：`cargo run -p metrics-harness -- eventbus`。

## 3. 性能北极星 ②：MCP 工具调用往返 P95 < 200 ms

**方法**（T8 报告 §5.2/§7.2）：3 工具（`session.list` / `terminal.read_scrollback` / `terminal.send_input`）各 N=100 计时（预热 3 不计入），P95 = nearest-rank；阈值自 300 ms **收紧至 200 ms**（brief Step 4 明文）。拓扑 = rmcp 客户端 → duplex → rmcp server → `IpcClient` → **真实 socket**（命名管道 / unix socket）→ `IpcServer` → mock 后端。

**实测**（P95，ms）：

| 工具 | Windows | WSL | 判定（< 200 ms） |
|---|---|---|---|
| session.list | 0.59 | 4.65 | PASS |
| terminal.read_scrollback | 0.56 | 1.30 | PASS |
| terminal.send_input | 0.61 | 2.31 | PASS |

**诚实限定**：

- 传输拓扑 = 进程内 MCP server → IPC → **mock 后端**；agent↔`tessd mcp` stdio **进程边界未计入**。Phase 0 报告 §5.2 声明"北极星要求真实部署口径，Phase 1 校准"——本次即该校准（阈值收紧至 200 ms）；真实部署拓扑的旁证 = §5 A/B treatment 臂实跑走**真实** `tessd --socket <nonce> mcp` stdio 代理 → IPC → 真实存储组件（T0 §4.4 实证路径），多轮 MCP 调用在 240s 界内完成。
- `send_input` 后端 = mock（真实 shell 写入未计入）；harness 以 `allow_injection = true` 运行（工具注册前提，§9.5 门控同 daemon 语义），注入仍仅经审批 bridge。
- debug profile（未优化）——延迟数字偏保守方向。

**复现**：`cargo run -p metrics-harness -- latency`。

## 4. 性能北极星 ③：tessd 常驻内存 < 100 MB（环满重测，D11）

**方法**（T8 报告 §5.3/§7.2）：真实 `tessd daemon`（PtyBackend headless）+ IPC 审批 bridge 注入（不变量绝不绕过）。基线场景 = 1000 条命令（`memory`）；**环满场景**（`ring-full`，D11）= 183 条大输出命令 × ~180 KiB = 32 MiB 注入（> 8 MiB/pane 帽 4×）+ 唯一 marker。环满证明 = marker 顺序证明（大输出后追加唯一 `echo RINGFULL-MARKER-<nonce>`，shell 顺序处理 → marker 可见 ⇒ 全部已摄入）+ 淘汰探针（`ReadScrollback{range:1}`：marker 可见 ⇒ range 条件恒假 ⇒ `truncated ⟺ evicted_bytes > 0` 严格 oracle）。RSS 采样：unix `/proc/<pid>/status` VmRSS/VmHWM；Windows powershell WorkingSet64（best-effort，如实注记）。

**实测**：

| 场景 | 平台 | 基线 | 峰值 | 环满/淘汰证明 | 判定（< 100 MB） |
|---|---|---|---|---|---|
| 环满（32 MiB） | Windows | 13.0 MB | **41.6 MB**（稳态 36.4） | marker 可见 + `truncated=Some(true)` **直接证明** ✓ | **PASS**（余量 2.4×） |
| 基线（1000 命令） | WSL | 16.3 MB | **17.8 MB** | ring 未触帽（小输出）；VmHWM 17.8 内核交叉验证一致 | **PASS** |
| 环满（32/10 MiB） | WSL | — | VmHWM 32.7 MB | **场景不可复现**（两跑均 240s 有界超时——如实失败） | RSS 门禁成立（< 100 MB）；环满条件未复现 |

**WSL 环满缺口（如实，§10.1 详述）**：根因行为级定位——WSL 上命令输出（含 marker 的 builtin 输出）**未摄入 ring**，仅 tty 行规程回显被摄入（daemon RSS 升至 32.7 MB = 读取了输出但未入 ring）；Windows 腿同一 daemon/harness 代码摄入正常（ConPTY vs unix PTY 平台差异）。根因候选 = T2 bus fire-and-forget 丢弃 + collector 摄入路径，或 T7 unix PTY 输出读取路径——需独立调查（T8 只测不修）。**对 A/B 无影响**（treatment 臂经 `seed_ring` 直接 bus 发布，不依赖 PTY 摄入）。

**诚实限定**：Phase 0 报告 §3 声明"实测值非架构保证——ring buffer 落地后必须重测"——本次即该重测（ring 帽 8 MiB/pane + 64 MiB 全局，T2 落地）。Windows 采样 = powershell best-effort（无历史峰值源，采样序列如实注记）；shell 进程为独立 PID，不计入 tessd RSS。测量拓扑 = PtyBackend（T10 已接线 `--backend tmux`，但本数字的测量拓扑如实记录为 PtyBackend 路径）。

**复现**：`cargo run -p metrics-harness -- ring-full`（环满）/ `cargo run -p metrics-harness -- memory`（基线）。

## 5. 评测集 A/B（上下文质量北极星：一次定位命中 ≥ 80% + Δ ≥ 20 pp）

**方法**（T8 报告 §4/§7.1）：40 条语料 × 2 agent（**pi-acp 0.0.36 / opencode 2.6.7**）× 2 臂 = **160 run**（顺序，Windows 腿，strata 本地 `http://127.0.0.1:47831/v1` 模型 `qwen4-35b-a3b-ud-iq4_xs`，R18 零云）。每 (条目, agent, 臂) 一个**全新 agent 进程**（最大隔离）；评分 = 一次定位命中（answer 同时包含全部 `expected_evidence` 子串，大小写敏感 contains，**无 LLM-judge，可审计**）；超时/错误 = 诚实 miss（不 retry-until-pass；prompt 界 240s——首跑 120s 界的校准选择如实记录）。

**臂定义（唯一差异 = 上下文投递）**：

- **treatment**：同一 agent 经 tessera 获取上下文——真实产品组件（T2 `ScrollbackStore` 真实 bus+collector 摄入 + `JointStore` 真实 `compose` + `RepoIndex` fixture git 工作区全扫描 + `ContextDaemonSource`）；进程内 IpcServer → **真实** `tessd mcp` stdio 代理 → IPC socket。
- **control**：同一 agent 仅裸 scrollback（问题 + 原始 fixture 文本内嵌 prompt，无 tessera 接触）。

**实测**：

| agent | treatment | control | Δ (pp) |
|---|---|---|---|
| opencode | 40/40（100%） | 19/40（47.5%） | +52.5 |
| pi-acp | 38/40（95.0%） | 20/40（50.0%） | +45.0 |
| **pooled** | **78/80（97.5%）** | **39/80（48.75%）** | **+48.75** |

**门判定（pooled ≥ 80% 且 Δ ≥ 20 pp）：PASS**——97.5% ≥ 80% ✓ 且 48.75 pp ≥ 20 pp ✓（双双大余量，非压线）。

**机制分层（Δ 来源分解）**：

| | joint（17 条，34 run/臂） | non-joint（23 条，46 run/臂） |
|---|---|---|
| treatment | **34/34 = 100%** | 44/46 = 95.7% |
| control | **0/34 = 0%**（结构性） | 39/46 = 84.8% |

Δ 由 joint 机制驱动：joint 条目证据含**不在 scrollback 的 dirty 文件名** → control 结构性不可能命中（实测验证 0/34）；treatment 经 tessera joint 上下文（`context.joint_events` / `context.assemble` dirty_files）达 100%。**稳健性**：joint 层单独贡献 42.5 pp 至 pooled Δ；即便最严评分调整（6 个 control non-joint paraphrase miss 全转命中），Δ = 41.25 pp ≥ 20 pp 且 treatment 仍 97.5% ≥ 80%。

**语料与公平性诚实注记**：

- 语料 = **诚实合成标注**（`tests/eval/ab_corpus/entries.json`，40 条目，needs_joint 42.5% ≥ 40% 门；Phase 0 12 条合成类别扩展）——**非真实用户失败会话**；北极星 §8:326"复现真实失败会话"口径顺延至真实语料采集（§10.2）。
- 判别性设计：joint 条目 `expected_evidence` 含不在 scrollback fixture 的 dirty 文件名 → Δ 来自联合上下文机制本身（非提示词差异）。
- **臂不对称（如实）**：treatment cwd 含后端搭建创建的真实 git fixture 仓库（RepoIndex / compose repo_state 必要条件——超出纯"上下文投递"的不对称）；mitigation 严密——磁盘 fixture 只含源文件 + git dirty 状态（文件名），**不含命令输出**（失败命令 + 错误仅在 tessera ring 经 MCP 投递），联合证据须同时命中「dirty 文件 + 失败命令」→ **无 tessera 不可能产生 treatment 命中**（实证 treatment joint=100% vs control joint=0%）。
- 小样本 caveat：n=80/臂，逐 agent Δ 置信区间宽；pooled 门结论稳健（上）。
- miss 根因（总 43/160 = 26.9%）：34 control 结构性 joint + 6 control non-joint paraphrase 伪影 + 1 control 超时（ab-10）+ 2 treatment（ab-05 MCP 工具注册竞态——孤立事件，交接候选；ab-07 240s 超时）。

**复现**：`cargo run -p metrics-harness -- ab --out <json>`（逐 (条目, agent, 臂) outcomes 落盘；原始数据 = SDD 目录 `task-8-ab-full.json`）。mock 不进退出数字（`eval-selftest` 仅机制证明）。

## 6. 安全（注入 100% 经 bridge + 审计全覆盖 + silent-exec = 0）

**不变量逐项（全部保持，证据在案）**：

1. **注入只经审批 bridge**：`RequestInjection` → pending 审批（**未注入**）→ `ResolveApproval` → bridge → `backend.send_input`——无绕过路径。T10 新钉扎：tmux 后端全链路 e2e 经同一审批路径（`daemon_tmux.rs`：pending 审批在案 → approve → 注入落地 → 审计 `injection` + `permission_decision` 记录）。
2. **agent 永不持 PTY 句柄**：SessionBackend fd 留在 tessd（TmuxBackend control-mode 子进程同样由 tessd 持有）；租约为 tessd 内注册表状态，零句柄移交。
3. **`allow_injection` 默认 false**（§9.5 门控）：daemon 需显式 `--allow-injection`；IPC 层门控测试钉扎（`injection_gated_by_allow_injection_at_ipc_layer`）。
4. **无网络监听**：IPC = 命名管道 / unix socket（per-nonce 专属子目录 0700 加固——EPERM 红线）；租约/tmux 接线零网络面。
5. **审计覆盖 + fail-closed（R15）**：v2 哈希链（T1）——注入 pending（`injection`）+ 用户决策（`permission_decision`，action = 被决策动作文本）+ 工具调用记录；审计写失败 = 操作拒绝（不静默）；脱敏在 `AuditChainLog::log` 内部执行。内容边界（§9.2）：工具调用审计记录绝不携带命令文本；决策记录 action 字段携带被决策动作文本 = 用户决策展示必要（与 §9.2 是两回事——bridge 模块文档钉扎）。
6. **pane 租约 fail-closed（T9）**：bridge 注入前检查（审计/入队**之前**，owning task 锁内原子）；他人持有 → 拒绝 = 零后端调用 + ToolCall 审计（best-effort 写失败仍拒绝——"不能 perform 就 deny"）；用户优先级硬约束（approve/reject 不受租约门控，e2e 钉扎）。
7. **silent-exec = 0**：无任何静默注入通道；诚实退化零伪造（PS 钩子不可用 → 不发标记 → `structured=false`）；T10 新证据——Windows `--backend tmux` 诚实错误（逐字 "tmux backend requires unix (WSL)"，无静默回退 PtyBackend、无伪造成功、无 PTY spawn、端点未占）。
8. **真 agent 安全 e2e**：T4B run 5（fix-round 终态）exit 0——**29 PASS / 1 WARN / 1 SKIP / 0 FAIL**（唯一 WARN = pi-acp permission 不可强制——裁决 #6 诚实记录；opencode leg 统一审批全回路 PASS 含多 turn drain；proof 文件**内容**断言 PASS）。

**复现/证据**：`cargo test --workspace`（`daemon_ipc` / `daemon_lease` / `bridge_lease` / `daemon_audit_v2` / `daemon_tmux` 等套件）；T4B e2e 脚本 + run 5 日志（SDD `task-4B-report.md` §5/§6）。

## 7. 未决问题 5（pane 所有权与注入排队——§10:405「应在 Phase 1 末定案」）

**定案（T9，D14）= 会话级串行（FIFO 底座）+ pane 租约**：同 pane 注入按会话串行（bridge FIFO 既有）+ 跨 agent 访问须租约——注入前 acquire、活动续租、TTL 默认 60s（`--pane-lease-ttl`，范围 1..=86400——0 = 互斥保证静默失效拒绝退化）、过期释放（惰性过期正确性零依赖 sweeper 时序）、用户 force 强占；优先级 = **用户 > 租约持有者 > 其他 agent**。独占锁被否（死锁失败模式——定案文档 §2）。

**落地产物**：`docs/design/phase1-pane-ownership.md`（定案文档，§7 关闭声明）+ `tessd/src/lease.rs`（`PaneLease` / `LeaseRegistry` 五方法 / `LeaseGateAdapter`）+ bridge 注入前检查（fail-closed）+ `tess pane force-take <pane>` CLI（holder 固定 "user"）+ IPC `PaneForceTake`（additive——协议版本保持 2，R22）。

**测试**：38 项（lease 14 单测 + bridge 8 + daemon_lease 3 + cli 3 + cli_bin 3 + config 7），双腿全绿（Windows 480 pass 基线内；WSL ext4 62/62 目标全绿）。

**已知边界（如实——定案文档 §5）**：无退出即释放（agent 进程退出不调 release，TTL 兜底最坏 60s 窗口——Phase 2 编排层评估）；force-take 不校验 pane 存在性（Phase 2 usability）；MCP 路径 holder = daemon 实例标签（逐调用身份 = Phase 2+，与 Phase 0 身份模型一致）。

## 8. 决策门 G1（方案 A：自有渲染面 spike）

**退出标准原文（§8:351）**："决策门 G1：是否启动方案 A（自有渲染面）spike，输出 Ghostling 参考的工作量与性能评估"——标准 = **评估输出**（已完成）+ **决策**（归用户）。

**评估文档**：`docs/plans/phase1-g1-assessment.md`（T9 产出）——

- **范围修正（load-bearing）**：libghostty-vt 官方原文 "It doesn't draw and it doesn't talk to a pty"（§1.1:60 钉扎）——§3:123 已废弃 v0.1 误判；方案 A 真实工作量 = **重做 Ghostty 应用层**（PTY 管理 + 文本渲染引擎 + GPU 渲染器 + 窗口集成全自建，多季度工程定性；渲染路径未经验证——§3:120 风险行原文）。
- **Ghostling 参考定位**：社区项目证明"状态库 + 自有应用层"路径可行；具体数字归 spike（本文档 = spike 前结构判断，非估算）。
- **生态证据**：T0 spike / T4 多 agent 宿主 / T7 Zellij 只读 + WTA 信号一致指向协议层价值。
- **建议 = 保持 controller 形态**（5 条理由汇总；默认路径 = §3:123"否则长期保持 controller 形态"）。

**G1 不在本报告关闭**（D13：决策归用户——阶段末用户门，同合并批准；评估文档 §8 = 决策请求双选项）。

## 9. 环境

| | Windows 原生 | WSL |
|---|---|---|
| OS | Windows 11 专业版 build 26300 | Ubuntu 26.04.1 LTS（kernel 6.18.58.1-microsoft-standard-WSL2） |
| CPU / RAM | AMD Ryzen 9 5900XT（16C）/ 127.9 GB | 32 vCPU 分配 / 62 GiB 分配 |
| 工具链 | rustc/cargo 1.100.1（MSRV 1.88 / edition 2024） | 同左 |
| shell / 多路复用 | cmd.exe（ConPTY，PtyBackend）；pwsh 7.7.1 | /bin/bash（root）；tmux 3.6 / zellij 0.46.2 / fish 4.2.1 |
| agent（A/B 实跑） | pi-acp 0.0.36 + opencode 2.6.7，strata 本地 `http://127.0.0.1:47831/v1` 模型 `qwen4-35b-a3b-ud-iq4_xs`（R18 零云） | —（A/B 在 Windows 腿） |
| 传输 | Windows 命名管道 | unix socket（temp_dir 专属子目录，0700 加固） |
| 构建 | debug profile | debug profile |
| 验证位置 | 仓库工作区 | 隔离克隆 `/root/repro`（origin = Windows 仓库路径，git fetch 同步） |

**门禁（T10 HEAD `2abaa25`，双腿全绿）**：

| 门禁 | Windows | WSL（/root/repro） |
|---|---|---|
| `cargo fmt --all --check` | ✓ | ✓ |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✓ | ✓（R25 unix 腿——见下注） |
| `cargo test --workspace` | ✓ **487 passed / 0 failed**（65 套件） | ✓ **515 passed / 0 failed**（65 套件） |
| tmux 后端 e2e | —（`#![cfg(unix)]` 门控） | ✓ `tmux_session_driven_through_daemon_full_chain` **真实运行非跳过**（tmux 3.6）：spawn → attach → 审批注入 → 输出回流 scrollback → 审计覆盖 |

**R25 注（如实）**：Windows 侧字面命令 `cargo clippy --target x86_64-unknown-linux-gnu` 在 tree-sitter C 交叉编译处失败（Windows 无 `x86_64-linux-gnu-gcc`——T3/T4A 先例）；unix 腿以 **WSL 原生 clippy `-D warnings`** 覆盖（更强口径：真实目标平台编译 + lint）。

## 10. 未达标项 / 顺延项（如实）

**Phase 1 退出标准：无未达标项**（§9 门禁表 + 上表八项）。以下为非退出标准口径的缺口与顺延（诚实退出先例——如实记录，不弱化）：

1. **WSL 环满摄入缺口**（§4）：WSL 上 PTY 命令输出未摄入 ring（仅 tty 回显）——环满场景不可复现；RSS 有界性成立（VmHWM 32.7 MB < 100 MB），Windows 腿已完整证明门禁。根因候选（T2 bus fire-and-forget 丢弃 / collector 摄入路径 / T7 unix PTY 输出读取）= 独立调查交接，**非 Phase 1 退出阻塞**。
2. **真实语料采集**：A/B 语料 = 诚实合成标注（§5）；北极星"复现真实失败会话"口径（用户一周失败会话）顺延 Phase 2。
3. **静态加密（D17② / §9 风险 6）**：审计 v2 = 哈希链 + 脱敏（完整性 + 内容边界）；**at-rest 加密** = Phase 1 考量项未实施 → 顺延 Phase 2。
4. **macOS 腿**：R12 裁决非阻塞（Windows + WSL 为门）；跨平台产品化 = Phase 3（§8:360-365）。
5. **Zellij daemon 接线**：T7 交付只读事件接入但**未接线** daemon——`ZellijBackend` 的 `Output` 载荷 = 事件 JSONL 而非终端字节；内容捕获（dump-screen / subscribe 或独立 control-event 变体）= 接线前置条件 → Phase 2。**对照**：T10 接线的 `TmuxBackend` `Output` = 真实终端字节（`%output` 八进制解码按序 emit，与 PtyBackend 同构——模块文档 D1/D2 设计钉扎），**无**内容捕获前置条件（T10 e2e 即消费端证据：scrollback 按终端内容处理成立）。
6. **北极星后续（记录不修，各任务报告在案）**：T8 Minor 4（ab-37 语料重叠——改语料需重验该条目）+ Minor 6（`all` 子命令缺 eventbus 门——可选 polish）；T2 热路径（`read_lines` 全行物化——小 range 亦然，可饿死 collector；bulk-eviction O(evicted) 100 MiB → 2237 ms）；T6 PS alternate-B source + fish ≥ 4.3 原生 B 判别（解析器侧，裁决延期）；T3 文件大小帽；T4B prompt watchdog（prompt 无硬超时——harness 侧有界包裹）+ fake_agent_bin 重构；T5 `recent_joints` 全量查询窗口化；T9 Minor 3（租约 gate 接线可观测性——部署硬化可选）/ Minor 5（force-take pane 存在性校验）/ Minor 6（逐调用身份审计归属——Phase 2+）。
7. **成本与 token 预算北极星（§8:331）**：上下文预算门已交付（T5/D15——默认 4096 tokens，`--context-budget` 可配置上界 32768，组装超限显式告警）；**10 万文件级 monorepo 索引 < 10 min / 增量 < 5 s 未测**（索引性能为 Phase 2 规模口径；T3 仓库扫描特征化 83 files / 1799 symbols / 728 ms Win——小规模参考，非该口径）。
8. **生态采用北极星（§8:330）**：Phase 2 结束时口径——Phase 1 范围外。

## 11. 复现

```sh
# 门禁（双腿；Windows + WSL /root/repro git fetch 同步）
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 指标（metrics-harness；exit 0 = 达标，1 = 未达如实）
cargo run -p metrics-harness -- accuracy          # §1 识别（≥95% 含 fish 门）
cargo run -p metrics-harness -- eventbus          # §2 事件总线（P95<100ms 门 + 特征化）
cargo run -p metrics-harness -- latency           # §3 MCP（P95<200ms 门，3 工具 × N=100）
cargo run -p metrics-harness -- memory            # §4 内存基线（1000 命令）
cargo run -p metrics-harness -- ring-full         # §4 环满重测（D11，32 MiB 默认）
cargo run -p metrics-harness -- ab --out ab.json  # §5 A/B（真实 agent；Windows 腿；~数小时）
cargo run -p metrics-harness -- eval-selftest     # 评测集机制自测（mock——不进退出数字）
cargo test -p context --test corpus -- --nocapture  # §1 交叉验证（与 harness 一致）

# T10 接线测试（WSL 腿——tmux 在案则真实运行）
cargo test -p tessd --test daemon_tmux            # tmux 全链路 e2e（spawn→attach→审批→回流→审计）
cargo test -p tessd --test daemon_backend         # 诚实错误（Windows tmux / unix 缺失会话——fail-fast 不占端点）
cargo test -p tessd --test config_backend         # backend flag 解析（默认/非法值/daemon 专属/R22）
```

WSL 门禁脚本（文件式调用——永久裁决模式）：`C:\Users\Edmond\AppData\Local\Temp\opencode\t10_wsl_gate.sh`（LF，`sed -i 's/\r$//'` 后 `bash /mnt/c/...` 调用）；日志 `/root/t10-clippy.log` / `/root/t10-test.log` / `t10_wsl_gate_out2.txt`（Windows 侧留存）。退出码口径：harness exit 0 = 全部已测指标达标（或跳过并注明）；1 = 任一基线阈值未达（如实）。