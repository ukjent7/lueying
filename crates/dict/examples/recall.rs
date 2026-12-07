//! 用真实选词与金标测召回,PYD2/PYD3 同一口径对照。
//!
//! `cargo run -p lueying-dict --release --example recall -- <字典> <gold.tsv> <user.tsv>`
//! 字典可以是 PYD2 或 PYD3:查询走 `Dictionary` 的分派,调用方不关心格式。
//!
//! 召回口径:用户打下的键(含缩写)能否检索到他实际选中的词。决策模型能重排候选,
//! 但看不见检索阶段就没进来的词,所以这是决策模型时代词典唯一还硬性的指标。

use std::time::Instant;

use lueying_dict::{Dictionary, Unit};

/// 把真实按键切成单元:撇号分隔,每段按整音节或简拼处理。
fn units_of(key: &str) -> Vec<Unit<'_>> {
    key.split('\'')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.len() > 1 && lueying_dict::syllables::is_syllable(s) {
                Unit::full(s)
            } else {
                Unit::abbrev(s)
            }
        })
        .collect()
}

/// 金标是连写拼音(`aibushishou`),要切成音节序列。
///
/// 取**音节最少**的切法:连写拼音里的字母总会被更长的音节吃掉,
/// 分成更多段反而更可能是错的(`aiguo` 是 `ai|guo`,不是 `ai|gu|o`)。
fn segments(plain: &str) -> Option<Vec<&str>> {
    fn walk<'a>(
        plain: &'a str,
        at: usize,
        acc: &mut Vec<&'a str>,
        best: &mut Option<Vec<&'a str>>,
    ) {
        if best.as_ref().is_some_and(|b| acc.len() >= b.len()) {
            return;
        }
        if at == plain.len() {
            *best = Some(acc.clone());
            return;
        }
        for len in (1..=6.min(plain.len() - at)).rev() {
            let piece = &plain[at..at + len];
            if lueying_dict::syllables::is_syllable(piece) {
                acc.push(piece);
                walk(plain, at + len, acc, best);
                acc.pop();
            }
        }
    }
    let mut best: Option<Vec<&str>> = None;
    walk(plain, 0, &mut Vec::new(), &mut best);
    best
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(dict_path), Some(gold), Some(user)) = (args.first(), args.get(1), args.get(2)) else {
        eprintln!("用法: recall <字典> <gold.tsv> <user.tsv>");
        return Ok(());
    };
    let (dict, _) = Dictionary::from_path(std::path::Path::new(dict_path))?;
    println!(
        "词典 {} 词,词频总和 {},{}",
        dict.len(),
        dict.total_weight(),
        if dict.is_modern() { "PYD3" } else { "PYD2" }
    );

    let mut gold_rows: Vec<(String, String)> = Vec::new();
    for line in std::fs::read_to_string(gold)?.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 3 && f[0].starts_with("w-") {
            gold_rows.push((f[1].to_lowercase(), f[2].to_string()));
        }
    }
    let mut user_rows: Vec<(String, String)> = Vec::new();
    for line in std::fs::read_to_string(user)?.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 3 && f[0] == "w" && f[2].chars().count() > 1 {
            let hanzi = f[2].chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
            if hanzi {
                user_rows.push((f[1].to_string(), f[2].to_string()));
            }
        }
    }

    for (name, rows) in [("金标", &gold_rows), ("真实选词", &user_rows)] {
        let started = Instant::now();
        let mut hit = 0;
        let mut sizes = Vec::with_capacity(rows.len());
        let mut miss: Vec<(String, String)> = Vec::new();
        let mut seen = 0usize;
        for (key, word) in rows.iter() {
            // 金标是连写拼音,真实按键已经带撇号;两种都切成音节单元。
            let units: Vec<Unit<'_>> = if key.contains('\'') {
                units_of(key)
            } else {
                match segments(key) {
                    Some(parts) => parts.iter().map(|p| Unit::full(p)).collect(),
                    None => continue,
                }
            };
            if units.is_empty() || units.len() > 8 {
                continue;
            }
            seen += 1;
            let found = dict.lookup(&units);
            sizes.push(found.len());
            if found.iter().any(|m| m.word == word) {
                hit += 1;
            } else if miss.len() < 12 {
                miss.push((key.clone(), word.clone()));
            }
        }
        let elapsed = started.elapsed();
        sizes.sort_unstable();
        let n = sizes.len();
        println!(
            "\n{name} {n} 条(可切分 {seen}) 召回 {hit}/{n} = {:.2}%  {elapsed:?}({:?}/条)",
            100.0 * hit as f64 / n.max(1) as f64,
            elapsed / n.max(1) as u32
        );
        println!(
            "  候选池 p50={} p90={} p99={} 最大={}",
            sizes[n / 2],
            sizes[n * 9 / 10],
            sizes[n * 99 / 100],
            sizes[n - 1]
        );
        for (k, w) in &miss {
            println!("    未命中 {k} → {w}");
        }
    }
    Ok(())
}
