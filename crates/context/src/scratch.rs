//! scratch 归档/恢复（T5；三层之持久层——D16 "持久经 archive/restore"）。
//!
//! # 形态（brief 接口钉扎）
//!
//! [`archive_session`]：命令块 + 联合事件 → **可读 markdown**
//! （`context.md`——人读）+ **sidecar jsonl**（`context.jsonl`——恢复保真：
//! 每行一个 tagged JSON 对象 `{"kind":"block"|"joint", ...}`）→
//! [`ArchiveRef`]（sidecar 路径 + sha256 + 计数）。
//!
//! [`restore_archive`]：读 sidecar → **sha256 完整性校验**（锚 = 调用方持有
//! 的 [`ArchiveRef`]——archive_session 返回值；篡改 → 诚实 Err）→ 逐行解析
//! → [`RestoredContext`]。无损性由往返 diff 测试钉扎（blocks/joints
//! PartialEq 逐字段相等）。
//!
//! # 目录约定（session-scoped）
//!
//! `dir` 由调用方给出（daemon：archive 根下唯一命名子目录——
//! `archive-<millis>-<pid>-<counter>`，见 tessd 侧；测试：临时目录）。
//! [`archive_session`] `create_dir_all` + 写两文件；`ArchiveRef.path` =
//! sidecar（jsonl）路径——恢复只消费 sidecar（markdown 为人读投影，非
//! 恢复源——单一无损真值源）。
//!
//! # 诚实边界
//!
//! - `PathBuf` 字段经 serde 要求 UTF-8 路径（非 UTF-8 → 归档 Err，不静默）；
//! - 计数（block_count/event_count）为元数据（展示/调用方校验）；
//!   `restore_archive` 校验 sha256 + 结构（未知 kind / 畸形行 → Err），
//!   不重复校验计数（往返 diff 测试承载无损证明）。

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::CommandBlock;
use crate::joint::JointEvent;

/// 归档引用（[`archive_session`] 返回；[`restore_archive`] 消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveRef {
    /// sidecar jsonl 路径（恢复唯一真值源）。
    pub path: PathBuf,
    /// sidecar 字节的 sha256（hex 小写 64 位——完整性锚）。
    pub sha256: String,
    /// 归档命令块数。
    pub block_count: u64,
    /// 归档联合事件数。
    pub event_count: u64,
}

/// 恢复的上下文（[`restore_archive`] 返回；无损往返语义）。
/// `PartialEq`（非 `Eq`——[`CommandBlock`] 仅 PartialEq）。
#[derive(Debug, Clone, PartialEq)]
pub struct RestoredContext {
    /// 命令块（归档序）。
    pub blocks: Vec<CommandBlock>,
    /// 联合事件（归档序）。
    pub joints: Vec<JointEvent>,
}

/// sidecar 行判别（tagged JSONL——kind 判别，与 protocol 审计载荷同风格）。
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SidecarLine {
    /// 命令块行。
    Block { block: CommandBlock },
    /// 联合事件行。
    Joint { joint: JointEvent },
}

/// 归档一个会话：blocks + joints → `dir` 下 `context.md`（可读）+
/// `context.jsonl`（恢复保真）→ [`ArchiveRef`]。
///
/// 写入语义：`create_dir_all(dir)` + 两文件覆写写（daemon 侧唯一命名子目录
/// 消除碰撞；同目录重复调用 = 覆写——诚实行为，文档钉扎）。
pub fn archive_session(
    blocks: &[CommandBlock],
    joints: &[JointEvent],
    dir: &Path,
) -> io::Result<ArchiveRef> {
    std::fs::create_dir_all(dir)?;

    // sidecar（恢复真值源）：tagged JSONL，blocks 先（归档序）后 joints。
    let mut sidecar = String::new();
    for b in blocks {
        let line = SidecarLine::Block { block: b.clone() };
        sidecar.push_str(
            &serde_json::to_string(&line)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        );
        sidecar.push('\n');
    }
    for j in joints {
        let line = SidecarLine::Joint { joint: j.clone() };
        sidecar.push_str(
            &serde_json::to_string(&line)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        );
        sidecar.push('\n');
    }

    let sidecar_path = dir.join("context.jsonl");
    std::fs::write(&sidecar_path, sidecar.as_bytes())?;
    let sha256 = hex_encode(&Sha256::digest(sidecar.as_bytes()));

    // markdown（人读投影——非恢复源）。
    let md = render_markdown(blocks, joints);
    std::fs::write(dir.join("context.md"), md.as_bytes())?;

    Ok(ArchiveRef {
        path: sidecar_path,
        sha256,
        block_count: blocks.len() as u64,
        event_count: joints.len() as u64,
    })
}

