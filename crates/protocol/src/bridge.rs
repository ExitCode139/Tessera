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

use session::{PaneId, SessionBackend};

use crate::ApprovalDecision;
use crate::audit::{self, AuditEntry, AuditLog};

/// 单次审批请求的唯一标识：单个 [`ApprovalBridge`] 实例内单调递增（从 1 起）。
/// 内值私有——防止伪造越界 id。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ApprovalId(u64);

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

/// 审批 bridge：pending 队列 + 审计日志 + 后端注入执行者。
pub struct ApprovalBridge {
    backend: Box<dyn SessionBackend>,
    audit: AuditLog,
    /// 单调递增 id 计数器（controller note 5：每实例从 1 起）。
    next_id: u64,
    /// approval id → pending 记录。
    pending: HashMap<ApprovalId, PendingApproval>,
    /// pane → pending 审批 id 的 FIFO 队列；队首是唯一可执行者。
    queues: HashMap<PaneId, VecDeque<ApprovalId>>,
}

impl ApprovalBridge {
    /// 构造 bridge。`backend` 为注入执行者（R9 消费模式，同 tessd::host），
    /// `audit` 为已打开的 append-only 审计日志。
    pub fn new(backend: Box<dyn SessionBackend>, audit: AuditLog) -> Self {
        Self {
            backend,
            audit,
            next_id: 0,
            pending: HashMap::new(),
            queues: HashMap::new(),
        }
    }

    /// agent 请求向 `pane` 注入 `text`。**不注入**（安全不变量 §3.3）：
    /// 创建 pending 审批、写入 pending 审计记录（decision = null）、返回
    /// 审批 id。
    ///
    /// pending 审计记录是不变量的一部分：写入失败时 panic 中止（fail-closed）
    /// ——宁可崩溃也不让未审计的审批存在。审计先于插入：panic 后不残留
    /// 未审计的 pending 状态。
    pub fn request_injection(
        &mut self,
        pane: PaneId,
        text: &str,
        source: AgentSource,
    ) -> ApprovalId {
        self.next_id += 1;
        let id = ApprovalId(self.next_id);
        let record = PendingApproval {
            pane: pane.clone(),
            text: text.to_owned(),
            agent: source.agent,
            session: source.session,
            decision: None,
        };
        let entry = AuditEntry {
            ts: audit::now_rfc3339(),
            agent: record.agent.clone(),
            session: record.session.clone(),
            pane: record.pane.clone(),
            command: record.text.clone(),
            decision: None,
        };
        self.audit.log(entry).expect(
            "audit: pending 记录写入失败——拒绝创建未审计审批（安全不变量 §3.3，fail-closed）",
        );
        self.pending.insert(id, record);
        self.queues.entry(pane).or_default().push_back(id);
        id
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
    /// 注入失败：审批仍被消费（出队，避免 pane 队列死锁），错误原样返回；
    /// 决策审计记录已写入——Phase 0 内容边界只记决策，不记注入结果。
    pub async fn resolve(
        &mut self,
        id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        // Phase 1：记录决策 + 追加决策审计记录（原子：审计失败则回滚）。
        let pane = {
            let record = self
                .pending
                .get_mut(&id)
                .ok_or_else(|| format!("unknown approval id: {id:?}"))?;
            if record.decision.is_some() {
                return Err(format!("approval already resolved: {id:?}"));
            }
            record.decision = Some(decision.clone());
            let entry = AuditEntry {
                ts: audit::now_rfc3339(),
                agent: record.agent.clone(),
                session: record.session.clone(),
                pane: record.pane.clone(),
                command: record.text.clone(),
                decision: Some(decision),
            };
            match self.audit.log(entry) {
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
        let mut cursor = id;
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

            // 注入失败：错误上报（审批已消费，队列已推进）。
            injection.map_err(|e| format!("send_input failed for {cursor:?}: {e}"))?;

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
        Ok(())
    }
}
