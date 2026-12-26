//! T10 e2e 程序化自验证（R7 第三层；设计 §11 准则 ③④⑤）。
//!
//! RenderSurface/Terminal/Extractor/KeyEncoder 调用 extern FFI，tess-ui 用
//! winit → 整个文件 `#![cfg(windows)]`（unix 门编译为空文件；brief Global
//! Constraints 平台门，app_integration.rs 同款）。
//!
//! 四个测试（拆分而非合一——R38 隔离更好，控制器 T10-a 裁决允许）：
//!
//! 1. [`e2e_live_shell_stream_renders_known_layout`]——**确定性**渲染断言：
//!    已知布局字节流（port 自窄 spike `streams::live_shell_stream`，测试本地
//!    副本——experiments/ 未跟踪，测试不可依赖）→ `RenderSurface::feed` →
//!    `frame()` → cell 文本（row-concat `starts_with`，T7 同款）/ 光标位置 /
//!    （软）颜色通道主导。覆盖 §11③ 的 framebuffer 断言，无 shell 时序。
//! 2. [`e2e_real_shell_input_echo`]——**真实协议层**（§11③④）：真实
//!    `PtyBackend::spawn`（非 mock）交互 cmd.exe → EventBus → queue →
//!    `send_input` 注入 → poll-with-timeout 等回显标记出现于 FrameSnapshot。
//!    KeyEncoder 编码路径在 e2e 上下文实证（printable + Enter）。
//! 3. [`e2e_perf_frames_under_30fps_budget`]——性能（§11⑤）：perf_stream
//!    （测试本地副本）分块入队 → drain + frame + draw（产品循环路径，bus hop
//!    与 softbuffer present 除外——分别由集成测试 / T8 窗口测试证明）；
//!    release 断言 mean < 33.3ms（30fps 预算），debug 诚实测量不硬断言。
//! 4. [`e2e_tess_ui_binary_smoke`]——真实窗口子进程 smoke（§11③）：
//!    `tess-ui` 二进制启动 → 5s 存活 + stderr 空 → taskkill /T /F。程序证据
//!    = 窗口创建 + 事件循环 + ~60fps 定时器驱动渲染 0 错误；**像素级确认 =
//!    控制器目视**（完成后职责 #2），非本测试。
//!
//! # 运行时纪律（R38）
//!
//! 一律 poll-with-timeout（deadline + `yield_now`），无固定 sleep 同步；
//! smoke 测试的 100ms 轮询粒度用于**尽早检测早退**（非等待条件）。
//!
//! # ConPTY 已知局限（T10-h，控制器复现）
//!
//! Windows 下 PTY 子进程退出时 reader 线程**永不**见到 EOF → `PaneDestroyed`
//! 永不发布、pane 留注册表、reader 线程阻塞至进程退出（无害——随测试进程
//! 终结）。本文件测试**不依赖** PaneDestroyed / pane 移除；echo 测试用交互
//! cmd.exe（不带 `/c`——须保持存活供 send_input），测试结束时 PtyBackend
//! drop → ConPTY 拆除 → cmd.exe 随之终结。
//!
//! # 字体 env（TSSERA_FONT）竞态说明
//!
//! 本二进制内**无测试变更 TESSERA_FONT**（`load_system_font` 只读 env，回退
//! Consolas 默认路径）→ 无写读竞态；且 lib 单测与集成测试是**独立进程**
//! （cargo 逐测试二进制运行），env 空间彼此隔离。render.rs 单测的
//! `FONT_ENV_LOCK` 是 `pub(crate)`，集成测试本不可达——无需（也无法）共享。

#![cfg(windows)]

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use render::app::{ByteQueue, RenderSurface, spawn_bus_consumer};
use render::ffi::{GHOSTTY_KEY_ACTION_PRESS, GHOSTTY_KEY_ENTER, GHOSTTY_KEY_H};
use render::font::{self, load_system_font};
use render::input::{KeyEncoder, WinitKey, encoded_to_string};
use render::render::Renderer;
use render::snapshot::FrameSnapshot;
use render::window::render_offscreen;
use session::bus::EventBus;
use session::pty::PtyBackend;
use session::SessionBackend;

