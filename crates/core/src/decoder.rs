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

/// 中间位置每个终点保留的不同文本路径数(内部列束宽)。
///
/// 22e 把"内部列"与"末列"的宽度彻底分开,并只缩内部列:固定 64 的中间束在同窗口
/// A/B 里是唯一同时过预注册门的臂(30+ 扩展总数 -48.3%、30+ P95 -37.8%,initials 的
/// P/C 与父版逐项相同),而 200/96/48 与按前缀歧义分档的臂都被它支配。状态总上限仍是
/// 2W(见 `select_beam` 的 `2 * width` 头部)。
const BEAM: usize = 64;
/// 末位束宽:22e 不缩末列,状态总上限 2W。公开拼句数在候选发布时单独控制。
const FINAL_BEAM_WIDTH: usize = 300;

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
/// 一个词里最多几处手误:整词最终上界,也是扩展门(见 `Walker::admits`)允许的最大值。
/// 真实的每词限额按词内单元数局部判定(见 `local_ok`),不再按整串字节切一刀:旧版
/// 把 30 字节以上的整串切到 1/1,第 31 个字节就让整张前缀图换变体,形成换图悬崖。
const MAX_WORD_TYPOS: usize = 2;
/// 一个词里最多几处模糊改动:整词最终上界,也是扩展门允许的最大值。
const MAX_WORD_EDITS: usize = 3;
/// 整串字节阈值。旧版用它把整图切成 strict(1/1)与 loose(3/2)两个 `Variant`;现在
/// 只留作 `build` 侧的诊断标签,不再参与变体键,也不切换每词上限。
const LONG_INPUT_BYTES: usize = 30;
mod frontier;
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
/// 每张前缀图根级切片允许的额外驻留上限。四张变体图合计 ≤4 MiB:
/// 超出的根不驻留(丢掉切片),下一次解码按 `missing_slice` 整根重算。
const ROOT_SLICE_BUDGET: usize = 1 << 20;
/// 词命中缓存的条目上限;一次输入用到的单元串远少于此。
const HITS_KEPT: usize = 1 << 14;

/// 词图节点:一个词覆盖 `[start, end)` 这段原始输入。
#[derive(Clone)]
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

/// 词内固定终点的局部编辑限额:只看这个词自己吃了几个单元,不看整串有多长。
///
/// 旧版按整串字节切一刀(strict 1/1、loose 3/2),于是同一个词在整串越过 30 字节后
/// 突然变严,第 31 个字节还要整张前缀图换变体。按词长给限额后,同一个词在任何整串
/// 长度下的合法性完全一致,前缀图可以跨阈值继续复用。
///
/// `len` 是当前单元数(跨界换位的两段各算一个单元),隔音符不产生单元、不增加 `len`。
/// 三元以内只留一处手误/一处模糊,是真正会早剪的档;四元起放到两处手误,五元起放到
/// 三处模糊,与整词最终上界([`MAX_WORD_EDITS`]/[`MAX_WORD_TYPOS`])一致。
fn local_ok(s: WalkStats, len: usize) -> bool {
    // 独立简拼本来就要求零手误、至多一处模糊:与词长无关,保持原逻辑。
    if s.independent_abbrev {
        return s.typos == 0 && s.edits <= 1;
    }
    s.edits <= (1 + usize::from(len >= 3) + usize::from(len >= 5))
        && s.typos <= (1 + usize::from(len >= 4))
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

/// 上一轮某一根按终点留下的两级 cap 结果(根级切片)。
///
/// 旧的 `truncated` 是整图级的:任一根耗尽访问预算,下一轮就得从 0 全量重枚举,
/// 整串级快照也一起作废。切片把它降到根级:每根的 DFS 只依赖自己读过的位置
/// ([\`RootInfo\`]),位置没变就整根跳过,变了就整根从 `visits = 0` 按原序重跑,
/// 不做部分 DFS 复用,也不扩大预算。
struct RootSlice {
    /// 这一根的读取依赖。`valid == false` 表示当轮被起点条件(隔音符/读不完)跳过。
    dep: RootInfo,
    /// 这一轮 DFS 的实际访问次数。
    visits: usize,
    /// 访问预算耗尽的位置。有值说明这一根的 DFS 不完整:初版不复用部分 DFS,
    /// 下一轮整根重跑,并且必须按 `first_end = 0` 把所有终点都算出来,否则早于
    /// 安全上界的列没法按截断后的事实重建。
    cut_at: Option<usize>,
    /// 行从哪个终点起完整。更早的终点当时没让 `emit` 查词典,不能拿来建列;
    /// 完整 DFS 里这些终点本来就与更远的内容无关,由更早那一轮的行补齐。
    floor: usize,
    /// 按终点升序的两级 cap 后的节点,顺序就是合并成列的顺序(起点升序)。
    rows: Vec<(usize, Arc<[Arc<Node>]>)>,
    /// 单调递增的代际:重跑换新号,复用保持原号。
    generation: u64,
}

/// 一列的输入代际戳:源列(按起点升序)与它们的代际、隔音符直通源的代际、束宽。
///
/// 只比节点逐项相同还不够:一列的束来自源列的束,源列重建后即使本列节点碰巧
/// 一样,束也可能不同。四项全部相同、并且节点逐项相同时才允许整列沿用。
#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct ColumnStamp {
    ordered_sources: Vec<(u32, u64)>,
    pass_gen: u64,
    width: usize,
}

impl ColumnStamp {
    /// 从本列的节点与已定稿的源列算代际戳。
    fn of(end: usize, nodes: &[Arc<Node>], columns: &[Column], raw: &str, width: usize) -> Self {
        let mut ordered_sources: Vec<(u32, u64)> = Vec::new();
        for node in nodes {
            let start = u32::try_from(node.start).unwrap_or(u32::MAX);
            if ordered_sources.iter().any(|(at, _)| *at == start) {
                continue;
            }
            let generation = columns
                .get(node.start)
                .map_or(0, |column| column.generation);
            ordered_sources.push((start, generation));
        }
        let pass_gen = if end > 0 && raw.as_bytes()[end - 1] == b'\'' {
            columns.get(end - 1).map_or(0, |column| column.generation)
        } else {
            0
        };
        Self {
            ordered_sources,
            pass_gen,
            width,
        }
    }
}

/// 上一轮各起点 root 的读取依赖与根级切片。与 [`Chart`] 同寿命,因此也绑定到同一个 [`Variant`]。
///
/// 只保存相对当前输入的快照:新输入逐位置比较,全部读过的位置都没变才允许跳过整个 root。
#[derive(Default)]
struct RootCache {
    previous_edges: Vec<Vec<Unit>>,
    previous_finish: Vec<bool>,
    previous_bounds: Vec<bool>,
    previous_raw: String,
    /// 每个起点一根切片;`None` 表示这一轮没驻留(起点条件跳过、被内存预算驱逐,
    /// 或事件开启走了全冷路径)。
    slices: Vec<Option<RootSlice>>,
    /// 切片代际发号器。
    next_generation: u64,
    /// 上一轮因依赖未变而整根跳过的 root 数。
    skipped: usize,
    /// 上一轮真正跑过 DFS 的 root 数。
    ran: usize,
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

    /// 只看写输入快照。
    fn publish_snapshot(
        &mut self,
        edges: &[Vec<Unit>],
        finish: &[bool],
        bounds: &[bool],
        raw: &str,
    ) {
        self.previous_edges.clear();
        self.previous_edges.extend_from_slice(edges);
        self.previous_finish.clear();
        self.previous_finish.extend_from_slice(finish);
        self.previous_bounds.clear();
        self.previous_bounds.extend_from_slice(bounds);
        self.previous_raw.clear();
        self.previous_raw.push_str(raw);
    }

    /// 全冷路径(事件开启或没有切片):快照照发,切片整份作废 —— 这一轮没按终点留行。
    fn publish_cold(
        &mut self,
        edges: &[Vec<Unit>],
        finish: &[bool],
        bounds: &[bool],
        raw: &str,
        skipped: usize,
    ) {
        self.publish_snapshot(edges, finish, bounds, raw);
        self.slices.clear();
        self.skipped = skipped;
        self.ran = raw.len();
    }

    /// 切片路径:快照与本轮切片一起发布。每一根的 `dep` 都相对这份快照成立,
    /// 所以预算耗尽不再需要整图作废,只有那几根本身下键重跑。
    fn publish(
        &mut self,
        edges: &[Vec<Unit>],
        finish: &[bool],
        bounds: &[bool],
        raw: &str,
        slices: Vec<Option<RootSlice>>,
        skipped: usize,
        ran: usize,
    ) {
        self.publish_snapshot(edges, finish, bounds, raw);
        self.slices = slices;
        self.skipped = skipped;
        self.ran = ran;
    }

    /// 根表的额外驻留估算:切片头 + 行表/行容量 + 只被根表独占的节点本体。
    /// 与列共享的节点不算额外(根表与列共享同一份 `Arc<Node>`)。
    fn estimate_bytes(&self) -> usize {
        self.slices
            .iter()
            .flatten()
            .map(slice_bytes)
            .fold(0usize, usize::saturating_add)
    }

    /// 超出预算就从起点最靠后的根开始整根丢弃:靠前的根重跑代价最大,先留它们。
    /// 丢掉的根没有切片,下一次解码按 `missing_slice` 整根重算。
    fn trim(&mut self, budget: usize) {
        let mut bytes = self.estimate_bytes();
        let mut at = self.slices.len();
        while at > 0 && bytes > budget {
            at -= 1;
            if let Some(slice) = self.slices[at].take() {
                bytes = bytes.saturating_sub(slice_bytes(&slice));
            }
        }
    }
}

/// 一根切片的额外驻留估算(字节)。
fn slice_bytes(slice: &RootSlice) -> usize {
    let mut bytes = std::mem::size_of::<RootSlice>()
        + slice.rows.capacity() * std::mem::size_of::<(usize, Arc<[Arc<Node>]>)>();
    for (_, row) in &slice.rows {
        bytes += std::mem::size_of_val(&**row);
        bytes += row
            .iter()
            .filter(|node| Arc::strong_count(node) == 1)
            .count()
            * std::mem::size_of::<Node>();
    }
    bytes
}

/// 一根的失效判定:新根、被删根、起点门变、读过区间变、长度敏感、切片缺失。
fn dirty_root(
    changes: &RootChanges<'_>,
    slice: Option<&RootSlice>,
    start: usize,
    stable_end: usize,
) -> bool {
    let Some(slice) = slice else {
        // 新根:这一根从来没留下切片。
        return true;
    };
    if !slice.dep.valid {
        // 被删根 / 起点门变:上一轮这一根没有真正跑过 DFS。
        return true;
    }
    if slice.cut_at.is_some() {
        // 截断根:初版不复用部分 DFS,整根从 visits = 0 重跑。
        return true;
    }
    if slice.floor > stable_end {
        // 切片缺失:行不覆盖本次要重建的终点(退格把安全上界压到旧下界之前)。
        return true;
    }
    // EOF 敏感:root 0 的整串 96 上限、以及任何读到过整串末尾的根,长度一变就得重跑。
    if (start == 0 || slice.dep.touched_eof) && changes.length_changed() {
        return true;
    }
    // 起点门变(finish/raw)与边变都落在同一张逐位置变化表里。
    !changes.unchanged(start, slice.dep.max_read.max(start))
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
    /// 发音终点(raw 去掉末尾隔音符的字节长度):整段末端的 96 上限按它判定。
    input_end: usize,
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
    /// 每串单元最多建几个节点。词表已按语言分好,排在后面的进不了束。
    cap: usize,
    /// 当前 root 的读取依赖,由 [`enumerate`] 在每个 root 开始前重置。
    deps: RootInfo,
    /// 诊断追踪器;关闭时为 `None`,不产生根/节点事件,也不分配。
    trace: Option<&'a mut trace::Tracer>,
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
            // 局部合法性在词尾判定:限额只看这个词自己吃了几个单元,不看整串长度。
            // 被拒的发射仍然计 visit、记读取依赖并继续检查 `may_extend`,预算与
            // 剪枝行为都不因拒发而改变。
            if local_ok(stats, self.units.len()) {
                self.emit(root, pos, stats);
            }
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
                // 诊断:把 4096 访问预算耗尽的位置写成一条只读事件。事件作用域
                // 未打开时这里是一次 `Option` 判断,不构造闭包、不分配。
                if build::trace_events_open(&self.trace) {
                    build::record_root_budget(
                        &mut self.trace,
                        root,
                        pos,
                        u32::try_from(self.visits).unwrap_or(u32::MAX),
                    );
                }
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

    /// 扩展门:只按整词最终上界 3/2 剪,不按当前已经吃到的词长剪。
    ///
    /// 局部限额([`local_ok`])要等看到词尾才可判定:同一个词在 len=2 时可能已经
    /// 违规,在 len=5 时却完全合法。在这里按局部限额提前剪就会把这类能延伸的长词
    /// 杀死在浅层,所以浅层只用最终上界。
    fn admits(&self, stats: WalkStats, unit: &Unit) -> bool {
        let typos = stats.typos + usize::from(unit.typo);
        let edits = stats.edits + unit.edits;
        // 独立简拼与手误分词搜索；跨界换位产生的尾声母属于同一条弧。
        let abbrev = unit.abbrev || stats.independent_abbrev;
        if abbrev {
            // 独立简拼(零手误、至多一处模糊)是整词约束,与词长无关,扩展门原样保留。
            typos == 0 && edits <= 1
        } else {
            typos <= MAX_WORD_TYPOS && edits <= MAX_WORD_EDITS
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
        // 22c1 的 80→96 整词对照:整段末端(发音终点)优先按整串上限,纯简拼
        // 多音节也吃到 96。尾隔音符不占音节,所以判定用发音终点 input_end,不用
        // raw.len();内部列仍按 48/80 的原上限。
        let limit = node_limit(root, end, self.input_end, abbrev_multi, self.cap);
        self.census.found(limit.min(hits.len()));
        // 诊断:事件作用域打开时逐 `(word, root, end)` 记录访问次序、48/80/96 上限
        // 前后的名次与拒因;关闭时只保留原来的 `take(limit)` 行为,零闭包调用、
        // 零额外分配。
        let traced = build::trace_events_open(&self.trace);
        let considered = if traced {
            hits.len()
        } else {
            limit.min(hits.len())
        };
        let source = if stats.typos > 0 {
            trace::EventSource::Typo
        } else if stats.edits > 0 {
            trace::EventSource::Fuzzy
        } else if stats.has_abbrev {
            trace::EventSource::Abbreviation
        } else {
            trace::EventSource::Literal
        };
        let visit = u32::try_from(self.visits + 1).unwrap_or(u32::MAX);
        for (index, hit) in hits.iter().enumerate().take(considered) {
            let kept = index < limit;
            if traced {
                let rank = u32::try_from(index + 1).unwrap_or(u32::MAX);
                let spec = build::RootNodeSpec {
                    raw_start: root,
                    raw_end: end,
                    word: hit.word.as_ref(),
                    syllable: reading.keys.as_str(),
                    source,
                    score: hit.prior + hit.personal - (cost - relief).max(0.0),
                    visit,
                    order: rank,
                    cap: u16::try_from(limit).unwrap_or(u16::MAX),
                    rank_before_cap: rank,
                    rank_after_cap: kept.then_some(rank),
                    budget_exhausted_at: None,
                    kept,
                    reject: (!kept).then_some(trace::EventReason::NodeCap),
                };
                build::record_root_node(&mut self.trace, &spec);
            }
            if !kept {
                continue;
            }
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

/// 全冷枚举:每一根都从 `visits = 0` 按原序跑完,返回按终点分组的节点与截断事实。
///
/// 事件开启、整串重算与单元测试走这里:根遍历一步不省,事件顺序与截断事实与旧版
/// 完全一致。增量复用在 [`enumerate_sliced`]。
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
    trace: Option<&mut trace::Tracer>,
) -> (Vec<Vec<Node>>, bool) {
    // 变体只用来挑前缀图(见 Charts):每词上限改由 local_ok 按词长判定,枚举本身
    // 不再读它。调用签名保持不变。
    let _ = variant;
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
        input_end: raw.trim_end_matches('\'').len(),
        bounds,
        found: &mut found,
        units: Vec::new(),
        visits: 0,
        #[cfg(feature = "perf-metrics")]
        emits: 0,
        census: perf::Enumerate::default(),
        truncated: false,
        cap: NODE_CAP,
        deps: RootInfo::default(),
        trace,
    };
    // 全冷路径:每一根都从 `visits = 0` 按原序跑完,不做根级跳过。22d 的增量复用
    // 走 [`enumerate_sliced`];这里保留原语义给事件开启、整串重算与单元测试使用。
    #[cfg(feature = "perf-metrics")]
    let mut visits_total = 0u64;
    #[cfg(feature = "perf-metrics")]
    let mut emits_total = 0u64;
    for (start, &ok) in finish.iter().take(raw.len()).enumerate() {
        if raw.as_bytes()[start] == b'\'' || !ok {
            continue;
        }
        walker.units.clear();
        walker.visits = 0;
        #[cfg(feature = "perf-metrics")]
        {
            walker.emits = 0;
        }
        walker.deps = RootInfo::default();
        walker.run(start, start, WalkStats::start());
        walker.deps.valid = !walker.deps.truncated;
        #[cfg(feature = "perf-metrics")]
        {
            visits_total += walker.visits as u64;
            emits_total += walker.emits;
        }
    }
    let truncated = walker.truncated;
    // 全冷路径没有按终点留行:切片整份作废,快照照发(下一轮切片从 0 重建)。
    roots.publish_cold(edges, finish, bounds, raw, 0);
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
            (perf::Counter::WalkerVisits, visits_total),
            (perf::Counter::WalkerEmits, emits_total),
            (perf::Counter::WalkerTruncated, u64::from(truncated)),
        ]);
    }
    walker.census.flush();
    (found, truncated)
}

