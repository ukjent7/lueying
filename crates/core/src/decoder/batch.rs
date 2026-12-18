//! 按源列批量计算字符分。
//!
//! 旧路径对每个 (尾历史, 词) 调一次 `ConditionalModel::score_prepared`。同一源列里
//! 映射到同一个预测状态的尾历史,会把这些推进重复一遍。这里把源列编译成状态闭包
//! ([`ColumnPlan`]),对每个 (词, 状态) 只推进一次,其余单元从更低阶的状态继承:
//!
//! ```text
//! F(h, W).分数 = backoff(h) + F(fail(h), W).分数
//! F(h, W).结束 = F(fail(h), W).结束       // W = c + rest,h 没有 c 的直接边
//! ```
//!
//! 该等式成立,是因为自动机状态保留了所有带有效后继的历史,不存在的高阶直接边按原
//! 模型回退;消费首字符之后的有效历史只由命中的后继决定。于是「高阶状态没命中词首」
//! 的单元直接继承整个词的分数与结束状态,不必再推进词内第二、三、四个字符。
//!
//! 只有全部由基本汉字组成、且不超过 [`MAX_WORD_SYL`] 个字的词进矩阵。其余词(非汉字、
//! 扩展汉字、超长用户词)仍走原始 `score_prepared`,历史重置规则一字不改。
//!
//! 词级证据(§6.1–§6.5)同理按源列预处理:左搭配按「不同后缀 seed」、词对按「不同
//! 上一词」、右文边界按「不同结束状态」各算一次,最后按原来的浮点顺序组装。

use std::collections::HashMap;
use std::sync::Arc;

use lueying_dict::conditional::automaton::{CharAutomaton, Edge, ROOT, StateId};
use lueying_dict::conditional::{ConditionalModel, PairSeed, SCALE};
use lueying_dict::gram::Gram;

use super::column_plan::{ColumnPlan, SuffixPlan};
use super::language::{CharEnd, Evidence, RightPlan};
use super::{BeamScratch, Column, Input, MAX_WORD_SYL, Node, perf};

/// 出边不超过这个数时顺序扫描,不再二分。
const SMALL_EDGES: usize = 12;
/// 状态数乘词数不超过这个数时直接逐词评分,不建矩阵。
const SMALL_MATRIX: usize = 32;

/// 一个字符单元的结果:从某状态读整个词得到的整数分与结束状态。
#[derive(Clone, Copy, Default)]
pub(super) struct CharCell {
    pub(super) logp_q: i32,
    pub(super) end_state: StateId,
}

/// 词的 token 表示。只有基本汉字、且字符数不超上限的词能走批量矩阵。
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum WordTokens {
    /// 走原始 `score_prepared`。
    #[default]
    General,
    Basic {
        /// 从词首到词尾的字符,未用位为 0。
        tokens: [u16; MAX_WORD_SYL],
        len: u8,
    },
}

impl WordTokens {
    fn of(word: &str) -> Self {
        let mut tokens = [0u16; MAX_WORD_SYL];
        let mut len = 0;
        for ch in word.chars() {
            if len == MAX_WORD_SYL || !('一'..='鿿').contains(&ch) {
                return Self::General;
            }
            tokens[len] = ch as u16;
            len += 1;
        }
        if len == 0 {
            return Self::General;
        }
        Self::Basic {
            tokens,
            len: len as u8,
        }
    }

    /// 词首 token;`General` 没有。
    fn first(self) -> Option<u16> {
        match self {
            Self::Basic { tokens, .. } => Some(tokens[0]),
            Self::General => None,
        }
    }
}

/// 一个源列词节点的预处理结果。
///
/// 只为当前 source group 构造一次,不进长期缓存的 `Node`:词面仍从节点下标取。
#[derive(Clone, Copy)]
struct WordPlan {
    /// 该词在当前列 `nodes` 里的下标,与源列组的节点顺序一致。
    node_index: usize,
    tokens: WordTokens,
    /// 首字组下标;`WordTokens::General` 为 `u16::MAX`。
    first_group: u16,
}

/// 同一首字符的词节点。`words` 是 `first_group_words` 里的一段下标。
#[derive(Clone, Copy)]
struct FirstGroup {
    token: u16,
    begin: u16,
    end: u16,
}

/// 当前状态下真实命中的词首。
#[derive(Clone, Copy)]
struct DirectHit {
    group: u16,
    logp_q: i32,
    next: StateId,
}

/// 批量评分的复用缓冲。容量跨列保留,按实际尺寸 resize,热循环里不分配内存。
#[derive(Default)]
pub(super) struct BatchScratch {
    words: Vec<WordPlan>,
    first_groups: Vec<FirstGroup>,
    /// 每个首字组的词下标,组内按节点顺序。
    first_group_words: Vec<u16>,
    /// 首字 token 去重排序用的临时表。
    first_tokens: Vec<u16>,
    /// 首字组计数,建组时复用为前缀和/游标。
    first_counts: Vec<u16>,
    first_cursor: Vec<u16>,
    /// 词优先布局:`word * state_count + state`。
    char_cells: Vec<CharCell>,
    direct_hits: Vec<DirectHit>,
    state_count: usize,
    /// 词优先布局的左搭配分值:`word * left_seed_count + 后缀 seed`。
    left_values: Vec<f64>,
    /// 词优先布局的词对增益:`word * previous_count + 上一词`。
    pair_values: Vec<(f64, f64)>,
    /// 本组内每个结束状态的右文续接分(§6.4),组末清空。
    ///
    /// 结束状态是词尾消费完整个词之后的全局 `StateId`,不在本列的局部闭包里,所以按值记表
    /// 而不是按局部下标展开数组;容量只随本组真正出现过的结束状态增长。
    right_char_cache: HashMap<CharEnd, f64>,
    /// 只读诊断计数:关闭诊断时是 ZST,既不占内存也不产生指令。
    diag: Diag,
}

/// 一个源列的字符分走哪条路径。只影响算法选择,不影响候选集合。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Route {
    /// 逐词 `score_prepared`:无自动机、单条尾历史、或没有可批量的词。
    #[default]
    Scalar,
    /// 自动机逐词评分:极小矩阵不值得建表。
    Direct,
    /// 状态闭包矩阵。
    Matrix,
}

#[cfg(any(test, feature = "perf-metrics"))]
impl Route {
    /// [`Diag`] 里三张表的下标。
    fn index(self) -> usize {
        match self {
            Route::Scalar => 0,
            Route::Direct => 1,
            Route::Matrix => 2,
        }
    }
}

/// 条件增益的只读诊断计数(§5.6 / §6.2 / §6.4)。
///
/// 只在单元测试与 `perf-metrics` 基准构建里存在:产品构建里 [`Diag`] 是 ZST,下面
/// 每一处累加都编译成空,热循环不多一条指令。所有字段都是累计量,不参与任何评分、
/// 入束或排序决定,只把标量 / 逐词 / 矩阵三条路径和它们的规模分开摆出来。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Diag {
    /// 最近一个源列走的路径。
    #[cfg(any(test, feature = "perf-metrics"))]
    route: Route,
    /// 三条路径各自的源列组数,下标见 [`Route::index`]。
    #[cfg(any(test, feature = "perf-metrics"))]
    groups: [u64; 3],
    /// 三条路径各自评过的 (词, 尾历史) 单元数,下标见 [`Route::index`]。
    #[cfg(any(test, feature = "perf-metrics"))]
    rows: [u64; 3],
    /// 矩阵路线填过的格子数(`状态数 × 词数`)。
    #[cfg(any(test, feature = "perf-metrics"))]
    matrix_cells: u64,
    /// 首字直接命中次数(状态 × 首字组)。
    #[cfg(any(test, feature = "perf-metrics"))]
    direct_hits: u64,
    /// 从 fail 状态继承下来的矩阵格子数:状态去重后省掉的那部分推进。
    #[cfg(any(test, feature = "perf-metrics"))]
    inherited_cells: u64,
    /// 矩阵第四步词内续打的字符数。
    #[cfg(any(test, feature = "perf-metrics"))]
    continuation_chars: u64,
    /// 左搭配预查询项数:词数 × 本列不同后缀 seed 数(左项规模)。
    #[cfg(any(test, feature = "perf-metrics"))]
    left_cells: u64,
    /// 词对预查询项数:词数 × 本列不同上一词数(右项规模)。
    #[cfg(any(test, feature = "perf-metrics"))]
    pair_cells: u64,
    /// 右文去重表里真正算过的结束状态数。
    #[cfg(any(test, feature = "perf-metrics"))]
    right_ends: u64,
    /// 右文去重表命中、直接复用的次数。
    #[cfg(any(test, feature = "perf-metrics"))]
    right_reused: u64,
}

