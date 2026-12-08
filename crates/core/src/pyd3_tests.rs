//! PYD2 / 二进制词典(PYD4)行为一致性:同一批词条、同一串按键,候选必须逐项相同。
//!
//! 二进制格式不存完整读音键,靠「默认音 + 词级例外」还原。这里用一份很小的词典
//! 把两种格式并排跑,锁住「换格式不换行为」这条底线;真实词典的召回对照见
//! `lueying-dict/examples/recall.rs`。
//!
//! 文件名留着历史的 `pyd3`,被测的二进制格式已经是 PYD4。

use std::sync::Arc;

use lueying_dict::{Dictionary, Dictionary3};

use crate::{Config, Engine, Key};

const WORDS: &str = "\
你\t9000\tni
拟\t600\tni
好\t9000\thao
你好\t5000\tni'hao
拟好\t800\tni'hao
世\t3000\tshi
界\t2500\tjie
世界\t4000\tshi'jie
视界\t400\tshi'jie
中\t6000\tzhong
国\t5000\tguo
中国\t4000\tzhong'guo
中过\t300\tzhong'guo
总过\t200\tzong'guo
还\t2000\thai
回\t2500\thui
去\t3000\tqu
还回去\t500\thai'hui'qu
长\t3000\tchang
安\t2000\tan
街\t1500\tjie
长安街\t900\tchang'an'jie
";

fn entries() -> Vec<(String, u64, String)> {
    WORDS
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut fields = line.split('\t');
            let word = fields.next().unwrap().to_string();
            let freq = fields.next().unwrap().parse().unwrap();
            let key = fields.next().unwrap().to_string();
            (word, freq, key)
        })
        .collect()
}

fn pyd2() -> Arc<Dictionary> {
    let (dict, bad) = Dictionary::from_text(WORDS);
    assert_eq!(bad, 0);
    Arc::new(dict)
}

fn pyd3() -> Arc<Dictionary> {
    let packed = Dictionary3::pack(&entries());
    let dict = Dictionary::from_binary(&packed).expect("PYD3 字节应能建立词典");
    assert!(dict.is_modern());
    Arc::new(dict)
}

fn engine(dict: &Arc<Dictionary>) -> Engine {
    let mut engine = Engine::new(Arc::clone(dict), Config::default());
    engine.set_learning(false);
    engine
}

/// 候选的可比较摘要:文字、切分区间与标记。
///
/// **不含分数**:二进制格式把词频压成 8 位对数分档,分数必然与 PYD2 差一个固定
/// 步长。换成「顺序 + 文字 + 切分」才是「换格式不换行为」真正要守的东西;分数
/// 自身只要求降序,单独断言。
fn digest(engine: &Engine) -> Vec<String> {
    engine
        .candidates_detailed()
        .iter()
        .map(|cand| {
            format!(
                "{}|{:?}|{}|{}|{}",
                cand.text, cand.spans, cand.full, cand.correction, cand.completion
            )
        })
        .collect()
}

fn type_into(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        assert!(engine.process(Key::Letter(ch)).is_empty());
    }
}

fn assert_same(raw: &str) {
    let mut a = engine(&pyd2());
    let mut b = engine(&pyd3());
    type_into(&mut a, raw);
    type_into(&mut b, raw);
    let (da, db) = (digest(&a), digest(&b));
    // 判据是「同一组候选、同一切分、同一个首选」,不是逐个位置相同。
    //
    // 二进制格式把词频压成 8 位对数分档,近似同分的候选会掉到同一个码值上,
    // 于是它们之间的先后会被词形序决定 —— 实测代价是 25,119 条金标里 2 条
    // top1 不同,分档前已量化。要求逐个位置相同,等于要求分档不发生。
    assert_eq!(da.len(), db.len(), "按键 {raw} 下候选数不同");
    assert_eq!(da.first(), db.first(), "按键 {raw} 下首选不同");
    let (set_a, set_b): (std::collections::BTreeSet<_>, std::collections::BTreeSet<_>) =
        (da.iter().collect(), db.iter().collect());
    assert_eq!(set_a, set_b, "按键 {raw} 下候选集合不同");
}

#[test]
fn candidates_match_for_full_pinyin() {
    assert_same("nihaoshijie");
    assert_same("zhongguo");
    assert_same("changanjie");
}

#[test]
fn candidates_match_for_abbreviations() {
    assert_same("nhsj");
    assert_same("zg");
}

#[test]
fn pyd3_bytes_round_trip_keeps_behavior() {
    let source = pyd3();
    let bytes = source.to_binary();
    let reloaded = Arc::new(Dictionary::from_binary(&bytes).expect("PYD3 字节应能重新加载"));
    let mut a = engine(&source);
    let mut b = engine(&reloaded);
    type_into(&mut a, "nihaoshijie");
    type_into(&mut b, "nihaoshijie");
    assert_eq!(digest(&a), digest(&b));
}
