//! 上屏后联想与按键节省模拟。
//!
//! 训练:把用户语料按词典反查切成词,喂给用户词库的转移记忆(不走上屏链路,
//! 这样训练成本与评测无关)。评测:同一切词口径下,逐对比较「继续打完整拼音」
//! 与「接受上屏后建议」。建议来自新增的 `Engine::predict_after`,它在上屏后
//! 立即按用户词序出 N 条,不要求组合里已经有前缀。
//!
//! 用法:
//! `lueying-bench predict --dict <主词典> [--train <语料>]... --test <语料> [--limit N]`

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use lueying_core::{Config, Engine, UserDict, set_sim_now};
use lueying_dict::Dictionary;

use crate::shared::{self, value};

/// 切词时一个词最多几个字;更长短语留给整句，不作为下一词建议。
const MAX_WORD: usize = 4;
/// 训练遍数:两遍后转移层级达到联想门槛。
const TRAIN_PASSES: usize = 2;

fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
    args.iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() == flag)
        .filter_map(|(at, _)| args.get(at + 1).map(String::as_str))
        .collect()
}

fn key_len(key: &str) -> usize {
    key.chars().filter(|c| *c != '\'').count()
}

/// 词典反查:词 → 最高频读音。切词与建议读音都用这一份。
///
/// PYD4 不存完整读音键,`Entry::key` 恒为空串。这里按桶名与默认读音还原
/// `词 → 读音`;真正用到某个词时再经 [`verified_key`] 走一次 `lookup_exact`
/// 回读校验,切词与评测才走产品同一条查询路径。老格式直接沿用词条自带的键。
fn word_keys(dict: &Dictionary) -> HashMap<String, (String, u64)> {
    let modern = dict.modern().map(|modern| {
        let wanted: HashSet<&str> = dict
            .iter()
            .map(|entry| entry.word)
            .filter(|word| !word.is_empty())
            .collect();
        modern.reading_keys_for(&wanted)
    });
    let mut out: HashMap<String, (String, u64)> = HashMap::new();
    for entry in dict.iter() {
        if entry.word.is_empty() {
            continue;
        }
        let key = match &modern {
            Some(keys) => keys.get(entry.word).map_or("", String::as_str),
            None => entry.key,
        };
        if key_len(key) == 0 {
            continue;
        }
        let slot = out
            .entry(entry.word.to_string())
            .or_insert_with(|| (key.to_string(), entry.freq));
        if entry.freq > slot.1 {
            *slot = (key.to_string(), entry.freq);
        }
    }
    out
}

/// 还原出的读音键必须能经产品查询路径查回同一个词形;查不回的词不参与切词。
fn verified_key<'a>(
    dict: &Dictionary,
    keys: &'a HashMap<String, (String, u64)>,
    word: &str,
) -> Option<&'a str> {
    let (key, _) = keys.get(word)?;
    dict.lookup_exact(key)
        .iter()
        .any(|hit| hit.word == word)
        .then_some(key.as_str())
}

/// 最长匹配切词;没有整词时按单字切,单字没有读音就不参与建议评测。
fn segment(
    dict: &Dictionary,
    text: &str,
    keys: &HashMap<String, (String, u64)>,
) -> Vec<(String, Option<String>)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let mut found = None;
        for len in (1..=MAX_WORD.min(chars.len() - at)).rev() {
            let word: String = chars[at..at + len].iter().collect();
            if let Some(key) = verified_key(dict, keys, &word) {
                found = Some((word, Some(key.to_string())));
                break;
            }
        }
        let (word, key) = found.unwrap_or_else(|| (chars[at].to_string(), None));
        at += word.chars().count();
        out.push((word, key));
    }
    out
}

#[derive(Clone)]
struct Pair {
    previous: String,
    next: String,
    key: String,
}

/// 一条语料的「上一词 → 下一词」对。词级/分段语料自带上文：取上文最后一个词
/// 与期望词，这是真实的上屏后位置；没有上文的整句按相邻词切分。
fn pairs(
    dict: &Dictionary,
    case: &shared::Case<'_>,
    keys: &HashMap<String, (String, u64)>,
) -> Vec<Pair> {
    let expected = case.expected.trim();
    if !case.context.is_empty() {
        let Some((previous, _)) = segment(dict, case.context, keys).pop() else {
            return Vec::new();
        };
        let Some(key) = verified_key(dict, keys, expected) else {
            return Vec::new();
        };
        return vec![Pair {
            previous,
            next: expected.to_string(),
            key: key.to_string(),
        }];
    }
    let words = segment(dict, expected, keys);
    words
        .windows(2)
        .filter_map(|window| {
            let (previous, _) = &window[0];
            let (next, key) = &window[1];
            key.as_ref().map(|key| Pair {
                previous: previous.clone(),
                next: next.clone(),
                key: key.clone(),
            })
        })
        .collect()
}

fn read_cases(path: &str) -> Vec<shared::Case<'static>> {
    shared::load_cases(path).map_or_else(|_| Vec::new(), |(cases, _)| cases)
}

