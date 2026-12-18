//! 源列预处理:把一条源列的原始尾历史编译成按深度升序的局部状态闭包,并预哈希
//! 词级证据(§6.1–§6.3)。
//!
//! 批量字符评分(见 [`super::batch`])以源列为单位工作:同一列的词节点共用一份
//! [`ColumnPlan`],矩阵里每个局部状态占一行。原始尾历史只保留到局部状态下标的映射,
//! 映射到同一预测状态的尾历史共享整行结果——这正是旧路径重复推进的那部分工作。
//!
//! 词级证据在这里按「不同后缀 seed」「不同上一词」去重:同一源列的多条尾历史常常
//! 只差最后一两个字,逐条重新哈希左搭配与词对是纯粹的重复工作。

use std::collections::HashMap;

use lueying_dict::conditional::automaton::{CharAutomaton, ROOT, StateId};
use lueying_dict::conditional::{PairSeed, prepare_pair_left};
use lueying_dict::gram::Gram;

use super::language::History;

/// 一条原始尾历史在局部状态表中的位置。
#[derive(Clone, Copy)]
pub(super) struct TailIds {
    /// 该尾历史的预测状态在 [`ColumnPlan::active_states`] 中的下标。
    pub(super) char_state: u16,
    /// 该尾历史的左搭配后缀计划在 [`ColumnPlan::suffixes`] 中的下标。
    pub(super) suffix: u16,
    /// 该尾历史的上一词在 [`ColumnPlan::previous_pair_seeds`] 中的下标。
    pub(super) last: u16,
}

/// 一条尾历史的 LYCL 左搭配后缀计划(§6.2)。
///
/// `ids` 指向 [`ColumnPlan::left_seed_values`],按从长到短排列:与旧 `left_transition`
/// 折叠后缀的顺序一致。`len == 0`(句首)不查任何 seed。
#[derive(Clone, Copy)]
pub(super) struct SuffixPlan {
    /// 句首判断作用于整条 `History.suffix`,不是单个 `(后缀, 词)`。
    pub(super) clause_start: bool,
    pub(super) ids: [u16; 3],
    pub(super) len: u8,
}

/// 一条源列的状态闭包与词级预哈希表。`active_states[0]` 固定是 [`ROOT`]。
pub(super) struct ColumnPlan {
    /// 每个原始尾历史一条,与 `Column::tails` 一一对应。
    pub(super) tail_ids: Vec<TailIds>,
    /// 按 (深度, StateId) 升序排列的局部状态;ROOT 在最前。
    pub(super) active_states: Vec<StateId>,
    /// 每个局部状态的 `fail` 在 `active_states` 中的下标;ROOT 指向自己。
    pub(super) state_fail: Vec<u16>,
    /// 每个局部状态的整数回退权(`1/1024` nat);ROOT 为 0。
    pub(super) state_backoff_q: Vec<i32>,
    /// 每家尾历史的左搭配后缀计划,与 `Column::tails` 一一对应。
    pub(super) suffixes: Vec<SuffixPlan>,
    /// 本列用到的不同后缀 seed,按首次出现顺序。连续 `u64` 直接交给批量查询。
    pub(super) left_seed_values: Vec<u64>,
    /// 本列用到的不同上一词,下标 0 固定是首词 [`PairSeed::EMPTY`]。
    pub(super) previous_pair_seeds: Vec<PairSeed>,
}

/// 一个 [`ColumnPlan`] 的规模快照(只读诊断)。
///
/// 全部数值都从已经建好的表里直接数出来:建表时不为诊断多记一次账,产品构建里
/// 这个结构和它的两个入口都不编译,热路径一条指令都没多。
// 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
#[allow(dead_code)]
#[cfg(any(test, feature = "perf-metrics"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PlanStats {
    /// 原始尾历史条数,与 `Column::tails` 一一对应。
    pub(super) tails: usize,
    /// 局部状态闭包大小,含固定在首位的 [`ROOT`]。
    pub(super) active_states: usize,
    /// 尾历史映射到的不同预测状态数:矩阵里真正用到的行数(状态去重后)。
    pub(super) predicted_states: usize,
    /// 不同左搭配后缀计划的个数。
    pub(super) suffix_plans: usize,
    /// 不同左搭配后缀 seed 的个数:左项规模。
    pub(super) left_seeds: usize,
    /// 不同上一词的个数,含下标 0 的首词占位:右项规模。
    pub(super) previous_seeds: usize,
    /// 句首尾历史条数:这些尾历史不查左搭配。
    pub(super) clause_start_tails: usize,
}

