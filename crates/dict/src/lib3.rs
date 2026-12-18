//! PYD3:不存完整读音键的词典。
//!
//! 老格式(PYD2)每条记录是 `(词, 读音键, 词频)`。读音键要覆盖词里每个音节,于是同一个
//! 音节串在不同词里被反复存,占掉词典一半体积。
//!
//! 这里把完整读音键删掉,词只保留 `(词, 词频)`,另加一张**桶表**:桶名是
//! 「词长 + 前两个字的读音」,桶里是这个长度下这两个字能组成的词,按词频降序。
//!
//! 版本 2 再补「词级默认尾音 + 稀疏例外」:每个字先取全部词键里最常见的读音当默认,
//! 只有尾音不等于默认的少数词才存真实尾音。查询仍按**词自己的读音**精确匹配,不会因为
//! 「说」有古典 `yue` 就让所有含「说」的词都能被 `yue` 打出来。
//!
//! ```text
//! 头     魔数 8 | 词形数 u32 | 词频总和 u64 | 记录数 u32 | 词池长 u32 | 桶数 u32
//!        | 桶键池长 u32 | 例外记录数 u32 | 例外尾音池长 u32 | 默认读音表长 u32
//! 记录   每条 8 字节:(词池偏移 u32, 词频 u32),按桶分组、组内词频降序
//! 词池   词形,UTF-8,以 NUL 结尾
//! 桶表   每桶 8 字节:(桶键池偏移 u32, 起始记录号 u32)
//! 桶键池 桶名,UTF-8,以 NUL 结尾:第一个字节是词长,其后两个读音,以 0x01 分隔
//! 例外位图 每条记录 1 位;例外偏移 每条例外记录一个 u32;
//! 尾音池 真实尾音,音节用 `'`、多条用 `;` 分隔;默认表 每字 u32 码点 + 读音
//! ```
//!
//! 版本 1(魔数 `...\1`)仍可读,查询走逐字「全部读音」旧路径,只用于回滚旧文件。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use memmap2::Mmap;

use crate::Backing;
use crate::readings;

/// PYD4 词池里的宽字哨兵:该槽位不是定长正文,后两字节是宽字池偏移。
const WIDE: u8 = 0xFF;
/// 例外位图的 rank 块:每 512 条记录一个前缀和。
const RANK_BLOCK: usize = 512;
/// 一个词最多几个音节(与 `decoder::MAX_WORD_SYL` 一致)。
pub const MAX_SYL: usize = 8;

/// 探针:记录每次查询的规范化签名,用来量「不同查询 vs 总调用」的冗余度。
/// 只在基准里启用;上线前删除。
pub mod probe {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static Q: RefCell<HashMap<u64, (u32, bool)>> = RefCell::new(HashMap::new());
        static ON: RefCell<bool> = const { RefCell::new(false) };
        static NANOS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static AB_NANOS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    pub fn enable() {
        crate::enable_probe();
        ON.with(|o| *o.borrow_mut() = true);
    }
    pub fn reset() {
        Q.with(|q| q.borrow_mut().clear());
        NANOS.with(|n| n.set(0));
        AB_NANOS.with(|n| n.set(0));
    }
    pub fn add_nanos(ns: u64, abbrev: bool) {
        NANOS.with(|n| n.set(n.get() + ns));
        if abbrev {
            AB_NANOS.with(|n| n.set(n.get() + ns));
        }
    }
    /// (词典总耗时 ns, 其中简拼 ns)
    pub fn nanos() -> (u64, u64) {
        (NANOS.with(|n| n.get()), AB_NANOS.with(|n| n.get()))
    }
    /// 签名只取「词长 + 每个单元的字节 + 是否简拼」,这正是词典真正区分的东西。
    pub fn note(sig: u64, abbrev: bool) {
        let on = ON.with(|o| *o.borrow());
        if !on {
            return;
        }
        Q.with(|q| {
            let mut q = q.borrow_mut();
            let slot = q.entry(sig).or_insert((0, abbrev));
            slot.0 += 1;
        });
    }
    /// (总调用, 不同签名, 只出现一次的签名数, 最热签名的出现次数)
    pub fn report() -> (u64, usize, usize, u32) {
        Q.with(|q| {
            let q = q.borrow();
            let total: u64 = q.values().map(|(n, _)| *n as u64).sum();
            let once = q.values().filter(|(n, _)| *n == 1).count();
            let hot = q.values().map(|(n, _)| *n).max().unwrap_or(0);
            (total, q.len(), once, hot)
        })
    }
}

/// 用户输入的一个单元:一段音节,可能是简拼(只打了前几个字母)。
#[derive(Clone, Copy, Debug)]
pub struct Unit<'a> {
    pub text: &'a str,
    /// 是简拼:按前缀匹配音节,而不是要求整音节相等。
    pub abbrev: bool,
}

impl<'a> Unit<'a> {
    /// 全拼单元:要求音节完全相等。
    pub fn full(text: &'a str) -> Self {
        Self {
            text,
            abbrev: false,
        }
    }

    /// 简拼单元:只要音节以它开头。
    pub fn abbrev(text: &'a str) -> Self {
        Self { text, abbrev: true }
    }

    /// 这个字能否读成这个单元;能则返回对上的那条读音。
    fn fits(&self, ch: char) -> Option<&'static str> {
        readings::readings(ch).iter().copied().find(|s| {
            if self.abbrev {
                s.starts_with(self.text)
            } else {
                *s == self.text
            }
        })
    }
}

/// 迭代器里的一条词记录。
pub struct Word<'a> {
    pub word: &'a str,
    pub freq: u64,
}

/// 一条命中:词、词频,以及每个字实际对上的读音。
pub struct Match<'a> {
    pub word: &'a str,
    pub freq: u64,
    /// 与 `word` 逐字对应的读音;简拼单元给出展开后的完整音节。
    ///
    /// 定长数组而不是 `Vec`:简拼查询一个桶能命中数百条,逐条分配 `Vec` 是
    /// PYD3 早先比 PYD2 慢的主因之一。`syllable_count` 之前的前缀有效。
    pub syllables: [&'a str; MAX_SYL],
    /// `syllables` 里有效的前缀长度,等于词的字数。
    pub syllable_count: usize,
    /// 有没有简拼单元被展开。
    pub abbreviated: bool,
}

impl Match<'_> {
    /// 有效读音切片,可直接 `join("'")`。
    pub fn syllables(&self) -> &[&str] {
        &self.syllables[..self.syllable_count]
    }
}

/// 建图剪枝的工作量计数,只在探针打开时累加。
pub mod ext_stats {
    use std::sync::atomic::{AtomicU64, Ordering};
    pub static CALLS: AtomicU64 = AtomicU64::new(0);
    pub static SCANS: AtomicU64 = AtomicU64::new(0);
    pub static RECORDS: AtomicU64 = AtomicU64::new(0);
    pub static EMPTY_SCAN: AtomicU64 = AtomicU64::new(0);
    /// `lookup` 的工作量:调用数、扫过的桶数、扫过的记录数。
    pub static LK_CALLS: AtomicU64 = AtomicU64::new(0);
    pub static LK_BUCKETS: AtomicU64 = AtomicU64::new(0);
    pub static LK_RECORDS: AtomicU64 = AtomicU64::new(0);
    /// `legal` 的判据分布:`word.chars().count()` 的调用次数、长度不符直接丢弃的次数、
    /// 以及字符数可复用(按字节长度就能定死)的次数。
    pub static LEGAL_CALLS: AtomicU64 = AtomicU64::new(0);
    pub static LEGAL_LEN_REJECT: AtomicU64 = AtomicU64::new(0);
    /// 记录 `word` 的字节长度分布(1..=9 字符 → 每条记录算一次)。
    pub static WORD_BYTES: [AtomicU64; 40] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    /// 按单元数分档的耗时(1 / 2 / 3 / 4+)。
    pub static LK_NS: [AtomicU64; 4] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    /// 按单元数分档的记录数(1 / 2 / 3 / 4+)。
    pub static LK_REC_BIN: [AtomicU64; 4] = [
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
        AtomicU64::new(0),
    ];
    pub fn bin(len: usize) -> usize {
        len.saturating_sub(1).min(3)
    }
    pub fn get(v: &AtomicU64) -> u64 {
        v.load(Ordering::Relaxed)
    }
    /// `perf-metrics`:按单元数(1..=8)分档、剪枝/查词时扫过的记录数。
    /// 未开诊断构建时不存在,调用点编译成空。
    #[cfg(feature = "perf-metrics")]
    pub static EXT_RECORDS_BY_LEN: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
    #[cfg(feature = "perf-metrics")]
    pub static LK_RECORDS_BY_LEN: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

    /// 一次 `has_extension` 扫过的记录数,按查询单元数分档。
    ///
    /// 每次查询只做一次原子累加,记录数在调用方局部累加(见 `scan_extension`)。
    #[inline(always)]
    pub(crate) fn extension_records(len: usize, records: u64) {
        #[cfg(feature = "perf-metrics")]
        if records != 0 {
            EXT_RECORDS_BY_LEN[len.min(8)].fetch_add(records, Ordering::Relaxed);
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = (len, records);
    }

    /// 一次 `lookup` 扫过的记录数,按查询单元数分档。
    // 只有 `perf-metrics` 构建会累加 `records`;函数本身恒被调用(空实现)。
    #[allow(dead_code)]
    #[inline(always)]
    pub(crate) fn lookup_records(len: usize, records: u64) {
        #[cfg(feature = "perf-metrics")]
        if records != 0 {
            LK_RECORDS_BY_LEN[len.min(8)].fetch_add(records, Ordering::Relaxed);
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = (len, records);
    }

    /// 分长度记录数;未开 `perf-metrics` 时全为零。
    #[cfg(feature = "perf-metrics")]
    pub fn records_by_len() -> ([u64; 9], [u64; 9]) {
        (
            std::array::from_fn(|at| EXT_RECORDS_BY_LEN[at].load(Ordering::Relaxed)),
            std::array::from_fn(|at| LK_RECORDS_BY_LEN[at].load(Ordering::Relaxed)),
        )
    }

    /// 分长度记录数;未开 `perf-metrics` 时全为零。
    #[cfg(not(feature = "perf-metrics"))]
    pub fn records_by_len() -> ([u64; 9], [u64; 9]) {
        ([0; 9], [0; 9])
    }

    /// 清零分长度记录数。
    #[cfg(feature = "perf-metrics")]
    pub fn reset_by_len() {
        for v in EXT_RECORDS_BY_LEN.iter().chain(LK_RECORDS_BY_LEN.iter()) {
            v.store(0, Ordering::Relaxed);
        }
    }

    /// 清零分长度记录数。
    #[cfg(not(feature = "perf-metrics"))]
    pub fn reset_by_len() {}

    pub fn reset() {
        for v in [
            &CALLS,
            &SCANS,
            &RECORDS,
            &EMPTY_SCAN,
            &LK_CALLS,
            &LK_BUCKETS,
            &LK_RECORDS,
        ] {
            v.store(0, Ordering::Relaxed);
        }
        for v in LK_NS.iter().chain(LK_REC_BIN.iter()) {
            v.store(0, Ordering::Relaxed);
        }
        for v in [&LEGAL_CALLS, &LEGAL_LEN_REJECT] {
            v.store(0, Ordering::Relaxed);
        }
        for v in WORD_BYTES.iter() {
            v.store(0, Ordering::Relaxed);
        }
        reset_by_len();
    }
    pub fn dump() -> [(&'static str, u64); 7] {
        [
            ("EXT_CALLS", get(&CALLS)),
            ("EXT_SCANS", get(&SCANS)),
            ("EXT_RECORDS", get(&RECORDS)),
            ("EXT_EMPTY_SCAN", get(&EMPTY_SCAN)),
            ("LK_CALLS", get(&LK_CALLS)),
            ("LK_BUCKETS", get(&LK_BUCKETS)),
            ("LK_RECORDS", get(&LK_RECORDS)),
        ]
    }
}

/// 不存读音的词典。
pub const MAGIC4: &[u8; 8] = b"PYD4\x00\x00\x00\x01";
const HEAD4: usize = 64;
/// 词池里宽字词（CJK 扩展 B，UTF-8 四字节）的哨兵；合法 UTF-8 不出现 0xFF。
const V4_WIDE: u8 = 0xFF;

/// PYD4 的索引：桶名换成音节号，词池定长，词频一字节。
///
/// 桶名 = (词长, 首音节号, 次音节号)，音节表按字节序排好，所以单元号的升序
/// 与 PYD3 的桶名字节序完全一致——桶的先后、区间语义都原样保留。
struct V4 {
    /// 每个音节在 backing 里的绝对起点（音节表是 UTF-8 + NUL）。
    syl_at: Vec<u32>,
    /// 词长表，升序。
    lens: Range<usize>,
    /// 存在的单元，升序；下标就是桶号。
    cells: Vec<u32>,
    /// 每桶首条记录号。
    starts: Vec<u32>,
    /// 每桶在词池里的基址（相对词池起点）。
    base: Vec<u32>,
    /// 每桶的词长。桶位图已经能推出，但热路径每取一条记录都要做一次除法，
    /// 加载时摊平成一张 u8 表。
    bucket_len: Vec<u8>,
    /// 宽字词池。
    wide: Range<usize>,
    /// 每个字的固定字节数。
    stride: usize,
    nsyl: usize,
    /// u8 词频码 → 词频。
    freq: Vec<u64>,
}

/// 桶扫描的坐标：词长、音节数、位图基址、首/次音节区间。
struct ScanCoords {
    len: usize,
    nsyl: usize,
    base: usize,
    s1: Range<usize>,
    s2: Range<usize>,
}

/// PYD4 加载失败的原因。`from_bytes` 保持 `Option` 兼容旧调用方，
/// 需要区分「截断 / 越界 / 不是 PYD4」时用 [`Dictionary3::try_from_bytes`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictError {
    NotPyd4,
    Truncated,
    ArithmeticOverflow,
    BadLayout(&'static str),
    BadIndex(&'static str),
    BadUtf8,
}

impl std::fmt::Display for DictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPyd4 => write!(f, "不是 PYD4 词典"),
            Self::Truncated => write!(f, "PYD4 段长度越界"),
            Self::ArithmeticOverflow => write!(f, "PYD4 段长算术溢出"),
            Self::BadLayout(why) => write!(f, "PYD4 布局不合法:{why}"),
            Self::BadIndex(why) => write!(f, "PYD4 索引越界:{why}"),
            Self::BadUtf8 => write!(f, "PYD4 字符串不是合法 UTF-8"),
        }
    }
}

impl std::error::Error for DictError {}

/// 写盘失败的原因。`pack` 保持返回 `Vec<u8>` 的旧签名（调用方很多），
/// 超限时以这个错误 panic；导入用户文件等需要处理的路径请用 [`Dictionary3::try_pack`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackError {
    TooManyBuckets(usize),
    BucketTooLarge { bucket: usize, rows: usize },
    WidePoolOverflow(usize),
    TooManyRecords(usize),
    TotalOverflow(u64),
    SectionTooLarge(&'static str),
}

impl std::fmt::Display for PackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyBuckets(n) => write!(f, "桶数 {n} 超过 u16 上限"),
            Self::BucketTooLarge { bucket, rows } => {
                write!(f, "第 {bucket} 个桶有 {rows} 条记录，超过 u16 上限")
            }
            Self::WidePoolOverflow(at) => write!(f, "宽字池偏移 {at} 超过 u16 上限"),
            Self::TooManyRecords(n) => write!(f, "记录数 {n} 超过 u32 上限"),
            Self::TotalOverflow(total) => write!(f, "词频总和 {total} 溢出 u64"),
            Self::SectionTooLarge(what) => write!(f, "{what} 超过 u32 上限"),
        }
    }
}

