//! Experimental single-stage zero-settle Pareto measurements.
//!
//! This module is deliberately benchmark-only: production model choice and settled
//! scheduling stay in `prod_order`/`session`; these arms replay one explicit 8M pass
//! with a caller-supplied comparison budget.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use flate2::Compression;
use flate2::write::GzEncoder;
use lueying_core::{Engine, Event, Fuzzy, Key, session};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_rerank::decision::DecisionHead;
use lueying_rerank::{Model, RealtimeRank, Rerank, UnifiedDecision};
use serde_json::json;

use crate::{bench, rerank, shared};

const BUDGETS: [(&str, (usize, usize), bool); 5] = [
    ("rt-32", (32, 144), false),
    ("rt-64", (64, 256), false),
    ("rt-96", (96, 384), false),
    ("rt-192", (192, 768), false),
    ("rt-pf384", (96, 384), true),
];

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|at| args.get(at + 1))
        .map(String::as_str)
}

type Inputs = (Arc<Dictionary>, Option<Arc<Gram>>, rerank::Models);

fn load_inputs(args: &[String]) -> Result<Inputs, String> {
    let (Some(dict_path), Some(rerank_dir)) = (value(args, "--dict"), value(args, "--rerank-dir"))
    else {
        return Err("需要 --dict 与 --rerank-dir".into());
    };
    let (dict, _) = Dictionary::from_path(Path::new(dict_path))
        .map_err(|err| format!("{dict_path}: {err:?}"))?;
    let gram = value(args, "--gram")
        .map(|path| Gram::open(Path::new(path)).map(Arc::new))
        .transpose()
        .map_err(|err| format!("{err:?}"))?;
    let mut models = rerank::load(Path::new(rerank_dir))?;
    if let Some(model_file) = value(args, "--model-file") {
        let bytes = std::fs::read(model_file).map_err(|err| format!("{model_file}: {err}"))?;
        models.four = Model::load(&bytes).map_err(|err| format!("{model_file}: {err}"))?;
    }
    Ok((Arc::new(dict), gram, models))
}

fn prepared(dict: &Arc<Dictionary>, gram: &Option<Arc<Gram>>, case: &shared::Case<'_>) -> Engine {
    let mut engine = bench::make_engine(dict, gram, Fuzzy::auto());
    engine.set_learning(false);
    if case.context.is_empty() {
        engine.clear_context();
    } else {
        engine.set_context(case.context);
    }
    engine
}

fn typed(dict: &Arc<Dictionary>, gram: &Option<Arc<Gram>>, case: &shared::Case<'_>) -> Engine {
    let mut engine = prepared(dict, gram, case);
    for c in case.input.chars() {
        engine.process(crate::typing::key_of(c));
    }
    engine
}

fn realtime(
    scorer: &mut Rerank,
    filter: &mut Rerank,
    snapshot: &session::Snapshot,
    budget: (usize, usize),
    use_prefilter: bool,
) -> RealtimeRank {
    let texts: Vec<&str> = snapshot.texts.iter().map(String::as_str).collect();
    let left = snapshot.adjacent_word.as_deref();
    if use_prefilter && !snapshot.context.is_empty() {
        scorer.rank_realtime_budget(
            &snapshot.context,
            &texts,
            &snapshot.facts,
            left,
            budget,
            Some(filter),
        )
    } else {
        scorer.rank_realtime_budget(
            &snapshot.context,
            &texts,
            &snapshot.facts,
            left,
            budget,
            None,
        )
    }
}

fn apply_realtime(engine: &mut Engine, rank: &RealtimeRank, full_reorder: bool) {
    if full_reorder && rank.order.len() >= 2 {
        engine.reorder_candidates(&rank.order);
        return;
    }
    if let Some(index) = rank.promote {
        engine.promote(index);
    } else if !full_reorder && rank.order.first().is_some_and(|&index| index != 0) {
        engine.promote(rank.order[0]);
    }
}

