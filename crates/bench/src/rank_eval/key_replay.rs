//! `rank-eval --key-replay <jsonl>`:逐键同步模拟生产候选发布链。
//!
//! 固定模式是「整串一次算完再统一重排」;这里按真实按键逐字符
//! `Engine::process`,每次按键都从按键前重新起算截止线,并在同一线程内同步
//! 走一遍 `platforms/windows/server/src/sync_rerank.rs` 第 449-596 行的顺序:
//!
//! 1. 先看有没有组合,没有组合就没有帧;
//! 2. 造帧前按剩余时间判预算,不足则直接回退基础结果;
//! 3. 造帧后再判一次预算(造帧本身也耗时);
//! 4. 对发布前原始池做准入,按生产规则标记可信/锁,`plan.ids()` 直接构造候选;
//! 5. 按生产字段构造评分请求(候选 move 进请求),构造完先判一次截止线;
//! 6. 同步调用模型,回包后按「绝对截止线 - `fusion_reserve_us`」再判迟到;
//! 7. 未迟到才用真实 `fusion_ar` 融合器调用 `apply_score_batch_with_report`。
//!
//! 单线程模拟不包含 Windows 消息队列,也不等待后台线程:每个阶段都记录真实
//! 耗时。所有路径都先冻结本键总耗时,再从引擎保留的帧、准入计划与评分报告
//! 审计末键事实:`total_us` 之内不扫 gold,也不额外造帧。输出逐行流式写入
//! JSONL,只含编号、分类、时长、状态、预算与布尔事实,绝不写输入/期望/
//! 上下文原文。
//!
//! 打开 `perf-metrics` 时,每键在 `engine.process` 前后各动一次 core 解码探针:
//! 按键前 `perf::reset()` 清空窗口,`base_us` 冻结之后取一次 `perf::snapshot()`,
//! 收进该键的 `base_profile`(阶段/子项 ns、复用与重建列数、扩展、节点、
//! 增益调用与缓存/截断工作计数),一律只有数值。探针读取发生在 `base_us` 之后,
//! 自身开销只落在 `total_us` 的未计入部分;特性关闭时不留任何字段与代码。

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lueying_core::{Config, Engine, Key, LongTermMemoryRollout, ScoreBatchApplyReport};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_ranking::admission::{
    AdmissionPlan, CostBudgetConfig, admit_candidates, budget_for_cost_remaining_us,
};
use lueying_ranking::{
    CandidatePool, ModelCapabilities, RankFusion, ScoreBudget, ScoreCandidate, ScoreRequest,
    SurroundingContext,
};
use lueying_rerank::NeuralScorer;
use serde_json::{Value, json};

#[cfg(feature = "perf-metrics")]
use lueying_core::perf::{self, DETAIL_NAMES, STAGE_NAMES, Snapshot as PerfSnapshot};

use super::{Arms, Case, MODEL_REVISION, Manifest};

/// `perf::Snapshot::phase_ns` 的下标名,与 `crates/core/src/perf.rs` 的字段注释同序。
#[cfg(feature = "perf-metrics")]
const BASE_PHASE_NAMES: [&str; 6] = [
    "enumerate",
    "cap_nodes",
    "column_new",
    "gain",
    "push",
    "top_beam",
];

/// `perf::Snapshot::gain_phase_ns` 的下标名,与字段注释同序。
#[cfg(feature = "perf-metrics")]
const GAIN_PHASE_NAMES: [&str; 4] = [
    "batch_fill",
    "prepare_left",
    "prepare_pairs",
    "assemble_loop",
];

/// 生产默认绝对截止线:12ms,来源是
/// `platforms/windows/server/src/sync_rerank.rs` 的
/// `SYNC_RERANK_DEADLINE = Duration::from_millis(12)`。
///
/// 这是既有默认值,不是本诊断模式新增的行为阈值。生产允许环境变量覆盖;
/// 逐键回放固定引用源码默认值,避免回放口径随环境漂移。
const SYNC_RERANK_DEADLINE_US: u64 = 12_000;

/// 回放引擎配置:Windows 生产默认启用全本地长期记忆分级;其余字段仍是
/// `Config::default()`,个人记忆内容为空,新记忆索引保持关闭。
fn replay_config() -> Config {
    Config {
        long_term_rollout: LongTermMemoryRollout::full_local(),
        ..Config::default()
    }
}

