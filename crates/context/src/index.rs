//! 代码库索引（T3；设计基线 D9：git 跟踪文件 ∩ tree-sitter 符号提取）。
//!
//! 实现要点（brief Step 2 + controller rulings + fix round）：
//! - **文件集**：`git ls-files -z`（NUL 分隔）∩ 语言扩展名（[lang_for_path]）；
//!   索引锚定仓库根（`git ls-files` 从子目录运行只列子目录——实测钉扎，
//!   tests/index.rs）；非 UTF-8 文件名诚实降级（[git_ls_files] 文档）；
//! - **git = 二进制 shell-out only**（无 libgit2；controller 钉扎）：
//!   `ls-files -z` / `status --porcelain -z` / `rev-parse --abbrev-ref HEAD` /
//!   `rev-parse HEAD`；非 git 目录 → 诚实 Err（不 panic）；
//! - **符号**：tree-sitter 0.26（MSRV 1.77；0.27.x 因 MSRV 1.90 禁用）+ 5
//!   语法（全 MIT）；提取规则 = [symbol_map]（节点 kind → [SymbolKind]）；
//!   **语法选择扩展名感知**（[grammar_for]：`.tsx` → LANGUAGE_TSX——fix
//!   round Important 1）；
//! - **增量**：`git ls-files -z`（新文件集）+ mtime/size diff（[FileMeta]）
//!   → 只重解析 add/modify 文件、删除退出索引（无变更 = 纯 stat 快路径）；
//! - **分块全量扫描**（fix round Important 3）：[RepoIndex::scan_next_batch]
//!   每次处理 ≤ batch 文件、**批间释放索引锁**（调用方持锁）——查询/
//!   repo_state/collector 可交错，避免单锁持有整个扫描时长（→ bus 溢出 →
//!   永久丢失）；批间索引为**部分扫描**状态（查询观察已提交部分——诚实；
//!   `last_scan` 仅完成时设置）；
//! - **repo_state 无缓存 + 锁无关**（Review Focus #4 + fix round Important 3）：
//!   每次现场 shell-out——dirty/commit/切分支即时反映，无陈旧窗口；
//!   [repo_state_at] 仅需 root（git shell-out 不读索引状态）→ daemon
//!   repo_state 臂 / JointFeed compose 路径不排队于后台扫描。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use tree_sitter::Node;

/// 索引语言（T3 v1：5 语言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lang {
    /// Rust（`.rs`）。
    Rust,
    /// TypeScript（`.ts` / `.mts` / `.cts` / `.tsx`）。
    TypeScript,
    /// JavaScript（`.js` / `.jsx` / `.mjs` / `.cjs`）。
    JavaScript,
    /// Python（`.py`）。
    Python,
    /// Bash（`.sh` / `.bash`）。
    Bash,
}

/// 符号种类（映射表见 [symbol_map]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SymbolKind {
    /// 函数（含方法、bash 函数）。
    Function,
    /// 结构体。
    Struct,
    /// 枚举。
    Enum,
    /// trait / interface（TS interface → 最接近的 Trait；见 [symbol_map]）。
    Trait,
    /// impl 块（名称 = 被 impl 类型）。
    Impl,
    /// 常量（模块级赋值 / const）。
    Const,
    /// 类。
    Class,
}

/// 一个符号（位置 0-based——tree-sitter 原生行/列）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    /// 符号名。
    pub name: String,
    /// 种类。
    pub kind: SymbolKind,
    /// 起始行（0-based）。
    pub start_line: u32,
    /// 起始列（0-based）。
    pub start_col: u32,
    /// 结束行（0-based）。
    pub end_line: u32,
}

/// 单文件元数据（增量 diff 键：mtime + size）。
#[derive(Debug, Clone)]
pub struct FileMeta {
    /// 修改时间。
    pub mtime: SystemTime,
    /// 字节大小。
    pub size: u64,
    /// 语言（`None` = 非索引语言，不入索引）。
    pub lang: Option<Lang>,
}

/// 仓库状态（现场 git 查询——无缓存，Review Focus #4 诚实性）。
///
/// serde（T5）：JointEvent 归档 sidecar 消费。`dirty` 为 `Vec<PathBuf>`——
/// serde 要求 UTF-8 路径（非 UTF-8 路径归档诚实失败，不静默丢失）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RepoState {
    /// 当前分支（detached → `"HEAD"`；空仓库 → 空串）。
    pub branch: String,
    /// HEAD commit sha（空仓库 → 空串）。
    pub head: String,
    /// dirty 文件（porcelain 语义：相对 repo 根路径，含未跟踪）。
    pub dirty: Vec<PathBuf>,
}

