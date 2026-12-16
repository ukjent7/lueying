//! Phase 8 T20B:统一条件 AR vs 双向编辑评测门禁(规格 5.8 / 7.5 T20)。
//!
//! 这个子命令只做一件事:**在完全相同的条件下**比较三条评分臂。
//!
//! | 臂 | 评分器 | 说明 |
//! |---|---|---|
//! | `baseline` | 无 | 只走 `Engine` 的无模型重算/发布路径 |
//! | `ar` | 现网 `NeuralScorer` | 左文 KV 主体分 + 右文续写 |
//! | `bidirectional` | `BidirectionalScorer` | 四段输入 + 独立双向校准器 |
//!
//! 统一的五个条件(缺一不可):
//!
//! 1. **同一候选池与准入名单**:三条臂都从同一个
//!    `Engine::prepare_ranking_frame()` 的 `frame.pool` 出发,先调用
//!    `admit_candidates` 生成唯一准入计划;AR 与双向共享这份名单,只差能力声明;
//! 2. **同一预算**:同一个 [`ScoreBudget`],截止时间语义固定为 12ms;
//! 3. **同一 CPU / 进程 / 资产**:同一份合成词典、同一份微型 AR 模型、同一份
//!    `LYBD` 夹具,不读任何外部大文件;
//! 4. **同一落地点**:AR 与双向批次都必须过真实 `ScoreBatch::validate` 再走
//!    `Engine::apply_score_batch`;
//! 5. **同一判定口径**:Top1、按任务分桶、反事实翻转率、延迟分位数都从同一条
//!    评测用例集计算。
//!
//! 双向判别分只用**独立** [`Calibrator`],不写进 `candidate_logp_sum`,也不
//! 冒充 AR 对数概率;报告里的证据形状逐条核对这一点。传入可选
//! `--fusion-model` 时,AR 臂与双向臂共用同一份融合模型;显式给
//! `--fusion-ar` / `--fusion-bidir` 时对应臂改用专树。AR 只用
//! `--ar-calibrator`,双向只用 `--calibrator` / `--bidir-calibrator`。
//!
//! 硬隔离:本模块只读内置合成夹具与 `tools/ranking/fixtures/` 下的模型文件,
//! 不读 `user.tsv`、`memory/`、`%LOCALAPPDATA%` 或 `LUEYING_MEMORY_DIR` 下的
//! 任何内容。`replacement_gate.personal_memory_dependencies` 必须是 0。
//!
//! 用法:`lueying-bench edit-eval [--out <json>]`

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use lueying_core::{Config, EditIntent, Engine};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_ranking::admission::{AdmissionPlan, admit_candidates};
use lueying_ranking::{
    Calibrator, CompletionStatus, FastRanker, FusionDecision, ModelCapabilities, RankFusion,
    ScoreBudget, ScoreCandidate, ScoreRequest, SurroundingContext, TreeEnsemble,
};
use lueying_rerank::bidirectional::fnv1a64;
use lueying_rerank::lm::SentenceModel;
use lueying_rerank::{
    BidirectionalModel, BidirectionalScorer, BidirectionalTransformer,
    BidirectionalTransformerScorer, NeuralScorer,
};
use serde_json::{Value, json};

use crate::typing;

/// 评分截止时间语义:与生产后台评分同一预算。
pub(crate) const DEADLINE_US: u32 = 12_000;

/// 双向夹具的独立校准温度。夹具未训练,校准故意保守,避免噪声压过词典证据。
const BIDIRECTIONAL_TEMPERATURE: f32 = 20.0;

/// 合成编辑词典:同一按键三档词频,目标词不一定在首位。
///
/// 只用于自包含评测,不是生产词库。
const FIXTURE_DICT: &str = "\
天气\t1000\ttian'qi
天启\t960\ttian'qi
天齐\t900\ttian'qi
开会\t1000\tkai'hui
开惠\t950\tkai'hui
开慧\t900\tkai'hui
我们\t1000\two'men
我门\t950\two'men
我闷\t900\two'men
";

/// AR 微型模型的字符索引:覆盖全部候选字与英文右文。
const ALPHABET: &str = "天气启齐开会惠慧我们门闷abcdefghijklmnopqrstuvwxyz";

/// 双向模型夹具:由 `tools/ranking/export_bidirectional.py` 离线导出。
const BIDIRECTIONAL_FIXTURE: &[u8] =
    include_bytes!("../../../tools/ranking/fixtures/tiny_bidirectional.bin");

/// 声明本评测使用的资产来源。个人记忆路径必须一个都不出现。
const ASSET_SOURCES: [&str; 3] = [
    "fixture:dictionary-v1",
    "fixture:tiny-ar-v1",
    "tools/ranking/fixtures/tiny_bidirectional.bin",
];

/// 反事实组与选区替换文本都在用例表里显式声明,不在运行时猜。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum Task {
    SentenceStartFill,
    MidSentenceInsert,
    SelectionReplace,
    CounterfactualRight,
}

impl Task {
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
}

#[derive(Clone, Copy, Debug)]
struct Case {
    name: &'static str,
    task: Task,
    /// 细分:同音、中英文切换或反事实左右文。
    variant: &'static str,
    left: &'static str,
    right: &'static str,
    input: &'static str,
    intent: EditIntent,
    gold: &'static str,
    /// 被替换的选区文本(仅选区替换用例非空),**永远不能**出现在右文里。
    replaced: &'static str,
    /// 反事实配对 id;空串表示不参与翻转率。
    pair: &'static str,
}

/// 覆盖四类任务的固定用例集。同一 `pair` 的两条用例左文/输入相同、右文不同。
const CASES: [Case; 12] = [
    Case {
        name: "start-weather",
        task: Task::SentenceStartFill,
        variant: "plain",
        left: "",
        right: "很好",
        input: "tianqi",
        intent: EditIntent::Insert,
        gold: "天气",
        replaced: "",
        pair: "",
    },
    Case {
        name: "start-meeting",
        task: Task::SentenceStartFill,
        variant: "plain",
        left: "",
        right: "吧",
        input: "kaihui",
        intent: EditIntent::Insert,
        gold: "开会",
        replaced: "",
        pair: "",
    },
    Case {
        name: "mid-meeting",
        task: Task::MidSentenceInsert,
        variant: "plain",
        left: "我们",
        right: "了",
        input: "kaihui",
        intent: EditIntent::Insert,
        gold: "开会",
        replaced: "",
        pair: "",
    },
    Case {
        name: "mid-weather",
        task: Task::MidSentenceInsert,
        variant: "plain",
        left: "我们",
        right: "很好",
        input: "tianqi",
        intent: EditIntent::Insert,
        gold: "天气",
        replaced: "",
        pair: "",
    },
    Case {
        name: "replace-weather",
        task: Task::SelectionReplace,
        variant: "plain",
        left: "我们",
        right: "很好",
        input: "tianqi",
        intent: EditIntent::ReplaceSelection,
        gold: "天气",
        replaced: "天启",
        pair: "",
    },
    Case {
        name: "replace-meeting",
        task: Task::SelectionReplace,
        variant: "plain",
        left: "我们",
        right: "吧",
        input: "kaihui",
        intent: EditIntent::ReplaceSelection,
        gold: "开会",
        replaced: "开惠",
        pair: "",
    },
    Case {
        name: "cf-weather-a",
        task: Task::CounterfactualRight,
        variant: "right_a",
        left: "我们",
        right: "很好",
        input: "tianqi",
        intent: EditIntent::Insert,
        gold: "天气",
        replaced: "",
        pair: "cf-weather",
    },
    Case {
        name: "cf-weather-b",
        task: Task::CounterfactualRight,
        variant: "right_b",
        left: "我们",
        right: "元年",
        input: "tianqi",
        intent: EditIntent::Insert,
        gold: "天启",
        replaced: "",
        pair: "cf-weather",
    },
    Case {
        name: "cf-meeting-a",
        task: Task::CounterfactualRight,
        variant: "right_a",
        left: "我们",
        right: "吧",
        input: "kaihui",
        intent: EditIntent::Insert,
        gold: "开会",
        replaced: "",
        pair: "cf-meeting",
    },
    Case {
        name: "cf-meeting-b",
        task: Task::CounterfactualRight,
        variant: "right_b",
        left: "我们",
        right: "的创意",
        input: "kaihui",
        intent: EditIntent::Insert,
        gold: "开慧",
        replaced: "",
        pair: "cf-meeting",
    },
    // 这两条是句中插入的语言切换/同音对照,不再伪装成没有配对的
    // counterfactual_right;反事实桶只允许真实成对样本进入。
    Case {
        name: "homophone-meeting",
        task: Task::MidSentenceInsert,
        variant: "homophone",
        left: "我们",
        right: "的创意",
        input: "kaihui",
        intent: EditIntent::Insert,
        gold: "开慧",
        replaced: "",
        pair: "",
    },
    Case {
        name: "switch-meeting",
        task: Task::MidSentenceInsert,
        variant: "language_switch",
        left: "我们",
        right: "meeting is on monday",
        input: "kaihui",
        intent: EditIntent::Insert,
        gold: "开会",
        replaced: "",
        pair: "",
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Arm {
    Baseline,
    ArContinuation,
    Bidirectional,
}

impl Arm {
    const ALL: [Self; 3] = [Self::Baseline, Self::ArContinuation, Self::Bidirectional];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::ArContinuation => "ar_continuation",
            Self::Bidirectional => "bidirectional",
        }
    }
}

/// 一批证据实际带了哪些分项,用来证明双向分没有冒充 AR。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct EvidenceShape {
    ar_logp: usize,
    bidirectional_logit: usize,
    intent_logits: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    case: String,
    task: Task,
    variant: String,
    gold: String,
    top1: Option<String>,
    correct: bool,
    /// 被替换选区文本是否误入右文(结构性硬门禁,必须恒为 false)。
    replaced_in_right: bool,
    latency_us: u64,
    batch_validated: bool,
    applied: bool,
    pool_signature: u64,
    evidence: EvidenceShape,
    /// 反事实配对 id;空串表示不参与翻转率。
    pair: String,
    /// 发布前原始候选池条数。
    pool_size: usize,
    /// 准入计划条数;AR 与双向臂共用同一份名单。
    admitted_count: usize,
    /// 评分批次实际返回条数。
    scored_count: usize,
    /// gold 是否在原始候选池内。
    gold_in_pool: bool,
    /// gold 是否进入准入名单。
    gold_admitted: bool,
    /// 批次完成度:`Some("Complete")` 才允许融合树执行。
    completion_status: Option<String>,
    /// 融合决策的稳定原因标签,如 `applied` / `batch_incomplete` / `no_model`。
    fusion_decision: Option<String>,
    /// 融合树是否真的参与了排序。
    tree_applied: bool,
    /// 没有应用融合时的明确原因。
    fallback_reason: Option<String>,
    /// 发布器之前的第一名。
    pre_publish_top1: Option<String>,
    /// 发布之后屏幕上的第一名。
    published_top1: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct BucketStats {
    total: usize,
    top1: usize,
}

