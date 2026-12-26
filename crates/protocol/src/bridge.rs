//! 审批 bridge：agent 发起的注入进入终端的**唯一合法路径**（安全不变量 §3.3）。
//!
//! 不变量：**未审批输入永不抵达后端**。[`ApprovalBridge::request_injection`]
//! 只创建 pending 审批并写入 pending 审计记录（decision = null），绝不注入；
//! 只有 [`ApprovalBridge::resolve`] 收到 `Approve` 且该审批为 FIFO 队首时，
//! 才调用 `backend.send_input`。
//!
//! FIFO 语义（Review Focus 3）：同一 pane 的多个 pending 审批按请求顺序串行；
//! 决策可乱序到达（先批准 #2 再批准 #1），但注入严格按请求顺序——仅当队首
//! 已有决策时执行（approve → 注入，reject → 丢弃），随后出队并级联检查下一
//! 队首。不同 pane 的队列彼此独立，互不阻塞。
//!
//! 并发模型（Phase 0）：`&mut self` 串行中介——host（tessd::host）单线程
//! 顺序调用，测试因此自然（单任务顺序 await）。T7 约束：MCP server 从工具
//! handler 调用本 bridge 时需要串行化包装（Mutex / actor 队列）；且
//! `SessionBackend` trait 未声明 `Sync`，`Box<dyn SessionBackend>` 不可跨
//! 线程共享——bridge 若需跨线程持有，须先让后端契约满足 Send + Sync。
//!
//! `allow_injection` 配置门控（§9.5）**不在本层**：由 T7/T8 上层接线消费。
//! bridge 自身永远要求审批——这是它的存在理由。
//!
//! pane 租约门（T9，D14/M3——未决问题 5 定案）：`Inject` 类请求在审计/入队
//! **之前**经 [`LeaseGate::ensure`] 检查 pane 租约——他人持有 → 拒绝
//! （fail-closed：无审批创建、拒绝事件写 ToolCall 审计；安全不变量
//! §3.3 不受影响：拒绝路径零后端调用）。租约注册表本体
//! （`tessd::lease::LeaseRegistry`）在 daemon 层——依赖方向决定契约在本层
//! （protocol 不可依赖 tessd）。

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use session::{PaneId, SessionBackend};
use tokio::sync::broadcast;

use crate::ApprovalDecision;
use crate::audit::truncate_args_summary;
use crate::audit_v2::{
    AuditChainLog, AuditKind, AuditPayload, InjectionPayload, PermissionDecisionPayload,
    ToolCallPayload,
};

/// 单次审批请求的唯一标识：单个 [`ApprovalBridge`] 实例内单调递增（从 1 起）。
/// 内值私有——防止伪造越界 id。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ApprovalId(u64);

impl ApprovalId {
    /// IPC 线格式表示（Task 7）：返回内值计数器。
    ///
    /// IPC 协议以 u64 承载审批 id（[`crate::ipc::IpcRequest::ResolveApproval`]）；
    /// 内值保持私有以阻止**构造**任意 id，线格式只做单向透出。
    pub const fn as_u64(&self) -> u64 {
        self.0
    }

    /// 从线格式表示重建（Task 7，IPC server 侧消费入站请求）。
    ///
    /// 安全性：[`ApprovalBridge::resolve`] 有 unknown-id 守卫——伪造 / 越界
    /// id 只会得到 `unknown approval id` 错误，无法触碰他人审批；id 可猜测性
    /// 处于同用户信任边界内（§4.6 基线，peer credential 加固属 Phase 1）。
    pub const fn from_u64(value: u64) -> Self {
        Self(value)
    }
}

/// 请求方 agent 的来源身份：审计记录 `agent` / `session` 字段的输入
/// （设计文档 §4.6）。
///
/// Phase 0 最小设计（平面 struct，controller note 2）：§4.6 要求审计记录
/// 包含"来源 agent、会话"，两字段与本 struct 一一对应；两条审批流（ACP
/// 原生权限请求 / MCP 注入审批，§4.6 v0.3）收敛于本 bridge，调用方（T7）
/// 负责填入对应身份。不加流别判别 enum——审计记录 schema 由 brief 固定
/// （ts/agent/session/pane/command/decision），加字段属 YAGNI。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSource {
    /// 请求方 agent 名称（MCP client 名 / ACP agent 名）。
    pub agent: String,
    /// agent 所属会话标识；调用方无会话上下文时为 `None`。
    pub session: Option<String>,
}

/// pending 审批：在 pane 的 FIFO 队列中等待（仅 `Inject`；`FsWrite`/`Other`
/// 不入队——决策即消费），决策未达或已达但未执行。
struct PendingApproval {
    /// 审批动作（T4B 泛化：pane/text 由 `PermissionAction` 承载）。
    action: PermissionAction,
    agent: String,
    session: Option<String>,
    /// 用户决策：`None` = pending；`Some(_)` = 已决策（可能尚未执行，
    /// 等待成为队首——仅 `Inject` 有"未执行"窗口）。
    decision: Option<ApprovalDecision>,
}

