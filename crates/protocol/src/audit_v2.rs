//! 不可变审计日志 v2：SHA-256 哈希链 + 脱敏（Task 1，Phase 1）。
//!
//! 取代 [`crate::audit`]（v1，legacy 只读历史）：v1 的 append-only JSONL
//! 无完整性保护、无脱敏（§9.2 风险 6）；v2 以哈希链钉扎追加序（篡改/截断/
//! 删除可检测）并在写入前脱敏内置 secret 模式。
//!
//! ## 哈希口径（canonical record，文档钉扎）
//!
//! `hash = hex(sha256(compact JSON of {seq,ts,agent_id,session_id,pane_id,
//! kind,payload,prev_hash}))`——字段序 = [`AuditRecordV2`] 结构声明序；
//! `payload` 为 serde 外部标签（`{"injection": {...}}`）；首条记录
//! `prev_hash = "0"*64`（genesis）。存储行 = canonical JSON 去掉闭合 `}`
//! 后追加 `,"hash":"..."}`——字段序与 canonical 一致，验证器按字段重算。
//!
//! ## 存储形态
//!
//! - **目录模式**（[`AuditChainLog::open`]，生产）：文件命名
//!   `audit-<YYYY-MM-DD>-<NNN>.jsonl`（NNN 零填充 001+，字典序 = 时间序）；
//!   轮转触发：UTC 日期变化，或当前文件 ≥ 容量帽（[`MAX_LOG_BYTES`] =
//!   64 MiB，M1）；**链跨文件延续**（prev_hash 衔接）。恢复语义：从字典序
//!   最大非空段的尾行恢复 seq/head_hash；**尾行损坏 → fail-closed Err**
//!   （不静默截断——保守安全选择；历史段损坏由 [`verify_chain`] 报告）。
//!   Unix 文件权限 0600（打开时强制收紧）。
//! - **文件模式**（[`AuditChainLog::open_file`]，hermetic/测试）：单文件、
//!   无轮转；尾行恢复同上 fail-closed。尾行为 legacy（无 seq）同样 Err——
//!   文件模式要求 v2 专用文件（legacy 历史走 [`verify_chain`] 只读验证）。
//!
//! ## 内容边界（继承 §9.2）
//!
//! 脱敏先于哈希（明文 secret 永不落盘）；ToolCall 只记工具名 + 200 字符
//! 参数摘要（`crate::audit::truncate_args_summary` 边界维持），绝不携带
//! 输出内容；[`InjectionPayload::exit_code`] 请求时恒 `None`
//! （字段前向兼容：Phase 2+ 回填退出码）。`agent_id` / `session_id` /
//! `pane_id` 为身份关联字段，不脱敏（与 Phase 0 一致）。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::ApprovalDecision;
use crate::audit::now_rfc3339;

/// legacy v1 审计文件名（[`crate::audit::AuditLog`] 时代）：只读历史，
/// 供 [`verify_chain`] 的 legacy 前缀段报告；daemon 永不再写 v1。
pub const LEGACY_AUDIT_FILENAME: &str = "audit.jsonl";

/// 生产容量帽（M1）：单段文件 ≥ 此字节数 → 轮转新段。
pub const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

/// genesis prev_hash：首条记录的 `prev_hash`（`"0"*64`）。
const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

// ---------------------------------------------------------------------------
// 记录 schema
// ---------------------------------------------------------------------------

/// 审计记录类别（基线 D10 三 kind）。serde snake_case：
/// `"injection"` / `"tool_call"` / `"permission_decision"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    /// 注入请求（pending，decision = null）或注入决策载体。
    Injection,
    /// 工具调用（含只读；§9.1 上下文外发可见的本地记录）。
    ToolCall,
    /// 权限决策（bridge `resolve` 追加）。
    PermissionDecision,
}

