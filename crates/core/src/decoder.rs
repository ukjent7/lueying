//! 解码:音节图上的词图 Viterbi,一次解码产出全部候选。
//!
//! 词图按**原始字节位置**建:同一串输入的所有切分与所有读法天然并存。路径分 = Σ 词的
//! 语言分 + Σ 搭配分 − Σ 读法代价;第一个词的搭配分取已上屏的文字,所以 1–3 字一段地打
//! 时,每段都接着上文解码。
//!
//! 按键是增量的:组合通常只在末尾增删一个字母,前缀位置上的束与词节点不变。[`Charts`]
//! 保留上一次解码的各位置列,只重算变化的尾部。复用的条件是前缀字节、末尾可完成性、
//! 规范音节边界与整串级标志([`Variant`])都相同,此时结果与整串从头算逐位相等。
//!
//! 词频、个人记忆、信道分别累积。字符历史由上文与已解码文本唯一决定；
//! 搭配还依赖前一词，因此同一文本允许保留独立切分。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lueying_dict::gram::{CONTEXT_CHARS, Gram, at_clause_start};
use lueying_dict::{Dictionary, Fuzzy, syllables};

use crate::channel::{self, Unit};
use crate::lexicon::{
    CHAR_BONUS, Lexicon, LexiconCache, RAW_MIN_LEVEL, WORD_PENALTY, cache_gain, raw_candidate,
};
use crate::perf;
use crate::query::{BuildArgs, Built, Candidate};
use crate::trace;
use crate::user::UserDict;

/// 中间位置每个终点保留的不同文本路径数。
const BEAM: usize = 200;
/// 末位束宽。公开拼句数在候选发布时单独控制。
const BEAM_LAST: usize = 300;

/// 解码阶段同文本/同消费终点的等价路径合并摘要。
///
/// 只记录淘汰了多少条等价路径、仍保留了多少种独立形态;不参与束淘汰、去重选择
/// 或排序。开启追踪时写进 [`crate::trace::TraceReport`],关闭时不产生任何记录。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MergeSummary {
    /// 同文本整句去重吸收的候选数。
    pub full_merged: usize,
    /// 同文本且同消费终点的等价去重吸收的候选数。
    pub equivalent_merged: usize,
    /// 去重后仍以独立单条切分保留的候选数。
    pub independent_whole: usize,
    /// 去重后以多词拼句形式保留的候选数。
    pub alternate_splits: usize,
}
/// 每个 (起点, 终点) 保留的最高分节点数。同音字里正确的字常排在前十之外,要靠束与
/// 重排才能认出来;节点限额与束宽同时放大才有效(见 design.txt)。
const NODE_CAP: usize = 48;
/// 一个词吃掉整串输入时不需要再和别的词拼接,多留几条也不增加解码量。
const NODE_CAP_WHOLE: usize = 96;
/// 多单元纯简拼词(如 `sx`、`sn`)的首字母命中数远多于全拼:它们不产生模糊/手误
/// 组合,放宽到整串词的上限也不会放大普通输入的枚举量。
const NODE_CAP_ABBREV: usize = 80;
/// 一个词最多几个音节(与词库最长词组一致)。词表查询的栈上单位数组按它定长。
pub(crate) const MAX_WORD_SYL: usize = 8;
/// 建图访问预算:简拼混合输入的组合可能很多,超出后停止扩词。超出时结果依赖整串:
/// 调用方必须从 0 全量重枚举,只有逐节点验证完全一致的内部前缀列能复用,末列快照失效。
const NODE_BUDGET: usize = 4096;
/// 一个词里最多几处手误。手误通道整句全程开放后,枚举量与误救风险都随词数放大,
/// 长句仍限一处;短输入放宽到两处,真实手快常在一词里连犯两下。
const MAX_WORD_TYPOS: usize = 2;
const MAX_WORD_TYPOS_LONG: usize = 1;
/// 一个词里最多几处模糊改动。超过这个字节数按长句处理,只留单点模糊,否则索引查询
/// 随音节数放大,首键延迟会被拖到几十毫秒。
const MAX_WORD_EDITS: usize = 3;
const MAX_WORD_EDITS_LONG: usize = 1;
const LONG_INPUT_BYTES: usize = 30;
mod language;
use language::{Gain, History, Language};
mod batch;
mod column_plan;
/// 每处模糊改动的代价;末音节补全按少打的字母数计。
const COMPLETION_LETTER_COST: f64 = std::f64::consts::LN_2;
/// 精确首位保护的最低词频。只要词库给出非零频次,就优先保住用户实际打出的
/// 全拼整词;零频长尾仍按分数竞争,避免把无意义词条顶到首位。
const EXACT_PROTECT_MIN_FREQ: u64 = 1;
/// 整句精确保护允许的落后幅度(对数概率)。整句没有词典频次背书,只有分数
/// 与首位接近时才说明两种读法都成立;差距过大留给模糊读法。
/// 3.0 会让「藏书/参数」这类词频差 20–50 倍的精确整句落在门外,放宽到 5.0;
/// 口音语料与中立难例一起看,若保护了「总过」这类勉强切分就回收。
pub(crate) const EXACT_SENTENCE_MARGIN: f64 = 5.0;
/// 首位已经是模糊/手误读法时,精确词要追到多近才允许被拉回首位。
/// 精确路径相对弱的时候,纠错读法应当保留领先;只有精确词分数接近时才按
/// 「常用精确词优先」处理。1.5 nat ≈ 4.5 倍词频,足够挡住明确的模糊读法。
pub(crate) const EXACT_WORD_MARGIN: f64 = 1.5;
/// 精确整词达到这个频次就不补全;1 表示只要词典里有整词就不猜用户少打了字母。
const COMPLETION_EXACT_MIN_FREQ: u64 = 1;
/// 补全词频超过精确词这么多倍时,精确词只是语料碎片,不能挡住补全:
/// `niha` 的「你哈」不该挡住「你好」,`nanshen` 的「男神」仍挡住「男生」。
const COMPLETION_OVERRIDE_RATIO: u64 = 16;
/// 补全只面向词,不面向整句。四音节以上的输入按句子处理,避免长句每次
/// 按键都去枚举末音节,把整句候选挤出首页。
const COMPLETION_MAX_SYLLABLES: usize = 4;
/// 上下文前缀图最多保留几种整串级变体(见 [`Variant`])。
const CHARTS_KEPT: usize = 4;
/// 每张前缀图最多保留几个末列快照:退格、换右文再换回时可直接复用。
const LAST_CACHE_KEPT: usize = 32;
/// 词命中缓存的条目上限;一次输入用到的单元串远少于此。
const HITS_KEPT: usize = 1 << 14;

/// 词图节点:一个词覆盖 `[start, end)` 这段原始输入。
struct Node {
    start: usize,
    word: Arc<str>,
    lexical: f64,
    /// 读法代价(已扣模糊组学习的减免)。
    channel: f64,
    /// `score` 里来自用户选词次数的部分。
    personal: f64,
    reading: Arc<Reading>,
    /// 零代价读法的词典命中;简拼也算,全拼串里混入的简拼有代价,不算。
    trusted: bool,
    /// 读法是精确读音:没有简拼、手误或模糊改动。学习的词序加分只给精确路径。
    exact: bool,
    edits: usize,
    freq: u64,
    /// 用户在这组音节上的有效层级。
    level: f64,
    /// 用户在这组音节上直接学过这个词。
    learned: bool,
    /// 词面字符数;`Language::gain` 每个尾历史都要用,预先算一次。
    chars: usize,
    /// 单字词。多词拼句里单字的学习分要扣掉。
    single: bool,
    groups: u8,
    /// 这个读法吃到的模糊组学习减价(已含在 `score` 里)。
    relief: f64,
    /// 模糊候选的词条键,展示时做注音提示。
    accent: Option<Arc<str>>,
    corrected: bool,
    /// 读法由至少两个纯简拼单元组成,且没有模糊/手误。这类词节点使用
    /// [`NODE_CAP_ABBREV`],不受普通节点的 [`NODE_CAP`] 限制。
    abbrev_multi: bool,
}

impl Node {
    #[inline]
    fn score(&self) -> f64 {
        self.lexical + self.personal - self.channel
    }

    #[inline]
    fn backed_reading(&self) -> bool {
        self.freq > 0 && self.reading.fully_spelled
    }
}

/// 同一串单元读出的词共用这份区间与学习键。
struct Reading {
    spans: Vec<(usize, usize)>,
    /// 手误音节取纠正后的音节,其余取原文。
    keys: String,
    fully_spelled: bool,
}

/// DFS 累积状态:随单元串推进一次性累加,避开每次 `admits`/`emit` 重扫 `units`。
///
/// 每一项都对应旧的逐项重扫规则,见 [`Walker::admits`] 与 [`Walker::emit`]。
#[derive(Clone, Copy, Default)]
struct WalkStats {
    /// 读法总代价。初版仍由 `emit` 用原来的求和式得到,这里只为将来预留。
    #[allow(dead_code)]
    cost: f64,
    edits: usize,
    /// 手误处数 = `count(typo) - count(paired)`。
    typos: usize,
    groups: u8,
    has_abbrev: bool,
    /// 有简拼且不是手误产生的单元(跨界换位产生的尾声母属于同一条弧)。
    independent_abbrev: bool,
    /// 整串单元都能给学习加分(见 [`crate::lexicon::unit_eligible`])。
    eligible: bool,
    /// 每个单元都是全拼、非手误。
    fully_spelled: bool,
}

impl WalkStats {
    /// 空单元串的初值。
    fn start() -> Self {
        Self {
            cost: 0.0,
            edits: 0,
            typos: 0,
            groups: 0,
            has_abbrev: false,
            independent_abbrev: false,
            eligible: true,
            fully_spelled: true,
        }
    }

    /// 接上一个单元。规则与旧的 `typos` / `admits` / `emit` 逐项对应。
    #[inline]
    fn push(&mut self, unit: &Unit) {
        self.cost += unit.cost;
        self.edits += unit.edits;
        self.typos += usize::from(unit.typo);
        // 一次跨界换位改写两个读音，只占一个手误名额:头部单元抵掉它自己的那一次。
        if unit.paired.is_some() {
            self.typos = self.typos.saturating_sub(1);
        }
        self.groups |= unit.groups;
        self.has_abbrev |= unit.abbrev;
        self.independent_abbrev |= unit.abbrev && !unit.typo;
        self.eligible &= crate::lexicon::unit_eligible(unit);
        self.fully_spelled &= !unit.abbrev && !unit.typo;
    }
}

/// 一个 DFS root 的实际读取依赖。只记位置,不记内容:内容变化由变化前缀和判定。
#[derive(Clone, Copy, Default)]
struct RootInfo {
    /// 这一轮确实执行了 DFS(不是被起点条件跳过)。
    valid: bool,
    /// 读过的最远位置:finish、raw、edges、unit 终点与 bounds 全算在内。
    max_read: usize,
    /// 所有通过 finish 的潜在 `emit` 终点最大值(含被 `first_end` 拦下的)。
    max_emit: usize,
    /// 到达过 `raw.len()`。
    touched_eof: bool,
    /// 这个 root 的 DFS 耗尽过访问预算。
    truncated: bool,
}

impl RootInfo {
    #[inline]
    fn touch_read(&mut self, pos: usize) {
        self.max_read = self.max_read.max(pos);
    }

    #[inline]
    fn touch_emit(&mut self, end: usize) {
        self.max_emit = self.max_emit.max(end);
    }
}

/// 上一轮各起点 root 的读取依赖。与 [`Chart`] 同寿命,因此也绑定到同一个 [`Variant`]。
///
/// 只保存相对当前输入的快照:新输入逐位置比较,全部读过的位置都没变才允许跳过整个 root。
#[derive(Default)]
struct RootCache {
    previous_edges: Vec<Vec<Unit>>,
    previous_finish: Vec<bool>,
    previous_bounds: Vec<bool>,
    previous_raw: String,
    roots: Vec<RootInfo>,
    /// 上一轮因依赖未变而跳过的 root 数。目前只供诊断与测试读取。
    #[allow(dead_code)]
    skipped: usize,
}

impl RootCache {
    /// 建立本次输入相对上一轮快照的变化表。
    fn changes<'a>(
        &'a self,
        edges: &'a [Vec<Unit>],
        finish: &'a [bool],
        bounds: &'a [bool],
        raw: &'a str,
    ) -> RootChanges<'a> {
        RootChanges::new(self, edges, finish, bounds, raw)
    }

    /// 用本轮的输入与 root 依赖覆盖快照。只在整轮未截断时调用。
    fn publish(
        &mut self,
        edges: &[Vec<Unit>],
        finish: &[bool],
        bounds: &[bool],
        raw: &str,
        roots: Vec<RootInfo>,
        skipped: usize,
    ) {
        self.previous_edges.clear();
        self.previous_edges.extend_from_slice(edges);
        self.previous_finish.clear();
        self.previous_finish.extend_from_slice(finish);
        self.previous_bounds.clear();
        self.previous_bounds.extend_from_slice(bounds);
        self.previous_raw.clear();
        self.previous_raw.push_str(raw);
        self.roots = roots;
        self.skipped = skipped;
    }
}

