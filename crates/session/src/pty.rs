//! [`PtyBackend`]：无多路复用器环境的最小默认后端（设计文档 §4.3）。
//!
//! Phase 0 范围（Task 2）：spawn shell、输出字节经 [`EventBus`] 回流、
//! 输入注入、pane 生命周期（shell 退出 → 销毁事件 + 移除 pane）。
//! 退出码检测依赖 Task 3 的 integration 标记，不在本任务内。
//!
//! # pane-exit 增量（2026-12-26；brief：`.superpowers/sdd/2026-12-26-session-pane-exit`）
//!
//! ConPTY 下子进程退出**不产生 EOF**——旧实现把 child 移入读线程、仅在
//! EOF/error 后发布 [`SessionEvent::PaneDestroyed`]，Windows 上该事件永不发布
//! （pane 永驻注册表、子进程不收割、render 面窗口不自动关闭）。现改为
//! per-pane **waiter 线程**独占 child（[`Child::wait`] 双平台子进程退出即
//! 返回）→ exactly-once 发布销毁事件（[`ExitSlot::destroyed`] CAS）→ 移除
//! pane；读线程只负责 drain 信号（[`ExitSlot::reader_done`]）。
//!
//! **排序论证**（brief M1）：waiter 在 wait() 返回后做 bounded drain-wait
//! （5ms 步长 / 500ms 上限 / 置位即早退）再发布——unix 上 reader_done 随 EOF
//! （≈子进程退出）即时置位 → 零附加延迟；Windows 上 reader 永不退出 → 消费
//! 满 ≤500ms（imperceptible；此后 reader 必已发布全部在途字节，因其阻塞前已
//! wake 处理），消除「最后缓冲字节晚于 PaneDestroyed」丢失窗（R38：
//! poll-with-timeout，非固定 sleep）。
//!
//! [`PtyBackend`] drop 时 **kill-on-drop**（brief M2 / U9-4）：经 spawn 时克隆
//! 的 [`ChildKiller`] 终结子进程——waiter 可能正阻塞在 wait() 且独占 child
//! （take-from-slot 在生产路径永不可达，见 [`ExitSlot::killer`] 注释），
//! cloned killer 是 portable-pty 文档化的跨线程 kill 逃生舱；随后 per-waiter
//! bounded 信号等待（5s）→ 信号成功后才 join。kill/wait/信号失败一律诚实
//! eprintln，不 panic 不吞（silent-exec=0）。
//!
//! **诚实限制**：Windows 上被 kill/退出 pane 的读线程仍阻塞在 `reader.read()`
//! （reader 持 ConPTY clone 句柄，跨线程关闭语义不明）→ 线程泄漏至进程退出
//! （tessd 长活：每死 pane 一个阻塞线程）；unix 上 kill/退出 → slave EOF →
//! 读线程自然退出。修复属未来增量（reader 重设计：overlapped I/O + cancel），
//! 不在本波。

use std::future::Future;
use std::io::{Read, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use portable_pty::{
    Child, ChildKiller, CommandBuilder, MasterPty, PtyPair, PtySize, native_pty_system,
};

use crate::bus::EventBus;
use crate::{PaneId, SessionBackend, SessionEvent};

/// 缺省 pane 尺寸（portable-pty 文档示例缺省值）。
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

/// waiter bounded drain-wait 轮询步长 / 上限（brief M1 / R38）。Windows 上
/// reader 永不置位 reader_done → waiter 消费满上限后发布（≤500ms，
/// imperceptible）；unix 上置位即早退。
const DRAIN_POLL_STEP: Duration = Duration::from_millis(5);
const DRAIN_WAIT_CAP: Duration = Duration::from_millis(500);

/// Drop 中 per-waiter 信号等待上限（brief M2）：Err/timeout → 诚实 eprintln
/// 「waiter 未退出，leak」继续，**不 join**（join 无界等待会 hang）。
const WAITER_SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);

/// DSR 光标位置查询（CSI 6 n）：ConPTY（`PSEUDOCONSOLE_INHERIT_CURSOR`）启动时
/// 经输出流发出；host 须以 CPR 应答，否则 ConPTY 暂停处理输入（见读线程注释）。
#[cfg(windows)]
const DSR_QUERY: &[u8] = b"\x1b[6n";

