# Phase 2 首增量：产品级渲染面（Windows）实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development
> (recommended) or superpowers:executing-plans to implement this plan task-by-task.
> Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把已验证的窄 spike 渲染代码提升为正式 `crates/render`，在 Windows 真实窗口
渲染活 shell（PTY → libghostty-vt → RenderState → 软件光栅化 → 窗口），接入真实
EventBus/PtyBackend 协议层（非 mock），本地键入经 libghostty-vt key encoder 回 shell。

**Architecture:** 渲染面是与 Context Engine **平级的 EventBus 消费者**。字节流：
`shell ─PTY─> PtyBackend ─SessionEvent::Output─> EventBus ─subscribe─> [ByteQueue]
─drain─> terminal(vt_write) ─render_state_update─> Extractor(FrameSnapshot) ─Renderer─>
Framebuffer ─softbuffer─> 窗口`。输入：`winit KeyEvent ─key encoder─> bytes ─
String::from_utf8─> send_input ─PTY─> shell`。**线程边界 = Send 的 `ByteQueue`**
（`Arc<Mutex<Vec<Vec<u8>>>>`）：EventBus 消费任务（tokio 线程）把字节 push 入 queue；
winit 线程**独占** `Terminal`/`RenderSurface`（含非 Send 的 `*mut c_void` 句柄，**不**跨
线程，故**不用** `Arc<Mutex<RenderSurface>>`），每帧 drain queue → feed → 渲染。winit 事件
循环必须在主线程（Windows 约束）。

**Tech Stack:** Rust edition 2024 / MSRV 1.88（本地 1.100.1）；winit `=0.30.13`（MIT）+
softbuffer `=0.4.8`（MIT OR Apache-2.0）+ ab_glyph `=0.2.33`（MIT OR Apache-2.0），全部
R13 exact-pin；libghostty-vt **1.1.0** prebuilt（MIT，external artifact）；session crate
（EventBus/PtyBackend/SessionBackend）。

**Spec:** `docs/plans/2026-12-26-phase2-render-surface-design.md`（§12 决议为准；本计划
从 spec 论证，executor 须同时读 spec + 本计划 + 窄 spike 参考代码）。

**参考代码（untracked，port 源）：** `experiments/narrow-spike-render/src/{ffi,extract,
render,streams}.rs` + `build.rs`。这些已 58/58 PASS（release 0.504ms/帧）。产品 crate
= port + 提升（provisioning / 输入 / EventBus / 真实二进制 / e2e）+ 产品级错误处理。

---

## Global Constraints

- **许可**：MIT；新依赖 MIT/ISC/Apache/BSD + **exact-pin**（R13）。winit/softbuffer/ab_glyph
  见上；**禁止**引入未列出的新 crate（provisioning 用系统工具，见 T1；错误处理用自建 enum）。
- **工具链**：Rust edition 2024，MSRV 1.88（workspace `[workspace.package]` 继承）。
- **测试**：R7 三层（单元 / 集成 / e2e）。e2e 程序化自验证（断言，非目视）。
- **silent-exec=0**：产品路径**禁止** `unwrap`/`expect`/静默 `let _ =` 吞错；FFI 错误经
  `RenderError` 诚实传播；lagged/字体缺失/编码失败均诚实呈现。
- **libghostty-vt ABI pin 1.1.0**：frozen-layout 结构 + `size_of` assert + 版本门控
  （`ghostty_version()` == "1.1.0"，不符则诚实报错，不静默）。
- **平台门**：Windows native（链接 + 运行）+ WSL/unix（**首增量仅编译**，FFI cfg-gate；
  见 T1 + Review Focus）。双平台 `cargo build`/`check` 绿。
- **平台 cfg-gate 范围（首增量，load-bearing——unix 门依赖它）**：
  - **跨平台编译**（无 extern 调用）：`ffi.rs` 的常量/类型/`result_name`（`extern "C"` 块
    本身 `#[cfg(windows)]`）、`error.rs`、`snapshot.rs`、`render.rs`（GlyphCache/Framebuffer/
    Renderer——纯 Rust + ab_glyph，只用 ffi 的跨平台类型/常量）、`font.rs`。
  - **`#[cfg(windows)]`**（调用 extern FFI 或 winit）：`terminal.rs`、`extract.rs`、
    `input.rs`、`app.rs`、`window.rs`、`main.rs`（bin）。
  - unix 侧跨平台模块编译通过但**未被使用**（terminal 缺失）→ 加
    `#![cfg_attr(not(windows), allow(dead_code))]` 于 lib.rs，避免 dead_code 警告刷屏。
  - **诚实标注**：首增量 unix 门 = 上述跨平台模块**编译**（非链接/运行）；unix 链接 Linux
    prebuilt + 运行属后续增量（设计 §12.3）。
- **产品树纪律**：`crates/render` 新增是**唯一**产品改动 + root `Cargo.toml` members 加一行；
  **不改** session/context/protocol/tessd 源码（共存靠 dev-dep 测试，不入产品图）。
- **Git 身份**：`ExitCode139 <zoraeve@gmail.com>`；实现者**不推送**（控制器核验后推）。
- **首增量边界（§12.5 用户裁决）**：Latin/ASCII + block 光标 + 可演示键集 + 固定 80×24；
  **推迟** resize / CJK 宽字符 / grapheme shaping / fallback 字体 / GPU / Linux 窗口 / tabs。
- **输入审计（§12.5）**：本地键入直接 `send_input`；agent 中介输入仍经 Mediated Host Bridge
  （本计划不触碰 bridge——渲染面只走本地键入路径）。

## Review Focus