/// 单个按键的最终去向,与 JSONL 的 `status` 一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyStatus {
    /// 没有组合,或造帧返回 `None`。
    NoFrame,
    /// 造帧前预算不足。
    BudgetSkipBefore,
    /// 造帧后预算不足(造帧耗掉了剩余窗口)。
    BudgetSkipAfter,
    /// 准入计划为空,或准入后没有可送评候选。
    Empty,
    /// 请求构造完成或评分完成时已越过「截止线 - 融合预留」,整批丢弃。
    Late,
    /// `apply_score_batch` 拒绝落地(帧过期等)。
    Rejected,
    /// `apply_score_batch` 成功发布。
    Applied,
}

impl KeyStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::NoFrame => "no_frame",
            Self::BudgetSkipBefore => "budget_skip_before",
            Self::BudgetSkipAfter => "budget_skip_after",
            Self::Empty => "empty",
            Self::Late => "late",
            Self::Rejected => "rejected",
            Self::Applied => "applied",
        }
    }
}

/// 每键各阶段真实耗时;未执行的阶段为 `null`,不把「没跑」写成 0。
#[derive(Clone, Copy, Debug, Default)]
struct Timings {
    base_us: u64,
    frame_us: Option<u64>,
    admission_us: Option<u64>,
    score_us: Option<u64>,
    fusion_us: Option<u64>,
    total_us: u64,
}

/// 末键的目标事实;`None` 表示没有观察到,序列化为 `null`,绝不冒充 `false`。
#[derive(Clone, Copy, Debug, Default)]
struct GoldFacts {
    in_pool: Option<bool>,
    admitted: Option<bool>,
    /// 0 基名次;`None` 表示最终候选列表里没有目标。
    final_rank: Option<usize>,
    /// 融合报告里的发布前第一名是否就是目标;没有报告或没有第一名时为 `None`。
    pre_publish_top1_correct: Option<bool>,
}

/// 一次按键的观测结果。
struct KeyObservation {
    status: KeyStatus,
    timings: Timings,
    budget: Option<ScoreBudget>,
    admitted: Option<usize>,
    /// 融合树是否真的参与排序;没有评分报告时为 `None`。
    tree_applied: Option<bool>,
    /// 只有末键才收集目标事实。
    gold: Option<GoldFacts>,
    /// 本键 `engine.process` 的解码探针明细;特性关闭时连这个字段都不存在。
    #[cfg(feature = "perf-metrics")]
    base_profile: Option<PerfSnapshot>,
}

/// 逐键回放入口。`cases` / `arms` / `dict` / `gram` / `manifest` 全部复用
/// `execute` 已加载的资产,不重新读盘,也不改变固定模式。
pub(super) fn run(
    path: &Path,
    cases: &[Case],
    arms: &Arms,
    manifest: &Manifest,
    dict: &Arc<Dictionary>,
    gram: &Arc<Gram>,
) -> Result<(), String> {
    let model = arms.ar_model.as_ref().ok_or_else(|| {
        "key-replay 需要 AR 神经模型:不要传 --no-ar,并提供可用的 --ar-model".to_owned()
    })?;
    let fusion = arms.fusion_ar.as_ref().ok_or_else(|| {
        "key-replay 需要 fusion_ar 融合树:提供 --fusion-ar 或 --fusion".to_owned()
    })?;
    let cost = CostBudgetConfig::production_ar();

    println!(
        "key-replay: {} ({} cases, 1 thread)",
        path.display(),
        cases.len()
    );
    println!(
        "deadline: {SYNC_RERANK_DEADLINE_US}us (source: platforms/windows/server/src/sync_rerank.rs SYNC_RERANK_DEADLINE)"
    );
    manifest.print();

    let file = File::create(path).map_err(|err| format!("建 {}: {err}", path.display()))?;
    let mut out = BufWriter::new(file);

    for (idx, case) in cases.iter().enumerate() {
        let mut engine = Engine::new(Arc::clone(dict), replay_config()).with_gram(Arc::clone(gram));
        engine.process(Key::Esc);
        engine.clear_context();
        engine.set_surrounding_context(SurroundingContext::left_only(&case.context));
        let mut scorer = NeuralScorer::new(Arc::clone(model), MODEL_REVISION);

        let keys: Vec<char> = case.pinyin.chars().collect();
        let final_key = keys.len().saturating_sub(1);
        for (key_index, ch) in keys.iter().enumerate() {
            let is_final = key_index == final_key;
            let observation = replay_key(
                &mut engine,
                &mut scorer,
                crate::typing::key_of(*ch),
                &case.expected,
                is_final,
                fusion,
                &cost,
            );
            let row = row_value(idx, case, key_index, is_final, &observation);
            serde_json::to_writer(&mut out, &row)
                .map_err(|err| format!("写 {}: {err}", path.display()))?;
            out.write_all(b"\n")
                .map_err(|err| format!("写 {}: {err}", path.display()))?;
            // 逐行刷盘:诊断中途被终止也能保留已经完成的按键。
            out.flush()
                .map_err(|err| format!("刷 {}: {err}", path.display()))?;
        }
    }
    Ok(())
}

