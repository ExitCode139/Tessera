# Phase 1 设计基线——上下文引擎与 ACP

> 日期：2026-12-24 · 上游：`docs/design/终端设计文档.md` v0.4（§4 上下文引擎、§4.6 Runtime、§7 Phase 1、§8 北极星、§9 隐私、§10 未决问题）
> 本文 = Phase 1 实施设计基线：范围继承设计文档 §7，决策 D6–D17 + builder 裁决堆在此定案；执行计划由 writing-plans 另产（`docs/plans/`）。
> 前序：Phase 0（T0–T10）已合并 main=`e8bceb9`，三项退出指标全达标，退出报告 `docs/plans/phase0-exit-report.md`。
> 审读：builder check（独立子代理）完成；4 个 owner 问题（Q1–Q4）用户 2026-12-24 批准（全部按推荐）。

---

## 1. 意图与 Why

Phase 0 证明了 controller-first 数据通路：结构化 scrollback（OSC 133 → command blocks）→ MCP 工具 → 审批 bridge → 注入 → 事件回流，silent-exec=0，三项指标全过（识别 100%、MCP P95 0.49–0.75 ms、tessd RSS 峰 9.8/11.8 MB）。

Phase 1 建造系统的两大 wedge——**Context Engine**（代码库索引 × 会话事件融合、三层上下文压缩）与 **ACP 协议中立**（≥2 个 agent CLI 并行、权限审批统一）——并把安全基建升级为**不可变审计日志**（append-only + 哈希链，§4.6:260 明言 Phase 1 落地）。北极星从"机制可行"升级为"可度量的上下文质量"：A/B 一次定位命中率 ≥80% 且相比裸 scrollback 基线提升 ≥20pp（§8:326）。

## 2. 目标 / 非目标 / 反目标

**目标**（继承 §7 Phase 1:343–351 + 北极星 §8:324–331）：

| # | 目标 | 出处 |
|---|------|------|
| G-1 | 代码库索引最小版（Git 跟踪文件 + 符号级检索）× 终端事件流**联合事件**（"代码库状态 × 会话动作"） | §7:345、§4.5:244 |
| G-2 | 三层上下文压缩与恢复（静态/动态/持久 + scratch 归档，"非有损压缩"）——对外部 ACP agent 按**全拉取式**生效（D16） | §7:346、§4.5:246–250、§4.5:238 |
| G-3 | ACP client：≥2 个 agent CLI 并行会话；ACP 原生权限请求（`session/request_permission`）与 MCP 注入审批**收敛于同一 bridge** | §7:347、§4.6:262 |
| G-4 | 审批 bridge 加固 + 不可变审计日志（来源 agent/会话/pane/命令/用户决策；append-only + 哈希链；secret 脱敏；**命令入审计、输出不入**，D10） | §4.6:260、§9:374 |
| G-5 | Zellij backend **只读**事件接入（状态观察，不含编排）；PowerShell 与 fish shell integration | §7:349–350 |
| G-6 | 退出指标：识别 ≥95%（含 fish 序列）；性能北极星全达标（事件总线 P95 <100 ms、MCP P95 <200 ms、内存 <100 MB **重测**）；评测集 A/B 达标（≥80% + ≥20pp，**pooled 口径**，D12） | §7:351、§8:326–328 |
| G-7 | 未决问题 5 定案：pane 所有权与注入排队策略（§10:405 明言 Phase 1 末定案，影响 Phase 2 编排接口） | §10:405 |
| G-8 | **决策门 G1**：产出方案 A（自有渲染面）spike 评估文档（Ghostling 参考的工作量与性能），决策归用户 | §7:351、§3:123 |

**非目标**（Phase 1 不做）：

