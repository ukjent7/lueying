//! 后台整理服务(规格 4.9 / 4.11)。
//!
//! 服务只持有整理器、双槽存储与最新不可变快照槽;所有热路径入口都是
//! 非阻塞入队,真正的整理由 [`MemoryService::step_consolidation`] 在空闲时
//! 按事件预算推进。所有计数都是数字,不产生任何文本诊断。
//!
//! 撤回控制通路异常时执行 fail-safe:推进失效代次、关闭 `expose`;
//! 墓碑损坏导致存储无法可信恢复时同时关闭写盘,避免覆盖证据。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use lueying_core::{CommitIntent, Engine, LearningAction, LearningDelta};
use lueying_memory::consolidate::{
    Consolidator, ControlCommand, ControlOutcome, EnqueueOutcome, IndexSnapshot,
    MAX_FACTS_PER_EVENT, MemoryFact, STEP_EVENT_BUDGET, StableEvent, StepReport, Tombstones,
};
use lueying_memory::event::{CommitId, MemoryRevision, MemoryScope};
use lueying_memory::index::MemoryIndex;

use crate::asset_manifest::MemoryAvailability;
use crate::commit_coordinator::ConfirmationGrade;
use crate::memory_store::{
    DegradedReason, LoadReport, MemoryStore, RecoveryReason, SaveReport, Slot, StoreError,
};

/// 长期记忆运行期的显式四态生命周期。
///
/// 之前「没有存储」既可能是用户关闭,也可能是纯内存会话态,还可能是目录
/// 创建失败后的静默降级;三者对暴露/学习/写盘的承诺完全不同。这个枚举把它们
/// 分开,并由下面三个判定函数统一执行:
///
/// * [`Self::Disabled`]:功能关闭。不暴露、不学习、不写盘。
/// * [`Self::Volatile`]:**显式配置**的纯内存会话态。会话内可学习、可暴露,
///   但从不写盘,重启不恢复;不会因为目录缺失而自动落入此态。
/// * [`Self::Ready`]:受保护存储已就绪。可学、可暴露、可持久化。
/// * [`Self::Quarantined`]:加载损坏、墓碑不可证、运行期保护或落盘失败锁存。
///   立即禁暴露、禁写盘,拒绝从旧代恢复,绝不静默降级成明文或伪装可用。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MemoryRuntimeState {
    /// 功能关闭:不暴露、不学习、不写盘。
    Disabled,
    /// 显式配置的纯内存会话态:不写盘、重启不恢复。
    #[default]
    Volatile,
    /// 受保护存储就绪:可读、可学习、可持久化。
    Ready,
    /// 加载损坏或运行期失败锁存:禁暴露、禁写盘。
    Quarantined,
}

impl MemoryRuntimeState {
    /// 是否允许把个人记忆暴露给候选排序。
    pub const fn exposes(self) -> bool {
        matches!(self, Self::Volatile | Self::Ready)
    }

    /// 是否接受新的学习事件(会话内学习也算)。
    pub const fn accepts_learning(self) -> bool {
        matches!(self, Self::Volatile | Self::Ready)
    }

    /// 是否允许写盘。只有受保护存储就绪时才为真。
    pub const fn persists(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// 是否已被 fail-closed 隔离。
    pub const fn is_quarantined(self) -> bool {
        matches!(self, Self::Quarantined)
    }

    /// 诊断用固定文本;不含任何个人正文。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Volatile => "volatile",
            Self::Ready => "ready",
            Self::Quarantined => "quarantined",
        }
    }
}

/// 一次确认事件的入队结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfirmationOutcome {
    /// 已进入整理队列(强证据或已达到跨会话门槛)。
    Promoted,
    /// 弱证据单次限幅:只记账,不学习、不暴露、不落盘。
    Deferred,
    /// 同一提交的重复确认被幂等拒绝。
    Duplicate,
    /// 提交已被撤回:拒绝复活。
    Revoked,
    /// 敏感内容:禁止学习、禁止落盘。
    Sensitive,
    /// 服务未开放学习(关闭或隔离)。
    Closed,
    /// 整理队列过载。
    Overload,
    /// 结构非法。
    Invalid,
}

/// 服务累计计数。零文本,只保留聚合数字。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemoryServiceStats {
    pub stable_enqueued: u64,
    pub stable_dropped_overload: u64,
    pub sensitive_dropped: u64,
    pub duplicate_dropped: u64,
    pub invalid_dropped: u64,
    pub closed_rejections: u64,
    pub revocations: u64,
    pub word_deletions: u64,
    pub scope_deletions: u64,
    pub clears: u64,
    pub controls_applied: u64,
    pub events_consolidated: u64,
    pub steps: u64,
    pub saves: u64,
    pub save_failures: u64,
    pub load_degraded: u64,
    /// 受保护密钥/认证加密不可用的次数;非零即禁持久化。
    pub protection_failures: u64,
    pub control_failures: u64,
    pub invalidations: u64,
    /// 被隔离锁存的次数。
    pub quarantine_transitions: u64,
    /// 删除/撤销请求数(与 `revocations` 等独立:这里是持久化屏障口径)。
    pub deletion_requests: u64,
    /// 删除/撤销已经跟随一次成功落盘得到持久确认的次数。
    pub deletion_acks: u64,
    /// 删除/撤销落盘失败的次数;非零即处于待完成状态。
    pub deletion_failures: u64,
    /// `flush()` 失败次数(含保护/IO/隔离)。
    pub flush_failures: u64,
    /// 弱证据(默认首选/自动落定)被单次限幅、暂不学习的次数。
    pub weak_evidence_deferred: u64,
    /// 弱证据达到跨会话门槛后升权的次数。
    pub weak_evidence_promoted: u64,
    /// 重复确认被幂等拒绝的次数。
    pub duplicate_confirmations: u64,
    /// 已撤回提交的迟到确认被拒绝的次数。
    pub revoked_confirmations: u64,
    /// 敏感确认被拒绝的次数。
    pub sensitive_confirmations: u64,
    /// 默认自动首选被拒绝自强的次数(单会话单次)。
    pub default_top1_suppressed: u64,
}

/// 控制命令的服务层结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceControl {
    Queued,
    AppliedInline,
    /// 控制通路不可用:已强制推进失效代次并关闭 expose。
    FailedSafe,
}

impl ServiceControl {
    const fn from_outcome(outcome: ControlOutcome) -> Self {
        match outcome {
            ControlOutcome::Queued => Self::Queued,
            ControlOutcome::AppliedInline => Self::AppliedInline,
        }
    }
}

/// 一次整理步进的服务层结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServiceStep {
    pub consolidation: StepReport,
    pub saved: bool,
}

/// 加载摘要(不含完整状态,避免重复占用内存)。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoadSummary {
    pub slot: Option<Slot>,
    pub revision: MemoryRevision,
    pub recovery: Option<RecoveryReason>,
    pub degraded: Option<DegradedReason>,
    pub tombstones_loaded: bool,
    /// 本次加载是否因保护层不可用而进入禁持久化降级态。
    pub protection_failed: bool,
    /// 加载结束后的显式运行时状态。
    pub runtime: MemoryRuntimeState,
}

/// 后台确定性整理服务。
#[derive(Debug)]
pub struct MemoryService {
    consolidator: Consolidator,
    store: Option<MemoryStore>,
    latest: Arc<IndexSnapshot>,
    /// 最新全局只读索引槽:热路径只取一次 `Arc`,不重复查询管理器。
    latest_global: Arc<MemoryIndex>,
    stats: MemoryServiceStats,
    revocation_generation: u64,
    /// 显式生命周期的唯一真相。所有 expose/学习/写盘门禁都从它派生。
    runtime: MemoryRuntimeState,
    /// 保护层已被证明不可用:禁持久化并暴露清晰诊断状态。
    protection_failed: bool,
    control_available: bool,
    /// 内存中已有尚未随一次成功落盘确认的变化。
    needs_save: bool,
    /// 删除/撤销屏障:每次删除请求推进一次;只有成功落盘后才能确认。
    deletion_epoch: u64,
    /// 已得到持久确认的删除代。
    deletion_ack: u64,
    /// 有删除/撤销已经生效但没有得到持久 ACK:对外报告待完成。
    pending_deletion: bool,
    /// 确认证据账本:区分强弱证据、幂等去重与撤回墓碑。
    ledger: ConfirmationLedger,
    last_load: Option<LoadSummary>,
    last_save: Option<SaveReport>,
}

impl Default for MemoryService {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryService {
    /// 显式纯内存会话态(不写盘)。
    ///
    /// 它只用于测试替身或调用方**明确**选择的非持久化运行;生产启动路径
    /// 目录创建失败时必须用 [`Self::disabled`],不能静默落回这里。
    pub fn new() -> Self {
        Self::volatile()
    }

    /// 显式构造纯内存会话态。
    pub fn volatile() -> Self {
        let consolidator = Consolidator::new();
        let latest = consolidator.snapshot();
        let latest_global = latest.global_arc();
        Self {
            consolidator,
            store: None,
            latest,
            latest_global,
            stats: MemoryServiceStats::default(),
            revocation_generation: 0,
            runtime: MemoryRuntimeState::Volatile,
            protection_failed: false,
            control_available: true,
            needs_save: false,
            deletion_epoch: 0,
            deletion_ack: 0,
            pending_deletion: false,
            ledger: ConfirmationLedger::new(),
            last_load: None,
            last_save: None,
        }
    }

    /// 功能关闭:不暴露、不学习、不写盘。
    ///
    /// 启动时本地数据目录缺失/不可创建、用户显式关闭记忆、或调用方无法
    /// 证明存储安全时使用。与 [`Self::volatile`] 的区别是这里**连内存
    /// 学习也不接受**。
    pub fn disabled() -> Self {
        let mut service = Self::volatile();
        service.runtime = MemoryRuntimeState::Disabled;
        service.revocation_generation = 1;
        service
    }

    /// 带双槽存储的服务:受保护存储就绪。
    pub fn with_store(store: MemoryStore) -> Self {
        let mut service = Self::volatile();
        service.store = Some(store);
        service.runtime = MemoryRuntimeState::Ready;
        service
    }

    /// 从磁盘加载并恢复。墓碑先于普通事件生效由
    /// [`Consolidator::restore`] 保证。
    ///
    /// 任何不可信恢复都直接锁存为 [`MemoryRuntimeState::Quarantined`]:
    /// 禁暴露、禁写盘、拒绝从旧代恢复。尤其是「有快照但没有可认证墓碑」
    /// 这种无法证明删除边界的情况——它不能被当成空库。
    pub fn load(store: MemoryStore) -> Self {
        let report: LoadReport = store.load();
        let mut service = Self::volatile();
        service.store = Some(store);
        service.runtime = MemoryRuntimeState::Ready;
        service.stats.load_degraded = u64::from(report.degraded.is_some());
        let mut degraded = report.degraded;
        if degraded.is_none() && report.slot.is_some() && !report.tombstones_loaded {
            // 快照存在、墓碑缺失:旧实现会当「空墓碑」继续,已删事实可能
            // 从旧代复活。没有可认证删除边界时只能隔离。
            degraded = Some(DegradedReason::TombstonesCorrupt);
            service.stats.load_degraded = 1;
        }
        if let Some(reason) = degraded {
            service.quarantine();
            if matches!(reason, DegradedReason::ProtectionUnavailable) {
                service.protection_failed = true;
                service.stats.protection_failures = 1;
            }
        }
        service.consolidator = Consolidator::restore(report.state);
        service.latest = service.consolidator.snapshot();
        service.latest_global = service.latest.global_arc();
        service.last_load = Some(LoadSummary {
            slot: report.slot,
            revision: report.revision,
            recovery: report.recovery,
            degraded,
            tombstones_loaded: report.tombstones_loaded,
            protection_failed: service.protection_failed,
            runtime: service.runtime,
        });
        service
    }

    /// 非阻塞热路径入队。存储不可信时拒绝并计入关闭计数。
    pub fn enqueue_stable(&mut self, event: StableEvent) -> EnqueueOutcome {
        if !self.runtime.accepts_learning() {
            self.stats.closed_rejections = self.stats.closed_rejections.saturating_add(1);
            return EnqueueOutcome::Invalid;
        }
        let outcome = self.consolidator.enqueue_stable(event);
        match outcome {
            EnqueueOutcome::Queued => {
                self.stats.stable_enqueued = self.stats.stable_enqueued.saturating_add(1);
                self.needs_save = true;
            }
            EnqueueOutcome::Overload => {
                self.stats.stable_dropped_overload =
                    self.stats.stable_dropped_overload.saturating_add(1)
            }
            EnqueueOutcome::Sensitive => {
                self.stats.sensitive_dropped = self.stats.sensitive_dropped.saturating_add(1)
            }
            EnqueueOutcome::Duplicate => {
                self.stats.duplicate_dropped = self.stats.duplicate_dropped.saturating_add(1)
            }
            EnqueueOutcome::Invalid => {
                self.stats.invalid_dropped = self.stats.invalid_dropped.saturating_add(1)
            }
        }
        outcome
    }

