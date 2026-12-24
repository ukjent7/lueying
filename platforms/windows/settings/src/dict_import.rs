//! 词库导入:第三方词表 → 用户词库的原生格式。
//!
//! 一份词表里能混着三种写法,逐行认:
//! - 本机导出的用户词库(`w` `x` `f` `r` `t` `g` `a` `p` `e` 九类记录行):
//!   原样并入,由引擎的导入校验。
//! - 标准词表(词 / 拼音 / 权重):搜狗、QQ、Rime 导出的文本词库。
//! - 纯汉字词表:每行一个词,读音从主词典反查;查不到就整条跳过,不猜。
//!
//! 词表里的拼音统一规范成引擎的学习键(`ni'hao`),权重取对数折算成使用次数:
//! 导入的词要压过普通候选,又不能把别的候选挤出候选窗。
//!
//! 解析与解码都在设置窗那侧做,常驻服务只收合并好的原生文本。

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use lueying_dict::syllables::{canonical, is_syllable};
use lueying_dict::v1::ReadingIndex;

/// 词表里没有权重时的默认值;折算后是词频 10。
const DEFAULT_WEIGHT: u32 = 1000;

/// 最长的合法音节(`chuang` / `shuang`)。
const MAX_SYLL_LEN: usize = 6;

/// 一次导入的结果。
#[derive(Default)]
pub struct Report {
    /// 转成原生格式的词条行,每行 `键<TAB>词<TAB>频次<TAB>时间戳`。
    pub text: String,
    /// 并入的词条数。
    pub imported: usize,
    /// 跳过的行数。
    pub skipped: usize,
    /// 跳过里「只有汉字、没有读音」的行数。
    pub no_pinyin: usize,
    /// 只有汉字、等着从 V1 词表查读音的词。
    pending: Vec<String>,
}

/// 解码词表文件:带 BOM 的按 BOM 走(UTF-8 / UTF-16),其余先按 UTF-8 读,
/// 失败按 GB18030 读(国内词表多是 GBK 系)。
pub fn decode(bytes: &[u8]) -> String {
    if let Some((encoding, bom)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _, _) = encoding.decode(&bytes[bom..]);
        return text.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => encoding_rs::GB18030.decode(bytes).0.into_owned(),
    }
}

/// 解析词表:逐行认格式,转成用户词库原生格式。
///
/// 纯汉字词表先攒着,交给 [`Report::resolve`] 从 V1 词表补读音;补不上就整条跳过。
pub fn parse(text: &str) -> Report {
    let now = now_secs();
    let mut report = Report::default();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        // 本机导出的记录行,原样并入;格式由引擎的导入校验。
        if is_engine_line(&cols) {
            report.text.push_str(line);
            report.text.push('\n');
            continue;
        }
        // 标准词表:词 / 拼音 / 权重。
        if let Some((word, key, freq)) = standard_entry(&cols) {
            report.push(&key, &word, freq, now);
            continue;
        }
        // 纯汉字词表:读音等 V1 词表给。
        if cols.len() == 1 && is_hanzi_word(cols[0].trim()) {
            report.pending.push(cols[0].trim().to_string());
            continue;
        }
        report.skipped += 1;
    }
    report
}

/// 本机导出的记录行:首列是记录类型,列数与记录种类对得上才算。
///
/// 九类记录全部认:词记忆 `w`、纠正证据 `x`、片段作用域 `f`、原样输入记忆 `r`、
/// 词序 `t`、模糊组 `g`、快捷字面 `a`、置顶 `p`、英文词 `e`。
/// 只认列数,不校验内容 —— 内容交给引擎的导入校验,坏行由那边跳过。
/// 必须连列数一起看:否则第三方词表里刚好以这几个字母开头的行会被
/// 当成本机记录直通,最后在引擎侧被当成坏行丢掉(真实丢数据 bug)。
fn is_engine_line(cols: &[&str]) -> bool {
    let Some(&kind) = cols.first() else {
        return false;
    };
    let columns = cols.len();
    match kind {
        // w 键 词 次数 稳定度 最近时刻 误选时刻
        "w" => columns == 7,
        // x 键 词 纠正次数 最近时刻
        "x" => columns == 5,
        // f 键 词 次数 最近时刻 左邻串
        "f" => columns == 6,
        // r 击键串 词 次数 稳定度 最近时刻 [左邻串]
        "r" => matches!(columns, 6 | 7),
        // t 前词 后词 次数 稳定度 最近时刻
        "t" => columns == 6,
        // g 模糊组 次数 时刻 [左邻串]
        "g" => matches!(columns, 4 | 5),
        // a 键 快捷动作 次数 时刻
        "a" => columns == 5,
        // p 键 词
        "p" => columns == 3,
        // e 小写键 词 次数 主动确认次数 最近时刻
        "e" => columns == 6,
        _ => false,
    }
}

