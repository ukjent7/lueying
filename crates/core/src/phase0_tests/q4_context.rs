//! Q4:双侧上下文基线。
//!
//! Phase 0 冻结了「只有左文」的旧行为;Phase 3 起 `Engine` 接受独立的右文,
//! 右边界搭配分在无神经模型时就能改变基础排序。测试同时保留旧左文基线与
//! 生产资产上的 RightOnly / Both 结果,证明右文没有被拼进左文。

use crate::{Key, TraceStage};

use super::common::{engine, rank_of, real_assets, real_engine, type_in, type_into};

#[test]
fn right_context_is_collected_and_never_concatenated() {
    let mut engine = engine();
    engine.set_surrounding_context(crate::SurroundingContext {
        left: crate::ContextSide::Known("计算结果如下".into()),
        right: crate::ContextSide::Known("的天气".into()),
        epoch: 1,
        sequence: 1,
        ..crate::SurroundingContext::default()
    });
    type_into(&mut engine, "gongshi");
    let report = engine.trace_report().expect("report");
    assert_eq!(report.right_context.as_deref(), Some("的天气"));
    assert_eq!(report.context, "计算结果如下", "右文不能拼进左文");
    let trace = engine.trace_explain("公式").expect("trace");
    assert!(
        !trace
            .notes
            .iter()
            .any(|note| note == "right_context_not_collected"),
        "{trace:?}"
    );
    // 测试词典没有搭配表:右文被采集但不会改变基础排序。
    let mut baseline = super::common::engine();
    type_into(&mut baseline, "gongshi");
    assert_eq!(engine.candidates(), baseline.candidates());
}

#[test]
fn left_context_changes_gongshi_ranking_but_not_to_top1() {
    let mut baseline = engine();
    type_into(&mut baseline, "gongshi");
    let before = baseline.trace_explain("公式").expect("trace");
    let mut context = engine();
    type_in(&mut context, "计算结果如下", "gongshi");
    let after = context.trace_explain("公式").expect("trace");
    assert!(before.found && after.found);
    assert!(before.first_loss.is_none() && after.first_loss.is_none());
    let before_rank = before.ranks.get(&TraceStage::Publication).copied();
    let after_rank = after.ranks.get(&TraceStage::Publication).copied();
    // 测试词典没有搭配表:左文只能影响句首语气词等结构,不能改变同音词排序。
    // 有搭配表的生产基线在下一个用例里单独断言严格前移。
    assert!(
        after_rank <= before_rank,
        "left context made 公式 worse: {before_rank:?} -> {after_rank:?}"
    );
    eprintln!(
        "Q4 test-dict baseline: 公式 rank {:?} -> {:?}; 公示={:?} 共识={:?}",
        before_rank,
        after_rank,
        rank_of(&context, "公示"),
        rank_of(&context, "共识")
    );
}

#[test]
fn left_context_ba_particle_baseline() {
    let mut engine = engine();
    type_in(&mut engine, "我们走", "ba");
    assert_eq!(engine.candidates()[0], "吧");
}

#[test]
fn right_only_context_baseline_on_production_assets() {
    let Some((dict, gram)) = real_assets() else {
        return;
    };
    let mut empty = real_engine(&dict, &gram, "");
    for ch in "gongshi".chars() {
        let _ = empty.process(Key::Letter(ch));
    }
    let mut left = real_engine(&dict, &gram, "计算结果如下");
    for ch in "gongshi".chars() {
        let _ = left.process(Key::Letter(ch));
    }
    let empty_rank = rank_of(&empty, "公式");
    let left_rank = rank_of(&left, "公式");
    assert!(empty_rank.is_some() && left_rank.is_some());
    assert!(
        left_rank < empty_rank,
        "production left context did not help: {empty_rank:?} -> {left_rank:?}"
    );
    if gram.conditional().is_none() {
        // 仅 LYCL 的旧资产基线:左侧「计算结果如下」把公式从第 5 带到第 2,但首位仍是公司;
        // 真正的右文「计算结果如下」不可能作为右文被读取。
        assert_eq!(empty_rank, Some(4), "{:?}", empty.candidates());
        assert_eq!(left_rank, Some(1), "{:?}", left.candidates());
        assert_eq!(left.candidates()[0], "公司", "{:?}", left.candidates());
    }
    eprintln!(
        "Q4 production baseline: 公式 rank {:?} -> {:?}; head={}",
        empty_rank,
        left_rank,
        left.candidates()[0]
    );
}

#[test]
fn right_only_context_changes_production_ranking_without_neural() {
    let Some((dict, gram)) = real_assets() else {
        return;
    };
    let mut empty = real_engine(&dict, &gram, "");
    type_into(&mut empty, "gongshi");
    let empty_rank = rank_of(&empty, "公式");

    let mut right = real_engine(&dict, &gram, "");
    right.set_surrounding_context(crate::SurroundingContext {
        left: crate::ContextSide::Known(String::new()),
        right: crate::ContextSide::Known("进行测试".into()),
        epoch: 1,
        sequence: 1,
        ..crate::SurroundingContext::default()
    });
    type_into(&mut right, "gongshi");
    let right_rank = rank_of(&right, "公式");
    assert!(empty_rank.is_some() && right_rank.is_some());
    assert!(
        right_rank < empty_rank,
        "production right context did not help: {empty_rank:?} -> {right_rank:?}"
    );
    eprintln!(
        "Q4 production right-only: 公式 rank {:?} -> {:?}; head={}",
        empty_rank,
        right_rank,
        right.candidates()[0]
    );
}

#[test]
fn both_sides_change_production_ranking_without_neural() {
    let Some((dict, gram)) = real_assets() else {
        return;
    };
    let mut empty = real_engine(&dict, &gram, "");
    type_into(&mut empty, "gongshi");
    let empty_rank = rank_of(&empty, "公式");

    let mut both = real_engine(&dict, &gram, "进行");
    both.set_surrounding_context(crate::SurroundingContext {
        left: crate::ContextSide::Known("进行".into()),
        right: crate::ContextSide::Known("产品时".into()),
        epoch: 1,
        sequence: 1,
        ..crate::SurroundingContext::default()
    });
    type_into(&mut both, "gongshi");
    let both_rank = rank_of(&both, "公式");
    assert!(empty_rank.is_some() && both_rank.is_some());
    assert!(
        both_rank < empty_rank,
        "production both sides did not help: {empty_rank:?} -> {both_rank:?}"
    );
    eprintln!(
        "Q4 production both: 公式 rank {:?} -> {:?}; head={}",
        empty_rank,
        both_rank,
        both.candidates()[0]
    );
}
