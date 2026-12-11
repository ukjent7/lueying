//! 个性化实验口:同一初始档案,比较 flat(冻结)与 primed(在线学习)。
//!
//! 与 `learn-sim` 的区别:
//! - `learn-sim` 报新词、误选、衰减、用户整句收益与对开发集的副作用;
//! - 这里固定「先训练档案,再在留出语料上按时间顺序逐条先测后学」的口径,
//!   同时报 Top-1/P@5、逐条配对翻转与成功条件下的选词/翻页成本。
//!
//! 产品链路与共享语料基准一致:8M 有上文同步、25M 停顿。每次测量都先量分,
//! 再让模拟用户按最长前缀逐段上屏;上屏过程就是学习过程。
//!
//! 用法:
//! `lueying-bench personalize --dict <主词典> --test <语料> [--train <语料>]
//!  [--gram <搭配表>] [--rerank-dir <模型目录>] [--repeats N] [--limit N]`

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use lueying_core::{Engine, set_sim_now};
use lueying_rerank::Rerank;

use crate::bench;
use crate::conversion::group_of;
use crate::shared::{self, Case, Score};
use crate::typing::{self, PageSize};

const DAY: u64 = 86_400;
const BASE: u64 = 1_800_000_000;

type Ctx = shared::Inputs;

#[derive(Default, Clone, Copy)]
struct Tally {
    hits: Score,
    picks: i64,
    pages: i64,
    unreachable: usize,
}

impl Tally {
    fn add(&mut self, rank: i64, cost: (i64, i64)) {
        self.hits.add(rank);
        if cost.0 >= 0 {
            self.picks += cost.0;
            self.pages += cost.1;
        } else {
            self.unreachable += 1;
        }
    }

    fn merge(&mut self, other: Self) {
        self.hits.merge(other.hits);
        self.picks += other.picks;
        self.pages += other.pages;
        self.unreachable += other.unreachable;
    }

    fn avg_cost(self) -> f64 {
        (self.picks + self.pages) as f64 / (self.hits.total - self.unreachable) as f64
    }
}

#[derive(Default, Clone, Copy)]
struct Flips {
    improved: [usize; 2],
    regressed: [usize; 2],
}

impl Flips {
    fn add(&mut self, before: i64, after: i64) {
        for (i, k) in [1, 5].into_iter().enumerate() {
            let was = (0..k).contains(&before);
            let now = (0..k).contains(&after);
            self.improved[i] += usize::from(now && !was);
            self.regressed[i] += usize::from(was && !now);
        }
    }
}

struct EngineSet {
    engine: Engine,
    four: Rerank,
    five: Rerank,
}

impl EngineSet {
    fn new(ctx: &Ctx, profile: Option<&str>, learning: bool) -> Self {
        let mut engine = ctx.engine(learning);
        if let Some(profile) = profile {
            engine.import_user(profile);
        }
        Self {
            engine,
            four: Rerank::new(&ctx.pair().four),
            five: Rerank::new(&ctx.pair().five),
        }
    }

    /// 设置上文并逐键输入;返回 8M/25M 重排后的期望名次。
    fn measure(&mut self, case: &Case) -> i64 {
        typing::type_fresh(&mut self.engine, case.context, case.input);
        let expected = bench::normalize(case.expected);
        shared::apply_rerank(&mut self.engine, &mut self.four, &mut self.five, &expected);
        shared::rank_of(&self.engine, &expected)
    }

    fn cost(&mut self, case: &Case) -> (i64, i64) {
        typing::input_cost(
            &mut self.engine,
            &bench::normalize(case.expected),
            PageSize::Fixed,
        )
    }
}

fn load_cases(path: &str) -> Vec<Case<'static>> {
    match shared::load_cases(path) {
        Ok((cases, _)) => cases,
        Err(error) => {
            eprintln!("{error}");
            Vec::new()
        }
    }
}

fn seed(ctx: &Ctx, profile: &[Case]) -> String {
    let mut set = EngineSet::new(ctx, None, true);
    for (index, case) in profile.iter().enumerate() {
        set_sim_now(BASE + index as u64 * DAY);
        set.measure(case);
        set.cost(case);
    }
    set.engine.export_user()
}

fn cost_label(tally: Tally) -> String {
    if tally.hits.total == tally.unreachable {
        "-".into()
    } else {
        format!("{:.2}", tally.avg_cost())
    }
}

fn write_score(out: &mut String, label: &str, tally: Tally) {
    let _ = writeln!(
        out,
        "| {label} | {} | {:.1}% | {:.1}% | {} | {} |",
        tally.hits.total,
        tally.hits.top1_rate(),
        tally.hits.top5_rate(),
        cost_label(tally),
        tally.unreachable,
    );
}