/// 本次输入相对上一轮快照的逐位置变化,以及它的前缀和。
struct RootChanges<'a> {
    old: &'a RootCache,
    edges: &'a [Vec<Unit>],
    finish: &'a [bool],
    bounds: &'a [bool],
    raw: &'a str,
    /// `prefix[i]` 是位置 `0..i` 的变化数。
    prefix: Vec<usize>,
}

impl<'a> RootChanges<'a> {
    fn new(
        old: &'a RootCache,
        edges: &'a [Vec<Unit>],
        finish: &'a [bool],
        bounds: &'a [bool],
        raw: &'a str,
    ) -> Self {
        let span = old.previous_raw.len().max(raw.len());
        let mut this = Self {
            old,
            edges,
            finish,
            bounds,
            raw,
            prefix: Vec::with_capacity(span + 2),
        };
        this.prefix.push(0);
        for at in 0..=span {
            let changed = this.changed(at);
            let count = this.prefix[at] + usize::from(changed);
            this.prefix.push(count);
        }
        this
    }

    /// 位置 `at` 是否变化。缺失位置、旧 EOF 与新 EOF 统一判为变化;
    /// 长度相同时 `raw.len()` 上的 EOF 哨兵算作未变。
    fn changed(&self, at: usize) -> bool {
        let old_len = self.old.previous_raw.len();
        let new_len = self.raw.len();
        if at > old_len || at > new_len {
            return true;
        }
        if at == old_len || at == new_len {
            return old_len != new_len;
        }
        self.old.previous_finish.get(at) != self.finish.get(at)
            || self.old.previous_bounds.get(at) != self.bounds.get(at)
            || self.old.previous_raw.as_bytes().get(at) != self.raw.as_bytes().get(at)
            || !same_edges(
                self.old
                    .previous_edges
                    .get(at)
                    .map_or(&[][..], Vec::as_slice),
                self.edges.get(at).map_or(&[][..], Vec::as_slice),
            )
    }

    /// `[start, end]` 区间里没有任何变化。区间越界时保守地判为变化。
    fn unchanged(&self, start: usize, end: usize) -> bool {
        if start > end || end + 1 >= self.prefix.len() {
            return false;
        }
        self.prefix[end + 1] == self.prefix[start]
    }

    /// 原始串长度变过没有。到过 EOF 的 root 只在长度不变时才能跳过。
    fn length_changed(&self) -> bool {
        self.old.previous_raw.len() != self.raw.len()
    }
}

/// 两个单元是否逐项相同。`paired` 递归比较。
///
/// 不用摘要:一次碰撞就会把本该重算的 root 当成未变,直接改掉候选。
fn same_unit(a: &Unit, b: &Unit) -> bool {
    a.text == b.text
        && a.literal == b.literal
        && a.abbrev == b.abbrev
        && a.span == b.span
        && a.cost.to_bits() == b.cost.to_bits()
        && a.edits == b.edits
        && a.groups == b.groups
        && a.typo == b.typo
        && match (a.paired.as_deref(), b.paired.as_deref()) {
            (None, None) => true,
            (Some(a), Some(b)) => same_unit(a, b),
            _ => false,
        }
}

/// 同一位置的两组边是否逐项相同且顺序一致。
fn same_edges(a: &[Unit], b: &[Unit]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_unit(a, b))
}

/// 两条读法是否逐值相同。区间、学习键与全拼标记都要一致。
fn same_reading(a: &Reading, b: &Reading) -> bool {
    a.spans == b.spans && a.keys == b.keys && a.fully_spelled == b.fully_spelled
}

/// 两个词节点是否逐值相同。
///
/// 预算耗尽后决定能不能沿用旧列:不看指针、不做摘要,所有字段都按值比较,浮点按
/// 位模式比较(`to_bits`),一处 NaN/-0.0 也不许放过。
fn same_node(a: &Node, b: &Node) -> bool {
    a.start == b.start
        && a.word == b.word
        && a.lexical.to_bits() == b.lexical.to_bits()
        && a.channel.to_bits() == b.channel.to_bits()
        && a.personal.to_bits() == b.personal.to_bits()
        && a.trusted == b.trusted
        && a.exact == b.exact
        && a.edits == b.edits
        && a.freq == b.freq
        && a.level.to_bits() == b.level.to_bits()
        && a.learned == b.learned
        && a.chars == b.chars
        && a.single == b.single
        && a.groups == b.groups
        && a.relief.to_bits() == b.relief.to_bits()
        && a.accent.as_deref() == b.accent.as_deref()
        && a.corrected == b.corrected
        && a.abbrev_multi == b.abbrev_multi
        && same_reading(&a.reading, &b.reading)
}

/// 同一终点列的两组节点是否逐项相同且顺序一致。
fn same_nodes(a: &[Arc<Node>], b: &[Arc<Node>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_node(a, b))
}

/// 词枚举的游标状态。`finish[p]` 表示 `raw[p..]` 能否被音节图读完:
/// 词尾落在读不动的位置时,残留的字母永远无法上屏。
struct Walker<'a, 'd> {
    lexicon: &'a mut Lexicon<'d>,
    user: &'d UserDict,
    edges: &'a [Vec<Unit>],
    raw: &'a str,
    finish: &'a [bool],
    /// 只保留终点不小于它的词;更靠前的列已经在前缀图里。
    first_end: usize,
    /// 规范音节边界(见 [`crate::channel::canonical_bounds`]):简拼词只在边界上给学习加分。
    /// 来自 [`crate::channel::Analyzed::literal_bounds`],不在这里重算。
    bounds: &'a [bool],
    found: &'a mut [Vec<Node>],
    units: Vec<&'a Unit>,
    visits: usize,
    /// 诊断:DFS 产出尝试次数。未开 `perf-metrics` 时不存在。
    #[cfg(feature = "perf-metrics")]
    emits: u64,
    /// 诊断:枚举子阶段的局部计数。
    census: perf::Enumerate,
    /// 访问预算耗尽过:结果依赖整串,下一轮调用方必须从 0 全量重枚举;只有逐节点
    /// 验证完全一致的内部前缀列能复用,末列快照失效。
    truncated: bool,
    max_edits: usize,
    max_typos: usize,
    /// 每串单元最多建几个节点。词表已按语言分排好,排在后面的进不了束。
    cap: usize,
    /// 当前 root 的读取依赖,由 [`enumerate`] 在每个 root 开始前重置。
    deps: RootInfo,
}

impl Walker<'_, '_> {
    /// 从 `pos` 起深度优先枚举词,写到 `found[词尾]`。`stats` 是已有单元串的累积状态。
    fn run(&mut self, root: usize, pos: usize, stats: WalkStats) {
        self.census.walk();
        // finish[pos]、raw[pos] 与 edges[pos] 都在这一层读。
        self.deps.touch_read(pos);
        if !self.units.is_empty() {
            if !self.finish[pos] {
                return;
            }
            self.deps.touch_emit(pos);
            self.emit(root, pos, stats);
            self.visits += 1;
            if self.units.len() >= MAX_WORD_SYL {
                return;
            }
            self.census.extend(self.units.len());
            if !self.lexicon.may_extend(&self.units) {
                return;
            }
            if self.visits > NODE_BUDGET {
                self.truncated = true;
                self.deps.truncated = true;
                return;
            }
        }
        if pos >= self.raw.len() {
            self.deps.touched_eof = true;
            return;
        }
        if self.raw.as_bytes()[pos] == b'\'' {
            // 隔音符是硬边界:词可以跨过它,但不产生音节。
            self.run(root, pos + 1, stats);
            return;
        }
        let edges = self.edges;
        for unit in &edges[pos] {
            self.census.admit();
            if !self.admits(stats, unit) {
                continue;
            }
            let len = self.units.len();
            self.units.push(unit);
            let mut next = stats;
            next.push(unit);
            if let Some(tail) = unit.paired.as_deref() {
                if self.units.len() == MAX_WORD_SYL {
                    self.units.pop();
                    continue;
                }
                self.units.push(tail);
                next.push(tail);
            }
            let end = unit.end();
            // 单元 span 覆盖的原始字节也算读过。
            self.deps.touch_read(end);
            self.run(root, end, next);
            self.units.truncate(len);
        }
    }

    fn admits(&self, stats: WalkStats, unit: &Unit) -> bool {
        let typos = stats.typos + usize::from(unit.typo);
        let edits = stats.edits + unit.edits;
        // 独立简拼与手误分词搜索；跨界换位产生的尾声母属于同一条弧。
        let abbrev = unit.abbrev || stats.independent_abbrev;
        if abbrev {
            typos == 0 && edits <= MAX_WORD_EDITS_LONG
        } else {
            typos <= self.max_typos && edits <= self.max_edits
        }
    }

    fn emit(&mut self, root: usize, end: usize, stats: WalkStats) {
        #[cfg(feature = "perf-metrics")]
        {
            self.emits += 1;
        }
        if end < self.first_end {
            return;
        }
        // 简拼单元的消费终点必须落在规范音节边界上:切进完整音节内部的读法不给学习加分。
        let bonus = !stats.has_abbrev || self.bounds[end];
        self.census.lookup();
        let hits = self.lexicon.lookup(&self.units, bonus);
        if hits.is_empty() {
            return;
        }
        // 仍然用原来的求和式:逐位与旧实现保持一致。
        let cost: f64 = self.units.iter().map(|unit| unit.cost).sum();
        let units_exact = bonus && stats.eligible;
        let groups = stats.groups;
        // 组级学习只降低该组的模糊代价,不改精确命中的保护;只在见过的左邻生效。
        let relief = if groups == 0 {
            0.0
        } else {
            self.user.group_bonus(groups, self.lexicon.group_scope)
        };
        let keys = self
            .units
            .iter()
            .map(|unit| {
                if unit.typo {
                    unit.text.as_str()
                } else {
                    syllables::canonical(&self.raw[unit.span.0..unit.span.1])
                }
            })
            .collect::<Vec<_>>()
            .join("'");
        let reading = Arc::new(Reading {
            spans: self.units.iter().map(|unit| unit.span).collect(),
            keys,
            fully_spelled: stats.fully_spelled,
        });
        // 纯简拼词的首字母命中天然更多,且不会展开模糊/手误组合:只对这一类节点
        // 放宽到 `NODE_CAP_ABBREV`。整串词仍是原有的 96 上限。
        let abbrev_multi = self.units.len() >= 2
            && self.units.iter().all(|unit| unit.abbrev)
            && stats.edits == 0
            && stats.typos == 0;
        let limit = if abbrev_multi {
            NODE_CAP_ABBREV
        } else if root == 0 && end == self.raw.len() {
            NODE_CAP_WHOLE
        } else {
            self.cap
        };
        self.census.found(limit.min(hits.len()));
        for hit in hits.iter().take(limit) {
            let chars = hit.chars;
            self.found[end].push(Node {
                start: root,
                word: Arc::clone(&hit.word),
                lexical: hit.prior,
                channel: (cost - relief).max(0.0),
                personal: hit.personal,
                reading: Arc::clone(&reading),
                trusted: hit.dictionary && cost == 0.0,
                exact: units_exact,
                edits: stats.edits + stats.typos,
                freq: hit.freq,
                level: hit.level,
                learned: hit.learned && stats.typos == 0,
                chars,
                single: chars == 1,
                groups,
                relief: relief.min(cost),
                accent: (stats.edits > 0).then(|| Arc::clone(&hit.key)),
                corrected: stats.typos > 0,
                abbrev_multi,
            });
        }
    }
}

