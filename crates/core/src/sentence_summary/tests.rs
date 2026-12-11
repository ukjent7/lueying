use super::*;
use crate::{Config, Engine, Event, Key};
use lueying_dict::Dictionary;
use std::sync::Arc;

const KEY: &str = "ta'jia'dian'hua'shi'duo'shao'a";

fn sentence(text: &str) -> Candidate {
    let mut c = Candidate::whole(8, text, 0.0);
    c.words = vec![
        text.chars().take(2).collect(),
        text.chars().skip(2).collect(),
    ];
    c.consume = 8;
    c.spans = (0..8).map(|i| (i, i + 1)).collect();
    c.learn_key = Some(KEY.to_owned());
    c
}

fn fixture() -> Vec<Candidate> {
    let mut different_key = sentence("塔家电话是多少啊");
    different_key.learn_key = Some(KEY.replace("ta'", "da'"));
    vec![
        sentence("他家电话是多少啊"),
        sentence("她家电话是多少啊"),
        different_key,
        sentence("它家电话是多少啊"),
        sentence("他家电表是多少呀"),
        sentence("他家电费是多少呀"),
    ]
}

fn texts(cands: &[Candidate]) -> Vec<&str> {
    cands.iter().map(|c| c.text.as_str()).collect()
}

#[test]
fn opening_groups_only_near_exact_readings_and_keeps_overflow_in_order() {
    let mut cands = fixture();
    arrange(&mut cands, 3);
    let expected = [
        "他家电话是多少啊",
        "塔家电话是多少啊",
        "他家电表是多少呀",
        "她家电话是多少啊",
        "它家电话是多少啊",
        "他家电费是多少呀",
    ];
    assert_eq!(texts(&cands), expected);
    arrange(&mut cands, 3);
    assert_eq!(texts(&cands), expected);
}

#[test]
fn protected_and_shallow_candidates_are_not_hidden() {
    let mut cands = fixture();
    cands[1].pinned = true;
    arrange(&mut cands, 3);
    assert_eq!(cands[1].text, "她家电话是多少啊");
    let mut shallow = fixture();
    shallow.truncate(4);
    let expected = texts(&shallow)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    arrange(&mut shallow, 3);
    assert_eq!(texts(&shallow), expected);
}

#[test]
fn a_rerank_winner_stays_first_and_a_deferred_spelling_can_commit() {
    let (dict, _) = Dictionary::from_text("他\t100\tta\n");
    let mut engine = Engine::new(Arc::new(dict), Config::default()).with_sentence_summary(3);
    engine.set_learning(false);
    for ch in "tajiadia".chars() {
        engine.process(Key::Letter(ch));
    }
    engine.cands = fixture();
    arrange(&mut engine.cands, 3);
    assert!(engine.reorder_candidates(&[3, 0]));
    assert_eq!(engine.cands[0].text, "她家电话是多少啊");
    assert!(
        !engine.cands[..3]
            .iter()
            .any(|c| c.text == "他家电话是多少啊")
    );
    let index = engine
        .cands
        .iter()
        .position(|c| c.text == "他家电话是多少啊")
        .unwrap();
    assert_eq!(
        engine.pick(index),
        [Event::Commit("他家电话是多少啊".to_owned())]
    );
}

#[test]
fn publication_folds_near_homophones_and_requires_quality_after_the_fallback() {
    let mut cands = fixture();
    cands[4].channel = 8.0;
    cands[5].words = cands[5].text.chars().map(|ch| ch.to_string()).collect();
    let mut attested = sentence("他家手机是多少啊");
    attested.lexical_evidence = true;
    attested.score = -4.0;
    let mut distant = sentence("他家电话打不通啊");
    distant.score = -6.0;
    let mut partial = sentence("他家电器是多少啊");
    partial.spans.pop();
    let mut learned = sentence("他家电视是多少啊");
    learned.learned = true;
    learned.score = -50.0;
    let mut personal = sentence("他家电脑是多少啊");
    personal.personal = 0.1;
    personal.score = -50.0;
    cands.extend([
        sentence("牠家电话是多少啊"),
        distant,
        partial,
        attested,
        learned,
        personal,
    ]);
    let selected = select_compositions(&cands, 8, &[], &[]);
    let chosen: Vec<_> = selected.iter().map(|&i| cands[i].text.as_str()).collect();
    assert_eq!(
        chosen,
        [
            "他家电话是多少啊",
            "她家电话是多少啊",
            "塔家电话是多少啊",
            "它家电话是多少啊",
            "他家手机是多少啊"
        ]
    );
    assert_eq!(cands.len(), 12);
}

