//! 掠影搭配表 `LYCL` v2:mmap 零解析,按词对指纹二分查 PMI 分值。
//!
//! 文件布局(小端):16 字节头(`LYCL` + 版本 u32 + 条数 u32 + 保留 u32),随后是按
//! 指纹升序排列的 `count` 个 u32 指纹,再是同序的 `count` 个 u8 分值。指纹是词对
//! `left\0right` 的 FNV-1a 64 位哈希取高 32 位;分值 `q` 表示 `q / 42.5`,即 0~6
//! 线性量化到 0~255。构建端是 `dict/scripts/collocate.py`。
//!
//! LYCL 只提供左右搭配。可选的同目录 LYCM 提供字符、词对与真实边界分。

use crate::conditional::{self, ConditionalModel};
use crate::presence_slot;
use std::fs::File;
use std::io;
use std::path::Path;

use memmap2::Mmap;

/// 魔数 `LYCL`(Lueying Collocation)。
const MAGIC: &[u8; 4] = b"LYCL";
/// 格式版本。v1(u64 哈希加 i16 分值)已废弃,读到即拒绝。
const VERSION: u32 = 2;
/// 头部 16 字节:魔数、版本、条数、保留字段各 4 字节。
const HEADER_LEN: usize = 16;
/// 每条记录 5 字节:u32 指纹加 u8 分值。
const RECORD_LEN: usize = 5;
/// 指纹高 16 位分桶:桶表把二分限制在同一桶内,结果与全表二分逐位相同。
const BUCKET_BITS: u32 = 16;
/// 指纹存在位图的位数(2^23 位,1 MB)。绝大多数查询落在空位上,直接返回,不必进入分桶二分。
/// 位图只是预筛:可能误报,但不会漏掉在表的指纹——放行后仍走精确二分,结果不变。
/// 每个指纹在同一个 `u64` 里置两位(见 [`presence_slot`])。
const PRESENT_BITS: u32 = 23;
/// 位图总位数(2 的幂),也是 [`presence_slot`] 的编译期块参数。
const PRESENT_LEN: usize = 1 << PRESENT_BITS;
/// 分值量化尺度:0~6 映射到 0~255。
const SCORE_SCALE: f64 = 255.0 / 6.0;
/// 调用方取的前文尾长(字数)。构建端只收左词不超过 3 字的词对(`MAX_LEFT`),
/// 更长的前文只会逐级缩短后再查,多取无益。
pub const CONTEXT_CHARS: usize = 3;
/// 右边界最多尝试的开头词长(字数)。候选尾词与右侧开头词的词对通常很短。
const RIGHT_WORDS: usize = 4;
/// FNV-1a 64 位的偏移基与素数。
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

/// 左搭配的预哈希种子(§6.1):前文尾最多三个后缀的 FNV 状态,从长到短排列。
///
/// `len == 0` 表示句首:整条前文都不加分。只覆盖最多 [`CONTEXT_CHARS`] 个字的尾历史;
/// 更长的前文请继续用 [`Gram::left_transition`],它会逐级查更多后缀。
#[derive(Clone, Copy)]
pub struct LeftSeeds {
    pub seeds: [u64; 3],
    pub len: u8,
}

/// True if there is no written clause before the insertion point.
pub fn at_clause_start(context: &str) -> bool {
    let tail = context.trim_end_matches([
        ' ', '\t', '\u{3000}', '“', '‘', '「', '『', '（', '(', '【', '[', '《',
    ]);
    tail.is_empty() || tail.ends_with(['。', '！', '？', '!', '?', '\n', '\r'])
}

/// 可选条件模型 `conditional.bin` 的加载状态。
///
/// 缺失与损坏都安全退回 LYCL 标量查询,但诊断与状态上报必须区分:
/// 缺失是发行包没带可选资产,损坏是资产存在但不可用。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConditionalLoadStatus {
    /// 同目录没有 `conditional.bin`。
    #[default]
    Missing,
    /// `conditional.bin` 存在,但格式或校验失败,已退回 LYCL。
    Corrupt,
    /// 条件模型已加载。
    Loaded,
}

impl ConditionalLoadStatus {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Corrupt => "corrupt",
            Self::Loaded => "loaded",
        }
    }

    pub fn is_loaded(self) -> bool {
        matches!(self, Self::Loaded)
    }
}

