# Phase 2 退出报告——§11 成功标准逐项实测（Task 10）

> 日期：2026-12-26 · 分支：`phase2-render-surface`（未推送；HEAD = 本任务提交，控制器核验后推送）
> 退出标准来源：设计文档 §11（`docs/plans/2026-12-26-phase2-render-surface-design.md:165-177`）首增量成功标准 7 条。
> 先例：`docs/plans/phase1-exit-report.md`（格式与诚实退出立场）。
> 本任务（T10）交付：`crates/render/tests/e2e.rs`（4 测试）+ `crates/render/tests/coexistence.rs`（1 测试）+ 本报告。**无产品源改动**（tests + docs only；发现产品 bug → 诚实报告，控制器裁决——本任务未触发）。
> 实现细节与全部 gate 原始输出：SDD `.superpowers/sdd/2026-12-26-phase2-render-surface/task-10-report.md`。

## 摘要

| # | 标准（§11:167-176） | 达标线 | 实测 | 判定 |
|---|---|---|---|---|
| 1 | 双平台编译 | Windows + unix `cargo build`/`check` 绿 | Windows `cargo build -p render` **exit 0**；unix `cargo check -p render --target x86_64-unknown-linux-gnu` **exit 0**（首增量 unix 门 = 编译，§12.3） | **PASS** |
| 2 | R7 三层测试绿 | 单元 / 集成 / e2e 全绿 | **31 测试全绿**：单元 22（lib）+ 集成 5（app_integration 4 + coexistence 1）+ e2e 4；debug + release 双配置绿 | **PASS** |
| 3 | e2e 程序化自验证 | 活 shell → EventBus → 渲染面 → framebuffer 断言（cell 文本/颜色/光标）+ 真实窗口呈现 N 帧 0 错误 | 确定性已知布局流：逐行 cell 文本 + 光标 (2,5) + 颜色通道主导 ✓；真实 shell 回显经真实 bus 现于 framebuffer ✓（6/6 run 稳定）；tess-ui 子进程 5s 存活 + stderr 空 ✓。**像素级目视 = 控制器职责 #2（pending）** | **PASS**（像素级待控制器目视） |
| 4 | 真实协议层接入证 | 真实 PtyBackend（非 mock）+ send_input 回显断言 | 真实 `PtyBackend::spawn`（ConPTY，DSR 应答解锁输入）；`send_input` 注入 → cmd 执行 → 输出 marker 现于 FrameSnapshot，**6/6 run 全过——无需 brief 授权的诚实降级** | **PASS** |
| 5 | 性能 ≥30fps | release 实测 | release mean **1.233 / 0.850 ms**（2 run；~811 / ~1176 fps）；p95 **2.255 / 1.312 ms**；max 3.378 ms——预算 33.3ms，余量 **~27–39×**（mean）；p95 亦在预算内（spike 更严的 p95≤33.3ms 口径同过）。**合成最坏情形流，T10-b 口径**（非 live-shell fps——perf_stream 每帧满输入全量重绘） | **PASS** |
| 6 | 共存证 | 渲染面 + Context Engine 同时消费 EventBus，真实形态非 mock | 真实 bus + 渲染消费者（`spawn_bus_consumer`，T7 产品路径）+ context **真实解析器**（`Osc133Parser`）并发：两侧全事件处理 + framebuffer/RawMark 断言 + bus 关闭后干净退出（无 panic/挂起）。**局限：context 无 bus-sink API → 忠实形态 = 真解析器消费真 bus 流**（§6 诚实限定） | **PASS**（带文档化局限） |
| 7 | 产品树纪律 | render crate 唯一产品改动 + silent-exec=0 + 双平台门绿 | `git diff a8d027b..HEAD`：**22 文件** = `crates/render/**`（Cargo.toml/build.rs/src×12/tests×3）+ root `Cargo.toml`（**仅 members 一行 + 注释**）+ `Cargo.lock`（render 依赖闭包）+ docs/plans×3；session/context/protocol/tessd **零改动**；silent-exec=0 保持（产品源零改动）；双平台门绿 | **PASS** |

