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
//!
//! 只读账目(PKG-24A):[`AdmissionLedger`] 给池内每条候选记一条账,包含池序、
//! 基础分名次、桶归属、消费跨度、入选槽位或唯一拒因。[`admit_traced`] /
//! [`admit_with_traced`] 在**同一条**准入实现上打开记账;不打开时用零实现 sink,
//! 没有额外分配、没有补账扫描,计划与改造前逐位一致。入池候选 = 入选 + 显式
//! 拒因,零静默丢弃由 [`AdmissionLedger::verify`] 逐候选证明。
//!
//! 简拼竞争加速(PKG-24B):全简拼输入常在池里给出大量读完输入的中文整串,旧的
//! 保护桶轮转把它们与前缀、组合按同一顺序排队,短简拼整词排在 `Other` 深处,
//! 在小预算里很难拿到名额。第二段因此增加一个**只在证据成立时**才打开的变体:
//! 池超限、基础分名次最前的 16 个中文竞争整串里至少 4 个、至少 3/4 是简拼读法、
//! 且窗口里没有精确中文整串时,各桶稳定分出 H 队列(该项是简拼整段,且无拒绝、
//! 补全、弱读与纠错);先照旧轮转一轮保住每个非空桶的第一次机会,之后每两次成功
//! 入账在 H 队首里插一次「原 rank 最小者」,成功上限 `floor(cap / 3)`。未触发帧与
//! 显式自定义的保守配置逐位走旧路:领先段、第一保护分类、桶配额、取消、Trie 预算
//! 与账目守恒都不动。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::candidate::{
    Candidate, CandidateId, CandidateIdentity, CandidatePool, Coverage, InputCoverage, Language,
    LexicalForm, PoolOrder, ReadingKind,
};
use crate::evidence::ScoreBudget;
use crate::fusion::is_chinese_whole_competitive;
use crate::trace::{AdmissionRejectReason, PlanOutcome, PlanStop};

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

    /// 三元身份;事务槽与守卫按它唯一。
    pub const fn id(self) -> TransactionId {
        TransactionId {
            session: self.session,
            incarnation: self.incarnation,
            request_seq: self.request_seq,
        }
    }
}

/// 事务的三元身份:`(session, instance, request_seq)`。
///
/// 完整 [`TransactionKey`] 还带引擎、池、上下文与隐私等版本字段;守卫查找与
/// 槽唯一性只认这三元组,封口时仍逐项核验完整键,避免同序号的不同版本混用。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct TransactionId {
    /// 管道会话号。
    pub session: u64,
    /// 会话实例世代号;重连后必须换新。
    pub incarnation: u64,
    /// 同一实例内单调递增的请求序号。
    pub request_seq: u64,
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

    /// 合并守卫留在槽内的审计增量;只用饱和加法,快照不会回绕。
    fn absorb(&mut self, other: Self) {
        self.began = self.began.saturating_add(other.began);
        self.replaced_pending = self.replaced_pending.saturating_add(other.replaced_pending);
        self.cancelled = self.cancelled.saturating_add(other.cancelled);
        self.sealed_base = self.sealed_base.saturating_add(other.sealed_base);
        self.sealed_enhanced = self.sealed_enhanced.saturating_add(other.sealed_enhanced);
        self.rejected_late = self.rejected_late.saturating_add(other.rejected_late);
        self.rejected_stale = self.rejected_stale.saturating_add(other.rejected_stale);
        self.rejected_duplicate = self
            .rejected_duplicate
            .saturating_add(other.rejected_duplicate);
        self.late_reorder = self.late_reorder.saturating_add(other.late_reorder);
        self.stale_apply = self.stale_apply.saturating_add(other.stale_apply);
        self.duplicate_commit = self.duplicate_commit.saturating_add(other.duplicate_commit);
        self.unbounded_wait = self.unbounded_wait.saturating_add(other.unbounded_wait);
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
    /// 会话被 `forget_session` 作废后留下的墓碑;旧守卫与旧键都不能再写。
    forgotten: bool,
    /// 守卫路径的审计增量;完成路径只写这里,不取全局 audit 锁。
    audit: TransactionAudit,
}

const HISTORY_CAPACITY: usize = 64;

/// 单个 `(session, instance, request_seq)` 事务的终态守卫。
///
/// 守卫在进入事务时由 [`TransactionRegistry::pending_guard`] 查找取得,手里
/// 直接拿着该会话的**最后一把槽锁**(`Arc<Mutex<SlotState>>`),不再回查会话
/// 映射表。取消、替换与完成都在这同一个槽上做状态迁移,因此:
///
/// * [`PendingGuard::is_pending`] 只观察本槽当前是否仍属于本键;
/// * [`PendingGuard::finish_base`] / [`PendingGuard::finish_enhanced`] 在本槽
///   内一次核验、一次迁移,先到者胜,后到者返回 `false`;
/// * 终态只写一次,守卫本身不提供 `begin`,过期键不能借守卫复活;
/// * 完成路径不再获取 map/audit 锁,也不执行任何提交闭包。
///
/// 增强完成失败关闭:槽被替换、取消、遗忘或锁中毒时一律返回 `false`,不写
/// 任何增强终态。基础完成是安全页,允许在毒锁下恢复内层状态后写入。
pub struct PendingGuard {
    key: TransactionKey,
    slot: Arc<Mutex<SlotState>>,
}

impl PendingGuard {
    /// 本键是否仍等待终态。
    pub fn is_pending(&self) -> bool {
        let Ok(state) = self.slot.lock() else {
            return false;
        };
        !state.forgotten
            && matches!(
                state.current,
                Some((current, TransactionPhase::Pending)) if current == self.key
            )
    }

    /// 写基础终态;只有本次真正完成迁移时返回 `true`。
    pub fn finish_base(&self) -> bool {
        let mut state = match self.slot.lock() {
            Ok(state) => state,
            // 基础页是安全页:毒锁里恢复内层状态,尽量封基础页而不是把
            // 整个会话留在无法终结的 Pending。
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.forgotten {
            Self::count_rejection(&mut state, CommitOutcome::RejectedStale);
            return false;
        }
        match TransactionRegistry::check(&state, self.key, SealKind::Base) {
            Ok(()) => {
                TransactionRegistry::finish(&mut state, SealKind::Base);
                state.audit.sealed_base = state.audit.sealed_base.saturating_add(1);
                true
            }
            Err(outcome) => {
                Self::count_rejection(&mut state, outcome);
                false
            }
        }
    }

    /// 写增强终态;只有本次真正完成迁移时返回 `true`。
    ///
    /// 任何异常都失败关闭:不落增强页,不把状态改成基础页,也不回退执行
    /// 外部闭包。调用方若需要安全页,应显式再调 [`PendingGuard::finish_base`]。
    pub fn finish_enhanced(&self) -> bool {
        // 增强路径不恢复毒锁:状态不可证时宁可拒绝。
        let Ok(mut state) = self.slot.lock() else {
            return false;
        };
        if state.forgotten {
            Self::count_rejection(&mut state, CommitOutcome::RejectedStale);
            return false;
        }
        match TransactionRegistry::check(&state, self.key, SealKind::Enhanced) {
            Ok(()) => {
                TransactionRegistry::finish(&mut state, SealKind::Enhanced);
                state.audit.sealed_enhanced = state.audit.sealed_enhanced.saturating_add(1);
                true
            }
            Err(outcome) => {
                Self::count_rejection(&mut state, outcome);
                false
            }
        }
    }

    /// 审计增量只写本槽;`audit()` 汇总时再合并,完成路径不碰全局 audit 锁。
    fn count_rejection(state: &mut SlotState, outcome: CommitOutcome) {
        match outcome {
            CommitOutcome::RejectedLate => {
                state.audit.rejected_late = state.audit.rejected_late.saturating_add(1);
            }
            CommitOutcome::RejectedStale => {
                state.audit.rejected_stale = state.audit.rejected_stale.saturating_add(1);
            }
            CommitOutcome::RejectedDuplicate => {
                state.audit.rejected_duplicate = state.audit.rejected_duplicate.saturating_add(1);
            }
            CommitOutcome::Committed | CommitOutcome::FellBackToBase => {}
        }
    }
}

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

    /// 进入事务前查找守卫:只接受当前仍 Pending 的完整键。
    ///
    /// 这里**不**调用 [`Self::begin`]:终态键、被替换键和过期键都返回 `None`,
    /// 旧守卫因此没有复活入口。返回的守卫直接持有该会话槽的最后一把锁,
    /// 后续完成路径不再查 map。
    pub fn pending_guard(&self, key: TransactionKey) -> Option<PendingGuard> {
        let slot = self.slot(key.session);
        {
            let state = slot.lock().unwrap_or_else(|p| p.into_inner());
            if state.forgotten
                || !matches!(
                    state.current,
                    Some((current, TransactionPhase::Pending)) if current == key
                )
            {
                return None;
            }
        }
        Some(PendingGuard { key, slot })
    }

    /// [`Self::pending_guard`] 的短别名。
    pub fn guard(&self, key: TransactionKey) -> Option<PendingGuard> {
        self.pending_guard(key)
    }

    /// 按三元身份查找守卫;版本字段取槽里当前键的完整值。
    pub fn pending_guard_by_id(&self, id: TransactionId) -> Option<PendingGuard> {
        let slot = self.slot(id.session);
        let state = slot.lock().unwrap_or_else(|p| p.into_inner());
        if state.forgotten {
            return None;
        }
        match state.current {
            Some((key, TransactionPhase::Pending)) if key.id() == id => {
                drop(state);
                Some(PendingGuard {
                    key,
                    slot: Arc::clone(&slot),
                })
            }
            _ => None,
        }
    }

    /// [`Self::pending_guard_by_id`] 的三参数形式。
    pub fn guard_for(
        &self,
        session: u64,
        incarnation: u64,
        request_seq: u64,
    ) -> Option<PendingGuard> {
        self.pending_guard_by_id(TransactionId {
            session,
            incarnation,
            request_seq,
        })
    }

    /// 登记并取守卫;只有 `begin` 接受且仍 Pending 时返回。
    ///
    /// 旧键的 `begin` 会被水位拒绝,因此这个入口不能复活过期事务。
    pub fn begin_guard(&self, key: TransactionKey) -> Option<PendingGuard> {
        if !self.begin(key).accepted() {
            return None;
        }
        self.pending_guard(key)
    }