- Zellij 编排/pipe-based agent 状态（Phase 2；本阶段只读）
- 自有渲染面实现（仅 G1 评估；libghostty-vt spike 不启动，除非 G1 通过）
- 云登录 agent 的 A/B（R18 本地偏好；claude-acp/codex-acp 可作可选扩展但不进退出标准）
- 真实评测集采集（用户依赖，顺延；保留即插即用升级路径，见 D12）
- Phase 2 编排序列（agent registry、跨 pane 路由、worktree）
- 远程 agent（ACP remote 线仍在 work in progress）
- **ACP v2 实现**（Preview 未冻结；只跟踪 + 版本协商预留，见 D6）
- 索引/审计**静态加密**（顺延 Phase 2 候选 + 决策记录，见 D17②）
- Tessera 自有 runtime 的 prompt 组装（Phase 1 无自有 runtime；§4.6 runtime 能力属 Phase 2+）

**反目标**（做了就是失败）：

- 弱化指标凑数通过（诚实退出，Phase 0 先例：未达标如实 + 原因）
- 为便利绕过审批 bridge 或 silent-exec
- 审计日志/索引缓存 secret（脱敏规则先于落盘；输出根本不落盘，D10）
- 预计算 RAG embedding 索引（违反 §4.5:252"按需取用而非预计算"）
- 新增 GPL/CCPL 类依赖或云登录硬依赖

## 3. 约束

- 许可：新依赖仅 MIT/ISC/Apache/BSD；Rust edition 2024；MSRV 1.88（R13）；跨平台 Win/macOS/Linux
- 安全不变量（Phase 0 评审基线，全部继承）：注入仅经 bridge + 审计；agent 永不直接持有 PTY 句柄；`allow_injection` 默认 false（§9.5）；无网络监听（MCP/ACP 均 stdio/本地 socket，§9:375）
- 本地模型：strata = `http://127.0.0.1:47831/v1`（`qwen4-35b-a3b-ud-iq4_xs`，256k）；Pi CLI v1.10.0 已验证（R18）；零云登录
- 依赖钉版先例：rmcp `=3.17.0`（R13）；新增依赖须过许可 + 钉版评审
- 测试：R7 三层覆盖（UI→接口（含畸形输入/断连）→逻辑），不得缺层
- CI：双平台门（Windows 原生 + WSL `/root/repro`）；macos 腿 = 已知拥塞非阻塞（R12）
- 运维：用户指令"减少人工参与"——全程自治，用户门 = 阶段末合并 + G1 决策

## 4. 方案（执行结构）

**采用**：Phase 0 流水线复用——本设计基线 → writing-plans 产执行计划 → 控制器核验 + 串行实施者子代理（同工作树）→ 独立审查者 → 双平台门 → 台账（progress.md）。分支 `phase1`，阶段末合并 main 须用户批准。

**考虑过的替代**：

- (a) 多实施者并行同工作树：拒——Phase 0 实证串行稳定，并行冲突成本高、审查面爆炸。
- (b) 校准先行（A/B 在新功能之前）：拒——A/B 依赖 ACP client + 索引 + ring buffer，依赖序倒置；改为 T8 集中校准，但 T0 spike 前置验证 agent 通路。
- (c) 安全基建完全先行（审计/ring buffer 阻塞一切）：部分采——T1/T2 排前排，但不与 T0 spike 串行（spike 是只读验证，零风险并行）。

## 5. 决策（D6–D17）

**D6 ACP 版本基线 = v1 stable，v2 只跟踪不实现。**
现状（2026-12-24 调研）：v1 schema 1.26.1（2026-12-22）；v2 于 2026-11-20 进入 Preview，未冻结，permission 模型仍在调整（§10 风险 7 / §4.6:262 同此判断）。实现按 v1 capability 协商，`initialize` 预留 protocolVersion 路由，v2 迁移路径在计划中留 task 级备注。理由：Preview 语义未定，Phase 1 实现 v2 = 移动靶；v1 client 与 v2 agent 互操作由版本协商保证。