/// 一次评测的计数。分母为零时 `evaluate` 返回 `Err`，不会生成这份结果。
#[derive(Debug)]
struct Outcome {
    train: usize,
    test: usize,
    pairs: usize,
    baseline_keys: usize,
    hit1: usize,
    hit3: usize,
    hit5: usize,
    no_suggestion: usize,
    saved_top1: usize,
    saved_top5: usize,
}

impl Outcome {
    fn report(&self) -> String {
        let mut out = format!(
            "# 上屏后联想与按键节省\n\n训练 {} 句 / 测试 {} 句,{} 个相邻词对;切词最长 {MAX_WORD} 字。\n\n| 指标 | 数值 |\n|---|---:|\n| 建议命中 P@1 | {:.1}% |\n| 建议命中 P@3 | {:.1}% |\n| 建议命中 P@5 | {:.1}% |\n| 继续打完整拼音 | {} 键 |\n| 接受 P@1 建议 | {} 键 |\n| 接受 P@5 建议 | {} 键 |\n| P@1 按键节省 | {:.1}% |\n| P@5 按键节省 | {:.1}% |\n| 无建议词对 | {} 对 |\n",
            self.train,
            self.test,
            self.pairs,
            shared::percent(self.hit1, self.pairs),
            shared::percent(self.hit3, self.pairs),
            shared::percent(self.hit5, self.pairs),
            self.baseline_keys,
            self.baseline_keys - self.saved_top1,
            self.baseline_keys - self.saved_top5,
            shared::percent(self.saved_top1, self.baseline_keys),
            shared::percent(self.saved_top5, self.baseline_keys),
            self.no_suggestion,
        );
        out.push_str("\n> 建议栏内命中按一次按键上屏计;未命中时按继续打完整拼音计。训练只构造用户词序与读音键，不读上屏链路。\n");
        out
    }
}

fn evaluate(args: &[String]) -> Result<Outcome, String> {
    let Some(dict_path) = value(args, "--dict") else {
        return Err("predict 需要 --dict、--test,可重复 --train".into());
    };
    let Some(test_path) = value(args, "--test") else {
        return Err("predict 需要 --test 语料".into());
    };
    let limit = value(args, "--limit")
        .and_then(|text| text.parse().ok())
        .unwrap_or(usize::MAX);
    let (dict, _) = Dictionary::from_path(Path::new(dict_path))
        .map_err(|err| format!("词典加载失败 {dict_path}: {err:?}"))?;
    let dict = Arc::new(dict);
    let keys = word_keys(&dict);
    if keys.is_empty() {
        return Err(format!(
            "{dict_path}: 没有可验证的词→读音映射;PYD4 读音还原或词典键为空,不能开始评测"
        ));
    }
    let train: Vec<shared::Case<'static>> = values(args, "--train")
        .into_iter()
        .flat_map(read_cases)
        .collect();
    let test = read_cases(test_path);
    let evaluated = test.len().min(limit);
    if train.is_empty() || test.is_empty() {
        return Err(format!(
            "训练或测试语料为空(训练 {} 句 / 测试 {} 句)",
            train.len(),
            test.len()
        ));
    }

    // 训练用户词序:每个词也学一次读音键，建议才能带着完整拼音键上屏。
    let mut user = UserDict::new();
    let mut clock = 1_800_000_000u64;
    for _ in 0..TRAIN_PASSES {
        for case in &train {
            set_sim_now(clock);
            clock += 120;
            for pair in pairs(&dict, case, &keys) {
                user.learn(&pair.key, &pair.next);
                user.learn_transitions(Some(&pair.previous), std::slice::from_ref(&pair.next));
            }
        }
    }
    let shared_user = Arc::new(RwLock::new(user));
    let mut engine = Engine::new(Arc::clone(&dict), Config::default()).with_user(shared_user);
    engine.set_learning(false);

    let mut pair_count = 0usize;
    let mut baseline_keys = 0usize;
    let mut saved_top1 = 0usize;
    let mut saved_top5 = 0usize;
    let mut hit1 = 0usize;
    let mut hit3 = 0usize;
    let mut hit5 = 0usize;
    let mut no_suggestion = 0usize;
    for case in test.iter().take(limit) {
        for pair in pairs(&dict, case, &keys) {
            let cost = key_len(&pair.key);
            if cost == 0 {
                continue;
            }
            pair_count += 1;
            baseline_keys += cost;
            let suggestions = engine.predict_after(&pair.previous, 5);
            let found = suggestions.iter().position(|word| word.text == pair.next);
            if suggestions.is_empty() {
                no_suggestion += 1;
            }
            match found {
                Some(0) => {
                    hit1 += 1;
                    hit3 += 1;
                    hit5 += 1;
                    saved_top1 += cost.saturating_sub(1);
                    saved_top5 += cost.saturating_sub(1);
                }
                Some(at) => {
                    if at < 3 {
                        hit3 += 1;
                    }
                    if at < 5 {
                        hit5 += 1;
                    }
                    // 建议栏内第 at+1 条仍是一键选中;只算一次按键。
                    saved_top5 += cost.saturating_sub(1);
                }
                None => {}
            }
        }
    }
    if pair_count == 0 || baseline_keys == 0 {
        return Err(format!(
            "{test_path}: 没有有效词对(训练 {} 句 / 测试 {} 句 / 词对 0);拒绝用零分母报告成功",
            train.len(),
            evaluated
        ));
    }
    Ok(Outcome {
        train: train.len(),
        test: evaluated,
        pairs: pair_count,
        baseline_keys,
        hit1,
        hit3,
        hit5,
        no_suggestion,
        saved_top1,
        saved_top5,
    })
}

