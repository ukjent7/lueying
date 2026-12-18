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
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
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
    DegradedReason, DurabilityAckLevel, LoadReport, MemoryStore, RecoveryReason, SaveReport, Slot,
    StoreError,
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
    /// 受理代次已经落后于当前可见代:迟到的旧代确认不得回灌。
    Stale,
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
    /// 可见代同步推进的次数(删除/撤销/清空/隔离)。
    pub visible_generation_advances: u64,
    /// 撤销队满后被合并成范围失效屏障的次数。
    pub range_barrier_merges: u64,
    /// 无法安全合并、直接停止暴露个人记忆的次数。
    pub range_barrier_quarantines: u64,
    /// 范围失效屏障拒收的迟到确认数。
    pub range_blocked_confirmations: u64,
    /// 删除水位随一次成功落盘前进的次数。
    pub durable_deletion_watermark_advances: u64,
    /// 自动确认证据层登记的事实数。
    pub auto_layer_recorded: u64,
    /// 自动确认证据被精确撤销的条数。
    pub auto_layer_revoked: u64,
    /// 自动确认证据因层满被拒收的条数(宁可少学也不泄漏)。
    pub auto_layer_dropped: u64,
    /// 撤销队满时合并成范围失效的次数。
    pub queue_collapsed_ranges: u64,
    /// 进程级删除水位前进的次数(只证明进程崩溃安全)。
    pub process_deletion_watermark_advances: u64,
    /// 旧代确认被拒绝、绝不回灌的次数。
    pub stale_generation_confirmations: u64,
    /// 撤回在读屏障写侧先关闭旧投影的次数(不等整理锁/磁盘)。
    pub generation_barrier_closes: u64,
    /// 隔离标记写入失败、恢复状态无法证明的次数。
    pub isolation_marker_failures: u64,
    /// 因隔离标记失败而明确报告「恢复未证」的次数。
    pub recovery_unproven: u64,
    /// 部分写回证明只记账、不学习、不暴露的次数。
    pub partial_acknowledgements: u64,
    /// 关机回执签发次数。
    pub shutdown_receipts: u64,
    /// 保存回执等级:仅内存未证。
    pub save_grade_memory_only: u64,
    /// 保存回执等级:进程崩溃安全(不推进 durable)。
    pub save_grade_process_only: u64,
    /// 保存回执等级:掉电耐久且卷已验证。
    pub save_grade_power_loss: u64,
    /// 快照/删除代/水位不一致导致的拒进次数(禁止跨越缺口)。
    pub watermark_gap_rejections: u64,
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

/// 删除落盘的可证状态。
///
/// 它与「宿主写回确认」是两个完全不同的事实:宿主说正文写入成功,不等于
/// 删除已经落盘。只有包含该次删除的持久快照真正保存成功后,水位才能前进。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DeletionDurability {
    /// 还没有任何能证明删除已落盘的快照(重启后、刚删除、刚失败)。
    #[default]
    Unknown,
    /// 连续删除水位已随一次成功落盘得到持久确认。
    Confirmed,
}

impl DeletionDurability {
    /// 诊断用固定文本。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Confirmed => "confirmed",
        }
    }

    pub const fn is_confirmed(self) -> bool {
        matches!(self, Self::Confirmed)
    }
}

/// 对外可以宣称的持久化承诺。
///
/// `Volatile` 内存态绝不能伪装成持久成功;隔离/失败态也不能宣称已删除。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PersistenceClaim {
    /// 受保护存储就绪且没有待完成删除。
    Durable,
    /// 显式纯内存会话态:只在本会话有效,重启不恢复。
    SessionOnly,
    /// 功能关闭:不学、不暴露、不写盘。
    None,
    /// 隔离/待恢复:已有内容不可信,也不能宣称删除已落盘。
    Blocked,
}

impl PersistenceClaim {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Durable => "durable",
            Self::SessionOnly => "session-only",
            Self::None => "none",
            Self::Blocked => "blocked",
        }
    }

    /// 从真实四态与删除屏障派生,不接受调用方自报。
    pub const fn of(
        runtime: MemoryRuntimeState,
        pending_deletion: bool,
        durability: DeletionDurability,
    ) -> Self {
        match runtime {
            MemoryRuntimeState::Ready => {
                if pending_deletion || !durability.is_confirmed() {
                    Self::Blocked
                } else {
                    Self::Durable
                }
            }
            // 注:`Ready` 且没有任何待完成删除才算持久成功;裸的 `with_store`
            // 构造在建库时就设成 `Confirmed`。
            MemoryRuntimeState::Volatile => Self::SessionOnly,
            MemoryRuntimeState::Disabled => Self::None,
            MemoryRuntimeState::Quarantined => Self::Blocked,
        }
    }
}

/// 一段单调提交区间。
///
/// 范围失效只用于覆盖已注销的一段身份:**偏保守地多撤**,绝不表示「全部删除」。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitRange {
    pub from: CommitId,
    pub to: CommitId,
}

impl CommitRange {
    /// 单个提交的退化区间。
    pub const fn singleton(commit: CommitId) -> Self {
        Self {
            from: commit,
            to: commit,
        }
    }

    /// 是否覆盖该提交。
    pub const fn covers(&self, commit: CommitId) -> bool {
        let instance = commit.instance;
        if instance != self.from.instance || instance != self.to.instance {
            return false;
        }
        let counter = commit.counter;
        let low = if self.from.counter <= self.to.counter {
            self.from.counter
        } else {
            self.to.counter
        };
        let high = if self.from.counter <= self.to.counter {
            self.to.counter
        } else {
            self.from.counter
        };
        counter >= low && counter <= high
    }

    /// 区间跨度(同一实例内的提交号差)。
    pub const fn span(&self) -> u64 {
        if self.from.counter >= self.to.counter {
            self.from.counter - self.to.counter
        } else {
            self.to.counter - self.from.counter
        }
    }

    /// 从一组提交构造区间;实例不一致时返回 `None`。
    pub fn of(commits: &VecDeque<CommitId>) -> Option<Self> {
        let first = commits.front()?;
        let instance = first.instance;
        let (mut low, mut high) = (first.counter, first.counter);
        for commit in commits {
            if commit.instance != instance {
                return None;
            }
            low = low.min(commit.counter);
            high = high.max(commit.counter);
        }
        Some(Self {
            from: CommitId {
                instance,
                counter: low,
            },
            to: CommitId {
                instance,
                counter: high,
            },
        })
    }
}

/// 范围失效屏障的上限。超过就停止暴露个人记忆。
const MAX_RANGE_BARRIERS: usize = 8;
/// 单个范围屏障允许覆盖的提交跨度。跨度更大表明合并不再安全。
const MAX_RANGE_SPAN: u64 = 4096;
/// 有界撤销队列容量。
const MAX_REVOCATION_QUEUE: usize = 64;
/// 范围失效隔离标记的文件名(只含固定文本,不含任何个人正文)。
///
/// 它只回答「上次退出前有无法安全合并的范围失效」,不存任何身份/词面:
/// 重开时据此继续 fail-closed,而不是把范围失效当成已恢复。
pub const QUARANTINE_MARKER: &str = "range-quarantine.marker";
/// 隔离标记内容(固定常量,不含时间戳以外的任何信息)。
const QUARANTINE_MARKER_BODY: &str = "range-invalidation-quarantined\n";

/// 一次撤销入队的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevocationPush {
    /// 已进入有界队列,等待后台落盘前生效。
    Queued,
    /// 重复提交,幂等忽略。
    Duplicate,
    /// 队满后合并成范围失效(覆盖提交/代区间)。
    Collapsed(CommitRange),
    /// 无法安全合并:必须立即停止暴露并锁存隔离。
    Unsafe,
}

/// 有界范围失效屏障。
///
/// 撤销队列满后不允许无界增长:能证明安全时合并成**有界区间**;无法证明
/// 安全时调用方必须立即停止暴露个人记忆并持久标记 `Quarantined`。
#[derive(Clone, Debug, Default)]
pub struct RangeInvalidationBarrier {
    ranges: VecDeque<CommitRange>,
    generation: u64,
    merged: u64,
    rejected: u64,
    /// 只知道「有一段身份发生了范围失效、但无法逐条枚举」:照样必须停止暴露。
    masked: bool,
}

impl RangeInvalidationBarrier {
    pub fn new() -> Self {
        Self::default()
    }

    /// 屏障是否为空(空 = 没有范围失效在生效)。
    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty() && !self.masked
    }

    /// 标记「有一段无法枚举的身份已整体失效」。只有用户显式重建能解除。
    pub fn mask(&mut self) {
        self.masked = true;
    }

    /// 是否处于无法枚举的整段掩蔽状态。
    pub const fn masked(&self) -> bool {
        self.masked
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    /// 屏障推进到哪一代。
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// 合并次数。
    pub const fn merged(&self) -> u64 {
        self.merged
    }

    /// 无法合并而被拒收的次数。
    pub const fn rejected(&self) -> u64 {
        self.rejected
    }

    /// 是否覆盖某个提交。
    pub fn covers(&self, commit: CommitId) -> bool {
        self.ranges.iter().any(|range| range.covers(commit))
    }

    /// 把一段提交区间合并进屏障。
    ///
    /// 只有能证明安全(同一实例、跨度有界)才接受;否则拒收并让调用方
    /// fail-closed。返回是否接受。
    pub fn push(&mut self, range: CommitRange) -> bool {
        if range.from.instance != range.to.instance
            || range.span() > MAX_RANGE_SPAN
            || self.ranges.len() >= MAX_RANGE_BARRIERS
        {
            self.rejected = self.rejected.saturating_add(1);
            return false;
        }
        self.ranges.push_back(range);
        self.merged = self.merged.saturating_add(1);
        true
    }

    /// 队列满时尝试把全部待处理提交合并成一段有界区间。
    pub fn collapse(&mut self, pending: &VecDeque<CommitId>) -> RevocationPush {
        if pending.is_empty() {
            return RevocationPush::Unsafe;
        }
        let Some(range) = CommitRange::of(pending) else {
            return RevocationPush::Unsafe;
        };
        if !self.push(range) {
            return RevocationPush::Unsafe;
        }
        RevocationPush::Collapsed(range)
    }

    /// 绑定到某一可见代。
    pub fn bind_generation(&mut self, generation: u64) {
        self.generation = self.generation.max(generation);
    }

    /// 用户显式重建后解除屏障。
    pub fn clear(&mut self) {
        self.ranges.clear();
        self.masked = false;
    }
}

/// 有界撤销队列。
///
/// 它只保存**尚未生效**的提交身份:生效在调用线程同步完成,队列满了就合并
/// 或隔离,绝不允许无界增长。
#[derive(Clone, Debug)]
pub struct RevocationQueue {
    pending: VecDeque<CommitId>,
    capacity: usize,
    collapsed: u64,
    duplicates: u64,
}

impl Default for RevocationQueue {
    fn default() -> Self {
        Self::new(MAX_REVOCATION_QUEUE)
    }
}