impl std::error::Error for PackError {}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, DictError> {
    let raw = bytes.get(at..at + 4).ok_or(DictError::Truncated)?;
    Ok(u32::from_le_bytes(raw.try_into().expect("4 字节")))
}

fn take_section(at: &mut usize, len: usize, total: usize) -> Result<Range<usize>, DictError> {
    let end = at.checked_add(len).ok_or(DictError::ArithmeticOverflow)?;
    if end > total {
        return Err(DictError::Truncated);
    }
    let range = *at..end;
    *at = end;
    Ok(range)
}

fn bit_set(bytes: &[u8], bits: &Range<usize>, i: usize) -> bool {
    bytes
        .get(bits.start + i / 8)
        .is_some_and(|byte| byte >> (i % 8) & 1 == 1)
}

/// `[start, end)` 里置位的个数。整字走 `u64::count_ones()`，只有首尾不足一字的
/// 部分逐字节处理；load 的 rank 前缀和与查询期的 rank 共用这一份。
fn popcount_range(bits: &[u8], start: usize, end: usize) -> usize {
    if start >= end {
        return 0;
    }
    let first = start / 8;
    let last = (end - 1) / 8;
    if first == last {
        let lo = start % 8;
        let hi = (end - 1) % 8;
        let mask = (((1u16 << (hi - lo + 1)) - 1) << lo) as u8;
        return (bits[first] & mask).count_ones() as usize;
    }
    let mut sum = 0usize;
    let lo = start % 8;
    let mid_start = if lo == 0 {
        first
    } else {
        sum += (bits[first] & (0xFFu8 << lo)).count_ones() as usize;
        first + 1
    };
    let mut i = mid_start;
    while i + 8 <= last {
        let word = u64::from_le_bytes(bits[i..i + 8].try_into().expect("8 字节"));
        sum += word.count_ones() as usize;
        i += 8;
    }
    while i < last {
        sum += bits[i].count_ones() as usize;
        i += 1;
    }
    let hi = (end - 1) % 8;
    let mask = if hi == 7 {
        0xFF
    } else {
        ((1u16 << (hi + 1)) - 1) as u8
    };
    sum + (bits[last] & mask).count_ones() as usize
}

fn v4_freq_table(max: u32, bits: u8) -> Option<Vec<u64>> {
    if bits > 16 {
        return None;
    }
    let len = 1usize << bits;
    let steps = (len - 1).max(1) as f64;
    let hi = (max.max(2) as f64).log2();
    Some(
        (0..len)
            .map(|q| {
                if q == 0 {
                    1
                } else {
                    // 与 Python 的 `round()` 一致：.5 取偶，而不是 Rust `round()`
                    // 的远离零。词频码要和 `dict/scripts/experiments/pyd4_encode.py`
                    // 逐字节一致，这一条不能各写一套。
                    (2f64.powf(q as f64 / steps * hi).round_ties_even() as u64).max(1)
                }
            })
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_records(
    bytes: &[u8],
    recs: &Range<usize>,
    words: &Range<usize>,
    wide: &Range<usize>,
    bits: &Range<usize>,
    offsets: &Range<usize>,
    tails: &Range<usize>,
    sizes: &Range<usize>,
    starts: &[u32],
    base: &[u32],
    bucket_len: &[u8],
    freq: &[u64],
    records: usize,
    pool_len: usize,
    tail_count: usize,
    stride: usize,
    bucket_count: usize,
) -> Result<(), DictError> {
    let mut rank = 0usize;
    for bucket in 0..bucket_count {
        let at = sizes.start + bucket * 2;
        let size = u16::from_le_bytes(
            bytes
                .get(at..at + 2)
                .ok_or(DictError::Truncated)?
                .try_into()
                .expect("2 字节"),
        ) as usize;
        let len = usize::from(bucket_len[bucket]);
        let slot_bytes = stride
            .checked_mul(len)
            .ok_or(DictError::ArithmeticOverflow)?;
        let rec_start = starts[bucket] as usize;
        let pool_base = base[bucket] as usize;
        let mut previous = u8::MAX;
        for j in 0..size {
            let record = rec_start
                .checked_add(j)
                .ok_or(DictError::ArithmeticOverflow)?;
            if record >= records {
                return Err(DictError::BadIndex("record"));
            }
            let code = *bytes.get(recs.start + record).ok_or(DictError::Truncated)?;
            if usize::from(code) >= freq.len() {
                return Err(DictError::BadIndex("freq code"));
            }
            if code > previous {
                return Err(DictError::BadLayout("bucket not sorted by freq code"));
            }
            previous = code;
            let off = j
                .checked_mul(slot_bytes)
                .and_then(|v| pool_base.checked_add(v))
                .ok_or(DictError::ArithmeticOverflow)?;
            let pool_end = off
                .checked_add(slot_bytes)
                .ok_or(DictError::ArithmeticOverflow)?;
            if pool_end > pool_len {
                return Err(DictError::BadIndex("word pool"));
            }
            let slot_start = words
                .start
                .checked_add(off)
                .ok_or(DictError::ArithmeticOverflow)?;
            let slot_end = slot_start
                .checked_add(slot_bytes)
                .ok_or(DictError::ArithmeticOverflow)?;
            let slot = bytes
                .get(slot_start..slot_end)
                .ok_or(DictError::Truncated)?;
            if slot.first() == Some(&V4_WIDE) {
                if slot.len() < 3 {
                    return Err(DictError::BadLayout("wide slot"));
                }
                let wide_off = usize::from(slot[1]) | (usize::from(slot[2]) << 8);
                if wide_off >= wide.len() {
                    return Err(DictError::BadIndex("wide offset"));
                }
                let start = wide
                    .start
                    .checked_add(wide_off)
                    .ok_or(DictError::ArithmeticOverflow)?;
                let rest = bytes.get(start..wide.end).ok_or(DictError::Truncated)?;
                let n = rest
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or(DictError::Truncated)?;
                let word = std::str::from_utf8(&rest[..n]).map_err(|_| DictError::BadUtf8)?;
                if word.chars().count() != len {
                    return Err(DictError::BadLayout("wide word length"));
                }
            } else {
                let word = std::str::from_utf8(slot).map_err(|_| DictError::BadUtf8)?;
                if word.chars().count() != len {
                    return Err(DictError::BadLayout("word length"));
                }
            }
            if bit_set(bytes, bits, record) {
                if rank >= tail_count {
                    return Err(DictError::BadIndex("tail rank"));
                }
                let off_at = offsets
                    .start
                    .checked_add(rank * 4)
                    .ok_or(DictError::ArithmeticOverflow)?;
                let off = read_u32(bytes, off_at)? as usize;
                if off >= tails.len() {
                    return Err(DictError::BadIndex("tail offset"));
                }
                let start = tails
                    .start
                    .checked_add(off)
                    .ok_or(DictError::ArithmeticOverflow)?;
                let rest = bytes.get(start..tails.end).ok_or(DictError::Truncated)?;
                let n = rest
                    .iter()
                    .position(|&b| b == 0)
                    .ok_or(DictError::Truncated)?;
                std::str::from_utf8(&rest[..n]).map_err(|_| DictError::BadUtf8)?;
                rank += 1;
            }
        }
    }
    if rank != tail_count {
        return Err(DictError::BadLayout("tail count"));
    }
    Ok(())
}

/// 解析 PYD4 字节。`deep` 为真时逐记录核对词池、词频码与例外索引；
/// 为假时只核对段算术与桶表（mmap 启动仍保持零逐条解析）。
fn from_v4(backing: Backing, deep: bool) -> Result<Dictionary3, DictError> {
    let bytes: &[u8] = &backing;
    if bytes.len() < HEAD4 || &bytes[..8] != MAGIC4 {
        return Err(DictError::NotPyd4);
    }
    let count = read_u32(bytes, 8)? as usize;
    let total = u64::from_le_bytes(bytes[12..20].try_into().map_err(|_| DictError::Truncated)?);
    let records = read_u32(bytes, 20)? as usize;
    let nsyl = read_u32(bytes, 24)? as usize;
    let nlens = read_u32(bytes, 28)? as usize;
    let bucket_count = read_u32(bytes, 32)? as usize;
    let tail_count = read_u32(bytes, 36)? as usize;
    let tail_len = read_u32(bytes, 40)? as usize;
    let default_len = read_u32(bytes, 44)? as usize;
    let freq_max = read_u32(bytes, 48)?;
    let pool_len = read_u32(bytes, 52)? as usize;
    let wide_len = read_u32(bytes, 56)? as usize;
    let stride = usize::from(bytes[60]);
    let freq_bits = bytes[61];
    if count > records {
        return Err(DictError::BadLayout("count > records"));
    }
    if !(3..=16).contains(&stride) {
        return Err(DictError::BadLayout("stride"));
    }
    if freq_bits > 16 {
        return Err(DictError::BadLayout("freq bits"));
    }
    if bucket_count > 0 && (nsyl == 0 || nlens == 0) {
        return Err(DictError::BadLayout("bucket without syllables/lengths"));
    }
    // 音节表每项至少 2 字节（1 字节音节 + NUL），头的 nsyl 不可能超过文件长度。
    // 先挡住再 `with_capacity`，否则损坏头里的 40 亿会让加载直接 OOM。
    if nsyl > bytes.len() || nlens > bytes.len() {
        return Err(DictError::Truncated);
    }

    let mut at = HEAD4;
    let mut syl_at = Vec::with_capacity(nsyl);
    let mut previous_syl: Option<&[u8]> = None;
    for _ in 0..nsyl {
        let end = bytes
            .get(at..)
            .ok_or(DictError::Truncated)?
            .iter()
            .position(|&b| b == 0)
            .map(|n| at + n)
            .ok_or(DictError::Truncated)?;
        let syllable = &bytes[at..end];
        if syllable.is_empty() {
            return Err(DictError::BadLayout("empty syllable"));
        }
        std::str::from_utf8(syllable).map_err(|_| DictError::BadUtf8)?;
        if let Some(prev) = previous_syl
            && prev >= syllable
        {
            return Err(DictError::BadLayout("syllables not sorted"));
        }
        previous_syl = Some(syllable);
        syl_at.push(u32::try_from(at).map_err(|_| DictError::ArithmeticOverflow)?);
        at = end + 1;
    }
    let lens = take_section(&mut at, nlens, bytes.len())?;
    let cells_per_len = nsyl
        .checked_mul(nsyl)
        .ok_or(DictError::ArithmeticOverflow)?;
    let cells_total = nlens
        .checked_mul(cells_per_len)
        .ok_or(DictError::ArithmeticOverflow)?;
    if cells_total as u64 > u64::from(u32::MAX) + 1 {
        return Err(DictError::ArithmeticOverflow);
    }
    for i in 0..nlens {
        let len = bytes[lens.start + i];
        if !(1..=MAX_SYL as u8).contains(&len) {
            return Err(DictError::BadLayout("word length"));
        }
        if i > 0 && bytes[lens.start + i - 1] >= len {
            return Err(DictError::BadLayout("word lengths not sorted"));
        }
    }
    let bitmap_len = cells_total
        .checked_add(7)
        .ok_or(DictError::ArithmeticOverflow)?
        / 8;
    let bitmap = take_section(&mut at, bitmap_len, bytes.len())?;
    if bucket_count > bitmap_len.saturating_mul(8) {
        return Err(DictError::BadLayout("bucket count > bitmap bits"));
    }
    let sizes = take_section(
        &mut at,
        bucket_count
            .checked_mul(2)
            .ok_or(DictError::ArithmeticOverflow)?,
        bytes.len(),
    )?;
    let recs = take_section(&mut at, records, bytes.len())?;
    let words = take_section(&mut at, pool_len, bytes.len())?;
    let wide = take_section(&mut at, wide_len, bytes.len())?;
    let bits = take_section(
        &mut at,
        records
            .checked_add(7)
            .ok_or(DictError::ArithmeticOverflow)?
            / 8,
        bytes.len(),
    )?;
    let offsets = take_section(
        &mut at,
        tail_count
            .checked_mul(4)
            .ok_or(DictError::ArithmeticOverflow)?,
        bytes.len(),
    )?;
    let tails = take_section(&mut at, tail_len, bytes.len())?;
    let defaults = take_section(&mut at, default_len, bytes.len())?;
    if at != bytes.len() {
        return Err(DictError::Truncated);
    }

    // 位图按字迭代：桶数远少于 cells_total，逐位扫是白费。
    let mut cells = Vec::with_capacity(bucket_count);
    for (word_at, chunk) in bytes[bitmap.clone()].chunks(8).enumerate() {
        let mut buf = [0u8; 8];
        buf[..chunk.len()].copy_from_slice(chunk);
        let mut word = u64::from_le_bytes(buf);
        while word != 0 {
            let bit = word.trailing_zeros() as usize;
            let cell = word_at * 64 + bit;
            if cell >= cells_total {
                return Err(DictError::BadIndex("bitmap bit past cells"));
            }
            cells.push(u32::try_from(cell).map_err(|_| DictError::ArithmeticOverflow)?);
            word &= word - 1;
        }
    }
    if cells.len() != bucket_count {
        return Err(DictError::BadLayout("bucket count != bitmap popcount"));
    }

    // 桶起点与词池基址：由每桶条数前缀和推出，磁盘上不存。
    let mut starts = Vec::with_capacity(bucket_count + 1);
    let mut base = Vec::with_capacity(bucket_count + 1);
    let mut bucket_len = Vec::with_capacity(bucket_count);
    let mut rec = 0usize;
    let mut pool = 0usize;
    for (i, &cell) in cells.iter().enumerate() {
        let cell = cell as usize;
        let len_id = cell / cells_per_len;
        let len = bytes
            .get(lens.start + len_id)
            .copied()
            .ok_or(DictError::BadIndex("length id"))? as usize;
        let size = u16::from_le_bytes(
            bytes
                .get(sizes.start + i * 2..sizes.start + i * 2 + 2)
                .ok_or(DictError::Truncated)?
                .try_into()
                .expect("2 字节"),
        ) as usize;
        starts.push(u32::try_from(rec).map_err(|_| DictError::ArithmeticOverflow)?);
        base.push(u32::try_from(pool).map_err(|_| DictError::ArithmeticOverflow)?);
        bucket_len.push(len as u8);
        rec = rec.checked_add(size).ok_or(DictError::ArithmeticOverflow)?;
        let bytes_per_bucket = stride
            .checked_mul(len)
            .and_then(|v| v.checked_mul(size))
            .ok_or(DictError::ArithmeticOverflow)?;
        pool = pool
            .checked_add(bytes_per_bucket)
            .ok_or(DictError::ArithmeticOverflow)?;
        if rec > records || pool > pool_len {
            return Err(DictError::BadIndex("bucket spans past section"));
        }
    }
    if rec != records || pool != pool_len {
        return Err(DictError::BadLayout("bucket spans"));
    }
    starts.push(rec as u32);
    base.push(pool as u32);

    let mut default_index = Vec::new();
    {
        let mut pos = defaults.start;
        while pos + 4 <= defaults.end {
            let ch = read_u32(bytes, pos)?;
            let Some(ch) = char::from_u32(ch) else {
                return Err(DictError::BadLayout("default codepoint"));
            };
            let text = pos + 4;
            let len = bytes
                .get(text..defaults.end)
                .ok_or(DictError::Truncated)?
                .iter()
                .position(|&b| b == 0)
                .ok_or(DictError::Truncated)?;
            let syllable = &bytes[text..text + len];
            if syllable.is_empty() {
                return Err(DictError::BadLayout("empty default reading"));
            }
            std::str::from_utf8(syllable).map_err(|_| DictError::BadUtf8)?;
            if let Some(&(prev, _)) = default_index.last()
                && prev >= ch
            {
                return Err(DictError::BadLayout("defaults not sorted"));
            }
            default_index.push((
                ch,
                u32::try_from(text).map_err(|_| DictError::ArithmeticOverflow)?,
            ));
            pos = text + len + 1;
        }
        if pos != defaults.end {
            return Err(DictError::Truncated);
        }
    }

    let mut rank_blocks = Vec::with_capacity(records.div_ceil(RANK_BLOCK));
    let mut seen = 0usize;
    let bit_bytes = &bytes[bits.clone()];
    for block in 0..records.div_ceil(RANK_BLOCK) {
        rank_blocks.push(u32::try_from(seen).map_err(|_| DictError::ArithmeticOverflow)?);
        let start = block * RANK_BLOCK;
        let stop = (start + RANK_BLOCK).min(records);
        seen = seen
            .checked_add(popcount_range(bit_bytes, start, stop))
            .ok_or(DictError::ArithmeticOverflow)?;
    }
    if seen != tail_count {
        return Err(DictError::BadLayout("tail count != exception bits"));
    }

    let freq = v4_freq_table(freq_max, freq_bits).ok_or(DictError::BadLayout("freq table"))?;
    if deep {
        validate_records(
            bytes,
            &recs,
            &words,
            &wide,
            &bits,
            &offsets,
            &tails,
            &sizes,
            &starts,
            &base,
            &bucket_len,
            &freq,
            records,
            pool_len,
            tail_count,
            stride,
            bucket_count,
        )?;
    }

    let v4 = V4 {
        syl_at,
        lens,
        cells,
        starts,
        base,
        bucket_len,
        wide,
        stride,
        nsyl,
        freq,
    };
    Ok(Dictionary3 {
        backing,
        recs,
        words,
        bits,
        offsets,
        tails,
        defaults,
        default_index,
        count,
        total,
        records,
        bucket_count,
        tail_count,
        rank_blocks,
        v4,
    })
}

pub struct Dictionary3 {
    backing: Backing,
    recs: Range<usize>,
    words: Range<usize>,
    /// 不同词形数。
    count: usize,
    /// 词频总和,按不同词形计一次。
    total: u64,
    /// 记录数(同一词可能因多音字进多个桶)。
    records: usize,
    bucket_count: usize,
    /// 版本 2 的例外位图:第 i 位为 1 表示第 i 条记录的尾音不等于规范首选音。
    bits: Range<usize>,
    /// 每条例外记录在尾音池里的偏移。
    offsets: Range<usize>,
    /// 例外尾音字符串池,音节用 `'` 分隔、多条用 `;` 分隔、NUL 结尾。
    tails: Range<usize>,
    /// 建库时每个字的默认读音表;查询用它拼默认尾音。
    defaults: Range<usize>,
    /// 按字排好的默认读音偏移(指向 `defaults` 内的音节串)。
    default_index: Vec<(char, u32)>,
    tail_count: usize,
    /// 每 RANK_BLOCK 条记录之前的置位数,用来把记录号换成例外序号。
    rank_blocks: Vec<u32>,
    /// PYD4 索引:桶与词池的唯一访问路径。
    v4: V4,
}

fn is_hanzi(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(|c| {
            matches!(c as u32,
                0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
                    | 0x20000..=0x2A6DF | 0x2A700..=0x2EBEF | 0x30000..=0x323AF)
        })
}

/// 桶号集合。精确键查询命中至多一个桶,不分配堆。
enum Buckets {
    None,
    One(usize),
    Range(Range<usize>),
    Sparse(Vec<usize>),
}

impl Buckets {
    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        let (a, b, c) = match self {
            Buckets::None => (0, 0, &[][..]),
            Buckets::One(at) => (*at, *at + 1, &[][..]),
            Buckets::Range(range) => (range.start, range.end, &[][..]),
            Buckets::Sparse(list) => (0, 0, list.as_slice()),
        };
        (a..b).chain(c.iter().copied())
    }

    fn count(&self) -> usize {
        match self {
            Buckets::None => 0,
            Buckets::One(_) => 1,
            Buckets::Range(range) => range.len(),
            Buckets::Sparse(list) => list.len(),
        }
    }
}

/// 桶名能替 `match_record`(私有) 担保多少个字。
///
/// 桶名叫「词长 + 第一个读音 + 0x01 + 第二个读音」,是建桶时从词的实际读音算出来的;
/// 扫描只取「词长等于单元数、且两个读音满足单元约束」的桶。于是桶内每条记录都必然:
///
/// * 字数等于单元数;
/// * 第一个字读得出首单元(简拼时只保证读音以它开头,`fits` 的规则相同,仍然成立);
/// * 两个字及以上时,第二个字读得出次单元。
///
/// 单字词的桶没有第二段,只担保一个字。首单元是简拼时桶名靠区间扫描,担保不变。
fn bucket_verified(units: &[Unit<'_>]) -> usize {
    units.len().min(2)
}

/// 归并里的一个桶:桶内按**词频码值**降序、同码按词形升序排好,`head` 是当前候选。
/// 码值解码后可能等频，最终顺序由 [`finish_matches`] 收口。
///
/// `cur..end` 是尚未检查的记录区间,`advance` 逐条核对到下一个合法词。
struct BucketSource<'a> {
    dict: &'a Dictionary3,
    bucket: usize,
    cur: usize,
    end: usize,
    first: &'a str,
    second: &'a str,
    head: Option<Match<'a>>,
}

impl<'a> BucketSource<'a> {
    /// 前进到下一条合法词;没有就置空。
    fn advance(&mut self, units: &[Unit<'_>], abbrev: bool) {
        while self.cur < self.end {
            let i = self.cur;
            self.cur += 1;
            let entry = self.dict.at_in(self.bucket, i);
            let Some(syllables) =
                self.dict
                    .match_record(i, entry.word, units, self.first, self.second)
            else {
                continue;
            };
            self.head = Some(Match {
                word: entry.word,
                freq: entry.freq,
                syllables,
                syllable_count: units.len(),
                abbreviated: abbrev,
            });
            return;
        }
        self.head = None;
    }
}

/// 读音与按键逐音节相等的个数,多桶命中时挑更贴的那个。
fn exact_units(syllables: &[&str], count: usize, units: &[Unit<'_>]) -> usize {
    syllables[..count]
        .iter()
        .zip(units)
        .filter(|(syllable, unit)| **syllable == unit.text)
        .count()
}

/// 收口:严格按(解码词频降序, 词形升序)排,同一个词只留一条。
///
/// 桶内按**码值**降序排,而码值解码后可能相等(例如两个相邻码都还原成 2)。
/// 不同码的等频词在桶内不保证词形升序,归并时同一个词就可能隔着另一个词出现;
/// 单桶查询也会因此顺序错。这里只在确实逆序时排序,再按词形去重,保留逐音节
/// 更贴的那条读音。绝大多数查询本来就有序,只多一次 O(n) 检查。
fn finish_matches<'a>(
    mut out: Vec<Match<'a>>,
    units: &[Unit<'_>],
    dedup_all: bool,
) -> Vec<Match<'a>> {
    let ordered = out.windows(2).all(|pair| {
        pair[0].freq > pair[1].freq
            || (pair[0].freq == pair[1].freq && pair[0].word <= pair[1].word)
    });
    if !ordered {
        out.sort_by(|a, b| b.freq.cmp(&a.freq).then(a.word.cmp(b.word)));
    }
    out.dedup_by(|later, earlier| {
        if earlier.word != later.word {
            return false;
        }
        let later_exact = exact_units(&later.syllables, later.syllable_count, units);
        let earlier_exact = exact_units(&earlier.syllables, earlier.syllable_count, units);
        if later.freq > earlier.freq || (later.freq == earlier.freq && later_exact > earlier_exact)
        {
            std::mem::swap(earlier, later);
        }
        true
    });
    if dedup_all {
        // 多桶命中时同一个词可能因为不同桶的码值不同而拿到不同解码词频，
        // 排序后不一定相邻。用词形集合收口，保留排序后的第一条（词频最高）。
        let mut seen: HashSet<&str> = HashSet::with_capacity(out.len());
        out.retain(|hit| seen.insert(hit.word));
    }
    out
}

/// 归并堆的一项:哪个桶、当前候选的词频与词形。
///
/// 大顶堆:词频高的优先;同频时词形小的优先;全平时桶序小的优先。前两条与旧的
/// 「收集后按(词频降序, 词形升序)排序」一致,最后一条复现旧实现的插入序:
/// 同一个词形的多个读音词频、词形都相同,旧实现保留先遇到的桶,这里同样。
struct HeapHead<'a> {
    freq: u64,
    word: &'a str,
    source: usize,
}

impl Ord for HeapHead<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.freq
            .cmp(&other.freq)
            .then_with(|| other.word.cmp(self.word))
            .then_with(|| other.source.cmp(&self.source))
    }
}

