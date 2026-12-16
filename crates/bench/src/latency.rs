//! 延迟 ABAB 对比:新旧两个基准二进制交替跑同一段产品链路,比较线程 CPU 时间。
//!
//! 墙钟时间会被邻居进程干扰;线程 CPU 时间只计本线程,交替运行让系统漂移落在两边,比值取中位数。
//! 被测的一次运行是内部子命令 `latency-probe`,打印 `cpu-ms=<数值>`,两个二进制都必须带它
//! (CI 用当前基准代码配父提交的引擎编旧版本)。CPU 时间取自 `/proc/thread-self/stat`,
//! 精度为一个时钟滴答(10 毫秒,USER_HZ=100),只支持 Linux。
//!
//! 用法:`lueying-bench latency --old <旧> --new <新> --dict .. --rerank-dir .. [--gram ..] [--rounds 6] [--cases 300]`

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use lueying_core::{Fuzzy, Key};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_rerank::Rerank;

use crate::bench;
use crate::rerank::{self, Models};
use crate::shared::{self, value};
use crate::typing;

const DEV: &str = include_str!("../../../dicts/eval-dev-v4.tsv");
const CLOCK_TICKS_PER_SEC: f64 = 100.0;
const DEFAULT_ROUNDS: usize = 6;
const DEFAULT_CASES: usize = 300;

/// 本线程到目前为止的 CPU 时间(毫秒)。
///
/// 优先用 `clock_gettime(CLOCK_THREAD_CPUTIME_ID)`:纳秒精度,单个按键的亚毫秒
/// 差异也读得出来。拿不到时退回 `/proc/thread-self/schedstat`,再退到
/// `/proc/thread-self/stat` 的时钟滴答(本机 4 毫秒一跳,只够累加整段会话)。
pub(crate) fn thread_cpu_ms() -> Option<f64> {
    // CLOCK_THREAD_CPUTIME_ID:本线程真正占用的 CPU,纳秒精度。`/proc` 里的两条都是
    // 按 jiffy 记账(本机 4 毫秒一跳),单个按键的亚毫秒差异会被量化掉,只够看整段会话。
    if let Some(ms) = thread_cpu_clock_ms() {
        return Some(ms);
    }
    if let Ok(sched) = std::fs::read_to_string("/proc/thread-self/schedstat")
        && let Some(ns) = sched
            .split_whitespace()
            .next()
            .and_then(|text| text.parse::<f64>().ok())
    {
        return Some(ns / 1_000_000.0);
    }
    let stat = std::fs::read_to_string("/proc/thread-self/stat").ok()?;
    // 括号后第 1 列是 state(第 3 列),utime、stime 分别是第 14、15 列,即这里的下标 11、12。
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let utime: f64 = fields.get(11)?.parse().ok()?;
    let stime: f64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) * 1000.0 / CLOCK_TICKS_PER_SEC)
}

/// `clock_gettime(CLOCK_THREAD_CPUTIME_ID)`,纳秒精度;非 Linux 或调用失败时返回 `None`。
///
/// 直接声明 C 符号,不额外引入 `libc`:这一个调用是基准里唯一需要的系统接口。
fn thread_cpu_clock_ms() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct Timespec {
            secs: i64,
            nanos: i64,
        }
        unsafe extern "C" {
            fn clock_gettime(clock: i32, at: *mut Timespec) -> i32;
        }
        const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
        let mut at = Timespec { secs: 0, nanos: 0 };
        // SAFETY:传的是本栈上的 `Timespec`,写满一个结构体;C 侧只读时钟 ID。
        if unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut at) } == 0 {
            return Some(at.secs as f64 * 1000.0 + at.nanos as f64 / 1e6);
        }
    }
    None
}

/// 探针的共用输入:主词典 + 可选搭配表 + 两档模型。
type ProbeInputs = (Arc<Dictionary>, Option<Arc<Gram>>, Models);

/// `latency-probe` 与 `keys` 的共用输入。
fn probe_inputs(args: &[String], dict_path: &str) -> Result<ProbeInputs, String> {
    let dict =
        shared::load_dict(args).map_err(|error| format!("词典加载失败 {dict_path}: {error}"))?;
    let gram = shared::gram_of(args);
    let dir = value(args, "--rerank-dir").unwrap_or_default();
    let models = shared::models_of(args)?.ok_or_else(|| format!("模型加载失败 {dir}"))?;
    Ok((dict, gram, models))
}

/// 被测的一次运行:加载模型之后,逐条跑产品链路(8M 与 25M 两档重排),报告这段的线程 CPU 时间。
pub fn probe(args: &[String]) -> i32 {
    let (Some(dict_path), Some(_)) = (value(args, "--dict"), value(args, "--rerank-dir")) else {
        eprintln!("latency-probe 需要 --dict 与 --rerank-dir");
        return 2;
    };
    let cases = value(args, "--cases")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CASES);
    let (dict, gram, models) = match probe_inputs(args, dict_path) {
        Ok(inputs) => inputs,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let mut engine = bench::make_engine(&dict, &gram, Fuzzy::auto());
    engine.set_learning(false);
    let mut four = Rerank::new(&models.four);
    let mut five = Rerank::new(&models.five);
    let picked: Vec<_> = shared::cases(DEV).0.into_iter().take(cases).collect();
    let Some(start) = thread_cpu_ms() else {
        eprintln!("本平台没有 /proc/thread-self/stat,无法计线程 CPU 时间");
        return 2;
    };
    for case in &picked {
        typing::type_fresh(&mut engine, case.context, case.input);
        let expected = bench::normalize(case.expected);
        shared::apply_rerank(&mut engine, &mut four, &mut five, &expected);
    }
    let end = thread_cpu_ms().unwrap_or(start);
    println!("cpu-ms={:.1}", end - start);
    0
}