/// 审批动作（T4B 泛化，§4.6:262 两条审批流统一）：MCP 注入审批
/// （[`ApprovalBridge::request_injection`]）与 ACP 原生权限请求
/// （[`ApprovalBridge::request_permission`]）收敛于同一 bridge——动作类别
/// 判别审计 kind 与执行路径。
///
/// 审计 kind 映射（基线 D10 三 kind 保持，controller 钉扎）：
/// - [`Inject`] 请求 → `Injection{decision:None}`（pending）；
/// - [`FsWrite`]/[`Other`] 请求 → `PermissionDecision{decision:None}`（pending）；
/// - 决策（全部类别）→ `PermissionDecision{decision:Some}`。
///
/// 执行语义（[`ApprovalBridge::resolve`]）：
/// - `Inject`：pane FIFO 队列（同一 pane 串行；跨 pane 独立）——approve →
///   `backend.send_input`，reject → 丢弃；
/// - `FsWrite`/`Other`：**决策即执行、无 pane 队列**（非终端注入）。注意
///   bridge 自身**不执行** `FsWrite` 的文件写（载荷只携带路径——内容不在
///   bridge 职责内）：决策经 [`ApprovalBridge::subscribe_decisions`] 广播，
///   宿主（tessd::agent_host）履约写盘 / 应答 agent。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAction {
    /// 向 `pane` 注入 `text`（终端注入——MCP send_input / ACP execute 类权限）。
    Inject { pane: PaneId, text: String },
    /// 写入 `path`（文件写——ACP fs/write_text_file 审批；内容由宿主履约）。
    FsWrite { path: PathBuf },
    /// 其他动作（ACP 非 execute 类权限等）：`description` 为用户决策描述。
    Other { description: String },
}

impl PermissionAction {
    /// 目标 pane（仅 `Inject`；其余 `None`——审计 `pane_id` 字段输入）。
    fn pane(&self) -> Option<&PaneId> {
        match self {
            Self::Inject { pane, .. } => Some(pane),
            Self::FsWrite { .. } | Self::Other { .. } => None,
        }
    }

    /// 决策展示 / 审计 `action` 字段文本：Inject → 命令文本；FsWrite → 目标
    /// 路径；Other → 描述。（审计内容边界：决策记录携带被决策动作文本——
    /// 脱敏在 [`AuditChainLog::log`] 内部执行，继承 Phase 0 命令文本策略。）
    fn summary_text(&self) -> String {
        match self {
            Self::Inject { text, .. } => text.clone(),
            Self::FsWrite { path } => path.to_string_lossy().into_owned(),
            Self::Other { description } => description.clone(),
        }
    }
}

/// pending 审批摘要（Task 8，R16）：[`ApprovalBridge::list_pending`] 的
/// 线格式投影——`tess approve list` 展示给用户决策所需的最小字段集
/// （id/agent/pane/command）。
///
/// **线契约**（[`crate::ipc::IpcResponse::PendingApprovals`] 携带）：命令
/// 文本进入 IPC **响应**是合法的——CLI 需要展示用户"批准的是什么"；这与
/// 审计内容边界（§9.2：工具调用审计记录绝不携带命令文本）是两回事，后者
/// 由 IPC server 侧的只读臂审计约定维持。
///
/// `session` 字段**不在**摘要内（controller note 1 钉扎的最小字段集；
/// Phase 0 CLI 无会话上下文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalSummary {
    /// 审批 id（线格式 u64，与 [`IpcRequest::ResolveApproval`] 对称）。
    pub id: u64,
    /// 请求方 agent 名称（pending 记录的 `agent`）。
    pub agent: String,
    /// 目标 pane；非 Inject 动作（[`PermissionAction::FsWrite`] /
    /// [`PermissionAction::Other`]）= `"-"`（诚实 N/A——非终端注入无 pane）。
    pub pane: String,
    /// 待决策动作文本（原样——展示用途；审计边界见上方文档）：Inject →
    /// 命令文本；FsWrite → 目标路径；Other → 动作描述（T4B 泛化：
    /// [`PermissionAction::summary_text`]）。
    pub command: String,
}

/// 决策广播容量（[`ApprovalBridge::decisions_tx`]）：订阅者滞后超过此深度 →
/// `RecvError::Lagged`（宿主记录错误——决策已不可恢复，agent 侧挂起暴露与
/// prompt 无硬超时同一记录口径，T8 watchdog 候选）。
const DECISION_BROADCAST_CAPACITY: usize = 256;

