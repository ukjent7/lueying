//! 候选重算与动作候选注入。任何组合变化后的唯一重算入口在这里。
//!
//! 与 `input`、`state` 等分文件只是职责边界:`Engine` 的 inherent impl,
//! 共享 crate 根里的私有字段。跨文件调用的方法显式标为 `pub(crate)`。

use super::*;
use crate::decoder::dedup_equivalent;
use crate::input_frame::{
    CancelToken, DraftAbort, EnhancedPageDraft, ImmutableBasePage, InputFrame, MaterializedPage,
    PageTrace, SealContextToken,
};
use crate::perf;
use crate::publication::{FramePipeline, PendingRankingFrame, PendingRankingFrameData};
use lueying_ranking::{
    CandidateId, CandidatePool, CompletionStatus, ContextReliability, FrameIdentity,
    FusionDecision, FusionRequest, PER_TOKEN_GAIN_CLAMP, PoolRevision, PublishPolicy, RankFusion,
    RankedCandidate, ScoreBatch, SurroundingContext,
};

/// 同一触发词下用户选了这么多次字面原文后,不再注入动作候选。
/// 计数借用户词库的同键负分,按周衰减,用户改选动作候选即可回落。
const ACTION_SUPPRESS: u32 = 2;

/// 一批神经评分证据从接入到发布的完整诊断结果。
///
/// 这是 [`Engine::apply_score_batch_with_report`] 的返回值。发布决策仍然只有
/// 一条执行代码,本结构只是把那条代码路过的每个判断记录下来:评测据此把
/// 「池内可达 / 准入可达 / 发布后可达」「融合是否真的应用」「为什么没应用」
/// 分开统计,不再用发布率反推融合是否执行。
///
/// 不派生 `Eq`:模型错误详情里可能带着非有限浮点,`Eq` 的自反性在那里并不成立。
#[derive(Debug, Clone, PartialEq)]
pub struct ScoreBatchApplyReport {
    /// 这一帧是否落地(帧被接受且唯一发布器返回成功)。
    pub applied: bool,
    /// 批次是否通过帧/池校验;`false` 表示模型证据被整批丢弃。
    pub batch_accepted: bool,
    /// 批次自报的完成度;没有可用批次时为 `None`。
    pub completion_status: Option<CompletionStatus>,
    /// 融合器给出的决策;没走 [`RankFusion::rank`] 时为 `None`。
    pub fusion_decision: Option<FusionDecision>,
    /// 融合树是否真的参与了排序。
    pub tree_applied: bool,
    /// 没有应用融合时的明确原因;应用了就是 `None`。
    pub fallback_reason: Option<String>,
    /// 发布器之前的第一名:排序结果第一条,没有排序时是基础分首位。
    pub pre_publish_top1: Option<String>,
    /// 发布之后屏幕上的第一名。
    pub published_top1: Option<String>,
}

/// 一次 [`Engine::apply_score_batch_with_report`] 的分项耗时(毫秒)。
///
/// 只由基准诊断入口 [`Engine::apply_score_batch_with_report_profiled`] 填充;
/// 生产入口不读时钟,字段保持默认值。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ApplyStageTimings {
    /// 融合模型真的参与时的分项耗时;未应用融合时为 `None`。
    pub fusion: Option<lueying_ranking::fusion::FusionStageTimings>,
    /// 唯一发布器(`finalize_recompute`)的墙钟时间。
    pub placement_publish_ms: f64,
}

/// 帧内基础分最高的候选文本;没有池时为 `None`。
///
/// 同分按 `CandidateId` 升序,与发布器的稳定排序口径一致。
fn base_top1(frame: &PendingRankingFrame) -> Option<String> {
    frame
        .pool
        .iter()
        .max_by(|left, right| {
            left.legacy_score
                .total_cmp(&right.legacy_score)
                .then_with(|| right.id.cmp(&left.id))
        })
        .map(|candidate| candidate.text.clone())
}

/// 融合与排序阶段的纯读产物。
///
/// 只装已经算好的分数、决策与诊断原因,不含任何引擎引用:因此可以安全地
/// 跨过锁边界交给落位阶段,而锁内不需要再跑模型或重新排序。
struct FusionPlan {
    /// 没有可用增强:走基础页(无模型)物化。
    base_page: bool,
    /// 融合器给出的决策;没走融合器时为 `None`。
    decision: Option<FusionDecision>,
    /// 按 `CandidateId` 覆盖的最终分数(已排好序)。
    scores: Vec<(CandidateId, f64)>,
    /// 发布器之前的第一名。
    pre_publish_top1: Option<String>,
    /// 批次是否通过帧门禁。
    batch_accepted: bool,
    /// 批次自报的完成度。
    completion_status: Option<CompletionStatus>,
    /// 融合树是否真的参与排序。
    tree_applied: bool,
    /// 没有应用融合时的明确原因。
    fallback_reason: Option<String>,
    /// 追踪记录;关闭追踪时为 `None`。
    trace: Option<PageTrace>,
}

/// 只复制策略值，不保留引擎、词库或模型引用。
#[derive(Clone, Copy)]
pub struct FrozenFusion {
    rollout: LongTermMemoryRollout,
    scope: lueying_ranking::ScopeCategory,
    memory_available: bool,
}

impl FrozenFusion {
    /// 锁外融合只接受本次准入计划的完整、有序回包。
    pub fn scores(
        &self,
        frame: &PendingRankingFrame,
        batch: &ScoreBatch,
        model_revision: u64,
        ids: &[CandidateId],
        fusion: &RankFusion,
    ) -> Option<Vec<(CandidateId, f64)>> {
        if !frame.accepts_batch(batch)
            || batch.model_revision != model_revision
            || model_revision == 0
            || batch.completion_status != CompletionStatus::Complete
            || !batch.scores.iter().map(|(id, _)| id).eq(ids.iter())
        {
            return None;
        }
        let (ranked, _) = self.rank::<false>(
            frame,
            Some(batch),
            fusion,
            &mut ApplyStageTimings::default(),
        );
        Self::checked_scores(frame, ranked)
    }

    /// 没有 AR 批次时仅使用已加载的快树。
    pub fn fast_scores(
        &self,
        frame: &PendingRankingFrame,
        fusion: &RankFusion,
    ) -> Option<Vec<(CandidateId, f64)>> {
        if !fusion.fast_ranker().has_model() || frame.context.private {
            return None;
        }
        let (ranked, _) =
            self.rank::<false>(frame, None, fusion, &mut ApplyStageTimings::default());
        Self::checked_scores(frame, ranked)
    }

    fn checked_scores(
        frame: &PendingRankingFrame,
        ranked: Vec<RankedCandidate>,
    ) -> Option<Vec<(CandidateId, f64)>> {
        let mut seen = vec![false; frame.pool.len()];
        if ranked.len() != seen.len()
            || ranked.iter().any(|item| {
                !item.score.is_finite()
                    || frame.pool.get(item.id).is_none()
                    || std::mem::replace(&mut seen[item.id.index()], true)
            })
        {
            return None;
        }
        Some(
            ranked
                .into_iter()
                .map(|item| (item.id, item.score))
                .collect(),
        )
    }

    fn rank<const PROFILE: bool>(
        &self,
        frame: &PendingRankingFrame,
        valid_batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
        timings: &mut ApplyStageTimings,
    ) -> (Vec<RankedCandidate>, Option<FusionDecision>) {
        let rollout = self.rollout;
        let request = FusionRequest {
            pool: &frame.pool,
            context: &frame.context,
            intent: frame.policy.intent,
            scope: self.scope,
            context_reliability: ContextReliability::classify(&frame.context),
            memory_available: self.memory_available,
            frame_identity: frame.identity,
            scores: valid_batch,
        };
        // 走了融合器就保留完整决策,诊断才能说清「没应用」是哪一条原因。
        let (ranked, decision) = if valid_batch.is_none() || fusion.has_model() {
            let started = perf::Phase::start();
            let ranking = if PROFILE {
                let (ranking, stages) = fusion.rank_profiled_with_rollout(request, rollout);
                timings.fusion = stages;
                ranking
            } else {
                fusion.rank_with_rollout(request, rollout)
            };
            started.done_stage(perf::STAGE_FUSION);
            (ranking.ranked, Some(ranking.decision))
        } else {
            let started = perf::Phase::start();
            let ranked = deterministic_neural_scores(&request, fusion, rollout);
            started.done_stage(perf::STAGE_FUSION);
            (ranked, None)
        };
        (ranked, decision)
    }
}

impl Engine {
    pub fn freeze_fusion(&self) -> FrozenFusion {
        let memory = self.memory_view();
        FrozenFusion {
            rollout: self.long_term_rollout,
            scope: memory_scope(&memory),
            memory_available: memory.new_memory_enabled(),
        }
    }
}

impl Engine {
    /// 重算候选与音节切分。任何组合变化后必须调用。
    ///
    /// 这就是「准备 + 空评分批次 + 发布」的旧入口:没有模型时两条路必须
    /// 逐位一致。模型路径应先拿 [`Self::prepare_recompute`] 的帧评分,再调
    /// [`Self::finalize_recompute`],不得先发布一次再覆盖。
    pub(crate) fn recompute(&mut self) {
        let _ = self.recompute_without_scores();
    }

    /// 「准备 + 空评分批次 + 发布」的唯一实现;`recompute` 与 Bench 对照入口共用。
    fn recompute_without_scores(&mut self) -> bool {
        let Some(frame) = self.prepare_recompute() else {
            return false;
        };
        let started = perf::Phase::start();
        let applied = self.finalize_recompute(frame, None);
        started.done_stage(perf::STAGE_BASE_PUBLISH);
        applied
    }

