//! 版本化排序特征:固定顺序、显式缺失、两级共用。
//!
//! 特征表是训练资产与推理运行时之间的唯一契约。索引一旦发布就不能移动或
//! 复用:新增含义只能追加,并提升 [`FEATURE_SCHEMA_VERSION`]。首版最多
//! [`MAX_FEATURES`] 个特征,其中 0..[`FAST_FEATURE_COUNT`] 属于 `FastRanker`,
//! 其余属于 `RankFusion`。
//!
//! 缺失值用 [`FeatureVector`] 里的有效位掩码表示,绝不写成 `0.0`:树节点遇到
//! 未置位的特征时走自己的 `default_left` 分支。真正的零(例如「没有整句确认」
//! 的计数)仍然是有效值,和「记忆不可用」不是同一件事。
//!
//! 个人证据严格遵守 [`PersonalEvidence`] 的互斥口径:
//!
//! * 结构化装配时只取四个已计分分量,不叠加 `legacy_gain`;
//! * 旧适配层没有分量时只取 `legacy_gain`,不伪造四个分量;
//! * 整句明确确认次数单独提取,不进入局部收益公式;
//! * `index_memory_gain`、`domain_gain` 与未计分原始分不进入个人总分,
//!   只在 Fusion 特征里作为独立证据出现。
//!
//! [`Feature::BaseScore`] 是旧的 `legacy_score`,已经包含了解码器当时的个人与
//! 语言分。语言分项与个人分量在这里只用于归因和消融:训练时必须在「基础总分」
//! 与「可分解分量」之间选一个口径,不能把两者当成无条件相加的证据。

use crate::candidate::{Candidate, Coverage, LexicalForm, ReadingKind};
use crate::context::SurroundingContext;
use crate::evidence::{LanguageEvidence, PersonalEvidence};
use crate::intent::InputIntent;
use crate::policy::{LearnPolicy, Placement};

/// 特征表版本。任何索引或语义变化都必须提升。
///
/// v3 只追加 `132..148` 的组内相对双向与上下文长度特征,`0..132` 与 v2
/// 逐位、逐语义完全一致;旧 Schema v2 模型继续可以读取这些索引。
pub const FEATURE_SCHEMA_VERSION: u32 = 3;

/// 运行时仍能解释的最旧特征表版本。
///
/// Schema v2 模型只有 `0..132`,新运行时提取的 v3 向量在 `0..132` 上语义不变,
/// 因此旧模型可以安全地在新向量上前缀打分。
pub const MIN_SUPPORTED_FEATURE_SCHEMA_VERSION: u32 = 2;

/// Schema v2 的特征上限;旧模型只能声明不超过这个数量的特征。
pub const SCHEMA_V2_MAX_FEATURES: usize = 132;

/// 特征总容量(Schema v3: 100 维 Fast + 48 维 Fusion)。
pub const MAX_FEATURES: usize = 148;

/// `FastRanker` 使用的特征数;索引 0..100。
pub const FAST_FEATURE_COUNT: usize = 100;

/// `RankFusion` 追加的特征数;索引 100..148。
pub const FUSION_FEATURE_COUNT: usize = 48;

/// 特征所属的排序阶段。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FeatureGroup {
    /// 第一级快速排序。
    Fast,
    /// 第二级融合排序。
    Fusion,
}

/// 作用域类别。记忆证据只有一个作用域归属,不做无条件跨域相加。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ScopeCategory {
    /// 全局个人记忆。
    Global,
    /// 分域记忆。
    Domain,
    /// 当前会话的短期记忆。
    Session,
    /// 没有记忆作用域。
    #[default]
    None,
}

impl ScopeCategory {
    /// 稳定的诊断标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Domain => "domain",
            Self::Session => "session",
            Self::None => "none",
        }
    }
}

/// 上下文可靠性的显式等级。
///
/// 不能把「右文未知」与「右文确认为空」混为一谈;`Private` 表示正文被隐私
/// 策略清空,此时任何上下文特征都不应被当作可靠证据。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ContextReliability {
    /// 两侧都没有可用读数。
    #[default]
    Unknown,
    /// 只有一侧有可用读数。
    Partial,
    /// 两侧都已有明确读数。
    Reliable,
    /// 私密输入,正文不可用。
    Private,
}

impl ContextReliability {
    /// 按当前上下文分类。调用方可以覆盖这个默认判断。
    pub fn classify(context: &SurroundingContext) -> Self {
        if context.private {
            return Self::Private;
        }
        match (context.left.is_known(), context.right.is_known()) {
            (true, true) => Self::Reliable,
            (true, false) | (false, true) => Self::Partial,
            (false, false) => Self::Unknown,
        }
    }

    /// 稳定的诊断标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Partial => "partial",
            Self::Reliable => "reliable",
            Self::Private => "private",
        }
    }
}

macro_rules! define_features {
    ($( $variant:ident = $index:literal, $name:literal, $group:ident; )*) => {
        /// 固定顺序的特征表。判别值就是索引。
        #[repr(u8)]
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
        pub enum Feature {
            $( $variant = $index, )*
        }

        impl Feature {
            /// 全部特征,顺序即固定索引。
            pub const ALL: [Self; MAX_FEATURES] = [ $( Self::$variant, )* ];

            /// 固定索引。
            pub const fn index(self) -> usize {
                self as usize
            }

            /// 稳定的特征名,写进模型元数据与诊断报告。
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )*
                }
            }

            /// 所属排序阶段。
            pub const fn group(self) -> FeatureGroup {
                match self {
                    $( Self::$variant => FeatureGroup::$group, )*
                }
            }

            /// 按索引取特征;越界返回 `None`。
            pub fn from_index(index: usize) -> Option<Self> {
                Self::ALL.get(index).copied()
            }
        }
    };
}

