# G1 决策门评估：自有渲染面（方案 A）vs controller-first（方案 B）

**状态**：评估完成，**决策归用户**（阶段末门，设计基线 D13——产品决策，
同合并批准）。本文档 = 评估 + 建议，**不是决策**；G1 不在此关闭。
**默认路径** = 保持 controller 形态（《终端设计文档》§3:123"否则长期
保持 controller 形态"）。
**依据**：《终端设计文档》§1.1:60（libghostty-vt 关键事实）、§3.2:116-123
（两方案对照表 + G1 门）、§1.2:79（竞争点定位）；Phase 1 实证 = T0 spike
（`docs/plans/spike-results-phase1.md`）、T4（多 agent 宿主）、T7
（ZellijBackend 只读）。

---

## 1. G1 门的原文约束

§3.2 决策门 G1（Phase 1 末）：

> 届时若自有 UI 面有明确产品需求与生态验证，启动方案 A 的 spike
> （libghostty-vt + Ghostling 参考，输出 PTY + GPU 渲染器的工作量与性能
> 评估）；否则长期保持 controller 形态。

两个触发条件：**明确产品需求** + **生态验证**。本文档逐一评估。

## 2. 范围修正（load-bearing——评估的前提）

§3:123 已废弃 v0.1 的误判表述（"用 libghostty 在 4–6 周内构建最小可嵌入
surface"）。修正后的事实（§1.1:60，官方原文钉扎）：

- **libghostty-vt 是终端仿真状态库，不是终端**："It doesn't draw and it
  doesn't talk to a pty. Both of those are yours."（Ghostty 官方措辞）。
  它提供：字节流解析、屏幕/scrollback/光标/样式状态、kitty graphics
  protocol 解析、tmux control mode 解析、OSC 133 命令块切分、selection
  API。C ABI 自 1.0 稳定，无外部依赖（只需 libc，可选 freestanding）。
- **方案 A 的真实工作量 = 重做 Ghostty 应用层**：PTY 管理 + GPU 渲染器 +
  窗口集成，全部自建（§3:119"工作量可参考社区 Ghostling 项目评估"）。
- **可复用的渲染组件尚未存在**：完整 libghostty（渲染、窗口层）"正在拆分
  为独立库逐步发布，尚未就绪"（§1.1:60）——今天选择方案 A，渲染器无论如何
  都得自己写，libghostty-vt 只省掉解析层（而解析层在 controller 形态下
  已由 tmux/Zellij 事件模型 + OSC 133 摄入覆盖——Context Engine 的实际
  输入）。

**结论前置**：任何"方案 A 很快/很便宜"的直觉都建立在 v0.1 误判上。本
评估的工作量判断以修正后范围为准。

## 3. 方案 A 工作量评估（定性——数字归 spike）

按 §3:123，spike 的输出才是工作量/性能数字；本节给结构判断（spike 前
输入，非估算）：

| 组件 | 自建程度 | 备注 |
|---|---|---|
| PTY 管理 | 中（部分复用） | portable-pty 已在树内（PtyBackend）；但会话/窗口集成、resize、进程树语义是 Ghostty 应用层工作 |
| 文本渲染引擎 | **大** | 字形光栅化 + shaping（HarfBuzz/CoreText/DirectWrite 级）+ 字距/连字 + fallback 字体栈——Ghostty 用自有 text engine，无现成可嵌组件 |
| GPU 渲染器 | **大** | 每平台后端（Linux OpenGL/EGL、macOS Metal、Windows DX/ConPTY 生态）+ 渲染线程模型（Ghostty：每终端独立读/写/渲染线程）+ 图集管理 + 滚动合成 |
| 窗口集成 | **大** | 每平台窗口/输入/剪贴板/拖拽/多窗口——平台专属代码量最大的一块 |
| 解析/状态 | 小（复用） | libghostty-vt 全覆盖（含 kitty graphics + tmux control mode + OSC 133） |
| 性能硬化 | **未验证** | §3:120 风险行原文："渲染路径未经验证，4–6 周无法交付 Phase 0" |

**Ghostling 参考的定位**：社区项目 Ghostling 演示了基于 libghostty-vt 的
**最小完整终端**（§1.1:60）——证明"状态库 + 自有应用层"路径可行，同时
也是规模参照：Ghostling 是 hobby 级最小实现；方案 A 要对标的是 Ghostty
**生产级**应用层（多年硬化：渲染正确性、字体边界、平台输入怪癖、性能
回归）。可行 ≠ 便宜。

**时间尺度判断（定性）**：方案 A 是**多季度工程项目**，不是 Phase 间隔
内的 spike 能收敛的交付；期间 Phase 1 已交付的协议层（MCP/ACP/审计/上下文
引擎）与其**并行无冲突**（渲染面在协议层之外），但任何"先做渲染面"的
排期都会把协议层发布推迟到未验证路径之后——与 §3:112"让协议层先发布、
先获得生态反馈"的立场相悖。

## 4. 方案 A 收益评估

方案 A 的收益（§3:121 适用行）："未来需要**完整终端品牌**与自有体验时"。

对照 §1.2:79 的定位（v0.2 收窄后的竞争点）：

> 渲染性能与 UI 不是 v1 的主战场（用户保留自己最喜欢的终端），**上下文
> 质量、会话编排语义、安全边界**才是三个竞争点。

- 收益与定位**错位**：方案 A 押注的正是 v1 明确不押注的维度；
- 竞争态势（§1.1:58/65）：Warp（agentic development environment + 自有
  UI + OFS）与 Intelligent Terminal（ACP agent pane + 错误检测）已在
  "AI 终端产品"维度快速迭代——方案 A 是进入对方最强主场、且用未验证
  路径追赶；
