//! Q2:长句候选分布与个人学习的 Phase 2 门禁。
//!
//! 蓝图 13.3/13.4 把「普通组合整句 ≤5 条、同族 ≤2 条」固定为发布硬预算:
//! 个人加分、学习、词典可信、近期选择与模型重排都不能扩大预算。没有入选的
//! 组合整句进入 `Engine::hidden_candidates()`,不进入普通翻页列表。
//!
//! 这组测试同时覆盖所有正常发布路径:无模型、学习后、模型重排后、剪枝后、
//! 预测与近期选择召回,以及不同页大小。

use std::collections::HashSet;
use std::sync::Arc;

use lueying_ranking::{
    Candidate as RankedCandidate, CandidatePool, Coverage, InputCoverage, Language,
    LexicalEvidence, LexicalForm, PublishPolicy, PublishRequest, RankedCandidate as Ranking,
    Reading, ReadingKind, Source, Split,
};

use crate::{Config, Engine, Key, Script, features};
use lueying_dict::Dictionary;

use super::common::{DICT, engine, rank_of, type_in};

const LONG_RAW: &str = "wojintiantianqihenbucuo";
const LONG_TARGET: &str = "我今天天气很不错";
const MAX_COMPOSITIONS: usize = 5;

/// 发布名单里真正参与竞争的组合整句条数。只看覆盖与最优切分,不看学习或
/// 个人加分(蓝图 13.4)。
fn published_compositions(engine: &Engine) -> usize {
    engine
        .candidates_detailed()
        .iter()
        .filter(|cand| {
            cand.full
                && cand.words.len() > 1
                && !cand.quick
                && !cand.verbatim_english
                && cand.action.is_none()
        })
        .count()
}

#[test]
fn long_sentence_is_reachable_and_identity_is_unique() {
    let mut engine = engine();
    type_in(&mut engine, "", LONG_RAW);
    let trace = engine.trace_explain(LONG_TARGET).expect("trace");
    assert!(trace.found, "target missing: {trace:?}");
    assert!(trace.first_loss.is_none(), "{trace:?}");
    assert!(trace.detail.is_some());

    let raw_len = engine
        .composition()
        .map(|comp| comp.raw.trim_end_matches('\'').len())
        .unwrap_or_default();
    let mut identities = HashSet::new();
    for cand in engine.candidates_detailed() {
        if let (Some(&(start, _)), Some(&(_, end))) = (cand.spans.first(), cand.spans.last()) {
            assert!(start <= end, "bad span {:?} for {}", cand.spans, cand.text);
            assert!(
                end <= raw_len,
                "span end {end} > raw {raw_len}: {}",
                cand.text
            );
        }
        assert!(
            identities.insert((
                cand.text.clone(),
                cand.spans.last().map_or(0, |span| span.1)
            )),
            "duplicate identity {}",
            cand.text
        );
    }

    let full = engine
        .candidates_detailed()
        .iter()
        .filter(|cand| cand.full)
        .count();
    let composed = published_compositions(&engine);
    let hidden = engine.hidden_candidates().len();
    let first_page = engine.page_size().min(engine.candidates_detailed().len());
    assert!(full > 0);
    assert!(composed > 0);
    assert!(hidden > 0, "the long input must hit the composition budget");
    assert!(first_page > 0, "blank first page");
    assert!(
        composed <= MAX_COMPOSITIONS,
        "published {composed} whole compositions"
    );
    eprintln!(
        "Q2: candidates={} full={full} published_compositions={composed} hidden={hidden} target_rank={:?}",
        engine.candidates_detailed().len(),
        rank_of(&engine, LONG_TARGET)
    );
}

#[test]
fn page_sizes_keep_a_non_blank_first_page_and_absolute_budget() {
    for size in [3, 5, 7, 9] {
        let mut engine = engine();
        engine.set_page_size(size);
        type_in(&mut engine, "", LONG_RAW);
        let shown = engine.candidates_detailed().len();
        assert!(shown > 0, "page size {size}: no candidates");
        assert_eq!(engine.page(), 0);
        assert_eq!(engine.page_size(), size);
        assert!(
            published_compositions(&engine) <= MAX_COMPOSITIONS,
            "page size {size} changed the composition budget: {:?}",
            engine.candidates()
        );
        let first_page = size.min(shown);
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .take(first_page)
                .all(|cand| !cand.text.is_empty()),
            "page size {size}: empty text on first page"
        );
    }
}

