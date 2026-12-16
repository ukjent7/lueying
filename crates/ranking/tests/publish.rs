//! 唯一发布器的行为门禁:整句硬预算、近似家族、英文首屏约束与固定区域。
//!
//! 这些测试只使用 `lueying-ranking` 的候选模型,不依赖输入法状态机与词典。
//! 发布器是纯函数,相同输入必须得到相同输出(蓝图 13.2)。

use lueying_ranking::{
    Candidate, CandidateId, CandidatePool, Coverage, DictionaryEvidence, InputCoverage,
    IntentEvidence, Language, LexicalEvidence, LexicalForm, PersonalEvidence, Placement,
    PoolRevision, PublishPolicy, PublishRequest, RankedCandidate, Reading, ReadingKind, Source,
    Split, publish, resolve_intent,
};

fn base(text: &str, source: Source) -> Candidate {
    let mut candidate = Candidate::new(text, source);
    candidate.language = Language::Chinese;
    candidate.coverage = InputCoverage::whole(text.len(), text.len(), text.chars().count());
    candidate.reading = Reading {
        kind: ReadingKind::FullPinyin,
        exact: true,
        ..Reading::default()
    };
    candidate.split = Split {
        words: vec![text.to_string()],
        syllables: vec![(0, 1); text.chars().count()],
    };
    candidate.dictionary = DictionaryEvidence {
        trusted_reading: true,
        freq: 1_000,
        ..DictionaryEvidence::default()
    };
    candidate
}

fn composed(text: &str) -> Candidate {
    let mut candidate = base(text, Source::Composition);
    candidate.lexical = LexicalEvidence {
        has_composition: true,
        primary_form: LexicalForm::Composed {
            word_count: 2,
            single_char_count: 0,
        },
        ..LexicalEvidence::default()
    };
    let chars: Vec<char> = text.chars().collect();
    let mid = chars.len() / 2;
    candidate.split = Split {
        words: vec![chars[..mid].iter().collect(), chars[mid..].iter().collect()],
        syllables: vec![(0, 1); text.chars().count()],
    };
    candidate.learning.key = Some("same'key".to_string());
    candidate
}

fn family(text: &str) -> Candidate {
    let mut candidate = composed(text);
    candidate.learning.key = Some("ta'jia'dian'hua'shi'duo'shao'a".to_string());
    candidate
}

fn whole(text: &str) -> Candidate {
    base(text, Source::Dictionary)
}

fn prefix(text: &str, units: usize) -> Candidate {
    let mut candidate = base(text, Source::Dictionary);
    candidate.coverage = InputCoverage {
        kind: Coverage::Prefix,
        raw_end: units,
        query_end: units,
        consumed_units: units,
        remaining_raw: 1,
    };
    candidate
}

fn single(text: &str) -> Candidate {
    let mut candidate = base(text, Source::Dictionary);
    candidate.coverage = InputCoverage {
        kind: Coverage::Prefix,
        raw_end: 1,
        query_end: 1,
        consumed_units: 1,
        remaining_raw: 1,
    };
    candidate
}

fn english(text: &str, static_prefix: bool) -> Candidate {
    let mut candidate = base(text, Source::EnglishDictionary);
    candidate.language = Language::English;
    candidate.text = text.to_string();
    candidate.coverage = InputCoverage::whole(text.len(), text.len(), 1);
    candidate.reading.kind = if static_prefix {
        ReadingKind::EnglishPrefix
    } else {
        ReadingKind::EnglishExact
    };
    candidate
}

fn page(pool: &CandidatePool, page_size: usize, policy: &PublishPolicy) -> Vec<CandidateId> {
    let ranked: Vec<RankedCandidate> = pool
        .iter()
        .map(|candidate| RankedCandidate {
            id: candidate.id,
            score: candidate.legacy_score,
        })
        .collect();
    publish(PublishRequest {
        pool,
        ranked: &ranked,
        page_size,
        policy,
    })
    .ids
}

fn pool_of(candidates: Vec<Candidate>) -> CandidatePool {
    CandidatePool::with_candidates(PoolRevision(0), candidates)
}

#[test]
fn composition_budget_cannot_be_expanded_by_personal_or_learning() {
    let mut candidates: Vec<Candidate> = (0..12)
        .map(|index| {
            let ch = char::from_u32('一' as u32 + index).expect("char");
            let mut candidate = composed(&format!("今天{ch}天气好"));
            candidate.learning.key = Some(format!("jin'tian{index}'tian'qi'hao"));
            candidate
        })
        .collect();
    for candidate in candidates.iter_mut() {
        candidate.personal = PersonalEvidence {
            component_gain: 50.0,
            ..PersonalEvidence::default()
        };
        candidate.learning.learned = true;
    }
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default();
    let publication = publish(PublishRequest {
        pool: &pool,
        ranked: &(0..pool.len())
            .map(|index| RankedCandidate {
                id: CandidateId(u32::try_from(index).unwrap()),
                score: 0.0,
            })
            .collect::<Vec<_>>(),
        page_size: 5,
        policy: &policy,
    });
    assert_eq!(publication.ids.len(), policy.max_compositions);
    assert_eq!(publication.hidden.len(), 12 - policy.max_compositions);
    assert!(
        publication
            .hidden_reasons
            .iter()
            .all(|reason| *reason == lueying_ranking::LossReason::CompositionBudget)
    );
}

