//! 候选证据模型的性质:身份稳定、语义独立、证据不互相推导。

use lueying_ranking::{
    Candidate, CandidateId, CandidatePool, Coverage, DictionaryEvidence, Language, LearnPolicy,
    Learning, LexicalEvidence, LexicalForm, PersonalEvidence, Placement, PoolRevision, Reading,
    ReadingKind, Source, Split,
};

fn candidate(text: &str, source: Source) -> Candidate {
    Candidate::new(text, source)
}

#[test]
fn pool_assigns_dense_ids_and_keeps_them_stable_through_reordering() {
    let mut pool = CandidatePool::new(PoolRevision(7));
    let first = pool.insert(candidate("把", Source::Dictionary));
    let second = pool.insert(candidate("吧", Source::Dictionary));
    assert_eq!(first.id(), CandidateId(0));
    assert_eq!(second.id(), CandidateId(1));
    assert_eq!(pool.get(first.id()).map(|c| c.text.as_str()), Some("把"));
    assert_eq!(pool.id_of("吧"), Some(CandidateId(1)));

    // 排序/分层只改顺序,不改 ID;发布视图是池外的事。
    let ids: Vec<CandidateId> = pool.iter().map(|candidate| candidate.id).collect();
    assert_eq!(ids, [CandidateId(0), CandidateId(1)]);
    assert_eq!(pool.texts().collect::<Vec<_>>(), ["把", "吧"]);
}

#[test]
fn candidate_references_are_only_valid_in_their_revision() {
    let mut pool = CandidatePool::new(PoolRevision(1));
    let reference = pool.insert(candidate("好", Source::Dictionary));
    assert!(pool.resolve(reference).is_some());

    let next = CandidatePool::new(PoolRevision(2));
    assert!(next.resolve(reference).is_none());
    assert_eq!(PoolRevision(1), reference.revision());
}

#[test]
fn coverage_and_reading_are_independent_enough_to_describe_english_completion() {
    // `ba → bad`:英文前缀补全吃完整个输入,仍然是补全而不是整词读法。
    let mut completion = candidate("bad", Source::EnglishDictionary);
    completion.coverage.kind = Coverage::Whole;
    completion.coverage.raw_end = 2;
    completion.coverage.query_end = 2;
    completion.reading = Reading {
        kind: ReadingKind::EnglishPrefix,
        exact: false,
        ..Reading::default()
    };
    // `bad → bad`:整词精确命中。
    let mut exact = candidate("bad", Source::EnglishDictionary);
    exact.coverage.kind = Coverage::Whole;
    exact.coverage.raw_end = 3;
    exact.reading = Reading {
        kind: ReadingKind::EnglishExact,
        exact: true,
        ..Reading::default()
    };

    assert!(completion.consumes_all());
    assert!(exact.consumes_all());
    assert_ne!(completion.reading.kind, exact.reading.kind);
    // 覆盖相同不代表读法相同,读法不同也不代表来源不同。
    assert_eq!(completion.source, exact.source);
}

#[test]
fn chinese_prefix_and_whole_readings_keep_separate_lexical_evidence() {
    // `jintianwomen → 今天` 吃前缀;整词路径与组合路径可以同时成立。
    let mut prefix = candidate("今天", Source::Dictionary);
    prefix.coverage.kind = Coverage::Prefix;
    prefix.coverage.raw_end = 7;
    prefix.coverage.query_end = 7;
    prefix.coverage.remaining_raw = 5;
    prefix.reading = Reading {
        kind: ReadingKind::FullPinyin,
        exact: true,
        ..Reading::default()
    };
    prefix.split = Split {
        words: vec!["今天".to_string()],
        syllables: vec![(0, 3), (3, 7)],
    };
    prefix.lexical = LexicalEvidence {
        has_dictionary_whole: true,
        has_composition: true,
        primary_form: LexicalForm::WholeLexeme,
    };
    prefix.dictionary = DictionaryEvidence {
        trusted_reading: true,
        freq: 500_000,
        sentence: false,
        lexical_backed: true,
        attested_context: false,
    };

    assert!(prefix.coverage.is_prefix());
    assert_eq!(prefix.lexical.primary_form, LexicalForm::WholeLexeme);
    assert!(prefix.lexical.has_dictionary_whole && prefix.lexical.has_composition);
    // 词典可信不等于模型资格或学习行为。
    assert!(prefix.eligibility.neural_score);
    assert_eq!(prefix.learning.policy, LearnPolicy::Chinese);
}

#[test]
fn personal_subword_gains_never_prove_a_whole_sentence_confirmation() {
    // 用户学过「今天」,输入「今天我们一起去吃饭」时三条候选都可能有局部收益。
    let mut learned_subword = PersonalEvidence {
        component_gain: 2.4,
        transition_gain: 1.1,
        raw_memory_gain: 0.5,
        recent_pick_gain: 0.3,
        pinned: true,
        ..PersonalEvidence::default()
    };
    assert!(learned_subword.has_gain());
    assert!(!learned_subword.has_whole_confirmation());
    assert!(!learned_subword.is_rejected());

    learned_subword.whole_confirmations = 1;
    assert!(learned_subword.has_whole_confirmation());
}

#[test]
fn explicit_rejection_is_its_own_signal() {
    let rejected = PersonalEvidence {
        explicit_rejection: 1.0,
        ..PersonalEvidence::default()
    };
    assert!(rejected.is_rejected());
    assert!(!rejected.has_whole_confirmation());
}

#[test]
fn placement_priority_keeps_the_tested_product_order() {
    let order = [
        Placement::Pinned,
        Placement::QuickPriority,
        Placement::CustomPriority,
        Placement::Competitive,
        Placement::ActionSlot,
    ];
    let priorities: Vec<u8> = order.iter().map(|slot| slot.priority()).collect();
    assert_eq!(priorities, [0, 1, 2, 3, 4]);
    assert!(Placement::Pinned.is_protected());
    assert!(Placement::QuickPriority.is_protected());
    assert!(Placement::CustomPriority.is_protected());
    assert!(!Placement::Competitive.is_protected());
    assert!(!Placement::ActionSlot.is_protected());
}

#[test]
fn disabled_learning_only_affects_learning() {
    let mut emoji = candidate("😀", Source::Emoji);
    emoji.learning = Learning {
        policy: LearnPolicy::None,
        ..Learning::default()
    };
    assert!(emoji.suppresses_learning());
    // `no_learn` 不是保护位,也不是模型资格。
    assert_eq!(emoji.placement, Placement::Competitive);
    assert!(emoji.eligibility.neural_score);
    assert!(emoji.eligibility.can_lead);

    let english = Learning {
        policy: LearnPolicy::EnglishExplicit,
        ..Learning::default()
    };
    assert!(!english.suppresses_learning());
}

#[test]
fn language_detection_separates_chinese_english_mixed_and_neutral() {
    assert_eq!(Language::of_text("怎么办"), Language::Chinese);
    assert_eq!(Language::of_text("GitHub"), Language::English);
    assert_eq!(Language::of_text("用GitHub"), Language::Mixed);
    assert_eq!(Language::of_text("2025-12"), Language::Neutral);
}
