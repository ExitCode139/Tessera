//! 指标 3：tessd 内存（设计文档 §8 / 北极星：1000 命令 scrollback 场景
//! < 100 MB）。
//!
//! 真实 `tessd daemon`（PtyBackend headless 会话——**注**：Phase 0 daemon CLI
//! 仅托管 PtyBackend（`daemon.rs::spawn_backend`；TmuxBackend 未接线，Phase 1
//! 候选）——简报"tmux 后端推荐"在 daemon 路径不可用，按真实托管路径测量并
//! 记录）。驱动 1000 条命令经 **IPC + 审批 bridge**（RequestInjection →
//! ResolveApproval——注入仅经审批，不变量绝不绕过）；命令执行以 **proof 文件
//! 侧证**（注入文本将 echo 输出重定向到盘——Phase 0 无 scrollback 回读通道
//! （R17），执行不可经 MCP 观测，文件侧证 = 诚实的执行证明）。
//!
//! RSS 采样：unix = `/proc/<pid>/status`（VmRSS 当前 / VmHWM 内核峰值）；
//! windows = powershell `Get-Process` WorkingSet64 **尽力而为**（不可用 →
//! 记录跳过——Phase 0 运行时立场 = unix）。
//!
//! **诚实机制说明（T8 更新）**：Phase 0 时 tessd 不缓冲 scrollback（EventBus
//! 无订阅者）——T2 已接线 collector（bus → ring 摄入，8 MiB/pane + 64 MiB
//! 全局帽）。本文件含两个场景：`run_memory`（1000 命令小输出——ring 未触帽）
//! 与 `run_memory_ring_full`（大输出命令填帽 + 溢出——D11 环满重测，环满经
//! ReadScrollback `truncated` 直接证明）。"实测值非架构保证"立场不变。
//! shell 进程（bash/dash/cmd.exe）为独立 PID——其内存不计入 tessd RSS（指标
//! 对象 = tessd 进程本身）。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use protocol::ApprovalDecision;
use protocol::ipc::{IpcClient, IpcRequest, IpcResponse};

/// 退出标准阈值：< 100 MB。
pub const MEMORY_THRESHOLD_BYTES: u64 = 100 * 1024 * 1024;

/// 就绪探测超时（daemon spawn → IPC 可连）。
const READINESS_TIMEOUT: Duration = Duration::from_secs(15);
/// 命令执行等待超时（proof 文件行数达标）。
const PROOF_TIMEOUT: Duration = Duration::from_secs(30);

/// RSS 采样值（bytes）+ 平台特异峰值（unix VmHWM）。
#[derive(Debug, Clone, Copy)]
struct RssSample {
    rss_bytes: u64,
    hwm_bytes: Option<u64>,
}

/// 内存报告。
#[derive(Debug)]
pub struct MemoryReport {
    /// "unix (/proc/<pid>/status)" | "windows (powershell WorkingSet64, best-effort)"。
    pub platform: String,
    pub commands_requested: usize,
    /// 实际执行命令数（proof 文件行数；None = 未验证）。
    pub commands_executed: Option<usize>,
    pub baseline_bytes: Option<u64>,
    /// 采样峰值（含基线；VmHWM 另列交叉验证）。
    pub peak_bytes: Option<u64>,
    /// 稳态（命令跑完 + 300ms 沉降后）。
    pub steady_bytes: Option<u64>,
    /// unix VmHWM（内核观测峰值——进程启动以来）。
    pub hwm_bytes: Option<u64>,
    /// `(命令序号, RSS bytes)` 采样序列。
    pub samples: Vec<(usize, u64)>,
    /// 跳过原因（windows 采样不可用等）。
    pub skipped_reason: Option<String>,
    /// T8 环满证明（`run_memory_ring_full`，marker 顺序证明 + 淘汰探针）：
    /// `Some(true)` = marker 可见（shell 顺序处理 ⇒ 全部大输出已摄入）且
    /// `range:1` 探针 `truncated=true`（available ≥ 1 ⇒ range 条件恒假 ⇒
    /// truncated ⟺ `evicted_bytes > 0` 严格）→ 淘汰直接证明。`Some(false)` =
    /// marker 可见但探针无淘汰（场景未满足）。`None` = 非环满场景 / 跳过/失败。
    pub ring_full_evicted: Option<bool>,
    pub notes: Vec<String>,
}

impl MemoryReport {
    /// 达标判定：峰值 < 100 MB。`None` = 跳过（无判定）。
    pub fn pass(&self) -> Option<bool> {
        self.peak_bytes.map(|peak| peak < MEMORY_THRESHOLD_BYTES)
    }
}

