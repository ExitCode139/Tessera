# 方案 A（自有渲染面）工作量/性能评估 — Spike 计划

> **For agentic workers:** 本计划是**研究 spike**（产出评估文档，**不动产品代码**）。
> 任务步骤 = 研究/调查 + 可验证产出（findings/实测数据），**非代码 TDD**（无失败测试
> 循环——研究任务的"验证" = 来源引用 + 实测命令 + 交叉核对）。执行模式 = 并行研究
> 子代理（S1/S2/S3 独立流）+ 控制器整合（S4）+ 独立审查（S5）。步骤用 checkbox
> （`- [ ]`）跟踪。

**Goal:** 把案头评估的定性判断（方案 A =「多季度未验证工程」，
`docs/plans/phase1-g1-assessment.md` §3/§6）用**实测数字落地**，产出诚实的工作量/
性能评估 + 建议。**结论数据驱动**——可能支持「启动方案 A」或「保持 controller
形态」任一方向（spike 不是验证用户选择，是用实测替换定性判断）。

**Architecture:** 三条独立研究流（libghostty-vt 能力/集成 · Ghostling 规模/架构 ·
Ghostty 应用层分解/性能可行性）并行调查 → 控制器整合为评估文档 → 独立审查诚实性。
必要有限实验（libghostty-vt 最小消费者 / 渲染可行性最小测试）放隔离目录，不入
`crates/`、不入 workspace member。

**Tech Stack:** 研究工具 = web 文档/源码审计（libghostty GitHub、Ghostty 源码、
Ghostling 仓库）+ 代码量测量（tokei/cloc）+ 必要时本地实验（Rust/C 最小消费者）。

**Spec:** `docs/plans/phase1-g1-assessment.md`（§2 范围修正 + §3 组件分解 = 范围
输入；§7 诚实边界）；母设计 `docs/design/终端设计文档.md` §3.2:116-123（G1 门原文）
/ §1.1:60（libghostty-vt 官方事实 "It doesn't draw and it doesn't talk to a pty"）。

**Deliverable:** `docs/plans/g1-spike-plan-a-report.md`（工作量 + 性能 + 建议 +
诚实边界 + 环境/复现）。

## Global Constraints

- **诚实评估（load-bearing，silent-exec=0 族）**：结论数据驱动，**不预设支持用户
  选择**（启动 spike）。实测若显示方案 A 过贵→如实说；若显示可行→同样如实。定性
  判断须有实测/来源支撑；未知/未验证项**诚实标注**（无依据估算 = 违规）。
- **spike 前不动产品代码**：渲染面与协议层解耦（协议层投资不浪费——G1 §6）。评估
  文档 + 隔离目录实验代码；**零 `crates/` 改动、零 workspace member 改动**。
- **实验依赖许可（R13）**：实验若引依赖（libghostty-vt C ABI 绑定 / 渲染库）限
  MIT/ISC/Apache/BSD + exact-pin；实验代码放隔离目录（独立 `experiments/` 或临时
  目录，非 workspace member）。
- **平台范围**：评估覆盖 Windows + WSL/unix（双平台门先例）；macOS 仅注记（R12
  非阻塞）。
- **零云登录（R18）**：研究用 web 文档 + 本地工具；实验（若）本地跑。
- **Git 身份**：`ExitCode139 <zoraeve@gmail.com>`；实验/文档提交不推送（控制器核验
  后推）。

## Review Focus（研究失效模式——审查者重点核验）

1. **预设结论**：评估是否先有结论（支持/反对方案 A）再找证据？→ 核验 findings 先于
   建议、建议跟着数据走。
2. **无依据估算**：工作量/性能数字是否有实测/来源支撑，还是凭空？→ 核验每个数字
   有来源引用或实测命令，或诚实标「未验证」。
3. **libghostty-vt 能力误判**：是否重蹈 v0.1 误判（高估 libghostty-vt 覆盖渲染）？
   → 核验 §2 范围修正（"doesn't draw, doesn't talk to a pty"）被尊重。