spec 暗示但无单一任务测试覆盖、最可能咬真实用户的 5 个失败模式（每条钉到 owning task）：

1. **EventBus lagged（突发输出）**→ 渲染状态永久偏离 shell。期望：诚实「状态可能滞后」
   指示，非静默（§12.2）。→ **T7** lagged 测试。
2. **订阅前早期输出丢失**（bus fire-and-forget，无历史回放）→ 头几行丢失。期望：先
   subscribe 再 spawn PtyBackend（最小化丢失）+ 诚实文档化。→ **T9** wiring 顺序。
3. **编码产物非 UTF-8 / `from_utf8` 失败**→ `send_input(&str)` 拒绝。期望：诚实报错，
   不丢键不 panic（§12.1）。→ **T6** 编码 + **T9** 回显。
4. **shell 中途退出（`PaneDestroyed`）**→ 渲染面持已死 pane。期望：移除视图 / 诚实结束，
   不 panic。→ **T9/T10** 生命周期。
5. **系统字体缺失**（Consolas 不在预期路径）→ 期望：诚实报错「字体未找到」，非 panic、
   非空白窗。→ **T5** 字体加载。

---

### Task 1: Crate 脚手架 + libghostty-vt provisioning

**Files:**
- Create: `crates/render/Cargo.toml`
- Create: `crates/render/build.rs`
- Create: `crates/render/src/lib.rs`（stub）
- Modify: `Cargo.toml`（root，members 加 `"crates/render"`）

**Interfaces:**
- Consumes: 官方 prebuilt `https://release.files.ghostty.org/libghostty-vt/1.1.0/ghostty-vt-1.1.0-x86_64-windows-gnu.zip`，SHA256 `60682358c929102311e06f73581359bbf2f14deeb6aa146ceb56d013755a2d7c`（S1 README 钉扎）。
- Produces: 可编译 + 链接 libghostty-vt 的 `render` crate（Windows 链接 DLL；unix 空 stub
  编译）。`ffi::ghostty_version()` 等 FFI 绑定在 **T2** 交付（本任务只建脚手架 + 链接）。

- [ ] **Step 1: 建 `crates/render/Cargo.toml`**（workspace member，继承 workspace.package）

```toml
[package]
name = "render"
description = "Phase 2 产品级渲染面：libghostty-vt RenderState → 软件光栅化 → winit 窗口（Windows 首增量）"
version.workspace = true
edition.workspace = true
license.workspace = true
rust-version.workspace = true
publish = false

[dependencies]
session = { path = "../session" }
winit = "=0.30.13"        # MIT
softbuffer = "=0.4.8"     # MIT OR Apache-2.0
ab_glyph = "=0.2.33"      # MIT OR Apache-2.0
tokio = { version = "1", features = ["rt", "rt-multi-thread", "sync", "macros", "time"] }

[dev-dependencies]
# T10 共存测试用真实 context 消费者（dev-dep，不入产品图；§12.4）
context = { path = "../context" }

[[bin]]
name = "tess-ui"
path = "src/main.rs"
```

> 注：`tokio` features 按需（T7 线程模型用 rt-multi-thread + sync）；若实现发现只需
> rt/sync 可收窄。`context` dev-dep 仅 T10 用。

- [ ] **Step 2: 建 `crates/render/build.rs`**——provisioning（Windows 链接；unix no-op）

逻辑（port 自 `experiments/narrow-spike-render/build.rs` + 加 fetch/verify）：
1. 解析 prebuilt 根目录，优先级：① env `GHOSTTY_VT_WIN`（显式覆盖）② 缓存目录
   `target/ghostty-vt-cache/ghostty-vt-1.1.0-x86_64-windows-gnu/`（repo-ignored）。
2. 若缓存缺失 **且** 当前是 Windows（`CARGO_CFG_TARGET_OS == "windows"` 或 host 判定）：
   用 `std::process::Command` 调系统工具下载 zip（Windows：`powershell -Command
   "Invoke-WebRequest -Uri <url> -OutFile <zip>"`；unix：`curl -L -o <zip> <url>`），
   解包到缓存目录（Windows：`Expand-Archive`；unix：`tar`/`unzip`），**校验 SHA256**
   （Windows：`certutil -hashfile <zip> SHA256`；unix：`sha256sum`）== 上述钉扎值，不符
   则 `panic!` 诚实报错（silent-exec=0）。
3. Windows：`println!("cargo:rustc-link-search=native={lib_dir}")` +
   `cargo:rustc-link-lib=dylib=ghostty-vt` + 把 `ghostty-vt.dll`（+`.pdb`）拷到
   `target/<profile>/`（exe 旁，Windows DLL 搜索）。
4. **unix**：不链接（FFI 在源码 cfg-gate，见 T2）；仅 `cargo:rerun-if-env-changed`。
5. `println!("cargo:rerun-if-env-changed=GHOSTTY_VT_WIN")`。

> 风险标注（写进 build.rs 注释）：build-time 网络 fetch 可能因网络/代理失败；env-var/
> 预缓存是可靠路径。fetch 失败时诚实报错指引用户预下载（给 URL + SHA256）。

- [ ] **Step 3: 建 `crates/render/src/lib.rs` stub** + root `Cargo.toml` members 加 `"crates/render"`

`lib.rs` 先只 `#![cfg_attr(not(windows), allow(dead_code))]` + 空模块占位（T2 起填充）。
root `Cargo.toml` `members` 数组追加 `"crates/render"`。

- [ ] **Step 4: 验证 build + 链接**

Run: `cargo build -p render`（Windows）
Expected: 编译通过；`target/debug/` 旁出现 `ghostty-vt.dll`。
Run: `cargo check -p render --target x86_64-unknown-linux-gnu` 或在 WSL `cargo check -p render`
Expected: unix 编译通过（FFI 未链接，T2 cfg-gate 前 lib.rs 是空 stub，应过）。

