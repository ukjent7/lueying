//! 输入会话的跨平台内核。
//!
//! Windows 的 TSF 宿主与 macOS 的 InputMethodKit 外壳各自管按键怎么进来、
//! 文本怎么写回去;会话里"引擎状态怎么变成候选视图""模型要拿什么输入"
//! 这两件事两边一样,放在这里共用。
//!
//! 生产构建只保留两件事:[`refresh`] 把引擎状态同步成候选视图,
//! [`PoolSnapshot`] / [`pool_snapshot`] 把**发布前**的原始候选池交给模型。
//! 旧的下标准入、近似族预筛与两档模型的最终决策(`Snapshot`、`snapshot`、
//! `decide_unified`、`decide_settled` 等)只在 `bench-api` 构建里编译,
//! 供历史对照;生产只有一条排序发布链。

#![deny(missing_docs)]

use crate::{Candidate, Engine, Mode, PendingRankingFrame};
use lueying_protocol::SessionView;
use lueying_ranking::{CandidateId, PoolRevision, SurroundingContext};
#[cfg(any(test, feature = "bench-api"))]
use lueying_rerank::ContextRank;
use lueying_rerank::Fact;
#[cfg(feature = "bench-api")]
use lueying_rerank::{Rerank, UnifiedDecision};

/// 光标附近保留的字符数;更长的拼音串只留这一段。
const WINDOW: usize = 12;

/// 重排要用的输入快照;没有组合时是 `None`。
#[derive(Clone, Debug, Default)]
#[cfg(any(test, feature = "bench-api"))]
pub struct Snapshot {
    /// 左邻上下文;空串表示没有可用上下文。
    pub context: String,
    /// 组合按键原始串。
    pub raw: String,
    /// 发起时的引擎版本号,用来判断推理结果是否已经过期。
    pub revision: u64,
    /// 确认仍紧邻当前输入的上屏词;只有宿主原文、没有已知词界时留空。
    pub adjacent_word: Option<String>,
    /// 候选文本。
    pub texts: Vec<String>,
    /// 与候选一一对应的事实。
    pub facts: Vec<Fact>,
    /// 候选是否覆盖整个组合输入;逐条与 `texts` 对齐。
    pub full: Vec<bool>,
    /// 逐候选的信道元数据,供 V2 决策头构造 34 维特征。
    pub meta: Vec<lueying_rerank::decision::ChannelMeta>,
}

/// 把引擎状态同步成候选视图。
///
/// 光标可在拼音串中移动:编辑时在光标处插标记,长串只留光标附近一段,
/// 免得标记被候选窗的单行截断。光标在末尾时不插标记,只留末尾一段。
pub fn refresh(engine: &Engine, view: &mut SessionView) {
    if let Some(comp) = engine.composition() {
        let cursor = comp.cursor.min(comp.raw.len());
        let len = comp.raw.len();
        let mut raw = String::new();
        if cursor < len {
            let start = cursor.saturating_sub(WINDOW);
            let end = (cursor + WINDOW).min(len);
            if start > 0 {
                raw.push('…');
            }
            raw.push_str(&comp.raw[start..cursor]);
            raw.push('|');
            raw.push_str(&comp.raw[cursor..end]);
            if end < len {
                raw.push('…');
            }
        } else if len <= WINDOW * 2 {
            raw.push_str(&comp.raw);
        } else {
            raw.push('…');
            raw.push_str(&comp.raw[len - WINDOW * 2..]);
        }
        view.raw = raw;
        view.preedit = comp.raw.clone();
    } else {
        view.raw.clear();
        view.preedit.clear();
    }
    let (texts, hints): (Vec<String>, Vec<String>) = engine
        .candidates_detailed()
        .iter()
        .map(|candidate| {
            (
                candidate.text.clone(),
                candidate.hint.clone().unwrap_or_default(),
            )
        })
        .unzip();
    view.candidates = texts;
    view.hints = hints;
    view.page = engine.page();
    view.page_size = engine.page_size();
    view.highlight = engine.highlight();
    view.publication_revision = engine.publication_revision();
    // 发布名单来自当前候选池的前缀,适配层按同一顺序分配 ID。
    view.candidate_ids = (0..view.candidates.len())
        .map(|index| u32::try_from(index).unwrap_or(u32::MAX))
        .collect();
    view.chinese = engine.mode() == Mode::Chinese;
    view.fullwidth = engine.fullwidth();
}

