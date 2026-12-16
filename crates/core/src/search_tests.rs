//! 增量解码的等价性:组合每变一步,候选都必须与同一串输入从头键入得到的候选逐项相同。
//! 另锁定零声母的 e/o 简拼:`eqh` 读作「而且还」。

use std::sync::Arc;

use lueying_dict::Dictionary;

use crate::{Config, Engine, Event, Key};

const WORDS: &str = "\
你\t9000\tni
好\t9000\thao
你好\t5000\tni'hao
拟好\t800\tni'hao
是\t9000\tshi
世界\t3000\tshi'jie
时界\t500\tshi'jie
而\t3000\ter
且\t2000\tqie
还\t2000\thai
而且还\t300\ter'qie'hai
中国\t4000\tzhong'guo
中过\t300\tzhong'guo
总过\t200\tzong'guo
人\t8000\tren
民\t6000\tmin
人民\t4000\tren'min
";

fn dictionary() -> Arc<Dictionary> {
    let (dict, bad) = Dictionary::from_text(WORDS);
    assert_eq!(bad, 0);
    Arc::new(dict)
}

fn engine(dict: &Arc<Dictionary>) -> Engine {
    let mut engine = Engine::new(Arc::clone(dict), Config::default());
    engine.set_learning(false);
    engine
}

/// 候选的可比较摘要:文字、分数的位模式、切分区间与标记。
fn digest(engine: &Engine) -> Vec<String> {
    engine
        .candidates_detailed()
        .iter()
        .map(|cand| {
            format!(
                "{}|{:x}|{:?}|{}|{}|{}",
                cand.text,
                cand.score.to_bits(),
                cand.spans,
                cand.full,
                cand.correction,
                cand.completion
            )
        })
        .collect()
}

/// 同一串字母从头键入的候选。
fn fresh(dict: &Arc<Dictionary>, raw: &str) -> Engine {
    let mut reference = engine(dict);
    for c in raw.chars() {
        reference.process(Key::Letter(c));
    }
    reference
}

/// 确定性的伪随机数,测试可复现。
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % bound
    }
}

/// 随机编辑的轮数:每次都从头重放整串建参照引擎,代价是 O(轮数 x 长度)。
/// 默认只跑够覆盖全部按键种类与长度档的样本;深跑用 LY_FULL=1 触发,由定时作业负责。
/// 属性本身与轮数无关。
fn edit_rounds() -> (usize, usize) {
    if std::env::var("LY_FULL").is_ok_and(|v| v == "1") {
        (1500, 500)
    } else {
        (120, 40)
    }
}

#[test]
fn incremental_candidates_equal_fresh_ones_under_edits() {
    const KEYS: &str = "nihaoshijierenminzhongguoqtyp";
    let dict = dictionary();
    let mut typing = engine(&dict);
    let mut rng = Lcg(0x5eed);
    let mut checked = 0;
    let (rounds, floor) = edit_rounds();
    for _ in 0..rounds {
        let key = match rng.next(10) {
            0 => Key::Backspace,
            1 => Key::Left,
            2 => Key::Right,
            3 => Key::Delete,
            4 => Key::Home,
            5 => Key::End,
            _ => Key::Letter(KEYS.as_bytes()[rng.next(KEYS.len())] as char),
        };
        typing.process(key);
        let Some(comp) = typing.composition() else {
            continue;
        };
        let raw = comp.raw.clone();
        assert_eq!(digest(&typing), digest(&fresh(&dict, &raw)), "组合 {raw}");
        checked += 1;
    }
    assert!(checked > floor);
}

#[test]
fn incremental_candidates_follow_context_changes() {
    let dict = dictionary();
    let mut typing = engine(&dict);
    typing.set_context("今天");
    for c in "renmin".chars() {
        typing.process(Key::Letter(c));
    }
    let mut reference = engine(&dict);
    reference.set_context("今天");
    for c in "renmin".chars() {
        reference.process(Key::Letter(c));
    }
    assert_eq!(digest(&typing), digest(&reference));
    // 清掉上文后按同一串输入重算,结果必须与无上文时从头键入一致。
    typing.clear_context();
    typing.process(Key::Backspace);
    typing.process(Key::Letter('n'));
    assert_eq!(digest(&typing), digest(&fresh(&dict, "renmin")));
}

#[test]
fn vowel_initials_abbreviate_zero_initial_words() {
    let dict = dictionary();
    let mut typing = engine(&dict);
    for c in "eqh".chars() {
        typing.process(Key::Letter(c));
    }
    let candidates = typing.candidates();
    assert!(
        candidates.iter().any(|text| text == "而且还"),
        "{candidates:?}"
    );
    assert_eq!(digest(&typing), digest(&fresh(&dict, "eqh")));
}

