//! 掠影搭配表 `LYCL` v2:mmap 零解析,按词对指纹二分查 PMI 分值。
//!
//! 文件布局(小端):16 字节头(`LYCL` + 版本 u32 + 条数 u32 + 保留 u32),随后是按
//! 指纹升序排列的 `count` 个 u32 指纹,再是同序的 `count` 个 u8 分值。指纹是词对
//! `left\0right` 的 FNV-1a 64 位哈希取高 32 位;分值 `q` 表示 `q / 42.5`,即 0~6
//! 线性量化到 0~255。构建端是 lueying-dict 仓库的 `scripts/collocate.py`。
//!
//! 打分:前文逐级缩短各查一次、句末再查 `$`,取最高分。未收录给 0(中性),命中给
//! 正的 PMI 增益。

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
/// 指纹存在位图的位数(2^23 位,1 MB)。指纹本身已是哈希,取低位即可;绝大多数查询落在空位上,
/// 直接返回,不必进入分桶二分。命中位图的查询仍走精确二分,结果不变。
const PRESENT_BITS: u32 = 23;
/// 分值量化尺度:0~6 映射到 0~255。
const SCORE_SCALE: f64 = 255.0 / 6.0;
/// 调用方取的前文尾长(字数)。构建端只收左词不超过 3 字的词对(`MAX_LEFT`),
/// 更长的前文只会逐级缩短后再查,多取无益。
pub const CONTEXT_CHARS: usize = 3;

/// True if there is no written clause before the insertion point.
pub fn at_clause_start(context: &str) -> bool {
    let tail = context.trim_end_matches([
        ' ', '\t', '\u{3000}', '“', '‘', '「', '『', '（', '(', '【', '[', '《',
    ]);
    tail.is_empty() || tail.ends_with(['。', '！', '？', '!', '?', '\n', '\r'])
}

/// 只读打开的搭配表。
pub struct Gram {
    mmap: Mmap,
    count: usize,
    /// `buckets[b]` 是指纹高位不小于 `b` 的第一条记录的下标(末项为 `count`)。
    buckets: Vec<u32>,
    /// 指纹低 [`PRESENT_BITS`] 位的存在位图。
    present: Vec<u64>,
}

impl Gram {
    /// 打开搭配表;魔数、版本或长度不符时返回错误,调用方按「无搭配表」降级。
    pub fn open(path: &Path) -> io::Result<Self> {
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
        let mut bits = vec![0u64; (1usize << PRESENT_BITS) / 64];
        for at in 0..self.count {
            let slot = (self.fingerprint_at(at) as usize) & ((1 << PRESENT_BITS) - 1);
            bits[slot / 64] |= 1 << (slot % 64);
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
        let target = fingerprint(left, right);
        let slot = (target as usize) & ((1 << PRESENT_BITS) - 1);
        if self.present[slot / 64] & (1 << (slot % 64)) == 0 {
            return None;
        }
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

    /// 给「`context` 之后接 `word`」打分;`is_rear` 表示 `word` 是句末。
    /// 前文没有当前分句时不加搭配或句末分:组合结束不代表已经有可收尾的句子。
    pub fn score(&self, context: &str, word: &str, is_rear: bool) -> f64 {
        if at_clause_start(context) {
            return 0.0;
        }
        // 前文逐级缩短各查一次:"非常喜欢" 依次查 "非常喜欢"、"常喜欢"、"喜欢"、"欢"。
        let shorter = context.char_indices().map(|(i, _)| &context[i..]);
        let rear = is_rear.then(|| self.find(word, "$")).flatten();
        shorter
            .filter_map(|ctx| self.find(ctx, word))
            .chain(rear)
            .fold(0.0, f64::max)
    }
}

/// 词对指纹:`left\0right` 的 FNV-1a 64 位哈希取高 32 位,与构建端一致。
fn fingerprint(left: &str, right: &str) -> u32 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &b in left.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    // 分隔符 `\0` 异或为 0,只需再乘一次素数。
    hash = hash.wrapping_mul(FNV_PRIME);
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

    #[test]
    fn test_fingerprint_matches_builder() {
        // 与 scripts/collocate.py 的 `fingerprint("人工\0智能")` 取值一致。
        assert_eq!(fingerprint("人工", "智能"), 0x4d7c_8ed6);
        assert_ne!(fingerprint("吃", "药"), fingerprint("人工", "智能"));
    }

    #[test]
    fn test_collocation_table() {
        let mut pairs = vec![("人工", "智能", 2.5), ("吃", "药", 1.8), ("不错", "$", 0.9)];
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

        let temp_dir = std::env::temp_dir();
        let test_path = temp_dir.join(format!("test_collocation_{}.bin", std::process::id()));
        std::fs::write(&test_path, &bytes).unwrap();

        let gram = Gram::open(&test_path).expect("open collocation table");
        assert!((gram.score("人工", "智能", false) - 2.5).abs() < STEP);
        assert!((gram.score("吃", "药", false) - 1.8).abs() < STEP);
        assert!(gram.attests_pair("人工", "智能"));
        assert!(!gram.attests_pair("前面人工", "智能"));
        assert!(!gram.attests_pair("天气", "不错"));
        assert!(!gram.attests_pair("不错", "$"));
        assert!((gram.score("前面人工", "智能", false) - 2.5).abs() < STEP);
        assert_eq!(gram.score("陌生", "搭配", false), 0.0);
        assert!((gram.score("天气", "不错", true) - 0.9).abs() < STEP);
        assert_eq!(gram.score("天气", "不错", false), 0.0);
        assert_eq!(gram.score("上一句。 “", "不错", true), 0.0);
        assert_eq!(gram.score("上一句\n  ", "不错", true), 0.0);
        assert!((gram.score("上一句。天气", "不错", true) - 0.9).abs() < STEP);

        let _ = std::fs::remove_file(test_path);
    }
}
