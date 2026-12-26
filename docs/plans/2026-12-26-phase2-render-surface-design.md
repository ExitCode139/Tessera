# Phase 2 首增量设计文档：产品级渲染面（Windows）

> **状态**：设计草案——待用户批准（brainstorming HARD-GATE：批准前不建）。
> **决策背景**：D13（2026-12-26）——用户选 **Driver A（完整终端产品）** + 批准
> **Phase 2 首增量 = 产品级渲染面 crate**（Windows 真实窗口渲染活 shell + 真实
> 协议层接入）。G1 spike split verdict + 窄 spike GO（可行性已证）为前提。
> **位置**：`docs/plans/2026-12-26-phase2-render-surface-design.md`（项目计划约定）。

---

## 1. 意图与为什么

- **产品方向（D13 pivot）**：Tessera 从「用户既有终端背后的协议/上下文/编排层」
  转向「有自有 UI 的完整终端产品」。这是 v1 定位（§1.2:79「渲染/UI 非主战场、
  用户保留自己终端」）的**有意反转**——用户已知情选择（G1 评估 §4/§5 定位论据
  未被 spike 推翻，用户以 D13 行使决策权）。
- **多季度旅程的第一增量**：完整终端 = 渲染面 + 窗口/标签·分屏/配置/剪贴板/搜索 +
  硬化（split verdict：Ghostty 级 = 多季度）。**Phase 2 首增量只做地基**，不追完整。
- **可行性前提（已证）**：窄 spike GO——RenderState 绑定 + 渲染 + 性能（release
  0.504ms/帧 1984fps，30fps 目标 66× 余量）+ 共存 smoke（mock）。首增量把验证代码
  提升为**产品级** + **真实协议层接入**（非 mock）。

## 2. 目标（首增量）

1. **产品 crate**（非实验）：渲染面提升为正式 `crates/` member，产品级代码质量
   （R7 三层测试、诚实错误、silent-exec=0）。
2. **Windows 真实窗口渲染活 shell**：PTY 字节流 → libghostty-vt → RenderState →
   真实窗口显示（字符 + 颜色 + 光标）。
3. **真实协议层接入**（非 mock）：消费 `EventBus` 的 `SessionEvent::Output`；
   输入经 `send_input`；pane 生命周期经 `SessionEvent::PaneDestroyed`。
4. **后续增量的地基**：架构为标签·分屏/配置/剪贴板/搜索留扩展位（不预建）。

## 3. 非目标 / 反目标（首增量明确不做）

- **非目标**：标签·分屏/多 pane UI · 配置系统 · 剪贴板 · 搜索 · Linux/WSL 窗口 ·
  GPU 渲染 · 完整 grapheme/shaping/fallback 字体 · tabs。
- **反目标**（做了即失败）：
  - **不追 Ghostty-parity**（多季度生产硬化——首增量不是）。
  - **不替代协议层**（渲染面与 ACP/Context Engine **共存**，是平级 EventBus 消费者）。
  - **不静默失败**（silent-exec=0：错误诚实呈现，不吞）。
  - **不绕过审计不变量**（agent 输入仍经 Mediated Host Bridge；见 §8 输入策略）。

## 4. 约束（继承，load-bearing）

- **许可**：MIT；新依赖 MIT/ISC/Apache/BSD + exact-pin（R13）。
- **工具链**：Rust edition 2024，MSRV 1.88（本地 cargo/rustc 1.100.1）。
- **测试**：R7 三层（单元/集成/e2e）。
- **平台门**：双平台（Windows native + WSL）——首增量窗口是 Windows，但 **crate 须
  在 unix 编译**（libghostty-vt 有 Linux prebuilts；窗口代码 cfg-gate，unix 编译
  通过 = 满足门的最小形态；unix 窗口属后续增量）。
- **silent-exec=0**：诚实错误（继承项目纪律）。
- **libghostty-vt ABI pin 1.1.0**：frozen-layout 结构 + 版本门控 assert（升级不
  静默破坏 layout——窄 spike gap #8）。
- **Git 身份**：`ExitCode139 <zoraeve@gmail.com>`；实现者不推送（控制器核验后推）。
- **WSL 门**：`/root/repro` ext4 clone（沿用 Phase 1 流程）。

## 5. 现状 / 集成点（侦察结果——设计依据）

- **`EventBus`**（`crates/session/src/bus.rs`）：包装 `tokio::sync::broadcast<SessionEvent>`；
  `new(capacity)` / `subscribe() -> Receiver` / `publish(evt)`；扇出给所有订阅者
  （MCP server、Context Engine）；fire-and-forget（晚订阅无历史）；可克隆。
  → **渲染面 = 又一个 EventBus 消费者**（与 Context Engine 平级）。