/// 跑一次被测进程,取出它报告的 CPU 时间。
fn measure(bin: &str, args: &[String]) -> Result<f64, String> {
    let mut command = Command::new(bin);
    command.arg("latency-probe");
    for flag in ["--dict", "--gram", "--rerank-dir", "--cases"] {
        if let Some(text) = value(args, flag) {
            command.args([flag, text]);
        }
    }
    let output = command
        .output()
        .map_err(|error| format!("{bin}: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("cpu-ms=")?.parse().ok())
        .ok_or_else(|| {
            format!(
                "{bin} 没有输出 cpu-ms:{}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })
}

/// 报告单元格:统一两位小数。
fn show(ms: f64) -> String {
    format!("{ms:.2}")
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    }
}

/// 驱动:旧、新交替各跑 `rounds` 轮,报告中位数与逐轮比值(新 / 旧)。
pub fn run(args: &[String]) -> i32 {
    let (Some(old), Some(new)) = (value(args, "--old"), value(args, "--new")) else {
        eprintln!("latency 需要 --old 与 --new 两个基准二进制");
        return 2;
    };
    let rounds = value(args, "--rounds")
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_ROUNDS);
    let (mut old_ms, mut new_ms) = (Vec::new(), Vec::new());
    for _ in 0..rounds {
        for (bin, sink) in [(old, &mut old_ms), (new, &mut new_ms)] {
            match measure(bin, args) {
                Ok(ms) => sink.push(ms),
                Err(error) => {
                    eprintln!("{error}");
                    return 1;
                }
            }
        }
    }
    let ratios: Vec<f64> = old_ms.iter().zip(&new_ms).map(|(o, n)| n / o).collect();
    let (old_median, new_median) = (median(&mut old_ms), median(&mut new_ms));
    let ratio = median(&mut ratios.clone());
    let (min, max) = ratios
        .iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), r| (lo.min(*r), hi.max(*r)));
    let mut out = String::from(
        "## 延迟 ABAB(线程 CPU 时间,新旧交替)\n\n| 轮数 | 旧 中位数 | 新 中位数 | 比值(新/旧)中位数 | 逐轮比值范围 |\n|---|---:|---:|---:|---|\n",
    );
    let _ = writeln!(
        out,
        "| {rounds} | {old_median:.1} ms | {new_median:.1} ms | {ratio:.3} | {min:.3} – {max:.3} |"
    );
    print!("{out}");
    if std::fs::create_dir_all("target").is_ok() {
        let _ = std::fs::write("target/latency.md", &out);
    }
    0
}

/// 逐键延迟:同一会话连续打多句,上屏后保留上下文,模拟真实按键路径。
///
/// 每个字母记录三段时间:引擎重算、8M 同步决策、两者合计;墙钟之外再记本线程
/// CPU 时间(推理是单线程纯 Rust,线程 CPU 时长不受邻居进程调度影响)。句间不清
/// 上下文,这样上屏后的前缀缓存与候选续跑能跨句复用;对照改前/改后时只看同一
/// 语料、同一模型与同一门控。
pub fn keys(args: &[String]) -> i32 {
    let (Some(dict_path), Some(_)) = (value(args, "--dict"), value(args, "--rerank-dir")) else {
        eprintln!("keys 需要 --dict 与 --rerank-dir(可选 --gram、--corpus、--cases)");
        return 2;
    };
    let corpus_path = value(args, "--corpus").unwrap_or("dicts/eval-user-v4.tsv");
    let limit = value(args, "--cases")
        .and_then(|text| text.parse().ok())
        .unwrap_or(usize::MAX);
    let (dict, gram, models) = match probe_inputs(args, dict_path) {
        Ok(inputs) => inputs,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    let Some((cases, malformed)) = shared::cases_or_exit(corpus_path) else {
        return 2;
    };
    let mut engine = bench::make_engine(&dict, &gram, Fuzzy::auto());
    engine.set_learning(false);
    if let Some(context) = cases.iter().find(|case| !case.context.is_empty()) {
        engine.set_context(context.context);
    }
    let mut four = Rerank::new(&models.four);
    let mut core_ms = Vec::new();
    let mut eight_ms = Vec::new();
    let mut total_ms = Vec::new();
    let mut core_cpu = Vec::new();
    let mut eight_cpu = Vec::new();
    let mut total_cpu = Vec::new();
    let mut rows = String::from("input\texpected\trank\tkeys\tms_engine\tms_8m\tms_total\n");
    let mut per_key =
        String::from("case\tkey\tfirst\tengine_ms\tengine_cpu\teight_ms\teight_cpu\n");
    let (mut top1, mut total) = (0usize, 0usize);
    for case in cases.iter().take(limit) {
        engine.process(Key::Esc);
        let expected = bench::normalize(case.expected);
        let mut keys = 0usize;
        let mut case_engine = 0.0;
        let mut case_eight = 0.0;
        for c in case.input.chars() {
            let cpu_before = thread_cpu_ms().unwrap_or(0.0);
            let started = Instant::now();
            engine.process(typing::key_of(c));
            let core = started.elapsed().as_secs_f64() * 1000.0;
            let cpu_after_engine = thread_cpu_ms().unwrap_or(cpu_before);
            let mut eight = 0.0;
            let snap = rerank::snapshot(&engine);
            if !snap.context.is_empty() && !snap.texts.is_empty() {
                let texts: Vec<&str> = snap.texts.iter().map(String::as_str).collect();
                let started = Instant::now();
                let promote = four.decide(&snap.context, &texts, &snap.facts);
                eight = started.elapsed().as_secs_f64() * 1000.0;
                if let Some(index) = promote {
                    engine.promote(index);
                }
            }
            let cpu_after_eight = thread_cpu_ms().unwrap_or(cpu_after_engine);
            let total = started.elapsed().as_secs_f64() * 1000.0;
            core_ms.push(core);
            eight_ms.push(eight);
            total_ms.push(total);
            core_cpu.push(cpu_after_engine - cpu_before);
            eight_cpu.push(cpu_after_eight - cpu_after_engine);
            total_cpu.push(cpu_after_eight - cpu_before);
            let _ = writeln!(
                per_key,
                "{total}\t{keys}\t{}\t{core:.3}\t{:.3}\t{eight:.3}\t{:.3}",
                usize::from(keys == 0),
                cpu_after_engine - cpu_before,
                cpu_after_eight - cpu_after_engine,
            );
            case_engine += core;
            case_eight += eight;
            keys += 1;
        }
        let rank = shared::rank_of(&engine, &expected);
        top1 += usize::from(rank == 0);
        total += 1;
        let _ = writeln!(
            rows,
            "{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}",
            case.input.replace(['\t', '\n'], " "),
            case.expected.replace(['\t', '\n'], " "),
            rank,
            keys,
            case_engine,
            case_eight,
            case_engine + case_eight
        );
        // 上屏当前首选,上下文留给下一句;前缀词没吃完时再落定剩余组合。
        engine.process(Key::Space);
        if engine.composition().is_some() {
            engine.flush();
        }
    }
    let mut out = format!(
        "# 逐键延迟({corpus_path})\n\n{} 句(坏行 {malformed}),学习关闭;句间保留已上屏上下文。\n\n| 指标 | 引擎墙钟 | 8M 墙钟 | 合计墙钟 | 引擎 CPU | 8M CPU | 合计 CPU |\n|---|---:|---:|---:|---:|---:|---:|\n",
        total
    );
    // 四列 × 三个分位:各列排序一次,按行输出。
    let wall = [
        shared::triptych(&core_ms),
        shared::triptych(&eight_ms),
        shared::triptych(&total_ms),
    ];
    let cpu = [
        shared::triptych(&core_cpu),
        shared::triptych(&eight_cpu),
        shared::triptych(&total_cpu),
    ];
    for (row, at) in [("p50", 0), ("p95", 1), ("p99", 2)] {
        let [(w0, w1, w2), (c0, c1, c2)] = [wall[at], cpu[at]];
        let _ = writeln!(
            out,
            "| {row} | {} | {} | {} | {} | {} | {} |",
            show(w0),
            show(w1),
            show(w2),
            show(c0),
            show(c1),
            show(c2)
        );
    }
    let total_wall: f64 = total_ms.iter().sum();
    let _ = writeln!(
        out,
        "\n按键 {} 个,P@1 {top1}/{total} = {:.1}%。合计墙钟 {total_wall:.1} ms。",
        total_ms.len(),
        shared::percent(top1, total),
    );
    let _ = std::fs::create_dir_all("target/bench");
    let _ = std::fs::write("target/bench/keys.tsv", rows);
    let _ = std::fs::write("target/bench/keys-perkey.tsv", per_key);
    let _ = std::fs::write("target/keys.md", &out);
    let total_cpu: f64 = total_cpu.iter().sum::<f64>().max(0.0);
    println!(
        "keys-summary cases={total} keys={} top1={top1} wall-total-ms={total_wall:.1} cpu-total-ms={total_cpu:.1}",
        total_ms.len()
    );
    print!("{out}\n逐条结果: target/bench/keys.tsv / keys-perkey.tsv\n报告: target/keys.md\n");
    0
}

/// 前缀续算的触发面:同一条上下文,上屏(上下文变长)之后的那一次决策,冷启动重跑
/// 整段前缀 vs 会话里已有前缀续算,各花多少本线程 CPU。
///
/// 按键模型的窗口是 `context_chars` 字;上下文超过窗口后每次上屏都会左移窗口,
/// 新旧 token 序列不再有前缀关系,续算无从触发。这个探针把边界测出来:
/// `L + commit <= 窗口` 的行才该看到续算收益。
///
/// 用法:`lueying-bench prefix --rerank-dir <模型目录> [--corpus <语料>] [--samples 15]`
pub fn prefix(args: &[String]) -> i32 {
    let Some(rerank_dir) = value(args, "--rerank-dir") else {
        eprintln!("prefix 需要 --rerank-dir(可选 --corpus、--samples)");
        return 2;
    };
    let corpus_path = value(args, "--corpus").unwrap_or("dicts/eval-dev-v4.tsv");
    let samples = value(args, "--samples")
        .and_then(|text| text.parse().ok())
        .unwrap_or(15);
    let Ok(models) = rerank::load(Path::new(rerank_dir)) else {
        eprintln!("模型加载失败 {rerank_dir}");
        return 2;
    };
    let window = std::fs::read_to_string(Path::new(rerank_dir).join("rerank-8m.model.json"))
        .ok()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|json| json.get("context_chars").and_then(|v| v.as_u64()))
        .map_or(0, |v| v as usize);
    let Ok(body) = std::fs::read_to_string(corpus_path) else {
        eprintln!("读语料失败 {corpus_path}");
        return 2;
    };
    let (cases, _) = shared::cases(Box::leak(body.into_boxed_str()));
    let mut text = String::new();
    for case in &cases {
        let expected = bench::normalize(case.expected);
        text.push_str(&expected);
        if text.chars().count() >= 200 {
            break;
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let commit = 6usize;
    let words: Vec<String> = cases
        .iter()
        .map(|case| bench::normalize(case.expected))
        .filter(|word| word.chars().count() == 4)
        .take(2)
        .collect();
    if words.len() < 2 || chars.len() < 140 {
        eprintln!("语料太短,凑不出探针用的上下文与候选");
        return 2;
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let lengths = [8usize, 16, 24, 32, 40, 48, 56, 58, 60, 64, 72, 88, 104, 120];
    let mut out = String::from(
        "## 上屏后的前缀续算(8M,线程 CPU 中位数)\n\n| 前缀 L | 上屏后 L+6 | 窗口内 | 冷启动 ms | 续算 ms | 续算/冷启动 |\n|---:|---:|:---:|---:|---:|---:|\n",
    );
    let mut last_cold = 0.0;
    let mut last_warm = 0.0;
    for length in lengths {
        if length + commit > chars.len() {
            break;
        }
        let context: String = chars[..length].iter().collect();
        let target: String = chars[..length + commit].iter().collect();
        let mut cold = Vec::with_capacity(samples);
        let mut warm = Vec::with_capacity(samples);
        for _ in 0..samples {
            let started = thread_cpu_ms().unwrap_or(0.0);
            let mut rerank = Rerank::new(&models.four);
            rerank.scores(&target, &words);
            let done = thread_cpu_ms().unwrap_or(started);
            cold.push(done - started);

            let mut rerank = Rerank::new(&models.four);
            rerank.scores(&context, &words);
            let started = thread_cpu_ms().unwrap_or(0.0);
            rerank.scores(&target, &words);
            let done = thread_cpu_ms().unwrap_or(started);
            warm.push(done - started);
        }
        let cold_ms = median(&mut cold);
        let warm_ms = median(&mut warm);
        last_cold = cold_ms;
        last_warm = warm_ms;
        let inside = window > 0 && length + commit <= window;
        let _ = writeln!(
            out,
            "| {length} | {} | {} | {cold_ms:.3} | {warm_ms:.3} | {:.3} |",
            length + commit,
            if inside { "是" } else { "否" },
            warm_ms / cold_ms.max(1e-9)
        );
    }
    println!(
        "prefix-summary last-cold-ms={last_cold:.3} last-warm-ms={last_warm:.3} window={window} commit={commit}"
    );
    print!("{out}");
    0
}

/// 读 `/proc/self/status` 的 RSS / 峰值 RSS(KiB);非 Linux 返回 `None`。
fn memory_kb() -> Option<(u64, u64)> {
    let body = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| {
        body.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|text| text.parse::<u64>().ok())
    };
    Some((field("VmRSS:")?, field("VmHWM:")?))
}

fn quantiles(values: &[f64]) -> (f64, f64, f64) {
    shared::triptych(values)
}

fn load_assets(args: &[String]) -> Result<(Arc<Dictionary>, Option<Arc<Gram>>), String> {
    let dict = shared::load_dict(args)?;
    let gram = shared::gram_of(args);
    if gram.is_none()
        && let Some(path) = value(args, "--gram").or_else(|| value(args, "--collocation"))
    {
        return Err(format!("搭配表加载失败 {path}"));
    }
    require_assets(args, gram.as_deref())?;
    Ok((dict, gram))
}

/// 命令行开关:出现即算。
fn requested(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| arg == flag)
}

/// `--require-conditional` / `--require-index`:给了就必须真的加载成功。
///
/// `Gram::open` 对可选 LYCM 用 `.ok()` 加载,基准套件曾经可以在模型缺失时
/// 静默降级跑完。这份校验是性能验收的一部分:资产不对就不出数。
fn require_assets(args: &[String], gram: Option<&Gram>) -> Result<(), String> {
    if requested(args, "--require-conditional") && gram.and_then(Gram::conditional).is_none() {
        let status = gram.map_or("missing", |gram| gram.conditional_status().as_str());
        return Err(format!(
            "--require-conditional:字符模型 conditional.bin 未加载({status})"
        ));
    }
    if requested(args, "--require-index") && !conditional_index_loaded(gram) {
        let status = match gram {
            None => "未加载搭配表/条件模型",
            Some(gram) if gram.conditional().is_none() => "未加载条件模型",
            Some(gram) => match gram.conditional_index_status() {
                lueying_dict::gram::ConditionalIndexStatus::Missing => "索引缺失",
                lueying_dict::gram::ConditionalIndexStatus::Corrupt => "索引损坏已回退",
                lueying_dict::gram::ConditionalIndexStatus::Loaded => "索引已加载",
            },
        };
        return Err(format!(
            "--require-index:字符加速索引未加载({status},conditional={});",
            gram.map_or("missing", |gram| gram.conditional_status().as_str())
        ));
    }
    Ok(())
}

/// 加速索引(第 4 章的 LYCI)是否成功加载。
///
/// 只读 [`Gram::has_conditional_index`]:没有条件模型、索引缺失或损坏都算
/// 未加载,不再写死 `false`。
fn conditional_index_loaded(gram: Option<&Gram>) -> bool {
    gram.is_some_and(Gram::has_conditional_index)
}

/// 加速索引的诊断标签:已加载 / 未加载(缺失) / 损坏已回退。
fn conditional_index_status_label(gram: Option<&Gram>) -> &'static str {
    let Some(gram) = gram else {
        return "未加载(无搭配表/条件模型)";
    };
    if gram.conditional().is_none() {
        return "未加载(无条件模型)";
    }
    match gram.conditional_index_status() {
        lueying_dict::gram::ConditionalIndexStatus::Missing => "未加载(缺失)",
        lueying_dict::gram::ConditionalIndexStatus::Corrupt => "损坏已回退",
        lueying_dict::gram::ConditionalIndexStatus::Loaded => "已加载",
    }
}

/// 资产报告:模型 revision、字符模型后端与内部增强开关。
fn asset_report(gram: Option<&Gram>) -> String {
    let mut out = String::from("## 生产资产\n\n| 项目 | 值 |\n|---|---|\n");
    match gram.and_then(Gram::conditional) {
        Some(model) => {
            let _ = writeln!(out, "| 字符模型 | LYCM v1,revision={} |", model.revision);
            let _ = writeln!(out, "| 字符模型后端 | mmap + 位图 |");
            let _ = writeln!(
                out,
                "| 内部词对增强 | {} |",
                if model.internal_pairs() { "开" } else { "关" }
            );
        }
        None => {
            let _ = writeln!(out, "| 字符模型 | 未加载 |");
            let _ = writeln!(out, "| 字符模型后端 | — |");
            let _ = writeln!(out, "| 内部词对增强 | — |");
        }
    }
    let _ = writeln!(
        out,
        "| 搭配表 | {} |",
        if gram.is_some() {
            "已加载"
        } else {
            "未加载"
        }
    );
    let _ = writeln!(
        out,
        "| 加速索引 | {} |",
        conditional_index_status_label(gram)
    );
    out.push('\n');
    out
}

/// 一个场景的诊断差值:解码扩展计数 + LYCM 查询计数。
#[derive(Clone, Copy, Default)]
struct ScenarioMetrics {
    decoder: lueying_core::perf::Snapshot,
    conditional: lueying_dict::conditional::stats::Snapshot,
}

impl ScenarioMetrics {
    /// 当前累计值。
    fn capture() -> Self {
        Self {
            decoder: lueying_core::perf::snapshot(),
            conditional: lueying_dict::conditional::stats::snapshot(),
        }
    }

    /// 场景差分:累加字段取差值,峰值字段由场景开始时 `reset_peak` 清零。
    fn delta_since(self, before: Self) -> Self {
        Self {
            decoder: self.decoder.delta_since(before.decoder),
            conditional: self.conditional.delta_since(before.conditional),
        }
    }

    /// 同一场景按用例切开测量时合并各片段。
    fn merge(self, other: Self) -> Self {
        Self {
            decoder: self.decoder.merge(other.decoder),
            conditional: self.conditional.merge(other.conditional),
        }
    }

    /// 六阶段计时合计(ns)。
    fn phase_total_ns(self) -> u64 {
        self.decoder.phase_ns.iter().sum()
    }
}

/// 按长度分档的计数压成一行:`1:12 2:34 …`。
fn bins_line(values: &[u64; lueying_core::perf::LENGTH_BINS]) -> String {
    (1..lueying_core::perf::LENGTH_BINS)
        .map(|len| format!("{len}:{}", values[len]))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 按场景分开的诊断表。
fn write_scenarios(out: &mut String, rows: &[(&str, ScenarioMetrics)]) {
    out.push_str(
        "## 按场景分开的诊断计数\n\n\
         每个场景单独取两次快照的差值;峰值(单列最大扩展)在场景开始时清零。\
         资产打开单独统计,之后不再清零,全套合计是八个场景的合并值。\n\n",
    );
    // 解码扩展
    out.push_str(
        "| 场景 | 列 | 末列 | 节点 | 扩展 | 单列最大扩展 | distinct | kept | 尾状态 | 尾历史 | 尾增益 | 字符打分 | 字符数 | 排序 | 重试 |\n\
         |---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    for (name, m) in rows {
        let d = m.decoder;
        let _ = writeln!(
            out,
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            d.columns,
            d.last_columns,
            d.nodes,
            d.expansions,
            d.max_expansion,
            d.distinct,
            d.kept,
            d.tail_states,
            d.tails,
            d.gain_calls,
            d.score_calls,
            d.score_chars,
            d.sorts,
            d.retries
        );
    }
    // 六阶段时间与占比
    out.push_str(
        "\n| 场景 | enumerate | cap_nodes | column_new | gain | push | top_beam | 六阶段合计 | gain 占比 | enumerate 占比 |\n\
         |---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    for (name, m) in rows {
        let ns = m.decoder.phase_ns;
        let total = m.phase_total_ns().max(1) as f64;
        let ms = |index: usize| ns[index] as f64 / 1e6;
        let share = |index: usize| ns[index] as f64 * 100.0 / total;
        let _ = writeln!(
            out,
            "| {name} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1}% | {:.1}% |",
            ms(0),
            ms(1),
            ms(2),
            ms(3),
            ms(4),
            ms(5),
            total / 1e6,
            share(3),
            share(0)
        );
    }
    // gain 内部子项
    out.push_str(
        "\n| 场景 | batch_fill | prepare_left | prepare_pairs | assemble_loop |\n\
         |---:|---:|---:|---:|---:|\n",
    );
    for (name, m) in rows {
        let ns = m.decoder.gain_phase_ns;
        let _ = writeln!(
            out,
            "| {name} | {:.2} | {:.2} | {:.2} | {:.2} |",
            ns[0] as f64 / 1e6,
            ns[1] as f64 / 1e6,
            ns[2] as f64 / 1e6,
            ns[3] as f64 / 1e6
        );
    }
    // LYCM 查询
    out.push_str(
        "\n| 场景 | 打开 ns | get | 位图拒绝 | 进入探测 | 槽位步数 | 命中 | 未命中 | 词对 | prepare | prepare 阶 | 转移 | 转移阶 | 回退阶 |\n\
         |---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n",
    );
    for (name, m) in rows {
        let c = m.conditional;
        let _ = writeln!(
            out,
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            c.open_ns,
            c.gets,
            c.bitmap_rejects,
            c.probed,
            c.steps,
            c.hits,
            c.misses,
            c.word_pairs,
            c.prepared,
            c.prepared_orders,
            c.transitions,
            c.transition_orders,
            c.transition_backoff
        );
    }
    // decoder 计数
    out.push_str(
        "\n活动字符状态、活动状态词对、直接字符边、继承字符分、续打分、右字符分属于第 5 章\n\
         批量路径;标量路径不产生这些事件,恒为零。\n\n",
    );
    out.push_str("| 场景 |");
    for counter in lueying_core::perf::Counter::ALL {
        let _ = write!(out, " {} |", counter.name());
    }
    out.push_str("\n|---:");
    for _ in lueying_core::perf::Counter::ALL {
        out.push_str("---:");
    }
    out.push_str("|\n");
    for (name, m) in rows {
        let _ = write!(out, "| {name} |");
        for counter in lueying_core::perf::Counter::ALL {
            let _ = write!(out, " {} |", m.decoder.counter(counter));
        }
        out.push('\n');
    }
    // 枚举子阶段
    out.push_str(
        "\n| 场景 | walk | admits | extend | lookup | hits | node | 剪枝调用(按单元数) | 查词调用(按单元数) | 剪枝记录(按单元数) | 查词记录(按单元数) |\n\
         |---:|---:|---:|---:|---:|---:|---:|---|---|---|---|\n",
    );
    for (name, m) in rows {
        let e = m.decoder.enumerate;
        let _ = writeln!(
            out,
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            e.walk,
            e.admits,
            e.extend,
            e.lookup,
            e.hits,
            e.node,
            bins_line(&e.extension_calls_by_length),
            bins_line(&e.lookup_calls_by_length),
            bins_line(&e.extension_records_by_length),
            bins_line(&e.lookup_records_by_length)
        );
    }
    out.push('\n');
}

fn suite_engine(dict: &Arc<Dictionary>, gram: &Option<Arc<Gram>>) -> lueying_core::Engine {
    let mut engine = bench::make_engine(dict, gram, Fuzzy::auto());
    engine.set_learning(false);
    engine
}

fn report_quantiles(label: &str, out: &mut String, wall: &mut [f64]) {
    let (p50, p95, p99) = quantiles(wall);
    let total: f64 = wall.iter().sum();
    let _ = std::fmt::Write::write_fmt(
        out,
        format_args!(
            "| {label} | {p50:.3} | {p95:.3} | {p99:.3} | {total:.1} | {} |\n",
            wall.len()
        ),
    );
}

/// 同机串行延迟套件:冷启动、逐键、退格、换右文、整串冷重算,以及包内计数器。
pub fn suite(args: &[String]) -> i32 {
    let Some(dict_path) = value(args, "--dict") else {
        eprintln!("latency-suite 需要 --dict(可选 --gram、--corpus、--cases)");
        return 2;
    };
    let corpus_path = value(args, "--corpus").unwrap_or("dicts/eval-user-v4.tsv");
    let limit = value(args, "--cases")
        .and_then(|text| text.parse().ok())
        .unwrap_or(300);
    let Some((cases, malformed)) = shared::cases_or_exit(corpus_path) else {
        return 2;
    };
    let cases: Vec<_> = cases.into_iter().take(limit).collect();
    let right_a = value(args, "--right-a").unwrap_or("今天天气很好");
    let right_b = value(args, "--right-b").unwrap_or("明天可能会下雨");
    let mut out = String::from("# 同机串行延迟套件\n\n");
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "语料 `{corpus_path}`,`{}` 句(坏行 {malformed}),学习关闭;重型计时全部 release。\n\n",
            cases.len()
        ),
    );

    // 诊断计数:整个套件连续采样,每个场景取两次快照的差值。
    // 峰值字段(单列最大扩展)不能相减,每个场景开始时单独清零。
    lueying_dict::conditional::stats::reset();
    lueying_core::perf::reset();

    // 冷启动:每次重新打开主词典与搭配表(含 LYCM 校验/位图),取中位数。
    lueying_core::perf::reset_peak();
    let assets_before = ScenarioMetrics::capture();
    let mut open_ms = Vec::new();
    for _ in 0..3 {
        let started = Instant::now();
        let loaded = Dictionary::from_path(Path::new(dict_path));
        let gram = value(args, "--gram")
            .or_else(|| value(args, "--collocation"))
            .and_then(|path| Gram::open(Path::new(path)).ok());
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if loaded.is_err() {
            eprintln!("词典加载失败 {dict_path}");
            return 2;
        }
        if gram.is_none()
            && value(args, "--gram")
                .or_else(|| value(args, "--collocation"))
                .is_some()
        {
            eprintln!("搭配表加载失败");
            return 2;
        }
        open_ms.push(elapsed);
    }
    let (open_p50, _, _) = quantiles(&open_ms);
    let mem_after_open = memory_kb();

    let (dict, gram) = match load_assets(args) {
        Ok(assets) => assets,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    // 资产打开的计数必须在这里取:以前在打开之后清零,`open_ns` 因此总是零。
    let assets = ScenarioMetrics::capture().delta_since(assets_before);
    out.push_str(&asset_report(gram.as_deref()));
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "## 冷启动\n\n| 资产打开 | 中位数 ms | RSS KiB | 峰值 RSS KiB |\n|---|---:|---:|---:|\n| 主词典 + 搭配表 + LYCM | {open_p50:.1} | {} | {} |\n\n",
            mem_after_open.map_or(0, |m| m.0),
            mem_after_open.map_or(0, |m| m.1)
        ),
    );

    // 逐键:每句一个干净组合,句内保留前缀续算。
    lueying_core::perf::reset_peak();
    let typing_before = ScenarioMetrics::capture();
    let mut key_wall = Vec::new();
    let mut key_cpu = Vec::new();
    let mut engine = suite_engine(&dict, &gram);
    for case in &cases {
        engine.process(Key::Esc);
        engine.set_context(case.context);
        for c in case.input.chars() {
            let cpu = thread_cpu_ms().unwrap_or(0.0);
            let started = Instant::now();
            engine.process(typing::key_of(c));
            key_wall.push(started.elapsed().as_secs_f64() * 1000.0);
            key_cpu.push(thread_cpu_ms().unwrap_or(cpu) - cpu);
        }
    }
    engine.process(Key::Esc);
    let typing = ScenarioMetrics::capture().delta_since(typing_before);

    // 退格:重新打一遍,再逐键回删到组合清空。重打与回删按用例分开记。
    let mut back_wall = Vec::new();
    let mut back_cpu = Vec::new();
    let mut backspace_setup = ScenarioMetrics::default();
    let mut backspace = ScenarioMetrics::default();
    for case in &cases {
        lueying_core::perf::reset_peak();
        let before = ScenarioMetrics::capture();
        engine.process(Key::Esc);
        engine.set_context(case.context);
        typing::type_input(&mut engine, case.input);
        backspace_setup = backspace_setup.merge(ScenarioMetrics::capture().delta_since(before));

        lueying_core::perf::reset_peak();
        let before = ScenarioMetrics::capture();
        for _ in 0..case.input.chars().count() + 2 {
            if engine.composition().is_none() {
                break;
            }
            let cpu = thread_cpu_ms().unwrap_or(0.0);
            let started = Instant::now();
            engine.process(Key::Backspace);
            back_wall.push(started.elapsed().as_secs_f64() * 1000.0);
            back_cpu.push(thread_cpu_ms().unwrap_or(cpu) - cpu);
        }
        backspace = backspace.merge(ScenarioMetrics::capture().delta_since(before));
    }

    // 换右文:先建立组合,再在同一组合上切换右侧正文。
    let mut right_first = Vec::new();
    let mut right_switch = Vec::new();
    let mut right_setup = ScenarioMetrics::default();
    let mut right_first_metrics = ScenarioMetrics::default();
    let mut right_switch_metrics = ScenarioMetrics::default();
    for case in &cases {
        lueying_core::perf::reset_peak();
        let before = ScenarioMetrics::capture();
        engine.process(Key::Esc);
        engine.set_context(case.context);
        typing::type_input(&mut engine, case.input);
        right_setup = right_setup.merge(ScenarioMetrics::capture().delta_since(before));

        lueying_core::perf::reset_peak();
        let before = ScenarioMetrics::capture();
        let started = Instant::now();
        engine.set_surrounding_context(lueying_core::SurroundingContext::with_right(
            case.context,
            right_a,
        ));
        right_first.push(started.elapsed().as_secs_f64() * 1000.0);
        right_first_metrics =
            right_first_metrics.merge(ScenarioMetrics::capture().delta_since(before));

        lueying_core::perf::reset_peak();
        let before = ScenarioMetrics::capture();
        let started = Instant::now();
        engine.set_surrounding_context(lueying_core::SurroundingContext::with_right(
            case.context,
            right_b,
        ));
        right_switch.push(started.elapsed().as_secs_f64() * 1000.0);
        right_switch_metrics =
            right_switch_metrics.merge(ScenarioMetrics::capture().delta_since(before));
    }

    // 整串冷重算:每个用例新建引擎,只计时一次完整 recompute。
    lueying_core::perf::reset_peak();
    let cold_before = ScenarioMetrics::capture();
    let mut cold_wall = Vec::new();
    for case in &cases {
        let mut engine = suite_engine(&dict, &gram);
        engine.set_context(case.context);
        let started = Instant::now();
        engine.bench_cold_recompute(case.input);
        cold_wall.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let cold_recompute = ScenarioMetrics::capture().delta_since(cold_before);
    let mem_after = memory_kb();

    let rows: [(&str, ScenarioMetrics); 8] = [
        ("资产打开", assets),
        ("逐键", typing),
        ("退格前重打", backspace_setup),
        ("退格", backspace),
        ("换右文前重打", right_setup),
        ("首次带右文", right_first_metrics),
        ("换右文", right_switch_metrics),
        ("整串冷重算", cold_recompute),
    ];
    let mut total = ScenarioMetrics::default();
    for (_, metrics) in rows {
        total = total.merge(metrics);
    }

    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "## 按键延迟(ms)\n\n| 场景 | P50 | P95 | P99 | 合计 | 次数 |\n|---|---:|---:|---:|---:|---:|\n"
        ),
    );
    report_quantiles("逐键 引擎", &mut out, &mut key_wall);
    report_quantiles("退格 引擎", &mut out, &mut back_wall);
    report_quantiles("首次带右文", &mut out, &mut right_first);
    report_quantiles("换右文", &mut out, &mut right_switch);
    report_quantiles("整串冷重算", &mut out, &mut cold_wall);
    let key_cpu_total: f64 = key_cpu.iter().sum::<f64>().max(0.0);
    let back_cpu_total: f64 = back_cpu.iter().sum::<f64>().max(0.0);
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "\n逐键线程 CPU 合计 {key_cpu_total:.1} ms,退格线程 CPU 合计 {back_cpu_total:.1} ms。\
             运行后 RSS {} KiB,峰值 {} KiB。\n\n",
            mem_after.map_or(0, |m| m.0),
            mem_after.map_or(0, |m| m.1)
        ),
    );

    write_scenarios(&mut out, &rows);

    let cond = total.conditional;
    let dec = total.decoder;
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "## 全套合计:LYCM 查询\n\n| 打开 ns | get | 位图拒绝 | 进入探测 | 槽位步数 | 命中 | 未命中 | 词对 | prepare | prepare 阶 | 转移 | 转移阶 | 回退阶 |\n|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n\
             | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n\n",
            cond.open_ns,
            cond.gets,
            cond.bitmap_rejects,
            cond.probed,
            cond.steps,
            cond.hits,
            cond.misses,
            cond.word_pairs,
            cond.prepared,
            cond.prepared_orders,
            cond.transitions,
            cond.transition_orders,
            cond.transition_backoff
        ),
    );
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "## 全套合计:解码扩展\n\n| 列 | 末列 | 节点 | 扩展 | 单列最大扩展 | distinct | kept | 额外切分 | 排序 | 重试 |\n|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n\
             | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n\n\
             | 尾状态 | 尾历史 | 不同字符史 | 不同后缀 | 不同上一词 |\n|---:|---:|---:|---:|---:|\n\
             | {} | {} | {} | {} | {} |\n",
            dec.columns,
            dec.last_columns,
            dec.nodes,
            dec.expansions,
            dec.max_expansion,
            dec.distinct,
            dec.kept,
            dec.extra_splits,
            dec.sorts,
            dec.retries,
            dec.tail_states,
            dec.tails,
            dec.tail_chars,
            dec.tail_suffix,
            dec.tail_last
        ),
    );
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "\n| 尾增益 | 字符打分 | 字符数 | 平均词长 |\n|---:|---:|---:|---:|\n| {} | {} | {} | {:.2} |\n",
            dec.gain_calls,
            dec.score_calls,
            dec.score_chars,
            dec.score_chars as f64 / dec.score_calls.max(1) as f64
        ),
    );
    let names = [
        "enumerate",
        "cap_nodes",
        "column_new",
        "gain",
        "push",
        "top_beam",
    ];
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "\n| 阶段 | ms |\n|---|---:|\n| enumerate | {:.1} |\n| cap_nodes | {:.1} |\n| column_new | {:.1} |\n| gain | {:.1} |\n| gain.batch_fill | {:.1} |\n| gain.prepare_left | {:.1} |\n| gain.prepare_pairs | {:.1} |\n| gain.assemble_loop | {:.1} |\n| push | {:.1} |\n| top_beam | {:.1} |\n",
            dec.phase_ns[0] as f64 / 1e6,
            dec.phase_ns[1] as f64 / 1e6,
            dec.phase_ns[2] as f64 / 1e6,
            dec.phase_ns[3] as f64 / 1e6,
            dec.gain_phase_ns[0] as f64 / 1e6,
            dec.gain_phase_ns[1] as f64 / 1e6,
            dec.gain_phase_ns[2] as f64 / 1e6,
            dec.gain_phase_ns[3] as f64 / 1e6,
            dec.phase_ns[4] as f64 / 1e6,
            dec.phase_ns[5] as f64 / 1e6
        ),
    );
    let _ = names;
    let _ = std::fs::create_dir_all("target");
    let _ = std::fs::write("target/latency-suite.md", &out);
    println!(
        "suite-summary cases={} keys={} cold-p50={:.3} key-p50={:.3} key-p95={:.3} key-p99={:.3} back-p50={:.3} right-switch-p50={:.3} cold-recompute-p50={:.3} rss-kb={}",
        cases.len(),
        key_wall.len(),
        quantiles(&open_ms).0,
        quantiles(&key_wall).0,
        quantiles(&key_wall).1,
        quantiles(&key_wall).2,
        quantiles(&back_wall).0,
        quantiles(&right_switch).0,
        quantiles(&cold_wall).0,
        mem_after.map_or(0, |m| m.0)
    );
    print!("{out}\n报告: target/latency-suite.md\n");
    0
}

