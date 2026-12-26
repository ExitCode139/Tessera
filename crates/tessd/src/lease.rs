//! pane 租约（T9 / D14 / M3——未决问题 5 定案的实现）。
//!
//! 语义（设计基线 D14：pane 所有权 = 租约；M3：默认 TTL 60s）：
//! - **互斥**：一个 pane 同一时刻至多一个租约持有者；其他 agent 的注入请求
//!   被 [`protocol::bridge::LeaseGate::ensure`] 拒绝（fail-closed，bridge 侧
//!   强制——本模块只提供注册表与 gate 适配）；
//! - **超时自动释放**：租约携带 [`Instant`] 到期点；`acquire` 侧**惰性过期**
//!   （过期 = 空闲——正确性不依赖 sweeper 时序），daemon 常驻 sweeper 任务
//!   周期 [`LeaseRegistry::sweep_expired`]（事件 + map 卫生）；
//! - **用户强占**：[`LeaseRegistry::force_take`]（D14 优先级：用户 > 租约持有者
//!   > 其他 agent）——立即生效，无 `Result`（用户决策而非请求）；
//! - **续租**：持有者 `renew` / 同持有者再 `acquire` 延长期限（默认 TTL——
//!   [`PaneLease`] 结构钉扎无 ttl 字段，renew 用注册表默认值）。
//!
//! 依赖方向：`LeaseError` / `LeaseGate` 契约在 `protocol::bridge`（protocol
//! 不可依赖 tessd；tessd 反向实现）——[`LeaseGateAdapter`] 是 bridge 注入前
//! 检查的接线面（daemon 生产路径经 `ApprovalBridge::with_lease_gate` 接入）。
//!
//! R13：零新依赖（`HashMap` + `Instant` + std `Mutex`）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use protocol::bridge::{LeaseError, LeaseGate};
use session::PaneId;

/// 单个 pane 租约记录（brief 钉扎结构）。
#[derive(Debug, Clone)]
pub struct PaneLease {
    /// 目标 pane。
    pub pane: PaneId,
    /// 持有者身份（ACP agent id / MCP 实例标签 / `"user"` 强占）。
    pub holder: String,
    /// 到期点（D14 超时自动释放；`Instant` 单调——不受系统时钟调整影响）。
    pub expires: Instant,
}

/// pane 租约注册表：pane → 租约。逻辑层（无 IO / 无异步）——线程安全经
/// [`LeaseGateAdapter`] 的 `Mutex` 提供（bridge 跨任务持 `Arc<dyn LeaseGate>`）。
#[derive(Debug)]
pub struct LeaseRegistry {
    leases: HashMap<PaneId, PaneLease>,
    /// 默认 TTL（`--pane-lease-ttl`，M3 默认 60s；config 校验 1..=86400）。
    default_ttl: Duration,
}

impl LeaseRegistry {
    /// 构造注册表（`default_ttl` = renew / force_take 的期限）。
    pub fn new(default_ttl: Duration) -> Self {
        Self {
            leases: HashMap::new(),
            default_ttl,
        }
    }

    /// 默认 TTL（[`LeaseGateAdapter::ensure`] 的 acquire 期限）。
    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// 当前持有者（**活跃**租约——过期视同无持有；惰性过期与 acquire 同口径）。
    pub fn holder(&self, pane: &str) -> Option<&str> {
        self.leases
            .get(pane)
            .filter(|lease| lease.expires > Instant::now())
            .map(|lease| lease.holder.as_str())
    }

    /// 活跃租约记录（过期视同无——[`Self::holder`] 同口径）。
    pub fn lease(&self, pane: &str) -> Option<&PaneLease> {
        self.leases
            .get(pane)
            .filter(|lease| lease.expires > Instant::now())
    }

