//! LYCM v1. Little endian, 24 byte header and an open-addressed table of
//! (fingerprint, two fixed point nats). Characters store log P and log backoff,
//! word pairs store signed gains before and after internal segmentation.
//!
//! 可选的同目录索引 `conditional.lyci` 把字符回退链编译成稀疏回退自动机
//! ([`automaton`])。它只由这份 v1 确定性派生:不重训、不改写 v1、不改变任何
//! 定点分值;缺失或校验失败时完全退回 v1 后端。
use crate::presence_slot;
use memmap2::Mmap;
use std::{fs::File, io, path::Path, time::Instant};

pub mod automaton;
pub mod index;

pub const MAGIC: &[u8; 8] = b"LYCM\x01\x05\x02\0";
pub const SCALE: f64 = 1024.;
pub const EMPTY: i16 = i16::MIN;
pub const END: u16 = 1;
const HEADER: usize = 24;
pub const SLOT: usize = 12;

/// 同目录 `conditional.lyci` 的加载结果。
///
/// 索引只是 v1 资产的确定性派生:缺失或损坏都安全退回 v1 标量查询,
/// 但诊断与状态上报必须把两种情况分开。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexStatus {
    /// 没有索引文件(发行包只带 v1 资产)。
    #[default]
    Missing,
    /// 索引文件存在,但版本、长度或校验不符,已退回 v1。
    Corrupt,
    /// 索引已映射并通过完整校验。
    Loaded,
}

impl IndexStatus {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Corrupt => "corrupt",
            Self::Loaded => "loaded",
        }
    }
}

pub fn char_key(reversed: &[u16]) -> u64 {
    reversed.iter().fold(0u64, |k, &c| {
        k.wrapping_mul(0x9e3779b97f4a7c15)
            .wrapping_add(u64::from(c))
    }) & (u64::MAX >> 1)
}
pub fn pair_key(left: &str, right: &str) -> u64 {
    let h = left
        .bytes()
        .chain([0])
        .chain(right.bytes())
        .fold(0xcbf29ce484222325u64, |h, c| {
            (h ^ u64::from(c)).wrapping_mul(0x100000001b3)
        });
    h | (1 << 63)
}

/// 词对左词的预哈希种子(§6.3):左词字节的 FNV 状态,尚未乘分隔符素数。
///
/// 空左词是 FNV 偏移基,也就是 [`PairSeed::EMPTY`]。一个非空左词恰好哈希到这个值
/// 的概率是 2^-64;那种情况下它与空左词本来就是同一个 64 位词对键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairSeed(pub u64);

impl PairSeed {
    /// 前一词为空:词对分恒为 `(0.0, 0.0)`。
    pub const EMPTY: Self = Self(0xcbf29ce484222325);
}

/// 预先算好左词部分的词对种子。与逐次调用 [`pair_key`] 等价。
pub fn prepare_pair_left(left: &str) -> PairSeed {
    PairSeed(left.bytes().fold(0xcbf29ce484222325u64, |h, c| {
        (h ^ u64::from(c)).wrapping_mul(0x100000001b3)
    }))
}

/// 从预哈希种子继续处理右词,得到与 [`pair_key`] 逐位相同的词对键。
pub fn pair_key_from_seed(seed: PairSeed, right: &str) -> u64 {
    // 分隔符 `\0` 异或为 0,只需再乘一次素数。
    let h = right
        .bytes()
        .fold(seed.0.wrapping_mul(0x100000001b3), |h, c| {
            (h ^ u64::from(c)).wrapping_mul(0x100000001b3)
        });
    h | (1 << 63)
}
pub fn slot(key: u64, size: usize) -> usize {
    let hash = (key ^ (key >> 32)).wrapping_mul(0x9e3779b97f4a7c15);
    ((u128::from(hash) * size as u128) >> 64) as usize
}
pub fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}
/// 与 `conditional.bin` 同目录的索引路径:`conditional.lyci`。
pub fn index_path(model: &Path) -> std::path::PathBuf {
    model.with_extension("lyci")
}

#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub struct CharHistory {
    tokens: [u16; 4],
    len: u8,
}
impl CharHistory {
    pub fn start(left: &str) -> Self {
        Self::from_parts(left, "")
    }
    pub fn from_parts(left: &str, text: &str) -> Self {
        let mut h = Self::default();
        for c in text
            .chars()
            .rev()
            .chain(left.chars().rev())
            .take(4)
            .take_while(|c| ('一'..='鿿').contains(c))
        {
            h.tokens[h.len as usize] = c as u16;
            h.len += 1;
        }
        h
    }
}
#[derive(Debug)]
pub struct TransitionScore {
    pub logp: f64,
    pub order: u8,
    pub backed_off: bool,
}
// Cache the backoff weights once per beam history. A zero weight means
// this context has no surviving children (see the builder's pruning rule).
#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
pub struct Prepared {
    history: CharHistory,
    weights: [i16; 4],
}
impl Prepared {
    /// 准备时使用的四字历史。批量自动机路径用它查预测状态(`LYCI` 侧的
    /// `state_for_history`),不必重新解析文本。
    pub fn history(&self) -> CharHistory {
        self.history
    }
}
/// 存在位图总位数(2^26,8 MB):[`presence_slot`] 的单字块参数。
const BITS: usize = 1 << 26;
pub struct ConditionalModel {
    present: Vec<u64>,
    bytes: Mmap,
    slots: usize,
    pub revision: u64,
    internal: bool,
    /// 默认（空历史）句末转移分；`end_of_clause` 每次都要减这一项。
    end_default: f64,
    /// 同目录 `conditional.lyci`;缺失或校验失败时为 None,调用方继续走 v1。
    index: Option<automaton::CharAutomaton>,
    /// 索引的加载结果,用于诊断与状态上报。
    index_status: IndexStatus,
}
impl ConditionalModel {
    pub fn open(path: &Path) -> io::Result<Self> {
        let started = Instant::now();
        let model = Self::open_inner(path);
        stats::open_ns(started.elapsed().as_nanos() as u64);
        model
    }