/// 枚举 `first_end` 及之后终点的全部词节点。返回按终点分组的节点,以及访问预算是否耗尽过。
///
/// `roots` 是同一张 chart 上一轮的读取依赖:读过的位置都没变、也不可能给待重算的列
/// 造节点的 root 整段跳过,其余按原 DFS 重跑。`first_end` 为 0 (整串重算)时不跳过。
#[allow(clippy::too_many_arguments)]
fn enumerate<'d>(
    lexicon: &mut Lexicon<'d>,
    user: &'d UserDict,
    edges: &[Vec<Unit>],
    raw: &str,
    finish: &[bool],
    bounds: &[bool],
    variant: Variant,
    first_end: usize,
    roots: &mut RootCache,
) -> (Vec<Vec<Node>>, bool) {
    let mut found: Vec<Vec<Node>> = std::iter::repeat_with(Vec::new)
        .take(raw.len() + 1)
        .collect();
    let mut walker = Walker {
        lexicon,
        user,
        edges,
        raw,
        finish,
        first_end,
        bounds,
        found: &mut found,
        units: Vec::new(),
        visits: 0,
        #[cfg(feature = "perf-metrics")]
        emits: 0,
        census: perf::Enumerate::default(),
        truncated: false,
        max_edits: if variant.long {
            MAX_WORD_EDITS_LONG
        } else {
            MAX_WORD_EDITS
        },
        max_typos: if variant.long {
            MAX_WORD_TYPOS_LONG
        } else {
            MAX_WORD_TYPOS
        },
        cap: NODE_CAP,
        deps: RootInfo::default(),
    };
    let changes = roots.changes(edges, finish, bounds, raw);
    // `reuse > 0` 才允许跳过:整串重算(包括预算耗尽后的第二轮)必须走完整 DFS。
    let allow_skip = first_end > 0;
    let mut fresh: Vec<RootInfo> = Vec::with_capacity(raw.len());
    let mut skipped = 0usize;
    for (start, &ok) in finish.iter().take(raw.len()).enumerate() {
        if raw.as_bytes()[start] == b'\'' || !ok {
            fresh.push(RootInfo::default());
            continue;
        }
        let previous = roots.roots.get(start).copied().unwrap_or_default();
        // 用户修订、上文、模糊配置、模型/词典/方案/屏蔽与 [`Variant`] 的变化由
        // [`Charts`] 整体丢图覆盖;预算耗尽过的 chart 也不会有 `reuse > 0`。
        if allow_skip
            && previous.valid
            && !previous.truncated
            && previous.max_emit < first_end
            && !(previous.touched_eof && changes.length_changed())
            && changes.unchanged(start, previous.max_read.max(start))
        {
            fresh.push(previous);
            skipped += 1;
            continue;
        }
        walker.units.clear();
        walker.visits = 0;
        walker.deps = RootInfo::default();
        walker.run(start, start, WalkStats::start());
        walker.deps.valid = !walker.deps.truncated;
        fresh.push(walker.deps);
    }
    let truncated = walker.truncated;
    // 预算耗尽时整图依赖整串:不发布本轮 root 缓存,下一轮从 0 全量重枚举;只有
    // 逐节点验证完全一致的内部前缀列能复用,末列快照失效。
    if !truncated {
        roots.publish(edges, finish, bounds, raw, fresh, skipped);
    }
    #[cfg(feature = "perf-metrics")]
    {
        // 根数与跳过在本阶段结束一次算出:不在根循环里累加。
        let (root_count, skipped_count) = finish.iter().take(raw.len()).enumerate().fold(
            (0u64, 0u64),
            |(root_count, skipped_count), (at, &ok)| {
                if raw.as_bytes()[at] == b'\'' || !ok {
                    (root_count, skipped_count + 1)
                } else {
                    (root_count + 1, skipped_count)
                }
            },
        );
        perf::counts(&[
            (perf::Counter::WalkerRoots, root_count),
            (perf::Counter::WalkerRootsSkipped, skipped_count),
            (perf::Counter::WalkerVisits, walker.visits as u64),
            (perf::Counter::WalkerEmits, walker.emits),
            (perf::Counter::WalkerTruncated, u64::from(truncated)),
        ]);
    }
    walker.census.flush();
    (found, truncated)
}

/// 每个终点上按起点分组,去重后保留每组最高分的若干节点。
fn cap_nodes(
    mut list: Vec<Node>,
    whole_end: bool,
    cap: usize,
    end: usize,
    trace: &mut Option<&mut trace::Tracer>,
) -> Vec<Arc<Node>> {
    list.sort_by(|a, b| a.start.cmp(&b.start).then(b.score().total_cmp(&a.score())));
    // 纯简拼节点可能排在同组普通节点之后;先按起点记下该组是否放宽,避免在看到
    // 它之前就按 48 条截断。
    let abbrev_starts: HashSet<usize> = list
        .iter()
        .filter(|node| node.abbrev_multi)
        .map(|node| node.start)
        .collect();
    let mut at: HashMap<(usize, Arc<str>), usize> = HashMap::new();
    let mut counts: HashMap<usize, usize> = HashMap::new();
    let mut kept: Vec<Node> = Vec::new();
    for node in list {
        let id = (node.start, Arc::clone(&node.word));
        if let Some(&index) = at.get(&id) {
            // 用户词盖过了同一个词的模糊读法:选中它仍算这个模糊组的一次使用。
            if kept[index].freq == 0 {
                kept[index].groups |= node.groups;
            }
            if let Some(trace) = trace.as_mut() {
                trace.dropped_node(
                    node.start,
                    end,
                    &node.word,
                    node.score(),
                    trace::LossReason::MergedEquivalent,
                );
            }
            continue;
        }
        let limit = if whole_end && node.start == 0 {
            NODE_CAP_WHOLE
        } else if abbrev_starts.contains(&node.start) {
            NODE_CAP_ABBREV.max(cap).min(NODE_CAP_ABBREV)
        } else {
            cap
        };
        let count = counts.entry(node.start).or_default();
        if *count < limit {
            *count += 1;
            at.insert(id, kept.len());
            kept.push(node);
        } else if let Some(trace) = trace.as_mut() {
            trace.dropped_node(
                node.start,
                end,
                &node.word,
                node.score(),
                trace::LossReason::NodeCap,
            );
        }
    }
    kept.into_iter().map(Arc::new).collect()
}

/// 解码路径,共享前缀。
struct Link {
    node: Arc<Node>,
    prev: Option<Arc<Link>>,
}

#[derive(Clone)]
struct State {
    language: Gain,
    score: f64,
    channel: f64,
    personal: f64,
    /// `personal` 里来自词节点学习的部分:与 `personal` 按同一顺序累加,供证据拆分。
    personal_word: f64,
    text: String,
    /// 路径累计的成词字数;分层保底只看这个 O(1) 计数。
    chars: u16,
    link: Option<Arc<Link>>,
    /// 整条路径由单个精确词典词构成时,才允许让模型让位。
    trusted: bool,
    /// 路径上每个词都是精确读音。
    exact: bool,
    /// 单节点路径的词典词频;多词拼句为 0。
    freq: u64,
    level: f64,
    learned: bool,
    /// 路径累计的模糊改动与手误处数。
    edits: usize,
    /// 路径累计的模糊组。
    groups: u8,
    /// 路径累计的模糊组学习减价(见 [`UserDict::group_bonus`])。
    relief: f64,
    corrected: bool,
}

impl State {
    fn start() -> Self {
        Self {
            language: Gain::default(),
            score: 0.0,
            channel: 0.0,
            personal: 0.0,
            personal_word: 0.0,
            text: String::new(),
            chars: 0,
            link: None,
            trusted: true,
            exact: true,
            freq: 0,
            level: 0.0,
            learned: false,
            edits: 0,
            groups: 0,
            relief: 0.0,
            corrected: false,
        }
    }

    /// 接上 `node` 时要从路径分里扣掉的学习加分。单字词只在单节点路径里有学习加分:
    /// 多词拼句里的单字是字级噪声,靠它的学习分把切分拉偏不可取。路径由一个词变成两个词时,
    /// 原先那个单字的加分也一并扣掉。
    #[inline]
    fn unlearned(&self, node: &Node) -> f64 {
        let Some(link) = self.link.as_ref() else {
            return 0.0;
        };
        let mut drop = if node.single { node.personal } else { 0.0 };
        if link.prev.is_none() && link.node.single {
            drop += link.node.personal;
        }
        drop
    }

    #[inline]
    fn extend(&self, node: &Arc<Node>, gain: Gain) -> Self {
        let first = self.link.is_none();
        let drop = self.unlearned(node);
        let mut text = String::with_capacity(self.text.len() + node.word.len());
        text.push_str(&self.text);
        text.push_str(&node.word);
        Self {
            language: self.language.add(gain),
            score: self.score + node.score() + gain.total - drop,
            channel: self.channel + node.channel,
            personal: self.personal + node.personal - drop,
            personal_word: self.personal_word + node.personal - drop,
            text,
            chars: self.chars.saturating_add(node.chars as u16),
            link: Some(Arc::new(Link {
                node: Arc::clone(node),
                prev: self.link.clone(),
            })),
            trusted: first && node.trusted,
            exact: self.exact && node.exact,
            freq: if first { node.freq } else { 0 },
            level: if first { node.level } else { 0.0 },
            learned: first && node.learned,
            edits: self.edits + node.edits,
            groups: self.groups | node.groups,
            relief: self.relief + node.relief,
            corrected: self.corrected || node.corrected,
        }
    }

    /// 路径上的节点,从左到右。
    fn nodes(&self) -> Vec<Arc<Node>> {
        let mut out = Vec::new();
        let mut at = self.link.as_ref();
        while let Some(link) = at {
            out.push(Arc::clone(&link.node));
            at = link.prev.as_ref();
        }
        out.reverse();
        out
    }
}

// One column fixes input_end and language. Identical text fixes character
// history, but last word and channel still affect subsequent extensions.
#[cfg(test)]
fn distinct_beam(sorted: impl Iterator<Item = State>, width: usize) -> (Vec<State>, usize) {
    let mut groups = HashMap::<String, [usize; 3]>::with_capacity(width);
    let mut kept = Vec::<State>::with_capacity(2 * width);
    for state in sorted {
        if let Some(indices) = groups.get_mut(&state.text) {
            let mut free = None;
            for (slot, &index) in indices.iter().enumerate() {
                if index == usize::MAX {
                    free = Some(slot);
                    break;
                }
                let other = &kept[index];
                let last = |s: &State| s.link.as_ref().map(|l| l.node.word.len());
                if last(other) == last(&state)
                    && other.exact == state.exact
                    && other.corrected == state.corrected
                    && other.trusted == state.trusted
                {
                    free = None;
                    break;
                }
            }
            if let Some(slot) = free {
                indices[slot] = kept.len();
                kept.push(state);
            } else if state.trusted && !indices.iter().any(|&i| i != usize::MAX && kept[i].trusted)
            {
                kept[indices[2]] = state;
            }
        } else if groups.len() < width {
            groups.insert(state.text.clone(), [kept.len(), usize::MAX, usize::MAX]);
            kept.push(state);
        }
    }
    // Reserve one position per distinct text before charging alternates.
    if kept.len() > 2 * width {
        let mut extra = 2 * width - groups.len();
        let mut i = 0;
        kept.retain(|s| {
            let primary = groups[&s.text][0] == i;
            i += 1;
            if primary {
                return true;
            }
            if extra == 0 {
                return false;
            }
            extra -= 1;
            true
        });
    }
    (kept, groups.len())
}

/// 上屏文字接解码文本的尾部,最多 `CONTEXT_CHARS` 个字。
fn tail(context: &str, text: &str) -> String {
    let mut chars: Vec<char> = text.chars().rev().take(CONTEXT_CHARS).collect();
    let missing = CONTEXT_CHARS - chars.len();
    chars.extend(context.chars().rev().take(missing));
    chars.into_iter().rev().collect()
}

fn hint_of(corrected: bool, key: &str, accent: Option<&str>) -> Option<String> {
    if corrected {
        Some(format!("纠自 {}", key.replace('\'', " ")))
    } else {
        accent.map(|key| key.replace('\'', " "))
    }
}

/// 会改变前缀列数值的整串级标志。标志变了,同一组列就不能再复用。
#[derive(Clone, Copy, PartialEq, Eq)]
struct Variant {
    /// 整串能全拼读完:简拼单元的代价与手误单元的额外代价随之变化。
    complete: bool,
    /// 手误通道开着(快捷触发键时关闭)。
    typos: bool,

    /// 长输入:每词的模糊与手误上限不同。
    long: bool,
    contextual_typos: bool,
}

impl Variant {
    fn of(raw: &str, quick_trigger: bool, complete: bool) -> Self {
        Self {
            complete,
            typos: !quick_trigger,

            long: raw.len() > LONG_INPUT_BYTES,
            contextual_typos: channel::contextual_typos(raw),
        }
    }
}

/// 一个终点位置的列:以它为终点的词节点,以及接上这些节点的束。
///
/// `tails` 按四字历史、左文后缀与上一词去重;`tail_of` 是每条尾历史到 `tails` 的
/// 下标。批量字符评分用的状态闭包在 [`column_plan::ColumnPlan`] 里。
struct Column {
    nodes: Vec<Arc<Node>>,
    /// 从输入开头起的词节点。候选组装只从这里取前缀词,末列快照也只需这一小份。
    first_nodes: Vec<Arc<Node>>,
    beam: Vec<State>,
    /// 相同的四字历史与末词共享一次转移查询。
    tails: Vec<History>,
    /// 每条路径的上文在 `tails` 中的下标。
    tail_of: Vec<usize>,
    /// 该列的预测状态闭包与尾历史映射;没有字符自动机时为 None。
    plan: Option<column_plan::ColumnPlan>,
}

impl Column {
    fn new(nodes: Vec<Arc<Node>>, beam: Vec<State>, context: &str, gram: Option<&Gram>) -> Self {
        let started = perf::Phase::start();
        let stage = perf::Phase::start();
        let mut tails = Vec::new();
        let mut index = HashMap::new();
        let mut tail_of = Vec::with_capacity(beam.len());
        for state in &beam {
            let text = History::new(
                gram,
                context,
                &state.text,
                state.link.as_ref().map(|l| l.node.word.clone()),
            );
            let at = *index.entry(text.clone()).or_insert_with(|| {
                tails.push(text);
                tails.len() - 1
            });
            tail_of.push(at);
        }
        // 预测状态闭包与词级预哈希(左搭配后缀、上一词词对):每条尾历史先换成
        // 自动机状态,再补齐四级 fail 链。
        let automaton = gram
            .and_then(Gram::conditional)
            .and_then(|model| model.automaton());
        let plan =
            automaton.and_then(|automaton| column_plan::ColumnPlan::build(&tails, automaton));
        let (unique_chars, unique_suffix, unique_last) = tail_census(&tails, plan.as_ref());
        perf::tails(
            beam.len(),
            tails.len(),
            unique_chars,
            unique_suffix,
            unique_last,
        );
        started.done(perf::COLUMN_NEW);
        stage.done_stage(perf::STAGE_WORD_GRAPH_ENUM);
        let first_nodes = nodes
            .iter()
            .filter(|node| node.start == 0)
            .cloned()
            .collect();
        Self {
            nodes,
            first_nodes,
            beam,
            tails,
            tail_of,
            plan,
        }
    }