/// 应答 ConPTY 的 DSR 查询：向 pane 输入通道写光标位置报告（CPR，行 1 列 1）。
///
/// headless 后端不追踪屏幕状态，1;1 为诚实的"未知 → 原点"应答；ConPTY 只需
/// 合法 CPR 即恢复输入处理（上游 issue 的修复口径 = "host 应答查询"）。写失败
/// （pane 已移除 / 管道关闭）静默跳过——读循环随即遇 EOF 收敛，不 panic。
/// 经注册表锁串行化（与 [`SessionBackend::send_input`] 同一 writer，无并发写）。
#[cfg(windows)]
fn answer_dsr_query(inner: &Arc<Inner>, pane_id: &PaneId) {
    let Ok(mut reg) = inner.registry.lock() else {
        return;
    };
    let Some(pane) = reg.panes.iter_mut().find(|p| p.id == *pane_id) else {
        return;
    };
    let _ = pane.writer.write_all(b"\x1b[1;1R");
    let _ = pane.writer.flush();
}

/// [`PtyBackend::spawn`] 失败的错误类型。
///
/// 包装底层 portable-pty（anyhow）错误；`Debug` 保留完整错误链，
/// `Display` 呈现顶层消息。
#[derive(Debug)]
pub struct PtyError {
    source: anyhow::Error,
}

impl From<anyhow::Error> for PtyError {
    fn from(source: anyhow::Error) -> Self {
        Self { source }
    }
}

impl std::fmt::Display for PtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pty backend startup failed: {}", self.source)
    }
}

impl std::error::Error for PtyError {}

/// 单个 pane。`master` 句柄随 pane 保活——master 被 drop 即拆除 PTY；
/// `writer` 是 spawn 时 take 的输入通道（drop writer 会向 shell 发送
/// EOF，因此必须与 pane 同生命周期）。child 句柄不在这里：存于
/// [`ExitSlot`]（waiter 线程独占收割；kill-on-drop 经 cloned killer，
/// 见 [`ExitSlot::killer`]）。
struct Pane {
    id: PaneId,
    #[allow(dead_code)] // 保活用：Phase 0 不直接操作 master（resize 等属后续任务）
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
}

/// pane 注册表 + 后端分配的下一个 pane id。
struct Registry {
    panes: Vec<Pane>,
    next_pane_id: usize,
}

/// per-pane 退出槽（brief M1/M2）：waiter 线程、读线程与 [`PtyBackend`] 的
/// [`Drop`] 共享的 child 生命周期状态。
///
/// 锁序纪律：child/killer 锁**绝不跨** wait()/join()/recv()/publish() 持有
/// （waiter 取 child 后即释锁；drop kill 后即释锁）。
struct ExitSlot {
    /// exactly-once 发布去重：waiter 经 CAS(false→true) 胜者才发布
    /// [`SessionEvent::PaneDestroyed`]，败者不做任何事。drop 亦读此标志
    /// （已置位 = 子进程已退出且已收割 → 跳过 kill，避免 unix 上对已收割
    /// pid 再 kill 的 ESRCH 假警报）。
    destroyed: AtomicBool,
    /// child 槽：waiter 线程启动时 take（取后释锁）→ wait() 独占收割。
    /// drop **不**从此槽取 child——waiter 自 spawn 起即独占之（take-from-
    /// slot 与 waiter 竞争在生产路径永败、kill 不可达；kill 经下方 killer）。
    child: Mutex<Option<Box<dyn Child + Send>>>,
    /// 读线程 drain 完成信号：读循环退出（EOF/error）时置位；waiter 在
    /// wait() 返回后 bounded 轮询此标志（排序论证见模块 doc）。
    reader_done: AtomicBool,
    /// spawn 时克隆的 [`ChildKiller`]（windows：dup 进程句柄 +
    /// TerminateProcess，真实 Err；unix：pid + **仅 SIGHUP**——克隆 killer
    /// `ProcessSignaller` 只发 SIGHUP，SIGKILL 升级路径在
    /// `std::process::Child::kill` 内部、此处不使用：trap/ignore SIGHUP 的
    /// 进程可存活 kill-on-drop，彼时 waiter 阻塞 → drop 的 5s 有界等待 +
    /// 诚实 eprintln 收敛，不 hang）。供 drop 在
    /// waiter 可能阻塞于 wait() 时独立 kill——portable-pty trait 文档：
    /// "send it signals independently from a thread that may be blocked in
    /// .wait"。仅 drop 触碰（child 归 waiter 独占）→ Mutex 纯为内部可变性
    /// （`&Arc<ExitSlot>` 下取 `&mut`）。
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
}

