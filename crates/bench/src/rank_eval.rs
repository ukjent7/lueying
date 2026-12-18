//! 显式指定的独立测试集（`--cases <path>`）七臂盲测评估。
//!
//! 同一候选池、同一 `Engine::apply_score_batch_with_report` + 唯一发布器链路上
//! 并行对照:
//! 1. `baseline`: 仅主词典 + 搭配表/条件模型（无 GBDT、无神经）
//! 2. `rank_fast`: `rank-fast-v1.bin` 快速 GBDT（无神经）
//! 3. `ar_only`: 现网 `rerank-unified.safetensors`（无 GBDT 确定性回退）
//! 4. `fusion_ar`: AR 专树 + AR 校准器 + AR 神经分
//! 5. `bidir_only`: `rerank-bidirectional-v1.safetensors + 独立校准器`（无 GBDT）
//! 6. `fusion_bidir`: 双向专树 + 双向 Transformer + 独立校准器
//! 7. `fusion_ar_bi`: 联合专树 + AR + 双向 Transformer
//!
//! 三份融合树分别由 `--fusion-ar` / `--fusion-bidir` / `--fusion-both` 指定;
//! 没有显式指定时复用 `--fusion` 的共享树,复用关系会写进开跑前的固定资产
//! 清单(`shared(fusion)`),不再静默发生。
//!
//! 缺失资产只有一条规则:**显式传入的路径不存在就是错误**。只有程序内置的
//! 默认路径缺失才标记 `absent (default)` 并跳过对应臂(校准器缺失时还会打印
//! 醒目警告并按 identity 计算,绝不静默)。
//!
//! 每条样本都经 [`Engine::apply_score_batch_with_report`] 拿到诊断,因此
//! `pool_reachable / admitted_reachable / published_reachable`、批次完整度、
//! 融合树是否真的参与、回退原因以及「纯评分」与「融合+发布」两段耗时分开统计,
//! 不再用发布率反推融合是否执行。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use lueying_core::trace::{ColumnTrace, NodeTrace, TraceReport};
use lueying_core::{Config, Engine, Key, PendingRankingFrame, ScoreBatchApplyReport};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_ranking::admission::{MAX_TRIE_NODES, admit_candidates};
use lueying_ranking::features::{AblationWrite, Feature, FeatureAblation};
use lueying_ranking::{
    Calibrator, CandidateId, CompletionStatus, FastRanker, FrameIdentity, FusionRequest,
    GoldPublishAudit, ModelCapabilities, ModelEvidence, PublishBucket, PublishCounterfactual,
    PublishRequest, RankFusion, RankedCandidate, ScoreBatch, ScoreBudget, ScoreCandidate,
    ScoreMode, ScoreRequest, SurroundingContext, TreeEnsemble, audit_publish, rank_by_placement,
};
use lueying_rerank::lm::SentenceModel;
use lueying_rerank::{BidirectionalTransformer, BidirectionalTransformerScorer, NeuralScorer};
use serde_json::{Value, json};

mod key_replay;

const MODEL_REVISION: u64 = 1;
/// 每份神经模型的准入候选上限。AR 与双向共用同一份准入名单。
const ADMISSION_CANDIDATES: usize = 32;
/// 留给神经模型的绝对剩余预算(微秒)。
const SCORE_DEADLINE_US: u32 = 12_000;

/// 臂下标。数组式统计按这里的常量索引,避免散落的魔法数字。
const ARM_BASELINE: usize = 0;
const ARM_FAST: usize = 1;
const ARM_AR: usize = 2;
const ARM_FUSION_AR: usize = 3;
const ARM_BIDIR: usize = 4;
const ARM_FUSION_BIDIR: usize = 5;
const ARM_FUSION_BOTH: usize = 6;
const ARM_COUNT: usize = 7;

const ARM_NAMES: [&str; ARM_COUNT] = [
    "baseline (dict+cond)",
    "rank_fast (GBDT 0..100)",
    "ar_only (7.2M AR)",
    "fusion_ar (GBDT+AR)",
    "bidir_only (4.2M BiTF)",
    "fusion_bidir (GBDT+BiTF)",
    "fusion_ar_bi (GBDT+Both)",
];

const ARM_KEYS: [&str; ARM_COUNT] = [
    "baseline",
    "rank_fast",
    "ar_only",
    "fusion_ar",
    "bidir_only",
    "fusion_bidir",
    "fusion_ar_bi",
];

struct Case {
    category: String,
    pinyin: String,
    expected: String,
    context: String,
}

/// 发布后名单里 gold 的首次位置。
fn rank_of(candidates: &[String], gold: &str) -> Option<usize> {
    candidates.iter().position(|candidate| candidate == gold)
}

/// 单臂一条样本的逐例结果。多线程按原始下标收集,主线程排序后再汇总。
#[derive(Clone, Debug, Default)]
struct ArmCase {
    evaluated: bool,
    rank: Option<usize>,
    top1: bool,
    top5: bool,
    score_us: u64,
    fuse_us: u64,
    /// 这一臂是否真的收到并应用了评分批次。
    batch: bool,
    complete_batch: bool,
    tree_applied: bool,
    fallback_reason: Option<String>,
}

impl ArmCase {
    fn from_rank(
        rank: Option<usize>,
        score_us: u64,
        fuse_us: u64,
        report: Option<&ScoreBatchApplyReport>,
    ) -> Self {
        Self {
            evaluated: true,
            rank,
            top1: rank == Some(0),
            top5: rank.is_some_and(|rank| rank < 5),
            score_us,
            fuse_us,
            batch: report.is_some(),
            complete_batch: report
                .is_some_and(|report| report.completion_status == Some(CompletionStatus::Complete)),
            tree_applied: report.is_some_and(|report| report.tree_applied),
            fallback_reason: report.and_then(|report| report.fallback_reason.clone()),
        }
    }
}

/// 一个样本的完整记录。`idx` 是原始样本下标,汇总前必须按它排序。
#[derive(Clone, Debug)]
struct CaseRecord {
    idx: usize,
    category: String,
    pinyin_len: usize,
    context_len: usize,
    pool_size: usize,
    admitted_count: usize,
    gold_in_pool: bool,
    gold_admitted: bool,
    base_us: u64,
    arms: [ArmCase; ARM_COUNT],
    baseline_audit: Option<GoldPublishAudit>,
    fusion_ar_audit: Option<GoldPublishAudit>,
    fusion_bidir_audit: Option<GoldPublishAudit>,
    /// `--recall-audit` 开启时每例的词图/束归因。
    recall_audit: Option<RecallAudit>,
}

impl CaseRecord {
    fn new(idx: usize, case: &Case) -> Self {
        Self {
            idx,
            category: case.category.clone(),
            pinyin_len: case.pinyin.chars().count(),
            context_len: case.context.chars().count(),
            pool_size: 0,
            admitted_count: 0,
            gold_in_pool: false,
            gold_admitted: false,
            base_us: 0,
            arms: Default::default(),
            baseline_audit: None,
            fusion_ar_audit: None,
            fusion_bidir_audit: None,
            recall_audit: None,
        }
    }
}

/// 按分类拆开的精确可达集合。
#[derive(Clone, Copy, Debug, Default)]
struct CategoryStats {
    total: usize,
    top1: usize,
    top5: usize,
    pool_reachable: usize,
    admitted_reachable: usize,
    published_reachable: usize,
    admitted_and_published: usize,
    admitted_not_published: usize,
    published_not_admitted: usize,
}

#[derive(Default)]
struct ArmStats {
    total: usize,
    pool_reachable: usize,
    admitted_reachable: usize,
    published_reachable: usize,
    admitted_and_published: usize,
    admitted_not_published: usize,
    published_not_admitted: usize,
    top1: usize,
    top5: usize,
    mrr: f64,
    /// 收到融合报告的样本数;没有神经证据的臂恒为 0。
    batches: usize,
    complete_batches: usize,
    tree_applied: usize,
    fallbacks: usize,
    fallback_reasons: BTreeMap<String, usize>,
    /// 纯神经模型评分耗时(微秒)。
    score_latencies_us: Vec<u64>,
    /// 融合 + 唯一发布耗时(微秒)。
    fuse_latencies_us: Vec<u64>,
    by_cat: BTreeMap<String, CategoryStats>,
}

impl ArmStats {
    /// 从排序后的逐例记录重建整臂统计。
    fn aggregate(records: &[CaseRecord], arm: usize) -> Self {
        let mut stats = Self::default();
        for record in records {
            stats.apply(record, &record.arms[arm]);
        }
        stats
    }

    /// 记录一条样本;所有计数都只从这一份逐例记录推导。
    fn apply(&mut self, record: &CaseRecord, arm: &ArmCase) {
        if !arm.evaluated {
            return;
        }
        self.total += 1;
        self.score_latencies_us.push(arm.score_us);
        self.fuse_latencies_us.push(arm.fuse_us);
        if record.gold_in_pool {
            self.pool_reachable += 1;
        }
        if record.gold_admitted {
            self.admitted_reachable += 1;
        }
        let published = arm.rank.is_some();
        let hit1 = arm.rank == Some(0);
        let hit5 = arm.rank.is_some_and(|rank| rank < 5);
        if published {
            self.published_reachable += 1;
        }
        if record.gold_admitted && published {
            self.admitted_and_published += 1;
        }
        if record.gold_admitted && !published {
            self.admitted_not_published += 1;
        }
        if published && !record.gold_admitted {
            self.published_not_admitted += 1;
        }
        if let Some(rank) = arm.rank {
            self.mrr += 1.0 / (rank + 1) as f64;
        }
        if hit1 {
            self.top1 += 1;
        }
        if hit5 {
            self.top5 += 1;
        }
        if arm.batch {
            self.batches += 1;
            if arm.complete_batch {
                self.complete_batches += 1;
            }
            if arm.tree_applied {
                self.tree_applied += 1;
            }
            if let Some(reason) = arm.fallback_reason.as_ref() {
                self.fallbacks += 1;
                *self.fallback_reasons.entry(reason.clone()).or_default() += 1;
            }
        }
        let cat = self.by_cat.entry(record.category.clone()).or_default();
        cat.total += 1;
        cat.top1 += usize::from(hit1);
        cat.top5 += usize::from(hit5);
        cat.pool_reachable += usize::from(record.gold_in_pool);
        cat.admitted_reachable += usize::from(record.gold_admitted);
        cat.published_reachable += usize::from(published);
        cat.admitted_and_published += usize::from(record.gold_admitted && published);
        cat.admitted_not_published += usize::from(record.gold_admitted && !published);
        cat.published_not_admitted += usize::from(published && !record.gold_admitted);
    }

    fn top1_pct(&self) -> f64 {
        100.0 * self.top1 as f64 / self.total.max(1) as f64
    }

    fn top5_pct(&self) -> f64 {
        100.0 * self.top5 as f64 / self.total.max(1) as f64
    }

    fn mrr_mean(&self) -> f64 {
        self.mrr / self.total.max(1) as f64
    }

    fn share(part: usize, total: usize) -> Option<f64> {
        (total > 0).then(|| 100.0 * part as f64 / total as f64)
    }
}

/// 一份延迟样本的 (P50, P95);空样本返回 `(0, 0)`。
fn latency_pair(values: &[u64]) -> (u64, u64) {
    if values.is_empty() {
        return (0, 0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let at = |pct: f64| sorted[((sorted.len() - 1) as f64 * pct).round() as usize];
    (at(0.50), at(0.95))
}

/// 一份资产的来源声明。
#[derive(Clone, Debug)]
enum AssetSpec {
    /// 显式关闭(`--no-*` 或值 `"none"`),对应臂直接跳过。
    Off,
    /// 用户显式给出的路径:不存在就是错误。
    Explicit(PathBuf),
    /// 程序内置的默认路径:不存在只标记 `absent (default)` 并跳过。
    Default(PathBuf),
}

impl AssetSpec {
    fn explicit(value: String) -> Self {
        if value == "none" || value == "off" {
            Self::Off
        } else {
            Self::Explicit(PathBuf::from(value))
        }
    }

    fn default_at(path: &str) -> Self {
        Self::Default(PathBuf::from(path))
    }
}

/// 清单里一条资产的状态。
#[derive(Clone, Debug, PartialEq, Eq)]
enum AssetState {
    /// 自己加载。
    Loaded,
    /// 复用另一条资产的树(共享兼容选项)。
    Shared(&'static str),
    /// 缺省路径不存在:标记并跳过。
    AbsentDefault,
    /// 显式关闭。
    Off,
}

/// GBDT 树的结构元信息。
#[derive(Clone, Debug)]
struct TreeMeta {
    tree_count: usize,
    feature_count: u16,
    score_mode: &'static str,
}

#[derive(Clone, Debug)]
struct ManifestEntry {
    role: &'static str,
    spec: AssetSpec,
    state: AssetState,
    sha256: Option<String>,
    bytes: Option<u64>,
    tree: Option<TreeMeta>,
    /// 实际加载状态(LYCM/LYCI),普通文件为 `None`。
    status: Option<String>,
    /// 条件模型内容修订;index 与 conditional 共用同一个来源修订。
    revision: Option<u64>,
}

/// 开跑前的固定资产清单:实际加载了哪些文件、哈希是多少、树是什么形状。
#[derive(Default)]
struct Manifest {
    entries: Vec<ManifestEntry>,
}

impl Manifest {
    fn push(&mut self, entry: ManifestEntry) {
        self.entries.push(entry);
    }

    fn record_loaded(&mut self, role: &'static str, spec: &AssetSpec, sha256: String, bytes: u64) {
        self.push(ManifestEntry {
            role,
            spec: spec.clone(),
            state: AssetState::Loaded,
            sha256: Some(sha256),
            bytes: Some(bytes),
            tree: None,
            status: None,
            revision: None,
        });
    }

    /// 记录一份可选资产的实际加载结果;文件存在时保留真实哈希与字节数,
    /// 即使条件模型/索引校验失败也如实登记 `status`。
    fn record_probed(
        &mut self,
        role: &'static str,
        spec: &AssetSpec,
        sha256: Option<String>,
        bytes: Option<u64>,
        status: &str,
        revision: Option<u64>,
    ) {
        self.push(ManifestEntry {
            role,
            spec: spec.clone(),
            state: if sha256.is_some() {
                AssetState::Loaded
            } else {
                AssetState::AbsentDefault
            },
            sha256,
            bytes,
            tree: None,
            status: Some(status.to_owned()),
            revision,
        });
    }

    fn record_absent(&mut self, role: &'static str, spec: &AssetSpec) {
        self.push(ManifestEntry {
            role,
            spec: spec.clone(),
            state: AssetState::AbsentDefault,
            sha256: None,
            bytes: None,
            tree: None,
            status: None,
            revision: None,
        });
    }

    fn record_off(&mut self, role: &'static str, spec: &AssetSpec) {
        self.push(ManifestEntry {
            role,
            spec: spec.clone(),
            state: AssetState::Off,
            sha256: None,
            bytes: None,
            tree: None,
            status: None,
            revision: None,
        });
    }

    /// 把一条资产改写成「复用另一条资产的树」。
    fn mark_shared(&mut self, role: &'static str, from: &'static str) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.role == role) {
            entry.state = AssetState::Shared(from);
            entry.sha256 = None;
            entry.bytes = None;
            entry.tree = None;
            entry.status = None;
            entry.revision = None;
            return;
        }
        self.push(ManifestEntry {
            role,
            spec: AssetSpec::Off,
            state: AssetState::Shared(from),
            sha256: None,
            bytes: None,
            tree: None,
            status: None,
            revision: None,
        });
    }

    fn attach_tree(&mut self, role: &'static str, tree: TreeMeta) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.role == role) {
            entry.tree = Some(tree);
        }
    }

    fn find(&self, role: &str) -> Option<&ManifestEntry> {
        self.entries.iter().find(|entry| entry.role == role)
    }

    fn print(&self) {
        println!("\n固定资产清单 (SHA-256; 含可选 LYCM/LYCI 实际加载状态):");
        for entry in &self.entries {
            let path = match &entry.spec {
                AssetSpec::Off => "(off)".to_owned(),
                AssetSpec::Explicit(path) | AssetSpec::Default(path) => path.display().to_string(),
            };
            match &entry.state {
                AssetState::Loaded => {
                    println!("  [{role}] {path}", role = entry.role);
                    let tree = match &entry.tree {
                        Some(tree) => format!(
                            "  trees={} features={} mode={}",
                            tree.tree_count, tree.feature_count, tree.score_mode
                        ),
                        None => String::new(),
                    };
                    let optional = match (&entry.status, entry.revision) {
                        (Some(status), Some(revision)) => {
                            format!("  status={status} revision={revision}")
                        }
                        (Some(status), None) => format!("  status={status}"),
                        (None, _) => String::new(),
                    };
                    println!(
                        "      bytes={} sha256={}{tree}{optional}",
                        entry.bytes.unwrap_or(0),
                        entry.sha256.as_deref().unwrap_or("-")
                    );
                }
                AssetState::Shared(from) => {
                    println!(
                        "  [{role}] shared({from}) —— 没有自己的专树,复用该树",
                        role = entry.role
                    );
                }
                AssetState::AbsentDefault => {
                    let optional = match (&entry.status, entry.revision) {
                        (Some(status), Some(revision)) => {
                            format!("  status={status} revision={revision}")
                        }
                        (Some(status), None) => format!("  status={status}"),
                        (None, _) => String::new(),
                    };
                    println!("  [{}] absent (default) —— {path}{optional}", entry.role);
                }
                AssetState::Off => {
                    println!("  [{}] off —— 未要求这一臂", entry.role);
                }
            }
        }
    }

    fn to_json(&self) -> Value {
        let assets: Vec<Value> = self
            .entries
            .iter()
            .map(|entry| {
                let (state, path) = match (&entry.state, &entry.spec) {
                    (AssetState::Loaded, spec) => ("loaded", asset_path(spec)),
                    (AssetState::Shared(from), spec) => (
                        "shared",
                        asset_path(spec).map(|path| format!("{path} -> {from}")),
                    ),
                    (AssetState::AbsentDefault, spec) => ("absent_default", asset_path(spec)),
                    (AssetState::Off, _) => ("off", None),
                };
                json!({
                    "role": entry.role,
                    "state": state,
                    "path": path,
                    "sha256": entry.sha256,
                    "bytes": entry.bytes,
                    "status": entry.status,
                    "revision": entry.revision,
                    "tree": entry.tree.as_ref().map(|tree| json!({
                        "tree_count": tree.tree_count,
                        "feature_count": tree.feature_count,
                        "score_mode": tree.score_mode,
                    })),
                })
            })
            .collect();
        Value::Array(assets)
    }
}

fn asset_path(spec: &AssetSpec) -> Option<String> {
    match spec {
        AssetSpec::Off => None,
        AssetSpec::Explicit(path) | AssetSpec::Default(path) => Some(path.display().to_string()),
    }
}

pub fn run(args: &[String]) -> i32 {
    match execute(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("rank-eval: {err}");
            2
        }
    }
}

pub(super) const USAGE: &str = "\
用法: lueying-bench rank-eval --cases <测试集.tsv> [选项]

必需参数:
  --cases <路径>   显式指定非空测试集 TSV 路径（不再有默认测试集）

可选参数:
  --dict <路径>     主词典（默认 data/main.pyd4）
  --gram <路径>     搭配表（默认 data/collocation.bin）
  --limit <N>       最多评估 N 条样本
  --threads <N>     工作线程数
  --json <路径>     汇总 JSON 输出路径
  --cases-jsonl <路径>  逐例 JSONL 输出路径
  --key-replay <jsonl>  逐键动态截止诊断（需 --cases、AR+fusion_ar、--threads 1；
                    与 --json/--cases-jsonl/--publish-audit/--recall-audit/--ablate 冲突）
  --publish-audit / --recall-audit
  --ablate <预设>   诊断消融预设（ar / bidir / w1 / all）
  --no-fast / --no-fusion / --no-ar / --no-bidir
  --help, -h        显示本使用提示