**Phase 2 退出标准：七条全部达标。** 两处诚实限定：③ 的像素级确认 = 控制器目视（完成后职责 #2，程序证据已备）；⑥ 的 context 消费形态受「无 bus-sink API」结构限制（真解析器 + 真 bus + 合成字节内容，详见 §6）。已知缺口与推迟项集中于「诚实缺口」节——其中 **ConPTY PaneDestroyed gap** 为最重要的后续项（session 层 follow-up，需用户裁决）。

---

## 1. 双平台编译（§11.1）

**方法**：Windows（native，MSVC）+ unix（cross-target check；首增量 unix 门 = **编译**而非链接/运行——Linux prebuilt 链接 + 运行属后续增量，设计 §12.3，brief Global Constraints 诚实标注）。

**实测**：

| 平台 | 命令 | 结果 |
|---|---|---|
| Windows | `cargo build -p render` | **exit 0**（lib + bin tess-ui + DLL provisioning） |
| Windows | `cargo test -p render`（debug）/ `--release --test e2e` | 全绿（§2/§5） |
| unix | `cargo check -p render --target x86_64-unknown-linux-gnu` | **exit 0**（`Finished`；3 个 unused-dependency warning = session/softbuffer/winit 在 unix 侧未使用——均经 `#[cfg(windows)]` 模块接线，cfg-gate 的自然结果，已知/预期） |

**诚实限定**：unix 门仅证跨平台模块（ffi 常量/类型、error、snapshot、render、font）编译通过；`terminal`/`extract`/`input`/`app`/`window`/bin 真实路径 `#[cfg(windows)]`（extern FFI / winit），unix 不链接。lib.rs 的 `#![cfg_attr(not(windows), allow(dead_code))]` 为 load-bearing（unix 侧跨平台模块未被使用）。

**复现**：`cargo build -p render`；`cargo check -p render --target x86_64-unknown-linux-gnu`。

## 2. R7 三层测试（§11.2）

**方法**：单元（lib 内 `#[cfg(test)]`）/ 集成（`tests/app_integration.rs` + `tests/coexistence.rs`）/ e2e（`tests/e2e.rs`，程序化自验证——断言非目视）。T10 新增第三层 5 测试（e2e 4 + 共存 1）。

**实测**（`cargo test -p render`，debug，Windows）：

```text
单元  render::*/ffi/terminal/render/font/input …   22 passed
集成  app_integration（bus→queue→surface / drain /  snapshot 复用 / handle_event 分支）  4 passed
集成  coexistence（render + context 双消费）        1 passed
e2e   已知布局 / 真实 shell 回显 / 性能 / 窗口 smoke  4 passed
合计 31 passed; 0 failed
```

release 配置：`cargo test -p render --release --test e2e` 4/4 绿（§5 数字）。flakiness：debug e2e **4 run**（首跑 + 3 重跑）与 release e2e **2 run** 全部 4/4（R38 重跑记录，见 task-10-report §gate）。

**flaky 说明（R38）**：无固定 sleep 同步——一律 poll-with-timeout（deadline + `yield_now`；smoke 测试的 100ms 轮询粒度用于尽早检测早退）。echo 测试 6/6 run 全过，**未触发 brief 授权的诚实降级**，回显断言保持硬门。

## 3. e2e 程序化自验证（§11.3）

**方法**（`tests/e2e.rs`，四测试拆分——R38 隔离更好，控制器 T10-a 裁决允许）：