- 方案 B 的差异化不受损：Tessera 的缺口在**开放的会话级上下文基础设施
  层**（§1.2:71-77）——该层与渲染面解耦（controller 形态下用户保留自己的
  终端，Tessera 提供协议 + 上下文 + 编排）。

## 5. 生态验证证据（T0/T4/T7 观察）

G1 门的第二个触发条件是"生态验证"。Phase 1 实证观察**一致指向协议层
而非渲染层**：

1. **T0（spike §4/§7）**：ACP 双 agent（pi-acp + opencode acp）经 Rust SDK
   端到端实跑通过；两 agent 的 MCP server 支持实证（OpenCode：配置文件 +
   MCP-over-ACP 双通道；Pi：配置文件通道）——**agent 生态经协议接入终端
   服务**，且 `tessd mcp` 与真实后端（PtyBackend headless 会话）端到端
   可用。生态的集成面是 MCP/ACP，不是渲染 API。
2. **T0（spike §5）+ T7**：Zellij 只读观测面（`events` JSONL 结构化事件 +
   `dump-screen`/`subscribe` 内容 + `list-sessions` 枚举 + `run` 拉起）
   逐项实证——**controller 形态的后端是真实且结构化的**；T7 交付
   ZellijBackend（只读）落树，`SessionBackend` 抽象证明后端正交（T10 将
   接线 TmuxBackend——同一抽象第三实现）。tmux MCP server 社区项目 +
   `zellij-agent-tools`（§1.1:61-62）同样印证"终端作为可编程后端"是已
   验证的集成面。
3. **T4（多 agent 宿主）**：双 agent 经 ACP 原生权限请求收敛统一审批
   bridge + 审计——**编排价值在协议层实现**，零渲染面参与。T9（本文档
   同期）的 pane 租约同样纯协议层落地。
4. **Intelligent Terminal（WTA）信号**（§1.1:65）：微软最深的 AI 终端
   集成押注 = ACP + agent pane **嵌入既有终端形态**——C++ 终端本体不谈
   ACP，全部终端操作经 COM 协议边界（Mediated Host Bridge 的已验证实现）。
   即使"终端厂商亲做 AI"，走的也是协议中介路径，不是渲染面集成路径。
5. **libghostty 完整库未就绪**（§1.1:60）：方案 A 想复用的渲染/窗口组件
   "正在拆分逐步发布，尚未就绪"——生态尚未提供方案 A 的关键依赖；等待
   其就绪 = 把 Phase 2 排期押在外部项目的拆分进度上。

**生态验证结论**：触发条件"生态验证"指向**反面**——验证支持的是方案 B
（协议层 + controller 形态），不是方案 A。

## 6. 建议

**保持 controller 形态（方案 B）。** 理由汇总：

1. **范围修正**使方案 A = 多季度未验证工程（§2/§3）——不是 Phase 间隔
   能收敛的选项；
2. **收益错位**（§4）：方案 A 押注 v1 明确不押注的渲染/UI 维度，且是进入
   Warp/IT 最强主场；
3. **生态验证指向反面**（§5）：T0/T4/T7 + WTA 信号一致支持协议层路径；
4. **触发条件未满足**（§1）：Phase 1 未收集到"自有 UI 面明确产品需求"
   的信号（无用户/生态侧诉求记录）；
5. **默认路径**（§3:123）："否则长期保持 controller 形态"——证据不支持
   启动条件时，默认即答案。

**若用户决策启动方案 A**（G1 门的另一分支）：下一步 = §3:123 钉扎的
spike（libghostty-vt + Ghostling 参考，输出 PTY + GPU 渲染器的工作量与
性能评估）；本文档 §3 的组件分解即 spike 的范围输入。spike 前不动产品
代码（渲染面与协议层解耦——协议层投资不浪费，这是方案 A 延迟启动成本
低于表面原因的关键）。

## 7. 诚实边界

- 本评估是**案头评估**（设计文档 + Phase 1 任务报告/spike 结果证据）；
  **未跑渲染 spike**——工作量/性能数字定性（"多季度工程"vs"4–6 周"），
  非估算；数字归 §3:123 钉扎的 spike（若用户启动方案 A）。
- Ghostling 规模参照未深入审计（仅 §1.1:60 既有记录）；spike 应包含
  Ghostling 代码量/功能面的实际测量。
- libghostty 完整库拆分进度是移动靶（§1.1:60"逐步发布"）——若未来渲染
  库就绪 + 产品需求出现，G1 可重开（门是阶段性的，不是永久关闭）。

## 8. 决策请求（用户，阶段末）

- [ ] **维持 controller 形态（建议）**——G1 关闭，方案 A 保持"未来可选
      路线"（§3:110），触发条件满足时重开；
- [x] **启动方案 A spike**——按 §3:123 范围（libghostty-vt + Ghostling
      参考 → PTY + GPU 渲染器工作量/性能评估），本文档 §3 作范围输入。

**决策记录（用户，2026-12-26，阶段末门 D13）：启动方案 A spike。**
G1 由用户决策关闭——本记录 = 决策归档（非文档单方关闭；D13 决策权归用户，
用户已于阶段末门行使）。**下一步** = §3:123 钉扎的 spike：libghostty-vt +
Ghostling 参考 → 输出 PTY + GPU 渲染器的工作量与性能评估；本文档 §3 的组件
分解 = spike 范围输入。**spike 前不动产品代码**（渲染面与协议层解耦——协议
层投资不浪费，这是方案 A 延迟启动成本低于表面原因的关键）。spike 属下一
阶段工作，需独立计划/brief（不在本评估文档展开）。诚实边界沿用 §7：本评估
为案头评估（未跑渲染 spike），工作量/性能数字定性，实测归 spike。