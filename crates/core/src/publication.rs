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

    /// 交出底层共享载荷。之后任何 `data_mut` 都只会在写时复制,不再触及这里。
    pub(crate) fn into_shared(self) -> Arc<PendingRankingFrameData> {
        self.data
    }

    /// 从一份共享载荷重建句柄(只加一个 `Arc`)。
    pub(crate) fn from_shared(data: Arc<PendingRankingFrameData>) -> Self {
        Self { data }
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

    /// 按已物化基页反查原池身份，避免同文本不同消费的动作混用。歧义时不保护。
    pub fn base_boundary(
        &self,
        page: &crate::input_frame::MaterializedPage,
    ) -> [Option<CandidateId>; 2] {
        [4, 3].map(|index| {
            let row = page.candidates().get(index)?;
            let mut matches = self.pool.iter().filter(|c| {
                self.candidate(c.id).is_some_and(|raw| {
                    raw.text == row.text
                        && raw.consume == row.consume
                        && raw.full == row.full
                        && raw.spans == row.spans
                        && raw.words == row.words
                        && raw.score.to_bits() == row.score.to_bits()
                })
            });
            let id = matches.next()?.id;
            matches.next().is_none().then_some(id)
        })
    }

    /// 原始召回候选条数。大于等于随后发布的条数。
    pub fn len(&self) -> usize {
        self.pool.len()
    }

    /// 冻结成完全脱离活引擎的 [`crate::input_frame::FrozenInput`]。
    pub fn freeze_for_seal(
        &self,
        token: crate::input_frame::SealContextToken,
    ) -> crate::input_frame::FrozenInput {
        crate::input_frame::FrozenInput::freeze(self.clone(), token)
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
            bytes += candidate.hint.as_deref().map_or(0, string_bytes);
            bytes += candidate.learn_key.as_deref().map_or(0, string_bytes);
            bytes += candidate.learn_text.as_deref().map_or(0, string_bytes);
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PageArm {
    Off,
    Fuzzy,
    Dual,
    DualMixed,
}

impl PageArm {
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("fuzzy") => Self::Fuzzy,
            Some("dual") => Self::Dual,
            None | Some("dual_mixed") => Self::DualMixed,
            _ => Self::Off,
        }
    }
}

// 只检查实际换位的两个端点。中间没有平移，任何保护槽都保持原位。
fn page_candidate<'a>(
    input: &'a [Candidate],
    pool: &CandidatePool,
    id: CandidateId,
    placement: lueying_ranking::PlacementReason,
) -> Option<&'a Candidate> {
    use lueying_ranking::{Coverage, Language, PlacementReason, Source};
    let c = input.get(id.index())?;
    let r = pool.get(id)?;
    let p = &r.personal;
    let e = &r.language_evidence;
    let ordinary = matches!(
        placement,
        PlacementReason::Composition | PlacementReason::Whole | PlacementReason::SingleChar
    ) && !r.placement.is_protected()
        && r.eligibility.can_lead
        && matches!(r.source, Source::Dictionary | Source::Composition)
        && r.language == Language::Chinese;
    let whole = r.text == c.text
        && r.reading.exact == c.exact
        && usize::from(r.reading.edits) == c.edits
        && r.learning.correction == c.correction
        && !c.text.is_empty()
        && c.full
        && c.consume > 0
        && c.consume == c.spans.len()
        && r.coverage.kind == Coverage::Whole
        && r.coverage.remaining_raw == 0
        && r.coverage.raw_end > 0
        && c.spans.last()?.1 == r.coverage.raw_end
        && r.coverage.consumed_units == c.consume;
    let unprotected = !c.no_learn
        && !c.verbatim_english
        && !c.pinned
        && !p.pinned
        && !c.quick
        && c.action.is_none()
        && !c.attested_context
        && !r.dictionary.attested_context
        && !c.learned
        && !r.learning.learned
        && c.level == 0.0
        && !c.recent_pick
        && !p.recent_pick
        && c.personal == 0.0
        && p.whole_level == 0.0
        && p.whole_uses == 0
        && !p.has_whole_confirmation()
        && p.gain() == 0.0
        && p.fuzzy_relief == 0.0
        && c.relief == 0.0
        && !c.rejected
        && !p.is_rejected();
    let reliable = !c.completion
        && !r.learning.completion
        && !c.weaker_reading
        && !r.reading.weaker
        && !c.needs_clause_prefix
        && !r.protection.needs_clause_prefix
        && !c.suppress_promotion
        && !r.protection.suppress_promotion
        && e.boundary <= 0.0
        && e.right_word + e.right_char <= 0.0
        && c.score.is_finite()
        && c.language_evidence.char_score.is_finite()
        && *e != lueying_ranking::LanguageEvidence::default()
        && c.language_evidence == *e;
    (ordinary && whole && unprotected && reliable).then_some(c)
}

