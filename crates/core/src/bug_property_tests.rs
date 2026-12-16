//! 把十条历史修复写成可随机复现的属性/穷举用例。
//!
//! 每条用例只依赖公开输入(键、词典、用户词库)与核心候选标记,不复制实现细节;
//! 失败时打印输入,方便收缩到最短反例。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lueying_dict::Dictionary;

use crate::channel::Unit;
use crate::features::quick::{self, QuickModule};
use crate::lexicon::{Lexicon, LexiconCache};
use crate::module::Modules;
use crate::{Candidate, CivilTime, Composition, Config, Engine, Event, Key, Mode, UserDict};

/// 确定性伪随机数,失败可复现。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

fn dictionary(words: &str) -> Arc<Dictionary> {
    let (dict, bad) = Dictionary::from_text(words);
    assert_eq!(bad, 0, "测试词典有坏行");
    Arc::new(dict)
}

fn engine(words: &str) -> Engine {
    Engine::new(dictionary(words), Config::default())
}

fn type_letters(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        assert!(engine.process(Key::Letter(ch)).is_empty(), "{raw}");
    }
}

fn type_raw(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        let key = match ch {
            '0'..='9' => Key::Digit(ch as u8 - b'0'),
            c if c.is_ascii_alphabetic() => Key::Letter(c),
            c => Key::Punct(c),
        };
        let events = engine.process(key);
        assert!(events.is_empty(), "{raw} 在 {ch:?} 产生了 {events:?}");
    }
}

fn quick_engine() -> Engine {
    let modules = Modules::new().register(Arc::new(QuickModule));
    engine("你\t9000\tni\n").with_modules(Arc::new(modules))
}

fn time() -> CivilTime {
    CivilTime {
        year: 2026,
        month: 12,
        day: 11,
        hour: 9,
        minute: 8,
        second: 7,
        weekday: 5,
    }
}

// 043e7b31:用户独有的多音节词,全拼与简拼都必须能到达;全拼串里混入的
// 隐式声母必须带代价,不能凭半个音节抢走正常读法。
#[test]
fn user_only_words_are_reachable_full_and_abbreviated_with_penalized_initials() {
    let cases = [
        ("日期", "ri'qi", "rq"),
        ("天气", "tian'qi", "tq"),
        ("世界", "shi'jie", "sj"),
        ("人民", "ren'min", "rm"),
        ("中国", "zhong'guo", "zg"),
        ("输入", "shu'ru", "sr"),
    ];
    for &(word, key, initials) in &cases {
        let mut engine = engine("你\t9000\tni\n好\t9000\thao\n");
        {
            let mut user = engine.user.write().unwrap();
            for _ in 0..3 {
                user.learn(key, word);
            }
        }
        for typed in [key.replace('\'', ""), initials.to_string()] {
            type_letters(&mut engine, &typed);
            assert!(
                engine
                    .candidates_detailed()
                    .iter()
                    .any(|cand| cand.full && cand.text == word),
                "{word} 用 {typed} 没到达;候选={:?}",
                engine.candidates()
            );
            assert!(engine.process(Key::Esc).is_empty());
        }
    }
    // 完整全拼可读时,简拼单元不是零代价;否则 `riqi` 会被 `r`+... 的读法抢占。
    let edges = crate::channel::lattice("riqi", &crate::Fuzzy::auto(), false);
    assert!(edges[0].iter().any(|unit| !unit.abbrev && unit.cost == 0.0));
    assert!(
        edges
            .iter()
            .flatten()
            .filter(|unit| unit.abbrev)
            .all(|unit| unit.cost > 0.0),
        "完整输入里的简拼单元没带代价"
    );
}

