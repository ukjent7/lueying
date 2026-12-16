//! `LYCI`:把 `LYCM v1` 的字符回退链提前编译成稀疏回退自动机。
//!
//! 原模型的每次查询是「从最高阶逐级探测,失败就退一阶」;自动机把这一步改成
//! 「当前状态直接查边,没边就按 `fail` 退一层」。`fail` 已经跳过没有状态的中间
//! 历史,`next` 已经把「消费一个字符之后最长仍有效的状态」算好,因此单次推进不再
//! 需要多轮哈希探测。
//!
//! 文件布局(全部小端):128 字节头 + `state_count` 个 16 字节状态行 +
//! `edge_count` 个 8 字节转移行 + 65,536 项 8 字节 unigram 表。所有字段都按固定
//! 宽度整数读取,绝不把 mmap 字节当成结构体引用(未对齐访问既是 UB 也无法校验)。

use super::{CharHistory, END, SCALE};
use memmap2::Mmap;
use std::{fs::File, io, path::Path};

/// 自动机状态编号。0 是 ROOT。
pub type StateId = u32;
/// 空历史:没有任何有效预测后缀时的状态。
pub const ROOT: StateId = 0;
/// 「没有状态」。只在构建期使用,运行时不会写进文件。
pub const NO_STATE: StateId = u32::MAX;
/// 未知字分值,单位 `1/1024 nat`。与 v1 的 `-20.` 逐位相同。
pub const UNK_Q: i32 = -20 * 1024;

pub const MAGIC: &[u8; 8] = b"LYCI\x01\x05\x00\x00";
/// 固定头部长度。
pub const HEADER: usize = 128;
/// 状态行长度。
pub(crate) const STATE_ROW: usize = 16;
/// 转移行长度。
pub(crate) const EDGE_ROW: usize = 8;
/// unigram 表项长度。
pub(crate) const UNIGRAM_ROW: usize = 8;
/// unigram 直接表项数:`u16` 全量,512KiB。
pub const UNIGRAM_COUNT: usize = 65_536;
/// 状态的最大深度(四字历史)。
pub const MAX_DEPTH: u8 = 4;

/// 一次推进的结果。`next` 是消费 `token` 之后最长的有效预测状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub next: StateId,
    pub logp_q: i32,
    pub order: u8,
}

/// 整词推进的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WordStep {
    pub next: StateId,
    pub logp_q: i32,
}

/// 一条直接转移:消费 `token` 落到 `next`,分值 `logp_q`(1/1024 nat)。
///
/// 批量评分要拿整个出边集合与词首求交,所以这里按行号暴露转移行;顺序与
/// [`CharAutomaton::direct`] 的二分一致(同一状态内 `token` 严格升序)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    pub token: u16,
    pub logp_q: i32,
    pub next: StateId,
}

/// 校验过的偏移量。所有区间都用 `u64` 做过 `checked_add`/`checked_mul`。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    state_count: u32,
    edge_count: u32,
    states: usize,
    edges: usize,
    unigrams: usize,
    length: usize,
}

impl Layout {
    /// 由两个计数算出固定布局:头 + 状态行 + 转移行 + unigram 表。
    ///
    /// 所有乘法与加法都走 `checked_*`,溢出即拒绝(损坏的头不能靠回绕碰巧通过)。
    pub(crate) fn plan(state_count: u32, edge_count: u32) -> Option<Self> {
        let states = HEADER as u64;
        let states_end =
            states.checked_add(u64::from(state_count).checked_mul(STATE_ROW as u64)?)?;
        let unigrams =
            states_end.checked_add(u64::from(edge_count).checked_mul(EDGE_ROW as u64)?)?;
        let length =
            unigrams.checked_add((UNIGRAM_COUNT as u64).checked_mul(UNIGRAM_ROW as u64)?)?;
        Some(Self {
            state_count,
            edge_count,
            states: usize::try_from(states).ok()?,
            edges: usize::try_from(states_end).ok()?,
            unigrams: usize::try_from(unigrams).ok()?,
            length: usize::try_from(length).ok()?,
        })
    }

    pub(crate) fn length(self) -> usize {
        self.length
    }