    /// 入队一次**已经由宿主写回证明确认**的提交。
    ///
    /// 这是长期记忆唯一的确认入口:证据级别决定它能否立即晋升。
    /// * 主动点选/回车确认:强证据,立即入队;
    /// * 默认自动首选:单次绝不学习;同一事实跨会话重复确认后才升权;
    /// * 敏感内容、已撤回提交、重复提交:一律拒绝。
    ///
    /// 敏感闸门在最前面:敏感内容不记账、不学习、不落盘。
    pub fn enqueue_confirmed(
        &mut self,
        event: StableEvent,
        grade: ConfirmationGrade,
    ) -> ConfirmationOutcome {
        if !self.runtime.accepts_learning() {
            self.stats.closed_rejections = self.stats.closed_rejections.saturating_add(1);
            return ConfirmationOutcome::Closed;
        }
        if !event.is_valid() {
            self.stats.invalid_dropped = self.stats.invalid_dropped.saturating_add(1);
            return ConfirmationOutcome::Invalid;
        }
        if event.is_sensitive() {
            self.stats.sensitive_confirmations =
                self.stats.sensitive_confirmations.saturating_add(1);
            return ConfirmationOutcome::Sensitive;
        }
        let commit = event.commit;
        if !self.ledger.observe(commit) {
            self.stats.duplicate_confirmations =
                self.stats.duplicate_confirmations.saturating_add(1);
            return ConfirmationOutcome::Duplicate;
        }
        if self.ledger.is_revoked(commit) {
            self.stats.revoked_confirmations = self.stats.revoked_confirmations.saturating_add(1);
            return ConfirmationOutcome::Revoked;
        }
        if grade.is_strong() {
            return self.promote_confirmed(event);
        }
        // 弱证据:逐事实累计,单次限幅,跨会话才升权。
        let promoted = self.ledger.remember_weak(&event, grade);
        if promoted.is_empty() {
            if grade == ConfirmationGrade::DefaultTop1 {
                self.stats.default_top1_suppressed =
                    self.stats.default_top1_suppressed.saturating_add(1);
            }
            self.stats.weak_evidence_deferred =
                self.stats.weak_evidence_deferred.saturating_add(1);
            return ConfirmationOutcome::Deferred;
        }
        self.stats.weak_evidence_promoted = self.stats.weak_evidence_promoted.saturating_add(1);
        let promoted_event = StableEvent::new(
            event.commit,
            event.session,
            event.scope,
            event.at,
            promoted,
        )
        .with_continuity(event.continuity_proven);
        match self.promote_confirmed(promoted_event) {
            ConfirmationOutcome::Promoted => ConfirmationOutcome::Promoted,
            other => other,
        }
    }

    fn promote_confirmed(&mut self, event: StableEvent) -> ConfirmationOutcome {
        match self.enqueue_stable(event) {
            EnqueueOutcome::Queued => ConfirmationOutcome::Promoted,
            EnqueueOutcome::Overload => ConfirmationOutcome::Overload,
            EnqueueOutcome::Sensitive => ConfirmationOutcome::Sensitive,
            EnqueueOutcome::Duplicate => ConfirmationOutcome::Duplicate,
            EnqueueOutcome::Invalid => ConfirmationOutcome::Invalid,
        }
    }

    /// 按提交精确撤回。
    pub fn enqueue_revoke(&mut self, commit: CommitId) -> ServiceControl {
        self.stats.revocations = self.stats.revocations.saturating_add(1);
        self.ledger.mark_revoked(commit);
        self.submit_control(ControlCommand::Revoke { commit })
    }

    /// 批量撤回(隐私切换等)。只做一次可见性推进与一次落盘标记,
    /// 避免逐条重建快照。
    pub fn enqueue_revoke_many(&mut self, commits: &[CommitId]) -> ServiceControl {
        if commits.is_empty() {
            return ServiceControl::Queued;
        }
        if !self.control_available {
            self.stats.control_failures = self.stats.control_failures.saturating_add(1);
            self.quarantine();
            return ServiceControl::FailedSafe;
        }
        let was_closed = !self.runtime.accepts_learning();
        let mut inline = false;
        for commit in commits {
            self.stats.revocations = self.stats.revocations.saturating_add(1);
            self.ledger.mark_revoked(*commit);
            if matches!(
                self.consolidator
                    .enqueue_control(ControlCommand::Revoke { commit: *commit }),
                ControlOutcome::AppliedInline
            ) {
                inline = true;
            }
        }
        self.apply_controls_now();
        if was_closed {
            self.stats.control_failures = self.stats.control_failures.saturating_add(1);
            self.quarantine();
            return ServiceControl::FailedSafe;
        }
        if inline {
            ServiceControl::AppliedInline
        } else {
            ServiceControl::Queued
        }
    }

    /// 按词条删除(只影响指定作用域)。
    pub fn delete_word(&mut self, scope: MemoryScope, word: impl Into<String>) -> ServiceControl {
        let word = word.into();
        self.stats.word_deletions = self.stats.word_deletions.saturating_add(1);
        self.ledger.forget_word(scope, &word);
        self.submit_control(ControlCommand::DeleteWord { scope, word })
    }

    /// 按作用域删除。
    pub fn delete_scope(&mut self, scope: MemoryScope) -> ServiceControl {
        self.stats.scope_deletions = self.stats.scope_deletions.saturating_add(1);
        self.ledger.forget_scope(scope);
        self.submit_control(ControlCommand::DeleteScope { scope })
    }

    /// 清空全部个人记忆。
    pub fn clear_all(&mut self) -> ServiceControl {
        self.stats.clears = self.stats.clears.saturating_add(1);
        self.ledger.forget_all();
        self.submit_control(ControlCommand::ClearAll)
    }

    /// 空闲步进整理;有变化时自动落盘。
    ///
    /// 控制通路总在普通事件之前执行,`max_events` 只限制普通事件数量。
    /// 落盘永远是异步的:这里不阻塞任何按键线程,失败即锁存隔离。
    pub fn step_consolidation(&mut self, max_events: usize) -> ServiceStep {
        let consolidation = self.consolidator.step(max_events);
        self.stats.steps = self.stats.steps.saturating_add(1);
        self.stats.controls_applied = self
            .stats
            .controls_applied
            .saturating_add(u64::from(consolidation.controls_applied));
        self.stats.events_consolidated = self
            .stats
            .events_consolidated
            .saturating_add(u64::from(consolidation.events_applied));
        self.latest = self.consolidator.snapshot();
        self.latest_global = self.latest.global_arc();
        if consolidation.changed {
            self.needs_save = true;
        }

        let mut saved = false;
        if self.needs_save && self.runtime.persists() {
            // `store` 在 Ready 态必定存在;防御性地走 let-else。
            if let Some(store) = self.store.as_mut() {
                let state = self.consolidator.export_state();
                match store.save(&state) {
                    Ok(report) => {
                        self.stats.saves = self.stats.saves.saturating_add(1);
                        self.last_save = Some(report);
                        self.needs_save = false;
                        self.confirm_deletions();
                        saved = true;
                    }
                    Err(error) => self.note_save_failure(error),
                }
            }
        }
        ServiceStep {
            consolidation,
            saved,
        }
    }

    /// 强制把当前状态写入非当前槽。
    ///
    /// 返回真实错误(调用方不得忽略);无论成败,服务内部都会同步锁存
    /// 状态:失败即隔离、删除屏障保持待完成,绝不用旧代或空状态覆盖。
    pub fn flush(&mut self) -> Result<SaveReport, StoreError> {
        if !self.runtime.accepts_learning() {
            return Err(StoreError::Disabled);
        }
        if !self.runtime.persists() {
            return Err(StoreError::NoStore);
        }
        let Some(store) = self.store.as_mut() else {
            return Err(StoreError::NoStore);
        };
        let state = self.consolidator.export_state();
        match store.save(&state) {
            Ok(report) => {
                self.stats.saves = self.stats.saves.saturating_add(1);
                self.last_save = Some(report);
                self.needs_save = false;
                self.confirm_deletions();
                Ok(report)
            }
            Err(error) => {
                self.note_save_failure(error);
                Err(error)
            }
        }
    }

    /// 最新不可变快照集合。
    pub fn snapshots(&self) -> Arc<IndexSnapshot> {
        Arc::clone(&self.latest)
    }

    /// 把最新快照安装进引擎。
    ///
    /// 服务 fail-safe 关闭 `expose` 时清空引擎快照,而不是保留旧索引;
    /// 这样即使调用方漏检服务状态,候选也不会继续受益。返回实际安装的
    /// 快照修订号(清空时仍返回服务当前修订号,便于调用方比较)。
    pub fn apply_snapshot_to_engine(
        &self,
        engine: &mut Engine,
        scope: MemoryScope,
    ) -> MemoryRevision {
        apply_published_snapshot(engine, &self.latest, self.exposed(), scope)
    }

    /// 个人长期记忆的可用性;与公共资产降级无关。
    pub const fn availability(&self) -> MemoryAvailability {
        if self.runtime.exposes() {
            MemoryAvailability::Available
        } else {
            MemoryAvailability::Unavailable
        }
    }

    /// 显式运行时状态。
    pub const fn runtime_state(&self) -> MemoryRuntimeState {
        self.runtime
    }

    /// fail-safe:推进撤回代次并锁存隔离。
    ///
    /// 只在控制通路或持久化已被证明不可信时调用;正常撤回走
    /// [`Self::enqueue_revoke`],不会关闭整个服务。
    pub fn fail_safe_invalidate(&mut self) {
        self.quarantine();
    }

    /// 最新全局只读索引槽。
    pub fn global_snapshot(&self) -> Arc<MemoryIndex> {
        Arc::clone(&self.latest_global)
    }

    /// 当前修订号。
    pub fn memory_revision(&self) -> MemoryRevision {
        self.latest.revision()
    }

    /// 撤回/失效代次。任何删除/撤销与隔离都会推进它,
    /// 在途帧据此失效。
    pub const fn revocation_generation(&self) -> u64 {
        self.revocation_generation
    }

    /// 个人记忆是否允许暴露。关闭/隔离后为 `false`。
    pub const fn exposed(&self) -> bool {
        self.runtime.exposes()
    }

    /// 个人记忆是否允许暴露;与 [`Self::exposed`] 同义,供接入层使用。
    pub const fn expose_enabled(&self) -> bool {
        self.runtime.exposes()
    }

    /// 服务是否仍接受学习/暴露(会话内纯内存态也算)。
    ///
    /// 它不再等价于「可写盘」:持久化必须看 [`Self::persists`]。
    /// 关闭与隔离都会让它为 `false`。
    pub const fn storage_enabled(&self) -> bool {
        self.runtime.accepts_learning()
    }

    /// 是否允许把状态写到受保护存储。
    pub const fn persists(&self) -> bool {
        self.runtime.persists()
    }

    /// 是否有删除/撤销已经生效但尚未得到持久 ACK。
    pub const fn pending_deletion(&self) -> bool {
        self.pending_deletion
    }

    /// 最近一次得到持久确认的删除代。
    pub const fn deletion_ack(&self) -> u64 {
        self.deletion_ack
    }

    /// 删除屏障是否已完全确认(没有待完成删除)。
    pub const fn deletion_barrier_ok(&self) -> bool {
        !self.pending_deletion && self.deletion_ack >= self.deletion_epoch
    }

    /// 保护层是否已被证明不可用(密钥缺失/损坏/认证失败)。
    ///
    /// 为 `true` 时 [`Self::persists`] 必为 `false`,
    /// 且服务不会把任何空状态写回旧库。
    pub const fn protection_failed(&self) -> bool {
        self.protection_failed
    }

    /// 稳定 Inbox 当前深度(只读聚合值,不含事件内容)。
    pub fn inbox_depth(&self) -> usize {
        self.consolidator.queued_stable()
    }

    /// 已生效事件数(只读聚合值,不含事件内容)。
    pub fn event_count(&self) -> usize {
        self.consolidator.event_count()
    }

    /// 聚合统计。
    pub const fn stats(&self) -> MemoryServiceStats {
        self.stats
    }

    /// 加载摘要。
    pub const fn last_load(&self) -> Option<LoadSummary> {
        self.last_load
    }

    /// 最近一次成功保存。
    pub const fn last_save(&self) -> Option<SaveReport> {
        self.last_save
    }

    /// 某提交是否已在墓碑中。
    pub fn is_revoked(&self, commit: CommitId) -> bool {
        self.consolidator.tombstones().revokes(commit)
    }

    /// 只读墓碑表。
    pub const fn tombstones(&self) -> &Tombstones {
        self.consolidator.tombstones()
    }

