//! 上下文源适配器（T5）：`context` crate（[`ContextAssembler`] + `scratch`）
//! → [`protocol::ipc::ContextSource`] DTO 转换层（daemon 侧持有）。
//!
//! 架构注（与 [`crate::daemon`] 的 `RepoIndexSource` / `JointStoreSource`
//! 同一约定）：protocol 生产依赖**不**含 context（线格式 = protocol 自有 DTO
//! 与源 trait）；本适配器为依赖方向 tessd → context、tessd → protocol 的
//! 转换层。锁毒化恢复（`into_inner`）与 [`crate::scrollback`] 同策略
//! （守护进程可用性优先）。
//!
//! # 职责（brief T5）
//!
//! - [`ContextSource::assemble`]：静态层（AGENTS.md 向上查找 + 环境元数据）/
//!   动态层（近期失败 → JIT 符号/文件）；D15 预算强制（[`ContextAssembler::
//!   enforce_budget`]）+ **事件总线告警**（[`SessionEvent::ContextWarning`]，
//!   截断/warning 逐条发布）。**需 workspace 索引**——无 → 结构化错误
//!   （"workspace not configured"，诚实——R15 fail-closed 源侧）。
//! - [`ContextSource::archive`]：store 全块（panes 升序）+ joint 事件 →
//!   [`context::scratch::archive_session`]（唯一子目录 `archive-<millis>-
//!   <pid>-<counter>`）。**无需 workspace**（无 joint → 空 joints）。
//! - [`ContextSource::restore`]：sidecar（或其父目录——归一）→ sha256 自洽
//!   锚 → [`context::scratch::restore_archive`] → DTO。
//!
//! # 诚实边界（文档钉扎）
//!
//! - **path-only restore 的完整性锚**：IPC 调用方只持有路径（非完整
//!   [`context::scratch::ArchiveRef`]）→ 适配器从字节计算 sha256 → 校验
//!   **自洽**（文件与自身哈希一致）。provenance 锚（"归档时的原始 sha"）
//!   仅当调用方持有真实 [`ArchiveRef`] 时有意义——本路径不伪造跨来源校验。
//! - **静态层 pane/cwd**：daemon 多 pane → `cwd` = workspace 根（AGENTS.md
//!   向上查找起点）；`pane` = store 首 pane（升序）或 "daemon"（无 pane）。
//! - `PathBuf` 经 serde 要求 UTF-8（非 UTF-8 → 归档 Err，不静默——
//!   [`context::scratch`] 同约定）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use context::assemble::{ContextAssembler, SessionEnv};
use context::index::{RepoIndex, repo_state_at};
use context::joint::JointStore;
use protocol::ipc::{
    ArchiveRefDto, AssembledSliceDto, ContextLayerDto, ContextSource, JointEventDto,
    RestoredContextDto,
};
use session::SessionEvent;
use session::bus::EventBus;
use sha2::{Digest, Sha256};

use crate::daemon::{command_block_dto, repo_state_dto};
use crate::scrollback::ScrollbackStore;

/// [`ContextSource`] 的 daemon 实现（见模块文档）。
pub struct ContextDaemonSource {
    /// 共享索引（assemble 静态/动态层；`None` → assemble 结构化错误）。
    index: Option<Arc<Mutex<RepoIndex>>>,
    /// 共享联合事件存储（动态层失败窗口 + archive joints；`None` → 空）。
    joint: Option<Arc<Mutex<JointStore>>>,
    /// workspace 根（静态层 cwd 基准 + branch 现场读取；`None` → 无 workspace）。
    root: Option<PathBuf>,
    /// 共享 scrollback 存储（archive 全块来源；pane 升序）。
    store: Arc<Mutex<ScrollbackStore>>,
    /// 事件总线（D15 截断/warning 告警发布）。
    bus: EventBus,
    /// token 预算持有者（D15；`--context-budget`）。
    assembler: ContextAssembler,
    /// 归档根目录（每归档唯一子目录）。
    archive_dir: PathBuf,
    /// 会话 shell（静态层元数据；daemon `default_shell()`）。
    shell: String,
    /// 归档子目录计数器（同毫秒内唯一性）。
    archive_counter: AtomicU64,
}

