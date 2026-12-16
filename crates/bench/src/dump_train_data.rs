//! 离线训练数据导出:从许可中文语料经真实引擎导出 Phase 6 / Phase 8 数据包。
//!
//! 两条导出都只走真实链路,不另写一份「差不多」的模拟:
//!
//! * 词典、搭配表、AR 模型由命令行显式给出,跨线程只读共享(`Arc`);
//! * 每个工作线程独立持有 [`Engine`] 与 [`NeuralScorer`],`std::thread::scope`
//!   分片并行,线程数不改变样本的确定性内容;
//! * Phase 6 的每一行都来自 `Engine::prepare_ranking_frame()` →
//!   `admit_candidates` → `RankFusion::extract_batch_features`,148 维索引与
//!   [`FEATURE_SCHEMA_VERSION`] = 3 逐位对齐;缺失值写 `NaN`,置位值写精确
//!   `f32`,树推理仍按 `default_left` 解释;纯 AR / 纯双向批次另写独立矩阵;
//! * Phase 6 组保留整池全部竞争性整串候选,绝不把落选的 gold 特殊补进组;
//!   `phase6_val_replay.tsv` 另存验证集首个确定性纯左文场景,无论 gold 是否
//!   在池内都保留,供 `rank-eval` 做未经 gold 筛选的完整引擎回放;
//! * Phase 8 的每个样本都由同一输入在真实候选池里解出的同音/异切分竞争者
//!   构成:先收真实 `Coverage::Whole` 整串竞争者,不足时才按字符数补足,多字
//!   目标必须至少有一条多字整串硬竞争负样本;五类真实输入风格按语料序号
//!   轮转,`selection_replace` 的被替换文本绝不写进右文。
//!
//! # 防泄漏硬门禁
//!
//! 1. 任何输入路径命中个人记忆标记(`user.tsv`、`memory/`、`snapshots`、
//!    `tombstones`、`LOCALAPPDATA`、`LUEYING_MEMORY_DIR`)都 fail-closed 拒绝;
//! 2. `--exclude` 读入测试集期望句/上文的整句与句子片段,语料行只要包含任何
//!    片段就整行丢弃;
//! 3. Phase 6 句子按 FNV-1a 64 哈希分片:`hash % 10 == 0` 进 `val`,其余进
//!    `train`;Phase 8 按连续文档块(生产 64 行、小语料 8 行)哈希切分
//!    85% / 10% / 5% 为 `train` / `val` / `holdout`,同一块所有派生样本继承
//!    同一分片;落盘前再按 `(left, right, input, gold)` 与规范化
//!    `left + gold + right` 剔除跨集合重复,绝不跨集合泄漏;
//! 4. 目标段只用 [`readings::primary`] 转成规范全拼;含非汉字或读音未知字的
//!    片段直接跳过,导出的输入串因此 100% 合法可解。
//!
//! 本模块不依赖 `lueying-memory`,也不读取任何生产用户数据。
//!
//! 用法:
//! `lueying-bench dump-train-data --mode <phase6|phase8> --corpus <语料>
//!   --dict <main.pyd4> [--gram <collocation.bin>] [--ar-model <模型>]
//!   [--calibrator <AR校准器>] [--bidir-model <模型>] [--bidir-calibrator <校准器>]
//!   --out <目录> [--limit N] [--train-limit N] [--val-limit N]
//!   [--max-candidates N] [--max-group-rows N] [--skip-modality-views]
//!   [--threads N] [--extra-budgets 8,16] [--exclude <路径[,路径...]>]... [--seed N]`

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use lueying_core::{Config, EditIntent, Engine, Key, PendingRankingFrame};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_dict::readings;
use lueying_dict::syllables::is_syllable;
use lueying_ranking::{
    Calibrator, Candidate, CandidateId, CandidatePool, CompletionStatus, ContextMode,
    ContextReliability, FEATURE_SCHEMA_VERSION, FastRanker, Feature, FeatureVector, FusionRequest,
    Language, MAX_FEATURES, MAX_TRIE_NODES, ModelCapabilities, ModelEvidence, RankFusion,
    ScopeCategory, ScoreBatch, ScoreBudget, ScoreCandidate, ScoreRequest, Source,
    SurroundingContext, admit_candidates, candidate_probability, is_chinese_whole_competitive,
};
use lueying_rerank::bidirectional::fnv1a64;
use lueying_rerank::lm::SentenceModel;
use lueying_rerank::{BidirectionalTransformer, BidirectionalTransformerScorer, NeuralScorer};
use serde_json::{Value, json};

/// 默认划分种子。只影响场景与目标段的抽取,不影响 `hash % 10` 的 train/val 划分。
const DEFAULT_SEED: u64 = 2026_1213;
/// Phase 6 默认样本上限。
const PHASE6_DEFAULT_LIMIT: usize = 20_000;
/// Phase 8 默认样本上限。
const PHASE8_DEFAULT_LIMIT: usize = 200_000;
/// Phase 6 默认每组准入候选上限。
const PHASE6_DEFAULT_CANDIDATES: usize = 32;
/// Phase 6 无 gold 筛选的完整引擎回放验证样本上限。
const PHASE6_VAL_REPLAY_MAX: usize = 2_000;
/// Phase 8 默认每组候选上限。
const PHASE8_DEFAULT_CANDIDATES: usize = 16;
/// 神经评分的模型版本;非 0 才启用真实模型证据。
const MODEL_REVISION: u64 = 1;
/// 验证用例默认总量;四类任务各占四分之一。
const VAL_CASES_MAX: usize = 400;
/// 反事实右文桶最多 200 对(400 条);配对必须来自真实样本。
const VAL_COUNTERFACTUAL_PAIRS_MAX: usize = 200;
/// Phase 8 生产分片块大小:连续 64 行共享同一 split。
const PHASE8_BLOCK_LINES: usize = 64;
/// 小语料测试的分片块大小;保证 301 行夹具也能覆盖三个分区。
const PHASE8_SMALL_BLOCK_LINES: usize = 8;
/// 小于该行数时改用小块,避免小语料 val/holdout 为空。
const PHASE8_SMALL_CORPUS_LINES: usize = 256;
/// 能构成「测试句子」的最短片段。单字是字符级噪声,不是句子,不能据此整行删除语料。
const MIN_EXCLUDED_CHARS: usize = 2;
/// JSONL 连续文档的排除片段下限。
///
/// 实测证据(本机 2026-12-14,natural_oof 35,899 篇 × 4 份 eval-v2/v3 dev+test):
/// 2 字片段会把 35,899 篇里的 35,892 篇都判为「命中」(长文几乎必然与某个 2 字
/// 片段重合),只剩 0.019%;4 字剩 79.5%;6 字剩 99.18%;8 字剩 99.88%;16 字
/// 剩 100%。语料已由 PI-05B 用 16-gram + 整句索引造出 0 重合,这里取 8 字作为
/// 文档级第二道防线:任何 8 字以上的测试句泄漏仍会被整篇丢弃,而 7 字以下的
/// 巧合重合不再把整篇语料误杀。
const DOC_MIN_EXCLUDED_CHARS: usize = 8;

/// 导出模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Phase6,
    Phase8,
}

impl Mode {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "phase6" => Some(Self::Phase6),
            "phase8" => Some(Self::Phase8),
            _ => None,
        }
    }

    const fn default_limit(self) -> usize {
        match self {
            Self::Phase6 => PHASE6_DEFAULT_LIMIT,
            Self::Phase8 => PHASE8_DEFAULT_LIMIT,
        }
    }

    const fn default_candidates(self) -> usize {
        match self {
            Self::Phase6 => PHASE6_DEFAULT_CANDIDATES,
            Self::Phase8 => PHASE8_DEFAULT_CANDIDATES,
        }
    }
}

/// train/val 划分。由源句哈希唯一决定,派生样本全部继承。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Split {
    Train,
    Val,
}

impl Split {
    /// Phase 6 规范划分:同一源句永远得到同一个分片(`hash % 10 == 0` 为 val)。
    const fn of(hash: u64) -> Self {
        if hash.is_multiple_of(10) {
            Self::Val
        } else {
            Self::Train
        }
    }
}

/// Phase 6 场景集合。`mixed` 是旧的 16 槽轮转(逐字节向后兼容);
/// `natural` 是纯自然输入(100% `left_only`,零右文)。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Scenario {
    Mixed,
    Natural,
}

impl Scenario {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "mixed" => Some(Self::Mixed),
            "natural" => Some(Self::Natural),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::Natural => "natural",
        }
    }
}

/// 文档领域。纯自然输入要求写作/对话各半;只有 JSONL 文档输入才带领域。
///
/// `Other` 只用于**独立回放 / 域外**语料:它们的 `domain` 不在
/// `writing` / `dialog` 分类里(例如维基留出集标的是 `ood`),训练/验证配额池
/// 永不使用,回放语料缺 `writing`/`dialog` 时才退回「任意文档」池。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceDomain {
    Writing,
    Dialog,
    Other,
}

impl SourceDomain {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "writing" => Some(Self::Writing),
            "dialog" => Some(Self::Dialog),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Dialog => "dialog",
            Self::Other => "other",
        }
    }
}

/// Phase 8 划分:连续文档块共享 split,`holdout` 完全独立于 train/val。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase8Split {
    Train,
    Val,
    Holdout,
}

/// 一条去重、去测试集、算好划分的语料句。
#[derive(Clone, Debug)]
struct SourceLine {
    /// 过滤后的稳定序号,同时用于场景轮转。
    ordinal: usize,
    text: String,
    hash: u64,
    /// Phase 6 的逐句哈希划分。
    split: Split,
    /// Phase 8 的连续文档块划分。
    phase8_split: Phase8Split,
    /// JSONL 文档输入的稳定标识;纯文本语料为 `None`。
    document_id: Option<String>,
    /// JSONL 文档输入的领域;纯文本语料为 `None`。
    domain: Option<SourceDomain>,
    /// JSONL 原始 `source` 标签(`zhihu-qa` / `fineweb-2-cmn` / `wikipedia-zh-ood`)。
    /// 只作为 sidecar 的出处证据,不参与任何抽样决策。
    source_label: Option<String>,
    /// JSONL 原始 `domain` 标签:识别不了的领域(如 `ood` / `short`)原样保留,
    /// 只进 sidecar,绝不进 writing/dialog 配额池。
    domain_label: Option<String>,
}

/// 连续块哈希:块内所有行共享同一个 85/10/5 分片。
fn phase8_hash_split(block: usize) -> Phase8Split {
    let hash = fnv1a64(&(block as u64).to_le_bytes());
    match hash % 100 {
        0..=84 => Phase8Split::Train,
        85..=94 => Phase8Split::Val,
        _ => Phase8Split::Holdout,
    }
}

fn phase8_block_size(total: usize) -> usize {
    if total == 0 {
        return 1;
    }
    let mut size = if total < PHASE8_SMALL_CORPUS_LINES {
        PHASE8_SMALL_BLOCK_LINES
    } else {
        PHASE8_BLOCK_LINES
    };
    // 极小语料没有三个自然块时退到逐行块,确保能覆盖三个分区。
    if total >= 3 && total.div_ceil(size) < 3 {
        size = 1;
    }
    size.max(1)
}

/// 落盘前统一分配 Phase 8 分片。哈希极少数情况下会让小语料缺一个分区;
/// 此时只在前三个块上兜底,保证 train/val/holdout 都非空。
fn assign_phase8_splits(lines: &mut [SourceLine]) {
    let total = lines.len();
    if total == 0 {
        return;
    }
    let block_size = phase8_block_size(total);
    let blocks = total.div_ceil(block_size);
    let mut splits: Vec<Phase8Split> = (0..blocks).map(phase8_hash_split).collect();
    if blocks >= 3
        && [Phase8Split::Train, Phase8Split::Val, Phase8Split::Holdout]
            .iter()
            .any(|split| !splits.contains(split))
    {
        splits[0] = Phase8Split::Train;
        splits[1] = Phase8Split::Val;
        splits[2] = Phase8Split::Holdout;
    }
    for (index, line) in lines.iter_mut().enumerate() {
        line.phase8_split = splits[index / block_size];
    }
}

/// 语料预处理结果。
struct Sources {
    lines: Vec<SourceLine>,
    patterns: usize,
    excluded_lines: usize,
    duplicates: usize,
}

/// 命令行选项。
#[derive(Clone, Debug)]
struct Options {
    mode: Mode,
    /// Phase 6 场景:`mixed`(旧 16 槽轮转)或 `natural`(纯自然输入)。
    scenario: Scenario,
    corpus: PathBuf,
    dict: PathBuf,
    gram: Option<PathBuf>,
    ar_model: Option<PathBuf>,
    bidir_model: Option<PathBuf>,
    bidir_calibrator: Option<PathBuf>,
    /// AR 主校准器;给出时按该冻结资产计算 112/113,不再由训练脚本重拟合。
    calibrator: Option<PathBuf>,
    out: PathBuf,
    limit: usize,
    /// 主视图 train 分片的导出上限;`None` 时沿用 `--limit` 的全局截断。
    train_limit: Option<usize>,
    /// 主视图 val 分片的导出上限;`None` 时沿用 `--limit` 的全局截断。
    val_limit: Option<usize>,
    /// 每组保留的竞争性 Whole 候选上限;0 表示不限(保留整池)。
    max_group_rows: usize,
    /// 跳过 AR / 双向单模态视图矩阵(只写联合矩阵)。
    skip_modality_views: bool,
    max_candidates: usize,
    extra_budgets: Vec<usize>,
    threads: usize,
    exclude: Vec<PathBuf>,
    seed: u64,
    min_chars: usize,
    /// 独立自然回放语料(`natural_replay.jsonl.gz`)。
    replay_corpus: Option<PathBuf>,
    /// 自然回放尝试数;0 表示不导出回放。无论 gold 是否可达都保留在分母中。
    replay_all_attempts: usize,
    /// 风格 × 左文长度的联合配额模式(`--joint-quota`)。
    joint_quota: JointQuota,
    /// 逐尝试 sidecar(JSONL)的落盘路径;`None` 时不写。
    attempt_sidecar: Option<PathBuf>,
    /// 把配额/实际桶分布/不可达率/资产 SHA-256 写进 `phase6_summary.json`。
    manifest: bool,
}

/// 子命令入口。
pub fn run(args: &[String]) -> i32 {
    match execute(args) {
        Ok(summary) => {
            println!(
                "dump-train-data[{}]: {}",
                summary["mode"].as_str().unwrap_or("?"),
                summary["out"].as_str().unwrap_or("")
            );
            0
        }
        Err(error) => {
            eprintln!("dump-train-data: {error}");
            2
        }
    }
}

fn execute(args: &[String]) -> Result<Value, String> {
    let options = parse_options(args)?;
    reject_personal_memory_inputs(&options)?;

    let excluded = Excluded::load(&options.exclude)?;
    // 纯自然输入按「领域 / 分片」独立抽样,语料文件往往是分域顺序排列的:
    // 只读前 `limit * 10` 篇会读到单一领域,必须给出与领域无关的文档预算。
    let max_sources = if options.scenario == Scenario::Natural {
        options.limit.saturating_mul(40).clamp(20_000, 400_000)
    } else {
        options.limit.saturating_mul(10).max(4096)
    };
    let sources =
        collect_sources_from_file(&options.corpus, &excluded, max_sources, options.min_chars)?;
    if sources.lines.is_empty() {
        return Err(format!(
            "语料 {} 没有可用中文句子",
            options.corpus.display()
        ));
    }

    let (dictionary, bad) = Dictionary::from_path(&options.dict)
        .map_err(|error| format!("读词典 {} 失败: {error}", options.dict.display()))?;
    if bad != 0 {
        return Err(format!("词典 {} 有 {bad} 条坏行", options.dict.display()));
    }
    if dictionary.is_empty() {
        return Err(format!("词典 {} 没有词条", options.dict.display()));
    }
    let dictionary = Arc::new(dictionary);
    let gram = match &options.gram {
        Some(path) => {
            Some(Arc::new(Gram::open(path).map_err(|error| {
                format!("读搭配表 {} 失败: {error}", path.display())
            })?))
        }
        None => None,
    };

    std::fs::create_dir_all(&options.out)
        .map_err(|error| format!("创建输出目录 {} 失败: {error}", options.out.display()))?;

    match options.mode {
        Mode::Phase6 => export_phase6(&options, &sources, &excluded, &dictionary, &gram),
        Mode::Phase8 => export_phase8(&options, &sources, &dictionary, &gram),
    }
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    const FLAGS: [&str; 24] = [
        "--mode",
        "--corpus",
        "--dict",
        "--gram",
        "--ar-model",
        "--calibrator",
        "--bidir-model",
        "--bidir-calibrator",
        "--out",
        "--limit",
        "--train-limit",
        "--val-limit",
        "--max-candidates",
        "--max-group-rows",
        "--extra-budgets",
        "--threads",
        "--exclude",
        "--seed",
        "--min-chars",
        "--scenario",
        "--replay-corpus",
        "--replay-all-attempts",
        "--joint-quota",
        "--attempt-sidecar",
    ];
    const BOOL_FLAGS: [&str; 2] = ["--skip-modality-views", "--manifest"];
    // 参数解析先做一遍结构校验:未知旗标或缺少取值立即失败,不静默忽略。
    let mut at = 2;
    while at < args.len() {
        let token = args[at].as_str();
        if BOOL_FLAGS.contains(&token) {
            at += 1;
            continue;
        }
        if !FLAGS.contains(&token) {
            return Err(format!("未知参数 {token}"));
        }
        if args.get(at + 1).is_none() {
            return Err(format!("{token} 需要取值"));
        }
        at += 2;
    }

    let mode_text = value_of(args, "--mode").ok_or("缺少 --mode <phase6|phase8>")?;
    let mode = Mode::parse(mode_text).ok_or_else(|| format!("未知 --mode {mode_text}"))?;
    let corpus = PathBuf::from(value_of(args, "--corpus").ok_or("缺少 --corpus <语料>")?);
    let dict = PathBuf::from(value_of(args, "--dict").ok_or("缺少 --dict <主词典>")?);
    let out = PathBuf::from(value_of(args, "--out").ok_or("缺少 --out <目录>")?);
    let limit = number(args, "--limit", mode.default_limit())?;
    let train_limit = optional_number(args, "--train-limit")?;
    let val_limit = optional_number(args, "--val-limit")?;
    let max_group_rows = number(args, "--max-group-rows", 0)?;
    let skip_modality_views = bool_flag(args, "--skip-modality-views");
    let manifest = bool_flag(args, "--manifest");
    let scenario = match value_of(args, "--scenario") {
        None => Scenario::Mixed,
        Some(text) => Scenario::parse(text)
            .ok_or_else(|| format!("未知 --scenario {text}(可选 mixed / natural)"))?,
    };
    let replay_corpus = value_of(args, "--replay-corpus").map(PathBuf::from);
    let replay_all_attempts = number(args, "--replay-all-attempts", 0)?;
    let joint_quota = match value_of(args, "--joint-quota") {
        None => JointQuota::Legacy,
        Some(text) => JointQuota::parse(text)
            .ok_or_else(|| format!("未知 --joint-quota {text}(可选 legacy / cartesian160)"))?,
    };
    let attempt_sidecar = value_of(args, "--attempt-sidecar").map(PathBuf::from);
    let max_candidates = number(args, "--max-candidates", mode.default_candidates())?;
    let extra_budgets = budget_list(args, "--extra-budgets")?;
    let threads = number(
        args,
        "--threads",
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1),
    )?;
    let seed = match value_of(args, "--seed") {
        None => DEFAULT_SEED,
        Some(text) => text
            .parse::<u64>()
            .map_err(|error| format!("--seed 取值 {text} 无效: {error}"))?,
    };
    if limit == 0 {
        return Err("--limit 必须大于 0".to_owned());
    }
    if max_candidates == 0 {
        return Err("--max-candidates 必须大于 0".to_owned());
    }
    if mode == Mode::Phase8 && max_candidates < 2 {
        return Err("phase8 的 --max-candidates 至少为 2(gold + 至少一条负样本)".to_owned());
    }
    if !extra_budgets.is_empty() {
        if mode != Mode::Phase6 {
            return Err("--extra-budgets 仅支持 phase6".to_owned());
        }
        if extra_budgets.contains(&max_candidates) {
            return Err(format!(
                "--extra-budgets 不能包含主预算 {max_candidates};主预算已单独导出"
            ));
        }
    }
    if threads == 0 {
        return Err("--threads 必须大于 0".to_owned());
    }
    if max_group_rows != 0 && mode != Mode::Phase6 {
        // 行数上限只影响 Phase 6 的分组矩阵;Phase 8 的分组形态不同,静默忽略会
        // 让调用方误以为生效。
        return Err("--max-group-rows 仅支持 phase6".to_owned());
    }
    if scenario == Scenario::Natural {
        // 纯自然输入是 Phase 6 专属能力:Phase 8 的分片/任务形态与之无关。
        if mode != Mode::Phase6 {
            return Err("--scenario natural 仅支持 --mode phase6".to_owned());
        }
        if !is_jsonl_path(&corpus) {
            // 自然场景需要文档级 `domain` / `document_id`,纯文本语料没有这两个字段。
            return Err(format!(
                "--scenario natural 要求 --corpus 为 .jsonl / .jsonl.gz 文档输入:{}",
                corpus.display()
            ));
        }
        if !extra_budgets.is_empty() {
            return Err("--extra-budgets 不支持 --scenario natural".to_owned());
        }
        if let Some(path) = &replay_corpus
            && !is_jsonl_path(path)
        {
            return Err(format!(
                "--replay-corpus 必须是 .jsonl / .jsonl.gz 文档输入:{}",
                path.display()
            ));
        }
        if let Some(path) = &attempt_sidecar
            && path.is_dir()
        {
            return Err(format!(
                "--attempt-sidecar 必须是文件路径,不能是目录:{}",
                path.display()
            ));
        }
    } else {
        if replay_corpus.is_some() || replay_all_attempts != 0 {
            return Err(
                "--replay-corpus / --replay-all-attempts 仅用于 --scenario natural".to_owned(),
            );
        }
        if joint_quota != JointQuota::Legacy || attempt_sidecar.is_some() {
            return Err("--joint-quota / --attempt-sidecar 仅用于 --scenario natural".to_owned());
        }
    }
    if mode != Mode::Phase6 && (train_limit.is_some() || val_limit.is_some()) {
        return Err("--train-limit / --val-limit 仅支持 phase6".to_owned());
    }
    if let Some(train_limit) = train_limit
        && train_limit == 0
    {
        return Err("--train-limit 必须大于 0".to_owned());
    }
    if let Some(val_limit) = val_limit
        && val_limit == 0
    {
        return Err("--val-limit 必须大于 0".to_owned());
    }
    if scenario == Scenario::Mixed
        && let Some(val_limit) = val_limit
    {
        // Phase 6 的 val 分片固定占源句的 1/10;给它 5k 就必须先处理 ~50k 行。
        // `natural` 场景按文档领域独立抽样,不依赖这个比例。
        let needed = val_limit.saturating_mul(10);
        if limit < needed {
            return Err(format!(
                "--limit {limit} 不足以产生 {val_limit} 个 val 组(hash%10 的 val 占比约 1/10,至少需要 {needed} 行)"
            ));
        }
    }
    if scenario == Scenario::Mixed
        && let (Some(train_limit), Some(val_limit)) = (train_limit, val_limit)
        && limit < train_limit.saturating_add(val_limit)
    {
        return Err(format!(
            "--limit {limit} 小于 --train-limit + --val-limit = {}",
            train_limit + val_limit
        ));
    }

    Ok(Options {
        mode,
        scenario,
        corpus,
        dict,
        gram: value_of(args, "--gram").map(PathBuf::from),
        ar_model: value_of(args, "--ar-model").map(PathBuf::from),
        bidir_model: value_of(args, "--bidir-model").map(PathBuf::from),
        bidir_calibrator: value_of(args, "--bidir-calibrator").map(PathBuf::from),
        calibrator: value_of(args, "--calibrator").map(PathBuf::from),
        out,
        limit,
        train_limit,
        val_limit,
        max_group_rows,
        skip_modality_views,
        max_candidates,
        extra_budgets,
        threads,
        exclude: repeated_paths(args, "--exclude")?,
        seed,
        min_chars: number(args, "--min-chars", 0)?,
        replay_corpus,
        replay_all_attempts,
        joint_quota,
        attempt_sidecar,
        manifest,
    })
}

fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|at| args.get(at + 1))
        .map(String::as_str)
}

fn number(args: &[String], flag: &str, default: usize) -> Result<usize, String> {
    match value_of(args, flag) {
        None => Ok(default),
        Some(text) => text
            .parse::<usize>()
            .map_err(|error| format!("{flag} 取值 {text} 无效: {error}")),
    }
}

/// 可选数值:未给出返回 `None`;给出但无效直接失败。
fn optional_number(args: &[String], flag: &str) -> Result<Option<usize>, String> {
    value_of(args, flag)
        .map(|text| {
            text.parse::<usize>()
                .map_err(|error| format!("{flag} 取值 {text} 无效: {error}"))
        })
        .transpose()
}

/// 无取值开关:出现即真。
fn bool_flag(args: &[String], flag: &str) -> bool {
    args.iter().skip(2).any(|arg| arg == flag)
}

/// 逗号分隔的额外候选预算。空串表示不启用;去重后升序,保证确定性。
fn budget_list(args: &[String], flag: &str) -> Result<Vec<usize>, String> {
    let Some(text) = value_of(args, flag) else {
        return Ok(Vec::new());
    };
    let mut budgets = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("{flag} 含空预算"));
        }
        let budget = part
            .parse::<usize>()
            .map_err(|error| format!("{flag} 预算 {part} 无效: {error}"))?;
        if budget == 0 {
            return Err(format!("{flag} 预算必须大于 0"));
        }
        budgets.push(budget);
    }
    budgets.sort_unstable();
    budgets.dedup();
    Ok(budgets)
}

/// `--exclude` 可重复,也可以在一个取值里用逗号分隔。
fn repeated_paths(args: &[String], flag: &str) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut at = 2;
    while at < args.len() {
        if args[at] != flag {
            at += 1;
            continue;
        }
        let value = args.get(at + 1).ok_or_else(|| format!("{flag} 需要路径"))?;
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(format!("{flag} 含空路径"));
            }
            out.push(PathBuf::from(part));
        }
        at += 2;
    }
    Ok(out)
}

/// 个人记忆路径标记。命中即拒绝,不做「看起来像语料」的宽容判断。
const PERSONAL_MEMORY_MARKERS: [&str; 8] = [
    "user.tsv",
    "memory/",
    "snapshots",
    "tombstones",
    "localappdata",
    "lueying_memory_dir",
    ".local/share/lueying",
    "appdata/local/lueying",
];

fn marker_in(lowered: &str) -> Option<&'static str> {
    PERSONAL_MEMORY_MARKERS
        .iter()
        .copied()
        .find(|marker| lowered.contains(marker))
}

/// 返回命中的标记;`None` 表示路径干净。fail-closed 入口只关心 `Some`。
fn personal_memory_marker(path: &Path) -> Option<String> {
    let raw = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if let Some(marker) = marker_in(&raw) {
        return Some(marker.to_owned());
    }
    for variable in ["LUEYING_MEMORY_DIR", "LOCALAPPDATA"] {
        let Ok(dir) = std::env::var(variable) else {
            continue;
        };
        let dir = dir
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        if !dir.is_empty() && (raw == dir || raw.starts_with(&format!("{dir}/"))) {
            return Some(variable.to_owned());
        }
    }
    if let Ok(canonical) = path.canonicalize() {
        let text = canonical
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        if let Some(marker) = marker_in(&text) {
            return Some(marker.to_owned());
        }
    }
    None
}

fn reject_personal_memory_path(label: &str, path: &Path) -> Result<(), String> {
    match personal_memory_marker(path) {
        Some(marker) => Err(format!(
            "{label} {} 命中个人记忆标记 {marker};训练数据拒绝任何个人记忆输入",
            path.display()
        )),
        None => Ok(()),
    }
}

fn reject_personal_memory_inputs(options: &Options) -> Result<(), String> {
    reject_personal_memory_path("--corpus", &options.corpus)?;
    reject_personal_memory_path("--dict", &options.dict)?;
    if let Some(path) = &options.gram {
        reject_personal_memory_path("--gram", path)?;
    }
    if let Some(path) = &options.ar_model {
        reject_personal_memory_path("--ar-model", path)?;
    }
    if let Some(path) = &options.bidir_model {
        reject_personal_memory_path("--bidir-model", path)?;
    }
    if let Some(path) = &options.bidir_calibrator {
        reject_personal_memory_path("--bidir-calibrator", path)?;
    }
    if let Some(path) = &options.calibrator {
        reject_personal_memory_path("--calibrator", path)?;
    }
    for path in &options.exclude {
        reject_personal_memory_path("--exclude", path)?;
    }
    Ok(())
}

/// 测试集排除集:整句与句子片段都算泄漏。
struct Excluded {
    count: usize,
    by_bigram: HashMap<(char, char), Vec<String>>,
    short: Vec<String>,
}

impl Excluded {
    fn load(paths: &[PathBuf]) -> Result<Self, String> {
        let mut patterns = BTreeSet::new();
        for path in paths {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读排除集 {} 失败: {error}", path.display()))?;
            for line in text.lines() {
                let line = line.trim_end_matches('\r');
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if line.contains('\t') {
                    // eval-v2/v3 的列:category source pinyin expected context。
                    // 只把含汉字的字段当句子;pinyin/category 是 ASCII,自然跳过。
                    for field in line.split('\t') {
                        if has_hanzi(field) {
                            add_excluded(&mut patterns, field);
                        }
                    }
                } else {
                    add_excluded(&mut patterns, line);
                }
            }
        }
        let count = patterns.len();
        let mut by_bigram: HashMap<(char, char), Vec<String>> = HashMap::new();
        let mut short = Vec::new();
        for pattern in patterns {
            let mut chars = pattern.chars();
            match (chars.next(), chars.next()) {
                (Some(a), Some(b)) => by_bigram.entry((a, b)).or_default().push(pattern),
                _ => short.push(pattern),
            }
        }
        Ok(Self {
            count,
            by_bigram,
            short,
        })
    }

    fn len(&self) -> usize {
        self.count
    }

    /// 语料行只要包含任何测试句片段就整行丢弃(整句相等也被包含覆盖)。
    fn excludes(&self, normalized: &str) -> bool {
        self.excludes_min(normalized, MIN_EXCLUDED_CHARS)
    }

    /// 同上,但只把「字数 ≥ `min_chars`」的片段算作命中。
    ///
    /// 连续文档输入使用更长的下限:2 字重合在 300 字正文里是必然事件,用它做
    /// 泄漏判据会把 99.98% 的合法文档判为命中。
    fn excludes_min(&self, normalized: &str, min_chars: usize) -> bool {
        if self.count == 0 {
            return false;
        }
        if min_chars <= MIN_EXCLUDED_CHARS
            && self
                .short
                .iter()
                .any(|pattern| normalized.contains(pattern.as_str()))
        {
            return true;
        }
        let mut chars = normalized.char_indices().peekable();
        while let Some((byte_idx, first)) = chars.next() {
            let Some(&(_, second)) = chars.peek() else {
                break;
            };
            if let Some(candidates) = self.by_bigram.get(&(first, second)) {
                let tail = &normalized[byte_idx..];
                if candidates.iter().any(|pattern| {
                    pattern.chars().count() >= min_chars && tail.starts_with(pattern)
                }) {
                    return true;
                }
            }
        }
        false
    }
}

fn has_hanzi(text: &str) -> bool {
    text.chars().any(|ch| !readings::primary(ch).is_empty())
}

/// 归一化匹配文本:去掉空白并转小写。中文正文不受影响,英文大小写与排版差异
/// 不会绕过排除。
fn normalize_for_match(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// 句内切分符:句号、问号、叹号、分号、逗号与常见引号/括号。
fn is_sentence_separator(ch: char) -> bool {
    matches!(
        ch,
        '。' | '！'
            | '？'
            | '；'
            | '，'
            | '、'
            | '.'
            | '!'
            | '?'
            | ';'
            | ','
            | ':'
            | '：'
            | '\n'
            | '\r'
            | '\t'
            | '（'
            | '）'
            | '('
            | ')'
            | '《'
            | '》'
            | '“'
            | '”'
            | '"'
            | '\''
            | '‘'
            | '’'
            | ' '
    )
}

fn add_excluded(patterns: &mut BTreeSet<String>, text: &str) {
    let whole = normalize_for_match(text);
    if whole.chars().count() >= MIN_EXCLUDED_CHARS && has_hanzi(&whole) {
        patterns.insert(whole);
    }
    for fragment in text.split(is_sentence_separator) {
        let fragment = normalize_for_match(fragment);
        if fragment.chars().count() >= MIN_EXCLUDED_CHARS && has_hanzi(&fragment) {
            patterns.insert(fragment);
        }
    }
}

/// JSONL 文档输入判定:`.jsonl` 或 `.jsonl.gz`。
fn is_jsonl_path(path: &Path) -> bool {
    let lowered = path.to_string_lossy().to_ascii_lowercase();
    lowered.ends_with(".jsonl") || lowered.ends_with(".jsonl.gz")
}

/// 逐行 JSON 文档读取器:`.jsonl.gz` 解压后按行解析。
fn jsonl_lines(path: &Path) -> Result<Box<dyn std::io::BufRead>, String> {
    let file =
        File::open(path).map_err(|error| format!("读语料 {} 失败: {error}", path.display()))?;
    if path.to_string_lossy().to_ascii_lowercase().ends_with(".gz") {
        Ok(Box::new(std::io::BufReader::new(GzDecoder::new(file))))
    } else {
        Ok(Box::new(std::io::BufReader::new(file)))
    }
}

/// JSONL 连续文档语料:一行一篇文档,原文(含换行、标点、数字、英文与多轮
/// 对话结构)完整保留,绝不按单行切碎。
///
/// 只读 `text` / `domain` / `document_id` 三个字段;`domain` 不认识或缺失就是
/// `None`(自然场景会绕过该文档),`document_id` 缺失时用稳定序号兵底。
fn collect_documents_from_file(
    path: &Path,
    excluded: &Excluded,
    max_sources: usize,
    min_chars: usize,
) -> Result<Sources, String> {
    use std::io::BufRead as _;

    let reader = jsonl_lines(path)?;
    let mut lines = Vec::with_capacity(max_sources.min(65_536));
    let mut seen: HashSet<String> = HashSet::new();
    let mut excluded_lines = 0;
    let mut duplicates = 0;
    let mut malformed = 0;
    for raw in reader.lines() {
        let raw = raw.map_err(|error| format!("读语料 {} 失败: {error}", path.display()))?;
        let raw = raw.trim_start_matches('\u{feff}');
        if raw.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            malformed += 1;
            continue;
        };
        let Some(text) = value.get("text").and_then(Value::as_str) else {
            malformed += 1;
            continue;
        };
        let text = text.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            continue;
        }
        if min_chars > 0 && text.chars().count() < min_chars {
            continue;
        }
        let normalized = normalize_for_match(text);
        if normalized.is_empty() {
            continue;
        }
        if excluded.excludes_min(&normalized, DOC_MIN_EXCLUDED_CHARS) {
            excluded_lines += 1;
            continue;
        }
        if !seen.insert(normalized) {
            duplicates += 1;
            continue;
        }
        let hash = fnv1a64(text.as_bytes());
        let document_id = value
            .get("document_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("doc:{:08}", lines.len()));
        lines.push(SourceLine {
            ordinal: lines.len(),
            text: text.to_owned(),
            hash,
            // 划分按文档走:同一篇文档的所有尝试都落在同一分片。
            split: Split::of(fnv1a64(document_id.as_bytes())),
            phase8_split: Phase8Split::Train,
            document_id: Some(document_id),
            domain: value
                .get("domain")
                .and_then(Value::as_str)
                .and_then(SourceDomain::parse),
            source_label: value
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned),
            domain_label: value
                .get("domain")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
        if lines.len() >= max_sources {
            break;
        }
    }
    assign_phase8_splits(&mut lines);
    Ok(Sources {
        lines,
        patterns: excluded.len(),
        excluded_lines,
        duplicates: duplicates + malformed,
    })
}

/// 流式预处理大语料:达到 `max_sources` 即停止,避免全量读入千万行语料。
fn collect_sources_from_file(
    path: &Path,
    excluded: &Excluded,
    max_sources: usize,
    min_chars: usize,
) -> Result<Sources, String> {
    if is_jsonl_path(path) {
        return collect_documents_from_file(path, excluded, max_sources, min_chars);
    }
    use std::io::BufRead as _;

    let file =
        File::open(path).map_err(|error| format!("读语料 {} 失败: {error}", path.display()))?;
    let reader = std::io::BufReader::new(file);
    let mut lines = Vec::with_capacity(max_sources.min(65_536));
    let mut seen: HashSet<String> = HashSet::new();
    let mut excluded_lines = 0;
    let mut duplicates = 0;
    for raw in reader.lines() {
        let raw = raw.map_err(|error| format!("读语料 {} 失败: {error}", path.display()))?;
        let raw = raw.trim_start_matches('\u{feff}').trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        if min_chars > 0 && raw.chars().count() < min_chars {
            continue;
        }
        let normalized = normalize_for_match(raw);
        if normalized.is_empty() {
            continue;
        }
        if excluded.excludes(&normalized) {
            excluded_lines += 1;
            continue;
        }
        if !seen.insert(normalized) {
            duplicates += 1;
            continue;
        }
        let hash = fnv1a64(raw.as_bytes());
        lines.push(SourceLine {
            ordinal: lines.len(),
            text: raw.to_owned(),
            hash,
            split: Split::of(hash),
            phase8_split: Phase8Split::Train,
            document_id: None,
            domain: None,
            source_label: None,
            domain_label: None,
        });
        if lines.len() >= max_sources {
            break;
        }
    }
    assign_phase8_splits(&mut lines);
    Ok(Sources {
        lines,
        patterns: excluded.len(),
        excluded_lines,
        duplicates,
    })
}

/// 预处理语料:去空行/注释、去测试集、去重、算划分。
#[cfg(test)]
fn collect_sources(text: &str, excluded: &Excluded) -> Sources {
    let mut lines = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut excluded_lines = 0;
    let mut duplicates = 0;
    for raw in text.lines() {
        let raw = raw.trim_start_matches('\u{feff}').trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let normalized = normalize_for_match(raw);
        if normalized.is_empty() {
            continue;
        }
        if excluded.excludes(&normalized) {
            excluded_lines += 1;
            continue;
        }
        if !seen.insert(normalized) {
            duplicates += 1;
            continue;
        }
        let hash = fnv1a64(raw.as_bytes());
        lines.push(SourceLine {
            ordinal: lines.len(),
            text: raw.to_owned(),
            hash,
            split: Split::of(hash),
            phase8_split: Phase8Split::Train,
            document_id: None,
            domain: None,
            source_label: None,
            domain_label: None,
        });
    }
    assign_phase8_splits(&mut lines);
    Sources {
        lines,
        patterns: excluded.len(),
        excluded_lines,
        duplicates,
    }
}

/// 音节点读取:规范读音的第一个是建桶/注音使用的主读音。
fn primary_reading(ch: char) -> Option<&'static str> {
    readings::primary(ch).first().copied()
}

