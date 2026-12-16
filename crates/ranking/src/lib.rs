//! 跨语言候选证据与统一排序模型。
//!
//! 本 crate 只依赖标准库:输入法状态机、词典资产、Windows 宿主和神经模型都
//! 不在这里。依赖方向固定为 `lueying-core → lueying-ranking`,禁止反向依赖,
//! 排序策略因此可以脱离输入法单独测试。
//!
//! Phase 1 建立候选数据模型与诊断词汇:
//!
//! * [`candidate`][]:候选身份、候选池、输入覆盖、读法、语言学身份、模型资格。
//! * [`evidence`][]:词典证据、个人证据与 5B.1 神经评分协议(可缺失分项、
//!   帧身份与批次校验),各类事实分开保存,互不推导。
//! * [`policy`][]:发布位置、保护与学习行为。
//! * [`context`][]:双侧上下文的骨架;Phase 3 补编辑锚点与采集。
//! * [`trace`][]:候选生命周期阶段与丢失理由的统一词汇;`lueying-core` 的追踪器
//!   直接复用这里的枚举。
//!
//! Phase 2 加入唯一发布器 [`publish`] 与近似家族 [`family`],以及 11.3 的确定性
//! 输入意图 [`intent`]。快速排序由发布器承担;5B.3 的模型准入与动态预算见
//! [`admission`]。
//!
//! Phase 6 加入两级可训练排序:
//!
//! * [`features`]:固定顺序、版本化、带显式缺失掩码的 Fast/Fusion 特征;
//! * [`fast_rank`]:纯 Rust `f32` GBDT 运行时与第一级 [`FastRanker`];
//! * [`calibration`]:单调 Platt/温度/保序置信度校准;
//! * [`fusion`]:第二级 [`RankFusion`],只在模型与完整批次同时可用时应用。
//!
//! 没有训练模型时两级排序都确定性回退到基础分,默认无模型路径不变。
//!
//! Phase 8 加入双向/填空编辑的纯数据契约:[`EditIntent`] 说明插入、选区替换、
//! 局部补全与普通续写,双向判别分走独立校准器,绝不冒充 AR 对数概率。

pub mod admission;
pub mod calibration;
pub mod candidate;
pub mod context;
pub mod evidence;
pub mod family;
pub mod fast_rank;
pub mod features;
pub mod fusion;
pub mod intent;
pub mod policy;
pub mod publish;
pub mod trace;

pub use admission::{
    Admission, AdmissionConfig, AdmissionPlan, Bucket, BucketQuotas, CostBudgetConfig,
    LEADING_PERCENT, MAX_CANDIDATES, MAX_TRIE_NODES, admit_candidates, admit_with,
    budget_for_cost_remaining_us, budget_for_remaining_us,
};
pub use calibration::{CALIBRATION_FORMAT_VERSION, CalibrationError, CalibrationPoint, Calibrator};
pub use candidate::{
    Candidate, CandidateId, CandidatePool, CandidateRef, Coverage, Eligibility, InputCoverage,
    Language, LexicalEvidence, LexicalForm, PoolRevision, Reading, ReadingKind, Source, Split,
};
pub use context::{ContextMode, ContextSide, ContextSource, EditIntent, SurroundingContext};
pub use evidence::{
    CompletionStatus, DictionaryEvidence, FrameIdentity, LanguageEvidence, ModelCapabilities,
    ModelEvidence, PER_TOKEN_GAIN_CLAMP, PersonalEvidence, ScoreBatch, ScoreBatchError,
    ScoreBudget, ScoreCandidate, ScoreField, ScoreRequest,
};
pub use family::{near_text_signatures, same_family};
pub use fast_rank::{
    DecisionTree, FastRankRequest, FastRanker, HEADER_BYTES, MAX_DEPTH, MAX_NODES_PER_TREE,
    MAX_TREES, MODEL_FORMAT_VERSION, MODEL_FORMAT_VERSION_NEURAL_RESIDUAL,
    MODEL_FORMAT_VERSION_RESIDUAL, MODEL_MAGIC, NEURAL_RESIDUAL_ALPHA_MAX,
    NEURAL_RESIDUAL_CLAMP_MAX, NEURAL_RESIDUAL_LAMBDA_MAX, NODE_BYTES, NeuralResidualParams,
    NodeKind, RESIDUAL_SCORE_CLAMP, ScoreMode, TreeEnsemble, TreeEnsembleError, TreeNode, fnv1a_32,
    max_features_for_schema,
};
pub use features::{
    ContextReliability, FAST_FEATURE_COUNT, FEATURE_SCHEMA_VERSION, FUSION_FEATURE_COUNT,
    FastFeatureInput, Feature, FeatureGroup, FeatureVector, FusionEvidence, FusionFeatureInput,
    LongTermEvidence, MAX_FEATURES, MIN_SUPPORTED_FEATURE_SCHEMA_VERSION, SCHEMA_V2_MAX_FEATURES,
    ScopeCategory, extract_fast_features, extract_fusion_features, personal_local_gain,
    saturated_local_gain,
};
pub use fusion::{
    FusionDecision, FusionRanking, FusionRequest, LongTermMemoryRollout, RankFusion,
    candidate_probability, is_chinese_whole_competitive, rank_by_placement,
};
pub use intent::{InputIntent, IntentEvidence, continues_latin_clause, resolve as resolve_intent};
pub use policy::{LearnPolicy, Learning, PROMOTE_LEVEL, Placement, Protection};
pub use publish::{
    GoldPublishAudit, PlacementReason, Publication, PublishBucket, PublishCounterfactual,
    PublishPolicy, PublishRequest, RankedCandidate, audit_publish, publish,
};
pub use trace::{LossPoint, LossReason, ModelStatus, TraceStage};
