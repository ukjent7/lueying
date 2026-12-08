//! E2E 运行器:跑场景规格与主词典探针,产出可复查的 Markdown 报告并按结果设退出码。
//! 用法:`lueying-bench [--dict 主词典.tsv] [--gram 语法模型.gram] [--bench|--bench-fast] [--bench-shared]`

mod actions;
mod address;
mod attribution;
mod behavioral;
mod bench;
#[cfg(feature = "product-e2e")]
mod consent;
mod conversion;
mod extensions;
#[cfg(feature = "product-e2e")]
mod extwasm;
mod features;
mod harness;
mod import_typing;
mod latency;
mod learn_sim;
mod learning;
#[cfg(feature = "product-e2e")]
mod metrics;
mod modules;
mod noise;
mod pareto;
mod personal;
mod personalize;
mod pool_dump;
#[cfg(feature = "product-e2e")]
mod predict;
mod quick;
mod render;
mod rerank;
mod scenarios;
mod segmented;
mod settings;
mod settle;
mod shared;
mod typing_log;
mod ui;
mod user_dict;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use lueying_core::{Config, Engine, Event, Fuzzy, Key, Mode};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use scenarios::{Check, ProbeKind, Scenario, probes, scenarios};

/// 生产内置模块(表情、英文混输、简繁转换):核心引擎迁到同一契约后,
/// 主题回归用它保持与产品一致的候选装饰。
pub(crate) fn builtins() -> Arc<lueying_core::module::Modules> {
    Arc::new(lueying_core::features::builtins(
        lueying_core::Script::Simplified,
    ))
}

/// 二进制物化 → 重新加载 → 查询结果逐条一致;字段/查询三条路径都要对上。
fn binary_roundtrip() -> Vec<(&'static str, bool, String)> {
    let mut out = Vec::new();
    let (dict, _) = Dictionary::from_text(include_str!("../../../dicts/mini.txt"));
    let bytes = dict.to_binary();
    let reloaded = Dictionary::from_binary(&bytes);
    out.push((
        "二进制可解析",
        reloaded.is_some(),
        format!("{} 字节", bytes.len()),
    ));
    let Some(re) = reloaded else {
        return out;
    };
    out.push((
        "条数一致",
        re.len() == dict.len(),
        format!("{} / {}", re.len(), dict.len()),
    ));
    // 逐条比对:首个差异带下标与双方字段,一次 CI 就能定位问题。
    let mut diff = None;
    for (i, (a, b)) in dict.iter().zip(re.iter()).enumerate() {
        if a.word != b.word || a.key != b.key || a.freq != b.freq {
            diff = Some(format!(
                "#{i}: ({},{},{}) vs ({},{},{})",
                a.word, a.key, a.freq, b.word, b.key, b.freq
            ));
            break;
        }
    }
    out.push((
        "全部词条一致",
        diff.is_none(),
        diff.unwrap_or_else(|| format!("{} 条", dict.len())),
    ));
    out.push((
        "再导出字节稳定",
        dict.to_binary() == re.to_binary(),
        "to_binary 幂等".into(),
    ));
    let a = dict.lookup_exact("ni'hao");
    let b = re.lookup_exact("ni'hao");
    let same_entries = a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(x, y)| x.word == y.word && x.key == y.key && x.freq == y.freq);
    out.push((
        "精确查询一致",
        same_entries,
        format!("{} / {}", a.len(), b.len()),
    ));
    let (sa, sb) = (dict.lookup_sig("nh", 64), re.lookup_sig("nh", 64));
    out.push((
        "签名查询一致",
        sa.len() == sb.len() && sa.iter().zip(&sb).all(|(a, b)| a.word == b.word),
        format!("{} / {}", sa.len(), sb.len()),
    ));
    let (pa, pb) = (dict.lookup_prefix("ni'", 64), re.lookup_prefix("ni'", 64));
    out.push((
        "前缀查询一致",
        pa.len() == pb.len() && pa.iter().zip(&pb).all(|(a, b)| a.word == b.word),
        format!("{} / {}", pa.len(), pb.len()),
    ));
    out.push((
        "损坏文件被拒",
        Dictionary::from_binary(&bytes[..bytes.len() / 2]).is_none(),
        "截断到一半".into(),
    ));
    out
}

