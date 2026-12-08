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

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use memmap2::Mmap;

use crate::Backing;
use crate::readings;

/// 二进制格式魔数:`PYD3` + 版本 2。
///
/// 版本 2 在版本 1 之后追加「词级尾部例外」:大多数词的尾音等于逐字规范首选音,
/// 只有少数词需要把真实词键的尾音存下来。这样既省掉完整读音键,又保住 PYD2
/// 的「词级读音精确匹配」语义。
pub const MAGIC3: &[u8; 8] = b"PYD3\x00\x00\x00\x02";
/// 版本 1:只存词与词频,尾部逐字按全部读音核对。仍可读,用于回滚旧文件。
pub const MAGIC3_V1: &[u8; 8] = b"PYD3\x00\x00\x00\x01";
/// 记录字节数:词池偏移、词频。
const REC3: usize = 8;
/// 桶表条目:桶键池偏移、起始记录号。
const BUCKET: usize = 8;
/// PYD4 词池里的宽字哨兵:该槽位不是定长正文,后两字节是宽字池偏移。
const WIDE: u8 = 0xFF;
/// 版本 1 头部长度:魔数 + 词形数、词频总和、记录数、词池长、桶数、桶键池长。
const HEAD3_V1: usize = MAGIC3.len() + 4 + 8 + 16;
/// 版本 2 头部长度:再追加例外记录数、例外尾音池长度、默认读音表长度。
const HEAD3: usize = MAGIC3.len() + 4 + 8 + 28;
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
    /// 宽字词池。
    wide: Range<usize>,
    /// 每个字的固定字节数。
    stride: usize,
    nsyl: usize,
    /// u8 词频码 → 词频。
    freq: Vec<u64>,
}

fn v4_freq_table(max: u32, bits: u8) -> Vec<u64> {
    let steps = ((1u32 << bits) - 1).max(1) as f64;
    let hi = (max.max(2) as f64).log2();
    (0..(1u32 << bits))
        .map(|q| {
            if q == 0 {
                1
            } else {
                (2f64.powf(q as f64 / steps * hi).round() as u64).max(1)
            }
        })
        .collect()
}

/// 解析 PYD4 字节；长度不符或桶计数不一致返回 None。
fn from_v4(backing: Backing) -> Option<Dictionary3> {
    let bytes: &[u8] = &backing;
    if bytes.len() < HEAD4 {
        return None;
    }
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let count = u32_at(8) as usize;
    let total = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let records = u32_at(20) as usize;
    let nsyl = u32_at(24) as usize;
    let nlens = u32_at(28) as usize;
    let bucket_count = u32_at(32) as usize;
    let tail_count = u32_at(36) as usize;
    let tail_len = u32_at(40) as usize;
    let default_len = u32_at(44) as usize;
    let freq_max = u32_at(48);
    let pool_len = u32_at(52) as usize;
    let wide_len = u32_at(56) as usize;
    let stride = bytes[60] as usize;
    let freq_bits = bytes[61];

    let mut at = HEAD4;
    let mut syl_at = Vec::with_capacity(nsyl);
    for _ in 0..nsyl {
        syl_at.push(at as u32);
        at += bytes[at..].iter().position(|&b| b == 0)? + 1;
    }
    let lens = at..at + nlens;
    at += nlens;
    let cells_total = nlens * nsyl * nsyl;
    let bitmap = at..at + cells_total.div_ceil(8);
    at += cells_total.div_ceil(8);
    let sizes = at..at + bucket_count * 2;
    at += bucket_count * 2;
    let recs = at..at + records;
    at += records;
    let words = at..at + pool_len;
    at += pool_len;
    let wide = at..at + wide_len;
    at += wide_len;
    let bits = at..at + records.div_ceil(8);
    at += records.div_ceil(8);
    let offsets = at..at + tail_count * 4;
    at += tail_count * 4;
    let tails = at..at + tail_len;
    at += tail_len;
    let defaults = at..at + default_len;
    if at + default_len != bytes.len() {
        return None;
    }

    let mut cells = Vec::with_capacity(bucket_count);
    for cell in 0..cells_total {
        if bytes[bitmap.start + cell / 8] >> (cell % 8) & 1 == 1 {
            cells.push(cell as u32);
        }
    }
    if cells.len() != bucket_count {
        return None;
    }

    // 桶起点与词池基址：由每桶条数前缀和推出，磁盘上不存。
    let mut starts = Vec::with_capacity(bucket_count + 1);
    let mut base = Vec::with_capacity(bucket_count + 1);
    let mut rec = 0usize;
    let mut poo = 0usize;
    for i in 0..bucket_count {
        let size = u16::from_le_bytes(bytes[sizes.start + i * 2..sizes.start + i * 2 + 2].try_into().unwrap())
            as usize;
        let len = bytes[lens.start + (cells[i] as usize) / (nsyl * nsyl)] as usize;
        starts.push(rec as u32);
        base.push(poo as u32);
        rec += size;
        poo += size * stride * len;
    }
    if rec != records || poo != pool_len {
        return None;
    }
    starts.push(rec as u32);
    base.push(poo as u32);

    let mut default_index = Vec::new();
    {
        let mut pos = defaults.start;
        while pos + 4 <= defaults.end {
            let ch = u32_at(pos);
            let text = pos + 4;
            let len = bytes[text..defaults.end].iter().position(|&b| b == 0)?;
            if let Some(c) = char::from_u32(ch) {
                default_index.push((c, text as u32));
            }
            pos = text + len + 1;
        }
    }
    let mut rank_blocks = Vec::with_capacity(records.div_ceil(RANK_BLOCK));
    let mut seen = 0u32;
    for block in 0..records.div_ceil(RANK_BLOCK) {
        rank_blocks.push(seen);
        let start = block * RANK_BLOCK;
        let stop = (start + RANK_BLOCK).min(records);
        for i in start..stop {
            if bytes[bits.start + i / 8] >> (i % 8) & 1 == 1 {
                seen += 1;
            }
        }
    }

    let v4 = V4 {
        syl_at,
        lens,
        cells,
        starts,
        base,
        wide,
        stride,
        nsyl,
        freq: v4_freq_table(freq_max, freq_bits),
    };
    Some(Dictionary3 {
        backing,
        recs,
        words,
        buckets: 0..0,
        keys: 0..0,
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
        legacy: false,
        v4: Some(v4),
    })
}