    /// 位置 0:只有一条空路径。
    fn start(context: &str, gram: Option<&Gram>) -> Self {
        Self::new(Vec::new(), vec![State::start()], context, gram)
    }
}

struct Input<'a> {
    raw: &'a str,
    context: &'a str,
    language: Language<'a>,
    /// 右边界的一次预处理(§6.4):每次 decode 只构造一次,右文原文也在里面。
    right_plan: language::RightPlan<'a>,
}

/// 词扩展的紧凑索引:`node` 是当前列 `nodes` 的下标,`state` 是源列束的下标。
/// 与分数一起排序的只有这三个字段:热循环只算标量 `total`,完整增益留在入束时才物化。
#[derive(Clone, Copy)]
struct Pair {
    score: f64,
    node: u32,
    state: u32,
}

/// 隔音符位置直接越过上一列的状态,没有词节点。
const PASSTHROUGH: u32 = u32::MAX;

/// 跨列复用的列扩展缓冲。
///
/// 热循环只保留标量尾增益:束选择只需要 `total`,不再为每对 `(节点, 尾历史)` 物化
/// 五字段 [`Gain`]。完整增益在路径真正入束时才按 (尾历史, 词) 重算(见 [`Materializer`])。
#[derive(Default)]
struct BeamScratch {
    next: Vec<Pair>,
    /// 当前节点各条尾历史的总增益,按 `prev.tails` 的下标;每评完一个节点就被下一个节点覆盖。
    total_by_tail: Vec<f64>,
    /// 批量字符评分的词计划与字符矩阵。
    batch: batch::BatchScratch,
}

/// 尾历史的诊断计数:不同预测状态、不同左文后缀、不同上一词。
fn tail_census(tails: &[History], plan: Option<&column_plan::ColumnPlan>) -> (usize, usize, usize) {
    let mut states: HashSet<u16> = HashSet::new();
    let mut prepared: HashSet<Option<lueying_dict::conditional::Prepared>> = HashSet::new();
    let mut suffix: HashSet<&str> = HashSet::new();
    let mut last: HashSet<Option<&str>> = HashSet::new();
    match plan {
        Some(plan) => {
            for tail in &plan.tail_ids {
                states.insert(tail.char_state);
            }
        }
        // 没有索引时只能按预备历史计数,口径与原诊断一致。
        None => {
            for tail in tails {
                prepared.insert(tail.chars);
            }
        }
    }
    for tail in tails {
        suffix.insert(tail.suffix.as_str());
        last.insert(tail.last.as_deref());
    }
    let chars = if plan.is_some() {
        states.len()
    } else {
        prepared.len()
    };
    (chars, suffix.len(), last.len())
}

/// 以 `end` 为终点的一列:由以前各列的束接上以 `end` 结束的词节点。
fn build_column(
    end: usize,
    nodes: Vec<Arc<Node>>,
    columns: &[Column],
    input: &Input<'_>,
    width: usize,
    final_column: bool,
    scratch: &mut BeamScratch,
) -> Column {
    let (raw, context) = (input.raw, input.context);
    if end == 0 {
        return Column::start(context, input.language.0);
    }
    scratch.next.clear();
    // 隔音符不占音节:让上一位置的状态直接越过它,词与词才能在 `'` 两侧相接。
    let pass = (raw.as_bytes()[end - 1] == b'\'').then(|| &columns[end - 1]);
    if let Some(pass) = pass {
        for (state, pair) in pass.beam.iter().enumerate() {
            scratch.next.push(Pair {
                score: pair.score,
                node: PASSTHROUGH,
                state: state as u32,
            });
        }
    }
    let right = if final_column {
        input.right_plan.raw()
    } else {
        None
    };
    // 尾增益与证据查询的局部计数:列结束才汇总一次。
    let mut evidence = perf::Evidence::default();
    let gain_started = perf::Phase::start();
    let gain_stage = perf::Phase::start();
    // `cap_nodes` 已按起点排序,同一段词节点属于同一个源列:按源列成组,组内共享
    // 状态闭包与字符矩阵。分组只改变评分顺序,节点顺序与尾历史顺序都不变。
    let mut begin = 0;
    while begin < nodes.len() {
        let start = nodes[begin].start;
        let mut group_end = begin + 1;
        while group_end < nodes.len() && nodes[group_end].start == start {
            group_end += 1;
        }
        batch::score_source_group(
            begin,
            &nodes[begin..group_end],
            &columns[start],
            input,
            right,
            final_column,
            scratch,
            &mut evidence,
        );
        begin = group_end;
    }
    gain_stage.done_stage(perf::STAGE_CONDITIONAL_GAIN);
    gain_started.done(perf::GAIN);
    evidence.flush();
    #[cfg(feature = "perf-metrics")]
    perf::counts(&column_census(&nodes, columns));
    let top_started = perf::Phase::start();
    let top_stage = perf::Phase::start();
    let beam = top_beam(
        &mut scratch.next,
        input.language,
        right,
        &nodes,
        columns,
        pass,
        width,
        final_column,
        nodes.len(),
    );
    top_stage.done_stage(perf::STAGE_BEAM_SELECT);
    top_started.done(perf::TOP_BEAM);
    if final_column {
        // Final scores depend on the host right side. No later column can reuse them.
        let first_nodes = nodes
            .iter()
            .filter(|node| node.start == 0)
            .cloned()
            .collect();
        Column {
            nodes,
            first_nodes,
            beam,
            tails: Vec::new(),
            tail_of: Vec::new(),
            plan: None,
        }
    } else {
        Column::new(nodes, beam, context, input.language.0)
    }
}

/// 一列的源列组、词组、首字组与原始尾历史数。
///
/// 只在诊断构建里统计:一遍节点扫描,不进入尾循环。`cap_nodes` 已按起点排序,
/// 同一段词节点属于同一个源列。
#[cfg(feature = "perf-metrics")]
fn column_census(nodes: &[Arc<Node>], columns: &[Column]) -> [(perf::Counter, u64); 4] {
    let (mut source_groups, mut word_groups) = (0u64, 0u64);
    let (mut first_groups, mut raw_histories) = (0u64, 0u64);
    let mut at = 0;
    while at < nodes.len() {
        let start = nodes[at].start;
        let end = nodes[at..]
            .iter()
            .position(|node| node.start != start)
            .map_or(nodes.len(), |offset| at + offset);
        let group = &nodes[at..end];
        source_groups += 1;
        word_groups += group.len() as u64;
        let mut initials: Vec<u32> = group
            .iter()
            .map(|node| node.word.chars().next().map_or(0, u32::from))
            .collect();
        initials.sort_unstable();
        initials.dedup();
        first_groups += initials.len() as u64;
        raw_histories += columns[start].tails.len() as u64;
        at = end;
    }
    [
        (perf::Counter::SourceGroups, source_groups),
        (perf::Counter::WordGroups, word_groups),
        (perf::Counter::FirstCharGroups, first_groups),
        (perf::Counter::RawCharHistories, raw_histories),
    ]
}

/// 尾历史按列分组,只构造一次文本键,避免每个候选都分配一个拼接字符串。
#[derive(Clone, Copy)]
struct TextKey<'a> {
    base: &'a str,
    word: &'a str,
}

impl std::hash::Hash for TextKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let mut hash = 0xcbf29ce484222325u64;
        for byte in self.base.bytes().chain(self.word.bytes()) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        state.write_u64(hash);
    }
}

impl PartialEq for TextKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.base.len() + self.word.len() == other.base.len() + other.word.len()
            && self
                .base
                .bytes()
                .chain(self.word.bytes())
                .eq(other.base.bytes().chain(other.word.bytes()))
    }
}
impl Eq for TextKey<'_> {}

/// 候选的轻量视图:只取去重需要的字段,保留状态在真正入选时才构造。
#[derive(Clone, Copy)]
struct View<'a> {
    base: &'a State,
    node: Option<&'a Arc<Node>>,
}

impl<'a> View<'a> {
    #[inline]
    fn text_key(self) -> TextKey<'a> {
        TextKey {
            base: &self.base.text,
            word: self.node.map_or("", |node| node.word.as_ref()),
        }
    }
    #[inline]
    fn last_len(self) -> Option<usize> {
        self.node.map_or_else(
            || self.base.link.as_ref().map(|link| link.node.word.len()),
            |node| Some(node.word.len()),
        )
    }
    #[inline]
    fn exact(self) -> bool {
        self.node
            .map_or(self.base.exact, |node| self.base.exact && node.exact)
    }
    #[inline]
    fn corrected(self) -> bool {
        self.node.map_or(self.base.corrected, |node| {
            self.base.corrected || node.corrected
        })
    }
    #[inline]
    fn chars(self) -> u16 {
        self.base
            .chars
            .saturating_add(self.node.map_or(0, |node| node.chars as u16))
    }
    #[inline]
    fn trusted(self) -> bool {
        self.node.map_or(self.base.trusted, |node| {
            self.base.link.is_none() && node.trusted
        })
    }
}

/// 把已入束的 [`Pair`] 物化成完整 [`State`]。
///
/// 分数直接用 `Pair` 里的标量 `total`(与热循环逐位同一条算术链),完整 [`Gain`] 只在
/// 这里按 (尾历史, 词) 重算:入束路径远少于尾增益总数,明细不必存两份。
struct Materializer<'a> {
    nodes: &'a [Arc<Node>],
    columns: &'a [Column],
    pass: Option<&'a Column>,
    language: Language<'a>,
    right: Option<&'a str>,
    final_column: bool,
}

impl<'a> Materializer<'a> {
    #[inline]
    fn view(&self, pair: &Pair) -> View<'a> {
        if pair.node == PASSTHROUGH {
            View {
                base: &self.pass.expect("pass-through column").beam[pair.state as usize],
                node: None,
            }
        } else {
            let node = &self.nodes[pair.node as usize];
            let prev = &self.columns[node.start];
            View {
                base: &prev.beam[pair.state as usize],
                node: Some(node),
            }
        }
    }

    #[inline]
    fn state(&self, pair: &Pair) -> State {
        let view = self.view(pair);
        let Some(node) = view.node else {
            return view.base.clone();
        };
        let prev = &self.columns[node.start];
        let tail = &prev.tails[prev.tail_of[pair.state as usize]];
        // 第一版独立语义复核:直接走原始标量评分路径,不复用本列的批量证据。
        let gain = self.language.gain(
            tail,
            &node.word,
            node.chars,
            node.lexical,
            self.right,
            self.final_column,
        );
        let state = view.base.extend(node, gain);
        // 测试与诊断构建:重新物化的分数必须与入束时的标量分逐位相同。
        #[cfg(any(test, debug_assertions, feature = "perf-metrics"))]
        assert_eq!(
            state.score.to_bits(),
            pair.score.to_bits(),
            "重新物化的增益与入束分数不一致: {:?}",
            node.word
        );
        state
    }
}

/// 按 `View` 去重后的束。每个文本最多保留 3 条不同形态;新文本的上限由调用方
/// 按快路径(`width`)或分层主配额(`primary_width`)分别传入。
struct BeamGroups<'a> {
    groups: HashMap<TextKey<'a>, [usize; 3]>,
    kept: Vec<State>,
    primary: Vec<bool>,
}

impl<'a> BeamGroups<'a> {
    fn new(width: usize) -> Self {
        Self {
            groups: HashMap::with_capacity(width),
            kept: Vec::with_capacity(2 * width),
            primary: Vec::with_capacity(2 * width),
        }
    }

    /// 按原有规则尝试吸收一条候选。`max_groups` 是新文本数上限。
    fn push(
        &mut self,
        key: TextKey<'a>,
        view: View<'a>,
        pair: &Pair,
        materializer: &Materializer<'a>,
        max_groups: usize,
    ) {
        let Self {
            groups,
            kept,
            primary,
        } = self;
        if let Some(indices) = groups.get_mut(&key) {
            let mut free = None;
            for (slot, &index) in indices.iter().enumerate() {
                if index == usize::MAX {
                    free = Some(slot);
                    break;
                }
                let other = &kept[index];
                let last = |state: &State| state.link.as_ref().map(|link| link.node.word.len());
                if last(other) == view.last_len()
                    && other.exact == view.exact()
                    && other.corrected == view.corrected()
                    && other.trusted == view.trusted()
                {
                    free = None;
                    break;
                }
            }
            if let Some(slot) = free {
                indices[slot] = kept.len();
                kept.push(materializer.state(pair));
                primary.push(false);
            } else if view.trusted()
                && !indices
                    .iter()
                    .any(|&index| index != usize::MAX && kept[index].trusted)
            {
                kept[indices[2]] = materializer.state(pair);
            }
        } else if groups.len() < max_groups {
            groups.insert(key, [kept.len(), usize::MAX, usize::MAX]);
            kept.push(materializer.state(pair));
            primary.push(true);
        }
    }