    /// 获取 / 续租（bridge `ensure` 的原子语义基础）。
    ///
    /// - 空闲或已过期 → 安装新租约（期限 `ttl`；惰性过期——sweeper 滞后不影响
    ///   正确性）；
    /// - 同持有者 → 续租（期限 `ttl`——调用方意图优先）；
    /// - 其他持有者 → `Err(LeaseError::Held)`（**不改变**现有持有者）。
    pub fn acquire(&mut self, pane: &str, holder: &str, ttl: Duration) -> Result<(), LeaseError> {
        let now = Instant::now();
        match self.leases.get(pane) {
            Some(existing) if existing.expires > now => {
                if existing.holder == holder {
                    // 同持有者再 acquire = 续租（不报 Held）。
                    let lease = self
                        .leases
                        .get_mut(pane)
                        .expect("命中分支必在表中（上方 get 已证）");
                    lease.expires = now + ttl;
                    Ok(())
                } else {
                    Err(LeaseError::Held {
                        holder: existing.holder.clone(),
                    })
                }
            }
            _ => {
                // 空闲 / 已过期：安装新租约（过期条目被原位覆盖——无需先 sweep）。
                self.leases.insert(
                    pane.to_owned(),
                    PaneLease {
                        pane: pane.to_owned(),
                        holder: holder.to_owned(),
                        expires: now + ttl,
                    },
                );
                Ok(())
            }
        }
    }

    /// 持有者续租（期限 = 注册表默认 TTL——[`PaneLease`] 钉扎无 ttl 字段）。
    ///
    /// - 活跃租约 + 持有者匹配 → 延至 `now + default_ttl`；
    /// - 活跃租约 + 其他持有者 → `Err(Held)`；
    /// - 无租约或已过期 → `Err(NotHeld)`（诚实：无活跃租约可续——过期条目
    ///   待 acquire 覆盖或 sweep 清除）。
    pub fn renew(&mut self, pane: &str, holder: &str) -> Result<(), LeaseError> {
        let now = Instant::now();
        match self.leases.get(pane) {
            Some(existing) if existing.expires > now => {
                if existing.holder == holder {
                    let lease = self
                        .leases
                        .get_mut(pane)
                        .expect("命中分支必在表中（上方 get 已证）");
                    lease.expires = now + self.default_ttl;
                    Ok(())
                } else {
                    Err(LeaseError::Held {
                        holder: existing.holder.clone(),
                    })
                }
            }
            _ => Err(LeaseError::NotHeld {
                pane: pane.to_owned(),
            }),
        }
    }

    /// 释放租约（无条件移除——签名钉扎无 holder：release = 放弃对该 pane 的
    /// 主张；agent 退出路径不显式调用，TTL 兜底——见 task-9-report 记录）。
    ///
    /// # Errors
    ///
    /// 无租约（或已被移除）→ `Err(NotHeld)`。
    pub fn release(&mut self, pane: &str) -> Result<(), LeaseError> {
        if self.leases.remove(pane).is_some() {
            Ok(())
        } else {
            Err(LeaseError::NotHeld {
                pane: pane.to_owned(),
            })
        }
    }

    /// 用户强占（D14：用户 > 租约持有者——**立即生效**，无条件作废旧租约并
    /// 安装新租约，期限 = 默认 TTL）。无 `Result`：强占是用户决策而非请求。
    /// TTL 到期后回到竞争态（用户租约过期 → 任何 agent 可 acquire）。
    pub fn force_take(&mut self, pane: &str, holder: &str) {
        self.leases.insert(
            pane.to_owned(),
            PaneLease {
                pane: pane.to_owned(),
                holder: holder.to_owned(),
                expires: Instant::now() + self.default_ttl,
            },
        );
    }

    /// 清除全部过期租约，返回被扫 pane（升序——确定性）。daemon sweeper 任务
    /// 周期调用（事件经 tracing——过期释放是运营可见事件）；`acquire` 侧惰性
    /// 过期保证正确性不依赖本方法时序（map 卫生 + 事件是增值）。
    pub fn sweep_expired(&mut self) -> Vec<PaneId> {
        let now = Instant::now();
        let mut expired: Vec<PaneId> = self
            .leases
            .iter()
            .filter(|(_, lease)| lease.expires <= now)
            .map(|(pane, _)| pane.clone())
            .collect();
        expired.sort();
        for pane in &expired {
            self.leases.remove(pane);
        }
        if !expired.is_empty() {
            tracing::info!(panes = ?expired, "pane leases expired; released");
        }
        expired
    }
}