pub struct Dictionary3 {
    backing: Backing,
    recs: Range<usize>,
    words: Range<usize>,
    buckets: Range<usize>,
    keys: Range<usize>,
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
    /// 版本 1 老文件:没有词级尾音数据,查询仍按全部读音核对。
    legacy: bool,
    /// PYD4 索引；`Some` 时桶与词池走另一套访问器。
    v4: Option<V4>,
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

/// 桶名能替 [`Dictionary3::legal_from`] 担保多少个字。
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

/// 归并里的一个桶:桶内按(词频降序, 词形升序)已经排好,`head` 是当前候选。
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

impl Dictionary3 {
    /// 从二进制字节建立视图。魔数或长度不符返回 None。
    pub fn from_bytes(backing: Backing) -> Option<Self> {
        {
            let bytes: &[u8] = &backing;
            if bytes.len() >= 8 && &bytes[..8] == MAGIC4 {
                return from_v4(backing);
            }
        }
        let (
            recs,
            words,
            buckets,
            keys,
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
            legacy,
        ) = {
            let bytes: &[u8] = &backing;
            let head = if bytes.len() >= 8 && &bytes[..8] == MAGIC3 {
                HEAD3
            } else if bytes.len() >= 8 && &bytes[..8] == MAGIC3_V1 {
                HEAD3_V1
            } else {
                return None;
            };
            if bytes.len() < head {
                return None;
            }
            let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
            let count = u32_at(8) as usize;
            let total = u64_at(12);
            let records = u32_at(20) as usize;
            let word_len = u32_at(24) as usize;
            let bucket_count = u32_at(28) as usize;
            let key_len = u32_at(32) as usize;
            let modern = head == HEAD3;
            let tail_count = if modern { u32_at(36) as usize } else { 0 };
            let tail_len = if modern { u32_at(40) as usize } else { 0 };
            let default_len = if modern { u32_at(44) as usize } else { 0 };
            let recs_at = head;
            let words_at = recs_at.checked_add(records.checked_mul(REC3)?)?;
            let buckets_at = words_at.checked_add(word_len)?;
            let keys_at = buckets_at.checked_add(bucket_count.checked_mul(BUCKET)?)?;
            let bits_at = keys_at.checked_add(key_len)?;
            let bits_len = if modern { records.div_ceil(8) } else { 0 };
            let offsets_at = bits_at.checked_add(bits_len)?;
            let offsets_len = tail_count.checked_mul(4)?;
            let tails_at = offsets_at.checked_add(offsets_len)?;
            let defaults_at = tails_at.checked_add(tail_len)?;
            let end = defaults_at.checked_add(default_len)?;
            if end > bytes.len() {
                return None;
            }
            let mut default_index = Vec::new();
            if modern {
                let mut at = defaults_at;
                while at + 4 <= end {
                    let ch = u32_at(at);
                    let text = at + 4;
                    let len = bytes[text..end].iter().position(|&b| b == 0)?;
                    if let Some(c) = char::from_u32(ch) {
                        default_index.push((c, text as u32));
                    }
                    at = text + len + 1;
                }
            }
            let mut rank_blocks = Vec::new();
            if modern {
                rank_blocks.reserve(records.div_ceil(RANK_BLOCK));
                let mut seen = 0u32;
                for block in 0..records.div_ceil(RANK_BLOCK) {
                    rank_blocks.push(seen);
                    let start = block * RANK_BLOCK;
                    let stop = (start + RANK_BLOCK).min(records);
                    for i in start..stop {
                        if bytes[bits_at + i / 8] >> (i % 8) & 1 == 1 {
                            seen += 1;
                        }
                    }
                }
            }
            (
                recs_at..words_at,
                words_at..buckets_at,
                buckets_at..keys_at,
                keys_at..bits_at,
                bits_at..offsets_at,
                offsets_at..tails_at,
                tails_at..defaults_at,
                defaults_at..end,
                default_index,
                count,
                total,
                records,
                bucket_count,
                tail_count,
                rank_blocks,
                !modern,
            )
        };
        Some(Self {
            backing,
            recs,
            words,
            buckets,
            keys,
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
            legacy,
            v4: None,
        })
    }

