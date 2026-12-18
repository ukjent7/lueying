//! 第二级融合排序:基础分、神经分与个人证据的统一竞争分。
//!
//! 只有同时满足「融合模型存在」「评分批次属于当前帧」「批次完整」三个条件才
//! 会应用融合。任一条件不满足都回退到 [`FastRanker`],后者在没有快速模型时
//! 又回退到基础分。这样默认无模型路径与现有发布行为逐位一致。
//!
//! 融合特征由 [`crate::features::extract_fusion_features`] 生成,神经概率先经过
//! [`Calibrator`]。模型缺失、右文缺失、会话记忆缺失、候选族或竞争间距缺失都写
//! 成显式缺失标记,由树节点的 `default_left` 路由,绝不伪装成 `0.0`。
//!
//! Phase 8 的双向判别分是**第二条独立证据通道**:它有自己的
//! [`RankFusion::bidirectional_calibrator`],不经过主 AR [`Calibrator`],也绝不
//! 冒充 `candidate_logp_sum`。批次里没有双向 logit 时它不出现,融合结果与
//! 加入双向之前的逐位行为一致。

use crate::calibration::Calibrator;
use crate::candidate::{Candidate, CandidateId, CandidatePool, Coverage, Language};
use crate::context::SurroundingContext;
use crate::evidence::{
    CompletionStatus, FrameIdentity, ModelEvidence, PersonalEvidence, ScoreBatch, ScoreBatchError,
};
use crate::family;
use crate::fast_rank::{
    CompiledEnsemble, FastRankRequest, FastRanker, RESIDUAL_SCORE_CLAMP, ScoreMode, TreeEnsemble,
    TreeEnsembleError, order_ranked,
};
use crate::features::{
    ContextReliability, FastFeatureInput, Feature, FeatureAblation, FeatureVector,
    FrameContextLengths, FusionEvidence, FusionFeatureInput, LongTermEvidence, ScopeCategory,
    extract_fusion_features, extract_fusion_features_masked_into, saturated_local_gain,
};
use crate::intent::InputIntent;
use crate::policy::Placement;
use crate::publish::RankedCandidate;
use std::sync::Arc;
use std::time::Instant;

/// 一次融合决策的分项耗时(毫秒)。
///
/// 只有基准诊断入口 [`RankFusion::rank_profiled`] 会填充它;生产入口
/// [`RankFusion::rank`] 不读时钟,分项字段保持 `0.0`。阶段划分与
/// `PI-07A` 的 1T 时延门槛一致:
///
/// * `frame_stats_ms`:整帧统计(`FrameStats::new`,含家族与双向组统计);
/// * `feature_extract_ms`:逐候选特征提取(含证据装配与消融);
/// * `tree_infer_ms`:逐候选树推理与残差合成;
/// * `order_ms`:发布位置/分数排序(`order_ranked`);
/// * `fusion_total_ms`:整个 `fuse` 的墙钟时间。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FusionStageTimings {
    /// 整帧统计。
    pub frame_stats_ms: f64,
    /// 逐候选特征提取。
    pub feature_extract_ms: f64,
    /// 逐候选树推理与残差合成。
    pub tree_infer_ms: f64,
    /// 发布位置与分数排序。
    pub order_ms: f64,
    /// 整个融合阶段的墙钟时间。
    pub fusion_total_ms: f64,
}

/// 融合是否实际应用,以及没有应用时的明确原因。
#[derive(Clone, Debug, PartialEq)]
pub enum FusionDecision {
    /// 融合模型与完整批次都可用,已应用。
    Applied,
    /// 没有训练模型,按快速排序回退。
    FallbackNoModel,
    /// 没有神经评分批次,按快速排序回退。
    FallbackNoBatch,
    /// 批次超时、跳过、不可用或只完成预算内的一部分。
    FallbackBatchIncomplete(CompletionStatus),
    /// 批次不属于当前帧或候选池。
    FallbackInvalidBatch(ScoreBatchError),
    /// 融合模型推理失败。
    FallbackModelError(TreeEnsembleError),
}

impl FusionDecision {
    /// 是否实际使用了融合模型。
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied)
    }

    /// 稳定的追踪标签:带 `fallback_` 前缀,与追踪阶段的名字一致。
    pub fn label(&self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::FallbackNoModel => "fallback_no_model",
            Self::FallbackNoBatch => "fallback_no_batch",
            Self::FallbackBatchIncomplete(_) => "fallback_batch_incomplete",
            Self::FallbackInvalidBatch(_) => "fallback_invalid_batch",
            Self::FallbackModelError(_) => "fallback_model_error",
        }
    }

    /// 不带详情、也不带前缀的原因标签:评测按它聚合回退,一次回退只算一类。
    pub fn reason_label(&self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::FallbackNoModel => "no_model",
            Self::FallbackNoBatch => "no_batch",
            Self::FallbackBatchIncomplete(_) => "batch_incomplete",
            Self::FallbackInvalidBatch(_) => "invalid_batch",
            Self::FallbackModelError(_) => "model_error",
        }
    }

    /// 带详情的一行回退原因;已应用时返回 `None`。
    ///
    /// 只用于诊断输出,不参与任何发布决策:不完整批次因此仍然显示成
    /// `batch_incomplete(PartialBudget)` 这类明确原因,绝不伪装成已应用。
    pub fn fallback_reason(&self) -> Option<String> {
        match self {
            Self::Applied => None,
            Self::FallbackNoModel => Some("no_model".to_owned()),
            Self::FallbackNoBatch => Some("no_batch".to_owned()),
            Self::FallbackBatchIncomplete(status) => Some(format!("batch_incomplete({status:?})")),
            Self::FallbackInvalidBatch(error) => Some(format!("invalid_batch({error})")),
            Self::FallbackModelError(error) => Some(format!("model_error({error})")),
        }
    }
}

/// 一次融合排序的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct FusionRanking {
    /// 交给发布器的最终竞争顺序。
    pub ranked: Vec<RankedCandidate>,
    /// 融合是否应用及回退原因。
    pub decision: FusionDecision,
}

impl FusionRanking {
    /// 是否应用了融合。
    pub fn is_applied(&self) -> bool {
        self.decision.is_applied()
    }
}

/// 长期记忆的分级启用开关(规格 7.5 T17)。
///
/// 四阶严格递进：
///
/// * [`Self::word_level`]：词级长期收益(词条 + 原串记忆)；
/// * [`Self::transitions`]：在词级之上叠加词序长期收益；
/// * [`Self::constructed_phrases`]：再叠加组合表达长期收益；
/// * [`Self::domain_auto_promotion`]：自动跨域晋升，T17 恒为禁止；即使置为
///   `true` 也不会把分域证据放进其他域或全局。
///
/// [`Self::default`] 全关，此时融合与回退路径都保持改动前的逐比特行为。
/// 每一阶的原始证据先求和，再统一经过 `3 * tanh(sum / 3)` 饱和，单条长期
/// 记忆最多贡献 3 分，不能压垮语言模型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LongTermMemoryRollout {
    /// 第一阶：词级长期收益。
    pub word_level: bool,
    /// 第二阶：词序长期收益。
    pub transitions: bool,
    /// 第三阶：组合表达长期收益。
    pub constructed_phrases: bool,
    /// 自动跨域晋升；默认 `false`，T17 保持禁止。
    pub domain_auto_promotion: bool,
}

impl LongTermMemoryRollout {
    /// 只启用第一阶：词级长期收益。
    pub const fn word_only() -> Self {
        Self {
            word_level: true,
            transitions: false,
            constructed_phrases: false,
            domain_auto_promotion: false,
        }
    }

    /// 启用词级与词序两阶。
    pub const fn word_and_transitions() -> Self {
        Self {
            word_level: true,
            transitions: true,
            constructed_phrases: false,
            domain_auto_promotion: false,
        }
    }

    /// 启用全部本地长期记忆(词级、词序、组合表达)，仍禁止跨域自动晋升。
    pub const fn full_local() -> Self {
        Self {
            word_level: true,
            transitions: true,
            constructed_phrases: true,
            domain_auto_promotion: false,
        }
    }

    /// 是否启用了任一本地阶段。`domain_auto_promotion` 不算排序收益。
    pub const fn is_enabled(self) -> bool {
        self.word_level || self.transitions || self.constructed_phrases
    }

    /// 按当前分级计算一个有界、饱和的本地收益。
    ///
    /// 只读取 T17 的分阶原始证据 `long_term_word_gain`、
    /// `long_term_transition_gain` 与 `constructed_phrase_gain`；不读取影子聚合
    /// `index_memory_gain`，不叠加 `legacy_gain`，因此同一份证据不会被算两次。
    /// 非有限值或非正收益一律返回 `0.0`，绝不下压候选。
    pub fn gain(self, evidence: &PersonalEvidence) -> f64 {
        if !self.is_enabled() {
            return 0.0;
        }
        let mut sum = 0.0;
        if self.word_level {
            sum += evidence.long_term_word_gain;
        }
        if self.transitions {
            sum += evidence.long_term_transition_gain;
        }
        if self.constructed_phrases {
            sum += evidence.constructed_phrase_gain;
        }
        if !sum.is_finite() || sum <= 0.0 {
            return 0.0;
        }
        saturated_local_gain(sum).unwrap_or(0.0)
    }
}

/// 第二级融合排序器。
#[derive(Clone, Debug)]
pub struct RankFusion {
    fast: FastRanker,
    model: Option<TreeEnsemble>,
    /// 与 `model` 同时装配的紧凑推理计划;`model` 为 `None` 时也为 `None`。
    ///
    /// 模型加载后一次性预计算:树实际引用的活跃列、紧凑节点表、逐树最大
    /// 叶值。运行时只收集活跃列,跳过其余约三分之二的列。
    plan: Option<Arc<CompiledEnsemble>>,
    calibrator: Calibrator,
    /// 双向判别证据的**独立**校准器(规格 5.8)。
    ///
    /// 与 [`Self::calibrator`] 彻底分离:AR 置信度只能用 AR 校准器解释,
    /// 双向 logit 只能用这一个。默认是恒等校准(无校准资产)。
    bidirectional_calibrator: Calibrator,
    /// 基准诊断专用的特征消融规则;默认空,生产路径逐位不变。
    ablation: FeatureAblation,
    /// 基准诊断专用:为真时 `NeuralResidual` 不再叠加裸双向增益 `alpha * G_B`。
    neural_residual_gain_disabled: bool,
    rollout: LongTermMemoryRollout,
}

impl Default for RankFusion {
    fn default() -> Self {
        Self::baseline()
    }
}

impl RankFusion {
    /// 没有训练模型:始终回退到快速排序。
    pub fn baseline() -> Self {
        Self {
            fast: FastRanker::baseline(),
            model: None,
            plan: None,
            calibrator: Calibrator::identity(),
            bidirectional_calibrator: Calibrator::identity(),
            ablation: FeatureAblation::new(),
            neural_residual_gain_disabled: false,
            rollout: LongTermMemoryRollout::default(),
        }
    }

    /// 只有第一级模型、还没有融合模型:融合阶段总是回退到该快速排序器。
    pub fn with_fast_ranker(fast: FastRanker) -> Self {
        Self {
            fast,
            model: None,
            plan: None,
            calibrator: Calibrator::identity(),
            bidirectional_calibrator: Calibrator::identity(),
            ablation: FeatureAblation::new(),
            neural_residual_gain_disabled: false,
            rollout: LongTermMemoryRollout::default(),
        }
    }

    /// 装配快速排序器、可选融合模型与校准器。
    pub fn new(
        fast: FastRanker,
        model: Option<TreeEnsemble>,
        calibrator: Calibrator,
    ) -> Result<Self, TreeEnsembleError> {
        let plan = match model.as_ref() {
            Some(model) => {
                model.validate()?;
                Some(Arc::new(model.compile()?))
            }
            None => None,
        };
        Ok(Self {
            fast,
            model,
            plan,
            calibrator,
            bidirectional_calibrator: Calibrator::identity(),
            ablation: FeatureAblation::new(),
            neural_residual_gain_disabled: false,
            rollout: LongTermMemoryRollout::default(),
        })
    }

    /// 装配快速排序器、融合模型与校准器。
    pub fn with_model(
        fast: FastRanker,
        model: TreeEnsemble,
        calibrator: Calibrator,
    ) -> Result<Self, TreeEnsembleError> {
        Self::new(fast, Some(model), calibrator)
    }

    /// 当前快速排序器。
    pub fn fast_ranker(&self) -> &FastRanker {
        &self.fast
    }

    /// 当前融合模型。
    pub fn model(&self) -> Option<&TreeEnsemble> {
        self.model.as_ref()
    }

    /// 当前校准器。
    pub fn calibrator(&self) -> &Calibrator {
        &self.calibrator
    }

    /// 当前双向判别校准器(与 [`Self::calibrator`] 相互独立)。
    pub fn bidirectional_calibrator(&self) -> &Calibrator {
        &self.bidirectional_calibrator
    }

    /// 指定双向判别校准器。默认恒等;它**不会**影响 AR 校准器。
    pub fn with_bidirectional_calibrator(mut self, calibrator: Calibrator) -> Self {
        self.bidirectional_calibrator = calibrator;
        self
    }

    /// 当前消融规则。
    pub fn ablation(&self) -> &FeatureAblation {
        &self.ablation
    }

    /// 指定基准诊断用的特征消融规则。
    ///
    /// 规则在特征提取之后、树评分之前生效:同一帧、同一准入名单、同一份完整
    /// 神经评分批次都不变,只有被点名的列被改写。默认空规则,生产路径不变。
    pub fn with_ablation(mut self, ablation: FeatureAblation) -> Self {
        self.ablation = ablation;
        self
    }

    /// 是否关闭了 `NeuralResidual` 的裸双向增益项 `alpha * G_B`。
    pub fn neural_residual_gain_disabled(&self) -> bool {
        self.neural_residual_gain_disabled
    }