- **`PtyBackend`**（`crates/session/src/pty.rs`，254 LOC）：`spawn(shell, args, bus)`
  创建 pane；输出字节经 `SessionEvent::Output { pane, bytes }` 发布到 bus；
  `send_input(pane, text)` 注入；shell 退出 → `PaneDestroyed`。Windows/ConPTY 有
  DSR 应答（`ESC[6n` → `ESC[1;1R`）。**`master` 句柄现是 dead_code（resize 属后续）**。
- **`SessionBackend` trait**：`list_panes()` / `send_input(pane, text)`（手动 boxed
  future，R9 对象安全；`Send` supertrait，不要求 `Sync`）。
- **`SessionEvent`**：`CommandBlock` / `Output { pane, bytes }` / `PaneDestroyed` /
  `ContextWarning`。
- **窄 spike**（`experiments/narrow-spike-render/`，untracked）：证明 RenderState
  绑定 + 软件渲染（winit+softbuffer+ab_glyph）+ 共存 smoke（mock）+ 性能。
  → 首增量 = 把这套提升为产品 crate + 真实 EventBus 接入。

## 6. 方案（数据流 + 架构）

```
shell ──PTY──> PtyBackend ──SessionEvent::Output──> EventBus (tokio broadcast)
                                                          │
                                          ┌───────────────┴───────────────┐
                                          ▼                               ▼
                                   Context Engine                  渲染面 (新 crate)
                                  (上下文摄入,既有)               subscribe → vt_write
                                                                        │
                                                                        ▼
                                                            libghostty-vt (RenderState)
                                                                        │
                                                                        ▼
                                                            framebuffer (软件光栅化)
                                                                        │
                                                                        ▼
                                                            winit + softbuffer → 窗口
   输入:  窗口键盘 ──send_input(pane, text)──> PtyBackend writer ──PTY──> shell
```

- **字节流**：渲染面 `EventBus::subscribe()` → 收 `SessionEvent::Output { pane, bytes }`
  → `ghostty_terminal_write`（feed libghostty-vt）→ 每帧 `render_state_update` →
  提取 cells → 光栅化 → framebuffer → softbuffer present。
- **渲染线程模型**：渲染面独占一个 RenderState（窄 spike 已证 update-under-lock +
  extract/draw-outside 的锁纪律）；EventBus 接收在异步任务，渲染在专用线程（或
  winit 事件循环驱动）。
- **输入**：窗口键盘事件 → 翻译为终端字节序列 → `send_input(pane, text)`。
- **pane 生命周期**：`PaneDestroyed` → 渲染面移除对应视图（首增量单 pane）。
- **共存**：渲染面与 Context Engine 是平级 EventBus 消费者，互不干扰（窄 spike
  共存 smoke 已证 mock 形态；首增量证真实形态）。

## 7. 已决的「怎么建」（用户）

- **平台**：Windows 真实窗口（首增量）。
- **核心**：渲染活 shell（PTY → libghostty-vt → RenderState → 窗口）。
- **接入**：真实协议层（EventBus/PtyBackend，非 mock）。

## 8. 我的判断（builder/design 决策——标注供用户批准时否决）

1. **窗口栈 = winit + softbuffer + ab_glyph（软件渲染）**：窄 spike 已证（1984fps
   80×24，66× 余量）。**GPU（wgpu）推迟**——软件渲染对首增量足够，GPU 属后续
   （大终端/高刷时再评估）。否决理由候选：若预期大终端高刷，直接上 wgpu。
2. **crate 名 = `crates/render`**（或 `terminal-ui`——builder 定）；新 workspace
   member；依赖 session（EventBus/SessionBackend）+ libghostty-vt FFI。
3. **FFI = 手写**（扩展窄 spike 模式；不用社区 `ghostty-vt` crate——RenderState
   覆盖未审计）；frozen-layout + 版本门控 assert（ABI pin 1.1.0）。
4. **字体 = 系统 Consolas 先行**（`C:\Windows\Fonts\consola.ttf`）；bundle 字体
   推迟（可移植性属后续）。否决理由候选：若要可移植/无系统字体依赖，bundle。
5. **resize 推迟**（固定 80×24，首增量）：PtyBackend `master` 现 dead_code，resize
   需扩展 PtyBackend（新增 resize 方法）——属后续增量。首增量窗口 resize → 仅
   重绘（终端尺寸不变）或固定窗口尺寸。否决理由候选：若 resize 是首增量必需，
   则需扩 PtyBackend（增工作量）。
6. **grapheme/宽字符/fallback = 推迟**（首增量 Latin/ASCII，单 codepoint/cell，
   block 光标）：窄 spike 已证此深度可行；完整 grapheme/shaping/fallback 属后续
   增量（功能完整性，非架构风险）。否决理由候选：若 CJK/emoji 是首增量必需，
   则范围大增。
