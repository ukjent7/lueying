//! 解码主循环与候选排序:从 `decoder` 的网格/束状态产出最终候选。

use super::*;
use crate::trace::{
    EventKind, EventReason, EventSource, EventStateKey, RootNodeEvent, TraceStage, Tracer,
};

const FIRST_PAGE: usize = 5;
const COMPLETION_CAP: usize = 332;

/// 根/节点访问事件的只读参数。只在事件作用域打开时构造。
pub(super) struct RootNodeSpec<'a> {
    pub(super) raw_start: usize,
    pub(super) raw_end: usize,
    pub(super) word: &'a str,
    pub(super) syllable: &'a str,
    pub(super) source: EventSource,
    pub(super) score: f64,
    pub(super) visit: u32,
    pub(super) order: u32,
    pub(super) cap: u16,
    pub(super) rank_before_cap: u32,
    pub(super) rank_after_cap: Option<u32>,
    pub(super) budget_exhausted_at: Option<u32>,
    pub(super) kept: bool,
    pub(super) reject: Option<EventReason>,
}

/// 22a 零成本硬门:事件作用域是否打开。
///
/// 只读一次 `Option`;`begin_frame` 未调用时返回假,下游不构造闭包、不分配。
#[inline]
pub(super) fn trace_events_open(trace: &Option<&mut Tracer>) -> bool {
    trace.as_ref().is_some_and(|tracer| {
        tracer
            .event_buffer()
            .is_some_and(|buffer| !buffer.is_closed())
    })
}

/// 记录一条根/节点访问的只读事件。
///
/// `lazy_root` 保证闭包只在事件作用域打开时执行;未打开时这里只有一次
/// `Option` 判断和一次 `wire_stage`,不产生任何分配。
pub(super) fn record_root_node(trace: &mut Option<&mut Tracer>, spec: &RootNodeSpec<'_>) {
    let Some(tracer) = trace.as_deref_mut() else {
        return;
    };
    tracer.wire_stage(EventKind::Root);
    if !tracer
        .event_buffer()
        .is_some_and(|buffer| !buffer.is_closed())
    {
        return;
    }
    tracer.lazy_root(|frame| {
        let mut key = EventStateKey::new(frame, spec.raw_start, spec.raw_end, spec.syllable);
        key.consume_end = spec.raw_end;
        key.word = spec.order;
        key.source = spec.source;
        key.variant = u16::try_from(spec.order.saturating_sub(1)).unwrap_or(u16::MAX);
        key.score_bits = spec.score.to_bits();
        key.order = spec.visit;
        let detail = if spec.kept {
            format!(
                "word={} kept at visit {} rank {} of the {}-node cap",
                spec.word, spec.visit, spec.rank_before_cap, spec.cap
            )
        } else {
            match spec.reject {
                Some(EventReason::NodeCap) => format!(
                    "word={} rejected by the {}-node cap at rank {} (visit {})",
                    spec.word, spec.cap, spec.rank_before_cap, spec.visit
                ),
                Some(EventReason::EnumerationBudget) => format!(
                    "word={} rejected: root walker exhausted the 4096 visit budget at visit {}",
                    spec.word, spec.visit
                ),
                _ => format!(
                    "word={} rejected at rank {} of the {}-node cap",
                    spec.word, spec.rank_before_cap, spec.cap
                ),
            }
        };
        RootNodeEvent {
            key,
            root: spec.raw_start,
            end: spec.raw_end,
            visit: spec.visit,
            budget_exhausted_at: spec.budget_exhausted_at,
            cap: Some(spec.cap),
            rank_before_cap: Some(spec.rank_before_cap),
            rank_after_cap: spec.rank_after_cap,
            kept: spec.kept,
            reject: spec.reject,
            detail,
        }
    });
}

/// 记录 4096 访问预算耗尽的位置。`visit` 是同一 root 内的 1-based 访问名次。
pub(super) fn record_root_budget(
    trace: &mut Option<&mut Tracer>,
    root: usize,
    end: usize,
    visit: u32,
) {
    let Some(tracer) = trace.as_deref_mut() else {
        return;
    };
    tracer.wire_stage(EventKind::Root);
    if !tracer
        .event_buffer()
        .is_some_and(|buffer| !buffer.is_closed())
    {
        return;
    }
    tracer.lazy_root(|frame| RootNodeEvent {
        key: EventStateKey::new(frame, root, end, ""),
        root,
        end,
        visit,
        budget_exhausted_at: Some(visit),
        cap: None,
        rank_before_cap: None,
        rank_after_cap: None,
        kept: false,
        reject: Some(EventReason::EnumerationBudget),
        detail: format!("root {root}: 4096 visit budget exhausted at visit {visit}"),
    });
}

/// 从开头词节点构造前缀候选;字段口径与整句候选一致,只是 `full` 看是否吃完。
fn word_candidate(
    input_end: usize,
    end: usize,
    node: &Node,
    gain: Gain,
    penalized: bool,
) -> Candidate {
    let keys = node.reading.keys.as_str();
    let mut cand = Candidate::whole(end, node.word.to_string(), node.score() + gain.total);
    cand.consume = node.reading.spans.len();
    cand.spans = node.reading.spans.clone();
    cand.channel = node.channel;
    cand.personal = node.personal;
    cand.personal_split.word = node.personal;
    cand.full = end == input_end;
    cand.lexical_evidence = cand.full && node.backed_reading();
    cand.trusted = node.trusted;
    cand.exact = node.exact;
    cand.edits = node.edits;
    cand.freq = node.freq;
    cand.level = node.level;
    cand.learned = node.learned;
    cand.groups = node.groups;
    cand.relief = node.relief;
    cand.hint = hint_of(node.corrected, keys, node.accent.as_deref());
    cand.learn_key = Some(keys.to_string());
    cand.correction = node.corrected;
    cand.rejected = penalized;
    cand.language_evidence = gain.evidence();
    cand
}