    /// 基准诊断:关闭 `NeuralResidual` 的裸双向增益项。
    ///
    /// 仅用于区分「特征消融」与「直接项消融」;默认开着,生产路径不变。
    pub fn with_neural_residual_gain_disabled(mut self, disabled: bool) -> Self {
        self.neural_residual_gain_disabled = disabled;
        self
    }

    /// 当前长期记忆分级开关。
    pub fn rollout(&self) -> LongTermMemoryRollout {
        self.rollout
    }

    /// 指定长期记忆分级开关;默认全关。
    pub fn with_rollout(mut self, rollout: LongTermMemoryRollout) -> Self {
        self.rollout = rollout;
        self
    }

    /// 运行期替换分级开关。
    pub fn set_rollout(&mut self, rollout: LongTermMemoryRollout) {
        self.rollout = rollout;
    }

    /// 是否有融合模型。
    pub fn has_model(&self) -> bool {
        self.model.is_some()
    }

    /// 确定性融合排序。任何失败都整体回退,不发布半个融合结果。
    ///
    /// 使用融合器自身配置的长期记忆分级开关;需要按帧传入引擎开关时用
    /// [`Self::rank_with_rollout`]。
    pub fn rank(&self, request: FusionRequest<'_>) -> FusionRanking {
        self.rank_with_rollout(request, self.rollout)
    }

    /// 与 [`Self::rank`] 逐位相同,但长期记忆分级开关由调用方显式给出。
    ///
    /// 生产路径每帧传入引擎配置,避免为了替换一个四字节开关而深拷贝整棵
    /// 融合器(模型、预编译计划与快速排序器都可能很大)。传入值只在本帧内
    /// 使用,不修改 `self.rollout`,也不加锁。
    pub fn rank_with_rollout(
        &self,
        request: FusionRequest<'_>,
        rollout: LongTermMemoryRollout,
    ) -> FusionRanking {
        self.rank_impl::<false>(request, rollout, &mut FusionStageTimings::default())
    }

    /// 与 [`Self::rank`] 逐位相同,并额外返回分项耗时。
    ///
    /// 只给基准诊断使用:生产路径不调用它,也不读时钟。返回的排序结果与
    /// [`Self::rank`] 完全一致(同一段代码,只是多了阶段计时)。
    #[doc(hidden)]
    pub fn rank_profiled(
        &self,
        request: FusionRequest<'_>,
    ) -> (FusionRanking, Option<FusionStageTimings>) {
        self.rank_profiled_with_rollout(request, self.rollout)
    }

    /// 与 [`Self::rank_profiled`] 相同,长期记忆分级开关由调用方显式给出。
    ///
    /// 排序结果与 [`Self::rank_with_rollout`] 逐位相同,只是额外记录分项耗时。
    #[doc(hidden)]
    pub fn rank_profiled_with_rollout(
        &self,
        request: FusionRequest<'_>,
        rollout: LongTermMemoryRollout,
    ) -> (FusionRanking, Option<FusionStageTimings>) {
        let mut timings = FusionStageTimings::default();
        let ranking = self.rank_impl::<true>(request, rollout, &mut timings);
        let applied = ranking.decision.is_applied();
        (ranking, applied.then_some(timings))
    }

    fn rank_impl<const PROFILE: bool>(
        &self,
        request: FusionRequest<'_>,
        rollout: LongTermMemoryRollout,
        timings: &mut FusionStageTimings,
    ) -> FusionRanking {
        let Some(model) = self.model.as_ref() else {
            return self.fallback(request, rollout, FusionDecision::FallbackNoModel);
        };
        let Some(batch) = request.scores else {
            return self.fallback(request, rollout, FusionDecision::FallbackNoBatch);
        };
        if let Err(error) = batch.validate(&request.frame_identity, request.pool) {
            return self.fallback(
                request,
                rollout,
                FusionDecision::FallbackInvalidBatch(error),
            );
        }
        if !batch.is_complete() {
            return self.fallback(
                request,
                rollout,
                FusionDecision::FallbackBatchIncomplete(batch.completion_status),
            );
        }
        match self.fuse::<PROFILE>(request, rollout, model, batch, timings) {
            Ok(ranked) => FusionRanking {
                ranked,
                decision: FusionDecision::Applied,
            },
            Err(error) => {
                self.fallback(request, rollout, FusionDecision::FallbackModelError(error))
            }
        }
    }

    fn fallback(
        &self,
        request: FusionRequest<'_>,
        rollout: LongTermMemoryRollout,
        decision: FusionDecision,
    ) -> FusionRanking {
        let fast_request = FastRankRequest {
            pool: request.pool,
            context: request.context,
            intent: request.intent,
            scope: request.scope,
            context_reliability: request.context_reliability,
            memory_available: request.memory_available,
            model_available: request.scores.is_some_and(|batch| batch.model_revision > 0),
            model_scored: false,
        };
        FusionRanking {
            ranked: self.apply_rollout(
                request.pool,
                rollout,
                self.fast.rank(fast_request),
                request.memory_available,
            ),
            decision,
        }
    }

    /// 在确定性回退路径上叠加分级长期收益。
    ///
    /// 只有内存可用且至少有一阶打开时才重排；所有收益都经过
    /// [`LongTermMemoryRollout::gain`] 饱和。人工置顶仍由 [`order_ranked`] 的
    /// 发布位置优先级保护，组合整句预算仍在唯一发布器里，不在本函数内扩张。
    fn apply_rollout(
        &self,
        pool: &CandidatePool,
        rollout: LongTermMemoryRollout,
        ranked: Vec<RankedCandidate>,
        memory_available: bool,
    ) -> Vec<RankedCandidate> {
        if !memory_available || !rollout.is_enabled() {
            return ranked;
        }
        let mut changed = false;
        let scores: Vec<(CandidateId, f64)> = ranked
            .iter()
            .map(|ranked| {
                let gain = pool
                    .get(ranked.id)
                    .map(|candidate| rollout.gain(&candidate.personal))
                    .unwrap_or(0.0);
                if gain > 0.0 {
                    changed = true;
                }
                (ranked.id, ranked.score + gain)
            })
            .collect();
        if !changed {
            return ranked;
        }
        order_ranked(pool, scores)
    }

    /// 统一三模态特征构造器:线上融合与离线训练导出都走这里。
    ///
    /// 返回顺序与 `request.pool` 完全一致。AR-only、双向-only 与联合批次
    /// 共用同一套统计与缺失规则,因此不会出现训练/推理两套特征拼接逻辑。
    pub fn extract_batch_features(
        &self,
        request: &FusionRequest<'_>,
        batch: &ScoreBatch,
    ) -> Vec<(CandidateId, FeatureVector)> {
        self.extract_batch_features_with_gains(request, batch).0
    }

    /// 与 [`Self::extract_batch_features`] 相同,并额外返回按池顺序排列的
    /// 独立双向增益 `G_B`;只有神经残差打分需要它。
    fn extract_batch_features_with_gains(
        &self,
        request: &FusionRequest<'_>,
        batch: &ScoreBatch,
    ) -> (Vec<(CandidateId, FeatureVector)>, Vec<Option<f64>>) {
        self.extract_batch_features_with_gains_rollout(request, batch, self.rollout)
    }

    fn extract_batch_features_with_gains_rollout(
        &self,
        request: &FusionRequest<'_>,
        batch: &ScoreBatch,
        rollout: LongTermMemoryRollout,
    ) -> (Vec<(CandidateId, FeatureVector)>, Vec<Option<f64>>) {
        let stats = FrameStats::new(
            request.pool,
            batch,
            &self.calibrator,
            &self.bidirectional_calibrator,
        );
        self.extract_from_stats(request, batch, &stats, rollout)
    }

    /// 用已经建好的整帧统计提取全部候选特征。
    ///
    /// 拆出来只为了让融合入口能把「整帧统计」与「逐候选提取」分别计时;
    /// 特征内容、顺序与缺失规则与拆分前逐位一致。
    fn extract_from_stats<'a>(
        &self,
        request: &FusionRequest<'a>,
        batch: &ScoreBatch,
        stats: &FrameStats,
        rollout: LongTermMemoryRollout,
    ) -> (Vec<(CandidateId, FeatureVector)>, Vec<Option<f64>>) {
        let mut features = Vec::with_capacity(request.pool.len());
        let mut gains = Vec::with_capacity(request.pool.len());
        for (index, candidate) in request.pool.iter().enumerate() {
            // 概率、校准与双向证据已在 `FrameStats::new` 的单趟扫描里按候选缓存;
            // 这里只查表,不再逐候选线性搜索 `batch` 或重复调用校准器。
            let (input, bidirectional_gain) =
                self.feature_input(request, batch, stats, index, candidate, rollout);
            let mut vector = extract_fusion_features(&input);
            // 特征已完整提取;消融只改写被点名的列,树评分前生效。
            if !self.ablation.is_empty() {
                self.ablation.apply(&mut vector);
            }
            features.push((candidate.id, vector));
            gains.push(bidirectional_gain);
        }
        (features, gains)
    }

    /// 单条候选的融合特征输入(证据装配)。
    ///
    /// 线上快速路径与离线导出共用它,保证两边的概率、校准、家族、竞争与
    /// 双向证据逐位相同。
    fn feature_input<'a>(
        &self,
        request: &FusionRequest<'a>,
        batch: &ScoreBatch,
        stats: &FrameStats,
        index: usize,
        candidate: &'a Candidate,
        rollout: LongTermMemoryRollout,
    ) -> (FusionFeatureInput<'a>, Option<f64>) {
        let cached = &stats.cached[index];
        let probability = cached.probability;
        let bidirectional_logit = cached.bidirectional_logit;
        let bidirectional_probability = cached.bidirectional_probability;
        let bidirectional_gain = cached.bidirectional_gain;
        let bidirectional_margin = match (
            bidirectional_probability,
            stats.leader_bidirectional_probability,
        ) {
            (Some(probability), Some(leader)) => Some(probability - leader),
            _ => None,
        };
        let calibrated = cached.calibrated_confidence;
        let calibration_applied = cached.calibration_applied;
        let right_continuation_gain = cached.right_continuation_gain;
        let neural_memory_gain = request
            .memory_available
            .then_some(candidate.personal.neural_memory_gain)
            .filter(|value| value.is_finite());
        let margin = match (probability, stats.leader_probability) {
            (Some(probability), Some(leader)) => Some(probability - leader),
            _ => None,
        };
        let competition_gap = stats
            .leader_base_score
            .zip(finite(candidate.legacy_score))
            .map(|(leader, score)| (leader - score).max(0.0));
        let competition_share = match (probability, stats.leader_probability) {
            (Some(probability), Some(leader)) if leader > 0.0 => {
                Some((probability / leader).clamp(0.0, 1.0))
            }
            _ => None,
        };
        let family = stats.family_of(candidate.id);
        let mut neural = FusionEvidence {
            neural_available: batch.model_revision > 0,
            neural_probability: probability,
            neural_known_ratio: cached.known_ratio,
            neural_margin_to_leader: margin,
            right_continuation_gain,
            neural_memory_gain,
            family_size: family.map(|(size, _)| size),
            family_rank: family.map(|(_, rank)| rank),
            competition_gap,
            competition_share,
            calibrated_confidence: calibrated,
            calibration_applied,
            bidirectional_logit,
            bidirectional_probability,
            bidirectional_margin_to_leader: bidirectional_margin,
            bidirectional_gain,
            bidirectional_known_ratio: cached.bidirectional_known_ratio,
            ..FusionEvidence::default()
        };
        stats.fill_bidirectional(index, &mut neural);
        let long_term = if rollout.is_enabled() {
            // 启用分级长期记忆时由本层的确定性饱和叠加负责；融合特征里
            // 不再喂同一份长期证据，避免同一收益被算两次。
            LongTermEvidence::default()
        } else {
            LongTermEvidence::from_personal(&candidate.personal, request.memory_available)
        };
        (
            FusionFeatureInput {
                fast: FastFeatureInput {
                    candidate,
                    context: request.context,
                    intent: request.intent,
                    scope: request.scope,
                    context_reliability: request.context_reliability,
                    memory_available: request.memory_available,
                    model_available: batch.model_revision > 0,
                    model_scored: probability.is_some(),
                },
                neural,
                long_term,
            },
            bidirectional_gain,
        )
    }

    fn fuse<const PROFILE: bool>(
        &self,
        request: FusionRequest<'_>,
        rollout: LongTermMemoryRollout,
        model: &TreeEnsemble,
        batch: &ScoreBatch,
        timings: &mut FusionStageTimings,
    ) -> Result<Vec<RankedCandidate>, TreeEnsembleError> {
        // 模型在 `new`/`with_model` 里已经预编译;有模型就一定有计划。
        let Some(plan) = self.plan.as_deref() else {
            return Err(TreeEnsembleError::TreeStructureInvalid { tree: 0 });
        };
        let overall = PROFILE.then(Instant::now);
        let stats_start = PROFILE.then(Instant::now);
        let mask = plan.active_mask();
        // 家族统计只为这三列服务;树都不读时整段跳过。
        let need_families = mask.contains(Feature::FusionCandidateFamilySize)
            || mask.contains(Feature::FusionCandidateFamilyRank)
            || mask.contains(Feature::FusionCandidateFamilyPresent);
        let stats = FrameStats::new_with_families(
            request.pool,
            batch,
            &self.calibrator,
            &self.bidirectional_calibrator,
            need_families,
        );
        if PROFILE {
            timings.frame_stats_ms = elapsed_ms(stats_start);
        }
        // 两侧上下文长度整帧恒定:只算一次,不再逐候选重扫左文。
        let context_lengths = FrameContextLengths::classify(request.context);
        let mut scratch = FeatureVector::new();
        let mut slots = vec![f32::NAN; plan.active_features().len()];
        let mut scored = Vec::with_capacity(request.pool.len());
        for (index, candidate) in request.pool.iter().enumerate() {
            let extract_start = PROFILE.then(Instant::now);
            let (input, bidirectional_gain) =
                self.feature_input(&request, batch, &stats, index, candidate, rollout);
            // 复用同一份特征缓冲;只提取树真正读取的活跃列。
            scratch.reset();
            extract_fusion_features_masked_into(&input, mask, &context_lengths, &mut scratch);
            // 消融只改写被点名的列,树评分前生效。
            if !self.ablation.is_empty() {
                self.ablation.apply(&mut scratch);
            }
            // 先结算提取耗时,再开始树评分计时,两段不重叠。
            let after_extract = PROFILE.then(Instant::now);
            let extract_ms = elapsed_ms(extract_start);
            // 提取与树评分逐候选合并:活跃列直接进复用槽位,不分配中间向量。
            let tree_score = f64::from(plan.score_vector(&scratch, &mut slots)?);
            if PROFILE {
                timings.feature_extract_ms += extract_ms;
                timings.tree_infer_ms += elapsed_ms(after_extract);
            }
            let base = finite(candidate.legacy_score).unwrap_or(0.0);
            // 诊断开关只关掉「裸增益直接项」,不改变树输入。
            let raw_gain = if self.neural_residual_gain_disabled {
                None
            } else {
                bidirectional_gain
            };
            let score = match model.score_mode() {
                ScoreMode::Absolute => {
                    // 格式 v1:双向判别增益是独立的加法项;没有双向 logit 时完全是 `None`。
                    let mut total = tree_score;
                    if let Some(gain) = raw_gain {
                        total += gain;
                    }
                    total
                }
                ScoreMode::Residual => {
                    // 格式 v2:树集成直接看到独立校准后的双向与 AR 特征,在基础分上输出有界残差。
                    base + tree_score.clamp(-RESIDUAL_SCORE_CLAMP, RESIDUAL_SCORE_CLAMP)
                }
                ScoreMode::NeuralResidual => {
                    // 格式 v3:显式保留裸双向增益 `G_B`,树只学习剩余误差。
                    // 未评分候选没有 `G_B`,只加残差,绝不伪造神经增益。
                    let params = model
                        .neural_residual_params()
                        .ok_or(TreeEnsembleError::MissingNeuralResidualParams)?;
                    let clamp = f64::from(params.clamp);
                    base + f64::from(params.alpha) * raw_gain.unwrap_or(0.0)
                        + f64::from(params.lambda) * tree_score.clamp(-clamp, clamp)
                }
            };
            scored.push((candidate.id, score));
        }
        if rollout.is_enabled() && request.memory_available {
            for (id, score) in &mut scored {
                if let Some(candidate) = request.pool.get(*id) {
                    *score += rollout.gain(&candidate.personal);
                }
            }
        }
        let order_start = PROFILE.then(Instant::now);
        let ranked = order_ranked(request.pool, scored);
        if PROFILE {
            timings.order_ms = elapsed_ms(order_start);
            timings.fusion_total_ms = elapsed_ms(overall);
        }
        Ok(ranked)
    }
}

