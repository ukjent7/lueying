//! 蓝图 5B.3:模型准入与动态预算。
//!
//! 模型看到的候选必须来自**发布前**的原始候选池。展示用的整句/近似家族预算
//! ([`crate::family`]) 只能决定「屏幕上有几条」,绝不能先裁掉模型要看的候选:
//! 本模块因此只按证据分桶、按 ID 去重轮转,不调用任何家族分组。
//!
//! 准入分两段(蓝图 5B.3 / PI-07B):
//!
//! 1. **基础分领先段**:按[基础分名次][`rank_by_base_score`]先收前几条,占
//!    [`AdmissionConfig::leading_percent`] 个百分点的名额。基础分是单条最强的
//!    证据,小预算(B12/B20/B32)下一条都不能白丢。
//! 2. **保护桶轮转**:其余名额只按**保护证据**分桶轮转,每轮每类证据各给一条,
//!    桶内按基础分名次排队。同一个候选命中多个桶时只准入一次,`CandidateId` 是
//!    唯一身份。
//!
//! 旧实现把「名次 < 96」当成一个桶和证据桶一起轮转,于是名次 96 之后的候选吃掉
//! 了 32 个名额里的约四分之三,而名次以内的候选只分到一条:实测 `v2-dev` B32
//! 有 93 例全拼、271 例简拼、248 例混拼 gold 在池且基础分名次已在前 32,却因为
//! 轮转没轮到而进不了准入。两段式把「按名次」和「按证据」分开:名次决定领先段,
//! 证据决定剩余名额,两者不再互相挤占。
//!
//! 真实成本用字符前缀 Trie 计:一个候选新增几个未见过的字符前缀,就占几个节点。
//! 装不进剩余节点预算的候选只跳过自己,轮转继续寻找更短的候选;候选上限用尽或
//! 所有桶都没有能装下的候选时停止。提升准入率不能靠多占节点:`v2-dev` B32 的
//! 节点 P95 从 196 降到 184,因为名额从「名次窗口里的长整句」挪到了各证据桶里
//! 更短、更分散的候选。
//!
//! 动态预算把「还剩多少时间」直接映射到 4 个固定档位,并预留融合与发布的
//! 成本;剩余不足 1ms 时返回 `None`,调用方必须直接使用基础结果。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::candidate::{
    Candidate, CandidateId, CandidatePool, Coverage, Language, LexicalForm, ReadingKind,
};
use crate::evidence::ScoreBudget;

/// 规格候选上限(5B.3 的初始最大限制)。
pub const MAX_CANDIDATES: usize = 384;
/// 规格 Trie 节点上限:去重后的字符前缀数。
pub const MAX_TRIE_NODES: usize = 512;

/// 基础排名保护配额:基础分领先段最多收多少条。
pub const BASE_RANK_QUOTA: usize = 96;
/// 基础分领先段在候选上限里的默认占比(百分比);其余名额留给保护桶轮转。
///
/// 8% 在 B32/B20/B12 上分别是 3/2/1 条。同口径消融(B32,`v2-dev` 全部用例为
/// 分母)给出的是平坦的收益曲线与单调上涨的成本:
///
/// | 领先段 | 8% | 12% | 20% | 25% | 63% | 100% |
/// |---|---:|---:|---:|---:|---:|---:|
/// | gold 准入率 | 72.13% | 72.37% | 72.55% | 72.72% | 74.0% | 74.3% |
/// | 融合 Top1 | 57.97% | 58.03% | 58.07% | — | 58.52% | — |
/// | Trie 节点 P95 | 184 | 186 | 193 | 197 | 237 | 276 |
///
/// 8%→20% 只多 0.42pp 准入、0.10pp Top1,却把混拼 P95 从 190 推到 200(基线
/// 195);63% 能再多 0.45pp Top1,但 P95 全线上涨。取 8% 既保住基础分领先项,
/// 又让实际 Trie 成本低于改造前。
pub const LEADING_PERCENT: usize = 8;
/// 精确词典与完整读音保护配额。
pub const EXACT_READING_QUOTA: usize = 32;
/// 高潜力组合保护配额。
pub const COMPOSITION_QUOTA: usize = 48;
/// 右边界高收益保护配额。
pub const RIGHT_BOUNDARY_QUOTA: usize = 24;
/// 真实整句确认保护配额。
pub const WHOLE_CONFIRMATION_QUOTA: usize = 16;
/// 纠错与不同切分保护配额。
pub const CORRECTION_QUOTA: usize = 24;

/// 低于该剩余时间不再启动模型。
pub const MIN_SCORE_US: u64 = 1_000;
/// 正常批次的剩余时间下限。
pub const NORMAL_SCORE_US: u64 = 6_000;
/// 缩减批次的剩余时间下限。
pub const REDUCED_SCORE_US: u64 = 3_000;

/// 缩减批次的候选上限:正常批次的一半。
pub const REDUCED_MAX_CANDIDATES: usize = MAX_CANDIDATES / 2;
/// 缩减批次的 Trie 节点上限:正常批次的一半。
pub const REDUCED_MAX_TRIE_NODES: usize = MAX_TRIE_NODES / 2;
/// 小批次的候选上限:正好是基础排名保护配额。
pub const SMALL_MAX_CANDIDATES: usize = BASE_RANK_QUOTA;
/// 小批次的 Trie 节点上限:正常批次的四分之一。
pub const SMALL_MAX_TRIE_NODES: usize = MAX_TRIE_NODES / 4;

/// 必须留给融合与最终发布的微秒数。
///
/// 模型必须在绝对截止时间之前把结果交回调用方,再由调用方融合、排序与发布;
/// 预算里的可用评分时间因此要扣掉这一段,不能把整个剩余时间都交给模型。
pub const FUSION_RESERVE_US: u64 = 1_000;

/// 生产同步重排窗口的默认毫秒数。
pub const DEFAULT_SYNC_DEADLINE_MS: u64 = 12;
/// `LUEYING_SYNC_RERANK_DEADLINE_MS` 的安全下界。
///
/// 缩减档的门槛是 5ms,再造一帧、准入与回包至少还要 1ms;更小的覆盖值会
/// 让所有正常输入都落入「不足最小评分窗口」,看起来像模型坏了。宁可钳到
/// 6ms 并记一条匿名审计,也不让一次误配悄悄关掉神经评分。
pub const MIN_SYNC_DEADLINE_MS: u64 = 6;
/// `LUEYING_SYNC_RERANK_DEADLINE_MS` 的安全上界。
///
/// 按键线程在这条窗口内同步等待;超过 50ms 已不属于「实时」,会直接拖慢
/// 下一个按键。覆盖值再大也只按 50ms 执行。
pub const MAX_SYNC_DEADLINE_MS: u64 = 50;

/// 窗口覆盖值的来源;只用于匿名审计,不记录环境变量原文以外的任何内容。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeadlineSource {
    /// 没有设置环境变量。
    Default,
    /// 覆盖值在安全上下界内。
    Accepted,
    /// 覆盖值低于安全下界,已钳到 [`MIN_SYNC_DEADLINE_MS`]。
    ClampedLow,
    /// 覆盖值高于安全上界,已钳到 [`MAX_SYNC_DEADLINE_MS`]。
    ClampedHigh,
    /// 无法解析(负数、非数字、空串);已退回默认窗口。
    Invalid,
}

impl DeadlineSource {
    /// 稳定的匿名原因码。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Accepted => "accepted",
            Self::ClampedLow => "clamped_low",
            Self::ClampedHigh => "clamped_high",
            Self::Invalid => "invalid",
        }
    }
}

/// 一次截止窗口解析的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeadlineResolution {
    /// 最终生效的毫秒数,保证落在安全上下界内。
    pub millis: u64,
    /// 环境变量里写的原始数值;无法解析时为 `None`。
    pub requested_ms: Option<u64>,
    /// 覆盖值的来源。
    pub source: DeadlineSource,
}

impl DeadlineResolution {
    /// 匿名原因码。
    pub const fn reason(self) -> &'static str {
        self.source.label()
    }
}

/// 解析 `LUEYING_SYNC_RERANK_DEADLINE_MS` 并提供安全护栏。
///
/// * 未设置 → 默认 12ms;
/// * `0` 或低于 6ms → 钳到 6ms(防止误配极小值饿死神经评分);
/// * 高于 50ms → 钳到 50ms(防止误配极大值拖死按键线程);
/// * 负数、小数、空串、非数字 → 退回 12ms 并记 `invalid`。
///
/// 解析只做一次,调用方把结果缓存;这里保持纯函数,便于在非 Windows 上
/// 直接测试护栏。
pub fn resolve_sync_deadline_ms(raw: Option<&str>) -> DeadlineResolution {
    let Some(raw) = raw else {
        return DeadlineResolution {
            millis: DEFAULT_SYNC_DEADLINE_MS,
            requested_ms: None,
            source: DeadlineSource::Default,
        };
    };
    let Some(requested) = raw.trim().parse::<u64>().ok() else {
        return DeadlineResolution {
            millis: DEFAULT_SYNC_DEADLINE_MS,
            requested_ms: None,
            source: DeadlineSource::Invalid,
        };
    };
    if requested < MIN_SYNC_DEADLINE_MS {
        return DeadlineResolution {
            millis: MIN_SYNC_DEADLINE_MS,
            requested_ms: Some(requested),
            source: DeadlineSource::ClampedLow,
        };
    }
    if requested > MAX_SYNC_DEADLINE_MS {
        return DeadlineResolution {
            millis: MAX_SYNC_DEADLINE_MS,
            requested_ms: Some(requested),
            source: DeadlineSource::ClampedHigh,
        };
    }
    DeadlineResolution {
        millis: requested,
        requested_ms: Some(requested),
        source: DeadlineSource::Accepted,
    }
}

/// 剩余时间档位;边界严格按 µs 判定,阈值本身归入较大档。
///
/// `3499/3500`、`4999/5000`、`7999/8000` 是生产验收的三个切点:
/// 3500µs 是「2ms 融合预留 + 1.5ms 最小评分」,5000µs 起进缩减批次,
/// 8000µs 起进正常批次(开右文)。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetBand {
    /// 不足最小评分窗口,必须直接回基础页。
    Closed,
    /// 小批次:12 候选 / 128 trie,关右文。
    Small,
    /// 缩减批次:20 候选 / 256 trie,关右文。
    Reduced,
    /// 正常批次:32 候选 / 512 trie,开右文。
    Normal,
}

impl BudgetBand {
    /// 稳定标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Small => "small",
            Self::Reduced => "reduced",
            Self::Normal => "normal",
        }
    }

    /// 是否允许启动评分。
    pub const fn is_open(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

impl CostBudgetConfig {
    /// 最小可评分剩余时间:`fusion_reserve + min_score`。
    pub const fn minimum_viable_us(&self) -> u64 {
        self.fusion_reserve_us.saturating_add(self.min_score_us)
    }
}

/// 把绝对剩余时间映射到四档,并保证融合预留只在这里扣一次。
pub fn classify_cost_remaining_us(remaining_us: u64, config: &CostBudgetConfig) -> BudgetBand {
    if remaining_us < config.minimum_viable_us() {
        return BudgetBand::Closed;
    }
    if remaining_us >= config.normal_threshold_us {
        BudgetBand::Normal
    } else if remaining_us >= config.reduced_threshold_us {
        BudgetBand::Reduced
    } else {
        BudgetBand::Small
    }
}

/// 扣掉唯一一次融合预留之后真正可以交给模型的微秒数。
///
/// 返回 `None` 表示剩余时间不足,调用方必须直接使用基础结果。超过 `u32`
/// 的极大值截到 `u32::MAX`,与 [`ScoreBudget`] 的线上字段一致。
pub fn scoring_window_us(remaining_us: u64, config: &CostBudgetConfig) -> Option<u64> {
    (remaining_us >= config.minimum_viable_us())
        .then(|| remaining_us.saturating_sub(config.fusion_reserve_us))
}

/// 实时按键事务的唯一状态。
///
/// 严格单调:`Pending` 只能走一次到 `SealedBase` / `SealedEnhanced` /
/// `Cancelled`;终态不再接受任何迟到结果、同版本重复包或重连旧包。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionPhase {
    /// 已登记、等待基础页或增强结果。
    Pending,
    /// 只能外部见基础页。
    SealedBase,
    /// 外部见增强页。
    SealedEnhanced,
    /// 在可见发布前撤销;不得再发布任何一页。
    Cancelled,
}

impl TransactionPhase {
    /// 稳定的匿名标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::SealedBase => "sealed_base",
            Self::SealedEnhanced => "sealed_enhanced",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否已经不可回写。
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

/// 封口时实际发布的页。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealKind {
    /// 基础安全页。
    Base,
    /// 神经增强页。
    Enhanced,
}