    fn u32_at(&self, at: usize) -> u32 {
        let bytes: &[u8] = &self.backing;
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    // ---- PYD4 访问器 --------------------------------------------------

    fn v4(&self) -> &V4 {
        self.v4.as_ref().expect("PYD4 访问器用在非 PYD4 词典上")
    }

    fn v4_syl(&self, id: usize) -> &str {
        let bytes: &[u8] = &self.backing;
        let at = self.v4().syl_at[id] as usize;
        let rest = &bytes[at..];
        let n = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        std::str::from_utf8(&rest[..n]).unwrap_or("")
    }

    /// 音节号区间：全拼取恰好一个，简拼取「以该串开头」的连续一段。
    fn v4_syl_span(&self, text: &str, abbrev: bool) -> Option<(u32, u32)> {
        let n = self.v4().nsyl;
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.v4_syl(mid) < text {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if !abbrev {
            return (lo < n && self.v4_syl(lo) == text).then_some((lo as u32, lo as u32 + 1));
        }
        let start = lo;
        let mut end = lo;
        while end < n && self.v4_syl(end).starts_with(text) {
            end += 1;
        }
        (end > start).then_some((start as u32, end as u32))
    }

    fn v4_len_id(&self, len: usize) -> Option<u32> {
        let bytes: &[u8] = &self.backing;
        let lens = self.v4().lens.clone();
        bytes[lens]
            .iter()
            .position(|&l| l as usize == len)
            .map(|i| i as u32)
    }

    fn v4_len_of_cell(&self, cell: usize) -> usize {
        let v4 = self.v4();
        let bytes: &[u8] = &self.backing;
        bytes[v4.lens.start + cell / (v4.nsyl * v4.nsyl)] as usize
    }

    fn v4_bucket_cell(&self, bucket: usize) -> usize {
        self.v4().cells[bucket] as usize
    }

    /// 单元区间 → 桶号区间。cells 升序，所以两者一一连续。
    fn v4_cell_span(&self, lo: u32, hi: u32) -> Buckets {
        let cells = &self.v4().cells;
        let a = cells.partition_point(|&c| c < lo);
        let b = cells.partition_point(|&c| c < hi);
        if b <= a {
            Buckets::None
        } else if b - a == 1 {
            Buckets::One(a)
        } else {
            Buckets::Range(a..b)
        }
    }

    /// 明确列出的单元 → 桶，只保留存在的。
    fn v4_cell_list(&self, cells: Vec<u32>) -> Buckets {
        let all = &self.v4().cells;
        let mut out = Vec::new();
        for cell in cells {
            if let Ok(i) = all.binary_search(&cell) {
                out.push(i);
            }
        }
        match out.len() {
            0 => Buckets::None,
            1 => Buckets::One(out[0]),
            _ => Buckets::Sparse(out),
        }
    }

    fn v4_scan(&self, len: usize, first: Unit<'_>, second: Option<Unit<'_>>) -> Buckets {
        let Some(len_id) = self.v4_len_id(len) else {
            return Buckets::None;
        };
        let s = self.v4().nsyl as u32;
        let base = len_id * s * s;
        let Some((s1lo, s1hi)) = self.v4_syl_span(first.text, first.abbrev) else {
            return Buckets::None;
        };
        if len == 1 {
            // 单字桶按约定把次音节记成首音节本身。
            let mut cells = Vec::new();
            for s1 in s1lo..s1hi {
                cells.push(base + s1 * s + s1);
            }
            return self.v4_cell_list(cells);
        }
        let (s2lo, s2hi) = match second {
            None => (0, s),
            Some(unit) => match self.v4_syl_span(unit.text, unit.abbrev) {
                Some(v) => v,
                None => return Buckets::None,
            },
        };
        if s2lo == 0 && s2hi == s {
            return self.v4_cell_span(base + s1lo * s, base + s1hi * s);
        }
        if s1hi - s1lo == 1 {
            let b = base + s1lo * s;
            return self.v4_cell_span(b + s2lo, b + s2hi);
        }
        let mut cells = Vec::new();
        for s1 in s1lo..s1hi {
            let b = base + s1 * s;
            for s2 in s2lo..s2hi {
                cells.push(b + s2);
            }
        }
        self.v4_cell_list(cells)
    }

    fn v4_at(&self, bucket: usize, i: usize) -> Word<'_> {
        let v4 = self.v4();
        let bytes: &[u8] = &self.backing;
        let len = self.v4_len_of_cell(self.v4_bucket_cell(bucket));
        let stride = v4.stride * len;
        let base = v4.base[bucket] as usize + (i - v4.starts[bucket] as usize) * stride;
        let at = self.words.start + base;
        let slot = &bytes[at..at + stride];
        let word = if slot[0] == V4_WIDE {
            let off = slot[1] as usize | ((slot[2] as usize) << 8);
            let rest = &bytes[v4.wide.start + off..];
            let n = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            std::str::from_utf8(&rest[..n]).unwrap_or("")
        } else {
            std::str::from_utf8(slot).unwrap_or("")
        };
        Word {
            word,
            freq: v4.freq[bytes[self.recs.start + i] as usize],
        }
    }

    /// 记录 → 词。PYD4 要先按记录号找桶，热路径请用 `at_in`。
    fn at(&self, i: usize) -> Word<'_> {
        match &self.v4 {
            Some(v4) => {
                let bucket = v4
                    .starts
                    .partition_point(|&s| s as usize <= i)
                    .saturating_sub(1);
                self.v4_at(bucket, i)
            }
            None => self.at_off(self.record(i)),
        }
    }