- [ ] **Step 5: 验证依赖 MSRV（诚实门）**

Run: 查 winit 0.30.13 / softbuffer 0.4.8 / ab_glyph 0.2.33 的 `rust-version`（crates.io /
Cargo.lock）。Expected: 均 ≤ 1.88。**若任一 > 1.88**：诚实记录冲突，停下问控制器（不擅自
bump workspace MSRV——那是用户决策）。本地 1.100.1 build 是主门；MSRV-1.88 是合规检查。

- [ ] **Step 6: Commit**

```powershell
git add crates/render Cargo.toml
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: crate scaffold + libghostty-vt 1.1.0 provisioning"
```

---

### Task 2: FFI 子集（terminal + render state + key encoder/event 绑定）

**Files:**
- Create: `crates/render/src/ffi.rs`
- Create: `crates/render/src/error.rs`（`RenderError`）
- Test: `crates/render/src/ffi.rs`（内联 `#[cfg(test)] mod tests`）

**Interfaces:**
- Consumes: T1 的链接；header `render.h`/`key/encoder.h`/`key/event.h`/`types.h`/`color.h`。
- Produces（后续任务依赖的确切名字）：
  - 句柄类型 `GhosttyTerminal`/`GhosttyRenderState`/`GhosttyRenderStateRowIterator`/
    `GhosttyRenderStateRowCells`/`GhosttyKeyEncoder`/`GhosttyKeyEvent`（均 `*mut c_void`）。
  - `GhosttyColorRgb { r,g,b: u8 }`、`GhosttyBuffer { ptr, cap, len }`、
    `GhosttyRenderStateCursor`（frozen 24B）+ `sized_init()`。
  - 常量：`GHOSTTY_SUCCESS`..`GHOSTTY_UNSUPPORTED`、`RS_DATA_*`、`ROW_DATA_*`、
    `CELLS_DATA_*`、`T_DATA_*`、`CURSOR_STYLE_*`、`DIRTY_*`、`BUILD_INFO_FEATURE_RENDER_STATE`。
  - key：`GhosttyKey`（enum，`GHOSTTY_KEY_*`）、`GhosttyMods`（`GHOSTTY_MODS_*` bitmask）、
    `GhosttyKeyAction`（PRESS=1/RELEASE=0/REPEAT=2）、`GhosttyKeyEncoderOption`。
  - extern "C"：`ghostty_version`、`ghostty_terminal_{new,free,vt_write,resize,get}`、
    `ghostty_render_state_{new,free,update,clean,get}`、`ghostty_render_state_row_iterator_*`、
    `ghostty_render_state_row_{get,cells_*}`、`ghostty_key_encoder_{new,free,set,
    set_from_terminal,encode}`、`ghostty_key_event_{new,free,set_action,set_key,set_mods,
    set_utf8}`。
  - `pub fn result_name(r: i32) -> &'static str`。
  - `error::RenderError`（见 Step 3）。

- [ ] **Step 1: port + 扩展 `ffi.rs`**（源 `experiments/narrow-spike-render/src/ffi.rs`）

直接 port spike ffi.rs 全部（terminal + render state 绑定已证）。**新增** key encoder/event
绑定（上面 Produces 列的 key 部分）。`extern "C"` 块整体 `#[cfg(windows)]`（unix 不链接，
§12.3）；非 FFI 的常量/类型可跨平台（供 unix 编译）。

- [ ] **Step 2: frozen-layout assert（ABI pin 1.1.0）**

在 `#[cfg(test)]` 加：`assert_eq!(size_of::<GhosttyRenderStateCursor>(), 24)` +
`GhosttyColorRgb` == 3 + `GhosttyBuffer` == 24（x86_64）。**版本门控**：`ghostty_version()`
返回 `"1.1.0"`（test `version_is_pinned`）。

- [ ] **Step 3: 建 `error.rs`——`RenderError`**（hand-rolled，无新依赖）

```rust
#[derive(Debug)]
pub enum RenderError {
    Ffi { op: &'static str, code: i32 },          // 用 result_name(code) 呈现
    VersionMismatch { found: String },
    FontNotFound { path: String },
    EncodeUtf8,                                     // from_utf8 失败（§12.1）
    Lagged { missed: u64 },                        // bus lagged（§12.2）
    Other(String),
}
impl RenderError {
    pub fn ffi(op: &'static str, code: i32) -> Self { Self::Ffi { op, code } }
    pub fn ffi_result(op: &'static str, r: i32) -> Result<(), Self> {
        if r == crate::ffi::GHOSTTY_SUCCESS { Ok(()) } else { Err(Self::ffi(op, r)) }
    }
}
impl std::fmt::Display for RenderError { /* 含 result_name */ }
impl std::error::Error for RenderError {}
```

- [ ] **Step 4: 写失败测试**（`ffi.rs` tests）

