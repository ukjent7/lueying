//! 输入信道:把击键串读成带代价的音节单元。
//!
//! 全拼、简拼、模糊音、手误都是「用户想打某个音节,键盘上出现了这串字母」的不同读法,
//! 差别只在这种读法有多意外。这里把它们放进同一张图:`edges[i]` 是从字节位置 `i` 出发的
//! 全部单元,`cost` 是对数概率(nat)的负值。解码只跑一次,语言分减信道代价决定名次,
//! 不再有「先精确、失败了再纠错」的分支。隔音符只作硬边界,不产单元。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use lueying_dict::syllables::{
    ABBREV_DIGRAPHS, ABBREV_LETTERS, Fuzzy, SYLLABLES, canonical, expansions_scored,
    initial_alternatives_scored, is_syllable,
};

use crate::trace;

/// 每处模糊改动的代价,等同词频减半;与青简、清风及 librime/libime 同轴。
const FUZZY_COST: f64 = std::f64::consts::LN_2;
/// 整串能按全拼读完时,混入简拼单元的代价。`hen` 切成 `he` + `n` 能把「很亮」读成
/// 「和能量」,这类切分不是本意;其余输入里简拼是正常打法,代价为 0。
const ABBREV_COST: f64 = 8.0;
/// 手误代价的倍数。下面的基础代价只表达手误之间的相对常见程度。
const TYPO_SCALE: f64 = 4.0;
/// 相邻字母调换、相邻键替换、漏键、多键的基础代价。
const TYPO_SWAP: f64 = 0.30;
/// 邻键代价从 0.60 抬到 0.70:tune 第一轮坐标系搜索的胜者,开发集整句首选
/// +0.22 点、干净全拼零退步(2026-11-07,29 候选里唯一过线者)。
const TYPO_NEAR_KEY: f64 = 0.70;
const TYPO_MISSED: f64 = 0.85;
/// 多键代价从 0.85 抬到 1.00:四项正向组合实验的成员,组合后开发集 +0.41、
/// 旧用户语料各 +5、全门禁通过(2026-11-07)。
const TYPO_EXTRA: f64 = 1.00;
/// 窗口本身已是合法音节时的额外代价:打出来的字母能读通,多半不是打错。
/// 从 1.5 抬到 2.0:四项正向组合实验的成员,组合后开发集 +0.41、旧用户语料
/// 各 +5、全门禁通过(2026-11-07)。
const TYPO_VALID_WINDOW: f64 = 2.0;
/// 整串能按全拼读完时的额外代价:输入完全合法,纠错只作后备。
/// 同上,组合实验成员。
const TYPO_COMPLETE_INPUT: f64 = 2.0;
/// 最短手误窗口。两字母窗口最容易和混打缩写撞车。
const TYPO_MIN_WINDOW: usize = 2;
/// 最长手误窗口:最长音节 6 字母加一个多打的键。
const TYPO_MAX_WINDOW: usize = 7;
const MAX_SYLL_LEN: usize = 6; // zhuang / chuang

const KEY_ROWS: [&str; 3] = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];

/// 音节图上的一个单元。
#[derive(Clone, Debug)]
pub struct Unit {
    /// 规范音节,或简拼字母。
    pub text: String,
    /// 用户实际打出的音节。模糊读法与 `text` 不同:用户在原文读音下学过的词也算数。
    pub literal: String,
    pub abbrev: bool,
    /// 在原始串中的字节区间(不含两侧隔音符)。
    pub span: (usize, usize),
    /// 这种读法的代价(nat)。
    pub cost: f64,
    /// 模糊改动处数。
    pub edits: usize,
    /// 命中的模糊组位掩码。
    pub groups: u8,
    /// 由手误纠正得到:单元文本与原文不同,学习按单元文本。
    pub typo: bool,
    /// 跨界换位的后半段。两段一起进词图，不在中间生成词尾。
    pub paired: Option<Box<Unit>>,
}

pub(crate) fn contextual_typos(raw: &str) -> bool {
    raw.len() > MAX_SYLL_LEN
}

impl Unit {
    pub(crate) fn end(&self) -> usize {
        self.paired.as_ref().map_or(self.span.1, |tail| tail.span.1)
    }

    /// 这个单元(含跨界换位的后半段)是不是简拼。
    fn reads_as_initial(&self) -> bool {
        self.abbrev || self.paired.as_deref().is_some_and(|tail| tail.abbrev)
    }

    fn plain(text: String, abbrev: bool, span: (usize, usize)) -> Self {
        Self {
            literal: text.clone(),
            text,
            abbrev,
            span,
            cost: 0.0,
            edits: 0,
            groups: 0,
            typo: false,
            paired: None,
        }
    }
}

