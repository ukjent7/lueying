//! 共享语料基准:同一份冻结语料、同一套归一化,只产出逐条结果。
//!
//! 结果写到 `target/bench/<语料>.<分片>.tsv`;指标、门限与显著性都由
//! `tools/bench_shared.py` 从这份数据算,这里不做汇总,这样分片和跨引擎结果走同一条路。
//!
//! 其它子命令也复用这里的语料读取、并行分片、按键回放与选词成本,避免每处手写一份
//! 之后走偏(隔音符曾经就被写成 `Key::Letter('\'')`)。

use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use lueying_core::{Engine, Fuzzy};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_rerank::Rerank;

pub(crate) use crate::typing::{Score, percent, triptych};

use crate::bench;
use crate::rerank::{self, Models};
use crate::typing::{self, PageSize};

const CORPUS: &str = include_str!("../../../dicts/eval-shared-v1.tsv");
const CORPUS_NAME: &str = "eval-shared-v1";
const SCHEMA: &str = "lueying-bench-v2";
const COLUMNS: &str = "category\tinput\texpected\trank\ttop1\tms\t\
    rank_8m\trank_settled\ttop1_settled\tpool_rank\tpool_len\tms_8m\tms_25m\tpicks\tpages\t\
    case_ref\tstrict_rank\tstrict_rank_8m\tstrict_rank_settled\terror_pos";

pub(crate) struct Case<'a> {
    pub(crate) category: &'a str,
    pub(crate) input: &'a str,
    pub(crate) expected: &'a str,
    pub(crate) context: &'a str,
    source: &'a str,
    row: &'a str,
    settle: bool,
}

/// 固定条按当前候选自然宽度能放几条(1..=9),与产品 UI 的 `strip_capacity` 同口径。
pub(crate) fn strip_page_size(engine: &Engine) -> usize {
    typing::strip_page_size(engine)
}

/// 按候选条自适应页大小模拟选词成本;返回 `(选词次数, 翻页次数)`。
pub(crate) fn input_cost_strip(engine: &mut Engine, expected: &str) -> (i64, i64) {
    typing::input_cost(engine, expected, PageSize::Strip)
}

pub(crate) fn cases(corpus: &'static str) -> (Vec<Case<'static>>, usize) {
    parse_cases(corpus, false)
}

fn parse_cases(corpus: &'static str, accuracy: bool) -> (Vec<Case<'static>>, usize) {
    let mut rows = Vec::new();
    let mut malformed = 0;
    for line in corpus.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(category), Some(source), Some(input), Some(expected)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            malformed += 1;
            continue;
        };
        let context = fields.next().unwrap_or("");
        let settle = if accuracy {
            match fields.next() {
                Some("1") => true,
                Some("0") => false,
                _ => {
                    malformed += 1;
                    continue;
                }
            }
        } else {
            true
        };
        rows.push(Case {
            category,
            input,
            expected,
            context,
            source,
            row: line,
            settle,
        });
    }
    (rows, malformed)
}

fn escape(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

/// 子命令里最常见的 `--flag 值` 读取。
pub(crate) fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|at| args.get(at + 1))
        .map(String::as_str)
}

/// 读一份语料到进程结束:泄漏成 `'static`,省得 `Case` 带生命周期穿过线程。
pub(crate) fn read_corpus(path: &str) -> Result<&'static str, String> {
    let body = std::fs::read_to_string(path).map_err(|err| format!("{path}: {err}"))?;
    Ok(Box::leak(body.into_boxed_str()))
}

/// 读一份语料并解析用例;坏行数一起返回。
pub(crate) fn load_cases(path: &str) -> Result<(Vec<Case<'static>>, usize), String> {
    Ok(parse_cases(read_corpus(path)?, false))
}

/// 可用核数,至少 1。
pub(crate) fn cores() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .max(1)
}

/// 按核数切块并行,按原顺序拼回结果;每块自带引擎与模型句柄,块间无共享可变状态。
pub(crate) fn parallel<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    run: impl Fn(&[T]) -> Vec<R> + Sync,
) -> Vec<R> {
    let chunk = items.len().div_ceil(workers.max(1)).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|part| scope.spawn(|| run(part)))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("分片线程"))
            .collect()
    })
}

