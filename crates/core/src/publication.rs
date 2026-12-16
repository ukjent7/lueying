//! 唯一发布路径的引擎侧接线。
//!
//! 解码、模块召回、近期选择与预测都只产出排序候选;本模块把它们交给
//! `lueying_ranking::publish`,再把发布结果还原成旧候选表。模型重排、剪枝、
//! 提升、翻页与页大小变化之后的再次发布也走这里,不存在第二套分层规则。
//!
//! 重算分两阶段: [`crate::Engine::prepare_recompute`] 产出
//! [`PendingRankingFrame`](本模块),`finalize_recompute` 才调用发布器。模型因此
//! 看到的是**发布之前**的完整召回池,而不是已经按展示预算收窄过的名单
//!(蓝图第 23 章)。两阶段之间不存在「先发布一次再覆盖第二次」。
//!
//! 帧的载荷只分配一次,句柄([`PendingRankingFrame`])只是 `Arc` 的廉价复制:
//! 引擎保存一份、评分请求拿走一份,两段之间不再复制整帧。

use std::sync::Arc;

use lueying_ranking::{
    CandidateId, CandidatePool, FrameIdentity, InputIntent, IntentEvidence, LossReason,
    PoolRevision, PublishPolicy, PublishRequest, RankedCandidate, ScoreBatch, SurroundingContext,
    publish, resolve_intent,
};

use crate::MemoryRevision;
use crate::candidate_pool::{LegacyView, adapt_pool};
use crate::input_frame::InputFrame;
use crate::query::Candidate;

// 测试用计数器：当前线程调用唯一发布器的次数。只为验证「只发布一次」，
// 生产构建没有这个计数器。
#[cfg(test)]
thread_local! {
    static PUBLICATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_publication() {
    PUBLICATIONS.with(|count| count.set(count.get().wrapping_add(1)));
}

/// 当前线程已经调用过唯一发布器的次数。
#[cfg(test)]
pub(crate) fn publication_calls() -> u64 {
    PUBLICATIONS.with(std::cell::Cell::get)
}

/// 发布前候选帧走哪条展示管线。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FramePipeline {
    /// 唯一发布器:整句预算、家族预算、英文首屏预算与意图仲裁都在这里生效。
    Publisher,
    /// 形码等方案的候选直接来自码表,不分音节也不进展示预算(拆分前的既有
    /// 行为);整表原样发布。
    Opaque,
}