1. **`e2e_live_shell_stream_renders_known_layout`**（确定性，无 shell 时序）：已知布局字节流（port 自窄 spike `streams::live_shell_stream`，测试本地副本——experiments/ 未跟踪不可依赖）→ `RenderSurface::feed` → `frame()` → 断言：row 0-5 cell 文本（row-concat `starts_with`，T7 同款）、光标 (2,5) 可见、软颜色（SGR 34 → 蓝通道主导 / SGR 32 → 绿通道主导——调色板无关的稳健断言；bold 不在 CellInfo 模型内，T4 提取粒度即文本/fg/bg）。OSC 133 标记由 libghostty-vt 消费（无可见输出）。
2. **`e2e_real_shell_input_echo`**（真实协议层，§4 共用）：见 §4。
3. **`e2e_perf_frames_under_30fps_budget`**：见 §5。
4. **`e2e_tess_ui_binary_smoke`**（真实窗口子进程）：`env!("CARGO_BIN_EXE_tess-ui")` 启动 → **5s 内存活 + stderr 空** → `taskkill /T /F`（杀进程树）。程序证据 = 窗口创建 + winit 事件循环 + ~60fps 帧定时器驱动渲染（drain→frame→draw→present）0 错误（错误路径会 eprintln + 非零退出，二者皆排除）。

**实测**：4/4 绿（debug 4 run + release 2 run）。smoke 测试 5s ≈ **~300 帧**（16ms 定时器推断值——二进制不打印帧计数，产品路径无 instrument，src 不改纪律）。

**诚实限定**：

- **像素级确认 = 控制器目视**（完成后职责 #2）：smoke 证 liveness + 干净 stderr，**不证像素内容**。
- smoke 需交互式桌面会话（winit create_window 需 display）；headless 环境下 create_window 失败 → 二进制诚实报错退出 → 测试以 stderr 内容 panic（诚实失败，非静默）。本机（桌面会话）实测通过。
- 确定性测试的「活 shell」语义由测试 2 补足（真实 shell 经真实 bus 的输出现于 framebuffer）；测试 1 是其确定性孪生（已知布局硬断言）。

**复现**：`cargo test -p render --test e2e`。

## 4. 真实协议层接入证（§11.4）

**方法**：`e2e_real_shell_input_echo`——真实 `PtyBackend::spawn`（**非 mock**；ConPTY 80×24；pty.rs 的 DSR 应答解锁输入注入）交互 `cmd.exe`（COMSPEC，空 args = 交互 shell，保持存活供 send_input）→ 真实 `EventBus` → `spawn_bus_consumer` → `ByteQueue` → `RenderSurface`。`send_input(&pane, "echo E2E_T10_MARKER\r")` 注入 → poll-with-timeout（15s deadline + `yield_now`，R38）每迭代 drain→frame→扫描行。

**断言强化（记录在案）**：用独特 marker 而非裸 "hello"——cmd 会**回显输入行**（"echo hello" 含 "hello"，裸 contains 断言在命令未执行时也假阳性）；marker 输出行 trim 后**全等于** marker，回显行含 "echo " 前缀不满足——**只有命令真正执行才通过**。全链路实证：bytes → PTY → cmd 执行 → 输出 bytes → bus → queue → surface → framebuffer。KeyEncoder 编码路径同测试实证（T9 逐键链的 encode 段）：printable "h" → `"h"`（带布局文本，T2-a）、Enter → 规范 `"\r"`（无文本，T6），`encoded_to_string` 验证 UTF-8。

**实测**：**6/6 run 全过**（debug 4 + release 2；cmd 启动 + 执行 + 回显通常 < 1s，15s deadline 余量充足）。**无需 brief 授权的诚实降级**——回显断言为硬门保留。

**诚实限定**：

- **ConPTY 已知局限**（T10-h）：Windows 下 PTY 子进程退出时 reader 线程永不见 EOF → `PaneDestroyed` 永不发布（见「诚实缺口」#3）。本测试**不依赖** PaneDestroyed/pane 移除；交互 cmd.exe 测试结束时随 PtyBackend drop → ConPTY 拆除而终结（短命 shell 场景留阻塞 reader 线程至进程退出——无害，注记于测试文档）。
- 窗口内真实键盘路径（winit `KeyboardInput` → `from_winit` → 逐键 encode → send_input）由 T9 报告 + 控制器目视覆盖；本测试证的是同一链路的 send_input 段 + encode 段在 e2e 上下文的正确性。

