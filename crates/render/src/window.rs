//! 窗口层（T8）：winit 窗口 + softbuffer 呈现（Windows 首增量）。
//!
//! 两条路径：
//! - [`render_offscreen`]——headless `frame + draw`（测试 + 无窗口验证；
//!   **不 drain queue**——T8-d 裁决：queue 消费属 [`run`] 的事件循环）。
//! - [`run`]——winit 事件循环：建窗（固定 `renderer.fb` 物理像素尺寸）→
//!   softbuffer Surface → ~60fps 帧定时器驱动 `drain(queue)` → `frame()` →
//!   `draw_frame` → present。窗口关闭 → 退出；帧错误 → 诚实经
//!   [`RenderError`] 返回。
//!
//! 线程模型（设计 §12 / T8-a 裁决）：surface/renderer/queue 均为 **winit
//! 线程独占的 `&mut`/`&` 引用**（非 `Arc<Mutex<>>`——[`RenderSurface`] 持
//! FFI 裸句柄，非 Send）。winit 0.30.13 deprecated 的 `EventLoop::run` 对
//! 处理闭包**无 `'static` 约束**（registry 源码核验：`F: FnMut(Event<T>,
//! &ActiveEventLoop)`；run 阻塞调用线程 → 借用闭包合法），故直接借用，
//! 无 unsafe、无签名偏离。`#[allow(deprecated)]`：`create_window`/`run`
//! 在 0.30 标记 deprecated，但仍是 spike 验证过的 canonical 路径
//! （experiments/narrow-spike-render Phase E，62/62）；非 deprecated 的
//! `run_app` 要求实现 `ApplicationHandler` trait——借用结构体虽可行，
//! 但 spike 已证 `run` 路径，选更简单诚实者。
//!
//! 首增量边界（§12.5 用户裁决）：
//! - **resize → 仅重绘**：不改 terminal 尺寸（resize 推迟）；softbuffer
//!   缓冲区尺寸由 `resize()` 钉为 fb 尺寸，用户拉大窗口时内容绘制于
//!   左上角（softbuffer 文档行为），诚实注释、不 panic。
//! - **DPI**：窗口内尺寸 = fb 物理像素 1:1（spike 做法）；未应用 winit
//!   scale factor——高 DPI 屏窗口视觉偏小但像素精确。真正的 DPI 支持需
//!   按 scale 缩放光栅化 cell 几何（Renderer 级改动），属推迟增量。
//! - **键盘**（T9-d）：`KeyboardInput` / `ModifiersChanged` 路由到调用方
//!   持有的回调（`on_key` / `on_modifiers`）——main.rs 完成
//!   `input::from_winit` → `KeyEncoder::encode` → `send_input`；本层只做
//!   事件路由，不解释按键。
//! - **生命周期**（T9-f / Review Focus #4）：`destroyed` 信号（消费任务在
//!   `PaneDestroyed` 时置位）——~60fps tick 渲染最后一帧后退出事件循环，
//!   shell 退出时窗口诚实结束（不 panic、不在死 pane 上空转）。
//!   **ConPTY caveat（U9-1）**：Windows 下 session reader 永不见 EOF →
//!   shell 退出时 `PaneDestroyed` 不发布、信号不置位（frozen session-layer
//!   gap，follow-up 待用户裁决）——接线正确且有单元测试，但触发源在 ConPTY
//!   下不存在。

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use winit::event::{Event, WindowEvent};
use winit::event_loop::EventLoop;
use winit::window::Window;

use crate::app::{ByteQueue, RenderSurface};
use crate::error::RenderError;
use crate::render::Renderer;

/// ~60fps 帧间隔（T8-c）：连续重绘由独立线程经 `EventLoopProxy` 唤醒事件
/// 循环驱动——live shell 无新输入也需重绘（迟到输出/光标闪烁）；代理定时器
/// 避免 `request_redraw` 自旋烧 CPU（spike 的每帧 request_redraw 是无节流
/// 泵，首增量产品循环改为定时驱动）。
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Headless 一帧：`frame()`（update + extract）→ `draw_frame()`。
///
/// **不 drain queue**（T8-d 裁决）：queue 消费属 [`run`] 的事件循环；
/// 此路径供测试 + 无窗口验证（libghostty-vt/ab_glyph/Framebuffer 均
/// 无需显示器）。FFI 错误诚实传播（silent-exec=0）。
pub fn render_offscreen(
    surface: &mut RenderSurface,
    renderer: &mut Renderer,
) -> Result<(), RenderError> {
    let frame = surface.frame()?;
    renderer.draw_frame(&frame);
    Ok(())
}