    /// 先保留每个文本的主候选,再按原有上限截断同文备选。
    fn finish(self, limit: usize) -> (Vec<State>, usize) {
        let groups = self.groups.len();
        let Self { kept, primary, .. } = self;
        let mut kept = kept;
        if kept.len() > limit {
            let mut extra = limit.saturating_sub(groups);
            let mut at = 0;
            kept.retain(|_| {
                let is_primary = primary[at];
                at += 1;
                if is_primary {
                    return true;
                }
                if extra == 0 {
                    return false;
                }
                extra -= 1;
                true
            });
        }
        (kept, groups)
    }
}

/// 按 `View` 去重,只在保留或替换时构造完整状态。
fn distinct_beam_pairs(
    sorted: &[Pair],
    width: usize,
    materializer: &Materializer<'_>,
) -> (Vec<State>, usize) {
    let mut beam = BeamGroups::new(width);
    for pair in sorted {
        let view = materializer.view(pair);
        beam.push(view.text_key(), view, pair, materializer, width);
    }
    beam.finish(2 * width)
}

/// 按分数取前 `width` 条不同文本的束。只把分数最高的一截排序:截断不够时加倍再取。
// 参数都是本列冻结的输入,合并成结构体只会把调用点的来源藏起来。
#[allow(clippy::too_many_arguments)]
fn top_beam<'a>(
    next: &mut [Pair],
    language: Language<'a>,
    right: Option<&'a str>,
    nodes: &'a [Arc<Node>],
    columns: &'a [Column],
    pass: Option<&'a Column>,
    width: usize,
    last: bool,
    node_count: usize,
) -> Vec<State> {
    let expansions = next.len();
    let materializer = Materializer {
        nodes,
        columns,
        pass,
        language,
        right,
        final_column: last,
    };
    let by_score = |a: &Pair, b: &Pair| b.score.total_cmp(&a.score);
    // 第一步:与单层快路径完全相同的标准选择,先取满 `width` 个不同文本。
    // 常规输入(尤其全拼)到这里就结束,后续保底不改变任何一位结果。
    let mut k = (2 * width).min(next.len());
    let (mut beam, distinct) = loop {
        let head = if k < next.len() {
            next.select_nth_unstable_by(k, by_score);
            &mut next[..k]
        } else {
            &mut next[..]
        };
        head.sort_by(by_score);
        perf::sort();
        let (beam, distinct) = distinct_beam_pairs(head, width, &materializer);
        if distinct == width || k == next.len() {
            break (beam, distinct);
        }
        perf::retry();
        k = (2 * k).min(next.len());
    };

    // 第二步:只在目标层被短字数/手误路径挤爆时补保底。目标层是本列无手误
    // 候选里最长的字数层;扫描只读 O(1) 计数,不分配、不排序。
    let max_chars = next
        .iter()
        .filter_map(|pair| {
            let view = materializer.view(pair);
            (!view.corrected()).then(|| view.chars())
        })
        .max();
    let reserve = (width / 5).min(width);
    let Some(max_chars) = max_chars else {
        perf::column(last, node_count, expansions, distinct, beam.len());
        return beam;
    };
    let mut present = 0usize;
    {
        let mut seen: HashSet<&str> = HashSet::with_capacity(beam.len());
        for state in &beam {
            if !state.corrected && state.chars == max_chars && seen.insert(state.text.as_str()) {
                present += 1;
            }
        }
    }
    // 正常输入:目标层已经拿够保底名额,直接返回第一步结果,不做任何额外工作。
    if reserve == 0 || present >= reserve {
        perf::column(last, node_count, expansions, distinct, beam.len());
        return beam;
    }

    // 保底候选只来自目标层:短字数层与 `corrected = true` 的垃圾层都不参与。
    let need = reserve - present;
    let mut candidates: Vec<Pair> = next
        .iter()
        .filter(|pair| {
            let view = materializer.view(pair);
            !view.corrected() && view.chars() == max_chars
        })
        .copied()
        .collect();
    let take = (need * 4).min(candidates.len());
    if take < candidates.len() {
        candidates.select_nth_unstable_by(take, by_score);
        candidates.truncate(take);
    }
    candidates.sort_by(by_score);
    perf::sort();
    let mut existing: HashSet<String> = beam.iter().map(|state| state.text.clone()).collect();
    let mut additions: Vec<State> = Vec::with_capacity(need);
    for pair in &candidates {
        if additions.len() >= need {
            break;
        }
        let state = materializer.state(pair);
        if existing.insert(state.text.clone()) {
            additions.push(state);
        }
    }
    if additions.is_empty() {
        perf::column(last, node_count, expansions, distinct, beam.len());
        return beam;
    }

    // 按文本分组,目标层整组保护;从分数最低的组开始替换,同文切分不被拆散。
    let mut seen: HashSet<&str> = HashSet::new();
    let mut groups: Vec<&str> = Vec::new();
    let mut protected: HashSet<&str> = HashSet::new();
    for state in &beam {
        let text = state.text.as_str();
        if !state.corrected && state.chars == max_chars {
            protected.insert(text);
        }
        if seen.insert(text) {
            groups.push(text);
        }
    }
    let room = width.saturating_sub(groups.len());
    let remove_count = additions.len().saturating_sub(room);
    let mut remove_texts: HashSet<String> = HashSet::with_capacity(remove_count);
    for text in groups.iter().rev() {
        if remove_texts.len() >= remove_count {
            break;
        }
        if protected.contains(text) {
            continue;
        }
        remove_texts.insert((*text).to_owned());
    }
    let removed = remove_texts.len();
    let added = additions.len();
    beam.retain(|state| !remove_texts.contains(state.text.as_str()));
    beam.extend(additions);
    // 下游假设束按分数降序;稳定排序保留第一步入束顺序作为同分次序。
    beam.sort_by(|a, b| b.score.total_cmp(&a.score));
    perf::sort();
    // 保底也遵守总状态数上限:先保留每个文本的首条,再保留少量同文备选。
    let limit = 2 * width;
    if beam.len() > limit {
        let keep = {
            let mut texts: HashSet<&str> = HashSet::new();
            for state in &beam {
                texts.insert(state.text.as_str());
            }
            let mut extra = limit.saturating_sub(texts.len());
            let mut seen: HashSet<&str> = HashSet::new();
            let mut keep = vec![false; beam.len()];
            for (index, state) in beam.iter().enumerate() {
                if seen.insert(state.text.as_str()) {
                    keep[index] = true;
                } else if extra > 0 {
                    extra -= 1;
                    keep[index] = true;
                }
            }
            keep
        };
        beam = beam
            .into_iter()
            .zip(keep)
            .filter_map(|(state, keep)| keep.then_some(state))
            .collect();
    }
    perf::column(
        last,
        node_count,
        expansions,
        distinct - removed + added,
        beam.len(),
    );
    beam
}

/// 上一次解码的末列快照。键是整串、右文、完成性与音节边界;变体由所在的
/// [`Chart`] 保证。只缓存未被访问预算截断的末列。
struct LastSnapshot {
    raw: String,
    right: Option<String>,
    finish: Vec<bool>,
    bounds: Vec<bool>,
    column: Column,
    /// 前缀词节点及其终点,顺序与冷重算时的 `columns` 扫描完全一致。
    prefix_words: Vec<(usize, Arc<Node>)>,
}

/// 上一次解码的前缀图:一组变体下每个内部位置的列,连同它所对应的整串。
pub(crate) struct Chart {
    variant: Variant,
    raw: String,
    /// `raw` 各位置的可完成性。
    finish: Vec<bool>,
    /// `raw` 各位置的规范音节边界。边界变了,该位置及其后的列都不能复用。
    bounds: Vec<bool>,
    /// 上一次解码的访问预算是否耗尽过。耗尽时调用方从 0 全量重枚举,再按
    /// [`Chart::reusable_bound`] 逐节点验证内部前缀列,完全相同才能沿用;末列快照失效。
    truncated: bool,
    /// 位置 `0..raw.len()` 的列(末位不在其中,它每次都要重算)。
    columns: Vec<Column>,
    /// `columns` 里对当前 `raw` 真正有效的前缀长度;末列快照命中时后面可能留着
    /// 更早整串算过的旧列,但不再参与复用。
    valid_columns: usize,
    /// 最近的末列快照,新的在后;只用于跳过末列的枚举/建列。
    last_cache: Vec<LastSnapshot>,
    /// 上一轮各起点 root 的真实读取依赖。与 `variant` 同寿命,所以只在本变体里复用。
    roots: RootCache,
    /// 测试用:命中了多少次末列快照。
    #[cfg(test)]
    last_cache_hits: u64,
    /// 测试用:上次截断后逐节点验证通过、沿用旧列的次数。
    #[cfg(test)]
    verified_columns: u64,
}

impl Chart {
    fn new(variant: Variant) -> Self {
        Self {
            variant,
            raw: String::new(),
            finish: Vec::new(),
            bounds: Vec::new(),
            truncated: false,
            columns: Vec::new(),
            valid_columns: 0,
            last_cache: Vec::new(),
            roots: RootCache::default(),
            #[cfg(test)]
            last_cache_hits: 0,
            #[cfg(test)]
            verified_columns: 0,
        }
    }

    /// 命中完全相同的整串、右文、完成性与音节边界时取出末列快照。
    /// 取出的快照在本轮末尾会重新放回,因此不需要 `Column: Clone`。
    fn cached_last(
        &mut self,
        raw: &str,
        right: Option<&str>,
        finish: &[bool],
        bounds: &[bool],
    ) -> Option<LastSnapshot> {
        // 预算耗尽那一轮的末列快照与整串重枚举结果不对应:一律失效。
        if self.truncated {
            return None;
        }
        let at = self.last_cache.iter().position(|snap| {
            snap.raw == raw
                && snap.right.as_deref() == right
                && snap.finish == finish
                && snap.bounds == bounds
        })?;
        Some(self.last_cache.remove(at))
    }

    /// 保存一份末列快照;同键旧快照被替换并移到最近位置。
    fn store_last(
        &mut self,
        raw: &str,
        right: Option<&str>,
        finish: &[bool],
        bounds: &[bool],
        column: Column,
        prefix_words: Vec<(usize, Arc<Node>)>,
    ) {
        if let Some(at) = self.last_cache.iter().position(|snap| {
            snap.raw == raw
                && snap.right.as_deref() == right
                && snap.finish == finish
                && snap.bounds == bounds
        }) {
            self.last_cache.remove(at);
        }
        self.last_cache.push(LastSnapshot {
            raw: raw.to_string(),
            right: right.map(str::to_string),
            finish: finish.to_vec(),
            bounds: bounds.to_vec(),
            column,
            prefix_words,
        });
        if self.last_cache.len() > LAST_CACHE_KEPT {
            self.last_cache.remove(0);
        }
    }

    /// 旧内部列的安全上界:同 [`Variant`] 下,前缀字节、完成性、音节边界与
    /// `valid_columns` 都相同的前缀才能复用,不依赖列内容。
    ///
    /// 上界只由整串级输入决定(raw 前缀、finish、bounds、`valid_columns` 与调用方的
    /// `min(input_end)`)。上次预算耗尽时调用方仍从这个上界开始,但从 0 全量重枚举,
    /// 上界内每一列的节点都可以和重枚举结果逐项比对:完全相同才沿用旧列,首个不同就
    /// 重建该列及其后所有列。
    fn reusable_bound(&self, raw: &str, finish: &[bool], bounds: &[bool]) -> usize {
        let shared = raw
            .bytes()
            .zip(self.raw.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        // 列 `r` 的节点与束依赖 `bounds[0..=r]`:只复用边界仍然相同的前缀。
        let stable = self
            .bounds
            .iter()
            .zip(bounds)
            .take_while(|(a, b)| a == b)
            .count();
        let mut reuse = 0;
        while reuse < self.valid_columns
            && reuse < raw.len()
            && reuse <= shared
            && reuse < stable
            && self.finish[reuse] == finish[reuse]
        {
            reuse += 1;
        }
        reuse
    }
}

/// 解码之间保留的前缀图。上下文、用户词库修订或模糊配置变了,整体作废。
#[derive(Default)]
pub(crate) struct Charts {
    context: String,
    user: (u64, u64),
    fuzzy: Option<Fuzzy>,
    model_revision: Option<u64>,
    charts: Vec<Chart>,
    /// 词命中与建图剪枝缓存,与前缀图同一失效条件(见 [`Lexicon`])。
    lexicon_cache: LexiconCache,
    /// 跨按键复用的列扩展缓冲;容量与首字符缓存都留在这里。
    scratch: BeamScratch,
}

impl Charts {
    fn clear_entries(&mut self) {
        self.charts.clear();
        self.lexicon_cache.clear();
    }