/// 行文本 = 该行各 cell 文本拼接（提取粒度为单 grapheme cell——单 cell
/// contains 会失败；T7 app_integration.rs 同款 helper）。
fn row_text(frame: &FrameSnapshot, y: i32) -> String {
    frame
        .rows
        .iter()
        .find(|r| r.y == y)
        .map(|r| r.cells.iter().map(|c| c.text.as_str()).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 测试本地流副本（port 自 experiments/narrow-spike-render/src/streams.rs——
// 该目录未跟踪，集成测试不可依赖；逐字节一致）。
// ---------------------------------------------------------------------------

/// 活 shell 风格流，手算期望布局（streams.rs:31-44）：
///   row 0: "$ ls"
///   row 1: "total 0"
///   row 2: "drwxr-xr-x 2 a b 0 Dec 26 src"
///   row 3: "dir ok"      ("dir" bold blue  = SGR 1;34)
///   row 4: "bin"         (bold green = SGR 1;32)
///   row 5: "$ "          (next prompt; cursor ends at (2, 5))
/// OSC 133 标记由 libghostty-vt 消费（shell-integration 语义，无可见输出）。
fn live_shell_stream() -> Vec<u8> {
    [
        b"\x1b]133;A\x07".to_vec(),
        b"$ ls\r\n".to_vec(),
        b"\x1b]133;C\x07".to_vec(),
        b"total 0\r\n".to_vec(),
        b"drwxr-xr-x 2 a b 0 Dec 26 src\r\n".to_vec(),
        b"\x1b[1;34mdir\x1b[0m ok\r\n".to_vec(),
        b"\x1b[1;32mbin\x1b[0m\r\n".to_vec(),
        b"\x1b]133;D;0\x07".to_vec(),
        b"\x1b]133;A\x07$ \x1b]133;B\x07".to_vec(),
    ]
    .concat()
}

/// 确定性高流量 perf 流（streams.rs:79-119）：LCG 驱动混合文本 + SGR
/// 38;5;n 色段 + 换行—— resemble `cat`/构建输出。
fn perf_stream(total_bytes: usize) -> Vec<u8> {
    let mut s = Vec::with_capacity(total_bytes);
    let mut state: u32 = 0x1234_5678;
    let mut lcg = move || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state
    };
    let words = [
        "alpha", "beta", "gamma", "delta", "src", "build", "output", "module", "kernel",
    ];
    while s.len() < total_bytes {
        let r = lcg();
        match r % 10 {
            0..=5 => {
                let w = words[(r / 10) as usize % words.len()];
                s.extend_from_slice(w.as_bytes());
                s.push(b' ');
            }
            6 => {
                // color run: SGR 38;5;<n> ... reset
                let n = 16 + (r / 7) % 240;
                s.extend_from_slice(format!("\x1b[38;5;{n}m").as_bytes());
                let w = words[(r / 13) as usize % words.len()];
                s.extend_from_slice(w.as_bytes());
                s.extend_from_slice(b"\x1b[0m ");
            }
            7 => {
                s.push(b'[');
                s.extend_from_slice(format!("{}", (r % 1000)).as_bytes());
                s.extend_from_slice(b"] ");
            }
            8 => {
                s.extend_from_slice(b"\r\n");
            }
            _ => {
                s.extend_from_slice(b"  ");
            }
        }
    }
    s
}

// ---------------------------------------------------------------------------
// 1. 确定性渲染断言（§11③ framebuffer：cell 文本/颜色/光标）
// ---------------------------------------------------------------------------

/// 已知布局流 → RenderSurface → FrameSnapshot：逐行 cell 文本 + 光标
/// (2, 5) 可见 + 软颜色（SGR 34 → 蓝通道主导；SGR 32 → 绿通道主导）。
/// 无 shell、无 bus、无时序——纯渲染面自验证。
#[test]
fn e2e_live_shell_stream_renders_known_layout() {
    let mut surface = RenderSurface::new(80, 24).unwrap();
    surface.feed(&live_shell_stream()).unwrap();
    let frame = surface.frame().unwrap();

    // cell 文本（row-concat starts_with；行尾空 cell 拼接为 ""，不影响）。
    assert!(row_text(&frame, 0).starts_with("$ ls"), "row0={:?}", row_text(&frame, 0));
    assert!(row_text(&frame, 1).starts_with("total 0"), "row1={:?}", row_text(&frame, 1));
    assert!(
        row_text(&frame, 2).starts_with("drwxr-xr-x 2 a b 0 Dec 26 src"),
        "row2={:?}",
        row_text(&frame, 2)
    );
    assert!(row_text(&frame, 3).starts_with("dir ok"), "row3={:?}", row_text(&frame, 3));
    assert!(row_text(&frame, 4).starts_with("bin"), "row4={:?}", row_text(&frame, 4));
    assert!(row_text(&frame, 5).starts_with("$ "), "row5={:?}", row_text(&frame, 5));

    // 光标：末尾 "$ " 之后 = (col 2, row 5)，可见（§11③ 光标断言）。
    assert_eq!((frame.cursor_x, frame.cursor_y), (2, 5));
    assert!(frame.cursor_visible, "光标应可见");

    // 软颜色：SGR 1;34 "dir" → fg 蓝通道主导；SGR 1;32 "bin" → 绿通道主导。
    // （bold 不在 CellInfo 模型内——T4 提取粒度即文本/fg/bg；通道主导是
    // 调色板无关的稳健断言。）
    let row3 = frame.rows.iter().find(|r| r.y == 3).expect("row3");
    for cell in row3.cells.iter().take(3) {
        let fg = cell.fg.expect("row3 'dir' 应有解析 fg");
        assert!(
            fg.b > fg.r && fg.b > fg.g,
            "row3 'dir' fg 应蓝主导（SGR 34），实际 {:?}({},{},{})",
            cell.text, fg.r, fg.g, fg.b
        );
    }
    let row4 = frame.rows.iter().find(|r| r.y == 4).expect("row4");
    for cell in row4.cells.iter().take(3) {
        let fg = cell.fg.expect("row4 'bin' 应有解析 fg");
        assert!(
            fg.g > fg.r && fg.g > fg.b,
            "row4 'bin' fg 应绿主导（SGR 32），实际 {:?}({},{},{})",
            cell.text, fg.r, fg.g, fg.b
        );
    }
}

// ---------------------------------------------------------------------------
// 2. 真实协议层：PtyBackend + send_input 回显（§11③④）
// ---------------------------------------------------------------------------

/// 真实 PtyBackend（非 mock）交互 cmd.exe → EventBus → ByteQueue →
/// RenderSurface；`send_input` 注入 `echo <marker>\r` → poll-with-timeout
/// （15s deadline）断言 marker 作为**命令输出行**出现于 FrameSnapshot。
///
/// 断言用独特 marker 而非裸 "hello"：cmd 会回显输入行（"echo hello" 含
/// "hello"——裸 contains 断言在命令未执行时也假阳性）；marker 输出行
/// trim 后**全等于** marker，回显行 trim 后以 "echo " 起——只有命令真正
/// 执行才满足。全链路实证：bytes → PTY → cmd 执行 → 输出 bytes → bus →
/// queue → surface → framebuffer。
///
/// KeyEncoder 路径 e2e 实证（T9 同款链的 encode 段）：printable 键带布局
/// 文本（T2-a）→ "h"；Enter 无文本 → 规范 "\r"。
///
/// ConPTY 注记（T10-h）：cmd.exe 保持交互存活（无 `/c`）；测试结束时
/// backend drop → ConPTY 拆除 → cmd 终结；不依赖 PaneDestroyed（Windows
/// 下子进程退出 reader 永不见 EOF——已知 session 层局限，退出报告 honest
/// gaps 记录）。
#[tokio::test(flavor = "multi_thread")]
async fn e2e_real_shell_input_echo() {
    const MARKER: &str = "E2E_T10_MARKER";

    let bus = EventBus::new(256);
    let queue: ByteQueue = Arc::new(Mutex::new(Vec::new()));
    let destroyed = Arc::new(AtomicBool::new(false));
    // 先订阅后 spawn（Review Focus #2 / T9-g）：spawn_bus_consumer 内部同步
    // subscribe，函数返回即已订阅。
    let _consumer = spawn_bus_consumer(bus.clone(), queue.clone(), Arc::clone(&destroyed));

    // 真实 PTY：交互 cmd.exe（COMSPEC，T9-h 同款选择；空 args = 交互 shell）。
    let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
    let backend = PtyBackend::spawn(&shell, &[], bus.clone()).unwrap();
    let panes = backend.list_panes().await;
    let pane = panes.first().expect("PTY spawned but no pane registered").clone();

    let mut surface = RenderSurface::new(80, 24).unwrap();

    // KeyEncoder e2e 实证（T9 逐键链的 encode 段；sync 一次即可——测试内
    // 终端编码选项不变）。terminal 句柄生存期覆盖 encoder 使用（input.rs
    // 契约：surface 先于 encoder 创建、encoder 先于 surface drop 释放）。
    let mut encoder = KeyEncoder::new().unwrap();
    encoder.sync_from_terminal(surface.terminal()).unwrap();
    let h = WinitKey {
        key: GHOSTTY_KEY_H,
        mods: 0,
        text: Some("h".into()),
        action: GHOSTTY_KEY_ACTION_PRESS,
    };
    let h_bytes = encoder.encode(&h).unwrap().expect("printable 'h' 应有产物");
    assert_eq!(encoded_to_string(&h_bytes).unwrap(), "h");
    let enter = WinitKey {
        key: GHOSTTY_KEY_ENTER,
        mods: 0,
        text: None, // 控制键无文本 → encoder 从逻辑键派生规范序列（T6）
        action: GHOSTTY_KEY_ACTION_PRESS,
    };
    let enter_bytes = encoder.encode(&enter).unwrap().expect("Enter 应有产物");
    assert_eq!(encoded_to_string(&enter_bytes).unwrap(), "\r");
    encoder.free();

    // 注入（T9 路径：send_input(&str)——编码产物经 encoded_to_string 验证
    // 为 UTF-8 后直达 PTY；此处直接发完整命令行）。
    backend
        .send_input(&pane, &format!("echo {MARKER}\r"))
        .await
        .unwrap_or_else(|e| panic!("send_input failed: {e}"));

    // poll-with-timeout（R38：15s deadline + yield_now，非固定 sleep）：
    // 每迭代 drain → frame → 扫描行。cmd 启动 + 执行 + 回显通常 < 1s。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut found = false;
    while !found {
        assert!(
            tokio::time::Instant::now() < deadline,
            "echo marker {MARKER} 未现于 FrameSnapshot（15s 超时）——真实协议层回显失败"
        );
        surface.drain(&queue).unwrap();
        let frame = surface.frame().unwrap();
        found = frame.rows.iter().any(|r| {
            let t: String = r.cells.iter().map(|c| c.text.as_str()).collect();
            t.trim() == MARKER // 输出行全等于 marker；回显行含 "echo " 前缀，不满足
        });
        if !found {
            tokio::task::yield_now().await;
        }
    }

    // 生命周期信号：未发布 PaneDestroyed（cmd 仍存活；ConPTY gap 下即便
    // 退出也不会发布——本测试不依赖它）。
    assert!(!destroyed.load(Ordering::Relaxed));
    // backend/consumer 随测试结束 drop：ConPTY 拆除 → cmd.exe 终结；
    // consumer 任务随 runtime drop 终结。无泄漏断言可作（线程随进程退出）。
}

// ---------------------------------------------------------------------------
// 3. 性能：≥30fps（§11⑤，release 实测）
// ---------------------------------------------------------------------------

/// perf_stream（测试本地副本）切 2KB 块逐块入队 → 每块一帧
/// `drain + render_offscreen`（frame + draw_frame）——产品每帧路径
/// （bus hop 与 softbuffer present 除外：前者由 app_integration 证明，
/// 后者由 T8 窗口测试/子进程 smoke 证明）。spike 同款纪律：5 帧 warmup
/// （glyph cache 冷→暖）+ 最坏情形（每帧都有 pending 输入 → 全量重绘）。
///
/// release：断言 mean < 33.3ms（30fps 预算，控制器 T10-b 裁决）；
/// debug：诚实测量 eprintln，**不**硬断言（debug 软件光栅可能超预算——
/// 门禁口径 = release）。mean/p50/p95/max 全量打印（`--nocapture` 可 harvest）。
#[test]
fn e2e_perf_frames_under_30fps_budget() {
    const FRAMES: usize = 200;
    const CHUNK: usize = 2048; // spike 同款块大小

    let font_data = load_system_font().unwrap();
    let (cell_w, cell_h) = font::cell_size(18.0); // main.rs 同款（FONT_PX=18）
    let mut renderer = Renderer::new(80, 24, cell_w, cell_h, font_data, 18.0).unwrap();
    let mut surface = RenderSurface::new(80, 24).unwrap();
    let queue: ByteQueue = Arc::new(Mutex::new(Vec::new()));

    // Warmup（spike Phase D 同款）：小流 + 5 帧。
    {
        let warm = perf_stream(CHUNK);
        {
            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push(warm);
        }
        for _ in 0..5 {
            surface.drain(&queue).unwrap();
            render_offscreen(&mut surface, &mut renderer).unwrap();
        }
    }

    // 测量段：200 块 × 2KB = 400KB 流；每块入队（模拟消费任务 push——
    // 测试线程直写，锁竞争非测量对象）→ 计时 drain + frame + draw。
    let stream = perf_stream(FRAMES * CHUNK);
    let mut times_ms = Vec::with_capacity(FRAMES);
    for i in 0..FRAMES {
        let from = i * CHUNK;
        let to = ((i + 1) * CHUNK).min(stream.len());
        {
            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push(stream[from..to].to_vec());
        }
        let t0 = Instant::now();
        surface.drain(&queue).unwrap();
        render_offscreen(&mut surface, &mut renderer).unwrap();
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }

    let mut sorted = times_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = times_ms.iter().sum::<f64>() / FRAMES as f64;
    // spike 同款 percentile（nearest-rank via round）。
    let pct = |p: f64| sorted[((sorted.len() - 1) as f64 * p).round() as usize];
    eprintln!(
        "perf: {FRAMES} frames (80x24, {} KB stream, {CHUNK} B chunks, drain+frame+draw) | \
         mean {mean:.3} ms | p50 {:.3} | p95 {:.3} | max {:.3} | ~{:.0} fps (mean)",
        stream.len() / 1024,
        pct(0.50),
        pct(0.95),
        sorted[sorted.len() - 1],
        1000.0 / mean,
    );

    if cfg!(debug_assertions) {
        eprintln!(
            "perf: DEBUG build——仅测量不硬断言（debug 软件光栅可能超 33.3ms 预算；\
             门禁口径 = release：cargo test -p render --release --test e2e）"
        );
    } else {
        assert!(
            mean < 33.3,
            "mean frame time {mean:.3} ms 超 30fps 预算（33.3 ms）——§11⑤ 失败"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. 真实窗口子进程 smoke（§11③「真实窗口呈现 N 帧 0 错误」的程序证据）
// ---------------------------------------------------------------------------

/// `tess-ui` 二进制（`env!("CARGO_BIN_EXE_tess-ui")`，cargo 为集成测试设置）
/// 启动 → 5s 内存活 + stderr 空 → `taskkill /T /F`（杀进程树：tess-ui +
/// 其 ConPTY cmd.exe 子进程）。
///
/// 程序证据 = 窗口创建成功 + winit 事件循环运行 + ~60fps 帧定时器驱动
/// 渲染（drain→frame→draw→present）5s 无错误（错误路径会 eprintln + 非零
/// 退出——本测试二者皆断言排除）。**帧数为推断值**（16ms 定时器 × 5s ≈
/// 300 帧；二进制不打印帧计数，产品路径无 instrument——src 不改纪律）；
/// **像素级确认 = 控制器目视**（完成后职责 #2），非本测试所能证。
///
/// 环境要求：交互式桌面会话（winit create_window 需 display）；headless
/// 环境（无会话 CI）下 create_window 失败 → 二进制诚实报错退出 → 本测试
/// 以 stderr 内容 panic（诚实失败，非静默）。
#[test]
fn e2e_tess_ui_binary_smoke() {
    const RUN_SECS: u64 = 5;

    let bin = env!("CARGO_BIN_EXE_tess-ui");
    let mut child = Command::new(bin)
        .stdout(Stdio::null()) // main.rs 成功路径无 stdout 输出
        .stderr(Stdio::piped()) // 错误通道：RenderError eprintln
        .spawn()
        .unwrap_or_else(|e| panic!("spawn tess-ui ({bin}) failed: {e}"));
    let mut stderr_pipe = child.stderr.take().unwrap();

    // deadline 轮询（R38 精神：尽早检测早退，而非固定 sleep 后验尸）：
    // 早退 → 立即带 stderr panic；存活满 5s → 进入断言。
    let deadline = Instant::now() + Duration::from_secs(RUN_SECS);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = String::new();
                let _ = stderr_pipe.read_to_string(&mut stderr);
                panic!("tess-ui 提前退出（{status}）；stderr: {stderr:?}");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }

    // 存活满 RUN_SECS：杀进程树（taskkill /T /F——tess-ui + ConPTY 子树；
    // 仅 child.kill() 会留孤儿 cmd.exe 的可能）。
    let pid = child.id();
    let kill = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output();
    match kill {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "smoke: taskkill 报告失败（status {}）: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(e) => panic!("taskkill spawn 失败（无法清理子进程树）: {e}"),
    }
    let _status = child.wait().unwrap();

    let mut stderr = String::new();
    stderr_pipe.read_to_string(&mut stderr).unwrap();
    assert!(
        stderr.trim().is_empty(),
        "tess-ui {RUN_SECS}s 内 stderr 非空（渲染面诚实报错 = §11③ 失败）: {stderr:?}"
    );
}