/// 注入载荷（命名 struct：支持 `deny_unknown_fields`——fix round Minor 2。
/// serde 不支持枚举 struct 变体携带该属性；tuple 变体包裹命名 struct
/// 与之**线等价**：`{"injection": {...}}`，字段序 = 声明序）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InjectionPayload {
    /// 请求注入的命令文本（已脱敏）。
    pub command: String,
    /// 退出码（前向兼容：请求时恒 None，Phase 2+ 回填）。
    pub exit_code: Option<i32>,
    /// 工作目录（前向兼容：当前恒 None）。
    pub cwd: Option<String>,
    /// 用户决策：`None` = pending；`Some(_)` = 已决策（历史语义遗留，
    /// v2 决策走 [`PermissionDecisionPayload`]）。
    pub decision: Option<ApprovalDecision>,
}

/// 工具调用载荷：只记工具名 + 参数摘要（200 字符截断边界维持），绝不
/// 携带输出内容（§9.2）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallPayload {
    /// 工具名（如 `terminal.read_scrollback`）。
    pub tool: String,
    /// 参数摘要（已脱敏；`key=value` 对，截断至 200 字符）。
    pub args: String,
    /// T5/D15：budget-exceeded 注记——`context.assemble` 等上下文调用超
    /// token 预算截断时 `Some(true)`；其余调用 `None`。
    ///
    /// **additive 设计（R22/deny_unknown_fields 兼容）**：`serde(default)`
    /// （旧记录无字段 → None 解析）+ `skip_serializing_if = "Option::is_none"`
    /// （非注记记录线字节与旧版**逐字节一致**——canonical JSON 哈希两侧
    /// 一致：[`canonical_record_json`] 经 payload serde 序列化，None 缺席
    /// → 旧记录重算哈希不变）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_exceeded: Option<bool>,
}

/// 权限决策载荷（bridge `resolve`；T4B 泛化：pending 非 Inject 请求亦经本
/// 载荷承载——`decision = None`）。`action` = 被决策动作文本（Inject → 命令 /
/// FsWrite → 路径 / Other → 描述；已脱敏——继承 Phase 0 命令文本策略）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionDecisionPayload {
    /// 审批 id（[`crate::bridge::ApprovalId`] 线格式 u64）。
    pub approval_id: u64,
    /// 用户决策：`None` = pending（T4B：非 Inject 权限请求的 pending 记录，
    /// decision = null）；`Some(_)` = 已决策。线格式：`Some` 序列化为裸
    /// `"approve"`/`"reject"`（与 T1 既有决策记录**逐字节一致**——serde
    /// Option 语义）；`None` → `null`。
    pub decision: Option<ApprovalDecision>,
    /// 被决策的动作文本（已脱敏）。
    pub action: String,
}

/// 审计载荷（与 [`AuditKind`] 对应的字段集）。serde 外部标签：
/// `{"injection": {...}}` / `{"tool_call": {...}}` / `{"permission_decision": {...}}`
/// ——tuple 变体包裹命名 struct 与 struct 变体**线等价**（同一 JSON），
/// 命名 struct 支持 `deny_unknown_fields`（fix round Minor 2：载荷内未知
/// 字段 → 解析拒绝，与 [`AuditRecordV2`] 同一夹带面闭合）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditPayload {
    /// 注入记录（[`InjectionPayload`]）。
    Injection(InjectionPayload),
    /// 工具调用记录（[`ToolCallPayload`]）。
    ToolCall(ToolCallPayload),
    /// 权限决策记录（[`PermissionDecisionPayload`]）。
    PermissionDecision(PermissionDecisionPayload),
}