// 5a8722af:整串一处手误的纠正不能被无关前缀盖住;同文本同后缀去重只留
// 一条,但证据要取并集。
#[test]
fn one_edit_whole_input_correction_survives_unrelated_prefixes() {
    let mut engine = engine(
        "好\t9000\thao\n和\t9000\the\n你\t9000\tni\n哦\t3000\to\n啊\t2000\ta\n\
         号\t3500\thao\n浩\t1800\thao\n",
    );
    type_letters(&mut engine, "hoa");
    let position = engine
        .candidates_detailed()
        .iter()
        .position(|cand| cand.full && cand.text == "好")
        .unwrap_or_else(|| panic!("hoa 没纠正出「好」:{:?}", engine.candidates()));
    assert!(engine.candidates_detailed()[position].correction);
    assert!(
        position < 6,
        "纠正候选被无关前缀挤到第 {position} 位:{:?}",
        engine.candidates()
    );

    let mut first = Candidate::whole(4, "好", 9.0);
    first.trusted = true;
    first.freq = 7;
    let mut second = Candidate::whole(4, "好", 8.0);
    second.learned = true;
    second.freq = 11;
    second.level = 2.0;
    second.completion = true;
    let mut cands = vec![first, second];
    crate::decoder::dedup_equivalent(&mut cands);
    assert_eq!(cands.len(), 1);
    assert!(cands[0].trusted && cands[0].learned);
    assert_eq!((cands[0].freq, cands[0].level), (11, 2.0));
}

// 7880299b:不同切分拼出同一文本时只留一条;真正区分的是「文本 + 吃完位置」。
#[test]
fn equivalent_candidates_dedup_by_text_and_last_span_end_keeping_evidence() {
    let mut rng = Rng(0x7880_299b);
    for trial in 0..200 {
        let len = 2 + rng.below(18);
        let mut cands = Vec::new();
        let mut expected: HashMap<(String, usize), (u64, f64, bool, bool)> = HashMap::new();
        for _ in 0..len {
            let text = format!("词{}", rng.below(4));
            let end = [2usize, 4, 6][rng.below(3)];
            let mut cand = Candidate::whole(8, text.clone(), rng.below(100) as f64);
            cand.spans = vec![(0, end)];
            cand.freq = rng.next() % 20;
            cand.level = (rng.next() % 5) as f64;
            cand.trusted = rng.below(2) == 0;
            cand.learned = rng.below(2) == 0;
            let slot = expected
                .entry((text, end))
                .or_insert((0, 0.0, false, false));
            slot.0 = slot.0.max(cand.freq);
            slot.1 = slot.1.max(cand.level);
            slot.2 |= cand.trusted;
            slot.3 |= cand.learned;
            cands.push(cand);
        }
        crate::decoder::dedup_equivalent(&mut cands);
        assert_eq!(cands.len(), expected.len(), "第 {trial} 轮");
        let mut seen = HashSet::new();
        for cand in &cands {
            let cut = cand.spans.last().map_or(0, |span| span.1);
            assert!(
                seen.insert((cand.text.clone(), cut)),
                "第 {trial} 轮仍重复:{:?}",
                (cand.text.clone(), cut)
            );
            let want = expected[&(cand.text.clone(), cut)];
            assert_eq!(
                (cand.freq, cand.level, cand.trusted, cand.learned),
                want,
                "第 {trial} 轮证据没合并"
            );
        }
    }
}

// 8e1f0966:精确读音保留、次级读法有旗标、展示分层、句首语气词不抢首。
#[test]
fn exact_reading_weaker_split_layout_and_clause_boundary_stay_distinct() {
    let words = "改一下\t1\tgai'yi'xia\n关爱\t50000\tguan'ai\n一下\t50000\tyi'xia\n\
                 把\t3000\tba\n吧\t9000\tba\n不\t15000\tbu\n吗\t7000\tma\n妈\t3000\tma\n\
                 啊\t7000\ta\n阿\t3000\ta\n呢\t1000\tne\n";
    for context in ["", "上句。", "上句！ “", "上句\n  ", "我们要多", "今天"] {
        let mut engine = engine(words);
        engine.set_context(context);
        type_letters(&mut engine, "gaiyx");
        let exact = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.full && cand.text == "改一下")
            .unwrap_or_else(|| panic!("{context:?} 没有精确读法:{:?}", engine.candidates()));
        let weaker = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.full && cand.text == "关爱一下")
            .unwrap_or_else(|| panic!("{context:?} 没有次级读法:{:?}", engine.candidates()));
        assert!(engine.candidates_detailed()[exact].exact);
        assert!(!engine.candidates_detailed()[exact].weaker_reading);
        assert!(engine.candidates_detailed()[weaker].weaker_reading);
        assert!(exact < weaker, "{context:?}:精确读法应排在次级读法前");
        assert!(!engine.promote(weaker), "{context:?}:次级读法不能置顶");
        assert!(
            !engine.reorder_candidates(&[weaker, 0]),
            "{context:?}:次级读法不能重排"
        );
        assert!(engine.process(Key::Esc).is_empty());
    }
    for context in ["", "上句。", "上句！ “", "上句\n  "] {
        let mut engine = engine(words);
        engine.set_context(context);
        type_letters(&mut engine, "ba");
        assert_eq!(engine.candidates()[0], "把", "{context:?}");
        let particle = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.full && cand.text == "吧")
            .unwrap();
        assert!(
            engine.candidates_detailed()[particle].needs_clause_prefix,
            "{context:?}"
        );
        assert!(!engine.promote(particle), "{context:?}");
    }
    // 非句首不把语气词标成「需要前文」。
    let mut engine = engine(words);
    engine.set_context("我们走");
    type_letters(&mut engine, "ba");
    assert_eq!(engine.candidates()[0], "吧");
    assert!(
        !engine
            .candidates_detailed()
            .iter()
            .any(|cand| cand.needs_clause_prefix)
    );
}