impl BucketStats {
    fn rate(self) -> f64 {
        ratio(self.top1, self.total)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct LatencyStats {
    mean_us: u64,
    p50_us: u64,
    p95_us: u64,
    max_us: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CounterfactualStats {
    pairs: usize,
    flips: usize,
    context_correct: usize,
}

impl CounterfactualStats {
    fn flip_rate(self) -> f64 {
        ratio(self.flips, self.pairs)
    }

    fn context_accuracy(self) -> f64 {
        ratio(self.context_correct, self.pairs)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ArmReport {
    arm: Arm,
    outcomes: Vec<Outcome>,
    /// 本臂是否配置了融合树;`false` 时基线/裸模型不要求树执行。
    fusion_configured: bool,
}

impl ArmReport {
    fn bucket(&self, task: Task) -> BucketStats {
        let rows: Vec<&Outcome> = self
            .outcomes
            .iter()
            .filter(|row| row.task == task)
            .collect();
        BucketStats {
            total: rows.len(),
            top1: rows.iter().filter(|row| row.correct).count(),
        }
    }

    fn overall_top1(&self) -> usize {
        self.outcomes.iter().filter(|row| row.correct).count()
    }

    fn complete_batches(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|row| row.completion_status.as_deref() == Some("Complete"))
            .count()
    }

    fn tree_applied_count(&self) -> usize {
        self.outcomes.iter().filter(|row| row.tree_applied).count()
    }

    fn fallback_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|row| row.fallback_reason.is_some())
            .count()
    }

    fn gold_in_pool_count(&self) -> usize {
        self.outcomes.iter().filter(|row| row.gold_in_pool).count()
    }

    fn gold_admitted_count(&self) -> usize {
        self.outcomes.iter().filter(|row| row.gold_admitted).count()
    }

    fn fusion_execution_rate(&self) -> f64 {
        ratio(self.tree_applied_count(), self.outcomes.len())
    }

    fn timeout_rate(&self, deadline_us: u64) -> f64 {
        ratio(
            self.outcomes
                .iter()
                .filter(|row| row.latency_us > deadline_us)
                .count(),
            self.outcomes.len(),
        )
    }

    fn latency(&self) -> LatencyStats {
        let mut values: Vec<u64> = self.outcomes.iter().map(|row| row.latency_us).collect();
        values.sort_unstable();
        LatencyStats {
            mean_us: mean(&values),
            p50_us: percentile(&values, 50),
            p95_us: percentile(&values, 95),
            max_us: values.last().copied().unwrap_or(0),
        }
    }

    fn counterfactual(&self) -> CounterfactualStats {
        let mut groups: BTreeMap<&str, Vec<&Outcome>> = BTreeMap::new();
        for outcome in &self.outcomes {
            if !outcome.pair.is_empty() {
                groups.entry(&outcome.pair).or_default().push(outcome);
            }
        }
        let mut stats = CounterfactualStats::default();
        for members in groups.values() {
            if members.len() != 2 {
                continue;
            }
            stats.pairs += 1;
            if members[0].top1 != members[1].top1 {
                stats.flips += 1;
            }
            if members[0].correct && members[1].correct {
                stats.context_correct += 1;
            }
        }
        stats
    }

    fn evidence(&self) -> EvidenceShape {
        self.outcomes
            .iter()
            .fold(EvidenceShape::default(), |mut total, row| {
                total.ar_logp += row.evidence.ar_logp;
                total.bidirectional_logit += row.evidence.bidirectional_logit;
                total.intent_logits += row.evidence.intent_logits;
                total
            })
    }
}

/// 门禁输入。单独成结构,方便用真值表测试「只差一条也必须拒绝」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GateInputs {
    ar_top1: usize,
    bidirectional_top1: usize,
    ar_context_correct: usize,
    bidirectional_context_correct: usize,
    ar_p95_us: u64,
    bidirectional_p95_us: u64,
    /// 每个任务双向 Top1 都不低于 AR。
    bucket_no_regression: bool,
    /// 选区替换:零泄漏、零意图错、零未落地。
    replacement_zero_misread: bool,
    personal_memory_dependencies: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gate {
    latency_within_budget: bool,
    significant_gain: bool,
    replacement_zero_misread: bool,
    personal_memory_dependencies: usize,
    passed: bool,
}

impl Gate {
    fn evaluate(input: GateInputs) -> Self {
        let latency_within_budget = input.ar_p95_us <= u64::from(DEADLINE_US)
            && input.bidirectional_p95_us <= u64::from(DEADLINE_US);
        let top1_gain = input.bidirectional_top1 > input.ar_top1;
        let counterfactual_gain = input.bidirectional_context_correct > input.ar_context_correct;
        let significant_gain = top1_gain && counterfactual_gain && input.bucket_no_regression;
        let replacement_zero_misread = input.replacement_zero_misread;
        let personal_memory_dependencies = input.personal_memory_dependencies;
        Self {
            latency_within_budget,
            significant_gain,
            replacement_zero_misread,
            personal_memory_dependencies,
            passed: latency_within_budget
                && significant_gain
                && replacement_zero_misread
                && personal_memory_dependencies == 0,
        }
    }
}

/// 生产替换门禁的输入。与严格同预算 [`Gate`] 分开记录:候选模型只对自己的
/// P95 负责,旧 AR 是否超时单独作为质量上限报告,不能反过来否决更快的模型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProductionGateInputs {
    ar_p95_us: u64,
    bidirectional_p95_us: u64,
    replacement_zero_leakage: bool,
    replacement_no_regression: bool,
    top1_gain: bool,
    counterfactual_gain: bool,
    bucket_no_regression: bool,
    fusion_configured: bool,
    fusion_executed: bool,
    personal_memory_dependencies: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProductionReplacementGate {
    candidate_latency_within_budget: bool,
    replacement_zero_leakage: bool,
    replacement_no_regression: bool,
    top1_gain: bool,
    counterfactual_gain: bool,
    bucket_no_regression: bool,
    fusion_executed_when_configured: bool,
    personal_memory_dependencies: usize,
    passed: bool,
}

impl ProductionReplacementGate {
    fn evaluate(input: ProductionGateInputs) -> Self {
        let candidate_latency_within_budget = input.bidirectional_p95_us <= u64::from(DEADLINE_US);
        let fusion_executed_when_configured = !input.fusion_configured || input.fusion_executed;
        let personal_memory_dependencies = input.personal_memory_dependencies;
        Self {
            candidate_latency_within_budget,
            replacement_zero_leakage: input.replacement_zero_leakage,
            replacement_no_regression: input.replacement_no_regression,
            top1_gain: input.top1_gain,
            counterfactual_gain: input.counterfactual_gain,
            bucket_no_regression: input.bucket_no_regression,
            fusion_executed_when_configured,
            personal_memory_dependencies,
            passed: candidate_latency_within_budget
                && input.replacement_zero_leakage
                && input.replacement_no_regression
                && input.top1_gain
                && input.counterfactual_gain
                && input.bucket_no_regression
                && fusion_executed_when_configured
                && personal_memory_dependencies == 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AssetRecord {
    role: &'static str,
    path: String,
    sha256: String,
    bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct Report {
    /// `fixture` 是自包含合成夹具,`real` 是命令行给的真实资产。
    mode: &'static str,
    cases: usize,
    /// 实际用到的资产来源。真实模式里是命令行路径,个人记忆标记不得出现。
    assets: Vec<String>,
    /// 每份真实资产的路径、大小与 SHA-256;夹具模式为空。
    asset_manifest: Vec<AssetRecord>,
    arms: Vec<ArmReport>,
    unified_pools: bool,
    gate_inputs: GateInputs,
    gate: Gate,
    production_gate_inputs: ProductionGateInputs,
    production_gate: ProductionReplacementGate,
}

impl Report {
    fn arm(&self, arm: Arm) -> &ArmReport {
        self.arms
            .iter()
            .find(|report| report.arm == arm)
            .expect("every arm is evaluated")
    }

    fn top1_delta(&self) -> i64 {
        self.arm(Arm::Bidirectional).overall_top1() as i64
            - self.arm(Arm::ArContinuation).overall_top1() as i64
    }

    fn counterfactual_delta(&self) -> i64 {
        let bidirectional = self
            .arm(Arm::Bidirectional)
            .counterfactual()
            .context_correct as i64;
        let ar = self
            .arm(Arm::ArContinuation)
            .counterfactual()
            .context_correct as i64;
        bidirectional - ar
    }
}

fn ratio(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 / total as f64
    }
}

fn mean(values: &[u64]) -> u64 {
    if values.is_empty() {
        0
    } else {
        values.iter().sum::<u64>() / values.len() as u64
    }
}

/// 最近秩分位数。空集为 0,`percent` 在 `1..=100`。
fn percentile(sorted: &[u64], percent: u32) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (sorted.len() * percent as usize).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

fn budget() -> ScoreBudget {
    ScoreBudget {
        max_candidates: 32,
        // 与生产准入上限对齐。真正保证批次完整的是先准入:交给模型的名单
        // 已经不超过候选/Trie 预算,评分器不再二次截断成 PartialBudget。
        max_trie_nodes: 512,
        remaining_us: DEADLINE_US,
        allow_right_context: true,
        max_right_candidates: Some(8),
        max_right_tokens: Some(16),
    }
}

fn context_for(case: &Case) -> SurroundingContext {
    SurroundingContext::with_right(case.left, case.right).with_edit_intent(case.intent)
}

/// 用例校验共用的字段。夹具用例与 `--cases` 表解析出来的用例走同一份规则。
struct CaseFacts<'a> {
    name: &'a str,
    task: Task,
    left: &'a str,
    right: &'a str,
    intent: EditIntent,
    replaced: &'a str,
}

fn validate_facts(case: CaseFacts<'_>) -> Result<(), String> {
    match case.task {
        Task::SentenceStartFill => {
            if !case.left.is_empty() || case.right.is_empty() || case.intent != EditIntent::Insert {
                return Err(format!("{}:句首补词需要空左文与非空右文", case.name));
            }
        }
        Task::MidSentenceInsert => {
            if case.left.is_empty() || case.right.is_empty() || case.intent != EditIntent::Insert {
                return Err(format!("{}:句中插入需要双侧正文", case.name));
            }
        }
        Task::SelectionReplace => {
            if case.intent != EditIntent::ReplaceSelection || case.replaced.is_empty() {
                return Err(format!("{}:选区替换意图或选区文本缺失", case.name));
            }
            if case.right.contains(case.replaced) {
                return Err(format!(
                    "{}:被替换选区 {:?} 出现在右文 {:?}",
                    case.name, case.replaced, case.right
                ));
            }
        }
        Task::CounterfactualRight => {
            if case.right.is_empty() {
                return Err(format!("{}:反事实用例必须有右文", case.name));
            }
        }
    }
    Ok(())
}

fn validate_case(case: &Case) -> Result<(), String> {
    validate_facts(CaseFacts {
        name: case.name,
        task: case.task,
        left: case.left,
        right: case.right,
        intent: case.intent,
        replaced: case.replaced,
    })
}

fn validate_cases() -> Result<(), String> {
    if CASES.len() < Task::ALL.len() {
        return Err("用例数量少于任务数".to_owned());
    }
    for task in Task::ALL {
        if !CASES.iter().any(|case| case.task == task) {
            return Err(format!("缺少任务 {}", task.as_str()));
        }
    }
    let mut pairs: BTreeMap<&'static str, Vec<&Case>> = BTreeMap::new();
    for case in &CASES {
        validate_case(case)?;
        if case.task == Task::CounterfactualRight {
            if case.pair.is_empty() {
                return Err(format!("{}:反事实用例必须有配对 id", case.name));
            }
            pairs.entry(case.pair).or_default().push(case);
        }
    }
    for (pair, members) in pairs {
        if members.len() != 2 {
            return Err(format!("{pair}:反事实组必须恰好两条"));
        }
        let (first, second) = (members[0], members[1]);
        if first.left != second.left || first.input != second.input {
            return Err(format!("{pair}:左文与输入必须相同"));
        }
        if first.intent != second.intent {
            return Err(format!("{pair}:编辑意图必须相同"));
        }
        if first.right == second.right {
            return Err(format!("{pair}:右文必须不同"));
        }
        if first.gold == second.gold {
            return Err(format!("{pair}:gold 必须不同"));
        }
    }
    Ok(())
}

fn signature(pool: &lueying_ranking::CandidatePool) -> u64 {
    let mut bytes = Vec::new();
    for candidate in pool.iter() {
        bytes.extend_from_slice(&candidate.id.0.to_le_bytes());
        bytes.extend_from_slice(candidate.text.as_bytes());
        bytes.push(0xFF);
    }
    fnv1a64(&bytes)
}

/// 先准入、再构造评分请求。返回给模型看的候选名单来自同一份
/// [`AdmissionPlan`],所以 AR 与双向臂只差能力声明,不会各自截断出不同名单。
struct PreparedScoreRequest {
    request: ScoreRequest,
    plan: AdmissionPlan,
    budget: ScoreBudget,
}

/// 用同一帧的预算与基础分先做准入,再把准入名单映射成评分候选。
fn score_request(
    frame: &lueying_core::PendingRankingFrame,
    capabilities: ModelCapabilities,
) -> PreparedScoreRequest {
    let admission_budget = budget();
    let plan = admit_candidates(&frame.pool, &frame.base_scores, &admission_budget);
    let request = score_request_with_plan(frame, &plan, capabilities, &admission_budget);
    PreparedScoreRequest {
        request,
        plan,
        budget: admission_budget,
    }
}

/// 按给定准入计划构造请求。两条臂共享计划时走这里,不重新准入。
fn score_request_with_plan(
    frame: &lueying_core::PendingRankingFrame,
    plan: &AdmissionPlan,
    capabilities: ModelCapabilities,
    admission_budget: &ScoreBudget,
) -> ScoreRequest {
    let candidates: Vec<ScoreCandidate> = plan
        .ids()
        .filter_map(|id| {
            let candidate = frame.pool.get(id)?;
            Some(ScoreCandidate {
                id,
                text: candidate.text.clone(),
                // 与 rank_eval 同一份语义:词典可信读音与人工置顶事实。
                is_trusted: candidate.dictionary.trusted_reading,
                is_locked: candidate.personal.pinned,
            })
        })
        .collect();
    let mut request = ScoreRequest::new(frame.identity, frame.context.clone(), candidates)
        .with_edit_intent(frame.context.edit_intent)
        .with_input_raw(frame.input_frame.raw.as_str())
        .with_budget(*admission_budget);
    request.capabilities = capabilities;
    request
}

fn ar_capabilities() -> ModelCapabilities {
    ModelCapabilities {
        supports_right_context: true,
        supports_bidirectional: false,
        supports_intent: false,
    }
}

fn shape_of(batch: &lueying_ranking::ScoreBatch) -> EvidenceShape {
    batch
        .scores
        .iter()
        .fold(EvidenceShape::default(), |mut shape, (_, evidence)| {
            if evidence.candidate_logp_sum.is_some() {
                shape.ar_logp += 1;
            }
            if evidence.bidirectional_logit.is_some() {
                shape.bidirectional_logit += 1;
            }
            if evidence.intent_logits.is_some() {
                shape.intent_logits += 1;
            }
            shape
        })
}

struct Scorers {
    ar: NeuralScorer,
    bidirectional: BidirectionalScorer,
    fusion_ar: RankFusion,
    fusion_bidirectional: RankFusion,
}

impl Scorers {
    fn new() -> Self {
        let ar_model = Arc::new(SentenceModel::deterministic(ALPHABET.chars()));
        let bidirectional_model = Arc::new(
            BidirectionalModel::decode(BIDIRECTIONAL_FIXTURE)
                .expect("离线导出的 tiny_bidirectional.bin 必须可解码"),
        );
        // 独立双向校准器:与 AR 校准器完全分离,只解释 bidirectional_logit。
        let bidirectional_calibrator =
            Calibrator::temperature(BIDIRECTIONAL_TEMPERATURE).expect("温度必须为有限正数");
        Self {
            ar: NeuralScorer::new(ar_model, 1),
            bidirectional: BidirectionalScorer::new(bidirectional_model, 1),
            fusion_ar: RankFusion::baseline(),
            fusion_bidirectional: RankFusion::baseline()
                .with_bidirectional_calibrator(bidirectional_calibrator),
        }
    }
}

fn completion_label(status: CompletionStatus) -> &'static str {
    match status {
        CompletionStatus::Complete => "Complete",
        CompletionStatus::PartialBudget => "PartialBudget",
        CompletionStatus::TimedOut => "TimedOut",
        CompletionStatus::Skipped => "Skipped",
        CompletionStatus::Unavailable => "Unavailable",
    }
}

fn run_arm(arm: Arm, dict: &Arc<Dictionary>, scorers: &mut Scorers) -> Result<ArmReport, String> {
    let mut outcomes = Vec::with_capacity(CASES.len());
    for case in &CASES {
        let mut engine = Engine::new(Arc::clone(dict), Config::default());
        engine.set_surrounding_context(context_for(case));
        typing::type_input(&mut engine, case.input);
        let Some(frame) = engine.prepare_ranking_frame() else {
            return Err(format!("{}:{} 没有生成评分帧", arm.as_str(), case.name));
        };
        let pool_size = frame.pool.len();
        let pool_signature = signature(&frame.pool);
        let gold_in_pool = frame
            .pool
            .iter()
            .any(|candidate| candidate.text == case.gold);
        let prepared_ar = score_request(&frame, ar_capabilities());
        let admitted_count = prepared_ar.plan.len();
        let gold_admitted = prepared_ar.plan.ids().any(|id| {
            frame
                .pool
                .get(id)
                .is_some_and(|candidate| candidate.text == case.gold)
        });
        let request_bidirectional = score_request_with_plan(
            &frame,
            &prepared_ar.plan,
            BidirectionalScorer::capabilities(),
            &prepared_ar.budget,
        );

        // 三条臂都从同一个已准备帧进入唯一发布器。基线使用空批次 + 无模型
        // 融合器,与模型臂的回退分支共享同一套发布顺序;不再用另一次
        // `bench_recompute()` 重算候选,避免两套入口产生不同首名。
        let started = Instant::now();
        let (batch_validated, evidence, batch_meta, apply_report) = match arm {
            Arm::Baseline => {
                let report =
                    engine.apply_score_batch_with_report(frame, None, &RankFusion::baseline());
                (true, EvidenceShape::default(), None, report)
            }
            Arm::ArContinuation => {
                let batch = scorers.ar.score_request(&prepared_ar.request);
                let validated = batch.validate(&frame.identity, &frame.pool).is_ok();
                let evidence = shape_of(&batch);
                let meta = (
                    batch.scores.len(),
                    completion_label(batch.completion_status),
                );
                let report =
                    engine.apply_score_batch_with_report(frame, Some(&batch), &scorers.fusion_ar);
                (validated, evidence, Some(meta), report)
            }
            Arm::Bidirectional => {
                let batch = scorers.bidirectional.score_request(&request_bidirectional);
                let validated = batch.validate(&frame.identity, &frame.pool).is_ok();
                let evidence = shape_of(&batch);
                let meta = (
                    batch.scores.len(),
                    completion_label(batch.completion_status),
                );
                let report = engine.apply_score_batch_with_report(
                    frame,
                    Some(&batch),
                    &scorers.fusion_bidirectional,
                );
                (validated, evidence, Some(meta), report)
            }
        };
        let latency_us = started.elapsed().as_micros() as u64;
        let (scored_count, completion_status) = batch_meta
            .map(|(scored, status)| (scored, Some(status.to_owned())))
            .unwrap_or((0, None));
        let top1 = engine.candidates().first().cloned();
        outcomes.push(Outcome {
            case: case.name.to_owned(),
            task: case.task,
            variant: case.variant.to_owned(),
            gold: case.gold.to_owned(),
            correct: top1.as_deref() == Some(case.gold),
            top1,
            replaced_in_right: !case.replaced.is_empty() && case.right.contains(case.replaced),
            latency_us,
            batch_validated,
            applied: apply_report.applied,
            pool_signature,
            evidence,
            pair: case.pair.to_owned(),
            pool_size,
            admitted_count,
            scored_count,
            gold_in_pool,
            gold_admitted,
            completion_status,
            fusion_decision: apply_report
                .fusion_decision
                .as_ref()
                .map(FusionDecision::reason_label)
                .map(str::to_owned)
                .or_else(|| {
                    (apply_report.fallback_reason.as_deref()
                        == Some("deterministic_no_fusion_model"))
                    .then(|| "no_model".to_owned())
                }),
            tree_applied: apply_report.tree_applied,
            fallback_reason: apply_report.fallback_reason,
            pre_publish_top1: apply_report.pre_publish_top1,
            published_top1: apply_report.published_top1,
        });
    }
    let fusion_configured = match arm {
        Arm::Baseline => false,
        Arm::ArContinuation => scorers.fusion_ar.has_model(),
        Arm::Bidirectional => scorers.fusion_bidirectional.has_model(),
    };
    Ok(ArmReport {
        arm,
        outcomes,
        fusion_configured,
    })
}

/// 真实资产评测的一轮:与夹具模式同样的候选池、预算与落地点,只是词典、AR
/// 模型与双向模型都来自 `--dict` / `--ar-model` / `--bidir-model`。
fn run_arm_real(
    arm: Arm,
    dict: &Arc<Dictionary>,
    gram: Option<&Arc<Gram>>,
    cases: &[EvalCase],
    scorers: &mut RealScorers,
) -> Result<ArmReport, String> {
    let mut outcomes = Vec::with_capacity(cases.len());
    for case in cases {
        let mut engine = Engine::new(Arc::clone(dict), Config::default());
        if let Some(gram) = gram {
            engine = engine.with_gram(Arc::clone(gram));
        }
        engine.set_surrounding_context(case.context());
        typing::type_input(&mut engine, &case.input);
        let Some(frame) = engine.prepare_ranking_frame() else {
            return Err(format!("{}:{} 没有生成评分帧", arm.as_str(), case.name));
        };
        let pool_size = frame.pool.len();
        let pool_signature = signature(&frame.pool);
        let gold_in_pool = frame
            .pool
            .iter()
            .any(|candidate| candidate.text == case.gold);
        let prepared_ar = score_request(&frame, ar_capabilities());
        let admitted_count = prepared_ar.plan.len();
        let gold_admitted = prepared_ar.plan.ids().any(|id| {
            frame
                .pool
                .get(id)
                .is_some_and(|candidate| candidate.text == case.gold)
        });
        let request_bidirectional = score_request_with_plan(
            &frame,
            &prepared_ar.plan,
            BidirectionalTransformerScorer::capabilities(),
            &prepared_ar.budget,
        );

        // 与夹具模式相同:三条臂共享同一个准备帧和唯一发布器,基线不再另走
        // `bench_recompute()` 的第二次重算。
        let started = Instant::now();
        let (batch_validated, evidence, batch_meta, apply_report) = match arm {
            Arm::Baseline => {
                let report =
                    engine.apply_score_batch_with_report(frame, None, &RankFusion::baseline());
                (true, EvidenceShape::default(), None, report)
            }
            Arm::ArContinuation => {
                let batch = scorers.ar.score_request(&prepared_ar.request);
                let validated = batch.validate(&frame.identity, &frame.pool).is_ok();
                let evidence = shape_of(&batch);
                let meta = (
                    batch.scores.len(),
                    completion_label(batch.completion_status),
                );
                let report =
                    engine.apply_score_batch_with_report(frame, Some(&batch), &scorers.fusion_ar);
                (validated, evidence, Some(meta), report)
            }
            Arm::Bidirectional => {
                let batch = scorers.bidirectional.score_request(&request_bidirectional);
                let validated = batch.validate(&frame.identity, &frame.pool).is_ok();
                let evidence = shape_of(&batch);
                let meta = (
                    batch.scores.len(),
                    completion_label(batch.completion_status),
                );
                let report = engine.apply_score_batch_with_report(
                    frame,
                    Some(&batch),
                    &scorers.fusion_bidirectional,
                );
                (validated, evidence, Some(meta), report)
            }
        };
        let latency_us = started.elapsed().as_micros() as u64;
        let (scored_count, completion_status) = batch_meta
            .map(|(scored, status)| (scored, Some(status.to_owned())))
            .unwrap_or((0, None));
        let top1 = engine.candidates().first().cloned();
        outcomes.push(Outcome {
            case: case.name.clone(),
            task: case.task,
            variant: case.variant.clone(),
            gold: case.gold.clone(),
            correct: top1.as_deref() == Some(case.gold.as_str()),
            top1,
            replaced_in_right: !case.replaced.is_empty() && case.right.contains(&case.replaced),
            latency_us,
            batch_validated,
            applied: apply_report.applied,
            pool_signature,
            evidence,
            pair: case.pair.clone(),
            pool_size,
            admitted_count,
            scored_count,
            gold_in_pool,
            gold_admitted,
            completion_status,
            fusion_decision: apply_report
                .fusion_decision
                .as_ref()
                .map(FusionDecision::reason_label)
                .map(str::to_owned)
                .or_else(|| {
                    (apply_report.fallback_reason.as_deref()
                        == Some("deterministic_no_fusion_model"))
                    .then(|| "no_model".to_owned())
                }),
            tree_applied: apply_report.tree_applied,
            fallback_reason: apply_report.fallback_reason,
            pre_publish_top1: apply_report.pre_publish_top1,
            published_top1: apply_report.published_top1,
        });
    }
    let fusion_configured = match arm {
        Arm::Baseline => false,
        Arm::ArContinuation => scorers.fusion_ar.has_model(),
        Arm::Bidirectional => scorers.fusion_bidirectional.has_model(),
    };
    Ok(ArmReport {
        arm,
        outcomes,
        fusion_configured,
    })
}

/// 个人记忆来源计数:资产声明里出现任何个人记忆标记都算一条依赖。
fn personal_memory_dependency_count(sources: &[impl AsRef<str>]) -> usize {
    const MARKERS: [&str; 7] = [
        "user.tsv",
        "memory/",
        "memory\\",
        "snapshots",
        "tombstones",
        "%localappdata%",
        "lueying_memory_dir",
    ];
    sources
        .iter()
        .filter(|source| {
            let lowered = source.as_ref().to_ascii_lowercase();
            MARKERS.iter().any(|marker| lowered.contains(marker))
        })
        .count()
}

/// 三条臂的公共校验与门禁判定。夹具模式与真实资产模式只看这一个入口,
/// 所以两种模式的报告形状与门禁口径完全一致。
fn report_from_arms(
    cases: usize,
    arms: Vec<ArmReport>,
    assets: Vec<String>,
    asset_manifest: Vec<AssetRecord>,
    mode: &'static str,
) -> Result<Report, String> {
    // 三条臂必须看到逐条相同的候选池。
    let unified_pools = {
        let baseline = &arms[0];
        arms.iter().skip(1).all(|arm| {
            arm.outcomes
                .iter()
                .zip(&baseline.outcomes)
                .all(|(a, b)| a.pool_signature == b.pool_signature)
        })
    };

    // 硬门禁:批次必须真的通过校验并落地;双向批次绝不冒充 AR 对数概率。
    for arm in &arms {
        for outcome in &arm.outcomes {
            if !outcome.applied || !outcome.batch_validated {
                return Err(format!(
                    "{}:{} 批次未通过校验或未落地",
                    arm.arm.as_str(),
                    outcome.case
                ));
            }
        }
    }
    if arms
        .iter()
        .find(|arm| arm.arm == Arm::Bidirectional)
        .is_some_and(|arm| arm.evidence().ar_logp != 0)
    {
        return Err("双向批次出现 AR 对数概率字段".to_owned());
    }

    let ar = arms
        .iter()
        .find(|arm| arm.arm == Arm::ArContinuation)
        .ok_or("缺少 AR 臂")?;
    let bidirectional = arms
        .iter()
        .find(|arm| arm.arm == Arm::Bidirectional)
        .ok_or("缺少双向臂")?;
    let bucket_no_regression = Task::ALL
        .into_iter()
        .all(|task| bidirectional.bucket(task).top1 >= ar.bucket(task).top1);
    let replacement_rows: Vec<&Outcome> = bidirectional
        .outcomes
        .iter()
        .filter(|row| row.task == Task::SelectionReplace)
        .collect();
    let replacement_zero_misread = !replacement_rows.is_empty()
        && replacement_rows
            .iter()
            .all(|row| !row.replaced_in_right && row.correct && row.batch_validated && row.applied);
    let replacement_zero_leakage = !replacement_rows.is_empty()
        && replacement_rows
            .iter()
            .all(|row| !row.replaced_in_right && row.batch_validated && row.applied);
    let replacement_no_regression =
        bidirectional.bucket(Task::SelectionReplace).top1 >= ar.bucket(Task::SelectionReplace).top1;
    let ar_counterfactual = ar.counterfactual();
    let bidirectional_counterfactual = bidirectional.counterfactual();
    let top1_gain = bidirectional.overall_top1() > ar.overall_top1();
    let counterfactual_gain = bidirectional_counterfactual.pairs > 0
        && bidirectional_counterfactual.context_correct > ar_counterfactual.context_correct;
    let fusion_configured = arms.iter().any(|arm| arm.fusion_configured);
    let fusion_executed = arms
        .iter()
        .filter(|arm| arm.fusion_configured)
        .all(|arm| arm.tree_applied_count() == arm.outcomes.len());
    let personal_memory_dependencies = personal_memory_dependency_count(&assets);
    let gate_inputs = GateInputs {
        ar_top1: ar.overall_top1(),
        bidirectional_top1: bidirectional.overall_top1(),
        ar_context_correct: ar_counterfactual.context_correct,
        bidirectional_context_correct: bidirectional_counterfactual.context_correct,
        ar_p95_us: ar.latency().p95_us,
        bidirectional_p95_us: bidirectional.latency().p95_us,
        bucket_no_regression,
        replacement_zero_misread,
        personal_memory_dependencies,
    };
    let production_gate_inputs = ProductionGateInputs {
        ar_p95_us: ar.latency().p95_us,
        bidirectional_p95_us: bidirectional.latency().p95_us,
        replacement_zero_leakage,
        replacement_no_regression,
        top1_gain,
        counterfactual_gain,
        bucket_no_regression,
        fusion_configured,
        fusion_executed,
        personal_memory_dependencies,
    };
    Ok(Report {
        mode,
        cases,
        assets,
        asset_manifest,
        arms,
        unified_pools,
        gate: Gate::evaluate(gate_inputs),
        gate_inputs,
        production_gate: ProductionReplacementGate::evaluate(production_gate_inputs),
        production_gate_inputs,
    })
}

fn evaluate() -> Result<Report, String> {
    validate_cases()?;
    let (dict, bad) = Dictionary::from_text(FIXTURE_DICT);
    if bad != 0 {
        return Err(format!("合成词典有 {bad} 条坏行"));
    }
    let dict = Arc::new(dict);
    let mut scorers = Scorers::new();
    let arms = Arm::ALL
        .into_iter()
        .map(|arm| run_arm(arm, &dict, &mut scorers))
        .collect::<Result<Vec<_>, _>>()?;
    report_from_arms(
        CASES.len(),
        arms,
        ASSET_SOURCES.iter().map(|s| (*s).to_owned()).collect(),
        Vec::new(),
        "fixture",
    )
}

/// 真实资产路径。全部由命令行显式给出,不探测任何默认目录。
#[derive(Clone, Debug)]
struct RealAssets {
    dictionary: PathBuf,
    gram: Option<PathBuf>,
    ar_model: PathBuf,
    bidirectional_model: PathBuf,
    cases: Option<PathBuf>,
    calibrator: Option<PathBuf>,
    bidir_calibrator: Option<PathBuf>,
    fusion_model: Option<PathBuf>,
    fusion_ar: Option<PathBuf>,
    fusion_bidir: Option<PathBuf>,
    ar_calibrator: Option<PathBuf>,
}

/// 命令行取值:旗标后面那一个参数。
fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

/// 真实资产模式只在显式传入 `--bidir-model` 时启用。
///
/// 双向模型必须是本运行时的 Safetensors 格式;AR 侧必须是现网
/// `rerank-unified.safetensors`,这样两边看到的是同一份候选池与同一套预算。
fn real_assets(args: &[String]) -> Result<Option<RealAssets>, String> {
    let Some(bidirectional_model) = value_of(args, "--bidir-model") else {
        // 只给了一半旗标时宁可报错,不要静默退回夹具模式。
        const REAL_FLAGS: [&str; 10] = [
            "--dict",
            "--gram",
            "--ar-model",
            "--cases",
            "--calibrator",
            "--bidir-calibrator",
            "--fusion-model",
            "--fusion-ar",
            "--fusion-bidir",
            "--ar-calibrator",
        ];
        if args.iter().any(|arg| REAL_FLAGS.contains(&arg.as_str())) {
            return Err(
                "真实资产模式需要 --bidir-model <rerank-bidirectional-v1.safetensors>".to_owned(),
            );
        }
        return Ok(None);
    };
    let dictionary = value_of(args, "--dict")
        .ok_or("--bidir-model 需要同时提供 --dict 主词典(真实 PK 必须用真实词典)")?;
    let ar_model = value_of(args, "--ar-model")
        .ok_or("--bidir-model 需要同时提供 --ar-model 现网 AR 模型(rerank-unified.safetensors)")?;
    let calibrator = value_of(args, "--calibrator").map(PathBuf::from);
    let bidir_calibrator = value_of(args, "--bidir-calibrator").map(PathBuf::from);
    if let (Some(primary), Some(alias)) = (&calibrator, &bidir_calibrator)
        && primary != alias
    {
        return Err("--calibrator 与 --bidir-calibrator 是同义选项,不能指向不同文件".to_owned());
    }
    let fusion_model = value_of(args, "--fusion-model").map(PathBuf::from);
    let fusion_ar = value_of(args, "--fusion-ar").map(PathBuf::from);
    let fusion_bidir = value_of(args, "--fusion-bidir").map(PathBuf::from);
    let ar_calibrator = value_of(args, "--ar-calibrator").map(PathBuf::from);
    if ar_calibrator.is_some() && fusion_model.is_none() && fusion_ar.is_none() {
        return Err(
            "--ar-calibrator 需要同时提供 --fusion-ar 或 --fusion-model rank-fusion-v1.bin"
                .to_owned(),
        );
    }
    Ok(Some(RealAssets {
        dictionary: PathBuf::from(dictionary),
        gram: value_of(args, "--gram").map(PathBuf::from),
        ar_model: PathBuf::from(ar_model),
        bidirectional_model: PathBuf::from(bidirectional_model),
        cases: value_of(args, "--cases").map(PathBuf::from),
        calibrator,
        bidir_calibrator,
        fusion_model,
        fusion_ar,
        fusion_bidir,
        ar_calibrator,
    }))
}

/// 其它子命令复用同一份 `--cases` 解析与配对校验规则。
///
/// 四类任务覆盖由 `edit-eval` 真实资产入口自己检查:小夹具在确实没有
/// 真实反事实配对时,允许导出的表里暂时没有 `counterfactual_right` 行。
pub(crate) fn validate_cases_text(text: &str) -> Result<usize, String> {
    Ok(parse_cases(text)?.len())
}

/// 真实资产模式的用例:与夹具用例同字段,字段拥有所有权以便从 TSV 读入。
#[derive(Clone, Debug)]
struct EvalCase {
    name: String,
    task: Task,
    variant: String,
    left: String,
    right: String,
    input: String,
    intent: EditIntent,
    gold: String,
    replaced: String,
    pair: String,
}

impl From<&Case> for EvalCase {
    fn from(case: &Case) -> Self {
        Self {
            name: case.name.to_owned(),
            task: case.task,
            variant: case.variant.to_owned(),
            left: case.left.to_owned(),
            right: case.right.to_owned(),
            input: case.input.to_owned(),
            intent: case.intent,
            gold: case.gold.to_owned(),
            replaced: case.replaced.to_owned(),
            pair: case.pair.to_owned(),
        }
    }
}

impl EvalCase {
    fn context(&self) -> SurroundingContext {
        SurroundingContext::with_right(self.left.as_str(), self.right.as_str())
            .with_edit_intent(self.intent)
    }

    fn validate(&self) -> Result<(), String> {
        validate_facts(CaseFacts {
            name: &self.name,
            task: self.task,
            left: &self.left,
            right: &self.right,
            intent: self.intent,
            replaced: &self.replaced,
        })
    }
}

fn parse_intent(text: &str) -> Option<EditIntent> {
    match text {
        "continuation" => Some(EditIntent::Continuation),
        "insert" => Some(EditIntent::Insert),
        "replace_selection" | "replace" => Some(EditIntent::ReplaceSelection),
        "local_completion" | "completion" => Some(EditIntent::LocalCompletion),
        _ => None,
    }
}

/// `--cases` 的 TSV:每行 10 列
/// `name task variant left right input intent gold replaced pair`。
///
/// 字段里的制表符就是分隔符,所以空串写作相邻的两个制表符。`#` 开头是注释,
/// 一行 `name<TAB>task...` 的表头会被跳过。任何列数、任务或意图不对都直接报错。
fn parse_cases(text: &str) -> Result<Vec<EvalCase>, String> {
    let mut cases = Vec::new();
    for (line, raw) in text.lines().enumerate() {
        let row = raw.trim_end_matches('\r');
        if row.trim().is_empty() || row.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = row.split('\t').collect();
        if fields.first() == Some(&"name") && fields.get(1) == Some(&"task") {
            continue;
        }
        if fields.len() != 10 {
            return Err(format!(
                "用例第 {} 行需要 10 列,实际 {}",
                line + 1,
                fields.len()
            ));
        }
        let task = Task::ALL
            .into_iter()
            .find(|task| task.as_str() == fields[1])
            .ok_or_else(|| format!("用例第 {} 行:未知任务 {}", line + 1, fields[1]))?;
        let intent = parse_intent(fields[6])
            .ok_or_else(|| format!("用例第 {} 行:未知意图 {}", line + 1, fields[6]))?;
        cases.push(EvalCase {
            name: fields[0].to_owned(),
            task,
            variant: fields[2].to_owned(),
            left: fields[3].to_owned(),
            right: fields[4].to_owned(),
            input: fields[5].to_owned(),
            intent,
            gold: fields[7].to_owned(),
            replaced: fields[8].to_owned(),
            pair: fields[9].to_owned(),
        });
    }
    if cases.is_empty() {
        return Err("用例表为空".to_owned());
    }
    for case in &cases {
        case.validate()?;
    }
    let mut pairs: BTreeMap<&str, Vec<&EvalCase>> = BTreeMap::new();
    for case in &cases {
        if case.task == Task::CounterfactualRight {
            if case.pair.is_empty() {
                return Err(format!("{}:反事实用例必须有非空 pair", case.name));
            }
            pairs.entry(&case.pair).or_default().push(case);
        }
    }
    for (pair, members) in pairs {
        if members.len() != 2 {
            return Err(format!("{pair}:反事实组必须恰好两条"));
        }
        let (first, second) = (members[0], members[1]);
        if first.left != second.left || first.input != second.input {
            return Err(format!("{pair}:左文与输入必须相同"));
        }
        if first.intent != second.intent {
            return Err(format!("{pair}:编辑意图必须相同"));
        }
        if first.right.is_empty() || second.right.is_empty() {
            return Err(format!("{pair}:两条反事实右文都必须非空"));
        }
        if first.right == second.right {
            return Err(format!("{pair}:右文必须不同"));
        }
        if first.gold == second.gold {
            return Err(format!("{pair}:gold 必须不同"));
        }
    }
    Ok(cases)
}

/// 真实资产评分器:左边是现网 AR(`NeuralScorer`),右边是双向 Transformer。
struct RealScorers {
    ar: NeuralScorer,
    bidirectional: BidirectionalTransformerScorer,
    fusion_ar: RankFusion,
    fusion_bidirectional: RankFusion,
}

impl RealScorers {
    fn new(
        ar_model: SentenceModel,
        bidirectional_model: BidirectionalTransformer,
        bidir_calibrator: Calibrator,
        fusion_ar: Option<(TreeEnsemble, Calibrator)>,
        fusion_bidirectional: Option<TreeEnsemble>,
    ) -> Result<Self, String> {
        // 两臂各自装配:AR 用自己的树 + AR 校准器,双向用自己的树 + 独立
        // 双向校准器。显式给了专树就绝不再静默复用另一臂的共享树。
        let fusion_ar = match fusion_ar {
            Some((model, ar_calibrator)) => {
                RankFusion::new(FastRanker::baseline(), Some(model), ar_calibrator)
                    .map_err(|error| format!("构造 AR 融合链失败: {error}"))?
            }
            None => RankFusion::baseline(),
        };
        let fusion_bidirectional = match fusion_bidirectional {
            Some(model) => RankFusion::new(
                FastRanker::baseline(),
                Some(model),
                bidir_calibrator.clone(),
            )
            .map_err(|error| format!("构造双向融合链失败: {error}"))?
            .with_bidirectional_calibrator(bidir_calibrator),
            None => RankFusion::baseline().with_bidirectional_calibrator(bidir_calibrator),
        };
        Ok(Self {
            ar: NeuralScorer::new(Arc::new(ar_model), 1),
            bidirectional: BidirectionalTransformerScorer::new(Arc::new(bidirectional_model), 1),
            fusion_ar,
            fusion_bidirectional,
        })
    }
}

fn digest_bytes(bytes: &[u8]) -> Result<String, String> {
    lueying_ext::manifest::sha256::sha256_reader(bytes)
        .map_err(|error| format!("计算 SHA-256 失败: {error}"))
}

fn digest_file(path: &std::path::Path) -> Result<(String, u64), String> {
    let file = std::fs::File::open(path)
        .map_err(|error| format!("打开资产 {} 失败: {error}", path.display()))?;
    let bytes = file
        .metadata()
        .map_err(|error| format!("读取资产 {} 元信息失败: {error}", path.display()))?
        .len();
    let sha256 = lueying_ext::manifest::sha256::sha256_reader(file)
        .map_err(|error| format!("计算资产 {} 的 SHA-256 失败: {error}", path.display()))?;
    Ok((sha256, bytes))
}

fn push_asset(
    sources: &mut Vec<String>,
    manifest: &mut Vec<AssetRecord>,
    role: &'static str,
    path: &std::path::Path,
    sha256: String,
    bytes: u64,
) {
    sources.push(format!("file:{role}:{} sha256:{sha256}", path.display()));
    manifest.push(AssetRecord {
        role,
        path: path.display().to_string(),
        sha256,
        bytes,
    });
}

fn load_tree(
    sources: &mut Vec<String>,
    manifest: &mut Vec<AssetRecord>,
    role: &'static str,
    path: &std::path::Path,
) -> Result<TreeEnsemble, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("读融合模型 {} 失败: {error}", path.display()))?;
    let sha256 = digest_bytes(&bytes)?;
    push_asset(sources, manifest, role, path, sha256, bytes.len() as u64);
    TreeEnsemble::decode(&bytes)
        .map_err(|error| format!("融合模型 {} 不可用: {error}", path.display()))
}

fn load_calibrator_text(
    path: &std::path::Path,
    label: &str,
) -> Result<(Calibrator, String), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读{label} {} 失败: {error}", path.display()))?;
    let calibrator = Calibrator::decode_text(&text)
        .map_err(|error| format!("{label} {} 不可用: {error}", path.display()))?;
    Ok((calibrator, digest_bytes(text.as_bytes())?))
}

