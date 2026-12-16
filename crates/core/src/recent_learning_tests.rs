use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lueying_dict::{Dictionary, Dictionary3};

use crate::module::{CandidateContext, Capability, Manifest, Module, Modules};
use crate::user::{MISPICK_SECS, RECENT_PICK_SECS, set_sim_now};
use crate::{Candidate, Config, Engine, Event, Key, Script, features};

const NOW: u64 = 1_800_000_000;
const WORDS: &[(&str, u64, &str)] = &[
    ("你", 100_000, "ni"),
    ("尼", 40_000, "ni"),
    ("妮", 30_000, "ni"),
    ("泥", 20_000, "ni"),
    ("拟", 10_000, "ni"),
    ("逆", 5_000, "ni"),
    ("腻", 3_000, "ni"),
    ("旎", 1, "ni"),
    ("好", 100_000, "hao"),
    ("浩", 5_000, "hao"),
    ("你好", 100_000, "ni'hao"),
];

fn engine() -> Engine {
    let entries: Vec<_> = WORDS
        .iter()
        .map(|&(word, freq, key)| (word.to_owned(), freq, key.to_owned()))
        .collect();
    let dict = Dictionary::from_binary(&Dictionary3::pack(&entries)).unwrap();
    Engine::new(Arc::new(dict), Config::default())
}

fn type_into(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        let key = if ch == '\'' {
            Key::Punct(ch)
        } else {
            Key::Letter(ch)
        };
        assert!(engine.process(key).is_empty());
    }
    assert_eq!(engine.comp.as_ref().unwrap().raw, raw);
}

fn position(engine: &Engine, text: &str) -> usize {
    engine
        .cands
        .iter()
        .position(|cand| cand.text == text)
        .unwrap()
}

fn pick(engine: &mut Engine, text: &str) {
    let index = position(engine, text);
    assert_eq!(engine.pick(index), [Event::Commit(text.to_owned())]);
}

struct DropCandidate {
    enabled: AtomicBool,
    word: &'static str,
}

impl Module for DropCandidate {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "test-drop",
            name: "Test candidate filter",
            version: "1",
            capabilities: &[Capability::Candidates],
            triggers: &[],
        }
    }

    fn candidates(&self, _: &CandidateContext<'_>, cands: &mut Vec<Candidate>) {
        if self.enabled.load(Ordering::Relaxed) {
            cands.retain(|cand| cand.text != self.word);
        }
    }
}

#[test]
fn first_correction_stays_on_first_page_after_rerank_and_prune() {
    set_sim_now(NOW);
    let mut e = engine();
    e.set_page_size(5);
    type_into(&mut e, "ni");
    assert!(position(&e, "旎") >= 5);
    pick(&mut e, "旎");
    e.set_context("今天");
    type_into(&mut e, "ni");
    let target = position(&e, "旎");
    assert!((1..5).contains(&target));
    assert_eq!(e.cands[0].text, "你");
    assert!(e.cands[target].personal > 0.0);
    assert!(!e.cands[target].learned_enough());

    // Exercise the recent-choice guard independently of dictionary and score protection.
    e.cands[target].trusted = false;
    e.cands[target].personal = 0.0;
    let tail = e
        .cands
        .iter()
        .enumerate()
        .skip(5)
        .find(|(_, cand)| cand.full && cand.exact && !cand.weaker_reading)
        .unwrap()
        .0;
    let count = e.cands.len();
    assert!(e.apply_unified_decision(&[tail, target], &[target], None));
    assert_eq!(e.cands.len(), count);
    let target = position(&e, "旎");
    assert!((1..5).contains(&target));
    assert_eq!(e.cands[0].text, "你");

    e.cands.swap(target, 3);
    e.cands[4].pinned = true;
    let pinned = e.cands[4].text.clone();
    assert!(e.reorder_candidates(&[tail, 3]));
    // 发布器把用户置顶项固定在首位;近期选择仍保留在首页可见范围内。
    assert_eq!(e.cands[0].text, pinned);
    assert!((1..5).contains(&position(&e, "旎")));
}