/// 一次按键的完整音节图分析。英文判断、中文解码与纠错共用这一份结果,
/// 不再各自重建音节图。
#[derive(Clone, Debug)]
pub(crate) struct Lattice {
    /// 各字节位置出发的读法单元。
    pub edges: Vec<Vec<Unit>>,
    /// 规范音节边界(见 [`canonical_bounds`])。
    pub literal_bounds: Vec<bool>,
    /// 整串能否只用全拼音节读完。
    pub complete: bool,
    /// 整串(去掉末尾隔音符)恰好是一个完整音节。
    pub single_syllable: bool,
    /// 只用完整音节读完整串的路径数,饱和计数到 `u16::MAX`。
    pub full_path_count: u16,
}

impl Lattice {
    /// 是否存在一条读完整串、且至少含一个简拼单元的路径。
    pub(crate) fn has_abbreviation_path(&self, raw: &str) -> bool {
        abbreviation_path(raw, &self.edges)
    }
}

/// 字面读法:全拼音节与简拼,不含模糊音和手误。
fn literal(raw: &str) -> Vec<Vec<Unit>> {
    let b = raw.as_bytes();
    let mut out = vec![Vec::new(); b.len() + 1];
    for pos in 0..b.len() {
        if b[pos] == b'\'' {
            continue;
        }
        // 最长音节优先,让建图枚举先走更长的词。
        for len in (1..=MAX_SYLL_LEN.min(b.len() - pos)).rev() {
            if b[pos..pos + len].contains(&b'\'') {
                continue;
            }
            if let Ok(s) = std::str::from_utf8(&b[pos..pos + len])
                && is_syllable(s)
            {
                // `lue`/`nue` 落到词库使用的 `lve`/`nve`;span 仍指原文,
                // 显示与回删不受影响。
                out[pos].push(Unit::plain(
                    canonical(s).to_string(),
                    false,
                    (pos, pos + len),
                ));
            }
        }
        if let Ok(s) = std::str::from_utf8(&b[pos..pos + 1])
            && let Some(c) = s.chars().next()
            && c.is_ascii_lowercase()
            && abbrev_letter(c)
        {
            out[pos].push(Unit::plain(s.to_string(), true, (pos, pos + 1)));
        }
        for d in ABBREV_DIGRAPHS {
            if b[pos..].starts_with(d.as_bytes()) {
                out[pos].push(Unit::plain((*d).to_string(), true, (pos, pos + 2)));
            }
        }
    }
    out
}

/// 能单独作简拼的字母:声母字母,加上零声母音节的首字母 e/o(`eqh` 读作「而且还」)。
/// 只决定建单元;整串是否算声母缩写序列仍只看 [`ABBREV_LETTERS`]。
fn abbrev_letter(c: char) -> bool {
    ABBREV_LETTERS.contains(c) || matches!(c, 'e' | 'o')
}

/// 未写出完整音节的简拼单元。
pub(crate) fn is_initial(text: &str) -> bool {
    !is_syllable(text)
        && (ABBREV_DIGRAPHS.contains(&text)
            || matches!(text.as_bytes(), [c] if abbrev_letter(*c as char)))
}

/// 只用全拼音节能否读完整串。
fn reads_as_full(raw: &str, edges: &[Vec<Unit>]) -> bool {
    let mut reach = vec![false; raw.len() + 1];
    reach[raw.len()] = true;
    for i in (0..raw.len()).rev() {
        reach[i] = if raw.as_bytes()[i] == b'\'' {
            reach[i + 1]
        } else {
            edges[i].iter().any(|e| !e.abbrev && reach[e.span.1])
        };
    }
    reach[0]
}

/// 整串能否只用全拼音节读完。
///
/// 生产路径读 [`Lattice::complete`];这个入口留给需要单独判断的测试。
#[cfg(test)]
pub fn is_complete(raw: &str) -> bool {
    reads_as_full(raw, &literal(raw))
}

/// 建音节图。`typos` 为假时不加手误单元(快捷触发键要秒出)。
///
/// 生产路径只经 [`analyze`] 建一次图;这个入口留给需要单独检查单元表的测试。
#[cfg(test)]
pub fn lattice(raw: &str, fuzzy: &Fuzzy, typos: bool) -> Vec<Vec<Unit>> {
    analyze(raw, fuzzy, typos).edges
}

/// 一次按键的完整分析:字面读法、完整拼音路径数、规范边界与展开后的音节图。
pub(crate) fn analyze(raw: &str, fuzzy: &Fuzzy, typos: bool) -> Lattice {
    let plain = literal(raw);
    let complete = reads_as_full(raw, &plain);
    let literal_bounds = canonical_bounds_from(raw, &plain);
    let full_path_count = full_path_count(raw, &plain);
    let single_syllable = single_full_syllable(raw);
    let mut edges = vec![Vec::new(); raw.len() + 1];
    for (pos, units) in plain.into_iter().enumerate() {
        for unit in units {
            spread(unit, fuzzy, complete, &mut edges[pos]);
        }
    }
    if typos {
        add_typos(raw, complete, &mut edges);
        if !complete {
            add_boundary_swaps(raw, &mut edges);
        }
    }
    Lattice {
        edges,
        literal_bounds,
        complete,
        single_syllable,
        full_path_count,
    }
}

