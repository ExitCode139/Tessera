//! 联合事件 v1（T3；设计基线 D9：命令执行 × 仓库状态融合）。
//!
//! 实现要点（brief Step 3 + controller rulings + fix round）：
//! - [`compose`]：CommandBlock × repo_state × dirty_under_cwd
//!   （cwd 前缀过滤——[std::path::Path::starts_with] 组件级语义）。
//!   **fix round Important 3**：compose 收 `&RepoState`（调用方经
//!   [context::index::repo_state_at] 锁无关计算——仅需 root，git shell-out
//!   不读索引状态）→ collector 路径不持索引锁、不排队于后台扫描；
//! - block.cwd = None → dirty_under_cwd 空（无法归属，诚实——不猜）；
//! - [`JointStore`]：cap 10_000，淘汰最旧 + [JointStore::dropped] 诚实
//!   计数（不静默丢弃）；
//! - query(pane, since)：pane 过滤 + since（摄入时刻）过滤。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::CommandBlock;
use crate::index::RepoState;

/// 联合事件存储容量（brief 钉扎：cap 10_000）。
const CAP: usize = 10_000;

/// 联合事件：命令块 × 仓库状态 × cwd 下 dirty 文件。
///
/// serde + PartialEq（T5）：scratch 归档 sidecar（context.jsonl）无损往返
/// 消费 + 往返 diff 验证（RestoredContext 比较）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JointEvent {
    /// 命令块（原样）。
    pub block: CommandBlock,
    /// 组合时刻的仓库状态（现场——[context::index::repo_state_at] 无缓存）。
    pub repo: RepoState,
    /// repo.dirty 中位于 block.cwd 前缀下的文件（绝对路径；cwd=None → 空）。
    pub dirty_under_cwd: Vec<PathBuf>,
}

/// 组合一个联合事件：block × repo_state × cwd 前缀过滤的 dirty。
///
/// **锁无关**（fix round Important 3）：repo 状态由调用方提供
/// （[context::index::repo_state_at]——仅需 root）；本函数不持任何索引锁。
pub fn compose(block: &CommandBlock, repo: &RepoState) -> JointEvent {
    let dirty_under_cwd = match block.cwd.as_deref() {
        // cwd 前缀过滤（组件级——"/a/sub2" 不匹配 "/a/sub"）。
        Some(cwd) => {
            let cwd = PathBuf::from(cwd);
            repo.dirty
                .iter()
                .filter(|p| p.starts_with(&cwd))
                .cloned()
                .collect()
        }
        // 无法归属 → 空（诚实，不猜）。
        None => Vec::new(),
    };
    JointEvent {
        block: block.clone(),
        repo: repo.clone(),
        dirty_under_cwd,
    }
}

/// 联合事件存储：cap [CAP]，诚实丢弃标记（淘汰最旧 + dropped 计数）。
#[derive(Debug, Default)]
pub struct JointStore {
    events: VecDeque<(SystemTime, JointEvent)>,
    dropped: usize,
}

impl JointStore {
    /// 新建空存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一个事件（摄入时刻 = 现在）；超 cap → 淘汰最旧 + dropped += 1。
    pub fn push(&mut self, evt: JointEvent) {
        self.events.push_back((SystemTime::now(), evt));
        while self.events.len() > CAP {
            self.events.pop_front();
            self.dropped += 1;
        }
    }

    /// 查询：pane 过滤 + since（摄入时刻 ≥ since）过滤。
    pub fn query(&self, pane: Option<&str>, since: Option<SystemTime>) -> Vec<&JointEvent> {
        self.events
            .iter()
            .filter(|(_, e)| pane.is_none_or(|p| e.block.pane == p))
            .filter(|(t, _)| since.is_none_or(|s| *t >= s))
            .map(|(_, e)| e)
            .collect()
    }

    /// 诚实丢弃计数（cap 淘汰条数）。
    pub fn dropped(&self) -> usize {
        self.dropped
    }
}
