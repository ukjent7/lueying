use std::sync::Arc;

use lueying_dict::Dictionary;

use crate::{Config, Engine, Event, Key, Script, candidate_pool, features, schemes, session};

const DICT: &str = "不是\t100000\tbu'shi\n问题\t100000\twen'ti\n不要\t90000\tbu'yao\n错的\t10000\tcuo'de\n差\t100\tcha\n推广平台\t100\ttui'guang'ping'tai\n你\t10000\tni\n等\t1000000\tdeng\n扽\t1\tden\n和\t100000\the\n参\t100000\tcan\n有\t100000\tyou\n我们\t100000\two'men\n";

fn dict() -> Arc<Dictionary> {
    let (dict, errors) = Dictionary::from_text(DICT);
    assert_eq!(errors, 0);
    Arc::new(dict)
}

fn mixed_engine() -> Engine {
    Engine::new(dict(), Config::default())
        .with_modules(Arc::new(features::builtins(Script::Simplified)))
}

fn plain_engine() -> Engine {
    Engine::new(dict(), Config::default())
}

fn type_into(engine: &mut Engine, text: &str) {
    for ch in text.chars() {
        let events = engine.process(Key::Letter(ch));
        assert!(events.is_empty(), "{ch}: {events:?}");
    }
}

fn full_texts(engine: &Engine) -> Vec<String> {
    engine
        .candidates_detailed()
        .iter()
        .filter(|cand| cand.full)
        .map(|cand| cand.text.clone())
        .collect()
}

#[test]
fn mixed_pinyin_keeps_english_selectable() {
    for (raw, chinese) in [("bus", "不是"), ("went", "问题"), ("buy", "不要")] {
        let mut engine = mixed_engine();
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert_eq!(&texts[..2], &[chinese, raw], "{raw}: {texts:?}");

        let mut plain = plain_engine();
        type_into(&mut plain, raw);
        assert_eq!(full_texts(&engine), full_texts(&plain), "{raw}");

        assert!(!engine.promote(1));
        assert_eq!(
            engine.process(Key::Digit(2)),
            [Event::Commit(raw.to_string())]
        );
        assert!(engine.composition().is_none());
    }

    let mut spaced = mixed_engine();
    type_into(&mut spaced, "bus");
    assert_eq!(
        spaced.process(Key::Space),
        [Event::Commit("不是".to_string())]
    );

    let mut den = mixed_engine();
    type_into(&mut den, "den");
    assert_eq!(&den.candidates()[..2], &["等", "den"]);
    assert!(den.candidates_detailed()[0].edits > 0);
    assert!(
        den.candidates_detailed()
            .iter()
            .any(|cand| { cand.text == "扽" && cand.lexical_evidence && cand.edits == 0 })
    );
}

#[test]
fn mixed_input_uses_the_active_scheme_and_clause() {
    let mut xiaohe = mixed_engine();
    xiaohe.set_scheme(schemes::scheme(schemes::SchemeId::Xiaohe, false));
    type_into(&mut xiaohe, "code");
    let texts = xiaohe.candidates();
    assert_eq!(&texts[..2], &["错的", "code"], "{texts:?}");

    for (context, head) in [
        ("I ", "went"),
        ("我使用 GitHub ", "问题"),
        ("这不是", "问题"),
        ("请查看 example.org ", "问题"),
        ("It was useful. I ", "went"),
    ] {
        let mut engine = mixed_engine();
        engine.set_context(context);
        type_into(&mut engine, "went");
        let texts = engine.candidates();
        assert_eq!(texts[0], head, "{context:?}: {texts:?}");
        assert!(texts.iter().any(|text| text == "问题"));
        assert!(texts.iter().any(|text| text == "went"));
    }
}

