//! Q1:`ba` 与英文碰撞的 Phase 0 基线。
//!
//! 本文件冻结现状,不主张新架构目标:空上文的中文首位、中文上文让语气词升首、
//! 英文上文允许英文竞争、静态英文表不霸屏、整词英文仍可选。所有断言都基于
//! 现有排序;追踪报告用来记录目标在第几层进入或丢失。

use std::sync::Arc;

use crate::{Engine, Key, Script, schemes};

use super::common::{engine, rank_of, type_in, type_into};

#[test]
fn ba_prefers_backed_chinese_and_keeps_english_off_the_first_page() {
    let mut engine = engine();
    type_into(&mut engine, "ba");
    let texts = engine.candidates();
    assert!(
        matches!(texts.first().map(String::as_str), Some("把" | "吧")),
        "ba head: {texts:?}"
    );
    assert!(
        !texts
            .iter()
            .take(5)
            .any(|text| text == "ba" || text == "bad"),
        "english prefix flooded the page: {texts:?}"
    );
    let trace = engine.trace_explain("吧").expect("trace");
    assert!(trace.found);
    assert!(trace.first_loss.is_none());
    assert!(trace.detail.is_some());
}

#[test]
fn ba_after_chinese_context_promotes_the_particle() {
    let mut engine = engine();
    type_in(&mut engine, "我们走", "ba");
    let texts = engine.candidates();
    assert_eq!(texts[0], "吧", "{texts:?}");
    let trace = engine.trace_explain("吧").expect("trace");
    let rank = trace.ranks.get(&crate::TraceStage::Publication);
    assert_eq!(rank, Some(&1), "{trace:?}");
}

#[test]
fn english_context_allows_english_but_chinese_stays_selectable() {
    let mut engine = engine();
    type_in(&mut engine, "I ", "ba");
    let texts = engine.candidates();
    assert_eq!(texts[0], "bad", "{texts:?}");
    let chinese = rank_of(&engine, "吧").expect("吧 should stay selectable");
    assert!(chinese < 5, "吧 at {chinese}: {texts:?}");
}

#[test]
fn short_collisions_keep_chinese_first_and_english_selectable() {
    for (raw, chinese) in [
        ("he", "和"),
        ("can", "惨"),
        ("you", "有"),
        ("women", "我们"),
    ] {
        let mut engine = engine();
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert_eq!(texts[0], chinese, "{raw}: {texts:?}");
        assert!(
            texts.iter().any(|text| text == raw),
            "{raw}: english word missing: {texts:?}"
        );
    }
}

#[test]
fn optional_english_words_and_completions_are_recalled() {
    for (raw, chinese) in [("bus", "不是"), ("went", "问题"), ("buy", "不要")] {
        let mut engine = engine();
        type_into(&mut engine, raw);
        let texts = engine.candidates();
        assert!(texts.iter().any(|text| text == raw), "{raw}: {texts:?}");
        assert_eq!(texts[0], chinese, "{raw}: {texts:?}");
    }

    let mut english = engine();
    type_in(&mut english, "I ", "went");
    assert_eq!(english.candidates()[0], "went");

    let mut mixed = engine();
    type_in(&mut mixed, "我使用 GitHub ", "went");
    assert_eq!(mixed.candidates()[0], "问题");
    assert!(mixed.candidates().iter().any(|text| text == "went"));

    for (raw, expected) in [("goo", "Google"), ("chatgpt", "ChatGPT")] {
        let mut engine = engine();
        type_into(&mut engine, raw);
        assert_eq!(engine.candidates()[0], expected, "{raw}");
    }
}

#[test]
fn mini_dictionary_has_ba_and_does_not_flood_english() {
    let mut engine = Engine::new(
        Arc::new(lueying_dict::Dictionary::builtin()),
        crate::Config::default(),
    )
    .with_modules(Arc::new(crate::features::builtins(Script::Simplified)));
    type_into(&mut engine, "ba");
    let texts = engine.candidates();
    // Phase 0 基线:内置迷你词库尚未覆盖 `ba`(Phase 7 才升级),
    // 但英文前缀也不能因此霸屏。这里同时冻结「缺词」和「不灌英文」两个事实。
    assert!(
        !texts.iter().take(5).any(|text| text == "ba"),
        "builtin ba flooded with english: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text == "把" || text == "吧"),
        "builtin mini dictionary gained ba; update the Phase 0 baseline: {texts:?}"
    );
}

#[test]
fn xiaohe_code_keeps_both_the_chinese_word_and_the_literal_code() {
    let mut engine = engine();
    engine.set_scheme(schemes::scheme(schemes::SchemeId::Xiaohe, false));
    type_into(&mut engine, "code");
    let texts = engine.candidates();
    assert!(texts.iter().any(|text| text == "错的"), "{texts:?}");
    assert!(texts.iter().any(|text| text == "code"), "{texts:?}");
    assert_eq!(texts[0], "错的", "{texts:?}");
}

#[test]
fn english_head_still_leaves_chinese_candidates_for_the_model() {
    let mut engine = engine();
    type_in(&mut engine, "I ", "ba");
    let full = engine
        .candidates_detailed()
        .iter()
        .filter(|cand| cand.full)
        .count();
    assert!(full > 0, "no Chinese candidate after an English head");
    // 没有神经模型时,核心候选仍全部进入快照;模型准入在 Phase 5 才会裁剪。
    let snapshot = crate::session::snapshot(&engine).expect("snapshot");
    assert!(snapshot.texts.len() >= engine.candidates_detailed().len());
    assert!(snapshot.texts.iter().any(|text| text == "吧"));
}