/// 扫描统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    /// 索引内文件数（扫描后总量）。
    pub files: usize,
    /// 索引内符号总数（扫描后总量）。
    pub symbols: usize,
    /// 本次扫描耗时。
    pub elapsed: Duration,
}

/// 符号查询命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolHit {
    /// 所在文件。
    pub path: PathBuf,
    /// 符号。
    pub symbol: Symbol,
}

/// grep 行命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineHit {
    /// 所在文件。
    pub path: PathBuf,
    /// 行号（1-based——grep -n 惯例）。
    pub line_no: u32,
    /// 行文本（去尾随 `\r`）。
    pub text: String,
}

/// 代码库索引：git ls-files ∩ 语言扩展名 + tree-sitter 符号。
#[derive(Debug)]
pub struct RepoIndex {
    root: PathBuf,
    files: BTreeMap<PathBuf, FileMeta>,
    symbols: BTreeMap<PathBuf, Vec<Symbol>>,
    last_scan: Option<SystemTime>,
    /// 分块扫描进行中状态（fix round Important 3；`None` = 未在扫描）。
    scan: Option<ScanRun>,
}

/// 分块全量扫描一轮的状态（fix round Important 3）：文件快照 + 游标 + 起始时刻。
#[derive(Debug)]
struct ScanRun {
    /// 本轮文件快照（ls-files ∩ 语言扩展名；`(路径, 语言)`）。
    snapshot: Vec<(PathBuf, Lang)>,
    /// 下一个待处理文件下标。
    cursor: usize,
    /// 本轮起始时刻（完成时聚合 elapsed）。
    started: Instant,
}

/// 分块扫描进度（[`RepoIndex::scan_next_batch`] 返回）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanProgress {
    /// 本批处理文件数。
    pub processed: usize,
    /// 扫描是否完成（末批 / 空仓库 → 单批即完成）。
    pub done: bool,
    /// 完成时的聚合统计（files/symbols 总量 + 累计耗时）；未完成 → `None`。
    pub stats: Option<ScanStats>,
}

/// 默认分块大小（fix round Important 3）：批间释放索引锁——查询/repo_state/
/// collector 可交错。D17① 校准均值 ~7 ms/文件（52 文件 / 373 ms）→ 32 文件
/// ≈ 典型批窗口 ~200 ms（大文件仓的批窗口上界为 batch × 最坏单文件解析）。
pub const DEFAULT_SCAN_BATCH: usize = 32;