#[test]
fn names_beat_unsupported_guesses_and_shortcuts_keep_priority() {
    let mut chatgpt = mixed_engine();
    type_into(&mut chatgpt, "chatgpt");
    assert_eq!(chatgpt.candidates()[0], "ChatGPT");
    assert!(
        chatgpt
            .candidates_detailed()
            .iter()
            .any(|cand| cand.full && cand.words.len() > 1),
        "{:?}",
        chatgpt.candidates_detailed()
    );
    assert_eq!(
        chatgpt.process(Key::Space),
        [Event::Commit("ChatGPT".to_string())]
    );

    let mut input = mixed_engine();
    type_into(&mut input, "in");
    assert_eq!(input.candidates()[0], "in");

    let mut vscode = mixed_engine();
    type_into(&mut vscode, "vscode");
    assert_eq!(vscode.candidates()[0], "VSCode");

    let mut arrows = mixed_engine();
    type_into(&mut arrows, "vjt");
    assert_eq!(arrows.candidates()[0], "↑");

    for text in ["固定短语", "went"] {
        let phrases = Arc::new(features::CustomPhrases::from_text(&format!(
            "{text}\twent\n"
        )));
        let modules = features::registry_with_script(
            Some(phrases),
            Arc::new(features::Prediction::new()),
            Arc::new(features::ScriptModule::new(Script::Simplified)),
        );
        let mut custom = Engine::new(dict(), Config::default()).with_modules(modules);
        type_into(&mut custom, "went");
        assert_eq!(custom.candidates()[0], text);
        assert!(custom.candidates_detailed()[0].quick);
        assert_eq!(
            custom
                .candidates()
                .iter()
                .filter(|item| item.as_str() == "went")
                .count(),
            1
        );
    }
}

#[test]
fn only_explicit_pin_overrides_backed_chinese() {
    let mut engine = mixed_engine();
    {
        let mut user = engine.user.write().unwrap();
        for _ in 0..8 {
            user.learn("bus", "bus");
        }
        assert!(user.promoted("bus", "bus"));
    }

    type_into(&mut engine, "bus");
    assert_eq!(engine.candidates()[0], "不是");
    assert_eq!(
        engine
            .candidates()
            .iter()
            .filter(|text| text.as_str() == "bus")
            .count(),
        1
    );

    assert!(engine.pin(1));
    assert_eq!(engine.candidates()[0], "bus");
    assert!(engine.candidates_detailed()[0].pinned);
    assert!(session::pinned_candidates(&engine));
    assert!(engine.candidates_detailed()[0].words.is_empty());
    assert_eq!(
        engine.process(Key::Space),
        [Event::Commit("bus".to_string())]
    );

    let exported = engine.export_user();
    let mut restored = mixed_engine();
    restored.import_user(&exported);
    type_into(&mut restored, "bus");
    assert_eq!(restored.candidates()[0], "bus");
    assert!(restored.candidates_detailed()[0].pinned);
    assert!(session::pinned_candidates(&restored));
}

#[test]
fn static_table_is_sorted_and_carries_wordfreq_priors() {
    let table = super::table();
    assert!(table.len() > 20_000, "{} entries", table.len());
    assert!(table.windows(2).all(|pair| pair[0].key < pair[1].key));
    let zipf = |key: &str| {
        table
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.zipf_x100)
    };
    // wordfreq 3.1.1; see tools/enrich_en_freq.py for the provenance.
    assert_eq!(zipf("good"), Some(612));
    assert_eq!(zipf("google"), Some(486));
    assert_eq!(zipf("github"), Some(318));
    assert_eq!(zipf("nuevo"), Some(276));
    assert!(
        table.iter().filter(|entry| entry.zipf_x100 > 0).count() > 19_000,
        "wordfreq coverage regressed"
    );
}

#[test]
fn static_table_accepts_two_and_three_columns() {
    let entries = super::parse_table("goo\tgoo\ngoogle\tGoogle\t486\n");
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.key, entry.word, entry.zipf_x100))
            .collect::<Vec<_>>(),
        [("goo", "goo", 0), ("google", "Google", 486)]
    );
}

