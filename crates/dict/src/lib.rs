//! 词典:文本 / 二进制统一加载,按键排序与精确 / 签名 / 前缀查询。
//!
//! 文本行格式 `词<TAB>词频<TAB>拼音音节`,音节以 `'` 分隔(`ni'hao`)。
//! `signature` 把键折叠成"每音节首字母、zh/ch/sh 归并为 z/c/s"的简拼签名,
//! 简拼与混合输入经签名索引一次定位到连续区段,再由引擎逐音节过滤。
//!
//! 两种来源汇入同一个表示:二进制文件整体 mmap,记录/字符串池/签名表都只是
//! 该字节区间的视图;文本加载先在内存里物化成同样的布局再走同一条查询路径。
//! 因此启动只需映射,不解析、不分配 per-entry 的 String。

pub mod conditional;
pub mod gram;
pub mod lib3;
pub mod readings;
pub mod syllables;

pub use lib3::{DictError, Dictionary3, Match, PackError, Unit, Word};

static PROBE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 基准探针开关:读一次环境变量后缓存,热路径上不再 getenv。
///
/// `lib3::probe::enable()` 置位后同样打开;基准用它按需采集,不依赖进程环境。
pub fn probe_on() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    PROBE.load(std::sync::atomic::Ordering::Relaxed)
        || *ENV.get_or_init(|| std::env::var_os("LUEYING_PROBE").is_some())
}

/// 由 `lib3::probe::enable()` 调用,让基准里的 `keys` 也能走同一套计数器。
pub(crate) fn enable_probe() {
    PROBE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 临时对照开关:回退到未优化的查词路径。`LUEYING_OLD_LOOKUP=1` 时逐字复核从头开始、
/// 不做桶名担保的跳过。只用于同机 A/B 对照,测完删除。
pub fn old_lookup() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LUEYING_OLD_LOOKUP").is_some())
}

/// 单字分块 Bloom 存在位:`key` 对应的字下标与两位掩码。
///
/// `BITS` 是位图总位数(2 的幂)。字下标取 `key` 的低 `log2(BITS)` 位,掩码的两位
/// 分别取 `key` 的最低 6 位与最高 6 位,所以两次置位必然落在同一个 `u64` 里,
/// 一次取字就能判定;块小到单个 64 位字,是分块 Bloom 的极端形态(思想见
/// Lang et al., *Performance-Optimal Filtering*, VLDB 2019, §3.1,把 k 次探测
/// 限制在同一块内以换取局部性)。两位索引重合时掩码只剩一位,公式不变。
#[inline(always)]
pub(crate) fn presence_slot<const BITS: usize>(key: u32) -> (usize, u64) {
    debug_assert!(BITS.is_power_of_two() && BITS >= 64);
    let word = (key as usize & (BITS - 1)) / 64;
    // `>> 26` 恰是 u32 的高 6 位,与 `& 63` 一起覆盖键的两端。
    let mask = (1u64 << (key & 63)) | (1u64 << (key >> (u32::BITS - u64::BITS.ilog2())));
    (word, mask)
}

use std::collections::HashMap;
use std::io::Read;
use std::ops::{Deref, Range};
use std::path::Path;
use std::sync::OnceLock;

pub use gram::Gram;
use memmap2::Mmap;
pub use syllables::Fuzzy;

/// 一条词条(借用词典内部的字节区间)。
#[derive(Clone, Copy, Debug)]
pub struct Entry<'a> {
    pub word: &'a str,
    /// 音节键,`'` 分隔。
    pub key: &'a str,
    pub freq: u64,
}

/// 新格式的命中没有读音键;转成老的 `Entry` 时键统一给空串。
fn matched_entries<'a>(matches: Vec<lib3::Match<'a>>) -> Vec<Entry<'a>> {
    matches
        .into_iter()
        .map(|found| Entry {
            word: found.word,
            key: "",
            freq: found.freq,
        })
        .collect()
}

/// 二进制格式魔数:`PYD2` + 版本 1。
const MAGIC: &[u8; 8] = b"PYD2\x00\x00\x00\x01";
/// 记录字节数:word 偏移、key 偏移、词频(3×u32)+ word 长度、key 长度(2×u8)。
/// 记录按键排序,同键共用字符串池里的一份键。
const REC: usize = 14;
/// 老格式的简拼扫描上限:簇内条目再多也只看到这么多,保护首键延迟。
const SCAN_CAP: usize = 8000;
/// 签名表条目:记录下标(u32)。签名由键现算,不占字符串池。
const SIG: usize = 4;
/// 头部长度:魔数 + 条数、字符串池长(各 4 字节)。
const HEAD: usize = MAGIC.len() + 8;