#[test]
fn user_pin_and_learning_only_affect_their_own_english_memory() {
    let mut engine = engine();
    type_into(&mut engine, "bus");
    let index = rank_of(&engine, "bus").expect("bus candidate");
    assert!(engine.pin(index));
    assert_eq!(engine.candidates()[0], "bus");
    assert!(engine.candidates_detailed()[0].pinned);
    assert_eq!(
        engine.process(Key::Space),
        [crate::Event::Commit("bus".into())]
    );
}

/// 英文模块只追加召回结果,不再查看中文候选、也不再把自己插到索引 0。
#[test]
fn english_module_recalls_without_reordering_the_existing_list() {
    use crate::module::{CandidateContext, Module};
    use crate::{Candidate, CivilTime, UserDict};

    let user = UserDict::new();
    let ctx = CandidateContext {
        raw: "ba",
        query: "ba",
        scheme: "full",
        quick_trigger: false,
        context: "",
        host: "",
        now: CivilTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            weekday: 4,
        },
        previous: None,
        user: &user,
        english_user: Some(&user),
    };
    let mut head = Candidate::whole(2, "把", 0.0);
    head.trusted = true;
    let mut cands = vec![head];
    crate::features::EnglishModule.candidates(&ctx, &mut cands);
    assert_eq!(cands[0].text, "把");
    assert!(
        cands[1..]
            .iter()
            .all(|cand| cand.hint.as_deref() == Some("英文")),
        "{:?}",
        cands.iter().map(|cand| &cand.text).collect::<Vec<_>>()
    );
    assert!(cands.len() <= 1 + 24, "recall budget {}", cands.len());
}

/// Q1 门禁:未确认的英文静态前缀不得进入 `ba` 首屏;用户明确确认过一次后
/// 只允许一条作为「用户记忆例外」,且永远不能接管中文首位(蓝图 11.3)。
#[test]
fn every_publication_path_keeps_static_english_off_the_ba_first_page() {
    for learn in 0..2 {
        let mut engine = engine();
        if learn == 1 {
            // 用户明确确认过一次英文整词:只提高英文内部排名,不接管首位。
            engine.user.write().unwrap().learn_english("bad");
        }
        type_into(&mut engine, "ba");
        let first_page = engine
            .candidates_detailed()
            .iter()
            .take(engine.page_size())
            .filter(|cand| cand.hint.as_deref() == Some("英文"))
            .count();
        assert_eq!(
            first_page,
            usize::from(learn == 1),
            "learn={learn}: english flooded the first page: {:?}",
            engine.candidates()
        );
        assert!(matches!(engine.candidates()[0].as_str(), "把" | "吧"));
        assert!(
            engine.candidates().iter().any(|text| text == "bad"),
            "learn={learn}: english memory must stay reachable"
        );
    }
}

/// 显式置顶仍然优先于语言仲裁。
#[test]
fn pinned_english_word_still_leads_ba() {
    let mut engine = engine();
    type_into(&mut engine, "ba");
    let index = rank_of(&engine, "bad").expect("bad candidate");
    assert!(engine.pin(index));
    assert_eq!(engine.candidates()[0], "bad");
    assert!(engine.candidates_detailed()[0].pinned);
    assert_eq!(
        engine.process(Key::Space),
        [crate::Event::Commit("bad".into())]
    );
}

/// 迷你词库缺中文证据时,首屏最多一条静态英文前缀(11.3 降级规则)。
#[test]
fn mini_dictionary_first_page_has_at_most_one_static_prefix() {
    let mut engine = Engine::new(
        Arc::new(lueying_dict::Dictionary::builtin()),
        crate::Config::default(),
    )
    .with_modules(Arc::new(crate::features::builtins(Script::Simplified)));
    type_into(&mut engine, "ba");
    let english = engine
        .candidates_detailed()
        .iter()
        .take(engine.page_size())
        .filter(|cand| cand.hint.as_deref() == Some("英文"))
        .count();
    assert!(english <= 1, "{:?}", engine.candidates());
}

/// 模型重排/剪枝后的再次发布也必须守住 Q1 首屏约束。
#[test]
fn model_republication_keeps_english_off_the_ba_first_page() {
    let mut engine = engine();
    type_into(&mut engine, "ba");
    // 吧 是句首语气词,不参与模型重排;换用八/把两条普通整词。
    assert!(engine.apply_unified_decision(&[2, 0], &[], None));
    let english = engine
        .candidates_detailed()
        .iter()
        .take(engine.page_size())
        .filter(|cand| cand.hint.as_deref() == Some("英文"))
        .count();
    assert_eq!(english, 0, "{:?}", engine.candidates());
    assert!(
        engine.candidates()[..engine.page_size()]
            .iter()
            .all(|text| !text.is_ascii()),
        "{:?}",
        engine.candidates()
    );
    // 剪枝路径同样通过唯一发布器。
    let prunable = (1..engine.candidates_detailed().len())
        .find(|&index| engine.prunable(index))
        .expect("a prunable candidate");
    assert_eq!(engine.remove_candidates(engine.revision(), &[prunable]), 1);
    assert!(
        engine
            .candidates_detailed()
            .iter()
            .take(engine.page_size())
            .all(|cand| cand.hint.as_deref() != Some("英文")),
        "{:?}",
        engine.candidates()
    );
}