impl ColumnPlan {
    /// 由每条尾历史建立局部闭包,并预哈希左搭配后缀与上一词词对。
    ///
    /// 状态数与 seed 数受束宽限制:每条尾历史最多再补四级回退,但转换仍走显式
    /// `try_from`,溢出时退回逐词路径,不猜测上限。
    pub(super) fn build(tails: &[History], automaton: &CharAutomaton) -> Option<Self> {
        let mut ids: HashMap<StateId, u16> = HashMap::with_capacity(tails.len() * 5 + 1);
        let mut active: Vec<StateId> = Vec::with_capacity(tails.len() * 5 + 1);
        ids.insert(ROOT, 0);
        active.push(ROOT);
        // 第一阶段:每条尾历史的预测状态。
        let mut tail_state = Vec::with_capacity(tails.len());
        for tail in tails {
            let prepared = tail.chars?;
            let state = automaton.state_for_history(prepared.history());
            tail_state.push(intern(&mut active, &mut ids, state)?);
        }
        // 第二阶段:左搭配后缀种子与上一词词对种子,按内容去重。
        let mut seeds: Vec<u64> = Vec::with_capacity(tails.len() * 2);
        let mut seed_ids: HashMap<u64, u16> = HashMap::with_capacity(tails.len() * 2);
        let mut previous: Vec<PairSeed> = Vec::with_capacity(tails.len());
        // 首词固定占下标 0:没有上一词的路径都指向它,词对分恒为零。
        previous.push(PairSeed::EMPTY);
        let mut previous_ids: HashMap<Option<&str>, u16> = HashMap::with_capacity(tails.len());
        previous_ids.insert(None, 0);
        let mut suffixes = Vec::with_capacity(tails.len());
        let mut suffix_ids: HashMap<&str, u16> = HashMap::with_capacity(tails.len());
        let mut tail_suffix = Vec::with_capacity(tails.len());
        let mut tail_last = Vec::with_capacity(tails.len());
        for tail in tails {
            // 后缀计划以真实后缀内容去重:同样的尾历史只查同样的 seed。
            let suffix = match suffix_ids.get(tail.suffix.as_str()) {
                Some(&id) => id,
                None => {
                    // 句首判断与后缀种子都由同一条 `History.suffix`(最多三字)得出。
                    let prepared = Gram::prepare_left(&tail.suffix);
                    let len = usize::from(prepared.len);
                    let mut plan = SuffixPlan {
                        clause_start: len == 0,
                        ids: [0; 3],
                        len: prepared.len,
                    };
                    for slot in 0..len {
                        plan.ids[slot] =
                            intern_seed(&mut seeds, &mut seed_ids, prepared.seeds[slot])?;
                    }
                    let id = u16::try_from(suffixes.len()).ok()?;
                    suffixes.push(plan);
                    suffix_ids.insert(tail.suffix.as_str(), id);
                    id
                }
            };
            tail_suffix.push(suffix);
            let last = match previous_ids.get(&tail.last.as_deref()) {
                Some(&id) => id,
                None => {
                    let id = u16::try_from(previous.len()).ok()?;
                    previous.push(
                        tail.last
                            .as_deref()
                            .map_or(PairSeed::EMPTY, prepare_pair_left),
                    );
                    previous_ids.insert(tail.last.as_deref(), id);
                    id
                }
            };
            tail_last.push(last);
        }
        // 第三阶段:补齐所有预测状态的 fail 链(含 ROOT),直到闭包不再增长。
        let mut at = 0;
        while at < active.len() {
            let fail = automaton.fail(active[at]);
            intern(&mut active, &mut ids, fail)?;
            at += 1;
        }
        // 深度升序:高阶状态总能从更低阶的状态继承;同深度按 StateId 稳定。
        // ROOT 深度 0 且编号 0,排序后仍在首位。
        let mut order: Vec<u16> = (0..u16::try_from(active.len()).ok()?).collect();
        order.sort_unstable_by_key(|&local| {
            (
                automaton.depth(active[local as usize]),
                active[local as usize],
            )
        });
        let mut moved = vec![0u16; active.len()];
        for (new, &old) in order.iter().enumerate() {
            moved[old as usize] = new as u16;
        }
        let active_states: Vec<StateId> = order.iter().map(|&old| active[old as usize]).collect();
        debug_assert_eq!(active_states[0], ROOT);
        let state_fail = active_states
            .iter()
            .map(|&state| {
                let fail = automaton.fail(state);
                let local = *ids.get(&fail).expect("fail closure");
                moved[local as usize]
            })
            .collect();
        let state_backoff_q = active_states
            .iter()
            .map(|&state| automaton.backoff_q(state))
            .collect();
        let tail_ids = tail_state
            .into_iter()
            .zip(tail_suffix)
            .zip(tail_last)
            .map(|((char_state, suffix), last)| TailIds {
                char_state: moved[char_state as usize],
                suffix,
                last,
            })
            .collect();
        Some(Self {
            tail_ids,
            active_states,
            state_fail,
            state_backoff_q,
            suffixes,
            left_seed_values: seeds,
            previous_pair_seeds: previous,
        })
    }

