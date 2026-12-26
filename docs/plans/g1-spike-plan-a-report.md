# 方案 A（自有渲染面）工作量/性能评估报告

> G1 Spike · 研究日期 2026-12-26 · 分支 `g1-spike-plan-a`
> 计划：`docs/plans/2026-12-26-g1-spike-plan-a.md`（commit `f37d0bc`）
> 输入：S1 `libghostty-vt` 能力/集成 · S2 Ghostling 规模/架构 · S3 Ghostty 应用层分解 + 性能可行性
> （findings：`.superpowers/sdd/2026-12-26-g1-spike-plan-a/s{1,2,3}-findings.md`，git-ignored）
> **诚实声明**：结论数据驱动，不预设支持任一方向。每数字有实测/来源支撑或诚实标「未验证」。
> 产品代码零改动（实验在 `experiments/` 隔离目录，untracked，非 workspace member）。

---

## 0. TL;DR（split verdict）

案头评估（`docs/plans/phase1-g1-assessment.md` §3/§6）的「方案 A = 多季度未验证工程」
判断**需要拆分**——spike 实测后：

- **① Ghostty 级替代**（完整生产终端，含 shaping/GPU 渲染器/多平台窗口）：
  **多季度工程判断成立**。~117k LOC 多年硬化代码（**派生式**：文本引擎 30.7k Zig +
  渲染器 15.9k Zig + 窗口 70k+〔macOS 39k Swift + Linux 31.9k C/GTK〕，S3 审计），
  **无 C ABI 不可 Rust 嵌入**；Windows 窗口是净新增（Ghostty 官方已弃 Windows 应用）。
- **② 功能性 libghostty-vt 渲染面**（Windows + Linux，非 Ghostty-parity）：
  **可行性已证、工作量中等**——libghostty-vt 1.1.0 ABI 稳定 + Windows prebuilts +
  7 分钟 Rust FFI 集成实测跑通（S1 实验）；RenderState API 桥生产验证（S3）；
  Windows 社区路径已验证（murrtty/Polter/noctty/mite）。
  **但无任何单一先例走过 tessera 完整路径**（Rust 绑定 + 自有窗口/渲染 + 协议层共存）
  ——这是诚实的未验证区间，是下一步实验的对象。

**「渲染路径未验证」风险（设计文档 §3:120 / G1 §6）在生态层面退役**——但 tessera
专属端到端性能仍**未验证**（S1 实验未测性能；S3 本地无 C/Zig 工具链未跑 benchmark）。

**建议**（§5，数据驱动）：方案 A 以「功能性 libghostty-vt 渲染面」形态启动是**数据
支持的**——但必须先走一个**窄路径验证 spike**（Rust 绑定 + 最小窗口/渲染 + 协议层
共存），而非直接投入完整 Phase 2。

---

## 1. libghostty-vt 能力/集成（S1）

### 1.1 能力核实（G1 §2 列表 vs 官方 docs + 1.1.0 headers + probe 实验）

| # | claim | 判定 | 证据 |
|---|---|---|---|
| 1 | 字节流解析 | ✅ 成立 | 官方文档主页 + 实验实证（`vt_write` 喂入含 OSC/CSI 字节流，状态正确） |
| 2 | 屏幕/scrollback/光标/样式状态 | ✅ 成立 | `terminal.h` API（cursor/style/scrollback/selection）+ 实验断言全过 |
| 3 | kitty graphics protocol | ✅ 成立 | 官方 docs + headers（`ghostty-vt` surface 含 graphics） |
| 4 | **tmux control mode** | ⚠️ **修正** | **官方 release build 中 OFF**——build option 由 Oniguruma 合成，而 Oniguruma 不在 libghostty-vt 依赖列表；probe 实测 prebuilt Windows DLL = `false`。**设计文档 §1.1:60 需此 caveat** |
| 5 | OSC 133 命令块 splitting | ✅ 成立 | headers + 实验实证（`select_output` 精确提取命令块） |
| 6 | selection API | ✅ 成立 | `terminal.h` selection API + 实验断言 |
| — | "doesn't draw / doesn't talk to a pty" | ✅ 逐字定位 | group__terminal 官方文档原文（G1 §2 引用成立） |

