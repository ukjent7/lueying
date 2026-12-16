//! Q5:`怎么办` 整词屏蔽后的退化路径归因。
//!
//! 屏蔽视图只挂在引擎上,磁盘词典与用户词库都不改。测试同时覆盖:
//!   * 直接整词查询仍然存在(磁盘未改),但词图节点与直接命中看不到该词形;
//!   * 组合 `怎么 + 办` 仍能把目标文字带回候选池;
//!   * 生产基线下目标从 Top1 掉到多深的尾部,以及第一次丢失发生在哪一层。
//!
//! 1000 条高频短语的整词屏蔽回放是 `#[ignore]` 的重型能力测试,用共享语料
//! 驱动,不修改磁盘资产。

use std::collections::HashSet;
use std::sync::Arc;

use crate::{Config, Engine, Key, TraceStage};
use lueying_dict::Dictionary;

use super::common::{DICT, engine, rank_of, real_assets, real_engine, type_into};

const TARGET: &str = "怎么办";
const INPUTS: [&str; 5] = ["zenmeban", "zmb", "zenmeb", "zmban", "zenmb"];

#[test]
fn unmasked_whole_word_is_top1_for_every_spelling() {
    for raw in INPUTS {
        let mut engine = engine();
        type_into(&mut engine, raw);
        assert_eq!(
            engine.candidates()[0],
            TARGET,
            "{raw}: {:?}",
            engine.candidates()
        );
        let trace = engine.trace_explain(TARGET).expect("trace");
        assert!(
            trace.found && trace.first_loss.is_none(),
            "{raw}: {trace:?}"
        );
        assert_eq!(
            trace.ranks.get(&TraceStage::Publication),
            Some(&1),
            "{raw}: {trace:?}"
        );
    }
}

#[test]
fn masking_hides_the_word_form_from_direct_lookup_and_node_enumeration() {
    let dict = Dictionary::from_text(DICT).0;
    // 磁盘/内存词典本身没有变,只是引擎视图隐藏了词形。
    assert!(
        dict.lookup_exact("zen'me'ban")
            .iter()
            .any(|entry| entry.word == TARGET)
    );

    for raw in INPUTS {
        let mut engine = engine();
        engine.set_word_mask([TARGET]);
        type_into(&mut engine, raw);
        let report = engine.trace_report().expect("report");
        assert_eq!(report.masked, [TARGET]);
        assert!(
            !report
                .nodes
                .iter()
                .any(|node| node.kept && node.word == TARGET),
            "{raw}: masked word still enumerated: {:?}",
            report
                .nodes
                .iter()
                .filter(|node| node.word == TARGET)
                .collect::<Vec<_>>()
        );
        let trace = engine.trace_explain(TARGET).expect("trace");
        if trace.found {
            assert!(trace.first_loss.is_none(), "{raw}: {trace:?}");
        } else {
            // Phase 2 的整句硬预算把深尾组合收进 hidden:它不是召回丢失,
            // 而是发布可见性预算;节点必须仍然完整命中。
            let loss = trace
                .first_loss
                .clone()
                .expect("missing target needs attribution");
            assert!(
                matches!(
                    loss.stage,
                    TraceStage::DictionaryLookup
                        | TraceStage::NodePrune
                        | TraceStage::BeamPrune
                        | TraceStage::PoolMerge
                        | TraceStage::Publication
                ),
                "{raw}: {loss:?}"
            );
            if loss.stage == TraceStage::Publication {
                assert!(
                    matches!(
                        loss.reason,
                        crate::LossReason::CompositionBudget | crate::LossReason::FamilyBudget
                    ),
                    "{raw}: {loss:?}"
                );
            }
        }
        let words: HashSet<&str> = trace.words.iter().map(|word| word.word.as_str()).collect();
        assert!(
            words.contains("怎么") && words.contains("办"),
            "{raw}: {trace:?}"
        );
    }
}

