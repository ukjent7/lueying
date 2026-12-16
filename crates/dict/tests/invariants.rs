//! 词典格式的不变量(属性测试)。
//!
//! 这里每条性质都对应一次真实修过的 bug 或一条写进文档的硬承诺,不是随手加的
//! "看看能不能过" 断言。取舍标准:性质必须对**全部**合法输入成立,而不是对某个
//! 例子成立 —— 例子会被 remodel 掉,性质不会。
//!
//! 不引第三方属性测试库:确定性 PRNG 就够,而且离线可跑、不给发布包加依赖。
//! 失败时按记录做 delta 收缩,直接给出最小反例。
//!
//! 覆盖不到的:Pyd4 文件由 Python 编码器产出,Rust 侧没有写入口。那一段用
//! `pyd4_equiv.rs` 拿真实文件做 PYD3/PYD4 逐条比对。

use std::collections::{BTreeSet, HashMap};

use lueying_dict::readings;
use lueying_dict::syllables;
use lueying_dict::{Backing, Dictionary, Dictionary3, Unit};

// ---------------------------------------------------------------------------
// 骨架:确定性 PRNG + 记录级收缩
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    /// 种子为 0 是 xorshift 的不动点,强制置最低位。
    const fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }
}

/// `(词, 词频, 读音键)`,与 `Dictionary3::pack` 的入参同形。
type Record = (String, u64, String);

/// 生成器的字表:只挑常用字,保证读音表里有足够读音,又不至于让桶太稀。
const CHARS: &[char] = &[
    '你', '好', '还', '回', '去', '说', '不', '亦', '长', '安', '行', '了', '得', '中', '国', '人',
    '一', '是', '个', '和', '大', '上', '为', '以', '会',
];

/// 这个字**合法**的读音(建桶要求每段都是合法音节,否则键会被改判)。
fn valid_readings(ch: char) -> Vec<&'static str> {
    readings::readings(ch)
        .iter()
        .copied()
        .filter(|s| syllables::is_syllable(s))
        .collect()
}

/// 随机一条记录:词长 1..=4,每个字从它自己的读音里取一个音节。
fn one_record(rng: &mut Rng) -> Option<Record> {
    let len = 1 + rng.below(4);
    let mut word = String::new();
    let mut key: Vec<&'static str> = Vec::new();
    for _ in 0..len {
        let ch = CHARS[rng.below(CHARS.len())];
        let pool = valid_readings(ch);
        if pool.is_empty() {
            return None;
        }
        word.push(ch);
        key.push(pool[rng.below(pool.len())]);
    }
    let freq = 1 + rng.next() % 5000;
    Some((word, freq, key.join("'")))
}

fn generate(rng: &mut Rng) -> Vec<Record> {
    let n = 1 + rng.below(12);
    let mut out: Vec<Record> = Vec::with_capacity(n);
    for _ in 0..n {
        if let Some(rec) = one_record(rng) {
            out.push(rec);
        }
    }
    // 三条针对性注入:同一词的多读音(桶内去重)、完全重复的记录、同词同键不同频。
    if let Some((word, _, _)) = out.first().cloned() {
        let mut alts: Vec<String> = Vec::new();
        for (idx, ch) in word.chars().enumerate() {
            let pool = valid_readings(ch);
            // 优先挑一个和第一条记录不同的音节。
            let pick = pool
                .iter()
                .copied()
                .find(|s| {
                    out.first()
                        .map(|(_, _, k)| k.split('\'').nth(idx) != Some(*s))
                        .unwrap_or(false)
                })
                .unwrap_or_else(|| pool[0]);
            alts.push(pick.to_string());
        }
        out.push((word.clone(), 7, alts.join("'")));
    }
    if rng.chance(2)
        && let Some(first) = out.first().cloned()
    {
        out.push(first);
    }
    out
}

fn build(records: &[Record]) -> Dictionary3 {
    let bytes = Dictionary3::pack(records);
    Dictionary3::from_bytes(Backing::Owned(bytes)).expect("pack 的结果必须能读回")
}

fn key_units(key: &str) -> Vec<Unit<'_>> {
    key.split('\'').map(Unit::full).collect()
}

