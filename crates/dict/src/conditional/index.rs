//! `LYCI` 离线构建:从 `LYCM v1` 恢复字符序列,编译 `fail`/`next`,产出稀疏回退自动机。
//!
//! 只读 v1 资产:不改写、不重训、不改动任何定点分值。恢复用的是键的构造关系
//! `K(prefix + token) = (K(prefix) × P + token) mod 2^63`,所以不需要重扫语料。
//!
//! 全部校验都在内存里做完,再由 [`write_atomic`] 原子替换;构建失败时不要动盘上的
//! 旧索引,运行时自然继续用 v1 后端。

use super::automaton::{self, HEADER, Layout, MAX_DEPTH, NO_STATE, ROOT, StateId, UNIGRAM_COUNT};
use super::{ConditionalModel, EMPTY, END, HEADER as LYCM_HEADER, SLOT, char_key};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::Path,
};

/// 键的乘子,与 [`char_key`] 相同。
const P: u64 = 0x9e3779b97f4a7c15;
/// 指纹保留低 63 位。词对记录把最高位当标记,不进自动机。
const MASK: u64 = u64::MAX >> 1;
/// 基本汉字区间(`一`..=`鿿`)。
const HAN_LO: u64 = 0x4e00;
const HAN_HI: u64 = 0x9fff;

/// 一次构建的统计。只用于报告,不进产物。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    /// 一至五阶各恢复出多少条字符记录。
    pub orders: [u64; 5],
    pub states: u32,
    pub edges: u32,
    pub bytes: u64,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "orders {:?} total {} states {} edges {} bytes {}",
            self.orders,
            self.orders.iter().sum::<u64>(),
            self.states,
            self.edges,
            self.bytes
        )
    }
}

/// 一条字符记录(`char_key` 排序后)。
#[derive(Clone, Copy, Debug)]
struct SourceRow {
    key: u64,
    p: i16,
    w: i16,
}

/// 恢复出的逆序序列。`tokens[0]` 是被预测字符,后面的才是历史(最近 → 最老)。
#[derive(Clone, Copy, Debug)]
struct Seq {
    tokens: [u16; 5],
    len: u8,
    row: u32,
}

/// 历史的状态键:逆序 token 数组,未用位补零。
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct HistoryKey {
    tokens: [u16; 4],
    len: u8,
}

impl HistoryKey {
    fn of(tokens: &[u16]) -> Self {
        let mut key = Self {
            tokens: [0; 4],
            len: tokens.len() as u8,
        };
        key.tokens[..tokens.len()].copy_from_slice(tokens);
        key
    }

    fn root() -> Self {
        Self {
            tokens: [0; 4],
            len: 0,
        }
    }
}

/// 待写的转移行。`state` 只用于排序分组,不落盘。
#[derive(Clone, Copy, Debug)]
struct EdgeOut {
    state: StateId,
    token: u16,
    logp_q: i16,
    next: StateId,
}