impl SealKind {
    /// 对应的终态。
    pub const fn phase(self) -> TransactionPhase {
        match self {
            Self::Base => TransactionPhase::SealedBase,
            Self::Enhanced => TransactionPhase::SealedEnhanced,
        }
    }
}

/// 完整事务键:只装身份与版本号,不含任何用户正文。
///
/// 组合/选区与上下文锚点用代次加正文哈希表示;哈希只用于同一性比较,
/// 不写日志、不进报告。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TransactionKey {
    /// 管道会话号。
    pub session: u64,
    /// 会话实例世代号;重连后必须换新。
    pub incarnation: u64,
    /// 同一实例内单调递增的请求序号。
    pub request_seq: u64,
    /// 引擎实例身份(与帧身份一致)。
    pub engine_instance: u64,
    /// 引擎版本。
    pub engine_revision: u64,
    /// 候选池版本。
    pub pool_revision: u64,
    /// 上下文采集序号。
    pub context_seq: u64,
    /// 焦点代次。
    pub context_epoch: u64,
    /// 上下文/光标锚点版本。
    pub anchor_revision: u64,
    /// 隐私代次。
    pub privacy_epoch: u64,
    /// 记忆代次。
    pub memory_epoch: u64,
    /// 词典/语法/方案等资产版本。
    pub asset_version: u64,
    /// 组合原文与光标位置的稳定哈希(不含原文)。
    pub composition_hash: u64,
}

impl TransactionKey {
    /// 是否属于同一个会话实例。
    pub const fn is_same_instance(self, session: u64, incarnation: u64) -> bool {
        self.session == session && self.incarnation == incarnation
    }
}

/// 开始一次事务的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BeginOutcome {
    /// 新事务已登记。
    Started,
    /// 旧 Pending 被新键替换。
    ReplacedPending,
    /// 同一个键重复登记,保持原 Pending。
    Idempotent,
    /// 同实例的旧序号;已过期。
    RejectedStale,
    /// 同实例同序号的重复登记。
    RejectedDuplicate,
}

impl BeginOutcome {
    /// 是否可以作为当前事务继续。
    pub const fn accepted(self) -> bool {
        matches!(
            self,
            Self::Started | Self::ReplacedPending | Self::Idempotent
        )
    }
}

/// 封口/提交的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitOutcome {
    /// 提交闭包成功并完成唯一一次封口。
    Committed,
    /// 提交闭包失败,已按基础页封口;增强结果不得再回写。
    FellBackToBase,
    /// 迟到结果;该键已不是当前 Pending。
    RejectedLate,
    /// 过期键或重复提交。
    RejectedStale,
    /// 同版本重复封口。
    RejectedDuplicate,
}

impl CommitOutcome {
    /// 是否完成了一次封口。
    pub const fn sealed(self) -> bool {
        matches!(self, Self::Committed | Self::FellBackToBase)
    }
}

/// 撤销在途事务的匿名原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelReason {
    /// 新按键/新事务到达。
    NewKey,
    /// 隐私代收紧。
    PrivacyChanged,
    /// 焦点或输入框切换。
    FocusChanged,
    /// 重连/重新上线。
    Reconnected,
    /// 组合结束或取消。
    CompositionEnded,
}

impl CancelReason {
    /// 稳定的匿名原因码。
    pub const fn label(self) -> &'static str {
        match self {
            Self::NewKey => "new_key",
            Self::PrivacyChanged => "privacy_changed",
            Self::FocusChanged => "focus_changed",
            Self::Reconnected => "reconnected",
            Self::CompositionEnded => "composition_ended",
        }
    }
}

/// 事务审计快照。
///
/// `late_reorder` / `stale_apply` / `duplicate_commit` / `unbounded_wait` 是
/// **实际发生的违约**,正常路径必须恒为 0;被拒绝的迟到/重复包计入
/// `rejected_*`,用于证明防线在工作而不是把违约算成 0。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransactionAudit {
    /// 登记过的事务数。
    pub began: u64,
    /// 被新键替换的 Pending 数。
    pub replaced_pending: u64,
    /// 主动撤销数。
    pub cancelled: u64,
    /// 基础页封口数。
    pub sealed_base: u64,
    /// 增强页封口数。
    pub sealed_enhanced: u64,
    /// 被拒绝的迟到结果数。
    pub rejected_late: u64,
    /// 被拒绝的过期键数。
    pub rejected_stale: u64,
    /// 被拒绝的同版本重复包数。
    pub rejected_duplicate: u64,
    /// 实际发生改序的封口次数(必须为 0)。
    pub late_reorder: u64,
    /// 实际把过期批次应用到页面的次数(必须为 0)。
    pub stale_apply: u64,
    /// 实际重复提交的次数(必须为 0)。
    pub duplicate_commit: u64,
    /// 无截止等待的次数(必须为 0)。
    pub unbounded_wait: u64,
}

impl TransactionAudit {
    /// 四项硬指标全部为 0。
    pub const fn is_clean(self) -> bool {
        self.late_reorder == 0
            && self.stale_apply == 0
            && self.duplicate_commit == 0
            && self.unbounded_wait == 0
    }
}

/// 每个会话一份的事务槽状态。
#[derive(Default)]
struct SlotState {
    next_seq: u64,
    current: Option<(TransactionKey, TransactionPhase)>,
    last_sealed: Option<(TransactionKey, SealKind)>,
    /// 最近封口历史,只留键与页类型,便于事后审计;不保存任何正文。
    history: std::collections::VecDeque<(TransactionKey, SealKind)>,
}

const HISTORY_CAPACITY: usize = 64;

/// 按键事务的唯一封口器。
///
/// 所有方法在同一个会话槽的互斥量内做「核对全部版本 → 一次状态迁移」;
/// 提交闭包也在这把锁内执行,因此同一键的发布原子且只有一次。不同会话
/// 各有一把槽锁,互不排队。
pub struct TransactionRegistry {
    slots: Mutex<std::collections::HashMap<u64, Arc<Mutex<SlotState>>>>,
    audit: Mutex<TransactionAudit>,
}