    /// 登记一个新事务;旧 Pending 立即作废,终态不受影响。
    pub fn begin(&self, key: TransactionKey) -> BeginOutcome {
        let slot = self.slot(key.session);
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        if state.forgotten {
            let previous = state
                .current
                .map(|(key, _)| key)
                .or_else(|| state.last_sealed.map(|(key, _)| key));
            if let Some(previous) = previous {
                let newer = key.incarnation > previous.incarnation
                    || (key.incarnation == previous.incarnation
                        && key.request_seq > previous.request_seq);
                if !newer {
                    let duplicate = key.incarnation == previous.incarnation
                        && key.request_seq == previous.request_seq;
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
            }
            // 只在真正换到更新实例/序号后重开槽;旧键的 begin 到此已被拒,
            // 不会借遗忘后的墓碑复活。
            state.forgotten = false;
            state.current = Some((key, TransactionPhase::Pending));
            state.last_sealed = None;
            state.history.clear();
            state.next_seq = state.next_seq.max(key.request_seq);
            drop(state);
            self.bump(|audit| {
                audit.began = audit.began.saturating_add(1);
            });
            return BeginOutcome::Started;
        }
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
        !state.forgotten
            && matches!(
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

    /// 重连/下线后作废整个会话槽;旧事务不再可能命中。
    ///
    /// 槽保留为墓碑而不是立即删除:旧键的 `begin` 仍会被水位拒绝,旧守卫也
    /// 不能再写终态。新实例必须换更大的 `incarnation`(或至少拿到更大的
    /// `request_seq`)才能重新开始。
    pub fn forget_session(&self, session: u64) {
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        let Some(slot) = slots.get(&session) else {
            return;
        };
        let mut state = slot.lock().unwrap_or_else(|p| p.into_inner());
        let watermark = state
            .current
            .map(|(key, _)| key)
            .or_else(|| state.last_sealed.map(|(key, _)| key));
        state.forgotten = true;
        // 只留一条水位键当墓碑,清掉旧历史;旧键仍无法 begin。
        state.current = watermark.map(|key| (key, TransactionPhase::Cancelled));
        state.last_sealed = None;
        state.history.clear();
    }

    /// 记录一次真实的无截止等待(正常路径必须为 0)。
    pub fn record_unbounded_wait(&self) {
        self.bump(|audit| {
            audit.unbounded_wait = audit.unbounded_wait.saturating_add(1);
        });
    }

    /// 审计快照。
    ///
    /// 守卫的完成/拒绝计数留在各会话槽里(完成路径不取全局 audit 锁),
    /// 这里在持有 map 读锁时逐个槽合并,保证快照不丢计数。
    pub fn audit(&self) -> TransactionAudit {
        let mut total = *self.audit.lock().unwrap_or_else(|p| p.into_inner());
        let slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        for slot in slots.values() {
            let state = slot.lock().unwrap_or_else(|p| p.into_inner());
            total.absorb(state.audit);
        }
        total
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

    /// 数组下标;与 [`Self::ALL`] 的顺序一致。
    pub const fn index(self) -> usize {
        self as usize
    }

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

/// W2 固定预算实验。显式传臂可在同一进程配对回放,不改环境或 H 策略。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AdmissionArm {
    #[default]
    Off,
    LeadThird,
    LeadHalf,
    Round2Rank,
}

impl AdmissionArm {
    /// 读取 `LUEYING_W2_ADMIT_ARM`。未设置启用 Round2Rank。off、非 Unicode 或未知值均走父策略。
    pub fn from_env() -> Self {
        match std::env::var("LUEYING_W2_ADMIT_ARM").as_deref() {
            Ok("lead_third") => Self::LeadThird,
            Ok("lead_half") => Self::LeadHalf,
            Ok("round2_rank") | Err(std::env::VarError::NotPresent) => Self::Round2Rank,
            _ => Self::Off,
        }
    }

    fn leading(self, config: AdmissionConfig, original: usize) -> usize {
        let share = match self {
            Self::LeadThird => config.max_candidates / 3,
            Self::LeadHalf => config.max_candidates / 2,
            _ => 0,
        };
        original.max(share.min(config.quotas.base_rank))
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

/// 简拼竞争加速的一次只读摘要。
///
/// 只记录准入自己算出来的事实:采样窗口、简拼占比、H 队列规模与 H 名额。它不
/// 参与任何决定,也不改变计划顺序;未触发时全部为 0。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccelerationReport {
    /// 是否进入简拼竞争加速分支(池超限且采样窗口给出简拼竞争证据)。
    pub triggered: bool,
    /// 采样窗口里看到的中文竞争整串条数,最多 16 条。
    pub sampled_heads: usize,
    /// 采样窗口里 [`ReadingKind::Abbreviation`] 的条数。
    pub abbreviation_heads: usize,
    /// 通过 H 资格的候选总数(按桶分队后的两段队列之和)。
    pub h_pool: usize,
    /// H 加速成功上限 `floor(cap / 3)`。
    pub h_cap: usize,
    /// H 加速实际入账的成功数。
    pub h_admitted: usize,
}

/// 一次准入的完整规划。
///
/// 条目顺序就是模型应当看到的准入顺序;[`Self::ids`] 可直接构造评分请求。
/// 计划本身不记账:逐候选的池序、桶归属与拒因在 [`TracedAdmission`] 的
/// [`AdmissionLedger`] 里,由 [`admit_traced`] 一并返回。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdmissionPlan {
    entries: Vec<Admission>,
    trie_nodes: usize,
    deferred: usize,
    truncated: bool,
    cancelled: bool,
    acceleration: AccelerationReport,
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

    /// 池内没有准入的候选条数;逐候选拒因见 [`AdmissionLedger`]。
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

    /// 简拼竞争加速的只读摘要;没进入分支时全部为 0。
    ///
    /// 触发判定与 H 名额完全由准入自己算,摘要只做观察,不参与决定。
    pub fn acceleration(&self) -> AccelerationReport {
        self.acceleration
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

/// 准入计划里一条候选的只读账目。
///
/// 账目只描述**已经发生的准入决定**:池序、基础分名次、桶归属、本次实际新增的
/// Trie 节点数,以及拿到槽位还是被显式拒绝。它不参与排序,也不回写候选。
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRecord {
    /// 精确候选身份(文本、来源、语言、读法、消费跨度)。
    pub identity: CandidateIdentity,
    /// 基础分名次(0 起,与 [`rank_by_base_score`] 同一口径)。
    pub rank: u32,
    /// 归属桶;从未进入轮转的候选按第一保护证据归属。
    pub bucket: Bucket,
    /// 准入槽位(0 起,即 [`AdmissionPlan::entries`] 的下标);拒绝时为 `None`。
    pub slot: Option<u32>,
    /// 本次实际新增的字符前缀 Trie 节点数;拒绝时为 0(没有占用)。
    pub trie_cost: u16,
    /// 入选或被拒的唯一处置。
    pub outcome: PlanOutcome,
}

impl PlanRecord {
    /// 池内身份。
    pub fn id(&self) -> CandidateId {
        self.identity.id
    }

    /// 池序。
    pub fn pool_order(&self) -> PoolOrder {
        self.identity.pool_order
    }

    /// 是否入选。
    pub fn is_admitted(&self) -> bool {
        self.outcome.is_admitted()
    }

    /// 拒因;入选时为 `None`。
    pub fn reject_reason(&self) -> Option<AdmissionRejectReason> {
        self.outcome.reason()
    }
}

/// 账目与计划不一致的显式错误。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LedgerError {
    /// 记录条数与池大小不符:有候选被静默丢弃或重复记账。
    RecordCount { expected: usize, actual: usize },
    /// 按池序排好后逐个核对时发现缺位或乱序。
    MissingRecord(PoolOrder),
    /// 入选条数与计划不一致。
    AdmittedMismatch { plan: usize, ledger: usize },
    /// 拒绝条数与计划的 `deferred` 不一致。
    DeferredMismatch { plan: usize, ledger: usize },
    /// 记录的槽位指向了别的候选(或拒绝记录带了槽位)。
    SlotMismatch(CandidateId),
    /// 记录的桶与计划不一致。
    BucketMismatch(CandidateId),
}

/// 一次准入的只读账目。
///
/// 池内每条候选恰好一条记录,按池序排列;`入池候选 = 入选 + 显式拒因`,没有
/// 第三种结局。账目同时冻结本次生效的预算、领先段名额与各桶实际占用,事后能
/// 回答「这条为什么没进模型」,而不是只看一个 `deferred` 数字。
#[derive(Clone, Debug, PartialEq)]
pub struct AdmissionLedger {
    pool_len: usize,
    config: AdmissionConfig,
    budget: ScoreBudget,
    leading_slots: usize,
    stop: PlanStop,
    trie_nodes: usize,
    truncated: bool,
    quota_used: [usize; Bucket::COUNT],
    records: Vec<PlanRecord>,
}

impl AdmissionLedger {
    /// 池内候选总数(账目分母)。
    pub fn pool_len(&self) -> usize {
        self.pool_len
    }

    /// 记录条数;守恒时必须等于 [`Self::pool_len`]。
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// 没有候选的池。
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// 全部记录,按池序。
    pub fn records(&self) -> &[PlanRecord] {
        &self.records
    }

    /// 按池内身份取记录。
    pub fn record(&self, id: CandidateId) -> Option<&PlanRecord> {
        self.records
            .get(id.index())
            .filter(|record| record.identity.id == id)
    }

    /// 按「文本 + 消费跨度」取记录;同文异消费是两条不同的记录。
    pub fn find(&self, text: &str, coverage: InputCoverage) -> Option<&PlanRecord> {
        self.records
            .iter()
            .find(|record| record.identity.text == text && record.identity.coverage == coverage)
    }

    /// 入选记录,按池序。
    pub fn admitted(&self) -> impl Iterator<Item = &PlanRecord> + '_ {
        self.records.iter().filter(|record| record.is_admitted())
    }

    /// 拒绝记录,按池序。
    pub fn rejected(&self) -> impl Iterator<Item = &PlanRecord> + '_ {
        self.records.iter().filter(|record| !record.is_admitted())
    }

    /// 入选条数。
    pub fn admitted_count(&self) -> usize {
        self.records
            .iter()
            .filter(|record| record.is_admitted())
            .count()
    }

    /// 拒绝条数。
    pub fn rejected_count(&self) -> usize {
        self.records.len() - self.admitted_count()
    }

    /// 某个拒因的条数。
    pub fn rejected_count_of(&self, reason: AdmissionRejectReason) -> usize {
        self.records
            .iter()
            .filter(|record| record.reject_reason() == Some(reason))
            .count()
    }

    /// 停止原因。
    pub fn stop(&self) -> PlanStop {
        self.stop
    }

    /// 本次生效的配置(已按帧预算收紧)。
    pub fn config(&self) -> AdmissionConfig {
        self.config
    }

    /// 本帧预算原文。
    pub fn budget(&self) -> ScoreBudget {
        self.budget
    }

    /// 基础分领先段的名额。
    pub fn leading_slots(&self) -> usize {
        self.leading_slots
    }

    /// 实际展开的字符前缀节点数。
    pub fn trie_nodes(&self) -> usize {
        self.trie_nodes
    }

    /// 是否有候选因候选或 Trie 节点上限被跳过。
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// 某个桶实际占用的名额(含基础分领先段)。
    pub fn quota_used(&self, bucket: Bucket) -> usize {
        self.quota_used[bucket.index()]
    }

    /// 某个桶的配额;`Other` 没有配额,返回 `usize::MAX`。
    pub fn quota_of(&self, bucket: Bucket) -> usize {
        self.config.quotas.of(bucket)
    }

    /// 校验逐候选守恒与计划对齐。
    ///
    /// 逐项核对:记录数 = 池大小、按池序无缺位、入选槽位与桶和计划一致、
    /// 入选数 = 计划条数、拒绝数 = 计划 `deferred`。
    pub fn verify(&self, plan: &AdmissionPlan) -> Result<(), LedgerError> {
        if self.records.len() != self.pool_len {
            return Err(LedgerError::RecordCount {
                expected: self.pool_len,
                actual: self.records.len(),
            });
        }
        for (index, record) in self.records.iter().enumerate() {
            let order = PoolOrder(u32::try_from(index).unwrap_or(u32::MAX));
            if record.identity.pool_order != order {
                return Err(LedgerError::MissingRecord(order));
            }
            if record.is_admitted() {
                let Some(slot) = record.slot else {
                    return Err(LedgerError::SlotMismatch(record.identity.id));
                };
                if plan.entries().get(slot as usize).map(|entry| entry.id)
                    != Some(record.identity.id)
                {
                    return Err(LedgerError::SlotMismatch(record.identity.id));
                }
                if plan.bucket_of(record.identity.id) != Some(record.bucket) {
                    return Err(LedgerError::BucketMismatch(record.identity.id));
                }
            } else if record.slot.is_some() {
                return Err(LedgerError::SlotMismatch(record.identity.id));
            }
        }
        if self.admitted_count() != plan.len() {
            return Err(LedgerError::AdmittedMismatch {
                plan: plan.len(),
                ledger: self.admitted_count(),
            });
        }
        if self.rejected_count() != plan.deferred() {
            return Err(LedgerError::DeferredMismatch {
                plan: plan.deferred(),
                ledger: self.rejected_count(),
            });
        }
        Ok(())
    }
}

/// 一次追踪准入的结果:计划与账目。
#[derive(Clone, Debug, PartialEq)]
pub struct TracedAdmission {
    plan: AdmissionPlan,
    ledger: AdmissionLedger,
}

impl TracedAdmission {
    /// 准入计划;与未追踪入口逐位相同。
    pub fn plan(&self) -> &AdmissionPlan {
        &self.plan
    }

    /// 只读账目。
    pub fn ledger(&self) -> &AdmissionLedger {
        &self.ledger
    }

    /// 拆开取走计划与账目。
    pub fn into_parts(self) -> (AdmissionPlan, AdmissionLedger) {
        (self.plan, self.ledger)
    }
}

/// 协作停止点的返回值。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionHalt {
    /// 继续跑。
    Continue,
    /// 新键、焦点变化、重连等协作取消。
    Cancelled,
    /// 剩余时间耗尽。
    TimedOut,
}

impl AdmissionHalt {
    /// 是否要停下。
    const fn is_abort(self) -> bool {
        !matches!(self, Self::Continue)
    }

    /// 对应的计划停止原因。
    const fn stop(self) -> PlanStop {
        match self {
            Self::Continue => PlanStop::Completed,
            Self::Cancelled => PlanStop::Cancelled,
            Self::TimedOut => PlanStop::TimedOut,
        }
    }
}

/// 追踪准入的只读输入:停止探测与模型词表门。
///
/// 两个都是**调用方事实**,准入不猜:
///
/// * `halt` 返回 [`AdmissionHalt::Cancelled`] / [`AdmissionHalt::TimedOut`] 时在下一个
///   检查点停下,未尝试的候选记对应拒因;
/// * `unscorable` 声明「这条候选无法被当前模型评分」(空文本、全部 OOV token),
///   被它挡下的候选记 [`AdmissionRejectReason::OutOfVocabulary`]。
///
/// 都不设置时,追踪计划与未追踪入口逐位相同。
#[derive(Default)]
pub struct TraceOptions<'a> {
    /// 协作停止点;每个检查点调用一次。
    pub halt: Option<&'a mut dyn FnMut() -> AdmissionHalt>,
    /// 模型词表门;返回 `true` 表示这条候选无法评分。
    pub unscorable: Option<&'a dyn Fn(&Candidate) -> bool>,
}

impl<'a> TraceOptions<'a> {
    /// 不设停止点与词表门:计划与 [`admit_candidates`] 逐位相同。
    pub fn none() -> Self {
        Self::default()
    }

    /// 设置协作停止点。
    pub fn with_halt(mut self, halt: &'a mut dyn FnMut() -> AdmissionHalt) -> Self {
        self.halt = Some(halt);
        self
    }

    /// 设置模型词表门。
    pub fn with_unscorable(mut self, unscorable: &'a dyn Fn(&Candidate) -> bool) -> Self {
        self.unscorable = Some(unscorable);
        self
    }
}

impl std::fmt::Debug for TraceOptions<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TraceOptions")
            .field("halt", &self.halt.is_some())
            .field("unscorable", &self.unscorable.is_some())
            .finish()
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
    cancelled: F,
) -> AdmissionPlan
where
    F: FnMut() -> bool,
{
    admit_with_arm(
        pool,
        base_scores,
        budget,
        config,
        AdmissionArm::from_env(),
        cancelled,
    )
}

/// 显式选择实验臂,忽略环境变量。无取消探针时传入 `|| false`。
pub fn admit_with_arm(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
    arm: AdmissionArm,
    cancelled: impl FnMut() -> bool,
) -> AdmissionPlan {
    admit_with_boundary(pool, base_scores, budget, config, arm, [None; 2], cancelled)
}

/// 已发布基页第 5、4 位的原池 ID。三档共享，不从基础分排名猜测发布位置。
pub fn admit_with_boundary(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
    arm: AdmissionArm,
    boundary: [Option<CandidateId>; 2],
    mut cancelled: impl FnMut() -> bool,
) -> AdmissionPlan {
    let halt = move || {
        if cancelled() {
            AdmissionHalt::Cancelled
        } else {
            AdmissionHalt::Continue
        }
    };
    let (run, _) = run_plan(
        pool,
        base_scores,
        budget,
        config,
        arm,
        boundary,
        halt,
        SilentSink,
    );
    run.plan
}

/// 用默认配置追踪准入:不设停止点、不设词表门。
///
/// 计划与 [`admit_candidates`] 逐位相同,额外返回按池序排列的只读账目:
/// 池序、基础分名次、桶归属、消费跨度、入选槽位或唯一拒因,以及本次生效的
/// 预算与配额。
pub fn admit_traced(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
) -> TracedAdmission {
    admit_with_traced(
        pool,
        base_scores,
        budget,
        AdmissionConfig::default(),
        TraceOptions::default(),
    )
}

/// 追踪准入的显式配置版本。
///
/// 与 [`admit_with`] 走同一条实现:`options` 为空时计划逐位相同,只多一份账目。
/// 记账只在打开追踪时分配;关闭追踪的入口(本模块全部未追踪函数)不读账、
/// 不扫未尝试候选,计划与改造前逐位一致。
pub fn admit_with_traced(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
    options: TraceOptions<'_>,
) -> TracedAdmission {
    admit_with_arm_traced(
        pool,
        base_scores,
        budget,
        config,
        AdmissionArm::from_env(),
        options,
    )
}

/// 显式选择实验臂并生成逐候选账目,忽略环境变量。
pub fn admit_with_arm_traced(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
    arm: AdmissionArm,
    options: TraceOptions<'_>,
) -> TracedAdmission {
    let TraceOptions { halt, unscorable } = options;
    let mut halt = halt;
    let halt = move || match halt.as_mut() {
        Some(probe) => probe(),
        None => AdmissionHalt::Continue,
    };
    let (run, sink) = run_plan(
        pool,
        base_scores,
        budget,
        config,
        arm,
        [None; 2],
        halt,
        RecordingSink::new(pool.len(), unscorable),
    );
    let ledger = sink.into_ledger(&run);
    debug_assert!(
        ledger.verify(&run.plan).is_ok(),
        "准入账目必须逐候选守恒: {:?}",
        ledger.verify(&run.plan)
    );
    TracedAdmission {
        plan: run.plan,
        ledger,
    }
}

/// 协作取消检查步长;每 4 条候选看一次时钟/取消标志。
const CANCEL_CHECK_STRIDE: usize = 4;

/// 一次准入尝试的结果;账目按它写入选或拒因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AdmitAttempt {
    /// 已准入,拿到槽位与本次新增的 Trie 节点数。
    Admitted { slot: u32, trie_cost: usize },
    /// 字符前缀 Trie 节点预算装不下。
    TrieBudget,
    /// 同一身份重复出现;正常路径不会触发。
    Duplicate,
}

/// 准入填充器:两段共用同一份已准入集合与字符前缀 Trie 预算。
struct Filler<'pool> {
    entries: Vec<Admission>,
    admitted: HashSet<CandidateId>,
    prefixes: HashSet<&'pool str>,
    trie_nodes: usize,
    max_trie_nodes: usize,
    truncated: bool,
}

impl<'pool> Filler<'pool> {
    /// 准入一条候选;装不进节点预算时只跳过自己。
    fn try_admit(&mut self, candidate: &'pool Candidate, bucket: Bucket) -> AdmitAttempt {
        self.try_admit_head(candidate, bucket, false)
    }

    fn try_admit_head(
        &mut self,
        candidate: &'pool Candidate,
        bucket: Bucket,
        ranked_head: bool,
    ) -> AdmitAttempt {
        if self.admitted.contains(&candidate.id) {
            return AdmitAttempt::Duplicate;
        }
        // 排名轮常连续选入长词。字节数是新增字符前缀数的上界,肯定装得下时
        // 一次插入即可按集合增量精确计费。否则先只读探测,拒绝不污染前缀集。
        let cost = if ranked_head && candidate.text.len() <= self.max_trie_nodes - self.trie_nodes {
            let before = self.prefixes.len();
            trie_add(&candidate.text, &mut self.prefixes);
            self.prefixes.len() - before
        } else {
            let cost = trie_cost(&candidate.text, &self.prefixes);
            if self.trie_nodes + cost > self.max_trie_nodes {
                self.truncated = true;
                return AdmitAttempt::TrieBudget;
            }
            trie_add(&candidate.text, &mut self.prefixes);
            cost
        };
        self.trie_nodes += cost;
        self.admitted.insert(candidate.id);
        let slot = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        self.entries.push(Admission {
            id: candidate.id,
            bucket,
        });
        AdmitAttempt::Admitted {
            slot,
            trie_cost: cost,
        }
    }
}