/// 按发布位置与分数确定性排序。
///
/// 与融合模型无关的公开入口:调用方(例如引擎的确定性神经回退)只负责给出
/// 「基础分 + 证据」,由这里统一落实 [`Placement`](crate::Placement) 的人工
/// 置顶保护、分数降序与候选 ID 稳定次序,绝不另写一套排序规则。
pub fn rank_by_placement(
    pool: &CandidatePool,
    scores: impl IntoIterator<Item = (CandidateId, f64)>,
) -> Vec<RankedCandidate> {
    order_ranked(pool, scores)
}

/// 从模型证据读取候选概率。
///
/// 优先采用显式校准或模型给出的 `confidence`（落在 `[0, 1]`）；对于仅输出
/// 自回归累计对数概率的 `NeuralScorer` 证据（`candidate_logp_sum <= 0` 且
/// `candidate_tokens > 0`），取逐字几何平均概率 `exp(logp_sum / tokens)`
/// 落入 `(0, 1)`，避免真实 AR 评分在融合特征里退化为全缺失。
///
/// 纯双向模型的 `confidence` 不是 AR 概率(它与 `bidirectional_logit` 同源),
/// 所以融合层对「只有双向 logit、没有 AR 主体分」的证据直接把概率当成缺失,
/// 只让独立校准后的双向增益进入总分。AR 树特征因此永远不会看到外来概率。
pub fn candidate_probability(evidence: &ModelEvidence) -> Option<f32> {
    if let Some(confidence) = evidence
        .confidence
        .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
    {
        return Some(confidence);
    }
    let logp = evidence
        .candidate_logp_sum
        .filter(|value| value.is_finite() && *value <= 0.0)?;
    if evidence.candidate_tokens == 0 {
        return None;
    }
    let mean_logp = logp / f64::from(evidence.candidate_tokens);
    let prob = mean_logp.exp().clamp(1e-6, 1.0 - 1e-6) as f32;
    prob.is_finite().then_some(prob)
}

/// 一次融合请求。
#[derive(Clone, Copy)]
pub struct FusionRequest<'a> {
    /// 候选池。
    pub pool: &'a CandidatePool,
    /// 光标两侧上下文。
    pub context: &'a SurroundingContext,
    /// 输入语言意图。
    pub intent: InputIntent,
    /// 记忆作用域。
    pub scope: ScopeCategory,
    /// 上下文可靠性。
    pub context_reliability: ContextReliability,
    /// 长期记忆索引是否可用。
    pub memory_available: bool,
    /// 本帧身份。
    pub frame_identity: FrameIdentity,
    /// 本帧神经评分批次;`None` 表示没有调用模型。
    pub scores: Option<&'a ScoreBatch>,
}