/// 子命令共用的一次性输入:主词典、可选搭配表与可选两档模型。
pub(crate) struct Inputs {
    pub(crate) dict: Arc<Dictionary>,
    pub(crate) gram: Option<Arc<Gram>>,
    pub(crate) models: Option<Models>,
}

impl Inputs {
    /// 按 `--dict` / `--gram` / `--rerank-dir` 加载;词典缺失或读不动都报错。
    pub(crate) fn load(args: &[String]) -> Result<Self, String> {
        Ok(Self {
            dict: load_dict(args)?,
            gram: gram_of(args),
            models: models_of(args)?,
        })
    }

    /// 新建引擎:可选搭配表、默认模糊档,学习开关由调用方定。
    pub(crate) fn engine(&self, learning: bool) -> Engine {
        let mut engine = bench::make_engine(&self.dict, &self.gram, Fuzzy::auto());
        engine.set_learning(learning);
        engine
    }

    /// 入口已经校验过模型时直接取,省得每条路径都 `?`。
    pub(crate) fn pair(&self) -> &Models {
        self.models.as_ref().expect("子命令入口已校验模型")
    }
}

/// `--dict` 的主词典;缺失或读不动都返回可读错误。
pub(crate) fn load_dict(args: &[String]) -> Result<Arc<Dictionary>, String> {
    let path = value(args, "--dict").ok_or("需要 --dict 主词典")?;
    let (dict, _) =
        Dictionary::from_path(Path::new(path)).map_err(|err| format!("{path}: {err}"))?;
    Ok(Arc::new(dict))
}

/// 子命令入口:读主词典,失败打印并返回 `None`(调用方 `return 2`)。
pub(crate) fn dict_or_exit(args: &[String]) -> Option<Arc<Dictionary>> {
    match load_dict(args) {
        Ok(dict) => Some(dict),
        Err(error) => {
            eprintln!("{error}");
            None
        }
    }
}

/// 可选模型:给了但读不动只提示,不中断(个性化/转换/噪声都能无模型跑)。
pub(crate) fn models_or_warn(args: &[String]) -> Option<Models> {
    match models_of(args) {
        Ok(models) => models,
        Err(error) => {
            eprintln!("模型加载失败: {error}");
            None
        }
    }
}

/// 子命令入口:读语料,失败打印(带调用方给的上下文)并返回 `None`。
pub(crate) fn cases_or_exit(path: &str) -> Option<(Vec<Case<'static>>, usize)> {
    match load_cases(path) {
        Ok(cases) => Some(cases),
        Err(error) => {
            eprintln!("读语料失败 {path}: {error}");
            None
        }
    }
}

/// `--gram` / `--collocation`;打不开就当没有搭配表。
pub(crate) fn gram_of(args: &[String]) -> Option<Arc<Gram>> {
    value(args, "--gram")
        .or_else(|| value(args, "--collocation"))
        .and_then(|path| Gram::open(Path::new(path)).ok().map(Arc::new))
}

/// `--rerank-dir`;给了但加载失败要报错,不给就是 `None`。
pub(crate) fn models_of(args: &[String]) -> Result<Option<Models>, String> {
    value(args, "--rerank-dir")
        .map(|dir| rerank::load(Path::new(dir)))
        .transpose()
}

/// 候选排名:归一化命中位置。与 `bench::eval_texts` 同口径:快捷项与固定项不占名额。
pub(crate) fn rank_of(engine: &Engine, expected: &str) -> i64 {
    typing::scored(engine)
        .position(|text| bench::matches_normalized(text, expected))
        .map_or(-1, |rank| rank as i64)
}

/// 候选排名的三项一次算完:归一化命中、严格命中与首选文本。
///
/// `expected` 传原文:归一化只在这里做一次,严格命中仍按原文比。
pub(crate) fn ranks(engine: &Engine, expected: &str) -> (i64, i64, String) {
    let gold = bench::normalize(expected);
    let mut out = (-1, -1, String::new());
    for (at, text) in typing::scored(engine).enumerate() {
        if at == 0 {
            out.2 = text.to_owned();
        }
        if out.0 < 0 && bench::matches_normalized(text, &gold) {
            out.0 = at as i64;
        }
        if out.1 < 0 && text == expected {
            out.1 = at as i64;
        }
    }
    out
}

pub(crate) fn pct(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    values[((p / 100.0) * (values.len() - 1) as f64).round() as usize]
}