define_features! {
    // 覆盖与消费范围 0..8
    CoverageWhole = 0, "coverage_whole", Fast;
    CoveragePrefix = 1, "coverage_prefix", Fast;
    CoveragePrediction = 2, "coverage_prediction", Fast;
    CoverageCommand = 3, "coverage_command", Fast;
    CoverageConsumedUnits = 4, "coverage_consumed_units", Fast;
    CoverageRemainingRaw = 5, "coverage_remaining_raw", Fast;
    CoverageRawEnd = 6, "coverage_raw_end", Fast;
    CoverageQueryEnd = 7, "coverage_query_end", Fast;

    // 读法与纠错 8..23
    ReadingFullPinyin = 8, "reading_full_pinyin", Fast;
    ReadingAbbreviation = 9, "reading_abbreviation", Fast;
    ReadingMixedPinyin = 10, "reading_mixed_pinyin", Fast;
    ReadingFuzzy = 11, "reading_fuzzy", Fast;
    ReadingTypo = 12, "reading_typo", Fast;
    ReadingSyllableCompletion = 13, "reading_syllable_completion", Fast;
    ReadingEnglishExact = 14, "reading_english_exact", Fast;
    ReadingEnglishPrefix = 15, "reading_english_prefix", Fast;
    ReadingLiteral = 16, "reading_literal", Fast;
    ReadingNone = 17, "reading_none", Fast;
    ReadingExact = 18, "reading_exact", Fast;
    ReadingEdits = 19, "reading_edits", Fast;
    ReadingGroups = 20, "reading_groups", Fast;
    ReadingChannelCost = 21, "reading_channel_cost", Fast;
    ReadingWeaker = 22, "reading_weaker", Fast;

    // 词法身份 23..29
    LexicalDictionaryWhole = 23, "lexical_dictionary_whole", Fast;
    LexicalComposition = 24, "lexical_composition", Fast;
    LexicalLearnedPhrase = 25, "lexical_learned_phrase", Fast;
    LexicalNonLexical = 26, "lexical_non_lexical", Fast;
    LexicalComposedWords = 27, "lexical_composed_words", Fast;
    LexicalComposedSingles = 28, "lexical_composed_singles", Fast;

    // 词典证据 29..34
    DictionaryTrustedReading = 29, "dictionary_trusted_reading", Fast;
    DictionaryFreq = 30, "dictionary_freq", Fast;
    DictionarySentence = 31, "dictionary_sentence", Fast;
    DictionaryLexicalBacked = 32, "dictionary_lexical_backed", Fast;
    DictionaryAttestedContext = 33, "dictionary_attested_context", Fast;

    // 完整 LanguageEvidence 34..45
    LanguageCharScore = 34, "language_char_score", Fast;
    LanguageLexical = 35, "language_lexical", Fast;
    LanguageWordGain = 36, "language_word_gain", Fast;
    LanguageLeftGram = 37, "language_left_gram", Fast;
    LanguageWordPair = 38, "language_word_pair", Fast;
    LanguageVirtualDelta = 39, "language_virtual_delta", Fast;
    LanguageFullCover = 40, "language_full_cover", Fast;
    LanguageBoundary = 41, "language_boundary", Fast;
    LanguageRightWord = 42, "language_right_word", Fast;
    LanguageRightChar = 43, "language_right_char", Fast;
    LanguageEndOfClause = 44, "language_end_of_clause", Fast;

    // 个人证据 45..62
    PersonalWholeLevel = 45, "personal_whole_level", Fast;
    PersonalWholeUses = 46, "personal_whole_uses", Fast;
    PersonalWholeConfirmations = 47, "personal_whole_confirmations", Fast;
    PersonalHasWholeConfirmation = 48, "personal_has_whole_confirmation", Fast;
    PersonalComponentGain = 49, "personal_component_gain", Fast;
    PersonalTransitionGain = 50, "personal_transition_gain", Fast;
    PersonalRawMemoryGain = 51, "personal_raw_memory_gain", Fast;
    PersonalRecentPickGain = 52, "personal_recent_pick_gain", Fast;
    PersonalLegacyGain = 53, "personal_legacy_gain", Fast;
    PersonalLocalGainSaturated = 54, "personal_local_gain_saturated", Fast;
    PersonalStructuredAssembled = 55, "personal_structured_assembled", Fast;
    PersonalLegacySource = 56, "personal_legacy_source", Fast;
    PersonalRecentPick = 57, "personal_recent_pick", Fast;
    PersonalExplicitRejection = 58, "personal_explicit_rejection", Fast;
    PersonalPinned = 59, "personal_pinned", Fast;
    PersonalFuzzyRelief = 60, "personal_fuzzy_relief", Fast;
    PersonalHasGain = 61, "personal_has_gain", Fast;

    // 输入意图 62..66
    IntentChinese = 62, "intent_chinese", Fast;
    IntentEnglish = 63, "intent_english", Fast;
    IntentMixed = 64, "intent_mixed", Fast;
    IntentUnknown = 65, "intent_unknown", Fast;

    // 记忆作用域 66..70
    ScopeGlobal = 66, "scope_global", Fast;
    ScopeDomain = 67, "scope_domain", Fast;
    ScopeSession = 68, "scope_session", Fast;
    ScopeNone = 69, "scope_none", Fast;

    // 上下文可靠性 70..79
    ContextReliabilityUnknown = 70, "context_reliability_unknown", Fast;
    ContextReliabilityPartial = 71, "context_reliability_partial", Fast;
    ContextReliabilityReliable = 72, "context_reliability_reliable", Fast;
    ContextReliabilityPrivate = 73, "context_reliability_private", Fast;
    ContextLeftKnown = 74, "context_left_known", Fast;
    ContextLeftEmpty = 75, "context_left_empty", Fast;
    ContextRightKnown = 76, "context_right_known", Fast;
    ContextRightEmpty = 77, "context_right_empty", Fast;
    ContextPrivate = 78, "context_private", Fast;

    // 记忆与模型可用性 79..83
    MemoryAvailable = 79, "memory_available", Fast;
    MemoryMissing = 80, "memory_missing", Fast;
    ModelAvailable = 81, "model_available", Fast;
    ModelScored = 82, "model_scored", Fast;

    // 发布位置 83..88
    PlacementPinned = 83, "placement_pinned", Fast;
    PlacementQuick = 84, "placement_quick", Fast;
    PlacementCustom = 85, "placement_custom", Fast;
    PlacementAction = 86, "placement_action", Fast;
    PlacementCompetitive = 87, "placement_competitive", Fast;

    // 学习行为 88..95
    LearningLearned = 88, "learning_learned", Fast;
    LearningCorrection = 89, "learning_correction", Fast;
    LearningCompletion = 90, "learning_completion", Fast;
    LearningPolicyChinese = 91, "learning_policy_chinese", Fast;
    LearningPolicyEnglish = 92, "learning_policy_english", Fast;
    LearningPolicyMixed = 93, "learning_policy_mixed", Fast;
    LearningPolicyNone = 94, "learning_policy_none", Fast;

    // 模型资格 95..98
    EligibilityNeuralScore = 95, "eligibility_neural_score", Fast;
    EligibilityCanLead = 96, "eligibility_can_lead", Fast;
    EligibilityCanLearn = 97, "eligibility_can_learn", Fast;

    // 基础分与路径合并 98..100
    BaseScore = 98, "base_score", Fast;
    MergedPaths = 99, "merged_paths", Fast;

    // 融合级神经证据 100..114
    FusionNeuralProbability = 100, "fusion_neural_probability", Fusion;
    FusionNeuralLogit = 101, "fusion_neural_logit", Fusion;
    FusionNeuralScored = 102, "fusion_neural_scored", Fusion;
    FusionNeuralKnownRatio = 103, "fusion_neural_known_ratio", Fusion;
    FusionNeuralMarginToLeader = 104, "fusion_neural_margin_to_leader", Fusion;
    FusionRightContinuationGain = 105, "fusion_right_continuation_gain", Fusion;
    FusionNeuralMemoryGain = 106, "fusion_neural_memory_gain", Fusion;
    FusionCandidateFamilySize = 107, "fusion_candidate_family_size", Fusion;
    FusionCandidateFamilyRank = 108, "fusion_candidate_family_rank", Fusion;
    FusionCandidateFamilyPresent = 109, "fusion_candidate_family_present", Fusion;
    FusionCompetitionGap = 110, "fusion_competition_gap", Fusion;
    FusionCompetitionShare = 111, "fusion_competition_share", Fusion;
    FusionCalibratedConfidence = 112, "fusion_calibrated_confidence", Fusion;
    FusionCalibrationApplied = 113, "fusion_calibration_applied", Fusion;

    // 长期独立证据 114..121
    FusionLongTermWholeConfirmations = 114, "fusion_long_term_whole_confirmations", Fusion;
    FusionLongTermWholeConfirmed = 115, "fusion_long_term_whole_confirmed", Fusion;
    FusionMixedConfirmationGain = 116, "fusion_mixed_confirmation_gain", Fusion;
    FusionEnglishConfirmationGain = 117, "fusion_english_confirmation_gain", Fusion;
    FusionIndexMemoryGain = 118, "fusion_index_memory_gain", Fusion;
    FusionLongTermAvailable = 119, "fusion_long_term_available", Fusion;
    FusionLongTermMissing = 120, "fusion_long_term_missing", Fusion;

    // 显式缺失标记 121..128
    FusionModelMissing = 121, "fusion_model_missing", Fusion;
    FusionNeuralEvidenceMissing = 122, "fusion_neural_evidence_missing", Fusion;
    FusionCalibratedConfidenceMissing = 123, "fusion_calibrated_confidence_missing", Fusion;
    FusionFamilyMissing = 124, "fusion_family_missing", Fusion;
    FusionCompetitionMissing = 125, "fusion_competition_missing", Fusion;
    FusionRightContinuationMissing = 126, "fusion_right_continuation_missing", Fusion;
    FusionNeuralMemoryMissing = 127, "fusion_neural_memory_missing", Fusion;

    // 独立双向判别证据 128..132(仅经双向专用校准器,绝不混入 AR 通道)
    FusionBidirectionalLogit = 128, "fusion_bidirectional_logit", Fusion;
    FusionBidirectionalProbability = 129, "fusion_bidirectional_probability", Fusion;
    FusionBidirectionalMarginToLeader = 130, "fusion_bidirectional_margin_to_leader", Fusion;
    FusionBidirectionalGain = 131, "fusion_bidirectional_gain", Fusion;

    // Schema v3:零成本组内相对双向证据与上下文长度 132..148
    FusionBidirectionalScored = 132, "fusion_bidirectional_scored", Fusion;
    FusionAnyNeuralScored = 133, "fusion_any_neural_scored", Fusion;
    FusionBidirectionalKnownRatio = 134, "fusion_bidirectional_known_ratio", Fusion;
    FusionBidirectionalDeltaMax = 135, "fusion_bidirectional_delta_max", Fusion;
    FusionBidirectionalDeltaBaseLeader = 136, "fusion_bidirectional_delta_base_leader", Fusion;
    FusionBidirectionalRank = 137, "fusion_bidirectional_rank", Fusion;
    FusionBidirectionalTop12Gap = 138, "fusion_bidirectional_top12_gap", Fusion;
    FusionBidirectionalLogShare = 139, "fusion_bidirectional_log_share", Fusion;
    FusionBidirectionalZScore = 140, "fusion_bidirectional_zscore", Fusion;
    FusionBidirectionalCoverage = 141, "fusion_bidirectional_coverage", Fusion;
    FusionWholeBidirectionalDeltaMax = 142, "fusion_whole_bidirectional_delta_max", Fusion;
    FusionWholeBidirectionalRank = 143, "fusion_whole_bidirectional_rank", Fusion;
    FusionWholeCompetitionGap = 144, "fusion_whole_competition_gap", Fusion;
    FusionContextLeftLen = 145, "fusion_context_left_len", Fusion;
    FusionContextRightLen = 146, "fusion_context_right_len", Fusion;
    FusionCandidateCharLen = 147, "fusion_candidate_char_len", Fusion;
}

const PRESENT_WORDS: usize = MAX_FEATURES.div_ceil(64);

/// 一个候选的定长特征向量。
///
/// `present` 是有效位掩码。未置位的特征没有值,读取时返回 `None`,树推理走
/// `default_left`;置位的零值是真零,不会被当作缺失。
#[derive(Clone, PartialEq)]
pub struct FeatureVector {
    schema_version: u32,
    present: [u64; PRESENT_WORDS],
    values: [f32; MAX_FEATURES],
}

impl FeatureVector {
    /// 当前 schema 版本的空向量。
    pub fn new() -> Self {
        Self::with_schema_version(FEATURE_SCHEMA_VERSION)
    }

    /// 指定 schema 版本的空向量;用于拒绝旧模型的错位特征。
    pub fn with_schema_version(schema_version: u32) -> Self {
        Self {
            schema_version,
            present: [0; PRESENT_WORDS],
            values: [f32::NAN; MAX_FEATURES],
        }
    }

    /// 这份特征按哪一版特征表提取。
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// 有效特征数。
    pub fn present_count(&self) -> usize {
        self.present
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// 写入一个有限值;`None` 或非有限值会清除该特征并返回 `false`。
    pub fn set(&mut self, feature: Feature, value: Option<f32>) -> bool {
        let index = feature.index();
        let word = index / 64;
        let bit = 1u64 << (index % 64);
        match value {
            Some(value) if value.is_finite() => {
                self.values[index] = value;
                self.present[word] |= bit;
                true
            }
            _ => {
                self.values[index] = f32::NAN;
                self.present[word] &= !bit;
                false
            }
        }
    }

    /// 写入 `f64`;只接受有限且能无损地留在 `f32` 范围内的值。
    pub fn set_f64(&mut self, feature: Feature, value: f64) -> bool {
        if !value.is_finite() {
            return self.set(feature, None);
        }
        let value = value as f32;
        self.set(feature, value.is_finite().then_some(value))
    }

    /// 写入布尔特征。
    pub fn set_bool(&mut self, feature: Feature, value: bool) {
        let _ = self.set(feature, Some(if value { 1.0 } else { 0.0 }));
    }

    /// 写入计数特征 `ln(1 + count)`,保留长尾并避免大数溢出。
    pub fn set_log1p_count(&mut self, feature: Feature, count: u64) {
        let _ = self.set_f64(feature, (count as f64).ln_1p());
    }

    /// 读取特征;缺失时返回 `None`,绝不返回伪造的 `0.0`。
    pub fn get(&self, feature: Feature) -> Option<f32> {
        self.get_index(feature.index())
    }

    /// 按列下标读取,不做枚举映射。
    ///
    /// 树推理按模型预计算的活跃列直接取位,避免每次节点访问都走一遍
    /// `Feature::from_index`;越界与缺失一样返回 `None`。
    pub fn get_index(&self, index: usize) -> Option<f32> {
        if index >= MAX_FEATURES {
            return None;
        }
        if self.present[index / 64] & (1u64 << (index % 64)) != 0 {
            Some(self.values[index])
        } else {
            None
        }
    }

    /// 清空有效位,保留 `values` 缓冲以便复用。
    ///
    /// 未置位的列在读取时一律返回 `None`,因此旧值不会被看到。
    pub fn reset(&mut self) {
        self.present = [0; PRESENT_WORDS];
    }

    /// 按索引读取;越界或缺失返回 `None`。
    pub fn get_by_index(&self, index: usize) -> Option<f32> {
        Feature::from_index(index).and_then(|feature| self.get(feature))
    }

    /// 特征是否有效。
    pub fn is_present(&self, feature: Feature) -> bool {
        let index = feature.index();
        self.present[index / 64] & (1u64 << (index % 64)) != 0
    }

    /// 缺失特征按 `NaN` 暴露给只接受裸 `f32` 的调用方;树推理仍应使用
    /// [`Self::get`] 并读取节点的 `default_left`。
    pub fn value_or_nan(&self, feature: Feature) -> f32 {
        self.get(feature).unwrap_or(f32::NAN)
    }

    /// 遍历所有有效特征,顺序固定。
    pub fn iter_present(&self) -> impl Iterator<Item = (Feature, f32)> + '_ {
        Feature::ALL
            .into_iter()
            .filter_map(|feature| self.get(feature).map(|value| (feature, value)))
    }
}

impl Default for FeatureVector {
    fn default() -> Self {
        Self::new()
    }
}

/// 树模型实际引用的特征列集合。
///
/// 模型加载/装配时预计算一次,运行时只提取这些列。未点名的列保持缺失
/// (树走节点自带的 `default_left`),因此跳过它们逐位不改变任何分数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeatureMask {
    bits: [u64; PRESENT_WORDS],
}

impl FeatureMask {
    /// 空集合。
    pub const fn new() -> Self {
        Self {
            bits: [0; PRESENT_WORDS],
        }
    }

    /// 标记一列。
    pub fn insert(&mut self, feature: Feature) {
        self.insert_index(feature.index());
    }