/// 只读导出真实音节图的全部边,包括私有的手误与跨界换位边。
///
/// 这是 `PKG-20` 的只读事件入口:调用方显式构造 [`trace::EventSink`] 才记录,
/// 生产解码路径从不调用它,因此关闭门后既没有事件分配也没有额外分支。
/// `frame` 只用于把同一帧的事件分到一组;`order` 按图遍历顺序单调递增。
pub(crate) fn record_edges(
    raw: &str,
    fuzzy: &Fuzzy,
    typos: bool,
    frame: u64,
    sink: &mut trace::EventSink<'_>,
) {
    let lattice = analyze(raw, fuzzy, typos);
    let mut order = 0u32;
    for (pos, units) in lattice.edges.iter().enumerate() {
        for (variant, unit) in units.iter().enumerate() {
            let mut event_units = Vec::with_capacity(if unit.paired.is_some() { 2 } else { 1 });
            event_units.push(trace::ChannelUnit {
                syllable: unit.text.clone(),
                abbrev: unit.abbrev,
                typo: unit.typo,
                raw_start: unit.span.0,
                raw_end: unit.span.1,
            });
            let mut syllable = unit.text.clone();
            if let Some(tail) = unit.paired.as_deref() {
                event_units.push(trace::ChannelUnit {
                    syllable: tail.text.clone(),
                    abbrev: tail.abbrev,
                    typo: tail.typo,
                    raw_start: tail.span.0,
                    raw_end: tail.span.1,
                });
                syllable.push('+');
                syllable.push_str(&tail.text);
            }
            let source = if unit.paired.is_some() {
                trace::EventSource::BoundarySwap
            } else if unit.typo {
                trace::EventSource::Typo
            } else if unit.edits > 0 {
                trace::EventSource::Fuzzy
            } else if unit.abbrev {
                trace::EventSource::Abbreviation
            } else {
                trace::EventSource::Literal
            };
            let mut key = trace::EventStateKey::new(frame, unit.span.0, unit.end(), &syllable);
            key.consume_end = unit.end();
            key.source = source;
            key.variant = u16::try_from(variant).unwrap_or(u16::MAX);
            key.score_bits = unit.cost.to_bits();
            key.order = order;
            order = order.saturating_add(1);
            sink.channel(trace::ChannelLookupEvent {
                key,
                typo: unit.typo,
                fuzzy: unit.edits > 0,
                boundary_swap: unit.paired.is_some(),
                raw_start: unit.span.0,
                raw_end: unit.end(),
                syllable,
                units: event_units,
                cost: unit.cost,
                query: pos as u64,
                access: trace::EventAccess::Channel,
                scanned: 0,
                cap: 0,
                scan_truncated: lattice.full_path_count == u16::MAX,
                cap_hit: false,
                scan_complete: lattice.full_path_count != u16::MAX,
                complete: lattice.complete,
                negative: false,
            });
        }
    }
}

/// 只读便利入口:把一帧的真实音节图边收进有界事件缓冲。
///
/// 缓冲到 [`trace::EVENT_LIMIT`] 即停止并置 `overflowed()`;调用方必须把溢出
/// 当作 `Unknown`,不得在截断事件集上做肯定归因。
pub fn edge_events(raw: &str, fuzzy: &Fuzzy, typos: bool, frame: u64) -> trace::EventBuffer {
    let mut buffer = trace::EventBuffer::new();
    {
        let mut sink = trace::EventSink::new(&mut buffer);
        record_edges(raw, fuzzy, typos, frame, &mut sink);
    }
    buffer
}

/// 整串(去掉末尾隔音符)是否恰好是一个完整音节。
fn single_full_syllable(raw: &str) -> bool {
    let trimmed = raw.trim_end_matches('\'');
    !trimmed.is_empty() && !trimmed.contains('\'') && is_syllable(canonical(trimmed))
}

/// 只用完整音节读完整串的路径数;饱和到 `u16::MAX`。
fn full_path_count(raw: &str, edges: &[Vec<Unit>]) -> u16 {
    let bytes = raw.as_bytes();
    let mut counts = vec![0u32; bytes.len() + 1];
    counts[bytes.len()] = 1;
    for pos in (0..bytes.len()).rev() {
        counts[pos] = if bytes[pos] == b'\'' {
            counts[pos + 1]
        } else {
            let mut total = 0u32;
            for unit in &edges[pos] {
                if unit.abbrev || unit.typo || unit.paired.is_some() {
                    continue;
                }
                total = total.saturating_add(counts[unit.span.1]);
            }
            total.min(u32::from(u16::MAX))
        };
    }
    u16::try_from(counts[0]).unwrap_or(u16::MAX)
}

