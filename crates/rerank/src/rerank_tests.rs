//! Property tests for the fused rerank decisions.
//!
//! Each one pins a historical failure (metrics, settled margin, trained scorer, OOV characters,
//! empty-context protection) as an invariant rather than a single hand-picked example.

use crate::lm::Reranker;
use crate::lm::fixtures::{Stream, rerank_model};
use crate::{Fact, Rerank, SYNC_PROMOTE_MARGIN};

const KNOWN: [char; 5] = ['你', '好', '吗', '我', '很'];
const UNKNOWN: char = '龙';

fn model() -> Rerank {
    Rerank::for_test(Reranker::new(rerank_model()))
}

fn text(stream: &mut Stream, chars: std::ops::RangeInclusive<usize>) -> String {
    let len = *chars.start() + stream.below(chars.end() - chars.start() + 1);
    (0..len).map(|_| KNOWN[stream.below(KNOWN.len())]).collect()
}

fn texts(stream: &mut Stream, count: usize, chars: std::ops::RangeInclusive<usize>) -> Vec<String> {
    (0..count).map(|_| text(stream, chars.clone())).collect()
}

fn facts(stream: &mut Stream, count: usize) -> Vec<Fact> {
    (0..count)
        .map(|_| Fact {
            answers_key: true,
            trusted_dictionary_hit: false,
            score: stream.unit() * 8.0,
            channel: stream.unit().abs(),
            personal: stream.unit() * 0.5,
            locked: false,
            edited: stream.below(7) == 0,
            composed: stream.below(3) == 0,
            charwise: stream.below(4) == 0,
            lexical_evidence: stream.below(3) == 0,
            evidence_anchor: false,
        })
        .collect()
}

fn refs(texts: &[String]) -> Vec<&str> {
    texts.iter().map(String::as_str).collect()
}

/// The fused score order the decisions must follow, from the diagnostic entry point.
fn fused_order(
    rerank: &mut Rerank,
    context: &str,
    texts: &[&str],
    facts: &[Fact],
) -> Vec<(usize, f32)> {
    rerank.context_scored(context, texts, facts)
}

fn strictly_ordered(order: &[(usize, f32)]) -> bool {
    order.len() < 2 || order[0].1 > order[1].1
}

/// `b42a9b67`: the configured trained scorer's winner is the answer, with no extra head in the
/// way. For every whole-key window with context, `decide` must return the fused-score argmax.
#[test]
fn trained_fused_scorer_keeps_its_winner() {
    let mut rerank = model();
    let mut stream = Stream(0xb42a_9b67);
    for _ in 0..64 {
        let count = 2 + stream.below(5);
        let owned = texts(&mut stream, count, 2..=6);
        let texts = refs(&owned);
        let facts = facts(&mut stream, texts.len());
        let order = fused_order(&mut rerank, "我", &texts, &facts);
        assert_eq!(order.len(), texts.len());
        if !strictly_ordered(&order) {
            continue;
        }
        let expected = (order[0].0 != 0).then_some(order[0].0);
        assert_eq!(rerank.decide("我", &texts, &facts), expected, "{texts:?}");
    }
}