#[test]
fn masking_degrades_the_target_but_composition_keeps_it_reachable() {
    for raw in INPUTS {
        let mut plain = engine();
        type_into(&mut plain, raw);
        let unmasked = rank_of(&plain, TARGET).expect("unmasked target");

        let mut masked = engine();
        masked.set_word_mask([TARGET]);
        type_into(&mut masked, raw);
        let trace = masked.trace_explain(TARGET).expect("trace");
        // 小词典里组合仍可能保持首位;生产资产上会严格退化。Phase 2 起,
        // 深尾组合可能被整句预算收起,此时必须由 Publication 预算如实归因。
        if trace.found {
            assert_eq!(trace.first_loss, None);
            let rank = rank_of(&masked, TARGET).expect("masked target");
            assert!(
                rank >= unmasked,
                "{raw}: masking improved rank: {unmasked} -> {rank}"
            );
        } else {
            let loss = trace.first_loss.as_ref().expect("loss point");
            assert_eq!(loss.stage, TraceStage::Publication, "{raw}: {trace:?}");
            assert!(
                matches!(
                    loss.reason,
                    crate::LossReason::CompositionBudget | crate::LossReason::FamilyBudget
                ),
                "{raw}: {trace:?}"
            );
            assert!(
                masked
                    .hidden_candidates()
                    .iter()
                    .any(|cand| cand.text == TARGET),
                "{raw}: target neither published nor hidden: {trace:?}"
            );
        }
        eprintln!(
            "Q5 masked baseline {raw}: rank {unmasked} -> {:?}; nodes={:?}",
            rank_of(&masked, TARGET),
            trace
                .words
                .iter()
                .map(|word| (word.word.as_str(), word.kept))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn clearing_the_mask_restores_the_original_ranking() {
    let mut engine = engine();
    type_into(&mut engine, "zenmeban");
    let original = engine.candidates();
    engine.set_word_mask([TARGET]);
    assert_ne!(engine.candidates(), original);
    assert_eq!(engine.trace_report().expect("report").masked, [TARGET]);
    engine.clear_word_mask();
    assert_eq!(engine.candidates(), original);
    assert!(engine.trace_report().expect("report").masked.is_empty());
}

#[test]
fn masking_is_idempotent_across_repeated_lookups() {
    let mut engine = engine();
    engine.set_word_mask([TARGET]);
    for _ in 0..3 {
        type_into(&mut engine, "zenmeban");
        let report = engine.trace_report().expect("report");
        assert!(!report.nodes.iter().any(|node| node.word == TARGET));
        let _ = engine.process(Key::Esc);
    }
}

#[test]
fn masked_baseline_on_production_assets() {
    let Some((dict, gram)) = real_assets() else {
        return;
    };
    for raw in INPUTS {
        let mut engine = real_engine(&dict, &gram, "");
        engine.set_word_mask([TARGET]);
        for ch in raw.chars() {
            let _ = engine.process(Key::Letter(ch));
        }
        let trace = engine.trace_explain(TARGET).expect("trace");
        assert!(
            trace.found
                || trace.first_loss.as_ref().is_some_and(|loss| {
                    loss.stage == TraceStage::Publication
                        && matches!(
                            loss.reason,
                            crate::LossReason::CompositionBudget | crate::LossReason::FamilyBudget
                        )
                }),
            "{raw}: production composition lost before publication: {trace:?}"
        );
        if gram.conditional().is_some() {
            assert_eq!(rank_of(&engine, TARGET), Some(0), "{raw}");
            assert_eq!(engine.candidates_detailed()[0].words, ["怎么", "办"]);
        }
        eprintln!(
            "Q5 production masked baseline {raw}: rank={:?} nodes={:?}",
            rank_of(&engine, TARGET),
            trace
                .words
                .iter()
                .map(|word| (word.word.as_str(), word.kept, word.rank))
                .collect::<Vec<_>>()
        );
    }
}

/// 重型能力:从共享语料取 1000 条带目标词的用例,在屏蔽视图下逐条确认
/// 「整词节点不出现、组合仍可恢复或至少能被归因」。
/// 默认忽略;运行:`cargo test --release -p lueying-core q5_masked -- --ignored --nocapture`。
#[test]
#[ignore = "1000-case masked sweep"]
fn masked_sweep_of_one_thousand_corpus_words() {
    let Some((dict, _gram)) = real_assets() else {
        return;
    };
    let corpus = include_str!("../../../../dicts/eval-shared-v1.tsv");
    let cases: Vec<(&str, &str)> = corpus
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let (input, expected) = (fields.get(2)?, fields.get(3)?);
            (!expected.is_empty()
                && expected
                    .chars()
                    .all(|ch| matches!(ch, '\u{4e00}'..='\u{9fff}')))
            .then_some((*input, *expected))
        })
        .take(1000)
        .collect();
    assert!(
        cases.len() >= 1000,
        "only {} usable corpus cases",
        cases.len()
    );
    let workers = std::thread::available_parallelism()
        .map_or(4, |count| count.get())
        .min(16);
    let chunk = cases.len().div_ceil(workers);
    let checked: usize = std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .chunks(chunk)
            .map(|part| {
                let dict = Arc::clone(&dict);
                scope.spawn(move || {
                    let mut done = 0usize;
                    for &(input, expected) in part {
                        // 只跑核心解码(不加载模块/摘要),这是屏蔽能力本身的回归。
                        let mut masked = Engine::new(Arc::clone(&dict), Config::default());
                        masked.enable_trace();
                        masked.set_word_mask([expected]);
                        for ch in input.chars() {
                            let _ = masked.process(Key::Letter(ch));
                        }
                        let report = masked.trace_report().expect("report");
                        assert!(
                            !report
                                .nodes
                                .iter()
                                .any(|node| node.kept && node.word == expected),
                            "masked word still enumerated for {expected}"
                        );
                        let trace = masked.trace_explain(expected).expect("trace");
                        assert!(
                            trace.found || trace.first_loss.is_some(),
                            "{expected}: neither recovered nor attributed"
                        );
                        done += 1;
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("masked sweep worker panicked"))
            .sum()
    });
    assert_eq!(checked, cases.len());
    eprintln!("Q5 masked sweep: {checked} cases");
}