impl<'a> FusionRequest<'a> {
    /// 最小请求:意图未知、无作用域、记忆不可用。
    pub fn new(
        pool: &'a CandidatePool,
        context: &'a SurroundingContext,
        frame_identity: FrameIdentity,
        scores: Option<&'a ScoreBatch>,
    ) -> Self {
        Self {
            pool,
            context,
            intent: InputIntent::Unknown,
            scope: ScopeCategory::None,
            context_reliability: ContextReliability::classify(context),
            memory_available: false,
            frame_identity,
            scores,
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

    /// 指定长期记忆索引是否可用。
    pub fn with_memory_available(mut self, memory_available: bool) -> Self {
        self.memory_available = memory_available;
        self
    }
}

/// 是否具备「首位竞争资格」的中文 `Whole` 候选。
///
/// 与 Phase 6 导出和 `family` 的口径一致:完整覆盖、竞争位置、非英文来源、
/// 非英文语言。只有这个子集才参与组内双向与基础分竞争统计。
pub fn is_chinese_whole_competitive(candidate: &Candidate) -> bool {
    candidate.coverage.kind == Coverage::Whole
        && candidate.placement == Placement::Competitive
        && !candidate.source.is_english()
        && candidate.language != Language::English
}

/// 一帧内由有效双向 logit 派生的一次性组统计。
///
/// 所有值都按池下标稠密存放,使每个候选只做 O(1) 查表;`NaN` 永远不进入
/// 这里的有效候选集合。
#[derive(Clone, Debug, Default)]
struct BidirectionalGroupStats {
    coverage: f32,
    delta_max: Vec<Option<f64>>,
    delta_base_leader: Vec<Option<f64>>,
    rank: Vec<Option<u16>>,
    top12_gap: Option<f64>,
    log_share: Vec<Option<f64>>,
    zscore: Vec<Option<f64>>,
    whole_delta_max: Vec<Option<f64>>,
    whole_rank: Vec<Option<u16>>,
    whole_competition_gap: Vec<Option<f64>>,
}

impl BidirectionalGroupStats {
    fn new(pool: &CandidatePool, cached: &[CachedEvidence]) -> Self {
        let len = pool.len();
        let mut stats = Self {
            coverage: 0.0,
            delta_max: vec![None; len],
            delta_base_leader: vec![None; len],
            rank: vec![None; len],
            top12_gap: None,
            log_share: vec![None; len],
            zscore: vec![None; len],
            whole_delta_max: vec![None; len],
            whole_rank: vec![None; len],
            whole_competition_gap: vec![None; len],
        };
        let logit_of = |index: usize| -> Option<f64> {
            cached
                .get(index)
                .and_then(|entry| entry.bidirectional_logit)
                .filter(|value| value.is_finite())
        };
        let valid: Vec<(usize, f64)> = (0..len)
            .filter_map(|index| logit_of(index).map(|logit| (index, logit)))
            .collect();
        if valid.is_empty() {
            return stats;
        }
        stats.coverage = valid.len() as f32 / len.max(1) as f32;
        let max_logit = valid
            .iter()
            .map(|(_, logit)| *logit)
            .fold(f64::NEG_INFINITY, f64::max);
        // 数值稳定 logsumexp:先减最大值,再取 ln(sum exp(delta))。
        let sum_exp: f64 = valid
            .iter()
            .map(|(_, logit)| (logit - max_logit).exp())
            .sum();
        let lse = if sum_exp.is_finite() && sum_exp > 0.0 {
            Some(max_logit + sum_exp.ln())
        } else {
            None
        };
        let mean_shift = valid
            .iter()
            .map(|(_, logit)| logit - max_logit)
            .sum::<f64>()
            / valid.len() as f64;
        let variance = if valid.len() >= 2 {
            valid
                .iter()
                .map(|(_, logit)| {
                    let delta = (logit - max_logit) - mean_shift;
                    delta * delta
                })
                .sum::<f64>()
                / valid.len() as f64
        } else {
            0.0
        };
        let std = variance.max(0.0).sqrt();

        // 名次:logit 降序 → legacy_score 降序 → CandidateId 升序。
        let mut ordered = valid.clone();
        ordered.sort_by(|(left_index, left_logit), (right_index, right_logit)| {
            right_logit
                .total_cmp(left_logit)
                .then_with(|| {
                    let score = |index: usize| {
                        pool.get(CandidateId(index as u32))
                            .map(|candidate| candidate.legacy_score)
                            .filter(|score| score.is_finite())
                            .unwrap_or(f64::NEG_INFINITY)
                    };
                    score(*right_index).total_cmp(&score(*left_index))
                })
                .then_with(|| left_index.cmp(right_index))
        });
        for (position, (index, _)) in ordered.iter().enumerate() {
            stats.rank[*index] = Some((position + 1) as u16);
        }
        if ordered.len() >= 2 {
            stats.top12_gap = Some(ordered[0].1 - ordered[1].1);
        }

        // 中文 Whole 竞争子集。
        let mut whole_valid: Vec<(usize, f64)> = valid
            .iter()
            .copied()
            .filter(|(index, _)| {
                pool.get(CandidateId(*index as u32))
                    .is_some_and(is_chinese_whole_competitive)
            })
            .collect();
        let whole_max = whole_valid
            .iter()
            .map(|(_, logit)| *logit)
            .fold(None, |best: Option<f64>, value| {
                Some(best.map_or(value, |best| best.max(value)))
            });
        whole_valid.sort_by(|(left_index, left_logit), (right_index, right_logit)| {
            right_logit
                .total_cmp(left_logit)
                .then_with(|| {
                    let score = |index: usize| {
                        pool.get(CandidateId(index as u32))
                            .map(|candidate| candidate.legacy_score)
                            .filter(|score| score.is_finite())
                            .unwrap_or(f64::NEG_INFINITY)
                    };
                    score(*right_index).total_cmp(&score(*left_index))
                })
                .then_with(|| left_index.cmp(right_index))
        });
        for (position, (index, _)) in whole_valid.iter().enumerate() {
            stats.whole_rank[*index] = Some((position + 1) as u16);
        }

        // 基础分领先者:优先中文 Whole 竞争者,没有时退化为全池;同分取小 ID。
        let mut base_leader: Option<(usize, f64)> = None;
        for scope_whole in [true, false] {
            for index in 0..len {
                let Some(candidate) = pool.get(CandidateId(index as u32)) else {
                    continue;
                };
                if scope_whole && !is_chinese_whole_competitive(candidate) {
                    continue;
                }
                if !candidate.legacy_score.is_finite() {
                    continue;
                }
                let replace = match base_leader {
                    None => true,
                    Some((best_index, best_score)) => {
                        candidate.legacy_score > best_score
                            || (candidate.legacy_score == best_score
                                && candidate.id < CandidateId(best_index as u32))
                    }
                };
                if replace {
                    base_leader = Some((index, candidate.legacy_score));
                }
            }
            if base_leader.is_some() {
                break;
            }
        }
        let base_leader_logit = base_leader.and_then(|(index, _)| logit_of(index));

        // 中文 Whole 子集的最高基础分,只统计有限 legacy_score。
        let mut whole_max_base: Option<f64> = None;
        for index in 0..len {
            let Some(candidate) = pool.get(CandidateId(index as u32)) else {
                continue;
            };
            if !is_chinese_whole_competitive(candidate) || !candidate.legacy_score.is_finite() {
                continue;
            }
            whole_max_base = Some(whole_max_base.map_or(candidate.legacy_score, |best| {
                best.max(candidate.legacy_score)
            }));
        }

        for (index, logit) in valid {
            stats.delta_max[index] = Some(logit - max_logit);
            if let Some(lse) = lse {
                stats.log_share[index] = Some(if ordered.len() == 1 { 0.0 } else { logit - lse });
            }
            if ordered.len() >= 2 {
                stats.zscore[index] = Some(if std <= 1e-6 {
                    0.0
                } else {
                    ((logit - max_logit) - mean_shift) / std
                });
            }
            if let Some(leader_logit) = base_leader_logit {
                stats.delta_base_leader[index] = Some(logit - leader_logit);
            }
            if let Some(whole_max) = whole_max
                && pool
                    .get(CandidateId(index as u32))
                    .is_some_and(is_chinese_whole_competitive)
            {
                stats.whole_delta_max[index] = Some(logit - whole_max);
            }
        }
        // 144 不要求候选有双向 logit:它只比较中文 Whole 竞争子集的基础分。
        if let Some(whole_max) = whole_max_base {
            for (index, slot) in stats.whole_competition_gap.iter_mut().enumerate() {
                let Some(candidate) = pool.get(CandidateId(index as u32)) else {
                    continue;
                };
                if is_chinese_whole_competitive(candidate) && candidate.legacy_score.is_finite() {
                    *slot = Some(candidate.legacy_score - whole_max);
                }
            }
        }
        stats
    }

    fn fill_evidence(&self, index: usize, neural: &mut FusionEvidence) {
        neural.bidirectional_delta_max = self.delta_max.get(index).copied().flatten();
        neural.bidirectional_delta_base_leader =
            self.delta_base_leader.get(index).copied().flatten();
        neural.bidirectional_rank = self.rank.get(index).copied().flatten();
        neural.bidirectional_top12_gap = neural
            .bidirectional_logit
            .filter(|value| value.is_finite())
            .and(self.top12_gap);
        neural.bidirectional_log_share = self.log_share.get(index).copied().flatten();
        neural.bidirectional_zscore = self.zscore.get(index).copied().flatten();
        neural.bidirectional_coverage = Some(self.coverage);
        neural.whole_bidirectional_delta_max = self.whole_delta_max.get(index).copied().flatten();
        neural.whole_bidirectional_rank = self.whole_rank.get(index).copied().flatten();
        neural.whole_competition_gap = self.whole_competition_gap.get(index).copied().flatten();
    }
}

struct FrameStats {
    leader_probability: Option<f32>,
    leader_bidirectional_probability: Option<f32>,
    leader_base_score: Option<f64>,
    families: Vec<(u32, u16)>,
    /// 每条已评分候选只计算一次的概率、校准与双向证据,按池下标稠密存放。
    cached: Vec<CachedEvidence>,
    /// 只有本帧至少一条候选带有效双向 logit 时才构建组统计。
    ///
    /// AR-only 批次(`None`)下所有组内双向特征都是缺失,唯一例外是
    /// `141 = coverage = 0.0`([`Self::fill_bidirectional`] 显式保留),
    /// 与旧实现的早退分支逐位一致。
    bidirectional: Option<BidirectionalGroupStats>,
}

/// 单条候选在本帧融合里只依赖自身证据的派生值。
#[derive(Clone, Copy, Debug, Default)]
struct CachedEvidence {
    probability: Option<f32>,
    calibrated_confidence: Option<f32>,
    calibration_applied: bool,
    /// 进入 `103 (FusionNeuralKnownRatio)` 的覆盖率:纯双向时来自双向模型,
    /// 纯 AR / 双模型时来自 AR,绝不把双向覆盖率写进 AR 通道。
    known_ratio: Option<f32>,
    /// 进入 `134 (FusionBidirectionalKnownRatio)` 的双向独立覆盖率。
    bidirectional_known_ratio: Option<f32>,
    right_continuation_gain: Option<f64>,
    bidirectional_logit: Option<f64>,
    bidirectional_probability: Option<f32>,
    bidirectional_gain: Option<f64>,
}

impl FrameStats {
    fn new(
        pool: &CandidatePool,
        batch: &ScoreBatch,
        calibrator: &Calibrator,
        bidirectional_calibrator: &Calibrator,
    ) -> Self {
        Self::new_with_families(pool, batch, calibrator, bidirectional_calibrator, true)
    }

    fn new_with_families(
        pool: &CandidatePool,
        batch: &ScoreBatch,
        calibrator: &Calibrator,
        bidirectional_calibrator: &Calibrator,
        need_families: bool,
    ) -> Self {
        // CandidateId::index() 就是池内位置:一趟 O(|batch|) 建稠密索引,
        // 消除融合循环里的线性 `batch.get` 查找。首个匹配优先,与 `get` 一致。
        let mut evidence_by_id: Vec<Option<&ModelEvidence>> = vec![None; pool.len()];
        for (id, evidence) in &batch.scores {
            if let Some(slot) = evidence_by_id.get_mut(id.index())
                && slot.is_none()
            {
                *slot = Some(evidence);
            }
        }

        let mut cached = vec![CachedEvidence::default(); pool.len()];
        let mut leader_probability: Option<f32> = None;
        let mut leader_bidirectional_probability: Option<f32> = None;
        let mut leader_base_score: Option<f64> = None;
        let mut any_bidirectional = false;
        for (index, candidate) in pool.iter().enumerate() {
            if let Some(evidence) = evidence_by_id[index] {
                // 纯双向模型:有 `bidirectional_logit` 但没有 AR 主体分。它的分只经
                // 独立校准器进入双向特征,绝不当成 AR 置信度或对数概率。
                let bidirectional_only =
                    evidence.bidirectional_logit.is_some() && evidence.candidate_logp_sum.is_none();
                let probability = if bidirectional_only {
                    None
                } else {
                    candidate_probability(evidence)
                };
                let calibrated = probability.map(|value| calibrator.calibrate_probability(value));
                // 103 的权威来源:纯双向证据取双向模型覆盖率;其余(纯 AR 或
                // 双模型同时存在)取 AR 覆盖率。134 只保存双向独立覆盖率。
                let (known_ratio, bidirectional_known_ratio) = if bidirectional_only {
                    let ratio = evidence
                        .bidirectional_known_ratio
                        .or(Some(evidence.known_ratio));
                    (ratio, ratio)
                } else {
                    (
                        Some(evidence.known_ratio),
                        evidence.bidirectional_logit.map(|_| {
                            evidence
                                .bidirectional_known_ratio
                                .unwrap_or(evidence.known_ratio)
                        }),
                    )
                };
                let entry = CachedEvidence {
                    probability,
                    calibrated_confidence: calibrated,
                    calibration_applied: !calibrator.is_identity() && calibrated.is_some(),
                    known_ratio,
                    bidirectional_known_ratio,
                    right_continuation_gain: evidence.right_continuation_gain(),
                    bidirectional_logit: evidence.bidirectional_logit,
                    bidirectional_probability: evidence
                        .bidirectional_probability(bidirectional_calibrator),
                    bidirectional_gain: evidence.bidirectional_gain(bidirectional_calibrator),
                };
                if let Some(probability) = probability {
                    leader_probability =
                        Some(leader_probability.map_or(probability, |best| best.max(probability)));
                }
                if entry
                    .bidirectional_logit
                    .is_some_and(|logit| logit.is_finite())
                {
                    any_bidirectional = true;
                }
                if let Some(probability) = entry.bidirectional_probability {
                    leader_bidirectional_probability = Some(
                        leader_bidirectional_probability
                            .map_or(probability, |best| best.max(probability)),
                    );
                }
                cached[index] = entry;
            }
            if candidate.legacy_score.is_finite() {
                leader_base_score =
                    Some(leader_base_score.map_or(candidate.legacy_score, |best| {
                        best.max(candidate.legacy_score)
                    }));
            }
        }

        let bidirectional = any_bidirectional.then(|| BidirectionalGroupStats::new(pool, &cached));
        Self {
            leader_probability,
            leader_bidirectional_probability,
            leader_base_score,
            families: if need_families {
                family::compute_family_stats(pool.candidates())
            } else {
                Vec::new()
            },
            cached,
            bidirectional,
        }
    }

    /// 把本帧双向组统计写进证据;AR-only 帧保持旧早退分支的逐位值。
    fn fill_bidirectional(&self, index: usize, neural: &mut FusionEvidence) {
        match self.bidirectional.as_ref() {
            Some(stats) => stats.fill_evidence(index, neural),
            None => {
                neural.bidirectional_delta_max = None;
                neural.bidirectional_delta_base_leader = None;
                neural.bidirectional_rank = None;
                neural.bidirectional_top12_gap = None;
                neural.bidirectional_log_share = None;
                neural.bidirectional_zscore = None;
                // 旧实现在无有效双向 logit 时仍写 `coverage = 0.0`。
                neural.bidirectional_coverage = Some(0.0);
                neural.whole_bidirectional_delta_max = None;
                neural.whole_bidirectional_rank = None;
                neural.whole_competition_gap = None;
            }
        }
    }

    fn family_of(&self, id: CandidateId) -> Option<(u32, u16)> {
        self.families.get(id.index()).copied()
    }
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

/// 阶段计时的毫秒数;未计时的阶段保持 `0.0`。
fn elapsed_ms(start: Option<Instant>) -> f64 {
    start.map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::CalibrationPoint;
    use crate::candidate::{
        Candidate, InputCoverage, LexicalEvidence, LexicalForm, PoolRevision, Reading, ReadingKind,
        Source, Split,
    };
    use crate::evidence::{DictionaryEvidence, ModelEvidence, ScoreBatch};
    use crate::features::{
        AblationWrite, Feature, FrameContextLengths, extract_fusion_features,
        extract_fusion_features_masked_into,
    };
    use crate::policy::Placement;
    use crate::publish::{PublishPolicy, PublishRequest, publish};

    fn frame() -> FrameIdentity {
        FrameIdentity::new(PoolRevision(1), 9, 2, 5)
    }

    fn candidate(text: &str, score: f64) -> Candidate {
        let mut candidate = Candidate::new(text, Source::Dictionary);
        candidate.coverage = InputCoverage::whole(text.len(), text.len(), 1);
        candidate.lexical = LexicalEvidence {
            has_dictionary_whole: true,
            primary_form: LexicalForm::WholeLexeme,
            ..LexicalEvidence::default()
        };
        candidate.dictionary = DictionaryEvidence {
            trusted_reading: true,
            ..DictionaryEvidence::default()
        };
        candidate.legacy_score = score;
        candidate
    }

    fn pool() -> CandidatePool {
        CandidatePool::with_candidates(
            PoolRevision(1),
            [candidate("低", 1.0), candidate("高", 2.0)],
        )
    }

    fn batch(scores: Vec<(CandidateId, ModelEvidence)>, status: CompletionStatus) -> ScoreBatch {
        ScoreBatch {
            frame_identity: frame(),
            model_revision: 7,
            scores,
            completion_status: status,
        }
    }

    fn confidence(value: f32) -> ModelEvidence {
        ModelEvidence {
            confidence: Some(value),
            ..ModelEvidence::default()
        }
    }

    /// 纯双向模型的证据:只有双向 logit、自身概率与意图头,没有 AR 分项。
    fn bidirectional(logit: f64) -> ModelEvidence {
        let probability = 1.0 / (1.0 + (-logit).exp());
        ModelEvidence {
            bidirectional_logit: Some(logit),
            confidence: Some(probability as f32),
            intent_logits: Some([0.0, 0.0, 0.0, 0.0]),
            known_ratio: 1.0,
            ..ModelEvidence::default()
        }
    }

    fn neural_model(feature: u16, threshold: f32) -> TreeEnsemble {
        TreeEnsemble::from_trees(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::internal(feature, threshold, true, 1, 2),
                crate::fast_rank::TreeNode::leaf(-1.0),
                crate::fast_rank::TreeNode::leaf(1.0),
            ])],
            1,
            128,
        )
        .unwrap()
    }