/// 把一个从输入开头起的词节点加进单词候选;前缀复用与冷路径共用同一条构造。
#[allow(clippy::too_many_arguments)]
fn push_word_node(
    input_end: usize,
    end: usize,
    node: &Arc<Node>,
    user: &UserDict,
    gain: &impl Fn(usize, &str, f64) -> Gain,
    words: &mut Vec<Candidate>,
    trace: &mut Option<&mut Tracer>,
) {
    let keys = node.reading.keys.as_str();
    let penalized = user.penalized(keys, &node.word);
    let gain = gain(end, &node.word, node.lexical);
    let cand = word_candidate(input_end, end, node, gain, penalized);
    if let Some(t) = trace.as_mut() {
        let start = node.reading.spans.first().map_or(0, |span| span.0);
        let node_end = node.reading.spans.last().map_or(start, |span| span.1);
        t.candidate_words(&cand.text, [(node.word.to_string(), start, node_end)]);
    }
    words.push(cand);
}

/// 同文本整句去重:保留先出现的高分路径,把另一条路径的词典/学习证据并进来。
pub(crate) fn dedup_full(full: Vec<Candidate>) -> (Vec<Candidate>, usize) {
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut unique: Vec<Candidate> = Vec::with_capacity(full.len());
    let mut merged = 0;
    for cand in full {
        if let Some(&index) = at.get(&cand.text) {
            let kept = &mut unique[index];
            // 手误读法碰巧读出同一个词,不说明用户把末音节打完了。
            kept.completion &= cand.completion || cand.correction;
            kept.absorb_evidence(&cand);
            merged += 1;
            continue;
        }
        at.insert(cand.text.clone(), unique.len());
        unique.push(cand);
    }
    (unique, merged)
}

/// 同文本且吃完同一段输入:上屏内容与剩余输入都相同,只保留先出现的高分条,
/// 但把它丢掉的词典/用户证据取并集。
pub(crate) fn dedup_equivalent(cands: &mut Vec<Candidate>) -> usize {
    let mut at: HashMap<(String, usize), usize> = HashMap::new();
    let mut unique: Vec<Candidate> = Vec::with_capacity(cands.len());
    let mut merged = 0;
    for cand in cands.drain(..) {
        let cut = cand.spans.last().map_or(0, |span| span.1);
        let key = (cand.text.clone(), cut);
        if let Some(&index) = at.get(&key) {
            unique[index].absorb_evidence(&cand);
            merged += 1;
            continue;
        }
        at.insert(key, unique.len());
        unique.push(cand);
    }
    *cands = unique;
    merged
}

/// 把一列的 kept 节点与束写入报告。节点名次按终点列内的分数降序。
fn record_column(trace: &mut Tracer, end: usize, column: &Column) {
    let mut nodes: Vec<&Arc<Node>> = column.nodes.iter().collect();
    nodes.sort_by(|a, b| {
        b.score()
            .total_cmp(&a.score())
            .then_with(|| a.word.cmp(&b.word))
    });
    for (index, node) in nodes.iter().enumerate() {
        trace.node(
            node.start,
            end,
            &node.word,
            node.score(),
            u32::try_from(index + 1).unwrap_or(u32::MAX),
            true,
            None,
        );
    }
    trace.column(end, column.beam.iter().map(|state| state.text.clone()));
}

