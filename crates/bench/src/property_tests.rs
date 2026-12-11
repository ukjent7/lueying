//! 把基准自己的历史修复写成可随机复现的属性用例。
//!
//! 每条只依赖公开输入(按键、词典、候选标记),失败时打印输入,方便收缩到最短反例:
//!
//! 1. 按键翻译必须与产品回放口一致(隔音符曾发成 `Key::Letter('\'')`,改走组句上屏)。
//! 2. 25M 停顿的 `None` 是「已在首位」,不是「没有决定」(0b3007d4)。
//! 3. KySS 成本按候选条宽度自适应页大小,固定 5 条会低估翻页(f7ec7982)。
//! 4. 句级摘要只换顺序,不丢候选;候选仍可选(ecdd4662)。
//! 5. 热路径单遍排名与 `rank_of`/`eval_texts` 逐条一致(合并分配时的等价性)。

use std::sync::Arc;

use lueying_core::{Engine, Fuzzy};
use lueying_dict::Dictionary;
use lueying_render::panel::{self, Estimate, Measure, Metrics};

use crate::bench;
use crate::rerank::settled_top;
use crate::shared;
use crate::typing::{self, PageSize};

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

fn fresh_with(build: impl FnOnce(Engine) -> Engine) -> Engine {
    let mut engine = bench::make_engine(&Arc::new(Dictionary::builtin()), &None, Fuzzy::auto());
    engine.set_learning(false);
    build(engine)
}

fn fresh() -> Engine {
    fresh_with(|engine| engine)
}

fn typed(engine: &mut Engine, input: &str) {
    typing::type_input(engine, input);
}

/// 产品回放口的按键规则(见 `crates/cli/src/replay.rs` 的 `parse_line`)。
///
/// 测试里独立写一遍:实现若再手抄一份走偏,这里会先红。
fn product_key(c: char) -> Option<lueying_core::Key> {
    use lueying_core::Key;
    Some(match c {
        'a'..='z' => Key::Letter(c),
        'A'..='Z' => Key::Letter(c.to_ascii_lowercase()),
        '0'..='9' => Key::Digit(c as u8 - b'0'),
        ';' | '\'' | ',' | '.' | '/' | '`' => Key::Punct(c),
        _ => return None,
    })
}

#[test]
fn key_translation_matches_product_rule() {
    // 每个 ASCII 字母/数字/标点都对上产品规则;其余字符不在产品脚本语法里。
    for code in 0u8..=127 {
        let c = code as char;
        match product_key(c) {
            Some(want) => assert_eq!(typing::key_of(c), want, "{c:?}"),
            None => assert_eq!(
                typing::key_of(c),
                lueying_core::Key::Letter(c),
                "非脚本字符仍按字母直通: {c:?}"
            ),
        }
    }
    // 大小写同键、数字是数字键、隔音符是标点键。
    assert_eq!(typing::key_of('A'), typing::key_of('a'));
    assert_eq!(typing::key_of('7'), lueying_core::Key::Digit(7));
    assert_eq!(typing::key_of('\''), lueying_core::Key::Punct('\''));
    // 随机串逐字符对照,顺序也不能换。
    let mut rng = Rng(0x5eed);
    let alphabet: Vec<char> = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789'.,;"
        .chars()
        .collect();
    for _ in 0..200 {
        let input: String = (0..rng.below(12))
            .map(|_| alphabet[rng.below(alphabet.len())])
            .collect();
        let translated: Vec<lueying_core::Key> = input.chars().map(typing::key_of).collect();
        let product: Vec<lueying_core::Key> = input.chars().filter_map(product_key).collect();
        assert_eq!(translated, product, "{input:?}");
    }
}

#[test]
fn apostrophe_is_a_separator_not_a_letter() {
    // 隔音符进组合,不出上屏;候选里能给出「西安」。
    let mut engine = fresh();
    typed(&mut engine, "xi'an");
    assert_eq!(
        engine.composition().map(|comp| comp.raw.clone()),
        Some("xi'an".to_string())
    );
    assert!(
        typing::eval_texts(&engine).contains(&"西安"),
        "{:?}",
        engine.candidates()
    );
    // 旧写法(把所有字符都当字母)在同一个位置会走组句上屏,这正是被修掉的错误。
    let mut buggy = fresh();
    for c in "xi'an".chars() {
        buggy.process(lueying_core::Key::Letter(c));
    }
    assert_ne!(
        buggy.composition().map(|comp| comp.raw.clone()),
        Some("xi'an".to_string()),
        "旧翻译不再被当作隔音"
    );
    // 大写按产品折成小写,候选与全小写一致。
    let mut upper = fresh();
    typed(&mut upper, "XIAN");
    let mut lower = fresh();
    typed(&mut lower, "xian");
    assert_eq!(upper.candidates(), lower.candidates());
}