/// `f55ca7b1`: without context, an unedited whole-key leader is never traded for an edited
/// reading, and a trusted whole-key leader is not touched at all.
#[test]
fn empty_context_protects_the_unedited_whole_key_leader() {
    let mut rerank = model();
    let mut stream = Stream(0xf55c_a7b1);
    let mut fused_would_promote = 0;
    let mut logprob_would_promote = 0;
    for _ in 0..64 {
        let count = 2 + stream.below(5);
        let owned = texts(&mut stream, count, 2..=6);
        let texts = refs(&owned);
        let mut facts = facts(&mut stream, texts.len());
        facts[0].answers_key = true;
        facts[0].edited = false;
        facts[0].trusted_dictionary_hit = false;
        for fact in &mut facts[1..] {
            fact.edited = true;
            fact.evidence_anchor = false;
        }
        // The edit mask leaves only the leader in the window, even when the unmasked fused and
        // log-probability orders both prefer a challenger.
        let order = fused_order(&mut rerank, "", &texts, &facts);
        let means = rerank.scores("", &texts);
        assert_eq!(rerank.decide("", &texts, &facts), None, "{texts:?}");
        assert_eq!(rerank.decide_settled("", &texts, &facts), None, "{texts:?}");
        if order.first().is_some_and(|&(index, _)| index != 0) && strictly_ordered(&order) {
            fused_would_promote += 1;
        }
        if means.len() >= 2 && means[1] >= means[0] + SYNC_PROMOTE_MARGIN {
            logprob_would_promote += 1;
        }
    }
    assert!(
        fused_would_promote > 0,
        "no candidate would have won the unmasked fused order"
    );
    assert!(
        logprob_would_promote > 0,
        "no candidate would have won the unmasked log-probability order"
    );

    for _ in 0..64 {
        let count = 2 + stream.below(5);
        let owned = texts(&mut stream, count, 2..=6);
        let texts = refs(&owned);
        let mut facts = facts(&mut stream, texts.len());
        facts[0].answers_key = true;
        facts[0].trusted_dictionary_hit = true;
        assert_eq!(rerank.decide("", &texts, &facts), None, "{texts:?}");
        assert_eq!(rerank.decide_settled("", &texts, &facts), None, "{texts:?}");
    }
}

/// `f55ca7b1`: when nothing is edited, the settled empty-context decision and the fused score
/// agree at the boundary — a promotion happens exactly when a challenger is strictly ahead.
#[test]
fn empty_context_settled_decision_agrees_with_the_fused_boundary() {
    let mut rerank = model();
    let mut stream = Stream(0x0f55_ca7b);
    for _ in 0..64 {
        let count = 2 + stream.below(5);
        let owned = texts(&mut stream, count, 2..=6);
        let texts = refs(&owned);
        let mut facts = facts(&mut stream, texts.len());
        for fact in &mut facts {
            fact.edited = false;
            fact.trusted_dictionary_hit = false;
            fact.evidence_anchor = false;
            fact.locked = false;
        }
        let order = fused_order(&mut rerank, "", &texts, &facts);
        if !strictly_ordered(&order) {
            continue;
        }
        let expected = (order[0].0 != 0).then_some(order[0].0);
        assert_eq!(
            rerank.decide_settled("", &texts, &facts),
            expected,
            "{texts:?}"
        );
    }
}

/// `8d08c731`: the 0.05 sync margin binds only the 8M synchronous path. At the settled gate an
/// untrusted whole-key leader is replaceable by any strictly better challenger, however small the
/// lead in mean log-probability.
#[test]
fn settled_empty_context_uses_no_sync_margin() {
    let mut rerank = model();
    let mut stream = Stream(0x8d08_c731);
    let mut small = 0;
    let mut clear = 0;
    for _ in 0..400 {
        let owned = [text(&mut stream, 6..=8), text(&mut stream, 6..=8)];
        let texts = refs(&owned);
        let means = rerank.scores("", &texts);
        let gap = means[1] - means[0];
        if !gap.is_finite() || gap <= 0.0 {
            continue;
        }
        // A large engine-score deficit on the leader makes the fused objective prefer index 1 even
        // though the leader keeps its `LEADER_BONUS`.
        let facts = [
            Fact {
                answers_key: true,
                score: -50.0,
                ..Default::default()
            },
            Fact {
                answers_key: true,
                ..Default::default()
            },
        ];
        if gap < SYNC_PROMOTE_MARGIN {
            small += 1;
            assert_eq!(
                rerank.decide("", &texts, &facts),
                None,
                "sync margin should decline a {gap} lead"
            );
            assert_eq!(
                rerank.decide_settled("", &texts, &facts),
                Some(1),
                "settled decision dropped a {gap} lead"
            );
        } else {
            clear += 1;
            assert_eq!(
                rerank.decide("", &texts, &facts),
                Some(1),
                "sync path should take a {gap} lead"
            );
            assert_eq!(rerank.decide_settled("", &texts, &facts), Some(1));
        }
    }
    assert!(
        small >= 5,
        "only {small} sub-threshold leads were generated"
    );
    assert!(clear >= 5, "only {clear} clear leads were generated");
}