pub fn run(args: &[String]) -> i32 {
    match evaluate(args) {
        Ok(outcome) => {
            let out = outcome.report();
            let _ = std::fs::create_dir_all("target");
            let _ = std::fs::write("target/predict.md", &out);
            print!("{out}\n报告: target/predict.md\n");
            0
        }
        Err(error) => {
            eprintln!("predict: {error}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dict/tests/fixtures/tiny.pyd4")
    }

    fn corpus_file(name: &str, body: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("lueying-predict-{}-{name}.tsv", std::process::id()));
        std::fs::write(&path, body).expect("写临时语料");
        path
    }

    /// 评测会推进模拟时钟;测试结束必须恢复,避免并行测试读到未来时间。
    struct ClockGuard;

    impl Drop for ClockGuard {
        fn drop(&mut self) {
            lueying_core::set_sim_now(0);
        }
    }

    fn args(dict: &Path, train: &Path, test: &Path) -> Vec<String> {
        vec![
            "predict".into(),
            "--dict".into(),
            dict.display().to_string(),
            "--train".into(),
            train.display().to_string(),
            "--test".into(),
            test.display().to_string(),
        ]
    }

    /// PYD4 的读音键要从桶名还原,并且必须经 `lookup_exact` 回读同一词形。
    #[test]
    fn pyd4_readings_are_restored_from_real_keys() {
        let dict = Dictionary::from_path(&fixture())
            .expect("读不到 tiny.pyd4")
            .0;
        let keys = word_keys(&dict);
        assert!(!keys.is_empty(), "PYD4 不应得到空读音表");
        let (key, _) = keys.get("你好").expect("你好 应有读音");
        assert_eq!(key, "ni'hao");
        assert!(
            dict.lookup_exact(key).iter().any(|hit| hit.word == "你好"),
            "还原出的键必须能查回同一词形"
        );
        let (poly, _) = keys.get("长安行").expect("多音词应有读音");
        assert_eq!(poly, "chang'an'hang", "应取词频更高的读音");
    }

    /// 没有相邻词对时必须报错,不能把零分母报告成成功。
    #[test]
    fn zero_pairs_is_an_error_not_a_zero_report() {
        let _clock = ClockGuard;
        let dict = fixture();
        let train = corpus_file("zero-train", "cat\tsrc\tni\t你\n");
        let test = corpus_file("zero-test", "cat\tsrc\tni\t你\n");
        let error = evaluate(&args(&dict, &train, &test)).expect_err("没有相邻词对必须报错");
        assert!(error.contains("没有有效词对"), "{error}");
        let _ = std::fs::remove_file(train);
        let _ = std::fs::remove_file(test);
    }

    /// 命令入口也必须用非零退出码拒绝零分母。
    #[test]
    fn run_returns_nonzero_for_zero_pairs() {
        let _clock = ClockGuard;
        let dict = fixture();
        let train = corpus_file("exit-train", "cat\tsrc\tni\t你\n");
        let test = corpus_file("exit-test", "cat\tsrc\tni\t你\n");
        assert_eq!(run(&args(&dict, &train, &test)), 2);
        let _ = std::fs::remove_file(train);
        let _ = std::fs::remove_file(test);
    }

    /// 同一份 PYD4 上必须切出真实词对,而不是空表静默返回 0。
    #[test]
    fn pyd4_corpus_produces_real_pairs() {
        let _clock = ClockGuard;
        let dict = fixture();
        let body = "cat\tsrc\tni'hao'hui'qu\t你好回去\n";
        let train = corpus_file("pair-train", body);
        let test = corpus_file("pair-test", body);
        let outcome = evaluate(&args(&dict, &train, &test)).expect("PYD4 必须能切出词对");
        assert!(outcome.pairs > 0, "词对数必须非零");
        assert!(outcome.baseline_keys > 0, "基线按键必须非零");
        assert!(outcome.report().contains("相邻词对"));
        let _ = std::fs::remove_file(train);
        let _ = std::fs::remove_file(test);
    }

    /// 空词典不能装出一张空读音表继续跑。
    #[test]
    fn empty_dictionary_has_no_readings() {
        let (dict, _) = Dictionary::from_text("");
        assert!(word_keys(&dict).is_empty());
    }
}
