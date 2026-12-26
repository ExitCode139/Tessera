//! T8 Step 4：事件总线 harness——注入→事件回流 P95 < 100 ms（退出标准门禁）
//! + 三项特征化测量（ring 回流 / Lagged 突发 / 大事件摄入 / 仓库扫描）。
//!
//! # 门禁口径（brief：「事件总线 harness：注入→事件回流计时 P95 <100ms」）
//!
//! `bus.publish` → 订阅者 `rx.recv()` 返回该事件 = 「事件回流」字面口径。
//! 进程内真实 [`EventBus`]（tokio broadcast）——**诚实说明**：真实部署另含
//! PTY 后端产生事件的耗时（shell 输出节奏，非总线职责——未计入；总线测量
//! 对象 = 发布→分发 hop 本身）。
//!
//! # 特征化（测量并报告，不门禁——T2/T3 交接发现）
//!
//! 1. **ring 回流**（T2 全路径）：publish → collector 摄入 → `read_lines`
//!    可见（轮询 0.5ms 量化）。含 collector 调度 + 增量解析 hop。
//! 2. **Lagged 突发**：容量 256 总线无消费者发布 400 事件 → 溢出丢弃计数
//!    （fire-and-forget 语义钉扎——丢弃 = 永久，truncated 真值表不含此项，
//!    可观测性靠 collector `tracing::warn!`）。
//! 3. **大事件摄入**（T2 热点）：单个 100 MiB `Output` 事件直接 `ingest_event`
//!    （store 热点路径隔离——不经 bus 复制）：per-pane 帽 8 MiB → ~92M 次
//!    `pop_front` 逐字节淘汰（O(evicted) 热点——**T2 bulk-eviction 交接候选**，
//!    T8 只测不修）。
//! 4. **仓库扫描**（T3）：workspace 自身 repo `full_scan` 计时（分块扫描
//!    设计：`scan_next_batch` 批间释放锁——daemon 路径扫描不阻塞 bus；
//!    本测量 = 单轮全扫描耗时特征）。
//!
//! # T4/T5 交接发现（measure-where-cheap——记录不修）
//!
//! - T5 `recent_joints`：`ContextDaemonSource::recent_joints` 查询**全部**
//!   joint（无窗口）——A/B 规模（<100 事件）无碍；大规模会话为窗口化候选。
//! - T4B prompt watchdog：prompt 无硬超时（T4B 继承项 #2 已记录）——A/B
//!   harness 侧以有界超时包裹（超时 = 诚实 miss）。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use session::SessionEvent;
use session::bus::EventBus;
use tessd::scrollback::ScrollbackStore;

use crate::stats;

/// 退出标准阈值：注入→回流 P95 < 100 ms（brief Step 4）。
pub const P95_THRESHOLD_MS: f64 = 100.0;

/// Lagged 突发特征化结果。
#[derive(Debug, Clone)]
pub struct LaggedFinding {
    pub published: usize,
    pub received: usize,
    /// 溢出丢弃事件数（`Lagged(n)` 累计）——fire-and-forget 语义。
    pub dropped: usize,
}

/// 大事件摄入特征化结果（T2 热点）。
#[derive(Debug, Clone)]
pub struct LargeEventFinding {
    pub event_bytes: u64,
    /// `ingest_event` 耗时（ms）——含 ~92M pop_front（100MiB 事件 / 8MiB 帽）。
    pub ingest_ms: f64,
}

/// 仓库扫描特征化结果（T3）。
#[derive(Debug, Clone)]
pub struct RepoScanFinding {
    pub root: String,
    pub files: usize,
    pub symbols: usize,
    pub full_scan_ms: f64,
}

/// 事件总线报告。
#[derive(Debug)]
pub struct EventBusReport {
    pub samples: usize,
    pub recv_p50_ms: f64,
    pub recv_p95_ms: f64,
    pub recv_max_ms: f64,
    /// ring 回流 P95（ms；None = 未测）。
    pub ring_p95_ms: Option<f64>,
    pub lagged: LaggedFinding,
    pub large_event: Option<LargeEventFinding>,
    pub repo_scan: Option<RepoScanFinding>,
    pub notes: Vec<String>,
    /// 门禁判定：recv P95 < 100 ms。
    pub pass: bool,
}