/// 单条 v2 审计记录。字段序 = canonical 哈希字段序（声明序，文档钉扎）。
/// `pub` 字段 + `Deserialize`：验证器（[`verify_chain`]）与 CLI（`tess audit
/// tail`）需要程序化读取；完整性由 [`record_hash`] 重算保证，字段公开
/// 不构成伪造面（验证器不信任字段、只信任重算哈希）。
/// `deny_unknown_fields`（fix round Minor 2）：未知字段 → 解析拒绝——
/// 未覆盖数据不随"完整"记录搭载（哈希重算只覆盖声明字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditRecordV2 {
    /// 链序号（1 起，单调递增；跨文件延续）。
    pub seq: u64,
    /// RFC 3339 UTC 时间戳（秒精度，与 v1 同源 [`crate::audit::now_rfc3339`]）。
    pub ts: String,
    /// 来源 agent 标识。
    pub agent_id: String,
    /// agent 会话标识；无会话上下文时为 `None`。
    pub session_id: Option<String>,
    /// 目标 pane；无 pane 上下文时为 `None`。
    pub pane_id: Option<String>,
    /// 记录类别（记录级判别字段）。
    pub kind: AuditKind,
    /// 载荷（外部标签，kind 对应）。
    pub payload: AuditPayload,
    /// 前驱记录哈希（首条 = [`GENESIS_HASH`]）。
    pub prev_hash: String,
    /// 本记录哈希（canonical JSON 的 sha256 hex，小写）。
    pub hash: String,
}

// ---------------------------------------------------------------------------
// canonical JSON + 哈希
// ---------------------------------------------------------------------------

/// canonical JSON（compact，字段序 = [`AuditRecordV2`] 声明序，不含 `hash`
/// 字段）+ sha256 → 小写 hex。公开供测试钉扎已知向量（brief Step 1）。
///
/// 8 参数 = brief 哈希口径钉扎的 canonical 字段集（seq/ts/agent_id/
/// session_id/pane_id/kind/payload/prev_hash）——打包参数 struct 只会
/// 在全部调用点增加噪音，故 allow。
#[allow(clippy::too_many_arguments)]
pub fn record_hash(
    seq: u64,
    ts: &str,
    agent_id: &str,
    session_id: Option<&str>,
    pane_id: Option<&str>,
    kind: &AuditKind,
    payload: &AuditPayload,
    prev_hash: &str,
) -> String {
    let canonical = canonical_record_json(
        seq, ts, agent_id, session_id, pane_id, kind, payload, prev_hash,
    );
    let digest = Sha256::digest(canonical.as_bytes());
    hex_encode(&digest)
}

/// canonical JSON 对象（完整 `{...}`，字段序 = 声明序）。serde_json 转义
/// 确定性：同一输入字符串 → 同一字节序列（写入/验证两侧一致的前提）。
/// 参数集 = [`record_hash`] 同一钉扎（allow 理由同彼）。
#[allow(clippy::too_many_arguments)]
fn canonical_record_json(
    seq: u64,
    ts: &str,
    agent_id: &str,
    session_id: Option<&str>,
    pane_id: Option<&str>,
    kind: &AuditKind,
    payload: &AuditPayload,
    prev_hash: &str,
) -> String {
    // kind/payload 的 serde 序列化：字段序 = 变体声明序，确定性。
    let kind_json = serde_json::to_string(kind).expect("AuditKind 序列化失败（纯数据）");
    let payload_json = serde_json::to_string(payload).expect("AuditPayload 序列化失败（纯数据）");
    format!(
        r#"{{"seq":{seq},"ts":{},"agent_id":{},"session_id":{},"pane_id":{},"kind":{kind_json},"payload":{payload_json},"prev_hash":{}}}"#,
        json_string(ts),
        json_string(agent_id),
        json_option(session_id),
        json_option(pane_id),
        json_string(prev_hash),
    )
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("字符串序列化失败（纯数据）")
}

fn json_option(s: Option<&str>) -> String {
    match s {
        None => "null".to_owned(),
        Some(s) => json_string(s),
    }
}

/// 手动 hex 编码（小写；无 hex 依赖——brief 依赖清单约束）。
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// 脱敏（§9.2 风险 6）
// ---------------------------------------------------------------------------

/// 单条脱敏规则：命名正则 → 命中替换为 `[REDACTED:<name>]`。
struct RedactionRule {
    name: &'static str,
    regex: Regex,
}