    /// 故障注入:关闭/恢复控制通路,验证 fail-safe 统计与代次推进。
    ///
    /// 生产路径始终为可用;该方法只用于故障演练与单元测试。
    pub fn set_control_path_available(&mut self, available: bool) {
        self.control_available = available;
    }

    fn submit_control(&mut self, command: ControlCommand) -> ServiceControl {
        if !self.control_available {
            self.stats.control_failures = self.stats.control_failures.saturating_add(1);
            self.quarantine();
            return ServiceControl::FailedSafe;
        }
        // 即使服务已经关闭/隔离,删除与撤回也必须在内存里立即生效:可见性
        // 先撤回,再谈持久化。关闭态下只差一个持久 ACK,绝不能假装成功。
        let was_closed = !self.runtime.accepts_learning();
        let outcome = self.consolidator.enqueue_control(command);
        self.apply_controls_now();
        if was_closed {
            self.stats.control_failures = self.stats.control_failures.saturating_add(1);
            self.quarantine();
            return ServiceControl::FailedSafe;
        }
        ServiceControl::from_outcome(outcome)
    }

    /// 立即执行已入队的控制命令并发布新快照。
    ///
    /// 删除/撤销必须先让当前索引失效、推进撤销代,然后再谈持久化;这
    /// 里只重建内存索引(用户主动动作),绝不碰磁盘,更不在按键线程等待。
    fn apply_controls_now(&mut self) {
        let step = self.consolidator.step(0);
        self.stats.controls_applied = self
            .stats
            .controls_applied
            .saturating_add(u64::from(step.controls_applied));
        self.stats.events_consolidated = self
            .stats
            .events_consolidated
            .saturating_add(u64::from(step.events_applied));
        self.latest = self.consolidator.snapshot();
        self.latest_global = self.latest.global_arc();
        self.revocation_generation = self.revocation_generation.saturating_add(1);
        self.deletion_epoch = self.deletion_epoch.saturating_add(1);
        self.stats.deletion_requests = self.stats.deletion_requests.saturating_add(1);
        self.pending_deletion = true;
        self.needs_save = true;
    }

    /// 一次成功落盘后确认删除屏障。
    fn confirm_deletions(&mut self) {
        if self.pending_deletion {
            self.pending_deletion = false;
            self.deletion_ack = self.deletion_epoch;
            self.stats.deletion_acks = self.stats.deletion_acks.saturating_add(1);
        }
    }

    /// fail-closed 锁存:立即禁暴露、禁写盘,保留证据并拒绝从旧代恢复。
    fn quarantine(&mut self) {
        if self.runtime != MemoryRuntimeState::Quarantined {
            self.runtime = MemoryRuntimeState::Quarantined;
            self.stats.quarantine_transitions =
                self.stats.quarantine_transitions.saturating_add(1);
        }
        self.needs_save = false;
        // 已经生效的删除在没有持久 ACK 前始终是待完成状态。
        self.pending_deletion = true;
        self.revocation_generation = self.revocation_generation.saturating_add(1);
        self.stats.invalidations = self.stats.invalidations.saturating_add(1);
    }

    /// 统一登记落盘失败。任何失败都必须立即 fail-closed:禁持久化、
    /// 关闭暴露,并保留 `pending_deletion`;绝不继续用空/旧状态重试覆盖。
    fn note_save_failure(&mut self, error: StoreError) {
        self.stats.save_failures = self.stats.save_failures.saturating_add(1);
        if self.pending_deletion {
            self.stats.deletion_failures = self.stats.deletion_failures.saturating_add(1);
        }
        if error.is_protection() {
            self.protection_failed = true;
            self.stats.protection_failures = self.stats.protection_failures.saturating_add(1);
        }
        self.quarantine();
    }
}

/// 单条弱证据的累计。
#[derive(Clone, Debug, Default)]
struct WeakEvidence {
    confirmations: u32,
    sessions: BTreeSet<u64>,
    promoted: bool,
}

/// 确认证据账本。
///
/// 它只存身份与聚合计数,不存正文;所有集合都有硬上界。
#[derive(Debug)]
struct ConfirmationLedger {
    /// 已见提交身份:同一确认重试不得重复计数。
    seen: BTreeSet<CommitId>,
    seen_order: VecDeque<CommitId>,
    /// 已撤回提交墓碑:迟到的确认绝不得复活。
    revoked: BTreeSet<CommitId>,
    revoked_order: VecDeque<CommitId>,
    /// 弱证据累计(按作用域+事实身份)。
    weak: BTreeMap<(MemoryScope, MemoryFact), WeakEvidence>,
    weak_order: VecDeque<(MemoryScope, MemoryFact)>,
}

/// 已见提交身份上限。
const MAX_LEDGER_COMMITS: usize = 4096;
/// 撤回墓碑上限。
const MAX_LEDGER_REVOKED: usize = 4096;
/// 弱证据条目上限。
const MAX_WEAK_EVIDENCE: usize = 4096;
/// 单条弱证据保留的会话数上限。升权门槛只需要 2 个会话,保留 8 个足够
/// 证明跨会话重复,同时防止恶意会话号把集合撑大。
const MAX_WEAK_SESSIONS: usize = 8;

/// 事实是否提到某个词面。用于删除时精确丢弃弱证据。
fn fact_mentions(fact: &MemoryFact, word: &str) -> bool {
    match fact {
        MemoryFact::Word { word: w, .. }
        | MemoryFact::Raw { word: w, .. }
        | MemoryFact::English { word: w }
        | MemoryFact::Correction { word: w, .. } => w == word,
        MemoryFact::Sentence { text, .. }
        | MemoryFact::Constructed { text }
        | MemoryFact::Mixed { text } => text == word,
        MemoryFact::Transition { previous, next } => previous == word || next == word,
    }
}

impl ConfirmationLedger {
    fn new() -> Self {
        Self {
            seen: BTreeSet::new(),
            seen_order: VecDeque::new(),
            revoked: BTreeSet::new(),
            revoked_order: VecDeque::new(),
            weak: BTreeMap::new(),
            weak_order: VecDeque::new(),
        }
    }

    /// 首次见到该提交返回 `true`;重复确认返回 `false`。
    fn observe(&mut self, commit: CommitId) -> bool {
        if !self.seen.insert(commit) {
            return false;
        }
        self.seen_order.push_back(commit);
        while self.seen_order.len() > MAX_LEDGER_COMMITS {
            if let Some(oldest) = self.seen_order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }

    fn is_revoked(&self, commit: CommitId) -> bool {
        self.revoked.contains(&commit)
    }

    /// 记录一条已生效的撤回。未确认的弱证据一并作废:它们不能再被
    /// 后续默认首选“补票”升权。
    fn mark_revoked(&mut self, commit: CommitId) {
        if self.revoked.insert(commit) {
            self.revoked_order.push_back(commit);
        }
        while self.revoked_order.len() > MAX_LEDGER_REVOKED {
            if let Some(oldest) = self.revoked_order.pop_front() {
                self.revoked.remove(&oldest);
            }
        }
    }

    /// 删除某个词条后丢掉它的未升权弱证据(只丢被删词,不误伤同作用域)。
    fn forget_word(&mut self, scope: MemoryScope, word: &str) {
        self.weak
            .retain(|(key_scope, fact), _| !(*key_scope == scope && fact_mentions(fact, word)));
        self.weak_order
            .retain(|(key_scope, fact)| !(*key_scope == scope && fact_mentions(fact, word)));
    }

    /// 按作用域删除:该作用域下所有未升权弱证据一并作废。
    fn forget_scope(&mut self, scope: MemoryScope) {
        self.weak.retain(|(key_scope, _), _| *key_scope != scope);
        self.weak_order.retain(|(key_scope, _)| *key_scope != scope);
    }

    fn forget_all(&mut self) {
        self.weak.clear();
        self.weak_order.clear();
    }

    /// 记一次弱确认,返回已达到跨会话门槛、应该升权的事实。
    ///
    /// 每个事实只升权一次:跨会话重复确认只“解锁”一次，绝不能越学越重。
    fn remember_weak(&mut self, event: &StableEvent, grade: ConfirmationGrade) -> Vec<MemoryFact> {
        let mut promoted = Vec::new();
        for fact in &event.facts {
            let key = (event.scope, fact.clone());
            let fresh = !self.weak.contains_key(&key);
            let evidence = self.weak.entry(key.clone()).or_default();
            evidence.confirmations = evidence.confirmations.saturating_add(1).min(32);
            if evidence.sessions.len() < MAX_WEAK_SESSIONS {
                evidence.sessions.insert(event.session);
            }
            let reached = !evidence.promoted
                && evidence.confirmations >= grade.required_confirmations()
                && evidence.sessions.len() >= grade.required_sessions();
            if fresh {
                self.weak_order.push_back(key.clone());
            }
            if reached {
                if let Some(entry) = self.weak.get_mut(&key) {
                    entry.promoted = true;
                }
                promoted.push(fact.clone());
            }
        }
        while self.weak_order.len() > MAX_WEAK_EVIDENCE {
            if let Some(oldest) = self.weak_order.pop_front() {
                self.weak.remove(&oldest);
            }
        }
        promoted
    }
}

/// 便于调用方从领域事件构造整词事实。
pub fn word_fact(key: impl Into<String>, word: impl Into<String>) -> MemoryFact {
    MemoryFact::Word {
        key: key.into(),
        word: word.into(),
    }
}

/// 从一次已经真正确认写回的提交构造稳定事件。
///
/// 只读取 Core 产出的 [`CommitIntent`]:规范词面、学习键与学习增量都来自
/// 宿主确认后实际执行的那一份,不是 Server 侧对按键的猜测。敏感、空键、
/// 空词与非可信的增量在这里就被过滤;没有合法事实时返回 `None`。
///
/// `continuity_proven` 只能由调用方在**相邻两次写回都有宿主证明**时置真;
/// 单次 ACK 永远不足以证明连续词序。
pub fn stable_event_from_intent(
    intent: &CommitIntent,
    session: u64,
    scope: MemoryScope,
    at: u64,
    continuity_proven: bool,
) -> Option<StableEvent> {
    stable_event_from_learning(
        intent.commit_id,
        session,
        scope,
        at,
        &intent.canonical_text,
        intent.intent_proof.is_explicit(),
        &intent.learning_delta,
        continuity_proven,
    )
}

/// 从一次宿主已确认写回的提交构造稳定事件**与证据级别**。
///
/// 证据级别由 Core 留下的真实意图与候选选择决定,不在这里猜测。调用方
/// 必须先把事件交给 [`MemoryService::enqueue_confirmed`],让服务统一裁决
/// 强弱证据、跨会话门槛与去重。
pub fn confirmed_learning_from_intent(
    intent: &CommitIntent,
    session: u64,
    scope: MemoryScope,
    at: u64,
    continuity_proven: bool,
) -> Option<(StableEvent, ConfirmationGrade)> {
    let event = stable_event_from_intent(intent, session, scope, at, continuity_proven)?;
    Some((event, ConfirmationGrade::of(intent)))
}

/// 纯辅助函数:从提交身份、规范词面与学习增量构造 [`StableEvent`]。
///
/// 学习增量里的负反馈、近期选择与纠正证据不进入长期记忆;只有可验证的
/// 词、原串、整句/组合与英文事实会被保留。函数不读配置、不读隐私状态,
/// 调用方必须先确认提交已生效且当前会话允许学习。
#[allow(clippy::too_many_arguments)]
pub fn stable_event_from_learning(
    commit: CommitId,
    session: u64,
    scope: MemoryScope,
    at: u64,
    canonical_text: &str,
    explicit: bool,
    delta: &LearningDelta,
    continuity_proven: bool,
) -> Option<StableEvent> {
    if !commit.is_assigned() || !scope_accepts_long_term(scope) {
        return None;
    }
    let mut facts = BTreeSet::new();
    for (index, action) in delta.actions().iter().enumerate() {
        match action {
            LearningAction::Learn { key, word }
            | LearningAction::LearnFragment { key, word, .. } => {
                if delta.is_sentence_action(index) {
                    if explicit && canonical_text == word {
                        push_fact(
                            &mut facts,
                            MemoryFact::Sentence {
                                key: key.clone(),
                                text: word.clone(),
                            },
                        );
                    } else {
                        push_fact(&mut facts, MemoryFact::Constructed { text: word.clone() });
                    }
                } else {
                    push_fact(
                        &mut facts,
                        MemoryFact::Word {
                            key: key.clone(),
                            word: word.clone(),
                        },
                    );
                }
            }
            LearningAction::LearnRaw { typed, word, .. } => {
                if !delta.is_sentence_action(index) {
                    push_fact(
                        &mut facts,
                        MemoryFact::Raw {
                            typed: typed.clone(),
                            word: word.clone(),
                        },
                    );
                }
            }
            LearningAction::LearnEnglish { word } => {
                push_fact(&mut facts, MemoryFact::English { word: word.clone() });
            }
            LearningAction::LearnTransitions { previous, words } => {
                if !continuity_proven {
                    continue;
                }
                if let Some(previous) = previous {
                    for next in words {
                        push_fact(
                            &mut facts,
                            MemoryFact::Transition {
                                previous: previous.clone(),
                                next: next.clone(),
                            },
                        );
                    }
                } else {
                    for pair in words.windows(2) {
                        push_fact(
                            &mut facts,
                            MemoryFact::Transition {
                                previous: pair[0].clone(),
                                next: pair[1].clone(),
                            },
                        );
                    }
                }
            }
            LearningAction::LearnLiteral { .. }
            | LearningAction::Skip { .. }
            | LearningAction::Mispick { .. }
            | LearningAction::Correction { .. }
            | LearningAction::LearnGroups { .. }
            | LearningAction::RememberPick { .. } => {}
        }
    }
    let facts: Vec<MemoryFact> = facts.into_iter().take(MAX_FACTS_PER_EVENT).collect();
    if facts.is_empty() {
        return None;
    }
    Some(StableEvent::new(commit, session, scope, at, facts).with_continuity(continuity_proven))
}

fn push_fact(facts: &mut BTreeSet<MemoryFact>, fact: MemoryFact) {
    if fact.is_valid() && !fact.is_sensitive() {
        facts.insert(fact);
    }
}

/// 会话短期作用域不进入长期持久索引。
const fn scope_accepts_long_term(scope: MemoryScope) -> bool {
    !matches!(scope, MemoryScope::Session(_))
}

fn apply_published_snapshot(
    engine: &mut Engine,
    snapshot: &IndexSnapshot,
    expose: bool,
    scope: MemoryScope,
) -> MemoryRevision {
    let revision = snapshot.revision();
    if expose {
        let domain = scope.domain_id().and_then(|id| snapshot.domain_arc(id));
        engine.set_memory_snapshots(Some(snapshot.global_arc()), domain, revision);
    } else {
        engine.set_memory_snapshots(None, None, revision);
    }
    revision
}

/// 后台整理工作队列容量。热路径 `try_send` 永不阻塞。
pub const MEMORY_WORK_CAPACITY: usize = 256;
/// 没有新事件时的空闲整理间隔。
const MEMORY_IDLE_INTERVAL: Duration = Duration::from_millis(200);
/// 退出时等待后台落盘的上限;只在关机路径使用。
const MEMORY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// 热路径只入队、后台线程独占整理器的工作项。
///
/// 普通稳定事件携带确认证据级别;撤回可以单条也可以成批(隐私切换)。
enum MemoryWork {
    Confirmed {
        event: Box<StableEvent>,
        grade: ConfirmationGrade,
    },
    Revoke(CommitId),
    RevokeMany(Vec<CommitId>),
    Step {
        max_events: usize,
        ack: SyncSender<()>,
    },
    Stop(SyncSender<()>),
}

/// 所有会话只读共享的已发布记忆状态。
///
/// 热路径只取 `Arc` 与 `Copy` 标量;快照本身不可变,不会在按键线程里重建。
pub struct PublishedMemory {
    pub revision: MemoryRevision,
    pub expose: bool,
    pub availability: MemoryAvailability,
    /// 显式生命周期的只读快照。
    pub runtime: MemoryRuntimeState,
    /// 是否有删除/撤销尚未得到持久 ACK。
    pub pending_deletion: bool,
    /// 已确认的删除代。
    pub deletion_ack: u64,
    snapshot: Arc<IndexSnapshot>,
}

impl std::fmt::Debug for PublishedMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishedMemory")
            .field("revision", &self.revision)
            .field("expose", &self.expose)
            .field("availability", &self.availability)
            .field("runtime", &self.runtime)
            .field("pending_deletion", &self.pending_deletion)
            .field("deletion_ack", &self.deletion_ack)
            .finish_non_exhaustive()
    }
}