fn bad(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// 从已打开的 v1 模型恢复字符记录并编译索引。返回按校验过的布局产出的字节。
pub fn build(model: &ConditionalModel) -> io::Result<(Vec<u8>, Report)> {
    let rows = source_rows(model)?;
    let (seqs, orders) = recover(&rows)?;
    let (states, state_ids) = build_states(&rows, &seqs)?;
    let mut edges = build_edges(&rows, &seqs, &state_ids)?;
    edges.sort_unstable_by_key(|edge| (edge.state, edge.token));
    if edges
        .windows(2)
        .any(|pair| (pair[0].state, pair[0].token) == (pair[1].state, pair[1].token))
    {
        return Err(bad("duplicate transition token".into()));
    }
    let unigrams = build_unigrams(&rows, &seqs, &state_ids);
    let state_count = u32::try_from(states.len() + 1).map_err(|_| bad("too many states".into()))?;
    let edge_count = u32::try_from(edges.len()).map_err(|_| bad("too many edges".into()))?;
    let bytes = encode(
        model,
        &states,
        &state_ids,
        &edges,
        &unigrams,
        state_count,
        edge_count,
    )?;
    let report = Report {
        orders,
        states: state_count,
        edges: edge_count,
        bytes: bytes.len() as u64,
    };
    Ok((bytes, report))
}

/// 步骤 A:读出全部非空字符槽(词对记录最高位为 1,不进自动机)。
fn source_rows(model: &ConditionalModel) -> io::Result<Vec<SourceRow>> {
    let body = model
        .bytes
        .get(LYCM_HEADER..)
        .ok_or_else(|| bad("short conditional model".into()))?;
    let mut rows = Vec::with_capacity(model.slots);
    for row in body.as_chunks::<SLOT>().0 {
        let key = u64::from_le_bytes(row[..8].try_into().unwrap());
        if key == 0 || key >> 63 != 0 {
            continue;
        }
        rows.push(SourceRow {
            key,
            p: i16::from_le_bytes(row[8..10].try_into().unwrap()),
            w: i16::from_le_bytes(row[10..12].try_into().unwrap()),
        });
    }
    rows.sort_unstable_by_key(|row| row.key);
    if rows.windows(2).any(|pair| pair[0].key == pair[1].key) {
        return Err(bad("duplicate character key".into()));
    }
    Ok(rows)
}

/// 步骤 B 与 C:从一阶序列出发,按前缀关系逐阶扩展到五阶。
fn recover(rows: &[SourceRow]) -> io::Result<(Vec<Seq>, [u64; 5])> {
    let mut seqs: Vec<Seq> = Vec::with_capacity(rows.len());
    let mut taken = vec![false; rows.len()];
    for (i, row) in rows.iter().enumerate() {
        // 一阶序列:句末标记,或单个基本汉字。
        if row.key == u64::from(END) || (HAN_LO..=HAN_HI).contains(&row.key) {
            taken[i] = true;
            seqs.push(Seq {
                tokens: [row.key as u16, 0, 0, 0, 0],
                len: 1,
                row: i as u32,
            });
        }
    }
    let mut orders = [0u64; 5];
    orders[0] = seqs.len() as u64;
    let mut begin = 0usize;
    while begin < seqs.len() {
        let end = seqs.len();
        let len = seqs[begin].len as usize;
        if len >= 5 {
            begin = end;
            continue;
        }
        for index in begin..end {
            let seq = seqs[index];
            let base = char_key(&seq.tokens[..len]).wrapping_mul(P) & MASK;
            for (lo, hi) in child_ranges(base).into_iter().flatten() {
                let mut at = rows.partition_point(|row| row.key < lo);
                while at < rows.len() && rows[at].key <= hi {
                    let token = rows[at].key.wrapping_sub(base) & MASK;
                    if !(HAN_LO..=HAN_HI).contains(&token) {
                        return Err(bad(format!("token {token:#x} outside Han range")));
                    }
                    if taken[at] {
                        return Err(bad(format!(
                            "key {:#x} recovered as two different sequences",
                            rows[at].key
                        )));
                    }
                    taken[at] = true;
                    let mut tokens = seq.tokens;
                    tokens[len] = token as u16;
                    seqs.push(Seq {
                        tokens,
                        len: len as u8 + 1,
                        row: at as u32,
                    });
                    at += 1;
                }
            }
        }
        orders[len] = (seqs.len() - end) as u64;
        begin = end;
    }
    if let Some(missing) = taken.iter().position(|&seen| !seen) {
        return Err(bad(format!(
            "character key {:#x} not recovered; model is not prefix closed",
            rows[missing].key
        )));
    }
    // 步骤 D:逐条回验键与 END 的位置。
    for seq in &seqs {
        let n = seq.len as usize;
        if char_key(&seq.tokens[..n]) != rows[seq.row as usize].key {
            return Err(bad(format!(
                "recovered key mismatch at order {n}: {:#x}",
                rows[seq.row as usize].key
            )));
        }
        if n > 1 && seq.tokens[1..n].contains(&END) {
            return Err(bad(format!(
                "END stored in a history position at order {n}"
            )));
        }
    }
    Ok((seqs, orders))
}

/// `[base + 一, base + 鿿] mod 2^63`,环绕时拆成两段。
fn child_ranges(base: u64) -> [Option<(u64, u64)>; 2] {
    let lo = base.wrapping_add(HAN_LO) & MASK;
    let hi = lo + (HAN_HI - HAN_LO);
    if hi <= MASK {
        [Some((lo, hi)), None]
    } else {
        [Some((lo, MASK)), Some((0, hi & MASK))]
    }
}

/// 步骤 4.6 的前半:分配状态编号。
///
/// 只收「有一段真实历史、且回退权非零」的历史:这样的历史在 v1 里既参与回退,
/// 又能被直接命中。编号顺序固定为 ROOT、长度升序、同长度按逆序 token 字典序升序。
type BuiltStates = (Vec<(HistoryKey, i16)>, HashMap<HistoryKey, StateId>);

fn build_states(rows: &[SourceRow], seqs: &[Seq]) -> io::Result<BuiltStates> {
    let mut states: Vec<(HistoryKey, i16)> = Vec::new();
    for seq in seqs {
        let n = seq.len as usize;
        if n > MAX_DEPTH as usize {
            continue;
        }
        let row = rows[seq.row as usize];
        if row.w == 0 {
            continue;
        }
        // 状态必须是它自己历史的转移(有直接概率),否则 v1 在「没命中」之后仍然
        // 会停在更深的上下文里,而自动机只能回到 ROOT。
        if row.p == EMPTY {
            return Err(bad(format!(
                "order {n} history has no direct probability; next would leave the fail chain"
            )));
        }
        if seq.tokens[..n].contains(&END) {
            return Err(bad(format!("END used as a history at order {n}")));
        }
        states.push((HistoryKey::of(&seq.tokens[..n]), row.w));
    }
    states.sort_unstable_by(|a, b| a.0.len.cmp(&b.0.len).then(a.0.tokens.cmp(&b.0.tokens)));
    if states.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(bad("duplicate history state".into()));
    }
    let mut ids = HashMap::with_capacity(states.len() + 1);
    ids.insert(HistoryKey::root(), ROOT);
    for (i, (key, _)) in states.iter().enumerate() {
        ids.insert(*key, i as StateId + 1);
    }
    Ok((states, ids))
}

