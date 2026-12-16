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
