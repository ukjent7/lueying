//! 产品按键翻译与键入回放:主程序、共享语料基准、pool-dump 与 `ui-order-eval` 示例共用。
//!
//! 翻译规则与产品回放口(`lueying-cli` 的按键脚本解析)一致:字母按小写进
//! `Key::Letter`,数字进 `Key::Digit`,隔音符与 ASCII 标点进 `Key::Punct`。
//! 基准曾手写一份,把 `'` 发成 `Key::Letter('\'')`,于是走组句上屏而不是隔音;
//! 现在只剩这一份,`property_tests` 逐字符对照产品规则。

use lueying_core::{Engine, Key};
use lueying_render::panel::{self, Estimate, Measure, Metrics};

/// 逐段选词的上限,足够覆盖语料里最长的句子。
pub(crate) const MAX_PICKS: usize = 16;

/// 与 `rime-schema-compare` 对齐的同义写法归一化。
fn normalize_char(c: char) -> char {
    match c {
        '她' | '它' => '他',
        '地' | '得' => '的',
        _ => c,
    }
}

pub(crate) fn normalize(text: &str) -> String {
    text.chars().map(normalize_char).collect()
}

/// 期望已归一化时逐字比较,避免给每条候选分配一个 String。
pub(crate) fn matches_normalized(candidate: &str, expected: &str) -> bool {
    candidate.chars().map(normalize_char).eq(expected.chars())
}

/// 计入准确率的候选文本(跳过快捷项与非学习项);不分配 Vec,热路径直接用。
pub(crate) fn scored(engine: &Engine) -> impl Iterator<Item = &str> {
    engine
        .candidates_detailed()
        .iter()
        .filter(|cand| !cand.no_learn && !cand.quick)
        .map(|cand| cand.text.as_str())
}

/// 准确率只统计中文候选:表情、符号与英文直通项不占前五名额。
pub(crate) fn eval_texts(engine: &Engine) -> Vec<&str> {
    scored(engine).collect()
}

/// 百分比;分母为 0 时给 0。
pub(crate) fn percent(part: usize, total: usize) -> f64 {
    100.0 * part as f64 / total.max(1) as f64
}

/// 一份语料的准确率计数:P@1/P@5 的汇总口径只留这一份。
#[derive(Clone, Copy, Default)]
pub(crate) struct Score {
    pub(crate) total: usize,
    pub(crate) top1: usize,
    pub(crate) top5: usize,
}

impl Score {
    /// `rank < 0` 视为不在候选里。
    pub(crate) fn add(&mut self, rank: i64) {
        self.total += 1;
        self.top1 += usize::from(rank == 0);
        self.top5 += usize::from((0..5).contains(&rank));
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.total += other.total;
        self.top1 += other.top1;
        self.top5 += other.top5;
    }

    pub(crate) fn top1_rate(self) -> f64 {
        percent(self.top1, self.total)
    }

    pub(crate) fn top5_rate(self) -> f64 {
        percent(self.top5, self.total)
    }
}

/// p50/p95/p99 三元组;排序一次。
pub(crate) fn triptych(values: &[f64]) -> (f64, f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let at = |p: f64| sorted[((p / 100.0) * (sorted.len() - 1) as f64).round() as usize];
    (at(50.0), at(95.0), at(99.0))
}

/// 一个字符对应的产品按键。
pub(crate) fn key_of(c: char) -> Key {
    match c {
        'A'..='Z' => Key::Letter(c.to_ascii_lowercase()),
        '0'..='9' => Key::Digit(c as u8 - b'0'),
        ';' | '\'' | ',' | '.' | '/' | '`' => Key::Punct(c),
        c => Key::Letter(c),
    }
}

/// 逐字符键入,不加 Esc、不动上文。
pub(crate) fn type_input(engine: &mut Engine, input: &str) {
    for c in input.chars() {
        engine.process(key_of(c));
    }
}

/// 空上文也走 `set_context("")`:保留未完成的误选记录(只有切焦点才清)。
pub(crate) fn enter_context(engine: &mut Engine, context: &str) {
    engine.process(Key::Esc);
    engine.set_context(context);
}