    /// 按列下标标记。越界索引被忽略。
    pub fn insert_index(&mut self, index: usize) {
        if index < MAX_FEATURES {
            self.bits[index / 64] |= 1u64 << (index % 64);
        }
    }

    /// 是否包含某一列。
    pub fn contains(&self, feature: Feature) -> bool {
        self.contains_index(feature.index())
    }

    /// 按下标判断。越界一律 `false`。
    pub fn contains_index(&self, index: usize) -> bool {
        index < MAX_FEATURES && self.bits[index / 64] & (1u64 << (index % 64)) != 0
    }

    /// 没有任何列。
    pub fn is_empty(&self) -> bool {
        self.bits.iter().all(|word| *word == 0)
    }

    /// 已有列数。
    pub fn len(&self) -> usize {
        self.bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// 按索引升序遍历已有列。
    pub fn iter(&self) -> impl Iterator<Item = Feature> + '_ {
        Feature::ALL
            .into_iter()
            .filter(|feature| self.contains(*feature))
    }
}

/// 特征写入端口。
///
/// 完整提取用 [`FeatureVector`] 本身;树只引用部分列时用 [`MaskedSink`],
/// 未点名的列连值都不算(`set_log1p_count` 不取对数)。
trait FeatureSink {
    fn set(&mut self, feature: Feature, value: Option<f32>) -> bool;
    fn set_f64(&mut self, feature: Feature, value: f64) -> bool;
    fn set_bool(&mut self, feature: Feature, value: bool);
    fn set_log1p_count(&mut self, feature: Feature, count: u64);
    /// 本端是否要写这一列;调用方可据此跳过昂贵的值计算。
    fn wants(&self, feature: Feature) -> bool;
}

impl FeatureSink for FeatureVector {
    #[inline]
    fn set(&mut self, feature: Feature, value: Option<f32>) -> bool {
        FeatureVector::set(self, feature, value)
    }

    #[inline]
    fn set_f64(&mut self, feature: Feature, value: f64) -> bool {
        FeatureVector::set_f64(self, feature, value)
    }

    #[inline]
    fn set_bool(&mut self, feature: Feature, value: bool) {
        FeatureVector::set_bool(self, feature, value);
    }

    #[inline]
    fn set_log1p_count(&mut self, feature: Feature, count: u64) {
        FeatureVector::set_log1p_count(self, feature, count);
    }

    #[inline]
    fn wants(&self, _feature: Feature) -> bool {
        true
    }
}

/// 只写活跃列的端口。
struct MaskedSink<'a> {
    vector: &'a mut FeatureVector,
    mask: FeatureMask,
}

impl FeatureSink for MaskedSink<'_> {
    #[inline]
    fn set(&mut self, feature: Feature, value: Option<f32>) -> bool {
        if !self.mask.contains(feature) {
            return false;
        }
        self.vector.set(feature, value)
    }

    #[inline]
    fn set_f64(&mut self, feature: Feature, value: f64) -> bool {
        if !self.mask.contains(feature) {
            return false;
        }
        self.vector.set_f64(feature, value)
    }

    #[inline]
    fn set_bool(&mut self, feature: Feature, value: bool) {
        if self.mask.contains(feature) {
            self.vector.set_bool(feature, value);
        }
    }

    #[inline]
    fn set_log1p_count(&mut self, feature: Feature, count: u64) {
        if self.mask.contains(feature) {
            self.vector.set_log1p_count(feature, count);
        }
    }

    #[inline]
    fn wants(&self, feature: Feature) -> bool {
        self.mask.contains(feature)
    }
}

/// 消融时写进某一列的方式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum AblationWrite {
    /// 真实缺失:`f32::NAN` 且清除有效位,树走节点的 `default_left`。
    Missing,
    /// 写成有效 `0.0`(布尔标记的「否」)。
    Zero,
    /// 写成有效 `1.0`(缺失标记的「是」)。
    One,
}

impl AblationWrite {
    /// 稳定的诊断标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Zero => "zero",
            Self::One => "one",
        }
    }
}

/// 基准诊断专用的特征消融规则。
///
/// 只有在「特征已经完整提取」之后才应用,因此它屏蔽的是**列语义**,不是
/// 采集链路:同一帧、同一准入名单、同一份神经评分批次都不受影响,只有被点名
/// 的列按 [`AblationWrite`] 改写。生产路径默认空规则([`Self::is_empty`]),
/// 不点名的列逐位不变。
///
/// 三类写入是互斥的:同一索引最后一次写入生效。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeatureAblation {
    missing: [u64; PRESENT_WORDS],
    zero: [u64; PRESENT_WORDS],
    one: [u64; PRESENT_WORDS],
}

impl FeatureAblation {
    /// 空规则:什么都不改。
    pub const fn new() -> Self {
        Self {
            missing: [0; PRESENT_WORDS],
            zero: [0; PRESENT_WORDS],
            one: [0; PRESENT_WORDS],
        }
    }

    /// 没有任何列被点名。
    pub fn is_empty(&self) -> bool {
        self.missing.iter().all(|word| *word == 0)
            && self.zero.iter().all(|word| *word == 0)
            && self.one.iter().all(|word| *word == 0)
    }

    /// 追加一条规则;越界索引在 `debug` 下 panic,在 `release` 下被忽略。
    pub fn with(mut self, index: usize, write: AblationWrite) -> Self {
        self.set(index, write);
        self
    }

    /// 就地追加一条规则。
    pub fn set(&mut self, index: usize, write: AblationWrite) {
        assert!(index < MAX_FEATURES, "消融索引越界: {index}");
        let word = index / 64;
        let bit = 1u64 << (index % 64);
        self.missing[word] &= !bit;
        self.zero[word] &= !bit;
        self.one[word] &= !bit;
        let mask = match write {
            AblationWrite::Missing => &mut self.missing,
            AblationWrite::Zero => &mut self.zero,
            AblationWrite::One => &mut self.one,
        };
        mask[word] |= bit;
    }

    /// 某一列的写法;未点名时为 `None`。
    pub fn write_of(&self, index: usize) -> Option<AblationWrite> {
        if index >= MAX_FEATURES {
            return None;
        }
        let word = index / 64;
        let bit = 1u64 << (index % 64);
        if self.missing[word] & bit != 0 {
            Some(AblationWrite::Missing)
        } else if self.zero[word] & bit != 0 {
            Some(AblationWrite::Zero)
        } else if self.one[word] & bit != 0 {
            Some(AblationWrite::One)
        } else {
            None
        }
    }

    /// 被点名的列,按索引升序;报告直接消费这个顺序。
    pub fn entries(&self) -> Vec<(usize, AblationWrite)> {
        (0..MAX_FEATURES)
            .filter_map(|index| self.write_of(index).map(|write| (index, write)))
            .collect()
    }

    /// 按规则改写一份已提取的特征向量,返回实际改写的列数。
    pub fn apply(&self, features: &mut FeatureVector) -> usize {
        let mut applied = 0;
        for (index, write) in self.entries() {
            let Some(feature) = Feature::from_index(index) else {
                continue;
            };
            let value = match write {
                AblationWrite::Missing => None,
                AblationWrite::Zero => Some(0.0),
                AblationWrite::One => Some(1.0),
            };
            let _ = features.set(feature, value);
            applied += 1;
        }
        applied
    }
}

impl std::fmt::Debug for FeatureVector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FeatureVector")
            .field("schema_version", &self.schema_version)
            .field("present_count", &self.present_count())
            .finish()
    }
}

/// 第一级快速排序的原始输入。
#[derive(Clone, Copy)]
pub struct FastFeatureInput<'a> {
    /// 当前候选。
    pub candidate: &'a Candidate,
    /// 光标两侧上下文。
    pub context: &'a SurroundingContext,
    /// 输入语言意图。
    pub intent: InputIntent,
    /// 记忆作用域类别。
    pub scope: ScopeCategory,
    /// 上下文可靠性;构造时可从上下文自动分类。
    pub context_reliability: ContextReliability,
    /// 长期记忆索引是否可用。
    pub memory_available: bool,
    /// 神经模型是否可用。
    pub model_available: bool,
    /// 本帧是否真的产出了模型分。
    pub model_scored: bool,
}

impl<'a> FastFeatureInput<'a> {
    /// 最小输入:意图未知、无记忆作用域、模型与记忆都不可用。
    pub fn new(candidate: &'a Candidate, context: &'a SurroundingContext) -> Self {
        Self {
            candidate,
            context,
            intent: InputIntent::Unknown,
            scope: ScopeCategory::None,
            context_reliability: ContextReliability::classify(context),
            memory_available: false,
            model_available: false,
            model_scored: false,
        }
    }

    /// 指定输入意图。
    pub fn with_intent(mut self, intent: InputIntent) -> Self {
        self.intent = intent;
        self
    }

    /// 指定记忆作用域。
    pub fn with_scope(mut self, scope: ScopeCategory) -> Self {
        self.scope = scope;
        self
    }

    /// 覆盖上下文可靠性判断。
    pub fn with_context_reliability(mut self, reliability: ContextReliability) -> Self {
        self.context_reliability = reliability;
        self
    }

    /// 指定记忆与模型可用性。
    pub fn with_availability(mut self, memory_available: bool, model_available: bool) -> Self {
        self.memory_available = memory_available;
        self.model_available = model_available;
        self
    }

    /// 指定本帧是否产出了模型分。
    pub fn with_model_scored(mut self, model_scored: bool) -> Self {
        self.model_scored = model_scored;
        self
    }
}

/// 融合级神经证据。每个可缺失分项都是 `Option`,缺失与零分严格分开。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FusionEvidence {
    /// 神经评分是否可用。
    pub neural_available: bool,
    /// 候选概率,必须落在 `[0, 1]`。
    pub neural_probability: Option<f32>,
    /// 模型认识的 token 比例,必须落在 `[0, 1]`。
    pub neural_known_ratio: Option<f32>,
    /// 候选概率与首名概率之差(通常 `<= 0`)。
    pub neural_margin_to_leader: Option<f32>,
    /// 右文续接增益(每 token,已由模型层钳位)。
    pub right_continuation_gain: Option<f64>,
    /// 会话神经记忆增益。
    pub neural_memory_gain: Option<f64>,
    /// 同族候选数(包含自己)。
    pub family_size: Option<u32>,
    /// 同族内按基础分的名次(从 1 开始)。
    pub family_rank: Option<u16>,
    /// 与首名基础分的差距(非负)。
    pub competition_gap: Option<f64>,
    /// 神经概率相对首名的比例,落在 `[0, 1]`。
    pub competition_share: Option<f32>,
    /// 已校准置信度,必须落在 `[0, 1]`。
    pub calibrated_confidence: Option<f32>,
    /// 是否应用了非恒等校准器。
    pub calibration_applied: bool,
    /// 双向判别原始 logit(独立于 AR 通道)。
    pub bidirectional_logit: Option<f64>,
    /// 经双向独立校准器校准后的概率,落在 `[0, 1]`。
    pub bidirectional_probability: Option<f32>,
    /// 双向校准概率与本帧双向首名概率之差(通常 `<= 0`)。
    pub bidirectional_margin_to_leader: Option<f32>,
    /// 经双向独立校准器算出的有界增益 `clamp(ln(p/(1-p)), -4, 4)`。
    pub bidirectional_gain: Option<f64>,
    /// 双向模型自己的词表覆盖率;与 AR 的 `neural_known_ratio` 严格分开。
    pub bidirectional_known_ratio: Option<f32>,
    /// `z_i - max_j z_j`;同帧有效双向 logit 的最大值。
    pub bidirectional_delta_max: Option<f64>,
    /// `z_i - z_{base_leader}`;`base_leader` 是基础分最高、具备首位竞争
    /// 资格的中文 `Whole` 候选(没有时退化为全池最高基础分候选)。
    pub bidirectional_delta_base_leader: Option<f64>,
    /// 有效双向候选内按 logit(再按基础分、ID)排序的 1-based 名次。
    pub bidirectional_rank: Option<u16>,
    /// 有效双向第 1 名与第 2 名 logit 之差;不足两条时缺失。
    pub bidirectional_top12_gap: Option<f64>,
    /// 数值稳定的 `z_i - logsumexp(z)`;仅一条有效双向候选时为 `0.0`。
    pub bidirectional_log_share: Option<f64>,
    /// 组内标准化 `(z_i - mean(z)) / std(z)`;`std <= 1e-6` 时为 `0.0`。
    pub bidirectional_zscore: Option<f64>,
    /// 有效双向评分候选数 / `pool.len().max(1)`。
    pub bidirectional_coverage: Option<f32>,
    /// 只在中文 `Whole` 竞争子集内计算的 `z_i - max z`。
    pub whole_bidirectional_delta_max: Option<f64>,
    /// 中文 `Whole` 竞争子集内的 1-based 双向名次。
    pub whole_bidirectional_rank: Option<u16>,
    /// `legacy_score_i - max_{中文 Whole 竞争} legacy_score_j`。
    pub whole_competition_gap: Option<f64>,
}