impl Diag {
    /// 一个源列开评:记下本次走的路径,并给该路径的组数加一。
    #[inline(always)]
    fn start_group(&mut self, route: Route) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.route = route;
            self.groups[route.index()] += 1;
        }
        #[cfg(not(any(test, feature = "perf-metrics")))]
        let _ = route;
    }

    /// 标量 `score_prepared` 路径评了一个 (词, 尾历史) 单元。
    #[inline(always)]
    fn scalar_row(&mut self) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.rows[Route::Scalar.index()] += 1;
        }
    }

    /// 自动机逐词路径评了一个 (词, 尾历史) 单元。
    #[inline(always)]
    fn direct_row(&mut self) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.rows[Route::Direct.index()] += 1;
        }
    }

    /// 矩阵路径取了一个 (词, 尾历史) 单元。
    #[inline(always)]
    fn matrix_row(&mut self) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.rows[Route::Matrix.index()] += 1;
        }
    }

    /// 矩阵一次性填了 `cells` 个格子。
    #[inline(always)]
    fn matrix_cells(&mut self, cells: u64) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.matrix_cells += cells;
        }
        #[cfg(not(any(test, feature = "perf-metrics")))]
        let _ = cells;
    }

    /// `n` 次首字直接命中。
    #[inline(always)]
    fn direct_hits(&mut self, n: u64) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.direct_hits += n;
        }
        #[cfg(not(any(test, feature = "perf-metrics")))]
        let _ = n;
    }

    /// 一个从 fail 状态继承下来的格子。
    #[inline(always)]
    fn inherited(&mut self) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.inherited_cells += 1;
        }
    }

    /// 一次词内续打字符。
    #[inline(always)]
    fn continuation(&mut self) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.continuation_chars += 1;
        }
    }

    /// 左搭配与词对预查询一次汇总 `left` / `pairs` 项。
    #[inline(always)]
    fn batched(&mut self, left: u64, pairs: u64) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            self.left_cells += left;
            self.pair_cells += pairs;
        }
        #[cfg(not(any(test, feature = "perf-metrics")))]
        let _ = (left, pairs);
    }

    /// 右文续接分:命中去重表(`true`)还是新算一个结束状态(`false`)。
    #[inline(always)]
    fn right_char(&mut self, reused: bool) {
        #[cfg(any(test, feature = "perf-metrics"))]
        {
            if reused {
                self.right_reused += 1;
            } else {
                self.right_ends += 1;
            }
        }
        #[cfg(not(any(test, feature = "perf-metrics")))]
        let _ = reused;
    }
}

/// 关闭诊断时 [`Diag`] 必须是 ZST:这是编译期断言,产品构建多一个字节都过不了,
/// 也就不可能给 `BatchScratch` 加内存或给热循环加指令。
#[cfg(not(any(test, feature = "perf-metrics")))]
const _: () = assert!(std::mem::size_of::<Diag>() == 0);

/// 给一个源列(同一 `start` 的连续词节点)算好所有尾历史的字符证据,把每个节点的尾增益
/// 压成标量总增益写进 `BeamScratch::total_by_tail`,并按旧顺序生成入束对。节点外层、
/// 状态内层的顺序与逐词路径完全一致。
#[allow(clippy::too_many_arguments)]
pub(super) fn score_source_group(
    begin: usize,
    group: &[Arc<Node>],
    prev: &Column,
    input: &Input<'_>,
    right: Option<&str>,
    final_column: bool,
    scratch: &mut BeamScratch,
    counters: &mut perf::Evidence,
) {
    if group.is_empty() {
        return;
    }
    let BeamScratch {
        next,
        total_by_tail,
        batch,
        ..
    } = scratch;
    let language = input.language;
    let model = language.conditional();
    let gram = language.gram();
    let automaton = model.and_then(|model| model.automaton());
    let plan = prev.plan.as_ref();
    // 小矩阵快速路径:源列没有可扩展的状态时没有尾历史要评,也没有入束对。
    if prev.beam.is_empty() {
        return;
    }
    // 没有自动机、只有一条尾历史或状态数乘词数很小时都不值得建矩阵。
    let mut route = Route::Scalar;
    if let Some(plan) = plan
        && automaton.is_some()
        && prev.tails.len() > 1
        && batch.plan_words(group, begin)
    {
        route = if plan.active_states.len() * batch.words.len() <= SMALL_MATRIX {
            Route::Direct
        } else {
            Route::Matrix
        };
    }
    // 诊断:记下本组走的是哪条路径,以及该路径的组数。
    batch.diag.start_group(route);
    if route == Route::Matrix
        && let (Some(automaton), Some(plan)) = (automaton, plan)
    {
        let started = perf::Phase::start();
        batch.fill(automaton, plan, counters);
        started.done_gain(perf::BATCH_FILL);
    }
    // §6.1 / §6.3:词级证据按 (词, 不同后缀 seed) 与 (词, 不同上一词)各算一次。
    // 这一步与矩阵路线无关:小矩阵快速路径同样用它们,取值与旧路径逐位相同。
    if let (Some(plan), Some(gram)) = (plan, gram) {
        let started = perf::Phase::start();
        batch.prepare_left(plan, group, gram, counters);
        started.done_gain(perf::PREPARE_LEFT);
        if let Some(model) = model {
            let started = perf::Phase::start();
            batch.prepare_pairs(plan, group, model, counters);
            started.done_gain(perf::PREPARE_PAIRS);
        }
    }
    // 右文续接分只在最后一列有意义,替本组清空上一组的去重表。
    batch.right_char_cache.clear();
    // 每个节点先把自己的每条尾历史压成一个标量总增益,再按旧顺序(节点外层、
    // 状态内层)生成入束对。入束对只依赖本节点的标量,所以顺序与旧实现逐项一致。
    total_by_tail.clear();
    total_by_tail.resize(prev.tails.len(), 0.0);
    for (offset, node) in group.iter().enumerate() {
        let right_word = language.right_word(&node.word, right);
        let word_tokens = match route {
            Route::Scalar => WordTokens::General,
            _ => {
                debug_assert_eq!(batch.words[offset].node_index, begin + offset);
                batch.words[offset].tokens
            }
        };
        let assemble_started = perf::Phase::start();
        // 主路径:矩阵路线、无右文、所有证据都来自本组预计算。分支提到尾循环外,
        // 直接按连续行切片取值;浮点组装顺序与原实现逐位一致。
        if route == Route::Matrix
            && right.is_none()
            && let Some(plan) = plan
            && gram.is_some()
            && model.is_some()
            && let WordTokens::Basic { .. } = word_tokens
        {
            let seeds = plan.left_seed_values.len();
            let previous = plan.previous_pair_seeds.len();
            let left_row = &batch.left_values[offset * seeds..(offset + 1) * seeds];
            let pair_row = &batch.pair_values[offset * previous..(offset + 1) * previous];
            let states = batch.state_count;
            let cell_row = &batch.char_cells[offset * states..(offset + 1) * states];
            for (tail_index, tail) in prev.tails.iter().enumerate() {
                let ids = plan.tail_ids[tail_index];
                // §6.2:按原来的从长到短顺序重新折叠最大值。
                let suffix = &plan.suffixes[usize::from(ids.suffix)];
                let left = if suffix.clause_start {
                    0.
                } else {
                    let mut best = 0.0f64;
                    for &id in &suffix.ids[..usize::from(suffix.len)] {
                        best = best.max(left_row[usize::from(id)]);
                    }
                    best
                };
                let pair = pair_row[usize::from(ids.last)];
                let cell = cell_row[usize::from(ids.char_state)];
                counters.gain();
                batch.diag.matrix_row();
                // 只要 `total`:明细在路径入束时才由 [`Materializer`] 重算。
                total_by_tail[tail_index] = language.assemble_total(
                    tail,
                    node.chars,
                    node.lexical,
                    final_column,
                    Evidence {
                        chars: f64::from(cell.logp_q) / SCALE,
                        left,
                        pair: pair.0,
                        internal: pair.1,
                        right_word,
                        right_char: 0.,
                        end_of_clause: 0.,
                    },
                );
            }
        } else {
            for (tail_index, tail) in prev.tails.iter().enumerate() {
                let tail_ids = plan.map(|plan| plan.tail_ids[tail_index]);
                // §6.2:每个不同后缀 seed 已在本组开头查过,这里只按原来的
                // 从长到短顺序重新折叠最大值。
                let left = match (plan, tail_ids, gram) {
                    (Some(plan), Some(ids), Some(_)) => batch.left_value(plan, offset, ids.suffix),
                    (_, _, Some(gram)) => {
                        counters.left();
                        gram.left_transition(&tail.suffix, &node.word)
                    }
                    (_, _, None) => 0.,
                };
                let pair = match (plan, tail_ids, model) {
                    (Some(plan), Some(ids), Some(_)) => batch.pair_value(plan, offset, ids.last),
                    _ => match (model, tail.last.as_deref()) {
                        (Some(model), Some(last)) => {
                            counters.pair();
                            model.word_gain(last, &node.word)
                        }
                        _ => (0., 0.),
                    },
                };
                // 诊断:逐单元区分「标量 `score_prepared`」与「矩阵取格」两种取值来源。
                match (route, word_tokens) {
                    (Route::Scalar, _) | (_, WordTokens::General) => batch.diag.scalar_row(),
                    (Route::Direct, _) => batch.diag.direct_row(),
                    (Route::Matrix, _) => batch.diag.matrix_row(),
                }
                let chars_data = match (route, word_tokens) {
                    (Route::Scalar, _) | (_, WordTokens::General) => model.map(|model| {
                        counters.score(node.chars);
                        let (end, chars) = model
                            .score_prepared(tail.chars.expect("conditional history"), &node.word);
                        (CharEnd::History(end), chars)
                    }),
                    (route, WordTokens::Basic { tokens, len }) => {
                        let automaton = automaton.expect("automaton route");
                        let plan = plan.expect("automaton route");
                        let local = plan.tail_ids[tail_index].char_state;
                        let cell = match route {
                            Route::Matrix => batch.cell(offset, local),
                            _ => {
                                let step = automaton.score_word(
                                    plan.active_states[local as usize],
                                    &tokens[..usize::from(len)],
                                );
                                counters.score(usize::from(len));
                                CharCell {
                                    logp_q: step.logp_q,
                                    end_state: step.next,
                                }
                            }
                        };
                        Some((
                            CharEnd::State(cell.end_state),
                            f64::from(cell.logp_q) / SCALE,
                        ))
                    }
                };
                // §6.4:右文续接分只依赖词尾状态,本组内按结束状态去重。
                let right_char = match (right, chars_data, model) {
                    (Some(_), Some((end, _)), Some(model)) => {
                        batch.right_char(&input.right_plan, model, end, counters)
                    }
                    _ => 0.,
                };
                counters.gain();
                // 只要 `total`:明细在路径入束时才由 [`Materializer`] 重算。
                let total = if gram.is_none() {
                    0.
                } else if model.is_none() {
                    left + right_word
                } else {
                    language.assemble_total(
                        tail,
                        node.chars,
                        node.lexical,
                        final_column,
                        Evidence {
                            chars: chars_data.map_or(0., |(_, chars)| chars),
                            left,
                            pair: pair.0,
                            internal: pair.1,
                            right_word,
                            right_char,
                            end_of_clause: 0.,
                        },
                    )
                };
                total_by_tail[tail_index] = total;
            }
        }
        assemble_started.done_gain(perf::ASSEMBLE_LOOP);
        let push_started = perf::Phase::start();
        for (state_index, state) in prev.beam.iter().enumerate() {
            let total = total_by_tail[prev.tail_of[state_index]];
            let drop = state.unlearned(node);
            next.push(super::Pair {
                score: state.score + node.score() + total - drop,
                node: (begin + offset) as u32,
                state: state_index as u32,
            });
        }
        push_started.done(perf::PUSH);
    }
}

