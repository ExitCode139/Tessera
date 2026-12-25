//! append-only 审计日志 v1（设计文档 §4.6、§9.2）——**legacy 只读历史**。
//!
//! Phase 1（Task 1）起，写入路径全面切换到 [`crate::audit_v2`]（SHA-256
//! 哈希链 + 脱敏，§4.6 "不可变"口径与 §9.2 风险 6 的实现）：daemon 永不
//! 再写 v1 格式。本模块保留两类用途：
//! - [`verify_chain`](crate::audit_v2::verify_chain) 的 legacy 前缀段报告
//!   （历史 `audit.jsonl` 只读验证；文件名常量
//!   [`LEGACY_AUDIT_FILENAME`](crate::audit_v2::LEGACY_AUDIT_FILENAME)）；
//! - 共享工具：`now_rfc3339`（时间戳同源）、`truncate_args_summary`
//!   （200 字符参数摘要边界，v2 ToolCall 沿用）。
//!
//! 内容边界（Phase 0 起始终有效）：**只记命令文本 + 用户决策，绝不记命令
//! 输出**——避免敏感数据大规模落盘。
//!
//! 格式：JSONL（每行一个 JSON 对象），append-only；每次写入后立即 flush
//! （brief Step 3）。无网络监听：仅本地文件。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::ApprovalDecision;

/// 单条审计记录（§4.6：来源 agent、会话、pane、命令、用户决策）。
///
/// `decision` 语义：`None` = pending（`request_injection` 时写入）；
/// `Some(Approve/Reject)` = 用户决策（`resolve` 时追加）。append-only：
/// pending 与决策是两条独立记录，绝不修改已写入的行。
///
/// 仅 Serialize（Phase 0）：不实现 Deserialize——程序化读取审计日志属
/// 人工排查/Phase 1 工具链关注点（YAGNI）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditEntry {
    /// RFC 3339 UTC 时间戳（秒精度，`YYYY-MM-DDTHH:MM:SSZ`）。
    pub ts: String,
    /// 来源 agent 名称。
    pub agent: String,
    /// agent 会话标识；无会话上下文时为 `null`。
    pub session: Option<String>,
    /// 目标 pane。
    pub pane: String,
    /// 请求注入的命令文本（内容边界：只记命令，绝不记输出）。
    pub command: String,
    /// 用户决策：`null` = pending；`"approve"` / `"reject"` = 已决策。
    pub decision: Option<ApprovalDecision>,
}

/// 工具调用审计记录（Task 7，P4：全部工具调用——含只读——均审计，构成
/// §9.1"上下文外发可见"的本地记录）。
///
/// **schema 选择（controller note 4）**：与 [`AuditEntry`] 同写一个 JSONL
/// 文件，以 `record` 字段判别（常量 `"tool_call"`）；[`AuditEntry`] 无该
/// 字段（缺席 = 审批记录）。由此：
/// - 旧条目保持可被 naive line reader 解析（每行一个 JSON 对象，不变）；
/// - [`AuditEntry`] 六字段边界**原样不动**（不加工具字段、绝不加输出字段）；
/// - append-only + 每次写入 flush 不变。
///
/// 内容边界：只记工具名 + 参数摘要（[`truncate_args_summary`] 截断），
/// **绝不记 scrollback 内容 / 命令输出**（与 [`AuditEntry`] 同一边界）。
///
/// 注入类工具（`terminal.send_input`）**不写**本记录：其审计由 bridge 的
/// pending / 决策记录覆盖（含命令文本与决策，信息更丰富）——避免重复；
/// 只读工具（`session.list` / `terminal.read_scrollback`）由 IPC server
/// 侧写本记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCallEntry {
    /// RFC 3339 UTC 时间戳（秒精度，与 [`AuditEntry::ts`] 同源）。
    pub ts: String,
    /// 来源 agent 标签（IPC server 实例级标签；逐调用身份属 Phase 1）。
    pub agent: String,
    /// agent 会话标识；Phase 0 MCP 流无会话上下文 → `null`。
    pub session: Option<String>,
    /// 目标 pane；无 pane 上下文的工具（如 `session.list`）为 `null`。
    pub pane: Option<String>,
    /// 判别字段：常量 `"tool_call"`（[`AuditEntry`] 无此字段 = 审批记录）。
    pub record: &'static str,
    /// 工具名（如 `terminal.read_scrollback`）。
    pub tool: String,
    /// 参数摘要（`key=value` 对，截断至 200 字符；空参数为空串）。
    pub args: String,
}