/// 长期独立证据。只在记忆可用时出现;缺失时用显式标记,不写假零。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LongTermEvidence {
    /// 长期记忆索引是否可用。
    pub available: bool,
    /// 只读索引里的显式整句确认次数。
    pub whole_confirmations: u32,
    /// 混输确认的原始增益。
    pub mixed_confirmation_gain: Option<f64>,
    /// 英文确认的原始增益。
    pub english_confirmation_gain: Option<f64>,
    /// 只读索引给出的融合个人证据;`domain_gain` 已包含在里面,不再单独相加。
    pub index_memory_gain: Option<f64>,
}

impl LongTermEvidence {
    /// 从候选个人证据装配长期证据。`available` 由记忆视图决定。
    pub fn from_personal(evidence: &PersonalEvidence, available: bool) -> Self {
        if !available {
            return Self::default();
        }
        Self {
            available: true,
            whole_confirmations: evidence.whole_confirmations,
            mixed_confirmation_gain: Some(evidence.mixed_confirmation_gain),
            english_confirmation_gain: Some(evidence.english_confirmation_gain),
            index_memory_gain: Some(evidence.index_memory_gain),
        }
    }
}

/// 第二级融合排序的原始输入。
#[derive(Clone, Copy)]
pub struct FusionFeatureInput<'a> {
    /// 第一级特征输入。
    pub fast: FastFeatureInput<'a>,
    /// 神经与竞争证据。
    pub neural: FusionEvidence,
    /// 长期独立证据。
    pub long_term: LongTermEvidence,
}

impl<'a> FusionFeatureInput<'a> {
    /// 只有 Fast 输入,融合级证据全部缺失。
    pub fn new(fast: FastFeatureInput<'a>) -> Self {
        Self {
            fast,
            neural: FusionEvidence::default(),
            long_term: LongTermEvidence::default(),
        }
    }

    /// 指定融合级神经证据。
    pub fn with_neural(mut self, neural: FusionEvidence) -> Self {
        self.neural = neural;
        self
    }

    /// 指定长期独立证据。
    pub fn with_long_term(mut self, long_term: LongTermEvidence) -> Self {
        self.long_term = long_term;
        self
    }
}

/// 饱和局部个人收益 `3 * tanh(sum / 3)`。
///
/// `NaN` 没有可解释的收益,返回 `None`;正负无穷分别饱和到 `+3` / `-3`。
/// 其余有限输入严格等于公式。
pub fn saturated_local_gain(sum: f64) -> Option<f64> {
    if sum.is_nan() {
        return None;
    }
    let gain = 3.0 * (sum / 3.0).tanh();
    gain.is_finite().then_some(gain)
}

/// 从个人证据计算饱和局部收益。
///
/// 唯一入口是 [`PersonalEvidence::effective_personal_total`],它已经在
/// `legacy_gain` 与四个结构化分量之间互斥。整句确认、索引证据、分域证据和
/// 未计分原始分都不会进入这里。
pub fn personal_local_gain(evidence: &PersonalEvidence) -> Option<f64> {
    saturated_local_gain(evidence.effective_personal_total())
}

/// 提取第一级快速排序特征。
pub fn extract_fast_features(input: &FastFeatureInput<'_>) -> FeatureVector {
    let mut features = FeatureVector::new();
    extract_fast_features_into(input, &mut features);
    features
}

/// 提取到已有向量,复用其 `values` 缓冲(调用方先 `reset`)。
pub fn extract_fast_features_into(input: &FastFeatureInput<'_>, features: &mut FeatureVector) {
    extract_fast_features_with(input, features);
}

fn extract_fast_features_with<S: FeatureSink>(input: &FastFeatureInput<'_>, features: &mut S) {
    let candidate = input.candidate;
    let context = input.context;

    // 覆盖与消费范围。
    let coverage = candidate.coverage;
    features.set_bool(Feature::CoverageWhole, coverage.kind == Coverage::Whole);
    features.set_bool(Feature::CoveragePrefix, coverage.kind == Coverage::Prefix);
    features.set_bool(
        Feature::CoveragePrediction,
        coverage.kind == Coverage::Prediction,
    );
    features.set_bool(Feature::CoverageCommand, coverage.kind == Coverage::Command);
    features.set_log1p_count(
        Feature::CoverageConsumedUnits,
        coverage.consumed_units as u64,
    );
    features.set_log1p_count(Feature::CoverageRemainingRaw, coverage.remaining_raw as u64);
    features.set_log1p_count(Feature::CoverageRawEnd, coverage.raw_end as u64);
    features.set_log1p_count(Feature::CoverageQueryEnd, coverage.query_end as u64);

    // 读法与纠错。
    let reading = candidate.reading;
    let (
        full,
        abbreviation,
        mixed,
        fuzzy,
        typo,
        completion,
        english_exact,
        english_prefix,
        literal,
        none,
    ) = match reading.kind {
        ReadingKind::FullPinyin => (
            true, false, false, false, false, false, false, false, false, false,
        ),
        ReadingKind::Abbreviation => (
            false, true, false, false, false, false, false, false, false, false,
        ),
        ReadingKind::MixedPinyin => (
            false, false, true, false, false, false, false, false, false, false,
        ),
        ReadingKind::Fuzzy => (
            false, false, false, true, false, false, false, false, false, false,
        ),
        ReadingKind::Typo => (
            false, false, false, false, true, false, false, false, false, false,
        ),
        ReadingKind::SyllableCompletion => (
            false, false, false, false, false, true, false, false, false, false,
        ),
        ReadingKind::EnglishExact => (
            false, false, false, false, false, false, true, false, false, false,
        ),
        ReadingKind::EnglishPrefix => (
            false, false, false, false, false, false, false, true, false, false,
        ),
        ReadingKind::Literal => (
            false, false, false, false, false, false, false, false, true, false,
        ),
        ReadingKind::None => (
            false, false, false, false, false, false, false, false, false, true,
        ),
    };
    features.set_bool(Feature::ReadingFullPinyin, full);
    features.set_bool(Feature::ReadingAbbreviation, abbreviation);
    features.set_bool(Feature::ReadingMixedPinyin, mixed);
    features.set_bool(Feature::ReadingFuzzy, fuzzy);
    features.set_bool(Feature::ReadingTypo, typo);
    features.set_bool(Feature::ReadingSyllableCompletion, completion);
    features.set_bool(Feature::ReadingEnglishExact, english_exact);
    features.set_bool(Feature::ReadingEnglishPrefix, english_prefix);
    features.set_bool(Feature::ReadingLiteral, literal);
    features.set_bool(Feature::ReadingNone, none);
    features.set_bool(Feature::ReadingExact, reading.exact);
    features.set_log1p_count(Feature::ReadingEdits, u64::from(reading.edits));
    features.set_log1p_count(
        Feature::ReadingGroups,
        u64::from(reading.groups.count_ones()),
    );
    features.set_f64(Feature::ReadingChannelCost, reading.channel_cost);
    features.set_bool(Feature::ReadingWeaker, reading.weaker);

    // 词法身份。
    let lexical = candidate.lexical;
    features.set_bool(
        Feature::LexicalDictionaryWhole,
        lexical.has_dictionary_whole,
    );
    features.set_bool(
        Feature::LexicalComposition,
        lexical.has_composition || lexical.primary_form.is_composed(),
    );
    match lexical.primary_form {
        LexicalForm::WholeLexeme => {
            features.set_bool(Feature::LexicalDictionaryWhole, true);
            features.set_bool(Feature::LexicalLearnedPhrase, false);
            features.set_bool(Feature::LexicalNonLexical, false);
            features.set_log1p_count(Feature::LexicalComposedWords, 0);
            features.set_log1p_count(Feature::LexicalComposedSingles, 0);
        }
        LexicalForm::Composed {
            word_count,
            single_char_count,
        } => {
            features.set_bool(Feature::LexicalLearnedPhrase, false);
            features.set_bool(Feature::LexicalNonLexical, false);
            features.set_log1p_count(Feature::LexicalComposedWords, u64::from(word_count));
            features.set_log1p_count(
                Feature::LexicalComposedSingles,
                u64::from(single_char_count),
            );
        }
        LexicalForm::LearnedPhrase => {
            features.set_bool(Feature::LexicalLearnedPhrase, true);
            features.set_bool(Feature::LexicalNonLexical, false);
            features.set_log1p_count(Feature::LexicalComposedWords, 0);
            features.set_log1p_count(Feature::LexicalComposedSingles, 0);
        }
        LexicalForm::NonLexical => {
            features.set_bool(Feature::LexicalLearnedPhrase, false);
            features.set_bool(Feature::LexicalNonLexical, true);
            features.set_log1p_count(Feature::LexicalComposedWords, 0);
            features.set_log1p_count(Feature::LexicalComposedSingles, 0);
        }
    }

    // 词典证据。
    let dictionary = candidate.dictionary;
    features.set_bool(
        Feature::DictionaryTrustedReading,
        dictionary.trusted_reading,
    );
    features.set_log1p_count(Feature::DictionaryFreq, dictionary.freq);
    features.set_bool(Feature::DictionarySentence, dictionary.sentence);
    features.set_bool(Feature::DictionaryLexicalBacked, dictionary.lexical_backed);
    features.set_bool(
        Feature::DictionaryAttestedContext,
        dictionary.attested_context,
    );

    // 完整 LanguageEvidence。
    let language = candidate.language_evidence;
    set_language_features(features, language);

    // 个人证据:分量与旧总分互斥,整句确认独立。
    set_personal_features(features, &candidate.personal);

    // 输入意图。
    let (intent_chinese, intent_english, intent_mixed, intent_unknown) = match input.intent {
        InputIntent::Chinese => (true, false, false, false),
        InputIntent::English => (false, true, false, false),
        InputIntent::Mixed => (false, false, true, false),
        InputIntent::Unknown => (false, false, false, true),
    };
    features.set_bool(Feature::IntentChinese, intent_chinese);
    features.set_bool(Feature::IntentEnglish, intent_english);
    features.set_bool(Feature::IntentMixed, intent_mixed);
    features.set_bool(Feature::IntentUnknown, intent_unknown);

    // 记忆作用域。
    features.set_bool(Feature::ScopeGlobal, input.scope == ScopeCategory::Global);
    features.set_bool(Feature::ScopeDomain, input.scope == ScopeCategory::Domain);
    features.set_bool(Feature::ScopeSession, input.scope == ScopeCategory::Session);
    features.set_bool(Feature::ScopeNone, input.scope == ScopeCategory::None);

    // 上下文可靠性与两侧状态。
    features.set_bool(
        Feature::ContextReliabilityUnknown,
        input.context_reliability == ContextReliability::Unknown,
    );
    features.set_bool(
        Feature::ContextReliabilityPartial,
        input.context_reliability == ContextReliability::Partial,
    );
    features.set_bool(
        Feature::ContextReliabilityReliable,
        input.context_reliability == ContextReliability::Reliable,
    );
    features.set_bool(
        Feature::ContextReliabilityPrivate,
        input.context_reliability == ContextReliability::Private,
    );
    features.set_bool(Feature::ContextLeftKnown, context.left.is_known());
    features.set_bool(Feature::ContextLeftEmpty, context.left.is_known_empty());
    features.set_bool(Feature::ContextRightKnown, context.right.is_known());
    features.set_bool(Feature::ContextRightEmpty, context.right.is_known_empty());
    features.set_bool(Feature::ContextPrivate, context.private);

    // 记忆与模型可用性。缺失是显式标记,不是零分。
    features.set_bool(Feature::MemoryAvailable, input.memory_available);
    features.set_bool(Feature::MemoryMissing, !input.memory_available);
    features.set_bool(Feature::ModelAvailable, input.model_available);
    features.set_bool(
        Feature::ModelScored,
        input.model_available && input.model_scored,
    );

    // 发布位置与学习行为。
    set_placement_features(features, candidate.placement);
    features.set_bool(Feature::LearningLearned, candidate.learning.learned);
    features.set_bool(Feature::LearningCorrection, candidate.learning.correction);
    features.set_bool(Feature::LearningCompletion, candidate.learning.completion);
    features.set_bool(
        Feature::LearningPolicyChinese,
        candidate.learning.policy == LearnPolicy::Chinese,
    );
    features.set_bool(
        Feature::LearningPolicyEnglish,
        candidate.learning.policy == LearnPolicy::EnglishExplicit,
    );
    features.set_bool(
        Feature::LearningPolicyMixed,
        candidate.learning.policy == LearnPolicy::MixedExplicit,
    );
    features.set_bool(
        Feature::LearningPolicyNone,
        candidate.learning.policy == LearnPolicy::None,
    );

    // 模型资格只作为事实,不改变候选是否存在。
    features.set_bool(
        Feature::EligibilityNeuralScore,
        candidate.eligibility.neural_score,
    );
    features.set_bool(Feature::EligibilityCanLead, candidate.eligibility.can_lead);
    features.set_bool(
        Feature::EligibilityCanLearn,
        candidate.eligibility.can_learn,
    );

    // 基础分与路径合并。非有限的旧分按缺失处理,不伪造为 0。
    features.set_f64(Feature::BaseScore, candidate.legacy_score);
    features.set_log1p_count(Feature::MergedPaths, u64::from(candidate.merged_paths));
}