    /// 评测专用:与生产无模型路径逐字节同一个 [`Self::recompute_without_scores`]。
    ///
    /// 只在 `bench-api` 下编译;生产构建没有这个方法,也没有第二条决策链。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn bench_recompute(&mut self) -> bool {
        self.recompute_without_scores()
    }

    /// 重算的第一阶段:解码、模块召回、去重与原始候选池。
    ///
    /// 本阶段**不发布**:候选表、隐藏名单与输入帧都留在返回的
    /// [`PendingRankingFrame`] 里,模型因此能看到未经展示预算裁剪的完整池。
    /// 调用方必须随后调用 [`Self::finalize_recompute`];没有组合时返回 `None`。
    pub(crate) fn prepare_recompute(&mut self) -> Option<PendingRankingFrame> {
        self.bump_revision();
        self.rank_frame = None;
        self.right_context_used = false;
        self.hl = 0;
        self.page = 0;
        let mut trace = self.trace.take();
        if self.comp.is_none() {
            self.cands.clear();
            self.hidden.clear();
            self.hidden_reasons.clear();
            self.frame = None;
            self.trace = trace;
            return None;
        }
        let context = self.context.clone();
        let surrounding = self.surrounding.clone();
        let right = surrounding.right_text().map(str::to_owned);
        let right_active = surrounding.has_right_text();
        // 已确认空右文不触发 LYCL 右词搭配,但会触发条件模型的半权句末分。
        let right_empty_known = surrounding.has_right() && !right_active;
        let raw = self
            .comp
            .as_ref()
            .map(|comp| comp.raw.clone())
            .unwrap_or_default();
        // 形码方案:候选直接来自码表,不进词图、模块链与动作候选。
        let started = perf::Phase::start();
        let codes = self.scheme.code_candidates(&raw);
        started.done_stage(perf::STAGE_SCHEME_EXPAND);
        if !codes.is_empty() {
            let started = perf::Phase::start();
            let built = crate::code::build(codes, raw.len());
            started.done_stage(perf::STAGE_CANDIDATE_CONSTRUCTION);
            // 码输入不分音节:整串算一段,退格与 Ctrl+左右按整段走。
            if let Some(comp) = self.comp.as_mut() {
                comp.seg_spans = vec![(0, raw.len())];
            }
            let mut frame = crate::input_frame::InputFrame::opaque(
                &raw,
                self.scheme.manifest().id,
                &surrounding,
                PoolRevision(self.rev),
            );
            let started = perf::Phase::start();
            let pool = crate::candidate_pool::adapt_pool(&built.cands, &frame.view());
            started.done_stage(perf::STAGE_POOL_ADAPT);
            frame.inherit_policy_epoch(self.frame.as_ref());
            let pending = self.pending_frame(
                frame,
                pool,
                built.cands,
                surrounding,
                context,
                PublishPolicy::default(),
                Vec::new(),
                FramePipeline::Opaque,
            );
            self.trace = trace;
            return Some(pending);
        }
        // 方案把击键展开成规范全拼;词图只认展开后的串,候选区间再映射回击键。
        let started = perf::Phase::start();
        let expansion = self.scheme.expand(&raw);
        started.done_stage(perf::STAGE_SCHEME_EXPAND);
        let quick_trigger = self.modules.raw_trigger(&expansion.query);
        // 音节图只在这里建一次:英文判断、解码与纠错共用;输入证据只留结论。
        let started = perf::Phase::start();
        let lattice = crate::channel::analyze(&expansion.query, &self.cfg.fuzzy, !quick_trigger);
        started.done_stage(perf::STAGE_SYLLABLE_GRAPH);
        let started = perf::Phase::start();
        let mut frame = crate::input_frame::InputFrame::analyze(
            &lattice,
            crate::input_frame::FrameInput {
                raw: &raw,
                query: &expansion.query,
                scheme: self.scheme.manifest().id,
                raw_at: &expansion.raw_at,
                raw_to_query: &expansion.raw_to_query,
                context: &surrounding,
                revision: lueying_ranking::PoolRevision(self.rev),
                quick_trigger,
            },
        );
        started.done_stage(perf::STAGE_SYLLABLE_GRAPH);
        // 个人数据只经这一个闸门读取:私密/未知或显式关闭暴露时这里是空词库,
        // 解码、置顶、原串记忆、模糊组习惯与模块看到的都是零个人命中。
        let user_shared = self.effective_user_for_read();
        let user = user_shared.read().unwrap_or_else(|p| p.into_inner());
        let mut built = query::build(query::BuildArgs {
            dict: &self.dict,
            user: &user,
            fuzzy: &self.cfg.fuzzy,
            gram: self.gram.as_deref(),
            charts: &mut self.charts,
            context: &context,
            right: right.as_deref(),
            previous: self.last_word.as_deref(),
            raw: &expansion.query,
            keystrokes: &raw,
            lattice: &lattice,
            quick_trigger,
            trace: trace.as_mut(),
            word_mask: self.word_mask.as_deref(),
        });
        let started = perf::Phase::start();
        remap_to_keystrokes(&mut built.cands, &expansion, raw.len());
        apply_aux(&mut built.cands, &expansion, raw.len());
        if let Some(anchor) = &self.last_commit {
            anchor.promote_attested(&self.dict, &mut built.cands);
        }
        let now = self.now.unwrap_or_else(CivilTime::now_utc);
        insert_address(&mut built.cands, &raw);
        apply_pin(&mut built.cands, &user, &expansion, &raw);
        started.done_stage(perf::STAGE_CANDIDATE_CONSTRUCTION);
        // 内置与宿主模块在核心候选、地址与置顶之后运行:快捷输入、短语、
        // 联想、表情、英文混输、简繁转换按注册顺序增删改候选。默认空注册表
        // 不进这个分支。
        if !self.modules.is_empty() {
            let module_ctx = module::CandidateContext {
                raw: &raw,
                query: &expansion.query,
                scheme: self.scheme.manifest().id,
                quick_trigger: self.modules.raw_trigger(&raw),
                context: &context,
                host: &self.host,
                now,
                previous: self.last_word.as_deref(),
                user: &user,
                english_user: (self.learning && self.can_expose_personal()).then_some(&*user),
            };
            let started = perf::Phase::start();
            self.modules.candidates(&module_ctx, &mut built.cands);
            started.done_stage(perf::STAGE_MODULES);
        }
        // 真正中英混合路径:中文词段与英文跨度在同一输入串上竞争。候选按
        // 自己的统一分数并入召回表(不固定前插),是否上前排仍由唯一发布器
        // 统一仲裁;整句硬预算不扩大。
        if !quick_trigger {
            let english_user = (self.learning && self.can_expose_personal()).then_some(&*user);
            let started = perf::Phase::start();
            let mixed = crate::mixed_decode::recall(&crate::mixed_decode::MixedInput {
                raw: &raw,
                query: &expansion.query,
                raw_to_query: &expansion.raw_to_query,
                segments: &expansion.segments,
                dict: self.dict.as_ref(),
                user: &user,
                english_user,
            });
            merge_by_score(&mut built.cands, mixed);
            started.done_stage(perf::STAGE_MIXED);
        }
        // 动作候选:触发词整串完全匹配时把命令放进候选;默认不进首位,
        // 字面原文候选补在这一步,空格仍照旧上屏文字。
        if let Some(action) = self.action.clone() {
            let started = perf::Phase::start();
            inject_action(&mut built.cands, &action, &raw, &user);
            started.done_stage(perf::STAGE_CANDIDATE_CONSTRUCTION);
        }
        drop(user);
        let started = perf::Phase::start();
        dedup_equivalent(&mut built.cands);
        started.done_stage(perf::STAGE_DEDUP);
        let started = perf::Phase::start();
        self.recall_recent_pick(&mut built.cands);
        // 召回完成:T13 在这里把旧个人分拆成真实分量,并按需装配只读索引
        // 影子证据。默认关闭新记忆时只做每候选两次哈希查询,不读索引、
        // 不改分,候选与分数保持基线逐位一致。
        let memory = self.memory_view();
        crate::personalization::attach(
            &mut built.cands,
            &memory,
            &crate::personalization::PersonalQuery {
                keystrokes: &raw,
                query: &expansion.query,
                previous: self.last_word.as_deref(),
            },
        );
        started.done_stage(perf::STAGE_PERSONALIZATION);
        // 召回阶段结束:先建立候选池与输入信号,再由唯一发布器决定展示名单。
        let started = perf::Phase::start();
        let pool = crate::candidate_pool::adapt_pool(&built.cands, &frame.view());
        frame.observe_pool(&pool);
        started.done_stage(perf::STAGE_POOL_ADAPT);
        self.right_context_used = if right_active {
            self.gram.is_some()
        } else {
            // 只有条件模型会把已确认空右文变成半权 END;`Unknown` 永远不计。
            right_empty_known
                && self
                    .gram
                    .as_ref()
                    .is_some_and(|gram| gram.conditional().is_some())
        };
        let policy = crate::publication::publish_policy(&context, &frame, &pool);
        let segment_fallback = expansion.segments.clone();
        frame.inherit_policy_epoch(self.frame.as_ref());
        let pending = self.pending_frame(
            frame,
            pool,
            built.cands,
            surrounding,
            context,
            policy,
            segment_fallback,
            FramePipeline::Publisher,
        );
        // 追踪器留在引擎上:帧被丢弃也不会让诊断静默失效;发布记录在
        // `finalize_recompute` 里写,仍然只有一次。
        self.trace = trace;
        Some(pending)
    }

    /// 重算的第二阶段:把发布前帧交给唯一发布器。
    ///
    /// `model_scores` 是按 [`CandidateId`] 覆盖基础分的评分批次;`None` 或空
    /// 批次就是无模型路径(与拆分前的 `recompute` 逐位一致)。
    ///
    /// 帧过期、隐私代次变化、用户已翻页/移动高亮或组合已经换掉时返回
    /// `false`,当前候选表与隐藏名单一条都不动。返回 `true` 表示已经发布一次。
    ///
    /// 本入口是**同步直连**路径(没有异步评分边界):物化与落位在同一次调用
    /// 里先后完成,顺序仍然是「先物化、后 O(1) 落位」。异步路径必须用
    /// [`Self::build_enhanced_draft`] + [`Self::apply_sealed_page`] 把物化挪到
    /// 锁外。
    pub(crate) fn finalize_recompute(
        &mut self,
        frame: PendingRankingFrame,
        model_scores: Option<&[(CandidateId, f64)]>,
    ) -> bool {
        if !self.accepts_frame(&frame) {
            return false;
        }
        let page = self.materialize_page(&frame, model_scores);
        self.apply_sealed_page(page);
        true
    }

    /// 锁外物化:融合后的分数已经就绪,在这里完成唯一发布器的预算、剪枝、
    /// 排序与候选克隆。
    ///
    /// 只读引擎(`&self`),不改任何引擎字段:即使中途 panic 或任务被取消,
    /// 引擎内已冻结的基础页与内部状态一条都不变。返回的
    /// [`MaterializedPage`] 交给 [`Self::apply_sealed_page`] 做 O(1) 落位。
    ///
    /// `model_scores` 为 `None` 就是基础页(无模型)物化:分级长期收益只在
    /// 这一支叠加,模型批次自带自己的长期证据,同一份收益不会加两次。
    pub fn materialize_page(
        &self,
        frame: &PendingRankingFrame,
        model_scores: Option<&[(CandidateId, f64)]>,
    ) -> MaterializedPage {
        let staged = model_scores
            .is_none()
            .then(|| {
                crate::personalization::long_term_scores(self, &frame.pool, &frame.base_scores)
            })
            .flatten();
        let effective_scores = model_scores.or(staged.as_deref());
        crate::input_frame::materialize_frame(
            frame,
            effective_scores,
            self.page_token(frame),
            model_scores.is_some(),
            None,
            false,
        )
    }

    /// 不可变基础页的锁外物化(无模型路径)。
    ///
    /// 与 `finalize_recompute(frame, None)` 逐位相同,只是不碰引擎:基础页
    /// 因此可以在任意时刻、任意线程上物化,失败或 panic 都不会污染引擎。
    pub fn materialize_base_page(&self, base: &ImmutableBasePage) -> MaterializedPage {
        let mut page = self.materialize_page(&base.frame(), None);
        page.token = base.token();
        if let Some(frame) = page.installed_frame.take() {
            page.installed_frame = Some(frame.with_seal(crate::input_frame::PageSealStamp {
                token: base.token(),
                enhanced: false,
            }));
        }
        page
    }

    /// 固定数 `mem::swap` 落位:把锁外物化好的页换到可见位置,返回旧页。
    ///
    /// 本函数不做分配、不克隆候选、不重新排序、不取任何锁,也不析构旧候选:
    /// 旧名单、旧帧与旧音节切分全部装进 [`RetiredPage`] 返回。调用方应在
    /// **释放页锁之后**再让返回值析构,这样旧页的深释放不会进入临界区。
    ///
    /// 输入证据副本、索引与只读视图都已在物化阶段预建好,这里只移动。
    pub fn install_prepared<P>(&mut self, prepared: P) -> crate::input_frame::RetiredPage
    where
        P: crate::input_frame::IntoPreparedPage,
    {
        let (page, unused) = prepared.into_prepared_parts();
        debug_assert_eq!(
            page.frame.engine_revision, self.rev,
            "落位页必须属于当前输入代次"
        );
        let token = page.token;
        let enhanced = page.enhanced;
        let MaterializedPage {
            candidates,
            hidden,
            hidden_reasons,
            frame,
            segment_spans,
            installed_frame,
            ..
        } = page;
        let installed_frame = installed_frame.unwrap_or_else(|| {
            // 旧测试/旧适配页可能没有预建副本;只在这一条兼容路径上复制。
            frame
                .input_frame
                .clone()
                .with_seal(crate::input_frame::PageSealStamp { token, enhanced })
        });
        let mut retired = crate::input_frame::RetiredPage::default();
        retired.unused = unused;
        // 固定数交换:候选、隐藏、理由、输入证据、已发布帧。
        std::mem::swap(&mut self.cands, &mut retired.candidates);
        std::mem::swap(&mut self.hidden, &mut retired.hidden);
        std::mem::swap(&mut self.hidden_reasons, &mut retired.hidden_reasons);
        std::mem::swap(&mut self.frame, &mut retired.input_frame);
        std::mem::swap(&mut self.rank_frame, &mut retired.rank_frame);
        self.cands = candidates;
        self.hidden = hidden;
        self.hidden_reasons = hidden_reasons;
        self.frame = Some(installed_frame);
        self.rank_frame = Some(frame);
        if let Some(mut spans) = segment_spans {
            if let Some(comp) = self.comp.as_mut() {
                std::mem::swap(&mut comp.seg_spans, &mut spans);
                retired.segment_spans = Some(spans);
            } else {
                retired.segment_spans = Some(spans);
            }
        }
        // 候选换了一批:页号与高亮回到第一条。
        self.hl = 0;
        self.page = 0;
        retired
    }

    /// 旧同步入口:固定数落位后把追踪写进当前诊断器。
    ///
    /// 追踪写入不是落位语义的一部分;新异步路径应直接调用
    /// [`Self::install_prepared`],并把返回的 [`crate::input_frame::RetiredPage`]
    /// 放到锁外析构。
    pub fn apply_sealed_page(&mut self, page: MaterializedPage) -> bool {
        let pipeline = page.pipeline;
        let mut page = page;
        let trace = page.trace.take();
        let retired = self.install_prepared(page);
        self.apply_page_trace(trace, pipeline);
        drop(retired);
        true
    }

    /// 把预建的追踪记录写进诊断器。只在追踪开启时执行,关闭时零分配。
    fn apply_page_trace(&mut self, trace: Option<PageTrace>, pipeline: FramePipeline) {
        let mut tracer = self.trace.take();
        if let Some(t) = tracer.as_mut() {
            if let Some((texts, compared, order)) = trace.and_then(|record| record.model_decision) {
                t.model_decision(&texts, &compared, &order, &[]);
            }
            match pipeline {
                FramePipeline::Opaque => {
                    t.stage(crate::trace::TraceStage::Publication, &self.cands);
                }
                FramePipeline::Publisher => {
                    t.published(&self.cands);
                    t.publication_hidden(&self.cands, &self.hidden, &self.hidden_reasons);
                }
            }
        }
        self.trace = tracer;
    }

    /// 读当前页动作的全身份;R15S 据此构造 v6 动作表。
    ///
    /// 已落位页优先读 [`crate::input_frame::PageSealStamp`],因此实例号、
    /// 请求序号与可见代都是封口时的精确值。旧同步基础页没有显式令牌时退回
    /// 引擎活代次(实例/序号/可见代为 0),页内容与动作仍然完整。
    pub fn current_page_identity(&self) -> Option<crate::input_frame::CurrentPageIdentity> {
        let frame = self.frame.as_ref()?;
        let stamp = frame.seal_stamp().or_else(|| {
            self.rank_frame
                .as_ref()
                .and_then(|frame| frame.input_frame.seal_stamp())
        });
        let generations = stamp
            .map(|stamp| stamp.token.generations())
            .unwrap_or_else(|| self.seal_generations());
        let actions = crate::input_frame::page_entries(&self.cands);
        Some(crate::input_frame::CurrentPageIdentity {
            token: stamp.map(|stamp| stamp.token),
            generations,
            page_id: if generations.visible_gen != 0 {
                generations.visible_gen
            } else {
                generations.input_gen
            },
            action_version: generations.input_gen,
            page: self.page,
            page_size: self.cfg.page_size,
            highlight: self.hl,
            candidate_count: actions.len(),
            hidden_count: self.hidden.len(),
            enhanced: stamp.is_some_and(|stamp| stamp.enhanced),
            sealed: stamp.is_some(),
            actions,
        })
    }

    /// [`Self::current_page_identity`] 的别名。
    pub fn page_action_identity(&self) -> Option<crate::input_frame::CurrentPageIdentity> {
        self.current_page_identity()
    }

    /// [`Self::current_page_identity`] 的只读入口别名。
    pub fn read_current_page_identity(&self) -> Option<crate::input_frame::CurrentPageIdentity> {
        self.current_page_identity()
    }

    /// 当前页的精确动作表。
    pub fn current_page_actions(&self) -> Vec<crate::input_frame::PageEntry> {
        crate::input_frame::page_entries(&self.cands)
    }

    /// 当前落位页的令牌;旧同步基础页没有显式令牌时为 `None`。
    pub fn install_page_token(&self) -> Option<SealContextToken> {
        self.frame
            .as_ref()
            .and_then(|frame| frame.seal_stamp())
            .or_else(|| {
                self.rank_frame
                    .as_ref()
                    .and_then(|frame| frame.input_frame.seal_stamp())
            })
            .map(|stamp| stamp.token)
    }

    /// 锁外增强草案:融合、排序与发布页物化全部在这里完成,只读引擎。
    ///
    /// 这是异步评分路径的唯一构建入口。返回 `Ok(draft)` 时草案已经物化完毕,
    /// 等最后一次锁内终检;返回 `Err(reason)` 时调用方按基础页封口。
    ///
    /// `cancel` 在构建前、融合前后与物化之后都检查:新键到达后旧键的无用功
    /// 立刻停下,不会把整池候选再融合一遍。
    pub fn build_enhanced_draft(
        &self,
        base: &ImmutableBasePage,
        batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
        cancel: &CancelToken,
    ) -> Result<EnhancedPageDraft, DraftAbort> {
        let frame = base.frame();
        if !self.accepts_frame(&frame) {
            return Err(DraftAbort::StaleFrame);
        }
        cancel.check().map_err(|_| DraftAbort::Cancelled)?;
        let mut timings = ApplyStageTimings::default();
        let Some(plan) = self.plan_score_batch::<false>(&frame, batch, fusion, &mut timings) else {
            return Err(DraftAbort::StaleFrame);
        };
        if plan.base_page {
            return Err(if batch.is_some() {
                DraftAbort::BatchRejected
            } else {
                DraftAbort::NoUsableBatch
            });
        }
        if plan.scores.is_empty() {
            return Err(DraftAbort::EmptyPage);
        }
        cancel.check().map_err(|_| DraftAbort::Cancelled)?;
        let mut page = self.materialize_page(&frame, Some(&plan.scores));
        cancel.check().map_err(|_| DraftAbort::Cancelled)?;
        // 草案页带着基础页那一份令牌:七项代次与截止线都来自同一帧。
        page.token = base.token();
        if let Some(installed) = page.installed_frame.take() {
            page.installed_frame = Some(installed.with_seal(crate::input_frame::PageSealStamp {
                token: base.token(),
                enhanced: true,
            }));
        }
        page.trace = plan.trace;
        Ok(EnhancedPageDraft::new(page))
    }

    /// 冻结一次请求的输入,供完全脱离引擎的锁外草案使用。
    ///
    /// 基础页分级长期收益在这里一次算好;追踪开关只拍一个布尔值。返回的
    /// [`crate::input_frame::FrozenInput`] 持有自己的帧句柄与令牌,不借用
    /// `self`。
    pub fn freeze_for_seal(
        &self,
        frame: &PendingRankingFrame,
        token: SealContextToken,
    ) -> crate::input_frame::FrozenInput {
        let staged =
            crate::personalization::long_term_scores(self, &frame.pool, &frame.base_scores);
        crate::input_frame::FrozenInput::freeze(frame.clone(), token)
            .with_base_scores(staged)
            .with_trace(self.trace.is_some())
    }

    /// 冻结当前已发布帧;没有当前帧或版本已经推进时返回 `None`。
    pub fn freeze_current_for_seal(
        &self,
        token: SealContextToken,
    ) -> Option<crate::input_frame::FrozenInput> {
        let frame = self.rank_frame.as_ref()?;
        if frame.engine_revision != self.rev {
            return None;
        }
        Some(self.freeze_for_seal(frame, token))
    }

    /// 不借活引擎的草案入口:与 [`crate::input_frame::FrozenInput::build_draft`]
    /// 同一实现。
    pub fn build_draft<F>(
        frozen: F,
        scores: Option<&[(CandidateId, f64)]>,
        cancel: &CancelToken,
    ) -> Result<crate::input_frame::PreparedPage, DraftAbort>
    where
        F: std::borrow::Borrow<crate::input_frame::FrozenInput>,
    {
        frozen.borrow().build_draft(scores, cancel)
    }

    /// 生产入口:准备发布前的原始候选池帧(唯一排序发布链的第一段)。
    ///
    /// 帧里装的是唯一发布器**之前**的完整召回池:没有整句预算、家族预算与
    /// 展示截断。本方法不发布任何东西;候选表、隐藏名单、页号与高亮全部
    /// 保持原样。隐私门控已经在召回阶段生效,这里不再也不会绕过它。
    ///
    /// 当前版本恰好是上一次重算刚发布的版本时直接复制那一帧:模型路径因此
    /// **不重新解码**,只付一次浅拷贝。帧已经过期时重新准备一帧。
    pub fn prepare_ranking_frame(&mut self) -> Option<PendingRankingFrame> {
        if let Some(frame) = self.rank_frame.as_ref()
            && frame.engine_revision == self.rev
        {
            let started = perf::Phase::start();
            let cloned = frame.clone();
            started.done_stage(perf::STAGE_FRAME_FETCH);
            return Some(cloned);
        }
        self.prepare_recompute()
    }

    /// 基准专用:读取最近一次已发布/待发布的帧做事件后审计。
    ///
    /// 必须在测时墙钟结束后调用;不复制帧,不参与生产决策。
    #[cfg(any(test, feature = "bench-api"))]
    #[doc(hidden)]
    pub fn bench_rank_frame(&self) -> Option<&PendingRankingFrame> {
        self.rank_frame.as_ref()
    }

    /// 生产入口:把一批评分证据经唯一发布器落地(唯一排序发布链的第二段)。
    ///
    /// 顺序固定为「准入后的纯评分 → 融合排序 → 唯一发布」:
    ///
    /// * 帧过期(引擎版本、池版本、原始串、隐私代次任一不符,或用户已翻页、
    ///   移动高亮)时返回 `false`,一条候选都不动。
    /// * 批次缺失、为空或不属于本帧(帧/池版本、隐私代次、ID、浮点异常)时
    ///   回退到无模型路径,与拆分前的逐位结果一致。
    /// * 批次可用且已加载 `rank-fusion-v1.bin` 时直接走 [`RankFusion::rank`];
    ///   还没有融合模型时用确定性、有界、尊重人工置顶与长期记忆分级的纯
    ///   评分融合(见 [`deterministic_neural_scores`])。
    /// * 两条路最后都只调用一次 [`Self::finalize_recompute`];整句预算(5 条)、
    ///   家族预算与人工置顶保护全在发布器里,不在别处补分层。
    pub fn apply_score_batch(
        &mut self,
        frame: PendingRankingFrame,
        batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
    ) -> bool {
        self.apply_score_batch_with_report(frame, batch, fusion)
            .applied
    }

    /// 生产入口的诊断版本:与 [`Self::apply_score_batch`] 共用同一条执行代码。
    ///
    /// 发布决策、冻结条件与回退顺序逐位相同,只是把沿途每个判断记进
    /// [`ScoreBatchApplyReport`]:批次是否被接受、融合树是否真的参与排序、
    /// 没参与时的明确原因,以及发布前后的第一名。评测因此不再用发布率反推
    /// 融合是否执行,也不会把「批次不完整」误读成「融合没有收益」。
    pub fn apply_score_batch_with_report(
        &mut self,
        frame: PendingRankingFrame,
        batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
    ) -> ScoreBatchApplyReport {
        self.apply_score_batch_impl::<false>(
            frame,
            batch,
            fusion,
            &mut ApplyStageTimings::default(),
        )
    }

    /// 与 [`Self::apply_score_batch_with_report`] 逐位相同,并额外返回分项耗时。
    ///
    /// 只给基准诊断使用;排序、回退与发布决策共用同一段代码
    /// ([`Self::apply_score_batch_impl`]),因此报告里的顺序与生产完全一致。
    #[cfg(any(test, feature = "bench-api"))]
    #[doc(hidden)]
    pub fn apply_score_batch_with_report_profiled(
        &mut self,
        frame: PendingRankingFrame,
        batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
    ) -> (ScoreBatchApplyReport, ApplyStageTimings) {
        let mut timings = ApplyStageTimings::default();
        let report = self.apply_score_batch_impl::<true>(frame, batch, fusion, &mut timings);
        (report, timings)
    }

    fn apply_score_batch_impl<const PROFILE: bool>(
        &mut self,
        frame: PendingRankingFrame,
        batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
        timings: &mut ApplyStageTimings,
    ) -> ScoreBatchApplyReport {
        let Some(mut plan) = self.plan_score_batch::<PROFILE>(&frame, batch, fusion, timings)
        else {
            return ScoreBatchApplyReport {
                applied: false,
                batch_accepted: false,
                completion_status: None,
                fusion_decision: None,
                tree_applied: false,
                fallback_reason: Some("stale_frame".to_owned()),
                pre_publish_top1: None,
                published_top1: None,
            };
        };
        let publish_start = PROFILE.then(std::time::Instant::now);
        let started = perf::Phase::start();
        // 先物化、后 O(1) 落位:与异步路径同一段代码,只是没有锁外等待。
        // 与拆分前逐位一致:没有可用增强、或融合没有产出名单,都走无模型
        // 基础页物化(分级长期收益只在这一支叠加一次)。
        let mut page = if plan.base_page || plan.scores.is_empty() {
            self.materialize_page(&frame, None)
        } else {
            self.materialize_page(&frame, Some(&plan.scores))
        };
        page.trace = plan.trace.take();
        self.apply_sealed_page(page);
        started.done_stage(perf::STAGE_FINAL_PUBLISH);
        if PROFILE {
            timings.placement_publish_ms = publish_start
                .map(|start| start.elapsed().as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
        }
        ScoreBatchApplyReport {
            applied: true,
            batch_accepted: plan.batch_accepted,
            completion_status: plan.completion_status,
            tree_applied: plan.tree_applied,
            fallback_reason: plan.fallback_reason.clone(),
            fusion_decision: plan.decision,
            pre_publish_top1: plan.pre_publish_top1,
            published_top1: self.published_top1(),
        }
    }

    /// 融合与排序的纯读阶段:只看帧与批次,不改任何引擎字段。
    ///
    /// 返回 `None` 表示帧已经过期(调用方必须一条都不动);返回的计划里
    /// `base_page` 为真表示没有可用增强(没有批次也没有快速模型),两条路
    /// 都在这里定下报告要用的原因码,落位阶段不再重新判断。
    fn plan_score_batch<const PROFILE: bool>(
        &self,
        frame: &PendingRankingFrame,
        batch: Option<&ScoreBatch>,
        fusion: &RankFusion,
        timings: &mut ApplyStageTimings,
    ) -> Option<FusionPlan> {
        if !self.accepts_frame(frame) {
            return None;
        }
        let valid_batch = batch.filter(|batch| frame.accepts_batch(batch));
        // 没有可用批次、也没有第一级快速模型:回无模型路径,与拆分前逐位一致。
        if valid_batch.is_none() && !fusion.fast_ranker().has_model() {
            return Some(FusionPlan {
                base_page: true,
                decision: None,
                scores: Vec::new(),
                pre_publish_top1: base_top1(frame),
                batch_accepted: false,
                completion_status: None,
                tree_applied: false,
                fallback_reason: Some(
                    if batch.is_some() {
                        "invalid_or_empty_batch"
                    } else {
                        "no_batch_baseline"
                    }
                    .to_owned(),
                ),
                trace: None,
            });
        }
        let (ranked, decision) =
            self.freeze_fusion()
                .rank::<PROFILE>(frame, valid_batch, fusion, timings);
        // 模型看过的窗口与融合后的顺序记进同一套追踪阶段;开关没开时不执行。
        // 追踪器本身是引擎状态,这里只暂存记录,落位时才写进追踪器。
        let trace = self.trace.is_some().then(|| {
            let texts: Vec<String> = frame.pool.iter().map(|c| c.text.clone()).collect();
            let compared: Vec<usize> = valid_batch
                .map(|batch| batch.scores.iter().map(|(id, _)| id.index()).collect())
                .unwrap_or_default();
            let order: Vec<usize> = ranked.iter().map(|ranked| ranked.id.index()).collect();
            (texts, compared, order)
        });
        let pre_publish_top1 = ranked
            .first()
            .and_then(|ranked| frame.pool.get(ranked.id))
            .map(|candidate| candidate.text.clone())
            .or_else(|| base_top1(frame));
        let scores: Vec<(CandidateId, f64)> = ranked
            .into_iter()
            .map(|ranked| (ranked.id, ranked.score))
            .collect();
        Some(FusionPlan {
            base_page: false,
            tree_applied: decision.as_ref().is_some_and(FusionDecision::is_applied),
            fallback_reason: match decision.as_ref() {
                Some(decision) => decision.fallback_reason(),
                // 有合法批次、没有融合模型:走确定性纯评分融合,树从未参与。
                None => Some("deterministic_no_fusion_model".to_owned()),
            },
            decision,
            scores,
            pre_publish_top1,
            batch_accepted: valid_batch.is_some(),
            completion_status: valid_batch.map(|batch| batch.completion_status),
            trace: trace.map(|model_decision| PageTrace {
                model_decision: Some(model_decision),
            }),
        })
    }

    /// 一帧的引擎本地封口令牌(同步发布路径用;截止线远到不会触发)。
    fn page_token(&self, frame: &PendingRankingFrame) -> SealContextToken {
        let mut generations = self.seal_generations();
        // 帧可能属于更早的代次(直接发布路径允许同一帧重复落位);令牌必须
        // 描述帧自己那一代,才与 `apply_sealed_page` 的断言一致。
        generations.input_gen = frame.engine_revision;
        SealContextToken::engine_local(generations, std::time::Instant::now())
    }

    /// 发布之后屏幕上的第一名;诊断报告用。
    fn published_top1(&self) -> Option<String> {
        self.candidates().into_iter().next()
    }

    /// 帧是否仍然对应当前会话状态。任何一项不一致都表示帧已过期。
    fn accepts_frame(&self, frame: &PendingRankingFrame) -> bool {
        // 用户翻过页、挪过高亮或已经开始选择时,屏幕上那一版不能被换掉。
        if self.page != 0 || self.hl != 0 {
            return false;
        }
        let Some(comp) = self.comp.as_ref() else {
            return false;
        };
        frame.engine_revision == self.rev
            && frame.pool_revision == PoolRevision(self.rev)
            && frame.input_frame.revision == frame.pool_revision
            && frame.input_frame.raw == comp.raw
            && frame.privacy_generation == self.access.privacy_generation
    }

    /// 把召回结果钉进一帧。版本号、页大小与隐私代次在这里一次性读定。
    #[allow(clippy::too_many_arguments)]
    fn pending_frame(
        &self,
        input_frame: InputFrame,
        pool: CandidatePool,
        raw_candidates: Vec<Candidate>,
        context: SurroundingContext,
        left_context: String,
        policy: PublishPolicy,
        segment_fallback: Vec<(usize, usize)>,
        pipeline: FramePipeline,
    ) -> PendingRankingFrame {
        let base_scores: Vec<(CandidateId, f64)> = pool
            .iter()
            .map(|candidate| (candidate.id, candidate.legacy_score))
            .collect();
        let data = PendingRankingFrameData {
            input_frame,
            pool,
            raw_candidates,
            context,
            left_context,
            pool_revision: PoolRevision(self.rev),
            engine_revision: self.rev,
            memory_revision: self.memory_revision(),
            privacy_generation: self.access.privacy_generation,
            identity: FrameIdentity::new(
                PoolRevision(self.rev),
                self.rev,
                self.access.privacy_generation,
                self.identity.instance(),
            ),
            base_scores,
            policy,
            page_size: self.cfg.page_size,
            pipeline,
            adjacent_word: self.adjacent_word(),
            segment_fallback,
        };
        // 载荷只构造一次:之后从引擎仓库里取帧、评分、回传都是同一个 `Arc`。
        PendingRankingFrame::new(data)
    }
}