// ---------------------------------------------------------------------------
// 平台 RSS 采样
// ---------------------------------------------------------------------------

/// 解析 `/proc/<pid>/status` 的 "  12345 kB" 值 → bytes。
/// 注意：前缀后是 **tab + 右对齐空格**（"VmRSS:\t   10668 kB"）——必须先
/// trim_start 再取数字（take_while 会在 tab 处立即停止 → 空串 → 解析失败）。
#[cfg(unix)]
fn parse_status_kb(value: &str) -> Option<u64> {
    let digits: String = value
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u64>().ok().map(|kb| kb * 1024)
}

#[cfg(all(unix, test))]
mod parse_tests {
    use super::parse_status_kb;

    /// 回归钉扎：/proc 真实格式 = tab + 右对齐空格（WSL 实测 "\t   10668 kB"
    /// 曾导致 take_while 在 tab 处停止 → 全量采样失败）。
    #[test]
    fn parses_proc_tab_padded_format() {
        assert_eq!(parse_status_kb("\t   10668 kB"), Some(10668 * 1024));
        assert_eq!(parse_status_kb("  12 kB"), Some(12 * 1024));
        assert_eq!(parse_status_kb("0 kB"), Some(0));
        assert_eq!(parse_status_kb("garbage"), None);
        assert_eq!(parse_status_kb(""), None);
    }
}

/// unix：`/proc/<pid>/status` VmRSS / VmHWM。
#[cfg(unix)]
fn sample_rss(pid: u32) -> Result<RssSample, String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|e| format!("read /proc/{pid}/status: {e}"))?;
    let mut rss = None;
    let mut hwm = None;
    for line in status.lines() {
        if let Some(v) = line.strip_prefix("VmRSS:") {
            rss = parse_status_kb(v);
        } else if let Some(v) = line.strip_prefix("VmHWM:") {
            hwm = parse_status_kb(v);
        }
    }
    match rss {
        Some(rss_bytes) => Ok(RssSample {
            rss_bytes,
            hwm_bytes: hwm,
        }),
        None => {
            // 诊断：附上文件头 300 字符（进程状态异常时定位——如 zombie/命名
            // 空间视图差异）。
            let head: String = status.chars().take(300).collect();
            Err(format!(
                "/proc/{pid}/status 无 VmRSS; 文件头: {:?}",
                head.replace('\n', "\\n")
            ))
        }
    }
}

/// windows：powershell `Get-Process` WorkingSet64（bytes）——尽力而为。
#[cfg(windows)]
fn sample_rss(pid: u32) -> Result<RssSample, String> {
    let script = format!("(Get-Process -Id {pid}).WorkingSet64");
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|e| format!("powershell spawn 失败: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "powershell 退出 {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let bytes = text
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("解析 WorkingSet64 '{}': {e}", text.trim()))?;
    Ok(RssSample {
        rss_bytes: bytes,
        hwm_bytes: None,
    })
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

/// 定位 tessd 二进制：显式参数优先；否则本二进制同目录（target/<profile>/）。
fn resolve_tessd_bin(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("--tessd-bin 不是文件: {}", p.display()));
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "current_exe 无父目录".to_string())?;
    let name = if cfg!(windows) { "tessd.exe" } else { "tessd" };
    let candidate = dir.join(name);
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(format!(
        "tessd 不在 harness 同目录（{}）——先 `cargo build --workspace` 或传 --tessd-bin",
        candidate.display()
    ))
}

/// 唯一 nonce（与 protocol/tests 同模式）。
fn unique_nonce() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 % 100_000_000)
        .unwrap_or(0);
    format!("{}-{}-{}", std::process::id(), nanos, n)
}

/// socket 路径：unix = temp_dir 下**专属子目录**（bind_unix 0700 加固约定——
/// dcbbd30/53ff32b 教训；返回 (socket, 专属目录)）；Windows = 命名管道。
fn socket_paths(nonce: &str) -> Result<(PathBuf, Option<PathBuf>), String> {
    #[cfg(unix)]
    {
        let dir = std::env::temp_dir().join(format!("tessera-mem-{nonce}"));
        std::fs::create_dir_all(&dir).map_err(|e| format!("create socket dir: {e}"))?;
        Ok((dir.join("tessd.sock"), Some(dir)))
    }
    #[cfg(windows)]
    {
        Ok((
            PathBuf::from(format!(r"\\.\pipe\tessera-mem-{nonce}")),
            None,
        ))
    }
}