impl BatchScratch {
    /// §6.1 / §6.2:每个词与每个不同后缀 seed 只查一次左搭配。
    fn prepare_left(
        &mut self,
        plan: &ColumnPlan,
        group: &[Arc<Node>],
        gram: &Gram,
        counters: &mut perf::Evidence,
    ) {
        let seeds = plan.left_seed_values.len();
        self.left_values.clear();
        self.left_values.resize(group.len() * seeds, 0.0);
        for (word, node) in group.iter().enumerate() {
            let base = word * seeds;
            // 批量查询的每一项都与单 seed 的旧查询逐位相同。
            gram.left_prepared_batch(
                &plan.left_seed_values,
                &node.word,
                &mut self.left_values[base..base + seeds],
            );
        }
        counters.left_many((group.len() * seeds) as u64);
        self.diag.batched((group.len() * seeds) as u64, 0);
    }

    /// §6.3:每个词与每个不同上一词只查一次词对增益。
    fn prepare_pairs(
        &mut self,
        plan: &ColumnPlan,
        group: &[Arc<Node>],
        model: &ConditionalModel,
        counters: &mut perf::Evidence,
    ) {
        let previous = plan.previous_pair_seeds.len();
        self.pair_values.clear();
        self.pair_values.resize(group.len() * previous, (0., 0.));
        let active = plan
            .previous_pair_seeds
            .iter()
            .filter(|&&seed| seed != PairSeed::EMPTY)
            .count() as u64;
        for (word, node) in group.iter().enumerate() {
            let base = word * previous;
            model.word_gain_prepared_batch(
                &plan.previous_pair_seeds,
                &node.word,
                &mut self.pair_values[base..base + previous],
            );
        }
        counters.pair_many(active * group.len() as u64);
        self.diag.batched(0, (group.len() * previous) as u64);
    }

    /// §6.2:某个词与某个后缀计划的左搭配分。按计划里的下标顺序(从长到短)
    /// 折叠,与旧 `left_transition` 的 `fold(0.0, f64::max)` 逐位相同。
    #[inline]
    fn left_value(&self, plan: &ColumnPlan, word: usize, suffix: u16) -> f64 {
        let suffix: &SuffixPlan = &plan.suffixes[usize::from(suffix)];
        if suffix.clause_start {
            return 0.;
        }
        let base = word * plan.left_seed_values.len();
        let mut best = 0.0f64;
        for &id in &suffix.ids[..usize::from(suffix.len)] {
            best = best.max(self.left_values[base + usize::from(id)]);
        }
        best
    }

    /// §6.3:某个词与某个上一词的词对增益。首词为 `(0.0, 0.0)`。
    #[inline]
    fn pair_value(&self, plan: &ColumnPlan, word: usize, last: u16) -> (f64, f64) {
        self.pair_values[word * plan.previous_pair_seeds.len() + usize::from(last)]
    }

    /// §6.4:某个结束状态的右文续接分。同一状态本组只算一次(去重表在组末清空)。
    #[inline]
    fn right_char(
        &mut self,
        plan: &RightPlan<'_>,
        model: &ConditionalModel,
        end: CharEnd,
        counters: &mut perf::Evidence,
    ) -> f64 {
        if !plan.has_char_bonus() {
            return 0.;
        }
        if let Some(&bonus) = self.right_char_cache.get(&end) {
            self.diag.right_char(true);
            return bonus;
        }
        self.diag.right_char(false);
        counters.right_char();
        let bonus = plan.char_bonus(model, end);
        self.right_char_cache.insert(end, bonus);
        bonus
    }

    /// 为一组词节点建立词计划与首字组。返回本组是否有可批量的词。
    fn plan_words(&mut self, group: &[Arc<Node>], begin: usize) -> bool {
        self.words.clear();
        self.first_groups.clear();
        self.first_group_words.clear();
        self.first_tokens.clear();
        for (offset, node) in group.iter().enumerate() {
            let tokens = WordTokens::of(&node.word);
            if let Some(token) = tokens.first() {
                self.first_tokens.push(token);
            }
            self.words.push(WordPlan {
                node_index: begin + offset,
                tokens,
                first_group: u16::MAX,
            });
        }
        self.first_tokens.sort_unstable();
        self.first_tokens.dedup();
        if self.first_tokens.is_empty() {
            return false;
        }
        // 首字组按 token 升序:求交时两边可以同时推进。
        for &token in &self.first_tokens {
            self.first_groups.push(FirstGroup {
                token,
                begin: 0,
                end: 0,
            });
        }
        self.first_counts.clear();
        self.first_counts.resize(self.first_groups.len(), 0);
        for word in 0..self.words.len() {
            let Some(token) = self.words[word].tokens.first() else {
                continue;
            };
            let Ok(group) = self
                .first_groups
                .binary_search_by_key(&token, |group| group.token)
            else {
                continue;
            };
            self.words[word].first_group = group as u16;
            self.first_counts[group] += 1;
        }
        // 前缀和:每组在 `first_group_words` 里占一段连续区间。
        let mut end = 0u16;
        self.first_cursor.clear();
        for (group, &count) in self.first_groups.iter_mut().zip(&self.first_counts) {
            group.begin = end;
            end += count;
            group.end = end;
            self.first_cursor.push(group.begin);
        }
        self.first_group_words.resize(usize::from(end), 0u16);
        for word in 0..self.words.len() {
            let group = self.words[word].first_group;
            if group == u16::MAX {
                continue;
            }
            let at = self.first_cursor[group as usize] as usize;
            self.first_group_words[at] = word as u16;
            self.first_cursor[group as usize] += 1;
        }
        true
    }

