//! 追踪器本身的性质:关闭时不改变候选;模型剪枝的第一次丢失归因正确。

use crate::{Engine, TraceStage, trace};
use lueying_ranking::{LanguageEvidence, PoolRevision};

use super::common::{engine, type_into};

fn plain_ba() -> Engine {
    let mut engine = crate::Engine::new(super::common::dict(), crate::Config::default())
        .with_modules(std::sync::Arc::new(crate::features::builtins(
            crate::Script::Simplified,
        )));
    type_into(&mut engine, "ba");
    engine
}

#[test]
fn tracing_never_changes_the_published_candidates() {
    let plain = plain_ba();
    let mut traced = engine();
    type_into(&mut traced, "ba");
    assert_eq!(plain.candidates(), traced.candidates());
    assert_eq!(
        plain
            .candidates_detailed()
            .iter()
            .map(|cand| (cand.text.clone(), cand.score))
            .collect::<Vec<_>>(),
        traced
            .candidates_detailed()
            .iter()
            .map(|cand| (cand.text.clone(), cand.score))
            .collect::<Vec<_>>()
    );
    let report = traced.trace_report().expect("trace report");
    for cand in traced.candidates_detailed() {
        // 同一文字可以有不同的消费终点;按文字加切分定位同一条候选。
        let detail = report
            .details
            .iter()
            .find(|detail| detail.text == cand.text && detail.spans == cand.spans)
            .expect("candidate detail");
        assert_eq!(detail.language_evidence, cand.language_evidence);
        assert_eq!(detail.merged_paths, cand.merged_paths);
    }
}

#[test]
fn stage_ranks_are_recorded_for_ba() {
    let mut engine = engine();
    type_into(&mut engine, "ba");
    let summary = engine
        .trace_report()
        .expect("report")
        .merge_summary
        .expect("decode merge summary");
    assert!(summary.equivalent_merged > 0, "{summary:?}");
    assert!(summary.independent_whole > 0, "{summary:?}");
    let trace = engine.trace_explain("吧").expect("trace");
    assert!(trace.found);
    assert!(trace.first_loss.is_none());
    for stage in [
        TraceStage::DictionaryLookup,
        TraceStage::BeamPrune,
        TraceStage::PoolMerge,
        TraceStage::FastRank,
        TraceStage::Publication,
    ] {
        assert!(
            trace.ranks.contains_key(&stage),
            "missing {stage:?}: {trace:?}"
        );
    }
    assert_eq!(trace.ranks.get(&TraceStage::Publication), Some(&2));
    let candidate = engine
        .trace_report()
        .unwrap()
        .candidate("吧")
        .expect("candidate");
    assert_eq!(candidate.published_rank, Some(2));
    assert!(candidate.node_rank.is_some());
    assert!(candidate.beam_rank.is_some());
    assert!(candidate.pool_rank.is_some());
    assert!(candidate.fast_rank.is_some());
}

#[test]
fn model_prune_is_the_first_loss() {
    let mut engine = engine();
    type_into(&mut engine, "gongshi");
    let texts = engine.candidates();
    // 选一条模型真正能剪掉的普通整串候选;Phase 2 起被整句预算收起的
    // 组合整句不在发布名单里,不能再拿它当模型剪枝样本。
    let pruned = (1..texts.len())
        .find(|&index| {
            engine.prunable(index)
                && texts.iter().filter(|text| **text == texts[index]).count() == 1
        })
        .expect("a prunable candidate with a unique text");
    let target = texts[pruned].clone();
    assert!(engine.prunable(pruned), "candidate {pruned} is protected");
    let compared = vec![0, pruned];
    let order = compared.clone();
    let decision = lueying_rerank::UnifiedDecision {
        order,
        compared,
        pruned: vec![pruned],
        ..lueying_rerank::UnifiedDecision::default()
    };
    assert!(
        engine.apply_unified_decision_traced(&decision),
        "decision did not apply"
    );
    let trace = engine.trace_explain(&target).expect("trace");
    assert!(!trace.found, "{trace:?}");
    let loss = trace.first_loss.expect("loss");
    assert_eq!(loss.stage, TraceStage::Fusion, "{loss:?}");
    assert_eq!(loss.reason, crate::LossReason::ModelRejected, "{loss:?}");
    assert_eq!(trace.ranks.get(&TraceStage::ModelAdmission), Some(&2));
}

#[test]
fn missing_english_is_attributed_to_the_module_boundary() {
    let mut engine = engine();
    type_into(&mut engine, "ba");
    // 纯召回后 `bad` 仍在候选池里(只是不在首屏);真正没有召回的词才归因到
    // 模块边界。
    let trace = engine.trace_explain("zebra").expect("trace");
    assert!(!trace.found, "unexpected english candidate: {trace:?}");
    let loss = trace.first_loss.expect("loss");
    assert_eq!(loss.stage, TraceStage::Publication, "{loss:?}");
    assert_eq!(
        loss.reason,
        crate::LossReason::EnglishPrefixBudget,
        "{loss:?}"
    );
}

#[test]
fn model_update_without_a_decision_keeps_the_report_unattributed() {
    let mut engine = engine();
    type_into(&mut engine, "ba");
    engine.note_ranking_status(trace::ModelStatus::TimedOut);
    let report = engine.trace_report().expect("report");
    assert_eq!(report.model_status, trace::ModelStatus::TimedOut);
    let trace = engine.trace_explain("吧").expect("trace");
    assert!(trace.found && trace.first_loss.is_none());
}

/// 开启追踪时 `CandidateDetail` 必须能读到字符分、词级增益、右边界与句末明细。
#[test]
fn candidate_detail_carries_language_breakdown() {
    let mut cand = crate::query::Candidate::whole(4, "计算", -3.0);
    cand.language_evidence = LanguageEvidence {
        char_score: -1.5,
        lexical: -2.0,
        word_gain: 0.75,
        left_gram: 0.5,
        word_pair: 0.25,
        virtual_delta: 0.125,
        full_cover: 0.0625,
        boundary: 0.5,
        right_word: 0.25,
        right_char: 0.25,
        end_of_clause: 0.5,
    };
    cand.merged_paths = 2;
    let view = crate::candidate_pool::LegacyView {
        revision: PoolRevision(0),
        raw: "jisuan",
        query: "ji'suan",
        raw_to_query: &[],
    };
    let detail = trace::CandidateDetail::of(&cand, &view);
    assert_eq!(detail.language_evidence, cand.language_evidence);
    assert_eq!(
        detail.language_evidence.char_score.to_bits(),
        (-1.5f64).to_bits()
    );
    assert_eq!(
        detail.language_evidence.word_gain.to_bits(),
        0.75f64.to_bits()
    );
    assert_eq!(
        detail.language_evidence.right_word.to_bits(),
        0.25f64.to_bits()
    );
    assert_eq!(
        detail.language_evidence.right_char.to_bits(),
        0.25f64.to_bits()
    );
    assert_eq!(
        detail.language_evidence.end_of_clause.to_bits(),
        0.5f64.to_bits()
    );
    assert_eq!(
        detail.language_evidence.boundary.to_bits(),
        0.5f64.to_bits()
    );
    assert_eq!(detail.merged_paths, 2);
}
