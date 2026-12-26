//! `tess-ui` 二进制（T9）：wire PtyBackend + EventBus + app + window + input——
//! live shell 进窗口、本地键入 → PTY、诚实生命周期。
//!
//! 接线顺序（Review Focus #2 / T9-g）：**字体 →** tokio runtime → EventBus →
//! ByteQueue → `spawn_bus_consumer`（内部同步 subscribe，**先于** PTY spawn——
//! bus 无历史回放，先订阅最小化早期输出丢失）→ `PtyBackend::spawn` → pane id →
//! Renderer → RenderSurface → KeyEncoder（new + sync）→ `window::run`（winit
//! 主线程事件循环）→ `encoder.free()`（**surface drop 之前**——terminal-outlives-
//! encoder 契约，input.rs）→ 退出码。字体加载置于最前：字体缺失时在 PTY spawn
//! **之前**退出，不留孤儿 shell（Review Focus #5 的 fail-fast）。
//!
//! 键盘（T9-d）：winit `KeyboardInput` / `ModifiersChanged` → 回调（本文件
//! 闭包）→ `input::from_winit` → 逐键 `sync_from_terminal` → `KeyEncoder::encode`
//! → `encoded_to_string`（Review Focus #3：非 UTF-8 → 诚实 stderr，不丢键、
//! 不 panic）→ `handle.block_on(backend.send_input)`（本地键入直接，§12.5；
//! agent 输入不经此路径）。`block_on` 短暂阻塞 winit 主线程——PTY 写是本地
//! 管道写 + flush，快，首增量可接受。
//!
//! 同步策略（T9-e）：**逐键** `sync_from_terminal`（每次键一个廉价 FFI 调用）
//! ——shell 中途改编码选项（DEC 1036 / modifyOtherKeys / Kitty 等）不过期。
//! U9-3（fix-wave）例外：`RELEASE` 动作跳过 sync（编码为 0 字节，无产物可发）。
//!
//! 生命周期（Review Focus #4 / T9-f）：消费任务在 `PaneDestroyed` 置 `destroyed`
//! AtomicBool；`window::run` 的 ~60fps tick 渲染最后一帧后退出事件循环——
//! shell 退出时窗口诚实结束（退出码 0，同终端窗口随 shell 关闭）。
//! **ConPTY caveat（U9-1）**：Windows 下该信号不随 shell 退出触发（session
//! reader 永不见 EOF，见 window.rs 模块文档）——窗口随用户关闭而结束。
//!
//! clean() 决策（T9-k / T8-U8-3 carry）：渲染循环**不**调 `clean()`——
//! `draw_frame` 每帧全量重绘（bg + 全部 cells + cursor），正确性不依赖 dirty
//! 状态；80×24 @ ~60fps 软件光栅化开销首增量可忽略。dirty-skip 空闲优化属
//! 后续增量（app.rs 把决策委托给调用方）。
//!
//! 平台（T9-b）：bin 需要每个 check target 都有 `main()`——unix 侧为诚实 stub
//! （报错 + exit 1）；真实接线 `#[cfg(windows)]`（winit/FFI unix 不链接，§12.3）。

#[cfg(windows)]
use render::error::RenderError;

/// 固定网格（首增量 §12.5：80×24）。
#[cfg(windows)]
const COLS: u16 = 80;
#[cfg(windows)]
const ROWS: u16 = 24;
/// 字体像素尺寸（spike 标定值；cell 几何经 `font::cell_size` 派生）。
#[cfg(windows)]
const FONT_PX: f32 = 18.0;
/// EventBus 固定容量：首增量单 pane，256 条突发输出足够；满时消费任务诚实
/// 报 Lagged（Review Focus #1），不静默。
#[cfg(windows)]
const BUS_CAPACITY: usize = 256;