4. **Ghostling 规模失真**：hobby 级最小实现 vs Ghostty 生产级的差距是否诚实？→ 核验
   代码量实测 + 功能面对比不夸大可行性。
5. **实验越界**：实验代码是否污染产品树（crates/ workspace）？→ 核验隔离目录。

---

## 研究任务（streams）

### S1: libghostty-vt 能力/集成研究

**Files:** 产出 → S4 整合输入（findings 段落）；实验（若）→ 隔离目录（如
`experiments/libghostty-vt-probe/`，非 workspace member）。

**研究问题：**
- [ ] **Q1 能力核实**：libghostty-vt 实际提供什么？（字节流解析 / 屏幕+scrollback+
  光标+样式状态 / kitty graphics protocol / tmux control mode / OSC 133 命令块 /
  selection API——核实 G1 §2 列表，找官方 docs/源码/header）
- [ ] **Q2 C ABI 状态**：自 1.0 稳定？header 文件？Rust 绑定路径（bindgen/cc crate）？
  外部依赖（只需 libc？freestanding 可能？）
- [ ] **Q3 集成形态**："状态库 + 自有应用层"具体怎样：消费者要做什么（feed 字节流 →
  读屏幕状态 → 自行渲染）？API 可用性（从 docs/源码判断）
- [ ] **Q4 最小消费者实验（按需——若 Q3 从 docs 不明则做）**：写最小消费者（Rust/C）
  feed 一段字节流、读屏幕状态，验证集成难度 + API 可用性。隔离目录。产出 = 可运行
  代码 + 结果记录（集成耗时/难点/API 摩擦）
- [ ] **Q5 完整 libghostty 库拆分进度**：渲染/窗口层"正在拆分逐步发布，尚未就绪"
  （G1 §1.1:60）——当前进度（GitHub release/issues）？若已就绪 = 方案 A 成本结构变化

**验证：** Q1-Q3/Q5 findings 有来源引用（官方 docs/GitHub/源码路径/issue）；Q4 实验
（若做）有可运行代码 + 结果。

### S2: Ghostling 规模/架构研究

**Files:** 产出 → S4 整合输入；实验 = 代码量测量（clone + tokei/cloc）。

**研究问题：**
- [ ] **Q1 项目实况**：Ghostling 仓库（GitHub URL？star/activity/作者/license？）——
  找仓库 + 核实存在性（G1 §1.1:60 提及"社区 Ghostling 项目"）
- [ ] **Q2 代码量实测**：clone + `tokei`/`cloc` 数行 + 语言分布（实测命令 + 数字）
- [ ] **Q3 架构**：怎样用 libghostty-vt？怎样渲染/窗口化？（"状态库 + 自有应用层"
  的规模参照——源码审计）
- [ ] **Q4 功能面对比**：相对 Ghostty 生产级（多年硬化：渲染正确性/字体边界/平台输入
  怪癖/性能回归）完成度多少？hobby 级最小实现 vs 生产级差距（G1 §3"可行 ≠ 便宜"）

**验证：** 代码量 = 实测命令 + 数字（非估计）；架构 findings 有源码引用；功能面
对比有依据。

### S3: Ghostty 应用层分解 + 性能可行性

**Files:** 产出 → S4 整合输入；实验（按需）→ 隔离目录。

**研究问题（按 G1 §3 组件分解）：**
- [ ] **Q1 PTY 管理（案头=中）**：portable-pty 已在树内（`crates/session/src/pty.rs`
  PtyBackend——审计现有复用面）；但会话/窗口集成、resize、进程树语义 = Ghostty 应用
  层工作。真实工作量？（Ghostty 源码 PTY 层审计）
- [ ] **Q2 文本渲染引擎（案头=大）**：字形光栅化 + shaping（HarfBuzz/CoreText/
  DirectWrite 级）+ 字距/连字 + fallback 字体栈。Ghostty 用自有 text engine——核实
  "无现成可嵌组件"是否成立？自建工作量？