#[test]
fn long_homophone_inputs_publish_words_and_singles_before_deferred_sentences() {
    let mut words = String::from(
        "事实\t90000\tshi'shi\n实施\t80000\tshi'shi\n事实实施\t100000\tshi'shi'shi'shi\n",
    );
    for (i, ch) in "史识时十试诗".chars().enumerate() {
        let freq = 9000 - i;
        words.push_str(&format!(
            "{ch}事\t{freq}\tshi'shi\n{ch}事实\t{freq}\tshi'shi'shi\n"
        ));
    }
    let singles: Vec<_> = ('\u{4e00}'..='\u{4e4f}').collect();
    for (i, ch) in singles.iter().enumerate() {
        words.push_str(&format!("{ch}\t{}\tshi\n", 1000 - i));
    }
    let (dict, bad) = Dictionary::from_text(&words);
    assert_eq!(bad, 0);
    let dict = Arc::new(dict);
    for syllables in 4..=6 {
        let raw = "shi".repeat(syllables);
        let mut engine = fresh(&dict, &raw);
        let cands = engine.candidates_detailed();
        let prefix = cands.iter().position(|cand| !cand.full).unwrap();
        let tail = cands
            .iter()
            .position(|cand| !cand.full && cand.text.chars().count() == 1)
            .unwrap();
        let composed = cands[..prefix]
            .iter()
            .filter(|cand| cand.words.len() > 1 && cand.freq == 0)
            .count();
        assert!((1..=5).contains(&composed), "{raw}: {composed}");
        if syllables == 4 {
            assert_eq!(cands[0].text, "事实实施");
            assert!(cands[0].trusted);
        }
        assert_eq!(tail - prefix, 8);
        assert!(
            cands[prefix..tail]
                .iter()
                .all(|cand| { !cand.full && cand.trusted && cand.text.chars().count() > 1 })
        );
        assert!(cands[prefix..tail].windows(2).all(|pair| {
            pair[0].consume > pair[1].consume
                || pair[0].consume == pair[1].consume && pair[0].score >= pair[1].score
        }));
        // 首轮单字先占 10 个位置,其余单字进入「其他有效候选」,仍然可选。
        assert!(
            cands[tail..]
                .iter()
                .take(10)
                .all(|cand| cand.text.chars().count() == 1 && cand.spans[0].1 > 0)
        );
        // 未入选的组合整句不进入普通翻页列表(蓝图 13.4),只在隐藏名单里。
        assert!(cands[tail..].iter().all(|cand| !cand.full));
        assert!(
            engine
                .hidden_candidates()
                .iter()
                .any(|cand| cand.full && cand.words.len() > 1),
            "{raw}: no hidden composition"
        );
        // 128 条发布上限之外的同音字进入隐藏名单,不能被静默丢弃。
        for ch in &singles {
            let published = cands[tail..]
                .iter()
                .any(|cand| cand.text.starts_with(*ch) && cand.spans == [(0, 3)]);
            let hidden = engine
                .hidden_candidates()
                .iter()
                .any(|cand| cand.text.starts_with(*ch) && cand.spans == [(0, 3)]);
            assert!(published || hidden, "{raw}: {ch}");
        }
        let last = cands[tail..]
            .iter()
            .rev()
            .find(|cand| singles.iter().any(|ch| cand.text.starts_with(*ch)))
            .map(|cand| cand.text.clone())
            .expect("a published single");
        let index = cands.iter().position(|cand| cand.text == last).unwrap();
        engine.set_page_size(5);
        assert!(engine.set_highlight(index));
        assert_eq!(engine.pick_in_page(index % 5), [Event::Commit(last)]);
        assert_eq!(engine.composition().unwrap().raw, raw[3..]);
    }
}

#[test]
fn each_literal_first_syllable_in_an_ambiguous_reading_can_advance() {
    let (dict, bad) = Dictionary::from_text(
        "西\t8000\txi\n细\t10\txi\n先\t9000\txian\n县\t10\txian\n安\t8000\tan\n好\t9000\thao\n",
    );
    assert_eq!(bad, 0);
    let dict = Arc::new(dict);
    for (text, cut) in [("西", 2), ("细", 2), ("先", 4), ("县", 4)] {
        let mut engine = fresh(&dict, "xianhao");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == text && cand.spans == [(0, cut)])
            .unwrap();
        assert_eq!(engine.pick(index), [Event::Commit(text.into())]);
        assert_eq!(engine.composition().unwrap().raw, "xianhao"[cut..]);
    }
}