/// 跑 `seeds` 个随机用例;第一个失败按记录删除收缩到最小反例再报。
fn property(name: &str, seeds: u64, mut prop: impl FnMut(&[Record]) -> Result<(), String>) {
    for seed in 1..=seeds {
        let mut rng = Rng::new(seed);
        let case = generate(&mut rng);
        if let Err(why) = prop(&case) {
            let minimal = shrink(&case, &mut prop);
            panic!(
                "属性「{name}」在种子 {seed} 失败:{why}\n最小反例({} 条记录):{minimal:#?}",
                minimal.len()
            );
        }
    }
}

fn shrink(case: &[Record], prop: &mut impl FnMut(&[Record]) -> Result<(), String>) -> Vec<Record> {
    let mut best = case.to_vec();
    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..best.len() {
            let mut candidate = best.clone();
            candidate.remove(i);
            if prop(&candidate).is_err() {
                best = candidate;
                changed = true;
                break;
            }
        }
    }
    best
}

// ---------------------------------------------------------------------------
// 性质
// ---------------------------------------------------------------------------

/// 词形集合原样保留:打包不丢词、不造词。
///
/// 反例形态:早先把「同词多读音」按词形去重时整条丢掉了另一条读音,
/// 多音词只剩一个读法能打。
#[test]
fn distinct_words_survive_packing() {
    property("distinct_words_survive_packing", 400, |case| {
        let dict = build(case);
        let want: BTreeSet<&str> = case.iter().map(|(w, _, _)| w.as_str()).collect();
        let got: BTreeSet<&str> = dict.iter().map(|e| e.word).collect();
        if want != got {
            return Err(format!(
                "词形集合不同:少 {:?},多 {:?}",
                want.difference(&got),
                got.difference(&want)
            ));
        }
        Ok(())
    });
}

/// `total_weight` 按**记录**求和,不是按词形去重。
///
/// 反例形态:多音词的两条记录各占一份频次,若按词形去重会把总和压低,
/// 先验归一化整体漂移,所有候选的分数跟着变。
#[test]
fn total_weight_counts_every_record() {
    property("total_weight_counts_every_record", 300, |case| {
        let dict = build(case);
        let want: u64 = case.iter().map(|(_, freq, _)| (*freq).max(1)).sum();
        if dict.total_weight() != want {
            return Err(format!(
                "total_weight {} != 记录求和 {}",
                dict.total_weight(),
                want
            ));
        }
        Ok(())
    });
}

/// 每条记录都能用它自己的读音键查回自己。
///
/// 这是词典唯一硬性的承诺:键在文件里,就一定能被这个键检索到。
#[test]
fn every_record_is_reachable_by_its_own_key() {
    property("every_record_is_reachable_by_its_own_key", 400, |case| {
        let dict = build(case);
        for (word, _, key) in case {
            let units = key_units(key);
            let hits = dict.lookup(&units);
            if !hits.iter().any(|m| m.word == word) {
                return Err(format!("{word} 打 {key} 查不回来(命中 {} 条)", hits.len()));
            }
        }
        Ok(())
    });
}

/// 不产生假命中:命中词的读音必须逐字等于查询,且字数等于单元数。
///
/// 反例形态:`readings` 表里「说」有 `yue`,若只按音节表判合法,
/// 打 `yue` 会冒出「说」——同音字串号的经典漏法。
#[test]
fn hits_never_lie_about_their_reading() {
    property("hits_never_lie_about_their_reading", 300, |case| {
        let dict = build(case);
        let words: BTreeSet<&str> = case.iter().map(|(w, _, _)| w.as_str()).collect();
        for (_, _, key) in case {
            let units = key_units(key);
            let want: Vec<&str> = units.iter().map(|u| u.text).collect();
            for hit in dict.lookup(&units) {
                if !words.contains(hit.word) {
                    return Err(format!("命中不属于输入的词 {}", hit.word));
                }
                if hit.syllables() != want.as_slice() {
                    return Err(format!(
                        "{} 的读音 {:?} != 查询 {want:?}",
                        hit.word,
                        hit.syllables()
                    ));
                }
                if hit.syllable_count != hit.word.chars().count() {
                    return Err(format!(
                        "{} 的 syllable_count {} != 字数 {}",
                        hit.word,
                        hit.syllable_count,
                        hit.word.chars().count()
                    ));
                }
            }
        }
        Ok(())
    });
}