/// 切片枚举的产出:按终点拼好的节点、脏终点表与截断事实。
struct SlicedEnumeration {
    /// `rows[end]` 是 `end` 终点上所有根按起点升序拼好的两级 cap 节点。
    rows: Vec<Option<Vec<Arc<Node>>>>,
    /// 最早可能变化的终点;`input_end + 1` 表示没有任何脏根。
    dirty_from: usize,
    truncated: bool,
    /// 诊断与测试:本轮整根重跑、整根跳过、预算耗尽重跑的根数。
    #[allow(dead_code)]
    dirty_roots: usize,
    #[allow(dead_code)]
    reused_slices: usize,
    #[allow(dead_code)]
    cut_roots: usize,
}

/// 一根在切片枚举里的处理计划(先判失效、再跑,两遍之间不改缓存)。
enum RootPlan {
    /// 起点门不开:这一根不产出节点。
    Gated,
    /// 依赖未变:整根跳过,旧行就是本轮的行。
    Keep,
    /// 依赖变了:整根从 `visits = 0` 按 `first_end` 重跑,`floor` 是保留旧行的下界。
    Run { first_end: usize, floor: usize },
}

/// 根级切片的增量枚举(22d):干净的根整根跳过,脏根整根从 `visits = 0` 重跑,
/// 结果按终点拼成两级 cap 之后的列节点。
///
/// `stable_end` 是「这个终点之前可证明没变」的上界(调用方的前缀安全上界):
/// 完整 DFS 的根在更早终点的节点只依赖更早的位置,所以重跑根可以直接沿用旧行;
/// 只有截断根必须按 `first_end = 0` 把所有终点都算出来,它的预算耗尽位置会随整串
/// 内容移动,可能改掉早于安全上界的节点。
///
/// `rebuild_floor` 是调用方愿意重建到的终点(上一轮截断过就是 0):更早的列照旧
/// 沿用,只把 `[from, len]` 的行拼进结果,不整份复制根表。
#[allow(clippy::too_many_arguments)]
fn enumerate_sliced<'d>(
    lexicon: &mut Lexicon<'d>,
    user: &'d UserDict,
    edges: &[Vec<Unit>],
    raw: &str,
    finish: &[bool],
    bounds: &[bool],
    variant: Variant,
    stable_end: usize,
    rebuild_floor: usize,
    roots: &mut RootCache,
    budget: usize,
) -> SlicedEnumeration {
    // 变体只用来挑前缀图(见 Charts);切片判定只看逐位置变化与切片自身。
    let _ = variant;
    let len = raw.len();
    let mut next_generation = roots.next_generation;
    let previous = std::mem::take(&mut roots.slices);
    let changes = roots.changes(edges, finish, bounds, raw);
    // 第一遍只判失效,不算节点:先定出「最早可能变化的终点」,第二遍只留 >= 它的行。
    let mut plans: Vec<RootPlan> = Vec::with_capacity(len);
    let mut dirty_from = len + 1;
    for (start, &reachable) in finish.iter().take(len).enumerate() {
        let previous_slice = previous.get(start).and_then(Option::as_ref);
        if raw.as_bytes()[start] == b'\'' || !reachable {
            if let Some(slice) = previous_slice {
                for (end, _) in &slice.rows {
                    dirty_from = dirty_from.min(*end);
                }
            }
            plans.push(RootPlan::Gated);
            continue;
        }
        if !dirty_root(&changes, previous_slice, start, stable_end) {
            plans.push(RootPlan::Keep);
            continue;
        }
        let (first_end, floor) = match previous_slice {
            Some(old) if old.cut_at.is_none() && old.floor <= stable_end => (stable_end, old.floor),
            _ => (0, 0),
        };
        if let Some(slice) = previous_slice {
            for (end, _) in &slice.rows {
                if *end >= first_end {
                    dirty_from = dirty_from.min(*end);
                }
            }
        }
        dirty_from = dirty_from.min(if first_end > 0 { first_end } else { start + 1 });
        plans.push(RootPlan::Run { first_end, floor });
    }
    // 列从哪个终点起可能变:安全上界之前只有脏根碰得到,截断/全冷时调用方要 0。
    let from = dirty_from.min(rebuild_floor);
    let mut found: Vec<Vec<Node>> = std::iter::repeat_with(Vec::new).take(len + 1).collect();
    let mut walker = Walker {
        lexicon,
        user,
        edges,
        raw,
        finish,
        first_end: 0,
        input_end: raw.trim_end_matches('\'').len(),
        bounds,
        found: &mut found,
        units: Vec::new(),
        visits: 0,
        #[cfg(feature = "perf-metrics")]
        emits: 0,
        census: perf::Enumerate::default(),
        truncated: false,
        cap: NODE_CAP,
        deps: RootInfo::default(),
        trace: None,
    };
    let mut rows: Vec<Option<Vec<Arc<Node>>>> =
        std::iter::repeat_with(|| None).take(len + 1).collect();
    let mut dirty_end = vec![false; len + 1];
    let mut slices: Vec<Option<RootSlice>> = Vec::with_capacity(len);
    let mut truncated = false;
    let mut dirty_roots = 0usize;
    let mut reused_slices = 0usize;
    let mut cut_roots = 0usize;
    #[cfg(feature = "perf-metrics")]
    let mut visits_total = 0u64;
    #[cfg(feature = "perf-metrics")]
    let mut emits_total = 0u64;
    for (start, plan) in plans.into_iter().enumerate() {
        let previous_slice = previous.get(start).and_then(Option::as_ref);
        let (run_first_end, mut floor) = match plan {
            RootPlan::Gated => {
                // 起点门不开:这一根不产出节点。旧行到此作废,它的终点作为脏终点记上
                // (起点门从开变关只可能落在安全上界之后)。
                if let Some(slice) = previous_slice {
                    for (end, _) in &slice.rows {
                        mark_dirty(&mut dirty_end, *end);
                    }
                }
                slices.push(None);
                continue;
            }
            RootPlan::Keep => {
                // 整根跳过:旧行就是这一轮的行,顺序(起点升序)不变;只拼列要重建的终点。
                let slice = previous_slice.expect("完整的根一定留着切片");
                for (end, row) in &slice.rows {
                    if *end >= from
                        && let Some(slot) = rows.get_mut(*end)
                    {
                        slot.get_or_insert_with(Vec::new)
                            .extend(row.iter().cloned());
                    }
                }
                #[cfg(feature = "perf-metrics")]
                {
                    visits_total += slice.visits as u64;
                }
                reused_slices += 1;
                slices.push(Some(RootSlice {
                    dep: slice.dep,
                    visits: slice.visits,
                    cut_at: slice.cut_at,
                    floor: slice.floor,
                    rows: slice.rows.clone(),
                    generation: slice.generation,
                }));
                continue;
            }
            RootPlan::Run { first_end, floor } => (first_end, floor),
        };
        dirty_roots += 1;
        walker.first_end = run_first_end;
        walker.units.clear();
        walker.visits = 0;
        #[cfg(feature = "perf-metrics")]
        {
            walker.emits = 0;
        }
        walker.deps = RootInfo::default();
        walker.run(start, start, WalkStats::start());
        let cut = walker.deps.truncated;
        if cut {
            truncated = true;
            cut_roots += 1;
            if run_first_end > 0 {
                // 截断根:初版不复用部分 DFS。带 `first_end > 0` 的那一遍早于它的终点
                // 没查词典,必须整根按 `first_end = 0` 再跑一次才能重建那些列;访问
                // 预算照旧,不扩大,也不整图重枚举。
                for slot in walker.found.iter_mut() {
                    slot.clear();
                }
                walker.first_end = 0;
                walker.units.clear();
                walker.visits = 0;
                walker.deps = RootInfo::default();
                walker.run(start, start, WalkStats::start());
                floor = 0;
            }
        }
        #[cfg(feature = "perf-metrics")]
        {
            visits_total += walker.visits as u64;
            emits_total += walker.emits;
        }
        // 根内两级 cap 与 `cap_nodes` 的单起点分组逐项一致:同起点、稳定按分数降序、
        // 同词合并、按该起点上限截断。
        let mut slice_rows: Vec<(usize, Arc<[Arc<Node>]>)> = Vec::new();
        for end in (start + 1)..=len {
            let list = std::mem::take(&mut walker.found[end]);
            if list.is_empty() {
                continue;
            }
            slice_rows.push((end, cap_root_nodes(list, start, end == len)));
        }
        // 这一遍新跑出来的行数:下面的旧行只并进 rows 与切片,不再重复并入。
        let fresh_rows = slice_rows.len();
        if let Some(old) = previous_slice {
            for (end, row) in &old.rows {
                if *end < run_first_end {
                    // 完整 DFS 下这些终点与更远的内容无关,旧行就是这一轮的行。
                    if *end >= from
                        && let Some(slot) = rows.get_mut(*end)
                    {
                        slot.get_or_insert_with(Vec::new)
                            .extend(row.iter().cloned());
                    }
                    slice_rows.push((*end, Arc::clone(row)));
                } else {
                    mark_dirty(&mut dirty_end, *end);
                }
            }
        }
        for (end, row) in &slice_rows[..fresh_rows] {
            if let Some(slot) = rows.get_mut(*end) {
                slot.get_or_insert_with(Vec::new)
                    .extend(row.iter().cloned());
            }
            if *end >= run_first_end {
                mark_dirty(&mut dirty_end, *end);
            }
        }
        slice_rows.sort_unstable_by_key(|(end, _)| *end);
        // 只有完整跑完的根才算「有效依赖」;截断根下一轮一律整根重跑(见 dirty_root)。
        walker.deps.valid = !walker.deps.truncated;
        next_generation = next_generation.wrapping_add(1);
        slices.push(Some(RootSlice {
            dep: walker.deps,
            visits: walker.visits,
            cut_at: cut.then_some(walker.visits),
            floor,
            rows: slice_rows,
            generation: next_generation,
        }));
    }
    roots.next_generation = next_generation;
    // 截断只让被截断的那几根下键重跑:快照与其余切片照样发布。
    roots.publish(
        edges,
        finish,
        bounds,
        raw,
        slices,
        reused_slices,
        dirty_roots,
    );
    roots.trim(budget);
    debug_assert!(roots.skipped <= roots.slices.len());
    let dirty_from = dirty_end.iter().position(|flag| *flag).unwrap_or(len + 1);
    #[cfg(feature = "perf-metrics")]
    {
        let (root_count, skipped_count) = finish.iter().take(len).enumerate().fold(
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
            (perf::Counter::WalkerVisits, visits_total),
            (perf::Counter::WalkerEmits, emits_total),
            (perf::Counter::WalkerTruncated, u64::from(truncated)),
        ]);
    }
    walker.census.flush();
    SlicedEnumeration {
        rows,
        dirty_from,
        truncated,
        dirty_roots,
        reused_slices,
        cut_roots,
    }
}

/// 记一个脏终点。只保留「最早可能变化」这一点也够用,但脏表要留全量供测试核对。
fn mark_dirty(dirty: &mut [bool], end: usize) {
    if let Some(flag) = dirty.get_mut(end) {
        *flag = true;
    }
}

/// 一个词节点在某个终点上的上限(22c1 的 80→96 整词对照)。
///
/// 整段末端(发音终点,而不是原始字节长度:尾隔音符不占音节)优先按整串上限
/// [`NODE_CAP_WHOLE`];纯简拼多音节仍是 [`NODE_CAP_ABBREV`];其余按调用方上限。
#[inline]
fn node_limit(root: usize, end: usize, input_end: usize, abbrev_multi: bool, cap: usize) -> usize {
    if root == 0 && end == input_end {
        NODE_CAP_WHOLE
    } else if abbrev_multi {
        NODE_CAP_ABBREV
    } else {
        cap
    }
}