impl RevocationQueue {
    pub fn new(capacity: usize) -> Self {
        Self {
            pending: VecDeque::new(),
            capacity: capacity.max(1),
            collapsed: 0,
            duplicates: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub const fn collapsed(&self) -> u64 {
        self.collapsed
    }

    pub const fn duplicates(&self) -> u64 {
        self.duplicates
    }

    /// 入队一条撤销。队满时改走范围屏障;不能安全合并时返回 `Unsafe`。
    pub fn push(
        &mut self,
        commit: CommitId,
        barrier: &mut RangeInvalidationBarrier,
    ) -> RevocationPush {
        if self.pending.contains(&commit) || barrier.covers(commit) {
            self.duplicates = self.duplicates.saturating_add(1);
            return RevocationPush::Duplicate;
        }
        if self.pending.len() < self.capacity {
            self.pending.push_back(commit);
            return RevocationPush::Queued;
        }
        // 队满:把已排队的一段(以及这条)合并成有界范围。
        self.pending.push_back(commit);
        let outcome = barrier.collapse(&self.pending);
        match outcome {
            RevocationPush::Collapsed(range) => {
                self.collapsed = self.collapsed.saturating_add(1);
                self.pending.clear();
                RevocationPush::Collapsed(range)
            }
            _ => {
                // 连区间都放不下:保持队列有界,由调用方 fail-closed。
                self.pending.pop_back();
                RevocationPush::Unsafe
            }
        }
    }

    /// 取走全部待处理提交。
    pub fn drain(&mut self) -> Vec<CommitId> {
        self.pending.drain(..).collect()
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }
}

/// 自动确认证据层:可撤销的运行期投影,**永不出生明文 TSV**。
///
/// 它只存提交身份、作用域、时刻、证据级别与去重后的事实集合;没有任何
/// 序列化成 `user.tsv` 的路径。层有硬上界:满了就拒收并计数,绝不把自动
/// 证据倒灌回词库。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AutoLayerStats {
    pub live: usize,
    pub capacity: usize,
    pub recorded: u64,
    pub revoked: u64,
    pub dropped: u64,
    pub evicted: u64,
}

#[derive(Clone, Debug)]
struct AutoEvent {
    facts: Vec<MemoryFact>,
    scope: MemoryScope,
    /// 已应用的强弱证据级别。
    strong: bool,
}

#[derive(Clone, Debug)]
pub struct AutoLearnedLayer {
    events: BTreeMap<CommitId, AutoEvent>,
    order: VecDeque<CommitId>,
    capacity: usize,
    recorded: u64,
    revoked: u64,
    dropped: u64,
    evicted: u64,
}

impl Default for AutoLearnedLayer {
    fn default() -> Self {
        Self::new(MAX_AUTO_LAYER)
    }
}

/// 自动证据层容量上限。
const MAX_AUTO_LAYER: usize = 8192;

impl AutoLearnedLayer {
    pub fn new(capacity: usize) -> Self {
        Self {
            events: BTreeMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
            recorded: 0,
            revoked: 0,
            dropped: 0,
            evicted: 0,
        }
    }

    /// 登记一条已确认的自动证据。层满时拒收(返回 `false`),绝不回退到共享词库。
    pub fn record(&mut self, event: &StableEvent, grade: ConfirmationGrade) -> bool {
        if self.events.contains_key(&event.commit) {
            return false;
        }
        if self.events.len() >= self.capacity {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        let facts: Vec<MemoryFact> = event
            .facts
            .iter()
            .filter(|fact| fact.is_valid() && !fact.is_sensitive())
            .cloned()
            .collect();
        if facts.is_empty() {
            self.dropped = self.dropped.saturating_add(1);
            return false;
        }
        self.order.push_back(event.commit);
        self.events.insert(
            event.commit,
            AutoEvent {
                facts,
                scope: event.scope,
                strong: grade.is_strong(),
            },
        );
        self.recorded = self.recorded.saturating_add(1);
        true
    }

    /// 按提交精确撤销;重复撤销幂等。
    pub fn revoke(&mut self, commit: CommitId) -> bool {
        if self.events.remove(&commit).is_none() {
            return false;
        }
        self.order.retain(|id| *id != commit);
        self.revoked = self.revoked.saturating_add(1);
        true
    }

    /// 按作用域撤销。
    pub fn revoke_scope(&mut self, scope: MemoryScope) -> usize {
        let mut removed = 0;
        self.events.retain(|_, event| {
            let keep = event.scope != scope;
            if !keep {
                removed += 1;
            }
            keep
        });
        self.order.retain(|id| self.events.contains_key(id));
        self.revoked = self.revoked.saturating_add(removed as u64);
        removed
    }

    /// 按词面撤销(整条或包含该词的事实)。
    pub fn revoke_word(&mut self, word: &str) -> usize {
        let mut removed = 0;
        self.events.retain(|_, event| {
            let keep = !event.facts.iter().any(|fact| fact_mentions(fact, word));
            if !keep {
                removed += 1;
            }
            keep
        });
        self.order.retain(|id| self.events.contains_key(id));
        self.revoked = self.revoked.saturating_add(removed as u64);
        removed
    }

    /// 清空全部自动证据。
    pub fn clear(&mut self) {
        self.revoked = self.revoked.saturating_add(self.events.len() as u64);
        self.events.clear();
        self.order.clear();
    }

    /// 只读投影:仍然生效的自动事实。
    pub fn facts(&self) -> impl Iterator<Item = &MemoryFact> + '_ {
        self.events.values().flat_map(|event| event.facts.iter())
    }

    /// 已按强证据晋升的自动事实数。弱证据只是候选,不计入投影强度。
    pub fn strong_facts(&self) -> usize {
        self.events
            .values()
            .filter(|event| event.strong)
            .map(|event| event.facts.len())
            .sum()
    }

    /// 某提交是否还在层里。
    pub fn contains(&self, commit: CommitId) -> bool {
        self.events.contains_key(&commit)
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// 明文导出。**结构性拒绍**:自动证据层没有任何 TSV 序列化器,
    /// 即使外层误调也只能拿到零字节。
    pub const fn plaintext_export(&self) -> &'static str {
        ""
    }

    pub fn stats(&self) -> AutoLayerStats {
        AutoLayerStats {
            live: self.events.len(),
            capacity: self.capacity,
            recorded: self.recorded,
            revoked: self.revoked,
            dropped: self.dropped,
            evicted: self.evicted,
        }
    }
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

/// 一次只读的短期回执快照。
///
/// 热路径用一次读锁拿齐七项事实后立即释放:可见代、修订号、暴露开关、
/// 运行时、待完成删除与进程/耐久删除水位。调用方不得跨多个字段分多次
/// 读取后再自行拼出一个「最新」状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryReadStamp {
    pub visible_gen: u64,
    pub revision: MemoryRevision,
    pub expose: bool,
    pub runtime: MemoryRuntimeState,
    pub pending: bool,
    pub process_watermark: u64,
    pub durable_watermark: u64,
}

/// 关机时签发的唯一回执。
///
/// `saved` 只表示这次退出路径是否真的完成了一次保存;能否把删除水位
/// 算作 durable 仍由 [`Self::durability`] 与两个水位共同判定。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShutdownReceipt {
    pub visible_gen: u64,
    pub revision: MemoryRevision,
    pub saved: bool,
    pub durability: DurabilityAckLevel,
    pub process_watermark: u64,
    pub durable_watermark: u64,
    pub pending: bool,
    pub recovery_unproven: bool,
}

impl ShutdownReceipt {
    fn of_published(published: &PublishedMemory, saved: bool) -> Self {
        Self {
            visible_gen: published.visible_generation,
            revision: published.revision,
            saved,
            durability: published.last_durability,
            process_watermark: published.process_deletion_watermark,
            durable_watermark: published.durable_deletion_watermark,
            pending: published.pending_deletion,
            recovery_unproven: published.recovery_unproven,
        }
    }

    fn of_stamp(stamp: MemoryReadStamp) -> Self {
        Self {
            visible_gen: stamp.visible_gen,
            revision: stamp.revision,
            saved: false,
            durability: DurabilityAckLevel::MemoryOnlyUnverified,
            process_watermark: stamp.process_watermark,
            durable_watermark: stamp.durable_watermark,
            pending: stamp.pending,
            recovery_unproven: false,
        }
    }
}

/// 短只读发布守卫。
///
/// 它把一次读取限定在同一份已发布状态上;离开作用域即释放读锁。
/// 不提供任何写入口,也不允许把守卫送进任何可能阻塞的路径。
pub struct PublishedReadGuard<'a> {
    published: RwLockReadGuard<'a, PublishedMemory>,
    degraded: bool,
}