/// 结果有序且不重复:词频降序,同频按词形升序,同一个词只出现一次。
///
/// 反例形态:多读音词落进不同桶后合并时不做相邻去重,候选窗里出现两张一样的词。
#[test]
fn results_are_sorted_and_deduplicated() {
    property("results_are_sorted_and_deduplicated", 300, |case| {
        let dict = build(case);
        for (_, _, key) in case {
            let hits = dict.lookup(&key_units(key));
            let mut seen = BTreeSet::new();
            for pair in hits.windows(2) {
                let (a, b) = (&pair[0], &pair[1]);
                if a.freq < b.freq || (a.freq == b.freq && a.word > b.word) {
                    return Err(format!(
                        "顺序错:{} ({}) 排在 {} ({}) 前面",
                        a.word, a.freq, b.word, b.freq
                    ));
                }
            }
            for hit in &hits {
                if !seen.insert(hit.word) {
                    return Err(format!("{} 在结果里出现两次", hit.word));
                }
            }
        }
        Ok(())
    });
}

/// 同一个词无论在哪个桶里出现,报出的词频都是它在输入里的**最大值**。
///
/// PYD4 把词频压成 8 位对数分档,还原值与输入不等,所以判据是「一档之内」:
/// 取先遇到的那条记录会让词频任意偏低(反例形态:低词频读音压掉高词频的),
/// 而分档误差只有一个固定步长。输入 200 / 900 这种差距必须仍然报 900 那档。
#[test]
fn frequency_is_the_max_over_all_records_within_one_bucket_of_error() {
    property(
        "frequency_is_the_max_over_all_records_within_one_bucket",
        300,
        |case| {
            let dict = build(case);
            let mut peak: HashMap<&str, u64> = HashMap::new();
            for (word, freq, _) in case {
                let slot = peak.entry(word.as_str()).or_insert(0);
                *slot = (*slot).max(*freq);
            }
            let freq_max = peak.values().copied().max().unwrap_or(2).max(2);
            // 8 位对数分档的步长:2^(log2(上限)/255)。
            let step = 2f64.powf((freq_max as f64).log2() / 255.0);
            for (_, _, key) in case {
                for hit in dict.lookup(&key_units(key)) {
                    let Some(&want) = peak.get(hit.word) else {
                        continue;
                    };
                    let low = want as f64 / step - 1.0;
                    let high = want as f64 * step + 1.0;
                    let got = hit.freq as f64;
                    if got < low || got > high {
                        return Err(format!(
                            "{} 报词频 {} 偏离最大值 {want} 超过一档(步长 ×{step:.4})",
                            hit.word, hit.freq
                        ));
                    }
                }
            }
            Ok(())
        },
    );
}

/// 简拼是精确查询的**超集**:全拼查得到,缩写同一首音节也必须查得到。
///
/// 反例形态:简拼走独立分支,漏了后面的字数不等判断,导致「打全拼能出、
/// 打首字母出不来」。
#[test]
fn abbreviation_is_a_superset_of_the_full_spelling() {
    property(
        "abbreviation_is_a_superset_of_the_full_spelling",
        300,
        |case| {
            let dict = build(case);
            for (_, _, key) in case {
                let parts: Vec<&str> = key.split('\'').collect();
                let Some(first) = parts.first() else { continue };
                if first.len() < 2 {
                    continue;
                }
                let full: BTreeSet<&str> = dict
                    .lookup(&key_units(key))
                    .into_iter()
                    .map(|m| m.word)
                    .collect();
                let mut units = key_units(key);
                units[0] = Unit::abbrev(&first[..1]);
                let abbrev: BTreeSet<&str> =
                    dict.lookup(&units).into_iter().map(|m| m.word).collect();
                let missing: Vec<&&str> = full.difference(&abbrev).collect();
                if !missing.is_empty() {
                    return Err(format!("打 {} 能出但打缩写出不来:{missing:?}", key));
                }
            }
            Ok(())
        },
    );
}

