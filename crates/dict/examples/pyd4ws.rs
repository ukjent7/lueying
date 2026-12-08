//! 词典工作集探针：分阶段读 VmRSS，且自身分配有界。
//!
//! 一次只跑一份词典（同进程跑两份会互相污染）。
//! 用法：cargo run --release -p lueying-dict --example pyd4ws -- main.pyd3

use lueying_dict::lib3::Dictionary3;
use std::collections::HashSet;
use std::time::Instant;

fn rss_kib() -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.trim().trim_end_matches(" kB").trim().parse().unwrap_or(0);
        }
    }
    0
}

const SAMPLE: usize = 30_000;

/// 只统计映射自该文件的页（mmap 真实常驻），排除堆分配。
fn file_rss_kib(path: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/self/smaps").unwrap_or_default();
    let mut inside = false;
    let mut total = 0u64;
    for line in text.lines() {
        // 映射头形如 "7f2c-7f3d r--p 00000000 fd:01 123 /path"。
        let head = line.split(' ').next().unwrap_or("");
        if head.contains('-') && head.len() > 8 {
            inside = line.contains(path);
            continue;
        }
        if inside && let Some(rest) = line.strip_prefix("Rss:") {
            total += rest.trim().trim_end_matches(" kB").trim().parse::<u64>().unwrap_or(0);
        }
    }
    total
}

fn main() {
    let path = std::env::args().nth(1).expect("缺少词典路径");
    let before = rss_kib();
    let t = Instant::now();
    let d = Dictionary3::from_path(std::path::Path::new(&path)).expect("读词典失败");
    let load = t.elapsed();
    let after_load = rss_kib();

    // 走一遍全部记录与词池（不持有任何副本）。
    let t = Instant::now();
    let words = d.iter().count();
    let walk = t.elapsed();
    let after_walk = rss_kib();

    // 抽 3 万词反查读音再逐键查，触到桶位图/桶表与记录。
    let sample: Vec<String> = d.iter().take(SAMPLE).map(|w| w.word.to_string()).collect();
    let set: HashSet<&str> = sample.iter().map(String::as_str).collect();
    let keys: Vec<String> = d.reading_keys_for(&set).into_values().collect();
    let t = Instant::now();
    let mut hits = 0usize;
    for k in &keys {
        hits += d.lookup_key(k).len();
    }
    let look = t.elapsed();
    let after_look = rss_kib();

    let dict_pages = file_rss_kib(&path);
    println!(
        "{path}\n  词形 {words} 采样键 {} 候选 {hits}\n  装载 {load:?} → RSS +{} KiB\n  全量走词 {walk:?} → RSS +{} KiB\n  采样查词 {look:?} → RSS +{} KiB\n  进程 RSS +{} KiB（基线 {before}）｜**词典映射页常驻 {dict_pages} KiB = {:.2} MiB**",
        keys.len(),
        after_load - before,
        after_walk - after_load,
        after_look - after_walk,
        after_look - before,
        dict_pages as f64 / 1024.0,
    );
}
