//! 候选生命周期阶段、丢失理由与模型运行状态。
//!
//! 这些词汇原先定义在 `lueying-core::trace`(Phase 0)。候选身份迁到本 crate 的
//! [`crate::CandidateId`] 之后,阶段词汇也在这里统一维护:core 的追踪器直接
//! re-export 本模块,不再保留第二份枚举。

/// 候选在链路中的阶段,顺序与蓝图一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TraceStage {
    InputAnalysis,
    DictionaryLookup,
    NodePrune,
    BeamPrune,
    PathRecombine,
    PoolMerge,
    FastRank,
    ModelAdmission,
    ModelScore,
    Fusion,
    Publication,
    Commit,
}

impl TraceStage {
    /// 稳定名字,写进报告与测试断言。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InputAnalysis => "input_analysis",
            Self::DictionaryLookup => "dictionary_lookup",
            Self::NodePrune => "node_prune",
            Self::BeamPrune => "beam_prune",
            Self::PathRecombine => "path_recombine",
            Self::PoolMerge => "pool_merge",
            Self::FastRank => "fast_rank",
            Self::ModelAdmission => "model_admission",
            Self::ModelScore => "model_score",
            Self::Fusion => "fusion",
            Self::Publication => "publication",
            Self::Commit => "commit",
        }
    }
}

/// 候选第一次不再出现在后续阶段的理由。至少覆盖蓝图 18.1 的清单。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LossReason {
    NoDictionaryHit,
    TraversalBudget,
    NodeCap,
    BeamCap,
    MergedEquivalent,
    InvalidCoverage,
    ModelBudget,
    ModelUnknownToken,
    ModelUnavailable,
    ModelTimeout,
    ModelRejected,
    LowerUtility,
    CompositionBudget,
    FamilyBudget,
    EnglishPrefixBudget,
    UserRejected,
    SupersededRevision,
    MaskedWord,
    ModuleFiltered,
}

impl LossReason {
    /// 稳定名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoDictionaryHit => "no_dictionary_hit",
            Self::TraversalBudget => "traversal_budget",
            Self::NodeCap => "node_cap",
            Self::BeamCap => "beam_cap",
            Self::MergedEquivalent => "merged_equivalent",
            Self::InvalidCoverage => "invalid_coverage",
            Self::ModelBudget => "model_budget",
            Self::ModelUnknownToken => "model_unknown_token",
            Self::ModelUnavailable => "model_unavailable",
            Self::ModelTimeout => "model_timeout",
            Self::ModelRejected => "model_rejected",
            Self::LowerUtility => "lower_utility",
            Self::CompositionBudget => "composition_budget",
            Self::FamilyBudget => "family_budget",
            Self::EnglishPrefixBudget => "english_prefix_budget",
            Self::UserRejected => "user_rejected",
            Self::SupersededRevision => "superseded_revision",
            Self::MaskedWord => "masked_word",
            Self::ModuleFiltered => "module_filtered",
        }
    }
}

/// 一次丢失定位。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LossPoint {
    pub stage: TraceStage,
    pub reason: LossReason,
    pub detail: String,
}

/// 模型阶段是否实际执行。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModelStatus {
    #[default]
    NotRun,
    Declined,
    Applied,
    TimedOut,
    Unavailable,
}

/// 准入计划拒绝一条候选的显式理由。
///
/// 池内每个没拿到准入槽位的候选,在只读账目里都必须恰好有一条理由:
/// 「没进计划」本身不是理由,静默丢弃一律按违约处理。预算与配额类拒因
/// ([Self::is_budget])回答「名额不够」,中止类([Self::is_abort])回答
/// 「计划没跑完」,内容类回答「这条本来就不该送进模型」。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum AdmissionRejectReason {
    /// 候选上限已满:本帧最多只能准入这么多条。
    CandidateCap,
    /// 字符前缀 Trie 节点预算装不下这条候选。
    TrieBudget,
    /// 所属保护桶配额已用尽。
    BucketQuota,
    /// 协作取消(新键、焦点变化、重连等),计划在检查点停下。
    Cancelled,
    /// 剩余时间耗尽(超时),计划在检查点停下。
    TimedOut,
    /// 同一身份重复出现;正常路径不会触发,留作防御。
    Duplicate,
    /// 调用方的模型词表门判定这条候选无法评分(空文本、全部 OOV token)。
    OutOfVocabulary,
}

impl AdmissionRejectReason {
    /// 全部理由,顺序即声明顺序。
    pub const ALL: [Self; 7] = [
        Self::CandidateCap,
        Self::TrieBudget,
        Self::BucketQuota,
        Self::Cancelled,
        Self::TimedOut,
        Self::Duplicate,
        Self::OutOfVocabulary,
    ];

    /// 稳定名字,写进报告与测试断言。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CandidateCap => "candidate_cap",
            Self::TrieBudget => "trie_budget",
            Self::BucketQuota => "bucket_quota",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Duplicate => "duplicate",
            Self::OutOfVocabulary => "out_of_vocabulary",
        }
    }

    /// 是否是预算/配额类拒因(候选、节点、桶名额不够)。
    pub const fn is_budget(self) -> bool {
        matches!(
            self,
            Self::CandidateCap | Self::TrieBudget | Self::BucketQuota
        )
    }

    /// 是否是中止类拒因(取消/超时)。
    pub const fn is_abort(self) -> bool {
        matches!(self, Self::Cancelled | Self::TimedOut)
    }
}

/// 一次准入计划停止的原因。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum PlanStop {
    /// 正常跑完:所有装得下的候选都尝试过。
    #[default]
    Completed,
    /// 候选上限已满。
    CandidateCap,
    /// 协作取消。
    Cancelled,
    /// 剩余时间耗尽。
    TimedOut,
}

impl PlanStop {
    /// 稳定名字。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::CandidateCap => "candidate_cap",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    /// 提前中止的对应拒因;正常跑完返回 None。
    pub const fn abort_reason(self) -> Option<AdmissionRejectReason> {
        match self {
            Self::Completed | Self::CandidateCap => None,
            Self::Cancelled => Some(AdmissionRejectReason::Cancelled),
            Self::TimedOut => Some(AdmissionRejectReason::TimedOut),
        }
    }

    /// 停止后从未尝试过的候选拿到的默认拒因。
    ///
    /// 正常跑完时,没被尝试的候选只可能卡在所属桶配额上。
    pub const fn unreached_reason(self) -> AdmissionRejectReason {
        match self {
            Self::Completed => AdmissionRejectReason::BucketQuota,
            Self::CandidateCap => AdmissionRejectReason::CandidateCap,
            Self::Cancelled => AdmissionRejectReason::Cancelled,
            Self::TimedOut => AdmissionRejectReason::TimedOut,
        }
    }

    /// 是否提前中止(取消/超时);对应准入计划的 cancelled 标记。
    pub const fn is_abort(self) -> bool {
        matches!(self, Self::Cancelled | Self::TimedOut)
    }
}

/// 一条候选在准入计划里的处置。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum PlanOutcome {
    /// 拿到模型可见的准入槽位。
    Admitted,
    /// 显式拒绝,并带唯一理由。
    Rejected(AdmissionRejectReason),
}

impl PlanOutcome {
    /// 稳定名字。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Rejected(_) => "rejected",
        }
    }

    /// 拒因;入选时为 None。
    pub const fn reason(self) -> Option<AdmissionRejectReason> {
        match self {
            Self::Admitted => None,
            Self::Rejected(reason) => Some(reason),
        }
    }

    /// 是否入选。
    pub const fn is_admitted(self) -> bool {
        matches!(self, Self::Admitted)
    }
}