**D7 两个 agent CLI = pi-acp（主）+ OpenCode acp（副），均本地零登录跑 strata。**
调研（ACP Registry protocol-matrix 2026-12-24 + agentclientprotocol.com/get-started/agents）：
- **Pi**：官方列名适配器 `pi-acp`（svkozak/pi-acp，registry 0.0.36，v1，terminal auth，loadSession/session/list）；用户本地 Pi v1.10.0 + strata 已验证（R18）。T0 spike 验证 pi-acp 与本地 Pi 包的接线（OpenHands 文档示例：`npx -y --package=pi-acp --package=@earendil-works/pi-coding-agent pi-acp`——需确认本地 Pi 是否即该包或等价）。
- **OpenCode**：原生 `opencode acp`（registry 2.6.7，v1，terminal auth）；开源、支持 strata provider（本会话即运行于 strata）。T0 spike 验证。
- 云 agent（claude-acp 0.119.2 / codex-acp 2.18.0，二者支持 v2）= 可选扩展，不进退出标准（R18）。
- 回退候选（T0 验证失败时）：vtcode（Rust 原生 ACP）、qwen-code（OpenAI-compatible → strata）。
理由：协议中立由协议本身证明，不由 agent 语言证明；两个 TS 系 agent 已足够，且都有已验证的本地模型通路。

**D8 ACP 实现 = 新 crate `crates/acp`；SDK 取舍待 T0 定案。**
优先官方 agent-client-protocol Rust SDK（许可 MIT/Apache + MSRV 兼容则用，跟踪版本钉版）；否则手写 JSON-RPC 2.0 over stdio（ACP 本质是 JSON-RPC，Phase 0 rmcp 经验表明手工协议层可控）。宿主 = tessd（daemon 管理 agent 会话生命周期）；CLI 面（tess）暴露 agent 会话命令。
**定案（T0 spike，2026-12-25）：包装官方 SDK `agent-client-protocol = "=5.10.0"`（Apache-2.0，MSRV 1.88.0 = 工作区 rust-version，edition 2024；`Client.v1()` + `process`/`stdio` feature 覆盖 client 托管与子进程生命周期；v2 隔离于 `unstable_protocol_v2` opt-in feature，符合 D6）。不手写。** 证据与 wire 钉扎：`docs/plans/spike-results-phase1.md` §1/§7（crates.io API 输出、docs.rs client quick start、双 agent NDJSON 往返帧样本）。回退路径（SDK 许可/MSRV 恶化时手写 JSON-RPC over NDJSON）的成本已被 spike 探明（wire 面 = initialize/session-new/session-prompt/session-update/request_permission/fs×2）。

**D9 索引 = 嵌入 tessd（§10 问题 1 建议采认），Git 跟踪文件 ∩ tree-sitter 符号提取。**
- 文件集：`git ls-files`（尊重 .gitignore；worktree 感知）。
- 符号：tree-sitter（MIT）+ 初始语言 = Rust / TypeScript / JavaScript / Python / Bash（本仓库与常见终端工作流相关）；语法包许可逐个审（多 MIT/Apache）。
- 检索 API：按需（文件/符号查找、正文 grep 级），**不做**预计算 embedding（反目标）。
- 联合事件 v1：命令执行（command/cwd/exit）× 仓库状态（分支、dirty 文件、最近符号变更）——事件 schema 扩展 protocol crate。
- 性能口径（D17①）：增量更新 <5 s、CPU 峰值不抢占交互 shell = **设计约束 + 校准记录项**（索引器 = 事件驱动增量 + 低优先级后台，禁全量重扫热路径），非 Phase 1 硬退出门；10 万文件首次索引 <10 min = monorepo 愿景值，Phase 1 以实测基线记录。