/// 产品回放口对同一段脚本给出同样的组合与「不上屏」结论;只对拼音串有意义。
#[cfg(feature = "product-e2e")]
#[test]
fn replay_agrees_on_apostrophe_script() {
    use lueying_cli::ReplayArgs;
    let temp = crate::harness::Temp::new("replay-keys");
    let script = temp.root.join("keys.txt");
    std::fs::write(&script, "xi'an\n").expect("写脚本");
    let args = ReplayArgs {
        script: Some(script),
        // 不给宿主配置留机会:固定读一个不存在的文件,触发表为空。
        config: Some(temp.root.join("missing.toml")),
        triggers: Vec::new(),
    };
    let out = lueying_cli::replay::replay_with(&args, None).expect("回放");
    assert!(out.contains("组合 xi'an"), "{out}");
    assert!(!out.contains("上屏"), "隔音符不应触发上屏:{out}");
}

#[test]
fn settled_promote_none_means_already_top() {
    // None 是「已在首位」:最终首选就是第一条,不能当成失败。
    let texts: Vec<String> = ["是", "四", "事"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(settled_top(&texts, None), Some("是"));
    assert_eq!(settled_top(&texts, Some(2)), Some("事"));
    assert_eq!(settled_top(&[], None), None);
    // 随机长度与下标:越界只能返回 None,不能 panic 或回落到首位。
    let mut rng = Rng(0x0b30_07d4);
    for _ in 0..200 {
        let len = rng.below(8);
        let texts: Vec<String> = (0..len).map(|at| format!("词{at}")).collect();
        let promote = (rng.below(10) < 2).then(|| rng.below(10));
        let top = settled_top(&texts, promote);
        let want = promote.unwrap_or(0);
        assert_eq!(top.is_some(), want < len, "{texts:?} {promote:?}");
        if let Some(top) = top {
            assert_eq!(top, texts[want].as_str());
        }
    }
}

#[test]
fn adaptive_strip_page_size_tracks_candidates() {
    let cases = [
        "nihao",
        "jintiantianqihenhao",
        "zhrmghg",
        "gaodewohaihuaiyishibushizijidacuoguanjiancile",
        "womendejintiantianqizhenbucuo",
    ];
    let mut narrower = 0;
    for input in cases {
        let mut engine = fresh();
        typed(&mut engine, input);
        let page = typing::strip_page_size(&engine);
        // 与 UI 同一条公式:宽度算出来的条数,1..=9,且不超过候选总数下限。
        let metrics = Metrics::standard();
        let estimate = Estimate;
        let want = panel::strip_capacity(
            engine
                .candidates()
                .iter()
                .map(|text| estimate.width(text, metrics.text)),
            &metrics,
        )
        .max(1);
        assert_eq!(page, want, "{input}");
        assert!((1..=9).contains(&page), "{input} → {page}");
        if page < 5 {
            narrower += 1;
        }
        // 第 4 条候选:固定 5 条一页不用翻页;自适应条数更少时必须翻页。
        let Some(gold) = engine.candidates().get(3).cloned() else {
            continue;
        };
        if gold.chars().count() < 2 {
            continue;
        }
        let fixed = typing::input_cost(&mut engine, &gold, PageSize::Fixed);
        let mut strip_engine = fresh();
        typed(&mut strip_engine, input);
        let strip = typing::input_cost(&mut strip_engine, &gold, PageSize::Strip);
        assert!(
            fixed.0 >= 0 && strip.0 >= 0,
            "{input} {gold}: {fixed:?} {strip:?}"
        );
        assert!(strip.1 >= fixed.1, "{input} {gold}: {strip:?} < {fixed:?}");
        if page < 4 {
            assert!(
                strip.1 > fixed.1,
                "{input} {gold} 条/页={page}: {strip:?} {fixed:?}"
            );
        }
    }
    // 长句的首屏一定装不下 5 条——固定 5 条就是低估翻页的那条历史 bug。
    assert!(narrower >= 3, "长句里至少半数应按更窄的条数分页");
}

#[test]
fn sentence_summary_only_reorders() {
    let cases = [
        "jintiantianqihenhao",
        "womendejintiantianqi",
        "zhrmghg",
        "nihaoma",
    ];
    let window = panel::GRID_MAX;
    for input in cases {
        let mut plain = fresh();
        typed(&mut plain, input);
        let mut summarized = fresh_with(|engine| engine.with_sentence_summary(window));
        typed(&mut summarized, input);
        // 只换顺序:候选(含快捷项过滤后的文本)多重集必须一致。
        let mut before: Vec<&str> = typing::eval_texts(&plain);
        let mut after: Vec<&str> = typing::eval_texts(&summarized);
        before.sort_unstable();
        after.sort_unstable();
        assert_eq!(before, after, "{input}");
        // 首屏不重复同一句族:同一条候选文本最多出现一次。
        // 生效窗口是 `min(设置值, 页大小)`,与核心的 `arrange` 同口径。
        let all = summarized.candidates();
        let effective = window.min(summarized.page_size());
        let first: Vec<&str> = all.iter().take(effective).map(String::as_str).collect();
        let mut unique = first.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), first.len(), "{input}: {first:?}");
        // 推迟的候选只是排在后面,不是被删掉:按新位置仍能一次选中。
        let gold = {
            let texts = typing::eval_texts(&summarized);
            texts
                .first()
                .map(|text| (*text).to_string())
                .unwrap_or_default()
        };
        assert!(!gold.is_empty(), "{input}");
        let (picks, _) = typing::input_cost(&mut summarized, &gold, PageSize::Strip);
        assert_eq!(picks, 1, "{input}: {gold} 应一次选中");
    }
}