/// 一条用例的逐条结果,列序同 `COLUMNS`。
struct Outcome {
    rank: i64,
    strict_rank: i64,
    top1: String,
    ms: f64,
    rank_8m: i64,
    strict_rank_8m: i64,
    rank_settled: i64,
    strict_rank_settled: i64,
    top1_settled: String,
    /// top-1 与期望文本的首个不同字位置；-1 表示完全一致。
    error_pos: i64,
    pool_rank: i64,
    pool_len: usize,
    ms_8m: f64,
    ms_25m: f64,
    picks: i64,
    pages: i64,
}

/// 在整串键入结束后模拟两档重排;不模拟实际逐键或停顿调度。
pub(crate) fn apply_rerank(
    engine: &mut Engine,
    four: &mut Rerank,
    five: &mut Rerank,
    expected: &str,
) -> (i64, f64, f64) {
    if skip_rerank(engine) {
        return (rank_of(engine, expected), 0.0, 0.0);
    }
    let ms_8m = apply_sync(engine, four);
    let rank_8m = rank_of(engine, expected);
    (rank_8m, ms_8m, apply_settled(engine, five, Some(four)))
}

fn skip_rerank(engine: &Engine) -> bool {
    engine
        .candidates_detailed()
        .iter()
        .any(|cand| cand.quick || cand.pinned)
}

pub(crate) fn apply_sync(engine: &mut Engine, four: &mut Rerank) -> f64 {
    let snap = crate::rerank::snapshot(engine);
    let texts: Vec<&str> = snap.texts.iter().map(String::as_str).collect();
    let started = Instant::now();
    // 与 `lueying_core::session::sync_worthwhile` 同一门控:没有上文就跳过。
    let promote = (!snap.context.is_empty())
        .then(|| four.decide(&snap.context, &texts, &snap.facts))
        .flatten();
    let ms_8m = started.elapsed().as_secs_f64() * 1000.0;
    if let Some(index) = promote {
        engine.promote(index);
    }
    ms_8m
}

pub(crate) fn apply_settled(
    engine: &mut Engine,
    five: &mut Rerank,
    filter: Option<&mut Rerank>,
) -> f64 {
    let snap = crate::rerank::snapshot(engine);
    let texts: Vec<&str> = snap.texts.iter().map(String::as_str).collect();
    let started = Instant::now();
    let promote = five.decide_settled_prefiltered(&snap.context, &texts, &snap.facts, None, filter);
    let ms_25m = started.elapsed().as_secs_f64() * 1000.0;
    if let Some(index) = promote {
        engine.promote(index);
    }
    ms_25m
}

/// top-1 的首个错字位置；-1 表示一致，0 表示第一个字就错。
fn first_error_position(text: &str, expected: &str) -> i64 {
    let text = bench::normalize(text);
    let expected = bench::normalize(expected);
    if text == expected {
        return -1;
    }
    text.chars()
        .zip(expected.chars())
        .position(|(a, b)| a != b)
        .map_or_else(
            || text.chars().count().min(expected.chars().count()) as i64,
            |at| at as i64,
        )
}