#[test]
fn even_high_scoring_distinct_sentences_share_a_small_public_budget() {
    let mut cands: Vec<_> = (0..100)
        .map(|index| {
            let left = char::from_u32(0x4e00 + index).unwrap();
            let right = char::from_u32(0x4f00 + index).unwrap();
            sentence(&format!("{left}{right}电话是多少啊"))
        })
        .collect();
    cands[0].channel = 8.0;
    cands[0].words = cands[0].text.chars().map(|ch| ch.to_string()).collect();
    let head = cands[0].text.clone();
    let mut single = Candidate::whole(1, "一", 0.0);
    single.full = false;
    cands.push(single);
    publish_ranked(&mut cands, 8, &[], &[]);
    assert_eq!(cands.len(), 101);
    assert_eq!(cands[0].text, head);
    assert_eq!(cands[MAX_COMPOSITIONS].text, "一");
    assert!(
        cands[MAX_COMPOSITIONS + 1..]
            .iter()
            .all(unlearned_composition)
    );
}

#[test]
fn a_shared_abbreviation_does_not_prove_two_spelling_variants_are_homophones() {
    let mut cands = fixture();
    cands.truncate(2);
    assert!(same_family(&cands[0], &cands[1]));
    for cand in &mut cands {
        cand.learn_key = Some("t'j'd'h's'd's'a".into());
    }
    assert!(!same_family(&cands[0], &cands[1]));
}

#[test]
fn a_near_variant_does_not_fold_sentences_distinct_from_the_representative() {
    let cands = [
        "对的电话是多少啊",
        "队的电话是多少啊",
        "对得电话是多少啊",
        "堆得电话是多少啊",
        "队得电话是多少啊",
    ]
    .map(sentence)
    .to_vec();
    let selected = select_compositions(&cands, 8, &[], &[]);
    let chosen: Vec<_> = selected.iter().map(|&i| cands[i].text.as_str()).collect();
    assert_eq!(
        chosen,
        [
            "对的电话是多少啊",
            "队的电话是多少啊",
            "对得电话是多少啊",
            "堆得电话是多少啊"
        ]
    );
}

#[test]
fn opening_summary_keeps_partial_words_and_single_characters_in_their_tail() {
    let mut cands = fixture();
    cands.truncate(2);
    for text in ["他家", "他", "她"] {
        let mut cand = Candidate::whole(2, text, 0.0);
        cand.full = false;
        cands.push(cand);
    }
    arrange(&mut cands, 3);
    assert_eq!(
        texts(&cands),
        ["他家电话是多少啊", "她家电话是多少啊", "他家", "他", "她"]
    );
}

#[test]
fn unified_decision_can_lift_a_deep_sentence_and_keep_pruned_sentences_selectable() {
    let (dict, _) = Dictionary::from_text("他\t100\tta\n");
    let mut engine = Engine::new(Arc::new(dict), Config::default());
    engine.set_learning(false);
    engine.set_page_size(3);
    for ch in "tajiadia".chars() {
        engine.process(Key::Letter(ch));
    }
    let mut head = Candidate::whole(8, "固定首选", 0.0);
    head.pinned = true;
    let mut single = Candidate::whole(2, "他", 0.0);
    single.full = false;
    engine.cands = vec![head, single];
    let mut sentences = fixture();
    for cand in &mut sentences {
        cand.channel = 8.0;
        cand.correction = true;
    }
    engine.cands.extend(sentences);
    let winner = engine.cands.len() - 1;
    assert!(engine.apply_unified_decision(&[winner, 2], &[2], None));
    assert_eq!(engine.cands[1].text, "他家电费是多少呀");
    assert_eq!(engine.cands[2].text, "他");
    let deferred = engine
        .cands
        .iter()
        .position(|cand| cand.text == "他家电话是多少啊")
        .unwrap();
    assert!(deferred >= engine.page_size());
    assert!(engine.set_highlight(deferred));
    assert_eq!(
        engine.pick_in_page(deferred % 3),
        [Event::Commit("他家电话是多少啊".to_owned())]
    );
}