impl RepoIndex {
    /// 打开 `root` 处的索引（校验 git 工作树；非 git → 诚实 Err）。
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        // 诚实校验：ls-files 必须可运行且成功（非 git 目录 → git 以非零退出）。
        git(&root, &["ls-files", "-z"])?;
        Ok(Self {
            root,
            files: BTreeMap::new(),
            symbols: BTreeMap::new(),
            last_scan: None,
            scan: None,
        })
    }

    /// 全量扫描（git ls-files ∩ 语言 → stat → tree-sitter 符号）。
    ///
    /// 同步整轮（rebuild / 前台路径）；daemon 后台启动扫描用
    /// [`scan_next_batch`]（分块——批间释放索引锁，fix round Important 3）。
    /// 两者共享同一分块实现（full_scan = 单批完成一轮）。
    pub fn full_scan(&mut self) -> std::io::Result<ScanStats> {
        // full_scan 语义 = 完整重扫：重置任何进行中的分块轮次。
        self.scan = None;
        loop {
            let progress = self.scan_next_batch(usize::MAX)?;
            if let Some(stats) = progress.stats {
                return Ok(stats);
            }
        }
    }

    /// 分块全量扫描（fix round Important 3）：每次调用处理至多 `batch` 个
    /// 文件，**批间调用方释放索引锁**——查询/repo_state/collector 可交错，
    /// 避免单锁持有整个扫描时长（→ bus 溢出 → 永久 scrollback 丢失）。
    ///
    /// 语义：
    /// - 首次调用（或上一轮完成后）开始新一轮：ls-files ∩ 语言快照 +
    ///   清空索引状态（单 git shell-out）；
    /// - 批间索引为**部分扫描**状态：查询观察已提交部分（诚实）；
    ///   `last_scan` 仅完成时设置（未扫完 → None，不伪造时刻）；
    /// - `done` → 聚合统计（files/symbols 总量 + 累计耗时）+ `last_scan`
    ///   设置 + 轮次状态清除；
    /// - 完成后再次调用 → 开始新一轮扫描（幂等重启；daemon 循环以 `done`
    ///   退出）。
    ///
    /// `batch` 应为 ≥1（0 → 仅检查完成状态，不处理文件）。
    ///
    /// # Errors
    ///
    /// `git ls-files` 失败（git 不可运行 / 非 git 目录）→ Err（诚实报告）。
    pub fn scan_next_batch(&mut self, batch: usize) -> std::io::Result<ScanProgress> {
        if self.scan.is_none() {
            // 新一轮：ls-files ∩ 语言快照。
            let mut snapshot = Vec::new();
            for rel in git_ls_files(&self.root)? {
                if let Some(lang) = lang_for_path(&rel) {
                    snapshot.push((rel, lang));
                }
            }
            self.files.clear();
            self.symbols.clear();
            self.scan = Some(ScanRun {
                snapshot,
                cursor: 0,
                started: Instant::now(),
            });
        }
        let mut processed = 0usize;
        while processed < batch {
            // 短不可变借用取下一文件；随后变异 files/symbols（NLL 不冲突）。
            let Some((rel, lang)) = self
                .scan
                .as_ref()
                .and_then(|run| run.snapshot.get(run.cursor).cloned())
            else {
                break; // 快照耗尽。
            };
            self.scan.as_mut().expect("scan 轮次已初始化").cursor += 1;
            processed += 1;
            let path = self.root.join(&rel);
            let Some(meta) = stat_meta(&path, Some(lang)) else {
                continue; // 文件消失 / stat 失败 → 跳过（诚实）。
            };
            let symbols = extract_symbols(&path, lang).unwrap_or_default();
            self.files.insert(rel.clone(), meta);
            self.symbols.insert(rel, symbols);
        }
        let done = self
            .scan
            .as_ref()
            .is_some_and(|run| run.cursor >= run.snapshot.len());
        if done {
            // 完成：清除轮次状态 + 设置 last_scan + 聚合统计。
            let run = self.scan.take().expect("done 蕴含轮次存在");
            self.last_scan = Some(SystemTime::now());
            Ok(ScanProgress {
                processed,
                done: true,
                stats: Some(ScanStats {
                    files: self.files.len(),
                    symbols: self.symbols.values().map(Vec::len).sum(),
                    elapsed: run.started.elapsed(),
                }),
            })
        } else {
            Ok(ScanProgress {
                processed,
                done: false,
                stats: None,
            })
        }
    }

    /// 增量扫描（mtime+size diff：add/modify 重解析、delete 退出索引）。
    pub fn incremental(&mut self) -> std::io::Result<ScanStats> {
        let started = Instant::now();
        // 文件集刷新（git 跟踪变化：add/commit 后的新文件、删除的文件）。
        let listed = git_ls_files(&self.root)?;
        let listed_set: BTreeMap<&PathBuf, ()> = listed.iter().map(|p| (p, ())).collect();

        // 1. 退出索引：不再被跟踪 or 文件消失（stat 失败）。
        self.files
            .retain(|rel, _| listed_set.contains_key(rel) && self.root.join(rel).exists());
        self.symbols.retain(|rel, _| self.files.contains_key(rel));

        // 2. add/modify：stat diff（mtime + size；**复用首次 stat 结果**——
        //    fix round Minor 7：此前每个变更文件被 stat 两次）。
        for rel in listed {
            let path = self.root.join(&rel);
            let Some(lang) = lang_for_path(&rel) else {
                continue;
            };
            let new_meta = stat_meta(&path, Some(lang));
            let changed = match (self.files.get(&rel), new_meta.as_ref()) {
                (Some(old), Some(meta)) => meta.mtime != old.mtime || meta.size != old.size,
                (Some(_), None) => continue, // 文件消失 → retain 已处理。
                (None, Some(_)) => true,     // 新文件。
                (None, None) => continue,    // 新文件 + stat 失败 → 跳过。
            };
            if changed {
                let meta = new_meta.expect("changed 蕴含 stat 成功");
                let symbols = extract_symbols(&path, lang).unwrap_or_default();
                self.files.insert(rel.clone(), meta);
                self.symbols.insert(rel, symbols);
            }
        }
        self.last_scan = Some(SystemTime::now());
        Ok(self.stats(started))
    }

    /// 符号查询（大小写不敏感子串）。
    pub fn query_symbols(&self, q: &str) -> Vec<SymbolHit> {
        let needle = q.to_lowercase();
        let mut hits = Vec::new();
        for (path, symbols) in &self.symbols {
            for symbol in symbols {
                if needle.is_empty() || symbol.name.to_lowercase().contains(&needle) {
                    hits.push(SymbolHit {
                        path: path.clone(),
                        symbol: symbol.clone(),
                    });
                }
            }
        }
        hits
    }

    /// 文件 glob 查询（`*.rs` 式 basename 匹配）。
    pub fn query_files(&self, glob: &str) -> Vec<PathBuf> {
        let pattern = glob.to_lowercase();
        self.files
            .keys()
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| glob_match(&pattern, &name.to_lowercase()))
            })
            .cloned()
            .collect()
    }

    /// 正文 grep（索引内文件，逐行读；limit 截断）。
    pub fn grep(&self, q: &str, limit: usize) -> Vec<LineHit> {
        let mut hits = Vec::new();
        if q.is_empty() || limit == 0 {
            return hits;
        }
        'outer: for path in self.files.keys() {
            let full = self.root.join(path);
            let Ok(content) = std::fs::read(&full) else {
                continue;
            };
            let text = String::from_utf8_lossy(&content);
            for (idx, line) in text.lines().enumerate() {
                if line.contains(q) {
                    hits.push(LineHit {
                        path: path.clone(),
                        line_no: idx as u32 + 1,
                        text: line.to_owned(),
                    });
                    if hits.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
        hits
    }

    /// 仓库状态（现场 git 查询——无缓存，Review Focus #4）。委托
    /// [`repo_state_at`]（锁无关自由函数——daemon repo_state 臂 / JointFeed
    /// compose 路径不持本锁调用，fix round Important 3）。
    pub fn repo_state(&self) -> RepoState {
        repo_state_at(&self.root)
    }

    /// 扫描后统计（files/symbols 总量 + 耗时）。
    fn stats(&self, started: Instant) -> ScanStats {
        ScanStats {
            files: self.files.len(),
            symbols: self.symbols.values().map(Vec::len).sum(),
            elapsed: started.elapsed(),
        }
    }

    /// 索引状态快照（T3；tess CLI `index status` / MCP）：文件数、符号总数、
    /// 最近扫描时刻、根路径。只读访问器（`files`/`symbols`/`last_scan`/`root`
    /// 私有——本方法为唯一对外窗口）。分块扫描中 → files/symbols 反映已提交
    /// 部分（诚实）；`last_scan` 仅完成时设置。
    pub fn status(&self) -> (usize, usize, Option<SystemTime>, PathBuf) {
        (
            self.files.len(),
            self.symbols.values().map(Vec::len).sum(),
            self.last_scan,
            self.root.clone(),
        )
    }
}

// ---------------------------------------------------------------------------
// repo_state（锁无关——fix round Important 3）
// ---------------------------------------------------------------------------

/// 仓库状态查询（现场 git——无缓存，Review Focus #4）。
///
/// **锁无关**（fix round Important 3）：仅需 `root`——git shell-out 不读任何
/// 索引状态 → 可在**不持索引锁**时调用（daemon repo_state 臂 / JointFeed
/// compose 路径不排队于后台扫描；[RepoIndex::repo_state] 委托本函数）。
pub fn repo_state_at(root: &Path) -> RepoState {
    // branch / head：现场 rev-parse（任一失败 → 空串诚实降级：
    // 空仓库 rev-parse 非零退出，非 panic）。
    let branch = git_ok(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let head = git_ok(root, &["rev-parse", "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    // dirty：porcelain -z --untracked-files=all（NUL 分隔；含未跟踪——`-uall`
    // 展开未跟踪目录为逐文件，否则 git 会把整目录折叠成 `dir/` 一条）。
    // rename/copy 条目后随一个独立的旧路径段（无 XY 前缀）——状态机跳过
    // （实测钉扎）。非 UTF-8 文件名：lossy 降级（见 [git_ls_files] 文档）。
    let mut dirty = Vec::new();
    if let Some(out) = git_ok(
        root,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    ) {
        let mut skip_old_path = false;
        for entry in out.split('\0') {
            if skip_old_path {
                // rename/copy 的旧路径段——跳过（新路径已记录）。
                skip_old_path = false;
                continue;
            }
            let bytes = entry.as_bytes();
            // 条目格式：XY + 空格 + 路径（len >= 4 且 byte[2] == ' '）。
            // 空段/畸形段/旧路径段（无 XY 前缀）诚实跳过（不猜）。
            if bytes.len() < 4 || bytes[2] != b' ' {
                continue;
            }
            // rename/copy：index 状态 R/C → 下一段是旧路径。
            if bytes[0] == b'R' || bytes[0] == b'C' {
                skip_old_path = true;
            }
            dirty.push(root.join(&entry[3..]));
        }
    }
    RepoState {
        branch,
        head,
        dirty,
    }
}

// ---------------------------------------------------------------------------
// git shell-out（controller 钉扎：二进制 only、-z 安全、非 git → 诚实 Err）
// ---------------------------------------------------------------------------

/// 运行 git（cwd = root）；成功 → stdout（String::from_utf8_lossy）。
fn git(root: &Path, args: &[&str]) -> std::io::Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| std::io::Error::other(format!("git 不可运行：{e}")))?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "git {} 失败（{}）：{}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 运行 git 但失败不 Err（repo_state 降级路径：空仓库 rev-parse 非零）。
fn git_ok(root: &Path, args: &[&str]) -> Option<String> {
    git(root, args).ok()
}

/// `git ls-files -z` → 相对路径列表（NUL 分隔）。
///
/// **非 UTF-8 文件名诚实降级**（fix round Minor 4）：[git] 返回 lossy 转换
/// 的 stdout（非法字节 → U+FFFD 替换符）→ 所得 PathBuf 不再指向真实文件 →
/// stat 失败 → 该文件**静默退出索引**（不 panic；索引 = git 跟踪文件的
/// 子集——诚实降级，明示于此）。v1 不做原始字节路径处理（Windows PathBuf
/// 以 UTF-16 为基础——非 UTF-8  inherently lossy）。
fn git_ls_files(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let out = git(root, &["ls-files", "-z"])?;
    Ok(out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect())
}

// ---------------------------------------------------------------------------
// 语言判定 + 符号提取
// ---------------------------------------------------------------------------

/// 扩展名 → 语言（D9 v1：5 语言；**公开枚举稳定**——T4A/T5 消费者不感知
/// 内部语法选择）。`.tsx`/`.jsx` 归宿主语言（TypeScript/JavaScript）；
/// **语法选择扩展名感知**（见 [grammar_for]：`.tsx` → LANGUAGE_TSX——fix
/// round Important 1：TypeScript 语法不覆盖 JSX-in-TS）。
fn lang_for_path(path: &Path) -> Option<Lang> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("rs") => Some(Lang::Rust),
        Some("ts" | "mts" | "cts" | "tsx") => Some(Lang::TypeScript),
        Some("js" | "jsx" | "mjs" | "cjs") => Some(Lang::JavaScript),
        Some("py") => Some(Lang::Python),
        Some("sh" | "bash") => Some(Lang::Bash),
        _ => None,
    }
}

/// 语法选择（fix round Important 1）：`.tsx` → `LANGUAGE_TSX`
/// （tree-sitter-typescript 的 TSX 语法——TypeScript 语法**不**覆盖
/// JSX-in-TS：以它解析 JSX 产生 ERROR 节点 → 降级 best-effort 符号）。
/// 其余扩展名 → 各语言默认语法；`.jsx`/`.js` → tree-sitter-javascript
/// （**原生**覆盖 JSX-in-JS——tests/index.rs 钉扎）。
fn grammar_for(path: &Path, lang: Lang) -> tree_sitter::Language {
    if lang == Lang::TypeScript && path.extension().and_then(|e| e.to_str()) == Some("tsx") {
        return tree_sitter_typescript::LANGUAGE_TSX.into();
    }
    match lang {
        Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
        Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Lang::Python => tree_sitter_python::LANGUAGE.into(),
        Lang::Bash => tree_sitter_bash::LANGUAGE.into(),
    }
}

/// stat → FileMeta（mtime + size；语言判定在调用方）。
fn stat_meta(path: &Path, lang: Option<Lang>) -> Option<FileMeta> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileMeta {
        mtime: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        size: meta.len(),
        lang,
    })
}