#[test]
fn prefix_completion_returns_canonical_english_without_flooding() {
    for (raw, expected) in [
        ("goog", "Google"),
        ("google", "Google"),
        ("gith", "GitHub"),
        ("github", "GitHub"),
        ("typescript", "TypeScript"),
        ("docker", "docker"),
    ] {
        let mut engine = mixed_engine();
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert_eq!(texts[0], expected, "{raw}: {texts:?}");
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == expected)
                .count(),
            1,
            "{raw}: {texts:?}"
        );
    }

    let mut goo = mixed_engine();
    type_into(&mut goo, "goo");
    let texts = goo.candidates();
    assert_eq!(&texts[..2], &["Google", "good"], "{texts:?}");
    assert!(
        texts.len() <= 8,
        "english completion flooded the board: {texts:?}"
    );

    let mut latin = mixed_engine();
    latin.set_context("I use ");
    type_into(&mut latin, "goo");
    assert_eq!(latin.candidates()[0], "Google", "{:?}", latin.candidates());

    let mut learned = mixed_engine();
    type_into(&mut learned, "goog");
    assert_eq!(
        learned.process(Key::Digit(1)),
        [Event::Commit("Google".to_string())]
    );
    type_into(&mut learned, "goo");
    let texts = learned.candidates();
    assert_eq!(texts[0], "Google", "{texts:?}");
    assert_eq!(
        texts[1..]
            .iter()
            .filter(|text| text.as_str() == "Google")
            .count(),
        0,
        "{texts:?}"
    );
}

#[test]
fn short_english_collisions_stay_behind_backed_chinese() {
    for (raw, chinese) in [
        ("he", "和"),
        ("can", "参"),
        ("you", "有"),
        ("women", "我们"),
    ] {
        let mut engine = mixed_engine();
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert_eq!(texts[0], chinese, "{raw}: {texts:?}");
        assert_eq!(texts[1], raw, "{raw}: {texts:?}");
    }
}

#[test]
fn learned_technical_word_recalls_exactly_and_by_prefix() {
    let mut engine = mixed_engine();
    type_into(&mut engine, "codex");
    assert_eq!(engine.process(Key::Enter), [Event::Commit("codex".into())]);
    {
        let user = engine.user.read().unwrap();
        let entry = user.english_entry("codex").unwrap();
        assert_eq!(
            (&*entry.word, entry.uses, entry.confirmations),
            ("codex", 1, 1)
        );
    }

    type_into(&mut engine, "codex");
    let texts = engine.candidates();
    assert_eq!(texts[0], "codex", "{texts:?}");
    assert_eq!(
        texts.iter().filter(|text| text.as_str() == "codex").count(),
        1,
        "{texts:?}"
    );
    assert!(engine.process(Key::Esc).is_empty());

    type_into(&mut engine, "cod");
    let texts = engine.candidates();
    let codex = texts
        .iter()
        .position(|text| text == "codex")
        .unwrap_or_else(|| panic!("{texts:?}"));
    assert!(codex < 4, "{texts:?}");
    assert_eq!(
        texts.iter().filter(|text| text.as_str() == "codex").count(),
        1,
        "{texts:?}"
    );
}

#[test]
fn chinese_typo_readings_keep_static_english_prefixes_off_the_first_page() {
    // Phase 2: 英文模块是纯召回器,合法中文字面读法下仍会召回静态前缀;
    // 11.3 的确定性约束要求它们不得进入首屏,而不是从候选池里消失。
    for (raw, head) in [("si", "是"), ("shi", "是"), ("nue", "虐"), ("hoa", "好")] {
        let mut engine = Engine::new(Arc::new(Dictionary::builtin()), Config::default())
            .with_modules(Arc::new(features::builtins(Script::Simplified)));
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert_eq!(texts[0], head, "{raw}: {texts:?}");
        let english_on_page = engine
            .candidates_detailed()
            .iter()
            .take(engine.page_size())
            .filter(|cand| cand.hint.as_deref() == Some("英文"))
            .count();
        assert_eq!(
            english_on_page, 0,
            "{raw}: english prefix flooded the first page: {texts:?}"
        );
    }
}

#[test]
fn chinese_whole_word_beats_canonical_english_name() {
    let (dict, errors) = Dictionary::from_text(&format!("{DICT}台湾\t1000000\ttai'wan\n"));
    assert_eq!(errors, 0);
    let dict = Arc::new(dict);
    for (script, head) in [(Script::Simplified, "台湾"), (Script::Traditional, "臺灣")] {
        let mut engine = Engine::new(Arc::clone(&dict), Config::default())
            .with_modules(Arc::new(features::builtins(script)));
        type_into(&mut engine, "taiwan");
        assert_eq!(engine.candidates()[0], head, "{engine:?}", engine = script);
    }
}