    /// 某个词在某个局部状态上的字符结果。只对 [`Route::Matrix`] 有效。
    #[inline]
    fn cell(&self, word: usize, state: u16) -> CharCell {
        self.char_cells[word * self.state_count + state as usize]
    }

    /// 按状态深度升序填满字符矩阵(五步里的前四步)。
    fn fill(
        &mut self,
        automaton: &CharAutomaton,
        plan: &ColumnPlan,
        evidence: &mut perf::Evidence,
    ) {
        let states = plan.active_states.len();
        let words = self.words.len();
        self.state_count = states;
        self.char_cells.clear();
        self.char_cells.resize(words * states, CharCell::default());
        self.diag.matrix_cells((words * states) as u64);
        evidence.char_matrix(states as u64, words as u64);
        // 第一步:ROOT 行。
        for word in 0..words {
            let WordTokens::Basic { tokens, len } = self.words[word].tokens else {
                continue;
            };
            let step = automaton.score_word(ROOT, &tokens[..usize::from(len)]);
            self.char_cells[word * states] = CharCell {
                logp_q: step.logp_q,
                end_state: step.next,
            };
            evidence.score(usize::from(len));
        }
        // 第二步到第四步:其余状态按深度升序;先把 fail 状态的结果连同回退权继承
        // 下来,再用真实命中覆盖。
        for state in 1..states {
            let fail = usize::from(plan.state_fail[state]);
            let backoff_q = plan.state_backoff_q[state];
            for word in 0..words {
                if self.words[word].tokens == WordTokens::General {
                    continue;
                }
                let inherited = self.char_cells[word * states + fail];
                self.char_cells[word * states + state] = CharCell {
                    logp_q: inherited.logp_q + backoff_q,
                    end_state: inherited.end_state,
                };
                evidence.inherited();
                self.diag.inherited();
            }
            let id = plan.active_states[state];
            if automaton.edge_len(id) == 0 {
                continue;
            }
            // 第三步:本状态的出边与词首求交。
            self.direct_hits.clear();
            self.intersect(automaton, id);
            let hits = self.direct_hits.len() as u64;
            evidence.direct_edges(hits);
            self.diag.direct_hits(hits);
            // 第四步:覆盖直接命中。单字词直接写首字结果,多字词只推进 `tokens[1..]`。
            for hit in 0..self.direct_hits.len() {
                let DirectHit {
                    group,
                    logp_q,
                    next,
                } = self.direct_hits[hit];
                let group = usize::from(group);
                let (begin, end) = (
                    usize::from(self.first_groups[group].begin),
                    usize::from(self.first_groups[group].end),
                );
                for slot in begin..end {
                    let word = usize::from(self.first_group_words[slot]);
                    let WordTokens::Basic { tokens, len } = self.words[word].tokens else {
                        continue;
                    };
                    let mut score_q = logp_q;
                    let mut end_state = next;
                    for &token in &tokens[1..usize::from(len)] {
                        let step = automaton.step(end_state, token);
                        score_q += step.logp_q;
                        end_state = step.next;
                        evidence.continuation();
                        self.diag.continuation();
                    }
                    self.char_cells[word * states + state] = CharCell {
                        logp_q: score_q,
                        end_state,
                    };
                    evidence.score(usize::from(len) - 1);
                }
            }
        }
    }

    /// 出边集合与首字组的交。按出边数量选算法,不为字符建哈希表。
    fn intersect(&mut self, automaton: &CharAutomaton, state: StateId) {
        let edges = automaton.edge_len(state);
        let groups = self.first_groups.len();
        if edges <= SMALL_EDGES {
            // 出边少:顺序扫描,两边都按 token 升序,一次归并即可。
            let mut group = 0;
            for index in 0..edges {
                let Some(edge) = automaton.edge(state, index) else {
                    return;
                };
                while group < groups && self.first_groups[group].token < edge.token {
                    group += 1;
                }
                if group == groups {
                    return;
                }
                if self.first_groups[group].token == edge.token {
                    self.push_hit(group, edge);
                    group += 1;
                }
            }
        } else if edges <= 4 * groups {
            // 中等出边集合:双指针归并。
            let (mut index, mut group) = (0, 0);
            while index < edges && group < groups {
                let Some(edge) = automaton.edge(state, index) else {
                    return;
                };
                let token = self.first_groups[group].token;
                if edge.token < token {
                    index += 1;
                } else if token < edge.token {
                    group += 1;
                } else {
                    self.push_hit(group, edge);
                    index += 1;
                    group += 1;
                }
            }
        } else {
            // 出边远多于词首:每个词首二分查找。
            for group in 0..groups {
                let token = self.first_groups[group].token;
                if let Some(step) = automaton.direct(state, token) {
                    self.direct_hits.push(DirectHit {
                        group: group as u16,
                        logp_q: step.logp_q,
                        next: step.next,
                    });
                }
            }
        }
    }