/// 在真实词典 + 真实 AR 模型上做同一条件的 AR vs 双向 Transformer 对比。
///
/// 候选池、12ms 预算、`ScoreBatch::validate` 与 `Engine::apply_score_batch` 落地
/// 全部与夹具模式共用同一份代码,所以两边报告的差异只来自模型本身。
fn evaluate_real(assets: &RealAssets) -> Result<Report, String> {
    let (cases, cases_digest) = match &assets.cases {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("读用例表 {} 失败: {error}", path.display()))?;
            let digest = digest_bytes(text.as_bytes())?;
            (
                parse_cases(&text)?,
                Some((path.clone(), digest, text.len() as u64)),
            )
        }
        None => (CASES.iter().map(EvalCase::from).collect(), None),
    };
    if cases.len() < Task::ALL.len() {
        return Err("用例数量少于任务数".to_owned());
    }
    for task in Task::ALL {
        if !cases.iter().any(|case| case.task == task) {
            return Err(format!("缺少任务 {}", task.as_str()));
        }
    }

    let mut sources = Vec::new();
    let mut manifest = Vec::new();

    let (dictionary_digest, dictionary_bytes) = digest_file(&assets.dictionary)?;
    let (dictionary, bad) = Dictionary::from_path(&assets.dictionary)
        .map_err(|error| format!("读词典 {} 失败: {error}", assets.dictionary.display()))?;
    if dictionary.is_empty() {
        return Err(format!("词典 {} 没有词条", assets.dictionary.display()));
    }
    if bad != 0 {
        return Err(format!("词典有 {bad} 条坏行"));
    }
    let dictionary = Arc::new(dictionary);
    push_asset(
        &mut sources,
        &mut manifest,
        "dictionary",
        &assets.dictionary,
        dictionary_digest,
        dictionary_bytes,
    );

    let (gram, gram_asset) = match &assets.gram {
        Some(path) => {
            let (sha256, bytes) = digest_file(path)?;
            let gram = Gram::open(path)
                .map_err(|error| format!("读搭配表 {} 失败: {error}", path.display()))?;
            (Some(Arc::new(gram)), Some((path.clone(), sha256, bytes)))
        }
        None => (None, None),
    };

    let ar_bytes = std::fs::read(&assets.ar_model)
        .map_err(|error| format!("读 AR 模型 {} 失败: {error}", assets.ar_model.display()))?;
    let ar_sha256 = digest_bytes(&ar_bytes)?;
    let ar_model = SentenceModel::load(&ar_bytes)
        .map_err(|error| format!("AR 模型 {} 不可用: {error}", assets.ar_model.display()))?;
    push_asset(
        &mut sources,
        &mut manifest,
        "ar",
        &assets.ar_model,
        ar_sha256,
        ar_bytes.len() as u64,
    );

    let bidirectional_bytes = std::fs::read(&assets.bidirectional_model).map_err(|error| {
        format!(
            "读双向模型 {} 失败: {error}",
            assets.bidirectional_model.display()
        )
    })?;
    let bidirectional_sha256 = digest_bytes(&bidirectional_bytes)?;
    let bidirectional_model =
        BidirectionalTransformer::load(&bidirectional_bytes).map_err(|error| {
            format!(
                "双向模型 {} 不可用: {error}",
                assets.bidirectional_model.display()
            )
        })?;
    push_asset(
        &mut sources,
        &mut manifest,
        "bidirectional",
        &assets.bidirectional_model,
        bidirectional_sha256,
        bidirectional_bytes.len() as u64,
    );
    if let Some((path, sha256, bytes)) = gram_asset {
        push_asset(&mut sources, &mut manifest, "gram", &path, sha256, bytes);
    }
    if let Some((path, sha256, bytes)) = cases_digest {
        push_asset(&mut sources, &mut manifest, "cases", &path, sha256, bytes);
    }

    if let (Some(primary), Some(alias)) = (&assets.calibrator, &assets.bidir_calibrator)
        && primary != alias
    {
        return Err("--calibrator 与 --bidir-calibrator 是同义选项,不能指向不同文件".to_owned());
    }
    let bidir_calibrator_path = assets
        .calibrator
        .as_ref()
        .or(assets.bidir_calibrator.as_ref());
    let bidir_calibrator = match bidir_calibrator_path {
        Some(path) => {
            let (calibrator, sha256) = load_calibrator_text(path, "校准器")?;
            let bytes = std::fs::read(path)
                .map_err(|error| format!("读校准器 {} 失败: {error}", path.display()))?
                .len() as u64;
            push_asset(
                &mut sources,
                &mut manifest,
                "calibrator",
                path,
                sha256,
                bytes,
            );
            calibrator
        }
        // 没有校准资产时用恒等:双向 logit 的概率解释不变,不伪造温度。
        None => Calibrator::identity(),
    };

    let ar_calibrator = match &assets.ar_calibrator {
        Some(path) => {
            let (calibrator, sha256) = load_calibrator_text(path, "AR 校准器")?;
            let bytes = std::fs::read(path)
                .map_err(|error| format!("读 AR 校准器 {} 失败: {error}", path.display()))?
                .len() as u64;
            push_asset(
                &mut sources,
                &mut manifest,
                "ar-calibrator",
                path,
                sha256,
                bytes,
            );
            calibrator
        }
        None => Calibrator::identity(),
    };

    // 共享树是兼容选项;专树显式覆盖对应臂。未被覆盖的臂仍然复用共享树。
    let shared_tree = match &assets.fusion_model {
        Some(path) => Some(load_tree(&mut sources, &mut manifest, "fusion", path)?),
        None => None,
    };
    let own_ar_tree = match &assets.fusion_ar {
        Some(path) => Some(load_tree(&mut sources, &mut manifest, "fusion-ar", path)?),
        None => None,
    };
    let own_bidir_tree = match &assets.fusion_bidir {
        Some(path) => Some(load_tree(
            &mut sources,
            &mut manifest,
            "fusion-bidir",
            path,
        )?),
        None => None,
    };
    let fusion_ar = own_ar_tree
        .or_else(|| shared_tree.clone())
        .map(|model| (model, ar_calibrator));
    let fusion_bidirectional = own_bidir_tree.or(shared_tree);

    let mut scorers = RealScorers::new(
        ar_model,
        bidirectional_model,
        bidir_calibrator,
        fusion_ar,
        fusion_bidirectional,
    )?;
    let arms = Arm::ALL
        .into_iter()
        .map(|arm| run_arm_real(arm, &dictionary, gram.as_ref(), &cases, &mut scorers))
        .collect::<Result<Vec<_>, _>>()?;
    report_from_arms(cases.len(), arms, sources, manifest, "real")
}

