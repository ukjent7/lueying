//! 真正的中英混合跨度解码。
//!
//! 蓝图 5.6:中文词段与英文跨度在**同一输入串**上竞争,而不是由英文模块
//! 先召回、发布器再决定要不要前插。本模块只产出候选与证据,候选进入唯一
//! 发布器统一仲裁;这里不插入固定位置,也不读取中文首候选。
//!
//! 六条硬规则:
//!
//! 1. 内部英文跨度只允许完整词、可靠专名/词表词或已确认个人英文词;
//! 2. 英文前缀补全只允许出现在末端;
//! 3. 内部不足 3 字符的英文需要额外边界(隔音符/大小写/数字/标点分隔)
//!    或已确认个人英文词证据;
//! 4. 初版最多 [`MAX_MIXED_SWITCHES`] 次中英文切换;
//! 5. 每个跨度保留原始击键范围、规范词面与独立学习策略;
//! 6. 语言切换成本独立计入路径分,最终名次仍由唯一发布器决定。
//!
//! 混合记忆分三类,互不推导:英文词本身的明确确认走 `LearnEnglish`;
//! 中英切换习惯本轮不写入词库;完整混合表达的确认只落在提交事务的
//! [`LearnPolicy::MixedExplicit`] 与 `CommitIntent` 上,绝不回退成普通中文
//! 自动学习,也不能反过来证明任意中文输入偏好英文前缀。

use std::collections::HashSet;

use lueying_dict::Dictionary;
use lueying_dict::syllables;
use lueying_ranking::{LearnPolicy, Source};

use crate::Candidate;
use crate::UserDict;
use crate::perf;
use crate::features::english::{self, EnglishHit};
use crate::lexicon::{CHAR_BONUS, WORD_PENALTY, user_gain};

/// 初版允许的最大中英文切换次数。
pub const MAX_MIXED_SWITCHES: usize = 3;

/// 单次输入最多发布的混合候选条数。混合候选仍受整句硬预算约束。
const MAX_MIXED_CANDIDATES: usize = 6;
/// 每个位置按「上一跨度语言 / 已用切换数」分组的束宽。
const BEAM_PER_GROUP: usize = 6;
/// 每个起点最多保留的中文词条数。
const MAX_CHINESE_WORDS: usize = 4;
/// 一个中文词最多覆盖的音节数,与主词图共用同一上限。
const MAX_WORD_SYLLABLES: usize = crate::decoder::MAX_WORD_SYL;
/// 每个起点最多尝试的英文整词/前缀条数。
const MAX_ENGLISH_WORDS: usize = 8;
/// 末端前缀补全的召回上限。
const TERMINAL_PREFIXES: usize = 8;
/// 同一次输入最多发布几条前缀补全候选,避免补全挤掉精确混合路径。
const MAX_PREFIX_CANDIDATES: usize = 3;

/// 一次语言切换的代价(自然对数尺度,等价于 10 倍惩罚,与英文 1 个 log10 单位一致)。
const SWITCH_COST: f64 = std::f64::consts::LN_10;
/// 英文 Zipf 值(以 10 为底、每十亿词)换算为自然对数概率 `ln P` 的零点。
const ZIPF_PROB_OFFSET: f64 = 9.0;

/// 一个跨度属于哪类证据。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum MixedSpanKind {
    /// 中文词典词或用户词。
    Chinese,
    /// 英文静态整词。
    EnglishWord,
    /// 英文可靠专名/品牌。
    EnglishProper,
    /// 用户确认过的个人英文词。
    EnglishPersonal,
    /// 末端英文前缀补全。
    EnglishPrefix,
}

impl MixedSpanKind {
    fn is_english(self) -> bool {
        !matches!(self, Self::Chinese)
    }

    fn is_prefix(self) -> bool {
        matches!(self, Self::EnglishPrefix)
    }
}

/// 路径上的一个跨度。范围是原始击键字节区间,`canonical` 是独立学习/去重
/// 使用的规范词面,`learn_policy` 只描述这个跨度自己的学习行为。
#[derive(Clone, Debug, PartialEq)]
pub struct MixedSpan {
    pub range: (usize, usize),
    pub text: String,
    pub canonical: String,
    pub kind: MixedSpanKind,
    pub learn_policy: LearnPolicy,
}

impl MixedSpan {
    fn is_english(&self) -> bool {
        self.kind.is_english()
    }
}