/// 读线程、waiter 线程与 [`PtyBackend`] 共享的 pane 状态。
struct Inner {
    registry: Mutex<Registry>,
    /// per-pane 退出槽（brief M1：waiter 发布权 + drop kill 可达）。
    exits: Mutex<Vec<Arc<ExitSlot>>>,
    /// per-waiter 终结信号：`(JoinHandle, 信号接收端)`。drop 经
    /// [`mpsc::Receiver::recv_timeout`] bounded 等待 waiter 退出后 join。
    /// 用 std mpsc 单发通道而非 tokio oneshot：tokio `oneshot::Receiver`
    /// 无同步 `recv_timeout`，而 Drop 是同步且 runtime-agnostic 的（可能在
    /// 无 tokio runtime 的线程上运行）；语义同为 single-shot 信号。
    waiters: Mutex<Vec<(JoinHandle<()>, mpsc::Receiver<()>)>>,
}

/// PTY 后端：每次 [`PtyBackend::spawn`] 调用创建一个运行给定 shell 的 pane。
pub struct PtyBackend {
    inner: Arc<Inner>,
}

impl PtyBackend {
    /// 将 `shell`（携带 `args`）spawn 进一个新 PTY pane，返回后端句柄。
    ///
    /// 输出字节以 [`SessionEvent::Output`] 发布到 `bus`；shell 退出时由
    /// per-pane waiter 线程发布 [`SessionEvent::PaneDestroyed`] 并从注册表
    /// 移除 pane（ConPTY 下 child 退出不产生 EOF，故销毁检测归 waiter 的
    /// `wait()` 而非读线程——见模块 doc）。pane id 为后端分配的稳定字符串
    /// （`pane-1`、`pane-2`、……）。本句柄 drop 时 kill-on-drop：终结子进程
    /// 并 bounded 等待 waiter 退出（brief M2）。
    ///
    /// # Errors
    ///
    /// PTY 创建、reader/writer 句柄获取或命令 spawn 失败时返回 [`PtyError`]。
    pub fn spawn(shell: &str, args: &[&str], bus: EventBus) -> Result<Self, PtyError> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        // 拆解 pair。Unix：drop slave 关闭多余的 slave fd——shell 退出
        // （最后一个 slave fd 关闭）后 master 读才会得到 EOF；Windows：
        // slave 与 master 共享 Arc<Inner>，ConPTY 生命周期系于 master
        // （portable-pty win/conpty.rs），drop slave 无副作用。
        let PtyPair { slave, master } = pair;

        // 先取句柄再 spawn：spawn 失败时无 child 需要收割，drop 即清理。
        let mut reader = master.try_clone_reader()?;
        let writer = master.take_writer()?;

        let mut cmd = CommandBuilder::new(shell);
        cmd.args(args);
        let child = slave.spawn_command(cmd)?;
        drop(slave);

        // kill-on-drop 逃生舱（brief M2 落地形态）：waiter 自 spawn 起即独占
        // child（take → wait），drop 经 child 槽 take 永为 None、kill 不可达
        // （生产路径竞争永败；见 ExitSlot::killer 注释）——故在 child 仍由本
        // 函数持有时克隆 killer：drop 在 waiter 阻塞于 wait() 时仍可终结子进程
        // （双平台）。克隆失败不可表达（trait 返回 Box，无 Result）。
        let killer = child.clone_killer();
        let slot = Arc::new(ExitSlot {
            destroyed: AtomicBool::new(false),
            child: Mutex::new(Some(child)),
            reader_done: AtomicBool::new(false),
            killer: Mutex::new(killer),
        });