fn arm_json(report: &ArmReport) -> Value {
    let latency = report.latency();
    let counterfactual = report.counterfactual();
    let evidence = report.evidence();
    let buckets: BTreeMap<&'static str, Value> = Task::ALL
        .into_iter()
        .map(|task| {
            let stats = report.bucket(task);
            (
                task.as_str(),
                json!({
                    "total": stats.total,
                    "top1": stats.top1,
                    "top1_rate": stats.rate(),
                }),
            )
        })
        .collect();
    let replacement: Vec<&Outcome> = report
        .outcomes
        .iter()
        .filter(|row| row.task == Task::SelectionReplace)
        .collect();
    let cases: Vec<Value> = report
        .outcomes
        .iter()
        .map(|row| {
            json!({
                "case": row.case,
                "task": row.task.as_str(),
                "variant": row.variant,
                "gold": row.gold,
                "top1": row.top1,
                "correct": row.correct,
                "replaced_in_right": row.replaced_in_right,
                "latency_us": row.latency_us,
                "batch_validated": row.batch_validated,
                "applied": row.applied,
                "pool_signature": format!("{:016x}", row.pool_signature),
                "pool_size": row.pool_size,
                "admitted_count": row.admitted_count,
                "scored_count": row.scored_count,
                "gold_in_pool": row.gold_in_pool,
                "gold_admitted": row.gold_admitted,
                "completion_status": row.completion_status,
                "fusion_decision": row.fusion_decision,
                "tree_applied": row.tree_applied,
                "fallback_reason": row.fallback_reason,
                "pre_publish_top1": row.pre_publish_top1,
                "published_top1": row.published_top1,
                "evidence": {
                    "ar_logp": row.evidence.ar_logp,
                    "bidirectional_logit": row.evidence.bidirectional_logit,
                    "intent_logits": row.evidence.intent_logits,
                },
            })
        })
        .collect();
    json!({
        "arm": report.arm.as_str(),
        "top1": report.overall_top1(),
        "top1_rate": ratio(report.overall_top1(), report.outcomes.len()),
        "buckets": buckets,
        "counterfactual": {
            "pairs": counterfactual.pairs,
            "flips": counterfactual.flips,
            "flip_rate": counterfactual.flip_rate(),
            "context_correct": counterfactual.context_correct,
            "context_accuracy": counterfactual.context_accuracy(),
        },
        "latency_us": {
            "mean": latency.mean_us,
            "p50": latency.p50_us,
            "p95": latency.p95_us,
            "max": latency.max_us,
        },
        "evidence": {
            "ar_logp": evidence.ar_logp,
            "bidirectional_logit": evidence.bidirectional_logit,
            "intent_logits": evidence.intent_logits,
        },
        "replacement": {
            "total": replacement.len(),
            "replaced_in_right": replacement.iter().filter(|row| row.replaced_in_right).count(),
            "top1_errors": replacement.iter().filter(|row| !row.correct).count(),
            "all_applied": replacement.iter().all(|row| row.applied && row.batch_validated),
        },
        "diagnostics": {
            "fusion_configured": report.fusion_configured,
            "complete_batches": report.complete_batches(),
            "tree_applied_count": report.tree_applied_count(),
            "fallback_count": report.fallback_count(),
            "gold_in_pool_count": report.gold_in_pool_count(),
            "gold_admitted_count": report.gold_admitted_count(),
            "fusion_execution_rate": report.fusion_execution_rate(),
        },
        "cases": cases,
    })
}