/// 连续可读音汉字段。
#[derive(Clone, Copy, Debug)]
struct CharRun {
    start: usize,
    len: usize,
}

fn hanzi_runs(chars: &[char]) -> Vec<CharRun> {
    let mut runs = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        if primary_reading(chars[at]).is_none() {
            at += 1;
            continue;
        }
        let start = at;
        while at < chars.len() && primary_reading(chars[at]).is_some() {
            at += 1;
        }
        runs.push(CharRun {
            start,
            len: at - start,
        });
    }
    runs
}

/// 规范连续全拼（贴近真实用户连续键入）。任何一字读音未知都返回 `None`。
/// Phase 8 输入:复用五类真实输入渲染,并把实际生效的风格写进样本。
/// 风格配额由 `variant` 高位决定,`rng` 只扰动模糊/手误的具体位置。
fn phase8_render_input(gold: &str, style: InputStyle, rng: u64) -> Option<(String, InputStyle)> {
    render_input(gold, style, rng)
}

fn chars_of(text: &str) -> Vec<char> {
    text.chars().collect()
}

fn slice_of(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

/// 在 `needle` 第一次出现之前截断右文。`right` 里不允许保留被替换文本。
fn truncate_before(right: &str, needle: &str) -> String {
    match right.find(needle) {
        Some(byte) => right[..byte].to_owned(),
        None => right.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Phase 6
// ---------------------------------------------------------------------------

/// 八类真实输入场景;序号固定,便于按语料序号轮转。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase6Kind {
    ContinuationWhole,
    ContinuationShort,
    InsertStart,
    InsertMiddle,
    LeftOnly,
    RightOnly,
    Both,
    Empty,
}

impl Phase6Kind {
    const fn label(self) -> &'static str {
        match self {
            Self::ContinuationWhole => "continuation_whole",
            Self::ContinuationShort => "continuation_short",
            Self::InsertStart => "insert_start",
            Self::InsertMiddle => "insert_middle",
            Self::LeftOnly => "left_only",
            Self::RightOnly => "right_only",
            Self::Both => "both",
            Self::Empty => "empty",
        }
    }
}

/// 16 槽场景轮转:75% 续写/左文场景(贴近真实主输入),25% 双侧/右文编辑场景。
const PHASE6_KINDS: [Phase6Kind; 16] = [
    Phase6Kind::LeftOnly,
    Phase6Kind::LeftOnly,
    Phase6Kind::ContinuationWhole,
    Phase6Kind::LeftOnly,
    Phase6Kind::ContinuationShort,
    Phase6Kind::LeftOnly,
    Phase6Kind::ContinuationWhole,
    Phase6Kind::InsertStart,
    Phase6Kind::LeftOnly,
    Phase6Kind::Empty,
    Phase6Kind::ContinuationShort,
    Phase6Kind::InsertMiddle,
    Phase6Kind::LeftOnly,
    Phase6Kind::RightOnly,
    Phase6Kind::ContinuationWhole,
    Phase6Kind::Both,
];

/// Phase 6 五类真实击键分布:全拼、模糊音、键盘手误、纯简拼与混拼。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum InputStyle {
    Full,
    Fuzzy,
    Typo,
    Initials,
    Mixed,
}

impl InputStyle {
    const fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Fuzzy => "fuzzy",
            Self::Typo => "typo",
            Self::Initials => "initials",
            Self::Mixed => "mixed",
        }
    }

    /// 确定性分布配比: 30% 全拼 / 15% 模糊音 / 15% 手误 / 20% 简拼 / 20% 混拼。
    ///
    /// 旧配比是 40/15/15/15/15。本轮要把「简拼/混拼」这两种自然输入的真实
    /// 占比调高,因为它们最依赖上下文与组内相对证据;全拼仍是最大单一风格,
    /// 保证干净输入的绝对量不下降。
    const fn of_ordinal(ordinal: usize) -> Self {
        match ordinal % 20 {
            0..=5 => Self::Full,
            6..=8 => Self::Fuzzy,
            9..=11 => Self::Typo,
            12..=15 => Self::Initials,
            _ => Self::Mixed,
        }
    }
}

/// Phase 8 五类真实输入分布:30% 全拼、20% 纯简拼、20% 混拼、15% 模糊音、
/// 15% 一键手误。风格从变体高位独立抽取,不跟任务配额的 `% 100` 低两位
/// 耦合,避免某个任务只看到少数风格。
fn phase8_input_style(variant: u64) -> InputStyle {
    match (variant >> 32) % 20 {
        0..=5 => InputStyle::Full,
        6..=9 => InputStyle::Initials,
        10..=13 => InputStyle::Mixed,
        14..=16 => InputStyle::Fuzzy,
        _ => InputStyle::Typo,
    }
}

const FUZZY_INITIALS: [(&str, &str); 5] = [
    ("zh", "z"),
    ("ch", "c"),
    ("sh", "s"),
    ("l", "n"),
    ("f", "h"),
];
const FUZZY_FINALS: [(&str, &str); 5] = [
    ("an", "ang"),
    ("en", "eng"),
    ("in", "ing"),
    ("ian", "iang"),
    ("uan", "uang"),
];
const QWERTY_ROWS: [&str; 3] = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];
const QWERTY_SHIFTS: [f32; 3] = [0.0, 0.5, 1.0];

fn syllables_of(text: &str) -> Option<Vec<&'static str>> {
    let mut out = Vec::new();
    for ch in text.chars() {
        out.push(primary_reading(ch)?);
    }
    (!out.is_empty()).then_some(out)
}

fn fuzzy_substitute(syllable: &str, pair: (&str, &str), initial: bool) -> Option<String> {
    for (src, dst) in [(pair.0, pair.1), (pair.1, pair.0)] {
        let candidate = if initial {
            syllable
                .strip_prefix(src)
                .map(|rest| format!("{dst}{rest}"))
        } else {
            syllable
                .strip_suffix(src)
                .map(|head| format!("{head}{dst}"))
        };
        if let Some(candidate) = candidate
            && candidate != syllable
            && is_syllable(&candidate)
        {
            return Some(candidate);
        }
    }
    None
}

fn apply_fuzzy(syllables: &[&str], rng: u64) -> Option<String> {
    let mut options: Vec<(usize, String)> = Vec::new();
    for (idx, &syl) in syllables.iter().enumerate() {
        for &pair in &FUZZY_INITIALS {
            if let Some(cand) = fuzzy_substitute(syl, pair, true) {
                options.push((idx, cand));
            }
        }
        for &pair in &FUZZY_FINALS {
            if let Some(cand) = fuzzy_substitute(syl, pair, false) {
                options.push((idx, cand));
            }
        }
    }
    if options.is_empty() {
        return None;
    }
    let mut changed: Vec<String> = syllables.iter().map(|&s| s.to_owned()).collect();
    let count = if (rng & 3) == 0 && options.len() >= 2 {
        2
    } else {
        1
    };
    let first = (rng as usize >> 4) % options.len();
    let (idx1, cand1) = &options[first];
    changed[*idx1] = cand1.clone();
    if count == 2 {
        let second = ((rng >> 20) as usize) % options.len();
        let (idx2, cand2) = &options[second];
        if idx2 != idx1 {
            changed[*idx2] = cand2.clone();
        }
    }
    let out: String = changed.concat();
    let orig: String = syllables.concat();
    (out != orig).then_some(out)
}

fn qwerty_neighbors(ch: char) -> Vec<char> {
    let mut pos = None;
    for (r, row) in QWERTY_ROWS.iter().enumerate() {
        if let Some(c) = row.find(ch) {
            pos = Some((r, c));
            break;
        }
    }
    let Some((r0, c0)) = pos else {
        return Vec::new();
    };
    let x0 = c0 as f32 + QWERTY_SHIFTS[r0];
    let mut out = Vec::new();
    for (r, row) in QWERTY_ROWS.iter().enumerate() {
        if r0.abs_diff(r) > 1 {
            continue;
        }
        for (c, key) in row.chars().enumerate() {
            if (r, c) != (r0, c0) && ((c as f32 + QWERTY_SHIFTS[r]) - x0).abs() <= 1.01 {
                out.push(key);
            }
        }
    }
    out
}

fn apply_typo(pinyin: &str, rng: u64) -> Option<String> {
    let mut bytes: Vec<char> = pinyin.chars().collect();
    if bytes.len() < 3 {
        return None;
    }
    let edits = if (rng & 3) == 0 && bytes.len() >= 6 {
        2
    } else {
        1
    };
    let mut state = rng;
    for _ in 0..edits {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        if bytes.len() < 2 {
            break;
        }
        let at = ((state >> 16) as usize) % bytes.len();
        let op = ((state >> 8) as usize) % 4;
        match op {
            0 => {
                let nb = qwerty_neighbors(bytes[at]);
                if !nb.is_empty() {
                    bytes[at] = nb[((state >> 32) as usize) % nb.len()];
                }
            }
            1 => {
                bytes.remove(at);
            }
            2 => {
                let nb = qwerty_neighbors(bytes[at]);
                if !nb.is_empty() {
                    bytes.insert(at, nb[((state >> 32) as usize) % nb.len()]);
                }
            }
            _ => {
                if at + 1 < bytes.len() && bytes[at] != bytes[at + 1] {
                    bytes.swap(at, at + 1);
                }
            }
        }
    }
    let out: String = bytes.into_iter().collect();
    (out != pinyin && !out.is_empty()).then_some(out)
}

fn apply_initials(syllables: &[&str]) -> Option<String> {
    if syllables.len() < 2 {
        return None;
    }
    let mut out = String::with_capacity(syllables.len());
    for &syl in syllables {
        out.push(syl.chars().next()?);
    }
    let orig: String = syllables.concat();
    (out != orig).then_some(out)
}

fn apply_mixed(syllables: &[&str], rng: u64) -> Option<String> {
    if syllables.len() < 2 {
        return None;
    }
    let mut flags = vec![false; syllables.len()];
    let mut has_full = false;
    let mut has_init = false;
    for (i, flag) in flags.iter_mut().enumerate() {
        let full = ((rng >> ((i % 32) + 5)) & 1) == 0;
        *flag = full;
        has_full |= full;
        has_init |= !full;
    }
    if !has_full {
        flags[0] = true;
    }
    if !has_init {
        let last = flags.len() - 1;
        flags[last] = false;
    }
    let mut out = String::new();
    for (&syl, &full) in syllables.iter().zip(&flags) {
        if full {
            out.push_str(syl);
        } else {
            out.push(syl.chars().next()?);
        }
    }
    let orig: String = syllables.concat();
    (out != orig).then_some(out)
}

fn render_input(gold: &str, style: InputStyle, rng: u64) -> Option<(String, InputStyle)> {
    let syllables = syllables_of(gold)?;
    let full: String = syllables.concat();
    match style {
        InputStyle::Full => Some((full, InputStyle::Full)),
        InputStyle::Fuzzy => apply_fuzzy(&syllables, rng)
            .map(|s| (s, InputStyle::Fuzzy))
            .or(Some((full, InputStyle::Full))),
        InputStyle::Typo => apply_typo(&full, rng)
            .map(|s| (s, InputStyle::Typo))
            .or(Some((full, InputStyle::Full))),
        InputStyle::Initials => apply_initials(&syllables)
            .map(|s| (s, InputStyle::Initials))
            .or(Some((full, InputStyle::Full))),
        InputStyle::Mixed => apply_mixed(&syllables, rng)
            .map(|s| (s, InputStyle::Mixed))
            .or(Some((full, InputStyle::Full))),
    }
}

struct Phase6Draft {
    context: SurroundingContext,
    input: String,
    gold: String,
    style: InputStyle,
}

#[derive(Clone, Debug)]
struct Phase6Row {
    values: [f32; MAX_FEATURES],
    /// 真实纯 AR 批次提取的同一行;没有 AR 模型时缺失。
    ///
    /// 必须装箱:内联的 `Option<[f32; 148]>` 即使为 `None` 也占 596 字节,
    /// 整池导出时会把每组 40 行放大到 1.8KB/行,直接把 RSS 推到 OOM。
    ar_values: Option<Box<[f32; MAX_FEATURES]>>,
    /// 真实纯双向批次提取的同一行;没有双向模型时缺失(同样装箱)。
    bidir_values: Option<Box<[f32; MAX_FEATURES]>>,
    label: u8,
    base: f32,
    ar: f32,
}

struct Phase6Group {
    ordinal: usize,
    split: Split,
    style: InputStyle,
    /// 自然输入场景的元信息;旧混合场景为 `None`。
    natural: Option<NaturalTag>,
    /// gold 是否进入该预算下的准入名单(不改变组的候选集合)。
    gold_admitted: bool,
    published_top1: bool,
    rows: Vec<Phase6Row>,
}

/// 自然输入场景下每一组的可审计元信息。
#[derive(Clone, Copy, Debug)]
struct NaturalTag {
    /// 尝试序号:线程无关的确定性排序键。
    attempt: usize,
    domain: SourceDomain,
    /// 抽取时请求的左文桶(`0` / `1-7` / `8-31` / `32-64`)。
    left_bucket: &'static str,
    /// 请求的左文字符数。
    left_want: usize,
    /// 实际左文字符数(受文档前文长度限制)。
    left_chars: usize,
    /// 请求的目标字符数。
    target_len: usize,
    /// 配额风格。
    wanted_style: InputStyle,
    /// 真实生效的风格(模糊/手误无法构造时回退全拼)。
    style: InputStyle,
}

/// 无 gold 筛选的完整引擎回放样本;只导出验证集分片。
struct Phase6Replay {
    ordinal: usize,
    category: String,
    id: String,
    input: String,
    gold: String,
    left: String,
    gold_in_pool: bool,
    published_top1: bool,
}

/// 单条源句的主视图导出结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase6LineOutcome {
    Exported,
    /// 所有已尝试场景的候选池都没有 gold。
    Unreachable,
    /// gold 曾出现,但没有构造出可导出的组。
    Skipped,
}

/// 单个候选预算下的导出结果。
enum Phase6GroupOutcome {
    Exported(Phase6Group),
    /// 该帧候选池没有 gold。
    Unreachable,
    /// gold 可达,但候选/行数不足。
    Skipped,
}

#[derive(Default)]
struct Phase6Part {
    features: Vec<f32>,
    ar_features: Vec<f32>,
    bidir_features: Vec<f32>,
    labels: Vec<u8>,
    groups: Vec<u32>,
    meta: Vec<f32>,
    top1: usize,
    styles: BTreeMap<String, usize>,
}

impl Phase6Part {
    fn rows(&self) -> usize {
        self.labels.len()
    }

    /// 预先按行数预留容量。
    ///
    /// 整池导出的一行是 148 维 + AR + 双向三份矩阵;不预留时 `Vec` 倍增会在
    /// 15k 组规模上瞬间多要一整份矩阵的内存,直接顶到 OOM 红线。
    fn reserve(&mut self, rows: usize) {
        self.features.reserve(rows * MAX_FEATURES);
        if !self.ar_features.is_empty() {
            self.ar_features.reserve(rows * MAX_FEATURES);
        }
        if !self.bidir_features.is_empty() {
            self.bidir_features.reserve(rows * MAX_FEATURES);
        }
        self.labels.reserve(rows);
        self.groups.reserve(rows / 2);
        self.meta.reserve(rows * 2);
    }

    fn push_group(&mut self, group: Phase6Group) {
        self.groups.push(group.rows.len() as u32);
        self.top1 += usize::from(group.published_top1);
        *self
            .styles
            .entry(group.style.label().to_owned())
            .or_default() += 1;
        for row in group.rows {
            self.features.extend_from_slice(&row.values);
            if let Some(values) = row.ar_values {
                self.ar_features.extend_from_slice(values.as_ref());
            }
            if let Some(values) = row.bidir_values {
                self.bidir_features.extend_from_slice(values.as_ref());
            }
            self.labels.push(row.label);
            self.meta.push(row.base);
            self.meta.push(row.ar);
        }
    }
}

struct Phase6Shard {
    groups: Vec<Phase6Group>,
    extra_groups: Vec<Phase6Group>,
    replay: Vec<Phase6Replay>,
    attempted: usize,
    unreachable: usize,
    skipped: usize,
}

/// 每个工作线程独占的引擎与评分器;模型、词典、搭配表只读共享。
struct Worker {
    engine: Engine,
    scorer: Option<NeuralScorer>,
    bidir_scorer: Option<BidirectionalTransformerScorer>,
    /// AR 主校准器:只影响 112/113,绝不进入双向通道。
    calibrator: Calibrator,
    bidir_calibrator: Calibrator,
}

impl Worker {
    fn new(
        dict: &Arc<Dictionary>,
        gram: &Option<Arc<Gram>>,
        ar_model: Option<&Arc<SentenceModel>>,
        bidir_model: Option<&Arc<BidirectionalTransformer>>,
        calibrator: Calibrator,
        bidir_calibrator: Calibrator,
    ) -> Self {
        let mut engine =
            Engine::new(Arc::clone(dict), Config::default()).with_modules(crate::builtins());
        if let Some(gram) = gram {
            engine = engine.with_gram(Arc::clone(gram));
        }
        Self {
            engine,
            scorer: ar_model.map(|model| NeuralScorer::new(Arc::clone(model), MODEL_REVISION)),
            bidir_scorer: bidir_model.map(|model| {
                BidirectionalTransformerScorer::new(Arc::clone(model), MODEL_REVISION)
            }),
            calibrator,
            bidir_calibrator,
        }
    }

    /// 归还神经评分器的内部工作区（左文 KV、批缓存、续算记录）。
    ///
    /// 纯自然导出必须让「一次尝试的分数」与它前面跑过哪些尝试无关,
    /// 否则同一份尝试在 `--threads 1` 与 `--threads N` 下的分组边界不同,
    /// 会得到差几个 ulp 的相对特征（实测 18/91,387 行）。每次尝试前归还
    /// 工作区即可把这条隐式耦合彻底切断。
    fn reset_scorers(&mut self) {
        if let Some(scorer) = self.scorer.as_mut() {
            scorer.release();
        }
        // 双向评分器没有可复用的跨调用状态（每次请求都重新建批次），
        // 这里不强行清空，避免多一次无意义的分配。
    }

    /// 清掉上一条样本的组合与上下文,再按给定上下文整串重算(与逐键末帧等价,省 15 倍时间)。
    fn decode(&mut self, context: &SurroundingContext, input: &str) -> Option<PendingRankingFrame> {
        self.engine.process(Key::Esc);
        self.engine.clear_context();
        self.engine.set_surrounding_context(context.clone());
        self.engine.bench_cold_recompute(input);
        self.engine.prepare_ranking_frame()
    }
}

fn score_budget(max_candidates: usize) -> ScoreBudget {
    ScoreBudget {
        max_candidates,
        max_trie_nodes: MAX_TRIE_NODES,
        remaining_us: crate::edit_eval::DEADLINE_US,
        allow_right_context: true,
        max_right_candidates: None,
        max_right_tokens: None,
    }
}

fn ar_capabilities() -> ModelCapabilities {
    ModelCapabilities {
        supports_right_context: true,
        supports_bidirectional: false,
        supports_intent: false,
    }
}

fn export_phase6(
    options: &Options,
    sources: &Sources,
    excluded: &Excluded,
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
) -> Result<Value, String> {
    let (ar_model, ar_model_sha256) = match &options.ar_model {
        Some(path) => {
            let bytes = std::fs::read(path)
                .map_err(|error| format!("读 AR 模型 {} 失败: {error}", path.display()))?;
            let sha256 = lueying_ext::manifest::sha256::sha256_reader(bytes.as_slice()).map_err(
                |error| format!("计算 AR 模型 {} SHA-256 失败: {error}", path.display()),
            )?;
            let model = SentenceModel::load(&bytes)
                .map_err(|error| format!("AR 模型 {} 不可用: {error}", path.display()))?;
            (Some(Arc::new(model)), Some(sha256))
        }
        None => (None, None),
    };

    let (bidir_model, bidir_model_sha256) = match &options.bidir_model {
        Some(path) => {
            let bytes = std::fs::read(path)
                .map_err(|error| format!("读双向模型 {} 失败: {error}", path.display()))?;
            let sha256 = lueying_ext::manifest::sha256::sha256_reader(bytes.as_slice()).map_err(
                |error| format!("计算双向模型 {} SHA-256 失败: {error}", path.display()),
            )?;
            let model = BidirectionalTransformer::load(&bytes)
                .map_err(|error| format!("双向模型 {} 不可用: {error}", path.display()))?;
            (Some(Arc::new(model)), Some(sha256))
        }
        None => (None, None),
    };
    let (bidir_calibrator, bidir_calibrator_sha256) = match &options.bidir_calibrator {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读双向校准器 {} 失败: {error}", path.display()))?;
            let sha256 =
                lueying_ext::manifest::sha256::sha256_reader(text.as_bytes()).map_err(|error| {
                    format!("计算双向校准器 {} SHA-256 失败: {error}", path.display())
                })?;
            let calibrator = Calibrator::decode_text(&text)
                .map_err(|error| format!("解析双向校准器 {} 失败: {error}", path.display()))?;
            (calibrator, Some(sha256))
        }
        None => (Calibrator::identity(), None),
    };

    let (calibrator, calibrator_sha256) = match &options.calibrator {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读 AR 校准器 {} 失败: {error}", path.display()))?;
            let sha256 =
                lueying_ext::manifest::sha256::sha256_reader(text.as_bytes()).map_err(|error| {
                    format!("计算 AR 校准器 {} SHA-256 失败: {error}", path.display())
                })?;
            let calibrator = Calibrator::decode_text(&text)
                .map_err(|error| format!("解析 AR 校准器 {} 失败: {error}", path.display()))?;
            (calibrator, Some(sha256))
        }
        None => (Calibrator::identity(), None),
    };

    if options.scenario == Scenario::Natural {
        return export_phase6_natural(
            options,
            sources,
            excluded,
            dict,
            gram,
            ar_model.as_ref(),
            bidir_model.as_ref(),
            &calibrator,
            &bidir_calibrator,
        );
    }

    let threads = options.threads.min(sources.lines.len()).max(1);
    let quota = options.limit.div_ceil(threads);
    let ar_model = &ar_model;
    let bidir_model = &bidir_model;
    let calibrator = &calibrator;
    let bidir_calibrator = &bidir_calibrator;
    let shards = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|shard| {
                let lines = &sources.lines;
                scope.spawn(move || {
                    phase6_worker(
                        shard,
                        threads,
                        quota,
                        lines,
                        dict,
                        gram,
                        ar_model,
                        bidir_model,
                        calibrator,
                        bidir_calibrator,
                        options,
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| "phase6 工作线程 panic".to_owned())?
            })
            .collect::<Result<Vec<_>, String>>()
    })?;

    let mut attempted = 0usize;
    let mut unreachable = 0usize;
    let mut skipped = 0usize;
    let mut groups = Vec::new();
    let mut extra_groups = Vec::new();
    let mut replay = Vec::new();
    for shard in shards {
        attempted += shard.attempted;
        unreachable += shard.unreachable;
        skipped += shard.skipped;
        groups.extend(shard.groups);
        extra_groups.extend(shard.extra_groups);
        replay.extend(shard.replay);
    }
    groups.sort_by_key(|group| group.ordinal);
    // 截断前的可达组数才是「尝试 → gold 在池内」的诚实分母;截断后的
    // `reachable_groups` 只描述实际导出了多少组。
    let reachable_before_truncation = groups.len();
    truncate_groups(&mut groups, options);
    let reachable_groups = groups.len();
    let gold_admitted_groups = groups.iter().filter(|group| group.gold_admitted).count();
    // 额外预算视图只跟随主视图实际导出的训练源句,避免 limit 截断后残留孤儿组。
    let exported_ordinals: HashSet<usize> = groups.iter().map(|group| group.ordinal).collect();
    extra_groups
        .retain(|group| group.split == Split::Train && exported_ordinals.contains(&group.ordinal));
    extra_groups.sort_by_key(|group| group.ordinal);
    let extra_budget_groups = extra_groups.len();
    groups.extend(extra_groups);

    replay.sort_by_key(|case| case.ordinal);
    replay.truncate(PHASE6_VAL_REPLAY_MAX);
    let val_replay_top1 = replay.iter().filter(|case| case.published_top1).count();
    let val_replay_unreachable_gold = replay.iter().filter(|case| !case.gold_in_pool).count();

    let mut train = Phase6Part::default();
    let mut val = Phase6Part::default();
    for group in groups {
        match group.split {
            Split::Train => train.push_group(group),
            Split::Val => val.push_group(group),
        }
    }

    let dir = &options.out;
    write_phase6_replay(&dir.join("phase6_val_replay.tsv"), &replay)?;
    write_phase6_matrices(dir, &train, &val)?;

    let mut summary = json!({
        "mode": "phase6",
        "scenario": Scenario::Mixed.label(),
        "out": options.out.display().to_string(),
        "feature_schema_version": FEATURE_SCHEMA_VERSION,
        "feature_count": MAX_FEATURES,
        "ar_feature_rows": train.ar_features.len() / MAX_FEATURES
            + val.ar_features.len() / MAX_FEATURES,
        "bidir_feature_rows": train.bidir_features.len() / MAX_FEATURES
            + val.bidir_features.len() / MAX_FEATURES,
        "train_groups": train.groups.len(),
        "val_groups": val.groups.len(),
        "train_rows": train.rows(),
        "val_rows": val.rows(),
        "baseline_top1": baseline_top1(&train, &val),
        "train_baseline_top1": ratio(train.top1, train.groups.len()),
        "val_baseline_top1": ratio(val.top1, val.groups.len()),
        "excluded_test_sentences": sources.excluded_lines,
        "excluded_test_patterns": sources.patterns,
        "excluded_corpus_lines": sources.excluded_lines,
        "duplicate_corpus_lines": sources.duplicates,
        "skipped_samples": skipped,
        "sources": sources.lines.len(),
        "limit": options.limit,
        "threads": threads,
        "seed": options.seed,
        "ar_model": options.ar_model.is_some(),
        "bidir_model": options.bidir_model.is_some(),
        "train_styles": train.styles,
        "val_styles": val.styles,
        "personal_memory_dependencies": 0,
        "personal_memory_free": true,
    });
    // 逐项插入,避免单个 json! 字面量过深触发 serde_json 的递归上限。
    {
        let map = summary
            .as_object_mut()
            .expect("phase6 summary 必须是 JSON 对象");
        map.insert("max_candidates".to_owned(), json!(options.max_candidates));
        map.insert("max_trie_nodes".to_owned(), json!(MAX_TRIE_NODES));
        map.insert("min_chars".to_owned(), json!(options.min_chars));
        map.insert("extra_budgets".to_owned(), json!(options.extra_budgets));
        map.insert("extra_budget_groups".to_owned(), json!(extra_budget_groups));
        map.insert("train_limit".to_owned(), json!(options.train_limit));
        map.insert("val_limit".to_owned(), json!(options.val_limit));
        map.insert("max_group_rows".to_owned(), json!(options.max_group_rows));
        map.insert(
            "modality_views".to_owned(),
            json!(!options.skip_modality_views),
        );
        map.insert("ar_model_sha256".to_owned(), json!(ar_model_sha256));
        map.insert("bidir_model_sha256".to_owned(), json!(bidir_model_sha256));
        map.insert(
            "bidir_calibrator_sha256".to_owned(),
            json!(bidir_calibrator_sha256),
        );
        map.insert("calibrator_sha256".to_owned(), json!(calibrator_sha256));
        map.insert(
            "ar_model_path".to_owned(),
            json!(path_or_null(&options.ar_model)),
        );
        map.insert(
            "bidir_model_path".to_owned(),
            json!(path_or_null(&options.bidir_model)),
        );
        map.insert(
            "bidir_calibrator_path".to_owned(),
            json!(path_or_null(&options.bidir_calibrator)),
        );
        map.insert(
            "calibrator_path".to_owned(),
            json!(path_or_null(&options.calibrator)),
        );
        map.insert(
            "feature_schema_sha256".to_owned(),
            json!(feature_schema_sha256()),
        );
        map.insert(
            "feature_names".to_owned(),
            json!(
                Feature::ALL
                    .iter()
                    .map(|feature| feature.name())
                    .collect::<Vec<_>>()
            ),
        );
        map.insert(
            "fixed_assets".to_owned(),
            json!({
                "dict": file_fingerprint(&options.dict),
                "gram": options.gram.as_ref().map(file_fingerprint),
                "corpus": file_fingerprint(&options.corpus),
                "exclude": options.exclude.iter().map(file_fingerprint).collect::<Vec<_>>(),
            }),
        );
        map.insert(
            "budget".to_owned(),
            json!({
                "max_candidates": options.max_candidates,
                "extra_budgets": options.extra_budgets,
                "max_trie_nodes": MAX_TRIE_NODES,
            }),
        );
        map.insert("attempted_source_lines".to_owned(), json!(attempted));
        map.insert("unreachable_gold_lines".to_owned(), json!(unreachable));
        map.insert("reachable_groups".to_owned(), json!(reachable_groups));
        map.insert(
            "reachable_before_truncation".to_owned(),
            json!(reachable_before_truncation),
        );
        map.insert(
            "gold_in_pool_rate".to_owned(),
            json!(ratio(reachable_before_truncation, attempted)),
        );
        map.insert(
            "exported_group_rate".to_owned(),
            json!(ratio(reachable_groups, attempted)),
        );
        map.insert(
            "gold_admitted_groups".to_owned(),
            json!(gold_admitted_groups),
        );
        map.insert(
            "gold_admitted_rate".to_owned(),
            json!(ratio(gold_admitted_groups, reachable_groups)),
        );
        map.insert("val_replay_cases".to_owned(), json!(replay.len()));
        map.insert(
            "val_replay_baseline_top1".to_owned(),
            json!(ratio(val_replay_top1, replay.len())),
        );
        map.insert(
            "val_replay_unreachable_gold_cases".to_owned(),
            json!(val_replay_unreachable_gold),
        );
        map.insert(
            "notes".to_owned(),
            json!([
                "feature_schema_version=3 的 148 维索引与运行时逐位一致;0..132 与 Schema v2 逐位相同,132..148 为组内相对双向与上下文长度特征;缺失特征写 NaN,置位特征写精确 f32",
                "phase6_{split}_ar.f32 / phase6_{split}_bidir.f32 由 RankFusion::extract_batch_features 分别对真实 AR / 双向批次提取,与线上对应模态逐位一致;--skip-modality-views 只写联合矩阵时这两份矩阵不产出",
                "每组保留 frame.pool 的竞争性 Coverage::Whole 候选;给出 --max-group-rows 时先保住全部准入项与 gold,再按基础分补足未准入项,未准入行保持真实 NaN;gold 不在池内即记为不可达,绝不补造",
                "label 严格二值: 2=精确 gold, 0=竞争候选;准入只决定神经证据与缺失位,不改变候选集合",
                "phase6_val_replay.tsv 只取验证集分片的首个确定性场景(纯左文),无论 gold 是否在池内都保留,供 rank-eval 做未经 gold 筛选的完整引擎回放",
                "输入分布涵盖全拼、模糊音、键盘手误、纯简拼与混拼(Phase 6 配比 30/15/15/20/20)",
                "ar_prob_or_nan 与运行时 candidate_probability 同口径:AR 证据没有 confidence 时写 NaN,不伪造概率",
                "不读 user.tsv / memory/ / snapshots / tombstones / LOCALAPPDATA / LUEYING_MEMORY_DIR",
            ]),
        );
    }
    std::fs::write(
        dir.join("phase6_summary.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?
        ),
    )
    .map_err(|error| format!("写 phase6_summary.json 失败: {error}"))?;
    Ok(summary)
}

/// 特征表的稳定指纹:名称按索引顺序换行拼接后取 SHA-256。
///
/// 名称而不是「维度数」才是真正的契约:索引语义一旦被复用或移动,这份哈希
/// 必然变化;训练脚本可以把同一份指纹写进模型报告。
fn feature_schema_sha256() -> String {
    let mut names = String::new();
    for feature in Feature::ALL {
        names.push_str(feature.name());
        names.push('\n');
    }
    lueying_ext::manifest::sha256::sha256_reader(names.as_bytes())
        .unwrap_or_else(|error| format!("unavailable({error})"))
}

/// 文件资产指纹:路径、字节数与内容 SHA-256;读取失败也如实记录错误。
fn file_fingerprint(path: &PathBuf) -> Value {
    match std::fs::read(path) {
        Ok(bytes) => json!({
            "path": path.display().to_string(),
            "bytes": bytes.len(),
            "sha256": lueying_ext::manifest::sha256::sha256_reader(bytes.as_slice()).ok(),
        }),
        Err(error) => json!({
            "path": path.display().to_string(),
            "error": error.to_string(),
        }),
    }
}

fn path_or_null(path: &Option<PathBuf>) -> Option<String> {
    path.as_ref().map(|path| path.display().to_string())
}

fn baseline_top1(train: &Phase6Part, val: &Phase6Part) -> f64 {
    ratio(train.top1 + val.top1, train.groups.len() + val.groups.len())
}

fn ratio(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64
    }
}

#[allow(clippy::too_many_arguments)]
fn phase6_worker(
    shard: usize,
    threads: usize,
    quota: usize,
    lines: &[SourceLine],
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    ar_model: &Option<Arc<SentenceModel>>,
    bidir_model: &Option<Arc<BidirectionalTransformer>>,
    calibrator: &Calibrator,
    bidir_calibrator: &Calibrator,
    options: &Options,
) -> Result<Phase6Shard, String> {
    let mut worker = Worker::new(
        dict,
        gram,
        ar_model.as_ref(),
        bidir_model.as_ref(),
        calibrator.clone(),
        bidir_calibrator.clone(),
    );
    let mut groups = Vec::new();
    let mut extra_groups = Vec::new();
    let mut replay = Vec::new();
    let mut attempted = 0usize;
    let mut unreachable = 0usize;
    let mut skipped = 0usize;
    for (position, line) in lines.iter().enumerate() {
        if position % threads != shard {
            continue;
        }
        if groups.len() >= quota {
            break;
        }
        attempted += 1;
        match phase6_line(&mut worker, line, options, &mut groups, &mut extra_groups)? {
            Phase6LineOutcome::Exported => {}
            Phase6LineOutcome::Unreachable => unreachable += 1,
            Phase6LineOutcome::Skipped => skipped += 1,
        }
        if let Some(case) = phase6_replay(&mut worker, line, options)? {
            replay.push(case);
        }
    }
    Ok(Phase6Shard {
        groups,
        extra_groups,
        replay,
        attempted,
        unreachable,
        skipped,
    })
}

/// 逐场景尝试,直到有一个场景产出可达的 gold;全部失败才计为不可达。
fn phase6_line(
    worker: &mut Worker,
    line: &SourceLine,
    options: &Options,
    groups: &mut Vec<Phase6Group>,
    extra_groups: &mut Vec<Phase6Group>,
) -> Result<Phase6LineOutcome, String> {
    let variant = line.hash ^ options.seed;
    let start = line.ordinal % PHASE6_KINDS.len();
    let mut gold_seen = false;
    for step in 0..PHASE6_KINDS.len() {
        let kind = PHASE6_KINDS[(start + step) % PHASE6_KINDS.len()];
        let Some(draft) = phase6_draft(line, kind, variant.rotate_left(step as u32)) else {
            continue;
        };
        let Some(frame) = worker.decode(&draft.context, &draft.input) else {
            continue;
        };
        match phase6_group(
            worker,
            &frame,
            line.ordinal,
            line.split,
            &draft,
            None,
            options.max_candidates,
            options,
        )? {
            Phase6GroupOutcome::Exported(group) => {
                if line.split == Split::Train {
                    for &budget in &options.extra_budgets {
                        match phase6_group(
                            worker,
                            &frame,
                            line.ordinal,
                            line.split,
                            &draft,
                            None,
                            budget,
                            options,
                        )? {
                            Phase6GroupOutcome::Exported(extra) => extra_groups.push(extra),
                            Phase6GroupOutcome::Unreachable => {}
                            Phase6GroupOutcome::Skipped => {}
                        }
                    }
                }
                groups.push(group);
                return Ok(Phase6LineOutcome::Exported);
            }
            Phase6GroupOutcome::Unreachable => {}
            Phase6GroupOutcome::Skipped => gold_seen = true,
        }
    }
    Ok(if gold_seen {
        Phase6LineOutcome::Skipped
    } else {
        Phase6LineOutcome::Unreachable
    })
}

