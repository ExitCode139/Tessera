//! Scrollback ring buffer + collector（T2；设计基线 D11/M5，关 R17）。
//!
//! # 数据通路
//!
//! ```text
//! session::bus（Output / CommandBlock / PaneDestroyed）
//!   → spawn_collector（订阅任务，逐事件 ingest）
//!   → ScrollbackStore（per-pane 字节环 + 块索引 + 增量解析态）
//!   → read_scrollback（IPC，经 [`SharedScrollbackStore`] → ScrollbackSource）
//!   → （T3 `--workspace`）完成块经 [`JointFeed`] cwd 前缀过滤 →
//!     context::joint::compose → JointStore → context.joint_events（IPC）
//! ```
//!
//! # 环语义（D11/M5；淘汰语义 Review Focus——本文件钉扎）
//!
//! - **per-pane 帽**（默认 8 MiB，config `--ring-per-pane-bytes`）：环满 →
//!   最旧字节弹出（FIFO）；保留尾部（最新字节）。
//! - **全局帽**（M5：默认 64 MiB，config `--ring-global-bytes`）：总量超额 →
//!   **LRU pane 最旧字节循环淘汰**。LRU 定义（T2 钉扎）：`last_ingest`
//!   （最近一次摄入时刻）**最旧**的 pane 先失去字节——持续产出输出的 pane
//!   保持"新鲜"；淘汰本身不刷新 `last_ingest`（摄入活动新近度，非读取新近度）；
//!   时间戳并列按 pane id 升序 → **较小 pane id 先失去字节**（确定性全序；
//!   内联单测 `lru_tie_breaks_by_pane_id_ascending` 钉扎）。LRU pane 字节不足
//!   覆盖超额 → 循环溢出到次旧 pane（掏空后继续）。pane 字节被掏空 ≠ pane
//!   销毁：条目保留（读取 = 空行集 + `truncated=true`，诚实）。
//! - **块索引**（D11：解析后的块元数据 + 字节偏移）：ingest 时增量解析
//!   （[`context::blocks::BlockAssembler`]，内部持有 [`context::osc133::Osc133Parser`]，
//!   per-pane 实例——跨 pane 交错喂入会混染标记状态，见 context::blocks 文档）。
//!   完成的块**即时**入索引：output 在 D 标记到达时已解析完毕，先于任何后续
//!   淘汰。淘汰同步：`end_byte < 水位` 的块丢弃（完全淘汰）；**跨界块保留
//!   元数据**（D11 诚实退化——不假装完整，也不虚报丢失）。
//! - **水位** = 该 pane 累计淘汰字节数 = 最旧保留字节的流坐标偏移（不变量：
//!   `evicted_bytes + 保留字节数 == stream_len`；淘汰只发生在队首，流坐标
//!   单调）。
//! - **块字节区间归属**：解析器不暴露真块边界 → 按**完成事件**归属：
//!   `end_byte` = 完成该块的摄入事件结束时的流偏移（块真实终点的上界——块
//!   字节必为其子集）；`start_byte` = 前一索引块的 `end_byte`（同一事件完成
//!   的多个块共享区间）；**索引为空时 = 当前水位**（而非 0——索引被完全丢弃
//!   后水位 > 0，新块 span 不得回退覆盖已淘汰字节区间；新鲜 pane 水位 0 →
//!   start 0）。淘汰丢弃判据只用 `end_byte`（保守方向：归属上界可能使个别
//!   完全淘汰的块在 `end_byte == 水位` 边界上被保留——其元数据在 ingest 时
//!   已有效解析，保留不虚报）。
//!
//! # truncated 真值表（brief 钉死）
//!
//! `truncated = true` 当且仅当 **（该 pane 曾有字节被淘汰）** 或 **（请求
//! range 超出可用行数）**。pane 级判定：全局帽淘汰别的 pane 不牵连本 pane；
//! 本 pane 任何一次淘汰（per-pane 帽或全局帽）→ 此后所有读取 `truncated=true`
//! （存储无法再为"完整历史"背书——宁可多报，不漏报）。
//!
//! # 解析态归属（brief 偏差记录）
//!
//! brief 行 23 "Osc133Parser + BlockAssembler per pane（collector 持有）"——
//! 实况：[`BlockAssembler`] 内部已持有 [`Osc133Parser`]（一个组装器 = 一份
//! 解析态）；且 brief 接口 `ingest_event(&SessionEvent)` 未给 collector→store
//! 的"完成块"投递通道。故解析态置于 store 的 pane 状态内（[`PaneRing`]），
//! `ingest_event` 自包含（入环 + 解析 + 索引一次锁内完成）；collector 仅
//! 转发 bus 事件。语义与 brief 一致（per-pane 增量解析、ingest 时喂），
//! 归属从 collector 移到 store（单源真相；PaneDestroyed 清理自动随 pane）。
//!
//! # 内存
//!
//! 环满场景的内存重测留 T8（D11 退出关联）；本模块只落实帽 + stats 观测面。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use context::CommandBlock;
use context::blocks::BlockAssembler;
use context::index::repo_state_at;
use context::joint::{JointStore, compose};
use protocol::ipc::{ScrollbackLines, ScrollbackSource};
use session::bus::EventBus;
use session::{PaneId, SessionEvent};
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