/// [`LeaseGate`] 实现：`Mutex<LeaseRegistry>` 适配（bridge 经
/// `Arc<dyn LeaseGate>` 持有——`LeaseGate: Send + Sync` 由 std `Mutex` 满足；
/// 锁毒恢复经 `unwrap_or_else(|e| e.into_inner())`——代码库既定约定）。
#[derive(Debug)]
pub struct LeaseGateAdapter {
    registry: Mutex<LeaseRegistry>,
}

impl LeaseGateAdapter {
    /// 构造适配器（`default_ttl` = `--pane-lease-ttl`，M3 默认 60s）。
    pub fn new(default_ttl: Duration) -> Self {
        Self {
            registry: Mutex::new(LeaseRegistry::new(default_ttl)),
        }
    }

    /// 当前持有者快照（测试 / 诊断读面——克隆透出，不泄漏锁）。
    pub fn holder(&self, pane: &str) -> Option<String> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .holder(pane)
            .map(str::to_owned)
    }

    /// 白盒注册表访问（测试注入短 TTL 租约等；生产路径不经此）。
    pub fn with_registry(&self, f: impl FnOnce(&mut LeaseRegistry)) {
        f(&mut self.registry.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// 过期清除（daemon sweeper 任务消费；事件经 [`LeaseRegistry::sweep_expired`]）。
    pub fn sweep_expired(&self) -> Vec<PaneId> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sweep_expired()
    }
}