pub(crate) fn decode(args: BuildArgs<'_>) -> Built {
    let BuildArgs {
        dict,
        user,
        fuzzy,
        gram,
        context,
        right,
        previous,
        raw,
        keystrokes,
        lattice,
        quick_trigger,
        charts,
        mut trace,
        word_mask,
    } = args;
    let input_end = raw.trim_end_matches('\'').len();
    let total = dict.total_weight() as f64;
    if let Some(t) = trace.as_mut() {
        t.begin(
            raw,
            keystrokes,
            context,
            right,
            lattice.complete,
            channel::is_abbrev_sequence(raw),
            raw.len() > LONG_INPUT_BYTES,
        );
        if let Some(mask) = word_mask {
            t.set_masked(mask.words());
        }
    }
    charts.sync(
        context,
        (user.revision(), crate::user::day()),
        *fuzzy,
        gram.and_then(Gram::conditional).map(|m| m.revision),
    );
    let mut scratch = std::mem::take(&mut charts.scratch);
    let mut lexicon = Lexicon::new(
        dict,
        user,
        total,
        context,
        std::mem::take(&mut charts.lexicon_cache),
    )
    .with_mask(word_mask);
    let edges = &lattice.edges;
    let finish = finishable(raw, edges);
    let bounds = &lattice.literal_bounds;
    let variant = Variant::of(raw, quick_trigger, lattice.complete);
    let chart_before = charts.chart(variant);
    let truncated_before = chart_before.truncated;
    // 旧列的安全上界只算一次。上次预算耗尽时不能按依赖关系直接沿用,但从 0
    // 全量重枚举后可以用同一上界逐列验证旧列(见下)。
    let bound = chart_before
        .reusable_bound(raw, &finish, bounds)
        .min(input_end);
    // 事件作用域打开时整串重建:复用列没有本帧的 `state_id`/父链元数据,根遍历
    // 也不能跳过。关闭时走 22d 的根级切片。
    let events_open = trace_events_open(&trace);
    // 内部列从哪个终点起要看:事件开启与上一轮预算耗尽时从 0 逐列验证(旧串可能
    // 影响任意前缀的节点),其余情况从最早可能变化的脏根终点起 —— `bound` 之前的
    // 位置本来就证明没变,不必再比。
    let mut rebuild_from = if truncated_before || events_open {
        0
    } else {
        bound
    };
    let mut rebuilt_columns = 0usize;
    if let Some(tracer) = trace.as_deref_mut() {
        // 根事件入口已接线:本帧没有节点事件时报告是 WiredZero,而不是未接线。
        tracer.wire_stage(EventKind::Root);
    }
    // 末列快照:整串、右文、完成性与音节边界全部相同就复用末列与前缀词节点。
    // 追踪开启时仍走完整路径,保证追踪数据不缺失。取出的快照在本轮末尾放回。
    let mut cached_last = None;
    if trace.is_none() && input_end > 0 {
        let chart = charts.chart(variant);
        if let Some(snapshot) = chart.cached_last(raw, right, &finish, bounds) {
            #[cfg(test)]
            {
                chart.last_cache_hits += 1;
            }
            cached_last = Some(snapshot);
        }
    }
    let cache_hit = cached_last.is_some();
    // 测试与摘要:切片路径下整根跳过、整根重跑、截断重跑的根数。
    #[cfg(test)]
    let mut sliced_roots = (0usize, 0usize, 0usize);
    // 22d:取消「预算耗尽就整图二次重枚举」。根级切片让每一根各自有效,预算耗尽
    // 只会让被截断的那几根下键整根重跑,不再需要第二遍整图枚举。
    let mut sliced_rows: Option<Vec<Option<Vec<Arc<Node>>>>> = None;
    let (mut found, truncated) = if cache_hit {
        (Vec::new(), false)
    } else if events_open {
        // 事件开启仍全冷:根遍历一步不省,根/节点事件顺序与截断事实完全不变。
        let started = perf::Phase::start();
        let stage = perf::Phase::start();
        let (found, truncated) = enumerate(
            &mut lexicon,
            user,
            edges,
            raw,
            &finish,
            bounds,
            variant,
            0,
            &mut charts.chart(variant).roots,
            trace.as_deref_mut(),
        );
        stage.done_stage(perf::STAGE_WORD_GRAPH_ENUM);
        started.done(perf::ENUMERATE);
        (found, truncated)
    } else {
        let started = perf::Phase::start();
        let stage = perf::Phase::start();
        let sliced = enumerate_sliced(
            &mut lexicon,
            user,
            edges,
            raw,
            &finish,
            bounds,
            variant,
            bound,
            rebuild_from,
            &mut charts.chart(variant).roots,
            ROOT_SLICE_BUDGET,
        );
        stage.done_stage(perf::STAGE_WORD_GRAPH_ENUM);
        started.done(perf::ENUMERATE);
        if !truncated_before {
            rebuild_from = rebuild_from.min(sliced.dirty_from);
        }
        #[cfg(test)]
        {
            sliced_roots = (sliced.reused_slices, sliced.dirty_roots, sliced.cut_roots);
        }
        sliced_rows = Some(sliced.rows);
        (Vec::new(), sliced.truncated)
    };
    let language = Language(gram);
    let before = History::new(gram, context, "", None);
    let prefix_gain = |end, word: &str, lexical: f64| {
        let word_chars = word.chars().count();
        language.gain(
            &before,
            word,
            word_chars,
            lexical,
            if end == input_end { right } else { None },
            end == input_end,
        )
    };
    let cand_stage = perf::Phase::start();
    let detail = perf::Phase::start();
    let mut words = literal_single_candidates(
        input_end,
        &edges[0],
        &finish,
        bounds,
        &mut lexicon,
        user,
        prefix_gain,
    );
    detail.done_detail(perf::DETAIL_CAND_LITERAL_SINGLE);
    cand_stage.done_stage(perf::STAGE_CANDIDATE_CONSTRUCTION);
    let chart = charts.chart(variant);
    #[cfg(test)]
    {
        chart.sliced_reused_roots += sliced_roots.0 as u64;
        chart.sliced_ran_roots += sliced_roots.1 as u64;
        chart.sliced_cut_roots += sliced_roots.2 as u64;
    }

    // Trailing separators carry no syllable. Score the last speaking column
    // as final and never put a right-conditioned column into the cache.
    let n = input_end;

    // 22d:内部列按「节点逐项相同 + 源列代际 + 直通代际 + 束宽」复用,否则从首个
    // 不一致处重建;重建的列换新代际。命中末列快照时整份保留。
    let mut columns = std::mem::take(&mut chart.columns);
    if !cache_hit {
        // 安全上界内的第 0 列只依赖同一变体的上文与 gram,可以直接保留。
        columns.truncate(bound);
    }
    if columns.is_empty() {
        chart.next_generation += 1;
        let mut column = Column::start(context, gram);
        column.generation = chart.next_generation;
        columns.push(column);
    }
    if events_open {
        // 0 号列是本帧所有父链的根:重发初始事件;其余列在下面逐列重建,
        // 先清掉可能来自上一帧/上一按键的身份元数据。
        super::emit_initial_column(&mut columns[0], &mut trace);
        for column in columns.iter_mut().skip(1) {
            column.origins.clear();
            column.state_ids.clear();
        }
    }
    // 本轮原样沿用的列数:安全上界内没重看的列(不含重建/验证的部分)。
    let kept_columns = if cache_hit {
        bound
    } else {
        rebuild_from.min(columns.len())
    };
    let input = Input {
        raw,
        context,
        language,
        // 右边界的一次预处理(§6.4):每次 decode 只构造一次,右文首汉字的 ROOT
        // 分数也只算一次。
        right_plan: language::RightPlan::new(right, gram.and_then(Gram::conditional)),
    };
    let mut verified = 0usize;
    if !cache_hit {
        for end in rebuild_from.max(1)..n {
            let started = perf::Phase::start();
            let stage = perf::Phase::start();
            // 切片路径的节点已经按根做过两级 cap;全冷路径照旧在这里截断一次
            // (trace 事件顺序不变)。
            let mut nodes = match sliced_rows.as_mut() {
                Some(rows) => rows[end].take().unwrap_or_default(),
                None => cap_nodes(
                    std::mem::take(&mut found[end]),
                    false,
                    NODE_CAP,
                    end,
                    &mut trace,
                ),
            };
            started.done(perf::CAP_NODES);
            stage.done_stage(perf::STAGE_WORD_GRAPH_ENUM);
            if frontier::enabled() && !variant.complete {
                frontier::reserve(&mut nodes, &columns, edges, &mut lexicon, &input, false);
            }
            let stamp = ColumnStamp::of(end, &nodes, &columns, raw, BEAM);
            // 四项全部相同才沿用:节点逐项相同(切片复用时是同一批 Arc)、源列代际、
            // 隔音符直通代际、束宽。
            if end < columns.len()
                && columns[end].stamp == stamp
                && same_nodes(&nodes, &columns[end].nodes)
            {
                verified += 1;
                continue;
            }
            // 首个不一致(或超出安全上界):该列及其后不再有旧列可比,用新节点重建,
            // 并给它一个全新的代际。
            columns.truncate(end);
            let mut column = build_column_traced(
                end,
                nodes,
                &columns,
                &input,
                BEAM,
                false,
                &mut scratch,
                &mut trace,
            );
            rebuilt_columns += 1;
            chart.next_generation += 1;
            column.generation = chart.next_generation;
            columns.push(column);
        }
    }
    let reused_columns = kept_columns + verified;
    // 前缀列命中/未命中按最终实际复用计:本轮重枚举作废的初始 `reuse` 不计入。
    perf::count(
        if reused_columns > 0 {
            perf::Counter::PrefixCacheHits
        } else {
            perf::Counter::PrefixCacheMisses
        },
        1,
    );
    let started = perf::Phase::start();
    let (last, mut cached_words) = if let Some(snapshot) = cached_last {
        (snapshot.column, Some(snapshot.prefix_words))
    } else {
        let stage = perf::Phase::start();
        // 末列每次重算,只有完全同键的末列快照才跳得过它。
        let mut last_nodes = match sliced_rows.as_mut() {
            Some(rows) => rows[n].take().unwrap_or_default(),
            None => cap_nodes(std::mem::take(&mut found[n]), true, NODE_CAP, n, &mut trace),
        };
        started.done(perf::CAP_NODES);
        stage.done_stage(perf::STAGE_WORD_GRAPH_ENUM);
        if frontier::enabled() && !variant.complete {
            frontier::reserve(&mut last_nodes, &columns, edges, &mut lexicon, &input, true);
        }
        let mut column = build_column_traced(
            n,
            last_nodes,
            &columns,
            &input,
            FINAL_BEAM_WIDTH,
            true,
            &mut scratch,
            &mut trace,
        );
        rebuilt_columns += 1;
        chart.next_generation += 1;
        column.generation = chart.next_generation;
        (column, None)
    };
    if let Some(t) = trace.as_mut() {
        t.set_truncated(truncated);
        for (end, column) in columns.iter().enumerate() {
            record_column(t, end, column);
        }
        record_column(t, n, &last);
        t.stage_texts(
            TraceStage::BeamPrune,
            last.beam
                .iter()
                .filter(|state| !state.text.is_empty())
                .map(|state| (state.text.clone(), n)),
        );
    }

    let cand_stage = perf::Phase::start();
    let detail = perf::Phase::start();
    let mut full: Vec<Candidate> = Vec::new();
    for state in &last.beam {
        if state.text.is_empty() {
            continue;
        }
        let nodes = state.nodes();
        let spans: Vec<(usize, usize)> = nodes
            .iter()
            .flat_map(|node| node.reading.spans.iter().copied())
            .collect();
        let key = nodes
            .iter()
            .map(|node| node.reading.keys.as_str())
            .collect::<Vec<_>>()
            .join("'");
        let penalized = user.penalized(&key, &state.text);
        let fuzzy_hint = match nodes.as_slice() {
            [only] => only.accent.as_deref(),
            _ => None,
        };
        let mut cand = Candidate::whole(raw.len(), state.text.clone(), state.score);
        cand.words = nodes.iter().map(|node| node.word.to_string()).collect();
        cand.language_evidence = state.language.evidence();
        cand.lexical_evidence = nodes.iter().all(|node| node.backed_reading())
            && (nodes.len() == 1
                || gram.is_some_and(|gram| {
                    nodes.windows(2).all(|pair| {
                        gram.attests_pair(&pair[0].word, &pair[1].word)
                            || gram
                                .conditional()
                                .is_some_and(|m| m.word_gain(&pair[0].word, &pair[1].word).1 > 0.)
                    })
                }));
        cand.consume = spans.len();
        cand.spans = spans;
        cand.channel = state.channel;
        cand.personal = state.personal;
        cand.personal_split.word = state.personal_word;
        cand.trusted = state.trusted;
        cand.exact = state.exact;
        cand.sentence = nodes.len() > 1 && state.edits == 0;
        cand.edits = state.edits;
        cand.freq = state.freq;
        cand.level = state.level;
        cand.learned = state.learned;
        cand.groups = state.groups;
        cand.relief = state.relief;
        cand.hint = hint_of(state.corrected, &key, fuzzy_hint);
        cand.learn_key = Some(key);
        cand.correction = state.corrected;
        cand.rejected = penalized;
        if let Some(t) = trace.as_mut() {
            t.candidate_words(
                &cand.text,
                nodes.iter().map(|node| {
                    let start = node.reading.spans.first().map_or(0, |span| span.0);
                    let end = node.reading.spans.last().map_or(start, |span| span.1);
                    (node.word.to_string(), start, end)
                }),
            );
        }
        full.push(cand);
    }
    // 右边界基础搭配:候选尾词 → 右侧开头词。只给吃完当前输入且右侧确认非空
    // 的整句候选;右文不拼进左文,也不影响未确认右文的旧行为。
    let personal = |cand: &mut Candidate| {
        // 词序加分同样只给精确读音的路径。
        let gain = if cand.exact {
            user.transition_bonus(previous, &cand.words)
        } else {
            0.0
        };
        cand.score += gain;
        cand.personal += gain;
        cand.personal_split.transition += gain;
    };
    full.iter_mut().for_each(personal);
    detail.done_detail(perf::DETAIL_CAND_FULL_BUILD);
    // 原样输入记忆:同一击键串上屏过的词。读音路径已经给出的词补上学习加分;没有的
    // (手误、简拼或读音路径够不着)按用户词先验补进整串候选。
    let detail = perf::Phase::start();
    let clause_start = at_clause_start(context);
    let actual = keystrokes.replace('\'', "");
    let expanded = (raw != keystrokes).then(|| raw.replace('\'', ""));
    let keys =
        std::iter::once(actual.as_str()).chain(expanded.as_deref().filter(|&key| key != actual));
    let mut raw_words = std::collections::BTreeMap::new();
    for key in keys {
        for (word, level, uses) in user.raw_words(key, context) {
            if word_mask.is_some_and(|mask| mask.contains(word)) {
                continue;
            }
            let best = raw_words.entry(word).or_insert((level, uses));
            if (level, uses) > *best {
                *best = (level, uses);
            }
        }
    }
    let anchors: HashSet<&str> = if !clause_start {
        raw_words
            .iter()
            .filter_map(|(&word, &(level, _))| {
                (level >= crate::user::PROMOTE_LEVEL).then_some(word)
            })
            .collect()
    } else {
        HashSet::new()
    };
    for (word, (level, uses)) in raw_words {
        if full.iter().any(|cand| cand.text == word) {
            if level > RAW_MIN_LEVEL {
                let gain = cache_gain(level);
                for cand in full.iter_mut().filter(|cand| cand.text == word) {
                    cand.score += gain;
                    cand.personal += gain;
                    cand.personal_split.raw += gain;
                    cand.level = cand.level.max(level);
                    cand.learned = true;
                }
            }
        } else if uses >= 1 && level > RAW_MIN_LEVEL {
            let mut cand = raw_candidate(raw.len(), word, level, total);
            let gain = prefix_gain(input_end, word, cand.score - cand.personal);
            cand.score += gain.total;
            cand.language_evidence = gain.evidence();
            full.push(cand);
        }
    }
    detail.done_detail(perf::DETAIL_CAND_RAW_WORDS);
    // 把末音节补成更长的音节。像 `bulianhougu` 这种少打末尾字母的输入,精确图
    // 只能给出碎词;补全让整词也有机会进首页。有精确词时补全要比它常用得多才算。
    let detail = perf::Phase::start();
    let exact = full
        .iter()
        .filter(|c| exact_full_word(raw, c))
        .map(|c| c.freq)
        .max()
        .unwrap_or(0);
    let floor = exact.saturating_mul(COMPLETION_OVERRIDE_RATIO);
    let completed = completion_candidates(raw, dict, total, user, word_mask, |w, l| {
        prefix_gain(input_end, w, l)
    });
    full.extend(completed.into_iter().filter(|c| c.freq >= floor));
    detail.done_detail(perf::DETAIL_CAND_COMPLETION);
    // 模糊组习惯减价只许「追赶」不许「超车」:减价最多把模糊读法填到不依赖
    // 减价时的最高位置,不能靠它重排任何读法的先后。减价仍参与束内竞争,可达性不变。
    let detail = perf::Phase::start();
    // 天花板取所有候选的 score−relief 最大:全模糊/简拼输入没有 edits==0 候选时,
    // 「无减价最高分」仍是一个良定义的保护位。
    let ceiling = full
        .iter()
        .map(|cand| cand.score - cand.relief)
        .fold(f64::NEG_INFINITY, f64::max)
        - 1e-9;
    for cand in full.iter_mut().filter(|cand| cand.relief > 0.0) {
        let unrelieved = cand.score - cand.relief;
        cand.score = cand.score.min(unrelieved.max(ceiling));
    }
    full.sort_by(|a, b| b.score.total_cmp(&a.score));
    // 同一句话可能由多种切分拼出,上屏文本完全相同;先按文本去重再占首页
    // 名额,否则重复整句会把前缀词挤进第一页,逐段上屏入口的位置忽前忽后。
    let (unique, full_merged) = dedup_full(full);
    detail.done_detail(perf::DETAIL_CAND_SORT_DEDUP_FULL);
    if let Some(t) = trace.as_mut() {
        t.stage(TraceStage::PathRecombine, &unique);
    }
    // 整串本身读得通时,纠错只作后备:首页先放字面读法,也不占分段入口的位置。
    let complete = lattice.complete;
    let mut full: Vec<Candidate> = Vec::with_capacity(unique.len());
    let mut fallback: Vec<Candidate> = Vec::new();
    for cand in unique {
        if complete && cand.correction && full.len() < FIRST_PAGE {
            fallback.push(cand);
        } else {
            full.push(cand);
        }
    }
    let at = full.len().min(FIRST_PAGE);
    let page = if at == 0 && !fallback.is_empty() {
        1
    } else {
        at
    };
    let later = full.split_off(at);
    full.extend(fallback);
    full.extend(later);
    // 单词候选:只取从输入开头起的词(选中后剩余输入继续组合)。
    let detail = perf::Phase::start();
    if let Some(prefix_words) = cached_words.as_ref() {
        for &(end, ref node) in prefix_words {
            push_word_node(
                input_end,
                end,
                node,
                user,
                &prefix_gain,
                &mut words,
                &mut trace,
            );
        }
    } else {
        for (end, column) in columns.iter().chain(std::iter::once(&last)).enumerate() {
            for node in &column.first_nodes {
                push_word_node(
                    input_end,
                    end,
                    node,
                    user,
                    &prefix_gain,
                    &mut words,
                    &mut trace,
                );
            }
        }
    }
    // 前缀词也吃同一份个人上下文,逐段上屏时第一段就能按习惯排序。
    words.iter_mut().for_each(personal);
    words.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            // 同一个词既能按完整音节也能按简拼命中时,优先吃满音节:
            // `haoyi` 里的「好」应上屏 hao,不能只吃掉 h 留下 aoyi。
            .then(
                b.spans
                    .last()
                    .map_or(0, |s| s.1)
                    .cmp(&a.spans.last().map_or(0, |s| s.1)),
            )
            .then(a.text.cmp(&b.text))
    });
    detail.done_detail(perf::DETAIL_CAND_PREFIX_WORDS);
    // 整句仍先按分数建立原始首选:这里沿用最初的一条前缀回退,保证整句不足时
    // 分段入口能参与精确保护并决定原始 head。展示分区交给唯一发布器。
    let detail = perf::Phase::start();
    let mut cands: Vec<Candidate> = Vec::new();
    let mut rest = full.into_iter();
    cands.extend(rest.by_ref().take(page));
    let taken: HashSet<String> = cands.iter().map(|c| c.text.clone()).collect();
    // 为首位保护提供分段回退，其余候选仍按实际消费位置去重。
    if let Some(index) = words.iter().position(|w| !taken.contains(&w.text)) {
        cands.push(words.remove(index));
    }
    cands.extend(rest);
    cands.extend(words);
    // 同一文本、同样吃完当前输入的候选对用户完全等价:上屏文字与剩余输入
    // 都相同,只是切分方式不同。保留分数最高的一条;吃完长度不同的前缀词
    // 仍然各自保留(例如「今天」既可能是整句也可能只吃掉前半段)。
    let equivalent_merged = dedup_equivalent(&mut cands);
    detail.done_detail(perf::DETAIL_CAND_MERGE_DEDUP_EQUIVALENT);
    if let Some(t) = trace.as_mut() {
        t.merge_summary(MergeSummary {
            full_merged,
            equivalent_merged,
            independent_whole: cands.iter().filter(|cand| cand.words.len() <= 1).count(),
            alternate_splits: cands.iter().filter(|cand| cand.words.len() > 1).count(),
        });
        t.stage(TraceStage::PoolMerge, &cands);
    }
    let detail = perf::Phase::start();
    if !clause_start {
        for cand in &mut cands {
            if cand.full && cand.trusted && !anchors.contains(cand.text.as_str()) {
                cand.suppress_promotion = true;
            }
        }
    }
    mark_weaker_readings(raw, &mut cands);
    if clause_start {
        mark_clause_particles(&mut cands);
    }
    protect_exact(&mut cands);
    detail.done_detail(perf::DETAIL_CAND_MARKS_PROTECT);
    if let Some(t) = trace.as_mut() {
        t.stage(TraceStage::FastRank, &cands);
    }
    cand_stage.done_stage(perf::STAGE_CANDIDATE_CONSTRUCTION);
    // 发布分层不在这里:解码只给出按分数排序的召回表,唯一发布器负责
    // 整句预算、阶梯前缀与单字分组。

    let detail = perf::Phase::start();
    if truncated {
        // 预算耗尽的末列快照与整串重枚举结果不对应:连快照一起丢掉。内部列不受影响,
        // 下一轮由逐节点验证决定是否沿用(见上方列循环)。
        chart.last_cache.clear();
    } else {
        let prefix_words = cached_words.take().unwrap_or_else(|| {
            let mut prefix = Vec::new();
            for (end, column) in columns.iter().enumerate() {
                prefix.extend(
                    column
                        .first_nodes
                        .iter()
                        .map(|node| (end, Arc::clone(node))),
                );
            }
            prefix.extend(last.first_nodes.iter().map(|node| (n, Arc::clone(node))));
            prefix
        });
        chart.store_last(raw, right, &finish, bounds, last, prefix_words);
    }
    chart.raw = raw.to_string();
    chart.finish = finish;
    chart.bounds = bounds.clone();
    chart.truncated = truncated;
    chart.valid_columns = if cache_hit { bound } else { columns.len() };
    #[cfg(test)]
    {
        chart.verified_columns += verified as u64;
    }
    chart.columns = columns;
    charts.scratch = scratch;
    charts.lexicon_cache = lexicon.into_cache();
    detail.done_detail(perf::DETAIL_CAND_CACHE_STORE);
    perf::work_decode(
        reused_columns,
        rebuilt_columns,
        false,
        cache_hit,
        input_end > 0 && !cache_hit,
    );
    Built { cands }
}