#[test]
fn common_short_phrases_and_exact_words_stay_on_the_first_page() {
    let (dict, bad) = Dictionary::from_text(&format!("{WORDS}时节\t1000\tshi'jie\n"));
    assert_eq!(bad, 0);
    let dict = Arc::new(dict);
    for (raw, top, alternative) in [
        ("nihao", "你好", "拟好"),
        ("nh", "你好", "拟好"),
        ("nihaoshijie", "你好世界", "你好时节"),
        ("renmin", "人民", "人民"),
    ] {
        let engine = fresh(&dict, raw);
        let cands = engine.candidates_detailed();
        assert_eq!(cands[0].text, top, "{raw}");
        assert!(
            cands
                .iter()
                .take(5)
                .any(|cand| cand.full && cand.text == alternative),
            "{raw}: {:?}",
            engine.candidates()
        );
    }
}

#[test]
fn contextual_typos_and_boundary_swaps_reach_dictionary_sentences() {
    let (dict, bad) = Dictionary::from_text(
        "见\t100\tjian\n件\t90\tjian\n间\t80\tjian\n今\t9000\tjin\n\
         今天\t8000\tjin'tian\n好累\t5000\thao'lei\n我\t9000\two\n明天\t8000\tming'tian\n\
         上午\t9000\tshang'wu\n吧\t5000\tba\n我们\t9000\two'men\n打游戏\t8000\tda'you'xi\n\
         打游\t8000\tda'you\n帮我\t8000\tbang'wo\n方案\t6000\tfang'an\n快递\t9000\tkuai'di\n",
    );
    assert_eq!(bad, 0);
    let dict = Arc::new(dict);
    for (raw, expected, key, spans) in [
        (
            "jiantianhaolei",
            "今天好累",
            "jin'tian'hao'lei",
            &[(0, 4), (4, 8), (8, 11), (11, 14)][..],
        ),
        (
            "womintianhsnagwu",
            "我明天上午",
            "wo'ming'tian'shang'wu",
            &[(0, 2), (2, 5), (5, 9), (9, 14), (14, 16)],
        ),
        ("dayoxui", "打游戏", "da'you'xi", &[(0, 2), (2, 5), (5, 7)]),
        (
            "wmdayoxui",
            "我们打游戏",
            "w'm'da'you'xi",
            &[(0, 1), (1, 2), (2, 4), (4, 7), (7, 9)],
        ),
        ("banwg", "帮我", "bang'w", &[(0, 4), (4, 5)]),
        ("fnagan", "方案", "fang'an", &[(0, 4), (4, 6)]),
        ("kuiadi", "快递", "kuai'di", &[(0, 4), (4, 6)]),
        ("ab", "吧", "ba", &[(0, 2)]),
    ] {
        let mut engine = Engine::new(
            Arc::clone(&dict),
            Config {
                fuzzy: lueying_dict::Fuzzy::off(),
                ..Config::default()
            },
        );
        for ch in raw.chars() {
            engine.process(Key::Letter(ch));
        }
        let candidate = engine
            .candidates_detailed()
            .iter()
            .find(|c| c.full && c.text == expected && c.correction)
            .unwrap_or_else(|| panic!("{raw} 缺少 {expected}"));
        assert_eq!(candidate.spans, spans, "{raw}");
        assert_eq!(candidate.learn_key.as_deref(), Some(key), "{raw}");
    }
    for (raw, expected) in [
        ("jian", "见"),
        ("jintianhaolei", "今天好累"),
        ("womingtian", "我明天"),
        ("dayouxi", "打游戏"),
        ("bangwo", "帮我"),
    ] {
        let engine = fresh(&dict, raw);
        let first = &engine.candidates_detailed()[0];
        assert_eq!(first.text, expected, "{raw}");
        assert!(!first.correction, "{raw}");
    }
    let engine = fresh(&dict, "dayoxui");
    assert!(!engine.candidates_detailed().iter().any(|cand| {
        cand.text == "打游" && cand.spans == [(0, 2), (2, 5)] && cand.correction
    }));
}

#[test]
fn conditional_columns_match_cold_decode_with_changing_right_context() {
    let Some((dict, gram)) = crate::phase0_tests::common::real_assets() else {
        return;
    };
    let make = || Engine::new(dict.clone(), Config::default()).with_gram(gram.clone());
    let mut warm = make();
    for (i, ch) in "zenmeban".chars().enumerate() {
        warm.process(Key::Letter(ch));
        let context = crate::SurroundingContext {
            left: crate::ContextSide::Known("你说".into()),
            right: match i % 4 {
                0 => crate::ContextSide::Unknown,
                1 => crate::ContextSide::Known(String::new()),
                2 => crate::ContextSide::Known("。".into()),
                _ => crate::ContextSide::Known("才好".into()),
            },
            epoch: 1,
            sequence: (i + 1) as _,
            ..Default::default()
        };
        warm.set_surrounding_context(context.clone());
        let mut cold = make();
        cold.set_surrounding_context(context);
        cold.comp = warm.comp.clone();
        cold.recompute();
        assert_eq!(digest(&warm), digest(&cold), "prefix {}", i + 1);
    }
}
