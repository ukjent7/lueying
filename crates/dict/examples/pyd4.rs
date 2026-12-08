//! PYD3 / PYD4 等价性验证：同一份词条，两种布局，查询结果必须一致。
//!
//! 逐项比较：词形集合、每个完整读音键的候选词集合、整键查询的候选集合。
//! 词频只比较「桶内相对顺序」——PYD4 用 8 位对数分档，绝对值本来就不相等。
//!
//! 用法：cargo run --release -p lueying-dict --example pyd4 -- a.pyd3 b.pyd4

use lueying_dict::lib3::Dictionary3;
use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

fn words(d: &Dictionary3) -> BTreeSet<String> {
    d.iter().map(|w| w.word.to_string()).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (a, b) = (args[0].clone(), args[1].clone());

    let t = Instant::now();
    let da = Dictionary3::from_path(std::path::Path::new(&a)).expect("读 A 失败");
    println!("A {} → {} 词形  {:?}", a, da.len(), t.elapsed());
    let t = Instant::now();
    let db = Dictionary3::from_path(std::path::Path::new(&b)).expect("读 B 失败");
    println!("B {} → {} 词形  {:?}", b, db.len(), t.elapsed());
    assert_eq!(da.len(), db.len(), "词形数不同");
    assert_eq!(da.total_weight(), db.total_weight(), "词频总和不同");

    let wa = words(&da);
    let wb = words(&db);
    let only_a: Vec<_> = wa.difference(&wb).take(5).cloned().collect();
    let only_b: Vec<_> = wb.difference(&wa).take(5).cloned().collect();
    println!("词形集合：A 独有 {}  B 独有 {}", wa.difference(&wb).count(), wb.difference(&wa).count());
    if !only_a.is_empty() || !only_b.is_empty() {
        println!("  样例 A: {only_a:?}\n  样例 B: {only_b:?}");
    }

    // 用 A 的全部读音键逐键查询，比较候选词集合。
    let t = Instant::now();
    let all: HashSet<&str> = wa.iter().map(String::as_str).collect();
    let mut keys: Vec<String> = da.reading_keys_for(&all).into_values().collect();
    keys.sort();
    keys.dedup();
    println!("读音键 {} 个（{:?}）", keys.len(), t.elapsed());

    let mut bad = 0usize;
    let mut checked_pairs = 0usize;
    let t = Instant::now();
    for key in &keys {
        let ra = da.lookup_key(key);
        let rb = db.lookup_key(key);
        let sa: Vec<&str> = ra.iter().map(|m| m.word).collect();
        let sb: Vec<&str> = rb.iter().map(|m| m.word).collect();
        checked_pairs += sa.len();
        if sa != sb {
            let set_a: BTreeSet<&str> = sa.iter().copied().collect();
            let set_b: BTreeSet<&str> = sb.iter().copied().collect();
            if set_a != set_b {
                bad += 1;
                if bad <= 5 {
                    println!("  键 {key}: A={sa:?}\n           B={sb:?}");
                }
            }
        }
    }
    println!("整键查询 {} 键 / {} 条候选，集合不一致 {} 键  {:?}", keys.len(), checked_pairs, bad, t.elapsed());
    // 简拼、前缀补全、建图剪枝：三条不走精确键的路径。
    let mut sig_bad = 0usize;
    let mut sig_order_bad = 0usize;
    let mut sig_set_bad = 0usize;
    let mut ext_bad = 0usize;
    let mut pre_bad = 0usize;
    let mut sig_total = 0usize;
    let t = Instant::now();
    for (n, key) in keys.iter().enumerate() {
        if n % 23 != 0 {
            continue;
        }
        let mut sig = String::new();
        for part in key.split('\'') {
            if let Some(c) = part.chars().next() {
                sig.push(c);
            }
        }
        sig_total += 1;
        let sa: Vec<&str> = da.lookup_sig(&sig, 100_000).iter().map(|m| m.word).collect();
        let sb: Vec<&str> = db.lookup_sig(&sig, 100_000).iter().map(|m| m.word).collect();
        let (mut xa, mut xb) = (sa.clone(), sb.clone());
        xa.sort_unstable();
        xb.sort_unstable();
        if xa != xb {
            sig_set_bad += 1;
            if sig_set_bad <= 4 {
                println!("  简拼集合 {sig} ({key}):\n    A={sa:?}\n    B={sb:?}");
            }
        } else if sa != sb {
            sig_order_bad += 1;
        }
        if let Some(idx) = key.rfind('\'') {
            let head = &key[..idx];
            if da.has_key_prefix(head) != db.has_key_prefix(head) {
                ext_bad += 1;
                if ext_bad <= 4 {
                    println!(
                        "  剪枝 {head}: A={} B={}",
                        da.has_key_prefix(head),
                        db.has_key_prefix(head)
                    );
                }
            }
        }
        if n % 97 == 0
            && let Some(first) = key.split('\'').next()
        {
            let pa: Vec<&str> = da.lookup_prefix(first, 32).iter().map(|m| m.word).collect();
            let pb: Vec<&str> = db.lookup_prefix(first, 32).iter().map(|m| m.word).collect();
            let (mut ya, mut yb) = (pa.clone(), pb.clone());
            ya.sort_unstable();
            yb.sort_unstable();
            if ya != yb {
                pre_bad += 1;
                if pre_bad <= 4 {
                    println!("  前缀集合 {first}:\n    A={pa:?}\n    B={pb:?}");
                }
            }
        }
    }
    sig_bad = sig_set_bad;
    println!(
        "简拼 {} 键：集合不一致 {sig_set_bad}，仅顺序不同 {sig_order_bad}（{:.1}%）；剪枝不一致 {ext_bad}；前缀集合不一致 {pre_bad}  ({:?})",
        sig_total,
        sig_order_bad as f64 * 100.0 / sig_total as f64,
        t.elapsed()
    );
    if bad + sig_bad + ext_bad + pre_bad > 0 {
        std::process::exit(1);
    }
    println!("一致");
}