/// 一根在某个终点上的两级 cap,口径与 [`cap_nodes`] 的单起点分组完全一致:
/// 先按分数降序(稳定排序,同分保持发射顺序),再按词面去重并合并模糊组,
/// 最后按该起点的上限截断。事件开启时走 [`cap_nodes`] 原路径,这里不产生事件。
fn cap_root_nodes(mut list: Vec<Node>, start: usize, whole_end: bool) -> Arc<[Arc<Node>]> {
    list.sort_by(|a, b| b.score().total_cmp(&a.score()));
    let limit = if whole_end && start == 0 {
        NODE_CAP_WHOLE
    } else if list.iter().any(|node| node.abbrev_multi) {
        NODE_CAP_ABBREV
    } else {
        NODE_CAP
    };
    let mut at: HashMap<Arc<str>, usize> = HashMap::new();
    let mut kept: Vec<Node> = Vec::new();
    for node in list {
        if let Some(&index) = at.get(&node.word) {
            // 用户词盖过了同一个词的模糊读法:选中它仍算这个模糊组的一次使用。
            if kept[index].freq == 0 {
                kept[index].groups |= node.groups;
            }
            continue;
        }
        if kept.len() >= limit {
            // 已满也不能提前跳出:排在后面的同名词仍要把模糊组并进已选的那条。
            continue;
        }
        at.insert(Arc::clone(&node.word), kept.len());
        kept.push(node);
    }
    kept.into_iter().map(Arc::new).collect()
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

    /// 诊断:路径上的词数与词面字符数合计(O(词数),不分配)。
    fn path_words(&self) -> (u32, usize) {
        let mut words = 0u32;
        let mut chars = 0usize;
        let mut at = self.link.as_ref();
        while let Some(link) = at {
            words = words.saturating_add(1);
            chars = chars.saturating_add(link.node.chars);
            at = link.prev.as_ref();
        }
        (words, chars)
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Variant {
    /// 整串能全拼读完:简拼单元的代价与手误单元的额外代价随之变化。
    complete: bool,
    /// 手误通道开着(快捷触发键时关闭)。
    typos: bool,
    contextual_typos: bool,
}

impl Variant {
    /// 变体只剩整串级的读法标志:每词上限改由 local_ok 按词长判定,整串字节数不再
    /// 进键,所以第 31 个字节不会再换整图。LONG_INPUT_BYTES 仍供 build 侧诊断使用。
    fn of(raw: &str, quick_trigger: bool, complete: bool) -> Self {
        Self {
            complete,
            typos: !quick_trigger,
            contextual_typos: channel::contextual_typos(raw),
        }
    }
}

/// 一个终点位置的列:以它为终点的词节点,以及接上这些节点的束。
///
/// `tails` 按四字历史、左文后缀与上一词去重;`tail_of` 是每条尾历史到 `tails` 的
/// 下标。批量字符评分用的状态闭包在 [`column_plan::ColumnPlan`] 里。
///
/// `origins`/`state_ids` 是 22a 诊断元数据:与 `beam` 同序的扩展对,以及每条状态
/// 在本帧事件缓冲里的 `state_id`。事件作用域未打开时两者都是空 Vec,不分配;
/// 它们只被只读事件构造读取,绝不参与束选择或排序。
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
    /// 诊断:与 `beam` 同序的扩展对;关闭事件作用域时为空。
    origins: Vec<Pair>,
    /// 诊断:与 `beam` 同序的本帧 `state_id`;关闭事件作用域时为空。
    state_ids: Vec<u32>,
    /// 输入代际戳:源列代际 + 隔音符直通代际 + 束宽。22d 复用的第一道闸。
    stamp: ColumnStamp,
    /// 本列代际:每次重建都换新号,下游列戳据此判断源列是否还是同一份。
    generation: u64,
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
            origins: Vec::new(),
            state_ids: Vec::new(),
            stamp: ColumnStamp::default(),
            generation: 0,
        }
    }

    /// 位置 0:只有一条空路径。没有源列,代际戳为空。
    fn start(context: &str, gram: Option<&Gram>) -> Self {
        let mut column = Self::new(Vec::new(), vec![State::start()], context, gram);
        column.stamp = ColumnStamp::default();
        column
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
/// `build_column_traced` 的无追踪入口:测试与旧调用点保持原签名。
#[cfg(test)]
fn build_column(
    end: usize,
    nodes: Vec<Arc<Node>>,
    columns: &[Column],
    input: &Input<'_>,
    width: usize,
    final_column: bool,
    scratch: &mut BeamScratch,
) -> Column {
    build_column_traced(
        end,
        nodes,
        columns,
        input,
        width,
        final_column,
        scratch,
        &mut None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_column_traced(
    end: usize,
    nodes: Vec<Arc<Node>>,
    columns: &[Column],
    input: &Input<'_>,
    width: usize,
    final_column: bool,
    scratch: &mut BeamScratch,
    trace: &mut Option<&mut trace::Tracer>,
) -> Column {
    let (raw, context) = (input.raw, input.context);
    if end == 0 {
        let mut column = Column::start(context, input.language.0);
        emit_initial_column(&mut column, trace);
        return column;
    }
    scratch.next.clear();
    // 隔音符不占音节:让上一位置的状态直接越过它,词与词才能在 `'` 两侧相接。
    let pass = (raw.as_bytes()[end - 1] == b'\'').then(|| &columns[end - 1]);
    // 22d 列戳:源列代际 + 隔音符直通代际 + 束宽。源列此刻都已定稿(重建总是从
    // 首个不一致处截断),所以戳相同就说明这一列的输入与上一轮逐项相同。
    let stamp = ColumnStamp::of(end, &nodes, columns, raw, width);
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
    let selection = select_beam(
        end,
        &mut scratch.next,
        input.language,
        right,
        &nodes,
        columns,
        pass,
        width,
        final_column,
        nodes.len(),
        trace,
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
            beam: selection.beam,
            tails: Vec::new(),
            tail_of: Vec::new(),
            plan: None,
            origins: selection.origins,
            state_ids: selection.state_ids,
            stamp,
            generation: 0,
        }
    } else {
        let mut column = Column::new(nodes, selection.beam, context, input.language.0);
        column.origins = selection.origins;
        column.state_ids = selection.state_ids;
        column.stamp = stamp;
        column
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
    /// 诊断:与 `kept` 同序的扩展对。关闭事件作用域时为空,不多分配。
    origins: Vec<Pair>,
    /// 诊断:是否记录 `origins`。
    tracing: bool,
}

impl<'a> BeamGroups<'a> {
    fn new(width: usize, tracing: bool) -> Self {
        Self {
            groups: HashMap::with_capacity(width),
            kept: Vec::with_capacity(2 * width),
            primary: Vec::with_capacity(2 * width),
            origins: if tracing {
                Vec::with_capacity(2 * width)
            } else {
                Vec::new()
            },
            tracing,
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
            origins,
            tracing,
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
                if *tracing {
                    origins.push(*pair);
                }
            } else if view.trusted()
                && !indices
                    .iter()
                    .any(|&index| index != usize::MAX && kept[index].trusted)
            {
                kept[indices[2]] = materializer.state(pair);
                if *tracing {
                    origins[indices[2]] = *pair;
                }
            }
        } else if groups.len() < max_groups {
            groups.insert(key, [kept.len(), usize::MAX, usize::MAX]);
            kept.push(materializer.state(pair));
            primary.push(true);
            if *tracing {
                origins.push(*pair);
            }
        }
    }

    /// 先保留每个文本的主候选,再按原有上限截断同文备选。
    ///
    /// 返回值第三项是诊断用的扩展对:关闭事件作用域时为空,并且走原来的原地
    /// 截断,不产生任何额外分配。
    fn finish(self, limit: usize) -> (Vec<State>, usize, Vec<Pair>) {
        let groups = self.groups.len();
        let Self {
            kept,
            primary,
            origins,
            ..
        } = self;
        let mut kept = kept;
        let mut origins = origins;
        if kept.len() > limit {
            let mut extra = limit.saturating_sub(groups);
            let mut at = 0;
            if origins.is_empty() {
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
            } else {
                let mut kept_out = Vec::with_capacity(kept.len());
                let mut origins_out = Vec::with_capacity(origins.len());
                for (state, origin) in kept.into_iter().zip(origins) {
                    let is_primary = primary[at];
                    at += 1;
                    if is_primary || extra > 0 {
                        if !is_primary {
                            extra -= 1;
                        }
                        kept_out.push(state);
                        origins_out.push(origin);
                    }
                }
                kept = kept_out;
                origins = origins_out;
            }
        }
        (kept, groups, origins)
    }
}

/// 按 `View` 去重,只在保留或替换时构造完整状态。
#[cfg(test)]
fn distinct_beam_pairs(
    sorted: &[Pair],
    width: usize,
    materializer: &Materializer<'_>,
) -> (Vec<State>, usize) {
    let (beam, distinct, _) = distinct_beam_pairs_traced(sorted, width, materializer, false);
    (beam, distinct)
}

/// `distinct_beam_pairs` 的诊断版本:额外返回与束同序的扩展对。
fn distinct_beam_pairs_traced(
    sorted: &[Pair],
    width: usize,
    materializer: &Materializer<'_>,
    tracing: bool,
) -> (Vec<State>, usize, Vec<Pair>) {
    let mut beam = BeamGroups::new(width, tracing);
    for pair in sorted {
        let view = materializer.view(pair);
        beam.push(view.text_key(), view, pair, materializer, width);
    }
    beam.finish(2 * width)
}

/// 一列束的选择结果。诊断字段只在事件作用域打开时填入,关闭时为空。
struct BeamSelection {
    beam: Vec<State>,
    /// 与 `beam` 同序的扩展对。
    origins: Vec<Pair>,
    /// 与 `beam` 同序的本帧 `state_id`;0 表示本帧不可用。
    state_ids: Vec<u32>,
}

/// 父链回溯上限:正常路径远短于此,只用于防御损坏的扩展对。
const MAX_CHAIN: usize = 64;

/// 按分数取前 `width` 条不同文本的束。只把分数最高的一截排序:截断不够时加倍再取。
// 参数都是本列冻结的输入,合并成结构体只会把调用点的来源藏起来。
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn top_beam<'a>(
    end: usize,
    next: &mut [Pair],
    language: Language<'a>,
    right: Option<&'a str>,
    nodes: &'a [Arc<Node>],
    columns: &'a [Column],
    pass: Option<&'a Column>,
    width: usize,
    last: bool,
    node_count: usize,
    trace: &mut Option<&mut trace::Tracer>,
) -> Vec<State> {
    select_beam(
        end, next, language, right, nodes, columns, pass, width, last, node_count, trace,
    )
    .beam
}

/// `top_beam` 的实现:束选择逐位不变,只在事件作用域打开时附带只读诊断元数据。
#[allow(clippy::too_many_arguments)]
fn select_beam<'a>(
    end: usize,
    next: &mut [Pair],
    language: Language<'a>,
    right: Option<&'a str>,
    nodes: &'a [Arc<Node>],
    columns: &'a [Column],
    pass: Option<&'a Column>,
    width: usize,
    last: bool,
    node_count: usize,
    trace: &mut Option<&mut trace::Tracer>,
) -> BeamSelection {
    let expansions = next.len();
    // 零成本硬门:作用域未打开时下面所有诊断分支都不进入。
    let tracing = build::trace_events_open(trace);
    if let Some(tracer) = trace.as_deref_mut() {
        tracer.wire_stage(trace::EventKind::Column);
    }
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
    let mut considered;
    let (mut beam, distinct, mut origins) = loop {
        let head = if k < next.len() {
            next.select_nth_unstable_by(k, by_score);
            &mut next[..k]
        } else {
            &mut next[..]
        };
        head.sort_by(by_score);
        perf::sort();
        considered = k;
        let (beam, distinct, origins) =
            distinct_beam_pairs_traced(head, width, &materializer, tracing);
        if distinct == width || k == next.len() {
            break (beam, distinct, origins);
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
    let mut reserve_slots: Vec<Option<u16>> = if tracing {
        vec![None; beam.len()]
    } else {
        Vec::new()
    };
    let mut addition_pairs: Vec<Pair> = Vec::new();
    let mut addition_slots: Vec<Option<u16>> = Vec::new();
    let mut final_distinct = distinct;
    if let Some(max_chars) = max_chars {
        let mut present = 0usize;
        {
            let mut seen: HashSet<&str> = HashSet::with_capacity(beam.len());
            for state in &beam {
                if !state.corrected && state.chars == max_chars && seen.insert(state.text.as_str())
                {
                    present += 1;
                }
            }
        }
        // 正常输入:目标层已经拿够保底名额,结果与标准满额选择逐位一致。
        if reserve > 0 && present < reserve {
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
            let mut existing: HashSet<String> =
                beam.iter().map(|state| state.text.clone()).collect();
            let mut additions: Vec<State> = Vec::with_capacity(need);
            for pair in &candidates {
                if additions.len() >= need {
                    break;
                }
                let state = materializer.state(pair);
                if existing.insert(state.text.clone()) {
                    if tracing {
                        addition_pairs.push(*pair);
                        addition_slots
                            .push(Some(u16::try_from(additions.len()).unwrap_or(u16::MAX)));
                    }
                    additions.push(state);
                }
            }
            if !additions.is_empty() {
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
                if tracing {
                    // 与 `beam.retain` 同一条谓词,保持元数据逐项对齐。
                    let mut at = 0usize;
                    origins.retain(|_| {
                        let keep = !remove_texts.contains(beam[at].text.as_str());
                        at += 1;
                        keep
                    });
                    let mut at = 0usize;
                    reserve_slots.retain(|_| {
                        let keep = !remove_texts.contains(beam[at].text.as_str());
                        at += 1;
                        keep
                    });
                }
                beam.retain(|state| !remove_texts.contains(state.text.as_str()));
                beam.extend(additions);
                if tracing {
                    origins.extend(addition_pairs);
                    reserve_slots.extend(addition_slots);
                    // 稳定排序:与 `beam.sort_by` 逐位相同,同时让诊断元数据保持对齐。
                    let mut order: Vec<usize> = (0..beam.len()).collect();
                    order.sort_by(|&a, &b| beam[b].score.total_cmp(&beam[a].score));
                    beam = order.iter().map(|&index| beam[index].clone()).collect();
                    origins = order.iter().map(|&index| origins[index]).collect();
                    reserve_slots = order.iter().map(|&index| reserve_slots[index]).collect();
                } else {
                    // 下游假设束按分数降序;稳定排序保留第一步入束顺序作为同分次序。
                    beam.sort_by(|a, b| b.score.total_cmp(&a.score));
                }
                perf::sort();
                final_distinct = distinct.saturating_sub(removed) + added;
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
                    if tracing {
                        let mut at = 0usize;
                        origins.retain(|_| {
                            let keep = keep[at];
                            at += 1;
                            keep
                        });
                        let mut at = 0usize;
                        reserve_slots.retain(|_| {
                            let keep = keep[at];
                            at += 1;
                            keep
                        });
                    }
                    beam = beam
                        .into_iter()
                        .zip(keep)
                        .filter_map(|(state, keep)| keep.then_some(state))
                        .collect();
                }
            }
        }
    }
    perf::column(last, node_count, expansions, final_distinct, beam.len());
    let state_ids = if tracing {
        emit_column_events(
            end,
            width,
            &beam,
            &origins,
            &reserve_slots,
            considered,
            next,
            &materializer,
            columns,
            trace,
        )
    } else {
        Vec::new()
    };
    BeamSelection {
        beam,
        origins,
        state_ids,
    }
}

/// 一列状态在本帧的只读事件。`before`/`after` 是同一份父链(老的在前):
/// 入束时链完整,被束淘汰时 `after` 为空(链在该状态处断开)。等价重组的
/// 被淘汰状态用 `representative`/`ancestors` 保留代表与祖先映射。
#[allow(clippy::too_many_arguments)]
fn emit_column_events(
    end: usize,
    width: usize,
    beam: &[State],
    origins: &[Pair],
    reserve_slots: &[Option<u16>],
    considered: usize,
    next: &[Pair],
    materializer: &Materializer<'_>,
    columns: &[Column],
    trace: &mut Option<&mut trace::Tracer>,
) -> Vec<u32> {
    let mut state_ids = Vec::new();
    let Some(tracer) = trace.as_deref_mut() else {
        return state_ids;
    };
    if !tracer
        .event_buffer()
        .is_some_and(|buffer| !buffer.is_closed())
    {
        return state_ids;
    }
    tracer.wire_stage(trace::EventKind::Column);
    state_ids.reserve(beam.len());
    let cutoff_bits = beam
        .iter()
        .map(|state| state.score)
        .min_by(|a, b| a.total_cmp(b))
        .map(f64::to_bits);
    let width_bits = u16::try_from(width).unwrap_or(u16::MAX);
    let mut kept_pairs: HashSet<(u64, u32, u32)> = HashSet::with_capacity(beam.len());
    let mut chains: Vec<Vec<u32>> = Vec::with_capacity(beam.len());
    let mut chain_ok: Vec<bool> = Vec::with_capacity(beam.len());
    // 先发入束状态:父链只引用更早的列,顺序天然可解析。
    for (index, state) in beam.iter().enumerate() {
        let origin = origins.get(index).copied();
        let (before, chain_complete) = match origin {
            Some(pair) => parent_chain(columns, materializer.nodes, pair, end, MAX_CHAIN),
            None => (Vec::new(), true),
        };
        if let Some(pair) = origin {
            kept_pairs.insert((pair.score.to_bits(), pair.node, pair.state));
        }
        let node = origin.and_then(|pair| {
            (pair.node != PASSTHROUGH).then(|| materializer.nodes.get(pair.node as usize))
        });
        let node = node.flatten();
        let (words, _) = state.path_words();
        let raw_start = node.map_or(end.saturating_sub(1), |node| node.start);
        let syllable = node.map_or(state.text.as_str(), |node| node.reading.keys.as_str());
        let source = node.map_or(trace::EventSource::Literal, |node| node_source(node));
        let reserve_slot = reserve_slots.get(index).copied().flatten();
        let detail = match reserve_slot {
            Some(slot) => format!(
                "state kept via reserve slot {slot} at beam rank {} (width {width})",
                index + 1
            ),
            None => format!(
                "state kept at beam rank {} of {} (width {width})",
                index + 1,
                beam.len()
            ),
        };
        let id = column_event(
            tracer,
            end,
            width_bits,
            raw_start,
            end,
            syllable,
            source,
            state.score,
            u32::try_from(index).unwrap_or(u32::MAX),
            words,
            gain_breakdown(state),
            cutoff_bits,
            reserve_slot,
            &before,
            &before,
            None,
            &[],
            if chain_complete {
                trace::EventValue::Observed
            } else {
                trace::EventValue::Unavailable
            },
            true,
            None,
            &detail,
        );
        state_ids.push(id);
        chains.push(before);
        chain_ok.push(chain_complete);
    }
    // 再发被束淘汰/等价合并的候选:它们不再进入束,但淘汰位置与拒因必须可读。
    let mut order = u32::try_from(beam.len()).unwrap_or(u32::MAX);
    for pair in next.iter().take(considered) {
        if kept_pairs.contains(&(pair.score.to_bits(), pair.node, pair.state)) {
            continue;
        }
        let view = materializer.view(pair);
        let rep_index = beam
            .iter()
            .position(|state| view_text_eq(&view, &state.text));
        let (before, chain_complete) =
            parent_chain(columns, materializer.nodes, *pair, end, MAX_CHAIN);
        let (words, word_chars) = view.base.path_words();
        let (words, word_chars) = match view.node {
            Some(node) => (
                words.saturating_add(1),
                word_chars.saturating_add(node.chars),
            ),
            None => (words, word_chars),
        };
        let delta = match view.node {
            Some(node) => {
                let previous = &materializer.columns[node.start];
                let tail = &previous.tails[previous.tail_of[pair.state as usize]];
                materializer.language.gain(
                    tail,
                    &node.word,
                    node.chars,
                    node.lexical,
                    materializer.right,
                    materializer.final_column,
                )
            }
            None => Gain::default(),
        };
        let drop = view.node.map_or(0.0, |node| view.base.unlearned(node));
        let gains = gain_parts(
            view.base.language.add(delta),
            view.base.personal + view.node.map_or(0.0, |node| node.personal) - drop,
            view.base.channel + view.node.map_or(0.0, |node| node.channel),
            word_chars,
        );
        let raw_start = view.node.map_or(end.saturating_sub(1), |node| node.start);
        let syllable = view
            .node
            .map_or(view.base.text.as_str(), |node| node.reading.keys.as_str());
        let source = view
            .node
            .map_or(trace::EventSource::Literal, |node| node_source(node));
        let (reject, representative, ancestors, detail) = match rep_index {
            Some(index) => (
                trace::EventReason::MergedEquivalent,
                Some(state_ids[index]),
                chains.get(index).cloned().unwrap_or_default(),
                format!(
                    "equivalent text merged into kept state {:?} (rank {})",
                    state_ids[index],
                    index + 1
                ),
            ),
            None => (
                trace::EventReason::BeamCap,
                None,
                Vec::new(),
                format!(
                    "state rejected by the beam cut (beam {} of width {width})",
                    beam.len()
                ),
            ),
        };
        let reconstructed = if chain_complete
            && rep_index.is_none_or(|index| chain_ok.get(index).copied().unwrap_or(false))
        {
            trace::EventValue::Observed
        } else {
            trace::EventValue::Unavailable
        };

        let _ = column_event(
            tracer,
            end,
            width_bits,
            raw_start,
            end,
            syllable,
            source,
            pair.score,
            order,
            words,
            gains,
            cutoff_bits,
            None,
            &before,
            &[],
            representative,
            &ancestors,
            reconstructed,
            false,
            Some(reject),
            &detail,
        );
        order = order.saturating_add(1);
    }
    state_ids
}

/// 位置 0 的初始状态事件。本帧所有父链都从这里开始:事件作用域打开时每个
/// decode 重新发一次,并把 `state_id` 存进列里供子列引用。
fn emit_initial_column(column: &mut Column, trace: &mut Option<&mut trace::Tracer>) {
    column.origins.clear();
    column.state_ids.clear();
    let Some(tracer) = trace.as_deref_mut() else {
        return;
    };
    tracer.wire_stage(trace::EventKind::Column);
    if !tracer
        .event_buffer()
        .is_some_and(|buffer| !buffer.is_closed())
    {
        return;
    }
    let state = column.beam.first();
    let score = state.map_or(0.0, |state| state.score);
    let gains = state.map_or_else(trace::GainBreakdown::default, gain_breakdown);
    let id = column_event(
        tracer,
        0,
        u16::try_from(BEAM).unwrap_or(u16::MAX),
        0,
        0,
        "",
        trace::EventSource::Literal,
        score,
        0,
        0,
        gains,
        state.map(|state| state.score.to_bits()),
        None,
        &[],
        &[],
        None,
        &[],
        trace::EventValue::Observed,
        true,
        None,
        "initial column state at the input start",
    );
    column.state_ids.push(id);
}

/// 一条只读列/束事件;返回本帧 `state_id`(缓冲关闭时为 0)。
#[allow(clippy::too_many_arguments)]
fn column_event(
    tracer: &mut trace::Tracer,
    end: usize,
    width: u16,
    raw_start: usize,
    raw_end: usize,
    syllable: &str,
    source: trace::EventSource,
    score: f64,
    order: u32,
    words: u32,
    gains: trace::GainBreakdown,
    cutoff_bits: Option<u64>,
    reserve_slot: Option<u16>,
    before: &[u32],
    after: &[u32],
    representative: Option<u32>,
    ancestors: &[u32],
    reconstructed: trace::EventValue,
    kept: bool,
    reject: Option<trace::EventReason>,
    detail: &str,
) -> u32 {
    if !tracer
        .event_buffer()
        .is_some_and(|buffer| !buffer.is_closed())
    {
        return 0;
    }
    let parent_id = before.last().copied().unwrap_or(0);
    tracer
        .lazy_column(|frame| {
            let mut key = trace::EventStateKey::new(frame, raw_start, raw_end, syllable);
            key.consume_end = raw_end;
            key.word = words;
            key.parent = words.saturating_sub(1);
            key.parent_id = parent_id;
            key.source = source;
            key.variant = 0;
            key.score_bits = score.to_bits();
            key.order = order;
            trace::ColumnBeamEvent {
                key,
                end,
                beam_width: width,
                before: before.to_vec(),
                after: after.to_vec(),
                representative,
                ancestors: ancestors.to_vec(),
                gains,
                gains_value: trace::EventValue::Observed,
                score_value: trace::EventValue::Observed,
                reconstructed,
                cutoff_bits,
                reserve_slot,
                kept,
                reject,
                detail: detail.to_string(),
            }
        })
        .unwrap_or(0)
}

/// 诊断:沿扩展对回溯同一帧内的 `state_id` 父链(老的在前)。
///
/// 返回父链与是否完整。被复用的旧列没有本帧身份时不猜测、不补位,完整位为假。
fn parent_chain(
    columns: &[Column],
    nodes: &[Arc<Node>],
    origin: Pair,
    end: usize,
    limit: usize,
) -> (Vec<u32>, bool) {
    let mut chain = Vec::new();
    let mut complete = true;
    let mut current = Some(origin);
    let mut current_end = end;
    while let Some(pair) = current {
        if chain.len() >= limit {
            complete = false;
            break;
        }
        let (source, index, next_end) = if pair.node == PASSTHROUGH {
            match current_end
                .checked_sub(1)
                .and_then(|previous| columns.get(previous))
            {
                Some(column) => (column, pair.state as usize, current_end - 1),
                None => {
                    complete = false;
                    break;
                }
            }
        } else {
            let Some(node) = nodes.get(pair.node as usize) else {
                complete = false;
                break;
            };
            match columns.get(node.start) {
                Some(column) => (column, pair.state as usize, node.start),
                None => {
                    complete = false;
                    break;
                }
            }
        };
        let Some(&id) = source.state_ids.get(index) else {
            complete = false;
            break;
        };
        if id == 0 {
            complete = false;
            break;
        }
        chain.push(id);
        current = source.origins.get(index).copied();
        current_end = next_end;
    }
    chain.reverse();
    (chain, complete)
}

/// 诊断:候选视图的文本与已入束文本是否逐字节相同(不分配拼接串)。
fn view_text_eq(view: &View<'_>, text: &str) -> bool {
    match view.node {
        None => view.base.text == text,
        Some(node) => {
            let base = view.base.text.as_str();
            text.len() == base.len() + node.word.len()
                && text.starts_with(base)
                && text[base.len()..] == *node.word
        }
    }
}

/// 词节点的读法来源。
fn node_source(node: &Node) -> trace::EventSource {
    if node.corrected {
        trace::EventSource::Typo
    } else if node.edits > 0 {
        trace::EventSource::Fuzzy
    } else if node.abbrev_multi {
        trace::EventSource::Abbreviation
    } else {
        trace::EventSource::Literal
    }
}

/// 一条路径状态的增益分项:与 `State::score` 的可加成分一一对应。
///
/// `word` 是词条先验净贡献,`transition` 是搭配/词对,`language` 是字符与边界,
/// `channel` 是读法代价(负号),`personal` 是个人记忆,`bonus` 是整词覆盖修正。
/// `fuzzy_relief` 已经并进 `channel`(代价已减),`completion` 不参与束内评分。
fn gain_breakdown(state: &State) -> trace::GainBreakdown {
    let (_, word_chars) = state.path_words();
    gain_parts(state.language, state.personal, state.channel, word_chars)
}

/// 由可加成分组装增益分项。
fn gain_parts(gain: Gain, personal: f64, channel: f64, word_chars: usize) -> trace::GainBreakdown {
    trace::GainBreakdown {
        word: 0.5 * gain.lexical,
        transition: 0.65 * gain.left_gram + 0.35 * (gain.word_pair + gain.virtual_delta),
        language: 0.65 * gain.chars + 1.95 * word_chars as f64 + gain.boundary,
        fuzzy_relief: 0.0,
        channel: -channel,
        completion: 0.0,
        personal,
        bonus: gain.full_cover,
    }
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
    /// 上一轮各起点 root 的真实读取依赖与根级切片。与 `variant` 同寿命,
    /// 所以只在本变体里复用。
    roots: RootCache,
    /// 列代际发号器:每次重建内部列都换新号,列戳据此判断源列是否还是同一份。
    next_generation: u64,
    /// 测试用:命中了多少次末列快照。
    #[cfg(test)]
    last_cache_hits: u64,
    /// 测试用:上次截断后逐节点验证通过、沿用旧列的次数。
    #[cfg(test)]
    verified_columns: u64,
    /// 测试用:整根跳过的根数(切片命中)。
    #[cfg(test)]
    sliced_reused_roots: u64,
    /// 测试用:整根重跑的根数(脏根)。
    #[cfg(test)]
    sliced_ran_roots: u64,
    /// 测试用:预算耗尽、按 `first_end = 0` 整根重跑的根数。
    #[cfg(test)]
    sliced_cut_roots: u64,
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
            next_generation: 0,
            #[cfg(test)]
            last_cache_hits: 0,
            #[cfg(test)]
            verified_columns: 0,
            #[cfg(test)]
            sliced_reused_roots: 0,
            #[cfg(test)]
            sliced_ran_roots: 0,
            #[cfg(test)]
            sliced_cut_roots: 0,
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

    #[test]
    fn frontier_repeats_only_touch_abbreviated_local_nodes() {
        let make = |word: &str| {
            let mut n = test_node(0, word, word.chars().count(), false, -14.);
            n.trusted = true;
            Arc::get_mut(&mut n.reading).unwrap().fully_spelled = false;
            Arc::new(n)
        };
        let root = make("花园");
        let mut full = make("花园");
        Arc::get_mut(&mut Arc::get_mut(&mut full).unwrap().reading)
            .unwrap()
            .fully_spelled = true;
        let mut local = vec![root.clone(), full, make("花"), make("园花")];
        frontier::apply_repeats(&mut local, "花园，花园");
        assert_eq!(root.lexical, -14.);
        assert_eq!(local[0].lexical, -4.);
        assert!(local[1..].iter().all(|n| n.lexical == -14.));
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
            origins: Vec::new(),
            state_ids: Vec::new(),
            stamp: ColumnStamp::default(),
            generation: 0,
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
            0,
            &mut pairs,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
            &mut None,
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
            0,
            &mut pairs,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
            &mut None,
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
            0,
            &mut fast,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
            &mut None,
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
            0,
            &mut fast,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
            &mut None,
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

    // ------------------------------------------------------------------
    // 22d:根级切片与脏列闭包
    // ------------------------------------------------------------------

    /// 整表根级计数:整根跳过、整根重跑、截断重跑的字节。
    fn slice_census(engine: &Engine) -> (u64, u64, u64) {
        engine
            .charts
            .charts
            .iter()
            .fold((0, 0, 0), |(reused, ran, cut), chart| {
                (
                    reused + chart.sliced_reused_roots,
                    ran + chart.sliced_ran_roots,
                    cut + chart.sliced_cut_roots,
                )
            })
    }

    /// 与「同一最终输入 + 同一上文」的冷引擎逐位比对。
    fn cold_with_context(
        dict: &Arc<Dictionary>,
        gram: Option<&Arc<Gram>>,
        context: &str,
        mask: Option<&[&str]>,
        raw: &str,
    ) -> Engine {
        let mut engine = Engine::new(Arc::clone(dict), crate::Config::default());
        if let Some(gram) = gram {
            engine = engine.with_gram(Arc::clone(gram));
        }
        engine.set_learning(false);
        engine.set_context(context);
        if let Some(words) = mask {
            engine.set_word_mask(words.iter().copied());
        }
        for ch in raw.chars() {
            assert!(engine.process(crate::Key::Letter(ch)).is_empty());
        }
        engine
    }

    fn assert_matches_cold(
        engine: &Engine,
        dict: &Arc<Dictionary>,
        gram: Option<&Arc<Gram>>,
        mask: Option<&[&str]>,
        label: &str,
    ) {
        let raw = composition_raw(engine);
        let context = engine.context().to_string();
        let cold = cold_with_context(dict, gram, &context, mask, &raw);
        assert_eq!(
            last_cache_digest(engine),
            last_cache_digest(&cold),
            "{label}: raw={raw:?} context={context:?}"
        );
    }

    /// 关闭复用全冷对比:逐键都走切片路径,每一步都必须与清空前缀图的冷算逐位一致。
    #[test]
    fn root_slices_match_a_cold_decode_on_every_key() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        let mut reused = 0u64;
        for ch in "nihaoshijienihaoshijie".chars() {
            let before = slice_census(&warm).0;
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            reused += slice_census(&warm).0 - before;
            assert_matches_cold(&warm, &dict, None, None, "逐键");
        }
        assert!(reused > 0, "切片路径一次都没有整根跳过");
    }

    /// 退格快照命中后分叉:命中刚打过的末列快照后继续往新方向打,切片与列都必须
    /// 与新方向的冷算逐位一致。
    #[test]
    fn root_slices_survive_a_backspace_snapshot_then_branch() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let hits = last_cache_hits(&warm);
        for _ in 0..3 {
            assert!(warm.process(crate::Key::Backspace).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "退格");
        }
        assert!(last_cache_hits(&warm) > hits, "退格没有命中末列快照");
        // 从更短的前缀往新方向打:前一次是快照命中,根切片必须还能继续用。
        for ch in "ma".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "分叉");
        }
        assert!(slice_census(&warm).0 > 0);
    }

    /// 滚窗:输入越过 30 字节长串窗口后继续增删,列与切片都要与冷算逐位一致。
    #[test]
    fn root_slices_cross_the_long_input_window() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        let long = "nihaoshijienihaoshijienihaoshijie";
        assert!(long.len() > 30);
        for ch in long.chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "长串");
        }
        for key in [
            crate::Key::Backspace,
            crate::Key::Backspace,
            crate::Key::Letter('n'),
            crate::Key::Backspace,
            crate::Key::Letter('i'),
        ] {
            assert!(warm.process(key).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "长串退格");
        }
    }

    /// 段中改字:光标移到串中删字/插字,整串不再是简单增量,结果仍与冷算逐位一致。
    #[test]
    fn root_slices_rebuild_after_a_mid_string_edit() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        for key in [
            crate::Key::Left,
            crate::Key::Left,
            crate::Key::Delete,
            crate::Key::Left,
            crate::Key::Letter('a'),
        ] {
            assert!(warm.process(key).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "段中改字");
        }
    }

    /// 右文切换:末列依赖右文,内部列与切片不得把上一次的右文带进来。
    #[test]
    fn root_slices_follow_right_context_switches() {
        use crate::{ContextSide, SurroundingContext};
        let dict = truncated_chart_dict();
        let (gram, dir) = last_cache_gram();
        let mut warm =
            Engine::new(Arc::clone(&dict), crate::Config::default()).with_gram(Arc::clone(&gram));
        warm.set_learning(false);
        warm.set_context("今天");
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let left = warm.context().to_string();
        let mut sequence = 1;
        for right in [Some("才"), Some("。"), Some("才"), Some("才好"), Some("才")] {
            warm.set_surrounding_context(SurroundingContext {
                left: ContextSide::Known(left.clone()),
                right: right.map_or(ContextSide::Unknown, |right| {
                    ContextSide::Known(right.to_string())
                }),
                epoch: 1,
                sequence,
                ..SurroundingContext::default()
            });
            sequence += 1;
            let raw = composition_raw(&warm);
            let fresh = last_cache_fresh(&dict, &gram, warm.surrounding_context(), &raw);
            assert_eq!(
                last_cache_digest(&warm),
                last_cache_digest(&fresh),
                "右文切换 right={right:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 掩码:屏蔽视图一变整份前缀图作废,切片不得沿用被屏蔽的节点。
    #[test]
    fn root_slices_respect_the_word_mask() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshi".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let mask = ["你", "你好"];
        warm.set_word_mask(mask);
        assert_matches_cold(&warm, &dict, None, Some(&mask), "掩码后");
        for ch in "jie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            assert_matches_cold(&warm, &dict, None, Some(&mask), "掩码中");
        }
        warm.clear_word_mask();
        assert_matches_cold(&warm, &dict, None, None, "解除掩码");
    }

    /// 长 ESC:清空组合后重新输入,旧切片不得被当成新输入的前缀。
    #[test]
    fn root_slices_survive_a_long_escape() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        assert!(warm.process(crate::Key::Esc).is_empty());
        assert!(composition_raw(&warm).is_empty());
        assert_matches_cold(&warm, &dict, None, None, "ESC 后清空");
        for ch in "shijienihao".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "长 ESC 后");
        }
    }

    /// COMMIT 版本变化:点选上屏会推进用户词库修订,下一次解码必须整体重来。
    #[test]
    fn root_slices_follow_a_commit_revision_bump() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshi".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let revision = warm.publication_revision();
        let mut picked = false;
        for slot in 0..warm.candidates_detailed().len() {
            let text = warm.candidates_detailed()[slot].text.clone();
            if warm.candidates_detailed()[slot].full {
                let events = warm.pick(slot);
                assert!(
                    events
                        .iter()
                        .any(|event| matches!(event, crate::Event::Commit(t) if *t == text))
                );
                picked = true;
                break;
            }
        }
        assert!(picked, "至少要有一条吃完输入的候选可上屏");
        assert!(warm.publication_revision() >= revision);
        assert_matches_cold(&warm, &dict, None, None, "上屏后");
        for ch in "shijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            assert_matches_cold(&warm, &dict, None, None, "上屏后继续");
        }
    }

    /// 截断微图:真实资产上必然爆预算的长串。截断根整根重跑(不复用部分 DFS),
    /// 结果仍与冷算逐位一致,而且不需要第二遍整图重枚举。
    #[test]
    fn root_slices_rerun_truncated_roots_without_a_second_pass() {
        let Some((dict, gram)) = crate::phase0_tests::common::real_assets() else {
            return;
        };
        let raw = "zhuangshuangchuang";
        let mut warm =
            Engine::new(Arc::clone(&dict), crate::Config::default()).with_gram(Arc::clone(&gram));
        warm.set_learning(false);
        for ch in raw.chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let (_, ran, cut) = slice_census(&warm);
        assert!(cut > 0, "这条串没有触发访问预算截断");
        assert!(ran > 0);
        assert_matches_cold(&warm, &dict, Some(&gram), None, "截断串");
        // 退一格再补回来:截断根下键整根重跑,仍然与冷算逐位一致。
        assert!(warm.process(crate::Key::Backspace).is_empty());
        assert_matches_cold(&warm, &dict, Some(&gram), None, "截断后退格");
        assert!(warm.process(crate::Key::Letter('g')).is_empty());
        assert_matches_cold(&warm, &dict, Some(&gram), None, "截断后补回");
    }

    /// 内存上限驱逐:超预算的根整根不驻留,下一次解码仍然与冷算逐位一致。
    #[test]
    fn root_slice_budget_evicts_whole_roots() {
        let dict = truncated_chart_dict();
        let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default());
        warm.set_learning(false);
        for ch in "nihaoshijie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let chart = chart_for_mut(&mut warm, "nihaoshijie");
        let full = chart.roots.estimate_bytes();
        assert!(full > 0, "这一轮没有留下根切片");
        assert!(full <= ROOT_SLICE_BUDGET);
        let kept = chart
            .roots
            .slices
            .iter()
            .filter(|slice| slice.is_some())
            .count();
        chart.roots.trim(full / 2);
        let after = chart
            .roots
            .slices
            .iter()
            .filter(|slice| slice.is_some())
            .count();
        assert!(after < kept, "超预算后必须有整根被驱逐: {kept} -> {after}");
        assert!(chart.roots.estimate_bytes() <= full / 2);
        // 被驱逐的根没有切片,再打一个键按 missing_slice 重算,结果仍与冷算一致。
        assert!(warm.process(crate::Key::Letter('e')).is_empty());
        assert_matches_cold(&warm, &dict, None, None, "驱逐后");
    }

    /// 列戳:源列代际、隔音符直通代际与束宽任一变化都必须判为「不同源」。
    #[test]
    fn column_stamp_tracks_sources_and_width() {
        let nodes = vec![
            Arc::new(test_node(0, "你", 1, false, 1.0)),
            Arc::new(test_node(2, "好", 1, false, 2.0)),
        ];
        let columns = |generations: [u64; 3]| {
            let mut columns = vec![source_column(), source_column(), source_column()];
            for (column, generation) in columns.iter_mut().zip(generations) {
                column.generation = generation;
            }
            columns
        };
        let base = columns([7, 0, 9]);
        let stamp = ColumnStamp::of(4, &nodes, &base, "niha", BEAM);
        assert_eq!(stamp.ordered_sources, vec![(0, 7), (2, 9)]);
        assert_eq!(stamp.pass_gen, 0);
        assert_eq!(stamp.width, BEAM);
        assert_eq!(stamp, ColumnStamp::of(4, &nodes, &base, "niha", BEAM));
        // 源列重建换新代际:戳必须变。
        assert_ne!(
            stamp,
            ColumnStamp::of(4, &nodes, &columns([7, 0, 10]), "niha", BEAM)
        );
        // 束宽与直通源进戳。
        assert_ne!(
            stamp,
            ColumnStamp::of(4, &nodes, &base, "niha", FINAL_BEAM_WIDTH)
        );
        assert_eq!(
            ColumnStamp::of(3, &nodes, &base, "ni'", BEAM).pass_gen,
            9,
            "隔音符直通源取上一列代际"
        );
    }

    /// 根内两级 cap 与 `cap_nodes` 的单起点分组逐项一致(事件关闭时的等价口径)。
    #[test]
    fn per_root_cap_matches_the_shared_cap() {
        let list = || {
            let mut list = Vec::new();
            for index in 0..60 {
                list.push(test_node(
                    0,
                    &format!("词{index}"),
                    2,
                    index % 3 == 0,
                    100.0 - index as f64,
                ));
            }
            // 同一个词的模糊读法:必须在根内合并到先出现的那条。
            let mut duplicate = test_node(0, "词0", 2, true, 1.0);
            duplicate.groups = 0b10;
            list.push(duplicate);
            list
        };
        let expected: Vec<String> = cap_nodes(list(), false, NODE_CAP, 5, &mut None)
            .iter()
            .map(|node| node.word.to_string())
            .collect();
        let capped = cap_root_nodes(list(), 0, false);
        let got: Vec<String> = capped.iter().map(|node| node.word.to_string()).collect();
        assert_eq!(got, expected);
        assert_eq!(got.len(), NODE_CAP);
        assert_eq!(capped[0].groups, 0b10, "模糊组必须并进同词的首条");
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

    // ------------------------------------------------------------------
    // 22e:只减中间束(内部列 64、末列 300,状态总上限 2W)
    // ------------------------------------------------------------------

    /// 图表里各内部列(终点 1..)的束宽。
    fn column_widths(engine: &Engine, raw: &str) -> Vec<usize> {
        chart_for(engine, raw)
            .columns
            .iter()
            .skip(1)
            .map(|column| column.stamp.width)
            .collect()
    }

    /// 图表里末列的束宽:取自本次解码留下的末列快照。
    fn last_column_snapshot<'a>(engine: &'a Engine, raw: &str) -> &'a LastSnapshot {
        chart_for(engine, raw)
            .last_cache
            .iter()
            .find(|snapshot| snapshot.raw == raw)
            .expect("末列快照")
    }

    /// 逐键键入一条串的引擎:只给宽度相关测试用,不碰学习。
    fn typed_engine(dict: &Arc<Dictionary>, raw: &str) -> Engine {
        let mut engine = Engine::new(Arc::clone(dict), crate::Config::default());
        engine.set_learning(false);
        for ch in raw.chars() {
            assert!(engine.process(crate::Key::Letter(ch)).is_empty());
        }
        engine
    }

    /// 内部列与末列的宽度彻底分开:内部恒 64、末列恒 300,状态总上限仍是 2W。
    #[test]
    fn internal_and_final_beam_widths_are_separate() {
        assert_eq!(BEAM, 64, "22e 胜臂:内部列固定 64");
        assert_eq!(FINAL_BEAM_WIDTH, 300, "22e 不缩末列");
        assert!(BEAM < FINAL_BEAM_WIDTH);
        let dict = truncated_chart_dict();
        let engine = typed_engine(&dict, "nihaoshi");
        let widths = column_widths(&engine, "nihaoshi");
        assert!(!widths.is_empty());
        assert!(
            widths.iter().all(|width| *width == BEAM),
            "内部列宽度必须恒为 BEAM: {widths:?}"
        );
        let last = last_column_snapshot(&engine, "nihaoshi");
        assert_eq!(last.column.stamp.width, FINAL_BEAM_WIDTH);
        let chart = chart_for(&engine, "nihaoshi");
        assert!(
            chart.columns[1..]
                .iter()
                .all(|column| column.beam.len() <= 2 * BEAM)
        );
        assert!(last.column.beam.len() <= 2 * FINAL_BEAM_WIDTH);
    }

    /// 后缀只影响自己的列:追加/退格后旧列宽度不变,且与同一最终输入的全冷算逐位一致。
    #[test]
    fn internal_widths_are_stable_across_appends_and_match_a_cold_decode() {
        let dict = truncated_chart_dict();
        let mut warm = typed_engine(&dict, "nihaoshi");
        let before = column_widths(&warm, "nihaoshi");
        for ch in "jie".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
        }
        let after = column_widths(&warm, "nihaoshijie");
        assert_eq!(
            &after[..before.len()],
            &before[..],
            "旧列宽度不得因后续后缀改变"
        );
        assert!(after.iter().all(|width| *width == BEAM));
        let cold = cold_decode(&dict, "nihaoshijie");
        assert_eq!(
            after,
            column_widths(&cold, "nihaoshijie"),
            "热建与冷建逐列宽度一致"
        );
        assert_eq!(last_cache_digest(&warm), last_cache_digest(&cold));
        // 退格跨多列:每一步的宽度都必须等于同串全冷算(热图表后面可能还留着更长串的旧列)。
        for _ in 0..4 {
            assert!(warm.process(crate::Key::Backspace).is_empty());
            let raw = composition_raw(&warm);
            let cold = cold_decode(&dict, &raw);
            let warm_widths = column_widths(&warm, &raw);
            let cold_widths = column_widths(&cold, &raw);
            assert_eq!(
                &warm_widths[..cold_widths.len()],
                &cold_widths[..],
                "raw={raw:?}"
            );
            assert_eq!(last_cache_digest(&warm), last_cache_digest(&cold));
        }
    }

    /// 列戳里的宽度变化必须触发重建:只改 width 一位,该列及其后全部重算,结果不变。
    #[test]
    fn column_stamp_width_change_forces_a_rebuild() {
        let dict = truncated_chart_dict();
        let mut warm = typed_engine(&dict, "nihaoshijie");
        let end = 4;
        let width = chart_for(&warm, "nihaoshijie").columns[end].stamp.width;
        assert_eq!(width, BEAM);
        // 模拟「同一前缀换了宽度」:只动 width,其他字段保持。
        chart_for_mut(&mut warm, "nihaoshijie").columns[end]
            .stamp
            .width = FINAL_BEAM_WIDTH;
        force_truncated(&mut warm);
        let before = verified_columns(&warm);
        assert!(warm.process(crate::Key::Backspace).is_empty());
        assert_eq!(
            verified_columns(&warm) - before,
            end as u64 - 1,
            "宽度变化之前的列可以沿用,该列及其后必须重建"
        );
        let raw = composition_raw(&warm);
        let cold = cold_decode(&dict, &raw);
        assert_eq!(
            chart_for(&warm, &raw).columns[end].stamp.width,
            BEAM,
            "重建后的列必须换回 64"
        );
        assert_eq!(column_widths(&warm, &raw), column_widths(&cold, &raw));
        assert_eq!(last_cache_digest(&warm), last_cache_digest(&cold));
    }

    /// 真实资产:内部列恒 64、末列恒 300,热建与冷建逐位一致。
    #[test]
    fn internal_beam_width_holds_on_real_inputs() {
        let Some((dict, gram)) = crate::phase0_tests::common::real_assets() else {
            return;
        };
        for raw in ["nihaoshijie", "nhsj"] {
            let mut warm = Engine::new(Arc::clone(&dict), crate::Config::default())
                .with_gram(Arc::clone(&gram));
            warm.set_learning(false);
            for ch in raw.chars() {
                assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            }
            let widths = column_widths(&warm, raw);
            assert!(!widths.is_empty());
            assert!(
                widths.iter().all(|width| *width == BEAM),
                "{raw}: 内部列宽度必须恒为 64: {widths:?}"
            );
            let last = last_column_snapshot(&warm, raw);
            assert_eq!(last.column.stamp.width, FINAL_BEAM_WIDTH);
            let chart = chart_for(&warm, raw);
            assert!(
                chart.columns[1..]
                    .iter()
                    .all(|column| column.beam.len() <= 2 * BEAM)
            );
            let cold = cold_with_context(&dict, Some(&gram), "", None, raw);
            assert_eq!(
                widths,
                column_widths(&cold, raw),
                "{raw}: 热建与冷建逐列宽度一致"
            );
            assert_eq!(
                last_cache_digest(&warm),
                last_cache_digest(&cold),
                "{raw}: 热建与冷建候选逐位一致"
            );
        }
    }

    // ------------------------------------------------------------------
    // 22b:按词内单元数的局部编辑限额(去掉整串字节换图)
    // ------------------------------------------------------------------

    /// 合成单元串的描述:直接喂给真实枚举器,不经过通道分析。
    #[derive(Clone, Copy)]
    enum Mark {
        /// 一个读音单元:literal 是用户实际打出的字节,text 是纠正后的读音。
        Unit {
            literal: &'static str,
            text: &'static str,
            typo: bool,
            edits: usize,
            abbrev: bool,
            /// 跨界换位的后半段 (literal, text):两段一起进词图,只占一个手误名额。
            paired: Option<(&'static str, &'static str)>,
        },
        /// 隔音符:硬边界,不产生单元,因此不增加词长。
        Apostrophe,
    }

    impl Mark {
        /// 正确读音:打出的字节就是规范音节。
        fn plain(text: &'static str) -> Self {
            Self::Unit {
                literal: text,
                text,
                typo: false,
                edits: 0,
                abbrev: false,
                paired: None,
            }
        }

        /// 一处手误:literal 是打错的字节,text 是纠正后的音节。
        fn typo(literal: &'static str, text: &'static str) -> Self {
            Self::Unit {
                literal,
                text,
                typo: true,
                edits: 0,
                abbrev: false,
                paired: None,
            }
        }

        /// 一处模糊改动:edits 记改动处数,读音仍是 text。
        fn fuzzy(literal: &'static str, text: &'static str, edits: usize) -> Self {
            Self::Unit {
                literal,
                text,
                typo: false,
                edits,
                abbrev: false,
                paired: None,
            }
        }

        /// 跨界换位:两段一起进词图,两个读音都被改写,只占一个手误名额。
        fn swap(
            literal: &'static str,
            text: &'static str,
            tail: &'static str,
            tail_text: &'static str,
        ) -> Self {
            Self::Unit {
                literal,
                text,
                typo: true,
                edits: 0,
                abbrev: false,
                paired: Some((tail, tail_text)),
            }
        }
    }

    /// 合成单元串跑真实枚举器的结果。
    struct Walk {
        raw: String,
        found: Vec<Vec<Node>>,
        truncated: bool,
    }

    impl Walk {
        fn has(&self, end: usize, word: &str) -> bool {
            self.found[end].iter().any(|node| &*node.word == word)
        }
    }

    /// 用合成单元串驱动真实枚举器:只验证枚举器的合法性与扩展门,不建通道图。
    fn walk_marks(dict_text: &str, marks: &[Mark]) -> Walk {
        let (dict, bad) = Dictionary::from_text(dict_text);
        assert_eq!(bad, 0);
        let user = UserDict::new();
        let mut lexicon = Lexicon::new(
            &dict,
            &user,
            dict.total_weight() as f64,
            "",
            LexiconCache::default(),
        );
        let mut raw = String::new();
        let mut placed: Vec<(usize, Mark)> = Vec::new();
        for mark in marks {
            match *mark {
                Mark::Apostrophe => raw.push('\''),
                Mark::Unit {
                    literal, paired, ..
                } => {
                    placed.push((raw.len(), *mark));
                    raw.push_str(literal);
                    if let Some((tail, _)) = paired {
                        raw.push_str(tail);
                    }
                }
            }
        }
        let mut edges: Vec<Vec<Unit>> = vec![Vec::new(); raw.len() + 1];
        for (at, mark) in placed {
            let Mark::Unit {
                literal,
                text,
                typo,
                edits,
                abbrev,
                paired,
            } = mark
            else {
                unreachable!("隔音符不产生单元")
            };
            let head_end = at + literal.len();
            edges[at].push(Unit {
                text: text.to_string(),
                literal: literal.to_string(),
                abbrev,
                span: (at, head_end),
                cost: 0.0,
                edits,
                groups: 0,
                typo,
                paired: paired.map(|(tail_literal, tail_text)| {
                    Box::new(Unit {
                        text: tail_text.to_string(),
                        literal: tail_literal.to_string(),
                        abbrev: false,
                        span: (head_end, head_end + tail_literal.len()),
                        cost: 0.0,
                        edits: 0,
                        groups: 0,
                        typo,
                        paired: None,
                    })
                }),
            });
        }
        let finish = finishable(&raw, &edges);
        // 全开规范边界:这些用例只量局部限额,不量简拼学习加分。
        let bounds = vec![true; raw.len() + 1];
        let mut roots = RootCache::default();
        let (found, truncated) = enumerate(
            &mut lexicon,
            &user,
            &edges,
            &raw,
            &finish,
            &bounds,
            Variant::of(&raw, false, true),
            0,
            &mut roots,
            None,
        );
        Walk {
            raw,
            found,
            truncated,
        }
    }

    /// 局部限额的边界:一元/两元 1/1,三元 2/1,四元 2/2,五元起 3/2。独立简拼恒为
    /// 零手误、至多一处模糊,与词长无关。
    #[test]
    fn local_limits_scale_with_the_unit_count() {
        fn stats(edits: usize, typos: usize, abbrev: bool) -> WalkStats {
            WalkStats {
                edits,
                typos,
                independent_abbrev: abbrev,
                ..WalkStats::start()
            }
        }
        for (len, edits, typos) in [
            (1, 1, 1),
            (2, 1, 1),
            (3, 2, 1),
            (4, 2, 2),
            (5, 3, 2),
            (8, 3, 2),
        ] {
            assert!(
                local_ok(stats(edits, typos, false), len),
                "len={len} 必须放行 {edits} 处模糊 / {typos} 处手误"
            );
            assert!(local_ok(stats(0, 0, false), len), "len={len} 的零错读法");
            assert!(
                !local_ok(stats(edits + 1, typos, false), len),
                "len={len} 不得放行 {} 处模糊",
                edits + 1
            );
            assert!(
                !local_ok(stats(edits, typos + 1, false), len),
                "len={len} 不得放行 {} 处手误",
                typos + 1
            );
        }
        // 独立简拼:零手误、至多一处模糊,与词长无关。
        assert!(local_ok(stats(1, 0, true), 8));
        assert!(!local_ok(stats(2, 0, true), 8));
        assert!(!local_ok(stats(0, 1, true), 8));
    }

    /// 两次手误:四元词放行两处,三元词只放行一处。限额只看词内单元数,与整串无关。
    #[test]
    fn two_typos_need_a_four_unit_word() {
        let dict = "装装装装\t9000\tzhuang'zhuang'zhuang'zhuang\n\
                    装装装\t9000\tzhuang'zhuang'zhuang\n";
        let four = [
            Mark::typo("zhunag", "zhuang"),
            Mark::typo("zhunag", "zhuang"),
            Mark::plain("zhuang"),
            Mark::plain("zhuang"),
        ];
        let walk = walk_marks(dict, &four);
        assert!(!walk.truncated);
        assert!(walk.has(24, "装装装装"), "四元词放行两处手误");
        let three = [
            Mark::typo("zhunag", "zhuang"),
            Mark::typo("zhunag", "zhuang"),
            Mark::plain("zhuang"),
        ];
        assert!(
            !walk_marks(dict, &three).has(18, "装装装"),
            "三元词只放行一处手误"
        );
        // 一处手误仍放行:上面的空结果是限额在起作用,不是无路可走。
        let one = [
            Mark::typo("zhunag", "zhuang"),
            Mark::plain("zhuang"),
            Mark::plain("zhuang"),
        ];
        assert!(
            walk_marks(dict, &one).has(18, "装装装"),
            "三元词放行一处手误"
        );
    }

    /// 长词先错后成:浅层两处手误在 len=3 时超限,词尾 len=5 却合法。扩展门必须放它
    /// 继续长下去,不能在浅层按局部限额把这条长词剪掉。
    #[test]
    fn early_typos_still_reach_the_five_unit_word() {
        let dict = "装装装\t9000\tzhuang'zhuang'zhuang\n\
                    装装装装\t9000\tzhuang'zhuang'zhuang'zhuang\n\
                    装装装装装\t9000\tzhuang'zhuang'zhuang'zhuang'zhuang\n";
        let typos = [
            Mark::plain("zhuang"),
            Mark::typo("zhunag", "zhuang"),
            Mark::typo("zhunag", "zhuang"),
            Mark::plain("zhuang"),
            Mark::plain("zhuang"),
        ];
        let walk = walk_marks(dict, &typos);
        assert!(!walk.truncated);
        assert!(walk.has(30, "装装装装装"), "词尾五元、两处手误必须放行");
        assert!(!walk.has(18, "装装装"), "浅层三元两处手误仍然超限");
        // 三处模糊:len=3/4 都超限,只有词尾五元合法。若扩展门按局部限额剪,这条
        // 五元词会在 len=3 就被杀死。
        let fuzzy = [
            Mark::fuzzy("zhuang", "zhuang", 1),
            Mark::fuzzy("zhuang", "zhuang", 1),
            Mark::fuzzy("zhuang", "zhuang", 1),
            Mark::plain("zhuang"),
            Mark::plain("zhuang"),
        ];
        let walk = walk_marks(dict, &fuzzy);
        assert!(!walk.truncated);
        assert!(walk.has(30, "装装装装装"), "词尾五元、三处模糊必须放行");
        assert!(!walk.has(24, "装装装装"), "浅层四元三处模糊仍然超限");
    }

    /// 跨界换位:两段一起进词图、只占一个手误名额,但按两个单元计入词长。
    #[test]
    fn boundary_swaps_count_one_typo_and_two_units() {
        let dict = "装装装装装\t9000\tzhuang'zhuang'zhuang'zhuang'zhuang\n";
        // 两处换位 + 一个正常单元 = 5 个单元、2 处手误。换位若按两处手误计,或词长按
        // 3 个音节算(三元只放一处手误),这条都会被拒。
        let marks = [
            Mark::swap("zhu", "zhuang", "ang", "zhuang"),
            Mark::swap("zhu", "zhuang", "ang", "zhuang"),
            Mark::plain("zhuang"),
        ];
        let walk = walk_marks(dict, &marks);
        assert!(!walk.truncated);
        let end = walk.raw.len();
        assert_eq!(end, 18);
        assert!(
            walk.has(end, "装装装装装"),
            "两处换位只算两处手误、五个单元"
        );
        // 再加一处普通手误:3 处手误超过五元词的两处上限。
        let marks = [
            Mark::swap("zhu", "zhuang", "ang", "zhuang"),
            Mark::swap("zhu", "zhuang", "ang", "zhuang"),
            Mark::typo("zhunag", "zhuang"),
        ];
        let walk = walk_marks(dict, &marks);
        let end = walk.raw.len();
        assert!(!walk.has(end, "装装装装装"), "3 处手误必须被拒");
    }

    /// 末隔音符:硬边界不产生单元,所以不改变词长,也不改变局部限额。
    #[test]
    fn a_trailing_apostrophe_keeps_the_word_length() {
        // 五元词让扩展门在四元处仍然放行,否则 DFS 到不了隔音符之后。
        let dict = "装装装装\t9000\tzhuang'zhuang'zhuang'zhuang\n\
                    装装装装装\t6000\tzhuang'zhuang'zhuang'zhuang'zhuang\n";
        let marks = [
            Mark::typo("zhunag", "zhuang"),
            Mark::typo("zhunag", "zhuang"),
            Mark::plain("zhuang"),
            Mark::plain("zhuang"),
            Mark::Apostrophe,
        ];
        let walk = walk_marks(dict, &marks);
        assert_eq!(walk.raw.len(), 25);
        assert!(walk.has(24, "装装装装"), "隔音符前四元词放行两处手误");
        assert!(
            walk.has(25, "装装装装"),
            "隔音符后的同一词仍是四元:不得因为多一个字节收紧限额"
        );
    }

    /// 29–34 字节增删往返:30→31 时其他变体位完全相同,必须复用同一张图、旧内部列
    /// 原样沿用(不再 31 列全建);每一键都与同策略冷建逐位一致。
    #[test]
    fn append_across_thirty_bytes_reuses_the_same_chart() {
        use crate::Key;
        let (dict, bad) = Dictionary::from_text(
            "你\t9000\tni\n好\t9000\thao\n你好\t5000\tni'hao\n\
             是\t9000\tshi\n世\t3000\tshi\n界\t3000\tjie\n世界\t4000\tshi'jie\n\
             吗\t5000\tma\n马\t3000\tma\n码\t2000\tma\n毛\t1200\tmao\n",
        );
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        // 29 字节收在完整音节上;第 30、31 字节都落在未完成的新音节里,所以 30 与 31
        // 的 complete/typos/contextual_typos 三位相同,变体只差旧版的字节长度。
        let base = "nihaoshijie".repeat(2) + "nihaoma";
        assert_eq!(base.len(), 29);
        let typed = format!("{base}shzhuang");
        let mut warm = long_engine(&dict);
        let mut cold = long_engine(&dict);
        let mut saved: Option<Vec<Vec<*const Node>>> = None;
        let mut crossed = 0usize;
        for (index, ch) in typed.chars().enumerate() {
            let len = index + 1;
            assert!(warm.process(Key::Letter(ch)).is_empty());
            cold.charts = Default::default();
            assert!(cold.process(Key::Letter(ch)).is_empty());
            let raw = composition_raw(&warm);
            assert_eq!(raw.len(), len, "raw={raw:?}");
            assert_eq!(long_digest(&warm), long_digest(&cold), "raw={raw:?}");
            assert_eq!(
                warm.charts
                    .charts
                    .iter()
                    .filter(|chart| chart.raw == raw)
                    .count(),
                1,
                "raw={raw:?}:同一整串只能有一张图"
            );
            match len {
                30 => saved = Some(column_nodes(chart_for(&warm, &raw), 1..len)),
                31 => {
                    let before = saved.take().expect("30 字节的内部列");
                    assert_eq!(
                        column_nodes(chart_for(&warm, &raw), 1..len - 1),
                        before,
                        "30→31 必须沿用同一张图的全部旧内部列,而不是 31 列全建"
                    );
                    crossed += 1;
                }
                _ => {}
            }
        }
        assert_eq!(crossed, 1, "必须真的走到 30→31");
        // 退格回到 29 字节,每一步同样与冷建逐位一致。
        for _ in 0..(typed.len() - base.len()) {
            assert!(warm.process(Key::Backspace).is_empty());
            cold.charts = Default::default();
            assert!(cold.process(Key::Backspace).is_empty());
            let raw = composition_raw(&warm);
            assert_eq!(
                long_digest(&warm),
                long_digest(&cold),
                "backward raw={raw:?}"
            );
        }
        assert_eq!(composition_raw(&warm), base);
        // 整串字节数不再进变体键:其他位相同的 30/31 字节串属于同一张图。
        let short = "a".repeat(LONG_INPUT_BYTES);
        let long = "a".repeat(LONG_INPUT_BYTES + 1);
        for complete in [false, true] {
            for quick in [false, true] {
                assert_eq!(
                    Variant::of(&short, quick, complete),
                    Variant::of(&long, quick, complete),
                    "整串字节数不得再进变体键"
                );
            }
        }
    }

    /// 6→7 字节的上下文手误仍是真变体切换(读法相关,不是长度限额):图会分开,但逐键
    /// 结果必须与冷建逐位一致。
    #[test]
    fn contextual_typos_still_switch_the_chart_at_seven_bytes() {
        assert_eq!(
            Variant::of("nihao", false, true),
            Variant::of("nihaos", false, true)
        );
        assert_ne!(
            Variant::of("nihaos", false, true),
            Variant::of("nihaosh", false, true),
            "第 7 个字节打开上下文手误,必须换变体"
        );
        let (dict, bad) = Dictionary::from_text(
            "你\t9000\tni\n好\t9000\thao\n你好\t5000\tni'hao\n是\t9000\tshi\n\
             世\t4000\tshi\n十\t3000\tshi\n吗\t5000\tma\n",
        );
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let mut warm = long_engine(&dict);
        let mut cold = long_engine(&dict);
        for ch in "nihaoshi".chars() {
            assert!(warm.process(crate::Key::Letter(ch)).is_empty());
            cold.charts = Default::default();
            assert!(cold.process(crate::Key::Letter(ch)).is_empty());
            let raw = composition_raw(&warm);
            assert_eq!(long_digest(&warm), long_digest(&cold), "raw={raw:?}");
        }
    }

    /// 单双拼同一套局部限额:小鹤双拼把击键展开成规范全拼再进词图,单拼读同一份展开
    /// 串时候选逐位一致;展开串跨过 30 字节后继续与冷建逐位一致。
    #[test]
    fn shuangpin_and_full_pinyin_share_the_local_limits() {
        use crate::Key;
        let (dict, bad) = Dictionary::from_text(
            "错\t9000\tcuo\n的\t12000\tde\n错的\t6000\tcuo'de\n你\t9000\tni\n\
             好\t9000\thao\n你好\t5000\tni'hao\n",
        );
        assert_eq!(bad, 0);
        let dict = Arc::new(dict);
        let xiaohe = || crate::schemes::scheme(crate::schemes::SchemeId::Xiaohe, false);
        let mut shuang = long_engine(&dict);
        shuang.set_scheme(xiaohe());
        for ch in "code".chars() {
            assert!(shuang.process(Key::Letter(ch)).is_empty());
        }
        let mut single = long_engine(&dict);
        for key in [
            Key::Letter('c'),
            Key::Letter('u'),
            Key::Letter('o'),
            Key::Punct('\''),
            Key::Letter('d'),
            Key::Letter('e'),
        ] {
            assert!(single.process(key).is_empty());
        }
        assert_eq!(composition_raw(&shuang), "code", "双拼按原样记击键串");
        assert_eq!(composition_raw(&single), "cuo'de");
        assert_eq!(
            shuang.candidates(),
            single.candidates(),
            "同一份展开串必须给出同一份候选"
        );
        assert!(shuang.candidates().iter().any(|text| text == "错的"));
        // 继续打长串:两台引擎吃同一串击键,展开串越过 30 字节,逐键仍与冷建逐位一致。
        let mut shuang = long_engine(&dict);
        shuang.set_scheme(xiaohe());
        let mut cold = long_engine(&dict);
        cold.set_scheme(xiaohe());
        for ch in "codecodecodecodecodecode".chars() {
            assert!(shuang.process(Key::Letter(ch)).is_empty());
            cold.charts = Default::default();
            assert!(cold.process(Key::Letter(ch)).is_empty());
            assert_eq!(long_digest(&shuang), long_digest(&cold), "双拼逐键");
        }
        let frame = shuang.input_frame().expect("frame");
        assert_eq!(frame.raw, "codecodecodecodecodecode");
        assert!(
            frame.query.len() > LONG_INPUT_BYTES,
            "展开串必须越过 30 字节: {} {:?}",
            frame.query.len(),
            frame.query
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

    // ------------------------------------------------------------------
    // 22a: RootNodeEvent / ColumnBeamEvent 生产只读接线
    // ------------------------------------------------------------------

    /// 22a 测试词典:若干同读法单字 + 常用词,足够触发 48 节点上限。
    fn event_dict(shared: usize) -> Arc<Dictionary> {
        let mut text = String::new();
        for index in 0..shared as u32 {
            let word = char::from_u32(0x4E00 + index).expect("测试字");
            text.push_str(&format!("{word}\t{}\tni\n", 5000 - index));
        }
        text.push_str("好\t10000\thao\n");
        let (dict, bad) = Dictionary::from_text(&text);
        assert_eq!(bad, 0);
        Arc::new(dict)
    }

    fn event_engine(shared: usize) -> Engine {
        let mut engine = Engine::new(event_dict(shared), crate::Config::default());
        engine.set_learning(false);
        engine
    }

    fn type_keys(engine: &mut Engine, raw: &str) {
        for ch in raw.chars() {
            let events = engine.process(crate::Key::Letter(ch));
            assert!(events.is_empty(), "{ch:?}: {events:?}");
        }
    }

    fn column_events(tracer: &trace::Tracer) -> Vec<trace::ColumnBeamEvent> {
        tracer
            .event_buffer()
            .map(|buffer| {
                buffer
                    .events()
                    .iter()
                    .filter_map(|event| match event {
                        trace::ReadEvent::Column(column) => Some(column.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn root_events(tracer: &trace::Tracer) -> Vec<trace::RootNodeEvent> {
        tracer
            .event_buffer()
            .map(|buffer| {
                buffer
                    .events()
                    .iter()
                    .filter_map(|event| match event {
                        trace::ReadEvent::Root(root) => Some(root.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 同一帧内根/列事件都有真实产出,48 节点上限的拒因可读,父链不断裂。
    #[test]
    fn begin_frame_wires_root_and_column_events_in_one_frame() {
        let mut engine = event_engine(60);
        engine.enable_trace();
        engine.trace.as_mut().expect("tracer").begin_frame(11);
        type_keys(&mut engine, "nihao");
        let integrity = engine.trace.as_mut().expect("tracer").finish();
        assert!(integrity.recorded > 0, "{integrity:?}");
        let report = engine.trace_report().expect("report");
        assert_eq!(report.frame_id(), Some(11));
        let buffer = report.events.as_ref().expect("event scope");
        assert_eq!(buffer.frame(), Some(11));

        let roots = root_events(engine.trace.as_ref().expect("tracer"));
        let columns = column_events(engine.trace.as_ref().expect("tracer"));
        let kept_roots = roots.iter().filter(|event| event.kept).count();
        let capped = roots
            .iter()
            .filter(|event| !event.kept && event.reject == Some(trace::EventReason::NodeCap))
            .count();
        assert!(kept_roots > 0, "no kept root events");
        assert!(capped > 0, "no node_cap root events: {roots:?}");
        for event in roots
            .iter()
            .filter(|event| event.reject == Some(trace::EventReason::NodeCap))
        {
            let cap = u32::from(event.cap.expect("cap"));
            assert!(event.rank_before_cap.expect("before rank") > cap);
            assert!(event.rank_after_cap.is_none());
            assert_eq!(event.root, 0);
        }
        assert!(columns.iter().filter(|event| event.kept).count() > 0);

        assert_eq!(
            report.stage_completion.status(trace::EventKind::Root),
            trace::StageWiring::WiredWithEvents
        );
        assert_eq!(
            report.stage_completion.status(trace::EventKind::Column),
            trace::StageWiring::WiredWithEvents
        );
        assert!(!buffer.broken_chain(), "dangling same-frame state ids");
        assert!(!buffer.duplicate_state_id(), "duplicate state ids");
        assert!(!buffer.overflowed(), "event buffer overflowed");
    }

    /// 4096 预算耗尽位置写成一条只读根事件,visit 与预算字段一致。
    #[test]
    fn root_budget_event_records_the_exhaustion_visit() {
        let mut tracer = trace::Tracer::default();
        tracer.begin_frame(25);
        let mut trace = Some(&mut tracer);
        super::build::record_root_budget(&mut trace, 2, 7, 4_097);
        let roots = root_events(&tracer);
        assert_eq!(roots.len(), 1);
        let event = &roots[0];
        assert_eq!(event.reject, Some(trace::EventReason::EnumerationBudget));
        assert_eq!(event.budget_exhausted_at, Some(4_097));
        assert_eq!(event.visit, 4_097);
        assert!(!event.kept);
        assert_eq!(event.root, 2);
        assert_eq!(event.end, 7);
        assert!(event.detail.contains("4096"));
    }

    /// 隔音符的直通列也带可解析的父链:每个状态都能追到本帧的真实 state_id。
    #[test]
    fn pass_through_columns_keep_the_parent_chain() {
        let (dict, bad) = Dictionary::from_text("你\t10000\tni\n好\t10000\thao\n");
        assert_eq!(bad, 0);
        let mut engine = Engine::new(Arc::new(dict), crate::Config::default());
        engine.set_learning(false);
        engine.enable_trace();
        engine.trace.as_mut().expect("tracer").begin_frame(27);
        for key in [
            crate::Key::Letter('n'),
            crate::Key::Letter('i'),
            crate::Key::Punct('\''),
            crate::Key::Letter('h'),
            crate::Key::Letter('a'),
            crate::Key::Letter('o'),
        ] {
            let events = engine.process(key);
            assert!(events.is_empty(), "{key:?}: {events:?}");
        }
        let tracer = engine.trace.as_ref().expect("tracer");
        let columns = column_events(tracer);
        assert!(
            columns.iter().any(|event| event.end == 3 && event.kept),
            "missing the apostrophe column: {columns:?}"
        );
        assert!(
            columns
                .iter()
                .filter(|event| event.end == 3 && event.kept)
                .all(|event| !event.before.is_empty()),
            "pass-through states lost their chain: {columns:?}"
        );
        let buffer = tracer.event_buffer().expect("buffer");
        assert!(!buffer.broken_chain(), "dangling pass-through parent ids");
        assert!(!buffer.duplicate_state_id());
    }

    /// 只 enable_trace 而没有 begin_frame:事件作用域没打开,两个入口都保持未接线。
    #[test]
    fn decoder_hooks_stay_silent_without_an_event_scope() {
        let mut engine = event_engine(60);
        engine.enable_trace();
        type_keys(&mut engine, "nihao");
        let report = engine.trace_report().expect("report");
        assert!(report.events.is_none());
        assert_eq!(
            report.stage_completion.status(trace::EventKind::Root),
            trace::StageWiring::NotWired
        );
        assert_eq!(
            report.stage_completion.status(trace::EventKind::Column),
            trace::StageWiring::NotWired
        );
    }

    /// 开启/关闭追踪的候选全序(文字、分数位、切分、词)逐位一致。
    #[test]
    fn decoder_events_never_change_the_candidate_order() {
        let mut plain = event_engine(60);
        type_keys(&mut plain, "nihao");
        let mut traced = event_engine(60);
        traced.enable_trace();
        traced.trace.as_mut().expect("tracer").begin_frame(3);
        type_keys(&mut traced, "nihao");
        assert_eq!(plain.candidates(), traced.candidates());
        let digest = |engine: &Engine| {
            engine
                .candidates_detailed()
                .iter()
                .map(|cand| {
                    (
                        cand.text.clone(),
                        cand.score.to_bits(),
                        cand.spans.clone(),
                        cand.words.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(digest(&plain), digest(&traced));
    }

    /// 列束淘汰:width=2 时第 3、4 条候选被 cutoff 拒绝,before 链可读、after 断开。
    #[test]
    fn column_events_record_the_beam_cut() {
        let mut tracer = trace::Tracer::default();
        tracer.begin_frame(22);
        let mut trace = Some(&mut tracer);
        let mut parent = Column::start("", None);
        emit_initial_column(&mut parent, &mut trace);
        let parent_id = parent.state_ids[0];
        assert_ne!(parent_id, 0);

        let mut nodes: Vec<Arc<Node>> = Vec::new();
        for index in 0..6u32 {
            nodes.push(Arc::new(test_node(
                0,
                &format!("候选{index}"),
                1,
                false,
                100.0 - f64::from(index),
            )));
        }
        let mut next: Vec<Pair> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| Pair {
                score: node.score(),
                node: index as u32,
                state: 0,
            })
            .collect();
        let columns = [parent];
        let selection = select_beam(
            2,
            &mut next,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            2,
            false,
            nodes.len(),
            &mut trace,
        );
        assert_eq!(selection.beam.len(), 2);
        assert_eq!(selection.state_ids.len(), 2);
        let events = column_events(&tracer);
        let cut: Vec<&trace::ColumnBeamEvent> = events
            .iter()
            .filter(|event| !event.kept && event.reject == Some(trace::EventReason::BeamCap))
            .collect();
        assert_eq!(cut.len(), 2, "{events:?}");
        let cutoff = selection
            .beam
            .iter()
            .map(|state| state.score)
            .min_by(|a, b| a.total_cmp(b))
            .map(f64::to_bits);
        for event in cut {
            assert_eq!(event.end, 2);
            assert_eq!(event.beam_width, 2);
            assert_eq!(event.cutoff_bits, cutoff);
            assert_eq!(event.before, vec![parent_id]);
            assert!(event.after.is_empty());
            assert_eq!(event.reconstructed, trace::EventValue::Observed);
        }
        for event in events.iter().filter(|event| event.kept && event.end == 2) {
            assert_eq!(event.before, vec![parent_id]);
            assert_eq!(event.after, vec![parent_id]);
            assert!(event.reject.is_none());
        }
        assert!(!tracer.event_buffer().expect("buffer").broken_chain());
    }

    /// 等价重组:同文本的第二、三条被合并,代表与祖先映射都指向真实 state_id。
    #[test]
    fn column_events_keep_ancestors_for_equivalent_recombination() {
        let mut tracer = trace::Tracer::default();
        tracer.begin_frame(23);
        let mut trace = Some(&mut tracer);
        let mut parent = Column::start("", None);
        emit_initial_column(&mut parent, &mut trace);
        let parent_id = parent.state_ids[0];

        let mut nodes: Vec<Arc<Node>> = Vec::new();
        for index in 0..3u32 {
            nodes.push(Arc::new(test_node(
                0,
                "同",
                1,
                false,
                100.0 - f64::from(index),
            )));
        }
        let mut next: Vec<Pair> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| Pair {
                score: node.score(),
                node: index as u32,
                state: 0,
            })
            .collect();
        let columns = [parent];
        let selection = select_beam(
            1,
            &mut next,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            2,
            false,
            nodes.len(),
            &mut trace,
        );
        assert_eq!(selection.beam.len(), 1);
        let representative = selection.state_ids[0];
        let events = column_events(&tracer);
        let merged: Vec<&trace::ColumnBeamEvent> = events
            .iter()
            .filter(|event| {
                !event.kept && event.reject == Some(trace::EventReason::MergedEquivalent)
            })
            .collect();
        assert_eq!(merged.len(), 2, "{events:?}");
        for event in merged {
            assert_eq!(event.representative, Some(representative));
            assert_eq!(event.ancestors, vec![parent_id]);
            assert!(event.ancestors.iter().all(|&id| id != 0));
            assert!(!event.before.is_empty());
        }
        assert!(!tracer.event_buffer().expect("buffer").broken_chain());
    }

    /// 保底槽:目标层被短字数层挤满时,补进来的长层状态带 reserve_slot。
    #[test]
    fn column_events_record_reserve_slots() {
        let mut tracer = trace::Tracer::default();
        tracer.begin_frame(24);
        let mut trace = Some(&mut tracer);
        let mut parent = Column::start("", None);
        emit_initial_column(&mut parent, &mut trace);
        let parent_id = parent.state_ids[0];

        let mut nodes: Vec<Arc<Node>> = Vec::new();
        let mut next: Vec<Pair> = Vec::new();
        for index in 0..30u32 {
            let node = Arc::new(test_node(
                0,
                &format!("短{index}"),
                5,
                true,
                100.0 - f64::from(index),
            ));
            next.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        for index in 0..10u32 {
            let node = Arc::new(test_node(
                0,
                &format!("长{index}"),
                6,
                false,
                50.0 - f64::from(index),
            ));
            next.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        let columns = [parent];
        let selection = select_beam(
            1,
            &mut next,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
            &mut trace,
        );
        assert_eq!(selection.beam.len(), 10);
        assert_eq!(selection.state_ids.len(), 10);
        let events = column_events(&tracer);
        let reserved: Vec<&trace::ColumnBeamEvent> = events
            .iter()
            .filter(|event| event.kept && event.reserve_slot.is_some())
            .collect();
        assert_eq!(reserved.len(), 2, "{events:?}");
        assert_eq!(reserved[0].reserve_slot, Some(0));
        assert_eq!(reserved[1].reserve_slot, Some(1));
        assert!(reserved.iter().all(|event| event.before == vec![parent_id]));
    }

    /// 关闭事件作用域时束选择不保留任何诊断元数据,输出与原来逐位一致。
    #[test]
    fn beam_selection_without_scope_keeps_no_diagnostics() {
        let mut nodes: Vec<Arc<Node>> = Vec::new();
        let mut next: Vec<Pair> = Vec::new();
        for index in 0..30u32 {
            let node = Arc::new(test_node(
                0,
                &format!("短{index}"),
                5,
                true,
                100.0 - f64::from(index),
            ));
            next.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        for index in 0..10u32 {
            let node = Arc::new(test_node(
                0,
                &format!("长{index}"),
                6,
                false,
                50.0 - f64::from(index),
            ));
            next.push(Pair {
                score: node.score(),
                node: nodes.len() as u32,
                state: 0,
            });
            nodes.push(node);
        }
        let columns = [source_column()];
        let selection = select_beam(
            1,
            &mut next,
            Language(None),
            None,
            &nodes,
            &columns,
            None,
            10,
            false,
            nodes.len(),
            &mut None,
        );
        assert!(selection.origins.is_empty());
        assert!(selection.state_ids.is_empty());
        assert_eq!(selection.beam.len(), 10);
        assert_eq!(selection.beam[8].text, "长0");
        assert_eq!(selection.beam[9].text, "长1");
    }

    // ------------------------------------------------------------------
    // 22c1 整段末端 80->96 整词对照
    // ------------------------------------------------------------------

    /// 120 条同读音的两字词:纯简拼两单元查询必然超过 80/96 上限。
    fn whole_cap_dict() -> Arc<Dictionary> {
        let mut lines: Vec<String> = Vec::new();
        for index in 0..120usize {
            let word: String = (0..2)
                .map(|at| char::from_u32(0x4E00 + (index * 2 + at) as u32).unwrap())
                .collect();
            lines.push(format!("{word}\t100\tsa'ha"));
        }
        let (dict, bad) = Dictionary::from_text(&lines.join("\n"));
        assert_eq!(bad, 0);
        Arc::new(dict)
    }

    fn whole_cap_engine(dict: &Arc<Dictionary>) -> Engine {
        let mut engine = Engine::new(Arc::clone(dict), crate::Config::default());
        engine.set_learning(false);
        engine
    }

    fn whole_cap_nodes(engine: &Engine, raw: &str) -> Vec<Arc<Node>> {
        chart_for(engine, raw)
            .last_cache
            .iter()
            .find(|snap| snap.raw == raw && snap.right.is_none())
            .map(|snap| snap.column.nodes.clone())
            .unwrap_or_else(|| panic!("{raw:?} 没有末列快照"))
    }

    /// 整段末端的纯简拼多音节查询按整串上限 96 建节点;同一查询在内部列仍按 80。
    #[test]
    fn whole_terminal_abbrev_lookup_uses_the_whole_cap() {
        let dict = whole_cap_dict();
        let mut whole = whole_cap_engine(&dict);
        type_keys(&mut whole, "sh");
        assert_eq!(whole_cap_nodes(&whole, "sh").len(), NODE_CAP_WHOLE);
        // 同一个 (s,h) 查询出现在内部终点:原 80 上限不变。
        let mut internal = whole_cap_engine(&dict);
        type_keys(&mut internal, "shx");
        let chart = chart_for(&internal, "shx");
        assert_eq!(chart.columns[2].nodes.len(), NODE_CAP_ABBREV);
        // 热轨与冷算逐位一致。
        assert_eq!(
            last_cache_digest(&internal),
            last_cache_digest(&cold_decode(&dict, "shx")),
            "内部列上限变化破坏了热冷一致"
        );
        assert_eq!(
            whole_cap_nodes(&whole, "sh").len(),
            whole_cap_nodes(&cold_decode(&dict, "sh"), "sh").len()
        );
    }

    /// 发音终点用 input_end:尾隔音符不占音节,整段末端仍是 96。
    #[test]
    fn whole_terminal_cap_follows_the_speaking_end() {
        // raw 长度 6、发音终点 5(尾隔音符):整段末端按 96。
        assert_eq!(node_limit(0, 5, 5, true, NODE_CAP), NODE_CAP_WHOLE);
        assert_eq!(node_limit(0, 5, 5, false, NODE_CAP), NODE_CAP_WHOLE);
        // 同一个终点一旦不是发音终点(内部列),回到 80/48。
        assert_eq!(node_limit(0, 4, 5, true, NODE_CAP), NODE_CAP_ABBREV);
        assert_eq!(node_limit(0, 4, 5, false, NODE_CAP), NODE_CAP);
        // 非首根不享受整串上限。
        assert_eq!(node_limit(2, 5, 5, true, NODE_CAP), NODE_CAP_ABBREV);
        assert_eq!(node_limit(2, 5, 5, false, NODE_CAP), NODE_CAP);
        // 尾隔音符真的不占发音终点:与同词干的整段末端同一支。
        let input_end = |raw: &str| raw.trim_end_matches('\'').len();
        assert_eq!(input_end("sh'"), 2);
        assert_eq!(input_end("sh''"), 2);
        assert_eq!(input_end("sh"), 2);
        assert_eq!(
            node_limit(0, input_end("sh'"), 2, true, NODE_CAP),
            NODE_CAP_WHOLE
        );
    }

    /// 上限放宽只影响整段末端那一条 lookup,其余节点的原分与顺序不变。
    #[test]
    fn whole_cap_widening_keeps_the_head_scores_and_order() {
        let dict = whole_cap_dict();
        let mut engine = whole_cap_engine(&dict);
        type_keys(&mut engine, "sh");
        let nodes = whole_cap_nodes(&engine, "sh");
        assert_eq!(nodes.len(), NODE_CAP_WHOLE);
        assert!(
            nodes
                .windows(2)
                .all(|pair| pair[0].score() >= pair[1].score()),
            "节点不是原分降序"
        );
        let mut internal = whole_cap_engine(&dict);
        type_keys(&mut internal, "shx");
        let head: Vec<u64> = chart_for(&internal, "shx").columns[2]
            .nodes
            .iter()
            .map(|node| node.score().to_bits())
            .collect();
        assert_eq!(
            nodes
                .iter()
                .take(head.len())
                .map(|node| node.score().to_bits())
                .collect::<Vec<_>>(),
            head,
            "整段末端的前 80 条与内部列不是同一份原分"
        );
    }
}