/// 逐位导出候选与切分,用于比较优化前后的分数、切分与发布名单。
pub fn decode_dump(args: &[String]) -> i32 {
    let Some(dict_path) = value(args, "--dict") else {
        eprintln!("decode-dump 需要 --dict(可选 --gram、--corpus、--cases、--mask)");
        return 2;
    };
    let corpus_path = value(args, "--corpus").unwrap_or("dicts/eval-dev-v4.tsv");
    let limit = value(args, "--cases")
        .and_then(|text| text.parse().ok())
        .unwrap_or(300);
    let Some((cases, malformed)) = shared::cases_or_exit(corpus_path) else {
        return 2;
    };
    let cases: Vec<_> = cases.into_iter().take(limit).collect();
    let (dict, gram) = match load_assets(args) {
        Ok(assets) => assets,
        Err(error) => {
            eprintln!("{error} {dict_path}");
            return 2;
        }
    };
    // 资产信息只走 stderr:stdout 是逐位对照的 dump。
    match gram.as_deref() {
        Some(gram) => eprintln!(
            "assets: conditional={} revision={} internal_pairs={} index={} index_status={}",
            gram.conditional_status().as_str(),
            gram.conditional_revision().unwrap_or(0),
            u8::from(
                gram.conditional()
                    .is_some_and(|model| model.internal_pairs())
            ),
            u8::from(gram.has_conditional_index()),
            gram.conditional_index_status().as_str()
        ),
        None => eprintln!("assets: conditional=missing index=0 index_status=missing"),
    }
    let mask = value(args, "--mask");
    let bits = |value: f64| format!("{:016x}", value.to_bits());
    let dump = |kind: &str, index: usize, engine: &lueying_core::Engine| {
        println!(
            "case\t{index}\t{kind}\tinput={}\tcontext={}\tright_used={}",
            cases[index].input,
            cases[index].context,
            engine.right_context_used()
        );
        for (name, list) in [
            ("published", engine.candidates_detailed()),
            ("hidden", engine.hidden_candidates()),
        ] {
            for (rank, cand) in list.iter().enumerate() {
                println!(
                    "cand\t{name}\t{rank}\t{}\t{}\t{}\t{}\tfull={}\ttrusted={}\texact={}\tsentence={}\tedits={}\tfreq={}\tlevel={}\tlearned={}\tgroups={}\tchannel={}\tpersonal={}\trelief={}\tcompletion={}\tweaker={}\trejected={}\tneeds_clause={}\tsuppress={}\thint={}\tkey={}\tcorrection={}",
                    bits(cand.score),
                    cand.text.replace(['\t', '\n'], " "),
                    cand.words.join("/"),
                    cand.spans
                        .iter()
                        .map(|(a, b)| format!("{a}:{b}"))
                        .collect::<Vec<_>>()
                        .join(","),
                    cand.full,
                    cand.trusted,
                    cand.exact,
                    cand.sentence,
                    cand.edits,
                    cand.freq,
                    bits(cand.level),
                    cand.learned,
                    cand.groups,
                    bits(cand.channel),
                    bits(cand.personal),
                    bits(cand.relief),
                    cand.completion,
                    cand.weaker_reading,
                    cand.rejected,
                    cand.needs_clause_prefix,
                    cand.suppress_promotion,
                    cand.hint.as_deref().unwrap_or(""),
                    cand.learn_key.as_deref().unwrap_or(""),
                    cand.correction,
                );
            }
        }
        if let Some(comp) = engine.composition() {
            println!(
                "composition\t{}",
                comp.seg_spans
                    .iter()
                    .map(|(a, b)| format!("{a}:{b}"))
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
    };
    for (index, case) in cases.iter().enumerate() {
        let mut incremental = suite_engine(&dict, &gram);
        if let Some(mask) = mask {
            incremental.set_word_mask([mask]);
        }
        incremental.set_context(case.context);
        incremental.process(Key::Esc);
        typing::type_input(&mut incremental, case.input);
        dump("incremental", index, &incremental);

        let mut cold = suite_engine(&dict, &gram);
        if let Some(mask) = mask {
            cold.set_word_mask([mask]);
        }
        cold.set_context(case.context);
        cold.bench_cold_recompute(case.input);
        dump("cold", index, &cold);
    }
    eprintln!("decode-dump: {} cases, {malformed} malformed", cases.len());
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// 最小的合法 LYCL:16 字节头,零条词对。
    fn write_empty_collocation(path: &Path) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"LYCL");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    /// 一张最小的 LYCM v1;与 `lueying_dict::gram` 的测试夹具同布局。
    fn write_conditional(path: &Path) {
        use lueying_dict::conditional::{MAGIC, SLOT, checksum, slot};
        let key = lueying_dict::conditional::char_key(&['一' as u16]);
        let slots = 2 + 7;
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
        std::fs::write(path, &bytes).unwrap();
    }

    /// 写死的 `false` 已被实际加载状态取代:缺失/损坏/已加载三态都能区分。
    #[test]
    fn conditional_index_loaded_reads_the_real_status() {
        assert!(!conditional_index_loaded(None));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collocation.bin");
        write_empty_collocation(&path);
        write_conditional(&dir.path().join("conditional.bin"));

        let gram = Gram::open(&path).unwrap();
        assert_eq!(
            gram.conditional_index_status(),
            lueying_dict::gram::ConditionalIndexStatus::Missing
        );
        assert!(!conditional_index_loaded(Some(&gram)));

        let index = {
            let model = gram.conditional().expect("conditional");
            lueying_dict::conditional::index::build(model)
                .expect("build index")
                .0
        };
        std::fs::write(dir.path().join("conditional.lyci"), &index).unwrap();
        let gram = Gram::open(&path).unwrap();
        assert_eq!(
            gram.conditional_index_status(),
            lueying_dict::gram::ConditionalIndexStatus::Loaded
        );
        assert!(conditional_index_loaded(Some(&gram)));
        assert_eq!(conditional_index_status_label(Some(&gram)), "已加载");
        assert!(require_assets(&["--require-index".to_owned()], Some(&gram)).is_ok());

        // 合法模型 + 损坏索引:索引回退,`--require-index` 明确报「损坏已回退」。
        std::fs::write(dir.path().join("conditional.lyci"), b"LYCI\x01\x05\x00\x00").unwrap();
        let gram = Gram::open(&path).unwrap();
        assert_eq!(
            gram.conditional_index_status(),
            lueying_dict::gram::ConditionalIndexStatus::Corrupt
        );
        assert!(!conditional_index_loaded(Some(&gram)));
        assert_eq!(conditional_index_status_label(Some(&gram)), "损坏已回退");
        let error = require_assets(&["--require-index".to_owned()], Some(&gram)).unwrap_err();
        assert!(error.contains("索引损坏已回退"), "{error}");

        // 没有搭配表时不能假装索引已加载。
        assert_eq!(
            conditional_index_status_label(None),
            "未加载(无搭配表/条件模型)"
        );
        let error = require_assets(&["--require-index".to_owned()], None).unwrap_err();
        assert!(error.contains("未加载搭配表/条件模型"), "{error}");
    }
}