fn report_json(report: &Report) -> Value {
    let ar = report.arm(Arm::ArContinuation);
    let bidirectional = report.arm(Arm::Bidirectional);
    let baseline = report.arm(Arm::Baseline);
    let asset = |index: usize| {
        report
            .assets
            .get(index)
            .cloned()
            .unwrap_or_else(|| "none".to_owned())
    };
    json!({
        "schema": "lueying-edit-eval-v1",
        "mode": report.mode,
        "phase": 8,
        "task": "T20B",
        "cases": report.cases,
        "deadline_us": DEADLINE_US,
        "assets": {
            "dictionary": asset(0),
            "ar_model": asset(1),
            "bidirectional_model": asset(2),
            "sources": &report.assets,
            "manifest": report.asset_manifest.iter().map(|asset| {
                json!({
                    "role": asset.role,
                    "path": asset.path,
                    "sha256": asset.sha256,
                    "bytes": asset.bytes,
                })
            }).collect::<Vec<_>>(),
            "bidirectional_calibrator": if report.mode == "real" {
                "calibrator-file-or-identity".to_owned()
            } else {
                format!("temperature({BIDIRECTIONAL_TEMPERATURE})")
            },
            "personal_memory_dependency_count": report.gate.personal_memory_dependencies,
        },
        "unified_conditions": {
            "candidate_pool": report.unified_pools,
            "budget_us": DEADLINE_US,
            "same_cpu_process_assets": true,
            "score_batch_validate": true,
            "engine_apply_score_batch": true,
        },
        "baseline": arm_json(baseline),
        "ar_continuation": arm_json(ar),
        "bidirectional": arm_json(bidirectional),
        "comparison": {
            "top1_delta": report.top1_delta(),
            "counterfactual_context_delta": report.counterfactual_delta(),
            "ar_p50_us": ar.latency().p50_us,
            "bidirectional_p50_us": bidirectional.latency().p50_us,
            "ar_p95_us": ar.latency().p95_us,
            "bidirectional_p95_us": bidirectional.latency().p95_us,
            "ar_timeout_rate": ar.timeout_rate(u64::from(DEADLINE_US)),
        },
        "replacement_gate_passed": report.gate.passed,
        "replacement_gate": {
            "latency_within_budget": report.gate.latency_within_budget,
            "significant_gain": report.gate.significant_gain,
            "replacement_zero_misread": report.gate.replacement_zero_misread,
            "personal_memory_dependencies": report.gate.personal_memory_dependencies,
            "passed": report.gate.passed,
        },
        "production_replacement_gate_passed": report.production_gate.passed,
        "production_replacement_gate": {
            "candidate_latency_within_budget": report
                .production_gate
                .candidate_latency_within_budget,
            "ar_p95_us": report.production_gate_inputs.ar_p95_us,
            "ar_timeout_rate": ar.timeout_rate(u64::from(DEADLINE_US)),
            "bidirectional_p95_us": report.production_gate_inputs.bidirectional_p95_us,
            "replacement_zero_leakage": report.production_gate.replacement_zero_leakage,
            "replacement_no_regression": report
                .production_gate
                .replacement_no_regression,
            "top1_gain": report.production_gate.top1_gain,
            "counterfactual_gain": report.production_gate.counterfactual_gain,
            "bucket_no_regression": report.production_gate.bucket_no_regression,
            "fusion_executed_when_configured": report
                .production_gate
                .fusion_executed_when_configured,
            "personal_memory_dependencies": report
                .production_gate
                .personal_memory_dependencies,
            "passed": report.production_gate.passed,
        },
        "gate_inputs": {
            "ar_top1": report.gate_inputs.ar_top1,
            "bidirectional_top1": report.gate_inputs.bidirectional_top1,
            "ar_context_correct": report.gate_inputs.ar_context_correct,
            "bidirectional_context_correct": report.gate_inputs.bidirectional_context_correct,
            "ar_p95_us": report.gate_inputs.ar_p95_us,
            "bidirectional_p95_us": report.gate_inputs.bidirectional_p95_us,
            "bucket_no_regression": report.gate_inputs.bucket_no_regression,
            "replacement_zero_misread": report.gate_inputs.replacement_zero_misread,
            "personal_memory_dependencies": report.gate_inputs.personal_memory_dependencies,
        },
        "production_gate_inputs": {
            "ar_p95_us": report.production_gate_inputs.ar_p95_us,
            "bidirectional_p95_us": report.production_gate_inputs.bidirectional_p95_us,
            "replacement_zero_leakage": report.production_gate_inputs.replacement_zero_leakage,
            "replacement_no_regression": report.production_gate_inputs.replacement_no_regression,
            "top1_gain": report.production_gate_inputs.top1_gain,
            "counterfactual_gain": report.production_gate_inputs.counterfactual_gain,
            "bucket_no_regression": report.production_gate_inputs.bucket_no_regression,
            "fusion_configured": report.production_gate_inputs.fusion_configured,
            "fusion_executed": report.production_gate_inputs.fusion_executed,
            "personal_memory_dependencies": report
                .production_gate_inputs
                .personal_memory_dependencies,
        },
        "notes": [
            "tiny_bidirectional.bin 是格式夹具,未在许可语料上训练;门禁拒绝是预期结果",
            "自包含合成夹具只验证评测管线与门禁形状,不是生产替换证据",
            "替换现网评分器需要正式许可语料训练出的双向模型在 edit-eval 同延迟预算下通过门禁",
            "长期个人记忆永不进入通用模型训练",
            if report.mode == "real" {
                "real 模式:同一真实词典与真实 AR 模型、同一候选池、同一 12ms 预算、同一进程实测"
            } else {
                "fixture 模式:零外部大文件,可重复且与机器无关"
            },
        ],
    })
}