impl Default for TransactionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TransactionRegistry {
    /// 新建空注册表。
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(std::collections::HashMap::new()),
            audit: Mutex::new(TransactionAudit::default()),
        }
    }

    fn slot(&self, session: u64) -> Arc<Mutex<SlotState>> {
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(slots.entry(session).or_default())
    }

    fn bump(&self, update: impl FnOnce(&mut TransactionAudit)) {
        let mut audit = self.audit.lock().unwrap_or_else(|p| p.into_inner());
        update(&mut audit);
    }

    /// 同一实例内单调分配请求序号。
    pub fn next_request_seq(&self, session: u64) -> u64 {
        let slot = self.slot(session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        state.next_seq = state.next_seq.saturating_add(1);
        state.next_seq
    }

    /// 登记一个新事务;旧 Pending 立即作废,终态不受影响。
    pub fn begin(&self, key: TransactionKey) -> BeginOutcome {
        let slot = self.slot(key.session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((current, phase)) = state.current
            && phase == TransactionPhase::Pending
        {
            if current == key {
                return BeginOutcome::Idempotent;
            }
            // 旧请求不能反过来替换更新的 Pending;重连换了实例才允许重来。
            if key.incarnation < current.incarnation
                || (key.incarnation == current.incarnation
                    && key.request_seq <= current.request_seq)
            {
                let duplicate = key.incarnation == current.incarnation
                    && key.request_seq == current.request_seq;
                drop(state);
                self.bump(|audit| {
                    if duplicate {
                        audit.rejected_duplicate = audit.rejected_duplicate.saturating_add(1);
                    } else {
                        audit.rejected_stale = audit.rejected_stale.saturating_add(1);
                    }
                });
                return if duplicate {
                    BeginOutcome::RejectedDuplicate
                } else {
                    BeginOutcome::RejectedStale
                };
            }
            state.current = Some((key, TransactionPhase::Pending));
            drop(state);
            self.bump(|audit| {
                audit.began = audit.began.saturating_add(1);
                audit.replaced_pending = audit.replaced_pending.saturating_add(1);
                audit.cancelled = audit.cancelled.saturating_add(1);
            });
            return BeginOutcome::ReplacedPending;
        }
        // 同一实例只接受更大的请求序号;重连换了 incarnation 后重新开始。
        let previous = state
            .current
            .map(|(key, _)| key)
            .or_else(|| state.last_sealed.map(|(key, _)| key));
        if let Some(previous) = previous
            && previous.session == key.session
            && (key.incarnation < previous.incarnation
                || (key.incarnation == previous.incarnation
                    && key.request_seq <= previous.request_seq))
        {
            let duplicate =
                key.incarnation == previous.incarnation && key.request_seq == previous.request_seq;
            drop(state);
            self.bump(|audit| {
                if duplicate {
                    audit.rejected_duplicate = audit.rejected_duplicate.saturating_add(1);
                } else {
                    audit.rejected_stale = audit.rejected_stale.saturating_add(1);
                }
            });
            return if duplicate {
                BeginOutcome::RejectedDuplicate
            } else {
                BeginOutcome::RejectedStale
            };
        }
        state.current = Some((key, TransactionPhase::Pending));
        drop(state);
        self.bump(|audit| {
            audit.began = audit.began.saturating_add(1);
        });
        BeginOutcome::Started
    }

    /// 当前键仍是等待中的事务。
    pub fn is_current(&self, key: TransactionKey) -> bool {
        let slot = self.slot(key.session);
        let state = slot.lock().unwrap_or_else(|p| p.into_inner());
        matches!(
            state.current,
            Some((current, TransactionPhase::Pending)) if current == key
        )
    }

    /// 当前键的状态。
    pub fn phase(&self, key: TransactionKey) -> Option<TransactionPhase> {
        let slot = self.slot(key.session);
        let state = slot.lock().unwrap_or_else(|p| p.into_inner());
        state
            .current
            .filter(|(current, _)| *current == key)
            .map(|(_, phase)| phase)
    }

    /// 最近一次封口。
    pub fn last_sealed(&self, session: u64) -> Option<(TransactionKey, SealKind)> {
        let slot = self.slot(session);
        let state = slot.lock().unwrap_or_else(|p| p.into_inner());
        state.last_sealed
    }

    /// 封口历史;只含键与页类型。
    pub fn history(&self, session: u64) -> Vec<(TransactionKey, SealKind)> {
        let slot = self.slot(session);
        let state = slot.lock().unwrap_or_else(|p| p.into_inner());
        state.history.iter().copied().collect()
    }

    /// 只用基础页封口。
    pub fn seal(&self, key: TransactionKey, kind: SealKind) -> CommitOutcome {
        let slot = self.slot(key.session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(outcome) = Self::check(&state, key, kind) {
            drop(state);
            self.record_rejection(outcome);
            return outcome;
        }
        Self::finish(&mut state, kind);
        drop(state);
        self.record_seal(kind);
        CommitOutcome::Committed
    }

    /// 唯一提交点:只有当前 Pending 且键完全一致时才执行闭包。
    ///
    /// 闭包返回 `false` 时按基础页封口;闭包 panic 时也先撤销 Pending 再
    /// 继续展开,绝不把状态留在可被迟到结果命中的 Pending。
    pub fn commit_with<F>(&self, key: TransactionKey, kind: SealKind, commit: F) -> CommitOutcome
    where
        F: FnOnce() -> bool,
    {
        let slot = self.slot(key.session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(outcome) = Self::check(&state, key, kind) {
            drop(state);
            self.record_rejection(outcome);
            return outcome;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(commit));
        match result {
            Ok(true) => {
                Self::finish(&mut state, kind);
                drop(state);
                self.record_seal(kind);
                CommitOutcome::Committed
            }
            Ok(false) => {
                Self::finish(&mut state, SealKind::Base);
                drop(state);
                self.record_seal(SealKind::Base);
                CommitOutcome::FellBackToBase
            }
            Err(payload) => {
                Self::finish(&mut state, SealKind::Base);
                drop(state);
                self.record_seal(SealKind::Base);
                std::panic::resume_unwind(payload)
            }
        }
    }

    /// 撤销当前 Pending;已封口的键不回退。
    pub fn cancel(&self, key: TransactionKey, reason: CancelReason) -> bool {
        let _ = reason;
        let slot = self.slot(key.session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        let Some((current, phase)) = state.current else {
            return false;
        };
        if current != key || phase != TransactionPhase::Pending {
            return false;
        }
        state.current = Some((key, TransactionPhase::Cancelled));
        drop(state);
        self.bump(|audit| {
            audit.cancelled = audit.cancelled.saturating_add(1);
        });
        true
    }

    /// 撤销某会话实例的在途事务。
    pub fn cancel_session(&self, session: u64, incarnation: u64, reason: CancelReason) -> bool {
        let _ = reason;
        let slot = self.slot(session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        let Some((current, phase)) = state.current else {
            return false;
        };
        if !current.is_same_instance(session, incarnation) || phase != TransactionPhase::Pending {
            return false;
        }
        state.current = Some((current, TransactionPhase::Cancelled));
        drop(state);
        self.bump(|audit| {
            audit.cancelled = audit.cancelled.saturating_add(1);
        });
        true
    }

    /// 重连后丢弃整个会话槽;旧事务不再可能命中。
    pub fn forget_session(&self, session: u64) {
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        slots.remove(&session);
    }

    /// 记录一次真实的无截止等待(正常路径必须为 0)。
    pub fn record_unbounded_wait(&self) {
        self.bump(|audit| {
            audit.unbounded_wait = audit.unbounded_wait.saturating_add(1);
        });
    }

    /// 审计快照。
    pub fn audit(&self) -> TransactionAudit {
        *self.audit.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn check(state: &SlotState, key: TransactionKey, kind: SealKind) -> Result<(), CommitOutcome> {
        let Some((current, phase)) = state.current else {
            return Err(CommitOutcome::RejectedStale);
        };
        if current != key {
            let late = current.is_same_instance(key.session, key.incarnation)
                && key.request_seq < current.request_seq;
            return Err(if late {
                CommitOutcome::RejectedLate
            } else {
                CommitOutcome::RejectedStale
            });
        }
        match phase {
            TransactionPhase::Pending => Ok(()),
            TransactionPhase::SealedBase if kind == SealKind::Base => {
                Err(CommitOutcome::RejectedDuplicate)
            }
            TransactionPhase::SealedBase => Err(CommitOutcome::RejectedLate),
            TransactionPhase::SealedEnhanced => Err(CommitOutcome::RejectedDuplicate),
            TransactionPhase::Cancelled => Err(CommitOutcome::RejectedStale),
        }
    }

    fn finish(state: &mut SlotState, kind: SealKind) {
        if let Some((key, _)) = state.current {
            state.current = Some((key, kind.phase()));
            state.last_sealed = Some((key, kind));
            state.history.push_back((key, kind));
            while state.history.len() > HISTORY_CAPACITY {
                state.history.pop_front();
            }
        }
    }

    fn record_seal(&self, kind: SealKind) {
        self.bump(|audit| match kind {
            SealKind::Base => audit.sealed_base = audit.sealed_base.saturating_add(1),
            SealKind::Enhanced => {
                audit.sealed_enhanced = audit.sealed_enhanced.saturating_add(1);
            }
        });
    }

    fn record_rejection(&self, outcome: CommitOutcome) {
        self.bump(|audit| match outcome {
            CommitOutcome::RejectedLate => {
                audit.rejected_late = audit.rejected_late.saturating_add(1);
            }
            CommitOutcome::RejectedStale => {
                audit.rejected_stale = audit.rejected_stale.saturating_add(1);
            }
            CommitOutcome::RejectedDuplicate => {
                audit.rejected_duplicate = audit.rejected_duplicate.saturating_add(1);
            }
            CommitOutcome::Committed | CommitOutcome::FellBackToBase => {}
        });
    }
}

/// 已见候选页的指纹;只装哈希与条数,不装正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplayFingerprint {
    /// 内联文本的稳定哈希。
    pub preedit_hash: u64,
    /// 候选名单的稳定哈希。
    pub candidates_hash: u64,
    /// 候选条数。
    pub candidate_count: usize,
}

/// 一次 UI 轮询页的裁决。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplayDecision {
    /// 首次见到这一页,已封口。
    Accepted,
    /// 同一页重复到达,不触发任何更新。
    Duplicate,
    /// 同一输入代次内的改序/覆盖,必须拒绝。
    RejectedReorder,
    /// 旧页或旧版本,必须拒绝。
    RejectedStale,
    /// 输入代次/会话已换,重新封口。
    Reset,
}

impl DisplayDecision {
    /// 是否允许把这一页写进 UI。
    pub const fn applied(self) -> bool {
        matches!(self, Self::Accepted | Self::Reset)
    }
}

/// 可见候选页的封口状态。
///
/// 一旦同一输入代次内封口,后续轮询、迟到回复、同版本重复包都不能改序
/// 或覆盖;只有换了会话/客户端或输入代次才允许重新封口。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplaySeal {
    session: u64,
    client_id: u32,
    input_revision: u64,
    publication_revision: u64,
    fingerprint: DisplayFingerprint,
    sealed: bool,
}

impl DisplaySeal {
    /// 当前封口的发布版本。
    pub const fn publication_revision(self) -> u64 {
        self.publication_revision
    }

    /// 是否已封口。
    pub const fn is_sealed(self) -> bool {
        self.sealed
    }

    /// 观察一页应答并给出裁决;只有 `Accepted`/`Reset` 允许落地。
    pub fn observe(
        &mut self,
        session: u64,
        client_id: u32,
        input_revision: u64,
        publication_revision: u64,
        fingerprint: DisplayFingerprint,
    ) -> DisplayDecision {
        if !self.sealed {
            self.seal(
                session,
                client_id,
                input_revision,
                publication_revision,
                fingerprint,
            );
            return DisplayDecision::Accepted;
        }
        if self.session != session || self.client_id != client_id {
            self.seal(
                session,
                client_id,
                input_revision,
                publication_revision,
                fingerprint,
            );
            return DisplayDecision::Reset;
        }
        if self.input_revision != input_revision {
            // 新的一轮输入:允许重新封口;旧版本仍然不能倒着写回。
            if publication_revision < self.publication_revision {
                return DisplayDecision::RejectedStale;
            }
            self.seal(
                session,
                client_id,
                input_revision,
                publication_revision,
                fingerprint,
            );
            return DisplayDecision::Reset;
        }
        if publication_revision < self.publication_revision {
            return DisplayDecision::RejectedStale;
        }
        if fingerprint != self.fingerprint {
            // 同一输入代次内任何候选变化都是改序/覆盖,一律拒绝。
            return DisplayDecision::RejectedReorder;
        }
        if publication_revision > self.publication_revision {
            // 页内容完全相同,只是发布版本前进:记下新版本,但不重绘。
            self.publication_revision = publication_revision;
        }
        DisplayDecision::Duplicate
    }

    fn seal(
        &mut self,
        session: u64,
        client_id: u32,
        input_revision: u64,
        publication_revision: u64,
        fingerprint: DisplayFingerprint,
    ) {
        self.session = session;
        self.client_id = client_id;
        self.input_revision = input_revision;
        self.publication_revision = publication_revision;
        self.fingerprint = fingerprint;
        self.sealed = true;
    }
}

/// 准入保护桶。一个候选可以命中多个桶,但只按 ID 准入一次。
///
/// 顺序即轮转顺序,与规格 5B.3 的表格一致;`Other` 只收没有任何保护证据且
/// 不在基础排名配额内的候选,使用剩余预算。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Bucket {
    /// 基础分领先段(按基础分排序的前 [`AdmissionConfig::leading_slots`] 条)。
    BaseRank,
    /// 精确词典与完整读音。
    ExactReading,
    /// 高潜力组合。
    Composition,
    /// 右边界高收益。
    RightBoundary,
    /// 真实整句确认。
    WholeConfirmation,
    /// 纠错与不同切分。
    Correction,
    /// 其他:剩余预算。
    Other,
}

impl Bucket {
    /// 桶总数。
    pub const COUNT: usize = 7;

    /// 全部桶,顺序即轮转顺序。
    pub const ALL: [Self; Self::COUNT] = [
        Self::BaseRank,
        Self::ExactReading,
        Self::Composition,
        Self::RightBoundary,
        Self::WholeConfirmation,
        Self::Correction,
        Self::Other,
    ];

    /// 稳定的诊断标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::BaseRank => "base_rank",
            Self::ExactReading => "exact_reading",
            Self::Composition => "composition",
            Self::RightBoundary => "right_boundary",
            Self::WholeConfirmation => "whole_confirmation",
            Self::Correction => "correction",
            Self::Other => "other",
        }
    }
}

/// 各保护桶的配额;`Other` 没有配额,使用剩余预算。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BucketQuotas {
    /// 基础排名。
    pub base_rank: usize,
    /// 精确词典与完整读音。
    pub exact_reading: usize,
    /// 高潜力组合。
    pub composition: usize,
    /// 右边界高收益。
    pub right_boundary: usize,
    /// 真实整句确认。
    pub whole_confirmation: usize,
    /// 纠错与不同切分。
    pub correction: usize,
}

impl Default for BucketQuotas {
    fn default() -> Self {
        Self {
            base_rank: BASE_RANK_QUOTA,
            exact_reading: EXACT_READING_QUOTA,
            composition: COMPOSITION_QUOTA,
            right_boundary: RIGHT_BOUNDARY_QUOTA,
            whole_confirmation: WHOLE_CONFIRMATION_QUOTA,
            correction: CORRECTION_QUOTA,
        }
    }
}

impl BucketQuotas {
    /// 某个桶的配额;`Other` 返回 `usize::MAX`,由候选总数限制。
    pub const fn of(self, bucket: Bucket) -> usize {
        match bucket {
            Bucket::BaseRank => self.base_rank,
            Bucket::ExactReading => self.exact_reading,
            Bucket::Composition => self.composition,
            Bucket::RightBoundary => self.right_boundary,
            Bucket::WholeConfirmation => self.whole_confirmation,
            Bucket::Correction => self.correction,
            Bucket::Other => usize::MAX,
        }
    }
}

/// 一次准入的配置;默认值就是 5B.3 的初始最大限制与配额。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionConfig {
    /// 最多准入多少条候选。
    pub max_candidates: usize,
    /// 最多展开多少个字符前缀 Trie 节点。
    pub max_trie_nodes: usize,
    /// 各保护桶配额。
    pub quotas: BucketQuotas,
    /// 基础分领先段占候选上限的百分比(`0` 表示全部交给保护桶轮转)。
    pub leading_percent: usize,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            max_candidates: MAX_CANDIDATES,
            max_trie_nodes: MAX_TRIE_NODES,
            quotas: BucketQuotas::default(),
            leading_percent: LEADING_PERCENT,
        }
    }
}

impl AdmissionConfig {
    /// 用本帧预算收紧候选与节点上限。预算只能收紧,不能放宽配置。
    pub fn within_budget(self, budget: &ScoreBudget) -> Self {
        Self {
            max_candidates: self.max_candidates.min(budget.max_candidates),
            max_trie_nodes: self.max_trie_nodes.min(budget.max_trie_nodes),
            quotas: self.quotas,
            leading_percent: self.leading_percent,
        }
    }

    /// 基础分领先段的名额。
    ///
    /// 池装得下候选上限时没有取舍,整池按名次进来;否则按
    /// [`Self::leading_percent`] 取整,并受 [`BucketQuotas::base_rank`] 与候选
    /// 上限两个绝对值约束。`leading_percent` 为 0 时领先段为空,名额全部交给
    /// 保护桶轮转。
    pub fn leading_slots(self, pool_len: usize) -> usize {
        let cap = self.max_candidates;
        if pool_len <= cap {
            return cap.min(pool_len);
        }
        let percent = self.leading_percent.min(100);
        if percent == 0 {
            return 0;
        }
        let share = cap.saturating_mul(percent).saturating_add(50) / 100;
        share
            .max(1)
            .min(self.quotas.base_rank)
            .min(cap)
            .min(pool_len)
    }
}

/// 一条准入结果:池内身份与把它拉进来的保护桶。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admission {
    /// 候选身份。
    pub id: CandidateId,
    /// 从哪个保护桶准入。
    pub bucket: Bucket,
}

/// 一次准入的完整规划。
///
/// 条目顺序就是模型应当看到的准入顺序;[`Self::ids`] 可直接构造评分请求。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdmissionPlan {
    entries: Vec<Admission>,
    trie_nodes: usize,
    deferred: usize,
    truncated: bool,
    cancelled: bool,
}

impl AdmissionPlan {
    /// 准入条目,按准入顺序。
    pub fn entries(&self) -> &[Admission] {
        &self.entries
    }

    /// 准入顺序的候选身份。
    pub fn ids(&self) -> impl Iterator<Item = CandidateId> + '_ {
        self.entries.iter().map(|entry| entry.id)
    }

    /// 准入条数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 没有准入任何候选。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 准入候选展开的真实字符前缀节点数(不含根)。
    pub fn trie_nodes(&self) -> usize {
        self.trie_nodes
    }

    /// 池内没有准入的候选条数。
    pub fn deferred(&self) -> usize {
        self.deferred
    }

    /// 是否有候选因候选或 Trie 节点上限被跳过。
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// 是否因协作取消/剩余预算耗尽而提前停止。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// 某个候选是否准入。
    pub fn contains(&self, id: CandidateId) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    /// 某个候选由哪个桶准入。
    pub fn bucket_of(&self, id: CandidateId) -> Option<Bucket> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.bucket)
    }

    /// 某个桶实际准入了多少条。
    pub fn count(&self, bucket: Bucket) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.bucket == bucket)
            .count()
    }
}