#[test]
fn missing_dictionary_candidate_recovers_pyd4_reading_and_frequency() {
    set_sim_now(NOW);
    let drop = Arc::new(DropCandidate {
        enabled: AtomicBool::new(false),
        word: "旎",
    });
    let mut e = engine().with_modules(Arc::new(Modules::new().register(drop.clone())));
    type_into(&mut e, "ni");
    let expected_freq = e.cands[position(&e, "旎")].freq;
    assert!(expected_freq > 0);
    pick(&mut e, "旎");
    drop.enabled.store(true, Ordering::Relaxed);
    type_into(&mut e, "ni");
    let target = position(&e, "旎");
    assert!((1..5).contains(&target));
    let candidate = &e.cands[target];
    assert_eq!(candidate.freq, expected_freq);
    assert_eq!(candidate.learn_key.as_deref(), Some("ni"));
    assert_eq!(candidate.spans, [(0, 2)]);
    assert!(candidate.trusted);
    pick(&mut e, "旎");
    assert!(e.composition().is_none());
}

#[test]
fn one_segmented_selection_recalls_the_new_word_with_its_actual_keys() {
    set_sim_now(NOW);
    let drop = Arc::new(DropCandidate {
        enabled: AtomicBool::new(false),
        word: "拟浩",
    });
    let mut e = engine().with_modules(Arc::new(Modules::new().register(drop.clone())));
    let scheme = crate::schemes::shuangpin::Shuangpin::by_id("xiaohe").unwrap();
    e.set_scheme(Arc::new(scheme));
    type_into(&mut e, "nihc");
    pick(&mut e, "拟");
    assert_eq!(e.comp.as_ref().unwrap().raw, "hc");
    pick(&mut e, "浩");
    assert!(e.export_user().contains("w\tni'hao\t拟浩\t1\t"));
    drop.enabled.store(true, Ordering::Relaxed);
    e.set_context("昨天。");
    type_into(&mut e, "nihc");
    let target = position(&e, "拟浩");
    assert!((1..5).contains(&target));
    let candidate = &e.cands[target];
    assert_eq!(candidate.freq, 0);
    assert_eq!(candidate.learn_key.as_deref(), Some("ni'hao"));
    assert_eq!(candidate.spans[candidate.consume - 1].1, 4);
    assert!(!candidate.learned_enough());
    pick(&mut e, "拟浩");
    assert!(e.composition().is_none());

    e.set_scheme(Arc::new(crate::scheme::FullPinyin));
    type_into(&mut e, "nihc");
    assert!(!e.candidates().iter().any(|text| text == "拟浩"));
}

#[test]
fn one_use_is_enough_for_a_user_only_reading() {
    set_sim_now(NOW);
    let mut e = engine();
    e.user.write().unwrap().learn("ni'hao", "祢皓");
    type_into(&mut e, "nihao");
    let candidate = &e.cands[position(&e, "祢皓")];
    assert_eq!(candidate.freq, 0);
    assert!(candidate.learned);
    assert!(!candidate.learned_enough());
}

#[test]
fn same_key_reselection_and_demotion_withdraw_recent_slots() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "ni");
    pick(&mut e, "旎");
    type_into(&mut e, "ni");
    pick(&mut e, "腻");
    type_into(&mut e, "ni");
    assert!(position(&e, "旎") >= 5);
    assert!((1..5).contains(&position(&e, "腻")));
    assert!(e.demote(position(&e, "腻")));
    assert!(position(&e, "腻") >= 5);
    assert!(e.user.read().unwrap().recent_pick("full", "ni").is_none());
}

#[test]
fn expired_choice_no_longer_restores_a_missing_candidate() {
    set_sim_now(NOW);
    let drop = Arc::new(DropCandidate {
        enabled: AtomicBool::new(false),
        word: "旎",
    });
    let mut e = engine().with_modules(Arc::new(Modules::new().register(drop.clone())));
    type_into(&mut e, "ni");
    pick(&mut e, "旎");
    drop.enabled.store(true, Ordering::Relaxed);
    set_sim_now(NOW + RECENT_PICK_SECS + 1);
    type_into(&mut e, "ni");
    assert!(!e.candidates().iter().any(|text| text == "旎"));
}