/// 用法;测试集只在发版时跑,这一句与 `docs/benchmark.md` 保持一致。
const USAGE: &str = "\
lueying-bench: 拼音引擎的 E2E 与基准运行器

  --dict <主词典> --gram <搭配表> --rerank-dir <模型目录>   场景 E2E 与准确率报告(--bench 全量,--bench-fast 快速)
  同上 --only-shared [--corpus <语料>] [--shard <序号>/<总片数>]   共享语料逐条结果,写到 target/bench/
  --accuracy-smoke   固定输入与学习行为回归,不加载外部模型
  latency --old <旧二进制> --new <新二进制> --dict <主词典> --rerank-dir <模型目录>   延迟 ABAB,报告线程 CPU 时间的比值
  keys --dict <主词典> --rerank-dir <模型目录> [--corpus <语料>] [--cases N]   逐键 p50/p95/p99(句间保留上下文,墙钟+线程 CPU)
  prefix --rerank-dir <模型目录> [--corpus <语料>] [--samples N]   上屏后续算前缀 vs 冷启动的 CPU 对比(找触发边界)
  attribution --dict <主词典> --rerank-dir <模型目录> [--gram <搭配表>] [--corpus <语料>] [--cases N] [--by-category] [--only both/8m/25m]   失败归因:未入池/解码未组出/重排未顶上/门控拦下
  pareto unified --dict <主词典> --rerank-dir <对照模型> --model-file <权重> --head-file <决策头> --corpus <语料> --out <JSON>   回放单阶段决策模型
  settle --dict <主词典> --rerank-dir <模型目录> [--corpus <语料>] [--cases N] [--breadth 3] [--depth 2]   停顿位小模型组句:分段也交给 8M,对照 8M+25M 仅重排
  learn-sim --dict <主词典> --rerank-dir <模型目录> [--gram <搭配表>] [--full] [--parts new,mistake,decay,side,gain] [--side-corpus <子集>] [--side-profile <档案>] [--side-base-cache <文件>]   学习模拟(完整版含对验收集的副作用)
  personal --dict <主词典> [--gram <搭配表>] [--rerank-dir <模型目录>] [--passes N] [--side-effect]   个性化留出评估(v1..v3 训练、v4 验收集)
  conversion --dict <主词典> --corpus <语料.tsv> [--gram <搭配表>] [--rerank-dir <模型目录>] [--limit N]   转换准确率分组(有/无上文,词/短语/整句)
  noise --dict <主词典> --corpus <干净全拼语料.tsv> [--gram <搭配表>] [--rerank-dir <模型目录>] [--per-group N]   路线 3 噪声套件(模糊/邻键/转置/中英混合)
  personalize --dict <主词典> --test <语料.tsv> [--train <语料.tsv>] --rerank-dir <模型目录> [--gram <搭配表>] [--repeats N]   时间序 flat/primed 个性化
  predict --dict <主词典> --test <语料.tsv> [--train <语料.tsv>]... [--limit N]   上屏后联想命中与按键节省模拟
  import-typing <记录目录> [--out <文件>]   打字记录合成 eval-user-* 语料(见 lueying-core 的 typing_log)