/// shell 选择（T9-h）：`TESSERA_SHELL` 覆盖 → `%COMSPEC%`（cmd.exe）→ 诚实
/// 报错。空字符串视同未设置（诚实回退，非静默吞错——最终错误经 RenderError
/// 呈现）。
#[cfg(windows)]
fn select_shell() -> Result<String, RenderError> {
    std::env::var("TESSERA_SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("COMSPEC").ok().filter(|s| !s.is_empty()))
        .ok_or_else(|| {
            RenderError::Other("no shell: set TESSERA_SHELL or ensure COMSPEC is set".into())
        })
}

/// winit `Modifiers` → `GHOSTTY_MODS_*` 位掩码（T9-l）。
///
/// winit 0.30.13 实况（registry 源码核验）：`ModifiersChanged` 的 payload 是
/// [`winit::event::Modifiers`]，`.state()` 返回 `ModifiersState` bitflags——仅
/// 暴露 SHIFT/CONTROL/ALT/SUPER（`shift_key()/control_key()/alt_key()/
/// super_key()`），**无** caps-lock/num-lock/side 变体 accessor，故这些位无法
/// 从 `ModifiersChanged` 置位（诚实局限，非遗漏）。CapsLock 对编码的影响经
/// winit `KeyEvent::text` 覆盖（Windows WM_CHAR 已返回大写字符），演示键集
/// 不受影响。
#[cfg(windows)]
fn mods_from_winit(mods: winit::event::Modifiers) -> render::ffi::GhosttyMods {
    use render::ffi::{
        GHOSTTY_MODS_ALT, GHOSTTY_MODS_CTRL, GHOSTTY_MODS_SHIFT, GHOSTTY_MODS_SUPER,
    };
    let state = mods.state();
    let mut m = 0;
    if state.shift_key() {
        m |= GHOSTTY_MODS_SHIFT;
    }
    if state.control_key() {
        m |= GHOSTTY_MODS_CTRL;
    }
    if state.alt_key() {
        m |= GHOSTTY_MODS_ALT;
    }
    if state.super_key() {
        m |= GHOSTTY_MODS_SUPER;
    }
    m
}

/// 真实接线（T9 steps 1-7）。所有错误 → [`RenderError`] → stderr + 非零退出
/// （silent-exec=0）。
#[cfg(windows)]
fn run() -> Result<(), RenderError> {
    use std::cell::Cell;
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::AtomicBool;

    use render::app::{ByteQueue, RenderSurface, spawn_bus_consumer};
    use render::font;
    use render::input::{self, KeyboardState, KeyEncoder};
    use render::render::Renderer;
    use render::window;
    use session::bus::EventBus;
    use session::pty::PtyBackend;
    use session::SessionBackend;

    // 字体最前（fail-fast，Review Focus #5）：缺失 → PTY spawn 之前退出，
    // 不留孤儿 shell。
    let font_data = font::load_system_font()?;
    let (cell_w, cell_h) = font::cell_size(FONT_PX);
    let shell = select_shell()?;

    // tokio multi-thread runtime（T9-i）：承载 bus 消费任务；winit 留在主
    // 线程（`window::run` 阻塞它）。
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| RenderError::Other(format!("tokio runtime build failed: {e}")))?;

    // 先订阅后 spawn（T9-g / Review Focus #2）：`spawn_bus_consumer` 内部在
    // spawn **之前**同步 subscribe；**之后**才 spawn PtyBackend——bus 无历史
    // 回放（fire-and-forget），此顺序最小化早期输出丢失。
    let bus = EventBus::new(BUS_CAPACITY);
    let queue: ByteQueue = Arc::new(Mutex::new(Vec::new()));
    let destroyed = Arc::new(AtomicBool::new(false));
    let consumer = {
        // tokio::spawn 需要 runtime 上下文（T9-i）；guard 只覆盖 spawn——
        // 主线程随后无 runtime 上下文，`handle.block_on` 走干净路径。
        let _guard = rt.enter();
        spawn_bus_consumer(bus.clone(), queue.clone(), Arc::clone(&destroyed))
    };

    // PTY spawn（T9-h）：同步调用（reader 线程是 std 非 tokio——pty.rs）。
    // 空 args = 交互 shell。失败 → PtyError 映射进 RenderError（op 命名）。
    let backend = PtyBackend::spawn(&shell, &[], bus)
        .map_err(|e| RenderError::Other(format!("PTY spawn failed ({shell}): {e}")))?;

    // pane id（T9-c）：首个 pane；空 → 诚实报错。
    let pane = rt
        .handle()
        .block_on(backend.list_panes())
        .into_iter()
        .next()
        .ok_or_else(|| RenderError::Other("PTY spawned but no pane registered".into()))?;

    // Renderer + RenderSurface + KeyEncoder（T9-e 顺序：surface 先，encoder
    // 后 new + sync）。
    let mut renderer = Renderer::new(COLS, ROWS, cell_w, cell_h, font_data, FONT_PX)
        .map_err(|e| RenderError::Other(format!("font rasterizer init failed: {e}")))?;
    let mut surface = RenderSurface::new(COLS, ROWS)?;
    let mut encoder = KeyEncoder::new()?;
    encoder.sync_from_terminal(surface.terminal())?;

    // 键盘状态（T9-d）：winit 0.30 的 `KeyEvent` 无 modifiers 字段——
    // `ModifiersChanged` 事件更新它；`from_winit` 拷贝进 `WinitKey.mods`。
    // `Cell` 内部可变性：on_key（读）/on_modifiers（写）是两个闭包、借同一
    // 状态——Cell 的 get/set 均 `&self`，避免两个冲突借用。
    let kb_state = Cell::new(KeyboardState::default());
    let handle = rt.handle().clone();
    // 裸 terminal 句柄（Copy 值）：逐键同步源——surface 被 `window::run`
    // 可变借用，闭包不能捕获 `&surface`；句柄有效性由 surface 生存期保证
    // （越过 run 存活，T9-e 契约）。
    let terminal_handle = surface.terminal();
    // unmapped 键日志节流（T9 U9-2，fix-wave）：记录上一次已记日志的键——
    // 长按（repeat 洪水）不刷 stderr；每次 key-down 至 release 只记一次，
    // 换键或同键 release 后重置。
    let mut last_unmapped: Option<winit::keyboard::PhysicalKey> = None;

    // 每键流程（T9-d / brief step 5）：from_winit → sync → encode →
    // encoded_to_string → block_on(send_input)。所有失败 → 诚实 stderr，
    // 不丢键（静默）、不 panic。
    let mut on_key = |event: &winit::event::KeyEvent| {
        let Some(key) = input::from_winit(event, &kb_state.get()) else {
            // 映射不到的键（数字键盘/媒体键等，§12.5 演示键集）：诚实记录，
            // 非静默回退。节流（U9-2）：press 记一次（与上次已记键不同才
            // 记）；repeat 不记；release 清记录（同键可再记）。
            use winit::event::ElementState;
            match event.state {
                ElementState::Released => {
                    if last_unmapped == Some(event.physical_key) {
                        last_unmapped = None;
                    }
                }
                ElementState::Pressed if event.repeat => {}
                ElementState::Pressed => {
                    if last_unmapped != Some(event.physical_key) {
                        eprintln!(
                            "render: unmapped key event ignored (first-increment demo keyset)"
                        );
                        last_unmapped = Some(event.physical_key);
                    }
                }
            }
            return;
        };
        // T9 U9-3（fix-wave）：RELEASE 事件编码为 0 字节（T6-b 实测）——
        // 跳过逐键 sync + encode（行为等价，省一次 FFI 调用）。
        if key.action == render::ffi::GHOSTTY_KEY_ACTION_RELEASE {
            return;
        }
        // 逐键同步（T9-e）：shell 中途改编码选项不过期。
        if let Err(e) = encoder.sync_from_terminal(terminal_handle) {
            eprintln!("render: key encoder sync failed: {e} (key not sent)");
            return;
        }
        match encoder.encode(&key) {
            Ok(None) => {} // 无产物（release / 纯修饰键）——非错误（T6-b）。
            Ok(Some(bytes)) => match input::encoded_to_string(&bytes) {
                Err(e) => {
                    // Review Focus #3：非 UTF-8 → 诚实报错，不丢键、不 panic。
                    eprintln!("render: encoded key is not valid UTF-8: {e} (key not sent)");
                }
                Ok(text) => {
                    // block_on 短暂阻塞 winit 主线程——PTY 写是本地管道写，
                    // 快（T9-d）。
                    if let Err(msg) = handle.block_on(backend.send_input(&pane, &text)) {
                        eprintln!("render: send_input failed: {msg}");
                    }
                }
            },
            Err(e) => eprintln!("render: key encoding failed: {e} (key not sent)"),
        }
    };
    let mut on_modifiers = |mods: winit::event::Modifiers| {
        // T9-l：在任何 from_winit 使用它**之前**更新 KeyboardState.mods。
        kb_state.set(KeyboardState { mods: mods_from_winit(mods) });
    };

    // winit 事件循环（主线程，阻塞至窗口关闭 / shell 退出 / 错误）。
    let result = window::run(
        &mut surface,
        &queue,
        &mut renderer,
        &mut on_key,
        &mut on_modifiers,
        &destroyed,
    );

    // T9-e：`window::run` 返回后、surface drop **之前**释放 encoder
    // （terminal-outlives-encoder 契约，input.rs）。闭包捕获的全是引用
    // （Copy 闭包）——`window::run` 的最后一次使用后 NLL 即结束借用，
    // `free()` 的 `&mut` 合法（无需显式 drop——Copy 值的 drop 是 no-op）。
    encoder.free();
    // 消费任务随 runtime drop 终结；显式 abort 是诚实清理。
    consumer.abort();

    result
}

#[cfg(windows)]
fn main() {
    if let Err(e) = run() {
        eprintln!("tess-ui: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("tess-ui is Windows-only (first increment; see design §12.3)");
    std::process::exit(1);
}