impl LeaseGate for LeaseGateAdapter {
    /// 检查或获取（bridge 注入前检查的 gate 语义）：当前持有者 → 续租；
    /// 空闲/过期 → acquire（默认 TTL）；其他持有者 → `Err(Held)`（经
    /// [`LeaseRegistry::acquire`] 的组合语义——拒绝不改变持有者）。
    fn ensure(&self, pane: &str, holder: &str) -> Result<(), LeaseError> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        // 先判持有者（终结 `lease()` 的不可变借用——`renew`/`acquire` 需
        // `&mut`；is_some_and 而非 match 守卫 = 借用期不跨臂）。
        let is_current_holder = registry
            .lease(pane)
            .is_some_and(|lease| lease.holder == holder);
        if is_current_holder {
            registry.renew(pane, holder)
        } else {
            let ttl = registry.default_ttl();
            registry.acquire(pane, holder, ttl)
        }
    }

    /// 用户强占（直通 [`LeaseRegistry::force_take`]——立即生效）。
    fn force_take(&self, pane: &str, holder: &str) {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .force_take(pane, holder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const TTL: Duration = Duration::from_secs(60);

    // -----------------------------------------------------------------------
    // acquire：空闲获取 / 他人持有拒绝 / 同持有者续租 / 过期后第二 agent 获取
    // -----------------------------------------------------------------------

    #[test]
    fn acquire_free_pane_installs_lease() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", TTL).expect("acquire free");
        assert_eq!(reg.holder("pane-1"), Some("agent-a"));
    }

    #[test]
    fn acquire_by_other_holder_denied_with_held() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", TTL).expect("a acquires");
        let err = reg
            .acquire("pane-1", "agent-b", TTL)
            .expect_err("b must be denied while a holds");
        assert!(
            matches!(&err, LeaseError::Held { holder } if holder == "agent-a"),
            "denial must name the current holder: {err:?}"
        );
        // 拒绝不得改变持有者。
        assert_eq!(reg.holder("pane-1"), Some("agent-a"));
    }

    #[test]
    fn acquire_by_same_holder_renews() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", TTL).expect("a acquires");
        let before = reg.lease("pane-1").expect("lease").expires;
        // 同持有者再 acquire = 续租（不报 Held）。
        reg.acquire("pane-1", "agent-a", TTL)
            .expect("same holder renews");
        let after = reg.lease("pane-1").expect("lease").expires;
        assert!(after >= before, "renew must not shrink expiry");
        assert_eq!(reg.holder("pane-1"), Some("agent-a"));
    }

    #[test]
    fn acquire_after_expiry_allows_second_agent() {
        // 租约过期释放 → 第二 agent 获取（D14 超时自动释放）。
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", Duration::from_millis(50))
            .expect("a acquires with short ttl");
        std::thread::sleep(Duration::from_millis(120));
        reg.acquire("pane-1", "agent-b", TTL)
            .expect("b must acquire after a's lease expired");
        assert_eq!(reg.holder("pane-1"), Some("agent-b"));
    }

    // -----------------------------------------------------------------------
    // renew：持有者续期 / 他人拒绝 / 无租约 NotHeld
    // -----------------------------------------------------------------------

    #[test]
    fn renew_by_holder_extends_expiry() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", Duration::from_millis(80))
            .expect("a acquires");
        let before = reg.lease("pane-1").expect("lease").expires;
        std::thread::sleep(Duration::from_millis(20));
        reg.renew("pane-1", "agent-a").expect("holder renews");
        let after = reg.lease("pane-1").expect("lease").expires;
        assert!(
            after > before,
            "renew must extend expiry: {before:?} -> {after:?}"
        );
        assert_eq!(reg.holder("pane-1"), Some("agent-a"));
    }

    #[test]
    fn renew_by_other_holder_denied() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", TTL).expect("a acquires");
        let err = reg
            .renew("pane-1", "agent-b")
            .expect_err("b must not renew a's lease");
        assert!(
            matches!(&err, LeaseError::Held { holder } if holder == "agent-a"),
            "{err:?}"
        );
    }

    #[test]
    fn renew_without_live_lease_not_held() {
        let mut reg = LeaseRegistry::new(TTL);
        // 无租约 → NotHeld。
        assert!(matches!(
            reg.renew("pane-1", "agent-a"),
            Err(LeaseError::NotHeld { .. })
        ));
        // 已过期（未 sweep）→ NotHeld（诚实：无活跃租约可续）。
        reg.acquire("pane-1", "agent-a", Duration::from_millis(40))
            .expect("a acquires");
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(
            reg.renew("pane-1", "agent-a"),
            Err(LeaseError::NotHeld { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // release：移除 / 无租约 NotHeld
    // -----------------------------------------------------------------------

    #[test]
    fn release_removes_lease_then_not_held() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", TTL).expect("a acquires");
        reg.release("pane-1").expect("release held lease");
        assert_eq!(reg.holder("pane-1"), None);
        assert!(matches!(
            reg.release("pane-1"),
            Err(LeaseError::NotHeld { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // force_take：用户强占立即生效
    // -----------------------------------------------------------------------

    #[test]
    fn force_take_immediately_replaces_holder() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-1", "agent-a", TTL).expect("a acquires");
        // 用户强占：立即生效（无等待、无错误——签名无 Result）。
        reg.force_take("pane-1", "user");
        assert_eq!(reg.holder("pane-1"), Some("user"));
        // 原持有者此后再获取 → Held{user}。
        let err = reg
            .acquire("pane-1", "agent-a", TTL)
            .expect_err("a must be denied after force-take");
        assert!(
            matches!(&err, LeaseError::Held { holder } if holder == "user"),
            "{err:?}"
        );
    }

    #[test]
    fn force_take_on_free_pane_blocks_agents() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.force_take("pane-1", "user");
        assert_eq!(reg.holder("pane-1"), Some("user"));
        assert!(matches!(
            reg.acquire("pane-1", "agent-a", TTL),
            Err(LeaseError::Held { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // sweep_expired：过期释放 + 返回被扫 pane（事件经 tracing）
    // -----------------------------------------------------------------------

    #[test]
    fn sweep_expired_returns_only_expired_panels() {
        let mut reg = LeaseRegistry::new(TTL);
        reg.acquire("pane-gone", "agent-a", Duration::from_millis(40))
            .expect("a acquires short");
        reg.acquire("pane-stays", "agent-b", TTL)
            .expect("b acquires long");
        std::thread::sleep(Duration::from_millis(100));
        let swept = reg.sweep_expired();
        assert_eq!(swept, vec!["pane-gone".to_owned()], "only the expired pane");
        assert_eq!(reg.holder("pane-gone"), None);
        assert_eq!(reg.holder("pane-stays"), Some("agent-b"));
        // 再 sweep：无过期 → 空。
        assert!(reg.sweep_expired().is_empty());
    }

    // -----------------------------------------------------------------------
    // 双 agent 同 pane 串行（注册表层面：持有 → 拒绝 → 释放 → 获取）
    // -----------------------------------------------------------------------

    #[test]
    fn dual_agent_same_pane_serialized_at_registry() {
        let mut reg = LeaseRegistry::new(TTL);
        // agent-a 持有 pane-1。
        reg.acquire("pane-1", "agent-a", TTL).expect("a acquires");
        // agent-b 被拒（Held{a}）。
        assert!(matches!(
            reg.acquire("pane-1", "agent-b", TTL),
            Err(LeaseError::Held { holder }) if holder == "agent-a"
        ));
        // agent-a 释放 → agent-b 获取（串行移交）。
        reg.release("pane-1").expect("a releases");
        reg.acquire("pane-1", "agent-b", TTL)
            .expect("b acquires after release");
        assert_eq!(reg.holder("pane-1"), Some("agent-b"));
    }

    // -----------------------------------------------------------------------
    // LeaseGateAdapter：protocol::bridge::LeaseGate 实现（ensure = acquire
    // 组合语义；force_take 直通）——bridge 注入检查的接线面。
    // -----------------------------------------------------------------------

    #[test]
    fn adapter_ensure_acquires_renews_and_denies() {
        use protocol::bridge::LeaseGate;
        let adapter = LeaseGateAdapter::new(TTL);
        // 空闲 → acquire（Ok）。
        adapter
            .ensure("pane-1", "agent-a")
            .expect("ensure on free pane acquires");
        // 同持有者 → 续租（Ok）。
        adapter
            .ensure("pane-1", "agent-a")
            .expect("holder renews via ensure");
        // 他人 → Held（拒绝）。
        let err = adapter
            .ensure("pane-1", "agent-b")
            .expect_err("other holder denied");
        assert!(
            matches!(&err, protocol::bridge::LeaseError::Held { holder } if holder == "agent-a"),
            "{err:?}"
        );
        // force_take → 持有者变更。
        LeaseGate::force_take(&adapter, "pane-1", "user");
        assert_eq!(adapter.holder("pane-1"), Some("user".to_owned()));
    }

    #[test]
    fn adapter_sweep_expired_drains_registry() {
        let adapter = LeaseGateAdapter::new(TTL);
        adapter.ensure("pane-1", "agent-a").expect("ensure");
        // 经 with_registry 注入短 ttl 租约（sweep 路径；避免构造过期 Instant
        // 的时钟边界——真实短 ttl + sleep）。
        adapter.with_registry(|reg| {
            reg.acquire("pane-expired", "agent-x", Duration::from_millis(20))
                .expect("acquire short-ttl lease");
        });
        std::thread::sleep(Duration::from_millis(100));
        let swept = adapter.sweep_expired();
        assert!(swept.contains(&"pane-expired".to_owned()), "{swept:?}");
        assert_eq!(adapter.holder("pane-expired"), None);
        // 未过期租约不受 sweep 影响。
        assert_eq!(adapter.holder("pane-1"), Some("agent-a".to_owned()));
    }
}