/// 词典字节的来源:映射文件或内存。
pub enum Backing {
    Mapped(Mmap),
    Owned(Vec<u8>),
}

impl Deref for Backing {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Backing::Mapped(m) => m,
            Backing::Owned(v) => v,
        }
    }
}

/// 已排序的词典:记录按 (key, freq 逆序, word) 排;签名表按签名字节排。
///
/// 两种存储并存:老格式把读音键写进词典(PYD2),新格式不存读音、查询时逐字展开(PYD3)。
/// 对外仍是一个类型,查询入口按实际格式分派。
pub struct Dictionary {
    backing: Backing,
    /// 记录表区间,每个 `REC` 字节一条。
    recs: Range<usize>,
    /// 字符串池区间:词、键、签名都放这里。
    data: Range<usize>,
    /// 签名表区间,每个 `SIG` 字节一条。
    sigs: Range<usize>,
    count: usize,
    /// 词频总和(首次整句解码时算一次)。
    total: OnceLock<u64>,
    /// 新格式的查询视图;老格式为 None。
    modern: Option<crate::Dictionary3>,
}

/// 词的每个字符都要是 CJK 汉字(符号词条直接丢弃)。
fn is_hanzi(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(|c| {
            matches!(c as u32,
                0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
                | 0x20000..=0x2A6DF | 0x2A700..=0x2EBEF | 0x30000..=0x323AF)
        })
}

/// 键的音节签名字节:每音节取首字母(zh/ch/sh 的首字母恰好就是折叠后的 z/c/s)。
fn sig_bytes(key: &str) -> impl Iterator<Item = u8> + '_ {
    key.split('\'')
        .filter_map(|s| s.as_bytes().first().copied())
}

/// 键的音节签名。
pub fn signature(key: &str) -> String {
    sig_bytes(key).map(char::from).collect()
}

/// 老格式词条的读音键是否逐音节匹配用户单元。
fn entry_matches_key(key: &str, units: &[lib3::Unit<'_>]) -> bool {
    let mut parts = key.split('\'');
    units.iter().all(|unit| {
        parts.next().is_some_and(|part| {
            if unit.abbrev {
                part.starts_with(unit.text)
            } else {
                part == unit.text
            }
        })
    }) && parts.next().is_none()
}

fn push_str(data: &mut Vec<u8>, s: &str) -> u32 {
    let off = data.len() as u32;
    data.extend_from_slice(s.as_bytes());
    off
}

/// 把已排序的 `(词, 键, 词频)` 物化成二进制布局。
fn pack(raw: &[(String, String, u64)]) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(raw.len() * 20);
    let mut recs: Vec<u8> = Vec::with_capacity(raw.len() * REC);
    let mut last: Option<(&str, u32)> = None;
    for (word, key, freq) in raw {
        let wo = push_str(&mut data, word);
        // 记录已按键排序,相邻同键共用一份字符串。
        let ko = match last {
            Some((prev, off)) if prev == key => off,
            _ => push_str(&mut data, key),
        };
        last = Some((key.as_str(), ko));
        recs.extend_from_slice(&wo.to_le_bytes());
        recs.extend_from_slice(&ko.to_le_bytes());
        recs.extend_from_slice(&u32::try_from(*freq).unwrap_or(u32::MAX).to_le_bytes());
        recs.push(word.len() as u8);
        recs.push(key.len() as u8);
    }
    // 签名按字典序排,查询才能二分。
    let mut sigs: Vec<u32> = (0..raw.len() as u32).collect();
    sigs.sort_by(|&a, &b| {
        sig_bytes(&raw[a as usize].1)
            .cmp(sig_bytes(&raw[b as usize].1))
            .then(a.cmp(&b))
    });
    let mut out = Vec::with_capacity(HEAD + recs.len() + data.len() + sigs.len() * SIG);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&recs);
    out.extend_from_slice(&data);
    for idx in sigs {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    out
}