**复现**：`cargo test -p render --test e2e e2e_real_shell_input_echo`。

## 5. 性能 ≥30fps（§11.5，release 实测）

**方法**（`e2e_perf_frames_under_30fps_budget`）：`perf_stream`（测试本地副本，port 自 spike——LCG 确定性混合文本 + SGR 色段）切 2KB 块逐块入队 → 每块一帧 `drain + render_offscreen`（frame + draw_frame）= 产品每帧路径。spike 同款纪律：5 帧 warmup（glyph cache 冷→暖）+ 最坏情形（每帧都有 pending 输入 → 全量重绘）。200 帧 × 2KB = 400KB 流，80×24（fb 800×528 px，cell 10×22，Consolas 18px——main.rs 同款几何）。

**实测**（release，`--nocapture` harvest；预算 = 30fps → mean < 33.3ms）：

| run | mean | p50 | p95 | max | ~fps（mean） | 判定 |
|---|---|---|---|---|---|---|
| 1 | **1.233 ms** | 1.039 | 2.255 | 3.252 | ~811 | **PASS**（余量 ~27×） |
| 2 | **0.850 ms** | 0.804 | 1.312 | 3.378 | ~1176 | **PASS**（余量 ~39×） |

p95 两 run 均在预算内——spike 更严的 `p95 ≤ 33.3ms` 口径（spike Phase D check "streaming-p95-le-33ms"）**同过**。debug 构建：诚实测量 eprintln，**不**硬断言（debug 软件光栅可能超预算；门禁口径 = release，`cfg!(debug_assertions)` 门）。

**诚实限定**：测量段 = queue-push（测试线程直写）+ drain + frame + draw——**bus hop 与 softbuffer present 未计入**（bus 消费路径由 app_integration 证明；present 路径由 T8 窗口测试 + 子进程 smoke 证明；present = ~1.7MB memcpy + BitBlt，首增量可忽略，T9-k 注释同判断）。负载 flake 处置（R38）：未触发——两 run 均大幅过线；若触发则重跑 + 诚实记录，不弱化界值。

**复现**：`cargo test -p render --release --test e2e -- --nocapture`。

## 6. 共存证（§11.6）

**方法**（`tests/coexistence.rs`）：真实 `session::bus::EventBus`（容量 256）+ **两个真实消费者并发**：

- **渲染面**：`spawn_bus_consumer`（T7 真实产品路径——内部同步 subscribe、Output bytes push 进 queue、不碰 Terminal）→ drain → feed → frame 断言（row 0 "$ echo hi" / row 1 "hi" / 光标 (0,2)）。
- **context 面**：第二个真实 `bus.subscribe()` 任务，把 `SessionEvent::Output` bytes 喂 **`context::osc133::Osc133Parser`**（context 真实产品代码）→ RawMark 收集 → 断言精确序列（6 标记：PromptStart / Text / CommandStart / Text / OutputEnd / ExitCode(Some(0))——仓库标记契约 osc133.rs:8-13）。

源事件 = 合成 OSC 133 流，切**两个** bus 事件发布（exercises 解析器跨 bus 边界的 chunk 安全性）。发布在两订阅生效之后（无丢失）。bus 关闭（drop 全部 sender）后 join 两任务（5s 超时）：无 panic、无挂起 = 无冲突证据。

**实测**：1/1 绿（debug 2 run：首跑 + 文档修订后复跑）。

**诚实限定（结构限制，记录在案）**：

