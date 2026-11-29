//! Offline comparison of a right word after its left word vs. after a break.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead};
use std::path::PathBuf;

use lueying_rerank::{Model, Rerank};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = PathBuf::from(std::env::args_os().nth(1).ok_or("expected model dir")?);
    let vocab: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("rerank-8m.vocab.json"))?)?;
    let chars: BTreeSet<char> = vocab["tokens"]
        .as_array()
        .ok_or("expected tokens")?
        .iter()
        .filter_map(|v| {
            v.as_str()
                .filter(|s| s.chars().count() == 1)?
                .chars()
                .next()
        })
        .collect();
    let mut lm = Rerank::new(&Model::load_keystroke_dir(&dir, "rerank-8m")?);
    if std::env::args().nth(2).as_deref() == Some("--surface") {
        let lines = io::stdin().lock().lines().collect::<io::Result<Vec<_>>>()?;
        let known: Vec<_> = lines
            .iter()
            .filter(|s| !s.is_empty() && s.chars().all(|c| chars.contains(&c)))
            .map(String::as_str)
            .collect();
        for batch in known.chunks(32) {
            for (text, score) in batch.iter().zip(lm.scores("", batch)) {
                println!("{text}\t{score}");
            }
        }
        return Ok(());
    }
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let (left, right) = line.split_once('\t').ok_or("expected left<TAB>right")?;
        if left.is_empty() || right.is_empty() || left.chars().chain(right.chars()).count() > 5 {
            return Err("expected a short junction".into());
        }
        if left
            .chars()
            .chain(right.chars())
            .all(|c| chars.contains(&c))
        {
            groups
                .entry(left.to_owned())
                .or_default()
                .insert(right.to_owned());
        }
    }
    for (left, rights) in groups {
        let words: Vec<_> = rights.iter().map(String::as_str).collect();
        let adjacent = lm.scores(&left, &words);
        let broken = lm.scores(&format!("{left}。"), &words);
        let isolated = lm.scores("", &words);
        for (i, right) in words.into_iter().enumerate() {
            println!(
                "{left}\t{right}\t{}\t{}\t{}",
                adjacent[i], broken[i], isolated[i]
            );
        }
    }
    Ok(())
}