        let inner = Arc::new(Inner {
            registry: Mutex::new(Registry {
                panes: Vec::new(),
                next_pane_id: 1,
            }),
            exits: Mutex::new(vec![Arc::clone(&slot)]),
            waiters: Mutex::new(Vec::new()),
        });

        // 注册 pane 并分配稳定 id。
        let pane_id = {
            let mut registry = inner.registry.lock().unwrap();
            let id = format!("pane-{}", registry.next_pane_id);
            registry.next_pane_id += 1;
            registry.panes.push(Pane {
                id: id.clone(),
                master,
                writer,
            });
            id
        };

        // 读线程：阻塞读不需要 tokio（bus publish 是同步的 broadcast::send），
        // 故用 std 线程——spawn_blocking 在无 runtime 上下文时会 panic，且会
        // 为 pane 整个生命周期占用 blocking-pool 线程。
        // 读线程**不拥有** child（brief M1：child 归 waiter 槽独占）；循环
        // 退出仅置 reader_done。
        // waiter 所需克隆先行（reader 闭包 move 走 bus/pane_id）。
        let waiter_bus = bus.clone();
        let waiter_pane_id = pane_id.clone();
        // Windows/ConPTY DSR 应答需注册表访问（answer_dsr_query 经 registry
        // 锁串行化 writer）；unix 上读线程不触碰注册表（销毁检测归 waiter）
        // → 克隆仅 Windows 需要。
        #[cfg(windows)]
        let shared = Arc::clone(&inner);
        let reader_slot = Arc::clone(&slot);
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            // Windows/ConPTY：portable-pty 以 PSEUDOCONSOLE_INHERIT_CURSOR 创建
            // ConPTY，ConPTY 启动时向输出流发 DSR 查询（ESC [ 6 n），并在收到
            // 光标位置报告（CPR）之前**暂停处理输入**——不应答则一切注入字节被
            // 吞掉（T9 e2e 演示暴露；上游见 portable-pty 0.9 变更 +
            // MicrosoftDocs/Console-Docs#146：该 flag 本意非公共消费者使用）。
            // 应答 = 标准终端行为（真实终端亦应答 DSR）。carry 保留至多
            // DSR_LEN-1 字节，容忍模式跨 read 分片。
            #[cfg(windows)]
            let mut dsr_carry: Vec<u8> = Vec::new();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break, // EOF：shell 退出
                    Ok(n) => {
                        #[cfg(windows)]
                        {
                            dsr_carry.extend_from_slice(&buf[..n]);
                            // 应答每个 DSR 查询；drain 至匹配之后（保留余段继续扫描）。
                            while let Some(pos) = dsr_carry
                                .windows(DSR_QUERY.len())
                                .position(|w| w == DSR_QUERY)
                            {
                                answer_dsr_query(&shared, &pane_id);
                                dsr_carry.drain(..pos + DSR_QUERY.len());
                            }
                            // 仅可能构成部分 DSR 前缀的尾部字节需要跨 read 保留。
                            if dsr_carry.len() >= DSR_QUERY.len() {
                                let drain_to = dsr_carry.len() - (DSR_QUERY.len() - 1);
                                dsr_carry.drain(..drain_to);
                            }
                        }
                        let _ = bus.publish(SessionEvent::Output {
                            pane: pane_id.clone(),
                            bytes: buf[..n].to_vec(),
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    // 读错误视同退出：后端不 panic（设计文档 Review Focus 5）。
                    Err(_) => break,
                }
            }

            // 读循环退出（EOF/error）：仅置 reader_done 通知 waiter drain
            // 完成（brief M1）——publish/removal/reap 权归 waiter。Windows/
            // ConPTY 上子进程退出不产生 EOF → 本线程可能永久阻塞（诚实限制
            // 见模块 doc）；unix 上 EOF（≈子进程退出）即时置位。
            reader_slot.reader_done.store(true, Ordering::Release);
        });

        // waiter 线程（brief M1）：独占 child → wait()（双平台子进程退出即
        // 返回——ConPTY 下 child 退出不产生 EOF，读线程无法承担销毁检测）→
        // bounded drain-wait → exactly-once 发布 PaneDestroyed + 移除 pane。
        // 终结信号经 mpsc 单发通道回传 drop（见 Inner::waiters 注释）。
        let waiter_slot = Arc::clone(&slot);
        let waiter_inner = Arc::clone(&inner);
        let (signal_tx, signal_rx) = mpsc::channel();
        let waiter_handle = std::thread::spawn(move || {
            // 取 child（取后释锁——锁序纪律：wait() 不持有任何锁）。槽空
            // 不可达（仅 waiter take，drop 不碰 child 槽）；防御分支诚实
            // eprintln + 发终结信号后退出（若真发生：child 归属未知，无法
            // wait/publish——pane 留注册表，host 经 list_panes 可见）。
            // into_inner 恢复：持锁期间仅 take()（无 panic 路径），poison
            // 不可达（silent-exec=0：不用 unwrap/expect）。
            let taken = waiter_slot
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let Some(mut child) = taken else {
                eprintln!(
                    "session::pty: waiter found empty child slot for pane {waiter_pane_id} (unreachable)"
                );
                // 信号失败 = drop 已放弃等待——诚实忽略（同正常路径口径）。
                let _ = signal_tx.send(());
                return;
            };
            // wait()：子进程退出即返回（收割，丢弃状态——退出码检测属
            // Task 3）。Err（如 unix ECHILD / windows GetExitCodeProcess
            // 失败）= 异常 → 诚实 eprintln，继续（pane 以事件为准发布）。
            if let Err(e) = child.wait() {
                eprintln!(
                    "session::pty: waiter wait() failed for pane {waiter_pane_id}: {e}"
                );
            }

            // bounded drain-wait（brief M1 排序论证；R38：poll-with-timeout
            // 非固定 sleep）：等读线程把在途字节发布完（unix 即时；Windows
            // 上 reader 永不置位 → 消费满 DRAIN_WAIT_CAP 后发布）。
            let drain_deadline = Instant::now() + DRAIN_WAIT_CAP;
            while !waiter_slot.reader_done.load(Ordering::Acquire)
                && Instant::now() < drain_deadline
            {
                std::thread::sleep(DRAIN_POLL_STEP);
            }

            // exactly-once 发布（CAS 胜者；败者不做任何事——flag 保证去重）。
            // 锁序纪律：publish 不持任何锁；registry 锁仅跨 retain。
            if waiter_slot
                .destroyed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // publish fire-and-forget（bus.rs 文档语义；与既有读路径同式）。
                let _ = waiter_bus.publish(SessionEvent::PaneDestroyed {
                    pane: waiter_pane_id.clone(),
                });
                match waiter_inner.registry.lock() {
                    Ok(mut registry) => {
                        registry.panes.retain(|p| p.id != waiter_pane_id);
                    }
                    Err(e) => eprintln!(
                        "session::pty: waiter registry lock poisoned while removing pane {waiter_pane_id}: {e}"
                    ),
                }
            }

            // 终结信号（drop 的 recv 端）。send 失败 = drop 已放弃等待/已
            // drop——fire-and-forget，诚实忽略（drop 侧已有 eprintln 归因）。
            let _ = signal_tx.send(());
        });

        // drop 经 waiters 表 bounded 等待 + join（brief M2）。push 于线程
        // spawn 之后：waiter 可能先于 push 完成并发信号——无碍（Receiver
        // 值已缓冲，drop 的 recv 即时返回）。into_inner：waiters 锁仅
        // spawn（push）与 drop（take）触碰，持锁无 panic 路径。
        inner
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((waiter_handle, signal_rx));

        Ok(Self { inner })
    }
}