/// 步骤 4.6 的后半:每条记录成为它历史的转移行,`next` 取消费该字符后最长的状态。
fn build_edges(
    rows: &[SourceRow],
    seqs: &[Seq],
    ids: &HashMap<HistoryKey, StateId>,
) -> io::Result<Vec<EdgeOut>> {
    let mut edges = Vec::new();
    let mut covered = vec![false; ids.len()];
    for seq in seqs {
        let n = seq.len as usize;
        if n < 2 {
            continue;
        }
        let row = rows[seq.row as usize];
        if row.p == EMPTY {
            // 只带权重的记录不是转移,它的历史也不必是状态(那正是被剪掉的那层)。
            continue;
        }
        let history = HistoryKey::of(&seq.tokens[1..n]);
        let Some(&state) = ids.get(&history) else {
            return Err(bad(format!(
                "order {n} record has no history state; v1 paths disagree"
            )));
        };
        covered[state as usize] = true;
        edges.push(EdgeOut {
            state,
            token: seq.tokens[0],
            logp_q: row.p,
            next: next_state(ids, &seq.tokens, n),
        });
    }
    // 非零回退权却没有真实后继,说明这张表本来就不是修剪后的 v1:拒绝构建。
    // ROOT 的直接后继全在 unigram 表里,不参与这里的统计。
    if let Some(id) = covered.iter().skip(1).position(|&seen| !seen) {
        return Err(bad(format!("state {} has no successor", id + 1)));
    }
    Ok(edges)
}

/// 消费 `token` 之后最长的有效预测状态:从窗口最长的后缀开始试。
fn next_state(ids: &HashMap<HistoryKey, StateId>, tokens: &[u16; 5], len: usize) -> StateId {
    for k in (1..=len.min(MAX_DEPTH as usize)).rev() {
        if let Some(&state) = ids.get(&HistoryKey::of(&tokens[..k])) {
            return state;
        }
    }
    ROOT
}

/// ROOT 的后继:一阶记录进 unigram 直接表。
fn build_unigrams(
    rows: &[SourceRow],
    seqs: &[Seq],
    ids: &HashMap<HistoryKey, StateId>,
) -> Vec<(i16, u16, StateId)> {
    let mut table = vec![(0i16, 0u16, ROOT); UNIGRAM_COUNT];
    for seq in seqs.iter().filter(|seq| seq.len == 1) {
        let row = rows[seq.row as usize];
        // 没有直接概率的字符只保留 `next`:命中与否由 `present` 决定。
        let (logp_q, present) = if row.p == EMPTY { (0, 0) } else { (row.p, 1) };
        let next = next_state(ids, &seq.tokens, 1);
        table[seq.tokens[0] as usize] = (logp_q, present, next);
    }
    table
}