/// 脱敏器：写入前对载荷字符串字段应用内置规则（AWS key / GitHub token /
/// JWT / 私钥头 / `sk-` 模式）。规则顺序即应用顺序（当前规则互不重叠）。
pub struct Redactor {
    rules: Vec<RedactionRule>,
}

impl Redactor {
    /// 内置规则集（brief Step 1 钉扎的五类 secret 模式）。正则在编译期
    /// 固定、模式静态——`expect` 不可达（非法正则在首次编译即 panic，
    /// 属开发期错误而非运行期路径）。
    pub fn with_builtins() -> Self {
        Self {
            rules: vec![
                RedactionRule {
                    name: "aws_access_key",
                    regex: Regex::new(r"AKIA[0-9A-Z]{16}").expect("aws_access_key 正则静态合法"),
                },
                RedactionRule {
                    name: "github_token",
                    // Fix round Minor 4：classic gh{p,o,u,s,r}_（≥36 位；
                    // 更长亦完整脱敏，无尾部残留）+ fine-grained
                    // github_pat_（≥20 位 alnum/下划线）。
                    regex: Regex::new(
                        r"(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{20,})",
                    )
                    .expect("github_token 正则静态合法"),
                },
                RedactionRule {
                    name: "jwt",
                    regex: Regex::new(
                        r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
                    )
                    .expect("jwt 正则静态合法"),
                },
                RedactionRule {
                    name: "private_key",
                    regex: Regex::new(r"-----BEGIN[A-Z ]*PRIVATE KEY-----")
                        .expect("private_key 正则静态合法"),
                },
                RedactionRule {
                    name: "api_key",
                    regex: Regex::new(r"sk-[A-Za-z0-9_-]{16,}").expect("api_key 正则静态合法"),
                },
            ],
        }
    }