/// 候选及其事实的一次快照;没有组合时返回 `None`。
#[cfg(any(test, feature = "bench-api"))]
pub fn snapshot(engine: &Engine) -> Option<Snapshot> {
    let comp = engine.composition()?;
    let candidates = engine.candidates_detailed();
    let context = engine.context();
    let key_len = comp.raw.len();
    Some(Snapshot {
        context: context.to_string(),
        adjacent_word: engine.adjacent_word(),
        raw: comp.raw.clone(),
        revision: engine.revision(),
        texts: candidates.iter().map(|c| c.text.clone()).collect(),
        full: candidates.iter().map(|c| c.full).collect(),
        meta: candidates
            .iter()
            .map(|c| channel_meta(c, key_len))
            .collect(),
        facts: candidates.iter().map(candidate_fact).collect(),
    })
}

/// 发布前候选池快照。
///
/// 与 [`Snapshot`] 不同,这里装的是唯一发布器**之前**的原始召回池:没有经过
/// 整句预算(5 条)、近似家族预算(2 条)与 128 条展示截断。`ids`、
/// `pool_revision`、`privacy_generation` 与候选池逐条对齐,供评分服务按
/// [`CandidateId`] 回填批次,再用 `Engine::finalize_recompute` 一次性发布。
#[derive(Clone, Debug, Default)]
pub struct PoolSnapshot {
    /// 组合按键原始串。
    pub raw: String,
    /// 有效左文;右文见 [`Self::surrounding`]。
    pub context: String,
    /// 完整双侧上下文;`Unknown` 与确认空串严格区分。
    pub surrounding: SurroundingContext,
    /// 候选池版本;与 [`Self::engine_revision`] 同步。
    pub pool_revision: PoolRevision,
    /// 建立帧时的引擎版本。
    pub engine_revision: u64,
    /// 建立帧时的用户词库版本。
    pub memory_revision: u64,
    /// 建立帧时的隐私代次。
    pub privacy_generation: u64,
    /// 与 `texts` 逐条对齐的池内身份。
    pub ids: Vec<CandidateId>,
    /// 发布前全部候选文本,按召回顺序。
    pub texts: Vec<String>,
    /// 与 `texts` 一一对应的事实。
    pub facts: Vec<Fact>,
    /// 候选是否覆盖整个组合输入;逐条与 `texts` 对齐。
    pub full: Vec<bool>,
    /// 逐候选的信道元数据。
    pub meta: Vec<lueying_rerank::decision::ChannelMeta>,
    /// 基础分(旧排序分),与 `ids` 逐条对齐。
    pub base_scores: Vec<f64>,
}

/// 从发布前帧构建原始候选池快照。
///
/// 模型因此能看见被发布预算收起的候选:返回条数是候选池条数,而不是
/// `Engine::candidates()` 的发布条数。
pub fn pool_snapshot(frame: &PendingRankingFrame) -> PoolSnapshot {
    let key_len = frame.input_frame.raw.len();
    let candidates = &frame.raw_candidates;
    debug_assert_eq!(
        candidates.len(),
        frame.pool.len(),
        "原始候选与候选池必须逐条对齐"
    );
    PoolSnapshot {
        raw: frame.input_frame.raw.clone(),
        context: frame.left_context.clone(),
        surrounding: frame.context.clone(),
        pool_revision: frame.pool_revision,
        engine_revision: frame.engine_revision,
        memory_revision: frame.memory_revision.0,
        privacy_generation: frame.privacy_generation,
        ids: frame.pool.iter().map(|candidate| candidate.id).collect(),
        texts: candidates.iter().map(|c| c.text.clone()).collect(),
        facts: candidates.iter().map(candidate_fact).collect(),
        full: candidates.iter().map(|c| c.full).collect(),
        meta: candidates
            .iter()
            .map(|c| channel_meta(c, key_len))
            .collect(),
        base_scores: frame.base_scores.iter().map(|&(_, score)| score).collect(),
    }
}