/// 是否存在一条读完整串、且至少含一个简拼单元的路径。
fn abbreviation_path(raw: &str, edges: &[Vec<Unit>]) -> bool {
    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut reach = vec![false; n + 1];
    reach[n] = true;
    for pos in (0..n).rev() {
        reach[pos] = if bytes[pos] == b'\'' {
            reach[pos + 1]
        } else {
            edges[pos].iter().any(|unit| reach[unit.end()])
        };
    }
    let mut used = vec![false; n + 1];
    for pos in (0..n).rev() {
        used[pos] = if bytes[pos] == b'\'' {
            used[pos + 1]
        } else {
            edges[pos].iter().any(|unit| {
                let end = unit.end();
                reach[end] && (unit.reads_as_initial() || used[end])
            })
        };
    }
    used[0]
}

/// 字面单元展开成它的模糊读法,自身在首位。
fn spread(mut unit: Unit, fuzzy: &Fuzzy, complete: bool, out: &mut Vec<Unit>) {
    if !unit.abbrev {
        for (text, edits, groups) in expansions_scored(&unit.text, fuzzy) {
            out.push(Unit {
                text,
                cost: FUZZY_COST * edits as f64,
                edits,
                groups,
                ..unit.clone()
            });
        }
        return;
    }
    if complete {
        unit.cost = ABBREV_COST;
    }
    let first = unit.text.chars().next().unwrap_or('\0');
    let letters = initial_alternatives_scored(first, fuzzy);
    for (letter, group) in letters.into_iter().skip(1) {
        out.push(Unit {
            text: letter.to_string(),
            cost: unit.cost + FUZZY_COST,
            edits: 1,
            groups: group,
            ..unit.clone()
        });
    }
    out.push(unit);
}

/// 查手误表:每个窗口如果是某音节的一处手误,就加一条带代价的单元。
fn add_typos(raw: &str, complete: bool, out: &mut [Vec<Unit>]) {
    let b = raw.as_bytes();
    let table = misspellings();
    let contextual = contextual_typos(raw);
    let contextual_table = contextual.then(contextual_misspellings);
    let extra = if complete { TYPO_COMPLETE_INPUT } else { 0.0 };
    for pos in 0..b.len() {
        for len in TYPO_MIN_WINDOW..=TYPO_MAX_WINDOW.min(b.len() - pos) {
            let window = &b[pos..pos + len];
            if !window.iter().all(u8::is_ascii_lowercase) {
                break;
            }
            let Ok(window) = std::str::from_utf8(window) else {
                break;
            };
            let promoted = contextual_table
                .and_then(|table| table.get(window))
                .map_or(&[][..], Vec::as_slice);
            let ordinary = table.get(window);
            if promoted.is_empty() && ordinary.is_none() {
                continue;
            }
            let valid = if is_syllable(window) {
                TYPO_VALID_WINDOW
            } else {
                0.0
            };
            let ordinary = ordinary
                .into_iter()
                .flatten()
                .filter_map(|&(syllable, cost)| {
                    if promoted.iter().any(|&(text, _)| text == syllable) {
                        return None;
                    }
                    let cost = if contextual
                        && !complete
                        && cost == TYPO_EXTRA
                        && repeated_letter(window, syllable)
                    {
                        FUZZY_COST
                    } else {
                        cost * TYPO_SCALE
                    };
                    Some((syllable, cost + valid))
                });
            for (syllable, cost) in promoted.iter().copied().chain(ordinary) {
                out[pos].push(Unit {
                    cost: cost + extra,
                    typo: true,
                    // 保留用户打出的字母，词图按纠正后的读音写学习键。
                    literal: window.to_string(),
                    ..Unit::plain(syllable.to_string(), false, (pos, pos + len))
                });
            }
        }
    }
}

type ContextualMisspellings = HashMap<&'static str, Vec<(&'static str, f64)>>;

fn contextual_misspellings() -> &'static ContextualMisspellings {
    static TABLE: OnceLock<ContextualMisspellings> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = HashMap::new();
        let syllables: HashSet<_> = SYLLABLES.iter().copied().collect();
        for &typed in SYLLABLES {
            let mut readings = Vec::new();
            if typed.ends_with('n')
                && let Some(&nasal) = syllables.get(format!("{typed}g").as_str())
            {
                readings.push((nasal, TYPO_SWAP * TYPO_SCALE));
            }
            for i in 1..typed.len() - 1 {
                if matches!(typed.as_bytes()[i], b'a' | b'e' | b'i' | b'o' | b'u' | b'v') {
                    let mut dropped = typed.to_string();
                    dropped.remove(i);
                    if let Some(&syllable) = syllables.get(dropped.as_str())
                        && !readings.iter().any(|&(known, _)| known == syllable)
                    {
                        readings.push((syllable, TYPO_NEAR_KEY * TYPO_SCALE));
                    }
                }
            }
            readings.truncate(2);
            if !readings.is_empty() {
                table.insert(typed, readings);
            }
        }
        table
    })
}

