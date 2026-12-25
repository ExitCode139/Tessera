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

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use session::{PaneId, SessionBackend};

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

/// pending 审批：在 pane 的 FIFO 队列中等待，决策未达或已达但未执行。
struct PendingApproval {
    pane: PaneId,
    text: String,
    agent: String,
    session: Option<String>,
    /// 用户决策：`None` = pending；`Some(_)` = 已决策（可能尚未执行，
    /// 等待成为队首）。
    decision: Option<ApprovalDecision>,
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
    /// 目标 pane。
    pub pane: String,
    /// 待注入的命令文本（原样——展示用途；审计边界见上方文档）。
    pub command: String,
}

/// 审批 bridge：pending 队列 + 审计链日志（v2）+ 后端注入执行者。
pub struct ApprovalBridge {
    backend: Box<dyn SessionBackend>,
    audit: AuditChainLog,
    /// 单调递增 id 计数器（controller note 5：每实例从 1 起）。
    next_id: u64,
    /// approval id → pending 记录。
    pending: HashMap<ApprovalId, PendingApproval>,
    /// pane → pending 审批 id 的 FIFO 队列；队首是唯一可执行者。
    queues: HashMap<PaneId, VecDeque<ApprovalId>>,
}

impl ApprovalBridge {
    /// 构造 bridge。`backend` 为注入执行者（R9 消费模式，同 tessd::host），
    /// `audit` 为已打开的审计链日志（v2：哈希链 + 脱敏；单写者所有权——
    /// bridge 独占，工具调用记录经 [`Self::log_tool_call`] 同一日志串行写入）。
    pub fn new(backend: Box<dyn SessionBackend>, audit: AuditChainLog) -> Self {
        Self {
            backend,
            audit,
            next_id: 0,
            pending: HashMap::new(),
            queues: HashMap::new(),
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
                pane: record.pane.clone(),
                command: record.text.clone(),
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
            }),
        )
    }

    /// agent 请求向 `pane` 注入 `text`。**不注入**（安全不变量 §3.3）：
    /// 创建 pending 审批、写入 pending 审计记录（`Injection` 载荷，
    /// decision = null）、返回审批 id。
    ///
    /// **fail-closed（R15）**：pending 审计记录是不变量的一部分——审计写入
    /// 失败时返回 `Err`，**不插入 pending、绝不注入**：宁可拒绝请求也不让
    /// 未审计的审批存在。审计先于插入：失败路径不残留任何状态（id 计数器
    /// 也不消耗，无序号空洞；v2 链的 seq/head_hash 同样只在 flush 成功后
    /// 推进——见 [`AuditChainLog::log`]）。
    ///
    /// 错误类型选 [`std::io::Error`] 而非 String（与 `resolve` 的 String 不
    /// 对称，是有意为之）：本方法唯一失败源是审计 IO，io::Error 保留 kind /
    /// OS 错误码（调用方可区分磁盘满 / 权限等并重试或告警）；`resolve` 的
    /// 失败类混合（未知 id / 重复决策 / 注入失败），String 是其实用选择。
    pub fn request_injection(
        &mut self,
        pane: PaneId,
        text: &str,
        source: AgentSource,
    ) -> Result<ApprovalId, std::io::Error> {
        let record = PendingApproval {
            pane: pane.clone(),
            text: text.to_owned(),
            agent: source.agent,
            session: source.session,
            decision: None,
        };
        // fail-closed（§3.3）：审计先于插入，写入失败 → Err，无未审计状态残留。
        // 脱敏在 AuditChainLog::log 内部执行（写入前；明文 secret 不落盘）。
        self.audit.log(
            AuditKind::Injection,
            &record.agent,
            record.session.as_deref(),
            Some(&record.pane),
            AuditPayload::Injection(InjectionPayload {
                command: record.text.clone(),
                // 前向兼容字段：请求时恒 None（exit_code 回填属 Phase 2+）。
                exit_code: None,
                cwd: None,
                // pending 语义：决策经 PermissionDecision 记录承载。
                decision: None,
            }),
        )?;
        self.next_id += 1;
        let id = ApprovalId(self.next_id);
        self.pending.insert(id, record);
        self.queues.entry(pane).or_default().push_back(id);
        Ok(id)
    }

    /// 用户对审批 `id` 作出决策。
    ///
    /// 决策可乱序到达：仅当 `id` 是其 pane 队列的**队首**时立即执行——
    /// approve → `backend.send_input`，reject → 丢弃；否则只记录决策
    /// （决策审计记录已写入），待其成为队首时按请求顺序执行。队首执行后
    /// 级联：下一队首若已决策则继续执行（FIFO 串行，Review Focus 3）。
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
        // action = 被决策命令文本，脱敏在 AuditChainLog::log 内部执行）。
        let pane = {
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
                Some(&record.pane),
                AuditPayload::PermissionDecision(PermissionDecisionPayload {
                    approval_id: id.as_u64(),
                    decision,
                    action: record.text.clone(),
                }),
            ) {
                Ok(()) => record.pane.clone(),
                Err(e) => {
                    record.decision = None;
                    return Err(format!("audit log write failed: {e}"));
                }
            }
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
                (record.pane.clone(), record.text.clone(), decision)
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