impl Drop for PtyBackend {
    /// kill-on-drop（brief M2 / U9-4）：终结仍存活的子进程，并 bounded 等待
    /// waiter 退出后 join。诚实限制：Windows 上读线程仍泄漏至进程退出（模块
    /// doc）；kill 致 waiter 观察到退出 → 照常 publish（fire-and-forget，host
    /// 正在 drop，订阅者可能已散——可接受）。
    fn drop(&mut self) {
        // 1. 取 exits 列表（clone Arc 后锁即释——锁序纪律：kill/recv/join 不
        //    持 exits 锁）。into_inner 恢复：exits 锁仅 spawn（push）与本处
        //    （clone）触碰，持锁期间无 panic 路径，poison 不可达；恢复后 kill
        //    路径始终可达。
        let exits: Vec<Arc<ExitSlot>> = self
            .inner
            .exits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        // 2. 逐 slot kill（cloned killer，不碰 child 槽——child 归 waiter
        //    独占收割）。Err = 异常 → 诚实 eprintln，不 panic 不吞
        //    （silent-exec=0）。destroyed 已置位 = 子进程已退出且 waiter 已
        //    收割/发布 → 跳过（unix 上对已收割 pid 再 kill 必 ESRCH，避免
        //    假警报噪音）。克隆 killer 的 kill 为单 syscall（windows
        //    TerminateProcess / unix libc::kill 发 SIGHUP），**无**宽限循环
        //    （≤250ms 宽限属 std::process::Child::kill 升级路径，此处不用）；
        //    killer 锁仅 drop 触碰，无争用。
        for slot in &exits {
            if slot.destroyed.load(Ordering::Acquire) {
                continue;
            }
            let mut killer = slot
                .killer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Err(e) = killer.kill() {
                eprintln!("session::pty: kill-on-drop failed for pane child: {e}");
            }
        }

        // 3. 逐 waiter：bounded 信号等待（5s）→ **仅信号成功后** join（信号
        //    后线程应即时退出）。Err/timeout → 诚实 eprintln「waiter 未退出，
        //    leak」继续，**不 join**——join 无界等待会 hang（brief M2「不
        //    hang」口径；如 kill 失败致 waiter 永阻塞 wait()）。waiters 表
        //    take 出后锁即释（JoinHandle/Receiver 非 Clone，故 take 非 clone；
        //    每 backend 恰一 pane → 表项无累积）。
        let waiters: Vec<(JoinHandle<()>, mpsc::Receiver<()>)> = {
            let mut guard = self
                .inner
                .waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for (handle, signal_rx) in waiters {
            match signal_rx.recv_timeout(WAITER_SIGNAL_TIMEOUT) {
                Ok(()) => {
                    // join 仅余线程拆卸（µs 级）；Err = waiter panic → 诚实报告。
                    if let Err(e) = handle.join() {
                        eprintln!("session::pty: waiter thread panicked: {e:?}");
                    }
                }
                Err(e) => eprintln!(
                    "session::pty: waiter 未退出（{e}），leak——跳过 join 以免 hang"
                ),
            }
        }

        // 4. 字段隐式 drop（registry 等）。Inner 经 Arc 与读/waiter 线程共享，
        //    实际释放时点系于线程退出——Windows 读线程泄漏见模块 doc。
    }
}

impl SessionBackend for PtyBackend {
    fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
        Box::pin(async move {
            self.inner
                .registry
                .lock()
                .unwrap()
                .panes
                .iter()
                .map(|pane| pane.id.clone())
                .collect()
        })
    }

    fn send_input(
        &self,
        pane: &PaneId,
        text: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        // 先克隆为 owned 值再装箱：future 只捕获 &self，避免把 boxed
        // future 的生命周期系到 pane/text 的借用上（返回类型的 `'_` 系于
        // &self，R9 对象安全形态）。
        let pane = pane.clone();
        let text = text.to_owned();
        Box::pin(async move {
            let mut registry = self.inner.registry.lock().unwrap();
            let target = registry
                .panes
                .iter_mut()
                .find(|p| p.id == pane)
                .ok_or_else(|| format!("unknown pane: {pane}"))?;
            target
                .writer
                .write_all(text.as_bytes())
                .map_err(|e| format!("failed to write to pane {pane}: {e}"))?;
            target
                .writer
                .flush()
                .map_err(|e| format!("failed to flush pane {pane}: {e}"))?;
            Ok(())
        })
    }
}