**D10 审计日志 = append-only JSONL + SHA-256 哈希链 + 脱敏；命令入审计、输出不入。**（用户 2026-12-24 批准；builder check Q2）
- **与 Phase 0 现状的精确对齐**（更正 builder check 的"content-free"表述）：Phase 0 `AuditEntry`（注入审批记录）**已记命令文本**（audit.rs:37"只记命令，绝不记输出"，脱敏显式顺延 Phase 1）；"content-free"裁决仅适用于 `ToolCallEntry`（只读工具调用记录 = 工具名 + 参数摘要，绝不携带命令/输出内容）。故 D10 **不推翻** Phase 0 命令记录政策，而是：① 加哈希链（Phase 0 无）；② 加脱敏（Phase 0 顺延项落地）；③ payload 增 exit_code/cwd；④ 统一 kind 判别字段；⑤ `ToolCallEntry` 的 content-free 边界**原样维持**（工具调用记录仍不携带输出/命令内容）。
- 每条（audit v2）：`{seq, ts, agent_id, session_id, pane_id, kind(injection|tool_call|permission_decision), payload, prev_hash, hash}`；hash = SHA-256(prev_hash ‖ canonical(entry))。
- **payload 内容政策**：injection/permission_decision = 命令文本（secret 模式脱敏后）+ 退出码 + cwd + 用户决策 + agent/session/pane 标识。**stdout/stderr 不入审计**——留在 ring buffer（临时性、随淘汰消失）。tool_call = 工具名 + 参数摘要（200 字符截断，Phase 0 边界维持）。理由：满足 §4.6:260"命令和用户决策"；输出根本不落盘 → 秘密增殖面仅限命令文本，由脱敏规则覆盖（比 §9:374 字面更严格）。
- 脱敏（§9:374）：secret 模式（可配置正则集，内置常见云 key/JWT/私钥头）匹配的内容不落盘，落盘为 `[REDACTED:<rule>]` 占位。
- 链验证工具（tess CLI）：全链重算 + 断链报告；崩溃恢复 = 尾部截断到最后一个有效 hash（Phase 3 退出标准的 Phase 1 groundwork）。
- 迁移（builder 裁决）：新哈希链文件 = audit v2（`audit-v2-<date>.jsonl`）；Phase 0 的 ToolCallEntry JSONL = legacy 前缀，验证器按 legacy 规则校验前缀段、v2 链从 genesis 起算；双格式共存期由验证器统一报告。
- 存储：`$XDG_STATE_HOME/tessera/audit/`（Windows `%LOCALAPPDATA%`），仅本机 + 文件权限 0600（§9:374；静态加密顺延见 D17②）。

**D11 scrollback ring buffer = per-pane 有界字节环，落地后内存必须重测。**
- 容量：可配置，默认 8 MiB/pane + **全局 64 MiB 帽**（builder 裁决）；Phase 0 平坦 RSS 是因为 tessd 不缓冲——有效发现非架构保证（R17 跟进项）。
- 内容：原始字节环 + 结构化 command block 索引（解析后的块元数据 + 字节偏移），`read_scrollback` 实现为真读取（关闭 R17 的 structured-error 缺口）。
- 退化：环满 = 最旧字节淘汰；结构化块随字节淘汰同步失效标记（诚实退化，不假装完整）。
- 退出关联：内存北极星 <100 MB **必须重测**（1000 命令场景 + 环满场景双测）。

**D12 A/B 校准 = 合成语料 30–50 条 + 真实 agent 经 ACP client（dogfooding），对照组 = 裸 scrollback；pooled 门 + 逐 agent 透明。**（归属口径用户 2026-12-24 批准）
- 语料：Phase 0 的 12 条合成条目扩展至 30–50（取材本仓库真实失败类别 + 新增"必须联合上下文才能答"的条目——跨会话历史、cwd 变更、exit code 追溯、文件×命令联合——否则 20pp 差值无意义）。
- agent：D7 的两个真实 agent（Pi+strata / OpenCode+strata）经新 ACP client 驱动；**不用 mock**（Phase 0 eval-selftest 的 mock 骨架保留为回归，但退出数字来自真实 agent）。
- A/B 设计（§4.5:238 生效边界）：treatment = agent 经 tessd MCP 工具取用上下文（结构化块/联合事件/索引/归档恢复，全拉取式 D16）；control = 同一 agent 仅给裸 scrollback 文本。
- **阈值归属**：一次定位命中率 ≥80% 且 Δ≥20pp 按**两 agent pooled 结果**判定（系统级北极星口径，贴合 §8 泛指的"agent"）；逐 agent 数字如实透明报告；单 agent 显著落后 = finding + 根因分析（模型 vs 上下文），不单独设门。
- 诚实口径：报告明示"合成语料、非真实会话"；真实采集 = 升级路径（用户会话可得时语料即插即换，harness 不变）。
- 评分器：扩展 metrics_harness（Phase 0 已建机制），新增 A/B 双臂 runner + 定位命中判定（期望答案关键证据匹配，规则可审计）。