```rust
#[test] #[cfg(windows)] fn terminal_lifecycle_and_dims() {
    unsafe {
        let mut t: GhosttyTerminal = null_mut();
        assert_eq!(ghostty_terminal_new(null(), &mut t, 80, 24), GHOSTTY_SUCCESS);
        ghostty_terminal_vt_write(t, b"hello".as_ptr(), 5);
        let mut cols: u16 = 0;
        assert_eq!(ghostty_terminal_get(t, T_DATA_COLS, &mut cols as *mut u16 as *mut _), GHOSTTY_SUCCESS);
        assert_eq!(cols, 80);
        ghostty_terminal_free(t);
    }
}
#[test] #[cfg(windows)] fn key_encoder_encodes_ascii_and_ctrlc() {
    unsafe {
        let mut enc: GhosttyKeyEncoder = null_mut();
        assert_eq!(ghostty_key_encoder_new(null(), &mut enc), GHOSTTY_SUCCESS);
        let mut ev: GhosttyKeyEvent = null_mut();
        assert_eq!(ghostty_key_event_new(null(), &mut ev), GHOSTTY_SUCCESS);
        ghostty_key_event_set_action(ev, 1 /*PRESS*/);
        ghostty_key_event_set_key(ev, 20 /*GHOSTTY_KEY_A*/);
        let mut buf = [0u8; 16]; let mut n = 0usize;
        assert_eq!(ghostty_key_encoder_encode(enc, ev, buf.as_mut_ptr(), 16, &mut n), GHOSTTY_SUCCESS);
        assert_eq!(&buf[..n], b"a");
        // Ctrl-C：key C + mods CTRL => 0x03
        ghostty_key_event_set_key(ev, 22 /*KEY_C*/);
        ghostty_key_event_set_mods(ev, 1 << 1 /*CTRL*/);
        assert_eq!(ghostty_key_encoder_encode(enc, ev, buf.as_mut_ptr(), 16, &mut n), GHOSTTY_SUCCESS);
        assert_eq!(&buf[..n], &[0x03]);
        ghostty_key_event_free(ev); ghostty_key_encoder_free(enc);
    }
}
```

- [ ] **Step 5: 跑测试验证通过**

Run: `cargo test -p render --lib`（Windows）
Expected: `terminal_lifecycle_and_dims` + `key_encoder_encodes_ascii_and_ctrlc` + layout
asserts + `version_is_pinned` 全 PASS。（若 key 编码断言与预期字节不符——诚实记录实际字节，
以 header 语义为准调整断言，不弱化测试。）

- [ ] **Step 6: Commit**

```powershell
git add crates/render/src/ffi.rs crates/render/src/error.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: FFI subset (terminal + render state + key encoder) + RenderError"
```

---

### Task 3: Terminal 包装器（RAII 生命周期）+ 帧数据模型

**Files:**
- Create: `crates/render/src/terminal.rs`
- Create: `crates/render/src/snapshot.rs`（`CellInfo`/`RowInfo`/`FrameSnapshot`）
- Test: `crates/render/src/terminal.rs`（内联 tests）

**Interfaces:**
- Consumes: T2 `ffi` + `RenderError`。
- Produces:
  - `snapshot::{CellInfo { text: String, fg: Option<GhosttyColorRgb>, bg: Option<...> },
    RowInfo { y: i32, cells: Vec<CellInfo> }, FrameSnapshot { cols, rows_count, dirty, bg, fg,
    cursor_x, cursor_y, cursor_visible, cursor_has_position, cursor_style, cursor_color,
    rows } }`（port 自 spike render.rs 数据部分；`#[derive(Clone, Debug, Default)]`）。
  - `terminal::Terminal`：`new(cols: u16, rows: u16) -> Result<Self, RenderError>`、
    `vt_write(&mut self, bytes: &[u8]) -> Result<(), RenderError>`、`update(&mut self)`、
    `clean(&mut self)`、`state() -> GhosttyRenderState`、`terminal() -> GhosttyTerminal`、
    `palette() -> Result<Vec<GhosttyColorRgb>, RenderError>`；`impl Drop`（free terminal +
    render state）。内部持 `GhosttyTerminal` + `GhosttyRenderState`（`render_state_new`）。

- [ ] **Step 1: 建 `snapshot.rs`**——port spike `render.rs` 的 `CellInfo`/`RowInfo`/
  `FrameSnapshot` 三类型（字段见 Produces）。

- [ ] **Step 2: 建 `terminal.rs`——`Terminal` RAII**

`new`：`ghostty_terminal_new(null, &mut t, cols, rows)` + `ghostty_render_state_new(null,
&mut st)`，任一失败 `RenderError::ffi` 并清理已建句柄。`Drop`：`render_state_free` +
`terminal_free`（null-safe）。`vt_write`/`update`/`clean` 经 `RenderError::ffi_result` 传播。

- [ ] **Step 3: 写失败测试**

```rust
#[test] #[cfg(windows)] fn terminal_write_update_clean() {
    let mut t = Terminal::new(80, 24).unwrap();
    t.vt_write(b"hello\r\nworld").unwrap();
    t.update();
    // 提取后断言（T4 Extractor 就绪前，先用 render_state_get 读 CURSOR/DIRTY 验证状态推进）
    t.clean();
}
#[test] fn render_error_displays_ffi_name() {
    let e = RenderError::ffi("test", -2);
    assert!(e.to_string().contains("INVALID_VALUE"));
}
```

- [ ] **Step 4: 跑测试**

Run: `cargo test -p render --lib terminal`
Expected: PASS（`unwrap` 仅 test 允许；产品路径用 `?`）。

- [ ] **Step 5: Commit**

```powershell
git add crates/render/src/terminal.rs crates/render/src/snapshot.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: Terminal RAII wrapper + frame snapshot data model"
```

---

### Task 4: RenderState 提取（Extractor → FrameSnapshot）

**Files:**
- Create: `crates/render/src/extract.rs`
- Test: `crates/render/src/extract.rs`（内联 tests）