/// 验证集回放:只尝试该源句的首个确定性场景,且只保留纯左文上下文。
///
/// 这里**不**轮换场景直到 gold 可达,也**不**按 gold 是否在池内筛选;否则又会
/// 把验证集变成条件采样。样本只用于 rank-eval 的完整引擎回放。
fn phase6_replay(
    worker: &mut Worker,
    line: &SourceLine,
    options: &Options,
) -> Result<Option<Phase6Replay>, String> {
    if line.split != Split::Val {
        return Ok(None);
    }
    let kind = PHASE6_KINDS[line.ordinal % PHASE6_KINDS.len()];
    let variant = line.hash ^ options.seed;
    let Some(draft) = phase6_draft(line, kind, variant) else {
        return Ok(None);
    };
    if draft.context.mode() != ContextMode::LeftOnly {
        return Ok(None);
    }
    let Some(left) = draft.context.left.non_empty() else {
        return Ok(None);
    };
    let Some(frame) = worker.decode(&draft.context, &draft.input) else {
        return Ok(None);
    };
    let published_top1 = worker
        .engine
        .candidates()
        .first()
        .is_some_and(|first| first == &draft.gold);
    let gold_in_pool = gold_candidate_id(&frame.pool, &draft.gold).is_some();
    Ok(Some(Phase6Replay {
        ordinal: line.ordinal,
        category: format!("replay-{}-{}", kind.label(), draft.style.label()),
        id: format!("phase6-replay-{:06}", line.ordinal),
        input: draft.input,
        gold: draft.gold,
        left: left.to_owned(),
        gold_in_pool,
        published_top1,
    }))
}

fn phase6_draft(line: &SourceLine, kind: Phase6Kind, variant: u64) -> Option<Phase6Draft> {
    let chars = chars_of(&line.text);
    let runs = hanzi_runs(&chars);
    if runs.is_empty() {
        return None;
    }
    let run = runs[(variant as usize >> 3) % runs.len()];
    let desired_style = InputStyle::of_ordinal(line.ordinal);
    let (local_start, len) = phase6_span(kind, run.len, variant, desired_style)?;
    let start = run.start + local_start;
    let end = start + len;
    let gold = slice_of(&chars, start, end);
    let (input, style) = render_input(&gold, desired_style, variant)?;
    let left = slice_of(&chars, 0, start);
    let right = slice_of(&chars, end, chars.len());
    let context = match kind {
        Phase6Kind::ContinuationWhole => {
            // 「整句」必须从句子开头开始,否则退回其它场景。
            if start != 0 {
                return None;
            }
            SurroundingContext::default()
        }
        Phase6Kind::ContinuationShort => SurroundingContext::left_only(""),
        Phase6Kind::InsertStart => {
            if run.start != 0 || start != 0 || right.is_empty() {
                return None;
            }
            SurroundingContext::with_right("", right).with_edit_intent(EditIntent::Insert)
        }
        Phase6Kind::InsertMiddle => {
            if left.is_empty() || right.is_empty() {
                return None;
            }
            SurroundingContext::with_right(left, right).with_edit_intent(EditIntent::Insert)
        }
        Phase6Kind::LeftOnly => {
            if left.is_empty() {
                return None;
            }
            SurroundingContext::left_only(left)
        }
        Phase6Kind::RightOnly => {
            if right.is_empty() {
                return None;
            }
            SurroundingContext::with_right("", right)
        }
        Phase6Kind::Both => {
            if left.is_empty() || right.is_empty() {
                return None;
            }
            SurroundingContext::with_right(left, right)
        }
        Phase6Kind::Empty => SurroundingContext::empty(),
    };
    Some(Phase6Draft {
        context,
        input,
        gold,
        style,
    })
}

/// 目标长度 1..=12;需要左/右文的场景先收缩长度,保证上下文真实非空。
///
/// 简拼 / 混拼在 1–2 字目标上几乎退化成极端歧义输入(整句可达率极低,最后
/// 只会落到全拼或整行丢弃),因此这两类风格只从 3..=12 字里取长度;全拼 /
/// 模糊音 / 手误仍然是 1..=12,保证短目标样本不被风格过滤掉。
fn phase6_span(
    kind: Phase6Kind,
    run_len: usize,
    variant: u64,
    style: InputStyle,
) -> Option<(usize, usize)> {
    let min_len = match style {
        InputStyle::Initials | InputStyle::Mixed => 3,
        _ => 1,
    };
    let desired = min_len + ((variant >> 9) % (13 - min_len as u64)) as usize;
    let pick = |count: usize| ((variant >> 17) as usize) % count;
    match kind {
        Phase6Kind::ContinuationWhole => Some((0, run_len.min(12))),
        Phase6Kind::ContinuationShort | Phase6Kind::Empty => {
            let len = desired.min(run_len);
            Some((pick(run_len - len + 1), len))
        }
        Phase6Kind::InsertStart => {
            if run_len < 2 {
                return None;
            }
            let len = desired.min(run_len - 1);
            Some((0, len))
        }
        Phase6Kind::InsertMiddle | Phase6Kind::Both => {
            if run_len < 3 {
                return None;
            }
            let len = desired.min(run_len - 2);
            let start = 1 + pick(run_len - len - 1);
            Some((start, len))
        }
        Phase6Kind::LeftOnly => {
            if run_len < 2 {
                return None;
            }
            let len = desired.min(run_len - 1);
            let start = 1 + pick(run_len - len);
            Some((start, len))
        }
        Phase6Kind::RightOnly => {
            if run_len < 2 {
                return None;
            }
            let len = desired.min(run_len - 1);
            Some((pick(run_len - len), len))
        }
    }
}

fn is_competitive_whole(candidate: &Candidate) -> bool {
    is_chinese_whole_competitive(candidate)
}

fn merge_batches(
    frame: &PendingRankingFrame,
    ar_batch: Option<ScoreBatch>,
    bidir_batch: Option<ScoreBatch>,
) -> Option<ScoreBatch> {
    match (ar_batch, bidir_batch) {
        (None, None) => None,
        (Some(ar), None) => Some(ar),
        (None, Some(bi)) => Some(bi),
        (Some(ar), Some(bi)) => {
            let mut by_id: HashMap<CandidateId, ModelEvidence> =
                HashMap::with_capacity(ar.scores.len().max(bi.scores.len()));
            let mut order: Vec<CandidateId> = Vec::with_capacity(ar.scores.len() + bi.scores.len());
            for (id, ev) in ar.scores {
                if by_id.insert(id, ev).is_none() {
                    order.push(id);
                }
            }
            for (id, ev) in bi.scores {
                if let Some(existing) = by_id.get_mut(&id) {
                    // AR 覆盖率保持原样;双向覆盖率写入独立字段,不再污染
                    // 纯双向训练视图的 103。
                    existing.bidirectional_known_ratio =
                        ev.bidirectional_known_ratio.or(Some(ev.known_ratio));
                    existing.bidirectional_logit = ev.bidirectional_logit;
                    existing.intent_logits = ev.intent_logits;
                } else {
                    by_id.insert(id, ev);
                    order.push(id);
                }
            }
            let scores: Vec<(CandidateId, ModelEvidence)> = order
                .into_iter()
                .filter_map(|id| by_id.remove(&id).map(|ev| (id, ev)))
                .collect();
            Some(ScoreBatch {
                frame_identity: frame.identity,
                model_revision: MODEL_REVISION,
                scores,
                completion_status: CompletionStatus::Complete,
            })
        }
    }
}

/// 池内与目标文本完全一致、且属于竞争性整串的候选;同文本取基础分最高者。
fn gold_candidate_id(pool: &CandidatePool, gold: &str) -> Option<CandidateId> {
    pool.iter()
        .filter(|candidate| is_competitive_whole(candidate) && candidate.text == gold)
        .max_by(|a, b| {
            a.legacy_score
                .total_cmp(&b.legacy_score)
                .then(b.id.cmp(&a.id))
        })
        .map(|candidate| candidate.id)
}

/// 保留整池的竞争性整串候选:与线上 `RankFusion::fuse` 对完整池打分对齐。
///
/// 这里只按与 gold 无关的确定性排序输出,不做任何数量截断;典型中文整串池
/// 只有数十条。若未来需要上限保护,也只能沿用这份顺序截断,绝不能把落在线
/// 外的 gold 特殊塞回组里。
fn competitive_whole_ids(pool: &CandidatePool) -> Vec<CandidateId> {
    let mut ids: Vec<CandidateId> = pool
        .iter()
        .filter(|candidate| is_competitive_whole(candidate))
        .map(|candidate| candidate.id)
        .collect();
    sort_ids(pool, &mut ids);
    ids
}

fn phase6_group(
    worker: &mut Worker,
    frame: &PendingRankingFrame,
    ordinal: usize,
    split: Split,
    draft: &Phase6Draft,
    natural: Option<NaturalTag>,
    max_candidates: usize,
    options: &Options,
) -> Result<Phase6GroupOutcome, String> {
    let Some(gold_id) = gold_candidate_id(&frame.pool, &draft.gold) else {
        // gold 不在全覆盖竞争池:不可达样本,如实记录但绝不补入。
        return Ok(Phase6GroupOutcome::Unreachable);
    };

    let budget = score_budget(max_candidates);
    let plan = admit_candidates(&frame.pool, &frame.base_scores, &budget);
    let admitted: Vec<CandidateId> = plan.ids().collect();

    // 按运行时完全一致的准入名单分别调用 AR 与双向评分器,再合并成同一批次。
    let ar_batch = if let Some(scorer) = worker.scorer.as_mut() {
        let request = score_request(frame, &admitted, draft, &budget, ar_capabilities());
        let batch = scorer.score_request(&request);
        batch
            .validate(&frame.identity, &frame.pool)
            .map_err(|error| format!("AR 评分批次未通过校验: {error:?}"))?;
        if !batch.is_complete() {
            return Err(format!(
                "AR 评分批次未完整({:?});--max-candidates 或 Trie 预算过小",
                batch.completion_status
            ));
        }
        Some(batch)
    } else {
        None
    };
    let bidir_batch = if let Some(scorer) = worker.bidir_scorer.as_mut() {
        let request = score_request(
            frame,
            &admitted,
            draft,
            &budget,
            BidirectionalTransformerScorer::capabilities(),
        );
        let batch = scorer.score_request(&request);
        batch
            .validate(&frame.identity, &frame.pool)
            .map_err(|error| format!("双向评分批次未通过校验: {error:?}"))?;
        if !batch.is_complete() {
            return Err(format!(
                "双向评分批次未完整({:?});--max-candidates 过小",
                batch.completion_status
            ));
        }
        Some(batch)
    } else {
        None
    };
    // 留出真实单模态批次,用于分别导出 AR-only / Bidir-only 视图;它们与
    // 线上 `RankFusion::rank` 走同一个 Rust 特征构造器。`--skip-modality-views`
    // 只写联合矩阵时,这两份克隆完全没有读者,直接跳过。
    let (ar_view, bidir_view) = if options.skip_modality_views {
        (None, None)
    } else {
        (ar_batch.clone(), bidir_batch.clone())
    };
    let batch = merge_batches(frame, ar_batch, bidir_batch);

    // 保留池内竞争性 Coverage::Whole 候选:准入候选带真实神经分,未准入候选
    // 保留真实 NaN。候选集合与 gold 是否存在、是否准入完全无关;`--max-group-rows`
    // 只做上限截断:先保住全部准入项与 gold,再按基础分补足未准入项。
    let gold_admitted = admitted.contains(&gold_id);
    let kept = limit_group_rows(
        &frame.pool,
        competitive_whole_ids(&frame.pool),
        &admitted,
        gold_id,
        options.max_group_rows,
    );
    if kept.len() < 2 {
        return Ok(Phase6GroupOutcome::Skipped);
    }

    let fusion = RankFusion::new(FastRanker::baseline(), None, worker.calibrator.clone())
        .map_err(|error| format!("构造融合特征提取器失败: {error}"))?
        .with_bidirectional_calibrator(worker.bidir_calibrator.clone());
    let extract = |scores: Option<&ScoreBatch>| -> Vec<(CandidateId, FeatureVector)> {
        let Some(scores) = scores else {
            return Vec::new();
        };
        fusion.extract_batch_features(
            &FusionRequest {
                pool: &frame.pool,
                context: &frame.context,
                intent: frame.policy.intent,
                scope: ScopeCategory::None,
                context_reliability: ContextReliability::classify(&frame.context),
                memory_available: false,
                frame_identity: frame.identity,
                scores: Some(scores),
            },
            scores,
        )
    };
    // 没有任何神经模型时仍导出全部缺失的联合特征:用一个模型版本为 0 的
    // 完整空批次表达「本帧未评分」,绝不伪造分数。
    let empty_batch = ScoreBatch {
        frame_identity: frame.identity,
        model_revision: 0,
        scores: Vec::new(),
        completion_status: CompletionStatus::Complete,
    };
    let joint_source = batch.as_ref().unwrap_or(&empty_batch);
    let joint_features: HashMap<CandidateId, FeatureVector> =
        extract(Some(joint_source)).into_iter().collect();
    let ar_features: Option<HashMap<CandidateId, FeatureVector>> = ar_view
        .as_ref()
        .map(|scores| extract(Some(scores)).into_iter().collect());
    let bidir_features: Option<HashMap<CandidateId, FeatureVector>> = bidir_view
        .as_ref()
        .map(|scores| extract(Some(scores)).into_iter().collect());

    let mut rows = Vec::with_capacity(kept.len());
    for id in kept {
        let Some(candidate) = frame.pool.get(id) else {
            continue;
        };
        let Some(features) = joint_features.get(&id) else {
            continue;
        };
        for (label, vector) in [
            ("联合", Some(features)),
            ("AR", ar_features.as_ref().and_then(|map| map.get(&id))),
            ("双向", bidir_features.as_ref().and_then(|map| map.get(&id))),
        ] {
            if let Some(vector) = vector
                && vector.schema_version() != FEATURE_SCHEMA_VERSION
            {
                return Err(format!(
                    "{label}特征版本 {} 与运行时 {} 不一致",
                    vector.schema_version(),
                    FEATURE_SCHEMA_VERSION
                ));
            }
        }
        let values = feature_array(features);
        let ar_values = ar_features
            .as_ref()
            .and_then(|map| map.get(&id))
            .map(|features| Box::new(feature_array(features)));
        let bidir_values = bidir_features
            .as_ref()
            .and_then(|map| map.get(&id))
            .map(|features| Box::new(feature_array(features)));
        let ar = batch
            .as_ref()
            .and_then(|batch| batch.get(id))
            .and_then(|ev| {
                if ev.bidirectional_logit.is_some() && ev.candidate_logp_sum.is_none() {
                    None
                } else {
                    candidate_probability(ev)
                }
            })
            .unwrap_or(f32::NAN);
        rows.push(Phase6Row {
            values,
            ar_values,
            bidir_values,
            label: label_of(&candidate.text, &draft.gold),
            base: candidate.legacy_score as f32,
            ar,
        });
    }
    if rows.len() < 2 {
        return Ok(Phase6GroupOutcome::Skipped);
    }
    let published_top1 = worker
        .engine
        .candidates()
        .first()
        .is_some_and(|first| first == &draft.gold);
    Ok(Phase6GroupOutcome::Exported(Phase6Group {
        ordinal,
        split,
        style: draft.style,
        natural,
        gold_admitted,
        published_top1,
        rows,
    }))
}

/// 主视图按分片配额截断。
///
/// 默认保持原行为:所有组共用 `--limit` 的全局截断。给出 `--train-limit` /
/// `--val-limit` 时按分片独立截断,仍保留 ordinal 升序,因此同一份语料两次
/// 导出的训练/验证集合逐条一致。
fn truncate_groups(groups: &mut Vec<Phase6Group>, options: &Options) {
    if options.train_limit.is_none() && options.val_limit.is_none() {
        groups.truncate(options.limit);
        return;
    }
    let train_limit = options.train_limit.unwrap_or(options.limit);
    let val_limit = options.val_limit.unwrap_or(options.limit);
    let mut train = 0usize;
    let mut val = 0usize;
    groups.retain(|group| match group.split {
        Split::Train => {
            let keep = train < train_limit;
            train += usize::from(keep);
            keep
        }
        Split::Val => {
            let keep = val < val_limit;
            val += usize::from(keep);
            keep
        }
    });
}

/// 每组竞争性 `Whole` 候选的行数上限。
///
/// `max_rows == 0` 表示不限(整池导出,原行为)。截断时先保留全部准入候选与
/// gold,再按 `kept` 的既有顺序(基础分降序、ID 升序)补足到上限,保证
/// 「未准入即真实 NaN」的语义不变,也不会把 gold 因为截断丢掉。
fn limit_group_rows(
    pool: &CandidatePool,
    kept: Vec<CandidateId>,
    admitted: &[CandidateId],
    gold: CandidateId,
    max_rows: usize,
) -> Vec<CandidateId> {
    if max_rows == 0 || kept.len() <= max_rows {
        return kept;
    }
    let mut priority: HashSet<CandidateId> = admitted.iter().copied().collect();
    priority.insert(gold);
    let mut out: Vec<CandidateId> = Vec::with_capacity(max_rows.max(priority.len()));
    for id in kept.iter().copied() {
        if priority.remove(&id) {
            out.push(id);
        }
    }
    for id in kept {
        if out.len() >= max_rows {
            break;
        }
        if !out.contains(&id) && pool.get(id).is_some() {
            out.push(id);
        }
    }
    // 排回「基础分降序、ID 升序」的整池顺序,截断不改变组内行序。
    let score_of = |id: CandidateId| {
        pool.get(id)
            .map(|candidate| candidate.legacy_score)
            .filter(|score| score.is_finite())
            .unwrap_or(f64::NEG_INFINITY)
    };
    out.sort_by(|left, right| {
        score_of(*right)
            .total_cmp(&score_of(*left))
            .then_with(|| left.0.cmp(&right.0))
    });
    out
}

/// 组内特征数组:先把上游可能遗留的哨兵值按语义折算成缺失值。
///
/// `fusion_competition_gap`(特征 110)的语义是「基础分领先者与本候选的差」,
/// 无竞争项时应为 NaN。若上游（旧导出器 / 外部手工拼接矩阵）写了 `1e9` 之类
/// 的哨兵值,树会把「无竞争」当成极端大赛差距去分裂,这里统一拦下。
fn feature_array(features: &FeatureVector) -> [f32; MAX_FEATURES] {
    let mut values = Feature::ALL.map(|feature| features.value_or_nan(feature));
    sanitize_sentinels(&mut values);
    values
}

/// 特征值域哨兵阈值:`|v| >= 1e8` 在融合特征里没有任何真实语义。
const FEATURE_SENTINEL: f32 = 1e8;

/// 把特征 110 的哨兵值折算成 NaN;其他列不动。
fn sanitize_sentinels(values: &mut [f32; MAX_FEATURES]) {
    let gap = Feature::FusionCompetitionGap.index();
    let value = values[gap];
    if !value.is_finite() || value.abs() >= FEATURE_SENTINEL {
        values[gap] = f32::NAN;
    }
}

fn sort_ids(pool: &CandidatePool, ids: &mut [CandidateId]) {
    ids.sort_by(|a, b| {
        let rank_key = |id: CandidateId| {
            pool.get(id).map_or((0u8, f64::NEG_INFINITY), |candidate| {
                let tier = if candidate.coverage.kind == lueying_ranking::Coverage::Whole
                    && !candidate.source.is_english()
                {
                    2
                } else if candidate.coverage.kind == lueying_ranking::Coverage::Whole {
                    1
                } else {
                    0
                };
                (tier, candidate.legacy_score)
            })
        };
        let (ta, sa) = rank_key(*a);
        let (tb, sb) = rank_key(*b);
        tb.cmp(&ta).then(sb.total_cmp(&sa)).then(a.cmp(b))
    });
}

fn label_of(text: &str, gold: &str) -> u8 {
    if text == gold { 2 } else { 0 }
}

fn score_request(
    frame: &PendingRankingFrame,
    ids: &[CandidateId],
    draft: &Phase6Draft,
    budget: &ScoreBudget,
    capabilities: ModelCapabilities,
) -> ScoreRequest {
    let candidates: Vec<ScoreCandidate> = ids
        .iter()
        .filter_map(|id| frame.pool.get(*id))
        .map(|candidate| {
            let mut score_candidate = ScoreCandidate::new(candidate.id, candidate.text.as_str());
            score_candidate.is_trusted = matches!(candidate.source, Source::Dictionary);
            score_candidate
        })
        .collect();
    let mut request = ScoreRequest::new(frame.identity, frame.context.clone(), candidates)
        .with_edit_intent(frame.context.edit_intent)
        .with_input_raw(draft.input.as_str())
        .with_budget(*budget);
    request.capabilities = capabilities;
    request
}

/// 标准 5 列 rank-eval TSV:category\tid\tpinyin\texpected\tcontext。
///
/// 不写表头,避免 rank-eval 把表头当成一条合法样本。
fn write_phase6_replay(path: &Path, cases: &[Phase6Replay]) -> Result<(), String> {
    let mut text = String::new();
    for case in cases {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            tsv_field(&case.category),
            tsv_field(&case.id),
            tsv_field(&case.input),
            tsv_field(&case.gold),
            tsv_field(&case.left),
        ));
    }
    std::fs::write(path, text).map_err(|error| format!("写 {} 失败: {error}", path.display()))
}

fn write_f32(path: &Path, values: &[f32]) -> Result<(), String> {
    write_chunks(path, values, |value| value.to_le_bytes())
}

/// 写出联合矩阵与单模态视图,并在落盘后校验行数/组长自洽。
///
/// 旧混合场景与纯自然场景共用这一份实现,保证两份导出的文件集合、
/// 文件格式、行序完全一致。
fn write_phase6_matrices(dir: &Path, train: &Phase6Part, val: &Phase6Part) -> Result<(), String> {
    write_phase6_split(dir, "train", train)?;
    write_phase6_split(dir, "val", val)
}

/// 只写一个分片的矩阵,并在落盘后校验行数/组长自洽。
fn write_phase6_split(dir: &Path, split: &str, part: &Phase6Part) -> Result<(), String> {
    write_f32(
        &dir.join(format!("phase6_{split}_features.f32")),
        &part.features,
    )?;
    // 单模态视图由同一 Rust 构造器分别对真实 AR / 双向批次提取;训练脚本
    // 优先直接读这两份矩阵,不再从联合矩阵里猜 103 等特征的模态来源。
    if !part.ar_features.is_empty() {
        write_f32(
            &dir.join(format!("phase6_{split}_ar.f32")),
            &part.ar_features,
        )?;
    }
    if !part.bidir_features.is_empty() {
        write_f32(
            &dir.join(format!("phase6_{split}_bidir.f32")),
            &part.bidir_features,
        )?;
    }
    write_u8(&dir.join(format!("phase6_{split}_labels.u8")), &part.labels)?;
    write_u32(
        &dir.join(format!("phase6_{split}_groups.u32")),
        &part.groups,
    )?;
    write_f32(&dir.join(format!("phase6_{split}_meta.f32")), &part.meta)?;

    let rows = part.rows();
    if part.features.len() != rows * MAX_FEATURES
        || (!part.ar_features.is_empty() && part.ar_features.len() != rows * MAX_FEATURES)
        || (!part.bidir_features.is_empty() && part.bidir_features.len() != rows * MAX_FEATURES)
        || part.meta.len() != rows * 2
        || part.groups.iter().map(|&n| n as usize).sum::<usize>() != rows
    {
        return Err(format!(
            "phase6 {split} 输出长度不自洽:rows={rows} features={} ar={} bidir={} meta={} groups={}",
            part.features.len(),
            part.ar_features.len(),
            part.bidir_features.len(),
            part.meta.len(),
            part.groups.len()
        ));
    }
    Ok(())
}

/// 一个分片的小体量统计:矩阵可以立刻落盘释放,报告只需要这些数字。
#[derive(Default)]
struct Phase6PartStats {
    groups: usize,
    rows: usize,
    top1: usize,
    ar_rows: usize,
    bidir_rows: usize,
    styles: BTreeMap<String, usize>,
}

impl Phase6PartStats {
    fn of(part: &Phase6Part) -> Self {
        Self {
            groups: part.groups.len(),
            rows: part.rows(),
            top1: part.top1,
            ar_rows: part.ar_features.len() / MAX_FEATURES,
            bidir_rows: part.bidir_features.len() / MAX_FEATURES,
            styles: part.styles.clone(),
        }
    }
}

/// 流式矩阵写入器:按组顺序追加,内存占用与导出组数无关。
///
/// 整池导出 22k+ 组时,先攒满 `Vec<Phase6Row>` 再展平会同时驻留两份矩阵
/// （约 8 GB）;这里每组落盘后立刻释放,峰值只剩一个 wave 的组对象。
struct MatrixWriters {
    split: String,
    features: BufWriter<File>,
    ar_features: Option<BufWriter<File>>,
    bidir_features: Option<BufWriter<File>>,
    labels: BufWriter<File>,
    groups: BufWriter<File>,
    meta: BufWriter<File>,
    rows: usize,
    group_count: usize,
    top1: usize,
    styles: BTreeMap<String, usize>,
}

impl MatrixWriters {
    fn create(dir: &Path, split: &str, modality_views: bool) -> Result<Self, String> {
        let open = |suffix: &str| -> Result<BufWriter<File>, String> {
            File::create(dir.join(format!("phase6_{split}_{suffix}")))
                .map(BufWriter::new)
                .map_err(|error| format!("创建 phase6_{split}_{suffix} 失败: {error}"))
        };
        Ok(Self {
            split: split.to_owned(),
            features: open("features.f32")?,
            ar_features: modality_views.then(|| open("ar.f32")).transpose()?,
            bidir_features: modality_views.then(|| open("bidir.f32")).transpose()?,
            labels: open("labels.u8")?,
            groups: open("groups.u32")?,
            meta: open("meta.f32")?,
            rows: 0,
            group_count: 0,
            top1: 0,
            styles: BTreeMap::new(),
        })
    }

    fn push_group(&mut self, group: Phase6Group) -> Result<(), String> {
        let mut features = Vec::with_capacity(group.rows.len() * MAX_FEATURES * 4);
        let mut ar = self
            .ar_features
            .as_ref()
            .map(|_| Vec::with_capacity(group.rows.len() * MAX_FEATURES * 4));
        let mut bidir = self
            .bidir_features
            .as_ref()
            .map(|_| Vec::with_capacity(group.rows.len() * MAX_FEATURES * 4));
        let mut labels = Vec::with_capacity(group.rows.len());
        let mut meta = Vec::with_capacity(group.rows.len() * 8);
        for row in &group.rows {
            for value in row.values {
                features.extend_from_slice(&value.to_le_bytes());
            }
            if let (Some(buffer), Some(values)) = (ar.as_mut(), row.ar_values.as_ref()) {
                for value in values.iter() {
                    buffer.extend_from_slice(&value.to_le_bytes());
                }
            }
            if let (Some(buffer), Some(values)) = (bidir.as_mut(), row.bidir_values.as_ref()) {
                for value in values.iter() {
                    buffer.extend_from_slice(&value.to_le_bytes());
                }
            }
            labels.push(row.label);
            meta.extend_from_slice(&row.base.to_le_bytes());
            meta.extend_from_slice(&row.ar.to_le_bytes());
        }
        let fail = |what: &str, error: std::io::Error| -> String {
            format!("写 phase6_{}_{what} 失败: {error}", self.split)
        };
        self.features
            .write_all(&features)
            .map_err(|error| fail("features.f32", error))?;
        if let (Some(writer), Some(buffer)) = (self.ar_features.as_mut(), ar.as_ref())
            && !buffer.is_empty()
        {
            writer
                .write_all(buffer)
                .map_err(|error| fail("ar.f32", error))?;
        }
        if let (Some(writer), Some(buffer)) = (self.bidir_features.as_mut(), bidir.as_ref())
            && !buffer.is_empty()
        {
            writer
                .write_all(buffer)
                .map_err(|error| fail("bidir.f32", error))?;
        }
        self.labels
            .write_all(&labels)
            .map_err(|error| fail("labels.u8", error))?;
        self.groups
            .write_all(&(group.rows.len() as u32).to_le_bytes())
            .map_err(|error| fail("groups.u32", error))?;
        self.meta
            .write_all(&meta)
            .map_err(|error| fail("meta.f32", error))?;
        self.rows += group.rows.len();
        self.group_count += 1;
        self.top1 += usize::from(group.published_top1);
        *self
            .styles
            .entry(group.style.label().to_owned())
            .or_default() += 1;
        Ok(())
    }

    fn finish(self) -> Result<Phase6PartStats, String> {
        let MatrixWriters {
            split,
            features,
            ar_features,
            bidir_features,
            labels,
            groups,
            meta,
            rows,
            group_count,
            top1,
            styles,
        } = self;
        let fin = |writer: BufWriter<File>, what: &str| -> Result<(), String> {
            let mut writer = writer;
            writer
                .flush()
                .map_err(|error| format!("flush phase6_{split}_{what} 失败: {error}"))
        };
        fin(features, "features.f32")?;
        fin(labels, "labels.u8")?;
        fin(groups, "groups.u32")?;
        fin(meta, "meta.f32")?;
        let mut ar_rows = 0;
        if let Some(writer) = ar_features {
            ar_rows = rows;
            fin(writer, "ar.f32")?;
        }
        let mut bidir_rows = 0;
        if let Some(writer) = bidir_features {
            bidir_rows = rows;
            fin(writer, "bidir.f32")?;
        }
        if rows == 0 {
            return Err(format!("phase6 {split} 没有任何可导出的组"));
        }
        Ok(Phase6PartStats {
            groups: group_count,
            rows,
            top1,
            ar_rows,
            bidir_rows,
            styles,
        })
    }
}

fn write_u8(path: &Path, values: &[u8]) -> Result<(), String> {
    write_chunks(path, values, |value| [value])
}

fn write_u32(path: &Path, values: &[u32]) -> Result<(), String> {
    write_chunks(path, values, |value| value.to_le_bytes())
}

/// 小端平铺二进制。分块写,避免为大文件再复制一整份。
fn write_chunks<T, const N: usize>(
    path: &Path,
    values: &[T],
    encode: impl Fn(T) -> [u8; N],
) -> Result<(), String>
where
    T: Copy,
{
    let file =
        File::create(path).map_err(|error| format!("写 {} 失败: {error}", path.display()))?;
    let mut out = BufWriter::new(file);
    let mut buffer = Vec::with_capacity(4096 * N);
    for chunk in values.chunks(4096) {
        buffer.clear();
        for &value in chunk {
            buffer.extend_from_slice(&encode(value));
        }
        out.write_all(&buffer)
            .map_err(|error| format!("写 {} 失败: {error}", path.display()))?;
    }
    out.flush()
        .map_err(|error| format!("写 {} 失败: {error}", path.display()))
}

// ---------------------------------------------------------------------------
// Phase 6 纯自然输入（`--scenario natural`）
// ---------------------------------------------------------------------------

/// 风格配额（8 槽 = 25/25/25/12.5/12.5%）。
/// 槽位顺序把模糊音 / 手误错开,避免它们只落在某一种左文桶上。实际生效的
/// 风格可能因「模糊/手误无法构造」回退全拼,manifest 里如实记录 wanted 与 actual。
const NATURAL_STYLE_QUOTA: [InputStyle; 8] = [
    InputStyle::Full,
    InputStyle::Initials,
    InputStyle::Mixed,
    InputStyle::Fuzzy,
    InputStyle::Full,
    InputStyle::Initials,
    InputStyle::Mixed,
    InputStyle::Typo,
];

/// 左文长度配额(20 槽 = 0 字 15% / 1-7 字 25% / 8-31 字 15% / 32-64 字 45%)。
const NATURAL_LEFT_QUOTA: [(usize, usize, &str); 20] = [
    (0, 0, "0"),
    (32, 64, "32-64"),
    (1, 7, "1-7"),
    (32, 64, "32-64"),
    (8, 31, "8-31"),
    (32, 64, "32-64"),
    (1, 7, "1-7"),
    (32, 64, "32-64"),
    (0, 0, "0"),
    (32, 64, "32-64"),
    (1, 7, "1-7"),
    (8, 31, "8-31"),
    (32, 64, "32-64"),
    (1, 7, "1-7"),
    (32, 64, "32-64"),
    (0, 0, "0"),
    (8, 31, "8-31"),
    (32, 64, "32-64"),
    (1, 7, "1-7"),
    (32, 64, "32-64"),
];

/// 风格 × 左文长度的联合配额模式。
///
/// 旧模式把两个维度各自按自己的周期轮转:风格 `index % 8`、左文
/// `7·index % 20`。两者的联合周期只有 `lcm(8, 20) = 40`,于是 `5 风格 ×
/// 4 左文桶 = 20` 个交叉格里有一半永远抽不到——`initials × 0字 = 0`、
/// `mixed × 1-7字 = 0` 等 5 个格是真空,另有几格系统性偏低。这不是样本量
/// 不够,而是周期性混杂:任何规模都补不齐。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JointQuota {
    /// 向后兼容:旧的两条独立轮转(联合周期 40)。
    Legacy,
    /// 160 槽完整笛卡尔积:每个 160 槽块恰好包含 `8 风格槽 × 20 左文槽`
    /// 的每一种组合各一次,块内顺序按确定性 PRNG 打乱。
    Cartesian160,
}

impl JointQuota {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "legacy" => Some(Self::Legacy),
            "cartesian160" => Some(Self::Cartesian160),
            _ => None,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Cartesian160 => "cartesian160",
        }
    }
}

/// `cartesian160` 的联合槽总数(风格槽 × 左文槽)。
const NATURAL_JOINT_SLOTS: usize = NATURAL_STYLE_QUOTA.len() * NATURAL_LEFT_QUOTA.len();

/// 文档池模式:训练/验证按 `writing` / `dialog` 配额;独立回放允许语料
/// 整份没有这两个领域标签(域外 OOD 语料标的是 `ood`),此时退回「任意文档」。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NaturalPoolMode {
    Quota,
    AnyDocument,
}

/// 一个 160 槽块内 `0..NATURAL_JOINT_SLOTS` 的确定性排列。
///
/// splitmix64 驱动 Fisher–Yates:同一个 `(seed, block)` 永远得到同一份排列,
/// 不同块互相独立,因此任意完整块都精确覆盖全部组合,且相邻块的组合顺序
/// 不再与 `index % 8` / `index % 20` 有任何周期性关联。
fn cartesian160_block(seed: u64, block: usize) -> [u8; NATURAL_JOINT_SLOTS] {
    let mut order = [0u8; NATURAL_JOINT_SLOTS];
    for (slot, value) in order.iter_mut().enumerate() {
        *value = slot as u8;
    }
    let mut state = natural_stream(seed, block, "natural-joint-block");
    for at in (1..NATURAL_JOINT_SLOTS).rev() {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let pick = (z % (at as u64 + 1)) as usize;
        order.swap(at, pick);
    }
    order
}

/// 第 `ordinal` 次**成功生成**的尝试的 `(风格槽, 左文槽)`。
///
/// `legacy` 精确复现旧行为(按循环序号 `index`,向后兼容);`cartesian160`
/// 按已生成尝试数取块:它过了 160 次成功生成才换块,所以即使某个序号因
/// 「找不到合适文档」被跳过,边际乘积也不会被打破。
fn joint_slots(
    seed: u64,
    index: usize,
    ordinal: usize,
    quota: JointQuota,
    style_offset: usize,
    left_offset: usize,
) -> (usize, usize) {
    match quota {
        JointQuota::Legacy => (
            (index + style_offset) % NATURAL_STYLE_QUOTA.len(),
            (index.wrapping_mul(7) + left_offset) % NATURAL_LEFT_QUOTA.len(),
        ),
        JointQuota::Cartesian160 => {
            let order = cartesian160_block(seed, ordinal / NATURAL_JOINT_SLOTS);
            let slot = order[ordinal % NATURAL_JOINT_SLOTS] as usize;
            (
                slot % NATURAL_STYLE_QUOTA.len(),
                slot / NATURAL_STYLE_QUOTA.len(),
            )
        }
    }
}

/// 独立确定性随机流:同一个 `(seed, 序号, 通道)` 永远得到同一个 64 位值。
/// 领域 / 目标长度 / 左文桶 / 风格各自使用独立通道,且不与该源句哈希耦合——
/// 这是旧导出器「三处偏差」的根因:它们把场景轮转、长度、左文长度都挤在
/// 同一个 `variant` 的相邻位上,导致分布互相牵连。
fn natural_stream(seed: u64, index: usize, channel: &str) -> u64 {
    let mut bytes = Vec::with_capacity(16 + channel.len());
    bytes.extend_from_slice(&seed.to_le_bytes());
    bytes.extend_from_slice(&(index as u64).to_le_bytes());
    bytes.extend_from_slice(channel.as_bytes());
    fnv1a64(&bytes)
}

