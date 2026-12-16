//! Q3:`haoyangmaozhendehaoshuang` 的口语切分基线。
//!
//! Phase 4 目标在发布首位。对照读法须进入竞争池，近似家族预算仍然有效。

use crate::{Candidate, Key};

use super::common::{engine, rank_of, real_assets, real_engine, type_into};

const RAW: &str = "haoyangmaozhendehaoshuang";
const TARGET: &str = "薅羊毛真的好爽";
const ALTERNATE: &str = "薅羊毛真的豪爽";

fn both_paths_are_visible(engine: &crate::Engine) {
    let target = engine.trace_explain(TARGET).expect("trace");
    let alternate = engine.trace_explain(ALTERNATE).expect("trace");
    assert!(target.found, "target missing: {target:?}");
    assert!(alternate.found, "alternate missing: {alternate:?}");
    assert!(target.first_loss.is_none(), "{target:?}");
    assert!(alternate.first_loss.is_none(), "{alternate:?}");
    let target_detail = target.detail.as_ref().expect("target detail");
    let alternate_detail = alternate.detail.as_ref().expect("alternate detail");
    // 两条路径都没有模糊/手误/简拼/补全,读法代价都是 0。
    for detail in [target_detail, alternate_detail] {
        assert_eq!(detail.channel, 0.0, "{detail:?}");
        assert_eq!(detail.edits, 0, "{detail:?}");
        assert!(detail.score.is_finite(), "{detail:?}");
    }
    assert_eq!(alternate_detail.words, ["薅羊毛", "真的", "豪爽"]);
    assert!(
        target_detail.words == ["薅羊毛", "真的好", "爽"]
            || target_detail.words == ["薅羊毛", "真的", "好爽"],
        "unexpected target split: {:?}",
        target_detail.words
    );
    assert!(target.words.iter().all(|word| word.kept), "{target:?}");
    assert!(
        alternate.words.iter().all(|word| word.kept),
        "{alternate:?}"
    );
}

fn assert_conditional_order(engine: &crate::Engine) {
    assert_eq!(rank_of(engine, TARGET), Some(0));
    let find = |text: &str| {
        engine
            .candidates_detailed()
            .iter()
            .chain(engine.hidden_candidates())
            .find(|c| c.text == text)
            .expect("both readings must compete")
    };
    let target = find(TARGET);
    let alternate = find(ALTERNATE);
    for c in [target, alternate] {
        assert_eq!(c.channel, 0.);
        assert_eq!(c.edits, 0);
        assert_eq!(c.words.concat(), c.text);
    }
    assert!(target.score > alternate.score);
    eprintln!(
        "Q3 conditional: {} vs {}, {:?} vs {:?}",
        target.score, alternate.score, target.words, alternate.words
    );
}

#[test]
fn oral_split_baseline_on_test_dictionary() {
    let mut engine = engine();
    type_into(&mut engine, RAW);
    both_paths_are_visible(&engine);
    eprintln!(
        "Q3 test-dict baseline: target_rank={:?} alternate_rank={:?}",
        rank_of(&engine, TARGET),
        rank_of(&engine, ALTERNATE)
    );
}

#[test]
fn oral_split_on_production_assets() {
    let Some((dict, gram)) = real_assets() else {
        return;
    };
    let mut engine = real_engine(&dict, &gram, "");
    for ch in RAW.chars() {
        let _ = engine.process(Key::Letter(ch));
    }
    if let Some(model) = gram.conditional() {
        assert_conditional_order(&engine);
        use lueying_dict::conditional::CharHistory;
        for left in ["", "薅羊毛"] {
            let start = CharHistory::start(left);
            let (history, score) = model.score_text(start, "真的好爽");
            for pieces in [
                &["真的", "好爽"][..],
                &["真的好", "爽"],
                &["真", "的", "好", "爽"],
            ] {
                let mut h = start;
                let mut sum = 0.;
                for piece in pieces {
                    let (next, p) = model.score_prepared(model.prepare(h), piece);
                    h = next;
                    sum += p;
                }
                assert_eq!(h, history);
                assert_eq!(sum.to_bits(), score.to_bits());
                assert_eq!(model.end_of_clause(h), model.end_of_clause(history));
            }
        }
    } else {
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .chain(engine.hidden_candidates())
                .any(|c| c.text == TARGET)
        );
    }
}

#[test]
fn both_hao_shuang_readings_enter_the_pool() {
    let mut engine = engine();
    type_into(&mut engine, RAW);
    let texts = engine.candidates();
    assert!(texts.iter().any(|text| text == TARGET), "{texts:?}");
    assert!(texts.iter().any(|text| text == ALTERNATE), "{texts:?}");
    let report = engine.trace_report().expect("report");
    for word in ["好爽", "豪爽"] {
        assert!(
            report
                .nodes
                .iter()
                .any(|node| node.kept && node.word == word),
            "{word} not recalled"
        );
    }
}

#[test]
fn same_text_boundary_score_is_identical_for_the_published_path() {
    let mut engine = engine();
    type_into(&mut engine, RAW);
    let report = engine.trace_report().expect("report");
    let target = report.detail(TARGET).expect("target detail");
    // 同一条最终文本的发布候选只有一条;它的整句分来自路径分,不在这里重复加
    // 句末边界分。Phase 0 冻结的是「同文本只有一个身份」这个事实。
    let same: Vec<&Candidate> = engine
        .candidates_detailed()
        .iter()
        .filter(|cand| cand.text == TARGET)
        .collect();
    assert_eq!(same.len(), 1, "duplicate final text: {same:?}");
    assert!(target.score.is_finite());
}

#[test]
fn correct_hao_shuang_controls_are_not_suppressed() {
    for (raw, target) in [
        ("zhegerenhenhaoshuang", "这个人很豪爽"),
        ("zhegecaozuozhendehaoshuang", "这个操作真的好爽"),
        ("jintianwandehaoshuang", "今天玩得好爽"),
        ("zheyangzhendehaoshuang", "这样真的好爽"),
    ] {
        let mut engine = engine();
        type_into(&mut engine, raw);
        let trace = engine.trace_explain(target).expect("trace");
        assert!(trace.found, "{raw} lost {target}: {trace:?}");
        assert!(trace.first_loss.is_none(), "{raw}: {trace:?}");
        eprintln!("Q3 control {target}: rank={:?}", rank_of(&engine, target));
    }
}