/// 节点 kind → SymbolKind（映射表文档钉扎；TS interface → Trait 为最接近
/// 语义——interface 是行为契约，与 Rust trait 对应）。
fn symbol_map(kind: &str) -> Option<SymbolKind> {
    match kind {
        // Rust。
        "function_item" => Some(SymbolKind::Function),
        "struct_item" => Some(SymbolKind::Struct),
        "enum_item" => Some(SymbolKind::Enum),
        "trait_item" => Some(SymbolKind::Trait),
        "impl_item" => Some(SymbolKind::Impl),
        "const_item" => Some(SymbolKind::Const),
        // TS/JS 声明。
        "function_declaration" => Some(SymbolKind::Function),
        "class_declaration" => Some(SymbolKind::Class),
        "interface_declaration" => Some(SymbolKind::Trait),
        "enum_declaration" => Some(SymbolKind::Enum),
        // TS/JS 常量（`const X = ...` / `let X = ...` → 声明符）。
        "variable_declarator" => Some(SymbolKind::Const),
        // Python（+ Bash 复用 `function_definition`——见下）。
        // **跨语言复用节点名**（fix round Minor 2）：Python 与 Bash 语法均
        // 导出 `function_definition` kind（bash `name() { ... }`）→ kind
        // 映射共享（.bash 符号向量钉扎，tests/index.rs）。
        "function_definition" => Some(SymbolKind::Function),
        "class_definition" => Some(SymbolKind::Class),
        // 模块级常量（Python `X = 1`；JS `X = 1` 全局赋值）。
        "assignment" => Some(SymbolKind::Const),
        _ => None,
    }
}

