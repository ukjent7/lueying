use super::*;
use std::sync::Arc;
fn stamp(raw: &str) -> InputStamp {
    InputStamp {
        raw: raw.into(),
        cursor: raw.len(),
        grant: Grant {
            select: true,
            context: true,
            learn: true,
            personal: true,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn action(raw: &str, cut: usize, text: &str, score: i64) -> Action {
    Action {
        effect: Effect::Write {
            cut: RawPos::new(raw, cut).unwrap(),
            out: text.into(),
        },
        display: text.into(),
        canonical: Some(text.into()),
        score,
        flags: Flags {
            exact: true,
            continuable: true,
            automatic: true,
            pin: None,
            lexical_dictionary: false,
        },
        quality: Quality {
            estimate: None,
            route: Route::Short,
            reason: Reason::Missing,
        },
        learn: vec![LearnPolicy::Chinese],
        evidence: vec![Evidence {
            raw: RawRange::new(raw, 0, cut).unwrap(),
            align: AlignId(0),
            typed: KeySeqId(0),
            reading: None,
            scope: Scope(0),
            source: SourceId(0),
            tier: Tier::Regular,
            ambiguous: false,
            may_auto_commit: true,
        }],
    }
}

#[test]
fn cut_hints_follow_the_selected_effect() {
    for (raw, word, cuts) in [
        ("nimenzhexie", "你们", [5, 3]),
        ("zheme", "这么", [5, 4]),
        ("haha", "哈哈", [4, 3]),
        ("he", "和", [2, 1]),
    ] {
        let mut s = Session::new(stamp(raw)).unwrap();
        let page = project(
            stamp(raw),
            [
                action(raw, cuts[0], word, 30),
                action(raw, cuts[1], word, 20),
                action(raw, cuts[1], word, 10),
                action(raw, 1, "甲", 1),
            ],
            &[],
        );
        s.install(page).unwrap();
        let rows: Vec<_> = s.visible_with_cut_hints().collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].1, None);
        for (slot, cut) in cuts.into_iter().enumerate() {
            let (a, hint) = rows[slot];
            assert_eq!(&*a.display, word);
            assert_eq!(hint, Some(&raw[cut..]));
            let mut ev = event(Intent::Select(s.ticket(slot).unwrap()));
            ev.request = s.next_request().unwrap();
            let Effects::Write(batch) = reduce(&s, ev, s.stamp().grant).unwrap().effects else {
                panic!("expected write");
            };
            assert_eq!(&*batch.outputs()[0], word);
        }
    }
}

#[test]
fn direct_dictionary_long_candidate_survives_without_calibration() {
    let mut a = action("jisuanji", 8, "计算机", 10);
    a.evidence[0].source = SourceId(2);
    a.flags.lexical_dictionary = true;
    let mut s = stamp("jisuanji");
    s.grant.context = true;
    let page = action::project(s, [a], &[]);
    assert_eq!(page.first_window().len(), 1);
    assert_eq!(&*page.first_window()[0].display, "计算机");
    assert_eq!(page.first_window()[0].quality.route, Route::Pass);
}

#[test]
fn lexical_explanation_wins_duplicate_effects() {
    let raw = "jisuanji";
    let mut composed = action(raw, raw.len(), "计算机", 10);
    composed.evidence[0].source = SourceId(1);
    let mut lexical = action(raw, raw.len(), "计算机", 10);
    lexical.evidence[0].source = SourceId(2);
    lexical.flags.lexical_dictionary = true;
    let page = action::project(stamp(raw), [composed, lexical], &[]);
    assert_eq!(page.first_window()[0].quality.route, Route::Pass);
    assert!(page.first_window()[0].flags.lexical_dictionary);
}

#[test]
fn dictionary_long_abbreviation_survives_without_calibration() {
    let mut a = action("jsj", 3, "计算机", 10);
    a.flags.exact = false;
    a.evidence[0].source = SourceId(2);
    a.flags.lexical_dictionary = true;
    let page = action::project(stamp("jsj"), [a], &[]);
    assert_eq!(&*page.first_window()[0].display, "计算机");
}

#[test]
fn composed_long_candidate_still_requires_calibration() {
    let a = action("abc", 3, "甲乙丙", 10);
    let page = action::project(stamp("abc"), [a], &[]);
    assert!(page.items().is_empty());
}

fn composed_action(raw: &str, score: i64) -> Action {
    let mut a = action(raw, raw.len(), "甲乙丙", score);
    a.evidence = vec![
        Evidence { raw: RawRange::new(raw, 0, 1).unwrap(), ..a.evidence[0].clone() },
        Evidence { raw: RawRange::new(raw, 1, raw.len()).unwrap(), ..a.evidence[0].clone() },
    ];
    a.learn = vec![LearnPolicy::Chinese; 2];
    a.evidence[0].source = SourceId(2);
    a.evidence[1].source = SourceId(2);
    a
}

#[test]
fn later_dictionary_word_cannot_inherit_space_from_a_duplicate() {
    let raw = "abc";
    let mut word = action(raw, 3, "甲乙丙", 20);
    word.flags.exact = false;
    word.flags.lexical_dictionary = true;
    word.evidence[0].source = SourceId(2);
    word.quality.reason = Reason::DictionaryLater;
    assert!(action::project(stamp(raw), [word.clone()], &[]).items().is_empty());

    let short = action(raw, 2, "甲乙", 30);
    let duplicate = composed_action(raw, 40);
    let page = action::project(stamp(raw), [duplicate, word, short], &[]);
    let slots = page.first_window();
    assert_eq!(slots.len(), 2);
    assert_eq!(&*slots[0].display, "甲乙");
    assert_eq!(slots[1].quality.route, Route::PassLater);
    assert!(slots[1].trusted_lexical_long());
    assert!(!slots[1].flags.automatic);
}

#[test]
fn an_alias_is_not_a_space_fallback_for_a_deferred_word() {
    let raw = "abc";
    let mut word = action(raw, 3, "甲乙丙", 20);
    word.flags.exact = false;
    word.flags.lexical_dictionary = true;
    word.evidence[0].source = SourceId(2);
    word.quality.reason = Reason::DictionaryLater;
    let mut alias = action(raw, 2, "甲乙", 10);
    alias.evidence[0].tier = Tier::AuditedAlias;
    let page = action::project(stamp(raw), [word, alias], &[]);
    assert_eq!(page.items().len(), 1);
    assert!(page.first_window()[0].alias());
}

#[test]
fn reserve_word_keeps_short_order_even_with_a_higher_scoring_duplicate() {
    let raw = "abc";
    let mut word = action(raw, 3, "甲乙丙", 20);
    word.flags.exact = false;
    word.flags.lexical_dictionary = true;
    word.evidence[0].source = SourceId(2);
    word.quality.reason = Reason::DictionaryReserve;
    for count in 0..=4 {
        let shorts = ["甲乙", "丙丁", "戊己", "甲"];
        let input = [composed_action(raw, 50), word.clone()].into_iter().chain(
            shorts[..count].iter().enumerate().map(|(i, text)| {
                action(raw, text.chars().count(), text, 10 - i as i64)
            }),
        );
        let page = action::project(stamp(raw), input, &[]);
        let mut expected = shorts[..count].to_vec();
        if count > 0 {
            expected.insert(1, "甲乙丙");
        }
        let shown: Vec<_> = page.first_window().iter().map(|a| &*a.display).collect();
        assert_eq!(shown, expected);
    }
}

#[test]
fn dictionary_competes_before_short_slots_are_allocated() {
    let raw = "abc";
    let mut word = action(raw, 3, "甲乙丙", 5000);
    word.flags.exact = false;
    word.flags.lexical_dictionary = true;
    word.evidence[0].source = SourceId(2);
    let shorts = ["甲乙", "丙丁", "戊己", "庚辛", "甲"];
    for (reason, costs, position) in [
        (Reason::DictionaryReserve, [0, 100, 200, 300, 400], Some(1)),
        (Reason::DictionaryReserve, [0, 400, 800, 1500, 3000], Some(3)),
        (Reason::DictionaryReserve, [0, 400, 1200, 1500, 3000], Some(2)),
        (Reason::DictionaryLater, [0, 400, 800, 1500, 3000], Some(1)),
        (Reason::DictionaryReserve, [0, 100, 200, 300, 1000], None),
    ] {
        word.quality.reason = reason;
        let input = std::iter::once(word.clone()).chain(
            shorts.iter().zip(costs).map(|(text, cost)| {
                action(raw, text.chars().count(), text, -cost)
            }),
        );
        let input = input.chain([action(raw, 2, "壬癸", -costs[4] - 100)]);
        let page = action::project(stamp(raw), input, &[]);
        let mut expected = shorts.to_vec();
        if let Some(i) = position {
            expected.remove(3);
            expected.insert(i, "甲乙丙");
        }
        let shown: Vec<_> = page.first_window().iter().map(|a| &*a.display).collect();
        assert_eq!(shown, expected);
        assert_eq!(page.items().len(), 7);
    }
}

#[test]
fn several_deferred_dictionary_words_cannot_fill_the_first_window() {
    let raw = "abc";
    let mut words = Vec::new();
    for (i, text) in ["甲乙丙", "丁戊己", "庚辛壬"].into_iter().enumerate() {
        let mut word = action(raw, 3, text, 100 - i as i64);
        word.flags.exact = false;
        word.flags.lexical_dictionary = true;
        word.evidence[0].source = SourceId(2);
        word.quality.reason = if i == 1 {
            Reason::DictionaryReserve
        } else {
            Reason::DictionaryLater
        };
        words.push(word);
    }
    let input = words
        .into_iter()
        .chain([action(raw, 2, "甲乙", 10), action(raw, 1, "甲", 9)]);
    let page = action::project(stamp(raw), input, &[]);
    assert!(!matches!(
        page.first_window()[0].quality.reason,
        Reason::DictionaryLater | Reason::DictionaryReserve
    ));
    assert!(page
        .first_window()
        .iter()
        .filter(|a| {
            matches!(
                a.quality.reason,
                Reason::DictionaryLater | Reason::DictionaryReserve
            )
        })
        .count()
        <= 1);
    assert_eq!(
        page.first_window()
            .iter()
            .find(|a| {
                matches!(
                    a.quality.reason,
                    Reason::DictionaryLater | Reason::DictionaryReserve
                )
            })
            .map(|a| a.display.as_ref()),
        Some("甲乙丙")
    );
    let deferred: Vec<_> = page
        .items()
        .iter()
        .filter(|a| {
            matches!(
                a.quality.reason,
                Reason::DictionaryLater | Reason::DictionaryReserve
            )
        })
        .map(|a| a.display.as_ref())
        .collect();
    assert_eq!(deferred, ["甲乙丙", "丁戊己", "庚辛壬"]);
    assert!(page.items().iter().any(|a| a.display.as_ref() == "丁戊己"));
    assert!(page.items().iter().any(|a| a.display.as_ref() == "庚辛壬"));
}

fn lexical(raw: &str, cut: usize, text: &str, score: i64) -> Action {
    let mut a = action(raw, cut, text, score);
    a.flags.lexical_dictionary = true;
    a.evidence[0].source = SourceId(2);
    a
}

#[test]
fn admission_partial_word_never_displaces_a_complete_first_phrase() {
    for (raw, partial, full, short) in [
        ("putongfapiao", "普通法", "普通发票", "普通"),
        ("nideyidalipao", "你的益达", "你的意大利炮", "你的"),
    ] {
        let mut phrase = composed_action(raw, 5000);
        phrase.display = full.into();
        phrase.canonical = Some(full.into());
        phrase.effect = Effect::Write {
            cut: RawPos::new(raw, raw.len()).unwrap(),
            out: full.into(),
        };
        phrase.quality.reason = Reason::HeuristicFirst;
        let cut = raw
            .find(if partial == "普通法" { "fa" } else { "yi" })
            .unwrap();
        phrase.evidence[0].raw = RawRange::new(raw, 0, cut).unwrap();
        phrase.evidence[1].raw = RawRange::new(raw, cut, raw.len()).unwrap();
        for score in [4900, 5100] {
            let prefix = lexical(raw, 8, partial, score);
            let page = project(
                stamp(raw),
                [prefix, phrase.clone(), action(raw, cut, short, 100)],
                &[],
            );
            assert_eq!(&*page.first_window()[0].display, full);
            assert_eq!(page.rest(0), Some(""));
            let later = page
                .items()
                .iter()
                .find(|a| &*a.display == partial)
                .unwrap();
            assert_eq!(later.quality.route, Route::PassLater);
            assert_eq!(later.rest(raw), Some(&raw[8..]));
        }
        for (exact, continuable) in [(false, true), (true, false)] {
            let mut prefix = lexical(raw, 8, partial, 6000);
            prefix.flags.exact = exact;
            prefix.flags.continuable = continuable;
            let page = project(stamp(raw), [prefix, action(raw, cut, short, 100)], &[]);
            assert_eq!(page.items().len(), 1);
            assert_eq!(&*page.items()[0].display, short);
        }
    }
}

#[test]
fn admission_exact_word_keeps_its_own_rank_over_an_admitted_segmentation() {
    let raw = "abc";
    for reason in [Reason::Heuristic, Reason::HeuristicFirst] {
        let mut phrase = composed_action(raw, 30);
        phrase.quality.reason = reason;
        for (score, index) in [(25, 0), (15, 1)] {
            let word = lexical(raw, 3, "甲乙丙", score);
            let short = action(raw, 2, "甲乙", 20);
            let mut reference = None;
            for pair in [[word.clone(), phrase.clone()], [phrase.clone(), word]] {
                let page = project(stamp(raw), pair.into_iter().chain([short.clone()]), &[]);
                assert_eq!(page.items().len(), 2);
                let chosen = &page.first_window()[index];
                assert_eq!(&*chosen.display, "甲乙丙");
                assert_eq!(chosen.quality.reason, Reason::Dictionary);
                assert_eq!(chosen.score, score);
                assert!(chosen.trusted_lexical_long());
                // Neither path proves a shared syllable alignment.
                assert!(chosen.evidence[0].ambiguous);
                assert_eq!(chosen.learn, [LearnPolicy::None]);
                assert_eq!(&page, reference.get_or_insert_with(|| page.clone()));
            }
        }
    }
}

#[test]
fn admission_ood_lexical_duplicate_cannot_delete_or_promote_a_phrase() {
    let raw = "abc";
    for (word_score, phrase_score, expected) in
        [(30, 10, "甲乙"), (10, 30, "甲乙丙"), (30, 30, "甲乙丙")]
    {
        let mut word = lexical(raw, 3, "甲乙丙", word_score);
        word.quality.reason = Reason::OutOfDomain;
        let mut phrase = composed_action(raw, phrase_score);
        phrase.quality.reason = Reason::HeuristicFirst;
        let short = action(raw, 2, "甲乙", 20);
        for pair in [[word.clone(), phrase.clone()], [phrase, word]] {
            let page = project(stamp(raw), pair.into_iter().chain([short.clone()]), &[]);
            assert_eq!(page.items().len(), 2);
            assert_eq!(&*page.items()[0].display, expected);
            let a = page
                .items()
                .iter()
                .find(|a| &*a.display == "甲乙丙")
                .unwrap();
            assert_eq!(a.score, phrase_score);
            assert_eq!(a.quality.reason, Reason::HeuristicFirst);
            assert!(!a.flags.lexical_dictionary);
        }
    }
}

const LIMITS: [Threshold; 1] = [Threshold {
    bucket: BucketId(320),
    calibration: [7; 32],
    min_good: 9600,
    max_junk: 80,
}];

#[test]
fn admission_bad_calibration_vetoes_lexical_and_heuristic_proofs() {
    let raw = "abc";
    for reason in [
        Reason::Dictionary,
        Reason::DictionaryLater,
        Reason::DictionaryReserve,
        Reason::HeuristicFirst,
        Reason::Heuristic,
    ] {
        let mut a = if matches!(reason, Reason::HeuristicFirst | Reason::Heuristic) {
            composed_action(raw, 100)
        } else {
            lexical(raw, 3, "甲乙丙", 100)
        };
        a.quality.reason = reason;
        for (good, junk, bucket, digest, pass) in [
            (9600, 80, 320, 7, true),
            (9599, 80, 320, 7, false),
            (9600, 81, 320, 7, false),
            (9900, 0, 321, 7, false),
            (9900, 0, 320, 8, false),
        ] {
            a.quality.estimate = Estimate::new(good, junk, BucketId(bucket), [digest; 32]);
            let page = project(stamp(raw), [a.clone(), action(raw, 1, "甲", 0)], &LIMITS);
            assert_eq!(page.items().len(), 1 + usize::from(pass), "{reason:?}");
        }
    }
}

#[test]
fn admission_calibrated_compositions_share_one_unreserved_short_slot() {
    let raw = "abc";
    let mut a = composed_action(raw, 500);
    a.quality.estimate = Estimate::new(9600, 80, BucketId(320), [7; 32]);
    let mut b = a.clone();
    b.display = "甲乙丁".into();
    b.canonical = Some(b.display.clone());
    b.effect = Effect::Write {
        cut: a.cut().unwrap(),
        out: b.display.clone(),
    };
    b.score -= 1;
    let mut pin = action(raw, 3, "置顶", 0);
    pin.evidence[0].tier = Tier::Manual;
    pin.flags.pin = Some(0);
    let mut alias = action(raw, 1, "别", 10);
    alias.evidence[0].tier = Tier::AuditedAlias;
    let base = [
        a,
        b,
        pin,
        alias,
        action(raw, 2, "甲乙", 50),
        action(raw, 1, "甲", 40),
    ];
    for last in [action(raw, 1, "乙", 30), lexical(raw, 3, "戊己庚", 30)] {
        let word = last.flags.lexical_dictionary;
        let page = project(stamp(raw), base.clone().into_iter().chain([last]), &LIMITS);
        let shown: Vec<_> = page.first_window().iter().map(|a| &*a.display).collect();
        assert_eq!(
            shown,
            if word {
                ["置顶", "甲乙", "甲", "戊己庚", "别"]
            } else {
                ["置顶", "甲乙丙", "甲乙", "甲", "别"]
            }
        );
        assert_eq!(
            page.items()
                .iter()
                .filter(|a| a.quality.reason == Reason::Calibrated)
                .count(),
            usize::from(!word)
        );
    }
}

#[test]
fn admission_ties_keep_one_verdict_and_disable_conflicting_learning_in_all_orders() {
    let raw = "abc";
    let mut lead = composed_action(raw, 5000);
    lead.quality.reason = Reason::HeuristicFirst;
    lead.quality.estimate = Estimate::new(9900, 10, BucketId(320), [7; 32]);
    let mut later = lead.clone();
    later.quality.reason = Reason::Heuristic;
    later.quality.estimate = Estimate::new(9600, 80, BucketId(320), [7; 32]);
    later.evidence[1].align = AlignId(1);
    let mut rejected = lead.clone();
    rejected.quality.estimate = Estimate::new(9599, 80, BucketId(320), [7; 32]);
    let mut word = lexical(raw, 3, "甲乙丙", 6000);
    word.quality.reason = Reason::OutOfDomain;
    for third in [word, rejected] {
        let paths = [lead.clone(), later.clone(), third];
        let mut reference = None;
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let page = project(
                stamp(raw),
                order
                    .map(|i| paths[i].clone())
                    .into_iter()
                    .chain([action(raw, 1, "甲", 1)]),
                &LIMITS,
            );
            assert_eq!(page.items().len(), 2);
            let a = &page.items()[1];
            assert_eq!(a.quality.route, Route::PassLater);
            assert_eq!(a.quality.estimate, later.quality.estimate);
            assert!(a.evidence.iter().all(|e| e.ambiguous));
            assert_eq!(a.learn, [LearnPolicy::None; 2]);
            assert!(!a.flags.automatic);
            assert_eq!(&page, reference.get_or_insert_with(|| page.clone()));
        }
    }
}