impl Engine {
    /// 近期选择是召回输入,不是发布后插队:命中时补一条带近期标记的候选,
    /// 首页暴露位置由唯一发布器按有限保留偏好安排(蓝图 13.6)。
    fn recall_recent_pick(&mut self, cands: &mut Vec<Candidate>) {
        if !self.learning || !self.can_expose_personal() {
            return;
        }
        let Some(comp) = self.comp.as_ref() else {
            return;
        };
        let user_shared = self.effective_user_for_read();
        let user = user_shared.read().unwrap_or_else(|p| p.into_inner());
        let Some(pick) = user.recent_pick(self.scheme.manifest().id, &comp.raw) else {
            return;
        };
        if self
            .word_mask
            .as_ref()
            .is_some_and(|mask| mask.contains(&pick.word))
        {
            return;
        }
        if let Some(existing) = cands.iter_mut().find(|cand| cand.matches_pick(pick)) {
            existing.recent_pick = true;
            return;
        }
        let level = user.level(&pick.key, &pick.word);
        let mut cand = crate::lexicon::recall_pick(&self.dict, pick, level);
        cand.recent_pick = true;
        cand.source = Some(lueying_ranking::Source::RecentPick);
        cands.push(cand);
    }
}

/// 没有融合模型时的确定性纯评分融合。
///
/// 只用三样已经存在的证据,不新增权重:
///
/// * 候选基础分(`Candidate::legacy_score`,旧排序分);
/// * [`ModelEvidence::candidate_mean_logp`](lueying_ranking::ModelEvidence::candidate_mean_logp)
///   的每 token 平均对数概率,与右文续写共用 [`PER_TOKEN_GAIN_CLAMP`] 这个
///   规格饱和界;
/// * [`ModelEvidence::right_continuation_gain`](lueying_ranking::ModelEvidence::right_continuation_gain)
///   的右文续写增益(已按 5B.2 每 token 饱和)。
///
/// 长期记忆只经 [`LongTermMemoryRollout::gain`] 分阶叠加,绝不读
/// `legacy_gain` / `index_memory_gain` 这类已经计过分的总额:同一份收益不
/// 会在这里被算第二次。缺失的分项就是没证据,加 0,不伪造中性分。
///
/// 排序交给 [`lueying_ranking::rank_by_placement`]:人工置顶先于一切分数,
/// 同分按候选 ID 稳定。整句与家族预算不在这里扩张,仍由唯一发布器决定。
fn deterministic_neural_scores(
    request: &FusionRequest<'_>,
    fusion: &RankFusion,
    rollout: LongTermMemoryRollout,
) -> Vec<RankedCandidate> {
    let Some(batch) = request.scores else {
        return Vec::new();
    };
    // 双向判别分只走融合器自带的独立校准器(规格 5.8)。AR 主体分与右文续写
    // 仍是原来的 AR 尺子;两者从不互相冒充。
    let bidirectional_calibrator = fusion.bidirectional_calibrator();
    let mut scores = Vec::with_capacity(request.pool.len());
    for candidate in request.pool.iter() {
        let base = if candidate.legacy_score.is_finite() {
            candidate.legacy_score
        } else {
            0.0
        };
        let mut score = base;
        if let Some(evidence) = batch.get(candidate.id) {
            if let Some(left) = evidence.candidate_mean_logp() {
                score += left.clamp(-PER_TOKEN_GAIN_CLAMP, PER_TOKEN_GAIN_CLAMP);
            }
            if let Some(right) = evidence.right_continuation_gain() {
                score += right;
            }
            if let Some(bidirectional) = evidence.bidirectional_gain(bidirectional_calibrator) {
                score += bidirectional;
            }
        }
        if request.memory_available {
            score += rollout.gain(&candidate.personal);
        }
        scores.push((candidate.id, score));
    }
    lueying_ranking::rank_by_placement(request.pool, scores)
}