/// pane 租约错误（T9/D14/M3——未决问题 5 定案）。
///
/// 两种失败模式（诚实区分——调用方据此产出不同消息/修复提示）：
/// - [`Held`](Self::Held)：pane 租约被其他持有者占用（携带持有者身份——
///   agent 可告知用户"谁在占用"与强占修复路径）；
/// - [`NotHeld`](Self::NotHeld)：pane 无活跃租约（renew/release 目标不存在
///   或已过期——租约在调用时刻已被释放）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// pane 租约被 `holder` 持有（D14 优先级：用户 > 租约持有者 > 其他 agent）。
    Held { holder: String },
    /// `pane` 无活跃租约（renew/release 目标不存在或已过期）。
    NotHeld { pane: PaneId },
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held { holder } => write!(f, "pane lease held by {holder}"),
            Self::NotHeld { pane } => write!(f, "no active pane lease on {pane}"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// pane 租约门（T9/D14/M3）：bridge 注入前租约检查的契约——实现在 daemon 层
/// （`tessd::lease::LeaseGateAdapter` 包装 `LeaseRegistry`；依赖方向：
/// protocol 不可依赖 tessd，契约在本层，tessd 反向实现）。
///
/// 两个操作：
/// - [`ensure`](Self::ensure)：注入前检查或获取——空闲/过期 → acquire；当前
///   持有者 → 续租；其他持有者 → `Err(Held)`（bridge 拒绝的 fail-closed 依据）；
/// - [`force_take`](Self::force_take)：用户强占（D14：用户 > 租约持有者）——
///   立即生效，原持有者后续请求被拒；**不作废**既有 pending 审批（用户的
///   approve 决策即用户意志，注入文本已经用户决策通道）。
///
/// `Send + Sync`：bridge 经 `Arc<dyn LeaseGate>` 持有（实现在内部用 Mutex
/// 提供可变性——bridge 的 `&mut self` 串行中介不覆盖 gate 内部状态）。
pub trait LeaseGate: Send + Sync {
    /// 检查或获取：`holder` 请求向 `pane` 注入时调用。
    ///
    /// 空闲/过期 → acquire（Ok）；当前持有者 → 续租（Ok）；其他持有者 →
    /// `Err(LeaseError::Held)`。
    fn ensure(&self, pane: &str, holder: &str) -> Result<(), LeaseError>;

    /// 用户强占：`holder` 接管 `pane` 租约（立即生效；无 `Result`——强占是
    /// 用户决策而非请求，D14 用户优先级无失败模式）。
    fn force_take(&self, pane: &str, holder: &str);
}

/// [`ApprovalBridge::request_permission`] / [`ApprovalBridge::request_injection`]
/// 的失败模式（T9）：审计 IO 失败与租约拒绝是**两类失败**——调用方
/// （agent_host / ipc dispatch）必须区分并产出诚实消息（租约拒绝不得声称
/// "audit write failed"；审计失败不得伪装成租约问题）。
#[derive(Debug)]
pub enum RequestError {
    /// 审计写入失败（fail-closed R15：无审批创建；io::Error 保留 kind /
    /// OS 错误码——调用方可区分磁盘满 / 权限等并重试或告警）。
    Audit(std::io::Error),
    /// 租约拒绝（T9：pane 租约被其他持有者占用——无审批创建，拒绝事件已写
    /// ToolCall 审计）。
    Lease(LeaseError),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audit(e) => write!(f, "audit log write failed: {e}"),
            Self::Lease(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Audit(e) => Some(e),
            Self::Lease(e) => Some(e),
        }
    }
}

/// 审批 bridge：pending 队列 + 审计链日志（v2）+ 后端注入执行者。
pub struct ApprovalBridge {
    backend: Box<dyn SessionBackend>,
    audit: AuditChainLog,
    /// 单调递增 id 计数器（controller note 5：每实例从 1 起）。
    next_id: u64,
    /// approval id → pending 记录。
    pending: HashMap<ApprovalId, PendingApproval>,
    /// pane → pending 审批 id 的 FIFO 队列；队首是唯一可执行者。仅
    /// [`PermissionAction::Inject`] 入队（FsWrite/Other 无 pane 队列——
    /// 决策即消费）。
    queues: HashMap<PaneId, VecDeque<ApprovalId>>,
    /// 决策广播（T4B）：[`ApprovalBridge::resolve`] 记录决策后发出
    /// `(ApprovalId, ApprovalDecision)`——宿主（tessd::agent_host）订阅后
    /// 据此应答 agent（respond_permission）/ 履约文件写。容量 = 积压上界；
    /// 无订阅者时 send 为空操作（`let _`）。
    decisions_tx: broadcast::Sender<(ApprovalId, ApprovalDecision)>,
    /// pane 租约门（T9/D14/M3）：`None` = 无租约强制（[`Self::new`]——测试/
    /// 特殊部署便利路径，强制与否是**接线决策**）；daemon 生产路径经
    /// [`Self::with_lease_gate`] 恒接线。`Arc<dyn LeaseGate>`：gate 实现内部
    /// 持可变性（Mutex），bridge 只持契约引用。
    lease_gate: Option<Arc<dyn LeaseGate>>,
}