/// 发布前候选帧的独占载荷:召回已经完成、唯一发布器还没有跑的那一版状态。
///
/// 引擎把重算拆成两段:[`crate::Engine::prepare_recompute`] 产出本结构并装进
/// [`PendingRankingFrame`] 句柄,`finalize_recompute` 消费句柄。两段之间模型
/// 只能看到 [`Self::pool`] —— **未经展示分层**的原始召回池:整句预算(5 条)、
/// 近似家族预算(2 条)与 128 条展示截断都还没发生。模型因此可以在自己认为
/// 最好的候选上打分,而不是只在已经收窄过的几条里挑(蓝图第 23 章)。
///
/// 本结构每个事务只构造一次;交接走 `Arc` 句柄,不复制这里的任何字段。
#[derive(Clone, Debug)]
pub struct PendingRankingFrameData {
    /// 本次输入的证据视图(原始击键、方案展开、音节分析与意图信号)。
    pub input_frame: InputFrame,
    /// 未经发布预算与家族预算裁剪的原始搜索候选池;ID 就是 [`Self::raw_candidates`]
    /// 的下标。
    pub pool: CandidatePool,
    /// 与 [`Self::pool`] 逐条对齐的引擎侧候选;发布器从这里还原展示列表,
    /// 不再二次解码。
    pub raw_candidates: Vec<Candidate>,
    /// 有效双侧上下文;左文与右文分开保存,`Unknown` 不等于确认空串。
    pub context: SurroundingContext,
    /// 有效左文:宿主左侧加本组合尚未反映到宿主的已上屏片段。
    /// 与 `context.left` 不同,它包含局部提交,解码时的上下文就是它。
    pub left_context: String,
    /// 候选池版本;与 [`Self::engine_revision`] 同步。
    pub pool_revision: PoolRevision,
    /// 建立帧时的引擎版本;与 `Engine::revision` 不一致即过期。
    pub engine_revision: u64,
    /// 建立帧时的用户词库版本;个人记忆在帧之后变化时据此识别。
    pub memory_revision: MemoryRevision,
    /// 建立帧时的隐私代次;隐私切换之后旧帧不得再发布。
    pub privacy_generation: u64,
    /// 本帧身份;评分请求与返回批次必须原样带回。
    pub identity: FrameIdentity,
    /// 基础分(旧排序分),按 `CandidateId` 原序;模型批次只覆盖自己打过分的条目。
    pub base_scores: Vec<(CandidateId, f64)>,
    /// 语言意图仲裁之后的发布策略。
    pub policy: PublishPolicy,
    /// 页大小;只影响英文首屏与翻页,不改变绝对展示预算。
    pub page_size: usize,
    /// 帧走哪条展示管线。
    pub pipeline: FramePipeline,
    /// 最近上屏且仍紧邻当前输入的词;模型上下文与 `session::snapshot` 共用。
    pub adjacent_word: Option<String>,
    /// 发布名单为空时的音节切分回退,与拆分前的 `comp.seg_spans` 口径一致。
    pub(crate) segment_fallback: Vec<(usize, usize)>,
}

/// 发布前候选帧句柄:指向一份 [`PendingRankingFrameData`] 的廉价复制。
///
/// 帧一旦过期(候选版本、引擎版本或隐私代次变化),`finalize_recompute` 拒绝
/// 落地,当前候选表一条都不动。
///
/// 句柄的 `clone` 只复制一个 `Arc` 指针,不复制载荷。字段经 [`Deref`] 只读访问
/// 与拆分前的字段访问逐位一致;确实要写某个字段时用 [`Self::data_mut`],它先做
/// 写时复制,其他还在用同一帧的持有者看到的内容不会被改掉。
#[derive(Clone, Debug)]
pub struct PendingRankingFrame {
    data: Arc<PendingRankingFrameData>,
}