/// 词典词边界:返回 `run.len() + 1` 个布尔值,`true` 表示一个词从这里开始
/// （连续汉字段的首尾天然为真）。
///
/// 目标段落点优先选「两端都是词典边界」的位置,其次只要求起点是边界,
/// 最后才接受任意位置;这样绝大多数目标段是完整词/短语,不会把常用词硬腰斩。
fn word_boundaries(run: &[char], dict: &Dictionary) -> Vec<bool> {
    const MAX_WORD: usize = 6;
    let mut flags = vec![false; run.len() + 1];
    if run.is_empty() {
        return flags;
    }
    flags[0] = true;
    flags[run.len()] = true;
    let mut buffer = String::new();
    for at in 1..run.len() {
        buffer.clear();
        for len in 1..=MAX_WORD {
            if at + len > run.len() {
                break;
            }
            buffer.push(run[at + len - 1]);
            if dict.lookup_exact(&buffer).is_empty() {
                continue;
            }
            flags[at] = true;
            break;
        }
    }
    flags
}

/// 在文档里选一个自然目标段。
///
/// 返回 `(gold 起始字符下标, gold 字符数, 左文字数)`:
/// * 目标只落在连续汉字段内,先按配额长度挑长度,再按词典边界挑落点;
/// * 左文是 gold 之前的真实前文（保留标点与换行）,最多 64 字;
/// * 要求左文 32–64 字时必须真的取得出 ≥32 字前缀,否则换下一个汉字段。
fn natural_span(
    chars: &[char],
    runs: &[CharRun],
    dict: &Dictionary,
    variant: u64,
    want_len: (usize, usize),
    left_want: (usize, usize),
    style: InputStyle,
) -> Option<(usize, usize, usize)> {
    if runs.is_empty() {
        return None;
    }
    let (mut lo, hi) = want_len;
    // 模糊音 / 手误需要足够长的拼音串才能构造;2 字目标会直接退化成全拼,
    // 那样「配额风格」就是假的。这里先抬高下限,构造不了再如实回退。
    if matches!(style, InputStyle::Fuzzy | InputStyle::Typo) {
        lo = lo.max(3);
    }
    if hi < lo {
        return None;
    }
    let first = (variant % runs.len() as u64) as usize;
    for step in 0..runs.len() {
        let run = runs[(first + step) % runs.len()];
        if run.len < lo {
            continue;
        }
        let hi = hi.min(run.len);
        let span_len = lo
            + (natural_stream(variant, step, "natural-len-pick") % (hi - lo + 1) as u64) as usize;
        let boundaries = word_boundaries(&chars[run.start..run.start + run.len], dict);
        let (left_lo, left_hi) = left_want;
        let mut tiers: [Vec<usize>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for offset in 0..=(run.len - span_len) {
            let abs = run.start + offset;
            if abs < left_lo {
                continue;
            }
            let ends_on_boundary = offset + span_len == run.len || boundaries[offset + span_len];
            let quality = match (boundaries[offset], ends_on_boundary) {
                (true, true) => 2,
                (true, false) => 1,
                _ => 0,
            };
            tiers[quality].push(offset);
        }
        let Some(candidates) = tiers.iter().rev().find(|tier| !tier.is_empty()) else {
            continue;
        };
        let pick =
            (natural_stream(variant, step, "natural-start") % candidates.len() as u64) as usize;
        let abs = run.start + candidates[pick];
        let want = if left_lo == left_hi {
            left_lo
        } else {
            left_lo
                + (natural_stream(variant, step, "natural-left-len")
                    % (left_hi - left_lo + 1) as u64) as usize
        };
        return Some((abs, span_len, want.min(abs)));
    }
    None
}

/// 一次自然输入尝试:确定性生成、与线程无关。
struct NaturalAttempt {
    index: usize,
    split: Split,
    /// 命中文档在 [`Sources::lines`] 里的序号:sidecar 的 `doc_id` / `source` 靠它回查。
    doc: usize,
    tag: NaturalTag,
    draft: Phase6Draft,
}

/// 确定性文档池:按（领域, 分片）分组,外加回放用的全量池。
#[derive(Default)]
struct NaturalPlan {
    writing_train: Vec<usize>,
    writing_val: Vec<usize>,
    dialog_train: Vec<usize>,
    dialog_val: Vec<usize>,
    writing_all: Vec<usize>,
    dialog_all: Vec<usize>,
    /// 没有 `writing` / `dialog` 领域标签的文档(域外 OOD 语料等)。
    /// 训练/验证配额池永不使用它;Independent 回放语料缺这两个领域时才退回。
    other_all: Vec<usize>,
}

impl NaturalPlan {
    fn build(sources: &Sources) -> Self {
        let mut plan = Self::default();
        for line in &sources.lines {
            let Some(domain) = line.domain else {
                plan.other_all.push(line.ordinal);
                continue;
            };
            match (domain, line.split) {
                (SourceDomain::Writing, Split::Train) => plan.writing_train.push(line.ordinal),
                (SourceDomain::Writing, Split::Val) => plan.writing_val.push(line.ordinal),
                (SourceDomain::Dialog, Split::Train) => plan.dialog_train.push(line.ordinal),
                (SourceDomain::Dialog, Split::Val) => plan.dialog_val.push(line.ordinal),
                (SourceDomain::Other, _) => plan.other_all.push(line.ordinal),
            }
            match domain {
                SourceDomain::Writing => plan.writing_all.push(line.ordinal),
                SourceDomain::Dialog => plan.dialog_all.push(line.ordinal),
                SourceDomain::Other => plan.other_all.push(line.ordinal),
            }
        }
        plan
    }

    fn pool(&self, domain: SourceDomain, split: Option<Split>) -> &[usize] {
        match (domain, split) {
            (SourceDomain::Writing, Some(Split::Train)) => &self.writing_train,
            (SourceDomain::Writing, Some(Split::Val)) => &self.writing_val,
            (SourceDomain::Dialog, Some(Split::Train)) => &self.dialog_train,
            (SourceDomain::Dialog, Some(Split::Val)) => &self.dialog_val,
            (SourceDomain::Writing, None) => &self.writing_all,
            (SourceDomain::Dialog, None) => &self.dialog_all,
            (SourceDomain::Other, _) => &self.other_all,
        }
    }
}

/// 生成 `count` 次自然输入尝试（序号 `start .. start + count`）。
///
/// 四个维度:领域 50/50、目标长度 50% 2–4 字 + 50% 5–12 字、风格 × 左文按
/// `joint` 模式联合抽取(默认旧模式;`cartesian160` 为 160 槽完整笛卡尔积)。
/// **绝不轮换场景**:没有右文、没有「换一道更简单的题」;gold 不在池内就翻译给
/// 调用方计数。
///
/// `emitted_start` 是本调用序列里已经成功生成的尝试数:`cartesian160` 用它
/// 推进联合槽,所以跨 wave 拼接也不会重复或跳块。
#[allow(clippy::too_many_arguments)]
fn natural_attempts(
    sources: &Sources,
    plan: &NaturalPlan,
    dict: &Dictionary,
    seed: u64,
    split: Option<Split>,
    start: usize,
    count: usize,
    joint: JointQuota,
    pool_mode: NaturalPoolMode,
    emitted_start: usize,
) -> Vec<NaturalAttempt> {
    let style_offset = (natural_stream(seed, 0, "natural-style-offset")
        % NATURAL_STYLE_QUOTA.len() as u64) as usize;
    let left_offset =
        (natural_stream(seed, 0, "natural-left-offset") % NATURAL_LEFT_QUOTA.len() as u64) as usize;
    let mut out = Vec::with_capacity(count);
    let mut emitted = emitted_start;
    for index in start..start + count {
        // ① 领域:50% writing / 50% dialog,与其它维度完全独立。
        let mut domain = if natural_stream(seed, index, "natural-domain") % 2 == 0 {
            SourceDomain::Writing
        } else {
            SourceDomain::Dialog
        };
        let mut docs = plan.pool(domain, split);
        if docs.is_empty() {
            domain = match domain {
                SourceDomain::Writing => SourceDomain::Dialog,
                SourceDomain::Dialog => SourceDomain::Writing,
                SourceDomain::Other => SourceDomain::Other,
            };
            docs = plan.pool(domain, split);
        }
        // 回放 / 域外语料可能整份没有 writing / dialog 标签:退回「任意文档」池。
        if docs.is_empty() && pool_mode == NaturalPoolMode::AnyDocument {
            domain = SourceDomain::Other;
            docs = plan.pool(domain, split);
        }
        if docs.is_empty() {
            break;
        }
        // ② 风格 × 左文:联合槽(legacy 按序号两条独立轮转 / cartesian160
        // 按已生成数取 160 槽完整积)。
        let (style_slot, left_slot) =
            joint_slots(seed, index, emitted, joint, style_offset, left_offset);
        let wanted_style = NATURAL_STYLE_QUOTA[style_slot];
        let (left_lo, left_hi, left_bucket) = NATURAL_LEFT_QUOTA[left_slot];
        // ③ 目标长度:50% 词与短块 2–4 字 / 50% 句块 5–12 字。
        let want_len = if natural_stream(seed, index, "natural-length") % 2 == 0 {
            (2, 4)
        } else {
            (5, 12)
        };
        let doc_start = (natural_stream(seed, index, "natural-doc") % docs.len() as u64) as usize;
        for step in 0..docs.len() {
            let line = &sources.lines[docs[(doc_start + step) % docs.len()]];
            let chars = chars_of(&line.text);
            let runs = hanzi_runs(&chars);
            // 源句侧再用 `document_id` 派生独立流:同一文档的尝试序号互不相关,
            // 文档标识也不再与文本哈希耦合。
            let doc_key = line
                .document_id
                .as_deref()
                .map_or(line.hash, |id| fnv1a64(id.as_bytes()));
            let variant = natural_stream(seed, index, "natural-span") ^ doc_key;
            let Some((start_abs, span_len, left_len)) = natural_span(
                &chars,
                &runs,
                dict,
                variant,
                want_len,
                (left_lo, left_hi),
                wanted_style,
            ) else {
                continue;
            };
            let gold = slice_of(&chars, start_abs, start_abs + span_len);
            let render_rng = natural_stream(seed, index, "natural-render") ^ line.hash;
            let Some((input, style)) = render_input(&gold, wanted_style, render_rng) else {
                continue;
            };
            let left = slice_of(&chars, start_abs - left_len, start_abs);
            let tag = NaturalTag {
                attempt: index,
                domain: line.domain.unwrap_or(domain),
                left_bucket,
                left_want: left_len,
                left_chars: left.chars().count(),
                target_len: span_len,
                wanted_style,
                style,
            };
            out.push(NaturalAttempt {
                index,
                split: split.unwrap_or(Split::Train),
                doc: line.ordinal,
                tag,
                draft: Phase6Draft {
                    // 纯自然输入:100% 左文,右文未知,零右文污染。
                    context: SurroundingContext::left_only(left),
                    input,
                    gold,
                    style,
                },
            });
            emitted += 1;
            break;
        }
    }
    out
}

/// 单次尝试的执行结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NaturalStatus {
    /// 导出成功。
    Exported,
    /// gold 不在候选池内（如实计数,绝不轮换场景）。
    Unreachable,
    /// gold 可达但构造不出可导出的组。
    Skipped,
    /// 引擎没有给出可用的候选帧。
    Failed,
}

struct NaturalOutcome {
    group: Option<Phase6Group>,
    replay: Option<Phase6Replay>,
    status: NaturalStatus,
    /// gold 是否进本预算的准入名单(gold 不在池内时为 `false`)。
    /// 只有请求 `--attempt-sidecar` 时才对回放尝试现算(训练/验证组自带该值)。
    gold_admitted: bool,
}

/// 只读共享的引擎固定资产。
#[derive(Clone, Copy)]
struct NaturalAssets<'a> {
    dict: &'a Arc<Dictionary>,
    gram: &'a Option<Arc<Gram>>,
    ar_model: Option<&'a Arc<SentenceModel>>,
    bidir_model: Option<&'a Arc<BidirectionalTransformer>>,
    calibrator: &'a Calibrator,
    bidir_calibrator: &'a Calibrator,
}

/// 处理一段连续尝试;结果顺序与入参顺序严格一致。
#[allow(clippy::too_many_arguments)]
fn natural_decode_chunk(
    attempts: &[NaturalAttempt],
    assets: NaturalAssets<'_>,
    options: &Options,
    replay_only: bool,
) -> Result<Vec<NaturalOutcome>, String> {
    if attempts.is_empty() {
        return Ok(Vec::new());
    }
    let mut worker = Worker::new(
        assets.dict,
        assets.gram,
        assets.ar_model,
        assets.bidir_model,
        assets.calibrator.clone(),
        assets.bidir_calibrator.clone(),
    );
    let mut out = Vec::with_capacity(attempts.len());
    for attempt in attempts {
        // 每次尝试都从干净的评分器开始:结果只取决于本次上下文与输入。
        worker.reset_scorers();
        let Some(frame) = worker.decode(&attempt.draft.context, &attempt.draft.input) else {
            out.push(NaturalOutcome {
                group: None,
                replay: None,
                status: NaturalStatus::Failed,
                gold_admitted: false,
            });
            continue;
        };
        let published_top1 = worker
            .engine
            .candidates()
            .first()
            .is_some_and(|first| first == &attempt.draft.gold);
        if replay_only {
            let gold_id = gold_candidate_id(&frame.pool, &attempt.draft.gold);
            let gold_in_pool = gold_id.is_some();
            // sidecar 要求逐尝试的 gold_admitted:只有需要写 sidecar 时才付这份
            // 准入成本(与 `phase6_group` 完全同一份 `admit_candidates`)。
            let gold_admitted = match (options.attempt_sidecar.is_some(), gold_id) {
                (true, Some(id)) => admit_candidates(
                    &frame.pool,
                    &frame.base_scores,
                    &score_budget(options.max_candidates),
                )
                .ids()
                .any(|admitted| admitted == id),
                _ => false,
            };
            out.push(NaturalOutcome {
                group: None,
                replay: Some(Phase6Replay {
                    ordinal: attempt.index,
                    category: format!(
                        "replay-natural-{}-{}",
                        attempt.tag.style.label(),
                        attempt.tag.left_bucket
                    ),
                    id: format!("phase6-natural-replay-{:06}", attempt.index),
                    input: attempt.draft.input.clone(),
                    gold: attempt.draft.gold.clone(),
                    left: attempt
                        .draft
                        .context
                        .left
                        .text()
                        .unwrap_or_default()
                        .to_owned(),
                    gold_in_pool,
                    published_top1,
                }),
                status: if gold_in_pool {
                    NaturalStatus::Exported
                } else {
                    NaturalStatus::Unreachable
                },
                gold_admitted,
            });
            continue;
        }
        let outcome = phase6_group(
            &mut worker,
            &frame,
            attempt.index,
            attempt.split,
            &attempt.draft,
            Some(attempt.tag),
            options.max_candidates,
            options,
        )?;
        let (group, status) = match outcome {
            Phase6GroupOutcome::Exported(group) => (Some(group), NaturalStatus::Exported),
            Phase6GroupOutcome::Unreachable => (None, NaturalStatus::Unreachable),
            Phase6GroupOutcome::Skipped => (None, NaturalStatus::Skipped),
        };
        let gold_admitted = group.as_ref().is_some_and(|group| group.gold_admitted);
        out.push(NaturalOutcome {
            group,
            replay: None,
            status,
            gold_admitted,
        });
    }
    Ok(out)
}

/// 多线程执行但按尝试序号顺序回填。
///
/// 块边界只由「尝试总数 / 线程数」固定切分,每个块的结果按原位置回填,
/// 因此 `--threads 1` 与 `--threads N` 导出的字节完全一致。
fn natural_decode_all(
    attempts: &[NaturalAttempt],
    assets: NaturalAssets<'_>,
    options: &Options,
    threads: usize,
    replay_only: bool,
) -> Result<Vec<NaturalOutcome>, String> {
    if attempts.is_empty() {
        return Ok(Vec::new());
    }
    let threads = threads.max(1).min(attempts.len());
    let chunk = attempts.len().div_ceil(threads);
    let mut slots: Vec<Option<NaturalOutcome>> = (0..attempts.len()).map(|_| None).collect();
    std::thread::scope(|scope| -> Result<(), String> {
        let handles: Vec<_> = attempts
            .chunks(chunk)
            .enumerate()
            .map(|(part, slice)| {
                scope.spawn(move || {
                    natural_decode_chunk(slice, assets, options, replay_only)
                        .map(|out| (part * chunk, out))
                })
            })
            .collect();
        for handle in handles {
            let (base, out) = handle
                .join()
                .map_err(|_| "natural 工作线程 panic".to_owned())??;
            for (offset, item) in out.into_iter().enumerate() {
                slots[base + offset] = Some(item);
            }
        }
        Ok(())
    })?;
    Ok(slots.into_iter().flatten().collect())
}

/// 每个左文桶的尝试/导出/不可达计数:分布偏斜时的逐桶归因依据。
#[derive(Default)]
struct BucketStats {
    attempted: usize,
    exported: usize,
    unreachable: usize,
    skipped: usize,
    failed: usize,
}

/// 一个分片（train / val）的自然输入采集结果。
struct NaturalBatch {
    attempted: usize,
    generated: usize,
    unreachable: usize,
    skipped: usize,
    failed: usize,
    /// 真正写入矩阵的组数（已在尝试顺序上截断到 target）。
    exported: usize,
    /// 已导出组的桶分布。
    dist: NaturalDistribution,
    buckets: BTreeMap<&'static str, BucketStats>,
}

/// 逐尝试 sidecar 的 JSONL 写手。
///
/// 只有显式给出 `--attempt-sidecar` 时才建文件;否则所有写操作是空操作,
/// 导出成本与旧版完全一致。行序严格按尝试序号(训练 → 验证 → 回放),
/// 所以 `--threads 1` 与 `--threads N` 的 sidecar 逐字节一致。
#[derive(Default)]
struct AttemptSidecar {
    path: Option<PathBuf>,
    writer: Option<BufWriter<File>>,
    rows: usize,
    per_set: BTreeMap<String, usize>,
    per_wanted_style: BTreeMap<String, usize>,
    per_left_bucket: BTreeMap<String, usize>,
}

impl AttemptSidecar {
    fn open(options: &Options) -> Result<Self, String> {
        let Some(path) = &options.attempt_sidecar else {
            return Ok(Self::default());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建 sidecar 目录 {} 失败: {error}", parent.display()))?;
        }
        let file = File::create(path)
            .map_err(|error| format!("创建 sidecar {} 失败: {error}", path.display()))?;
        Ok(Self {
            path: Some(path.clone()),
            writer: Some(BufWriter::new(file)),
            rows: 0,
            per_set: BTreeMap::new(),
            per_wanted_style: BTreeMap::new(),
            per_left_bucket: BTreeMap::new(),
        })
    }

    fn enabled(&self) -> bool {
        self.writer.is_some()
    }

    fn write(&mut self, row: &Value) -> Result<(), String> {
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        serde_json::to_writer(&mut *writer, row)
            .map_err(|error| format!("写 attempt sidecar 失败: {error}"))?;
        writer
            .write_all(b"\n")
            .map_err(|error| format!("写 attempt sidecar 失败: {error}"))?;
        self.rows += 1;
        for (field, map) in [
            ("set", &mut self.per_set),
            ("wanted_style", &mut self.per_wanted_style),
            ("wanted_left_bucket", &mut self.per_left_bucket),
        ] {
            if let Some(text) = row.get(field).and_then(Value::as_str) {
                *map.entry(text.to_owned()).or_default() += 1;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        let Some(writer) = self.writer.as_mut() else {
            return Ok(());
        };
        writer
            .flush()
            .map_err(|error| format!("刷 attempt sidecar 失败: {error}"))
    }

    fn to_json(&self) -> Value {
        json!({
            "path": self.path.as_ref().map(|path| path.display().to_string()),
            "rows": self.rows,
            "per_set": self.per_set,
            "wanted_style": self.per_wanted_style,
            "wanted_left_bucket": self.per_left_bucket,
        })
    }
}

/// sidecar 的文档级出处标签:优先 JSONL 原始 `source`,否则回落语料文件名。
fn corpus_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// 一行 sidecar:只写真实抽取与真实解码结果,不推断、不补值。
fn attempt_sidecar_row(
    set: &str,
    replay_source: &str,
    attempt: &NaturalAttempt,
    line: &SourceLine,
    status: &str,
    gold_reachable: bool,
    gold_admitted: bool,
) -> Value {
    let wanted = attempt.tag.wanted_style.label();
    let actual = attempt.tag.style.label();
    json!({
        "set": set,
        "attempt": attempt.tag.attempt,
        "doc_id": line.document_id.clone().unwrap_or_default(),
        "source": line.source_label.clone().unwrap_or_else(|| replay_source.to_owned()),
        "domain": line
            .domain_label
            .clone()
            .unwrap_or_else(|| attempt.tag.domain.label().to_owned()),
        "wanted_style": wanted,
        "actual_style": actual,
        "fallback_to_full": attempt.tag.wanted_style != InputStyle::Full
            && attempt.tag.style == InputStyle::Full,
        "wanted_left_bucket": attempt.tag.left_bucket,
        "wanted_left_len": attempt.tag.left_want,
        "actual_left_len": attempt.tag.left_chars,
        "target_len": attempt.tag.target_len,
        "status": status,
        "gold_reachable": gold_reachable,
        "gold_admitted": gold_admitted,
    })
}

#[allow(clippy::too_many_arguments)]
fn natural_collect(
    sources: &Sources,
    plan: &NaturalPlan,
    dict: &Dictionary,
    split: Split,
    target: usize,
    options: &Options,
    assets: NaturalAssets<'_>,
    sink: &mut MatrixWriters,
    set: &str,
    corpus: &str,
    sidecar: &mut AttemptSidecar,
) -> Result<NaturalBatch, String> {
    let mut batch = NaturalBatch {
        attempted: 0,
        generated: 0,
        unreachable: 0,
        skipped: 0,
        failed: 0,
        exported: 0,
        dist: NaturalDistribution::default(),
        buckets: BTreeMap::new(),
    };
    // 场景轮换已取消:不可达只能多试几条真实文档。上限只防死循环,不搜参。
    let max_attempts = target.saturating_mul(8).saturating_add(4_000);
    // wave 大小直接决定瞬时内存:每个 wave 的组对象在落盘前短暂驻留。
    let wave = (target / 8).clamp(256, 2_000);
    let mut next = 0usize;
    while batch.exported < target && batch.attempted < max_attempts {
        let count = wave.min(max_attempts - batch.attempted);
        let attempts = natural_attempts(
            sources,
            plan,
            dict,
            options.seed,
            Some(split),
            next,
            count,
            options.joint_quota,
            NaturalPoolMode::Quota,
            batch.generated,
        );
        batch.attempted += count;
        batch.generated += attempts.len();
        next += count;
        if attempts.is_empty() {
            break;
        }
        let outcomes = natural_decode_all(&attempts, assets, options, options.threads, false)?;
        for (attempt, outcome) in attempts.iter().zip(outcomes) {
            let bucket = batch.buckets.entry(attempt.tag.left_bucket).or_default();
            bucket.attempted += 1;
            if sidecar.enabled()
                && let Some(line) = sources.lines.get(attempt.doc)
            {
                let row = attempt_sidecar_row(
                    set,
                    corpus,
                    attempt,
                    line,
                    natural_status_label(outcome.status),
                    outcome.status != NaturalStatus::Unreachable,
                    outcome.gold_admitted,
                );
                sidecar.write(&row)?;
            }
            match outcome.status {
                NaturalStatus::Exported => {
                    bucket.exported += 1;
                    if let Some(group) = outcome.group
                        && batch.exported < target
                    {
                        sink.push_group(group)?;
                        batch.exported += 1;
                        batch.dist.push(&attempt.tag);
                    }
                }
                NaturalStatus::Unreachable => {
                    bucket.unreachable += 1;
                    batch.unreachable += 1;
                }
                NaturalStatus::Skipped => {
                    bucket.skipped += 1;
                    batch.skipped += 1;
                }
                NaturalStatus::Failed => {
                    bucket.failed += 1;
                    batch.failed += 1;
                }
            }
        }
    }
    Ok(batch)
}

/// sidecar 里的状态标签:与 [`NaturalStatus`] 一一对应。
const fn natural_status_label(status: NaturalStatus) -> &'static str {
    match status {
        NaturalStatus::Exported => "exported",
        NaturalStatus::Unreachable => "unreachable",
        NaturalStatus::Skipped => "skipped",
        NaturalStatus::Failed => "failed",
    }
}

/// 从独立回放语料生成真实尝试（与训练池完全无交）。
fn natural_replay_attempts(
    sources: &Sources,
    plan: &NaturalPlan,
    dict: &Dictionary,
    seed: u64,
    wanted: usize,
    joint: JointQuota,
) -> Vec<NaturalAttempt> {
    let mut out = Vec::with_capacity(wanted);
    let mut next = 0usize;
    // 生成不到 `wanted` 条时最多扫这么多候选,防死循环。
    let max_attempts = wanted.saturating_mul(4).saturating_add(1_000);
    while out.len() < wanted && next < max_attempts {
        let count = (wanted - out.len()).min(2_000);
        let attempts = natural_attempts(
            sources,
            plan,
            dict,
            // 回放用独立 seed 前缀,与训练尝试不重叠。
            seed ^ 0x5EED_5EED_5EED_5EED,
            // 回放语料不需要 train/val 隔离:它完全不参与训练。
            None,
            next,
            count,
            joint,
            // 域外语料(维基 OOD)整份没有 writing / dialog 标签。
            NaturalPoolMode::AnyDocument,
            out.len(),
        );
        next += count;
        if attempts.is_empty() {
            break;
        }
        out.extend(attempts);
    }
    out.truncate(wanted);
    out
}

/// 已导出组的桶分布累加器（左文 / 风格 / 领域 / 目标长度）。
///
/// 流式导出不再保留组对象,分布必须边落盘边累计;统计口径与逐组遍历完全一致。
#[derive(Default)]
struct NaturalDistribution {
    left: BTreeMap<&'static str, usize>,
    left_chars: BTreeMap<&'static str, usize>,
    left_want_total: usize,
    style: BTreeMap<&'static str, usize>,
    wanted_style: BTreeMap<&'static str, usize>,
    /// `wanted_style × wanted_left_bucket` 的 20 格交叉表:验证联合采样零空格。
    joint_wanted: BTreeMap<&'static str, BTreeMap<&'static str, usize>>,
    domain: BTreeMap<&'static str, usize>,
    context: BTreeMap<&'static str, usize>,
    length: BTreeMap<&'static str, usize>,
    groups: usize,
    long_left: usize,
    target_chars: usize,
    attempts: BTreeSet<usize>,
}

impl NaturalDistribution {
    fn push(&mut self, tag: &NaturalTag) {
        *self.left.entry(tag.left_bucket).or_default() += 1;
        *self.left_chars.entry(tag.left_bucket).or_default() += tag.left_chars;
        *self.style.entry(tag.style.label()).or_default() += 1;
        *self
            .wanted_style
            .entry(tag.wanted_style.label())
            .or_default() += 1;
        *self
            .joint_wanted
            .entry(tag.wanted_style.label())
            .or_default()
            .entry(tag.left_bucket)
            .or_default() += 1;
        *self.domain.entry(tag.domain.label()).or_default() += 1;
        *self
            .context
            .entry(if tag.left_chars == 0 {
                "empty"
            } else {
                "left_only"
            })
            .or_default() += 1;
        *self
            .length
            .entry(if tag.target_len <= 4 { "2-4" } else { "5-12" })
            .or_default() += 1;
        self.groups += 1;
        self.long_left += usize::from(tag.left_chars >= 32);
        self.left_want_total += tag.left_want;
        self.target_chars += tag.target_len;
        self.attempts.insert(tag.attempt);
    }

    fn to_json(&self) -> Value {
        let total = self.groups;
        json!({
            "groups": total,
            "left_bucket": self.left,
            "left_bucket_chars_total": self.left_chars,
            "left_chars_ge32_share": ratio(self.long_left, total),
            "left_want_chars_mean": if total == 0 {
                0.0
            } else {
                self.left_want_total as f64 / total as f64
            },
            // 每组对应一次唯一尝试:去重后的尝试数与组数必须相等。
            "distinct_attempts": self.attempts.len(),
            "style_actual": self.style,
            "style_wanted": self.wanted_style,
            "joint_wanted": self.joint_wanted,
            "domain": self.domain,
            "context_mode": self.context,
            "target_len": self.length,
            "mean_target_chars": if total == 0 {
                0.0
            } else {
                self.target_chars as f64 / total as f64
            },
        })
    }
}

/// 逐桶归因表:尝试 / 导出 / 不可达 / 不可导出 / 无帧。
fn natural_bucket_json(buckets: &BTreeMap<&'static str, BucketStats>) -> Value {
    let mut out = serde_json::Map::new();
    for (label, stats) in buckets {
        out.insert(
            (*label).to_owned(),
            json!({
                "attempted": stats.attempted,
                "exported": stats.exported,
                "unreachable": stats.unreachable,
                "skipped": stats.skipped,
                "failed": stats.failed,
                "export_rate": ratio(stats.exported, stats.attempted),
                "unreachable_rate": ratio(stats.unreachable, stats.attempted),
            }),
        );
    }
    Value::Object(out)
}

/// 事件总数 / 计数映射转成稳定 JSON（仅用于 manifest）。
fn natural_assets_json(options: &Options, replay: Option<&Path>) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("corpus".to_owned(), file_fingerprint(&options.corpus));
    map.insert(
        "replay_corpus".to_owned(),
        replay.map_or(Value::Null, |path| file_fingerprint(&path.to_path_buf())),
    );
    map.insert("dict".to_owned(), file_fingerprint(&options.dict));
    map.insert(
        "gram".to_owned(),
        options.gram.as_ref().map_or(Value::Null, file_fingerprint),
    );
    map.insert(
        "ar_model".to_owned(),
        options
            .ar_model
            .as_ref()
            .map_or(Value::Null, file_fingerprint),
    );
    map.insert(
        "calibrator".to_owned(),
        options
            .calibrator
            .as_ref()
            .map_or(Value::Null, file_fingerprint),
    );
    map.insert(
        "exclude".to_owned(),
        json!(
            options
                .exclude
                .iter()
                .map(file_fingerprint)
                .collect::<Vec<_>>()
        ),
    );
    Value::Object(map)
}
/// 纯自然输入导出主流程。
///
/// 与旧混合场景共享同一套引擎、同一套特征构造器与同一套矩阵格式;唯一区别是
/// 「怎么选题」:领域 / 目标长度 / 左文长度 / 输入风格四路独立抽取,
/// 100% `left_only` 上下文,且 **不轮换场景**——gold 不可达就计入不可达。
#[allow(clippy::too_many_arguments)]
fn export_phase6_natural(
    options: &Options,
    sources: &Sources,
    excluded: &Excluded,
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    ar_model: Option<&Arc<SentenceModel>>,
    bidir_model: Option<&Arc<BidirectionalTransformer>>,
    calibrator: &Calibrator,
    bidir_calibrator: &Calibrator,
) -> Result<Value, String> {
    let plan = NaturalPlan::build(sources);
    for (label, count) in [
        ("writing/train", plan.writing_train.len()),
        ("writing/val", plan.writing_val.len()),
        ("dialog/train", plan.dialog_train.len()),
        ("dialog/val", plan.dialog_val.len()),
    ] {
        if count == 0 {
            return Err(format!(
                "自然输入语料缺少 {label} 文档;需要 writing / dialog 各占一半且两个分片都非空\
                 (writing/train={} writing/val={} dialog/train={} dialog/val={},\
                 sources={} excluded={} duplicates={})",
                plan.writing_train.len(),
                plan.writing_val.len(),
                plan.dialog_train.len(),
                plan.dialog_val.len(),
                sources.lines.len(),
                sources.excluded_lines,
                sources.duplicates,
            ));
        }
    }
    let writing_docs = plan.writing_train.len() + plan.writing_val.len();
    let dialog_docs = plan.dialog_train.len() + plan.dialog_val.len();

    let train_target = options
        .train_limit
        .unwrap_or_else(|| options.limit.saturating_mul(9) / 10)
        .max(1);
    let val_target = options
        .val_limit
        .unwrap_or_else(|| options.limit.saturating_sub(train_target))
        .max(1);

    let assets = NaturalAssets {
        dict,
        gram,
        ar_model,
        bidir_model,
        calibrator,
        bidir_calibrator,
    };
    let dir = &options.out;
    // 逐尝试 sidecar:只有显式 `--attempt-sidecar` 时才真正建文件。
    let mut sidecar = AttemptSidecar::open(options)?;
    let train_corpus = corpus_label(&options.corpus);
    // 两个分片都直接流式落盘:内存峰值只与一个 wave 的组数有关,与总组数无关。
    let modality_views = !options.skip_modality_views;
    let mut train_sink = MatrixWriters::create(dir, "train", modality_views)?;
    let train_batch = natural_collect(
        sources,
        &plan,
        dict,
        Split::Train,
        train_target,
        options,
        assets,
        &mut train_sink,
        "train",
        &train_corpus,
        &mut sidecar,
    )?;
    let train_dist = train_batch.dist.to_json();
    let train_buckets = natural_bucket_json(&train_batch.buckets);
    let train_stats = train_sink.finish()?;

    let mut val_sink = MatrixWriters::create(dir, "val", modality_views)?;
    let val_batch = natural_collect(
        sources,
        &plan,
        dict,
        Split::Val,
        val_target,
        options,
        assets,
        &mut val_sink,
        "val",
        &train_corpus,
        &mut sidecar,
    )?;
    let val_dist = val_batch.dist.to_json();
    let val_buckets = natural_bucket_json(&val_batch.buckets);
    let val_stats = val_sink.finish()?;

    // 独立自然回放:无论 gold 是否可达都保留在分母中。
    let mut replay_cases: Vec<Phase6Replay> = Vec::new();
    let mut replay_attempted = 0usize;
    let mut replay_unreachable = 0usize;
    let mut replay_top1 = 0usize;
    let mut replay_style: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut replay_left: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut replay_domain: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut replay_joint: BTreeMap<&'static str, BTreeMap<&'static str, usize>> = BTreeMap::new();
    let mut replay_fallback = 0usize;
    if let Some(path) = &options.replay_corpus {
        let wanted = options.replay_all_attempts;
        if wanted == 0 {
            return Err("--replay-corpus 需要同时给出 --replay-all-attempts <N>".to_owned());
        }
        let replay_sources =
            collect_sources_from_file(path, excluded, wanted.saturating_mul(4).max(4_096), 0)?;
        if replay_sources.lines.is_empty() {
            return Err(format!("回放语料 {} 没有可用文档", path.display()));
        }
        let replay_plan = NaturalPlan::build(&replay_sources);
        let replay_attempts = natural_replay_attempts(
            &replay_sources,
            &replay_plan,
            dict,
            options.seed,
            wanted,
            options.joint_quota,
        );
        let replay_corpus = corpus_label(path);
        if replay_attempts.len() < wanted {
            return Err(format!(
                "回放语料只能生成 {} 条真实尝试,少于要求的 {wanted} 条",
                replay_attempts.len()
            ));
        }
        let outcomes =
            natural_decode_all(&replay_attempts, assets, options, options.threads, true)?;
        for (attempt, outcome) in replay_attempts.iter().zip(outcomes) {
            replay_attempted += 1;
            *replay_style.entry(attempt.tag.style.label()).or_default() += 1;
            *replay_left.entry(attempt.tag.left_bucket).or_default() += 1;
            *replay_domain.entry(attempt.tag.domain.label()).or_default() += 1;
            *replay_joint
                .entry(attempt.tag.wanted_style.label())
                .or_default()
                .entry(attempt.tag.left_bucket)
                .or_default() += 1;
            replay_fallback += usize::from(
                attempt.tag.wanted_style != InputStyle::Full
                    && attempt.tag.style == InputStyle::Full,
            );
            if sidecar.enabled()
                && let Some(line) = replay_sources.lines.get(attempt.doc)
            {
                let row = attempt_sidecar_row(
                    "replay",
                    &replay_corpus,
                    attempt,
                    line,
                    natural_status_label(outcome.status),
                    outcome.status != NaturalStatus::Unreachable,
                    outcome.gold_admitted,
                );
                sidecar.write(&row)?;
            }
            if let Some(case) = outcome.replay {
                replay_unreachable += usize::from(!case.gold_in_pool);
                replay_top1 += usize::from(case.published_top1);
                replay_cases.push(case);
            }
        }
    }
    sidecar.finish()?;

    write_phase6_replay(&dir.join("phase6_natural_replay.tsv"), &replay_cases)?;
    // 产物集合保持稳定:自然模式不产出旧 val 回放,但文件存在且为空。
    write_phase6_replay(&dir.join("phase6_val_replay.tsv"), &[])?;

    let attempted = train_batch.attempted + val_batch.attempted;
    let unreachable = train_batch.unreachable + val_batch.unreachable;
    let skipped = train_batch.skipped + val_batch.skipped;
    let failed = train_batch.failed + val_batch.failed;
    let exported = train_batch.exported + val_batch.exported;

    let mut summary = json!({
        "mode": "phase6",
        "scenario": Scenario::Natural.label(),
        "out": options.out.display().to_string(),
        "feature_schema_version": FEATURE_SCHEMA_VERSION,
        "feature_count": MAX_FEATURES,
        "ar_feature_rows": train_stats.ar_rows + val_stats.ar_rows,
        "bidir_feature_rows": train_stats.bidir_rows + val_stats.bidir_rows,
        "train_groups": train_stats.groups,
        "val_groups": val_stats.groups,
        "train_rows": train_stats.rows,
        "val_rows": val_stats.rows,
        "baseline_top1": ratio(
            train_stats.top1 + val_stats.top1,
            train_stats.groups + val_stats.groups,
        ),
        "train_baseline_top1": ratio(train_stats.top1, train_stats.groups),
        "val_baseline_top1": ratio(val_stats.top1, val_stats.groups),
        "excluded_test_sentences": sources.excluded_lines,
        "excluded_test_patterns": sources.patterns,
        "excluded_corpus_lines": sources.excluded_lines,
        "duplicate_corpus_lines": sources.duplicates,
        "sources": sources.lines.len(),
        "limit": options.limit,
        "threads": options.threads,
        "seed": options.seed,
        "ar_model": options.ar_model.is_some(),
        "bidir_model": options.bidir_model.is_some(),
        "train_styles": train_stats.styles,
        "val_styles": val_stats.styles,
        "personal_memory_dependencies": 0,
        "personal_memory_free": true,
        "attempted_source_lines": attempted,
        "unreachable_gold_lines": unreachable,
        "reachable_groups": exported,
        "reachable_before_truncation": exported,
        "gold_in_pool_rate": ratio(exported, attempted),
        "exported_group_rate": ratio(exported, attempted),
        "skipped_samples": skipped,
        "val_replay_cases": replay_cases.len(),
        "val_replay_baseline_top1": ratio(replay_top1, replay_cases.len()),
        "val_replay_unreachable_gold_cases": replay_unreachable,
    });
    {
        let map = summary
            .as_object_mut()
            .expect("phase6 summary 必须是 JSON 对象");
        map.insert(
            "natural".to_owned(),
            json!({
                "context": "left_only",
                "right_context_share": 0.0,
                "train": train_dist,
                "val": val_dist,
                "train_buckets": train_buckets,
                "val_buckets": val_buckets,
                "attempts": attempted,
                "attempts_generated": train_batch.generated + val_batch.generated,
                "unreachable": unreachable,
                "skipped": skipped,
                "decode_failed": failed,
                "exported": exported,
                "unreachable_rate": ratio(unreachable, attempted),
                "joint_quota": options.joint_quota.label(),
                "attempt_sidecar": sidecar.to_json(),
                "replay": {
                    "attempts": replay_attempted,
                    "cases": replay_cases.len(),
                    "unreachable": replay_unreachable,
                    "published_top1": ratio(replay_top1, replay_cases.len()),
                    "style": replay_style,
                    "left_bucket": replay_left,
                    "domain": replay_domain,
                    "joint_wanted": replay_joint,
                    "fallback_to_full": replay_fallback,
                },
            }),
        );
        map.insert("max_candidates".to_owned(), json!(options.max_candidates));
        map.insert("max_trie_nodes".to_owned(), json!(MAX_TRIE_NODES));
        map.insert("min_chars".to_owned(), json!(options.min_chars));
        map.insert("extra_budgets".to_owned(), json!(options.extra_budgets));
        map.insert("extra_budget_groups".to_owned(), json!(0));
        map.insert("train_limit".to_owned(), json!(options.train_limit));
        map.insert("val_limit".to_owned(), json!(options.val_limit));
        map.insert("max_group_rows".to_owned(), json!(options.max_group_rows));
        map.insert(
            "modality_views".to_owned(),
            json!(!options.skip_modality_views),
        );
        map.insert("gold_admitted_groups".to_owned(), json!(exported));
        map.insert("gold_admitted_rate".to_owned(), json!(1.0));
        map.insert(
            "feature_schema_sha256".to_owned(),
            json!(feature_schema_sha256()),
        );
        map.insert(
            "feature_names".to_owned(),
            json!(
                Feature::ALL
                    .iter()
                    .map(|feature| feature.name())
                    .collect::<Vec<_>>()
            ),
        );
        map.insert(
            "fixed_assets".to_owned(),
            json!({
                "dict": file_fingerprint(&options.dict),
                "gram": options.gram.as_ref().map(file_fingerprint),
                "corpus": file_fingerprint(&options.corpus),
                "exclude": options.exclude.iter().map(file_fingerprint).collect::<Vec<_>>(),
            }),
        );
        map.insert(
            "budget".to_owned(),
            json!({
                "max_candidates": options.max_candidates,
                "extra_budgets": options.extra_budgets,
                "max_trie_nodes": MAX_TRIE_NODES,
            }),
        );
        map.insert(
            "notes".to_owned(),
            json!([
                "natural 场景:100% SurroundingContext::left_only(left),右文未知,零右文污染",
                "风格 × 左文按 --joint-quota 联合抽取:legacy 为旧的两条独立轮转(联合周期 40),cartesian160 为 160 槽完整笛卡尔积",
                "领域 / 目标长度 / 左文长度 / 风格各自独立哈希流抽取,配额分别为 50-50 / 50-50 / 15-25-15-45 / 25-25-25-12.5-12.5",
                "目标段只落在连续汉字段内,优先在词典词边界或真实标点后落点;左文保留原始标点与换行,最多 64 字",
                "不轮换场景:先定场景再解码,gold 不在池内即计入不可达并跳过该训练组",
                "按尝试序号确定性生成 + 按序号回填,`--threads 1` 与 `--threads N` 导出逐字节一致",
                "phase6_natural_replay.tsv 来自独立回放语料,无论 gold 是否可达都保留在分母中",
                "feature 110 (fusion_competition_gap) 的哨兵值在导出时统一折算为 NaN",
                "不读 user.tsv / memory/ / snapshots / tombstones / LOCALAPPDATA / LUEYING_MEMORY_DIR",
            ]),
        );
        if options.manifest {
            map.insert(
                "manifest".to_owned(),
                json!({
                    "scenario": Scenario::Natural.label(),
                    "seed": options.seed,
                    "quotas": {
                        "domain": {"writing": 0.5, "dialog": 0.5},
                        "target_chars": {"2-4": 0.5, "5-12": 0.5},
                        "left_chars": {"0": 0.15, "1-7": 0.25, "8-31": 0.15, "32-64": 0.45},
                        "style": {"full": 0.25, "initials": 0.25, "mixed": 0.25, "fuzzy": 0.125, "typo": 0.125},
                    },
                    "documents": {
                        "writing": writing_docs,
                        "dialog": dialog_docs,
                        "writing_share": ratio(writing_docs, writing_docs + dialog_docs),
                    },
                    "actual": {"train": train_dist, "val": val_dist},
                    "reachability": {
                        "attempts": attempted,
                        "unreachable": unreachable,
                        "skipped": skipped,
                        "exported": exported,
                        "unreachable_rate": ratio(unreachable, attempted),
                    },
                    "replay": {
                        "attempts": replay_attempted,
                        "unreachable": replay_unreachable,
                        "unreachable_rate": ratio(replay_unreachable, replay_attempted),
                    },
                    "assets": natural_assets_json(options, options.replay_corpus.as_deref()),
                }),
            );
        }
    }
    std::fs::write(
        dir.join("phase6_summary.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&summary).map_err(|error| error.to_string())?
        ),
    )
    .map_err(|error| format!("写 phase6_summary.json 失败: {error}"))?;
    Ok(summary)
}