impl ApprovalBridge {
    /// 构造 bridge（**无租约门**——[`Self::with_lease_gate`] 为 daemon 生产
    /// 路径；本构造用于测试 / 特殊部署，pane 租约强制 = 接线决策，见
    /// `lease_gate` 字段文档）。`backend` 为注入执行者（R9 消费模式，同
    /// tessd::host），`audit` 为已打开的审计链日志（v2：哈希链 + 脱敏；单写者
    /// 所有权——bridge 独占，工具调用记录经 [`Self::log_tool_call`] 同一日志
    /// 串行写入）。
    pub fn new(backend: Box<dyn SessionBackend>, audit: AuditChainLog) -> Self {
        // 决策广播容量：pending 审批级频率（本地 IPC + agent 请求），积压
        // 上界充足；宿主消费循环常驻（有界背压继承项 #4 同款哲学）。
        let (decisions_tx, _) = broadcast::channel(DECISION_BROADCAST_CAPACITY);
        Self {
            backend,
            audit,
            next_id: 0,
            pending: HashMap::new(),
            queues: HashMap::new(),
            decisions_tx,
            lease_gate: None,
        }
    }

    /// 带 pane 租约门构造（T9/D14/M3——daemon 生产路径）。
    ///
    /// 与 [`Self::new`] 的差异：`Inject` 类请求在审计/入队**之前**经
    /// [`LeaseGate::ensure`] 检查（空闲 → acquire；当前持有者 → 续租；其他
    /// → 拒绝，fail-closed）；[`Self::force_take_lease`] 可用。
    pub fn with_lease_gate(
        backend: Box<dyn SessionBackend>,
        audit: AuditChainLog,
        lease_gate: Arc<dyn LeaseGate>,
    ) -> Self {
        Self {
            lease_gate: Some(lease_gate),
            ..Self::new(backend, audit)
        }
    }

    /// 列出当前可见的 pane（Task 7：只读直通后端）。
    ///
    /// Mediated Host Bridge（§3.3）：IPC server 侧的一切会话操作都经 bridge
    /// ——后端句柄由 bridge 独占，调用方不另持引用。只读、无审计（审计边界
    /// 由调用方在 IPC 层写工具调用记录，见 [`crate::ipc`]）。
    ///
    /// `&mut self`（而非 `&self`）：`ApprovalBridge` 为 Send 而非 Sync
    /// （后端 `Box<dyn SessionBackend>` 只泄漏 Send），`&self` 会使返回
    /// future 非 Send、破坏 owning task 的 `tokio::spawn`（`&mut T: Send`
    /// ⟺ `T: Send`）。单拥有者模型下独占借用本就是语义要求。
    pub async fn list_panes(&mut self) -> Vec<PaneId> {
        self.backend.list_panes().await
    }

    /// pending 审批快照（Task 8，R16）：[`PendingApprovalSummary`] 列表，
    /// 按 id 升序（= 请求顺序——确定性表格，`tess approve list` 消费）。
    ///
    /// 只读、无审计（与 [`Self::list_panes`] 同一约定：审计由 IPC 层只读臂
    /// 经 [`Self::log_tool_call`] 写 v2 ToolCall 记录）。已决策但未执行的
    /// 审批（非队首等待级联）**仍在列表中**——用户已决策但注入未发生，
    /// 列表如实反映。
    ///
    /// **同步 `&self`**（而非 [`Self::list_panes`] 的 `&mut self` + async）：
    /// 纯内存读（HashMap 投影 + 排序），无 future——`list_panes` 的 `&mut`
    /// 是 async 跨任务 Send 所需，此处无此约束；`&self` 是只读快照的自然
    /// 签名，调用方（IPC owning task）持 `&mut bridge` 亦可调用。
    pub fn list_pending(&self) -> Vec<PendingApprovalSummary> {
        let mut summaries: Vec<PendingApprovalSummary> = self
            .pending
            .iter()
            .map(|(id, record)| PendingApprovalSummary {
                id: id.as_u64(),
                agent: record.agent.clone(),
                pane: record
                    .action
                    .pane()
                    .cloned()
                    .unwrap_or_else(|| "-".to_owned()),
                command: record.action.summary_text(),
            })
            .collect();
        summaries.sort_by_key(|s| s.id);
        summaries
    }

    /// 工具调用审计直通（P4 / §9.1：全部工具调用——含只读——均审计）。
    ///
    /// **单写者链**：IPC server 的全部工具调用记录经本方法写入 bridge 独占
    /// 的同一 [`AuditChainLog`]（owning task 内串行——无第二句柄、seq/哈希
    /// 不分叉）。args 摘要在此截断至 200 字符（[`truncate_args_summary`]，
    /// 边界维持）；**绝不携带输出内容**（§9.2 内容边界）。
    ///
    /// fail-closed 语义由调用方（IPC 层）决定：写入失败 → 拒绝调用。
    pub fn log_tool_call(
        &mut self,
        agent: &str,
        tool: &str,
        args_summary: &str,
        pane: Option<&str>,
    ) -> std::io::Result<()> {
        self.log_tool_call_annotated(agent, tool, args_summary, pane, None)
    }

