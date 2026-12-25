//! ScrollbackStore 单元测试（T2 Step 1——RED 先行：本文件先于实现编写，
//! 编译失败/断言失败即 RED 证据）。
//!
//! 钉扎内容（brief Step 1 + 淘汰语义 Review Focus）：
//! - 字节淘汰顺序：per-pane 帽 → 最旧字节弹出（FIFO），保留尾部；
//! - 块索引：`end_byte < 水位` 的块丢弃；**跨界块保留元数据**（output 已在
//!   ingest 时解析——块文本在 D 标记到达时即入索引，先于任何后续淘汰）；
//! - 全局帽（M5）→ LRU pane（最旧 `last_ingest`）最旧字节**循环**淘汰；
//!   并列时间戳按 pane id 升序（确定性全序）；
//! - `truncated` 真值表：`true` 当且仅当（该 pane 曾有字节被淘汰）或
//!   （range 超出可用行数）；
//! - stats：per-pane bytes/blocks/evicted + 全局总量/帽 + pane 按 id 排序；
//! - 行切分语义：`\n` 分隔、`\r\n` 去尾随 `\r`、中间空行保留、末尾未终结
//!   段保留（去尾随 `\r`）、空流 → 空行集；
//! - collector：bus 事件 → store；bus 关闭（全部 sender drop）→ 任务干净
//!   退出（无悬挂、无 panic）；
//! - PaneDestroyed → 移除 pane 全部状态；未知 pane destroy → 无 panic；
//! - 非法 UTF-8 / 淘汰切断多字节字符 → lossy 替换，不 panic；
//! - range=Some(0) → 空行集、不 panic（IPC 层另以 Error 拒绝——daemon_ring
//!   钉扎）；超大 range（u64::MAX）→ 全部可用行，不 panic。

use std::sync::Arc;
use std::time::Duration;

use session::SessionEvent;
use session::bus::EventBus;
use tessd::scrollback::{PaneStats, ScrollbackStats, ScrollbackStore, spawn_collector};

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

fn output(pane: &str, bytes: &[u8]) -> SessionEvent {
    SessionEvent::Output {
        pane: pane.to_owned(),
        bytes: bytes.to_vec(),
    }
}

/// 真实流形态的完整 OSC 133 块（A→B prompt 含命令 echo 与换行、B→C 输出、
/// C→D 退出码）：59 字节，完成 1 个 `structured=true` 块
/// （command="ls"、output="file1\nfile2\n"、exit=0、cwd="~/proj"）。
const OSC_BLOCK: &[u8] =
    b"\x1b]133;A\x07~/proj $ ls\r\n\x1b]133;B\x07file1\nfile2\n\x1b]133;C\x07\x1b]133;D;0\x07";
const OSC_BLOCK_LEN: u64 = 59;

fn pane_stat<'a>(stats: &'a ScrollbackStats, pane: &str) -> &'a PaneStats {
    stats
        .panes
        .iter()
        .find(|p| p.pane == pane)
        .unwrap_or_else(|| panic!("stats 应包含 pane {pane}：{:?}", stats.panes))
}

