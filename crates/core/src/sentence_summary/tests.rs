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