    fn open_inner(path: &Path) -> io::Result<Self> {
        // SAFETY: as with LYCL, replace the file by rename, never in place.
        let bytes = unsafe { Mmap::map(&File::open(path)?)? };
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "invalid conditional model");
        if bytes.len() <= HEADER || !bytes.starts_with(MAGIC) {
            return Err(bad());
        }
        let slots = (bytes.len() - HEADER) / SLOT;
        if slots == 0
            || HEADER + slots * SLOT != bytes.len()
            || u64::from_le_bytes(bytes[8..16].try_into().unwrap()) != slots as u64
        {
            return Err(bad());
        }
        // 一次扫描同时算 FNV 校验与存在位图:133 MiB 资产少走一遍内存。
        let mut revision = 0xcbf29ce484222325u64;
        let mut present = vec![0u64; BITS / 64];
        for row in bytes[HEADER..].as_chunks::<SLOT>().0 {
            for &byte in row {
                revision = (revision ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            }
            let k = u64::from_le_bytes(row[..8].try_into().unwrap());
            let (word, mask) = presence_slot::<BITS>(k as u32);
            present[word] |= mask;
        }
        if revision != u64::from_le_bytes(bytes[16..24].try_into().unwrap()) {
            return Err(bad());
        }
        let mut model = Self {
            bytes,
            slots,
            revision,
            internal: true,
            end_default: 0.,
            present,
            index: None,
            index_status: IndexStatus::Missing,
        };
        model.end_default = model.transition(CharHistory::default(), END).logp;
        // 索引是这份资产的确定性派生:同目录下有一份验过版本与长度的就用它;
        // 打不开或校验不过就当没有,继续用 v1 后端。
        let source_length = model.bytes.len() as u64;
        let index_path = self::index_path(path);
        model.index_status =
            match automaton::CharAutomaton::open(&index_path, revision, source_length) {
                Ok(index) => {
                    model.index = Some(index);
                    IndexStatus::Loaded
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => IndexStatus::Missing,
                Err(_) => IndexStatus::Corrupt,
            };
        Ok(model)
    }

    /// 显式加载索引(基准与诊断用)。文件不合法时返回错误,模型仍走 v1。
    pub fn with_index(mut self, path: &Path) -> io::Result<Self> {
        let source_length = self.bytes.len() as u64;
        self.index = Some(automaton::CharAutomaton::open(
            path,
            self.revision,
            source_length,
        )?);
        self.index_status = IndexStatus::Loaded;
        Ok(self)
    }

    /// 已加载的字符自动机。没有索引时为 None。
    pub fn automaton(&self) -> Option<&automaton::CharAutomaton> {
        self.index.as_ref()
    }

    /// 是否带索引(报告与诊断用)。
    pub fn has_index(&self) -> bool {
        self.index.is_some()
    }

    /// 索引的加载结果(报告与诊断用)。
    pub fn index_status(&self) -> IndexStatus {
        self.index_status
    }
    pub fn with_internal_pairs(mut self, enabled: bool) -> Self {
        self.internal = enabled;
        self
    }
    /// 词对内部结构增强是否开启(报告与诊断用)。
    pub fn internal_pairs(&self) -> bool {
        self.internal
    }
    #[inline]
    fn get(&self, key: u64) -> Option<[i16; 2]> {
        stats::get();
        let (word, mask) = presence_slot::<BITS>(key as u32);
        if self.present[word] & mask != mask {
            stats::bitmap_reject();
            return None;
        }
        self.get_after_present(key)
    }

    /// 已确认存在位图命中后的开放寻址探测。批量路径先预取槽位行,再逐条调用这里。
    #[inline]
    fn get_after_present(&self, key: u64) -> Option<[i16; 2]> {
        stats::probed();
        let body = &self.bytes[HEADER..];
        let mut at = slot(key, self.slots);
        for _ in 0..self.slots {
            stats::step();
            let row = &body[at * SLOT..at * SLOT + SLOT];
            let found = u64::from_le_bytes(row[..8].try_into().unwrap());
            if found == 0 {
                stats::miss();
                return None;
            }
            if found == key {
                stats::hit();
                return Some([
                    i16::from_le_bytes(row[8..10].try_into().unwrap()),
                    i16::from_le_bytes(row[10..].try_into().unwrap()),
                ]);
            }
            at += 1;
            if at == self.slots {
                at = 0;
            }
        }
        stats::miss();
        None
    }
    /// Ordinary gain and the increment attributable to virtual pairs.
    pub fn word_gain(&self, left: &str, right: &str) -> (f64, f64) {
        stats::word_pair();
        self.get(pair_key(left, right))
            .map_or((0., 0.), |[base, aug]| {
                (
                    f64::from(base) / SCALE,
                    if self.internal {
                        (f64::from(aug) - f64::from(base)) / SCALE
                    } else {
                        0.
                    },
                )
            })
    }

    /// 用预哈希的左词种子查词对增益。与 [`Self::word_gain`] 逐位相同;前一词为空时
    /// 不查表,直接返回 `(0.0, 0.0)`。
    pub fn word_gain_prepared(&self, seed: PairSeed, right: &str) -> (f64, f64) {
        if seed == PairSeed::EMPTY {
            return (0., 0.);
        }
        stats::word_pair();
        self.get(pair_key_from_seed(seed, right))
            .map_or((0., 0.), |[base, aug]| self.pair_values(base, aug))
    }

    /// 批量版 [`Self::word_gain_prepared`]:每个非空 seed 的输出逐位相同。
    ///
    /// 8 条 FNV 链并行展开算 64 位键;先预取存在位图,位图命中后再预取 133 MiB
    /// mmap 里的目标槽位行,最后才做精确开放寻址。`PairSeed::EMPTY` 直接写零。
    pub fn word_gain_prepared_batch(
        &self,
        seeds: &[PairSeed],
        right: &str,
        out: &mut [(f64, f64)],
    ) {
        assert_eq!(out.len(), seeds.len());
        let right = right.as_bytes();
        let mut at = 0;
        while at < seeds.len() {
            let remaining = seeds.len() - at;
            let n = remaining.min(8);
            let mut keys = [0u64; 8];
            if n >= 8 {
                let (mut h0, mut h1, mut h2, mut h3) = (
                    seeds[at].0.wrapping_mul(0x100000001b3),
                    seeds[at + 1].0.wrapping_mul(0x100000001b3),
                    seeds[at + 2].0.wrapping_mul(0x100000001b3),
                    seeds[at + 3].0.wrapping_mul(0x100000001b3),
                );
                let (mut h4, mut h5, mut h6, mut h7) = (
                    seeds[at + 4].0.wrapping_mul(0x100000001b3),
                    seeds[at + 5].0.wrapping_mul(0x100000001b3),
                    seeds[at + 6].0.wrapping_mul(0x100000001b3),
                    seeds[at + 7].0.wrapping_mul(0x100000001b3),
                );
                for &b in right {
                    let b = u64::from(b);
                    h0 = (h0 ^ b).wrapping_mul(0x100000001b3);
                    h1 = (h1 ^ b).wrapping_mul(0x100000001b3);
                    h2 = (h2 ^ b).wrapping_mul(0x100000001b3);
                    h3 = (h3 ^ b).wrapping_mul(0x100000001b3);
                    h4 = (h4 ^ b).wrapping_mul(0x100000001b3);
                    h5 = (h5 ^ b).wrapping_mul(0x100000001b3);
                    h6 = (h6 ^ b).wrapping_mul(0x100000001b3);
                    h7 = (h7 ^ b).wrapping_mul(0x100000001b3);
                }
                keys = [
                    h0 | (1 << 63),
                    h1 | (1 << 63),
                    h2 | (1 << 63),
                    h3 | (1 << 63),
                    h4 | (1 << 63),
                    h5 | (1 << 63),
                    h6 | (1 << 63),
                    h7 | (1 << 63),
                ];
            } else {
                for slot in 0..n {
                    let mut h = seeds[at + slot].0.wrapping_mul(0x100000001b3);
                    for &b in right {
                        h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
                    }
                    keys[slot] = h | (1 << 63);
                }
            }
            // 位图检查与槽位预取:候选键收集到本块结束才探测。
            let mut candidates = [0u64; 8];
            let mut candidate_at = [0usize; 8];
            let mut candidate_count = 0;
            for slot in 0..n {
                if seeds[at + slot] == PairSeed::EMPTY {
                    out[at + slot] = (0., 0.);
                    continue;
                }
                stats::word_pair();
                stats::get();
                let key = keys[slot];
                let (word, mask) = presence_slot::<BITS>(key as u32);
                if self.present[word] & mask != mask {
                    stats::bitmap_reject();
                    out[at + slot] = (0., 0.);
                    continue;
                }
                prefetch_row(&self.bytes, self.slots, key);
                candidates[candidate_count] = key;
                candidate_at[candidate_count] = at + slot;
                candidate_count += 1;
            }
            for hit in 0..candidate_count {
                let key = candidates[hit];
                out[candidate_at[hit]] = self
                    .get_after_present(key)
                    .map_or((0., 0.), |[base, aug]| self.pair_values(base, aug));
            }
            at += n;
        }
    }

    /// 把一个命中行的两个定点值转成与逐条查询逐位相同的浮点对。
    #[inline]
    fn pair_values(&self, base: i16, aug: i16) -> (f64, f64) {
        (
            f64::from(base) / SCALE,
            if self.internal {
                // 差值在 `i32`/`f64` 里算:两个 `i16` 直接相减会溢出。
                (f64::from(aug) - f64::from(base)) / SCALE
            } else {
                0.
            },
        )
    }
    pub fn prepare(&self, h: CharHistory) -> Prepared {
        let mut weights = [0; 4];
        let mut orders = 0;
        for i in 1..=h.len as usize {
            orders += 1;
            let Some([_, w]) = self.get(char_key(&h.tokens[..i])) else {
                break;
            };
            weights[i - 1] = w;
        }
        stats::prepared(orders);
        Prepared {
            history: h,
            weights,
        }
    }
    /// 在预备好的历史上推进一个汉字,同时更新新历史的回退权重。
    ///
    /// 旧路径每阶要查两次:一次直接命中、一次回退权重。回退权重已经由
    /// [`Self::prepare`] 缓存;这里只对真正用到的阶补查一次,并在直接命中后
    /// 不再为更短的阶做无谓探测。`cap` 是判过支持度的最大历史长度。
    #[inline]
    fn advance_prepared(
        &self,
        h: &mut CharHistory,
        weights: &mut [i16; 4],
        cap: u8,
        token: u16,
    ) -> TransitionScore {
        /// 新历史里还没探测过的回退权重。
        const UNKNOWN: i16 = i16::MAX;
        let [a, b, c, d] = h.tokens;
        let seq = [token, a, b, c, d];
        let full_len = h.len as usize;
        let probe = (cap as usize).min(full_len);
        let mut back = 0i32;
        let mut new_weights = [UNKNOWN; 4];
        let mut match_i = usize::MAX;
        let mut match_p = 0i16;
        let mut orders = 0u64;
        let mut backoffs = 0u64;
        for i in (0..=probe).rev() {
            if i > 0 && weights[i - 1] == 0 {
                // 原始支持度单调:该阶上下文被裁掉时,更长的阶也不存在。
                if i < 4 {
                    new_weights[i] = 0;
                }
                continue;
            }
            orders += 1;
            let direct = self.get(char_key(&seq[..=i]));
            if i < 4 {
                new_weights[i] = direct.map_or(0, |[_, w]| w);
            }
            if let Some([p, _]) = direct
                && p != EMPTY
            {
                match_i = i;
                match_p = p;
                break;
            }
            if i > 0 {
                let mut weight = weights[i - 1];
                if weight == UNKNOWN {
                    weight = self.get(char_key(&seq[1..=i])).map_or(0, |[_, w]| w);
                    weights[i - 1] = weight;
                    backoffs += 1;
                }
                back = back.saturating_add(i32::from(weight));
            }
        }
        // 超过 `probe` 的阶要么不存在(上一轮已判定),要么超出四字历史。
        for slot in new_weights.iter_mut().skip((probe + 1).min(4)) {
            *slot = 0;
        }
        *weights = new_weights;
        h.tokens.rotate_right(1);
        h.tokens[0] = token;
        h.len = (full_len + 1).min(4) as u8;
        stats::transition(orders, backoffs);
        if match_i == usize::MAX {
            TransitionScore {
                logp: f64::from(back) / SCALE - 20.,
                order: 0,
                backed_off: true,
            }
        } else {
            TransitionScore {
                logp: f64::from(back + i32::from(match_p)) / SCALE,
                order: (match_i + 1) as u8,
                backed_off: match_i < probe,
            }
        }
    }
    /// 推进词首字符,返回推进后的历史、回退权重、分数与匹配阶。
    /// 同一字符历史与同一首字符的结果可跨词复用。
    #[inline]
    pub fn start_prepared(
        &self,
        prepared: Prepared,
        first: char,
    ) -> (CharHistory, [i16; 4], f64, u8) {
        let mut h = prepared.history;
        let mut weights = prepared.weights;
        let full = h.len;
        let t = self.advance_prepared(&mut h, &mut weights, full, first as u16);
        (h, weights, t.logp, t.order)
    }

    /// 首字符已经算好后,继续推进词余下的字符。
    #[inline]
    pub fn score_after_first(
        &self,
        mut h: CharHistory,
        mut weights: [i16; 4],
        mut order: u8,
        mut logp: f64,
        text: &str,
    ) -> (CharHistory, f64) {
        for ch in text.chars() {
            if !('一'..='鿿').contains(&ch) {
                h = CharHistory::default();
                weights = [0; 4];
                logp -= 20.;
                order = 0;
                continue;
            }
            let cap = order.min(h.len);
            let t = self.advance_prepared(&mut h, &mut weights, cap, ch as u16);
            logp += t.logp;
            order = t.order;
        }
        (h, logp)
    }

    pub fn score_prepared(&self, prepared: Prepared, text: &str) -> (CharHistory, f64) {
        let mut chars = text.chars();
        let Some(c) = chars.next() else {
            return (prepared.history, 0.);
        };
        if !('一'..='鿿').contains(&c) {
            return self.score_text(prepared.history, text);
        }
        let (h, weights, logp, order) = self.start_prepared(prepared, c);
        self.score_after_first(h, weights, order, logp, chars.as_str())
    }
    fn transition(&self, h: CharHistory, token: u16) -> TransitionScore {
        let [a, b, c, d] = h.tokens;
        let seq = [token, a, b, c, d];
        let mut back = 0;
        for i in (0..=h.len as usize).rev() {
            if let Some([p, _]) = self.get(char_key(&seq[..=i]))
                && p != EMPTY
            {
                return TransitionScore {
                    logp: f64::from(back + i32::from(p)) / SCALE,
                    order: i as u8 + 1,
                    backed_off: i < h.len as usize,
                };
            }
            if i > 0
                && let Some([_, w]) = self.get(char_key(&seq[1..=i]))
            {
                back += i32::from(w);
            }
        }
        TransitionScore {
            logp: f64::from(back) / SCALE - 20.,
            order: 0,
            backed_off: true,
        }
    }
    pub fn advance(&self, h: &mut CharHistory, ch: char) -> TransitionScore {
        if !('一'..='鿿').contains(&ch) {
            *h = CharHistory::default();
            return TransitionScore {
                logp: -20.,
                order: 0,
                backed_off: true,
            };
        }
        let s = self.transition(*h, ch as u16);
        h.tokens.rotate_right(1);
        h.tokens[0] = ch as u16;
        h.len = (h.len + 1).min(4);
        s
    }
    pub fn score_text(&self, mut h: CharHistory, text: &str) -> (CharHistory, f64) {
        let score = text.chars().map(|ch| self.advance(&mut h, ch).logp).sum();
        (h, score)
    }
    pub fn end_of_clause(&self, h: CharHistory) -> f64 {
        (self.transition(h, END).logp - self.end_default).clamp(-0.4, 0.4)
    }
}

/// 预取 mmap 里目标键对应的槽位行。
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn prefetch_row(bytes: &[u8], slots: usize, key: u64) {
    let at = HEADER + slot(key, slots) * SLOT;
    debug_assert!(at < bytes.len());
    // SAFETY:`_mm_prefetch` 只提示地址,不读取也不要求地址有效;这里地址仍在
    // mmap 的映射范围内,越界风险为零。
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch(bytes.as_ptr().add(at) as *const i8, _MM_HINT_T0);
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn prefetch_row(_bytes: &[u8], _slots: usize, _key: u64) {}

/// 基准诊断计数器。默认构建完全编译掉;`perf-metrics` 打开后只做 relaxed 原子累加。
#[doc(hidden)]
pub mod stats {
    /// 一次加载/查询过程的累计值。
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Snapshot {
        pub open_ns: u64,
        /// `get` 调用次数。
        pub gets: u64,
        /// 存在位图直接判定不存在。
        pub bitmap_rejects: u64,
        /// 通过位图、进入开放寻址探测的查询。
        pub probed: u64,
        /// 检查过的槽位行数。
        pub steps: u64,
        pub hits: u64,
        pub misses: u64,
        /// 词对查询次数。
        pub word_pairs: u64,
        /// `prepare` 调用与它探测的阶数。
        pub prepared: u64,
        pub prepared_orders: u64,
        /// 字符转移次数,以及转移里探测的阶数/回退阶数。
        pub transitions: u64,
        pub transition_orders: u64,
        pub transition_backoff: u64,
    }

    impl Snapshot {
        /// 场景差分:累加字段相减。打开耗时也是累加字段。
        pub fn delta_since(self, before: Self) -> Self {
            let sub = |a: u64, b: u64| a.saturating_sub(b);
            Self {
                open_ns: sub(self.open_ns, before.open_ns),
                gets: sub(self.gets, before.gets),
                bitmap_rejects: sub(self.bitmap_rejects, before.bitmap_rejects),
                probed: sub(self.probed, before.probed),
                steps: sub(self.steps, before.steps),
                hits: sub(self.hits, before.hits),
                misses: sub(self.misses, before.misses),
                word_pairs: sub(self.word_pairs, before.word_pairs),
                prepared: sub(self.prepared, before.prepared),
                prepared_orders: sub(self.prepared_orders, before.prepared_orders),
                transitions: sub(self.transitions, before.transitions),
                transition_orders: sub(self.transition_orders, before.transition_orders),
                transition_backoff: sub(self.transition_backoff, before.transition_backoff),
            }
        }

        /// 同一场景的多个片段合并:累加字段相加。
        pub fn merge(self, other: Self) -> Self {
            let add = |a: u64, b: u64| a.saturating_add(b);
            Self {
                open_ns: add(self.open_ns, other.open_ns),
                gets: add(self.gets, other.gets),
                bitmap_rejects: add(self.bitmap_rejects, other.bitmap_rejects),
                probed: add(self.probed, other.probed),
                steps: add(self.steps, other.steps),
                hits: add(self.hits, other.hits),
                misses: add(self.misses, other.misses),
                word_pairs: add(self.word_pairs, other.word_pairs),
                prepared: add(self.prepared, other.prepared),
                prepared_orders: add(self.prepared_orders, other.prepared_orders),
                transitions: add(self.transitions, other.transitions),
                transition_orders: add(self.transition_orders, other.transition_orders),
                transition_backoff: add(self.transition_backoff, other.transition_backoff),
            }
        }
    }

    #[cfg(feature = "perf-metrics")]
    macro_rules! counter {
        ($name:ident) => {
            pub static $name: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        };
    }
    #[cfg(feature = "perf-metrics")]
    counter!(OPEN_NS);
    #[cfg(feature = "perf-metrics")]
    counter!(GETS);
    #[cfg(feature = "perf-metrics")]
    counter!(BITMAP_REJECTS);
    #[cfg(feature = "perf-metrics")]
    counter!(PROBED);
    #[cfg(feature = "perf-metrics")]
    counter!(STEPS);
    #[cfg(feature = "perf-metrics")]
    counter!(HITS);
    #[cfg(feature = "perf-metrics")]
    counter!(MISSES);
    #[cfg(feature = "perf-metrics")]
    counter!(WORD_PAIRS);
    #[cfg(feature = "perf-metrics")]
    counter!(PREPARED);
    #[cfg(feature = "perf-metrics")]
    counter!(PREPARED_ORDERS);
    #[cfg(feature = "perf-metrics")]
    counter!(TRANSITIONS);
    #[cfg(feature = "perf-metrics")]
    counter!(TRANSITION_ORDERS);
    #[cfg(feature = "perf-metrics")]
    counter!(TRANSITION_BACKOFF);

    #[cfg(feature = "perf-metrics")]
    macro_rules! add {
        ($name:ident, $n:expr) => {
            $name.fetch_add($n, std::sync::atomic::Ordering::Relaxed);
        };
    }
    #[cfg(feature = "perf-metrics")]
    macro_rules! get {
        ($name:ident) => {
            $name.load(std::sync::atomic::Ordering::Relaxed)
        };
    }

    #[inline(always)]
    pub(super) fn open_ns(ns: u64) {
        #[cfg(feature = "perf-metrics")]
        add!(OPEN_NS, ns);
        #[cfg(not(feature = "perf-metrics"))]
        let _ = ns;
    }
    #[inline(always)]
    pub(super) fn get() {
        #[cfg(feature = "perf-metrics")]
        add!(GETS, 1);
    }
    #[inline(always)]
    pub(super) fn bitmap_reject() {
        #[cfg(feature = "perf-metrics")]
        add!(BITMAP_REJECTS, 1);
    }
    #[inline(always)]
    pub(super) fn probed() {
        #[cfg(feature = "perf-metrics")]
        add!(PROBED, 1);
    }
    #[inline(always)]
    pub(super) fn step() {
        #[cfg(feature = "perf-metrics")]
        add!(STEPS, 1);
    }
    #[inline(always)]
    pub(super) fn hit() {
        #[cfg(feature = "perf-metrics")]
        add!(HITS, 1);
    }
    #[inline(always)]
    pub(super) fn miss() {
        #[cfg(feature = "perf-metrics")]
        add!(MISSES, 1);
    }
    #[inline(always)]
    pub(super) fn word_pair() {
        #[cfg(feature = "perf-metrics")]
        add!(WORD_PAIRS, 1);
    }
    #[inline(always)]
    pub(super) fn prepared(orders: u64) {
        #[cfg(feature = "perf-metrics")]
        {
            add!(PREPARED, 1);
            add!(PREPARED_ORDERS, orders);
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = orders;
    }
    #[inline(always)]
    pub(super) fn transition(orders: u64, backoff: u64) {
        #[cfg(feature = "perf-metrics")]
        {
            add!(TRANSITIONS, 1);
            add!(TRANSITION_ORDERS, orders);
            add!(TRANSITION_BACKOFF, backoff);
        }
        #[cfg(not(feature = "perf-metrics"))]
        {
            let _ = (orders, backoff);
        }
    }

    /// 读取累计值;未开 `perf-metrics` 时全为零。
    #[cfg(feature = "perf-metrics")]
    pub fn snapshot() -> Snapshot {
        Snapshot {
            open_ns: get!(OPEN_NS),
            gets: get!(GETS),
            bitmap_rejects: get!(BITMAP_REJECTS),
            probed: get!(PROBED),
            steps: get!(STEPS),
            hits: get!(HITS),
            misses: get!(MISSES),
            word_pairs: get!(WORD_PAIRS),
            prepared: get!(PREPARED),
            prepared_orders: get!(PREPARED_ORDERS),
            transitions: get!(TRANSITIONS),
            transition_orders: get!(TRANSITION_ORDERS),
            transition_backoff: get!(TRANSITION_BACKOFF),
        }
    }
    /// 读取累计值;未开 `perf-metrics` 时全为零。
    #[cfg(not(feature = "perf-metrics"))]
    pub fn snapshot() -> Snapshot {
        Snapshot::default()
    }
    #[cfg(feature = "perf-metrics")]
    pub fn reset() {
        for c in [
            &OPEN_NS,
            &GETS,
            &BITMAP_REJECTS,
            &PROBED,
            &STEPS,
            &HITS,
            &MISSES,
            &WORD_PAIRS,
            &PREPARED,
            &PREPARED_ORDERS,
            &TRANSITIONS,
            &TRANSITION_ORDERS,
            &TRANSITION_BACKOFF,
        ] {
            c.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }
    #[cfg(not(feature = "perf-metrics"))]
    pub fn reset() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn write_model(path: &Path, rows: &[(u64, [i16; 2])]) {
        std::fs::write(path, model_bytes(rows)).unwrap();
    }

    /// 与 `write_model` 相同的 v1 夹具,但返回字节以便构造损坏变体。
    pub(super) fn model_bytes(rows: &[(u64, [i16; 2])]) -> Vec<u8> {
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
        let mut bytes = Vec::with_capacity(HEADER + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(slots as u64).to_le_bytes());
        bytes.extend_from_slice(&checksum(&body).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    /// 每个损坏夹具一个唯一临时文件,测试并行时互不覆盖。
    fn temp_model_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "lycm-{tag}-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    /// 优化前的 `score_prepared`,逐字抄下来作为逐位对照。
    fn reference_score_prepared(
        model: &ConditionalModel,
        prepared: Prepared,
        text: &str,
    ) -> (CharHistory, f64) {
        let mut h = prepared.history;
        let mut chars = text.chars();
        let Some(c) = chars.next() else {
            return (h, 0.);
        };
        if !('一'..='鿿').contains(&c) {
            return model.score_text(h, text);
        }
        let [a, b, c1, d] = h.tokens;
        let seq = [c as u16, a, b, c1, d];
        let mut back = 0;
        let mut order = 0;
        let mut logp = -20.;
        for i in (0..=h.len as usize).rev() {
            if i > 0 && prepared.weights[i - 1] == 0 {
                continue;
            }
            if let Some([p, _]) = model.get(char_key(&seq[..=i]))
                && p != EMPTY
            {
                order = i + 1;
                logp = f64::from(p) / SCALE;
                break;
            }
            if i > 0 {
                back += i32::from(prepared.weights[i - 1]);
            }
        }
        logp += f64::from(back) / SCALE;
        h.tokens = [c as u16, a, b, c1];
        h.len = (h.len + 1).min(4);
        for ch in chars {
            let len = h.len;
            h.len = h.len.min(order as u8);
            let t = model.advance(&mut h, ch);
            logp += t.logp;
            order = t.order as usize;
            if ('一'..='鿿').contains(&ch) {
                h.len = (len + 1).min(4);
            }
        }
        (h, logp)
    }

    /// §6.3:预哈希种子必须给出同一个词对键。
    #[test]
    fn prepared_pair_key_matches_pair_key() {
        for left in ["", "人", "人工", "今天天气", "a1"] {
            let seed = prepare_pair_left(left);
            for right in ["", "智能", "药", "$合法"] {
                assert_eq!(
                    pair_key(left, right),
                    pair_key_from_seed(seed, right),
                    "{left:?} + {right:?}"
                );
            }
        }
        assert_eq!(prepare_pair_left(""), PairSeed::EMPTY);
    }

    /// §6.3:用预哈希种子查词对增益与旧查询逐位相同;空左词直接给零。
    #[test]
    fn prepared_word_gain_matches_word_gain() {
        let rows = vec![
            (pair_key("人工", "智能"), [900, 1400]),
            // 差值为负时同样不能在 `i16` 里减。
            (pair_key("吃", "药"), [-300, -2000]),
            (pair_key("今天", "天气"), [i16::MAX, i16::MIN]),
        ];
        let path = std::env::temp_dir().join(format!(
            "lycm-pair-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ));
        write_model(&path, &rows);
        for (enabled, label) in [(true, "开"), (false, "关")] {
            let model = ConditionalModel::open(&path)
                .unwrap()
                .with_internal_pairs(enabled);
            for left in ["人工", "吃", "今天", "陌生"] {
                let seed = prepare_pair_left(left);
                for right in ["智能", "药", "天气", "陌生"] {
                    let want = model.word_gain(left, right);
                    let got = model.word_gain_prepared(seed, right);
                    assert_eq!(
                        got.0.to_bits(),
                        want.0.to_bits(),
                        "{label} {left:?}+{right:?}"
                    );
                    assert_eq!(
                        got.1.to_bits(),
                        want.1.to_bits(),
                        "{label} {left:?}+{right:?}"
                    );
                }
            }
            assert_eq!(model.word_gain_prepared(PairSeed::EMPTY, "智能"), (0., 0.));
        }
        let _ = std::fs::remove_file(path);
    }

    /// 奇数乘法逆元(mod 2^64):牛顿迭代每轮翻倍精度。
    fn inverse_odd(a: u64) -> u64 {
        let mut x = a;
        for _ in 0..6 {
            x = x.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(x)));
        }
        debug_assert_eq!(a.wrapping_mul(x), 1);
        x
    }

    /// 反解 FNV 链,得到能让 `pair_key_from_seed(seed, right) == target` 的种子。
    fn seed_for_key(target: u64, right: &str) -> PairSeed {
        const PRIME: u64 = 0x100000001b3;
        let inv = inverse_odd(PRIME);
        let mut h = target;
        for &b in right.as_bytes().iter().rev() {
            h = h.wrapping_mul(inv) ^ u64::from(b);
        }
        PairSeed(h.wrapping_mul(inv))
    }

    /// 批量词对查询与逐条查询逐位相同:空 seed、命中、位图拒绝与探测未命中都覆盖。
    #[test]
    fn prepared_word_gain_batch_matches_single_queries() {
        let rows = vec![
            (pair_key("人工", "智能"), [900, 1400]),
            (pair_key("吃", "药"), [-300, -2000]),
            (pair_key("今天", "天气"), [i16::MAX, i16::MIN]),
            (pair_key("陌生", "陌生"), [100, 200]),
        ];
        let path = std::env::temp_dir().join(format!(
            "lycm-pair-batch-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ));
        write_model(&path, &rows);
        for (enabled, label) in [(true, "开"), (false, "关")] {
            let model = ConditionalModel::open(&path)
                .unwrap()
                .with_internal_pairs(enabled);
            // 低位与第一行相同但整键不在表里:位图命中、探测未命中。
            let collision = rows[0].0 ^ (1 << 40);
            assert_ne!(collision, rows[0].0);
            assert!(rows.iter().all(|&(key, _)| key != collision));
            assert!(model.get(collision).is_none(), "碰撞键不该命中");
            for right in ["智能", "药", "天气", "陌生", "其他"] {
                let collision_seed = seed_for_key(collision, right);
                assert_eq!(pair_key_from_seed(collision_seed, right), collision);
                let base = [
                    PairSeed::EMPTY,
                    prepare_pair_left("人工"),
                    prepare_pair_left("陌生"),
                    collision_seed,
                    prepare_pair_left("今天"),
                    prepare_pair_left("吃"),
                    prepare_pair_left("不存在"),
                    PairSeed(0x9e37_79b9_7f4a_7c15),
                ];
                let mut seeds = Vec::new();
                while seeds.len() < 65 {
                    seeds.extend_from_slice(&base);
                }
                for len in [0usize, 1, 3, 7, 8, 9, 17, 65] {
                    let part = &seeds[..len];
                    let mut out = vec![(f64::NAN, f64::NAN); len];
                    model.word_gain_prepared_batch(part, right, &mut out);
                    for (at, &seed) in part.iter().enumerate() {
                        let want = model.word_gain_prepared(seed, right);
                        assert_eq!(
                            out[at].0.to_bits(),
                            want.0.to_bits(),
                            "{label} {right:?} len={len} at={at} base"
                        );
                        assert_eq!(
                            out[at].1.to_bits(),
                            want.1.to_bits(),
                            "{label} {right:?} len={len} at={at} aug"
                        );
                    }
                }
            }
        }
        let _ = std::fs::remove_file(path);
    }

    /// 分块 Bloom 双位过滤:原同位、第二位不同直接拒绝;32 位全同的碰撞仍由完整
    /// `u64` 精查拒绝;两位索引重合时掩码只剩一位,真实行照常命中。
    #[test]
    fn presence_filter_uses_two_bits_per_key() {
        // 低 32 位 0x1400_0005:低 6 位与高 6 位都是 5(位索引重合)。
        let key = 0x1234_5678_1400_0005u64;
        let rows = vec![(key, [700, 900])];
        let path = temp_model_path("presence");
        write_model(&path, &rows);
        let model = ConditionalModel::open(&path).unwrap();
        let present_hits = |key: u64| {
            let (word, mask) = presence_slot::<BITS>(key as u32);
            model.present[word] & mask == mask
        };

        let (_, mask) = presence_slot::<BITS>(key as u32);
        assert_eq!(mask.count_ones(), 1);
        assert!(present_hits(key));
        assert_eq!(model.get(key), Some([700, 900]));

        // 同一个字(低 26 位不变),只翻第二位(bit 26):位图直接拒绝。
        let other = key ^ (1 << 26);
        assert_eq!((other as u32) >> 26, ((key as u32) >> 26) ^ 1);
        assert!(!present_hits(other));
        assert!(model.get(other).is_none());

        // 低 32 位完全相同、只有高位不同(原碰撞测试的 bit 40 翻转):
        // 两位全同,位图必须放行,再由完整 u64 精查拒绝。
        let collision = key ^ (1 << 40);
        assert_eq!(collision as u32, key as u32);
        assert!(present_hits(collision));
        assert!(model.get(collision).is_none());

        let _ = std::fs::remove_file(path);
    }

    /// 用一个单调裁剪的小表对比新旧转移路径:逐位分数与历史都必须相同。
    #[test]
    fn prepared_transition_matches_reference() {
        let chars = ['一', '二', '三', '四'];
        let [a, b, c, d] = chars.map(|ch| ch as u16);
        let rows = vec![
            (char_key(&[a]), [100, -100]),
            (char_key(&[b]), [200, -200]),
            (char_key(&[c]), [300, -300]),
            (char_key(&[d]), [400, 0]),
            (char_key(&[b, a]), [50, -400]),
            (char_key(&[c, b]), [60, -500]),
            (char_key(&[c, b, a]), [70, 0]),
            (char_key(&[d, c]), [EMPTY, -600]),
        ];
        let path = std::env::temp_dir().join(format!(
            "lycm-prepared-{}-{:?}.bin",
            std::process::id(),
            std::thread::current().id()
        ));
        write_model(&path, &rows);
        let model = ConditionalModel::open(&path).unwrap();
        let texts = [
            "一",
            "二",
            "三",
            "四",
            "二三",
            "二三四",
            "三二",
            "一一二三四",
            "四三二一",
            "二一三",
            "三三四四",
            "一三四二",
        ];
        for left in ["", "一", "二", "三", "二一", "四三"] {
            let start = CharHistory::from_parts(left, "");
            for text in texts {
                let (want_h, want_score) =
                    reference_score_prepared(&model, model.prepare(start), text);
                let (got_h, got_score) = model.score_prepared(model.prepare(start), text);
                assert_eq!(got_h, want_h, "history {left:?} + {text:?}");
                assert_eq!(
                    got_score.to_bits(),
                    want_score.to_bits(),
                    "score {left:?} + {text:?}: got {got_score:?} want {want_score:?}"
                );
                assert_eq!(
                    model.end_of_clause(got_h).to_bits(),
                    (model.transition(got_h, END).logp
                        - model.transition(CharHistory::default(), END).logp)
                        .clamp(-0.4, 0.4)
                        .to_bits()
                );
            }
            // 逐段调用与整串调用也须逐位一致。
            for (head, tail) in [
                ("二", "三四"),
                ("二三", "四"),
                ("二三四", ""),
                ("一", "一三四"),
            ] {
                let (mid, first) = model.score_prepared(model.prepare(start), head);
                let (end, second) = model.score_prepared(model.prepare(mid), tail);
                let (want_h, want) = reference_score_prepared(
                    &model,
                    model.prepare(start),
                    &format!("{head}{tail}"),
                );
                assert_eq!(end, want_h, "{left:?} {head:?} {tail:?}");
                assert_eq!((first + second).to_bits(), want.to_bits());
            }
        }
        let _ = std::fs::remove_file(path);
    }

    /// 坏魔数、表头阶数/槽数不符、截断与 FNV 校验失败都必须被拒绝,不能 panic。
    #[test]
    fn damaged_headers_and_checksum_are_rejected() {
        let rows = vec![(char_key(&['一' as u16]), [100, 0])];
        let valid = model_bytes(&rows);

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';

        // 表头声明的槽数(阶数)与文件实际长度不一致。
        let mut wrong_order = valid.clone();
        let declared = (rows.len() * 2 + 7) as u64;
        wrong_order[8..16].copy_from_slice(&(declared + 1).to_le_bytes());

        let truncated = valid[..valid.len() - 1].to_vec();

        let mut checksum_failure = valid.clone();
        let last = checksum_failure.len() - 1;
        checksum_failure[last] ^= 0xff;

        for (name, bytes) in [
            ("magic", bad_magic),
            ("order", wrong_order),
            ("truncated", truncated),
            ("checksum", checksum_failure),
        ] {
            let path = temp_model_path(name);
            std::fs::write(&path, &bytes).unwrap();
            assert!(ConditionalModel::open(&path).is_err(), "{name} 必须被拒绝");
            let _ = std::fs::remove_file(path);
        }
    }

    /// 未见字与「当前历史没有子节点」都必须退到低阶,不能越界或 panic。
    #[test]
    fn unseen_char_and_pruned_history_fall_back() {
        let chars = ['一', '二', '三'];
        let [a, b, c] = chars.map(|ch| ch as u16);
        let rows = vec![
            (char_key(&[a]), [300, 0]),
            (char_key(&[b]), [200, 0]),
            (char_key(&[c]), [700, 0]),
        ];
        let path = temp_model_path("fallback");
        write_model(&path, &rows);
        let model = ConditionalModel::open(&path).unwrap();

        // 表里没有 龘:按 v1 的未知字回退给 -20。
        let mut unseen_history = CharHistory::default();
        let unseen = model.advance(&mut unseen_history, '龘');
        assert_eq!(unseen.logp.to_bits(), (-20.0f64).to_bits());
        assert_eq!(unseen.order, 0);
        assert!(unseen.backed_off);
        assert_eq!(unseen_history.tokens[0], '龘' as u16);
        assert_eq!(unseen_history.len, 1);

        // 一 的回退权重为 0(没有子节点):一 -> 三 落到三的一阶分值。
        let start = CharHistory::from_parts("一", "");
        let (history, score) = model.score_prepared(model.prepare(start), "三");
        assert_eq!(history.tokens[0], c);
        assert_eq!(score.to_bits(), (700.0 / SCALE).to_bits());

        let mut direct = start;
        let transition = model.advance(&mut direct, '三');
        assert_eq!(transition.logp.to_bits(), score.to_bits());
        assert_eq!(transition.order, 1);
        assert!(transition.backed_off);

        let _ = std::fs::remove_file(path);
    }

    /// 批量 `prepared` 路径与逐字符路径在跨标点时逐位等价。
    #[test]
    fn prepared_matches_per_char_across_punctuation() {
        let [a, b, c] = ['一', '二', '三'].map(|ch| ch as u16);
        let rows = vec![
            (char_key(&[a]), [100, -50]),
            (char_key(&[b]), [200, -60]),
            (char_key(&[c]), [300, 0]),
            (char_key(&[b, a]), [50, -70]),
            (char_key(&[c, b]), [60, 0]),
            (char_key(&[c, a]), [70, 0]),
        ];
        let path = temp_model_path("punctuation");
        write_model(&path, &rows);
        let model = ConditionalModel::open(&path).unwrap();

        for left in ["", "一", "二", "一二", "二一"] {
            let start = CharHistory::from_parts(left, "");
            let prepared = model.prepare(start);
            for text in [
                "二三",
                "二三一",
                "一，二",
                "一。二三",
                "一 二、三二",
                "，一二",
                "一。二，三",
            ] {
                let (prepared_history, prepared_score) = model.score_prepared(prepared, text);
                let (char_history, char_score) = model.score_text(start, text);
                assert_eq!(prepared_history, char_history, "{left:?} + {text:?}");
                assert_eq!(
                    prepared_score.to_bits(),
                    char_score.to_bits(),
                    "{left:?} + {text:?}: {prepared_score:?} != {char_score:?}"
                );
            }
        }

        let _ = std::fs::remove_file(path);
    }

    /// 真实资产只在显式打开时跑:133 MiB 校验与位图在 debug 下很慢。
    #[test]
    #[ignore = "release-only comparison on the real 133 MiB asset"]
    fn prepared_transition_matches_real_asset() {
        let path = Path::new("../../data/conditional.bin");
        let Ok(model) = ConditionalModel::open(path) else {
            return;
        };
        let texts = [
            "真的好爽",
            "怎么办",
            "今天天气很好",
            "薅羊毛",
            "中华人民共和国",
            "一二三四五六七八",
            "的了呢吗",
        ];
        for left in ["", "薅羊毛", "今天", "这样真的"] {
            let start = CharHistory::from_parts(left, "");
            for text in texts {
                let (want_h, want) = reference_score_prepared(&model, model.prepare(start), text);
                let (got_h, got) = model.score_prepared(model.prepare(start), text);
                assert_eq!(got_h, want_h);
                assert_eq!(got.to_bits(), want.to_bits(), "{left:?} + {text:?}");
            }
        }
    }
}