/// 同目录 `conditional.lyci` 的加载状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConditionalIndexStatus {
    /// 同目录没有 `conditional.lyci`,继续走 v1 标量查询。
    #[default]
    Missing,
    /// `conditional.lyci` 存在,但版本、长度或校验失败,继续走 v1 标量查询。
    Corrupt,
    /// 索引已映射并通过校验。
    Loaded,
}

impl ConditionalIndexStatus {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Corrupt => "corrupt",
            Self::Loaded => "loaded",
        }
    }

    pub fn is_loaded(self) -> bool {
        matches!(self, Self::Loaded)
    }
}

/// 只读打开的搭配表。
pub struct Gram {
    conditional: Option<ConditionalModel>,
    conditional_status: ConditionalLoadStatus,
    conditional_index: ConditionalIndexStatus,
    mmap: Mmap,
    count: usize,
    /// `buckets[b]` 是指纹高位不小于 `b` 的第一条记录的下标(末项为 `count`)。
    buckets: Vec<u32>,
    /// 指纹存在位图:每个 32 位指纹在同一个 `u64` 里占两位(见 [`presence_slot`])。
    present: Vec<u64>,
}

impl Gram {
    /// 打开搭配表;魔数、版本或长度不符时返回错误,调用方按「无搭配表」降级。
    /// 同目录可选的条件模型/索引缺失或损坏时仍成功返回,只是状态不同。
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut gram = Self::open_collocation(path)?;
        let model_path = path.with_file_name("conditional.bin");
        match ConditionalModel::open(&model_path) {
            Ok(model) => gram.set_conditional(model),
            Err(error) => {
                gram.conditional_status = if error.kind() == io::ErrorKind::NotFound {
                    ConditionalLoadStatus::Missing
                } else {
                    ConditionalLoadStatus::Corrupt
                };
            }
        }
        Ok(gram)
    }

    fn set_conditional(&mut self, model: ConditionalModel) {
        self.conditional_index = match model.index_status() {
            conditional::IndexStatus::Missing => ConditionalIndexStatus::Missing,
            conditional::IndexStatus::Corrupt => ConditionalIndexStatus::Corrupt,
            conditional::IndexStatus::Loaded => ConditionalIndexStatus::Loaded,
        };
        self.conditional_status = ConditionalLoadStatus::Loaded;
        self.conditional = Some(model);
    }

    pub fn conditional(&self) -> Option<&ConditionalModel> {
        self.conditional.as_ref()
    }

    /// `conditional.bin` 的加载状态;缺失与损坏都退回 LYCL。
    pub fn conditional_status(&self) -> ConditionalLoadStatus {
        self.conditional_status
    }

    /// `conditional.lyci` 的加载状态;没有条件模型时也报告缺失。
    pub fn conditional_index_status(&self) -> ConditionalIndexStatus {
        self.conditional_index
    }

    /// 条件模型已加载且索引可用。
    pub fn has_conditional_index(&self) -> bool {
        self.conditional.is_some() && self.conditional_index.is_loaded()
    }

    /// 已加载条件模型的内容修订;未加载时为 `None`。
    pub fn conditional_revision(&self) -> Option<u64> {
        self.conditional.as_ref().map(|model| model.revision)
    }

    pub fn with_conditional(mut self, model: ConditionalModel) -> Self {
        self.set_conditional(model);
        self
    }

    /// Explicit ablation / old bundles. Never infer a clause end from input length.
    pub fn open_collocation(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        // SAFETY:mmap 期间文件内容不得被改写。模型按版本目录整体替换
        // (写 `<name>.incoming` 后 rename),映射的 inode 内容不变。
        let mmap = unsafe { Mmap::map(&file)? };
        let bytes: &[u8] = &mmap;
        if bytes.len() < HEADER_LEN || !bytes.starts_with(MAGIC) {
            return Err(io::Error::other("不是掠影搭配表"));
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if version != VERSION {
            return Err(io::Error::other(format!(
                "不支持的掠影搭配表版本: {version}"
            )));
        }
        let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let expected = count
            .checked_mul(RECORD_LEN)
            .and_then(|n| n.checked_add(HEADER_LEN));
        if expected != Some(bytes.len()) {
            return Err(io::Error::other(format!(
                "掠影搭配表长度不符: 实际 {} 字节, 条数 {count}",
                bytes.len()
            )));
        }
        let mut gram = Self {
            conditional: None,
            conditional_status: ConditionalLoadStatus::Missing,
            conditional_index: ConditionalIndexStatus::Missing,
            mmap,
            count,
            buckets: Vec::new(),
            present: Vec::new(),
        };
        gram.buckets = gram.bucket_table();
        gram.present = gram.present_bits();
        Ok(gram)
    }

    fn present_bits(&self) -> Vec<u64> {
        let mut bits = vec![0u64; PRESENT_LEN / 64];
        for at in 0..self.count {
            let (word, mask) = presence_slot::<PRESENT_LEN>(self.fingerprint_at(at));
            bits[word] |= mask;
        }
        bits
    }

    /// 指纹升序,按高位分桶建表:每桶的下标区间即全表二分的一段前缀。
    fn bucket_table(&self) -> Vec<u32> {
        let size = 1usize << BUCKET_BITS;
        let mut table = Vec::with_capacity(size + 1);
        let mut at = 0;
        for bucket in 0..=size {
            while at < self.count
                && ((self.fingerprint_at(at) >> (32 - BUCKET_BITS)) as usize) < bucket
            {
                at += 1;
            }
            table.push(at as u32);
        }
        table
    }

    /// 第 `idx` 条的指纹。
    fn fingerprint_at(&self, idx: usize) -> u32 {
        let at = HEADER_LEN + idx * 4;
        u32::from_le_bytes(self.mmap[at..at + 4].try_into().unwrap())
    }

    /// 第 `idx` 条的分值。分值区紧跟在全部指纹之后。
    fn score_at(&self, idx: usize) -> f64 {
        f64::from(self.mmap[HEADER_LEN + self.count * 4 + idx]) / SCORE_SCALE
    }

    /// 二分查找词对 `(left, right)` 的分值;未收录返回 `None`。
    fn find(&self, left: &str, right: &str) -> Option<f64> {
        self.find_fingerprint(fingerprint(left, right))
    }

    /// 按指纹查分值:先过存在位图,再在目标所在的桶内二分。
    #[inline]
    fn find_fingerprint(&self, target: u32) -> Option<f64> {
        let (word, mask) = presence_slot::<PRESENT_LEN>(target);
        if self.present[word] & mask != mask {
            return None;
        }
        self.find_fingerprint_after_present(target)
    }

    /// 已确认存在位图命中后的精确查询:只在目标所在的桶内二分。
    #[inline]
    fn find_fingerprint_after_present(&self, target: u32) -> Option<f64> {
        // 下界二分:第一个指纹不小于目标的位置。只在目标所在的桶内找。
        let bucket = (target >> (32 - BUCKET_BITS)) as usize;
        let (mut lo, mut hi) = (
            self.buckets[bucket] as usize,
            self.buckets[bucket + 1] as usize,
        );
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.fingerprint_at(mid) < target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        (lo < self.count && self.fingerprint_at(lo) == target).then(|| self.score_at(lo))
    }

    /// Whether the table directly attests this word boundary, without suffix or sentence-end backoff.
    pub fn attests_pair(&self, left: &str, right: &str) -> bool {
        right != "$" && self.find(left, right).is_some_and(|score| score > 0.0)
    }

    /// 候选尾词与右侧开头词的搭配分。只接受右侧已确认的非空正文;
    /// 从右侧开头逐字取前缀查表,取最高分。标点开头不会伪造搭配。
    ///
    /// 右文与左文始终分开查询:这里从不把右文拼进左文上下文。
    pub fn right_boundary_score(&self, tail: &str, right: &str) -> f64 {
        let right = right.trim_start_matches([' ', '\t', '\u{3000}', '\n', '\r']);
        if tail.is_empty() || right.is_empty() {
            return 0.0;
        }
        let mut best = 0.0f64;
        let mut ends: Vec<usize> = right
            .char_indices()
            .skip(1)
            .map(|(at, _)| at)
            .take(RIGHT_WORDS.saturating_sub(1))
            .collect();
        // 完整右侧开头词也要查:两字词只有一个内部边界,不能漏掉全文。
        if ends.last().copied() != Some(right.len()) {
            ends.push(right.len());
        }
        for at in ends {
            let prefix = &right[..at];
            if let Some(score) = self.find(tail, prefix) {
                best = best.max(score);
            }
        }
        best
    }

    /// 公共兼容入口:接受任意长度的前文,逐级缩短各查一次("非常喜欢" 依次查
    /// "非常喜欢"、"常喜欢"、"喜欢"、"欢")。解码器走 [`Self::prepare_left`]。
    pub fn left_transition(&self, context: &str, word: &str) -> f64 {
        if at_clause_start(context) {
            return 0.0;
        }
        let shorter = context.char_indices().map(|(i, _)| &context[i..]);

        shorter
            .filter_map(|ctx| self.find(ctx, word))
            .fold(0.0, f64::max)
    }

    /// 由前文尾算出左搭配种子:句首返回 `len == 0`,否则按原有从长到短的顺序算
    /// 最多 [`CONTEXT_CHARS`] 个后缀的 FNV。每个 seed 已含分隔符 `\0`。
    ///
    /// 只服务于解码器已经截取为 [`CONTEXT_CHARS`] 个字的 `History.suffix`;更长的前文
    /// 在这条固定三后缀接口下会少查后缀,必须继续走 [`Self::left_transition`]。
    pub fn prepare_left(context: &str) -> LeftSeeds {
        debug_assert!(
            context.chars().count() <= CONTEXT_CHARS,
            "prepare_left 只接受截断后的尾历史: {context:?}"
        );
        if at_clause_start(context) {
            return LeftSeeds {
                seeds: [0; 3],
                len: 0,
            };
        }
        let mut seeds = [0u64; 3];
        let mut len = 0;
        // 从长到短:与 `left_transition` 的 `char_indices()` 顺序一致。
        for (at, _) in context.char_indices().take(CONTEXT_CHARS) {
            seeds[len] = left_seed(&context[at..]);
            len += 1;
        }
        LeftSeeds {
            seeds,
            len: len as u8,
        }
    }

    /// 用预哈希种子查左搭配。与 [`Self::left_transition`] 在同一个截断后缀上逐位相同:
    /// 同一次 `fold(0.0, f64::max)`,同样的查询顺序。
    pub fn left_prepared(&self, left: LeftSeeds, word: &str) -> f64 {
        let mut best = 0.0f64;
        for &seed in &left.seeds[..usize::from(left.len)] {
            let mut hash = seed;
            for &b in word.as_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(FNV_PRIME);
            }
            if let Some(score) = self.find_fingerprint((hash >> 32) as u32) {
                best = best.max(score);
            }
        }
        best
    }

    /// 批量版 [`Self::left_prepared`]:每条 seed 的输出与单独调用
    /// `left_prepared(LeftSeeds { seeds: [seed, 0, 0], len: 1 }, word)` 逐位相同。
    ///
    /// 8 条独立 FNV 链并行展开,隐藏 `imul` 延迟;指纹算完后先预取存在位图所在的
    /// cacheline,只有位图命中的指纹才进入分桶二分。
    pub fn left_prepared_batch(&self, seeds: &[u64], word: &str, out: &mut [f64]) {
        assert_eq!(out.len(), seeds.len());
        let bytes = word.as_bytes();
        let mut at = 0;
        while at < seeds.len() {
            let remaining = seeds.len() - at;
            if remaining >= 8 {
                let (mut h0, mut h1, mut h2, mut h3) =
                    (seeds[at], seeds[at + 1], seeds[at + 2], seeds[at + 3]);
                let (mut h4, mut h5, mut h6, mut h7) =
                    (seeds[at + 4], seeds[at + 5], seeds[at + 6], seeds[at + 7]);
                for &b in bytes {
                    hash_step(&mut h0, b);
                    hash_step(&mut h1, b);
                    hash_step(&mut h2, b);
                    hash_step(&mut h3, b);
                    hash_step(&mut h4, b);
                    hash_step(&mut h5, b);
                    hash_step(&mut h6, b);
                    hash_step(&mut h7, b);
                }
                let prints = [
                    (h0 >> 32) as u32,
                    (h1 >> 32) as u32,
                    (h2 >> 32) as u32,
                    (h3 >> 32) as u32,
                    (h4 >> 32) as u32,
                    (h5 >> 32) as u32,
                    (h6 >> 32) as u32,
                    (h7 >> 32) as u32,
                ];
                for &target in &prints {
                    prefetch_present(&self.present, target);
                }
                for (offset, &target) in prints.iter().enumerate() {
                    out[at + offset] = self.lookup_present(target);
                }
                at += 8;
            } else if remaining >= 4 {
                let (mut h0, mut h1, mut h2, mut h3) =
                    (seeds[at], seeds[at + 1], seeds[at + 2], seeds[at + 3]);
                for &b in bytes {
                    hash_step(&mut h0, b);
                    hash_step(&mut h1, b);
                    hash_step(&mut h2, b);
                    hash_step(&mut h3, b);
                }
                let prints = [
                    (h0 >> 32) as u32,
                    (h1 >> 32) as u32,
                    (h2 >> 32) as u32,
                    (h3 >> 32) as u32,
                ];
                for &target in &prints {
                    prefetch_present(&self.present, target);
                }
                for (offset, &target) in prints.iter().enumerate() {
                    out[at + offset] = self.lookup_present(target);
                }
                at += 4;
            } else {
                for offset in 0..remaining {
                    let mut hash = seeds[at + offset];
                    for &b in bytes {
                        hash_step(&mut hash, b);
                    }
                    out[at + offset] = self.lookup_present((hash >> 32) as u32);
                }
                at += remaining;
            }
        }
    }

    /// 走批量路径的位图查询:先看存在位图,命中才二分;未命中返回 `0.0`。
    #[inline]
    fn lookup_present(&self, target: u32) -> f64 {
        self.find_fingerprint(target).unwrap_or(0.0)
    }
}