/// 恢复归档：读 [`ArchiveRef::path`] → sha256 完整性校验（不匹配 → Err）→
/// 逐行解析 sidecar → [`RestoredContext`]。畸形行 / 未知 kind → 诚实 Err。
pub fn restore_archive(r: &ArchiveRef) -> io::Result<RestoredContext> {
    let bytes = std::fs::read(&r.path)?;
    let actual = hex_encode(&Sha256::digest(&bytes));
    if actual != r.sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "archive integrity check failed: sha256 mismatch (expected {}, got {}) — sidecar tampered or corrupt",
                r.sha256, actual
            ),
        ));
    }

    let mut blocks = Vec::new();
    let mut joints = Vec::new();
    for (idx, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: SidecarLine = serde_json::from_str(trimmed).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed archive sidecar line {}: {e}", idx + 1),
            )
        })?;
        match parsed {
            SidecarLine::Block { block } => blocks.push(block),
            SidecarLine::Joint { joint } => joints.push(joint),
        }
    }
    Ok(RestoredContext { blocks, joints })
}

/// markdown 渲染（人读投影）：头部计数 + 命令块节 + 联合事件节。
fn render_markdown(blocks: &[CommandBlock], joints: &[JointEvent]) -> String {
    let mut md = String::new();
    md.push_str("# Tessera session archive\n\n");
    md.push_str(&format!("- blocks: {}\n", blocks.len()));
    md.push_str(&format!("- joint events: {}\n", joints.len()));
    md.push_str(
        "\n> Recovery source: context.jsonl (sidecar). This file is a human-readable projection.\n",
    );

    md.push_str("\n## Command blocks\n");
    if blocks.is_empty() {
        md.push_str("\n(no command blocks)\n");
    }
    for (i, b) in blocks.iter().enumerate() {
        md.push_str(&format!(
            "\n### {}. {} [{}] `{}` (exit {})\n",
            i + 1,
            b.timestamp.as_deref().unwrap_or("(no timestamp)"),
            b.pane,
            b.command,
            b.exit_code.map_or("?".to_owned(), |c| c.to_string()),
        ));
        if let Some(cwd) = &b.cwd {
            md.push_str(&format!("cwd: {cwd}\n"));
        }
        if !b.structured {
            md.push_str("(degenerate block: no shell integration marks)\n");
        }
        md.push_str("```text\n");
        md.push_str(&b.output);
        if !b.output.ends_with('\n') {
            md.push('\n');
        }
        md.push_str("```\n");
    }

    md.push_str("\n## Joint events\n");
    if joints.is_empty() {
        md.push_str("\n(no joint events)\n");
    }
    for (i, j) in joints.iter().enumerate() {
        let b = &j.block;
        md.push_str(&format!(
            "\n### {}. {} [{}] `{}` (exit {})\n",
            i + 1,
            b.timestamp.as_deref().unwrap_or("(no timestamp)"),
            b.pane,
            b.command,
            b.exit_code.map_or("?".to_owned(), |c| c.to_string()),
        ));
        md.push_str(&format!(
            "repo: {} @ {}\n",
            if j.repo.branch.is_empty() {
                "(no branch)"
            } else {
                j.repo.branch.as_str()
            },
            if j.repo.head.is_empty() {
                "(no head)"
            } else {
                j.repo.head.as_str()
            },
        ));
        if !j.dirty_under_cwd.is_empty() {
            md.push_str("dirty under cwd:\n");
            for p in &j.dirty_under_cwd {
                md.push_str(&format!("- {}\n", p.display()));
            }
        }
    }
    md
}

/// 小写 hex 编码（sha256 → 64 位 hex；无 hex 依赖——与 protocol 审计同策略）。
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