/// `has_extension` 只回答「还有没有更长的词」:它自己不能当查词用,
/// 也不许在真的存在更长词时说 false(否则建图被剪死,整句打不出来)。
///
/// 反例形态:桶名按词长分段,跨词长误配会把「有扩展」判成「没有」,
/// 后续音节永远接不上。
#[test]
fn extension_is_true_whenever_a_longer_word_exists() {
    property(
        "extension_is_true_whenever_a_longer_word_exists",
        300,
        |case| {
            let dict = build(case);
            for (_, _, key) in case {
                let parts: Vec<&str> = key.split('\'').collect();
                // 前缀:去掉最后一个音节。存在更长词(本词自己)时就该有扩展。
                if parts.len() < 2 {
                    continue;
                }
                let head = parts[..parts.len() - 1].join("'");
                let prefix = key_units(&head);
                if !dict.has_extension(&prefix) {
                    return Err(format!(
                        "{key} 的前缀 {} 应该还有扩展",
                        prefix.iter().map(|u| u.text).collect::<Vec<_>>().join("'")
                    ));
                }
            }
            Ok(())
        },
    );
}

/// `lookup_key` 与手工切分单元必须给出同一组结果。
///
/// 反例形态:整键入口自己做了一次切分,和引擎侧切分规则漂移,
/// 基准与产品用两套语义量同一件事。
#[test]
fn lookup_key_agrees_with_manual_units() {
    property("lookup_key_agrees_with_manual_units", 300, |case| {
        let dict = build(case);
        for (_, _, key) in case {
            let by_key: Vec<&str> = dict.lookup_key(key).into_iter().map(|m| m.word).collect();
            let by_units: Vec<&str> = dict
                .lookup(&key_units(key))
                .into_iter()
                .map(|m| m.word)
                .collect();
            if by_key != by_units {
                return Err(format!(
                    "{key}: lookup_key {by_key:?} != lookup {by_units:?}"
                ));
            }
        }
        Ok(())
    });
}

/// 同一查询重复调用必须逐字节一致。
///
/// 反例形态:探针/统计开关混进了排序键,或者用了 HashMap 迭代序,
/// 同一次按键两次 recompute 给出不同候选。
#[test]
fn queries_are_deterministic() {
    property("queries_are_deterministic", 200, |case| {
        let dict = build(case);
        for (_, _, key) in case {
            let units = key_units(key);
            let a: Vec<(String, u64)> = dict
                .lookup(&units)
                .into_iter()
                .map(|m| (m.word.to_string(), m.freq))
                .collect();
            let b: Vec<(String, u64)> = dict
                .lookup(&units)
                .into_iter()
                .map(|m| (m.word.to_string(), m.freq))
                .collect();
            if a != b {
                return Err(format!("{key} 两次查询不同"));
            }
        }
        Ok(())
    });
}

/// `lookup_prefix` 的返回条数永远不超过 `max_visits`。
///
/// 反例形态:上限检查放在桶循环外,而一个桶可能一次命中多条,
/// `m=1` 时返回整桶。
#[test]
fn lookup_prefix_respects_the_limit() {
    property("lookup_prefix_respects_the_limit", 250, |case| {
        let dict = build(case);
        for (_, _, key) in case {
            let parts: Vec<&str> = key.split('\'').collect();
            for cut in 1..=parts.len() {
                let prefix = parts[..cut].join("'");
                for max in [0usize, 1, 2, 5, 64] {
                    let hits = dict.lookup_prefix(&prefix, max);
                    if hits.len() > max {
                        return Err(format!(
                            "lookup_prefix({prefix:?}, {max}) 返回 {} 条",
                            hits.len()
                        ));
                    }
                }
            }
        }
        Ok(())
    });
}

/// 任意垃圾输入都不许 panic,也不许返回超过输入字数的命中。
///
/// 反例形态:空单元、超过 `MAX_SYL` 的单元串、非音节串、孤立隔音符,
/// 这些都是真实按键会产生的形态(用户在打字过程中必然会经过)。
#[test]
fn hostile_input_never_panics() {
    let dict = build(&[
        ("你好".to_string(), 100, "ni'hao".to_string()),
        ("还回去".to_string(), 50, "hai'hui'qu".to_string()),
        ("说".to_string(), 900, "shuo".to_string()),
    ]);
    let junk = [
        "",
        "'",
        "''",
        "zzz",
        "n",
        "ni'",
        "'ni",
        "ni''hao",
        "ni'hao'qu'hui'lai'zai'zou'ba",
        "N",
        "ni hao",
        "你",
        "ni'hao'qu'hui'lai'zai'zou",
    ];
    for text in junk {
        let units: Vec<Unit<'_>> = text
            .split('\'')
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.len() == 1 {
                    Unit::abbrev(s)
                } else {
                    Unit::full(s)
                }
            })
            .collect();
        let hits = dict.lookup(&units);
        for hit in &hits {
            assert!(
                hit.syllable_count <= 8,
                "syllable_count 越界:{} > 8",
                hit.syllable_count
            );
            assert_eq!(hit.syllable_count, hit.word.chars().count());
        }
        let _ = dict.has_extension(&units);
        let _ = dict.lookup_key(text);
    }
    // 单元数超过上限直接空,不是 panic,也不是截断。
    let too_long = [Unit::full("ni"); 9];
    assert!(dict.lookup(&too_long).is_empty());
}