/// 提取第二级融合排序特征:先完整提取 Fast 特征,再追加融合证据。
pub fn extract_fusion_features(input: &FusionFeatureInput<'_>) -> FeatureVector {
    let mut features = FeatureVector::new();
    extract_fusion_features_into(input, &mut features);
    features
}

/// 提取到已有向量,复用其 `values` 缓冲(调用方先 `reset`)。
pub fn extract_fusion_features_into(input: &FusionFeatureInput<'_>, features: &mut FeatureVector) {
    extract_fusion_features_with(input, features, None);
}

/// 树只引用 `mask` 里的列时使用:其余列不计算也不写入。
///
/// 上下文长度由调用方按整帧预计算,不能每个候选重新扫一遍左文。
pub(crate) fn extract_fusion_features_masked_into(
    input: &FusionFeatureInput<'_>,
    mask: FeatureMask,
    context_lengths: &FrameContextLengths,
    out: &mut FeatureVector,
) {
    let mut sink = MaskedSink { vector: out, mask };
    extract_fusion_features_with(input, &mut sink, Some(context_lengths));
}

fn extract_fusion_features_with<S: FeatureSink>(
    input: &FusionFeatureInput<'_>,
    features: &mut S,
    context_lengths: Option<&FrameContextLengths>,
) {
    extract_fast_features_with(&input.fast, features);
    let neural = input.neural;

    let probability = valid_probability(neural.neural_probability);
    let known_ratio = valid_probability(neural.neural_known_ratio);
    let calibrated = valid_probability(neural.calibrated_confidence);
    let competition_share = valid_probability(neural.competition_share);
    let margin = finite_f32(neural.neural_margin_to_leader);
    let right_gain = finite_f64(neural.right_continuation_gain);
    let neural_memory = finite_f64(neural.neural_memory_gain);
    let competition_gap = finite_f64(neural.competition_gap);

    features.set(Feature::FusionNeuralProbability, probability);
    if features.wants(Feature::FusionNeuralLogit) {
        features.set(Feature::FusionNeuralLogit, probability.and_then(logit_of));
    }
    features.set_bool(
        Feature::FusionNeuralScored,
        neural.neural_available && probability.is_some(),
    );
    features.set(Feature::FusionNeuralKnownRatio, known_ratio);
    features.set(Feature::FusionNeuralMarginToLeader, margin);
    features.set_f64(
        Feature::FusionRightContinuationGain,
        right_gain.unwrap_or(f64::NAN),
    );
    features.set_f64(
        Feature::FusionNeuralMemoryGain,
        neural_memory.unwrap_or(f64::NAN),
    );
    if let Some(size) = neural.family_size {
        features.set_log1p_count(Feature::FusionCandidateFamilySize, u64::from(size));
    }
    if let Some(rank) = neural.family_rank {
        features.set_log1p_count(Feature::FusionCandidateFamilyRank, u64::from(rank));
    }
    let family_present = neural.family_size.is_some() || neural.family_rank.is_some();
    features.set_bool(Feature::FusionCandidateFamilyPresent, family_present);
    features.set(
        Feature::FusionCompetitionGap,
        competition_gap.map(|gap| gap as f32),
    );
    features.set(Feature::FusionCompetitionShare, competition_share);
    features.set(Feature::FusionCalibratedConfidence, calibrated);
    features.set_bool(
        Feature::FusionCalibrationApplied,
        neural.calibration_applied && calibrated.is_some(),
    );

    let long_term = input.long_term;
    if long_term.available {
        features.set_log1p_count(
            Feature::FusionLongTermWholeConfirmations,
            u64::from(long_term.whole_confirmations),
        );
        features.set_bool(
            Feature::FusionLongTermWholeConfirmed,
            long_term.whole_confirmations > 0,
        );
        features.set_f64(
            Feature::FusionMixedConfirmationGain,
            long_term.mixed_confirmation_gain.unwrap_or(f64::NAN),
        );
        features.set_f64(
            Feature::FusionEnglishConfirmationGain,
            long_term.english_confirmation_gain.unwrap_or(f64::NAN),
        );
        features.set_f64(
            Feature::FusionIndexMemoryGain,
            long_term.index_memory_gain.unwrap_or(f64::NAN),
        );
    }
    features.set_bool(Feature::FusionLongTermAvailable, long_term.available);
    features.set_bool(Feature::FusionLongTermMissing, !long_term.available);

    features.set_bool(Feature::FusionModelMissing, !neural.neural_available);
    features.set_bool(
        Feature::FusionNeuralEvidenceMissing,
        !neural.neural_available || probability.is_none(),
    );
    features.set_bool(
        Feature::FusionCalibratedConfidenceMissing,
        calibrated.is_none(),
    );
    features.set_bool(Feature::FusionFamilyMissing, !family_present);
    features.set_bool(
        Feature::FusionCompetitionMissing,
        competition_gap.is_none() && competition_share.is_none(),
    );
    features.set_bool(
        Feature::FusionRightContinuationMissing,
        right_gain.is_none(),
    );
    features.set_bool(Feature::FusionNeuralMemoryMissing, neural_memory.is_none());

    // 独立双向判别证据(128..132);没有双向 logit 时保持显式缺失。
    let bidir_logit = finite_f64(neural.bidirectional_logit);
    let bidir_prob = valid_probability(neural.bidirectional_probability);
    let bidir_margin = finite_f32(neural.bidirectional_margin_to_leader);
    let bidir_gain = finite_f64(neural.bidirectional_gain);
    features.set_f64(
        Feature::FusionBidirectionalLogit,
        bidir_logit.unwrap_or(f64::NAN),
    );
    features.set(Feature::FusionBidirectionalProbability, bidir_prob);
    features.set(Feature::FusionBidirectionalMarginToLeader, bidir_margin);
    features.set_f64(
        Feature::FusionBidirectionalGain,
        bidir_gain.unwrap_or(f64::NAN),
    );

    // Schema v3:组内相对双向证据。所有派生值由批量构造器一次算好;
    // 单独调用本函数时保持缺失,不在这里伪造组统计。
    features.set_bool(Feature::FusionBidirectionalScored, bidir_logit.is_some());
    features.set_bool(
        Feature::FusionAnyNeuralScored,
        probability.is_some() || bidir_logit.is_some(),
    );
    features.set(
        Feature::FusionBidirectionalKnownRatio,
        valid_probability(neural.bidirectional_known_ratio),
    );
    features.set_f64(
        Feature::FusionBidirectionalDeltaMax,
        finite_f64(neural.bidirectional_delta_max).unwrap_or(f64::NAN),
    );
    features.set_f64(
        Feature::FusionBidirectionalDeltaBaseLeader,
        finite_f64(neural.bidirectional_delta_base_leader).unwrap_or(f64::NAN),
    );
    if let Some(rank) = neural.bidirectional_rank {
        features.set(Feature::FusionBidirectionalRank, Some(f32::from(rank)));
    }
    features.set_f64(
        Feature::FusionBidirectionalTop12Gap,
        finite_f64(neural.bidirectional_top12_gap).unwrap_or(f64::NAN),
    );
    features.set_f64(
        Feature::FusionBidirectionalLogShare,
        finite_f64(neural.bidirectional_log_share).unwrap_or(f64::NAN),
    );
    features.set_f64(
        Feature::FusionBidirectionalZScore,
        finite_f64(neural.bidirectional_zscore).unwrap_or(f64::NAN),
    );
    features.set(
        Feature::FusionBidirectionalCoverage,
        valid_probability(neural.bidirectional_coverage),
    );
    features.set_f64(
        Feature::FusionWholeBidirectionalDeltaMax,
        finite_f64(neural.whole_bidirectional_delta_max).unwrap_or(f64::NAN),
    );
    if let Some(rank) = neural.whole_bidirectional_rank {
        features.set(Feature::FusionWholeBidirectionalRank, Some(f32::from(rank)));
    }
    features.set_f64(
        Feature::FusionWholeCompetitionGap,
        finite_f64(neural.whole_competition_gap).unwrap_or(f64::NAN),
    );
    let context_lengths = match context_lengths {
        Some(lengths) => *lengths,
        None => FrameContextLengths::classify(&input.fast.context),
    };
    features.set_f64(
        Feature::FusionContextLeftLen,
        context_lengths.left.unwrap_or(f64::NAN),
    );
    features.set_f64(
        Feature::FusionContextRightLen,
        context_lengths.right.unwrap_or(f64::NAN),
    );
    if features.wants(Feature::FusionCandidateCharLen) {
        features.set_f64(
            Feature::FusionCandidateCharLen,
            (input.fast.candidate.text.chars().count() as f64).ln_1p(),
        );
    }
}