- [ ] **Q3 GPU 渲染器（案头=大）**：每平台后端（Linux OpenGL/EGL、macOS Metal、
  Windows DX/ConPTY 生态）+ 渲染线程模型（Ghostty：每终端独立读/写/渲染线程）+ 图集
  管理 + 滚动合成。工作量？（Ghostty 渲染层源码审计）
- [ ] **Q4 窗口集成（案头=大）**：每平台窗口/输入/剪贴板/拖拽/多窗口——平台专属
  代码量最大块。工作量？
- [ ] **Q5 性能可行性（§3:120 未验证风险）**："渲染路径未经验证，4–6 周无法交付
  Phase 0"——有无实证（Ghostling 性能？社区 benchmark？Ghostty 自身性能数据）？
  **最小实验（按需）**：渲染可行性最小测试（若 docs/社区数据不足）
- [ ] **Q6 解析/状态（案头=小，复用）**：libghostty-vt 全覆盖（含 kitty graphics +
  tmux control mode + OSC 133）——核实 S1 Q1（交叉验证）

**验证：** 每组件工作量判断有依据（源码审计/社区数据/实验）；性能可行性有实证或
诚实「未验证」标注。

### S4: 整合 → 评估文档

**Files:** Create: `docs/plans/g1-spike-plan-a-report.md`

- [ ] **Step 1 工作量评估**：per-component（PTY 管理/文本渲染/GPU 渲染器/窗口集成/
  解析状态）自建程度 + 实测/落地工作量 + 整体时间尺度（S1/S2/S3 findings 落地——
  替换案头定性"多季度"为实测依据）
- [ ] **Step 2 性能评估**：渲染路径可行性（S3 Q5 实证 or 诚实标注）
- [ ] **Step 3 Ghostling 规模参照**：实测代码量（S2 Q2）vs Ghostty 生产级差距
- [ ] **Step 4 建议（数据驱动）**：启动方案 A / 保持 controller / 其他——**不预设**，
  跟着 S1/S2/S3 数据走
- [ ] **Step 5 诚实边界 + 环境/复现**：未验证项、未知、实验局限；环境块 + 实验复现
  命令（若做实验）

**验证：** 文档覆盖 G1 §3 全部组件 + 性能可行性；每数字有依据或诚实标注；建议数据
驱动。

### S5: 审查 pass（诚实性/准确性）

**Files:** 审查 `docs/plans/g1-spike-plan-a-report.md`

- [ ] **Step 1 独立审查**：findings 是否实测/来源支撑？工作量判断是否诚实（无预设
  结论）？未知是否诚实标注？有无过度声称？（审查者 = 独立子代理，fresh context；
  重点 = Review Focus 五项失效模式）
- [ ] **Step 2 修订（如需）**：审查发现 → 评估文档修订

**验证：** 审查通过（诚实性/准确性）；修订落地。

---

## 执行模式

- **S1/S2/S3 = 并行研究子代理**（独立流；web 研究 + 源码审计 + 必要有限实验）。
- **S4 = 控制器整合** findings → 评估文档。
- **S5 = 审查子代理**（独立）。
- **台账** = `.superpowers/sdd/2026-12-26-g1-spike-plan-a/progress.md`（spike 阶段
  新台账；R 编号续 Phase 1 之后）。
- **分支** = `g1-spike-plan-a`（自 main `9a368a7`）；评估文档 + 实验提交此分支；
  spike 结论出来后用户决定 merge（若方案 A 成为正式阶段）或归档。

## 验收

- 评估文档覆盖 G1 §3 全部组件（PTY 管理/文本渲染/GPU 渲染器/窗口集成/解析状态）
  + 性能可行性。
- 工作量/性能判断有实测支撑或诚实「未验证」标注（无凭空估算）。
- 结论数据驱动（诚实——可支持任一方向）。
- **产品代码零改动**（实验代码隔离目录；`crates/` + workspace member 不变）。
- 审查 pass 完成（诚实性/准确性）。
- 用户门：spike 结论 → 用户决定方案 A 是否成为正式阶段（Phase 2 候选）或保持
  controller 形态。