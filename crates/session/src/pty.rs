//! [`PtyBackend`]：无多路复用器环境的最小默认后端（设计文档 §4.3）。
//!
//! Phase 0 范围（Task 2）：spawn shell、输出字节经 [`EventBus`] 回流、
//! 输入注入、pane 生命周期（shell 退出 → 销毁事件 + 移除 pane）。
//! 退出码检测依赖 Task 3 的 integration 标记，不在本任务内。

use std::future::Future;
use std::io::{Read, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use portable_pty::{CommandBuilder, MasterPty, PtyPair, PtySize, native_pty_system};

use crate::bus::EventBus;
use crate::{PaneId, SessionBackend, SessionEvent};

/// 缺省 pane 尺寸（portable-pty 文档示例缺省值）。
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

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
/// EOF，因此必须与 pane 同生命周期）。child 句柄不在这里：它移交读
/// 线程，在 shell 退出后负责收割（reap）。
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

/// 读线程与 [`PtyBackend`] 共享的 pane 注册表。
struct Inner {
    registry: Mutex<Registry>,
}

/// PTY 后端：每次 [`PtyBackend::spawn`] 调用创建一个运行给定 shell 的 pane。
pub struct PtyBackend {
    inner: Arc<Inner>,
}

impl PtyBackend {
    /// 将 `shell`（携带 `args`）spawn 进一个新 PTY pane，返回后端句柄。
    ///
    /// 输出字节以 [`SessionEvent::Output`] 发布到 `bus`；shell 退出时发布
    /// [`SessionEvent::PaneDestroyed`] 并从注册表移除 pane。pane id 为后端
    /// 分配的稳定字符串（`pane-1`、`pane-2`、……）。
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
        let mut child = slave.spawn_command(cmd)?;
        drop(slave);

        let inner = Arc::new(Inner {
            registry: Mutex::new(Registry {
                panes: Vec::new(),
                next_pane_id: 1,
            }),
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
        // 为 pane 整个生命周期占用 blocking-pool 线程。注册表经 Arc 克隆共享。
        let shared = Arc::clone(&inner);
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

            // shell 退出：发布销毁事件、移除 pane，随后收割子进程避免
            // 僵尸（退出码检测属 Task 3，此处仅收割、丢弃状态）。
            let _ = bus.publish(SessionEvent::PaneDestroyed {
                pane: pane_id.clone(),
            });
            shared
                .registry
                .lock()
                .unwrap()
                .panes
                .retain(|p| p.id != pane_id);
            let _ = child.wait();
        });

        Ok(Self { inner })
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