/// 同步模拟一次按键;顺序对齐生产 `sync_rerank::apply`。
fn replay_key(
    engine: &mut Engine,
    scorer: &mut NeuralScorer,
    key: Key,
    expected: &str,
    is_final: bool,
    fusion: &RankFusion,
    config: &CostBudgetConfig,
) -> KeyObservation {
    // 探针窗口只覆盖本键:清零放在按键计时之前,前几键的累计不会漏进来。
    #[cfg(feature = "perf-metrics")]
    perf::reset();
    // 每个按键从 process 之前重新起算,不继承上一键的截止线。
    let started = Instant::now();
    let tick = Instant::now();
    engine.process(key);
    let base_us = elapsed_us(tick);
    // 快照在 `base_us` 冻结之后读:读取自身不进基础耗时,只落在未计入部分。
    #[cfg(feature = "perf-metrics")]
    let base_profile = Some(perf::snapshot());
    let deadline = started + Duration::from_micros(SYNC_RERANK_DEADLINE_US);

    let mut observation = KeyObservation {
        // 每个分支都会覆盖;先放一个不可能被静默引用的占位。
        status: KeyStatus::NoFrame,
        timings: Timings {
            base_us,
            ..Timings::default()
        },
        budget: None,
        admitted: None,
        tree_applied: None,
        gold: is_final.then(GoldFacts::default),
        #[cfg(feature = "perf-metrics")]
        base_profile,
    };

    // 生产在任何预算或造帧动作之前先看组合;没有组合,这一键就没有帧。
    if engine.composition().is_none() {
        return finish(
            observation,
            engine,
            Audit::none(),
            expected,
            is_final,
            started,
        );
    }

    // 造帧前预算检查:不足就回到基础结果。本路径没有帧,也不补造。
    if budget_for_cost_remaining_us(remaining_us(deadline, Instant::now()), config).is_none() {
        observation.status = KeyStatus::BudgetSkipBefore;
        return finish(
            observation,
            engine,
            Audit::none(),
            expected,
            is_final,
            started,
        );
    }

    let tick = Instant::now();
    let frame = engine.prepare_ranking_frame();
    observation.timings.frame_us = Some(elapsed_us(tick));
    let Some(frame) = frame else {
        observation.status = KeyStatus::NoFrame;
        return finish(
            observation,
            engine,
            Audit::none(),
            expected,
            is_final,
            started,
        );
    };

    // 造帧也花时间:提交评分前用真正的剩余时间重算预算。
    let Some(budget) = budget_for_cost_remaining_us(remaining_us(deadline, Instant::now()), config)
    else {
        observation.status = KeyStatus::BudgetSkipAfter;
        // 帧已经存在,池事实仍可审计;准入没跑,准入事实保持 null。
        return finish(
            observation,
            engine,
            Audit {
                frame_ready: true,
                plan: None,
                report: None,
            },
            expected,
            is_final,
            started,
        );
    };
    observation.budget = Some(budget);

    // 准入只计时准入本身;候选构造与末键事实检查都在计时之外。
    let tick = Instant::now();
    let plan = admit_candidates(&frame.pool, &frame.base_scores, &budget);
    observation.timings.admission_us = Some(elapsed_us(tick));
    let audit_plan = Audit {
        frame_ready: true,
        plan: Some(&plan),
        report: None,
    };
    if plan.is_empty() {
        observation.admitted = Some(0);
        observation.status = KeyStatus::Empty;
        return finish(observation, engine, audit_plan, expected, is_final, started);
    }

    // 与生产相同:准入名单直接 map 成候选,不先收集一份 id 列表。
    let candidates: Vec<ScoreCandidate> = plan
        .ids()
        .filter_map(|id| {
            let entry = frame.pool.get(id)?;
            let mut scored = ScoreCandidate::new(id, entry.text.clone());
            if entry.dictionary.trusted_reading && entry.reading.edits == 0 {
                scored = scored.trusted();
            }
            if entry.placement.is_protected() {
                scored = scored.locked();
            }
            Some(scored)
        })
        .collect();
    observation.admitted = Some(candidates.len());
    if candidates.is_empty() {
        observation.status = KeyStatus::Empty;
        return finish(observation, engine, audit_plan, expected, is_final, started);
    }

    // 同生产 `sync_rerank::apply`:候选 move 进请求,字段逐一照抄。
    let score_deadline = scoring_deadline(deadline, started, config);
    let request = ScoreRequest {
        frame_identity: frame.frame_identity(),
        context: frame.context.clone(),
        candidates,
        // 右文续写由预算决定:正常批次才开。
        capabilities: ModelCapabilities {
            supports_right_context: true,
            ..ModelCapabilities::default()
        },
        budget,
        edit_intent: frame.context.edit_intent,
        input_raw: frame.input_frame.raw.clone(),
    };
    // 生产靠回包超时判迟到;这里同步调用,所以请求构造完成后先判一次。
    if score_timed_out(Instant::now(), score_deadline) {
        observation.status = KeyStatus::Late;
        return finish(observation, engine, audit_plan, expected, is_final, started);
    }

    // 同步模拟不提前等待:请求构造后评分窗口已过就直接判迟到,不调用模型;
    // 否则调用模型并记录真实耗时,回包后再按原融合预留判定迟到、整批丢弃。
    let tick = Instant::now();
    let batch = scorer.score_request(&request);
    observation.timings.score_us = Some(elapsed_us(tick));
    if score_timed_out(Instant::now(), score_deadline) {
        observation.status = KeyStatus::Late;
        return finish(observation, engine, audit_plan, expected, is_final, started);
    }

    // 与 `apply_score_batch` 共用同一条底层代码,只为拿到 `tree_applied` 和
    // 发布前第一名。
    let tick = Instant::now();
    let report = engine.apply_score_batch_with_report(frame, Some(&batch), fusion);
    observation.timings.fusion_us = Some(elapsed_us(tick));
    observation.status = if report.applied {
        KeyStatus::Applied
    } else {
        KeyStatus::Rejected
    };
    observation.tree_applied = Some(report.tree_applied);
    finish(
        observation,
        engine,
        Audit {
            frame_ready: true,
            plan: Some(&plan),
            report: Some(&report),
        },
        expected,
        is_final,
        started,
    )
}