/// stderr 日志尾部（诊断用；字符边界安全）。
fn tail(path: &Path, max_chars: usize) -> String {
    match std::fs::read_to_string(path) {
        Ok(t) => {
            let chars: Vec<char> = t.chars().collect();
            let start = chars.len().saturating_sub(max_chars);
            chars[start..].iter().collect()
        }
        Err(_) => "<no stderr log>".to_owned(),
    }
}

/// 清理全部临时资源（socket 文件 + 专属目录、审计、proof、stderr 日志）。
fn cleanup(socket_path: &Path, socket_dir: Option<&Path>, paths: &[PathBuf]) {
    let _ = std::fs::remove_file(socket_path);
    if let Some(dir) = socket_dir {
        let _ = std::fs::remove_dir(dir);
    }
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

/// 跑内存测量：真实 tessd daemon + N 命令驱动（IPC + 审批）+ RSS 采样。
///
/// # Errors
///
/// daemon spawn/就绪失败、IPC 请求失败（部分完成的测量不报告——诚实失败）。
pub async fn run_memory(
    commands: usize,
    tessd_bin: Option<PathBuf>,
    sample_every: usize,
) -> Result<MemoryReport, String> {
    let bin = resolve_tessd_bin(tessd_bin)?;
    // 共享启动件（spawn + 就绪 + pane；T8 提取——run_memory_ring_full 同用）。
    let mut h = spawn_ready_daemon(&bin).await?;

    // proof 路径（run_memory 特异：执行侧证文件）。
    let proof_path = std::env::temp_dir().join(format!("tessera-mem-proof-{}.txt", unique_nonce()));

    // -- 基线采样（windows 采样不可用 → 记录跳过，简报允许路径）-------------
    // windows：ConPTY 输入处理稳定等待（回归测试同模式——DSR 应答极快，
    // 但首条注入前留沉降时间；unix 无此竞态）。
    #[cfg(windows)]
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pid = h.pid;
    let mut samples: Vec<(usize, u64)> = Vec::new();
    let mut hwm_bytes: Option<u64> = None;
    let baseline = match sample_rss(pid) {
        Ok(s) => {
            // VmHWM 不在此采（基线峰值无意义）——循环/稳态采样更新为内核峰值。
            samples.push((0, s.rss_bytes));
            s.rss_bytes
        }
        Err(e) => {
            h.cleanup();
            return Ok(MemoryReport {
                platform: if cfg!(unix) {
                    "unix (/proc/<pid>/status)".to_owned()
                } else {
                    "windows (powershell Get-Process, best-effort)".to_owned()
                },
                commands_requested: commands,
                commands_executed: None,
                baseline_bytes: None,
                peak_bytes: None,
                steady_bytes: None,
                hwm_bytes: None,
                samples: Vec::new(),
                skipped_reason: Some(format!(
                    "RSS 采样不可用: {e}——跳过 ≠ 达标（如实报告；采样机制见退出报告）"
                )),
                ring_full_evicted: None,
                notes: vec!["跳过 ≠ 达标：内存指标未测量（简报明文允许报告注明跳过）。".to_owned()],
            });
        }
    };

    // -- 驱动 N 条命令（IPC + 审批 bridge——注入仅经审批，不变量）-----------
    // 注入文本将 echo 输出重定向到 proof 文件 = 执行侧证（R17：无回读通道）。
    // 平台注入约定（pty_backend.rs 回归测试钉扎的模式）：
    // - unix：`>> "path"` + `\n`（canonical mode 行终止符）；
    // - windows：正斜杠路径（cmd 接受；免反斜杠转义）+ `\r`（cmd 的 Enter；
    //   `\n` 不被 cmd.exe 当作行终止——LF 注入命令永不执行）。
    let proof_fwd = proof_path.to_string_lossy().replace('\\', "/");
    let mut drive_result: Result<(), String> = Ok(());
    for i in 0..commands {
        let text = if cfg!(windows) {
            format!("echo tess-mem-{i} >> {proof_fwd}\r")
        } else {
            format!("echo tess-mem-{i} >> \"{}\"\n", proof_path.display())
        };
        match h
            .ipc
            .request(IpcRequest::RequestInjection {
                pane: h.pane.clone(),
                text,
            })
            .await
        {
            Ok(IpcResponse::ApprovalCreated { id }) => {
                if let Err(e) = h
                    .ipc
                    .request(IpcRequest::ResolveApproval {
                        id,
                        decision: ApprovalDecision::Approve,
                    })
                    .await
                {
                    drive_result = Err(format!("resolve {id}: {e}"));
                    break;
                }
            }
            Ok(other) => {
                drive_result = Err(format!(
                    "命令 #{i}: expected ApprovalCreated, got {other:?}"
                ));
                break;
            }
            Err(e) => {
                drive_result = Err(format!("命令 #{i}: RequestInjection: {e}"));
                break;
            }
        }
        if (i + 1) % sample_every == 0
            && let Ok(s) = sample_rss(pid)
        {
            hwm_bytes = s.hwm_bytes.or(hwm_bytes);
            samples.push((i + 1, s.rss_bytes));
        }
    }

    // -- 等待命令执行完成（proof 文件行数）----------------------------------
    let mut commands_executed = 0usize;
    if drive_result.is_ok() {
        let deadline = Instant::now() + PROOF_TIMEOUT;
        while Instant::now() < deadline {
            commands_executed = std::fs::read_to_string(&proof_path)
                .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
                .unwrap_or(0);
            if commands_executed >= commands {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // -- 稳态采样（300ms 沉降）----------------------------------------------
    tokio::time::sleep(Duration::from_millis(300)).await;
    let steady = sample_rss(pid).ok();
    if let Some(s) = &steady {
        hwm_bytes = s.hwm_bytes.or(hwm_bytes);
        samples.push((commands, s.rss_bytes));
    }

    let peak_bytes = samples.iter().map(|(_, b)| *b).max();

    h.cleanup();
    let _ = std::fs::remove_file(&proof_path);
    if let Err(e) = drive_result {
        return Err(format!("驱动失败（部分测量不报告）: {e}"));
    }

    let platform = h.platform.clone();

    Ok(MemoryReport {
        platform,
        commands_requested: commands,
        commands_executed: Some(commands_executed),
        baseline_bytes: Some(baseline),
        peak_bytes,
        steady_bytes: steady.map(|s| s.rss_bytes),
        hwm_bytes,
        samples,
        skipped_reason: None,
        ring_full_evicted: None,
        notes: {
            let mut notes = vec![
                "架构注（T8 更新）：daemon 已接线 T2 scrollback collector（bus → ring 摄入，8 MiB/pane + 64 MiB 全局帽）——ring 满场景的专项重测见 `run_memory_ring_full`（D11）；本 1000 命令场景 ring 未触帽（小输出），平坦 RSS 同样有效。".to_owned(),
                "shell 进程（bash/dash/cmd.exe）为独立 PID——其内存不计入 tessd RSS（指标对象 = tessd 进程）。".to_owned(),
                "执行证明 = proof 文件行数（注入文本重定向 echo 输出到盘）；1000 命令场景无 MCP 回读（R17 历史路径），ring-full 场景改经 ReadScrollback 直接观测（T2）。".to_owned(),
                "daemon 托管路径 = PtyBackend headless 会话（Phase 0 daemon CLI 未接线 TmuxBackend——简报 tmux 推荐在 daemon 路径不可用，Phase 1 候选）。".to_owned(),
                "注入仅经审批 bridge（RequestInjection → ResolveApproval）；无网络监听（仅 unix socket / 命名管道）；终止 = SIGKILL（临时 harness 进程）。".to_owned(),
            ];
            if commands_executed < commands {
                notes.push(format!(
                    "警告：命令执行不完整（侧证）{commands_executed}/{commands}——场景未完全满足，RSS 数字仅供参考。"
                ));
            }
            notes
        },
    })
}

/// 终止 daemon 进程（kill + wait；临时 harness 进程——SIGKILL 足够）。
fn shutdown(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// T8：daemon 启动共享件（run_memory / run_memory_ring_full 复用——reuse
// ladder 第 1 级：提取而非复制 90 行启动逻辑）
// ---------------------------------------------------------------------------

/// daemon 句柄（启动共享产物）：进程 + IPC 客户端 + 临时资源路径 + pane。
struct DaemonHandles {
    child: std::process::Child,
    ipc: IpcClient,
    socket_path: PathBuf,
    socket_dir: Option<PathBuf>,
    temp_files: Vec<PathBuf>,
    pid: u32,
    platform: String,
    /// daemon 托管的唯一 headless 会话 pane（ListSessions 首项）。
    pane: String,
}

impl DaemonHandles {
    /// 清理：kill 进程 + 删全部临时资源（错误路径与成功路径共用）。
    fn cleanup(&mut self) {
        shutdown(&mut self.child);
        cleanup(
            &self.socket_path,
            self.socket_dir.as_deref(),
            &self.temp_files,
        );
    }
}

/// spawn 真实 daemon + 就绪探测 + pane 获取（`--allow-injection` = 注入门控
/// 唯一来源，§9.5）。失败 = 诚实 Err（调用方负责不泄漏——本函数内部已清理）。
async fn spawn_ready_daemon(bin: &Path) -> Result<DaemonHandles, String> {
    let nonce = unique_nonce();
    let (socket_path, socket_dir) = socket_paths(&nonce)?;
    let audit_path = std::env::temp_dir().join(format!("tessera-mem-audit-{nonce}.jsonl"));
    let stderr_path = std::env::temp_dir().join(format!("tessera-mem-stderr-{nonce}.log"));
    let temp_files = vec![audit_path.clone(), stderr_path.clone()];

    let stderr_file =
        std::fs::File::create(&stderr_path).map_err(|e| format!("create stderr log: {e}"))?;
    let mut child = std::process::Command::new(bin)
        .arg("--socket")
        .arg(&socket_path)
        .arg("--audit-log")
        .arg(&audit_path)
        .arg("daemon")
        .arg("--allow-injection")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(
            stderr_file
                .try_clone()
                .map_err(|e| format!("clone stderr handle: {e}"))?,
        )
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;

    // 就绪探测：connect + Hello。
    let mut ipc: Option<IpcClient> = None;
    let deadline = Instant::now() + READINESS_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(client) = IpcClient::connect(&socket_path).await
            && client.hello().await.is_ok()
        {
            ipc = Some(client);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = child.kill();
                let _ = child.wait();
                cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
                return Err(format!(
                    "tessd 提前退出: {status}; stderr tail: {}",
                    tail(&stderr_path, 2000)
                ));
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
                return Err(format!("try_wait: {e}"));
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let Some(ipc) = ipc else {
        let _ = child.kill();
        let _ = child.wait();
        cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
        return Err(format!(
            "daemon {:?} 内未就绪; stderr tail: {}",
            READINESS_TIMEOUT,
            tail(&stderr_path, 2000)
        ));
    };

    // pane（daemon 托管的唯一 headless 会话）。
    let pane = match ipc.request(IpcRequest::ListSessions).await {
        Ok(IpcResponse::Panes { panes }) => match panes.into_iter().next() {
            Some(pane) => pane,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
                return Err("daemon 无会话 pane".to_string());
            }
        },
        Ok(other) => {
            let _ = child.kill();
            let _ = child.wait();
            cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
            return Err(format!("expected Panes, got {other:?}"));
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
            return Err(format!("ListSessions: {e}"));
        }
    };

    let platform = if cfg!(unix) {
        "unix (/proc/<pid>/status VmRSS/VmHWM)".to_owned()
    } else {
        "windows (powershell Get-Process WorkingSet64, best-effort)".to_owned()
    };
    let pid = child.id();
    Ok(DaemonHandles {
        child,
        ipc,
        socket_path,
        socket_dir,
        temp_files,
        pid,
        platform,
        pane,
    })
}

// ---------------------------------------------------------------------------
// T8：环满内存重测（D11）——大输出命令填帽 + 溢出，RSS < 100 MB 门禁
// ---------------------------------------------------------------------------

/// T8：环满等待（marker 可见性）超时——shell 顺序产出全部注入（32 MiB 经
/// ConPTY/PTY 可能慢）；有界，超时 = 诚实失败。
const RING_FULL_TIMEOUT: Duration = Duration::from_secs(240);
/// 环满证明后的沉降。
const RING_FULL_SETTLE: Duration = Duration::from_secs(2);
/// marker 轮询间隔——**诚实说明**：`read_lines` 即使 range 小也全环复制 +
/// 全行切分（持 store 锁 20–60ms@满环）；轮询过密会饿死 collector（同锁）
/// → bus Lagged 丢事件 → 环填不满。1s 间隔 = 读侧锁占空比 ~5%（T2 读路径
/// 全行物化为交接候选——T8 只规避不修）。
const RING_FULL_POLL: Duration = Duration::from_secs(1);
/// ring 帽（config 默认 8 MiB/pane——环满证明的界）。
const RING_CAP_BYTES: u64 = 8 * 1024 * 1024;
/// windows 大输出行长（字节）——长行 echo 免 cmd 每迭代分发开销主导
/// （短行 12B → ~180 KB/s → 32 MiB 超时实证；4000B → 行数 ÷333）。
/// **平台中性声明**：`cfg!(windows)` 是运行时宏（两臂均编译）——const 必须
/// 全平台存在（WSL 腿 E0425 教训）。
const WIN_ECHO_LINE: u64 = 4000;

/// T8：环满内存重测（D11）——大输出命令填帽（8 MiB/pane）+ 溢出，
/// RSS < 100 MB 门禁。
///
/// # 环满证明（事件驱动，非时间驱动）
///
/// 直接轮询 `truncated` 有歧义：IPC 侧 `truncated` = store 淘汰 **OR** 行预算
/// 封顶（1 MiB）OR range 超出——环填充 1–8 MiB 窗口内行预算可先于淘汰置位。
/// 本 harness 用 **marker 顺序证明 + 淘汰探针**：
///
/// 1. 注入全部大输出命令后追加 `echo RINGFULL-MARKER-<nonce>`（唯一标记）；
/// 2. shell 顺序执行（单交互 shell 逐行处理）→ marker 的**命令输出行**
///    （`RINGFULL-MARKER-<nonce>` 独立成行；**整行精确匹配**，排除 bash 规范
///    模式对输入行 `echo RINGFULL-MARKER-…` 的回显——回显行含同一子串但非
///    整行相等）出现 ⇒ shell 已执行到 marker ⇒ 全部前置大输出已产出；
/// 3. 轮询 `ReadScrollback{range: Some(50)}`（末尾 50 行）至 marker 输出行出现；
/// 4. **淘汰探针**：`ReadScrollback{range: Some(1)}`——marker 可见 ⇒
///    available ≥ 1 ⇒ `1 > available` 恒假 ⇒ `truncated ⟺ evicted_bytes > 0`
///    （严格 oracle；行预算不干扰：单行 ≪ 1 MiB）；
/// 5. `ring_full_evicted = Some(探针 truncated)`——淘汰直接证明。
///
/// 注入命令（平台约定同 `run_memory`——PTY 注入经审批 bridge，不变量）：
/// - unix：`head -c {chunk} /dev/zero | tr '\0' 'q' | fold -w 79` → chunk 字节
///   的 79 列文本行（真实 scrollback 行形态；coreutils 管线）；
/// - windows：`for /l %i in (1,1,{n}) do @echo {q×4000}` → chunk 字节的
///   **长行**输出（cmd.exe 交互模式 `%i`；长行免每迭代分发开销主导——
///   短行 12B 实测 ~180 KB/s → 32 MiB 超时；4000B 行 → ConPTY 字节吞吐主导）。
///
/// # Errors
///
/// daemon spawn/就绪失败、注入失败、marker 等待超时、target ≤ 环帽（场景
/// 不成立）——部分完成不报告（诚实失败）。
pub async fn run_memory_ring_full(
    tessd_bin: Option<PathBuf>,
    target_bytes: u64,
    chunk_bytes: Option<u64>,
    sample_every: usize,
) -> Result<MemoryReport, String> {
    if target_bytes <= RING_CAP_BYTES {
        return Err(format!(
            "target_bytes {target_bytes} ≤ 环帽 {RING_CAP_BYTES}——环满场景不成立"
        ));
    }
    let bin = resolve_tessd_bin(tessd_bin)?;
    let mut h = spawn_ready_daemon(&bin).await?;

    // chunk 默认：unix 1 MiB / windows ~180 KiB（cmd for-loop 效率实测折中）。
    let chunk = chunk_bytes.unwrap_or(if cfg!(windows) {
        180 * 1024
    } else {
        1024 * 1024
    });
    let chunk = chunk.max(1024);
    let commands = (target_bytes.saturating_add(chunk - 1) / chunk).max(1) as usize;
    let marker = format!("RINGFULL-MARKER-{}", unique_nonce());

    #[cfg(windows)]
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pid = h.pid;
    let mut samples: Vec<(usize, u64)> = Vec::new();
    let mut hwm_bytes: Option<u64> = None;
    let baseline = match sample_rss(pid) {
        Ok(s) => {
            samples.push((0, s.rss_bytes));
            s.rss_bytes
        }
        Err(e) => {
            h.cleanup();
            return Ok(MemoryReport {
                platform: h.platform.clone(),
                commands_requested: commands,
                commands_executed: None,
                baseline_bytes: None,
                peak_bytes: None,
                steady_bytes: None,
                hwm_bytes: None,
                samples: Vec::new(),
                skipped_reason: Some(format!("RSS 采样不可用: {e}——跳过 ≠ 达标（如实报告）")),
                ring_full_evicted: None,
                notes: vec!["跳过 ≠ 达标：环满内存指标未测量。".to_owned()],
            });
        }
    };

    // -- 注入大输出命令 + marker（审批 bridge——不变量同 run_memory）---------
    let mut drive_result: Result<(), String> = Ok(());
    let injections: Vec<String> = {
        let mut v = Vec::with_capacity(commands + 1);
        for _ in 0..commands {
            v.push(if cfg!(windows) {
                // **长行 echo**（诚实注记：短行 `abcdefghij` 12B/行 → cmd for-loop
                // 每迭代 ~60μs 分发开销主导 → ~180 KB/s → 32 MiB > 240s 超时实证；
                // 长行 4000B/迭代 → 同字节数行数 ÷333 → ConPTY 字节吞吐主导）。
                // n = chunk/4000；每行 "q"×4000 + CRLF（echo 追加）。
                let n = (chunk / WIN_ECHO_LINE).max(1);
                let line = "q".repeat(WIN_ECHO_LINE as usize);
                format!("for /l %i in (1,1,{n}) do @echo {line}")
            } else {
                format!("head -c {chunk} /dev/zero | tr '\\0' 'q' | fold -w 79")
            });
        }
        // marker（唯一 nonce——不与大输出内容冲突；shell 顺序处理 ⇒ 可见 =
        // 全部前置命令已执行）。
        v.push(format!("echo {marker}"));
        v
    };
    for (i, text) in injections.iter().enumerate() {
        let text = if cfg!(windows) {
            format!("{text}\r")
        } else {
            format!("{text}\n")
        };
        match h
            .ipc
            .request(IpcRequest::RequestInjection {
                pane: h.pane.clone(),
                text,
            })
            .await
        {
            Ok(IpcResponse::ApprovalCreated { id }) => {
                if let Err(e) = h
                    .ipc
                    .request(IpcRequest::ResolveApproval {
                        id,
                        decision: ApprovalDecision::Approve,
                    })
                    .await
                {
                    drive_result = Err(format!("resolve {id}: {e}"));
                    break;
                }
            }
            Ok(other) => {
                drive_result = Err(format!(
                    "注入 #{i}: expected ApprovalCreated, got {other:?}"
                ));
                break;
            }
            Err(e) => {
                drive_result = Err(format!("注入 #{i}: RequestInjection: {e}"));
                break;
            }
        }
        // 注入阶段采样（IPC 快——近基线；环填充相采样在 marker 等待循环）。
        if (i + 1) % sample_every.max(1) == 0
            && let Ok(s) = sample_rss(pid)
        {
            hwm_bytes = s.hwm_bytes.or(hwm_bytes);
            samples.push((i + 1, s.rss_bytes));
        }
    }

    // -- 环满等待：marker 可见性（顺序证明）+ 填充相 RSS 采样 ----------------
    // 标签注：等待相采样标签 = commands+1 起（时序序——峰值才是门禁对象）。
    let mut marker_seen = false;
    let mut marker_lines = 0usize;
    let mut marker_truncated = false;
    if drive_result.is_ok() {
        let deadline = Instant::now() + RING_FULL_TIMEOUT;
        let mut poll = 0usize;
        while Instant::now() < deadline {
            match h
                .ipc
                .request(IpcRequest::ReadScrollback {
                    pane: h.pane.clone(),
                    range: Some(50),
                })
                .await
            {
                Ok(IpcResponse::Scrollback { lines, truncated }) => {
                    marker_lines = lines.len();
                    marker_truncated = truncated;
                    // **整行精确匹配**（非子串）：交互式 shell（bash 规范模式
                    // ECHO）会把注入的输入行原样回显——`echo RINGFULL-MARKER-x`
                    // 回显行也 *包含* marker 子串，子串匹配会在注入瞬间（shell
                    // 尚未产出大输出）误判 marker 可见 → 顺序证明失效（WSL 腿
                    // 实证：lines=33 全为回显、evicted=0）。精确匹配只认 marker
                    // 的**命令输出行**（`RINGFULL-MARKER-x` 独立成行）⇒ shell
                    // 确已执行到 marker 命令 ⇒ 全部前置大输出已产出。无回显平台
                    // （cmd/ConPTY）输出行亦精确命中——两平台一致。
                    if lines.iter().any(|l| l.trim() == marker.as_str()) {
                        marker_seen = true;
                        break;
                    }
                }
                Ok(other) => {
                    drive_result = Err(format!(
                        "ReadScrollback: expected Scrollback, got {other:?}"
                    ));
                    break;
                }
                Err(e) => {
                    drive_result = Err(format!("ReadScrollback: {e}"));
                    break;
                }
            }
            poll += 1;
            // 填充相采样（每 10 poll ≈ 10s——环填充是 RSS 峰值窗口）。
            if poll.is_multiple_of(10)
                && let Ok(s) = sample_rss(pid)
            {
                hwm_bytes = s.hwm_bytes.or(hwm_bytes);
                samples.push((commands + 1 + poll / 10, s.rss_bytes));
            }
            tokio::time::sleep(RING_FULL_POLL).await;
        }
        if !marker_seen && drive_result.is_ok() {
            drive_result = Err(format!(
                "marker 在 {:?} 内不可见——shell 未完成全部注入产出（场景未满足）",
                RING_FULL_TIMEOUT
            ));
        }
    }

    // -- 淘汰探针：range=1 读取（严格 oracle）--------------------------------
    // marker 可见 ⇒ available ≥ 1 ⇒ `1 > available` 恒假 ⇒ truncated ⟺
    // evicted_bytes > 0（行预算不干扰：单行 ≪ 1 MiB）。比 marker 响应的
    // truncated 更严格（后者 range=50 条件在 available < 50 时可误触发）。
    let mut probe_evicted: Option<bool> = None;
    if marker_seen && drive_result.is_ok() {
        match h
            .ipc
            .request(IpcRequest::ReadScrollback {
                pane: h.pane.clone(),
                range: Some(1),
            })
            .await
        {
            Ok(IpcResponse::Scrollback { truncated, .. }) => probe_evicted = Some(truncated),
            Ok(other) => {
                drive_result = Err(format!("淘汰探针: expected Scrollback, got {other:?}"));
            }
            Err(e) => {
                drive_result = Err(format!("淘汰探针: {e}"));
            }
        }
    }

    // 环满判定：marker 可见（顺序：全部大输出已摄入）+ 探针 truncated
    // （⟺ evicted_bytes > 0：淘汰直接证明）。
    let ring_full_evicted = match (marker_seen, probe_evicted) {
        (true, Some(p)) => Some(p),
        (true, None) => None, // 探针失败（drive_result 已记录）
        _ => None,
    };

    // -- 沉降 + 稳态采样 ------------------------------------------------------
    tokio::time::sleep(RING_FULL_SETTLE).await;
    let steady = sample_rss(pid).ok();
    if let Some(s) = &steady {
        hwm_bytes = s.hwm_bytes.or(hwm_bytes);
        samples.push((usize::MAX, s.rss_bytes));
    }
    let peak_bytes = samples.iter().map(|(_, b)| *b).max();

    let platform = h.platform.clone();
    h.cleanup();
    if let Err(e) = drive_result {
        return Err(format!("驱动失败（部分测量不报告）: {e}"));
    }

    Ok(MemoryReport {
        platform,
        commands_requested: commands,
        // 逐命令执行未单独侧证（本场景无 proof 文件）；执行与顺序由 marker
        // 可见性 + 环满判定证明（见 notes）。
        commands_executed: None,
        baseline_bytes: Some(baseline),
        peak_bytes,
        steady_bytes: steady.map(|s| s.rss_bytes),
        hwm_bytes,
        samples,
        skipped_reason: None,
        ring_full_evicted,
        notes: vec![
            format!(
                "环满场景：注入 {commands} 大输出命令 × ~{} KiB = {} MiB 目标（> {} MiB/pane \
                 帽）+ 1 marker 命令。",
                chunk / 1024,
                target_bytes as f64 / 1048576.0,
                RING_CAP_BYTES / 1024 / 1024
            ),
            format!(
                "环满证明 = marker 顺序证明 + 淘汰探针：shell 顺序处理注入 → marker 的\
                 **命令输出行**（整行精确匹配，排除 bash 对输入行的回显）可见时全部前置\
                 大输出已产出；淘汰探针 = ReadScrollback{{range:1}}（marker 可见 ⇒ \
                 available ≥ 1 ⇒ range 条件恒假 ⇒ truncated ⟺ evicted_bytes > 0 严格）→ \
                 探针 truncated={probe_evicted:?}。marker 响应诊断：lines={marker_lines} \
                 truncated={marker_truncated}。"
            ),
            "逐命令执行未单独侧证（commands_executed=None 如实）；执行证明 = marker 输出行 \
             可见 + 淘汰探针（evicted > 0 物理要求 ≥8 MiB 摄入）。"
                .to_owned(),
            "采样标签：0 = 基线；1..commands = 注入相；commands+1 起 = 环填充相（峰值窗口）；\
             usize::MAX = 稳态。shell 进程内存不计入 tessd RSS（指标对象 = daemon 进程）；\
             单 pane 场景全局帽（64 MiB）不触发。"
                .to_owned(),
            "注入仅经审批 bridge；终止 = SIGKILL（临时 harness 进程）。".to_owned(),
            "T2 交接发现（只测不修）：`read_lines` 即使 range 小也全环复制 + 全行切分（满环 \
             20–60ms 持锁）——高频读客户端可饿死 collector（同锁 → bus Lagged 丢事件 → \
             环填不满；本 harness 首轮 10 MiB/200ms 轮询实测 evicted=0 即此因）。候选：\
             尾部反向切分免全行物化，或读路径无锁快照。"
                .to_owned(),
        ],
    })
}