/// 轮询等待 collector 摄入完成（`bytes + evicted >= expected` 即全量
/// accounted；淘汰测试下 retained 可能小于 expected，故用和判定）。pane
/// 尚未入 stats（collector 未及首摄入）→ 视为 0 继续等待。有界等待
/// （5 s），超时 panic（失败信息含现场）。
async fn wait_ingested(store: &std::sync::Mutex<ScrollbackStore>, pane: &str, expected: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (bytes, evicted) = {
            let stats = store.lock().unwrap().stats();
            let p = stats.panes.iter().find(|p| p.pane == pane);
            p.map(|p| (p.bytes, p.evicted_bytes)).unwrap_or((0, 0))
        };
        if bytes + evicted >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 collector 摄入超时：pane={pane} expected={expected} bytes={bytes} evicted={evicted}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------------
// 基础读取 / 未知 pane / 空流
// ---------------------------------------------------------------------------

#[test]
fn unknown_pane_reads_none() {
    let store = ScrollbackStore::new(1024, 4096);
    assert!(store.read_lines("nope", None).is_none());
    assert!(store.read_lines("nope", Some(10)).is_none());
}

#[test]
fn ingest_empty_output_creates_pane_with_no_bytes() {
    let mut store = ScrollbackStore::new(1024, 4096);
    store.ingest_event(&output("pane-1", b""));
    let read = store.read_lines("pane-1", None).expect("pane 应存在");
    assert!(read.lines.is_empty());
    assert!(!read.truncated);
    let stats = store.stats();
    assert_eq!(pane_stat(&stats, "pane-1").bytes, 0);
}

#[test]
fn ingest_then_read_returns_all_lines() {
    let mut store = ScrollbackStore::new(1024, 4096);
    store.ingest_event(&output("pane-1", b"hello\nworld\n"));
    let read = store.read_lines("pane-1", None).expect("pane 应存在");
    assert_eq!(read.lines, vec!["hello".to_owned(), "world".to_owned()]);
    assert!(!read.truncated, "无淘汰 + range=None → 不截断");
}

// ---------------------------------------------------------------------------
// 行切分语义
// ---------------------------------------------------------------------------

#[test]
fn line_splitting_semantics() {
    let mut store = ScrollbackStore::new(4096, 8192);
    // CRLF：去尾随 \r。
    store.ingest_event(&output("p", b"a\r\nb\r\n"));
    assert_eq!(
        store.read_lines("p", None).unwrap().lines,
        vec!["a".to_owned(), "b".to_owned()]
    );
    // 中间空行保留（真实空行）。
    store.ingest_event(&output("q", b"a\n\nb"));
    assert_eq!(
        store.read_lines("q", None).unwrap().lines,
        vec!["a".to_owned(), String::new(), "b".to_owned()]
    );
    // 末尾未终结段保留（无尾随换行也成行）。
    store.ingest_event(&output("r", b"x\ny"));
    assert_eq!(
        store.read_lines("r", None).unwrap().lines,
        vec!["x".to_owned(), "y".to_owned()]
    );
    // 尾随裸 \r（无 \n）：去尾随 \r。
    store.ingest_event(&output("s", b"done\r"));
    assert_eq!(
        store.read_lines("s", None).unwrap().lines,
        vec!["done".to_owned()]
    );
    // 行内裸 \r 保留（回车符是行内容，不是行分隔）。
    store.ingest_event(&output("t", b"50%\rprogress"));
    assert_eq!(
        store.read_lines("t", None).unwrap().lines,
        vec!["50%\rprogress".to_owned()]
    );
    // 空流 → 空行集。
    store.ingest_event(&output("u", b""));
    assert!(store.read_lines("u", None).unwrap().lines.is_empty());
}

// ---------------------------------------------------------------------------
// per-pane 帽：最旧字节弹出（FIFO）
// ---------------------------------------------------------------------------

#[test]
fn per_pane_cap_evicts_oldest_bytes_first() {
    let mut store = ScrollbackStore::new(10, 1024);
    store.ingest_event(&output("p", b"0123456789ABCDEF"));
    // 16 字节 > 帽 10 → 弹出最旧 6 字节，保留最新 10 字节 "6789ABCDEF"。
    let read = store.read_lines("p", None).unwrap();
    assert_eq!(read.lines, vec!["6789ABCDEF".to_owned()]);
    assert!(read.truncated, "有淘汰 → truncated=true");
    let stats = store.stats();
    let stat = pane_stat(&stats, "p");
    assert_eq!(stat.bytes, 10);
    assert_eq!(stat.evicted_bytes, 6);

    // 再次摄入：环满 → 弹出最旧 5 字节（"6789"），保留 "BCDEFGHIJK"。
    store.ingest_event(&output("p", b"GHIJK"));
    let read = store.read_lines("p", None).unwrap();
    assert_eq!(read.lines, vec!["BCDEFGHIJK".to_owned()]);
    assert_eq!(pane_stat(&store.stats(), "p").evicted_bytes, 11);
}

#[test]
fn per_pane_cap_exact_fit_no_eviction() {
    let mut store = ScrollbackStore::new(10, 1024);
    store.ingest_event(&output("p", b"0123456789"));
    let read = store.read_lines("p", None).unwrap();
    assert_eq!(read.lines, vec!["0123456789".to_owned()]);
    assert!(!read.truncated);
    assert_eq!(pane_stat(&store.stats(), "p").evicted_bytes, 0);
}

// ---------------------------------------------------------------------------
// truncated 真值表（brief 钉死：淘汰 OR range 超出可用）
// ---------------------------------------------------------------------------

#[test]
fn truncated_truth_table() {
    let mut store = ScrollbackStore::new(1024, 4096);
    store.ingest_event(&output("clean", b"l1\nl2\n")); // 2 行，无淘汰

    // 干净 pane + range=None → false。
    assert!(!store.read_lines("clean", None).unwrap().truncated);
    // 干净 pane + range ≤ 可用 → false。
    assert!(!store.read_lines("clean", Some(2)).unwrap().truncated);
    // 干净 pane + range 超出可用 → true（range 超出可用）。
    assert!(store.read_lines("clean", Some(3)).unwrap().truncated);

    // range=Some(0)：空行集、不 panic；truncated 仅由淘汰项决定（干净 → false）。
    let zero = store.read_lines("clean", Some(0)).unwrap();
    assert!(zero.lines.is_empty());
    assert!(!zero.truncated);

    // 淘汰后（即使 range 在保留范围内）→ true（pane 级：曾有字节被淘汰）。
    let mut store2 = ScrollbackStore::new(4, 4096);
    store2.ingest_event(&output("ev", b"abcdef")); // 淘汰 2 字节
    assert!(store2.read_lines("ev", None).unwrap().truncated);
    assert!(store2.read_lines("ev", Some(1)).unwrap().truncated);
    // 全局帽淘汰另一 pane 不影响本 pane 的 truncated（pane 级判定）。
    let mut store3 = ScrollbackStore::new(100, 10);
    store3.ingest_event(&output("a", b"aaaa"));
    store3.ingest_event(&output("b", b"bbbb")); // 全局帽 10 → 超额淘汰
    // b 是 LRU 较新者：a（最旧 last_ingest）先被淘汰……此断言在 LRU 测试中
    // 精确钉扎；此处仅钉扎"被淘汰 pane 之外的 pane 不受牵连"的语义入口。
    let _ = store3.read_lines("b", None);
}

// ---------------------------------------------------------------------------
// range：末尾 N 行
// ---------------------------------------------------------------------------

#[test]
fn range_returns_last_n_lines() {
    let mut store = ScrollbackStore::new(4096, 8192);
    store.ingest_event(&output("p", b"l1\nl2\nl3\nl4\nl5\n"));
    let read = store.read_lines("p", Some(2)).unwrap();
    assert_eq!(
        read.lines,
        vec!["l4".to_owned(), "l5".to_owned()],
        "range = 末尾 N 行"
    );
    assert!(!read.truncated);
    // range > 可用 → 全部可用行 + truncated=true。
    let read = store.read_lines("p", Some(99)).unwrap();
    assert_eq!(read.lines.len(), 5);
    assert!(read.truncated);
    // 超大 range（u64::MAX）→ 不 panic、全部行。
    let read = store.read_lines("p", Some(u64::MAX)).unwrap();
    assert_eq!(read.lines.len(), 5);
    assert!(read.truncated);
}

// ---------------------------------------------------------------------------
// 块索引：跨界保留 / 全淘汰丢弃（output 已在 ingest 时解析）
// ---------------------------------------------------------------------------

#[test]
fn cross_boundary_block_keeps_metadata() {
    // 帽 70：OSC 块 59 字节入环（无淘汰，块 1 完成、end_byte=59）；
    // 再摄入 20 字节 → 总 79 → 淘汰 9（水位 9）→ 块 1 跨界（start < 水位 <
    // end）→ 元数据保留（含 output——ingest 时已解析）。
    let mut store = ScrollbackStore::new(70, 4096);
    store.ingest_event(&output("p", OSC_BLOCK));
    assert_eq!(pane_stat(&store.stats(), "p").blocks, 1);
    store.ingest_event(&output("p", &[b'0'; 20]));
    let blocks = store.blocks("p");
    assert_eq!(blocks.len(), 1, "跨界块应保留元数据");
    assert!(blocks[0].structured);
    assert_eq!(blocks[0].command, "ls");
    assert_eq!(blocks[0].output, "file1\nfile2\n");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert_eq!(pane_stat(&store.stats(), "p").evicted_bytes, 9);
}

#[test]
fn fully_evicted_block_dropped_from_index() {
    // 帽 10：块 1（59 字节，end_byte=59）；再摄入 80 字节 → 总 139 → 淘汰
    // 129（水位 129 > 59）→ 块 1 完全淘汰 → 丢弃。
    let mut store = ScrollbackStore::new(10, 4096);
    store.ingest_event(&output("p", OSC_BLOCK));
    store.ingest_event(&output("p", &[b'x'; 80]));
    assert_eq!(
        pane_stat(&store.stats(), "p").blocks,
        0,
        "end_byte < 水位 的块应丢弃"
    );
    assert!(store.blocks("p").is_empty());
}

#[test]
fn unmarked_stream_produces_no_block_before_gap_or_marker() {
    // 无标记流：累积为退化块候选，但无标记/无 2s 间隔 → 不发射块
    //（context::BlockAssembler 语义；store 不重复实现）。
    let mut store = ScrollbackStore::new(4096, 8192);
    store.ingest_event(&output("p", b"plain output\nno markers\n"));
    assert_eq!(pane_stat(&store.stats(), "p").blocks, 0);
}

#[test]
fn block_spans_pin_event_granular_attribution() {
    // 归属规则钉扎（模块文档）：end_byte = 完成事件的流偏移（上界）；
    // start_byte = 前一索引块 end（或 0）。
    let mut store = ScrollbackStore::new(4096, 8192);
    // 事件 1：完成块 1（OSC_BLOCK 59 字节）→ 区间 [0, 59)。
    store.ingest_event(&output("p", OSC_BLOCK));
    assert_eq!(store.block_spans("p"), vec![(0, OSC_BLOCK_LEN)]);
    // 事件 2：直接续喂第二块（无未标记文本介入 → 无退化块混入）→
    // 顺序链接：start = 块 1 end，end = 事件 2 结束流偏移（59+59=118）。
    store.ingest_event(&output("p", OSC_BLOCK));
    assert_eq!(
        store.block_spans("p"),
        vec![(0, OSC_BLOCK_LEN), (OSC_BLOCK_LEN, 2 * OSC_BLOCK_LEN)]
    );

    // 同一事件完成多块：共享事件区间（归属粒度 = 事件）——第二块 start =
    // 第一块 end = 事件结束偏移（零宽；诚实记录归属上界，丢弃判据只用
    // end_byte，语义 sound：见模块文档）。
    let mut store2 = ScrollbackStore::new(4096, 8192);
    let mut two_blocks = OSC_BLOCK.to_vec();
    two_blocks.extend_from_slice(OSC_BLOCK);
    store2.ingest_event(&output("p", &two_blocks));
    assert_eq!(
        store2.block_spans("p"),
        vec![
            (0, 2 * OSC_BLOCK_LEN),
            (2 * OSC_BLOCK_LEN, 2 * OSC_BLOCK_LEN)
        ],
        "同事件多块共享事件区间（end 一致；start 链接至事件结束）"
    );
    assert_eq!(pane_stat(&store2.stats(), "p").blocks, 2);
}

#[test]
fn command_block_event_indexes_metadata_entry() {
    // 防御路径：当前树内无后端发布 CommandBlock 变体（PtyBackend/TmuxBackend
    // 仅 Output/PaneDestroyed）。若到达 → 仅元数据入索引（事件不携字节/输出：
    // output 空串、零宽区间），不 panic。
    let mut store = ScrollbackStore::new(1024, 4096);
    store.ingest_event(&SessionEvent::CommandBlock {
        pane: "p".to_owned(),
        command: "ls -la".to_owned(),
        exit_code: Some(0),
        structured: true,
    });
    // 未知 pane 的 CommandBlock → 忽略（不创建 pane 状态）。
    store.ingest_event(&SessionEvent::CommandBlock {
        pane: "ghost".to_owned(),
        command: "ignored".to_owned(),
        exit_code: None,
        structured: false,
    });
    assert!(store.read_lines("ghost", None).is_none());

    // 已存在 pane：摄入输出后再收 CommandBlock → 元数据条目入索引。
    store.ingest_event(&output("p", b"hello\n"));
    store.ingest_event(&SessionEvent::CommandBlock {
        pane: "p".to_owned(),
        command: "ls -la".to_owned(),
        exit_code: Some(0),
        structured: true,
    });
    assert_eq!(pane_stat(&store.stats(), "p").blocks, 1);
    let blocks = store.blocks("p");
    assert_eq!(blocks[0].command, "ls -la");
    assert_eq!(blocks[0].exit_code, Some(0));
    assert!(blocks[0].output.is_empty(), "事件不携输出 → 空串（诚实）");
}

// ---------------------------------------------------------------------------
// 全局帽（M5）：LRU = 最旧 last_ingest 先淘汰；循环淘汰跨 pane
// ---------------------------------------------------------------------------

#[tokio::test]
async fn global_cap_lru_oldest_last_ingest_evicted_first() {
    // per-pane 帽充足（1000），全局帽 50 触发 LRU 淘汰。
    // LRU 判定键 = last_ingest（摄入活动新近度）：pane-a 先摄入（较旧）→
    // 超额字节先从 pane-a 弹出；pane-b 保持完整。
    let mut store = ScrollbackStore::new(1000, 50);
    store.ingest_event(&output("a", &[b'a'; 30]));
    // 时间错开：LRU 次序确定性（Instant 分辨率 ≪ 10 ms）。
    tokio::time::sleep(Duration::from_millis(10)).await;
    store.ingest_event(&output("b", &[b'b'; 30]));
    // 总量 60 > 50 → 淘汰 10：LRU pane-a 弹出最旧 10 → a 保留 20、b 完整 30。
    let stats = store.stats();
    assert_eq!(pane_stat(&stats, "a").bytes, 20);
    assert_eq!(pane_stat(&stats, "a").evicted_bytes, 10);
    assert_eq!(pane_stat(&stats, "b").bytes, 30);
    assert_eq!(pane_stat(&stats, "b").evicted_bytes, 0);
    assert_eq!(stats.total_bytes, 50);
    // 诚实标记：被淘汰 pane → truncated=true；未淘汰 pane → false。
    assert!(store.read_lines("a", None).unwrap().truncated);
    assert!(!store.read_lines("b", None).unwrap().truncated);
}

#[tokio::test]
async fn global_cap_cyclic_eviction_spills_to_next_lru_pane() {
    // 循环淘汰：LRU pane 字节不足以覆盖超额 → 溢出到次旧 pane。
    // per-pane 1000、全局 25：a 10 字节（旧）、b 30 字节（新）→ 总量 40 →
    // 超额 15 → a 弹出全部 10 → 仍欠 5 → b 弹出最旧 5 → a=0、b=25。
    let mut store = ScrollbackStore::new(1000, 25);
    store.ingest_event(&output("a", &[b'a'; 10]));
    tokio::time::sleep(Duration::from_millis(10)).await;
    store.ingest_event(&output("b", &[b'b'; 30]));
    let stats = store.stats();
    assert_eq!(pane_stat(&stats, "a").bytes, 0, "LRU pane 应首先被掏空");
    assert_eq!(pane_stat(&stats, "b").bytes, 25);
    assert_eq!(stats.total_bytes, 25);
    // pane 存在但字节全淘汰：读取 = 空行集 + truncated=true（诚实：不伪装
    // "无数据"，也不误报 unknown pane）。
    let read = store.read_lines("a", None).unwrap();
    assert!(read.lines.is_empty());
    assert!(read.truncated);
}

// ---------------------------------------------------------------------------
// stats 形态
// ---------------------------------------------------------------------------

#[test]
fn stats_reports_caps_totals_and_sorted_panes() {
    let mut store = ScrollbackStore::new(100, 500);
    // 摄入次序 b → a：stats.panes 应按 pane id 排序（确定性）。
    store.ingest_event(&output("b", b"bb"));
    store.ingest_event(&output("a", b"aa"));
    let stats = store.stats();
    assert_eq!(stats.per_pane_cap, 100);
    assert_eq!(stats.global_cap, 500);
    assert_eq!(stats.total_bytes, 4);
    let ids: Vec<&str> = stats.panes.iter().map(|p| p.pane.as_str()).collect();
    assert_eq!(ids, vec!["a", "b"], "panes 应按 id 升序");
    assert_eq!(pane_stat(&stats, "a").bytes, 2);
    assert_eq!(pane_stat(&stats, "a").blocks, 0);
    assert_eq!(pane_stat(&stats, "a").evicted_bytes, 0);
}

// ---------------------------------------------------------------------------
// PaneDestroyed：移除全部状态
// ---------------------------------------------------------------------------

#[test]
fn pane_destroyed_removes_all_state() {
    let mut store = ScrollbackStore::new(1024, 4096);
    store.ingest_event(&output("p1", b"data-one\n"));
    store.ingest_event(&output("p2", b"data-two\n"));
    store.ingest_event(&SessionEvent::PaneDestroyed {
        pane: "p1".to_owned(),
    });
    assert!(store.read_lines("p1", None).is_none(), "销毁 pane 应移除");
    let stats = store.stats();
    assert_eq!(stats.panes.len(), 1);
    assert_eq!(stats.total_bytes, 9, "销毁 pane 的字节应从全局总量扣除");
    // 未知 pane 销毁 → 无 panic、无副作用。
    store.ingest_event(&SessionEvent::PaneDestroyed {
        pane: "ghost".to_owned(),
    });
    assert_eq!(store.stats().panes.len(), 1);
    // pane id 复用（销毁后重新摄入）→ 全新状态。
    store.ingest_event(&output("p1", b"fresh\n"));
    assert_eq!(
        store.read_lines("p1", None).unwrap().lines,
        vec!["fresh".to_owned()]
    );
}

// ---------------------------------------------------------------------------
// UTF-8 鲁棒性：lossy，不 panic
// ---------------------------------------------------------------------------

#[test]
fn utf8_multibyte_split_across_events_reassembles() {
    let mut store = ScrollbackStore::new(1024, 4096);
    // "é" = 0xc3 0xa9 跨事件分片：环持有连续字节流 → 重组完整。
    store.ingest_event(&output("p", b"caf\xc3"));
    store.ingest_event(&output("p", b"\xa9\n"));
    assert_eq!(
        store.read_lines("p", None).unwrap().lines,
        vec!["café".to_owned()]
    );
}

#[test]
fn utf8_eviction_mid_char_is_lossy_not_panic() {
    let mut store = ScrollbackStore::new(4, 4096);
    // "é"(2 字节) + "ab" = 4 字节（无淘汰）；再摄入 1 字节 → 淘汰 1 →
    // 环从 0xa9 开始（切断多字节字符）→ lossy 替换符，不 panic。
    store.ingest_event(&output("p", b"\xc3\xa9ab"));
    store.ingest_event(&output("p", b"c"));
    let read = store.read_lines("p", None).unwrap();
    assert_eq!(read.lines.len(), 1);
    assert!(
        read.lines[0].contains('\u{fffd}'),
        "切断的字符应以替换符呈现：{:?}",
        read.lines[0]
    );
    // 纯非法字节流 → lossy，不 panic。
    store.ingest_event(&output("q", &[0xff, 0xfe, 0x80]));
    let _ = store.read_lines("q", None);
}

// ---------------------------------------------------------------------------
// collector：bus → store；bus 关闭 → 干净退出
// ---------------------------------------------------------------------------

#[tokio::test]
async fn collector_ingests_bus_events_and_exits_cleanly_on_bus_close() {
    let bus = EventBus::new(16);
    let store = Arc::new(std::sync::Mutex::new(ScrollbackStore::new(1024, 4096)));
    let collector = spawn_collector(bus.clone(), Arc::clone(&store));

    // 发布 → collector 摄入（有界轮询等待，非 sleep 竞态）。
    bus.publish(output("pane-1", b"via-bus\n"))
        .expect("publish");
    bus.publish(output("pane-1", b"second-line\n"))
        .expect("publish");
    wait_ingested(&store, "pane-1", 19).await;
    let read = store.lock().unwrap().read_lines("pane-1", None).unwrap();
    assert_eq!(
        read.lines,
        vec!["via-bus".to_owned(), "second-line".to_owned()]
    );

    // 全部 sender drop（bus 关闭）→ collector 任务干净退出（无悬挂、无 panic）。
    drop(bus);
    match tokio::time::timeout(Duration::from_secs(5), collector).await {
        Ok(join) => join.expect("collector 任务应正常退出（不 panic）"),
        Err(_) => panic!("bus 关闭后 collector 未退出（悬挂）"),
    }
}