/// `ec5b62b7`: a candidate the model cannot read never competes, and an unreadable leader disables
/// the neural decision entirely.
#[test]
fn unknown_characters_never_enter_or_win_a_comparison() {
    let mut rerank = model();
    let mut stream = Stream(0xec5b_62b7);
    for _ in 0..64 {
        let count = 2 + stream.below(5);
        let mut owned = texts(&mut stream, count, 2..=6);
        // Make at least one non-leader unreadable.
        let at = 1 + stream.below(owned.len() - 1);
        owned[at].push(UNKNOWN);
        let mut facts = facts(&mut stream, owned.len());
        for fact in &mut facts {
            fact.trusted_dictionary_hit = false;
            fact.evidence_anchor = false;
            fact.locked = false;
        }

        let texts = refs(&owned);
        let decided = rerank.decide("我", &texts, &facts);
        let settled = rerank.decide_settled("我", &texts, &facts);
        for result in [decided, settled].into_iter().flatten() {
            assert!(
                rerank.known_text(texts[result]),
                "promoted unreadable candidate {result}: {texts:?}"
            );
        }
        let scored = fused_order(&mut rerank, "我", &texts, &facts);
        assert!(
            scored
                .iter()
                .all(|&(index, _)| rerank.known_text(texts[index]))
        );

        // The same window with the unreadable candidate spelled differently must decide the same
        // way: its text is not an input to the comparison.
        let mut respelled = owned.clone();
        for (index, text) in respelled.iter_mut().enumerate() {
            if !rerank.known_text(texts[index]) {
                text.clear();
                text.push(UNKNOWN);
                text.push(UNKNOWN);
            }
        }
        let respelled = refs(&respelled);
        assert_eq!(rerank.decide("我", &respelled, &facts), decided);
        assert_eq!(rerank.decide_settled("我", &respelled, &facts), settled);
        assert_eq!(
            fused_order(&mut rerank, "我", &respelled, &facts),
            scored,
            "unreadable text changed the scored window"
        );
    }
}

#[test]
fn an_unknown_leader_disables_every_neural_path() {
    let mut rerank = model();
    let mut stream = Stream(0x0ec5_b62b);
    for _ in 0..32 {
        let count = 2 + stream.below(5);
        let mut owned = texts(&mut stream, count, 2..=6);
        owned[0].push(UNKNOWN);
        let texts = refs(&owned);
        let facts = facts(&mut stream, texts.len());
        assert_eq!(rerank.decide("我", &texts, &facts), None, "{texts:?}");
        assert_eq!(rerank.decide("", &texts, &facts), None, "{texts:?}");
        assert_eq!(
            rerank.decide_settled("我", &texts, &facts),
            None,
            "{texts:?}"
        );
        assert_eq!(rerank.decide_settled("", &texts, &facts), None, "{texts:?}");
        assert!(rerank.rank_in_context("我", &texts, &facts).is_empty());
        assert!(fused_order(&mut rerank, "我", &texts, &facts).is_empty());
    }
}