逐键 JSONL: idx/category/key_index(0 基)/is_final、base_us/frame_us/admission_us/\nscore_us/fusion_us/total_us、status、budget、admitted、tree_applied；末键附加\ngold_in_pool、gold_admitted、final_rank_0based(0 基)、pre_publish_top1_correct。\n未观察到的布尔与名次写 null，绝不冒充 false：status=applied 只表示批次成功发布，\n是否真正用树看 tree_applied；没有评分报告时 tree_applied 与 pre_publish_top1_correct\n均为 null。只模拟单线程、仅左文的输入，截止线固定取生产默认值，不含 Windows\n消息队列；status=late 时已发生的同步调用耗时照实记录（窗口已过则不调用模型，score_us\n为 null），回包后再按融合预留判迟到。\n";

/// 全部命令行选项。资产用 [`AssetSpec`] 表达,区分「显式」与「缺省」。
struct Options {
    help: bool,
    dict: PathBuf,
    gram: PathBuf,
    cases: PathBuf,
    fast: AssetSpec,
    fusion: AssetSpec,
    fusion_ar: AssetSpec,
    fusion_bidir: AssetSpec,
    fusion_both: AssetSpec,
    /// 基准诊断消融(W1 148 维 NeuralResidual 树专用);不属于默认评测路径。
    w1_tree: AssetSpec,
    calibrator: AssetSpec,
    bidir_calibrator: AssetSpec,
    ar_model: AssetSpec,
    bidir_model: AssetSpec,
    limit: Option<usize>,
    threads: usize,
    json: Option<PathBuf>,
    /// 逐例 JSONL 导出路径;`None` 时不写候选正文相关诊断。
    cases_jsonl: Option<PathBuf>,
    /// 逐键同步截止诊断的 JSONL 输出路径;`None` 时固定模式完全不变。
    key_replay: Option<PathBuf>,
    /// 离线发布反事实审计;默认关闭,不增加正常评测耗时。
    publish_audit: bool,
    /// 逐列词图与 Beam 首次丢失归因;默认关闭,关闭时不开启追踪。
    recall_audit: bool,
    /// 仅基准诊断:特征消融预设(`ar` / `bidir` / `w1` / `all`)。
    /// `None` 时走原有七臂评测路径,行为逐位不变。
    ablate: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self {
            help: false,
            dict: PathBuf::from("data/main.pyd4"),
            gram: PathBuf::from("data/collocation.bin"),
            cases: PathBuf::new(),
            fast: AssetSpec::default_at("data/rank-fast-v1.bin"),
            fusion: AssetSpec::default_at("data/rank-fusion-v1.bin"),
            // 三个专树默认关闭:没有显式传入时复用 `--fusion` 的共享树。
            fusion_ar: AssetSpec::Off,
            fusion_bidir: AssetSpec::Off,
            fusion_both: AssetSpec::Off,
            w1_tree: AssetSpec::Off,
            calibrator: AssetSpec::default_at("data/rank-calibration-v1.bin"),
            bidir_calibrator: AssetSpec::default_at("data/rank-bidir-calibration-v1.txt"),
            ar_model: AssetSpec::default_at("data/rerank/rerank-unified.safetensors"),
            bidir_model: AssetSpec::default_at("data/rerank-bidirectional-v1.safetensors"),
            limit: None,
            threads: std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(4),
            json: None,
            cases_jsonl: None,
            key_replay: None,
            publish_audit: false,
            recall_audit: false,
            ablate: None,
        };
        if args.iter().any(|arg| arg == "--help" || arg == "-h") {
            options.help = true;
            return Ok(options);
        }
        let mut i = if args.first().is_some_and(|s| s == "rank-eval") {
            1
        } else if args.get(1).is_some_and(|s| s == "rank-eval") {
            2
        } else {
            0
        };
        while i < args.len() {
            let next = |i: &mut usize, flag: &str| -> Result<String, String> {
                *i += 1;
                args.get(*i)
                    .cloned()
                    .ok_or_else(|| format!("{flag} 缺少参数"))
            };
            match args[i].as_str() {
                "--dict" => options.dict = PathBuf::from(next(&mut i, "--dict")?),
                "--gram" => options.gram = PathBuf::from(next(&mut i, "--gram")?),
                "--cases" => {
                    i += 1;
                    let value = args
                        .get(i)
                        .ok_or_else(|| "--cases 缺少显式测试集路径".to_owned())?;
                    let trimmed = value.trim();
                    if trimmed.is_empty() {
                        return Err("--cases 需要非空的显式测试集路径".to_owned());
                    }
                    if trimmed.starts_with('-') {
                        return Err(format!(
                            "--cases 需要显式测试集路径，不能把后续开关 `{value}` 当作路径"
                        ));
                    }
                    options.cases = PathBuf::from(value);
                }
                "--fast" => options.fast = AssetSpec::explicit(next(&mut i, "--fast")?),
                "--fusion" => options.fusion = AssetSpec::explicit(next(&mut i, "--fusion")?),
                "--fusion-ar" => {
                    options.fusion_ar = AssetSpec::explicit(next(&mut i, "--fusion-ar")?)
                }
                "--fusion-bidir" => {
                    options.fusion_bidir = AssetSpec::explicit(next(&mut i, "--fusion-bidir")?)
                }
                "--fusion-both" => {
                    options.fusion_both = AssetSpec::explicit(next(&mut i, "--fusion-both")?)
                }
                "--w1-tree" => options.w1_tree = AssetSpec::explicit(next(&mut i, "--w1-tree")?),
                "--calibrator" => {
                    options.calibrator = AssetSpec::explicit(next(&mut i, "--calibrator")?)
                }
                "--bidir-calibrator" => {
                    options.bidir_calibrator =
                        AssetSpec::explicit(next(&mut i, "--bidir-calibrator")?)
                }
                "--ar-model" => options.ar_model = AssetSpec::explicit(next(&mut i, "--ar-model")?),
                "--bidir-model" => {
                    options.bidir_model = AssetSpec::explicit(next(&mut i, "--bidir-model")?)
                }
                "--json" => options.json = Some(PathBuf::from(next(&mut i, "--json")?)),
                "--cases-jsonl" => {
                    options.cases_jsonl = Some(PathBuf::from(next(&mut i, "--cases-jsonl")?))
                }
                "--key-replay" => {
                    let value = next(&mut i, "--key-replay")?;
                    if value.trim().is_empty() {
                        return Err("--key-replay 需要非空 JSONL 输出路径".to_owned());
                    }
                    options.key_replay = Some(PathBuf::from(value));
                }
                "--publish-audit" => options.publish_audit = true,
                "--recall-audit" => options.recall_audit = true,
                "--ablate" => options.ablate = Some(next(&mut i, "--ablate")?),
                "--no-fast" => options.fast = AssetSpec::Off,
                "--no-fusion" => {
                    options.fusion = AssetSpec::Off;
                    options.fusion_ar = AssetSpec::Off;
                    options.fusion_bidir = AssetSpec::Off;
                    options.fusion_both = AssetSpec::Off;
                    options.w1_tree = AssetSpec::Off;
                }
                "--no-ar" => options.ar_model = AssetSpec::Off,
                "--no-bidir" => options.bidir_model = AssetSpec::Off,
                "--limit" => {
                    options.limit = Some(
                        next(&mut i, "--limit")?
                            .parse()
                            .map_err(|e| format!("--limit 无效: {e}"))?,
                    )
                }
                "--threads" => {
                    options.threads = next(&mut i, "--threads")?
                        .parse()
                        .map_err(|e| format!("--threads 无效: {e}"))?
                }
                other => return Err(format!("未知参数: {other}")),
            }
            i += 1;
        }
        if options.cases.as_os_str().is_empty() {
            return Err("缺少 --cases <显式测试集路径>: 必须显式指定非空测试集路径".to_owned());
        }
        Ok(options)
    }
}

/// 召回漏斗的六类严格互斥归因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecallLossClass {
    InPool,
    KilledAtPoolMerge,
    KilledByBeamCap,
    KilledByNodeCap,
    KilledByTraversalBudget,
    NoDictOrLookupHit,
}

const RECALL_LOSS_CLASSES: [RecallLossClass; 6] = [
    RecallLossClass::InPool,
    RecallLossClass::KilledAtPoolMerge,
    RecallLossClass::KilledByBeamCap,
    RecallLossClass::KilledByNodeCap,
    RecallLossClass::KilledByTraversalBudget,
    RecallLossClass::NoDictOrLookupHit,
];