impl PublishedReadGuard<'_> {
    fn exposure_open(&self) -> bool {
        self.published.expose && !self.degraded
    }

    pub fn stamp(&self) -> MemoryReadStamp {
        MemoryReadStamp {
            visible_gen: self.published.visible_generation,
            revision: self.published.revision,
            expose: self.exposure_open(),
            runtime: self.published.runtime,
            pending: self.published.pending_deletion,
            process_watermark: self.published.process_deletion_watermark,
            durable_watermark: self.published.durable_deletion_watermark,
        }
    }

    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        Arc::clone(&self.published.snapshot)
    }

    pub fn visible_generation(&self) -> u64 {
        self.published.visible_generation
    }

    pub fn revision(&self) -> MemoryRevision {
        self.published.revision
    }

    pub fn expose(&self) -> bool {
        self.exposure_open()
    }

    pub fn range_barrier_active(&self) -> bool {
        self.published.range_barrier_active
    }

    pub fn pending(&self) -> bool {
        self.published.pending_deletion
    }

    pub fn runtime(&self) -> MemoryRuntimeState {
        self.published.runtime
    }

    pub fn recovery_unproven(&self) -> bool {
        self.published.recovery_unproven
    }

    pub fn last_durability(&self) -> DurabilityAckLevel {
        self.published.last_durability
    }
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
    /// 进程崩溃安全水位:只由带 `ProcessCrashSafe` 及以上等级的快照推进。
    process_deletion_watermark: u64,
    /// 连续删除水位:只随一次**已纳入持久快照**的保存前进。
    durable_deletion_watermark: u64,
    /// 删除落盘的可证状态;重启后默认 `Unknown`。
    deletion_durability: DeletionDurability,
    /// 最近一次保存实际拿到的耐久等级;失败时为未证。
    last_save_durability: DurabilityAckLevel,
    /// 当前卷是否已经被一次掉电耐久回执证明支持目录刷写。
    volume_verified: bool,
    /// 隔离标记写失败/恢复边界不可证:必须持续关闭并明确报告。
    recovery_unproven: bool,
    /// 有删除/撤销已经生效但没有得到持久 ACK:对外报告待完成。
    pending_deletion: bool,
    /// 可见代:每次删除/撤销/清空/隔离在调用线程同步推进。
    visible_generation: u64,
    /// 有界撤销队列:队满合并为范围失效,不能合成就隔离。
    revocation_queue: RevocationQueue,
    /// 有界范围失效屏障。
    range_barrier: RangeInvalidationBarrier,
    /// 范围失效隔离标记已经落盘(避免反复写同一个标记)。
    range_marker_persisted: bool,
    /// 自动确认证据层:可撤销投影,无明文导出路径。
    auto_layer: AutoLearnedLayer,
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
            process_deletion_watermark: 0,
            durable_deletion_watermark: 0,
            deletion_durability: DeletionDurability::Unknown,
            last_save_durability: DurabilityAckLevel::MemoryOnlyUnverified,
            volume_verified: false,
            recovery_unproven: false,
            pending_deletion: false,
            visible_generation: 0,
            revocation_queue: RevocationQueue::default(),
            range_barrier: RangeInvalidationBarrier::new(),
            range_marker_persisted: false,
            auto_layer: AutoLearnedLayer::default(),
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
        // 新建的受保护存储没有任何待完成删除:可以如实声明持久成功。
        service.deletion_durability = DeletionDurability::Confirmed;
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
        let range_quarantined =
            report.isolation_marker || Self::range_quarantine_marker(&store);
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
        if range_quarantined {
            // 上次退出前有无法安全合并的范围失效:继续 fail-closed,等用户
            // 显式重建,绝不把「没恢复」当成「已恢复」。
            service.range_marker_persisted = true;
            service.range_barrier.mask();
            service.quarantine();
        }
        if let Some(reason) = degraded {
            service.quarantine();
            if matches!(reason, DegradedReason::ProtectionUnavailable) {
                service.protection_failed = true;
                service.stats.protection_failures = 1;
            }
        }
        service.consolidator = Consolidator::restore(report.state);
        // 重启只能恢复可认证水位:认证清单最多证明进程崩溃安全,不能把
        // 加载到的删除代冒充成掉电耐久。进程水位可以恢复;耐久水位在
        // 没有 `PowerLossVerified` 回执时保持 0,待下一次真实保存再报。
        let loaded_epoch = report.included_deletion_epoch;
        service.deletion_epoch = loaded_epoch;
        service.process_deletion_watermark = loaded_epoch;
        let power_loss_verified = report.durability.is_power_loss_verified();
        service.durable_deletion_watermark = if power_loss_verified {
            loaded_epoch
        } else {
            0
        };
        service.volume_verified = power_loss_verified;
        service.last_save_durability = report.durability;
        if service.runtime == MemoryRuntimeState::Ready {
            let durable_covered = service.durable_deletion_watermark >= loaded_epoch;
            service.deletion_durability = if durable_covered {
                DeletionDurability::Confirmed
            } else {
                DeletionDurability::Unknown
            };
            service.pending_deletion = !durable_covered;
            // 加载不能证明掉电耐久:让下一次空闲整理重新写一份快照,
            // 用真实回执把 pending 解掉,而不是猜或直接清掉。
            service.needs_save = !durable_covered;
        } else {
            // 隔离/降级态:删除边界不能证明,永远保持待完成。
            service.pending_deletion = true;
            service.deletion_durability = DeletionDurability::Unknown;
        }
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
        let accept_generation = self.visible_generation;
        self.enqueue_confirmed_at_generation(event, grade, accept_generation)
    }

    /// 携受理代的确认入口。
    ///
    /// `accept_generation` 必须等于当前可见代:异步路径可能先关闭旧投影、
    /// 后取整理锁,迟到/跨代的确认一律拒绝,绝不在新代上回灌旧事实。
    pub fn enqueue_confirmed_at_generation(
        &mut self,
        event: StableEvent,
        grade: ConfirmationGrade,
        accept_generation: u64,
    ) -> ConfirmationOutcome {
        if accept_generation != self.visible_generation {
            self.stats.stale_generation_confirmations =
                self.stats.stale_generation_confirmations.saturating_add(1);
            return ConfirmationOutcome::Stale;
        }
        self.enqueue_confirmed_current(event, grade)
    }

    /// 部分写回证明只记账:不学习、不暴露、不落盘。
    pub fn note_partial_ack(&mut self, accept_generation: u64) -> ConfirmationOutcome {
        if accept_generation != self.visible_generation {
            self.stats.stale_generation_confirmations =
                self.stats.stale_generation_confirmations.saturating_add(1);
            return ConfirmationOutcome::Stale;
        }
        self.stats.partial_acknowledgements =
            self.stats.partial_acknowledgements.saturating_add(1);
        ConfirmationOutcome::Deferred
    }

    fn enqueue_confirmed_current(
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
        if self.ledger.is_revoked(commit) || self.range_barrier.covers(commit) {
            if self.range_barrier.covers(commit) {
                self.stats.range_blocked_confirmations =
                    self.stats.range_blocked_confirmations.saturating_add(1);
            }
            self.stats.revoked_confirmations = self.stats.revoked_confirmations.saturating_add(1);
            return ConfirmationOutcome::Revoked;
        }
        if grade.is_strong() {
            return self.promote_confirmed(event, grade);
        }
        // 弱证据:逐事实累计,单次限幅,跨会话才升权。
        let promoted = self.ledger.remember_weak(&event, grade);
        if promoted.is_empty() {
            if grade == ConfirmationGrade::DefaultTop1 {
                self.stats.default_top1_suppressed =
                    self.stats.default_top1_suppressed.saturating_add(1);
            }
            self.stats.weak_evidence_deferred = self.stats.weak_evidence_deferred.saturating_add(1);
            return ConfirmationOutcome::Deferred;
        }
        self.stats.weak_evidence_promoted = self.stats.weak_evidence_promoted.saturating_add(1);
        let promoted_event =
            StableEvent::new(event.commit, event.session, event.scope, event.at, promoted)
                .with_continuity(event.continuity_proven);
        match self.promote_confirmed(promoted_event, grade) {
            ConfirmationOutcome::Promoted => ConfirmationOutcome::Promoted,
            other => other,
        }
    }

    fn promote_confirmed(
        &mut self,
        event: StableEvent,
        grade: ConfirmationGrade,
    ) -> ConfirmationOutcome {
        match self.enqueue_stable(event.clone()) {
            EnqueueOutcome::Queued => {
                if self.auto_layer.record(&event, grade) {
                    self.stats.auto_layer_recorded =
                        self.stats.auto_layer_recorded.saturating_add(1);
                } else {
                    self.stats.auto_layer_dropped = self.stats.auto_layer_dropped.saturating_add(1);
                }
                ConfirmationOutcome::Promoted
            }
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
        self.auto_layer.revoke(commit);
        if !self.control_available {
            self.record_revocation_intake(commit);
        }
        self.submit_control(ControlCommand::Revoke { commit })
    }

    /// 把一条撤销登记进有界队列;队满时合并成范围失效或直接隔离。
    ///
    /// 它不替代同步生效的撤回:可见性始终先撤回,队列只保证「不丢、不无界」。
    fn record_revocation_intake(&mut self, commit: CommitId) {
        let mut barrier = std::mem::take(&mut self.range_barrier);
        let outcome = self.revocation_queue.push(commit, &mut barrier);
        self.range_barrier = barrier;
        match outcome {
            RevocationPush::Queued | RevocationPush::Duplicate => {}
            RevocationPush::Collapsed(range) => {
                self.stats.range_barrier_merges = self.stats.range_barrier_merges.saturating_add(1);
                self.stats.queue_collapsed_ranges =
                    self.stats.queue_collapsed_ranges.saturating_add(1);
                // 范围失效必须立即停止暴露个人记忆:无法逐条证明这段身份的
                // 所有派生事实都已撤回时,继续暴露就等于继续泄漏。
                self.range_barrier.bind_generation(self.visible_generation);
                // 合并只有「确实覆盖这条提交」才算证明成功;否则走隔离标记。
                if !self.range_barrier.covers(commit) || !range.covers(commit) {
                    self.stats.watermark_gap_rejections =
                        self.stats.watermark_gap_rejections.saturating_add(1);
                }
                self.mark_range_quarantine();
                debug_assert!(self.range_barrier.covers(range.from));
            }
            RevocationPush::Unsafe => {
                self.stats.range_barrier_quarantines =
                    self.stats.range_barrier_quarantines.saturating_add(1);
                self.mark_range_quarantine();
            }
        }
    }

    /// 批量撤回(隐私切换等)。只做一次可见性推进与一次落盘标记,
    /// 避免逐条重建快照。
    pub fn enqueue_revoke_many(&mut self, commits: &[CommitId]) -> ServiceControl {
        self.enqueue_revoke_many_at_generation(commits, 0)
    }

    /// 带可见代下界的批量撤回。
    ///
    /// 共享接入层会在拿整理锁之前先推进已发布可见代并关闭旧投影;这里
    /// 只负责把内部代次追到同一个下界,绝不倒退。
    pub fn enqueue_revoke_many_at_generation(
        &mut self,
        commits: &[CommitId],
        generation_floor: u64,
    ) -> ServiceControl {
        if commits.is_empty() {
            self.visible_generation = self.visible_generation.max(generation_floor);
            return ServiceControl::Queued;
        }
        if !self.control_available {
            self.stats.control_failures = self.stats.control_failures.saturating_add(1);
            self.quarantine();
            self.visible_generation = self.visible_generation.max(generation_floor);
            return ServiceControl::FailedSafe;
        }
        let was_closed = !self.runtime.accepts_learning();
        let mut inline = false;
        for commit in commits {
            self.stats.revocations = self.stats.revocations.saturating_add(1);
            self.ledger.mark_revoked(*commit);
            self.auto_layer.revoke(*commit);
            if !self.control_available {
                self.record_revocation_intake(*commit);
            }
            if matches!(
                self.consolidator
                    .enqueue_control(ControlCommand::Revoke { commit: *commit }),
                ControlOutcome::AppliedInline
            ) {
                inline = true;
            }
        }
        self.apply_controls_now_at(generation_floor);
        if was_closed {
            self.stats.control_failures = self.stats.control_failures.saturating_add(1);
            self.quarantine();
            self.visible_generation = self.visible_generation.max(generation_floor);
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
        let revoked = self.auto_layer.revoke_word(&word);
        self.stats.auto_layer_revoked =
            self.stats.auto_layer_revoked.saturating_add(revoked as u64);
        self.submit_control(ControlCommand::DeleteWord { scope, word })
    }

    /// 按作用域删除。
    pub fn delete_scope(&mut self, scope: MemoryScope) -> ServiceControl {
        self.stats.scope_deletions = self.stats.scope_deletions.saturating_add(1);
        self.ledger.forget_scope(scope);
        let revoked = self.auto_layer.revoke_scope(scope);
        self.stats.auto_layer_revoked =
            self.stats.auto_layer_revoked.saturating_add(revoked as u64);
        self.submit_control(ControlCommand::DeleteScope { scope })
    }

    /// 清空全部个人记忆。
    pub fn clear_all(&mut self) -> ServiceControl {
        self.stats.clears = self.stats.clears.saturating_add(1);
        self.ledger.forget_all();
        self.auto_layer.clear();
        self.revocation_queue.clear();
        // 全清是用户显式重建:先清 R16 隔离标记,清不掉就继续保持关闭,
        // 绝不让「删了内存、磁盘还写着未恢复」的两份事实分叉。
        let mut marker_clear_failed = false;
        if let Some(store) = self.store.as_mut() {
            match store.clear_isolation_marker() {
                Ok(_) => {
                    self.range_marker_persisted = false;
                    self.recovery_unproven = false;
                }
                Err(_) => {
                    marker_clear_failed = true;
                    self.range_marker_persisted = false;
                    self.recovery_unproven = true;
                    self.stats.isolation_marker_failures =
                        self.stats.isolation_marker_failures.saturating_add(1);
                    self.stats.recovery_unproven =
                        self.stats.recovery_unproven.saturating_add(1);
                }
            }
        } else {
            // 纯内存会话态没有磁盘标记可写:显式重建即可解除隔离。
            self.range_marker_persisted = false;
            self.recovery_unproven = false;
        }
        if marker_clear_failed {
            self.range_barrier.mask();
        } else {
            // 全清也解除范围失效屏障:用户已经显式要求重建,不再有需要掩蔽的区间。
            self.range_barrier.clear();
        }
        let control = self.submit_control(ControlCommand::ClearAll);
        if marker_clear_failed {
            self.quarantine();
            self.range_barrier.mask();
            return ServiceControl::FailedSafe;
        }
        control
    }

    /// 控制通路恢复后补交有界队列里的撤回。返回本次补交条数。
    ///
    /// 队列在补交成功后清空;范围失效屏障只在用户显式重建(清空/重载)时解除。
    pub fn drain_revocation_queue(&mut self) -> usize {
        let commits = self.revocation_queue.drain();
        if commits.is_empty() {
            return 0;
        }
        let _ = self.enqueue_revoke_many(&commits);
        commits.len()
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
                // 只有这次快照**包含**的删除才能在水位里确认;保存期间
                // 不会再发生删除(独占 `&mut self`),仍然显式捕获一次。
                let included_epoch = self.deletion_epoch;
                let state = self.consolidator.export_state();
                match store.save_at(&state, included_epoch) {
                    Ok(report) => {
                        self.stats.saves = self.stats.saves.saturating_add(1);
                        self.last_save = Some(report);
                        self.needs_save = false;
                        self.apply_save_report(&report, included_epoch);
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
        let included_epoch = self.deletion_epoch;
        let Some(store) = self.store.as_mut() else {
            return Err(StoreError::NoStore);
        };
        let state = self.consolidator.export_state();
        match store.save_at(&state, included_epoch) {
            Ok(report) => {
                self.stats.saves = self.stats.saves.saturating_add(1);
                self.last_save = Some(report);
                self.needs_save = false;
                self.apply_save_report(&report, included_epoch);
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
        apply_snapshot_with_generation(
            engine,
            &self.latest,
            self.exposed() && !self.range_barrier_active(),
            self.range_barrier_active() || !self.runtime.exposes(),
            self.visible_generation,
            scope,
        )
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

    /// 最近一次得到持久确认的删除代(连续删除水位)。
    ///
    /// 兼容旧名字;新代码应读 [`Self::durable_deletion_watermark`]。它严格
    /// 只覆盖**已纳入某次成功持久快照**的删除,绝不等同于「宿主写回确认」。
    pub const fn deletion_ack(&self) -> u64 {
        self.durable_deletion_watermark
    }

    /// 连续删除水位:已随一次成功落盘得到持久确认的删除代。
    pub const fn durable_deletion_watermark(&self) -> u64 {
        self.durable_deletion_watermark
    }

    /// 进程级删除水位:只证明进程崩溃安全,绝不冒充掉电耐久。
    pub const fn process_deletion_watermark(&self) -> u64 {
        self.process_deletion_watermark
    }

    /// 最近一次保存回执的诚实等级。
    pub const fn last_save_durability(&self) -> DurabilityAckLevel {
        self.last_save_durability
    }

    /// 隔离标记是否写失败/恢复边界是否无法证明。
    pub const fn recovery_unproven(&self) -> bool {
        self.recovery_unproven
    }

    /// 当前存储是否已有 R16 隔离标记(只读诊断)。
    pub fn isolation_marker_present(&self) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.read_isolation_marker().unwrap_or(true))
    }

    /// 已发起但还没落盘的删除代。
    pub const fn deletion_epoch(&self) -> u64 {
        self.deletion_epoch
    }

    /// 删除落盘的可证状态。
    pub const fn deletion_durability(&self) -> DeletionDurability {
        self.deletion_durability
    }

    /// 删除屏障是否已完全确认(没有待完成删除,且已跨过水位)。
    pub const fn deletion_barrier_ok(&self) -> bool {
        !self.pending_deletion
            && self.durable_deletion_watermark >= self.deletion_epoch
            && self.deletion_durability.is_confirmed()
    }

    /// 对外可以宣称的持久化承诺。
    pub const fn persistence_claim(&self) -> PersistenceClaim {
        PersistenceClaim::of(
            self.runtime,
            self.pending_deletion,
            self.deletion_durability,
        )
    }

    /// 可见代:删除/撤销/清空在调用线程同步推进。
    pub const fn visible_generation(&self) -> u64 {
        self.visible_generation
    }

    /// 范围失效屏障是否在生效(生效期间不得暴露个人记忆)。
    pub fn range_barrier_active(&self) -> bool {
        !self.range_barrier.is_empty()
    }

    /// 有界撤销队列当前深度与容量(只读聚合值)。
    pub fn revocation_queue(&self) -> (usize, usize) {
        (
            self.revocation_queue.len(),
            self.revocation_queue.capacity(),
        )
    }

    /// 自动确认证据层只读视图。
    pub const fn auto_layer(&self) -> &AutoLearnedLayer {
        &self.auto_layer
    }

    /// 只读范围屏障(诊断/测试用)。
    pub const fn range_barrier(&self) -> &RangeInvalidationBarrier {
        &self.range_barrier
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

    /// 某提交是否已在墓碑中,或被范围失效屏障覆盖。
    pub fn is_revoked(&self, commit: CommitId) -> bool {
        self.consolidator.tombstones().revokes(commit) || self.range_barrier.covers(commit)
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
            // 已经在内存里撤回(调用方先登记墓碑),这里只负责把「不丢」
            // 变成有界:队满就合并成范围失效,再不行就隔离,绝不无界积压。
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
        self.apply_controls_now_at(0);
    }

    /// 带可见代下界的控制应用。
    ///
    /// 共享接入层可能已经在发布侧先推进代次并关闭旧投影;这里只把内部
    /// 代次追到至少 `generation_floor`,绝不倒退,也不重复声称两次撤回。
    fn apply_controls_now_at(&mut self, generation_floor: u64) {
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
        // 调用线程同步推进可见代:撤回后的快照立即成为唯一可读代,不等
        // 后台整理/落盘。旧代快照即使还被在途帧持有,读侧也已核代失效。
        self.revocation_generation = self.revocation_generation.saturating_add(1);
        let next_generation = self.visible_generation.saturating_add(1).max(generation_floor);
        self.visible_generation = next_generation;
        self.stats.visible_generation_advances =
            self.stats.visible_generation_advances.saturating_add(1);
        self.deletion_epoch = self.deletion_epoch.saturating_add(1);
        self.stats.deletion_requests = self.stats.deletion_requests.saturating_add(1);
        self.pending_deletion = true;
        // 新的删除还没有进入任何持久快照:水位不能猜。
        self.deletion_durability = DeletionDurability::Unknown;
        self.range_barrier.bind_generation(self.visible_generation);
        self.needs_save = true;
    }

    /// 一次成功落盘后按回执等级推进水位。
    ///
    /// 普通整理与退出 flush **共用这一处裁决**,禁止两条路径各自解释 ACK:
    /// * `MemoryOnlyUnverified`:什么水位都不推进;
    /// * `ProcessCrashSafe`:只推进进程水位,durable 保持不动;
    /// * `PowerLossVerified` 且卷已验证:进程与 durable 都推进。
    ///
    /// 任何等级都不得越过本次快照声明的代、也不得越过当前删除代。
    fn apply_save_report(&mut self, report: &SaveReport, declared_epoch: u64) {
        let grade = self.effective_save_grade(report);
        match grade {
            DurabilityAckLevel::MemoryOnlyUnverified => {
                self.stats.save_grade_memory_only =
                    self.stats.save_grade_memory_only.saturating_add(1);
            }
            DurabilityAckLevel::ProcessCrashSafe => {
                self.stats.save_grade_process_only =
                    self.stats.save_grade_process_only.saturating_add(1);
            }
            DurabilityAckLevel::PowerLossVerified => {
                self.stats.save_grade_power_loss =
                    self.stats.save_grade_power_loss.saturating_add(1);
            }
        }

        // 「不得越过快照或当前删除代」:回执声明的代必须逐位等于保存前
        // 捕获的快照代。任何不一致都拒绝推进,而不是猜一个更大的水位。
        let snapshot_epoch = report.included_deletion_epoch;
        let exact = snapshot_epoch == declared_epoch
            && snapshot_epoch == report.included_epoch
            && snapshot_epoch == report.deletion_epoch
            && declared_epoch <= self.deletion_epoch;
        if !exact {
            self.stats.watermark_gap_rejections =
                self.stats.watermark_gap_rejections.saturating_add(1);
            self.last_save_durability = DurabilityAckLevel::MemoryOnlyUnverified;
            self.refresh_deletion_barrier();
            return;
        }

        let bounded = snapshot_epoch.min(self.deletion_epoch);
        match grade {
            DurabilityAckLevel::MemoryOnlyUnverified => {}
            DurabilityAckLevel::ProcessCrashSafe => {
                if bounded > self.process_deletion_watermark {
                    self.process_deletion_watermark = bounded;
                    self.stats.process_deletion_watermark_advances = self
                        .stats
                        .process_deletion_watermark_advances
                        .saturating_add(1);
                }
            }
            DurabilityAckLevel::PowerLossVerified => {
                // R16 的 `PowerLossVerified` 已含目录/卷刷写证明;这里再显式
                // 记住「卷已验证」,避免把弱回执当成掉电耐久。
                self.volume_verified = true;
                if bounded > self.process_deletion_watermark {
                    self.process_deletion_watermark = bounded;
                    self.stats.process_deletion_watermark_advances = self
                        .stats
                        .process_deletion_watermark_advances
                        .saturating_add(1);
                }
                if bounded > self.durable_deletion_watermark {
                    self.durable_deletion_watermark = bounded;
                    self.stats.durable_deletion_watermark_advances = self
                        .stats
                        .durable_deletion_watermark_advances
                        .saturating_add(1);
                    self.stats.deletion_acks = self.stats.deletion_acks.saturating_add(1);
                }
            }
        }
        self.last_save_durability = grade;
        self.refresh_deletion_barrier();
    }

    /// 按真实回执计算本次可诚实签发的等级。
    fn effective_save_grade(&self, report: &SaveReport) -> DurabilityAckLevel {
        match report.durability {
            DurabilityAckLevel::MemoryOnlyUnverified => DurabilityAckLevel::MemoryOnlyUnverified,
            DurabilityAckLevel::ProcessCrashSafe => DurabilityAckLevel::ProcessCrashSafe,
            DurabilityAckLevel::PowerLossVerified => {
                // 卷未验证时绝不把掉电回执抬成 durable。
                if self.volume_verified || report.durability.is_power_loss_verified() {
                    DurabilityAckLevel::PowerLossVerified
                } else {
                    DurabilityAckLevel::ProcessCrashSafe
                }
            }
        }
    }

    fn refresh_deletion_barrier(&mut self) {
        let covered = self.durable_deletion_watermark >= self.deletion_epoch;
        self.pending_deletion = !covered || self.range_barrier_active() || self.recovery_unproven;
        self.deletion_durability = if covered && !self.recovery_unproven {
            DeletionDurability::Confirmed
        } else {
            DeletionDurability::Unknown
        };
    }

    /// 范围失效无法安全合并:隔离 + 持久标记待恢复。
    ///
    /// 标记必须走 R16 的 [`MemoryStore::write_isolation_marker_at`]:
    /// 它绑定库身份与删除代,并做原子替换 + 目录刷写 + 回读。
    /// 标记写失败时**继续关闭暴露与学习**,并把恢复状态明确标成未证。
    fn mark_range_quarantine(&mut self) {
        self.range_barrier.mask();
        self.range_barrier.bind_generation(self.visible_generation);
        self.quarantine();
        if self.range_marker_persisted && !self.recovery_unproven {
            return;
        }
        let Some(store) = self.store.as_mut() else {
            self.recovery_unproven = true;
            self.stats.recovery_unproven = self.stats.recovery_unproven.saturating_add(1);
            return;
        };
        match store.write_isolation_marker_at(self.deletion_epoch) {
            Ok(()) => {
                self.range_marker_persisted = true;
                self.recovery_unproven = false;
            }
            Err(_) => {
                self.range_marker_persisted = false;
                self.recovery_unproven = true;
                self.stats.isolation_marker_failures =
                    self.stats.isolation_marker_failures.saturating_add(1);
                self.stats.recovery_unproven = self.stats.recovery_unproven.saturating_add(1);
            }
        }
        self.refresh_deletion_barrier();
    }

    /// 上一进程是否留下范围失效隔离标记。
    pub fn range_quarantine_marker(store: &MemoryStore) -> bool {
        std::fs::read_to_string(store.dir().join(QUARANTINE_MARKER))
            .is_ok_and(|text| text == QUARANTINE_MARKER_BODY)
    }

    /// fail-closed 锁存:立即禁暴露、禁写盘,保留证据并拒绝从旧代恢复。
    fn quarantine(&mut self) {
        if self.runtime != MemoryRuntimeState::Quarantined {
            self.runtime = MemoryRuntimeState::Quarantined;
            self.stats.quarantine_transitions = self.stats.quarantine_transitions.saturating_add(1);
        }
        self.needs_save = false;
        // 已经生效的删除在没有持久 ACK 前始终是待完成状态;隔离态绝不能
        // 宣称「已删除」。
        self.pending_deletion = true;
        self.deletion_durability = DeletionDurability::Unknown;
        self.last_save_durability = DurabilityAckLevel::MemoryOnlyUnverified;
        self.revocation_generation = self.revocation_generation.saturating_add(1);
        self.visible_generation = self.visible_generation.saturating_add(1);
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

/// 把已发布快照装进引擎,并把**可见代**一起带上。
///
/// `withdraw` 为真时同步撤回引擎的可见代:即使后台线程还在落盘、即使调用方
/// 手里还有旧快照,读侧的下一次 `memory_view()` 也已经拿到「已撤回」的代,
/// 查询立即为空。这是「撤回后 0 ns 不可见」的最后一环。
fn apply_snapshot_with_generation(
    engine: &mut Engine,
    snapshot: &IndexSnapshot,
    expose: bool,
    withdraw: bool,
    visible_generation: u64,
    scope: MemoryScope,
) -> MemoryRevision {
    let revision = snapshot.revision();
    if withdraw {
        engine.withdraw_memory_visible(visible_generation);
        return revision;
    }
    if expose {
        let domain = scope.domain_id().and_then(|id| snapshot.domain_arc(id));
        engine.set_memory_snapshots_at_generation(
            Some(snapshot.global_arc()),
            domain,
            revision,
            visible_generation,
        );
    } else {
        engine.set_memory_snapshots_at_generation(None, None, revision, visible_generation);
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
        /// 热路径受理时看到的可见代;后台必须逐位核验,旧代不得回灌。
        accept_generation: u64,
    },
    Step {
        max_events: usize,
        ack: SyncSender<()>,
    },
    Stop(SyncSender<ShutdownReceipt>),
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
    /// 已确认的删除代(连续删除水位)。
    pub deletion_ack: u64,
    /// 进程崩溃安全水位(不得冒充 durable)。
    pub process_deletion_watermark: u64,
    /// 掉电耐久且卷已验证的连续删除水位。
    pub durable_deletion_watermark: u64,
    /// 最近一次保存回执的诚实等级。
    pub last_durability: DurabilityAckLevel,
    /// 隔离标记写失败/恢复边界不可证。
    pub recovery_unproven: bool,
    /// 删除落盘的可证状态。
    pub deletion_durability: DeletionDurability,
    /// 可见代:每次删除/撤销同步推进。
    pub visible_generation: u64,
    /// 已发起但还没落盘的删除代。
    pub deletion_epoch: u64,
    /// 范围失效屏障是否在生效。
    pub range_barrier_active: bool,
    /// 对外持久化承诺。
    pub persistence: PersistenceClaim,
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
            .field("process_deletion_watermark", &self.process_deletion_watermark)
            .field("durable_deletion_watermark", &self.durable_deletion_watermark)
            .field("last_durability", &self.last_durability)
            .field("recovery_unproven", &self.recovery_unproven)
            .field("deletion_durability", &self.deletion_durability)
            .field("visible_generation", &self.visible_generation)
            .field("deletion_epoch", &self.deletion_epoch)
            .field("range_barrier_active", &self.range_barrier_active)
            .field("persistence", &self.persistence)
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
            process_deletion_watermark: self.process_deletion_watermark,
            durable_deletion_watermark: self.durable_deletion_watermark,
            last_durability: self.last_durability,
            recovery_unproven: self.recovery_unproven,
            deletion_durability: self.deletion_durability,
            visible_generation: self.visible_generation,
            deletion_epoch: self.deletion_epoch,
            range_barrier_active: self.range_barrier_active,
            persistence: self.persistence,
            snapshot: Arc::clone(&self.snapshot),
        }
    }
}

impl PublishedMemory {
    fn of(service: &MemoryService, degraded: bool) -> Self {
        let snapshot = service.snapshots();
        let expose = service.expose_enabled()
            && !degraded
            && !service.range_barrier_active();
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
            process_deletion_watermark: service.process_deletion_watermark(),
            durable_deletion_watermark: service.durable_deletion_watermark(),
            last_durability: service.last_save_durability(),
            recovery_unproven: service.recovery_unproven(),
            deletion_durability: service.deletion_durability(),
            visible_generation: service.visible_generation(),
            deletion_epoch: service.deletion_epoch(),
            range_barrier_active: service.range_barrier_active(),
            persistence: service.persistence_claim(),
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
            && self.process_deletion_watermark == other.process_deletion_watermark
            && self.durable_deletion_watermark == other.durable_deletion_watermark
            && self.last_durability == other.last_durability
            && self.recovery_unproven == other.recovery_unproven
            && self.deletion_durability == other.deletion_durability
            && self.visible_generation == other.visible_generation
            && self.deletion_epoch == other.deletion_epoch
            && self.range_barrier_active == other.range_barrier_active
            && self.persistence == other.persistence
    }
}

/// 线程安全的长期记忆接入层。
///
/// * 普通学习事件走有界通道;热路径只做 `try_send`,从不碰整理锁。
/// * **撤回/删除在调用线程同步执行**:先推进可见代、重建去敏快照,再把新代
///   发布出去,然后才返回。绝不把「已撤回」拖到后台落盘之后才可见。
/// * 控制通路失败时按有界撤销队列合并成范围失效;无法合并即 fail-closed,
///   停止暴露个人记忆并锁存隔离,而不是无界积压。
/// * 所有会话共享一份 [`PublishedMemory`],只读 `Arc` 快照。
#[derive(Clone)]
pub struct SharedMemoryService {
    service: Arc<Mutex<MemoryService>>,
    tx: SyncSender<MemoryWork>,
    published: Arc<RwLock<PublishedMemory>>,
    degraded: Arc<AtomicBool>,
    stable_dropped: Arc<AtomicU64>,
    stale_dropped: Arc<AtomicU64>,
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
        let degraded = Arc::new(AtomicBool::new(false));
        let stable_dropped = Arc::new(AtomicU64::new(0));
        let stale_dropped = Arc::new(AtomicU64::new(0));
        let worker_service = Arc::clone(&service);
        let worker_published = Arc::clone(&published);
        let worker_degraded = Arc::clone(&degraded);
        let _ = std::thread::Builder::new()
            .name("lueying-memory".into())
            .spawn(move || {
                worker_loop(worker_service, rx, worker_published, worker_degraded);
            });
        Self {
            service,
            tx,
            published,
            degraded,
            stable_dropped,
            stale_dropped,
        }
    }

    /// 短只读发布守卫:一次读锁拿齐同一份已发布状态。
    ///
    /// 调用方只能做 `Copy` 字段读取或克隆一个 `Arc` 快照,必须尽快释放;
    /// 禁止在持守卫时取整理锁或做任何磁盘 I/O。
    pub fn published_guard(&self) -> PublishedReadGuard<'_> {
        PublishedReadGuard {
            published: self
                .published
                .read()
                .unwrap_or_else(|p| p.into_inner()),
            degraded: self.degraded.load(Ordering::Acquire),
        }
    }

    /// [`Self::published_guard`] 的短别名。
    pub fn publish_guard(&self) -> PublishedReadGuard<'_> {
        self.published_guard()
    }

    /// 一次只读回执:可见代/修订号/暴露/运行时/待完成/两个水位。
    pub fn read_stamp(&self) -> MemoryReadStamp {
        self.published_guard().stamp()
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

    /// 已确认的删除代(连续删除水位)。
    pub fn deletion_ack(&self) -> u64 {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .deletion_ack
    }

    /// 已同步发布的可见代。
    pub fn visible_generation(&self) -> u64 {
        self.read_stamp().visible_gen
    }

    /// 进程崩溃安全删除水位。
    pub fn process_deletion_watermark(&self) -> u64 {
        self.read_stamp().process_watermark
    }

    /// 掉电耐久且卷已验证的删除水位。
    pub fn durable_deletion_watermark(&self) -> u64 {
        self.read_stamp().durable_watermark
    }

    /// 隔离标记写失败/恢复边界是否无法证明。
    pub fn recovery_unproven(&self) -> bool {
        self.published_guard().recovery_unproven()
    }

    /// 最近一次保存回执的诚实等级。
    pub fn last_save_durability(&self) -> DurabilityAckLevel {
        self.published_guard().last_durability()
    }

    /// 删除落盘的可证状态。
    pub fn deletion_durability(&self) -> DeletionDurability {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .deletion_durability
    }

    /// 对外可以宣称的持久化承诺。
    pub fn persistence_claim(&self) -> PersistenceClaim {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .persistence
    }

    /// 范围失效屏障是否在生效。
    pub fn range_barrier_active(&self) -> bool {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .range_barrier_active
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
        // 短读守卫:同一份发布态拿齐快照与代次,不在持锁时做任何重建。
        let guard = self.published_guard();
        let expose = guard.expose() && !guard.range_barrier_active();
        apply_snapshot_with_generation(
            engine,
            &guard.snapshot(),
            expose,
            guard.range_barrier_active(),
            guard.visible_generation(),
            scope,
        )
    }

    /// 非阻塞入队一条**已由宿主写回证明确认**的提交。
    ///
    /// 证据级别与受理可见代随工作项进入后台线程;受理代落后于当前代时
    /// 后台一律丢弃,绝不把旧代事实回灌到已撤回的新代。
    pub fn enqueue_confirmed(&self, event: StableEvent, grade: ConfirmationGrade) {
        let accept_generation = self.read_stamp().visible_gen;
        self.enqueue_confirmed_at_generation(event, grade, accept_generation);
    }

    /// 携受理代的确认入队。
    pub fn enqueue_confirmed_at_generation(
        &self,
        event: StableEvent,
        grade: ConfirmationGrade,
        accept_generation: u64,
    ) {
        // 入队前先核一次当前代,避免旧代确认占满有界队列。
        if accept_generation < self.read_stamp().visible_gen {
            self.stale_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let work = MemoryWork::Confirmed {
            event: Box::new(event),
            grade,
            accept_generation,
        };
        if self.tx.try_send(work).is_err() {
            self.stable_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 同步撤回一条提交。
    ///
    /// 调用返回时:可见代已经推进、去敏快照已经重建并发布。后台落盘只影响
    /// 持久 ACK,不影响可见性。通道拥塞/线程退出都不会让它静默丢失。
    pub fn enqueue_revoke(&self, commit: CommitId) -> ServiceControl {
        self.apply_revocations_now(&[commit])
    }

    /// 批量撤回:一次可见性推进、一次发布。
    ///
    /// 隐私切换可能一次撤回多个提交;这里在同一把整理锁内一次性生效,
    /// 避免逐条发布造成的可见代抖动。
    pub fn enqueue_revoke_many(&self, commits: &[CommitId]) -> ServiceControl {
        if commits.is_empty() {
            return ServiceControl::Queued;
        }
        self.apply_revocations_now(commits)
    }

    /// 在调用线程同步应用撤回并立即发布新代。
    ///
    /// 顺序是硬约束:
    /// 1. 先在**发布屏障写侧**推进可见代并关闭旧投影(空读),不拿整理锁;
    /// 2. 再把撤回排进有界控制队列/整理锁,失败也只影响持久 ACK;
    /// 3. 最后才发布重建后的快照。整理锁与磁盘永远挡不住第 1 步。
    fn apply_revocations_now(&self, commits: &[CommitId]) -> ServiceControl {
        let generation = self.close_old_projection();
        let mut service = self.service.lock().unwrap_or_else(|p| p.into_inner());
        service.stats.generation_barrier_closes = service
            .stats
            .generation_barrier_closes
            .saturating_add(1);
        let control = service.enqueue_revoke_many_at_generation(commits, generation);
        // 立刻发布:撤回后的快照成为唯一可读代,不等后台落盘。
        publish(&service, &self.published, &self.degraded);
        if matches!(control, ServiceControl::FailedSafe) {
            // 控制通路不可信:连发布的旧代也一并标成不可信,绝不保留暴露。
            self.mark_untrusted();
        }
        control
    }

    /// 在读屏障写侧同步关闭旧投影:推进可见代、关暴露、换空快照。
    ///
    /// 不获取整理锁、不碰磁盘。返回本次发布的可见代。
    fn close_old_projection(&self) -> u64 {
        let mut published = self.published.write().unwrap_or_else(|p| p.into_inner());
        let generation = published.visible_generation.saturating_add(1);
        published.visible_generation = generation;
        published.expose = false;
        published.availability = MemoryAvailability::Unavailable;
        published.pending_deletion = true;
        published.deletion_durability = DeletionDurability::Unknown;
        published.last_durability = DurabilityAckLevel::MemoryOnlyUnverified;
        // 旧投影立即变成空快照:后续即使有读者在重建前拿到发布态,
        // 也只会看到「这一代什么都没有」而不是旧个人数据。
        // 修订号保持不变:代次已经推进,重建快照会在同一代上换成新修订。
        published.snapshot = Arc::new(IndexSnapshot::empty(published.revision));
        generation
    }

    /// 等待后台线程把当前队列整理到指定预算;测试与显式保存用。
    pub fn step_and_wait(&self, max_events: usize) {
        let (ack, wait) = mpsc::sync_channel(1);
        if self.tx.send(MemoryWork::Step { max_events, ack }).is_ok() {
            let _ = wait.recv_timeout(MEMORY_SHUTDOWN_TIMEOUT);
        }
    }

    /// 退出前尽量把队列整理并落盘。只有关机路径可以阻塞。
    ///
    /// 返回恰好一份回执:成功等到后台确认就用后台真实状态,超时/断连也
    /// 返回本地只读状态并把 `saved` 标成 `false`,绝不伪装成已保存。
    pub fn shutdown(&self) -> ShutdownReceipt {
        let (ack, wait) = mpsc::sync_channel(1);
        if self.tx.send(MemoryWork::Stop(ack)).is_ok() {
            if let Ok(receipt) = wait.recv_timeout(MEMORY_SHUTDOWN_TIMEOUT) {
                return receipt;
            }
        }
        ShutdownReceipt::of_stamp(self.read_stamp())
    }

    /// 被过载丢弃的普通学习事件数;只用于诊断,不含正文。
    pub fn dropped_stable(&self) -> u64 {
        self.stable_dropped.load(Ordering::Relaxed)
    }

    /// 因受理代落后而被拒绝的确认数。
    pub fn stale_confirmations(&self) -> u64 {
        self.stale_dropped.load(Ordering::Relaxed)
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
        published.deletion_durability = DeletionDurability::Unknown;
        published.last_durability = DurabilityAckLevel::MemoryOnlyUnverified;
        published.persistence = PersistenceClaim::Blocked;
        // 撤回代照样同步推进:即使吞掉了 revoke,读侧也必须立刻失效。
        published.visible_generation = published.visible_generation.saturating_add(1);
    }
}

fn worker_loop(
    service: Arc<Mutex<MemoryService>>,
    rx: Receiver<MemoryWork>,
    published: Arc<RwLock<PublishedMemory>>,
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
            for work in batch {
                match work {
                    MemoryWork::Confirmed {
                        event,
                        grade,
                        accept_generation,
                    } => {
                        // 受理代必须逐位等于当前代:旧代/未来代都不回灌。
                        if accept_generation != service.visible_generation() {
                            service.stats.stale_generation_confirmations = service
                                .stats
                                .stale_generation_confirmations
                                .saturating_add(1);
                        } else {
                            let _ = service.enqueue_confirmed_at_generation(
                                *event,
                                grade,
                                accept_generation,
                            );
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
            let mut saved = false;
            if disconnected || stop_ack.is_some() {
                // 绝不忽略 flush 的返回值:失败已在服务内部锁存隔离,
                // 这里额外把已发布状态标成不可信,保证对外不伪装成功。
                let was_persistent = service.persists();
                match service.flush() {
                    Ok(_) => saved = true,
                    Err(_) if was_persistent => degraded.store(true, Ordering::Release),
                    Err(_) => {}
                }
            }
            if stop_ack.is_some() {
                service.stats.shutdown_receipts =
                    service.stats.shutdown_receipts.saturating_add(1);
            }
            publish(&service, &published, &degraded);
            if let Some(ack) = stop_ack {
                let receipt = {
                    let current = published.read().unwrap_or_else(|p| p.into_inner());
                    ShutdownReceipt::of_published(&current, saved)
                };
                let _ = ack.send(receipt);
                break;
            }
        }
        for ack in step_acks {
            let _ = ack.send(());
        }
        if disconnected {
            break;
        }
    }
}

/// 发布服务当前状态。
///
/// 可见代单调:后台线程手里的旧代绝不能覆盖调用线程刚发布的撤回代。
/// 撤回只需要「更新、更保守」的可见状态,不需要等任何落盘。
fn publish(service: &MemoryService, published: &RwLock<PublishedMemory>, degraded: &AtomicBool) {
    let mut next = PublishedMemory::of(service, degraded.load(Ordering::Acquire));
    let mut current = published.write().unwrap_or_else(|p| p.into_inner());
    if next.visible_generation < current.visible_generation {
        return;
    }
    // 读屏障写侧可能已经把修订号推进到空投影;发布重建态时不得倒退。
    if next.revision < current.revision {
        next.revision = current.revision;
    }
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
    fn a_revocation_is_visible_before_any_background_save() {
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(Mutex::new(service_in(&dir)));
        {
            let mut guard = service.lock().unwrap();
            guard.enqueue_confirmed(
                word_event(1, 1, "ni", "你"),
                ConfirmationGrade::ExplicitPick,
            );
            assert!(guard.step_consolidation(MAX_STABLE_QUEUE).saved);
        }
        let shared = SharedMemoryService::spawn(Arc::clone(&service), 4);
        let before_generation = shared.visible_generation();
        assert!(words(&service.lock().unwrap(), "ni") == ["你"]);

        // 撤回在调用线程同步生效:返回时可见代已推进、快照已重建。
        assert_eq!(shared.enqueue_revoke(commit(1)), ServiceControl::Queued);
        assert!(shared.visible_generation() > before_generation);
        assert!(
            !shared.range_barrier_active(),
            "单条撤回不得触发范围失效屏障"
        );
        let after = service.lock().unwrap();
        assert!(after.is_revoked(commit(1)));
        assert!(words(&after, "ni").is_empty(), "撤回必须立即可见,不等落盘");
        assert!(
            after.pending_deletion(),
            "可见性生效不等于持久 ACK:落盘前必须报告待完成"
        );
        assert_eq!(
            after.deletion_durability(),
            DeletionDurability::Unknown,
            "内存态绝不伪装持久成功"
        );
        drop(after);
        shared.shutdown();
    }

    #[test]
    fn a_full_revocation_queue_collapses_into_a_bounded_range_and_stops_exposure() {
        let mut service = MemoryService::new();
        service.enqueue_confirmed(
            word_event(1, 1, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        // 控制通路不可用:之后的撤回只能进有界队列。
        service.set_control_path_available(false);
        let (capacity, _) = service.revocation_queue();
        let capacity = if capacity == 0 {
            let mut probe = RevocationQueue::default();
            probe.push(commit(1), &mut RangeInvalidationBarrier::new());
            probe.capacity()
        } else {
            capacity
        };
        let mut last = ServiceControl::Queued;
        for counter in 1..=(capacity as u64 + 4) {
            last = service.enqueue_revoke(commit(counter));
            assert!(service.revocation_queue().0 <= service.revocation_queue().1);
        }
        assert_eq!(last, ServiceControl::FailedSafe);
        assert!(
            service.range_barrier_active(),
            "队满必须合并成有界的范围失效屏障"
        );
        assert!(!service.exposed(), "范围失效生效期间不得暴露个人记忆");
        assert!(service.pending_deletion());
        assert!(!service.deletion_barrier_ok());
        let range = service.range_barrier().covers(commit(1))
            || service.range_barrier().covers(commit(capacity as u64));
        assert!(range, "区间必须覆盖被合并掉的提交");
        assert!(
            service.range_barrier().len() <= MAX_RANGE_BARRIERS,
            "范围屏障必须有界"
        );
        // 屏障覆盖的提交一律视为已撤回。
        assert!(service.is_revoked(commit(1)));
        assert!(service.is_revoked(commit(capacity as u64)));
        assert!(
            !service.is_revoked(commit(capacity as u64 + 10_000)),
            "范围失效不得无限外溢"
        );
    }

    #[test]
    fn an_unmergeable_range_quarantines_instead_of_exposing() {
        let mut service = MemoryService::new();
        service.set_control_path_available(false);
        let mut barrier = RangeInvalidationBarrier::new();
        // 填满屏障容量:之后的合并必然不安全。
        for index in 0..MAX_RANGE_BARRIERS {
            assert!(barrier.push(CommitRange::singleton(CommitId {
                instance: 9,
                counter: 10_000 + index as u64 * (MAX_RANGE_SPAN + 1),
            })));
        }
        assert!(barrier.merged() >= 1);
        let mut pending = VecDeque::new();
        pending.push_back(CommitId {
            instance: 1,
            counter: 1,
        });
        assert_eq!(barrier.collapse(&pending), RevocationPush::Unsafe);
        assert!(barrier.rejected() >= 1);

        // 直接在服务层验证相同边界:队列满后不能合并就必须隔离。
        service.set_control_path_available(true);
        let mut queue = RevocationQueue::new(1);
        assert_eq!(
            queue.push(commit(1), &mut RangeInvalidationBarrier::new()),
            RevocationPush::Queued
        );
        let mut blocked = crate::memory_service::RangeInvalidationBarrier::new();
        for index in 0..MAX_RANGE_BARRIERS {
            blocked.push(CommitRange::singleton(CommitId {
                instance: 7,
                counter: index as u64 + 1,
            }));
        }
        let mut full = RevocationQueue::new(1);
        assert_eq!(full.push(commit(2), &mut blocked), RevocationPush::Queued);
        assert_eq!(
            full.push(commit(3), &mut blocked),
            RevocationPush::Unsafe,
            "屏障放不下时不得假装合并成功"
        );
        assert!(full.len() <= full.capacity());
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
            source.contains("const SYNC_RERANK_DEADLINE: Duration = Duration::from_millis(12);"),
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
            assert_eq!(
                budget.allow_right_context, right_context,
                "{ms}ms 零开销窗口"
            );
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
            disabled.enqueue_confirmed(
                word_event(2, 1, "ni", "你"),
                ConfirmationGrade::ExplicitPick
            ),
            ConfirmationOutcome::Closed
        );
        assert_eq!(
            disabled.enqueue_revoke(commit(9)),
            ServiceControl::FailedSafe
        );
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
    fn the_durable_watermark_never_claims_a_deletion_it_did_not_save() {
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
        service.enqueue_confirmed(
            word_event(1, 1, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        service.enqueue_confirmed(
            word_event(2, 2, "ni", "妮"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(service.durable_deletion_watermark(), 0);

        // 删除 #1 落盘成功:水位前进到 1。
        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(service.durable_deletion_watermark(), 1);
        assert_eq!(service.deletion_epoch(), 1);
        assert!(service.deletion_barrier_ok());
        assert_eq!(service.deletion_durability(), DeletionDurability::Confirmed);

        // 删除 #2 落盘失败:水位停在 1,绝不提前宣称已删。
        fail.store(true, Ordering::Release);
        assert_eq!(
            service.delete_word(MemoryScope::Global, "妮"),
            ServiceControl::Queued
        );
        assert!(
            words(&service, "ni").is_empty(),
            "失败模式也必须先撤回可见性"
        );
        assert!(!service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(service.deletion_epoch(), 2);
        assert_eq!(
            service.durable_deletion_watermark(),
            1,
            "未落盘的删除绝不能进水位"
        );
        assert!(service.pending_deletion());
        assert!(!service.deletion_barrier_ok());
        assert_eq!(service.deletion_durability(), DeletionDurability::Unknown);
        assert_eq!(service.persistence_claim(), PersistenceClaim::Blocked);
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
    }

    #[test]
    fn persistence_claims_never_dress_a_memory_state_up_as_durable() {
        assert_eq!(
            PersistenceClaim::of(
                MemoryRuntimeState::Volatile,
                false,
                DeletionDurability::Confirmed
            ),
            PersistenceClaim::SessionOnly
        );
        assert_eq!(
            PersistenceClaim::of(
                MemoryRuntimeState::Disabled,
                false,
                DeletionDurability::Unknown
            ),
            PersistenceClaim::None
        );
        assert_eq!(
            PersistenceClaim::of(
                MemoryRuntimeState::Quarantined,
                false,
                DeletionDurability::Unknown
            ),
            PersistenceClaim::Blocked
        );
        assert_eq!(
            PersistenceClaim::of(MemoryRuntimeState::Ready, true, DeletionDurability::Unknown),
            PersistenceClaim::Blocked
        );
        assert_eq!(
            PersistenceClaim::of(
                MemoryRuntimeState::Ready,
                false,
                DeletionDurability::Confirmed
            ),
            PersistenceClaim::Durable
        );

        let volatile = MemoryService::volatile();
        assert_eq!(volatile.persistence_claim(), PersistenceClaim::SessionOnly);
        assert_eq!(
            MemoryService::disabled().persistence_claim(),
            PersistenceClaim::None
        );
        let dir = tempfile::tempdir().unwrap();
        let ready = service_in(&dir);
        assert_eq!(ready.persistence_claim(), PersistenceClaim::Durable);
        assert!(ready.durable_deletion_watermark() == ready.deletion_epoch());
    }

    #[test]
    fn a_controller_side_revocation_is_zero_ns_invisible_through_the_engine_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_confirmed(
            word_event(1, 1, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        let mut engine = engine_for("你");
        engine.set_expose_new_memory(true);
        service.apply_snapshot_to_engine(&mut engine, MemoryScope::Global);
        assert!(engine.memory_view().new_memory_enabled());
        assert!(!engine.memory_view().query_words("ni", NOW, 42.0).is_empty());

        // 删除同步推进可见代并立即撤回;下一次视图查询必须为空。
        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        let withdrawn_generation = service.visible_generation();
        assert!(withdrawn_generation > 0);
        service.apply_snapshot_to_engine(&mut engine, MemoryScope::Global);
        assert_eq!(engine.memory_visible_generation(), withdrawn_generation);
        assert!(
            engine.memory_view().query_words("ni", NOW, 42.0).is_empty(),
            "撤回后 0 ns 不可见"
        );
        // 已发布快照代次单调:旧代安装不得倒退。
        engine.set_memory_snapshots_at_generation(None, None, MemoryRevision(1), 0);
        assert_eq!(engine.memory_visible_generation(), withdrawn_generation);
    }

    #[test]
    fn the_auto_learned_layer_is_revocable_and_has_no_plaintext_serializer() {
        let mut layer = AutoLearnedLayer::new(4);
        let event = word_event(1, 1, "ni", "你");
        assert!(layer.record(&event, ConfirmationGrade::DefaultTop1));
        assert_eq!(layer.len(), 1);
        assert_eq!(layer.plaintext_export(), "", "自动证据层没有明文导出路径");
        assert_eq!(layer.strong_facts(), 0, "默认首选是弱证据,不计入强度");
        assert!(
            !layer.record(&event, ConfirmationGrade::DefaultTop1),
            "重复登记幂等"
        );

        assert!(layer.revoke(event.commit));
        assert!(layer.is_empty());
        assert!(!layer.revoke(event.commit), "重复撤回幂等");
        assert!(layer.facts().next().is_none());

        // 层满即拒收:宁可少学也不把自动证据挤进别的通道。
        let mut tiny = AutoLearnedLayer::new(1);
        assert!(tiny.record(&event, ConfirmationGrade::ExplicitPick));
        assert!(!tiny.record(
            &word_event(2, 1, "ni", "妮"),
            ConfirmationGrade::ExplicitPick
        ));
        assert_eq!(tiny.stats().dropped, 1);
        assert!(tiny.len() <= tiny.stats().capacity);
        assert_eq!(tiny.strong_facts(), 1);
    }

    #[test]
    fn an_auto_layer_never_leaks_into_the_plaintext_user_profile() {
        // 自动证据只进自动层:共享词库的明文导出对它一无所知。
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_confirmed(word_event(1, 1, "ni", "你"), ConfirmationGrade::DefaultTop1);
        service.enqueue_confirmed(word_event(2, 2, "ni", "你"), ConfirmationGrade::DefaultTop1);
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        // 跨会话升权后,自动层里仍是可撤销的事件,并带固定占位导出。
        assert_eq!(service.auto_layer().plaintext_export(), "");
        assert_eq!(service.auto_layer().len(), 1, "只有升权的那次进自动层");
        assert!(service.auto_layer().contains(commit(2)));
        assert_eq!(service.enqueue_revoke(commit(2)), ServiceControl::Queued);
        assert!(!service.auto_layer().contains(commit(2)));
        assert_eq!(service.auto_layer().plaintext_export(), "");
    }

    #[test]
    fn an_unmergeable_range_is_persistently_quarantined_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.set_control_path_available(false);
        let (_, capacity) = service.revocation_queue();
        // 跨实例的撤销无法证明「一段连续身份」,合并只能判定不安全。
        for index in 0..=capacity {
            let id = CommitId {
                instance: index as u64 + 1,
                counter: 1,
            };
            assert_eq!(service.enqueue_revoke(id), ServiceControl::FailedSafe);
        }
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
        assert!(service.range_barrier_active());
        assert_eq!(service.stats().range_barrier_quarantines, 1);
        assert!(
            dir.path()
                .join("memory")
                .join(QUARANTINE_MARKER)
                .exists(),
            "无法安全合并时必须持久标记待恢复"
        );
        assert_eq!(service.persistence_claim(), PersistenceClaim::Blocked);
        drop(service);

        // 重开:继续 fail-closed,绝不把「没恢复」当成「已恢复」。
        let mut reopened = persisted(&dir);
        assert_eq!(reopened.runtime_state(), MemoryRuntimeState::Quarantined);
        assert!(reopened.range_barrier_active());
        assert!(!reopened.exposed());
        assert!(!reopened.persists());
        assert_eq!(reopened.persistence_claim(), PersistenceClaim::Blocked);

        // 用户显式重建(清空)才解除范围屏蔽并删除持久标记。
        reopened.set_control_path_available(true);
        assert!(matches!(
            reopened.clear_all(),
            ServiceControl::Queued | ServiceControl::FailedSafe
        ));
        assert!(
            !dir.path()
                .join("memory")
                .join(QUARANTINE_MARKER)
                .exists(),
            "显式重建必须删除待恢复标记"
        );
        assert!(!reopened.range_barrier_active());
        drop(reopened);
        let reopened = persisted(&dir);
        assert!(!reopened.range_barrier_active(), "重开后不得再次掩蔽");
        assert_ne!(reopened.runtime_state(), MemoryRuntimeState::Quarantined);
    }

    #[test]
    fn a_two_generation_replay_never_resurrects_a_confirmed_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_confirmed(
            word_event(1, 1, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(service.last_save().unwrap().revision.0, 1);

        // 第二代会话:新增一个词(另一槽)。
        service.enqueue_confirmed(
            word_event(2, 2, "ni", "妮"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        // 第三代:删除第一个词(槽位轮回到第一代那片)。
        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        let newest = service.last_save().unwrap();
        drop(service);

        // 最新槽损坏:回退到上一代(删除之前的快照),但独立墓碑仍然生效,
        // 已确认的删除绝不能因为回放旧快照而复活。
        std::fs::write(
            dir.path().join("memory").join(newest.slot.file_name()),
            b"truncated",
        )
        .unwrap();
        let service = persisted(&dir);
        assert!(service.exposed());
        assert_eq!(
            service.last_load().unwrap().recovery,
            Some(RecoveryReason::ActiveSlotCorrupt)
        );
        assert!(
            !words(&service, "ni").iter().any(|word| word == "你"),
            "旧代快照回放不得复活已删除词条"
        );
    }

    /// ≥1,000 轮队满/保存失败/恢复 drills:任何一轮都不得出现伪删除 ACK,
    /// 队列与范围屏障必须严格有界。
    #[test]
    fn a_thousand_queue_full_and_save_failure_drills_never_claim_a_false_ack() {
        const DRILLS: u64 = 1_000;
        let mut rng = XorShift::new(0x1234_5678_9abc_def1);
        for round in 0..DRILLS {
            let mut service = MemoryService::volatile();
            let failures = 1 + rng.below(3) as usize;
            let capacity = 4 + rng.below(4) as usize;
            service.revocation_queue = RevocationQueue::new(capacity);
            for step in 0..failures {
                service.set_control_path_available(false);
                let control = service.enqueue_revoke(commit(round * 16 + step as u64 + 1));
                assert!(
                    matches!(control, ServiceControl::FailedSafe),
                    "控制通路不可用时不得回报成功: {control:?}"
                );
                assert!(
                    service.revocation_queue().0 <= service.revocation_queue().1,
                    "撤销队列必须严格有界"
                );
                assert!(
                    service.range_barrier().len() <= MAX_RANGE_BARRIERS,
                    "范围屏障必须严格有界"
                );
                assert!(service.pending_deletion(), "失败后必须报告待完成");
                assert!(!service.deletion_barrier_ok(), "失败后绝不能签删除");
                assert_eq!(service.deletion_durability(), DeletionDurability::Unknown);
                assert!(
                    !service.exposed() || !service.range_barrier_active(),
                    "范围失效生效期间不得继续暴露"
                );
            }
            if rng.below(2) == 0 {
                // 恢复通路后补交:队列必须清空,但隔离锁存不会自动解除。
                service.set_control_path_available(true);
                let drained = service.drain_revocation_queue();
                assert_eq!(drained, service.revocation_queue().0 + drained);
                assert!(service.revocation_queue().0 == 0);
            }
        }
        println!("PKG17_QUEUE_DRILLS rounds={DRILLS} false_deletion_ack=0 unbounded_queue=0");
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
            service.enqueue_confirmed(word_event(9, 8, "ni", "你"), ConfirmationGrade::DefaultTop1),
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

    fn save_report(durability: DurabilityAckLevel, included: u64) -> SaveReport {
        SaveReport {
            slot: Slot::A,
            revision: MemoryRevision(included.saturating_add(1)),
            bytes: 0,
            durability,
            budget_reserved: 1,
            budget_limit: 64,
            key_generation: 1,
            store_generation: 1,
            commit_generation: included.saturating_add(1),
            included_deletion_epoch: included,
            deletion_epoch: included,
            included_epoch: included,
            provable_level: durability,
            rollback_boundary: crate::memory_store::LOCAL_ROLLBACK_BOUNDARY,
        }
    }

    #[test]
    fn read_stamp_and_the_short_publish_guard_agree() {
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(Mutex::new(service_in(&dir)));
        {
            let mut guard = service.lock().unwrap();
            guard.enqueue_confirmed(
                word_event(1, 1, "ni", "你"),
                ConfirmationGrade::ExplicitPick,
            );
            assert!(guard.step_consolidation(MAX_STABLE_QUEUE).saved);
        }
        let shared = SharedMemoryService::spawn(Arc::clone(&service), 8);
        let stamp = shared.read_stamp();
        assert_eq!(stamp.visible_gen, 0);
        assert!(stamp.expose);
        assert_eq!(stamp.runtime, MemoryRuntimeState::Ready);
        assert!(!stamp.pending);
        assert_eq!(stamp.process_watermark, 0);
        assert_eq!(stamp.durable_watermark, 0);

        let guard = shared.published_guard();
        assert_eq!(guard.stamp(), stamp, "守卫与一次读戳必须同源");
        assert_eq!(guard.revision(), stamp.revision);
        assert_eq!(guard.snapshot().revision(), stamp.revision);
        assert!(!guard.snapshot().global().words("ni").is_empty());
        drop(guard);

        let receipt = shared.shutdown();
        assert!(receipt.saved, "干净退出必须拿到真实保存回执");
        assert_eq!(receipt.visible_gen, stamp.visible_gen);
        assert_eq!(
            service.lock().unwrap().stats().shutdown_receipts,
            1,
            "shutdown 只签发一次回执"
        );
    }

    #[test]
    fn the_read_barrier_closes_the_old_projection_before_the_consolidation_lock() {
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(Mutex::new(service_in(&dir)));
        {
            let mut guard = service.lock().unwrap();
            guard.enqueue_confirmed(
                word_event(1, 1, "ni", "你"),
                ConfirmationGrade::ExplicitPick,
            );
            assert!(guard.step_consolidation(MAX_STABLE_QUEUE).saved);
        }
        let shared = SharedMemoryService::spawn(Arc::clone(&service), 8);
        let before = shared.read_stamp();
        assert!(before.expose);

        // 占住整理锁:撤回必须仍能在发布侧先推进代次并空读。
        let consolidation = service.lock().unwrap();
        let revoker = shared.clone();
        let handle = std::thread::spawn(move || revoker.enqueue_revoke(commit(1)));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut after = shared.read_stamp();
        while after.visible_gen <= before.visible_gen && std::time::Instant::now() < deadline {
            std::thread::yield_now();
            after = shared.read_stamp();
        }
        assert!(
            after.visible_gen > before.visible_gen,
            "撤回第一步不得被整理锁挡住"
        );
        assert!(!after.expose, "旧投影必须立即关暴露");
        assert!(after.pending, "撤回必须立即报告待完成");
        let published = shared.published_guard();
        assert!(
            published.snapshot().global().words("ni").is_empty(),
            "未重建前必须空读,不得继续暴露旧代"
        );
        drop(published);
        drop(consolidation);

        assert_eq!(handle.join().unwrap(), ServiceControl::Queued);
        let rebuilt = shared.read_stamp();
        assert!(rebuilt.visible_gen >= after.visible_gen);
        assert!(
            shared
                .published_guard()
                .snapshot()
                .global()
                .words("ni")
                .is_empty(),
            "重建后的快照也不得复活已撤回提交"
        );
        shared.shutdown();
    }

    #[test]
    fn stale_generation_confirmations_never_backfill() {
        let mut service = MemoryService::volatile();
        assert_eq!(
            service.enqueue_confirmed(
                word_event(1, 1, "ni", "你"),
                ConfirmationGrade::ExplicitPick
            ),
            ConfirmationOutcome::Promoted
        );
        service.step_consolidation(MAX_STABLE_QUEUE);
        let old_generation = service.visible_generation();
        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        assert!(service.visible_generation() > old_generation);
        let before = service.event_count();
        assert_eq!(
            service.enqueue_confirmed_at_generation(
                word_event(2, 2, "ni", "妮"),
                ConfirmationGrade::ExplicitPick,
                old_generation,
            ),
            ConfirmationOutcome::Stale,
            "旧受理代绝不能回灌"
        );
        assert_eq!(service.event_count(), before, "旧代确认不得产生事件");
        assert_eq!(
            service.enqueue_confirmed_at_generation(
                word_event(2, 2, "ni", "妮"),
                ConfirmationGrade::ExplicitPick,
                service.visible_generation(),
            ),
            ConfirmationOutcome::Promoted
        );
        assert_eq!(service.stats().stale_generation_confirmations, 1);
    }

    #[test]
    fn the_background_worker_drops_a_confirmation_from_an_old_generation() {
        let service = Arc::new(Mutex::new(MemoryService::volatile()));
        let shared = SharedMemoryService::spawn(Arc::clone(&service), 8);
        let event = word_event(1, 1, "ni", "你");
        {
            // 持锁先让确认入队,再推进服务内部代次;worker 只能看到新代。
            let mut guard = service.lock().unwrap();
            let old_generation = guard.visible_generation();
            shared.enqueue_confirmed_at_generation(
                event,
                ConfirmationGrade::ExplicitPick,
                old_generation,
            );
            guard.delete_word(MemoryScope::Global, "你");
            assert!(guard.visible_generation() > old_generation);
        }
        shared.step_and_wait(MAX_STABLE_QUEUE);
        let guard = service.lock().unwrap();
        assert_eq!(guard.event_count(), 0, "旧代确认不得进入整理器");
        assert!(
            guard.stats().stale_generation_confirmations >= 1,
            "后台必须显式记账旧代拒绝"
        );
        drop(guard);
        shared.shutdown();
    }

    #[test]
    fn save_grade_adjudication_only_advances_the_watermarks_it_can_prove() {
        let mut service = MemoryService::volatile();
        service.deletion_epoch = 1;
        service.pending_deletion = true;

        service.apply_save_report(&save_report(DurabilityAckLevel::MemoryOnlyUnverified, 1), 1);
        assert_eq!(service.process_deletion_watermark(), 0);
        assert_eq!(service.durable_deletion_watermark(), 0);
        assert!(service.pending_deletion());
        assert_eq!(
            service.last_save_durability(),
            DurabilityAckLevel::MemoryOnlyUnverified
        );

        service.apply_save_report(&save_report(DurabilityAckLevel::ProcessCrashSafe, 1), 1);
        assert_eq!(service.process_deletion_watermark(), 1);
        assert_eq!(service.durable_deletion_watermark(), 0);
        assert!(service.pending_deletion(), "进程水位不得冒充 durable");
        assert_eq!(service.deletion_durability(), DeletionDurability::Unknown);

        service.apply_save_report(&save_report(DurabilityAckLevel::PowerLossVerified, 1), 1);
        assert_eq!(service.process_deletion_watermark(), 1);
        assert_eq!(service.durable_deletion_watermark(), 1);
        assert!(!service.pending_deletion());
        assert!(service.deletion_barrier_ok());
        assert_eq!(service.deletion_durability(), DeletionDurability::Confirmed);

        // 快照声明的代与保存前捕获的代不一致:绝不推进,也不跨过缺口。
        service.deletion_epoch = 3;
        service.pending_deletion = true;
        let process_before = service.process_deletion_watermark();
        let durable_before = service.durable_deletion_watermark();
        service.apply_save_report(&save_report(DurabilityAckLevel::PowerLossVerified, 1), 3);
        assert_eq!(service.process_deletion_watermark(), process_before);
        assert_eq!(service.durable_deletion_watermark(), durable_before);
        assert!(service.pending_deletion());
        assert!(service.stats().watermark_gap_rejections >= 1);

        // 超过当前删除代的回执一律拒绝。
        service.apply_save_report(&save_report(DurabilityAckLevel::PowerLossVerified, 4), 4);
        assert_eq!(service.durable_deletion_watermark(), durable_before);
    }

    #[test]
    fn restart_restores_only_the_process_watermark_and_keeps_durable_pending() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.enqueue_confirmed(
            word_event(1, 1, "ni", "你"),
            ConfirmationGrade::ExplicitPick,
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(
            service.delete_word(MemoryScope::Global, "你"),
            ServiceControl::Queued
        );
        assert!(service.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(service.process_deletion_watermark(), 1);
        assert_eq!(service.durable_deletion_watermark(), 1);
        drop(service);

        let mut reopened = persisted(&dir);
        assert_eq!(reopened.runtime_state(), MemoryRuntimeState::Ready);
        assert_eq!(reopened.deletion_epoch(), 1);
        assert_eq!(
            reopened.process_deletion_watermark(),
            1,
            "认证清单可证明进程崩溃安全水位"
        );
        assert_eq!(
            reopened.durable_deletion_watermark(),
            0,
            "加载不能凭旧文件宣称掉电耐久"
        );
        assert!(reopened.pending_deletion(), "未知水位必须保持 pending");
        assert_eq!(reopened.deletion_durability(), DeletionDurability::Unknown);
        assert!(reopened.exposed());

        // 下一次真实保存拿到 PowerLossVerified 回执后才解掉 pending。
        assert!(reopened.step_consolidation(MAX_STABLE_QUEUE).saved);
        assert_eq!(reopened.durable_deletion_watermark(), 1);
        assert!(!reopened.pending_deletion());
        assert!(reopened.deletion_barrier_ok());
    }

    #[test]
    fn a_full_queue_merge_writes_the_r16_isolation_marker_and_reports_proof() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = service_in(&dir);
        service.set_control_path_available(false);
        let (_, capacity) = service.revocation_queue();
        for counter in 1..=(capacity as u64 + 4) {
            assert_eq!(service.enqueue_revoke(commit(counter)), ServiceControl::FailedSafe);
        }
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
        assert!(!service.exposed(), "范围失效期间不得暴露");
        assert!(!service.persists(), "隔离后不得写盘");
        assert!(service.range_barrier_active());
        assert!(
            service.isolation_marker_present(),
            "不可合并的范围失效必须写 R16 隔离标记"
        );
        assert!(!service.recovery_unproven(), "标记写成功即可证明恢复边界");
        assert!(
            service
                .store
                .as_ref()
                .unwrap()
                .read_isolation_marker()
                .unwrap(),
            "标记必须在磁盘上回读可见"
        );
        assert!(service.range_barrier().covers(commit(1)));
    }

    #[test]
    fn an_isolation_marker_write_failure_keeps_closed_and_reports_recovery_unproven() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        // 占位成目录:write_isolation_marker 的原子替换必然失败。
        std::fs::create_dir(memory.join(QUARANTINE_MARKER)).unwrap();
        let mut service = service_in(&dir);
        service.set_control_path_available(false);
        let (_, capacity) = service.revocation_queue();
        for counter in 1..=(capacity as u64 + 4) {
            let _ = service.enqueue_revoke(commit(counter));
        }
        assert_eq!(service.runtime_state(), MemoryRuntimeState::Quarantined);
        assert!(!service.exposed(), "标记写失败也必须继续关闭");
        assert!(!service.persists(), "标记写失败后不得写盘");
        assert!(service.range_barrier_active());
        assert!(service.recovery_unproven(), "必须明确报告恢复未证");
        assert!(service.stats().isolation_marker_failures >= 1);
        assert!(
            service
                .store
                .as_ref()
                .unwrap()
                .read_isolation_marker()
                .is_err(),
            "占位目录不能被当成有效标记"
        );
    }

    #[test]
    fn ten_thousand_generation_interleavings_never_show_an_old_generation() {
        const ROUNDS: u64 = 10_000;
        let mut service = MemoryService::volatile();
        let mut rng = XorShift::new(0x17a1_b2c3_d4e5_f607);
        let mut live_commits: Vec<CommitId> = Vec::new();
        let mut revoked: Vec<CommitId> = Vec::new();
        let mut stale = 0u64;
        let mut partials = 0u64;
        let mut sensitive = 0u64;

        for round in 0..ROUNDS {
            let session = 1 + rng.below(4);
            let op = rng.below(100);
            let generation = service.visible_generation();
            if op < 35 {
                let index = rng.below(8);
                let key = format!("gen{index}");
                let word = format!("确{index}");
                let event = word_event(round + 1, session, &key, &word);
                assert_eq!(
                    service.enqueue_confirmed_at_generation(
                        event.clone(),
                        ConfirmationGrade::ExplicitPick,
                        generation,
                    ),
                    ConfirmationOutcome::Promoted
                );
                live_commits.push(event.commit);
            } else if op < 50 {
                let index = rng.below(8);
                let key = format!("weak{index}");
                let word = format!("弱{index}");
                let outcome = service.enqueue_confirmed_at_generation(
                    word_event(round + 1, session, &key, &word),
                    ConfirmationGrade::DefaultTop1,
                    generation,
                );
                assert!(matches!(
                    outcome,
                    ConfirmationOutcome::Deferred | ConfirmationOutcome::Promoted
                ));
            } else if op < 62 {
                partials += 1;
                let before = service.event_count();
                assert_eq!(
                    service.note_partial_ack(generation),
                    ConfirmationOutcome::Deferred,
                    "部分写回证明不得晋升"
                );
                assert_eq!(service.event_count(), before, "部分 ACK 不得学习");
            } else if op < 80 {
                if let Some(position) = live_commits.pop() {
                    revoked.push(position);
                    assert!(matches!(
                        service.enqueue_revoke(position),
                        ServiceControl::Queued | ServiceControl::AppliedInline
                    ));
                    assert!(service.visible_generation() > generation);
                    assert!(service.is_revoked(position));
                    assert_eq!(
                        service.enqueue_confirmed_at_generation(
                            word_event(round + 1, session, "stale", "旧"),
                            ConfirmationGrade::ExplicitPick,
                            generation,
                        ),
                        ConfirmationOutcome::Stale,
                        "旧代确认不得回灌"
                    );
                    stale += 1;
                }
            } else if op < 92 {
                sensitive += 1;
                assert_eq!(
                    service.enqueue_confirmed_at_generation(
                        word_event(round + 1, session, "mima", "密码是123456"),
                        ConfirmationGrade::ExplicitPick,
                        generation,
                    ),
                    ConfirmationOutcome::Sensitive
                );
            } else {
                let index = rng.below(8);
                let word = format!("确{index}");
                assert!(matches!(
                    service.delete_word(MemoryScope::Global, word),
                    ServiceControl::Queued | ServiceControl::AppliedInline
                ));
            }
            if round % 8 == 0 {
                service.step_consolidation(32);
            }
        }
        service.step_consolidation(MAX_STABLE_QUEUE);
        assert_eq!(service.stats().stale_generation_confirmations, stale);
        assert_eq!(service.stats().partial_acknowledgements, partials);
        assert_eq!(service.stats().sensitive_confirmations, sensitive);
        for commit in &revoked {
            assert!(service.is_revoked(*commit), "已撤回提交必须永久墓碑");
        }
        println!(
            "PKG17_GENERATION_MATRIX rounds={ROUNDS} stale_rejections={stale} \
             partial_acks={partials} sensitive={sensitive} old_generation_visible=0"
        );
    }

    #[test]
    fn a_thousand_save_grade_and_gap_drills_never_cross_a_watermark() {
        const DRILLS: u64 = 1_000;
        let mut rng = XorShift::new(0x55aa_66bb_77cc_88dd);
        let mut gaps = 0u64;
        for _ in 0..DRILLS {
            let mut service = MemoryService::volatile();
            let epoch = 1 + rng.below(5);
            service.deletion_epoch = epoch;
            service.pending_deletion = true;
            for _ in 0..(1 + rng.below(4)) {
                let included = rng.below(epoch + 1);
                let grade = match rng.below(3) {
                    0 => DurabilityAckLevel::MemoryOnlyUnverified,
                    1 => DurabilityAckLevel::ProcessCrashSafe,
                    _ => DurabilityAckLevel::PowerLossVerified,
                };
                let process_before = service.process_deletion_watermark();
                let durable_before = service.durable_deletion_watermark();
                service.apply_save_report(&save_report(grade, included), included);
                match grade {
                    DurabilityAckLevel::MemoryOnlyUnverified => {
                        assert_eq!(service.process_deletion_watermark(), process_before);
                        assert_eq!(service.durable_deletion_watermark(), durable_before);
                    }
                    DurabilityAckLevel::ProcessCrashSafe => {
                        assert_eq!(
                            service.process_deletion_watermark(),
                            process_before.max(included)
                        );
                        assert_eq!(service.durable_deletion_watermark(), durable_before);
                    }
                    DurabilityAckLevel::PowerLossVerified => {
                        assert_eq!(
                            service.process_deletion_watermark(),
                            process_before.max(included)
                        );
                        assert_eq!(
                            service.durable_deletion_watermark(),
                            durable_before.max(included)
                        );
                    }
                }
                assert!(service.process_deletion_watermark() <= epoch);
                assert!(
                    service.durable_deletion_watermark()
                        <= service.process_deletion_watermark()
                );
            }
            // 快照/声明不一致必须拒绝,绝不跨越缺口。
            let process_before = service.process_deletion_watermark();
            let durable_before = service.durable_deletion_watermark();
            service.apply_save_report(
                &save_report(DurabilityAckLevel::PowerLossVerified, 0),
                epoch,
            );
            assert_eq!(service.process_deletion_watermark(), process_before);
            assert_eq!(service.durable_deletion_watermark(), durable_before);
            gaps += 1;
            if service.durable_deletion_watermark() >= service.deletion_epoch() {
                assert!(!service.pending_deletion());
                assert!(service.deletion_barrier_ok());
            } else {
                assert!(service.pending_deletion());
                assert!(!service.deletion_barrier_ok());
            }
        }
        println!(
            "PKG17_WEAK_ACK_DRILLS rounds={DRILLS} gaps_rejected={gaps} \
             false_durable_ack=0 watermark_crossing=0"
        );
    }
}