fn repeated_letter(typed: &str, intended: &str) -> bool {
    if typed.len() != intended.len() + 1 {
        return false;
    }
    let duplicate = typed
        .bytes()
        .zip(intended.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    duplicate > 0
        && typed.as_bytes()[duplicate] == typed.as_bytes()[duplicate - 1]
        && typed[duplicate + 1..] == intended[duplicate..]
}

fn add_boundary_swaps(raw: &str, out: &mut [Vec<Unit>]) {
    let bytes = raw.as_bytes();
    for (start, edges) in out.iter_mut().enumerate().take(bytes.len()) {
        let letters = bytes[start..]
            .iter()
            .take(2 * MAX_SYLL_LEN)
            .take_while(|byte| byte.is_ascii_lowercase())
            .count();
        let mut swapped = [0; 2 * MAX_SYLL_LEN];
        swapped[..letters].copy_from_slice(&bytes[start..start + letters]);
        for split in 1..letters.min(MAX_SYLL_LEN + 1) {
            if swapped[split - 1] == swapped[split] {
                continue;
            }
            swapped.swap(split - 1, split);
            let typed_left = &raw[start..start + split];
            let left = std::str::from_utf8(&swapped[..split]).expect("ASCII");
            if is_syllable(left) {
                for end in split + 1..=letters.min(split + MAX_SYLL_LEN) {
                    let typed_right = &raw[start + split..start + end];
                    let right = std::str::from_utf8(&swapped[split..end]).expect("ASCII");
                    let abbrev = right.len() == 1 && is_initial(right);
                    if !(is_syllable(right) || abbrev)
                        || (is_syllable(typed_left)
                            && (is_syllable(typed_right) || is_initial(typed_right)))
                    {
                        continue;
                    }
                    let tail = Unit {
                        typo: true,
                        literal: typed_right.to_string(),
                        ..Unit::plain(
                            canonical(right).to_string(),
                            abbrev,
                            (start + split, start + end),
                        )
                    };
                    edges.push(Unit {
                        cost: TYPO_SWAP * TYPO_SCALE,
                        typo: true,
                        literal: typed_left.to_string(),
                        paired: Some(Box::new(tail)),
                        ..Unit::plain(canonical(left).to_string(), false, (start, start + split))
                    });
                }
            }
            swapped.swap(split - 1, split);
        }
    }
}

/// 手误表:打出来的字母串 → 想打的音节及基础代价。按「想打的 → 打出的」方向生成,
/// 与真实信道同向;全部音节只枚举一次,查询时每个窗口一次哈希。
fn misspellings() -> &'static HashMap<String, Vec<(&'static str, f64)>> {
    static TABLE: OnceLock<HashMap<String, Vec<(&'static str, f64)>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: HashMap<String, Vec<(&'static str, f64)>> = HashMap::new();
        for &syllable in SYLLABLES {
            // 模糊音是用户的发音习惯,有自己的代价和开关,不算手误。
            let accents = expansions_scored(syllable, &Fuzzy::auto());
            for (typed, cost) in slips(syllable) {
                if typed.len() < 2 || accents.iter().any(|accent| accent.0 == typed) {
                    continue;
                }
                let intended = table.entry(typed).or_default();
                match intended.iter_mut().find(|(known, _)| *known == syllable) {
                    Some(found) => found.1 = found.1.min(cost),
                    None => intended.push((syllable, cost)),
                }
            }
        }
        table
    })
}

fn letters(bytes: Vec<u8>) -> String {
    bytes.into_iter().map(char::from).collect()
}

/// 一个音节的全部单处手误。
fn slips(syllable: &str) -> Vec<(String, f64)> {
    let b = syllable.as_bytes();
    let mut out = Vec::new();
    for i in 0..b.len() {
        if i + 1 < b.len() && b[i] != b[i + 1] {
            let mut typed = b.to_vec();
            typed.swap(i, i + 1);
            if i == 0 && matches!(&syllable[..2], "zh" | "ch" | "sh") {
                for j in 2..b.len() - 1 {
                    if typed[j] != typed[j + 1] {
                        let mut twice = typed.clone();
                        twice.swap(j, j + 1);
                        let twice = letters(twice);
                        if !is_syllable(&twice) {
                            out.push((twice, 2.0 * TYPO_SWAP));
                        }
                    }
                }
            }
            out.push((letters(typed), TYPO_SWAP));
        }
        for (key, cost) in confusable(char::from(b[i])) {
            let mut typed = b.to_vec();
            typed[i] = key as u8;
            out.push((letters(typed), cost));
        }
        let mut typed = b.to_vec();
        typed.remove(i);
        out.push((letters(typed), TYPO_MISSED));
    }
    // 多打的键落在前后字母的邻键上,或者同一个键连按两次。
    for i in 0..=b.len() {
        let around = [i.checked_sub(1).map(|at| b[at]), b.get(i).copied()];
        for letter in around.into_iter().flatten() {
            let letter = char::from(letter);
            for key in neighbors(letter).into_iter().chain([letter]) {
                let mut typed = b.to_vec();
                typed.insert(i, key as u8);
                out.push((letters(typed), TYPO_EXTRA));
            }
        }
    }
    out
}