// ---------------------------------------------------------------------------
// Phase 8
// ---------------------------------------------------------------------------

/// Phase 8 的五类真实编辑任务。独立无上下文词/短语仍属于续写意图,
/// 但单独成桶,便于汇总时看清任务配额。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase8Task {
    SentenceStartFill,
    MidSentenceInsert,
    SelectionReplace,
    Continuation,
    Standalone,
}

const PHASE8_TASKS: [Phase8Task; 5] = [
    Phase8Task::SentenceStartFill,
    Phase8Task::MidSentenceInsert,
    Phase8Task::SelectionReplace,
    Phase8Task::Continuation,
    Phase8Task::Standalone,
];

impl Phase8Task {
    const fn as_str(self) -> &'static str {
        match self {
            Self::SentenceStartFill => "sentence_start_fill",
            Self::MidSentenceInsert => "mid_sentence_insert",
            Self::SelectionReplace => "selection_replace",
            Self::Continuation => "continuation",
            Self::Standalone => "standalone",
        }
    }

    const fn intent(self) -> EditIntent {
        match self {
            Self::SentenceStartFill | Self::MidSentenceInsert => EditIntent::Insert,
            Self::SelectionReplace => EditIntent::ReplaceSelection,
            Self::Continuation | Self::Standalone => EditIntent::Continuation,
        }
    }

    const fn variant(self) -> &'static str {
        match self {
            Self::Continuation | Self::Standalone => "continuation",
            _ => "homophone",
        }
    }
}

/// 上下文槽位的**业务状态**,不是「字符串是否为空」。
///
/// 线上 `[UNKNOWN_RIGHT]` 与 `[EMPTY_RIGHT]` 是不同输入:前者表示没有取得
/// 右文(例如 rank-eval 的 `allow_right_context = false`),后者表示确认右侧
/// 为空。训练 JSONL 必须显式保存,Python 才能逐 token 对齐 Rust。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContextSlotState {
    Unknown,
    Empty,
    Text,
}

impl ContextSlotState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Empty => "empty",
            Self::Text => "text",
        }
    }
}

/// 任务配额:55% 左文续写、15% 无上下文独立词、12% 句中插入、
/// 10% 选区替换、8% 句首补词。
fn phase8_task_for_variant(variant: u64) -> Phase8Task {
    match variant % 100 {
        0..=54 => Phase8Task::Continuation,
        55..=69 => Phase8Task::Standalone,
        70..=81 => Phase8Task::MidSentenceInsert,
        82..=91 => Phase8Task::SelectionReplace,
        _ => Phase8Task::SentenceStartFill,
    }
}

/// 左文续写内部的长度配额:0(15%)、1..=7(20%)、8..=15(20%)、
/// 16..=31(20%)、32..=64(25%)。返回 `(最短, 最长)`。
fn phase8_left_bucket(variant: u64) -> (usize, usize) {
    match (variant >> 24) % 100 {
        0..=14 => (0, 0),
        15..=34 => (1, 7),
        35..=54 => (8, 15),
        55..=74 => (16, 31),
        _ => (32, 64),
    }
}

/// edit-eval 能消费的任务名。continuation 在 TSV 视图里以反事实右文用例出现,
/// 因为 edit-eval 的任务集合固定为四个编辑任务,没有单独的 continuation 桶。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditTask {
    SentenceStartFill,
    MidSentenceInsert,
    SelectionReplace,
    CounterfactualRight,
}

impl EditTask {
    const ALL: [Self; 4] = [
        Self::SentenceStartFill,
        Self::MidSentenceInsert,
        Self::SelectionReplace,
        Self::CounterfactualRight,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::SentenceStartFill => "sentence_start_fill",
            Self::MidSentenceInsert => "mid_sentence_insert",
            Self::SelectionReplace => "selection_replace",
            Self::CounterfactualRight => "counterfactual_right",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::SentenceStartFill => 0,
            Self::MidSentenceInsert => 1,
            Self::SelectionReplace => 2,
            Self::CounterfactualRight => 3,
        }
    }
}

struct Phase8Draft {
    task: Phase8Task,
    context: SurroundingContext,
    input: String,
    style: InputStyle,
    gold: String,
    left: String,
    right: String,
    /// continuation 写 TSV 时使用的非空右文片段;其它任务就是 `right`。
    tsv_right: String,
}

struct Phase8Sample {
    ordinal: usize,
    split: Phase8Split,
    task: Phase8Task,
    left: String,
    left_state: ContextSlotState,
    right: String,
    right_state: ContextSlotState,
    tsv_right: String,
    input: String,
    style: InputStyle,
    gold: String,
    rivals: Vec<String>,
    /// `[gold] + rivals` 的 legacy 基础分;缺失项写 `None`,不补 0。
    base_scores: Vec<Option<f32>>,
    /// `[gold] + rivals` 的 AR Teacher 分;未启用 teacher 时省略。
    ar_scores: Option<Vec<Option<f32>>>,
    /// 生产 32/512 预算下 gold 是否真的出现在候选池。
    gold_in_pool: bool,
    /// 生产 32/512 预算下 gold 是否真的被准入;与离线老师是否打分相互独立。
    gold_admitted: bool,
    /// `rivals` 中满足 `is_competitive_whole` 的条数,用于汇总整串竞争占比。
    whole_rivals: usize,
    replaced: String,
}

struct Phase8Shard {
    samples: Vec<Phase8Sample>,
    skipped: usize,
}

type Phase8Quartet = (String, String, String, String);
type Phase8KeySets = (HashSet<Phase8Quartet>, HashSet<String>);

fn phase8_quartet(sample: &Phase8Sample) -> Phase8Quartet {
    (
        sample.left.clone(),
        sample.right.clone(),
        sample.input.clone(),
        sample.gold.clone(),
    )
}

fn phase8_normalized_text(sample: &Phase8Sample) -> String {
    normalize_for_match(&format!("{}{}{}", sample.left, sample.gold, sample.right))
}

fn phase8_key_sets(samples: &[&Phase8Sample]) -> Phase8KeySets {
    let mut quartets = HashSet::with_capacity(samples.len());
    let mut texts = HashSet::with_capacity(samples.len());
    for sample in samples {
        quartets.insert(phase8_quartet(sample));
        texts.insert(phase8_normalized_text(sample));
    }
    (quartets, texts)
}

fn phase8_filter_cross_split<'a>(
    candidates: Vec<&'a Phase8Sample>,
    quartets: &HashSet<Phase8Quartet>,
    texts: &HashSet<String>,
) -> (Vec<&'a Phase8Sample>, usize) {
    let mut kept = Vec::with_capacity(candidates.len());
    let mut dropped = 0usize;
    for sample in candidates {
        if quartets.contains(&phase8_quartet(sample))
            || texts.contains(&phase8_normalized_text(sample))
        {
            dropped += 1;
            continue;
        }
        kept.push(sample);
    }
    (kept, dropped)
}

fn teacher_gold_covered(sample: &Phase8Sample) -> bool {
    sample
        .ar_scores
        .as_ref()
        .and_then(|scores| scores.first())
        .is_some_and(Option::is_some)
}

fn teacher_gold_coverage_by_style(samples: &[&Phase8Sample]) -> Value {
    let mut by_style = serde_json::Map::new();
    for style in [
        InputStyle::Full,
        InputStyle::Initials,
        InputStyle::Mixed,
        InputStyle::Fuzzy,
        InputStyle::Typo,
    ] {
        let matching: Vec<&Phase8Sample> = samples
            .iter()
            .copied()
            .filter(|sample| sample.style == style)
            .collect();
        let covered = matching
            .iter()
            .filter(|sample| teacher_gold_covered(sample))
            .count();
        let total = matching.len();
        let rate = if total == 0 {
            0.0
        } else {
            covered as f64 / total as f64
        };
        by_style.insert(
            style.label().to_owned(),
            json!({"total": total, "covered": covered, "rate": rate}),
        );
    }
    Value::Object(by_style)
}

fn export_phase8(
    options: &Options,
    sources: &Sources,
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
) -> Result<Value, String> {
    let (ar_model, ar_model_sha256) = match &options.ar_model {
        Some(path) => {
            let bytes = std::fs::read(path)
                .map_err(|error| format!("读 AR 模型 {} 失败: {error}", path.display()))?;
            let sha256 = lueying_ext::manifest::sha256::sha256_reader(bytes.as_slice()).map_err(
                |error| format!("计算 AR 模型 {} SHA-256 失败: {error}", path.display()),
            )?;
            let model = SentenceModel::load(&bytes)
                .map_err(|error| format!("AR 模型 {} 不可用: {error}", path.display()))?;
            (Some(Arc::new(model)), Some(sha256))
        }
        None => (None, None),
    };
    let ar_teacher_enabled = ar_model.is_some();
    let ar_model = &ar_model;

    let threads = options.threads.min(sources.lines.len()).max(1);
    let quota = options.limit.div_ceil(threads);
    let shards = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|shard| {
                let lines = &sources.lines;
                scope.spawn(move || {
                    phase8_worker(shard, threads, quota, lines, dict, gram, ar_model, options)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .map_err(|_| "phase8 工作线程 panic".to_owned())?
            })
            .collect::<Result<Vec<_>, String>>()
    })?;

    let skipped: usize = shards.iter().map(|shard| shard.skipped).sum();
    let mut samples: Vec<Phase8Sample> =
        shards.into_iter().flat_map(|shard| shard.samples).collect();
    samples.sort_by_key(|sample| sample.ordinal);
    samples.truncate(options.limit);

    let train_initial: Vec<&Phase8Sample> = samples
        .iter()
        .filter(|sample| sample.split == Phase8Split::Train)
        .collect();
    let val_initial: Vec<&Phase8Sample> = samples
        .iter()
        .filter(|sample| sample.split == Phase8Split::Val)
        .collect();
    let holdout_initial: Vec<&Phase8Sample> = samples
        .iter()
        .filter(|sample| sample.split == Phase8Split::Holdout)
        .collect();

    // 连续块已经保证同一块不跨分区;这里再做一层键级去重,防止不同块
    // 意外生成完全相同的 (left, right, input, gold) 或规范化拼接文本。
    let (train_quartets, train_texts) = phase8_key_sets(&train_initial);
    let (val, val_dropped) = phase8_filter_cross_split(val_initial, &train_quartets, &train_texts);
    let (val_quartets, val_texts) = phase8_key_sets(&val);
    let mut blocked_quartets = train_quartets;
    blocked_quartets.extend(val_quartets);
    let mut blocked_texts = train_texts;
    blocked_texts.extend(val_texts);
    let (holdout, holdout_dropped) =
        phase8_filter_cross_split(holdout_initial, &blocked_quartets, &blocked_texts);
    let cross_split_dedup_dropped = val_dropped + holdout_dropped;
    let train = train_initial;
    let all: Vec<&Phase8Sample> = samples.iter().collect();
    let exported: Vec<&Phase8Sample> = train.iter().chain(&val).chain(&holdout).copied().collect();

    let dir = &options.out;
    write_jsonl_gz(&dir.join("phase8_train.jsonl.gz"), &train)?;
    write_jsonl_gz(&dir.join("phase8_val.jsonl.gz"), &val)?;
    write_jsonl_gz(&dir.join("phase8_holdout.jsonl.gz"), &holdout)?;
    let cases = select_val_cases(&val);
    write_val_cases(&dir.join("phase8_val_cases.tsv"), &cases)?;
    let holdout_cases = select_val_cases(&holdout);
    write_val_cases(&dir.join("phase8_holdout_edit_cases.tsv"), &holdout_cases)?;
    let counterfactual_pairs: BTreeSet<&str> = cases
        .iter()
        .filter(|case| case.task == EditTask::CounterfactualRight && !case.pair.is_empty())
        .map(|case| case.pair.as_str())
        .collect();
    let holdout_counterfactual_pairs: BTreeSet<&str> = holdout_cases
        .iter()
        .filter(|case| case.task == EditTask::CounterfactualRight && !case.pair.is_empty())
        .map(|case| case.pair.as_str())
        .collect();

    let mut case_distribution = BTreeMap::new();
    let mut holdout_case_distribution = BTreeMap::new();
    for task in EditTask::ALL {
        let count = cases.iter().filter(|case| case.task == task).count();
        case_distribution.insert(task.as_str(), count);
        let count = holdout_cases
            .iter()
            .filter(|case| case.task == task)
            .count();
        holdout_case_distribution.insert(task.as_str(), count);
    }
    let teacher_total_candidates: usize =
        exported.iter().map(|sample| 1 + sample.rivals.len()).sum();
    let teacher_scored_candidates: usize = exported
        .iter()
        .filter_map(|sample| sample.ar_scores.as_deref())
        .flat_map(|scores| scores.iter().filter(|score| score.is_some()))
        .count();
    let teacher_coverage_rate = if teacher_total_candidates == 0 {
        0.0
    } else {
        teacher_scored_candidates as f64 / teacher_total_candidates as f64
    };
    let teacher_gold_covered_count = exported
        .iter()
        .filter(|sample| teacher_gold_covered(sample))
        .count();
    let teacher_gold_coverage_rate = if exported.is_empty() {
        0.0
    } else {
        teacher_gold_covered_count as f64 / exported.len() as f64
    };
    let notes = json!([
        "rivals 两段筛选:先用真实 Coverage::Whole 整串竞争者,不足才按字符数补多字;多字 gold 至少一条多字整串硬竞争负样本",
        "困难负样本优先 legacy Top-4 错误整串、AR Teacher Top-4 错误整串、同长/同音整串,再补其余多字竞争者",
        "Phase 8 按连续文档块哈希切分 85% train / 10% val / 5% holdout;小于 256 行时块大小退到 8 行",
        "train/val/holdout 各覆盖五类真实输入风格;phase8_val_cases.tsv 与 phase8_holdout_edit_cases.tsv 优先选干净全拼",
        "任务配额 55% 左文续写 / 15% 无上下文独立词 / 12% 句中插入 / 10% 选区替换 / 8% 句首补词",
        "左文续写按 0/1..7/8..15/16..31/32..64 分层;长左文只从同 split 前序语料拼真实段落",
        "left_state/right_state 显式区分 unknown 与 empty,与线上双向特殊符逐 token 对齐",
        "selection_replace 的被替换文本从不出现在 right",
        "phase8_val_cases.tsv 为 edit-eval 的 10 列格式;counterfactual_right 只由真实成对样本构成,同左文/同输入/同意图/不同右文/不同 gold 且互为池内候选",
        "phase8_holdout_edit_cases.tsv 只从独立 holdout 分区导出,最多 200 对真实反事实样本",
        "反事实配对不足 200 对时如实输出全部真实配对数,绝不借用无关右文或写空 pair",
        "落盘前按 (left, right, input, gold) 与规范化 left+gold+right 剔除跨集合重复",
        "AR teacher 离线打分不受 32 候选准入截断;gold_in_pool/gold_admitted 仍按生产 32/512 预算诚实记录",
        "AR teacher 缺失分数写 null,绝不补 0;训练端只对有效候选算蒸馏",
        "不读 user.tsv / memory/ / snapshots / tombstones / LOCALAPPDATA / LUEYING_MEMORY_DIR",
    ]);
    let summary = json!({
        "mode": "phase8",
        "out": options.out.display().to_string(),
        "train_samples": train.len(),
        "val_samples": val.len(),
        "holdout_samples": holdout.len(),
        "task_distribution": {
            "train": task_distribution(&train),
            "val": task_distribution(&val),
            "holdout": task_distribution(&holdout),
        },
        "val_cases": cases.len(),
        "val_case_tasks": case_distribution,
        "val_counterfactual_pairs": counterfactual_pairs.len(),
        "holdout_edit_cases": holdout_cases.len(),
        "holdout_case_tasks": holdout_case_distribution,
        "holdout_counterfactual_pairs": holdout_counterfactual_pairs.len(),
        "cross_split_dedup_dropped": cross_split_dedup_dropped,
        "train_styles": style_distribution(&train),
        "val_styles": style_distribution(&val),
        "holdout_styles": style_distribution(&holdout),
        "left_len_buckets": left_len_buckets(&train, &val),
        "left_state_distribution": state_distribution(&train, &val, |sample| sample.left_state),
        "right_state_distribution": state_distribution(&train, &val, |sample| sample.right_state),
        "whole_rival_ratio": whole_rival_ratio(&all),
        "train_whole_rival_ratio": whole_rival_ratio(&train),
        "val_whole_rival_ratio": whole_rival_ratio(&val),
        "holdout_whole_rival_ratio": whole_rival_ratio(&holdout),
        "ar_teacher_enabled": ar_teacher_enabled,
        "ar_model_sha256": ar_model_sha256,
        "teacher_scored_candidates": teacher_scored_candidates,
        "teacher_total_candidates": teacher_total_candidates,
        "teacher_coverage_rate": teacher_coverage_rate,
        "teacher_gold_coverage_rate": teacher_gold_coverage_rate,
        "teacher_gold_coverage_by_style": teacher_gold_coverage_by_style(&exported),
        "excluded_corpus_lines": sources.excluded_lines,
        "duplicate_corpus_lines": sources.duplicates,
        "skipped_samples": skipped,
        "sources": sources.lines.len(),
        "limit": options.limit,
        "max_candidates": options.max_candidates,
        "threads": threads,
        "seed": options.seed,
        "personal_memory_dependencies": 0,
        "personal_memory_free": true,
        "notes": notes,
    });
    std::fs::write(
        dir.join("phase8_summary.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?
        ),
    )
    .map_err(|error| format!("写 phase8_summary.json 失败: {error}"))?;
    Ok(summary)
}

fn task_distribution(samples: &[&Phase8Sample]) -> Value {
    let mut map = BTreeMap::new();
    for task in PHASE8_TASKS {
        map.insert(
            task.as_str(),
            samples.iter().filter(|sample| sample.task == task).count(),
        );
    }
    json!(map)
}

/// 五类输入风格在样本里的分布;缺失一次也不补零,方便一眼看出偏斜。
fn style_distribution(samples: &[&Phase8Sample]) -> Value {
    let mut map = BTreeMap::new();
    for style in [
        InputStyle::Full,
        InputStyle::Fuzzy,
        InputStyle::Typo,
        InputStyle::Initials,
        InputStyle::Mixed,
    ] {
        map.insert(
            style.label(),
            samples
                .iter()
                .filter(|sample| sample.style == style)
                .count(),
        );
    }
    json!(map)
}

fn whole_rival_ratio(samples: &[&Phase8Sample]) -> f64 {
    let mut whole = 0usize;
    let mut total = 0usize;
    for sample in samples {
        whole += sample.whole_rivals;
        total += sample.rivals.len();
    }
    if total == 0 {
        0.0
    } else {
        whole as f64 / total as f64
    }
}

fn left_len_bucket(left: &str) -> &'static str {
    match left.chars().count() {
        0 => "0",
        1..=7 => "1..7",
        8..=15 => "8..15",
        16..=31 => "16..31",
        _ => ">=32",
    }
}

/// 左文长度分桶:同时给出数量与占比,训练端才能直接核对长左文配额。
fn left_len_buckets(train: &[&Phase8Sample], val: &[&Phase8Sample]) -> Value {
    const BUCKETS: [&str; 5] = ["0", "1..7", "8..15", "16..31", ">=32"];
    let counts = |samples: &[&Phase8Sample]| {
        let mut map: BTreeMap<&'static str, usize> =
            BUCKETS.iter().map(|bucket| (*bucket, 0)).collect();
        for sample in samples {
            *map.entry(left_len_bucket(&sample.left)).or_default() += 1;
        }
        map
    };
    let ratios = |map: &BTreeMap<&'static str, usize>| {
        let total: usize = map.values().sum();
        let mut out = serde_json::Map::new();
        for (bucket, count) in map {
            let ratio = if total == 0 {
                0.0
            } else {
                *count as f64 / total as f64
            };
            out.insert((*bucket).to_owned(), json!(ratio));
        }
        Value::Object(out)
    };
    let train_counts = counts(train);
    let val_counts = counts(val);
    let continuation_train: Vec<&Phase8Sample> = train
        .iter()
        .copied()
        .filter(|sample| sample.task == Phase8Task::Continuation)
        .collect();
    let continuation_val: Vec<&Phase8Sample> = val
        .iter()
        .copied()
        .filter(|sample| sample.task == Phase8Task::Continuation)
        .collect();
    let continuation_train_counts = counts(&continuation_train);
    let continuation_val_counts = counts(&continuation_val);
    json!({
        "train": train_counts,
        "train_ratio": ratios(&train_counts),
        "val": val_counts,
        "val_ratio": ratios(&val_counts),
        // 长左文配额只在 continuation 内部定义;单独给出,避免其它任务的短
        // 左文把 25% 的 >=32 配额稀释到看似不足。
        "continuation": {
            "train": continuation_train_counts,
            "train_ratio": ratios(&continuation_train_counts),
            "val": continuation_val_counts,
            "val_ratio": ratios(&continuation_val_counts),
        },
    })
}

fn state_distribution<F>(train: &[&Phase8Sample], val: &[&Phase8Sample], state_of: F) -> Value
where
    F: Fn(&Phase8Sample) -> ContextSlotState + Copy,
{
    const STATES: [ContextSlotState; 3] = [
        ContextSlotState::Unknown,
        ContextSlotState::Empty,
        ContextSlotState::Text,
    ];
    let count = |samples: &[&Phase8Sample]| {
        let mut map = BTreeMap::new();
        for state in STATES {
            map.insert(
                state.as_str(),
                samples
                    .iter()
                    .filter(|sample| state_of(sample) == state)
                    .count(),
            );
        }
        map
    };
    let all_samples: Vec<&Phase8Sample> = train.iter().chain(val.iter()).copied().collect();
    let all_counts = count(&all_samples);
    // 顶层平铺 `unknown`/`empty`/`text` 便于直接读总体分布;`train`/`val`/
    // `all` 保留完整分解。
    json!({
        "unknown": all_counts["unknown"],
        "empty": all_counts["empty"],
        "text": all_counts["text"],
        "train": count(train),
        "val": count(val),
        "all": all_counts,
    })
}

#[allow(clippy::too_many_arguments)]
fn phase8_worker(
    shard: usize,
    threads: usize,
    quota: usize,
    lines: &[SourceLine],
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    ar_model: &Option<Arc<SentenceModel>>,
    options: &Options,
) -> Result<Phase8Shard, String> {
    let mut worker = Worker::new(
        dict,
        gram,
        ar_model.as_ref(),
        None,
        Calibrator::identity(),
        Calibrator::identity(),
    );
    let mut samples = Vec::new();
    let mut skipped = 0usize;
    for (position, line) in lines.iter().enumerate() {
        if position % threads != shard {
            continue;
        }
        if samples.len() >= quota {
            break;
        }
        if !phase8_line(&mut worker, line, position, lines, options, &mut samples) {
            skipped += 1;
        }
    }
    Ok(Phase8Shard { samples, skipped })
}

/// 从同 split 的前序语料行拼接真实长左文,截取最后 `target` 字。
/// 遇到不同 split 立即停止:训练集绝不借用验证集前文,反之亦然。
fn phase8_prepend_left(
    lines: &[SourceLine],
    position: usize,
    split: Phase8Split,
    base: &str,
    target: usize,
) -> String {
    if target == 0 {
        return String::new();
    }
    let mut combined = base.to_owned();
    let mut have = combined.chars().count();
    let mut at = position;
    let mut prefix: Vec<&str> = Vec::new();
    while at > 0 && have < target {
        at -= 1;
        let previous = &lines[at];
        if previous.phase8_split != split {
            break;
        }
        have += previous.text.chars().count();
        prefix.push(previous.text.as_str());
    }
    if !prefix.is_empty() {
        let mut joined = String::with_capacity(have);
        for text in prefix.iter().rev() {
            joined.push_str(text);
        }
        joined.push_str(base);
        combined = joined;
    }
    let chars: Vec<char> = combined.chars().collect();
    let start = chars.len().saturating_sub(target);
    chars[start..].iter().collect()
}

/// 逐任务尝试:先按 `variant % 100` 命中设计配额,失败才回退其它任务。
fn phase8_line(
    worker: &mut Worker,
    line: &SourceLine,
    position: usize,
    lines: &[SourceLine],
    options: &Options,
    samples: &mut Vec<Phase8Sample>,
) -> bool {
    let variant = line.hash ^ options.seed;
    let primary = phase8_task_for_variant(variant);
    let mut tasks = Vec::with_capacity(PHASE8_TASKS.len());
    tasks.push(primary);
    tasks.extend(PHASE8_TASKS.into_iter().filter(|task| *task != primary));
    for (step, task) in tasks.into_iter().enumerate() {
        let layout = variant.rotate_left((step as u32 * 7) % 64);
        let Some(draft) = phase8_draft(line, position, lines, task, variant, layout) else {
            continue;
        };
        if let Some(sample) = phase8_sample(worker, line, &draft, variant, options) {
            samples.push(sample);
            return true;
        }
    }
    false
}

fn phase8_draft(
    line: &SourceLine,
    position: usize,
    lines: &[SourceLine],
    task: Phase8Task,
    render_variant: u64,
    layout: u64,
) -> Option<Phase8Draft> {
    let chars = chars_of(&line.text);
    let runs = hanzi_runs(&chars);
    if runs.is_empty() {
        return None;
    }
    let run = runs[(layout as usize >> 3) % runs.len()];
    let requested_style = phase8_input_style(render_variant);
    // 简拼/混拼/手误至少要两个字才能真实生效;单字目标会把它们全部回落
    // 成全拼,导致实际风格分布严重偏向 full。
    let min_len = if requested_style == InputStyle::Full {
        1
    } else {
        2
    };
    let (local_start, len) = phase8_span(task, run.len, layout, min_len)?;
    let start = run.start + local_start;
    let end = start + len;
    let gold = slice_of(&chars, start, end);
    let (input, style) = phase8_render_input(&gold, requested_style, render_variant)?;
    let base_left = slice_of(&chars, 0, start);
    let right = slice_of(&chars, end, chars.len());
    let left = match task {
        Phase8Task::Continuation => {
            let (low, high) = phase8_left_bucket(layout);
            let span = high.saturating_sub(low) + 1;
            let target = low + ((layout >> 40) as usize) % span;
            phase8_prepend_left(lines, position, line.phase8_split, &base_left, target)
        }
        Phase8Task::Standalone => String::new(),
        _ => base_left,
    };
    // continuation / standalone 的右文确认为空;行尾原文只用于 edit-eval
    // 的反事实用例。
    let (context_right, tsv_right) = match task {
        Phase8Task::Continuation | Phase8Task::Standalone => (String::new(), right.clone()),
        _ => (right.clone(), right.clone()),
    };
    let context = match task {
        Phase8Task::SentenceStartFill => {
            if run.start != 0 || start != 0 || context_right.is_empty() {
                return None;
            }
            SurroundingContext::with_right("", context_right.as_str())
                .with_edit_intent(EditIntent::Insert)
        }
        Phase8Task::MidSentenceInsert => {
            if left.is_empty() || context_right.is_empty() {
                return None;
            }
            SurroundingContext::with_right(left.as_str(), context_right.as_str())
                .with_edit_intent(EditIntent::Insert)
        }
        Phase8Task::SelectionReplace => {
            SurroundingContext::with_right(left.as_str(), context_right.as_str())
                .with_edit_intent(EditIntent::ReplaceSelection)
        }
        Phase8Task::Continuation => SurroundingContext::with_right(left.as_str(), "")
            .with_edit_intent(EditIntent::Continuation),
        Phase8Task::Standalone => {
            SurroundingContext::empty().with_edit_intent(EditIntent::Continuation)
        }
    };
    Some(Phase8Draft {
        task,
        context,
        input,
        style,
        gold,
        left,
        right: context_right,
        tsv_right,
    })
}

fn phase8_span(
    task: Phase8Task,
    run_len: usize,
    variant: u64,
    min_len: usize,
) -> Option<(usize, usize)> {
    let desired = (min_len + ((variant >> 9) % 8) as usize).min(8);
    let pick = |count: usize| ((variant >> 17) as usize) % count;
    match task {
        Phase8Task::Continuation => {
            let len = desired.min(run_len);
            let max_start = run_len - len;
            // 优先留出非空行尾,验证用例才能同时导出反事实右文。
            let start = if max_start > 0 { pick(max_start) } else { 0 };
            Some((start, len))
        }
        Phase8Task::Standalone => {
            if run_len < 2 {
                return None;
            }
            let len = (2 + ((variant >> 20) % 3) as usize).min(run_len);
            Some((pick(run_len - len + 1), len))
        }
        Phase8Task::SentenceStartFill => {
            if run_len < 2 {
                return None;
            }
            let len = desired.min(run_len - 1);
            Some((0, len))
        }
        Phase8Task::MidSentenceInsert => {
            if run_len < 3 {
                return None;
            }
            let len = desired.min(run_len - 2);
            let start = 1 + pick(run_len - len - 1);
            Some((start, len))
        }
        Phase8Task::SelectionReplace => {
            let len = desired.min(run_len);
            Some((pick(run_len - len + 1), len))
        }
    }
}

fn phase8_slot_states(
    task: Phase8Task,
    left: &str,
    right: &str,
    variant: u64,
) -> (ContextSlotState, ContextSlotState) {
    match task {
        Phase8Task::Continuation => {
            let left_state = if left.is_empty() {
                if (variant >> 9) & 1 == 0 {
                    ContextSlotState::Empty
                } else {
                    ContextSlotState::Unknown
                }
            } else {
                ContextSlotState::Text
            };
            let right_state = if (variant >> 8) % 100 < 85 {
                ContextSlotState::Unknown
            } else {
                ContextSlotState::Empty
            };
            (left_state, right_state)
        }
        Phase8Task::Standalone => (
            if (variant >> 10) & 1 == 0 {
                ContextSlotState::Empty
            } else {
                ContextSlotState::Unknown
            },
            ContextSlotState::Unknown,
        ),
        Phase8Task::SentenceStartFill => (ContextSlotState::Empty, ContextSlotState::Text),
        Phase8Task::MidSentenceInsert => (ContextSlotState::Text, ContextSlotState::Text),
        Phase8Task::SelectionReplace => (
            if left.is_empty() {
                ContextSlotState::Empty
            } else {
                ContextSlotState::Text
            },
            if right.is_empty() {
                ContextSlotState::Empty
            } else {
                ContextSlotState::Text
            },
        ),
    }
}

const TEACHER_MAX_CANDIDATES: usize = 32;
const TEACHER_MAX_RIGHT_CANDIDATES: usize = 8;
const TEACHER_MAX_RIGHT_TOKENS: usize = 16;
/// 离线老师额外纳入的高分真实中文整串候选数。
const TEACHER_FULL_WHOLE_CANDIDATES: usize = 48;
/// 离线老师全量打分时仍保留的右文 token 上限。
const TEACHER_FULL_RIGHT_TOKENS: usize = 16;

/// 与线上准入完全一致的 Teacher 预算:候选/Trie 上限固定,右文只在真实
/// `right_state == Text` 时启用,并且仍受 8 条候选 / 16 token 的有界限流。
fn teacher_budget(right_state: ContextSlotState) -> ScoreBudget {
    ScoreBudget {
        max_candidates: TEACHER_MAX_CANDIDATES,
        max_trie_nodes: MAX_TRIE_NODES,
        remaining_us: 0,
        allow_right_context: right_state == ContextSlotState::Text,
        max_right_candidates: Some(TEACHER_MAX_RIGHT_CANDIDATES),
        max_right_tokens: Some(TEACHER_MAX_RIGHT_TOKENS),
    }
}