/// 准入记账口。
///
/// 追踪关闭时只有 [`SilentSink`] 一个实现:所有方法内联为空,补账扫描整段在
/// 编译期消失,计划与改造前逐位一致;打开时用 [`RecordingSink`] 记一条账。
trait PlanSink {
    /// 编译期开关;关闭时连未尝试候选的补账扫描都不发生。
    const ENABLED: bool;

    /// 候选拿到准入槽位。
    fn admitted(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        slot: u32,
        trie_cost: usize,
    );

    /// 候选在本次尝试中被拒绝。
    fn rejected(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        reason: AdmissionRejectReason,
    );

    /// 停止后补记从未尝试的候选;记过的候选由实现自己跳过。
    fn unreached(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        reason: AdmissionRejectReason,
    );

    /// 调用方声明的模型词表门;默认全部可评分。
    fn unscorable(&self, _candidate: &Candidate) -> bool {
        false
    }
}

/// 零实现 sink:追踪关闭时唯一的实例。
struct SilentSink;

impl PlanSink for SilentSink {
    const ENABLED: bool = false;

    fn admitted(&mut self, _: &Candidate, _: usize, _: Bucket, _: u32, _: usize) {}

    fn rejected(&mut self, _: &Candidate, _: usize, _: Bucket, _: AdmissionRejectReason) {}

    fn unreached(&mut self, _: &Candidate, _: usize, _: Bucket, _: AdmissionRejectReason) {}
}

/// 记账 sink:只为一次追踪运行分配。
struct RecordingSink<'gate> {
    seen: Vec<bool>,
    records: Vec<PlanRecord>,
    unscorable: Option<&'gate dyn Fn(&Candidate) -> bool>,
}

impl<'gate> RecordingSink<'gate> {
    fn new(pool_len: usize, unscorable: Option<&'gate dyn Fn(&Candidate) -> bool>) -> Self {
        Self {
            seen: vec![false; pool_len],
            records: Vec::with_capacity(pool_len),
            unscorable,
        }
    }

    /// 记一条账;同一池序只留第一条。
    fn note(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        slot: Option<u32>,
        trie_cost: usize,
        outcome: PlanOutcome,
    ) {
        let order = PoolOrder::of(candidate);
        match self.seen.get_mut(order.index()) {
            Some(seen) if !*seen => *seen = true,
            // 重复记账会让守恒校验失败;这里只保留第一条,不吞掉池内缺位。
            _ => return,
        }
        self.records.push(PlanRecord {
            identity: CandidateIdentity::of(candidate),
            rank: u32::try_from(rank).unwrap_or(u32::MAX),
            bucket,
            slot,
            trie_cost: u16::try_from(trie_cost).unwrap_or(u16::MAX),
            outcome,
        });
    }

    /// 收尾:按池序排好,并把各桶实际占用汇总进账目。
    fn into_ledger(mut self, run: &PlanRun) -> AdmissionLedger {
        self.records
            .sort_by_key(|record| record.identity.pool_order);
        let mut quota_used = [0usize; Bucket::COUNT];
        for record in &self.records {
            if record.is_admitted() {
                quota_used[record.bucket.index()] += 1;
            }
        }
        AdmissionLedger {
            pool_len: self.seen.len(),
            config: run.config,
            budget: run.budget,
            leading_slots: run.leading,
            stop: run.stop,
            trie_nodes: run.plan.trie_nodes,
            truncated: run.plan.truncated,
            quota_used,
            records: self.records,
        }
    }
}

impl PlanSink for RecordingSink<'_> {
    const ENABLED: bool = true;

    fn admitted(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        slot: u32,
        trie_cost: usize,
    ) {
        self.note(
            candidate,
            rank,
            bucket,
            Some(slot),
            trie_cost,
            PlanOutcome::Admitted,
        );
    }

    fn rejected(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        reason: AdmissionRejectReason,
    ) {
        self.note(
            candidate,
            rank,
            bucket,
            None,
            0,
            PlanOutcome::Rejected(reason),
        );
    }

    fn unreached(
        &mut self,
        candidate: &Candidate,
        rank: usize,
        bucket: Bucket,
        reason: AdmissionRejectReason,
    ) {
        self.note(
            candidate,
            rank,
            bucket,
            None,
            0,
            PlanOutcome::Rejected(reason),
        );
    }

    fn unscorable(&self, candidate: &Candidate) -> bool {
        self.unscorable.is_some_and(|gate| gate(candidate))
    }
}

/// 一次运行的非账目摘要;追踪关闭时同样只含定长字段。
struct PlanRun {
    plan: AdmissionPlan,
    stop: PlanStop,
    leading: usize,
    config: AdmissionConfig,
    budget: ScoreBudget,
}

/// 简拼竞争加速的采样窗口:只看基础分名次最前的这些中文竞争整串。
const ABBREV_ACCEL_WINDOW: usize = 16;
/// 采样窗口里至少要有的中文竞争整串条数;少于它不算「简拼占多数」。
const ABBREV_ACCEL_MIN_HEADS: usize = 4;
/// 采样窗口里简拼读法的最小占比(分子,分母):`≥ 3/4` 才算简拼竞争。
const ABBREV_ACCEL_RATIO: (usize, usize) = (3, 4);
/// H 加速成功数上限的除数:`floor(cap / 3)`。
const ABBREV_ACCEL_DIVISOR: usize = 3;
/// 每两次成功入账换一次 H 加速。
const ABBREV_ACCEL_CREDIT: usize = 2;

/// 一帧的简拼竞争证据:采样窗口里的整串条数与其中简拼条数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AbbrevCompetition {
    heads: usize,
    abbreviation: usize,
}

/// 显式自定义的保守配置:配额或领先占比被改写后一律走旧路。
///
/// 只有默认准入策略(默认配额 + 默认领先占比)才允许打开简拼竞争加速;消融与
/// 显式覆盖因此保持 PKG24A 之前的逐位行为,不给实验臂引入新变量。
fn uses_default_admission_policy(config: &AdmissionConfig) -> bool {
    config.quotas == BucketQuotas::default() && config.leading_percent == LEADING_PERCENT
}

/// 简拼竞争证据:基础分名次最前的 16 个中文竞争 Whole 里至少 4 个、至少 3/4 是
/// 简拼读法,且窗口里没有精确中文整串。任一条件不成立就返回 `None`。
///
/// 只看**头部**证据:名次很靠后的简拼整串不构成「这一帧的全简拼竞争」,池没超限
/// 时也没有取舍,两者都不该改变准入顺序。
fn abbreviation_competition(
    pool: &CandidatePool,
    ranked: &[(CandidateId, f64)],
) -> Option<AbbrevCompetition> {
    let mut competition = AbbrevCompetition {
        heads: 0,
        abbreviation: 0,
    };
    let mut exact = 0usize;
    for &(id, _) in ranked {
        let Some(candidate) = pool.get(id) else {
            continue;
        };
        if !is_chinese_whole_competitive(candidate) {
            continue;
        }
        competition.heads += 1;
        if candidate.reading.kind == ReadingKind::Abbreviation {
            competition.abbreviation += 1;
        }
        if has_exact_reading(candidate) {
            exact += 1;
        }
        if competition.heads == ABBREV_ACCEL_WINDOW {
            break;
        }
    }
    if competition.heads < ABBREV_ACCEL_MIN_HEADS || exact > 0 {
        return None;
    }
    let (numerator, denominator) = ABBREV_ACCEL_RATIO;
    if competition.abbreviation * denominator < competition.heads * numerator {
        return None;
    }
    Some(competition)
}

/// H 候选资格:该类的整段读法,且没有拒绝、补全、弱读与纠错证据。
///
/// 「拒绝」是用户明确误选惩罚(`PersonalEvidence::explicit_rejection`),不是本轮
/// 准入没给名额;「补全」是末音节补全/联想(`Learning::completion`);「弱读」是
/// 只作次级简拼读法的标记(`Reading::weaker`);「纠错」是手误、模糊改动与学习
/// 层纠正(`needs_correction`)。
///
/// 资格只看**候选自身**:不读目标文本、不猜词长、不改变桶归属;组合路径与独立
/// 整词一视同仁,各自留在自己的保护桶里竞争。
fn is_acceleration_candidate(candidate: &Candidate) -> bool {
    candidate.coverage.kind == Coverage::Whole
        && candidate.reading.kind == ReadingKind::Abbreviation
        && !candidate.source.is_english()
        && candidate.language != Language::English
        && !candidate.reading.weaker
        && !candidate.learning.completion
        && !candidate.personal.is_rejected()
        && !needs_correction(candidate)
}

type BucketLists = [Vec<(CandidateId, usize)>; Bucket::COUNT];

fn hard(bucket: Bucket) -> bool {
    matches!(bucket, Bucket::WholeConfirmation | Bucket::RightBoundary)
}

fn collect_buckets(
    pool: &CandidatePool,
    ranked: &[(CandidateId, f64)],
    leading: usize,
    lists: &mut BucketLists,
) {
    for (rank, &(id, _)) in ranked.iter().enumerate().skip(leading) {
        if let Some(candidate) = pool.get(id) {
            let bucket = protection_of(candidate).unwrap_or(Bucket::Other);
            lists[bucket.index()].push((id, rank));
        }
    }
}

// 仅硬桶非空时需要证明。排名是全池排列,按池序累加相同的非负超额即可。
fn trie_bound_fits(pool: &CandidatePool, config: AdmissionConfig) -> bool {
    let cap = config.max_candidates;
    let allowance = config.max_trie_nodes / cap.max(1) / 4 * 3;
    let mut bound = allowance * cap;
    for candidate in pool.iter() {
        if candidate.text.len() > allowance {
            bound = bound.saturating_add(candidate.text.chars().count().saturating_sub(allowance));
            if bound > config.max_trie_nodes {
                return false;
            }
        }
    }
    true
}

/// 只为实际非空的硬桶留位。不能证明所有硬项都能装入时沿用父调度,
/// 避免为找出父计划的入选 ID 再填充一次。Trie 上界忽略共享前缀。
fn hard_reserve(
    pool: &CandidatePool,
    lists: &BucketLists,
    config: AdmissionConfig,
    leading: usize,
) -> Option<usize> {
    // 用原领先段分桶检查,避免扩大的领先段吞掉硬项后漏检。
    if lists[Bucket::WholeConfirmation.index()].is_empty()
        && lists[Bucket::RightBoundary.index()].is_empty()
    {
        return Some(0);
    }
    if !trie_bound_fits(pool, config) {
        return None;
    }
    let mut reserve = 0;
    let mut first_soft = 0;
    for bucket in Bucket::ALL {
        let list = &lists[bucket.index()];
        let start = list.partition_point(|&(_, rank)| rank < leading);
        let count = list.len() - start;
        if hard(bucket) {
            if count > config.quotas.of(bucket) {
                return None;
            }
            reserve += count;
        } else if count > 0 && config.quotas.of(bucket) > 0 {
            first_soft += 1;
        }
    }
    if reserve > 0 && leading + reserve + first_soft > config.max_candidates {
        return None;
    }
    Some(reserve)
}

/// 各桶未尝试队首里原 `rank` 最小的一项;配额已满的桶不参与,已尝试的旧项跳过。
///
/// 返回 `(桶下标, 候选, 原 rank)`;同 rank 不可能出现(名次唯一),平手按
/// [`Bucket::ALL`] 的轮转顺序,保持确定。
fn next_ranked_head(
    lists: &[Vec<(CandidateId, usize)>; Bucket::COUNT],
    cursors: &mut [usize; Bucket::COUNT],
    attempted: &[bool],
    used: &[usize; Bucket::COUNT],
    quotas: &BucketQuotas,
    hard_only: bool,
) -> Option<(usize, CandidateId, usize)> {
    let mut best: Option<(usize, CandidateId, usize)> = None;
    for bucket in Bucket::ALL {
        let slot = bucket.index();
        if (hard_only && !hard(bucket)) || used[slot] >= quotas.of(bucket) {
            continue;
        }
        let mut cursor = cursors[slot];
        let mut head = None;
        while let Some(&(id, rank)) = lists[slot].get(cursor) {
            if attempted.get(id.index()).copied().unwrap_or(false) {
                cursor += 1;
            } else {
                head = Some((id, rank));
                break;
            }
        }
        cursors[slot] = cursor;
        let Some((id, rank)) = head else {
            continue;
        };
        match best {
            Some((_, _, best_rank)) if best_rank <= rank => {}
            _ => best = Some((slot, id, rank)),
        }
    }
    best
}

/// 预留清零后,普通排名轮只剩软桶。按 rank 降序存放,最小项在末尾。
/// 每桶队首只会后移,H 插队也只会令缓存的 rank 偏小,故只需校验最小项。
#[derive(Default)]
struct SoftHeads {
    heads: [(usize, usize); Bucket::COUNT],
    len: usize,
}

impl SoftHeads {
    fn insert(&mut self, rank: usize, slot: usize) {
        let mut pos = self.len;
        while pos > 0 && self.heads[pos - 1].0 < rank {
            self.heads[pos] = self.heads[pos - 1];
            pos -= 1;
        }
        self.heads[pos] = (rank, slot);
        self.len += 1;
    }

    fn select(
        &mut self,
        lists: &BucketLists,
        cursors: &mut [usize; Bucket::COUNT],
        attempted: &[bool],
        used: &[usize; Bucket::COUNT],
        quotas: &BucketQuotas,
    ) -> Option<usize> {
        // 队列清空即为末轮,后续不会再有新桶加入。
        if self.len == 0 {
            for bucket in Bucket::ALL {
                let slot = bucket.index();
                // H 可能已取走最后的硬项,仍要推进其普通游标以保持末轮取消点。
                if used[slot] < quotas.of(bucket) {
                    if let Some(&(_, rank)) = lists[slot].get(cursors[slot]) {
                        self.insert(rank, slot);
                    }
                }
            }
        }
        while self.len > 0 {
            let (cached, slot) = self.heads[self.len - 1];
            self.len -= 1;
            if used[slot] >= quotas.of(Bucket::ALL[slot]) {
                continue;
            }
            while let Some(&(id, rank)) = lists[slot].get(cursors[slot]) {
                if !attempted.is_empty() && attempted[id.index()] {
                    cursors[slot] += 1;
                    continue;
                }
                // 上轮胜者出队后仅更新该桶。若仍是最小项,直接复用末位。
                if rank == cached || self.len == 0 || rank < self.heads[self.len - 1].0 {
                    self.heads[self.len] = (rank, slot);
                    self.len += 1;
                    return Some(slot);
                }
                self.insert(rank, slot);
                break;
            }
        }
        None
    }
}