/// 某键容易被打成哪些键。n/l、f/h、r/l 属于模糊音,不在这里重复。
fn confusable(c: char) -> Vec<(char, f64)> {
    let phonetic: &[(char, f64)] = match c {
        'z' => &[('c', 0.35), ('s', 0.40)],
        'c' => &[('z', 0.35), ('s', 0.35)],
        's' => &[('z', 0.40), ('c', 0.35), ('x', 0.40)],
        'b' => &[('p', 0.40)],
        'p' => &[('b', 0.40)],
        'd' => &[('t', 0.40)],
        't' => &[('d', 0.40)],
        'g' => &[('k', 0.40)],
        'k' => &[('g', 0.40)],
        'j' => &[('q', 0.45)],
        'q' => &[('j', 0.45)],
        _ => &[],
    };
    let mut out = phonetic.to_vec();
    for key in neighbors(c) {
        if !out.iter().any(|(known, _)| *known == key) {
            out.push((key, TYPO_NEAR_KEY));
        }
    }
    out
}

/// 物理相邻的键:三排错开半格,距离不超过约一个键宽。
fn neighbors(c: char) -> Vec<char> {
    let Some((row, col)) = position(c) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (other_row, keys) in KEY_ROWS.iter().enumerate() {
        if other_row.abs_diff(row) > 1 {
            continue;
        }
        for (other_col, key) in keys.chars().enumerate() {
            let dx = x(row, col) - x(other_row, other_col);
            let dy = row as f32 - other_row as f32;
            if key != c && (dx * dx + dy * dy).sqrt() <= 1.15 {
                out.push(key);
            }
        }
    }
    out
}

fn position(c: char) -> Option<(usize, usize)> {
    KEY_ROWS
        .iter()
        .enumerate()
        .find_map(|(row, keys)| keys.chars().position(|key| key == c).map(|col| (row, col)))
}

fn x(row: usize, col: usize) -> f32 {
    col as f32 + row as f32 * 0.5
}

/// 判断当前输入是否为声母/简拼缩写序列。
///
/// 允许包含隔音符 `'` 与合法的简拼声母字母(含 zh/ch/sh)。
/// 当用户输入连续声母简拼(如 `wsm`、`hngydm`、`bswszh`)时返回 true。
pub fn is_abbrev_sequence(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let b = raw.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < b.len() {
        if b[i] == b'\'' {
            i += 1;
            continue;
        }
        if i + 1 < b.len() && (b[i] == b'z' || b[i] == b'c' || b[i] == b's') && b[i + 1] == b'h' {
            i += 2;
            count += 1;
            continue;
        }
        let ch = b[i] as char;
        if ch.is_ascii_lowercase() && ABBREV_LETTERS.contains(ch) {
            i += 1;
            count += 1;
        } else {
            return false;
        }
    }
    count >= 2
}

/// 无候选时的回删粒度:按最长音节贪心走一遍图。
pub fn first_path(raw: &str) -> Vec<(usize, usize)> {
    greedy_path(raw, &literal(raw))
}

/// 按最长音节贪心切一遍给定音节图。
fn greedy_path(raw: &str, edges: &[Vec<Unit>]) -> Vec<(usize, usize)> {
    // 先算「这个位置还能不能走到串尾」,贪心只在走得通的分叉上选。
    //
    // 旧实现取最长边,走不动就 `pos += 1` 静默丢字节:`shangu`(shan+gu) 会被
    // 切成 `shang` 加一个悬空的 `u`。丢掉的字节不进任何区间,于是学习键少一段
    // (`shangu` 与 `shang` 同键)、回删粒度把它当不可删的尾巴、
    // `canonical_bounds` 缺一个边界。全量两音节穷举里这类形态有 1,554 处。
    let mut ok = vec![false; raw.len() + 1];
    ok[raw.len()] = true;
    for pos in (0..raw.len()).rev() {
        ok[pos] = if raw.as_bytes()[pos] == b'\'' {
            ok[pos + 1]
        } else {
            edges[pos].iter().any(|e| ok[e.span.1])
        };
    }
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < raw.len() {
        if raw.as_bytes()[pos] == b'\'' {
            pos += 1;
            continue;
        }
        match edges[pos].iter().find(|e| ok[e.span.1]) {
            Some(e) => {
                out.push(e.span);
                pos = e.span.1;
            }
            // 整串确实拼不出来(末尾多打一个辅音之类):跳过这个字节,与旧行为
            // 一致 —— 不因为一个坏字节把后面的音节一起丢掉。
            None => pos += 1,
        }
    }
    out
}