/// 整帧恒定的两侧上下文长度 `ln(1 + chars)`;私密或未知侧为缺失。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FrameContextLengths {
    pub(crate) left: Option<f64>,
    pub(crate) right: Option<f64>,
}

impl FrameContextLengths {
    pub(crate) fn classify(context: &crate::context::SurroundingContext) -> Self {
        Self {
            left: context_log_length(&context.left, context.private),
            right: context_log_length(&context.right, context.private),
        }
    }
}

/// 已知且非私密上下文的 `ln(1 + chars)`;未知或私密时返回 `None`(缺失)。
fn context_log_length(side: &crate::context::ContextSide, private: bool) -> Option<f64> {
    if private {
        return None;
    }
    side.text()
        .map(|text| (text.chars().count() as f64).ln_1p())
}

fn set_language_features<S: FeatureSink>(features: &mut S, language: LanguageEvidence) {
    features.set_f64(Feature::LanguageCharScore, language.char_score);
    features.set_f64(Feature::LanguageLexical, language.lexical);
    features.set_f64(Feature::LanguageWordGain, language.word_gain);
    features.set_f64(Feature::LanguageLeftGram, language.left_gram);
    features.set_f64(Feature::LanguageWordPair, language.word_pair);
    features.set_f64(Feature::LanguageVirtualDelta, language.virtual_delta);
    features.set_f64(Feature::LanguageFullCover, language.full_cover);
    features.set_f64(Feature::LanguageBoundary, language.boundary);
    features.set_f64(Feature::LanguageRightWord, language.right_word);
    features.set_f64(Feature::LanguageRightChar, language.right_char);
    features.set_f64(Feature::LanguageEndOfClause, language.end_of_clause);
}

fn set_personal_features<S: FeatureSink>(features: &mut S, personal: &PersonalEvidence) {
    features.set_f64(Feature::PersonalWholeLevel, personal.whole_level);
    features.set_log1p_count(Feature::PersonalWholeUses, u64::from(personal.whole_uses));
    // 整句确认是独立计数,不进入任何局部收益。
    features.set_log1p_count(
        Feature::PersonalWholeConfirmations,
        u64::from(personal.whole_confirmations),
    );
    features.set_bool(
        Feature::PersonalHasWholeConfirmation,
        personal.has_whole_confirmation(),
    );

    let structured = personal.structured_assembled || personal.has_scored_components();
    if structured {
        // 新装配器:四个已计分分量是权威值,legacy_gain 必须不出现。
        features.set_f64(Feature::PersonalComponentGain, personal.component_gain);
        features.set_f64(Feature::PersonalTransitionGain, personal.transition_gain);
        features.set_f64(Feature::PersonalRawMemoryGain, personal.raw_memory_gain);
        features.set_f64(Feature::PersonalRecentPickGain, personal.recent_pick_gain);
    } else {
        // 旧适配层:legacy_gain 是唯一权威总分,不伪造四个分量。
        features.set_f64(Feature::PersonalLegacyGain, personal.legacy_gain);
    }
    // 权威口径由 `structured` 决定:只要分量存在,就绝不回退去叠加
    // legacy_gain;旧标志本身只作为来源诊断,不改变互斥选择。
    features.set_bool(Feature::PersonalStructuredAssembled, structured);
    features.set_bool(Feature::PersonalLegacySource, !structured);
    // 饱和局部收益要算 tanh;树不引用这一列时就别算。
    if features.wants(Feature::PersonalLocalGainSaturated) {
        features.set_f64(
            Feature::PersonalLocalGainSaturated,
            personal_local_gain(personal).unwrap_or(f64::NAN),
        );
    }
    features.set_bool(Feature::PersonalRecentPick, personal.recent_pick);
    features.set_f64(
        Feature::PersonalExplicitRejection,
        f64::from(personal.explicit_rejection),
    );
    features.set_bool(Feature::PersonalPinned, personal.pinned);
    features.set_f64(Feature::PersonalFuzzyRelief, personal.fuzzy_relief);
    features.set_bool(Feature::PersonalHasGain, personal.has_gain());
}

fn set_placement_features<S: FeatureSink>(features: &mut S, placement: Placement) {
    features.set_bool(Feature::PlacementPinned, placement == Placement::Pinned);
    features.set_bool(
        Feature::PlacementQuick,
        placement == Placement::QuickPriority,
    );
    features.set_bool(
        Feature::PlacementCustom,
        placement == Placement::CustomPriority,
    );
    features.set_bool(Feature::PlacementAction, placement == Placement::ActionSlot);
    features.set_bool(
        Feature::PlacementCompetitive,
        placement == Placement::Competitive,
    );
}

fn valid_probability(value: Option<f32>) -> Option<f32> {
    value.filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
}

fn finite_f32(value: Option<f32>) -> Option<f32> {
    value.filter(|value| value.is_finite())
}

fn finite_f64(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite())
}