**D13 G1 决策门 = 评估文档 + 用户决策。**
Phase 1 末产出：方案 A（自有渲染面）工作量与性能评估（libghostty-vt + Ghostling 参考，§3:123），含生态验证证据（ACP/Zellij 生态观察）与建议；**决策归用户**（产品决策，同合并批准）。默认路径 = 保持 controller 形态（§3:123"否则长期保持"）。

**D14 pane 所有权与注入排队（未决问题 5）= 会话级串行 + pane 租约（带超时），T9 定案。**
初步方向（T4 多 agent 实测证据定案）：同一 pane 的注入按会话串行化（§4.6:264）；pane 获取 = 租约模型（agent 声明 pane → 超时自动释放 → 用户可强占）；谁可打断谁 = 用户 > 租约持有者 > 其他 agent。影响 Phase 2 编排接口，T9 产出定案文档 + 实现钉扎测试。

**D15 token 预算 = 单次注入上下文切片默认 ≤4k tokens（可配置 + 超限显式告警）。**
§8:331"成本与 token 预算"组：上下文组装器（T5）内置预算约束；超限告警走事件总线 + 审计。monorepo 索引时长目标 = 校准记录项，非 Phase 1 硬退出（硬退出 = 性能组：内存/事件总线/MCP，§7:351"性能类北极星"口径）。

**D16 三层压缩对外部 ACP agent = 全拉取式（pull-based）。**（用户 2026-12-24 批准；builder check Q1）
§4.5:238 边界：Tessera 不进入外部 agent 的 prompt 组装。三层生效方式：
- **静态层** → MCP resource（项目规则文件 AGENTS.md + 终端环境元数据），agent 按需取用；
- **动态层** → MCP 工具返回值 + 事件驱动提醒（命令失败/文件变更节点），经工具调用通道送达（§4.5:238"动态层退化为 MCP 工具返回值 + 经审批键入注入两条通道"）；
- **持久层** → tessd 侧 scratch 归档 + 恢复工具：agent 可选调用 `context.archive`（把终端侧会话历史序列化到可读 scratch 文件）/ `context.restore`（按归档路径恢复）；"非有损"口径 = 终端侧历史可从归档完整恢复（恢复后 diff 验证可测）。
- 拒绝的替代：(b) tessd 主动监控 token 用量并主动归档——复杂度高（ACP 用量跟踪 + 主动写入器）且 agent 可见行为不变（仍须拉取），收益存疑；(c) 持久层顺延——悄悄缩 wedge 目标，拒。
- A/B treatment 臂暴露全部拉取面（含归档/恢复工具）；control 臂仅裸 scrollback。

**D17 三个继承项范围裁决。**（用户 2026-12-24 批准；builder check Q3）
- **① 索引增量 <5 s + CPU 不抢占**（§8:331）= 设计约束 + 校准记录项，非硬退出门。索引器架构必须满足（事件驱动增量、低优先级后台、禁热路径全量重扫），但退出判定不含此项（性能组硬门 = 内存/事件总线/MCP）。
- **② 索引/审计静态加密**（§10 风险 6"Phase 1 考量项"）= **顺延 + 决策记录**：Phase 2 候选（与编排层同期）；过渡期缓解 = 文件权限 0600 + 仅本机存储（§9:374）+ 输出不落盘（D10）缩小敏感面。考量已做，决定顺延，理由记录在案。
- **③ MCP 渐进披露**（§10 风险 3"必须实现"+ §4.4）= **最小版进范围**（T5）：默认只暴露最小工具集（Phase 0 三工具 + 只读上下文取用），写入/注入类与索引/联合事件类按会话/配置 opt-in 加载 schema。理由：Phase 1 工具面大增，全量暴露吃 agent 上下文窗口（Risk 3），破坏 4k 预算（D15）与 A/B 公平；最小版成本低（工具注册门控）。

## 5b. Builder 裁决堆（M 级，无需用户门；用户可读时核验）

builder check 确认以下可由 builder 自决，已定案：