公开测试集由发版准确率作业过滤重合后评估;私有测试另行验收。
";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // 扩展宿主进程:服务端拉起的本可执行文件副本(见 extwasm::process)。
    #[cfg(feature = "product-e2e")]
    if args.get(1).map(String::as_str) == Some("--ext-host") && args.len() == 4 {
        let paths = lueying_ext_host::Paths {
            data: PathBuf::from(&args[2]),
            local: PathBuf::from(&args[3]),
        };
        std::process::exit(lueying_ext_host::run(paths));
    }
    #[cfg(not(feature = "product-e2e"))]
    if args
        .get(1)
        .is_some_and(|cmd| matches!(cmd.as_str(), "--ext-host" | "predict"))
    {
        eprintln!("{} requires the product-e2e feature", args[1]);
        std::process::exit(2);
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "--accuracy-smoke") {
        let dict = Arc::new(Dictionary::builtin());
        let mut report = String::new();
        let scenarios = scenarios();
        let mut failures = 0;
        for sc in &scenarios {
            if let Err(error) = run_scenario(sc, &dict) {
                failures += 1;
                eprintln!("{}: {error}", sc.name);
            }
        }
        failures += features::run(&mut report);
        failures += extensions::run(&mut report);
        failures += ui::run(&mut report);
        failures += user_dict::run(&mut report);
        println!(
            "{} fixed input scenarios; {} total failures",
            scenarios.len(),
            failures
        );
        if failures > 0 {
            eprintln!("{report}");
        }
        std::process::exit(i32::from(failures > 0));
    }
    if args.get(1).map(String::as_str) == Some("import-typing") {
        std::process::exit(import_typing::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("learn-sim") {
        std::process::exit(learn_sim::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("personal") {
        std::process::exit(personal::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("conversion") {
        std::process::exit(conversion::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("personalize") {
        std::process::exit(personalize::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("attribution") {
        std::process::exit(attribution::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("pool-dump") {
        std::process::exit(pool_dump::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("pareto") {
        std::process::exit(pareto::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("settle") {
        std::process::exit(settle::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("noise") {
        std::process::exit(noise::run(&args));
    }
    #[cfg(feature = "product-e2e")]
    if args.get(1).map(String::as_str) == Some("predict") {
        std::process::exit(predict::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("latency") {
        std::process::exit(latency::run(&args));
    }
    if args.get(1).map(String::as_str) == Some("latency-probe") {
        std::process::exit(latency::probe(&args));
    }
    if args.get(1).map(String::as_str) == Some("keys") {
        std::process::exit(latency::keys(&args));
    }
    if args.get(1).map(String::as_str) == Some("prefix") {
        std::process::exit(latency::prefix(&args));
    }
    let dict_path = args
        .iter()
        .position(|a| a == "--dict")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let gram_path = args
        .iter()
        .position(|a| a == "--gram" || a == "--collocation")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let rerank_dir = args
        .iter()
        .position(|a| a == "--rerank-dir")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);
    let bench = if args.iter().any(|a| a == "--bench-fast") {
        Some(bench::Mode::Fast)
    } else if args.iter().any(|a| a == "--bench") {
        Some(bench::Mode::Full)
    } else {
        None
    };
    let only_shared = args.iter().any(|a| a == "--only-shared");
    #[cfg(not(feature = "product-e2e"))]
    if !only_shared {
        eprintln!("Full scenario E2E requires the product-e2e feature");
        std::process::exit(2);
    }
    let accuracy = args.iter().any(|a| a == "--accuracy");

    // `--only-shared`:独立基准 job 只跑共享语料,与场景 E2E 并行,互不拖累。
    if only_shared {
        let Some(path) = &dict_path else {
            eprintln!("--only-shared 需要同时提供 --dict 主词典");
            std::process::exit(2);
        };
        let (dict, _) = match Dictionary::from_path(path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("词典加载失败 {path:?}: {e}");
                std::process::exit(2);
            }
        };
        let gram = gram_path.as_deref().and_then(|p| match Gram::open(p) {
            Ok(g) => Some(Arc::new(g)),
            Err(e) => {
                eprintln!("语法模型不可用 {p:?}: {e}");
                None
            }
        });
        let models = match rerank_dir.as_deref().map(rerank::load) {
            Some(Ok(models)) => Some(models),
            Some(Err(e)) => {
                eprintln!("模型加载失败: {e}");
                std::process::exit(2);
            }
            None => None,
        };
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|at| args.get(at + 1))
        };
        // `--shard 1/4`:多台 runner 各跑一片,结果由 bench_shared.py 合并。
        let shard = match value("--shard") {
            None => Some((0, 1)),
            Some(text) => text
                .split_once('/')
                .and_then(|(at, total)| Some((at.parse().ok()?, total.parse().ok()?)))
                .filter(|(at, total)| at < total),
        };
        let Some(shard) = shard else {
            eprintln!("无效分片");
            std::process::exit(2);
        };
        let corpus = value("--corpus").map(String::as_str);
        if accuracy && (gram.is_none() || models.is_none() || corpus.is_none()) {
            eprintln!("--accuracy 需要搭配表、两档模型和输入清单");
            std::process::exit(2);
        }
        let failures = shared::run(
            Arc::new(dict),
            gram,
            models.as_ref(),
            corpus,
            shard,
            accuracy,
        );
        std::process::exit(i32::from(failures > 0));
    }

    let mut report = String::from("# 拼音引擎 E2E 报告\n\n");
    let mut failures = 0usize;

    // 场景:内置迷你词库。词库只解析一次,37 个场景共用同一份只读数据。
    report.push_str("## 场景(内置迷你词库)\n\n| 场景 | 结果 | 说明 |\n|---|---|---|\n");
    let scenario_dict = Arc::new(Dictionary::builtin());
    for sc in scenarios() {
        match run_scenario(&sc, &scenario_dict) {
            Ok(()) => report.push_str(&format!("| {} | PASS | |\n", sc.name)),
            Err(e) => {
                failures += 1;
                report.push_str(&format!("| {} | FAIL | {e} |\n", sc.name));
            }
        }
    }

    // 二进制词典往返:布局一致才允许运行期走 mmap 路径。
    report.push_str("\n## 二进制词典往返\n\n| 检查 | 结果 | 说明 |\n|---|---|---|\n");
    for (name, ok, note) in binary_roundtrip() {
        if !ok {
            failures += 1;
        }
        report.push_str(&format!(
            "| {name} | {} | {note} |\n",
            if ok { "PASS" } else { "FAIL" }
        ));
    }

    // 候选窗鼠标交互:翻页边界、点选上屏与学习。
    failures += ui::run(&mut report);

    // 用户词库:跨会话共享、导入合并、落盘文本往返。
    failures += user_dict::run(&mut report);

    // 快捷输入:日期/时间/星期与 v 模式数字金额。
    failures += quick::run(&mut report);

    // 邮箱与网址:用户名@ 出常见邮箱,www. 网址直通。
    failures += address::run(&mut report);

    // 核心输入补齐:符号、emoji、简繁与英文混输。
    failures += features::run(&mut report);

    // 可选功能模块:契约注册、候选注入与上屏转换。
    failures += modules::run(&mut report);

    // 第一批内置扩展:双拼、自定义短语、辅助码、下一词联想。
    failures += extensions::run(&mut report);

    // 动作候选:触发词整串匹配、空格/数字/点选、负反馈与置顶。
    failures += actions::run(&mut report);

    #[cfg(feature = "product-e2e")]
    {
        // 运行期 Wasm 扩展:包校验、场景协议、隐私与热重载。
        failures += extwasm::run(&mut report);

        // 扩展服务缝:needs 门控、假提供者、热键绑定表与官方扩展。
        failures += extwasm::services::run(&mut report);

        // 扩展宿主进程:服务端经行协议驱动独立进程,宿主死循环时服务端照常返回。
        failures += extwasm::process::run(&mut report);

        // 扩展授权:同意记录、升级重新同意与热重载门控。
        failures += consent::run(&mut report);

        // 运行可见性:运行指标、快照与 CLI。
        failures += metrics::run(&mut report);
    }

    // 渲染核心:面板布局数学与设置窗光栅绘制。
    failures += render::run(&mut report);

    // 设置页模型:页面结构、点击改配置、键盘改值与焦点顺序。
    failures += settings::run(&mut report);

    // 本地打字记录:默认关闭,开启后按句落成评测行,私密范围不记。
    failures += typing_log::run(&mut report);

    // 主词典探针与性能
    let mut rerank_inputs: Option<(Arc<Dictionary>, Option<Arc<Gram>>)> = None;
    let probes = probes();
    if let Some(path) = dict_path {
        let (dict, bad) = match Dictionary::from_path(&path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("词典加载失败 {path:?}: {e}");
                std::process::exit(2);
            }
        };
        report.push_str(&format!(
            "\n## 主词典探针({} 条,跳过坏行 {})\n\n| 输入 | 期望 | 实际 | 结果 | 说明 |\n|---|---|---|---|---|\n",
            probes.len(),
            bad
        ));
        let gram = gram_path.as_deref().and_then(|p| match Gram::open(p) {
            Ok(g) => Some(Arc::new(g)),
            Err(e) => {
                eprintln!("语法模型不可用 {:?}: {e}", p);
                None
            }
        });
        let dict = Arc::new(dict);
        rerank_inputs = Some((Arc::clone(&dict), gram.clone()));
        let mut engine =
            Engine::new(Arc::clone(&dict), Config::default()).with_modules(crate::builtins());
        if let Some(g) = &gram {
            engine = engine.with_gram(Arc::clone(g));
        }
        // 词典解析/排序的 CPU 突发会触发 runner 的 CFS 配额节流,首个键被罚站
        // 100-200ms,是测量伪影。歇一拍,再用 niha 预热三条查询路径
        // (n=签名、ni=精确、nih=前缀)后才开始计时,阈值反映稳态打字延迟。
        std::thread::sleep(std::time::Duration::from_millis(800));
        for c in "niha".chars() {
            engine.process(Key::Letter(c));
        }
        // 单次采样在共享 runner 上被调度噪声支配,门限必须看分布而不是最大值。
        // 每轮都重打全部探针:第 1 轮是冷页/冷缓存,单列报告;第 2 轮起是稳态,
        // 分位数门限只卡稳态。这样既保留「首键真实开销」这一可观察量,
        // 又不会让一次 100ms 的 CFS 罚站把整条流水线判死。
        const ROUNDS: usize = 5;
        let mut samples: Vec<f64> = Vec::new();
        let mut cold: Vec<f64> = Vec::new();
        let mut slowest: Vec<(f64, String)> = Vec::new();
        for round in 0..ROUNDS {
            for probe in &probes {
                engine.process(Key::Esc);
                for c in probe.input.chars() {
                    let t = Instant::now();
                    engine.process(Key::Letter(c));
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    if round == 0 {
                        cold.push(ms);
                    } else {
                        samples.push(ms);
                        slowest.push((ms, format!("{}:{c}", probe.input)));
                    }
                }
                if round == 0 {
                    let top = engine.candidates().first().cloned().unwrap_or_default();
                    let ok = match probe.kind {
                        ProbeKind::Top => top.as_str() == probe.expected,
                        ProbeKind::Contains => engine
                            .candidates()
                            .iter()
                            .any(|text| text.as_str() == probe.expected),
                    };
                    let actual = if probe.kind == ProbeKind::Contains && ok {
                        format!("含 {}", probe.expected)
                    } else {
                        top
                    };
                    if !ok {
                        failures += 1;
                    }
                    report.push_str(&format!(
                        "| {} | {} | {} | {} | {} |\n",
                        probe.input,
                        probe.expected,
                        actual,
                        if ok { "PASS" } else { "FAIL" },
                        probe.note
                    ));
                }
                engine.process(Key::Esc);
            }
        }
        // 真实搭配表的探针:指纹计算、二分查找或分值量化坏了都会在这里
        // 变成非正分。比只看整句准确率更早定位「模型读了但没命中」。
        if let Some(g) = &gram {
            report.push_str("\n## 语法模型探针\n\n| 搭配 | 分数 | 结果 |\n|---|---|---|\n");
            // 词典收进新词后常见词对会变成整词,所以只要求这几对里有命中。
            let pairs = [
                ("有人", "觉得"),
                ("你不", "需要"),
                ("是否", "真的"),
                ("你也", "应该"),
            ];
            let hits = pairs
                .iter()
                .filter(|(context, word)| g.score(context, word, false) > 0.0)
                .count();
            if hits == 0 {
                failures += 1;
            }
            report.push_str(&format!(
                "| {} 对常见词对 | {hits} 命中 | {} |\n",
                pairs.len(),
                if hits > 0 { "PASS" } else { "FAIL" }
            ));
        }
        // 手误纠正探针:同一个手误可能有多条可切分的纠正串(`hoa` 既能补成
        // `oha` 也能调换成 `hao`);必须取打分更高的整句,不能先到先得。
        engine.process(Key::Esc);
        for c in "hoa".chars() {
            engine.process(Key::Letter(c));
        }
        let typo_top = engine.candidates().first().cloned().unwrap_or_default();
        let typo_hint = engine
            .candidates_detailed()
            .first()
            .and_then(|c| c.hint.clone())
            .unwrap_or_default();
        let typo_ok = typo_top == "好" && typo_hint == "纠自 hao";
        if !typo_ok {
            failures += 1;
        }
        report.push_str(&format!(
            "\n## 手误纠正探针\n\n| 输入 | 期望首选 | 实际首选 | 提示 | 结果 |\n|---|---|---|---|---|\n| hoa | 好 | {typo_top} | {typo_hint} | {} |\n",
            if typo_ok { "PASS" } else { "FAIL" }
        ));
        engine.process(Key::Esc);
        // CheckList 的 INV/DIR：与准确率分开，只查行为方向。
        failures += behavioral::run(&mut report, &dict, gram.as_ref());
        let count = samples.len();
        samples.sort_by(f64::total_cmp);
        let pct = |p: f64| {
            samples
                .get(((p / 100.0) * (count.max(1) - 1) as f64).round() as usize)
                .copied()
                .unwrap_or(0.0)
        };
        let (p50, p95, p99) = (pct(50.0), pct(95.0), pct(99.0));
        let max = samples.last().copied().unwrap_or(0.0);
        let cold_max = cold.iter().copied().fold(0.0f64, f64::max);
        slowest.sort_by(|a, b| b.0.total_cmp(&a.0));
        let slow_report = slowest
            .iter()
            .take(5)
            .map(|(ms, k)| format!("- {k}: {ms:.2} ms"))
            .collect::<Vec<_>>()
            .join("\n");
        report.push_str(&format!(
            "\n## 性能(主词典,{count} 键 × {} 轮)\n\n| 指标 | 实测 | 门限 |\n|---|---|---|\n| 中位 | {p50:.2} ms | ≤ 4 |\n| p95 | {p95:.2} ms | ≤ 16 |\n| p99 | {p99:.2} ms | ≤ 25 |\n| 稳态最大 | {max:.2} ms | 仅诊断 |\n| 首轮最大 | {cold_max:.2} ms | 仅诊断(含冷页与调度噪声) |\n\n最慢 5 键:\n{slow_report}\n",
            ROUNDS
        ));
        // 共享 runner 的 CPU 型号与 CFS 调度差异很大:同一份代码实测 p95 可在
        // 6–12ms 之间波动。门限卡「一个 60Hz 帧」附近,抓数量级回归,不抓抖动。
        if p50 > 4.0 || p95 > 16.0 || p99 > 25.0 {
            failures += 1;
            report.push_str("\n**性能超阈值**\n");
        }

        // 整句评测:真实输入语料上量 top-1/top-5,防止解码器改动只对个别例子有效。
        let (total, top1, top5, missed) = sentence_eval(&mut engine);
        let rate = |n: usize| n as f64 * 100.0 / total.max(1) as f64;
        // 默认包带精简语法模型;92% 是带模型时的门限,无模型按实测基线 90%。
        let top1_gate = if gram.is_some() { 92.0 } else { 90.0 };
        report.push_str(&format!(
            "\n## 整句评测(主词典,{} 条)\n\n| 指标 | 实测 | 门限 |\n|---|---|---|\n| top-1 | {top1}/{total} = {:.1}% | ≥ {top1_gate:.0}% |\n| top-5 | {top5}/{total} = {:.1}% | ≥ 95% |\n",
            if gram.is_some() { "含语法模型" } else { "无语法模型" },
            rate(top1),
            rate(top5),
        ));
        if !missed.is_empty() {
            report.push_str("\n未命中前 8 条:\n\n| 输入 | 期望 | 首选 |\n|---|---|---|\n");
            for (raw, want, got) in missed.iter().take(8) {
                report.push_str(&format!("| {raw} | {want} | {got} |\n"));
            }
        }
        if rate(top1) < top1_gate || rate(top5) < 95.0 {
            failures += 1;
            report.push_str("\n**整句准确率低于门限**\n");
        }

        // 神经重排:同一份主词典与语法模型,先基线再 8M 同步、25M 停顿。
        if let Some(dir) = &rerank_dir {
            match rerank::load(dir) {
                Ok(models) => {
                    let (dict, gram) = rerank_inputs.clone().expect("主词典刚装载");
                    let started = Instant::now();
                    failures += rerank::run(dict.clone(), gram.clone(), &models, &mut report);
                    report.push_str(&format!(
                        "\n> 神经重排耗时 {:.1}s\n",
                        started.elapsed().as_secs_f64()
                    ));
                    let started = Instant::now();
                    failures += learning::run(&dict, &gram, &models, &mut report);
                    report.push_str(&format!(
                        "\n> 学习基准耗时 {:.1}s\n",
                        started.elapsed().as_secs_f64()
                    ));
                    let started = Instant::now();
                    failures += segmented::run(&dict, &gram, &models, &mut report);
                    report.push_str(&format!(
                        "\n> 分段语料耗时 {:.1}s\n",
                        started.elapsed().as_secs_f64()
                    ));
                }
                Err(e) => {
                    failures += 1;
                    report.push_str(&format!("\n## 神经重排\n\n模型加载失败: {e}\n"));
                }
            }
        }

        // 候选准确率基准:模糊音、语法模型、长期学习在同一份报告里对比。
        if let Some(mode) = bench {
            let (dict, gram) = rerank_inputs.clone().expect("主词典刚装载");
            let started = Instant::now();
            failures += bench::run(dict, gram, &mut report, mode);
            report.push_str(&format!(
                "\n> 候选基准耗时 {:.1}s\n",
                started.elapsed().as_secs_f64()
            ));
        }
    }

    if rerank_dir.is_some() && rerank_inputs.is_none() {
        eprintln!("--rerank-dir 需要同时提供 --dict 主词典");
        std::process::exit(2);
    }
    if bench.is_some() && rerank_inputs.is_none() {
        eprintln!("--bench / --bench-fast 需要同时提供 --dict 主词典");
        std::process::exit(2);
    }

    finish(&report, failures);
}

/// 报告落盘、打印并按失败数给退出码。失败行单独落一份,不用翻完整报告。
fn finish(report: &str, failures: usize) -> ! {
    let out = std::path::Path::new("target/e2e-report.md");
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(out, report);
    let failed: Vec<&str> = report.lines().filter(|l| l.contains("| FAIL |")).collect();
    let _ = std::fs::write("target/e2e-failures.txt", failed.join("\n"));
    println!("{report}");
    println!("报告已写入 {}", out.display());
    if failures > 0 {
        println!("FAIL: {failures} 项未通过");
        std::process::exit(1);
    }
    println!("全部通过");
    std::process::exit(0);
}

/// 整句评测:逐条打进引擎,取候选首位与 top-5。
/// 表情/符号/英文直通项不占中文准确率的前五名额。
fn sentence_eval(engine: &mut Engine) -> (usize, usize, usize, Vec<(String, String, String)>) {
    let (mut total, mut top1, mut top5) = (0usize, 0usize, 0usize);
    let mut missed = Vec::new();
    for line in include_str!("../../../dicts/eval.txt").lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('\t');
        let (Some(raw), Some(want)) = (parts.next(), parts.next()) else {
            continue;
        };
        engine.process(Key::Esc);
        engine.clear_context();
        for c in raw.chars() {
            engine.process(Key::Letter(c));
        }
        let cands: Vec<&str> = engine
            .candidates_detailed()
            .iter()
            .filter(|cand| !cand.no_learn && !cand.quick)
            .map(|cand| cand.text.as_str())
            .collect();
        let want_norm = bench::normalize(want);
        total += 1;
        if cands
            .first()
            .is_some_and(|text| bench::matches_normalized(text, &want_norm))
        {
            top1 += 1;
        } else {
            missed.push((
                raw.to_string(),
                want.to_string(),
                cands
                    .first()
                    .map(|text| (*text).to_string())
                    .unwrap_or_default(),
            ));
        }
        if cands
            .iter()
            .take(5)
            .any(|text| bench::matches_normalized(text, &want_norm))
        {
            top5 += 1;
        }
    }
    (total, top1, top5, missed)
}

fn run_scenario(sc: &Scenario, dict: &Arc<Dictionary>) -> Result<(), String> {
    let mut cfg = Config::default();
    if sc.fuzzy_off {
        cfg.fuzzy = Fuzzy::off();
    }
    let mut engine = Engine::new(Arc::clone(dict), cfg).with_modules(crate::builtins());
    engine.set_fullwidth(sc.fullwidth);
    let mut modes = vec![engine.mode()];
    for (si, stage) in sc.stages.iter().enumerate() {
        let mut commits: Vec<String> = Vec::new();
        let mut passed = false;
        // 场景写不出动态下标:先按文本把高亮移到目标候选,再按后续按键。
        if let Some(text) = stage.select {
            let index = engine
                .candidates()
                .iter()
                .position(|c| c == text)
                .ok_or_else(|| format!("阶段{}:候选里没有 {text:?}", si + 1))?;
            engine.set_highlight(index);
        }
        for key in &stage.keys {
            for ev in engine.process(*key) {
                match ev {
                    Event::Commit(t) => commits.push(t),
                    Event::Action(_) => {}
                    Event::Mode(m) => modes.push(m),
                    Event::Passthrough(_) => passed = true,
                }
            }
        }
        for check in &stage.checks {
            check_one(check, &engine, &commits, &modes, passed)
                .map_err(|e| format!("阶段{}:{}", si + 1, e))?;
        }
    }
    Ok(())
}

fn check_one(
    check: &Check,
    engine: &Engine,
    commits: &[String],
    modes: &[Mode],
    passed: bool,
) -> Result<(), String> {
    let cands = engine.candidates();
    match check {
        Check::Commits(want) => {
            if commits != want.as_slice() {
                return Err(format!("上屏 {:?} ≠ 期望 {want:?}", commits));
            }
        }
        Check::NoCommits => {
            if !commits.is_empty() {
                return Err(format!("不应上屏,实际 {commits:?}"));
            }
        }
        Check::Top(w) => {
            if cands.first() != Some(w) {
                return Err(format!("首选 {:?} ≠ {w:?}", cands.first()));
            }
        }
        Check::Contains(w) => {
            if !cands.contains(w) {
                return Err(format!("候选缺 {w:?}: {cands:?}"));
            }
        }
        Check::NotContains(w) => {
            if cands.contains(w) {
                return Err(format!("候选不应含 {w:?}"));
            }
        }
        Check::Cands(want) => {
            if &cands != want {
                return Err(format!("候选 {cands:?} ≠ {want:?}"));
            }
        }
        Check::Raw(w) => {
            let raw = engine.composition().map(|c| c.raw.clone());
            if raw.as_deref() != Some(w.as_str()) {
                return Err(format!("组合 {raw:?} ≠ {w:?}"));
            }
        }
        Check::Cursor(want) => {
            let cursor = engine.composition().map(|c| c.cursor);
            if cursor != Some(*want) {
                return Err(format!("光标 {cursor:?} ≠ {want:?}"));
            }
        }
        Check::NoComp => {
            if engine.composition().is_some() {
                return Err("组合应已清空".into());
            }
        }
        Check::ModeSeq(want) => {
            if modes != want.as_slice() {
                return Err(format!("模式 {modes:?} ≠ {want:?}"));
            }
        }
        Check::Passthrough => {
            if !passed {
                return Err("应有直通事件".into());
            }
        }
        Check::Hint { text, hint } => {
            let found = engine
                .candidates_detailed()
                .iter()
                .find(|c| c.text.as_str() == text.as_str());
            match found {
                Some(c) if c.hint.as_deref() == Some(hint.as_str()) => {}
                _ => {
                    return Err(format!(
                        "候选 {text:?} 注音 {:?} ≠ {hint:?}",
                        found.and_then(|c| c.hint.clone())
                    ));
                }
            }
        }
        Check::UserHas { key, word } => {
            let prefix = format!("w\t{key}\t{word}\t");
            if !engine
                .export_user()
                .lines()
                .any(|line| line.starts_with(prefix.as_str()))
            {
                return Err(format!("用户词库缺少 {key} → {word}"));
            }
        }
        Check::GroupAtLeast { group, min } => {
            let count = engine
                .group_stats()
                .into_iter()
                .find_map(|(name, count)| (name == *group).then_some(count))
                .unwrap_or(0);
            if count < *min {
                return Err(format!("组 {group} 学习次数 {count} < {min}"));
            }
        }
    }
    Ok(())
}
