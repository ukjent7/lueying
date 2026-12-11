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
//! 词的语言分把词频归一成对数概率,再减每词固定罚:拆成更多高频碎片的路径要额外付出
//! 每词一份的归一化代价。读法代价来自 [`crate::channel`],全拼、简拼、模糊音、手误同轴。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lueying_dict::gram::{CONTEXT_CHARS, Gram, at_clause_start};
use lueying_dict::{Dictionary, Fuzzy, syllables};

use crate::channel::{self, Unit};
use crate::lexicon::{
    CHAR_BONUS, Hit, Lexicon, RAW_MIN_LEVEL, WORD_PENALTY, cache_gain, raw_candidate, user_gain,
};
use crate::query::{BuildArgs, Built, Candidate};
use crate::user::UserDict;

/// 中间位置每个终点保留的不同文本路径数。
const BEAM: usize = 200;
/// 末位束宽。公开拼句数在候选发布时单独控制。
const BEAM_LAST: usize = 300;
/// 每个 (起点, 终点) 保留的最高分节点数。同音字里正确的字常排在前十之外,要靠束与
/// 重排才能认出来;节点限额与束宽同时放大才有效(见 design.txt)。
const NODE_CAP: usize = 48;
/// 一个词吃掉整串输入时不需要再和别的词拼接,多留几条也不增加解码量。
const NODE_CAP_WHOLE: usize = 96;
/// 一个词最多几个音节(与词库最长词组一致)。
const MAX_WORD_SYL: usize = 8;
/// 建图访问预算:简拼混合输入的组合可能很多,超出后停止扩词。超出时结果依赖整串,
/// 这一轮不复用前缀列。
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
/// 连续声母里,第二个词起补偿一部分每词罚,让任意声母串都能连成整句候选。
const ABBREV_SEQUENCE_BONUS: f64 = 1.4;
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
/// 词命中缓存的条目上限;一次输入用到的单元串远少于此。
const HITS_KEPT: usize = 1 << 14;

/// 词图节点:一个词覆盖 `[start, end)` 这段原始输入。
struct Node {
    start: usize,
    word: Arc<str>,
    /// 语言分减读法代价。
    score: f64,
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
    groups: u8,
    /// 这个读法吃到的模糊组学习减价(已含在 `score` 里)。
    relief: f64,
    /// 模糊候选的词条键,展示时做注音提示。
    accent: Option<Arc<str>>,
    corrected: bool,
}

impl Node {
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
    /// 规范音节边界(见 [`channel::canonical_bounds`]):简拼词只在边界上给学习加分。
    bounds: &'a [bool],
    found: &'a mut [Vec<Node>],
    units: Vec<&'a Unit>,
    visits: usize,
    /// 访问预算耗尽过:结果依赖整串,不能复用前缀列。
    truncated: bool,
    max_edits: usize,
    max_typos: usize,
    /// 每串单元最多建几个节点。词表已按语言分排好,排在后面的进不了束。
    cap: usize,
}

impl Walker<'_, '_> {
    /// 从 `pos` 起深度优先枚举词,写到 `found[词尾]`。
    fn run(&mut self, root: usize, pos: usize) {
        if !self.units.is_empty() {
            if !self.finish[pos] {
                return;
            }
            self.emit(root, pos);
            self.visits += 1;
            if self.units.len() >= MAX_WORD_SYL || !self.lexicon.may_extend(&self.units) {
                return;
            }
            if self.visits > NODE_BUDGET {
                self.truncated = true;
                return;
            }
        }
        if pos >= self.raw.len() {
            return;
        }
        if self.raw.as_bytes()[pos] == b'\'' {
            // 隔音符是硬边界:词可以跨过它,但不产生音节。
            self.run(root, pos + 1);
            return;
        }
        let edges = self.edges;
        for unit in &edges[pos] {
            if !self.admits(unit) {
                continue;
            }
            let len = self.units.len();
            self.units.push(unit);
            if let Some(tail) = unit.paired.as_deref() {
                if self.units.len() == MAX_WORD_SYL {
                    self.units.pop();
                    continue;
                }
                self.units.push(tail);
            }
            self.run(root, unit.end());
            self.units.truncate(len);
        }
    }

    fn typos(&self) -> usize {
        // 一次跨界换位改写两个读音，只占一个手误名额。
        self.units.iter().filter(|unit| unit.typo).count()
            - self
                .units
                .iter()
                .filter(|unit| unit.paired.is_some())
                .count()
    }