**Interfaces:**
- Consumes: T2 ffi、T3 `snapshot` + `terminal`。
- Produces: `extract::Extractor { new() -> Result<Self, RenderError>, free(),
  extract(state: GhosttyRenderState, frame: &mut FrameSnapshot) -> Result<(), RenderError>,
  dirty_rows_exhausted() -> bool }` + `extract::terminal_dims(t) -> Result<(u16,u16),
  RenderError>`。**port 自 spike `extract.rs`**（复用 `text_buf`、OUT_OF_SPACE 增长重试、
  NO_VALUE→None、overscan skip）。

- [ ] **Step 1: port spike `extract.rs`**——把 `Result<_, i32>` 改为 `Result<_, RenderError>`
  （`RenderError::ffi`），逻辑保持（row iterator + cells 句柄复用、GRAPHEMES_UTF8 buffer
  增长、fg/bg NO_VALUE→None、cursor sized struct）。

- [ ] **Step 2: 写失败测试**（用 spike `streams.rs` 的已知布局流）

```rust
#[test] #[cfg(windows)] fn extract_live_shell_layout() {
    // port spike streams::live_shell_stream() 到 test util（或内联）
    let mut t = Terminal::new(80, 24).unwrap();
    t.vt_write(&live_shell_stream()).unwrap();
    t.update();
    let mut ex = Extractor::new().unwrap();
    let mut frame = FrameSnapshot::default();
    ex.extract(t.state(), &mut frame).unwrap();
    assert_eq!(frame.cols, 80); assert_eq!(frame.rows_count, 24);
    // row 3 "dir ok"：cell0 text=="dir"，fg 为 bold-blue（SGR 1;34 解析）
    let row3 = frame.rows.iter().find(|r| r.y == 3).unwrap();
    assert_eq!(row3.cells[0].text, "dir");
    ex.free();
}
#[test] #[cfg(windows)] fn clean_makes_dirty_rows_exhausted() {
    let mut t = Terminal::new(80, 24).unwrap();
    t.vt_write(b"x").unwrap(); t.update(); t.clean();
    let mut ex = Extractor::new().unwrap();
    assert!(ex.dirty_rows_exhausted());
    ex.free();
}
```

- [ ] **Step 3: 跑测试**

Run: `cargo test -p render --lib extract`
Expected: PASS（布局断言以 spike 已证布局为准；若实际 cell 文本/颜色与预期不符，诚实核对
header 语义后调整断言值，不弱化）。

- [ ] **Step 4: Commit**

```powershell
git add crates/render/src/extract.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: RenderState extraction (Extractor -> FrameSnapshot)"
```

---

### Task 5: 字体加载 + 光栅化 + Renderer

**Files:**
- Create: `crates/render/src/font.rs`
- Create: `crates/render/src/render.rs`（`GlyphCache`/`Framebuffer`/`Renderer`）
- Test: `crates/render/src/render.rs`（内联 tests）

**Interfaces:**
- Consumes: T2 ffi（`GhosttyColorRgb`）、T3 `snapshot`。
- Produces:
  - `font::load_system_font() -> Result<Vec<u8>, RenderError>`——解析 Consolas 路径
    （`C:\Windows\Fonts\consola.ttf`，env `TESSERA_FONT` 可覆盖）+ 读文件；缺失 →
    `RenderError::FontNotFound`（Review Focus #5）。`font::cell_size(px: f32) -> (u32, u32)`
    （等宽 cell 尺寸估算，port spike 做法）。
  - `render::{GlyphBitmap, GlyphCache { new(font_data, px) -> Result<_, ab_glyph::
    InvalidFont>, ensure(cp), get(cp), ascent_px }, Framebuffer { new, fill, fill_rect,
    get_rgb, idx, in_bounds }, Renderer { new(cols, rows, cell_w, cell_h, font_data, font_px),
    draw_frame(&FrameSnapshot) } }`。**port 自 spike `render.rs`**（glyph cache、blit、
    bg fill → cells → cursor block/bar/underline）。

- [ ] **Step 1: 建 `font.rs`**——`load_system_font`（Consolas 路径 + env 覆盖 + 缺失诚实
  报错）+ `cell_size`。

- [ ] **Step 2: port spike `render.rs`**——`GlyphCache`/`Framebuffer`/`Renderer`（含
  `draw_frame`：bg fill → 每 cell bg + 首 codepoint glyph blit → cursor）。保持 spike 的
  诚实简化注释（单 codepoint/cell、无 shaping/fallback、等宽假设）。

- [ ] **Step 3: 写失败测试**

```rust
#[test] #[cfg(windows)] fn rasterize_glyph_a_nonempty() {
    let data = load_system_font().expect("Consolas present on Windows");
    let mut cache = GlyphCache::new(data, 18.0).unwrap();
    cache.ensure('A' as u32);
    assert!(cache.get('A' as u32).is_some());
}
#[test] #[cfg(windows)] fn draw_frame_fills_bg_and_cursor() {
    let data = load_system_font().unwrap();
    let mut r = Renderer::new(80, 24, 10, 20, data, 18.0).unwrap();
    let mut frame = FrameSnapshot::default();
    frame.bg = GhosttyColorRgb { r: 0, g: 0, b: 255 }; // 蓝底
    frame.cursor_visible = true; frame.cursor_has_position = true;
    frame.cursor_x = 0; frame.cursor_y = 0; frame.cursor_style = CURSOR_STYLE_BLOCK;
    r.draw_frame(&frame);
    assert_eq!(r.fb.get_rgb(50, 50), (0, 0, 255));       // bg 填充
    // cursor block 在 (0,0)：该 cell 区域被 cursor_color 覆盖
}
#[test] fn font_missing_is_honest_error() {
    // env 指向不存在路径 => FontNotFound，非 panic
    std::env::set_var("TESSERA_FONT", r"C:\nonexistent\x.ttf");
    assert!(matches!(load_system_font(), Err(RenderError::FontNotFound { .. })));
}
```