    /// 带 budget-exceeded 注记的工具调用审计（T5/D15）：`budget_exceeded =
    /// Some(true)` → v2 ToolCall 载荷携带注记字段（additive——非注记调用
    /// 经 [`Self::log_tool_call`] 线字节不变）。语义与 fail-closed 约定同
    /// [`Self::log_tool_call`]。
    pub fn log_tool_call_annotated(
        &mut self,
        agent: &str,
        tool: &str,
        args_summary: &str,
        pane: Option<&str>,
        budget_exceeded: Option<bool>,
    ) -> std::io::Result<()> {
        self.audit.log(
            AuditKind::ToolCall,
            agent,
            // Phase 0 MCP 流无会话上下文（与 v1 ToolCallEntry.session = None
            // 同一约定；逐调用身份属 Phase 1）。
            None,
            pane,
            AuditPayload::ToolCall(ToolCallPayload {
                tool: tool.to_owned(),
                args: truncate_args_summary(args_summary),
                budget_exceeded,
            }),
        )
    }

    /// agent 请求向 `pane` 注入 `text`。**不注入**（安全不变量 §3.3）：
    /// 委托 [`Self::request_permission`]（[`PermissionAction::Inject`]）——
    /// 租约检查（T9）→ 创建 pending 审批、写入 pending 审计记录（`Injection`
    /// 载荷，decision = null）、返回审批 id。既有调用方（MCP 注入流）零回归
    /// （错误类型 [`RequestError`] 的 `Audit` 臂 = 原 io::Error 语义）。
    pub fn request_injection(
        &mut self,
        pane: PaneId,
        text: &str,
        source: AgentSource,
    ) -> Result<ApprovalId, RequestError> {
        self.request_permission(
            PermissionAction::Inject {
                pane,
                text: text.to_owned(),
            },
            source,
        )
    }

    /// agent 权限请求（T4B，§4.6:262 统一）：按 [`PermissionAction`] 创建
    /// pending 审批——**不执行任何副作用**（安全不变量 §3.3 同款）。
    ///
    /// 审计 kind 映射（基线 D10 三 kind 保持）：
    /// - `Inject` → `Injection{decision:None}`（pane_id = 目标 pane）；
    /// - `FsWrite`/`Other` → `PermissionDecision{decision:None}`（pane_id =
    ///   null；`action` = 路径 / 描述；`approval_id` = 即将签发的 id——审计
    ///   先于插入，失败则 id 不消耗、无序号空洞，与 [`Self::request_injection`]
    ///   同一 fail-closed 次序）。
    ///
    /// 执行语义见 [`PermissionAction`] 文档（Inject = pane FIFO；其余 = 决策
    /// 即消费 + 广播）。错误类型 [`RequestError`]（T9）：审计 IO 失败与租约
    /// 拒绝是两类失败——调用方据此产出诚实消息（租约拒绝 ≠ "audit write
    /// failed"）；io::Error 保留 kind / OS 错误码（调用方可区分磁盘满 / 权限
    /// 等并重试或告警）；[`Self::resolve`] 的失败类混合（未知 id / 重复决策 /
    /// 注入失败），String 是其实用选择（不对称有意为之，继承 Phase 0 文档）。
    ///
    /// **pane 租约检查（T9/D14/M3，承重路径）**：[`PermissionAction::Inject`]
    /// 且接线了 [`LeaseGate`] 时，在审计/入队**之前** `gate.ensure(pane,
    /// source.agent)`——他人持有 → 拒绝（fail-closed：无审批创建、无注入、
    /// 拒绝事件写 ToolCall 审计 [`Self::log_lease_denial`]；`next_id` 不推进，
    /// 无序号空洞）。`FsWrite`/`Other` 无 pane → 租约不适用。
    pub fn request_permission(
        &mut self,
        action: PermissionAction,
        source: AgentSource,
    ) -> Result<ApprovalId, RequestError> {
        // 候选 id：审计先于插入（fail-closed R15）——审计失败时 next_id 不
        // 推进，无序号空洞（与既有 request_injection 次序同一保证）。
        let candidate = self.next_id + 1;
        match &action {
            PermissionAction::Inject { pane, text } => {
                // T9（D14/M3）：注入前租约检查——审计/入队之前，fail-closed：
                // 他人持有 → 拒绝（无审批、无注入；拒绝事件审计 best-effort，
                // 写入失败不改变拒绝决定——"不能 perform 就 deny"）。
                if let Some(gate) = &self.lease_gate
                    && let Err(e) = gate.ensure(pane, &source.agent)
                {
                    self.log_lease_denial(pane, &source, &e);
                    return Err(RequestError::Lease(e));
                }
                // 脱敏在 AuditChainLog::log 内部执行（写入前；明文 secret 不落盘）。
                self.audit
                    .log(
                        AuditKind::Injection,
                        &source.agent,
                        source.session.as_deref(),
                        Some(pane.as_str()),
                        AuditPayload::Injection(InjectionPayload {
                            command: text.clone(),
                            // 前向兼容字段：请求时恒 None（exit_code 回填属 Phase 2+）。
                            exit_code: None,
                            cwd: None,
                            // pending 语义：决策经 PermissionDecision 记录承载。
                            decision: None,
                        }),
                    )
                    .map_err(RequestError::Audit)?;
            }
            other => {
                self.audit
                    .log(
                        AuditKind::PermissionDecision,
                        &source.agent,
                        source.session.as_deref(),
                        None,
                        AuditPayload::PermissionDecision(PermissionDecisionPayload {
                            approval_id: candidate,
                            // pending 语义：决策未达（T4B 泛化：非 Inject 请求的
                            // pending 记录 = PermissionDecision{decision:None}）。
                            decision: None,
                            action: other.summary_text(),
                        }),
                    )
                    .map_err(RequestError::Audit)?;
            }
        }
        self.next_id = candidate;
        let id = ApprovalId(candidate);
        // pane FIFO 队列：仅 Inject（pane 串行语义）；FsWrite/Other 无队列。
        if let Some(pane) = action.pane() {
            self.queues.entry(pane.clone()).or_default().push_back(id);
        }
        self.pending.insert(
            id,
            PendingApproval {
                action,
                agent: source.agent,
                session: source.session,
                decision: None,
            },
        );
        Ok(id)
    }