/// 用默认配置准入候选。
///
/// `base_scores` 按 `CandidateId` 给出基础分,顺序不限;重复 ID 保留最高分,
/// 池外的 ID 忽略,没有给分的池内候选排在最后并以基础分最低处理(没有分就是
/// 没有排名证据)。本函数不读取 [`crate::Eligibility`]:模型资格由准入规划
/// 写入,而不是准入前再读一遍。
pub fn admit_candidates(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
) -> AdmissionPlan {
    admit_with(pool, base_scores, budget, AdmissionConfig::default())
}

/// 用显式配置准入候选;预算只能收紧配置的上限。
///
/// 顺序固定为「基础分领先段 → 保护桶轮转」:领先段按名次先收,保证小预算下
/// 基础分领先项不会被名次很靠后的保护候选挤掉;剩余名额才按保护桶轮转,
/// 每条候选只准入一次。两段共用同一个 Trie 节点预算,超预算的候选只跳过自己。
pub fn admit_with(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
) -> AdmissionPlan {
    admit_with_until(pool, base_scores, budget, config, &mut || false)
}

/// 带协作取消点的准入:闭包返回 `true` 时在下一个批/档边界停止。
///
/// 取消不是错误:已经准入的条目在本次预算内仍然有效,但不再继续展开
/// 更深的桶或候选;`AdmissionPlan::is_cancelled()` 标出这一次是提前停止。
/// 检查按小步长进行(不是每条候选一次),避免把取消探测本身做成热点。
/// 超时/新键到达时调用方应尽早返回基础页,不得排队拖慢下一个键。
pub fn admit_candidates_until<F>(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    cancelled: F,
) -> AdmissionPlan
where
    F: FnMut() -> bool,
{
    admit_with_until(
        pool,
        base_scores,
        budget,
        AdmissionConfig::default(),
        cancelled,
    )
}

/// [`admit_candidates_until`] 的显式配置版本。
pub fn admit_with_until<F>(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
    mut cancelled: F,
) -> AdmissionPlan
where
    F: FnMut() -> bool,
{
    let config = config.within_budget(budget);
    let ranked = rank_by_base_score(pool, base_scores);
    let leading = config.leading_slots(pool.len());
    let mut stopped = false;
    let mut filler = Filler {
        pool,
        entries: Vec::with_capacity(config.max_candidates.min(pool.len())),
        admitted: HashSet::new(),
        prefixes: HashSet::new(),
        trie_nodes: 0,
        max_trie_nodes: config.max_trie_nodes,
        truncated: false,
    };

    // 第 1 段:基础分领先段。名次就是证据,不再按桶重新分配。
    for (index, &(id, _)) in ranked.iter().take(leading).enumerate() {
        if index % CANCEL_CHECK_STRIDE == 0 && cancelled() {
            stopped = true;
            break;
        }
        filler.try_admit(id, Bucket::BaseRank);
    }

    // 第 2 段:领先段之外的保护桶。一个候选只进一个桶:按第一保护证据归类,
    // 没有保护证据的进 `Other`(它们仍按名次排队,只是排在所有桶之后)。
    let mut lists: [Vec<CandidateId>; Bucket::COUNT] = std::array::from_fn(|_| Vec::new());
    if !stopped {
        for &(id, _) in ranked.iter().skip(leading) {
            let Some(candidate) = pool.get(id) else {
                continue;
            };
            let bucket = protection_of(candidate).unwrap_or(Bucket::Other);
            lists[bucket as usize].push(id);
        }

        let mut cursors = [0usize; Bucket::COUNT];
        let mut used = [0usize; Bucket::COUNT];
        'rotation: loop {
            if cancelled() {
                stopped = true;
                break;
            }
            let mut progressed = false;
            for (slot, bucket) in Bucket::ALL.into_iter().enumerate() {
                let quota = config.quotas.of(bucket);
                while used[slot] < quota {
                    if cancelled() {
                        stopped = true;
                        break 'rotation;
                    }
                    let Some(&id) = lists[slot].get(cursors[slot]) else {
                        break;
                    };
                    cursors[slot] += 1;
                    if filler.entries.len() >= config.max_candidates {
                        filler.truncated = true;
                        break 'rotation;
                    }
                    if filler.try_admit(id, bucket) {
                        used[slot] += 1;
                        progressed = true;
                        break;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    let trie_nodes = filler.trie_nodes;
    let truncated = filler.truncated;
    let entries = filler.entries;
    AdmissionPlan {
        deferred: pool.len().saturating_sub(entries.len()),
        entries,
        trie_nodes,
        truncated,
        cancelled: stopped,
    }
}

/// 协作取消检查步长;每 4 条候选看一次时钟/取消标志。
const CANCEL_CHECK_STRIDE: usize = 4;

/// 准入填充器:两段共用同一份已准入集合与字符前缀 Trie 预算。
struct Filler<'pool> {
    pool: &'pool CandidatePool,
    entries: Vec<Admission>,
    admitted: HashSet<CandidateId>,
    prefixes: HashSet<&'pool str>,
    trie_nodes: usize,
    max_trie_nodes: usize,
    truncated: bool,
}

impl<'pool> Filler<'pool> {
    /// 准入一条候选;装不进节点预算时只跳过自己。
    fn try_admit(&mut self, id: CandidateId, bucket: Bucket) -> bool {
        if self.admitted.contains(&id) {
            return false;
        }
        let pool = self.pool;
        let Some(candidate) = pool.get(id) else {
            return false;
        };
        let cost = trie_cost(&candidate.text, &self.prefixes);
        if self.trie_nodes + cost > self.max_trie_nodes {
            self.truncated = true;
            return false;
        }
        trie_add(&candidate.text, &mut self.prefixes);
        self.trie_nodes += cost;
        self.admitted.insert(id);
        self.entries.push(Admission { id, bucket });
        true
    }
}

/// 按实测单线程 CPU 耗时校准的准入预算配置。
///
/// 阈值不是按剩余时间的固定比例估计,而是由真实评分耗时的 P50/P95 与
/// 融合/发布耗时共同决定:[`Self::fusion_reserve_us`] 既从 `remaining_us` 里
/// 扣除,也是评分专用截止线与绝对截止线之间的距离。低于
/// `fusion_reserve_us + min_score_us` 时不再启动模型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CostBudgetConfig {
    /// 留给融合与发布的真实预留微秒。
    pub fusion_reserve_us: u64,
    /// 低于 `fusion_reserve_us + min_score_us` 时放弃评分。
    pub min_score_us: u64,
    /// 正常批次(开右文)的剩余时间下限。
    pub normal_threshold_us: u64,
    /// 缩减批次的剩余时间下限。
    pub reduced_threshold_us: u64,
    /// 正常批次的候选上限。
    pub normal_candidates: usize,
    /// 缩减批次的候选上限。
    pub reduced_candidates: usize,
    /// 小批次的候选上限。
    pub small_candidates: usize,
    /// 正常批次的 Trie 节点上限。
    pub normal_trie_nodes: usize,
    /// 缩减批次的 Trie 节点上限。
    pub reduced_trie_nodes: usize,
    /// 小批次的 Trie 节点上限。
    pub small_trie_nodes: usize,
}

impl CostBudgetConfig {
    /// AR 续写预设:按单线程评分 P50/P95 与融合发布实测校准。
    ///
    /// 扣除 2ms 融合预留后:剩余 ≥8ms → 32 候选 / 512 trie / 开右文;
    /// 5～8ms → 20 候选 / 256 trie / 关右文;3.5～5ms → 12 候选 /
    /// 128 trie / 关右文;低于 3.5ms 走基础结果。
    pub const fn production_ar() -> Self {
        Self {
            fusion_reserve_us: 2_000,
            min_score_us: 1_500,
            normal_threshold_us: 8_000,
            reduced_threshold_us: 5_000,
            normal_candidates: 32,
            reduced_candidates: 20,
            small_candidates: 12,
            normal_trie_nodes: 512,
            reduced_trie_nodes: 256,
            small_trie_nodes: 128,
        }
    }

    /// 双向/填空预设:双向评分更快,阈值相应下移。
    ///
    /// 扣除 2ms 融合预留后:剩余 ≥6ms → 32 候选 / 512 trie / 开右文;
    /// 4～6ms → 20 候选 / 256 trie / 关右文;3～4ms → 12 候选 /
    /// 128 trie / 关右文;低于 3ms 走基础结果。
    pub const fn production_bidirectional() -> Self {
        Self {
            fusion_reserve_us: 2_000,
            min_score_us: 1_000,
            normal_threshold_us: 6_000,
            reduced_threshold_us: 4_000,
            normal_candidates: 32,
            reduced_candidates: 20,
            small_candidates: 12,
            normal_trie_nodes: 512,
            reduced_trie_nodes: 256,
            small_trie_nodes: 128,
        }
    }
}

/// 按真实 CPU 耗时校准的剩余时间预算;不足最小评分窗口返回 `None`。
///
/// 阈值来自 [`CostBudgetConfig`]:正常档开右文,缩减与小批次关右文。
/// `remaining_us` 会扣掉 `fusion_reserve_us`,并且至少为 1µs,避免 `0` 被
/// 解释成「没有时间上限」。
pub fn budget_for_cost_remaining_us(
    remaining_us: u64,
    config: &CostBudgetConfig,
) -> Option<ScoreBudget> {
    let window_us = scoring_window_us(remaining_us, config)?;
    let (max_candidates, max_trie_nodes, allow_right_context) =
        match classify_cost_remaining_us(remaining_us, config) {
            BudgetBand::Closed => return None,
            BudgetBand::Normal => (config.normal_candidates, config.normal_trie_nodes, true),
            BudgetBand::Reduced => (config.reduced_candidates, config.reduced_trie_nodes, false),
            BudgetBand::Small => (config.small_candidates, config.small_trie_nodes, false),
        };
    Some(ScoreBudget {
        max_candidates,
        max_trie_nodes,
        remaining_us: u32::try_from(window_us.max(1)).unwrap_or(u32::MAX),
        allow_right_context,
        max_right_candidates: None,
        max_right_tokens: None,
    })
}

/// 剩余时间对应的评分预算;不足 1ms 返回 `None`,调用方直接使用基础结果。
///
/// 四个档位严格按剩余微秒划分,预算里的 `remaining_us` 是扣掉
/// [`FUSION_RESERVE_US`] 之后真正可以用于评分的部分(至少 1µs,避免
/// `0` 被解释成「没有时间上限」)。右文只在正常批次开启;推理层仍按自己的
/// 有界默认上限选择重点候选。
pub fn budget_for_remaining_us(remaining_us: u64) -> Option<ScoreBudget> {
    let (max_candidates, max_trie_nodes, allow_right_context) = match remaining_us {
        NORMAL_SCORE_US.. => (MAX_CANDIDATES, MAX_TRIE_NODES, true),
        REDUCED_SCORE_US..NORMAL_SCORE_US => {
            (REDUCED_MAX_CANDIDATES, REDUCED_MAX_TRIE_NODES, false)
        }
        MIN_SCORE_US..REDUCED_SCORE_US => (SMALL_MAX_CANDIDATES, SMALL_MAX_TRIE_NODES, false),
        _ => return None,
    };
    Some(ScoreBudget {
        max_candidates,
        max_trie_nodes,
        remaining_us: scoring_us(remaining_us),
        allow_right_context,
        max_right_candidates: None,
        max_right_tokens: None,
    })
}

/// 扣掉融合与发布预留之后的可评分微秒;永远不为 0(`0` 表示无限)。
fn scoring_us(remaining_us: u64) -> u32 {
    let usable = remaining_us.saturating_sub(FUSION_RESERVE_US).max(1);
    u32::try_from(usable).unwrap_or(u32::MAX)
}

/// 准入覆盖层优先级:中文/混输整串优先于英文整词,整串优先于前缀短词。
///
/// 短前缀的累计对数概率天然高于长整句(少几个字少扣十几 nat),英文 Zipf 分
/// 又为正值;不分层直接按裸基础分截断会把有限神经预算全耗在单字前缀和英文上。
fn admission_tier(candidate: &Candidate) -> u8 {
    if candidate.coverage.kind == Coverage::Whole {
        if candidate.source.is_english() || candidate.language == Language::English {
            1
        } else {
            2
        }
    } else {
        0
    }
}

/// 按「覆盖层优先级 → 基础分降序 → 候选 ID」排名;没有分数的候选排最后。
///
/// 这是准入的第一阶段顺序,也是审计工具判读「gold 的基础分名次」的唯一口径;
/// 让外部审计读到与准入完全相同的名次,避免各写一份排序规则。
pub fn rank_by_base_score(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
) -> Vec<(CandidateId, f64)> {
    let mut best: Vec<Option<f64>> = vec![None; pool.len()];
    for &(id, score) in base_scores {
        let Some(slot) = best.get_mut(id.index()) else {
            continue;
        };
        // 重复 ID 保留最高分,避免输入顺序改变名次。
        *slot = match *slot {
            Some(previous) if !score.total_cmp(&previous).is_gt() => Some(previous),
            _ => Some(score),
        };
    }
    let mut ranked: Vec<(CandidateId, u8, f64)> = pool
        .iter()
        .map(|candidate| {
            (
                candidate.id,
                admission_tier(candidate),
                best[candidate.id.index()].unwrap_or(f64::NEG_INFINITY),
            )
        })
        .collect();
    ranked.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| right.2.total_cmp(&left.2))
            .then_with(|| left.0.cmp(&right.0))
    });
    ranked
        .into_iter()
        .map(|(id, _, score)| (id, score))
        .collect()
}