/// winit 窗口 + softbuffer 呈现事件循环（阻塞至窗口关闭、shell 退出或帧错误）。
///
/// 管线（T8-c）：帧定时器/RedrawRequested → `surface.drain(queue)` →
/// `surface.frame()` → `renderer.draw_frame(&frame)` → softbuffer present。
/// surface/renderer 为 winit 线程独占借用（T8-a：`&mut`，非 `Arc<Mutex<>>`）；
/// 调用方保证本函数在持有两者的线程上运行。
///
/// 回调（T9-d）：`KeyboardInput` → `on_key(&KeyEvent)`；`ModifiersChanged` →
/// `on_modifiers(Modifiers)`（winit 0.30.13 的 payload 类型，registry 源码
/// 核验）。回调由调用方（main.rs）持有——本层不解释按键。
///
/// 生命周期（T9-f / Review Focus #4）：`destroyed`（消费任务在 `PaneDestroyed`
/// 置位）——tick 先渲染（drain 掉 pane 死前最后排队的输出），再检查信号退出。
///
/// 错误（silent-exec=0）：winit/softbuffer/FFI 任一失败 → [`RenderError`]
/// 诚实返回 + 退出事件循环（不静默继续）。
#[allow(deprecated)] // winit 0.30：create_window/run deprecated 但 spike 验证过的 canonical 路径（见模块文档）。
pub fn run(
    surface: &mut RenderSurface,
    queue: &ByteQueue,
    renderer: &mut Renderer,
    on_key: &mut dyn FnMut(&winit::event::KeyEvent),
    on_modifiers: &mut dyn FnMut(winit::event::Modifiers),
    destroyed: &AtomicBool,
) -> Result<(), RenderError> {
    let fb_w = renderer.fb.width;
    let fb_h = renderer.fb.height;

    let event_loop = EventLoop::<()>::new()
        .map_err(|e| RenderError::Other(format!("winit EventLoop::new failed: {e}")))?;
    let context = softbuffer::Context::new(event_loop.owned_display_handle())
        .map_err(|e| RenderError::Other(format!("softbuffer Context::new failed: {e}")))?;

    // 固定窗口内尺寸 = fb 物理像素（1:1 呈现）。DPI scale factor 首增量
    // 不应用（模块文档：高 DPI 视觉偏小但像素精确；缩放属 Renderer 级推迟增量）。
    let attrs = Window::default_attributes()
        .with_title("tessera")
        .with_inner_size(winit::dpi::PhysicalSize::new(fb_w, fb_h));
    let window = event_loop
        .create_window(attrs)
        .map_err(|e| RenderError::Other(format!("winit create_window failed: {e}")))?;
    // Surface::new 按值接收 window（出错即消耗，无法再 destroy）——先取 id。
    let window_id = window.id();
    let mut soft = softbuffer::Surface::new(&context, window)
        .map_err(|e| RenderError::Other(format!("softbuffer Surface::new failed: {e}")))?;

    // ~60fps 驱动线程（T8-c）：每 FRAME_INTERVAL 经代理唤醒事件循环 →
    // UserEvent → 渲染一帧。事件循环销毁后 send_event 失败 → 线程自行
    // 结束（无泄漏、无需 join——run 返回后 ≤16ms 内自终结）。
    let proxy = event_loop.create_proxy();
    std::thread::Builder::new()
        .name("tessera-frame-timer".to_string())
        .spawn(move || loop {
            std::thread::sleep(FRAME_INTERVAL);
            // send_event 仅在事件循环已销毁时失败（关闭/错误退出）——
            // 即线程退出信号；非静默吞错（循环使命随事件循环终结）。
            if proxy.send_event(()).is_err() {
                break;
            }
        })
        .map_err(|e| RenderError::Other(format!("spawn frame-timer thread failed: {e}")))?;

    // 每帧管线（T8-c）：drain → frame → draw → present。错误诚实返回，
    // 由事件循环闭包记录并退出。闭包捕获 surface/queue/renderer/soft
    // （T8-a：独占/共享引用，非 Arc<Mutex<>>）。
    let mut render_frame = || -> Result<(), RenderError> {
        surface.drain(queue)?;
        let frame = surface.frame()?;
        renderer.draw_frame(&frame);
        let (Some(w), Some(h)) = (
            NonZeroU32::new(renderer.fb.width),
            NonZeroU32::new(renderer.fb.height),
        ) else {
            return Err(RenderError::Other(format!(
                "framebuffer dimension is zero: {}x{}",
                renderer.fb.width, renderer.fb.height
            )));
        };
        // resize 同尺寸时 no-op（softbuffer win32 后端核验）；缓冲区尺寸
        // 由 resize 钉为 fb 尺寸（非窗口尺寸）——spike 同款每帧调用。
        soft
            .resize(w, h)
            .map_err(|e| RenderError::Other(format!("softbuffer resize failed: {e}")))?;
        let mut buffer = soft
            .buffer_mut()
            .map_err(|e| RenderError::Other(format!("softbuffer buffer_mut failed: {e}")))?;
        // 长度守卫：resize 钉尺寸后理应恒等；若不符（语义意外）诚实报错，
        // 不让 copy_from_slice panic。
        if buffer.len() != renderer.fb.pixels.len() {
            return Err(RenderError::Other(format!(
                "softbuffer buffer len {} != framebuffer {} px",
                buffer.len(),
                renderer.fb.pixels.len()
            )));
        }
        buffer.copy_from_slice(&renderer.fb.pixels);
        buffer
            .present()
            .map_err(|e| RenderError::Other(format!("softbuffer present failed: {e}")))?;
        Ok(())
    };

    let mut run_err: Option<RenderError> = None;
    let mut closed = false;
    event_loop
        .run(|ev, elwt| {
            // 窗口已关闭：忽略后续 tick/事件——防竞态假错误（关闭后一帧
            // present 到已毁窗口会报错，但那是退出竞态非真实失败）。
            if closed {
                return;
            }
            match ev {
                Event::WindowEvent {
                    window_id: wid,
                    event,
                } if wid == window_id => match event {
                    WindowEvent::RedrawRequested => {
                        if let Err(e) = render_frame() {
                            // U8-1（fix-wave）：与 CloseRequested 对称置
                            // `closed`——帧已错（surface 破损），straggler
                            // timer tick 不得再 render_frame。
                            closed = true;
                            run_err = Some(e);
                            elwt.exit();
                        }
                    }
                    WindowEvent::CloseRequested => {
                        closed = true;
                        elwt.exit();
                    }
                    WindowEvent::Resized(_) => {
                        // §12.5 推迟 resize：terminal 保持固定 80×24，窗口
                        // 尺寸变化仅触发重绘（内容仍为 fb 尺寸，softbuffer
                        // 绘制于左上角）。诚实简化——resize 响应属后续增量。
                    }
                    WindowEvent::KeyboardInput { event, .. } => {
                        // T9-d：路由到调用方回调（main.rs：from_winit →
                        // KeyEncoder → send_input）。本层不解释按键。
                        on_key(&event);
                    }
                    WindowEvent::ModifiersChanged(mods) => {
                        // T9-d/T9-l：调用方更新 KeyboardState.mods（在下一次
                        // from_winit 使用前生效）。
                        on_modifiers(mods);
                    }
                    _ => {}
                },
                // ~60fps 帧定时器 tick（见 frame-timer 线程）。
                Event::UserEvent(()) => {
                    // 先渲染（drain 掉 pane 死前最后排队的输出），再检查
                    // 生命周期信号——顺序保证最终输出可见。
                    if let Err(e) = render_frame() {
                        // U8-1（fix-wave）：同 RedrawRequested——置 closed，
                        // straggler tick 不再重渲染。
                        closed = true;
                        run_err = Some(e);
                        elwt.exit();
                    } else if destroyed.load(Ordering::Relaxed) {
                        // T9-f / Review Focus #4：shell 已退出——窗口诚实
                        // 结束（不 panic、不在死 pane 上空转）。
                        //
                        // ConPTY caveat（T9 U9-1，fix-wave）：Windows 下
                        // session reader 永不见 EOF → shell 退出时
                        // PaneDestroyed **不发布**，此信号不置位（frozen
                        // session-layer gap，follow-up 待用户裁决；退出报告
                        // 诚实缺口 #3）。接线正确且有单元测试，但触发源在
                        // ConPTY 下不存在——窗口随用户关闭而结束。
                        closed = true;
                        elwt.exit();
                    }
                }
                // U8-2（fix-wave）：intentional parity with the spike——
                // LoopExiting 在循环已退出后触发，elwt.exit() 为冗余 no-op；
                // 保留忠实性（spike port），非待清理死代码。
                Event::LoopExiting => elwt.exit(),
                _ => {}
            }
        })
        .map_err(|e| RenderError::Other(format!("winit event loop failed: {e}")))?;

    match run_err.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::RenderSurface;
    use crate::font::load_system_font;
    use crate::render::Renderer;

    #[test]
    #[cfg(windows)]
    fn offscreen_render_produces_framebuffer() {
        // 与 render.rs 的 env-变更测试共用锁串行化（TESSERA_FONT 竞态）。
        let _guard = crate::render::tests::lock_font_env();
        let mut surface = RenderSurface::new(80, 24).unwrap();
        surface.feed(b"hello").unwrap();
        let mut renderer =
            Renderer::new(80, 24, 10, 20, load_system_font().unwrap(), 18.0).unwrap();
        render_offscreen(&mut surface, &mut renderer).unwrap();
        assert!(renderer.fb.pixels.iter().any(|&p| p != 0)); // 有非空像素
    }
}