/// 从首音节直接召回字面单字，发布时不受词图节点或末束宽度限制。
fn literal_single_candidates(
    input_end: usize,
    initial: &[Unit],
    finish: &[bool],
    bounds: &[bool],
    lexicon: &mut Lexicon<'_>,
    user: &UserDict,
    gain: impl Fn(usize, &str, f64) -> Gain,
) -> Vec<Candidate> {
    let mut words = Vec::new();
    for unit in initial
        .iter()
        .filter(|unit| unit.cost == 0.0 && finish[unit.span.1])
    {
        let end = unit.span.1;
        let key = unit.literal.as_str();
        let bonus = !unit.abbrev || bounds[end];
        let exact = bonus && crate::lexicon::bonus_eligible(&[unit]);
        for hit in lexicon
            .lookup(&[unit], bonus)
            .iter()
            .filter(|hit| hit.chars == 1)
        {
            let language = gain(end, &hit.word, hit.prior);
            let mut cand = Candidate::whole(
                end,
                hit.word.as_ref(),
                hit.prior + hit.personal + language.total,
            );
            cand.language_evidence = language.evidence();
            cand.spans[0] = unit.span;
            cand.full = end == input_end;
            cand.trusted = hit.dictionary;
            cand.exact = exact;
            cand.lexical_evidence = cand.full && hit.freq > 0 && !unit.abbrev;
            cand.personal = hit.personal;
            cand.personal_split.word = hit.personal;
            cand.freq = hit.freq;
            cand.level = hit.level;
            cand.learned = hit.learned;
            cand.learn_key = Some(key.to_string());
            cand.rejected = user.penalized(key, &hit.word);
            words.push(cand);
        }
    }
    words
}