    /// 对文本应用全部规则（命中 → `[REDACTED:<name>]`）。替换模板无
    /// `$`/捕获引用，`replace_all` 模板语义安全。
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for rule in &self.rules {
            let replacement = format!("[REDACTED:{}]", rule.name);
            out = rule.regex.replace_all(&out, replacement).into_owned();
        }
        out
    }

    /// 载荷字符串字段脱敏（command / tool / args / action；身份字段
    /// agent_id / session_id / pane_id 不脱敏——关联用途，见模块文档）。
    fn redact_payload(&self, payload: AuditPayload) -> AuditPayload {
        match payload {
            AuditPayload::Injection(mut p) => {
                p.command = self.redact(&p.command);
                AuditPayload::Injection(p)
            }
            AuditPayload::ToolCall(mut p) => {
                p.tool = self.redact(&p.tool);
                p.args = self.redact(&p.args);
                AuditPayload::ToolCall(p)
            }
            AuditPayload::PermissionDecision(mut p) => {
                p.action = self.redact(&p.action);
                AuditPayload::PermissionDecision(p)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// AuditChainLog
// ---------------------------------------------------------------------------

/// append-only 审计链日志：单写者所有权（bridge / IPC server 各持一个）。
/// 目录模式（[`Self::open`]）：按日 + 容量帽轮转，链跨文件延续；文件模式
/// （[`Self::open_file`]）：hermetic 单文件。写入顺序 = 脱敏 → canonical
/// JSON → 哈希 → append + flush；**fail-closed**：任何 IO 失败 → Err 且
/// 内存状态不推进（seq/head_hash 只在 flush 成功后更新——失败无残留，
/// R15 语义在链层的对应）。
pub struct AuditChainLog {
    /// 当前写句柄（惰性创建：目录模式首条写入 / 同日重开时打开）。
    file: Option<File>,
    /// 目录模式目录；`None` = 文件模式（无轮转）。
    dir: Option<PathBuf>,
    /// 当前段路径。
    current_path: Option<PathBuf>,
    /// 当前段日期（`YYYY-MM-DD`，目录模式轮转判定输入）。
    current_date: Option<String>,
    /// 当前段容量帽（字节；文件模式 = `u64::MAX` 即永不轮转）。
    max_bytes: u64,
    /// 当前段已写字节数（轮转判定输入）。
    current_size: u64,
    /// 链头：最后一条记录的哈希（空链 = genesis）。
    head_hash: String,
    /// 链尾：最后一条记录的 seq（空链 = 0；记录 1 起）。
    seq: u64,
    /// 脱敏器（写入前应用）。
    redactor: Redactor,
}

impl AuditChainLog {
    /// 目录模式：打开 `dir` 处的轮转审计链（缺失则创建目录）。生产入口
    /// （daemon `--audit-dir` 默认 sink）。恢复语义见模块文档（尾行损坏
    /// → Err，fail-closed）。
    pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::open_with_max_bytes(dir, MAX_LOG_BYTES)
    }

    /// 目录模式 + 自定义容量帽（测试入口：1 字节帽确定性钉扎轮转逻辑，
    /// 不依赖精确记录字节数；生产固定 [`MAX_LOG_BYTES`]）。
    pub fn open_with_max_bytes(dir: impl AsRef<Path>, max_bytes: u64) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let mut log = Self {
            file: None,
            dir: Some(dir),
            current_path: None,
            current_date: None,
            max_bytes,
            current_size: 0,
            head_hash: GENESIS_HASH.to_owned(),
            seq: 0,
            redactor: Redactor::with_builtins(),
        };
        log.recover_from_latest_segment()?;
        Ok(log)
    }

    /// 文件模式：hermetic 单文件（无轮转）。`path` 缺失则创建。尾行恢复
    /// 同上 fail-closed；legacy（无 seq）尾行同样 Err——文件模式要求 v2
    /// 专用文件。
    pub fn open_file(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut log = Self {
            file: None,
            dir: None,
            current_path: Some(path.clone()),
            current_date: None,
            max_bytes: u64::MAX,
            current_size: 0,
            head_hash: GENESIS_HASH.to_owned(),
            seq: 0,
            redactor: Redactor::with_builtins(),
        };
        if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            if let Some(last) = text.lines().rev().find(|l| !l.trim().is_empty()) {
                let record = parse_v2_line(last).ok_or_else(|| corrupt_tail_error(&path))?;
                log.seq = record.seq;
                log.head_hash = record.hash;
            }
            log.current_size = std::fs::metadata(&path)?.len();
        }
        let file = Self::open_audit_file(&path)?;
        log.file = Some(file);
        Ok(log)
    }

    /// 追加一条记录：脱敏 → canonical JSON → 哈希 → append + flush。
    /// fail-closed：IO 失败 → Err，内存状态（seq / head_hash / size）不
    /// 推进——下次写入从一致状态继续，无序号空洞残留。
    pub fn log(
        &mut self,
        kind: AuditKind,
        agent_id: &str,
        session_id: Option<&str>,
        pane_id: Option<&str>,
        payload: AuditPayload,
    ) -> std::io::Result<()> {
        // 1. 脱敏先于哈希（明文 secret 永不落盘；哈希覆盖脱敏后形态）。
        let payload = self.redactor.redact_payload(payload);
        // 2. 确保可写段存在（目录模式轮转判定 / 惰性句柄）。
        self.ensure_writable()?;
        // 3. canonical + 哈希。
        let seq = self.seq + 1;
        let prev_hash = self.head_hash.clone();
        let ts = now_rfc3339();
        let canonical = canonical_record_json(
            seq, &ts, agent_id, session_id, pane_id, &kind, &payload, &prev_hash,
        );
        let hash = hex_encode(&Sha256::digest(canonical.as_bytes()));
        // 存储行 = canonical 去闭合 `}` + hash 字段（声明序：hash 最后）。
        let body = canonical
            .strip_suffix('}')
            .expect("canonical JSON 必以 } 闭合");
        let line = format!("{body},\"hash\":\"{hash}\"}}\n");
        // 4. append + flush；成功后才推进内存状态（fail-closed 无残留）。
        let file = self.file.as_mut().expect("ensure_writable 保证句柄存在");
        file.write_all(line.as_bytes())?;
        file.flush()?;
        self.seq = seq;
        self.head_hash = hash;
        self.current_size += line.len() as u64;
        Ok(())
    }

    /// 目录模式恢复：从字典序最大**非空**段的尾行恢复 seq / head_hash /
    /// 当前段状态。尾行损坏（不可解析 / 非 v2）→ Err（fail-closed，不静默
    /// 截断）。空目录 / 全空段 → genesis 状态（惰性创建，无文件残留）。
    fn recover_from_latest_segment(&mut self) -> std::io::Result<()> {
        let dir = self.dir.clone().expect("目录模式必有 dir");
        let mut segments = audit_segment_paths(&dir)?;
        while let Some(path) = segments.pop() {
            let text = std::fs::read_to_string(&path)?;
            let Some(last) = text.lines().rev().find(|l| !l.trim().is_empty()) else {
                continue; // 空段 → 回退更小的段。
            };
            let record = parse_v2_line(last).ok_or_else(|| corrupt_tail_error(&path))?;
            let (date, _) = parse_segment_name(&path).ok_or_else(|| corrupt_tail_error(&path))?; // 不可达：段名已经 is_segment_name 过滤。
            self.seq = record.seq;
            self.head_hash = record.hash;
            self.current_date = Some(date);
            self.current_size = std::fs::metadata(&path)?.len();
            self.current_path = Some(path);
            // current_index 不需要保留：轮转时经 next_index_for 重扫目录。
            return Ok(());
        }
        Ok(())
    }

    /// 确保当前写段可写：目录模式做轮转判定（日期变化 / 容量超限 → 新段；
    /// 同日未满 → 复用既有段或惰性创建）；文件模式惰性创建句柄。
    fn ensure_writable(&mut self) -> std::io::Result<()> {
        let Some(dir) = self.dir.clone() else {
            if self.file.is_none() {
                let path = self.current_path.clone().expect("文件模式必有路径");
                self.file = Some(Self::open_audit_file(&path)?);
            }
            return Ok(());
        };
        let today = today_date();
        let needs_new_segment = match &self.current_date {
            None => true, // 首次写入：惰性创建。
            Some(date) => date != &today || self.current_size >= self.max_bytes,
        };
        if needs_new_segment {
            let index = self.next_index_for(&dir, &today)?;
            let path = dir.join(format!("audit-{today}-{index:03}.jsonl"));
            let file = Self::open_audit_file(&path)?;
            self.file = Some(file);
            self.current_path = Some(path);
            self.current_date = Some(today);
            self.current_size = 0;
        } else if self.file.is_none() {
            // 同日重开（恢复自既有段）：续写该段。
            let path = self.current_path.clone().expect("恢复段必有路径");
            self.file = Some(Self::open_audit_file(&path)?);
        }
        Ok(())
    }

    /// 目标日期下一个可用段索引：扫描既有 `audit-<date>-*.jsonl` 取最大
    /// NNN + 1（无既有 → 1）。重启 / 手动放置文件均安全。
    fn next_index_for(&self, dir: &Path, date: &str) -> std::io::Result<u32> {
        let prefix = format!("audit-{date}-");
        let mut max_index = 0u32;
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name().into_string().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "非 utf8 审计段文件名")
            })?;
            let Some(rest) = name.strip_prefix(&prefix) else {
                continue;
            };
            let Some(num) = rest.strip_suffix(".jsonl") else {
                continue;
            };
            if let Ok(n) = num.parse::<u32>() {
                max_index = max_index.max(n);
            }
        }
        Ok(max_index + 1)
    }

    /// 打开审计文件（append + create；Unix 权限 0600 强制收紧）。
    fn open_audit_file(path: &Path) -> std::io::Result<File> {
        let file = OpenOptions::new().append(true).create(true).open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
}