### 1.2 C ABI 状态

- **1.0.0（2026-11-06）起稳定**，add-only minor 规则，CI 强制（官方 CONTRIBUTING/CI 配置）。
- ~30 headers + 专属 release channel（`release.files.ghostty.org`，`vt-X.Y.Z` tags，
  prebuilt **Windows/macOS-iOS/WASM** zips）。
- **当前最新 1.1.0**（2026-12-10）——与设计文档 §1.1:60 一致。
- Rust 绑定路径：**手写 FFI（probe 实证 ~7 分钟集成）** / bindgen（未验证——本机无
  libclang）/ 社区 crate `ghostty-vt`（~32k 下载，pin 1.0.1，质量未审计）。
- "no dependencies" = consumer-side true（构建静态链接 6 个 vendored MIT/Apache/BSD 包，
  含 Wuffs）。

### 1.3 集成形态（docs + 实验清晰）

`terminal_new` → `vt_write`（never-fails、resumable、fuzz-hardened）→ effects 回调
（含 `WRITE_PTY`）→ `RenderState` 每帧 update/draw/clean（formatter = snapshots only）。
**消费者拥有 pty/渲染/窗口化**——与 G1 §2「状态库 + 自有应用层」定位一致。

### 1.4 最小消费者实验（Q4，DONE）