impl RecallLossClass {
    fn as_str(self) -> &'static str {
        match self {
            Self::InPool => "in_pool",
            Self::KilledAtPoolMerge => "killed_at_pool_merge",
            Self::KilledByBeamCap => "killed_by_beam_cap",
            Self::KilledByNodeCap => "killed_by_node_cap",
            Self::KilledByTraversalBudget => "killed_by_traversal_budget",
            Self::NoDictOrLookupHit => "no_dict_or_lookup_hit",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// 一条样本的精确词图/束归因。
#[derive(Clone, Debug)]
struct RecallAudit {
    class: RecallLossClass,
    gold_chars: usize,
    final_beam_hit: bool,
    kept_nodes_reach_end: bool,
    all_nodes_reach_end: bool,
    max_kept_node_chars: usize,
    max_all_node_chars: usize,
    max_beam_prefix_chars: usize,
}

impl RecallAudit {
    fn classify(report: &TraceReport, pinyin: &str, gold: &str, pool_hit: bool) -> Self {
        let char_offsets = char_byte_offsets(gold);
        let input_end = pinyin.trim_end_matches('\'').len();
        let (kept_nodes_reach_end, max_kept_node_chars) =
            dag_max_gold_chars(&report.nodes, pinyin, gold, &char_offsets, input_end, true);
        let (all_nodes_reach_end, max_all_node_chars) =
            dag_max_gold_chars(&report.nodes, pinyin, gold, &char_offsets, input_end, false);
        let (final_beam_hit, max_beam_prefix_chars) =
            beam_survival(&report.columns, gold, input_end);
        let class = if pool_hit {
            RecallLossClass::InPool
        } else if final_beam_hit {
            RecallLossClass::KilledAtPoolMerge
        } else if kept_nodes_reach_end {
            RecallLossClass::KilledByBeamCap
        } else if all_nodes_reach_end {
            RecallLossClass::KilledByNodeCap
        } else if report.traversal_truncated {
            RecallLossClass::KilledByTraversalBudget
        } else {
            RecallLossClass::NoDictOrLookupHit
        };
        Self {
            class,
            gold_chars: char_offsets.len().saturating_sub(1),
            final_beam_hit,
            kept_nodes_reach_end,
            all_nodes_reach_end,
            max_kept_node_chars,
            max_all_node_chars,
            max_beam_prefix_chars,
        }
    }

    fn beam_prefix_ratio(&self) -> Option<f64> {
        (self.gold_chars > 0).then(|| self.max_beam_prefix_chars as f64 / self.gold_chars as f64)
    }
}

/// `gold` 的字符边界字节偏移,长度恒为「字符数 + 1」。
fn char_byte_offsets(text: &str) -> Vec<usize> {
    let mut offsets: Vec<usize> = text.char_indices().map(|(offset, _)| offset).collect();
    offsets.push(text.len());
    offsets
}

/// 在词图上求 `(input_end, gold 末尾)` 是否可达，以及可达的最大 gold 字符数。
///
/// 状态是 `(原始输入字节位置, gold 字符下标)`；隔音符不产出词节点，但路径可以
/// 直接跨过它。`only_kept` 为真时只使用未被节点上限剪掉的词。
fn dag_max_gold_chars(
    nodes: &[NodeTrace],
    pinyin: &str,
    gold: &str,
    char_offsets: &[usize],
    input_end: usize,
    only_kept: bool,
) -> (bool, usize) {
    let gold_chars = char_offsets.len().saturating_sub(1);
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::new();
    seen.insert((0usize, 0usize));
    queue.push_back((0usize, 0usize));
    let mut max_chars = 0usize;
    let mut reached_end = false;
    while let Some((pos, char_idx)) = queue.pop_front() {
        max_chars = max_chars.max(char_idx);
        if pos == input_end {
            reached_end |= char_idx == gold_chars;
            continue;
        }
        if pinyin.as_bytes()[pos] == b'\'' {
            let next = (pos + 1, char_idx);
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
        let Some(rest) = gold.get(char_offsets[char_idx]..) else {
            continue;
        };
        for node in nodes {
            if node.start != pos || (only_kept && !node.kept) {
                continue;
            }
            let consuming = node.word.chars().count();
            if node.end <= pos || node.end > input_end || consuming == 0 {
                continue;
            }
            if !rest.starts_with(&node.word) {
                continue;
            }
            let next_char_idx = char_idx + consuming;
            if next_char_idx > gold_chars {
                continue;
            }
            let next = (node.end, next_char_idx);
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    (reached_end, max_chars)
}

/// 末束是否包含完整 `gold`，以及所有列里能作为 `gold` 前缀的最长文本。
fn beam_survival(columns: &[ColumnTrace], gold: &str, input_end: usize) -> (bool, usize) {
    let final_beam_hit = columns
        .iter()
        .rev()
        .find(|column| column.end == input_end)
        .or_else(|| columns.last())
        .is_some_and(|column| column.texts.iter().any(|text| text == gold));
    let max_prefix_chars = columns
        .iter()
        .flat_map(|column| &column.texts)
        .filter(|text| gold.starts_with(text.as_str()))
        .map(|text| text.chars().count())
        .max()
        .unwrap_or(0);
    (final_beam_hit, max_prefix_chars)
}

/// 一份汇总（全局或某个 category）的召回漏斗计数。
#[derive(Clone, Debug, Default)]
struct RecallAuditStats {
    total: usize,
    classes: [usize; RECALL_LOSS_CLASSES.len()],
    no_dict_zero_prefix: usize,
    no_dict_partial_prefix: usize,
    no_dict_full_chars_unaligned: usize,
    beam_cap_prefix_ratio_sum: f64,
    beam_cap_count: usize,
}

impl RecallAuditStats {
    fn add(&mut self, audit: &RecallAudit) {
        self.total += 1;
        self.classes[audit.class.index()] += 1;
        if audit.class == RecallLossClass::NoDictOrLookupHit {
            if audit.max_all_node_chars == 0 {
                self.no_dict_zero_prefix += 1;
            } else if audit.max_all_node_chars < audit.gold_chars {
                self.no_dict_partial_prefix += 1;
            } else if audit.max_all_node_chars == audit.gold_chars && !audit.all_nodes_reach_end {
                self.no_dict_full_chars_unaligned += 1;
            }
        }
        if audit.class == RecallLossClass::KilledByBeamCap
            && let Some(ratio) = audit.beam_prefix_ratio()
        {
            self.beam_cap_prefix_ratio_sum += ratio;
            self.beam_cap_count += 1;
        }
    }

    fn count(&self, class: RecallLossClass) -> usize {
        self.classes[class.index()]
    }

    fn pct(&self, class: RecallLossClass) -> f64 {
        100.0 * self.count(class) as f64 / self.total.max(1) as f64
    }

    fn avg_beam_prefix_ratio(&self) -> Option<f64> {
        (self.beam_cap_count > 0)
            .then(|| self.beam_cap_prefix_ratio_sum / self.beam_cap_count as f64)
    }
}

#[derive(Clone, Debug, Default)]
struct RecallAuditReport {
    total: usize,
    stats: RecallAuditStats,
    by_category: BTreeMap<String, RecallAuditStats>,
    cases: Vec<RecallAuditCase>,
}

/// `--json` 里的逐例审计，保留完整 DAG/束判定，不只给汇总。
#[derive(Clone, Debug)]
struct RecallAuditCase {
    idx: usize,
    category: String,
    class: RecallLossClass,
    gold_chars: usize,
    final_beam_hit: bool,
    kept_nodes_reach_end: bool,
    all_nodes_reach_end: bool,
    max_kept_node_chars: usize,
    max_all_node_chars: usize,
    max_beam_prefix_chars: usize,
}

fn build_recall_audit(records: &[CaseRecord]) -> RecallAuditReport {
    let mut report = RecallAuditReport::default();
    for record in records {
        let Some(audit) = record.recall_audit.as_ref() else {
            continue;
        };
        report.total += 1;
        report.stats.add(audit);
        report
            .by_category
            .entry(record.category.clone())
            .or_default()
            .add(audit);
        report.cases.push(RecallAuditCase {
            idx: record.idx,
            category: record.category.clone(),
            class: audit.class,
            gold_chars: audit.gold_chars,
            final_beam_hit: audit.final_beam_hit,
            kept_nodes_reach_end: audit.kept_nodes_reach_end,
            all_nodes_reach_end: audit.all_nodes_reach_end,
            max_kept_node_chars: audit.max_kept_node_chars,
            max_all_node_chars: audit.max_all_node_chars,
            max_beam_prefix_chars: audit.max_beam_prefix_chars,
        });
    }
    report
}

fn recall_audit_stats_json(stats: &RecallAuditStats) -> Value {
    let classes: serde_json::Map<String, Value> = RECALL_LOSS_CLASSES
        .iter()
        .map(|&class| {
            (
                class.as_str().to_owned(),
                json!({
                    "count": stats.count(class),
                    "pct": stats.pct(class),
                }),
            )
        })
        .collect();
    json!({
        "total": stats.total,
        "classes": classes,
        "no_dict_breakdown": {
            "max_all_node_chars_zero": stats.no_dict_zero_prefix,
            "max_all_node_chars_partial": stats.no_dict_partial_prefix,
            "max_all_node_chars_full_unaligned": stats.no_dict_full_chars_unaligned,
        },
        "avg_beam_prefix_ratio": stats.avg_beam_prefix_ratio(),
    })
}

fn recall_audit_json(report: &RecallAuditReport) -> Value {
    let by_category: serde_json::Map<String, Value> = report
        .by_category
        .iter()
        .map(|(category, stats)| (category.clone(), recall_audit_stats_json(stats)))
        .collect();
    let cases: Vec<Value> = report
        .cases
        .iter()
        .map(|case| {
            json!({
                "idx": case.idx,
                "category": case.category,
                "class": case.class.as_str(),
                "gold_chars": case.gold_chars,
                "final_beam_hit": case.final_beam_hit,
                "kept_nodes_reach_end": case.kept_nodes_reach_end,
                "all_nodes_reach_end": case.all_nodes_reach_end,
                "max_kept_node_chars": case.max_kept_node_chars,
                "max_all_node_chars": case.max_all_node_chars,
                "max_beam_prefix_chars": case.max_beam_prefix_chars,
                "beam_prefix_ratio": (case.gold_chars > 0).then(|| {
                    case.max_beam_prefix_chars as f64 / case.gold_chars as f64
                }),
            })
        })
        .collect();
    json!({
        "total": report.total,
        "global": recall_audit_stats_json(&report.stats),
        "by_category": by_category,
        "cases": cases,
    })
}

fn print_recall_audit_row(label: &str, stats: &RecallAuditStats) {
    let beam_survival = stats
        .avg_beam_prefix_ratio()
        .map_or_else(|| "-".to_owned(), |ratio| format!("{:.2}", 100.0 * ratio));
    println!(
        "{:<28} {:>7} {:>9.2} {:>15.2} {:>17.2} {:>8.2} {:>8.2} {:>9.2} {:>33}",
        label,
        stats.total,
        stats.pct(RecallLossClass::InPool),
        stats.pct(RecallLossClass::NoDictOrLookupHit),
        stats.pct(RecallLossClass::KilledByTraversalBudget),
        stats.pct(RecallLossClass::KilledByNodeCap),
        stats.pct(RecallLossClass::KilledByBeamCap),
        stats.pct(RecallLossClass::KilledAtPoolMerge),
        beam_survival,
    );
}

fn print_recall_audit(report: &RecallAuditReport) {
    println!("\n召回漏斗归因 (--recall-audit, N={}):", report.total);
    println!(
        "{:<28} {:>7} {:>9} {:>15} {:>17} {:>8} {:>8} {:>9} {:>33}",
        "bucket",
        "total",
        "InPool%",
        "NoDict/Lookup%",
        "TraversalBudget%",
        "NodeCap%",
        "BeamCap%",
        "PoolMerge%",
        "avg_beam_survival_on_beamcap%"
    );
    println!("{}", "-".repeat(149));
    print_recall_audit_row("global", &report.stats);
    for (category, stats) in &report.by_category {
        print_recall_audit_row(category, stats);
    }

    println!("\nNoDictOrLookupHit 细分 (zero / partial / full_chars_not_aligned):");
    println!(
        "{:<28} {:>7} {:>9} {:>9} {:>23}",
        "bucket", "total", "zero", "partial", "full_chars_not_aligned"
    );
    for (label, stats) in std::iter::once(("global", &report.stats)).chain(
        report
            .by_category
            .iter()
            .map(|(category, stats)| (category.as_str(), stats)),
    ) {
        println!(
            "{:<28} {:>7} {:>9} {:>9} {:>23}",
            label,
            stats.total,
            stats.no_dict_zero_prefix,
            stats.no_dict_partial_prefix,
            stats.no_dict_full_chars_unaligned
        );
    }
}

/// 实际参与评分的融合器与神经模型。
struct Arms {
    /// 只有快速 GBDT 的臂;没有树时为 `None`。
    fast: Option<RankFusion>,
    /// 只有神经证据、没有 GBDT 的臂共用这个融合器。
    plain: RankFusion,
    /// 纯双向证据的臂(独立校准器,无 GBDT)。
    bidir_only: RankFusion,
    fusion_ar: Option<RankFusion>,
    fusion_bidir: Option<RankFusion>,
    fusion_both: Option<RankFusion>,
    ar_model: Option<Arc<SentenceModel>>,
    bidir_model: Option<Arc<BidirectionalTransformer>>,
}

fn execute(args: &[String]) -> Result<(), String> {
    let options = Options::parse(args)?;
    if options.help {
        print!("{USAGE}");
        return Ok(());
    }
    if options.key_replay.is_some() {
        if options.ablate.is_some() {
            return Err("--key-replay 与 --ablate 冲突".to_owned());
        }
        if options.threads != 1 {
            return Err("--key-replay 需要 --threads 1（单线程逐键同步模拟）".to_owned());
        }
        if options.publish_audit
            || options.recall_audit
            || options.cases_jsonl.is_some()
            || options.json.is_some()
        {
            return Err(
                "--key-replay 与 --publish-audit/--recall-audit/--cases-jsonl/--json 冲突"
                    .to_owned(),
            );
        }
    }
    // 诊断消融是独立入口:没有 `--ablate` 时生产路径逐位不变。
    if options.ablate.is_some() {
        return execute_ablation(&options);
    }
    let cases = load_cases(&options.cases, options.limit)?;
    let mut manifest = Manifest::default();

    // 词典、搭配表与评测集是必需输入:缺失即错误。
    let (dict, bad) =
        Dictionary::from_path(&options.dict).map_err(|e| format!("读词典失败: {e}"))?;
    if bad != 0 {
        return Err(format!("词典有 {bad} 坏行"));
    }
    let dict = Arc::new(dict);
    let gram = Arc::new(Gram::open(&options.gram).map_err(|e| format!("读搭配表失败: {e}"))?);
    for (role, path) in [
        ("dict", &options.dict),
        ("gram", &options.gram),
        ("eval-cases", &options.cases),
    ] {
        let spec = AssetSpec::Explicit(path.clone());
        let (sha256, bytes) = digest_file(path)?;
        manifest.record_loaded(role, &spec, sha256, bytes);
    }
    // 同目录可选 LYCM/LYCI:无论加载成败都登记真实哈希与状态,方便复现。
    let conditional_path = options.gram.with_file_name("conditional.bin");
    record_optional_asset(
        &mut manifest,
        "conditional",
        &conditional_path,
        gram.conditional_status().as_str(),
        gram.conditional_revision(),
    )?;
    let conditional_index_path = options.gram.with_file_name("conditional.lyci");
    record_optional_asset(
        &mut manifest,
        "conditional-index",
        &conditional_index_path,
        gram.conditional_index_status().as_str(),
        gram.conditional_revision(),
    )?;

    let fast_tree = load_tree(&mut manifest, "fast-gbdt", &options.fast)?;
    let fast_ranker = match fast_tree {
        Some(ensemble) => {
            FastRanker::with_model(ensemble).map_err(|e| format!("构造 FastRanker 失败: {e}"))?
        }
        None => FastRanker::baseline(),
    };
    let shared_tree = load_tree(&mut manifest, "fusion", &options.fusion)?;
    let fusion_ar_tree = load_tree(&mut manifest, "fusion-ar", &options.fusion_ar)?;
    let fusion_bidir_tree = load_tree(&mut manifest, "fusion-bidir", &options.fusion_bidir)?;
    let fusion_both_tree = load_tree(&mut manifest, "fusion-both", &options.fusion_both)?;

    // 共享兼容:没有自己那份专树时复用 `--fusion`,并把复用关系写进清单。
    let (fusion_ar_tree, fusion_bidir_tree, fusion_both_tree) = (
        reuse_or_share(&mut manifest, "fusion-ar", fusion_ar_tree, &shared_tree),
        reuse_or_share(
            &mut manifest,
            "fusion-bidir",
            fusion_bidir_tree,
            &shared_tree,
        ),
        reuse_or_share(&mut manifest, "fusion-both", fusion_both_tree, &shared_tree),
    );

    let calibrator = load_calibrator(&mut manifest, "calibrator", &options.calibrator)?;
    let bidir_calibrator =
        load_calibrator(&mut manifest, "bidir-calibrator", &options.bidir_calibrator)?;
    let ar_model = load_ar_model(&mut manifest, &options.ar_model)?;
    let bidir_model = load_bidir_model(&mut manifest, &options.bidir_model)?;

    // 缺省校准器缺失时绝不静默回退到 identity:打印警告并写进清单。
    if ar_model.is_some() && calibrator.is_none() {
        warn_default_calibrator("--calibrator", "AR");
    }
    if bidir_model.is_some() && bidir_calibrator.is_none() {
        warn_default_calibrator("--bidir-calibrator", "双向");
    }
    let calibrator = calibrator.unwrap_or_else(Calibrator::identity);
    let bidir_calibrator = bidir_calibrator.unwrap_or_else(Calibrator::identity);

    let budget = ScoreBudget {
        max_candidates: ADMISSION_CANDIDATES,
        max_trie_nodes: MAX_TRIE_NODES,
        remaining_us: SCORE_DEADLINE_US,
        allow_right_context: false,
        max_right_candidates: None,
        max_right_tokens: None,
    };
    let build_fusion = |tree: &TreeEnsemble, label: &str| -> Result<RankFusion, String> {
        RankFusion::new(fast_ranker.clone(), Some(tree.clone()), calibrator.clone())
            .map_err(|e| format!("构造 {label} 失败: {e}"))
            .map(|fusion| fusion.with_bidirectional_calibrator(bidir_calibrator.clone()))
    };
    let plain = RankFusion::baseline();
    let bidir_only = RankFusion::baseline().with_bidirectional_calibrator(bidir_calibrator.clone());
    let arms = Arms {
        fast: fast_ranker
            .has_model()
            .then(|| RankFusion::with_fast_ranker(fast_ranker.clone())),
        fusion_ar: fusion_ar_tree
            .as_ref()
            .map(|tree| build_fusion(tree, "fusion-ar"))
            .transpose()?,
        fusion_bidir: fusion_bidir_tree
            .as_ref()
            .map(|tree| build_fusion(tree, "fusion-bidir"))
            .transpose()?,
        fusion_both: fusion_both_tree
            .as_ref()
            .map(|tree| build_fusion(tree, "fusion-both"))
            .transpose()?,
        plain,
        bidir_only,
        ar_model,
        bidir_model,
    };

    // 逐键诊断在进入固定模式前分支:复用已加载资产,原七臂路径逐位不变。
    if let Some(path) = options.key_replay.as_ref() {
        return key_replay::run(path, &cases, &arms, &manifest, &dict, &gram);
    }

    println!(
        "rank-eval: {} ({} cases, {} threads)",
        options.cases.display(),
        cases.len(),
        options.threads
    );
    manifest.print();
    println!(
        "budget: max_candidates={}, max_trie_nodes={}, remaining_us={}",
        budget.max_candidates, budget.max_trie_nodes, budget.remaining_us
    );
    let mut enabled = vec!["baseline"];
    if arms.fast.is_some() {
        enabled.push("rank_fast");
    }
    if arms.ar_model.is_some() {
        enabled.push("ar_only");
        if arms.fusion_ar.is_some() {
            enabled.push("fusion_ar");
        }
    }
    if arms.bidir_model.is_some() {
        enabled.push("bidir_only");
        if arms.fusion_bidir.is_some() {
            enabled.push("fusion_bidir");
        }
    }
    // 联合臂需要两侧的神经证据,缺任何一侧都跑不起来。
    if arms.ar_model.is_some() && arms.bidir_model.is_some() && arms.fusion_both.is_some() {
        enabled.push("fusion_ar_bi");
    }
    println!("arms: {}", enabled.join(", "));

    let threads = options.threads.min(cases.len()).max(1);
    let arms = &arms;
    let publish_audit = options.publish_audit;
    let recall_audit = options.recall_audit;
    let cases_jsonl_needed = options.cases_jsonl.is_some();
    let shards = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for shard in 0..threads {
            let cases = &cases;
            let dict = &dict;
            let gram = &gram;
            handles.push(scope.spawn(move || {
                let mut engine =
                    Engine::new(Arc::clone(dict), Config::default()).with_gram(Arc::clone(gram));
                let mut ar_scorer = arms
                    .ar_model
                    .as_ref()
                    .map(|model| NeuralScorer::new(Arc::clone(model), MODEL_REVISION));
                let mut bi_scorer = arms.bidir_model.as_ref().map(|model| {
                    BidirectionalTransformerScorer::new(Arc::clone(model), MODEL_REVISION)
                });
                let mut records = Vec::new();

                for (idx, case) in cases.iter().enumerate() {
                    if idx % threads != shard {
                        continue;
                    }
                    let mut record = CaseRecord::new(idx, case);
                    engine.process(Key::Esc);
                    engine.clear_context();
                    engine.set_surrounding_context(SurroundingContext::left_only(&case.context));
                    if recall_audit {
                        engine.enable_trace();
                    }
                    let t0 = Instant::now();
                    engine.bench_cold_recompute(&case.pinyin);
                    let base_us = t0.elapsed().as_micros() as u64;
                    let recall_trace = if recall_audit {
                        let report = engine.trace_report().cloned();
                        engine.disable_trace();
                        report
                    } else {
                        None
                    };
                    record.base_us = base_us;
                    let base_cands = engine.candidates();
                    let base_rank = rank_of(&base_cands, &case.expected);
                    record.arms[ARM_BASELINE] = ArmCase::from_rank(base_rank, 0, base_us, None);

                    let Some(frame) = engine.prepare_ranking_frame() else {
                        record.recall_audit = recall_trace.as_ref().map(|report| {
                            RecallAudit::classify(report, &case.pinyin, &case.expected, false)
                        });
                        records.push(record);
                        continue;
                    };
                    // 准入名单只有一份:AR 与双向看同样的候选,只是能力声明不同。
                    let plan = admit_candidates(&frame.pool, &frame.base_scores, &budget);
                    let admitted: Vec<CandidateId> = plan.ids().collect();
                    record.pool_size = frame.pool.len();
                    record.admitted_count = admitted.len();
                    record.gold_in_pool = frame
                        .pool
                        .iter()
                        .any(|candidate| candidate.text == case.expected);
                    record.gold_admitted = admitted.iter().any(|id| {
                        frame
                            .pool
                            .get(*id)
                            .is_some_and(|candidate| candidate.text == case.expected)
                    });
                    if publish_audit || cases_jsonl_needed {
                        record.baseline_audit = Some(audit_baseline(&frame, &case.expected));
                    }

                    // Arm 2: rank_fast (GBDT without neural)
                    if let Some(fusion) = arms.fast.as_ref() {
                        let t = Instant::now();
                        let report =
                            engine.apply_score_batch_with_report(frame.clone(), None, fusion);
                        let fuse_us = t.elapsed().as_micros() as u64;
                        let cands = engine.candidates();
                        record.arms[ARM_FAST] = ArmCase::from_rank(
                            rank_of(&cands, &case.expected),
                            0,
                            fuse_us,
                            Some(&report),
                        );
                    }

                    let candidates: Vec<ScoreCandidate> = admitted
                        .iter()
                        .filter_map(|id| {
                            let candidate = frame.pool.get(*id)?;
                            Some(ScoreCandidate {
                                id: *id,
                                text: candidate.text.clone(),
                                is_trusted: candidate.dictionary.trusted_reading,
                                is_locked: candidate.personal.pinned,
                            })
                        })
                        .collect();

                    // Arm 3 & 4: AR neural scoring -> ar_only & fusion_ar
                    let mut ar_scored: Option<(ScoreBatch, u64)> = None;
                    if let Some(scorer) = ar_scorer.as_mut() {
                        let request = score_request(
                            &frame,
                            &candidates,
                            &budget,
                            ModelCapabilities {
                                supports_right_context: true,
                                supports_bidirectional: false,
                                supports_intent: false,
                            },
                        );
                        let t = Instant::now();
                        let batch = scorer.score_request(&request);
                        let score_us = t.elapsed().as_micros() as u64;

                        // ar_only (no GBDT)
                        let t = Instant::now();
                        let report = engine.apply_score_batch_with_report(
                            frame.clone(),
                            Some(&batch),
                            &arms.plain,
                        );
                        let fuse_us = t.elapsed().as_micros() as u64;
                        let cands = engine.candidates();
                        record.arms[ARM_AR] = ArmCase::from_rank(
                            rank_of(&cands, &case.expected),
                            score_us,
                            fuse_us,
                            Some(&report),
                        );

                        // fusion_ar (AR 专树 + AR 校准器)
                        if let Some(fusion) = arms.fusion_ar.as_ref() {
                            if publish_audit {
                                record.fusion_ar_audit =
                                    Some(audit_fusion(&frame, &batch, fusion, &case.expected));
                            }
                            let t = Instant::now();
                            let report = engine.apply_score_batch_with_report(
                                frame.clone(),
                                Some(&batch),
                                fusion,
                            );
                            let fuse_us = t.elapsed().as_micros() as u64;
                            let cands = engine.candidates();
                            record.arms[ARM_FUSION_AR] = ArmCase::from_rank(
                                rank_of(&cands, &case.expected),
                                score_us,
                                fuse_us,
                                Some(&report),
                            );
                        }
                        ar_scored = Some((batch, score_us));
                    }

                    // Arm 5 & 6: Bidirectional Transformer -> bidir_only & fusion_bidir
                    let mut bi_scored: Option<(ScoreBatch, u64)> = None;
                    if let Some(scorer) = bi_scorer.as_mut() {
                        let request = score_request(
                            &frame,
                            &candidates,
                            &budget,
                            BidirectionalTransformerScorer::capabilities(),
                        );
                        let t = Instant::now();
                        let batch = scorer.score_request(&request);
                        let score_us = t.elapsed().as_micros() as u64;

                        let t = Instant::now();
                        let report = engine.apply_score_batch_with_report(
                            frame.clone(),
                            Some(&batch),
                            &arms.bidir_only,
                        );
                        let fuse_us = t.elapsed().as_micros() as u64;
                        let cands = engine.candidates();
                        record.arms[ARM_BIDIR] = ArmCase::from_rank(
                            rank_of(&cands, &case.expected),
                            score_us,
                            fuse_us,
                            Some(&report),
                        );

                        if let Some(fusion) = arms.fusion_bidir.as_ref() {
                            if publish_audit {
                                record.fusion_bidir_audit =
                                    Some(audit_fusion(&frame, &batch, fusion, &case.expected));
                            }
                            let t = Instant::now();
                            let report = engine.apply_score_batch_with_report(
                                frame.clone(),
                                Some(&batch),
                                fusion,
                            );
                            let fuse_us = t.elapsed().as_micros() as u64;
                            let cands = engine.candidates();
                            record.arms[ARM_FUSION_BIDIR] = ArmCase::from_rank(
                                rank_of(&cands, &case.expected),
                                score_us,
                                fuse_us,
                                Some(&report),
                            );
                        }
                        bi_scored = Some((batch, score_us));
                    }

                    // Arm 7: Combined AR + Bidir fusion
                    if let (Some((ar_batch, ar_us)), Some((bi_batch, bi_us)), Some(fusion)) =
                        (ar_scored, bi_scored, arms.fusion_both.as_ref())
                    {
                        let merged = merge_score_batches(frame.identity, ar_batch, bi_batch);
                        let t = Instant::now();
                        let report =
                            engine.apply_score_batch_with_report(frame, Some(&merged), fusion);
                        let fuse_us = t.elapsed().as_micros() as u64;
                        let cands = engine.candidates();
                        record.arms[ARM_FUSION_BOTH] = ArmCase::from_rank(
                            rank_of(&cands, &case.expected),
                            ar_us + bi_us,
                            fuse_us,
                            Some(&report),
                        );
                    }
                    record.recall_audit = recall_trace.as_ref().map(|report| {
                        RecallAudit::classify(
                            report,
                            &case.pinyin,
                            &case.expected,
                            record.gold_in_pool,
                        )
                    });
                    records.push(record);
                }
                records
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("rank-eval worker"))
            .collect::<Vec<_>>()
    });

    // 多线程只收集逐例记录;回到主线程按原始下标排序后再汇总,结果确定。
    let mut records: Vec<CaseRecord> = shards.into_iter().flatten().collect();
    records.sort_by_key(|record| record.idx);
    let totals: [ArmStats; ARM_COUNT] =
        std::array::from_fn(|arm| ArmStats::aggregate(&records, arm));

    print_quality_table(&totals);
    print_diagnostics_table(&totals);
    print_categories(&totals);
    print_precise_categories(&totals);
    let oracle = build_oracle(&records);
    print_oracle(&oracle);
    let publish_report = publish_audit.then(|| build_publish_audit(&records));
    if let Some(report) = publish_report.as_ref() {
        print_publish_audit(report);
    }
    let recall_report = recall_audit.then(|| build_recall_audit(&records));
    if let Some(report) = recall_report.as_ref() {
        print_recall_audit(report);
    }
    if let Some(path) = options.cases_jsonl.as_ref() {
        write_cases_jsonl(path, &records)?;
        println!("\n逐例 JSONL: {}", path.display());
    }

    if let Some(path) = options.json.as_ref() {
        let report = json_report(
            &options,
            &cases,
            &records,
            &manifest,
            &budget,
            &totals,
            &oracle,
            publish_report.as_ref(),
            recall_report.as_ref(),
            threads,
        );
        let text = serde_json::to_string_pretty(&report)
            .map_err(|err| format!("序列化 JSON 报告失败: {err}"))?;
        std::fs::write(path, text).map_err(|err| format!("写 {}: {err}", path.display()))?;
        println!("\nJSON 报告: {}", path.display());
    }
    Ok(())
}

fn print_quality_table(totals: &[ArmStats; ARM_COUNT]) {
    println!(
        "\n{:<26} {:>9} {:>9} {:>8} {:>9} {:>9} {:>9}",
        "arm", "Top1", "Top5", "MRR", "PubRch%", "P50(us)", "P95(us)"
    );
    println!("{}", "-".repeat(86));
    for (name, stat) in ARM_NAMES.iter().zip(totals) {
        if stat.total == 0 {
            continue;
        }
        let combined: Vec<u64> = stat
            .score_latencies_us
            .iter()
            .zip(&stat.fuse_latencies_us)
            .map(|(score, fuse)| score + fuse)
            .collect();
        let (p50, p95) = latency_pair(&combined);
        println!(
            "{:<26} {:>8.2}% {:>8.2}% {:>8.4} {:>8.2}% {:>9} {:>9}",
            name,
            stat.top1_pct(),
            stat.top5_pct(),
            stat.mrr_mean(),
            ArmStats::share(stat.published_reachable, stat.total).unwrap_or(0.0),
            p50,
            p95
        );
    }
}

fn print_diagnostics_table(totals: &[ArmStats; ARM_COUNT]) {
    println!(
        "\n诊断与拆分延迟 (池/准入/发布可达率, A∩V / A\\V / V\\A 精确集合, 批次完整率, 融合树应用率, 回退率):"
    );
    println!(
        "{:<26} {:>7} {:>7} {:>7} {:>13} {:>13} {:>13} {:>7} {:>7} {:>7} {:>10} {:>17} {:>17}",
        "arm",
        "pool%",
        "admit%",
        "pub%",
        "A∩V n/%",
        "A\\V n/%",
        "V\\A n/%",
        "batch%",
        "tree%",
        "fb%",
        "score n",
        "score P50/P95",
        "fuse P50/P95"
    );
    println!("{}", "-".repeat(176));
    for (name, stat) in ARM_NAMES.iter().zip(totals) {
        if stat.total == 0 {
            continue;
        }
        let dash = |value: Option<f64>| match value {
            Some(value) => format!("{value:.2}"),
            None => "-".to_owned(),
        };
        let set_cell = |count: usize, total: usize| match ArmStats::share(count, total) {
            Some(pct) => format!("{count}/{pct:.2}%"),
            None => "-".to_owned(),
        };
        let (score_p50, score_p95) = latency_pair(&stat.score_latencies_us);
        let (fuse_p50, fuse_p95) = latency_pair(&stat.fuse_latencies_us);
        let score_pair = format!("{score_p50}/{score_p95}");
        let fuse_pair = format!("{fuse_p50}/{fuse_p95}");
        println!(
            "{:<26} {:>7} {:>7} {:>7} {:>13} {:>13} {:>13} {:>7} {:>7} {:>7} {:>10} {:>17} {:>17}",
            name,
            dash(ArmStats::share(stat.pool_reachable, stat.total)),
            dash(ArmStats::share(stat.admitted_reachable, stat.total)),
            dash(ArmStats::share(stat.published_reachable, stat.total)),
            set_cell(stat.admitted_and_published, stat.total),
            set_cell(stat.admitted_not_published, stat.total),
            set_cell(stat.published_not_admitted, stat.total),
            if stat.batches == 0 {
                "-".to_owned()
            } else {
                dash(ArmStats::share(stat.complete_batches, stat.batches))
            },
            if stat.batches == 0 {
                "-".to_owned()
            } else {
                dash(ArmStats::share(stat.tree_applied, stat.total))
            },
            if stat.batches == 0 {
                "-".to_owned()
            } else {
                dash(ArmStats::share(stat.fallbacks, stat.total))
            },
            stat.batches,
            score_pair,
            fuse_pair
        );
    }

    let mut any = false;
    for (name, stat) in ARM_NAMES.iter().zip(totals) {
        if stat.fallback_reasons.is_empty() {
            continue;
        }
        if !any {
            println!("\n回退原因 (按臂):");
            any = true;
        }
        let mut reasons: Vec<(&String, &usize)> = stat.fallback_reasons.iter().collect();
        reasons.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
        for (reason, count) in reasons {
            println!("  {name}: {reason} × {count}");
        }
    }
}

fn print_categories(totals: &[ArmStats; ARM_COUNT]) {
    println!("\nPer-category Top1 (%):");
    let cats: Vec<String> = totals[ARM_BASELINE].by_cat.keys().cloned().collect();
    println!(
        "{:<22} {:>7} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
        "category", "base", "fast", "ar_only", "fus_ar", "bidir", "fus_bi", "fus_all"
    );
    for cat in &cats {
        let pct = |arm: &ArmStats| {
            arm.by_cat.get(cat).map_or(0.0, |category| {
                100.0 * category.top1 as f64 / category.total.max(1) as f64
            })
        };
        println!(
            "{:<22} {:>6.2}% {:>7.2}% {:>7.2}% {:>7.2}% {:>7.2}% {:>7.2}% {:>7.2}%",
            cat,
            pct(&totals[ARM_BASELINE]),
            pct(&totals[ARM_FAST]),
            pct(&totals[ARM_AR]),
            pct(&totals[ARM_FUSION_AR]),
            pct(&totals[ARM_BIDIR]),
            pct(&totals[ARM_FUSION_BIDIR]),
            pct(&totals[ARM_FUSION_BOTH]),
        );
    }
}

/// 按分类输出 A∩V / A\V / V\A 的精确计数与百分比。
fn print_precise_categories(totals: &[ArmStats; ARM_COUNT]) {
    println!("\nPer-category A∩V / A\\V / V\\A (n/pct):");
    let cats: Vec<String> = totals[ARM_BASELINE].by_cat.keys().cloned().collect();
    for (name, stat) in ARM_NAMES.iter().zip(totals) {
        if stat.total == 0 {
            continue;
        }
        println!("  {name}");
        println!(
            "    {:<22} {:>15} {:>15} {:>15}",
            "category", "A∩V", "A\\V", "V\\A"
        );
        for cat in &cats {
            let Some(category) = stat.by_cat.get(cat) else {
                continue;
            };
            let cell = |count: usize| match ArmStats::share(count, category.total) {
                Some(pct) => format!("{count}/{pct:.2}%"),
                None => "-".to_owned(),
            };
            println!(
                "    {:<22} {:>15} {:>15} {:>15}",
                cat,
                cell(category.admitted_and_published),
                cell(category.admitted_not_published),
                cell(category.published_not_admitted),
            );
        }
    }
}

/// 一个排序结果的 Top1/Top5/MRR。`rank` 为 `None` 表示 miss。
#[derive(Clone, Copy, Debug, Default)]
struct RankStats {
    total: usize,
    top1: usize,
    top5: usize,
    mrr: f64,
}

impl RankStats {
    fn add(&mut self, rank: Option<usize>) {
        self.total += 1;
        let Some(rank) = rank else {
            return;
        };
        self.mrr += 1.0 / (rank + 1) as f64;
        self.top1 += usize::from(rank == 0);
        self.top5 += usize::from(rank < 5);
    }

    fn top1_pct(&self) -> f64 {
        100.0 * self.top1 as f64 / self.total.max(1) as f64
    }

    fn top5_pct(&self) -> f64 {
        100.0 * self.top5 as f64 / self.total.max(1) as f64
    }

    fn mrr_mean(&self) -> f64 {
        self.mrr / self.total.max(1) as f64
    }
}

fn rank_stats_json(stats: &RankStats) -> Value {
    json!({
        "total": stats.total,
        "top1": stats.top1,
        "top1_pct": stats.top1_pct(),
        "top5": stats.top5,
        "top5_pct": stats.top5_pct(),
        "mrr": stats.mrr_mean(),
    })
}

/// 两臂命中的 2x2 交叉表。
#[derive(Clone, Copy, Debug, Default)]
struct CrossStats {
    both_hit: usize,
    ar_only_hit: usize,
    bi_only_hit: usize,
    both_miss: usize,
}

impl CrossStats {
    fn add(&mut self, ar_hit: bool, bi_hit: bool) {
        match (ar_hit, bi_hit) {
            (true, true) => self.both_hit += 1,
            (true, false) => self.ar_only_hit += 1,
            (false, true) => self.bi_only_hit += 1,
            (false, false) => self.both_miss += 1,
        }
    }

    fn to_json(self) -> Value {
        json!({
            "both_hit": self.both_hit,
            "ar_only_hit": self.ar_only_hit,
            "bi_only_hit": self.bi_only_hit,
            "both_miss": self.both_miss,
        })
    }
}

/// 两臂联合 Oracle:顺序取两臂中更好的名次,并保留交叉表。
#[derive(Clone, Copy, Debug, Default)]
struct PairStats {
    stats: RankStats,
    cross_top1: CrossStats,
    cross_top5: CrossStats,
}

impl PairStats {
    fn add(&mut self, ar_rank: Option<usize>, bi_rank: Option<usize>) {
        let best = match (ar_rank, bi_rank) {
            (Some(ar), Some(bi)) => Some(ar.min(bi)),
            (Some(rank), None) | (None, Some(rank)) => Some(rank),
            (None, None) => None,
        };
        self.stats.add(best);
        self.cross_top1.add(ar_rank == Some(0), bi_rank == Some(0));
        self.cross_top5.add(
            ar_rank.is_some_and(|rank| rank < 5),
            bi_rank.is_some_and(|rank| rank < 5),
        );
    }

    fn to_json(self) -> Value {
        let mut out = rank_stats_json(&self.stats);
        out["cross_top1"] = self.cross_top1.to_json();
        out["cross_top5"] = self.cross_top5.to_json();
        out
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DeadlineStats {
    stats: RankStats,
    timeouts: usize,
}

impl DeadlineStats {
    fn timeout_pct(&self) -> f64 {
        100.0 * self.timeouts as f64 / self.stats.total.max(1) as f64
    }

    fn to_json(self) -> Value {
        let mut out = rank_stats_json(&self.stats);
        out["timeouts"] = json!(self.timeouts);
        out["timeout_pct"] = json!(self.timeout_pct());
        out
    }
}

#[derive(Clone, Debug)]
struct DeadlineReplay {
    cutoff_us: u64,
    fusion_ar: Option<DeadlineStats>,
    fusion_bidir: Option<DeadlineStats>,
}

#[derive(Clone, Debug, Default)]
struct OracleReport {
    ar_bi_only: Option<RankStats>,
    fusion_ar_bi: Option<PairStats>,
    fusion_ar_bi_by_category: BTreeMap<String, PairStats>,
    base_fusion_ar_bi: Option<RankStats>,
    deadline_replay: Vec<DeadlineReplay>,
}

fn best_rank(ranks: &[Option<usize>]) -> Option<usize> {
    ranks.iter().flatten().copied().min()
}

fn build_oracle(records: &[CaseRecord]) -> OracleReport {
    let mut report = OracleReport::default();
    let mut ar_bi = RankStats::default();
    let mut ar_bi_any = false;
    let mut fusion = PairStats::default();
    let mut fusion_any = false;
    let mut base = RankStats::default();
    let mut base_any = false;

    for record in records {
        let ar = &record.arms[ARM_AR];
        let bi = &record.arms[ARM_BIDIR];
        if ar.evaluated && bi.evaluated {
            ar_bi_any = true;
            ar_bi.add(best_rank(&[ar.rank, bi.rank]));
            if let (Some(fusion_ar), Some(fusion_bidir)) = (
                record.arms[ARM_FUSION_AR]
                    .evaluated
                    .then_some(&record.arms[ARM_FUSION_AR]),
                record.arms[ARM_FUSION_BIDIR]
                    .evaluated
                    .then_some(&record.arms[ARM_FUSION_BIDIR]),
            ) {
                fusion_any = true;
                let entry = report
                    .fusion_ar_bi_by_category
                    .entry(record.category.clone())
                    .or_default();
                entry.add(fusion_ar.rank, fusion_bidir.rank);
                fusion.add(fusion_ar.rank, fusion_bidir.rank);
            }
        }
        let baseline = &record.arms[ARM_BASELINE];
        let fusion_ar = &record.arms[ARM_FUSION_AR];
        let fusion_bidir = &record.arms[ARM_FUSION_BIDIR];
        if baseline.evaluated && fusion_ar.evaluated && fusion_bidir.evaluated {
            base_any = true;
            base.add(best_rank(&[
                baseline.rank,
                fusion_ar.rank,
                fusion_bidir.rank,
            ]));
        }
    }
    if ar_bi_any {
        report.ar_bi_only = Some(ar_bi);
    }
    if fusion_any {
        report.fusion_ar_bi = Some(fusion);
    }
    if base_any {
        report.base_fusion_ar_bi = Some(base);
    }

    for cutoff_us in [3_000u64, 6_000, 12_000] {
        let mut replay = DeadlineReplay {
            cutoff_us,
            fusion_ar: None,
            fusion_bidir: None,
        };
        for (slot, arm_index) in [
            (&mut replay.fusion_ar, ARM_FUSION_AR),
            (&mut replay.fusion_bidir, ARM_FUSION_BIDIR),
        ] {
            let mut stats = DeadlineStats::default();
            let mut any = false;
            for record in records {
                let arm = &record.arms[arm_index];
                if !arm.evaluated {
                    continue;
                }
                any = true;
                if arm.score_us.saturating_add(arm.fuse_us) <= cutoff_us {
                    stats.stats.add(arm.rank);
                } else {
                    stats.timeouts += 1;
                    stats.stats.add(record.arms[ARM_BASELINE].rank);
                }
            }
            if any {
                *slot = Some(stats);
            }
        }
        report.deadline_replay.push(replay);
    }
    report
}

fn oracle_json(report: &OracleReport) -> Value {
    let mut fusion = report
        .fusion_ar_bi
        .map(PairStats::to_json)
        .unwrap_or(Value::Null);
    if !report.fusion_ar_bi_by_category.is_empty() {
        let by_cat: serde_json::Map<String, Value> = report
            .fusion_ar_bi_by_category
            .iter()
            .map(|(category, stats)| (category.clone(), stats.to_json()))
            .collect();
        fusion["by_category"] = Value::Object(by_cat);
    }
    let deadline: serde_json::Map<String, Value> = report
        .deadline_replay
        .iter()
        .map(|replay| {
            (
                format!("{}us", replay.cutoff_us),
                json!({
                    "fusion_ar": replay.fusion_ar.map(DeadlineStats::to_json),
                    "fusion_bidir": replay.fusion_bidir.map(DeadlineStats::to_json),
                }),
            )
        })
        .collect();
    json!({
        "ar_bi_only": report.ar_bi_only.map(|stats| rank_stats_json(&stats)),
        "fusion_ar_bi": fusion,
        "base_fusion_ar_bi": report
            .base_fusion_ar_bi
            .map(|stats| rank_stats_json(&stats)),
        "deadline_replay": deadline,
    })
}

fn print_oracle(report: &OracleReport) {
    println!("\n跨臂联合 Oracle:");
    println!("{:<24} {:>9} {:>9} {:>9}", "oracle", "Top1", "Top5", "MRR");
    println!("{}", "-".repeat(54));
    let row = |name: &str, stats: &RankStats| {
        println!(
            "{:<24} {:>8.2}% {:>8.2}% {:>9.4}",
            name,
            stats.top1_pct(),
            stats.top5_pct(),
            stats.mrr_mean()
        );
    };
    if let Some(stats) = report.ar_bi_only.as_ref() {
        row("ar_only ∨ bidir_only", stats);
    }
    if let Some(stats) = report.fusion_ar_bi.as_ref() {
        row("fusion_ar ∨ fusion_bidir", &stats.stats);
        let cross = stats.cross_top1;
        println!(
            "  cross@1: both={} ar_only={} bi_only={} both_miss={}",
            cross.both_hit, cross.ar_only_hit, cross.bi_only_hit, cross.both_miss
        );
        let cross = stats.cross_top5;
        println!(
            "  cross@5: both={} ar_only={} bi_only={} both_miss={}",
            cross.both_hit, cross.ar_only_hit, cross.bi_only_hit, cross.both_miss
        );
    }
    if !report.fusion_ar_bi_by_category.is_empty() {
        println!("  fusion_ar ∨ fusion_bidir cross@1 by category:");
        for (category, stats) in &report.fusion_ar_bi_by_category {
            let cross = stats.cross_top1;
            println!(
                "    {:<22} both={} ar_only={} bi_only={} both_miss={}",
                category, cross.both_hit, cross.ar_only_hit, cross.bi_only_hit, cross.both_miss
            );
        }
    }
    if let Some(stats) = report.base_fusion_ar_bi.as_ref() {
        row("baseline ∨ fusion pairs", stats);
    }
    for replay in &report.deadline_replay {
        for (name, stats) in [
            ("fusion_ar", replay.fusion_ar),
            ("fusion_bidir", replay.fusion_bidir),
        ] {
            let Some(stats) = stats else {
                continue;
            };
            println!(
                "{:<24} {:>8.2}% {:>8.2}% {:>9.4}  timeout={:.2}%",
                format!("deadline {}us {name}", replay.cutoff_us),
                stats.stats.top1_pct(),
                stats.stats.top5_pct(),
                stats.stats.mrr_mean(),
                stats.timeout_pct()
            );
        }
    }
}

/// 一个发布反事实方案在一个汇总范围里的计数。
#[derive(Clone, Copy, Debug, Default)]
struct SchemeStats {
    total: usize,
    published: usize,
    top5: usize,
    top1: usize,
    recovered_top1: usize,
    broken_top1: usize,
}

impl SchemeStats {
    fn add(&mut self, p0_rank: Option<usize>, rank: Option<usize>) {
        self.total += 1;
        self.published += usize::from(rank.is_some());
        self.top5 += usize::from(rank.is_some_and(|rank| rank < 5));
        self.top1 += usize::from(rank == Some(0));
        self.recovered_top1 += usize::from(p0_rank != Some(0) && rank == Some(0));
        self.broken_top1 += usize::from(p0_rank == Some(0) && rank != Some(0));
    }

    fn published_pct(&self) -> f64 {
        100.0 * self.published as f64 / self.total.max(1) as f64
    }

    fn top5_pct(&self) -> f64 {
        100.0 * self.top5 as f64 / self.total.max(1) as f64
    }

    fn top1_pct(&self) -> f64 {
        100.0 * self.top1 as f64 / self.total.max(1) as f64
    }

    fn net_top1_delta(&self) -> i64 {
        self.recovered_top1 as i64 - self.broken_top1 as i64
    }

    fn to_json(self) -> Value {
        json!({
            "total": self.total,
            "published": self.published,
            "published_pct": self.published_pct(),
            "top5": self.top5,
            "top5_pct": self.top5_pct(),
            "top1": self.top1,
            "top1_pct": self.top1_pct(),
            "recovered_top1": self.recovered_top1,
            "broken_top1": self.broken_top1,
            "net_top1_delta": self.net_top1_delta(),
        })
    }
}

#[derive(Clone, Debug, Default)]
struct AuditCategory {
    total: usize,
    buckets: BTreeMap<PublishBucket, usize>,
    schemes: [SchemeStats; 8],
}

impl AuditCategory {
    fn add(&mut self, audit: &GoldPublishAudit) {
        self.total += 1;
        *self.buckets.entry(audit.bucket).or_default() += 1;
        let p0_rank = audit.published_rank;
        for (index, (_, rank)) in audit.counterfactual_ranks.iter().enumerate() {
            self.schemes[index].add(p0_rank, *rank);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AuditSummary {
    total: usize,
    buckets: BTreeMap<PublishBucket, usize>,
    schemes: [SchemeStats; 8],
    by_category: BTreeMap<String, AuditCategory>,
}

impl AuditSummary {
    fn add(&mut self, category: &str, audit: &GoldPublishAudit) {
        self.total += 1;
        *self.buckets.entry(audit.bucket).or_default() += 1;
        let p0_rank = audit.published_rank;
        for (index, (_, rank)) in audit.counterfactual_ranks.iter().enumerate() {
            self.schemes[index].add(p0_rank, *rank);
        }
        self.by_category
            .entry(category.to_owned())
            .or_default()
            .add(audit);
    }
}

#[derive(Clone, Debug, Default)]
struct PublishAuditReport {
    baseline: AuditSummary,
    fusion_ar: Option<AuditSummary>,
    fusion_bidir: Option<AuditSummary>,
}

fn build_audit_summary(
    records: &[CaseRecord],
    pick: impl Fn(&CaseRecord) -> Option<&GoldPublishAudit>,
) -> AuditSummary {
    let mut summary = AuditSummary::default();
    for record in records {
        if let Some(audit) = pick(record) {
            summary.add(&record.category, audit);
        }
    }
    summary
}

fn build_publish_audit(records: &[CaseRecord]) -> PublishAuditReport {
    let baseline = build_audit_summary(records, |record| record.baseline_audit.as_ref());
    let fusion_ar = build_audit_summary(records, |record| record.fusion_ar_audit.as_ref());
    let fusion_bidir = build_audit_summary(records, |record| record.fusion_bidir_audit.as_ref());
    PublishAuditReport {
        baseline,
        fusion_ar: (fusion_ar.total > 0).then_some(fusion_ar),
        fusion_bidir: (fusion_bidir.total > 0).then_some(fusion_bidir),
    }
}

fn audit_category_json(category: &AuditCategory) -> Value {
    let buckets: serde_json::Map<String, Value> = category
        .buckets
        .iter()
        .map(|(bucket, count)| (bucket.as_str().to_owned(), json!(count)))
        .collect();
    let schemes: serde_json::Map<String, Value> = PublishCounterfactual::ALL
        .iter()
        .zip(category.schemes)
        .map(|(scheme, stats)| (scheme.as_str().to_owned(), stats.to_json()))
        .collect();
    json!({
        "total": category.total,
        "buckets": buckets,
        "schemes": schemes,
    })
}

fn audit_summary_json(summary: &AuditSummary) -> Value {
    let buckets: serde_json::Map<String, Value> = summary
        .buckets
        .iter()
        .map(|(bucket, count)| {
            (
                bucket.as_str().to_owned(),
                json!({
                    "count": count,
                    "pct": 100.0 * *count as f64 / summary.total.max(1) as f64,
                }),
            )
        })
        .collect();
    let schemes: serde_json::Map<String, Value> = PublishCounterfactual::ALL
        .iter()
        .zip(summary.schemes)
        .map(|(scheme, stats)| (scheme.as_str().to_owned(), stats.to_json()))
        .collect();
    let by_category: serde_json::Map<String, Value> = summary
        .by_category
        .iter()
        .map(|(category, stats)| (category.clone(), audit_category_json(stats)))
        .collect();
    json!({
        "total": summary.total,
        "buckets": buckets,
        "schemes": schemes,
        "by_category": by_category,
    })
}

fn publish_audit_json(report: &PublishAuditReport) -> Value {
    json!({
        "baseline": audit_summary_json(&report.baseline),
        "fusion_ar": report.fusion_ar.as_ref().map(audit_summary_json),
        "fusion_bidir": report.fusion_bidir.as_ref().map(audit_summary_json),
    })
}

fn print_publish_audit(report: &PublishAuditReport) {
    for (name, summary) in [
        ("baseline", Some(&report.baseline)),
        ("fusion_ar", report.fusion_ar.as_ref()),
        ("fusion_bidir", report.fusion_bidir.as_ref()),
    ] {
        let Some(summary) = summary else {
            continue;
        };
        println!(
            "\n发布反事实审计 [{name}] N={} (P0Baseline 桶):",
            summary.total
        );
        let mut buckets: Vec<(&PublishBucket, &usize)> = summary.buckets.iter().collect();
        buckets.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
        for (bucket, count) in buckets {
            println!(
                "  {:<32} {:>6} ({:.2}%)",
                bucket.as_str(),
                count,
                100.0 * *count as f64 / summary.total.max(1) as f64
            );
        }
        println!(
            "\n  {:<34} {:>9} {:>9} {:>9} {:>10} {:>10} {:>12}",
            "scheme", "pub%", "top5%", "top1%", "recovered", "broken", "net_top1"
        );
        for (scheme, stats) in PublishCounterfactual::ALL.iter().zip(summary.schemes) {
            println!(
                "  {:<34} {:>8.2}% {:>8.2}% {:>8.2}% {:>10} {:>10} {:>+12}",
                scheme.as_str(),
                stats.published_pct(),
                stats.top5_pct(),
                stats.top1_pct(),
                stats.recovered_top1,
                stats.broken_top1,
                stats.net_top1_delta()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 诊断消融 (`--ablate`)
//
// 目的:把「某个特征列到底贡献多少」从整组证据里拆出来。三条固定不变量:
// 同一解码帧、同一准入名单、同一份完整神经评分批次;只在
// [`lueying_ranking::features::extract_fusion_features`] 完成之后、树评分之前
// 改写被点名的列(`NaN` 真缺失 / 有效 0 / 有效 1)。没有 `--ablate` 时这条
// 路径根本不执行,生产评分与发布逐位不变。
// ---------------------------------------------------------------------------

const AB_MISSING: AblationWrite = AblationWrite::Missing;
const AB_ZERO: AblationWrite = AblationWrite::Zero;
const AB_ONE: AblationWrite = AblationWrite::One;

/// A1:AR 主体证据整组置缺失,并同步「已评分/校准已应用」布尔位与显式缺失标记。
const MASK_A1: [(usize, AblationWrite); 9] = [
    (100, AB_MISSING), // fusion_neural_probability
    (101, AB_MISSING), // fusion_neural_logit
    (104, AB_MISSING), // fusion_neural_margin_to_leader
    (111, AB_MISSING), // fusion_competition_share
    (112, AB_MISSING), // fusion_calibrated_confidence
    (102, AB_ZERO),    // fusion_neural_scored → 0(未评分)
    (113, AB_ZERO),    // fusion_calibration_applied → 0(未校准)
    (122, AB_ONE),     // fusion_neural_evidence_missing → 1
    (123, AB_ONE),     // fusion_calibrated_confidence_missing → 1
];

/// A2:只屏蔽 AR 相对概率(竞争份额)。
const MASK_A2: [(usize, AblationWrite); 1] = [(111, AB_MISSING)];

/// A3:只屏蔽候选主体概率、logit 与校准置信度。
const MASK_A3: [(usize, AblationWrite); 3] =
    [(100, AB_MISSING), (101, AB_MISSING), (112, AB_MISSING)];

/// B1:屏蔽双向绝对证据 128..132,并同步双向已评分布尔位。
const MASK_B1: [(usize, AblationWrite); 6] = [
    (128, AB_MISSING), // fusion_bidirectional_logit
    (129, AB_MISSING), // fusion_bidirectional_probability
    (130, AB_MISSING), // fusion_bidirectional_margin_to_leader
    (131, AB_MISSING), // fusion_bidirectional_gain
    (132, AB_ZERO),    // fusion_bidirectional_scored → 0
    (133, AB_ZERO),    // fusion_any_neural_scored → 0
];

/// B2:只保留组内相对双向特征 135..143;绝对双向列与覆盖率同样脱离。
const MASK_B2: [(usize, AblationWrite); 7] = [
    (128, AB_MISSING),
    (129, AB_MISSING),
    (130, AB_MISSING),
    (131, AB_MISSING),
    (134, AB_MISSING), // fusion_bidirectional_known_ratio
    (132, AB_ZERO),
    (133, AB_ZERO),
];

const MASK_NONE: [(usize, AblationWrite); 0] = [];

/// 消融臂使用的神经批次。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AblationNeural {
    Ar,
    Bidir,
}

impl AblationNeural {
    const fn label(self) -> &'static str {
        match self {
            Self::Ar => "ar",
            Self::Bidir => "bidir",
        }
    }
}

/// 消融臂使用的融合树资产角色。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AblationTree {
    Ar,
    Bidir,
    W1,
}

impl AblationTree {
    const fn role(self) -> &'static str {
        match self {
            Self::Ar => "fusion-ar",
            Self::Bidir => "fusion-bidir",
            Self::W1 => "w1-tree",
        }
    }
}

/// 一条消融臂的完整声明。
#[derive(Clone)]
struct AblationArmSpec {
    key: &'static str,
    label: &'static str,
    neural: AblationNeural,
    tree: AblationTree,
    ablation: FeatureAblation,
    neural_residual_gain_disabled: bool,
}

fn feature_mask(entries: &[(usize, AblationWrite)]) -> FeatureAblation {
    let mut mask = FeatureAblation::new();
    for (index, write) in entries {
        mask.set(*index, *write);
    }
    mask
}

/// 预设 → 臂清单。`all` 是本次诊断使用的全集(9 条)。
fn ablation_arm_specs(preset: &str) -> Result<Vec<AblationArmSpec>, String> {
    let ar = |key: &'static str,
              label: &'static str,
              mask: &[(usize, AblationWrite)]|
     -> AblationArmSpec {
        AblationArmSpec {
            key,
            label,
            neural: AblationNeural::Ar,
            tree: AblationTree::Ar,
            ablation: feature_mask(mask),
            neural_residual_gain_disabled: false,
        }
    };
    let bidir = |key: &'static str,
                 label: &'static str,
                 tree: AblationTree,
                 mask: &[(usize, AblationWrite)],
                 gain_off: bool|
     -> AblationArmSpec {
        AblationArmSpec {
            key,
            label,
            neural: AblationNeural::Bidir,
            tree,
            ablation: feature_mask(mask),
            neural_residual_gain_disabled: gain_off,
        }
    };
    let ar_arms = || {
        vec![
            ar("A0", "fusion_ar 完整(Phase 6 v3 AR 专树)", &MASK_NONE),
            ar(
                "A1",
                "fusion_ar 屏蔽 AR 主体证据 100/101/104/111/112",
                &MASK_A1,
            ),
            ar("A2", "fusion_ar 仅屏蔽 111(AR 相对概率)", &MASK_A2),
            ar("A3", "fusion_ar 仅屏蔽 100/101/112", &MASK_A3),
        ]
    };
    let bidir_arms = || {
        vec![
            bidir(
                "B0",
                "fusion_bidir 完整(Phase 6 v3 双向专树)",
                AblationTree::Bidir,
                &MASK_NONE,
                false,
            ),
            bidir(
                "B1",
                "fusion_bidir 屏蔽 128-131(Phase 6 v3 双向专树)",
                AblationTree::Bidir,
                &MASK_B1,
                false,
            ),
        ]
    };
    let w1_arms = || {
        vec![
            bidir(
                "B0_w1",
                "fusion_bidir 完整(W1 148 维 NeuralResidual 树)",
                AblationTree::W1,
                &MASK_NONE,
                false,
            ),
            bidir(
                "B2",
                "W1 树屏蔽 128-134(只保留 135-143 相对项,G_B 仍叠加)",
                AblationTree::W1,
                &MASK_B2,
                false,
            ),
            bidir(
                "B2G",
                "W1 树屏蔽 128-134 且关闭 alpha*G_B 直接项",
                AblationTree::W1,
                &MASK_B2,
                true,
            ),
        ]
    };
    match preset {
        "ar" => Ok(ar_arms()),
        "bidir" => Ok(bidir_arms()),
        "w1" => Ok(w1_arms()),
        "all" => {
            let mut all = ar_arms();
            all.extend(bidir_arms());
            all.extend(w1_arms());
            Ok(all)
        }
        other => Err(format!(
            "--ablate 预设无效: {other}(可选 ar / bidir / w1 / all)"
        )),
    }
}

/// 一条消融臂在单例上的结果。只存候选下标与数值,不存候选文本。
#[derive(Clone, Debug)]
struct AblationOutcome {
    /// gold 在发布后的位置(与基线门禁同一口径)。
    rank: Option<usize>,
    /// 神经第一名(融合全序首位,发布前)的规范候选下标。
    head: Option<u32>,
    /// 发布之后的第一名规范候选下标。
    published_head: Option<u32>,
    tree_applied: bool,
    fallback: Option<String>,
    /// 诊断全序是否与引擎自己的发布前顺序一致(按第一名文本比较)。
    diag_order_matches_engine: bool,
    scanned: u32,
    unscored: u32,
    scored_overtakes_unscored: u64,
    unscored_overtakes_scored: u64,
}

/// 单例记录。
#[derive(Clone, Debug)]
struct AblationCase {
    idx: usize,
    category: String,
    bucket: String,
    register: String,
    pinyin_len: usize,
    context_len: usize,
    pool_size: usize,
    admitted_count: usize,
    gold_in_pool: bool,
    gold_admitted: bool,
    frame_hash: u64,
    admit_hash: u64,
    ar_batch_hash: Option<u64>,
    bidir_batch_hash: Option<u64>,
    base_head: Option<u32>,
    base_rank: Option<usize>,
    arms: Vec<Option<AblationOutcome>>,
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv_mix(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv_u32(hash: u64, value: u32) -> u64 {
    fnv_mix(hash, &value.to_le_bytes())
}

fn fnv_f64(hash: u64, value: f64) -> u64 {
    fnv_mix(hash, &value.to_bits().to_le_bytes())
}

fn fnv_opt_f64(hash: u64, value: Option<f64>) -> u64 {
    match value {
        Some(value) => fnv_f64(fnv_mix(hash, &[1]), value),
        None => fnv_mix(hash, &[0]),
    }
}

fn fnv_opt_f32(hash: u64, value: Option<f32>) -> u64 {
    match value {
        Some(value) => fnv_f64(fnv_mix(hash, &[1]), f64::from(value)),
        None => fnv_mix(hash, &[0]),
    }
}

/// 评分批次的稳定指纹:只用于证明各臂看到的是同一份证据。
fn batch_hash(batch: &ScoreBatch) -> u64 {
    let mut hash = fnv_mix(
        fnv_mix(FNV_OFFSET, b"batch"),
        &batch.model_revision.to_le_bytes(),
    );
    hash = fnv_mix(hash, &[batch.completion_status as u8]);
    for (id, evidence) in &batch.scores {
        hash = fnv_u32(hash, id.0);
        hash = fnv_opt_f64(hash, evidence.candidate_logp_sum);
        hash = fnv_u32(hash, evidence.candidate_tokens);
        hash = fnv_opt_f64(hash, evidence.right_logp_sum);
        hash = fnv_opt_f64(hash, evidence.right_baseline_logp_sum);
        hash = fnv_u32(hash, evidence.right_tokens);
        hash = fnv_opt_f32(hash, Some(evidence.known_ratio));
        hash = fnv_opt_f32(hash, evidence.bidirectional_known_ratio);
        hash = fnv_opt_f64(hash, evidence.bidirectional_logit);
        hash = fnv_opt_f32(hash, evidence.confidence);
    }
    hash
}

/// 某一臂的全序里,已评分/未评分候选相对基础分顺序的相互超越次数。
///
/// 逐对定义:只看角色不同的一对候选,若它们的相对次序相对基础分顺序翻转,
/// 记一次「谁越过了谁」。已评分候选越过基础分更高的未评分候选记
/// `scored_over`,反方向记 `unscored_over`。
///
/// 实现按「扫描最终顺序 + 树状数组」算:候选池可达数百条,逐对双重循环会
/// 变成 O(n^2);这里每个已评分候选只查一次前缀计数,整体 O(n log n),
/// 与逐对定义完全等价(同一帧内 `base_position` 是严格全序)。
fn overtakes(base_position: &[usize], scored: &[bool], order: &[RankedCandidate]) -> (u64, u64) {
    let slots = base_position.len();
    if slots == 0 {
        return (0, 0);
    }
    // `unscored_at[position]` 按基础分顺序标记未评分候选,并做前缀和。
    let mut unscored_at = vec![false; slots];
    for (index, position) in base_position.iter().enumerate() {
        if let Some(slot) = unscored_at.get_mut(*position) {
            *slot = !scored.get(index).copied().unwrap_or(false);
        }
    }
    let mut prefix = vec![0u64; slots + 1];
    for position in 0..slots {
        prefix[position + 1] = prefix[position] + u64::from(unscored_at[position]);
    }
    // 树状数组:已扫描到的未评分候选中,基础分位置 < p 的个数。
    let mut tree = vec![0u64; slots + 1];
    let update = |tree: &mut Vec<u64>, position: usize| {
        let mut index = position + 1;
        while index <= slots {
            tree[index] += 1;
            index += index.isolate_lowest_one();
        }
    };
    let query = |tree: &Vec<u64>, position: usize| {
        let mut index = position;
        let mut total = 0u64;
        while index > 0 {
            total += tree[index];
            index -= index.isolate_lowest_one();
        }
        total
    };
    let mut scored_over = 0u64;
    let mut unscored_over = 0u64;
    for ranked in order {
        let Some(position) = base_position.get(ranked.id.index()).copied() else {
            continue;
        };
        if scored.get(ranked.id.index()).copied().unwrap_or(false) {
            // 基础分更高的未评分候选里,有多少已经被这一对翻到后面。
            let above = query(&tree, position);
            unscored_over += above;
            scored_over += prefix[position] - above;
        } else {
            update(&mut tree, position);
        }
    }
    (scored_over, unscored_over)
}

fn hex_u64(value: u64) -> String {
    format!("{value:016x}")
}

fn split_bucket(category: &str) -> (String, String) {
    match category.rsplit_once('-') {
        Some((bucket, register)) if !bucket.is_empty() => (bucket.to_owned(), register.to_owned()),
        _ => (category.to_owned(), String::new()),
    }
}

/// 消融臂的聚合计数;只用于跑完后的表格与交叉校验,统计口径与 Python 报告一致。
#[derive(Clone, Debug, Default)]
struct AblationTotals {
    total: usize,
    top1: usize,
    top5: usize,
    mrr: f64,
    rescue: usize,
    damage: usize,
    published: usize,
    tree_applied: usize,
    fallbacks: usize,
    scored_overtakes_unscored: u64,
    unscored_overtakes_scored: u64,
    head_mismatch: usize,
}

/// 诊断消融主入口。
fn execute_ablation(options: &Options) -> Result<(), String> {
    let preset = options
        .ablate
        .as_deref()
        .ok_or_else(|| "--ablate 缺少预设".to_owned())?
        .to_owned();
    let json_path = options
        .json
        .clone()
        .ok_or_else(|| "消融模式必须用 --json <path> 写出结构化汇总".to_owned())?;
    let cases_path = options.cases_jsonl.clone().unwrap_or_else(|| {
        let mut path = json_path.clone();
        path.set_extension("cases.jsonl");
        path
    });
    let specs = ablation_arm_specs(&preset)?;
    let cases = load_cases(&options.cases, options.limit)?;
    let mut manifest = Manifest::default();

    let (dict, bad) =
        Dictionary::from_path(&options.dict).map_err(|e| format!("读词典失败: {e}"))?;
    if bad != 0 {
        return Err(format!("词典有 {bad} 坏行"));
    }
    let dict = Arc::new(dict);
    let gram = Arc::new(Gram::open(&options.gram).map_err(|e| format!("读搭配表失败: {e}"))?);
    let mut hashes: BTreeMap<&'static str, String> = BTreeMap::new();
    for (role, path) in [
        ("dict", &options.dict),
        ("gram", &options.gram),
        ("eval-cases", &options.cases),
    ] {
        let spec = AssetSpec::Explicit(path.clone());
        let (sha256, bytes) = digest_file(path)?;
        manifest.record_loaded(role, &spec, sha256.clone(), bytes);
        hashes.insert(role, sha256);
    }
    let conditional_path = options.gram.with_file_name("conditional.bin");
    record_optional_asset(
        &mut manifest,
        "conditional",
        &conditional_path,
        gram.conditional_status().as_str(),
        gram.conditional_revision(),
    )?;
    let conditional_index_path = options.gram.with_file_name("conditional.lyci");
    record_optional_asset(
        &mut manifest,
        "conditional-index",
        &conditional_index_path,
        gram.conditional_index_status().as_str(),
        gram.conditional_revision(),
    )?;

    let fast_tree = load_tree(&mut manifest, "fast-gbdt", &options.fast)?;
    let fast_ranker = match fast_tree {
        Some(ensemble) => {
            FastRanker::with_model(ensemble).map_err(|e| format!("构造 FastRanker 失败: {e}"))?
        }
        None => FastRanker::baseline(),
    };
    let ar_tree = load_tree(&mut manifest, "fusion-ar", &options.fusion_ar)?;
    let bidir_tree = load_tree(&mut manifest, "fusion-bidir", &options.fusion_bidir)?;
    let w1_tree = load_tree(&mut manifest, "w1-tree", &options.w1_tree)?;
    let calibrator = load_calibrator(&mut manifest, "calibrator", &options.calibrator)?;
    let bidir_calibrator =
        load_calibrator(&mut manifest, "bidir-calibrator", &options.bidir_calibrator)?;
    let ar_model = load_ar_model(&mut manifest, &options.ar_model)?;
    let bidir_model = load_bidir_model(&mut manifest, &options.bidir_model)?;

    // 消融臂需要的资产缺失是硬错误:绝不静默跳过一条臂。
    for spec in &specs {
        let (role, present) = match spec.tree {
            AblationTree::Ar => ("--fusion-ar", ar_tree.is_some()),
            AblationTree::Bidir => ("--fusion-bidir", bidir_tree.is_some()),
            AblationTree::W1 => ("--w1-tree", w1_tree.is_some()),
        };
        if !present {
            return Err(format!(
                "臂 {} 需要 {} 指定的融合树,但该资产没有加载",
                spec.key, role
            ));
        }
        match spec.neural {
            AblationNeural::Ar if ar_model.is_none() => {
                return Err(format!("臂 {} 需要 `--ar-model`", spec.key));
            }
            AblationNeural::Bidir if bidir_model.is_none() => {
                return Err(format!("臂 {} 需要 `--bidir-model`", spec.key));
            }
            _ => {}
        }
    }
    if ar_model.is_some() && calibrator.is_none() {
        warn_default_calibrator("--calibrator", "AR");
    }
    if bidir_model.is_some() && bidir_calibrator.is_none() {
        warn_default_calibrator("--bidir-calibrator", "双向");
    }
    let calibrator = calibrator.unwrap_or_else(Calibrator::identity);
    let bidir_calibrator = bidir_calibrator.unwrap_or_else(Calibrator::identity);

    let mut arms: Vec<(AblationArmSpec, RankFusion)> = Vec::with_capacity(specs.len());
    for spec in specs {
        let tree = match spec.tree {
            AblationTree::Ar => ar_tree.as_ref(),
            AblationTree::Bidir => bidir_tree.as_ref(),
            AblationTree::W1 => w1_tree.as_ref(),
        }
        .ok_or_else(|| format!("臂 {} 的融合树缺失", spec.key))?;
        let fusion = RankFusion::new(fast_ranker.clone(), Some(tree.clone()), calibrator.clone())
            .map_err(|e| format!("构造臂 {} 失败: {e}", spec.key))?
            .with_bidirectional_calibrator(bidir_calibrator.clone())
            .with_ablation(spec.ablation.clone())
            .with_neural_residual_gain_disabled(spec.neural_residual_gain_disabled);
        arms.push((spec, fusion));
    }

    let budget = ScoreBudget {
        max_candidates: ADMISSION_CANDIDATES,
        max_trie_nodes: MAX_TRIE_NODES,
        remaining_us: SCORE_DEADLINE_US,
        allow_right_context: false,
        max_right_candidates: None,
        max_right_tokens: None,
    };
    println!(
        "rank-eval --ablate: preset={preset} {} ({} cases, {} threads)",
        options.cases.display(),
        cases.len(),
        options.threads
    );
    manifest.print();
    println!(
        "budget: max_candidates={}, max_trie_nodes={}, remaining_us={}",
        budget.max_candidates, budget.max_trie_nodes, budget.remaining_us
    );
    println!("消融臂 (神经批次 / 树 / 列改写 missing=NaN+未置位, zero=0.0, one=1.0):");
    for (spec, _) in &arms {
        let entries = spec.ablation.entries();
        let detail = if entries.is_empty() {
            "(无)".to_owned()
        } else {
            entries
                .iter()
                .map(|(index, write)| {
                    format!(
                        "{index}:{}({})",
                        Feature::from_index(*index).map_or("?", |feature| feature.name()),
                        write.label()
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!(
            "  [{key}] {label} | neural={neural} tree={tree} gain_off={off} | {detail}",
            key = spec.key,
            label = spec.label,
            neural = spec.neural.label(),
            tree = spec.tree.role(),
            off = spec.neural_residual_gain_disabled,
        );
    }

    let threads = options.threads.min(cases.len()).max(1);
    let arms = &arms;
    let arms_len = arms.len();
    let shards = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for shard in 0..threads {
            let cases = &cases;
            let dict = &dict;
            let gram = &gram;
            let ar_model = ar_model.clone();
            let bidir_model = bidir_model.clone();
            handles.push(scope.spawn(move || {
                let mut engine =
                    Engine::new(Arc::clone(dict), Config::default()).with_gram(Arc::clone(gram));
                let mut ar_scorer = arms
                    .iter()
                    .any(|(spec, _)| spec.neural == AblationNeural::Ar)
                    .then(|| {
                        ar_model
                            .as_ref()
                            .map(|model| NeuralScorer::new(Arc::clone(model), MODEL_REVISION))
                    })
                    .flatten();
                let mut bi_scorer = arms
                    .iter()
                    .any(|(spec, _)| spec.neural == AblationNeural::Bidir)
                    .then(|| {
                        bidir_model.as_ref().map(|model| {
                            BidirectionalTransformerScorer::new(Arc::clone(model), MODEL_REVISION)
                        })
                    })
                    .flatten();
                let mut records: Vec<AblationCase> = Vec::new();

                for (idx, case) in cases.iter().enumerate() {
                    if idx % threads != shard {
                        continue;
                    }
                    let (bucket, register) = split_bucket(&case.category);
                    let mut record = AblationCase {
                        idx,
                        category: case.category.clone(),
                        bucket,
                        register,
                        pinyin_len: case.pinyin.chars().count(),
                        context_len: case.context.chars().count(),
                        pool_size: 0,
                        admitted_count: 0,
                        gold_in_pool: false,
                        gold_admitted: false,
                        frame_hash: FNV_OFFSET,
                        admit_hash: FNV_OFFSET,
                        ar_batch_hash: None,
                        bidir_batch_hash: None,
                        base_head: None,
                        base_rank: None,
                        arms: vec![None; arms_len],
                    };
                    engine.process(Key::Esc);
                    engine.clear_context();
                    engine.set_surrounding_context(SurroundingContext::left_only(&case.context));
                    engine.bench_cold_recompute(&case.pinyin);
                    let base_cands = engine.candidates();
                    record.base_rank = rank_of(&base_cands, &case.expected);

                    let Some(frame) = engine.prepare_ranking_frame() else {
                        records.push(record);
                        continue;
                    };
                    let plan = admit_candidates(&frame.pool, &frame.base_scores, &budget);
                    let admitted: Vec<CandidateId> = plan.ids().collect();
                    record.pool_size = frame.pool.len();
                    record.admitted_count = admitted.len();
                    record.gold_in_pool = frame
                        .pool
                        .iter()
                        .any(|candidate| candidate.text == case.expected);
                    record.gold_admitted = admitted.iter().any(|id| {
                        frame
                            .pool
                            .get(*id)
                            .is_some_and(|candidate| candidate.text == case.expected)
                    });

                    // 帧指纹:候选身份 + 基础分,证明各臂看到同一帧。
                    let mut frame_hash = FNV_OFFSET;
                    for candidate in frame.pool.iter() {
                        frame_hash = fnv_u32(frame_hash, candidate.id.0);
                        frame_hash = fnv_f64(frame_hash, candidate.legacy_score);
                    }
                    record.frame_hash = frame_hash;
                    let mut admit_hash = FNV_OFFSET;
                    for id in &admitted {
                        admit_hash = fnv_u32(admit_hash, id.0);
                    }
                    record.admit_hash = admit_hash;

                    // 基础分顺序(唯一的确定性排序)用于相互超越统计。
                    let base_order =
                        rank_by_placement(&frame.pool, frame.base_scores.iter().copied());
                    let mut base_position = vec![0usize; frame.pool.len()];
                    for (position, ranked) in base_order.iter().enumerate() {
                        if let Some(slot) = base_position.get_mut(ranked.id.index()) {
                            *slot = position;
                        }
                    }

                    let candidates: Vec<ScoreCandidate> = admitted
                        .iter()
                        .filter_map(|id| {
                            let candidate = frame.pool.get(*id)?;
                            Some(ScoreCandidate {
                                id: *id,
                                text: candidate.text.clone(),
                                is_trusted: candidate.dictionary.trusted_reading,
                                is_locked: candidate.personal.pinned,
                            })
                        })
                        .collect();

                    let ar_batch = ar_scorer.as_mut().map(|scorer| {
                        let request = score_request(
                            &frame,
                            &candidates,
                            &budget,
                            ModelCapabilities {
                                supports_right_context: true,
                                supports_bidirectional: false,
                                supports_intent: false,
                            },
                        );
                        scorer.score_request(&request)
                    });
                    let bidir_batch = bi_scorer.as_mut().map(|scorer| {
                        let request = score_request(
                            &frame,
                            &candidates,
                            &budget,
                            BidirectionalTransformerScorer::capabilities(),
                        );
                        scorer.score_request(&request)
                    });
                    record.ar_batch_hash = ar_batch.as_ref().map(batch_hash);
                    record.bidir_batch_hash = bidir_batch.as_ref().map(batch_hash);
                    let ar_scored: Vec<bool> = ar_batch
                        .as_ref()
                        .map(|batch| {
                            let mut flags = vec![false; frame.pool.len()];
                            for (id, _) in &batch.scores {
                                if let Some(slot) = flags.get_mut(id.index()) {
                                    *slot = true;
                                }
                            }
                            flags
                        })
                        .unwrap_or_default();
                    let bidir_scored: Vec<bool> = bidir_batch
                        .as_ref()
                        .map(|batch| {
                            let mut flags = vec![false; frame.pool.len()];
                            for (id, _) in &batch.scores {
                                if let Some(slot) = flags.get_mut(id.index()) {
                                    *slot = true;
                                }
                            }
                            flags
                        })
                        .unwrap_or_default();
                    // 同一帧里同文候选可能来自不同来源:第一名按「文本」比较,
                    // 所以用同文的最小候选下标作为该文本的规范 ID,两侧同一口径。
                    let mut id_of_text: HashMap<&str, u32> =
                        HashMap::with_capacity(frame.pool.len());
                    for candidate in frame.pool.iter() {
                        let slot = id_of_text
                            .entry(candidate.text.as_str())
                            .or_insert(candidate.id.0);
                        *slot = (*slot).min(candidate.id.0);
                    }
                    // 基础第一名:与核心 `base_top1` 同一规则(分高者优先,同分取小 ID)。
                    record.base_head = frame
                        .pool
                        .iter()
                        .max_by(|left, right| {
                            left.legacy_score
                                .total_cmp(&right.legacy_score)
                                .then_with(|| right.id.cmp(&left.id))
                        })
                        .and_then(|candidate| id_of_text.get(candidate.text.as_str()).copied());

                    for (slot, (spec, fusion)) in arms.iter().enumerate() {
                        let (batch, scored) = match spec.neural {
                            AblationNeural::Ar => (ar_batch.as_ref(), &ar_scored),
                            AblationNeural::Bidir => (bidir_batch.as_ref(), &bidir_scored),
                        };
                        let Some(batch) = batch else {
                            continue;
                        };
                        let report = engine.apply_score_batch_with_report(
                            frame.clone(),
                            Some(batch),
                            fusion,
                        );
                        let cands = engine.candidates();
                        let rank = rank_of(&cands, &case.expected);
                        // 神经第一名 = 融合器自己的全序首位(发布前),与基础第一名同口径。
                        let head = report
                            .pre_publish_top1
                            .as_deref()
                            .and_then(|text| id_of_text.get(text).copied());
                        let published_head = report
                            .published_top1
                            .as_deref()
                            .and_then(|text| id_of_text.get(text).copied());
                        // 诊断全序:所有池候选的融合顺序只用于相互超越统计。
                        // 请求与引擎内部同口径(memory_available=false / scope=None),
                        // 另用文本比对确认它确实等于引擎的发布前顺序。
                        let request = FusionRequest::new(
                            &frame.pool,
                            &frame.context,
                            frame.identity,
                            Some(batch),
                        )
                        .with_intent(frame.policy.intent);
                        let order = fusion.rank(request).ranked;
                        let diag_text = order
                            .first()
                            .and_then(|ranked| frame.pool.get(ranked.id))
                            .map(|candidate| candidate.text.as_str());
                        let diag_matches = diag_text == report.pre_publish_top1.as_deref();
                        let (scored_over, unscored_over) =
                            overtakes(&base_position, scored, &order);
                        record.arms[slot] = Some(AblationOutcome {
                            rank,
                            head,
                            published_head,
                            tree_applied: report.tree_applied,
                            fallback: report.fallback_reason.clone(),
                            diag_order_matches_engine: diag_matches,
                            scanned: scored.iter().filter(|flag| **flag).count() as u32,
                            unscored: scored.iter().filter(|flag| !**flag).count() as u32,
                            scored_overtakes_unscored: scored_over,
                            unscored_overtakes_scored: unscored_over,
                        });
                    }
                    records.push(record);
                }
                records
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("rank-eval --ablate worker"))
            .collect::<Vec<_>>()
    });

    let mut records: Vec<AblationCase> = shards.into_iter().flatten().collect();
    records.sort_by_key(|record| record.idx);

    // 聚合:逐例记录是唯一真值,表格与 JSON 都从它推导。
    let totals: Vec<AblationTotals> = (0..arms_len)
        .map(|slot| {
            let mut totals = AblationTotals::default();
            for record in &records {
                totals.total += 1;
                let Some(outcome) = record.arms[slot].as_ref() else {
                    continue;
                };
                if outcome.head.is_some() {
                    totals.published += 1;
                }
                if outcome.rank == Some(0) {
                    totals.top1 += 1;
                }
                if outcome.rank.is_some_and(|rank| rank < 5) {
                    totals.top5 += 1;
                }
                if let Some(rank) = outcome.rank {
                    totals.mrr += 1.0 / (rank + 1) as f64;
                }
                if outcome.tree_applied {
                    totals.tree_applied += 1;
                }
                if outcome.fallback.is_some() {
                    totals.fallbacks += 1;
                }
                if !outcome.diag_order_matches_engine {
                    totals.head_mismatch += 1;
                }
                totals.scored_overtakes_unscored += outcome.scored_overtakes_unscored;
                totals.unscored_overtakes_scored += outcome.unscored_overtakes_scored;
                let baseline_correct = record.base_rank == Some(0);
                let arm_correct = outcome.rank == Some(0);
                match (baseline_correct, arm_correct) {
                    (false, true) => totals.rescue += 1,
                    (true, false) => totals.damage += 1,
                    _ => {}
                }
            }
            totals
        })
        .collect();
    let baseline_top1 = records.iter().filter(|r| r.base_rank == Some(0)).count();

    println!(
        "\n诊断消融结果 (baseline Top1 = {baseline_top1}/{}):",
        records.len()
    );
    println!(
        "arm      Top1      Top5      MRR   救回  破坏    净  tree%  已评分/未评分超越  未评分/已评分超越"
    );
    for ((spec, _), totals) in arms.iter().zip(&totals) {
        println!(
            "{:<6} {:>5}/{:>5} {:>5}/{:>5}  {:.4}  {:>4}  {:>4}  {:>+4}  {:>5.1}  {:>18}  {:>18}",
            spec.key,
            totals.top1,
            totals.total,
            totals.top5,
            totals.total,
            totals.mrr / totals.total.max(1) as f64,
            totals.rescue,
            totals.damage,
            totals.rescue as i64 - totals.damage as i64,
            100.0 * totals.tree_applied as f64 / totals.total.max(1) as f64,
            totals.scored_overtakes_unscored,
            totals.unscored_overtakes_scored,
        );
    }

    // 结构化汇总:资产、掩码、逐臂计数。逐例明细写到 JSONL,统计与置信区间由
    // `tools/ranking/analyze_ablation.py` 计算。
    let arm_json: Vec<Value> = arms
        .iter()
        .zip(&totals)
        .map(|((spec, fusion), totals)| {
            let tree = manifest.find(spec.tree.role());
            json!({
                "key": spec.key,
                "label": spec.label,
                "neural": spec.neural.label(),
                "tree_role": spec.tree.role(),
                "tree_sha256": tree.and_then(|entry| entry.sha256.clone()),
                "tree": tree.and_then(|entry| entry.tree.as_ref()).map(|meta| json!({
                    "tree_count": meta.tree_count,
                    "feature_count": meta.feature_count,
                    "score_mode": meta.score_mode,
                })),
                "ablation": spec.ablation.entries().iter().map(|(index, write)| json!({
                    "index": index,
                    "name": Feature::from_index(*index).map_or("?", |feature| feature.name()),
                    "write": write.label(),
                })).collect::<Vec<Value>>(),
                "neural_residual_gain_disabled": spec.neural_residual_gain_disabled,
                "effective_model_score_mode": fusion.model().map(|model| score_mode_name(model.score_mode())),
                "totals": {
                    "total": totals.total,
                    "top1": totals.top1,
                    "top5": totals.top5,
                    "mrr": totals.mrr / totals.total.max(1) as f64,
                    "published": totals.published,
                    "tree_applied": totals.tree_applied,
                    "fallbacks": totals.fallbacks,
                    "rescue": totals.rescue,
                    "damage": totals.damage,
                    "net": totals.rescue as i64 - totals.damage as i64,
                    "scored_overtakes_unscored": totals.scored_overtakes_unscored,
                    "unscored_overtakes_scored": totals.unscored_overtakes_scored,
                    "diag_order_mismatch": totals.head_mismatch,
                },
            })
        })
        .collect();
    let manifest_json: Vec<Value> = manifest
        .entries
        .iter()
        .map(|entry| {
            json!({
                "role": entry.role,
                "state": match &entry.state {
                    AssetState::Loaded => "loaded".to_owned(),
                    AssetState::Shared(from) => format!("shared({from})"),
                    AssetState::AbsentDefault => "absent_default".to_owned(),
                    AssetState::Off => "off".to_owned(),
                },
                "path": asset_path(&entry.spec),
                "sha256": entry.sha256,
                "bytes": entry.bytes,
                "status": entry.status,
                "tree": entry.tree.as_ref().map(|meta| json!({
                    "tree_count": meta.tree_count,
                    "feature_count": meta.feature_count,
                    "score_mode": meta.score_mode,
                })),
            })
        })
        .collect();
    let report = json!({
        "tool": "rank-eval-ablation",
        "preset": preset,
        "invariants": [
            "同一解码帧(frame_hash)",
            "同一准入名单(admit_hash)",
            "同一份完整神经评分批次(ar_batch_hash / bidir_batch_hash)",
            "消融在特征提取之后、树评分之前生效",
        ],
        "cases": {
            "path": options.cases.display().to_string(),
            "count": records.len(),
            "sha256": hashes.get("eval-cases"),
            "limit": options.limit,
        },
        "budget": {
            "max_candidates": budget.max_candidates,
            "max_trie_nodes": budget.max_trie_nodes,
            "remaining_us": budget.remaining_us,
        },
        "threads": threads,
        "baseline": { "key": "baseline", "top1": baseline_top1, "total": records.len() },
        "manifest": manifest_json,
        "arms": arm_json,
    });
    let text = serde_json::to_string_pretty(&report)
        .map_err(|err| format!("序列化消融 JSON 失败: {err}"))?;
    std::fs::write(&json_path, text).map_err(|err| format!("写 {}: {err}", json_path.display()))?;
    write_ablation_cases(&cases_path, arms, &records)?;
    println!("\n消融汇总 JSON: {}", json_path.display());
    println!("消融逐例 JSONL: {}", cases_path.display());
    Ok(())
}

/// 逐例明细。只写候选下标、数值、分桶与正确性,不写候选文本或任何个人数据。
fn write_ablation_cases(
    path: &Path,
    arms: &[(AblationArmSpec, RankFusion)],
    records: &[AblationCase],
) -> Result<(), String> {
    let file =
        std::fs::File::create(path).map_err(|err| format!("创建 {}: {err}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    for record in records {
        let mut arm_map = serde_json::Map::new();
        for (slot, (spec, _)) in arms.iter().enumerate() {
            let Some(outcome) = record.arms[slot].as_ref() else {
                continue;
            };
            arm_map.insert(
                spec.key.to_owned(),
                json!({
                    "rank": outcome.rank,
                    "head": outcome.head,
                    "published_head": outcome.published_head,
                    "tree": outcome.tree_applied,
                    "fallback": outcome.fallback,
                    "diag_order_matches_engine": outcome.diag_order_matches_engine,
                    "scored": outcome.scanned,
                    "unscored": outcome.unscored,
                    "scored_overtakes_unscored": outcome.scored_overtakes_unscored,
                    "unscored_overtakes_scored": outcome.unscored_overtakes_scored,
                }),
            );
        }
        let line = json!({
            "idx": record.idx,
            "category": record.category,
            "bucket": record.bucket,
            "register": record.register,
            "pinyin_len": record.pinyin_len,
            "context_len": record.context_len,
            "pool_size": record.pool_size,
            "admitted_count": record.admitted_count,
            "gold_in_pool": record.gold_in_pool,
            "gold_admitted": record.gold_admitted,
            "frame_hash": hex_u64(record.frame_hash),
            "admit_hash": hex_u64(record.admit_hash),
            "ar_batch_hash": record.ar_batch_hash.map(hex_u64),
            "bidir_batch_hash": record.bidir_batch_hash.map(hex_u64),
            "base_head": record.base_head,
            "baseline": { "rank": record.base_rank },
            "arms": arm_map,
        });
        use std::io::Write as _;
        writeln!(out, "{line}").map_err(|err| format!("写 {}: {err}", path.display()))?;
    }
    use std::io::Write as _;
    out.flush()
        .map_err(|err| format!("刷新 {}: {err}", path.display()))
}

fn write_cases_jsonl(path: &Path, records: &[CaseRecord]) -> Result<(), String> {
    let file =
        std::fs::File::create(path).map_err(|err| format!("创建 {}: {err}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    for record in records {
        let mut arms = serde_json::Map::new();
        for (index, key) in ARM_KEYS.iter().enumerate() {
            let arm = &record.arms[index];
            if !arm.evaluated {
                continue;
            }
            arms.insert(
                (*key).to_owned(),
                json!({
                    "rank": arm.rank,
                    "top1": arm.top1,
                    "top5": arm.top5,
                    "score_us": arm.score_us,
                    "fuse_us": arm.fuse_us,
                    "complete_batch": arm.complete_batch,
                    "tree_applied": arm.tree_applied,
                }),
            );
        }
        let line = json!({
            "idx": record.idx,
            "category": record.category,
            "pinyin_len": record.pinyin_len,
            "context_len": record.context_len,
            "pool_size": record.pool_size,
            "admitted_count": record.admitted_count,
            "gold_in_pool": record.gold_in_pool,
            "gold_admitted": record.gold_admitted,
            "base_us": record.base_us,
            "arms": arms,
            "baseline_publish_bucket": record
                .baseline_audit
                .as_ref()
                .map_or("not_in_pool", |audit| audit.bucket.as_str()),
            "baseline_best_pre_rank": record
                .baseline_audit
                .as_ref()
                .and_then(|audit| audit.best_pre_rank),
        });
        use std::io::Write as _;
        writeln!(out, "{line}").map_err(|err| format!("写 {}: {err}", path.display()))?;
    }
    use std::io::Write as _;
    out.flush()
        .map_err(|err| format!("刷新 {}: {err}", path.display()))
}

#[allow(clippy::too_many_arguments)]
/// 相对 `baseline` 臂的救回/破坏/净收益,以及「干净全拼」截断的破坏数。
///
/// 发布主指标只看 Top1:baseline 正确而该臂错误的样本就是一次真实破坏,
/// 反之是救回。`chunk-full*` 是 eval-v3-dev 的分段干净全拼类目,门禁要求
/// 该子集破坏数极少,因此单独计数并写进 JSON,不再靠外部脚本重算。
fn baseline_delta_json(records: &[CaseRecord], arm: usize) -> Value {
    let mut rescue = 0usize;
    let mut damage = 0usize;
    let mut comparable = 0usize;
    let mut clean_total = 0usize;
    let mut clean_rescue = 0usize;
    let mut clean_damage = 0usize;
    let mut clean_baseline_top1 = 0usize;
    let mut clean_arm_top1 = 0usize;
    for record in records {
        let base = record.arms[ARM_BASELINE].evaluated;
        let current = record.arms[arm].evaluated;
        if !base || !current {
            continue;
        }
        comparable += 1;
        let base_top1 = record.arms[ARM_BASELINE].rank == Some(0);
        let arm_top1 = record.arms[arm].rank == Some(0);
        match (base_top1, arm_top1) {
            (false, true) => rescue += 1,
            (true, false) => damage += 1,
            _ => {}
        }
        if !record.category.starts_with("chunk-full") {
            continue;
        }
        clean_total += 1;
        clean_baseline_top1 += usize::from(base_top1);
        clean_arm_top1 += usize::from(arm_top1);
        match (base_top1, arm_top1) {
            (false, true) => clean_rescue += 1,
            (true, false) => clean_damage += 1,
            _ => {}
        }
    }
    json!({
        "arm": ARM_KEYS[arm],
        "vs_baseline": {
            "comparable": comparable,
            "rescue": rescue,
            "damage": damage,
            "net": rescue as i64 - damage as i64,
        },
        "clean_full": {
            "category_prefix": "chunk-full",
            "total": clean_total,
            "baseline_top1": clean_baseline_top1,
            "arm_top1": clean_arm_top1,
            "rescue": clean_rescue,
            "damage": clean_damage,
            "net": clean_rescue as i64 - clean_damage as i64,
        },
    })
}

fn json_report(
    options: &Options,
    cases: &[Case],
    records: &[CaseRecord],
    manifest: &Manifest,
    budget: &ScoreBudget,
    totals: &[ArmStats; ARM_COUNT],
    oracle: &OracleReport,
    publish_report: Option<&PublishAuditReport>,
    recall_report: Option<&RecallAuditReport>,
    threads: usize,
) -> Value {
    let arms: Vec<Value> = ARM_NAMES
        .iter()
        .zip(totals)
        .enumerate()
        .filter(|(_, (_, stat))| stat.total > 0)
        .map(|(index, (name, stat))| {
            let combined: Vec<u64> = stat
                .score_latencies_us
                .iter()
                .zip(&stat.fuse_latencies_us)
                .map(|(score, fuse)| score + fuse)
                .collect();
            let (score_p50, score_p95) = latency_pair(&stat.score_latencies_us);
            let (fuse_p50, fuse_p95) = latency_pair(&stat.fuse_latencies_us);
            let (total_p50, total_p95) = latency_pair(&combined);
            let mut by_cat = serde_json::Map::new();
            for (cat, category) in &stat.by_cat {
                by_cat.insert(
                    cat.clone(),
                    json!({
                        "total": category.total,
                        "top1_pct": 100.0 * category.top1 as f64 / category.total.max(1) as f64,
                        "top5_pct": 100.0 * category.top5 as f64 / category.total.max(1) as f64,
                        "pool_reachable_pct": ArmStats::share(category.pool_reachable, category.total),
                        "admitted_reachable_pct": ArmStats::share(category.admitted_reachable, category.total),
                        "published_reachable_pct": ArmStats::share(category.published_reachable, category.total),
                        "admitted_and_published": category.admitted_and_published,
                        "admitted_and_published_pct": ArmStats::share(category.admitted_and_published, category.total),
                        "admitted_not_published": category.admitted_not_published,
                        "admitted_not_published_pct": ArmStats::share(category.admitted_not_published, category.total),
                        "published_not_admitted": category.published_not_admitted,
                        "published_not_admitted_pct": ArmStats::share(category.published_not_admitted, category.total),
                    }),
                );
            }
            json!({
                "name": name,
                "total": stat.total,
                "top1_pct": stat.top1_pct(),
                "top5_pct": stat.top5_pct(),
                "mrr": stat.mrr_mean(),
                "pool_reachable_pct": ArmStats::share(stat.pool_reachable, stat.total),
                "admitted_reachable_pct": ArmStats::share(stat.admitted_reachable, stat.total),
                "published_reachable_pct": ArmStats::share(stat.published_reachable, stat.total),
                "admitted_and_published": stat.admitted_and_published,
                "admitted_and_published_pct": ArmStats::share(stat.admitted_and_published, stat.total),
                "admitted_not_published": stat.admitted_not_published,
                "admitted_not_published_pct": ArmStats::share(stat.admitted_not_published, stat.total),
                "published_not_admitted": stat.published_not_admitted,
                "published_not_admitted_pct": ArmStats::share(stat.published_not_admitted, stat.total),
                "batches": stat.batches,
                "complete_batches": stat.complete_batches,
                "complete_batches_pct": ArmStats::share(stat.complete_batches, stat.batches),
                "tree_applied": stat.tree_applied,
                "tree_applied_pct": ArmStats::share(stat.tree_applied, stat.total),
                "fallbacks": stat.fallbacks,
                "fallback_reasons": &stat.fallback_reasons,
                "latency_us": {
                    "p50": total_p50,
                    "p95": total_p95,
                    "score_p50": score_p50,
                    "score_p95": score_p95,
                    "fuse_p50": fuse_p50,
                    "fuse_p95": fuse_p95,
                },
                "by_category": by_cat,
                "baseline_delta": baseline_delta_json(records, index),
            })
        })
        .collect();
    let cases_asset = manifest.find("eval-cases");
    let mut report = json!({
        "tool": "rank-eval",
        "cases": {
            "path": options.cases.display().to_string(),
            "count": cases.len(),
            "sha256": cases_asset.and_then(|entry| entry.sha256.clone()),
            "bytes": cases_asset.and_then(|entry| entry.bytes),
        },
        "threads": threads,
        "budget": {
            "max_candidates": budget.max_candidates,
            "max_trie_nodes": budget.max_trie_nodes,
            "remaining_us": budget.remaining_us,
        },
        "assets": manifest.to_json(),
        "arms": arms,
        "oracle": oracle_json(oracle),
    });
    if let Some(audit) = publish_report {
        report["publish_audit"] = publish_audit_json(audit);
    }
    if let Some(audit) = recall_report {
        report["recall_audit"] = recall_audit_json(audit);
    }
    report
}

/// 基线发布前顺序:严格按 `frame.base_scores` 的原序构造。
fn baseline_ranked(frame: &PendingRankingFrame) -> Vec<RankedCandidate> {
    frame
        .base_scores
        .iter()
        .map(|&(id, score)| RankedCandidate { id, score })
        .collect()
}

fn audit_ranked(
    frame: &PendingRankingFrame,
    ranked: &[RankedCandidate],
    gold: &str,
) -> GoldPublishAudit {
    audit_publish(
        PublishRequest {
            pool: &frame.pool,
            ranked,
            page_size: frame.page_size,
            policy: &frame.policy,
        },
        gold,
    )
}

/// 基线发布反事实:不额外调用融合器。
fn audit_baseline(frame: &PendingRankingFrame, gold: &str) -> GoldPublishAudit {
    let ranked = baseline_ranked(frame);
    audit_ranked(frame, &ranked, gold)
}

/// 融合臂发布反事实:直接调用该臂的 [`RankFusion`] 得到融合后顺序。
fn audit_fusion(
    frame: &PendingRankingFrame,
    batch: &ScoreBatch,
    fusion: &RankFusion,
    gold: &str,
) -> GoldPublishAudit {
    let request = FusionRequest::new(&frame.pool, &frame.context, frame.identity, Some(batch))
        .with_intent(frame.policy.intent);
    let ranked = fusion.rank(request).ranked;
    audit_ranked(frame, &ranked, gold)
}

/// 打分请求:准入名单由参数给出,能力声明由臂决定。
fn score_request(
    frame: &PendingRankingFrame,
    candidates: &[ScoreCandidate],
    budget: &ScoreBudget,
    capabilities: ModelCapabilities,
) -> ScoreRequest {
    let mut request = ScoreRequest::new(frame.identity, frame.context.clone(), candidates.to_vec())
        .with_input_raw(&frame.input_frame.raw)
        .with_edit_intent(frame.context.edit_intent)
        .with_budget(*budget);
    request.capabilities = capabilities;
    request
}

/// 没有自己的专树时复用共享树,并把复用关系写进清单。
///
/// 复用是显式的(`shared(fusion)`),绝不静默:清单里能看到哪一臂用的是
/// 共享三模态树,而不是它自己的专树。
fn reuse_or_share(
    manifest: &mut Manifest,
    role: &'static str,
    own: Option<TreeEnsemble>,
    shared: &Option<TreeEnsemble>,
) -> Option<TreeEnsemble> {
    if own.is_some() {
        return own;
    }
    let shared = shared.as_ref()?;
    manifest.mark_shared(role, "fusion");
    Some(shared.clone())
}

fn score_mode_name(mode: ScoreMode) -> &'static str {
    match mode {
        ScoreMode::Absolute => "absolute",
        ScoreMode::Residual => "residual",
        ScoreMode::NeuralResidual => "neural_residual",
    }
}

fn digest_bytes(bytes: &[u8]) -> Result<String, String> {
    lueying_ext::manifest::sha256::sha256_reader(bytes)
        .map_err(|err| format!("计算 SHA-256 失败: {err}"))
}

/// 流式计算文件摘要;大文件不必整份读进内存。
fn digest_file(path: &Path) -> Result<(String, u64), String> {
    let file =
        std::fs::File::open(path).map_err(|err| format!("打开 {}: {err}", path.display()))?;
    let bytes = file
        .metadata()
        .map_err(|err| format!("读取 {} 元信息: {err}", path.display()))?
        .len();
    let sha256 = lueying_ext::manifest::sha256::sha256_reader(file)
        .map_err(|err| format!("计算 {} 的 SHA-256: {err}", path.display()))?;
    Ok((sha256, bytes))
}

/// 登记一份可选资产:文件存在就保留真实哈希,加载状态由调用方给出。
/// 缺失不是错误——LYCM/LYCI 本来就是可选资产。
fn record_optional_asset(
    manifest: &mut Manifest,
    role: &'static str,
    path: &Path,
    status: &str,
    revision: Option<u64>,
) -> Result<(), String> {
    let spec = AssetSpec::Default(path.to_path_buf());
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let (sha256, bytes) = digest_file(path)?;
            manifest.record_probed(role, &spec, Some(sha256), Some(bytes), status, revision);
        }
        Ok(_) => manifest.record_probed(role, &spec, None, None, status, revision),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            manifest.record_probed(role, &spec, None, None, status, revision);
        }
        Err(err) => return Err(format!("读取 {} 元信息: {err}", path.display())),
    }
    Ok(())
}

/// 读一份资产。
///
/// 显式路径缺失是错误;缺省路径缺失只登记 `absent (default)` 并返回 `None`。
fn load_asset(
    manifest: &mut Manifest,
    role: &'static str,
    spec: &AssetSpec,
) -> Result<Option<Vec<u8>>, String> {
    match spec {
        AssetSpec::Off => {
            manifest.record_off(role, spec);
            Ok(None)
        }
        AssetSpec::Explicit(path) => {
            let bytes = std::fs::read(path).map_err(|err| {
                format!(
                    "{role} 资产缺失或不可读: {} ({err});显式传入的路径必须存在",
                    path.display()
                )
            })?;
            let sha256 = digest_bytes(&bytes)?;
            manifest.record_loaded(role, spec, sha256, bytes.len() as u64);
            Ok(Some(bytes))
        }
        AssetSpec::Default(path) => match std::fs::read(path) {
            Ok(bytes) => {
                let sha256 = digest_bytes(&bytes)?;
                manifest.record_loaded(role, spec, sha256, bytes.len() as u64);
                Ok(Some(bytes))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                manifest.record_absent(role, spec);
                Ok(None)
            }
            Err(err) => Err(format!("{role} 资产不可读: {} ({err})", path.display())),
        },
    }
}

fn load_tree(
    manifest: &mut Manifest,
    role: &'static str,
    spec: &AssetSpec,
) -> Result<Option<TreeEnsemble>, String> {
    let Some(bytes) = load_asset(manifest, role, spec)? else {
        return Ok(None);
    };
    let ensemble =
        TreeEnsemble::decode(&bytes).map_err(|err| format!("解析 {role} 失败: {err}"))?;
    manifest.attach_tree(
        role,
        TreeMeta {
            tree_count: ensemble.trees().len(),
            feature_count: ensemble.feature_count(),
            score_mode: score_mode_name(ensemble.score_mode()),
        },
    );
    Ok(Some(ensemble))
}

fn load_calibrator(
    manifest: &mut Manifest,
    role: &'static str,
    spec: &AssetSpec,
) -> Result<Option<Calibrator>, String> {
    let Some(bytes) = load_asset(manifest, role, spec)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).map_err(|err| format!("{role} 不是 UTF-8 文本: {err}"))?;
    let calibrator =
        Calibrator::decode_text(&text).map_err(|err| format!("解析 {role} 失败: {err}"))?;
    Ok(Some(calibrator))
}

fn load_ar_model(
    manifest: &mut Manifest,
    spec: &AssetSpec,
) -> Result<Option<Arc<SentenceModel>>, String> {
    let Some(bytes) = load_asset(manifest, "ar-model", spec)? else {
        return Ok(None);
    };
    let model = SentenceModel::load(&bytes).map_err(|err| format!("加载 AR 模型失败: {err}"))?;
    Ok(Some(Arc::new(model)))
}

fn load_bidir_model(
    manifest: &mut Manifest,
    spec: &AssetSpec,
) -> Result<Option<Arc<BidirectionalTransformer>>, String> {
    let Some(bytes) = load_asset(manifest, "bidir-model", spec)? else {
        return Ok(None);
    };
    let model = BidirectionalTransformer::load(&bytes)
        .map_err(|err| format!("加载双向 Transformer 失败: {err}"))?;
    Ok(Some(Arc::new(model)))
}

fn warn_default_calibrator(flag: &str, label: &str) {
    println!(
        "警告: 缺省{label}校准器不存在 → {label}臂按 identity 校准,结果不可与训练资产直接比较;\
         要固定身份请显式传 {flag} <path>"
    );
}

/// 合并 AR 与双向的证据。
///
/// 只有两份输入都完整,合并批次才是 `Complete`;否则保留**最具体**的非完整
/// 状态,让融合器的 `PartialBudget` 安全检查继续生效。合并绝不把不完整批次
/// 伪装成完整,也绝不丢掉任何一侧的证据。
fn merge_score_batches(
    frame_identity: FrameIdentity,
    ar: ScoreBatch,
    bi: ScoreBatch,
) -> ScoreBatch {
    let completion_status = if ar.is_complete() && bi.is_complete() {
        CompletionStatus::Complete
    } else if !ar.is_complete() {
        ar.completion_status
    } else {
        bi.completion_status
    };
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
            // AR 一侧的 `known_ratio` 保持原样;双向覆盖率单独保存,并在双向
            // 证据没有显式独立字段时用其自身 `known_ratio` 补齐。
            existing.bidirectional_known_ratio =
                ev.bidirectional_known_ratio.or(Some(ev.known_ratio));
            existing.bidirectional_logit = ev.bidirectional_logit;
            existing.intent_logits = ev.intent_logits;
        } else {
            by_id.insert(id, ev);
            order.push(id);
        }
    }
    let scores = order
        .into_iter()
        .filter_map(|id| by_id.remove(&id).map(|ev| (id, ev)))
        .collect();
    ScoreBatch {
        frame_identity,
        model_revision: MODEL_REVISION,
        scores,
        completion_status,
    }
}

fn load_cases(path: &PathBuf, limit: Option<usize>) -> Result<Vec<Case>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("读 {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for line in text.lines() {
        let row = line.trim_end_matches('\r');
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = row.split('\t').collect();
        if cols.len() < 4 {
            continue;
        }
        let category = cols[0].to_owned();
        let pinyin = cols[2].to_owned();
        let expected = cols[3].to_owned();
        let context = cols.get(4).copied().unwrap_or("").to_owned();
        if pinyin.is_empty() || expected.is_empty() {
            continue;
        }
        out.push(Case {
            category,
            pinyin,
            expected,
            context,
        });
        if limit.is_some_and(|n| out.len() >= n) {
            break;
        }
    }
    if out.is_empty() {
        return Err(format!("{} 没有可用测试样本", path.display()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lueying_ranking::PoolRevision;

    fn frame_identity() -> FrameIdentity {
        FrameIdentity::new(PoolRevision(1), 1, 0, 0)
    }

    fn batch(status: CompletionStatus) -> ScoreBatch {
        ScoreBatch {
            frame_identity: frame_identity(),
            model_revision: MODEL_REVISION,
            scores: vec![(CandidateId(0), ModelEvidence::default())],
            completion_status: status,
        }
    }

    /// 两份输入都完整 → 合并批次才完整。
    #[test]
    fn merging_two_complete_batches_stays_complete() {
        let merged = merge_score_batches(
            frame_identity(),
            batch(CompletionStatus::Complete),
            batch(CompletionStatus::Complete),
        );
        assert_eq!(merged.completion_status, CompletionStatus::Complete);
        assert!(merged.is_complete());
    }

    /// 任一输入不完整 → 合并结果保留非完整状态,绝不伪装成 `Complete`。
    #[test]
    fn merging_a_partial_budget_batch_keeps_the_incomplete_status() {
        let merged = merge_score_batches(
            frame_identity(),
            batch(CompletionStatus::Complete),
            batch(CompletionStatus::PartialBudget),
        );
        assert_eq!(
            merged.completion_status,
            CompletionStatus::PartialBudget,
            "双向侧不完整时合并批次必须保留 PartialBudget"
        );
        assert!(!merged.is_complete());

        // AR 侧不完整时也一样,优先采用 AR 的状态。
        let merged = merge_score_batches(
            frame_identity(),
            batch(CompletionStatus::TimedOut),
            batch(CompletionStatus::PartialBudget),
        );
        assert_eq!(merged.completion_status, CompletionStatus::TimedOut);
        assert!(!merged.is_complete());
    }

    /// 合并证据时 AR 覆盖率不被双向覆盖率覆盖,双向覆盖率进入独立字段。
    #[test]
    fn merging_keeps_ar_known_ratio_and_stores_bidirectional_ratio_separately() {
        let ar = ScoreBatch {
            frame_identity: frame_identity(),
            model_revision: MODEL_REVISION,
            scores: vec![(
                CandidateId(0),
                ModelEvidence {
                    confidence: Some(0.5),
                    known_ratio: 0.25,
                    ..ModelEvidence::default()
                },
            )],
            completion_status: CompletionStatus::Complete,
        };
        let bi = ScoreBatch {
            frame_identity: frame_identity(),
            model_revision: MODEL_REVISION,
            scores: vec![(
                CandidateId(0),
                ModelEvidence {
                    bidirectional_logit: Some(1.0),
                    known_ratio: 0.8,
                    bidirectional_known_ratio: Some(0.6),
                    ..ModelEvidence::default()
                },
            )],
            completion_status: CompletionStatus::Complete,
        };
        let merged = merge_score_batches(frame_identity(), ar, bi);
        let evidence = merged.get(CandidateId(0)).expect("merged evidence");
        assert_eq!(evidence.known_ratio.to_bits(), 0.25f32.to_bits());
        assert_eq!(
            evidence.bidirectional_known_ratio.map(f32::to_bits),
            Some(0.6f32.to_bits())
        );

        // 双向证据没有显式独立字段时,用其自身 `known_ratio` 补齐,
        // 仍然不覆盖 AR 侧覆盖率。
        let ar = ScoreBatch {
            frame_identity: frame_identity(),
            model_revision: MODEL_REVISION,
            scores: vec![(
                CandidateId(0),
                ModelEvidence {
                    confidence: Some(0.5),
                    known_ratio: 0.25,
                    ..ModelEvidence::default()
                },
            )],
            completion_status: CompletionStatus::Complete,
        };
        let bi = ScoreBatch {
            frame_identity: frame_identity(),
            model_revision: MODEL_REVISION,
            scores: vec![(
                CandidateId(0),
                ModelEvidence {
                    bidirectional_logit: Some(1.0),
                    known_ratio: 0.8,
                    ..ModelEvidence::default()
                },
            )],
            completion_status: CompletionStatus::Complete,
        };
        let merged = merge_score_batches(frame_identity(), ar, bi);
        let evidence = merged.get(CandidateId(0)).expect("merged evidence");
        assert_eq!(evidence.known_ratio.to_bits(), 0.25f32.to_bits());
        assert_eq!(
            evidence.bidirectional_known_ratio.map(f32::to_bits),
            Some(0.8f32.to_bits())
        );
    }

    /// 缺省资产缺失只登记,显式路径缺失是错误。
    #[test]
    fn explicit_assets_must_exist() {
        let missing = AssetSpec::Explicit(PathBuf::from("data/this-does-not-exist.bin"));
        let mut manifest = Manifest::default();
        assert!(load_asset(&mut manifest, "fast-gbdt", &missing).is_err());

        let default = AssetSpec::Default(PathBuf::from("data/this-does-not-exist.bin"));
        let mut manifest = Manifest::default();
        assert!(
            load_asset(&mut manifest, "fast-gbdt", &default)
                .expect("缺省资产缺失不算错误")
                .is_none()
        );
        assert_eq!(
            manifest.find("fast-gbdt").map(|entry| entry.state.clone()),
            Some(AssetState::AbsentDefault)
        );
    }

    /// `none` 只关闭对应资产,不是错误。
    #[test]
    fn none_disables_the_asset() {
        assert!(matches!(
            AssetSpec::explicit("none".to_owned()),
            AssetSpec::Off
        ));
        let mut manifest = Manifest::default();
        assert!(
            load_asset(&mut manifest, "fusion", &AssetSpec::Off)
                .expect("关闭不是错误")
                .is_none()
        );
    }
    fn options_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    /// 未显式给出 --cases 时必须在任何 IO 之前报错。
    #[test]
    fn options_parse_requires_explicit_cases() {
        for items in [
            &["lueying-bench", "rank-eval"][..],
            &["lueying-bench", "rank-eval", "--limit", "5"][..],
        ] {
            let err = Options::parse(&options_args(items))
                .err()
                .expect("缺少 --cases 必须失败");
            assert!(err.contains("--cases"), "错误信息应指明 --cases: {err}");
        }
    }

    /// --cases 缺值、空串或纯空白都必须拒绝。
    #[test]
    fn options_parse_rejects_missing_or_blank_cases_value() {
        for items in [
            &["lueying-bench", "rank-eval", "--cases"][..],
            &["lueying-bench", "rank-eval", "--cases", ""][..],
            &["lueying-bench", "rank-eval", "--cases", "   \t "][..],
        ] {
            let err = Options::parse(&options_args(items))
                .err()
                .expect("空路径必须失败");
            assert!(err.contains("--cases"), "错误信息应指明 --cases: {err}");
        }
    }

    /// --cases 后紧跟开关时不能把开关当成路径吞掉。
    #[test]
    fn options_parse_rejects_flag_as_cases_path() {
        for items in [
            &["lueying-bench", "rank-eval", "--cases", "--limit", "5"][..],
            &[
                "lueying-bench",
                "rank-eval",
                "--cases",
                "--json",
                "out.json",
            ][..],
        ] {
            let err = Options::parse(&options_args(items))
                .err()
                .expect("开关不能当路径");
            assert!(err.contains("--cases"), "错误信息应指明 --cases: {err}");
            assert!(err.contains("开关"), "错误信息应拒绝把开关当路径: {err}");
        }
    }

    /// 显式路径与其余开关行为保持不变。
    #[test]
    fn options_parse_accepts_explicit_cases_and_preserves_flags() {
        let options = Options::parse(&options_args(&[
            "lueying-bench",
            "rank-eval",
            "--cases",
            "data/custom-cases.tsv",
            "--dict",
            "data/custom.pyd4",
            "--gram",
            "data/custom.bin",
            "--limit",
            "7",
            "--threads",
            "3",
            "--json",
            "out.json",
            "--publish-audit",
            "--recall-audit",
            "--no-fast",
        ]))
        .expect("显式路径应解析成功");
        assert_eq!(options.cases, PathBuf::from("data/custom-cases.tsv"));
        assert_eq!(options.dict, PathBuf::from("data/custom.pyd4"));
        assert_eq!(options.gram, PathBuf::from("data/custom.bin"));
        assert_eq!(options.limit, Some(7));
        assert_eq!(options.threads, 3);
        assert_eq!(options.json, Some(PathBuf::from("out.json")));
        assert!(options.publish_audit);
        assert!(options.recall_audit);
        assert!(matches!(options.fast, AssetSpec::Off));
    }

    /// 兼容已有入口参数形式：完整 argv、仅子命令、仅开关。
    #[test]
    fn options_parse_accepts_existing_entry_forms() {
        for items in [
            &["lueying-bench", "rank-eval", "--cases", "data/cases.tsv"][..],
            &["rank-eval", "--cases", "data/cases.tsv"][..],
            &["--cases", "data/cases.tsv"][..],
        ] {
            let options = Options::parse(&options_args(items)).expect("已有入口形式应可用");
            assert_eq!(options.cases, PathBuf::from("data/cases.tsv"));
            assert_eq!(options.dict, PathBuf::from("data/main.pyd4"));
            assert_eq!(options.gram, PathBuf::from("data/collocation.bin"));
        }
    }

    /// --help 只返回使用提示，不要求 --cases，也不加载任何文件。
    #[test]
    fn options_parse_help_shows_usage_without_io() {
        for items in [
            &["lueying-bench", "rank-eval", "--help"][..],
            &["rank-eval", "-h"][..],
        ] {
            let options = Options::parse(&options_args(items)).expect("--help 应成功");
            assert!(options.help);
        }
        assert!(USAGE.contains("--cases"));
        assert!(USAGE.contains("--help"));
        assert_eq!(
            run(&options_args(&[
                "lueying-bench",
                "rank-eval",
                "--help",
                "--cases",
                "missing/cases.tsv",
                "--dict",
                "missing/dict.pyd4",
            ])),
            0,
            "help 不应尝试加载不存在的文件"
        );
    }

    fn sample_record(
        idx: usize,
        category: &str,
        pool: bool,
        admitted: bool,
        base_rank: Option<usize>,
    ) -> CaseRecord {
        let case = Case {
            category: category.to_owned(),
            pinyin: "ni'hao".to_owned(),
            expected: "你好".to_owned(),
            context: String::new(),
        };
        let mut record = CaseRecord::new(idx, &case);
        record.gold_in_pool = pool;
        record.gold_admitted = admitted;
        record.arms[ARM_BASELINE] = ArmCase::from_rank(base_rank, 0, 10, None);
        record
    }

    /// 逐例记录汇总必须与整臂统计逐项一致。
    #[test]
    fn case_records_aggregate_to_arm_stats() {
        let mut records = vec![
            sample_record(0, "a", true, true, Some(0)),
            sample_record(1, "a", true, false, Some(2)),
            sample_record(2, "b", false, false, None),
            sample_record(3, "b", true, true, None),
        ];
        records.sort_by_key(|record| record.idx);
        let stats = ArmStats::aggregate(&records, ARM_BASELINE);
        assert_eq!(stats.total, 4);
        assert_eq!(stats.top1, 1);
        assert_eq!(stats.top5, 2);
        assert_eq!(stats.mrr, 1.0 + 1.0 / 3.0);
        assert_eq!(stats.pool_reachable, 3);
        assert_eq!(stats.admitted_reachable, 2);
        assert_eq!(stats.published_reachable, 2);
        assert_eq!(stats.admitted_and_published, 1);
        assert_eq!(stats.admitted_not_published, 1);
        assert_eq!(stats.published_not_admitted, 1);
        let category = stats.by_cat.get("a").expect("category a");
        assert_eq!(category.total, 2);
        assert_eq!(category.admitted_and_published, 1);
        assert_eq!(category.published_not_admitted, 1);
    }

    #[allow(clippy::too_many_arguments)]
    fn pair_record(
        idx: usize,
        category: &str,
        base: Option<usize>,
        ar: Option<usize>,
        bi: Option<usize>,
        fusion_ar: Option<usize>,
        fusion_bidir: Option<usize>,
        ar_us: (u64, u64),
        bi_us: (u64, u64),
    ) -> CaseRecord {
        let mut record = sample_record(idx, category, true, true, base);
        record.arms[ARM_AR] = ArmCase::from_rank(ar, ar_us.0, ar_us.1, None);
        record.arms[ARM_BIDIR] = ArmCase::from_rank(bi, bi_us.0, bi_us.1, None);
        record.arms[ARM_FUSION_AR] = ArmCase::from_rank(fusion_ar, ar_us.0, ar_us.1, None);
        record.arms[ARM_FUSION_BIDIR] = ArmCase::from_rank(fusion_bidir, bi_us.0, bi_us.1, None);
        record
    }

    /// 联合 Oracle 取两臂更好的名次,交叉表与截止时间回退都按逐例记录计算。
    #[test]
    fn oracle_union_cross_and_deadline_replay_are_exact() {
        let records = vec![
            pair_record(
                0,
                "a",
                Some(1),
                Some(0),
                Some(2),
                Some(0),
                Some(2),
                (1_000, 1_000),
                (2_000, 1_000),
            ),
            pair_record(
                1,
                "a",
                Some(0),
                Some(2),
                Some(0),
                Some(2),
                Some(0),
                (5_000, 1_000),
                (2_000, 1_000),
            ),
            // 第三条缺双向臂:不进入 ar_bi/fusion/base 联合统计。
            sample_record(2, "b", true, true, Some(3)),
        ];
        let oracle = build_oracle(&records);

        let ar_bi = oracle.ar_bi_only.expect("ar_bi enabled");
        assert_eq!(ar_bi.total, 2);
        assert_eq!(ar_bi.top1, 2);
        assert_eq!(ar_bi.top5, 2);

        let fusion = oracle.fusion_ar_bi.expect("fusion pair enabled");
        assert_eq!(fusion.stats.total, 2);
        assert_eq!(fusion.stats.top1, 2);
        assert_eq!(fusion.cross_top1.ar_only_hit, 1);
        assert_eq!(fusion.cross_top1.bi_only_hit, 1);
        assert_eq!(fusion.cross_top5.both_hit, 2);
        let category = oracle
            .fusion_ar_bi_by_category
            .get("a")
            .expect("category a");
        assert_eq!(category.stats.total, 2);
        assert_eq!(category.cross_top1.ar_only_hit, 1);
        assert_eq!(category.cross_top1.bi_only_hit, 1);

        let base = oracle.base_fusion_ar_bi.expect("base fusion enabled");
        assert_eq!(base.total, 2);
        assert_eq!(base.top1, 2);

        let at_3000 = oracle
            .deadline_replay
            .iter()
            .find(|replay| replay.cutoff_us == 3_000)
            .expect("3000us replay");
        let ar = at_3000.fusion_ar.expect("fusion_ar replay");
        assert_eq!(ar.stats.total, 2);
        assert_eq!(ar.timeouts, 1);
        assert_eq!(ar.stats.top1, 2); // 超时样本回退到 baseline Top1。
        assert_eq!(ar.timeout_pct(), 50.0);
        let bi = at_3000.fusion_bidir.expect("fusion_bidir replay");
        assert_eq!(bi.timeouts, 0);
        assert_eq!(bi.stats.top1, 1);

        let at_6000 = oracle
            .deadline_replay
            .iter()
            .find(|replay| replay.cutoff_us == 6_000)
            .expect("6000us replay");
        let ar = at_6000.fusion_ar.expect("fusion_ar replay");
        assert_eq!(ar.timeouts, 0);
        assert_eq!(ar.stats.top1, 1);
    }

    fn recall_node(start: usize, end: usize, word: &str, kept: bool) -> NodeTrace {
        NodeTrace {
            start,
            end,
            word: word.to_owned(),
            score: 0.0,
            rank: kept.then_some(1),
            kept,
            loss: None,
        }
    }

    fn recall_column(end: usize, texts: &[&str]) -> ColumnTrace {
        ColumnTrace {
            end,
            texts: texts.iter().map(|text| (*text).to_owned()).collect(),
        }
    }

    fn recall_report(
        pinyin: &str,
        nodes: Vec<NodeTrace>,
        columns: Vec<ColumnTrace>,
        traversal_truncated: bool,
    ) -> TraceReport {
        // `TraceReport` 有私有字段，外部 crate 不能用结构体更新语法构造。
        #[allow(clippy::field_reassign_with_default)]
        let mut report = TraceReport::default();
        report.raw = pinyin.to_owned();
        report.nodes = nodes;
        report.columns = columns;
        report.traversal_truncated = traversal_truncated;
        report
    }

    /// DAG DP 能跨过隔音符；`kept` 不可达而全节点可达时归因为 NodeCap。
    #[test]
    fn recall_dag_crosses_apostrophe_and_attributes_node_cap() {
        let pinyin = "ni'hao";
        let gold = "你好";
        let offsets = char_byte_offsets(gold);
        assert_eq!(offsets, vec![0, 3, 6]);
        let nodes = vec![
            recall_node(0, 2, "你", true),
            recall_node(3, 6, "好", false),
        ];
        let (all_reached, all_max) = dag_max_gold_chars(&nodes, pinyin, gold, &offsets, 6, false);
        assert!(all_reached, "all_nodes 应能跨过隔音符到达终点");
        assert_eq!(all_max, 2);
        let (kept_reached, kept_max) = dag_max_gold_chars(&nodes, pinyin, gold, &offsets, 6, true);
        assert!(!kept_reached);
        assert_eq!(kept_max, 1);

        let report = recall_report(pinyin, nodes, vec![recall_column(6, &["你号"])], false);
        let audit = RecallAudit::classify(&report, pinyin, gold, false);
        assert_eq!(audit.class, RecallLossClass::KilledByNodeCap);
        assert!(audit.all_nodes_reach_end);
        assert!(!audit.kept_nodes_reach_end);
        assert_eq!(audit.max_all_node_chars, 2);
        assert_eq!(audit.max_kept_node_chars, 1);
    }

    /// 六类归因严格互斥；BeamCap 记录存活前缀比例，NoDict 细分前缀长度。
    #[test]
    fn recall_classes_are_mutually_exclusive_and_exact() {
        let pinyin = "ni'hao";
        let gold = "你好";
        let kept_nodes = vec![recall_node(0, 2, "你", true), recall_node(3, 6, "好", true)];

        let in_pool = RecallAudit::classify(
            &recall_report(pinyin, kept_nodes.clone(), Vec::new(), false),
            pinyin,
            gold,
            true,
        );
        assert_eq!(in_pool.class, RecallLossClass::InPool);

        let pool_merge = RecallAudit::classify(
            &recall_report(
                pinyin,
                kept_nodes.clone(),
                vec![recall_column(6, &["你好"])],
                false,
            ),
            pinyin,
            gold,
            false,
        );
        assert_eq!(pool_merge.class, RecallLossClass::KilledAtPoolMerge);
        assert!(pool_merge.final_beam_hit);

        let beam_cap = RecallAudit::classify(
            &recall_report(
                pinyin,
                kept_nodes,
                vec![recall_column(6, &["你", "你号"])],
                false,
            ),
            pinyin,
            gold,
            false,
        );
        assert_eq!(beam_cap.class, RecallLossClass::KilledByBeamCap);
        assert!(beam_cap.kept_nodes_reach_end);
        assert_eq!(beam_cap.max_beam_prefix_chars, 1);
        assert_eq!(beam_cap.beam_prefix_ratio(), Some(0.5));
        let mut stats = RecallAuditStats::default();
        stats.add(&beam_cap);
        assert_eq!(stats.avg_beam_prefix_ratio(), Some(0.5));

        let traversal = RecallAudit::classify(
            &recall_report(pinyin, Vec::new(), Vec::new(), true),
            pinyin,
            gold,
            false,
        );
        assert_eq!(traversal.class, RecallLossClass::KilledByTraversalBudget);

        let no_dict = RecallAudit::classify(
            &recall_report(
                pinyin,
                vec![recall_node(0, 2, "你", true)],
                vec![recall_column(2, &["你"])],
                false,
            ),
            pinyin,
            gold,
            false,
        );
        assert_eq!(no_dict.class, RecallLossClass::NoDictOrLookupHit);
        assert_eq!(no_dict.max_all_node_chars, 1);
        assert!(!no_dict.all_nodes_reach_end);
        let mut stats = RecallAuditStats::default();
        stats.add(&no_dict);
        assert_eq!(stats.no_dict_zero_prefix, 0);
        assert_eq!(stats.no_dict_partial_prefix, 1);
        assert_eq!(stats.no_dict_full_chars_unaligned, 0);

        // 字符数够了但没对齐 input_end：属于 NoDict 的 full/unaligned 细分。
        let unaligned = RecallAudit::classify(
            &recall_report(
                pinyin,
                vec![recall_node(0, 5, "你好", true)],
                Vec::new(),
                false,
            ),
            pinyin,
            gold,
            false,
        );
        assert_eq!(unaligned.class, RecallLossClass::NoDictOrLookupHit);
        assert_eq!(unaligned.max_all_node_chars, 2);
        assert!(!unaligned.all_nodes_reach_end);
        stats.add(&unaligned);
        assert_eq!(stats.no_dict_full_chars_unaligned, 1);

        // 一个节点都没有：zero 细分。
        let zero = RecallAudit::classify(
            &recall_report(pinyin, Vec::new(), Vec::new(), false),
            pinyin,
            gold,
            false,
        );
        assert_eq!(zero.class, RecallLossClass::NoDictOrLookupHit);
        assert_eq!(zero.max_all_node_chars, 0);
        stats.add(&zero);
        assert_eq!(stats.no_dict_zero_prefix, 1);
    }
}