/// 精确词典 + 完整读音:没有简拼、模糊、手误或补全的完整读法。
fn has_exact_reading(candidate: &Candidate) -> bool {
    candidate.dictionary.trusted_reading
        && candidate.reading.exact
        && matches!(
            candidate.reading.kind,
            ReadingKind::FullPinyin | ReadingKind::EnglishExact
        )
}

/// 高潜力组合:最优路径就是多词/多字拼接,而不是单条整词。
fn is_composition(candidate: &Candidate) -> bool {
    candidate.lexical.has_composition
        && matches!(
            candidate.lexical.primary_form,
            LexicalForm::Composed { .. } | LexicalForm::LearnedPhrase
        )
}

/// 右边界高收益:右边界分或右词/右字分项为正。
fn has_right_boundary_gain(candidate: &Candidate) -> bool {
    let evidence = candidate.language_evidence;
    evidence.boundary > 0.0 || evidence.right_word + evidence.right_char > 0.0
}

/// 真实整句确认:只有用户明确确认过整句才成立。
fn has_whole_confirmation(candidate: &Candidate) -> bool {
    candidate.personal.has_whole_confirmation()
}

/// 纠错候选的读法证据。
///
/// 手误、模糊改动与学习层纠正标记都是「这条候选不是按原样读出来的」。
/// 「不同切分」不是读法事实:一条多词组合路径本身就是与整词不同的切分,归
/// [`Bucket::Composition`] 保护;同一输入上的多种切分需要跨候选分组,准入不
/// 做这种展示层的事。
fn needs_correction(candidate: &Candidate) -> bool {
    candidate.learning.correction
        || matches!(candidate.reading.kind, ReadingKind::Typo)
        || candidate.reading.edits > 0
}

/// 一个候选的第一保护桶。
///
/// 优先级从最具体的事实到最一般的事实:整句确认 → 右边界 → 精确读法 →
/// 纠错 → 组合路径;都没有就是 [`Bucket::Other`]。一个候选只占一个配额。
///
/// 审计工具用同一个函数回答「这条没准入的 gold 本来靠哪个保护桶进来」,
/// 因此规则只有一份,基准与审计不会各说各话。
pub fn protection_of(candidate: &Candidate) -> Option<Bucket> {
    if has_whole_confirmation(candidate) {
        return Some(Bucket::WholeConfirmation);
    }
    if has_right_boundary_gain(candidate) {
        return Some(Bucket::RightBoundary);
    }
    if has_exact_reading(candidate) {
        return Some(Bucket::ExactReading);
    }
    if needs_correction(candidate) {
        return Some(Bucket::Correction);
    }
    if is_composition(candidate) {
        return Some(Bucket::Composition);
    }
    None
}

/// 一个候选会给批量评分新增多少个 Trie 节点(含完整候选)。
fn trie_cost<'a>(text: &'a str, seen: &HashSet<&'a str>) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut cost = 0;
    for (index, _) in text.char_indices().filter(|(index, _)| *index > 0) {
        if !seen.contains(&text[..index]) {
            cost += 1;
        }
    }
    if !seen.contains(text) {
        cost += 1;
    }
    cost
}