- [ ] **Step 4: 跑测试**

Run: `cargo test -p render --lib render`（+ font）
Expected: PASS。

- [ ] **Step 5: Commit**

```powershell
git add crates/render/src/font.rs crates/render/src/render.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: font loading + glyph rasterization + Renderer"
```

---

### Task 6: 输入翻译（winit KeyEvent → key encoder → bytes）

**Files:**
- Create: `crates/render/src/input.rs`
- Test: `crates/render/src/input.rs`（内联 tests）

**Interfaces:**
- Consumes: T2 ffi（key encoder/event）、T3 terminal（`set_from_terminal` 需 terminal 句柄）。
- Produces:
  - `input::KeyEncoder { new() -> Result<Self, RenderError>,
    sync_from_terminal(t: GhosttyTerminal) -> Result<(), RenderError>,
    encode(winit_key: &WinitKey) -> Result<Option<Vec<u8>>, RenderError>, free() }`
    ——`WinitKey` 是 winit-independent 的中间表示 `{ key: GhosttyKey, mods: GhosttyMods,
    text: Option<String>, action: GhosttyKeyAction }`（避免 input.rs 硬依赖 winit，便于
    单元测 + 跨平台）。
  - `input::from_winit(event: &winit::event::KeyEvent, state: &KeyboardState) ->
    Option<WinitKey>`（cfg windows；winit→GhosttyKey/mods/text 映射表）。
  - `input::encoded_to_string(bytes: &[u8]) -> Result<String, RenderError>`——`from_utf8`
    失败 → `RenderError::EncodeUtf8`（Review Focus #3）。

- [ ] **Step 1: 建 `KeyEncoder`**（包装 `ghostty_key_encoder_*` + `ghostty_key_event_*`；
  `encode` 走 §12.1 路径：new event → set_action/key/mods/utf8 → encode（先 NULL/0 查容量
  或静态 128B buf + OUT_OF_SPACE 重试）→ free event → 返回 bytes）。`sync_from_terminal`
  调 `ghostty_key_encoder_set_from_terminal`。

- [ ] **Step 2: 建 winit→WinitKey 映射表**（cfg windows）——可打印键取 winit `text`；
  Ctrl/Alt/方向键/Home/End/PgUp/PgDn/Delete/Enter/Backspace/Tab 映射到 `GhosttyKey_*` +
  `GhosttyMods`。映射不到的键 → 返回 `None`（诚实降级，不静默；记日志）。

- [ ] **Step 3: 写失败测试**（用 `WinitKey` 中间表示，不依赖 winit）

```rust
#[test] #[cfg(windows)] fn encode_printable_a() {
    let mut enc = KeyEncoder::new().unwrap();
    let wk = WinitKey { key: GHOSTTY_KEY_A, mods: 0, text: Some("a".into()), action: 1 };
    assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&b"a"[..]));
    enc.free();
}
#[test] #[cfg(windows)] fn encode_ctrl_c_is_etx() {
    let mut enc = KeyEncoder::new().unwrap();
    let wk = WinitKey { key: GHOSTTY_KEY_C, mods: GHOSTTY_MODS_CTRL, text: None, action: 1 };
    assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&[0x03u8][..]));
    enc.free();
}
#[test] #[cfg(windows)] fn encode_arrow_up_is_esc_A() {
    let mut enc = KeyEncoder::new().unwrap();
    let wk = WinitKey { key: GHOSTTY_KEY_ARROW_UP, mods: 0, text: None, action: 1 };
    assert_eq!(enc.encode(&wk).unwrap().as_deref(), Some(&b"\x1b[A"[..]));
    enc.free();
}
#[test] fn encoded_to_string_rejects_invalid_utf8() {
    assert!(matches!(encoded_to_string(&[0xff, 0xfe]), Err(RenderError::EncodeUtf8)));
}
```

> 注：方向键/Enter 等编码字节以 libghostty-vt 实际输出为准（跑测试核对；若与预期序列不符，
> 诚实记录实际值并调整断言——不弱化）。

- [ ] **Step 4: 跑测试**

Run: `cargo test -p render --lib input`
Expected: PASS。

- [ ] **Step 5: Commit**

```powershell
git add crates/render/src/input.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: input translation (winit -> key encoder -> bytes)"
```

---

### Task 7: App 接线——EventBus 消费者 → terminal（线程模型 + lagged）

**Files:**
- Create: `crates/render/src/app.rs`
- Test: `crates/render/tests/app_integration.rs`（集成测试）

**Interfaces:**
- Consumes: T3 `terminal`、T4 `extract`、session `EventBus`/`SessionEvent`。
- Produces:
  - `app::ByteQueue = Arc<Mutex<Vec<Vec<u8>>>>`（**Send**——线程边界；Terminal 不跨线程）。
  - `app::RenderSurface { new(cols, rows) -> Result<Self, RenderError>,
    feed(&mut self, bytes: &[u8]) -> Result<(), RenderError>,  // vt_write
    frame(&mut self) -> Result<FrameSnapshot, RenderError>,   // update + extract
    drain(&mut self, queue: &ByteQueue) -> Result<usize, RenderError>, // 取出全部 bytes 逐个 feed，返回条数
    clean(&mut self) }`——持 `Terminal` + `Extractor` + 可复用 `FrameSnapshot`。**winit 线程
    独占，非 Send**（故不入 Arc<Mutex<>>）。
  - `app::spawn_bus_consumer(bus: EventBus, queue: ByteQueue) -> JoinHandle<()>`——tokio
    任务：`bus.subscribe()` → 循环 `recv()` → `SessionEvent::Output { bytes }` →
    `queue.lock().push(bytes)`；`RecvError::Lagged(n)` → 诚实记录（eprintln/tracing + 可选
    计数上报，**不静默**，§12.2）；`PaneDestroyed` → 记日志。**先 subscribe 再返回**
    （最小化早期丢失，Review Focus #2）。