// a58eba2f:模糊路径不能藏住一处手误纠正;补全覆盖比在 16 倍边界上精确生效。
#[test]
fn fuzzy_route_keeps_one_edit_correction_and_completion_ratio_boundary() {
    let mut probe = engine(
        "好\t9000\thao\n和\t9000\the\n哦\t3000\to\n啊\t2000\ta\n\
         号\t4000\thao\n浩\t2000\thao\n",
    );
    type_letters(&mut probe, "hoa");
    let good = probe
        .candidates_detailed()
        .iter()
        .find(|cand| cand.full && cand.text == "好")
        .unwrap_or_else(|| panic!("模糊路径藏住了纠正:{:?}", probe.candidates()));
    assert!(good.correction || good.edits > 0);

    for exact_freq in [1u64, 10, 100, 1000] {
        for (factor, present) in [(15u64, false), (16, true), (17, true)] {
            let completion_freq = exact_freq.saturating_mul(factor);
            let mut case = engine(&format!(
                "你哈\t{exact_freq}\tni'ha\n你好\t{completion_freq}\tni'hao\n你\t9000\tni\n"
            ));
            type_letters(&mut case, "niha");
            let has = case
                .candidates_detailed()
                .iter()
                .any(|cand| cand.full && cand.text == "你好" && cand.completion);
            assert_eq!(
                has,
                present,
                "exact={exact_freq} completion={completion_freq} 时补全可见性不对:{:?}",
                case.candidates()
            );
            if present {
                assert_eq!(
                    case.candidates()[0],
                    "你好",
                    "exact={exact_freq} completion={completion_freq}:补全应压过碎片精确词"
                );
            } else {
                assert_eq!(case.candidates()[0], "你哈");
            }
        }
    }
}

// b08f1f03 的按键侧另见 `input_shift_tests`;这里补「坏候选不会让落定打转」。
#[test]
fn commit_all_always_shrinks_even_with_zero_consume_or_zero_cut() {
    for (consume, spans) in [(0usize, vec![(0, 0)]), (1, vec![(0, 0)]), (2, vec![])] {
        let mut engine = engine("你\t9000\tni\n好\t9000\thao\n");
        type_letters(&mut engine, "nihao");
        let raw = engine.composition().unwrap().raw.clone();
        let mut bad = Candidate::whole(raw.len(), "坏", 1.0);
        bad.consume = consume;
        bad.spans = spans;
        engine.cands = vec![bad];
        let events = engine.flush();
        assert!(
            engine.composition().is_none(),
            "consume={consume} 时组合没清空"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Commit(text) if text == &raw)),
            "consume={consume}:没有原文兜底:{events:?}"
        );
    }
}