// ---------------------------------------------------------------------------
// 段文件约定
// ---------------------------------------------------------------------------

/// 目录内全部审计段路径（字典序 = 时间序）。只认严格段名
/// `audit-<YYYY-MM-DD>-<NNN>.jsonl`（NNN 数字，≥1 位）；其他文件
/// （含 legacy [`LEGACY_AUDIT_FILENAME`]）不参与——legacy 走
/// [`verify_chain`] 的显式 `--file` 路径。
fn audit_segment_paths(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().into_string().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "非 utf8 审计段文件名")
        })?;
        if is_segment_name(&name) {
            paths.push(dir.join(name));
        }
    }
    paths.sort();
    Ok(paths)
}

/// 严格段名判定：`audit-` + `YYYY-MM-DD-` + 数字 NNN + `.jsonl`。
fn is_segment_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("audit-")
        .and_then(|r| r.strip_suffix(".jsonl"))
    else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 4
        && parts[0].len() == 4
        && parts[1].len() == 2
        && parts[2].len() == 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// 段名 → (日期, 索引)。`audit-2026-12-25-001.jsonl` → ("2026-12-25", 1)。
fn parse_segment_name(path: &Path) -> Option<(String, u32)> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix("audit-")?.strip_suffix(".jsonl")?;
    let (date, index) = rest.rsplit_once('-')?;
    Some((date.to_owned(), index.parse().ok()?))
}