/// FNV-1a 单步:异或字节后乘素数。
#[inline(always)]
fn hash_step(hash: &mut u64, byte: u8) {
    *hash ^= u64::from(byte);
    *hash = hash.wrapping_mul(FNV_PRIME);
}

/// 预取存在位图里目标指纹所在的 cacheline。
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn prefetch_present(present: &[u64], target: u32) {
    let (word, _) = presence_slot::<PRESENT_LEN>(target);
    debug_assert!(word < present.len());
    // SAFETY:`_mm_prefetch` 只提示地址,不读取也不要求地址有效;这里地址仍在
    // `present` 的分配范围内,越界风险为零。
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch(present.as_ptr().add(word) as *const i8, _MM_HINT_T0);
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline(always)]
fn prefetch_present(_present: &[u64], _target: u32) {}

/// 左文后缀的 FNV 状态,已乘过分隔符 `\0` 的素数。
fn left_seed(left: &str) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in left.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    // 分隔符 `\0` 异或为 0,只需再乘一次素数。
    hash.wrapping_mul(FNV_PRIME)
}

/// 词对指纹:`left\0right` 的 FNV-1a 64 位哈希取高 32 位,与构建端一致。
fn fingerprint(left: &str, right: &str) -> u32 {
    let mut hash = left_seed(left);
    for &b in right.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    (hash >> 32) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 量化误差不超过半格,测试容差取一整格。
    const STEP: f64 = 1.0 / SCORE_SCALE;

    /// 测试表:16 字节头 + 升序指纹 + 同序量化分值。所有夹具共用同一份构造。
    fn gram_bytes(pairs: &[(&str, &str, f64)]) -> Vec<u8> {
        let mut pairs: Vec<_> = pairs.to_vec();
        pairs.sort_by_key(|&(l, r, _)| fingerprint(l, r));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        for &(l, r, _) in &pairs {
            bytes.extend_from_slice(&fingerprint(l, r).to_le_bytes());
        }
        for &(_, _, s) in &pairs {
            bytes.push((s * SCORE_SCALE).round() as u8);
        }
        bytes
    }

    /// 每个夹具一个基于进程号与线程号的独立临时文件:测试并行时互不覆盖,文件名也不含
    /// Windows 非法字符(线程名里的 `::`)。内容由 [`gram_bytes`] 写入。
    fn temp_gram(tag: &str, pairs: &[(&str, &str, f64)]) -> std::path::PathBuf {
        let thread: String = format!("{:?}", std::thread::current().id())
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let path = std::env::temp_dir().join(format!(
            "lueying-gram-{tag}-{}-{thread}.bin",
            std::process::id()
        ));
        std::fs::write(&path, gram_bytes(pairs)).unwrap();
        path
    }

    #[test]
    fn test_fingerprint_matches_builder() {
        // 与 scripts/collocate.py 的 `fingerprint("人工\0智能")` 取值一致。
        assert_eq!(fingerprint("人工", "智能"), 0x4d7c_8ed6);
        assert_ne!(fingerprint("吃", "药"), fingerprint("人工", "智能"));
    }

    #[test]
    fn test_collocation_table() {
        let pairs = [("人工", "智能", 2.5), ("吃", "药", 1.8), ("不错", "$", 0.9)];
        let test_path = temp_gram("collocation", &pairs);

        let gram = Gram::open(&test_path).expect("open collocation table");
        assert!((gram.left_transition("人工", "智能") - 2.5).abs() < STEP);
        assert!((gram.left_transition("吃", "药") - 1.8).abs() < STEP);
        assert!(gram.attests_pair("人工", "智能"));
        assert!(!gram.attests_pair("前面人工", "智能"));
        assert!(!gram.attests_pair("天气", "不错"));
        assert!(!gram.attests_pair("不错", "$"));
        assert!((gram.left_transition("前面人工", "智能") - 2.5).abs() < STEP);
        assert_eq!(gram.left_transition("陌生", "搭配"), 0.0);

        assert_eq!(gram.left_transition("天气", "不错"), 0.0);
        assert_eq!(gram.left_transition("上一句。 “", "不错"), 0.0);
        assert_eq!(gram.left_transition("上一句\n  ", "不错"), 0.0);
        assert_eq!(gram.left_transition("上一句。天气", "不错"), 0.0);

        let _ = std::fs::remove_file(test_path);
    }

    /// 分块 Bloom 双位过滤:原同位、第二位不同直接拒绝;两位都同仍须精确二分;
    /// 两个位索引重合时掩码只剩一位;真实在表的词照常命中。
    #[test]
    fn presence_filter_uses_two_bits_per_key() {
        // 前三对是已有夹具;最后一对的低 6 位与高 6 位同为 40(位索引重合)。
        let pairs = [
            ("人工", "智能", 2.5),
            ("吃", "药", 1.8),
            ("不错", "$", 0.9),
            ("搭配", "重合10", 1.5),
        ];
        let coincident = fingerprint("搭配", "重合10");
        assert_eq!(coincident & 63, coincident >> 26);
        let path = temp_gram("presence", &pairs);
        let gram = Gram::open(&path).unwrap();
        let present_hits = |key: u32| {
            let (word, mask) = presence_slot::<PRESENT_LEN>(key);
            gram.present[word] & mask == mask
        };

        // 真实在表:两位都置位,精确二分给回量化后的分值。
        for &(left, right, score) in &pairs {
            let key = fingerprint(left, right);
            assert!(present_hits(key), "{left}+{right}");
            assert!((gram.find(left, right).unwrap() - score).abs() < STEP);
        }
        // 位索引重合时掩码只有一位,真实分值仍照常命中。
        let (word, mask) = presence_slot::<PRESENT_LEN>(coincident);
        assert_eq!(mask.count_ones(), 1);
        assert_eq!(gram.present[word] & mask, mask);

        let key = fingerprint("人工", "智能");
        // 原同位(低 23 位:字与第一位都不变),只翻高 6 位的末位:直接拒绝。
        let low_bits = (PRESENT_LEN - 1) as u32;
        let other = key ^ (1 << 26);
        assert_eq!(other & low_bits, key & low_bits);
        assert_ne!(other >> 26, other & 63);
        assert!(!present_hits(other));
        assert!(gram.find_fingerprint(other).is_none());

        // 第 23 位既不进字索引也不进两位索引:两位都同,位图放行,
        // 仍必须走精确二分并如实报告未收录。
        let alias = key ^ (1 << 23);
        assert!(pairs.iter().all(|&(l, r, _)| fingerprint(l, r) != alias));
        assert!(present_hits(alias));
        assert!(gram.find_fingerprint(alias).is_none());

        let _ = std::fs::remove_file(path);
    }

    /// §6.1:预哈希种子与旧入口在截断尾历史上逐位相同。
    #[test]
    fn prepared_left_matches_left_transition() {
        let pairs = [
            ("人工", "智能", 2.5),
            ("工", "智能", 1.2),
            ("人", "智能", 0.4),
            ("人工", "药", 0.8),
            ("工", "药", 3.1),
            ("不错", "$", 0.9),
        ];
        let path = temp_gram("prepared_left", &pairs);
        let gram = Gram::open(&path).expect("open");
        // 句首、单字到三字的尾历史(含标点开头)都要逐位相同。
        for context in ["", "人", "人工", "说人工", "。", "。人工", "“人工"] {
            let seeds = Gram::prepare_left(context);
            for word in ["智能", "药", "不错", "陌生", "一", "智能药"] {
                assert_eq!(
                    gram.left_prepared(seeds, word).to_bits(),
                    gram.left_transition(context, word).to_bits(),
                    "{context:?} + {word:?}"
                );
            }
        }
        // 句首不加分:len 为 0(尾历史最多三个字,句首判断只看最末标点)。
        assert_eq!(Gram::prepare_left("。").len, 0);
        assert_eq!(Gram::prepare_left("。 ").len, 0);
        assert_eq!(Gram::prepare_left("").len, 0);
        assert_eq!(Gram::prepare_left("人工").len, 2);
        // 每个 seed 只算一次,单个 seed 的查询(批量矩阵的单元)与直接查表逐位相同。
        let seeds = Gram::prepare_left("说人工");
        for word in ["智能", "药", "陌生"] {
            let single = LeftSeeds {
                seeds: [seeds.seeds[0], 0, 0],
                len: 1,
            };
            assert_eq!(
                gram.left_prepared(single, word).to_bits(),
                gram.find("说人工", word).unwrap_or(0.0).to_bits(),
                "{word:?}"
            );
        }
        let _ = std::fs::remove_file(path);
    }

    /// 批量左搭配与逐条单 seed 查询逐位相同:8/4/标量尾部与多长度都覆盖。
    #[test]
    fn left_prepared_batch_matches_single_queries() {
        let pairs = [
            ("人工", "智能", 2.5),
            ("工", "智能", 1.2),
            ("人", "智能", 0.4),
            ("人工", "药", 0.8),
            ("工", "药", 3.1),
            ("不错", "$", 0.9),
            ("说人工", "智能", 1.7),
        ];
        let path = temp_gram("left_batch", &pairs);
        let gram = Gram::open(&path).expect("open");
        // 命中与未命中的 seed 混在同一个批次里。
        let mut seeds = Vec::new();
        for context in ["人工", "说人工", "工", "人", "陌生", "。"] {
            let prepared = Gram::prepare_left(context);
            seeds.extend_from_slice(&prepared.seeds[..usize::from(prepared.len)]);
        }
        seeds.extend([0, 1, u64::MAX, 0x9e37_79b9_7f4a_7c15]);
        let mut state = 0x1234_5678_9abc_def0u64;
        while seeds.len() < 65 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            seeds.push(state);
        }
        for len in [0usize, 1, 3, 7, 8, 9, 17, 65] {
            let part = &seeds[..len];
            let mut out = vec![f64::NAN; len];
            gram.left_prepared_batch(part, "智能", &mut out);
            for (at, &seed) in part.iter().enumerate() {
                let single = LeftSeeds {
                    seeds: [seed, 0, 0],
                    len: 1,
                };
                assert_eq!(
                    out[at].to_bits(),
                    gram.left_prepared(single, "智能").to_bits(),
                    "len={len} at={at}"
                );
            }
        }
        // 未命中词的每个 seed 也必须给 0。
        let mut out = vec![f64::NAN; 9];
        gram.left_prepared_batch(&seeds[..9], "陌生", &mut out);
        for (at, &seed) in seeds[..9].iter().enumerate() {
            let single = LeftSeeds {
                seeds: [seed, 0, 0],
                len: 1,
            };
            assert_eq!(
                out[at].to_bits(),
                gram.left_prepared(single, "陌生").to_bits(),
                "陌生命题 at={at}"
            );
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn right_boundary_uses_only_the_right_side() {
        let pairs = [("公式", "计算", 2.5), ("公示", "已经", 0.5)];
        let path = temp_gram("right_boundary", &pairs);
        let gram = Gram::open(&path).expect("open");
        assert!(gram.right_boundary_score("公式", "计算结果如下") > 2.0);
        assert_eq!(gram.right_boundary_score("公式", "。计算结果"), 0.0);
        assert_eq!(gram.right_boundary_score("公式", "  "), 0.0);
        assert_eq!(gram.right_boundary_score("公示", "计算结果如下"), 0.0);
        let _ = std::fs::remove_file(path);
    }

    /// 每个资产夹具一个唯一临时目录,测试并行时互不覆盖。
    fn temp_asset_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lueying-gram-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 一张最小的 LYCL:一对可查询的词对。
    fn write_collocation(path: &Path) {
        let pairs = [("人工", "智能", 2.5)];
        std::fs::write(path, gram_bytes(&pairs)).unwrap();
    }

    /// 一张最小的 LYCM v1。
    fn write_conditional(path: &Path, rows: &[(u64, [i16; 2])]) {
        use crate::conditional::{MAGIC as LYCM_MAGIC, SLOT, checksum, slot};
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
        let mut bytes = Vec::with_capacity(24 + body.len());
        bytes.extend_from_slice(LYCM_MAGIC);
        bytes.extend_from_slice(&(slots as u64).to_le_bytes());
        bytes.extend_from_slice(&checksum(&body).to_le_bytes());
        bytes.extend_from_slice(&body);
        std::fs::write(path, &bytes).unwrap();
    }

    /// 条件模型缺失:LYCL 照常可用,状态明确是 Missing。
    #[test]
    fn conditional_missing_falls_back_to_lycl() {
        let dir = temp_asset_dir("missing");
        let path = dir.join("collocation.bin");
        write_collocation(&path);

        let gram = Gram::open(&path).expect("open collocation");
        assert_eq!(gram.conditional_status(), ConditionalLoadStatus::Missing);
        assert_eq!(
            gram.conditional_index_status(),
            ConditionalIndexStatus::Missing
        );
        assert!(gram.conditional().is_none());
        assert_eq!(gram.conditional_revision(), None);
        assert!(!gram.has_conditional_index());
        assert!((gram.left_transition("人工", "智能") - 2.5).abs() < STEP);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 条件模型损坏:不 panic,退回 LYCL,状态区分 Corrupt。
    #[test]
    fn conditional_corrupt_falls_back_to_lycl() {
        let dir = temp_asset_dir("corrupt");
        let path = dir.join("collocation.bin");
        write_collocation(&path);
        let conditional = dir.join("conditional.bin");
        write_conditional(
            &conditional,
            &[(crate::conditional::char_key(&['一' as u16]), [100, 0])],
        );

        // 魔数与长度仍对,只翻转 payload,让 FNV 校验失败。
        let mut bytes = std::fs::read(&conditional).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&conditional, &bytes).unwrap();

        let gram = Gram::open(&path).expect("open collocation");
        assert_eq!(gram.conditional_status(), ConditionalLoadStatus::Corrupt);
        assert_eq!(
            gram.conditional_index_status(),
            ConditionalIndexStatus::Missing
        );
        assert!(gram.conditional().is_none());
        assert_eq!(gram.conditional_revision(), None);
        assert!(!gram.has_conditional_index());
        assert!((gram.left_transition("人工", "智能") - 2.5).abs() < STEP);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 索引缺失/损坏都不影响 conditional.bin 的标量查询,状态如实上报。
    #[test]
    fn conditional_loads_with_and_without_valid_lyci() {
        let dir = temp_asset_dir("lyci");
        let path = dir.join("collocation.bin");
        write_collocation(&path);
        write_conditional(
            &dir.join("conditional.bin"),
            &[(crate::conditional::char_key(&['一' as u16]), [100, 0])],
        );
        let score = |gram: &Gram| {
            gram.conditional()
                .expect("conditional")
                .score_text(crate::conditional::CharHistory::default(), "一")
                .1
        };
        let want = 100.0 / crate::conditional::SCALE;

        // 没有索引:v1 标量查询照常,状态 Missing。
        let gram = Gram::open(&path).expect("open collocation");
        assert_eq!(gram.conditional_status(), ConditionalLoadStatus::Loaded);
        assert_eq!(
            gram.conditional_index_status(),
            ConditionalIndexStatus::Missing
        );
        assert!(!gram.has_conditional_index());
        assert!(gram.conditional_revision().is_some());
        assert_eq!(score(&gram).to_bits(), want.to_bits());

        // 合法索引:状态 Loaded,自动机可用。
        let index = {
            let model = gram.conditional().expect("conditional");
            crate::conditional::index::build(model)
                .expect("build index")
                .0
        };
        std::fs::write(dir.join("conditional.lyci"), &index).unwrap();
        let gram = Gram::open(&path).expect("open collocation");
        assert_eq!(gram.conditional_status(), ConditionalLoadStatus::Loaded);
        assert_eq!(
            gram.conditional_index_status(),
            ConditionalIndexStatus::Loaded
        );
        assert!(gram.has_conditional_index());
        assert!(gram.conditional().unwrap().has_index());
        assert_eq!(score(&gram).to_bits(), want.to_bits());

        // 损坏索引:仍加载 conditional.bin,状态 Corrupt,标量查询不变。
        std::fs::write(dir.join("conditional.lyci"), b"LYCI\x01\x05\x00\x00").unwrap();
        let gram = Gram::open(&path).expect("open collocation");
        assert_eq!(gram.conditional_status(), ConditionalLoadStatus::Loaded);
        assert_eq!(
            gram.conditional_index_status(),
            ConditionalIndexStatus::Corrupt
        );
        assert!(!gram.has_conditional_index());
        assert_eq!(score(&gram).to_bits(), want.to_bits());
        let _ = std::fs::remove_dir_all(dir);
    }
}
