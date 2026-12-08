//! 把 PYD2 词典转成二进制词典(PYD4),并报体积与查询耗时。
//!
//! `cargo run -p lueying-dict --release --example pyd3 -- in.pyd out.pyd4`
//! 只给输入路径时只报体积,不写文件。
//!
//! 文件名留着历史的 `pyd3`,产物已经是 `Dictionary3::pack` 写出的 PYD4 ——
//! 现在只有一种可写的二进制格式。

use std::time::Instant;

use lueying_dict::lib3::from_pyd2;
use lueying_dict::{Dictionary, Dictionary3, Unit};

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(input) = args.next() else {
        eprintln!("用法: pyd3 <pyd2 输入> [pyd3 输出]");
        return Ok(());
    };
    let (dict, bad) = Dictionary::from_path(std::path::Path::new(&input))?;
    println!("PYD2 {} 条,坏行 {bad}", dict.len());

    let started = Instant::now();
    let words = from_pyd2(
        dict.iter()
            .map(|e| (e.word.to_string(), e.key.to_string(), e.freq)),
    );
    println!("{:?} 合并同词形 → {} 词", started.elapsed(), words.len());

    let started = Instant::now();
    let packed = Dictionary3::pack(&words);
    let packed_at = started.elapsed();
    let three = Dictionary3::from_bytes(lueying_dict::Backing::Owned(packed.clone())).unwrap();
    let size3 = packed.len() as f64 / (1 << 20) as f64;
    let size2 = std::fs::metadata(&input)?.len() as f64 / (1 << 20) as f64;
    println!(
        "{packed_at:?} 打包 → {:.2} MiB(档位 {:.2} MiB,省 {:.0}%),{} 词,词频总和 {}",
        size3,
        size2,
        100.0 * (1.0 - size3 / size2),
        three.len(),
        three.total_weight()
    );

    if let Some(out) = args.next() {
        std::fs::write(&out, &packed)?;
        println!("写入 {out}");
    }

    // 用词典自己的词频最高的若干键做查询延迟抽样:每个词按「逐字规范读音」查一遍。
    let started = Instant::now();
    let mut hits = 0usize;
    let mut probes = 0usize;
    for entry in dict.iter().take(200_000) {
        let syllables: Vec<&str> = entry.key.split('\'').collect();
        if syllables.len() != entry.word.chars().count() {
            continue;
        }
        let units: Vec<Unit<'_>> = syllables.iter().map(|s| Unit::full(s)).collect();
        probes += 1;
        if three.lookup(&units).iter().any(|m| m.word == entry.word) {
            hits += 1;
        }
    }
    let elapsed = started.elapsed();
    println!(
        "{probes} 次查询 {elapsed:?}({:?}/次),召回 {hits}/{probes} = {:.2}%",
        elapsed / probes.max(1) as u32,
        100.0 * hits as f64 / probes.max(1) as f64
    );
    Ok(())
}