    fn admits(&self, unit: &Unit) -> bool {
        let typos = self.typos() + usize::from(unit.typo);
        let edits = self.units.iter().map(|known| known.edits).sum::<usize>() + unit.edits;
        // 独立简拼与手误分词搜索；跨界换位产生的尾声母属于同一条弧。
        let abbrev = unit.abbrev || self.units.iter().any(|known| known.abbrev && !known.typo);
        if abbrev {
            typos == 0 && edits <= MAX_WORD_EDITS_LONG
        } else {
            typos <= self.max_typos && edits <= self.max_edits
        }
    }

    fn emit(&mut self, root: usize, end: usize) {
        if end < self.first_end {
            return;
        }
        // 简拼单元的消费终点必须落在规范音节边界上:切进完整音节内部的读法不给学习加分。
        let bonus = !self.units.iter().any(|unit| unit.abbrev) || self.bounds[end];
        let hits = self.lexicon.lookup(&self.units, bonus);
        if hits.is_empty() {
            return;
        }
        let cost: f64 = self.units.iter().map(|unit| unit.cost).sum();
        let edits: usize = self.units.iter().map(|unit| unit.edits).sum();
        let typos = self.typos();
        let units_exact = bonus && crate::lexicon::bonus_eligible(&self.units);
        let groups = self.units.iter().fold(0, |mask, unit| mask | unit.groups);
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
            fully_spelled: self.units.iter().all(|unit| !unit.abbrev && !unit.typo),
        });
        let limit = if root == 0 && end == self.raw.len() {
            NODE_CAP_WHOLE
        } else {
            self.cap
        };
        for hit in hits.iter().take(limit) {
            self.found[end].push(Node {
                start: root,
                word: Arc::clone(&hit.word),
                score: hit.prior - cost + relief,
                channel: (cost - relief).max(0.0),
                personal: user_gain(hit.level),
                reading: Arc::clone(&reading),
                trusted: hit.dictionary && cost == 0.0,
                exact: units_exact,
                edits: edits + typos,
                freq: hit.freq,
                level: hit.level,
                learned: hit.learned && typos == 0,
                groups,
                relief,
                accent: (edits > 0).then(|| Arc::clone(&hit.key)),
                corrected: typos > 0,
            });
        }
    }
}

/// 枚举 `first_end` 及之后终点的全部词节点。返回按终点分组的节点,以及访问预算是否耗尽过。
fn enumerate<'d>(
    lexicon: &mut Lexicon<'d>,
    user: &'d UserDict,
    edges: &[Vec<Unit>],
    raw: &str,
    finish: &[bool],
    variant: Variant,
    first_end: usize,
) -> (Vec<Vec<Node>>, bool) {
    let mut found: Vec<Vec<Node>> = std::iter::repeat_with(Vec::new)
        .take(raw.len() + 1)
        .collect();
    let bounds = channel::canonical_bounds(raw);
    let mut walker = Walker {
        lexicon,
        user,
        edges,
        raw,
        finish,
        first_end,
        bounds: &bounds,
        found: &mut found,
        units: Vec::new(),
        visits: 0,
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
    };
    for (start, &ok) in finish.iter().take(raw.len()).enumerate() {
        if raw.as_bytes()[start] == b'\'' || !ok {
            continue;
        }
        walker.units.clear();
        walker.visits = 0;
        walker.run(start, start);
    }
    let truncated = walker.truncated;
    (found, truncated)
}

