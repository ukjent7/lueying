//! 音节切分的结构不变量(有界穷举)。
//!
//! `channel::first_path` 是「回删粒度」「学习键归一化」与 `canonical_bounds` 共用的
//! 切分器:它从位置 0 贪心走音节图,**走不动就 `pos += 1` 静默跳过**。跳过的字节
//! 不进任何音节区间,于是:
//!
//!   * `Expansion::identity` 拼出的学习键直接丢掉这些字节 —— `shangu`(山谷)的
//!     学习键与 `shang` 相同,两个不同输入共用一条用户词记录;
//!   * 回删粒度把 `u` 当成不可删的尾巴;
//!   * `canonical_bounds` 缺一个边界,该位置上的简拼不给学习加分。
//!
//! 根因是**贪心无回溯**:`an|gu` 能切,但 `ang` 更长,取了 `ang` 之后 `u` 起不了
//! 音节,于是被跳过。这里把「能拼出来的串必须被完整覆盖」写成不变量,并对
//! **全部两音节拼接**(410 × 410 = 168,100) 做穷举 —— 有限域内无反例即定理成立,
//! 反例直接是最短串。
//!
//! 现状:域内 1,554 处反例(0.92%),全部是同一类。下面用棘轮表钉住:数量或样本
//! 一变,测试就失败 —— 修好一处会变少(提示删样本),新增一处会变多(提示回归)。

use std::collections::BTreeSet;

use lueying_dict::syllables::SYLLABLES;

use crate::channel::first_path;

/// 域内已知反例总数(两音节全组合,410 × 410)。
///
/// 历史:贪心无回溯时是 **1,554**(0.92%),全部是「取更长音节 → 下一个音节的头
/// 被吞」。加了可达性回溯后归零。这个 0 是棘轮:再出现任何一处都会让测试失败。
const KNOWN_GAPS: usize = 0;

/// 曾经的反例,现在是回归样本:必须仍然被完整覆盖。
const KNOWN_GAP_SAMPLES: &[&str] = &[
    "shangu", "angu", "zhuni", "biei", "xiai", "ani", "eru", "jiaou",
];

/// 没被任何音节区间覆盖、且不是隔音符的字节位置。
fn holes(raw: &str, spans: &[(usize, usize)]) -> Vec<usize> {
    let mut hit = vec![false; raw.len()];
    for &(start, end) in spans {
        for slot in hit.iter_mut().take(end.min(raw.len())).skip(start) {
            *slot = true;
        }
    }
    raw.bytes()
        .enumerate()
        .filter(|(at, byte)| !hit[*at] && *byte != b'\'')
        .map(|(at, _)| at)
        .collect()
}

/// 区间必须严格递增、互不重叠、落在串内。
fn spans_are_ordered(raw: &str, spans: &[(usize, usize)]) -> bool {
    let mut at = 0;
    for &(start, end) in spans {
        if start < at || start >= end || end > raw.len() {
            return false;
        }
        at = end;
    }
    true
}

/// 全部两音节拼接必须被完整覆盖 —— 当前有 1,554 处例外,用棘轮钉住。
#[test]
fn every_two_syllable_spelling_is_fully_covered() {
    let mut gaps: BTreeSet<String> = BTreeSet::new();
    for first in SYLLABLES {
        for second in SYLLABLES {
            let raw = format!("{first}{second}");
            let spans = first_path(&raw);
            if !spans_are_ordered(&raw, &spans) {
                gaps.insert(raw.clone());
                continue;
            }
            if !holes(&raw, &spans).is_empty() {
                gaps.insert(raw);
            }
        }
    }
    let total = SYLLABLES.len() * SYLLABLES.len();
    assert_eq!(
        gaps.len(),
        KNOWN_GAPS,
        "两音节域内反例数从 {KNOWN_GAPS} 变成 {}(域大小 {total})",
        gaps.len()
    );
    for sample in KNOWN_GAP_SAMPLES {
        assert!(
            !gaps.contains(*sample),
            "回归:{sample} 又开始漏字节了"
        );
    }
    // 反例必须是「两段都合法、只是贪心选错」,不是生成器造出来的怪串。
    for raw in &gaps {
        let split = SYLLABLES.iter().find_map(|first| {
            raw.strip_prefix(*first)
                .filter(|rest| SYLLABLES.contains(rest))
                .map(|rest| (*first, rest))
        });
        assert!(split.is_some(), "{raw} 不是两音节拼接,生成器有 bug");
    }
}

/// 隔音符本身不是缺口,但**音节内部**不许出现缺口。
#[test]
fn apostrophes_are_not_holes() {
    for raw in ["xi'an", "chang'an", "'ni", "ni'", "nv'li", "lve'qu"] {
        let spans = first_path(raw);
        assert!(spans_are_ordered(raw, &spans), "{raw} 区间乱序:{spans:?}");
        assert!(holes(raw, &spans).is_empty(), "{raw} 漏字节:{spans:?}");
    }
}

/// 显式回归:ü 的两种写法(`v` 与 `ue`)都要能整串切出来。
///
/// 词库与学习键统一写 `v`,但用户习惯打 `lue`/`nue`。两种写法必须落到同一个
/// 音节,否则「策略 celue」「虐 nue」这类词整串无候选。
#[test]
fn u_diaeresis_alias_spellings_are_covered() {
    let mut bad = Vec::new();
    for raw in ["lve", "lue", "nve", "nue", "celve", "celue", "lvelve", "nvelue"] {
        let spans = first_path(raw);
        let missing = holes(raw, &spans);
        if !missing.is_empty() {
            bad.push(format!("{raw} → {spans:?} 漏 {missing:?}"));
        }
    }
    assert_eq!(bad, Vec::<String>::new(), "ü 别名有缺口:{bad:#?}");
}

/// 学习键不再丢掉被吞的字节:两个不同输入不许算出同一个键。
///
/// 这是上面那条覆盖性不变量的**后果**断言。修复前 `shangu` 被切成 `shang`,
/// 与 `shang` 同键,两个不同输入共用一条用户词记录。
#[test]
fn learning_key_covers_every_typed_byte() {
    let key = |raw: &str| {
        first_path(raw)
            .iter()
            .map(|&(start, end)| &raw[start..end])
            .collect::<Vec<_>>()
            .join("'")
    };
    for (raw, want) in [
        ("shangu", "shan'gu"),
        ("angu", "an'gu"),
        ("zhuni", "zhu'ni"),
        ("biei", "bi'ei"),
        ("nihaoma", "ni'hao'ma"),
        ("chang'an", "chang'an"),
    ] {
        assert_eq!(key(raw), want, "{raw} 的学习键不对");
    }
    assert_ne!(
        key("shangu"),
        key("shang"),
        "两个不同输入不许共用学习键"
    );
}