/// 按 4.4 的布局编码,并在返回前跑一遍与运行时相同的校验。
fn encode(
    model: &ConditionalModel,
    states: &[(HistoryKey, i16)],
    ids: &HashMap<HistoryKey, StateId>,
    edges: &[EdgeOut],
    unigrams: &[(i16, u16, StateId)],
    state_count: u32,
    edge_count: u32,
) -> io::Result<Vec<u8>> {
    let layout =
        Layout::plan(state_count, edge_count).ok_or_else(|| bad("index layout overflow".into()))?;
    let mut payload = Vec::with_capacity(layout.length() - HEADER);
    // ROOT:没有直接边,回退权 0,深度 0。
    push_state(&mut payload, 0, 0, ROOT, 0, 0);
    let mut at = 0usize;
    for (id, (key, backoff_q)) in states.iter().enumerate() {
        let state = id as StateId + 1;
        let begin = at;
        while at < edges.len() && edges[at].state == state {
            at += 1;
        }
        let fail = fail_state(ids, key);
        debug_assert!(fail != NO_STATE && fail != state);
        push_state(
            &mut payload,
            begin as u32,
            at as u32,
            fail,
            *backoff_q,
            key.len,
        );
    }
    debug_assert_eq!(at, edges.len());
    for edge in edges {
        payload.extend_from_slice(&edge.token.to_le_bytes());
        payload.extend_from_slice(&edge.logp_q.to_le_bytes());
        payload.extend_from_slice(&edge.next.to_le_bytes());
    }
    for &(logp_q, present, next) in unigrams {
        payload.extend_from_slice(&logp_q.to_le_bytes());
        payload.extend_from_slice(&present.to_le_bytes());
        payload.extend_from_slice(&next.to_le_bytes());
    }
    debug_assert_eq!(payload.len() + HEADER, layout.length());
    let mut bytes = Vec::with_capacity(layout.length());
    bytes.extend_from_slice(automaton::MAGIC);
    bytes.extend_from_slice(&model.revision.to_le_bytes());
    bytes.extend_from_slice(&(model.bytes.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&state_count.to_le_bytes());
    bytes.extend_from_slice(&edge_count.to_le_bytes());
    bytes.extend_from_slice(&(layout.states_at() as u64).to_le_bytes());
    bytes.extend_from_slice(&(layout.edges_at() as u64).to_le_bytes());
    bytes.extend_from_slice(&(layout.unigrams_at() as u64).to_le_bytes());
    bytes.extend_from_slice(&(layout.length() as u64).to_le_bytes());
    bytes.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.resize(HEADER, 0);
    bytes.extend_from_slice(&payload);
    automaton::validate(&bytes, model.revision, model.bytes.len() as u64)?;
    Ok(bytes)
}

fn push_state(out: &mut Vec<u8>, begin: u32, end: u32, fail: StateId, backoff: i16, depth: u8) {
    out.extend_from_slice(&begin.to_le_bytes());
    out.extend_from_slice(&end.to_le_bytes());
    out.extend_from_slice(&fail.to_le_bytes());
    out.extend_from_slice(&backoff.to_le_bytes());
    out.push(depth);
    out.push(0);
}

/// 去掉最老字符后最长仍有状态的历史。
fn fail_state(ids: &HashMap<HistoryKey, StateId>, key: &HistoryKey) -> StateId {
    for k in (1..key.len as usize).rev() {
        if let Some(&state) = ids.get(&HistoryKey::of(&key.tokens[..k])) {
            return state;
        }
    }
    ROOT
}

/// 先写同目录临时文件,落盘后再改名替换:读者永远只会看到完整的旧文件或完整的新文件。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| bad("index path has no file name".into()))?;
    let mut temp = path.to_path_buf();
    temp.set_file_name(format!("{}.incoming", name.to_string_lossy()));
    {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temp, path)
}