impl PartialOrd for HeapHead<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for HeapHead<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for HeapHead<'_> {}

/// 一次查词桶扫描的覆盖范围(只读诊断用)。
///
/// [`Dictionary3::lookup`] 本身不按条数截断候选:桶扫描覆盖到的记录都会被逐条
/// 复核。这里把「扫了多少条记录」与「有没有上限截断」摊开给诊断方看;生产查询
/// 路径不读它,也不为它多做任何工作。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// 桶扫描覆盖的记录数。
    pub scanned: u32,
    /// 生效的结果上限;0 表示不截断。
    pub cap: u32,
    /// 查询达到结果上限,答案可能不完整。
    pub cap_hit: bool,
}

impl ScanStats {
    /// 扫描给出了完整答案。
    pub fn complete(&self) -> bool {
        !self.cap_hit
    }
}

impl Dictionary3 {
    /// 从二进制字节建立视图。魔数或结构不符返回 None。
    ///
    /// 这是 mmap 启动路径：只核对段算术与桶表，不逐条扫记录。需要把不可信文件
    /// 挡在门外时用 [`Self::try_from_bytes`]，它会把坏记录也变成 `Err`。
    pub fn from_bytes(backing: Backing) -> Option<Self> {
        {
            let bytes: &[u8] = &backing;
            if bytes.len() >= 8 && &bytes[..8] == MAGIC4 {
                return from_v4(backing, false).ok();
            }
        }
        // PYD3 读路径已删除:新二进制只认 PYD4。回滚档要先转码
        // (`dict/scripts/pyd4.py`) —— 不要在这里加回旧格式分支。
        None
    }

    /// 从不可信字节加载：段算术、桶表、每条记录的词池/词频/例外索引全部核对。
    ///
    /// 任意损坏字节返回 `Err`，不会在后续 `lookup` / `iter` 里 panic。
    /// 启动热路径仍用 [`Self::from_bytes`]；这条留给导入、夹具校验和模糊测试。
    pub fn try_from_bytes(backing: Backing) -> Result<Self, DictError> {
        from_v4(backing, true)
    }

    /// 和 [`Self::from_path`] 相同，但走完整校验。
    pub fn try_from_path(path: &std::path::Path) -> Result<Self, DictError> {
        let file = std::fs::File::open(path).map_err(|_| DictError::Truncated)?;
        let mapped = unsafe { Mmap::map(&file) }.map_err(|_| DictError::Truncated)?;
        Self::try_from_bytes(Backing::Mapped(mapped))
    }
    // ---- PYD4 访问器 --------------------------------------------------

    fn v4(&self) -> &V4 {
        &self.v4
    }

    fn v4_syl(&self, id: usize) -> &str {
        let bytes: &[u8] = &self.backing;
        let Some(&at) = self.v4().syl_at.get(id) else {
            return "";
        };
        let Some(rest) = bytes.get(at as usize..) else {
            return "";
        };
        let n = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        std::str::from_utf8(&rest[..n]).unwrap_or("")
    }