/// Non-finite engine terms would flow into the fused score; the decision must decline rather than
/// let `NaN` pick a winner.
#[test]
fn non_finite_scores_and_knobs_are_rejected() {
    let mut rerank = model();
    let texts = ["你好", "好吗"];
    for facts in [
        [
            Fact {
                answers_key: true,
                score: f32::MAX,
                channel: f32::MAX,
                ..Default::default()
            },
            Fact {
                answers_key: true,
                ..Default::default()
            },
        ],
        [
            Fact {
                answers_key: true,
                personal: -f32::MAX,
                score: f32::MAX,
                ..Default::default()
            },
            Fact {
                answers_key: true,
                score: -f32::MAX,
                ..Default::default()
            },
        ],
        [
            Fact {
                answers_key: true,
                score: f32::NAN,
                ..Default::default()
            },
            Fact {
                answers_key: true,
                ..Default::default()
            },
        ],
    ] {
        assert!(rerank.context_scored("我", &texts, &facts).is_empty());
        assert_eq!(rerank.decide("我", &texts, &facts), None);
        assert_eq!(rerank.decide_settled("我", &texts, &facts), None);
    }
}

/// The trie window is a pure accounting rule: the same candidates must be admitted with the same
/// node count as the obvious `HashSet`-of-prefixes oracle, including anchor forcing and the
/// two-candidate escape from the node budget.
#[test]
fn trie_budget_window_matches_a_prefix_oracle() {
    use std::collections::HashSet;
    let rerank = model();
    let mut stream = Stream(0x7472_6965);
    for _ in 0..128 {
        let count = 1 + stream.below(7);
        let mut owned = texts(&mut stream, count, 0..=6);
        let mut facts = facts(&mut stream, count);
        for fact in &mut facts {
            fact.answers_key = stream.below(5) != 0;
            fact.locked = stream.below(9) == 0;
            fact.evidence_anchor = stream.below(7) == 0;
        }
        if stream.below(4) == 0 {
            let at = stream.below(count);
            owned[at].push(UNKNOWN);
        }
        let texts = refs(&owned);
        let max_cand = 2 + stream.below(5);
        let max_nodes = stream.below(14);
        let keep_locked = stream.below(2) == 0;
        let actual = rerank.window_indices_trie_budget(
            &texts,
            &facts,
            keep_locked,
            (max_cand, max_nodes),
            0..texts.len(),
        );

        let forced = facts
            .iter()
            .position(|fact| fact.evidence_anchor)
            .filter(|&index| index != 0);
        let order = std::iter::once(0)
            .chain(forced)
            .chain((0..texts.len()).filter(|&index| index != 0 && Some(index) != forced));
        let mut nodes = 1usize;
        let mut seen: HashSet<Vec<char>> = HashSet::new();
        let mut admitted = Vec::new();
        for index in order {
            let fact = &facts[index];
            if !fact.answers_key || (keep_locked && fact.locked) {
                continue;
            }
            let chars: Vec<char> = texts[index].chars().collect();
            if chars.contains(&UNKNOWN) {
                continue;
            }
            let mut prefix = Vec::new();
            let mut fresh = 0usize;
            for &ch in &chars {
                prefix.push(ch);
                if !seen.contains(&prefix) {
                    fresh += 1;
                }
            }
            if admitted.len() == max_cand {
                break;
            }
            if fresh > max_nodes.saturating_sub(nodes) && admitted.len() >= 2 {
                continue;
            }
            for length in 1..=chars.len() {
                seen.insert(chars[..length].to_vec());
            }
            nodes += fresh;
            admitted.push(index);
        }
        let expected = (admitted.len() >= 2).then_some((admitted, nodes));
        assert_eq!(actual, expected, "texts={texts:?} facts={facts:?}");
    }
}

#[test]
fn trie_budget_skips_expensive_candidates_even_when_no_nodes_remain() {
    let rerank = model();
    let long = "很".repeat(crate::UNIFIED_BUDGET.1);
    let texts = ["你好", "我", long.as_str(), "你吗", "你"];
    let facts = [Fact {
        answers_key: true,
        ..Fact::default()
    }; 5];
    for (max_nodes, expected) in [(4, vec![0, 1, 4]), (5, vec![0, 1, 3, 4])] {
        assert_eq!(
            rerank.window_indices_trie_budget(&texts, &facts, true, (5, max_nodes), 0..5),
            Some((expected, max_nodes))
        );
    }
}