impl Dictionary {
    /// 解析文本词典。格式或音节不合法的行跳过并计数;同 (词, 键) 保留最大词频。
    pub fn from_text(text: &str) -> (Dictionary, usize) {
        let mut raw: Vec<(String, String, u64)> = Vec::new();
        let mut bad = 0usize;
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        for line in text.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split('\t');
            let (Some(word), Some(freq), Some(key)) =
                (parts.next(), parts.next().map(|s| s.trim()), parts.next())
            else {
                bad += 1;
                continue;
            };
            let Ok(freq) = freq.parse::<u64>() else {
                bad += 1;
                continue;
            };
            let word = word.trim();
            // 词库统一存规范形,查询用 `lue`/`nue` 也能命中 `lve`/`nve` 词条。
            let key = key
                .split('\'')
                .map(syllables::canonical)
                .collect::<Vec<_>>()
                .join("'");
            if !is_hanzi(word)
                || key.is_empty()
                || word.len() > u8::MAX as usize
                || key.len() > u8::MAX as usize
                || word.chars().count() != key.split('\'').count()
                || !key.split('\'').all(syllables::is_syllable)
            {
                bad += 1;
                continue;
            }
            let ident = (word.to_string(), key.clone());
            if let Some(&at) = seen.get(&ident) {
                raw[at].2 = raw[at].2.max(freq);
                continue;
            }
            seen.insert(ident, raw.len());
            raw.push((word.to_string(), key, freq));
        }
        raw.sort_by(|a, b| a.1.cmp(&b.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
        // pack 产出的字节一定合法,unwrap 安全。
        let dict = Self::from_bytes(Backing::Owned(pack(&raw))).unwrap();
        (dict, bad)
    }

    /// 打开应用随附的 PYD4 主词典。
    pub fn from_pyd4_file(path: &Path) -> std::io::Result<Self> {
        let file = std::fs::File::open(path)?;
        Self::map_pyd4(&file)
    }

    fn map_pyd4(file: &std::fs::File) -> std::io::Result<Self> {
        let mapped = unsafe { Mmap::map(file)? };
        let modern = crate::Dictionary3::from_bytes(Backing::Mapped(mapped))
            .ok_or_else(|| std::io::Error::other("PYD4 词典损坏"))?;
        Self::from_modern(modern).map(|(dict, _)| dict)
    }

    /// 打开词典:二进制则 mmap(零解析),否则按 UTF-8 文本解析。
    ///
    /// 两种二进制并存:PYD2 把读音键写进词典,PYD4 用「默认音 + 词级例外」还原。
    /// 魔数决定走哪条。PYD3 已退役,新二进制不再读它。
    pub fn from_path(path: &Path) -> std::io::Result<(Dictionary, usize)> {
        let file = std::fs::File::open(path)?;
        // 只读魔数判断格式;别把几十 MB 的二进制词典先整份读进内存,否则
        // mmap 的启动/峰值内存优势会被抵消。
        let mut magic = [0u8; lib3::MAGIC4.len()];
        let mut probe = &file;
        let count = probe.read(&mut magic)?;
        if count == magic.len() && &magic == lib3::MAGIC4 {
            return Self::map_pyd4(&file).map(|dict| (dict, 0));
        }
        // 映射失败(空文件、权限等)时走下面的整份读入。
        if count == MAGIC.len()
            && magic[..MAGIC.len()] == *MAGIC
            && let Ok(mapped) = unsafe { Mmap::map(&file) }
        {
            return Self::from_bytes(Backing::Mapped(mapped))
                .map(|d| (d, 0))
                .ok_or_else(|| std::io::Error::other("二进制词典损坏"));
        }
        let bytes = std::fs::read(path)?;
        if bytes.len() >= MAGIC.len() && &bytes[..MAGIC.len()] == MAGIC {
            return Self::from_bytes(Backing::Owned(bytes))
                .map(|d| (d, 0))
                .ok_or_else(|| std::io::Error::other("二进制词典损坏"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| std::io::Error::other("词典既非二进制也非 UTF-8 文本"))?;
        Ok(Self::from_text(&text))
    }

    /// 从二进制字节建立词典(内存来源)。魔术字决定 PYD2/PYD4。
    pub fn from_binary(bytes: &[u8]) -> Option<Dictionary> {
        if bytes.len() >= lib3::MAGIC4.len() && &bytes[..lib3::MAGIC4.len()] == lib3::MAGIC4 {
            let modern = crate::Dictionary3::from_bytes(Backing::Owned(bytes.to_vec()))?;
            return Self::from_modern(modern).ok().map(|(dict, _)| dict);
        }
        Self::from_bytes(Backing::Owned(bytes.to_vec()))
    }

    /// 从二进制布局建立视图。魔数或长度不符返回 None;空词典是合法结果。
    fn from_bytes(backing: Backing) -> Option<Dictionary> {
        // 先在借用期内算好区间,再移交所有权(否则 bytes 的借用挡住 move)。
        let layout = {
            let bytes: &[u8] = &backing;
            if bytes.len() < HEAD || &bytes[..MAGIC.len()] != MAGIC {
                None
            } else {
                // 头部两个 u32 紧随魔数:条数、字符串池长。签名表与记录等长。
                let n = |i: usize| {
                    let at = MAGIC.len() + i * 4;
                    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
                };
                let (count, data_len) = (n(0), n(1));
                let recs_at = HEAD;
                // 32 位宿主上 count 来自文件,乘法可能回绕;损坏的头
                // 必须整份拒绝,不能靠回绕后的区间碰巧通过长度检查。
                let layout = || {
                    let data_at = HEAD.checked_add(count.checked_mul(REC)?)?;
                    let sigs_at = data_at.checked_add(data_len)?;
                    let end = sigs_at.checked_add(count.checked_mul(SIG)?)?;
                    (end <= bytes.len()).then_some((
                        count,
                        recs_at..data_at,
                        data_at..sigs_at,
                        sigs_at..end,
                    ))
                };
                layout()
            }
        };
        let (count, recs, data, sigs) = layout?;
        Some(Dictionary {
            backing,
            recs,
            data,
            sigs,
            count,
            total: OnceLock::new(),
            modern: None,
        })
    }

    /// 新格式(PYD3):不存读音,查询按字展开。词条迭代仍走词表本身。
    fn from_modern(modern: crate::Dictionary3) -> std::io::Result<(Dictionary, usize)> {
        Ok((
            Dictionary {
                backing: Backing::Owned(Vec::new()),
                recs: 0..0,
                data: 0..0,
                sigs: 0..0,
                count: modern.len(),
                total: OnceLock::new(),
                modern: Some(modern),
            },
            0,
        ))
    }

    /// 是不是不存读音的新格式。
    pub fn is_modern(&self) -> bool {
        self.modern.is_some()
    }

    /// 新格式的查询视图。老格式为 None。
    pub fn modern(&self) -> Option<&crate::Dictionary3> {
        self.modern.as_ref()
    }

    /// 物化二进制格式(写盘用)。PYD3 原样复制字节(读音键只在桶名里,
    /// 重新按词条打包会有损);PYD2 从词条重新打包,输出与 `pack` 同构。
    pub fn to_binary(&self) -> Vec<u8> {
        if let Some(modern) = &self.modern {
            return modern.to_vec();
        }
        let raw: Vec<(String, String, u64)> = self
            .iter()
            .map(|e| (e.word.to_string(), e.key.to_string(), e.freq))
            .collect();
        pack(&raw)
    }

    /// 内置迷你词库(离线开发与 E2E 用)。
    pub fn builtin() -> Dictionary {
        let (dict, bad) = Self::from_text(include_str!("../../../dicts/mini.txt"));
        assert_eq!(bad, 0, "内置词库不应有坏行");
        dict
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// 按记录顺序遍历全部词条(校验、导出用)。
    ///
    /// 新格式没有读音键,`Entry::key` 给空串;要读音请用 [`Self::modern`] 的逐字查询。
    pub fn iter(&self) -> impl Iterator<Item = Entry<'_>> {
        let modern = self.modern.as_ref().map(|dict| dict.iter());
        let legacy = (modern.is_none()).then(|| (0..self.count).map(move |i| self.entry(i)));
        let mut modern = modern;
        let mut legacy = legacy;
        std::iter::from_fn(move || match (&mut modern, &mut legacy) {
            (Some(words), _) => words.next().map(|w| Entry {
                word: w.word,
                key: "",
                freq: w.freq,
            }),
            (None, Some(entries)) => entries.next(),
            (None, None) => None,
        })
    }

    fn rec(&self, i: usize) -> &[u8] {
        let at = self.recs.start + i * REC;
        &self.backing[at..at + REC]
    }

    fn entry(&self, i: usize) -> Entry<'_> {
        let r = self.rec(i);
        let u = |n: usize| u32::from_le_bytes(r[n * 4..n * 4 + 4].try_into().unwrap());
        let (wo, ko, freq) = (u(0) as usize, u(1) as usize, u(2));
        let (wl, kl) = (r[12] as usize, r[13] as usize);
        // 区间必须落在字符串池内:越界说明文件损坏,返回空串而非静默读到别处。
        let text = |off: usize, len: usize| {
            let Some(at) = self.data.start.checked_add(off) else {
                return "";
            };
            let Some(end) = at.checked_add(len) else {
                return "";
            };
            if end > self.data.end {
                return "";
            }
            std::str::from_utf8(&self.backing[at..end]).unwrap_or("")
        };
        Entry {
            word: text(wo, wl),
            key: text(ko, kl),
            freq: u64::from(freq),
        }
    }

    /// 第 i 条记录的音节键(签名比较用,复用 entry 的切片逻辑)。
    fn key_at(&self, i: usize) -> &str {
        self.entry(i).key
    }

    /// 精确键查询(全拼音节键):二分找 key 的连续区段。
    pub fn lookup_exact(&self, key: &str) -> Vec<Entry<'_>> {
        if let Some(modern) = &self.modern {
            // 新格式没有键:按「读音 → 字」反推进单元,再做逐字查询。
            return matched_entries(modern.lookup_key(key));
        }
        let start = self.partition_key(key);
        let mut out = Vec::new();
        for i in start..self.count {
            let e = self.entry(i);
            if e.key != key {
                break;
            }
            out.push(e);
        }
        out
    }

    /// 按 key 二分:首个 `key_at(i) >= key` 的下标。
    fn partition_key(&self, key: &str) -> usize {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.key_at(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// 签名表第 i 项指向的记录下标。
    fn sig_at(&self, i: usize) -> usize {
        let at = self.sigs.start + i * SIG;
        u32::from_le_bytes(self.backing[at..at + SIG].try_into().unwrap()) as usize
    }

    /// 按签名二分:首个签名 `>= sig` 的签名表位置。
    fn partition_sig(&self, sig: &str) -> usize {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let idx = self.sig_at(mid);
            if idx < self.count && sig_bytes(self.key_at(idx)).lt(sig.bytes()) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// 按用户单元查词:老格式按键匹配,新格式逐字展开。
    ///
    /// 两种格式的返回值只差读音的来源:老格式直接用词条的读音键,新格式用逐字
    /// 判据选出的读音。调用方不该关心词典里存了什么。
    pub fn lookup(&self, units: &[lib3::Unit<'_>]) -> Vec<lib3::Match<'_>> {
        if let Some(modern) = &self.modern {
            return modern.lookup(units);
        }
        let key: String = units
            .iter()
            .map(|unit| unit.text)
            .collect::<Vec<_>>()
            .join("'");
        let entries: Vec<Entry<'_>> = if units.iter().any(|unit| unit.abbrev) {
            self.lookup_sig(&signature(&key), SCAN_CAP)
                .into_iter()
                .filter(|entry| entry_matches_key(entry.key, units))
                .collect()
        } else {
            self.lookup_exact(&key)
        };
        let abbrev = units.iter().any(|unit| unit.abbrev);
        let mut out: Vec<lib3::Match<'_>> = entries
            .into_iter()
            .map(|entry| {
                let mut syllables = [""; lib3::MAX_SYL];
                let mut count = 0usize;
                for part in entry.key.split('\'') {
                    if count < lib3::MAX_SYL {
                        syllables[count] = part;
                    }
                    count += 1;
                }
                lib3::Match {
                    word: entry.word,
                    freq: entry.freq,
                    syllables,
                    syllable_count: count,
                    abbreviated: abbrev,
                }
            })
            .collect();
        out.sort_by(|a, b| b.freq.cmp(&a.freq).then(a.word.cmp(b.word)));
        out
    }

    /// 签名查询:返回该签名的连续区段(调用方再逐音节过滤),最多 `max_visits` 条。
    pub fn lookup_sig(&self, sig: &str, max_visits: usize) -> Vec<Entry<'_>> {
        if let Some(modern) = &self.modern {
            // 简拼签名在新格式里本身就是查询:每个音节字母是一个缩写单元。
            return matched_entries(modern.lookup_sig(sig, max_visits));
        }
        let mut out = Vec::new();
        for i in self.partition_sig(sig)..self.count {
            let idx = self.sig_at(i);
            if idx >= self.count || out.len() >= max_visits {
                break;
            }
            let entry = self.entry(idx);
            if !sig_bytes(entry.key).eq(sig.bytes()) {
                break;
            }
            out.push(entry);
        }
        out
    }

    /// 键前缀查询(前缀以 `'` 结尾保证音节边界),最多 `max_visits` 条。
    pub fn lookup_prefix(&self, prefix: &str, max_visits: usize) -> Vec<Entry<'_>> {
        if let Some(modern) = &self.modern {
            return matched_entries(modern.lookup_prefix(prefix, max_visits));
        }
        let start = self.partition_key(prefix);
        let mut out = Vec::new();
        for i in start..self.count {
            let e = self.entry(i);
            if !e.key.starts_with(prefix) || out.len() >= max_visits {
                break;
            }
            out.push(e);
        }
        out
    }

    /// 是否存在以这串单元开头的更长词(建图剪枝用)。
    pub fn may_extend(&self, units: &[lib3::Unit<'_>]) -> bool {
        if let Some(modern) = &self.modern {
            return modern.has_extension(units);
        }
        let key: String = units
            .iter()
            .map(|unit| unit.text)
            .collect::<Vec<_>>()
            .join("'");
        if units.iter().any(|unit| unit.abbrev) {
            self.has_sig_prefix(&signature(&key))
        } else {
            self.has_key_prefix(&format!("{key}'"))
        }
    }

    /// 是否存在以 `prefix` 开头的键(整句建图的剪枝用,不取词条)。
    pub fn has_key_prefix(&self, prefix: &str) -> bool {
        if let Some(modern) = &self.modern {
            return modern.has_key_prefix(prefix);
        }
        let i = self.partition_key(prefix);
        i < self.count && self.key_at(i).starts_with(prefix)
    }

    /// 是否存在以 `prefix` 开头的签名(简拼混合输入建图剪枝用)。
    pub fn has_sig_prefix(&self, prefix: &str) -> bool {
        if let Some(modern) = &self.modern {
            return modern.has_sig_prefix(prefix);
        }
        let at = self.partition_sig(prefix);
        at < self.count && {
            let idx = self.sig_at(at);
            idx < self.count
                && sig_bytes(self.key_at(idx))
                    .take(prefix.len())
                    .eq(prefix.bytes())
        }
    }

    /// 词频总和(每个词条至少按 1 计),用于把词频归一成对数概率。
    pub fn total_weight(&self) -> u64 {
        if let Some(modern) = &self.modern {
            return modern.total_weight();
        }
        *self
            .total
            .get_or_init(|| self.iter().map(|e| e.freq.max(1)).sum())
    }
}

#[cfg(test)]
mod presence_tests {
    use super::presence_slot;

    /// 两位分别来自最低 6 位与最高 6 位,块由中间位决定。
    #[test]
    fn presence_slot_uses_both_key_ends() {
        const BITS: usize = 1 << 23;
        let key = 0x1234_5678u32;
        let (word, mask) = presence_slot::<BITS>(key);
        assert_eq!(word, (key as usize & (BITS - 1)) / 64);
        assert_eq!(mask, (1u64 << (key & 63)) | (1u64 << (key >> 26)));
        assert_eq!(mask.count_ones(), 2);

        // 只翻高 6 位里的最低位:字不变,第二位变。
        let (same_word, other) = presence_slot::<BITS>(key ^ (1 << 26));
        assert_eq!(same_word, word);
        assert_ne!(other, mask);

        // 低 6 位与高 6 位相同:两个索引重合,掩码只剩一位。
        let coincident = (5u32 << 26) | 5;
        let (_, single) = presence_slot::<BITS>(coincident);
        assert_eq!(single, 1 << 5);
        assert_eq!(single.count_ones(), 1);

        // 空键落在第 0 字的第 0 位。
        assert_eq!(presence_slot::<BITS>(0), (0, 1));
    }
}
pub mod v1;