    /// 已知桶时的取词：PYD4 靠「桶基址 + 桶内序号」推算偏移，不读偏移字段。
    fn at_in(&self, bucket: usize, i: usize) -> Word<'_> {
        if self.v4.is_some() {
            self.v4_at(bucket, i)
        } else {
            self.at(i)
        }
    }

    fn record(&self, i: usize) -> (usize, u64) {
        let at = self.recs.start + i * REC3;
        (self.u32_at(at) as usize, u64::from(self.u32_at(at + 4)))
    }


    /// 记录里的 (词池偏移, 词频) → 词。
    fn at_off(&self, (off, freq): (usize, u64)) -> Word<'_> {
        let start = self.words.start + off;
        if start >= self.words.end {
            return Word { word: "", freq };
        }
        let rest = &self.backing[start..self.words.end];
        let len = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        Word {
            word: std::str::from_utf8(&rest[..len]).unwrap_or(""),
            freq,
        }
    }

    fn exception_bit(&self, i: usize) -> bool {
        !self.bits.is_empty() && (self.backing[self.bits.start + i / 8] >> (i % 8)) & 1 == 1
    }

    /// 第 `i` 条记录是第几个例外(位图 rank)。
    fn exception_rank(&self, i: usize) -> usize {
        let block = i / RANK_BLOCK;
        let mut rank = self.rank_blocks[block] as usize;
        for j in block * RANK_BLOCK..i {
            rank += usize::from(self.exception_bit(j));
        }
        rank
    }

    /// 第 `i` 条记录的例外尾音;没有例外时是规范首选音拼出来的默认尾音。
    fn exception_tail(&self, i: usize) -> &str {
        if self.tail_count == 0 {
            return "";
        }
        let rank = self.exception_rank(i).min(self.tail_count - 1);
        let at = self.offsets.start + rank * 4;
        let start = self.tails.start + self.u32_at(at) as usize;
        if start >= self.tails.end {
            return "";
        }
        let rest = &self.backing[start..self.tails.end];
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
        let rest = &self.backing[start..self.defaults.end];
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
        if self.v4.is_some() {
            let cell = self.v4_bucket_cell(bucket);
            let s = self.v4().nsyl;
            let len = self.v4_len_of_cell(cell);
            let s2 = cell % s;
            let s1 = (cell / s) % s;
            let first = self.v4_syl(s1);
            let second = if len == 1 { "" } else { self.v4_syl(s2) };
            return Some((first, second));
        }
        let key = self.bucket_key(bucket);
        if key.len() < 2 {
            return None;
        }
        let body = &key[1..];
        let (head, tail) = match body.iter().position(|&b| b == 1) {
            Some(at) => (&body[..at], &body[at + 1..]),
            None => (body, &[][..]),
        };
        Some((
            std::str::from_utf8(head).ok()?,
            std::str::from_utf8(tail).ok()?,
        ))
    }

    /// 原始字节。PYD3 不存完整读音键,重新按词条打包会丢掉桶名里的读音,
    /// 所以写盘/转存必须原样复制。
    pub fn to_vec(&self) -> Vec<u8> {
        self.backing.to_vec()
    }

    fn bucket_key(&self, i: usize) -> &[u8] {
        let at = self.buckets.start + i * BUCKET;
        let start = self.keys.start + self.u32_at(at) as usize;
        if start >= self.keys.end {
            return &[];
        }
        let rest = &self.backing[start..self.keys.end];
        let len = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        &rest[..len]
    }

    fn bucket_start(&self, i: usize) -> usize {
        match &self.v4 {
            Some(v4) => v4.starts[i] as usize,
            None => self.u32_at(self.buckets.start + i * BUCKET + 4) as usize,
        }
    }

    fn bucket_end(&self, i: usize) -> usize {
        if i + 1 < self.bucket_count {
            self.bucket_start(i + 1)
        } else {
            self.records
        }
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
    pub fn iter(&self) -> impl Iterator<Item = Word<'_>> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.count);
        (0..self.records).filter_map(move |i| {
            let entry = self.at(i);
            seen.insert(entry.word).then_some(entry)
        })
    }

    /// 从桶名和保留的尾音还原读音键，只为指定词形生成字符串。
    pub fn reading_keys_for(&self, words: &HashSet<&str>) -> HashMap<&str, String> {
        let mut found = HashMap::<&str, (u64, String)>::new();
        for bucket in 0..self.bucket_count {
            let Some((first, second)) = self.bucket_names(bucket) else {
                continue;
            };
            for index in self.bucket_start(bucket)..self.bucket_end(bucket) {
                let entry = self.at_in(bucket, index);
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

    /// 逐字合法判据:每个字的读音集合里都有对应单元。
    ///
    /// 一遍扫完:边核对边把对上的读音填进定长数组。桶里的记录绝大多数在
    /// 第一个字就被否掉,不分配任何堆内存。返回 `(逐字读音, 字数, 有没有简拼展开)`。
    /// 从第 `skip` 个字开始核对:前 `skip` 个字已由桶名保证。
    fn legal_from(
        &self,
        word: &str,
        units: &[Unit<'_>],
        skip: usize,
    ) -> Option<([&'static str; MAX_SYL], usize, bool)> {
        let probe = crate::probe_on();
        if probe {
            use std::sync::atomic::Ordering::Relaxed;
            ext_stats::LEGAL_CALLS.fetch_add(1, Relaxed);
            ext_stats::WORD_BYTES[(word.len() / 2).min(39)].fetch_add(1, Relaxed);
        }
        let mut picked = [""; MAX_SYL];
        let mut count = 0usize;
        let mut chars = word.chars();
        let mut rest = units.iter();
        // 被跳过的字同样要进 `picked`:调用方拿它拼读音键。
        for _ in 0..skip {
            let c = chars.next()?;
            let unit = rest.next()?;
            if count < MAX_SYL {
                picked[count] = unit.fits(c)?;
            }
            count += 1;
        }
        for unit in rest {
            if count < MAX_SYL {
                picked[count] = unit.fits(chars.next()?)?;
            } else {
                unit.fits(chars.next()?)?;
            }
            count += 1;
        }
        // 字数必须等于单元数:桶名只担保前两个字,余下的长度在这里收口。
        if chars.next().is_some() || count != units.len() {
            if probe {
                ext_stats::LEGAL_LEN_REJECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if std::env::var_os("LUEYING_DIAG").is_some() {
                    eprintln!(
                        "[reject] word={word} chars={count} units={:?} skip={skip}",
                        units.iter().map(|u| (u.text, u.abbrev)).collect::<Vec<_>>()
                    );
                }
            }
            return None;
        }
        // 简拼是「对上的读音比单元长」:逐字比一遍比边扫边判更省分支。
        let abbrev = picked[..count]
            .iter()
            .zip(units)
            .any(|(s, unit)| *s != unit.text);
        Some((picked, count, abbrev))
    }

    /// 第一个能装下这串单元前两个字的桶号(只判断存在,不收集)。
    ///
    /// 与 [`Self::bucket_scan`] 同一套桶名规则,但命中即返回:建图剪枝只问
    /// 「还有没有更长的词」,把整段桶收集进 `Vec` 是白费。桶名按字节有序,
    /// 除首单元是简拼外都能一次二分定位到唯一候选桶。
    fn first_bucket(&self, len: usize, first: Unit<'_>, second: Option<Unit<'_>>) -> Option<usize> {
        if self.v4.is_some() {
            return self.v4_scan(len, first, second).iter().next();
        }
        let exact = |key: String, me: &Self| {
            let lo = me.lower_bound(key.as_bytes());
            (lo < me.bucket_count && me.bucket_key(lo) == key.as_bytes()).then_some(lo)
        };
        if !first.abbrev {
            match (len, second) {
                (1, _) => return exact(name(1, first.text, ""), self),
                (_, None) => {
                    let mut prefix = Vec::with_capacity(2 + first.text.len());
                    prefix.push(len as u8);
                    prefix.extend_from_slice(first.text.as_bytes());
                    prefix.push(1);
                    return self.first_prefix(&prefix);
                }
                (_, Some(second)) if !second.abbrev => {
                    return exact(name(len, first.text, second.text), self);
                }
                (_, Some(second)) => {
                    let mut prefix = Vec::with_capacity(3 + first.text.len() + second.text.len());
                    prefix.push(len as u8);
                    prefix.extend_from_slice(first.text.as_bytes());
                    prefix.push(1);
                    prefix.extend_from_slice(second.text.as_bytes());
                    return self.first_prefix(&prefix);
                }
            }
        }
        let mut prefix = Vec::with_capacity(1 + first.text.len());
        prefix.push(len as u8);
        prefix.extend_from_slice(first.text.as_bytes());
        let mut at = self.lower_bound(&prefix);
        while at < self.bucket_count {
            let key = self.bucket_key(at);
            if !key.starts_with(&prefix) {
                break;
            }
            if Self::bucket_fits(key, first, second) {
                return Some(at);
            }
            at += 1;
        }
        None
    }

    /// 桶名以 `prefix` 开头的第一个桶号。
    fn first_prefix(&self, prefix: &[u8]) -> Option<usize> {
        let at = self.lower_bound(prefix);
        (at < self.bucket_count && self.bucket_key(at).starts_with(prefix)).then_some(at)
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
        if self.v4.is_some() {
            return self.v4_scan(len, first, second);
        }
        if !first.abbrev {
            // 两字及以上的桶一定有第二段;`second` 为 None 时不能拿「只有首读音」
            // 的名字做精确匹配,那永远命中不了,要让区间扫描按首读音前缀筛。
            let Some(second) = second else {
                if len == 1 {
                    // 单字桶名就是「词长 + 读音」,不能再加 0x01,否则会误配
                    // 以同一读音为前缀的其它音节(`ni` 撞上 `nian`)。
                    return self.exact(1, first.text, "");
                }
                let mut prefix = Vec::with_capacity(2 + first.text.len());
                prefix.push(len as u8);
                prefix.extend_from_slice(first.text.as_bytes());
                prefix.push(1);
                return self.range(&prefix);
            };
            if !second.abbrev {
                return self.exact(len, first.text, second.text);
            }
            let mut prefix = Vec::with_capacity(3 + first.text.len() + second.text.len());
            prefix.push(len as u8);
            prefix.extend_from_slice(first.text.as_bytes());
            prefix.push(1);
            prefix.extend_from_slice(second.text.as_bytes());
            return self.range(&prefix);
        }
        let mut prefix = Vec::with_capacity(1 + first.text.len());
        prefix.push(len as u8);
        prefix.extend_from_slice(first.text.as_bytes());
        let mut out = Vec::new();
        let mut at = self.lower_bound(&prefix);
        while at < self.bucket_count {
            let key = self.bucket_key(at);
            if !key.starts_with(&prefix) {
                break;
            }
            if Self::bucket_fits(key, first, second) {
                out.push(at);
            }
            at += 1;
        }
        Buckets::Sparse(out)
    }

    /// 桶名恰好等于 `name(len, first, second)` 的桶。
    fn exact(&self, len: usize, first: &str, second: &str) -> Buckets {
        let key = name(len, first, second);
        let lo = self.lower_bound(key.as_bytes());
        if lo < self.bucket_count && self.bucket_key(lo) == key.as_bytes() {
            Buckets::One(lo)
        } else {
            Buckets::None
        }
    }

    /// 桶名以 `prefix` 开头的连续区间。
    fn range(&self, prefix: &[u8]) -> Buckets {
        let lo = self.lower_bound(prefix);
        let mut hi = lo;
        while hi < self.bucket_count && self.bucket_key(hi).starts_with(prefix) {
            hi += 1;
        }
        Buckets::Range(lo..hi)
    }

    /// 桶名里的两个读音是否满足单元约束(全拼要相等,简拼要比前缀)。
    fn bucket_fits(key: &[u8], first: Unit<'_>, second: Option<Unit<'_>>) -> bool {
        let body = &key[1..];
        let (head, tail) = match body.iter().position(|&b| b == 1) {
            Some(at) => (&body[..at], Some(&body[at + 1..])),
            None => (body, None),
        };
        let head_ok = if first.abbrev {
            head.starts_with(first.text.as_bytes())
        } else {
            head == first.text.as_bytes()
        };
        if !head_ok {
            return false;
        }
        match (second, tail) {
            (None, _) => true,
            // 单字词的桶没有第二段,两字及以上的桶必须有。
            (Some(_), None) => false,
            (Some(unit), Some(tail)) => {
                if unit.abbrev {
                    tail.starts_with(unit.text.as_bytes())
                } else {
                    tail == unit.text.as_bytes()
                }
            }
        }
    }

    /// 首个桶名 `>= prefix` 的桶号。
    fn lower_bound(&self, prefix: &[u8]) -> usize {
        let (mut lo, mut hi) = (0usize, self.bucket_count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.bucket_key(mid) < prefix {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// 一串单元能读成哪些词,按词频降序。
    ///
    /// 桶按**词自己的读音键**建(`阿嬷` 建在 `a|ma`,不是规范读音的 `a|mo`),
    /// 所以一次桶扫描就能覆盖全部词条,不需要逐字展开的第二条路径。
    ///
    /// 逐字读音只在桶内做**复核**:同一个桶里的词未必都读得出这串单元,
    /// 少数还会经多个桶命中(多音字的词),靠 [`Self::legal_from`] 收口。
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
        let second = units.get(1).copied();
        let buckets = self.bucket_scan(units.len(), units[0], second);
        if let Buckets::One(bucket) = buckets {
            // 精确键查询:桶内的词按定义词长等于单元数、前两字读音也对得上,
            // 一条记录只属于一个桶,所以**不会重复**,而且桶内已按词频降序排好。
            // 去重表和排序都可以省掉——这是绝大多数查询的形态。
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
            if self.legacy {
                let mut seen = HashMap::new();
                self.collect_bucket(bucket, units, &mut out, &mut seen);
            } else if let Some((first, second)) = self.bucket_names(bucket) {
                for i in self.bucket_start(bucket)..self.bucket_end(bucket) {
                    let entry = self.at_in(bucket, i);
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
            return out;
        }
        for bucket in buckets.iter() {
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
        let out = if self.legacy {
            // 老文件不保证桶内有序,只能收集后整体排序。
            let mut out = Vec::new();
            let mut seen = HashMap::new();
            for bucket in buckets.iter() {
                self.collect_bucket(bucket, units, &mut out, &mut seen);
            }
            out.sort_by(|a, b| b.freq.cmp(&a.freq).then(a.word.cmp(b.word)));
            out
        } else {
            self.merge_buckets(&buckets, units, abbrev)
        };
        if let Some(clock) = clock {
            ext_stats::LK_NS[bin].fetch_add(
                clock.elapsed().as_nanos() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        if let Some(started) = probe_start {
            probe::add_nanos(started.elapsed().as_nanos() as u64, abbrev);
        }
        out
    }

    /// 多桶查询的 k 路归并。
    ///
    /// 每个桶内已按(词频降序, 词形升序)排好,匹配只是从桶里挑子序列,顺序不变;
    /// 于是不需要把全部命中收集起来再排序,直接从各桶当前头里挑最大的一条即可。
    /// 同一个词形的多条读音会落进不同桶,但它们的词频相同、词形相同,归并后必然
    /// 相邻,去重只要和上一条比。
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
            match out.last_mut() {
                Some(last) if last.word == taken.word => {
                    let exact = exact_units(&taken.syllables, taken.syllable_count, units);
                    let old = exact_units(last.syllables(), last.syllable_count, units);
                    if exact > old {
                        *last = taken;
                    }
                }
                _ => out.push(taken),
            }
        }
        out
    }

    /// 扫一个桶,把逐字合法的词收进 `out`(版本 1 回滚路径)。
    ///
    /// 版本 1 的文件不保证桶内有序,匹配也按逐字「全部读音」判,所以这里用
    /// 词池偏移去重后整体排序;版本 2 走 [`Self::merge_buckets`],顺序由桶内
    /// 既定排序归并得到。
    fn collect_bucket<'a>(
        &'a self,
        bucket: usize,
        units: &[Unit<'_>],
        out: &mut Vec<Match<'a>>,
        seen: &mut HashMap<usize, usize>,
    ) {
        let skip = bucket_verified(units);
        for i in self.bucket_start(bucket)..self.bucket_end(bucket) {
            let record = self.record(i);
            let entry = self.at_off(record);
            // 版本 2 的桶内匹配走 `merge_buckets`;这里只服务版本 1 的
            // 「全部读音」回滚路径。
            let Some((picked, count, abbrev)) = self.legal_from(entry.word, units, skip) else {
                continue;
            };
            if let Some(&at) = seen.get(&record.0) {
                // 多音字会经多个桶命中;保留「与按键逐字相等」更多的那个读音。
                let exact = picked[..count]
                    .iter()
                    .zip(units)
                    .filter(|(s, u)| **s == u.text)
                    .count();
                let old = out[at]
                    .syllables()
                    .iter()
                    .zip(units)
                    .filter(|(s, u)| **s == u.text)
                    .count();
                if exact > old {
                    out[at].syllables = picked;
                    out[at].syllable_count = count;
                    out[at].abbreviated = abbrev;
                }
                continue;
            }
            seen.insert(record.0, out.len());
            out.push(Match {
                word: entry.word,
                freq: entry.freq,
                syllables: picked,
                syllable_count: count,
                abbreviated: abbrev,
            });
        }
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
        let want: Vec<&str> = prefix.split('\'').filter(|part| !part.is_empty()).collect();
        if want.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for len in want.len()..=MAX_SYL {
            if out.len() >= max_visits {
                break;
            }
            let mut head = Vec::with_capacity(1 + want[0].len());
            head.push(len as u8);
            head.extend_from_slice(want[0].as_bytes());
            let candidates: Vec<usize> = if self.v4.is_some() {
                self.v4_scan(len, Unit::full(want[0]), None).iter().collect()
            } else {
                let mut list = Vec::new();
                let mut bucket = self.lower_bound(&head);
                while bucket < self.bucket_count && self.bucket_key(bucket).starts_with(&head) {
                    list.push(bucket);
                    bucket += 1;
                }
                list
            };
            for bucket in candidates {
                if out.len() >= max_visits {
                    break;
                }
                for i in self.bucket_start(bucket)..self.bucket_end(bucket) {
                    let entry = self.at_in(bucket, i);
                    if entry.word.chars().count() < want.len() || !seen.insert(entry.word) {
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
                        let mut count = 0usize;
                        for c in entry.word.chars() {
                            if count < MAX_SYL {
                                syllables[count] =
                                    readings::readings(c).first().copied().unwrap_or("");
                            }
                            count += 1;
                        }
                        out.push(Match {
                            word: entry.word,
                            freq: entry.freq,
                            syllables,
                            syllable_count: count,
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
        let len = units.len();
        if len == 0 || len >= MAX_SYL {
            return false;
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
                    return true;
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
                for i in self.bucket_start(bucket)..self.bucket_end(bucket) {
                    let word = self.at_in(bucket, i).word;
                    if probe {
                        ext_stats::RECORDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    if self.prefix_from(word, units, skip) {
                        return true;
                    }
                }
            }
        }
        false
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
    /// 布局与 `lueying-dict/scripts/experiments/pyd4_encode.py` 逐字节一致:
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
        const STRIDE: usize = 3;
        const HEAD4: usize = 64;
        let mut seen_word: HashMap<&str, u64> = HashMap::new();
        for (word, freq, _) in words {
            let slot = seen_word.entry(word.as_str()).or_insert(0);
            *slot = (*slot).max(*freq);
        }
        // 每个字的默认读音:该字在全部词键里出现次数最多的音节。
        // 例外只记「词键尾音不等于这组默认音」的少数词。
        let mut counts: HashMap<char, HashMap<&str, u32>> = HashMap::new();
        for (word, _, key) in words {
            for (c, syllable) in word.chars().zip(key.split('\'')) {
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
        for (i, (word, _, key)) in words.iter().enumerate() {
            let Some(bucket) = bucket_name_of(word, key) else {
                continue;
            };
            stored.insert(word.as_str());
            buckets.entry(bucket).or_default().push(i);
        }
        let count = stored.len();
        // 与 PYD2 的 total_weight 同口径:按记录求和,不是按词形去重。
        let total: u64 = words.iter().map(|(_, freq, _)| (*freq).max(1)).sum();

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
        let cells = lens.len() * nsyl * nsyl;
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
        let hi = (freq_max as f64).log2().max(1.0);
        let steps = ((1u32 << FREQ_BITS) - 1) as f64;
        let code = |freq: u64| -> u8 {
            if freq <= 1 {
                return 0;
            }
            (((freq as f64).log2() / hi) * steps)
                .round()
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
                    let parts: Vec<&str> = words[j].2.split('\'').collect();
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
                        let at = wide.len() as u32;
                        wide.extend_from_slice(word.as_bytes());
                        wide.push(0);
                        at
                    });
                    let base = pool.len();
                    pool.resize(base + stride, WIDE);
                    pool[base + 1] = (off & 0xFF) as u8;
                    pool[base + 2] = ((off >> 8) & 0xFF) as u8;
                }
                bits.push(exception);
                if exception {
                    let packed = tail_set.join(";");
                    let off = *tail_at.entry(packed.clone()).or_insert_with(|| {
                        let at = tails.len() as u32;
                        tails.extend_from_slice(packed.as_bytes());
                        tails.push(0);
                        at
                    });
                    exc_offsets.extend_from_slice(&off.to_le_bytes());
                    tail_count += 1;
                }
            }
        }
        let record_count = records.len();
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
        out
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
    let parts: Vec<&str> = key.split('\'').collect();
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
}