/// 本帧实际可读的记忆作用域。关闭或无权暴露时是 `None`。
fn memory_scope(view: &crate::memory_view::MemoryView) -> lueying_ranking::ScopeCategory {
    use lueying_ranking::ScopeCategory;
    if !view.new_memory_enabled() {
        return ScopeCategory::None;
    }
    if view.domain_snapshot().is_some() {
        ScopeCategory::Domain
    } else {
        ScopeCategory::Global
    }
}

/// 把新召回候选按统一分数并入已有顺序,保留原候选的相对次序。
///
/// 混合跨度不是固定前插:它和中文候选一样只拿自己的分数;但也不能一律
/// 追加到页尾,否则发布器的整句硬预算会先被旧候选占满。
fn merge_by_score(cands: &mut Vec<Candidate>, extra: Vec<Candidate>) {
    for cand in extra {
        let at = cands
            .iter()
            .position(|existing| {
                !existing.pinned
                    && !existing.quick
                    && existing.action.is_none()
                    && existing.score < cand.score
            })
            .unwrap_or(cands.len());
        cands.insert(at, cand);
    }
}

/// 候选的 spans 目前指向查询串;换回用户实际敲的击键。
fn remap_to_keystrokes(cands: &mut [Candidate], expansion: &scheme::Expansion, raw_len: usize) {
    let base_len = expansion.aux_start.unwrap_or(raw_len);
    for cand in cands {
        for span in &mut cand.spans {
            *span = (
                expansion.raw_at.get(span.0).copied().unwrap_or(base_len),
                expansion.raw_at.get(span.1).copied().unwrap_or(base_len),
            );
        }
    }
}