#[test]
fn family_budget_is_anchored_and_not_a_transitive_closure() {
    // 四条都只与锚点差一个字:前两条入围,其余两条隐藏。
    let candidates = [
        family("他家电话是多少啊"),
        family("她家电话是多少啊"),
        family("塔家电话是多少啊"),
        family("牠家电话是多少啊"),
    ]
    .to_vec();
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default();
    let publication = publish(PublishRequest {
        pool: &pool,
        ranked: &(0..pool.len())
            .map(|index| RankedCandidate {
                id: CandidateId(u32::try_from(index).unwrap()),
                score: 0.0,
            })
            .collect::<Vec<_>>(),
        page_size: 5,
        policy: &policy,
    });
    assert_eq!(publication.ids.len(), policy.max_family);
    assert!(publication.hidden_reasons.iter().all(|reason| {
        matches!(
            reason,
            lueying_ranking::LossReason::FamilyBudget
                | lueying_ranking::LossReason::CompositionBudget
        )
    }));
}

#[test]
fn three_character_words_are_not_globally_family_limited() {
    let candidates = ["怎么办", "怎么版", "怎么班", "怎么伴"]
        .iter()
        .map(|text| {
            let mut candidate = composed(text);
            candidate.learning.key = Some("zen'me'ban".to_string());
            candidate
        })
        .collect();
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default();
    let ids = page(&pool, 5, &policy);
    assert_eq!(ids.len(), 4);
}

#[test]
fn fixed_regions_are_separate_from_competitive_candidates() {
    let mut pinned = whole("置顶");
    pinned.placement = Placement::Pinned;
    let mut quick = whole("12:30");
    quick.placement = Placement::QuickPriority;
    quick.eligibility.can_lead = true;
    let mut phrase = whole("固定短语");
    phrase.placement = Placement::CustomPriority;
    let mut action = whole("打开设置");
    action.placement = Placement::ActionSlot;
    let candidates = vec![whole("普通"), pinned, quick, phrase, action];
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default();
    let publication = publish(PublishRequest {
        pool: &pool,
        ranked: &(0..pool.len())
            .map(|index| RankedCandidate {
                id: CandidateId(u32::try_from(index).unwrap()),
                score: 0.0,
            })
            .collect::<Vec<_>>(),
        page_size: 5,
        policy: &policy,
    });
    let texts: Vec<&str> = publication
        .ids
        .iter()
        .map(|id| pool.get(*id).expect("candidate").text.as_str())
        .collect();
    // 动作入口沿用现有已测试的槽位:紧跟首位,不抢空格上屏的文字。
    assert_eq!(texts, ["置顶", "打开设置", "12:30", "固定短语", "普通"]);
    assert_eq!(
        publication.placements[0],
        lueying_ranking::PlacementReason::Pinned
    );
}

#[test]
fn chinese_intent_keeps_static_english_off_the_first_page() {
    let mut candidates = vec![whole("把"), whole("吧")];
    for (index, word) in ["八", "爸", "拔", "巴"].iter().enumerate() {
        let mut candidate = whole(word);
        candidate.legacy_score = -(index as f64);
        candidates.push(candidate);
    }
    for (index, word) in ["bad", "back", "bar", "baby", "bacon"].iter().enumerate() {
        let mut candidate = english(word, true);
        candidate.legacy_score = 10.0 - index as f64;
        candidates.push(candidate);
    }
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default().with_intent(lueying_ranking::InputIntent::Chinese);
    let ids = page(&pool, 5, &policy);
    let first_page: Vec<&str> = ids
        .iter()
        .take(5)
        .map(|id| pool.get(*id).expect("candidate").text.as_str())
        .collect();
    assert!(
        first_page.iter().all(|text| !text.is_ascii()),
        "{first_page:?}"
    );
    assert!(ids.len() > 5, "static prefixes stay reachable by paging");
}

#[test]
fn mixed_intent_allows_one_static_english_prefix_on_the_first_page() {
    let mut candidates: Vec<Candidate> = ["吧", "八", "爸", "拔", "巴", "疤"]
        .iter()
        .map(|text| whole(text))
        .collect();
    for word in ["bad", "back", "bar"] {
        candidates.push(english(word, true));
    }
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default().with_intent(lueying_ranking::InputIntent::Mixed);
    let ids = page(&pool, 5, &policy);
    let english_on_page = ids
        .iter()
        .take(5)
        .filter(|id| {
            pool.get(**id)
                .is_some_and(|candidate| candidate.language == Language::English)
        })
        .count();
    assert_eq!(english_on_page, 1);
}