/// 今日 UTC 日期（`YYYY-MM-DD`）：[`now_rfc3339`] 前 10 字符（RFC 3339
/// 秒精度定长 20，切片安全）。
fn today_date() -> String {
    now_rfc3339()[..10].to_owned()
}

/// 尾行 → v2 记录：非法 JSON / 无 seq（legacy）/ v2 字段不全 → `None`
/// （调用方 fail-closed 或跳过）。
fn parse_v2_line(line: &str) -> Option<AuditRecordV2> {
    let value: Value = serde_json::from_str(line).ok()?;
    value.get("seq")?;
    serde_json::from_value(value).ok()
}

fn corrupt_tail_error(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "审计尾行损坏/不可解析（{}）——拒绝续链（fail-closed，不静默截断）",
            path.display()
        ),
    )
}

// ---------------------------------------------------------------------------
// 验证器
// ---------------------------------------------------------------------------

/// 链验证报告。`broken_at` = 首条违规记录的 seq（撕裂尾 = 最后合法 seq +
/// 1；legacy-after-v2 等无 seq 可指认的违规 = `None` 且 `reason` 非空）。
/// `verified` = 断点前完整验证的 v2 记录数。`legacy_records` = v2 段之前的
/// legacy（无 seq）行数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainReport {
    /// legacy（v1 格式，无 seq 字段）记录数。
    pub legacy_records: usize,
    /// 完整验证通过的 v2 记录数（断点前）。
    pub verified: usize,
    /// 首条违规位置（`None` = 无违规，或违规无 seq 可指认——看 `reason`）。
    pub broken_at: Option<u64>,
    /// 违规原因（`None` = 链完整）。
    pub reason: Option<String>,
}