/// PYD2 的文本/二进制读路径在本次重构后仍原样工作。
#[test]
fn legacy_pyd2_text_and_binary_still_work() {
    let (dict, bad) =
        Dictionary::from_text("你好\t100\tni'hao\n还回去\t50\thai'hui'qu\n掠\t30\tlue\n");
    assert_eq!(bad, 0);
    assert!(!dict.is_modern());
    let hits = dict.lookup(&[Unit::full("ni"), Unit::full("hao")]);
    assert!(hits.iter().any(|hit| hit.word == "你好"));
    // 文本入口把 lue 规范成 lve，规范形查询必须命中。
    let hits = dict.lookup(&[Unit::full("lve")]);
    assert!(hits.iter().any(|hit| hit.word == "掠"));

    let bytes = dict.to_binary();
    let again = Dictionary::from_binary(&bytes).expect("PYD2 二进制必须能读回");
    assert!(!again.is_modern());
    let hits = again.lookup(&[Unit::full("hai"), Unit::full("hui"), Unit::full("qu")]);
    assert!(hits.iter().any(|hit| hit.word == "还回去"));
}

// ---------------------------------------------------------------------------
// 应急词典与降级组合(T18)
// ---------------------------------------------------------------------------

fn asset_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lueying-dict-assets-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 最小可用 LYCL:魔数 + 版本 + 空桶表。
fn write_minimal_collocation(path: &std::path::Path) {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"LYCL");
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    std::fs::write(path, bytes).unwrap();
}

/// 最小可用条件模型:9 个槽,一条 `一` 的转移。
fn conditional_bytes() -> Vec<u8> {
    use lueying_dict::conditional::{MAGIC, SLOT, char_key, checksum, slot};
    let key = char_key(&['一' as u16]);
    let slots = 9;
    let mut body = vec![0u8; slots * SLOT];
    let mut at = slot(key, slots);
    while body[at * SLOT..at * SLOT + 8] != [0; 8] {
        at = (at + 1) % slots;
    }
    body[at * SLOT..at * SLOT + 8].copy_from_slice(&key.to_le_bytes());
    body[at * SLOT + 8..at * SLOT + 10].copy_from_slice(&100i16.to_le_bytes());
    body[at * SLOT + 10..at * SLOT + 12].copy_from_slice(&0i16.to_le_bytes());
    let mut bytes = Vec::with_capacity(24 + body.len());
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&(slots as u64).to_le_bytes());
    bytes.extend_from_slice(&checksum(&body).to_le_bytes());
    bytes.extend_from_slice(&body);
    bytes
}

/// 应急词典是最后一道底线:非空、无坏行、常用基础拼音都能查。
///
/// `Dictionary::builtin()` 自己断言解析坏行数为 0,这里再独立核对每条记录
/// 都完整(有词、有正词频),并把最常用的几个音节走一遍真实查询路径。
#[test]
fn builtin_emergency_dictionary_answers_common_syllables() {
    let dict = Dictionary::builtin();
    assert!(!dict.is_empty(), "应急词典不能为空");
    assert!(dict.total_weight() > 0);
    let mut count = 0;
    for entry in dict.iter() {
        assert!(!entry.word.is_empty(), "应急词典有空洞词条");
        assert!(entry.freq > 0, "{} 的词频必须为正", entry.word);
        count += 1;
    }
    assert_eq!(count, dict.len());

    for (syllable, word) in [
        ("ni", "你"),
        ("hao", "好"),
        ("de", "的"),
        ("shi", "是"),
        ("wo", "我"),
        ("zhong", "中"),
        ("ren", "人"),
        ("guo", "国"),
    ] {
        let hits = dict.lookup(&[Unit::full(syllable)]);
        assert!(!hits.is_empty(), "{syllable} 应能查到词");
        assert!(
            hits.iter().any(|hit| hit.word == word),
            "{syllable} 应至少命中 {word}"
        );
    }
    // 缩写路径(只打首字母)也走同一份应急词典。
    let abbrev = dict.lookup(&[Unit::abbrev("n"), Unit::abbrev("h")]);
    assert!(!abbrev.is_empty(), "缩写查询应命中 你好");
    assert!(abbrev.iter().any(|hit| hit.word == "你好"));
}