/// 计时结束后的事实来源:池、准入计划与评分报告都只在 `total_us` 冻结后读取。
#[derive(Clone, Copy)]
struct Audit<'a> {
    /// 本键是否真的造出了帧;造帧前就回退的路径没有帧,池事实必须保持 null。
    frame_ready: bool,
    plan: Option<&'a AdmissionPlan>,
    report: Option<&'a ScoreBatchApplyReport>,
}

impl<'a> Audit<'a> {
    const fn none() -> Self {
        Self {
            frame_ready: false,
            plan: None,
            report: None,
        }
    }
}

/// 收尾:所有路径先冻结总耗时,末键再从引擎保留的帧与计划审计事实。
///
/// 审计只读,不造新帧、不重跑准入;迟到的批次也照样能看到本键的池与准入。
fn finish(
    mut observation: KeyObservation,
    engine: &Engine,
    audit: Audit<'_>,
    expected: &str,
    is_final: bool,
    started: Instant,
) -> KeyObservation {
    // 先冻结总耗时:下面任何事实读取都不再计入本键。
    observation.timings.total_us = elapsed_us(started);
    if !is_final {
        return observation;
    }
    let gold = observation.gold.get_or_insert_with(GoldFacts::default);
    // 池来自引擎留下的那一帧(发布前后是同一帧),绝不额外造帧。
    if audit.frame_ready {
        if let Some(frame) = engine.bench_rank_frame() {
            gold.in_pool = Some(pool_contains(&frame.pool, expected));
            if let Some(plan) = audit.plan {
                gold.admitted = Some(admitted_contains(&frame.pool, plan, expected));
            }
        }
    }
    // 0 基名次:发布后的候选;没有应用批次时就是基础结果。
    gold.final_rank = super::rank_of(&engine.candidates(), expected);
    if let Some(report) = audit.report {
        gold.pre_publish_top1_correct = report
            .pre_publish_top1
            .as_deref()
            .map(|top| top == expected);
    }
    observation
}

fn pool_contains(pool: &CandidatePool, expected: &str) -> bool {
    pool.iter().any(|candidate| candidate.text == expected)
}

fn admitted_contains(pool: &CandidatePool, plan: &AdmissionPlan, expected: &str) -> bool {
    plan.ids().any(|id| {
        pool.get(id)
            .is_some_and(|candidate| candidate.text == expected)
    })
}