1. **context crate 无 bus-sink API**（核验：`context/src` 无 EventBus/subscribe 集成；其真实处理面 = `Osc133Parser::feed` + `RawMark`）。故可用的忠实共存形态 = **context 的真实解析器代码消费真实 bus 流**（优于 mock 消费者）；产品级 sink 接线（tessd 侧把 Output 喂 context 管线）首增量不存在——本测试证「同一 bus 流可同时被两面消费」，**不证产品接线**（那属后续任务）。
2. **源事件合成**：无 shell-integration 的真实 shell 不发 OSC 133（cmd.exe 不发；Phase 2 渲染面也不发）。bus / 渲染消费者 / context 解析器皆真；**仅字节内容**为合成。
3. 「无冲突」判据 = 并发运行 + 全事件处理 + 干净退出；无事件丢失（broadcast 每订阅者收全部；容量 256 vs 2 事件——无 Lagged 可能；lagged 诚实路径由 T7 集成测试直接构造 `RecvError::Lagged` 证明）。

**复现**：`cargo test -p render --test coexistence`。

## 7. 产品树纪律（§11.7）

**attestation**（`git diff --stat a8d027b..HEAD`，a8d027b = 与 main 的 merge-base）：

```text
 Cargo.lock                                             | 1458 + 12-  ← render 依赖闭包（winit/softbuffer/ab_glyph + 传递）；全部 12 行 deletion 即此文件（lock 行替换），非源码改动
 Cargo.toml                                            |    2 +  ← 仅 members 一行 + 注释（diff 逐行核验）
 crates/render/Cargo.toml                              |   30 +
 crates/render/build.rs                                |  233 +
 crates/render/src/*.rs（12 文件）                     | 2906 +
 crates/render/tests/app_integration.rs                |  152 +  （T7）
 crates/render/tests/e2e.rs                            |  447 +  （T10 新增）
 crates/render/tests/coexistence.rs                    |  163 +  （T10 新增）
 docs/plans/2026-12-26-phase2-render-surface-design.md |  249 +
 docs/plans/2026-12-26-phase2-render-surface-plan.md   |  763 +
 docs/plans/2026-12-26-phase2-exit-report.md           |  215 +  （本文件）
 22 files changed, 6618 insertions(+), 12 deletions(-)——session/context/protocol/tessd/acp 源码零改动；dev-dep context「不入产品图」（render/Cargo.toml:24-26 注释）。
```

- **silent-exec=0**：产品路径零 `unwrap`/`expect`/静默吞错（T10 无产品源改动——测试文件内 `unwrap` 属测试断言惯例，与 T5-T9 测试一致；FFI 错误经 `RenderError` 诚实传播的产品路径不变）。
- **双平台门**：绿（§1）。
- **新依赖纪律**：winit 0.30.13 / softbuffer 0.4.8 / ab_glyph 0.2.33 exact-pin（R13），许可证 Apache-2.0 / MIT OR Apache-2.0 / Apache-2.0（manifest 核验，Cargo.toml 注释记录；计划简报的 MIT 标注不准已修正于 28e3459）。
- **Git 身份**：`ExitCode139 <zoraeve@gmail.com>`；实现者不推送（控制器核验后推）。

---

## 诚实缺口（推迟项 + 已知局限）

### 1. §12.5 用户裁决推迟项（首增量边界）

**resize**（窗口尺寸变化仅重绘，terminal 固定 80×24）/ **CJK 宽字符** / **grapheme shaping** / **fallback 字体**（固定 Consolas）/ **GPU**（软件光栅化）/ **Linux 窗口**（unix 仅编译门）/ **tabs**（多 pane UI）。均为设计 §12.5 明文推迟，非缺陷。

### 2. T8 DPI 1:1（U8-4，parked → 后续增量）

窗口内尺寸 = fb 物理像素 1:1，未应用 winit scale factor——高 DPI 屏窗口视觉偏小但**像素精确**（softbuffer win32 后端核验：present BitBlt at buffer dimensions；窗口级 scale factor 单独用会产生 top-left 内容 + 未定义边距，非缩放呈现）。真修 = **Renderer 级 cell geometry scaling**（render.rs:216-233 构造期钉死 fb，`window::run` 持 pre-built renderer 做不到）→ 推迟增量成立（T8 审查独立验证）。控制器/T9/T10 目视核验时小窗症状应与此已知成因一致。