/// 辅助码只对覆盖整个基础输入的候选生效:辅码段要随候选一起上屏。
/// `full` 是核心对「吃完整串」的判定,比按区间末尾比较更稳:
/// 末尾带隔音符或双拼末键不完整时,原始字节长度并不等于音节边界。
/// 只敲了分隔符还没敲辅码时,保留完整候选,别把 `` ` `` 留在组合里。
fn apply_aux(cands: &mut Vec<Candidate>, expansion: &scheme::Expansion, raw_len: usize) {
    match &expansion.filter {
        Some(filter) => {
            let mut fallback = cands.clone();
            fallback.retain(|cand| cand.full);
            cands.retain(|cand| cand.full && filter.matches(&cand.text));
            if cands.is_empty() {
                *cands = fallback;
            }
        }
        None if expansion.aux_start.is_some() => cands.retain(|cand| cand.full),
        None => return,
    }
    for cand in cands.iter_mut() {
        if let Some(span) = cand.spans.last_mut() {
            span.1 = raw_len;
        }
    }
}

/// 邮箱/网址候选排在「可信的整词」之后,但越过未打完的前缀和简拼
/// 硬拼出来的整句;日期/时间等快捷项由快捷模块在模块链里插入。
fn insert_address(cands: &mut Vec<Candidate>, raw: &str) {
    let address = address::candidates(raw);
    if address.is_empty() {
        return;
    }
    cands.retain(|cand| !address.iter().any(|a| a.text == cand.text));
    let keep_first = cands
        .first()
        .is_some_and(|cand| cand.full && !cand.sentence && (cand.trusted || cand.learned));
    let position = if keep_first { 1 } else { 0 };
    for cand in address.into_iter().rev() {
        let mut cand = cand;
        cand.source = Some(lueying_ranking::Source::Address);
        cand.quick_before_head = position == 0;
        cands.insert(position, cand);
    }
}