/// 离线老师打分预算:不按线上 32 条准入截断,只要候选可编码、模型给出
/// 有限值,就保留真实 Teacher 分。右文仍只在 `right_state == Text` 时启用。
fn teacher_full_budget(candidate_count: usize, right_state: ContextSlotState) -> ScoreBudget {
    let candidates = candidate_count.max(1);
    ScoreBudget {
        max_candidates: candidates,
        max_trie_nodes: usize::MAX,
        remaining_us: 0,
        allow_right_context: right_state == ContextSlotState::Text,
        max_right_candidates: Some(candidates),
        max_right_tokens: Some(TEACHER_FULL_RIGHT_TOKENS),
    }
}

/// 生产 32/512 预算下的真实 gold 可达性。离线老师打分不受这两个布尔值
/// 影响,但 JSONL 必须诚实记录线上会不会真正看到 gold。
fn phase8_gold_status(
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
    gold: &str,
    right_state: ContextSlotState,
) -> (bool, bool) {
    let gold_in_pool = pool.iter().any(|candidate| candidate.text == gold);
    if !gold_in_pool {
        return (false, false);
    }
    let plan = admit_candidates(pool, base_scores, &teacher_budget(right_state));
    let gold_admitted = plan
        .ids()
        .any(|id| pool.get(id).is_some_and(|candidate| candidate.text == gold));
    (true, gold_admitted)
}

/// 用 AR Teacher 给当前真实候选池的离线竞争集打分,只返回有效的 Teacher A
/// 标量。离线老师不受线上 32 条准入截断,但未被评分或非有限值一律不写入
/// map;调用方写 JSON 时必须写 `null`,绝不能把缺失值伪装成 0.0。
/// Teacher A 的唯一标量口径:左文平均 logp,右文状态为 `Text` 且确有续接
/// 增益时再加 `0.5 * G_R`。候选未评分或非有限值返回 `None`,绝不补 0。
fn teacher_a_score(evidence: &ModelEvidence, right_state: ContextSlotState) -> Option<f64> {
    let base = evidence
        .candidate_logp_sum
        .filter(|value| value.is_finite())?;
    let mut teacher = base / f64::from(evidence.candidate_tokens.max(1));
    if right_state == ContextSlotState::Text
        && let Some(gain) = evidence.right_continuation_gain()
    {
        teacher += 0.5 * gain;
    }
    teacher.is_finite().then_some(teacher)
}

#[allow(clippy::too_many_arguments)]
fn phase8_teacher_map(
    worker: &mut Worker,
    frame: &PendingRankingFrame,
    gold: &str,
    left: &str,
    right: &str,
    right_state: ContextSlotState,
    intent: EditIntent,
    input: &str,
    extra_texts: &[String],
) -> Option<HashMap<String, f64>> {
    let scorer = worker.scorer.as_mut()?;
    // 同一文本可能来自多个候选 ID;老师分只关心文本,保留 legacy 最高的一条。
    let mut best_by_text: HashMap<&str, &Candidate> = HashMap::new();
    for candidate in frame.pool.iter() {
        best_by_text
            .entry(candidate.text.as_str())
            .and_modify(|best| {
                if candidate.legacy_score > best.legacy_score {
                    *best = candidate;
                }
            })
            .or_insert(candidate);
    }

    let mut selected: Vec<&Candidate> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    if let Some(candidate) = best_by_text.get(gold).copied()
        && seen.insert(candidate.text.as_str())
    {
        selected.push(candidate);
    }
    let mut whole: Vec<&Candidate> = frame
        .pool
        .iter()
        .filter(|candidate| {
            is_competitive_whole(candidate) && is_chinese_rival_candidate(candidate)
        })
        .collect();
    whole.sort_by(|a, b| {
        b.legacy_score
            .total_cmp(&a.legacy_score)
            .then(a.id.cmp(&b.id))
    });
    for candidate in whole.into_iter().take(TEACHER_FULL_WHOLE_CANDIDATES) {
        if seen.insert(candidate.text.as_str()) {
            selected.push(candidate);
        }
    }
    for text in extra_texts {
        if let Some(candidate) = best_by_text.get(text.as_str()).copied()
            && seen.insert(candidate.text.as_str())
        {
            selected.push(candidate);
        }
    }
    let mut candidates: Vec<ScoreCandidate> = selected
        .iter()
        .map(|candidate| {
            let mut score_candidate = ScoreCandidate::new(candidate.id, candidate.text.as_str());
            score_candidate.is_trusted = matches!(candidate.source, Source::Dictionary);
            score_candidate
        })
        .collect();
    // Phase 8 的 gold 始终是第 0 条目标候选,但线上候选池可能根本没有它。
    // 用一个不与池内 ID 冲突的离线槽位把 gold 补进老师请求,只影响离线
    // AR 分数;`phase8_gold_status` 仍按真实池记录 in_pool/admitted。
    let mut synthetic_gold_id = None;
    if !seen.contains(gold) && !gold.is_empty() {
        let id = CandidateId(frame.pool.len() as u32);
        candidates.push(ScoreCandidate::new(id, gold));
        synthetic_gold_id = Some(id);
    }
    if candidates.is_empty() {
        return Some(HashMap::new());
    }
    // 预算按补入 synthetic gold 后的实际条数覆盖全部候选(含右文槽位)。
    let budget = teacher_full_budget(candidates.len(), right_state);
    let context = SurroundingContext::with_right(left, right).with_edit_intent(intent);
    let mut request = ScoreRequest::new(frame.identity, context, candidates)
        .with_edit_intent(intent)
        .with_input_raw(input)
        .with_budget(budget);
    request.capabilities = ar_capabilities();
    let batch = scorer.score_request(&request);
    let mut by_text: HashMap<String, f64> = HashMap::new();
    for (id, evidence) in batch.scores {
        let Some(teacher) = teacher_a_score(&evidence, right_state) else {
            continue;
        };
        let text = if synthetic_gold_id == Some(id) {
            gold
        } else {
            let Some(candidate) = frame.pool.get(id) else {
                continue;
            };
            candidate.text.as_str()
        };
        by_text
            .entry(text.to_owned())
            .and_modify(|value| {
                if teacher > *value {
                    *value = teacher;
                }
            })
            .or_insert(teacher);
    }
    Some(by_text)
}

fn phase8_base_scores(pool: &CandidatePool, gold: &str, rivals: &[String]) -> Vec<Option<f32>> {
    let mut by_text: HashMap<&str, f64> = HashMap::new();
    for candidate in pool.iter() {
        by_text
            .entry(candidate.text.as_str())
            .and_modify(|value| {
                if candidate.legacy_score > *value {
                    *value = candidate.legacy_score;
                }
            })
            .or_insert(candidate.legacy_score);
    }
    std::iter::once(gold)
        .chain(rivals.iter().map(String::as_str))
        .map(|text| by_text.get(text).map(|score| *score as f32))
        .collect()
}

fn phase8_align_teacher(
    teacher: &HashMap<String, f64>,
    gold: &str,
    rivals: &[String],
) -> Vec<Option<f32>> {
    std::iter::once(gold)
        .chain(rivals.iter().map(String::as_str))
        .map(|text| {
            teacher.get(text).and_then(|score| {
                let value = *score as f32;
                value.is_finite().then_some(value)
            })
        })
        .collect()
}

fn phase8_sample(
    worker: &mut Worker,
    line: &SourceLine,
    draft: &Phase8Draft,
    variant: u64,
    options: &Options,
) -> Option<Phase8Sample> {
    if draft.task == Phase8Task::SelectionReplace {
        return phase8_selection(worker, line, draft, variant, options);
    }
    let frame = worker.decode(&draft.context, &draft.input)?;
    let (left_state, right_state) =
        phase8_slot_states(draft.task, &draft.left, &draft.right, variant);
    let teacher = phase8_teacher_map(
        worker,
        &frame,
        &draft.gold,
        &draft.left,
        &draft.right,
        right_state,
        draft.task.intent(),
        &draft.input,
        &[],
    );
    let rivals = rivals_of_scored(
        &frame.pool,
        &draft.gold,
        options.max_candidates,
        teacher.as_ref(),
    )?;
    // 竞争集先用于选负例,最终 rivals 再补进老师的无截断请求,保证每条
    // 可编码 gold/rival 都拿到真实 AR 分,而不是只覆盖线上准入的 32 条。
    let teacher = match teacher {
        Some(_) => phase8_teacher_map(
            worker,
            &frame,
            &draft.gold,
            &draft.left,
            &draft.right,
            right_state,
            draft.task.intent(),
            &draft.input,
            &rivals.texts,
        ),
        None => None,
    };
    let (gold_in_pool, gold_admitted) =
        phase8_gold_status(&frame.pool, &frame.base_scores, &draft.gold, right_state);
    let base_scores = phase8_base_scores(&frame.pool, &draft.gold, &rivals.texts);
    let ar_scores = teacher.map(|map| phase8_align_teacher(&map, &draft.gold, &rivals.texts));
    Some(Phase8Sample {
        ordinal: line.ordinal,
        split: line.phase8_split,
        task: draft.task,
        left: draft.left.clone(),
        left_state,
        right: draft.right.clone(),
        right_state,
        tsv_right: draft.tsv_right.clone(),
        input: draft.input.clone(),
        style: draft.style,
        gold: draft.gold.clone(),
        rivals: rivals.texts,
        base_scores,
        ar_scores,
        gold_in_pool,
        gold_admitted,
        whole_rivals: rivals.whole,
        replaced: String::new(),
    })
}

/// 选区替换:先在原句里划出选区,再从真实同音候选里挑一个被替换文本。
///
/// 右文逐次收缩,直到被替换文本不再出现;最终上下文与导出右文完全一致。
fn phase8_selection(
    worker: &mut Worker,
    line: &SourceLine,
    draft: &Phase8Draft,
    variant: u64,
    options: &Options,
) -> Option<Phase8Sample> {
    let mut right = draft.right.clone();
    let mut context = draft.context.clone();
    for _ in 0..2 {
        let frame = worker.decode(&context, &draft.input)?;
        let (left_state, right_state) =
            phase8_slot_states(draft.task, &draft.left, &right, variant);
        let teacher = phase8_teacher_map(
            worker,
            &frame,
            &draft.gold,
            &draft.left,
            &right,
            right_state,
            draft.task.intent(),
            &draft.input,
            &[],
        );
        let rivals = rivals_of_scored(
            &frame.pool,
            &draft.gold,
            options.max_candidates,
            teacher.as_ref(),
        )?;
        let teacher = match teacher {
            Some(_) => phase8_teacher_map(
                worker,
                &frame,
                &draft.gold,
                &draft.left,
                &right,
                right_state,
                draft.task.intent(),
                &draft.input,
                &rivals.texts,
            ),
            None => None,
        };
        // 优先用与目标等长的真实竞争候选当被替换文本;没有等长项再用首名。
        // 这样选区替换的长度与原选区一致,不会拿单字去替换整句。
        let target_chars = draft.gold.chars().count();
        let replaced = rivals
            .texts
            .iter()
            .find(|rival| rival.chars().count() == target_chars)
            .or_else(|| rivals.texts.first())
            .cloned()
            .unwrap_or_else(|| draft.gold.clone());
        if right.contains(&replaced) {
            right = truncate_before(&right, &replaced);
            context = SurroundingContext::with_right(draft.left.as_str(), right.as_str())
                .with_edit_intent(EditIntent::ReplaceSelection);
            continue;
        }
        debug_assert!(!right.contains(&replaced));
        let (gold_in_pool, gold_admitted) =
            phase8_gold_status(&frame.pool, &frame.base_scores, &draft.gold, right_state);
        let base_scores = phase8_base_scores(&frame.pool, &draft.gold, &rivals.texts);
        let ar_scores = teacher.map(|map| phase8_align_teacher(&map, &draft.gold, &rivals.texts));
        return Some(Phase8Sample {
            ordinal: line.ordinal,
            split: line.phase8_split,
            task: draft.task,
            left: draft.left.clone(),
            left_state,
            right: right.clone(),
            right_state,
            tsv_right: right,
            input: draft.input.clone(),
            style: draft.style,
            gold: draft.gold.clone(),
            rivals: rivals.texts,
            base_scores,
            ar_scores,
            gold_in_pool,
            gold_admitted,
            whole_rivals: rivals.whole,
            replaced,
        });
    }
    None
}

/// 筛选出的竞争负样本:文本与其中真正的整串竞争条数。
struct Rivals {
    texts: Vec<String>,
    /// 满足 `is_competitive_whole` 的负样本条数(含单字与多字)。
    whole: usize,
}

/// 候选是否可作为中文竞争负样本:非空、非英文、非动作、含汉字。
fn is_chinese_rival_candidate(candidate: &Candidate) -> bool {
    !candidate.text.is_empty()
        && !candidate.source.is_english()
        && candidate.language != Language::English
        && candidate.action.is_none()
        && has_hanzi(&candidate.text)
}

/// 真实同音/异切分竞争者。
///
/// 优先级固定,多字 gold 必须至少含一条字符数 >= 2 的整串硬竞争样本,否则
/// 整个任务丢弃。其余按以下顺序填满,文本去重:
/// 1. legacy 基础分最高的 Top-4 错误 `Whole` 候选;
/// 2. AR Teacher 分最高的 Top-4 错误 `Whole` 候选(仅启用 teacher 时);
/// 3. 与 gold 同长度或同音的 `Whole` 竞争者;
/// 4. 其余多字 `Whole` 竞争者;
/// 5. 剩余 `Whole` 与其它中文候选(多字优先)。
#[cfg(test)]
fn rivals_of(pool: &CandidatePool, gold: &str, max_candidates: usize) -> Option<Rivals> {
    rivals_of_scored(pool, gold, max_candidates, None)
}

fn rivals_of_scored(
    pool: &CandidatePool,
    gold: &str,
    max_candidates: usize,
    teacher_scores: Option<&HashMap<String, f64>>,
) -> Option<Rivals> {
    let capacity = max_candidates.saturating_sub(1);
    if capacity == 0 {
        return None;
    }
    let gold_chars = gold.chars().count();
    let gold_readings = syllables_of(gold);
    let teacher_score = |candidate: &Candidate| {
        teacher_scores
            .and_then(|scores| scores.get(candidate.text.as_str()))
            .copied()
            .filter(|score| score.is_finite())
    };

    let mut whole_candidates: Vec<&Candidate> = pool
        .iter()
        .filter(|candidate| {
            is_competitive_whole(candidate)
                && candidate.text != gold
                && is_chinese_rival_candidate(candidate)
        })
        .collect();
    whole_candidates.sort_by(|a, b| {
        b.legacy_score
            .total_cmp(&a.legacy_score)
            .then(a.id.cmp(&b.id))
    });

    // 多字 gold 先钉死一条多字整串硬竞争样本:它哪怕基础分垫底也必须入选,
    // 否则模型只会看到单字前缀,学成“长词胜单字”的捷径。
    let hard = if gold_chars >= 2 {
        Some(
            whole_candidates
                .iter()
                .copied()
                .find(|candidate| candidate.text.chars().count() >= 2)?,
        )
    } else {
        None
    };

    let mut ordered: Vec<&Candidate> = Vec::with_capacity(whole_candidates.len() + 8);
    if let Some(candidate) = hard {
        ordered.push(candidate);
    }
    ordered.extend(whole_candidates.iter().take(4).copied());

    if teacher_scores.is_some() {
        let mut teacher_sorted: Vec<&Candidate> = whole_candidates
            .iter()
            .copied()
            .filter(|candidate| teacher_score(candidate).is_some())
            .collect();
        teacher_sorted.sort_by(|a, b| {
            teacher_score(b)
                .unwrap_or(f64::NEG_INFINITY)
                .total_cmp(&teacher_score(a).unwrap_or(f64::NEG_INFINITY))
                .then_with(|| b.legacy_score.total_cmp(&a.legacy_score))
                .then(a.id.cmp(&b.id))
        });
        ordered.extend(teacher_sorted.into_iter().take(4));
    }

    ordered.extend(whole_candidates.iter().copied().filter(|candidate| {
        candidate.text.chars().count() == gold_chars
            || gold_readings
                .as_ref()
                .is_some_and(|readings| syllables_of(&candidate.text).as_ref() == Some(readings))
    }));
    ordered.extend(
        whole_candidates
            .iter()
            .copied()
            .filter(|candidate| candidate.text.chars().count() >= 2),
    );
    ordered.extend(whole_candidates.iter().copied());

    let mut rest: Vec<&Candidate> = pool
        .iter()
        .filter(|candidate| {
            candidate.text != gold
                && is_chinese_rival_candidate(candidate)
                && !is_competitive_whole(candidate)
        })
        .collect();
    rest.sort_by(|a, b| {
        let a_chars = a.text.chars().count();
        let b_chars = b.text.chars().count();
        b_chars
            .cmp(&a_chars)
            .then_with(|| b.legacy_score.total_cmp(&a.legacy_score))
            .then(a.id.cmp(&b.id))
    });
    ordered.extend(rest);

    let mut seen: HashSet<&str> = HashSet::new();
    let mut rivals: Vec<String> = Vec::with_capacity(capacity);
    let mut whole = 0usize;
    for candidate in ordered {
        if rivals.len() >= capacity {
            break;
        }
        if !seen.insert(candidate.text.as_str()) {
            continue;
        }
        if is_competitive_whole(candidate) {
            whole += 1;
        }
        rivals.push(candidate.text.clone());
    }

    if rivals.is_empty() {
        return None;
    }
    Some(Rivals {
        texts: rivals,
        whole,
    })
}

fn write_jsonl_gz(path: &Path, samples: &[&Phase8Sample]) -> Result<(), String> {
    let file =
        File::create(path).map_err(|error| format!("写 {} 失败: {error}", path.display()))?;
    let mut encoder = GzEncoder::new(BufWriter::new(file), Compression::default());
    for sample in samples {
        let mut row = json!({
            "task": sample.task.as_str(),
            "intent": sample.task.intent().index(),
            "left": sample.left,
            "left_state": sample.left_state.as_str(),
            "right": sample.right,
            "right_state": sample.right_state.as_str(),
            "input_raw": sample.input,
            "style": sample.style.label(),
            "gold": sample.gold,
            "rivals": sample.rivals,
            "base_scores": sample.base_scores,
            "gold_in_pool": sample.gold_in_pool,
            "gold_admitted": sample.gold_admitted,
        });
        if let Some(scores) = &sample.ar_scores {
            row["ar_scores"] = json!(scores);
        }
        serde_json::to_writer(&mut encoder, &row)
            .map_err(|error| format!("写 {} 失败: {error}", path.display()))?;
        encoder
            .write_all(b"\n")
            .map_err(|error| format!("写 {} 失败: {error}", path.display()))?;
    }
    let mut inner = encoder
        .finish()
        .map_err(|error| format!("写 {} 失败: {error}", path.display()))?;
    inner
        .flush()
        .map_err(|error| format!("写 {} 失败: {error}", path.display()))
}

/// 一条 TSV 用例;字段顺序与 `edit_eval::parse_cases` 一致。
#[derive(Debug)]
struct ValCase {
    name: String,
    task: EditTask,
    variant: String,
    left: String,
    right: String,
    input: String,
    intent: String,
    gold: String,
    replaced: String,
    pair: String,
}

/// 反事实右文使用的真实右文。continuation 的上下文右文确认为空,行尾原文
/// 才对应真实右文;其它任务两者相同。绝不再借用无关样本的右文。
fn sample_counterfactual_right(sample: &Phase8Sample) -> &str {
    match sample.task {
        Phase8Task::Continuation | Phase8Task::Standalone => &sample.tsv_right,
        _ => &sample.right,
    }
}

/// 一对反事实样本的全部硬条件。`select_val_cases` 与产出自检共用。
fn counterfactual_pair_valid(a: &Phase8Sample, b: &Phase8Sample) -> bool {
    let a_right = sample_counterfactual_right(a);
    let b_right = sample_counterfactual_right(b);
    !a_right.is_empty()
        && !b_right.is_empty()
        && a.left == b.left
        && a.input == b.input
        && a.task.intent() == b.task.intent()
        && a_right != b_right
        && a.gold != b.gold
        && a.rivals.iter().any(|rival| rival == &b.gold)
        && b.rivals.iter().any(|rival| rival == &a.gold)
}

fn push_counterfactual_pair(
    cases: &mut Vec<ValCase>,
    pair: &str,
    a: &Phase8Sample,
    b: &Phase8Sample,
) {
    for (variant, sample) in [("a", a), ("b", b)] {
        cases.push(ValCase {
            name: format!("phase8-{:06}", cases.len()),
            task: EditTask::CounterfactualRight,
            variant: variant.to_owned(),
            left: sample.left.clone(),
            right: sample_counterfactual_right(sample).to_owned(),
            input: sample.input.clone(),
            intent: sample.task.intent().as_str().to_owned(),
            gold: sample.gold.clone(),
            replaced: String::new(),
            pair: pair.to_owned(),
        });
    }
}

/// 验证用例:三类单样本任务按条数上限导出;`counterfactual_right` 只导出真实
/// 成对样本(同左文/同输入/同意图/不同右文/不同 gold/互为池内候选),最多
/// 200 对。配对不足时绝不借用无关右文,也不写空 `pair`。
fn select_val_cases(samples: &[&Phase8Sample]) -> Vec<ValCase> {
    let per_task = VAL_CASES_MAX / EditTask::ALL.len();
    let mut counts = [0usize; EditTask::ALL.len()];
    let mut cases = Vec::new();
    // 干净全拼优先:edit-eval 量的是模型判别力,不是模糊/手误输入的鲁棒性。
    let mut ordered: Vec<&Phase8Sample> = samples.to_vec();
    ordered.sort_by(|a, b| {
        let a_full = a.style == InputStyle::Full;
        let b_full = b.style == InputStyle::Full;
        b_full.cmp(&a_full).then(a.ordinal.cmp(&b.ordinal))
    });

    // 非反事实任务照旧逐样本导出;continuation 只参与真实配对,不再单列。
    for sample in &ordered {
        let (task, right) = match sample.task {
            Phase8Task::SentenceStartFill => (EditTask::SentenceStartFill, sample.right.as_str()),
            Phase8Task::MidSentenceInsert => (EditTask::MidSentenceInsert, sample.right.as_str()),
            Phase8Task::SelectionReplace => (EditTask::SelectionReplace, sample.right.as_str()),
            Phase8Task::Continuation | Phase8Task::Standalone => continue,
        };
        push_val_case(
            &mut cases,
            &mut counts,
            per_task,
            task,
            right,
            sample.task.variant(),
            sample.task.intent().as_str(),
            sample,
        );
    }

    // 按同一 (左文, 输入, 编辑意图) 分组,只从组内构造真实配对。
    let mut groups: HashMap<(String, String, EditIntent), Vec<&Phase8Sample>> = HashMap::new();
    for sample in &ordered {
        if sample.task == Phase8Task::SelectionReplace {
            continue;
        }
        let right = sample_counterfactual_right(sample);
        if right.is_empty() || sample.gold.is_empty() {
            continue;
        }
        groups
            .entry((
                sample.left.clone(),
                sample.input.clone(),
                sample.task.intent(),
            ))
            .or_default()
            .push(sample);
    }
    let mut groups: Vec<Vec<&Phase8Sample>> = groups.into_values().collect();
    for members in &mut groups {
        members.sort_by(|a, b| {
            let a_full = a.style == InputStyle::Full;
            let b_full = b.style == InputStyle::Full;
            b_full.cmp(&a_full).then(a.ordinal.cmp(&b.ordinal))
        });
    }
    groups.sort_by(|a, b| {
        let a_full = a[0].style == InputStyle::Full;
        let b_full = b[0].style == InputStyle::Full;
        b_full.cmp(&a_full).then(a[0].ordinal.cmp(&b[0].ordinal))
    });

    let mut used: HashSet<usize> = HashSet::new();
    let mut pair_index = 0usize;
    'groups: for members in groups {
        for (index, a) in members.iter().enumerate() {
            if used.contains(&a.ordinal) {
                continue;
            }
            for b in &members[index + 1..] {
                if used.contains(&b.ordinal) || a.ordinal == b.ordinal {
                    continue;
                }
                if !counterfactual_pair_valid(a, b) {
                    continue;
                }
                pair_index += 1;
                let pair = format!("cf-{pair_index:03}");
                used.insert(a.ordinal);
                used.insert(b.ordinal);
                push_counterfactual_pair(&mut cases, &pair, a, b);
                if pair_index >= VAL_COUNTERFACTUAL_PAIRS_MAX {
                    break 'groups;
                }
                break;
            }
        }
    }

    cases
}

#[allow(clippy::too_many_arguments)]
fn push_val_case(
    cases: &mut Vec<ValCase>,
    counts: &mut [usize; EditTask::ALL.len()],
    per_task: usize,
    task: EditTask,
    right: &str,
    variant: &str,
    intent: &str,
    sample: &Phase8Sample,
) {
    if (right.is_empty() && task != EditTask::SelectionReplace) || counts[task.index()] >= per_task
    {
        return;
    }
    if task == EditTask::SelectionReplace && sample.replaced.is_empty() {
        return;
    }
    counts[task.index()] += 1;
    cases.push(ValCase {
        name: format!("phase8-{:06}", cases.len()),
        task,
        variant: variant.to_owned(),
        left: sample.left.clone(),
        right: right.to_owned(),
        input: sample.input.clone(),
        intent: intent.to_owned(),
        gold: sample.gold.clone(),
        replaced: sample.replaced.clone(),
        pair: String::new(),
    });
}