fn logit_of(probability: f32) -> Option<f32> {
    if !(0.0..1.0).contains(&probability) {
        return None;
    }
    let logit = (probability / (1.0 - probability)).ln();
    logit.is_finite().then_some(logit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::{InputCoverage, Reading, Source, Split};
    use crate::context::ContextSide;
    use crate::evidence::DictionaryEvidence;

    fn candidate(text: &str) -> Candidate {
        let mut candidate = Candidate::new(text, Source::Dictionary);
        candidate.coverage = InputCoverage::whole(text.len(), text.len(), 2);
        candidate.reading = Reading {
            kind: ReadingKind::FullPinyin,
            exact: true,
            ..Reading::default()
        };
        candidate.split = Split {
            words: vec![text.to_string()],
            syllables: vec![(0, 1), (1, 2)],
        };
        candidate.dictionary = DictionaryEvidence {
            trusted_reading: true,
            freq: 500,
            lexical_backed: true,
            ..DictionaryEvidence::default()
        };
        candidate
    }

    fn context() -> SurroundingContext {
        SurroundingContext::with_right("我们", "一起")
    }

    fn fast<'a>(candidate: &'a Candidate, context: &'a SurroundingContext) -> FastFeatureInput<'a> {
        FastFeatureInput::new(candidate, context)
    }

    #[test]
    fn feature_table_is_fixed_ordered_and_versioned() {
        assert_eq!(FEATURE_SCHEMA_VERSION, 3);
        assert_eq!(MIN_SUPPORTED_FEATURE_SCHEMA_VERSION, 2);
        assert_eq!(SCHEMA_V2_MAX_FEATURES, 132);
        assert_eq!(MAX_FEATURES, 148);
        assert_eq!(FAST_FEATURE_COUNT + FUSION_FEATURE_COUNT, MAX_FEATURES);
        assert_eq!(Feature::ALL.len(), MAX_FEATURES);
        for (index, feature) in Feature::ALL.into_iter().enumerate() {
            assert_eq!(feature.index(), index);
            assert_eq!(Feature::from_index(index), Some(feature));
            assert!(!feature.name().is_empty());
        }
        assert_eq!(Feature::from_index(MAX_FEATURES), None);
        assert_eq!(Feature::CoverageWhole.index(), 0);
        assert_eq!(Feature::PersonalWholeConfirmations.index(), 47);
        assert_eq!(Feature::FusionNeuralProbability.index(), 100);
        assert_eq!(Feature::FusionNeuralMemoryMissing.index(), 127);
        assert_eq!(Feature::FusionBidirectionalLogit.index(), 128);
        assert_eq!(Feature::FusionBidirectionalGain.index(), 131);
        assert_eq!(Feature::FusionBidirectionalScored.index(), 132);
        assert_eq!(Feature::FusionBidirectionalKnownRatio.index(), 134);
        assert_eq!(Feature::FusionWholeCompetitionGap.index(), 144);
        assert_eq!(Feature::FusionContextLeftLen.index(), 145);
        assert_eq!(Feature::FusionCandidateCharLen.index(), MAX_FEATURES - 1);
        assert_eq!(Feature::CoverageWhole.group(), FeatureGroup::Fast);
        assert_eq!(
            Feature::FusionNeuralProbability.group(),
            FeatureGroup::Fusion
        );
        let mut names: Vec<&str> = Feature::ALL.iter().map(|feature| feature.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), MAX_FEATURES);
    }

    #[test]
    fn ablation_writes_missing_zero_and_one_distinctly() {
        let mut vector = FeatureVector::new();
        vector.set_bool(Feature::FusionNeuralProbability, true);
        vector.set_bool(Feature::FusionNeuralScored, true);
        vector.set_bool(Feature::FusionNeuralEvidenceMissing, false);
        assert_eq!(vector.get(Feature::FusionNeuralProbability), Some(1.0));

        let ablation = FeatureAblation::new()
            .with(100, AblationWrite::Missing)
            .with(102, AblationWrite::Zero)
            .with(122, AblationWrite::One);
        assert!(!ablation.is_empty());
        assert_eq!(ablation.write_of(100), Some(AblationWrite::Missing));
        assert_eq!(ablation.write_of(101), None);
        assert_eq!(
            ablation.entries(),
            vec![
                (100, AblationWrite::Missing),
                (102, AblationWrite::Zero),
                (122, AblationWrite::One)
            ]
        );
        assert_eq!(ablation.apply(&mut vector), 3);
        // 真实缺失:读取不到值(树走 default_left),底层值就是 NaN。
        assert_eq!(vector.get_by_index(100), None);
        assert!(
            vector
                .value_or_nan(Feature::FusionNeuralProbability)
                .is_nan()
        );
        // 布尔标记写成有效零/一,不是缺失。
        assert_eq!(vector.get(Feature::FusionNeuralScored), Some(0.0));
        assert_eq!(vector.get(Feature::FusionNeuralEvidenceMissing), Some(1.0));
        // 空规则不改变任何一列。`FeatureVector` 的底层值是 NaN 填充,
        // 直接比较结构体对 NaN 永远不等,所以逐列比较「有效值与是否置位」。
        let untouched = FeatureAblation::new();
        assert!(untouched.is_empty());
        let mut copy = vector.clone();
        assert_eq!(untouched.apply(&mut copy), 0);
        assert_eq!(copy.present_count(), vector.present_count());
        for index in 0..MAX_FEATURES {
            assert_eq!(
                copy.get_by_index(index),
                vector.get_by_index(index),
                "列 {index} 不应被空规则改变"
            );
        }
    }

    #[test]
    fn missing_is_not_zero() {
        let mut vector = FeatureVector::new();
        assert_eq!(vector.get(Feature::CoverageWhole), None);
        assert_eq!(vector.get_by_index(0), None);
        assert!(vector.value_or_nan(Feature::CoverageWhole).is_nan());
        vector.set_bool(Feature::CoverageWhole, false);
        assert_eq!(vector.get(Feature::CoverageWhole), Some(0.0));
        assert_eq!(vector.get_by_index(0), Some(0.0));
        assert_eq!(vector.present_count(), 1);
        // 非有限值清除有效性,不伪造成 0。
        vector.set(Feature::CoverageWhole, Some(f32::NAN));
        assert_eq!(vector.get(Feature::CoverageWhole), None);
        vector.set_f64(Feature::CoverageWhole, f64::INFINITY);
        assert_eq!(vector.get(Feature::CoverageWhole), None);
    }

    #[test]
    fn saturated_local_gain_matches_the_formula_and_is_bounded() {
        assert_eq!(saturated_local_gain(0.0), Some(0.0));
        let expected = 3.0 * (1.0f64).tanh();
        let actual = saturated_local_gain(3.0).unwrap();
        assert!((actual - expected).abs() < 1e-12);
        let negative = saturated_local_gain(-3.0).unwrap();
        assert!((negative + expected).abs() < 1e-12);
        assert_eq!(saturated_local_gain(f64::INFINITY), Some(3.0));
        assert_eq!(saturated_local_gain(f64::NEG_INFINITY), Some(-3.0));
        assert_eq!(saturated_local_gain(f64::NAN), None);
        for sum in [-100.0, -3.0, -0.5, 0.0, 0.5, 3.0, 100.0] {
            let gain = saturated_local_gain(sum).unwrap();
            assert!(gain.is_finite());
            assert!(gain.abs() <= 3.0);
        }
        // 严格单调。
        let mut previous = f64::NEG_INFINITY;
        for step in -60..=60 {
            let gain = saturated_local_gain(f64::from(step) / 10.0).unwrap();
            assert!(gain > previous);
            previous = gain;
        }
    }

    #[test]
    fn legacy_gain_is_never_added_to_structured_components() {
        let legacy = PersonalEvidence {
            legacy_gain: 9.5,
            ..PersonalEvidence::default()
        };
        let mut output = FeatureVector::new();
        set_personal_features(&mut output, &legacy);
        assert_eq!(output.get(Feature::PersonalLegacyGain), Some(9.5));
        assert_eq!(output.get(Feature::PersonalComponentGain), None);
        assert_eq!(output.get(Feature::PersonalTransitionGain), None);
        assert_eq!(output.get(Feature::PersonalRawMemoryGain), None);
        assert_eq!(output.get(Feature::PersonalRecentPickGain), None);
        assert_eq!(output.get(Feature::PersonalLegacySource), Some(1.0));
        let expected = saturated_local_gain(9.5).unwrap() as f32;
        assert_eq!(
            output.get(Feature::PersonalLocalGainSaturated),
            Some(expected)
        );

        let structured = PersonalEvidence {
            component_gain: 1.0,
            transition_gain: 2.0,
            raw_memory_gain: 3.0,
            recent_pick_gain: 4.0,
            legacy_gain: 99.0,
            structured_assembled: true,
            ..PersonalEvidence::default()
        };
        let mut output = FeatureVector::new();
        set_personal_features(&mut output, &structured);
        assert_eq!(output.get(Feature::PersonalComponentGain), Some(1.0));
        assert_eq!(output.get(Feature::PersonalTransitionGain), Some(2.0));
        assert_eq!(output.get(Feature::PersonalRawMemoryGain), Some(3.0));
        assert_eq!(output.get(Feature::PersonalRecentPickGain), Some(4.0));
        assert_eq!(output.get(Feature::PersonalLegacyGain), None);
        assert_eq!(output.get(Feature::PersonalLegacySource), Some(0.0));
        // 总分只取四个分量之和,legacy_gain 不参与。
        let expected = saturated_local_gain(10.0).unwrap() as f32;
        assert_eq!(
            output.get(Feature::PersonalLocalGainSaturated),
            Some(expected)
        );
    }

    #[test]
    fn structured_components_win_even_without_the_assembly_flag() {
        // 旧适配层可能忘了标 structured,但只要分量存在,权威口径就是分量。
        let personal = PersonalEvidence {
            component_gain: 1.0,
            legacy_gain: 9.5,
            structured_assembled: false,
            ..PersonalEvidence::default()
        };
        let mut output = FeatureVector::new();
        set_personal_features(&mut output, &personal);
        assert_eq!(output.get(Feature::PersonalComponentGain), Some(1.0));
        assert_eq!(output.get(Feature::PersonalLegacyGain), None);
        assert_eq!(output.get(Feature::PersonalStructuredAssembled), Some(1.0));
        assert_eq!(output.get(Feature::PersonalLegacySource), Some(0.0));
        assert_eq!(
            output.get(Feature::PersonalLocalGainSaturated),
            Some(saturated_local_gain(1.0).unwrap() as f32)
        );
    }

    #[test]
    fn whole_confirmation_is_independent_of_local_gain() {
        let personal = PersonalEvidence {
            component_gain: 1.0,
            whole_confirmations: 3,
            structured_assembled: true,
            ..PersonalEvidence::default()
        };
        let mut output = FeatureVector::new();
        set_personal_features(&mut output, &personal);
        assert_eq!(output.get(Feature::PersonalHasWholeConfirmation), Some(1.0));
        assert!(output.get(Feature::PersonalWholeConfirmations).unwrap() > 0.0);
        let expected = saturated_local_gain(1.0).unwrap() as f32;
        assert_eq!(
            output.get(Feature::PersonalLocalGainSaturated),
            Some(expected)
        );

        let local_only = PersonalEvidence {
            component_gain: 1.0,
            structured_assembled: true,
            ..PersonalEvidence::default()
        };
        let mut output = FeatureVector::new();
        set_personal_features(&mut output, &local_only);
        assert_eq!(output.get(Feature::PersonalHasWholeConfirmation), Some(0.0));
        assert_eq!(output.get(Feature::PersonalWholeConfirmations), Some(0.0));
    }

    #[test]
    fn fast_features_cover_every_required_family() {
        let candidate = candidate("你好");
        let context = context();
        let input = fast(&candidate, &context)
            .with_intent(InputIntent::Chinese)
            .with_scope(ScopeCategory::Global)
            .with_availability(true, true)
            .with_model_scored(true);
        let features = extract_fast_features(&input);

        for feature in [
            Feature::CoverageWhole,
            Feature::CoverageConsumedUnits,
            Feature::ReadingFullPinyin,
            Feature::ReadingExact,
            Feature::LexicalDictionaryWhole,
            Feature::DictionaryTrustedReading,
            Feature::DictionaryFreq,
            Feature::LanguageCharScore,
            Feature::PersonalLocalGainSaturated,
            Feature::IntentChinese,
            Feature::ScopeGlobal,
            Feature::ContextReliabilityReliable,
            Feature::ContextLeftKnown,
            Feature::ContextRightKnown,
            Feature::MemoryAvailable,
            Feature::ModelAvailable,
            Feature::ModelScored,
            Feature::PlacementCompetitive,
            Feature::EligibilityCanLead,
            Feature::BaseScore,
        ] {
            assert!(
                features.is_present(feature),
                "missing fast feature {}",
                feature.name()
            );
        }
        assert_eq!(features.get(Feature::IntentChinese), Some(1.0));
        assert_eq!(features.get(Feature::MemoryMissing), Some(0.0));
        assert_eq!(features.get(Feature::FusionNeuralProbability), None);
        assert_eq!(features.schema_version(), FEATURE_SCHEMA_VERSION);
    }

    #[test]
    fn fast_features_mark_missing_memory_and_model() {
        let candidate = candidate("你好");
        let context = context();
        let input = fast(&candidate, &context).with_availability(false, false);
        let features = extract_fast_features(&input);
        assert_eq!(features.get(Feature::MemoryAvailable), Some(0.0));
        assert_eq!(features.get(Feature::MemoryMissing), Some(1.0));
        assert_eq!(features.get(Feature::ModelAvailable), Some(0.0));
        assert_eq!(features.get(Feature::ModelScored), Some(0.0));
    }

    #[test]
    fn context_unknown_and_confirmed_empty_stay_distinct() {
        let candidate = candidate("你好");
        let mut context = SurroundingContext {
            left: ContextSide::Known(String::new()),
            right: ContextSide::Unknown,
            ..SurroundingContext::default()
        };
        let features = extract_fast_features(&fast(&candidate, &context));
        assert_eq!(features.get(Feature::ContextLeftKnown), Some(1.0));
        assert_eq!(features.get(Feature::ContextLeftEmpty), Some(1.0));
        assert_eq!(features.get(Feature::ContextRightKnown), Some(0.0));
        assert_eq!(features.get(Feature::ContextRightEmpty), Some(0.0));

        context.right = ContextSide::Known(String::new());
        let features = extract_fast_features(&fast(&candidate, &context));
        assert_eq!(features.get(Feature::ContextRightKnown), Some(1.0));
        assert_eq!(features.get(Feature::ContextRightEmpty), Some(1.0));
    }

    #[test]
    fn non_finite_language_evidence_is_missing_not_zero() {
        let mut candidate = candidate("你好");
        candidate.language_evidence.char_score = f64::NAN;
        candidate.language_evidence.word_gain = f64::INFINITY;
        candidate.language_evidence.right_word = -1.5;
        let context = context();
        let features = extract_fast_features(&fast(&candidate, &context));
        assert_eq!(features.get(Feature::LanguageCharScore), None);
        assert_eq!(features.get(Feature::LanguageWordGain), None);
        assert_eq!(features.get(Feature::LanguageRightWord), Some(-1.5));
    }

    #[test]
    fn fusion_features_add_neural_and_long_term_evidence() {
        let mut candidate = candidate("你好");
        candidate.personal.neural_memory_gain = 1.25;
        candidate.personal.whole_confirmations = 4;
        candidate.personal.mixed_confirmation_gain = 2.0;
        candidate.personal.index_memory_gain = 5.0;
        candidate.personal.domain_gain = 3.0;
        let context = context();
        let fast = fast(&candidate, &context);
        let neural = FusionEvidence {
            neural_available: true,
            neural_probability: Some(0.8),
            neural_known_ratio: Some(0.75),
            neural_margin_to_leader: Some(-0.1),
            right_continuation_gain: Some(0.5),
            neural_memory_gain: Some(1.25),
            family_size: Some(3),
            family_rank: Some(2),
            competition_gap: Some(1.5),
            competition_share: Some(0.5),
            calibrated_confidence: Some(0.7),
            calibration_applied: true,
            bidirectional_logit: Some(1.5),
            bidirectional_probability: Some(0.82),
            bidirectional_margin_to_leader: Some(-0.05),
            bidirectional_gain: Some(1.516),
            ..FusionEvidence::default()
        };
        let long_term = LongTermEvidence::from_personal(&candidate.personal, true);
        let features = extract_fusion_features(
            &FusionFeatureInput::new(fast)
                .with_neural(neural)
                .with_long_term(long_term),
        );

        assert_eq!(features.get(Feature::FusionNeuralProbability), Some(0.8));
        let logit = features.get(Feature::FusionNeuralLogit).unwrap();
        assert!((logit - (0.8f32 / 0.2).ln()).abs() < 1e-6);
        assert_eq!(features.get(Feature::FusionNeuralScored), Some(1.0));
        assert_eq!(features.get(Feature::FusionNeuralKnownRatio), Some(0.75));
        assert_eq!(
            features.get(Feature::FusionRightContinuationGain),
            Some(0.5)
        );
        assert_eq!(features.get(Feature::FusionNeuralMemoryGain), Some(1.25));
        assert!(features.get(Feature::FusionCandidateFamilySize).unwrap() > 0.0);
        assert!(features.get(Feature::FusionCandidateFamilyRank).unwrap() > 0.0);
        assert_eq!(
            features.get(Feature::FusionCandidateFamilyPresent),
            Some(1.0)
        );
        assert_eq!(features.get(Feature::FusionCompetitionGap), Some(1.5));
        assert_eq!(features.get(Feature::FusionCompetitionShare), Some(0.5));
        assert_eq!(features.get(Feature::FusionCalibratedConfidence), Some(0.7));
        assert_eq!(features.get(Feature::FusionCalibrationApplied), Some(1.0));
        assert!(
            features
                .get(Feature::FusionLongTermWholeConfirmations)
                .unwrap()
                > 0.0
        );
        assert_eq!(
            features.get(Feature::FusionLongTermWholeConfirmed),
            Some(1.0)
        );
        assert_eq!(
            features.get(Feature::FusionMixedConfirmationGain),
            Some(2.0)
        );
        assert_eq!(features.get(Feature::FusionIndexMemoryGain), Some(5.0));
        assert_eq!(features.get(Feature::FusionLongTermAvailable), Some(1.0));
        assert_eq!(features.get(Feature::FusionLongTermMissing), Some(0.0));
        // domain_gain 只是 index_memory_gain 的子集,没有独立特征。
        assert_eq!(
            Feature::ALL
                .iter()
                .filter(|f| f.name().contains("domain_gain"))
                .count(),
            0
        );
    }

    #[test]
    fn fusion_missing_evidence_uses_flags_not_zero() {
        let candidate = candidate("你好");
        let context = context();
        let features =
            extract_fusion_features(&FusionFeatureInput::new(fast(&candidate, &context)));
        for feature in [
            Feature::FusionNeuralProbability,
            Feature::FusionNeuralLogit,
            Feature::FusionNeuralKnownRatio,
            Feature::FusionRightContinuationGain,
            Feature::FusionNeuralMemoryGain,
            Feature::FusionCalibratedConfidence,
            Feature::FusionCompetitionGap,
            Feature::FusionCompetitionShare,
            Feature::FusionCandidateFamilySize,
            Feature::FusionLongTermWholeConfirmations,
            Feature::FusionMixedConfirmationGain,
            Feature::FusionIndexMemoryGain,
        ] {
            assert!(
                !features.is_present(feature),
                "{} should be missing",
                feature.name()
            );
        }
        assert_eq!(features.get(Feature::FusionModelMissing), Some(1.0));
        assert_eq!(
            features.get(Feature::FusionNeuralEvidenceMissing),
            Some(1.0)
        );
        assert_eq!(
            features.get(Feature::FusionCalibratedConfidenceMissing),
            Some(1.0)
        );
        assert_eq!(features.get(Feature::FusionFamilyMissing), Some(1.0));
        assert_eq!(features.get(Feature::FusionCompetitionMissing), Some(1.0));
        assert_eq!(
            features.get(Feature::FusionRightContinuationMissing),
            Some(1.0)
        );
        assert_eq!(features.get(Feature::FusionNeuralMemoryMissing), Some(1.0));
        assert_eq!(features.get(Feature::FusionLongTermMissing), Some(1.0));
    }

    #[test]
    fn fusion_rejects_out_of_range_probabilities_as_missing() {
        let candidate = candidate("你好");
        let context = context();
        let neural = FusionEvidence {
            neural_available: true,
            neural_probability: Some(f32::NAN),
            neural_known_ratio: Some(1.5),
            competition_share: Some(-0.1),
            calibrated_confidence: Some(f32::INFINITY),
            ..FusionEvidence::default()
        };
        let features = extract_fusion_features(
            &FusionFeatureInput::new(fast(&candidate, &context)).with_neural(neural),
        );
        assert!(!features.is_present(Feature::FusionNeuralProbability));
        assert!(!features.is_present(Feature::FusionNeuralKnownRatio));
        assert!(!features.is_present(Feature::FusionCompetitionShare));
        assert!(!features.is_present(Feature::FusionCalibratedConfidence));
        assert_eq!(
            features.get(Feature::FusionNeuralEvidenceMissing),
            Some(1.0)
        );
        assert_eq!(
            features.get(Feature::FusionCalibratedConfidenceMissing),
            Some(1.0)
        );
    }

    #[test]
    fn long_term_evidence_only_appears_when_available() {
        let personal = PersonalEvidence {
            whole_confirmations: 2,
            mixed_confirmation_gain: 1.0,
            english_confirmation_gain: 0.5,
            index_memory_gain: 3.0,
            ..PersonalEvidence::default()
        };
        let unavailable = LongTermEvidence::from_personal(&personal, false);
        assert!(!unavailable.available);
        assert_eq!(unavailable.whole_confirmations, 0);
        assert_eq!(unavailable.index_memory_gain, None);

        let available = LongTermEvidence::from_personal(&personal, true);
        assert!(available.available);
        assert_eq!(available.whole_confirmations, 2);
        assert_eq!(available.index_memory_gain, Some(3.0));
    }

    fn relative_evidence() -> FusionEvidence {
        FusionEvidence {
            neural_available: true,
            bidirectional_logit: Some(1.5),
            bidirectional_probability: Some(0.82),
            bidirectional_gain: Some(1.5),
            bidirectional_known_ratio: Some(0.75),
            bidirectional_delta_max: Some(0.0),
            bidirectional_delta_base_leader: Some(-0.25),
            bidirectional_rank: Some(1),
            bidirectional_top12_gap: Some(0.75),
            bidirectional_log_share: Some(-0.31),
            bidirectional_zscore: Some(1.2),
            bidirectional_coverage: Some(0.5),
            whole_bidirectional_delta_max: Some(0.0),
            whole_bidirectional_rank: Some(1),
            whole_competition_gap: Some(0.0),
            ..FusionEvidence::default()
        }
    }

    #[test]
    fn schema_v3_relative_and_length_features_are_populated() {
        let mut candidate = candidate("你好世界");
        candidate.legacy_score = 2.5;
        let context = SurroundingContext::with_right("我们", "一起");
        let features = extract_fusion_features(
            &FusionFeatureInput::new(fast(&candidate, &context)).with_neural(relative_evidence()),
        );
        assert_eq!(features.get(Feature::FusionBidirectionalScored), Some(1.0));
        assert_eq!(features.get(Feature::FusionAnyNeuralScored), Some(1.0));
        assert_eq!(
            features.get(Feature::FusionBidirectionalKnownRatio),
            Some(0.75)
        );
        assert_eq!(
            features.get(Feature::FusionBidirectionalDeltaMax),
            Some(0.0)
        );
        assert_eq!(
            features.get(Feature::FusionBidirectionalDeltaBaseLeader),
            Some(-0.25)
        );
        assert_eq!(features.get(Feature::FusionBidirectionalRank), Some(1.0));
        assert_eq!(
            features.get(Feature::FusionBidirectionalTop12Gap),
            Some(0.75)
        );
        assert_eq!(
            features.get(Feature::FusionBidirectionalLogShare),
            Some(-0.31)
        );
        assert_eq!(features.get(Feature::FusionBidirectionalZScore), Some(1.2));
        assert_eq!(
            features.get(Feature::FusionBidirectionalCoverage),
            Some(0.5)
        );
        assert_eq!(
            features.get(Feature::FusionWholeBidirectionalDeltaMax),
            Some(0.0)
        );
        assert_eq!(
            features.get(Feature::FusionWholeBidirectionalRank),
            Some(1.0)
        );
        assert_eq!(features.get(Feature::FusionWholeCompetitionGap), Some(0.0));
        assert_eq!(
            features.get(Feature::FusionContextLeftLen),
            Some((2.0f64).ln_1p() as f32)
        );
        assert_eq!(
            features.get(Feature::FusionContextRightLen),
            Some((2.0f64).ln_1p() as f32)
        );
        assert_eq!(
            features.get(Feature::FusionCandidateCharLen),
            Some((4.0f64).ln_1p() as f32)
        );
        assert!(features.iter_present().all(|(_, value)| value.is_finite()));
    }

    #[test]
    fn schema_v3_relative_features_keep_missing_and_zero_distinct() {
        let candidate = candidate("你好");
        let context = SurroundingContext::default();
        let features = extract_fusion_features(
            &FusionFeatureInput::new(fast(&candidate, &context)).with_neural(FusionEvidence {
                neural_available: true,
                bidirectional_coverage: Some(0.0),
                ..FusionEvidence::default()
            }),
        );
        // 布尔与帧级覆盖率即使为 0 也是有效值。
        assert_eq!(features.get(Feature::FusionBidirectionalScored), Some(0.0));
        assert_eq!(features.get(Feature::FusionAnyNeuralScored), Some(0.0));
        assert_eq!(
            features.get(Feature::FusionBidirectionalCoverage),
            Some(0.0)
        );
        // 其余组内统计保持显式缺失,绝不伪造成 0。
        for feature in [
            Feature::FusionBidirectionalKnownRatio,
            Feature::FusionBidirectionalDeltaMax,
            Feature::FusionBidirectionalDeltaBaseLeader,
            Feature::FusionBidirectionalRank,
            Feature::FusionBidirectionalTop12Gap,
            Feature::FusionBidirectionalLogShare,
            Feature::FusionBidirectionalZScore,
            Feature::FusionWholeBidirectionalDeltaMax,
            Feature::FusionWholeBidirectionalRank,
            Feature::FusionWholeCompetitionGap,
        ] {
            assert!(
                !features.is_present(feature),
                "{} should be missing",
                feature.name()
            );
        }
        // 已知空左文是 0;未知右文是缺失。
        assert_eq!(features.get(Feature::FusionContextLeftLen), Some(0.0));
        assert_eq!(features.get(Feature::FusionContextRightLen), None);
        assert!(features.get(Feature::FusionCandidateCharLen).unwrap() > 0.0);
    }

    #[test]
    fn private_context_hides_length_features() {
        let candidate = candidate("你好");
        let context = SurroundingContext {
            private: true,
            ..SurroundingContext::with_right("我们", "一起")
        };
        let features =
            extract_fusion_features(&FusionFeatureInput::new(fast(&candidate, &context)));
        assert_eq!(features.get(Feature::FusionContextLeftLen), None);
        assert_eq!(features.get(Feature::FusionContextRightLen), None);
        assert!(features.get(Feature::FusionCandidateCharLen).is_some());
    }

    #[test]
    fn invalid_relative_evidence_is_missing_not_zero() {
        let candidate = candidate("你好");
        let context = SurroundingContext::default();
        let features = extract_fusion_features(
            &FusionFeatureInput::new(fast(&candidate, &context)).with_neural(FusionEvidence {
                neural_available: true,
                bidirectional_logit: Some(f64::INFINITY),
                bidirectional_known_ratio: Some(1.5),
                bidirectional_delta_max: Some(f64::NAN),
                bidirectional_coverage: Some(-0.1),
                bidirectional_rank: Some(0),
                ..FusionEvidence::default()
            }),
        );
        assert_eq!(features.get(Feature::FusionBidirectionalScored), Some(0.0));
        assert_eq!(features.get(Feature::FusionBidirectionalKnownRatio), None);
        assert_eq!(features.get(Feature::FusionBidirectionalDeltaMax), None);
        assert_eq!(features.get(Feature::FusionBidirectionalCoverage), None);
        // 0 名不是合法 1-based 名次,但调用方已经给出 0;提取层保留真实有限值。
        assert_eq!(features.get(Feature::FusionBidirectionalRank), Some(0.0));
    }
}