/// 验证哈希链。`path` 为文件（单段）或目录（全部段按字典序拼接，链跨段
/// 延续；legacy [`LEGACY_AUDIT_FILENAME`] 不在目录段内——显式 `--file`
/// 验证 legacy 前缀）。规则：
/// - 空行跳过（宽容）；
/// - legacy 行（无 seq）：v2 段之前 = legacy 前缀计数；v2 段之后 = 结构
///   违规（broken_at = None，reason 非空）；
/// - v2 行：**每条**（含首条）重算哈希 == 存储哈希；首条另须 seq == 1 且
///   prev_hash = genesis；后续另须 seq == 前驱 +1、prev_hash == 前驱 hash；
///   未知字段 → 解析拒绝（`deny_unknown_fields`，按畸形记录报告）；
/// - 不可解析行（撕裂/损坏）：broken_at = 最后合法 seq + 1；
/// - **首条违规即停**（first violation wins）。
pub fn verify_chain(path: impl AsRef<Path>) -> std::io::Result<ChainReport> {
    let lines = collect_lines(path.as_ref())?;
    let mut report = ChainReport {
        legacy_records: 0,
        verified: 0,
        broken_at: None,
        reason: None,
    };
    let mut seen_v2 = false;
    let mut prev_seq: Option<u64> = None;
    let mut prev_hash: Option<String> = None;

    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                report.broken_at = Some(prev_seq.unwrap_or(0) + 1);
                report.reason = Some(format!("行不可解析（撕裂/损坏）: {e}"));
                break;
            }
        };
        if value.get("seq").is_none() {
            // legacy 行。
            if seen_v2 {
                report.reason = Some("legacy 记录出现在 v2 段之后（结构违规）".to_owned());
                break;
            }
            report.legacy_records += 1;
            continue;
        }
        let record: AuditRecordV2 = match serde_json::from_value(value) {
            Ok(r) => r,
            Err(e) => {
                report.broken_at = Some(prev_seq.unwrap_or(0) + 1);
                report.reason = Some(format!("v2 行字段不全/类型不符: {e}"));
                break;
            }
        };
        // Fix round Critical 1：哈希重算对**每条** v2 记录执行（含首条）
        // ——否则篡改首条 payload 而保持存储哈希可逃过检出（后续记录
        // prev_hash 链接的正是未变的存储哈希，链报告"完整"）。
        let hash_mismatch = record_hash(
            record.seq,
            &record.ts,
            &record.agent_id,
            record.session_id.as_deref(),
            record.pane_id.as_deref(),
            &record.kind,
            &record.payload,
            &record.prev_hash,
        ) != record.hash;

        let violation = if !seen_v2 {
            if record.seq != 1 {
                Some(format!("首条记录 seq 必须为 1，实际 {}", record.seq))
            } else if record.prev_hash != GENESIS_HASH {
                Some("首条记录 prev_hash 必须为 genesis（\"0\"*64）".to_owned())
            } else if hash_mismatch {
                Some("哈希不符（记录被篡改）".to_owned())
            } else {
                None
            }
        } else if Some(record.seq) != prev_seq.map(|s| s + 1) {
            Some(format!(
                "seq 不连续：期望 {}，实际 {}",
                prev_seq.map(|s| s + 1).unwrap_or(0),
                record.seq
            ))
        } else if prev_hash.as_deref() != Some(record.prev_hash.as_str()) {
            Some("prev_hash 与前驱记录哈希不符".to_owned())
        } else if hash_mismatch {
            Some("哈希不符（记录被篡改）".to_owned())
        } else {
            None
        };
        if let Some(reason) = violation {
            report.broken_at = Some(record.seq);
            report.reason = Some(reason);
            break;
        }
        seen_v2 = true;
        report.verified += 1;
        prev_seq = Some(record.seq);
        prev_hash = Some(record.hash);
    }
    Ok(report)
}

/// 文件 / 目录 → 行序列（目录 = 全部段按字典序拼接）。验证与 tail 共用。
fn collect_lines(path: &Path) -> std::io::Result<Vec<String>> {
    if path.is_dir() {
        let mut lines = Vec::new();
        for segment in audit_segment_paths(path)? {
            let text = std::fs::read_to_string(&segment)?;
            lines.extend(text.lines().map(str::to_owned));
        }
        Ok(lines)
    } else {
        Ok(std::fs::read_to_string(path)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

/// 取最后 `n` 条 v2 记录（时间序，旧→新）。**展示工具**：跳过空行 /
/// legacy 行 / 不可解析行，不验证链完整性（完整性判定用 [`verify_chain`]）。
/// `path` 为文件或目录（同 [`verify_chain`]）。
pub fn tail_records(path: impl AsRef<Path>, n: usize) -> std::io::Result<Vec<AuditRecordV2>> {
    let lines = collect_lines(path.as_ref())?;
    let mut records = Vec::new();
    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(record) = parse_v2_line(line) {
            records.push(record);
        }
    }
    let start = records.len().saturating_sub(n);
    Ok(records[start..].to_vec())
}