fn page_winner(
    page: &lueying_ranking::Publication,
    input: &[Candidate],
    pool: &CandidatePool,
    intent: InputIntent,
    page_size: usize,
    arm: PageArm,
) -> Option<usize> {
    use lueying_ranking::ReadingKind;
    let k = 5.min(page_size).min(page.ids.len());
    let allowed = intent == InputIntent::Chinese
        || (arm == PageArm::DualMixed && intent == InputIntent::Mixed);
    if arm == PageArm::Off || !allowed || k < 2 {
        return None;
    }
    let at = |i: usize| {
        let c = page_candidate(input, pool, page.ids[i], *page.placements.get(i)?)?;
        // Language::Chinese 也包含汉字夹数字。新臂要求两个端点逐字为汉字。
        if arm == PageArm::DualMixed
            && !c.text.chars().all(|ch| {
                lueying_ranking::Language::of_text(ch.encode_utf8(&mut [0; 4]))
                    == lueying_ranking::Language::Chinese
            })
        {
            return None;
        }
        Some(c)
    };
    let head = at(0)?;
    if !head.sentence
        || !head.exact
        || head.words.len() < 2
        || head.edits != 0
        || head.correction
        || (head.trusted && head.freq > 0)
    {
        return None;
    }
    // 发布顺序已固定，只有严格胜出才更新；同通道同分保留首次命中。
    let mut best: Option<(usize, &Candidate)> = None;
    for i in 1..k {
        let Some(c) = at(i) else { continue };
        let ranked = pool.get(page.ids[i])?;
        if c.consume != head.consume
            || c.spans.last()?.1 != head.spans.last()?.1
            || c.edits != 1
            || c.score - head.score <= 3.0
            || c.language_evidence.char_score <= head.language_evidence.char_score
            || !matches!(
                (ranked.reading.kind, c.correction),
                (ReadingKind::Fuzzy, false) | (ReadingKind::Typo, true)
            )
            || (c.correction && !matches!(arm, PageArm::Dual | PageArm::DualMixed))
        {
            continue;
        }
        if best.is_none_or(|(_, b)| {
            c.score > b.score || (c.score == b.score && b.correction && !c.correction)
        }) {
            best = Some((i, c));
        }
    }
    best.map(|(i, _)| i)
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
            // 这里保留批次顺序,未列出的候选按原池序接在后面。空批次也不参加基础页换位。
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
    let mut publication = publish(PublishRequest {
        pool,
        ranked: &ranked,
        page_size,
        policy,
    });
    if scores.is_none() {
        let arm = PageArm::parse(std::env::var("LUEYING_W3_PAGE_ARM").ok().as_deref());
        if let Some(winner) = page_winner(&publication, input, pool, policy.intent, page_size, arm)
        {
            publication.ids.swap(0, winner);
        }
    }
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
mod page_tests {
    use super::*;
    use PageArm::*;
    use lueying_ranking::{PlacementReason, Publication};

    fn rows() -> Vec<Candidate> {
        ["你好", "你号", "拟好", "泥好", "霓好", "你浩", "你好啊"]
            .into_iter()
            .enumerate()
            .map(|(i, text)| {
                let mut c = Candidate::whole(5, text, if i == 0 { 0.0 } else { 4.0 });
                c.spans = vec![(0, 2), (2, 5)];
                c.consume = 2;
                c.language_evidence.char_score = if i == 0 { -2.0 } else { -1.0 };
                c.lexical_evidence = true;
                if i == 0 {
                    c.words = vec!["你".into(), "好".into()];
                    c.sentence = true;
                } else {
                    c.exact = false;
                    c.edits = 1;
                }
                c
            })
            .collect()
    }

    fn pool(rows: &[Candidate]) -> CandidatePool {
        adapt_pool(
            rows,
            &LegacyView {
                revision: PoolRevision(1),
                raw: "nihao",
                query: "nihao",
                raw_to_query: &[],
            },
        )
    }

    fn page(n: usize) -> Publication {
        Publication {
            ids: (0..n as u32).map(CandidateId).collect(),
            placements: vec![PlacementReason::Whole; n],
            ..Default::default()
        }
    }

    fn winner(rows: &[Candidate], arm: PageArm) -> Option<usize> {
        page_winner(
            &page(rows.len()),
            rows,
            &pool(rows),
            InputIntent::Chinese,
            5,
            arm,
        )
    }

    #[test]
    fn installed_page_uses_displayed_actions_and_segments() {
        use crate::input_frame::{SealContextToken, materialize_frame};
        use crate::{Config, Engine, Event, Key, phase0_tests::common};
        use std::time::{Duration, Instant};
        let enabled = PageArm::parse(std::env::var("LUEYING_W3_PAGE_ARM").ok().as_deref()) != Off;
        for key in [
            Key::Digit(1),
            Key::Space,
            Key::Digit(2),
            Key::PageDown,
            Key::SegmentLeft,
        ] {
            let mut engine = Engine::new(
                common::dict(),
                Config {
                    page_size: 2,
                    ..Default::default()
                },
            );
            common::type_into(&mut engine, "nihao");
            let mut frame = engine.prepare_ranking_frame().unwrap();
            let data = frame.data_mut();
            let mut raw = rows();
            raw.truncate(4);
            raw[1].spans = vec![(0, 1), (1, 5)];
            raw[1].learn_key = Some("ni'hao".into());
            data.pool = adapt_pool(&raw, &data.input_frame.view());
            data.raw_candidates = raw;
            data.policy.intent = InputIntent::Chinese;
            data.base_scores = data.pool.iter().map(|c| (c.id, c.legacy_score)).collect();
            let token = SealContextToken::new(
                engine.seal_generations_with_page(7, 3, 11, 101, 202, 1, 2),
                Instant::now() + Duration::from_secs(5),
            );
            let enhanced =
                materialize_frame(&frame, Some(&frame.base_scores), token, true, None, true);
            let mut opaque = frame.clone();
            opaque.data_mut().pipeline = FramePipeline::Opaque;
            assert_eq!(
                materialize_frame(&opaque, None, token, false, None, true).candidates[0].text,
                "你好"
            );
            assert_eq!(enhanced.candidates[0].text, "你好");
            let calls = publication_calls();
            let base = materialize_frame(&frame, None, token, false, None, true);
            assert_eq!(publication_calls(), calls + 1);
            let head = if enabled { "你号" } else { "你好" };
            assert_eq!(base.candidates[0].text, head);
            assert!(base.candidates[0].evidence_anchor);
            assert_eq!(base.segment_spans.as_ref(), Some(&base.candidates[0].spans));
            assert_eq!(base.index().unwrap().first_index_of(head), Some(0));
            assert_eq!(base.view().unwrap().entries()[0].text, head);
            let target = match key {
                Key::Digit(2) => 1,
                Key::PageDown => 2,
                _ => 0,
            };
            let text = base
                .index()
                .unwrap()
                .slot(target / 2, target % 2)
                .unwrap()
                .text
                .clone();
            drop(engine.install_prepared(base));
            if key == Key::SegmentLeft {
                // 移动取方案最长匹配，隔音符准入才取当前首位的切分。
                assert_eq!(
                    engine.comp.as_ref().unwrap().seg_spans,
                    engine.cands[0].spans
                );
                engine.process(key);
                assert_eq!(engine.comp.as_ref().unwrap().cursor, 2);
                engine.process(Key::Punct('\''));
                assert_eq!(
                    engine.comp.as_ref().unwrap().raw,
                    if enabled { "nihao" } else { "ni'hao" }
                );
                continue;
            }
            let commit = if key == Key::PageDown {
                engine.process(key);
                Key::Digit(1)
            } else {
                key
            };
            assert_eq!(engine.process(commit), [Event::Commit(text.clone())]);
            let uses = |engine: &Engine| {
                engine
                    .user
                    .read()
                    .unwrap()
                    .entries("ni'hao")
                    .iter()
                    .find(|e| e.word == text)
                    .map_or(0, |e| e.memory.uses)
            };
            assert!(uses(&engine) > 0);
            for _ in text.chars() {
                engine.process(Key::Backspace);
            }
            assert_eq!(uses(&engine), 0);
        }
    }

    #[test]
    fn all_short_pages_and_challenger_subsets() {
        for n in 0..=7 {
            for mask in 0..(1 << n) {
                let mut rows = rows();
                rows.truncate(n);
                for (i, c) in rows.iter_mut().enumerate() {
                    c.score = i as f64 * 4.0;
                    c.rejected = mask & (1 << i) != 0;
                }
                let pool = pool(&rows);
                for size in (0..=9).chain([usize::MAX]) {
                    let mut p = page(n);
                    let k = 5.min(size).min(n);
                    // 发布名次与池下标故意不一致。
                    if n > 1 {
                        p.ids[1..].reverse();
                    }
                    let mut expected = p.ids.clone();
                    if mask & 1 == 0
                        && let Some(i) = (1..k).find(|&i| !rows[p.ids[i].index()].rejected)
                    {
                        expected.swap(0, i);
                    }
                    if let Some(i) = page_winner(&p, &rows, &pool, InputIntent::Chinese, size, Dual)
                    {
                        p.ids.swap(0, i);
                    }
                    assert_eq!(p.ids, expected, "n={n} size={size} mask={mask}");
                }
            }
        }
    }

    #[test]
    fn strict_thresholds_channel_ties_and_missing_evidence() {
        assert_eq!(PageArm::parse(None), DualMixed);
        for s in [Some(""), Some("off"), Some("Dual")] {
            assert_eq!(PageArm::parse(s), Off);
        }
        let mut r = rows();
        r[1].correction = true;
        assert_eq!(winner(&r, Off), None);
        assert_eq!(winner(&r, Dual), Some(2));
        r[1].score = 5.0;
        assert_eq!(winner(&r, Dual), Some(1));
        assert_eq!(winner(&r, Fuzzy), Some(2));
        r.truncate(2);
        assert_eq!(winner(&r, Fuzzy), None);
        for score in [3.0, f64::NAN, f64::INFINITY] {
            r[1].score = score;
            assert_eq!(winner(&r, Dual), None);
        }
        r[1].score = 3.000001;
        assert_eq!(winner(&r, Dual), Some(1));
        for chars in [-2.0, -3.0, 0.0, f64::NAN] {
            r[1].language_evidence.char_score = chars;
            assert_eq!(winner(&r, Dual), None);
        }
    }

    #[test]
    fn mixed_requires_dual_mixed_and_two_chinese_endpoints() {
        assert_eq!(PageArm::parse(Some("dual_mixed")), DualMixed);
        let mut r = rows();
        r.truncate(2);
        let mixed = |rows: &[Candidate], arm| {
            page_winner(&page(2), rows, &pool(rows), InputIntent::Mixed, 5, arm)
        };
        for arm in [Off, Fuzzy, Dual] {
            assert_eq!(mixed(&r, arm), None);
        }
        for intent in [InputIntent::English, InputIntent::Unknown] {
            assert_eq!(
                page_winner(&page(2), &r, &pool(&r), intent, 5, DualMixed),
                None
            );
        }
        for correction in [false, true] {
            r[1].correction = correction;
            assert_eq!(mixed(&r, DualMixed), Some(1));
            assert_eq!(winner(&r, DualMixed), Some(1));
        }
        for i in 0..2 {
            for text in ["你A", "你1", "你９", "你。"] {
                let mut modified = r.clone();
                modified[i].text = text.into();
                assert_eq!(mixed(&modified, DualMixed), None);
            }
        }
    }

    #[test]
    fn both_endpoints_require_unprotected_whole_readings() {
        let r = &rows()[..2];
        for intent in [
            InputIntent::Unknown,
            InputIntent::Mixed,
            InputIntent::English,
        ] {
            assert_eq!(page_winner(&page(2), r, &pool(r), intent, 5, Dual), None);
        }
        let changes: &[fn(&mut Candidate)] = &[
            |c| c.pinned = true,
            |c| c.quick = true,
            |c| c.rejected = true,
            |c| c.learned = true,
            |c| c.recent_pick = true,
            |c| c.attested_context = true,
            |c| c.completion = true,
            |c| c.needs_clause_prefix = true,
            |c| c.weaker_reading = true,
            |c| c.relief = 0.1,
            |c| c.full = false,
            |c| c.spans.clear(),
            |c| c.consume = 1,
            |c| c.edits = 2,
            |c| c.language_evidence.boundary = 1.0,
            |c| c.language_evidence.right_word = 1.0,
            |c| {
                c.personal_evidence = Some(lueying_ranking::PersonalEvidence {
                    whole_confirmations: 1,
                    ..Default::default()
                })
            },
        ];
        for i in 0..2 {
            for change in changes {
                let mut modified = r.to_vec();
                change(&mut modified[i]);
                assert_eq!(winner(&modified, Dual), None);
                assert_eq!(
                    page_winner(
                        &page(2),
                        &modified,
                        &pool(&modified),
                        InputIntent::Mixed,
                        5,
                        DualMixed
                    ),
                    None
                );
            }
            let mut p = page(2);
            p.placements[i] = PlacementReason::Locked;
            assert_eq!(
                page_winner(&p, r, &pool(r), InputIntent::Mixed, 5, DualMixed),
                None
            );
            assert_eq!(
                page_winner(&p, r, &pool(r), InputIntent::Chinese, 5, Dual),
                None
            );
        }
    }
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
        let clones: Vec<PendingRankingFrame> = (0..4).map(|_| frame.clone()).collect();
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

/// Codex §2.12 封口专项:不可变基础页 + 锁外草案 + 锁内终检换页。
///
/// 这里的 10 万轮确定性交错不依赖线程调度:每一轮从固定种子展开「草案是否
/// 就绪 / 等锁多久 / 哪一项代次漂移 / 新键是否已经接管 / 是否重复封口 /
/// 草案是否 panic」,再用一个可注入时钟模拟「锁内取时」。全部轮次共用同一
/// 把封口槽,输入代次逐轮唯一,因此判重状态不会跨轮串味。
#[cfg(test)]
mod seal_tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use lueying_ranking::{CompletionStatus, ModelEvidence, RankFusion, ScoreBatch};

    use super::*;
    use crate::input_frame::{
        CancelToken, DraftAbort, EnhancedPageDraft, ImmutableBasePage, MaterializedPage,
        PageSealStamp, SealAudit, SealContextToken, SealDrift, SealFallback, SealGenerations,
        SealPolicy, SealSlot, SealSwap, SealTarget, SealVerdict,
    };
    use crate::{Config, Engine, Key};
    use lueying_dict::Dictionary;

    /// 确定性伪随机:固定种子、固定序列,任何机器上都跑同样的 10 万轮。
    fn next(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        *state ^ (*state >> 33)
    }

    /// 三个候选的小引擎:足够走到唯一发布器,又不引入资产依赖。
    fn fixture() -> Engine {
        let (dict, bad) = Dictionary::from_text("你\t1000\tni\n尼\t100\tni\n拟\t10\tni\n");
        assert_eq!(bad, 0);
        let mut engine = Engine::new(Arc::new(dict), Config::default());
        for ch in "ni".chars() {
            assert!(engine.process(Key::Letter(ch)).is_empty());
        }
        engine
    }

    /// 一次 `ni` 组合的发布前帧;10 万轮共用一份载荷(只加 `Arc`)。
    fn fixture_frame() -> PendingRankingFrame {
        let mut engine = fixture();
        engine.prepare_ranking_frame().expect("fixture 有组合")
    }

    /// 空草案页:交错测试只关心令牌与换页动作,不关心候选正文。
    fn blank_page(frame: &PendingRankingFrame, token: SealContextToken) -> MaterializedPage {
        let mut candidate = Candidate::whole(2, "你".to_string(), 1.0);
        candidate.words = vec!["你".to_string()];
        MaterializedPage {
            token,
            pipeline: FramePipeline::Publisher,
            candidates: vec![candidate],
            hidden: Vec::new(),
            hidden_reasons: Vec::new(),
            frame: frame.clone(),
            segment_spans: None,
            trace: None,
            installed_frame: Some(frame.input_frame.clone().with_seal(PageSealStamp {
                token,
                enhanced: true,
            })),
            aux: None,
            enhanced: true,
        }
    }

    /// 模拟的可见页与事务槽:换页动作在这里留下可核对的痕迹。
    struct HookPage {
        visible: Option<(u64, bool)>,
        swaps: u64,
        base_seals: u64,
        base_failures: u64,
        pending: bool,
    }

    impl HookPage {
        fn new(input_gen: u64, pending: bool) -> Self {
            Self {
                visible: Some((input_gen, false)),
                swaps: 0,
                base_seals: 0,
                base_failures: 0,
                pending,
            }
        }

        fn target(&mut self, live: SealGenerations) -> MockTarget<'_> {
            MockTarget {
                page: self,
                live,
                gate_closed: false,
            }
        }

        /// 门禁关闭的目标:用来证明「本键有效但这一页不该上」会改封基础页。
        fn gated(&mut self, live: SealGenerations) -> MockTarget<'_> {
            MockTarget {
                page: self,
                live,
                gate_closed: true,
            }
        }
    }

    struct MockTarget<'a> {
        page: &'a mut HookPage,
        live: SealGenerations,
        /// 门禁拒绝:本键仍有效,只是这一页不该上。
        gate_closed: bool,
    }

    impl SealTarget for MockTarget<'_> {
        fn live(&self) -> SealGenerations {
            self.live
        }

        fn swap_enhanced(&mut self, page: MaterializedPage) -> SealSwap {
            // 事务槽已经不是这个键的 Pending:一个字节都不许落地。
            if !self.page.pending {
                return SealSwap::NotPending;
            }
            let generation = page.token().generations().input_gen;
            if self.gate_closed || generation != self.live.input_gen {
                return SealSwap::Rejected;
            }
            self.page.visible = Some((generation, true));
            self.page.swaps = self.page.swaps.saturating_add(1);
            self.page.pending = false;
            SealSwap::Applied
        }

        fn seal_base(&mut self) -> bool {
            // 事务槽已经不是这个键的 Pending:封不上,只记一次失败尝试。
            if !self.page.pending {
                self.page.base_failures = self.page.base_failures.saturating_add(1);
                return false;
            }
            self.page.base_seals = self.page.base_seals.saturating_add(1);
            self.page.pending = false;
            true
        }

        fn visible_page(&self) -> Option<(u64, bool)> {
            self.page.visible
        }
    }

    /// 在独立窗口里静音 panic 输出。
    ///
    /// **不能**用 RAII 在 `Drop` 里恢复 hook:恢复本身在 unwind 中调用
    /// `panic::set_hook` 会触发 non-unwinding panic 并 abort 整个测试进程。
    /// 这里只在 `catch_unwind` 已经回收完之后立刻恢复。
    struct MutePanics(Option<Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>>);

    impl MutePanics {
        fn new() -> Self {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(|_| {}));
            Self(Some(previous))
        }

        fn restore(self) {
            std::panic::set_hook(self.0.expect("恢复之前的 panic hook"));
        }
    }

    const ROUNDS: u64 = 100_000;

    /// 10 万轮确定性交错:迟到、慢锁、代次漂移、新键接管、重复封口与 panic
    /// 全部覆盖;只有四条同时成立才允许换增强页,硬指标恒为 0。
    #[test]
    fn one_hundred_thousand_interleavings_never_break_the_seal() {
        let frame = fixture_frame();
        let slot = SealSlot::new();
        let epoch = Instant::now();
        let mut rng = 0x2026_1216_0BAD_F00Du64;

        let mut enhanced_rounds = 0u64;
        let mut late_rounds = 0u64;
        let mut drift_rounds = 0u64;
        let mut panic_rounds = 0u64;
        let mut late_draft_rounds = 0u64;
        let mut late_base_rounds = 0u64;
        let mut cancelled_rounds = 0u64;
        let mut taken_rounds = 0u64;
        let mut base_rounds = 0u64;
        let mut duplicate_rounds = 0u64;

        for round in 0..ROUNDS {
            let bits = next(&mut rng);
            let have_draft = bits & 1 != 0;
            // 0 = 无漂移;1..=7 = 七项之一;8 = 会话实例。
            let drift_index = ((bits >> 1) % 9) as u8;
            let late = (bits >> 5) & 1 != 0;
            let taken = (bits >> 6) & 1 != 0;
            let duplicate = (bits >> 7) & 1 != 0;
            let panic = (bits >> 8) % 8 == 0;
            let wait_us = (bits >> 12) % 1_500;

            // 每一轮的输入代次唯一:同一个封口槽也不会把两轮判成「重复封口」。
            let input_gen = 1_000_003 + round;
            let base_generations = SealGenerations {
                session_id: 7,
                incarnation: 3,
                input_gen,
                anchor_gen: 11,
                context_gen: 13,
                privacy_gen: 17,
                memory_gen: 19,
                policy_gen: 23,
                ..SealGenerations::default()
            };
            let deadline = epoch + Duration::from_micros(12_000);
            let mut live = base_generations;
            match drift_index {
                1 => live.session_id = live.session_id.wrapping_add(1),
                2 => live.incarnation = live.incarnation.wrapping_add(1),
                3 => live.input_gen = live.input_gen.wrapping_add(1),
                4 => live.anchor_gen = live.anchor_gen.wrapping_add(1),
                5 => live.context_gen = live.context_gen.wrapping_add(1),
                6 => live.privacy_gen = live.privacy_gen.wrapping_add(1),
                7 => live.memory_gen = live.memory_gen.wrapping_add(1),
                8 => live.policy_gen = live.policy_gen.wrapping_add(1),
                _ => {}
            }
            let token = SealContextToken::new(base_generations, deadline);
            // 评分按时返回:草案在截止线还剩 2ms 时就绪;之后等锁 `wait_us`,
            // `late` 再把等锁时间推过截止线。锁内取到的就是这个时刻。
            let ready_at = deadline - Duration::from_micros(2_000);
            let entered_at = ready_at
                + Duration::from_micros(wait_us)
                + if late {
                    Duration::from_micros(5_000)
                } else {
                    Duration::ZERO
                };
            let clock = || entered_at;

            let mut page = HookPage::new(input_gen, !taken);
            // 新键出发:上一轮令牌立刻置位,本轮拿到一把新的。
            let cancel = slot.begin_request();
            let cancelled = round % 7 == 0;
            if cancelled {
                cancel.cancel();
            }
            if cancelled {
                cancelled_rounds += 1;
            }
            if late {
                late_rounds += 1;
            }
            if drift_index != 0 {
                drift_rounds += 1;
            }
            if taken {
                taken_rounds += 1;
            }
            if !have_draft {
                base_rounds += 1;
            }

            if late && have_draft && !panic && !cancelled {
                late_draft_rounds += 1;
            }
            let verdict = if have_draft && panic {
                panic_rounds += 1;
                // 锁外草案构建 panic:引擎与基础页这条路径上没有任何写入,
                // 恢复后照实核对活代次,再安全回落基础页。
                let before = page.visible;
                let mute = MutePanics::new();
                let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> EnhancedPageDraft {
                        // 草案半成品在 panic 前已经拼好:目标就是证明它不会
                        // 碰到引擎/基础页,也不会留在任何可命中的中间态。
                        let _half = blank_page(&frame, token);
                        panic!("注入:锁外草案构造中 panic");
                    },
                ));
                // unwind 已经回收,此刻恢复 hook 不会触发 non-unwinding panic。
                mute.restore();
                assert!(poisoned.is_err(), "round {round}: 注入的 panic 必须被捕获");
                let intact = page.visible == before && page.swaps == 0;
                slot.note_draft_panic(intact);
                let mut target = page.target(live);
                slot.seal_base_with(token, SealFallback::DraftPanicked, clock, &mut target)
            } else if !have_draft {
                let mut target = page.target(live);
                slot.seal_base(token, clock, &mut target)
            } else if let Err(abort) = if cancelled {
                Err(DraftAbort::Cancelled)
            } else {
                Ok(EnhancedPageDraft::new(blank_page(&frame, token)))
            } {
                let mut target = page.target(live);
                slot.seal_base_with(token, SealFallback::Cancelled, clock, &mut target)
                    .tap(|_| assert_eq!(abort, DraftAbort::Cancelled))
            } else {
                let draft = EnhancedPageDraft::new(blank_page(&frame, token));
                let mut target = page.target(live);
                let first = slot.seal_enhanced(draft, clock, &mut target);
                // 只有第一次真的封上了(增强或基础),第二次才应被判重拒绝;
                // 第一次都被抛弃的轮次里,槽还没有为本帧封过,不存在「重复封口」。
                let sealed_once =
                    !matches!(first, SealVerdict::Abandoned(_) | SealVerdict::Duplicate);
                if duplicate && sealed_once {
                    // 同一帧的第二次尝试:锁内判重直接拒,页面一个字节都不动。
                    duplicate_rounds += 1;
                    let before = page.visible;
                    let again = EnhancedPageDraft::new(blank_page(&frame, token));
                    let mut target = page.target(live);
                    let second = slot.seal_enhanced(again, clock, &mut target);
                    assert_eq!(
                        second,
                        SealVerdict::Duplicate,
                        "round {round}: 二次封口必须被拒,实际 {second:?}"
                    );
                    assert_eq!(page.visible, before, "round {round}: 重复封口改动了可见页");
                }
                first
            };

            // ---- 独立于实现的判定 ----
            let admissible =
                have_draft && !panic && !cancelled && !late && drift_index == 0 && !taken;
            if admissible {
                enhanced_rounds += 1;
            }
            assert_eq!(
                verdict.enhanced(),
                admissible,
                "round {round}: verdict={verdict:?} bits={bits:#x}"
            );
            assert_eq!(
                page.visible,
                Some((input_gen, admissible)),
                "round {round}: 可见页与判定不一致"
            );
            assert!(page.swaps <= 1, "round {round}: 迟改/双封");
            assert_eq!(
                page.swaps,
                u64::from(admissible),
                "round {round}: 换页次数必须恰好等于允许次数"
            );
            if !admissible {
                assert_eq!(
                    page.visible,
                    Some((input_gen, false)),
                    "round {round}: 非增强轮改了可见页"
                );
                assert!(
                    page.base_seals <= 1,
                    "round {round}: 基础页被重复封口 {} 次",
                    page.base_seals
                );
            }
            if late && page.base_seals == 1 {
                late_base_rounds += 1;
            }
            match verdict {
                SealVerdict::Enhanced => {
                    assert_eq!(page.base_seals, 0, "round {round}: 增强轮不得再封基础页");
                }
                SealVerdict::Base(reason) | SealVerdict::BaseOverDeadline(reason) => {
                    assert_eq!(page.base_seals, 1, "round {round}: {reason:?}");
                }
                SealVerdict::Abandoned(reason) => {
                    assert_eq!(page.base_seals, 0, "round {round}: {reason:?}");
                }
                SealVerdict::Duplicate => {}
            }
        }

        // 场景覆盖:每一类都必须真的发生过,不能用大量跳过凑满 10 万轮。
        assert!(enhanced_rounds > 1_000, "enhanced={enhanced_rounds}");
        assert!(late_rounds > 1_000, "late={late_rounds}");
        assert!(drift_rounds > 1_000, "drift={drift_rounds}");
        assert!(panic_rounds > 500, "panic={panic_rounds}");
        assert!(cancelled_rounds > 1_000, "cancelled={cancelled_rounds}");
        assert!(taken_rounds > 1_000, "taken={taken_rounds}");
        assert!(base_rounds > 1_000, "base={base_rounds}");
        assert!(duplicate_rounds > 100, "duplicate={duplicate_rounds}");

        let audit = slot.audit();
        assert_eq!(audit.attempts, ROUNDS + duplicate_rounds);
        assert_eq!(audit.sealed_enhanced, enhanced_rounds);
        assert!(
            audit.late_after_deadline >= late_draft_rounds,
            "late_after_deadline={} < {late_draft_rounds}",
            audit.late_after_deadline
        );
        assert!(
            audit.base_over_deadline >= late_base_rounds,
            "base_over_deadline={} < {late_base_rounds}",
            audit.base_over_deadline
        );
        assert!(audit.draft_panicked >= panic_rounds);
        assert!(audit.rejected_duplicate >= duplicate_rounds);
        // 四项硬指标:迟改、陈旧落地、重复提交、panic 半截写入全为 0。
        assert!(audit.is_clean(), "封口硬指标不为 0: {audit:?}");
        assert_eq!(audit.late_reorder, 0);
        assert_eq!(audit.stale_apply, 0);
        assert_eq!(audit.duplicate_commit, 0);
        assert_eq!(audit.partial_mutation_on_panic, 0);
        // 只在显式 `--nocapture` 时打印:报告据此引用真实计数。
        eprintln!(
            "PKG19 seal interleavings: rounds={ROUNDS} enhanced={enhanced_rounds} \
             late={late_rounds} late_draft={late_draft_rounds} drift={drift_rounds} \
             panic={panic_rounds} cancelled={cancelled_rounds} taken={taken_rounds} \
             base={base_rounds} duplicate={duplicate_rounds} \
             sealed_base={} base_over_deadline={} audit_clean={}",
            audit.sealed_base,
            audit.base_over_deadline,
            audit.is_clean()
        );
    }

    /// 把「评分按时返回、但等锁越线」与「基础页自己越线」分开断言。
    #[test]
    fn a_reply_that_missed_the_lock_seals_base_and_records_the_timeout() {
        let frame = fixture_frame();
        let slot = SealSlot::new();
        let now = Instant::now();
        let deadline = now + Duration::from_millis(12);
        let generations = SealGenerations {
            session_id: 1,
            incarnation: 1,
            input_gen: frame.engine_revision,
            anchor_gen: 2,
            context_gen: 3,
            privacy_gen: 4,
            memory_gen: 5,
            policy_gen: 6,
            ..SealGenerations::default()
        };
        let token = SealContextToken::new(generations, deadline);
        let mut page = HookPage::new(generations.input_gen, true);
        // 评分在截止前 1ms 就回来了(草案已就绪),但等到锁时已经越线 1µs。
        let after_deadline = deadline + Duration::from_micros(1);
        let draft = EnhancedPageDraft::new(blank_page(&frame, token));
        let mut target = page.target(generations);
        let verdict = slot.seal_enhanced(draft, || after_deadline, &mut target);
        assert_eq!(
            verdict,
            SealVerdict::BaseOverDeadline(SealFallback::DeadlineCrossed),
            "越线只能封基础页"
        );
        assert_eq!(page.visible, Some((generations.input_gen, false)));
        assert_eq!(page.swaps, 0, "迟改必须为 0");
        assert_eq!(page.base_seals, 1);
        let audit = slot.audit();
        assert_eq!(audit.late_after_deadline, 1);
        assert_eq!(audit.base_over_deadline, 1);
        assert_eq!(audit.sealed_enhanced, 0);
        assert_eq!(audit.late_reorder, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 七项代次逐项漂移都必须拒换页;会话/输入之外仍然封同一帧的基础页。
    #[test]
    fn every_generation_drift_refuses_the_page_and_keeps_the_base_safe() {
        let frame = fixture_frame();
        let now = Instant::now();
        let cases = [
            (SealDrift::Session, 1u8),
            (SealDrift::Input, 2),
            (SealDrift::Anchor, 3),
            (SealDrift::Context, 4),
            (SealDrift::Privacy, 5),
            (SealDrift::Memory, 6),
            (SealDrift::Policy, 7),
        ];
        for (expected, which) in cases {
            let slot = SealSlot::new();
            let generations = SealGenerations {
                session_id: 9,
                incarnation: 2,
                input_gen: frame.engine_revision,
                anchor_gen: 30,
                context_gen: 40,
                privacy_gen: 50,
                memory_gen: 60,
                policy_gen: 70,
                ..SealGenerations::default()
            };
            let token = SealContextToken::new(generations, now + Duration::from_secs(1));
            let mut live = generations;
            match which {
                1 => live.session_id += 1,
                2 => live.input_gen += 1,
                3 => live.anchor_gen += 1,
                4 => live.context_gen += 1,
                5 => live.privacy_gen += 1,
                6 => live.memory_gen += 1,
                _ => live.policy_gen += 1,
            }
            let mut page = HookPage::new(generations.input_gen, true);
            let draft = EnhancedPageDraft::new(blank_page(&frame, token));
            let mut target = page.target(live);
            let verdict = slot.seal_enhanced(draft, || now, &mut target);
            assert_eq!(
                verdict,
                if expected.replaces_input() {
                    SealVerdict::Abandoned(SealFallback::Drift(expected))
                } else {
                    SealVerdict::Base(SealFallback::Drift(expected))
                },
                "{expected:?}"
            );
            assert_eq!(page.swaps, 0, "{expected:?}: 陈旧页不得落地");
            assert_eq!(page.visible, Some((generations.input_gen, false)));
            let audit = slot.audit();
            assert_eq!(audit.stale_apply, 0);
            assert_eq!(audit.late_reorder, 0);
            assert_eq!(audit.rejected_stale, 1, "{expected:?}");
        }
    }

    /// 隐私代与记忆代在草案构建之后变化:必须拒换页,零陈旧提交。
    #[test]
    fn a_privacy_or_memory_drift_after_the_draft_is_built_still_refuses() {
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let batch = uniform_batch(&frame);
        let now = Instant::now();
        for bump in [0u8, 1] {
            let token = SealContextToken::new(
                engine.seal_generations_for(1, 1, 0, 0),
                now + Duration::from_secs(1),
            );
            let base = ImmutableBasePage::freeze(frame.clone(), token);
            let draft = engine
                .build_enhanced_draft(
                    &base,
                    Some(&batch),
                    &RankFusion::default(),
                    &CancelToken::new(),
                )
                .expect("草案可构建");
            let mut live = engine.seal_generations_for(1, 1, 0, 0);
            if bump == 0 {
                live.privacy_gen = live.privacy_gen.wrapping_add(1);
            } else {
                live.memory_gen = live.memory_gen.wrapping_add(1);
            }
            let slot = SealSlot::new();
            let mut target = EngineTarget::new(&mut engine, live);
            let verdict = slot.seal_enhanced(draft, || now, &mut target);
            assert_eq!(
                verdict,
                SealVerdict::Base(SealFallback::Drift(if bump == 0 {
                    SealDrift::Privacy
                } else {
                    SealDrift::Memory
                }))
            );
            assert!(!target.swapped, "漂移后不得换页");
            assert!(slot.audit().is_clean());
        }
    }

    /// 新键在草案飞行途中接管事务槽:旧草案整份丢弃,一个字节都不落地。
    #[test]
    fn a_new_key_that_took_the_slot_abandons_the_draft() {
        let frame = fixture_frame();
        let slot = SealSlot::new();
        let now = Instant::now();
        let generations = SealGenerations {
            session_id: 3,
            incarnation: 1,
            input_gen: frame.engine_revision,
            anchor_gen: 1,
            context_gen: 1,
            privacy_gen: 1,
            memory_gen: 1,
            policy_gen: 1,
            ..SealGenerations::default()
        };
        let token = SealContextToken::new(generations, now + Duration::from_secs(1));
        let old = slot.begin_request();
        let draft = EnhancedPageDraft::new(blank_page(&frame, token));
        // 新键到达:同一把槽锁里先置位旧令牌,再发新令牌。
        let fresh = slot.begin_request();
        assert!(old.is_cancelled(), "新键必须立刻中止旧键无用功");
        assert!(!fresh.is_cancelled());
        assert!(old.check().is_err());
        let mut page = HookPage::new(generations.input_gen, false);
        let mut target = page.target(generations);
        let verdict = slot.seal_enhanced(draft, || now, &mut target);
        assert_eq!(
            verdict,
            SealVerdict::Abandoned(SealFallback::SlotNotPending),
            "事务槽已经换主时不得发布任何页"
        );
        assert_eq!(page.swaps, 0);
        assert_eq!(page.visible, Some((generations.input_gen, false)));
        let audit = slot.audit();
        assert_eq!(audit.abandoned, 1);
        assert_eq!(audit.sealed_base, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 真线程争同一把槽锁:增强页最多换一次,另一个只能被拒。
    #[test]
    fn concurrent_seals_of_one_frame_land_the_page_exactly_once() {
        for _ in 0..200 {
            let frame = fixture_frame();
            let now = Instant::now();
            let generations = SealGenerations {
                session_id: 11,
                incarnation: 1,
                input_gen: frame.engine_revision,
                anchor_gen: 1,
                context_gen: 1,
                privacy_gen: 1,
                memory_gen: 1,
                policy_gen: 1,
                ..SealGenerations::default()
            };
            let token = SealContextToken::new(generations, now + Duration::from_secs(1));
            let slot = Arc::new(SealSlot::new());
            let page = Arc::new(Mutex::new(HookPage::new(generations.input_gen, true)));
            let outcomes = Arc::new(Mutex::new(Vec::new()));
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    let slot = Arc::clone(&slot);
                    let page = Arc::clone(&page);
                    let outcomes = Arc::clone(&outcomes);
                    let frame = frame.clone();
                    scope.spawn(move || {
                        let draft = EnhancedPageDraft::new(blank_page(&frame, token));
                        let mut guard = page.lock().unwrap_or_else(|p| p.into_inner());
                        let mut target = guard.target(generations);
                        let verdict = slot.seal_enhanced(draft, || now, &mut target);
                        outcomes
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(verdict);
                    });
                }
            });
            let outcomes = outcomes.lock().unwrap_or_else(|p| p.into_inner());
            let enhanced = outcomes.iter().filter(|v| v.enhanced()).count();
            assert_eq!(enhanced, 1, "只能有一个增强页: {outcomes:?}");
            assert!(outcomes.contains(&SealVerdict::Duplicate), "{outcomes:?}");
            let page = page.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(page.swaps, 1);
            assert_eq!(page.visible, Some((generations.input_gen, true)));
        }
    }

    // ---- 真引擎:草案与同步发布逐位一致、panic 零污染、恰好封一次 ----

    fn uniform_batch(frame: &PendingRankingFrame) -> ScoreBatch {
        ScoreBatch {
            frame_identity: frame.frame_identity(),
            model_revision: 1,
            scores: frame
                .pool
                .iter()
                .map(|c| (c.id, ModelEvidence::left_context(1.0, 1, 1.0)))
                .collect(),
            completion_status: CompletionStatus::Complete,
        }
    }

    fn favor(frame: &PendingRankingFrame, keep: CandidateId) -> ScoreBatch {
        ScoreBatch {
            frame_identity: frame.frame_identity(),
            model_revision: 1,
            scores: frame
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
                .collect(),
            completion_status: CompletionStatus::Complete,
        }
    }

    /// 全量签名:顺序、文本、分数位模式与首位资格。
    fn signature(engine: &Engine) -> Vec<(String, u64, bool, bool)> {
        engine
            .candidates_detailed()
            .iter()
            .chain(engine.hidden_candidates())
            .map(|candidate| {
                (
                    candidate.text.clone(),
                    candidate.score.to_bits(),
                    candidate.full,
                    candidate.evidence_anchor,
                )
            })
            .collect()
    }

    struct EngineTarget<'a> {
        engine: &'a mut Engine,
        live: SealGenerations,
        swapped: bool,
        sealed_base: bool,
    }

    impl<'a> EngineTarget<'a> {
        fn new(engine: &'a mut Engine, live: SealGenerations) -> Self {
            Self {
                engine,
                live,
                swapped: false,
                sealed_base: false,
            }
        }
    }

    impl SealTarget for EngineTarget<'_> {
        fn live(&self) -> SealGenerations {
            self.live
        }

        fn swap_enhanced(&mut self, page: MaterializedPage) -> SealSwap {
            if self.engine.revision() != page.token().generations().input_gen {
                return SealSwap::Rejected;
            }
            assert!(self.engine.apply_sealed_page(page));
            self.swapped = true;
            SealSwap::Applied
        }

        fn swap_prepared(
            &mut self,
            page: MaterializedPage,
        ) -> (SealSwap, Option<crate::input_frame::RetiredPage>) {
            if self.engine.revision() != page.token().generations().input_gen {
                return (SealSwap::Rejected, None);
            }
            let retired = self.engine.install_prepared(page);
            self.swapped = true;
            (SealSwap::Applied, Some(retired))
        }

        fn seal_base(&mut self) -> bool {
            self.sealed_base = true;
            true
        }

        fn visible_page(&self) -> Option<(u64, bool)> {
            self.engine
                .rank_frame_engine_revision()
                .map(|generation| (generation, true))
        }
    }

    /// 锁外草案走完融合与发布后,落位结果必须与同步 `apply_score_batch`
    /// 逐位一致;同一帧只能封一次。
    #[test]
    fn a_sealed_enhanced_page_matches_the_synchronous_publisher_bit_for_bit() {
        let mut reference = fixture();
        let mut sealed = fixture();
        let frame = sealed.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let batch = favor(&frame, keep);
        let reference_frame = reference.prepare_ranking_frame().expect("有组合");
        let expected = reference.apply_score_batch_with_report(
            reference_frame,
            Some(&batch),
            &RankFusion::default(),
        );
        assert!(expected.applied, "{expected:?}");

        let now = Instant::now();
        let generations = sealed.seal_generations_for(1, 1, 0, 0);
        let token = SealContextToken::new(generations, now + Duration::from_secs(1));
        let base = ImmutableBasePage::freeze(frame.clone(), token);
        let cancel = CancelToken::new();
        let draft = sealed
            .build_enhanced_draft(&base, Some(&batch), &RankFusion::default(), &cancel)
            .expect("草案可构建");
        let slot = SealSlot::new();
        let mut target = EngineTarget::new(&mut sealed, generations);
        let verdict = slot.seal_enhanced(draft, || now, &mut target);
        assert_eq!(verdict, SealVerdict::Enhanced);
        assert!(target.swapped);
        assert_eq!(
            signature(&sealed),
            signature(&reference),
            "两条路必须逐位一致"
        );
        let published = sealed.candidates().into_iter().next();
        assert_eq!(published, expected.published_top1);
        assert_eq!(slot.audit().sealed_enhanced, 1);
        assert!(slot.audit().is_clean(), "{:?}", slot.audit());

        // 第二次尝试:锁内判重拒绝,页面一个字节都不动。
        let before = signature(&sealed);
        let again = sealed
            .build_enhanced_draft(&base, Some(&batch), &RankFusion::default(), &cancel)
            .expect("草案可重建");
        let mut target = EngineTarget::new(&mut sealed, generations);
        let second = slot.seal_enhanced(again, || now, &mut target);
        assert_eq!(second, SealVerdict::Duplicate);
        assert!(!target.swapped);
        assert_eq!(signature(&sealed), before, "重复封口不得改页");
        let audit = slot.audit();
        assert_eq!(audit.sealed_enhanced, 1);
        assert_eq!(audit.rejected_duplicate, 1);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 锁外草案 panic:引擎逐位不变,安全回落基础页,零半截写入。
    #[test]
    fn a_draft_panic_leaves_the_engine_bit_identical_and_falls_back_to_base() {
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let batch = uniform_batch(&frame);
        let now = Instant::now();
        let generations = engine.seal_generations_for(1, 1, 0, 0);
        let token = SealContextToken::new(generations, now + Duration::from_secs(1));
        let base = ImmutableBasePage::freeze(frame.clone(), token);
        let cancel = CancelToken::new();
        let before = signature(&engine);
        let before_generations = engine.seal_generations();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _draft = engine
                .build_enhanced_draft(&base, Some(&batch), &RankFusion::default(), &cancel)
                .expect("草案可构建");
            panic!("注入:锁外草案构造中 panic");
        }));
        assert!(poisoned.is_err());
        assert_eq!(signature(&engine), before, "草案 panic 污染了引擎状态");
        assert_eq!(
            engine.seal_generations(),
            before_generations,
            "草案 panic 改了活代次"
        );
        let slot = SealSlot::new();
        slot.note_draft_panic(engine.seal_generations() == before_generations);
        let mut target = EngineTarget::new(&mut engine, generations);
        let verdict = slot.seal_base_with(token, SealFallback::DraftPanicked, || now, &mut target);
        assert_eq!(verdict, SealVerdict::Base(SealFallback::DraftPanicked));
        assert!(target.sealed_base);
        assert_eq!(signature(&engine), before, "回落基础页不得改页");
        let audit = slot.audit();
        assert_eq!(audit.draft_panicked, 1);
        assert_eq!(audit.partial_mutation_on_panic, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 基础页物化与同步 `finalize_recompute(frame, None)` 逐位一致;
    /// 不在截止线之前换页时只封基础页。
    #[test]
    fn base_page_materialization_matches_the_synchronous_no_model_path() {
        let mut reference = fixture();
        let mut engine = fixture();
        let reference_frame = reference.prepare_ranking_frame().expect("有组合");
        assert!(reference.finalize_recompute(reference_frame, None));
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let now = Instant::now();
        let token = SealContextToken::new(
            engine.seal_generations_for(1, 1, 0, 0),
            now + Duration::from_secs(1),
        );
        let base = ImmutableBasePage::freeze(frame.clone(), token);
        let page = engine.materialize_base_page(&base);
        assert_eq!(page.token(), token, "基础页必须带同一份令牌");
        assert!(engine.apply_sealed_page(page));
        assert_eq!(signature(&engine), signature(&reference));
        assert_eq!(
            engine.candidates().into_iter().next(),
            reference.candidates().into_iter().next()
        );

        // 越线时只封基础页,可见页保持不变。
        let slot = SealSlot::new();
        let generations = engine.seal_generations_for(1, 1, 0, 0);
        let late_token = SealContextToken::new(generations, now);
        let before = signature(&engine);
        let mut target = EngineTarget::new(&mut engine, generations);
        let verdict = slot.seal_base(late_token, || now + Duration::from_micros(1), &mut target);
        assert_eq!(
            verdict,
            SealVerdict::BaseOverDeadline(SealFallback::NoDraft)
        );
        assert_eq!(signature(&engine), before);
        assert_eq!(slot.audit().base_over_deadline, 1);
        assert_eq!(slot.audit().sealed_enhanced, 0);
        assert!(slot.audit().is_clean());
    }

    /// 取消令牌在构建前/中透传:已取消的令牌不再构建草案。
    #[test]
    fn a_cancelled_token_never_builds_a_draft() {
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let batch = uniform_batch(&frame);
        let token = SealContextToken::new(
            engine.seal_generations_for(1, 1, 0, 0),
            Instant::now() + Duration::from_secs(1),
        );
        let base = ImmutableBasePage::freeze(frame, token);
        let cancel = CancelToken::new();
        cancel.cancel();
        let outcome =
            engine.build_enhanced_draft(&base, Some(&batch), &RankFusion::default(), &cancel);
        assert_eq!(outcome.err(), Some(DraftAbort::Cancelled));
        assert!(cancel.check().is_err());
    }

    /// 审计值是一个普通值对象:默认干净,任何一项违约都能被看见。
    #[test]
    fn the_audit_is_a_plain_value_and_reports_violations() {
        let clean = SealAudit::default();
        assert!(clean.is_clean());
        let dirty = SealAudit {
            late_reorder: 1,
            ..SealAudit::default()
        };
        assert!(!dirty.is_clean());
        let dirty = SealAudit {
            partial_mutation_on_panic: 1,
            ..SealAudit::default()
        };
        assert!(!dirty.is_clean());
    }

    /// 本键仍有效但这一页被门禁拒绝:同一次锁内改封基础页,不留下 Pending。
    #[test]
    fn a_gate_rejection_seals_the_base_in_the_same_critical_section() {
        let frame = fixture_frame();
        let slot = SealSlot::new();
        let now = Instant::now();
        let generations = SealGenerations {
            session_id: 5,
            incarnation: 1,
            input_gen: frame.engine_revision,
            anchor_gen: 2,
            context_gen: 2,
            privacy_gen: 2,
            memory_gen: 2,
            policy_gen: 2,
            ..SealGenerations::default()
        };
        let token = SealContextToken::new(generations, now + Duration::from_secs(1));
        let mut page = HookPage::new(generations.input_gen, true);
        let draft = EnhancedPageDraft::new(blank_page(&frame, token));
        let mut target = page.gated(generations);
        let verdict = slot.seal_enhanced(draft, || now, &mut target);
        assert_eq!(verdict, SealVerdict::Base(SealFallback::NoDraft));
        assert_eq!(page.swaps, 0);
        assert_eq!(page.base_seals, 1, "拒绝换页后必须同一次锁内封基础页");
        assert_eq!(page.visible, Some((generations.input_gen, false)));
        let audit = slot.audit();
        assert_eq!(audit.rejected_stale, 1);
        assert_eq!(audit.sealed_base, 1);
        assert_eq!(audit.sealed_enhanced, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 一千次真 panic 的锁外草案:引擎逐位不变,每次都安全回落基础页。
    #[test]
    fn a_thousand_real_draft_panics_leave_zero_partial_state() {
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let batch = uniform_batch(&frame);
        let now = Instant::now();
        let generations = engine.seal_generations_for(1, 1, 0, 0);
        let token = SealContextToken::new(generations, now + Duration::from_secs(60));
        let base = ImmutableBasePage::freeze(frame.clone(), token);
        let cancel = CancelToken::new();
        let slot = SealSlot::new();
        let before = signature(&engine);
        let before_generations = engine.seal_generations();
        for round in 0..1_000 {
            let mute = MutePanics::new();
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _draft = engine
                    .build_enhanced_draft(&base, Some(&batch), &RankFusion::default(), &cancel)
                    .expect("草案可构建");
                panic!("注入:第 {round} 轮锁外草案 panic");
            }));
            mute.restore();
            assert!(poisoned.is_err());
            assert_eq!(signature(&engine), before, "第 {round} 轮污染了候选表");
            assert_eq!(
                engine.seal_generations(),
                before_generations,
                "第 {round} 轮改了活代次"
            );
            slot.note_draft_panic(engine.seal_generations() == before_generations);
        }
        assert_eq!(signature(&engine), before);
        let audit = slot.audit();
        assert_eq!(audit.draft_panicked, 1_000);
        assert_eq!(audit.partial_mutation_on_panic, 0);
        assert_eq!(audit.stale_apply, 0);
        assert_eq!(audit.late_reorder, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 令牌只有一个截止来源:恰好落在截止点仍按时,晚 1µs 即越线。
    #[test]
    fn the_token_keeps_one_monotonic_deadline_and_a_single_boundary() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(12);
        let token = SealContextToken::new(SealGenerations::default(), deadline);
        assert_eq!(token.deadline(), deadline);
        assert!(!token.expired_at(deadline), "恰好落在截止点仍算按时");
        assert!(token.expired_at(deadline + Duration::from_nanos(1)));
        assert_eq!(token.remaining(deadline), Duration::ZERO);
        assert_eq!(token.remaining(now), Duration::from_millis(12));
        assert_eq!(
            token.remaining(deadline + Duration::from_secs(1)),
            Duration::ZERO
        );
        // 七项代次的比较顺序固定:重连优先于同实例内的任何漂移。
        let base = SealGenerations {
            session_id: 1,
            incarnation: 2,
            input_gen: 3,
            anchor_gen: 4,
            context_gen: 5,
            privacy_gen: 6,
            memory_gen: 7,
            policy_gen: 8,
            ..SealGenerations::default()
        };
        let all_moved = SealGenerations {
            session_id: 9,
            incarnation: 9,
            input_gen: 9,
            anchor_gen: 9,
            context_gen: 9,
            privacy_gen: 9,
            memory_gen: 9,
            policy_gen: 9,
            ..SealGenerations::default()
        };
        assert_eq!(base.first_mismatch(&all_moved), Some(SealDrift::Session));
        assert_eq!(base.first_mismatch(&base), None);
        for drift in [
            SealDrift::Session,
            SealDrift::Input,
            SealDrift::Anchor,
            SealDrift::Context,
            SealDrift::Privacy,
            SealDrift::Memory,
            SealDrift::Policy,
        ] {
            // 标签与序号稳定:报告与测试只引用它们。
            assert!(!drift.label().is_empty());
            assert!(drift.ordinal() < 7);
        }
    }

    /// 帧的逐字段签名:文本、基础分位模式与池身份。
    fn frozen_signature(frame: &PendingRankingFrame) -> Vec<(String, u64, usize)> {
        frame
            .pool
            .iter()
            .map(|candidate| {
                (
                    candidate.text.clone(),
                    candidate.legacy_score.to_bits(),
                    candidate.id.index(),
                )
            })
            .collect()
    }

    /// 一份确定的最终分数:目标候选 100,其余 0。
    fn final_scores(frame: &PendingRankingFrame, keep: CandidateId) -> Vec<(CandidateId, f64)> {
        frame
            .pool
            .iter()
            .map(|candidate| (candidate.id, if candidate.id == keep { 100.0 } else { 0.0 }))
            .collect()
    }

    /// 预建基础/增强页、索引、trace 与只读视图,然后固定数落位。
    #[test]
    fn a_frozen_draft_prebuilds_both_pages_index_view_and_installs_once() {
        let _guard = DRAFT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let target_text = frame.pool.get(keep).expect("候选在池里").text.clone();
        let scores = final_scores(&frame, keep);
        let now = Instant::now();
        let generations = engine.seal_generations_with_page(7, 3, 11, 101, 202, 1, 2);
        let token = SealContextToken::new(generations, now + Duration::from_secs(5));
        assert_eq!(token.instance(), 11);
        assert_eq!(token.seq(), 101);
        assert_eq!(token.visible_gen(), 202);
        assert_eq!(token.policy_generation(), generations.policy_gen);

        let frozen = engine.freeze_for_seal(&frame, token);
        let before = engine.candidates_detailed().to_vec();
        let prepared = frozen
            .build_draft(Some(&scores), &CancelToken::new())
            .expect("草案可构建");
        assert_eq!(prepared.token(), token);
        assert!(!prepared.base().is_empty());
        let enhanced = prepared.enhanced().expect("有增强页");
        assert_eq!(enhanced.len(), prepared.base().len());
        let index = prepared.index().expect("预建索引");
        assert_eq!(index.len(), enhanced.len());
        assert_eq!(index.first_index_of(&target_text), Some(0));
        let view = prepared.view().expect("预建只读视图");
        assert_eq!(view.token(), Some(token));
        assert!(view.enhanced());
        assert_eq!(view.entries().len(), enhanced.len());
        assert_eq!(view.entries()[0].text, target_text);

        let retired = engine.install_prepared(prepared);
        assert_eq!(
            retired
                .candidates
                .iter()
                .map(|c| c.text.clone())
                .collect::<Vec<_>>(),
            before.iter().map(|c| c.text.clone()).collect::<Vec<_>>(),
            "旧页必须原样交给 RetiredPage"
        );
        assert!(retired.input_frame.is_some());
        assert!(retired.rank_frame.is_some());
        assert_eq!(engine.candidates()[0], target_text);
        let identity = engine.current_page_identity().expect("有当前页");
        assert!(identity.enhanced);
        assert!(identity.sealed);
        assert_eq!(identity.token, Some(token));
        assert_eq!(identity.generations.instance, 11);
        assert_eq!(identity.generations.seq, 101);
        assert_eq!(identity.generations.visible_gen, 202);
        assert_eq!(identity.page_id, 202);
        assert_eq!(identity.actions.len(), engine.candidates().len());
        assert_eq!(identity.actions[0].text, target_text);
        assert_eq!(engine.install_page_token(), Some(token));
    }

    /// 失败/主动选择基础页时只落基础页;增强页整份丢弃。
    #[test]
    fn selecting_base_never_installs_the_enhanced_page() {
        let _guard = DRAFT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let scores = final_scores(&frame, keep);
        let token = SealContextToken::new(
            engine.seal_generations_with_page(1, 1, 9, 10, 11, 0, 0),
            Instant::now() + Duration::from_secs(5),
        );
        let frozen = engine.freeze_for_seal(&frame, token);
        let mut prepared = frozen
            .build_draft(Some(&scores), &CancelToken::new())
            .expect("草案可构建");
        assert!(prepared.has_enhanced());
        prepared.choose_base();
        let retired = engine.install_prepared(prepared);
        assert!(!retired.is_empty());
        assert!(
            retired.unused.is_some(),
            "未选中的增强页必须随 RetiredPage 离开临界区"
        );
        let identity = engine.current_page_identity().expect("有当前页");
        assert!(!identity.enhanced, "选择基础页时不得换增强页");
        assert_eq!(engine.candidates()[0], "你");
    }

    /// 任意阶段 panic:冻结帧、基础页与引擎逐字段不变。
    #[test]
    fn a_panic_in_any_draft_stage_leaves_the_base_page_bit_identical() {
        let _guard = DRAFT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let scores = final_scores(&frame, keep);
        let token = SealContextToken::new(
            engine.seal_generations_with_page(2, 2, 12, 13, 14, 0, 0),
            Instant::now() + Duration::from_secs(5),
        );
        let frozen = engine.freeze_for_seal(&frame, token);
        let frame_before = frozen_signature(&frame);
        let engine_before = signature(&engine);
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::input_frame::DRAFT_PANIC_AT.store(0, std::sync::atomic::Ordering::Release);
            }
        }
        for stage in 1..=5 {
            let _reset = Reset;
            crate::input_frame::DRAFT_PANIC_AT.store(stage, std::sync::atomic::Ordering::Release);
            let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = frozen.build_draft(Some(&scores), &CancelToken::new());
            }));
            assert!(poisoned.is_err(), "stage {stage} 必须注入 panic");
            assert_eq!(
                frozen_signature(&frame),
                frame_before,
                "stage {stage} 改了冻结帧"
            );
            assert_eq!(signature(&engine), engine_before, "stage {stage} 改了引擎");
        }
    }

    /// 构造完的增强页直接走 seal_prepared:旧页随返回值离开临界区。
    #[test]
    fn seal_prepared_returns_the_retired_page_for_out_of_lock_destruction() {
        let _guard = DRAFT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let scores = final_scores(&frame, keep);
        let now = Instant::now();
        let generations = engine.seal_generations_with_page(4, 2, 21, 22, 23, 3, 4);
        let token = SealContextToken::new(generations, now + Duration::from_secs(5));
        let frozen = engine.freeze_for_seal(&frame, token);
        let prepared = frozen
            .build_draft(Some(&scores), &CancelToken::new())
            .expect("草案可构建");
        let before = engine.candidates();
        let slot = SealSlot::new();
        let mut target = EngineTarget::new(&mut engine, generations);
        let (verdict, retired) = slot.seal_prepared(prepared, || now, &mut target);
        assert_eq!(verdict, SealVerdict::Enhanced);
        let retired = retired.expect("增强换页必须交回旧页");
        assert_eq!(
            retired
                .candidates
                .iter()
                .map(|c| c.text.clone())
                .collect::<Vec<_>>(),
            before
        );
        assert!(target.swapped);
        assert_eq!(slot.audit().sealed_enhanced, 1);
        assert!(slot.audit().is_clean());
        let identity = engine.current_page_identity().expect("有当前页");
        assert_eq!(identity.generations.seq, 22);
        assert_eq!(identity.generations.instance, 21);
        assert_eq!(identity.page_id, 23);
    }

    /// 策略单调代在页大小变化时前进,而输入代次不动。
    #[test]
    fn policy_generation_is_monotonic_and_independent_of_input_revision() {
        let mut engine = fixture();
        let first = engine.seal_generations();
        engine.set_page_size(9);
        let second = engine.seal_generations();
        assert_eq!(first.input_gen, second.input_gen, "页大小不推进输入代");
        assert!(
            second.policy_gen > first.policy_gen,
            "策略代必须前进: {} -> {}",
            first.policy_gen,
            second.policy_gen
        );
        assert_ne!(first.policy, second.policy, "策略快照必须不同");
        // 同一策略重复采样不再推进。
        assert_eq!(engine.seal_generations().policy_gen, second.policy_gen);
    }

    /// 策略快照变化(页大小)必须拒换页;不是哈希或指针比较。
    #[test]
    fn a_policy_snapshot_change_rejects_the_prepared_page() {
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let scores = final_scores(&frame, keep);
        let now = Instant::now();
        let token = SealContextToken::new(
            engine.seal_generations_with_page(1, 1, 1, 1, 1, 0, 0),
            now + Duration::from_secs(5),
        );
        let frozen = engine.freeze_for_seal(&frame, token);
        let draft = frozen
            .build_draft(Some(&scores), &CancelToken::new())
            .expect("草案可构建")
            .into_enhanced_draft()
            .expect("有增强");
        engine.set_page_size(9);
        let mut live = token.generations();
        live.policy = engine.seal_generations().policy;
        let slot = SealSlot::new();
        let mut page = HookPage::new(live.input_gen, true);
        let mut target = page.target(live);
        let verdict = slot.seal_enhanced(draft, || now, &mut target);
        assert_eq!(
            verdict,
            SealVerdict::Base(SealFallback::Drift(SealDrift::Policy))
        );
        assert_eq!(page.swaps, 0);
        assert_eq!(page.visible, Some((live.input_gen, false)));
    }

    /// 非法分数(越界/非有限)在锁外就被拒;基础页仍是唯一回退。
    #[test]
    fn invalid_scores_abort_without_touching_the_page() {
        let _guard = DRAFT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let token = SealContextToken::new(
            engine.seal_generations_with_page(1, 1, 1, 1, 1, 0, 0),
            Instant::now() + Duration::from_secs(5),
        );
        let frozen = engine.freeze_for_seal(&frame, token);
        let bad = [
            (CandidateId(999), 1.0),
            (frame.pool.iter().next().unwrap().id, f64::NAN),
        ];
        assert_eq!(
            frozen.build_draft(Some(&bad), &CancelToken::new()).err(),
            Some(DraftAbort::BatchRejected)
        );
        assert!(
            frozen
                .build_draft(Some(&[]), &CancelToken::new())
                .expect("空分数组只交基础页")
                .enhanced()
                .is_none()
        );
    }

    /// 帧冻结后即使引擎被移动/继续变化,草案仍只读冻结数据。
    #[test]
    fn a_frozen_input_is_independent_of_the_live_engine() {
        let _guard = DRAFT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut engine = fixture();
        let frame = engine.prepare_ranking_frame().expect("有组合");
        let keep = frame.pool.iter().next().expect("有候选").id;
        let scores = final_scores(&frame, keep);
        let token = SealContextToken::new(
            engine.seal_generations_with_page(1, 1, 1, 1, 1, 0, 0),
            Instant::now() + Duration::from_secs(5),
        );
        let frozen = engine.freeze_for_seal(&frame, token);
        drop(engine);
        let prepared = frozen
            .build_draft(Some(&scores), &CancelToken::new())
            .expect("引擎已丢弃仍可构建");
        assert_eq!(prepared.token(), token);
        assert!(prepared.has_enhanced());
    }

    /// 10 万轮七维逐项漂移 + 序号/可见代 ABA:旧页绝不回灌。
    #[test]
    fn one_hundred_thousand_aba_and_drift_rounds_never_restore_an_old_page() {
        let slot = SealSlot::new();
        let epoch = Instant::now();
        let mut rng = 0x2026_1217_5EA1_ABAu64;
        let mut last_seq = 0u64;
        let mut last_visible = 0u64;
        let mut stale_rounds = 0u64;
        let mut drifted = [0u64; 7];
        let mut sealed = 0u64;

        for round in 0..100_000u64 {
            let bits = next(&mut rng);
            let drift = ((bits >> 1) % 8) as u8;
            let aba_seq = (bits >> 20) & 1 == 0 && last_seq > 0;
            let aba_visible = (bits >> 21) & 1 == 0 && last_visible > 0;
            let seq = if aba_seq {
                (bits >> 3) % last_seq + 1
            } else {
                last_seq + 1
            };
            let visible_gen = if aba_visible {
                (bits >> 9) % last_visible + 1
            } else {
                last_visible + 1
            };
            let generations = SealGenerations {
                session_id: 3,
                incarnation: 2,
                instance: 19,
                input_gen: 1_000_000 + round,
                seq,
                anchor_gen: 31,
                context_gen: 41,
                context_sequence: 5,
                context_epoch: 6,
                visible_gen,
                privacy_gen: 51,
                memory_gen: 61,
                memory_revision: 7,
                memory_index_revision: 8,
                policy_gen: 71,
                policy: SealPolicy::default(),
            };
            let token = SealContextToken::new(generations, epoch + Duration::from_secs(60));
            let mut live = generations;
            match drift {
                1 => live.session_id += 1,
                2 => live.input_gen += 1,
                3 => live.anchor_gen += 1,
                4 => live.context_gen += 1,
                5 => live.privacy_gen += 1,
                6 => live.memory_gen += 1,
                7 => live.policy_gen += 1,
                _ => {}
            }
            let stale = (seq != 0 && seq <= last_seq)
                || (visible_gen != 0 && visible_gen <= last_visible && aba_visible);
            let mut page = HookPage::new(generations.input_gen, true);
            let mut target = page.target(live);
            let verdict = slot.seal_base(token, || epoch, &mut target);
            if stale {
                stale_rounds += 1;
                let expected = if drift == 1 {
                    // 重连优先于 ABA:换会话时先报会话漂移。
                    SealVerdict::Abandoned(SealFallback::Drift(SealDrift::Session))
                } else {
                    SealVerdict::Abandoned(SealFallback::StaleSequence)
                };
                assert_eq!(verdict, expected, "round {round}: ABA 旧令牌必须被拒");
                assert_eq!(page.base_seals, 0);
            } else {
                last_seq = seq;
                last_visible = visible_gen;
                if drift == 1 || drift == 2 {
                    assert!(
                        matches!(verdict, SealVerdict::Abandoned(SealFallback::Drift(_))),
                        "round {round}: {verdict:?}"
                    );
                } else {
                    assert!(verdict.sealed_base(), "round {round}: {verdict:?}");
                    sealed += 1;
                }
                if drift != 0 {
                    drifted[usize::from(drift - 1)] += 1;
                }
            }
        }
        assert!(stale_rounds > 1_000, "stale={stale_rounds}");
        assert!(sealed > 1_000, "sealed={sealed}");
        assert!(drifted.iter().all(|&count| count > 1_000), "{drifted:?}");
        assert!(slot.audit().is_clean(), "{:?}", slot.audit());
        eprintln!(
            "PKG19 ABA rounds=100000 stale={stale_rounds} sealed={sealed} drifted={drifted:?} \
             attempts={} audit_clean={}",
            slot.audit().attempts,
            slot.audit().is_clean()
        );
    }

    /// 并发测试共享的静音锁:测试注入点会改进程级静态,必须串行。
    static DRAFT_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 小工具:`tap` 只用来在表达式里断言,不改变值。
    trait Tap: Sized {
        fn tap(self, f: impl FnOnce(&Self)) -> Self {
            f(&self);
            self
        }
    }

    impl<T> Tap for T {}
}