    /// 只读诊断:状态去重数与左右项规模。
    ///
    /// 从建好的表数出来,不改任何字段,也不在热循环里被调用。
    // 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
    #[allow(dead_code)]
    #[cfg(any(test, feature = "perf-metrics"))]
    pub(super) fn stats(&self) -> PlanStats {
        let mut used = vec![false; self.active_states.len()];
        let mut predicted_states = 0;
        let mut clause_start_tails = 0;
        for ids in &self.tail_ids {
            let slot = &mut used[usize::from(ids.char_state)];
            if !*slot {
                *slot = true;
                predicted_states += 1;
            }
            if self.suffixes[usize::from(ids.suffix)].clause_start {
                clause_start_tails += 1;
            }
        }
        PlanStats {
            tails: self.tail_ids.len(),
            active_states: self.active_states.len(),
            predicted_states,
            suffix_plans: self.suffixes.len(),
            left_seeds: self.left_seed_values.len(),
            previous_seeds: self.previous_pair_seeds.len(),
            clause_start_tails,
        }
    }

    /// 只读校验钩子:所有下标都在表内、ROOT 在首位、种子表按内容去重。
    ///
    /// 成功时一并返回 [`Self::stats`];失败时给出第一条不符的说明。只在诊断构建里
    /// 存在,产品构建里整个函数不编译。
    // 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
    #[allow(dead_code)]
    #[cfg(any(test, feature = "perf-metrics"))]
    pub(super) fn verify(&self) -> Result<PlanStats, &'static str> {
        let states = self.active_states.len();
        if self.active_states.first() != Some(&ROOT) {
            return Err("ROOT 必须是 active_states[0]");
        }
        if self.state_fail.len() != states || self.state_backoff_q.len() != states {
            return Err("fail/backoff 必须与 active_states 等长");
        }
        if self.state_fail[0] != 0 || self.state_backoff_q[0] != 0 {
            return Err("ROOT 的回退必须指向自己且权重为零");
        }
        if self
            .state_fail
            .iter()
            .any(|&fail| usize::from(fail) >= states)
        {
            return Err("fail 下标越界");
        }
        if self.previous_pair_seeds.first() != Some(&PairSeed::EMPTY) {
            return Err("下标 0 必须是首词占位");
        }
        for plan in &self.suffixes {
            let len = usize::from(plan.len);
            if len > plan.ids.len() {
                return Err("后缀计划长度越界");
            }
            if plan.clause_start != (len == 0) {
                return Err("句首标记必须与空后缀一致");
            }
            if plan.ids[..len]
                .iter()
                .any(|&id| usize::from(id) >= self.left_seed_values.len())
            {
                return Err("后缀 seed 下标越界");
            }
        }
        for ids in &self.tail_ids {
            if usize::from(ids.char_state) >= states {
                return Err("预测状态下标越界");
            }
            if usize::from(ids.suffix) >= self.suffixes.len() {
                return Err("后缀计划下标越界");
            }
            if usize::from(ids.last) >= self.previous_pair_seeds.len() {
                return Err("上一词下标越界");
            }
        }
        if !all_distinct(&self.left_seed_values) || !all_distinct(&self.previous_pair_seeds) {
            return Err("种子表必须按内容去重");
        }
        Ok(self.stats())
    }
}

/// 表内是否两两不同。只给诊断校验用:表最多束宽量级,平方比较足够。
// 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
#[allow(dead_code)]
#[cfg(any(test, feature = "perf-metrics"))]
fn all_distinct<T: PartialEq>(items: &[T]) -> bool {
    items
        .iter()
        .enumerate()
        .all(|(at, item)| !items[..at].contains(item))
}

/// 把后缀 seed 放进去重表,返回局部下标。局部编号用 `u16`,超出即放弃批量路径。
fn intern_seed(seeds: &mut Vec<u64>, ids: &mut HashMap<u64, u16>, seed: u64) -> Option<u16> {
    if let Some(&at) = ids.get(&seed) {
        return Some(at);
    }
    let at = u16::try_from(seeds.len()).ok()?;
    seeds.push(seed);
    ids.insert(seed, at);
    Some(at)
}

/// 把状态放进闭包,返回它的局部下标。局部编号用 `u16`,超出即放弃批量路径。
fn intern(
    active: &mut Vec<StateId>,
    ids: &mut HashMap<StateId, u16>,
    state: StateId,
) -> Option<u16> {
    if let Some(&at) = ids.get(&state) {
        return Some(at);
    }
    let at = u16::try_from(active.len()).ok()?;
    active.push(state);
    ids.insert(state, at);
    Some(at)
}