// c2f61328:快捷模式里的 `+`、`.`、运算符与十六进制字母都属于组合输入。
#[test]
fn quick_plus_dot_operators_and_unicode_hex_resolve() {
    let now = time();
    for body in ["1+2", "1.5x2", "(2+3)^2", "10/4-1", "1998.3"] {
        let raw = format!("v{body}");
        let mut engine = quick_engine();
        engine.set_now(now);
        type_raw(&mut engine, &raw);
        assert_eq!(
            engine.composition().map(|c| c.raw.as_str()),
            Some(raw.as_str()),
            "{body} 的按键没进组合"
        );
        let expected = quick::candidates(&raw, now);
        assert!(!expected.is_empty(), "{raw}");
        for cand in expected {
            assert!(
                engine.candidates().contains(&cand.text),
                "{raw} 缺快捷候选 {}:{:?}",
                cand.text,
                engine.candidates()
            );
        }
    }
    // u 问字:第一个 + 表示显式码点,大小写十六进制都解析。
    for (raw, want) in [
        ("u4e00", '一'),
        ("u+1f600", '😀'),
        ("u+1F600", '😀'),
        ("u+4E00", '一'),
    ] {
        let mut engine = quick_engine();
        engine.set_now(now);
        type_raw(&mut engine, raw);
        let normalized = raw.to_ascii_lowercase();
        assert_eq!(
            engine.composition().map(|c| c.raw.as_str()),
            Some(normalized.as_str())
        );
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .any(|cand| cand.text == want.to_string()),
            "{raw} 没解析成 {want}:{:?}",
            engine.candidates()
        );
    }
}

// e6665b51:全拼串里靠简拼凑出的整词,不是精确命中,不能获得整词取证。
#[test]
fn abbreviated_span_in_a_full_spelling_is_not_an_exact_full_word() {
    let mut engine = engine("你好啊\t9000\tni'hao'a\n你\t9000\tni\n好\t9000\thao\n啊\t7000\ta\n");
    type_letters(&mut engine, "niha");
    let cand = engine
        .candidates_detailed()
        .iter()
        .find(|cand| cand.full && cand.text == "你好啊")
        .unwrap_or_else(|| panic!("niha 没有「你好啊」:{:?}", engine.candidates()));
    assert!(!cand.trusted, "半个音节当简拼的整词不能算精确命中");
    assert!(!cand.lexical_evidence, "简拼凑出的整词不能获得整词取证");
}

// f3c52d86:隔音符把音节切开,候选区间不跨越它;完整精确词压过碎片。
#[test]
fn separators_split_units_without_crossing_and_exact_complete_wins() {
    let cases = [
        ("西安", "xi", "an", "西", "安"),
        ("天安", "tian", "an", "天", "安"),
        ("人民", "ren", "min", "人", "民"),
        ("世界", "shi", "jie", "世", "界"),
    ];
    for &(word, left, right, lword, rword) in &cases {
        let mut engine = engine(&format!(
            "{word}\t5000\t{left}'{right}\n{lword}\t9000\t{left}\n{rword}\t8000\t{right}\n"
        ));
        let raw = format!("{left}'{right}");
        type_raw(&mut engine, &raw);
        assert_eq!(
            engine.candidates()[0],
            word,
            "{raw}:完整精确词应压过碎片:{:?}",
            engine.candidates()
        );
        let apostrophe = raw.find('\'').unwrap();
        for cand in engine.candidates_detailed() {
            for &(start, end) in &cand.spans {
                assert!(
                    !(start < apostrophe && apostrophe < end),
                    "{raw}:候选 {:?} 的区间 {start}..{end} 跨过了隔音符",
                    cand.text
                );
            }
        }
        assert!(engine.process(Key::Esc).is_empty());
    }
}