/// 固定输入的场景与套件必须全部 PASS:它们是 CLI 契约,重构后跑一遍最省事。
#[test]
fn fixed_input_suites_pass() {
    let dict = Arc::new(Dictionary::builtin());
    let mut failures = Vec::new();
    for scenario in crate::scenarios::scenarios() {
        if let Err(error) = crate::run_scenario(&scenario, &dict) {
            failures.push(format!("{}: {error}", scenario.name));
        }
    }
    let mut report = String::new();
    for (name, count) in [
        ("核心输入补齐", crate::features::run(&mut report)),
        ("第一批扩展", crate::extensions::run(&mut report)),
        ("候选窗", crate::ui::run(&mut report)),
        ("用户词库", crate::user_dict::run(&mut report)),
        ("快捷输入", crate::quick::run(&mut report)),
        ("邮箱与网址", crate::address::run(&mut report)),
        ("功能模块", crate::modules::run(&mut report)),
        ("动作候选", crate::actions::run(&mut report)),
        ("渲染", crate::render::run(&mut report)),
        ("设置页", crate::settings::run(&mut report)),
        ("打字记录", crate::typing_log::run(&mut report)),
    ] {
        if count > 0 {
            failures.push(format!("{name}: {count} 项未通过"));
        }
    }
    assert!(
        failures.is_empty(),
        "固定输入套件失败:\n{}\n{}",
        failures.join("\n"),
        report
    );
}

#[test]
fn ranks_matches_rank_helpers() {
    // 热路径把三趟遍历合成一趟;结果必须与独立实现逐字段一致。
    let cases = ["nihao", "xian", "shi", "jintiantianqi", "toufa", "women"];
    for input in cases {
        let mut engine = fresh();
        typed(&mut engine, input);
        for expected in ["你好", "西安", "是", "今天天气", "头发", "我们", "不存在"]
        {
            let (rank, strict, top1) = shared::ranks(&engine, expected);
            let gold = bench::normalize(expected);
            assert_eq!(rank, shared::rank_of(&engine, &gold), "{input} {expected}");
            let want_strict = typing::eval_texts(&engine)
                .iter()
                .position(|text| *text == expected)
                .map_or(-1, |at| at as i64);
            assert_eq!(strict, want_strict, "{input} {expected}");
            let want_top = typing::eval_texts(&engine)
                .first()
                .copied()
                .unwrap_or("")
                .to_string();
            assert_eq!(top1, want_top, "{input} {expected}");
        }
    }
}