/// 一片用例的评测;每片自带引擎与模型句柄,片间无共享可变状态。
fn run_chunk(
    chunk: &[&Case],
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    models: Option<&Models>,
) -> Vec<Outcome> {
    let mut engine = bench::make_engine(dict, gram, Fuzzy::auto());
    // 成本模拟要真的选词,不关学习的话前面的用例会抬高后面的答案。
    engine.set_learning(false);
    let mut four = models.map(|m| Rerank::new(&m.four));
    let mut five = models.map(|m| Rerank::new(&m.five));
    let mut out = Vec::with_capacity(chunk.len());
    for case in chunk {
        typing::enter_context_fresh(&mut engine, case.context);
        let started = Instant::now();
        typing::type_input(&mut engine, case.input);
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        let (rank, strict_rank, top1) = ranks(&engine, case.expected);
        let expected = bench::normalize(case.expected);
        // 重排池:只留整键候选,即重排真正能比较的那部分。
        let (mut pool_len, mut pool_rank) = (0usize, -1i64);
        for cand in engine.candidates_detailed() {
            if cand.no_learn || cand.quick || !cand.full {
                continue;
            }
            if pool_rank < 0 && bench::matches_normalized(&cand.text, &expected) {
                pool_rank = pool_len as i64;
            }
            pool_len += 1;
        }
        let skip = skip_rerank(&engine);
        let ms_8m = match four.as_mut() {
            Some(four) if !skip => apply_sync(&mut engine, four),
            _ => 0.0,
        };
        let (rank_8m, strict_rank_8m, _) = ranks(&engine, case.expected);
        let ms_25m = match (five.as_mut(), four.as_mut()) {
            (Some(five), Some(four)) if case.settle && !skip => {
                apply_settled(&mut engine, five, Some(four))
            }
            (Some(five), _) if case.settle && !skip => apply_settled(&mut engine, five, None),
            _ => 0.0,
        };
        let top1_settled = typing::scored(&engine)
            .next()
            .map_or(String::new(), ToString::to_string);
        let final_top = if case.settle { &top1_settled } else { &top1 };
        let error_pos = first_error_position(final_top, &expected);
        let (rank_settled, strict_rank_settled) = if case.settle {
            let (rank, strict, _) = ranks(&engine, case.expected);
            (rank, strict)
        } else {
            (-2, -2)
        };
        let (picks, pages) = typing::input_cost(&mut engine, &expected, PageSize::Strip);
        out.push(Outcome {
            rank,
            strict_rank,
            top1,
            ms,
            rank_8m,
            strict_rank_8m,
            rank_settled,
            strict_rank_settled,
            top1_settled,
            error_pos,
            pool_rank,
            pool_len,
            ms_8m,
            ms_25m,
            picks,
            pages,
        });
    }
    out
}

/// 私有语料与用户语料:逐条文字只允许出现在加密文件里。
pub(crate) fn is_sensitive(name: &str) -> bool {
    name.starts_with("eval-private") || name.starts_with("eval-user")
}

/// 跑一份语料的第 `shard.0` 片(共 `shard.1` 片),返回失败数。
pub fn run(
    dict: Arc<Dictionary>,
    gram: Option<Arc<Gram>>,
    models: Option<&Models>,
    corpus: Option<&str>,
    shard: (usize, usize),
    accuracy: bool,
) -> usize {
    let (body, name) = match corpus {
        Some(path) => {
            let name = Path::new(path)
                .file_stem()
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
            (read_corpus(path).expect("读语料"), name)
        }
        None => (CORPUS, CORPUS_NAME.to_string()),
    };
    let (cases, malformed) = parse_cases(body, accuracy);
    let (at, total) = shard;
    let picked: Vec<&Case> = cases.iter().skip(at).step_by(total.max(1)).collect();

    // 用例互不依赖,按核数分片并行。模型权重在 Arc 后共享,每线程只多一份轻量句柄。
    let outcomes = parallel(&picked, cores(), |chunk| {
        run_chunk(chunk, &dict, &gram, models)
    });

    let mut tsv = String::new();
    let _ = writeln!(tsv, "# schema={SCHEMA}");
    let _ = writeln!(tsv, "# engine=lueying {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(tsv, "# corpus={name}");
    let _ = writeln!(tsv, "# kind=items\n{COLUMNS}");
    for (index, (case, item)) in picked.iter().zip(outcomes).enumerate() {
        let case_ref = if accuracy {
            case.source.to_string()
        } else {
            // Legacy pairing uses the original ordinal and includes the unexported context.
            let mut hash = DefaultHasher::new();
            case.row.hash(&mut hash);
            format!("{}:{:016x}", at + index * total, hash.finish())
        };
        let _ = writeln!(
            tsv,
            "{}\t{}\t{}\t{}\t{}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            case.category,
            escape(case.input),
            escape(case.expected),
            item.rank,
            escape(&item.top1),
            item.ms,
            item.rank_8m,
            item.rank_settled,
            escape(&item.top1_settled),
            item.pool_rank,
            item.pool_len,
            item.ms_8m,
            item.ms_25m,
            item.picks,
            item.pages,
            case_ref,
            item.strict_rank,
            item.strict_rank_8m,
            item.strict_rank_settled,
            item.error_pos,
        );
    }
    let path = format!("target/bench/{name}.{at}.tsv");
    let written = std::fs::create_dir_all("target/bench")
        .and_then(|()| std::fs::write(&path, tsv))
        .map_err(|error| eprintln!("写 {path} 失败: {error}"))
        .is_ok();
    println!("{path}: {} 条", picked.len());
    usize::from(malformed > 0) + usize::from(picked.is_empty()) + usize::from(!written)
}