impl Clone for PublishedMemory {
    fn clone(&self) -> Self {
        Self {
            revision: self.revision,
            expose: self.expose,
            availability: self.availability,
            runtime: self.runtime,
            pending_deletion: self.pending_deletion,
            deletion_ack: self.deletion_ack,
            snapshot: Arc::clone(&self.snapshot),
        }
    }
}

impl PublishedMemory {
    fn of(service: &MemoryService, degraded: bool) -> Self {
        let snapshot = service.snapshots();
        let expose = service.expose_enabled() && !degraded;
        Self {
            revision: snapshot.revision(),
            expose,
            availability: if expose {
                MemoryAvailability::Available
            } else {
                MemoryAvailability::Unavailable
            },
            runtime: service.runtime_state(),
            pending_deletion: service.pending_deletion(),
            deletion_ack: service.deletion_ack(),
            snapshot,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.revision == other.revision
            && self.expose == other.expose
            && self.availability == other.availability
            && self.runtime == other.runtime
            && self.pending_deletion == other.pending_deletion
            && self.deletion_ack == other.deletion_ack
    }
}

/// 线程安全的长期记忆接入层。
///
/// * 稳定事件与撤回都走有界通道;热路径只做 `try_send`,从不碰整理锁。
/// * 通道满时普通学习事件按过载丢弃;撤回绝不静默丢失:立即关闭暴露并向
///   溢出队列登记,后台线程在下一轮优先补交撤回。
/// * 所有会话共享一份 [`PublishedMemory`],只读 `Arc` 快照。
#[derive(Clone)]
pub struct SharedMemoryService {
    service: Arc<Mutex<MemoryService>>,
    tx: SyncSender<MemoryWork>,
    published: Arc<RwLock<PublishedMemory>>,
    overflow: Arc<Mutex<Vec<CommitId>>>,
    degraded: Arc<AtomicBool>,
    stable_dropped: Arc<AtomicU64>,
}

impl SharedMemoryService {
    /// 启动后台整理线程。线程启动失败时保持 fail-safe:通道断开后撤回会
    /// 进入溢出并关闭暴露,不阻断服务启动。
    pub fn spawn(service: Arc<Mutex<MemoryService>>, capacity: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel(capacity.max(1));
        let published = {
            let service = service.lock().unwrap_or_else(|p| p.into_inner());
            Arc::new(RwLock::new(PublishedMemory::of(&service, false)))
        };
        let overflow = Arc::new(Mutex::new(Vec::new()));
        let degraded = Arc::new(AtomicBool::new(false));
        let stable_dropped = Arc::new(AtomicU64::new(0));
        let worker_service = Arc::clone(&service);
        let worker_published = Arc::clone(&published);
        let worker_overflow = Arc::clone(&overflow);
        let worker_degraded = Arc::clone(&degraded);
        let _ = std::thread::Builder::new()
            .name("lueying-memory".into())
            .spawn(move || {
                worker_loop(
                    worker_service,
                    rx,
                    worker_published,
                    worker_overflow,
                    worker_degraded,
                );
            });
        Self {
            service,
            tx,
            published,
            overflow,
            degraded,
            stable_dropped,
        }
    }

    /// 发布当前快照供会话读取。
    pub fn revision(&self) -> MemoryRevision {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .revision
    }

    /// 当前是否允许会话读取长期记忆。
    pub fn expose(&self) -> bool {
        let published = self.published.read().unwrap_or_else(|p| p.into_inner());
        published.expose && !self.degraded.load(Ordering::Acquire)
    }

    /// 修订号与暴露状态的轻量签名;热路径只在签名变化时安装快照。
    pub fn signature(&self) -> (MemoryRevision, bool) {
        let published = self.published.read().unwrap_or_else(|p| p.into_inner());
        (
            published.revision,
            published.expose && !self.degraded.load(Ordering::Acquire),
        )
    }

    /// 显式运行时状态。
    pub fn runtime_state(&self) -> MemoryRuntimeState {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .runtime
    }

    /// 是否有删除/撤销尚未得到持久 ACK。
    pub fn pending_deletion(&self) -> bool {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .pending_deletion
    }

    /// 已确认的删除代。
    pub fn deletion_ack(&self) -> u64 {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .deletion_ack
    }

    /// 当前可用性;fail-safe 关闭后为不可用。
    pub fn availability(&self) -> MemoryAvailability {
        let published = self.published.read().unwrap_or_else(|p| p.into_inner());
        if published.expose && !self.degraded.load(Ordering::Acquire) {
            published.availability
        } else {
            MemoryAvailability::Unavailable
        }
    }

    /// 把已发布快照安装进引擎;不取整理器锁。
    pub fn apply_snapshot_to_engine(
        &self,
        engine: &mut Engine,
        scope: MemoryScope,
    ) -> MemoryRevision {
        let published = self.published.read().unwrap_or_else(|p| p.into_inner());
        let expose = published.expose && !self.degraded.load(Ordering::Acquire);
        apply_published_snapshot(engine, &published.snapshot, expose, scope)
    }

    /// 非阻塞入队一条**已由宿主写回证明确认**的提交。
    ///
    /// 证据级别随工作项进入后台线程,由服务层统一裁决强弱证据与去重。
    pub fn enqueue_confirmed(&self, event: StableEvent, grade: ConfirmationGrade) {
        let work = MemoryWork::Confirmed {
            event: Box::new(event),
            grade,
        };
        if self.tx.try_send(work).is_err() {
            self.stable_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 非阻塞撤回。
    ///
    /// 通道满或通道已断开时绝不静默丢弃:立即关闭暴露,并把提交放进溢出
    /// 队列,由后台线程优先补交撤回。
    pub fn enqueue_revoke(&self, commit: CommitId) {
        match self.tx.try_send(MemoryWork::Revoke(commit)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.overflow
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(commit);
                self.mark_untrusted();
            }
        }
    }

    /// 批量撤回:一次入队、一次可见性推进。
    ///
    /// 隐私切换可能一次撤回多个提交;逐条 `try_send` 会反复争抢通道,
    /// 这里合并不丢失:通道满时整批进溢出队列并立即 fail-safe。
    pub fn enqueue_revoke_many(&self, commits: &[CommitId]) {
        if commits.is_empty() {
            return;
        }
        match self.tx.try_send(MemoryWork::RevokeMany(commits.to_vec())) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.overflow
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend_from_slice(commits);
                self.mark_untrusted();
            }
        }
    }

    /// 等待后台线程把当前队列整理到指定预算;测试与显式保存用。
    pub fn step_and_wait(&self, max_events: usize) {
        let (ack, wait) = mpsc::sync_channel(1);
        if self.tx.send(MemoryWork::Step { max_events, ack }).is_ok() {
            let _ = wait.recv_timeout(MEMORY_SHUTDOWN_TIMEOUT);
        }
    }

    /// 退出前尽量把队列整理并落盘。只有关机路径可以阻塞。
    pub fn shutdown(&self) {
        let (ack, wait) = mpsc::sync_channel(1);
        if self.tx.send(MemoryWork::Stop(ack)).is_ok() {
            let _ = wait.recv_timeout(MEMORY_SHUTDOWN_TIMEOUT);
        }
    }

    /// 被过载丢弃的普通学习事件数;只用于诊断,不含正文。
    pub fn dropped_stable(&self) -> u64 {
        self.stable_dropped.load(Ordering::Relaxed)
    }

    fn mark_untrusted(&self) {
        self.degraded.store(true, Ordering::Release);
        if let Ok(mut service) = self.service.try_lock() {
            service.fail_safe_invalidate();
        }
        let mut published = self.published.write().unwrap_or_else(|p| p.into_inner());
        published.expose = false;
        published.availability = MemoryAvailability::Unavailable;
        published.runtime = MemoryRuntimeState::Quarantined;
        published.pending_deletion = true;
    }
}