/// 只接受完整的原生记录，不让宽松的导入解析器静默跳过损坏行。
#[cfg(any(windows, test))]
pub(crate) fn valid_export(text: &str) -> bool {
    !text.trim().is_empty()
        && !text.contains('\0')
        && text.lines().all(|line| {
            let cols: Vec<_> = line.split('\t').collect();
            if !is_engine_line(&cols) || cols[1..3].iter().any(|field| field.trim().is_empty()) {
                return false;
            }
            let numbers = match cols[0] {
                "g" => &cols[2..4],
                "f" => &cols[3..5],
                "r" => &cols[3..6],
                _ => &cols[3..],
            };
            numbers.iter().all(|n| n.parse::<u64>().is_ok())
        })
}

/// 标准词表的一行:词 / 拼音 / 权重。读音读不出来,或词与音节数对不上,就没有词条。
fn standard_entry(cols: &[&str]) -> Option<(String, String, u32)> {
    if cols.len() < 2 || cols[0].trim().is_empty() {
        return None;
    }
    let key = key_of(cols[1])?;
    let word = cols[0].trim();
    if !count_matches(word, &key) {
        return None;
    }
    let freq = weight_to_freq(cols.get(2).copied());
    Some((word.to_string(), key, freq))
}

impl Report {
    /// 给纯汉字词补读音:从 V1 `base.lyb` 的索引反查,查到就并入,查不到整条跳过。
    /// 没有词典索引时这些行同样跳过。
    pub fn resolve(&mut self, index: Option<&ReadingIndex<'_>>) {
        match index {
            Some(index) => {
                let names: HashMap<u16, &str> =
                    index.syllables().map(|(name, id)| (id, name)).collect();
                self.resolve_from(&|word| reading_key_for(index, &names, word));
            }
            None => self.resolve_from(&|_| None),
        }
    }

    /// 用给定的「词面 → 读音键」查法补读音;查不到整条跳过并计入 `no_pinyin`。
    fn resolve_from(&mut self, lookup: &dyn Fn(&str) -> Option<String>) {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return;
        }
        let now = now_secs();
        for word in pending {
            match lookup(&word) {
                Some(key) => self.push(&key, &word, weight_to_freq(None), now),
                None => {
                    self.skipped += 1;
                    self.no_pinyin += 1;
                }
            }
        }
    }

    /// 还有等着查读音的词吗。
    pub fn needs_dict(&self) -> bool {
        !self.pending.is_empty()
    }

    /// 追加一条词记忆:词表权重折算成的使用次数,稳定度取初始值,按现在记。
    fn push(&mut self, key: &str, word: &str, uses: u32, now: u64) {
        self.text
            .push_str(&format!("w\t{key}\t{word}\t{uses}\t1\t{now}\t0\n"));
        self.imported += 1;
    }
}