    /// 租约拒绝事件审计（T9/D14/M3）：ToolCall 记录（P4——全部工具调用含
    /// 拒绝均审计；与 ipc `allow_injection` 拒绝臂同一 deny-arm 次序）。
    /// **best-effort**：审计写入失败不改变拒绝决定（fail-closed："不能
    /// perform 就 deny"）——诚实日志，拒绝仍成立。
    fn log_lease_denial(&mut self, pane: &PaneId, source: &AgentSource, err: &LeaseError) {
        let args = format!("denied: {err} (pane lease gate)");
        if let Err(e) = self.audit.log(
            AuditKind::ToolCall,
            &source.agent,
            source.session.as_deref(),
            Some(pane.as_str()),
            AuditPayload::ToolCall(ToolCallPayload {
                tool: "terminal.send_input".to_owned(),
                args: truncate_args_summary(&args),
                budget_exceeded: None,
            }),
        ) {
            tracing::warn!(
                error = %e,
                pane = %pane,
                "lease-denial audit write failed (denial still stands — fail-closed)"
            );
        }
    }

    /// 用户强占 `pane` 租约（T9/D14：用户 > 租约持有者——立即生效；
    /// `tess pane force-take` CLI 路径，holder 固定 `"user"`——CLI 无身份，
    /// 决策在 ipc dispatch 臂记录）。
    ///
    /// **不作废**既有 pending 审批：用户的 approve 决策即用户意志（优先级
    /// 用户 > 持有者），且注入文本已经用户决策通道——强占门控的是**后续
    /// 请求**（原持有者此后再请求 → `Held{user}` 拒绝）。
    ///
    /// # Errors
    ///
    /// 无租约门接线（[`Self::new`] 路径）→ `Err`（诚实：不伪造强占成功——
    /// 本实例不强制 pane 租约；daemon 生产路径经 [`Self::with_lease_gate`]
    /// 恒接线）。
    pub fn force_take_lease(&mut self, pane: PaneId, holder: &str) -> Result<(), String> {
        match &self.lease_gate {
            Some(gate) => {
                gate.force_take(&pane, holder);
                tracing::info!(pane = %pane, holder = %holder, "pane lease force-taken by user");
                Ok(())
            }
            None => Err(
                "no pane lease gate wired on this bridge (daemon production path wires one via ApprovalBridge::with_lease_gate)"
                    .to_owned(),
            ),
        }
    }

    /// 决策广播订阅（T4B）：订阅者收到 [`ApprovalBridge::resolve`] 发出的
    /// `(ApprovalId, ApprovalDecision)`（决策记录时刻——先于 Inject 的 FIFO
    /// 执行窗口；非 Inject 决策即消费）。宿主（tessd::agent_host）据此应答
    /// agent / 履约文件写。
    ///
    /// **同步 `&self`**（与 [`Self::list_pending`] 同一约定：纯内存读，无
    /// future）。订阅须在决策发出前建立（broadcast 语义：不回放历史）；
    /// 订阅者滞后超过 [`DECISION_BROADCAST_CAPACITY`] → `Lagged`（调用方
    /// 记录错误——决策不可恢复）。
    pub fn subscribe_decisions(&self) -> broadcast::Receiver<(ApprovalId, ApprovalDecision)> {
        self.decisions_tx.subscribe()
    }