/// 一次 scrollback 读取的结果：行集 + 诚实截断标记（真值表见模块文档）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollbackRead {
    /// 行集（`\n` 分隔、`\r\n` 去尾随 `\r`；末尾未终结段保留）。
    pub lines: Vec<String>,
    /// `true` = 曾有字节被淘汰，或请求 range 超出可用行数。
    pub truncated: bool,
}

/// 单 pane 观测条目（[`ScrollbackStore::stats`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneStats {
    /// pane id。
    pub pane: PaneId,
    /// 当前保留字节数。
    pub bytes: u64,
    /// 块索引条目数（淘汰丢弃后存活）。
    pub blocks: usize,
    /// 累计淘汰字节数（> 0 ⇔ 该 pane 读取必 `truncated=true`）。
    pub evicted_bytes: u64,
}

/// store 观测面（per-pane bytes/blocks/evicted + 全局帽/总量；brief 接口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollbackStats {
    /// per-pane 帽（字节）。
    pub per_pane_cap: u64,
    /// 全局帽（字节，M5）。
    pub global_cap: u64,
    /// 全部 pane 保留字节总和（≤ global_cap）。
    pub total_bytes: u64,
    /// 单 pane 条目（按 pane id 升序——确定性）。
    pub panes: Vec<PaneStats>,
}

/// 块索引条目：解析后的块 + 流坐标字节区间（归属规则见模块文档）。
struct IndexedBlock {
    /// 区间起点（前一索引块终点或 0；best-effort 归属）。
    start_byte: u64,
    /// 区间终点（完成事件的流偏移；淘汰丢弃判据）。
    end_byte: u64,
    /// 解析完成的块（output 已在 ingest 时解析——淘汰不追溯腐蚀元数据）。
    block: CommandBlock,
}

/// 单 pane 环状态：原始字节环 + 流坐标 + 块索引 + 增量解析态。
struct PaneRing {
    /// 原始字节（FIFO；队首 = 最旧保留字节）。
    bytes: VecDeque<u8>,
    /// 累计淘汰字节数 == 水位（最旧保留字节的流坐标偏移）。
    evicted_bytes: u64,
    /// 累计摄入字节数（流长度；单调）。
    stream_len: u64,
    /// 最近摄入时刻（全局帽 LRU 排序键；见模块文档 LRU 定义）。
    last_ingest: Instant,
    /// 块索引（`end_byte` 非降——完成序 = 流序；队首最旧）。
    blocks: Vec<IndexedBlock>,
    /// per-pane 增量解析态（内部持有 Osc133Parser；one instance per pane）。
    assembler: BlockAssembler,
}