7. **app 形态 = 新二进制**（如 `tess-ui` 或 `crates/render` 带 bin）：渲染面是
   新前端，与既有 tessd（daemon/MCP）**并存**（不替代）。新二进制 wiring
   PtyBackend + EventBus + 渲染面。否决理由候选：若要集成进既有 tessd，则改其
   入口（增耦合）。
8. **输入审计策略 = 本地用户键入直接 `send_input`；agent 输入仍经 Mediated Host
   Bridge**（既有不变量）：渲染面是用户自有终端，本地键入 = 用户操作（终端归
   用户）；agent 中介输入仍走 bridge 审批 + 审计（不变量「agent 永不直接持有
   PTY 句柄」保持）。否决理由候选：若「一切输入」（含本地键入）都须过 bridge
   审计，则渲染面输入路径要接 bridge（增工作量 + 策略确认）。
9. **unix 编译 = crate 在 unix 编译通过（窗口代码 cfg-gate Windows）**：满足双平台
   门的最小形态；unix 窗口属后续。libghostty-vt 有 Linux prebuilts，FFI 跨平台
   编译可行。

## 9. 开放问题（「theirs」——仅用户能定、且改变所建之物）

> 以下若用户无偏好，则按 §8 我的判断走（批准即采纳）。

1. **首增量完成标准（scope 边界）**：§8.5/8.6 把 resize + grapheme/宽字符/fallback
   推迟到后续——**接受这个「Latin 活 shell + block 光标 + 键盘输入」的首增量边界
   吗？** 还是首增量必须含某些（如 CJK 宽字符 / resize）？（这直接决定工作量。）
2. **输入审计策略**（§8.8）：本地用户键入**直接** `send_input`（终端归用户），
   还是**一切输入都过 Mediated Host Bridge** 审计？（安全不变量的解释——影响输入
   路径 + 工作量。）

## 10. 留给 builder 的

- 确切 crate 名/模块结构（ffi / render / window / input / app）。
- FFI 模块设计（绑定集 + frozen-layout assert + 版本门控）。
- 帧循环/线程模型细节（EventBus 异步接收 ↔ 渲染线程同步；锁纪律沿用窄 spike）。
- 错误处理 + R7 三层测试设计。
- 字体加载细节（系统字体路径解析 + fallback 占位）。
- 二进制 wiring（PtyBackend spawn + EventBus + 渲染面 + 输入）。

## 11. 首增量成功标准（可验证）

1. `cargo build`（Windows + WSL/unix 双平台编译通过）。
2. `cargo test`（R7 三层：FFI 单元 + 集成 + e2e）绿。
3. **e2e（程序化自验证，沿用窄 spike 纪律）**：spawn 活 shell → EventBus 字节流 →
   渲染面 → framebuffer 断言（cell 文本/颜色/光标正确）+ 真实窗口呈现 N 帧 0 错误。
4. **真实协议层接入证**：渲染面消费真实 PtyBackend（非 mock）；输入经 send_input
   回 shell（e2e 键入回显断言）。
5. **性能**：活 shell 交互输出 ≥30fps（release，实测）。
6. **共存证**：渲染面 + Context Engine 同时消费 EventBus，无冲突（真实形态，非 mock）。
7. 产品树纪律：`crates/` 新增 render crate 是**唯一**产品改动；silent-exec=0；
   双平台门绿。

---

## 12. Builder-check 决议（2026-12-26，已合并——supersedes §8/§9 开放项）

fresh subagent 评估本设计的可规划性，提出 4 个 load-bearing 问题；controller
决议（标注供用户否决）+ 用户裁决 2 项。**§8.5/8.6/8.7/8.8 与 §9 以下列决议为准**：

### 12.1 输入编码器（解 builder Q2；§6 输入路径细化）
- **用 libghostty-vt 自带 key encoder**（`key/encoder.h` + `key/event.h`），
  **不手搓翻译**。API（2026-12-26 核对 header 修正——`GhosttyKeyEvent` 是**不透明
  handle**，非 by-value struct）：
  - `ghostty_key_encoder_new(allocator, *encoder)` / `ghostty_key_encoder_free(encoder)`
  - `ghostty_key_encoder_set_from_terminal(encoder, terminal)`——把 encoder 同步到
    terminal 当前 modes（cursor key app / keypad / backarrow / kitty flags）
  - `ghostty_key_event_new(allocator, *event)` / `ghostty_key_event_free(event)`
  - `ghostty_key_event_set_action(event, GhosttyKeyAction)`——PRESS=1/RELEASE=0/REPEAT=2
  - `ghostty_key_event_set_key(event, GhosttyKey)`——物理键 enum（`GHOSTTY_KEY_*`，
    W3C code-based，layout-independent）
  - `ghostty_key_event_set_mods(event, GhosttyMods)`——bitmask（SHIFT=1<<0/CTRL=1<<1/
    ALT=1<<2/SUPER=1<<3/...）
  - `ghostty_key_event_set_utf8(event, GhosttyString)`——layout 相关文本（可打印键）
  - `ghostty_key_encoder_encode(encoder, event, buf, buf_len, *out_written)` →
    `GhosttyResult`（OUT_OF_SPACE 时 out_written = 所需容量；先 NULL/0 查询再分配）