/// 按字节预算把原生格式切成若干块;按行切,单行超预算也照发。
pub fn split(text: &str, budget: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        at += line.len();
        if at - start >= budget {
            out.push(&text[start..at]);
            start = at;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// V1 `base.lyb` 的大小上限,与发布打包时的读取上限一致(512 MiB)。
const MAX_BASE_LYB_BYTES: u64 = 512 * 1024 * 1024;

/// 在 V1 索引里按词面找行号。词面按 (字数, 词面) 严格升序排列(解析时已校验),故可二分查找。
fn surface_index(index: &ReadingIndex<'_>, word: &str) -> Option<usize> {
    let want_len = word.chars().count();
    let (mut lo, mut hi) = (0usize, index.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let found = index.word(mid)?;
        match found
            .chars()
            .count()
            .cmp(&want_len)
            .then_with(|| found.cmp(word))
        {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Equal => return Some(mid),
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    None
}

/// 纯汉字词在 V1 词表里的读音键:取历史先验最高的那条读音,音节名规范成学习键写法。
fn reading_key_for(
    index: &ReadingIndex<'_>,
    names: &HashMap<u16, &str>,
    word: &str,
) -> Option<String> {
    let at = surface_index(index, word)?;
    let mut best: Option<(u16, Vec<u16>)> = None;
    for (ids, _mask, prior) in index.readings(at) {
        if best
            .as_ref()
            .is_none_or(|(best_prior, _)| prior > *best_prior)
        {
            best = Some((prior, ids));
        }
    }
    let (_, ids) = best?;
    if ids.len() != word.chars().count() {
        return None;
    }
    let mut key = String::new();
    for (n, id) in ids.iter().enumerate() {
        if n > 0 {
            key.push('\'');
        }
        key.push_str(canonical(names.get(id)?));
    }
    Some(key)
}

/// 用随包 V1 词表(`base.lyb`)给纯汉字词表反查读音。
///
/// 定位规则与常驻服务一致:`LUEYING_V1_RELEASE` 优先,否则设置窗 exe 同目录的 `v1/`;
/// 根目录下选最新的规范十进制代号目录,没有子目录时回退根目录本身的 `base.lyb`。
/// 文件缺失、超过大小上限或解析被拒绝都安全返回 `None`,导入走无读音跳过分支。
pub fn open_main_dict() -> Option<ReadingIndex<'static>> {
    let root = match std::env::var_os("LUEYING_V1_RELEASE") {
        Some(root) if !root.is_empty() => std::path::PathBuf::from(root),
        _ => std::env::current_exe().ok()?.with_file_name("v1"),
    };
    open_base_lyb(&root)
}

fn open_base_lyb(root: &std::path::Path) -> Option<ReadingIndex<'static>> {
    for path in base_lyb_candidates(root) {
        let Some(bytes) = read_capped(&path) else {
            continue;
        };
        // `ReadingIndex` 借用字节,导入是一次性操作,字节泄漏到进程生命周期。
        let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        if let Ok(index) = ReadingIndex::parse(leaked) {
            return Some(index);
        }
    }
    None
}

fn read_capped(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_BASE_LYB_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_BASE_LYB_BYTES).then_some(bytes)
}

/// `base.lyb` 的候选路径:规范十进制代号目录按代号降序,最后是根目录回退。
fn base_lyb_candidates(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut generations: Vec<(u64, std::path::PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Ok(n) = name.parse::<u64>() else {
                continue;
            };
            if n == 0 || name != n.to_string() {
                continue;
            }
            let candidate = entry.path().join("base.lyb");
            if candidate.is_file() {
                generations.push((n, candidate));
            }
        }
    }
    generations.sort_by_key(|&(n, _)| std::cmp::Reverse(n));
    let mut out: Vec<std::path::PathBuf> = generations.into_iter().map(|(_, path)| path).collect();
    let fallback = root.join("base.lyb");
    if fallback.is_file() {
        out.push(fallback);
    }
    out
}

/// 词表里的拼音 → 引擎学习键(`ni'hao`);读不出来就没有键。
fn key_of(text: &str) -> Option<String> {
    // 声调数字(`ni3 hao3`)去掉,剩下的是同一个音节。
    let cleaned: String = text.chars().filter(|ch| !ch.is_ascii_digit()).collect();
    let lower = cleaned.to_ascii_lowercase();
    let parts: Vec<&str> = lower
        .split(|ch: char| ch.is_whitespace() || ch == '\'' || ch == ',' || ch == '-')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut syllables: Vec<String> = Vec::new();
    for part in parts {
        if is_syllable(part) {
            syllables.push(canonical(part).to_string());
        } else {
            syllables.extend(split_syllables(part)?);
        }
    }
    Some(syllables.join("'"))
}

/// 连续拼音串按最长音节贪心切分;切不开就没有键。
fn split_syllables(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let mut hit = None;
        let span = text.len().saturating_sub(at).min(MAX_SYLL_LEN);
        for len in (1..=span).rev() {
            if !text.is_char_boundary(at + len) {
                continue;
            }
            let piece = &text[at..at + len];
            if is_syllable(piece) {
                hit = Some(len);
                break;
            }
        }
        let len = hit?;
        out.push(canonical(&text[at..at + len]).to_string());
        at += len;
    }
    Some(out)
}

/// 词的字数与音节数对不上就进不了候选,这种行直接跳过。
fn count_matches(word: &str, key: &str) -> bool {
    !is_hanzi_word(word) || word.chars().count() == key.split('\'').count()
}

/// 文件权重 → 使用次数:取对数(权重 1000 → 10 次)。
fn weight_to_freq(weight: Option<&str>) -> u32 {
    let weight = weight
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_WEIGHT);
    weight.checked_ilog2().unwrap_or(0) + 1
}

/// 是否整词都是汉字。
fn is_hanzi_word(word: &str) -> bool {
    !word.is_empty()
        && word.chars().all(|ch| {
            matches!(ch as u32,
                0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
                | 0x20000..=0x2A6DF | 0x2A700..=0x2EBEF | 0x30000..=0x323AF)
        })
}

/// 当前时间(秒);导入的词条按现在记,不会被当成陈旧记录。
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|span| span.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "dict_import_tests.rs"]
mod tests;