/// 整串精确整词:每个音节都必须是完整拼音,不能靠把半个音节当简拼凑出来。
/// `niha` 的「你好啊」来自 `ni h a`(`h` 当 `hao` 的简拼),这不是用户少打一个
/// 字母的证据;它不该挡住补全出的「你好」。
fn exact_full_word(raw: &str, cand: &Candidate) -> bool {
    cand.trusted
        && cand.freq >= COMPLETION_EXACT_MIN_FREQ
        && cand
            .spans
            .iter()
            .all(|&(start, end)| syllables::is_syllable(syllables::canonical(&raw[start..end])))
}

/// 末音节补全:把最后一个音节换成词典里更长的音节,只保留音节数不变、
/// 整词长度对得上的词条。没有精确整词时才调用,避免 `ni` 被补成 `nin/ning`
/// 这类无关候选挤进首页。
fn completion_candidates(
    raw: &str,
    dict: &Dictionary,
    total: f64,
    user: &UserDict,
    word_mask: Option<&crate::mask::WordMask>,
    gain: impl Fn(&str, f64) -> Gain,
) -> Vec<Candidate> {
    // 按最长音节切分输入,得到用户实际打出的音节序列。候选图里的切分可能
    // 来自模糊纠正,不能拿来当补全的基准。
    let spans = channel::first_path(raw);
    // 单音节输入不补全:用户可能只是打了一个完整的单字,`ni` 不该冒出 `nin/ning`。
    // 四音节以上按整句处理,补全会和整句候选抢首页,也拖慢每次按键。
    if spans.len() < 2 || spans.len() > COMPLETION_MAX_SYLLABLES {
        return Vec::new();
    }
    let typed: Vec<&str> = spans
        .iter()
        .map(|&(start, end)| syllables::canonical(&raw[start..end]))
        .collect();
    // 只补完整拼音。用户用简拼(`nih`)时补全会把 `h` 展开成几百个音节,
    // 首页灌满同前缀的猜测;简拼继续走原有整词路径。
    if !typed
        .iter()
        .all(|syllable| syllables::is_syllable(syllable))
    {
        return Vec::new();
    }
    let Some(last) = typed.last().copied() else {
        return Vec::new();
    };
    let prefix = typed[..typed.len() - 1].join("'");
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    // 直接枚举以末音节为前缀的合法音节,再按精确键取词。比扫整段前缀索引
    // 更稳:`ni'h` 的 64 条扫描很可能还没走到 `ni'hao`。
    for syllable in syllables::SYLLABLES {
        let syllable = *syllable;
        if syllable.len() <= last.len() || !syllable.starts_with(last) {
            continue;
        }
        let completed = syllables::canonical(syllable);
        if completed == last {
            continue;
        }
        let key = format!("{prefix}'{completed}");
        for entry in dict.lookup_exact(&key) {
            if word_mask.is_some_and(|mask| mask.contains(entry.word)) {
                continue;
            }
            if entry.word.chars().count() != typed.len() || !seen.insert(entry.word.to_string()) {
                continue;
            }
            let cost = COMPLETION_LETTER_COST * (completed.len() - last.len()) as f64;
            let score = (entry.freq.max(1) as f64 / total).ln()
                + CHAR_BONUS * entry.word.chars().count() as f64
                - WORD_PENALTY
                - cost;
            let language = gain(entry.word, score + cost);
            let mut cand = Candidate::whole(raw.len(), entry.word, score + language.total);
            cand.language_evidence = language.evidence();
            cand.channel = cost;
            cand.freq = entry.freq;
            cand.hint = Some(format!("补全 {}", key.replace('\'', " ")));
            cand.learn_key = Some(key.clone());
            cand.completion = true;
            // 末音节补全是猜出来的读法,不享受词序加分。
            cand.exact = false;
            cand.rejected = user.penalized(&key, &cand.text);
            out.push(cand);
        }
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out.truncate(COMPLETION_CAP);
    out
}

fn mark_clause_particles(cands: &mut [Candidate]) {
    // Keep interjections such as 啊 and 呀, which can stand on their own.
    let particle = |text: &str| matches!(text, "吧" | "吗" | "呢" | "嘛" | "呗" | "啦");
    let has_alternative = cands.iter().any(|cand| {
        cand.full
            && cand.trusted
            && cand.freq != 0
            && cand.edits == 0
            && cand.spans.len() == 1
            && !cand.rejected
            && !cand.weaker_reading
            && !cand.completion
            && !particle(&cand.text)
    });
    if has_alternative {
        for cand in cands
            .iter_mut()
            .filter(|cand| cand.full && cand.spans.len() == 1)
        {
            cand.needs_clause_prefix = particle(&cand.text);
        }
    }
}

fn mark_weaker_readings(raw: &str, cands: &mut [Candidate]) {
    let anchors: HashSet<Vec<(usize, usize)>> = cands
        .iter()
        .filter(|cand| {
            cand.full
                && cand.trusted
                && cand.freq != 0
                && cand.edits == 0
                && !cand.rejected
                && !cand.completion
        })
        .map(|cand| cand.spans.clone())
        .collect();
    for cand in cands
        .iter_mut()
        .filter(|cand| cand.full && cand.edits == 0 && !cand.completion)
    {
        cand.weaker_reading = anchors
            .iter()
            .any(|spans| channel::splits_into_initials(raw, spans, &cand.spans));
    }
}

/// 排序后的最后一道闸:没打错音时,常用精确整词固定首位。
///
/// 只锁首位,不锁整页。青简把全部精确候选压在模糊前,模糊可能永远翻不到;
/// 完全按分数排,80 倍词频差又会让高频模糊词压过精确词。这里取中间:
/// 精确常用词占第 1 位,模糊候选从第 2 位开始按分数竞争。
///
/// 学习覆盖优先于精确保护:同一按键下保持层级达到 [`PROMOTE_LEVEL`] 的词直接回到
/// 首位,与微软拼音、微信一致。词典外的新词第一次、第二次只进候选后段,用两三次才升首位;
/// 久不用则层级随保持率下降,慢慢退下去,但不删除。
///
/// 误选过的词(记忆仍清楚时)不许占首位:它被 `rejected` 标出,首位让给下一个未受罚的候选。
///
/// 多词整句也保护,但只在分数与首位接近时生效:整句没有单词条频次,
/// 勉强成立的精确切分(如 `zongguo` 拼出「总过」)不该顶掉真正的模糊词。
fn protect_exact(cands: &mut [Candidate]) {
    if cands.is_empty() {
        return;
    }
    // 学过的前缀词不能顶掉整句:回删分段上屏很常见,整句首选仍应由整句候选竞争。
    let has_full = cands.iter().any(|c| c.full);
    let learned = cands
        .iter()
        .enumerate()
        .filter(|(_, c)| c.learned_enough() && !c.rejected && (c.full || !has_full))
        .max_by(|a, b| a.1.score.total_cmp(&b.1.score))
        .map(|(i, _)| i);
    if let Some(index) = learned {
        cands[..=index].rotate_right(1);
    } else {
        let leader = cands[0].score;
        let leader_is_completion = cands[0].completion;
        // 首位是模糊/手误读法时,精确词要追到 margin 内才拉回首位;首位本身
        // 精确时保持原来的「常用精确词优先」,不看分数差。
        let weak_leader = cands[0].edits > 0;
        if let Some(index) = cands
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                !c.rejected
                    && !c.weaker_reading
                    && !c.needs_clause_prefix
                    && c.full
                    && c.edits == 0
                    && (c.trusted
                        && !leader_is_completion
                        && c.freq >= EXACT_PROTECT_MIN_FREQ
                        && (!weak_leader || c.score + EXACT_WORD_MARGIN >= leader)
                        || c.sentence
                            && !leader_is_completion
                            && c.score + EXACT_SENTENCE_MARGIN >= leader)
            })
            .max_by(|a, b| a.1.score.total_cmp(&b.1.score))
            .map(|(i, _)| i)
        {
            cands[..=index].rotate_right(1);
        }
    }
    // 误选的词不占首位:让给第一个未受罚的候选。
    if cands[0].rejected
        && let Some(index) = cands.iter().position(|c| !c.rejected)
    {
        cands[..=index].rotate_right(1);
    }
}