### 3. ConPTY PaneDestroyed gap（重要——session 层 follow-up，需用户裁决）

**现象**（控制器复现 + T9 审查确认，机制核 pty.rs:151-206）：Windows 下 PTY 子进程退出时，ConPTY reader **永不**见到 EOF（`Ok(0)` 分支不可达）→ `PaneDestroyed` 永不发布 → pane 留注册表 → **shell 退出时窗口不自动关闭**（`destroyed` 信号路径已实现且有单元测试——`handle_event` 置位、`window::run` tick 渲染最后一帧后退出——但触发源在 ConPTY 下不存在）。连 render 侧 `list_panes` poll 也检测不到死亡（registry 不移除）。

**渲染面状态**：已就绪，零改动等待事件源（T9-f 的 destroyed 检查 + 最后帧渲染语义正确）。

**follow-up 建议**：session 层加 `child.wait()` waiter（子进程退出时发布 `PaneDestroyed` + 移除 pane）——**需用户裁决**（session crate 被产品树纪律冻结，T10 无权改）。无 render 侧 mitigation 存在或被遗漏（registry poll / writer probe / child-handle 三路全闭——T9 审查结论）。

### 4. U9-4：spawn 成功后 FFI init 失败无 kill-on-drop（与 #3 同一 follow-up）

`PtyBackend::spawn` 成功后若 `Renderer::new` / `RenderSurface::new` / `KeyEncoder::new` 失败，backend drop 但 Windows reader 线程经 `Arc<Inner>` 持 master（及 child）存活——无 kill-on-drop（pty.rs:127-145 审查范围无）。与 #3 同根（session 层冻结）→ fold 进同一 follow-up 讨论（child.wait() waiter + kill-on-drop 一并）。

### 5. 首增量 unix 门 = 编译-only

见 §1 诚实限定：unix 侧证跨平台模块编译，不证链接/运行（Linux prebuilt 链接 + 运行 = §12.3 后续增量）。

### 6. 性能/present/smoke 的测量边界

见 §5（bus hop + present 未计入测量段）与 §3（帧数为定时器推断值；像素级 = 控制器目视）。

### 7. fg/bg 颜色查询默认态非 SUCCESS 码（fix-wave2 revert 记录）

**现象**（独立审查者实测复现）：libghostty-vt 的 cell 颜色查询
（`ghostty_render_state_row_cells_get(CELLS_DATA_FG_COLOR)`）在**新建 terminal、
任何写入之前**返回非 SUCCESS 码（实测 **-3 = OUT_OF_SPACE**）；真实 cmd.exe
banner 即触发此路径。fix-wave 曾按 T4 Q2 把「非 SUCCESS 且非 NO_VALUE」严格
传播为 `RenderError`——产品路径（tess-ui 真实窗口）因此在渲染任何内容之前
`render_frame` 报错退出。确定性测试先写 SGR 色、未触及默认态，故保持绿——
**gate-green ≠ product-good** 的实例。

**处置**：严格传播 **revert**（fix-wave2）——fg/bg 映射回到 SUCCESS → Some、
其余（含 NO_VALUE 与默认态非 SUCCESS 码）→ None（帧默认色）。**取舍记录：
颜色保真度让位于存活**——未解析色的 cell 以帧默认色渲染。有意记录的诚实
降级（extract.rs 模块文档 + inline 注释载明），非静默吞错。N2 结果码命名
（IO_ERROR/LIMIT_EXCEEDED/REJECTED）保留——正交，无 sequencing 问题。

---

## Parked Minors（final fix-wave 清单）

完整裁决细节见 `.superpowers/sdd/2026-12-26-phase2-render-surface/progress.md`（各任务节「Minor 裁决」）。