/// 从发布前帧构建重排快照。
///
/// 文本与事实按原始召回池顺序,不经过展示预算;`revision` 是帧的引擎版本。
/// 专为「先看完整池再评分」的模型路径准备。
#[cfg(any(test, feature = "bench-api"))]
pub fn snapshot_from_frame(frame: &PendingRankingFrame) -> Snapshot {
    let key_len = frame.input_frame.raw.len();
    let candidates = &frame.raw_candidates;
    Snapshot {
        context: frame.left_context.clone(),
        adjacent_word: frame.adjacent_word.clone(),
        raw: frame.input_frame.raw.clone(),
        revision: frame.engine_revision,
        texts: candidates.iter().map(|c| c.text.clone()).collect(),
        full: candidates.iter().map(|c| c.full).collect(),
        meta: candidates
            .iter()
            .map(|c| channel_meta(c, key_len))
            .collect(),
        facts: candidates.iter().map(candidate_fact).collect(),
    }
}

/// 逐候选的信道元数据,供 V2 决策头构造 34 维特征。
fn channel_meta(candidate: &Candidate, key_len: usize) -> lueying_rerank::decision::ChannelMeta {
    lueying_rerank::decision::ChannelMeta {
        wlen: candidate.words.len(),
        exact: candidate.exact,
        sentence: candidate.sentence,
        edits: candidate.edits,
        freq: candidate.freq,
        correction: candidate.correction,
        completion: candidate.completion,
        key_len,
    }
}

/// 逐候选的事实,与 `Snapshot::texts` 一一对应。
fn candidate_fact(candidate: &Candidate) -> Fact {
    Fact {
        answers_key: candidate.full
            && !candidate.rejected
            && !candidate.no_learn
            && !candidate.weaker_reading
            && !candidate.needs_clause_prefix,
        trusted_dictionary_hit: candidate.trusted,
        score: candidate.score as f32,
        // 信道代价按学习前的原始读法报:模糊组减价是用户习惯,对模型应
        // 如实报告读法改动量,否则习惯分会被重排目标里的 −CHANNEL_WEIGHT
        // 放大成「这条模糊读法很干净」,在没见过的句子上劫持首选。
        channel: (candidate.channel + candidate.relief) as f32,
        personal: candidate.personal as f32,
        locked: candidate.learned_enough() || candidate.attested_context,
        edited: candidate.edits > 0,
        composed: candidate.words.len() > 1,
        charwise: candidate.words.len() > 1
            && candidate.words.iter().all(|word| word.chars().count() == 1),
        lexical_evidence: candidate.lexical_evidence,
        evidence_anchor: candidate.evidence_anchor,
    }
}

/// 快捷候选与置顶词固定在插入位置,重排不能把它们换走:换走了空格上屏的
/// 就会是另一个词。
#[cfg(any(test, feature = "bench-api"))]
pub fn pinned_candidates(engine: &Engine) -> bool {
    engine
        .candidates_detailed()
        .iter()
        .any(|candidate| candidate.quick || candidate.pinned)
}

/// 8M 按键重排只在有左邻上下文时才有意义:没有上下文时它只能按句子自身
/// 打分,共享语料上比引擎原序弱 7.6 个百分点。
#[cfg(any(test, feature = "bench-api"))]
pub fn sync_worthwhile(snapshot: &Snapshot) -> bool {
    !snapshot.context.is_empty()
}

/// 有上文时重排多个候选,不挪动未参与比较的槽位;相邻词会再做连接/断句对照。
#[cfg(feature = "bench-api")]
pub fn rank_context(rerank: &mut Rerank, snapshot: &Snapshot) -> Vec<usize> {
    rank_context_with_gap(rerank, snapshot).order
}