/// 空上文走 `clear_context()`:模拟换输入框,不沿用上一句的误选记录。
pub(crate) fn enter_context_fresh(engine: &mut Engine, context: &str) {
    engine.process(Key::Esc);
    if context.is_empty() {
        engine.clear_context();
    } else {
        engine.set_context(context);
    }
}

/// 设上文后逐字符键入。
pub(crate) fn type_with_context(engine: &mut Engine, context: &str, input: &str) {
    enter_context(engine, context);
    type_input(engine, input);
}

/// 换输入框语义的完整回放:清/设上文后逐字符键入。
pub(crate) fn type_fresh(engine: &mut Engine, context: &str, input: &str) {
    enter_context_fresh(engine, context);
    type_input(engine, input);
}

/// 归一化后的 `candidate` 是 `rest` 的前缀时返回吃掉的字节数。
///
/// 逐字比较,不给每条候选分配归一化字符串;归一化只做一字换一字,字节数与
/// `normalize(candidate).len()` 相同,所以返回值可以直接切 `rest`。
fn prefix_len(candidate: &str, rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices();
    let mut span = 0;
    for c in candidate.chars() {
        let (at, r) = chars.next()?;
        if normalize_char(c) != r {
            return None;
        }
        span = at + r.len_utf8();
    }
    Some(span)
}

/// 本次选词:能接上剩余文字的最长候选,同长取下标最小。返回 `(下标, 吃掉字节数)`。
pub(crate) fn longest_prefix(engine: &Engine, rest: &str) -> Option<(usize, usize)> {
    longest_prefix_where(engine, rest, |_| true)
}

/// 同上,但只考虑 `keep` 允许的下标(动作候选等不参与选词)。
pub(crate) fn longest_prefix_where(
    engine: &Engine,
    rest: &str,
    keep: impl Fn(usize) -> bool,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None;
    for (at, text) in engine.candidates().iter().enumerate() {
        if !keep(at) {
            continue;
        }
        let Some(span) = prefix_len(text, rest).filter(|&span| span > 0) else {
            continue;
        };
        let count = text.chars().count();
        if best.is_none_or(|(_, longest, _)| count > longest) {
            best = Some((at, count, span));
        }
    }
    best.map(|(at, _, span)| (at, span))
}

/// 固定条按当前候选自然宽度能放几条(1..=9),与产品 UI 的 `strip_capacity` 同口径。
pub(crate) fn strip_page_size(engine: &Engine) -> usize {
    let metrics = Metrics::standard();
    let estimate = Estimate;
    panel::strip_capacity(
        engine
            .candidates()
            .iter()
            .map(|text| estimate.width(text, metrics.text)),
        &metrics,
    )
    .max(1)
}

/// 每页条数的取法:引擎固定页大小,或按候选条宽度实时重算。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageSize {
    /// 竖排/引擎内部模拟:沿用 `engine.page_size()`。
    Fixed,
    /// 产品横排固定条:每次选词前按当前候选截断后的宽度重算 1..=9 条。
    Strip,
}

/// 模拟用户把句子打出来的成本:选词与翻页次数;打不出来时选词次数为 -1。
pub(crate) fn input_cost(engine: &mut Engine, expected: &str, page: PageSize) -> (i64, i64) {
    let mut rest = expected.to_string();
    let (mut picks, mut pages) = (0, 0);
    for _ in 0..MAX_PICKS {
        let size = match page {
            PageSize::Fixed => engine.page_size(),
            PageSize::Strip => {
                let size = strip_page_size(engine);
                engine.set_page_size(size);
                size
            }
        };
        let Some((at, span)) = longest_prefix(engine, &rest) else {
            return (-1, pages);
        };
        for _ in 0..at / size {
            engine.process(Key::PageDown);
        }
        pages += (at / size) as i64;
        let Ok(digit) = u8::try_from(at % size + 1) else {
            return (-1, pages);
        };
        engine.process(Key::Digit(digit));
        picks += 1;
        rest.drain(..span);
        if rest.is_empty() {
            return (picks, pages);
        }
        if engine.composition().is_none() {
            return (-1, pages);
        }
    }
    (-1, pages)
}