#[test]
fn learning_does_not_evict_the_long_sentence() {
    let mut engine = engine();
    {
        let mut user = engine.user.write().unwrap();
        for _ in 0..8 {
            user.learn("jintian", "今天");
            user.learn("tianqi", "天气");
            user.learn("bucuo", "不错");
        }
    }
    type_in(&mut engine, "", LONG_RAW);
    let trace = engine.trace_explain(LONG_TARGET).expect("trace");
    assert!(trace.found, "learned words evicted the target: {trace:?}");
    assert!(trace.first_loss.is_none(), "{trace:?}");
    assert!(
        published_compositions(&engine) <= MAX_COMPOSITIONS,
        "learning expanded the composition budget: {:?}",
        engine.candidates()
    );
}

#[test]
fn model_reordering_cannot_expand_the_composition_budget() {
    let mut engine = engine();
    type_in(&mut engine, "", LONG_RAW);
    // 模型只能看到已发布候选;交换前两条完整候选后,发布会再次执行预算。
    assert!(engine.apply_unified_decision(&[1, 0], &[], None));
    assert!(
        published_compositions(&engine) <= MAX_COMPOSITIONS,
        "model order expanded the composition budget: {:?}",
        engine.candidates()
    );
    let budget = engine.hidden_candidates().len();
    let _ = engine.reorder_candidates(
        &(0..engine.candidates_detailed().len())
            .rev()
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        engine.hidden_candidates().len(),
        budget,
        "republication must not resurrect hidden compositions"
    );
    assert!(published_compositions(&engine) <= MAX_COMPOSITIONS);
}

/// 用户报告的核心场景:局部学习/个人加分不能让整句绕过 5 条预算。
#[test]
fn learning_on_production_assets_keeps_the_composition_budget() {
    let Some((dict, gram)) = super::common::real_assets() else {
        return;
    };
    let mut engine = super::common::real_engine(&dict, &gram, "");
    {
        let mut user = engine.user.write().unwrap();
        for _ in 0..8 {
            user.learn("jin'tian", "今天");
            user.learn("tian'qi", "天气");
            user.learn("bu'cuo", "不错");
        }
    }
    for ch in LONG_RAW.chars() {
        let _ = engine.process(Key::Letter(ch));
    }
    assert!(
        published_compositions(&engine) <= MAX_COMPOSITIONS,
        "learning expanded the composition budget: {}",
        published_compositions(&engine)
    );
    assert!(!engine.hidden_candidates().is_empty());
    let trace = engine.trace_explain(LONG_TARGET).expect("trace");
    assert!(trace.found, "learned words evicted the target: {trace:?}");
}

#[test]
fn unreachable_target_is_attributed_before_publication() {
    let mut engine = engine();
    type_in(&mut engine, "", LONG_RAW);
    let trace = engine.trace_explain("我今天天气很不好").expect("trace");
    assert!(!trace.found);
    let loss = trace
        .first_loss
        .expect("missing target must have a loss point");
    assert!(
        loss.stage < crate::TraceStage::Publication,
        "unexpected late loss: {loss:?}"
    );
    assert!(
        matches!(
            loss.stage,
            crate::TraceStage::DictionaryLookup
                | crate::TraceStage::NodePrune
                | crate::TraceStage::BeamPrune
                | crate::TraceStage::PathRecombine
                | crate::TraceStage::PoolMerge
        ),
        "{loss:?}"
    );
}

#[test]
fn long_sentence_baseline_on_production_assets() {
    let Some((dict, gram)) = super::common::real_assets() else {
        return;
    };
    let mut engine = super::common::real_engine(&dict, &gram, "");
    for ch in LONG_RAW.chars() {
        let _ = engine.process(Key::Letter(ch));
    }
    let trace = engine.trace_explain(LONG_TARGET).expect("trace");
    assert!(trace.found, "production baseline lost target: {trace:?}");
    assert!(trace.first_loss.is_none());
    assert!(
        published_compositions(&engine) <= MAX_COMPOSITIONS,
        "production published {} compositions",
        published_compositions(&engine)
    );
    eprintln!(
        "Q2 production: target_rank={:?} candidates={} full={} compositions={} hidden={}",
        rank_of(&engine, LONG_TARGET),
        engine.candidates_detailed().len(),
        engine
            .candidates_detailed()
            .iter()
            .filter(|cand| cand.full)
            .count(),
        published_compositions(&engine),
        engine.hidden_candidates().len()
    );
}

#[test]
fn long_sentence_uses_the_shared_test_dictionary() {
    // 防止某个未来改动让上面的用例悄悄跑在空词典上。
    let shared = Arc::new(Dictionary::from_text(DICT).0);
    assert!(
        shared
            .lookup_exact("jin'tian")
            .iter()
            .any(|e| e.word == "今天")
    );
    let mut engine = Engine::new(super::common::dict(), Config::default())
        .with_modules(Arc::new(features::builtins(Script::Simplified)));
    type_in(&mut engine, "", LONG_RAW);
    assert!(!engine.candidates().is_empty());
}