/// 同次重排附带前两名分差;缺少可比候选时不报告置信度。
#[cfg(feature = "bench-api")]
pub fn rank_context_with_gap(rerank: &mut Rerank, snapshot: &Snapshot) -> ContextRank {
    let texts: Vec<&str> = snapshot.texts.iter().map(String::as_str).collect();
    rerank.rank_with_local_context(
        &snapshot.context,
        &texts,
        &snapshot.facts,
        snapshot.adjacent_word.as_deref(),
    )
}

#[cfg(any(test, feature = "bench-api"))]
fn admission_indices(snapshot: &Snapshot) -> Vec<usize> {
    use lueying_ranking::near_text_signatures;
    use std::collections::HashMap;

    let count = snapshot.texts.len();
    if !snapshot.facts.iter().any(|fact| fact.composed) {
        return (0..count).collect();
    }
    let mut indices = vec![0];
    let mut families = HashMap::new();
    let mut sizes = Vec::new();
    let mut deferred = Vec::new();
    let mut other = Vec::new();
    for (index, fact) in snapshot.facts.iter().enumerate() {
        let full = snapshot.full[index];
        if full && fact.composed && fact.answers_key {
            let text = &snapshot.texts[index];
            let family = near_text_signatures(text)
                .filter_map(|key| families.get(&key).copied())
                .min()
                .unwrap_or_else(|| {
                    let family = sizes.len();
                    for signature in near_text_signatures(text) {
                        families.entry(signature).or_insert(family);
                    }
                    sizes.push(0);
                    family
                });
            sizes[family] += 1;
            if index != 0 {
                if sizes[family] <= 2 {
                    indices.push(index);
                } else {
                    deferred.push(index);
                }
            }
        } else if index != 0 {
            if full && (fact.composed || fact.trusted_dictionary_hit || fact.personal > 0.0) {
                indices.push(index);
            } else {
                other.push(index);
            }
        }
    }
    indices.extend(deferred);
    indices.extend(other);
    indices
}

/// 一体化零停顿决策:同步档模型一次完成重排、剪枝与首位提升裁决。
///
/// 快照的信道元数据喂给 34 维 V2 决策头;没有决策头时退化为纯 LM 重排。
/// 剪枝阈值由调用方给定,生产默认 [`lueying_rerank::UNIFIED_MONDRIAN_DEFAULT`]。
#[cfg(feature = "bench-api")]
pub fn decide_unified(
    rerank: &mut Rerank,
    head: Option<&lueying_rerank::decision::DecisionHead>,
    snapshot: &Snapshot,
    thresholds: lueying_rerank::decision::MondrianThresholds,
) -> UnifiedDecision {
    let count = snapshot.texts.len();
    if snapshot.facts.len() != count || snapshot.full.len() != count {
        return UnifiedDecision::default();
    }
    let indices = admission_indices(snapshot);
    let texts: Vec<_> = indices
        .iter()
        .map(|&i| snapshot.texts[i].as_str())
        .collect();
    let facts: Vec<_> = indices.iter().map(|&i| snapshot.facts[i]).collect();
    let meta: Vec<_> = indices
        .iter()
        .map(|&i| snapshot.meta.get(i).copied().unwrap_or_default())
        .collect();
    let full: Vec<_> = indices.iter().map(|&i| snapshot.full[i]).collect();
    let mut result = rerank.decide_unified_realtime_v2(
        &snapshot.context,
        &texts,
        &facts,
        Some(&meta),
        snapshot.adjacent_word.as_deref(),
        lueying_rerank::UNIFIED_BUDGET,
        &full,
        head,
        thresholds,
        None,
    );
    for index in result.order.iter_mut().chain(&mut result.pruned) {
        *index = indices[*index];
    }
    result.promote = result.promote.map(|index| indices[index]);
    for (index, _) in &mut result.remove_probs {
        *index = indices[*index];
    }
    result.compared = result
        .compared
        .iter()
        .map(|&index| indices[index])
        .collect();
    result
}