fn summary(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "edit-eval[{}]: {} cases, budget {} us, unified pools: {}",
        report.mode, report.cases, DEADLINE_US, report.unified_pools
    );
    for asset in &report.assets {
        let _ = writeln!(out, "  asset {asset}");
    }
    for arm in &report.arms {
        let latency = arm.latency();
        let counterfactual = arm.counterfactual();
        let _ = writeln!(
            out,
            "  {:<14} top1 {}/{}  flip {:.3}  context {:.3}  p50 {} us  p95 {} us",
            arm.arm.as_str(),
            arm.overall_top1(),
            arm.outcomes.len(),
            counterfactual.flip_rate(),
            counterfactual.context_accuracy(),
            latency.p50_us,
            latency.p95_us,
        );
        let _ = writeln!(
            out,
            "    complete {}/{}  tree {}/{}  fallback {}  fusion_rate {:.3}  gold pool/admitted {}/{}",
            arm.complete_batches(),
            arm.outcomes.len(),
            arm.tree_applied_count(),
            arm.outcomes.len(),
            arm.fallback_count(),
            arm.fusion_execution_rate(),
            arm.gold_in_pool_count(),
            arm.gold_admitted_count(),
        );
        for task in Task::ALL {
            let bucket = arm.bucket(task);
            let _ = write!(
                out,
                "    {:<22} {}/{}",
                task.as_str(),
                bucket.top1,
                bucket.total
            );
        }
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "strict gate: latency={} significant={} replacement={} personal_memory={} -> {}",
        report.gate.latency_within_budget,
        report.gate.significant_gain,
        report.gate.replacement_zero_misread,
        report.gate.personal_memory_dependencies,
        if report.gate.passed { "PASS" } else { "REFUSE" },
    );
    let _ = writeln!(
        out,
        "production replacement gate: candidate_latency={} ar_p95={}us ar_timeout={:.3} bidir_p95={}us leakage_free={} no_regression={} top1_gain={} counterfactual_gain={} buckets={} fusion_executed={} personal_memory={} -> {}",
        report.production_gate.candidate_latency_within_budget,
        report.production_gate_inputs.ar_p95_us,
        report
            .arm(Arm::ArContinuation)
            .timeout_rate(u64::from(DEADLINE_US)),
        report.production_gate_inputs.bidirectional_p95_us,
        report.production_gate.replacement_zero_leakage,
        report.production_gate.replacement_no_regression,
        report.production_gate.top1_gain,
        report.production_gate.counterfactual_gain,
        report.production_gate.bucket_no_regression,
        report.production_gate.fusion_executed_when_configured,
        report.production_gate.personal_memory_dependencies,
        if report.production_gate.passed {
            "PASS"
        } else {
            "REFUSE"
        },
    );
    out
}