fn composed(text: &str, rank: usize) -> RankedCandidate {
    let mut candidate = RankedCandidate::new(text, Source::Composition);
    candidate.language = Language::Chinese;
    candidate.coverage = InputCoverage::whole(text.len(), text.len(), 8);
    candidate.reading = Reading {
        kind: ReadingKind::FullPinyin,
        exact: true,
        ..Reading::default()
    };
    let chars: Vec<char> = text.chars().collect();
    let mid = chars.len() / 2;
    candidate.split = Split {
        words: vec![chars[..mid].iter().collect(), chars[mid..].iter().collect()],
        syllables: vec![(0, 1); 8],
    };
    candidate.lexical = LexicalEvidence {
        has_composition: true,
        primary_form: LexicalForm::Composed {
            word_count: 2,
            single_char_count: 0,
        },
        ..LexicalEvidence::default()
    };
    candidate.legacy_score = -(rank as f64);
    candidate
}

fn publisher(ranked: &[RankedCandidate]) -> (CandidatePool, Vec<Ranking>) {
    let pool = CandidatePool::with_candidates(Default::default(), ranked.iter().cloned());
    let order: Vec<Ranking> = pool
        .iter()
        .map(|candidate| Ranking {
            id: candidate.id,
            score: candidate.legacy_score,
        })
        .collect();
    (pool, order)
}

#[test]
fn publisher_caps_ordinary_sentences_even_with_personal_bonus_or_learning() {
    let mut ranked = Vec::new();
    for index in 0..300u32 {
        let ch = char::from_u32('一' as u32 + index).expect("char");
        let mut candidate = composed(&format!("今天{ch}"), index as usize);
        // 局部个人加分、学习与词典可信都不得扩大整句预算。
        candidate.personal.component_gain = 100.0;
        candidate.learning.learned = true;
        candidate.dictionary.trusted_reading = true;
        ranked.push(candidate);
    }
    let (pool, order) = publisher(&ranked);
    let policy = PublishPolicy::default();
    let publication = lueying_ranking::publish(PublishRequest {
        pool: &pool,
        ranked: &order,
        page_size: 5,
        policy: &policy,
    });
    assert_eq!(
        publication.ids.len(),
        MAX_COMPOSITIONS,
        "personal bonuses must not expand the composition budget"
    );
    assert!(publication.hidden.len() >= 290);
}

#[test]
fn publisher_caps_a_near_family_without_transitive_closure() {
    let anchors = [
        "他家电话是多少啊",
        "她家电话是多少啊",
        "塔家电话是多少啊",
        "牠家电话是多少啊",
    ];
    let mut ranked: Vec<RankedCandidate> = anchors
        .iter()
        .enumerate()
        .map(|(index, text)| composed(text, index))
        .collect();
    for candidate in &mut ranked {
        candidate.learning.key = Some("ta'jia'dian'hua'shi'duo'shao'a".to_string());
        candidate.split.syllables = vec![(0, 1); 8];
        candidate.coverage.consumed_units = 8;
    }
    let (pool, order) = publisher(&ranked);
    let policy = PublishPolicy::default();
    let publication = lueying_ranking::publish(PublishRequest {
        pool: &pool,
        ranked: &order,
        page_size: 5,
        policy: &policy,
    });
    assert_eq!(publication.ids.len(), 2, "family budget");
    assert!(
        publication
            .hidden_reasons
            .contains(&lueying_ranking::LossReason::FamilyBudget)
    );
}

#[test]
fn recent_pick_obeys_the_composition_budget() {
    let mut predicted = composed("联想词", 0);
    predicted.coverage.kind = Coverage::Prediction;
    let mut ranked = vec![predicted];
    for index in 0..8u32 {
        let ch = char::from_u32('一' as u32 + index).expect("char");
        let mut recent = composed(&format!("近期选择{ch}"), index as usize + 1);
        recent.source = Source::RecentPick;
        recent.personal.recent_pick = true;
        ranked.push(recent);
    }
    let (pool, order) = publisher(&ranked);
    let publication = lueying_ranking::publish(PublishRequest {
        pool: &pool,
        ranked: &order,
        page_size: 5,
        policy: &PublishPolicy::default(),
    });
    // 预测覆盖不吃整句预算;近期选择仍是组合整句,必须竞争同一份 5 条预算。
    assert_eq!(
        publication.ids.len(),
        1 + MAX_COMPOSITIONS,
        "{:?}",
        publication
    );
    assert_eq!(publication.hidden.len(), 3);
    assert!(
        publication
            .hidden_reasons
            .iter()
            .all(|reason| *reason == lueying_ranking::LossReason::CompositionBudget)
    );
}