/// [`rank_context`] 的预筛版:停顿决策由小模型(每键同步档)先从更深的
/// 候选池里挑出比选窗口,再由本模型裁决。
#[cfg(feature = "bench-api")]
pub fn rank_context_prefiltered(
    rerank: &mut Rerank,
    prefilter: &mut Rerank,
    snapshot: &Snapshot,
) -> Vec<usize> {
    let texts: Vec<&str> = snapshot.texts.iter().map(String::as_str).collect();
    rerank
        .rank_with_local_context_prefiltered(
            &snapshot.context,
            &texts,
            &snapshot.facts,
            snapshot.adjacent_word.as_deref(),
            Some(prefilter),
        )
        .order
}

/// 双模型的选择性停顿门槛。没有有效分差时仍允许原来的 25M 回退。
#[cfg(any(test, feature = "bench-api"))]
pub fn can_skip_25m(snapshot: &Snapshot, ranking: &ContextRank) -> bool {
    const AMBIGUOUS_GAP: f32 = 2.0;
    ranking.gap.is_some_and(|gap| {
        gap.is_finite()
            && (gap > AMBIGUOUS_GAP
                || !ranking
                    .order
                    .iter()
                    .take(3)
                    .any(|&i| snapshot.facts[i].edited))
    })
}

/// 25M 停顿重排:模型直接给出最终顺序,没有上下文也能用。
#[cfg(feature = "bench-api")]
pub fn decide_settled(rerank: &mut Rerank, snapshot: &Snapshot) -> Option<usize> {
    let texts: Vec<&str> = snapshot.texts.iter().map(String::as_str).collect();
    rerank.decide_settled_with_local_context(
        &snapshot.context,
        &texts,
        &snapshot.facts,
        snapshot.adjacent_word.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::{Config, Engine, Key};
    use lueying_dict::Dictionary;

    use super::*;

    fn engine() -> Engine {
        Engine::new(Arc::new(Dictionary::builtin()), Config::default())
    }

    fn composed() -> Engine {
        let mut engine = engine();
        for key in ['n', 'i', 'h', 'a', 'o'] {
            engine.process(Key::Letter(key));
        }
        engine
    }

    #[test]
    fn admission_reserves_the_window_for_distinct_compositions() {
        let (candidate_budget, node_budget) = lueying_rerank::UNIFIED_BUDGET;
        let mut texts: Vec<_> = ('\u{4e00}'..='\u{9fff}')
            .take(node_budget)
            .map(|ch| format!("我们{ch}天再约时间聊"))
            .collect();
        let distinct = texts.len();
        texts.push("这件事就拜托你了谢谢".into());
        let count = texts.len();
        let snapshot = Snapshot {
            texts,
            full: vec![true; count],
            facts: vec![
                Fact {
                    composed: true,
                    answers_key: true,
                    ..Fact::default()
                };
                count
            ],
            ..Snapshot::default()
        };

        let indices = admission_indices(&snapshot);
        assert_eq!(indices[..3], [0, 1, distinct]);
        assert_eq!(indices[3..], (2..distinct).collect::<Vec<_>>());
        assert!(!((0..count).take(candidate_budget)).any(|i| i == distinct));
        let prefixes: std::collections::HashSet<_> = indices[..3]
            .iter()
            .flat_map(|&i| {
                let text = &snapshot.texts[i];
                text.char_indices()
                    .map(move |(at, ch)| &text[..at + ch.len_utf8()])
            })
            .collect();
        assert!(prefixes.len() < node_budget);
    }

    #[test]
    fn refresh_fills_the_view() {
        let engine = composed();
        let mut view = SessionView::default();
        refresh(&engine, &mut view);
        assert_eq!(view.raw, "nihao");
        assert!(!view.preedit.is_empty(), "内联文本应当有内容");
        let expected = engine.candidates_detailed().len();
        assert_eq!(view.candidates.len(), expected);
        assert_eq!(view.hints.len(), expected);
        assert!(view.chinese);
    }

    #[test]
    fn refresh_clears_the_view_without_composition() {
        let engine = engine();
        let mut view = SessionView::default();
        refresh(&engine, &mut view);
        assert!(view.raw.is_empty());
        assert!(view.preedit.is_empty());
        assert!(view.candidates.is_empty());
    }

    #[test]
    fn snapshot_needs_a_composition() {
        assert!(snapshot(&engine()).is_none());
        let engine = composed();
        let snap = snapshot(&engine).expect("有组合");
        let expected = engine.candidates_detailed().len();
        assert_eq!(snap.texts.len(), expected);
        assert_eq!(snap.facts.len(), expected);
    }

    #[test]
    fn frame_snapshot_carries_the_prepublication_pool() {
        let mut engine = composed();
        let published = snapshot(&engine).expect("有组合");
        let frame = engine.prepare_recompute().expect("有组合");
        let from_frame = snapshot_from_frame(&frame);
        let pool = pool_snapshot(&frame);

        // 同一输入、同一版本、同一上下文;只是名单变成发布前的完整池。
        assert_eq!(from_frame.raw, published.raw);
        assert_eq!(from_frame.context, published.context);
        assert_eq!(from_frame.adjacent_word, published.adjacent_word);
        assert_eq!(from_frame.revision, frame.engine_revision);
        assert_eq!(pool.raw, published.raw);
        assert_eq!(pool.surrounding, frame.context);
        assert_eq!(pool.privacy_generation, frame.privacy_generation);
        assert_eq!(pool.base_scores.len(), frame.len());

        // 池覆盖已发布名单:发布只可能是原始池的子集。
        assert!(from_frame.texts.len() >= published.texts.len());
        for text in &published.texts {
            assert!(
                from_frame.texts.iter().any(|candidate| candidate == text),
                "{text} 不在发布前池里"
            );
        }
        assert_eq!(from_frame.texts.len(), from_frame.facts.len());
        assert_eq!(from_frame.texts.len(), from_frame.meta.len());
        assert_eq!(from_frame.texts.len(), from_frame.full.len());

        // 同一候选的事实与元数据与发布路径完全一致。
        for (index, text) in published.texts.iter().enumerate() {
            let at = from_frame
                .texts
                .iter()
                .position(|candidate| candidate == text)
                .expect("发布候选必须在原始池里");
            assert_eq!(from_frame.facts[at].score, published.facts[index].score);
            assert_eq!(from_frame.facts[at].channel, published.facts[index].channel);
            assert_eq!(
                from_frame.facts[at].composed,
                published.facts[index].composed
            );
        }

        // 池内身份按召回顺序连续编号,并与池版本同步。
        let ids: Vec<u32> = pool.ids.iter().map(|id| id.0).collect();
        assert_eq!(ids, (0..ids.len() as u32).collect::<Vec<_>>());
        assert_eq!(pool.pool_revision, PoolRevision(frame.engine_revision));
    }

    #[test]
    fn sync_needs_context() {
        let mut snap = Snapshot::default();
        assert!(!sync_worthwhile(&snap));
        snap.context = "今天".into();
        assert!(sync_worthwhile(&snap));
    }

    #[test]
    fn selective_25m_requires_both_a_close_score_and_a_likely_correction() {
        let mut snap = Snapshot {
            facts: vec![Fact::default(); 4],
            ..Snapshot::default()
        };
        snap.facts[3].edited = true;
        let mut rank = ContextRank {
            order: vec![0, 1, 2, 3],
            gap: Some(2.0),
        };
        assert!(can_skip_25m(&snap, &rank));
        rank.order.swap(2, 3);
        assert!(!can_skip_25m(&snap, &rank));
        rank.gap = Some(2.01);
        assert!(can_skip_25m(&snap, &rank));
        for gap in [None, Some(f32::NAN)] {
            rank.gap = gap;
            assert!(!can_skip_25m(&snap, &rank));
        }
    }

    #[test]
    fn plain_composition_has_no_pinned_candidate() {
        assert!(!pinned_candidates(&composed()));
    }

    #[test]
    fn reorder_moves_only_scored_slots_and_space_commits_the_new_head() {
        let mut engine = composed();
        let mut fixed = crate::query::Candidate::whole(5, "固定", 0.0);
        fixed.no_learn = true;
        engine.cands = vec![
            crate::query::Candidate::whole(5, "甲", 0.0),
            fixed,
            crate::query::Candidate::whole(5, "乙", 0.0),
            crate::query::Candidate::whole(5, "丙", 0.0),
        ];
        let before = engine.revision();
        assert!(!engine.reorder_candidates(&[2, 1, 0]));
        assert!(!engine.reorder_candidates(&[2, 0, 0]));
        assert_eq!(engine.revision(), before);
        assert!(engine.reorder_candidates(&[3, 0, 2]));
        assert_eq!(engine.candidates(), ["丙", "固定", "甲", "乙"]);
        assert_ne!(engine.revision(), before);
        assert!(
            engine
                .process(Key::Space)
                .into_iter()
                .any(|event| matches!(event, crate::Event::Commit(text) if text == "丙"))
        );
    }
    #[test]
    fn mixed_input_keeps_the_complete_syllable_during_automatic_ranking() {
        use crate::Event;
        let words = "改一下\t1\tgai'yi'xia\n关爱\t50000\tguan'ai\n一下\t50000\tyi'xia\n";
        let typed = |keys: &str| {
            let mut engine =
                Engine::new(Arc::new(Dictionary::from_text(words).0), Config::default());
            engine.set_context("我们要多");
            for key in keys.chars() {
                engine.process(if key == '\'' {
                    Key::Punct(key)
                } else {
                    Key::Letter(key)
                });
            }
            engine
        };
        let mut engine = typed("gaiyx");
        let snap = snapshot(&engine).unwrap();
        assert_eq!(snap.texts[0], "改一下");
        assert!(snap.facts[0].answers_key);
        let weaker = snap
            .texts
            .iter()
            .position(|s| s == "关爱一下")
            .expect("仍可选择的次级读法");
        assert!(engine.candidates_detailed()[weaker].full);
        assert!(!snap.facts[weaker].answers_key);
        assert!(!engine.promote(weaker));
        assert!(!engine.reorder_candidates(&[weaker, 0]));
        assert_eq!(engine.pick(weaker), [Event::Commit("关爱一下".into())]);
        let explicit = snapshot(&typed("g'aiyx")).unwrap();
        assert_eq!(explicit.raw, "g'aiyx");
        let index = explicit.texts.iter().position(|s| s == "关爱一下").unwrap();
        assert!(explicit.facts[index].answers_key);
    }
    #[test]
    fn a_fresh_clause_prefers_openers_but_particles_remain_selectable() {
        let words = "吧\t9000\tba\n把\t3000\tba\n不\t15000\tbu\n吗\t7000\tma\n妈\t3000\tma\n啊\t7000\ta\n阿\t3000\ta\n呢\t1000\tne\n";
        let (dict, bad) = Dictionary::from_text(words);
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let typed = |context: &str, keys: &str| {
            let mut engine = Engine::new(Arc::clone(&dict), Config::default());
            engine.set_context(context);
            for key in keys.chars() {
                engine.process(Key::Letter(key));
            }
            engine
        };
        for context in ["", "上句。", "上句！ “", "上句\n  "] {
            let mut engine = typed(context, "ba");
            let snap = snapshot(&engine).unwrap();
            assert_eq!(snap.texts[0], "把");
            let particle = snap.texts.iter().position(|s| s == "吧").unwrap();
            assert!(!snap.facts[particle].answers_key);
            assert!(!engine.promote(particle));
            assert_eq!(engine.pick(particle), [crate::Event::Commit("吧".into())]);
        }
        for (context, keys, expected) in [
            ("", "b", "不"),
            ("", "ma", "妈"),
            ("", "a", "啊"),
            ("", "ne", "呢"),
            ("我们走", "ba", "吧"),
            ("可以", "ma", "吗"),
        ] {
            let engine = typed(context, keys);
            let snap = snapshot(&engine).unwrap();
            assert_eq!(snap.texts[0], expected);
            assert!(snap.facts[0].answers_key);
        }
    }
}