/// 每个终点上按起点分组,去重后保留每组最高分的若干节点。
fn cap_nodes(mut list: Vec<Node>, whole_end: bool, cap: usize) -> Vec<Arc<Node>> {
    list.sort_by(|a, b| a.start.cmp(&b.start).then(b.score.total_cmp(&a.score)));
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
            continue;
        }
        let limit = if whole_end && node.start == 0 {
            NODE_CAP_WHOLE
        } else {
            cap
        };
        let count = counts.entry(node.start).or_default();
        if *count < limit {
            *count += 1;
            at.insert(id, kept.len());
            kept.push(node);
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
    score: f64,
    channel: f64,
    personal: f64,
    text: String,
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
            score: 0.0,
            channel: 0.0,
            personal: 0.0,
            text: String::new(),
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
    fn unlearned(&self, node: &Node) -> f64 {
        let Some(link) = self.link.as_ref() else {
            return 0.0;
        };
        let mut drop = if single_char(&node.word) {
            node.personal
        } else {
            0.0
        };
        if link.prev.is_none() && single_char(&link.node.word) {
            drop += link.node.personal;
        }
        drop
    }

    fn extend(&self, node: &Arc<Node>, gain: f64) -> Self {
        let first = self.link.is_none();
        let drop = self.unlearned(node);
        let mut text = String::with_capacity(self.text.len() + node.word.len());
        text.push_str(&self.text);
        text.push_str(&node.word);
        Self {
            score: self.score + node.score + gain - drop,
            channel: self.channel + node.channel,
            personal: self.personal + node.personal - drop,
            text,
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

fn single_char(word: &str) -> bool {
    word.chars().count() == 1
}

/// 从按分数降序排好的路径里取前 `width` 条不同文本。
///
/// 往后的搭配分只看文本尾部,同位置同文本的路径分差不会再变,低分的那条永远赢不了,
/// 留着只是把别的读法挤出束。信任与词频取并集,和整句候选的去重口径一致。
fn distinct_beam(sorted: impl Iterator<Item = State>, width: usize) -> Vec<State> {
    let mut at: HashMap<String, usize> = HashMap::with_capacity(width);
    let mut kept: Vec<State> = Vec::with_capacity(width);
    for state in sorted {
        if let Some(&index) = at.get(&state.text) {
            let first = &mut kept[index];
            first.trusted |= state.trusted;
            first.learned |= state.learned;
            first.freq = first.freq.max(state.freq);
            first.level = first.level.max(state.level);
            continue;
        }
        at.insert(state.text.clone(), kept.len());
        kept.push(state);
        if kept.len() == width {
            break;
        }
    }
    kept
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
    /// 整串是纯声母缩写序列:相邻词多给一份连接分。
    abbrev_sequence: bool,
    /// 长输入:每词的模糊与手误上限不同。
    long: bool,
    contextual_typos: bool,
}

impl Variant {
    fn of(raw: &str, quick_trigger: bool) -> Self {
        Self {
            complete: channel::is_complete(raw),
            typos: !quick_trigger,
            abbrev_sequence: channel::is_abbrev_sequence(raw),
            long: raw.len() > LONG_INPUT_BYTES,
            contextual_typos: channel::contextual_typos(raw),
        }
    }
}

/// 一个终点位置的列:以它为终点的词节点,以及接上这些节点的束。
struct Column {
    nodes: Vec<Arc<Node>>,
    beam: Vec<State>,
    /// `beam` 中出现过的搭配上文(尾部 `CONTEXT_CHARS` 字),各只一条。搭配分只看上文,
    /// 同上文的路径共享一次查询。
    tails: Vec<String>,
    /// 每条路径的上文在 `tails` 中的下标。
    tail_of: Vec<usize>,
}

impl Column {
    fn new(nodes: Vec<Arc<Node>>, beam: Vec<State>, context: &str) -> Self {
        let mut tails: Vec<String> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut tail_of = Vec::with_capacity(beam.len());
        for state in &beam {
            let text = tail(context, &state.text);
            let at = *index.entry(text.clone()).or_insert_with(|| {
                tails.push(text);
                tails.len() - 1
            });
            tail_of.push(at);
        }
        Self {
            nodes,
            beam,
            tails,
            tail_of,
        }
    }

    /// 位置 0:只有一条空路径。
    fn start(context: &str) -> Self {
        Self::new(Vec::new(), vec![State::start()], context)
    }
}

/// 一次解码内不变的输入:整串、上文与缩写序列标志。
struct Input<'a> {
    raw: &'a str,
    context: &'a str,
    abbrev_sequence: bool,
}

/// 候选对:路径分、路径,以及可选的接续(词节点与搭配分)。
type Pair<'a> = (f64, &'a State, Option<(&'a Arc<Node>, f64)>);

/// 以 `end` 为终点的一列:由以前各列的束接上以 `end` 结束的词节点。
fn build_column(
    end: usize,
    nodes: Vec<Arc<Node>>,
    columns: &[Column],
    input: &Input<'_>,
    width: usize,
    rear: bool,
    gram: Option<&Gram>,
) -> Column {
    let (raw, context) = (input.raw, input.context);
    if end == 0 {
        return Column::start(context);
    }
    // 隔音符不占音节:让上一位置的状态直接越过它,词与词才能在 `'` 两侧相接。
    let mut next: Vec<Pair<'_>> = Vec::new();
    if raw.as_bytes()[end - 1] == b'\'' {
        next.extend(
            columns[end - 1]
                .beam
                .iter()
                .map(|state| (state.score, state, None)),
        );
    }
    for node in &nodes {
        let prev = &columns[node.start];
        let bonus: Vec<f64> = prev
            .tails
            .iter()
            .map(|before| gram.map_or(0.0, |gram| gram.score(before, &node.word, rear)))
            .collect();
        for (state, &at) in prev.beam.iter().zip(&prev.tail_of) {
            let sequence = if input.abbrev_sequence && state.link.is_some() {
                ABBREV_SEQUENCE_BONUS
            } else {
                0.0
            };
            let gain = sequence + bonus[at];
            let drop = state.unlearned(node);
            next.push((
                state.score + node.score + gain - drop,
                state,
                Some((node, gain)),
            ));
        }
    }
    let beam = top_beam(next, width);
    Column::new(nodes, beam, context)
}

/// 按分数取前 `width` 条不同文本的束。只把分数最高的一截排序:截断不够时加倍再取。
fn top_beam(mut next: Vec<Pair<'_>>, width: usize) -> Vec<State> {
    let by_score =
        |a: &(f64, &State, Option<(&Arc<Node>, f64)>),
         b: &(f64, &State, Option<(&Arc<Node>, f64)>)| { b.0.total_cmp(&a.0) };
    let mut k = (2 * width).min(next.len());
    loop {
        let head = if k < next.len() {
            next.select_nth_unstable_by(k, by_score);
            &mut next[..k]
        } else {
            &mut next[..]
        };
        head.sort_by(by_score);
        let beam = distinct_beam(
            head.iter().map(|(_, state, step)| match step {
                Some((node, gain)) => state.extend(node, *gain),
                None => (*state).clone(),
            }),
            width,
        );
        if beam.len() == width || k == next.len() {
            return beam;
        }
        k = (2 * k).min(next.len());
    }
}

/// 上一次解码的前缀图:一组变体下每个内部位置的列,连同它所对应的整串。
pub(crate) struct Chart {
    variant: Variant,
    raw: String,
    /// `raw` 各位置的可完成性。
    finish: Vec<bool>,
    /// `raw` 各位置的规范音节边界。边界变了,该位置及其后的列都不能复用。
    bounds: Vec<bool>,
    /// 上一次解码的访问预算是否耗尽过;耗尽时整串的列都不可复用。
    truncated: bool,
    /// 位置 `0..raw.len()` 的列(末位不在其中,它每次都要重算)。
    columns: Vec<Column>,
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
        }
    }

    /// 新整串能复用本图的前几列:前缀字节相同、末尾可完成性相同,且列是内部列。
    fn reusable(&self, raw: &str, finish: &[bool], bounds: &[bool]) -> usize {
        if self.truncated {
            return 0;
        }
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
        while reuse < self.columns.len()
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
    charts: Vec<Chart>,
    /// 词命中缓存,与前缀图同一失效条件(见 [`Lexicon`])。
    hits: HashMap<String, Arc<Vec<Hit>>>,
}

impl Charts {
    fn clear_entries(&mut self) {
        self.charts.clear();
        self.hits.clear();
    }

    pub(crate) fn discard_old_revision(&mut self, revision: u64) {
        if self.user.0 != revision {
            self.clear_entries();
        }
    }

    /// 上文、用户词库修订或模糊配置变了,前缀图与词命中缓存整体作废。
    fn sync(&mut self, context: &str, user: (u64, u64), fuzzy: Fuzzy) {
        // 上文一直不变时(私密输入、宿主不给上文)命中缓存只增不减,超过上限就丢掉重填。
        if self.hits.len() > HITS_KEPT {
            self.hits.clear();
        }
        if self.user != user || self.fuzzy != Some(fuzzy) || self.context != context {
            self.clear_entries();
            self.context.clear();
            self.context.push_str(context);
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

pub(crate) use build::decode;
#[cfg(test)]
pub(crate) use build::dedup_equivalent;

#[cfg(test)]
#[path = "decoder_finish_tests.rs"]
mod finish_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn state(text: &str, score: f64) -> State {
        State {
            score,
            text: text.to_string(),
            trusted: false,
            ..State::start()
        }
    }

    #[test]
    fn distinct_beam_merges_segmentations_of_one_text() {
        let mut whole = state("你好", 1.0);
        whole.trusted = true;
        whole.freq = 9;
        let sorted = vec![state("你好", 2.0), whole, state("拟好", 0.5)];
        let kept = distinct_beam(sorted.into_iter(), BEAM);
        assert_eq!(kept.len(), 2);
        assert!(kept[0].trusted);
        assert_eq!(kept[0].freq, 9);
        assert_eq!(kept[1].text, "拟好");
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
        let kept = distinct_beam(sorted.into_iter(), BEAM);
        assert_eq!(kept.len(), BEAM);
        assert_eq!(kept[BEAM - 1].text, (BEAM - 1).to_string());
    }

    #[test]
    fn tail_continues_the_committed_text() {
        assert_eq!(tail("今天天气", ""), "天天气");
        assert_eq!(tail("今天天气", "很"), "天气很");
        assert_eq!(tail("", "你好吗呀"), "好吗呀");
    }
}
