//! append-only 审计日志（设计文档 §4.6、§9.2）。
//!
//! 内容边界（Phase 0）：**只记命令文本 + 用户决策，绝不记命令输出**——避免
//! 敏感数据大规模落盘。脱敏规则与静态加密属 Phase 1（§9.2、风险 6）；
//! "不可变"的哈希链实现口径（§4.6）亦属 Phase 1。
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