    /// 音节号区间：全拼取恰好一个，简拼取「以该串开头」的连续一段。
    fn v4_syl_span(&self, text: &str, abbrev: bool) -> Option<(usize, usize)> {
        let n = self.v4().nsyl;
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.v4_syl(mid) < text {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if !abbrev {
            return (lo < n && self.v4_syl(lo) == text).then_some((lo, lo + 1));
        }
        let start = lo;
        let mut end = lo;
        while end < n && self.v4_syl(end).starts_with(text) {
            end += 1;
        }
        (end > start).then_some((start, end))
    }

    fn v4_len_id(&self, len: usize) -> Option<usize> {
        let bytes: &[u8] = &self.backing;
        let lens = self.v4().lens.clone();
        bytes[lens].binary_search(&u8::try_from(len).ok()?).ok()
    }

    fn v4_bucket_cell(&self, bucket: usize) -> usize {
        self.v4()
            .cells
            .get(bucket)
            .copied()
            .map_or(0, |c| c as usize)
    }

    fn v4_bucket_len(&self, bucket: usize) -> usize {
        self.v4()
            .bucket_len
            .get(bucket)
            .copied()
            .map_or(0, usize::from)
    }

    /// 单元区间 → 桶号区间。cells 升序，所以两者一一连续。
    fn v4_cell_span(&self, lo: usize, hi: usize) -> Buckets {
        let cells = &self.v4().cells;
        let a = cells.partition_point(|&c| (c as usize) < lo);
        let b = cells.partition_point(|&c| (c as usize) < hi);
        if b <= a {
            Buckets::None
        } else if b - a == 1 {
            Buckets::One(a)
        } else {
            Buckets::Range(a..b)
        }
    }

    /// 在 `[lo, hi)` 的桶里找第一个满足坐标条件的桶，不分配。
    fn v4_cell_first(
        &self,
        lo: usize,
        hi: usize,
        nsyl: usize,
        s1: Range<usize>,
        s2: Range<usize>,
        diagonal: bool,
    ) -> Option<usize> {
        let cells = &self.v4().cells;
        let start = cells.partition_point(|&c| (c as usize) < lo);
        for (offset, &cell) in cells[start..].iter().enumerate() {
            let cell = cell as usize;
            if cell >= hi {
                break;
            }
            let a = (cell / nsyl) % nsyl;
            let b = cell % nsyl;
            if if diagonal {
                a == b
            } else {
                s1.contains(&a) && s2.contains(&b)
            } {
                return Some(start + offset);
            }
        }
        None
    }

    /// 同一区间的全部桶；连续时折叠成区间，避免给归并堆塞一张稀疏表。
    fn v4_cell_filter(
        &self,
        lo: usize,
        hi: usize,
        nsyl: usize,
        s1: Range<usize>,
        s2: Range<usize>,
        diagonal: bool,
    ) -> Buckets {
        let cells = &self.v4().cells;
        let start = cells.partition_point(|&c| (c as usize) < lo);
        let end = cells.partition_point(|&c| (c as usize) < hi);
        let mut out = Vec::new();
        for (i, &cell) in cells.iter().enumerate().take(end).skip(start) {
            let cell = cell as usize;
            let a = (cell / nsyl) % nsyl;
            let b = cell % nsyl;
            let ok = if diagonal {
                a == b
            } else {
                s1.contains(&a) && s2.contains(&b)
            };
            if ok {
                out.push(i);
            }
        }
        match out.as_slice() {
            [] => Buckets::None,
            [only] => Buckets::One(*only),
            [first, ..] if out.last().is_some_and(|last| last - first + 1 == out.len()) => {
                Buckets::Range(*first..*first + out.len())
            }
            _ => Buckets::Sparse(out),
        }
    }

    /// 一次扫描的坐标（词长、音节数、位图基址、首/次音节区间）。
    /// [`Self::v4_scan`] 与 [`Self::v4_scan_first`] 共用，避免两套坐标各写一遍。
    fn v4_scan_coords(
        &self,
        len: usize,
        first: Unit<'_>,
        second: Option<Unit<'_>>,
    ) -> Option<ScanCoords> {
        let len_id = self.v4_len_id(len)?;
        let nsyl = self.v4().nsyl;
        let base = len_id.checked_mul(nsyl)?.checked_mul(nsyl)?;
        let (s1lo, s1hi) = self.v4_syl_span(first.text, first.abbrev)?;
        if len == 1 {
            return Some(ScanCoords {
                len,
                nsyl,
                base,
                s1: s1lo..s1hi,
                s2: s1lo..s1hi,
            });
        }
        let (s2lo, s2hi) = match second {
            None => (0, nsyl),
            Some(unit) => self.v4_syl_span(unit.text, unit.abbrev)?,
        };
        Some(ScanCoords {
            len,
            nsyl,
            base,
            s1: s1lo..s1hi,
            s2: s2lo..s2hi,
        })
    }

    fn v4_scan(&self, len: usize, first: Unit<'_>, second: Option<Unit<'_>>) -> Buckets {
        let Some(scan) = self.v4_scan_coords(len, first, second) else {
            return Buckets::None;
        };
        let ScanCoords {
            len,
            nsyl: s,
            base,
            s1,
            s2,
        } = scan;
        if len == 1 {
            // 单字桶按约定把次音节记成首音节本身。
            let lo = base + s1.start * s + s1.start;
            let hi = base + (s1.end - 1) * s + (s1.end - 1) + 1;
            return self.v4_cell_filter(lo, hi, s, 0..0, 0..0, true);
        }
        if s2.start == 0 && s2.end == s {
            return self.v4_cell_span(base + s1.start * s, base + s1.end * s);
        }
        if s1.len() == 1 {
            let b = base + s1.start * s;
            return self.v4_cell_span(b + s2.start, b + s2.end);
        }
        let lo = base + s1.start * s + s2.start;
        let hi = base + (s1.end - 1) * s + (s2.end - 1) + 1;
        self.v4_cell_filter(lo, hi, s, s1, s2, false)
    }

    /// 只问「第一个桶是哪个」，供建图剪枝用；与 [`Self::v4_scan`] 同一套坐标，
    /// 但不收集 `Vec`、不做逐项二分。
    fn v4_scan_first(
        &self,
        len: usize,
        first: Unit<'_>,
        second: Option<Unit<'_>>,
    ) -> Option<usize> {
        let scan = self.v4_scan_coords(len, first, second)?;
        let ScanCoords {
            len,
            nsyl: s,
            base,
            s1,
            s2,
        } = scan;
        if len == 1 {
            let lo = base + s1.start * s + s1.start;
            let hi = base + (s1.end - 1) * s + (s1.end - 1) + 1;
            return self.v4_cell_first(lo, hi, s, 0..0, 0..0, true);
        }
        if s2.start == 0 && s2.end == s {
            let lo = base + s1.start * s;
            let hi = base + s1.end * s;
            let cells = &self.v4().cells;
            let a = cells.partition_point(|&c| (c as usize) < lo);
            return (a < cells.len() && (cells[a] as usize) < hi).then_some(a);
        }
        if s1.len() == 1 {
            let b = base + s1.start * s;
            return self.v4_cell_first(b + s2.start, b + s2.end, s, s1, s2, false);
        }
        let lo = base + s1.start * s + s2.start;
        let hi = base + (s1.end - 1) * s + (s2.end - 1) + 1;
        self.v4_cell_first(lo, hi, s, s1, s2, false)
    }

    fn v4_at(&self, bucket: usize, i: usize) -> Word<'_> {
        let v4 = self.v4();
        let bytes: &[u8] = &self.backing;
        let len = self.v4_bucket_len(bucket);
        let stride = v4.stride.saturating_mul(len);
        let start = v4.starts.get(bucket).copied().map_or(0, |s| s as usize);
        let base = v4.base.get(bucket).copied().map_or(0, |b| b as usize);
        let index = i.saturating_sub(start);
        let at = index
            .checked_mul(stride)
            .and_then(|off| base.checked_add(off))
            .and_then(|off| self.words.start.checked_add(off));
        let slot = at
            .and_then(|at| at.checked_add(stride).map(|end| (at, end)))
            .and_then(|(at, end)| bytes.get(at..end))
            .unwrap_or(&[]);
        let word = if slot.first() == Some(&V4_WIDE) {
            let off = slot
                .get(1..3)
                .map(|pair| usize::from(pair[0]) | (usize::from(pair[1]) << 8))
                .unwrap_or(usize::MAX);
            let rest = v4
                .wide
                .start
                .checked_add(off)
                .and_then(|at| bytes.get(at..v4.wide.end))
                .unwrap_or(&[]);
            let n = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            std::str::from_utf8(&rest[..n]).unwrap_or("")
        } else {
            std::str::from_utf8(slot).unwrap_or("")
        };
        let code = self
            .recs
            .start
            .checked_add(i)
            .and_then(|at| bytes.get(at))
            .copied()
            .unwrap_or(0);
        Word {
            word,
            freq: v4.freq.get(code as usize).copied().unwrap_or(1),
        }
    }