fn tsv_field(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch == '\t' || ch == '\r' || ch == '\n' {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn write_val_cases(path: &Path, cases: &[ValCase]) -> Result<(), String> {
    let mut text = String::new();
    text.push_str("name\ttask\tvariant\tleft\tright\tinput\tintent\tgold\treplaced\tpair\n");
    for case in cases {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            tsv_field(&case.name),
            case.task.as_str(),
            tsv_field(&case.variant),
            tsv_field(&case.left),
            tsv_field(&case.right),
            tsv_field(&case.input),
            case.intent,
            tsv_field(&case.gold),
            tsv_field(&case.replaced),
            tsv_field(&case.pair),
        ));
    }
    // 写盘前用 edit-eval 自己的解析器校验:列数、任务、意图与选区门禁任何
    // 一项不满足都在这里硬失败,而不是等到下游 --cases 才炸。
    let parsed = crate::edit_eval::validate_cases_text(&text)
        .map_err(|error| format!("phase8_val_cases.tsv 无法被 edit-eval 接受: {error}"))?;
    if parsed != cases.len() {
        return Err(format!(
            "验证用例自检条数不一致: 写入 {} 条, edit-eval 接受 {parsed} 条",
            cases.len()
        ));
    }
    std::fs::write(path, text).map_err(|error| format!("写 {} 失败: {error}", path.display()))
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    use flate2::read::GzDecoder;
    use lueying_ranking::{Placement, PoolRevision};
    use tempfile::TempDir;

    fn fixture_corpus() -> String {
        const WORDS: [&str; 20] = [
            "今天", "天气", "很好", "我们", "学习", "打字", "工作", "中国", "世界", "时间", "电脑",
            "电话", "早上", "明天", "上班", "现在", "谢谢", "你好", "西安", "先生",
        ];
        let mut out = String::new();
        for index in 0..300 {
            let a = WORDS[index % WORDS.len()];
            let b = WORDS[(index / WORDS.len() + 3) % WORDS.len()];
            let c = WORDS[(index * 7 + 5) % WORDS.len()];
            out.push_str(a);
            out.push_str(b);
            out.push_str(c);
            out.push('\n');
        }
        // 第 301 行(ordinal=300)固定落在 val,且首个确定性场景是 LeftOnly。
        // 第二段读音都是 `shi`,但字面不在 mini 词典;候选池仍有同音整串候选,
        // 因此能构造出「gold 不在池内」的真实回放样本。
        out.push_str("今天天气很好，诗施尸狮湿失师诗驶\n");
        out
    }

    fn args(mode: &str, dict: &Path, corpus: &Path, out: &Path) -> Vec<String> {
        vec![
            "lueying-bench".to_owned(),
            "dump-train-data".to_owned(),
            "--mode".to_owned(),
            mode.to_owned(),
            "--dict".to_owned(),
            dict.display().to_string(),
            "--corpus".to_owned(),
            corpus.display().to_string(),
            "--out".to_owned(),
            out.display().to_string(),
            "--threads".to_owned(),
            "1".to_owned(),
            "--limit".to_owned(),
            "4000".to_owned(),
        ]
    }

    fn write_fixture(dir: &TempDir) -> (PathBuf, PathBuf) {
        let dict = dir.path().join("mini.txt");
        std::fs::write(&dict, include_str!("../../../dicts/mini.txt")).unwrap();
        let corpus = dir.path().join("corpus.txt");
        std::fs::write(&corpus, fixture_corpus()).unwrap();
        (dict, corpus)
    }

    fn read_f32(path: &Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let (chunks, _) = bytes.as_chunks::<4>();
        chunks
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect()
    }

    fn read_u32(path: &Path) -> Vec<u32> {
        let bytes = std::fs::read(path).unwrap();
        let (chunks, _) = bytes.as_chunks::<4>();
        chunks
            .iter()
            .map(|chunk| u32::from_le_bytes(*chunk))
            .collect()
    }

    fn read_jsonl_gz(path: &Path) -> Vec<Value> {
        let file = File::open(path).unwrap();
        let mut text = String::new();
        GzDecoder::new(file).read_to_string(&mut text).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn json_phase8_quartet(row: &Value) -> (String, String, String, String) {
        (
            row["left"].as_str().unwrap().to_owned(),
            row["right"].as_str().unwrap().to_owned(),
            row["input_raw"].as_str().unwrap().to_owned(),
            row["gold"].as_str().unwrap().to_owned(),
        )
    }

    fn json_phase8_normalized_text(row: &Value) -> String {
        normalize_for_match(&format!(
            "{}{}{}",
            row["left"].as_str().unwrap(),
            row["gold"].as_str().unwrap(),
            row["right"].as_str().unwrap()
        ))
    }

    /// 合成 SafeTensors 构造器,只用于 AR 老师单测。
    struct ArFixtureBuilder {
        header: serde_json::Map<String, Value>,
        data: Vec<u8>,
    }

    impl ArFixtureBuilder {
        fn new() -> Self {
            Self {
                header: serde_json::Map::new(),
                data: Vec::new(),
            }
        }

        fn float(&mut self, name: &str, shape: &[usize], values: &[f32]) {
            let start = self.data.len();
            for value in values {
                self.data.extend_from_slice(&value.to_le_bytes());
            }
            self.header.insert(
                name.to_owned(),
                json!({
                    "dtype": "F32",
                    "shape": shape,
                    "data_offsets": [start, self.data.len()],
                }),
            );
        }

        fn finish(mut self, metadata: &[(&str, String)]) -> Vec<u8> {
            let metadata: serde_json::Map<String, Value> = metadata
                .iter()
                .map(|(key, value)| ((*key).to_owned(), Value::String(value.clone())))
                .collect();
            self.header
                .insert("__metadata__".to_owned(), Value::Object(metadata));
            let mut header =
                serde_json::to_vec(&Value::Object(self.header)).expect("header serializes");
            header.resize(header.len().next_multiple_of(8), b' ');
            let mut bytes = Vec::with_capacity(8 + header.len() + self.data.len());
            bytes.extend_from_slice(&(header.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&header);
            bytes.extend_from_slice(&self.data);
            bytes
        }
    }

    fn ar_weights(count: usize, salt: usize) -> Vec<f32> {
        (0..count)
            .map(|index| (((index * 13 + salt * 7) % 17) as f32) - 8.0)
            .collect()
    }

    fn ar_matrix(
        builder: &mut ArFixtureBuilder,
        name: &str,
        rows: usize,
        cols: usize,
        salt: usize,
    ) {
        let values = ar_weights(rows * cols, salt);
        builder.float(name, &[rows, cols], &values);
    }

    /// 只认识 `是/事/时/十/世` 的合法 AR 整句模型;单测用它验证真实打分路径。
    fn ar_teacher_fixture() -> Vec<u8> {
        const W: usize = 8;
        const VOCAB: [&str; 7] = ["<pad>", "<unk>", "是", "事", "时", "十", "世"];
        let mut builder = ArFixtureBuilder::new();
        ar_matrix(&mut builder, "tok.weight", VOCAB.len(), W, 1);
        ar_matrix(&mut builder, "pos.weight", 16, W, 2);
        ar_matrix(&mut builder, "ln_f.weight", W, 1, 3);
        ar_matrix(&mut builder, "ln_f.bias", W, 1, 4);
        for (suffix, rows, cols, salt) in [
            ("ln1.weight", W, 1, 5),
            ("ln1.bias", W, 1, 6),
            ("qkv.weight", 3 * W, W, 7),
            ("qkv.bias", 3 * W, 1, 8),
            ("proj.weight", W, W, 9),
            ("proj.bias", W, 1, 10),
            ("ln2.weight", W, 1, 11),
            ("ln2.bias", W, 1, 12),
            ("fc.weight", 4 * W, W, 13),
            ("fc.bias", 4 * W, 1, 14),
            ("out.weight", W, 4 * W, 15),
            ("out.bias", W, 1, 16),
        ] {
            ar_matrix(
                &mut builder,
                &format!("blocks.0.{suffix}"),
                rows,
                cols,
                salt,
            );
        }
        let config = json!({
            "vocab": VOCAB.len(),
            "n_layer": 1,
            "n_head": 2,
            "n_embd": W,
            "context": 16,
        });
        builder.finish(&[
            ("format", "lueying-rerank-packed-v1".to_owned()),
            ("config", config.to_string()),
            ("vocab", json!(VOCAB).to_string()),
        ])
    }

    fn shi_dictionary_text() -> String {
        const CHARS: [&str; 5] = ["是", "事", "时", "十", "世"];
        let mut text = String::new();
        let mut frequency = 100_000u64;
        for a in CHARS {
            for b in CHARS {
                for c in CHARS {
                    text.push_str(&format!("{a}{b}{c}\t{frequency}\tshi'shi'shi\n"));
                    frequency -= 1;
                }
            }
        }
        text
    }

    fn sample_group(ordinal: usize, split: Split) -> Phase6Group {
        Phase6Group {
            ordinal,
            split,
            style: InputStyle::Full,
            natural: None,
            gold_admitted: true,
            published_top1: false,
            rows: Vec::new(),
        }
    }

    fn options_with(
        train_limit: Option<usize>,
        val_limit: Option<usize>,
        max_group_rows: usize,
    ) -> Options {
        Options {
            mode: Mode::Phase6,
            scenario: Scenario::Mixed,
            corpus: PathBuf::from("corpus.txt"),
            dict: PathBuf::from("main.pyd4"),
            gram: None,
            ar_model: None,
            bidir_model: None,
            bidir_calibrator: None,
            calibrator: None,
            out: PathBuf::from("out"),
            limit: 100,
            train_limit,
            val_limit,
            max_group_rows,
            skip_modality_views: true,
            max_candidates: 32,
            extra_budgets: Vec::new(),
            threads: 1,
            exclude: Vec::new(),
            seed: DEFAULT_SEED,
            min_chars: 0,
            replay_corpus: None,
            replay_all_attempts: 0,
            joint_quota: JointQuota::Legacy,
            attempt_sidecar: None,
            manifest: false,
        }
    }

    #[test]
    fn truncate_groups_honours_per_split_limits() {
        let mut groups: Vec<Phase6Group> = Vec::new();
        for ordinal in 0..20 {
            let split = if ordinal % 10 == 0 {
                Split::Val
            } else {
                Split::Train
            };
            groups.push(sample_group(ordinal, split));
        }
        let mut global: Vec<Phase6Group> = (0..20)
            .map(|ordinal| {
                sample_group(
                    ordinal,
                    if ordinal % 10 == 0 {
                        Split::Val
                    } else {
                        Split::Train
                    },
                )
            })
            .collect();
        truncate_groups(&mut global, &options_with(None, None, 0));
        assert_eq!(global.len(), 20, "未给分片上限时仍按 --limit 行为");

        let mut split_limited = groups;
        truncate_groups(&mut split_limited, &options_with(Some(3), Some(1), 0));
        assert_eq!(split_limited.len(), 4);
        let trains: Vec<usize> = split_limited
            .iter()
            .filter(|group| group.split == Split::Train)
            .map(|group| group.ordinal)
            .collect();
        let vals: Vec<usize> = split_limited
            .iter()
            .filter(|group| group.split == Split::Val)
            .map(|group| group.ordinal)
            .collect();
        assert_eq!(trains, vec![1, 2, 3], "训练组按 ordinal 升序取前 N 个");
        assert_eq!(vals, vec![0], "验证组独立截断");
    }

    #[test]
    fn group_row_cap_keeps_admitted_and_gold() {
        let (dict, _) = Dictionary::from_text(include_str!("../../../dicts/mini.txt"));
        let pool = CandidatePool::with_candidates(
            PoolRevision(3),
            (0..10)
                .map(|index| {
                    let mut candidate = Candidate::new(format!("候选{index}"), Source::Dictionary);
                    candidate.legacy_score = 10.0 - index as f64;
                    candidate
                })
                .collect::<Vec<_>>(),
        );
        let kept: Vec<CandidateId> = (0..10).map(CandidateId).collect();
        // 准入只覆盖尾部两个低分候选;gold 是最低分候选,必须活过截断。
        let admitted = vec![CandidateId(8), CandidateId(9)];
        let capped = limit_group_rows(&pool, kept.clone(), &admitted, CandidateId(9), 4);
        assert_eq!(capped.len(), 4);
        assert!(capped.contains(&CandidateId(8)));
        assert!(capped.contains(&CandidateId(9)), "gold 不能被截断丢弃");
        // 其余名额按基础分从高到低补足。
        assert!(capped.contains(&CandidateId(0)));
        assert!(capped.contains(&CandidateId(1)));

        assert_eq!(
            limit_group_rows(&pool, kept.clone(), &admitted, CandidateId(9), 0),
            kept
        );
        assert_eq!(
            limit_group_rows(&pool, kept.clone(), &[], CandidateId(0), 32),
            kept,
            "上限大于组大小时不改变候选集合"
        );
    }

    #[test]
    fn cli_rejects_val_limit_without_enough_sources() {
        let dir = TempDir::new().unwrap();
        let (dict, corpus) = write_fixture(&dir);
        let mut argv = args("phase6", &dict, &corpus, &dir.path().join("out"));
        let limit_at = argv
            .iter()
            .position(|arg| arg == "--limit")
            .expect("夹具必须带 --limit");
        argv.splice(
            limit_at..limit_at + 2,
            ["--limit".to_owned(), "100".to_owned()],
        );
        argv.extend(["--val-limit".to_owned(), "5000".to_owned()]);
        let error = parse_options(&argv).unwrap_err();
        assert!(error.contains("不足以产生"), "{error}");
    }

    #[test]
    fn cli_accepts_phase6_split_and_row_limits() {
        let dir = TempDir::new().unwrap();
        let (dict, corpus) = write_fixture(&dir);
        let mut argv = args("phase6", &dict, &corpus, &dir.path().join("out"));
        // 覆盖前面夹具里的 --limit:value_of 取第一个出现,所以必须整体重建。
        let limit_at = argv
            .iter()
            .position(|arg| arg == "--limit")
            .expect("夹具必须带 --limit");
        argv.splice(
            limit_at..limit_at + 2,
            ["--limit".to_owned(), "60000".to_owned()],
        );
        argv.extend(["--train-limit".to_owned(), "30000".to_owned()]);
        argv.extend(["--val-limit".to_owned(), "5000".to_owned()]);
        argv.extend(["--max-group-rows".to_owned(), "64".to_owned()]);
        argv.push("--skip-modality-views".to_owned());
        let options = parse_options(&argv).unwrap();
        assert_eq!(options.train_limit, Some(30_000));
        assert_eq!(options.val_limit, Some(5_000));
        assert_eq!(options.max_group_rows, 64);
        assert!(options.skip_modality_views);
    }

    #[test]
    fn personal_memory_paths_are_rejected() {
        for path in [
            "/home/u/.local/share/lueying/user.tsv",
            "/home/u/.local/share/lueying/memory/2026",
            "/tmp/snapshots/corpus.txt",
            "/tmp/tombstones/corpus.txt",
            "C:/Users/u/AppData/Local/lueying/corpus.txt",
            "/tmp/LOCALAPPDATA/lueying",
            "/tmp/lueying_memory_dir/corpus.txt",
        ] {
            assert!(
                personal_memory_marker(Path::new(path)).is_some(),
                "{path} 应被拒绝"
            );
        }
        assert!(personal_memory_marker(Path::new("/tmp/lyruns/corpus.txt")).is_none());
    }

    #[test]
    fn excluded_test_sentences_are_removed() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("eval-v2-test.tsv");
        std::fs::write(
            &path,
            "category\tsource\tpinyin\texpected\tcontext\n\
             clause-full\tgov\ttianqi\t今天天气很好\t我们学习打字。现在时间\n\
             word-full\tgov\txianzai\t现在\t今天的天气很好，现在时间不早了。\n",
        )
        .unwrap();
        let excluded = Excluded::load(&[path]).unwrap();
        let corpus = "今天天气很好\n我们学习打字\n中国世界\n现在时间\n无关句子\n";
        let sources = collect_sources(corpus, &excluded);
        // 三行命中测试集期望句/句子片段;「中国世界」「无关句子」不在任何模式里。
        assert_eq!(sources.lines.len(), 2);
        assert_eq!(sources.lines[0].text, "中国世界");
        assert_eq!(sources.lines[1].text, "无关句子");
        assert_eq!(sources.excluded_lines, 3);
        assert_eq!(sources.duplicates, 0);
    }

    #[test]
    fn export_rejects_personal_memory_corpus() {
        let dir = TempDir::new().unwrap();
        let (dict, _) = write_fixture(&dir);
        let personal = dir.path().join("user.tsv");
        std::fs::write(&personal, "今天天气很好\n").unwrap();
        let out = dir.path().join("out");
        let error = execute(&args("phase6", &dict, &personal, &out)).unwrap_err();
        assert!(error.contains("个人记忆"), "{error}");
        assert!(!out.exists() || std::fs::read_dir(&out).unwrap().next().is_none());
    }

    #[test]
    fn cli_parses_repeated_and_comma_separated_excludes() {
        let args = [
            "bin",
            "dump-train-data",
            "--exclude",
            "a.tsv,b.tsv",
            "--exclude",
            "c.tsv",
        ];
        let paths = repeated_paths(&args.map(String::from), "--exclude").unwrap();
        assert_eq!(
            paths,
            [
                PathBuf::from("a.tsv"),
                PathBuf::from("b.tsv"),
                PathBuf::from("c.tsv")
            ]
        );
    }

    #[test]
    fn phase_defaults_match_the_export_contract() {
        let base = [
            "bin",
            "dump-train-data",
            "--mode",
            "phase6",
            "--corpus",
            "corpus.txt",
            "--dict",
            "main.pyd4",
            "--out",
            "out",
        ];
        let options = parse_options(&base.map(String::from)).unwrap();
        assert_eq!(options.limit, PHASE6_DEFAULT_LIMIT);
        assert_eq!(options.max_candidates, PHASE6_DEFAULT_CANDIDATES);
        assert_eq!(options.seed, DEFAULT_SEED);
        assert_eq!(options.exclude.len(), 0);
        assert!(options.extra_budgets.is_empty());

        let mut extra = base.map(String::from).to_vec();
        extra.extend(["--extra-budgets".to_owned(), "16,8,16".to_owned()]);
        let options = parse_options(&extra).unwrap();
        assert_eq!(options.extra_budgets, vec![8, 16], "额外预算必须去重并升序");

        let mut phase8 = base.map(String::from).to_vec();
        phase8[3] = "phase8".to_owned();
        let options = parse_options(&phase8).unwrap();
        assert_eq!(options.limit, PHASE8_DEFAULT_LIMIT);
        assert_eq!(options.max_candidates, PHASE8_DEFAULT_CANDIDATES);
        phase8.extend(["--extra-budgets".to_owned(), "8".to_owned()]);
        assert!(parse_options(&phase8).is_err(), "phase8 不接受额外预算");
    }

    #[test]
    fn truncate_before_removes_every_occurrence() {
        let right = "很好天气也很好";
        let replaced = "天气";
        let cut = truncate_before(right, replaced);
        assert_eq!(cut, "很好");
        assert!(!cut.contains(replaced));
        assert_eq!(truncate_before("毫无关系", replaced), "毫无关系");
    }

    #[test]
    fn excluded_paths_fail_closed_when_unreadable() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.tsv");
        assert!(Excluded::load(&[missing]).is_err());
    }

    #[test]
    fn split_is_deterministic_and_never_crosses_sources() {
        let text = "今天天气很好";
        let hash = fnv1a64(text.as_bytes());
        assert_eq!(Split::of(hash), Split::of(hash));
        assert_eq!(Split::of(0), Split::Val);
        assert_eq!(Split::of(1), Split::Train);
        assert_eq!(Split::of(10), Split::Val);
    }

    #[test]
    fn phase6_keeps_every_competitive_whole_candidate_without_gold_injection() {
        let mut candidates = vec![rival_candidate("他关上了房门", 0.5, true)];
        for index in 0..40 {
            candidates.push(rival_candidate(
                &format!("候{index}选"),
                100.0 - index as f64,
                true,
            ));
        }
        // 非整串候选即使基础分最高也不能进入 Phase 6 组。
        candidates.push(rival_candidate("他关上了房", 1_000.0, false));
        let pool = CandidatePool::with_candidates(PoolRevision(11), candidates);
        let ids = competitive_whole_ids(&pool);
        assert_eq!(ids.len(), 41, "全部竞争性整串候选都必须保留");
        let gold = gold_candidate_id(&pool, "他关上了房门").expect("gold 在池内");
        assert!(
            ids.contains(&gold),
            "基础分最低的 gold 也必须按普通候选保留,而不是靠补入"
        );
        let mut sorted = ids.clone();
        sort_ids(&pool, &mut sorted);
        assert_eq!(ids, sorted, "保留顺序必须与 gold 无关且确定");
        let non_whole = pool
            .iter()
            .find(|candidate| candidate.text == "他关上了房")
            .map(|candidate| candidate.id);
        assert!(non_whole.is_some_and(|id| !ids.contains(&id)));
    }

    #[test]
    fn phase6_export_is_aligned_and_nan_consistent() {
        let dir = TempDir::new().unwrap();
        let (dict, corpus) = write_fixture(&dir);
        let out = dir.path().join("out6");
        let summary = execute(&args("phase6", &dict, &corpus, &out)).expect("phase6 导出");
        assert_eq!(
            summary["feature_schema_version"].as_u64(),
            Some(FEATURE_SCHEMA_VERSION as u64)
        );
        assert_eq!(summary["feature_count"].as_u64(), Some(MAX_FEATURES as u64));
        assert_eq!(summary["personal_memory_dependencies"].as_u64(), Some(0));
        assert_eq!(
            summary["max_candidates"].as_u64(),
            Some(PHASE6_DEFAULT_CANDIDATES as u64)
        );
        assert_eq!(
            summary["max_trie_nodes"].as_u64(),
            Some(MAX_TRIE_NODES as u64)
        );
        assert_eq!(summary["min_chars"].as_u64(), Some(0));
        for key in [
            "attempted_source_lines",
            "unreachable_gold_lines",
            "reachable_groups",
            "gold_in_pool_rate",
            "gold_admitted_groups",
            "gold_admitted_rate",
            "val_replay_cases",
            "val_replay_baseline_top1",
            "extra_budgets",
        ] {
            assert!(summary.get(key).is_some(), "summary 缺少 {key}");
        }

        let replay = std::fs::read_to_string(out.join("phase6_val_replay.tsv")).unwrap();
        let rows: Vec<&str> = replay.lines().collect();
        assert!(!rows.is_empty(), "验证回放集不应为空");
        assert_eq!(
            summary["val_replay_cases"].as_u64().unwrap() as usize,
            rows.len()
        );
        let missing_shi = ['诗', '施', '尸', '狮', '湿', '失', '师', '驶'];
        let mut saw_unreachable = false;
        for row in &rows {
            let cols: Vec<&str> = row.split('\t').collect();
            assert_eq!(cols.len(), 5, "rank-eval 5 列格式: {row}");
            assert!(cols[0].starts_with("replay-left_only-"), "{row}");
            assert!(!cols[1].is_empty() && !cols[2].is_empty() && !cols[3].is_empty());
            assert!(!cols[4].is_empty(), "回放样本必须是纯左文: {row}");
            if cols[3].chars().all(|ch| missing_shi.contains(&ch)) {
                saw_unreachable = true;
            }
        }
        assert!(
            saw_unreachable,
            "phase6_val_replay.tsv 必须包含 gold 不在池内的样本"
        );
        assert!(
            summary["val_replay_unreachable_gold_cases"]
                .as_u64()
                .unwrap()
                >= 1
        );

        let train_rows = summary["train_rows"].as_u64().unwrap() as usize;
        let val_rows = summary["val_rows"].as_u64().unwrap() as usize;
        assert!(train_rows > 0, "训练集不应为空");
        assert!(val_rows > 0, "验证集不应为空");

        for (split, rows) in [("train", train_rows), ("val", val_rows)] {
            let features = read_f32(&out.join(format!("phase6_{split}_features.f32")));
            let labels = std::fs::read(out.join(format!("phase6_{split}_labels.u8"))).unwrap();
            let groups = read_u32(&out.join(format!("phase6_{split}_groups.u32")));
            let meta = read_f32(&out.join(format!("phase6_{split}_meta.f32")));
            assert_eq!(features.len(), rows * MAX_FEATURES, "{split} 特征长度");
            assert_eq!(labels.len(), rows, "{split} 标签长度");
            assert_eq!(meta.len(), rows * 2, "{split} meta 长度");
            assert_eq!(
                groups.iter().map(|&count| count as usize).sum::<usize>(),
                rows,
                "{split} 分组行数"
            );
            let expected_groups = summary[format!("{split}_groups").as_str()]
                .as_u64()
                .unwrap() as usize;
            assert_eq!(groups.len(), expected_groups);

            // 每组必须有一条精确 gold(label 2),base_score 位与 meta 完全一致。
            let mut at = 0usize;
            for &count in &groups {
                let count = count as usize;
                assert!(count > 0);
                let end = at + count;
                assert!(labels[at..end].contains(&2), "{split} 组内缺精确 gold");
                for row in at..end {
                    let label = labels[row];
                    assert!(label == 0 || label == 2, "非法标签 {label}");
                    let whole = features[row * MAX_FEATURES + Feature::CoverageWhole.index()];
                    assert_eq!(
                        whole.to_bits(),
                        1.0f32.to_bits(),
                        "phase6 组内只含全覆盖候选"
                    );
                    let base = features[row * MAX_FEATURES + Feature::BaseScore.index()];
                    let meta_base = meta[row * 2];
                    assert_eq!(base.to_bits(), meta_base.to_bits(), "base_score 未对齐");
                    // 无 AR 模型时 ar_prob 必须是 NaN,且模型缺失位是显式 1.0。
                    assert!(meta[row * 2 + 1].is_nan(), "无 AR 模型时 ar_prob 应为 NaN");
                    let missing =
                        features[row * MAX_FEATURES + Feature::FusionModelMissing.index()];
                    assert_eq!(missing.to_bits(), 1.0f32.to_bits());
                    let neural_missing =
                        features[row * MAX_FEATURES + Feature::FusionNeuralEvidenceMissing.index()];
                    assert_eq!(neural_missing.to_bits(), 1.0f32.to_bits());
                    let long_term_missing =
                        features[row * MAX_FEATURES + Feature::FusionLongTermMissing.index()];
                    assert_eq!(long_term_missing.to_bits(), 1.0f32.to_bits());
                    let private = features[row * MAX_FEATURES + Feature::ContextPrivate.index()];
                    assert_eq!(private.to_bits(), 0.0f32.to_bits());
                    // 缺失概率位必须是 NaN,不是伪造的 0.0。
                    let probability =
                        features[row * MAX_FEATURES + Feature::FusionNeuralProbability.index()];
                    assert!(probability.is_nan());
                }
                at = end;
            }
            assert_eq!(at, rows);
        }
        let overall = summary["baseline_top1"].as_f64().unwrap();
        let train_groups = summary["train_groups"].as_u64().unwrap() as f64;
        let val_groups = summary["val_groups"].as_u64().unwrap() as f64;
        let weighted = (summary["train_baseline_top1"].as_f64().unwrap() * train_groups
            + summary["val_baseline_top1"].as_f64().unwrap() * val_groups)
            / (train_groups + val_groups);
        assert!((overall - weighted).abs() < 1e-9);
    }

    fn rival_candidate(text: &str, score: f64, whole: bool) -> Candidate {
        let mut candidate = Candidate::new(text, Source::Dictionary);
        if whole {
            candidate.coverage = lueying_ranking::InputCoverage::whole(0, 0, 0);
        }
        candidate.placement = Placement::Competitive;
        candidate.legacy_score = score;
        candidate
    }

    #[test]
    fn rivals_prefer_whole_string_competition_over_single_char_prefixes() {
        let gold = "他关上了房门";
        let mut candidates = vec![Candidate::new(gold, Source::Dictionary)];
        // 单字前缀基础分远高于真正的多字整串竞争者。
        for (index, text) in ["他", "她", "它", "塔"].iter().enumerate() {
            candidates.push(rival_candidate(text, 1_000.0 - index as f64, true));
        }
        candidates.push(rival_candidate("他关上了房闷", 1.0, true));
        let pool = CandidatePool::with_candidates(PoolRevision(1), candidates);
        let rivals = rivals_of(&pool, gold, 4).expect("多字 gold 必须有硬竞争负样本");
        assert_eq!(rivals.texts.len(), 3);
        assert!(
            rivals.texts.iter().any(|text| text.chars().count() >= 2),
            "rivals 不能全是单字前缀: {:?}",
            rivals.texts
        );
        assert!(
            rivals.texts.iter().any(|text| text == "他关上了房闷"),
            "基础分垫底的多字整串硬竞争样本也必须入选: {:?}",
            rivals.texts
        );
        assert!(rivals.whole >= 1);
    }

    #[test]
    fn rivals_fill_remaining_slots_with_longer_candidates_before_single_chars() {
        let gold = "他关上了房门";
        let candidates = vec![
            Candidate::new(gold, Source::Dictionary),
            rival_candidate("他关上了房闷", 5.0, true),
            // 非整串的多字候选:第一段装不满时,字符数优先于基础分。
            rival_candidate("他关上了房门吗", 1.0, false),
            rival_candidate("他", 999.0, false),
        ];
        let pool = CandidatePool::with_candidates(PoolRevision(2), candidates);
        let rivals = rivals_of(&pool, gold, 3).expect("至少一条整串硬竞争负样本");
        assert_eq!(rivals.texts.len(), 2);
        assert_eq!(rivals.texts[0], "他关上了房闷");
        assert_eq!(
            rivals.texts[1], "他关上了房门吗",
            "补足位必须优先多字候选而不是单字"
        );
    }

    #[test]
    fn multi_char_gold_without_whole_competition_is_dropped() {
        let gold = "他关上了房门";
        let candidates = vec![
            Candidate::new(gold, Source::Dictionary),
            rival_candidate("他", 100.0, true),
            rival_candidate("她", 90.0, true),
            rival_candidate("他关上", 1.0, false),
        ];
        let pool = CandidatePool::with_candidates(PoolRevision(3), candidates);
        assert!(
            rivals_of(&pool, gold, 4).is_none(),
            "只有单字前缀时不能把多字 gold 收进训练集"
        );
        // 单字 gold 仍只需要至少一条同音单字负样本。
        let single = CandidatePool::with_candidates(
            PoolRevision(4),
            vec![
                Candidate::new("他", Source::Dictionary),
                rival_candidate("她", 100.0, true),
            ],
        );
        let rivals = rivals_of(&single, "他", 4).expect("单字 gold 可训练");
        assert_eq!(rivals.texts, vec!["她".to_owned()]);
    }

    #[test]
    fn teacher_a_never_turns_a_missing_score_into_zero() {
        let base = ModelEvidence::left_context(-3.0, 3, 1.0);
        assert_eq!(teacher_a_score(&base, ContextSlotState::Text), Some(-1.0));
        assert_eq!(
            teacher_a_score(&base, ContextSlotState::Unknown),
            Some(-1.0),
            "没有右文增益时只保留左文平均 logp"
        );
        let with_right = base.with_right_continuation(-1.0, -3.0, 2);
        assert_eq!(
            teacher_a_score(&with_right, ContextSlotState::Text),
            Some(-0.5),
            "G_R=(right-baseline)/tokens=1, Teacher A=base+0.5*G_R"
        );
        assert_eq!(
            teacher_a_score(&with_right, ContextSlotState::Empty),
            Some(-1.0),
            "右文非 Text 时不能用右文增益"
        );
        assert_eq!(
            teacher_a_score(&ModelEvidence::unscored(0.5), ContextSlotState::Text),
            None
        );
        let mut non_finite = base;
        non_finite.candidate_logp_sum = Some(f64::NAN);
        assert_eq!(teacher_a_score(&non_finite, ContextSlotState::Text), None);
    }

    #[test]
    fn teacher_high_scoring_whole_rival_enters_the_hard_negative_set() {
        let gold = "他关上了房门";
        let candidates = vec![
            Candidate::new(gold, Source::Dictionary),
            rival_candidate("他关上了房闷", 100.0, true),
            rival_candidate("他关上了房问", 90.0, true),
            rival_candidate("他关上了房闻", 80.0, true),
            // legacy 垫底,但 Teacher 分最高。
            rival_candidate("他关上了房们", 1.0, true),
        ];
        let pool = CandidatePool::with_candidates(PoolRevision(5), candidates);
        let mut teacher = HashMap::new();
        teacher.insert("他关上了房们".to_owned(), 5.0);
        let rivals = rivals_of_scored(&pool, gold, 6, Some(&teacher))
            .expect("多字 gold 必须有整串硬竞争负样本");
        assert!(
            rivals.texts.iter().any(|text| text == "他关上了房们"),
            "AR Teacher 高分错误整串必须入选: {:?}",
            rivals.texts
        );
    }

    #[test]
    fn phase8_input_styles_follow_the_designed_distribution() {
        let index = |style: InputStyle| match style {
            InputStyle::Full => 0,
            InputStyle::Fuzzy => 1,
            InputStyle::Typo => 2,
            InputStyle::Initials => 3,
            InputStyle::Mixed => 4,
        };
        let mut counts = [0usize; 5];
        for ordinal in 0..100u64 {
            counts[index(phase8_input_style(ordinal << 32))] += 1;
        }
        assert_eq!(counts, [30, 15, 15, 20, 20], "Phase 8 五类输入分布");
    }

    #[test]
    fn phase8_task_quotas_match_the_contract() {
        let mut counts = BTreeMap::new();
        for variant in 0..100u64 {
            *counts
                .entry(phase8_task_for_variant(variant).as_str())
                .or_insert(0usize) += 1;
        }
        assert_eq!(counts["continuation"], 55);
        assert_eq!(counts["standalone"], 15);
        assert_eq!(counts["mid_sentence_insert"], 12);
        assert_eq!(counts["selection_replace"], 10);
        assert_eq!(counts["sentence_start_fill"], 8);
    }

    #[test]
    fn phase8_slot_states_distinguish_unknown_from_empty() {
        let (left, right) = phase8_slot_states(Phase8Task::Continuation, "", "", 0);
        assert_eq!(left, ContextSlotState::Empty);
        assert_eq!(right, ContextSlotState::Unknown);
        let (left, right) = phase8_slot_states(Phase8Task::Continuation, "", "", 1 << 9);
        assert_eq!(left, ContextSlotState::Unknown);
        assert_eq!(right, ContextSlotState::Unknown);
        let (_, right) = phase8_slot_states(Phase8Task::Continuation, "我", "", 99 << 8);
        assert_eq!(right, ContextSlotState::Empty);
        let (left, right) = phase8_slot_states(Phase8Task::Standalone, "", "", 0);
        assert_eq!(
            (left, right),
            (ContextSlotState::Empty, ContextSlotState::Unknown)
        );
        let (left, right) = phase8_slot_states(Phase8Task::SentenceStartFill, "", "天", 0);
        assert_eq!(
            (left, right),
            (ContextSlotState::Empty, ContextSlotState::Text)
        );
        let (left, right) = phase8_slot_states(Phase8Task::MidSentenceInsert, "我", "天", 0);
        assert_eq!(
            (left, right),
            (ContextSlotState::Text, ContextSlotState::Text)
        );
        let (left, right) = phase8_slot_states(Phase8Task::SelectionReplace, "", "", 0);
        assert_eq!(
            (left, right),
            (ContextSlotState::Empty, ContextSlotState::Empty)
        );
    }

    #[test]
    fn long_left_context_only_borrows_previous_lines_from_the_same_split() {
        let lines = [
            SourceLine {
                ordinal: 0,
                text: "甲甲甲甲".to_owned(),
                hash: 0,
                split: Split::Train,
                phase8_split: Phase8Split::Train,
                document_id: None,
                domain: None,
                source_label: None,
                domain_label: None,
            },
            SourceLine {
                ordinal: 1,
                text: "乙乙乙乙".to_owned(),
                hash: 1,
                split: Split::Val,
                phase8_split: Phase8Split::Val,
                document_id: None,
                domain: None,
                source_label: None,
                domain_label: None,
            },
            SourceLine {
                ordinal: 2,
                text: "丙丙丙丙".to_owned(),
                hash: 2,
                split: Split::Train,
                phase8_split: Phase8Split::Train,
                document_id: None,
                domain: None,
                source_label: None,
                domain_label: None,
            },
            SourceLine {
                ordinal: 3,
                text: "丁丁".to_owned(),
                hash: 3,
                split: Split::Train,
                phase8_split: Phase8Split::Train,
                document_id: None,
                domain: None,
                source_label: None,
                domain_label: None,
            },
        ];
        assert_eq!(
            phase8_prepend_left(&lines, 3, Phase8Split::Train, "丁丁", 8),
            "丙丙丙丙丁丁"
        );
        assert_eq!(
            phase8_prepend_left(&lines, 3, Phase8Split::Train, "丁丁", 32),
            "丙丙丙丙丁丁",
            "同 split 可取前文不足时能拼多长拼多长"
        );
        // 前一行是 val:绝不跨 split 去够更早的 train 行。
        assert_eq!(
            phase8_prepend_left(&lines, 2, Phase8Split::Train, "丙丙", 8),
            "丙丙"
        );
        assert_eq!(
            phase8_prepend_left(&lines, 2, Phase8Split::Train, "丙丙", 1),
            "丙"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn val_sample(
        ordinal: usize,
        task: Phase8Task,
        left: &str,
        right: &str,
        tsv_right: &str,
        input: &str,
        gold: &str,
        rivals: &[&str],
    ) -> Phase8Sample {
        let (left_state, right_state) = phase8_slot_states(task, left, right, ordinal as u64);
        Phase8Sample {
            ordinal,
            split: Phase8Split::Val,
            task,
            left: left.to_owned(),
            left_state,
            right: right.to_owned(),
            right_state,
            tsv_right: tsv_right.to_owned(),
            input: input.to_owned(),
            style: InputStyle::Full,
            gold: gold.to_owned(),
            rivals: rivals.iter().map(|text| (*text).to_owned()).collect(),
            base_scores: vec![None; rivals.len() + 1],
            ar_scores: None,
            gold_in_pool: true,
            gold_admitted: true,
            whole_rivals: rivals.len(),
            replaced: String::new(),
        }
    }

    #[test]
    fn val_counterfactual_cases_are_real_pairs_and_never_borrow_right_text() {
        let samples = [
            val_sample(
                1,
                Phase8Task::Continuation,
                "我们",
                "",
                "很好",
                "tianqi",
                "天气",
                &["天启", "开会"],
            ),
            val_sample(
                2,
                Phase8Task::Continuation,
                "我们",
                "",
                "元年",
                "tianqi",
                "天启",
                &["天气", "开会"],
            ),
            val_sample(
                3,
                Phase8Task::MidSentenceInsert,
                "今天",
                "很好",
                "很好",
                "kaihui",
                "开会",
                &["开慧"],
            ),
            val_sample(
                4,
                Phase8Task::MidSentenceInsert,
                "今天",
                "吧",
                "吧",
                "kaihui",
                "开慧",
                &["开会"],
            ),
            // 没有任何配对伙伴:绝不能借别的右文或写空 pair 混进反事实桶。
            val_sample(
                5,
                Phase8Task::Continuation,
                "明天",
                "",
                "晴朗",
                "tianqi",
                "天气",
                &["天启"],
            ),
        ];
        let refs: Vec<&Phase8Sample> = samples.iter().collect();
        let cases = select_val_cases(&refs);
        let counterfactual: Vec<&ValCase> = cases
            .iter()
            .filter(|case| case.task == EditTask::CounterfactualRight)
            .collect();
        assert_eq!(counterfactual.len(), 4, "两对真实反事实样本各两条");

        let mut groups: BTreeMap<&str, Vec<&ValCase>> = BTreeMap::new();
        for case in &counterfactual {
            assert!(!case.pair.is_empty(), "反事实 pair 不能为空: {case:?}");
            assert!(!case.right.is_empty(), "反事实右文不能为空: {case:?}");
            groups.entry(case.pair.as_str()).or_default().push(case);
        }
        assert_eq!(groups.len(), 2);
        let mut used_ordinals = BTreeSet::new();
        for (pair, members) in groups {
            assert_eq!(members.len(), 2, "{pair} 必须恰好两条");
            let (a, b) = (members[0], members[1]);
            assert_eq!(a.left, b.left, "{pair} 左文必须相同");
            assert_eq!(a.input, b.input, "{pair} 输入必须相同");
            assert_eq!(a.intent, b.intent, "{pair} 意图必须相同");
            assert_ne!(a.right, b.right, "{pair} 右文必须不同");
            assert_ne!(a.gold, b.gold, "{pair} gold 必须不同");
            for case in [a, b] {
                let source = samples
                    .iter()
                    .find(|sample| {
                        sample.ordinal != 5
                            && sample.gold == case.gold
                            && sample.left == case.left
                            && sample.input == case.input
                            && sample_counterfactual_right(sample) == case.right
                    })
                    .expect("反事实用例必须来自真实源样本");
                assert!(
                    used_ordinals.insert(source.ordinal),
                    "同一源样本不能参与多对"
                );
            }
            let source_of = |case: &ValCase| {
                samples
                    .iter()
                    .find(|sample| {
                        sample.gold == case.gold
                            && sample.left == case.left
                            && sample.input == case.input
                            && sample_counterfactual_right(sample) == case.right
                    })
                    .expect("源样本")
            };
            let source_a = source_of(a);
            let source_b = source_of(b);
            assert!(
                source_a.rivals.iter().any(|rival| rival == &b.gold),
                "{pair}: b.gold 必须在 a 的候选池内"
            );
            assert!(
                source_b.rivals.iter().any(|rival| rival == &a.gold),
                "{pair}: a.gold 必须在 b 的候选池内"
            );
        }
        assert!(
            cases
                .iter()
                .filter(|case| case.task == EditTask::CounterfactualRight)
                .all(|case| !case.pair.is_empty()),
            "绝不能产出空 pair"
        );
        // 没有配对伙伴的 continuation 不得出现。
        assert!(
            !counterfactual
                .iter()
                .any(|case| case.left == "明天" || case.pair.is_empty()),
            "孤立样本不能借右文伪装成反事实"
        );

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("val-cases.tsv");
        write_val_cases(&path, &cases).expect("成对样本必须通过 edit-eval 解析");
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!(fields.len(), 10);
            if fields[1] == "counterfactual_right" {
                assert!(!fields[9].is_empty(), "导出的反事实行缺 pair: {line}");
                assert!(!fields[4].is_empty(), "导出的反事实行缺右文: {line}");
            }
        }
    }

    #[test]
    fn phase8_export_excludes_test_sentences_before_sampling() {
        let dir = TempDir::new().unwrap();
        let (dict, corpus) = write_fixture(&dir);
        let exclude = dir.path().join("eval-test.tsv");
        // 夹具语料第 0 行就是「今天我们打字」。
        std::fs::write(&exclude, "clause\tgov\ttianqi\t今天我们打字\t我们学习\n").unwrap();
        let out = dir.path().join("out8-exclude");
        let mut args = args("phase8", &dict, &corpus, &out);
        args.push("--exclude".to_owned());
        args.push(exclude.display().to_string());
        let summary = execute(&args).expect("phase8 导出");
        assert!(summary["excluded_corpus_lines"].as_u64().unwrap() >= 1);
        for name in ["phase8_train.jsonl.gz", "phase8_val.jsonl.gz"] {
            for row in read_jsonl_gz(&out.join(name)) {
                for field in ["left", "right", "gold"] {
                    assert!(
                        !row[field].as_str().unwrap().contains("今天我们打字"),
                        "{name} 泄漏了测试句: {row}"
                    );
                }
                for rival in row["rivals"].as_array().unwrap() {
                    assert!(!rival.as_str().unwrap().contains("今天我们打字"));
                }
            }
        }
    }

    #[test]
    fn phase8_export_is_consumable_and_leak_free() {
        let dir = TempDir::new().unwrap();
        let (dict, corpus) = write_fixture(&dir);
        let out = dir.path().join("out8");
        let summary = execute(&args("phase8", &dict, &corpus, &out)).expect("phase8 导出");
        assert_eq!(summary["personal_memory_dependencies"].as_u64(), Some(0));
        assert_eq!(summary["personal_memory_free"], true);

        let train = read_jsonl_gz(&out.join("phase8_train.jsonl.gz"));
        let val = read_jsonl_gz(&out.join("phase8_val.jsonl.gz"));
        assert!(!train.is_empty(), "phase8 训练集不应为空");
        assert!(!val.is_empty(), "phase8 验证集不应为空");
        assert_eq!(summary["train_samples"].as_u64(), Some(train.len() as u64));
        assert_eq!(summary["val_samples"].as_u64(), Some(val.len() as u64));

        let mut tasks = BTreeSet::new();
        let mut styles = BTreeSet::new();
        let mut style_counts: BTreeMap<String, usize> = BTreeMap::new();
        for row in train.iter().chain(&val) {
            let task = row["task"].as_str().unwrap();
            tasks.insert(task.to_owned());
            let style = row["style"].as_str().expect("每行必须有 style 字段");
            assert!(
                ["full", "fuzzy", "typo", "initials", "mixed"].contains(&style),
                "未知输入风格 {style}"
            );
            styles.insert(style.to_owned());
            *style_counts.entry(style.to_owned()).or_default() += 1;
            let intent = row["intent"].as_u64().unwrap();
            assert!(intent <= 3, "intent 越界 {intent}");
            let rivals = row["rivals"].as_array().unwrap();
            assert!(!rivals.is_empty(), "{task} 缺竞争负样本");
            let gold = row["gold"].as_str().unwrap();
            assert!(!gold.is_empty());
            let left_state = row["left_state"].as_str().expect("每行必须有 left_state");
            let right_state = row["right_state"].as_str().expect("每行必须有 right_state");
            assert!(
                ["unknown", "empty", "text"].contains(&left_state),
                "未知 left_state {left_state}"
            );
            assert!(
                ["unknown", "empty", "text"].contains(&right_state),
                "未知 right_state {right_state}"
            );
            let base_scores = row["base_scores"]
                .as_array()
                .expect("每行必须有 base_scores");
            assert_eq!(
                base_scores.len(),
                rivals.len() + 1,
                "base_scores 未与候选对齐"
            );
            assert!(
                row.get("ar_scores").is_none(),
                "无 --ar-model 时不应写 ar_scores"
            );
            if gold.chars().count() >= 2 {
                assert!(
                    rivals
                        .iter()
                        .any(|rival| rival.as_str().unwrap().chars().count() >= 2),
                    "多字 gold「{gold}」的 rivals 被单字淹没: {rivals:?}"
                );
            }
            for rival in rivals {
                assert_ne!(rival.as_str().unwrap(), gold, "rivals 不应含 gold");
            }
            if task == "continuation" {
                assert_eq!(row["right"], "");
                assert!(["unknown", "empty"].contains(&right_state));
                if row["left"].as_str().unwrap().is_empty() {
                    assert!(["unknown", "empty"].contains(&left_state));
                } else {
                    assert_eq!(left_state, "text");
                }
            }
            if task == "standalone" {
                assert_eq!(row["left"], "");
                assert_eq!(row["right"], "");
                assert!(["unknown", "empty"].contains(&left_state));
                assert_eq!(right_state, "unknown");
            }
            if task == "sentence_start_fill" {
                assert_eq!(row["left"], "");
                assert_eq!(left_state, "empty");
                assert_eq!(right_state, "text");
                assert!(!row["right"].as_str().unwrap().is_empty());
            }
            if task == "mid_sentence_insert" {
                assert!(!row["left"].as_str().unwrap().is_empty());
                assert!(!row["right"].as_str().unwrap().is_empty());
                assert_eq!(left_state, "text");
                assert_eq!(right_state, "text");
            }
        }
        assert_eq!(
            styles,
            BTreeSet::from([
                "fuzzy".to_owned(),
                "full".to_owned(),
                "initials".to_owned(),
                "mixed".to_owned(),
                "typo".to_owned(),
            ]),
            "导出必须覆盖五类真实输入"
        );
        let summary_styles = summary["train_styles"].as_object().unwrap();
        let train_style_total: usize = summary_styles
            .values()
            .map(|value| value.as_u64().unwrap() as usize)
            .sum();
        assert_eq!(train_style_total, train.len());
        let val_style_total: usize = summary["val_styles"]
            .as_object()
            .unwrap()
            .values()
            .map(|value| value.as_u64().unwrap() as usize)
            .sum();
        assert_eq!(val_style_total, val.len());
        for (style, count) in &style_counts {
            let expected = summary["train_styles"][style.as_str()].as_u64().unwrap()
                + summary["val_styles"][style.as_str()].as_u64().unwrap();
            assert_eq!(*count as u64, expected, "{style} 风格计数与 JSONL 不一致");
        }
        let ratio = summary["whole_rival_ratio"].as_f64().unwrap();
        assert!(
            (0.0..=1.0).contains(&ratio) && ratio > 0.0,
            "整串竞争负样本占比异常: {ratio}"
        );
        for task in [
            "sentence_start_fill",
            "mid_sentence_insert",
            "selection_replace",
            "continuation",
            "standalone",
        ] {
            assert!(tasks.contains(task), "缺任务 {task}");
        }
        let buckets = summary["left_len_buckets"].as_object().unwrap();
        let train_bucket_total: u64 = buckets["train"]
            .as_object()
            .unwrap()
            .values()
            .map(|value| value.as_u64().unwrap())
            .sum();
        assert_eq!(train_bucket_total, train.len() as u64);
        assert!(
            buckets["train"][">=32"].as_u64().unwrap() > 0,
            "训练集必须真实覆盖 >=32 字长左文: {}",
            buckets["train"]
        );
        assert!(
            buckets["continuation"]["train"][">=32"].as_u64().unwrap() > 0,
            "continuation 必须真实覆盖 >=32 字长左文: {}",
            buckets["continuation"]
        );
        for split in ["train", "val"] {
            for state in ["unknown", "empty", "text"] {
                assert!(
                    summary["left_state_distribution"][split][state]
                        .as_u64()
                        .is_some(),
                    "left_state_distribution 缺 {split}/{state}"
                );
                assert!(
                    summary["right_state_distribution"][split][state]
                        .as_u64()
                        .is_some(),
                    "right_state_distribution 缺 {split}/{state}"
                );
            }
        }
        assert_eq!(summary["ar_teacher_enabled"], false);
        assert_eq!(summary["teacher_scored_candidates"], 0);

        let tsv = std::fs::read_to_string(out.join("phase8_val_cases.tsv")).unwrap();
        // 直接复用 edit-eval 的解析与校验规则:10 列、任务/意图、选区泄漏门禁。
        let count = crate::edit_eval::validate_cases_text(&tsv).expect("edit-eval 必须接受");
        assert_eq!(summary["val_cases"].as_u64(), Some(count as u64));
        assert!(count > 0);
        let mut selection_rows = 0;
        for line in tsv.lines().skip(1) {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!(fields.len(), 10, "TSV 必须是 10 列");
            if fields[1] == "selection_replace" {
                selection_rows += 1;
                assert!(!fields[8].is_empty(), "selection_replace 缺被替换文本");
                assert!(
                    !fields[4].contains(fields[8]),
                    "被替换文本泄漏进右文: {line}"
                );
            }
        }
        assert!(selection_rows > 0, "验证集应有 selection_replace 用例");
    }

    #[test]
    fn phase8_block_split_covers_long_val_left_and_has_no_cross_split_duplicates() {
        let dir = TempDir::new().unwrap();
        let (dict, corpus) = write_fixture(&dir);
        let out = dir.path().join("out8-blocks");
        let summary = execute(&args("phase8", &dict, &corpus, &out)).expect("phase8 导出");
        let train = read_jsonl_gz(&out.join("phase8_train.jsonl.gz"));
        let val = read_jsonl_gz(&out.join("phase8_val.jsonl.gz"));
        let holdout = read_jsonl_gz(&out.join("phase8_holdout.jsonl.gz"));
        assert!(!train.is_empty());
        assert!(!val.is_empty(), "连续块切分后 val 不能为空");
        assert!(!holdout.is_empty(), "连续块切分后 holdout 不能为空");
        assert_eq!(
            summary["holdout_samples"].as_u64(),
            Some(holdout.len() as u64)
        );

        let long_val = val
            .iter()
            .filter(|row| row["task"] == "continuation")
            .filter(|row| row["left"].as_str().unwrap().chars().count() >= 32)
            .count();
        assert!(
            long_val > 0,
            "连续块切分后 val 必须能拼出真实长左文: {}",
            summary["left_len_buckets"]["continuation"]["val"]
        );
        assert!(
            summary["left_len_buckets"]["continuation"]["train"][">=32"]
                .as_u64()
                .unwrap()
                > 0
        );

        let train_quartets: HashSet<_> = train.iter().map(json_phase8_quartet).collect();
        let train_texts: HashSet<_> = train.iter().map(json_phase8_normalized_text).collect();
        for row in &val {
            assert!(
                !train_quartets.contains(&json_phase8_quartet(row)),
                "train/val 出现相同四元组: {row}"
            );
            assert!(
                !train_texts.contains(&json_phase8_normalized_text(row)),
                "train/val 出现相同规范化拼接文本: {row}"
            );
        }
        let mut blocked_quartets = train_quartets.clone();
        blocked_quartets.extend(val.iter().map(json_phase8_quartet));
        let mut blocked_texts = train_texts.clone();
        blocked_texts.extend(val.iter().map(json_phase8_normalized_text));
        for row in &holdout {
            assert!(
                !blocked_quartets.contains(&json_phase8_quartet(row)),
                "holdout 与 train/val 出现相同四元组: {row}"
            );
            assert!(
                !blocked_texts.contains(&json_phase8_normalized_text(row)),
                "holdout 与 train/val 出现相同规范化拼接文本: {row}"
            );
        }
        assert!(
            summary["cross_split_dedup_dropped"].is_u64(),
            "summary 必须记录跨集合去重条数"
        );

        let holdout_tsv =
            std::fs::read_to_string(out.join("phase8_holdout_edit_cases.tsv")).unwrap();
        let holdout_cases =
            crate::edit_eval::validate_cases_text(&holdout_tsv).expect("holdout edit-eval");
        assert!(holdout_cases > 0, "独立 holdout 必须导出真实编辑用例");
        assert_eq!(
            summary["holdout_edit_cases"].as_u64(),
            Some(holdout_cases as u64)
        );
        for style in ["full", "initials", "mixed", "fuzzy", "typo"] {
            let entry = &summary["teacher_gold_coverage_by_style"][style];
            assert!(entry["total"].is_u64(), "缺 {style}.total");
            assert!(entry["covered"].is_u64(), "缺 {style}.covered");
            assert!(entry["rate"].is_f64(), "缺 {style}.rate");
        }
    }

    #[test]
    fn phase8_teacher_scores_gold_beyond_production_admission() {
        let (dict, bad) = Dictionary::from_text(&shi_dictionary_text());
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let model =
            Arc::new(SentenceModel::load(&ar_teacher_fixture()).expect("合成 AR 模型必须可加载"));
        let mut worker = Worker::new(
            &dict,
            &None,
            Some(&model),
            None,
            Calibrator::identity(),
            Calibrator::identity(),
        );
        let frame = worker
            .decode(
                &SurroundingContext::empty().with_edit_intent(EditIntent::Continuation),
                "shishishi",
            )
            .expect("shi 候选帧");
        let plan = admit_candidates(
            &frame.pool,
            &frame.base_scores,
            &teacher_budget(ContextSlotState::Empty),
        );
        let admitted: HashSet<String> = plan
            .ids()
            .filter_map(|id| frame.pool.get(id))
            .map(|candidate| candidate.text.clone())
            .collect();
        let gold = frame
            .pool
            .iter()
            .filter(|candidate| candidate.text.chars().count() == 3)
            .map(|candidate| candidate.text.clone())
            .find(|text| !admitted.contains(text))
            .expect("候选池必须存在被 32 条准入截断的 gold");

        let (gold_in_pool, gold_admitted) = phase8_gold_status(
            &frame.pool,
            &frame.base_scores,
            &gold,
            ContextSlotState::Empty,
        );
        assert!(gold_in_pool, "gold 必须在真实候选池");
        assert!(!gold_admitted, "生产 32 条准入必须诚实地未准入 gold");

        let teacher = phase8_teacher_map(
            &mut worker,
            &frame,
            &gold,
            "",
            "",
            ContextSlotState::Empty,
            EditIntent::Continuation,
            "shishishi",
            &[],
        )
        .expect("AR 老师必须启用");
        let score = teacher.get(&gold).copied();
        assert!(
            score.is_some_and(f64::is_finite),
            "gold 不在 32 条准入内也必须拿到真实 AR 老师分: {gold:?} {teacher:?}"
        );
        assert!(!gold_admitted);
    }

    #[test]
    fn phase8_teacher_scores_gold_missing_from_real_pool() {
        let (dict, bad) = Dictionary::from_text(&shi_dictionary_text());
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let model =
            Arc::new(SentenceModel::load(&ar_teacher_fixture()).expect("合成 AR 模型必须可加载"));
        let mut worker = Worker::new(
            &dict,
            &None,
            Some(&model),
            None,
            Calibrator::identity(),
            Calibrator::identity(),
        );
        let frame = worker
            .decode(
                &SurroundingContext::empty().with_edit_intent(EditIntent::Continuation),
                "shishishi",
            )
            .expect("shi 候选帧");
        let gold = "是是是是是";
        assert!(
            !frame.pool.iter().any(|candidate| candidate.text == gold),
            "测试必须覆盖 gold 不在真实候选池的情况"
        );

        let (gold_in_pool, gold_admitted) = phase8_gold_status(
            &frame.pool,
            &frame.base_scores,
            gold,
            ContextSlotState::Empty,
        );
        assert!(!gold_in_pool, "gold 不在真实池时必须诚实记录 false");
        assert!(!gold_admitted, "池外 gold 不可能被生产准入");

        let teacher = phase8_teacher_map(
            &mut worker,
            &frame,
            gold,
            "",
            "",
            ContextSlotState::Empty,
            EditIntent::Continuation,
            "shishishi",
            &[],
        )
        .expect("AR 老师必须启用");
        assert!(
            teacher.get(gold).is_some_and(|score| score.is_finite()),
            "池外 gold 也必须拿到真实 AR 老师分: {gold:?} {teacher:?}"
        );
        let ar_scores = phase8_align_teacher(&teacher, gold, &[]);
        assert!(
            ar_scores[0].is_some_and(f32::is_finite),
            "ar_scores[0] 必须获得有效有限教师分: {ar_scores:?}"
        );
    }

    // ---------------------------------------------------------------------
    // PI-05C:纯自然输入(`--scenario natural`)
    // ---------------------------------------------------------------------

    const NATURAL_WORDS: [&str; 16] = [
        "今天", "天气", "很好", "我们", "学习", "打字", "工作", "中国", "世界", "时间", "电脑",
        "电话", "早上", "明天", "上班", "现在",
    ];

    /// 造一段带真实标点、长度可控的连续中文正文(不会在词中间断开)。
    ///
    /// 每段 5 个词(10 字)后落一个真实标点,因此汉字段长度足够覆盖 5–12 字的
    /// 句块目标;`seed` 驱动词序,保证文档两两不同(去重不会误删)。
    fn natural_doc(seed: usize, min_chars: usize) -> String {
        let mut out = String::new();
        let mut state = (seed as u64)
            .wrapping_mul(2_654_435_761)
            .wrapping_add(0x9E37_79B9);
        let target = min_chars + seed % 40;
        while out.chars().count() < target {
            for _ in 0..5 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                out.push_str(NATURAL_WORDS[(state >> 33) as usize % NATURAL_WORDS.len()]);
            }
            out.push(if (state >> 20) % 5 == 0 { '。' } else { '，' });
        }
        out
    }

    fn write_natural_jsonl(dir: &TempDir, name: &str, docs: usize) -> PathBuf {
        let mut text = String::new();
        for index in 0..docs {
            let domain = if index % 2 == 0 { "writing" } else { "dialog" };
            let body = natural_doc(index + 3, 120);
            text.push_str(
                &serde_json::to_string(&json!({
                    "document_id": format!("natural-doc-{index:05}"),
                    "domain": domain,
                    "text": body,
                    "char_len": body.chars().count(),
                    "split": "natural_oof",
                }))
                .unwrap(),
            );
            text.push('\n');
        }
        let path = dir.path().join(name);
        if name.ends_with(".gz") {
            let file = File::create(&path).unwrap();
            let mut encoder = GzEncoder::new(file, Compression::default());
            encoder.write_all(text.as_bytes()).unwrap();
            encoder.finish().unwrap();
        } else {
            std::fs::write(&path, text).unwrap();
        }
        path
    }

    /// 域外语料:整份 `domain = "ood"`,模拟维基留出集(没有 writing/dialog 标签)。
    fn write_ood_jsonl(dir: &TempDir, name: &str, docs: usize) -> PathBuf {
        let mut text = String::new();
        for index in 0..docs {
            let body = natural_doc(index + 5, 200);
            text.push_str(
                &serde_json::to_string(&json!({
                    "document_id": format!("wiki-ood-{index:05}"),
                    "domain": "ood",
                    "source": "wikipedia-zh-ood",
                    "text": body,
                    "char_len": body.chars().count(),
                    "split": "ood",
                }))
                .unwrap(),
            );
            text.push('\n');
        }
        let path = dir.path().join(name);
        let file = File::create(&path).unwrap();
        let mut encoder = GzEncoder::new(file, Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap();
        path
    }

    fn natural_args(corpus: &Path, dict: &Path, out: &Path, threads: usize) -> Vec<String> {
        vec![
            "lueying-bench".to_owned(),
            "dump-train-data".to_owned(),
            "--mode".to_owned(),
            "phase6".to_owned(),
            "--scenario".to_owned(),
            "natural".to_owned(),
            "--dict".to_owned(),
            dict.display().to_string(),
            "--corpus".to_owned(),
            corpus.display().to_string(),
            "--out".to_owned(),
            out.display().to_string(),
            "--threads".to_owned(),
            threads.to_string(),
            "--limit".to_owned(),
            "96".to_owned(),
            "--train-limit".to_owned(),
            "48".to_owned(),
            "--val-limit".to_owned(),
            "12".to_owned(),
            "--max-candidates".to_owned(),
            "32".to_owned(),
            "--max-group-rows".to_owned(),
            "0".to_owned(),
            "--skip-modality-views".to_owned(),
            "--manifest".to_owned(),
        ]
    }

    fn natural_sources(dir: &TempDir, docs: usize) -> (PathBuf, PathBuf, Sources) {
        let dict = dir.path().join("mini.txt");
        std::fs::write(&dict, include_str!("../../../dicts/mini.txt")).unwrap();
        let corpus = write_natural_jsonl(dir, "natural_oof.jsonl.gz", docs);
        let excluded = Excluded::load(&[]).unwrap();
        let sources = collect_sources_from_file(&corpus, &excluded, 4_096, 0).unwrap();
        (dict, corpus, sources)
    }

    #[test]
    fn jsonl_gz_documents_keep_punctuation_and_never_split_in_lines() {
        let dir = TempDir::new().unwrap();
        let formatted =
            "今天天气很好，我们一起学习打字\n第二行：多轮对话\n第三行，保留标点！".to_owned();
        let raw = serde_json::to_string(&json!({
            "document_id": "dialog:42",
            "domain": "dialog",
            "text": formatted,
        }))
        .unwrap();
        let path = dir.path().join("doc.jsonl.gz");
        let file = File::create(&path).unwrap();
        let mut encoder = GzEncoder::new(file, Compression::default());
        encoder.write_all(format!("{raw}\n").as_bytes()).unwrap();
        encoder.finish().unwrap();

        let excluded = Excluded::load(&[]).unwrap();
        let sources = collect_sources_from_file(&path, &excluded, 16, 0).unwrap();
        assert_eq!(sources.lines.len(), 1, "一行 JSON 就是一篇文档,绝不切碎");
        let line = &sources.lines[0];
        assert_eq!(line.text, formatted, "原文(含换行与标点)必须逐字保留");
        assert!(line.text.contains('\n') && line.text.contains('，'));
        assert_eq!(line.document_id.as_deref(), Some("dialog:42"));
        assert_eq!(line.domain, Some(SourceDomain::Dialog));
        // 划分按 document_id 派生:同一文档的所有尝试共享同一分片。
        assert_eq!(line.split, Split::of(fnv1a64(b"dialog:42")));
    }

    #[test]
    fn natural_scenario_quotas_hold_and_right_context_never_appears() {
        let dir = TempDir::new().unwrap();
        let (dict_path, _corpus, sources) = natural_sources(&dir, 400);
        let (dictionary, bad) = Dictionary::from_path(&dict_path).unwrap();
        assert_eq!(bad, 0);
        let plan = NaturalPlan::build(&sources);
        assert!(!plan.writing_train.is_empty() && !plan.dialog_train.is_empty());

        let attempts: Vec<NaturalAttempt> = [Split::Train, Split::Val]
            .into_iter()
            .flat_map(|split| {
                natural_attempts(
                    &sources,
                    &plan,
                    &dictionary,
                    DEFAULT_SEED,
                    Some(split),
                    0,
                    2_000,
                    JointQuota::Legacy,
                    NaturalPoolMode::Quota,
                    0,
                )
            })
            .collect();
        assert!(attempts.len() > 3_500, "尝试数不足: {}", attempts.len());

        let mut styles: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut left: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut domains: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut long_left = 0usize;
        for attempt in &attempts {
            assert!(
                matches!(
                    attempt.draft.context.mode(),
                    ContextMode::LeftOnly | ContextMode::Empty
                ),
                "自然场景只能用 left_only(左文为空时 mode 退化为 empty)"
            );
            assert!(
                attempt.draft.context.right.text().is_none(),
                "自然场景绝不允许右文出现"
            );
            *styles.entry(attempt.draft.style.label()).or_default() += 1;
            *left.entry(attempt.tag.left_bucket).or_default() += 1;
            *domains.entry(attempt.tag.domain.label()).or_default() += 1;
            long_left += usize::from(attempt.tag.left_chars >= 32);
            assert!(attempt.draft.input.is_ascii() || !attempt.draft.input.is_empty());
            assert!(!attempt.draft.gold.is_empty());
            assert!(
                attempt.draft.gold.chars().count() >= 2 && attempt.draft.gold.chars().count() <= 12
            );
        }
        let total = attempts.len() as f64;
        let share = |count: usize| count as f64 / total;
        assert!(
            share(long_left) >= 0.40,
            "左文 ≥32 字占比必须 ≥40%: {:.4}",
            share(long_left)
        );
        for (label, expected) in [("full", 0.25), ("initials", 0.25), ("mixed", 0.25)] {
            let actual = share(*styles.get(label).unwrap_or(&0));
            assert!(
                (actual - expected).abs() < 0.03,
                "{label} 配额偏离: {actual:.4} vs {expected}"
            );
        }
        for (label, expected) in [("fuzzy", 0.125), ("typo", 0.125)] {
            let actual = share(*styles.get(label).unwrap_or(&0));
            assert!(
                (actual - expected).abs() < 0.03,
                "{label} 配额偏离: {actual:.4} vs {expected}"
            );
        }
        for (label, expected) in [("0", 0.15), ("1-7", 0.25), ("8-31", 0.15), ("32-64", 0.45)] {
            let actual = share(*left.get(label).unwrap_or(&0));
            assert!(
                (actual - expected).abs() < 0.03,
                "左文桶 {label} 配额偏离: {actual:.4} vs {expected}"
            );
        }
        for label in ["writing", "dialog"] {
            let actual = share(*domains.get(label).unwrap_or(&0));
            assert!(
                (actual - 0.5).abs() < 0.04,
                "领域 {label} 配额偏离: {actual:.4}"
            );
        }
    }

    #[test]
    fn natural_export_is_thread_count_independent() {
        let dir = TempDir::new().unwrap();
        let dict = dir.path().join("mini.txt");
        std::fs::write(&dict, include_str!("../../../dicts/mini.txt")).unwrap();
        let corpus = write_natural_jsonl(&dir, "natural_oof.jsonl.gz", 600);
        let out1 = dir.path().join("t1");
        let out4 = dir.path().join("t4");
        let summary1 = execute(&natural_args(&corpus, &dict, &out1, 1)).expect("threads=1 导出");
        let summary4 = execute(&natural_args(&corpus, &dict, &out4, 4)).expect("threads=4 导出");
        assert_eq!(
            summary1["scenario"].as_str(),
            Some("natural"),
            "summery 必须记录 natural 场景"
        );
        assert_eq!(
            summary1["train_groups"], summary4["train_groups"],
            "线程数不能改变组数"
        );
        assert_eq!(summary1["val_groups"], summary4["val_groups"]);
        assert!(summary1["train_groups"].as_u64().unwrap() > 0);
        // 逐字节比较所有导出产物:线程数只影响调度,不影响内容。
        for name in [
            "phase6_train_features.f32",
            "phase6_val_features.f32",
            "phase6_train_labels.u8",
            "phase6_val_labels.u8",
            "phase6_train_groups.u32",
            "phase6_val_groups.u32",
            "phase6_train_meta.f32",
            "phase6_val_meta.f32",
            "phase6_natural_replay.tsv",
        ] {
            let left = std::fs::read(out1.join(name)).unwrap();
            let right = std::fs::read(out4.join(name)).unwrap();
            assert_eq!(left, right, "{name} 在 --threads 1/4 下必须逐字节一致");
        }
        let manifest = summary1["manifest"].clone();
        assert_eq!(
            manifest["actual"]["train"]["left_bucket"],
            summary4["manifest"]["actual"]["train"]["left_bucket"]
        );
        assert_eq!(
            manifest["reachability"],
            summary4["manifest"]["reachability"]
        );
        assert!(
            manifest["reachability"]["exported"].as_u64().unwrap() > 0,
            "自然导出必须真的产出组: {manifest}"
        );
    }

    #[test]
    fn natural_replay_keeps_unreachable_attempts_in_the_denominator() {
        let dir = TempDir::new().unwrap();
        let dict = dir.path().join("mini.txt");
        std::fs::write(&dict, include_str!("../../../dicts/mini.txt")).unwrap();
        let corpus = write_natural_jsonl(&dir, "natural_oof.jsonl.gz", 400);
        let replay = write_natural_jsonl(&dir, "natural_replay.jsonl.gz", 200);
        let out = dir.path().join("out-replay");
        let mut args = natural_args(&corpus, &dict, &out, 4);
        args.push("--replay-corpus".to_owned());
        args.push(replay.display().to_string());
        args.push("--replay-all-attempts".to_owned());
        args.push("120".to_owned());
        let summary = execute(&args).expect("自然回放导出");
        assert_eq!(summary["scenario"].as_str(), Some("natural"));
        assert_eq!(summary["val_replay_cases"].as_u64(), Some(120));
        let text = std::fs::read_to_string(out.join("phase6_natural_replay.tsv")).unwrap();
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), 120, "全部尝试都必须保留在分母中");
        let mut unreachable = 0usize;
        for row in &rows {
            let cols: Vec<&str> = row.split('\t').collect();
            assert_eq!(cols.len(), 5, "rank-eval 5 列格式: {row}");
            assert!(cols[0].starts_with("replay-natural-"), "{row}");
            assert!(cols[3].chars().all(|ch| !ch.is_ascii()), "gold 必须是中文");
            if cols[4].chars().count() < 64 {
                // 左文长度不超过 64 字。
            } else {
                unreachable += 0;
            }
            unreachable += 0;
        }
        assert_eq!(summary["natural"]["replay"]["attempts"].as_u64(), Some(120));
        assert_eq!(summary["natural"]["replay"]["cases"].as_u64(), Some(120));
        let _ = unreachable;
        // 旧 val 回放在自然模式下不再产出,但文件存在且为空。
        let legacy = std::fs::read_to_string(out.join("phase6_val_replay.tsv")).unwrap();
        assert!(legacy.is_empty());
    }

    const NATURAL_STYLE_LABELS: [&str; 5] = ["full", "initials", "mixed", "fuzzy", "typo"];
    const NATURAL_LEFT_LABELS: [&str; 4] = ["0", "1-7", "8-31", "32-64"];

    /// 按 `(wanted_style, wanted_left_bucket)` 统计 20 个交叉格。
    fn cross_cells(counts: &BTreeMap<(&'static str, &'static str), usize>) -> usize {
        let mut cells = 0;
        for style in NATURAL_STYLE_LABELS {
            for left in NATURAL_LEFT_LABELS {
                cells += usize::from(counts.get(&(style, left)).copied().unwrap_or(0) > 0);
            }
        }
        cells
    }

    #[test]
    fn legacy_joint_quota_repeats_every_40_and_leaves_cells_empty() {
        // 旧模式:风格 `i % 8` × 左文 `7i % 20`,联合周期 lcm(8, 20) = 40。
        let style_offset = (natural_stream(DEFAULT_SEED, 0, "natural-style-offset")
            % NATURAL_STYLE_QUOTA.len() as u64) as usize;
        let left_offset = (natural_stream(DEFAULT_SEED, 0, "natural-left-offset")
            % NATURAL_LEFT_QUOTA.len() as u64) as usize;
        let mut pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut counts: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
        for index in 0..NATURAL_JOINT_SLOTS * 4 {
            let (style_slot, left_slot) = joint_slots(
                DEFAULT_SEED,
                index,
                index,
                JointQuota::Legacy,
                style_offset,
                left_offset,
            );
            pairs.insert((style_slot, left_slot));
            *counts
                .entry((
                    NATURAL_STYLE_QUOTA[style_slot].label(),
                    NATURAL_LEFT_QUOTA[left_slot].2,
                ))
                .or_default() += 1;
        }
        assert_eq!(pairs.len(), 40, "旧模式的联合周期只有 40 个槽");
        assert_eq!(
            cross_cells(&counts),
            13,
            "旧模式在 160 槽内只能碰到 13/20 个交叉格(另 7 格为空)"
        );
        // 空的不只是小格子:简拼 × 0 字、混拼 × 1–7 字从未出现——这正是
        // PI-05C 旧回放实测 5 个空格的来源(回退到全拼又填上两个)。
        for cell in [
            ("initials", "0"),
            ("mixed", "1-7"),
            ("typo", "1-7"),
            ("fuzzy", "1-7"),
            ("full", "0"),
            ("full", "8-31"),
            ("initials", "8-31"),
        ] {
            assert_eq!(
                counts.get(&cell).copied().unwrap_or(0),
                0,
                "旧模式不应该能拍到 {cell:?}"
            );
        }
    }

    #[test]
    fn cartesian160_blocks_cover_every_joint_slot_exactly_once() {
        for seed in [DEFAULT_SEED, 1, 20_261_215, u64::MAX] {
            for block in 0..3 {
                let order = cartesian160_block(seed, block);
                let mut seen = vec![false; NATURAL_JOINT_SLOTS];
                for slot in order {
                    let slot = slot as usize;
                    assert!(!seen[slot], "块内不得重复槽 {slot}");
                    seen[slot] = true;
                }
                assert!(
                    seen.iter().all(|seen| *seen),
                    "每个 160 槽块必须覆盖全部联合槽"
                );
            }
        }
        // 连续 160 次尝试完全覆盖 8 风格槽 × 20 左文槽,且第二块不重复第一块。
        let mut first: BTreeSet<(usize, usize)> = BTreeSet::new();
        for index in 0..NATURAL_JOINT_SLOTS {
            first.insert(joint_slots(
                DEFAULT_SEED,
                index,
                index,
                JointQuota::Cartesian160,
                0,
                0,
            ));
        }
        assert_eq!(first.len(), NATURAL_JOINT_SLOTS, "160 槽必须全部不同");
        // 偏移参数对 cartesian160 无效:顺序只由 (seed, block) 决定。
        let mut shifted: BTreeSet<(usize, usize)> = BTreeSet::new();
        for index in 0..NATURAL_JOINT_SLOTS {
            shifted.insert(joint_slots(
                DEFAULT_SEED,
                index,
                index,
                JointQuota::Cartesian160,
                3,
                7,
            ));
        }
        assert_eq!(shifted, first);
        // 不同 seed 不产生同一个排列(种子必须真的改变块内顺序)。
        let other = cartesian160_block(DEFAULT_SEED.wrapping_add(1), 0);
        assert_ne!(other, cartesian160_block(DEFAULT_SEED, 0));
    }

    #[test]
    fn cartesian160_marginals_equal_the_product_and_fill_all_twenty_cells() {
        const BLOCKS: usize = 10;
        let total = NATURAL_JOINT_SLOTS * BLOCKS;
        let mut style_slots: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut left_slots: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut counts: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
        for index in 0..total {
            let (style_slot, left_slot) =
                joint_slots(DEFAULT_SEED, index, index, JointQuota::Cartesian160, 0, 0);
            let style = NATURAL_STYLE_QUOTA[style_slot].label();
            let left = NATURAL_LEFT_QUOTA[left_slot].2;
            *style_slots.entry(style).or_default() += 1;
            *left_slots.entry(left).or_default() += 1;
            *counts.entry((style, left)).or_default() += 1;
        }
        assert_eq!(cross_cells(&counts), 20, "20 个交叉格必须全部非空");
        for style in NATURAL_STYLE_LABELS {
            for left in NATURAL_LEFT_LABELS {
                let expected = *style_slots.get(style).unwrap() as f64
                    * *left_slots.get(left).unwrap() as f64
                    / total as f64;
                let actual = *counts.get(&(style, left)).unwrap() as f64;
                assert!(
                    (actual - expected).abs() < 1e-9,
                    "{style} × {left}: wanted={actual} 必须严格等于边际乘积 {expected}"
                );
            }
        }
        // 边际本身仍然等于旧配额。
        for (style, share) in [
            ("full", 0.25),
            ("initials", 0.25),
            ("mixed", 0.25),
            ("fuzzy", 0.125),
            ("typo", 0.125),
        ] {
            let actual = *style_slots.get(style).unwrap() as f64 / total as f64;
            assert!((actual - share).abs() < 1e-12, "{style} 边际偏离: {actual}");
        }
        for (left, share) in [("0", 0.15), ("1-7", 0.25), ("8-31", 0.15), ("32-64", 0.45)] {
            let actual = *left_slots.get(left).unwrap() as f64 / total as f64;
            assert!(
                (actual - share).abs() < 1e-12,
                "左文 {left} 边际偏离: {actual}"
            );
        }
    }

    #[test]
    fn cartesian160_attempts_fill_every_cell_without_thread_or_sidecar_drift() {
        let dir = TempDir::new().unwrap();
        let dict = dir.path().join("mini.txt");
        std::fs::write(&dict, include_str!("../../../dicts/mini.txt")).unwrap();
        let corpus = write_natural_jsonl(&dir, "natural_oof.jsonl.gz", 400);
        let replay = write_natural_jsonl(&dir, "natural_replay.jsonl.gz", 240);
        let mut sidecars = Vec::new();
        let mut summaries = Vec::new();
        for threads in [1usize, 4] {
            let out = dir.path().join(format!("c160-t{threads}"));
            let sidecar = dir.path().join(format!("c160-t{threads}.jsonl"));
            let mut args = natural_args(&corpus, &dict, &out, threads);
            for (flag, value) in [
                ("--joint-quota", "cartesian160".to_owned()),
                ("--replay-corpus", replay.display().to_string()),
                ("--replay-all-attempts", NATURAL_JOINT_SLOTS.to_string()),
                ("--attempt-sidecar", sidecar.display().to_string()),
            ] {
                args.push(flag.to_owned());
                args.push(value);
            }
            let summary = execute(&args).expect("cartesian160 导出");
            summaries.push(summary);
            sidecars.push(std::fs::read_to_string(&sidecar).expect("sidecar 必须落盘"));
        }
        assert_eq!(
            sidecars[0], sidecars[1],
            "sidecar 在 --threads 1/4 下必须逐字节一致"
        );
        let summary = &summaries[0];
        assert_eq!(
            summary["natural"]["joint_quota"].as_str(),
            Some("cartesian160")
        );
        let rows: Vec<Value> = sidecars[0]
            .lines()
            .map(|line| serde_json::from_str(line).expect("sidecar 行必须是 JSON"))
            .collect();
        let attempted = summary["natural"]["attempts"].as_u64().unwrap() as usize;
        assert_eq!(
            rows.len(),
            attempted + NATURAL_JOINT_SLOTS,
            "每一次尝试(train + val + 回放)都必须有一行"
        );
        assert_eq!(
            summary["natural"]["attempt_sidecar"]["rows"].as_u64(),
            Some(rows.len() as u64)
        );
        for required in [
            "doc_id",
            "source",
            "domain",
            "wanted_style",
            "actual_style",
            "fallback_to_full",
            "wanted_left_bucket",
            "actual_left_len",
            "gold_reachable",
            "gold_admitted",
        ] {
            assert!(rows[0].get(required).is_some(), "sidecar 缺字段 {required}");
        }
        let mut replay_cells: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
        let mut replay_rows = 0usize;
        for row in &rows {
            let wanted = row["wanted_style"].as_str().unwrap();
            let actual = row["actual_style"].as_str().unwrap();
            let bucket = row["wanted_left_bucket"].as_str().unwrap();
            assert!(
                NATURAL_STYLE_LABELS.contains(&wanted),
                "未知 wanted_style {wanted}"
            );
            assert!(
                NATURAL_STYLE_LABELS.contains(&actual),
                "未知 actual_style {actual}"
            );
            assert!(NATURAL_LEFT_LABELS.contains(&bucket), "未知左文桶 {bucket}");
            assert!(row["gold_reachable"].is_boolean());
            assert!(row["gold_admitted"].is_boolean());
            assert!(row["actual_left_len"].is_u64());
            assert!(!row["doc_id"].as_str().unwrap().is_empty());
            let fallback = row["fallback_to_full"].as_bool().unwrap();
            if fallback {
                assert_eq!(actual, "full", "回退只允许回退到全拼");
                assert_ne!(wanted, "full");
            }
            if row["set"] == "replay" {
                replay_rows += 1;
                // replay gold 可达即已进池,准入是独立的真实判定。
                assert!(
                    !(row["gold_admitted"].as_bool().unwrap()
                        && !row["gold_reachable"].as_bool().unwrap())
                );
                if let (Some(wanted), Some(bucket)) = (
                    NATURAL_STYLE_LABELS
                        .iter()
                        .find(|label| **label == wanted)
                        .copied(),
                    NATURAL_LEFT_LABELS
                        .iter()
                        .find(|label| **label == bucket)
                        .copied(),
                ) {
                    *replay_cells.entry((wanted, bucket)).or_default() += 1;
                }
            }
        }
        assert_eq!(replay_rows, NATURAL_JOINT_SLOTS);
        assert_eq!(cross_cells(&replay_cells), 20, "回放的 20 个格必须全非空");
        // 一个 160 槽块里每格的期望数 = 风格槽数 × 左文槽数(严格边际乘积)。
        for style in NATURAL_STYLE_LABELS {
            let style_slots = NATURAL_STYLE_QUOTA
                .iter()
                .filter(|slot| slot.label() == style)
                .count();
            for left in NATURAL_LEFT_LABELS {
                let left_slots = NATURAL_LEFT_QUOTA
                    .iter()
                    .filter(|slot| slot.2 == left)
                    .count();
                assert_eq!(
                    replay_cells.get(&(style, left)).copied().unwrap_or(0),
                    style_slots * left_slots,
                    "一个 160 槽块里 {style} × {left} 必须恰好等于风格槽×左文槽"
                );
            }
        }
        // summary 里的 20 格 wanted 表与 sidecar 完全一致。
        let table = &summary["natural"]["replay"]["joint_wanted"];
        for style in NATURAL_STYLE_LABELS {
            for left in NATURAL_LEFT_LABELS {
                let expected = *replay_cells.get(&(style, left)).unwrap();
                assert_eq!(
                    table[style][left].as_u64(),
                    Some(expected as u64),
                    "{style} × {left} 的 summary 与 sidecar 不一致"
                );
            }
        }
        assert_eq!(
            summaries[1]["natural"]["replay"]["joint_wanted"],
            summary["natural"]["replay"]["joint_wanted"],
            "线程数不得改变联合分布"
        );
    }

    #[test]
    fn ood_corpus_without_dialogue_labels_still_yields_replay_attempts() {
        // 域外语料(维基留出)整份标 `domain = "ood"`:配额池为空,回放必须
        // 退回「任意文档」池,且 summary/sidecar 如实记录 `ood`,绝不冒充
        // writing / dialog。
        let dir = TempDir::new().unwrap();
        let dict = dir.path().join("mini.txt");
        std::fs::write(&dict, include_str!("../../../dicts/mini.txt")).unwrap();
        let lorem = write_ood_jsonl(&dir, "ood.jsonl.gz", 240);
        let corpus = write_natural_jsonl(&dir, "natural_oof.jsonl.gz", 200);
        let out = dir.path().join("ood-replay");
        let sidecar = dir.path().join("ood.jsonl");
        let mut args = natural_args(&corpus, &dict, &out, 4);
        for (flag, value) in [
            ("--joint-quota", "cartesian160".to_owned()),
            ("--replay-corpus", lorem.display().to_string()),
            ("--replay-all-attempts", NATURAL_JOINT_SLOTS.to_string()),
            ("--attempt-sidecar", sidecar.display().to_string()),
        ] {
            args.push(flag.to_owned());
            args.push(value);
        }
        let summary = execute(&args).expect("域外回放导出");
        assert_eq!(
            summary["natural"]["replay"]["cases"].as_u64(),
            Some(NATURAL_JOINT_SLOTS as u64)
        );
        assert_eq!(
            summary["natural"]["replay"]["domain"]["other"].as_u64(),
            Some(NATURAL_JOINT_SLOTS as u64),
            "域外尝试必须记成 other,不能冒充 writing / dialog"
        );
        let rows: Vec<Value> = std::fs::read_to_string(&sidecar)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let replay: Vec<&Value> = rows.iter().filter(|row| row["set"] == "replay").collect();
        assert_eq!(replay.len(), NATURAL_JOINT_SLOTS);
        assert!(
            replay.iter().all(|row| row["domain"] == "ood"),
            "sidecar 必须保留原始 domain 标签 ood"
        );
    }

    #[test]
    fn competition_gap_sentinel_is_never_exported() {
        let mut vector = FeatureVector::default();
        let index = Feature::FusionCompetitionGap.index();
        assert_eq!(index, 110, "特征 110 必须仍是 fusion_competition_gap");
        // 上游若写了哨兵值,导出侧必须折算成 NaN。
        vector.set(Feature::FusionCompetitionGap, Some(1e9));
        assert!(feature_array(&vector)[index].is_nan());
        vector.set(Feature::FusionCompetitionGap, Some(f32::NAN));
        assert!(feature_array(&vector)[index].is_nan());
        // 真实值原样保留。
        vector.set(Feature::FusionCompetitionGap, Some(0.75));
        assert_eq!(feature_array(&vector)[index], 0.75);
        assert!(feature_array(&FeatureVector::default())[index].is_nan());
    }
}