fn apply_both(engine: &mut Engine, four: &mut Rerank, five: &mut Rerank, filter: &mut Rerank) {
    if session::pinned_candidates(engine) {
        return;
    }
    if let Some(raw) = session::snapshot(engine)
        && session::sync_worthwhile(&raw)
    {
        let order = session::rank_context(four, &raw);
        if !order.is_sorted() {
            engine.reorder_candidates(&order);
        }
    }
    let Some(snap) = session::snapshot(engine) else {
        return;
    };
    if snap.context.is_empty() {
        if let Some(index) = session::decide_settled(five, &snap) {
            engine.promote(index);
        }
    } else {
        let order = session::rank_context_prefiltered(five, filter, &snap);
        if !order.is_sorted() {
            engine.reorder_candidates(&order);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Stat {
    total: usize,
    top1: usize,
    page1: usize,
}

impl Stat {
    fn add(&mut self, top1: bool, page1: bool) {
        self.total += 1;
        self.top1 += usize::from(top1);
        self.page1 += usize::from(page1);
    }

    fn json(self) -> serde_json::Value {
        json!({
            "total": self.total,
            "top1": self.top1,
            "page1": self.page1,
            "top1_pct": 100.0 * self.top1 as f64 / self.total.max(1) as f64,
            "page1_pct": 100.0 * self.page1 as f64 / self.total.max(1) as f64,
        })
    }
}

#[derive(Default)]
struct SplitStat {
    all: Stat,
    context: Stat,
    empty: Stat,
}

impl SplitStat {
    fn add(&mut self, empty: bool, top1: bool, page1: bool) {
        self.all.add(top1, page1);
        if empty {
            self.empty.add(top1, page1);
        } else {
            self.context.add(top1, page1);
        }
    }

    fn json(&self) -> serde_json::Value {
        json!({"all": self.all.json(), "context": self.context.json(), "empty": self.empty.json()})
    }
}

#[derive(Default)]
struct ArmStat {
    full_reorder: SplitStat,
    empty_head_only: SplitStat,
}

fn hits(engine: &Engine, expected: &str) -> (bool, bool) {
    let gold = bench::normalize(expected);
    let eval = bench::eval_texts(engine);
    let top1 = eval
        .first()
        .is_some_and(|text| bench::matches_normalized(text, &gold));
    let page1 = engine
        .candidates()
        .iter()
        .take(engine.page_size().max(1))
        .any(|text| bench::matches_normalized(text, &gold));
    (top1, page1)
}

fn hits_adaptive(engine: &Engine, expected: &str) -> (bool, bool) {
    let gold = bench::normalize(expected);
    let eval = bench::eval_texts(engine);
    let top1 = eval
        .first()
        .is_some_and(|text| bench::matches_normalized(text, &gold));
    let page = shared::strip_page_size(engine);
    let page1 = engine
        .candidates()
        .iter()
        .take(page)
        .any(|text| bench::matches_normalized(text, &gold));
    (top1, page1)
}

struct AccuracyOutcome {
    arm: &'static str,
    empty: bool,
    full: (bool, bool),
    empty_head: Option<(bool, bool)>,
}

fn selected_arms(args: &[String]) -> Result<(Vec<usize>, bool), String> {
    let Some(spec) = value(args, "--arms") else {
        return Ok(((0..BUDGETS.len()).collect(), true));
    };
    let mut budgets = Vec::new();
    let mut both = false;
    for name in spec
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if name == "both" {
            both = true;
        } else if let Some(index) = BUDGETS.iter().position(|(arm, _, _)| *arm == name) {
            budgets.push(index);
        } else {
            return Err(format!("未知 accuracy arm: {name}"));
        }
    }
    Ok((budgets, both))
}

fn accuracy_chunk(
    cases: &[&shared::Case<'_>],
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    models: &rerank::Models,
    production_models: &rerank::Models,
    budget_indexes: &[usize],
    include_both: bool,
) -> Vec<AccuracyOutcome> {
    let mut out = Vec::new();
    // Each worker keeps its inference workspaces across cases and budgets. The cache is
    // part of the deterministic implementation: repeated exact tails are bit-identical
    // whether they are recomputed or resumed, so this changes sweep cost rather than results.
    let mut scorer = Rerank::new(&models.four);
    let mut filter = Rerank::new(&models.four);
    let mut production_four = Rerank::new(&production_models.four);
    let mut production_five = Rerank::new(&production_models.five);
    let mut production_filter = Rerank::new(&production_models.four);
    for &case in cases {
        let empty = case.context.is_empty();
        for &budget_index in budget_indexes {
            let (name, budget, use_prefilter) = BUDGETS[budget_index];
            let probe = typed(dict, gram, case);
            let Some(snap) = session::snapshot(&probe) else {
                continue;
            };
            if session::pinned_candidates(&probe) {
                continue;
            }
            let rank = realtime(&mut scorer, &mut filter, &snap, budget, use_prefilter);
            let mut full = typed(dict, gram, case);
            apply_realtime(&mut full, &rank, true);
            let full_hit = hits(&full, case.expected);
            let empty_head = empty.then(|| {
                let mut head = typed(dict, gram, case);
                apply_realtime(&mut head, &rank, false);
                hits(&head, case.expected)
            });
            out.push(AccuracyOutcome {
                arm: name,
                empty,
                full: full_hit,
                empty_head,
            });
        }
        if include_both {
            let mut production = typed(dict, gram, case);
            apply_both(
                &mut production,
                &mut production_four,
                &mut production_five,
                &mut production_filter,
            );
            let hit = hits(&production, case.expected);
            out.push(AccuracyOutcome {
                arm: "both",
                empty,
                full: hit,
                empty_head: empty.then_some(hit),
            });
        }
    }
    out
}

fn accuracy(args: &[String]) -> Result<(), String> {
    let corpus = value(args, "--corpus").ok_or("accuracy 需要 --corpus")?;
    let out = value(args, "--out").ok_or("accuracy 需要 --out")?;
    let (dict, gram, models) = load_inputs(args)?;
    let production_models = rerank::load(Path::new(
        value(args, "--rerank-dir").unwrap_or("data/rerank"),
    ))?;
    let mut body = String::new();
    for path in corpus.split(',') {
        body.push_str(&std::fs::read_to_string(path).map_err(|err| format!("{path}: {err}"))?);
        body.push('\n');
    }
    let leaked: &'static str = Box::leak(body.into_boxed_str());
    let (cases, malformed) = shared::cases(leaked);
    if cases.is_empty() || malformed != 0 {
        return Err(format!("用例 {} 条，坏行 {malformed}", cases.len()));
    }

    let (budget_indexes, include_both) = selected_arms(args)?;
    let mut arms: BTreeMap<String, ArmStat> = BTreeMap::new();
    for &index in &budget_indexes {
        arms.insert(BUDGETS[index].0.into(), ArmStat::default());
    }
    if include_both {
        arms.insert("both".into(), ArmStat::default());
    }

    let workers = value(args, "--workers")
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(8)
        .max(1);
    // Round-robin shards keep long sentence-heavy stretches from concentrating in one worker.
    let mut shards: Vec<Vec<&shared::Case<'_>>> = (0..workers).map(|_| Vec::new()).collect();
    for (index, case) in cases.iter().enumerate() {
        shards[index % workers].push(case);
    }
    let mut outcomes = Vec::new();
    let budget_indexes = &budget_indexes;
    std::thread::scope(|scope| {
        let handles: Vec<_> = shards
            .iter()
            .map(|chunk| {
                let dict = &dict;
                let gram = &gram;
                let models = &models;
                let production_models = &production_models;
                scope.spawn(move || {
                    accuracy_chunk(
                        chunk,
                        dict,
                        gram,
                        models,
                        production_models,
                        budget_indexes,
                        include_both,
                    )
                })
            })
            .collect();
        for handle in handles {
            let mut worker = handle.join().expect("accuracy worker panicked");
            outcomes.append(&mut worker);
        }
    });
    for outcome in outcomes {
        let stat = arms.get_mut(outcome.arm).unwrap();
        stat.full_reorder
            .add(outcome.empty, outcome.full.0, outcome.full.1);
        if let Some((top1, page1)) = outcome.empty_head {
            stat.empty_head_only.add(true, top1, page1);
        }
    }

    let arms_json: serde_json::Map<_, _> = arms
        .iter()
        .map(|(name, stat)| {
            (
                name.clone(),
                json!({
                    "full_reorder": stat.full_reorder.json(),
                    "empty_head_only": stat.empty_head_only.json(),
                }),
            )
        })
        .collect();
    let result = json!({
        "mode": "accuracy",
        "corpus": corpus,
        "model_file": value(args, "--model-file"),
        "arms_requested": value(args, "--arms"),
        "cases": cases.len(),
        "malformed": malformed,
        "normalization": "她它地得 -> 他他的的",
        "page1_definition": "normalized match anywhere in the raw first engine page",
        "arms": arms_json,
    });
    if let Some(parent) = Path::new(out).parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    std::fs::write(
        out,
        serde_json::to_vec_pretty(&result).map_err(|err| err.to_string())?,
    )
    .map_err(|err| err.to_string())?;
    println!("pareto accuracy: {} 句 → {out}", cases.len());
    Ok(())
}

#[derive(Clone)]
struct UnifiedArm {
    name: String,
    budget: (usize, usize),
    threshold: f32,
}

fn apply_unified(engine: &mut Engine, decision: &lueying_rerank::UnifiedDecision) {
    if decision.order.len() >= 2 {
        let mut slots = decision.order.clone();
        slots.sort_unstable();
        let positions: std::collections::HashMap<usize, usize> = decision
            .order
            .iter()
            .enumerate()
            .map(|(at, &index)| (index, slots[at]))
            .collect();
        let removals: Vec<usize> = decision
            .pruned
            .iter()
            .map(|&index| positions.get(&index).copied().unwrap_or(index))
            .collect();
        engine.reorder_candidates_benchmark(&decision.order);
        if !removals.is_empty() {
            engine.remove_candidates_benchmark(&removals);
        }
    } else if let Some(index) = decision.promote {
        engine.promote(index);
    }
}

#[derive(Default)]
struct UnifiedStat {
    accuracy: SplitStat,
    picks: i64,
    pages: i64,
    completed: usize,
    stuck: usize,
    gold_lost: usize,
    exact_gold_pruned: usize,
    norm_gold_pruned: usize,
    cases_seen: usize,
    pruned: usize,
}

impl UnifiedStat {
    fn add(
        &mut self,
        empty: bool,
        hit: (bool, bool),
        cost: (i64, i64),
        pruned: usize,
        exact_gold_pruned: bool,
        norm_gold_pruned: bool,
    ) {
        self.accuracy.add(empty, hit.0, hit.1);
        self.pruned += pruned;
        self.cases_seen += 1;
        self.exact_gold_pruned += usize::from(exact_gold_pruned);
        self.norm_gold_pruned += usize::from(norm_gold_pruned);
        if cost.0 >= 0 {
            self.picks += cost.0;
            self.pages += cost.1;
            self.completed += 1;
        } else {
            self.stuck += 1;
            self.gold_lost += 1;
        }
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "accuracy": self.accuracy.json(),
            "strip": {
                "completed": self.completed,
                "stuck": self.stuck,
                "picks": self.picks,
                "pages": self.pages,
                "kyss": if self.picks > 0 { self.picks as f64 / (self.picks + self.pages) as f64 } else { 0.0 },
            },
            "gold_lost": self.gold_lost,
            "exact_gold_pruned": self.exact_gold_pruned,
            "norm_gold_pruned": self.norm_gold_pruned,
            "cases_seen": self.cases_seen,
            "candidates_pruned": self.pruned,
        })
    }
}

fn full_flags(engine: &Engine) -> Vec<bool> {
    engine
        .candidates_detailed()
        .iter()
        .map(|candidate| candidate.full)
        .collect()
}

type UnifiedObservation = (String, bool, (bool, bool), (i64, i64), usize, bool, bool);

#[allow(clippy::too_many_arguments)]
fn unified_case(
    case: &shared::Case<'_>,
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    models: &rerank::Models,
    production: &rerank::Models,
    head: Option<&DecisionHead>,
    arms: &[UnifiedArm],
    include_both: bool,
) -> Vec<UnifiedObservation> {
    let mut out = Vec::new();
    let mut unique_budgets: Vec<(usize, usize)> = arms.iter().map(|arm| arm.budget).collect();
    unique_budgets.sort_unstable();
    unique_budgets.dedup();
    let mut scorer = Rerank::new(&models.four);
    let mut production_four = Rerank::new(&production.four);
    let mut production_five = Rerank::new(&production.five);
    let mut production_filter = Rerank::new(&production.four);
    let probe = typed(dict, gram, case);
    if session::pinned_candidates(&probe) {
        return out;
    }
    let Some(snap) = session::snapshot(&probe) else {
        return out;
    };
    let texts: Vec<&str> = snap.texts.iter().map(String::as_str).collect();
    let full = full_flags(&probe);
    let gold = bench::normalize(case.expected);
    let mut budget_decisions: BTreeMap<(usize, usize), lueying_rerank::UnifiedDecision> =
        BTreeMap::new();
    for &budget in &unique_budgets {
        if arms.iter().any(|arm| arm.budget == budget) {
            budget_decisions.insert(
                budget,
                scorer.decide_unified_realtime(
                    &snap.context,
                    &texts,
                    &snap.facts,
                    snap.adjacent_word.as_deref(),
                    budget,
                    &full,
                    head,
                    f32::INFINITY,
                ),
            );
        }
    }
    for arm in arms {
        let base = budget_decisions
            .get(&arm.budget)
            .expect("budget decision was computed");
        let mut decision = lueying_rerank::UnifiedDecision {
            order: base.order.clone(),
            promote: base.promote,
            pruned: base
                .remove_probs
                .iter()
                .filter_map(|&(index, p)| (p >= arm.threshold).then_some(index))
                .collect(),
            remove_probs: Vec::new(),
            compared: base.compared.clone(),
            admitted: base.admitted,
            trie_nodes: base.trie_nodes,
            lm_ms: base.lm_ms,
            head_ms: base.head_ms,
        };
        let mut engine = typed(dict, gram, case);
        apply_unified(&mut engine, &decision);
        let hit = hits_adaptive(&engine, case.expected);
        let cost = shared::input_cost_strip(&mut engine, case.expected);
        let exact_gold_pruned = decision.pruned.iter().any(|&index| {
            probe
                .candidates_detailed()
                .get(index)
                .is_some_and(|candidate| candidate.text == case.expected)
        });
        let norm_gold_pruned = decision.pruned.iter().any(|&index| {
            probe
                .candidates_detailed()
                .get(index)
                .is_some_and(|candidate| bench::matches_normalized(&candidate.text, &gold))
        });
        decision.remove_probs.clear();
        out.push((
            arm.name.clone(),
            case.context.is_empty(),
            hit,
            cost,
            decision.pruned.len(),
            exact_gold_pruned,
            norm_gold_pruned,
        ));
    }
    if include_both {
        let mut production_engine = typed(dict, gram, case);
        apply_both(
            &mut production_engine,
            &mut production_four,
            &mut production_five,
            &mut production_filter,
        );
        let hit = hits_adaptive(&production_engine, case.expected);
        let cost = shared::input_cost_strip(&mut production_engine, case.expected);
        out.push((
            "both".into(),
            case.context.is_empty(),
            hit,
            cost,
            0,
            false,
            false,
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn unified_quality(
    corpus: &str,
    cases: &[&shared::Case<'_>],
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    models: &rerank::Models,
    production: &rerank::Models,
    head: Option<&DecisionHead>,
    workers: usize,
    a001: f32,
    a002: f32,
    include_both: bool,
) -> BTreeMap<String, UnifiedStat> {
    let budgets = [(384, 192), (384, 256), (384, 384), (384, 512)];
    let mut arms = Vec::new();
    for budget in budgets {
        arms.push(UnifiedArm {
            name: format!("trie-{}-prune-off", budget.1),
            budget,
            threshold: f32::INFINITY,
        });
        arms.push(UnifiedArm {
            name: format!("trie-{}-a001", budget.1),
            budget,
            threshold: a001,
        });
        arms.push(UnifiedArm {
            name: format!("trie-{}-a002", budget.1),
            budget,
            threshold: a002,
        });
    }
    let mut shards: Vec<Vec<&shared::Case<'_>>> = (0..workers).map(|_| Vec::new()).collect();
    for (index, case) in cases.iter().enumerate() {
        shards[index % workers].push(case);
    }
    let mut rows = Vec::new();
    let arms_ref = &arms;
    std::thread::scope(|scope| {
        let handles: Vec<_> = shards
            .iter()
            .map(|chunk| {
                scope.spawn(move || {
                    let mut local = Vec::new();
                    for case in chunk {
                        local.extend(unified_case(
                            case,
                            dict,
                            gram,
                            models,
                            production,
                            head,
                            arms_ref,
                            include_both,
                        ));
                    }
                    local
                })
            })
            .collect();
        for handle in handles {
            rows.extend(handle.join().expect("unified worker panicked"));
        }
    });
    let mut stats: BTreeMap<String, UnifiedStat> = arms
        .iter()
        .map(|arm| (arm.name.clone(), UnifiedStat::default()))
        .collect();
    if include_both {
        stats.insert("both".into(), UnifiedStat::default());
    }
    for (name, empty, hit, cost, pruned, exact_gold_pruned, norm_gold_pruned) in rows {
        stats.get_mut(&name).unwrap().add(
            empty,
            hit,
            cost,
            pruned,
            exact_gold_pruned,
            norm_gold_pruned,
        );
    }
    let _ = corpus;
    stats
}

fn unified_latency(
    corpus: &str,
    limit: usize,
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    models: &rerank::Models,
    production: &rerank::Models,
    head: Option<&DecisionHead>,
) -> serde_json::Value {
    let Ok(body) = std::fs::read_to_string(corpus) else {
        return json!({"error": format!("{corpus}: unreadable")});
    };
    let leaked: &'static str = Box::leak(body.into_boxed_str());
    let (cases, _) = shared::cases(leaked);
    let mut result = serde_json::Map::new();
    for (name, budget) in [
        ("trie-192", (384, 192)),
        ("trie-256", (384, 256)),
        ("trie-384", (384, 384)),
        ("trie-512", (384, 512)),
    ] {
        let mut engine = bench::make_engine(dict, gram, Fuzzy::auto());
        engine.set_learning(false);
        let mut scorer = Rerank::new(&models.four);
        let mut model_wall = Vec::new();
        let mut total_wall = Vec::new();
        let mut lm_wall = Vec::new();
        let mut head_wall = Vec::new();
        let mut admitted_rows = Vec::new();
        let mut node_rows = Vec::new();
        for case in cases.iter().take(limit) {
            engine.process(Key::Esc);
            if case.context.is_empty() {
                engine.clear_context();
            } else {
                engine.set_context(case.context);
            }
            for c in case.input.chars() {
                let total_start = Instant::now();
                engine.process(crate::typing::key_of(c));
                if !session::pinned_candidates(&engine)
                    && let Some(snap) = session::snapshot(&engine)
                    && !snap.texts.is_empty()
                {
                    let texts: Vec<&str> = snap.texts.iter().map(String::as_str).collect();
                    let full = full_flags(&engine);
                    let model_start = Instant::now();
                    let decision = scorer.decide_unified_realtime(
                        &snap.context,
                        &texts,
                        &snap.facts,
                        snap.adjacent_word.as_deref(),
                        budget,
                        &full,
                        head,
                        0.800,
                    );
                    model_wall.push(model_start.elapsed().as_secs_f64() * 1000.0);
                    lm_wall.push(decision.lm_ms);
                    head_wall.push(decision.head_ms);
                    admitted_rows.push(decision.admitted as f64);
                    node_rows.push(decision.trie_nodes as f64);
                    apply_unified(&mut engine, &decision);
                }
                total_wall.push(total_start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        result.insert(
            name.into(),
            json!({
                "lm_ms": percentile_rows(&lm_wall),
                "head_ms": percentile_rows(&head_wall),
                "model_only": percentile_rows(&model_wall),
                "engine_plus_model": percentile_rows(&total_wall),
                "admitted_cands": percentile_rows(&admitted_rows),
                "trie_nodes": percentile_rows(&node_rows),
                "keystrokes": total_wall.len(),
            }),
        );
    }
    {
        let mut engine = bench::make_engine(dict, gram, Fuzzy::auto());
        engine.set_learning(false);
        let mut scorer = Rerank::new(&production.four);
        let mut model_wall = Vec::new();
        let mut total_wall = Vec::new();
        for case in cases.iter().take(limit) {
            engine.process(Key::Esc);
            if case.context.is_empty() {
                engine.clear_context();
            } else {
                engine.set_context(case.context);
            }
            for c in case.input.chars() {
                let total_start = Instant::now();
                engine.process(crate::typing::key_of(c));
                if !session::pinned_candidates(&engine)
                    && let Some(snap) = session::snapshot(&engine)
                    && !snap.texts.is_empty()
                    && session::sync_worthwhile(&snap)
                {
                    let model_start = Instant::now();
                    let order = session::rank_context(&mut scorer, &snap);
                    model_wall.push(model_start.elapsed().as_secs_f64() * 1000.0);
                    if !order.is_sorted() {
                        engine.reorder_candidates(&order);
                    }
                }
                total_wall.push(total_start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        result.insert(
            "both-input-path".into(),
            json!({
                "model_only": percentile_rows(&model_wall),
                "engine_plus_model": percentile_rows(&total_wall),
                "keystrokes": total_wall.len(),
            }),
        );
    }
    {
        let mut engine = bench::make_engine(dict, gram, Fuzzy::auto());
        engine.set_learning(false);
        let mut scorer = Rerank::new(&production.four);
        let mut filter = Rerank::new(&production.four);
        let mut five = Rerank::new(&production.five);
        let mut model_wall = Vec::new();
        let mut total_wall = Vec::new();
        for case in cases.iter().take(limit) {
            engine.process(Key::Esc);
            if case.context.is_empty() {
                engine.clear_context();
            } else {
                engine.set_context(case.context);
            }
            for c in case.input.chars() {
                let total_start = Instant::now();
                engine.process(crate::typing::key_of(c));
                if !session::pinned_candidates(&engine)
                    && let Some(snap) = session::snapshot(&engine)
                    && !snap.texts.is_empty()
                {
                    let _initial_snapshot = &snap;
                    let model_start = Instant::now();
                    apply_both(&mut engine, &mut scorer, &mut five, &mut filter);
                    model_wall.push(model_start.elapsed().as_secs_f64() * 1000.0);
                }
                total_wall.push(total_start.elapsed().as_secs_f64() * 1000.0);
            }
        }
        result.insert(
            "both".into(),
            json!({
                "model_only": percentile_rows(&model_wall),
                "engine_plus_model": percentile_rows(&total_wall),
                "keystrokes": total_wall.len(),
            }),
        );
    }
    serde_json::Value::Object(result)
}

fn unified(args: &[String]) -> Result<(), String> {
    let corpus = value(args, "--corpus").ok_or("unified 需要 --corpus")?;
    let out = value(args, "--out").ok_or("unified 需要 --out")?;
    let (dict, gram, models) = load_inputs(args)?;
    let production_models = rerank::load(Path::new(
        value(args, "--rerank-dir").unwrap_or("data/rerank"),
    ))?;
    let head = if let Some(path) = value(args, "--head-file") {
        let bytes = std::fs::read(path).map_err(|err| format!("{path}: {err}"))?;
        Some(DecisionHead::load(&bytes).map_err(|err| format!("{path}: {err}"))?)
    } else {
        None
    };
    let workers = value(args, "--workers")
        .and_then(|x| x.parse().ok())
        .unwrap_or(8)
        .max(1);
    let a001 = value(args, "--a001")
        .and_then(|x| x.parse().ok())
        .unwrap_or(0.843);
    let a002 = value(args, "--a002")
        .and_then(|x| x.parse().ok())
        .unwrap_or(0.800);
    let mut datasets = serde_json::Map::new();
    let names: Vec<&str> = value(args, "--dataset-names")
        .map(|x| x.split(';').collect())
        .unwrap_or_default();
    let skip_quality = args.iter().any(|arg| arg == "--skip-quality");
    for (dataset_index, group) in
        corpus
            .split(';')
            .enumerate()
            .take(if skip_quality { 0 } else { usize::MAX })
    {
        let mut body = String::new();
        for path in group.split(',') {
            body.push_str(&std::fs::read_to_string(path).map_err(|err| format!("{path}: {err}"))?);
            body.push('\n');
        }
        let leaked: &'static str = Box::leak(body.into_boxed_str());
        let (cases, malformed) = shared::cases(leaked);
        if cases.is_empty() || malformed != 0 {
            return Err(format!(
                "{group}: 用例 {} 条，坏行 {malformed}",
                cases.len()
            ));
        }
        let case_refs: Vec<&shared::Case<'_>> = cases.iter().collect();
        let include_both = !args.iter().any(|arg| arg == "--skip-both-quality");
        let stats = unified_quality(
            group,
            &case_refs,
            &dict,
            &gram,
            &models,
            &production_models,
            head.as_ref(),
            workers,
            a001,
            a002,
            include_both,
        );
        let arms: serde_json::Map<_, _> =
            stats.iter().map(|(k, v)| (k.clone(), v.json())).collect();
        let first = group.split(',').next().unwrap_or(group);
        let fallback = Path::new(first)
            .file_name()
            .and_then(|x| x.to_str())
            .unwrap_or(first);
        let name = names.get(dataset_index).copied().unwrap_or(fallback);
        datasets.insert(name.into(), json!({"cases": cases.len(), "arms": arms}));
    }
    let model_bytes = value(args, "--model-file")
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let head_bytes = value(args, "--head-file")
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let both_bytes = [
        "rerank-8m.ort",
        "rerank-8m.model.json",
        "rerank-8m.vocab.json",
        "rerank-25m.ort",
        "rerank-25m.model.json",
        "rerank-25m.vocab.json",
    ]
    .iter()
    .map(|name| {
        std::fs::metadata(
            Path::new(value(args, "--rerank-dir").unwrap_or("data/rerank")).join(name),
        )
        .map(|m| m.len())
        .unwrap_or(0)
    })
    .sum::<u64>();
    let latency_corpus = value(args, "--latency-corpus").unwrap_or("dicts/eval-dev-v4.tsv");
    let latency_limit = value(args, "--latency-cases")
        .and_then(|x| x.parse().ok())
        .unwrap_or(100);
    let skip_latency = args.iter().any(|arg| arg == "--skip-latency");
    let latency = if skip_latency {
        json!({})
    } else {
        unified_latency(
            latency_corpus,
            latency_limit,
            &dict,
            &gram,
            &models,
            &production_models,
            head.as_ref(),
        )
    };
    let result = json!({
        "mode": "unified",
        "model_file": value(args, "--model-file"),
        "head_file": value(args, "--head-file"),
        "size_bytes": {"unified": model_bytes + head_bytes, "model": model_bytes, "head": head_bytes, "both_estimate": both_bytes},
        "size_mb": {"unified": (model_bytes + head_bytes) as f64 / 1e6, "both_estimate": both_bytes as f64 / 1e6},
        "datasets": datasets,
        "latency_config": (!skip_latency).then(|| json!({
            "corpus": latency_corpus,
            "case_limit": latency_limit,
            "dict": value(args, "--dict"),
            "gram": value(args, "--gram"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "windows_msvc_abi": cfg!(windows).then_some(cfg!(target_env = "msvc")),
            "timing_scope": "experimental replay inside the benchmark process; engine_plus_model excludes input transport and UI",
        })),
        "latency": latency,
    });
    if let Some(parent) = Path::new(out).parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    std::fs::write(
        out,
        serde_json::to_vec_pretty(&result).map_err(|err| err.to_string())?,
    )
    .map_err(|err| err.to_string())?;
    println!("pareto unified → {out}");
    Ok(())
}

fn parse_budget(args: &[String]) -> Result<(usize, usize), String> {
    let text = value(args, "--budget").unwrap_or("96,384");
    let Some((cand, chars)) = text.split_once(',') else {
        return Err("--budget 需要 <条数>,<字符数>".into());
    };
    let cand = cand
        .parse::<usize>()
        .map_err(|_| format!("非法候选条数: {cand}"))?;
    let chars = chars
        .parse::<usize>()
        .map_err(|_| format!("非法字符预算: {chars}"))?;
    Ok((cand.max(2), chars.max(1)))
}

fn dump_chunk(
    cases: &[&shared::Case<'_>],
    rows: &[usize],
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    models: &rerank::Models,
    budget: (usize, usize),
) -> Vec<(usize, String)> {
    let mut scorer = Rerank::new(&models.four);
    let mut out = Vec::new();
    for (&case, &row) in cases.iter().zip(rows) {
        let engine = typed(dict, gram, case);
        let skip = session::pinned_candidates(&engine);
        let Some(snap) = session::snapshot(&engine) else {
            continue;
        };
        let texts: Vec<&str> = snap.texts.iter().map(String::as_str).collect();
        let detailed = if skip {
            Default::default()
        } else {
            scorer.rank_realtime_detailed(
                &snap.context,
                &texts,
                &snap.facts,
                snap.adjacent_word.as_deref(),
                budget,
                None,
            )
        };
        let candidates = engine.candidates_detailed();
        let pool: Vec<_> = candidates
            .iter()
            .enumerate()
            .map(|(slot, candidate)| {
                let fact = snap.facts.get(slot).copied().unwrap_or_default();
                json!({
                    "slot": slot,
                    "t": candidate.text,
                    "full": candidate.full,
                    "trusted": candidate.trusted,
                    "locked": fact.locked,
                    "edited": fact.edited,
                    "composed": fact.composed,
                    "charwise": fact.charwise,
                    "lexical_evidence": fact.lexical_evidence,
                    "evidence_anchor": fact.evidence_anchor,
                    "sc": fact.score,
                    "ch": fact.channel,
                    "per": fact.personal,
                    "answers_key": fact.answers_key,
                    "eval": candidate.exact,
                    "exact": candidate.exact,
                    "consume": candidate.consume,
                    "quick": candidate.quick,
                    "pinned": candidate.pinned,
                    "rejected": candidate.rejected,
                    "no_learn": candidate.no_learn,
                    "weaker_reading": candidate.weaker_reading,
                    "needs_clause_prefix": candidate.needs_clause_prefix,
                    "attested_context": candidate.attested_context,
                })
            })
            .collect();
        let positions: std::collections::HashMap<usize, usize> = detailed
            .order
            .iter()
            .enumerate()
            .map(|(rank, &index)| (index, rank))
            .collect();
        let scored: Vec<_> = detailed
            .scores
            .iter()
            .map(|score| {
                json!({
                    "slot": score.slot,
                    "index": score.index,
                    "lp": score.lp,
                    "fused": score.fused,
                    "rank": positions.get(&score.index),
                })
            })
            .collect();
        let record = json!({
            "row": row,
            "cat": case.category,
            "key": case.input,
            "ctx": snap.context,
            "expected": case.expected,
            "page_size": engine.page_size(),
            "skip": skip,
            "pool": pool,
            "scored": scored,
            "order": detailed.order,
            "promote": detailed.promote,
        });
        out.push((row, record.to_string()));
    }
    out
}

fn dump_features(args: &[String]) -> Result<(), String> {
    let corpus = value(args, "--corpus").ok_or("dump-features 需要 --corpus")?;
    let out = value(args, "--out").ok_or("dump-features 需要 --out")?;
    let budget = parse_budget(args)?;
    let (dict, gram, models) = load_inputs(args)?;
    let mut body = String::new();
    for path in corpus.split(',') {
        body.push_str(&std::fs::read_to_string(path).map_err(|err| format!("{path}: {err}"))?);
        body.push('\n');
    }
    let leaked: &'static str = Box::leak(body.into_boxed_str());
    let (cases, malformed) = shared::cases(leaked);
    if cases.is_empty() || malformed != 0 {
        return Err(format!("用例 {} 条，坏行 {malformed}", cases.len()));
    }
    let workers = value(args, "--workers")
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(8)
        .max(1);
    let mut shards: Vec<(Vec<&shared::Case<'_>>, Vec<usize>)> =
        (0..workers).map(|_| (Vec::new(), Vec::new())).collect();
    for (index, case) in cases.iter().enumerate() {
        let shard = &mut shards[index % workers];
        shard.0.push(case);
        shard.1.push(index);
    }
    let mut rows = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = shards
            .iter()
            .map(|(case_chunk, row_chunk)| {
                let dict = &dict;
                let gram = &gram;
                let models = &models;
                scope.spawn(move || dump_chunk(case_chunk, row_chunk, dict, gram, models, budget))
            })
            .collect();
        for handle in handles {
            rows.extend(handle.join().expect("dump-features worker panicked"));
        }
    });
    rows.sort_unstable_by_key(|(row, _)| *row);
    if let Some(parent) = Path::new(out).parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let file = std::fs::File::create(out).map_err(|err| format!("{out}: {err}"))?;
    let mut writer = GzEncoder::new(file, Compression::fast());
    for (_, line) in &rows {
        writer
            .write_all(line.as_bytes())
            .and_then(|_| writer.write_all(b"\n"))
            .map_err(|err| err.to_string())?;
    }
    writer.finish().map_err(|err| err.to_string())?;
    println!("pareto dump-features: {} 句 → {out}", rows.len());
    Ok(())
}

#[derive(Clone, Copy)]
enum LatencyKind {
    Realtime(usize),
    Both,
    BothInputPath,
}

fn percentile_rows(values: &[f64]) -> serde_json::Value {
    json!({
        "p50_ms": shared::pct(&mut values.to_vec(), 50.0),
        "p95_ms": shared::pct(&mut values.to_vec(), 95.0),
        "p99_ms": shared::pct(&mut values.to_vec(), 99.0),
        "mean_ms": values.iter().sum::<f64>() / values.len().max(1) as f64,
    })
}

fn latency(args: &[String]) -> Result<(), String> {
    let corpus = value(args, "--corpus").unwrap_or("dicts/eval-dev-v4.tsv");
    let out = value(args, "--out").ok_or("latency 需要 --out")?;
    let limit = value(args, "--cases")
        .and_then(|text| text.parse().ok())
        .unwrap_or(100);
    let (dict, gram, models) = load_inputs(args)?;
    let body = std::fs::read_to_string(corpus).map_err(|err| format!("{corpus}: {err}"))?;
    let leaked: &'static str = Box::leak(body.into_boxed_str());
    let (cases, malformed) = shared::cases(leaked);
    if cases.is_empty() {
        return Err(format!("用例为空，坏行 {malformed}"));
    }
    let mut modes: Vec<(String, LatencyKind)> = BUDGETS
        .iter()
        .enumerate()
        .map(|(index, (name, _, _))| (name.to_string(), LatencyKind::Realtime(index)))
        .collect();
    modes.push(("both".into(), LatencyKind::Both));
    modes.push(("both-input-path".into(), LatencyKind::BothInputPath));

    let mut rows = serde_json::Map::new();
    for (name, kind) in modes {
        let mut engine = bench::make_engine(&dict, &gram, Fuzzy::auto());
        engine.set_learning(false);
        let mut scorer = Rerank::new(&models.four);
        let mut filter = Rerank::new(&models.four);
        let mut five = Rerank::new(&models.five);
        let mut model_wall = Vec::new();
        let mut model_cpu = Vec::new();
        let mut total_wall = Vec::new();
        let mut total_cpu = Vec::new();
        for case in cases.iter().take(limit) {
            engine.process(Key::Esc);
            if case.context.is_empty() {
                engine.clear_context();
            } else {
                engine.set_context(case.context);
            }
            for c in case.input.chars() {
                let wall_start = Instant::now();
                let cpu_start = crate::latency::thread_cpu_ms().unwrap_or(0.0);
                engine.process(crate::typing::key_of(c));
                let engine_wall = wall_start.elapsed().as_secs_f64() * 1000.0;
                let engine_cpu = crate::latency::thread_cpu_ms().unwrap_or(cpu_start) - cpu_start;
                let mut decision_wall = 0.0;
                let mut decision_cpu = 0.0;
                macro_rules! measure_model {
                    ($body:expr) => {{
                        let start = Instant::now();
                        let cpu = crate::latency::thread_cpu_ms().unwrap_or(0.0);
                        let value = $body;
                        decision_wall += start.elapsed().as_secs_f64() * 1000.0;
                        decision_cpu += crate::latency::thread_cpu_ms().unwrap_or(cpu) - cpu;
                        value
                    }};
                }
                if !session::pinned_candidates(&engine)
                    && let Some(snap) = session::snapshot(&engine)
                    && !snap.texts.is_empty()
                {
                    match kind {
                        LatencyKind::Realtime(index) => {
                            let (_, budget, use_prefilter) = BUDGETS[index];
                            let rank = measure_model!(realtime(
                                &mut scorer,
                                &mut filter,
                                &snap,
                                budget,
                                use_prefilter,
                            ));
                            apply_realtime(&mut engine, &rank, true);
                        }
                        LatencyKind::Both => {
                            if session::sync_worthwhile(&snap) {
                                let order =
                                    measure_model!(session::rank_context(&mut scorer, &snap));
                                if !order.is_sorted() {
                                    engine.reorder_candidates(&order);
                                }
                            }
                            if let Some(settled) = session::snapshot(&engine) {
                                if settled.context.is_empty() {
                                    let promote = measure_model!(session::decide_settled(
                                        &mut five, &settled
                                    ));
                                    if let Some(index) = promote {
                                        engine.promote(index);
                                    }
                                } else {
                                    let order = measure_model!(session::rank_context_prefiltered(
                                        &mut five,
                                        &mut filter,
                                        &settled,
                                    ));
                                    if !order.is_sorted() {
                                        engine.reorder_candidates(&order);
                                    }
                                }
                            }
                        }
                        LatencyKind::BothInputPath => {
                            if session::sync_worthwhile(&snap) {
                                let order =
                                    measure_model!(session::rank_context(&mut scorer, &snap));
                                if !order.is_sorted() {
                                    engine.reorder_candidates(&order);
                                }
                            }
                        }
                    }
                }
                model_wall.push(decision_wall);
                model_cpu.push(decision_cpu);
                total_wall.push(engine_wall + decision_wall);
                total_cpu.push(engine_cpu + decision_cpu);
            }
            engine.process(Key::Space);
            if engine.composition().is_some() {
                engine.flush();
            }
        }
        rows.insert(
            name.clone(),
            json!({
                "keys": model_wall.len(),
                "model_wall": percentile_rows(&model_wall),
                "model_cpu": percentile_rows(&model_cpu),
                "engine_plus_model_wall": percentile_rows(&total_wall),
                "engine_plus_model_cpu": percentile_rows(&total_cpu),
            }),
        );
        eprintln!("pareto latency {name}: {} keys", rows[&name]["keys"]);
    }
    let result = json!({
        "mode": "latency",
        "corpus": corpus,
        "cases": cases.len().min(limit),
        "malformed": malformed,
        "timing": "wall and thread CPU milliseconds per keystroke; model-only excludes engine recompute, snapshot scaffolding, and candidate reorder application; each case starts from its declared left context while Rerank/session caches persist across keystrokes",
        "both_note": "both replays sync 8M plus settled 25M work on every keystroke as a conservative upper-bound comparison; both-input-path is the actual production synchronous input-path portion",
        "arms": rows,
    });
    if let Some(parent) = Path::new(out).parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    std::fs::write(
        out,
        serde_json::to_vec_pretty(&result).map_err(|err| err.to_string())?,
    )
    .map_err(|err| err.to_string())?;
    println!("pareto latency → {out}");
    Ok(())
}

const PRODUCT_ATTRIBUTIONS: [&str; 7] = [
    "hit_top5",
    "dict_pool_unreachable",
    "not_in_lm_window",
    "lm_ranked_out_of_top5",
    "head_pruned",
    "model_skipped",
    "unclassified",
];

/// 一次真实回放的按键账:字母、翻页与选词各算一次物理按键。
#[derive(Clone, Copy, Default)]
struct PhysicalCost {
    letters: usize,
    pages: usize,
    picks: usize,
    keys: usize,
    committed: usize,
    expected: usize,
    failed: bool,
}

/// 逐次点选直到整句上屏;每次按键后照产品重算一次决策。
fn physical_cost(
    engine: &mut Engine,
    expected: &str,
    letters: usize,
    mut refresh: impl FnMut(&mut Engine),
) -> PhysicalCost {
    let expected_chars = expected.chars().count();
    let mut cost = PhysicalCost {
        letters,
        expected: expected_chars,
        ..PhysicalCost::default()
    };
    let mut rest = expected.to_string();
    while cost.committed < expected_chars && cost.picks < crate::typing::MAX_PICKS {
        let size = shared::strip_page_size(engine).max(1);
        engine.set_page_size(size);
        let Some((at, span)) = crate::typing::longest_prefix(engine, &rest) else {
            cost.failed = true;
            break;
        };
        let pages = at / size;
        for _ in 0..pages {
            engine.process(Key::PageDown);
        }
        cost.pages += pages;
        let Ok(digit) = u8::try_from(at % size + 1) else {
            cost.failed = true;
            break;
        };
        let before = engine.revision();
        // 页首用空格确认,其余用数字选词;两者都只算一次物理按键。
        let events = if at % size == 0 {
            engine.process(Key::Space)
        } else {
            engine.process(Key::Digit(digit))
        };
        cost.picks += 1;
        let committed: String = events
            .iter()
            .filter_map(|event| match event {
                Event::Commit(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let want = &rest[..span];
        if committed.is_empty()
            || crate::typing::normalize(&committed) != crate::typing::normalize(want)
        {
            cost.failed = true;
            break;
        }
        cost.committed += want.chars().count();
        rest.drain(..span);
        if rest.is_empty() {
            break;
        }
        if engine.composition().is_none() {
            cost.failed = true;
            break;
        }
        if engine.revision() != before {
            refresh(engine);
        }
    }
    if cost.committed < expected_chars {
        cost.failed = true;
    }
    cost.keys = cost.letters + cost.pages + cost.picks;
    cost
}

/// 与 Windows `sync_rerank::apply` 相同的门控、决策与落地路径。
fn product_apply(
    engine: &mut Engine,
    rerank: &mut Rerank,
    head: Option<&DecisionHead>,
) -> Option<(session::Snapshot, UnifiedDecision)> {
    if engine.page() != 0 || engine.highlight() != 0 || session::pinned_candidates(engine) {
        return None;
    }
    let snapshot = session::snapshot(engine)?;
    let decision = session::decide_unified(
        rerank,
        head,
        &snapshot,
        lueying_rerank::UNIFIED_MONDRIAN_DEFAULT,
    );
    engine.apply_unified_decision_traced(&decision);
    Some((snapshot, decision))
}

/// 目标在流水线上第一次丢失的层。顺序就是产品的裁剪顺序。
fn first_loss(
    strict_top5: bool,
    snapshot: Option<&session::Snapshot>,
    decision: Option<&UnifiedDecision>,
    expected: &str,
) -> &'static str {
    if strict_top5 {
        return "hit_top5";
    }
    let (Some(snapshot), Some(decision)) = (snapshot, decision) else {
        return "model_skipped";
    };
    let Some(index) = snapshot.texts.iter().position(|text| text == expected) else {
        return "dict_pool_unreachable";
    };
    match decision.order.iter().position(|&slot| slot == index) {
        None => "not_in_lm_window",
        Some(rank) if rank >= 5 => "lm_ranked_out_of_top5",
        Some(_) if decision.pruned.contains(&index) => "head_pruned",
        Some(_) => "unclassified",
    }
}

struct ProductRow {
    strict_top1: bool,
    strict_top5: bool,
    oracle: bool,
    attribution: &'static str,
    protected: bool,
    skipped: bool,
    cost: PhysicalCost,
    admitted: usize,
    trie_nodes: usize,
    pruned: usize,
}

fn product_case(
    case: &shared::Case<'_>,
    dict: &Arc<Dictionary>,
    gram: &Option<Arc<Gram>>,
    head: Option<&DecisionHead>,
    rerank: &mut Rerank,
    paired_rows: bool,
) -> (ProductRow, serde_json::Value) {
    rerank.clear_history();
    let mut engine = prepared(dict, gram, case);
    let letters = case.input.chars().count();
    let mut final_pool: Option<session::Snapshot> = None;
    let mut final_step: Option<(session::Snapshot, UnifiedDecision)> = None;
    for c in case.input.chars() {
        let before = engine.revision();
        engine.process(crate::typing::key_of(c));
        if engine.revision() != before {
            final_pool = session::snapshot(&engine);
            final_step = product_apply(&mut engine, rerank, head);
        }
    }
    let protected = session::pinned_candidates(&engine);
    let skipped = final_pool.is_none();
    let scored_rank = crate::typing::scored(&engine).position(|text| text == case.expected);
    let strict_top1 = scored_rank == Some(0);
    let strict_top5 = scored_rank.is_some_and(|rank| rank < 5);
    let pool = final_step
        .as_ref()
        .map(|(snapshot, _)| snapshot)
        .or(final_pool.as_ref());
    let oracle =
        pool.is_some_and(|snapshot| snapshot.texts.iter().any(|text| text == case.expected));
    let decision = final_step.as_ref().map(|(_, decision)| decision);
    let attribution = first_loss(strict_top5, pool, decision, case.expected);
    // Fixed five slots for the matched V1 development replay. Keep the
    // original product-path cost simulation independent of this diagnostic.
    let page = engine.candidates_detailed();
    let top = &page[..page.len().min(5)];
    let rank = top.iter().position(|a| a.full && a.text == case.expected);
    let long = top.iter().filter(|a| a.text.chars().count() > 2).count();
    let two = top.iter().any(|a| {
        !a.full
            && a.consume == 2
            && a.text.chars().count() == 2
            && case.expected.starts_with(&a.text)
    });

    let cost = physical_cost(&mut engine, case.expected, letters, |engine| {
        product_apply(engine, rerank, head);
    });
    // Replay in a fresh composition so this forced path cannot affect
    // the free-choice cost. Return the actual first cut for matched scoring.
    let mut cut = None;
    let mut steps = 0;
    let mut done = false;
    if paired_rows && two {
        rerank.clear_history();
        let mut forced = prepared(dict, gram, case);
        forced.set_page_size(5);
        for c in case.input.chars() {
            let before = forced.revision();
            forced.process(crate::typing::key_of(c));
            if forced.revision() != before {
                product_apply(&mut forced, rerank, head);
            }
        }
        let mut gold = case.expected;
        while steps < crate::typing::MAX_PICKS && !gold.is_empty() {
            let Some((index, a)) = forced
                .candidates_detailed()
                .iter()
                .take(5)
                .enumerate()
                .filter(|(_, a)| {
                    !a.text.is_empty()
                        && gold.starts_with(&a.text)
                        && (steps != 0
                            || (!a.full && a.consume == 2 && a.text.chars().count() == 2))
                })
                .max_by_key(|(_, a)| a.text.len())
            else {
                break;
            };
            let text = a.text.clone();
            let events = forced.process(Key::Digit(index as u8 + 1));
            let output: String = events
                .iter()
                .filter_map(|e| match e {
                    Event::Commit(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            if output != text {
                break;
            }
            if steps == 0 {
                cut = forced
                    .composition()
                    .and_then(|c| case.input.strip_suffix(&c.raw))
                    .map(str::len);
            }
            steps += 1;
            gold = &gold[text.len()..];
            if forced.composition().is_none() {
                done = gold.is_empty();
                break;
            }
            product_apply(&mut forced, rerank, head);
        }
    }
    let paired = json!([rank, long, two, cut, done, steps]);
    (
        ProductRow {
            strict_top1,
            strict_top5,
            oracle,
            attribution,
            protected,
            skipped,
            cost,
            admitted: decision.map_or(0, |decision| decision.admitted),
            trie_nodes: decision.map_or(0, |decision| decision.trie_nodes),
            pruned: decision.map_or(0, |decision| decision.pruned.len()),
        },
        paired,
    )
}

#[derive(Default)]
struct ProductStats {
    cases: usize,
    top1: usize,
    top5: usize,
    oracle: usize,
    protected: usize,
    skipped: usize,
    attribution: BTreeMap<&'static str, usize>,
    letters: usize,
    pages: usize,
    picks: usize,
    keys: usize,
    committed: usize,
    expected: usize,
    completed: usize,
    failed: usize,
    completed_keys: usize,
    completed_committed: usize,
    admitted: usize,
    trie_nodes: usize,
    pruned: usize,
}

impl ProductStats {
    fn add(&mut self, row: &ProductRow) {
        self.cases += 1;
        self.top1 += usize::from(row.strict_top1);
        self.top5 += usize::from(row.strict_top5);
        self.oracle += usize::from(row.oracle);
        self.protected += usize::from(row.protected);
        self.skipped += usize::from(row.skipped);
        *self.attribution.entry(row.attribution).or_default() += 1;
        self.letters += row.cost.letters;
        self.pages += row.cost.pages;
        self.picks += row.cost.picks;
        self.keys += row.cost.keys;
        self.committed += row.cost.committed;
        self.expected += row.cost.expected;
        self.admitted += row.admitted;
        self.trie_nodes += row.trie_nodes;
        self.pruned += row.pruned;
        if row.cost.failed {
            self.failed += 1;
        } else {
            self.completed += 1;
            self.completed_keys += row.cost.keys;
            self.completed_committed += row.cost.committed;
        }
    }

    fn model_applied(&self) -> usize {
        self.cases.saturating_sub(self.protected + self.skipped)
    }

    fn json(&self) -> serde_json::Value {
        let count = |hits: usize| {
            json!({
                "hits": hits,
                "total": self.cases,
                "pct": 100.0 * hits as f64 / self.cases.max(1) as f64,
            })
        };
        let attribution: serde_json::Map<String, serde_json::Value> = PRODUCT_ATTRIBUTIONS
            .iter()
            .map(|name| {
                (
                    (*name).to_string(),
                    json!(self.attribution.get(*name).copied().unwrap_or(0)),
                )
            })
            .collect();
        let kspc = (self.committed > 0).then(|| self.keys as f64 / self.committed as f64);
        let completed_kspc = (self.completed_committed > 0)
            .then(|| self.completed_keys as f64 / self.completed_committed as f64);
        json!({
            "cases": self.cases,
            "quality": {
                "strict_top1": count(self.top1),
                "strict_top5": count(self.top5),
                "oracle_recall": count(self.oracle),
            },
            "attribution": attribution,
            "coverage": {
                "denominator": self.cases,
                "model_applied": self.model_applied(),
                "protected_pinned": self.protected,
                "skipped_no_composition": self.skipped,
                "note": "被门控与跳过的样本仍进入每个分母,不静默剔除",
            },
            "kspc": {
                "definition": "physical keys (letters + page + selection) / correctly committed characters; failed, protected and skipped cases stay in the denominator",
                "physical_keys": self.keys,
                "letters": self.letters,
                "pages": self.pages,
                "picks": self.picks,
                "correct_committed_chars": self.committed,
                "expected_chars": self.expected,
                "kspc": kspc,
                "completed_cases": self.completed,
                "failed_cases": self.failed,
                "completed_only": {
                    "keys": self.completed_keys,
                    "correct_committed_chars": self.completed_committed,
                    "kspc": completed_kspc,
                },
            },
            "decision": {
                "admitted_total": self.admitted,
                "trie_nodes_total": self.trie_nodes,
                "pruned_total": self.pruned,
            },
        })
    }
}

fn asset_json(path: &str) -> Result<serde_json::Value, String> {
    let file = std::fs::File::open(path).map_err(|err| format!("{path}: {err}"))?;
    let sha256 = lueying_ext::manifest::sha256::sha256_reader(file)
        .map_err(|err| format!("{path}: {err}"))?;
    let bytes = std::fs::metadata(path)
        .map_err(|err| format!("{path}: {err}"))?
        .len();
    let real = std::fs::canonicalize(path)
        .map_or_else(|_| path.to_string(), |path| path.display().to_string());
    Ok(json!({"path": real, "sha256": sha256, "bytes": bytes}))
}

fn optional_asset(path: Option<&str>) -> Result<serde_json::Value, String> {
    match path {
        Some(path) => asset_json(path),
        None => Ok(serde_json::Value::Null),
    }
}

/// 生产资产解析:统一 LM 与决策头按 Windows 发行包文件名查找。
fn product_model_paths(args: &[String]) -> Result<(String, Option<String>), String> {
    let model = value(args, "--model-file")
        .map(str::to_string)
        .or_else(|| {
            value(args, "--rerank-dir").map(|dir| {
                Path::new(dir)
                    .join("rerank-unified.safetensors")
                    .display()
                    .to_string()
            })
        })
        .ok_or("product-path 需要 --model-file 或 --rerank-dir")?;
    if !Path::new(&model).is_file() {
        return Err(format!("生产 LM 不存在: {model}"));
    }
    let head = match value(args, "--head-file") {
        Some(path) => Some(path.to_string()),
        None => {
            let sibling = Path::new(&model).with_file_name("rerank-head.safetensors");
            sibling.is_file().then(|| sibling.display().to_string())
        }
    };
    if let Some(head) = &head
        && !Path::new(head).is_file()
    {
        return Err(format!("决策头不存在: {head}"));
    }
    Ok((model, head))
}

fn product_path(args: &[String]) -> Result<(), String> {
    let corpus = value(args, "--corpus").ok_or("product-path 需要 --corpus")?;
    let out = value(args, "--out").ok_or("product-path 需要 --out")?;
    let dict_path = value(args, "--dict").ok_or("product-path 需要 --dict")?;
    let gram_path = value(args, "--gram").or_else(|| value(args, "--collocation"));
    let (model_path, head_path) = product_model_paths(args)?;
    let limit = value(args, "--limit")
        .or_else(|| value(args, "--cases"))
        .and_then(|text| text.parse().ok())
        .unwrap_or(usize::MAX);
    let workers = value(args, "--workers")
        .and_then(|text| text.parse().ok())
        .unwrap_or(8)
        .max(1);

    let (dict, _) = Dictionary::from_path(Path::new(dict_path))
        .map_err(|err| format!("{dict_path}: {err:?}"))?;
    let dict = Arc::new(dict);
    let gram = gram_path
        .map(|path| Gram::open(Path::new(path)).map(Arc::new))
        .transpose()
        .map_err(|err| format!("{err:?}"))?;
    let model = {
        let bytes = std::fs::read(&model_path).map_err(|err| format!("{model_path}: {err}"))?;
        Model::load(&bytes).map_err(|err| format!("{model_path}: {err}"))?
    };
    let head = head_path
        .as_deref()
        .map(|path| DecisionHead::load_file(Path::new(path)))
        .transpose()?;

    let mut body = String::new();
    for path in corpus.split(',') {
        body.push_str(&std::fs::read_to_string(path).map_err(|err| format!("{path}: {err}"))?);
        body.push('\n');
    }
    let leaked: &'static str = Box::leak(body.into_boxed_str());
    let (cases, malformed) = shared::cases(leaked);
    if cases.is_empty() || malformed != 0 {
        return Err(format!("用例 {} 条，坏行 {malformed}", cases.len()));
    }
    let corpus_cases = cases.len();
    let cases: Vec<&shared::Case<'_>> = cases.iter().take(limit).collect();
    let head_ref = head.as_ref();
    let paired_path = value(args, "--paired-rows");
    let rows = shared::parallel(&cases, workers, |chunk| {
        let mut rerank = Rerank::new(&model);
        chunk
            .iter()
            .map(|case| {
                product_case(
                    case,
                    &dict,
                    &gram,
                    head_ref,
                    &mut rerank,
                    paired_path.is_some(),
                )
            })
            .collect()
    });
    let mut stats = ProductStats::default();
    for (row, _) in &rows {
        stats.add(row);
    }
    if stats.cases == 0 {
        return Err("没有可回放的用例".into());
    }
    if let Some(path) = paired_path {
        let pages: Vec<_> = rows.iter().map(|(_, page)| page).collect();
        std::fs::write(path, json!(pages).to_string()).map_err(|err| err.to_string())?;
    }
    let result = json!({
        "mode": "product-path",
        "corpus": corpus,
        "malformed": malformed,
        "variables": {
            "corpus_cases": corpus_cases,
            "evaluated_cases": cases.len(),
            "limit": (limit != usize::MAX).then_some(limit),
            "workers": workers,
        },
        "policy": {
            "driver": "lueying_core::session::decide_unified",
            "apply": "lueying_core::Engine::apply_unified_decision",
            "budget": lueying_rerank::UNIFIED_BUDGET,
            "thresholds": {
                "ctx_short": lueying_rerank::UNIFIED_MONDRIAN_DEFAULT.ctx_short,
                "ctx_long": lueying_rerank::UNIFIED_MONDRIAN_DEFAULT.ctx_long,
                "empty_short": lueying_rerank::UNIFIED_MONDRIAN_DEFAULT.empty_short,
                "empty_long": lueying_rerank::UNIFIED_MONDRIAN_DEFAULT.empty_long,
            },
            "head_loaded": head.is_some(),
            "expanded": false,
            "notes": "same decision and apply path as platforms/windows/server/src/sync_rerank.rs::apply; the benchmark has no expanded candidate window, and transport, queue, gate and UI latency are not modeled",
        },
        "assets": {
            "dict": asset_json(dict_path)?,
            "collocation": optional_asset(gram_path)?,
            "lm": asset_json(&model_path)?,
            "decision_head": optional_asset(head_path.as_deref())?,
        },
        "report": stats.json(),
    });
    if let Some(parent) = Path::new(out).parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    std::fs::write(
        out,
        serde_json::to_vec_pretty(&result).map_err(|err| err.to_string())?,
    )
    .map_err(|err| err.to_string())?;
    println!("pareto product-path: {} 句 → {out}", stats.cases);
    Ok(())
}

pub fn run(args: &[String]) -> i32 {
    let result = match args.get(2).map(String::as_str) {
        Some("accuracy") => accuracy(args),
        Some("latency") => latency(args),
        Some("dump-features") => dump_features(args),
        Some("unified") => unified(args),
        Some("product-path") | Some("--product-path") => product_path(args),
        _ => Err("用法: pareto accuracy|latency|dump-features|unified|product-path --dict <词典> --rerank-dir <模型目录> [--gram <搭配表>] --corpus <语料> --out <JSON> [--cases N]".into()),
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("pareto: {err}");
            2
        }
    }
}

#[cfg(test)]
mod product_tests {
    use lueying_core::Config;

    use super::*;

    fn snapshot(texts: &[&str]) -> session::Snapshot {
        session::Snapshot {
            texts: texts.iter().map(|text| (*text).to_string()).collect(),
            ..session::Snapshot::default()
        }
    }

    #[test]
    fn first_loss_follows_the_pipeline_order() {
        let expected = "金";
        assert_eq!(first_loss(true, None, None, expected), "hit_top5");
        assert_eq!(first_loss(false, None, None, expected), "model_skipped");
        let without_gold = snapshot(&["甲"]);
        assert_eq!(
            first_loss(
                false,
                Some(&without_gold),
                Some(&UnifiedDecision::default()),
                expected
            ),
            "dict_pool_unreachable"
        );
        let pool = snapshot(&["甲", "金", "乙"]);
        let not_admitted = UnifiedDecision {
            order: vec![0],
            ..UnifiedDecision::default()
        };
        assert_eq!(
            first_loss(false, Some(&pool), Some(&not_admitted), expected),
            "not_in_lm_window"
        );
        let ranked_out = UnifiedDecision {
            order: vec![0, 2, 3, 4, 5, 1],
            ..UnifiedDecision::default()
        };
        assert_eq!(
            first_loss(false, Some(&pool), Some(&ranked_out), expected),
            "lm_ranked_out_of_top5"
        );
        let pruned = UnifiedDecision {
            order: vec![1, 0],
            pruned: vec![1],
            ..UnifiedDecision::default()
        };
        assert_eq!(
            first_loss(false, Some(&pool), Some(&pruned), expected),
            "head_pruned"
        );
    }

    #[test]
    fn physical_cost_counts_letters_pages_and_selection() {
        let dict = Arc::new(Dictionary::builtin());
        let mut engine = Engine::new(Arc::clone(&dict), Config::default());
        for c in "nihao".chars() {
            engine.process(Key::Letter(c));
        }
        let cost = physical_cost(&mut engine, "你好", 5, |_| {});
        assert!(!cost.failed);
        assert_eq!(cost.committed, 2);
        assert_eq!(cost.letters, 5);
        assert_eq!(cost.keys, cost.letters + cost.pages + cost.picks);
        assert!(cost.picks >= 1);
    }

    #[test]
    fn product_stats_keep_every_case_in_the_denominator() {
        let mut stats = ProductStats::default();
        stats.add(&ProductRow {
            strict_top1: true,
            strict_top5: true,
            oracle: true,
            attribution: "hit_top5",
            protected: false,
            skipped: false,
            cost: PhysicalCost {
                letters: 5,
                picks: 1,
                keys: 6,
                committed: 2,
                expected: 2,
                ..PhysicalCost::default()
            },
            admitted: 4,
            trie_nodes: 5,
            pruned: 1,
        });
        stats.add(&ProductRow {
            strict_top1: false,
            strict_top5: false,
            oracle: false,
            attribution: "dict_pool_unreachable",
            protected: false,
            skipped: false,
            cost: PhysicalCost {
                letters: 4,
                pages: 1,
                picks: 1,
                keys: 6,
                committed: 1,
                expected: 3,
                failed: true,
            },
            admitted: 2,
            trie_nodes: 2,
            pruned: 0,
        });
        stats.add(&ProductRow {
            strict_top1: false,
            strict_top5: false,
            oracle: true,
            attribution: "model_skipped",
            protected: true,
            skipped: false,
            cost: PhysicalCost {
                letters: 2,
                picks: 1,
                keys: 3,
                committed: 1,
                expected: 1,
                ..PhysicalCost::default()
            },
            admitted: 0,
            trie_nodes: 0,
            pruned: 0,
        });
        let report = stats.json();
        assert_eq!(report["coverage"]["denominator"], 3);
        assert_eq!(report["quality"]["strict_top1"]["total"], 3);
        assert_eq!(report["kspc"]["physical_keys"], 15);
        assert_eq!(report["kspc"]["correct_committed_chars"], 4);
        let attribution = report["attribution"].as_object().expect("attribution 对象");
        let total: u64 = attribution
            .values()
            .filter_map(|value| value.as_u64())
            .sum();
        assert_eq!(total, 3, "每个样本都必须落在一个归因桶里");
        assert_eq!(report["coverage"]["model_applied"], 2);
    }

    #[test]
    fn physical_cost_marks_unreachable_text_as_failed() {
        let dict = Arc::new(Dictionary::builtin());
        let mut engine = Engine::new(Arc::clone(&dict), Config::default());
        for c in "nihao".chars() {
            engine.process(Key::Letter(c));
        }
        let cost = physical_cost(&mut engine, "不存在的句子", 5, |_| {});
        assert!(cost.failed);
        assert_eq!(cost.keys, cost.letters + cost.pages + cost.picks);
    }
}