    /// 用户对审批 `id` 作出决策。
    ///
    /// 决策可乱序到达：仅当 `id` 是其 pane 队列的**队首**时立即执行——
    /// approve → `backend.send_input`，reject → 丢弃；否则只记录决策
    /// （决策审计记录已写入），待其成为队首时按请求顺序执行。队首执行后
    /// 级联：下一队首若已决策则继续执行（FIFO 串行，Review Focus 3）。
    ///
    /// **非 Inject 动作（T4B）**：无 pane 队列——决策记录 + 审计后**即消费**
    /// （`FsWrite` 的文件写由宿主经决策广播履约，bridge 无内容不执行；
    /// `Other` 无 bridge 侧副作用）。
    ///
    /// **决策广播（T4B）**：决策记录后发出 `(id, decision)`
    /// （[`Self::subscribe_decisions`]）——先于 Inject 的 FIFO 执行窗口
    /// （宿主应答 agent 的时机；pane 串行语义不受影响）。
    ///
    /// 决策记录与决策审计记录同生共死：审计写入失败时回滚决策（可重试）。
    ///
    /// 注入失败：审批仍被消费（出队，避免 pane 队列死锁），且**级联不中断**
    /// ——已决策的后继继续执行（reviewer #1：否则预批准的后继卡在队首被静默
    /// 丢弃）；本次调用遇到的所有注入失败 join 后作为 `Err` 返回（每条命名
    /// 失败审批 id），不静默吞掉。决策审计记录已写入——Phase 0 内容边界只
    /// 记决策，不记注入结果。
    pub async fn resolve(
        &mut self,
        id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        // Phase 1：记录决策 + 追加决策审计记录（原子：审计失败则回滚）。
        // v2：决策记录 = PermissionDecision 载荷（approval_id + decision +
        // action = 被决策动作文本（Inject → 命令 / FsWrite → 路径 / Other →
        // 描述），脱敏在 AuditChainLog::log 内部执行）。
        let action = {
            let record = self
                .pending
                .get_mut(&id)
                .ok_or_else(|| format!("unknown approval id: {id:?}"))?;
            if record.decision.is_some() {
                return Err(format!("approval already resolved: {id:?}"));
            }
            record.decision = Some(decision.clone());
            match self.audit.log(
                AuditKind::PermissionDecision,
                &record.agent,
                record.session.as_deref(),
                record.action.pane().map(String::as_str),
                AuditPayload::PermissionDecision(PermissionDecisionPayload {
                    approval_id: id.as_u64(),
                    decision: Some(decision.clone()),
                    action: record.action.summary_text(),
                }),
            ) {
                Ok(()) => record.action.clone(),
                Err(e) => {
                    record.decision = None;
                    return Err(format!("audit log write failed: {e}"));
                }
            }
        };

        // 决策广播（T4B）：记录时刻发出——宿主应答 agent / 履约文件写。
        // 无订阅者 = 空操作；订阅者滞后 = Lagged（宿主记录，见 subscribe 文档）。
        let _ = self.decisions_tx.send((id, decision));

        // 非 Inject：决策即消费（无 pane 队列；FsWrite 写盘由宿主履约）。
        let PermissionAction::Inject { pane, .. } = action else {
            self.pending.remove(&id);
            return Ok(());
        };

        // Phase 2：FIFO 闸门——仅队首可执行。非队首：决策已记录，等待。
        let is_head = self
            .queues
            .get(&pane)
            .and_then(|q| q.front())
            .is_some_and(|front| *front == id);
        if !is_head {
            return Ok(());
        }

        // Phase 3：执行队首并级联——只推进已决策的队首。
        // 注入失败**不中断级联**（reviewer #1）：失败的队首被消费、队列照常
        // 推进，否则预批准的后继会卡在队首被静默丢弃（审计说 "approve" 而
        // 命令永不执行）。本次 resolve 遇到的所有注入失败都记录在案，最终
        // join 返回（每条命名失败审批 id）——不静默吞掉任何失败。
        let mut cursor = id;
        let mut failures: Vec<String> = Vec::new();
        loop {
            let (pane, text, decision) = {
                let record = self.pending.get(&cursor).expect("队首必在 pending 表中");
                let decision = record
                    .decision
                    .clone()
                    .expect("队首执行前必已决策（Phase 2/级联检查保证）");
                let PermissionAction::Inject { pane, text } = &record.action else {
                    // 防御分支（fix round Minor 1）：结构上不可达（仅 Inject 入队
                    // + 级联仅推进已决策队首），但产品代码不留 panic 路径——
                    // 诚实日志 + 消费损坏记录 + 出队（保持「队首 ∈ pending」
                    // 不变量，否则下次 resolve 在 `expect` 处 panic——不变量
                    // 只是被推迟而非消除）+ 级联终止（损坏记录无可执行文本；
                    // 后继已决策队首待下次该 pane resolve 推进）。
                    tracing::error!(
                        approval = ?cursor,
                        "pending record is not Inject-class at queue head (structurally unreachable); consuming to preserve queue invariant"
                    );
                    self.pending.remove(&cursor);
                    for queue in self.queues.values_mut() {
                        if let Some(pos) = queue.iter().position(|queued| *queued == cursor) {
                            queue.remove(pos);
                        }
                    }
                    self.queues.retain(|_, queue| !queue.is_empty());
                    break;
                };
                (pane.clone(), text.clone(), decision)
            };
            let injection = match decision {
                ApprovalDecision::Approve => self.backend.send_input(&pane, &text).await,
                ApprovalDecision::Reject => Ok(()),
            };

            // 无论成败都消费 cursor：失败时避免 pane 队列死锁。
            self.pending.remove(&cursor);
            if let Some(queue) = self.queues.get_mut(&pane) {
                queue.pop_front();
                if queue.is_empty() {
                    self.queues.remove(&pane);
                }
            }

            // 注入失败：记录（不中断级联——见上方注释）。
            if let Err(e) = injection {
                failures.push(format!("send_input failed for {cursor:?}: {e}"));
            }

            // 级联：下一队首仅当已决策才继续执行。
            let next = self
                .queues
                .get(&pane)
                .and_then(|q| q.front().copied())
                .filter(|next| self.pending.get(next).is_some_and(|r| r.decision.is_some()));
            match next {
                Some(next) => cursor = next,
                None => break,
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests (fix round Minor 1): cascade defensive branch
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// 记录注入的 mock 后端（tests/bridge.rs 同模式）。
    #[derive(Default)]
    struct MockBackend {
        inputs: Arc<Mutex<Vec<(PaneId, String)>>>,
        calls: AtomicUsize,
    }

    impl SessionBackend for MockBackend {
        fn list_panes(&self) -> Pin<Box<dyn Future<Output = Vec<PaneId>> + Send + '_>> {
            Box::pin(async move { Vec::new() })
        }

        fn send_input(
            &self,
            pane: &PaneId,
            text: &str,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
            let pane = pane.clone();
            let text = text.to_owned();
            let inputs = Arc::clone(&self.inputs);
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                inputs.lock().unwrap().push((pane, text));
                Ok(())
            })
        }
    }