#[test]
fn enter_learns_english_only_from_explicit_non_private_input() {
    set_sim_now(NOW);
    let mut e = engine().with_modules(Arc::new(features::builtins(Script::Simplified)));
    for (word, prefix) in [("codex", "cod"), ("vite", "vit")] {
        type_into(&mut e, word);
        assert_eq!(e.process(Key::Enter), [Event::Commit(word.to_owned())]);
        let user = e.user.read().unwrap();
        let matches = user.english_matches_prefix(prefix);
        assert_eq!(matches.len(), 1);
        let entry = matches[0];
        assert_eq!(
            (
                &*entry.key,
                &*entry.word,
                entry.uses,
                entry.confirmations,
                entry.last
            ),
            (word, word, 1, 1, NOW)
        );
        assert!(user.entries(word).is_empty());
    }
    for raw in ["vjt", "ucafe", "ni'hao"] {
        type_into(&mut e, raw);
        assert_eq!(e.process(Key::Enter), [Event::Commit(raw.to_owned())]);
        assert!(e.user.read().unwrap().english_entry(raw).is_none());
    }
    e.set_learning(false);
    type_into(&mut e, "vite");
    assert_eq!(e.process(Key::Enter), [Event::Commit("vite".into())]);
    assert_eq!(
        e.user.read().unwrap().english_entry("vite").unwrap().uses,
        1
    );
}

#[test]
fn choosing_an_english_completion_records_the_whole_word_and_no_pinyin() {
    struct EnglishCompletion;
    impl Module for EnglishCompletion {
        fn manifest(&self) -> Manifest {
            Manifest {
                id: "test-english",
                name: "Test English completion",
                version: "1",
                capabilities: &[Capability::Candidates],
                triggers: &[],
            }
        }

        fn candidates(&self, ctx: &CandidateContext<'_>, cands: &mut Vec<Candidate>) {
            if ctx.raw == "gith" {
                let mut cand = Candidate::whole(ctx.raw.len(), "GitHub", 0.0);
                cand.verbatim_english = true;
                cand.full = false;
                cands.insert(0, cand);
            }
        }
    }
    let mut e = engine().with_modules(Arc::new(
        Modules::new().register(Arc::new(EnglishCompletion)),
    ));
    for key in [Some(Key::Space), Some(Key::Digit(1)), None] {
        type_into(&mut e, "gith");
        if let Some(key) = key {
            let events = e.process(key);
            assert_eq!(events, [Event::Commit("GitHub".into())]);
        } else {
            pick(&mut e, "GitHub");
        }
    }
    let user = e.user.read().unwrap();
    let entry = user.english_entry("github").unwrap();
    assert_eq!(
        (&*entry.word, entry.uses, entry.confirmations),
        ("GitHub", 2, 2)
    );
    assert!(user.english_entry("gith").is_none());
    assert!(user.entries("gith").is_empty());
    assert!(user.raw_words("gith", "").is_empty());
}

#[test]
fn recent_choice_in_slot_four_moves_into_a_three_item_page_after_the_mispick_window() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "ni");
    pick(&mut e, "旎");

    set_sim_now(NOW + MISPICK_SECS + 1);
    e.set_page_size(3);
    type_into(&mut e, "ni");
    let target = position(&e, "旎");
    assert!((1..3).contains(&target));
    e.cands.swap(target, 4);
    e.republish();
    assert!((1..3).contains(&position(&e, "旎")));
    assert_eq!(e.cands[0].text, "你");
}

#[test]
fn default_space_learns_without_claiming_a_recent_slot() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "ni");
    assert_eq!(e.process(Key::Space), [Event::Commit("你".into())]);
    {
        let user = e.user.read().unwrap();
        assert!(!user.entries("ni").is_empty());
        assert!(user.recent_pick("full", "ni").is_none());
    }

    type_into(&mut e, "ni");
    let target = position(&e, "旎");
    assert!(e.set_highlight(target));
    assert_eq!(e.process(Key::Space), [Event::Commit("旎".into())]);
    assert_eq!(
        e.user
            .read()
            .unwrap()
            .recent_pick("full", "ni")
            .unwrap()
            .word,
        "旎"
    );
}

#[test]
fn shuangpin_recalls_actual_and_expanded_raw_keys_after_recent_choices_expire() {
    set_sim_now(NOW);
    let mut e = engine();
    e.set_scheme(Arc::new(
        crate::schemes::shuangpin::Shuangpin::by_id("xiaohe").unwrap(),
    ));
    {
        let mut user = e.user.write().unwrap();
        user.learn_raw("nihc", "倪皓", "");
        user.learn_raw("nihao", "霓颢", "");
    }
    set_sim_now(NOW + RECENT_PICK_SECS + 1);
    type_into(&mut e, "nihc");
    for word in ["倪皓", "霓颢"] {
        let candidate = &e.cands[position(&e, word)];
        assert!(candidate.full && candidate.personal > 0.0);
        assert_eq!(candidate.spans[candidate.consume - 1].1, 4);
    }
    pick(&mut e, "倪皓");
    assert!(e.composition().is_none());
}