/// 树遍历深度上限（防御畸形/超深文件——诚实截断，不 panic）。
const MAX_DEPTH: u32 = 512;

/// 从文件提取符号（解析失败 → Err；非 UTF-8 → lossy 文本解析）。
/// 语法选择扩展名感知（[grammar_for]：`.tsx` → LANGUAGE_TSX）。
fn extract_symbols(path: &Path, lang: Lang) -> std::io::Result<Vec<Symbol>> {
    let bytes = std::fs::read(path)
        .map_err(|e| std::io::Error::new(e.kind(), format!("读 {} 失败：{e}", path.display())))?;
    let src = String::from_utf8_lossy(&bytes).into_owned();
    let mut parser = tree_sitter::Parser::new();
    let language = grammar_for(path, lang);
    parser
        .set_language(&language)
        .map_err(|e| std::io::Error::other(format!("set_language({lang:?}) 失败：{e}")))?;
    let Some(tree) = parser.parse(src.as_bytes(), None) else {
        return Ok(Vec::new()); // 解析失败 → 空符号（诚实，不 panic）。
    };
    let mut out = Vec::new();
    walk_nodes(tree.root_node(), src.as_bytes(), &mut out, 0);
    Ok(out)
}

/// 深度优先遍历收集符号（impl_item 无名 → 名称取被 impl 类型的 type 字段）。
fn walk_nodes(node: Node, src: &[u8], out: &mut Vec<Symbol>, depth: u32) {
    if depth > MAX_DEPTH {
        return;
    }
    if let Some(kind) = symbol_map(node.kind()) {
        // 名称字段因 kind 而异：多数用 "name"；`assignment`（Python/JS 模块级
        // 常量）用 "left"；`impl_item` 无名 → 回退 "type"（被 impl 类型）。
        let name_node = node
            .child_by_field_name("name")
            .or_else(|| {
                (node.kind() == "assignment")
                    .then(|| node.child_by_field_name("left"))
                    .flatten()
            })
            .or_else(|| {
                (node.kind() == "impl_item")
                    .then(|| node.child_by_field_name("type"))
                    .flatten()
            });
        let name = name_node
            .map(|n| n.utf8_text(src).unwrap_or("?").to_owned())
            .unwrap_or_else(|| "?".to_owned());
        out.push(Symbol {
            name,
            kind,
            start_line: node.start_position().row as u32,
            start_col: node.start_position().column as u32,
            end_line: node.end_position().row as u32,
        });
    }
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            walk_nodes(cursor.node(), src, out, depth + 1);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// glob（最小实现：`*` 通配 + 字面量；`?` 不支持——文档钉扎）
// ---------------------------------------------------------------------------

/// 最小 glob 匹配：`*` = 任意序列（含空）；其余字符字面量比较（大小写已
/// 由调用方统一小写）。不支持 `?`/`[]`/`**`（v1 文档钉扎；`*.ext` 覆盖
/// 常见用例）。
fn glob_match(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((prefix, suffix)) => {
            text.starts_with(prefix)
                && text.ends_with(suffix)
                && text.len() >= prefix.len() + suffix.len()
        }
    }
}