- **路径**：winit `KeyEvent` → 映射到 `(GhosttyKey, GhosttyMods, Option<text>)` →
  `key_event_new/set_action/set_key/set_mods/set_utf8` → `key_encoder_encode` →
  bytes → `send_input`。**不用** WIN32_INPUT 模式（那是 raw Windows 消息路径 +
  `GhosttyKeyEventWin32` 元数据；winit 应用走标准 key/event 路径，`win32_input=false`）。
- **`send_input` 字节→str 约束**：`SessionBackend::send_input(pane, text: &str)` 收
  `&str`（非 raw bytes）。首增量键集编码产物全为 ASCII/UTF-8（可打印 Latin + 控制序列
  0x03 等皆合法 UTF-8），故 `String::from_utf8(encoded)` 可行；`from_utf8` 错误诚实
  呈现（守 silent-exec=0）。非 UTF-8 raw 字节不在首增量范围。
- **键集**（§8 边界内的「可演示活 shell」最小集）：可打印 + Enter/Backspace/Tab +
  **Ctrl-C/Ctrl-D/Ctrl-Z** + **方向键** + Home/End/PgUp/PgDn + Delete + 基础修饰。
- **builder 任务**：按 §12.1 修正后的 API——`GhosttyKey` enum（`GHOSTTY_KEY_*`，W3C
  code-based）+ `GhosttyMods` bitmask（`GHOSTTY_MODS_*`）经 `ghostty_key_event_set_key/
  set_mods` 传入（无不透明 struct layout 问题——event 是 opaque handle，key/mods 是
  enum/bitmask）；建 winit→`(GhosttyKey, GhosttyMods, text)` 映射表（潜在 gap：个别键
  映射不到 → 诚实降级，不静默）。

### 12.2 lag/无重同步策略（解 builder Q3；守 silent-exec=0）
- **大 bus 容量 + 快 drain**（渲染面订阅后快速消费，减少 Lagged 概率）。
- **`Lagged` 时诚实呈现**（错误路径——状态窗格/日志明示「渲染状态可能滞后」，
  **非静默**；守 silent-exec=0）。
- **完整 resync 恢复推迟后续增量**（文档化局限：首增量不保证滞后后恢复一致；
  完整恢复需 session crate 支持，属后续）。

### 12.3 二进制供给 + unix 门（解 builder Q4）
- **build.rs 拉取 pin 1.1.0 prebuilt + SHA256 校验**（spike/S1 先例；避免 repo 内
  binary blob——repo 纪律）。Windows 链 prebuilt DLL（已证）；Linux 链 prebuilt .so。
- **首增量 FFI 链接**：Windows prebuilt（已证可行）。**unix 侧 FFI cfg-gate**
  （§4「最小门形态」——crate 在 unix 编译通过，FFI 绑定 Windows-only 链接；unix
  链接属后续增量）。**诚实标注**：首增量双平台门 = Windows 链接运行 + unix 编译
  通过（非 unix 链接运行）。

### 12.4 共存拓扑（解 builder Q1）
- **render crate 保持干净**（仅依赖 session，不依赖 tessd/context）。
- **共存判据由集成测试证**：render + 真实 Context Engine 消费者（ScrollbackStore/
  context）共享 EventBus，dev-dep 不入产品图。
- **二进制 = 演示载体**（wires PtyBackend + EventBus + render），不嵌入 context 消费者。

### 12.5 用户裁决（§9 开放问题，2026-12-26）
- **§9.1 scope 边界**：用户选 **「接受 §8 默认边界」**——首增量 = Latin/ASCII 活
  shell + block 光标 + 可演示键集（§12.1）+ 固定 80×24。推迟 resize / CJK 宽字符 /
  grapheme shaping / fallback 字体 / GPU / Linux 窗口 / tabs·分屏。
- **§9.2 输入审计策略**：用户选 **「本地键入直接」**——本地用户键入直接
  `send_input`（终端归用户）；**agent 中介输入仍经 Mediated Host Bridge** 审批 +
  审计（不变量「agent 永不直接持有 PTY 句柄」保持）。

---

**下一步（批准时）**：用户批 → writing-plans（把本文档 + §12 决议翻译成 bite-sized
实现计划）→ SDD 管道（实现者子代理 + 独立审查 + 控制器核验/推送）。