/// 主词典与搭配表/条件模型缺失或损坏:返回预期错误或降级状态,零 panic。
#[test]
fn missing_or_corrupt_assets_degrade_without_panic() {
    use lueying_dict::gram::Gram;

    let dir = asset_dir("missing");
    let dict_path = dir.join("main.pyd4");
    let collocation = dir.join("collocation.bin");

    // 主词典:缺失 / 空 / 垃圾 / 截断魔数都返回错误,不 panic。
    assert!(Dictionary::from_pyd4_file(&dict_path).is_err());
    for bytes in [
        &b""[..],
        &b"not a pyd4 dictionary"[..],
        &b"PYD4"[..],
        &b"PYD4\x01\x00\x00\x00"[..],
    ] {
        std::fs::write(&dict_path, bytes).unwrap();
        assert!(
            Dictionary::from_pyd4_file(&dict_path).is_err(),
            "{:?} 不应被当成合法主词典",
            bytes
        );
    }
    // 应急词典仍是可用兜底。
    assert!(!Dictionary::builtin().is_empty());

    // 搭配表:缺失 / 截断都返回错误,调用方按「无搭配表」降级。
    assert!(Gram::open(&collocation).is_err());
    std::fs::write(&collocation, b"LYCL").unwrap();
    assert!(Gram::open(&collocation).is_err());
    write_minimal_collocation(&collocation);

    // 条件模型缺失:搭配表仍可用,条件状态 missing。
    let gram = Gram::open(&collocation).expect("搭配表本身完好");
    assert_eq!(gram.conditional_status().as_str(), "missing");
    assert_eq!(gram.conditional_index_status().as_str(), "missing");
    assert!(gram.conditional().is_none());
    assert!(!gram.has_conditional_index());
    // 查询路径照常工作,不 panic。
    let _ = gram.attests_pair("你", "好");
    let _ = gram.right_boundary_score("你好", "吗");
    let _ = gram.left_transition("", "你好");

    // 条件模型损坏(魔数后跟垃圾):搭配表仍可用,状态 corrupt。
    std::fs::write(
        dir.join("conditional.bin"),
        b"LYCM\x01\x05\x02\x00garbage-tail",
    )
    .unwrap();
    let gram = Gram::open(&collocation).expect("坏条件模型不影响搭配表");
    assert_eq!(gram.conditional_status().as_str(), "corrupt");
    assert!(gram.conditional().is_none());
    assert_eq!(gram.conditional_revision(), None);

    // 条件模型完好、索引缺失:模型 loaded,索引 missing。
    std::fs::write(dir.join("conditional.bin"), conditional_bytes()).unwrap();
    let gram = Gram::open(&collocation).expect("条件模型完好");
    assert_eq!(gram.conditional_status().as_str(), "loaded");
    assert_eq!(gram.conditional_index_status().as_str(), "missing");
    assert!(!gram.has_conditional_index());
    let revision = gram.conditional_revision().expect("条件模型已加载");
    assert_ne!(revision, 0);

    // 索引损坏:模型仍 loaded,索引 corrupt,查询退回标量。
    std::fs::write(dir.join("conditional.lyci"), b"LYCI").unwrap();
    let gram = Gram::open(&collocation).expect("坏索引不影响条件模型");
    assert_eq!(gram.conditional_status().as_str(), "loaded");
    assert_eq!(gram.conditional_index_status().as_str(), "corrupt");
    assert!(!gram.has_conditional_index());
    assert_eq!(gram.conditional_revision(), Some(revision));

    // 索引被整个删掉:回到 missing,依然不 panic。
    std::fs::remove_file(dir.join("conditional.lyci")).unwrap();
    let gram = Gram::open(&collocation).expect("无索引仍能打开");
    assert_eq!(gram.conditional_index_status().as_str(), "missing");

    let _ = std::fs::remove_dir_all(dir);
}