/// 混合解码的只读拒因。
///
/// 这是诊断词汇:解码结果与不追踪时逐位相同,拒因只回答「哪条跨度/路径为什么
/// 没进候选」,供混输消融直接消费。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum MixedRefusal {
    /// 原始输入不满足混合解码的前提(太短、被隔音符包住、含非小写字母等)。
    InputRejected,
    /// 整串就是一个完整英文词:英文模块接管,混合不重复造候选。
    CompleteEnglishWhole,
    /// 整串已经是词典里的中文词:拆词混合路径不许抢走它。
    FullChineseWord,
    /// 内部不足 3 字符的英文跨度缺少边界或已确认证据。
    ShortInternalEnglish,
    /// 英文前缀只允许出现在末端。
    NonTerminalPrefix,
    /// 连续英文必须合成一个跨度,不能链式接两个英文边。
    ConsecutiveEnglish,
    /// 超过中英文切换预算。
    SwitchBudget,
    /// 束宽裁剪。
    BeamCap,
    /// 只有单语跨度的路径不是混合候选。
    PureLanguagePath,
    /// 同一文字已有更高分路径。
    DuplicateText,
    /// 末端前缀补全超出条数预算。
    PrefixCandidateBudget,
    /// 混合候选条数上限。
    CandidateLimit,
    /// 同一位置的边预算裁剪(中文词条或英文命中)。
    EdgeBudget,
}

impl MixedRefusal {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InputRejected => "input_rejected",
            Self::CompleteEnglishWhole => "complete_english_whole",
            Self::FullChineseWord => "full_chinese_word",
            Self::ShortInternalEnglish => "short_internal_english",
            Self::NonTerminalPrefix => "non_terminal_prefix",
            Self::ConsecutiveEnglish => "consecutive_english",
            Self::SwitchBudget => "switch_budget",
            Self::BeamCap => "beam_cap",
            Self::PureLanguagePath => "pure_language_path",
            Self::DuplicateText => "duplicate_text",
            Self::PrefixCandidateBudget => "prefix_candidate_budget",
            Self::CandidateLimit => "candidate_limit",
            Self::EdgeBudget => "edge_budget",
        }
    }
}

/// 一条混合解码拒因记录。
///
/// 跨度级记录带原始击键区间、跨度文字与规范词面;聚合记录(束宽、边预算、
/// 条数上限)只带次数。两类都用 `count` 汇总,便于消融对齐。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MixedTraceEvent {
    /// 拒因。
    pub reason: MixedRefusal,
    /// 原始击键区间;聚合记录为 `None`。
    pub range: Option<(usize, usize)>,
    /// 被拒的跨度文字;聚合记录为空。
    pub text: String,
    /// 规范词面或读音键;没有时为空。
    pub canonical: String,
    /// 同一原因合并的条数,至少 1。
    pub count: usize,
}

impl MixedTraceEvent {
    /// 是否按跨度身份记录(带原始击键区间)。
    pub fn is_span_level(&self) -> bool {
        self.range.is_some()
    }
}

/// 混合解码的只读追踪。
///
/// 只在显式调用 [`recall_traced`] 时构建:没有追踪时解码不分配任何诊断结构,
/// 候选列表与不追踪时逐位相同。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MixedTrace {
    events: Vec<MixedTraceEvent>,
}

impl MixedTrace {
    /// 全部拒因记录,按发生顺序。
    pub fn events(&self) -> &[MixedTraceEvent] {
        &self.events
    }

    /// 记录条数(聚合记录算一条)。
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// 没有任何拒因。
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// 某个拒因累计拒掉的条数(含聚合记录的次数)。
    pub fn counted(&self, reason: MixedRefusal) -> usize {
        self.events
            .iter()
            .filter(|event| event.reason == reason)
            .map(|event| event.count)
            .sum()
    }

    /// 跨度级记录。
    pub fn span_events(&self) -> impl Iterator<Item = &MixedTraceEvent> {
        self.events.iter().filter(|event| event.is_span_level())
    }

    fn push_span(
        &mut self,
        reason: MixedRefusal,
        range: (usize, usize),
        text: &str,
        canonical: &str,
    ) {
        self.events.push(MixedTraceEvent {
            reason,
            range: Some(range),
            text: text.to_owned(),
            canonical: canonical.to_owned(),
            count: 1,
        });
    }

    fn push_count(&mut self, reason: MixedRefusal, count: usize) {
        if count == 0 {
            return;
        }
        self.events.push(MixedTraceEvent {
            reason,
            range: None,
            text: String::new(),
            canonical: String::new(),
            count,
        });
    }
}

/// 记录一条跨度级拒因;追踪关闭时是一次 `Option` 判空。
fn note_span(
    trace: &mut Option<&mut MixedTrace>,
    reason: MixedRefusal,
    range: (usize, usize),
    text: &str,
    canonical: &str,
) {
    if let Some(trace) = trace.as_deref_mut() {
        trace.push_span(reason, range, text, canonical);
    }
}

/// 记录一条聚合拒因;追踪关闭时是一次 `Option` 判空。
fn note_count(trace: &mut Option<&mut MixedTrace>, reason: MixedRefusal, count: usize) {
    if let Some(trace) = trace.as_deref_mut() {
        trace.push_count(reason, count);
    }
}