    /// Minor 1（fix round）：级联队首的**损坏 pending 记录**（非 Inject）——
    /// 结构上不可达（仅 Inject 入队 + 级联仅推进已决策队首），但产品代码
    /// 不得留 panic 路径：防御性 consume + 出队 + 日志，队列不变量保持
    /// （否则下次 resolve 在 `expect` 处 panic——不变量只是被推迟而非消除）。
    /// 构造：id2 先决策（非队首 → 等待）→ 白盒改写其 action 为 FsWrite →
    /// resolve(id1) 级联推进到 id2 → 解构命中损坏记录。
    /// RED（修复前）：`unreachable!()` panic。
    #[tokio::test]
    async fn cascade_defensive_consume_on_non_inject_pending() {
        let dir = std::env::temp_dir().join(format!(
            "bridge-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let inputs: Arc<Mutex<Vec<(PaneId, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = ApprovalBridge::new(
            Box::new(MockBackend {
                inputs: Arc::clone(&inputs),
                calls: AtomicUsize::new(0),
            }),
            AuditChainLog::open_file(dir.join("audit.jsonl")).expect("open audit"),
        );
        let source = AgentSource {
            agent: "unit-test".to_owned(),
            session: None,
        };

        // 两条 Inject 审批（同 pane 队列 [id1, id2]）。
        let id1 = bridge
            .request_permission(
                PermissionAction::Inject {
                    pane: "pane-1".to_owned(),
                    text: "cmd1".to_owned(),
                },
                source.clone(),
            )
            .expect("request id1");
        let id2 = bridge
            .request_permission(
                PermissionAction::Inject {
                    pane: "pane-1".to_owned(),
                    text: "cmd2".to_owned(),
                },
                source,
            )
            .expect("request id2");

        // id2 先决策（非队首 → 决策记录、等待）。
        bridge
            .resolve(id2, ApprovalDecision::Approve)
            .await
            .expect("resolve id2");
        // 损坏构造：id2 的 action → FsWrite（生产代码不可达——仅白盒）。
        bridge.pending.get_mut(&id2).expect("id2 pending").action = PermissionAction::FsWrite {
            path: PathBuf::from("/tmp/x"),
        };

        // resolve(id1) → 级联执行 id1 → 队首推进到 id2（已决策）→ 解构命中
        // 损坏记录 → 防御分支（修复前：panic）。
        bridge
            .resolve(id1, ApprovalDecision::Approve)
            .await
            .expect("resolve id1 must not panic");

        // 防御性消费：pending 空 + 队列排空（不变量保持）。
        assert!(
            bridge.pending.is_empty(),
            "corrupted record must be consumed"
        );
        assert!(bridge.queues.is_empty(), "queue must be drained");
        // id1 正常执行（cmd1 注入落 mock 后端）。
        let seen = inputs.lock().unwrap().clone();
        assert!(
            seen.iter().any(|(p, t)| p == "pane-1" && t == "cmd1"),
            "id1 must execute: {seen:?}"
        );
        // 不变量后续验证：再次 resolve 不 panic（未知 id → Err 路径）。
        let _ = bridge.resolve(id1, ApprovalDecision::Approve).await;

        let _ = std::fs::remove_dir_all(&dir);
    }
}