impl PaneRing {
    fn new() -> Self {
        Self {
            bytes: VecDeque::new(),
            evicted_bytes: 0,
            stream_len: 0,
            last_ingest: Instant::now(),
            blocks: Vec::new(),
            assembler: BlockAssembler::new(),
        }
    }

    /// 丢弃完全淘汰的块：`end_byte < 水位`（水位 = [`Self::evicted_bytes`]）。
    /// 索引 `end_byte` 非降 → 前段连续丢弃。跨界块（`end_byte ≥ 水位`）保留
    /// 元数据（output 已在 ingest 时解析；D11 诚实退化）。
    fn drop_fully_evicted_blocks(&mut self) {
        let watermark = self.evicted_bytes;
        let drop_count = self
            .blocks
            .iter()
            .position(|b| b.end_byte >= watermark)
            .unwrap_or(self.blocks.len());
        self.blocks.drain(..drop_count);
    }
}

/// Scrollback 存储：per-pane 有界字节环 + 全局帽 LRU 淘汰 + 块索引。
///
/// 共享模型：`Arc<Mutex<ScrollbackStore>>`（collector 写 / IPC 读，同一把
/// 锁；临界区 = 复制/解析，无 await 持有）。std Mutex（同步临界区即可；
/// 毒化恢复策略见 [`SharedScrollbackStore`]）。
pub struct ScrollbackStore {
    per_pane_cap: u64,
    global_cap: u64,
    panes: HashMap<PaneId, PaneRing>,
    total_bytes: u64,
}

impl ScrollbackStore {
    /// 以 per-pane 帽与全局帽创建（字节；默认 8 MiB / 64 MiB 见 config）。
    pub fn new(per_pane_cap: u64, global_cap: u64) -> Self {
        Self {
            per_pane_cap,
            global_cap,
            panes: HashMap::new(),
            total_bytes: 0,
        }
    }

    /// 摄入一个会话事件（collector 逐事件调用），返回**本次摄入完成的命令块**
    /// （T3：collector 经 [`JointFeed`] 喂联合事件——完成块携带解析出的
    /// cwd/exit/output，仅本次新完成者入返回；无完成块 → 空集）：
    /// - `Output` → 原始字节入环 + 增量解析（完成块即时入索引 + 返回）+ 帽淘汰；
    /// - `CommandBlock` → 块索引元数据条目（防御路径：当前树内无后端发布
    ///   该变体；事件不携字节/输出 → 零宽区间 + 空 output，诚实记录）；
    /// - `PaneDestroyed` → 移除该 pane 全部状态（环/索引/解析态；全局总量
    ///   同步扣减）。
    pub fn ingest_event(&mut self, evt: &SessionEvent) -> Vec<CommandBlock> {
        match evt {
            SessionEvent::Output { pane, bytes } => self.ingest_output(pane, bytes),
            SessionEvent::CommandBlock {
                pane,
                command,
                exit_code,
                structured,
            } => {
                self.ingest_command_block(pane, command, *exit_code, *structured);
                Vec::new()
            }
            SessionEvent::PaneDestroyed { pane } => {
                if let Some(ring) = self.panes.remove(pane) {
                    self.total_bytes -= ring.bytes.len() as u64;
                }
                Vec::new()
            }
            // T5：上下文告警（预算截断等）——面向观测面，不入存储管线。
            SessionEvent::ContextWarning { .. } => Vec::new(),
        }
    }