/// 混合解码所需的只读输入。
pub struct MixedInput<'a> {
    /// 用户实际敲下的原始击键。
    pub raw: &'a str,
    /// 方案展开后的规范全拼。
    pub query: &'a str,
    /// 原始击键边界 → 查询串边界。
    pub raw_to_query: &'a [usize],
    /// 原始击键上的音节区间。
    pub segments: &'a [(usize, usize)],
    pub dict: &'a Dictionary,
    /// 已经过个人数据闸门的中文用户词视图。
    pub user: &'a UserDict,
    /// 英文个人记忆;私密或关闭暴露时为空。
    pub english_user: Option<&'a UserDict>,
}

/// 一个音节在原始串与规范串上的位置。
#[derive(Clone, Debug)]
struct Syllable {
    raw: (usize, usize),
    key: String,
}

/// 跨度图的一条边。
#[derive(Clone, Debug)]
struct Edge {
    span: MixedSpan,
    score: f64,
    lexical: bool,
}

/// 束内路径:位置、已选跨度与累计证据。
#[derive(Clone, Debug)]
struct State {
    score: f64,
    switches: usize,
    last_english: Option<bool>,
    spans: Vec<MixedSpan>,
    lexical: bool,
    has_prefix: bool,
    has_english: bool,
    has_chinese: bool,
}

/// 一次混合召回。
pub fn recall(input: &MixedInput<'_>) -> Vec<Candidate> {
    recall_traced(input, None)
}

/// 带只读追踪的混合召回。
///
/// 候选与 [`recall`] 逐位相同,唯一区别是多一份按跨度身份记录的拒因;追踪
/// 关闭时不构建任何诊断结构。
pub fn recall_traced(input: &MixedInput<'_>, trace: Option<&mut MixedTrace>) -> Vec<Candidate> {
    let states = decode(input, trace);
    let started = perf::Phase::start();
    let out = states
        .into_iter()
        .map(|state| {
            let text: String = state.spans.iter().map(|span| span.text.as_str()).collect();
            candidate_for(input.raw.len(), text, state)
        })
        .collect();
    started.done_detail(perf::DETAIL_MIXED_CANDIDATES);
    out
}

/// 解码到最终路径。候选构造与路径证据分开,测试可以直接检查每个跨度。
///
/// `trace` 只写诊断记录,不参与任何剪枝或排序决定。
fn decode(input: &MixedInput<'_>, mut trace: Option<&mut MixedTrace>) -> Vec<State> {
    let raw = input.raw;
    // 英文跨度按原始击键竞争;只接受小写字母与内部隔音符,大写和其他
    // 符号交给后续版本。
    if raw.len() < 3
        || raw.starts_with('\'')
        || raw.ends_with('\'')
        || !raw.bytes().all(|b| b.is_ascii_lowercase() || b == b'\'')
    {
        note_count(&mut trace, MixedRefusal::InputRejected, 1);
        return Vec::new();
    }
    if english::complete_word(raw, input.english_user).is_some() {
        note_span(
            &mut trace,
            MixedRefusal::CompleteEnglishWhole,
            (0, raw.len()),
            raw,
            raw,
        );
        return Vec::new();
    }
    let started = perf::Phase::start();
    let syllables = syllables_of(input);
    let full_word = !syllables.is_empty() && full_chinese_word(&syllables, input);
    started.done_detail(perf::DETAIL_MIXED_SYLLABLES);
    if syllables.is_empty() {
        // 音节分析没有产出任何可竞争的跨度:与输入不合法同属前置拒绝。
        note_count(&mut trace, MixedRefusal::InputRejected, 1);
        return Vec::new();
    }
    if full_word {
        note_span(
            &mut trace,
            MixedRefusal::FullChineseWord,
            (0, raw.len()),
            raw,
            "",
        );
        return Vec::new();
    }
    let total = input.dict.total_weight().max(1) as f64;
    let now = crate::user::now();
    let half_life = input.user.correction_half_life();
    let started = perf::Phase::start();
    let chinese = chinese_edges(&syllables, input, total, now, half_life, &mut trace);
    started.done_detail(perf::DETAIL_MIXED_EDGES);
    let dp_started = perf::Phase::start();
    let mut states: Vec<Vec<State>> = vec![Vec::new(); raw.len() + 1];
    states[0].push(State {
        score: 0.0,
        switches: 0,
        last_english: None,
        spans: Vec::new(),
        lexical: true,
        has_prefix: false,
        has_english: false,
        has_chinese: false,
    });

    for position in 0..raw.len() {
        let mut seeds = std::mem::take(&mut states[position]);
        if seeds.is_empty() {
            continue;
        }
        // 隔音符是零成本分隔边界:它不改变语言,也不进入任何跨度范围。
        if raw.as_bytes()[position] == b'\'' {
            states[position + 1].extend(seeds);
            continue;
        }
        cap_states(&mut seeds, &mut trace);
        let english = english_edges_at(position, input, &mut trace);
        for state in seeds {
            for edge in chinese.get(position).into_iter().flatten() {
                push_state(
                    &mut states[edge.span.range.1],
                    &state,
                    edge,
                    raw.len(),
                    &mut trace,
                );
            }
            for edge in &english {
                push_state(
                    &mut states[edge.span.range.1],
                    &state,
                    edge,
                    raw.len(),
                    &mut trace,
                );
            }
        }
    }

    let mut finals: Vec<State> = std::mem::take(&mut states[raw.len()]);
    let before_language_filter = finals.len();
    finals.retain(|state| state.has_chinese && state.has_english);
    // 只有单语跨度的路径本来就不是混合候选;这一条按次数汇总,不逐条刷屏。
    note_count(
        &mut trace,
        MixedRefusal::PureLanguagePath,
        before_language_filter - finals.len(),
    );
    finals.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut seen = HashSet::new();
    let mut prefixes = 0usize;
    let mut out = Vec::new();
    let mut limited = 0usize;
    for state in finals {
        if out.len() >= MAX_MIXED_CANDIDATES {
            limited += 1;
            continue;
        }
        let text: String = state.spans.iter().map(|span| span.text.as_str()).collect();
        if seen.contains(&text) {
            note_span(
                &mut trace,
                MixedRefusal::DuplicateText,
                (0, raw.len()),
                &text,
                "",
            );
            continue;
        }
        // 文字先登记再检查前缀预算,与不追踪时的顺序完全一致。
        if state.has_prefix && prefixes >= MAX_PREFIX_CANDIDATES {
            note_span(
                &mut trace,
                MixedRefusal::PrefixCandidateBudget,
                (0, raw.len()),
                &text,
                "",
            );
            seen.insert(text);
            continue;
        }
        if state.has_prefix {
            prefixes += 1;
        }
        seen.insert(text);
        out.push(state);
    }
    note_count(&mut trace, MixedRefusal::CandidateLimit, limited);
    dp_started.done_detail(perf::DETAIL_MIXED_DP);
    out
}

