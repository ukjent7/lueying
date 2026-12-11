//! 转换准确率实验口:同一份语料同时报引擎原序、8M 同步、25M 停顿三档,
//! 并按「词/短语/整句 × 有无上文 × 全拼/简拼/混合」分组。
//!
//! 共享语料基准(`shared`)只产出逐条结果且不带上文列,汇总口径在 Python 里。
//! 个人化实验需要一个固定、可在改前改后重复调用的对照,所以这里把分组与
//! P@1/P@5 一起固定下来;它不改产品代码,学习默认关闭。
//!
//! 用法:
//! `lueying-bench conversion --dict <主词典> [--gram <搭配表>] [--rerank-dir <模型目录>]
//!  --corpus <语料.tsv> [--limit <条数>]`

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use lueying_core::{Engine, Fuzzy};
use lueying_rerank::Rerank;

use crate::bench;
use crate::shared::{self, Score};
use crate::typing;

pub(crate) fn group_of(category: &str) -> (&'static str, &'static str) {
    let mut parts = category.split('-');
    let unit = match parts.next() {
        Some("word") => "词级",
        Some("chunk") => "短语/分段",
        Some("clause") => "整句",
        _ => "其它",
    };
    let reading = match parts.next() {
        Some("full") => "全拼",
        Some("initials") => "简拼",
        Some("mixed") => "混合",
        _ => "其它",
    };
    (unit, reading)
}

#[derive(Default, Clone, Copy)]
struct Bucket {
    engine: Score,
    eight: Score,
    settled: Score,
}

/// 一行逐条结果;上下文只记长度与是否为空,不把用户原文再抄一份。
struct Row {
    category: String,
    input: String,
    expected: String,
    context_chars: usize,
    context_empty: bool,
    rank_engine: i64,
    ms_typing: f64,
    rank_8m: i64,
    rank_settled: i64,
    ms_8m: f64,
    ms_25m: f64,
}

fn write_group(out: &mut String, title: &str, groups: &[(&str, Bucket)], with_rerank: bool) {
    let _ = writeln!(
        out,
        "## {title}\n\n| 分组 | 样本 | 引擎 P@1 | 引擎 P@5 | 8M P@1 | 8M P@5 | 25M P@1 | 25M P@5 |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---:|");
    // 没有模型时后四列是「-」,不能写成 0%(会读成测得 0 分)。
    let cell = |score: f64| {
        if with_rerank {
            format!("{score:.1}%")
        } else {
            "-".to_string()
        }
    };
    for (name, bucket) in groups {
        let _ = writeln!(
            out,
            "| {name} | {} | {:.1}% | {:.1}% | {} | {} | {} | {} |",
            bucket.engine.total,
            bucket.engine.top1_rate(),
            bucket.engine.top5_rate(),
            cell(bucket.eight.top1_rate()),
            cell(bucket.eight.top5_rate()),
            cell(bucket.settled.top1_rate()),
            cell(bucket.settled.top5_rate()),
        );
    }
    out.push('\n');
}

/// 每档的计时序列,报告末尾统一取分位数。
#[derive(Default)]
struct Timings {
    typing: Vec<f64>,
    eight: Vec<f64>,
    settled: Vec<f64>,
}