/// An alternate is weaker when it only recycles a complete syllable's consonant
/// and written rime as an initial plus a separate vowel syllable.
pub(crate) fn splits_into_initials(
    raw: &str,
    reference: &[(usize, usize)],
    alternate: &[(usize, usize)],
) -> bool {
    if alternate.len() <= reference.len() {
        return false;
    }
    let mut parts = alternate.iter().copied();
    for &(start, end) in reference {
        let Some((from, mid)) = parts.next() else {
            return false;
        };
        if start != from || from >= mid || mid > end {
            return false;
        }
        if mid == end {
            continue;
        }
        if parts.next() != Some((mid, end)) {
            return false;
        }
        let (Some(initial), Some(rime), Some(syllable)) =
            (raw.get(start..mid), raw.get(mid..end), raw.get(start..end))
        else {
            return false;
        };
        // 单键元音也常是干脆的简拼(如「啊」),y/w 只是零声母的拼写,都保留歧义。
        if !is_initial(initial)
            || matches!(initial, "y" | "w")
            || rime.len() == 1
            || !rime.starts_with(['a', 'e', 'o'])
            || !is_syllable(rime)
            || !is_syllable(syllable)
        {
            return false;
        }
    }
    parts.next().is_none()
}

/// 用户输入的规范音节边界:`bounds[p]` 为真表示某条规范读法恰好在 `p` 结束,末尾恒为真。
/// 简拼单元的消费终点必须落在这里,才能给学习加分;切进完整音节内部的前缀读法不算。
///
/// 生产路径直接用 [`Analyzed::literal_bounds`],不在解码时重算;这份独立实现只留给测试逐位对照。
#[cfg(test)]
pub fn canonical_bounds(raw: &str) -> Vec<bool> {
    canonical_bounds_from(raw, &literal(raw))
}