| # | 裁决 | 取值 |
|---|------|------|
| M1 | 审计文件轮转 | 按日切分 + 单文件 64 MiB 帽；轮转不截断链（prev_hash 跨文件延续） |
| M2 | MCP 工具命名空间 | `terminal.*`（Phase 0 既有）/ `context.*`（归档恢复/组装）/ `index.*`（文件/符号查找）；渐进披露按命名空间分组 opt-in（D17③） |
| M3 | pane 租约超时默认 | 60 s（可配置）；用户强占立即生效；T4 实测后可调 |
| M4 | PowerShell 覆盖口径 | PS 7+ 主路径（OSC 133 经 PSReadLine hook）；Windows PowerShell 5.1 best-effort + 退化记录（不钉退出） |
| M5 | ring buffer 全局帽 | per-pane 8 MiB + 全局 64 MiB（超出按 LRU pane 淘汰最旧字节，诚实标记） |
| M6 | ACP↔MCP 会话身份绑定 | 统一 `session_id`：ACP client 创建会话时向 tessd 注册同一 id；MCP 工具调用携带该 id 关联审计/事件 |
| M7 | fish/PS e2e 深度 | R7 三层按 runtime 展开：逻辑层单测（模板渲染）+ 接口层（畸形输入/断连）+ runtime e2e（WSL fish 实跑；PS 经 CI windows 腿） |

## 6. 代码落点草图

| 位置 | 内容 | 任务 |
|------|------|------|
| `crates/context`（扩展） | 索引（git∩tree-sitter）、联合事件 schema、三层组装（全拉取式 D16）、scratch 归档/恢复、token 预算 | T3/T5 |
| `crates/acp`（新） | ACP v1 client、会话生命周期、permission→bridge 统一、双 agent 适配 | T4 |
| `crates/tessd`（扩展） | ring buffer、审计日志（v2 哈希链）、ACP 会话宿主、Zellij 只读 backend | T1/T2/T4/T7 |
| `crates/tess`（扩展） | agent 会话 CLI、audit verify CLI、ring buffer 配置 | T1/T4 |
| `crates/protocol`（扩展） | MCP 工具面：`index.*`/`context.*`/联合事件 + 渐进披露门控（D17③）；`read_scrollback` 实装 | T3/T5/T2 |
| `crates/session`（扩展） | fish/PowerShell shell integration 模板；Zellij backend 骨架复用 | T6/T7 |
| `tests/eval`（扩展） | 语料 30–50、A/B 双臂 runner（pooled 门 + 逐 agent 透明）、性能校准 | T8 |

依赖方向不变量：`acp`/`context` 不依赖 `tessd`；tessd 聚合二者；protocol 只依赖 context 的 schema 类型。agent 永不直接持有 PTY 句柄（经 tessd bridge）。

## 7. 任务草图（细节由 writing-plans 展开）

| # | 任务 | 依赖 | 不可裁剪 |
|---|------|------|----------|
| T0 | 研究 spike：ACP Rust SDK（许可/版本/MSRV）、pi-acp×本地 Pi×strata 实跑、`opencode acp`×strata 实跑、zellij 只读 API、tree-sitter 语法选型 | — | ✅（Phase 0 T0 先例） |
| T1 | 不可变审计日志（D10：哈希链 + 命令脱敏入审计/输出不入 + 验证工具 + 崩溃恢复 + legacy 迁移） | 可并行 | ✅（安全北极星） |
| T2 | ring buffer（D11/M5）+ `read_scrollback` 实装（关 R17）+ 内存重测 | — | ✅ |
| T3 | 索引最小版（D9：事件驱动增量 D17①）+ 联合事件 v1 | T2（事件流） | ✅（wedge） |
| T4 | ACP client v1（D7/D8：双 agent、permission 统一 §262、M6 会话绑定、孤儿进程修复=Phase 0 minor #2） | T0/T1 | ✅（wedge） |
| T5 | 三层上下文组装（D16 全拉取式）+ scratch 归档/恢复 + MCP 取用面 + token 预算（D15）+ 渐进披露最小版（D17③/M2） | T3/T4 | ✅ |
| T6 | fish + PowerShell shell integration（OSC 133；≥95% 含 fish；cmd.exe `\r` 约定修正；M4/M7 口径） | — | ✅（退出标准含 fish） |
| T7 | Zellij 只读 backend | T0 调研 | 可裁剪（非退出标准） |
| T8 | A/B 校准（D12：语料 30–50、真实 agent 双臂、pooled ≥80%+≥20pp）+ 性能校准（事件总线 <100 ms、MCP <200 ms） | T4/T5/T2 | ✅（退出标准） |
| T9 | pane 所有权/排队定案（D14/M3，未决问题 5）+ G1 评估文档（D13） | T4 实测 | ✅（§10:405 + §7:351） |
| T10 | Phase 1 退出报告 + TmuxBackend 接线 daemon CLI（Phase 0 顺延）+ 台账收官 | 全部 | ✅ |