    /// 读取 pane 行集；`None` = 未知 pane。`range` = 末尾 N 行（`None` =
    /// 全部可用）。`truncated` 真值表见模块文档。
    ///
    /// 行 = 保留字节流按 `\n` 切分（`\r\n` 去尾随 `\r`；行内裸 `\r` 保留——
    /// 回车符是内容非分隔；末尾未终结段保留）。非法 UTF-8 / 淘汰切断多字节
    /// 字符 → lossy 替换符（不 panic）。读取路径复制字节（摄入路径才是热点；
    /// IPC 响应另有 [`protocol::ipc`] 的行预算封顶）。
    pub fn read_lines(&self, pane: &str, range: Option<u64>) -> Option<ScrollbackRead> {
        let ring = self.panes.get(pane)?;
        let bytes: Vec<u8> = ring.bytes.iter().copied().collect();
        let text = String::from_utf8_lossy(&bytes);
        let all: Vec<String> = text
            .split_terminator('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .collect();
        let available = all.len() as u64;
        let lines = match range {
            None => all,
            Some(n) => {
                // 超大 range（u64::MAX 等）→ usize 饱和，不 panic。
                let n = usize::try_from(n).unwrap_or(usize::MAX);
                if n >= all.len() {
                    all
                } else {
                    all[all.len() - n..].to_vec()
                }
            }
        };
        // 真值表（brief 钉死）：曾有字节被淘汰 OR range 超出可用。
        let truncated = ring.evicted_bytes > 0 || range.is_some_and(|n| n > available);
        Some(ScrollbackRead { lines, truncated })
    }

    /// 观测面：per-pane bytes/blocks/evicted + 全局帽/总量（pane 按 id 升序）。
    pub fn stats(&self) -> ScrollbackStats {
        let mut panes: Vec<PaneStats> = self
            .panes
            .iter()
            .map(|(id, ring)| PaneStats {
                pane: id.clone(),
                bytes: ring.bytes.len() as u64,
                blocks: ring.blocks.len(),
                evicted_bytes: ring.evicted_bytes,
            })
            .collect();
        panes.sort_by(|a, b| a.pane.cmp(&b.pane));
        ScrollbackStats {
            per_pane_cap: self.per_pane_cap,
            global_cap: self.global_cap,
            total_bytes: self.total_bytes,
            panes,
        }
    }

    /// pane 的块索引（按完成序；未知 pane → 空集）。
    ///
    /// T2 消费者 = 淘汰语义测试（跨界保留 / 全淘汰丢弃钉扎）；T3/T5（联合
    /// 事件 / 上下文工具）为既定后续消费者（计划 T3 "Consumes: T2 的
    /// collector"）。克隆返回（索引在 store 锁内，不暴露内部可变引用）。
    pub fn blocks(&self, pane: &str) -> Vec<CommandBlock> {
        match self.panes.get(pane) {
            Some(ring) => ring.blocks.iter().map(|b| b.block.clone()).collect(),
            None => Vec::new(),
        }
    }

    /// pane 块索引的字节区间（完成序，`(start_byte, end_byte)`；未知 pane →
    /// 空集）。归属规则见模块文档（按完成事件归属：end = 完成事件结束时的
    /// 流偏移；start = 前一索引块 end 或 0）。T2 消费者 = 归属规则钉扎测试；
    /// T3/T5 为既定后续消费者（D11：块元数据 + 字节偏移）。
    pub fn block_spans(&self, pane: &str) -> Vec<(u64, u64)> {
        match self.panes.get(pane) {
            Some(ring) => ring
                .blocks
                .iter()
                .map(|b| (b.start_byte, b.end_byte))
                .collect(),
            None => Vec::new(),
        }
    }

    // -- 内部：摄入路径 ------------------------------------------------------

    fn ingest_output(&mut self, pane: &PaneId, bytes: &[u8]) -> Vec<CommandBlock> {
        let ring = self.panes.entry(pane.clone()).or_insert_with(PaneRing::new);
        ring.last_ingest = Instant::now();
        ring.bytes.extend(bytes.iter().copied());
        ring.stream_len += bytes.len() as u64;
        self.total_bytes += bytes.len() as u64;

        // ingest 时增量解析：完成块即时入索引（output 已解析——后续淘汰只
        // 丢弃完全淘汰块，跨界块元数据保留）。BlockAssembler 按值收事件
        // （lossless 流式入口；跨事件增量状态自持）。
        let completed = ring.assembler.push(SessionEvent::Output {
            pane: pane.clone(),
            bytes: bytes.to_vec(),
        });
        for block in &completed {
            // start_byte = 前一索引块 end；索引为空时 = **当前水位**（而非
            // 0）：索引被完全丢弃后（水位 > 0），新块 span 不得回退覆盖已
            // 淘汰字节区间（T3 联合事件消费者依赖 span 有效性；fix round
            // Important-1）。新鲜 pane 水位 0 → start 0（不变）。
            let start_byte = ring
                .blocks
                .last()
                .map_or(ring.evicted_bytes, |b| b.end_byte);
            ring.blocks.push(IndexedBlock {
                start_byte,
                end_byte: ring.stream_len,
                block: block.clone(),
            });
        }

        // per-pane 帽：最旧字节弹出至 ≤ 帽；水位同步 + 丢弃完全淘汰块。
        let mut evicted = 0u64;
        while ring.bytes.len() as u64 > self.per_pane_cap {
            ring.bytes.pop_front();
            evicted += 1;
        }
        if evicted > 0 {
            ring.evicted_bytes += evicted;
            ring.drop_fully_evicted_blocks();
            self.total_bytes -= evicted;
        }

        // 全局帽（M5）：LRU 循环淘汰。
        self.enforce_global_cap();
        completed
    }

    /// `CommandBlock` 事件 → 元数据条目（防御路径，见 [`Self::ingest_event`]）。
    /// 未知 pane → 忽略（不创建状态）。刷新 `last_ingest`（摄入活动）。
    fn ingest_command_block(
        &mut self,
        pane: &PaneId,
        command: &str,
        exit_code: Option<i32>,
        structured: bool,
    ) {
        let Some(ring) = self.panes.get_mut(pane) else {
            return;
        };
        ring.last_ingest = Instant::now();
        let end = ring.stream_len;
        ring.blocks.push(IndexedBlock {
            start_byte: end,
            end_byte: end,
            block: CommandBlock {
                pane: pane.clone(),
                command: command.to_owned(),
                cwd: None,
                exit_code,
                // 事件不携输出字节 → 空串（诚实：无输出内容可记）。
                output: String::new(),
                duration_ms: None,
                timestamp: None,
                structured,
            },
        });
    }

    /// 全局帽淘汰（M5）：总量 > 帽 → 自 LRU pane（最旧 `last_ingest`，并列
    /// 按 pane id 升序）起循环弹出最旧字节，直至总量 ≤ 帽。淘汰刷新水位 +
    /// 丢弃完全淘汰块；`evicted_bytes` 累计（truncated 真值表依据）。
    fn enforce_global_cap(&mut self) {
        if self.total_bytes <= self.global_cap {
            return;
        }
        let mut excess = self.total_bytes - self.global_cap;
        let mut order: Vec<(Instant, PaneId)> = self
            .panes
            .iter()
            .map(|(id, ring)| (ring.last_ingest, id.clone()))
            .collect();
        order.sort_unstable();
        for (_, pane) in order {
            if excess == 0 {
                break;
            }
            let Some(ring) = self.panes.get_mut(&pane) else {
                continue;
            };
            let excess_usize = usize::try_from(excess).unwrap_or(usize::MAX);
            let take = ring.bytes.len().min(excess_usize);
            for _ in 0..take {
                ring.bytes.pop_front();
            }
            if take == 0 {
                continue; // 空环 pane：跳过（条目保留——pane 未销毁）。
            }
            ring.evicted_bytes += take as u64;
            ring.drop_fully_evicted_blocks();
            self.total_bytes -= take as u64;
            excess -= take as u64;
        }
    }
}

// ---------------------------------------------------------------------------
// IPC 接线适配器
// ---------------------------------------------------------------------------

/// IPC 读取源适配器：包装 `Arc<Mutex<ScrollbackStore>>`（collector 写 /
/// IPC owning task 读，同一把锁）。daemon 经 [`ServeOptions`] 注入 IPC
/// server（[`protocol::ipc::ScrollbackSource`] 实现——依赖方向：tessd →
/// protocol，protocol 不认识具体 store 类型）。
///
/// 锁毒化恢复（`into_inner`）：ingest/read 路径设计无 panic（context 解析器
/// 性质测试钉扎）；若仍毒化，从panic 后状态恢复服务——collector/IPC 不因
/// 毒化锁而死（守护进程可用性优先；store 状态机自洽）。
#[derive(Clone)]
pub struct SharedScrollbackStore(Arc<Mutex<ScrollbackStore>>);

impl SharedScrollbackStore {
    /// 以共享 store 句柄创建。
    pub fn new(store: Arc<Mutex<ScrollbackStore>>) -> Self {
        Self(store)
    }
}

impl ScrollbackSource for SharedScrollbackStore {
    fn read(&self, pane: &str, range: Option<u64>) -> Option<ScrollbackLines> {
        let store = self.0.lock().unwrap_or_else(|e| e.into_inner());
        store.read_lines(pane, range).map(|read| ScrollbackLines {
            lines: read.lines,
            truncated: read.truncated,
        })
    }
}

// ---------------------------------------------------------------------------
// collector
// ---------------------------------------------------------------------------

/// 联合事件喂入器（T3）：collector 摄入完成的命令块 → cwd 在 workspace 下
/// 前缀过滤 → [`context::joint::compose`]（× 现场 repo_state）→
/// [`JointStore::push`]。
///
/// 过滤语义（brief Step 5："cwd 在 workspace 下"）：
/// - `block.cwd = None`（退化块 / 无 shell integration）→ 跳过（诚实：
///   无法归属，不猜）；
/// - cwd 非 workspace 前缀（[`Path::starts_with`] 组件级）→ 跳过；
/// - 其余 → compose + push（repo 状态为 compose 时刻现场——无缓存）。
///
/// **锁无关 repo_state**（fix round Important 3）：compose 经
/// [`repo_state_at`]（仅需 `root`——git shell-out 不读索引状态）→ feed
/// **不持索引锁**，不排队于后台分块扫描（扫描批间释放索引锁 + feed 无锁 =
/// collector 摄入路径与扫描完全解耦）。锁序仅剩：joint 锁（push）；
/// scrollback store 锁**不**跨 feed 持有（collector 在 ingest 锁释放后
/// 喂入——git shell-out 临界区不阻塞 scrollback 摄入）。
pub struct JointFeed {
    /// 共享联合事件存储（collector 写 / IPC 读）。
    pub joint: Arc<Mutex<JointStore>>,
    /// workspace 根（cwd 前缀过滤基准 + repo_state_at 计算基准）。
    pub root: PathBuf,
}

impl JointFeed {
    /// 喂入一个完成块（过滤 → repo_state_at → compose → push；见类型文档
    /// 过滤语义 + 锁无关注记）。
    pub fn feed(&self, block: CommandBlock) {
        let Some(cwd) = block.cwd.as_deref() else {
            return; // cwd=None → 无法归属（诚实跳过）。
        };
        if !PathBuf::from(cwd).starts_with(&self.root) {
            return; // workspace 外 → 跳过。
        }
        // 锁无关现场 repo_state（fix round Important 3：不持索引锁）。
        let repo = repo_state_at(&self.root);
        let event = compose(&block, &repo);
        self.joint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }
}

/// 拉起 scrollback collector 任务：订阅 [`EventBus`]，逐事件摄入 `store`；
/// `joint` 给出（T3 `--workspace`）时，摄入完成的命令块经 cwd 前缀过滤喂
/// [`JointFeed`]（见 [`ScrollbackStore::ingest_event`] 返回语义）。
///
/// **订阅在任务调度前同步完成**（[`EventBus::subscribe`] 于 `tokio::spawn`
/// 之前调用）：daemon 接线在后端 spawn **之前**调用本函数 → 无"后端已发布、
/// 订阅未注册"的丢事件窗口。
///
/// 退出语义（controller 要求：无悬挂、无 panic）：
/// - bus 关闭（全部 sender drop——daemon 拆除路径：owning task abort →
///   backend drop → sender drop）→ `RecvError::Closed` → 任务结束（`Ok(())`）；
/// - 消费滞后（通道溢出）→ `RecvError::Lagged` → `tracing::warn!` 暴露后
///   继续（跳过的事件永久丢失——环不完整；truncated 真值表不含此项，brief
///   钉扎淘汰/range 语义，可观测性靠该日志）；
/// - 任务句柄：[`JoinHandle`]（`abort()` 为停止机制；正常退出 = bus 关闭）。
///
/// # Panics
///
/// 必须在 tokio runtime 上下文内调用（`tokio::spawn`）。
pub fn spawn_collector(
    bus: EventBus,
    store: Arc<Mutex<ScrollbackStore>>,
    joint: Option<JointFeed>,
) -> JoinHandle<()> {
    // 同步订阅（先于任务调度）：见函数文档。
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(evt) => {
                    // 摄入（store 锁内）→ 锁释放后再喂联合事件（compose 含
                    // git shell-out——不持 scrollback 锁，见 JointFeed 文档锁序）。
                    let completed = {
                        let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
                        guard.ingest_event(&evt)
                    };
                    if let Some(feed) = joint.as_ref() {
                        for block in completed {
                            feed.feed(block);
                        }
                    }
                }
                Err(RecvError::Lagged(n)) => {
                    tracing::warn!(lagged = n, "scrollback collector lagged; dropped events");
                }
                Err(RecvError::Closed) => break,
            }
        }
    })
}