impl std::ops::Deref for PendingRankingFrame {
    type Target = PendingRankingFrameData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl PendingRankingFrame {
    /// 用一份独占载荷建立句柄。载荷每帧只构造一次,之后交接不复制。
    pub fn new(data: PendingRankingFrameData) -> Self {
        Self {
            data: Arc::new(data),
        }
    }

    /// 当前还有几个句柄指向同一份载荷(只读诊断)。
    pub fn handle_count(&self) -> usize {
        Arc::strong_count(&self.data)
    }

    /// 写时复制:要原地改帧字段时先隔离载荷,其他句柄保持原值。
    ///
    /// 独占句柄(`handle_count() == 1`)时零复制;共享时才复制一份载荷。
    pub fn data_mut(&mut self) -> &mut PendingRankingFrameData {
        Arc::make_mut(&mut self.data)
    }

    /// 原始召回候选条数。大于等于随后发布的条数。
    pub fn len(&self) -> usize {
        self.pool.len()
    }

    /// 发布名单为空时的音节切分回退。诊断只读。
    pub fn segment_fallback(&self) -> &[(usize, usize)] {
        &self.segment_fallback
    }

    /// 一次句柄 `clone` 实际复制的堆字节数。
    ///
    /// 现在是共享句柄:复制只发生在栈上(一个 `Arc` 指针),不碰载荷,所以是 0。
    /// 帧载荷自己的体积用 [`Self::bench_payload_copy_bytes`],两者不要混用。
    pub fn estimated_copy_bytes(&self) -> usize {
        0
    }

    /// 基准诊断:一份帧载荷的近似体积(只读,不分配)。
    ///
    /// 这是按结构体内联大小与各堆字段当前长度累加出的**近似载荷**,不是实测
    /// 分配量:不含 `Vec` 多余容量、分配器元数据、对齐空洞与 `Arc` 控制块。
    /// 每个候选的结构体开销只计入一次:原始候选的内联部分在 `candidate_bytes`
    /// 里,池候选的内联部分在 `ranked_candidate_bytes` 里,外层不再按条数另加。
    /// 这是拆分前 [`Self::estimated_copy_bytes`] 的口径:用来近似回答「共享帧
    /// 省掉了多少复制」。
    #[cfg(any(test, feature = "bench-api"))]
    #[doc(hidden)]
    pub fn bench_payload_copy_bytes(&self) -> usize {
        fn string_bytes(value: &str) -> usize {
            value.len()
        }
        fn candidate_bytes(candidate: &crate::query::Candidate) -> usize {
            let mut bytes = std::mem::size_of::<crate::query::Candidate>();
            bytes += string_bytes(&candidate.text);
            bytes += candidate.words.len() * std::mem::size_of::<String>();
            for word in &candidate.words {
                bytes += string_bytes(word);
            }
            bytes += candidate.spans.len() * std::mem::size_of::<(usize, usize)>();
            bytes += candidate
                .hint
                .as_deref()
                .map_or(0, string_bytes);
            bytes += candidate
                .learn_key
                .as_deref()
                .map_or(0, string_bytes);
            bytes += candidate
                .learn_text
                .as_deref()
                .map_or(0, string_bytes);
            bytes += candidate.action.as_deref().map_or(0, string_bytes);
            bytes
        }
        fn ranked_candidate_bytes(candidate: &lueying_ranking::Candidate) -> usize {
            let mut bytes = std::mem::size_of::<lueying_ranking::Candidate>();
            bytes += string_bytes(&candidate.text);
            bytes += candidate.split.words.len() * std::mem::size_of::<String>();
            for word in &candidate.split.words {
                bytes += string_bytes(word);
            }
            bytes += candidate.split.syllables.len() * std::mem::size_of::<(usize, usize)>();
            bytes += candidate.hint.as_deref().map_or(0, string_bytes);
            bytes += candidate.action.as_deref().map_or(0, string_bytes);
            bytes
        }
        let mut bytes = std::mem::size_of::<PendingRankingFrameData>();
        bytes += string_bytes(&self.input_frame.raw);
        bytes += string_bytes(&self.input_frame.query);
        bytes += string_bytes(&self.input_frame.scheme_id);
        bytes += self.input_frame.raw_at.len() * std::mem::size_of::<usize>();
        bytes += self.input_frame.canonical_bounds.len();
        bytes += string_bytes(&self.left_context);
        bytes += self.adjacent_word.as_deref().map_or(0, string_bytes);
        bytes += self.base_scores.len() * std::mem::size_of::<(CandidateId, f64)>();
        bytes += self.segment_fallback.len() * std::mem::size_of::<(usize, usize)>();
        for candidate in &self.raw_candidates {
            bytes += candidate_bytes(candidate);
        }
        for candidate in self.pool.candidates() {
            bytes += ranked_candidate_bytes(candidate);
        }
        bytes
    }

    /// 这次输入没有召回任何候选。
    pub fn is_empty(&self) -> bool {
        self.pool.is_empty()
    }

    /// 按 [`CandidateId`] 取发布前的原始候选。
    pub fn candidate(&self, id: CandidateId) -> Option<&Candidate> {
        self.raw_candidates.get(id.index())
    }

    /// 本帧身份:评分请求必须带上它,返回批次必须原样带回。
    pub fn frame_identity(&self) -> FrameIdentity {
        self.identity
    }

    /// 评分批次是否确实属于本帧且可用。
    ///
    /// 空批次、帧/池版本/隐私代次不符、ID 越界或浮点异常一律不算数:调用方
    /// 必须回到无模型路径,绝不能发布半个或别人的评分。
    pub fn accepts_batch(&self, batch: &ScoreBatch) -> bool {
        !batch.scores.is_empty() && batch.validate(&self.identity, &self.pool).is_ok()
    }
}

/// 本代输入的语言意图与发布策略。
pub(crate) fn publish_policy(
    context: &str,
    frame: &InputFrame,
    pool: &CandidatePool,
) -> PublishPolicy {
    use lueying_ranking::Coverage;
    let signals = frame.signals;
    let mut trusted_chinese_whole = false;
    let mut chinese_correction = false;
    let mut chinese_hit = signals.has_literal_chinese_hit || signals.has_backed_chinese_word;
    let mut mixed_span = false;
    for candidate in pool.iter() {
        if candidate.source.is_english() {
            continue;
        }
        mixed_span |= candidate.source == lueying_ranking::Source::MixedComposition;
        if candidate.coverage.kind == Coverage::Whole {
            if candidate.reading.exact
                && candidate.reading.edits == 0
                && candidate.dictionary.trusted_reading
                && candidate.dictionary.freq > 0
                && !candidate.learning.completion
                && !candidate.learning.correction
            {
                trusted_chinese_whole = true;
            }
            // 与旧 `has_chinese_reading` 的口径一致:短串的纠正读法不足以
            // 证明用户在打中文(`in` 的手误候选不能把英文首位让出去)。
            if candidate.learning.correction
                && candidate.dictionary.freq > 0
                && candidate.coverage.raw_end >= 3
                && !candidate.personal.is_rejected()
                && !candidate.reading.weaker
                && !candidate.protection.needs_clause_prefix
            {
                chinese_correction = true;
            }
        }
        chinese_hit |= candidate.dictionary.lexical_backed;
    }
    let evidence = IntentEvidence {
        complete_pinyin: signals.complete_full_pinyin,
        trusted_chinese_whole,
        chinese_correction,
        chinese_hit,
        english_exact: signals.has_english_exact,
        english_prefix: signals.has_english_prefix,
        mixed_span,
        latin_clause: lueying_ranking::continues_latin_clause(context),
        dictionary_degraded: signals.dictionary_degraded,
    };
    let intent: InputIntent = resolve_intent(&evidence);
    PublishPolicy::default().with_intent(intent)
}

/// 一次发布的落地结果。
pub(crate) struct Published {
    pub candidates: Vec<Candidate>,
    pub hidden: Vec<Candidate>,
    pub hidden_reasons: Vec<LossReason>,
}

/// 对一批已排好序的召回候选执行唯一发布。
#[cfg(any(test, feature = "bench-api"))]
pub(crate) fn publish_legacy(
    input: &[Candidate],
    pool: &CandidatePool,
    policy: &PublishPolicy,
    page_size: usize,
) -> Published {
    publish_scored(input, pool, policy, page_size, None)
}

/// 带评分批次的发布。
///
/// `scores` 按 [`CandidateId`] 覆盖池内的基础分;没有列出的候选仍用
/// [`lueying_ranking::Candidate::legacy_score`]。`None` 就是无模型路径:
/// 送入发布器的排序表与拆分前逐位相同。
pub(crate) fn publish_scored(
    input: &[Candidate],
    pool: &CandidatePool,
    policy: &PublishPolicy,
    page_size: usize,
    scores: Option<&[(CandidateId, f64)]>,
) -> Published {
    debug_assert_eq!(pool.len(), input.len(), "候选池与召回表必须一一对应");
    #[cfg(test)]
    note_publication();
    let ranked: Vec<RankedCandidate> = match scores {
        // 无模型:基础分就是池里的旧排序分,与拆分前的入参完全相同。
        None => pool
            .iter()
            .map(|candidate| RankedCandidate {
                id: candidate.id,
                score: candidate.legacy_score,
            })
            .collect(),
        Some(scores) => {
            let mut merged: Vec<f64> = pool.iter().map(|c| c.legacy_score).collect();
            for &(id, score) in scores {
                if let Some(slot) = merged.get_mut(id.index()) {
                    *slot = score;
                }
            }
            // 评分批次自带排序(T15 融合/ T17 分级长期收益都在批次内排好);
            // 这里保留批次顺序,未列出的候选按原池序接在后面。空批次因此
            // 与无模型路径逐位一致。
            let mut seen = vec![false; pool.len()];
            let mut ranked = Vec::with_capacity(pool.len());
            for &(id, _) in scores {
                if let Some(candidate) = pool.get(id)
                    && let Some(slot) = seen.get_mut(id.index())
                    && !*slot
                {
                    *slot = true;
                    ranked.push(RankedCandidate {
                        id: candidate.id,
                        score: merged[id.index()],
                    });
                }
            }
            for candidate in pool.iter() {
                if !seen[candidate.id.index()] {
                    ranked.push(RankedCandidate {
                        id: candidate.id,
                        score: merged[candidate.id.index()],
                    });
                }
            }
            ranked
        }
    };
    let publication = publish(PublishRequest {
        pool,
        ranked: &ranked,
        page_size,
        policy,
    });
    let mut candidates = Vec::with_capacity(publication.ids.len());
    for id in &publication.ids {
        if let Some(candidate) = input.get(id.index()) {
            candidates.push(candidate.clone());
        }
    }
    let mut hidden = Vec::with_capacity(publication.hidden.len());
    for id in &publication.hidden {
        if let Some(candidate) = input.get(id.index()) {
            hidden.push(candidate.clone());
        }
    }
    Published {
        candidates,
        hidden,
        hidden_reasons: publication.hidden_reasons.clone(),
    }
}

/// 全量候选池:已发布名单在前,发布器隐藏的组合整句在后。
///
/// Phase 5 的模型准入会直接消费这个池;当前先保证诊断与 `candidate_pool()`
/// 能看到被整句预算收起的候选,而不是把它们永久丢掉。
pub(crate) fn pool_of(
    published: &[Candidate],
    hidden: &[Candidate],
    view: &LegacyView<'_>,
) -> CandidatePool {
    let mut all = Vec::with_capacity(published.len() + hidden.len());
    all.extend_from_slice(published);
    all.extend_from_slice(hidden);
    adapt_pool(&all, view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phase0_tests::common;
    use crate::{Engine, Key, PrivacyState, session};

    /// 整句远超发布预算的长输入:候选池里一定有多条组合整句。
    const LONG_RAW: &str = "wojintiantianqihenbucuo";
    /// 发布器默认的整句上限(蓝图 13.3)。测试只核对上限没有被绕过。
    const MAX_COMPOSITIONS: usize = 5;

    /// 组合整句的旧候选判定:与 `phase0_tests::q2_long_sentence` 同口径。
    fn is_composition(cand: &Candidate) -> bool {
        cand.full
            && cand.words.len() > 1
            && !cand.quick
            && !cand.verbatim_english
            && cand.action.is_none()
    }

    /// 已发布名单加隐藏名单的逐位签名:顺序、分数位模式与两个关键保护位。
    fn signature(engine: &Engine) -> Vec<(String, u64, bool, bool)> {
        engine
            .candidates_detailed()
            .iter()
            .chain(engine.hidden_candidates())
            .map(|cand| {
                (
                    cand.text.clone(),
                    cand.score.to_bits(),
                    cand.full,
                    cand.evidence_anchor,
                )
            })
            .collect()
    }

    #[test]
    fn prepare_sees_the_raw_pool_before_the_composition_budget() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", LONG_RAW);
        let published: Vec<String> = engine.candidates();
        let hidden: Vec<String> = engine
            .hidden_candidates()
            .iter()
            .map(|cand| cand.text.clone())
            .collect();
        assert!(!hidden.is_empty(), "长句必须触发发布预算");
        assert!(
            engine
                .hidden_reasons
                .contains(&crate::LossReason::CompositionBudget),
            "必须有一条组合整句被整句预算收起: {:?}",
            engine.hidden_reasons
        );
        let published_compositions = engine
            .candidates_detailed()
            .iter()
            .filter(|cand| is_composition(cand))
            .count();
        assert!(published_compositions <= MAX_COMPOSITIONS);

        let frame = engine.prepare_recompute().expect("有组合");
        // prepare 只准备,不发布:已发布名单与隐藏名单都不动。
        assert_eq!(engine.candidates(), published, "prepare 改动了候选表");
        assert_eq!(
            engine.hidden_candidates().len(),
            hidden.len(),
            "prepare 改动了隐藏名单"
        );

        // 原始池比发布名单大:被整句预算与家族预算收起的候选都还在。
        assert!(
            frame.len() > published.len(),
            "pool={} published={}",
            frame.len(),
            published.len()
        );
        assert!(frame.len() >= published.len() + hidden.len());
        let pool_compositions = frame
            .pool
            .iter()
            .filter(|cand| lueying_ranking::publish::counts_as_composition(cand))
            .count();
        assert!(
            pool_compositions > MAX_COMPOSITIONS,
            "发布前的池必须装下超过整句预算的候选: {pool_compositions}"
        );
        for text in &hidden {
            assert!(
                frame.pool.id_of(text).is_some(),
                "{text} 不在发布前的候选池里"
            );
        }
        let suppressed = hidden
            .iter()
            .find(|text| !published.contains(text))
            .expect("至少一条被预算收起的候选");
        assert!(frame.pool.id_of(suppressed).is_some());
        assert_eq!(
            frame.pool.len(),
            frame.raw_candidates.len(),
            "池与引擎侧候选必须逐条对齐"
        );
        assert_eq!(frame.base_scores.len(), frame.pool.len());
        assert_eq!(frame.engine_revision, engine.revision());
        assert_eq!(frame.pool_revision, PoolRevision(engine.revision()));
        assert_eq!(frame.pipeline, FramePipeline::Publisher);

        // 会话层看到的是同一份发布前池,不是发布名单。
        let pool = session::pool_snapshot(&frame);
        assert_eq!(pool.ids.len(), frame.len());
        assert_eq!(pool.texts.len(), frame.len());
        assert_eq!(pool.pool_revision, frame.pool_revision);
        assert_eq!(pool.engine_revision, frame.engine_revision);
        assert_eq!(pool.privacy_generation, frame.privacy_generation);
        assert_eq!(pool.surrounding, frame.context);
        assert!(pool.texts.iter().any(|text| text == suppressed));
        assert_eq!(pool.base_scores.len(), pool.ids.len());
        let snap = session::snapshot_from_frame(&frame);
        assert_eq!(snap.texts.len(), frame.len());
        assert_eq!(snap.facts.len(), frame.len());
        assert_eq!(snap.revision, frame.engine_revision);
        assert!(snap.texts.iter().any(|text| text == suppressed));
    }

    #[test]
    fn empty_batch_finalize_matches_the_single_entry_recompute() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "我们今天", LONG_RAW);
        // 旧单入口(最后一次按键走 recompute)的逐位结果。
        let expected = signature(&engine);
        assert!(!expected.is_empty());
        let empty: &[(CandidateId, f64)] = &[];
        for scores in [None, Some(empty)] {
            let frame = engine.prepare_recompute().expect("有组合");
            assert!(engine.finalize_recompute(frame, scores));
            assert_eq!(
                signature(&engine),
                expected,
                "空评分批次必须与旧 recompute 逐位一致"
            );
        }
        // 再来一遍单入口:结果仍然逐位一致。
        engine.recompute();
        assert_eq!(signature(&engine), expected);
    }

    #[test]
    fn finalize_rejects_stale_or_frozen_frames() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "nihao");

        // 候选版本已经推进:旧帧不得覆盖新名单。
        let before = signature(&engine);
        let frame = engine.prepare_recompute().expect("有组合");
        engine.bump_revision();
        assert!(!engine.finalize_recompute(frame, None));
        assert_eq!(signature(&engine), before);

        // 只推进隐私代次:候选版本没变也必须拒绝。
        let frame = engine.prepare_recompute().expect("有组合");
        engine.access.privacy_generation = engine.access.privacy_generation.wrapping_add(1);
        assert!(!engine.finalize_recompute(frame, None));
        assert_eq!(signature(&engine), before);

        // 真实隐私切换:旧帧不得继续把个人命中写回候选表。
        let frame = engine.prepare_recompute().expect("有组合");
        engine.set_privacy_mode(PrivacyState::Private);
        let after_switch = signature(&engine);
        assert!(!engine.finalize_recompute(frame, None));
        assert_eq!(signature(&engine), after_switch);
        engine.set_privacy_mode(PrivacyState::Normal);

        // 用户翻页之后:正在看的那一版不能被换掉。
        let before = signature(&engine);
        let frame = engine.prepare_recompute().expect("有组合");
        engine.page = 1;
        assert!(!engine.finalize_recompute(frame, None));
        assert_eq!(signature(&engine), before);
        engine.page = 0;

        // 用户把高亮挪走之后同样冻结。
        let frame = engine.prepare_recompute().expect("有组合");
        engine.hl = 2;
        assert!(!engine.finalize_recompute(frame, None));
        assert_eq!(signature(&engine), before);
    }

    #[test]
    fn prepare_does_not_publish_before_finalize() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "nihao");
        let calls = publication_calls();
        let published = engine.candidates();
        let frame = engine.prepare_recompute().expect("有组合");
        assert_eq!(publication_calls(), calls, "prepare 不得调用发布器");
        assert_eq!(engine.candidates(), published, "prepare 不得改动候选表");
        assert!(engine.finalize_recompute(frame, Some(&[])));
        assert_eq!(publication_calls(), calls + 1, "发布恰好一次");

        // 一次按键的重算也只发布一次,不存在先发布再覆盖。
        engine.process(Key::Letter('a'));
        assert_eq!(publication_calls(), calls + 2, "重算只发布一次");
    }

    #[test]
    fn repeated_frame_handouts_share_one_payload_and_copy_no_heap_bytes() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", LONG_RAW);
        let frame = engine.prepare_recompute().expect("有组合");
        assert_eq!(frame.handle_count(), 1, "新建帧只有引擎侧一个句柄");
        // 旧口径的载荷估算还在(只读诊断),共享句柄之后实际复制量必须是 0。
        assert!(frame.bench_payload_copy_bytes() > 0, "帧载荷不可能为空");
        assert_eq!(frame.estimated_copy_bytes(), 0, "句柄 clone 不复制堆");

        // 每次取帧只加一个句柄,载荷地址不变;未发布前取帧不会重新解码。
        let data: *const PendingRankingFrameData = &*frame;
        let clones: Vec<PendingRankingFrame> =
            (0..4).map(|_| frame.clone()).collect();
        assert_eq!(frame.handle_count(), 5, "5 个句柄指向同一份载荷");
        for clone in &clones {
            assert!(std::ptr::eq(&**clone, data), "clone 不得复制载荷");
            assert_eq!(clone.estimated_copy_bytes(), 0);
            assert_eq!(clone.pool.len(), frame.pool.len());
        }

        // 已发布的帧走同一份载荷:prepare_ranking_frame 只发句柄。
        let mut engine = common::engine();
        common::type_in(&mut engine, "", LONG_RAW);
        let first = engine.prepare_ranking_frame().expect("有组合");
        let again = engine.prepare_ranking_frame().expect("有组合");
        assert!(
            std::ptr::eq(&*first, &*again),
            "同版本重复取帧必须共享同一份载荷"
        );
        assert!(first.handle_count() >= 2);
        assert!(first.bench_payload_copy_bytes() > 0);
    }

    #[test]
    fn payload_estimate_charges_one_struct_per_raw_candidate() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "nihao");
        let frame = engine.prepare_recompute().expect("有组合");
        let data = (*frame).clone();
        let baseline = PendingRankingFrame::new(data.clone()).bench_payload_copy_bytes();

        // 清空可计量的堆字段后,一条候选的近似载荷就只剩结构体内联部分。
        let mut bare = data.raw_candidates[0].clone();
        bare.text.clear();
        bare.words.clear();
        bare.spans.clear();
        bare.hint = None;
        bare.learn_key = None;
        bare.learn_text = None;
        bare.action = None;

        // 同一份载荷:加一条再减一条,两次估算的差值必须恰好是一份结构体。
        let mut round = data.clone();
        round.raw_candidates.push(bare);
        let added = PendingRankingFrame::new(round.clone()).bench_payload_copy_bytes();
        assert_eq!(
            added - baseline,
            std::mem::size_of::<Candidate>(),
            "增加一条原始候选只能多算一份结构体"
        );
        round.raw_candidates.pop();
        let removed = PendingRankingFrame::new(round).bench_payload_copy_bytes();
        assert_eq!(
            added - removed,
            std::mem::size_of::<Candidate>(),
            "删除一条原始候选只能少算一份结构体"
        );
        assert_eq!(removed, baseline, "加删一条候选必须回到原估算");
    }

    #[test]
    fn writing_one_handle_isolates_it_and_keeps_other_handles_intact() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "nihao");
        let frame = engine.prepare_recompute().expect("有组合");
        let shared = frame.clone();
        assert_eq!(frame.handle_count(), 2);
        let original_page = frame.page_size;
        let original_top = frame.pool.iter().next().map(|c| c.text.clone());
        let original_revision = frame.engine_revision;

        let mut writable = frame.clone();
        assert_eq!(writable.handle_count(), 3);
        writable.data_mut().page_size = original_page + 7;
        assert_eq!(writable.page_size, original_page + 7);
        // 写时为共享句柄做了隔离:其他持有者看到的还是原值。
        assert_eq!(frame.page_size, original_page);
        assert_eq!(shared.page_size, original_page);
        assert_eq!(frame.handle_count(), 2, "写时复制后两个旧句柄共享原载荷");
        assert_eq!(
            frame.pool.iter().next().map(|c| c.text.clone()),
            original_top
        );
        assert_eq!(shared.engine_revision, original_revision);
        assert!(!std::ptr::eq(&*frame, &*writable), "被改的句柄必须换载荷");

        // 独占时不再复制:同一个载荷地址上原地写。
        let mut owned = engine.prepare_recompute().expect("有组合");
        assert_eq!(owned.handle_count(), 1);
        let before: *const PendingRankingFrameData = &*owned;
        owned.data_mut().page_size = original_page + 11;
        assert_eq!(owned.page_size, original_page + 11);
        assert!(std::ptr::eq(&*owned, before), "独占句柄不该复制载荷");
    }

    #[test]
    fn a_shared_frame_is_still_rejected_once_the_revision_moves() {
        let mut engine = common::engine();
        common::type_in(&mut engine, "", "nihao");
        let before = signature(&engine);
        let frame = engine.prepare_recompute().expect("有组合");
        // 帧被两个持有者共享时,过期拒绝与独占时完全一致。
        let mirrored = frame.clone();
        assert_eq!(frame.handle_count(), 2);
        engine.bump_revision();
        assert!(!engine.finalize_recompute(mirrored, None));
        assert_eq!(signature(&engine), before, "过期帧不得改候选表");
        assert!(!engine.finalize_recompute(frame, None));
        assert_eq!(signature(&engine), before);
    }
}