#[test]
fn english_intent_allows_three_static_prefixes_on_the_first_page() {
    let candidates = ["bad", "back", "bar", "baby", "bacon"]
        .iter()
        .map(|word| english(word, true))
        .collect();
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default().with_intent(lueying_ranking::InputIntent::English);
    let ids = page(&pool, 5, &policy);
    // 首页最多 3 条;装不满一页时第 4 条无法挪到下一页,只能收起。
    assert_eq!(ids.len(), 3);
    assert_eq!(pool.len(), 5);
}

#[test]
fn intents_resolve_from_deterministic_evidence() {
    let mut evidence = IntentEvidence {
        complete_pinyin: true,
        trusted_chinese_whole: true,
        english_prefix: true,
        ..IntentEvidence::default()
    };
    assert_eq!(
        resolve_intent(&evidence),
        lueying_ranking::InputIntent::Chinese
    );
    evidence.latin_clause = true;
    assert_eq!(
        resolve_intent(&evidence),
        lueying_ranking::InputIntent::English
    );
    evidence.latin_clause = false;
    evidence.trusted_chinese_whole = false;
    evidence.chinese_hit = true;
    assert_eq!(
        resolve_intent(&evidence),
        lueying_ranking::InputIntent::Chinese
    );
    evidence.complete_pinyin = false;
    evidence.chinese_hit = false;
    assert_eq!(
        resolve_intent(&evidence),
        lueying_ranking::InputIntent::Unknown
    );
}

#[test]
fn recent_pick_gets_a_home_slot_without_taking_the_head() {
    let mut candidates: Vec<Candidate> = (0..10)
        .map(|index| whole(&format!("候选{index}")))
        .collect();
    candidates[9].personal = PersonalEvidence {
        recent_pick: true,
        ..PersonalEvidence::default()
    };
    candidates[9].source = Source::RecentPick;
    let pool = pool_of(candidates);
    let ids = page(&pool, 5, &PublishPolicy::default());
    let position = ids
        .iter()
        .position(|id| {
            pool.get(*id)
                .is_some_and(|candidate| candidate.source == Source::RecentPick)
        })
        .expect("recent pick");
    assert!(position >= 1, "head must stay with the ordinary leader");
    assert!(
        position < 5,
        "recent pick should be visible on the first page"
    );
}

#[test]
fn publication_is_stable_and_idempotent() {
    let candidates = vec![
        composed("我们今天天气很好"),
        composed("我们家天气很好"),
        whole("我们"),
        prefix("今天", 2),
        single("我"),
    ];
    let pool = pool_of(candidates);
    let policy = PublishPolicy::default();
    let first = page(&pool, 5, &policy);
    let second = page(&pool, 5, &policy);
    assert_eq!(first, second);
    // 把发布结果再次交给发布器,顺序与集合不变(模型重排后的再次发布).
    let published: Vec<Candidate> = first
        .iter()
        .map(|id| pool.get(*id).expect("candidate").clone())
        .collect();
    let expected: Vec<String> = published
        .iter()
        .map(|candidate| candidate.text.clone())
        .collect();
    let again_pool = pool_of(published);
    let again = page(&again_pool, 5, &policy);
    let got: Vec<String> = again
        .iter()
        .map(|id| again_pool.get(*id).expect("candidate").text.clone())
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn publication_list_is_capped_at_the_normal_budget() {
    let candidates: Vec<Candidate> = (0..200).map(|index| whole(&format!("词{index}"))).collect();
    let pool = pool_of(candidates);
    let ids = page(&pool, 5, &PublishPolicy::default());
    assert_eq!(ids.len(), PublishPolicy::default().max_published);
}

#[test]
fn prefix_ladder_caps_each_group_but_keeps_the_rest_selectable() {
    let mut candidates = vec![composed("我们今天天气很好")];
    for index in 0..8 {
        candidates.push(prefix(&format!("前缀{index}"), 3 + index % 3));
    }
    for index in 0..20 {
        let ch = char::from_u32('一' as u32 + index).expect("char");
        candidates.push(single(&ch.to_string()));
    }
    let pool = pool_of(candidates);
    let ids = page(&pool, 5, &PublishPolicy::default());
    assert_eq!(
        ids.len(),
        pool.len(),
        "group caps must not delete candidates"
    );
}

#[test]
fn decoration_follows_its_base_and_passes_segmented_entries() {
    let mut base = whole("你好");
    base.id = CandidateId::UNASSIGNED;
    let mut emoji = base.clone();
    emoji.text = "👋".to_string();
    emoji.source = Source::Emoji;
    emoji.learning.policy = lueying_ranking::LearnPolicy::None;
    emoji.split.words.clear();
    emoji.coverage.kind = Coverage::Prefix;
    let candidates = vec![base, single("你"), emoji];
    let pool = pool_of(candidates);
    let ids = page(&pool, 5, &PublishPolicy::default());
    let texts: Vec<&str> = ids
        .iter()
        .map(|id| pool.get(*id).expect("candidate").text.as_str())
        .collect();
    let prefix = texts.iter().position(|text| *text == "你").expect("prefix");
    let emoji = texts.iter().position(|text| *text == "👋").expect("emoji");
    assert!(emoji > prefix, "{texts:?}");
}