// ---------------------------------------------------------------------------
// 内联单元测试（私有字段访问：LRU 并列钉扎需要强制相同 last_ingest——
// 公开 ingest 路径无法确定性制造 Instant 并列）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{PaneRing, ScrollbackStore};
    use std::time::Instant;

    #[test]
    fn lru_tie_breaks_by_pane_id_ascending() {
        // Minor 3（fix round）：`last_ingest` 并列 → LRU 排序键 `(Instant,
        // PaneId)` 升序 → **较小 pane id 先失去字节**（确定性全序；模块文档
        // 同钉扎）。强制并列：直接构造两个 pane 环（私有字段）赋同一 Instant。
        let mut store = ScrollbackStore::new(1000, 6);
        let now = Instant::now();
        let mut a = PaneRing::new();
        a.bytes.extend([b'a'; 4].iter().copied());
        a.last_ingest = now;
        let mut b = PaneRing::new();
        b.bytes.extend([b'b'; 4].iter().copied());
        b.last_ingest = now;
        store.panes.insert("a".to_owned(), a);
        store.panes.insert("b".to_owned(), b);
        store.total_bytes = 8;

        // 全局帽 6 → 超额 2 → 并列 → id 升序 → pane "a" 弹出最旧 2 字节。
        store.enforce_global_cap();
        assert_eq!(store.panes["a"].bytes.len(), 2, "并列 → 较小 id 先淘汰");
        assert_eq!(store.panes["b"].bytes.len(), 4, "较大 id 保持完整");
        assert_eq!(store.total_bytes, 6);
        assert_eq!(store.panes["a"].evicted_bytes, 2);
        assert_eq!(store.panes["b"].evicted_bytes, 0);
    }
}