    pub(crate) fn states_at(self) -> usize {
        self.states
    }

    pub(crate) fn edges_at(self) -> usize {
        self.edges
    }

    pub(crate) fn unigrams_at(self) -> usize {
        self.unigrams
    }
}

/// 一行的解码结果,只在内部使用。
#[derive(Clone, Copy, Debug, Default)]
struct StateRow {
    edge_begin: u32,
    edge_end: u32,
    fail: u32,
    backoff_q: i16,
    depth: u8,
}

#[derive(Clone, Copy, Debug)]
struct EdgeRow {
    token: u16,
    logp_q: i16,
    next: u32,
}

#[derive(Clone, Copy, Debug)]
struct UnigramRow {
    logp_q: i16,
    present: u16,
    next: u32,
}

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid conditional index")
}

#[inline]
fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

#[inline]
fn i16_at(bytes: &[u8], at: usize) -> i16 {
    i16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

#[inline]
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

#[inline]
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// 头部与 payload 校验。构建器写完文件后先跑同一份校验,再原子替换。
///
/// 除了魔数、版本、长度、CRC32,还逐行检查状态行与转移行的结构:边区间落在
/// `edge_count` 内、同一状态的 token 严格递增、`fail` 指向更浅的状态、`next` 指向
/// 合法状态。这样运行时的每次访问都只需要一次越界比较。
pub(crate) fn validate(
    bytes: &[u8],
    source_revision: u64,
    source_length: u64,
) -> io::Result<Layout> {
    if bytes.len() < HEADER || !bytes.starts_with(MAGIC) {
        return Err(bad());
    }
    if u64_at(bytes, 8) != source_revision || u64_at(bytes, 16) != source_length {
        return Err(bad());
    }
    let state_count = u32_at(bytes, 24);
    let edge_count = u32_at(bytes, 28);
    let states_at = u64_at(bytes, 32);
    let edges_at = u64_at(bytes, 40);
    let unigrams_at = u64_at(bytes, 48);
    let file_length = u64_at(bytes, 56);
    let payload_crc = u32_at(bytes, 64);
    let flags = u32_at(bytes, 68);
    if flags != 0
        || state_count == 0
        // 头部保留区必须全零:给后续版本留位置,也顺便拒绝被填充过垃圾的文件。
        || bytes[72..HEADER].iter().any(|&b| b != 0)
    {
        return Err(bad());
    }
    let layout = Layout::plan(state_count, edge_count).ok_or_else(bad)?;
    if states_at != layout.states as u64
        || edges_at != layout.edges as u64
        || unigrams_at != layout.unigrams as u64
        || file_length != layout.length as u64
        || file_length != bytes.len() as u64
    {
        return Err(bad());
    }
    if crc32fast::hash(&bytes[HEADER..]) != payload_crc {
        return Err(bad());
    }
    validate_rows(bytes, layout)?;
    Ok(layout)
}

fn validate_rows(bytes: &[u8], layout: Layout) -> io::Result<()> {
    let state_row = |id: u32| -> StateRow {
        let at = layout.states + id as usize * STATE_ROW;
        StateRow {
            edge_begin: u32_at(bytes, at),
            edge_end: u32_at(bytes, at + 4),
            fail: u32_at(bytes, at + 8),
            backoff_q: i16_at(bytes, at + 12),
            depth: bytes[at + 14],
        }
    };
    let edge_row = |i: usize| -> EdgeRow {
        let at = layout.edges + i * EDGE_ROW;
        EdgeRow {
            token: u16_at(bytes, at),
            logp_q: i16_at(bytes, at + 2),
            next: u32_at(bytes, at + 4),
        }
    };
    // ROOT:无直接边、回退权为 0、深度 0。它的后继全在 unigram 直接表里。
    let root = state_row(ROOT);
    if root.depth != 0
        || root.backoff_q != 0
        || root.edge_begin != 0
        || root.edge_end != 0
        || root.fail != ROOT
    {
        return Err(bad());
    }
    for id in 1..layout.state_count {
        let row = state_row(id);
        if row.depth == 0
            || row.depth > MAX_DEPTH
            || row.edge_begin > row.edge_end
            || row.edge_end > layout.edge_count
            || row.fail >= layout.state_count
            || state_row(row.fail).depth >= row.depth
        {
            return Err(bad());
        }
        let mut last: Option<u16> = None;
        for i in row.edge_begin as usize..row.edge_end as usize {
            let edge = edge_row(i);
            if edge.next >= layout.state_count || last.is_some_and(|token| token >= edge.token) {
                return Err(bad());
            }
            last = Some(edge.token);
        }
    }
    for token in 0..UNIGRAM_COUNT {
        if u32_at(bytes, layout.unigrams + token * UNIGRAM_ROW + 4) >= layout.state_count {
            return Err(bad());
        }
    }
    Ok(())
}

/// 只读映射的 `LYCI` 自动机。
pub struct CharAutomaton {
    mmap: Mmap,
    layout: Layout,
}

impl CharAutomaton {
    /// 映射并校验索引。`source_revision`/`source_length` 必须来自同一份 `LYCM v1`,
    /// 否则视为版本不匹配(索引是那份文件的派生,不能混配)。
    pub fn open(path: &Path, source_revision: u64, source_length: u64) -> io::Result<Self> {
        // SAFETY: 与 LYCM/LYCL 相同,文件只能整体替换(rename),不就地改写。
        let mmap = unsafe { Mmap::map(&File::open(path)?)? };
        let layout = validate(&mmap, source_revision, source_length)?;
        Ok(Self { mmap, layout })
    }

    pub fn state_count(&self) -> u32 {
        self.layout.state_count
    }

    pub fn edge_count(&self) -> u32 {
        self.layout.edge_count
    }

    /// 映射长度(文件字节数)。不是常驻内存的精确值。
    pub fn mapped_bytes(&self) -> usize {
        self.layout.length
    }

    #[inline]
    fn state_row(&self, state: StateId) -> StateRow {
        // 构建期已校验;越界只可能来自损坏的映射,按 ROOT 处理。
        if state >= self.layout.state_count {
            return StateRow::default();
        }
        let at = self.layout.states + state as usize * STATE_ROW;
        StateRow {
            edge_begin: u32_at(&self.mmap, at),
            edge_end: u32_at(&self.mmap, at + 4),
            fail: u32_at(&self.mmap, at + 8),
            backoff_q: i16_at(&self.mmap, at + 12),
            depth: self.mmap[at + 14],
        }
    }

    #[inline]
    fn edge_row(&self, index: usize) -> EdgeRow {
        let at = self.layout.edges + index * EDGE_ROW;
        EdgeRow {
            token: u16_at(&self.mmap, at),
            logp_q: i16_at(&self.mmap, at + 2),
            next: u32_at(&self.mmap, at + 4),
        }
    }

    #[inline]
    fn unigram_row(&self, token: u16) -> UnigramRow {
        let at = self.layout.unigrams + token as usize * UNIGRAM_ROW;
        UnigramRow {
            logp_q: i16_at(&self.mmap, at),
            present: u16_at(&self.mmap, at + 2),
            next: u32_at(&self.mmap, at + 4),
        }
    }

    /// 历史对应的有效预测状态:从 ROOT 开始按「最老 → 最近」重放。
    ///
    /// 每条历史最多推进四次,不需要额外的历史指纹映射。
    pub fn state_for_history(&self, history: CharHistory) -> StateId {
        let len = (history.len as usize).min(4);
        let mut state = ROOT;
        for i in (0..len).rev() {
            state = self.step(state, history.tokens[i]).next;
        }
        state
    }

    /// 去掉最老字符后最长仍有效的历史。
    #[inline]
    pub fn fail(&self, state: StateId) -> StateId {
        if state == ROOT {
            return ROOT;
        }
        let fail = self.state_row(state).fail;
        if fail < self.layout.state_count {
            fail
        } else {
            ROOT
        }
    }

    /// 该历史的回退权,单位 `1/1024 nat`。ROOT 为 0。
    #[inline]
    pub fn backoff_q(&self, state: StateId) -> i32 {
        if state >= self.layout.state_count {
            return 0;
        }
        i32::from(self.state_row(state).backoff_q)
    }

    /// 该历史的长度(0–4)。
    #[inline]
    pub fn depth(&self, state: StateId) -> u8 {
        if state >= self.layout.state_count {
            return 0;
        }
        self.state_row(state).depth
    }

    /// 直接后继(不回退)。ROOT 走 unigram 直接表。
    #[inline]
    pub fn direct(&self, state: StateId, token: u16) -> Option<Step> {
        if state == ROOT {
            let row = self.unigram_row(token);
            return (row.present != 0).then_some(Step {
                next: row.next,
                logp_q: i32::from(row.logp_q),
                order: 1,
            });
        }
        let row = self.state_row(state);
        let (begin, end) = (row.edge_begin as usize, row.edge_end as usize);
        let order = row.depth + 1;
        let hit = |edge: EdgeRow| {
            Some(Step {
                next: edge.next,
                logp_q: i32::from(edge.logp_q),
                order,
            })
        };
        if end <= begin {
            return None;
        }
        if end - begin <= 8 {
            for i in begin..end {
                let edge = self.edge_row(i);
                if edge.token == token {
                    return hit(edge);
                }
                if edge.token > token {
                    return None;
                }
            }
            return None;
        }
        let (mut lo, mut hi) = (begin, end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let edge = self.edge_row(mid);
            if edge.token < token {
                lo = mid + 1;
            } else if edge.token > token {
                hi = mid;
            } else {
                return hit(edge);
            }
        }
        None
    }

    /// 该状态的直接转移行数。ROOT 的直接后继在 unigram 表里,不算出边。
    #[inline]
    pub fn edge_len(&self, state: StateId) -> usize {
        if state == ROOT || state >= self.layout.state_count {
            return 0;
        }
        let row = self.state_row(state);
        row.edge_end.saturating_sub(row.edge_begin) as usize
    }

    /// 第 `index` 条直接转移(从 0 起)。越界或 ROOT 返回 None。
    #[inline]
    pub fn edge(&self, state: StateId, index: usize) -> Option<Edge> {
        if index >= self.edge_len(state) {
            return None;
        }
        let row = self.state_row(state);
        let edge = self.edge_row(row.edge_begin as usize + index);
        Some(Edge {
            token: edge.token,
            logp_q: i32::from(edge.logp_q),
            next: edge.next,
        })
    }

    /// 推进一个模型 token:直接命中,或沿 `fail` 累计回退权后命中,或未知。
    #[inline]
    pub fn step(&self, mut state: StateId, token: u16) -> Step {
        let mut back = 0i32;
        loop {
            if let Some(mut hit) = self.direct(state, token) {
                hit.logp_q += back;
                return hit;
            }
            if state == ROOT {
                return Step {
                    next: ROOT,
                    logp_q: back + UNK_Q,
                    order: 0,
                };
            }
            back += self.backoff_q(state);
            state = self.fail(state);
        }
    }

    /// 整词推进。非基本汉字的 token 沿用 v1 的路径:回到 ROOT 并记未知分。
    ///
    /// `END` 是显式模型 token,应由 [`Self::step`] 单独推进;这里把它当普通非汉字
    /// 处理,与 v1 `advance` 对它的行为逐位一致。
    #[inline]
    pub fn score_word(&self, mut state: StateId, tokens: &[u16]) -> WordStep {
        let mut logp_q = 0i32;
        for &token in tokens {
            if !(0x4e00..=0x9fff).contains(&token) {
                state = ROOT;
                logp_q += UNK_Q;
                continue;
            }
            let step = self.step(state, token);
            state = step.next;
            logp_q += step.logp_q;
        }
        WordStep {
            next: state,
            logp_q,
        }
    }

    /// 句末分:与 `ConditionalModel::end_of_clause` 逐位相同。
    #[inline]
    pub fn end_of_clause(&self, history: CharHistory) -> f64 {
        self.end_of_clause_at(self.state_for_history(history))
    }

    /// 已经把历史换成本状态时的句末分。批量路径只留结束状态,不再保留四字历史。
    #[inline]
    pub fn end_of_clause_at(&self, state: StateId) -> f64 {
        let q = self.step(state, END).logp_q;
        let base = self.direct(ROOT, END).map_or(UNK_Q, |step| step.logp_q);
        (f64::from(q) / SCALE - f64::from(base) / SCALE).clamp(-0.4, 0.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conditional::{ConditionalModel, EMPTY, char_key, index, tests::write_model};
    use std::path::{Path, PathBuf};

    const A: u16 = '一' as u16;
    const B: u16 = '二' as u16;
    const C: u16 = '三' as u16;
    const E: u16 = '五' as u16;
    /// 完全不在模型里的字。
    const F: u16 = '六' as u16;
    const HAN: [u16; 5] = [A, B, C, E, F];
    /// 状态数:ROOT + 深度 1..4 的各 3、5、5、3 个。
    const STATES: u32 = 17;
    /// 转移行:二阶 6、三阶 7、四阶 5、五阶 3。
    const EDGES: u32 = 21;

    /// 夹具:周期串 `ABCABC…` 的全部 1–5 字窗口,外加 END 与非周期记录。
    ///
    /// 这份表在「前缀链」和「历史链」两个方向都闭合:每条二阶以上的记录,它的前缀
    /// (去掉最老字符)与历史(去掉被预测字符)都是记录,因此构建器能从 v1 无歧义地
    /// 恢复全部序列。规则与生产 v1 相同:回退权非零的历史一定既有直接概率又有真实
    /// 后继;`p == EMPTY` 且回退权为 0 的记录只用来占住前缀链。
    fn fixture() -> Vec<(u64, [i16; 2])> {
        let rows: &[(&[u16], [i16; 2])] = &[
            // 一阶:三个周期字、一个只有 unigram 的字,以及句末。
            (&[A], [100, -60]),
            (&[B], [200, -90]),
            (&[C], [300, -70]),
            (&[E], [500, 0]),
            (&[END], [50, 0]),
            // 二阶。
            (&[A, B], [210, -45]),
            (&[B, C], [220, -50]),
            (&[C, A], [230, -40]),
            (&[B, A], [250, -40]),
            (&[C, B], [260, -25]),
            (&[END, B], [30, 0]),
            (&[A, C], [EMPTY, 0]),
            // 三阶。
            (&[A, B, C], [310, -25]),
            (&[B, C, A], [320, -35]),
            (&[C, A, B], [330, -30]),
            (&[B, C, B], [340, 0]),
            (&[C, B, A], [400, -30]),
            (&[END, B, C], [20, 0]),
            (&[A, C, B], [350, -28]),
            (&[B, A, C], [EMPTY, 0]),
            // 四阶。
            (&[A, B, C, A], [410, -20]),
            (&[B, C, A, B], [420, -22]),
            (&[C, A, B, C], [430, -24]),
            (&[B, C, B, A], [440, 0]),
            (&[B, A, C, B], [450, 0]),
            // 五阶。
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
            "lyci-{name}-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    /// 夹具写盘 → 构建索引 → 映射自动机。
    fn automaton(name: &str) -> (ConditionalModel, CharAutomaton, PathBuf, PathBuf) {
        let bin = temp(name);
        let lyci = bin.with_extension("lyci");
        write_model(&bin, &fixture());
        let model = ConditionalModel::open(&bin).unwrap();
        assert!(!model.has_index(), "夹具目录里不该有索引");
        let (bytes, report) = index::build(&model).unwrap();
        assert_eq!(report.orders, [5, 7, 8, 5, 3]);
        assert_eq!(report.states, STATES);
        assert_eq!(report.edges, EDGES);
        index::write_atomic(&lyci, &bytes).unwrap();
        let automaton =
            CharAutomaton::open(&lyci, model.revision, model.bytes.len() as u64).unwrap();
        (model, automaton, bin, lyci)
    }

    /// 全部长度 0–4 的历史(字母表 `HAN`)。
    fn histories() -> Vec<CharHistory> {
        let mut out = vec![CharHistory::default()];
        let mut level: Vec<[u16; 4]> = vec![[0; 4]];
        for len in 1..=4u8 {
            let mut next_level = Vec::new();
            for tokens in &level {
                for &c in &HAN {
                    let mut window = *tokens;
                    window.rotate_right(1);
                    window[0] = c;
                    out.push(CharHistory {
                        tokens: window,
                        len,
                    });
                    next_level.push(window);
                }
            }
            level = next_level;
        }
        out
    }

    fn text(tokens: &[u16]) -> String {
        tokens
            .iter()
            .map(|&t| char::from_u32(u32::from(t)).unwrap())
            .collect()
    }

    /// 期望的有效状态深度:最长「回退权非零」的后缀。这是 v1 侧的独立定义。
    fn expected_depth(model: &ConditionalModel, history: CharHistory) -> u8 {
        let tokens = history.tokens;
        for len in (0..=(history.len as usize).min(4)).rev() {
            if len == 0 {
                return 0;
            }
            if model
                .get(char_key(&tokens[..len]))
                .is_some_and(|[_, weight]| weight != 0)
            {
                return len as u8;
            }
        }
        0
    }

    fn advance(history: CharHistory, token: u16) -> CharHistory {
        let mut out = history;
        out.tokens.rotate_right(1);
        out.tokens[0] = token;
        out.len = (history.len + 1).min(4);
        out
    }

    /// 单次推进、整词评分与句末分都必须与 v1 逐位相同。
    #[test]
    fn automaton_matches_v1() {
        let (model, automaton, bin, lyci) = automaton("matches");
        let words: &[&[u16]] = &[
            &[A],
            &[B],
            &[C],
            &[E],
            &[F],
            &[A, B],
            &[A, B, C],
            &[A, B, C, A],
            &[A, B, C, A, B],
            &[C, A, B],
            &[B, C, B, A],
            &[A, C, B],
            &[B, A, C, B],
            &[E, A, B],
            &[F, A, B, C],
            &[A, C, B, C, A],
            &[B, C, A, B, C],
            &[A, B, A, B, A, B],
        ];
        for history in histories() {
            let state = automaton.state_for_history(history);
            assert_eq!(
                automaton.depth(state),
                expected_depth(&model, history),
                "state_for_history {history:?}"
            );
            for &token in HAN.iter().chain([END].iter()) {
                let got = automaton.step(state, token);
                let want = model.transition(history, token);
                assert_eq!(
                    (f64::from(got.logp_q) / SCALE).to_bits(),
                    want.logp.to_bits(),
                    "step {history:?} + {token}"
                );
                assert_eq!(got.order, want.order, "order {history:?} + {token}");
                assert_eq!(
                    automaton.depth(got.next),
                    expected_depth(&model, advance(history, token)),
                    "next {history:?} + {token}"
                );
            }
            assert_eq!(
                automaton.end_of_clause(history).to_bits(),
                model.end_of_clause(history).to_bits(),
                "end_of_clause {history:?}"
            );
            for word in words {
                let got = automaton.score_word(state, word);
                let (want_h, want) = model.score_text(history, &text(word));
                assert_eq!(
                    (f64::from(got.logp_q) / SCALE).to_bits(),
                    want.to_bits(),
                    "score_text {history:?} + {word:?}"
                );
                assert_eq!(got.next, automaton.state_for_history(want_h));
                let (_, prepared) = model.score_prepared(model.prepare(history), &text(word));
                assert_eq!(
                    prepared.to_bits(),
                    want.to_bits(),
                    "score_prepared {history:?} + {word:?}"
                );
            }
        }
        assert_eq!(automaton.state_count(), STATES);
        assert_eq!(automaton.edge_count(), EDGES);
        assert_eq!(
            automaton.mapped_bytes(),
            HEADER
                + STATES as usize * STATE_ROW
                + EDGES as usize * EDGE_ROW
                + UNIGRAM_COUNT * UNIGRAM_ROW
        );
        // 默认同目录加载与显式加载都可用,分值不变。
        let reloaded = ConditionalModel::open(&bin).unwrap();
        assert!(reloaded.has_index());
        assert_eq!(reloaded.automaton().unwrap().state_count(), STATES);
        let explicit = model.with_index(&lyci).unwrap();
        assert!(explicit.has_index());
        let automaton = explicit.automaton().unwrap();
        let (_, want) = explicit.score_text(CharHistory::default(), "一二三");
        let got = automaton.score_word(
            automaton.state_for_history(CharHistory::default()),
            &[A, B, C],
        );
        assert_eq!((f64::from(got.logp_q) / SCALE).to_bits(), want.to_bits());
        // 五只有一阶概率(无历史状态),六根本不在表里。
        assert!(automaton.direct(ROOT, E).is_some());
        assert_eq!(automaton.direct(ROOT, E).unwrap().next, ROOT);
        assert!(automaton.direct(ROOT, F).is_none());
        assert!(automaton.direct(ROOT, END).is_some());
        assert_eq!(automaton.direct(ROOT, C).unwrap().order, 1);
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
    }

    /// 坏魔数、截断、CRC、版本或长度不匹配都必须被拒绝;模型侧回退 v1。
    #[test]
    fn index_rejects_damaged_files() {
        let (model, _, bin, lyci) = automaton("damaged");
        let original = std::fs::read(&lyci).unwrap();
        let revision = model.revision;
        let length = model.bytes.len() as u64;
        let mut flipped = original.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0xff;
        let mut magic = original.clone();
        magic[0] = b'X';
        let mut flags = original.clone();
        flags[68] = 1;
        let cases: [(&str, Vec<u8>, u64, u64); 5] = [
            ("magic", magic, revision, length),
            (
                "truncated",
                original[..original.len() - 64].to_vec(),
                revision,
                length,
            ),
            ("crc", flipped, revision, length),
            ("flags", flags, revision, length),
            (
                "version",
                original.clone(),
                revision.wrapping_add(1),
                length,
            ),
        ];
        for (name, bytes, revision_q, length_q) in cases {
            let path = temp(name);
            std::fs::write(&path, &bytes).unwrap();
            assert!(
                CharAutomaton::open(&path, revision_q, length_q).is_err(),
                "{name} must be rejected"
            );
            let _ = std::fs::remove_file(&path);
        }
        let wrong_length = temp("length");
        std::fs::write(&wrong_length, &original).unwrap();
        assert!(CharAutomaton::open(&wrong_length, revision, length - 1).is_err());
        let _ = std::fs::remove_file(&wrong_length);
        // 显式加载坏索引报错,默认加载则回退 v1,分值与原模型逐位相同。
        let (_, want) = model.score_text(CharHistory::default(), "一二三");
        let bad_path = bin.with_extension("bad");
        std::fs::write(&bad_path, b"LYCI\x01\x05\x00\x00").unwrap();
        assert!(model.with_index(&bad_path).is_err());
        let _ = std::fs::remove_file(&bad_path);
        std::fs::write(&lyci, &original[..HEADER]).unwrap();
        let fallback = ConditionalModel::open(&bin).unwrap();
        assert!(!fallback.has_index());
        let (_, got) = fallback.score_text(CharHistory::default(), "一二三");
        assert_eq!(got.to_bits(), want.to_bits());
        let _ = std::fs::remove_file(&lyci);
        let _ = std::fs::remove_file(&bin);
    }

    /// 生产资产的阶数回归。只在显式打开时跑:要恢复 133 MiB 的全部字符记录。
    #[test]
    #[ignore = "release-only index build on the real 133 MiB asset"]
    fn production_asset_orders() {
        let Ok(model) = ConditionalModel::open(Path::new("../../data/conditional.bin")) else {
            return;
        };
        let (bytes, report) = index::build(&model).unwrap();
        assert_eq!(
            report.orders,
            [11_424, 1_427_738, 2_590_834, 1_197_034, 319_069]
        );
        assert_eq!(report.bytes as usize, bytes.len());
        assert!(report.states > 1 && report.edges > 1);
        println!("{report}");
    }

    /// 夹具之外:回退权为零的历史只要还有真实后继,构建器就得拒绝 —— 这种表里
    /// v1 的两条评分路径本来就对不上,自动机无法同时等价。
    #[test]
    fn build_refuses_broken_models() {
        let rows = vec![
            (char_key(&[A]), [100, 0]),
            (char_key(&[B]), [200, 0]),
            (char_key(&[B, A]), [210, 0]),
        ];
        let path = temp("broken");
        write_model(&path, &rows);
        let model = ConditionalModel::open(&path).unwrap();
        assert!(index::build(&model).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