/// 一次准入的唯一实现:两段式计划 + 可选只读记账。
///
/// 顺序固定为「基础分领先段 → 保护桶轮转」,与蓝图一致;记账只观察决定,
/// 不改决定。追踪关闭时 [`PlanSink::ENABLED`] 为 `false`,补账扫描整段消失,
/// 也没有任何额外分配。
#[allow(clippy::too_many_arguments)]
fn run_plan<S: PlanSink>(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    budget: &ScoreBudget,
    config: AdmissionConfig,
    mut arm: AdmissionArm,
    boundary: [Option<CandidateId>; 2],
    mut halt: impl FnMut() -> AdmissionHalt,
    mut sink: S,
) -> (PlanRun, S) {
    let config = config.within_budget(budget);
    let ranked = rank_by_base_score(pool, base_scores);
    let original = config.leading_slots(pool.len());
    let mut leading = original;
    let mut lists: BucketLists = std::array::from_fn(|_| Vec::new());
    // 排名臂不改变领先段,可以与 Off 一样推迟分桶,领先段取消时无需准备。
    if pool.len() <= config.max_candidates {
        arm = AdmissionArm::Off;
    }
    let prepared = matches!(arm, AdmissionArm::LeadThird | AdmissionArm::LeadHalf);
    let mut reserved = 0;
    if prepared {
        collect_buckets(pool, &ranked, original, &mut lists);
        let proposed = arm.leading(config, original);
        if let Some(count) = hard_reserve(pool, &lists, config, proposed) {
            reserved = count;
            leading = proposed;
            if leading > original {
                for list in &mut lists {
                    list.drain(..list.partition_point(|&(_, rank)| rank < leading));
                }
            }
        } else {
            arm = AdmissionArm::Off;
        }
    }
    let mut stop = PlanStop::Completed;
    // 排名轮按每项六个前缀估算初始容量,受两档预算约束,不改变实际配额。
    let hint = if arm == AdmissionArm::Round2Rank {
        config.max_candidates.min(MAX_CANDIDATES)
    } else {
        0
    };
    let mut filler = Filler {
        entries: Vec::with_capacity(config.max_candidates.min(pool.len())),
        admitted: HashSet::with_capacity(hint),
        prefixes: HashSet::with_capacity((hint * 6).min(config.max_trie_nodes)),
        trie_nodes: 0,
        max_trie_nodes: config.max_trie_nodes,
        truncated: false,
    };

    // 第 1 段:基础分领先段。名次就是证据,不再按桶重新分配。
    for (rank, &(id, _)) in ranked.iter().take(leading).enumerate() {
        if rank % CANCEL_CHECK_STRIDE == 0 {
            let halted = halt();
            if halted.is_abort() {
                stop = halted.stop();
                break;
            }
        }
        let Some(candidate) = pool.get(id) else {
            continue;
        };
        if sink.unscorable(candidate) {
            sink.rejected(
                candidate,
                rank,
                Bucket::BaseRank,
                AdmissionRejectReason::OutOfVocabulary,
            );
            continue;
        }
        match filler.try_admit(candidate, Bucket::BaseRank) {
            AdmitAttempt::Admitted { slot, trie_cost } => {
                sink.admitted(candidate, rank, Bucket::BaseRank, slot, trie_cost)
            }
            AdmitAttempt::TrieBudget => sink.rejected(
                candidate,
                rank,
                Bucket::BaseRank,
                AdmissionRejectReason::TrieBudget,
            ),
            AdmitAttempt::Duplicate => sink.rejected(
                candidate,
                rank,
                Bucket::BaseRank,
                AdmissionRejectReason::Duplicate,
            ),
        }
    }

    // 第 2 段:领先段之外的保护桶。一个候选只进一个桶:按第一保护证据归类,
    // 没有保护证据的进 Other(它们仍按名次排队,只是排在所有桶之后)。
    //
    // 简拼竞争加速(PKG-24B)只改这一段:证据成立时每个桶再稳定分出一条 H 队列,
    // 先照旧轮转一轮保住各非空桶的第一次机会,之后每两次成功入账在 H 队首里插
    // 一次「原 rank 最小者」。未触发时 `accelerated` 为 `false`、`attempted` 零长,
    // 这一段与旧路逐位一致。
    let mut acceleration = AccelerationReport::default();
    if stop == PlanStop::Completed {
        if !prepared {
            collect_buckets(pool, &ranked, leading, &mut lists);
            if arm == AdmissionArm::Round2Rank {
                match hard_reserve(pool, &lists, config, leading) {
                    Some(count) => reserved = count,
                    None => arm = AdmissionArm::Off,
                }
            }
        }

        // 触发条件:池超限 + 默认准入策略 + 采样窗口给出简拼竞争证据。
        if uses_default_admission_policy(&config) && pool.len() > config.max_candidates {
            if let Some(competition) = abbreviation_competition(pool, &ranked) {
                acceleration.triggered = true;
                acceleration.sampled_heads = competition.heads;
                acceleration.abbreviation_heads = competition.abbreviation;
                acceleration.h_cap = config.max_candidates / ABBREV_ACCEL_DIVISOR;
            }
        }

        // H 队列:同一份 ranked 顺序,按第一保护桶稳定分队,各自独立游标。
        let mut h_lists: [Vec<(CandidateId, usize)>; Bucket::COUNT] =
            std::array::from_fn(|_| Vec::new());
        if acceleration.triggered {
            for bucket in Bucket::ALL {
                for &(id, rank) in &lists[bucket.index()] {
                    if pool.get(id).is_some_and(is_acceleration_candidate) {
                        h_lists[bucket.index()].push((id, rank));
                    }
                }
            }
            acceleration.h_pool = h_lists.iter().map(Vec::len).sum();
        }
        let accelerated = acceleration.h_pool > 0 && acceleration.h_cap > 0;
        // 已尝试位图:每个候选只尝试一次;追踪 sink 的 `seen` 语义不变(只记首次)。
        let mut attempted = if accelerated {
            vec![false; pool.len()]
        } else {
            Vec::new()
        };

        let mut cursors = [0usize; Bucket::COUNT];
        let mut h_cursors = [0usize; Bucket::COUNT];
        let mut used = [0usize; Bucket::COUNT];
        let mut h_used = 0usize;
        // 已入账但还没换成 H 名额的成功数;第一轮永远是旧轮转,故初值为 0。
        let mut credit = 0usize;
        let mut soft_heads = SoftHeads::default();
        let mut first_round = true;
        let mut protect = arm == AdmissionArm::Round2Rank && boundary.iter().any(Option::is_some);
        'rotation: loop {
            let halted = halt();
            if halted.is_abort() {
                stop = halted.stop();
                break;
            }
            let mut progressed = false;

            // 首轮后仅抢一次普通队首，未命中仍由 H 和原排名轮决定。
            let locked = reserved > 0 && filler.entries.len() + reserved >= config.max_candidates;
            let protected = if !first_round
                && std::mem::take(&mut protect)
                && filler.entries.len() < config.max_candidates
            {
                boundary.into_iter().flatten().find_map(|id| {
                    let anchor = pool.get(id)?;
                    let covered = |id| {
                        pool.get(id)
                            .is_some_and(|c| crate::family::same_family(anchor, c))
                    };
                    if !crate::publish::counts_as_composition(anchor)
                        || filler.entries.iter().any(|entry| covered(entry.id))
                    {
                        return None;
                    }
                    Bucket::ALL
                        .into_iter()
                        .filter_map(|bucket| {
                            let slot = bucket.index();
                            if used[slot] >= config.quotas.of(bucket) || locked && !hard(bucket) {
                                return None;
                            }
                            let (offset, &(id, rank)) =
                                lists[slot][cursors[slot]..].iter().enumerate().find(
                                    |(_, (id, _))| attempted.is_empty() || !attempted[id.index()],
                                )?;
                            let candidate = pool.get(id)?;
                            (covered(id)
                                && !sink.unscorable(candidate)
                                && trie_cost(&candidate.text, &filler.prefixes)
                                    <= filler.max_trie_nodes - filler.trie_nodes)
                                .then_some((rank, slot, offset))
                        })
                        .min()
                })
            } else {
                None
            };

            // H 加速:取各桶 H 队首里原 rank 最小者;Trie 装不下只跳过自己。
            if protected.is_none()
                && accelerated
                && h_used < acceleration.h_cap
                && credit >= ABBREV_ACCEL_CREDIT
            {
                'head: loop {
                    let halted = halt();
                    if halted.is_abort() {
                        stop = halted.stop();
                        break 'rotation;
                    }
                    let Some((slot, id, rank)) = next_ranked_head(
                        &h_lists,
                        &mut h_cursors,
                        &attempted,
                        &used,
                        &config.quotas,
                        reserved > 0 && filler.entries.len() + reserved >= config.max_candidates,
                    ) else {
                        break 'head;
                    };
                    h_cursors[slot] += 1;
                    attempted[id.index()] = true;
                    if filler.entries.len() >= config.max_candidates {
                        filler.truncated = true;
                        stop = PlanStop::CandidateCap;
                        break 'rotation;
                    }
                    let Some(candidate) = pool.get(id) else {
                        continue 'head;
                    };
                    let bucket = Bucket::ALL[slot];
                    if hard(bucket) {
                        reserved = reserved.saturating_sub(1);
                    }
                    if sink.unscorable(candidate) {
                        sink.rejected(
                            candidate,
                            rank,
                            bucket,
                            AdmissionRejectReason::OutOfVocabulary,
                        );
                        continue 'head;
                    }
                    match filler.try_admit(candidate, bucket) {
                        AdmitAttempt::Admitted {
                            slot: entry,
                            trie_cost,
                        } => {
                            used[slot] += 1;
                            h_used += 1;
                            credit = credit.saturating_sub(ABBREV_ACCEL_CREDIT);
                            progressed = true;
                            sink.admitted(candidate, rank, bucket, entry, trie_cost);
                            break 'head;
                        }
                        AdmitAttempt::TrieBudget => sink.rejected(
                            candidate,
                            rank,
                            bucket,
                            AdmissionRejectReason::TrieBudget,
                        ),
                        AdmitAttempt::Duplicate => {
                            sink.rejected(candidate, rank, bucket, AdmissionRejectReason::Duplicate)
                        }
                    }
                }
            }

            // 首轮每桶一次机会。Round2Rank 此后每次重选最靠前的未尝试队首。
            // 仅剩预留槽时,普通轮转和 H 都只允许确认或右边界入选。
            if !progressed {
                let mut accepted = 0usize;
                let by_rank = arm == AdmissionArm::Round2Rank && !first_round;
                first_round = false;
                let locked =
                    reserved > 0 && filler.entries.len() + reserved >= config.max_candidates;
                let selected = if let Some((_, slot, offset)) = protected {
                    cursors[slot] += offset;
                    Some(slot)
                } else if by_rank && reserved == 0 {
                    soft_heads.select(&lists, &mut cursors, &attempted, &used, &config.quotas)
                } else if by_rank {
                    next_ranked_head(
                        &lists,
                        &mut cursors,
                        &attempted,
                        &used,
                        &config.quotas,
                        locked,
                    )
                    .map(|(slot, _, _)| slot)
                } else {
                    None
                };
                // 无队首时保留原来的末轮探测,包括取消回调的调用次序。
                let slots = selected.map_or(0..Bucket::COUNT, |slot| slot..slot + 1);
                for slot in slots {
                    let bucket = Bucket::ALL[slot];
                    if reserved > 0
                        && filler.entries.len() + reserved >= config.max_candidates
                        && !hard(bucket)
                    {
                        continue;
                    }
                    // 已选队首通过了配额与 attempted 检查,只试一次。
                    while selected.is_some() || used[slot] < config.quotas.of(bucket) {
                        let halted = halt();
                        if halted.is_abort() {
                            stop = halted.stop();
                            break 'rotation;
                        }
                        let Some(&(id, rank)) = lists[slot].get(cursors[slot]) else {
                            break;
                        };
                        cursors[slot] += 1;
                        if !attempted.is_empty() {
                            if selected.is_none() && attempted[id.index()] {
                                continue;
                            }
                            attempted[id.index()] = true;
                        }
                        if filler.entries.len() >= config.max_candidates {
                            filler.truncated = true;
                            stop = PlanStop::CandidateCap;
                            break 'rotation;
                        }
                        let Some(candidate) = pool.get(id) else {
                            continue;
                        };
                        if hard(bucket) && reserved > 0 {
                            reserved -= 1;
                            progressed = true;
                        }
                        // 排名轮每次只试一个队首。拒绝后重新比较,不能让同桶下一项插队。
                        if selected.is_some() {
                            progressed = true;
                        }
                        if sink.unscorable(candidate) {
                            sink.rejected(
                                candidate,
                                rank,
                                bucket,
                                AdmissionRejectReason::OutOfVocabulary,
                            );
                            if selected.is_some() {
                                break;
                            }
                            continue;
                        }
                        match filler.try_admit_head(candidate, bucket, selected.is_some()) {
                            AdmitAttempt::Admitted {
                                slot: entry,
                                trie_cost,
                            } => {
                                used[slot] += 1;
                                accepted += 1;
                                progressed = true;
                                sink.admitted(candidate, rank, bucket, entry, trie_cost);
                                break;
                            }
                            AdmitAttempt::TrieBudget => sink.rejected(
                                candidate,
                                rank,
                                bucket,
                                AdmissionRejectReason::TrieBudget,
                            ),
                            AdmitAttempt::Duplicate => sink.rejected(
                                candidate,
                                rank,
                                bucket,
                                AdmissionRejectReason::Duplicate,
                            ),
                        }
                        if selected.is_some() {
                            break;
                        }
                    }
                }
                credit = credit.saturating_add(accepted);
            }
            if !progressed {
                break;
            }
        }
        acceleration.h_admitted = h_used;
    }

    // 补账:停止或配额用尽后从未尝试的候选也要有唯一拒因,零静默丢弃。
    // 追踪关闭时这一整段在编译期消失。
    if S::ENABLED {
        let reason = stop.unreached_reason();
        for (rank, &(id, _)) in ranked.iter().enumerate() {
            let Some(candidate) = pool.get(id) else {
                continue;
            };
            let bucket = protection_of(candidate).unwrap_or(Bucket::Other);
            sink.unreached(candidate, rank, bucket, reason);
        }
    }

    let trie_nodes = filler.trie_nodes;
    let truncated = filler.truncated;
    let entries = filler.entries;
    let plan = AdmissionPlan {
        deferred: pool.len().saturating_sub(entries.len()),
        entries,
        trie_nodes,
        truncated,
        cancelled: stop.is_abort(),
        acceleration,
    };
    (
        PlanRun {
            plan,
            stop,
            leading,
            config,
            budget: *budget,
        },
        sink,
    )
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

    /// 守卫按三元身份唯一,多个句柄共用同一槽,终态只写一次。
    #[test]
    fn pending_guard_is_unique_by_identity_and_writes_one_terminal_state() {
        let registry = TransactionRegistry::new();
        let key = tx_key(1, 1, 1, 1, 1, 0xA1);
        assert_eq!(registry.begin(key), BeginOutcome::Started);
        // 同键 begin 幂等;begin_guard 必须能拿到同一个槽。
        let by_key = registry.begin_guard(key).expect("by key");
        let by_id = registry.pending_guard_by_id(key.id()).expect("by id");
        let by_triple = registry
            .guard_for(key.session, key.incarnation, key.request_seq)
            .expect("by triple");
        assert!(by_key.is_pending() && by_id.is_pending() && by_triple.is_pending());

        assert!(by_key.finish_base());
        assert!(!by_key.finish_base(), "重复基础完成必须失败");
        assert!(!by_key.finish_enhanced(), "基础终态后增强必须失败关闭");
        assert!(!by_id.finish_enhanced(), "第二个守卫不得再写终态");
        assert!(!by_triple.finish_base(), "第三个守卫不得再写终态");
        assert!(!by_key.is_pending());

        assert_eq!(registry.phase(key), Some(TransactionPhase::SealedBase));
        assert_eq!(registry.history(key.session).len(), 1);
        let audit = registry.audit();
        assert_eq!(audit.sealed_base, 1);
        assert_eq!(audit.sealed_enhanced, 0);
        assert!(audit.rejected_duplicate >= 2, "{audit:?}");
        assert!(audit.rejected_late >= 1, "{audit:?}");
        assert_eq!(audit.duplicate_commit, 0);
        assert!(audit.is_clean());

        // 终态键不再发守卫;开始路径也不能复活它。
        assert!(registry.pending_guard(key).is_none());
        assert!(registry.pending_guard_by_id(key.id()).is_none());
        assert!(registry.begin_guard(key).is_none());
    }

    /// 取消、替代与旧键 begin 共用同一个槽:旧守卫立即失效且不能复活。
    #[test]
    fn pending_guard_shares_its_slot_with_cancel_and_replacement() {
        let registry = TransactionRegistry::new();
        let first = tx_key(1, 1, 1, 1, 1, 0x01);
        assert_eq!(registry.begin(first), BeginOutcome::Started);
        let first_guard = registry.pending_guard(first).expect("first guard");
        assert!(first_guard.is_pending());
        assert!(registry.cancel_session(
            first.session,
            first.incarnation,
            CancelReason::PrivacyChanged
        ));
        assert!(!first_guard.is_pending(), "取消后守卫必须立刻失效");
        assert!(!first_guard.finish_base(), "取消后基础完成必须失败");
        assert!(!first_guard.finish_enhanced(), "取消后增强完成必须失败");
        assert_eq!(registry.phase(first), Some(TransactionPhase::Cancelled));

        let second = tx_key(2, 1, 2, 2, 1, 0x02);
        assert_eq!(registry.begin(second), BeginOutcome::Started);
        let second_guard = registry.pending_guard(second).expect("second guard");
        // 旧键不能再 begin 复活,也不能替换当前 Pending。
        assert!(registry.begin_guard(first).is_none());
        assert!(second_guard.is_pending());

        let third = tx_key(3, 1, 3, 3, 1, 0x03);
        assert_eq!(registry.begin(third), BeginOutcome::ReplacedPending);
        assert!(!second_guard.is_pending(), "替代后旧守卫必须失效");
        assert!(!second_guard.finish_enhanced(), "替代后旧守卫不得写增强");
        let third_guard = registry.pending_guard(third).expect("third guard");
        assert!(third_guard.finish_enhanced());
        assert!(!third_guard.finish_base());
        assert_eq!(
            registry.phase(third),
            Some(TransactionPhase::SealedEnhanced)
        );

        let audit = registry.audit();
        assert_eq!(audit.sealed_base, 0);
        assert_eq!(audit.sealed_enhanced, 1);
        assert!(audit.cancelled >= 2, "取消 + 替代都计撤销: {audit:?}");
        assert_eq!(audit.duplicate_commit, 0);
        assert_eq!(audit.late_reorder, 0);
        assert_eq!(audit.stale_apply, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 增强终态独占:增强之后再封基础必须失败,不能出现双终态。
    #[test]
    fn enhanced_terminal_is_exclusive_and_base_cannot_overwrite_it() {
        let registry = TransactionRegistry::new();
        let key = tx_key(1, 1, 1, 1, 1, 0xE1);
        assert!(registry.begin(key).accepted());
        let guard = registry.pending_guard(key).expect("guard");
        assert!(guard.finish_enhanced());
        assert!(!guard.finish_enhanced());
        assert!(!guard.finish_base(), "增强终态后基础页不得覆盖");
        assert_eq!(registry.phase(key), Some(TransactionPhase::SealedEnhanced));
        let audit = registry.audit();
        assert_eq!(audit.sealed_base, 0);
        assert_eq!(audit.sealed_enhanced, 1);
        assert_eq!(audit.duplicate_commit, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 可控时序的等待过期:等待方在 finish 之前先看到取消,增强必须失败关闭。
    #[test]
    fn a_waiting_guard_sees_expiry_before_it_can_finish() {
        use std::sync::{Arc, mpsc};

        let registry = Arc::new(TransactionRegistry::new());
        let key = tx_key(1, 1, 1, 1, 1, 0x77);
        assert!(registry.begin(key).accepted());
        let guard = Arc::new(registry.pending_guard(key).expect("guard"));
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = {
            let guard = Arc::clone(&guard);
            std::thread::spawn(move || {
                release_rx.recv().expect("release");
                let won = guard.finish_enhanced();
                done_tx.send(won).expect("done");
            })
        };
        // 可控时序:等待方停在 finish 之前,先让预算过期/组合结束。
        assert!(registry.cancel(key, CancelReason::CompositionEnded));
        assert!(!guard.is_pending());
        release_tx.send(()).expect("release");
        assert!(!done_rx.recv().expect("done"), "过期后增强必须失败关闭");
        waiter.join().expect("waiter");
        assert_eq!(registry.phase(key), Some(TransactionPhase::Cancelled));
        let audit = registry.audit();
        assert_eq!(audit.sealed_base, 0);
        assert_eq!(audit.sealed_enhanced, 0);
        assert_eq!(audit.duplicate_commit, 0);
        assert_eq!(audit.late_reorder, 0);
    }

    /// 旧守卫等待到替代发生之后才醒来,只能失败;新键仍能安全封口。
    #[test]
    fn a_waiting_old_guard_cannot_finish_after_replacement() {
        use std::sync::{Arc, mpsc};

        let registry = Arc::new(TransactionRegistry::new());
        let old = tx_key(1, 1, 1, 1, 1, 0x31);
        assert!(registry.begin(old).accepted());
        let guard = Arc::new(registry.pending_guard(old).expect("old guard"));
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = {
            let guard = Arc::clone(&guard);
            std::thread::spawn(move || {
                release_rx.recv().expect("release");
                let won = guard.finish_base();
                done_tx.send(won).expect("done");
            })
        };
        // 等待方还停在 finish 之前,新键先完成替代。
        let new = tx_key(2, 1, 2, 1, 1, 0x32);
        assert_eq!(registry.begin(new), BeginOutcome::ReplacedPending);
        assert!(!guard.is_pending());
        assert!(!registry.is_current(old));
        release_tx.send(()).expect("release");
        assert!(!done_rx.recv().expect("done"), "替代后旧守卫不得封基础页");
        waiter.join().expect("waiter");

        let new_guard = registry.pending_guard(new).expect("new guard");
        assert!(new_guard.finish_base());
        assert!(!new_guard.finish_enhanced());
        assert_eq!(registry.phase(new), Some(TransactionPhase::SealedBase));
        let audit = registry.audit();
        assert_eq!(audit.sealed_base, 1);
        assert_eq!(audit.sealed_enhanced, 0);
        assert_eq!(audit.duplicate_commit, 0);
        assert!(audit.rejected_stale >= 1, "{audit:?}");
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 双线程同时完成只能有一个赢家;固定种子 128 轮,双终态恒为 0。
    #[test]
    fn concurrent_guard_finishes_never_produce_two_terminal_states() {
        use std::sync::{Arc, Barrier};

        for round in 0..128u64 {
            let registry = TransactionRegistry::new();
            let key = tx_key(1, 1, round + 1, 1, 1, 0xC0DE ^ round);
            assert_eq!(registry.begin(key), BeginOutcome::Started);
            let guard = Arc::new(registry.pending_guard(key).expect("guard"));
            let barrier = Arc::new(Barrier::new(3));
            let mut handles = Vec::new();
            for enhanced in [false, true] {
                let guard = Arc::clone(&guard);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    if enhanced {
                        guard.finish_enhanced()
                    } else {
                        guard.finish_base()
                    }
                }));
            }
            barrier.wait();
            let wins: Vec<bool> = handles
                .into_iter()
                .map(|handle| handle.join().expect("finish thread"))
                .collect();
            assert_eq!(
                wins.iter().filter(|won| **won).count(),
                1,
                "round={round} wins={wins:?}"
            );
            let phase = registry.phase(key).expect("terminal phase");
            assert!(matches!(
                phase,
                TransactionPhase::SealedBase | TransactionPhase::SealedEnhanced
            ));
            let audit = registry.audit();
            assert_eq!(
                audit.sealed_base + audit.sealed_enhanced,
                1,
                "round={round}"
            );
            assert_eq!(audit.duplicate_commit, 0);
            assert!(audit.is_clean(), "round={round} audit={audit:?}");
            assert_eq!(registry.history(key.session).len(), 1);
        }
    }

    /// 会话遗忘留下墓碑:旧守卫与旧键都不能复活,新实例仍可安全封口。
    #[test]
    fn a_forgotten_session_cannot_be_resurrected_by_an_old_guard_or_begin() {
        let registry = TransactionRegistry::new();
        let old = tx_key(1, 1, 1, 1, 1, 0x71);
        assert!(registry.begin(old).accepted());
        let guard = registry.pending_guard(old).expect("guard");
        registry.forget_session(old.session);
        assert!(!guard.is_pending());
        assert!(!guard.finish_base());
        assert!(!guard.finish_enhanced());
        assert_eq!(registry.phase(old), Some(TransactionPhase::Cancelled));
        assert!(!registry.begin(old).accepted(), "旧键不得借墓碑复活");
        assert!(registry.begin_guard(old).is_none());

        let new = tx_key(2, 1, 2, 1, 1, 0x72);
        assert_eq!(registry.begin(new), BeginOutcome::Started);
        let guard = registry.pending_guard(new).expect("new guard");
        assert!(guard.finish_base());
        assert!(!guard.finish_enhanced());
        assert_eq!(registry.phase(new), Some(TransactionPhase::SealedBase));
        let audit = registry.audit();
        assert_eq!(audit.sealed_base, 1);
        assert_eq!(audit.sealed_enhanced, 0);
        assert_eq!(audit.duplicate_commit, 0);
        assert!(audit.is_clean(), "{audit:?}");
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

    /// 逐候选守恒:池内每条候选恰好一条账,入池 = 入选 + 显式拒因。
    #[test]
    fn every_pool_candidate_gets_exactly_one_explicit_ledger_entry() {
        let mut pool = CandidatePool::new(crate::PoolRevision(21));
        for index in 0..500usize {
            let mut candidate = Candidate::new(format!("守恒{index}"), Source::Dictionary);
            candidate.legacy_score = 500.0 - index as f64;
            candidate.coverage =
                InputCoverage::whole(candidate.text.len(), candidate.text.len(), 3);
            match index {
                96..=191 => mark_exact(&mut candidate),
                192..=287 => mark_composition(&mut candidate),
                288..=335 => mark_boundary(&mut candidate),
                336..=367 => mark_whole(&mut candidate),
                368..=415 => mark_correction(&mut candidate),
                _ => {}
            }
            pool.insert(candidate);
        }
        let budgets = [
            ScoreBudget::UNLIMITED,
            ScoreBudget {
                max_candidates: 64,
                ..ScoreBudget::UNLIMITED
            },
            ScoreBudget {
                max_candidates: 20,
                max_trie_nodes: 96,
                ..ScoreBudget::UNLIMITED
            },
            ScoreBudget {
                max_candidates: 7,
                max_trie_nodes: 12,
                ..ScoreBudget::UNLIMITED
            },
        ];
        for budget in budgets {
            let traced = admit_traced(&pool, &scores(&pool), &budget);
            let plan = traced.plan();
            let ledger = traced.ledger();
            assert_eq!(ledger.verify(plan), Ok(()), "账目必须与计划逐条对齐");
            assert_eq!(ledger.len(), pool.len(), "池内每条候选恰好一条记录");
            assert_eq!(ledger.pool_len(), pool.len());
            assert_eq!(ledger.admitted_count(), plan.len());
            assert_eq!(ledger.rejected_count(), plan.deferred());
            assert_eq!(
                ledger.admitted_count() + ledger.rejected_count(),
                pool.len(),
                "入池 = 入选 + 显式拒因"
            );
            let orders: Vec<PoolOrder> = ledger
                .records()
                .iter()
                .map(|record| record.identity.pool_order)
                .collect();
            let expected: Vec<PoolOrder> = (0..pool.len() as u32).map(PoolOrder).collect();
            assert_eq!(orders, expected, "账目按池序完整覆盖,不缺不重");
            let explained: usize = AdmissionRejectReason::ALL
                .iter()
                .map(|&reason| ledger.rejected_count_of(reason))
                .sum();
            assert_eq!(
                explained,
                ledger.rejected_count(),
                "每条拒绝都必须有唯一理由,零静默丢弃"
            );
            for record in ledger.records() {
                if record.is_admitted() {
                    let slot = record.slot.expect("入选必须有槽位");
                    assert_eq!(plan.bucket_of(record.identity.id), Some(record.bucket));
                    assert_eq!(
                        plan.entries().get(slot as usize).map(|entry| entry.id),
                        Some(record.identity.id)
                    );
                } else {
                    assert!(record.slot.is_none(), "被拒候选不能占槽位");
                    assert!(!plan.contains(record.identity.id));
                    assert!(record.reject_reason().is_some());
                    assert_eq!(record.trie_cost, 0, "被拒候选不占节点预算");
                }
            }
        }
    }

    /// 拒因来自真实原因:桶配额、候选上限与 Trie 预算各自可归因。
    #[test]
    fn rejection_reasons_are_attributed_to_their_real_cause() {
        let mut pool = CandidatePool::new(crate::PoolRevision(22));
        for index in 0..500usize {
            let mut candidate = Candidate::new(format!("配额{index}"), Source::Dictionary);
            candidate.legacy_score = 500.0 - index as f64;
            mark_exact(&mut candidate);
            pool.insert(candidate);
        }

        let traced = admit_traced(&pool, &scores(&pool), &unlimited());
        assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
        assert_eq!(
            traced.plan().count(Bucket::ExactReading),
            EXACT_READING_QUOTA
        );
        assert_eq!(
            traced.ledger().quota_used(Bucket::ExactReading),
            EXACT_READING_QUOTA
        );
        assert_eq!(traced.ledger().stop(), PlanStop::Completed);
        assert!(
            traced
                .ledger()
                .rejected_count_of(AdmissionRejectReason::BucketQuota)
                > 0,
            "配额用尽后的候选必须记 BucketQuota"
        );

        let budget = ScoreBudget {
            max_candidates: 9,
            ..ScoreBudget::UNLIMITED
        };
        let traced = admit_traced(&pool, &scores(&pool), &budget);
        assert_eq!(traced.plan().len(), 9);
        assert_eq!(traced.ledger().stop(), PlanStop::CandidateCap);
        assert!(traced.ledger().truncated());
        assert!(
            traced
                .ledger()
                .rejected_count_of(AdmissionRejectReason::CandidateCap)
                > 0
        );
        assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));

        let mut pool = CandidatePool::new(crate::PoolRevision(23));
        for (index, text) in ["abcdefgh", "abc", "abd", "ab"].into_iter().enumerate() {
            let mut candidate = Candidate::new(text, Source::Dictionary);
            candidate.legacy_score = 10.0 - index as f64;
            pool.insert(candidate);
        }
        let budget = ScoreBudget {
            max_trie_nodes: 4,
            ..ScoreBudget::UNLIMITED
        };
        let traced = admit_traced(&pool, &scores(&pool), &budget);
        assert_eq!(traced.plan().len(), 3);
        let rejected: Vec<&PlanRecord> = traced.ledger().rejected().collect();
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].identity.text, "abcdefgh");
        assert_eq!(
            rejected[0].reject_reason(),
            Some(AdmissionRejectReason::TrieBudget)
        );
        assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
    }

    /// 同文异消费不合并:文本相同、消费跨度不同的两条候选各自记账、各自准入。
    #[test]
    fn identical_text_with_different_consumption_stays_two_ledger_entries() {
        let mut pool = CandidatePool::new(crate::PoolRevision(24));
        let mut whole = Candidate::new("好", Source::Dictionary);
        whole.coverage = InputCoverage::whole(6, 6, 2);
        whole.reading.kind = ReadingKind::FullPinyin;
        whole.reading.exact = true;
        whole.legacy_score = 9.0;
        let whole_id = pool.insert(whole).id();

        let mut prefix = Candidate::new("好", Source::Dictionary);
        prefix.coverage = InputCoverage {
            kind: Coverage::Prefix,
            raw_end: 3,
            query_end: 3,
            consumed_units: 1,
            remaining_raw: 3,
        };
        prefix.reading.kind = ReadingKind::FullPinyin;
        prefix.reading.exact = true;
        prefix.legacy_score = 8.0;
        let prefix_id = pool.insert(prefix).id();

        let traced = admit_traced(&pool, &scores(&pool), &unlimited());
        assert_eq!(
            traced.plan().ids().collect::<Vec<_>>(),
            [whole_id, prefix_id],
            "同文异消费各自准入,不按文本合并"
        );
        let ledger = traced.ledger();
        assert_eq!(ledger.len(), 2, "文本相同也必须两条账");
        let whole_record = ledger.record(whole_id).expect("整串身份");
        let prefix_record = ledger.record(prefix_id).expect("前缀身份");
        assert_eq!(whole_record.identity.text, prefix_record.identity.text);
        assert_ne!(whole_record.identity, prefix_record.identity);
        assert_ne!(
            whole_record.identity.coverage,
            prefix_record.identity.coverage
        );
        assert_eq!(whole_record.identity.consumption_span(), (6, 6, 2, 0));
        assert_eq!(prefix_record.identity.consumption_span(), (3, 3, 1, 3));
        assert!(
            !whole_record
                .identity
                .same_occurrence(&prefix_record.identity)
        );
        assert_eq!(
            ledger
                .find("好", whole_record.identity.coverage)
                .map(PlanRecord::id),
            Some(whole_id)
        );
        assert_eq!(
            ledger
                .find("好", prefix_record.identity.coverage)
                .map(PlanRecord::id),
            Some(prefix_id)
        );
        assert_eq!(pool.id_of("好"), Some(whole_id), "文本级查找只有一个答案");
        assert_eq!(ledger.verify(traced.plan()), Ok(()));
    }

    /// 重放计划一致:同一帧跑两遍,计划与账目逐条相同,且与未追踪入口一致。
    #[test]
    fn replaying_the_same_frame_reproduces_plan_and_ledger() {
        let mut pool = CandidatePool::new(crate::PoolRevision(25));
        for index in 0..300usize {
            let mut candidate = Candidate::new(format!("重放{index}"), Source::Dictionary);
            candidate.legacy_score = 300.0 - index as f64;
            candidate.coverage =
                InputCoverage::whole(candidate.text.len(), candidate.text.len(), 2);
            match index % 11 {
                0 => mark_exact(&mut candidate),
                3 => mark_composition(&mut candidate),
                6 => mark_boundary(&mut candidate),
                9 => mark_whole(&mut candidate),
                _ => {}
            }
            pool.insert(candidate);
        }
        let budget = ScoreBudget {
            max_candidates: 40,
            max_trie_nodes: 160,
            ..ScoreBudget::UNLIMITED
        };
        let first = admit_traced(&pool, &scores(&pool), &budget);
        let second = admit_traced(&pool, &scores(&pool), &budget);
        assert_eq!(first.plan(), second.plan(), "同一帧的计划必须逐条一致");
        assert_eq!(first.ledger(), second.ledger(), "账目必须逐条一致");
        let untraced = admit_candidates(&pool, &scores(&pool), &budget);
        assert_eq!(first.plan(), &untraced, "追踪不改变计划");
        assert_eq!(first.ledger().verify(&untraced), Ok(()));
    }

    /// 关闭追踪零行为变化:未追踪入口与追踪入口的计划逐位相同。
    #[test]
    fn tracing_off_returns_exactly_the_same_plan() {
        let mut pool = CandidatePool::new(crate::PoolRevision(26));
        for index in 0..400usize {
            let mut candidate = Candidate::new(format!("帧{index}"), Source::Dictionary);
            candidate.legacy_score = 400.0 - index as f64;
            match index % 5 {
                0 => mark_exact(&mut candidate),
                1 => mark_composition(&mut candidate),
                2 => mark_boundary(&mut candidate),
                3 => mark_whole(&mut candidate),
                _ => mark_correction(&mut candidate),
            }
            pool.insert(candidate);
        }
        let cases = [
            (ScoreBudget::UNLIMITED, AdmissionConfig::default()),
            (
                ScoreBudget {
                    max_candidates: 32,
                    ..ScoreBudget::UNLIMITED
                },
                AdmissionConfig::default(),
            ),
            (
                ScoreBudget {
                    max_candidates: 20,
                    max_trie_nodes: 64,
                    ..ScoreBudget::UNLIMITED
                },
                AdmissionConfig {
                    leading_percent: 25,
                    ..AdmissionConfig::default()
                },
            ),
            (
                ScoreBudget {
                    max_candidates: 1,
                    max_trie_nodes: 0,
                    ..ScoreBudget::UNLIMITED
                },
                AdmissionConfig::default(),
            ),
            (
                ScoreBudget::UNLIMITED,
                AdmissionConfig {
                    leading_percent: 0,
                    ..AdmissionConfig::default()
                },
            ),
        ];
        for (budget, config) in cases {
            let untraced = admit_with(&pool, &scores(&pool), &budget, config);
            let traced = admit_with_traced(
                &pool,
                &scores(&pool),
                &budget,
                config,
                TraceOptions::default(),
            );
            assert_eq!(untraced, *traced.plan(), "追踪不能改变任何一条准入决定");
            assert_eq!(traced.ledger().config(), config.within_budget(&budget));
            assert_eq!(
                traced.ledger().leading_slots(),
                config.within_budget(&budget).leading_slots(pool.len())
            );
            assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
        }
    }

    /// 停止探测区分取消与超时,未尝试候选各自拿到显式理由。
    #[test]
    fn halt_probes_record_cancelled_and_timed_out_separately() {
        let pool = pool_with((0..200).map(|index| format!("停{index}")), |index| {
            200.0 - index as f64
        });
        {
            let mut checks = 0usize;
            let mut halt = || {
                checks += 1;
                if checks >= 2 {
                    AdmissionHalt::TimedOut
                } else {
                    AdmissionHalt::Continue
                }
            };
            let traced = admit_with_traced(
                &pool,
                &scores(&pool),
                &unlimited(),
                AdmissionConfig::default(),
                TraceOptions::default().with_halt(&mut halt),
            );
            assert!(traced.plan().is_cancelled());
            assert_eq!(traced.ledger().stop(), PlanStop::TimedOut);
            assert!(
                traced
                    .ledger()
                    .rejected_count_of(AdmissionRejectReason::TimedOut)
                    > 0
            );
            assert_eq!(
                traced
                    .ledger()
                    .rejected_count_of(AdmissionRejectReason::Cancelled),
                0
            );
            assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
            assert_eq!(
                traced.ledger().admitted_count() + traced.ledger().rejected_count(),
                pool.len(),
                "超时也不能丢候选"
            );
        }
        {
            let mut checks = 0usize;
            let mut halt = || {
                checks += 1;
                if checks >= 3 {
                    AdmissionHalt::Cancelled
                } else {
                    AdmissionHalt::Continue
                }
            };
            let traced = admit_with_traced(
                &pool,
                &scores(&pool),
                &unlimited(),
                AdmissionConfig::default(),
                TraceOptions::default().with_halt(&mut halt),
            );
            assert!(traced.plan().is_cancelled());
            assert_eq!(traced.ledger().stop(), PlanStop::Cancelled);
            assert!(
                traced
                    .ledger()
                    .rejected_count_of(AdmissionRejectReason::Cancelled)
                    > 0
            );
            assert_eq!(
                traced
                    .ledger()
                    .rejected_count_of(AdmissionRejectReason::TimedOut),
                0
            );
            assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
        }
    }

    /// 模型词表门把无法评分的候选记成 OOV,而不是静默丢进批次。
    #[test]
    fn the_model_vocabulary_gate_records_oov_instead_of_dropping_silently() {
        let mut pool = CandidatePool::new(crate::PoolRevision(27));
        let mut normal = Candidate::new("词", Source::Dictionary);
        normal.legacy_score = 2.0;
        let normal_id = pool.insert(normal).id();
        let mut empty = Candidate::new("", Source::Literal);
        empty.legacy_score = 1.0;
        let empty_id = pool.insert(empty).id();

        // 不传门:计划与未追踪路径一致,空文本仍按原策略准入。
        let plain = admit_traced(&pool, &scores(&pool), &unlimited());
        assert_eq!(
            plain.plan(),
            &admit_candidates(&pool, &scores(&pool), &unlimited())
        );
        assert!(plain.plan().contains(empty_id));

        // 传门:空文本被显式记 OOV,计划里不再出现,守恒不变。
        let unscorable = |candidate: &Candidate| candidate.text.is_empty();
        let traced = admit_with_traced(
            &pool,
            &scores(&pool),
            &unlimited(),
            AdmissionConfig::default(),
            TraceOptions::default().with_unscorable(&unscorable),
        );
        assert_eq!(traced.plan().ids().collect::<Vec<_>>(), [normal_id]);
        assert!(!traced.plan().contains(empty_id));
        let record = traced.ledger().record(empty_id).expect("空文本必须有账");
        assert_eq!(
            record.reject_reason(),
            Some(AdmissionRejectReason::OutOfVocabulary)
        );
        assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
        assert_eq!(
            traced.ledger().admitted_count() + traced.ledger().rejected_count(),
            2
        );
    }

    /// 账目词汇稳定且互不相同,停止原因可反推未尝试候选的拒因。
    #[test]
    fn admission_ledger_vocabulary_has_unique_stable_labels() {
        let mut labels: Vec<&'static str> = AdmissionRejectReason::ALL
            .iter()
            .map(|reason| reason.as_str())
            .collect();
        let total = labels.len();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), total, "拒因名字必须互不相同");
        assert!(
            AdmissionRejectReason::ALL
                .iter()
                .all(|reason| !reason.as_str().is_empty())
        );
        assert!(AdmissionRejectReason::CandidateCap.is_budget());
        assert!(AdmissionRejectReason::TimedOut.is_abort());
        assert!(!AdmissionRejectReason::OutOfVocabulary.is_budget());
        for stop in [
            PlanStop::Completed,
            PlanStop::CandidateCap,
            PlanStop::Cancelled,
            PlanStop::TimedOut,
        ] {
            assert!(!stop.as_str().is_empty());
            assert_eq!(
                stop.is_abort(),
                matches!(stop, PlanStop::Cancelled | PlanStop::TimedOut),
                "只有取消与超时算中止"
            );
            assert_eq!(
                stop.abort_reason(),
                stop.unreached_reason()
                    .is_abort()
                    .then(|| stop.unreached_reason())
            );
        }
        assert_eq!(
            PlanStop::Completed.unreached_reason(),
            AdmissionRejectReason::BucketQuota,
            "正常跑完时没被尝试的候选只卡在桶配额"
        );
    }

    // ---- PKG24B:简拼竞争加速 ----

    /// 把一条候选标成「中文竞争整串的简拼读法」。
    fn mark_abbreviation_whole(candidate: &mut Candidate) {
        candidate.coverage = InputCoverage::whole(
            candidate.text.len(),
            candidate.text.len(),
            candidate.text.chars().count(),
        );
        candidate.reading.kind = ReadingKind::Abbreviation;
        candidate.reading.exact = false;
    }

    /// 去掉加速摘要,只比较准入结果本身(PKG24B 之前的计划口径)。
    fn without_acceleration(mut plan: AdmissionPlan) -> AdmissionPlan {
        plan.acceleration = AccelerationReport::default();
        plan
    }

    fn pool_of(candidates: Vec<Candidate>, revision: u64) -> CandidatePool {
        let mut pool = CandidatePool::new(crate::PoolRevision(revision));
        for candidate in candidates {
            pool.insert(candidate);
        }
        pool
    }

    /// 参照实现用的填充器:语义与 Filler 相同,只用拥有的前缀串。
    #[derive(Default)]
    struct ReferenceFiller {
        entries: Vec<Admission>,
        admitted: HashSet<CandidateId>,
        prefixes: HashSet<String>,
        trie_nodes: usize,
        max_trie_nodes: usize,
        truncated: bool,
    }

    impl ReferenceFiller {
        fn try_admit(&mut self, candidate: &Candidate, bucket: Bucket) -> bool {
            if self.admitted.contains(&candidate.id) {
                return false;
            }
            let mut cost = 0usize;
            if !candidate.text.is_empty() {
                for (index, _) in candidate
                    .text
                    .char_indices()
                    .filter(|(index, _)| *index > 0)
                {
                    if !self.prefixes.contains(&candidate.text[..index]) {
                        cost += 1;
                    }
                }
                if !self.prefixes.contains(candidate.text.as_str()) {
                    cost += 1;
                }
            }
            if self.trie_nodes + cost > self.max_trie_nodes {
                self.truncated = true;
                return false;
            }
            if !candidate.text.is_empty() {
                for (index, _) in candidate
                    .text
                    .char_indices()
                    .filter(|(index, _)| *index > 0)
                {
                    self.prefixes.insert(candidate.text[..index].to_owned());
                }
                self.prefixes.insert(candidate.text.clone());
            }
            self.trie_nodes += cost;
            self.admitted.insert(candidate.id);
            self.entries.push(Admission {
                id: candidate.id,
                bucket,
            });
            true
        }
    }

    /// PKG24B 之前的第二段(领先段 + 保护桶轮转)的逐项复刻,用作对照臂。
    fn legacy_plan(
        pool: &CandidatePool,
        base_scores: &[(CandidateId, f64)],
        budget: &ScoreBudget,
        config: AdmissionConfig,
    ) -> AdmissionPlan {
        let config = config.within_budget(budget);
        let ranked = rank_by_base_score(pool, base_scores);
        let leading = config.leading_slots(pool.len());
        let mut filler = ReferenceFiller {
            max_trie_nodes: config.max_trie_nodes,
            ..ReferenceFiller::default()
        };
        let mut stop = PlanStop::Completed;

        for &(id, _) in ranked.iter().take(leading) {
            let Some(candidate) = pool.get(id) else {
                continue;
            };
            filler.try_admit(candidate, Bucket::BaseRank);
        }

        let mut lists: [Vec<(CandidateId, usize)>; Bucket::COUNT] =
            std::array::from_fn(|_| Vec::new());
        for (rank, &(id, _)) in ranked.iter().enumerate().skip(leading) {
            let Some(candidate) = pool.get(id) else {
                continue;
            };
            let bucket = protection_of(candidate).unwrap_or(Bucket::Other);
            lists[bucket.index()].push((id, rank));
        }
        let mut cursors = [0usize; Bucket::COUNT];
        let mut used = [0usize; Bucket::COUNT];
        'rotation: loop {
            let mut progressed = false;
            for (slot, bucket) in Bucket::ALL.into_iter().enumerate() {
                let quota = config.quotas.of(bucket);
                while used[slot] < quota {
                    let Some(&(id, _)) = lists[slot].get(cursors[slot]) else {
                        break;
                    };
                    cursors[slot] += 1;
                    if filler.entries.len() >= config.max_candidates {
                        filler.truncated = true;
                        stop = PlanStop::CandidateCap;
                        break 'rotation;
                    }
                    let Some(candidate) = pool.get(id) else {
                        continue;
                    };
                    if filler.try_admit(candidate, bucket) {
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

        AdmissionPlan {
            deferred: pool.len().saturating_sub(filler.entries.len()),
            entries: filler.entries,
            trie_nodes: filler.trie_nodes,
            truncated: filler.truncated,
            cancelled: stop.is_abort(),
            acceleration: AccelerationReport::default(),
        }
    }

    /// 一次简拼竞争帧的配方。
    ///
    /// 名次按覆盖层排序(整串先于前缀),所以整串的插入顺序就是窗口顺序:
    /// 混合读法整串在前、简拼整串紧随,精确整串与精确前缀各自带自己的保护证据。
    #[derive(Clone, Copy, Default)]
    struct FrameSpec {
        /// 简拼读法的中文竞争整串(Other 桶的 H 项)。
        abbreviation: usize,
        /// 混合读法整串:同桶但**不是** H,只用来看队首竞争。
        mixed: usize,
        /// 精确全拼整串(ExactReading 桶),用来否决触发。
        exact_whole: usize,
        /// 精确前缀(ExactReading 桶),占位竞争者。
        exact_prefixes: usize,
        /// 无证据前缀(Other 桶),占位竞争者。
        plain_prefixes: usize,
        /// 简拼整串是否标弱读(触发但不产生 H)。
        weaker: bool,
        /// 简拼整串的文本长度:长文本会撞窄 Trie。
        long: bool,
    }

    fn frame(spec: FrameSpec, revision: u64) -> CandidatePool {
        let mut candidates = Vec::new();
        let mut score = 1_000.0;
        let whole = |candidates: &mut Vec<Candidate>, text: String, score: f64| {
            let mut candidate = Candidate::new(text, Source::Dictionary);
            candidate.legacy_score = score;
            candidate.coverage =
                InputCoverage::whole(candidate.text.len(), candidate.text.len(), 2);
            candidates.push(candidate);
        };
        for index in 0..spec.mixed {
            whole(&mut candidates, format!("混合{index}"), score);
            let last = candidates.last_mut().expect("刚推入");
            last.reading.kind = ReadingKind::MixedPinyin;
            score -= 1.0;
        }
        let text_of = |index: usize| {
            if spec.long {
                // 每个长串的首字都不同:各自要付整条字符前缀,窄 Trie 装不下。
                let heads = ['甲', '乙', '丙', '丁', '戊', '己', '庚', '辛', '壬', '癸'];
                let head = heads[index % heads.len()];
                format!("{head}事故责任单位{index}")
            } else {
                format!("简拼{index}")
            }
        };
        for index in 0..spec.abbreviation {
            whole(&mut candidates, text_of(index), score);
            let last = candidates.last_mut().expect("刚推入");
            last.reading.kind = ReadingKind::Abbreviation;
            last.reading.exact = false;
            last.reading.weaker = spec.weaker;
            score -= 1.0;
        }
        for index in 0..spec.exact_whole {
            whole(&mut candidates, format!("精确{index}"), score);
            let last = candidates.last_mut().expect("刚推入");
            mark_exact(last);
            score -= 1.0;
        }
        let mut prefix_score = 500.0;
        for index in 0..spec.exact_prefixes {
            let mut candidate = Candidate::new(format!("精确前缀{index}"), Source::Dictionary);
            candidate.legacy_score = prefix_score;
            mark_exact(&mut candidate);
            candidates.push(candidate);
            prefix_score -= 1.0;
        }
        for index in 0..spec.plain_prefixes {
            let mut candidate = Candidate::new(format!("普通前缀{index}"), Source::Dictionary);
            candidate.legacy_score = prefix_score;
            candidates.push(candidate);
            prefix_score -= 1.0;
        }
        pool_of(candidates, revision)
    }

    /// 简拼整串在计划里的条数。
    fn abbreviation_admitted(pool: &CandidatePool, plan: &AdmissionPlan) -> usize {
        plan.ids()
            .filter(|id| {
                pool.get(*id)
                    .is_some_and(|candidate| candidate.reading.kind == ReadingKind::Abbreviation)
            })
            .count()
    }

    fn narrow_budget(cap: usize) -> ScoreBudget {
        ScoreBudget {
            max_candidates: cap,
            ..ScoreBudget::UNLIMITED
        }
    }

    /// 触发条件:池超限、窗口至少 4 条中文竞争整串、简拼至少 3/4、没有精确整串。
    #[test]
    fn abbreviation_acceleration_needs_a_required_whole_head_window() {
        let config = AdmissionConfig::default();
        let budget = narrow_budget(12);
        let report = |spec: FrameSpec| {
            let pool = frame(spec, 41);
            let plan = admit_with(&pool, &scores(&pool), &budget, config);
            (plan.acceleration(), plan.len(), pool.len())
        };

        let head = FrameSpec {
            abbreviation: 12,
            mixed: 4,
            ..FrameSpec::default()
        };
        let (triggered, len, pool_len) = report(head);
        assert!(triggered.triggered, "12/16 简拼整串:应当开加速分支");
        assert_eq!(triggered.sampled_heads, 16);
        assert_eq!(triggered.abbreviation_heads, 12);
        assert_eq!(triggered.h_pool, 12, "12 条简拼整段全部有 H 资格");
        assert_eq!(triggered.h_cap, 4, "floor(12 / 3)");
        assert_eq!(len, 12);
        assert!(pool_len > 12, "前提:池超过候选上限");

        let three = report(FrameSpec {
            abbreviation: 3,
            ..FrameSpec::default()
        });
        assert!(!three.0.triggered, "窗口 3 条少于下限 4 条");

        let half = report(FrameSpec {
            abbreviation: 3,
            mixed: 3,
            ..FrameSpec::default()
        });
        assert!(!half.0.triggered, "3/6 只有一半,低于 3/4");

        let two_thirds = report(FrameSpec {
            abbreviation: 4,
            mixed: 2,
            ..FrameSpec::default()
        });
        assert!(!two_thirds.0.triggered, "4/6 约 2/3,仍低于 3/4");

        let exact = report(FrameSpec {
            abbreviation: 6,
            mixed: 1,
            exact_whole: 1,
            ..FrameSpec::default()
        });
        assert!(!exact.0.triggered, "窗口里有精确中文整串时不加速");

        // 池没超限:没有取舍,一条也不动。
        let pool = frame(head, 42);
        let roomy = admit_with(&pool, &scores(&pool), &narrow_budget(64), config);
        assert!(!roomy.acceleration().triggered, "池装得下时不触发");
        assert_eq!(roomy.len(), pool.len());

        // 显式自定义的保守配置:配额或领先占比被改写就走旧路。
        for custom in [
            AdmissionConfig {
                leading_percent: 50,
                ..AdmissionConfig::default()
            },
            AdmissionConfig {
                quotas: BucketQuotas {
                    composition: 0,
                    ..BucketQuotas::default()
                },
                ..AdmissionConfig::default()
            },
        ] {
            let pool = frame(head, 43);
            let plan = admit_with(&pool, &scores(&pool), &budget, custom);
            assert!(!plan.acceleration().triggered, "自定义保守配置不触发");
            assert_eq!(
                plan,
                legacy_plan(&pool, &scores(&pool), &budget, custom),
                "显式自定义配置逐位走旧路"
            );
        }
    }

    /// 两三字独立简拼词:H 队首把旧轮转轮不到的简拼整词救回来。
    #[test]
    fn abbreviation_acceleration_lifts_two_and_three_char_words_out_of_other() {
        // 窗口 16 条:4 条混合整串排在 Other 队首,12 条两三字简拼整词紧跟其后。
        let pool = frame(
            FrameSpec {
                abbreviation: 12,
                mixed: 4,
                exact_prefixes: 20,
                plain_prefixes: 10,
                ..FrameSpec::default()
            },
            44,
        );
        let budget = narrow_budget(12);
        let config = AdmissionConfig::default();

        let legacy = legacy_plan(&pool, &scores(&pool), &budget, config);
        assert_eq!(legacy.len(), 12);

        let traced = admit_with_arm_traced(
            &pool,
            &scores(&pool),
            &budget,
            config,
            AdmissionArm::Off,
            TraceOptions::none(),
        );
        let plan = traced.plan();
        assert_eq!(traced.ledger().verify(plan), Ok(()), "账目逐候选守恒");
        assert_eq!(plan.len(), 12);
        let report = plan.acceleration();
        assert!(report.triggered);
        assert_eq!(report.h_pool, 12);
        assert_eq!(report.h_admitted, 3, "12 槽里每两次成功换一次 H");
        assert_eq!(
            abbreviation_admitted(&pool, &legacy),
            2,
            "旧路只轮到 Other 队首的两条简拼整词"
        );
        assert_eq!(
            abbreviation_admitted(&pool, plan),
            4,
            "加速后简拼整词翻倍:旧路 2 条 + H 多救 2 条"
        );
        assert!(abbreviation_admitted(&pool, plan) > abbreviation_admitted(&pool, &legacy));

        // 加速救回来的简拼整词都在 Other 桶:桶归属与配额语义不变。
        let hurried: Vec<CandidateId> = plan
            .ids()
            .filter(|id| {
                pool.get(*id)
                    .is_some_and(|candidate| candidate.reading.kind == ReadingKind::Abbreviation)
            })
            .collect();
        for id in &hurried {
            assert_eq!(plan.bucket_of(*id), Some(Bucket::Other));
            let record = traced.ledger().record(*id).expect("入选必须有账");
            assert!(record.is_admitted());
        }
        assert_ne!(
            without_acceleration(plan.clone()),
            legacy,
            "加速分支确实改变了准入顺序"
        );
        assert!(
            traced
                .ledger()
                .rejected_count_of(AdmissionRejectReason::CandidateCap)
                > 0,
            "候选上限是这批被拒的真实原因"
        );
    }

    /// 简拼组合留在自己的保护桶:组合桶的 H 只影响组合桶自己的名额。
    #[test]
    fn abbreviation_acceleration_keeps_compositions_in_their_own_bucket() {
        let mut candidates = Vec::new();
        let mut score = 1_000.0;
        for index in 0..4 {
            let mut candidate = Candidate::new(format!("混合{index}"), Source::Dictionary);
            candidate.legacy_score = score;
            candidate.coverage =
                InputCoverage::whole(candidate.text.len(), candidate.text.len(), 2);
            candidate.reading.kind = ReadingKind::MixedPinyin;
            candidates.push(candidate);
            score -= 1.0;
        }
        for text in [
            "事故责任",
            "责任单位",
            "事故处理",
            "处理单位",
            "单位责任",
            "责任事故",
            "故事单位",
            "位单任责",
            "任责事故",
            "故单责任",
            "单故事责",
            "责事故单",
        ]
        .iter()
        {
            let mut candidate = Candidate::new(*text, Source::Composition);
            candidate.legacy_score = score;
            mark_abbreviation_whole(&mut candidate);
            mark_composition(&mut candidate);
            assert_eq!(
                protection_of(&candidate),
                Some(Bucket::Composition),
                "组合整串的第一保护证据是组合"
            );
            candidates.push(candidate);
            score -= 1.0;
        }
        let mut prefix_score = 500.0;
        for index in 0..20 {
            let mut candidate = Candidate::new(format!("精确前缀{index}"), Source::Dictionary);
            candidate.legacy_score = prefix_score;
            mark_exact(&mut candidate);
            candidates.push(candidate);
            prefix_score -= 1.0;
        }
        let pool = pool_of(candidates, 45);
        let budget = narrow_budget(12);
        let config = AdmissionConfig::default();

        let legacy = legacy_plan(&pool, &scores(&pool), &budget, config);
        let traced = admit_traced(&pool, &scores(&pool), &budget);
        let plan = traced.plan();
        assert_eq!(traced.ledger().verify(plan), Ok(()));
        let report = plan.acceleration();
        assert!(report.triggered, "12 条简拼组合加 4 条混合整串就是竞争证据");
        assert_eq!(report.h_pool, 12, "H 队列按桶分队,组合只在自己桶里");
        assert_eq!(report.h_admitted, 3);
        assert!(
            plan.count(Bucket::Composition) > legacy.count(Bucket::Composition),
            "组合桶拿到更多名额"
        );
        for entry in plan.entries() {
            let candidate = pool.get(entry.id).expect("计划里的候选仍在池内");
            if candidate.reading.kind == ReadingKind::Abbreviation {
                assert_eq!(plan.bucket_of(entry.id), Some(Bucket::Composition));
            }
        }
        assert!(
            traced.ledger().quota_used(Bucket::Composition) <= COMPOSITION_QUOTA,
            "桶配额没有被加速绕过"
        );
    }

    /// 同形不同消费:两条候选各有自己的 H 游标,各自只尝试一次。
    #[test]
    fn identical_text_with_different_consumption_gets_one_acceleration_try_each() {
        let mut candidates = Vec::new();
        let mut score = 1_000.0;
        for index in 0..4 {
            let mut candidate = Candidate::new(format!("混合{index}"), Source::Dictionary);
            candidate.legacy_score = score;
            candidate.coverage =
                InputCoverage::whole(candidate.text.len(), candidate.text.len(), 2);
            candidate.reading.kind = ReadingKind::MixedPinyin;
            candidates.push(candidate);
            score -= 1.0;
        }
        for (offset, raw_end) in [(0usize, 9usize), (1, 12)] {
            let mut candidate = Candidate::new("对事故", Source::Dictionary);
            candidate.legacy_score = score - offset as f64;
            candidate.coverage = InputCoverage::whole(raw_end, raw_end, 3);
            candidate.reading.kind = ReadingKind::Abbreviation;
            candidates.push(candidate);
        }
        score -= 2.0;
        for index in 0..10 {
            let mut candidate = Candidate::new(format!("简拼{index}"), Source::Dictionary);
            candidate.legacy_score = score;
            mark_abbreviation_whole(&mut candidate);
            candidates.push(candidate);
            score -= 1.0;
        }
        let mut prefix_score = 500.0;
        for index in 0..20 {
            let mut candidate = Candidate::new(format!("精确前缀{index}"), Source::Dictionary);
            candidate.legacy_score = prefix_score;
            mark_exact(&mut candidate);
            candidates.push(candidate);
            prefix_score -= 1.0;
        }
        let pool = pool_of(candidates, 46);
        let twins = [CandidateId(4), CandidateId(5)];

        let budget = narrow_budget(12);
        let traced = admit_traced(&pool, &scores(&pool), &budget);
        let plan = traced.plan();
        assert_eq!(traced.ledger().verify(plan), Ok(()));
        assert_eq!(plan.acceleration().h_pool, 12, "同文异消费是两条 H 项");
        for id in &twins {
            let record = traced.ledger().record(*id).expect("每条候选一条账");
            assert!(record.is_admitted(), "两条同形候选都能入选");
            assert_eq!(
                plan.entries()
                    .iter()
                    .filter(|entry| entry.id == *id)
                    .count(),
                1,
                "同一 ID 只占一个槽位"
            );
        }
        let first = traced.ledger().record(twins[0]).unwrap();
        let second = traced.ledger().record(twins[1]).unwrap();
        assert_eq!(first.identity.text, second.identity.text);
        assert_ne!(
            first.identity.consumption_span(),
            second.identity.consumption_span(),
            "消费跨度不同,身份不同"
        );
        assert_eq!(
            traced
                .ledger()
                .rejected_count_of(AdmissionRejectReason::Duplicate),
            0,
            "每个候选只尝试一次,没有重复尝试"
        );
    }

    /// 窄 Trie:H 队首装不下只跳过自己,轮转继续回填,账目仍守恒。
    #[test]
    fn narrow_trie_skips_the_accelerated_head_and_keeps_backfilling() {
        let pool = frame(
            FrameSpec {
                abbreviation: 12,
                mixed: 4,
                exact_prefixes: 20,
                plain_prefixes: 10,
                long: true,
                ..FrameSpec::default()
            },
            47,
        );
        let budget = ScoreBudget {
            max_candidates: 12,
            max_trie_nodes: 8,
            ..ScoreBudget::UNLIMITED
        };
        let traced = admit_traced(&pool, &scores(&pool), &budget);
        let plan = traced.plan();
        assert_eq!(traced.ledger().verify(plan), Ok(()));
        let report = plan.acceleration();
        assert!(report.triggered);
        assert_eq!(report.h_pool, 12);
        assert_eq!(report.h_admitted, 0, "长简拼整串一条也装不进窄 Trie");
        assert!(plan.trie_nodes() <= 8, "Trie 预算没被突破");
        assert!(plan.truncated(), "装不下的候选标出截断");
        assert!(plan.len() >= 2, "H 失败后旧轮转至少保住领先段与第一条回填");
        let mut trie_rejections = 0usize;
        for entry in plan.entries() {
            assert_ne!(
                pool.get(entry.id).map(|candidate| candidate.reading.kind),
                Some(ReadingKind::Abbreviation),
                "长简拼整串一条也不该进来"
            );
        }
        for record in traced.ledger().records() {
            if record.reject_reason() == Some(AdmissionRejectReason::TrieBudget) {
                trie_rejections += 1;
            }
        }
        assert!(trie_rejections >= 12, "12 条简拼整串各自因窄 Trie 被拒");
    }

    /// 池空与「触发了但没有 H」两条边界:都不改变计划,也不留下半截状态。
    #[test]
    fn empty_pool_and_an_h_less_trigger_keep_the_plan_intact() {
        let empty = CandidatePool::new(crate::PoolRevision(48));
        let traced = admit_traced(&empty, &[], &narrow_budget(12));
        assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
        assert!(traced.plan().is_empty());
        assert_eq!(traced.plan().acceleration(), AccelerationReport::default());

        // 触发证据成立,但每条简拼整串都是弱读:没有 H,回填走普通轮转。
        let pool = frame(
            FrameSpec {
                abbreviation: 12,
                mixed: 4,
                exact_prefixes: 20,
                weaker: true,
                ..FrameSpec::default()
            },
            49,
        );
        let budget = narrow_budget(12);
        let config = AdmissionConfig::default();
        let plan = admit_with_arm(
            &pool,
            &scores(&pool),
            &budget,
            config,
            AdmissionArm::Off,
            || false,
        );
        let report = plan.acceleration();
        assert!(report.triggered, "触发只看读法类型,不看弱读");
        assert_eq!(report.h_pool, 0, "弱读不进 H 队列");
        assert_eq!(report.h_admitted, 0);
        assert_eq!(
            without_acceleration(plan.clone()),
            legacy_plan(&pool, &scores(&pool), &budget, config),
            "没有 H 时逐位回填旧轮转"
        );

        // 桶全空(池装得下,领先段收完全部):轮转一段都不跑。
        let roomy = admit_with(&pool, &scores(&pool), &narrow_budget(64), config);
        assert!(!roomy.acceleration().triggered);
        assert_eq!(roomy.len(), pool.len());
        assert_eq!(roomy.count(Bucket::BaseRank), pool.len());
    }

    /// 取消:加速段与旧轮转段都能在下一个检查点停下,账目仍逐候选守恒。
    #[test]
    fn cancellation_inside_the_accelerated_rotation_stays_balanced() {
        let pool = frame(
            FrameSpec {
                abbreviation: 12,
                mixed: 4,
                exact_prefixes: 20,
                plain_prefixes: 10,
                ..FrameSpec::default()
            },
            50,
        );
        let budget = narrow_budget(12);
        let config = AdmissionConfig::default();
        let complete = admit_with(&pool, &scores(&pool), &budget, config);
        let mut cancelled_any = false;
        let mut cancelled_with_head = false;
        for limit in 1..60usize {
            let mut probes = 0usize;
            let mut halt = || {
                probes += 1;
                if probes > limit {
                    AdmissionHalt::Cancelled
                } else {
                    AdmissionHalt::Continue
                }
            };
            let traced = admit_with_traced(
                &pool,
                &scores(&pool),
                &budget,
                config,
                TraceOptions::none().with_halt(&mut halt),
            );
            let plan = traced.plan();
            let ledger = traced.ledger();
            assert_eq!(ledger.verify(plan), Ok(()), "取消后账目仍守恒");
            assert_eq!(
                ledger.admitted_count() + ledger.rejected_count(),
                pool.len(),
                "入池 = 入选 + 显式拒因"
            );
            assert!(plan.acceleration().h_admitted <= plan.acceleration().h_cap);
            assert!(plan.len() <= config.max_candidates);
            if plan.is_cancelled() {
                cancelled_any = true;
                assert_eq!(ledger.stop(), PlanStop::Cancelled);
                assert!(
                    ledger.rejected_count_of(AdmissionRejectReason::Cancelled) > 0,
                    "未尝试的候选记取消,不是静默丢弃"
                );
                if plan.acceleration().h_admitted > 0 {
                    cancelled_with_head = true;
                }
            } else {
                assert_eq!(plan, &complete, "没有取消探针时计划不变");
            }
        }
        assert!(cancelled_any, "至少有一个检查点真的触发了取消");
        assert!(
            cancelled_with_head,
            "至少有一个检查点是在 H 加速成功之后才取消的"
        );
    }

    /// 非触发帧与旧路逐位一致:顺序、Trie 节点、截断与取消位全部相同。
    #[test]
    fn non_triggered_frames_are_bit_identical_to_the_legacy_plan() {
        let tight = [
            ScoreBudget::UNLIMITED,
            narrow_budget(32),
            narrow_budget(12),
            ScoreBudget {
                max_candidates: 20,
                max_trie_nodes: 8,
                ..ScoreBudget::UNLIMITED
            },
        ];
        let roomy = [ScoreBudget::UNLIMITED, narrow_budget(64)];
        let default = AdmissionConfig::default();
        let conservative = AdmissionConfig {
            leading_percent: 50,
            ..AdmissionConfig::default()
        };
        let cases: Vec<(CandidatePool, AdmissionConfig, Vec<ScoreBudget>)> = vec![
            // 池装得下:没有取舍,也没有触发。
            (
                frame(
                    FrameSpec {
                        abbreviation: 12,
                        mixed: 4,
                        ..FrameSpec::default()
                    },
                    51,
                ),
                default,
                roomy.to_vec(),
            ),
            // 窗口只有 3 条,不到下限。
            (
                frame(
                    FrameSpec {
                        abbreviation: 3,
                        plain_prefixes: 20,
                        ..FrameSpec::default()
                    },
                    52,
                ),
                default,
                tight.to_vec(),
            ),
            // 简拼只占一半。
            (
                frame(
                    FrameSpec {
                        abbreviation: 3,
                        mixed: 3,
                        plain_prefixes: 20,
                        ..FrameSpec::default()
                    },
                    53,
                ),
                default,
                tight.to_vec(),
            ),
            // 窗口里有精确中文整串。
            (
                frame(
                    FrameSpec {
                        abbreviation: 6,
                        mixed: 1,
                        exact_whole: 1,
                        exact_prefixes: 20,
                        ..FrameSpec::default()
                    },
                    54,
                ),
                default,
                tight.to_vec(),
            ),
            // 显式自定义保守配置:证据够也不开分支。
            (
                frame(
                    FrameSpec {
                        abbreviation: 12,
                        mixed: 4,
                        exact_prefixes: 20,
                        ..FrameSpec::default()
                    },
                    55,
                ),
                conservative,
                tight.to_vec(),
            ),
        ];
        for (pool, config, budgets) in cases {
            for budget in budgets {
                let plan = admit_with_arm(
                    &pool,
                    &scores(&pool),
                    &budget,
                    config,
                    AdmissionArm::Off,
                    || false,
                );
                let reference = legacy_plan(&pool, &scores(&pool), &budget, config);
                assert_eq!(plan, reference, "非触发帧必须与旧路逐位一致");
                assert_eq!(plan.acceleration(), AccelerationReport::default());
                assert_eq!(plan.trie_nodes(), reference.trie_nodes());
                assert_eq!(plan.truncated(), reference.truncated());
                assert_eq!(plan.deferred(), reference.deferred());
                let traced = admit_with_arm_traced(
                    &pool,
                    &scores(&pool),
                    &budget,
                    config,
                    AdmissionArm::Off,
                    TraceOptions::none(),
                );
                assert_eq!(traced.ledger().verify(traced.plan()), Ok(()));
                assert_eq!(traced.plan(), &plan, "追踪不改变计划");
                assert_eq!(traced.ledger().records().len(), pool.len(), "账目覆盖整池");
            }
        }
    }

    const W2_ARMS: [AdmissionArm; 3] = [
        AdmissionArm::LeadThird,
        AdmissionArm::LeadHalf,
        AdmissionArm::Round2Rank,
    ];

    fn w2_pool(strong: usize) -> CandidatePool {
        let mut candidates = Vec::new();
        for i in 0..60 + strong {
            let mut c = Candidate::new(format!("词{i}"), Source::Dictionary);
            c.legacy_score = -(i as f64);
            match i {
                0..40 => {}
                40..60 => mark_exact(&mut c),
                _ if i % 2 == 0 => mark_boundary(&mut c),
                _ => mark_whole(&mut c),
            }
            candidates.push(c);
        }
        pool_of(candidates, 71)
    }

    fn w2_run(pool: &CandidatePool, budget: &ScoreBudget, arm: AdmissionArm) -> TracedAdmission {
        let scores = scores(pool);
        let config = AdmissionConfig::default();
        let traced =
            admit_with_arm_traced(pool, &scores, budget, config, arm, TraceOptions::none());
        let plan = traced.plan();
        assert_eq!(
            plan,
            &admit_with_arm(pool, &scores, budget, config, arm, || false)
        );
        assert_eq!(traced.ledger().verify(plan), Ok(()));
        assert_eq!(plan.ids().collect::<HashSet<_>>().len(), plan.len());
        assert!(plan.len() <= budget.max_candidates && plan.trie_nodes() <= budget.max_trie_nodes);
        traced
    }

    #[test]
    fn w2_environment_routes_both_entry_points() {
        let expected = match std::env::var("LUEYING_W2_ADMIT_ARM").as_deref() {
            Ok("lead_third") => AdmissionArm::LeadThird,
            Ok("lead_half") => AdmissionArm::LeadHalf,
            Ok("round2_rank") | Err(std::env::VarError::NotPresent) => AdmissionArm::Round2Rank,
            _ => AdmissionArm::Off,
        };
        let pool = w2_pool(4);
        let budget = narrow_budget(20);
        let explicit = w2_run(&pool, &budget, expected);
        let scores = scores(&pool);
        assert_eq!(&admit_candidates(&pool, &scores, &budget), explicit.plan());
        assert_eq!(
            admit_traced(&pool, &scores, &budget).plan(),
            explicit.plan()
        );
    }

    #[test]
    fn round_two_protects_one_uncovered_boundary_family_at_every_cap() {
        let mut pool = CandidatePool::new(crate::PoolRevision(1));
        for i in 0..50 {
            let text = match i {
                41 => "她家电话是多少啊".to_owned(),
                42 => "他家电话是多少啊".to_owned(),
                _ => format!("组合{i}"),
            };
            let mut c = Candidate::new(text, Source::Dictionary);
            c.legacy_score = -(i as f64);
            c.coverage = InputCoverage::whole(24, 24, 8);
            if i >= 38 {
                mark_composition(&mut c);
                c.split.syllables = vec![(0, 3); 8];
                c.learning.key = Some("ta'jia'dian'hua'shi'duo'shao'a".into());
                if i < 40 {
                    mark_exact(&mut c);
                }
            }
            pool.insert(c);
        }
        for (cap, nodes) in [(12, 128), (20, 256), (32, 512)] {
            let budget = ScoreBudget {
                max_candidates: cap,
                max_trie_nodes: nodes,
                ..unlimited()
            };
            let run = |ids: [u32; 2]| {
                admit_with_boundary(
                    &pool,
                    &scores(&pool),
                    &budget,
                    AdmissionConfig::default(),
                    AdmissionArm::Round2Rank,
                    ids.map(|id| Some(CandidateId(id))),
                    || false,
                )
            };
            let plain = admit_with_arm(
                &pool,
                &scores(&pool),
                &budget,
                AdmissionConfig::default(),
                AdmissionArm::Round2Rank,
                || false,
            );
            let first = plain.count(Bucket::BaseRank) + 3;
            let plan = run([42, 39]);
            assert_eq!(&plan.entries()[..first], &plain.entries()[..first]);
            assert_eq!(plan.entries()[first].id, CandidateId(41));
            assert_eq!(plan.entries()[first + 1].id, plain.entries()[first].id);
            assert_eq!(run([40, 39]).entries()[first].id, CandidateId(39));
            assert_eq!(run([38, 40]), plain);
            assert_eq!(plan.len(), cap);
            assert!(plan.trie_nodes() <= nodes);
        }
    }

    #[test]
    fn w2_fixed_slots_and_locked_ids_at_each_budget() {
        let pool = w2_pool(4);
        for (cap, nodes, old) in [(12, 128, 1), (20, 256, 2), (32, 512, 3)] {
            let budget = ScoreBudget {
                max_candidates: cap,
                max_trie_nodes: nodes,
                ..unlimited()
            };
            let off = w2_run(&pool, &budget, AdmissionArm::Off);
            assert_eq!(
                off.plan(),
                &legacy_plan(&pool, &scores(&pool), &budget, AdmissionConfig::default())
            );
            assert_eq!(off.ledger().leading_slots(), old);
            let locked: Vec<_> = off.plan().ids().filter(|id| id.index() >= 60).collect();
            assert_eq!(locked.len(), 4);
            for (arm, leading) in W2_ARMS.into_iter().zip([cap / 3, cap / 2, old]) {
                let result = w2_run(&pool, &budget, arm);
                assert_eq!(result.ledger().leading_slots(), leading);
                let plan = result.plan();
                assert_eq!(plan.len(), cap);
                assert_eq!(plan.count(Bucket::BaseRank), leading);
                assert!(plan.ids().take(leading).map(|id| id.index()).eq(0..leading));
                assert!(locked.iter().all(|id| plan.ids().any(|got| got == *id)));
                if arm == AdmissionArm::Round2Rank {
                    let first = old + 4;
                    assert_eq!(&plan.entries()[..first], &off.plan().entries()[..first]);
                    assert_eq!(plan.entries()[first].id.index(), old + 1);
                    assert_eq!(off.plan().entries()[first].id.index(), 41);
                }
            }
        }
    }

    #[test]
    fn w2_roomy_custom_and_dense_protection() {
        for (pool, cap) in [(w2_pool(4), 64), (w2_pool(32), 12)] {
            let budget = narrow_budget(cap);
            let off = w2_run(&pool, &budget, AdmissionArm::Off);
            for arm in W2_ARMS {
                assert_eq!(w2_run(&pool, &budget, arm).plan(), off.plan());
            }
        }
        let config = AdmissionConfig {
            max_candidates: 20,
            leading_percent: 75,
            ..AdmissionConfig::default()
        };
        for arm in W2_ARMS {
            assert_eq!(arm.leading(config, config.leading_slots(64)), 15);
        }
    }

    #[test]
    fn w2_tight_trie_protects_even_a_promoted_confirmation() {
        let mut candidates = Vec::new();
        for i in 0..40 {
            let text = match i {
                0 => "甲".to_owned(),
                1 => "乙丙丁".to_owned(),
                2 => "戊".to_owned(),
                _ => format!("尾{i}"),
            };
            let mut c = Candidate::new(text, Source::Dictionary);
            c.legacy_score = -(i as f64);
            if i == 2 {
                mark_whole(&mut c);
            }
            candidates.push(c);
        }
        let pool = pool_of(candidates, 72);
        let budget = ScoreBudget {
            max_candidates: 12,
            max_trie_nodes: 4,
            ..unlimited()
        };
        let off = w2_run(&pool, &budget, AdmissionArm::Off);
        assert!(off.plan().ids().any(|id| id.index() == 2));
        for arm in W2_ARMS {
            assert_eq!(w2_run(&pool, &budget, arm).plan(), off.plan());
            let plain = w2_run(&w2_pool(0), &budget, arm);
            assert!(plain.plan().truncated());
        }
    }

    #[test]
    fn w2_rank_recompares_heads_after_vocabulary_rejection() {
        let pool = w2_pool(0);
        // Other 队首 2 被拒后,Exact 的 41 应先于 Other 的 3。
        let mut ranked_scores = scores(&pool);
        ranked_scores[40].1 = -1.5;
        ranked_scores[41].1 = -2.5;
        let reject = |c: &Candidate| c.id.index() == 2;
        let result = admit_with_arm_traced(
            &pool,
            &ranked_scores,
            &narrow_budget(12),
            AdmissionConfig::default(),
            AdmissionArm::Round2Rank,
            TraceOptions::none().with_unscorable(&reject),
        );
        assert_eq!(result.ledger().verify(result.plan()), Ok(()));
        assert_eq!(
            result
                .ledger()
                .rejected_count_of(AdmissionRejectReason::OutOfVocabulary),
            1
        );
        assert_eq!(result.plan().entries()[3].id.index(), 41);
    }

    #[test]
    fn w2_h_credit_and_cancellation() {
        let pool = frame(
            FrameSpec {
                abbreviation: 12,
                mixed: 4,
                exact_prefixes: 20,
                plain_prefixes: 10,
                ..FrameSpec::default()
            },
            73,
        );
        let budget = narrow_budget(12);
        for arm in [AdmissionArm::Off].into_iter().chain(W2_ARMS) {
            let result = w2_run(&pool, &budget, arm);
            let report = result.plan().acceleration();
            assert!(report.triggered && report.h_admitted > 0 && report.h_admitted <= 4);
            if arm == AdmissionArm::Off {
                assert_eq!(report.h_admitted, 3);
                assert_eq!(report.h_pool, 12);
            }
            let mut checks = 0;
            let mut halt = || {
                checks += 1;
                if checks > 8 {
                    AdmissionHalt::Cancelled
                } else {
                    AdmissionHalt::Continue
                }
            };
            let stopped = admit_with_arm_traced(
                &pool,
                &scores(&pool),
                &budget,
                AdmissionConfig::default(),
                arm,
                TraceOptions::none().with_halt(&mut halt),
            );
            assert!(stopped.plan().is_cancelled());
            assert_eq!(stopped.ledger().verify(stopped.plan()), Ok(()));
        }
    }
}