/// `lueying-bench edit-eval [--out <json>]`
///
/// 可选真实资产模式:
///
/// ```text
/// lueying-bench edit-eval --dict <主词典> --gram <搭配表> \
///     --ar-model <rerank-unified.safetensors> \
///     --bidir-model <rerank-bidirectional-v1.safetensors> \
///     [--cases <用例.tsv>] [--calibrator <双向校准器.txt>] \
///     [--bidir-calibrator <同义别名>] \
///     [--fusion-model <共享 rank-fusion>] \
///     [--fusion-ar <AR专树>] [--fusion-bidir <双向专树>] \
///     [--ar-calibrator <AR校准器.txt>] \
///     [--out <json>]
/// ```
///
/// `--fusion-model` 是两臂共享的兼容选项;显式给 `--fusion-ar` 或
/// `--fusion-bidir` 时对应臂装配自己的树,另一臂继续复用共享树。AR 只用
/// `--ar-calibrator`,双向只用 `--calibrator` / `--bidir-calibrator`。
///
/// 没有 `--bidir-model` 时仍是原来的自包含合成夹具评测,一个字节都不变。
pub fn run(args: &[String]) -> i32 {
    let out = value_of(args, "--out").map(PathBuf::from);
    let assets = match real_assets(args) {
        Ok(assets) => assets,
        Err(error) => {
            eprintln!("edit-eval: {error}");
            return 2;
        }
    };
    let report = match assets.as_ref().map_or_else(evaluate, evaluate_real) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("edit-eval: {error}");
            return 2;
        }
    };
    print!("{}", summary(&report));
    let value = report_json(&report);
    if let Some(path) = out {
        let text = match serde_json::to_string_pretty(&value) {
            Ok(text) => text,
            Err(error) => {
                eprintln!("edit-eval: 序列化失败: {error}");
                return 2;
            }
        };
        if let Err(error) = std::fs::write(&path, format!("{text}\n")) {
            eprintln!("edit-eval: 写入 {} 失败: {error}", path.display());
            return 2;
        }
        println!("report: {}", path.display());
    } else {
        println!("{value}");
    }
    // 门禁未通过是**正常评测结果**,退出码仍为 0;只有评测管线失败才非零。
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_case_set_covers_every_task_and_never_puts_replaced_text_in_right() {
        validate_cases().expect("fixture cases are valid");
        for task in Task::ALL {
            assert!(
                CASES.iter().any(|case| case.task == task),
                "missing task {}",
                task.as_str()
            );
        }
        let replacements: Vec<&Case> = CASES
            .iter()
            .filter(|case| case.task == Task::SelectionReplace)
            .collect();
        assert_eq!(replacements.len(), 2);
        for case in replacements {
            assert_eq!(case.intent, EditIntent::ReplaceSelection);
            assert!(!case.replaced.is_empty());
            assert!(!case.right.contains(case.replaced));
        }
        // 反例必须被同一道门挡住。
        let mut broken = CASES[4];
        broken.right = "天启很好";
        assert!(validate_case(&broken).is_err());
        let mut missing_intent = CASES[4];
        missing_intent.intent = EditIntent::Insert;
        assert!(validate_case(&missing_intent).is_err());
    }

    #[test]
    fn every_arm_runs_through_the_real_batch_gates_and_pools_stay_unified() {
        let report = evaluate().expect("evaluate");
        assert_eq!(report.cases, CASES.len());
        assert!(report.unified_pools, "three arms must see the same pool");
        for arm in &report.arms {
            assert_eq!(arm.outcomes.len(), CASES.len());
            for outcome in &arm.outcomes {
                assert!(
                    outcome.batch_validated,
                    "{} {}",
                    arm.arm.as_str(),
                    outcome.case
                );
                assert!(outcome.applied, "{} {}", arm.arm.as_str(), outcome.case);
                assert!(!outcome.replaced_in_right);
            }
        }

        let ar = report.arm(Arm::ArContinuation);
        let bidirectional = report.arm(Arm::Bidirectional);
        // AR 批次只带 AR 分项;双向批次只带双向/意图分项。
        assert_eq!(bidirectional.evidence().ar_logp, 0);
        assert_eq!(ar.evidence().bidirectional_logit, 0);
        assert_eq!(ar.evidence().intent_logits, 0);
        for row in &bidirectional.outcomes {
            assert!(row.evidence.bidirectional_logit > 0);
            assert_eq!(row.evidence.intent_logits, row.evidence.bidirectional_logit);
        }
        for row in &ar.outcomes {
            assert!(row.evidence.ar_logp > 0);
        }
        assert_eq!(report.gate.personal_memory_dependencies, 0);
        let replacement: Vec<&Outcome> = bidirectional
            .outcomes
            .iter()
            .filter(|row| row.task == Task::SelectionReplace)
            .collect();
        assert_eq!(replacement.len(), 2);
        assert!(replacement.iter().all(|row| !row.replaced_in_right));
        // “零误判”同时要求结构无泄漏、意图正确、批次落地且 Top1 全中。
        let structural = replacement
            .iter()
            .all(|row| !row.replaced_in_right && row.applied && row.batch_validated);
        let top1_errors = replacement.iter().filter(|row| !row.correct).count();
        assert_eq!(
            report.gate.replacement_zero_misread,
            structural && top1_errors == 0
        );
    }

    #[test]
    fn the_bidirectional_arm_uses_its_own_calibrator() {
        let scorers = Scorers::new();
        // AR 臂看不到双向校准器;双向臂的 AR 校准器保持恒等。
        assert!(scorers.fusion_ar.bidirectional_calibrator().is_identity());
        assert!(scorers.fusion_bidirectional.calibrator().is_identity());
        assert!(
            !scorers
                .fusion_bidirectional
                .bidirectional_calibrator()
                .is_identity()
        );
        assert_eq!(scorers.ar.model_revision(), 1);
        assert_eq!(scorers.bidirectional.model_revision(), 1);
    }

    #[test]
    fn evaluation_is_deterministic_apart_from_latency() {
        let first = evaluate().expect("first");
        let second = evaluate().expect("second");
        let comparable = |report: &Report| {
            report
                .arms
                .iter()
                .map(|arm| {
                    (
                        arm.arm,
                        arm.outcomes
                            .iter()
                            .map(|row| {
                                (
                                    row.case.clone(),
                                    row.top1.clone(),
                                    row.correct,
                                    row.replaced_in_right,
                                    row.batch_validated,
                                    row.applied,
                                    row.pool_signature,
                                    row.evidence,
                                )
                            })
                            .collect::<Vec<_>>(),
                        arm.counterfactual(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(comparable(&first), comparable(&second));
        // 延迟是唯一允许在两次运行间变化的部分。
        assert_eq!(
            first.gate.latency_within_budget,
            second.gate.latency_within_budget
        );
        assert_eq!(first.gate.significant_gain, second.gate.significant_gain);
        assert_eq!(
            first.gate.replacement_zero_misread,
            second.gate.replacement_zero_misread
        );
        assert_eq!(
            first.gate.personal_memory_dependencies,
            second.gate.personal_memory_dependencies
        );
        assert_eq!(first.gate.passed, second.gate.passed);
        assert_eq!(first.gate_inputs.ar_top1, second.gate_inputs.ar_top1);
        assert_eq!(
            first.gate_inputs.bidirectional_top1,
            second.gate_inputs.bidirectional_top1
        );
        assert_eq!(
            first.gate_inputs.ar_context_correct,
            second.gate_inputs.ar_context_correct
        );
        assert_eq!(
            first.gate_inputs.bidirectional_context_correct,
            second.gate_inputs.bidirectional_context_correct
        );
        assert_eq!(
            first.gate_inputs.bucket_no_regression,
            second.gate_inputs.bucket_no_regression
        );
        assert_eq!(first.top1_delta(), second.top1_delta());
    }

    fn outcome_for(case: &Case, top1: &str, correct: bool) -> Outcome {
        Outcome {
            case: case.name.to_owned(),
            task: case.task,
            variant: case.variant.to_owned(),
            gold: case.gold.to_owned(),
            top1: Some(top1.to_owned()),
            correct,
            replaced_in_right: false,
            latency_us: 0,
            batch_validated: true,
            applied: true,
            pool_signature: 0,
            evidence: EvidenceShape::default(),
            pair: case.pair.to_owned(),
            pool_size: 1,
            admitted_count: 1,
            scored_count: 1,
            gold_in_pool: true,
            gold_admitted: true,
            completion_status: Some("Complete".to_owned()),
            fusion_decision: Some("applied".to_owned()),
            tree_applied: true,
            fallback_reason: None,
            pre_publish_top1: Some(top1.to_owned()),
            published_top1: Some(top1.to_owned()),
        }
    }

    #[test]
    fn counterfactual_stats_flip_when_the_right_side_changes_the_choice() {
        // 两侧都选对:两条右文的正确候选不同,Top1 必然翻转。
        let perfect: Vec<Outcome> = CASES
            .iter()
            .map(|case| outcome_for(case, case.gold, true))
            .collect();
        let stats = ArmReport {
            arm: Arm::Bidirectional,
            outcomes: perfect,
            fusion_configured: true,
        }
        .counterfactual();
        assert_eq!(stats.pairs, 2);
        assert_eq!(stats.flips, 2);
        assert_eq!(stats.context_correct, 2);

        // 右侧选错:天气组不再翻转,会议组仍正确。
        let b = CASES
            .iter()
            .position(|case| case.name == "cf-weather-b")
            .expect("case");
        let mut broken: Vec<Outcome> = CASES
            .iter()
            .map(|case| outcome_for(case, case.gold, true))
            .collect();
        broken[b] = outcome_for(&CASES[b], "天气", false);
        let stats = ArmReport {
            arm: Arm::Bidirectional,
            outcomes: broken,
            fusion_configured: true,
        }
        .counterfactual();
        assert_eq!(stats.pairs, 2);
        assert_eq!(stats.flips, 1);
        assert_eq!(stats.context_correct, 1);
    }

    #[test]
    fn the_json_report_carries_the_gate_and_unified_conditions() {
        let report = evaluate().expect("evaluate");
        let value = report_json(&report);
        assert_eq!(value["schema"], "lueying-edit-eval-v1");
        assert!(value["replacement_gate_passed"].is_boolean());
        assert!(value["replacement_gate"]["passed"].is_boolean());
        assert_eq!(
            value["assets"]["personal_memory_dependency_count"],
            report.gate.personal_memory_dependencies
        );
        assert_eq!(
            value["unified_conditions"]["candidate_pool"],
            report.unified_pools
        );
        assert_eq!(value["unified_conditions"]["budget_us"], DEADLINE_US);
        for arm in ["baseline", "ar_continuation", "bidirectional"] {
            assert!(value[arm]["buckets"]["selection_replace"].is_object());
            assert!(value[arm]["counterfactual"]["flip_rate"].is_number());
            assert!(value[arm]["latency_us"]["p95"].is_number());
        }
    }

    #[test]
    fn counterfactual_flip_rate_comes_from_pairs_and_is_bounded() {
        let report = evaluate().expect("evaluate");
        for arm in &report.arms {
            let stats = arm.counterfactual();
            assert_eq!(stats.pairs, 2, "two paired counterfactual groups");
            assert!(stats.flips <= stats.pairs);
            assert!(stats.context_correct <= stats.pairs);
            assert!((0.0..=1.0).contains(&stats.flip_rate()));
        }
    }

    #[test]
    fn the_replacement_gate_requires_every_condition() {
        let passing = GateInputs {
            ar_top1: 3,
            bidirectional_top1: 5,
            ar_context_correct: 0,
            bidirectional_context_correct: 1,
            ar_p95_us: 200,
            bidirectional_p95_us: 300,
            bucket_no_regression: true,
            replacement_zero_misread: true,
            personal_memory_dependencies: 0,
        };
        assert!(Gate::evaluate(passing).passed);

        // 任一条不满足都必须拒绝。
        for broken in [
            GateInputs {
                bidirectional_top1: 3,
                ..passing
            },
            GateInputs {
                bidirectional_context_correct: 0,
                ..passing
            },
            GateInputs {
                bucket_no_regression: false,
                ..passing
            },
            GateInputs {
                bidirectional_p95_us: u64::from(DEADLINE_US) + 1,
                ..passing
            },
            GateInputs {
                ar_p95_us: u64::from(DEADLINE_US) + 1,
                ..passing
            },
            GateInputs {
                replacement_zero_misread: false,
                ..passing
            },
            GateInputs {
                personal_memory_dependencies: 1,
                ..passing
            },
        ] {
            assert!(!Gate::evaluate(broken).passed, "{broken:?}");
        }
    }

    #[test]
    fn production_gate_accepts_a_fast_candidate_even_when_old_ar_times_out() {
        let passing = ProductionGateInputs {
            ar_p95_us: 85_369,
            bidirectional_p95_us: 8_148,
            replacement_zero_leakage: true,
            replacement_no_regression: true,
            top1_gain: true,
            counterfactual_gain: true,
            bucket_no_regression: true,
            fusion_configured: true,
            fusion_executed: true,
            personal_memory_dependencies: 0,
        };
        let gate = ProductionReplacementGate::evaluate(passing);
        assert!(gate.candidate_latency_within_budget);
        assert!(gate.fusion_executed_when_configured);
        assert!(gate.passed, "候选模型只对自己的 P95 负责: {gate:?}");

        // 严格同预算门禁仍然拒绝 85ms 的 AR;两套口径必须同时存在。
        let strict = Gate::evaluate(GateInputs {
            ar_top1: 3,
            bidirectional_top1: 5,
            ar_context_correct: 0,
            bidirectional_context_correct: 1,
            ar_p95_us: passing.ar_p95_us,
            bidirectional_p95_us: passing.bidirectional_p95_us,
            bucket_no_regression: true,
            replacement_zero_misread: true,
            personal_memory_dependencies: 0,
        });
        assert!(!strict.latency_within_budget);
        assert!(!strict.passed);

        // 泄漏、零配对、树静默回退、候选超预算都必须拒绝。
        for broken in [
            ProductionGateInputs {
                replacement_zero_leakage: false,
                ..passing
            },
            ProductionGateInputs {
                counterfactual_gain: false, // pairs == 0 或没有上下文增益
                ..passing
            },
            ProductionGateInputs {
                fusion_executed: false, // 配置了融合树却 tree_applied == false
                ..passing
            },
            ProductionGateInputs {
                bidirectional_p95_us: u64::from(DEADLINE_US) + 1,
                ..passing
            },
            ProductionGateInputs {
                replacement_no_regression: false,
                ..passing
            },
            ProductionGateInputs {
                top1_gain: false,
                ..passing
            },
            ProductionGateInputs {
                bucket_no_regression: false,
                ..passing
            },
            ProductionGateInputs {
                personal_memory_dependencies: 1,
                ..passing
            },
        ] {
            assert!(
                !ProductionReplacementGate::evaluate(broken).passed,
                "{broken:?}"
            );
        }
    }

    #[test]
    fn personal_memory_sources_are_counted_but_none_are_used() {
        assert_eq!(personal_memory_dependency_count(&ASSET_SOURCES), 0);
        assert_eq!(
            personal_memory_dependency_count(&["/home/u/.local/share/lueying/user.tsv"]),
            1
        );
        assert_eq!(
            personal_memory_dependency_count(&["C:\\Users\\u\\AppData\\Local\\lueying\\memory\\x"]),
            1
        );
        assert_eq!(personal_memory_dependency_count(&["licensed:corpus-v1"]), 0);
    }

    // ---- 真实 Safetensors 模型 -------------------------------------------------

    /// 合成 SafeTensors 构造器:F32 张量 + 元数据。夹具与真实路径共用同一个
    /// 解析入口,所以这里不绕过 `Weights::parse`。
    struct FixtureBuilder {
        header: serde_json::Map<String, Value>,
        data: Vec<u8>,
    }

    impl FixtureBuilder {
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

    /// 恒为小整数的确定性权重:量化与 F32 两种精度因此可以逐位对照。
    fn weights(count: usize, salt: usize) -> Vec<f32> {
        (0..count)
            .map(|index| (((index * 13 + salt * 7) % 17) as f32) - 8.0)
            .collect()
    }

    fn add_matrix(builder: &mut FixtureBuilder, name: &str, rows: usize, cols: usize, salt: usize) {
        let values = weights(rows * cols, salt);
        builder.float(name, &[rows, cols], &values);
    }

    /// 夹具用例里出现的全部字符。AR 与双向模型共用同一份词表。
    const MODEL_VOCABULARY: [&str; 16] = [
        "<pad>", "<unk>", "天", "气", "启", "齐", "开", "会", "惠", "慧", "我", "们", "门", "闷",
        "很", "好",
    ];

    /// 一份合法的双向 Transformer Safetensors。几何最小,但张量表与生产同构。
    fn transformer_fixture() -> Vec<u8> {
        const W: usize = 16;
        let mut builder = FixtureBuilder::new();
        add_matrix(&mut builder, "token.weight", MODEL_VOCABULARY.len(), W, 1);
        add_matrix(&mut builder, "special.weight", 8, W, 2);
        add_matrix(&mut builder, "segment.weight", 4, W, 3);
        add_matrix(&mut builder, "intent.weight", 4, W, 4);
        add_matrix(&mut builder, "pos.weight", 32, W, 5);
        add_matrix(&mut builder, "cand_pos.weight", 8, W, 6);
        add_matrix(&mut builder, "final_ln.weight", W, 1, 7);
        add_matrix(&mut builder, "final_ln.bias", W, 1, 8);
        add_matrix(&mut builder, "intent_head.weight", 4, W, 9);
        add_matrix(&mut builder, "intent_head.bias", 4, 1, 10);
        add_matrix(&mut builder, "cloze_proj.weight", W, W, 11);
        add_matrix(&mut builder, "cloze_proj.bias", W, 1, 12);
        add_matrix(&mut builder, "left_proj.weight", W, W, 13);
        add_matrix(&mut builder, "left_proj.bias", W, 1, 14);
        add_matrix(&mut builder, "right_proj.weight", W, W, 15);
        add_matrix(&mut builder, "right_proj.bias", W, 1, 16);
        add_matrix(&mut builder, "cand_fc1.weight", W, 4 * W, 17);
        add_matrix(&mut builder, "cand_fc1.bias", W, 1, 18);
        add_matrix(&mut builder, "cand_fc2.weight", 1, W, 19);
        add_matrix(&mut builder, "cand_fc2.bias", 1, 1, 20);
        for (suffix, rows, cols, salt) in [
            ("ln1.weight", W, 1, 32),
            ("ln1.bias", W, 1, 33),
            ("qkv.weight", 3 * W, W, 34),
            ("qkv.bias", 3 * W, 1, 35),
            ("proj.weight", W, W, 36),
            ("proj.bias", W, 1, 37),
            ("ln2.weight", W, 1, 38),
            ("ln2.bias", W, 1, 39),
            ("fc.weight", W, W, 40),
            ("fc.bias", W, 1, 41),
            ("out.weight", W, W, 42),
            ("out.bias", W, 1, 43),
        ] {
            add_matrix(
                &mut builder,
                &format!("blocks.0.{suffix}"),
                rows,
                cols,
                salt,
            );
        }
        let config = json!({
            "vocab": MODEL_VOCABULARY.len(),
            "n_layer": 1,
            "n_head": 2,
            "n_embd": W,
            "d_ff": W,
            "max_context_len": 32,
            "max_cand_len": 8,
        });
        builder.finish(&[
            (
                "format",
                lueying_rerank::BIDIRECTIONAL_TRANSFORMER_FORMAT.to_owned(),
            ),
            ("config", config.to_string()),
            ("vocab", json!(MODEL_VOCABULARY).to_string()),
            ("attribution", "edit-eval synthetic fixture".to_owned()),
            ("license", "synthetic".to_owned()),
        ])
    }

    /// 一份合法的现网 AR 整句模型(`lueying-rerank-packed-v1`)。
    fn sentence_fixture() -> Vec<u8> {
        const W: usize = 8;
        let mut builder = FixtureBuilder::new();
        add_matrix(&mut builder, "tok.weight", MODEL_VOCABULARY.len(), W, 1);
        add_matrix(&mut builder, "pos.weight", 16, W, 2);
        add_matrix(&mut builder, "ln_f.weight", W, 1, 3);
        add_matrix(&mut builder, "ln_f.bias", W, 1, 4);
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
            add_matrix(
                &mut builder,
                &format!("blocks.0.{suffix}"),
                rows,
                cols,
                salt,
            );
        }
        let config = json!({
            "vocab": MODEL_VOCABULARY.len(),
            "n_layer": 1,
            "n_head": 2,
            "n_embd": W,
            "context": 16,
        });
        builder.finish(&[
            ("format", "lueying-rerank-packed-v1".to_owned()),
            ("config", config.to_string()),
            ("vocab", json!(MODEL_VOCABULARY).to_string()),
        ])
    }

    /// 真实双向模型必须走完与 AR 臂同一条流水线:`ScoreBatch::validate` →
    /// `Engine::apply_score_batch`,不能只停在“算出一个数”。
    #[test]
    fn a_real_bidirectional_transformer_closes_the_same_pipeline_loop() {
        let model = BidirectionalTransformer::load(&transformer_fixture())
            .expect("synthetic transformer loads");
        let mut scorer = BidirectionalTransformerScorer::new(Arc::new(model), 1);
        let (dict, bad) = Dictionary::from_text(FIXTURE_DICT);
        assert_eq!(bad, 0);
        let mut engine = Engine::new(Arc::new(dict), Config::default());
        engine.set_surrounding_context(
            SurroundingContext::with_right("我们", "很好").with_edit_intent(EditIntent::Insert),
        );
        typing::type_input(&mut engine, "tianqi");
        let frame = engine.prepare_ranking_frame().expect("ranking frame");
        let prepared = score_request(&frame, BidirectionalTransformerScorer::capabilities());
        assert!(prepared.plan.len() <= prepared.budget.max_candidates);
        let batch = scorer.score_request(&prepared.request);
        assert_eq!(batch.validate(&frame.identity, &frame.pool), Ok(()));
        assert!(!batch.scores.is_empty());
        for (_, evidence) in &batch.scores {
            assert!(evidence.bidirectional_logit.is_some_and(f64::is_finite));
            assert!(evidence.intent_logits.is_some());
            assert_eq!(evidence.candidate_logp_sum, None, "双向不冒充 AR");
            assert_eq!(evidence.right_logp_sum, None, "双向不冒充 AR");
        }
        let fusion = RankFusion::baseline()
            .with_bidirectional_calibrator(Calibrator::temperature(10.0).expect("positive"));
        assert!(
            engine.apply_score_batch(frame, Some(&batch), &fusion),
            "双向批次必须真的落地"
        );
    }

    fn fusion_tree() -> TreeEnsemble {
        let tree = lueying_ranking::DecisionTree::new(vec![
            lueying_ranking::TreeNode::internal(100, 0.5, true, 1, 2),
            lueying_ranking::TreeNode::leaf(-1.0),
            lueying_ranking::TreeNode::leaf(1.0),
        ]);
        TreeEnsemble::from_trees(vec![tree], 1, 128).expect("单树合法")
    }

    #[test]
    fn admitted_requests_are_complete_and_a_real_tree_runs_end_to_end() {
        let tree = fusion_tree();
        let mut scorers = Scorers::new();
        scorers.fusion_ar = RankFusion::new(
            FastRanker::baseline(),
            Some(tree.clone()),
            Calibrator::identity(),
        )
        .expect("AR 融合链");
        scorers.fusion_bidirectional = RankFusion::new(
            FastRanker::baseline(),
            Some(tree),
            Calibrator::temperature(BIDIRECTIONAL_TEMPERATURE).expect("positive"),
        )
        .expect("双向融合链")
        .with_bidirectional_calibrator(
            Calibrator::temperature(BIDIRECTIONAL_TEMPERATURE).expect("positive"),
        );

        let (dict, bad) = Dictionary::from_text(FIXTURE_DICT);
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        for arm in [Arm::ArContinuation, Arm::Bidirectional] {
            let report = run_arm(arm, &dict, &mut scorers).expect("arm");
            assert!(report.fusion_configured);
            for row in &report.outcomes {
                assert_eq!(row.completion_status.as_deref(), Some("Complete"));
                assert_eq!(row.scored_count, row.admitted_count);
                assert!(row.admitted_count <= budget().max_candidates);
                assert!(row.tree_applied, "{} {}", arm.as_str(), row.case);
                assert_eq!(row.fusion_decision.as_deref(), Some("applied"));
                assert_eq!(row.fallback_reason, None);
                assert!(row.gold_in_pool);
                assert!(row.gold_admitted);
            }
        }

        // 准入计划本身也不得超过候选/Trie 预算。
        let mut engine = Engine::new(Arc::clone(&dict), Config::default());
        engine.set_surrounding_context(
            SurroundingContext::with_right("我们", "很好").with_edit_intent(EditIntent::Insert),
        );
        typing::type_input(&mut engine, "tianqi");
        let frame = engine.prepare_ranking_frame().expect("ranking frame");
        let prepared = score_request(&frame, ar_capabilities());
        assert!(prepared.plan.len() <= prepared.budget.max_candidates);
        assert!(prepared.plan.trie_nodes() <= prepared.budget.max_trie_nodes);
        assert_eq!(prepared.request.candidates.len(), prepared.plan.len());
    }

    /// 完整真实路径:临时目录里放真实格式的词典、AR 模型、双向模型与校准器,
    /// 跑三条臂并检查报告里真有 P50/P95 与门禁结论。
    #[test]
    fn the_real_asset_mode_reports_the_same_gate_from_real_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dictionary = dir.path().join("main.tsv");
        let ar_model = dir.path().join("rerank-unified.safetensors");
        let bidirectional = dir.path().join("rerank-bidirectional-v1.safetensors");
        let calibrator = dir.path().join("bidirectional-calibration.txt");
        std::fs::write(&dictionary, FIXTURE_DICT).expect("dictionary");
        std::fs::write(&ar_model, sentence_fixture()).expect("ar model");
        std::fs::write(&bidirectional, transformer_fixture()).expect("bidirectional model");
        std::fs::write(
            &calibrator,
            Calibrator::temperature(10.0)
                .expect("positive")
                .encode_text(),
        )
        .expect("calibrator");
        let assets = RealAssets {
            dictionary,
            gram: None,
            ar_model,
            bidirectional_model: bidirectional,
            cases: None,
            calibrator: Some(calibrator),
            bidir_calibrator: None,
            fusion_model: None,
            fusion_ar: None,
            fusion_bidir: None,
            ar_calibrator: None,
        };

        let report = evaluate_real(&assets).expect("real assets evaluate");
        assert_eq!(report.mode, "real");
        assert_eq!(report.cases, CASES.len());
        assert_eq!(report.arms.len(), Arm::ALL.len());
        assert!(report.unified_pools, "三条臂必须看到同一个候选池");
        for arm in &report.arms {
            assert_eq!(arm.outcomes.len(), CASES.len());
            for row in &arm.outcomes {
                assert!(row.batch_validated, "{} {}", arm.arm.as_str(), row.case);
                assert!(row.applied, "{} {}", arm.arm.as_str(), row.case);
                assert!(!row.replaced_in_right);
            }
        }
        // 两个模型臂都真的算出了各自的证据。
        assert!(report.arm(Arm::ArContinuation).evidence().ar_logp > 0);
        assert_eq!(report.arm(Arm::Bidirectional).evidence().ar_logp, 0);
        assert!(
            report
                .arm(Arm::Bidirectional)
                .evidence()
                .bidirectional_logit
                > 0
        );

        let value = report_json(&report);
        assert_eq!(value["mode"], "real");
        assert_eq!(value["cases"], CASES.len());
        assert!(value["comparison"]["ar_p50_us"].is_number());
        assert!(value["comparison"]["bidirectional_p50_us"].is_number());
        assert!(value["comparison"]["ar_p95_us"].is_number());
        assert!(value["replacement_gate"]["passed"].is_boolean());
        assert!(
            value["assets"]["ar_model"]
                .as_str()
                .is_some_and(|asset| asset.contains("rerank-unified.safetensors"))
        );
        assert!(
            value["assets"]["bidirectional_model"]
                .as_str()
                .is_some_and(|asset| asset.contains("rerank-bidirectional-v1.safetensors"))
        );
        assert_eq!(value["assets"]["personal_memory_dependency_count"], 0);
        assert_eq!(value["deadline_us"], DEADLINE_US);
        assert!(summary(&report).contains("edit-eval[real]"));
    }

    #[test]
    fn real_mode_hashes_assets_and_applies_independent_fusion_trees() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dictionary = dir.path().join("main.tsv");
        let ar_model = dir.path().join("rerank-unified.safetensors");
        let bidirectional = dir.path().join("rerank-bidirectional-v1.safetensors");
        let calibrator = dir.path().join("bidirectional-calibration.txt");
        let ar_calibrator = dir.path().join("ar-calibration.txt");
        let shared = dir.path().join("fusion-shared.bin");
        let fusion_ar = dir.path().join("fusion-ar.bin");
        let fusion_bidir = dir.path().join("fusion-bidir.bin");
        std::fs::write(&dictionary, FIXTURE_DICT).expect("dictionary");
        std::fs::write(&ar_model, sentence_fixture()).expect("ar model");
        std::fs::write(&bidirectional, transformer_fixture()).expect("bidirectional model");
        std::fs::write(
            &calibrator,
            Calibrator::temperature(10.0)
                .expect("positive")
                .encode_text(),
        )
        .expect("calibrator");
        std::fs::write(
            &ar_calibrator,
            Calibrator::temperature(8.0)
                .expect("positive")
                .encode_text(),
        )
        .expect("ar calibrator");
        let tree = fusion_tree().encode().expect("tree bytes");
        for path in [&shared, &fusion_ar, &fusion_bidir] {
            std::fs::write(path, &tree).expect("tree");
        }
        let assets = RealAssets {
            dictionary,
            gram: None,
            ar_model,
            bidirectional_model: bidirectional,
            cases: None,
            calibrator: Some(calibrator),
            bidir_calibrator: None,
            fusion_model: Some(shared),
            fusion_ar: Some(fusion_ar),
            fusion_bidir: Some(fusion_bidir),
            ar_calibrator: Some(ar_calibrator),
        };

        let report = evaluate_real(&assets).expect("real assets evaluate");
        for arm in [Arm::ArContinuation, Arm::Bidirectional] {
            let report = report.arm(arm);
            assert!(report.fusion_configured);
            assert_eq!(report.tree_applied_count(), report.outcomes.len());
            assert_eq!(report.complete_batches(), report.outcomes.len());
        }
        assert!(report.production_gate.fusion_executed_when_configured);
        // 资产清单必须带真实 SHA-256,而不是只写路径。
        let roles: BTreeSet<&str> = report.asset_manifest.iter().map(|a| a.role).collect();
        for role in [
            "dictionary",
            "ar",
            "bidirectional",
            "calibrator",
            "ar-calibrator",
            "fusion",
            "fusion-ar",
            "fusion-bidir",
        ] {
            assert!(roles.contains(role), "缺资产 {role}");
        }
        assert!(
            report
                .asset_manifest
                .iter()
                .all(|a| a.sha256.len() == 64 && a.bytes > 0)
        );
        let value = report_json(&report);
        assert_eq!(
            value["production_replacement_gate"]["fusion_executed_when_configured"],
            true
        );
        assert!(value["assets"]["manifest"].as_array().unwrap().len() >= 8);
    }

    #[test]
    fn the_cases_table_is_parsed_strictly() {
        let text = "# comment\nname\ttask\tvariant\tleft\tright\tinput\tintent\tgold\treplaced\tpair\n\
                    mid\tmid_sentence_insert\tplain\t我们\t了\tkaihui\tinsert\t开会\t\t\n\
                    rep\tselection_replace\tplain\t我们\t很好\ttianqi\treplace_selection\t天气\t天启\t\n";
        let cases = parse_cases(text).expect("valid table");
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].intent, EditIntent::Insert);
        assert_eq!(cases[1].intent, EditIntent::ReplaceSelection);
        assert_eq!(cases[1].replaced, "天启");

        // 列数不对、意图未知、选区文本混进右文都必须拒绝。
        assert!(parse_cases("only\ttwo\n").is_err());
        let bad_intent = "a\tmid_sentence_insert\tplain\t我们\t了\tkaihui\twat\t开会\t\t\n";
        assert!(parse_cases(bad_intent).is_err());
        let leaked = "a\tselection_replace\tplain\t我们\t天启很好\ttianqi\treplace_selection\t天气\t天启\t\n";
        assert!(parse_cases(leaked).unwrap_err().contains("选区"));
        assert!(parse_cases("# only comments\n").is_err());
    }

    #[test]
    fn parse_cases_rejects_every_broken_counterfactual_pair() {
        let row = |name: &str, right: &str, gold: &str, intent: &str, pair: &str| {
            format!(
                "{name}\tcounterfactual_right\ta\t我们\t{right}\ttianqi\t{intent}\t{gold}\t\t{pair}\n"
            )
        };
        let valid = row("a", "很好", "天气", "insert", "cf-001")
            + &row("b", "元年", "天启", "insert", "cf-001");
        assert!(parse_cases(&valid).is_ok(), "真实配对必须被接受");

        // 空 pair、同 gold、不同 intent、两张或三张一组、同右文、空右文都必须拒绝。
        assert!(
            parse_cases(
                &(row("a", "很好", "天气", "insert", "") + &row("b", "元年", "天启", "insert", ""))
            )
            .unwrap_err()
            .contains("pair")
        );
        assert!(
            parse_cases(
                &(row("a", "很好", "天气", "insert", "cf-001")
                    + &row("b", "元年", "天气", "insert", "cf-001"))
            )
            .unwrap_err()
            .contains("gold")
        );
        assert!(
            parse_cases(
                &(row("a", "很好", "天气", "insert", "cf-001")
                    + &row("b", "元年", "天启", "continuation", "cf-001"))
            )
            .unwrap_err()
            .contains("意图")
        );
        assert!(
            parse_cases(&row("a", "很好", "天气", "insert", "cf-001"))
                .unwrap_err()
                .contains("恰好两条")
        );
        assert!(
            parse_cases(
                &(row("a", "很好", "天气", "insert", "cf-001")
                    + &row("b", "元年", "天启", "insert", "cf-001")
                    + &row("c", "吧", "天齐", "insert", "cf-001"))
            )
            .unwrap_err()
            .contains("恰好两条")
        );
        assert!(
            parse_cases(
                &(row("a", "很好", "天气", "insert", "cf-001")
                    + &row("b", "很好", "天启", "insert", "cf-001"))
            )
            .unwrap_err()
            .contains("右文")
        );
        assert!(
            parse_cases(
                &(row("a", "很好", "天气", "insert", "cf-001")
                    + &row("b", "", "天启", "insert", "cf-001"))
            )
            .is_err()
        );
    }

    #[test]
    fn real_assets_need_the_bidirectional_model_and_its_companions() {
        let args =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };
        assert!(real_assets(&[]).expect("default").is_none());
        assert!(
            real_assets(&args(&["--out", "r.json"]))
                .expect("default")
                .is_none()
        );
        // 只要给了真实资产参数,就必须给齐双向模型。
        assert!(real_assets(&args(&["--dict", "a.pyd4"])).is_err());
        let missing = real_assets(&args(&["--bidir-model", "b.safetensors"]));
        assert!(missing.is_err());
        let assets = real_assets(&args(&[
            "--dict",
            "a.pyd4",
            "--gram",
            "g.gram",
            "--ar-model",
            "ar.safetensors",
            "--bidir-model",
            "b.safetensors",
            "--cases",
            "c.tsv",
            "--calibrator",
            "k.txt",
            "--bidir-calibrator",
            "k.txt",
            "--fusion-model",
            "f.bin",
            "--fusion-ar",
            "fa.bin",
            "--fusion-bidir",
            "fb.bin",
            "--ar-calibrator",
            "ar.txt",
            "--out",
            "r.json",
        ]))
        .expect("complete")
        .expect("real mode");
        assert_eq!(assets.dictionary, PathBuf::from("a.pyd4"));
        assert_eq!(assets.gram, Some(PathBuf::from("g.gram")));
        assert_eq!(assets.ar_model, PathBuf::from("ar.safetensors"));
        assert_eq!(assets.cases, Some(PathBuf::from("c.tsv")));
        assert_eq!(assets.calibrator, Some(PathBuf::from("k.txt")));
        assert_eq!(assets.bidir_calibrator, Some(PathBuf::from("k.txt")));
        assert_eq!(assets.fusion_model, Some(PathBuf::from("f.bin")));
        assert_eq!(assets.fusion_ar, Some(PathBuf::from("fa.bin")));
        assert_eq!(assets.fusion_bidir, Some(PathBuf::from("fb.bin")));
        assert_eq!(assets.ar_calibrator, Some(PathBuf::from("ar.txt")));

        // 两个同义校准器旗标指向不同文件是配置错误。
        assert!(
            real_assets(&args(&[
                "--dict",
                "a.pyd4",
                "--ar-model",
                "ar.safetensors",
                "--bidir-model",
                "b.safetensors",
                "--calibrator",
                "k.txt",
                "--bidir-calibrator",
                "other.txt",
            ]))
            .is_err()
        );

        // 只给 AR 专树时,AR 校准器合法,不再要求共享 --fusion-model。
        let ar_only = real_assets(&args(&[
            "--dict",
            "a.pyd4",
            "--ar-model",
            "ar.safetensors",
            "--bidir-model",
            "b.safetensors",
            "--fusion-ar",
            "fa.bin",
            "--ar-calibrator",
            "ar.txt",
        ]))
        .expect("complete")
        .expect("real mode");
        assert_eq!(ar_only.fusion_ar, Some(PathBuf::from("fa.bin")));
        assert_eq!(ar_only.fusion_model, None);

        // 融合模型是可选参数;不传时两条臂仍是 baseline。
        let plain = real_assets(&args(&[
            "--dict",
            "a.pyd4",
            "--ar-model",
            "ar.safetensors",
            "--bidir-model",
            "b.safetensors",
        ]))
        .expect("complete")
        .expect("real mode");
        assert_eq!(plain.fusion_model, None);
        assert_eq!(plain.ar_calibrator, None);
        // 只给 AR 校准器而不给融合模型是配置错误,不能静默忽略。
        assert!(
            real_assets(&args(&[
                "--dict",
                "a.pyd4",
                "--ar-model",
                "ar.safetensors",
                "--bidir-model",
                "b.safetensors",
                "--ar-calibrator",
                "ar.txt",
            ]))
            .is_err()
        );
    }

    /// 无参数路径仍然是原来的自包含夹具评测:不读任何外部大文件。
    #[test]
    fn the_cli_without_real_assets_still_runs_the_self_contained_fixture() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = dir.path().join("fixture.json");
        let code = run(&["--out".to_owned(), out.display().to_string()]);
        assert_eq!(code, 0);
        let text = std::fs::read_to_string(&out).expect("report file");
        let value: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["mode"], "fixture");
        assert_eq!(value["cases"], CASES.len());
        assert_eq!(
            value["assets"]["dictionary"], ASSET_SOURCES[0],
            "夹具模式的资产声明必须不变"
        );
        assert!(value["replacement_gate"]["passed"].is_boolean());
        // 只给真实资产旗标而不给双向模型:必须报错,不能静默退回夹具。
        assert_eq!(run(&["--dict".to_owned(), "missing.pyd4".to_owned()]), 2);
    }
}