fn syllables_of(input: &MixedInput<'_>) -> Vec<Syllable> {
    let mut out = Vec::with_capacity(input.segments.len());
    for &(start, end) in input.segments {
        if start >= end || end > input.raw.len() {
            continue;
        }
        let Some(&query_start) = input.raw_to_query.get(start) else {
            continue;
        };
        let Some(&query_end) = input.raw_to_query.get(end) else {
            continue;
        };
        let Some(part) = input.query.get(query_start..query_end) else {
            continue;
        };
        let parts: Vec<&str> = part
            .split('\'')
            .filter(|part| !part.is_empty())
            .map(syllables::canonical)
            .collect();
        if parts.is_empty() {
            continue;
        }
        out.push(Syllable {
            raw: (start, end),
            key: parts.join("'"),
        });
    }
    out
}

/// 整串本身就是一个有词典依据的中文词时,不再构造拆词的混合路径。
///
/// 这是 Q1 的安全线:`women` 的「我们」不能被 `我`+`men` 拆开抢走首位;
/// 英文模块仍会照常召回纯英文候选,用户可以明确选择。
fn full_chinese_word(syllables: &[Syllable], input: &MixedInput<'_>) -> bool {
    let Some(first) = syllables.first() else {
        return false;
    };
    let Some(last) = syllables.last() else {
        return false;
    };
    if first.raw.0 != 0 || last.raw.1 != input.raw.len() {
        return false;
    }
    if syllables.windows(2).any(|pair| {
        !input.raw[pair[0].raw.1..pair[1].raw.0]
            .bytes()
            .all(|b| b == b'\'')
    }) {
        return false;
    }
    let key = syllables
        .iter()
        .map(|syllable| syllable.key.as_str())
        .collect::<Vec<_>>()
        .join("'");
    input
        .dict
        .lookup_exact(&key)
        .iter()
        .any(|entry| entry.freq > 0)
        || !input.user.entries(&key).is_empty()
}