- [ ] **Step 1: 建 `ByteQueue` + `RenderSurface`**（RenderSurface 持 Terminal + Extractor +
  FrameSnapshot；`feed` = `vt_write`；`frame` = `update` + `extract` 到复用 snapshot；
  `drain` = lock queue → `drain(..)` 取出全部 → 逐个 `feed` → 返回条数；`clean`）。

- [ ] **Step 2: 建 `spawn_bus_consumer`**（上面签名；只 push 字节入 queue，**不**碰
  RenderSurface/Terminal——避免 Send 问题；锁临界区仅 queue）。

- [ ] **Step 3: 写集成测试**（`tests/app_integration.rs`）

```rust
#[test] #[cfg(windows)] fn bus_output_feeds_terminal_via_queue() {
    let bus = EventBus::new(64);
    let queue: ByteQueue = Arc::new(Mutex::new(Vec::new()));
    let handle = spawn_bus_consumer(bus.clone(), queue.clone());
    // 先订阅后发布（spawn_bus_consumer 内已 subscribe）
    bus.publish(SessionEvent::Output { pane: "p".into(), bytes: b"hello".to_vec() }).unwrap();
    std::thread::sleep(Duration::from_millis(50)); // 让消费任务 push
    let mut surface = RenderSurface::new(80, 24).unwrap();
    let n = surface.drain(&queue).unwrap();   // winit 线程侧 drain
    assert_eq!(n, 1);
    let frame = surface.frame().unwrap();
    assert!(frame.rows.iter().any(|r| r.cells.iter().any(|c| c.text.contains("hello"))));
    handle.abort();
}
```

> lagged 测试（可选，难稳定构造）：若能构造突发（容量 1 + 快速发布 >消费），断言消费任务
> 不 panic 且诚实记录；否则诚实标注「lagged 路径靠 code review + 单元喂 RenderError::Lagged」。

- [ ] **Step 4: 跑测试**

Run: `cargo test -p render --test app_integration`
Expected: PASS。

- [ ] **Step 5: Commit**

```powershell
git add crates/render/src/app.rs crates/render/tests/app_integration.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: EventBus consumer -> terminal (thread model + honest lagged)"
```

---

### Task 8: 窗口（winit + softbuffer present）

**Files:**
- Create: `crates/render/src/window.rs`
- Test: `crates/render/src/window.rs`（内联 headless 渲染测试）

**Interfaces:**
- Consumes: T5 `render::Renderer`、T7 `app::RenderSurface` + `app::ByteQueue`。
- Produces（`#[cfg(windows)]`）:
  - `window::run(surface: &mut RenderSurface, queue: &ByteQueue, renderer: &mut Renderer)
    -> Result<(), RenderError>`——建 winit window（固定 80×24 cell 尺寸，**不响应 resize 改
    terminal**，§12.5 推迟 resize——resize 仅请求重绘不改尺寸）、softbuffer Surface、事件
    循环：`RedrawRequested`/timer（~60fps）→ `surface.drain(queue)` → `surface.frame()` →
    `renderer.draw_frame(&frame)` → softbuffer present。键盘事件 →（T9 接 input +
    send_input）。窗口关闭 → 退出。**surface/renderer 均 winit 线程独占（&mut，非
    Arc<Mutex<>>）**。
  - `window::render_offscreen(surface: &mut RenderSurface, renderer: &mut Renderer) ->
    Result<(), RenderError>`——headless：frame + draw（供测试 + 无窗口验证；不 drain queue）。

- [ ] **Step 1: 建 `render_offscreen`**（headless 路径，测试用）。

- [ ] **Step 2: 建 `run`**（winit + softbuffer；port spike main.rs 的窗口部分——spike 已证
  window variant 62/62）。固定窗口尺寸 = `cols*cell_w × rows*cell_h` + DPI 缩放（winit
  scale factor）；resize 事件 → 仅请求重绘（不改 terminal，诚实注释）。

- [ ] **Step 3: 写 headless 测试**

```rust
#[test] #[cfg(windows)] fn offscreen_render_produces_framebuffer() {
    let mut surface = RenderSurface::new(80, 24).unwrap();
    surface.feed(b"hello").unwrap();
    let mut renderer = Renderer::new(80, 24, 10, 20, load_system_font().unwrap(), 18.0).unwrap();
    render_offscreen(&mut surface, &mut renderer).unwrap();
    assert!(renderer.fb.pixels.iter().any(|&p| p != 0)); // 有非空像素
}
```

- [ ] **Step 4: 跑测试**

Run: `cargo test -p render --lib window`
Expected: headless PASS。窗口 variant（真实弹窗）由 T9/T10 e2e + 控制器目视核验。

- [ ] **Step 5: Commit**

```powershell
git add crates/render/src/window.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: winit window + softbuffer present (Windows)"
```

---

### Task 9: 二进制 `tess-ui`——wire PtyBackend + EventBus + app + window + input

**Files:**
- Create: `crates/render/src/main.rs`
- Test: 手动/程序化 e2e（T10 系统化）