    #[inline]
    fn push_hit(&mut self, group: usize, edge: Edge) {
        self.direct_hits.push(DirectHit {
            group: group as u16,
            logp_q: edge.logp_q,
            next: edge.next,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::language::RightKind;
    use crate::decoder::{BEAM, History, Language, Link, Node, Reading, State, build_column, tail};
    use lueying_dict::conditional::{
        CharHistory, ConditionalModel, EMPTY, END, MAGIC, SLOT, char_key, checksum, index, slot,
    };
    use lueying_dict::gram::Gram;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    const A: u16 = '一' as u16;
    const B: u16 = '二' as u16;
    const C: u16 = '三' as u16;
    const E: u16 = '五' as u16;

    /// 夹具:周期串 `ABCABC…` 的全部 1–5 字窗口,外加 END 与非周期记录。
    ///
    /// 与 `dict` 侧自动机夹具同一张表:每条二阶以上的记录,它的前缀(去掉最老
    /// 字符)与历史(去掉被预测字符)都是记录,构建器能从 v1 无歧义恢复全部序列。
    fn fixture() -> Vec<(u64, [i16; 2])> {
        let rows: &[(&[u16], [i16; 2])] = &[
            (&[A], [100, -60]),
            (&[B], [200, -90]),
            (&[C], [300, -70]),
            (&[E], [500, 0]),
            (&[END], [50, 0]),
            (&[A, B], [210, -45]),
            (&[B, C], [220, -50]),
            (&[C, A], [230, -40]),
            (&[B, A], [250, -40]),
            (&[C, B], [260, -25]),
            (&[END, B], [30, 0]),
            (&[A, C], [EMPTY, 0]),
            (&[A, B, C], [310, -25]),
            (&[B, C, A], [320, -35]),
            (&[C, A, B], [330, -30]),
            (&[B, C, B], [340, 0]),
            (&[C, B, A], [400, -30]),
            (&[END, B, C], [20, 0]),
            (&[A, C, B], [350, -28]),
            (&[B, A, C], [EMPTY, 0]),
            (&[A, B, C, A], [410, -20]),
            (&[B, C, A, B], [420, -22]),
            (&[C, A, B, C], [430, -24]),
            (&[B, C, B, A], [440, 0]),
            (&[B, A, C, B], [450, 0]),
            (&[A, B, C, A, B], [510, 0]),
            (&[B, C, A, B, C], [520, 0]),
            (&[C, A, B, C, A], [530, 0]),
        ];
        rows.iter()
            .map(|(tokens, value)| (char_key(tokens), *value))
            .collect()
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "lyci-batch-{name}-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    /// 写一张最小的 LYCM v1 表(`slots * 12` 字节开放寻址)。
    fn write_model(path: &Path, rows: &[(u64, [i16; 2])]) {
        let slots = rows.len() * 2 + 7;
        let mut body = vec![0u8; slots * SLOT];
        for &(key, [p, w]) in rows {
            let mut at = slot(key, slots);
            while body[at * SLOT..at * SLOT + 8] != [0; 8] {
                at = (at + 1) % slots;
            }
            body[at * SLOT..at * SLOT + 8].copy_from_slice(&key.to_le_bytes());
            body[at * SLOT + 8..at * SLOT + 10].copy_from_slice(&p.to_le_bytes());
            body[at * SLOT + 10..at * SLOT + 12].copy_from_slice(&w.to_le_bytes());
        }
        let mut bytes = Vec::with_capacity(24 + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(slots as u64).to_le_bytes());
        bytes.extend_from_slice(&checksum(&body).to_le_bytes());
        bytes.extend_from_slice(&body);
        std::fs::write(path, bytes).unwrap();
    }

    /// 夹具写盘 → 构建索引 → 带索引重开(同目录自动加载)。
    fn fixture_model(name: &str) -> (ConditionalModel, PathBuf, PathBuf) {
        let bin = temp(name);
        let lyci = bin.with_extension("lyci");
        write_model(&bin, &fixture());
        let model = ConditionalModel::open(&bin).unwrap();
        assert!(!model.has_index(), "夹具目录里不该有索引");
        let (bytes, report) = index::build(&model).unwrap();
        assert_eq!(report.states, 17);
        assert_eq!(report.edges, 21);
        index::write_atomic(&lyci, &bytes).unwrap();
        let model = ConditionalModel::open(&bin).unwrap();
        assert!(model.has_index());
        (model, bin, lyci)
    }

    /// 字母表上长度 0–4 的全部历史(老 → 新)。
    fn windows() -> Vec<String> {
        let mut out = vec![String::new()];
        let mut level = vec![String::new()];
        let alphabet = ['一', '二', '三', '五', '六'];
        for _ in 0..4 {
            let mut next = Vec::new();
            for prefix in &level {
                for ch in alphabet {
                    let text = format!("{prefix}{ch}");
                    out.push(text.clone());
                    next.push(text);
                }
            }
            level = next;
        }
        out
    }

    /// 每个预测状态的代表历史(老 → 新),以及按历史顺序排好的尾状态表。
    fn state_histories(
        model: &ConditionalModel,
        automaton: &CharAutomaton,
    ) -> (Vec<StateId>, HashMap<StateId, String>) {
        let mut states = Vec::new();
        let mut history: HashMap<StateId, String> = HashMap::new();
        for text in windows() {
            let prepared = model.prepare(CharHistory::from_parts(&text, ""));
            let state = automaton.state_for_history(prepared.history());
            history.entry(state).or_insert(text);
            states.push(state);
        }
        (states, history)
    }

    /// 批量矩阵不读节点其余字段,只借用词面与字符数。
    fn node(word: &str) -> Arc<Node> {
        let chars = word.chars().count();
        Arc::new(Node {
            start: 0,
            word: Arc::from(word),
            lexical: 0.,
            channel: 0.,
            personal: 0.,
            reading: Arc::new(Reading {
                spans: Vec::new(),
                keys: String::new(),
                fully_spelled: false,
            }),
            trusted: false,
            exact: false,
            edits: 0,
            freq: 0,
            level: 0.,
            learned: false,
            chars,
            single: chars == 1,
            groups: 0,
            relief: 0.,
            accent: None,
            corrected: false,
            abbrev_multi: false,
        })
    }

    const WORDS: &[&str] = &[
        "一",
        "二",
        "一二",
        "二三",
        "一二三",
        "三二一",
        "四一二",
        "一二三四",
        "三二一五",
        "一二三一二",
        "二三四一二三",
        "一二三一二三一二",
    ];

    /// 从窗口文本造一条尾历史。
    ///
    /// `chars` 与 [`state_histories`] 的取法完全一致,所以 `ColumnPlan` 收回的状态
    /// 正好就是旧用例的那一组。
    fn histories(model: &ConditionalModel, left: &str) -> Vec<History> {
        windows()
            .into_iter()
            .map(|text| History {
                suffix: tail(left, &text),
                single_word: false,
                chars: Some(model.prepare(CharHistory::from_parts(&text, ""))),
                last: None,
            })
            .collect()
    }

    /// 批量矩阵的每个 (词, 状态) 单元必须与旧路径逐位相同,并为没有词首直接边的
    /// 状态复用整个词的 fail 结果(§5.6)。
    #[test]
    fn matrix_matches_prepared_scores() {
        let (model, bin, lyci) = fixture_model("cells");
        let automaton = model.automaton().unwrap();
        let (states, history) = state_histories(&model, automaton);
        let tails = histories(&model, "说人");
        assert_eq!(states.len(), tails.len());
        let plan = ColumnPlan::build(&tails, automaton).expect("column plan");
        assert_eq!(plan.active_states.len(), 17, "闭包覆盖全部状态");
        assert_eq!(plan.active_states[0], ROOT);
        assert_eq!(plan.state_fail[0], 0);
        assert_eq!(plan.state_backoff_q[0], 0);
        let nodes: Vec<Arc<Node>> = WORDS.iter().map(|word| node(word)).collect();
        let mut batch = BatchScratch::default();
        assert!(batch.plan_words(&nodes, 0), "全部是可批量词");
        assert_eq!(batch.words.len(), WORDS.len());
        // 首字组:token 升序,每个可批量词恰好出现一次。
        assert!(
            batch
                .first_groups
                .windows(2)
                .all(|pair| pair[0].token < pair[1].token)
        );
        let mut placed: Vec<u16> = batch.first_group_words.clone();
        placed.sort_unstable();
        assert_eq!(placed, (0..WORDS.len() as u16).collect::<Vec<_>>());
        let mut evidence = perf::Evidence::default();
        batch.fill(automaton, &plan, &mut evidence);
        let count = plan.active_states.len();
        for (word, text) in WORDS.iter().enumerate() {
            let WordTokens::Basic { tokens, .. } = batch.words[word].tokens else {
                panic!("{text} 应当可批量");
            };
            assert_eq!(batch.words[word].node_index, word);
            assert!(
                batch.first_groups[usize::from(batch.words[word].first_group)].token == tokens[0]
            );
            for (local, &id) in plan.active_states.iter().enumerate() {
                let left = &history[&id];
                let prepared = model.prepare(CharHistory::from_parts(left, ""));
                let (want_end, want) = model.score_prepared(prepared, text);
                let (_, direct) = model.score_text(prepared.history(), text);
                let cell = batch.cell(word, local as u16);
                assert_eq!(
                    cell.logp_q,
                    (want * SCALE) as i32,
                    "{text} @ {left:?} 整数分"
                );
                assert_eq!(
                    (f64::from(cell.logp_q) / SCALE).to_bits(),
                    want.to_bits(),
                    "{text} @ {left:?} 与 score_prepared 逐位相同"
                );
                assert_eq!(direct.to_bits(), want.to_bits(), "score_text 同分");
                assert_eq!(
                    cell.end_state,
                    automaton.state_for_history(want_end),
                    "{text} @ {left:?} 结束状态"
                );
                if local > 0 && automaton.direct(id, tokens[0]).is_none() {
                    let fail = usize::from(plan.state_fail[local]);
                    let inherited = batch.cell(word, fail as u16);
                    assert_eq!(
                        cell.logp_q,
                        inherited.logp_q + plan.state_backoff_q[local],
                        "{text} @ {left:?} 回退复用"
                    );
                    assert_eq!(cell.end_state, inherited.end_state);
                }
            }
        }
        assert!(count > 1);
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
    }

    /// 非基本汉字、扩展汉字、空词与超长词都不进矩阵。
    #[test]
    fn word_tokens_classify() {
        assert!(matches!(
            WordTokens::of("你好"),
            WordTokens::Basic { len: 2, .. }
        ));
        assert_eq!(WordTokens::of(""), WordTokens::General);
        assert_eq!(WordTokens::of("a好"), WordTokens::General);
        assert_eq!(WordTokens::of("好a"), WordTokens::General);
        assert_eq!(WordTokens::of("𠀀好"), WordTokens::General);
        assert_eq!(WordTokens::of("·"), WordTokens::General);
        assert!(matches!(
            WordTokens::of("一二三四五六七八"),
            WordTokens::Basic { len: 8, .. }
        ));
        assert_eq!(WordTokens::of("一二三四五六七八九"), WordTokens::General);
        // 只有普通词时才走批量路径。
        let mut batch = BatchScratch::default();
        let general = vec![node("a好"), node("𠀀")];
        assert!(!batch.plan_words(&general, 0));
    }

    /// 与 `crates/dict/src/gram.rs` 的 `fingerprint` 同款:词对 FNV-1a 取高 32 位。
    fn fingerprint(left: &str, right: &str) -> u32 {
        const OFFSET: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x100000001b3;
        let mut hash = OFFSET;
        for &b in left.as_bytes().iter().chain(&[0]) {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        for &b in right.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        (hash >> 32) as u32
    }

    /// 写一张最小的 LYCL v2 表(16 字节头 + 指纹区 + u8 分值区)。
    fn collocation(pairs: &[(&str, &str, f64)], name: &str) -> (Gram, PathBuf) {
        let mut pairs = pairs.to_vec();
        pairs.sort_by_key(|&(left, right, _)| fingerprint(left, right));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"LYCL");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        for &(left, right, _) in &pairs {
            bytes.extend_from_slice(&fingerprint(left, right).to_le_bytes());
        }
        for &(_, _, score) in &pairs {
            bytes.push((score * (255.0 / 6.0)).round() as u8);
        }
        let path = temp(name);
        std::fs::write(&path, &bytes).unwrap();
        (Gram::open_collocation(&path).unwrap(), path)
    }

    /// 造一条带词链接的路径状态:词面、末词、后缀都由它得出。
    fn path(words: &[&str]) -> State {
        let mut state = State::start();
        for word in words {
            let node = node(word);
            let mut text = state.text.clone();
            text.push_str(word);
            state.text = text;
            state.link = Some(Arc::new(Link {
                node,
                prev: state.link.take(),
            }));
        }
        state
    }

    /// 旧 `assemble` 里的右文字段,逐字抄下来作为逐位对照(§6.4)。
    fn reference_right_char(model: &ConditionalModel, right: Option<&str>, end: CharEnd) -> f64 {
        let Some(r) = right else {
            return 0.;
        };
        let closed = |end: CharEnd| match end {
            CharEnd::History(history) => model.end_of_clause(history),
            CharEnd::State(state) => model.automaton().unwrap().end_of_clause_at(state),
        };
        let advanced = |end: CharEnd, c: char| match end {
            CharEnd::History(mut history) => model.advance(&mut history, c).logp,
            CharEnd::State(state) => {
                f64::from(model.automaton().unwrap().step(state, c as u16).logp_q) / SCALE
            }
        };
        match r.chars().next() {
            None => 0.5 * closed(end),
            Some('。' | '！' | '？' | '!' | '?') => closed(end),
            Some(c) if ('一'..='鿿').contains(&c) => {
                0.5 * (advanced(end, c) - advanced(CharEnd::History(CharHistory::default()), c))
                    .clamp(-3., 3.)
            }
            _ => 0.,
        }
    }

    /// §6.4:一次预处理得到的右文续接分与旧逐次计算逐位相同,历史与状态两种形式都算。
    #[test]
    fn right_plan_matches_per_tail_boundary() {
        let (model, bin, lyci) = fixture_model("right");
        let automaton = model.automaton().unwrap();
        let (states, _) = state_histories(&model, automaton);
        let mut ends: Vec<CharEnd> = states.iter().map(|&state| CharEnd::State(state)).collect();
        ends.extend(
            ["", "一", "一二", "二三四", "一二三四"]
                .iter()
                .map(|text| CharEnd::History(CharHistory::from_parts(text, ""))),
        );
        for right in [
            None,
            Some(""),
            Some("。"),
            Some("！"),
            Some("计算"),
            Some("一二三"),
            Some("abc"),
            Some(" 一"),
            Some("。好"),
        ] {
            let plan = RightPlan::new(right, Some(&model));
            let expects_bonus = matches!(right, Some(r) if r.is_empty()
                || r.starts_with(['。', '！', '？', '!', '?'])
                || r.chars().next().is_some_and(|c| ('一'..='鿿').contains(&c)));
            assert_eq!(plan.has_char_bonus(), expects_bonus, "{right:?}");
            let end_of_clause = |end: CharEnd| match end {
                CharEnd::History(history) => model.end_of_clause(history),
                CharEnd::State(state) => automaton.end_of_clause_at(state),
            };
            for &end in &ends {
                let (bonus, clause) = plan.char_bonus_parts(&model, end);
                assert_eq!(
                    bonus.to_bits(),
                    reference_right_char(&model, right, end).to_bits(),
                    "{right:?} @ {end:?}"
                );
                assert_eq!(bonus.to_bits(), plan.char_bonus(&model, end).to_bits());
                let expected_clause = match right.and_then(|text| text.chars().next()) {
                    None if right == Some("") => end_of_clause(end),
                    Some('。' | '！' | '？' | '!' | '?') => end_of_clause(end),
                    _ => 0.,
                };
                assert_eq!(
                    clause.to_bits(),
                    expected_clause.to_bits(),
                    "句末明细 {right:?} @ {end:?}"
                );
            }
        }
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
    }

    /// §6.1–§6.5:一个源列的每个 (词, 尾历史) 增益必须与逐条旧路径逐位相同。
    #[test]
    fn source_group_gains_match_per_tail_path() {
        let (model, bin, lyci) = fixture_model("gain");
        // 词对表:左词取路径末词,右词取候选词。
        let (base, gram_path) = collocation(
            &[
                ("一", "计算", 2.5),
                ("一", "二三", 1.5),
                ("二", "计", 1.1),
                ("三", "计算一下", 2.0),
                ("一二三", "计算", 0.7),
                ("一", "一", 3.0),
                ("二三", "计算一下", 1.9),
            ],
            "gain-left",
        );
        let gram = base.with_conditional(model);
        let model = gram.conditional().expect("conditional model");
        let context = "说人";
        // 同一后缀的三条路径、不同末词的两条路径、句首列各一组。
        let beam = vec![
            path(&["一"]),
            path(&["二"]),
            path(&["一二"]),
            path(&["二三"]),
            path(&["一二三"]),
            path(&["一", "二三"]),
        ];
        let column = Column::new(Vec::new(), beam, context, Some(&gram));
        let plan = column.plan.as_ref().expect("状态闭包");
        assert!(
            plan.left_seed_values.len() < column.tails.len() * 3,
            "后缀 seed 已经去重"
        );
        assert!(plan.previous_pair_seeds.len() <= column.tails.len() + 1);
        // 同一末词的尾历史共用同一词对种子。
        let last_of = |tail: &History| tail.last.as_deref().map(str::to_string);
        for (a, tail_a) in column.tails.iter().enumerate() {
            for (b, tail_b) in column.tails.iter().enumerate() {
                if last_of(tail_a) == last_of(tail_b) {
                    assert_eq!(
                        plan.tail_ids[a].last, plan.tail_ids[b].last,
                        "{a} 与 {b} 同末词却不同种子"
                    );
                }
                if tail_a.suffix == tail_b.suffix {
                    assert_eq!(plan.tail_ids[a].suffix, plan.tail_ids[b].suffix);
                }
            }
        }
        let group: Vec<Arc<Node>> = ["一", "一二", "二三", "一二三", "三二一", "a好"]
            .iter()
            .map(|word| node(word))
            .collect();
        let language = Language(Some(&gram));
        for right in [None, Some(""), Some("。"), Some("计算一下"), Some("abc")] {
            let mut scratch = BeamScratch::default();
            let mut evidence = perf::Evidence::default();
            let input = Input {
                raw: "yi",
                context,
                language,
                right_plan: RightPlan::new(right, Some(model)),
            };
            score_source_group(
                0,
                &group,
                &column,
                &input,
                right,
                true,
                &mut scratch,
                &mut evidence,
            );
            // 入束对只带标量分:节点外层、状态内层,与旧实现逐项同序。
            assert_eq!(scratch.next.len(), group.len() * column.beam.len());
            let mut at = 0;
            for (offset, word) in group.iter().enumerate() {
                for (state_index, base) in column.beam.iter().enumerate() {
                    let tail = &column.tails[column.tail_of[state_index]];
                    let want =
                        language.gain(tail, &word.word, word.chars, word.lexical, right, true);
                    let pair = scratch.next[at];
                    assert_eq!(pair.node, offset as u32, "节点外层顺序");
                    assert_eq!(pair.state, state_index as u32, "状态内层顺序");
                    let score = base.score + word.score() + want.total - base.unlearned(word);
                    assert_eq!(
                        pair.score.to_bits(),
                        score.to_bits(),
                        "{right:?} {:?} @ {:?}",
                        word.word,
                        tail.suffix
                    );
                    at += 1;
                }
            }
            // §6.4:有右文时才进去重表,且只按不同结束状态记一次。
            let cached = scratch.batch.right_char_cache.len();
            match right {
                Some("") | Some("。") | Some("计算一下") => assert!(cached > 0),
                _ => assert_eq!(cached, 0),
            }
            assert!(cached <= group.len() * column.tails.len());
        }
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&gram_path);
    }

    /// 句首列的左搭配不查表:句首判断作用于整条尾历史。
    #[test]
    fn source_group_gains_match_at_clause_start() {
        let (model, bin, lyci) = fixture_model("clause");
        let (base, gram_path) = collocation(&[("人", "一", 2.0)], "clause-left");
        let gram = base.with_conditional(model);
        let model = gram.conditional().expect("conditional model");
        // 句号后接的整条前文:尾历史 "一句。" 以句号结尾,整列都是句首。
        let context = "上一句。";
        let column = Column::start(context, Some(&gram));
        let plan = column.plan.as_ref().expect("状态闭包");
        assert_eq!(column.tails.len(), 1);
        let ids = plan.tail_ids[0];
        assert_eq!(column.tails[0].suffix, "一句。");
        assert!(plan.suffixes[usize::from(ids.suffix)].clause_start);
        assert!(plan.left_seed_values.is_empty(), "句首列不预哈希任何后缀");
        let group: Vec<Arc<Node>> = ["一", "二三"].iter().map(|word| node(word)).collect();
        let language = Language(Some(&gram));
        let mut scratch = BeamScratch::default();
        let mut evidence = perf::Evidence::default();
        let input = Input {
            raw: "yi",
            context,
            language,
            right_plan: RightPlan::new(None, Some(model)),
        };
        score_source_group(
            0,
            &group,
            &column,
            &input,
            None,
            true,
            &mut scratch,
            &mut evidence,
        );
        let mut at = 0;
        for word in &group {
            for (state_index, base) in column.beam.iter().enumerate() {
                let tail = &column.tails[column.tail_of[state_index]];
                let want = language.gain(tail, &word.word, word.chars, word.lexical, None, true);
                let pair = scratch.next[at];
                let score = base.score + word.score() + want.total - base.unlearned(word);
                assert_eq!(pair.score.to_bits(), score.to_bits());
                at += 1;
            }
        }
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&gram_path);
    }

    /// §7.3 / §7.4:入束对的标量分带过整列,束首必须是参考总增益算出的最大值。
    ///
    /// `gram = None`、`model = None`、`automaton = Some` 三条路径都要走一遍,且内部列
    /// (`right = None`, `complete = false`)与末列(`right = Some`, `complete = true`)各一遍。
    /// 热循环标量分与入束后重新物化的分数逐位一致,靠 `Materializer::state` 里的断言把关。
    #[test]
    fn beam_top_matches_scalar_reference() {
        let (model, bin, lyci) = fixture_model("beam");
        let pairs = [
            ("一", "计算", 2.5),
            ("一", "二三", 1.5),
            ("二", "计", 1.1),
            ("一", "一", 3.0),
            ("二三", "计算一下", 1.9),
        ];
        let (bare, bare_path) = collocation(&pairs, "beam-bare");
        let (base, gram_path) = collocation(&pairs, "beam-left");
        let gram = base.with_conditional(model);
        let context = "说人";
        // 三个不同文本的源路径:一条单字路径、一个两字路径。
        let beam = vec![path(&["一"]), path(&["二"]), path(&["一二"])];
        let group: Vec<Arc<Node>> = ["一", "一二", "二三", "计算", "a好"]
            .iter()
            .map(|word| node(word))
            .collect();
        let cases = [
            ("无 Gram", Language(None)),
            ("无 LYCM", Language(Some(&bare))),
            ("完整证据", Language(Some(&gram))),
        ];
        for (name, language) in cases {
            for final_column in [false, true] {
                let right = final_column.then_some("计算一下");
                let input = Input {
                    raw: "yi",
                    context,
                    language,
                    right_plan: RightPlan::new(right, language.conditional()),
                };
                let source = Column::new(Vec::new(), beam.clone(), context, language.gram());
                let columns = [source];
                let mut scratch = BeamScratch::default();
                let built = build_column(
                    1,
                    group.clone(),
                    &columns,
                    &input,
                    BEAM,
                    final_column,
                    &mut scratch,
                );
                let mut best = f64::NEG_INFINITY;
                for word in &group {
                    let prev = &columns[word.start];
                    for (state_index, state) in prev.beam.iter().enumerate() {
                        let tail = &prev.tails[prev.tail_of[state_index]];
                        let gain = language.gain(
                            tail,
                            &word.word,
                            word.chars,
                            word.lexical,
                            right,
                            final_column,
                        );
                        let score = state.score + word.score() + gain.total - state.unlearned(word);
                        best = best.max(score);
                    }
                }
                assert_eq!(
                    built.beam.len(),
                    group.len() * columns[0].beam.len(),
                    "{name}: 这些组合的文本互不相同"
                );
                assert_eq!(
                    built.beam[0].score.to_bits(),
                    best.to_bits(),
                    "{name} final={final_column} 束首"
                );
            }
        }
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&bare_path);
        let _ = std::fs::remove_file(&gram_path);
        assert_eq!(std::mem::size_of::<super::super::Pair>(), 16);
    }

    /// 逐条尾历史的标量参考分:与 `Materializer` 同一条算术链,完全不碰批量路径。
    fn scalar_reference(
        language: Language<'_>,
        column: &Column,
        group: &[Arc<Node>],
        right: Option<&str>,
        final_column: bool,
    ) -> Vec<f64> {
        let mut out = Vec::with_capacity(group.len() * column.beam.len());
        for word in group {
            for (state_index, base) in column.beam.iter().enumerate() {
                let tail = &column.tails[column.tail_of[state_index]];
                let gain = language.gain(
                    tail,
                    &word.word,
                    word.chars,
                    word.lexical,
                    right,
                    final_column,
                );
                out.push(base.score + word.score() + gain.total - base.unlearned(word));
            }
        }
        out
    }

    /// 按分降序的下标序列。同分时保持原序(稳定排序),所以「全序零差」等价于
    /// 两条路径的下标序列逐项相同。
    fn order_of(scores: &[f64]) -> Vec<u32> {
        let mut at: Vec<u32> = (0..scores.len() as u32).collect();
        at.sort_by(|&a, &b| scores[b as usize].total_cmp(&scores[a as usize]));
        at
    }

    /// 生产默认路由核验:干净旧 `auto`,阈值 32,实验性末列 R 预备默认关闭。
    ///
    /// 这一条只是断言,不改任何东西:阈值 32 是纯算法选择(矩阵还是逐词),
    /// 标量路径只作正确性参考,三条路径的候选集合与分数必须完全一致。
    #[test]
    fn production_default_route_is_clean_auto() {
        // `状态数 × 词数` 不超过 32 时退回自动机逐词,不建矩阵。
        assert_eq!(SMALL_MATRIX, 32);
        // 出边不超过 12 时顺序扫描:只是求交算法选择,不影响取值。
        assert_eq!(SMALL_EDGES, 12);
        // 末列 R 预备默认关闭:没有右文时不产生任何边界分,也不进右文去重表。
        let none = RightPlan::new(None, None);
        assert_eq!(none.kind(), RightKind::Unknown);
        assert!(!none.has_char_bonus());
        assert_eq!(none.root_logp_q(), None);
        // 有字符模型时才有汉字续接分支;ROOT 分与 `advance(默认历史, 首字)` 逐位相同。
        let (model, bin, lyci) = fixture_model("default");
        assert_eq!(RightPlan::new(None, Some(&model)).kind(), RightKind::Unknown);
        let han = RightPlan::new(Some("计"), Some(&model));
        assert_eq!(han.kind(), RightKind::Han);
        let root = han.root_logp_q().expect("汉字分支带 ROOT 分");
        let logp = model.advance(&mut CharHistory::default(), '计').logp;
        assert_eq!((f64::from(root) / SCALE).to_bits(), logp.to_bits());
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
    }

    /// §5.6:标量参考与默认路径在固定历史/状态下分差 ≤ 1e-6,且全序零差。
    ///
    /// 默认路由三条分支各走一遍:大组走矩阵、极小组走自动机逐词、单条尾历史走
    /// 标量 `score_prepared`。三条都必须与逐条标量参考逐位同分,排序序列一模一样。
    #[test]
    fn default_route_matches_scalar_reference() {
        let (model, bin, lyci) = fixture_model("reference");
        let (base, gram_path) = collocation(
            &[
                ("一", "一二三", 2.5),
                ("二", "计算", 1.5),
                ("一二", "二三", 1.1),
                ("一", "三二一", 3.0),
                ("二三", "计算一下", 1.9),
            ],
            "reference-left",
        );
        let gram = base.with_conditional(model);
        let model = gram.conditional().expect("conditional model");
        let context = "说人";
        let beam = vec![
            path(&["一"]),
            path(&["二"]),
            path(&["一二"]),
            path(&["一", "二三"]),
        ];
        let column = Column::new(Vec::new(), beam, context, Some(&gram));
        let plan = column.plan.as_ref().expect("状态闭包");
        assert!(column.tails.len() > 1);
        let group: Vec<Arc<Node>> = ["一", "一二", "二三", "一二三", "三二一", "a好"]
            .iter()
            .map(|word| node(word))
            .collect();
        assert!(
            plan.active_states.len() * group.len() > SMALL_MATRIX,
            "这组必须走矩阵"
        );
        let basic = group
            .iter()
            .filter(|node| matches!(WordTokens::of(&node.word), WordTokens::Basic { .. }))
            .count() as u64;
        let language = Language(Some(&gram));
        let input = Input {
            raw: "yi",
            context,
            language,
            right_plan: RightPlan::new(None, Some(model)),
        };
        // 一、默认路由:大组走矩阵。
        let mut scratch = BeamScratch::default();
        let mut evidence = perf::Evidence::default();
        score_source_group(
            0,
            &group,
            &column,
            &input,
            None,
            true,
            &mut scratch,
            &mut evidence,
        );
        let diag = scratch.batch.diag;
        assert_eq!(diag.route, Route::Matrix);
        assert_eq!(diag.groups[Route::Matrix.index()], 1);
        assert_eq!(
            diag.matrix_cells,
            (plan.active_states.len() * group.len()) as u64,
            "矩阵一格不多一格不少"
        );
        assert_eq!(
            diag.rows[Route::Matrix.index()],
            basic * column.tails.len() as u64,
            "可批量词才取矩阵格子"
        );
        assert_eq!(
            diag.rows[Route::Scalar.index()],
            (group.len() as u64 - basic) * column.tails.len() as u64,
            "非基本汉字的词退回 score_prepared"
        );
        assert_eq!(diag.rows[Route::Direct.index()], 0);
        assert!(diag.direct_hits > 0, "矩阵必须命中过首字直接边");
        assert!(diag.inherited_cells > 0, "矩阵必须走过 fail 继承");
        assert!(diag.continuation_chars > 0, "多字词必须续打过词内字符");
        assert!(diag.left_cells > 0 && diag.pair_cells > 0);
        let want = scalar_reference(language, &column, &group, None, true);
        assert_eq!(scratch.next.len(), want.len());
        for (at, (pair, reference)) in scratch.next.iter().zip(&want).enumerate() {
            let delta = (pair.score - reference).abs();
            assert!(delta <= 1e-6, "第 {at} 对分差 {delta} 超限");
            assert_eq!(
                pair.score.to_bits(),
                reference.to_bits(),
                "第 {at} 对必须与标量参考逐位相同"
            );
        }
        let got: Vec<f64> = scratch.next.iter().map(|pair| pair.score).collect();
        assert_eq!(order_of(&got), order_of(&want), "全序必须零差");

        // 二、极小矩阵:同一个词只剩 17 个格子,退回自动机逐词。
        let single: Vec<Arc<Node>> = vec![node("一二三")];
        let mut direct = BeamScratch::default();
        let mut direct_evidence = perf::Evidence::default();
        score_source_group(
            0,
            &single,
            &column,
            &input,
            None,
            true,
            &mut direct,
            &mut direct_evidence,
        );
        assert_eq!(direct.batch.diag.route, Route::Direct);
        assert_eq!(direct.batch.diag.groups[Route::Direct.index()], 1);
        assert_eq!(
            direct.batch.diag.rows[Route::Direct.index()],
            column.tails.len() as u64
        );
        assert_eq!(direct.batch.diag.matrix_cells, 0, "逐词路径不建矩阵");
        let want = scalar_reference(language, &column, &single, None, true);
        let got: Vec<f64> = direct.next.iter().map(|pair| pair.score).collect();
        for (at, (got, reference)) in got.iter().zip(&want).enumerate() {
            assert_eq!(got.to_bits(), reference.to_bits(), "逐词第 {at} 对");
        }
        assert_eq!(order_of(&got), order_of(&want), "逐词全序必须零差");

        // 三、单条尾历史:标量 `score_prepared` 参考路径。
        let start = Column::start(context, Some(&gram));
        assert_eq!(start.tails.len(), 1);
        let start_plan = start.plan.as_ref().expect("状态闭包");
        let mut scalar = BeamScratch::default();
        let mut scalar_evidence = perf::Evidence::default();
        score_source_group(
            0,
            &group,
            &start,
            &input,
            None,
            true,
            &mut scalar,
            &mut scalar_evidence,
        );
        assert_eq!(scalar.batch.diag.route, Route::Scalar);
        assert_eq!(scalar.batch.diag.groups[Route::Scalar.index()], 1);
        assert_eq!(
            scalar.batch.diag.rows[Route::Scalar.index()],
            group.len() as u64
        );
        assert_eq!(scalar.batch.diag.rows[Route::Matrix.index()], 0);
        assert_eq!(scalar.batch.diag.matrix_cells, 0);
        assert_eq!(
            scalar.batch.diag.left_cells,
            (group.len() * start_plan.left_seed_values.len()) as u64
        );
        let want = scalar_reference(language, &start, &group, None, true);
        let got: Vec<f64> = scalar.next.iter().map(|pair| pair.score).collect();
        for (at, (got, reference)) in got.iter().zip(&want).enumerate() {
            assert_eq!(got.to_bits(), reference.to_bits(), "标量第 {at} 对");
        }
        assert_eq!(order_of(&got), order_of(&want), "标量全序必须零差");

        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&gram_path);
    }