#[test]
fn demoting_english_completion_withdraws_only_its_english_memory() {
    let now = 1_800_000_000;
    crate::user::set_sim_now(now);
    let mut engine = mixed_engine();
    let chinese_level = {
        let mut user = engine.user.write().unwrap();
        user.learn("github", "GitHub");
        user.learn("github", "GitHub");
        user.learn_english("GitHub");
        user.learn_english("GitHub");
        user.remember_pick(
            "full",
            "gith",
            crate::user::RecentPick {
                word: "GitHub".into(),
                display: "GitHub".into(),
                key: "github".into(),
                spans: vec![(0, 4)],
                exact: true,
                trusted: false,
                at: now,
            },
        );
        assert!(user.recent_pick("full", "gith").is_some());
        user.level("github", "GitHub")
    };
    assert!(chinese_level > 0.0);
    type_into(&mut engine, "gith");
    for remaining in [1, 0] {
        let index = engine
            .cands
            .iter()
            .position(|cand| cand.verbatim_english && cand.text == "GitHub")
            .unwrap();
        assert!(engine.demote(index));
        let user = engine.user.read().unwrap();
        assert_eq!(user.level("github", "GitHub"), chinese_level);
        assert!(user.recent_pick("full", "gith").is_none());
        if remaining == 0 {
            assert!(user.english_entry("github").is_none());
        } else {
            let entry = user.english_entry("github").unwrap();
            assert_eq!((entry.uses, entry.confirmations), (remaining, remaining));
        }
    }
}

fn mixed_joint_dict() -> Arc<Dictionary> {
    let text = format!(
        "{DICT}我\t1000000\two\n在\t800000\tzai\n用\t900000\tyong\n写\t500000\txie\n一\t1000000\tyi\n个\t900000\tge\n把\t1119162\tba\n吧\t2767395\tba\n我们\t100000\two'men\n门\t100000\tmen\n是\t900000\tshi\n按\t300000\tan\n机\t400000\tji\n"
    );
    let (dict, errors) = Dictionary::from_text(&text);
    assert_eq!(errors, 0);
    Arc::new(dict)
}

fn mixed_joint_engine() -> Engine {
    let mut engine = Engine::new(mixed_joint_dict(), Config::default())
        .with_modules(Arc::new(features::builtins(Script::Simplified)));
    engine.set_page_size(30);
    engine
}

#[test]
fn valid_pinyin_collisions_never_gain_a_mixed_span() {
    for (raw, head) in [
        ("ba", "把"),
        ("he", "和"),
        ("wo", "我"),
        ("shi", "是"),
        ("ni", "你"),
        ("an", "按"),
        ("ji", "机"),
        ("women", "我们"),
    ] {
        let mut engine = mixed_joint_engine();
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert!(
            matches!(texts.first().map(String::as_str), Some("把" | "吧") if raw == "ba")
                || texts.first().map(String::as_str) == Some(head),
            "{raw}: {texts:?}"
        );
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .all(|cand| cand.source != Some(lueying_ranking::Source::MixedComposition)),
            "{raw}: mixed span entered a valid pinyin collision: {texts:?}"
        );
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .take(engine.page_size())
                .all(|cand| cand.hint.as_deref() != Some("混合")),
            "{raw}: mixed hint on first page: {texts:?}"
        );
    }
}

#[test]
fn mixed_spans_compose_chinese_and_english_in_one_path() {
    for (raw, expected) in [
        ("wozaiyongchatgpt", "我在用ChatGPT"),
        ("yongrustxie", "用Rust写"),
        ("yigeapi", "一个API"),
    ] {
        let mut engine = mixed_joint_engine();
        type_into(&mut engine, raw);
        let cands = engine.candidates_detailed();
        let cand = cands
            .iter()
            .find(|cand| cand.text == expected)
            .unwrap_or_else(|| panic!("{raw}: {expected} missing: {cands:?}"));
        assert_eq!(
            cand.source,
            Some(lueying_ranking::Source::MixedComposition),
            "{raw}"
        );
        assert_eq!(cand.hint.as_deref(), Some("混合"), "{raw}");
        assert!(!cand.verbatim_english, "{raw}");
        assert_eq!(
            candidate_pool::learn_policy_of(cand),
            lueying_ranking::LearnPolicy::MixedExplicit,
            "{raw}"
        );
    }
}

