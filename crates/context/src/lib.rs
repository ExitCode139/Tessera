//! Context Engine（设计文档 §4.5）：本系统与"在终端里加一个聊天框"的本质区别。
//!
//! 职责：
//! - scrollback 结构化：依赖 shell integration 标记（OSC 133）切分命令块
//! - 代码库索引 × 会话事件融合：联合事件（"代码库状态 × 会话动作"）
//! - 长会话三层压缩与可恢复性（静态/动态/持久 + scratch 归档）
//!
//! 生效边界（设计文档 §4.5，v0.3）：对自有 runtime 全量生效；
//! 对外部 ACP agent 以拉取式为主（经 MCP 工具取用）。
//!
//! Phase 0 进展（Task 5）：OSC 133 增量解析器（[`osc133`]）与命令块组装器
//! （[`blocks`]）已实现——消费 shell integration 标记流，产出 [`CommandBlock`]；
//! 无标记流退化为 `structured=false` 块（§4.5(5)）。
//!
//! Phase 1 进展（T5）：三层上下文组装（[`assemble`]——静态/动态层 + token
//! 预算强制）与 scratch 归档/恢复（[`scratch`]——markdown + sidecar jsonl，
//! 无损往返）已实现。

pub mod assemble;
pub mod blocks;
pub mod index;
pub mod joint;
pub mod osc133;
pub mod scratch;

use serde::{Deserialize, Serialize};

/// 结构化命令块（设计文档 §4.5(1)）：Context Engine 的基本单元。
///
/// serde（T5）：scratch 归档 sidecar（context.jsonl）无损往返消费——
/// 全部字段可 serde（`PathBuf` 不出现于本结构；cwd 为 `Option<String>`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandBlock {
    /// 来源 pane。
    pub pane: String,
    /// 命令文本。
    pub command: String,
    /// 命令执行时的工作目录。
    pub cwd: Option<String>,
    /// 退出码（shell integration 缺失时为 None）。
    pub exit_code: Option<i32>,
    /// 命令输出。
    pub output: String,
    /// 执行时长（毫秒，B→D：命令开始至退出，R11——不含用户键入延迟；退化块为 None）。
    pub duration_ms: Option<u64>,
    /// 时间戳（RFC 3339，UTC；命令开始 B 时刻，R11）。
    pub timestamp: Option<String>,
    /// 是否结构化。`false` 表示退化块（全屏 TUI / ssh / 未注入 integration），
    /// agent 取用时得到明确的退化标记，而不是被误导性的结构（§4.5(5)）。
    pub structured: bool,
}