fn chinese_edges(
    syllables: &[Syllable],
    input: &MixedInput<'_>,
    total: f64,
    now: u64,
    half_life: f64,
    trace: &mut Option<&mut MixedTrace>,
) -> Vec<Vec<Edge>> {
    let mut edges: Vec<Vec<Edge>> = vec![Vec::new(); input.raw.len() + 1];
    for start_index in 0..syllables.len() {
        let start = syllables[start_index].raw.0;
        let mut parts: Vec<&str> = Vec::new();
        for end_index in start_index..syllables.len().min(start_index + MAX_WORD_SYLLABLES) {
            if end_index > start_index
                && syllables[end_index - 1].raw.1 != syllables[end_index].raw.0
            {
                break;
            }
            parts.push(&syllables[end_index].key);
            let key = parts.join("'");
            let end = syllables[end_index].raw.1;
            let mut picks: Vec<Edge> = Vec::new();
            for entry in input.dict.lookup_exact(&key) {
                let chars = entry.word.chars().count().max(1) as f64;
                let score =
                    (entry.freq.max(1) as f64 / total).ln() + CHAR_BONUS * chars - WORD_PENALTY;
                picks.push(chinese_edge(
                    (start, end),
                    entry.word,
                    &key,
                    score,
                    entry.freq,
                ));
            }
            for entry in input.user.entries(&key) {
                let level = entry.level(now, half_life);
                let chars = entry.word.chars().count().max(1) as f64;
                let score =
                    (1.0 / total).ln() + CHAR_BONUS * chars - WORD_PENALTY + user_gain(level);
                picks.push(chinese_edge((start, end), &entry.word, &key, score, 0));
            }
            picks.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.span.text.cmp(&b.span.text))
            });
            let mut seen = HashSet::new();
            let before_dedupe = picks.len();
            picks.retain(|edge| seen.insert(edge.span.text.clone()));
            note_count(
                trace,
                MixedRefusal::DuplicateText,
                before_dedupe - picks.len(),
            );
            let before_budget = picks.len();
            picks.truncate(MAX_CHINESE_WORDS);
            note_count(trace, MixedRefusal::EdgeBudget, before_budget - picks.len());
            edges[start].extend(picks);
        }
        // 同一位置的中文边按分数截断,英文边由 DP 单独枚举。
        edges[start].sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.span.range.cmp(&b.span.range))
                .then_with(|| a.span.text.cmp(&b.span.text))
        });
        let before_budget = edges[start].len();
        edges[start].truncate(MAX_CHINESE_WORDS * MAX_WORD_SYLLABLES);
        note_count(
            trace,
            MixedRefusal::EdgeBudget,
            before_budget - edges[start].len(),
        );
    }
    edges
}

fn chinese_edge(range: (usize, usize), text: &str, key: &str, score: f64, freq: u64) -> Edge {
    Edge {
        span: MixedSpan {
            range,
            text: text.to_string(),
            canonical: key.to_string(),
            kind: MixedSpanKind::Chinese,
            learn_policy: LearnPolicy::Chinese,
        },
        // `freq` 只用于诊断,不参与第二条路径去重。
        score,
        lexical: freq > 0 || !text.is_empty(),
    }
}

fn english_edges_at(
    position: usize,
    input: &MixedInput<'_>,
    trace: &mut Option<&mut MixedTrace>,
) -> Vec<Edge> {
    let raw = input.raw;
    let mut edges = Vec::new();
    for end in position + 2..=raw.len() {
        let typed = &raw[position..end];
        if !typed.bytes().all(|b| b.is_ascii_lowercase()) {
            continue;
        }
        let terminal = end == raw.len();
        if let Some(hit) = english::complete_word(typed, input.english_user) {
            if terminal || typed.len() >= 3 || hit.personal || has_boundary(raw, position, end) {
                edges.push(english_edge((position, end), hit, false));
            } else {
                // 内部不足 3 字符的英文没有边界/个人证据:整词也不能成边。
                note_span(
                    trace,
                    MixedRefusal::ShortInternalEnglish,
                    (position, end),
                    &hit.word,
                    &hit.key,
                );
            }
        }
        if terminal {
            for hit in english::terminal_prefixes(typed, input.english_user, TERMINAL_PREFIXES) {
                edges.push(english_edge((position, end), hit, true));
            }
        }
    }
    edges.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.span.range.cmp(&b.span.range))
            .then_with(|| a.span.text.cmp(&b.span.text))
    });
    let mut seen = HashSet::new();
    let before_dedupe = edges.len();
    edges.retain(|edge| seen.insert((edge.span.range, edge.span.text.clone())));
    note_count(
        trace,
        MixedRefusal::DuplicateText,
        before_dedupe - edges.len(),
    );
    let before_budget = edges.len();
    edges.truncate(MAX_ENGLISH_WORDS);
    note_count(trace, MixedRefusal::EdgeBudget, before_budget - edges.len());
    edges
}

fn english_edge(range: (usize, usize), hit: EnglishHit, prefix: bool) -> Edge {
    let kind = if prefix {
        MixedSpanKind::EnglishPrefix
    } else if hit.personal {
        MixedSpanKind::EnglishPersonal
    } else if hit.proper {
        MixedSpanKind::EnglishProper
    } else {
        MixedSpanKind::EnglishWord
    };
    // `hit.score` 是以 10 为底的 Zipf 尺度(正值),必须换算到与中文词图一致的
    // 自然对数概率 `ln P` 尺度(负值),否则短英文会凭尺度差压倒合法中文词。
    let score = (hit.score - ZIPF_PROB_OFFSET) * std::f64::consts::LN_10 - WORD_PENALTY;
    Edge {
        span: MixedSpan {
            range,
            text: hit.word,
            canonical: hit.key,
            kind,
            learn_policy: LearnPolicy::EnglishExplicit,
        },
        score,
        lexical: !prefix,
    }
}