    /// 诊断屏蔽视图变化后整份失效:命中缓存里可能还留着被屏蔽的词形。
    pub(crate) fn invalidate(&mut self) {
        self.clear_entries();
        self.context.clear();
    }

    pub(crate) fn discard_old_revision(&mut self, revision: u64) {
        if self.user.0 != revision {
            self.clear_entries();
        }
    }

    /// 上文、用户词库修订或模糊配置变了,前缀图与词命中缓存整体作废。
    // Dictionary and search policy are immutable per engine. Scheme, gram,
    // user replacement and mask changes invalidate explicitly in state.rs.
    fn sync(&mut self, context: &str, user: (u64, u64), fuzzy: Fuzzy, model_revision: Option<u64>) {
        // 上文一直不变时(私密输入、宿主不给上文)命中缓存只增不减,超过上限就丢掉重填。
        self.lexicon_cache.trim_hits(HITS_KEPT);
        // 剪枝缓存同理,但只在这里清空:DFS 查询中途清空会反复重算同一串单元。
        self.lexicon_cache.trim_extensions();
        if self.model_revision != model_revision
            || self.user != user
            || self.fuzzy != Some(fuzzy)
            || self.context != context
        {
            self.clear_entries();
            self.context.clear();
            self.context.push_str(context);
            self.model_revision = model_revision;
            self.user = user;
            self.fuzzy = Some(fuzzy);
        }
    }

    fn chart(&mut self, variant: Variant) -> &mut Chart {
        let index = match self
            .charts
            .iter()
            .position(|chart| chart.variant == variant)
        {
            Some(index) => index,
            None => {
                if self.charts.len() == CHARTS_KEPT {
                    self.charts.remove(0);
                }
                self.charts.push(Chart::new(variant));
                self.charts.len() - 1
            }
        };
        &mut self.charts[index]
    }
}

/// 整串各位置的可完成性:`raw[p..]` 能否被音节图读完。隔音符位置与其后相同。
fn finishable(raw: &str, edges: &[Vec<Unit>]) -> Vec<bool> {
    let mut finish = vec![false; raw.len() + 1];
    finish[raw.len()] = true;
    for i in (0..raw.len()).rev() {
        finish[i] = if raw.as_bytes()[i] == b'\'' {
            finish[i + 1]
        } else {
            edges[i].iter().any(|unit| finish[unit.end()])
        };
    }
    finish
}

mod build;

pub(crate) use build::{decode, dedup_equivalent};

#[cfg(test)]
#[path = "decoder_finish_tests.rs"]
mod finish_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    fn state(text: &str, score: f64) -> State {
        State {
            score,
            text: text.to_string(),
            trusted: false,
            ..State::start()
        }
    }

    #[test]
    fn distinct_beam_preserves_independent_whole_evidence() {
        let mut whole = state("你好", 1.0);
        whole.trusted = true;
        whole.freq = 9;
        let sorted = vec![state("你好", 2.0), whole, state("拟好", 0.5)];
        let (kept, _) = distinct_beam(sorted.into_iter(), BEAM);
        assert_eq!(kept.len(), 3);
        assert!(!kept[0].trusted);
        assert_eq!(kept[0].freq, 0);
        assert!(kept[1].trusted);
        assert_eq!(kept[1].freq, 9);
        assert_eq!(kept[2].text, "拟好");
    }

    #[test]
    fn distinct_beam_fills_the_width_past_duplicates() {
        let mut sorted = Vec::new();
        for index in 0..BEAM + 3 {
            let text = index.to_string();
            let score = -(index as f64);
            sorted.push(state(&text, score));
            sorted.push(state(&text, score - 0.5));
        }
        let (kept, _) = distinct_beam(sorted.into_iter(), BEAM);
        assert_eq!(kept.len(), BEAM);
        assert_eq!(kept[BEAM - 1].text, (BEAM - 1).to_string());
    }

    fn test_node(start: usize, word: &str, chars: usize, corrected: bool, lexical: f64) -> Node {
        Node {
            start,
            word: Arc::from(word),
            lexical,
            channel: 0.0,
            personal: 0.0,
            reading: Arc::new(Reading {
                spans: Vec::new(),
                keys: String::new(),
                fully_spelled: !corrected,
            }),
            trusted: false,
            exact: !corrected,
            edits: 0,
            freq: 0,
            level: 0.0,
            learned: false,
            chars,
            single: chars == 1,
            groups: 0,
            relief: 0.0,
            accent: None,
            corrected,
            abbrev_multi: false,
        }
    }

    fn source_column() -> Column {
        Column {
            nodes: Vec::new(),
            first_nodes: Vec::new(),
            beam: vec![State::start()],
            tails: vec![History {
                suffix: String::new(),
                single_word: false,
                chars: None,
                last: None,
            }],
            tail_of: vec![0],
            plan: None,
        }
    }

    fn beam_digest(beam: &[State]) -> Vec<(String, u64, u16, bool)> {
        beam.iter()
            .map(|state| {
                (
                    state.text.clone(),
                    state.score.to_bits(),
                    state.chars,
                    state.corrected,
                )
            })
            .collect()
    }