/// 一条用例的三档名次与计时;`four/five` 为 `None` 时只报引擎原序。
fn measure(
    engine: &mut Engine,
    case: &shared::Case,
    four: &mut Option<Rerank>,
    five: &mut Option<Rerank>,
    timings: &mut Timings,
) -> (i64, i64, i64, f64, f64, f64) {
    typing::enter_context_fresh(engine, case.context);
    let typing_started = Instant::now();
    for c in case.input.chars() {
        let started = Instant::now();
        engine.process(typing::key_of(c));
        timings
            .typing
            .push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let ms_typing = typing_started.elapsed().as_secs_f64() * 1000.0;
    let expected = bench::normalize(case.expected);
    let rank_engine = shared::rank_of(engine, &expected);
    let (Some(four), Some(five)) = (four.as_mut(), five.as_mut()) else {
        return (rank_engine, rank_engine, rank_engine, ms_typing, 0.0, 0.0);
    };
    let ms_8m = shared::apply_sync(engine, four);
    let rank_8m = shared::rank_of(engine, &expected);
    let ms_25m = shared::apply_settled(engine, five, Some(four));
    let rank_settled = shared::rank_of(engine, &expected);
    timings.eight.push(ms_8m);
    timings.settled.push(ms_25m);
    (rank_engine, rank_8m, rank_settled, ms_typing, ms_8m, ms_25m)
}

pub fn run(args: &[String]) -> i32 {
    let (Some(dict_path), Some(corpus_path)) = (
        shared::value(args, "--dict"),
        shared::value(args, "--corpus"),
    ) else {
        eprintln!("conversion 需要 --dict 与 --corpus(可选 --gram、--rerank-dir、--limit)");
        return 2;
    };
    let limit = shared::value(args, "--limit")
        .and_then(|text| text.parse().ok())
        .unwrap_or(usize::MAX);
    let Some(dict) = shared::dict_or_exit(args) else {
        eprintln!("词典加载失败 {dict_path}");
        return 2;
    };
    let models = shared::models_or_warn(args);
    let gram = shared::gram_of(args);
    let (cases, malformed) = match shared::load_cases(corpus_path) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("读语料失败 {corpus_path}: {error}");
            return 2;
        }
    };
    if cases.is_empty() {
        eprintln!("语料没有可用条目 {corpus_path}");
        return 2;
    }
    let mut timings = Timings::default();
    let mut four = models.as_ref().map(|models| Rerank::new(&models.four));
    let mut five = models.as_ref().map(|models| Rerank::new(&models.five));
    let mut rows = Vec::with_capacity(cases.len().min(limit));
    for case in cases.iter().take(limit) {
        let mut engine = bench::make_engine(&dict, &gram, Fuzzy::auto());
        engine.set_learning(false);
        let (rank_engine, rank_8m, rank_settled, ms_typing, ms_8m, ms_25m) =
            measure(&mut engine, case, &mut four, &mut five, &mut timings);
        rows.push(Row {
            category: case.category.to_string(),
            input: case.input.to_string(),
            expected: case.expected.to_string(),
            context_chars: case.context.chars().count(),
            context_empty: case.context.is_empty(),
            rank_engine,
            ms_typing,
            rank_8m,
            rank_settled,
            ms_8m,
            ms_25m,
        });
    }

    // 三套分组:单元、阅读形态、单元 × 上文;外加总数。
    let mut by_unit: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_reading: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut by_context: BTreeMap<String, Bucket> = BTreeMap::new();
    let mut all = Bucket::default();
    for row in &rows {
        let (unit, reading) = group_of(&row.category);
        let context = if row.context_empty {
            "无上文"
        } else {
            "有上文"
        };
        let keys = [
            (&mut by_unit, unit.to_string()),
            (&mut by_reading, reading.to_string()),
            (&mut by_context, format!("{unit}/{context}")),
        ];
        for (groups, name) in keys {
            let bucket = groups.entry(name).or_default();
            bucket.engine.add(row.rank_engine);
            bucket.eight.add(row.rank_8m);
            bucket.settled.add(row.rank_settled);
        }
        all.engine.add(row.rank_engine);
        all.eight.add(row.rank_8m);
        all.settled.add(row.rank_settled);
    }

    let name = Path::new(corpus_path)
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let mut out = format!(
        "# 转换准确率实验({name})\n\n语料 {corpus_path},{} 条,坏行 {malformed};学习关闭,固定分词与重排门控。\n\n",
        rows.len()
    );
    let with_rerank = models.is_some();
    write_group(&mut out, "按单元", &[("全部", all)], with_rerank);
    for (title, map) in [
        ("按单元细类", &by_unit),
        ("按阅读形态", &by_reading),
        ("按单元 × 上文", &by_context),
    ] {
        let groups: Vec<(&str, Bucket)> = map.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        write_group(&mut out, title, &groups, with_rerank);
    }
    let (p50, p95, p99) = shared::triptych(&timings.typing);
    let _ = writeln!(
        out,
        "## 延迟(逐键,不含重排)\n\n| 指标 | 毫秒 |\n|---|---:|\n| 按键数 | {} |\n| p50 | {p50:.2} |\n| p95 | {p95:.2} |\n| p99 | {p99:.2} |",
        timings.typing.len(),
    );
    if with_rerank {
        let (e50, e95, e99) = shared::triptych(&timings.eight);
        let (f50, f95, f99) = shared::triptych(&timings.settled);
        let _ = writeln!(
            out,
            "\n| 重排 | p50 | p95 | p99 |\n|---|---:|---:|---:|\n| 8M 同步 | {e50:.2} | {e95:.2} | {e99:.2} |\n| 25M 停顿 | {f50:.2} | {f95:.2} | {f99:.2} |"
        );
    }
    let _ = std::fs::create_dir_all("target/bench");
    let raw_path = format!("target/bench/conversion-{name}.tsv");
    let mut raw = String::from(
        "category\tinput\texpected\tcontext_chars\tcontext_empty\trank_engine\trank_8m\trank_settled\tms_typing\tms_8m\tms_25m\n",
    );
    for row in &rows {
        let (ms_8m, ms_25m) = (row.ms_8m, row.ms_25m);
        let _ = writeln!(
            raw,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{ms_8m:.3}\t{ms_25m:.3}",
            row.category,
            row.input.replace(['\t', '\n'], " "),
            row.expected.replace(['\t', '\n'], " "),
            row.context_chars,
            u8::from(row.context_empty),
            row.rank_engine,
            row.rank_8m,
            row.rank_settled,
            row.ms_typing,
        );
    }
    if let Err(error) = std::fs::write(&raw_path, raw) {
        eprintln!("写 {raw_path} 失败: {error}");
        return 1;
    }
    let md_path = format!("target/conversion-{name}.md");
    let _ = std::fs::write(&md_path, &out);
    print!("{out}\n逐条结果: {raw_path}\n报告: {md_path}\n");
    0
}