| 任务 | Minor | 一行摘要 |
|---|---|---|
| T1 | M1-M6 | M1 DLL staging 仅 PROFILE（cross-target）；M2 相对 CARGO_TARGET_DIR 被忽略（已注释）；M3 PowerShell 单引号/-UseBasicParsing hardening；M4 缓存手删 → 不透明 linker error；M5 trailing newline；M6 unused_dependencies warning（Windows 侧 T9 已消；unix 侧 3 warning 为 cfg-gate 自然结果） |
| T2 | N1 | result codes 缺 3 个（IO_ERROR=-5/LIMIT_EXCEEDED=-6/REJECTED=-7）——module doc 列九但代码六常量，3-line fix |
| T3 | O1, O3 | O1 `render_error_displays_ffi_name` 在 cfg-gated terminal.rs（仅 Windows 跑，acceptable；可选移 error.rs）；O3 trailing newline |
| T4 | Q1-Q3 | Q1 module doc 称 storage reuse 但 `frame.rows.clear()` 每帧 drop RowInfo；Q2 cell fg/bg 把 every non-SUCCESS 映射 None（严格 silent-exec=0 应只 NO_VALUE→None、余 propagate）——**fix-wave2 裁决 revert propagate**：真实窗口实测默认态颜色查询返回 -3 → 窗口渲染前退出（诚实缺口 #7），维持 None 映射 + 诚实降级文档；Q3 clean 测试未断言 clean 前 dirty non-exhausted（可能 vacuous pass） |
| T5 | R1, R2, R4, R5 | R1 `get_rgb`/`idx` 无守卫 public accessor（加 # Panics doc/debug_assert）；R2 `Restore` 删 TESSERA_FONT 而非恢复 prior value；R4 trailing newline；R5 无 unit 测试走 cell loop（**T10 e2e perf 的 render_offscreen 已覆盖 cell loop**——gap 实质关闭，记录在案） |
| T6 | S2, S4 | S2 brief-verbatim 测试用字面 `action: 1`（cosmetic）；S4 trailing newline |
| T7 | U1-U3 | U1 trailing newline；U2 `drain` mid-loop error 丢弃余 chunk（theoretical only——vt_write 恒 Ok）；U3 测试名 over-claim（可选 rename `frame_reflects_latest_writes`） |
| T8 | U8-1, U8-2, U8-4 | U8-1 error path 不设 `closed`（straggler timer tick 可重跑 render_frame，良性；一行对称修复）；U8-2 `Event::LoopExiting => elwt.exit()` 冗余 no-op（spike 忠实 port）；U8-4 DPI 1:1（→ 后续增量，见诚实缺口 #2） |
| T9 | U9-1..U9-3 | U9-1 代码注释「shell 退出时窗口诚实结束」无 ConPTY caveat（见诚实缺口 #3——一行注记）；U9-2 unmapped 键 eprintln 每 press/repeat/release 触发（长按刷 stderr；once per key-down until release）；U9-3 逐键 sync 也跑 RELEASE 事件（negligible；可选 skip） |

另：**clippy `--tests` 范围新暴露的 pre-existing warning**（非 T10 文件，T10 未触碰，报告供 fix-wave 裁决）：`app_integration.rs:122-123`（doc list item without indentation ×2，T7 文件）+ `render.rs:376-377`（lib-test target：field assignment outside initializer，T5 测试模块）——此前 gate 口径为 `--lib --bins`，未覆盖 `--tests`；ffi.rs:47（derivable_impls）仍为唯一已知 lib warning。

---

## 复现命令汇总

```powershell
cargo test -p render                                        # 31 测试（debug，Windows）
cargo test -p render --release --test e2e -- --nocapture   # release e2e + perf mean/p95 harvest
cargo check -p render --target x86_64-unknown-linux-gnu    # unix 编译门（exit 0）
cargo clippy -p render --lib --bins --tests                # T10 新文件零警告（余 = pre-existing，见上）
cargo build -p render                                      # Windows build（exit 0）
```