fn row_value(
    idx: usize,
    case: &Case,
    key_index: usize,
    is_final: bool,
    observation: &KeyObservation,
) -> Value {
    let budget = observation.budget.map(|budget| {
        json!({
            "max_candidates": budget.max_candidates,
            "max_trie_nodes": budget.max_trie_nodes,
            "remaining_us": budget.remaining_us,
            "allow_right_context": budget.allow_right_context,
        })
    });
    let mut row = json!({
        "idx": idx,
        "category": case.category,
        "key_index": key_index,
        "is_final": is_final,
        "base_us": observation.timings.base_us,
        "frame_us": observation.timings.frame_us,
        "admission_us": observation.timings.admission_us,
        "score_us": observation.timings.score_us,
        "fusion_us": observation.timings.fusion_us,
        "total_us": observation.timings.total_us,
        "status": observation.status.as_str(),
        "budget": budget,
        "admitted": observation.admitted,
        "tree_applied": observation.tree_applied,
    });
    #[cfg(feature = "perf-metrics")]
    if let Some(profile) = observation.base_profile.as_ref() {
        row["base_profile"] = base_profile_value(profile);
    }
    if is_final {
        if let Some(gold) = observation.gold.as_ref() {
            row["gold_in_pool"] = json!(gold.in_pool);
            row["gold_admitted"] = json!(gold.admitted);
            // 字段名自带口径:名次从 0 开始。
            row["final_rank_0based"] = json!(gold.final_rank);
            row["pre_publish_top1_correct"] = json!(gold.pre_publish_top1_correct);
        }
    }
    row
}

/// 把一维 ns 数组按公开名字表压成对象;名字缺失的位置不写,绝不臆造下标名。
#[cfg(feature = "perf-metrics")]
fn named_ns(values: &[u64], names: &[&str]) -> Value {
    let mut map = serde_json::Map::with_capacity(names.len());
    for (at, name) in names.iter().enumerate() {
        if let Some(value) = values.get(at) {
            map.insert((*name).to_owned(), json!(value));
        }
    }
    Value::Object(map)
}

/// 本键解码探针明细,只含数值:阶段/子项 ns、扩展开销与复用/重建工作计数。
///
/// 这里全部是互斥计时或计数,不做任何跨字段相加;`stage_ns` 之和只是阶段账,
/// 与 `base_us` 的差额(未计入部分)留给汇总口径处理。
#[cfg(feature = "perf-metrics")]
fn base_profile_value(profile: &PerfSnapshot) -> Value {
    json!({
        "stage_ns": named_ns(&profile.stage_ns, &STAGE_NAMES),
        "phase_ns": named_ns(&profile.phase_ns, &BASE_PHASE_NAMES),
        "gain_phase_ns": named_ns(&profile.gain_phase_ns, &GAIN_PHASE_NAMES),
        "detail_ns": named_ns(&profile.detail_ns, &DETAIL_NAMES),
        "columns": profile.columns,
        "last_columns": profile.last_columns,
        "nodes": profile.nodes,
        "expansions": profile.expansions,
        "max_expansion": profile.max_expansion,
        "gain_calls": profile.gain_calls,
        "score_calls": profile.score_calls,
        "score_chars": profile.score_chars,
        "work": {
            "decodes": profile.work.decodes,
            "reused_columns": profile.work.reused_columns,
            "rebuilt_columns": profile.work.rebuilt_columns,
            "truncated_reenumerations": profile.work.truncated_reenumerations,
            "last_column_hits": profile.work.last_column_hits,
            "last_column_misses": profile.work.last_column_misses,
        },
    })
}

/// 距离绝对截止线还剩多少微秒,与生产 `remaining_us` 同口径。
fn remaining_us(deadline: Instant, now: Instant) -> u64 {
    u64::try_from(deadline.saturating_duration_since(now).as_micros()).unwrap_or(u64::MAX)
}

/// 评分专用截止线:绝对截止线减去融合预留,且绝不早于按键起点。
///
/// 与 `sync_rerank::scoring_deadline` 逐字同义;`fusion_reserve_us` 仍是
/// `CostBudgetConfig::production_ar()` 的既有值,本模式不新增预留。
fn scoring_deadline(deadline: Instant, started: Instant, config: &CostBudgetConfig) -> Instant {
    deadline
        .checked_sub(Duration::from_micros(config.fusion_reserve_us))
        .unwrap_or(started)
        .max(started)
}