/// 置顶词:整个组合键下右键置顶过的词,直接放首位;重排与快捷项都让位。
/// 置顶槽按去掉隔音符的字母串索引;旧版本按原始击键存键,再查两次兼容。
fn apply_pin(
    cands: &mut Vec<Candidate>,
    user: &UserDict,
    expansion: &scheme::Expansion,
    raw: &str,
) {
    let pin_key = expansion.key.replace('\'', "");
    if let Some(word) = user
        .pinned(&pin_key)
        .or_else(|| user.pinned(&expansion.key))
        .or_else(|| user.pinned(raw))
        .filter(|word| !word.starts_with('!'))
    {
        cands.retain(|cand| cand.text != word);
        let mut cand = Candidate::whole(raw.len(), word.to_string(), 1.0e12);
        cand.pinned = true;
        cands.insert(0, cand);
    }
}

/// 把动作候选注入当前候选表。触发词必须与整串输入完全一致(隔音符不计);
/// 用户多次选字面原文后抑制。字面原文候选始终保留,空格照旧上屏文字。
fn inject_action(cands: &mut Vec<Candidate>, action: &Action, raw: &str, user: &UserDict) {
    let key = raw.replace('\'', "");
    if action.trigger != key {
        return;
    }
    let pin = format!("!{}", action.id);
    if user.literal_picks(&key, &pin) >= ACTION_SUPPRESS {
        return;
    }
    // 没有任何候选等于原文时补一条页尾字面候选:引擎与扩展都跳过了它,
    // 用户仍有不上屏、直接要字母的退路。
    if !cands.iter().any(|cand| cand.text == raw) {
        let mut literal = Candidate::whole(raw.len(), raw.to_string(), -1.0e12);
        literal.words.clear();
        literal.no_learn = true;
        literal.hint = Some("原文".to_string());
        literal.source = Some(lueying_ranking::Source::Literal);
        cands.push(literal);
    }
    let mut cand = Candidate::whole(raw.len(), action.title.clone(), 1.0e12);
    cand.words.clear();
    cand.no_learn = true;
    cand.hint = Some("命令".to_string());
    cand.action = Some(action.id.clone());
    if user.pinned(&key).is_some_and(|word| word == pin.as_str()) {
        cand.pinned = true;
        cands.insert(0, cand);
    } else {
        // 默认不进首位;没有其他候选时排页尾。
        let at = 1.min(cands.len());
        cands.insert(at, cand);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::phase0_tests::common;
    use crate::{Config, Engine, Key, PrivacyState};
    use lueying_dict::Dictionary;
    use lueying_ranking::{CompletionStatus, FusionDecision, ModelEvidence, ScoreBatch};

    /// 两条基础分相差不到两个证据档的候选;`尼` 排第二。
    fn tiny() -> Engine {
        let (dict, bad) = Dictionary::from_text("你\t1000\tni\n尼\t100\tni\n拟\t10\tni\n");
        assert_eq!(bad, 0);
        let mut engine = Engine::new(Arc::new(dict), Config::default());
        for ch in "ni".chars() {
            assert!(engine.process(Key::Letter(ch)).is_empty());
        }
        engine
    }

    fn batch(frame: &PendingRankingFrame, scores: Vec<(CandidateId, ModelEvidence)>) -> ScoreBatch {
        ScoreBatch {
            frame_identity: frame.frame_identity(),
            model_revision: 7,
            scores,
            completion_status: CompletionStatus::Complete,
        }
    }

    /// 把 `frame` 里除 `keep` 外的候选全体压到最低证据,`keep` 抬到最高。
    fn favor(frame: &PendingRankingFrame, keep: CandidateId) -> ScoreBatch {
        let scores = frame
            .pool
            .iter()
            .map(|candidate| {
                let evidence = if candidate.id == keep {
                    ModelEvidence::left_context(4.0, 1, 1.0)
                } else {
                    ModelEvidence::left_context(-4.0, 1, 1.0)
                };
                (candidate.id, evidence)
            })
            .collect();
        batch(frame, scores)
    }

    #[test]
    fn frozen_fast_scores_require_a_tree_and_a_public_frame() {
        use lueying_ranking::{DecisionTree, FastRanker, MAX_FEATURES, TreeEnsemble, TreeNode};
        let mut engine = tiny();
        let mut frame = engine.prepare_ranking_frame().unwrap();
        let frozen = engine.freeze_fusion();
        assert!(
            frozen
                .fast_scores(&frame, &RankFusion::baseline())
                .is_none()
        );
        let tree = TreeEnsemble::from_trees_residual(
            vec![DecisionTree::new(vec![TreeNode::leaf(0.5)])],
            1,
            MAX_FEATURES as u16,
        )
        .unwrap();
        let fusion = RankFusion::with_fast_ranker(FastRanker::with_model(tree).unwrap());
        let scores = frozen.fast_scores(&frame, &fusion).unwrap();
        assert_eq!(scores.len(), frame.pool.len());
        for (id, score) in scores {
            assert_eq!(score, frame.pool.get(id).unwrap().legacy_score + 0.5);
        }
        frame.data_mut().context.private = true;
        assert!(frozen.fast_scores(&frame, &fusion).is_none());
    }

    #[test]
    fn prepare_ranking_frame_never_publishes_or_re_decodes() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "wojintiantianqihenbucuo");
        let published = engine.candidates();
        let calls = crate::publication::publication_calls();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        assert_eq!(
            crate::publication::publication_calls(),
            calls,
            "准备帧不得调用唯一发布器"
        );
        assert_eq!(engine.candidates(), published, "准备帧不得改动候选表");
        assert!(!engine.hidden_candidates().is_empty());
        assert_eq!(frame.engine_revision, engine.revision());
        assert_eq!(frame.pool_revision, PoolRevision(engine.revision()));
        assert_eq!(frame.identity.pool_revision, frame.pool_revision);
        assert_eq!(frame.identity.engine_revision, frame.engine_revision);
        assert_eq!(frame.identity.privacy_generation, frame.privacy_generation);
        assert!(frame.len() >= published.len(), "帧装的是发布前的完整池");

        // 同一版本再要一次:走缓存,仍然只看不发布。
        let again = engine.prepare_ranking_frame().expect("有组合");
        assert_eq!(again.len(), frame.len());
        assert_eq!(again.base_scores, frame.base_scores);
        assert_eq!(engine.candidates(), published);
        assert_eq!(crate::publication::publication_calls(), calls);
    }

    /// 确定性无树路径只读显式传入的引擎开关,且不修改共享融合器。
    #[test]
    fn deterministic_scores_use_the_explicit_rollout_and_leave_fusion_untouched() {
        use lueying_ranking::{Candidate as RankingCandidate, InputCoverage, Source};

        fn learned(text: &str, score: f64, word: f64, transition: f64) -> RankingCandidate {
            let mut candidate = RankingCandidate::new(text, Source::Dictionary);
            candidate.coverage = InputCoverage::whole(text.len(), text.len(), 1);
            candidate.legacy_score = score;
            candidate.personal.long_term_word_gain = word;
            candidate.personal.long_term_transition_gain = transition;
            candidate
        }

        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [
                learned("甲", 1.0, 1.25, 0.75),
                learned("乙", 1.1, 0.25, 1.5),
                learned("丙", 0.9, 2.0, 0.5),
            ],
        );
        let context = SurroundingContext::default();
        let identity = FrameIdentity::new(PoolRevision(1), 9, 2, 5);
        let scores = pool
            .iter()
            .map(|candidate| (candidate.id, ModelEvidence::unscored(1.0)))
            .collect();
        let batch = ScoreBatch {
            frame_identity: identity,
            model_revision: 7,
            scores,
            completion_status: CompletionStatus::Complete,
        };
        let request =
            FusionRequest::new(&pool, &context, identity, Some(&batch)).with_memory_available(true);

        let authored = RankFusion::baseline();
        let explicit = LongTermMemoryRollout::word_only();
        let reference = deterministic_neural_scores(
            &request,
            &authored.clone().with_rollout(explicit),
            explicit,
        );
        let actual = deterministic_neural_scores(&request, &authored, explicit);
        assert_eq!(actual, reference);
        assert_eq!(authored.rollout(), LongTermMemoryRollout::default());

        let off =
            deterministic_neural_scores(&request, &authored, LongTermMemoryRollout::default());
        assert_ne!(actual, off, "非零长期证据必须改变确定性分数");
        assert!(actual.iter().any(|ranked| {
            off.iter()
                .find(|other| other.id == ranked.id)
                .is_some_and(|other| ranked.score > other.score)
        }));
        // 旧 API 读自身配置只在两者相等时等价,证明显式值没有被融合器字段反向覆盖。
        assert_eq!(
            off,
            deterministic_neural_scores(&request, &authored, authored.rollout())
        );
    }

    /// 生产入口按引擎配置传 rollout:融合器自身的开关既不生效也不被改写。
    /// 合成帧直接带非零长期证据,不依赖记忆索引与系统时钟。
    #[test]
    fn apply_score_batch_uses_engine_rollout_not_the_fusion_field() {
        fn frame_with_evidence(engine: &mut Engine) -> PendingRankingFrame {
            let mut raw = Vec::new();
            for (text, score, word_gain) in [("甲", 1.0, 0.1), ("乙", 1.1, 0.1), ("丙", 0.9, 5.0)]
            {
                let mut candidate = Candidate::whole(text.len(), text, score);
                candidate.words = vec![text.to_owned()];
                candidate.personal_evidence = Some(lueying_ranking::PersonalEvidence {
                    long_term_word_gain: word_gain,
                    ..lueying_ranking::PersonalEvidence::default()
                });
                raw.push(candidate);
            }
            let mut frame = engine.prepare_ranking_frame().expect("有组合");
            let view = frame.input_frame.view();
            let pool = crate::candidate_pool::adapt_pool(&raw, &view);
            let base_scores = pool
                .iter()
                .map(|candidate| (candidate.id, candidate.legacy_score))
                .collect();
            let data = frame.data_mut();
            data.raw_candidates = raw;
            data.pool = pool;
            data.base_scores = base_scores;
            frame
        }

        fn uniform_batch(frame: &PendingRankingFrame) -> ScoreBatch {
            batch(
                frame,
                frame
                    .pool
                    .iter()
                    .map(|candidate| (candidate.id, ModelEvidence::unscored(1.0)))
                    .collect(),
            )
        }

        fn publish_with(engine: &mut Engine, fusion: &RankFusion) -> (Vec<String>, Vec<String>) {
            let frame = frame_with_evidence(engine);
            let batch = uniform_batch(&frame);
            let ids: Vec<_> = batch.scores.iter().map(|(id, _)| *id).collect();
            let frozen = engine.freeze_fusion();
            let scores = frozen
                .scores(&frame, &batch, batch.model_revision, &ids, fusion)
                .unwrap();
            let sync = engine
                .plan_score_batch::<false>(
                    &frame,
                    Some(&batch),
                    fusion,
                    &mut ApplyStageTimings::default(),
                )
                .unwrap();
            let bits = |v: &[(CandidateId, f64)]| {
                v.iter()
                    .map(|(id, s)| (*id, s.to_bits()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(bits(&scores), bits(&sync.scores));
            assert!(frozen.scores(&frame, &batch, 0, &ids, fusion).is_none());
            assert!(
                frozen
                    .scores(&frame, &batch, batch.model_revision, &ids[1..], fusion)
                    .is_none()
            );
            let page = engine
                .freeze_for_seal(&frame, engine.page_token(&frame))
                .build_draft(Some(&scores), &CancelToken::new())
                .unwrap()
                .into_selected();
            assert!(engine.apply_score_batch(frame, Some(&batch), fusion));
            assert_eq!(
                page.page_identity(0, engine.cfg.page_size, 0).actions,
                engine.current_page_actions()
            );
            assert_eq!(page.hidden_reasons(), engine.hidden_reasons.as_slice());
            assert!(
                page.hidden()
                    .iter()
                    .map(|c| &c.text)
                    .eq(engine.hidden.iter().map(|c| &c.text))
            );
            let visible = engine.candidates().to_vec();
            let hidden = engine
                .hidden_candidates()
                .iter()
                .map(|candidate| candidate.text.clone())
                .collect();
            (visible, hidden)
        }

        let mut engine = tiny();
        assert_eq!(engine.long_term_rollout(), LongTermMemoryRollout::default());
        // 合成证据直接挂在候选上;记忆读取开关需要打开,长期收益才允许生效。
        engine.set_expose_new_memory(true);
        let fusion_on = RankFusion::baseline().with_rollout(LongTermMemoryRollout::word_only());
        // 引擎关闭 + 融合器字段打开:旧 clone 参考会把字段覆盖回关闭,
        // 新路径显式传引擎开关,必须与参考同为「不加收益」。
        let (cold, _) = publish_with(&mut engine, &fusion_on);
        assert_eq!(cold.first().map(String::as_str), Some("乙"));
        assert_eq!(fusion_on.rollout(), LongTermMemoryRollout::word_only());

        engine.set_long_term_rollout(LongTermMemoryRollout::word_only());
        let fusion_off = RankFusion::baseline();
        let (hot, _) = publish_with(&mut engine, &fusion_off);
        assert_eq!(hot.first().map(String::as_str), Some("丙"), "{hot:?}");
        assert_ne!(hot, cold);
        assert_eq!(fusion_off.rollout(), LongTermMemoryRollout::default());
    }

    #[test]
    fn apply_score_batch_publishes_the_fused_order_once() {
        let mut engine = tiny();
        assert_eq!(engine.candidates()[0], "你");
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let target = frame.pool.id_of("尼").expect("池里必须有尼");
        let batch = favor(&frame, target);
        let calls = crate::publication::publication_calls();
        assert!(engine.apply_score_batch(frame, Some(&batch), &RankFusion::baseline()));
        assert_eq!(
            crate::publication::publication_calls(),
            calls + 1,
            "模型路径也只能发布一次"
        );
        assert_eq!(engine.candidates()[0], "尼", "证据最好的候选上位");
        assert_eq!(engine.page(), 0);
        assert_eq!(engine.highlight(), 0);
    }

    /// 纯双向评分批次:四段输入 + 意图,没有任何 AR 对数概率。
    fn bidirectional_batch(
        frame: &PendingRankingFrame,
        model: &std::sync::Arc<lueying_rerank::BidirectionalModel>,
    ) -> (ScoreBatch, Vec<(CandidateId, f64)>) {
        let candidates: Vec<lueying_ranking::ScoreCandidate> = frame
            .pool
            .iter()
            .map(|candidate| {
                lueying_ranking::ScoreCandidate::new(candidate.id, candidate.text.clone())
            })
            .collect();
        let request =
            lueying_ranking::ScoreRequest::new(frame.identity, frame.context.clone(), candidates)
                .with_edit_intent(frame.context.edit_intent)
                .with_input_raw("ni")
                .with_budget(lueying_ranking::ScoreBudget {
                    allow_right_context: true,
                    ..lueying_ranking::ScoreBudget::default()
                });
        let mut scorer = lueying_rerank::BidirectionalScorer::new(Arc::clone(model), 11);
        let batch = scorer.score_request(&request);
        // 双向证据绝不冒充 AR:每个候选的两个累计对数概率都保持缺失。
        assert!(batch.scores.iter().all(|(_, evidence)| {
            evidence.candidate_logp_sum.is_none()
                && evidence.right_logp_sum.is_none()
                && evidence.bidirectional_logit.is_some()
        }));
        // 逐候选的确定性回退分:基础分 + 独立校准后的双向增益。
        let calibrator = lueying_ranking::Calibrator::identity();
        let expected: Vec<(CandidateId, f64)> = frame
            .pool
            .iter()
            .map(|candidate| {
                let base = candidate.legacy_score;
                let gain = batch
                    .get(candidate.id)
                    .and_then(|evidence| evidence.bidirectional_gain(&calibrator))
                    .unwrap_or(0.0);
                (candidate.id, base + gain)
            })
            .collect();
        (batch, expected)
    }

    /// 双向评分器的输出能走完「严格校验 → 融合回退 → 唯一发布器」闭环。
    #[test]
    fn a_bidirectional_batch_closes_the_loop_through_apply_score_batch() {
        // 模型必须认识本词典里的字,否则不会给出任何双向证据。
        let model = std::sync::Arc::new(lueying_rerank::BidirectionalModel::with_vocabulary(
            "你尼拟".chars(),
            32,
            48,
        ));
        let mut engine = tiny();
        assert_eq!(engine.candidates()[0], "你");
        let frame = engine.prepare_ranking_frame().expect("有组合");
        assert!(frame.len() >= 2, "帧里至少两条候选");
        let (batch, expected) = bidirectional_batch(&frame, &model);
        assert_eq!(
            batch.validate(&frame.identity, &frame.pool),
            Ok(()),
            "纯双向批次必须通过严格校验"
        );

        // 预期顺序:分值降序、同分按 ID,人工置顶永远在前。
        let text_of = |id: CandidateId| frame.pool.get(id).map(|c| c.text.clone()).unwrap();
        let mut ordered = expected.clone();
        ordered.sort_by(|a, b| {
            let pinned = |id: CandidateId| {
                matches!(
                    frame.pool.get(id).map(|c| c.placement),
                    Some(lueying_ranking::Placement::Pinned)
                )
            };
            pinned(b.0)
                .cmp(&pinned(a.0))
                .then_with(|| b.1.total_cmp(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        let expected_texts: Vec<String> = ordered.iter().map(|(id, _)| text_of(*id)).collect();

        let calls = crate::publication::publication_calls();
        assert!(engine.apply_score_batch(frame, Some(&batch), &RankFusion::baseline()));
        assert_eq!(
            crate::publication::publication_calls(),
            calls + 1,
            "双向路径也只能发布一次"
        );
        let published = engine.candidates();
        for (position, text) in expected_texts.iter().enumerate() {
            if position < published.len() {
                assert_eq!(&published[position], text, "第 {position} 位");
            }
        }
        assert_eq!(engine.page(), 0);
        assert_eq!(engine.highlight(), 0);
    }

    /// 没有双向 logit 的 AR 批次:换哪一个双向校准器,发布结果都逐位相同。
    #[test]
    fn an_ar_batch_ignores_the_bidirectional_calibrator_entirely() {
        fn publish_with(direction: Option<lueying_ranking::Calibrator>) -> Vec<String> {
            let mut engine = tiny();
            let frame = engine.prepare_ranking_frame().expect("有组合");
            let target = frame.pool.id_of("尼").expect("池里必须有尼");
            let batch = favor(&frame, target);
            let fusion = match direction {
                Some(calibrator) => {
                    RankFusion::baseline().with_bidirectional_calibrator(calibrator)
                }
                None => RankFusion::baseline(),
            };
            assert!(engine.apply_score_batch(frame, Some(&batch), &fusion));
            engine.candidates().to_vec()
        }
        let plain = publish_with(None);
        assert_eq!(plain[0], "尼", "AR 证据最好的候选上位");
        assert_eq!(
            plain,
            publish_with(Some(
                lueying_ranking::Calibrator::temperature(0.25).unwrap()
            ))
        );
        assert_eq!(
            plain,
            publish_with(Some(lueying_ranking::Calibrator::platt(4.0, -3.0).unwrap()))
        );
    }

    #[test]
    fn apply_score_batch_rejects_stale_or_frozen_frames() {
        let mut engine = tiny();
        let before = engine.candidates();

        // 隐私代次变了:旧帧一条都不许动。
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let batch = favor(&frame, frame.pool.id_of("尼").unwrap());
        engine.set_privacy_mode(PrivacyState::Private);
        assert!(!engine.apply_score_batch(frame, Some(&batch), &RankFusion::baseline()));
        assert_eq!(engine.candidates(), before);
        engine.set_privacy_mode(PrivacyState::Normal);

        // 用户翻页 / 移动高亮之后同样冻结。
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let batch = favor(&frame, frame.pool.id_of("尼").unwrap());
        engine.page = 1;
        assert!(!engine.apply_score_batch(frame, Some(&batch), &RankFusion::baseline()));
        assert_eq!(engine.candidates(), before);
        engine.page = 0;
        let frame = engine.prepare_ranking_frame().expect("有组合");
        engine.hl = 2;
        assert!(!engine.apply_score_batch(frame, None, &RankFusion::baseline()));
        assert_eq!(engine.candidates(), before);
        engine.hl = 0;

        // 版本推进:旧帧作废。
        let frame = engine.prepare_ranking_frame().expect("有组合");
        engine.bump_revision();
        assert!(!engine.apply_score_batch(frame, None, &RankFusion::baseline()));
        assert_eq!(engine.candidates(), before);
    }

    #[test]
    fn unusable_batches_fall_back_to_the_no_model_path_bit_for_bit() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "nihao");
        let baseline = engine.candidates();
        assert!(baseline.len() > 1);
        let empty = ScoreBatch {
            frame_identity: engine
                .prepare_ranking_frame()
                .expect("有组合")
                .frame_identity(),
            model_revision: 7,
            scores: Vec::new(),
            completion_status: CompletionStatus::Complete,
        };

        // 缺失、空批次、别人帧的批次、越界 ID:全部安全回退。
        let frame = engine.prepare_ranking_frame().expect("有组合");
        assert!(engine.apply_score_batch(frame, None, &RankFusion::baseline()));
        assert_eq!(engine.candidates(), baseline);

        let frame = engine.prepare_ranking_frame().expect("有组合");
        assert!(engine.apply_score_batch(frame, Some(&empty), &RankFusion::baseline()));
        assert_eq!(engine.candidates(), baseline);

        let frame = engine.prepare_ranking_frame().expect("有组合");
        let mut foreign = batch(
            &frame,
            vec![(CandidateId(0), ModelEvidence::left_context(4.0, 1, 1.0))],
        );
        foreign.frame_identity.session_incarnation += 1;
        assert!(engine.apply_score_batch(frame, Some(&foreign), &RankFusion::baseline()));
        assert_eq!(engine.candidates(), baseline);

        let frame = engine.prepare_ranking_frame().expect("有组合");
        let unknown = batch(
            &frame,
            vec![(
                CandidateId(u32::try_from(frame.len()).unwrap()),
                ModelEvidence::left_context(4.0, 1, 1.0),
            )],
        );
        assert!(engine.apply_score_batch(frame, Some(&unknown), &RankFusion::baseline()));
        assert_eq!(engine.candidates(), baseline);
    }

    #[test]
    fn deterministic_fusion_keeps_the_pinned_head_and_respects_the_budget() {
        let mut engine = tiny();
        assert!(engine.pin(1), "置顶第二条候选");
        let pinned = engine.candidates()[0].clone();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let pinned_id = frame.pool.id_of(&pinned).expect("置顶词在池里");
        // 置顶词拿到最差证据、其余候选拿到最好证据:位置保护仍然优先。
        let scores = frame
            .pool
            .iter()
            .map(|candidate| {
                let evidence = if candidate.id == pinned_id {
                    ModelEvidence::left_context(-4.0, 1, 1.0)
                } else {
                    ModelEvidence::left_context(4.0, 1, 1.0)
                };
                (candidate.id, evidence)
            })
            .collect();
        let batch = batch(&frame, scores);
        assert!(engine.apply_score_batch(frame, Some(&batch), &RankFusion::baseline()));
        assert_eq!(engine.candidates()[0], pinned, "人工置顶不能被模型压下去");
        assert_eq!(engine.page(), 0);
    }

    #[test]
    fn apply_score_batch_records_the_model_stages_in_the_trace() {
        use crate::trace::{ModelStatus, TraceStage};
        let mut engine = tiny();
        engine.enable_trace();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let target = frame.pool.id_of("尼").expect("池里必须有尼");
        let batch = favor(&frame, target);
        assert!(engine.apply_score_batch(frame, Some(&batch), &RankFusion::baseline()));
        let report = engine.trace_report().expect("追踪已开启");
        assert_eq!(report.model_status, ModelStatus::Applied);
        assert_eq!(report.stage_rank(TraceStage::ModelScore, "尼"), Some(1));
        assert_eq!(report.stage_rank(TraceStage::Fusion, "尼"), Some(1));
        assert!(report.model_compared.contains("尼"));
        assert_eq!(engine.candidates()[0], "尼");
    }

    /// 一棵用融合特征就能打分的合法树:特征 100 落在融合特征区间。
    fn fusion_with_tree() -> RankFusion {
        let tree = lueying_ranking::DecisionTree::new(vec![
            lueying_ranking::TreeNode::internal(100, 0.5, true, 1, 2),
            lueying_ranking::TreeNode::leaf(-1.0),
            lueying_ranking::TreeNode::leaf(1.0),
        ]);
        let model =
            lueying_ranking::TreeEnsemble::from_trees(vec![tree], 1, 128).expect("单树合法");
        RankFusion::new(
            lueying_ranking::FastRanker::baseline(),
            Some(model),
            lueying_ranking::Calibrator::identity(),
        )
        .expect("融合器装配成功")
    }

    /// 完整批次 + 融合树:报告必须说清「融合真的应用了」。
    #[test]
    fn complete_batches_report_an_applied_fusion_tree() {
        let fusion = fusion_with_tree();
        assert!(fusion.has_model());
        let mut engine = tiny();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let target = frame.pool.id_of("尼").expect("池里必须有尼");
        let batch = favor(&frame, target);
        assert_eq!(batch.completion_status, CompletionStatus::Complete);
        let report = engine.apply_score_batch_with_report(frame, Some(&batch), &fusion);
        assert!(report.applied);
        assert!(report.batch_accepted);
        assert_eq!(report.completion_status, Some(CompletionStatus::Complete));
        assert!(report.tree_applied);
        assert_eq!(report.fusion_decision, Some(FusionDecision::Applied));
        assert_eq!(report.fallback_reason, None);
        assert!(report.pre_publish_top1.is_some());
        assert!(report.published_top1.is_some());
        assert_eq!(report.published_top1, engine.candidates().first().cloned());
    }

    /// 不完整批次 + 融合树:仍然发布,但树绝不参与,原因必须写明。
    #[test]
    fn partial_budgets_report_a_batch_incompleteness_fallback() {
        let fusion = fusion_with_tree();
        let mut engine = tiny();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let target = frame.pool.id_of("尼").expect("池里必须有尼");
        let mut batch = favor(&frame, target);
        batch.completion_status = CompletionStatus::PartialBudget;
        let report = engine.apply_score_batch_with_report(frame, Some(&batch), &fusion);
        assert!(report.applied, "不完整批次仍然要落地回退排序");
        assert!(report.batch_accepted, "批次本身属于本帧");
        assert_eq!(
            report.completion_status,
            Some(CompletionStatus::PartialBudget)
        );
        assert!(!report.tree_applied, "不完整批次绝不能应用融合");
        assert_eq!(
            report.fusion_decision,
            Some(FusionDecision::FallbackBatchIncomplete(
                CompletionStatus::PartialBudget
            ))
        );
        assert_eq!(
            report.fallback_reason.as_deref(),
            Some("batch_incomplete(PartialBudget)")
        );
        assert_eq!(report.published_top1, engine.candidates().first().cloned());
    }

    /// 过期帧:一条候选都不动,报告也不假装应用了任何东西。
    #[test]
    fn stale_frames_report_no_application_at_all() {
        let fusion = fusion_with_tree();
        let mut engine = tiny();
        let before = engine.candidates();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let target = frame.pool.id_of("尼").expect("池里必须有尼");
        let batch = favor(&frame, target);
        engine.bump_revision();
        let report = engine.apply_score_batch_with_report(frame, Some(&batch), &fusion);
        assert!(!report.applied);
        assert!(!report.tree_applied);
        assert_eq!(report.fallback_reason.as_deref(), Some("stale_frame"));
        assert_eq!(report.fusion_decision, None);
        assert_eq!(report.published_top1, None);
        assert_eq!(engine.candidates(), before);
    }
}