#[test]
fn mixed_terminal_prefix_is_allowed_but_internal_prefix_is_not() {
    let mut terminal = mixed_joint_engine();
    type_into(&mut terminal, "yonggoog");
    assert!(
        terminal.candidates().iter().any(|text| text == "用Google"),
        "{:?}",
        terminal.candidates()
    );

    let mut internal = mixed_joint_engine();
    type_into(&mut internal, "yonggoxie");
    assert!(
        internal
            .candidates()
            .iter()
            .all(|text| !text.contains("Goo")),
        "internal prefix leaked: {:?}",
        internal.candidates()
    );
}

#[test]
fn mixed_confirmation_records_mixed_explicit_and_learns_only_the_english_word() {
    use crate::commit_intent::{CommitExecutionMode, LearningAction};

    let mut engine = mixed_joint_engine();
    engine.set_commit_execution_mode(CommitExecutionMode::DeferredAck);
    type_into(&mut engine, "wozaiyongchatgpt");
    let index = engine
        .candidates()
        .iter()
        .position(|text| text == "我在用ChatGPT")
        .expect("mixed candidate");
    assert_eq!(
        engine.process(Key::Digit(u8::try_from(index + 1).unwrap())),
        [Event::Commit("我在用ChatGPT".to_string())]
    );

    let intents = engine.pending_commit_intents();
    assert_eq!(intents.len(), 1, "{intents:?}");
    let intent = &intents[0];
    assert_eq!(
        intent.learn_policy,
        lueying_ranking::LearnPolicy::MixedExplicit
    );
    assert_eq!(intent.canonical_text, "我在用ChatGPT");
    assert!(
        intent.learning_delta.actions().iter().all(
            |action| matches!(action, LearningAction::LearnEnglish { word } if word == "ChatGPT")
        ),
        "{:?}",
        intent.learning_delta.actions()
    );
    // DeferredAck: ACK 之前共享词库零变化。
    assert!(
        engine
            .user
            .read()
            .unwrap()
            .english_entry("chatgpt")
            .is_none()
    );

    let commit_id = intent.commit_id;
    assert!(
        engine
            .acknowledge_commit(
                commit_id,
                lueying_memory::event::WriteProof::ImmediateCompat
            )
            .is_some_and(|transition| transition.applies_learning())
    );
    let user = engine.user.read().unwrap();
    assert!(user.english_entry("chatgpt").is_some());
    assert_eq!(user.level("wo'zai'yong'chatgpt", "我在用ChatGPT"), 0.0);
    assert!(user.english_entry("ba").is_none());
}

#[test]
fn confirming_a_mixed_expression_never_pollutes_ba_with_an_english_prefix() {
    let mut engine = mixed_joint_engine();
    type_into(&mut engine, "wozaiyongchatgpt");
    let index = engine
        .candidates()
        .iter()
        .position(|text| text == "我在用ChatGPT")
        .expect("mixed candidate");
    assert_eq!(
        engine.process(Key::Digit(u8::try_from(index + 1).unwrap())),
        [Event::Commit("我在用ChatGPT".to_string())]
    );
    assert!(
        engine
            .user
            .read()
            .unwrap()
            .english_entry("chatgpt")
            .is_some(),
        "explicit english span should be confirmed"
    );

    type_into(&mut engine, "ba");
    let texts = engine.candidates();
    assert!(
        matches!(texts.first().map(String::as_str), Some("把" | "吧")),
        "ba head after mixed confirmation: {texts:?}"
    );
    let english_on_first_page = engine
        .candidates_detailed()
        .iter()
        .take(engine.page_size())
        .filter(|cand| cand.hint.as_deref() == Some("英文"))
        .count();
    assert_eq!(
        english_on_first_page, 0,
        "mixed confirmation polluted ba: {texts:?}"
    );
    assert!(
        engine
            .candidates_detailed()
            .iter()
            .all(|cand| cand.source != Some(lueying_ranking::Source::MixedComposition)),
        "ba gained a mixed span: {texts:?}"
    );
    assert!(engine.user.read().unwrap().english_entry("ba").is_none());
}