    /// 已知桶时的取词：PYD4 靠「桶基址 + 桶内序号」推算偏移，不读偏移字段。
    fn at_in(&self, bucket: usize, i: usize) -> Word<'_> {
        self.v4_at(bucket, i)
    }

    /// 一个桶里的 `(记录号, 词)`。桶内顺序就是文件顺序，调用方不必再推记录号。
    fn bucket_entries<'a>(&'a self, bucket: usize) -> impl Iterator<Item = (usize, Word<'a>)> + 'a {
        let start = self.bucket_start(bucket);
        let end = self.bucket_end(bucket);
        (start..end).map(move |i| (i, self.at_in(bucket, i)))
    }

    fn exception_bit(&self, i: usize) -> bool {
        bit_set(&self.backing, &self.bits, i)
    }

    /// 第 `i` 条记录是第几个例外(位图 rank)。
    ///
    /// 块前缀和已经省掉整块，块内用 `u64::count_ones()` 一次数 64 位；
    /// 老实现逐位循环，最坏每条记录 511 次。
    fn exception_rank(&self, i: usize) -> usize {
        let block = i / RANK_BLOCK;
        let mut rank = self.rank_blocks.get(block).copied().unwrap_or(0) as usize;
        let limit = self.bits.len().saturating_mul(8);
        let start = (block * RANK_BLOCK).min(limit);
        let end = i.min(limit);
        if start < end {
            rank += popcount_range(&self.backing[self.bits.clone()], start, end);
        }
        rank
    }

    /// 第 `i` 条记录的例外尾音;没有例外时是规范首选音拼出来的默认尾音。
    fn exception_tail(&self, i: usize) -> &str {
        if self.tail_count == 0 {
            return "";
        }
        let rank = self.exception_rank(i);
        if rank >= self.tail_count {
            return "";
        }
        let at = self.offsets.start + rank * 4;
        let Some(raw) = self.backing.get(at..at + 4) else {
            return "";
        };
        let off = u32::from_le_bytes(raw.try_into().expect("4 字节")) as usize;
        let Some(start) = self.tails.start.checked_add(off) else {
            return "";
        };
        let Some(rest) = self.backing.get(start..self.tails.end) else {
            return "";
        };
        let len = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        std::str::from_utf8(&rest[..len]).unwrap_or("")
    }

    /// 建库时这个字的默认读音。
    fn default_reading(&self, c: char) -> Option<&str> {
        let at = self
            .default_index
            .binary_search_by_key(&c, |&(ch, _)| ch)
            .ok()?;
        let start = self.default_index[at].1 as usize;
        let rest = self.backing.get(start..self.defaults.end)?;
        let len = rest.iter().position(|&b| b == 0)?;
        std::str::from_utf8(&rest[..len]).ok()
    }

    /// 例外尾音串(多条用 `;` 分隔)是否有一组逐音节对得上。
    fn tail_matches(tail: &str, units: &[Unit<'_>], skip: usize) -> bool {
        tail.split(';').any(|one| {
            let mut parts = one.split('\'');
            units.iter().skip(skip).all(|unit| {
                parts.next().is_some_and(|syllable| {
                    if unit.abbrev {
                        syllable.starts_with(unit.text)
                    } else {
                        syllable == unit.text
                    }
                })
            }) && parts.next().is_none()
        })
    }

    /// 这条记录能否读出 `units`,并同时给出逐字命中的读音。
    /// 桶名担保前两字;尾音按词级例外或默认音精确核对,只做一遍。
    fn match_record<'a>(
        &'a self,
        i: usize,
        word: &str,
        units: &[Unit<'_>],
        first: &'a str,
        second: &'a str,
    ) -> Option<[&'a str; MAX_SYL]> {
        let mut syllables = [""; MAX_SYL];
        syllables[0] = first;
        if units.len() > 1 {
            syllables[1] = second;
        }
        if units.len() <= 2 {
            return Some(syllables);
        }
        if self.exception_bit(i) {
            let one = self
                .exception_tail(i)
                .split(';')
                .find(|one| Self::tail_matches(one, units, 2))?;
            for (at, syllable) in one.split('\'').enumerate() {
                if at + 2 < MAX_SYL {
                    syllables[at + 2] = syllable;
                }
            }
            return Some(syllables);
        }
        let mut chars = word.chars();
        chars.next()?;
        chars.next()?;
        let mut rest = units.iter().skip(2);
        for (at, c) in chars.enumerate() {
            let unit = rest.next()?;
            let primary = self.default_reading(c)?;
            let ok = if unit.abbrev {
                primary.starts_with(unit.text)
            } else {
                primary == unit.text
            };
            if !ok {
                return None;
            }
            if at + 2 < MAX_SYL {
                syllables[at + 2] = primary;
            }
        }
        if rest.next().is_some() {
            return None;
        }
        Some(syllables)
    }

    /// 桶名的两段读音(第一个字、第二个字);单字桶第二段为空。
    fn bucket_names(&self, bucket: usize) -> Option<(&str, &str)> {
        let cell = self.v4_bucket_cell(bucket);
        let s = self.v4().nsyl;
        if s == 0 {
            return None;
        }
        let len = self.v4_bucket_len(bucket);
        let s2 = cell % s;
        let s1 = (cell / s) % s;
        let first = self.v4_syl(s1);
        let second = if len <= 1 { "" } else { self.v4_syl(s2) };
        Some((first, second))
    }

    /// 原始字节。PYD3 不存完整读音键,重新按词条打包会丢掉桶名里的读音,
    /// 所以写盘/转存必须原样复制。
    pub fn to_vec(&self) -> Vec<u8> {
        self.backing.to_vec()
    }

    fn bucket_start(&self, i: usize) -> usize {
        self.v4
            .starts
            .get(i)
            .copied()
            .map_or(self.records, |v| v as usize)
    }

    fn bucket_end(&self, i: usize) -> usize {
        self.v4
            .starts
            .get(i + 1)
            .copied()
            .map_or(self.records, |v| v as usize)
    }

    /// 不同词形数。
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// 词频总和,每个词形算一次(多音字重复登记不重复计)。
    pub fn total_weight(&self) -> u64 {
        self.total
    }

    /// 遍历不同词形(校验、导出用)。顺序按记录,重复词形只出一次。
    ///
    /// 按桶走而不是 `0..records` 逐条 `at(i)`:记录本来就按桶连续存放,
    /// 省掉每条记录一次桶号二分。
    pub fn iter(&self) -> impl Iterator<Item = Word<'_>> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.count);
        let mut bucket = 0usize;
        let mut index = self.bucket_start(0);
        std::iter::from_fn(move || {
            loop {
                if index >= self.bucket_end(bucket) {
                    bucket += 1;
                    if bucket >= self.bucket_count {
                        return None;
                    }
                    index = self.bucket_start(bucket);
                    continue;
                }
                let entry = self.at_in(bucket, index);
                index += 1;
                if seen.insert(entry.word) {
                    return Some(entry);
                }
            }
        })
    }

    /// 从桶名和保留的尾音还原读音键，只为指定词形生成字符串。
    pub fn reading_keys_for(&self, words: &HashSet<&str>) -> HashMap<&str, String> {
        let mut found = HashMap::<&str, (u64, String)>::new();
        for bucket in 0..self.bucket_count {
            let Some((first, second)) = self.bucket_names(bucket) else {
                continue;
            };
            for (index, entry) in self.bucket_entries(bucket) {
                if !words.contains(entry.word)
                    || found
                        .get(entry.word)
                        .is_some_and(|(freq, _)| *freq >= entry.freq)
                {
                    continue;
                }
                let mut key = first.to_string();
                if !second.is_empty() {
                    key.push('\'');
                    key.push_str(second);
                }
                if self.exception_bit(index) {
                    let Some(tail) = self.exception_tail(index).split(';').next() else {
                        continue;
                    };
                    key.push('\'');
                    key.push_str(tail);
                } else {
                    for ch in entry.word.chars().skip(2) {
                        let Some(reading) = self.default_reading(ch) else {
                            break;
                        };
                        key.push('\'');
                        key.push_str(reading);
                    }
                }
                if key.split('\'').count() == entry.word.chars().count()
                    && key.split('\'').all(crate::syllables::is_syllable)
                {
                    found.insert(entry.word, (entry.freq, key));
                }
            }
        }
        found
            .into_iter()
            .map(|(word, (_, key))| (word, key))
            .collect()
    }

    /// 第一个能装下这串单元前两个字的桶号(只判断存在,不收集)。
    ///
    /// 与 [`Self::bucket_scan`] 同一套坐标,但命中即返回,且不为此分配 `Vec`:
    /// 建图剪枝只问「还有没有更长的词」,老实现为了拿 `.next()` 先把整段桶
    /// 收进 `Vec`,是纯开销。
    fn first_bucket(&self, len: usize, first: Unit<'_>, second: Option<Unit<'_>>) -> Option<usize> {
        self.v4_scan_first(len, first, second)
    }

    /// 能装下这串单元前两个词的桶号(按桶名区间扫描,不展开简拼)。
    ///
    /// 桶名布局是「词长字节 + 首读音 + 0x01 + 次读音」,按字节有序,所以
    /// 「首读音以某前缀开头」的桶在表里是连续的:一次二分加一次线扫就够。
    /// 全拼单元没有前缀歧义,直接一次精确定位,不必扫区间。
    ///
    /// 返回结构而不是 `Vec`:精确键查询是绝大多数,老实现为此每次都分配一个
    /// 单元素 `Vec`,在每键数百次调用的热路径上是纯开销。
    fn bucket_scan(&self, len: usize, first: Unit<'_>, second: Option<Unit<'_>>) -> Buckets {
        self.v4_scan(len, first, second)
    }

    /// 只统计 [`Self::lookup`] 会扫过的记录,不构造匹配。
    ///
    /// 诊断专用:桶选择与 [`Self::lookup`] 完全同源,因此 `scanned` 就是那次查询
    /// 会逐条复核的记录数。查询本身没有结果上限,所以 `cap` 恒为 0、`cap_hit` 恒为
    /// 假;这两个字段留着,是为了让事件里的完整性判断与老格式的访问上限同形。
    pub fn scan_stats(&self, units: &[Unit<'_>]) -> ScanStats {
        if units.is_empty() || units.len() > MAX_SYL {
            return ScanStats::default();
        }
        let buckets = self.bucket_scan(units.len(), units[0], units.get(1).copied());
        let mut scanned = 0u64;
        for bucket in buckets.iter() {
            scanned += self
                .bucket_end(bucket)
                .saturating_sub(self.bucket_start(bucket)) as u64;
        }
        ScanStats {
            scanned: u32::try_from(scanned).unwrap_or(u32::MAX),
            cap: 0,
            cap_hit: false,
        }
    }

    /// 一串单元能读成哪些词,按词频降序。
    ///
    /// 桶按**词自己的读音键**建(`阿嬷` 建在 `a|ma`,不是规范读音的 `a|mo`),
    /// 所以一次桶扫描就能覆盖全部词条,不需要逐字展开的第二条路径。
    ///
    /// 逐字读音只在桶内做**复核**:同一个桶里的词未必都读得出这串单元,
    /// 少数还会经多个桶命中(多音字的词),靠 `match_record`(私有) 收口。
    pub fn lookup(&self, units: &[Unit<'_>]) -> Vec<Match<'_>> {
        if units.is_empty() || units.len() > MAX_SYL {
            return Vec::new();
        }
        let probe_on = crate::probe_on();
        let probe_start = if probe_on {
            Some(std::time::Instant::now())
        } else {
            None
        };
        // 简拼标志对一次查询是常量,别在逐记录循环里重算。
        let abbrev = units.iter().any(|u| u.abbrev);
        if probe_on {
            let mut sig = (units.len() as u64) << 40;
            for (at, u) in units.iter().enumerate() {
                let mask = u64::from(u.abbrev) << 39;
                sig ^= mask.rotate_left(at as u32 * 5);
                for b in u.text.as_bytes() {
                    sig = sig.rotate_left(7) ^ u64::from(*b);
                }
                sig = sig.wrapping_mul(0x9E3779B97F4A7C15);
            }
            probe::note(sig, abbrev);
        }
        let bin = ext_stats::bin(units.len());
        let clock = if probe_on {
            ext_stats::LK_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(std::time::Instant::now())
        } else {
            None
        };
        let mut out = Vec::new();
        // 诊断:`perf-metrics` 下按桶记录数在局部累加,退出前汇总一次。
        #[cfg_attr(not(feature = "perf-metrics"), allow(unused_mut))]
        let mut scanned = 0u64;
        let second = units.get(1).copied();
        let buckets = self.bucket_scan(units.len(), units[0], second);
        if let Buckets::One(bucket) = buckets {
            // 精确键查询:桶内的词按定义词长等于单元数、前两字读音也对得上,
            // 一条记录只属于一个桶,所以**不会重复**;码值等频时文件里的词形
            // 顺序可能逆序，仍交给 `finish_matches` 做一次 O(n) 收口。
            #[cfg(feature = "perf-metrics")]
            {
                scanned += (self.bucket_end(bucket) - self.bucket_start(bucket)) as u64;
            }
            if probe_on {
                use std::sync::atomic::Ordering::Relaxed;
                ext_stats::LK_BUCKETS.fetch_add(1, Relaxed);
                ext_stats::LK_RECORDS.fetch_add(
                    (self.bucket_end(bucket) - self.bucket_start(bucket)) as u64,
                    Relaxed,
                );
                ext_stats::LK_REC_BIN[bin].fetch_add(
                    (self.bucket_end(bucket) - self.bucket_start(bucket)) as u64,
                    Relaxed,
                );
            }
            if let Some((first, second)) = self.bucket_names(bucket) {
                for (i, entry) in self.bucket_entries(bucket) {
                    let Some(syllables) = self.match_record(i, entry.word, units, first, second)
                    else {
                        continue;
                    };
                    out.push(Match {
                        word: entry.word,
                        freq: entry.freq,
                        syllables,
                        syllable_count: units.len(),
                        abbreviated: abbrev,
                    });
                }
            }
            if let Some(clock) = clock {
                ext_stats::LK_NS[bin].fetch_add(
                    clock.elapsed().as_nanos() as u64,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            if let Some(started) = probe_start {
                probe::add_nanos(started.elapsed().as_nanos() as u64, abbrev);
            }
            ext_stats::lookup_records(units.len(), scanned);
            return finish_matches(out, units, false);
        }
        for bucket in buckets.iter() {
            #[cfg(feature = "perf-metrics")]
            {
                scanned += (self.bucket_end(bucket) - self.bucket_start(bucket)) as u64;
            }
            if probe_on {
                use std::sync::atomic::Ordering::Relaxed;
                ext_stats::LK_BUCKETS.fetch_add(1, Relaxed);
                ext_stats::LK_RECORDS.fetch_add(
                    (self.bucket_end(bucket) - self.bucket_start(bucket)) as u64,
                    Relaxed,
                );
                ext_stats::LK_REC_BIN[bin].fetch_add(
                    (self.bucket_end(bucket) - self.bucket_start(bucket)) as u64,
                    Relaxed,
                );
            }
        }
        let out = finish_matches(self.merge_buckets(&buckets, units, abbrev), units, true);
        if let Some(clock) = clock {
            ext_stats::LK_NS[bin].fetch_add(
                clock.elapsed().as_nanos() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        if let Some(started) = probe_start {
            probe::add_nanos(started.elapsed().as_nanos() as u64, abbrev);
        }
        ext_stats::lookup_records(units.len(), scanned);
        out
    }

    /// 多桶查询的 k 路归并。
    ///
    /// 桶内按码值降序，解码后等频的词可能让同一个词隔着别的词出现，所以这里只负责
    /// 把各桶按码值挑出来，顺序和去重统一交给 [`finish_matches`]。
    /// 单桶查询不走堆，直接在调用处收口。
    fn merge_buckets<'a>(
        &'a self,
        buckets: &Buckets,
        units: &[Unit<'_>],
        abbrev: bool,
    ) -> Vec<Match<'a>> {
        let mut sources: Vec<BucketSource<'a>> = Vec::with_capacity(buckets.count());
        for bucket in buckets.iter() {
            let Some((first, second)) = self.bucket_names(bucket) else {
                continue;
            };
            let mut source = BucketSource {
                dict: self,
                bucket,
                cur: self.bucket_start(bucket),
                end: self.bucket_end(bucket),
                first,
                second,
                head: None,
            };
            source.advance(units, abbrev);
            if source.head.is_some() {
                sources.push(source);
            }
        }
        let mut out: Vec<Match<'a>> = Vec::new();
        let mut heap: std::collections::BinaryHeap<HeapHead<'a>> = sources
            .iter()
            .enumerate()
            .filter_map(|(source, s)| {
                s.head.as_ref().map(|h| HeapHead {
                    freq: h.freq,
                    word: h.word,
                    source,
                })
            })
            .collect();
        while let Some(next) = heap.pop() {
            let src = &mut sources[next.source];
            let taken = src.head.take().unwrap();
            src.advance(units, abbrev);
            if let Some(head) = &src.head {
                heap.push(HeapHead {
                    freq: head.freq,
                    word: head.word,
                    source: next.source,
                });
            }
            // 不在这里做相邻去重：桶内按码值排，解码后等频的词可能让同一个词
            // 隔着别的词出现；统一交给 `finish_matches` 排序后用词形集合收口。
            out.push(taken);
        }
        out
    }

    /// 读音键 → 全拼单元(`ni'hao`)。
    pub fn lookup_key(&self, key: &str) -> Vec<Match<'_>> {
        let units: Vec<Unit<'_>> = key
            .split('\'')
            .filter(|part| !part.is_empty())
            .map(Unit::full)
            .collect();
        if units.is_empty() {
            return Vec::new();
        }
        self.lookup(&units)
    }

    /// 简拼签名(`nh`)→ 每字母一个缩写单元。
    pub fn lookup_sig(&self, sig: &str, max_visits: usize) -> Vec<Match<'_>> {
        let mut out = self.lookup(&sig_units(sig));
        out.truncate(max_visits);
        out
    }

    /// 词以这串音节开头(不要求等长),最多 `max_visits` 条。
    ///
    /// 桶名第二段是规范读音,读音不同也进同一个桶,所以这里只按第一段筛桶,
    /// 再逐字核对前缀。
    pub fn lookup_prefix(&self, prefix: &str, max_visits: usize) -> Vec<Match<'_>> {
        if max_visits == 0 {
            return Vec::new();
        }
        let want: Vec<&str> = prefix.split('\'').filter(|part| !part.is_empty()).collect();
        if want.is_empty() || want.len() > MAX_SYL {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        'lengths: for len in want.len()..=MAX_SYL {
            let buckets = self.v4_scan(len, Unit::full(want[0]), None);
            for bucket in buckets.iter() {
                for (_, entry) in self.bucket_entries(bucket) {
                    // 上限必须在最内层检查：一个桶可能一次命中几十条，
                    // 放到桶外就会返回超过 `max_visits` 的结果。
                    if out.len() >= max_visits {
                        break 'lengths;
                    }
                    let word_len = entry.word.chars().count();
                    if word_len < want.len() || word_len > MAX_SYL || !seen.insert(entry.word) {
                        continue;
                    }
                    let mut chars = entry.word.chars();
                    let hit = want.iter().all(|syllable| {
                        chars
                            .next()
                            .is_some_and(|c| readings::readings(c).contains(syllable))
                    });
                    if hit {
                        let mut syllables = [""; MAX_SYL];
                        for (at, c) in entry.word.chars().enumerate() {
                            syllables[at] = readings::readings(c).first().copied().unwrap_or("");
                        }
                        out.push(Match {
                            word: entry.word,
                            freq: entry.freq,
                            syllables,
                            syllable_count: word_len,
                            abbreviated: false,
                        });
                    }
                }
            }
        }
        out
    }

    /// 是否存在以这串单元开头、且更长的词(建图剪枝用)。
    pub fn has_key_prefix(&self, prefix: &str) -> bool {
        let units: Vec<Unit<'_>> = prefix
            .split('\'')
            .filter(|part| !part.is_empty())
            .map(Unit::full)
            .collect();
        self.has_extension(&units)
    }

    /// 是否存在签名以这串字母开头的更长词。
    pub fn has_sig_prefix(&self, prefix: &str) -> bool {
        self.has_extension(&sig_units(prefix))
    }

    /// 是否存在以这串单元开头、且更长的词(建图剪枝用)。
    ///
    /// 与老格式的 `has_key_prefix("{key}'")` 同义:用户已经打完这串音节,
    /// 词典里还有没有能接着往下打的词。判断「这个词本身是不是词典词」不是它的职责
    /// ——那由 [`Self::lookup`] 回答。两件事弄反会让整句建图失去剪枝,节点预算被
    /// 无意义的长路径吃光。
    ///
    /// 桶名以「词长」开头、两个读音以 0x01 分隔,所以逐个更长的词长找:只要存在某个
    /// 更长的桶,其首读音满足首单元、次读音满足次单元即可。这里不展开简拼,
    /// 而是扫首读音那一段区间。
    pub fn has_extension(&self, units: &[Unit<'_>]) -> bool {
        let probe = crate::probe_on();
        if probe {
            ext_stats::CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let (found, scanned) = self.scan_extension(units, probe);
        ext_stats::extension_records(units.len(), scanned);
        found
    }

    /// [`Self::has_extension`] 的实际扫描:返回结果,以及扫过的记录数(诊断用)。
    ///
    /// 记录数在局部累加,每次查询只在 `has_extension` 里汇总一次。
    fn scan_extension(&self, units: &[Unit<'_>], probe: bool) -> (bool, u64) {
        #[cfg_attr(not(feature = "perf-metrics"), allow(unused_mut))]
        let mut scanned = 0u64;
        let len = units.len();
        if len == 0 || len >= MAX_SYL {
            return (false, scanned);
        }
        let second = units.get(1).copied();
        // 桶名是「词长 + 首读音 + 0x01 + 次读音」,它担保桶内每个词的**前两个字**
        // 都读得出前两个单元。所以单/双单元查询不必看记录:更长的桶里有词就有扩展。
        // 老实现每条记录都从头逐字核对,单单元查询也要扫 7 个词长的全部记录;
        // 实测这是 PYD3 在引擎里比 PYD2 慢的主因(每键 146 次调用、约 0.6 ms)。
        let skip = bucket_verified(units);
        for longer in (len + 1)..=MAX_SYL {
            if skip >= len {
                // 桶名已担保整串前缀(len ≤ 2):这个长度上有任何非空桶就是扩展,
                // 命中一个就走,不必扫记录、也不必看其余桶。
                if let Some(bucket) = self.first_bucket(longer, units[0], second)
                    && self.bucket_start(bucket) < self.bucket_end(bucket)
                {
                    if probe {
                        use std::sync::atomic::Ordering::Relaxed;
                        ext_stats::SCANS.fetch_add(1, Relaxed);
                    }
                    return (true, scanned);
                }
                continue;
            }
            // len ≥ 3:第三个字往后桶名不再担保,得逐条核对。
            let buckets = self.bucket_scan(longer, units[0], second);
            if probe {
                use std::sync::atomic::Ordering::Relaxed;
                ext_stats::SCANS.fetch_add(buckets.count() as u64, Relaxed);
                if buckets.count() == 0 {
                    ext_stats::EMPTY_SCAN.fetch_add(1, Relaxed);
                }
            }
            for bucket in buckets.iter() {
                // 桶按词长分段,桶名第一个字节就是词长。跨词长误配在这里挡掉,
                // 扫桶内记录时只剩「词长等于 longer」这一种可能。
                for (_, entry) in self.bucket_entries(bucket) {
                    #[cfg(feature = "perf-metrics")]
                    {
                        scanned += 1;
                    }
                    if probe {
                        ext_stats::RECORDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    if self.prefix_from(entry.word, units, skip) {
                        return (true, scanned);
                    }
                }
            }
        }
        (false, scanned)
    }

    /// 词的前 `units.len()` 个字能否读出这串单元(不要求词等长)。
    /// 跳过前 `skip` 个字(已由桶名担保)。
    fn prefix_from(&self, word: &str, units: &[Unit<'_>], skip: usize) -> bool {
        let mut chars = word.chars();
        let mut units = units.iter();
        for _ in 0..skip {
            if chars.next().is_none() || units.next().is_none() {
                return false;
            }
        }
        units.all(|unit| chars.next().is_some_and(|c| unit.fits(c).is_some()))
    }

    /// 物化成二进制。
    ///
    /// `words` 是 `(词, 词频, 读音键)` 的列表,**同一个词可以有多条**——多音词
    /// (`哀乐 ai'le` / `ai'yue`)的每个读音各算一条记录,它们共享词池里的一份词形。
    /// 桶按 `(词长, 前两个读音)` 建,所以每条记录只进一个桶,桶内不重复。
    /// 物化成 PYD4 二进制。
    ///
    /// `words` 是 `(词, 词频, 读音键)` 的列表,**同一个词可以有多条**——多音词
    /// 每个读音各算一条记录,它们共享词池里的一份词形。桶按 `(词长, 前两个读音)` 建,
    /// 所以每条记录只进一个桶,桶内不重复。
    ///
    /// 布局与 `dict/scripts/experiments/pyd4_encode.py` 逐字节一致:
    ///
    /// ```text
    /// 头 64 字节  魔数 8 | 词形数 u32 | 词频总和 u64 | 记录数 u32 | 音节数 u32 | 词长数 u32
    ///            | 桶数 u32 | 例外数 u32 | 尾音池长 u32 | 默认表长 u32
    ///            | 词频上限 u32 | 词池长 u32 | 宽字池长 u32 | 定长 u8 | 词频位宽 u8 | 填充 u16
    /// 音节表    每个音节 UTF-8 + NUL,按字节升序
    /// 词长表    每桶一种词长,升序,每项 1 字节
    /// 桶位图    (词长数 × 音节数 × 音节数) 位,桶存在则置位
    /// 桶长度    每桶 u16,记录数
    /// 记录      每记录 1 字节词频码(8 位对数分档)
    /// 词池      定长 `3 × 词长` 字节/记录,不存偏移、不存 NUL
    /// 宽字池    非 3 字节字(扩展 B 区)的正文,UTF-8 + NUL;词池里用 0xFF + u16 偏移引用
    /// 例外位图  每记录 1 位
    /// 例外偏移  每条例外记录一个 u32,指向尾音池
    /// 尾音池    真实尾音,音节用 `'`、多条用 `;`,NUL 结尾
    /// 默认表    每字 u32 码点 + 默认读音 + NUL
    /// ```
    pub fn pack(words: &[(String, u64, String)]) -> Vec<u8> {
        Self::try_pack(words).unwrap_or_else(|why| panic!("PYD4 打包失败:{why}"))
    }

    /// 和 [`Self::pack`] 相同，但把 16 位偏移、桶数等上限检查成 `Err`，
    /// 不再静默截断。导入用户词典与测试走这条。
    pub fn try_pack(words: &[(String, u64, String)]) -> Result<Vec<u8>, PackError> {
        const STRIDE: usize = 3;
        const HEAD4: usize = 64;
        // `lue`/`nue` 是 `lve`/`nve` 的输入别名。桶名、默认音、例外尾音都按
        // 规范形写，查 `lve`/`nve` 才能找到用别名键建的词条。
        let keys: Vec<Cow<'_, str>> = words.iter().map(|(_, _, key)| canonical_key(key)).collect();
        let mut seen_word: HashMap<&str, u64> = HashMap::new();
        for (word, freq, _) in words {
            let slot = seen_word.entry(word.as_str()).or_insert(0);
            *slot = (*slot).max(*freq);
        }
        // 每个字的默认读音:该字在全部词键里出现次数最多的音节。
        // 例外只记「词键尾音不等于这组默认音」的少数词。
        let mut counts: HashMap<char, HashMap<&str, u32>> = HashMap::new();
        for (i, (word, _, _)) in words.iter().enumerate() {
            for (c, syllable) in word.chars().zip(keys[i].split('\'')) {
                *counts.entry(c).or_default().entry(syllable).or_default() += 1;
            }
        }
        let default: HashMap<char, &str> = counts
            .into_iter()
            .map(|(c, seen)| {
                // 平票取字典序**最大**的音节,与 `scripts/pyd3.py` 的
                // `max(seen.items(), key=lambda kv: (kv[1], kv[0]))` 一致。
                // 反过来取最小会让「说」的默认变成 shuo,「不亦说乎」白白多出
                // 一条例外记录 —— 两份编码器就在这一点上分叉。
                let best = seen
                    .into_iter()
                    .max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)))
                    .map(|(s, _)| s)
                    .unwrap_or("");
                (c, best)
            })
            .collect();

        let mut buckets: HashMap<String, Vec<usize>> = HashMap::new();
        let mut stored: HashSet<&str> = HashSet::new();
        for (i, (word, _, _)) in words.iter().enumerate() {
            let Some(bucket) = bucket_name_of(word, keys[i].as_ref()) else {
                continue;
            };
            stored.insert(word.as_str());
            buckets.entry(bucket).or_default().push(i);
        }
        let count = stored.len();
        // 与 PYD2 的 total_weight 同口径:按记录求和,不是按词形去重。
        let total = words.iter().try_fold(0u64, |sum, (_, freq, _)| {
            sum.checked_add((*freq).max(1))
                .ok_or(PackError::TotalOverflow(sum))
        })?;

        // ---- 桶位图的两条坐标轴:音节表与词长表 ----
        /// 桶名 → (词长, 首读音, 次读音)。单字桶没有第二段,次读音回落到首读音。
        fn split(bucket: &str) -> (u8, &str, &str) {
            let len = bucket.as_bytes()[0];
            let body = &bucket[1..];
            match body.split_once('\u{1}') {
                Some((first, second)) => (len, first, second),
                None => (len, body, body),
            }
        }
        let mut names: Vec<String> = buckets.keys().cloned().collect();
        // 音节用自己的 String 存:下一步要排序 `names`,不能让音节借着它的生命周期。
        let mut syllables: Vec<String> = Vec::new();
        for name in &names {
            let (_, first, second) = split(name);
            syllables.push(first.to_string());
            syllables.push(second.to_string());
        }
        syllables.sort_unstable();
        syllables.dedup();
        let sid: HashMap<&str, usize> = syllables
            .iter()
            .enumerate()
            .map(|(i, syllable)| (syllable.as_str(), i))
            .collect();
        let nsyl = syllables.len();
        let mut lens: Vec<u8> = names.iter().map(|name| split(name).0).collect();
        lens.sort_unstable();
        lens.dedup();
        let lid: HashMap<u8, usize> = lens.iter().enumerate().map(|(i, l)| (*l, i)).collect();
        if names.len() > usize::from(u16::MAX) {
            return Err(PackError::TooManyBuckets(names.len()));
        }
        let cells = lens
            .len()
            .checked_mul(nsyl)
            .and_then(|v| v.checked_mul(nsyl))
            .ok_or(PackError::SectionTooLarge("桶位图"))?;
        if cells as u64 > u64::from(u32::MAX) + 1 {
            return Err(PackError::SectionTooLarge("桶位图"));
        }
        // 桶序 = 位图坐标升序,读取端靠这条从位图还原桶。
        names.sort_by_key(|name| {
            let (len, first, second) = split(name);
            lid[&len] * nsyl * nsyl + sid[first] * nsyl + sid[second]
        });

        // ---- 词频:8 位对数分档。0 是 1,255 是词典里的最大词频 ----
        const FREQ_BITS: u8 = 8;
        let freq_max = words
            .iter()
            .filter(|(word, _, _)| stored.contains(word.as_str()))
            .map(|(word, _, _)| seen_word[word.as_str()])
            .max()
            .unwrap_or(2)
            .max(2);
        if freq_max > u64::from(u32::MAX) {
            return Err(PackError::SectionTooLarge("词频上限"));
        }
        let hi = (freq_max as f64).log2().max(1.0);
        let steps = ((1u32 << FREQ_BITS) - 1) as f64;
        let code = |freq: u64| -> u8 {
            if freq <= 1 {
                return 0;
            }
            (((freq as f64).log2() / hi) * steps)
                // Python `round()` 是 ties-to-even;词频码必须和 Python 编码器
                // 逐字节一致，不能改用 ties-away-from-zero 的 `round()`。
                .round_ties_even()
                .clamp(0.0, steps) as u8
        };

        let mut bitmap = vec![0u8; cells.div_ceil(8)];
        let mut sizes: Vec<u16> = Vec::with_capacity(names.len());
        let mut records: Vec<u8> = Vec::new();
        let mut pool: Vec<u8> = Vec::new();
        let mut wide: Vec<u8> = Vec::new();
        let mut wide_at: HashMap<&str, u32> = HashMap::new();
        let mut bits: Vec<bool> = Vec::new();
        let mut exc_offsets: Vec<u8> = Vec::new();
        let mut tails: Vec<u8> = Vec::new();
        let mut tail_at: HashMap<String, u32> = HashMap::new();
        let mut tail_count = 0usize;
        for name in &names {
            let (len, first, second) = split(name);
            let cell = lid[&len] * nsyl * nsyl + sid[first] * nsyl + sid[second];
            bitmap[cell / 8] |= 1 << (cell % 8);
            let idx_of = &buckets[name.as_str()];
            let mut idx = idx_of.clone();
            idx.sort_by(|&a, &b| {
                let (wa, wb) = (words[a].0.as_str(), words[b].0.as_str());
                // 按词形最大值排序:多音词在某个桶里的原始词频可能很低,
                // 但显示的是全词最大词频,顺序必须按显示值来。
                seen_word[wb].cmp(&seen_word[wa]).then(wa.cmp(wb))
            });
            // 同一个词形的多条读音可能落进同一个桶(三字以上、只有后两个字
            // 读音不同)。桶里按词形只留一条,词频取全词最大值,否则查询会
            // 返回重复候选,体积也被重复记录撑大。
            let mut rows: Vec<(&str, u64, Vec<String>, bool)> = Vec::new();
            let mut emitted: HashSet<&str> = HashSet::new();
            for i in idx {
                let word = words[i].0.as_str();
                if !emitted.insert(word) {
                    continue;
                }
                // 这个词在这个桶里所有真实尾音;例外记录存全部真实尾音,
                // 这样「不得了 le/liao」这种同桶双尾音两个都能查到。
                let mut tail_set: Vec<String> = Vec::new();
                let mut exception = false;
                for j in idx_of.iter().copied() {
                    if words[j].0 != word {
                        continue;
                    }
                    let chars: Vec<char> = word.chars().collect();
                    let parts: Vec<&str> = keys[j].split('\'').collect();
                    if chars.len() <= 2 || parts.len() != chars.len() {
                        continue;
                    }
                    let default_tail: Vec<&str> = chars[2..]
                        .iter()
                        .map(|c| default.get(c).copied().unwrap_or(""))
                        .collect();
                    let tail = parts[2..].join("'");
                    exception |= parts[2..] != default_tail[..];
                    tail_set.push(tail);
                }
                tail_set.sort();
                tail_set.dedup();
                rows.push((word, seen_word[word], tail_set, exception));
            }
            // 桶内顺序按**量化后**的词频排,读取端只认文件里的码值。
            // 码值解码后可能相等;查询出口会再按解码词频、词形收口。
            if rows.len() > usize::from(u16::MAX) {
                return Err(PackError::BucketTooLarge {
                    bucket: sizes.len(),
                    rows: rows.len(),
                });
            }
            rows.sort_by(|a, b| code(b.1).cmp(&code(a.1)).then(a.0.cmp(b.0)));
            sizes.push(rows.len() as u16);
            let stride = STRIDE * len as usize;
            for (word, freq, tail_set, exception) in rows {
                records.push(code(freq));
                if word.chars().all(|c| c.len_utf8() == STRIDE) {
                    pool.extend_from_slice(word.as_bytes());
                } else {
                    // 扩展 B 区的字是 4 字节 UTF-8,定长槽放不下:槽位写 0xFF
                    // 哨兵(合法 UTF-8 里不会出现),正文进宽字池。
                    let off = *wide_at.entry(word).or_insert_with(|| {
                        // 槽里只有 2 字节偏移；超过 65535 必须报错，不能截断
                        // 后让查询读到宽字池中间。
                        let at = wide.len();
                        wide.extend_from_slice(word.as_bytes());
                        wide.push(0);
                        u32::try_from(at).unwrap_or(u32::MAX)
                    });
                    if off as usize > usize::from(u16::MAX) {
                        return Err(PackError::WidePoolOverflow(off as usize));
                    }
                    let base = pool.len();
                    let end = base
                        .checked_add(stride)
                        .ok_or(PackError::SectionTooLarge("词池"))?;
                    pool.resize(end, WIDE);
                    pool[base + 1] = (off & 0xFF) as u8;
                    pool[base + 2] = ((off >> 8) & 0xFF) as u8;
                }
                bits.push(exception);
                if exception {
                    let packed = tail_set.join(";");
                    let off = if let Some(&off) = tail_at.get(&packed) {
                        off
                    } else {
                        let at = tails.len();
                        if at > u32::MAX as usize {
                            return Err(PackError::SectionTooLarge("尾音池"));
                        }
                        tails.extend_from_slice(packed.as_bytes());
                        tails.push(0);
                        let off = at as u32;
                        tail_at.insert(packed, off);
                        off
                    };
                    exc_offsets.extend_from_slice(&off.to_le_bytes());
                    tail_count += 1;
                }
            }
        }
        let record_count = records.len();
        if record_count > u32::MAX as usize {
            return Err(PackError::TooManyRecords(record_count));
        }
        let mut exc_bitmap = vec![0u8; record_count.div_ceil(8)];
        for (i, &set) in bits.iter().enumerate() {
            if set {
                exc_bitmap[i / 8] |= 1 << (i % 8);
            }
        }

        let mut default_data = Vec::new();
        let mut default_items: Vec<(char, &str)> = default.iter().map(|(&c, &s)| (c, s)).collect();
        default_items.sort_by_key(|&(c, _)| c);
        for (c, syllable) in default_items {
            default_data.extend_from_slice(&(c as u32).to_le_bytes());
            default_data.extend_from_slice(syllable.as_bytes());
            default_data.push(0);
        }
        let mut syl_bytes = Vec::with_capacity(nsyl * 4);
        for syllable in &syllables {
            syl_bytes.extend_from_slice(syllable.as_bytes());
            syl_bytes.push(0);
        }

        // 头里所有长度都是 u32：逐项检查，避免 `as u32` 静默截断。
        for (what, len) in [
            ("词形数", count),
            ("音节表", syl_bytes.len()),
            ("词长表", lens.len()),
            ("桶数", names.len()),
            ("例外数", tail_count),
            ("尾音池", tails.len()),
            ("默认表", default_data.len()),
            ("词池", pool.len()),
            ("宽字池", wide.len()),
            ("词频上限", freq_max as usize),
        ] {
            if len > u32::MAX as usize {
                return Err(PackError::SectionTooLarge(what));
            }
        }
        let mut out = Vec::with_capacity(
            HEAD4
                + syl_bytes.len()
                + lens.len()
                + bitmap.len()
                + sizes.len() * 2
                + records.len()
                + pool.len()
                + wide.len()
                + exc_bitmap.len()
                + exc_offsets.len()
                + tails.len()
                + default_data.len(),
        );
        out.extend_from_slice(MAGIC4);
        out.extend_from_slice(&(count as u32).to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&(record_count as u32).to_le_bytes());
        out.extend_from_slice(&(nsyl as u32).to_le_bytes());
        out.extend_from_slice(&(lens.len() as u32).to_le_bytes());
        out.extend_from_slice(&(names.len() as u32).to_le_bytes());
        out.extend_from_slice(&(tail_count as u32).to_le_bytes());
        out.extend_from_slice(&(tails.len() as u32).to_le_bytes());
        out.extend_from_slice(&(default_data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(freq_max as u32).to_le_bytes());
        out.extend_from_slice(&(pool.len() as u32).to_le_bytes());
        out.extend_from_slice(&(wide.len() as u32).to_le_bytes());
        out.push(STRIDE as u8);
        out.push(FREQ_BITS);
        out.extend_from_slice(&0u16.to_le_bytes());
        debug_assert_eq!(out.len(), HEAD4, "PYD4 头必须正好 64 字节");
        out.extend_from_slice(&syl_bytes);
        out.extend_from_slice(&lens);
        out.extend_from_slice(&bitmap);
        for size in &sizes {
            out.extend_from_slice(&size.to_le_bytes());
        }
        out.extend_from_slice(&records);
        out.extend_from_slice(&pool);
        out.extend_from_slice(&wide);
        out.extend_from_slice(&exc_bitmap);
        out.extend_from_slice(&exc_offsets);
        out.extend_from_slice(&tails);
        out.extend_from_slice(&default_data);
        Ok(out)
    }

    /// 打开词典文件:二进制则 mmap。
    pub fn from_path(path: &std::path::Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        let mapped = unsafe { Mmap::map(&file) }?;
        Self::from_bytes(Backing::Mapped(mapped))
            .ok_or_else(|| std::io::Error::other("不是 PYD3 词典"))
    }
}

/// 从 PYD2 的 `(词, 键, 词频)` 生成 PYD3 词表。
///
/// 同一个词的多条读音键**都保留**:多音词(`哀乐 ai'le` / `ai'yue`)每个读音
/// 都该能打出来,只留一条会让另一个读音永远查不到。每条记录保留原始词频,
/// 这样词频总和与 PYD2 一致;桶里的记录词频由 [`Dictionary3::pack`] 取词形最大值。
pub fn from_pyd2(
    entries: impl IntoIterator<Item = (String, String, u64)>,
) -> Vec<(String, u64, String)> {
    let mut words: Vec<(String, u64, String)> = entries
        .into_iter()
        .map(|(word, key, freq)| (word, freq, key))
        .collect();
    words.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)).then(a.2.cmp(&b.2)));
    words
}

/// 签名(`nh`)→ 每字母一个缩写单元。
fn sig_units(sig: &str) -> Vec<Unit<'_>> {
    let bytes = sig.as_bytes();
    (0..bytes.len())
        .filter(|&i| bytes[i].is_ascii_alphabetic())
        .map(|i| Unit {
            text: &sig[i..i + 1],
            abbrev: true,
        })
        .collect()
}

/// 读音键规范化：`lue`/`nue` 统一成 `lve`/`nve`。
///
/// 只在实际含别名时分配；绝大多数键原样借用。
fn canonical_key(key: &str) -> Cow<'_, str> {
    if key
        .split('\'')
        .any(|syllable| crate::syllables::canonical(syllable) != syllable)
    {
        Cow::Owned(
            key.split('\'')
                .map(crate::syllables::canonical)
                .collect::<Vec<_>>()
                .join("'"),
        )
    } else {
        Cow::Borrowed(key)
    }
}

/// 桶名:词长字节 + 第一个读音 + 0x01 + 第二个读音。单字词没有第二段。
fn name(len: usize, a: &str, b: &str) -> String {
    let mut out = String::with_capacity(2 + a.len() + b.len());
    out.push(len as u8 as char);
    out.push_str(a);
    if !b.is_empty() {
        out.push('\u{1}');
        out.push_str(b);
    }
    out
}

/// 一条记录该进哪个桶:前两个字的读音。
///
/// 桶名优先取词典自己的读音键——桶必须按「这个词实际怎么读」建,否则
/// `阿嬷 a'ma`(规范读音是 `a'mo`)会被建到自己永远查不到的桶里。
/// 键不合法(音节数对不上、或某段不是该字的读音)时才退回规范读音。
///
/// 注意不能拿「字的全部读音」建桶:pinyin-data 收了大量古音与通假
/// (`她` 有 `chi`、`jie`),那样「她」会和「吃」共享 `chi` 桶,
/// 而「她」词频更高,直接压掉用户真正要打的字。
fn bucket_name_of(word: &str, key: &str) -> Option<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.is_empty() || !is_hanzi(word) || chars.len() > MAX_SYL {
        return None;
    }
    let parts: Vec<&str> = key.split('\'').map(crate::syllables::canonical).collect();
    // 只要音节数与字数对得上、每段都是合法音节,就采用词典自己记的键。
    // 不能用「字的全部读音」做这道门:pinyin-data 的古音/通假会让键被改判,
    // 旧 PYD2 的 宕昌 tan'chang、嗯 en 这类词就会换桶。
    let adoptable =
        parts.len() == chars.len() && parts.iter().all(|s| crate::syllables::is_syllable(s));
    if adoptable {
        return Some(match chars.len() {
            1 => name(1, parts[0], ""),
            _ => name(chars.len(), parts[0], parts[1]),
        });
    }
    let first = readings::primary(chars[0]).first()?;
    if chars.len() == 1 {
        return Some(name(1, first, ""));
    }
    let second = readings::primary(chars[1]).first()?;
    Some(name(chars.len(), first, second))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted() -> Vec<(String, u64, String)> {
        let mut w = vec![
            ("你好".to_string(), 100u64, "ni'hao".to_string()),
            ("你还".to_string(), 20, "ni'hai".to_string()),
            ("还回去".to_string(), 500, "hai'hui'qu".to_string()),
            ("好".to_string(), 9000, "hao".to_string()),
        ];
        w.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        w
    }

    fn dict() -> Dictionary3 {
        Dictionary3::from_bytes(Backing::Owned(Dictionary3::pack(&sorted()))).unwrap()
    }

    #[test]
    fn packs_and_reads_back() {
        let d = dict();
        let mut got: Vec<(String, u64)> = d.iter().map(|e| (e.word.to_string(), e.freq)).collect();
        got.sort();
        let mut want: Vec<(String, u64)> = sorted().into_iter().map(|(w, f, _)| (w, f)).collect();
        want.sort();
        assert_eq!(got.len(), want.len(), "词形数不同");
        // PYD4 把词频压成 8 位对数分档,还原值是同一档内的近似值。
        let step = 2f64.powf((9620f64).log2() / 255.0);
        for ((got_word, got_freq), (want_word, want_freq)) in got.iter().zip(&want) {
            assert_eq!(got_word, want_word);
            let low = *want_freq as f64 / step - 1.0;
            let high = *want_freq as f64 * step + 1.0;
            assert!(
                (*got_freq as f64) >= low && (*got_freq as f64) <= high,
                "{got_word} 词频 {got_freq} 偏离 {want_freq} 超过一档"
            );
        }
        assert_eq!(d.len(), 4);
        assert_eq!(d.total_weight(), 9620);
    }

    #[test]
    fn same_word_in_one_bucket_is_stored_once() {
        // 三字词、只有第三个字读音不同:两条读音键落进同一个桶。
        // 桶里按词形只留一条,词频取最大值,否则查询会返回重复候选。
        let words = vec![
            ("长安行".to_string(), 10u64, "chang'an'xing".to_string()),
            ("长安行".to_string(), 20, "chang'an'hang".to_string()),
        ];
        let d = Dictionary3::from_bytes(Backing::Owned(Dictionary3::pack(&words))).unwrap();
        let found = d.lookup(&[Unit::full("chang"), Unit::full("an"), Unit::full("xing")]);
        let hits: Vec<_> = found.iter().filter(|m| m.word == "长安行").collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].freq, 20);
        // 词频总和按输入记录求和(10 + 20),与 PYD2 同口径;不是按去重后的词形算 20。
        assert_eq!(d.total_weight(), 30);
    }

    #[test]
    fn scan_stats_reports_the_records_lookup_walks() {
        let d = dict();
        let units = [Unit::full("ni"), Unit::full("hao")];
        let stats = d.scan_stats(&units);
        assert_eq!(stats.cap, 0, "查词本身没有结果上限");
        assert!(!stats.cap_hit);
        assert!(stats.complete());
        let found = d.lookup(&units);
        assert!(!found.is_empty());
        assert!(
            stats.scanned as usize >= found.len(),
            "扫过的记录必须覆盖全部命中"
        );
        // 超出词长上限的单元串既不查也不截断。
        let overlong: Vec<Unit<'_>> = (0..=MAX_SYL).map(|_| Unit::full("ni")).collect();
        assert_eq!(d.scan_stats(&overlong), ScanStats::default());
        assert!(d.lookup(&overlong).is_empty());
        // 查不到词的单元串:没有桶,也没有谎报截断。
        let missing = d.scan_stats(&[Unit::full("zzz")]);
        assert_eq!(missing.scanned, 0);
        assert!(missing.complete());
    }

    #[test]
    fn classical_reading_does_not_leak_to_other_words() {
        // 说 的全部读音含古典 yue,但只有词键真的用了 yue 的词才该被 yue 查到。
        // PYD2 按词键精确匹配;PYD3 用「默认尾音 + 例外」保住同一条语义。
        let words = vec![
            ("说".to_string(), 100u64, "shuo".to_string()),
            ("明天再说".to_string(), 50, "ming'tian'zai'shuo".to_string()),
            ("不亦说乎".to_string(), 5, "bu'yi'yue'hu".to_string()),
            ("再约".to_string(), 10, "zai'yue".to_string()),
        ];
        let d = Dictionary3::from_bytes(Backing::Owned(Dictionary3::pack(&words))).unwrap();
        let found = d.lookup(&[
            Unit::full("ming"),
            Unit::full("tian"),
            Unit::full("zai"),
            Unit::full("yue"),
        ]);
        assert!(
            !found.iter().any(|m| m.word == "明天再说"),
            "yue 不该命中说=shuo 的词"
        );
        let found = d.lookup(&[Unit::full("zai"), Unit::full("yue")]);
        assert!(found.iter().any(|m| m.word == "再约"));
        assert!(
            !found.iter().any(|m| m.word == "说"),
            "单字说也不该按 yue 出"
        );
        let found = d.lookup(&[
            Unit::full("bu"),
            Unit::full("yi"),
            Unit::full("yue"),
            Unit::full("hu"),
        ]);
        assert!(
            found.iter().any(|m| m.word == "不亦说乎"),
            "词键真的是 yue 时必须能查到"
        );
    }

    #[test]
    fn full_pinyin_finds_the_word() {
        let d = dict();
        let found = d.lookup(&[Unit::full("ni"), Unit::full("hao")]);
        assert!(found.iter().any(|m| m.word == "你好"));
        let hit = found.iter().find(|m| m.word == "你好").unwrap();
        assert_eq!(hit.syllables(), ["ni", "hao"]);
    }

    #[test]
    fn dictionary_reading_reaches_the_word() {
        // 桶按词自己的读音键建,所以「词典怎么记,就怎么查得到」。
        let d = dict();
        let found = d.lookup(&[Unit::full("hai"), Unit::full("hui"), Unit::full("qu")]);
        assert!(found.iter().any(|m| m.word == "还回去"));
    }

    #[test]
    fn readings_outside_the_key_are_not_promised() {
        // 「还」还能读 `huan`,但词典把「还回去」记在 `hai'hui'qu` 下。
        // 按 `huan` 查不到是设计取舍:建桶只能有一套读音,否则同一词要进多个桶,
        // 候选池会按多音字的笛卡尔积膨胀(实测 p90 从 9 涨到 175)。
        // 真实语料里「读错音导致打不出」只占 0.2%~0.4%,不值得换掉池子。
        let d = dict();
        let found = d.lookup(&[Unit::full("huan"), Unit::full("hui"), Unit::full("qu")]);
        assert!(!found.iter().any(|m| m.word == "还回去"));
    }

    #[test]
    fn abbreviations_find_the_word() {
        let d = dict();
        let found = d.lookup(&[Unit::abbrev("n"), Unit::abbrev("h")]);
        assert!(found.iter().any(|m| m.word == "你好"));
    }

    #[test]
    fn illegal_reading_misses() {
        let d = dict();
        let found = d.lookup(&[Unit::full("ni"), Unit::full("he")]);
        assert!(!found.iter().any(|m| m.word == "你好"));
    }

    #[test]
    fn extensions_are_detected() {
        let d = dict();
        assert!(d.has_extension(&[Unit::full("ni")]));
        assert!(!d.has_extension(&[Unit::full("ni"), Unit::full("hao")]));
    }

    /// 旧路径:收集全部命中后整体排序、按**词形**去重。归并路径必须逐条一致。
    ///
    /// 去重键是词形,不是词池偏移:偏移是 PYD3 的存储细节,PYD4 的偏移由桶基址
    /// 推算,拿它当身份会随桶序变化,参照实现就跟着实现一起漂。
    fn brute_lookup<'a>(d: &'a Dictionary3, units: &[Unit<'_>]) -> Vec<Match<'a>> {
        let abbrev = units.iter().any(|u| u.abbrev);
        let buckets = d.bucket_scan(units.len(), units[0], units.get(1).copied());
        let mut out: Vec<Match<'a>> = Vec::new();
        let mut seen: HashMap<&'a str, usize> = HashMap::new();
        for bucket in buckets.iter() {
            let Some((first, second)) = d.bucket_names(bucket) else {
                continue;
            };
            for i in d.bucket_start(bucket)..d.bucket_end(bucket) {
                let entry = d.at_in(bucket, i);
                let Some(picked) = d.match_record(i, entry.word, units, first, second) else {
                    continue;
                };
                let at = Match {
                    word: entry.word,
                    freq: entry.freq,
                    syllables: picked,
                    syllable_count: units.len(),
                    abbreviated: abbrev,
                };
                match seen.get(at.word) {
                    Some(&old) => {
                        let exact = exact_units(&at.syllables, at.syllable_count, units);
                        let was = exact_units(out[old].syllables(), out[old].syllable_count, units);
                        if exact > was {
                            out[old] = at;
                        }
                    }
                    None => {
                        seen.insert(at.word, out.len());
                        out.push(at);
                    }
                }
            }
        }
        out.sort_by(|a, b| b.freq.cmp(&a.freq).then(a.word.cmp(b.word)));
        out
    }

    fn snapshot(found: &[Match<'_>]) -> Vec<(String, u64, Vec<String>, bool)> {
        found
            .iter()
            .map(|m| {
                (
                    m.word.to_string(),
                    m.freq,
                    m.syllables().iter().map(|s| s.to_string()).collect(),
                    m.abbreviated,
                )
            })
            .collect()
    }

    #[test]
    fn multi_bucket_merge_matches_collect_and_sort() {
        // 让同一个词形经两个桶命中(剥 bao/bo 两个读音),并混入同频词,
        // 覆盖归并的排序、桶序 tie-break 与「保留更贴读音」三条规则。
        let words = vec![
            ("剥皮".to_string(), 30u64, "bao'pi".to_string()),
            ("剥皮".to_string(), 30, "bo'pi".to_string()),
            ("不怕".to_string(), 50, "bu'pa".to_string()),
            ("白跑".to_string(), 40, "bai'pao".to_string()),
            ("宝贝".to_string(), 60, "bao'bei".to_string()),
            ("包子".to_string(), 50, "bao'zi".to_string()),
            ("菠菜".to_string(), 20, "bo'cai".to_string()),
            ("不错".to_string(), 60, "bu'cuo".to_string()),
            ("不安".to_string(), 60, "bu'an".to_string()),
        ];
        let d = Dictionary3::from_bytes(Backing::Owned(Dictionary3::pack(&words))).unwrap();
        let queries = vec![
            vec![Unit::abbrev("b")],
            vec![Unit::abbrev("b"), Unit::abbrev("p")],
            vec![Unit::abbrev("b"), Unit::full("pi")],
            vec![Unit::full("bao"), Unit::abbrev("p")],
            vec![Unit::full("bo"), Unit::full("pi")],
            vec![Unit::abbrev("b"), Unit::abbrev("b")],
        ];
        for units in queries {
            assert_eq!(
                snapshot(&d.lookup(&units)),
                snapshot(&brute_lookup(&d, &units)),
                "units={:?}",
                units.iter().map(|u| (u.text, u.abbrev)).collect::<Vec<_>>()
            );
        }
    }
    // ---- 不变量回归:码值等频、前缀上限、别名、写盘上限 -----------------

    struct TestBucket {
        first: String,
        second: String,
        start: usize,
        size: usize,
    }

    /// 测试辅助:按 PYD4 头解析桶表，拿到每个桶的记录起点/条数。
    fn test_buckets(bytes: &[u8]) -> (Vec<TestBucket>, usize) {
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let nsyl = u32_at(24);
        let nlens = u32_at(28);
        let bucket_count = u32_at(32);
        let mut at = HEAD4;
        let mut syllables = Vec::with_capacity(nsyl);
        for _ in 0..nsyl {
            let end = at + bytes[at..].iter().position(|&b| b == 0).unwrap();
            syllables.push(std::str::from_utf8(&bytes[at..end]).unwrap().to_string());
            at = end + 1;
        }
        let lens_at = at;
        at += nlens;
        let cells_total = nlens * nsyl * nsyl;
        let bitmap_at = at;
        at += cells_total.div_ceil(8);
        let sizes_at = at;
        at += bucket_count * 2;
        let recs_at = at;
        let mut cells = Vec::with_capacity(bucket_count);
        for cell in 0..cells_total {
            if bytes[bitmap_at + cell / 8] >> (cell % 8) & 1 == 1 {
                cells.push(cell);
            }
        }
        let mut rec = 0usize;
        let mut out = Vec::with_capacity(bucket_count);
        for (i, &cell) in cells.iter().enumerate() {
            let size = u16::from_le_bytes(
                bytes[sizes_at + i * 2..sizes_at + i * 2 + 2]
                    .try_into()
                    .unwrap(),
            ) as usize;
            let len = bytes[lens_at + cell / (nsyl * nsyl)] as usize;
            let second = if len <= 1 {
                ""
            } else {
                syllables[cell % nsyl].as_str()
            };
            out.push(TestBucket {
                first: syllables[(cell / nsyl) % nsyl].clone(),
                second: second.to_string(),
                start: rec,
                size,
            });
            rec += size;
        }
        (out, recs_at)
    }

    /// 测试辅助:直接改某个桶里记录的词频码（模拟 Python 编码器也认可的布局）。
    fn set_bucket_codes(bytes: &mut [u8], first: &str, second: &str, codes: &[u8]) {
        let (buckets, recs_at) = test_buckets(bytes);
        let bucket = buckets
            .iter()
            .find(|bucket| bucket.first == first && bucket.second == second)
            .unwrap_or_else(|| panic!("找不到桶 {first}|{second}"));
        assert_eq!(bucket.size, codes.len(), "桶 {first}|{second} 条数不同");
        bytes[recs_at + bucket.start..recs_at + bucket.start + codes.len()].copy_from_slice(codes);
    }

    /// 桶内按码值排序,两个不同码值解码成同一词频时,词形顺序可能逆序。
    /// 单桶查询也必须按 (解码词频, 词形) 收口。
    #[test]
    fn one_bucket_output_is_ordered_after_code_ties() {
        let words = vec![
            ("还回".to_string(), 2u64, "huan'hui".to_string()),
            ("鬟回".to_string(), 10u64, "huan'hui".to_string()),
        ];
        let mut bytes = Dictionary3::try_pack(&words).unwrap();
        let table = v4_freq_table(10, 8).unwrap();
        let low = (0..255).rev().find(|&q| table[q] == table[255]).unwrap() as u8;
        assert!(low < 255);
        // 文件里是 鬟回(码 255)在前、还回(码 low)在后；两者解码同频，
        // 按词形必须还回在前。
        set_bucket_codes(&mut bytes, "huan", "hui", &[255, low]);
        let d = Dictionary3::from_bytes(Backing::Owned(bytes)).unwrap();
        let hits = d.lookup(&[Unit::full("huan"), Unit::full("hui")]);
        assert_eq!(
            hits.iter().map(|m| m.word).collect::<Vec<_>>(),
            ["还回", "鬟回"]
        );
        assert_eq!(hits[0].freq, hits[1].freq);
    }

    /// 同一个词从两个桶命中,而其中一个桶里混进了同频、词形更大的词时,
    /// 老归并会输出 A、B、A。出口排序 + 去重必须得到 A、B。
    #[test]
    fn multi_bucket_duplicates_are_not_separated_by_code_ties() {
        let words = vec![
            ("还回".to_string(), 2u64, "hai'hui".to_string()),
            ("还回".to_string(), 2u64, "huan'hui".to_string()),
            ("鬟回".to_string(), 10u64, "huan'hui".to_string()),
        ];
        let mut bytes = Dictionary3::try_pack(&words).unwrap();
        let table = v4_freq_table(10, 8).unwrap();
        let low = (0..255).rev().find(|&q| table[q] == table[255]).unwrap() as u8;
        // hai'hui: 还回 在前且解码 10；huan'hui: 鬟回(10) 在还回(low) 前。
        // 两边同频，归并先出 hai'hui 的还回，再出 huan'hui 的鬟回、还回。
        set_bucket_codes(&mut bytes, "hai", "hui", &[255]);
        set_bucket_codes(&mut bytes, "huan", "hui", &[255, low]);
        let d = Dictionary3::from_bytes(Backing::Owned(bytes)).unwrap();
        let hits = d.lookup(&[Unit::abbrev("h"), Unit::full("hui")]);
        assert_eq!(
            hits.iter().map(|m| m.word).collect::<Vec<_>>(),
            ["还回", "鬟回"]
        );
    }

    /// 多桶命中同一个词、且两个桶的码值不同时，也必须只留一条，并保留高频。
    #[test]
    fn multi_bucket_same_word_keeps_only_the_highest_frequency() {
        let words = vec![
            ("还回".to_string(), 2u64, "hai'hui".to_string()),
            ("还回".to_string(), 2u64, "huan'hui".to_string()),
            ("鬟回".to_string(), 10u64, "huan'hui".to_string()),
        ];
        let mut bytes = Dictionary3::try_pack(&words).unwrap();
        set_bucket_codes(&mut bytes, "hai", "hui", &[255]);
        // 鬟回 255(10)、还回 0(1)：还回在第二个桶里是低频重复。
        set_bucket_codes(&mut bytes, "huan", "hui", &[255, 0]);
        let d = Dictionary3::from_bytes(Backing::Owned(bytes)).unwrap();
        let hits = d.lookup(&[Unit::abbrev("h"), Unit::full("hui")]);
        assert_eq!(
            hits.iter().map(|m| m.word).collect::<Vec<_>>(),
            ["还回", "鬟回"]
        );
        assert_eq!(hits[0].freq, 10);
    }

    /// `lookup_prefix` 的上限必须在最内层循环检查：一个桶可能一次命中多条。
    #[test]
    fn lookup_prefix_never_exceeds_the_limit() {
        let words = vec![
            ("你".to_string(), 100u64, "ni".to_string()),
            ("尼".to_string(), 90, "ni".to_string()),
            ("泥".to_string(), 80, "ni".to_string()),
        ];
        let d = Dictionary3::from_bytes(Backing::Owned(Dictionary3::try_pack(&words).unwrap()))
            .unwrap();
        for max in 0..=5 {
            let hits = d.lookup_prefix("ni", max);
            assert!(hits.len() <= max, "max={max} 返回 {} 条", hits.len());
        }
        assert_eq!(d.lookup_prefix("ni", 1).len(), 1);
        assert_eq!(d.lookup_prefix("ni", 2).len(), 2);
        assert_eq!(d.lookup_prefix("ni", 100).len(), 3);
    }

    /// 写盘时把 `lue`/`nue` 规范成 `lve`/`nve`，用规范形查询必须命中。
    #[test]
    fn alias_syllables_are_canonicalized_when_packing() {
        let words = vec![
            ("掠".to_string(), 100u64, "lue".to_string()),
            ("虐".to_string(), 90, "nue".to_string()),
            ("略".to_string(), 80, "lve".to_string()),
            ("疟".to_string(), 70, "nve".to_string()),
            ("略略略".to_string(), 60, "lve'lve'lue".to_string()),
        ];
        let d = Dictionary3::from_bytes(Backing::Owned(Dictionary3::try_pack(&words).unwrap()))
            .unwrap();
        let lve: HashSet<&str> = d.lookup_key("lve").iter().map(|m| m.word).collect();
        assert!(lve.contains("掠") && lve.contains("略"), "{lve:?}");
        let nve: HashSet<&str> = d.lookup_key("nve").iter().map(|m| m.word).collect();
        assert!(nve.contains("虐") && nve.contains("疟"), "{nve:?}");
        assert!(
            d.lookup_key("lve'lve'lve")
                .iter()
                .any(|m| m.word == "略略略"),
            "三字词的别名尾音没有规范化"
        );
    }

    /// 桶数超过 u16 必须在写盘前报错，不能 `as u16` 截断。
    #[test]
    fn try_pack_rejects_more_buckets_than_u16() {
        let syllables: Vec<&str> = crate::syllables::SYLLABLES
            .iter()
            .take(256)
            .copied()
            .collect();
        let mut words = Vec::with_capacity(256 * 256);
        for &a in &syllables {
            for &b in &syllables {
                words.push(("你你".to_string(), 2u64, format!("{a}'{b}")));
            }
        }
        assert_eq!(words.len(), 65_536);
        assert_eq!(
            Dictionary3::try_pack(&words),
            Err(PackError::TooManyBuckets(65_536))
        );
    }

    /// 宽字池偏移只有 2 字节；超过 65535 必须报错，不能截断后读到池中间。
    #[test]
    fn try_pack_rejects_wide_pool_offset_overflow() {
        let base = char::from_u32(0x2_0000).unwrap();
        let mut words = Vec::with_capacity(5_500);
        for i in 0..5_500u32 {
            let ch = char::from_u32(0x2_0000 + i).unwrap();
            words.push((format!("{ch}{base}{base}"), 2u64, "a'a'a".to_string()));
        }
        assert!(matches!(
            Dictionary3::try_pack(&words),
            Err(PackError::WidePoolOverflow(_))
        ));
    }

    /// 位图 rank 用整字 popcount；和逐位循环必须逐区间等价。
    #[test]
    fn popcount_range_matches_naive_counting() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let bytes: Vec<u8> = (0..33)
            .map(|_| {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                state.wrapping_mul(0x2545_F491_4F6C_DD1D) as u8
            })
            .collect();
        for start in 0..bytes.len() * 8 {
            for end in start..=bytes.len() * 8 {
                let naive = (start..end)
                    .filter(|&i| bytes[i / 8] >> (i % 8) & 1 == 1)
                    .count();
                assert_eq!(popcount_range(&bytes, start, end), naive, "{start}..{end}");
            }
        }
    }

    /// 空词典是合法输入：头、零长段、位图都走同一条加载路径。
    #[test]
    fn empty_dictionary_round_trips() {
        let bytes = Dictionary3::try_pack(&[]).unwrap();
        let checked = Dictionary3::try_from_bytes(Backing::Owned(bytes.clone())).unwrap();
        let fast = Dictionary3::from_bytes(Backing::Owned(bytes)).unwrap();
        assert!(checked.is_empty() && fast.is_empty());
        assert_eq!(checked.len(), 0);
        assert_eq!(checked.total_weight(), 0);
        assert!(checked.lookup(&[Unit::full("ni")]).is_empty());
        assert_eq!(checked.iter().count(), 0);
    }

    /// 词频码解码按 Python `round()` 的 ties-to-even；相邻码可以解出同一个值。
    #[test]
    fn frequency_table_uses_ties_to_even_rounding() {
        let table = v4_freq_table(10, 8).unwrap();
        assert_eq!(table.len(), 256);
        assert_eq!(table[0], 1);
        assert_eq!(table[255], 10);
        let low = (0..255).rev().find(|&q| table[q] == table[255]).unwrap();
        assert!(low < 255, "10 的上界附近必须存在等值码，测试前提变了");
        assert_eq!(table[low], table[255]);
    }
}