/// 给定音字图时的规范音节边界;避免为此重建第二份字面音节图。
fn canonical_bounds_from(raw: &str, edges: &[Vec<Unit>]) -> Vec<bool> {
    let mut out = vec![false; raw.len() + 1];
    out[raw.len()] = true;
    for (_, end) in greedy_path(raw, edges) {
        out[end] = true;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(raw: &str, pos: usize, text: &str) -> Option<Unit> {
        lattice(raw, &Fuzzy::auto(), true)[pos]
            .iter()
            .find(|unit| unit.text == text)
            .cloned()
    }

    #[test]
    fn swapped_letters_read_as_the_intended_syllable() {
        let edges = lattice("hoa", &Fuzzy::auto(), true);
        let unit = edges[0]
            .iter()
            .find(|unit| unit.text == "hao" && unit.span == (0, 3))
            .expect("hoa 读作 hao");
        assert!(unit.typo);
        assert!(unit.cost > 0.0);
    }

    #[test]
    fn exact_syllables_cost_nothing() {
        let unit = reads("nihao", 2, "hao").expect("hao 是合法音节");
        assert!(!unit.typo);
        assert_eq!(unit.cost, 0.0);
    }

    #[test]
    fn fuzzy_and_typo_share_one_scale() {
        let fuzzy = reads("zi", 0, "zhi").expect("zi 模糊到 zhi");
        assert_eq!(fuzzy.edits, 1);
        assert!(!fuzzy.typo);
        assert!((fuzzy.cost - FUZZY_COST).abs() < 1e-9);
    }

    #[test]
    fn abbreviations_are_free_unless_the_input_is_complete() {
        let mixed = literal("nh");
        assert!(!reads_as_full("nh", &mixed));
        assert_eq!(reads("nh", 1, "h").map(|unit| unit.cost), Some(0.0));
        assert_eq!(
            reads("hen", 2, "n").map(|unit| unit.cost),
            Some(ABBREV_COST)
        );
    }

    #[test]
    fn vowel_initials_read_as_abbreviations() {
        let edges = lattice("eqh", &Fuzzy::auto(), true);
        assert!(edges[0].iter().any(|unit| unit.abbrev && unit.text == "e"));
        let edges = lattice("oq", &Fuzzy::auto(), true);
        assert!(edges[0].iter().any(|unit| unit.abbrev && unit.text == "o"));
        assert!(!is_abbrev_sequence("eqh"));
    }

    #[test]
    fn apostrophes_stop_typo_windows() {
        let edges = lattice("ho'a", &Fuzzy::auto(), true);
        assert!(edges[0].iter().all(|unit| unit.span.1 <= 2));
    }
    #[test]
    fn only_implicit_initials_inside_a_complete_syllable_are_dominated() {
        assert!(splits_into_initials(
            "gaiyx",
            &[(0, 3), (3, 4), (4, 5)],
            &[(0, 1), (1, 3), (3, 4), (4, 5)]
        ));
        assert!(!splits_into_initials("xian", &[(0, 4)], &[(0, 2), (2, 4)]));
        assert!(!splits_into_initials(
            "g'aiyx",
            &[(0, 4), (4, 5), (5, 6)],
            &[(0, 1), (2, 4), (4, 5), (5, 6)]
        ));
        assert!(!splits_into_initials(
            "nanjing",
            &[(0, 3), (3, 7)],
            &[(0, 1), (1, 4), (4, 7)]
        ));
        assert!(!splits_into_initials("da", &[(0, 2)], &[(0, 1), (1, 2)]));
        assert!(!splits_into_initials("shuo", &[(0, 4)], &[(0, 1), (1, 4)]));
        assert!(!splits_into_initials("yan", &[(0, 3)], &[(0, 1), (1, 3)]));
    }

    /// 暴力枚举完整音节路径数,给动态规划做对照。
    fn brute_path_count(raw: &str, edges: &[Vec<Unit>]) -> u64 {
        fn walk(raw: &str, edges: &[Vec<Unit>], pos: usize) -> u64 {
            if pos == raw.len() {
                return 1;
            }
            if raw.as_bytes()[pos] == b'\'' {
                return walk(raw, edges, pos + 1);
            }
            edges[pos]
                .iter()
                .filter(|unit| !unit.abbrev && !unit.typo && unit.paired.is_none())
                .map(|unit| walk(raw, edges, unit.span.1))
                .sum()
        }
        walk(raw, edges, 0)
    }

    #[test]
    fn analyze_matches_the_legacy_graph_helpers() {
        let fuzzy = Fuzzy::auto();
        for raw in [
            "",
            "ba",
            "zmb",
            "zenmeb",
            "wojintiantianqihenbucuo",
            "haoyangmaozhendehaoshuang",
            "hoa",
            "ni'hao",
            "g'aiyx",
            "code",
            "cuo'de",
        ] {
            let analysis = analyze(raw, &fuzzy, true);
            assert_eq!(analysis.complete, is_complete(raw), "{raw}");
            assert_eq!(analysis.literal_bounds, canonical_bounds(raw), "{raw}");
            let legacy = lattice(raw, &fuzzy, true);
            assert_eq!(analysis.edges.len(), legacy.len(), "{raw}");
            for (analyzed, legacy) in analysis.edges.iter().zip(&legacy) {
                assert_eq!(analyzed.len(), legacy.len(), "{raw}");
                for (a, b) in analyzed.iter().zip(legacy) {
                    assert_eq!(a.text, b.text, "{raw}");
                    assert_eq!(a.span, b.span, "{raw}");
                    assert_eq!(a.cost, b.cost, "{raw}");
                    assert_eq!(a.abbrev, b.abbrev, "{raw}");
                    assert_eq!(a.typo, b.typo, "{raw}");
                    assert_eq!(a.groups, b.groups, "{raw}");
                }
            }
        }
    }

    #[test]
    fn full_path_count_matches_brute_force_and_saturates() {
        let fuzzy = Fuzzy::auto();
        for raw in ["", "ba", "ni'hao", "nihaoma", "zenmeban", "code"] {
            let analysis = analyze(raw, &fuzzy, true);
            let expected = brute_path_count(raw, &literal(raw));
            assert_eq!(
                u64::from(analysis.full_path_count),
                expected.min(u64::from(u16::MAX))
            );
        }
        // `xian` 有 `xian` / `xi + an` 两种完整读法;重复多次后必须饱和而不是溢出。
        let long = "xian".repeat(20);
        let analysis = analyze(&long, &fuzzy, true);
        assert_eq!(analysis.full_path_count, u16::MAX);
    }

    #[test]
    fn single_syllable_and_abbreviation_paths_are_explicit() {
        let fuzzy = Fuzzy::auto();
        assert!(analyze("ba", &fuzzy, true).single_syllable);
        assert!(analyze("ba'", &fuzzy, true).single_syllable);
        assert!(!analyze("b", &fuzzy, true).single_syllable);
        assert!(!analyze("ni'hao", &fuzzy, true).single_syllable);

        assert!(analyze("zmb", &fuzzy, true).has_abbreviation_path("zmb"));
        assert!(analyze("zenmeb", &fuzzy, true).has_abbreviation_path("zenmeb"));
        // `yi`/`ni` 的剩余字节没有可用单元,不存在含简拼的完整路径。
        assert!(!analyze("yi", &fuzzy, true).has_abbreviation_path("yi"));
        assert!(!analyze("ni", &fuzzy, true).has_abbreviation_path("ni"));
    }
}