/// append-only JSONL 审计日志：持有 append 模式文件句柄，每条记录写入后 flush。
pub struct AuditLog {
    file: File,
}

impl AuditLog {
    /// 以 append 模式打开（缺失则创建）`path` 处的审计日志。
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = OpenOptions::new().append(true).create(true).open(path)?;
        Ok(Self { file })
    }

    /// 追加一条记录：一行 JSON + 换行，写入后立即 flush（brief Step 3：
    /// 每次写入 flush）。
    ///
    /// [`AuditEntry`] 为纯数据，序列化实际不会失败，但仍走 io::Result 通道
    /// 上报而非 panic——错误处理策略与文件 IO 一致。
    pub fn log(&mut self, entry: AuditEntry) -> std::io::Result<()> {
        let mut line = serde_json::to_string(&entry)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        Ok(())
    }

    /// 追加工具调用记录（Task 7）：与 [`AuditLog::log`] 同一写入路径
    /// （一行 JSON + flush），记录类型由 [`ToolCallEntry::record`] 判别。
    pub fn log_tool_call(&mut self, entry: ToolCallEntry) -> std::io::Result<()> {
        let mut line = serde_json::to_string(&entry)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        Ok(())
    }
}

/// 工具调用参数摘要的截断上限（字符）：防御性边界——审计只记摘要，
/// 绝不借摘要通道携带大块内容（内容边界 §9.2）。
const ARGS_SUMMARY_MAX_CHARS: usize = 200;

/// 参数摘要 → 截断字符串（按字符边界，非字节边界：不切断多字节字符）。
pub(crate) fn truncate_args_summary(summary: &str) -> String {
    if summary.chars().count() <= ARGS_SUMMARY_MAX_CHARS {
        return summary.to_owned();
    }
    let mut truncated: String = summary.chars().take(ARGS_SUMMARY_MAX_CHARS).collect();
    truncated.push('…');
    truncated
}

/// 当前 UTC 时间的 RFC 3339 字符串（秒精度）。无第三方时间库（controller
/// note 6）：epoch 秒 → 民用日期用 Howard Hinnant civil-from-days 算法，与
/// `context::blocks::rfc3339` 同源——该函数为私有，且引入 context 依赖超出
/// 本任务依赖清单（brief Files 行），故复制并注明出处。
pub(crate) fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    rfc3339(secs)
}

/// epoch 秒 → RFC 3339（UTC，`YYYY-MM-DDTHH:MM:SSZ`）。纯函数，便于已知向量
/// 钉扎（见下方测试）。
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 天数（自 1970-01-01）→ (年, 月, 日)。Howard Hinnant civil_from_days。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::rfc3339;

    /// 已知向量（与 `context::blocks::rfc3339_known_vectors` 同源）：钉扎复制
    /// 来的 Hinnant civil-from-days 实现——epoch 0、千禧年边界、跨年代日期。
    #[test]
    fn rfc3339_known_vectors() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(946_684_800), "2000-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_000_000_000), "2001-09-09T01:46:40Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    /// 系统时钟路径冒烟：`now_rfc3339` 输出 RFC 3339 秒精度格式。
    #[test]
    fn now_rfc3339_format() {
        let now = super::now_rfc3339();
        assert_eq!(now.len(), 20, "RFC3339 秒精度长度: {now}");
        assert!(now.contains('T'), "date-time separator: {now}");
        assert!(now.ends_with('Z'), "UTC designator: {now}");
    }
}