/// 生产 `recv_deadline` 的回包检查:`now >= deadline` 即超时。
fn score_timed_out(now: Instant, score_deadline: Instant) -> bool {
    now >= score_deadline
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case() -> Case {
        Case {
            category: "synthetic".to_owned(),
            pinyin: "a".to_owned(),
            expected: "甲".to_owned(),
            context: String::new(),
        }
    }

    #[test]
    fn budget_rejects_one_microsecond_before_the_minimum_score_window() {
        let config = CostBudgetConfig::production_ar();
        let minimum = config.fusion_reserve_us + config.min_score_us;
        assert!(
            budget_for_cost_remaining_us(minimum - 1, &config).is_none(),
            "低于融合预留 + 最小评分窗口必须回退"
        );
        let budget = budget_for_cost_remaining_us(minimum, &config).expect("刚好达到下限");
        assert_eq!(
            u64::from(budget.remaining_us),
            minimum - config.fusion_reserve_us,
            "评分预算必须扣掉融合预留"
        );
    }

    #[test]
    fn scoring_deadline_keeps_the_fusion_reserve_and_clamps_to_start() {
        let config = CostBudgetConfig::production_ar();
        let started = Instant::now();
        let deadline = started + Duration::from_micros(SYNC_RERANK_DEADLINE_US);
        assert_eq!(
            scoring_deadline(deadline, started, &config),
            deadline - Duration::from_micros(config.fusion_reserve_us)
        );
        let tight = started + Duration::from_micros(config.fusion_reserve_us);
        assert_eq!(scoring_deadline(tight, started, &config), started);
        assert_eq!(
            scoring_deadline(
                started + Duration::from_micros(config.fusion_reserve_us - 1),
                started,
                &config
            ),
            started
        );
    }

    #[test]
    fn a_batch_at_the_scoring_deadline_is_late_but_one_nanosecond_earlier_is_not() {
        let score_deadline = Instant::now();
        assert!(score_timed_out(score_deadline, score_deadline));
        assert!(!score_timed_out(
            score_deadline - Duration::from_nanos(1),
            score_deadline
        ));
    }

    /// 真实路径:合成词库 + 真实引擎帧/准入/报告,验证计时结束后的审计。
    fn synthetic_engine() -> Engine {
        let (dict, bad) = Dictionary::from_text("甲\t100\tjia\n乙\t50\tyi\n");
        assert_eq!(bad, 0, "合成词库不应有坏行");
        let mut engine = Engine::new(Arc::new(dict), replay_config());
        for ch in "jia".chars() {
            engine.process(crate::typing::key_of(ch));
        }
        engine
    }

    #[test]
    fn real_path_audit_reads_pool_plan_and_report_after_total_is_frozen() {
        let mut engine = synthetic_engine();
        let frame = engine.prepare_ranking_frame().expect("合成输入必须造出帧");
        let budget = budget_for_cost_remaining_us(
            SYNC_RERANK_DEADLINE_US,
            &CostBudgetConfig::production_ar(),
        )
        .expect("12ms 必须满足最小评分窗口");
        let plan = admit_candidates(&frame.pool, &frame.base_scores, &budget);
        assert!(!plan.is_empty(), "合成目标必须进入准入名单");
        let report = engine.apply_score_batch_with_report(frame, None, &RankFusion::baseline());
        assert!(report.applied, "无批次的基线路径仍应发布");
        assert!(!report.tree_applied, "没有融合模型时树不参与");

        let started = Instant::now() - Duration::from_micros(1_500);
        let observation = finish(
            KeyObservation {
                status: KeyStatus::Applied,
                timings: Timings::default(),
                budget: Some(budget),
                admitted: Some(plan.len()),
                tree_applied: Some(report.tree_applied),
                gold: Some(GoldFacts::default()),
                #[cfg(feature = "perf-metrics")]
                base_profile: None,
            },
            &engine,
            Audit {
                frame_ready: true,
                plan: Some(&plan),
                report: Some(&report),
            },
            "甲",
            true,
            started,
        );
        assert!(
            observation.timings.total_us >= 1_500,
            "总耗时必须在审计之前冻结"
        );
        let gold = observation.gold.expect("末键必须有事实");
        assert_eq!(gold.in_pool, Some(true));
        assert_eq!(gold.admitted, Some(true));
        assert_eq!(gold.final_rank, Some(0));
        assert_eq!(gold.pre_publish_top1_correct, Some(true));
        assert_eq!(observation.tree_applied, Some(false));
    }

    #[test]
    fn paths_without_a_frame_or_plan_keep_the_audit_facts_null() {
        let mut engine = synthetic_engine();
        let _frame = engine.prepare_ranking_frame().expect("合成输入必须造出帧");
        let observation = finish(
            KeyObservation {
                status: KeyStatus::BudgetSkipBefore,
                timings: Timings::default(),
                budget: None,
                admitted: None,
                tree_applied: None,
                gold: Some(GoldFacts::default()),
                #[cfg(feature = "perf-metrics")]
                base_profile: None,
            },
            &engine,
            Audit::none(),
            "甲",
            true,
            Instant::now(),
        );
        let gold = observation.gold.expect("末键必须有事实");
        assert_eq!(gold.in_pool, None, "造帧前回退不得读取任何帧");
        assert_eq!(gold.admitted, None, "没有准入计划时不得给出准入事实");
        assert_eq!(gold.pre_publish_top1_correct, None, "没有报告时为 null");

        // 帧存在但准入没跑:池事实可用,准入事实仍为 null。
        let observation = finish(
            KeyObservation {
                status: KeyStatus::BudgetSkipAfter,
                timings: Timings::default(),
                budget: None,
                admitted: None,
                tree_applied: None,
                gold: Some(GoldFacts::default()),
                #[cfg(feature = "perf-metrics")]
                base_profile: None,
            },
            &engine,
            Audit {
                frame_ready: true,
                plan: None,
                report: None,
            },
            "甲",
            true,
            Instant::now(),
        );
        let gold = observation.gold.expect("末键必须有事实");
        assert_eq!(gold.in_pool, Some(true));
        assert_eq!(gold.admitted, None);
        assert_eq!(gold.pre_publish_top1_correct, None);
    }

    #[test]
    fn final_key_facts_distinguish_unobserved_null_from_false() {
        let case = case();
        let observation = KeyObservation {
            status: KeyStatus::BudgetSkipBefore,
            timings: Timings {
                base_us: 1,
                total_us: 2,
                ..Timings::default()
            },
            budget: None,
            admitted: None,
            tree_applied: None,
            gold: Some(GoldFacts::default()),
            #[cfg(feature = "perf-metrics")]
            base_profile: None,
        };
        let row = row_value(3, &case, 0, true, &observation);
        assert_eq!(row["status"].as_str(), Some("budget_skip_before"));
        assert!(row["gold_in_pool"].is_null());
        assert!(row["gold_admitted"].is_null());
        assert!(row["final_rank_0based"].is_null());
        assert!(row["pre_publish_top1_correct"].is_null());
        assert!(row["budget"].is_null());
        assert!(row["admitted"].is_null());
        assert!(row["tree_applied"].is_null());

        let mut observed = row_value(3, &case, 0, true, &observation);
        observed["gold_in_pool"] = json!(false);
        observed["gold_admitted"] = json!(false);
        observed["final_rank_0based"] = json!(0);
        assert_eq!(observed["gold_in_pool"], json!(false));
        assert_eq!(observed["gold_admitted"], json!(false));
        assert_eq!(observed["final_rank_0based"], json!(0));
    }

    #[test]
    fn non_final_rows_omit_the_final_key_facts() {
        let case = case();
        let observation = KeyObservation {
            status: KeyStatus::Applied,
            timings: Timings {
                base_us: 1,
                total_us: 2,
                ..Timings::default()
            },
            budget: None,
            admitted: Some(1),
            tree_applied: Some(false),
            gold: None,
            #[cfg(feature = "perf-metrics")]
            base_profile: None,
        };
        let row = row_value(0, &case, 0, false, &observation);
        assert!(row.get("gold_in_pool").is_none());
        assert!(row.get("gold_admitted").is_none());
        assert!(row.get("final_rank_0based").is_none());
        assert_eq!(row["admitted"], json!(1));
        assert_eq!(row["tree_applied"], json!(false));
    }

    /// 真实路径:`perf::reset` 后按键、`base_us` 冻结后取快照;计数器只增不减。
    #[cfg(feature = "perf-metrics")]
    #[test]
    fn key_replay_probe_window_starts_clean_and_captures_after_process() {
        let (dict, bad) = Dictionary::from_text("甲\t100\tjia\n乙\t50\tyi\n");
        assert_eq!(bad, 0, "合成词库不应有坏行");
        let mut engine = Engine::new(Arc::new(dict), replay_config());
        for ch in "ji".chars() {
            engine.process(crate::typing::key_of(ch));
        }

        // 与 replay_key 相同顺序:按键前清零,process 之后取快照。
        perf::reset();
        let before = perf::snapshot();
        let tick = Instant::now();
        engine.process(crate::typing::key_of('a'));
        // 只复现 `replay_key` 的顺序:计时窗口先冻结,探针读取落在它之后;
        // 机器速度千差万别,这里不对 `base_us` 的绝对值作断言。
        let _base_us = elapsed_us(tick);
        let after = perf::snapshot();

        assert!(
            after.stage_ns.iter().sum::<u64>() > before.stage_ns.iter().sum::<u64>(),
            "一整个音节必须留下阶段计时"
        );
        // 计数只增:清零放在按键之前,清零后到 `before` 之间没有本线程的 process。
        // 同模块其它用例可能并行落计数器,所以这里只断言单调增长的下界,不求相等。
        assert!(after.expansions >= before.expansions);
        assert!(after.gain_calls >= before.gain_calls);
        assert!(
            after.work.decodes >= before.work.decodes + 1,
            "每键必须至少解码一次"
        );
        assert!(
            after.work.reused_columns + after.work.rebuilt_columns
                >= before.work.reused_columns + before.work.rebuilt_columns + 1,
            "复用列与重建列必须覆盖本键的每一列"
        );
    }

    /// 探针关闭时 JSONL 不得多出 `base_profile`,避免探针版与正式版混池。
    #[cfg(not(feature = "perf-metrics"))]
    #[test]
    fn key_replay_without_the_feature_has_no_base_profile_field() {
        let case = case();
        let observation = KeyObservation {
            status: KeyStatus::Applied,
            timings: Timings::default(),
            budget: None,
            admitted: None,
            tree_applied: None,
            gold: None,
        };
        let row = row_value(0, &case, 0, false, &observation);
        assert!(
            row.get("base_profile").is_none(),
            "特性关闭时必须与旧输出逐字段一致"
        );
    }

    /// 每一层叶子都必须是数值,且绝不能把输入/期望原文带进探针。
    #[cfg(feature = "perf-metrics")]
    fn assert_numeric_leaves(value: &Value, path: &str) {
        match value {
            Value::Object(map) => {
                assert!(!map.is_empty(), "{path} 不得是空对象");
                for (key, child) in map {
                    assert_numeric_leaves(child, &format!("{path}.{key}"));
                }
            }
            Value::Array(items) => {
                for (at, child) in items.iter().enumerate() {
                    assert_numeric_leaves(child, &format!("{path}[{at}]"));
                }
            }
            Value::Number(_) => {}
            other => panic!("{path} 不是数值: {other}"),
        }
    }

    #[cfg(feature = "perf-metrics")]
    #[test]
    fn key_replay_base_profile_is_numeric_and_named_by_the_core_tables() {
        let profile = PerfSnapshot {
            stage_ns: [7; lueying_core::perf::STAGE_COUNT],
            detail_ns: [5; lueying_core::perf::DETAIL_COUNT],
            phase_ns: [3; 6],
            gain_phase_ns: [2; 4],
            columns: 11,
            last_columns: 1,
            nodes: 12,
            expansions: 13,
            max_expansion: 4,
            gain_calls: 14,
            score_calls: 15,
            score_chars: 16,
            work: lueying_core::perf::WorkSnapshot {
                decodes: 1,
                reused_columns: 10,
                rebuilt_columns: 1,
                truncated_reenumerations: 0,
                last_column_hits: 1,
                last_column_misses: 0,
            },
            ..PerfSnapshot::default()
        };
        let value = base_profile_value(&profile);
        assert_numeric_leaves(&value, "base_profile");

        for name in STAGE_NAMES {
            assert_eq!(
                value["stage_ns"][name],
                json!(7),
                "阶段名必须按 STAGE_NAMES"
            );
        }
        assert_eq!(
            value["stage_ns"].as_object().map(|map| map.len()),
            Some(lueying_core::perf::STAGE_COUNT)
        );
        assert_eq!(
            value["detail_ns"].as_object().map(|map| map.len()),
            Some(lueying_core::perf::DETAIL_COUNT)
        );
        assert_eq!(
            value["phase_ns"].as_object().map(|map| map.len()),
            Some(BASE_PHASE_NAMES.len())
        );
        assert_eq!(value["phase_ns"]["gain"], json!(3));
        assert_eq!(value["gain_phase_ns"]["assemble_loop"], json!(2));
        assert_eq!(value["detail_ns"]["cand_full_build"], json!(5));
        assert_eq!(value["nodes"], json!(12));
        assert_eq!(value["expansions"], json!(13));
        assert_eq!(value["gain_calls"], json!(14));
        assert_eq!(value["work"]["reused_columns"], json!(10));
        assert_eq!(value["work"]["rebuilt_columns"], json!(1));
        assert_eq!(value["work"]["decodes"], json!(1));
        assert_eq!(value["work"]["last_column_hits"], json!(1));
        assert_eq!(value["work"]["truncated_reenumerations"], json!(0));

        // 一行完整输出里探针只贡献数值:整棵 `base_profile` 没有任何字符串叶子,
        // 自然也不会带出 category/输入/期望原文。
        let observation = KeyObservation {
            status: KeyStatus::Applied,
            timings: Timings {
                base_us: 900,
                total_us: 1_200,
                ..Timings::default()
            },
            budget: None,
            admitted: Some(3),
            tree_applied: Some(true),
            gold: None,
            base_profile: Some(profile),
        };
        let row = row_value(2, &case(), 0, false, &observation);
        assert!(row.get("base_profile").is_some());
        let text = serde_json::to_string(&row["base_profile"]).expect("探针必须可序列化");
        for raw in ["甲", "jia", "synthetic"] {
            assert!(!text.contains(raw), "探针不得写出原文: {raw}");
        }
        assert_numeric_leaves(&row["base_profile"], "row.base_profile");
    }
}
