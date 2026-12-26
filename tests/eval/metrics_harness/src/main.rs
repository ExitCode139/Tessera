//! `metrics-harness` — Phase 0 退出标准指标 harness（Task 10 Step 3 入口）。
//!
//! 子命令：`accuracy` / `latency` / `memory` / `eval-selftest` / `all`。
//! 退出码：0 = 全部已测指标达标（或跳过并注明）；1 = 任一基线阈值未达
//! （如实报告，不弱化阈值——Step 3 明文）。T6 退出标准（设计文档 §8:327）：
//! 识别准确率 ≥95% **含 fish**——accuracy 门禁阈值自 Phase 0 基线 90% 提至
//! 95%（fish/PowerShell 语料条目计入该数字；per-shell 分解单列输出）。

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use metrics_harness::{ab, accuracy, eval, eventbus, latency, memory};
use tessd::agent_host::AgentCli;

#[derive(Parser)]
#[command(
    name = "metrics-harness",
    version,
    about = "Phase 0 退出标准指标 harness（Task 10）"
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 指标 1：命令块识别准确率（tests/eval/command_sequences/*.json）。
    Accuracy {
        /// 语料目录（默认 = 本包同级 `tests/eval/command_sequences`）。
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
    },
    /// 指标 2：MCP 往返 P95（3 工具 × N 次，进程内全链路）。
    Latency {
        /// 每工具测量调用次数（退出标准 N≥100）。
        #[arg(long, default_value_t = 100)]
        calls: usize,
        /// 每工具预热次数（不计入统计）。
        #[arg(long, default_value_t = 3)]
        warmup: usize,
    },
    /// 指标 3：tessd 内存（真实 daemon，1000 命令 scrollback 场景）。
    Memory {
        /// 驱动命令数。
        #[arg(long, default_value_t = 1000)]
        commands: usize,
        /// tessd 二进制（默认 = 本二进制同目录 target/<profile>/tessd）。
        #[arg(long)]
        tessd_bin: Option<PathBuf>,
        /// 每 N 条命令采样一次 RSS。
        #[arg(long, default_value_t = 50)]
        sample_every: usize,
    },
    /// T8：环满内存重测（D11）——大输出命令填帽（8 MiB/pane）+ 溢出，
    /// RSS < 100 MB 门禁；环满经 ReadScrollback `truncated` 直接证明。
    RingFull {
        /// 注入目标字节数（默认 32 MiB——> 8 MiB/pane 帽 4 倍）。
        #[arg(long, default_value_t = 32 * 1024 * 1024)]
        target_bytes: u64,
        /// tessd 二进制（默认 = 本二进制同目录 target/<profile>/tessd）。
        #[arg(long)]
        tessd_bin: Option<PathBuf>,
        /// 每 chunk 字节（None = 平台默认：unix 1 MiB / windows ~180 KiB）。
        #[arg(long)]
        chunk_bytes: Option<u64>,
        /// 每 N 条命令采样一次 RSS（默认 3）。
        #[arg(long, default_value_t = 3)]
        sample_every: usize,
    },
    /// 评测集 v0：mock-agent 自测（机制证明；无 live agent——Phase 1 范围）。
    EvalSelftest,
    /// T8：事件总线 harness（注入→回流 P95 < 100 ms 门禁 + 特征化）。
    Eventbus {
        /// 门禁测量次数（publish→recv；默认 1000）。
        #[arg(long, default_value_t = 1000)]
        calls: usize,
        /// ring 回流特征化次数（publish→collector→read_lines；默认 200）。
        #[arg(long, default_value_t = 200)]
        ring_calls: usize,
        /// 大事件摄入特征化（MiB；0 = 跳过；默认 100——T2 热点 ~92M pop_front）。
        #[arg(long, default_value_t = 100)]
        large_event_mb: u64,
    },
    /// T8：A/B 校准（双臂实跑——真实 agent 经 ACP；退出标准）。
    Ab {
        /// 语料目录（默认 = 本包同级 `tests/eval/ab_corpus`）。
        #[arg(long)]
        corpus_dir: Option<PathBuf>,
        /// 参跑 agent（逗号分隔：`pi-acp` / `opencode`；默认两者）。
        #[arg(long, value_delimiter = ',', default_value = "pi-acp,opencode")]
        agents: Vec<String>,
        /// 单 prompt 超时秒数（默认 120；超时 = 诚实 miss）。
        #[arg(long, default_value_t = 120)]
        prompt_timeout_secs: u64,
        /// spawn/initialize/new_session 超时秒数（默认 90）。
        #[arg(long, default_value_t = 90)]
        startup_timeout_secs: u64,
        /// 结果 JSON 落盘路径（可缺省）。
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 全部指标（accuracy + latency + eval-selftest + memory）。
    All {
        #[arg(long, default_value_t = 100)]
        calls: usize,
        #[arg(long, default_value_t = 3)]
        warmup: usize,
        #[arg(long, default_value_t = 1000)]
        commands: usize,
    },
}

/// 默认语料目录：本包 manifest 同级的 command_sequences（编译期钉扎，
/// 与 corpus.rs 生成器同 trick——运行目录无关）。
fn default_corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../command_sequences")
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Cmd::Accuracy { corpus_dir } => {
            let dir = corpus_dir.unwrap_or_else(default_corpus_dir);
            accuracy_cmd(&dir)
        }
        Cmd::Latency { calls, warmup } => latency_cmd(calls, warmup).await,
        Cmd::Memory {
            commands,
            tessd_bin,
            sample_every,
        } => memory_cmd(commands, tessd_bin, sample_every).await,
        Cmd::RingFull {
            target_bytes,
            tessd_bin,
            chunk_bytes,
            sample_every,
        } => ring_full_cmd(target_bytes, tessd_bin, chunk_bytes, sample_every).await,
        Cmd::EvalSelftest => eval_selftest_cmd(),
        Cmd::Eventbus {
            calls,
            ring_calls,
            large_event_mb,
        } => eventbus_cmd(calls, ring_calls, large_event_mb).await,
        Cmd::Ab {
            corpus_dir,
            agents,
            prompt_timeout_secs,
            startup_timeout_secs,
            out,
        } => {
            ab_cmd(
                corpus_dir,
                agents,
                prompt_timeout_secs,
                startup_timeout_secs,
                out,
            )
            .await
        }
        Cmd::All {
            calls,
            warmup,
            commands,
        } => {
            let ok = |code: ExitCode| code == ExitCode::SUCCESS;
            let mut pass = ok(accuracy_cmd(&default_corpus_dir()));
            pass &= ok(latency_cmd(calls, warmup).await);
            pass &= ok(eval_selftest_cmd());
            pass &= ok(memory_cmd(commands, None, 50).await);
            // T8：环满重测（退出标准：ring-full < 100 MB）。
            pass &= ok(ring_full_cmd(32 * 1024 * 1024, None, None, 3).await);
            if pass {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// 字节 → "N.N MB"（报告可读性）。
fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
}

fn accuracy_cmd(dir: &Path) -> ExitCode {
    println!("== 指标 1：命令块识别准确率 ==");
    println!("语料目录：{}", dir.display());
    let entries = match accuracy::load_corpus(dir) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("语料加载失败: {e}");
            return ExitCode::FAILURE;
        }
    };
    let report = accuracy::evaluate(&entries);

    println!(
        "条目: {} | 期望块: {} | 实际块: {}",
        report.entries, report.expected_blocks, report.actual_blocks
    );
    println!(
        "块数命中率: {:.1}% ({}/{})",
        report.count_hit_rate() * 100.0,
        report.count_hit_entries,
        report.entries
    );
    println!(
        "字段命中率（分母 = 期望块 {}）: command {:.1}% | cwd {:.1}% | exit_code {:.1}% | structured {:.1}%",
        report.expected_blocks,
        report.field_hit_rate(report.field_hits.command) * 100.0,
        report.field_hit_rate(report.field_hits.cwd) * 100.0,
        report.field_hit_rate(report.field_hits.exit_code) * 100.0,
        report.field_hit_rate(report.field_hits.structured) * 100.0,
    );
    println!(
        "ENTRY accuracy: {:.1}% ({}/{})",
        report.entry_accuracy() * 100.0,
        report.correct_entries,
        report.entries
    );
    println!(
        "BLOCK accuracy: {:.1}% ({}/{})",
        report.block_accuracy() * 100.0,
        report.correct_blocks,
        report.expected_blocks
    );

    // per-shell 分解（T6）：条目维度（条目数 | 正确条目数）——fish/
    // PowerShell 识别质量单列可见（§8:327 口径含 fish）。
    println!("per-shell breakdown（entries | correct）:");
    for (name, stats) in &report.per_shell {
        println!("  {name:<14} {} | {}", stats.entries, stats.correct);
    }

    // T6 退出标准（§8:327）：≥95% 含 fish——门禁阈值自 Phase 0 基线 90%
    // 提至 95%。fish/PowerShell 条目在语料内即计入该数字；per-shell 分解
    // 如实输出（分解不单独门禁——口径为总体）。
    let entry = report.entry_accuracy();
    println!(
        "判定（T6 退出标准 ≥95%，§8:327 含 fish；Phase 0 基线 ≥90% 已覆盖）: {}",
        if entry >= 0.95 {
            "PASS"
        } else {
            "FAIL（如实）"
        }
    );

    for mismatch in &report.mismatches {
        println!("  MISMATCH {mismatch}");
    }
    println!(
        "交叉验证：同源语料须与 corpus_identification_accuracy 一致 \
         （cargo test -p context --test corpus -- --nocapture）"
    );

    if entry >= 0.95 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn latency_cmd(calls: usize, warmup: usize) -> ExitCode {
    println!("== 指标 2：MCP 往返 P95 ==");
    match latency::run_latency(calls, warmup).await {
        Err(e) => {
            eprintln!("latency harness 失败: {e}");
            ExitCode::FAILURE
        }
        Ok(report) => {
            for t in &report.tools {
                println!(
                    "{}: N={} | min {:.2} ms | 中位数 {:.2} ms | P95 {:.2} ms | max {:.2} ms | 判定(<{} ms): {}",
                    t.tool,
                    t.calls,
                    t.min_ms,
                    t.median_ms,
                    t.p95_ms,
                    t.max_ms,
                    report.threshold_ms,
                    if t.p95_ms < report.threshold_ms {
                        "PASS"
                    } else {
                        "FAIL（如实）"
                    }
                );
            }
            for note in &report.notes {
                println!("注: {note}");
            }
            println!(
                "传输拓扑: rmcp 客户端 → duplex（进程内）→ rmcp server（run_mcp_server_on）→ IpcClient → 真实 socket → IpcServer → mock 后端；"
            );
            println!(
                "  真实部署另含 agent↔tessd mcp stdio 进程边界（未计入——保守外推）；send_input 后端为 mock（真实 shell 写入未计入）。"
            );
            println!("  read_scrollback = Phase 0 结构化错误（R17）——错误响应也是有效往返，照计。");
            println!("  send_input pending：每次测量后经审批 bridge resolve（计时窗口外）。");
            if report.all_pass() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn memory_cmd(commands: usize, tessd_bin: Option<PathBuf>, sample_every: usize) -> ExitCode {
    println!(
        "== 指标 3：tessd 内存（{} 命令 scrollback 场景）==",
        commands
    );
    match memory::run_memory(commands, tessd_bin, sample_every).await {
        Err(e) => {
            eprintln!("memory harness 失败: {e}");
            ExitCode::FAILURE
        }
        Ok(report) => {
            println!("平台: {}", report.platform);
            if let Some(reason) = &report.skipped_reason {
                println!("SKIPPED（如实报告）: {reason}");
                for note in &report.notes {
                    println!("注: {note}");
                }
                // 跳过 ≠ 失败（简报明文允许 windows 记录跳过）。
                return ExitCode::SUCCESS;
            }
            println!(
                "命令: 请求 {} / 执行 {}（proof 文件行数侧证）",
                report.commands_requested,
                report
                    .commands_executed
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "?".to_owned())
            );
            println!(
                "RSS: 基线 {} | 峰值 {} | 稳态 {}",
                report
                    .baseline_bytes
                    .map(fmt_mb)
                    .unwrap_or_else(|| "?".to_owned()),
                report
                    .peak_bytes
                    .map(fmt_mb)
                    .unwrap_or_else(|| "?".to_owned()),
                report
                    .steady_bytes
                    .map(fmt_mb)
                    .unwrap_or_else(|| "?".to_owned()),
            );
            if let Some(hwm) = report.hwm_bytes {
                println!("VmHWM（内核观测峰值，交叉验证）: {}", fmt_mb(hwm));
            }
            println!(
                "采样序列（命令# → RSS）: {:?}",
                report
                    .samples
                    .iter()
                    .map(|(cmd, b)| (*cmd, fmt_mb(*b)))
                    .collect::<Vec<_>>()
            );
            match report.pass() {
                Some(true) => println!("判定（< 100 MB）: PASS"),
                Some(false) => println!("判定（< 100 MB）: FAIL（如实）"),
                None => println!("判定（< 100 MB）: 无测量"),
            }
            for note in &report.notes {
                println!("注: {note}");
            }
            match report.pass() {
                Some(true) => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            }
        }
    }
}

/// T8：环满内存重测子命令（D11）——大输出命令填帽 + 溢出，RSS < 100 MB。
async fn ring_full_cmd(
    target_bytes: u64,
    tessd_bin: Option<PathBuf>,
    chunk_bytes: Option<u64>,
    sample_every: usize,
) -> ExitCode {
    println!(
        "== T8：环满内存重测（D11；目标 {} MiB 注入 > 8 MiB/pane 帽）==",
        target_bytes / 1024 / 1024
    );
    match memory::run_memory_ring_full(tessd_bin, target_bytes, chunk_bytes, sample_every).await {
        Err(e) => {
            eprintln!("ring-full harness 失败: {e}");
            ExitCode::FAILURE
        }
        Ok(report) => {
            println!("平台: {}", report.platform);
            if let Some(reason) = &report.skipped_reason {
                println!("SKIPPED（如实报告）: {reason}");
                for note in &report.notes {
                    println!("注: {note}");
                }
                // 跳过 ≠ 失败（简报明文允许 windows 记录跳过）。
                return ExitCode::SUCCESS;
            }
            println!(
                "命令: 请求 {}（大输出注入；每命令一条）",
                report.commands_requested
            );
            println!(
                "RSS: 基线 {} | 峰值 {} | 稳态 {}",
                report
                    .baseline_bytes
                    .map(fmt_mb)
                    .unwrap_or_else(|| "?".to_owned()),
                report
                    .peak_bytes
                    .map(fmt_mb)
                    .unwrap_or_else(|| "?".to_owned()),
                report
                    .steady_bytes
                    .map(fmt_mb)
                    .unwrap_or_else(|| "?".to_owned()),
            );
            if let Some(hwm) = report.hwm_bytes {
                println!("VmHWM（内核观测峰值，交叉验证）: {}", fmt_mb(hwm));
            }
            println!(
                "采样序列（命令# → RSS）: {:?}",
                report
                    .samples
                    .iter()
                    .map(|(cmd, b)| (*cmd, fmt_mb(*b)))
                    .collect::<Vec<_>>()
            );
            match report.ring_full_evicted {
                Some(true) => println!(
                    "环满证明: marker 可见（顺序证明）+ 淘汰探针 truncated → 淘汰直接证明 ✓"
                ),
                Some(false) => {
                    println!("环满证明: marker 可见但探针无淘汰（环未满）——场景未满足（如实）")
                }
                None => println!("环满证明: 未测（跳过/失败路径）"),
            }
            match report.pass() {
                Some(true) => println!("判定（< 100 MB）: PASS"),
                Some(false) => println!("判定（< 100 MB）: FAIL（如实）"),
                None => println!("判定（< 100 MB）: 无测量"),
            }
            for note in &report.notes {
                println!("注: {note}");
            }
            match report.pass() {
                Some(true) => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn eval_selftest_cmd() -> ExitCode {
    println!("== 评测集 v0：mock-agent 自测 ==");
    let report = eval::run_selftest();
    println!(
        "条目: {} | 命中: {} | 命中率: {:.1}%",
        report.entries,
        report.hits,
        report.hit_rate() * 100.0
    );
    for miss in &report.misses {
        println!("  MISS {miss}");
    }
    println!("注: mock agent = 确定性启发式 stub（机制证明，非智能声明）；100% 命中是构造使然。");
    println!(
        "≥80% 北极星（设计文档 §8）适用于真实 agent——Phase 1 校准（R18：Pi+strata 本地可用）；Phase 0 无 live agent A/B（范围防线）。"
    );
    // 机制门禁：条目数符合计划（10–20）且 mock 全命中（构造使然——miss = 数据/机制 bug）。
    if report.entries >= 10 && report.misses.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// T8：事件总线 harness 子命令（注入→回流 P95 < 100 ms 门禁 + 特征化）。
async fn eventbus_cmd(calls: usize, ring_calls: usize, large_event_mb: u64) -> ExitCode {
    println!(
        "== T8：事件总线 harness（注入→事件回流 P95 < {} ms）==",
        eventbus::P95_THRESHOLD_MS
    );
    match eventbus::run_eventbus(calls, ring_calls, large_event_mb).await {
        Err(e) => {
            eprintln!("eventbus harness 失败: {e}");
            ExitCode::FAILURE
        }
        Ok(report) => {
            println!(
                "门禁：N={} | P50 {:.3} ms | P95 {:.3} ms | max {:.3} ms | 判定(<{} ms): {}",
                report.samples,
                report.recv_p50_ms,
                report.recv_p95_ms,
                report.recv_max_ms,
                eventbus::P95_THRESHOLD_MS,
                if report.pass {
                    "PASS"
                } else {
                    "FAIL（如实）"
                }
            );
            if let Some(ring_p95) = report.ring_p95_ms {
                println!(
                    "特征化 ring 回流（T2 全路径）：P95 {:.3} ms（publish→collector→read_lines）",
                    ring_p95
                );
            }
            println!(
                "特征化 Lagged 突发：发布 {} / 收到 {} / 丢弃 {}（fire-and-forget 语义）",
                report.lagged.published, report.lagged.received, report.lagged.dropped
            );
            if let Some(le) = &report.large_event {
                println!(
                    "特征化大事件摄入：{:.0} MiB → {:.1} ms（T2 热点——详见注）",
                    le.event_bytes as f64 / 1048576.0,
                    le.ingest_ms
                );
            }
            if let Some(rs) = &report.repo_scan {
                println!(
                    "特征化仓库扫描（T3）：{} files / {} symbols / {:.1} ms",
                    rs.files, rs.symbols, rs.full_scan_ms
                );
            }
            for note in &report.notes {
                println!("注: {note}");
            }
            if report.pass {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// T8：A/B 校准子命令（双臂实跑——真实 agent 经 ACP；退出标准）。
/// exit 契约：0 = 门通过（pooled ≥80% 且 Δ ≥20pp）；1 = 未达（诚实）或运行失败。
async fn ab_cmd(
    corpus_dir: Option<PathBuf>,
    agents: Vec<String>,
    prompt_timeout_secs: u64,
    startup_timeout_secs: u64,
    out: Option<PathBuf>,
) -> ExitCode {
    println!("== T8：A/B 校准（退出标准）==");
    let mut parsed = Vec::new();
    for spec in &agents {
        match AgentCli::parse(spec) {
            Ok(cli) => parsed.push(cli),
            Err(e) => {
                eprintln!("agent spec 无效 '{spec}': {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    let config = ab::AbConfig {
        corpus_dir: corpus_dir
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ab_corpus")),
        agents: parsed,
        prompt_timeout: std::time::Duration::from_secs(prompt_timeout_secs),
        startup_timeout: std::time::Duration::from_secs(startup_timeout_secs),
        json_out: out.clone(),
    };
    println!(
        "agent: {} | prompt 超时 {}s | 启动超时 {}s",
        agents.join(", "),
        prompt_timeout_secs,
        startup_timeout_secs
    );
    match ab::run_ab(&config).await {
        Err(e) => {
            eprintln!("A/B harness 失败: {e}");
            ExitCode::FAILURE
        }
        Ok(report) => {
            print!("{}", ab::render_report(&report));
            if let Some(path) = &out {
                let value = ab::report_to_json(&report);
                match serde_json::to_string_pretty(&value) {
                    Ok(text) => {
                        if let Err(e) = std::fs::write(path, text) {
                            eprintln!("JSON 落盘失败: {e}");
                        } else {
                            println!("JSON 已写入: {}", path.display());
                        }
                    }
                    Err(e) => eprintln!("JSON 序列化失败: {e}"),
                }
            }
            if report.gate_pass {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