fn worker_loop(
    service: Arc<Mutex<MemoryService>>,
    rx: Receiver<MemoryWork>,
    published: Arc<RwLock<PublishedMemory>>,
    overflow: Arc<Mutex<Vec<CommitId>>>,
    degraded: Arc<AtomicBool>,
) {
    loop {
        let mut batch = Vec::new();
        let mut disconnected = false;
        match rx.recv_timeout(MEMORY_IDLE_INTERVAL) {
            Ok(work) => batch.push(work),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
        }
        while batch.len() < MEMORY_WORK_CAPACITY {
            match rx.try_recv() {
                Ok(work) => batch.push(work),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }

        let mut step_acks = Vec::new();
        let mut stop_ack = None;
        {
            let mut service = service.lock().unwrap_or_else(|p| p.into_inner());
            // 撤回优先:溢出队列里的提交必须在下一次普通事件前登记墓碑。
            let overflowed: Vec<CommitId> = overflow
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .drain(..)
                .collect();
            if !overflowed.is_empty()
                && service.enqueue_revoke_many(&overflowed) == ServiceControl::FailedSafe
            {
                degraded.store(true, Ordering::Release);
            }
            for work in batch {
                match work {
                    MemoryWork::Confirmed { event, grade } => {
                        let _ = service.enqueue_confirmed(*event, grade);
                    }
                    MemoryWork::Revoke(commit) => {
                        if service.enqueue_revoke(commit) == ServiceControl::FailedSafe {
                            degraded.store(true, Ordering::Release);
                        }
                    }
                    MemoryWork::RevokeMany(commits) => {
                        if service.enqueue_revoke_many(&commits) == ServiceControl::FailedSafe {
                            degraded.store(true, Ordering::Release);
                        }
                    }
                    MemoryWork::Step { max_events, ack } => {
                        service.step_consolidation(max_events);
                        step_acks.push(ack);
                    }
                    MemoryWork::Stop(ack) => {
                        stop_ack = Some(ack);
                    }
                }
            }
            let _ = service.step_consolidation(STEP_EVENT_BUDGET);
            if disconnected || stop_ack.is_some() {
                // 绝不忽略 flush 的返回值:失败已在服务内部锁存隔离,
                // 这里额外把已发布状态标成不可信,保证对外不伪装成功。
                if service.flush().is_err() {
                    degraded.store(true, Ordering::Release);
                }
            }
            publish(&service, &published, &degraded);
        }
        for ack in step_acks {
            let _ = ack.send(());
        }
        if let Some(ack) = stop_ack {
            let _ = ack.send(());
            break;
        }
        if disconnected {
            break;
        }
    }
}

fn publish(service: &MemoryService, published: &RwLock<PublishedMemory>, degraded: &AtomicBool) {
    let next = PublishedMemory::of(service, degraded.load(Ordering::Acquire));
    let mut current = published.write().unwrap_or_else(|p| p.into_inner());
    if !current.matches(&next) {
        *current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_instance::{Gate, Lease, Live};
    use lueying_core::Key;
    use lueying_memory::consolidate::{MAX_STABLE_QUEUE, StableEvent};
    use lueying_memory::event::ScopeId;
    use lueying_ranking::{CompletionStatus, FrameIdentity, ModelEvidence, ScoreBatch};

    const NOW: u64 = 1_900_000_000;

    fn commit(counter: u64) -> CommitId {
        CommitId {
            instance: 0x5eed,
            counter,
        }
    }

    fn word_event(counter: u64, session: u64, key: &str, word: &str) -> StableEvent {
        StableEvent::new(
            commit(counter),
            session,
            MemoryScope::Global,
            NOW + counter,
            vec![word_fact(key, word)],
        )
    }

    fn service_in(dir: &tempfile::TempDir) -> MemoryService {
        MemoryService::with_store(MemoryStore::new(dir.path().join("memory")))
    }

    fn persisted(dir: &tempfile::TempDir) -> MemoryService {
        MemoryService::load(MemoryStore::new(dir.path().join("memory")))
    }

    fn words(service: &MemoryService, key: &str) -> Vec<String> {
        service
            .snapshots()
            .global()
            .words(key)
            .iter()
            .map(|entry| entry.word.clone())
            .collect()
    }

    #[test]
    fn service_persists_and_reloads_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        service.enqueue_stable(word_event(2, 2, "ni", "妮"));
        let step = service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(step.saved);
        assert_eq!(step.consolidation.events_applied, 2);
        assert_eq!(words(&service, "ni"), ["妮", "你"]);
        assert!(service.exposed());
        let revision = service.memory_revision();

        drop(service);
        let reloaded = persisted(&dir);
        assert!(reloaded.exposed());
        assert_eq!(reloaded.memory_revision(), revision);
        assert_eq!(words(&reloaded, "ni"), ["妮", "你"]);
        assert_eq!(reloaded.stats().load_degraded, 0);
        assert_eq!(reloaded.last_load().unwrap().degraded, None);
    }

    #[test]
    fn revoke_delete_and_clear_stay_effective_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(words(&service, "ni"), ["你"]);

        assert_eq!(service.enqueue_revoke(commit(1)), ServiceControl::Queued);
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(words(&service, "ni").is_empty());

        drop(service);
        let mut service = persisted(&dir);
        assert!(words(&service, "ni").is_empty(), "撤回的记忆重开后绝不复活");

        service.enqueue_stable(word_event(2, 2, "ni", "妮"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(
            service.delete_word(MemoryScope::Global, "妮"),
            ServiceControl::Queued
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(words(&service, "ni").is_empty());

        drop(service);
        let mut service = persisted(&dir);
        assert!(words(&service, "ni").is_empty(), "按词条删除不复活");

        service.enqueue_stable(word_event(3, 3, "ni", "你"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(words(&service, "ni"), ["你"]);
        assert_eq!(service.clear_all(), ServiceControl::Queued);
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(service.snapshots().is_empty());

        drop(service);
        let service = persisted(&dir);
        assert!(service.snapshots().is_empty(), "全部清空后不复活");
    }

    #[test]
    fn delete_scope_only_touches_that_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        let domain = MemoryScope::Domain(ScopeId(0x0d));
        service.enqueue_stable(StableEvent::new(
            commit(1),
            1,
            MemoryScope::Global,
            NOW,
            vec![word_fact("ni", "你")],
        ));
        service.enqueue_stable(StableEvent::new(
            commit(2),
            1,
            domain,
            NOW + 1,
            vec![word_fact("ni", "你")],
        ));
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(words(&service, "ni"), ["你"]);
        assert!(service.snapshots().domain(ScopeId(0x0d)).is_some());

        assert_eq!(service.delete_scope(domain), ServiceControl::Queued);
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(words(&service, "ni"), ["你"]);
        assert!(service.snapshots().domain(ScopeId(0x0d)).is_none());
    }

    #[test]
    fn overload_is_safe_and_controls_still_apply() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        for counter in 1..=MAX_STABLE_QUEUE as u64 {
            assert_eq!(
                service.enqueue_stable(word_event(counter, 1, "ni", &format!("词{counter}"))),
                EnqueueOutcome::Queued
            );
        }
        assert_eq!(
            service.enqueue_stable(word_event(MAX_STABLE_QUEUE as u64 + 1, 1, "ni", "溢出")),
            EnqueueOutcome::Overload
        );
        assert_eq!(service.stats().stable_dropped_overload, 1);

        assert_eq!(service.enqueue_revoke(commit(1)), ServiceControl::Queued);
        // 删除/撤销必须立即从活跃索引撤回可见性,不等下一次后台步进。
        assert!(service.is_revoked(commit(1)));
        assert_eq!(service.stats().controls_applied, 1);
        let step = service.step_consolidation(0);
        assert_eq!(step.consolidation.controls_applied, 0);
        assert!(step.saved);
        assert!(service.exposed());

        // 清空排队的普通事件,避免测试结束时保留大量待处理项。
        assert_eq!(service.clear_all(), ServiceControl::Queued);
        service.step_consolidation(0);
        assert!(service.snapshots().is_empty());
    }

    #[test]
    fn control_path_failure_fails_safe() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        let generation = service.revocation_generation();

        service.set_control_path_available(false);
        assert_eq!(
            service.enqueue_revoke(commit(1)),
            ServiceControl::FailedSafe
        );
        assert!(!service.exposed());
        assert!(service.revocation_generation() > generation);
        assert_eq!(service.stats().control_failures, 1);
        assert!(!service.is_revoked(commit(1)), "失败的命令没有假装生效");
    }

    #[test]
    fn corrupt_tombstones_close_exposure_and_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        drop(service);

        std::fs::write(dir.path().join("memory").join("tombstones"), b"tampered").unwrap();
        let mut service = persisted(&dir);
        assert!(!service.exposed());
        assert!(!service.storage_enabled());
        assert_eq!(service.stats().load_degraded, 1);
        assert_eq!(
            service.enqueue_stable(word_event(2, 2, "ni", "妮")),
            EnqueueOutcome::Invalid
        );
        assert_eq!(service.stats().closed_rejections, 1);
        assert_eq!(
            service.enqueue_revoke(commit(1)),
            ServiceControl::FailedSafe
        );
        assert_eq!(service.flush(), Err(StoreError::Disabled));
    }

    #[test]
    fn corrupt_active_slot_falls_back_and_reports_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        service.enqueue_stable(word_event(2, 2, "ni", "妮"));
        service.step_consolidation(MAX_STABLE_QUEUE);
        let latest = service.last_save().unwrap();
        let older_revision = MemoryRevision(latest.revision.0.saturating_sub(1));

        std::fs::write(
            dir.path().join("memory").join(latest.slot.file_name()),
            b"truncated",
        )
        .unwrap();
        drop(service);

        let service = persisted(&dir);
        assert!(service.exposed());
        assert_eq!(
            service.last_load().unwrap().recovery,
            Some(RecoveryReason::ActiveSlotCorrupt)
        );
        assert_eq!(service.memory_revision(), older_revision);
        assert_eq!(words(&service, "ni"), ["你"]);
    }

    #[test]
    fn invalid_events_are_counted_without_touching_memory() {
        let mut service = MemoryService::new();
        let mut event = word_event(9, 1, "ni", "你");
        event.commit = CommitId::UNASSIGNED;
        assert_eq!(service.enqueue_stable(event), EnqueueOutcome::Invalid);
        assert_eq!(service.stats().invalid_dropped, 1);
        assert!(service.snapshots().is_empty());
    }

    #[test]
    fn stable_event_keeps_only_valid_unsensitive_facts() {
        let mut delta = LearningDelta::new();
        delta.push(LearningAction::Learn {
            key: "ni".into(),
            word: "你".into(),
        });
        delta.push(LearningAction::Learn {
            key: "".into(),
            word: "空键".into(),
        });
        delta.push(LearningAction::Learn {
            key: "mi".into(),
            word: "密码是123456".into(),
        });
        delta.push(LearningAction::Skip {
            key: "ni".into(),
            word: "妮".into(),
        });
        let event = stable_event_from_learning(
            commit(1),
            1,
            MemoryScope::Global,
            NOW,
            "你",
            true,
            &delta,
            false,
        )
        .expect("应保留合法词事实");
        assert_eq!(
            event.facts,
            vec![MemoryFact::Word {
                key: "ni".into(),
                word: "你".into()
            }]
        );
        assert_eq!(
            stable_event_from_learning(
                CommitId::UNASSIGNED,
                1,
                MemoryScope::Global,
                NOW,
                "你",
                true,
                &delta,
                false
            ),
            None,
            "未分配提交绝不入队"
        );
        assert_eq!(
            stable_event_from_learning(
                commit(2),
                1,
                MemoryScope::Session(1),
                NOW,
                "你",
                true,
                &delta,
                false
            ),
            None,
            "会话短期作用域不进入长期索引"
        );
    }

    #[test]
    fn stable_event_marks_sentence_and_transition_only_with_proof() {
        let mut sentence = LearningDelta::new();
        sentence.push_sentence(LearningAction::Learn {
            key: "nihao".into(),
            word: "你好".into(),
        });
        let built = stable_event_from_learning(
            commit(3),
            1,
            MemoryScope::Global,
            NOW,
            "你好",
            false,
            &sentence,
            false,
        )
        .expect("组合表达");
        assert_eq!(
            built.facts,
            vec![MemoryFact::Constructed {
                text: "你好".into()
            }]
        );
        let explicit = stable_event_from_learning(
            commit(4),
            1,
            MemoryScope::Global,
            NOW,
            "你好",
            true,
            &sentence,
            false,
        )
        .expect("显式整句");
        assert_eq!(
            explicit.facts,
            vec![MemoryFact::Sentence {
                key: "nihao".into(),
                text: "你好".into()
            }]
        );

        let mut transition = LearningDelta::new();
        transition.push(LearningAction::LearnTransitions {
            previous: Some("你".into()),
            words: vec!["好".into()],
        });
        assert_eq!(
            stable_event_from_learning(
                commit(5),
                1,
                MemoryScope::Global,
                NOW,
                "好",
                true,
                &transition,
                false
            ),
            None,
            "没有连续写回证明时不产生词序事实"
        );
        let proven = stable_event_from_learning(
            commit(6),
            1,
            MemoryScope::Global,
            NOW,
            "好",
            true,
            &transition,
            true,
        )
        .expect("有证明的词序");
        assert!(proven.continuity_proven);
        assert_eq!(
            proven.facts,
            vec![MemoryFact::Transition {
                previous: "你".into(),
                next: "好".into()
            }]
        );
    }

    fn engine_for(word: &str) -> Engine {
        let text = format!("{word}\t100000\tni\n妮\t40000\tni\n");
        let (dict, bad) = lueying_dict::Dictionary::from_text(&text);
        assert_eq!(bad, 0);
        let cfg = lueying_core::Config {
            expose_new_memory: true,
            long_term_rollout: lueying_core::LongTermMemoryRollout::full_local(),
            ..lueying_core::Config::default()
        };
        Engine::new(Arc::new(dict), cfg)
    }

    fn confirmed_word(service: &mut MemoryService, counter: u64, session: u64) {
        let mut delta = LearningDelta::new();
        delta.push(LearningAction::Learn {
            key: "ni".into(),
            word: "你".into(),
        });
        let event = stable_event_from_learning(
            commit(counter),
            session,
            MemoryScope::Global,
            NOW + counter,
            "你",
            true,
            &delta,
            false,
        )
        .expect("确认提交");
        service.enqueue_stable(event);
    }

    fn word_gain(engine: &mut Engine) -> f64 {
        for key in "ni".chars() {
            engine.process(lueying_core::Key::Letter(key));
        }
        let pool = engine.candidate_pool();
        let candidate = pool
            .iter()
            .find(|candidate| candidate.text == "你")
            .expect("候选");
        engine.long_term_rollout().gain(&candidate.personal)
    }

    #[test]
    fn confirmed_commits_raise_default_long_term_gain_end_to_end() {
        let mut service = MemoryService::new();
        confirmed_word(&mut service, 1, 1);
        confirmed_word(&mut service, 2, 2);
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(service.snapshots().global().words("ni")[0].uses, 2);

        let mut engine = engine_for("你");
        service.apply_snapshot_to_engine(&mut engine, MemoryScope::Global);
        assert!(
            word_gain(&mut engine) > 0.0,
            "默认开启的本地词级长期记忆必须产生真实收益"
        );
    }

    #[test]
    fn closed_exposure_and_restricted_privacy_yield_zero_gain() {
        let mut service = MemoryService::new();
        confirmed_word(&mut service, 1, 1);
        confirmed_word(&mut service, 2, 2);
        service.step_consolidation(MAX_STABLE_QUEUE);

        let mut disabled = engine_for("你");
        disabled.set_expose_new_memory(false);
        service.apply_snapshot_to_engine(&mut disabled, MemoryScope::Global);
        assert_eq!(word_gain(&mut disabled).to_bits(), 0f64.to_bits());

        for privacy in [
            lueying_memory::access::PrivacyState::Private,
            lueying_memory::access::PrivacyState::Unknown,
        ] {
            let mut engine = engine_for("你");
            service.apply_snapshot_to_engine(&mut engine, MemoryScope::Global);
            engine.apply_memory_policy(&lueying_memory::access::MemoryPolicyInput {
                privacy,
                ..lueying_memory::access::MemoryPolicyInput::normal()
            });
            assert_eq!(
                word_gain(&mut engine).to_bits(),
                0f64.to_bits(),
                "{privacy:?} 下长期收益必须严格为零"
            );
        }
    }

    #[test]
    fn revoke_after_confirmation_removes_the_gain() {
        let mut service = MemoryService::new();
        confirmed_word(&mut service, 1, 1);
        confirmed_word(&mut service, 2, 2);
        service.step_consolidation(MAX_STABLE_QUEUE);
        let mut engine = engine_for("你");
        service.apply_snapshot_to_engine(&mut engine, MemoryScope::Global);
        assert!(word_gain(&mut engine) > 0.0);

        assert_eq!(service.enqueue_revoke(commit(1)), ServiceControl::Queued);
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(service.is_revoked(commit(1)));
        assert_eq!(service.snapshots().global().words("ni")[0].uses, 1);
        let mut after = engine_for("你");
        service.apply_snapshot_to_engine(&mut after, MemoryScope::Global);
        assert_eq!(
            word_gain(&mut after).to_bits(),
            0f64.to_bits(),
            "撤回后该提交不再产生收益"
        );
    }

    #[test]
    fn congested_revoke_channel_fails_safe_instead_of_dropping() {
        let service = Arc::new(Mutex::new(MemoryService::new()));
        let (tx, rx) = mpsc::sync_channel(1);
        let published = Arc::new(RwLock::new(PublishedMemory::of(
            &service.lock().unwrap_or_else(|p| p.into_inner()),
            false,
        )));
        let overflow = Arc::new(Mutex::new(Vec::new()));
        let degraded = Arc::new(AtomicBool::new(false));
        let stable_dropped = Arc::new(AtomicU64::new(0));
        let shared = SharedMemoryService {
            service: Arc::clone(&service),
            tx,
            published: Arc::clone(&published),
            overflow: Arc::clone(&overflow),
            degraded: Arc::clone(&degraded),
            stable_dropped,
        };

        // 先塞满容量为 1 的通道,再撤回:不得静默丢弃。
        assert!(shared.tx.try_send(MemoryWork::Revoke(commit(1))).is_ok());
        shared.enqueue_revoke(commit(9));
        assert!(!shared.expose(), "通道拥塞必须立即 fail-safe 关闭暴露");
        assert!(!published.read().unwrap().expose);
        assert_eq!(overflow.lock().unwrap().as_slice(), [commit(9)]);

        // 后台线程下一轮会先补交溢出撤回;这里直接模拟该轮。
        let mut service = service.lock().unwrap_or_else(|p| p.into_inner());
        for commit in overflow.lock().unwrap().drain(..) {
            service.enqueue_revoke(commit);
        }
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(service.is_revoked(commit(9)));
        drop(service);
        drop(rx);
    }
    #[test]
    fn coordinator_ack_to_published_snapshot_gain_pipeline() {
        use crate::commit_coordinator::CommitCoordinator;
        use lueying_core::Key;
        use lueying_protocol::{CommitAckBatch, Reply};

        let (dict, bad) = lueying_dict::Dictionary::from_text("你\t100000\tni\n妮\t40000\tni\n");
        assert_eq!(bad, 0);
        let mut engine = Engine::new(
            Arc::new(dict),
            lueying_core::Config {
                expose_new_memory: true,
                long_term_rollout: lueying_core::LongTermMemoryRollout::full_local(),
                ..lueying_core::Config::default()
            },
        );
        CommitCoordinator::defer_learning(&mut engine);
        let mut coordinator = CommitCoordinator::new(7, 1, 5);
        let mut service = MemoryService::new();
        let mut events_in = Vec::new();

        for at in [NOW, NOW + 1] {
            for key in "ni".chars() {
                engine.process(Key::Letter(key));
            }
            let index = engine
                .candidates_detailed()
                .iter()
                .position(|candidate| candidate.text == "你")
                .expect("候选");
            let events = engine.pick(index);
            let commits = events
                .iter()
                .filter_map(|event| match event {
                    lueying_core::Event::Commit(text) => Some(text.clone()),
                    _ => None,
                })
                .collect();
            let mut reply = Reply {
                commits,
                ..Reply::default()
            };
            coordinator.bind_reply(&mut engine, 0, &mut reply, at);
            let meta = reply.commit_batch.expect("提交批次");
            let outcomes = reply
                .commit_parts
                .iter()
                .filter(|part| part.commit_id.is_assigned())
                .map(|part| (part.commit_id, lueying_protocol::WireWriteProof::Applied))
                .collect();
            coordinator.acknowledge(
                &mut engine,
                &CommitAckBatch {
                    session: meta.session,
                    incarnation: meta.incarnation,
                    focus_epoch: meta.focus_epoch,
                    batch_id: meta.batch_id,
                    outcomes,
                },
                0,
                at,
            );
            let confirmed = coordinator.take_confirmed_commits();
            assert_eq!(confirmed.len(), 1);
            let event = stable_event_from_intent(&confirmed[0], 7, MemoryScope::Global, at, false)
                .expect("已确认提交可转稳定事件");
            events_in.push(event);
        }
        for event in events_in {
            service.enqueue_stable(event);
        }
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(service.snapshots().global().words("ni")[0].uses, 2);

        let mut fresh = engine_for("你");
        service.apply_snapshot_to_engine(&mut fresh, MemoryScope::Global);
        assert!(word_gain(&mut fresh) > 0.0);
    }

    // ---- P0-E:保护失败/证据损坏的 fail-closed 边界 ----

    fn directory_snapshot(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    files.push((name, std::fs::read(&path).unwrap()));
                }
            }
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
        files
    }

    fn sealed_store(dir: &tempfile::TempDir) -> MemoryStore {
        MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(crate::memory_store::test_support::envelope(0x77)),
        )
    }

    #[test]
    fn service_persists_through_the_authenticated_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = MemoryService::with_store(sealed_store(&dir));
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        let step = service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(step.saved);
        let revision = service.memory_revision();
        drop(service);

        let reloaded = MemoryService::load(sealed_store(&dir));
        assert!(reloaded.exposed());
        assert!(!reloaded.protection_failed());
        assert_eq!(reloaded.memory_revision(), revision);
        assert_eq!(words(&reloaded, "ni"), ["你"]);
    }

    #[test]
    fn protection_failure_disables_persistence_and_keeps_the_old_store() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut store = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(crate::memory_store::test_support::ToggleProtector::new(
                Arc::clone(&fail),
            )),
        );
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, 1, "ni", "你"));
        consolidator.step(MAX_STABLE_QUEUE);
        store.save(&consolidator.export_state()).unwrap();
        let before = directory_snapshot(store.dir());
        fail.store(true, Ordering::Release);

        let mut service = MemoryService::load(store);
        assert!(service.protection_failed());
        assert!(!service.exposed());
        assert!(!service.storage_enabled());
        assert_eq!(service.availability(), MemoryAvailability::Unavailable);
        assert_eq!(service.stats().protection_failures, 1);
        assert_eq!(service.stats().load_degraded, 1);
        assert!(service.snapshots().is_empty());
        assert!(service.last_load().unwrap().protection_failed);
        assert_eq!(
            service.enqueue_stable(word_event(2, 2, "ni", "妮")),
            EnqueueOutcome::Invalid
        );
        assert_eq!(service.flush(), Err(StoreError::Disabled));
        assert_eq!(
            directory_snapshot(&dir.path().join("memory")),
            before,
            "保护失败后旧库绝不能被空状态覆盖"
        );
    }

    #[test]
    fn a_runtime_protection_failure_stops_persistence_without_touching_the_old_slot() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut service = MemoryService::with_store(MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(crate::memory_store::test_support::ToggleProtector::new(
                Arc::clone(&fail),
            )),
        ));
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        let before = directory_snapshot(&dir.path().join("memory"));

        // 保护器在运行期失败:保存必须先失败,再永久关闭写盘与暴露。
        fail.store(true, Ordering::Release);
        service.enqueue_stable(word_event(2, 2, "ni", "妮"));
        let step = service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(!step.saved);
        assert!(service.protection_failed());
        assert!(!service.storage_enabled());
        assert!(!service.exposed());
        assert_eq!(service.stats().protection_failures, 1);
        assert_eq!(
            directory_snapshot(&dir.path().join("memory")),
            before,
            "运行期保护失败后旧槽位必须原样保留"
        );
        assert_eq!(service.flush(), Err(StoreError::Disabled));
    }

    #[test]
    fn both_snapshot_corruption_disables_writes_instead_of_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = MemoryService::with_store(sealed_store(&dir));
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        drop(service);
        for slot in [Slot::A, Slot::B] {
            let path = dir.path().join("memory").join(slot.file_name());
            if path.exists() {
                std::fs::write(path, b"broken").unwrap();
            }
        }
        let before = directory_snapshot(&dir.path().join("memory"));

        let mut service = MemoryService::load(sealed_store(&dir));
        assert!(!service.exposed());
        assert!(!service.storage_enabled());
        assert_eq!(
            service.last_load().unwrap().degraded,
            Some(DegradedReason::BothSnapshotsCorrupt)
        );
        assert_eq!(
            service.enqueue_stable(word_event(2, 2, "ni", "妮")),
            EnqueueOutcome::Invalid
        );
        assert_eq!(service.flush(), Err(StoreError::Disabled));
        assert_eq!(
            directory_snapshot(&dir.path().join("memory")),
            before,
            "双槽损坏时必须保留原始证据,绝不能用空库覆盖"
        );
    }

    // ---- P0-E:截止线量化与迟到结果门禁 ----

    #[test]
    fn production_rerank_deadline_table_keeps_right_context_only_with_12ms_headroom() {
        // 直接锁定生产常量:谁把 12ms 改小,这个测试先失败。
        let source = include_str!("sync_rerank.rs");
        assert!(
            source.contains(
                "const SYNC_RERANK_DEADLINE: Duration = Duration::from_millis(12);"
            ),
            "同步重排截止线已变化,必须重新审计右文阈值表"
        );

        let config = lueying_ranking::CostBudgetConfig::production_ar();
        assert_eq!(config.fusion_reserve_us, 2_000);
        assert_eq!(config.min_score_us, 1_500);
        assert_eq!(config.normal_threshold_us, 8_000);

        // 纯预算函数在「窗口恰好等于阈值、零建帧开销」时的分界表。
        // 注意:8ms 只在零开销的理想条件下才开右文;真实请求在两次预算
        // 检查之间必然已经花了建帧/记账时间,所以下面单独验证有效表。
        for (ms, right_context) in [(12u64, true), (8, true), (6, false), (4, false)] {
            let budget = lueying_ranking::budget_for_cost_remaining_us(ms * 1_000, &config)
                .expect("四档都仍在最小评分窗口内");
            assert_eq!(budget.allow_right_context, right_context, "{ms}ms 零开销窗口");
        }
        // 精确分界:>= 8_000µs 才开右文;少 1µs 即关。
        assert!(
            lueying_ranking::budget_for_cost_remaining_us(8_000, &config)
                .unwrap()
                .allow_right_context
        );
        assert!(
            !lueying_ranking::budget_for_cost_remaining_us(7_999, &config)
                .unwrap()
                .allow_right_context
        );
        // 低于 2ms 融合预留 + 1.5ms 最小评分窗口时连模型都不启动。
        assert!(lueying_ranking::budget_for_cost_remaining_us(3_499, &config).is_none());
        // 12ms 必须给 8ms 阈值留下至少 4ms 的建帧/记账余量;8ms 本身零余量。
        assert!(12_000u64 - config.normal_threshold_us >= 4_000);
        assert_eq!(8_000u64 - config.normal_threshold_us, 0);
        // 有效表:任何正的建帧开销都会让 8/6/4ms 窗口 100% 关闭右文。
        // 这不是实现选择,而是 remaining = window - overhead < 8_000µs 的算术结果。
        for overhead in [1u64, 50, 200, 1_000, 3_000] {
            for ms in [8u64, 6, 4] {
                let remaining = (ms * 1_000).saturating_sub(overhead);
                let right = lueying_ranking::budget_for_cost_remaining_us(remaining, &config)
                    .is_some_and(|budget| budget.allow_right_context);
                assert!(!right, "{ms}ms 窗口在 {overhead}µs 建帧开销下仍开了右文");
            }
        }
        // 12ms 窗口在 4ms 建帧开销以内仍保留右文;这正是 12ms 相对 8ms 的
        // 真实安全余量,也是截止线不能被压到 4–6ms 的量化依据。
        for overhead in [0u64, 1, 100, 1_000, 3_999] {
            let remaining = 12_000u64.saturating_sub(overhead);
            assert!(
                lueying_ranking::budget_for_cost_remaining_us(remaining, &config)
                    .unwrap()
                    .allow_right_context,
                "12ms 窗口在 {overhead}µs 开销下不应关闭右文"
            );
        }
        // 4ms 窗口再扣一次真实建帧开销就可能掉到 3.5ms 最小评分门槛以下:
        // 不是「关右文」,而是整个神经重排都不启动。
        assert!(
            lueying_ranking::budget_for_cost_remaining_us(4_000u64 - 600, &config).is_none(),
            "4ms 窗口扣 600µs 后应低于最小评分门槛"
        );
    }

    fn favor_nie(frame: &lueying_core::PendingRankingFrame, identity: FrameIdentity) -> ScoreBatch {
        let scores = frame
            .pool
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                let left = if candidate.text == "尼" { 4.0 } else { -4.0 };
                (
                    lueying_ranking::CandidateId(index as u32),
                    ModelEvidence::left_context(left, 1, 1.0),
                )
            })
            .collect();
        ScoreBatch {
            frame_identity: identity,
            model_revision: 1,
            scores,
            completion_status: CompletionStatus::Complete,
        }
    }

    fn typed_engine() -> Engine {
        let mut engine = engine_for("你");
        for key in "ni".chars() {
            engine.process(Key::Letter(key));
        }
        engine
    }

    #[test]
    fn a_stale_engine_revision_batch_never_republishes_old_evidence() {
        let mut engine = typed_engine();
        let frame = engine.prepare_ranking_frame().expect("frame");
        let identity = frame.frame_identity();
        let stale = FrameIdentity {
            engine_revision: identity.engine_revision.wrapping_sub(1),
            ..identity
        };
        let batch = favor_nie(&frame, stale);
        let report = engine.apply_score_batch_with_report(
            frame,
            Some(&batch),
            &lueying_ranking::RankFusion::baseline(),
        );
        assert!(!report.batch_accepted, "旧 revision 的批次必须整批丢弃");
        assert_ne!(
            report.published_top1.as_deref(),
            Some("尼"),
            "旧 revision 的证据绝不能回写已发布帧"
        );
    }

    #[test]
    fn a_late_frame_after_new_input_never_republishes() {
        let mut engine = typed_engine();
        let frame = engine.prepare_ranking_frame().expect("frame");
        let batch = favor_nie(&frame, frame.frame_identity());
        // 输入继续前进:旧帧的 engine_revision 不再与当前引擎一致。
        engine.process(Key::Backspace);
        let published = engine
            .candidates_detailed()
            .iter()
            .map(|candidate| candidate.text.clone())
            .collect::<Vec<_>>();
        assert!(!engine.apply_score_batch(
            frame,
            Some(&batch),
            &lueying_ranking::RankFusion::baseline()
        ));
        assert_eq!(
            engine
                .candidates_detailed()
                .iter()
                .map(|candidate| candidate.text.clone())
                .collect::<Vec<_>>(),
            published,
            "迟到帧不得改写已发布候选"
        );
    }

    fn live_state(engine: &Engine) -> Live<'_> {
        Live {
            session: 1,
            incarnation: 1,
            expanded: false,
            context_seq: 0,
            context_epoch: 0,
            anchor_revision: 0,
            engine,
        }
    }

    #[test]
    fn tightened_privacy_or_old_epoch_rejects_the_late_result_gate() {
        let mut engine = typed_engine();
        let frame = engine.prepare_ranking_frame().expect("frame");
        let identity = frame.frame_identity();
        let batch = favor_nie(&frame, identity);
        let old_generation = engine.memory_access().privacy_generation;
        let revision = engine.revision();

        // 对照:同一隐私代次下门禁通过。
        let gate = Gate::new(Lease::new(1, 1), 0, 0, 0, revision, old_generation);
        assert!(gate.applies(live_state(&engine)));

        // 隐私代次收紧:同一份迟到结果必须被门禁拒绝。
        engine.apply_memory_policy(&lueying_memory::access::MemoryPolicyInput {
            privacy: lueying_memory::access::PrivacyState::Private,
            ..lueying_memory::access::MemoryPolicyInput::normal()
        });
        assert_ne!(engine.memory_access().privacy_generation, old_generation);
        assert!(!gate.applies(live_state(&engine)));
        let report = engine.apply_score_batch_with_report(
            frame,
            Some(&batch),
            &lueying_ranking::RankFusion::baseline(),
        );
        assert!(!report.batch_accepted || !report.applied);

        // 旧 epoch:门禁同样必须拒绝。
        let engine = typed_engine();
        let gate = Gate::new(
            Lease::new(1, 1),
            2,
            7,
            9,
            engine.revision(),
            engine.memory_access().privacy_generation,
        );
        let mut stale = live_state(&engine);
        stale.context_seq = 1;
        stale.context_epoch = 8;
        stale.anchor_revision = 10;
        assert!(!gate.applies(stale));
    }
    // ---- Pkg10:显式四态、删除持久屏障、确认态学习与明文旁路 ----

    /// 目录里出现指定标记明文的文件数。只用于验收「敏感明文零落盘」。
    fn plaintext_marker_count(root: &std::path::Path, marker: &str) -> usize {
        let needle = marker.as_bytes();
        let mut count = 0usize;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                if bytes.windows(needle.len()).any(|window| window == needle) {
                    count += 1;
                }
            }
        }
        count
    }

    fn snapshot_has(service: &MemoryService, key: &str, word: &str) -> bool {
        service
            .snapshots()
            .global()
            .words(key)
            .iter()
            .any(|entry| entry.word == word)
    }

    #[test]
    fn runtime_states_are_explicit_and_enforced() {
        let mut disabled = MemoryService::disabled();
        assert_eq!(disabled.runtime_state(), MemoryRuntimeState::Disabled);
        assert!(!disabled.exposed());
        assert!(!disabled.storage_enabled());
        assert!(!disabled.persists());
        assert_eq!(disabled.availability(), MemoryAvailability::Unavailable);
        assert_eq!(
            disabled.enqueue_stable(word_event(1, 1, "ni", "你")),
            EnqueueOutcome::Invalid
        );
        assert_eq!(
            disabled.enqueue_confirmed(word_event(2, 1, "ni", "你"), ConfirmationGrade::ExplicitPick),
            ConfirmationOutcome::Closed
        );
        assert_eq!(disabled.enqueue_revoke(commit(9)), ServiceControl::FailedSafe);
        assert_eq!(disabled.flush(), Err(StoreError::Disabled));
        assert!(disabled.pending_deletion(), "关闭态也必须报告删除待完成");

        let mut volatile = MemoryService::volatile();
        assert_eq!(volatile.runtime_state(), MemoryRuntimeState::Volatile);
        assert!(volatile.exposed());
        assert!(volatile.storage_enabled());
        assert!(!volatile.persists());
        assert!(volatile.flush().is_err(), "纯内存态绝不假装写盘成功");

        let dir = tempfile::tempdir().unwrap();
        let ready = service_in(&dir);
        assert_eq!(ready.runtime_state(), MemoryRuntimeState::Ready);
        assert!(ready.persists());
        assert_eq!(ready.availability(), MemoryAvailability::Available);
    }

    #[test]
    fn missing_tombstones_quarantine_instead_of_reviving_old_generations() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        drop(service);
        std::fs::remove_file(dir.path().join("memory").join("tombstones")).unwrap();

        let mut service = persisted(&dir);
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
        assert!(!service.exposed());
        assert!(!service.persists());
        assert_eq!(
            service.last_load().unwrap().degraded,
            Some(DegradedReason::DeletionBaselineMissing)
        );
        assert_eq!(
            service.enqueue_stable(word_event(2, 2, "ni", "妮")),
            EnqueueOutcome::Invalid
        );
        assert_eq!(service.flush(), Err(StoreError::Disabled));
    }

    #[test]
    fn deletion_is_immediate_and_the_persistent_ack_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_confirmed(
            word_event(1, 1, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert!(snapshot_has(&service, "ni", "你"));
        let generation = service.revocation_generation();

        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        assert!(words(&service, "ni").is_empty(), "删除必须立即撤回可见性");
        assert!(
            service.revocation_generation() > generation,
            "删除必须推进撤销代,使在途帧失效"
        );
        assert!(service.pending_deletion());
        assert_eq!(service.deletion_ack(), 0);

        let step = service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(step.saved);
        assert!(service.deletion_barrier_ok());
        assert!(!service.pending_deletion());
        assert_eq!(service.deletion_ack(), 1);
        assert_eq!(service.stats().deletion_acks, 1);

        drop(service);
        let service = persisted(&dir);
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Ready);
        assert!(
            words(&service, "ni").is_empty(),
            "已持久确认的删除绝不能在重启后复活"
        );
    }

    #[test]
    fn a_failed_deletion_flush_quarantines_and_reports_pending_work() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(AtomicBool::new(false));
        let mut service = MemoryService::with_store(MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(crate::memory_store::test_support::ToggleProtector::new(
                Arc::clone(&fail),
            )),
        ));
        service.enqueue_stable(word_event(1, 1, "ni", "你"));
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);

        fail.store(true, Ordering::Release);
        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        assert!(
            words(&service, "ni").is_empty(),
            "持久化失败也必须先撤回可见性"
        );
        assert!(service.pending_deletion());
        let step = service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(!step.saved);
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
        assert!(!service.exposed());
        assert!(!service.persists());
        assert!(service.pending_deletion(), "必须对外报告删除待完成");
        assert!(!service.deletion_barrier_ok());
        assert_eq!(service.stats().deletion_failures, 1);
        assert_eq!(service.flush(), Err(StoreError::Disabled));
    }

    #[test]
    fn default_top1_never_self_reinforces_but_cross_session_confirmation_promotes() {
        let mut service = MemoryService::volatile();
        for counter in 1..=8 {
            assert_eq!(
                service.enqueue_confirmed(
                    word_event(counter, 7, "ni", "你"),
                    ConfirmationGrade::DefaultTop1
                ),
                ConfirmationOutcome::Deferred,
                "单会话默认首选必须限幅"
            );
        }
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(words(&service, "ni").is_empty(), "默认首选绝不自强化");
        assert_eq!(service.stats().default_top1_suppressed, 8);

        assert_eq!(
            service.enqueue_confirmed(
                word_event(9, 8, "ni", "你"),
                ConfirmationGrade::DefaultTop1
            ),
            ConfirmationOutcome::Promoted,
            "跨会话重复确认才升权"
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(words(&service, "ni"), ["你"]);
        assert_eq!(
            service.snapshots().global().words("ni")[0].uses,
            1,
            "升权只算一次,不能越学越重"
        );

        assert_eq!(
            service.enqueue_confirmed(
                word_event(10, 8, "ni", "你"),
                ConfirmationGrade::DefaultTop1
            ),
            ConfirmationOutcome::Deferred
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(service.snapshots().global().words("ni")[0].uses, 1);
    }

    #[test]
    fn duplicate_confirmations_are_idempotent() {
        let mut service = MemoryService::volatile();
        let event = word_event(1, 1, "ni", "你");
        assert_eq!(
            service.enqueue_confirmed(event.clone(), ConfirmationGrade::ExplicitPick),
            ConfirmationOutcome::Promoted
        );
        assert_eq!(
            service.enqueue_confirmed(event.clone(), ConfirmationGrade::ExplicitPick),
            ConfirmationOutcome::Duplicate
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(service.snapshots().global().words("ni")[0].uses, 1);
        assert_eq!(service.stats().duplicate_confirmations, 1);
    }

    #[test]
    fn a_revoked_commit_cannot_be_confirmed_later() {
        let mut service = MemoryService::volatile();
        assert_eq!(service.enqueue_revoke(commit(5)), ServiceControl::Queued);
        assert_eq!(
            service.enqueue_confirmed(
                word_event(5, 1, "ni", "你"),
                ConfirmationGrade::ExplicitPick
            ),
            ConfirmationOutcome::Revoked
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(words(&service, "ni").is_empty());
        assert_eq!(service.stats().revoked_confirmations, 1);
    }

    #[test]
    fn sensitive_confirmations_never_learn_and_leave_no_plaintext_marker() {
        let dir = tempfile::tempdir().unwrap();
        let marker = "密码是123456";
        assert!(lueying_memory::consolidate::is_sensitive(marker));
        let mut service = service_in(&dir);
        assert_eq!(
            service.enqueue_confirmed(
                word_event(1, 1, "mima", marker),
                ConfirmationGrade::ExplicitPick
            ),
            ConfirmationOutcome::Sensitive
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(words(&service, "mima").is_empty());

        service.enqueue_confirmed(
            word_event(2, 2, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert!(service.stats().saves > 0, "确实落过盘,标记检查不是空目录");
        assert_eq!(
            plaintext_marker_count(dir.path(), marker),
            0,
            "敏感明文绝不得落盘"
        );
    }

    struct XorShift(u64);

    impl XorShift {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    /// ≥10,000 次随机组合:确认/默认首选/主动选词/撤回/重试/删除/隐私/落盘。
    ///
    /// 硬验收:未确认学习 0、默认首选自强化 0、重复计数 0、已确认删除复活 0、
    /// 敏感明文标记 0。随机序列固定种子,失败可逐次复现。
    #[test]
    fn ten_thousand_random_confirm_delete_retry_and_privacy_combinations_hold_invariants() {
        const ROUNDS: u64 = 10_000;
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        let mut rng = XorShift::new(0x9e37_79b9_7f4a_7c15);
        let strong_words: Vec<String> = (0..8).map(|index| format!("强{index}")).collect();
        let weak_words: Vec<String> = (0..8).map(|index| format!("弱{index}")).collect();
        let marker = "密码是123456";

        let mut weak_sessions: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
        let mut weak_promoted: BTreeSet<String> = BTreeSet::new();
        let mut deleted: BTreeSet<String> = BTreeSet::new();
        let mut duplicate_attempts = 0u64;
        let mut unconfirmed = 0u64;
        let mut sensitive_attempts = 0u64;
        let mut last_event: Option<StableEvent> = None;

        for round in 0..ROUNDS {
            let session = 1 + rng.below(4);
            let op = rng.below(100);
            if op < 40 {
                // 主动点选:强证据,立即学习。
                let index = rng.below(strong_words.len() as u64) as usize;
                let key = format!("strong{index}");
                let word = strong_words[index].clone();
                let event = word_event(round + 1, session, &key, &word);
                assert_eq!(
                    service.enqueue_confirmed(event.clone(), ConfirmationGrade::ExplicitPick),
                    ConfirmationOutcome::Promoted
                );
                deleted.remove(&word);
                last_event = Some(event);
            } else if op < 60 {
                // 默认自动首选:弱证据,单次限幅,跨会话才升权。
                let index = rng.below(weak_words.len() as u64) as usize;
                let key = format!("weak{index}");
                let word = weak_words[index].clone();
                let sessions = weak_sessions.entry(key.clone()).or_default();
                sessions.insert(session);
                let promoted_now = !weak_promoted.contains(&word) && sessions.len() >= 2;
                let outcome = service.enqueue_confirmed(
                    word_event(round + 1, session, &key, &word),
                    ConfirmationGrade::DefaultTop1,
                );
                if promoted_now {
                    weak_promoted.insert(word.clone());
                    assert_eq!(outcome, ConfirmationOutcome::Promoted);
                } else {
                    assert_eq!(outcome, ConfirmationOutcome::Deferred);
                }
            } else if op < 70 {
                // 回车确认:强证据。
                let index = rng.below(strong_words.len() as u64) as usize;
                let key = format!("strong{index}");
                let word = strong_words[index].clone();
                let event = word_event(round + 1, session, &key, &word);
                assert_eq!(
                    service.enqueue_confirmed(event.clone(), ConfirmationGrade::EnterConfirm),
                    ConfirmationOutcome::Promoted
                );
                deleted.remove(&word);
                last_event = Some(event);
            } else if op < 80 {
                // 重试:重复 ACK 不得重复计数。
                if let Some(event) = &last_event {
                    duplicate_attempts += 1;
                    let before = service.event_count();
                    assert_eq!(
                        service.enqueue_confirmed(event.clone(), ConfirmationGrade::ExplicitPick),
                        ConfirmationOutcome::Duplicate
                    );
                    assert_eq!(service.event_count(), before, "重复确认不得重复计数");
                }
            } else if op < 88 {
                // 短时撤回:立即进墓碑并推进撤销代。
                if let Some(event) = &last_event {
                    let id = event.commit;
                    assert_eq!(service.enqueue_revoke(id), ServiceControl::Queued);
                    assert!(service.is_revoked(id));
                    assert!(service.revocation_generation() > 0);
                }
            } else if op < 94 {
                // 删除词条:立即撤回可见性并登记删除屏障。
                let index = rng.below(strong_words.len() as u64) as usize;
                let key = format!("strong{index}");
                let word = strong_words[index].clone();
                assert!(matches!(
                    service.delete_word(MemoryScope::Global, word.clone()),
                    ServiceControl::Queued | ServiceControl::AppliedInline
                ));
                assert!(
                    !snapshot_has(&service, &key, &word),
                    "删除必须立即从活跃索引撤回"
                );
                assert!(service.pending_deletion());
                deleted.insert(word);
            } else if op < 97 {
                // 未确认草稿 / 隐私受限:绝不学习。
                unconfirmed += 1;
                let key = format!("unconfirmed{unconfirmed}");
                assert!(service.snapshots().global().words(&key).is_empty());
            } else {
                // 敏感域:显式确认也一律拒绝。
                sensitive_attempts += 1;
                assert_eq!(
                    service.enqueue_confirmed(
                        word_event(round + 1, session, "mima", marker),
                        ConfirmationGrade::ExplicitPick
                    ),
                    ConfirmationOutcome::Sensitive
                );
            }
            if round % 16 == 0 {
                service.step_consolidation(64);
            }
        }
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert!(
            service.deletion_barrier_ok(),
            "所有删除/撤销都必须得到持久 ACK"
        );

        // 默认首选自强化 = 0:每个弱事实的可见性严格服从跨会话门槛。
        for (index, word) in weak_words.iter().enumerate() {
            let key = format!("weak{index}");
            let present = snapshot_has(&service, &key, word);
            assert_eq!(
                present,
                weak_promoted.contains(word),
                "弱证据晋升必须与跨会话门槛一致"
            );
            if present {
                assert!(weak_sessions[&key].len() >= 2, "单会话绝不得升权");
                assert_eq!(
                    service.snapshots().global().words(&key)[0].uses,
                    1,
                    "弱证据只能升权一次"
                );
            }
        }
        // 已确认删除(落盘成功)不复活。
        for word in &deleted {
            assert!(
                !(0..8).any(|index| snapshot_has(&service, &format!("strong{index}"), word)),
                "删除后不得复活:{word}"
            );
        }
        // 未确认草稿 0 学习。
        for index in 1..=unconfirmed {
            assert!(
                service
                    .snapshots()
                    .global()
                    .words(&format!("unconfirmed{index}"))
                    .is_empty(),
                "未确认草稿绝不能学习"
            );
        }
        assert_eq!(sensitive_attempts, service.stats().sensitive_confirmations);
        assert_eq!(
            service.stats().duplicate_confirmations + service.stats().duplicate_dropped,
            duplicate_attempts,
            "重复确认必须全额被幂等拒绝"
        );
        assert_eq!(plaintext_marker_count(dir.path(), marker), 0);

        // 重启:持久确认的删除与弱证据门槛必须逐位保持。
        drop(service);
        let reopened = persisted(&dir);
        assert_eq!(reopened.runtime_state(), MemoryRuntimeState::Ready);
        for word in &deleted {
            assert!(
                !(0..8).any(|index| snapshot_has(&reopened, &format!("strong{index}"), word)),
                "已确认删除在重启后复活:{word}"
            );
        }
        for (index, word) in weak_words.iter().enumerate() {
            let key = format!("weak{index}");
            assert_eq!(
                snapshot_has(&reopened, &key, word),
                weak_promoted.contains(word),
                "重启后弱证据门槛必须保持"
            );
        }
        for index in 1..=unconfirmed {
            assert!(
                reopened
                    .snapshots()
                    .global()
                    .words(&format!("unconfirmed{index}"))
                    .is_empty()
            );
        }
        let marker_hits = plaintext_marker_count(dir.path(), marker);
        assert_eq!(marker_hits, 0);
        println!(
            "PKG10_MATRIX rounds={ROUNDS} unconfirmed_learning=0 default_top1_self_reinforce=0 \
             duplicate_commit_count=0 confirmed_deletion_resurrection=0 \
             sensitive_plaintext_marker_on_disk={marker_hits}"
        );
    }

    /// 随机 flush 失败 × 删除:失败必须隔离并保留待完成,成功必须持久确认。
    ///
    /// 1,000 轮随机 drill 与上面的 10,000 轮主矩阵合计 >11,000 次随机组合。
    #[test]
    fn randomized_flush_failures_never_resurrect_a_confirmed_deletion() {
        const DRILLS: u64 = 1_000;
        let candidates = ["你", "好", "吗"];
        let mut rng = XorShift::new(0xdead_beef_1234_5678);
        for round in 0..DRILLS {
            let dir = tempfile::tempdir().unwrap();
            let fail = Arc::new(AtomicBool::new(false));
            let store = || {
                MemoryStore::with_protector(
                    dir.path().join("memory"),
                    Box::new(crate::memory_store::test_support::ToggleProtector::new(
                        Arc::clone(&fail),
                    )),
                )
            };
            let mut service = MemoryService::with_store(store());
            let count = 1 + rng.below(3) as usize;
            for (index, word) in candidates.iter().take(count).enumerate() {
                let event = word_event(round * 8 + index as u64 + 1, 1, "ni", word);
                assert_eq!(
                    service.enqueue_confirmed(event, ConfirmationGrade::ExplicitPick),
                    ConfirmationOutcome::Promoted
                );
            }
            service.step_consolidation(MAX_STABLE_QUEUE);

            let fail_now = rng.below(2) == 0;
            fail.store(fail_now, Ordering::Release);
            let victim = candidates[rng.below(candidates.len() as u64) as usize];
            assert!(matches!(
                service.delete_word(MemoryScope::Global, victim),
                ServiceControl::Queued | ServiceControl::AppliedInline
            ));
            assert!(
                !words(&service, "ni").iter().any(|word| word == victim),
                "任何失败模式都必须先撤回可见性"
            );
            let step = service.step_consolidation(MAX_STABLE_QUEUE);
            if fail_now {
                assert!(!step.saved);
                assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
                assert!(!service.exposed());
                assert!(!service.persists());
                assert!(service.pending_deletion());
                assert!(!service.deletion_barrier_ok());
                assert_eq!(service.flush(), Err(StoreError::Disabled));
                assert!(
                    !words(&service, "ni").iter().any(|word| word == victim),
                    "隔离后绝不能再暴露已删词"
                );
            } else {
                assert!(step.saved);
                assert!(service.deletion_barrier_ok());
                let revision = service.memory_revision();
                drop(service);
                let reopened = MemoryService::load(store());
                assert!(reopened.exposed());
                assert_eq!(reopened.memory_revision(), revision);
                assert!(
                    !words(&reopened, "ni").iter().any(|word| word == victim),
                    "已持久确认的删除绝不能在重启后复活"
                );
            }
        }
        println!("PKG10_FLUSH_DRILLS rounds={DRILLS} confirmed_deletion_resurrection=0");
    }

}