    fn request<'a>(
        pool: &'a CandidatePool,
        context: &'a SurroundingContext,
        scores: Option<&'a ScoreBatch>,
    ) -> FusionRequest<'a> {
        FusionRequest::new(pool, context, frame(), scores)
    }

    #[test]
    fn no_model_or_no_batch_falls_back_to_fast_rank() {
        let pool = pool();
        let context = SurroundingContext::default();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::baseline();
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranking.decision, FusionDecision::FallbackNoModel);
        assert_eq!(
            ranking
                .ranked
                .iter()
                .map(|ranked| ranked.id)
                .collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(0)]
        );
    }

    #[test]
    fn incomplete_or_missing_batches_fall_back() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();

        let no_batch = fusion.rank(request(&pool, &context, None));
        assert_eq!(no_batch.decision, FusionDecision::FallbackNoBatch);

        for status in [
            CompletionStatus::TimedOut,
            CompletionStatus::PartialBudget,
            CompletionStatus::Skipped,
            CompletionStatus::Unavailable,
        ] {
            let batch = batch(
                vec![
                    (CandidateId(0), confidence(0.9)),
                    (CandidateId(1), confidence(0.1)),
                ],
                status,
            );
            let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
            assert_eq!(
                ranking.decision,
                FusionDecision::FallbackBatchIncomplete(status)
            );
        }
    }

    #[test]
    fn incomplete_batch_falls_back_to_the_fast_model_when_present() {
        let pool = pool();
        let context = SurroundingContext::default();
        let fast_model = TreeEnsemble::from_trees(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::internal(98, 1.5, true, 1, 2),
                crate::fast_rank::TreeNode::leaf(-1.0),
                crate::fast_rank::TreeNode::leaf(1.0),
            ])],
            1,
            128,
        )
        .unwrap();
        let fast = FastRanker::with_model(fast_model).unwrap();
        let fusion =
            RankFusion::with_model(fast.clone(), neural_model(100, 0.5), Calibrator::identity())
                .unwrap();
        let partial = batch(
            vec![(CandidateId(0), confidence(0.9))],
            CompletionStatus::PartialBudget,
        );
        let ranking = fusion.rank(request(&pool, &context, Some(&partial)));
        assert_eq!(
            ranking.decision,
            FusionDecision::FallbackBatchIncomplete(CompletionStatus::PartialBudget)
        );
        // 回退使用快速模型,而不是基础分。
        assert_eq!(
            ranking
                .ranked
                .iter()
                .map(|ranked| ranked.id)
                .collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(0)]
        );
        assert_eq!(ranking.ranked[0].score, 1.0);
        assert_eq!(ranking.ranked[1].score, -1.0);
    }

    #[test]
    fn invalid_batch_falls_back_without_publishing_model_scores() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let mut batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        batch.frame_identity.session_incarnation += 1;
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert!(matches!(
            ranking.decision,
            FusionDecision::FallbackInvalidBatch(ScoreBatchError::FrameMismatch { .. })
        ));
        // 回退结果仍是基础分顺序,不含模型分。
        assert_eq!(
            ranking
                .ranked
                .iter()
                .map(|ranked| ranked.id)
                .collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(0)]
        );
    }

    #[test]
    fn complete_batch_applies_fusion_and_is_deterministic() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let first = fusion.rank(request(&pool, &context, Some(&batch)));
        let second = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(first, second);
        assert_eq!(first.decision, FusionDecision::Applied);
        assert!(first.is_applied());
        assert_eq!(first.ranked[0].id, CandidateId(0));
        assert_eq!(first.ranked[0].score, 1.0);
        assert_eq!(first.ranked[1].score, -1.0);
    }

    #[test]
    fn missing_neural_score_uses_default_branch() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        // 高基础分候选没有神经分:显式缺失,树走 default_left,不 panic。
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), ModelEvidence::unscored(1.0)),
            ],
            CompletionStatus::Complete,
        );
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranking.decision, FusionDecision::Applied);
        assert_eq!(ranking.ranked[0].id, CandidateId(0));
        assert_eq!(ranking.ranked[1].id, CandidateId(1));
        assert_eq!(ranking.ranked[1].score, -1.0);
    }

    #[test]
    fn out_of_range_probabilities_are_treated_as_missing() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(2.0)),
                (CandidateId(1), confidence(-1.0)),
            ],
            CompletionStatus::Complete,
        );
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranking.decision, FusionDecision::Applied);
        // 两个候选都按缺失走 default_left,分数仍然有限。
        assert_eq!(ranking.ranked[0].score, -1.0);
        assert_eq!(ranking.ranked[1].score, -1.0);
        assert!(ranking.ranked.iter().all(|ranked| ranked.score.is_finite()));
    }

    #[test]
    fn non_finite_confidence_is_rejected_by_batch_validation() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let batch = batch(
            vec![(CandidateId(0), confidence(f32::NAN))],
            CompletionStatus::Complete,
        );
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert!(matches!(
            ranking.decision,
            FusionDecision::FallbackInvalidBatch(ScoreBatchError::NonFiniteValue {
                field: crate::evidence::ScoreField::Confidence,
                ..
            })
        ));
    }

    #[test]
    fn calibration_is_applied_before_the_fusion_model() {
        let pool = pool();
        let context = SurroundingContext::default();
        // 在「已校准置信度」上分裂:恒等校准把 0.9 留在右侧,保序表把它压到左侧。
        let model = neural_model(112, 0.5);
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let identity = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::identity(),
        )
        .unwrap();
        let collapsed = RankFusion::with_model(
            FastRanker::baseline(),
            model,
            Calibrator::isotonic([CalibrationPoint::new(0.0, 0.0)]).unwrap(),
        )
        .unwrap();
        let identity_ranking = identity.rank(request(&pool, &context, Some(&batch)));
        let collapsed_ranking = collapsed.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(identity_ranking.ranked[0].score, 1.0);
        assert_eq!(collapsed_ranking.ranked[0].score, -1.0);
    }

    #[test]
    fn masked_extraction_matches_full_extraction_on_every_active_column() {
        // 一棵树把家族、双向覆盖、上下文长度、字符长度、tanh 局部收益与
        // 双向组内特征都点名为活跃列;另一棵补上 AR 概率与竞争差值。
        let wide = |feature: u16, threshold: f32, left: u16, right: u16| {
            crate::fast_rank::TreeNode::internal(feature, threshold, true, left, right)
        };
        let leaf = crate::fast_rank::TreeNode::leaf;
        let model = TreeEnsemble::from_trees_residual(
            vec![
                crate::fast_rank::DecisionTree::new(vec![
                    wide(54, 0.0, 1, 2),
                    wide(100, 0.5, 3, 4),
                    wide(107, 1.0, 5, 6),
                    wide(108, 1.0, 7, 8),
                    wide(141, 0.0, 9, 10),
                    wide(145, 1.0, 11, 12),
                    wide(147, 1.0, 13, 14),
                    leaf(0.1),
                    leaf(-0.1),
                    leaf(0.2),
                    leaf(-0.2),
                    leaf(0.3),
                    leaf(-0.3),
                    leaf(0.4),
                    leaf(-0.4),
                ]),
                crate::fast_rank::DecisionTree::new(vec![
                    wide(0, 0.5, 1, 2),
                    wide(34, 0.0, 3, 4),
                    wide(144, 0.0, 5, 6),
                    wide(102, 0.5, 7, 8),
                    leaf(0.05),
                    leaf(-0.05),
                    leaf(0.0),
                    leaf(0.01),
                    leaf(-0.01),
                ]),
            ],
            3,
            crate::features::MAX_FEATURES as u16,
        )
        .unwrap();
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let plan = fusion.plan.as_ref().expect("compiled plan");
        let mask = plan.active_mask();
        assert_eq!(mask.len(), 11);
        let lengths = FrameContextLengths::classify(&SurroundingContext::default());

        // AR-only 与带双向 logit 的两批都要逐列一致。
        for joint in [false, true] {
            let pool = CandidatePool::with_candidates(
                PoolRevision(1),
                [
                    {
                        let mut candidate = candidate("甲", 1.0);
                        candidate.personal.legacy_gain = 1.0;
                        candidate
                    },
                    candidate("乙", 2.0),
                ],
            );
            let context = SurroundingContext::default();
            let evidence = |value: f32| {
                let mut evidence = confidence(value);
                if joint {
                    evidence.bidirectional_logit = Some(3.0);
                    evidence.bidirectional_known_ratio = Some(0.9);
                }
                evidence
            };
            let batch = batch(
                vec![
                    (CandidateId(0), evidence(0.9)),
                    (CandidateId(1), evidence(0.1)),
                ],
                CompletionStatus::Complete,
            );
            let request = request(&pool, &context, Some(&batch));
            let stats = FrameStats::new(
                &pool,
                &batch,
                &fusion.calibrator,
                &fusion.bidirectional_calibrator,
            );
            for (index, candidate) in pool.iter().enumerate() {
                let (input, _) = fusion.feature_input(
                    &request,
                    &batch,
                    &stats,
                    index,
                    candidate,
                    fusion.rollout(),
                );
                let full = extract_fusion_features(&input);
                let mut masked = FeatureVector::new();
                extract_fusion_features_masked_into(&input, mask, &lengths, &mut masked);
                for feature in mask.iter() {
                    assert_eq!(
                        full.get(feature).map(f32::to_bits),
                        masked.get(feature).map(f32::to_bits),
                        "column {} differs (joint={joint}, index={index})",
                        feature.name()
                    );
                }
                for feature in crate::features::Feature::ALL {
                    if !mask.contains(feature) {
                        assert_eq!(
                            masked.get(feature),
                            None,
                            "inactive column {}",
                            feature.name()
                        );
                    }
                }
            }
            // 整条融合链(掩码提取 + 预编译树)必须与完整提取 + 原树逐位一致。
            let ranked = fusion.rank(request).ranked;
            let model = fusion.model().unwrap();
            let features = fusion.extract_batch_features(&request, &batch);
            let scored: Vec<(CandidateId, f64)> = features
                .into_iter()
                .map(|(id, features)| {
                    let base = finite(pool.get(id).unwrap().legacy_score).unwrap_or(0.0);
                    let tree = f64::from(model.score(&features).unwrap());
                    (
                        id,
                        base + tree.clamp(-RESIDUAL_SCORE_CLAMP, RESIDUAL_SCORE_CLAMP),
                    )
                })
                .collect();
            assert_eq!(ranked, rank_by_placement(&pool, scored));
        }
    }

    #[test]
    fn compiled_masked_fusion_is_bitwise_equal_to_the_full_reference() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = TreeEnsemble::from_trees_residual(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::internal(100, 0.5, true, 1, 2),
                crate::fast_rank::TreeNode::leaf(-1.0),
                crate::fast_rank::TreeNode::leaf(1.0),
            ])],
            1,
            128,
        )
        .unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let request = request(&pool, &context, Some(&batch));
        let ranked = fusion.rank(request).ranked;

        // 参考路径:完整 148 列提取 + 原 `TreeEnsemble::score` 逐字累加。
        let model = fusion.model().unwrap();
        let features = fusion.extract_batch_features(&request, &batch);
        let scored: Vec<(CandidateId, f64)> = features
            .into_iter()
            .map(|(id, features)| {
                let base = finite(pool.get(id).unwrap().legacy_score).unwrap_or(0.0);
                let tree = f64::from(model.score(&features).unwrap());
                (
                    id,
                    base + tree.clamp(-RESIDUAL_SCORE_CLAMP, RESIDUAL_SCORE_CLAMP),
                )
            })
            .collect();
        assert_eq!(ranked, rank_by_placement(&pool, scored));
    }

    #[test]
    fn feature_ablation_hides_only_the_named_columns() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let plain = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::identity(),
        )
        .unwrap();
        let ablated = RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
            .unwrap()
            .with_ablation(
                FeatureAblation::new()
                    .with(100, AblationWrite::Missing)
                    .with(102, AblationWrite::Zero),
            );
        let request = request(&pool, &context, Some(&batch));
        let full = plain.extract_batch_features(&request, &batch);
        let masked = ablated.extract_batch_features(&request, &batch);
        assert_eq!(full.len(), masked.len());
        for ((full_id, full_vector), (masked_id, masked_vector)) in full.iter().zip(&masked) {
            assert_eq!(full_id, masked_id);
            // 完整路径上 100 是真值;消融后是真缺失(树走 default_left)。
            assert!(full_vector.get_by_index(100).is_some());
            assert_eq!(masked_vector.get_by_index(100), None);
            assert!(
                masked_vector
                    .value_or_nan(Feature::FusionNeuralProbability)
                    .is_nan()
            );
            assert_eq!(masked_vector.get_by_index(102), Some(0.0));
            // 没点名的列逐位不变。
            for index in 0..crate::features::MAX_FEATURES {
                if index == 100 || index == 102 {
                    continue;
                }
                assert_eq!(
                    full_vector.get_by_index(index),
                    masked_vector.get_by_index(index),
                    "列 {index} 不应被消融改变"
                );
            }
        }
    }

    #[test]
    fn neural_residual_gain_can_be_disabled_for_diagnostics() {
        let pool = pool();
        let context = SurroundingContext::default();
        // 叶子恒为 0:唯一的分数来源就是基础分与 `alpha * G_B`。
        let model = TreeEnsemble::from_trees_neural_residual(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::leaf(0.0),
            ])],
            1,
            148,
            crate::fast_rank::NeuralResidualParams {
                alpha: 1.0,
                lambda: 1.0,
                clamp: 1.0,
            },
        )
        .unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), bidirectional(0.0)),
                (CandidateId(1), bidirectional(4.0)),
            ],
            CompletionStatus::Complete,
        );
        let keep = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::identity(),
        )
        .unwrap();
        let drop = RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
            .unwrap()
            .with_neural_residual_gain_disabled(true);
        let kept = keep.rank(request(&pool, &context, Some(&batch))).ranked;
        let dropped = drop.rank(request(&pool, &context, Some(&batch))).ranked;
        let score_of = |ranked: &[RankedCandidate], id: CandidateId| {
            ranked
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.score)
                .unwrap()
        };
        // 保留直接项时,高基础分候选拿到正的裸增益,分差拉开。
        assert!(score_of(&kept, CandidateId(1)) > score_of(&dropped, CandidateId(1)));
        // 关闭后两个候选都只剩基础分。
        assert_eq!(score_of(&dropped, CandidateId(1)), 2.0);
        assert_eq!(score_of(&dropped, CandidateId(0)), 1.0);
    }

    #[test]
    fn pinned_placement_survives_fusion_order() {
        let mut pinned = candidate("置顶", 0.0);
        pinned.placement = Placement::Pinned;
        let pool = CandidatePool::with_candidates(PoolRevision(1), [pinned, candidate("高", 2.0)]);
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.1)),
                (CandidateId(1), confidence(0.9)),
            ],
            CompletionStatus::Complete,
        );
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranking.decision, FusionDecision::Applied);
        assert_eq!(ranking.ranked[0].id, CandidateId(0));
        let publication = publish(PublishRequest {
            pool: &pool,
            ranked: &ranking.ranked,
            page_size: 2,
            policy: &PublishPolicy::default(),
        });
        assert_eq!(publication.ids[0], CandidateId(0));
    }

    #[test]
    fn family_and_competition_statistics_are_real() {
        fn sentence(text: &str, key: &str) -> Candidate {
            let chars = text.chars().count();
            let mut candidate = Candidate::new(text, Source::Composition);
            candidate.coverage = InputCoverage::whole(text.len(), text.len(), chars);
            candidate.reading = Reading {
                kind: ReadingKind::FullPinyin,
                exact: true,
                ..Reading::default()
            };
            candidate.split = Split {
                words: vec![text.to_string()],
                syllables: vec![(0, 3); chars],
            };
            candidate.lexical = LexicalEvidence {
                has_composition: true,
                primary_form: LexicalForm::Composed {
                    word_count: 2,
                    single_char_count: 0,
                },
                ..LexicalEvidence::default()
            };
            candidate.learning.key = Some(key.to_string());
            candidate
        }
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [
                sentence("他家电话是多少啊", "ta'jia'dian'hua'shi'duo'shao'a"),
                sentence("她家电话是多少啊", "ta'jia'dian'hua'shi'duo'shao'a"),
                candidate("独立", 0.5),
            ],
        );
        let context = SurroundingContext::default();
        let batch = batch(
            pool.iter()
                .map(|candidate| (candidate.id, confidence(0.5)))
                .collect(),
            CompletionStatus::Complete,
        );
        let stats = FrameStats::new(
            &pool,
            &batch,
            &Calibrator::identity(),
            &Calibrator::identity(),
        );
        assert_eq!(stats.leader_probability, Some(0.5));
        assert_eq!(stats.leader_base_score, Some(0.5));
        assert_eq!(stats.family_of(CandidateId(0)), Some((2, 1)));
        assert_eq!(stats.family_of(CandidateId(1)), Some((2, 2)));
        assert_eq!(stats.family_of(CandidateId(2)), Some((1, 1)));

        // 候选族大小 2 的对数计数约 1.10,大于 1.0;独立候选约 0.69 走左叶。
        let model = neural_model(107, 1.0);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranking.decision, FusionDecision::Applied);
        assert_eq!(ranking.ranked[0].score, 1.0);
        assert_eq!(ranking.ranked[1].score, 1.0);
        assert_eq!(ranking.ranked[2].score, -1.0);
        assert_eq!(ranking.ranked[2].id, CandidateId(2));
    }

    #[test]
    fn cached_frame_evidence_matches_direct_computation() {
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [
                candidate("低", f64::NAN),
                candidate("高", 2.0),
                candidate("中", 1.0),
            ],
        );
        let ar = Calibrator::platt(3.0, -1.0).unwrap();
        let bidirectional_calibrator = Calibrator::temperature(0.5).unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.3)),
                (
                    CandidateId(1),
                    ModelEvidence {
                        candidate_logp_sum: Some(-2.0),
                        candidate_tokens: 2,
                        right_logp_sum: Some(-1.0),
                        right_baseline_logp_sum: Some(-2.0),
                        right_tokens: 2,
                        bidirectional_logit: Some(1.5),
                        known_ratio: 0.75,
                        ..ModelEvidence::default()
                    },
                ),
                (
                    CandidateId(2),
                    ModelEvidence {
                        confidence: Some(0.4),
                        bidirectional_logit: Some(-0.7),
                        known_ratio: 1.0,
                        ..ModelEvidence::default()
                    },
                ),
            ],
            CompletionStatus::Complete,
        );
        let stats = FrameStats::new(&pool, &batch, &ar, &bidirectional_calibrator);
        for (index, candidate) in pool.iter().enumerate() {
            let evidence = batch.get(candidate.id).expect("candidate is scored");
            let cached = &stats.cached[index];
            let bidirectional_only =
                evidence.bidirectional_logit.is_some() && evidence.candidate_logp_sum.is_none();
            let probability = if bidirectional_only {
                None
            } else {
                candidate_probability(evidence)
            };
            let calibrated = probability.map(|value| ar.calibrate_probability(value));
            assert_eq!(cached.probability, probability);
            assert_eq!(cached.calibrated_confidence, calibrated);
            assert_eq!(
                cached.calibration_applied,
                !ar.is_identity() && calibrated.is_some()
            );
            assert_eq!(cached.known_ratio, Some(evidence.known_ratio));
            assert_eq!(
                cached.right_continuation_gain,
                evidence.right_continuation_gain()
            );
            assert_eq!(cached.bidirectional_logit, evidence.bidirectional_logit);
            assert_eq!(
                cached.bidirectional_probability,
                evidence.bidirectional_probability(&bidirectional_calibrator)
            );
            assert_eq!(
                cached.bidirectional_gain,
                evidence.bidirectional_gain(&bidirectional_calibrator)
            );
        }
        assert_eq!(
            stats.families,
            family::compute_family_stats(pool.candidates())
        );
        let leader_probability = pool
            .iter()
            .filter_map(|candidate| {
                let evidence = batch.get(candidate.id)?;
                if evidence.bidirectional_logit.is_some() && evidence.candidate_logp_sum.is_none() {
                    None
                } else {
                    candidate_probability(evidence)
                }
            })
            .fold(None, |best: Option<f32>, value| {
                Some(best.map_or(value, |best| best.max(value)))
            });
        let leader_bidirectional = pool
            .iter()
            .filter_map(|candidate| {
                batch.get(candidate.id).and_then(|evidence| {
                    evidence.bidirectional_probability(&bidirectional_calibrator)
                })
            })
            .fold(None, |best: Option<f32>, value| {
                Some(best.map_or(value, |best| best.max(value)))
            });
        assert_eq!(stats.leader_probability, leader_probability);
        assert_eq!(stats.leader_bidirectional_probability, leader_bidirectional);
        assert_eq!(stats.leader_base_score, Some(2.0));
    }

    #[test]
    fn competition_gap_rewards_the_base_leader() {
        let pool = pool();
        let context = SurroundingContext::default();
        let batch = batch(
            pool.iter()
                .map(|candidate| (candidate.id, confidence(0.5)))
                .collect(),
            CompletionStatus::Complete,
        );
        // gap <= 0.5 的候选走左叶;gap 更大的候选走右叶。
        let model = neural_model(110, 0.5);
        let fusion =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity()).unwrap();
        let ranking = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranking.decision, FusionDecision::Applied);
        // 基础分 2.0 的首名 gap=0 → -1;基础分 1.0 的候选 gap=1 → 1。
        assert_eq!(ranking.ranked[0].id, CandidateId(0));
        assert_eq!(ranking.ranked[0].score, 1.0);
        assert_eq!(ranking.ranked[1].score, -1.0);
    }

    #[test]
    fn features_are_finite_and_missing_flags_are_set_when_memory_is_unavailable() {
        let pool = pool();
        let context = SurroundingContext::default();
        let batch = batch(
            vec![
                (CandidateId(0), confidence(0.5)),
                (CandidateId(1), ModelEvidence::unscored(1.0)),
            ],
            CompletionStatus::Complete,
        );
        let stats = FrameStats::new(
            &pool,
            &batch,
            &Calibrator::identity(),
            &Calibrator::identity(),
        );
        let candidate = pool.get(CandidateId(1)).unwrap();
        let neural = FusionEvidence {
            neural_available: true,
            neural_probability: None,
            neural_known_ratio: Some(1.0),
            family_size: stats.family_of(candidate.id).map(|(size, _)| size),
            family_rank: stats.family_of(candidate.id).map(|(_, rank)| rank),
            ..FusionEvidence::default()
        };
        let features = extract_fusion_features(&FusionFeatureInput {
            fast: FastFeatureInput::new(candidate, &context),
            neural,
            long_term: LongTermEvidence::default(),
        });
        assert_eq!(
            features.get(Feature::FusionNeuralEvidenceMissing),
            Some(1.0)
        );
        assert_eq!(features.get(Feature::FusionLongTermMissing), Some(1.0));
        assert_eq!(features.get(Feature::FusionFamilyMissing), Some(0.0));
        assert_eq!(
            features.get(Feature::FusionRightContinuationMissing),
            Some(1.0)
        );
        assert_eq!(features.get(Feature::FusionNeuralMemoryMissing), Some(1.0));
        assert!(features.iter_present().all(|(_, value)| value.is_finite()));
    }

    #[test]
    fn a_pure_bidirectional_batch_uses_only_the_independent_calibrator() {
        let pool = pool();
        let context = SurroundingContext::default();
        // 概率特征上分裂:双向概率 0.05 走左叶(-1),0.82 走右叶(+1)。
        let model = neural_model(100, 0.5);
        let batch = batch(
            vec![
                (CandidateId(0), bidirectional(-3.0)),
                (CandidateId(1), bidirectional(1.5)),
            ],
            CompletionStatus::Complete,
        );
        assert!(batch.scores.iter().all(|(_, evidence)| {
            evidence.candidate_logp_sum.is_none() && evidence.bidirectional_logit.is_some()
        }));

        let reference = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::identity(),
        )
        .unwrap()
        .with_bidirectional_calibrator(Calibrator::identity());
        assert!(reference.bidirectional_calibrator().is_identity());
        let ranked = reference.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranked.decision, FusionDecision::Applied);
        // 纯双向证据不进 AR 树特征:两个候选都走「概率缺失」的默认分支(-1),
        // 顺序完全由独立校准后的双向增益决定。
        let gain = |logit: f64| {
            bidirectional(logit)
                .bidirectional_gain(&Calibrator::identity())
                .expect("双向 logit 必须给出增益")
        };
        assert_eq!(ranked.ranked[0].id, CandidateId(1));
        assert_eq!(
            ranked.ranked[0].score.to_bits(),
            (-1.0 + gain(1.5)).to_bits()
        );
        assert_eq!(ranked.ranked[1].id, CandidateId(0));
        assert_eq!(
            ranked.ranked[1].score.to_bits(),
            (-1.0 + gain(-3.0)).to_bits()
        );
        // 增益是独立的加法通道:一正一负,顺序因此翻转。
        assert!(ranked.ranked[0].score > -1.0);
        assert!(ranked.ranked[1].score < -1.0);

        // 把 AR 校准器换成会把一切概率压到 0 的保序表:如果哪里把双向
        // logit 当成了 AR 置信度或 AR 概率,两个候选就会拿到不同的树分。
        let ar_collapsed = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::isotonic([CalibrationPoint::new(0.0, 0.0)]).unwrap(),
        )
        .unwrap()
        .with_bidirectional_calibrator(Calibrator::identity());
        let collapsed = ar_collapsed.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(collapsed.ranked, ranked.ranked, "AR 校准器不得影响双向路径");

        // 反向:双向校准器一变,增益跟着变;温度极大时增益接近 0,
        // 两个候选回到同分(按 ID 稳定排序)。
        let squeezed =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
                .unwrap()
                .with_bidirectional_calibrator(Calibrator::temperature(1.0e6).unwrap());
        let squeezed = squeezed.rank(request(&pool, &context, Some(&batch)));
        let score_of = |ranking: &FusionRanking, id: CandidateId| {
            ranking
                .ranked
                .iter()
                .find(|ranked| ranked.id == id)
                .expect("both candidates are ranked")
                .score
        };
        for id in [CandidateId(0), CandidateId(1)] {
            // 只剩树分(叶值 ±1):增益被温度校准压到几乎为零。
            let tree = if score_of(&squeezed, id) > 0.0 {
                1.0
            } else {
                -1.0
            };
            assert!(
                (score_of(&squeezed, id) - tree).abs() < 1.0e-4,
                "温度校准后增益应接近 0, got {}",
                score_of(&squeezed, id)
            );
        }
        // 与恒等校准相比,增益确实被双向校准器压下去了(方向不变,幅度变小)。
        assert!(score_of(&squeezed, CandidateId(1)) < score_of(&ranked, CandidateId(1)));
        assert!(score_of(&squeezed, CandidateId(0)) > score_of(&ranked, CandidateId(0)));
    }

    #[test]
    fn bidirectional_evidence_is_a_no_op_for_ar_batches_and_absent_scores() {
        let pool = pool();
        let context = SurroundingContext::default();
        let model = neural_model(100, 0.5);
        let ar_batch = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let identity = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::identity(),
        )
        .unwrap();
        let recalibrated = identity
            .clone()
            .with_bidirectional_calibrator(Calibrator::platt(4.0, -3.0).unwrap());
        let baseline = identity.rank(request(&pool, &context, Some(&ar_batch)));
        let other = recalibrated.rank(request(&pool, &context, Some(&ar_batch)));
        assert_eq!(baseline.ranked, other.ranked);

        // 没有任何模型分项的批次:双向增益不出现,换任何双向校准器都不改变
        // 任何一个比特。
        let unscored = batch(
            vec![
                (CandidateId(0), ModelEvidence::unscored(1.0)),
                (CandidateId(1), ModelEvidence::unscored(1.0)),
            ],
            CompletionStatus::Complete,
        );
        let with_bidirectional = identity.rank(request(&pool, &context, Some(&unscored)));
        let with_other_calibrator = identity
            .clone()
            .with_bidirectional_calibrator(Calibrator::temperature(0.5).unwrap())
            .rank(request(&pool, &context, Some(&unscored)));
        assert_eq!(with_bidirectional.ranked, with_other_calibrator.ranked);
        assert!(
            with_bidirectional
                .ranked
                .iter()
                .all(|ranked| ranked.score.to_bits() == (-1.0f64).to_bits()),
            "没有双向 logit 时只能看到树分: {:?}",
            with_bidirectional.ranked
        );
    }

    #[test]
    fn long_term_rollout_enables_stages_with_one_saturation_cap() {
        let evidence = PersonalEvidence {
            long_term_word_gain: 2.0,
            long_term_transition_gain: 3.0,
            constructed_phrase_gain: 4.0,
            // 影子和旧总分都不能被重复计入。
            index_memory_gain: 99.0,
            legacy_gain: 7.0,
            ..PersonalEvidence::default()
        };

        assert_eq!(LongTermMemoryRollout::default().gain(&evidence), 0.0);

        let word = LongTermMemoryRollout::word_only();
        let expected_word = saturated_local_gain(2.0).unwrap();
        assert_eq!(word.gain(&evidence).to_bits(), expected_word.to_bits());

        let word_and_transitions = LongTermMemoryRollout::word_and_transitions();
        assert_eq!(
            word_and_transitions.gain(&evidence).to_bits(),
            saturated_local_gain(5.0).unwrap().to_bits()
        );

        let full = LongTermMemoryRollout::full_local();
        assert_eq!(
            full.gain(&evidence).to_bits(),
            saturated_local_gain(9.0).unwrap().to_bits()
        );
        assert!(full.gain(&evidence) <= 3.0);

        // 单条巨大证据仍然只到饱和上限，不会压垮语言模型。
        let huge = PersonalEvidence {
            long_term_word_gain: 1.0e12,
            ..PersonalEvidence::default()
        };
        let bounded = word.gain(&huge);
        assert!(bounded <= 3.0 && bounded > 2.999);

        // 非有限或非正收益不产生任何加分。
        let nan = PersonalEvidence {
            long_term_word_gain: f64::NAN,
            ..PersonalEvidence::default()
        };
        assert_eq!(word.gain(&nan), 0.0);
        let negative = PersonalEvidence {
            long_term_word_gain: -5.0,
            ..PersonalEvidence::default()
        };
        assert_eq!(word.gain(&negative), 0.0);

        // 预留给后续阶段的跨域自动晋升在 T17 不改变任何收益。
        let promoted = LongTermMemoryRollout {
            domain_auto_promotion: true,
            ..word
        };
        assert_eq!(promoted.gain(&evidence), word.gain(&evidence));
        assert!(!LongTermMemoryRollout::full_local().domain_auto_promotion);
    }

    #[test]
    fn rollout_gain_never_reads_shadow_or_legacy_totals() {
        let word = LongTermMemoryRollout::word_only();
        let evidence = PersonalEvidence {
            long_term_word_gain: 1.0,
            index_memory_gain: 100.0,
            domain_gain: 100.0,
            legacy_gain: 100.0,
            whole_confirmations: 9,
            ..PersonalEvidence::default()
        };
        assert_eq!(
            word.gain(&evidence).to_bits(),
            saturated_local_gain(1.0).unwrap().to_bits()
        );
    }

    #[test]
    fn deterministic_fallback_applies_rollout_and_keeps_pinned_first() {
        let context = SurroundingContext::default();
        let mut learned = candidate("低", 1.0);
        learned.personal.long_term_word_gain = 5.0;
        let mut pinned = candidate("高", 0.5);
        pinned.placement = Placement::Pinned;
        let pool = CandidatePool::with_candidates(PoolRevision(1), [learned, pinned.clone()]);

        let req = request(&pool, &context, None).with_memory_available(true);
        let baseline = RankFusion::baseline().rank(req);
        assert_eq!(baseline.decision, FusionDecision::FallbackNoModel);
        assert_eq!(
            baseline.ranked.iter().map(|r| r.id).collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(0)]
        );
        assert_eq!(baseline.ranked[0].score.to_bits(), 0.5f64.to_bits());

        // 默认全关：与无分级时逐比特一致（人工置顶仍在首位）。
        let default_rollout = RankFusion::baseline().with_rollout(LongTermMemoryRollout::default());
        let unchanged = default_rollout.rank(req);
        assert_eq!(unchanged.ranked, baseline.ranked);

        // 打开词级后普通候选被抬高，但人工置顶仍由 Placement 保护。
        let enabled = RankFusion::baseline().with_rollout(LongTermMemoryRollout::word_only());
        let ranked = enabled.rank(req);
        assert_eq!(ranked.decision, FusionDecision::FallbackNoModel);
        assert_eq!(ranked.ranked[0].id, CandidateId(1));
        assert_eq!(ranked.ranked[1].id, CandidateId(0));
        assert!(ranked.ranked[1].score > baseline.ranked[1].score);

        // 没有内存时分级开关不产生任何收益。
        let unavailable = enabled.rank(request(&pool, &context, None));
        assert_eq!(unavailable.ranked, baseline.ranked);

        // 置顶候选本身也拿到同一套有界收益，但仍不能越过置顶优先级。
        let pinned_only = CandidatePool::with_candidates(PoolRevision(1), [pinned]);
        let pinned_ranked =
            enabled.rank(request(&pinned_only, &context, None).with_memory_available(true));
        assert_eq!(pinned_ranked.ranked[0].id, CandidateId(0));
    }

    /// 显式 rollout 必须与旧「clone.with_rollout」参考逐位一致:
    /// 完整树、缺批/不完整批回退、profile、开关交错,且共享融合器不被改写。
    #[test]
    fn explicit_rollout_matches_configured_clone_on_every_path() {
        let mut first = candidate("甲", 1.0);
        first.personal.long_term_word_gain = 1.25;
        first.personal.long_term_transition_gain = 0.75;
        first.personal.constructed_phrase_gain = 0.5;
        let mut second = candidate("乙", 1.1);
        second.personal.long_term_word_gain = 0.25;
        second.personal.long_term_transition_gain = 1.5;
        second.personal.constructed_phrase_gain = 1.0;
        let mut third = candidate("丙", 0.9);
        third.personal.long_term_word_gain = 2.0;
        third.personal.long_term_transition_gain = 0.5;
        third.personal.constructed_phrase_gain = 2.0;
        let pool = CandidatePool::with_candidates(PoolRevision(1), [first, second, third]);
        let context = SurroundingContext::default();
        let complete = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.4)),
                (CandidateId(2), confidence(0.2)),
            ],
            CompletionStatus::Complete,
        );
        let partial = batch(
            vec![(CandidateId(0), confidence(0.9))],
            CompletionStatus::PartialBudget,
        );
        let requests = [
            (
                "complete_tree",
                request(&pool, &context, Some(&complete)).with_memory_available(true),
            ),
            (
                "missing_batch",
                request(&pool, &context, None).with_memory_available(true),
            ),
            (
                "partial_batch",
                request(&pool, &context, Some(&partial)).with_memory_available(true),
            ),
        ];
        let rollouts = [
            LongTermMemoryRollout::default(),
            LongTermMemoryRollout::word_only(),
            LongTermMemoryRollout::full_local(),
            LongTermMemoryRollout::default(),
            LongTermMemoryRollout::word_only(),
        ];

        let configured = RankFusion::with_model(
            FastRanker::baseline(),
            neural_model(100, 0.5),
            Calibrator::identity(),
        )
        .unwrap();
        // 生产形态:融合器自身保持默认关闭,引擎按帧显式传入。
        assert_eq!(configured.rollout(), LongTermMemoryRollout::default());

        for (label, req) in requests {
            for rollout in rollouts {
                let reference = configured.clone().with_rollout(rollout).rank(req);
                let actual = configured.rank_with_rollout(req, rollout);
                assert_eq!(actual, reference, "{label} with {rollout:?}");
                assert_eq!(
                    configured.rollout(),
                    LongTermMemoryRollout::default(),
                    "共享融合器不得被逐帧开关改写"
                );

                let (reference_profiled, reference_timings) =
                    configured.clone().with_rollout(rollout).rank_profiled(req);
                let (actual_profiled, actual_timings) =
                    configured.rank_profiled_with_rollout(req, rollout);
                assert_eq!(
                    actual_profiled, reference_profiled,
                    "profile {label} with {rollout:?}"
                );
                assert_eq!(actual_timings.is_some(), reference_timings.is_some());
                assert_eq!(actual_timings.is_some(), reference_profiled.is_applied());

                // 旧 API 仍然只看自身配置,绝不吃到刚才显式传入的开关。
                assert_eq!(
                    configured.rank(req),
                    configured
                        .clone()
                        .with_rollout(LongTermMemoryRollout::default())
                        .rank(req)
                );
            }
        }

        // 同一份非零长期证据必须在两条路径上都真正生效。
        let complete_request = requests[0].1;
        let off = configured.rank_with_rollout(complete_request, LongTermMemoryRollout::default());
        let on =
            configured.rank_with_rollout(complete_request, LongTermMemoryRollout::full_local());
        assert_eq!(on.decision, FusionDecision::Applied);
        assert_ne!(on, off, "非零长期证据必须改变完整树路径的结果");
        assert!(
            on.ranked.iter().any(|ranked| {
                off.ranked
                    .iter()
                    .find(|other| other.id == ranked.id)
                    .is_some_and(|other| ranked.score > other.score)
            }),
            "启用后至少有一名候选得到正收益: {on:?} vs {off:?}"
        );
        let missing_request = requests[1].1;
        let missing_off =
            configured.rank_with_rollout(missing_request, LongTermMemoryRollout::default());
        let missing_on =
            configured.rank_with_rollout(missing_request, LongTermMemoryRollout::full_local());
        assert_eq!(missing_on.decision, FusionDecision::FallbackNoBatch);
        assert_ne!(missing_on, missing_off, "缺批回退也必须按显式开关叠加");

        // 反向交错:融合器自身开着,显式传入关闭时必须真的关闭。
        let enabled_object = configured
            .clone()
            .with_rollout(LongTermMemoryRollout::full_local());
        for (label, req) in requests {
            for explicit in [
                LongTermMemoryRollout::default(),
                LongTermMemoryRollout::word_only(),
                LongTermMemoryRollout::full_local(),
            ] {
                let reference = enabled_object.clone().with_rollout(explicit).rank(req);
                let actual = enabled_object.rank_with_rollout(req, explicit);
                assert_eq!(
                    actual, reference,
                    "enabled object {label} with {explicit:?}"
                );
                assert_eq!(
                    enabled_object.rollout(),
                    LongTermMemoryRollout::full_local(),
                    "共享融合器的配置必须原样保留"
                );
            }
        }
    }

    fn bidirectional_with_ratios(logit: f64, known_ratio: f32, bidir_ratio: f32) -> ModelEvidence {
        let probability = 1.0 / (1.0 + (-logit).exp());
        ModelEvidence {
            bidirectional_logit: Some(logit),
            confidence: Some(probability as f32),
            intent_logits: Some([0.0, 0.0, 0.0, 0.0]),
            known_ratio,
            bidirectional_known_ratio: Some(bidir_ratio),
            ..ModelEvidence::default()
        }
    }

    #[test]
    fn schema_v3_group_relative_features_handle_extreme_logits_and_ties() {
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [
                candidate("甲", 1.0),
                candidate("乙", 2.0),
                candidate("丙", 0.5),
            ],
        );
        let context = SurroundingContext::default();
        let batch = batch(
            vec![
                (CandidateId(0), bidirectional_with_ratios(1000.0, 0.2, 0.8)),
                (CandidateId(1), bidirectional_with_ratios(1000.0, 0.4, 0.8)),
                (CandidateId(2), bidirectional_with_ratios(-1000.0, 0.6, 0.8)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::baseline().with_bidirectional_calibrator(Calibrator::identity());
        let request = request(&pool, &context, Some(&batch));
        let features = fusion.extract_batch_features(&request, &batch);
        let get = |id: usize, feature: Feature| {
            features
                .iter()
                .find(|(candidate, _)| *candidate == CandidateId(id as u32))
                .and_then(|(_, vector)| vector.get(feature))
        };

        for id in 0..3 {
            for feature in [
                Feature::FusionBidirectionalScored,
                Feature::FusionAnyNeuralScored,
                Feature::FusionBidirectionalKnownRatio,
                Feature::FusionBidirectionalDeltaMax,
                Feature::FusionBidirectionalDeltaBaseLeader,
                Feature::FusionBidirectionalRank,
                Feature::FusionBidirectionalTop12Gap,
                Feature::FusionBidirectionalLogShare,
                Feature::FusionBidirectionalZScore,
                Feature::FusionBidirectionalCoverage,
                Feature::FusionWholeBidirectionalDeltaMax,
                Feature::FusionWholeBidirectionalRank,
                Feature::FusionWholeCompetitionGap,
            ] {
                let value = get(id, feature)
                    .unwrap_or_else(|| panic!("candidate {id} missing {}", feature.name()));
                assert!(value.is_finite(), "{} is {value}", feature.name());
            }
        }
        // 103 来自双向独立覆盖率(纯双向证据),134 同值。
        assert_eq!(get(0, Feature::FusionNeuralKnownRatio), Some(0.8));
        assert_eq!(get(0, Feature::FusionBidirectionalKnownRatio), Some(0.8));
        // 同 logit 按基础分降序:乙(2.0) 第 1,甲(1.0) 第 2,丙 第 3。
        assert_eq!(get(1, Feature::FusionBidirectionalRank), Some(1.0));
        assert_eq!(get(0, Feature::FusionBidirectionalRank), Some(2.0));
        assert_eq!(get(2, Feature::FusionBidirectionalRank), Some(3.0));
        assert_eq!(get(0, Feature::FusionBidirectionalTop12Gap), Some(0.0));
        assert_eq!(get(0, Feature::FusionBidirectionalDeltaMax), Some(0.0));
        assert_eq!(get(2, Feature::FusionBidirectionalDeltaMax), Some(-2000.0));
        // base_leader 是基础分最高的乙,所以甲的 delta_base_leader=0。
        assert_eq!(
            get(0, Feature::FusionBidirectionalDeltaBaseLeader),
            Some(0.0)
        );
        assert_eq!(
            get(2, Feature::FusionBidirectionalDeltaBaseLeader),
            Some(-2000.0)
        );
        assert_eq!(get(0, Feature::FusionBidirectionalCoverage), Some(1.0));
        // 144 比较基础分:乙 0,甲 -1,丙 -1.5。
        assert_eq!(get(1, Feature::FusionWholeCompetitionGap), Some(0.0));
        assert_eq!(get(0, Feature::FusionWholeCompetitionGap), Some(-1.0));
        assert_eq!(get(2, Feature::FusionWholeCompetitionGap), Some(-1.5));
    }

    #[test]
    fn whole_competition_features_only_use_qualified_chinese_candidates() {
        let mut english = Candidate::new("hello", Source::EnglishDictionary);
        english.coverage = InputCoverage::whole(5, 5, 1);
        english.placement = Placement::Competitive;
        english.legacy_score = 10.0;
        let mut prefix = candidate("你", 5.0);
        prefix.coverage = InputCoverage::default();
        prefix.placement = Placement::Competitive;
        let chinese = candidate("你好", 2.0);
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [chinese, english.clone(), prefix.clone()],
        );
        let context = SurroundingContext::default();
        let joint_batch = batch(
            vec![
                (CandidateId(0), bidirectional_with_ratios(1.0, 1.0, 1.0)),
                (CandidateId(1), bidirectional_with_ratios(2.0, 1.0, 1.0)),
                (CandidateId(2), bidirectional_with_ratios(3.0, 1.0, 1.0)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::baseline().with_bidirectional_calibrator(Calibrator::identity());
        let features = fusion
            .extract_batch_features(&request(&pool, &context, Some(&joint_batch)), &joint_batch);
        let get = |id: usize, feature: Feature| {
            features
                .iter()
                .find(|(candidate, _)| *candidate == CandidateId(id as u32))
                .and_then(|(_, vector)| vector.get(feature))
        };
        // 只有中文 Whole 竞争者进入 142/143/144。
        assert_eq!(get(0, Feature::FusionWholeBidirectionalDeltaMax), Some(0.0));
        assert_eq!(get(0, Feature::FusionWholeBidirectionalRank), Some(1.0));
        assert_eq!(get(0, Feature::FusionWholeCompetitionGap), Some(0.0));
        for id in [1, 2] {
            assert_eq!(get(id, Feature::FusionWholeBidirectionalDeltaMax), None);
            assert_eq!(get(id, Feature::FusionWholeBidirectionalRank), None);
            assert_eq!(get(id, Feature::FusionWholeCompetitionGap), None);
        }
        // 全池组统计仍然覆盖所有有效双向候选。
        assert_eq!(get(1, Feature::FusionBidirectionalDeltaMax), Some(-1.0));
        assert_eq!(get(2, Feature::FusionBidirectionalRank), Some(1.0));

        // 完全没有中文 Whole 竞争者时,三个 whole 特征整体缺失。
        let english_only = CandidatePool::with_candidates(PoolRevision(2), [english, prefix]);
        let english_batch = batch(
            vec![
                (CandidateId(0), bidirectional_with_ratios(1.0, 1.0, 1.0)),
                (CandidateId(1), bidirectional_with_ratios(2.0, 1.0, 1.0)),
            ],
            CompletionStatus::Complete,
        );
        let features = fusion.extract_batch_features(
            &request(&english_only, &context, Some(&english_batch)),
            &english_batch,
        );
        for (_, vector) in &features {
            assert_eq!(vector.get(Feature::FusionWholeBidirectionalDeltaMax), None);
            assert_eq!(vector.get(Feature::FusionWholeBidirectionalRank), None);
            assert_eq!(vector.get(Feature::FusionWholeCompetitionGap), None);
        }
    }

    #[test]
    fn known_ratio_sources_are_separated_by_modality() {
        let context = SurroundingContext::default();
        let pool = CandidatePool::with_candidates(PoolRevision(1), [candidate("甲", 1.0)]);
        let fusion = RankFusion::baseline().with_bidirectional_calibrator(Calibrator::identity());
        let extract = |evidence: ModelEvidence| {
            let batch = batch(vec![(CandidateId(0), evidence)], CompletionStatus::Complete);
            let request = request(&pool, &context, Some(&batch));
            let features = fusion.extract_batch_features(&request, &batch);
            features[0].1.clone()
        };

        // 纯 AR:103 取 AR 覆盖率,134 缺失。
        let ar = extract(ModelEvidence {
            confidence: Some(0.5),
            known_ratio: 0.4,
            ..ModelEvidence::default()
        });
        assert_eq!(ar.get(Feature::FusionNeuralKnownRatio), Some(0.4));
        assert_eq!(ar.get(Feature::FusionBidirectionalKnownRatio), None);
        assert_eq!(ar.get(Feature::FusionBidirectionalScored), Some(0.0));
        assert_eq!(ar.get(Feature::FusionAnyNeuralScored), Some(1.0));

        // 纯双向:103 与 134 都取双向独立覆盖率。
        let bidir = extract(bidirectional_with_ratios(1.0, 0.2, 0.8));
        assert_eq!(bidir.get(Feature::FusionNeuralKnownRatio), Some(0.8));
        assert_eq!(bidir.get(Feature::FusionBidirectionalKnownRatio), Some(0.8));
        assert_eq!(bidir.get(Feature::FusionBidirectionalScored), Some(1.0));
        assert_eq!(bidir.get(Feature::FusionAnyNeuralScored), Some(1.0));

        // 双模型同时存在:103 保持 AR,134 取双向独立字段。
        let both = extract(ModelEvidence {
            candidate_logp_sum: Some(-1.0),
            candidate_tokens: 1,
            known_ratio: 0.3,
            bidirectional_logit: Some(1.0),
            bidirectional_known_ratio: Some(0.7),
            confidence: Some(0.5),
            ..ModelEvidence::default()
        });
        assert_eq!(both.get(Feature::FusionNeuralKnownRatio), Some(0.3));
        assert_eq!(both.get(Feature::FusionBidirectionalKnownRatio), Some(0.7));
        assert_eq!(both.get(Feature::FusionBidirectionalScored), Some(1.0));
        assert_eq!(both.get(Feature::FusionAnyNeuralScored), Some(1.0));
    }

    #[test]
    fn single_bidirectional_candidate_keeps_relative_features_well_defined() {
        let pool = CandidatePool::with_candidates(PoolRevision(1), [candidate("甲", 1.0)]);
        let context = SurroundingContext::default();
        let batch = batch(
            vec![(CandidateId(0), bidirectional(2.0))],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::baseline().with_bidirectional_calibrator(Calibrator::identity());
        let features = fusion
            .extract_batch_features(&request(&pool, &context, Some(&batch)), &batch)
            .remove(0)
            .1;
        assert_eq!(
            features.get(Feature::FusionBidirectionalDeltaMax),
            Some(0.0)
        );
        assert_eq!(
            features.get(Feature::FusionBidirectionalLogShare),
            Some(0.0)
        );
        assert_eq!(features.get(Feature::FusionBidirectionalRank), Some(1.0));
        assert_eq!(features.get(Feature::FusionBidirectionalTop12Gap), None);
        assert_eq!(features.get(Feature::FusionBidirectionalZScore), None);
        assert_eq!(
            features.get(Feature::FusionBidirectionalCoverage),
            Some(1.0)
        );
    }

    #[test]
    fn unified_extraction_matches_for_ar_bidir_and_joint_modalities() {
        let pool = pool();
        let context = SurroundingContext::default();
        let ar_only = batch(
            vec![
                (CandidateId(0), confidence(0.9)),
                (CandidateId(1), confidence(0.1)),
            ],
            CompletionStatus::Complete,
        );
        let bidir_only = batch(
            vec![
                (CandidateId(0), bidirectional(2.0)),
                (CandidateId(1), bidirectional(-2.0)),
            ],
            CompletionStatus::Complete,
        );
        let joint = batch(
            vec![
                (
                    CandidateId(0),
                    ModelEvidence {
                        confidence: Some(0.9),
                        candidate_logp_sum: Some(-1.0),
                        candidate_tokens: 1,
                        bidirectional_logit: Some(2.0),
                        bidirectional_known_ratio: Some(0.8),
                        known_ratio: 0.4,
                        ..ModelEvidence::default()
                    },
                ),
                (
                    CandidateId(1),
                    ModelEvidence {
                        confidence: Some(0.1),
                        candidate_logp_sum: Some(-3.0),
                        candidate_tokens: 1,
                        bidirectional_logit: Some(-2.0),
                        bidirectional_known_ratio: Some(0.6),
                        known_ratio: 0.2,
                        ..ModelEvidence::default()
                    },
                ),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::baseline().with_bidirectional_calibrator(Calibrator::identity());
        for batch in [&ar_only, &bidir_only, &joint] {
            let request = request(&pool, &context, Some(batch));
            let exported = fusion.extract_batch_features(&request, batch);
            let (online, gains) = fusion.extract_batch_features_with_gains(&request, batch);
            assert_eq!(exported.len(), online.len());
            assert_eq!(gains.len(), online.len());
            for ((export_id, export), (online_id, online)) in exported.iter().zip(online.iter()) {
                assert_eq!(export_id, online_id);
                assert_eq!(export.schema_version(), online.schema_version());
                for feature in Feature::ALL {
                    assert_eq!(
                        export.is_present(feature),
                        online.is_present(feature),
                        "mask mismatch for {}",
                        feature.name()
                    );
                    if let (Some(left), Some(right)) = (export.get(feature), online.get(feature)) {
                        assert!(
                            (left - right).abs() <= 1e-5,
                            "value mismatch for {}: {left} vs {right}",
                            feature.name()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn neural_residual_alpha_one_lambda_zero_matches_bare_bidirectional_gain() {
        let pool = pool();
        let context = SurroundingContext::default();
        let params = crate::fast_rank::NeuralResidualParams {
            alpha: 1.0,
            lambda: 0.0,
            clamp: 4.0,
        };
        let model = TreeEnsemble::from_trees_neural_residual(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::leaf(0.0),
            ])],
            1,
            crate::features::MAX_FEATURES as u16,
            params,
        )
        .unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), bidirectional(2.0)),
                (CandidateId(1), bidirectional(-2.0)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
            .unwrap()
            .with_bidirectional_calibrator(Calibrator::identity());
        let ranked = fusion.rank(request(&pool, &context, Some(&batch)));
        let gain = |logit: f64| {
            bidirectional(logit)
                .bidirectional_gain(&Calibrator::identity())
                .unwrap()
        };
        let score_of = |id: CandidateId| {
            ranked
                .ranked
                .iter()
                .find(|ranked| ranked.id == id)
                .unwrap()
                .score
        };
        // 候选 0 基础分 1.0,候选 1 基础分 2.0。
        assert_eq!(
            score_of(CandidateId(0)).to_bits(),
            (1.0 + gain(2.0)).to_bits()
        );
        assert_eq!(
            score_of(CandidateId(1)).to_bits(),
            (2.0 + gain(-2.0)).to_bits()
        );
    }

    #[test]
    fn neural_residual_combines_gain_and_clamped_tree_residual() {
        let pool = pool();
        let context = SurroundingContext::default();
        let params = crate::fast_rank::NeuralResidualParams {
            alpha: 0.75,
            lambda: 0.5,
            clamp: 2.0,
        };
        // 基础分 <=1.5 走左叶 -100,>1.5 走右叶 +100;两边都会被 clamp 到 ±2。
        let model = TreeEnsemble::from_trees_neural_residual(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::internal(98, 1.5, true, 1, 2),
                crate::fast_rank::TreeNode::leaf(-100.0),
                crate::fast_rank::TreeNode::leaf(100.0),
            ])],
            1,
            crate::features::MAX_FEATURES as u16,
            params,
        )
        .unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), bidirectional(2.0)),
                (CandidateId(1), bidirectional(-2.0)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
            .unwrap()
            .with_bidirectional_calibrator(Calibrator::identity());
        let ranked = fusion.rank(request(&pool, &context, Some(&batch)));
        let gain = |logit: f64| {
            bidirectional(logit)
                .bidirectional_gain(&Calibrator::identity())
                .unwrap()
        };
        let score_of = |id: CandidateId| {
            ranked
                .ranked
                .iter()
                .find(|ranked| ranked.id == id)
                .unwrap()
                .score
        };
        assert_eq!(
            score_of(CandidateId(0)).to_bits(),
            (1.0 + 0.75 * gain(2.0) + 0.5 * -2.0).to_bits()
        );
        assert_eq!(
            score_of(CandidateId(1)).to_bits(),
            (2.0 + 0.75 * gain(-2.0) + 0.5 * 2.0).to_bits()
        );
    }

    #[test]
    fn neural_residual_never_fabricates_gain_for_unscored_candidates() {
        let pool = pool();
        let context = SurroundingContext::default();
        let params = crate::fast_rank::NeuralResidualParams {
            alpha: 1.0,
            lambda: 0.5,
            clamp: 2.0,
        };
        let model = TreeEnsemble::from_trees_neural_residual(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::leaf(1.0),
            ])],
            1,
            crate::features::MAX_FEATURES as u16,
            params,
        )
        .unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), ModelEvidence::unscored(1.0)),
                (CandidateId(1), bidirectional(2.0)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
            .unwrap()
            .with_bidirectional_calibrator(Calibrator::identity());
        let ranked = fusion.rank(request(&pool, &context, Some(&batch)));
        let score_of = |id: CandidateId| {
            ranked
                .ranked
                .iter()
                .find(|ranked| ranked.id == id)
                .unwrap()
                .score
        };
        // 未评分候选只有 base + 0.5 * 1.0。
        assert_eq!(score_of(CandidateId(0)), 1.0 + 0.5);
        // 已评分候选 = base + G_B + 0.5。
        let gain = bidirectional(2.0)
            .bidirectional_gain(&Calibrator::identity())
            .unwrap();
        assert_eq!(
            score_of(CandidateId(1)).to_bits(),
            (2.0 + gain + 0.5).to_bits()
        );
    }

    #[test]
    fn residual_fusion_sees_independent_bidirectional_features_over_base_score() {
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [candidate("低", 1.0), candidate("高", 2.0)],
        );
        let context = SurroundingContext::default();
        // 在独立双向增益特征(131)上分裂:<= 0.0 给 -0.5 残差,> 0.0 给 +2.5 残差。
        let model = TreeEnsemble::from_trees_residual(
            vec![crate::fast_rank::DecisionTree::new(vec![
                crate::fast_rank::TreeNode::internal(131, 0.0, true, 1, 2),
                crate::fast_rank::TreeNode::leaf(-0.5),
                crate::fast_rank::TreeNode::leaf(2.5),
            ])],
            1,
            crate::features::MAX_FEATURES as u16,
        )
        .unwrap();
        let batch = batch(
            vec![
                (CandidateId(0), bidirectional(2.0)),
                (CandidateId(1), bidirectional(-2.0)),
            ],
            CompletionStatus::Complete,
        );
        let fusion = RankFusion::with_model(
            FastRanker::baseline(),
            model.clone(),
            Calibrator::isotonic([CalibrationPoint::new(0.0, 0.0)]).unwrap(),
        )
        .unwrap()
        .with_bidirectional_calibrator(Calibrator::identity());
        let ranked = fusion.rank(request(&pool, &context, Some(&batch)));
        assert_eq!(ranked.decision, FusionDecision::Applied);
        // 低基础分 1.0 + 2.5 = 3.5 反超 高基础分 2.0 - 0.5 = 1.5;不重复叠加 bidirectional_gain。
        assert_eq!(ranked.ranked[0].id, CandidateId(0));
        assert_eq!(ranked.ranked[0].score, 3.5);
        assert_eq!(ranked.ranked[1].id, CandidateId(1));
        assert_eq!(ranked.ranked[1].score, 1.5);

        // 更换 AR 校准器不得影响双向特征结果。
        let other_ar =
            RankFusion::with_model(FastRanker::baseline(), model, Calibrator::identity())
                .unwrap()
                .with_bidirectional_calibrator(Calibrator::identity());
        assert_eq!(
            other_ar.rank(request(&pool, &context, Some(&batch))).ranked,
            ranked.ranked
        );
    }
}