    /// 短字数纠错候选挤满束时,只给最长无手误层保留 `width / 5` 条保底。
    #[test]
    fn top_beam_reserves_longest_uncorrected_stratum() {
        let mut nodes: Vec<Arc<Node>> = Vec::new();
        let mut pairs: Vec<Pair> = Vec::new();
        for index in 0..30 {
            let node = Arc::new(test_node(
                0,
                &format!("短{index}"),
                5,
                true,
                100.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        for index in 0..10 {
            let node = Arc::new(test_node(
                0,
                &format!("长{index}"),
                6,
                false,
                50.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        let columns = vec![source_column()];
        let beam = top_beam(
            &mut pairs,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
        );
        assert_eq!(beam.len(), 10);
        assert_eq!(beam[0].text, "短0");
        assert_eq!(beam.iter().filter(|state| state.chars == 5).count(), 8);
        assert_eq!(beam.iter().filter(|state| state.chars == 6).count(), 2);
        assert!(
            beam.iter()
                .filter(|state| state.chars == 6)
                .all(|state| !state.corrected)
        );
        assert_eq!(beam[8].text, "长0");
        assert_eq!(beam[9].text, "长1");
        assert!(beam.windows(2).all(|pair| pair[0].score >= pair[1].score));
    }

    /// 无手误短字数层挤满束时,保底仍只给更长字数层,绝不救 `corrected = true` 层。
    #[test]
    fn top_beam_reserve_skips_corrected_long_stratum() {
        let mut nodes: Vec<Arc<Node>> = Vec::new();
        let mut pairs: Vec<Pair> = Vec::new();
        for index in 0..30 {
            let node = Arc::new(test_node(
                0,
                &format!("短{index}"),
                5,
                false,
                100.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        // 这一层分数比真正的目标层高,但带手误,不能拿保底槽。
        for index in 0..10 {
            let node = Arc::new(test_node(
                0,
                &format!("纠错{index}"),
                6,
                true,
                60.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        for index in 0..10 {
            let node = Arc::new(test_node(
                0,
                &format!("长{index}"),
                6,
                false,
                40.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        let columns = vec![source_column()];
        let beam = top_beam(
            &mut pairs,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
        );
        assert_eq!(beam.len(), 10);
        assert_eq!(beam.iter().filter(|state| state.chars == 5).count(), 8);
        assert_eq!(beam.iter().filter(|state| state.chars == 6).count(), 2);
        assert!(
            beam.iter()
                .filter(|state| state.chars == 6)
                .all(|state| !state.corrected)
        );
        assert!(beam.iter().all(|state| !state.text.starts_with("纠错")));
        assert_eq!(beam[8].text, "长0");
        assert_eq!(beam[9].text, "长1");
    }

    /// 目标层已拿够保底时,结果与标准满额选择逐位一致,不触发替换。
    #[test]
    fn top_beam_keeps_standard_beam_when_target_stratum_is_present() {
        let mut nodes: Vec<Arc<Node>> = Vec::new();
        let mut pairs: Vec<Pair> = Vec::new();
        for index in 0..10 {
            let node = Arc::new(test_node(
                0,
                &format!("短{index}"),
                5,
                false,
                100.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        for index in 0..6 {
            let node = Arc::new(test_node(
                0,
                &format!("长{index}"),
                6,
                false,
                95.5 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        let columns = vec![source_column()];
        let mut fast = pairs.clone();
        let beam = top_beam(
            &mut fast,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
        );
        assert!(beam.iter().filter(|state| state.chars == 6).count() >= 2);
        let mut sorted = pairs;
        sorted.sort_by(|a, b| b.score.total_cmp(&a.score));
        let materializer = Materializer {
            nodes: &nodes,
            columns: &columns,
            pass: None,
            language: Language(None),
            right: None,
            final_column: false,
        };
        let (standard, distinct) = distinct_beam_pairs(&sorted, 10, &materializer);
        assert_eq!(distinct, 10);
        assert_eq!(beam_digest(&beam), beam_digest(&standard));
    }

    /// 单一分层仍走原来的选择与排序,结果与直接调用去重函数逐位一致。
    #[test]
    fn top_beam_single_stratum_matches_distinct_beam_pairs() {
        let mut nodes: Vec<Arc<Node>> = Vec::new();
        let mut pairs: Vec<Pair> = Vec::new();
        for index in 0..30 {
            let node = Arc::new(test_node(
                0,
                &format!("词{index}"),
                5,
                false,
                100.0 - index as f64,
            ));
            pairs.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        let columns = vec![source_column()];
        let mut fast = pairs.clone();
        let beam = top_beam(
            &mut fast,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
        );
        let mut sorted = pairs;
        sorted.sort_by(|a, b| b.score.total_cmp(&a.score));
        let materializer = Materializer {
            nodes: &nodes,
            columns: &columns,
            pass: None,
            language: Language(None),
            right: None,
            final_column: false,
        };
        let (old, distinct) = distinct_beam_pairs(&sorted, 10, &materializer);
        assert_eq!(distinct, 10);
        assert_eq!(beam_digest(&beam), beam_digest(&old));
    }

    /// 2 字母纯简拼在非整串起点上也应能进入第 49～80 条词节点。
    #[test]
    fn multi_unit_abbrev_nodes_reach_the_widened_cap() {
        const Z: [&str; 10] = [
            "za", "zai", "zan", "zang", "zao", "ze", "zei", "zen", "zeng", "zha",
        ];
        const G: [&str; 10] = [
            "ga", "gai", "gan", "gang", "gao", "ge", "gei", "gen", "geng", "gong",
        ];
        let mut text = String::new();
        let mut index = 0u32;
        for z in Z {
            for g in G {
                let first = char::from_u32(0x4E00 + index).unwrap();
                let second = char::from_u32(0x4E00 + 100 + index).unwrap();
                text.push_str(&format!("{first}{second}\t{}\t{z}'{g}\n", 5000 - index));
                index += 1;
            }
        }
        let (dict, bad) = Dictionary::from_text(&text);
        assert_eq!(bad, 0);
        let mut engine = Engine::new(Arc::new(dict), crate::Config::default());
        engine.set_learning(false);
        for ch in "zg'zg".chars() {
            let key = if ch == '\'' {
                crate::Key::Punct(ch)
            } else {
                crate::Key::Letter(ch)
            };
            let events = engine.process(key);
            assert!(events.is_empty(), "key {ch:?} produced {events:?}");
        }
        let chart = engine
            .charts
            .charts
            .iter()
            .find(|chart| chart.raw == "zg'zg")
            .expect("chart for zg'zg");
        let snapshot = chart
            .last_cache
            .iter()
            .find(|snapshot| snapshot.raw == "zg'zg")
            .expect("last column snapshot");
        let count = snapshot
            .column
            .nodes
            .iter()
            .filter(|node| node.start == 3 && node.abbrev_multi)
            .count();
        assert!(count > NODE_CAP, "multi-unit abbrev nodes: {count}");
        assert!(count <= NODE_CAP_ABBREV);
    }

    #[test]
    fn tail_continues_the_committed_text() {
        assert_eq!(tail("今天天气", ""), "天天气");
        assert_eq!(tail("今天天气", "很"), "天气很");
        assert_eq!(tail("", "你好吗呀"), "好吗呀");
    }

    fn language_evidence() -> lueying_ranking::LanguageEvidence {
        lueying_ranking::LanguageEvidence {
            char_score: -1.5,
            lexical: -2.0,
            word_gain: 0.75,
            left_gram: 0.5,
            word_pair: 0.25,
            virtual_delta: 0.125,
            full_cover: 0.0625,
            boundary: 0.375,
            right_word: 0.25,
            right_char: 0.125,
            end_of_clause: 0.5,
        }
    }

    /// 同文等价路径只合并可聚合事实;赢家的学习键、提示、切分与纠错标记不搬家。
    #[test]
    fn dedup_equivalent_keeps_winner_identity_and_counts_merged_paths() {
        let mut winner = Candidate::whole(4, "你好", 1.0);
        winner.spans = vec![(0, 2), (2, 4)];
        winner.learn_key = Some("ni'hao".to_string());
        winner.hint = Some("winner".to_string());
        winner.language_evidence = language_evidence();
        let mut loser = winner.clone();
        loser.score = 0.5;
        loser.spans = vec![(0, 4)];
        loser.learn_key = Some("ni'h'ao".to_string());
        loser.hint = Some("loser".to_string());
        loser.correction = true;
        loser.language_evidence.right_char = 9.0;
        let mut cands = vec![winner.clone(), loser];
        let merged = dedup_equivalent(&mut cands);
        assert_eq!(merged, 1);
        assert_eq!(cands.len(), 1);
        let kept = &cands[0];
        assert_eq!(kept.learn_key, winner.learn_key);
        assert_eq!(kept.hint, winner.hint);
        assert_eq!(kept.spans, winner.spans);
        assert!(!kept.correction, "纠错标记不能被淘汰路径搬过来");
        assert_eq!(kept.language_evidence, winner.language_evidence);
        assert_eq!(kept.merged_paths, 1);
    }

    /// 同文但消费终点不同仍各保留一条代表,不能被整句去重吃掉。
    #[test]
    fn dedup_equivalent_keeps_different_cuts() {
        let mut full = Candidate::whole(11, "今天", 2.0);
        full.spans = vec![(0, 3), (3, 5)];
        let mut prefix = Candidate::whole(11, "今天", 1.0);
        prefix.spans = vec![(0, 3)];
        prefix.full = false;
        let mut cands = vec![full, prefix];
        assert_eq!(dedup_equivalent(&mut cands), 0);
        assert_eq!(cands.len(), 2);
    }

    #[test]
    fn dedup_full_keeps_winner_fields_and_counts() {
        let mut winner = Candidate::whole(4, "你好", 2.0);
        winner.learn_key = Some("ni'hao".to_string());
        winner.hint = Some("winner".to_string());
        winner.spans = vec![(0, 2), (2, 4)];
        let mut loser = winner.clone();
        loser.score = 1.0;
        loser.learn_key = Some("ni'h'ao".to_string());
        loser.hint = Some("loser".to_string());
        loser.spans = vec![(0, 4)];
        loser.correction = true;
        let (unique, merged) = build::dedup_full(vec![winner.clone(), loser]);
        assert_eq!(merged, 1);
        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].learn_key, winner.learn_key);
        assert_eq!(unique[0].hint, winner.hint);
        assert_eq!(unique[0].spans, winner.spans);
        assert!(!unique[0].correction);
        assert_eq!(unique[0].merged_paths, 1);
    }

    /// 与 `crates/dict` 测试夹具同款的 LYCL/LYCM 临时资产。
    fn last_cache_gram() -> (Arc<Gram>, std::path::PathBuf) {
        use lueying_dict::conditional::{
            END, MAGIC as CONDITIONAL_MAGIC, SLOT, char_key, checksum, slot,
        };
        const OFFSET: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x100000001b3;
        let fingerprint = |left: &str, right: &str| {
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
        };
        let dir = std::env::temp_dir().join(format!(
            "lueying-last-cache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut pairs = vec![
            ("你", "好", 2.0f64),
            ("好", "世界", 1.5),
            ("界", "吗", 1.8),
            ("吗", "$", 0.9),
        ];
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
        let collocation = dir.join("collocation.bin");
        std::fs::write(&collocation, &bytes).unwrap();

        // 右文与句末都真正改变末列:单字分值带回退权,END 行让句末分随末字变化。
        let rows = [
            (char_key(&['你' as u16]), [100i16, -40]),
            (char_key(&['好' as u16]), [200, 60]),
            (char_key(&['世' as u16]), [300, -20]),
            (char_key(&['界' as u16]), [400, 80]),
            (char_key(&['吗' as u16]), [500, -60]),
            (char_key(&[END]), [50, 0]),
            (char_key(&['吗' as u16, '界' as u16]), [600, 0]),
            (char_key(&['好' as u16, '你' as u16]), [310, 25]),
        ];
        let slots = rows.len() * 2 + 7;
        let mut body = vec![0u8; slots * SLOT];
        for &(key, [p, w]) in &rows {
            let mut at = slot(key, slots);
            while body[at * SLOT..at * SLOT + 8] != [0; 8] {
                at = (at + 1) % slots;
            }
            body[at * SLOT..at * SLOT + 8].copy_from_slice(&key.to_le_bytes());
            body[at * SLOT + 8..at * SLOT + 10].copy_from_slice(&p.to_le_bytes());
            body[at * SLOT + 10..at * SLOT + 12].copy_from_slice(&w.to_le_bytes());
        }
        let mut model = Vec::with_capacity(24 + body.len());
        model.extend_from_slice(CONDITIONAL_MAGIC);
        model.extend_from_slice(&(slots as u64).to_le_bytes());
        model.extend_from_slice(&checksum(&body).to_le_bytes());
        model.extend_from_slice(&body);
        std::fs::write(dir.join("conditional.bin"), model).unwrap();
        (Arc::new(Gram::open(&collocation).unwrap()), dir)
    }

    type LastDigest = (String, u64, Vec<(usize, usize)>, bool);

    fn last_cache_digest(engine: &Engine) -> Vec<LastDigest> {
        engine
            .candidates_detailed()
            .iter()
            .chain(engine.hidden_candidates())
            .map(|cand| {
                (
                    cand.text.clone(),
                    cand.score.to_bits(),
                    cand.spans.clone(),
                    cand.full || cand.correction || cand.completion,
                )
            })
            .collect()
    }

    fn last_cache_hits(engine: &Engine) -> u64 {
        engine
            .charts
            .charts
            .iter()
            .map(|chart| chart.last_cache_hits)
            .sum()
    }

    fn last_cache_fresh(
        dict: &Arc<Dictionary>,
        gram: &Arc<Gram>,
        surrounding: &crate::SurroundingContext,
        raw: &str,
    ) -> Engine {
        let mut engine =
            Engine::new(Arc::clone(dict), crate::Config::default()).with_gram(Arc::clone(gram));
        engine.set_learning(false);
        engine.set_surrounding_context(surrounding.clone());
        for ch in raw.chars() {
            assert!(engine.process(crate::Key::Letter(ch)).is_empty());
        }
        engine
    }

    /// 末列快照缓存必须与完全冷重算逐位一致:逐键、退格、改打、换右文再换回。
    #[test]
    fn last_column_cache_matches_fresh_decode() {
        use crate::{ContextSide, SurroundingContext};
        let (dict, bad) = Dictionary::from_text(
            "你\t9000\tni\n好\t9000\thao\n你好\t5000\tni'hao\n\
             是\t9000\tshi\n世\t3000\tshi\n界\t3000\tjie\n世界\t4000\tshi'jie\n\
             吗\t5000\tma\n马\t3000\tma\n码\t2000\tma\n",
        );
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let (gram, dir) = last_cache_gram();
        assert!(gram.conditional().is_some());
        let make = || {
            let mut engine = Engine::new(Arc::clone(&dict), crate::Config::default())
                .with_gram(Arc::clone(&gram));
            engine.set_learning(false);
            engine.set_context("今天");
            engine
        };
        let mut warm = make();
        let raw_of = |engine: &Engine| {
            engine
                .composition()
                .map(|composition| composition.raw.clone())
                .unwrap_or_default()
        };
        let compare = |engine: &Engine, label: &str| {
            let raw = raw_of(engine);
            let fresh = last_cache_fresh(&dict, &gram, engine.surrounding_context(), &raw);
            assert_eq!(
                last_cache_digest(engine),
                last_cache_digest(&fresh),
                "{label}: raw={raw:?} right={:?}",
                engine.right_context()
            );
        };
        // 逐键输入:每一步都与同一串从头键入的冷引擎一致。
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            compare(&warm, "逐键");
        }
        // 退格回到 "nihao":每一步都应命中刚打过的末列快照。
        for _ in 0..6 {
            let before = last_cache_hits(&warm);
            assert!(warm.process(crate::Key::Backspace).is_empty());
            assert!(
                last_cache_hits(&warm) > before,
                "退格没有命中末列缓存: {:?}",
                raw_of(&warm)
            );
            compare(&warm, "退格");
        }
        assert_eq!(raw_of(&warm), "nihao");
        // 改打 "ma":前缀相同,只重算新增的末列。
        for ch in "ma".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            compare(&warm, "改打");
        }
        assert_eq!(raw_of(&warm), "nihaoma");
        // 切换右文再切回:第二轮相同右文必须命中快照,且结果与冷引擎一致。
        let left = warm.context().to_string();
        let surrounding = |right: Option<&str>, sequence: u64| SurroundingContext {
            left: ContextSide::Known(left.clone()),
            right: right.map_or(ContextSide::Unknown, |right| {
                ContextSide::Known(right.to_string())
            }),
            epoch: 1,
            sequence,
            ..SurroundingContext::default()
        };
        let mut sequence = 1;
        for right in [Some("才"), Some("。"), Some("才"), Some("才好"), Some("才")] {
            let before = last_cache_hits(&warm);
            warm.set_surrounding_context(surrounding(right, sequence));
            sequence += 1;
            if right == Some("才") && sequence > 3 {
                assert!(
                    last_cache_hits(&warm) > before,
                    "重复右文没有命中末列缓存: {right:?}"
                );
            }
            compare(&warm, "换右文");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn composition_raw(engine: &Engine) -> String {
        engine
            .composition()
            .map(|composition| composition.raw.clone())
            .unwrap_or_default()
    }

    /// 强制把已有前缀图标成「上次预算耗尽」:下一次解码必须从 0 全量重枚举,只有逐
    /// 节点验证完全一致的内部前缀列能沿用,末列快照失效。
    fn force_truncated(engine: &mut Engine) {
        for chart in &mut engine.charts.charts {
            chart.truncated = true;
        }
    }

    fn verified_columns(engine: &Engine) -> u64 {
        engine
            .charts
            .charts
            .iter()
            .map(|chart| chart.verified_columns)
            .sum()
    }

    fn chart_for<'a>(engine: &'a Engine, raw: &str) -> &'a Chart {
        engine
            .charts
            .charts
            .iter()
            .find(|chart| chart.raw == raw)
            .unwrap_or_else(|| panic!("chart for {raw:?}"))
    }

    fn chart_for_mut<'a>(engine: &'a mut Engine, raw: &str) -> &'a mut Chart {
        engine
            .charts
            .charts
            .iter_mut()
            .find(|chart| chart.raw == raw)
            .unwrap_or_else(|| panic!("chart for {raw:?}"))
    }

    /// 各内部列的节点指针。只用于测试观察「旧列对象是否被沿用」,不参与任何判定。
    fn column_nodes(chart: &Chart, ends: std::ops::Range<usize>) -> Vec<Vec<*const Node>> {
        chart.columns[ends]
            .iter()
            .map(|column| column.nodes.iter().map(Arc::as_ptr).collect())
            .collect()
    }

    /// 从空引擎逐键键入同一串的真冷算结果:每个按键前清空前缀图与词缓存,任何旧列
    /// 都不能参与复用。
    fn cold_decode(dict: &Arc<Dictionary>, raw: &str) -> Engine {
        let mut engine = Engine::new(Arc::clone(dict), crate::Config::default());
        engine.set_learning(false);
        for ch in raw.chars() {
            engine.charts.clear_entries();
            assert!(engine.process(crate::Key::Letter(ch)).is_empty());
        }
        engine
    }

    fn truncated_chart_dict() -> Arc<Dictionary> {
        let (dict, bad) = Dictionary::from_text(
            "你\t9000\tni\n好\t9000\thao\n你好\t5000\tni'hao\n\
             是\t9000\tshi\n世\t3000\tshi\n界\t3000\tjie\n世界\t4000\tshi'jie\n\
             吗\t5000\tma\n马\t3000\tma\n码\t2000\tma\n",
        );
        assert_eq!(bad, 0);
        Arc::new(dict)
    }

    /// 上次预算耗尽后:整串重枚举照旧,但旧内部列逐节点完全相同就原样沿用,
    /// 末列从不复用。验证复用的结果必须与冷算逐位一致。
    #[test]
    fn truncated_chart_reuses_verified_columns_only() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        assert_eq!(composition_raw(&warm), "nihaoshijie");
        let kept_before = column_nodes(chart_for(&warm, "nihaoshijie"), 1..9);
        force_truncated(&mut warm);
        let before = verified_columns(&warm);
        assert!(warm.process(crate::Key::Backspace).is_empty());
        assert_eq!(composition_raw(&warm), "nihaoshiji");
        // 安全上界停在第 9 列(旧串 "…jie" 可读完,新串 "…ji" 不能),所以 1..=8
        // 逐节点相同、原样沿用;0 列只依赖同一变体的上文与 gram,直接保留(不计复用),
        // 9 列与末列重建。
        assert_eq!(verified_columns(&warm) - before, 8);
        assert_eq!(
            column_nodes(chart_for(&warm, "nihaoshiji"), 1..9),
            kept_before,
            "验证通过的旧列必须是同一份列对象"
        );
        assert_eq!(
            last_cache_digest(&warm),
            last_cache_digest(&cold_decode(&dict, "nihaoshiji")),
            "截断后验证复用的结果必须与冷算逐位一致"
        );
    }

    /// 中间列的节点被篡改:从该列起必须重建,不得沿用旧列。
    #[test]
    fn truncated_chart_rebuilds_from_the_first_mismatched_column() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let (end, tampered) = {
            let chart = chart_for(&warm, "nihaoshijie");
            let end = (2..=8)
                .rev()
                .find(|&end| !chart.columns[end].nodes.is_empty())
                .expect("中间列必须有多词节点");
            let old = &chart.columns[end].nodes[0];
            let tampered = Arc::new(Node {
                start: old.start,
                word: Arc::from("篡改"),
                lexical: old.lexical + 1.0,
                channel: old.channel,
                personal: old.personal,
                reading: Arc::clone(&old.reading),
                trusted: old.trusted,
                exact: old.exact,
                edits: old.edits,
                freq: old.freq,
                level: old.level,
                learned: old.learned,
                chars: old.chars,
                single: old.single,
                groups: old.groups,
                relief: old.relief,
                accent: old.accent.clone(),
                corrected: old.corrected,
                abbrev_multi: old.abbrev_multi,
            });
            (end, tampered)
        };
        chart_for_mut(&mut warm, "nihaoshijie").columns[end].nodes[0] = tampered;
        force_truncated(&mut warm);
        let before = verified_columns(&warm);
        assert!(warm.process(crate::Key::Backspace).is_empty());
        assert_eq!(composition_raw(&warm), "nihaoshiji");
        // 首个不一致处立即停:它之前的列沿用,它及其后的列全部重建。
        assert_eq!(verified_columns(&warm) - before, end as u64 - 1);
        assert!(
            chart_for(&warm, "nihaoshiji").columns[end]
                .nodes
                .iter()
                .all(|node| &*node.word != "篡改"),
            "篡改的节点不得留在重建后的列里"
        );
        assert_eq!(
            last_cache_digest(&warm),
            last_cache_digest(&cold_decode(&dict, "nihaoshiji")),
            "从首个不一致列重建后必须与冷算逐位一致"
        );
    }

    /// 截断后的退格与增字:每一步强制整串重枚举,结果都必须与冷算完全对齐。
    #[test]
    fn truncated_chart_backspace_and_append_match_cold_decode() {
        use crate::Key;
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(Key::Letter(ch)).is_empty());
        }
        let keys = [
            Key::Backspace,
            Key::Backspace,
            Key::Letter('j'),
            Key::Letter('i'),
            Key::Letter('e'),
            Key::Letter('m'),
            Key::Letter('a'),
            Key::Backspace,
            Key::Backspace,
            Key::Backspace,
        ];
        let mut reused = 0u64;
        for key in keys {
            force_truncated(&mut warm);
            let before = verified_columns(&warm);
            assert!(warm.process(key).is_empty());
            reused += verified_columns(&warm) - before;
            let raw = composition_raw(&warm);
            assert_eq!(
                last_cache_digest(&warm),
                last_cache_digest(&cold_decode(&dict, &raw)),
                "raw={raw:?}"
            );
        }
        assert!(reused > 0, "退格/增字里至少要有一次真的沿用验证过的旧列");
    }

    /// 整串级上限:整串越过 [`LONG_INPUT_BYTES`] 后,终点仍停在阈值内的词也只留
    /// 一处手误、一处模糊;同一词尾在整串不超阈值时按原上限放行。直接驱动真实
    /// 枚举器,不依赖任何开关。
    #[test]
    fn whole_string_limits_stay_strict() {
        /// 合成音节图并跑真实枚举器:手误与模糊只加在开头那个词的前几个音节上。
        /// `tail` 让整串多一个 `'ma`:词尾仍停在阈值上,整串却越过阈值。
        fn walk(typos: usize, edits: usize, tail: bool) -> (Vec<Vec<Node>>, bool) {
            let (dict, bad) = Dictionary::from_text(
                "装装装装装\t9000\tzhuang'zhuang'zhuang'zhuang'zhuang\n\
                 装装装装装吗\t5000\tzhuang'zhuang'zhuang'zhuang'zhuang'ma\n",
            );
            assert_eq!(bad, 0);
            let user = UserDict::new();
            let mut lexicon = Lexicon::new(
                &dict,
                &user,
                dict.total_weight() as f64,
                "",
                LexiconCache::default(),
            );
            let raw = if tail {
                "zhuangzhuangzhuangzhuangzhuang'ma"
            } else {
                "zhuangzhuangzhuangzhuangzhuang"
            };
            // 「zhuang」单元各 6 字节;前 `typos` 个标成手误,前 `edits` 个记一处
            // 模糊,文本仍是正确音节。
            let mut edges: Vec<Vec<Unit>> = vec![Vec::new(); raw.len() + 1];
            let mut at = 0;
            let mut index = 0;
            while raw[at..].starts_with("zhuang") {
                edges[at].push(Unit {
                    text: "zhuang".to_string(),
                    literal: "zhuang".to_string(),
                    abbrev: false,
                    span: (at, at + "zhuang".len()),
                    cost: 0.0,
                    edits: usize::from(index < edits),
                    groups: 0,
                    typo: index < typos,
                    paired: None,
                });
                at += "zhuang".len();
                index += 1;
            }
            if raw[at..].starts_with('\'') {
                at += 1;
            }
            if raw[at..].starts_with("ma") {
                edges[at].push(Unit {
                    text: "ma".to_string(),
                    literal: "ma".to_string(),
                    abbrev: false,
                    span: (at, at + 2),
                    cost: 0.0,
                    edits: 0,
                    groups: 0,
                    typo: false,
                    paired: None,
                });
                at += 2;
            }
            assert_eq!(at, raw.len());
            let finish = finishable(raw, &edges);
            let bounds = vec![true; raw.len() + 1];
            let mut roots = RootCache::default();
            enumerate(
                &mut lexicon,
                &user,
                &edges,
                raw,
                &finish,
                &bounds,
                Variant::of(raw, false, true),
                0,
                &mut roots,
            )
        }

        const WORD: &str = "装装装装装";
        assert_eq!("zhuang".len() * 5, LONG_INPUT_BYTES);
        // 整串正好 30 字节:词尾阈值内的原上限照旧(两处手误、三处模糊)。
        let (found, truncated) = walk(MAX_WORD_TYPOS, 0, false);
        assert!(!truncated);
        assert!(
            found[LONG_INPUT_BYTES]
                .iter()
                .any(|node| &*node.word == WORD)
        );
        let (found, _) = walk(0, MAX_WORD_EDITS, false);
        assert!(
            found[LONG_INPUT_BYTES]
                .iter()
                .any(|node| &*node.word == WORD)
        );
        // 整串 33 字节、词尾仍是 30:整串越界后同一词尾只留一处手误/一处模糊。
        let (found, truncated) = walk(MAX_WORD_TYPOS, 0, true);
        assert!(!truncated);
        assert!(
            found[LONG_INPUT_BYTES]
                .iter()
                .all(|node| &*node.word != WORD),
            "整串越过阈值后,终点未越界的词也不得放宽手误上限"
        );
        let (found, _) = walk(0, MAX_WORD_EDITS, true);
        assert!(
            found[LONG_INPUT_BYTES]
                .iter()
                .all(|node| &*node.word != WORD),
            "整串越过阈值后,终点未越界的词也不得放宽模糊上限"
        );
        // 严格上限自己仍放行一处手误:上面的空结果是上限在起作用,不是无路可走。
        let (found, _) = walk(MAX_WORD_TYPOS_LONG, 0, true);
        assert!(
            found[LONG_INPUT_BYTES]
                .iter()
                .any(|node| &*node.word == WORD)
        );

        // 第 31 个字节仍切换整图变体:上限是整串级标志,前缀图不能跨阈值复用。
        let short_raw = "a".repeat(LONG_INPUT_BYTES);
        let long_raw = "a".repeat(LONG_INPUT_BYTES + 1);
        assert!(
            Variant::of(&short_raw, false, true) != Variant::of(&long_raw, false, true),
            "跨过阈值必须切换前缀图变体"
        );
    }

    /// 可见候选逐位签名(文本、分数位、切分、整串标志)与隐藏名单(文本、分数位)。
    type LongDigest = (
        Vec<(String, u64, Vec<(usize, usize)>, bool)>,
        Vec<(String, u64)>,
    );

    fn long_digest(engine: &Engine) -> LongDigest {
        (
            engine
                .candidates_detailed()
                .iter()
                .map(|cand| {
                    (
                        cand.text.clone(),
                        cand.score.to_bits(),
                        cand.spans.clone(),
                        cand.full,
                    )
                })
                .collect(),
            engine
                .hidden_candidates()
                .iter()
                .map(|cand| (cand.text.clone(), cand.score.to_bits()))
                .collect(),
        )
    }

    /// 与产品同配置、关闭学习的长句引擎:排序只剩词典与读法代价,可以逐位比较。
    fn long_engine(dict: &Arc<Dictionary>) -> Engine {
        let mut engine = Engine::new(Arc::clone(dict), crate::Config::default());
        engine.set_learning(false);
        engine
    }

    /// 按键序列是否真的走到绝对终点阈值两侧。
    #[derive(Default)]
    struct Crossings {
        above: bool,
        below: bool,
    }

    /// 两台引擎同步吃一个按键;冷侧在按键前丢掉全部前缀图,这一键按整串从头重算。
    fn step(
        warm: &mut Engine,
        cold: &mut Engine,
        keys: &mut Vec<crate::Key>,
        key: crate::Key,
        label: &str,
        crossings: &mut Crossings,
    ) {
        keys.push(key);
        assert!(warm.process(key).is_empty(), "{label}: {key:?} 产生了事件");
        cold.charts = Default::default();
        assert!(cold.process(key).is_empty(), "{label}: {key:?} 产生了事件");
        assert_eq!(long_digest(warm), long_digest(cold), "{label}: {keys:?}");
        // 两侧都必须真的解码出可见候选;隐藏名单与分数已在上面的摘要里逐位比对。
        assert!(
            !warm.candidates_detailed().is_empty(),
            "{label}: 增量侧没有候选"
        );
        assert!(
            !cold.candidates_detailed().is_empty(),
            "{label}: 冷侧重算没有候选"
        );
        let raw = warm.composition().map(|comp| comp.raw.clone());
        assert_eq!(
            raw,
            cold.composition().map(|comp| comp.raw.clone()),
            "{label}"
        );
        let len = raw.as_ref().map_or(0, String::len);
        crossings.above |= len > LONG_INPUT_BYTES;
        crossings.below |= len > 0 && len <= LONG_INPUT_BYTES;
    }

    /// 逐键跨过终点阈值、退格回阈值以内、改打后再跨过后,增量结果必须与
    /// 每键都冷重算的引擎逐位一致。
    #[test]
    fn long_input_incremental_matches_cold_recompute() {
        let (dict, bad) = Dictionary::from_text(
            "你\t9000\tni\n拟\t600\tni\n好\t9000\thao\n你好\t5000\tni'hao\n拟好\t800\tni'hao\n\
             世\t3000\tshi\n界\t2500\tjie\n世界\t4000\tshi'jie\n视界\t400\tshi'jie\n\
             妮\t500\tni\n泥\t400\tni\n号\t3500\thao\n浩\t2000\thao\n\
             吗\t7500\tma\n马\t3000\tma\n码\t1500\tma\n",
        );
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let mut warm = long_engine(&dict);
        let mut cold = long_engine(&dict);
        let mut keys: Vec<crate::Key> = Vec::new();
        let mut crossings = Crossings::default();
        // 33 字节:越过绝对终点阈值。
        let typed = "nihaoshijie".repeat(3);
        assert!(typed.len() > LONG_INPUT_BYTES);
        for ch in typed.chars() {
            step(
                &mut warm,
                &mut cold,
                &mut keys,
                crate::Key::Letter(ch),
                "增长跨阈值",
                &mut crossings,
            );
        }
        // 退格回到 27 字节:阈值以内同样要与冷重算一致。
        for _ in 0..6 {
            step(
                &mut warm,
                &mut cold,
                &mut keys,
                crate::Key::Backspace,
                "退格回阈值内",
                &mut crossings,
            );
        }
        // 补齐到 30 字节:终点恰好等于阈值,仍走宽松上限。
        for ch in "hao".chars() {
            step(
                &mut warm,
                &mut cold,
                &mut keys,
                crate::Key::Letter(ch),
                "补齐到阈值",
                &mut crossings,
            );
        }
        // 退格改打,再重新长回阈值以上。
        for key in [crate::Key::Backspace, crate::Key::Letter('i')] {
            step(
                &mut warm,
                &mut cold,
                &mut keys,
                key,
                "退格改打",
                &mut crossings,
            );
        }
        for ch in "hao".chars() {
            step(
                &mut warm,
                &mut cold,
                &mut keys,
                crate::Key::Letter(ch),
                "改打后再跨阈值",
                &mut crossings,
            );
        }
        assert!(
            crossings.above && crossings.below,
            "按键序列必须走到阈值两侧: {keys:?}"
        );
        assert!(!warm.hidden_candidates().is_empty(), "长句应留下隐藏名单");
        assert!(
            !cold.hidden_candidates().is_empty(),
            "冷侧重算的长句应留下隐藏名单"
        );
    }
}