impl ContextDaemonSource {
    /// 以共享句柄 + 配置创建（daemon 接线入口；测试直接构造）。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        index: Option<Arc<Mutex<RepoIndex>>>,
        joint: Option<Arc<Mutex<JointStore>>>,
        root: Option<PathBuf>,
        store: Arc<Mutex<ScrollbackStore>>,
        bus: EventBus,
        assembler: ContextAssembler,
        archive_dir: PathBuf,
        shell: String,
    ) -> Self {
        Self {
            index,
            joint,
            root,
            store,
            bus,
            assembler,
            archive_dir,
            shell,
            archive_counter: AtomicU64::new(0),
        }
    }

    /// 近期联合事件（时间序；joint 锁内克隆 → 释放，避免嵌套持锁）。
    fn recent_joints(&self) -> Vec<context::joint::JointEvent> {
        self.joint
            .as_ref()
            .map(|j| {
                j.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .query(None, None)
                    .into_iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 静态层展示 pane：store 首 pane（升序，确定性）或 "daemon"（无 pane）。
    fn primary_pane(&self) -> String {
        self.store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats()
            .panes
            .first()
            .map(|p| p.pane.clone())
            .unwrap_or_else(|| "daemon".to_owned())
    }

    /// 唯一归档子目录：`archive-<millis>-<pid>-<counter>`（同毫秒内 counter
    /// 保唯一；跨进程 pid 保唯一）。
    fn unique_archive_dir(&self) -> PathBuf {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let pid = std::process::id();
        let counter = self.archive_counter.fetch_add(1, Ordering::Relaxed);
        self.archive_dir
            .join(format!("archive-{millis}-{pid}-{counter}"))
    }

    /// restore 路径归一：文件 → 原样；目录 → join `context.jsonl`。
    fn normalize_restore_path(path: &str) -> PathBuf {
        let p = PathBuf::from(path);
        if p.is_dir() {
            p.join("context.jsonl")
        } else {
            p
        }
    }
}

impl ContextSource for ContextDaemonSource {
    fn assemble(&self, layer: ContextLayerDto) -> Result<AssembledSliceDto, String> {
        // workspace 索引必需（assemble 静态/动态层均消费 RepoIndex）。
        let index = self
            .index
            .as_ref()
            .ok_or_else(|| "workspace not configured".to_owned())?;
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| "workspace not configured".to_owned())?;

        // 动态层：先克隆 joints（释放 joint 锁——避免 index→joint 嵌套持锁；
        // 锁序无环但避免不必要持有）。
        let joints = match layer {
            ContextLayerDto::Dynamic => self.recent_joints(),
            ContextLayerDto::Static => Vec::new(),
        };

        // 静态层 SessionEnv：cwd = workspace 根；branch = 现场 git（锁无关）。
        let env = SessionEnv {
            shell: self.shell.clone(),
            cwd: root.clone(),
            pane: self.primary_pane(),
            branch: repo_state_at(root).branch,
        };

        // 组装（index 锁内——assemble_static/dynamic 均消费 &RepoIndex）。
        let slice = {
            let idx = index.lock().unwrap_or_else(|e| e.into_inner());
            match layer {
                ContextLayerDto::Static => self.assembler.assemble_static(&idx, &env),
                ContextLayerDto::Dynamic => self.assembler.assemble_dynamic(&joints, &idx),
            }
        };

        // D15 预算强制 + 事件总线告警（截断/warning 逐条——诚实降级可观测）。
        let slice = self.assembler.enforce_budget(slice);
        for warning in &slice.warnings {
            let _ = self.bus.publish(SessionEvent::ContextWarning {
                message: warning.clone(),
            });
        }

        Ok(AssembledSliceDto {
            text: slice.text,
            tokens_estimate: slice.tokens_estimate,
            truncated: slice.truncated,
            warnings: slice.warnings,
        })
    }

    fn archive(&self) -> Result<ArchiveRefDto, String> {
        // store 全块（panes 升序——确定性；每 pane 块序）。
        let blocks = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let stats = store.stats();
            let mut blocks = Vec::new();
            for pane in &stats.panes {
                blocks.extend(store.blocks(&pane.pane));
            }
            blocks
        };
        // joint 事件（无 workspace → 空）。
        let joints = self.recent_joints();

        let dir = self.unique_archive_dir();
        let r = context::scratch::archive_session(&blocks, &joints, &dir)
            .map_err(|e| format!("archive write failed: {e}"))?;

        Ok(ArchiveRefDto {
            // 非 UTF-8 路径诚实降级（替换符）——restore 经 path 消费时同约定。
            path: r.path.to_string_lossy().into_owned(),
            sha256: r.sha256,
            block_count: r.block_count,
            event_count: r.event_count,
        })
    }

    fn restore(&self, path: &str) -> Result<RestoredContextDto, String> {
        let sidecar = Self::normalize_restore_path(path);
        if !sidecar.is_file() {
            return Err(format!(
                "archive sidecar not found: {} (pass the context.jsonl path or its parent directory)",
                sidecar.display()
            ));
        }
        // path-only 调用方：sha256 锚 = 文件自洽（从字节计算——见模块文档
        // 诚实边界；不伪造跨来源校验）。
        let bytes = std::fs::read(&sidecar).map_err(|e| format!("read archive: {e}"))?;
        let sha256 = hex_sha256(&bytes);
        let r = context::scratch::ArchiveRef {
            path: sidecar,
            sha256,
            // 计数为元数据（restore_archive 不重复校验——往返 diff 测试承载）。
            block_count: 0,
            event_count: 0,
        };
        let restored =
            context::scratch::restore_archive(&r).map_err(|e| format!("restore failed: {e}"))?;

        Ok(RestoredContextDto {
            blocks: restored.blocks.iter().map(command_block_dto).collect(),
            joints: restored
                .joints
                .iter()
                .map(|j| JointEventDto {
                    block: command_block_dto(&j.block),
                    repo: repo_state_dto(j.repo.clone()),
                    dirty_under_cwd: j
                        .dirty_under_cwd
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect(),
                })
                .collect(),
        })
    }
}

/// sha256 → 小写 hex（与 [`context::scratch`] 同策略——无 hex 依赖）。
fn hex_sha256(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in Sha256::digest(bytes) {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