#[test]
fn admission_sparse_page_needs_a_space_eligible_action() {
    let raw = "abcd";
    let partial = lexical(raw, 3, "甲乙丁", 6000);
    let mut phrase = composed_action(raw, 5000);
    phrase.quality.estimate = Estimate::new(9900, 10, BucketId(320), [7; 32]);
    for reason in [
        Reason::Calibrated,
        Reason::Heuristic,
        Reason::HeuristicFirst,
    ] {
        phrase.quality.reason = reason;
        let page = project(stamp(raw), [partial.clone(), phrase.clone()], &LIMITS);
        if reason == Reason::HeuristicFirst {
            assert_eq!(page.first_window().len(), 2);
            assert_eq!(&*page.items()[0].display, "甲乙丙");
            assert_eq!(page.items()[1].quality.route, Route::PassLater);
        } else {
            assert!(page.items().is_empty());
        }
    }
}

#[test]
fn admission_missing_margin_is_independent_of_explicit_rejection() {
    let assets = stage3::assets();
    let mut q = stage3::query("abc", &assets);
    q.context.left = "已有左文";
    let mut calibration = brain_stat::Calibration::default();
    calibration.digest = [7; 32];
    calibration.validated.insert(BucketId(320), [10000, 0, 0]);
    calibration.bounds.insert(BucketId(320), (9600, 80));
    for (reason, estimate, pass) in [
        (Reason::Missing, None, true),
        (Reason::OutOfDomain, None, false),
        (Reason::LowGood, None, false),
        (Reason::HighJunk, None, false),
        (
            Reason::Calibrated,
            Estimate::new(9599, 0, BucketId(320), [7; 32]),
            false,
        ),
    ] {
        let mut actions = [composed_action(q.raw, 5000), action(q.raw, 3, "甲", 0)];
        actions[0].quality.reason = reason;
        actions[0].quality.estimate = estimate;
        brain_stat::restrict_margin(&q, &mut actions, &calibration);
        brain_stat::admit_compositions(&q, &mut actions, None, 0);
        let page = project(q.stamp.clone(), actions, &LIMITS);
        assert_eq!(
            page.first_window()[0].quality.reason,
            if pass {
                Reason::HeuristicFirst
            } else {
                Reason::Short
            }
        );
    }
}