/// 把一个候选的字符前缀记入 Trie 预算。
fn trie_add<'a>(text: &'a str, seen: &mut HashSet<&'a str>) {
    if text.is_empty() {
        return;
    }
    for (index, _) in text.char_indices().filter(|(index, _)| *index > 0) {
        seen.insert(&text[..index]);
    }
    seen.insert(text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Source;
    use crate::candidate::{InputCoverage, Split};

    fn pool_with(
        texts: impl IntoIterator<Item = String>,
        score: impl Fn(usize) -> f64,
    ) -> CandidatePool {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for (index, text) in texts.into_iter().enumerate() {
            let mut candidate = Candidate::new(text, Source::Dictionary);
            candidate.legacy_score = score(index);
            pool.insert(candidate);
        }
        pool
    }

    fn scores(pool: &CandidatePool) -> Vec<(CandidateId, f64)> {
        pool.iter()
            .map(|candidate| (candidate.id, candidate.legacy_score))
            .collect()
    }

    fn unlimited() -> ScoreBudget {
        ScoreBudget::UNLIMITED
    }

    fn mark_exact(candidate: &mut Candidate) {
        candidate.dictionary.trusted_reading = true;
        candidate.reading.exact = true;
        candidate.reading.kind = ReadingKind::FullPinyin;
    }

    fn mark_composition(candidate: &mut Candidate) {
        candidate.lexical.has_composition = true;
        candidate.lexical.primary_form = LexicalForm::Composed {
            word_count: 2,
            single_char_count: 0,
        };
    }

    fn mark_boundary(candidate: &mut Candidate) {
        candidate.language_evidence.boundary = 1.5;
        candidate.language_evidence.right_word = 1.0;
        candidate.language_evidence.right_char = 0.5;
    }

    fn mark_whole(candidate: &mut Candidate) {
        candidate.personal.whole_confirmations = 1;
    }

    fn mark_correction(candidate: &mut Candidate) {
        candidate.learning.correction = true;
        candidate.reading.kind = ReadingKind::Typo;
        candidate.reading.edits = 1;
    }

    fn mark_all(candidate: &mut Candidate) {
        mark_exact(candidate);
        mark_composition(candidate);
        mark_boundary(candidate);
        mark_whole(candidate);
        mark_correction(candidate);
    }

    /// 400 条候选,193 条带不同保护证据:领先段收满配额,轮转把其余桶各收满。
    #[test]
    fn rotation_fills_every_protected_quota_exactly() {
        let mut candidates: Vec<Candidate> = (0..400)
            .map(|index| {
                let mut candidate = Candidate::new(format!("候选{index}"), Source::Dictionary);
                candidate.legacy_score = 400.0 - index as f64;
                match index {
                    96..=127 => mark_exact(&mut candidate),
                    128..=175 => mark_composition(&mut candidate),
                    176..=199 => mark_boundary(&mut candidate),
                    200..=215 => mark_whole(&mut candidate),
                    216..=239 => mark_correction(&mut candidate),
                    _ => {}
                }
                candidate
            })
            .collect();
        assert_eq!(candidates.len(), 400);
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for candidate in candidates.drain(..) {
            pool.insert(candidate);
        }
        let plan = admit_candidates(&pool, &scores(&pool), &unlimited());
        let leading = AdmissionConfig::default().leading_slots(pool.len());
        assert!(leading > 0 && leading < MAX_CANDIDATES, "前提:池比上限大");
        assert_eq!(plan.len(), MAX_CANDIDATES);
        assert_eq!(plan.count(Bucket::BaseRank), leading);
        assert_eq!(plan.count(Bucket::ExactReading), EXACT_READING_QUOTA);
        assert_eq!(plan.count(Bucket::Composition), COMPOSITION_QUOTA);
        assert_eq!(plan.count(Bucket::RightBoundary), RIGHT_BOUNDARY_QUOTA);
        assert_eq!(
            plan.count(Bucket::WholeConfirmation),
            WHOLE_CONFIRMATION_QUOTA
        );
        assert_eq!(plan.count(Bucket::Correction), CORRECTION_QUOTA);
        assert_eq!(
            plan.count(Bucket::Other),
            MAX_CANDIDATES
                - leading
                - EXACT_READING_QUOTA
                - COMPOSITION_QUOTA
                - RIGHT_BOUNDARY_QUOTA
                - WHOLE_CONFIRMATION_QUOTA
                - CORRECTION_QUOTA
        );
        assert_eq!(plan.deferred(), 400 - MAX_CANDIDATES);
        assert!(plan.truncated(), "400 条超过候选上限");
        let mut ids: Vec<CandidateId> = plan.ids().collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), plan.len(), "ID 严格去重");

        // 两段结构:领先段全按名次进来,之后才是保护桶轮转。
        assert!(
            plan.entries()[..leading]
                .iter()
                .all(|entry| entry.bucket == Bucket::BaseRank),
            "领先段只按基础分名次,不再和名次 96 之后的候选抢槽位"
        );
        let tail: Vec<Bucket> = plan.entries()[leading..leading + 6]
            .iter()
            .map(|entry| entry.bucket)
            .collect();
        assert_eq!(
            tail,
            [
                Bucket::ExactReading,
                Bucket::Composition,
                Bucket::RightBoundary,
                Bucket::WholeConfirmation,
                Bucket::Correction,
                Bucket::Other,
            ],
            "尾部按桶轮转,基础分桶在领先段之外没有候选"
        );
        assert_eq!(plan.entries()[0].id, CandidateId(0), "最快的第一条最先准入");
    }

    /// 领先段先按名次收满:名次靠前的候选不会被名次很靠后的保护候选挤掉。
    #[test]
    fn the_leading_section_is_admitted_before_the_protected_tail() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for index in 0..200 {
            let mut candidate = Candidate::new(format!("候选{index}"), Source::Dictionary);
            candidate.legacy_score = 1000.0 - index as f64;
            // 名次 150 的候选有精确读法证据,名次 1 的候选没有任何保护证据。
            if index == 150 {
                mark_exact(&mut candidate);
            }
            pool.insert(candidate);
        }
        let budget = ScoreBudget {
            max_candidates: 20,
            ..ScoreBudget::UNLIMITED
        };
        // 显式给 50%:两个档位共用同一份两段规则,百分比只决定切点。
        let config = AdmissionConfig {
            max_candidates: 20,
            leading_percent: 50,
            ..AdmissionConfig::default()
        };
        let plan = admit_with(&pool, &scores(&pool), &budget, config);
        assert_eq!(plan.len(), 20);
        assert_eq!(
            plan.count(Bucket::BaseRank),
            10,
            "B20 领先段 50% = 10 条,全部按名次先进"
        );
        assert!(plan.contains(CandidateId(0)), "名次第一必须准入");
        assert!(
            plan.contains(CandidateId(9)),
            "领先段最后一条也必须准入(旧轮转在此已跳到名次 96+)"
        );
        assert_eq!(
            plan.bucket_of(CandidateId(150)),
            Some(Bucket::ExactReading),
            "尾部仍按保护桶给深名次候选留名额"
        );
        assert_eq!(
            plan.bucket_of(CandidateId(10)),
            Some(Bucket::Other),
            "名额没被保护桶用满时,尾部按名次继续收"
        );
    }

    /// 领先段名额:默认占比、百分比取整、绝对上限与「池装得下就全收」四条规则。
    #[test]
    fn leading_slots_follow_percent_and_absolute_caps() {
        // 默认 8%:B32/B20/B12 分别 3/2/1 条(与同口径消融的切点一致)。
        for (cap, slots) in [(32, 3), (20, 2), (12, 1)] {
            let config = AdmissionConfig {
                max_candidates: cap,
                ..AdmissionConfig::default()
            };
            assert_eq!(
                config.leading_slots(1000),
                slots,
                "B{cap} 默认领先段 = {slots}"
            );
        }
        let config = AdmissionConfig {
            max_candidates: 20,
            leading_percent: 63,
            ..AdmissionConfig::default()
        };
        assert_eq!(config.leading_slots(1000), 13, "B20 63% = 13");
        let config = AdmissionConfig {
            max_candidates: 32,
            leading_percent: 63,
            ..AdmissionConfig::default()
        };
        assert_eq!(config.leading_slots(1000), 20, "B32 63% = 20");
        assert_eq!(
            AdmissionConfig::default().leading_slots(12),
            12,
            "池装得下候选上限时整池按名次进来"
        );

        let config = AdmissionConfig {
            max_candidates: 32,
            leading_percent: 0,
            ..AdmissionConfig::default()
        };
        assert_eq!(config.leading_slots(1000), 0, "0% 表示全部交给保护桶轮转");

        let config = AdmissionConfig {
            max_candidates: 32,
            leading_percent: 100,
            ..AdmissionConfig::default()
        };
        assert_eq!(config.leading_slots(1000), 32, "100% 时领先段吃满上限");

        let config = AdmissionConfig {
            max_candidates: 32,
            leading_percent: 63,
            quotas: BucketQuotas {
                base_rank: 4,
                ..BucketQuotas::default()
            },
            ..AdmissionConfig::default()
        };
        assert_eq!(config.leading_slots(1000), 4, "基础排名配额是绝对上限");
    }

    /// 池装得下候选上限:整池按名次准入,一条不落。
    #[test]
    fn a_pool_that_fits_the_cap_is_admitted_entirely_by_rank() {
        let pool = pool_with((0..30).map(|index| format!("候选{index}")), |index| {
            30.0 - index as f64
        });
        let budget = ScoreBudget {
            max_candidates: 64,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        assert_eq!(plan.len(), 30);
        assert_eq!(plan.count(Bucket::BaseRank), 30);
        assert!(!plan.truncated());
        let ids: Vec<CandidateId> = plan.ids().collect();
        let expected: Vec<CandidateId> = (0..30).map(CandidateId).collect();
        assert_eq!(ids, expected, "整池按名次顺序准入");
    }

    /// 命中多个保护事实的候选只占一个配额,按最具体的事实归类。
    #[test]
    fn a_candidate_matching_several_buckets_gets_exactly_one() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for index in 0..500 {
            let mut candidate = Candidate::new(format!("普通{index}"), Source::Dictionary);
            candidate.legacy_score = 600.0 - index as f64;
            pool.insert(candidate);
        }
        // 池比候选上限大,领先段只有前 96 条;第 501 条同时带全部保护标记,
        // 因此落在领先段之外,只能靠「整句确认」这第一个保护事实进来。
        let mut shared = Candidate::new("共享", Source::Composition);
        shared.legacy_score = 1.0;
        mark_all(&mut shared);
        let shared_id = pool.insert(shared).id();
        let plan = admit_candidates(&pool, &scores(&pool), &unlimited());
        assert_eq!(plan.bucket_of(shared_id), Some(Bucket::WholeConfirmation));
        assert_eq!(
            plan.entries()
                .iter()
                .filter(|entry| entry.id == shared_id)
                .count(),
            1,
            "同一个 ID 只准入一次"
        );
        let mut ids: Vec<CandidateId> = plan.ids().collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), plan.len());
    }

    /// 真实字符前缀成本:共享前缀只算一次,达到节点上限立即停止。
    #[test]
    fn trie_budget_counts_only_fresh_prefixes_and_stops_at_the_cap() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for (index, text) in ["ab", "abc", "abd"].into_iter().enumerate() {
            let mut candidate = Candidate::new(text, Source::Dictionary);
            candidate.legacy_score = 10.0 - index as f64;
            pool.insert(candidate);
        }
        let budget = ScoreBudget {
            max_trie_nodes: 4,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        assert_eq!(plan.len(), 3);
        // ab → 2 个节点;abc → 只多 "abc";abd → 只多 "abd"。
        assert_eq!(plan.trie_nodes(), 4);
        assert!(!plan.truncated());

        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for index in 0..10 {
            let mut candidate = Candidate::new(format!("字{index}"), Source::Dictionary);
            candidate.legacy_score = 100.0 - index as f64;
            pool.insert(candidate);
        }
        let budget = ScoreBudget {
            max_trie_nodes: 5,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        // 第一条 "字0" 占 "字"+"字0" 两个节点,之后每条只多一个全串节点;
        // 节点上限 5 正好装下四条,第五条放不下就停。
        assert_eq!(plan.len(), 4);
        assert_eq!(plan.trie_nodes(), 5);
        assert!(plan.truncated());
    }

    /// 单条候选装不进剩余 Trie 预算时只跳过它,轮转继续准入更短的候选。
    #[test]
    fn trie_budget_skips_expensive_candidates_instead_of_stopping_the_rotation() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        // 基础排名顺序:先是单个就超过节点上限的长候选,再是共享 "ab" 前缀
        // 的短候选;最后一条的全部前缀都已出现,成本为 0。
        for (index, text) in ["abcdefgh", "abc", "abd", "ab"].into_iter().enumerate() {
            let mut candidate = Candidate::new(text, Source::Dictionary);
            candidate.legacy_score = 10.0 - index as f64;
            pool.insert(candidate);
        }
        let budget = ScoreBudget {
            max_trie_nodes: 4,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        let ids: Vec<CandidateId> = plan.ids().collect();
        assert_eq!(
            ids,
            [CandidateId(1), CandidateId(2), CandidateId(3)],
            "长候选被跳过,成本 1 与成本 0 的短候选继续准入"
        );
        assert!(plan.truncated(), "确有候选因节点预算被跳过");
        assert_eq!(plan.trie_nodes(), 4, "最后一条共享前缀,不增节点");
        assert_eq!(plan.len(), 3);
        assert!(plan.trie_nodes() <= budget.max_trie_nodes);
        assert!(plan.len() <= budget.max_candidates);
    }

    /// 准入从不执行展示用的近似家族限制。
    #[test]
    fn admission_never_applies_the_display_family_budget() {
        let texts = ["他家电话是多少啊", "她家电话是多少啊", "它家电话是多少啊"]
            .into_iter()
            .chain(["塔家电话是多少啊", "塌家电话是多少啊"]);
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for (index, text) in texts.enumerate() {
            let mut candidate = Candidate::new(text, Source::Composition);
            candidate.coverage = InputCoverage::whole(text.len(), text.len(), 8);
            candidate.split = Split {
                words: vec![text.to_string()],
                syllables: vec![(0, 3); 8],
            };
            candidate.lexical.has_composition = true;
            candidate.lexical.primary_form = LexicalForm::Composed {
                word_count: 2,
                single_char_count: 0,
            };
            candidate.learning.key = Some("ta'jia'dian'hua'shi'duo'shao'a".into());
            candidate.legacy_score = 10.0 - index as f64;
            pool.insert(candidate);
        }
        let anchor = pool.get(CandidateId(0)).unwrap();
        let sibling = pool.get(CandidateId(1)).unwrap();
        assert!(
            crate::family::same_family(anchor, sibling),
            "前提:这些候选属于同一个近似家族"
        );
        let plan = admit_candidates(&pool, &scores(&pool), &unlimited());
        assert_eq!(plan.len(), 5, "家族限制只属于展示层,不能裁掉模型候选");
    }

    /// 池外 ID 忽略,重复 ID 保留最高分,没给分的候选排在最后。
    #[test]
    fn base_scores_are_ranked_deterministically() {
        let pool = pool_with(
            ["甲", "乙", "丙"].map(str::to_string),
            |index| match index {
                0 => 15.0,
                1 => 1.0,
                _ => 2.0,
            },
        );
        let plan = admit_candidates(
            &pool,
            &[
                (CandidateId(2), 10.0),
                (CandidateId(2), 20.0),
                (CandidateId(999), 99.0),
                (CandidateId(0), 15.0),
            ],
            &unlimited(),
        );
        let ids: Vec<CandidateId> = plan.ids().collect();
        assert_eq!(ids, [CandidateId(2), CandidateId(0), CandidateId(1)]);
        assert_eq!(plan.len(), 3, "池外 ID 不占名额");

        let pool = pool_with(["甲", "乙"].map(str::to_string), |_| 0.0);
        let plan = admit_candidates(&pool, &[], &unlimited());
        assert_eq!(plan.len(), 2, "没有基础分也仍可准入");
        assert_eq!(
            plan.count(Bucket::BaseRank),
            2,
            "小池整池都在基础排名配额内"
        );
    }

    /// 预算只能收紧上限,配额不变。
    #[test]
    fn the_frame_budget_can_only_tighten_the_plan() {
        let pool = pool_with((0..50).map(|index| format!("候选{index}")), |index| {
            50.0 - index as f64
        });
        let budget = ScoreBudget {
            max_candidates: 7,
            max_trie_nodes: 512,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        assert_eq!(plan.len(), 7);
        assert!(plan.truncated());
        assert!(plan.count(Bucket::BaseRank) <= BASE_RANK_QUOTA);

        let budget = ScoreBudget {
            max_candidates: usize::MAX,
            max_trie_nodes: 0,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        assert!(plan.is_empty());
        assert!(plan.truncated());

        let config = AdmissionConfig {
            max_candidates: 10,
            max_trie_nodes: 10,
            ..AdmissionConfig::default()
        };
        let tight = admit_with(&pool, &scores(&pool), &unlimited(), config);
        assert!(tight.len() <= 10);
        assert!(tight.trie_nodes() <= 10);
    }

    /// 四档动态预算:阈值精确覆盖,预算随剩余时间单调收紧。
    #[test]
    fn dynamic_budget_covers_all_four_bands_exactly() {
        let normal = budget_for_remaining_us(6_000).expect("6ms 正常批次");
        assert_eq!(normal.max_candidates, MAX_CANDIDATES);
        assert_eq!(normal.max_trie_nodes, MAX_TRIE_NODES);
        assert!(normal.allow_right_context);
        assert_eq!(normal.remaining_us, 5_000, "扣掉融合与发布预留");
        assert!(
            normal.max_right_candidates.is_none(),
            "右文上限交给推理层默认"
        );

        let reduced = budget_for_remaining_us(5_999).expect("5.999ms 缩减批次");
        assert_eq!(reduced.max_candidates, REDUCED_MAX_CANDIDATES);
        assert_eq!(reduced.max_trie_nodes, REDUCED_MAX_TRIE_NODES);
        assert!(!reduced.allow_right_context);
        let boundary = budget_for_remaining_us(3_000).expect("3ms 缩减批次");
        assert_eq!(boundary.max_candidates, REDUCED_MAX_CANDIDATES);
        assert_eq!(boundary.max_trie_nodes, REDUCED_MAX_TRIE_NODES);
        assert!(!boundary.allow_right_context);

        let small = budget_for_remaining_us(2_999).expect("2.999ms 小批次");
        assert_eq!(small.max_candidates, SMALL_MAX_CANDIDATES);
        assert_eq!(small.max_trie_nodes, SMALL_MAX_TRIE_NODES);
        assert!(!small.allow_right_context);
        let boundary = budget_for_remaining_us(1_000).expect("1ms 小批次");
        assert_eq!(boundary.max_candidates, SMALL_MAX_CANDIDATES);
        assert_eq!(boundary.max_trie_nodes, SMALL_MAX_TRIE_NODES);
        assert!(!boundary.allow_right_context);

        assert!(
            budget_for_remaining_us(999).is_none(),
            "不足 1ms 直接跳模型"
        );
        assert!(budget_for_remaining_us(0).is_none());

        assert!(reduced.max_candidates < normal.max_candidates);
        assert!(small.max_candidates < reduced.max_candidates);
        assert!(reduced.max_trie_nodes < normal.max_trie_nodes);
        assert!(small.max_trie_nodes < reduced.max_trie_nodes);
        // 任何可评分档位都不会把 0 当作「无上限」。
        for us in [1_000, 1_001, 2_999, 3_000, 5_999, 6_000] {
            assert!(
                budget_for_remaining_us(us).is_some_and(|budget| budget.remaining_us > 0),
                "remaining_us 不能是 0={us}"
            );
        }

        let huge = budget_for_remaining_us(u64::MAX).expect("极大剩余时间仍可评分");
        assert_eq!(huge.remaining_us, u32::MAX);
    }

    /// 按真实 CPU 耗时校准的 AR 预算:四档阈值、边界与融合扣除精确对齐。
    #[test]
    fn cost_calibrated_ar_budget_covers_all_four_bands_exactly() {
        let config = CostBudgetConfig::production_ar();
        assert_eq!(config.fusion_reserve_us, 2_000);
        assert_eq!(config.min_score_us, 1_500);
        assert_eq!(config.normal_threshold_us, 8_000);
        assert_eq!(config.reduced_threshold_us, 5_000);

        let normal = budget_for_cost_remaining_us(8_000, &config).expect("8ms 正常批次");
        assert_eq!(normal.max_candidates, 32);
        assert_eq!(normal.max_trie_nodes, 512);
        assert!(normal.allow_right_context);
        assert_eq!(normal.remaining_us, 6_000, "扣掉 2ms 融合预留");
        assert!(normal.max_right_candidates.is_none());
        assert!(normal.max_right_tokens.is_none());

        let reduced = budget_for_cost_remaining_us(7_999, &config).expect("7.999ms 缩减批次");
        assert_eq!(reduced.max_candidates, 20);
        assert_eq!(reduced.max_trie_nodes, 256);
        assert!(!reduced.allow_right_context);
        assert_eq!(reduced.remaining_us, 5_999);

        let small = budget_for_cost_remaining_us(4_999, &config).expect("4.999ms 小批次");
        assert_eq!(small.max_candidates, 12);
        assert_eq!(small.max_trie_nodes, 128);
        assert!(!small.allow_right_context);
        assert_eq!(small.remaining_us, 2_999);

        // 各档边界:阈值本身归入较大档,阈值下方 1µs 归入较小档。
        for (remaining, candidates) in [
            (8_000, 32),
            (7_999, 20),
            (5_000, 20),
            (4_999, 12),
            (3_500, 12),
        ] {
            let budget = budget_for_cost_remaining_us(remaining, &config).unwrap();
            assert_eq!(budget.max_candidates, candidates, "remaining={remaining}");
            assert_eq!(
                budget.remaining_us,
                u32::try_from(remaining - config.fusion_reserve_us).unwrap(),
                "remaining_us 必须扣掉融合预留"
            );
        }
        assert!(
            budget_for_cost_remaining_us(3_499, &config).is_none(),
            "不足 2ms 预留 + 1.5ms 评分时直接走基础结果"
        );

        let huge = budget_for_cost_remaining_us(u64::MAX, &config).expect("极大剩余时间仍可评分");
        assert_eq!(huge.max_candidates, 32);
        assert_eq!(huge.remaining_us, u32::MAX);
    }

    /// 双向预设的四档阈值、边界与融合扣除。
    #[test]
    fn cost_calibrated_bidirectional_budget_covers_all_four_bands_exactly() {
        let config = CostBudgetConfig::production_bidirectional();
        assert_eq!(config.fusion_reserve_us, 2_000);
        assert_eq!(config.min_score_us, 1_000);
        assert_eq!(config.normal_threshold_us, 6_000);
        assert_eq!(config.reduced_threshold_us, 4_000);

        for (remaining, candidates, trie_nodes, right, scoring_us) in [
            (6_000, 32, 512, true, 4_000),
            (5_999, 20, 256, false, 3_999),
            (4_000, 20, 256, false, 2_000),
            (3_999, 12, 128, false, 1_999),
            (3_000, 12, 128, false, 1_000),
        ] {
            let budget = budget_for_cost_remaining_us(remaining, &config).unwrap();
            assert_eq!(budget.max_candidates, candidates, "remaining={remaining}");
            assert_eq!(budget.max_trie_nodes, trie_nodes, "remaining={remaining}");
            assert_eq!(budget.allow_right_context, right, "remaining={remaining}");
            assert_eq!(budget.remaining_us, scoring_us, "remaining={remaining}");
        }
        assert!(
            budget_for_cost_remaining_us(2_999, &config).is_none(),
            "低于 2ms 预留 + 1ms 评分时直接走基础结果"
        );

        let huge = budget_for_cost_remaining_us(u64::MAX, &config).expect("极大剩余时间仍可评分");
        assert_eq!(huge.max_candidates, 32);
        assert_eq!(huge.remaining_us, u32::MAX);
    }

    /// 空池与空预算不 panic。
    #[test]
    fn empty_inputs_produce_an_empty_plan() {
        let pool = CandidatePool::new(crate::PoolRevision(1));
        let plan = admit_candidates(&pool, &[], &unlimited());
        assert!(plan.is_empty());
        assert_eq!(plan.trie_nodes(), 0);
        assert_eq!(plan.deferred(), 0);
        assert!(!plan.truncated());
        assert_eq!(plan.bucket_of(CandidateId(0)), None);
    }

    #[test]
    fn default_config_matches_the_spec_limits() {
        let config = AdmissionConfig::default();
        assert_eq!(config.max_candidates, 384);
        assert_eq!(config.max_trie_nodes, 512);
        let quotas = config.quotas;
        assert_eq!(quotas.of(Bucket::BaseRank), 96);
        assert_eq!(quotas.of(Bucket::ExactReading), 32);
        assert_eq!(quotas.of(Bucket::Composition), 48);
        assert_eq!(quotas.of(Bucket::RightBoundary), 24);
        assert_eq!(quotas.of(Bucket::WholeConfirmation), 16);
        assert_eq!(quotas.of(Bucket::Correction), 24);
        assert_eq!(quotas.of(Bucket::Other), usize::MAX);
        assert_eq!(Bucket::ALL.len(), Bucket::COUNT);
        for (index, bucket) in Bucket::ALL.into_iter().enumerate() {
            assert_eq!(bucket as usize, index, "轮转顺序必须与桶下标一致");
        }
    }

    #[test]
    fn bucket_classification_uses_only_local_evidence() {
        let mut candidate = Candidate::new("测试", Source::Dictionary);
        assert_eq!(protection_of(&candidate), None);
        mark_exact(&mut candidate);
        assert_eq!(protection_of(&candidate), Some(Bucket::ExactReading));
        mark_boundary(&mut candidate);
        assert_eq!(protection_of(&candidate), Some(Bucket::RightBoundary));
        mark_whole(&mut candidate);
        assert_eq!(protection_of(&candidate), Some(Bucket::WholeConfirmation));
        // 整句确认优先于本地读法/切分证据,但读法证据仍单独成桶。
        assert!(has_exact_reading(&candidate));
        assert!(has_right_boundary_gain(&candidate));

        let mut typo = Candidate::new("纠错", Source::Dictionary);
        mark_correction(&mut typo);
        assert_eq!(protection_of(&typo), Some(Bucket::Correction));
        let mut composition = Candidate::new("组合", Source::Composition);
        mark_composition(&mut composition);
        assert_eq!(protection_of(&composition), Some(Bucket::Composition));
        // 单条整词不是组合桶。
        assert!(!is_composition(&Candidate::new("整词", Source::Dictionary)));
    }

    #[test]
    fn empty_text_costs_no_trie_nodes() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        let mut candidate = Candidate::new("", Source::Literal);
        candidate.legacy_score = 1.0;
        pool.insert(candidate);
        let plan = admit_candidates(&pool, &scores(&pool), &unlimited());
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.trie_nodes(), 0);
    }

    /// 生产四档的精确 µs 边界:阈值本身归入较大档,阈值下方 1µs 归入较小档。
    #[test]
    fn production_bands_hit_every_acceptance_boundary_without_off_by_one() {
        let config = CostBudgetConfig::production_ar();
        assert_eq!(config.minimum_viable_us(), 3_500);
        for (remaining, band, candidates, right) in [
            (0, BudgetBand::Closed, None, false),
            (3_499, BudgetBand::Closed, None, false),
            (3_500, BudgetBand::Small, Some(12), false),
            (4_999, BudgetBand::Small, Some(12), false),
            (5_000, BudgetBand::Reduced, Some(20), false),
            (7_999, BudgetBand::Reduced, Some(20), false),
            (8_000, BudgetBand::Normal, Some(32), true),
            (u64::MAX, BudgetBand::Normal, Some(32), true),
        ] {
            assert_eq!(
                classify_cost_remaining_us(remaining, &config),
                band,
                "remaining={remaining}"
            );
            let budget = budget_for_cost_remaining_us(remaining, &config);
            assert_eq!(
                budget.map(|budget| budget.max_candidates),
                candidates,
                "remaining={remaining}"
            );
            assert_eq!(
                budget.is_some_and(|budget| budget.allow_right_context),
                right,
                "remaining={remaining}"
            );
        }
        // 融合预留只扣一次:8000µs 的可评分窗口恰好是 6000µs。
        assert_eq!(scoring_window_us(3_499, &config), None);
        assert_eq!(scoring_window_us(3_500, &config), Some(1_500));
        assert_eq!(scoring_window_us(5_000, &config), Some(3_000));
        assert_eq!(scoring_window_us(8_000, &config), Some(6_000));
        assert_eq!(
            budget_for_cost_remaining_us(8_000, &config)
                .unwrap()
                .remaining_us,
            6_000
        );
    }

    /// 双向预设的边界同样严格;0 与极大值都不能被当成「无上限」。
    #[test]
    fn bidirectional_bands_and_saturated_edges_are_exact() {
        let config = CostBudgetConfig::production_bidirectional();
        assert_eq!(config.minimum_viable_us(), 3_000);
        for (remaining, band) in [
            (0, BudgetBand::Closed),
            (2_999, BudgetBand::Closed),
            (3_000, BudgetBand::Small),
            (3_999, BudgetBand::Small),
            (4_000, BudgetBand::Reduced),
            (5_999, BudgetBand::Reduced),
            (6_000, BudgetBand::Normal),
            (u64::MAX, BudgetBand::Normal),
        ] {
            assert_eq!(
                classify_cost_remaining_us(remaining, &config),
                band,
                "remaining={remaining}"
            );
        }
        assert_eq!(scoring_window_us(3_000, &config), Some(1_000));
        assert_eq!(scoring_window_us(0, &config), None);
        assert_eq!(scoring_window_us(u64::MAX, &config), Some(u64::MAX - 2_000));
        assert_eq!(
            budget_for_cost_remaining_us(u64::MAX, &config)
                .unwrap()
                .remaining_us,
            u32::MAX
        );
    }

    /// 环境变量覆盖:上下界、0、负数、空串、小数都给出确定结果与匿名原因码。
    #[test]
    fn deadline_override_clamps_both_ends_and_audits_every_reason() {
        let default = resolve_sync_deadline_ms(None);
        assert_eq!(
            (default.millis, default.source),
            (12, DeadlineSource::Default)
        );
        assert_eq!(default.reason(), "default");

        for value in ["6", "12", "50"] {
            let resolution = resolve_sync_deadline_ms(Some(value));
            assert_eq!(resolution.millis, value.parse::<u64>().unwrap());
            assert_eq!(resolution.source, DeadlineSource::Accepted);
            assert_eq!(resolution.requested_ms, value.parse().ok());
        }

        for value in ["0", "1", "5"] {
            let resolution = resolve_sync_deadline_ms(Some(value));
            assert_eq!(resolution.millis, MIN_SYNC_DEADLINE_MS, "value={value}");
            assert_eq!(resolution.source, DeadlineSource::ClampedLow);
            assert_eq!(resolution.reason(), "clamped_low");
        }

        for value in ["51", "100000"] {
            let resolution = resolve_sync_deadline_ms(Some(value));
            assert_eq!(resolution.millis, MAX_SYNC_DEADLINE_MS, "value={value}");
            assert_eq!(resolution.source, DeadlineSource::ClampedHigh);
            assert_eq!(resolution.reason(), "clamped_high");
        }

        for value in ["", "  ", "-1", "12.5", "abc", "12ms"] {
            let resolution = resolve_sync_deadline_ms(Some(value));
            assert_eq!(resolution.millis, DEFAULT_SYNC_DEADLINE_MS, "value={value}");
            assert_eq!(resolution.source, DeadlineSource::Invalid);
            assert_eq!(resolution.reason(), "invalid");
        }
        // 所有结果都在安全上下界内;默认生产路径仍是 12ms。
        for value in [None, Some("0"), Some("-9"), Some("999999"), Some("12")] {
            let resolution = resolve_sync_deadline_ms(value);
            assert!(resolution.millis >= MIN_SYNC_DEADLINE_MS);
            assert!(resolution.millis <= MAX_SYNC_DEADLINE_MS);
        }
    }

    fn tx_key(
        incarnation: u64,
        seq: u64,
        engine_revision: u64,
        privacy: u64,
        memory: u64,
        composition: u64,
    ) -> TransactionKey {
        TransactionKey {
            session: 7,
            incarnation,
            request_seq: seq,
            engine_instance: 11,
            engine_revision,
            pool_revision: engine_revision,
            context_seq: 3,
            context_epoch: 2,
            anchor_revision: 5,
            privacy_epoch: privacy,
            memory_epoch: memory,
            asset_version: 13,
            composition_hash: composition,
        }
    }

    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// ≥100,000 轮随机交错:快速连打、超时回基础、同版本重复、迟到增强包、
    /// 队列积压、隐私代收紧、断线重连与 TSF poll 乱序混在一起。
    ///
    /// 硬断言:每次封口只发生一次,封口后任何迟到/重复结果都不改变状态;
    /// 四项违约计数保持 0,而被拒的迟到/重复包确实被计数。
    #[test]
    fn transaction_registry_survives_100k_random_interleavings_without_reordering() {
        let registry = TransactionRegistry::new();
        let session = 7;
        let mut rng = 0xC0FF_EE12_3456_789Au64;
        let mut incarnation = 1u64;
        let mut engine_revision = 1u64;
        let mut privacy = 1u64;
        let memory = 1u64;
        let mut composition = 0x1234_5678u64;
        let mut current: Option<TransactionKey> = None;
        let mut recent: Vec<TransactionKey> = Vec::new();
        let mut sealed: std::collections::HashMap<(u64, u64), SealKind> =
            std::collections::HashMap::new();
        let mut display = DisplaySeal::default();
        let mut display_applied: std::collections::HashMap<(u64, u32, u64), DisplayFingerprint> =
            std::collections::HashMap::new();
        let mut blocked_late = 0u64;
        let mut blocked_duplicate = 0u64;
        let mut accepted_display = 0u64;
        let mut rejected_display = 0u64;

        for round in 0..100_000u64 {
            let op = splitmix64(&mut rng) % 14;
            match op {
                0..=4 => {
                    // 快速连打/队列积压:新键替换旧 Pending。
                    engine_revision += 1;
                    if splitmix64(&mut rng) % 5 == 0 {
                        composition ^= splitmix64(&mut rng);
                    }
                    let seq = registry.next_request_seq(session);
                    let key = tx_key(
                        incarnation,
                        seq,
                        engine_revision,
                        privacy,
                        memory,
                        composition,
                    );
                    let outcome = registry.begin(key);
                    assert!(outcome.accepted(), "round={round} outcome={outcome:?}");
                    current = Some(key);
                    recent.push(key);
                    if recent.len() > 12 {
                        recent.remove(0);
                    }
                }
                5 => {
                    // 超时/预算不足:基础页封口。
                    if let Some(key) = current {
                        let outcome = registry.seal(key, SealKind::Base);
                        if outcome.sealed() {
                            assert!(
                                sealed
                                    .insert((key.request_seq, key.incarnation), SealKind::Base)
                                    .is_none()
                            );
                        } else {
                            assert!(matches!(
                                outcome,
                                CommitOutcome::RejectedDuplicate
                                    | CommitOutcome::RejectedLate
                                    | CommitOutcome::RejectedStale
                            ));
                        }
                    }
                }
                6 => {
                    // 增强结果在预算内返回:唯一一次封口。
                    if let Some(key) = current {
                        let outcome = registry.commit_with(key, SealKind::Enhanced, || true);
                        if outcome == CommitOutcome::Committed {
                            assert!(
                                sealed
                                    .insert((key.request_seq, key.incarnation), SealKind::Enhanced)
                                    .is_none()
                            );
                        }
                    }
                }
                7 => {
                    // 迟到增强包:随机挑一个旧键提交,必须被拒。
                    if !recent.is_empty() {
                        let index = (splitmix64(&mut rng) as usize) % recent.len();
                        let old = recent[index];
                        if current != Some(old) {
                            let before = registry.audit();
                            let outcome = registry.seal(old, SealKind::Enhanced);
                            assert!(!outcome.sealed(), "迟到包不得封口: {outcome:?}");
                            let after = registry.audit();
                            assert!(after.rejected_late >= before.rejected_late);
                            assert_eq!(after.sealed_enhanced, before.sealed_enhanced);
                            blocked_late += 1;
                        }
                    }
                }
                8 => {
                    // 同版本重复响应:对已封口键再提交一次。
                    if let Some(key) = current {
                        let before = registry.audit();
                        let outcome = registry.seal(key, SealKind::Base);
                        if outcome.sealed() {
                            assert!(
                                sealed
                                    .insert((key.request_seq, key.incarnation), SealKind::Base)
                                    .is_none()
                            );
                        } else {
                            assert!(matches!(
                                outcome,
                                CommitOutcome::RejectedDuplicate
                                    | CommitOutcome::RejectedLate
                                    | CommitOutcome::RejectedStale
                            ));
                            assert!(
                                registry.audit().rejected_duplicate >= before.rejected_duplicate
                            );
                            blocked_duplicate += 1;
                        }
                    }
                }
                9 => {
                    // 隐私代收紧:新键立刻替换并撤销旧 Pending。
                    privacy += 1;
                    engine_revision += 1;
                    let seq = registry.next_request_seq(session);
                    let key = tx_key(
                        incarnation,
                        seq,
                        engine_revision,
                        privacy,
                        memory,
                        composition,
                    );
                    assert!(registry.begin(key).accepted());
                    current = Some(key);
                    recent.push(key);
                    if recent.len() > 12 {
                        recent.remove(0);
                    }
                }
                10 => {
                    // 显式取消(组合结束/焦点变化)。
                    if let Some(key) = current {
                        let _ = registry.cancel(key, CancelReason::CompositionEnded);
                        assert!(!registry.is_current(key));
                    }
                }
                11 => {
                    // 断线重连:换会话实例,旧实例的事务全部作废。
                    let old = current;
                    incarnation += 1;
                    engine_revision += 1;
                    privacy += 1;
                    let seq = registry.next_request_seq(session);
                    let key = tx_key(
                        incarnation,
                        seq,
                        engine_revision,
                        privacy,
                        memory,
                        composition,
                    );
                    if let Some(old) = old {
                        let _ = registry.cancel_session(
                            old.session,
                            old.incarnation,
                            CancelReason::Reconnected,
                        );
                        assert!(!registry.is_current(old));
                    }
                    assert!(registry.begin(key).accepted());
                    current = Some(key);
                    recent.push(key);
                    if recent.len() > 12 {
                        recent.remove(0);
                    }
                }
                12 => {
                    // TSF poll 乱序/重复:同输入代次内不得改序。
                    let input_revision = round % 17;
                    let publication = splitmix64(&mut rng) % 9;
                    let fingerprint = DisplayFingerprint {
                        preedit_hash: splitmix64(&mut rng) % 5,
                        candidates_hash: splitmix64(&mut rng) % 7,
                        candidate_count: (splitmix64(&mut rng) % 6) as usize,
                    };
                    let key = (session, 3u32, input_revision);
                    let before_pub = display.publication_revision();
                    let decision =
                        display.observe(session, 3, input_revision, publication, fingerprint);
                    if decision.applied() {
                        accepted_display += 1;
                        if decision == DisplayDecision::Accepted
                            && let Some(previous) = display_applied.insert(key, fingerprint)
                        {
                            assert_eq!(previous, fingerprint, "首次封口不得接受改序");
                        }
                        display_applied.insert(key, fingerprint);
                    } else {
                        rejected_display += 1;
                        assert_eq!(display.publication_revision(), before_pub);
                    }
                }
                _ => {
                    // 同键重复 begin 幂等;旧键 begin 必须拒绝。
                    if let Some(key) = current {
                        let outcome = registry.begin(key);
                        match registry.phase(key) {
                            Some(TransactionPhase::Pending) => {
                                assert_eq!(outcome, BeginOutcome::Idempotent);
                            }
                            _ => assert!(!outcome.accepted(), "终态键不得重新开始: {outcome:?}"),
                        }
                    }
                    if recent.len() > 1 {
                        let old = recent[0];
                        if current != Some(old) {
                            let outcome = registry.begin(old);
                            assert!(!outcome.accepted(), "旧键不得重新开始: {outcome:?}");
                        }
                    }
                }
            }
        }

        let audit = registry.audit();
        assert!(audit.is_clean(), "硬指标必须全 0: {audit:?}");
        assert_eq!(audit.late_reorder, 0);
        assert_eq!(audit.stale_apply, 0);
        assert_eq!(audit.duplicate_commit, 0);
        assert_eq!(audit.unbounded_wait, 0);
        assert!(audit.began > 0);
        assert!(audit.sealed_base + audit.sealed_enhanced > 0);
        assert!(blocked_late > 0, "随机交错必须覆盖迟到包拒收");
        assert!(blocked_duplicate > 0, "随机交错必须覆盖同版本重复拒收");
        assert!(rejected_display > 0, "随机交错必须覆盖 poll 乱序拒收");
        assert!(accepted_display > 0, "新输入代次仍可重新封口");
        // 历史里每个键最多一次,且不存在同一键既 Base 又 Enhanced。
        let history = registry.history(session);
        let mut seen = std::collections::HashSet::new();
        for (key, _) in history {
            assert!(
                seen.insert((key.request_seq, key.incarnation)),
                "重复封口: {key:?}"
            );
        }
    }

    /// 可见页封口:同输入代次内的改序/迟到增强/旧版本全部拒绝,重复包不重绘。
    #[test]
    fn display_seal_rejects_reorder_duplicate_and_stale_pages() {
        let mut seal = DisplaySeal::default();
        let base = DisplayFingerprint {
            preedit_hash: 10,
            candidates_hash: 20,
            candidate_count: 4,
        };
        assert_eq!(seal.observe(1, 2, 100, 7, base), DisplayDecision::Accepted);
        assert_eq!(seal.observe(1, 2, 100, 7, base), DisplayDecision::Duplicate);
        // 同一输入代次内改序:拒绝,版本不前进。
        let reorder = DisplayFingerprint {
            candidates_hash: 21,
            ..base
        };
        assert_eq!(
            seal.observe(1, 2, 100, 7, reorder),
            DisplayDecision::RejectedReorder
        );
        assert_eq!(seal.publication_revision(), 7);
        // 同一输入代次内的迟到增强(版本更大)同样拒绝。
        assert_eq!(
            seal.observe(1, 2, 100, 8, reorder),
            DisplayDecision::RejectedReorder
        );
        // 旧版本拒绝。
        assert_eq!(
            seal.observe(1, 2, 100, 6, base),
            DisplayDecision::RejectedStale
        );
        // 新输入代次可以重新封口。
        assert_eq!(seal.observe(1, 2, 101, 8, reorder), DisplayDecision::Reset);
        // 新输入代次下更旧的包仍不得倒写。
        assert_eq!(
            seal.observe(1, 2, 102, 7, base),
            DisplayDecision::RejectedStale
        );
        // 重连/换客户端重新封口。
        assert_eq!(seal.observe(1, 3, 100, 7, base), DisplayDecision::Reset);
    }

    /// 协作取消在批/档边界停止;未取消时与普通准入逐位一致。
    #[test]
    fn cooperative_cancel_stops_at_a_batch_boundary_without_changing_the_plan() {
        let pool = pool_with((0..400).map(|index| format!("候选{index}")), |index| {
            400.0 - index as f64
        });
        let mut checks = 0usize;
        let plan = admit_candidates_until(&pool, &scores(&pool), &unlimited(), || {
            checks += 1;
            checks >= 2
        });
        assert!(plan.is_cancelled(), "第二次检查后必须停下");
        assert!(plan.len() < MAX_CANDIDATES);
        assert!(checks >= 2);
        let ids: Vec<CandidateId> = plan.ids().collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique, ids, "取消后仍不得重复准入");

        let normal = admit_candidates(&pool, &scores(&pool), &unlimited());
        let never = admit_candidates_until(&pool, &scores(&pool), &unlimited(), || false);
        assert!(!never.is_cancelled());
        assert_eq!(normal, never, "未取消时必须与普通准入逐位一致");
    }

    /// 相邻边界与「负余量」用饱和运算表达:0 永远关闭评分,不会变成无限预算。
    #[test]
    fn zero_and_saturated_remaining_never_open_scoring() {
        let config = CostBudgetConfig::production_ar();
        for remaining in [0u64, 1, 2_000, 3_498, 3_499] {
            assert_eq!(
                classify_cost_remaining_us(remaining, &config),
                BudgetBand::Closed
            );
            assert!(budget_for_cost_remaining_us(remaining, &config).is_none());
            assert!(scoring_window_us(remaining, &config).is_none());
        }
        let negative_like = 0u64.saturating_sub(1);
        assert_eq!(negative_like, 0);
        assert!(budget_for_cost_remaining_us(negative_like, &config).is_none());
    }

    #[test]
    fn chinese_whole_candidates_are_admitted_ahead_of_prefixes_and_english() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        let mut prefix = Candidate::new("对", Source::Dictionary);
        prefix.coverage.kind = Coverage::Prefix;
        prefix.legacy_score = -4.0;
        let prefix_id = pool.insert(prefix).id();

        let mut english = Candidate::new("duishigu", Source::EnglishDictionary);
        english.language = Language::English;
        english.coverage = InputCoverage::whole(8, 8, 1);
        english.legacy_score = 3.8;
        let english_id = pool.insert(english).id();

        let mut chinese_whole = Candidate::new("对事故责任单位", Source::Composition);
        chinese_whole.coverage = InputCoverage::whole(18, 18, 7);
        chinese_whole.legacy_score = -25.0;
        let whole_id = pool.insert(chinese_whole).id();

        let budget = ScoreBudget {
            max_candidates: 2,
            ..ScoreBudget::UNLIMITED
        };
        let plan = admit_candidates(&pool, &scores(&pool), &budget);
        let ids: Vec<CandidateId> = plan.ids().collect();
        assert_eq!(ids, [whole_id, english_id]);
        assert!(!ids.contains(&prefix_id));
    }
}