- 位置：`experiments/libghostty-vt-probe/`（untracked，独立 `[workspace]`，非 root
  workspace member，未提交；下载/审计物在 `%TEMP%\opencode\libghostty-probe\`）。
- 形态：Rust 手写 FFI 对官方 prebuilt Windows DLL（1.1.0，SHA256 校验；minisign 未验证
  ——工具不可用，诚实记录）。**零 crate 依赖**（R13：libghostty-vt 1.1.0 MIT exact-pin）。
- **~7 分钟从零到跑通**，全断言过：cursor (7,2) / `cursor_at_prompt=true` / styles
  preserved / OSC 133 `select_output` 精确提取命令块。
- **意义**：解析层集成风险**实质性低于 v0.1 时代估算**（ABI 稳定 + Windows prebuilts +
  7 分钟 Rust 集成已证）。

### 1.5 完整 libghostty 库拆分进度（Q5）

**「尚未就绪」仍成立**（实测 2026-12-26）：仅 `vt-*` releases（1.0.0→1.1.0）；渲染/
窗口层仅以 `include/ghostty.h` 存在 = "libghostty-internal… not designed for external
use"（macOS app 是唯一消费者）；GPU 渲染库计划中（2025-09 blog）但**无 release、无
时间表**。**无依据把 Phase 2 押在它就绪上**——渲染器仍须全自建（方案 A 前提不变）。

---

## 2. Ghostling 规模/架构（S2）

### 2.1 仓库实况（比 G1 表述更「官方」）

- **`github.com/ghostty-org/ghostling`** ✅ 存在——**ghostty-org 官方 org，非第三方个人**。
- **Mitchell Hashimoto（Ghostty 作者）81/89 commits**——G1「社区项目」标签**有误**
  （实为 Ghostty 作者官方 demo，**强化参照权威性**）。
- 1,197 stars / 61 forks / MIT / C；created 2026-03-20，**last push 2026-08-09（休眠
  ~4.5 个月）**，无 releases。

### 2.2 代码量实测（tokei 12.1.2 + cloc 2.12 交叉验证一致）

- **`main.c` 单文件 = 1,618 行 C**（1,045 code / 387 comment / 186 blank）。
- 全仓 2,080 行（tokei）/ 9 文件 1,450 code（cloc）；余 = CMake/Nix/docs。
- deps 经 CMake 拉取（ghostty pin `f64f4aca`，raylib 5.5）。

### 2.3 架构

- **libghostty-vt 包办全部**解析/状态/reflow/scrollback/kitty-gfx/key+mouse 编码。
- 自有层（~1.6k C）= forkpty PTY（**POSIX-only**）+ 单 Raylib 窗口 + input 翻译 +
  **per-cell DrawTextEx 2D 渲染**（假 bold/italic，**无 shaping**）+ scrollbar；
  单线程 60FPS。

### 2.4 功能面 vs Ghostty 生产级

- README 自 declared："not daily use… didn't audit correctness… this is C"。
- 无 shaping/fallback 字体、无 GPU 渲染器、无 tabs/splits/config/clipboard/search；
  kitty-kbd 经 GLFW 坏；CI = build-only。
- **零 Windows 支持**——Windows 应用层（tessera 平台范围）**无任何参照**。
- 未 build/run（无 runtime/perf 数据）；pinned ghostty commit 版本未验证。

### 2.5 对 spike 的意义

**「可行 ≠ 便宜」实证支持**——1,618 行是 **demo** 成本，非生产应用层成本（S3 量化
Ghostty 本体）。官方 demo 用 Raylib 简单 2D 渲染（非 GPU 渲染器/shaping）= 生产级差距
的直接证据。**零 Windows = tessera 平台范围的参照缺口**（重要——Windows 路径只能靠
社区先例，S3 Q4）。

---

## 3. Ghostty 应用层分解 + 性能可行性（S3）

> 方法：Ghostty 源码审计（shallow clone @ main `44d45fd`，隔离目录）+ web 研究 +
> 树内 `portable-pty`/`PtyBackend` 只读审计。LOC = 原始行计数（含空行/注释）。

### 3.1 结构性事实

1. **Ghostty 应用只有两个平台运行时**：`Runtime = enum { none, gtk }`（Linux→gtk；
   其余→none=仅 lib）。macOS app = `macos/` Swift。**源码树内不存在 Windows 应用运行时**。
2. **Ghostty 官方已放弃 Windows 应用**：Discussion #12371（2026-04 开设，2026-12-01
   关闭）："Since the Ghostty team does not plan to make an official Windows build
   anymore, we have closed #2563 and decided to leave it up to our community to create
   libghostty-based Windows terminals"。→ 案头 §3 表中 "Windows DX/ConPTY 生态" 在
   Ghostty 代码里**没有对应物**。
3. **libghostty-vt 已独立发布且稳定**（本 checkout 内 PACKAGING 证实）。

### 3.2 per-component 工作量（案头 → 实测修正）

| 组件 | 案头 | 实测修正 | 依据 |
|---|---|---|---|
| **PTY 管理** | 中 | **中（复用面比假设厚）** | in-tree `PtyBackend`（254 LOC：spawn/read/write/ConPTY-DSR）+ `integration.rs`（4-shell OSC 133 注入）已覆盖 ~2/3；Ghostty `pty.zig`（520 LOC 含 195-LOC ConPTY）与 portable-pty 0.9 重叠；gaps = resize 接线（trivial）+ 进程树语义 + 窗口桥 |
| **文本渲染引擎** | 大 | **Ghostty-class 大 / functional 中** | Ghostty engine = 30.7k LOC Zig（shaper 6.6k 含 HarfBuzz+CoreText、face 3.2k、自有 OpenType+glyf 光栅器、atlas/fallback/NerdFont）——**无现成可嵌终端级组件**，但 building blocks（HarfBuzz/DirectWrite/FreeType）现成；mite（D3D11+DirectWrite <2MB）/Kwi/Ghostling 证薄引擎路径 |
| **GPU 渲染器** | 大 | **Ghostty-class 大 / single-backend 中** | 15.9k LOC，仅 `opengl\|metal` 后端，4 线程模型确认；**RenderState API 桥已建 & 生产验证**（Ghostty 自有渲染器迁移至它 PR #9662；`example/c-vt-render` = 244-LOC 消费者）；Windows 后端 vs Ghostty 净新增，但 mite/murrtty/Polter 先例存在 |
| **窗口集成** | 大 | **大（Windows 特殊）** | macOS 39k Swift + Linux 31.9k GTK + Surface 6.8k + input 15k；**Ghostty 零 Windows 窗口代码**——但社区已验证路径：murrtty（全 Win32 apprt：tabs/splits/IME/clipboard + WGL）/Polter（Rust host + ConPTY）/noctty（daily-driver 350+ stars）/mite/Wintty |
| **解析/状态** | 小（复用） | **小（复用，S1 实证）** | libghostty-vt 全覆盖（含 kitty graphics + OSC 133 + selection）；**tmux control mode 官方 build OFF**（S1 修正） |

### 3.3 性能可行性（§3:120 未验证风险）

- **生态证据充足**：Ghostty IO best-in-class（`cat 150MB` 575ms vs Alacritty 1.2s；
  DOOM-Fire 842fps，2026-07 数据）；renderer 硬化 36ms→1.9ms 全重绘；libghostty-vt
  10k terminals/4c8GB + SIMD 7.3–16.6x；Kwi 3–35x vs Konsole（870fps DOOM-fire）。
- **§3:120「渲染路径未验证」风险在生态层面退役**。
- **tessera 专属 Rust 绑定 + 端到端性能 = 未验证**（S1 实验未测性能；S3 本地无 C/Zig
  工具链未跑 Ghostty benchmark，引用数字 = published data）。

### 3.4 「多季度」判断双向变化

- **DOWN**：可行性风险退役（RenderState + 3 生产/半生产验证线 + Windows 先例）+
  in-tree 资产比假设厚。
- **UP/维持**：Ghostty-parity 质量栏 = ~117k LOC 多年硬化代码（Zig/Swift/C 混合）无 C ABI +
  Windows 窗口净新增。
- **Net = split verdict**（§0）。

---

## 4. 工作量评估（S4 整合）

### 4.1 两条路径的工作量（实测依据落地）

| 路径 | 工作量 | 依据 |
|---|---|---|
| **① Ghostty 级替代** | **多季度**（判断成立） | ~117k LOC 多年硬化代码（Zig/Swift/C 混合）无 C ABI；文本渲染 30.7k + GPU 15.9k + 窗口 macOS 39k/Linux 31.9k；Windows 净新增 |
| **② 功能性 libghostty-vt 渲染面**（Win+Linux，非 Ghostty-parity） | **中等**（可行性已证；**窗口集成为最大剩余单项**——§3.2 维持「大」） | libghostty-vt 1.1.0 ABI 稳定 + Windows prebuilts + 7 分钟 Rust FFI 实证（S1）；RenderState 桥生产验证（S3 PR #9662）；薄引擎路径已证（mite/Kwi/Ghostling）；in-tree PtyBackend 复用 ~2/3。**限定**：文本/GPU 渲染「功能级=中」以薄引擎路径（mite/Kwi 类）为前提，但**窗口集成按 §3.2 维持「大」**（Windows 净新增、无 Ghostty 参照）——窄 spike 应先验证 Windows 窗口（§5.1） |

### 4.2 路径 ② 的诚实未验证区间

**无任何单一先例走过 tessera 完整路径**：
- Rust 绑定（S1 手写 FFI 已证**可行**，但仅解析层；渲染层 RenderState 绑定未实测）
- 自有窗口/渲染（社区先例存在但非 tessera 形态）
- **协议层共存**（tessera 的 ACP/context-engine 与自有渲染面共存——无先例）

→ 这是下一步**窄路径验证 spike** 的对象（§5）。

### 4.3 平台范围注记

- **Windows**：Ghostty 官方弃 + 零窗口代码——但社区路径已验证（murrtty/Polter/noctty/
  mite/Wintty）。tessera 平台范围的核心风险在 Windows，而 Windows 恰是 Ghostty 无参照处。
- **Linux/WSL**：GTK 运行时存在（31.9k LOC）但 Ghostty 不用它做嵌入；libghostty-vt
  Linux prebuilts 存在。
- **macOS**：仅注记（R12 非阻塞）；Swift app 存在但非 tessera 范围。

---

## 5. 建议（数据驱动，不预设）

> **维度限定**：本 spike 仅评估**工作量/性能**维度（§3 组件分解 + 性能可行性）。案头
> 评估「保持 controller 形态」的原推荐还基于**产品定位**论据
> （`phase1-g1-assessment.md` §4/§5——协议层价值、差异化定位），本 spike **未重新审查、
> 未推翻**。用户门应结合两维度决策。

**方案 A 以「功能性 libghostty-vt 渲染面」形态启动是数据支持的**（工作量/性能维度）
——但**必须先走一个窄路径验证 spike**，而非直接投入完整 Phase 2：

1. **窄路径验证 spike**（对象 = §4.2 未验证区间）：
   - Rust 绑定 libghostty-vt **渲染层**（RenderState，非仅解析层——S1 实验只证了解析层）
   - 最小窗口/渲染（单平台先行，建议 Windows——tessera 平台范围核心 + Ghostty 无参照处）
   - **协议层共存验证**（tessera ACP/context-engine 与自有渲染面共存——无先例，最高风险）
   - 端到端性能实测（喂真实字节流 → 渲染帧率；退役 §3:120 的 tessera 专属部分）
2. **若窄 spike 过** → 方案 A 成为正式 Phase 2 候选（功能性渲染面，非 Ghostty-parity）。
3. **若窄 spike 不过** → 保持 controller 形态（案头评估原推荐），协议层投资不浪费
   （渲染面与协议层解耦——G1 §6）。

**不推荐**：直接投入 Ghostty 级替代（路径 ①）——多季度 + 无 C ABI + Windows 净新增，
数据不支持。

---

## 6. 诚实边界 + 环境/复现

### 6.1 未验证项（诚实标注）

- **tessera 专属端到端性能**（Rust 绑定渲染层 + 帧率）——未测（S1 实验只证解析层；
  S3 无 C/Zig 工具链）。
- **bindgen 兼容性**——未验证（本机无 libclang）。
- **社区 crate `ghostty-vt` 质量**——未审计（~32k 下载，pin 1.0.1）。
- **RenderState API 未实测**（S1 实验只走解析层；S3 引用 PR #9662 + example 但未跑）。
- **murrtty/Polter 先例形态注记**：两者为 **fork 复用** libghostty-vt（源码级 fork），
  **非 C ABI 嵌入**——其可行性不能完全外推到 tessera 的「C ABI/prebuilt DLL 嵌入」形态
  （S1 仅证解析层 FFI 可行；渲染层未实测）。
- **Ghostty benchmark 数字 = published data**（本地未跑；无 C/Zig 工具链）。
- **Ghostling 未 build/run**（无 runtime/perf 数据）；pinned ghostty commit 版本未验证。
- **tmux control mode 在非 Windows 官方 build 的状态**——S1 仅测 Windows DLL（OFF）；
  非 Windows 未测。
- **「4–6 周」数字本身无直接实证支持**（任一方向）。
- **minisign 校验**——工具不可用，仅 SHA256（S1 实验）。

### 6.2 产品代码零改动（验证）

- `git diff` 空（S1/S2/S3 各自验证）；`crates/` + workspace member 零改动。
- 实验在 `experiments/libghostty-vt-probe/`（untracked，独立 `[workspace]`，非 root
  workspace member，未提交）。
- `.superpowers/sdd/` git-ignored（findings 不入 repo）。
- 本报告 = 唯一新增产品树文件（`docs/plans/g1-spike-plan-a-report.md`）。

### 6.3 环境/复现

- **环境**：Windows x86_64（pwsh 7.7.1）；cargo/rustc 1.100.1；tokei 12.1.2 + cloc 2.12
  （S2）；无 C/Zig 工具链（S3 未跑 benchmark）；无 libclang（S1 bindgen 未验证）。
- **S1 实验复现**：`experiments/libghostty-vt-probe/`（Rust 手写 FFI 对官方 prebuilt
  Windows DLL 1.1.0；SHA256 校验；`cargo run`）。
- **S2 代码量复现**：clone `ghostty-org/ghostling` → `tokei` + `cloc`（交叉验证一致）。
- **S3 源码审计**：Ghostty shallow clone @ main `44d45fd`（隔离目录）+ 树内
  `portable-pty`/`PtyBackend` 只读审计。
- **来源引用**：各 findings 文件含完整 source citations（URL/file path/issue/PR/release）。

---

## 7. 用户门

spike 结论 → 用户决定：
- **方案 A 成为正式阶段**（功能性 libghostty-vt 渲染面）→ 先走 §5.1 窄路径验证 spike。
- **保持 controller 形态**（案头评估原推荐）→ 协议层投资不浪费，归档本 spike。

**数据不预设任一方向**——split verdict 把「多季度」拆成两条路径，让用户基于实测做决策。
**维度注记**：本 spike 仅覆盖工作量/性能维度；`phase1-g1-assessment.md` §4/§5 的产品定位
论据未被重新审查——门决策应结合两维度（§5）。