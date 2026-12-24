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
//! **诚实机制说明**：Phase 0 tessd 不缓冲 scrollback（EventBus 无订阅者，
//! T9 已知限制）→ 平坦 RSS 是**有效发现**而非缺陷；"实测值非架构保证"。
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
    let nonce = unique_nonce();
    let (socket_path, socket_dir) = socket_paths(&nonce)?;
    let audit_path = std::env::temp_dir().join(format!("tessera-mem-audit-{nonce}.jsonl"));
    let proof_path = std::env::temp_dir().join(format!("tessera-mem-proof-{nonce}.txt"));
    let stderr_path = std::env::temp_dir().join(format!("tessera-mem-stderr-{nonce}.log"));
    let temp_files = [audit_path.clone(), proof_path.clone(), stderr_path.clone()];

    // -- spawn 真实 daemon（--allow-injection = 注入门控唯一来源，§9.5）-----
    let stderr_file =
        std::fs::File::create(&stderr_path).map_err(|e| format!("create stderr log: {e}"))?;
    let mut child = std::process::Command::new(&bin)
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

    // -- 就绪探测：connect + Hello（daemon_ipc.rs 预热握手同模式）-----------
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
                cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
                return Err(format!(
                    "tessd 提前退出: {status}; stderr tail: {}",
                    tail(&stderr_path, 2000)
                ));
            }
            Ok(None) => {}
            Err(e) => {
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

    // -- pane（daemon 托管的唯一 headless 会话）-----------------------------
    let pane = match ipc.request(IpcRequest::ListSessions).await {
        Ok(IpcResponse::Panes { panes }) => match panes.into_iter().next() {
            Some(pane) => pane,
            None => {
                shutdown(&mut child);
                cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
                return Err("daemon 无会话 pane".to_string());
            }
        },
        Ok(other) => {
            shutdown(&mut child);
            cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
            return Err(format!("expected Panes, got {other:?}"));
        }
        Err(e) => {
            shutdown(&mut child);
            cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
            return Err(format!("ListSessions: {e}"));
        }
    };

    // -- 基线采样（windows 采样不可用 → 记录跳过，简报允许路径）-------------
    // windows：ConPTY 输入处理稳定等待（回归测试同模式——DSR 应答极快，
    // 但首条注入前留沉降时间；unix 无此竞态）。
    #[cfg(windows)]
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pid = child.id();
    let mut samples: Vec<(usize, u64)> = Vec::new();
    let mut hwm_bytes: Option<u64> = None;
    let baseline = match sample_rss(pid) {
        Ok(s) => {
            // VmHWM 不在此采（基线峰值无意义）——循环/稳态采样更新为内核峰值。
            samples.push((0, s.rss_bytes));
            s.rss_bytes
        }
        Err(e) => {
            shutdown(&mut child);
            cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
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
        match ipc
            .request(IpcRequest::RequestInjection {
                pane: pane.clone(),
                text,
            })
            .await
        {
            Ok(IpcResponse::ApprovalCreated { id }) => {
                if let Err(e) = ipc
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

    shutdown(&mut child);
    if let Err(e) = drive_result {
        cleanup(&socket_path, socket_dir.as_deref(), &temp_files);
        return Err(format!("驱动失败（部分测量不报告）: {e}"));
    }
    cleanup(&socket_path, socket_dir.as_deref(), &temp_files);

    let platform = if cfg!(unix) {
        "unix (/proc/<pid>/status VmRSS/VmHWM)".to_owned()
    } else {
        "windows (powershell Get-Process WorkingSet64, best-effort)".to_owned()
    };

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
        notes: {
            let mut notes = vec![
                "诚实机制：Phase 0 tessd 不缓冲 scrollback（EventBus 无订阅者，T9 已知限制）——平坦 RSS 是有效发现而非缺陷；实测值非架构保证。".to_owned(),
                "shell 进程（bash/dash/cmd.exe）为独立 PID——其内存不计入 tessd RSS（指标对象 = tessd 进程）。".to_owned(),
                "执行证明 = proof 文件行数（注入文本重定向 echo 输出到盘）；Phase 0 无 scrollback 回读通道（R17），执行不可经 MCP 观测。".to_owned(),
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
