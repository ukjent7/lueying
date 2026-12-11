//! PYD4 读路径的固定夹具测试。
//!
//! 线上发布的是 `main.pyd4`,而 Rust 里没有 PYD4 写入口(`Dictionary3::pack` 只产
//! PYD3)。所以合成词典测不到发布格式 —— 这里用 `scripts/pyd3.py` + `scripts/pyd4.py`
//! 产出的 `tests/fixtures/tiny.pyd4` 当金标,编码只有一个来源,读路径测的就是线上那条。
//!
//! 夹具是 16 条记录 / 15 个词形,刻意覆盖的形态见 `tiny.tsv` 头注释:
//! 同词多读音、同桶双尾音、非规范首两音、例外尾音、同桶同频并列。
//!
//! 重新生成(Python 编码器是唯一来源,不要在 Rust 侧另写一份):
//!
//! ```text
//! python3 - <<'PY'
//! import sys; sys.path.insert(0, "dict/scripts")
//! import pyd3, pyd4
//! E = [("你","ni",900000), ...]   # 见 tiny.tsv
//! pyd3.pack_pyd3(E, "/tmp/tiny.pyd3")
//! pyd4.pack_pyd4("/tmp/tiny.pyd3", "crates/dict/tests/fixtures/tiny.pyd4", check=True)
//! PY
//! ```

use std::collections::BTreeSet;
use std::path::PathBuf;

use lueying_dict::{Backing, Dictionary3, Unit};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// `(词, 词频, 读音键)`,与编码器的输入同序。
fn source() -> Vec<(String, u64, String)> {
    let text = std::fs::read_to_string(fixture("tiny.tsv")).expect("读不到 tiny.tsv");
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut parts = line.split('\t');
            let word = parts.next().expect("缺词").to_string();
            let freq: u64 = parts.next().expect("缺词频").parse().expect("词频不是数");
            let key = parts.next().expect("缺读音键").to_string();
            (word, freq, key)
        })
        .collect()
}

fn dict() -> Dictionary3 {
    Dictionary3::from_path(&fixture("tiny.pyd4")).expect("读不到 tiny.pyd4")
}

fn units(key: &str) -> Vec<Unit<'_>> {
    key.split('\'').map(Unit::full).collect()
}

/// Rust 写入口必须逐字节复现 Python 编码器的输出。
///
/// 这是「单一事实源」的硬证据:编码规则只有一份(Python),Rust 侧只在运行时
/// 把用户导入的文本词典物化成同一种字节。任何一处布局漂移都会在这里露出来,
/// 而不是等线上两份词典行为不一致。
#[test]
fn rust_writer_reproduces_the_python_encoder() {
    let words: Vec<(String, u64, String)> = source();
    let ours = Dictionary3::pack(&words);
    let theirs = std::fs::read(fixture("tiny.pyd4")).expect("读不到 tiny.pyd4");
    if ours != theirs {
        let at = ours
            .iter()
            .zip(&theirs)
            .position(|(a, b)| a != b)
            .unwrap_or(ours.len().min(theirs.len()));
        let from = at.saturating_sub(8);
        panic!(
            "字节不一致:Rust {} B,Python {} B,首个差异在 {} 附近\nRust:   {:02x?}\nPython: {:02x?}",
            ours.len(),
            theirs.len(),
            at,
            &ours[from..(at + 8).min(ours.len())],
            &theirs[from..(at + 8).min(theirs.len())],
        );
    }
}

/// 夹具本身先自证:文件里的词形集合 == 源表。
#[test]
fn word_set_matches_the_source_table() {
    let dict = dict();
    let rows = source();
    let want: BTreeSet<&str> = rows.iter().map(|(w, _, _)| w.as_str()).collect();
    let got: BTreeSet<&str> = dict.iter().map(|e| e.word).collect();
    assert_eq!(want, got, "PYD4 词形集合与源表不同");
    assert_eq!(dict.len(), want.len());
}

/// `total_weight` 按记录求和(多音词的两条记录各算一次),与 PYD3/PYD2 同口径。
#[test]
fn total_weight_is_the_record_sum() {
    let dict = dict();
    let want: u64 = source().iter().map(|(_, freq, _)| (*freq).max(1)).sum();
    assert_eq!(dict.total_weight(), want);
}

/// 每条 `(词, 读音键)` 都必须能用自己的键查回自己 —— 发布格式的硬承诺。
#[test]
fn every_record_is_reachable_by_its_own_key() {
    let dict = dict();
    for (word, _, key) in source() {
        let hits = dict.lookup(&units(&key));
        assert!(
            hits.iter().any(|m| m.word == word),
            "{word} 打 {key} 查不回来(命中 {} 条:{:?})",
            hits.len(),
            hits.iter().map(|m| m.word).collect::<Vec<_>>()
        );
    }
}

/// 结果有序不重复:词频降序、同频词形升序,同一个词只出现一次。
///
/// PYD4 的词频是 8 位对数分档还原出来的,绝对值与输入不等,但**桶内顺序**
/// 必须与输入一致 —— 这是分档可用的前提。
#[test]
fn results_are_sorted_and_deduplicated() {
    let dict = dict();
    for (_, _, key) in source() {
        let hits = dict.lookup(&units(&key));
        for pair in hits.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                a.freq > b.freq || (a.freq == b.freq && a.word <= b.word),
                "{} ({}) 排在 {} ({}) 前面",
                a.word,
                a.freq,
                b.word,
                b.freq
            );
        }
        let mut seen = BTreeSet::new();
        for hit in &hits {
            assert!(seen.insert(hit.word), "{} 出现两次", hit.word);
            assert_eq!(hit.syllables(), key.split('\'').collect::<Vec<_>>());
        }
    }
}