/// 跑事件总线测量：门禁（recv P95）+ 四项特征化。
///
/// # Errors
///
/// ring 回流超时 / 仓库扫描失败（如实报告——部分完成不报告门禁数字）。
pub async fn run_eventbus(
    calls: usize,
    ring_calls: usize,
    large_event_mb: u64,
) -> Result<EventBusReport, String> {
    // ── 1. 门禁：publish → subscriber recv（N 次）─────────────────────────
    let bus = EventBus::new(256);
    let mut rx = bus.subscribe();
    let mut recv_samples: Vec<f64> = Vec::with_capacity(calls);
    for i in 0..calls {
        let bytes = format!("evt-{i}-marker\n");
        let t0 = Instant::now();
        bus.publish(SessionEvent::Output {
            pane: "pane-1".to_owned(),
            bytes: bytes.into_bytes(),
        })
        .map_err(|e| format!("publish #{i}: {e}"))?;
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Ok(_)) => recv_samples.push(t0.elapsed().as_secs_f64() * 1000.0),
            Ok(Err(e)) => return Err(format!("recv #{i}: {e}")),
            Err(_) => return Err(format!("recv #{i} timeout (5s)")),
        }
    }
    let recv_p50 = stats::percentile_ms(&recv_samples, 50.0).unwrap_or(0.0);
    let recv_p95 = stats::percentile_ms(&recv_samples, 95.0).unwrap_or(0.0);
    let recv_max = recv_samples.iter().copied().fold(0.0f64, f64::max);

    // ── 2. ring 回流（T2 全路径：bus → collector → store → read_lines）───
    let bus2 = EventBus::new(256);
    let store = Arc::new(Mutex::new(ScrollbackStore::new(
        8 * 1024 * 1024,
        64 * 1024 * 1024,
    )));
    let collector = tessd::scrollback::spawn_collector(bus2.clone(), Arc::clone(&store), None);
    let mut ring_samples: Vec<f64> = Vec::with_capacity(ring_calls);
    for i in 0..ring_calls {
        let marker = format!("ringevt-{i}-marker");
        let bytes = format!("{marker}\n");
        let t0 = Instant::now();
        bus2.publish(SessionEvent::Output {
            pane: "pane-1".to_owned(),
            bytes: bytes.into_bytes(),
        })
        .map_err(|e| format!("ring publish #{i}: {e}"))?;
        // 轮询至 marker 可见（0.5ms 量化；5s 上界）。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .read_lines("pane-1", None)
                .is_some_and(|r| r.lines.iter().any(|l| l.contains(&marker)));
            if seen {
                ring_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
                break;
            }
            if Instant::now() >= deadline {
                collector.abort();
                return Err(format!("ring visibility #{i} timeout (5s)"));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    collector.abort();
    let ring_p95 = stats::percentile_ms(&ring_samples, 95.0);

    // ── 3. Lagged 突发（容量 256；无消费者发布 400）──────────────────────
    let bus3 = EventBus::new(256);
    let mut rx3 = bus3.subscribe();
    let published = 400usize;
    for i in 0..published {
        let _ = bus3.publish(SessionEvent::Output {
            pane: "pane-1".to_owned(),
            bytes: format!("burst-{i}\n").into_bytes(),
        });
    }
    // 消费：统计收到 + Lagged 丢弃累计。
    let mut received = 0usize;
    let mut dropped = 0usize;
    loop {
        match rx3.recv().await {
            Ok(_) => received += 1,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                dropped += n as usize;
                // 继续消费至关闭。
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
        // 有界：bus3 无 sender 存活（局部）→ 全部 drop 后 Closed 必然到达。
        if received + dropped >= published {
            break;
        }
    }
    let lagged = LaggedFinding {
        published,
        received,
        dropped,
    };

    // ── 4. 大事件摄入（T2 热点：store 直接 ingest，隔离 bus 复制）────────
    let large_event = if large_event_mb > 0 {
        let mut store4 = ScrollbackStore::new(8 * 1024 * 1024, 64 * 1024 * 1024);
        let event_bytes = large_event_mb.saturating_mul(1024 * 1024);
        // 内容：重复模式字节（非压缩敏感——ingest 是字节环操作非压缩）。
        let pattern = b"tessera-large-event-characterization-payload-0123456789";
        let mut bytes = Vec::with_capacity(event_bytes as usize);
        while (bytes.len() as u64) < event_bytes {
            bytes.extend_from_slice(pattern);
        }
        bytes.truncate(event_bytes as usize);
        let t0 = Instant::now();
        store4.ingest_event(&SessionEvent::Output {
            pane: "pane-big".to_owned(),
            bytes,
        });
        let ingest_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Some(LargeEventFinding {
            event_bytes,
            ingest_ms,
        })
    } else {
        None
    };

    // ── 5. 仓库扫描（T3：workspace 自身 repo full_scan 计时）─────────────
    let repo_scan = {
        // CARGO_MANIFEST_DIR = tests/eval/metrics_harness → `../../..` = repo
        // 根（git ls-files 以 cwd 为界——子目录仅列其下文件，root 必须 = 仓库根）。
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        match context::index::RepoIndex::open(&root) {
            Ok(mut index) => {
                let t0 = Instant::now();
                match index.full_scan() {
                    Ok(stats) => Some(RepoScanFinding {
                        root: root.display().to_string(),
                        files: stats.files,
                        symbols: stats.symbols,
                        full_scan_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    }),
                    Err(e) => {
                        eprintln!("repo scan failed (non-fatal, noted): {e}");
                        None
                    }
                }
            }
            Err(e) => {
                eprintln!("repo index open failed (non-fatal, noted): {e}");
                None
            }
        }
    };

    let pass = recv_p95 < P95_THRESHOLD_MS;
    let mut notes = vec![
        "门禁口径 = bus.publish → 订阅者 recv（进程内真实 EventBus）；\
         真实部署另含 PTY 后端事件产生耗时（shell 节奏，非总线职责——未计入）。"
            .to_owned(),
        format!(
            "Lagged 突发：发布 {published} / 容量 256 / 无消费者 → 丢弃 {dropped}\
             （fire-and-forget 语义：丢弃 = 永久；truncated 真值表不含此项，\
             可观测性靠 collector tracing::warn!）。"
        ),
    ];
    if let Some(le) = &large_event {
        notes.push(format!(
            "大事件摄入：{:.0} MiB 事件 → {:.1} ms（per-pane 帽 8 MiB → ~{}M 次 \
             pop_front 逐字节淘汰——O(evicted) 热点；T2 bulk-eviction 交接候选，\
             T8 只测不修）。",
            le.event_bytes as f64 / 1048576.0,
            le.ingest_ms,
            (le.event_bytes.saturating_sub(8 * 1024 * 1024)) / 1_000_000
        ));
    }
    if let Some(rs) = &repo_scan {
        notes.push(format!(
            "仓库扫描（T3 特征化）：{} files / {} symbols / {:.1} ms（分块扫描 \
             设计：scan_next_batch 批间释放锁——daemon 路径扫描不阻塞 bus）。",
            rs.files, rs.symbols, rs.full_scan_ms
        ));
    }
    notes.push(
        "T5 交接发现：recent_joints 查询全部 joint（无窗口）——A/B 规模无碍，\
         大规模会话窗口化候选。T4B：prompt 无硬超时（继承项 #2）——harness \
         侧有界超时包裹（超时 = 诚实 miss）。"
            .to_owned(),
    );

    Ok(EventBusReport {
        samples: calls,
        recv_p50_ms: recv_p50,
        recv_p95_ms: recv_p95,
        recv_max_ms: recv_max,
        ring_p95_ms: ring_p95,
        lagged,
        large_event,
        repo_scan,
        notes,
        pass,
    })
}
