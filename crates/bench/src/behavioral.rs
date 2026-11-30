//! CheckList 风格的 INV/DIR 行为测试。
//!
//! INV 不查“答案对不对”，只查同一个输入在重复、翻页往返、重新进入后顺序不变；
//! DIR 查“输入更完整/上下文更明确”时，正确项的方向不能反着走。

use std::sync::Arc;

use lueying_core::{Config, Engine, Key};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;

use crate::bench;
use crate::builtins;

fn engine(dict: &Arc<Dictionary>, gram: Option<&Arc<Gram>>) -> Engine {
    let mut engine = Engine::new(Arc::clone(dict), Config::default()).with_modules(builtins());
    if let Some(gram) = gram {
        engine = engine.with_gram(Arc::clone(gram));
    }
    engine.set_learning(false);
    engine
}

fn type_input(engine: &mut Engine, input: &str) {
    engine.process(Key::Esc);
    engine.clear_context();
    for c in input.chars() {
        engine.process(Key::Letter(c));
    }
}

fn rank(engine: &Engine, expected: &str) -> Option<usize> {
    let expected = bench::normalize(expected);
    engine
        .candidates()
        .iter()
        .position(|text| bench::matches_normalized(text, &expected))
}

fn same(left: &[String], right: &[String]) -> bool {
    left == right
}

fn inv_pair(report: &mut String, dict: &Arc<Dictionary>, gram: Option<&Arc<Gram>>) -> usize {
    let mut failures = 0;
    let input = "shijian";

    let mut first = engine(dict, gram);
    type_input(&mut first, input);
    let first_cands = first.candidates();

    let mut second = engine(dict, gram);
    type_input(&mut second, input);
    let repeat = same(&first_cands, &second.candidates());
    report.push_str(&format!(
        "| INV | 同一输入冷启动重复 | {} | 候选顺序逐项相同 |\n",
        if repeat { "PASS" } else { "FAIL" }
    ));
    failures += usize::from(!repeat);

    let before = first.candidates();
    first.process(Key::PageDown);
    first.process(Key::PageUp);
    let roundtrip = same(&before, &first.candidates());
    report.push_str(&format!(
        "| INV | PageDown/PageUp 往返 | {} | 翻页不重排候选 |\n",
        if roundtrip { "PASS" } else { "FAIL" }
    ));
    failures += usize::from(!roundtrip);

    failures
}

fn dir_prefix(
    report: &mut String,
    dict: &Arc<Dictionary>,
    gram: Option<&Arc<Gram>>,
    short: &str,
    full: &str,
    expected: &str,
) -> usize {
    let mut before = engine(dict, gram);
    type_input(&mut before, short);
    let short_rank = rank(&before, expected);
    let mut after = engine(dict, gram);
    type_input(&mut after, full);
    let full_rank = rank(&after, expected);
    let ok = full_rank.is_some_and(|new| short_rank.is_none_or(|old| new <= old));
    report.push_str(&format!(
        "| DIR | {short} → {full}（{expected}） | {} | rank {} → {} |\n",
        if ok { "PASS" } else { "FAIL" },
        short_rank.map_or("不在候选".to_string(), |at| (at + 1).to_string()),
        full_rank.map_or("不在候选".to_string(), |at| (at + 1).to_string())
    ));
    usize::from(!ok)
}

fn dir_context(
    report: &mut String,
    dict: &Arc<Dictionary>,
    gram: Option<&Arc<Gram>>,
    input: &str,
    expected: &str,
    context: &str,
) -> usize {
    let mut plain = engine(dict, gram);
    type_input(&mut plain, input);
    let before = rank(&plain, expected);
    let mut hinted = engine(dict, gram);
    hinted.process(Key::Esc);
    hinted.clear_context();
    hinted.set_context(context);
    for c in input.chars() {
        hinted.process(Key::Letter(c));
    }
    let after = rank(&hinted, expected);
    let ok = after.is_some_and(|new| before.is_none_or(|old| new < old));
    report.push_str(&format!(
        "| DIR | 上文帮助「{expected}」 | {} | rank {} → {} |\n",
        if ok { "PASS" } else { "FAIL" },
        before.map_or("不在候选".to_string(), |at| (at + 1).to_string()),
        after.map_or("不在候选".to_string(), |at| (at + 1).to_string())
    ));
    usize::from(!ok)
}

/// 返回失败数；报告追加到 E2E Markdown。
pub(crate) fn run(report: &mut String, dict: &Arc<Dictionary>, gram: Option<&Arc<Gram>>) -> usize {
    report.push_str(
        "\n## CheckList INV/DIR\n\n\
         | 类型 | 用例 | 结果 | 说明 |\n\
         |---|---|---|---|\n",
    );
    let mut failures = inv_pair(report, dict, gram);
    for (short, full, expected) in [
        ("ni", "nihao", "你好"),
        ("tian", "tianqi", "天气"),
        ("zhong", "zhongguo", "中国"),
    ] {
        failures += dir_prefix(report, dict, gram, short, full, expected);
    }
    if gram.is_some() {
        failures += dir_context(report, dict, gram, "shishi", "事实", "这是一个不争的");
        failures += dir_context(report, dict, gram, "gongshi", "公式", "这个数学");
    } else {
        report.push_str(
            "| DIR | 上文帮助「事实」 | SKIP | 需要搭配表，不在无模型模式判红 |\n\
             | DIR | 上文帮助「公式」 | SKIP | 需要搭配表，不在无模型模式判红 |\n",
        );
    }
    // 一个反例只用于报告，不进失败数：上下文并不总会帮忙，产品不能假装它总帮。
    let mut plain = engine(dict, gram);
    type_input(&mut plain, "gongshi");
    let plain_rank = rank(&plain, "公司");
    let mut hinted = engine(dict, gram);
    hinted.set_context("他在一家互联网");
    type_input(&mut hinted, "gongshi");
    let hinted_rank = rank(&hinted, "公司");
    report.push_str(&format!(
        "| DIR | 上下文反例：公司 | 诊断 | rank {} → {}（不判红） |\n",
        plain_rank.map_or("不在候选".to_string(), |at| (at + 1).to_string()),
        hinted_rank.map_or("不在候选".to_string(), |at| (at + 1).to_string())
    ));
    failures
}