#[test]
fn admission_close_statistical_races_require_independent_support_for_later_slots() {
    use solver::policy::V1Policy;
    // An unconditionally strong three-character continuation: only the
    // competition and the independent surface evidence vary between cases.
    let ha = '哈' as u16;
    let shards = (0..=65536u32)
        .flat_map(|t| {
            match t {
                0 => 0u32,
                t if t <= u32::from(lueying_dict::v1::BOS) => 1,
                t if t <= u32::from(ha) => 2,
                _ => 4,
            }
            .to_le_bytes()
        })
        .collect::<Vec<_>>();
    let mut unigram = [-10240i16; 65536];
    unigram[ha as usize] = -3072;
    let lm = stage3::asset_file(
        b"LYM1",
        1,
        21,
        &[
            (4, &shards),
            // Unigram, BOS → 哈, 哈 → 哈, 哈哈 → 哈 and sentinel.
            (
                12,
                &[0, 0, 0, 0, 0, 1, 0, 0, 2, u32::from(ha), 0, 3, 0, 0, 4]
                    .map(u32::to_le_bytes)
                    .concat(),
            ),
            (2, &[ha; 4].map(u16::to_le_bytes).concat()),
            (1, &[96, 1, 32, 16]),
            (
                2,
                &unigram
                    .into_iter()
                    .flat_map(i16::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
            (2, &[0, 1, 2, 3, 4, 5].map(u16::to_le_bytes).concat()),
            (2, &[]),
        ],
    );
    let lm = lueying_dict::v1::Language::parse(&lm).unwrap();
    let (base, _) = stage3::tiny_assets(100);
    let lex = channel::Lexicon::load(&base).unwrap();
    let empty = channel::Lexicon::small(&[("ha", "哈")]);
    let raw = "hahaha";
    let assets = stage3::assets();
    let q = stage3::query(raw, &assets);
    let mut runner = composed_action(raw, 0);
    runner.display = "哈哈哈".into();
    runner.canonical = Some(runner.display.clone());
    runner.effect = Effect::Write {
        cut: q.cursor,
        out: runner.display.clone(),
    };
    runner.evidence[0].raw = RawRange::new(raw, 0, 2).unwrap();
    runner.evidence[1].raw = RawRange::new(raw, 2, 6).unwrap();
    let min_lead = V1Policy::COMPOSED_MARGIN / 2;
    let strong = V1Policy::COMPOSED_FIRST_MARGIN;
    // The standalone prior strongly favors 哈. A third rival sharing
    // that gain or an actual left context must prevent a rescue.
    for (lead, third, left, pass) in [
        (min_lead, "甲", "", true),
        (min_lead - 1, "甲", "", false),
        (min_lead, "哈", "", false),
        (min_lead, "甲", "笑", false),
    ] {
        let mut q = q.clone();
        q.context.left = left;
        let mut actions = [
            runner.clone(),
            action(raw, 6, "蛤", -lead),
            action(raw, 6, third, -lead - 1),
        ];
        brain_stat::admit_compositions(&q, &mut actions, Some((&lm, &empty)), 0);
        let page = project(stamp(raw), actions, &[]);
        let alt = page.items().iter().find(|a| &*a.display == "哈哈哈");
        assert_eq!(
            alt.map(|a| (a.quality.route, a.quality.reason)),
            pass.then_some((Route::PassLater, Reason::Heuristic))
        );
    }
    for (index, deficit, lead, pass) in [
        (&lex, min_lead - 1, strong, true),
        (&lex, min_lead, strong, false),
        (&empty, 1, strong, false),
        (&lex, 1, V1Policy::COMPOSED_MARGIN - 1, false),
        (&lex, 0, strong, false),
    ] {
        let mut actions = [
            lexical(raw, 6, "哈哈蛤", deficit),
            runner.clone(),
            action(raw, 6, "蛤", -lead),
        ];
        brain_stat::admit_compositions(&q, &mut actions, Some((&lm, index)), i64::MAX);
        let page = project(stamp(raw), actions, &[]);
        assert_eq!(page.first_window()[0].quality.reason, Reason::Dictionary);
        let alt = page.items().iter().find(|a| &*a.display == "哈哈哈");
        assert_eq!(
            alt.map(|a| (a.quality.route, a.quality.reason)),
            pass.then_some((Route::PassLater, Reason::Heuristic))
        );
    }
}

#[test]
fn admission_runner_needs_its_own_distinct_rival_and_is_later_only() {
    let assets = stage3::assets();
    let raw = "abc";
    let q = stage3::query(raw, &assets);
    let winner = lexical(raw, 3, "甲乙丁", 9000);
    let runner = composed_action(raw, 5000);
    let duplicate = composed_action(raw, 0);
    let mut tied = winner.clone();
    tied.score = runner.score;
    let mut actions = [tied, runner.clone(), action(raw, 3, "甲", 0)];
    brain_stat::admit_compositions(&q, &mut actions, None, 0);
    assert_eq!(actions[1].quality.reason, Reason::Missing);
    for (score, pass) in [(None, false), (Some(905), false), (Some(904), true)] {
        let mut actions = vec![winner.clone(), runner.clone(), duplicate.clone()];
        if let Some(score) = score {
            actions.push(action(raw, 3, "甲", score));
        }
        brain_stat::admit_compositions(&q, &mut actions, None, 0);
        let page = project(stamp(raw), actions, &[]);
        assert_eq!(&*page.first_window()[0].display, "甲乙丁");
        let found = page.items().iter().find(|a| &*a.display == "甲乙丙");
        assert_eq!(
            found.map(|a| a.quality.route),
            pass.then_some(Route::PassLater)
        );
    }
}

#[test]
fn rejected_duplicate_cannot_promote_a_dictionary_word() {
    for raw in ["abcx", "abc"] {
        let composed = composed_action("abc", 30);
        let short = action(raw, 2, "甲乙", 20);
        let mut word = action(raw, 3, "甲乙丙", 10);
        word.evidence[0].source = SourceId(2);
        word.flags.lexical_dictionary = true;
        let page = action::project(stamp(raw), [composed, short, word], &[]);
        assert_eq!(page.items().len(), 2);
        assert_eq!(&*page.first_window()[0].display, "甲乙");
        assert!(page.items().iter().any(Action::trusted_lexical_long));
    }
}

#[test]
fn composed_phrase_is_rejected_without_a_clear_lead() {
    let assets = stage3::assets();
    let q = stage3::query("abc", &assets);
    let mut phrase = composed_action("abc", 1200);
    let short = action("abc", 3, "甲", 0);
    brain_stat::admit_compositions(&q, std::slice::from_mut(&mut phrase), None, 0);
    let page = action::project(q.stamp, [phrase, short], &[]);
    assert_eq!(page.first_window()[0].display.as_ref(), "甲");
    assert!(!page.items().iter().any(|a| a.display.as_ref() == "甲乙丙"));
}

#[test]
fn legacy_dictionary_only_phrase_can_lead_with_a_large_margin() {
    let assets = stage3::assets();
    let q = stage3::query("abc", &assets);
    let phrase = composed_action("abc", 5000);
    let short = action("abc", 3, "甲", 0);
    let mut actions = [phrase, short];
    brain_stat::admit_compositions(&q, &mut actions, None, 0);
    let page = action::project(q.stamp, actions, &[]);
    assert_eq!(page.first_window()[0].display.as_ref(), "甲乙丙");
    assert_eq!(page.first_window()[0].quality.route, Route::Pass);
    assert!(page.items().iter().any(|a| a.display.as_ref() == "甲乙丙"));
}

#[test]
fn later_phrase_needs_a_fallback_and_preserves_the_ordinary_window() {
    let raw = "abc";
    let mut phrase = composed_action(raw, 5000);
    phrase.evidence[0].source = SourceId(1);
    phrase.quality.reason = Reason::Heuristic;
    assert!(action::project(stamp(raw), [phrase.clone()], &[]).items().is_empty());

    let mut word = action(raw, 3, "甲乙丁", 1);
    word.flags.lexical_dictionary = true;
    word.evidence[0].source = SourceId(2);
    let ordinary = [
        action(raw, 2, "甲乙", 100),
        action(raw, 1, "甲", 90),
        action(raw, 1, "乙", 80),
        action(raw, 1, "丙", 70),
        word.clone(),
    ];
    let page = action::project(stamp(raw), ordinary.into_iter().chain([phrase.clone()]), &[]);
    let texts: Vec<_> = page.first_window().iter().map(|a| &*a.display).collect();
    assert_eq!(texts, ["甲乙", "甲乙丙", "甲", "乙", "甲乙丁"]);
    assert_eq!(page.first_window()[1].quality.route, Route::PassLater);
    assert!(!page.first_window()[1].flags.automatic);
    assert_eq!(&*page.items()[5].display, "丙");

    phrase.quality.reason = Reason::HeuristicFirst;
    let page = action::project(stamp(raw), [phrase, word], &[]);
    assert_eq!(page.first_window()[0].quality.reason, Reason::Dictionary);
}

#[test]
fn a_full_window_of_reserved_slots_leaves_no_room_for_a_phrase() {
    let mut phrase = composed_action("abc", 5000);
    phrase.quality.reason = Reason::HeuristicFirst;
    let mut input = vec![phrase, action("abc", 1, "甲", 90), action("abc", 2, "甲乙", 80)];
    for text in ["乙丙丁", "戊己庚", "庚辛壬"] {
        let mut word = action("abc", 3, text, 50);
        word.flags.lexical_dictionary = true;
        word.evidence[0].source = SourceId(2);
        input.push(word);
    }
    let page = action::project(stamp("abc"), input, &[]);
    assert_eq!(page.first_window().len(), 5);
    assert_eq!(page.items().len(), 5);
    assert_eq!(page.items().iter().filter(|a| a.trusted_lexical_long()).count(), 3);
}

#[test]
fn phrase_requires_complete_exact_unambiguous_chinese_evidence() {
    let mut a = composed_action("abc", 5000);
    a.quality.reason = Reason::HeuristicFirst;
    assert!(action::project(stamp("abcd"), [a.clone()], &[]).items().is_empty());
    for change in 0..5 {
        let mut rejected = a.clone();
        match change {
            0 => rejected.flags.exact = false,
            1 => rejected.evidence[0].source = SourceId(3),
            2 => rejected.evidence[0].ambiguous = true,
            3 => rejected.evidence[0].may_auto_commit = false,
            _ => rejected.evidence[0].tier = Tier::AuditedAlias,
        }
        assert!(action::project(stamp("abc"), [rejected], &[]).items().is_empty());
    }
}

fn legacy(raw: &str) -> crate::Engine {
    let (d, bad) = lueying_dict::Dictionary::from_text(
        "你\t9000\tni\n好\t8000\thao\n你好\t10000\tni'hao\n西\t9000\txi\n安\t7000\tan\n门\t5000\tmen\n西安\t8000\txi'an\n我\t9000\two\n在\t9000\tzai\n用\t9000\tyong\n",
    );
    assert_eq!(bad, 0);
    let mut e = crate::Engine::new(Arc::new(d), Default::default());
    if raw.contains("chatgpt") {
        e = e.with_modules(Arc::new(crate::features::builtins(
            crate::Script::Simplified,
        )));
        e.set_page_size(30);
    }
    e.set_learning(false);
    for c in raw.chars() {
        e.process(if c == '\'' {
            crate::Key::Punct(c)
        } else {
            crate::Key::Letter(c)
        });
    }
    e
}
fn diff() -> usize {
    let mut count = 0;
    for keys in [
        "",
        "nihao",
        "xi'an",
        "xi'anmen",
        "wozaiyongchatgpt",
        &"z".repeat(79),
        &"z".repeat(80),
        &"z".repeat(81),
    ] {
        let e = legacy(keys);
        let raw = e.composition().map_or("", |c| &*c.raw);
        if keys.len() <= 80 {
            assert_eq!(raw, keys)
        } else {
            assert_eq!(raw, "z")
        }
        let before = (
            e.export_user(),
            e.revision(),
            e.candidates(),
            e.context().to_owned(),
        );
        let p = shadow::capture(&e, stamp(raw)).unwrap_or_else(|err| panic!("{keys}: {err:?}"));
        assert_eq!(
            before,
            (
                e.export_user(),
                e.revision(),
                e.candidates(),
                e.context().to_owned()
            )
        );
        assert_eq!(p.items.len(), e.candidates_detailed().len());
        if keys == "xi'anmen" {
            assert!(
                p.items
                    .iter()
                    .any(|a| &*a.display == "西" && a.rest(raw) == Some("anmen"))
            )
        }
        if keys.contains("chatgpt") {
            assert!(
                p.items.iter().any(|a| &*a.display == "我在用ChatGPT"),
                "{:?}",
                e.candidates()
            )
        }
        if keys == "nihao" {
            assert!(p.items.iter().any(|a| &*a.display == "你好"))
        }
        for (i, a) in p.items.iter().enumerate() {
            let c = &e.candidates_detailed()[i];
            assert_eq!(&*a.display, c.text);
            assert_eq!(a.canonical.as_deref(), Some(c.learning_text()));
            assert_eq!(a.quality.estimate, None);
            assert_eq!(a.learn, [LearnPolicy::None]);
            let mut session = Session::new(p.stamp.clone()).unwrap();
            session.install(p.clone()).unwrap();
            let mut dispatcher = Dispatcher::default();
            if i >= p.first_len {
                let ticket = session.ticket(0).unwrap();
                queue(&mut dispatcher, &mut session, Intent::Scroll(ticket, i)).unwrap();
            }
            let ticket = session.ticket(i).unwrap();
            let Effects::Write(b) =
                queue(&mut dispatcher, &mut session, Intent::Select(ticket)).unwrap()
            else {
                panic!()
            };
            assert_eq!(b.outputs(), std::slice::from_ref(&a.display));
            let mut reference = legacy(keys);
            assert_eq!(
                reference.pick(i),
                [crate::Event::Commit(a.display.to_string())]
            );
            let rest = reference.composition().map_or("", |c| &*c.raw);
            assert_eq!(p.rest(i), Some(rest));
            assert_eq!(&*session.stamp.raw, rest);
            let grant = session.stamp.grant;
            let checked = verify(
                &mut session,
                HostResult::Applied(b.expected().clone()),
                grant,
            )
            .unwrap();
            assert!(
                confirm(&mut ProfileWriter::new(&session.stamp), checked)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(a.cut().unwrap().byte(), raw.len() - rest.len());
            count += 1
        }
    }
    count
}
#[test]
fn shadow_legacy() {
    let n = diff();
    println!("METRIC actions {n}");
    assert!(n > 0)
}
#[test]
fn action_diff() {
    shadow_legacy();
    let mut e = legacy("nihao");
    e.set_learning(true);
    let p = shadow::capture(&e, stamp("nihao")).unwrap();
    assert_eq!(p.items[0].learn, [LearnPolicy::Chinese]);
    let mut c = e.cands[0].clone();
    for spans in [
        vec![],
        vec![(0, 0)],
        vec![(1, 3)],
        vec![(0, 99)],
        vec![(0, 1)],
    ] {
        c.consume = 1;
        c.spans = spans;
        assert!(shadow::adapt(&stamp("你"), &c, 0, true).is_none())
    }
    assert!(RawPos::new("你", 2).is_none());
    assert!(RawRange::new("你", 3, 0).is_none());
}
#[test]
fn action_quality() {
    for (s, n) in [
        ("👩🏽‍💻，e\u{301} 你", 3),
        ("🇨🇳。1", 2),
        ("中AI", 3),
        ("क्‍ष", 1),
        ("a्त", 1),
        ("가가", 2),
        ("…？！\n", 0),
    ] {
        assert_eq!(visible(s), n, "{s}")
    }
    let est = |g, j| Estimate::new(g, j, BucketId(1), [0; 32]);
    assert!(est(65535, 65535).is_none());
    assert!(est(9999, 2).is_none());
    assert!(est(9900, 100).is_some());
    let limits = [Threshold {
        bucket: BucketId(1),
        calibration: [0; 32],
        min_good: 9500,
        max_junk: 100,
    }];
    for (g, j, pass) in [(9500, 100, true), (9499, 0, false), (9500, 101, false)] {
        let mut a = action("ab", 2, "中AI", 1);
        a.quality.estimate = est(g, j);
        assert!(project(stamp("ab"), [a.clone()], &[]).items.is_empty());
        assert!(project(stamp("ab"), [a.clone()], &limits).items.is_empty());
        let p = project(stamp("ab"), [a, action("ab", 1, "中", 0)], &limits);
        assert_eq!(p.items.len(), 1 + usize::from(pass));
        if pass {
            assert_eq!(p.items[1].quality.route, Route::PassLater);
            assert!(!p.items[1].flags.automatic)
        }
    }
}
#[test]
fn action_slots() {
    let raw = "abcd";
    let mut v: Vec<_> = ["一", "二", "三", "四", "五", "六", "长弃权"]
        .iter()
        .enumerate()
        .map(|(i, t)| action(raw, 4, t, 100 - i as i64))
        .collect();
    v.extend([
        action(raw, 2, "前段", 3),
        action(raw, 2, "同", 2),
        action(raw, 1, "前", 1),
    ]);
    for text in ["别", "另"] {
        let mut a = action(raw, 3, text, 200);
        a.evidence[0].tier = Tier::AuditedAlias;
        v.push(a)
    }
    let p = project(stamp(raw), v.clone(), &[]);
    assert_eq!(
        p.items[..5].iter().map(|a| &*a.display).collect::<Vec<_>>(),
        ["一", "二", "前段", "前", "别"]
    );
    assert_eq!(p.items.len(), 11);
    let mut s = stamp(raw);
    s.goal = Goal::ToCut(RawPos::new(raw, 2).unwrap());
    assert_eq!(project(s, v, &[]).items.len(), 2);
    let mut pin = action(raw, 4, "手工长项", -1);
    pin.flags.pin = Some(0);
    pin.evidence[0].tier = Tier::Manual;
    let mut dup = action(raw, 1, "前", 3);
    dup.evidence[0].source = SourceId(1);
    let p = project(
        stamp(raw),
        [pin, dup, action(raw, 1, "前", 2), action(raw, 2, "前", 1)],
        &[],
    );
    assert_eq!(p.items.len(), 3);
    assert_eq!(p.items[0].quality.route, Route::Explicit);
    assert_eq!(p.items[1].learn, [LearnPolicy::None]);
    assert!(
        project(stamp("xi'an"), [action("xi'an", 2, "西", 1)], &[])
            .items
            .is_empty()
    );
}
fn event(intent: Intent) -> Event {
    Event {
        request: RequestId(1),
        origin: Origin::Keyboard,
        vk: 65,
        scan: 30,
        modifiers: 0,
        repeat: 1,
        intent,
    }
}
// Explicit synthetic channel facts for the transaction tests. Keep their
// syllables independent of the generated raw input (which may be Unicode).
pub(super) fn with_reading(mut a: Action, raw: &str, rows: &[(&str, u8)]) -> Action {
    let e = &mut a.evidence[0];
    e.source = SourceId(if rows.len() == 1 { 1 } else { 2 });
    e.typed = KeySeqId(channel::id(&raw[..usize::from(rows.last().unwrap().1)]));
    e.reading = Some(ReadingEvidence {
        id: ReadingSeqId(1),
        aligned: Some(Arc::new(AlignedReading {
            scheme: SchemeId(0),
            typed: e.typed,
            rows: a
                .display
                .chars()
                .zip(rows)
                .map(|(ch, &(syllable, end))| AlignedChar {
                    ch,
                    syllable: syllable.into(),
                    end,
                })
                .collect(),
        })),
    });
    a
}
fn ready() -> Session {
    let mut s = Session::new(stamp("xi'an")).unwrap();
    let west = with_reading(action("xi'an", 3, "西", 1), "xi'an", &[("xi", 2)]);
    s.install(project(s.stamp.clone(), [west], &[])).unwrap();
    s
}
fn queue(d: &mut Dispatcher, s: &mut Session, intent: Intent) -> Result<Effects, Stale> {
    d.enqueue(s, event(intent))?;
    d.next(s).unwrap()
}
#[test]
fn session_replay() {
    let mut s = ready();
    let mut d = Dispatcher::default();
    let t = s.ticket(0).unwrap();
    let e = event(Intent::View(t));
    let p = d.test(&s, e.clone()).unwrap();
    assert!(Arc::ptr_eq(&p, &d.test(&s, e.clone()).unwrap()));
    assert_eq!(s.ticket(0), Some(t));
    assert_eq!(s.stamp, stamp("xi'an"));
    assert_eq!(
        d.accept(&mut s, p.token, &event(Intent::Type('x'))),
        Err(Stale)
    );
    d.accept(&mut s, p.token, &e).unwrap();
    assert_eq!(d.accept(&mut s, p.token, &e), Err(Stale));
    let mut last = 1;
    let current = s.ticket(0).unwrap();
    for (origin, intent) in [
        (Origin::Mouse, Intent::View(current)),
        (Origin::Uia, Intent::Select(current)),
        (Origin::Keyboard, Intent::Type('a')),
        (Origin::Keyboard, Intent::Type('a')),
    ] {
        let mut e = event(intent);
        e.origin = origin;
        let id = d.enqueue(&s, e).unwrap();
        assert!(id.0 > last);
        last = id.0;
    }
    assert_eq!(d.next(&mut s), Some(Ok(Effects::View)));
    // The mouse changed the viewport before the UIA action.
    assert_eq!(d.next(&mut s), Some(Err(Stale)));
    for _ in 0..2 {
        assert_eq!(d.next(&mut s), Some(Ok(Effects::Edit)))
    }
    assert_eq!(&*s.stamp.raw, "xi'anaa");
    let mut forged = event(Intent::Type('x'));
    forged.origin = Origin::Uia;
    d.enqueue(&s, forged).unwrap();
    assert_eq!(d.next(&mut s), Some(Err(Stale)));
    println!("METRIC ordered_events 4");
}
#[test]
fn session_stale() {
    println!("METRIC stale_cases 9");
    for k in 0..9 {
        let mut s = ready();
        let mut d = Dispatcher::default();
        let mut t = s.ticket(0).unwrap();
        let e = event(Intent::Select(t));
        let p = d.test(&s, e.clone()).unwrap();
        let mut at = s.stamp.clone();
        match k {
            0 => t.index = 1,
            1 => t.viewport_gen += 1,
            2 => t.instance += 1,
            3 => t.connection += 1,
            4 => s
                .install(project(at.clone(), [action("xi'an", 3, "西", 1)], &[]))
                .unwrap(),
            _ => {
                match k {
                    5 => at.grant.select = false,
                    6 => at.deletion.0 += 1,
                    7 => at.focus.0 += 1,
                    _ => at.revision.0 += 1,
                };
                s.reset(at).unwrap()
            }
        }
        if k >= 4 {
            assert_eq!(d.accept(&mut s, p.token, &e), Err(Stale))
        }
        assert_eq!(queue(&mut d, &mut s, Intent::Select(t)), Err(Stale));
    }
}
fn write(s: &mut Session, d: &mut Dispatcher) -> Receipt {
    let t = s.ticket(0).unwrap();
    queue(d, s, Intent::SelectAndSpace(t)).unwrap();
    s.pending().unwrap().expected().clone()
}
#[test]
fn ack_matrix() {
    println!("METRIC ack_cases 18");
    for i in 0..18 {
        let mut s = ready();
        let mut d = Dispatcher::default();
        let mut r = write(&mut s, &mut d);
        assert_eq!(&*s.stamp.raw, "an");
        assert_eq!(s.stamp.cursor, 2);
        let mut grant = s.stamp.grant;
        d.enqueue(&s, event(Intent::Type('a'))).unwrap();
        assert!(d.next(&mut s).is_none());
        match i {
            0 => r.instance.0 += 1,
            1 => r.focus.0 += 1,
            2 => r.batch.0 += 1,
            3 => r.parts.swap(0, 1),
            4 => r.parts[0].ordinal += 1,
            5 => r.parts[1].commit_id.0 += 1,
            6 => r.parts[1].utf16_len += 1,
            7 => r.parts[0].proof.anchor.0 += 1,
            8 => r.plan.generation += 1,
            9 => r.epoch.0 += 1,
            10 => {
                r.parts.pop();
            }
            11 => grant.learn = false,
            _ => {}
        }
        let ack = match i {
            12 => HostResult::Cancelled,
            13 => HostResult::Partial,
            14 => HostResult::EndFailed,
            15 => HostResult::Unknown,
            16 => HostResult::Unproven,
            _ => HostResult::Applied(r.clone()),
        };
        let checked = verify(&mut s, ack, grant);
        assert!(verify(&mut s, HostResult::Applied(r), grant).is_err());
        if i != 17 {
            assert!(checked.is_err() && s.recovering());
            assert!(d.next(&mut s).is_none());
            continue;
        }
        let checked = checked.unwrap();
        for (revision, end, left) in [
            (0, 0, "西"),
            (1, 1, "西西"),
            (1, 1, "西西"),
            (1, 2, "西西 "),
        ] {
            assert_eq!(
                s.context(Snapshot {
                    revision: Revision(revision),
                    document: DocumentId(0),
                    anchor: AnchorId(0),
                    end,
                    left
                })
                .as_deref(),
                Some("西西 ")
            );
        }
        let mut other = s.stamp.clone();
        other.connection.0 += 1;
        assert!(confirm(&mut ProfileWriter::new(&other), checked.clone()).is_err());
        let mut w = ProfileWriter::new(&s.stamp);
        assert_eq!(confirm(&mut w, checked.clone()).unwrap().len(), 1);
        assert!(confirm(&mut w, checked.clone()).is_err());
        let mut w = ProfileWriter::new(&s.stamp);
        w.fence(grant, Epoch(1)).unwrap();
        assert!(confirm(&mut w, checked).is_err());
        assert_eq!(d.next(&mut s), Some(Ok(Effects::Edit)));
    }
}
#[test]
fn ack_window() {
    let mut s = ready();
    let mut d = Dispatcher::default();
    let mut w = ProfileWriter::new(&s.stamp);
    println!("METRIC window_batches 150");
    let mut acks = vec![];
    for _ in 0..150 {
        let r = write(&mut s, &mut d);
        let grant = s.stamp.grant;
        acks.push(verify(&mut s, HostResult::Applied(r), grant).unwrap());
        s.reset(stamp("xi'an")).unwrap();
        s.install(project(s.stamp.clone(), [action("xi'an", 3, "西", 1)], &[]))
            .unwrap()
    }
    for i in [0, 149, 147, 148] {
        confirm(&mut w, acks[i].clone()).unwrap();
    }
    for i in [0, 1, 147, 148, 149] {
        assert!(confirm(&mut w, acks[i].clone()).is_err())
    }
}
#[test]
fn session_fuzz() {
    let traces = std::env::var("V1_TRACES").map_or(1000, |s| s.parse::<usize>().unwrap());
    let mut seed = std::env::var("V1_SEED").map_or(42, |s| s.parse::<u64>().unwrap());
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize
    };
    let mut learned = 0;
    let mut failures = 0;
    let mut reordered = 0;
    let start = std::time::Instant::now();
    for trace in 0..traces {
        let mut at = stamp("");
        at.instance = InstanceId(trace as u64);
        let mut w = ProfileWriter::new(&at);
        let mut s = Session::new(at).unwrap();
        let mut d = Dispatcher::default();
        let mut expected = String::new();
        let mut delayed = None;
        for step in 0..2 {
            for _ in 0..1 + random() % 5 {
                let op = if !expected.is_empty() && random() % 4 == 0 {
                    expected.pop();
                    Intent::Backspace
                } else {
                    let c = ['a', 'i', '你', '𠀀'][random() % 4];
                    expected.push(c);
                    Intent::Type(c)
                };
                queue(&mut d, &mut s, op).unwrap();
                assert_eq!(&*s.stamp.raw, expected, "trace {trace}");
            }
            if expected.is_empty() {
                expected.push('x');
                queue(&mut d, &mut s, Intent::Type('x')).unwrap();
            }
            let cut = expected
                .char_indices()
                .nth(random() % expected.chars().count())
                .unwrap()
                .0;
            let cut = if cut == 0 { expected.len() } else { cut };
            let a = with_reading(
                action(&expected, cut, "𠀀", 1),
                &expected,
                &[("he", cut as u8)],
            );
            // Vary the proposal order and include a higher-scoring
            // uncalibrated long item. The cold reference expects exactly
            // the two short actions, including their consumption policies.
            let backup = action(&expected, expected.len(), "备选", 0);
            let mut proposals = [
                a.clone(),
                backup.clone(),
                action(&expected, cut, "低置信", 99),
            ];
            proposals.rotate_left(trace % 3);
            let page = project(s.stamp.clone(), proposals, &[]);
            assert_eq!(page.items().len(), 2, "trace {trace}");
            assert_eq!(&*page.items()[0].display, "𠀀", "trace {trace}");
            assert_eq!(page.items()[0].quality.route, Route::Short);
            assert_eq!(page.items()[1].learn, [LearnPolicy::Chinese]);
            let mut cold = s.stamp.clone();
            cold.raw = expected.as_str().into();
            cold.cursor = expected.len();
            assert_eq!(page, project(cold, [a, backup], &[]), "trace {trace}");
            s.install(page).unwrap();
            let old = s.ticket(0).unwrap();
            queue(&mut d, &mut s, Intent::View(old)).unwrap();
            assert_eq!(
                queue(&mut d, &mut s, Intent::Select(old)),
                Err(Stale),
                "trace {trace}"
            );
            let mut r = write(&mut s, &mut d);
            assert_eq!(r.parts[0].utf16_len, 2);
            assert_eq!(&*s.stamp.raw, &expected[cut..], "trace {trace}");
            let k = if step == 0 { 0 } else { random() % 10 };
            let mut g = s.stamp.grant;
            match k {
                1 => r.parts.swap(0, 1),
                2 => r.parts[0].proof.start += 1,
                3 => g.epoch.0 += 1,
                _ => {}
            }
            let ack = match k {
                4 => HostResult::Partial,
                5 => HostResult::Cancelled,
                _ => HostResult::Applied(r.clone()),
            };
            let result = verify(&mut s, ack, g);
            assert!(verify(&mut s, HostResult::Applied(r), g).is_err());
            if (1..=5).contains(&k) {
                assert!(result.is_err() && s.recovering(), "trace {trace}");
                failures += 1;
                continue;
            }
            expected.drain(..cut);
            let checked = result.unwrap();
            if step == 0 {
                delayed = Some(checked);
                continue;
            }
            if k == 6 {
                g.epoch.0 += 1;
                g.learn = false;
                w.fence(g, Epoch(0)).unwrap()
            }
            if k == 7 {
                w.fence(g, Epoch(1)).unwrap()
            }
            let mut pair = [checked, delayed.take().unwrap()];
            if random() % 2 == 0 {
                pair.reverse()
            } else {
                reordered += 1
            }
            for b in pair {
                let delta = confirm(&mut w, b.clone());
                if k == 6 || k == 7 {
                    assert!(delta.is_err(), "trace {trace}")
                } else {
                    assert_eq!(delta.unwrap().len(), 1);
                    learned += 1
                }
                assert!(confirm(&mut w, b).is_err(), "trace {trace}");
            }
        }
    }
    println!(
        "METRIC traces {traces}\nMETRIC confirmed {learned}\nMETRIC recovery {failures}\nMETRIC reordered {reordered}\nMETRIC elapsed_ms {}",
        start.elapsed().as_millis()
    );
}

#[test]
fn action_sparse() {
    let mut v = vec![action("a", 1, "啊", 1)];
    for t in ["甲", "乙", "丙"] {
        let mut a = action("a", 1, t, 10);
        a.evidence[0].tier = Tier::AuditedAlias;
        v.push(a)
    }
    let page = project(stamp("a"), v, &[]);
    assert_eq!(page.first_window().len(), 2);
    assert!(!page.first_window()[0].alias());
    assert!(!page.first_window()[1].flags.automatic);
    let mut s = Session::new(stamp("a")).unwrap();
    s.install(page).unwrap();
    let t = s.ticket(0).unwrap();
    assert!(s.ticket(2).is_none());
    let mut d = Dispatcher::default();
    queue(&mut d, &mut s, Intent::Scroll(t, 2)).unwrap();
    assert!(s.ticket(2).is_some());
    assert!(s.ticket(0).is_none());
    assert_eq!(queue(&mut d, &mut s, Intent::Select(t)), Err(Stale));
    let mut a = action("a", 1, "手工置顶", 3);
    a.flags.pin = Some(0);
    a.evidence[0].tier = Tier::Manual;
    let mut at = stamp("a");
    at.grant.personal = false;
    assert!(project(at, [a], &[]).items.is_empty());
}