/// 内部短英文的额外边界:必须紧邻非小写字母(隔音符、数字、标点等)。
fn has_boundary(raw: &str, start: usize, end: usize) -> bool {
    let before = raw
        .get(..start)
        .and_then(|text| text.chars().next_back())
        .is_some_and(|ch| !ch.is_ascii_lowercase());
    let after = raw
        .get(end..)
        .and_then(|text| text.chars().next())
        .is_some_and(|ch| !ch.is_ascii_lowercase());
    before || after
}

fn push_state(
    target: &mut Vec<State>,
    state: &State,
    edge: &Edge,
    raw_len: usize,
    trace: &mut Option<&mut MixedTrace>,
) {
    let english = edge.span.is_english();
    // 连续英文必须合成一个跨度:否则 `chat`+`GPT` 会拆散品牌词 `ChatGPT`,
    // 英文内部的分词也不是本模块要解决的问题。
    if english && state.last_english == Some(true) {
        note_span(
            trace,
            MixedRefusal::ConsecutiveEnglish,
            edge.span.range,
            &edge.span.text,
            &edge.span.canonical,
        );
        return;
    }
    let switched = state.last_english.is_some_and(|last| last != english);
    let switches = state.switches + usize::from(switched);
    if switches > MAX_MIXED_SWITCHES {
        note_span(
            trace,
            MixedRefusal::SwitchBudget,
            edge.span.range,
            &edge.span.text,
            &edge.span.canonical,
        );
        return;
    }
    // 末端前缀已经是 `end == raw.len()` 的边;这里再防御一次内部前缀。
    if edge.span.kind.is_prefix() && edge.span.range.1 != raw_len {
        note_span(
            trace,
            MixedRefusal::NonTerminalPrefix,
            edge.span.range,
            &edge.span.text,
            &edge.span.canonical,
        );
        return;
    }
    let mut next = State {
        score: state.score + edge.score - if switched { SWITCH_COST } else { 0.0 },
        switches,
        last_english: Some(english),
        spans: state.spans.clone(),
        lexical: state.lexical && edge.lexical,
        has_prefix: state.has_prefix || edge.span.kind.is_prefix(),
        has_english: state.has_english || english,
        has_chinese: state.has_chinese || !english,
    };
    next.spans.push(edge.span.clone());
    target.push(next);
}

/// 每个位置按「上一跨度语言 + 已用切换数」分别保留束宽,避免纯中文路径把
/// 刚开始的英文跨度全部挤掉。
fn cap_states(states: &mut Vec<State>, trace: &mut Option<&mut MixedTrace>) {
    states.sort_by(|a, b| b.score.total_cmp(&a.score));
    let before = states.len();
    let mut counts = [0usize; 8];
    states.retain(|state| {
        let group = usize::from(state.last_english.unwrap_or(false)) * 4 + state.switches.min(3);
        let slot = &mut counts[group];
        if *slot >= BEAM_PER_GROUP {
            return false;
        }
        *slot += 1;
        true
    });
    note_count(trace, MixedRefusal::BeamCap, before - states.len());
}