pub fn run(args: &[String]) -> i32 {
    let (Some(dict_path), Some(test_path)) =
        (shared::value(args, "--dict"), shared::value(args, "--test"))
    else {
        eprintln!("personalize 需要 --dict 与 --test(可选 --train、--gram、--rerank-dir)");
        return 2;
    };
    let repeats = shared::value(args, "--repeats")
        .and_then(|text| text.parse().ok())
        .unwrap_or(1usize);
    let limit = shared::value(args, "--limit")
        .and_then(|text| text.parse().ok())
        .unwrap_or(usize::MAX);
    if repeats == 0 {
        eprintln!("--repeats 必须大于 0");
        return 2;
    }
    let ctx = match shared::Inputs::load(args) {
        Ok(inputs) => inputs,
        Err(error) => {
            eprintln!("词典加载失败 {dict_path}: {error}");
            return 2;
        }
    };
    if ctx.models.is_none() {
        eprintln!("personalize 需要 --rerank-dir(产品链路包含 8M/25M)");
        return 2;
    }
    let test: Vec<Case> = load_cases(test_path).into_iter().take(limit).collect();
    if test.is_empty() {
        eprintln!("测试语料没有可用条目 {test_path}");
        return 2;
    }
    // `--train` 可重复出现:按命令行顺序合并多份历史日志。
    let mut profile: Vec<Case> = Vec::new();
    for (at, arg) in args.iter().enumerate() {
        if arg == "--train"
            && let Some(path) = args.get(at + 1)
        {
            profile.extend(load_cases(path));
        }
    }
    let saved = seed(&ctx, &profile);

    // 对照组:每条测试用例一个新引擎,导入同一份档案;在线不学习。
    // 实验组:一条时间线,测完就按正确选择上屏(学习)。
    let mut flat_rounds: Vec<Tally> = vec![Tally::default(); repeats];
    let mut primed_rounds: Vec<Tally> = vec![Tally::default(); repeats];
    let mut total_flips = Flips::default();
    let mut flips_by_round = vec![Flips::default(); repeats];
    let mut by_group: BTreeMap<String, (Tally, Tally)> = BTreeMap::new();
    let mut online = EngineSet::new(&ctx, Some(&saved), true);
    let mut day = 0u64;
    for round in 0..repeats {
        for case in &test {
            set_sim_now(BASE + day * DAY);
            day += 1;
            let (flat_rank, flat_cost) = {
                let mut set = EngineSet::new(&ctx, Some(&saved), false);
                let rank = set.measure(case);
                (rank, set.cost(case))
            };
            set_sim_now(BASE + day * DAY);
            let primed_rank = online.measure(case);
            let primed_cost = online.cost(case);
            flat_rounds[round].add(flat_rank, flat_cost);
            primed_rounds[round].add(primed_rank, primed_cost);
            total_flips.add(flat_rank, primed_rank);
            flips_by_round[round].add(flat_rank, primed_rank);
            let (unit, reading) = group_of(case.category);
            let entry = by_group.entry(format!("{unit}/{reading}")).or_default();
            entry.0.add(flat_rank, flat_cost);
            entry.1.add(primed_rank, primed_cost);
        }
    }
    let (mut flat_total, mut primed_total) = (Tally::default(), Tally::default());
    for (flat, primed) in flat_rounds.iter().zip(&primed_rounds) {
        flat_total.merge(*flat);
        primed_total.merge(*primed);
    }
    let name = Path::new(test_path)
        .file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    let mut out = format!(
        "# 个性化时间序模拟({name})\n\n档案 {} 条,测试 {} 条 × {} 遍;学习关闭/开启只影响用户词库,引擎与重排门控相同。\n\n",
        profile.len(),
        test.len(),
        repeats
    );
    let _ = writeln!(
        out,
        "## 汇总\n\n| 组 | 观测 | P@1 | P@5 | 成功时平均选词+翻页 | 打不出 |\n|---|---:|---:|---:|---:|---:|"
    );
    write_score(&mut out, "flat(档案,不学测试)", flat_total);
    write_score(&mut out, "primed(档案 + 在线学习)", primed_total);
    for (i, delta) in [
        primed_total.hits.top1_rate() - flat_total.hits.top1_rate(),
        primed_total.hits.top5_rate() - flat_total.hits.top5_rate(),
    ]
    .into_iter()
    .enumerate()
    {
        let (wins, losses) = (total_flips.improved[i], total_flips.regressed[i]);
        let _ = writeln!(
            out,
            "\n逐条配对:P@{} 进步 {wins},退步 {losses},净 {delta:+.1} 个百分点。",
            [1, 5][i]
        );
    }
    let _ = writeln!(
        out,
        "\n同一档案沿时间线在线学习;跨遍复用题目。独立题数至多 {},不基于这些翻转数做显著性推断。\n",
        test.len()
    );
    let _ = writeln!(
        out,
        "## 分遍\n\n| 遍 | n | flat P@1 | primed P@1 | flat P@5 | primed P@5 | P@1 进/退 | P@5 进/退 | flat 成功成本 | primed 成功成本 |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for (round, (flat, primed)) in flat_rounds.iter().zip(&primed_rounds).enumerate() {
        let flips = flips_by_round[round];
        let _ = writeln!(
            out,
            "| {} | {} | {:.1}% | {:.1}% | {:.1}% | {:.1}% | {}/{} | {}/{} | {} | {} |",
            round + 1,
            flat.hits.total,
            flat.hits.top1_rate(),
            primed.hits.top1_rate(),
            flat.hits.top5_rate(),
            primed.hits.top5_rate(),
            flips.improved[0],
            flips.regressed[0],
            flips.improved[1],
            flips.regressed[1],
            cost_label(*flat),
            cost_label(*primed)
        );
    }
    let _ = writeln!(
        out,
        "\n## 分组(按单元/阅读形态)\n\n| 组 | n | flat P@1 | primed P@1 | Δ | flat 成功成本 | primed 成功成本 |\n|---|---:|---:|---:|---:|---:|---:|"
    );
    for (group, (flat, primed)) in &by_group {
        let _ = writeln!(
            out,
            "| {group} | {} | {:.1}% | {:.1}% | {:+.1} | {} | {} |",
            flat.hits.total,
            flat.hits.top1_rate(),
            primed.hits.top1_rate(),
            primed.hits.top1_rate() - flat.hits.top1_rate(),
            cost_label(*flat),
            cost_label(*primed)
        );
    }
    let _ = std::fs::create_dir_all("target");
    let path = format!("target/personalize-{name}.md");
    let _ = std::fs::write(&path, &out);
    print!("{out}\n报告: {path}\n");
    0
}