**Interfaces:**
- Consumes: T6 `input`、T7 `app`、T8 `window`、session `PtyBackend`/`EventBus`/`SessionBackend`。
- Produces: `tess-ui` 二进制——`main()`：
  1. `EventBus::new(cap)` + `queue: ByteQueue = Arc::new(Mutex::new(Vec::new()))`；**先**
     `spawn_bus_consumer(bus.clone(), queue.clone())`（内部 subscribe）；**后**
     `PtyBackend::spawn(shell, args, bus.clone())`（Review Focus #2 顺序——先订阅后 spawn，
     最小化早期输出丢失）。
  2. shell 选择：Windows 默认 `%COMSPEC%`（cmd.exe）或 pwsh（env `TESSERA_SHELL` 覆盖）。
  3. tokio runtime（背景线程承载 bus consumer + PtyBackend reader；winit 在主线程）。
  4. `Renderer::new(80, 24, cell_w, cell_h, load_system_font()?, px)` +
     `RenderSurface::new(80, 24)?`（**winit 线程独占**）。
  5. `window::run(&mut surface, &queue, &mut renderer)`——每帧 drain queue → feed → 渲染；
     键盘事件 → `input::from_winit` → `KeyEncoder::encode` → `encoded_to_string` →
     `backend.send_input(pane, &text)`（本地键入直接，§12.5；agent 输入不经此路径；
     send_input 经 runtime handle `block_on`，PTY 写快不阻塞）。
  6. `PaneDestroyed` / shell 退出 → 窗口诚实结束（不 panic，Review Focus #4）。
  7. 错误一律 `RenderError` 呈现到 stderr + 非零退出码（silent-exec=0）。

- [ ] **Step 1: 建 `main.rs`**（上面 wiring；线程模型：winit 主线程，tokio runtime 承载
  PtyBackend reader + bus consumer；send_input 经 runtime handle）。

- [ ] **Step 2: 手动 smoke**（Windows）

Run: `cargo run -p render --bin tess-ui`
Expected: 窗口弹出，显示 cmd/pwsh 提示符；键入 `echo hello` + Enter → 回显 `hello`；
Ctrl-C 不崩。字体缺失/shell 启动失败 → 诚实报错非 panic。

- [ ] **Step 3: Commit**

```powershell
git add crates/render/src/main.rs
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: tess-ui binary (PtyBackend + EventBus + window + input wiring)"
```

---

### Task 10: e2e 程序化自验证 + 共存证 + 退出报告

**Files:**
- Create: `crates/render/tests/e2e.rs`
- Create: `crates/render/tests/coexistence.rs`
- Create: `docs/plans/2026-12-26-phase2-exit-report.md`

**Interfaces:**
- Consumes: T1–T9 全部。
- Produces: e2e + 共存测试（R7 第三层）+ 退出报告（对照设计 §11 成功标准逐条核验）。

- [ ] **Step 1: e2e 测试**（`tests/e2e.rs`，程序化自验证，沿用窄 spike 纪律）

```rust
#[test] #[cfg(windows)] fn e2e_live_shell_render_and_input_echo() {
    // spawn 真实 shell（cmd /c 或注入已知输出的脚本）→ EventBus → RenderSurface
    // 断言：① 已知输出出现在 FrameSnapshot（cell 文本/颜色）
    //       ② cursor 位置/可见性
    //       ③ 输入编码路径：feed 一段输出 + encode 一个键 => bytes 正确（不经真实 shell
    //          的部分用 T6 单元；经真实 shell 的回显若 e2e 不稳定，诚实标注）
    //       ④ 性能：N 帧 release，记录 mean/p95 ms（对照 30fps = 33.3ms 预算）
}
#[test] #[cfg(windows)] fn e2e_perf_release_30fps() {
    // perf_stream（port spike streams::perf_stream）喂 RenderSurface，release 跑 N 帧，
    // 断言 mean frame time < 33.3ms（30fps）；记录实际 mean/p95 到退出报告
}
```

- [ ] **Step 2: 共存测试**（`tests/coexistence.rs`，dev-dep context，§12.4）

```rust
#[test] #[cfg(windows)] fn render_and_context_consume_bus_without_conflict() {
    // EventBus + RenderSurface 消费者 + 一个真实 context 消费者（context crate sink，
    // 或忠实最小消费者）共享 bus；发布 Output；断言两者都收到 + RenderSurface 正常渲染。
    // 若 context 消费者 API 不便接入，诚实标注用最小消费者 + 文档化局限。
}
```

- [ ] **Step 3: 跑全部测试 + 双平台门**

Run: `cargo test -p render`（Windows，release 性能测试）+ `cargo check -p render`（WSL/unix）
Expected: 全绿；unix 编译通过（FFI cfg-gate）。

- [ ] **Step 4: 写退出报告**（`docs/plans/2026-12-26-phase2-exit-report.md`）——对照
  设计 §11 成功标准逐条：双平台编译 / R7 三层 / e2e 断言 / 真实协议层 / ≥30fps 实测 /
  共存 / 产品树纪律。**诚实数字**（实测，未验证标 unverified）；honest gaps（推迟项）。

- [ ] **Step 5: Commit**

```powershell
git add crates/render/tests docs/plans/2026-12-26-phase2-exit-report.md
git -c user.name="ExitCode139" -c user.email="zoraeve@gmail.com" commit -m "render: e2e + coexistence tests + Phase 2 exit report"
```

---

## 完成后（控制器职责，非实现者）

1. 独立核验：重跑 `cargo test -p render`（不信自报）+ 双平台门 + 产品树纪律
   （`git diff` 只含 crates/render + root Cargo.toml + docs）。
2. 窗口目视核验（tess-ui 真实弹窗渲染活 shell）。
3. 合并到 main + push（`$env:GIT_SSH_COMMAND="ssh -o BatchMode=yes"`；PowerShell git stderr
   报 NativeCommandError——以 exit code 为准）。
4. 更新 SDD ledger（`.superpowers/sdd/`）。