fn candidate_for(raw_len: usize, text: String, state: State) -> Candidate {
    let mut cand = Candidate::whole(raw_len, text, state.score);
    cand.words = state.spans.iter().map(|span| span.text.clone()).collect();
    cand.consume = state.spans.len();
    cand.spans = state.spans.iter().map(|span| span.range).collect();
    cand.full = true;
    cand.trusted = false;
    cand.exact = !state.has_prefix;
    cand.sentence = false;
    cand.edits = 0;
    cand.freq = 0;
    cand.lexical_evidence = state.lexical && !state.has_prefix;
    cand.hint = Some("混合".to_string());
    cand.learn_key = Some(
        state
            .spans
            .iter()
            .map(|span| span.canonical.as_str())
            .collect::<Vec<_>>()
            .join("'"),
    );
    cand.source = Some(Source::MixedComposition);
    cand
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lueying_dict::Dictionary;

    use super::*;

    const DICT: &str = "\
我\t1000000\two
在\t800000\tzai
用\t900000\tyong
写\t500000\txie
一\t1000000\tyi
个\t900000\tge
和\t800000\the
是\t900000\tshi
你\t800000\tni
按\t300000\tan
机\t400000\tji
把\t1000000\tba
吧\t900000\tba
";

    fn dict() -> Arc<Dictionary> {
        let (dict, errors) = Dictionary::from_text(DICT);
        assert_eq!(errors, 0);
        Arc::new(dict)
    }

    fn decode_for(raw: &str, user: &UserDict, english_user: Option<&UserDict>) -> Vec<State> {
        let dict = dict();
        let segments = crate::channel::first_path(raw);
        let raw_to_query: Vec<usize> = (0..=raw.len()).collect();
        decode(
            &MixedInput {
                raw,
                query: raw,
                raw_to_query: &raw_to_query,
                segments: &segments,
                dict: &dict,
                user,
                english_user,
            },
            None,
        )
    }

    fn texts(states: &[State]) -> Vec<String> {
        states
            .iter()
            .map(|state| state.spans.iter().map(|span| span.text.as_str()).collect())
            .collect()
    }

    #[test]
    fn short_internal_english_is_rejected_without_boundary_or_memory() {
        // `he`/`in`/`an` 都是合法英文整词,但内部无边界且不足 3 字符。
        let user = UserDict::new();
        for raw in ["wohewo", "woinwo", "woanwo"] {
            let states = decode_for(raw, &user, None);
            for state in &states {
                for span in &state.spans {
                    if span.kind.is_english()
                        && span.range.1 < raw.len()
                        && raw[span.range.0..span.range.1].len() < 3
                    {
                        panic!("{raw}: short internal english span {span:?} in {state:?}");
                    }
                }
            }
        }
        // 个人确认词是可信证据,应允许内部 2 字符英文。
        let mut user = UserDict::new();
        user.learn_english("he");
        let states = decode_for("wohewo", &user, Some(&user));
        assert!(
            texts(&states).iter().any(|text| text == "我he我"),
            "{:?}",
            texts(&states)
        );
    }

    #[test]
    fn apostrophe_boundary_allows_short_internal_english() {
        let user = UserDict::new();
        let states = decode_for("wo'he'wo", &user, None);
        assert!(
            texts(&states).iter().any(|text| text == "我he我"),
            "{:?}",
            texts(&states)
        );
    }

    #[test]
    fn complete_internal_words_and_proper_names_compose() {
        let user = UserDict::new();
        let states = decode_for("wozaiyongchatgpt", &user, None);
        assert!(
            texts(&states).iter().any(|text| text == "我在用ChatGPT"),
            "{:?}",
            texts(&states)
        );
        let states = decode_for("yongrustxie", &user, None);
        assert!(
            texts(&states).iter().any(|text| text == "用Rust写"),
            "{:?}",
            texts(&states)
        );
        let states = decode_for("yigeapi", &user, None);
        assert!(
            texts(&states).iter().any(|text| text == "一个API"),
            "{:?}",
            texts(&states)
        );
    }

    #[test]
    fn english_prefix_is_terminal_only() {
        let user = UserDict::new();
        let states = decode_for("yonggoog", &user, None);
        assert!(
            texts(&states).iter().any(|text| text == "用Google"),
            "{:?}",
            texts(&states)
        );
        for state in &states {
            for span in &state.spans {
                if span.kind.is_prefix() {
                    assert_eq!(span.range.1, "yonggoog".len(), "non-terminal prefix");
                }
            }
        }
        let states = decode_for("yonggoxie", &user, None);
        assert!(
            texts(&states).iter().all(|text| !text.contains("Goo")),
            "internal prefix leaked: {:?}",
            texts(&states)
        );
    }

    #[test]
    fn switch_budget_trims_the_longest_alternation() {
        let user = UserDict::new();
        let states = decode_for("apiwoapiwo", &user, None);
        assert!(
            texts(&states).iter().any(|text| text == "API我API我"),
            "{:?}",
            states
                .iter()
                .map(|state| (texts(std::slice::from_ref(state)), &state.spans))
                .collect::<Vec<_>>()
        );
        let states = decode_for("apiwoapiwoapi", &user, None);
        assert!(
            texts(&states).iter().all(|text| text != "API我API我API"),
            "4 switches survived: {:?}",
            texts(&states)
        );
        for state in &states {
            assert!(state.switches <= MAX_MIXED_SWITCHES);
        }
    }

    #[test]
    fn spans_keep_ranges_canonical_and_learning_policy() {
        let user = UserDict::new();
        let raw = "wozaiyongchatgpt";
        let states = decode_for(raw, &user, None);
        let state = states
            .iter()
            .find(|state| {
                state
                    .spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
                    == "我在用ChatGPT"
            })
            .expect("mixed path");
        assert_eq!(state.spans.first().map(|span| span.range), Some((0, 2)));
        assert_eq!(state.spans.last().map(|span| span.range), Some((9, 16)));
        assert_eq!(
            state.spans.last().map(|span| span.canonical.as_str()),
            Some("chatgpt")
        );
        assert_eq!(
            state.spans.first().map(|span| span.learn_policy),
            Some(LearnPolicy::Chinese)
        );
        assert_eq!(
            state.spans.last().map(|span| span.learn_policy),
            Some(LearnPolicy::EnglishExplicit)
        );
        assert_eq!(
            state.spans.last().map(|span| span.kind),
            Some(MixedSpanKind::EnglishProper)
        );
        let cand = recall(&MixedInput {
            raw,
            query: raw,
            raw_to_query: &(0..=raw.len()).collect::<Vec<_>>(),
            segments: &crate::channel::first_path(raw),
            dict: &dict(),
            user: &user,
            english_user: None,
        })
        .into_iter()
        .find(|cand| cand.text == "我在用ChatGPT")
        .expect("mixed candidate");
        assert_eq!(cand.source, Some(Source::MixedComposition));
        assert_eq!(cand.learn_key.as_deref(), Some("wo'zai'yong'chatgpt"));
    }
    /// 召回签名:文字、分数位模式、跨度与切分。追踪开/关必须逐位一致。
    fn signature(cands: &[Candidate]) -> Vec<(String, u64, Vec<(usize, usize)>, Vec<String>)> {
        cands
            .iter()
            .map(|cand| {
                (
                    cand.text.clone(),
                    cand.score.to_bits(),
                    cand.spans.clone(),
                    cand.words.clone(),
                )
            })
            .collect()
    }

    /// 同一次输入:带追踪与不带追踪的召回签名必须完全相同,并返回追踪记录。
    fn traced_against_plain(raw: &str, user: &UserDict) -> MixedTrace {
        let dict = dict();
        let segments = crate::channel::first_path(raw);
        let raw_to_query: Vec<usize> = (0..=raw.len()).collect();
        let plain = recall(&MixedInput {
            raw,
            query: raw,
            raw_to_query: &raw_to_query,
            segments: &segments,
            dict: &dict,
            user,
            english_user: None,
        });
        let mut trace = MixedTrace::default();
        let traced = recall_traced(
            &MixedInput {
                raw,
                query: raw,
                raw_to_query: &raw_to_query,
                segments: &segments,
                dict: &dict,
                user,
                english_user: None,
            },
            Some(&mut trace),
        );
        assert_eq!(
            signature(&plain),
            signature(&traced),
            "{raw}: 追踪改变了召回结果"
        );
        trace
    }

    /// 开启追踪不得改变任何召回候选(全序、分数位模式、跨度与切分)。
    #[test]
    fn tracing_does_not_change_recalled_candidates() {
        let user = UserDict::new();
        for raw in [
            "wozaiyongchatgpt",
            "yonggoog",
            "yonggoxie",
            "apiwoapiwoapi",
            "wohewo",
            "he",
            "hello",
            "wo'he'wo",
        ] {
            traced_against_plain(raw, &user);
        }
    }

    /// 每条被拒的跨度/路径都有明确拒因,聚合记录只带次数。
    #[test]
    fn trace_names_why_a_span_never_became_a_candidate() {
        let user = UserDict::new();
        // 太短:整体拒绝。
        let trace = traced_against_plain("he", &user);
        assert_eq!(trace.counted(MixedRefusal::InputRejected), 1);
        assert_eq!(trace.events()[0].reason, MixedRefusal::InputRejected);
        // 整串是完整英文词:交给英文模块,混合不重复造候选。
        let trace = traced_against_plain("hello", &user);
        assert_eq!(trace.counted(MixedRefusal::CompleteEnglishWhole), 1);
        let event = trace.span_events().next().expect("跨度级拒因");
        assert_eq!(event.range, Some((0, 5)));
        assert_eq!(event.text, "hello");
        assert_eq!(event.count, 1);
        // 内部不足 3 字符的英文缺少边界:整词边被拒。
        let trace = traced_against_plain("wohewo", &user);
        assert!(
            trace.counted(MixedRefusal::ShortInternalEnglish) > 0,
            "{:?}",
            trace.events()
        );
        // 超过切换预算的路径被逐个记下。
        let trace = traced_against_plain("apiwoapiwoapi", &user);
        assert!(
            trace.counted(MixedRefusal::SwitchBudget) > 0,
            "{:?}",
            trace.events()
        );
        // 用户已学过的整串中文词:拆词混合路径必须让位。
        let mut learned = UserDict::new();
        learned.learn("wo'zai", "我在");
        let trace = traced_against_plain("wozai", &learned);
        assert_eq!(trace.counted(MixedRefusal::FullChineseWord), 1);
        // 聚合记录只带次数,不带跨度身份。
        let trace = traced_against_plain("wozaiyongchatgpt", &user);
        assert!(!trace.is_empty());
        for event in trace.events() {
            if matches!(
                event.reason,
                MixedRefusal::BeamCap
                    | MixedRefusal::EdgeBudget
                    | MixedRefusal::PureLanguagePath
                    | MixedRefusal::CandidateLimit
            ) {
                assert!(event.count >= 1, "{event:?}");
                assert_eq!(event.range, None, "{event:?}");
                assert!(event.text.is_empty(), "{event:?}");
            }
            assert!(!event.reason.as_str().is_empty());
        }
    }
}