#[test]
fn neural_memory_survives_prefix_changes_and_is_cleared_with_session_history() {
    let mut rerank = model();
    let now = std::time::Instant::now();
    assert!(!rerank.record_neural_commit(1, "我", "你", "ni", now, 1.0));
    rerank.set_neural_cache_enabled(true);
    assert!(rerank.record_neural_commit(1, "我", "你", "ni", now, 1.0));
    rerank.inner.log_probabilities("好", &["你", "我"]);
    let boosts = rerank
        .neural_cache_scores("我", "ni", &["我", "你"], now)
        .unwrap();
    assert_eq!(boosts[0], 0.0);
    assert!(boosts[1] > 0.5);
    rerank.withdraw_neural_commit(1);
    assert!(
        rerank
            .neural_cache_scores("我", "ni", &["你"], now)
            .is_none()
    );
    assert!(rerank.record_neural_commit(2, "我", "你", "ni", now, 1.0));
    rerank.clear_history();
    assert!(
        rerank
            .neural_cache_scores("我", "ni", &["你"], now)
            .is_none()
    );
    assert!(rerank.record_neural_commit(3, "我", "你", "ni", now, 1.0));
    rerank.set_neural_cache_enabled(false);
    rerank.set_neural_cache_enabled(true);
    assert!(
        rerank
            .neural_cache_scores("我", "ni", &["你"], now)
            .is_none()
    );
}

#[test]
fn unified_reordering_applies_memory_only_to_the_matching_key() {
    let mut rerank = model();
    let texts = ["我", "你"];
    let mut facts = [Fact {
        answers_key: true,
        ..Fact::default()
    }; 2];
    let lp = rerank.inner.log_probabilities("好", &texts);
    facts[1].score = (lp[0] - lp[1] + crate::LEADER_BONUS - 0.25) / crate::ENGINE_WEIGHT;
    let decide = |rerank: &mut Rerank, key| {
        rerank.decide_unified_realtime_keyed(
            "好",
            &texts,
            &facts,
            None,
            None,
            crate::UNIFIED_BUDGET,
            &[true; 2],
            None,
            crate::UNIFIED_MONDRIAN_DEFAULT,
            None,
            Some(key),
        )
    };
    assert_eq!(decide(&mut rerank, "ni").order, [0, 1]);
    rerank.set_neural_cache_enabled(true);
    assert!(rerank.record_neural_commit(1, "好", "你", "ni", std::time::Instant::now(), 1.0));
    assert_eq!(decide(&mut rerank, "ni").order, [1, 0]);
    assert_eq!(decide(&mut rerank, "wo").order, [0, 1]);
    let unkeyed = |rerank: &mut Rerank| {
        rerank.decide_unified_realtime_v2(
            "好",
            &texts,
            &facts,
            None,
            None,
            crate::UNIFIED_BUDGET,
            &[true; 2],
            None,
            crate::UNIFIED_MONDRIAN_DEFAULT,
            None,
        )
    };
    rerank.release_inference_workspace();
    assert_eq!(
        rerank.with_neural_query_key("ni".into(), unkeyed).order,
        [1, 0]
    );
    assert_eq!(unkeyed(&mut rerank).order, [0, 1]);
}

#[test]
fn knobs_reject_values_that_are_not_finite_coefficients() {
    for (raw, default, expected) in [
        (None, 0.75, 0.75),
        (Some(""), 0.75, 0.75),
        (Some("abc"), 0.75, 0.75),
        (Some("inf"), 0.75, 0.75),
        (Some("-inf"), 0.75, 0.75),
        (Some("NaN"), 0.75, 0.75),
        (Some("1e400"), 0.75, 0.75),
        (Some(" 0.5 "), 0.75, 0.5),
        (Some("-2"), 0.75, -2.0),
        (Some("0"), 0.75, 0.0),
    ] {
        assert_eq!(crate::parse_knob(raw, default), expected, "{raw:?}");
    }
}