    /// 只读诊断:状态去重数、左右项规模与右文去重命中都只记账,不改变任何取值。
    #[test]
    fn diag_reports_plan_scale_and_dedup() {
        let (model, bin, lyci) = fixture_model("scale");
        let (base, gram_path) = collocation(
            &[("一", "一二", 1.5), ("二三", "计算", 2.0)],
            "scale-left",
        );
        let gram = base.with_conditional(model);
        let model = gram.conditional().expect("conditional model");
        let context = "说人";
        // 同一文本出现两次:束宽大于尾历史数,尾历史按内容去重。
        let beam = vec![
            path(&["一"]),
            path(&["一"]),
            path(&["二"]),
            path(&["一二"]),
            path(&["一", "二三"]),
        ];
        let column = Column::new(Vec::new(), beam, context, Some(&gram));
        assert!(column.tails.len() < column.beam.len(), "尾历史必须去重");
        let plan = column.plan.as_ref().expect("状态闭包");
        let stats = plan.verify().expect("列计划必须自洽");
        assert_eq!(stats.tails, column.tails.len());
        assert_eq!(stats.tails, plan.tail_ids.len());
        assert_eq!(stats.active_states, plan.active_states.len());
        assert!(stats.predicted_states >= 1 && stats.predicted_states <= stats.tails);
        assert!(stats.active_states >= stats.predicted_states);
        assert!(stats.suffix_plans <= stats.tails);
        assert!(
            stats.left_seeds < stats.tails * 3,
            "后缀 seed 已按内容去重"
        );
        assert!(stats.previous_seeds >= 1 && stats.previous_seeds <= stats.tails + 1);
        assert_eq!(stats.clause_start_tails, 0);
        assert_eq!(plan.stats(), stats, "两次读取同一份表必须相同");

        // 句首列:整条尾历史是句首,不预哈希任何后缀 seed。
        let start = Column::start("上一句。", Some(&gram));
        let clause = start
            .plan
            .as_ref()
            .expect("状态闭包")
            .verify()
            .expect("句首列自洽");
        assert_eq!(clause.tails, 1);
        assert_eq!(clause.clause_start_tails, 1);
        assert_eq!(clause.left_seeds, 0);

        // 右文续接分:每个 (词, 尾历史) 要么新算一个结束状态,要么命中去重表。
        let group: Vec<Arc<Node>> = ["一", "一二", "二三", "一二三", "三二一", "一二三一二"]
            .iter()
            .map(|word| node(word))
            .collect();
        assert!(
            plan.active_states.len() * group.len() > SMALL_MATRIX,
            "这组必须走矩阵"
        );
        let right = Some("计算一下");
        let input = Input {
            raw: "yi",
            context,
            language: Language(Some(&gram)),
            right_plan: RightPlan::new(right, Some(model)),
        };
        let mut scratch = BeamScratch::default();
        let mut evidence = perf::Evidence::default();
        score_source_group(
            0,
            &group,
            &column,
            &input,
            right,
            true,
            &mut scratch,
            &mut evidence,
        );
        let diag = scratch.batch.diag;
        let cells = (group.len() * column.tails.len()) as u64;
        assert_eq!(diag.route, Route::Matrix);
        assert_eq!(
            diag.right_ends + diag.right_reused,
            cells,
            "每个单元只算一次或复用一次"
        );
        assert!(diag.right_ends >= 1);
        assert_eq!(
            scratch.batch.right_char_cache.len() as u64,
            diag.right_ends,
            "去重表条目数就是新算过的结束状态数"
        );
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_file(&gram_path);
    }
}