裁剪顺序（进度紧张时，仿 Phase 0 范围防线）：T7（Zellij 只读）→ T6 的 PowerShell 半条（fish 保，因 ≥95% 钉 fish）→ T3 语言集收窄（Rust/TS 保）。**T0/T1/T2/T4/T8 不可裁剪。**

## 8. 退出标准映射（§7:351 + §8）

| 标准 | 阈值 | 口径 | 测量 | 任务 |
|------|------|------|------|------|
| 命令块识别 | ≥95%（bash/zsh/fish 标准序列，含多行/退出码/cwd） | — | metrics_harness accuracy（语料扩展含 fish/PS 序列） | T6/T8 |
| 事件总线延迟 | P95 <100 ms | — | 新校准 harness（注入→事件回流计时） | T8 |
| MCP 往返 | P95 <200 ms（本地，校准口径） | — | metrics_harness latency（Phase 0 已建，阈值收紧 300→200） | T8 |
| tessd 内存 | <100 MB（1000 命令 + ring buffer 环满双场景重测） | — | metrics_harness memory（R17 跟进） | T2/T8 |
| A/B 定位命中率 | ≥80% 且 Δ≥20pp vs 裸 scrollback | **pooled（两 agent 合并）**，逐 agent 透明报告（D12） | A/B 双臂 runner（真实 agent，合成语料，诚实口径） | T8 |
| 安全 | 注入 100% 经 bridge；审计覆盖全部注入+工具调用（命令+决策，D10）；silent-exec=0 | — | e2e 断言 + audit verify | T1/T4 |
| 未决问题 5 | 定案文档 + 钉扎测试 | — | T9 | T9 |
| G1 | 评估文档产出 + 用户决策 | — | T9 | T9 |

## 9. Phase 0 顺延项 + 考量顺延映射

| 顺延项 | 落点 |
|--------|------|
| 评测集真实采集（line 412 豁免） | D12 升级路径（用户依赖，继续顺延，harness 即插即换） |
| scrollback ring buffer（R17） | T2/D11 |
| 北极星校准（MCP <200 ms、A/B ≥80%+≥20pp、事件总线 <100 ms） | T8/D12/D15 |
| TmuxBackend 接线 daemon CLI | T10 |
| cmd.exe 仅 CR/CRLF 终结约定 | T6 |
| agent timeout 孤儿 pi.exe 孙进程（Phase 0 minor #2） | T4 |
| macOS 3.2 退化（DEBUG-trap 回退） | 记录在案，T6/T7 顺带验证，不钉退出 |
| 索引/审计静态加密（§10 风险 6 考量项） | **D17② 顺延 Phase 2 候选**（过渡期 0600 + 仅本机 + 输出不落盘） |

## 10. 开放问题（用户门）

1. **G1 决策归属**：Phase 1 末产出评估文档 + 建议，用户拍板（D13）——阶段末用户门之一。
2. builder check "theirs" 堆（Q1–Q4）：**已全部裁决**（2026-12-24 用户批准，见 D10/D12/D16/D17）。

---

*本基线经 builder check（独立子代理审读）+ 用户批准 Q1–Q4 后定稿；下一步 = writing-plans 产执行计划。*