// f7eb38fc:零频词典词按频次 1 计,不能走纯用户词的高基准分。
#[test]
fn zero_frequency_dictionary_entries_score_like_frequency_one() {
    let words_zero = "现在\t0\txian'zai\n你\t9000\tni\n";
    let words_one = "现在\t1\txian'zai\n你\t9000\tni\n";
    let zero = dictionary(words_zero);
    let one = dictionary(words_one);
    assert_eq!(zero.total_weight(), one.total_weight());
    let mut user = UserDict::new();
    user.learn("xian'zai", "现在");
    let unit_xian = Unit {
        text: "xian".into(),
        literal: "xian".into(),
        abbrev: false,
        span: (0, 4),
        cost: 0.0,
        edits: 0,
        groups: 0,
        typo: false,
        paired: None,
    };
    let unit_zai = Unit {
        text: "zai".into(),
        literal: "zai".into(),
        abbrev: false,
        span: (4, 7),
        cost: 0.0,
        edits: 0,
        groups: 0,
        typo: false,
        paired: None,
    };
    let units = [&unit_xian, &unit_zai];
    let mut lex_zero = Lexicon::new(
        &zero,
        &user,
        zero.total_weight() as f64,
        "",
        LexiconCache::default(),
    );
    let mut lex_one = Lexicon::new(
        &one,
        &user,
        one.total_weight() as f64,
        "",
        LexiconCache::default(),
    );
    let hits_zero = lex_zero.lookup(&units, true);
    let hits_one = lex_one.lookup(&units, true);
    let hit_zero = hits_zero
        .iter()
        .find(|hit| hit.word.as_ref() == "现在")
        .unwrap();
    let hit_one = hits_one
        .iter()
        .find(|hit| hit.word.as_ref() == "现在")
        .unwrap();
    assert!(hit_zero.dictionary, "零频词条仍应是词典命中");
    assert_eq!(hit_zero.freq, 0);
    assert_eq!(hit_zero.prior.to_bits(), hit_one.prior.to_bits());
    assert_eq!(
        hits_zero
            .iter()
            .filter(|hit| hit.word.as_ref() == "现在")
            .count(),
        1,
        "零频词典词不能被再次当成纯用户词插入"
    );
}

// 1(d):翻页与页内槽位都不能溢出或越过当前页。
#[test]
fn pagination_clamps_extreme_deltas_and_rejects_next_page_slots() {
    let mut engine = engine("你\t9000\tni\n好\t9000\thao\n");
    engine.cands = (0..12)
        .map(|i| Candidate::whole(2, format!("词{i}"), 100.0 - i as f64))
        .collect();
    engine.cfg.page_size = 3;
    engine.page = 1;
    assert!(engine.page_by(i32::MAX));
    assert_eq!(engine.page(), 3);
    assert!(engine.page_by(i32::MIN));
    assert_eq!(engine.page(), 0);
    assert!(!engine.page_by(i32::MAX) || engine.page() == 3);

    engine.cfg.page_size = 1;
    engine.page = 0;
    engine.hl = 0;
    engine.comp = Some(Composition {
        raw: "ni".into(),
        cursor: 2,
        seg_spans: vec![(0, 2)],
    });
    let before = engine.candidates();
    assert!(engine.pick_in_page(1).is_empty(), "slot=1 不属于页大小 1");
    assert!(!engine.pin_in_page(1));
    assert!(!engine.demote_in_page(1));
    assert_eq!(engine.candidates(), before);
}

// 1(b):自定义方案插入多字节符号后,光标必须落在字符边界,回删/左右移动不能切半。
#[test]
fn multi_byte_scheme_symbols_keep_the_cursor_on_char_boundaries() {
    let mut engine = engine("你\t9000\tni\n");
    engine.comp = Some(Composition {
        raw: "ni".into(),
        cursor: 2,
        seg_spans: vec![(0, 2)],
    });
    for symbol in ['，', '。', '·'] {
        assert!(engine.compose_char(symbol));
        let comp = engine.composition().unwrap();
        assert!(
            comp.raw.is_char_boundary(comp.cursor),
            "插入 {symbol:?} 后光标 {} 切在字符中间,raw={:?}",
            comp.cursor,
            comp.raw
        );
    }
    let before = engine.composition().unwrap().raw.clone();
    engine.delete_char(true);
    assert!(
        engine
            .composition()
            .unwrap()
            .raw
            .is_char_boundary(engine.composition().unwrap().cursor)
    );
    assert_ne!(engine.composition().unwrap().raw, before);
    engine.move_cursor_char(-1);
    let comp = engine.composition().unwrap();
    assert!(comp.raw.is_char_boundary(comp.cursor));
    engine.move_cursor_char(1);
    let comp = engine.composition().unwrap();
    assert!(comp.raw.is_char_boundary(comp.cursor));
    assert_eq!(engine.mode(), Mode::Chinese);
}