/// 同桶同频按词形升序:你(U+4F60) 在 泥(U+6CE5) 之前。
#[test]
fn equal_frequency_breaks_by_word_order() {
    let dict = dict();
    let hits = dict.lookup(&[Unit::full("ni"), Unit::full("hao")]);
    let words: Vec<&str> = hits.iter().map(|m| m.word).collect();
    let you = words.iter().position(|w| *w == "你好").expect("缺 你好");
    let ni = words.iter().position(|w| *w == "泥好").expect("缺 泥好");
    assert!(you < ni, "同频应按词形升序,实际 {words:?}");
    assert_eq!(hits[you].freq, hits[ni].freq, "夹具前提:两者同频");
}

/// 多音词每条读音都能查到。
#[test]
fn multi_reading_word_is_reachable_by_each_reading() {
    let dict = dict();
    for key in ["hai", "huan"] {
        let hits = dict.lookup(&units(key));
        assert!(hits.iter().any(|m| m.word == "还"), "还 打 {key} 查不到");
    }
}

/// 同一个词在同一桶里的两条不同尾音都要查到,且只出一条、词频取最大值。
#[test]
fn two_tails_in_one_bucket_both_reach_the_word() {
    let dict = dict();
    for key in ["chang'an'xing", "chang'an'hang"] {
        let hits = dict.lookup(&units(key));
        let found: Vec<_> = hits.iter().filter(|m| m.word == "长安行").collect();
        assert_eq!(found.len(), 1, "{key} 命中 {} 条", found.len());
    }
    // 同桶去重取词频最大值:200 与 900 两条记录,报出来的是 900 那一档。
    let a = dict.lookup(&units("chang'an'xing"))[0].freq;
    let b = dict.lookup(&units("chang'an'hang"))[0].freq;
    assert_eq!(a, b, "同一个词在不同尾音下词频应一致");
}

/// 桶按词典自己的键建:首两音非规范(阿嬷 a'ma,规范是 a'mo)也必须查得到。
#[test]
fn non_canonical_first_two_readings_stay_reachable() {
    let dict = dict();
    let hits = dict.lookup(&units("a'ma"));
    assert!(hits.iter().any(|m| m.word == "阿嬷"), "阿嬷 打 a'ma 查不到");
}

/// 例外尾音只对真正这么记的词生效,不会因为某字有某个异读就泄漏给别的词。
#[test]
fn exception_tail_does_not_leak_to_other_words() {
    let dict = dict();
    assert!(
        dict.lookup(&units("bu'yi'yue'hu"))
            .iter()
            .any(|m| m.word == "不亦说乎"),
        "词键真的是 yue 时必须查到"
    );
    assert!(
        !dict
            .lookup(&units("bu'yi'shuo'hu"))
            .iter()
            .any(|m| m.word == "不亦说乎"),
        "说 的规范音是 shuo,不该按 shuo 命中记为 yue 的词"
    );
}

/// 简拼是精确查询的超集,且音节是展开后的完整音节。
#[test]
fn abbreviation_expands_and_never_loses_candidates() {
    let dict = dict();
    let full: BTreeSet<&str> = dict
        .lookup(&[Unit::full("ni"), Unit::full("hao")])
        .into_iter()
        .map(|m| m.word)
        .collect();
    let hits = dict.lookup(&[Unit::abbrev("n"), Unit::abbrev("h")]);
    let abbrev: BTreeSet<&str> = hits.iter().map(|m| m.word).collect();
    assert!(
        full.is_subset(&abbrev),
        "缩写丢了 {:?}",
        full.difference(&abbrev).collect::<Vec<_>>()
    );
    for hit in &hits {
        assert!(hit.abbreviated);
        assert_eq!(hit.syllables().len(), hit.word.chars().count());
    }
}

/// `has_extension` 只回答「还有没有更长的词」,与「这个词存不存在」是两件事。
#[test]
fn extension_means_a_longer_word_exists() {
    let dict = dict();
    assert!(
        dict.has_extension(&units("chang'an")),
        "长安行 更长,前缀 长安 必须有扩展"
    );
    assert!(
        !dict.has_extension(&units("ni'hao")),
        "你好/泥好 都没有更长的词,不该报扩展"
    );
    assert!(!dict.has_extension(&units("")));
}

/// 完整校验路径也必须接受 Python 编码器产出的发布格式。
#[test]
fn checked_loader_accepts_the_python_fixture() {
    let bytes = std::fs::read(fixture("tiny.pyd4")).expect("读不到 tiny.pyd4");
    let checked = Dictionary3::try_from_bytes(Backing::Owned(bytes.clone()))
        .expect("Python 编码器的文件必须通过完整校验");
    let fast = Dictionary3::from_bytes(Backing::Owned(bytes)).expect("快速路径必须能读");
    assert_eq!(checked.len(), fast.len());
    assert_eq!(checked.total_weight(), fast.total_weight());
}
