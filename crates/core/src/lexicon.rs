//! 词表查询:一串音节单元能读成哪些词。
//!
//! 单元已经由 [`crate::channel`] 定好了读音,这里不再展开模糊音或纠错:全拼单元逐字匹配
//! 键,简拼单元匹配音节前缀。音节图的每条路径对应一次查询,靠键前缀剪枝,相当于沿词典
//! 走一棵音节前缀树。

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use lueying_dict::syllables::is_syllable;
use lueying_dict::{Dictionary, Entry, signature};

use crate::channel::Unit;
use crate::decoder::MAX_WORD_SYL;
use crate::mask::WordMask;
#[cfg(feature = "perf-metrics")]
use crate::perf;
use crate::query::Candidate;
use crate::user::{RecentPick, UserDict, fragment_context};

pub(crate) const CHAR_BONUS: f64 = 0.5;
const USER_W: f64 = 3.0;
/// 每词固定罚:抵消归一化带来的「分词越少越占优」以外的碎片投机。
/// 2.2 在项目、外部手写、白霜脚本和中立难例上同时不退步。
pub(crate) const WORD_PENALTY: f64 = 2.2;
/// 索引扫描的访问上限(保护首键延迟)。
const SCAN_VISIT_CAP: usize = 8000;

/// 一条词命中。`prior` 只含语言分,读法代价由解码器加上。
pub(crate) struct Hit {
    pub word: Arc<str>,
    /// 词条的音节键。
    pub key: Arc<str>,
    pub prior: f64,
    /// 词典命中;用户独有词为假。
    pub dictionary: bool,
    /// 词典词频;用户独有词为 0。
    pub freq: u64,
    /// 同一按键下用户对该词的有效层级(见 [`crate::user::Memory::level`])。
    pub level: f64,
    /// 用户就在打出的这组音节上学过这个词,不是经模糊读法碰上的。
    pub learned: bool,
    /// 词面字符数。建节点与单字候选都要用,创建命中时数一次。
    pub chars: usize,
    /// 学习带来的语言分,等价于 [`user_gain(level)`],创建命中时算一次。
    pub personal: f64,
    /// 召回排序键:`prior + personal`。解码器与排序只比较这一项。
    pub recall_score: f64,
}

/// 跨按键保留的词表查询缓存:单元串 → 命中,以及建图剪枝结果。
///
/// 失效条件与前缀图相同(上文、用户修订、模糊配置、模型、方案与屏蔽),
/// 由 [`crate::decoder::Charts`] 整体清空;容量到顶时只在建图之前清空一次。
#[derive(Default)]
pub(crate) struct LexiconCache {
    pub(crate) hits: HashMap<String, Arc<Vec<Hit>>>,
    pub(crate) extensions: HashMap<String, bool>,
}

/// 剪枝缓存的条目上限。普通输入一次用到的单元串远少于此;
/// 达到上限后由下一次 [`LexiconCache::trim_extensions`] 整份丢掉。
const EXTENSIONS_KEPT: usize = 1 << 15;

impl LexiconCache {
    /// 命中列表超过上限就丢掉重填:上文长期不变时缓存只增不减。
    pub(crate) fn trim_hits(&mut self, kept: usize) {
        if self.hits.len() > kept {
            self.hits.clear();
        }
    }

    /// 剪枝缓存超过上限就丢掉重填。只在这里(每次建图之前)清空,
    /// 不在 DFS 查询中途清空,避免同一轮建图里反复重算。
    pub(crate) fn trim_extensions(&mut self) {
        if self.extensions.len() > EXTENSIONS_KEPT {
            self.extensions.clear();
        }
    }

    /// 前缀图失效时一并作废。
    pub(crate) fn clear(&mut self) {
        self.hits.clear();
        self.extensions.clear();
    }
}

/// 一个音节单元能否给学习加分。
/// 手误纠正或模糊改动过的单元一律不合格,不管它是不是完整音节(`hne` 纠成 `hen`、`diqn` 都是)。
/// 精确、未编辑的读音合格。简拼单元(只用声母或首字母匹配、未做编辑)在所敲字母不是完整音节时合格,
/// 例如 `wm`、`zhd`:这时所有候选都走同一个信道,学习加分只在它们之间排序,不会盖过精确读音。
/// 本身是完整音节的简拼(如 `a`、`ke`、`wei`)不合格;末音节补全(`a` → `ao`)同样不合格。
pub(crate) fn unit_eligible(unit: &Unit) -> bool {
    !unit.typo && unit.edits == 0 && (!unit.abbrev || !is_syllable(&unit.literal))
}

/// 一条路径的每个单元都能给学习加分时,整条路径才可以(词级与词序共用此判断)。
pub(crate) fn bonus_eligible(units: &[&Unit]) -> bool {
    units.iter().all(|unit| unit_eligible(unit))
}

/// 用户词库里的一条匹配。
struct UserMatch {
    level: f64,
    key: String,
    /// 只靠简拼与全拼互认命中(输入是完整音节、键是简拼):词典没有确认这组音节的读音时,
    /// 不能凭互认单独成词。
    mutual: bool,
}

/// 用户学习带来的语言分。重排要单独看到这一份,见 `Candidate::personal`。
pub(crate) fn user_gain(level: f64) -> f64 {
    USER_W * (1.0 + level).ln()
}

/// 原样输入缓存的权重。击键串逐字相同才命中,一次使用就比词键记忆更可信;
/// 仍按 ln(1+次数) 爬升,反复用同一个串才逐渐压过词频先验。
const RAW_W: f64 = 2.0;
/// 原样输入缓存的保留门槛。长期不用后层级按幂律衰减,跌破 0.2 就不再
/// 以「用户打过这个串」的身份进候选;词键记忆仍按原规则保留。
pub(crate) const RAW_MIN_LEVEL: f64 = 0.2;

pub(crate) fn cache_gain(level: f64) -> f64 {
    RAW_W * (1.0 + level).ln()
}

fn prior(word: &str, base: f64, total: f64) -> f64 {
    let chars = word.chars().count().max(1) as f64;
    (base / total).ln() + CHAR_BONUS * chars - WORD_PENALTY
}

/// 纯用户词(词典没有词频)按词典最低词频计;学习带来的分数全部来自 [`user_gain`]。
/// 不给固定的高基准:否则闲置后保持率下降的用户词,仅凭基准分就留在候选前列。
const USER_ONLY_FREQ: f64 = 1.0;

/// 原样输入记忆给出的整串候选:击键串上屏过的词,读音路径没有它时按用户词先验入列。
pub(crate) fn raw_candidate(raw_len: usize, word: &str, level: f64, total: f64) -> Candidate {
    let mut cand = Candidate::whole(raw_len, word, prior(word, USER_ONLY_FREQ, total));
    let gain = cache_gain(level);
    cand.score += gain;
    cand.personal = gain;
    cand.personal_split.raw = gain;
    cand.level = level;
    cand.learned = true;
    cand
}

pub(crate) fn recall_pick(dict: &Dictionary, pick: &RecentPick, level: f64) -> Candidate {
    let (freq, key) = if let Some(modern) = dict.modern() {
        modern
            .lookup_key(&pick.key)
            .into_iter()
            .filter(|hit| hit.word == pick.word)
            .max_by_key(|hit| hit.freq)
            .map(|hit| (hit.freq, hit.syllables().join("'")))
    } else {
        dict.lookup_exact(&pick.key)
            .into_iter()
            .filter(|hit| hit.word == pick.word)
            .max_by_key(|hit| hit.freq)
            .map(|hit| (hit.freq, hit.key.to_owned()))
    }
    .unwrap_or_else(|| (0, pick.key.clone()));
    let gain = user_gain(level);
    let score = prior(
        &pick.word,
        freq.max(1) as f64,
        dict.total_weight().max(1) as f64,
    ) + gain;
    let cut = pick.spans.last().map_or(0, |span| span.1);
    let mut cand = Candidate::whole(cut, &pick.word, score);
    cand.text.clone_from(&pick.display);
    cand.learn_text = (pick.display != pick.word).then(|| pick.word.clone());
    cand.spans.clone_from(&pick.spans);
    cand.consume = cand.spans.len();
    cand.learn_key = Some(key);
    cand.freq = freq;
    cand.trusted = freq > 0 && pick.trusted;
    cand.exact = pick.exact;
    cand.lexical_evidence = cand.trusted;
    cand.learned = true;
    cand.level = level;
    cand.personal = gain;
    cand.personal_split.recent = gain;
    cand
}

/// 用户键里的简拼单元:单字母,或 zh/ch/sh。
fn is_abbrev_key(e: &str) -> bool {
    e.len() == 1 || matches!(e, "zh" | "ch" | "sh")
}

/// 词条键是否逐音节匹配单元。
fn entry_matches(key: &str, units: &[&Unit]) -> bool {
    let mut parts = key.split('\'');
    units.iter().all(|unit| {
        parts.next().is_some_and(|part| {
            if unit.abbrev {
                part.starts_with(unit.text.as_str())
            } else {
                part == unit.text
            }
        })
    }) && parts.next().is_none()
}

/// 签名区段内的词条按键排序,首单元相同的词条连成一段,不用逐条核对整个区段。
fn within_first_unit<'e, 'a>(entries: &'e [Entry<'a>], units: &[&Unit]) -> &'e [Entry<'a>] {
    let Some(first) = units.first() else {
        return entries;
    };
    let prefix = if first.abbrev {
        first.text.clone()
    } else {
        format!("{}'", first.text)
    };
    let start = entries.partition_point(|entry| entry.key < prefix.as_str());
    let len = entries[start..].partition_point(|entry| entry.key.starts_with(prefix.as_str()));
    &entries[start..start + len]
}

/// 用户键是否匹配单元(读音)。只有合格路径才会比较:此时用户打出的音节就是读音。
/// 学习时可能用简拼、查询时用全拼(或反过来),两边按同一音节识别:
/// `z` 之于 `zhi`、`zh` 之于 `zi` 都是同一音节没写全。
fn user_key_matches(key: &str, units: &[&Unit]) -> bool {
    let mut parts = key.split('\'');
    units.iter().all(|unit| {
        parts.next().is_some_and(|part| {
            let text = unit.text.as_str();
            let same_first = part.as_bytes().first() == text.as_bytes().first();
            let same = if unit.abbrev {
                part.starts_with(text)
            } else {
                part == text
            };
            same || (is_abbrev_key(part) && same_first)
        })
    }) && parts.next().is_none()
}

/// 单元的首字母串,与 `UserDict` 的首字母变体对齐:简拼单元取它本身,全拼单元取首字母。
/// `typed` 为真时用用户打出的音节(literal),否则用读音(text)。
fn initials_of(units: &[&Unit], typed: bool) -> String {
    units
        .iter()
        .map(|unit| {
            let text = if typed {
                unit.literal.as_str()
            } else {
                unit.text.as_str()
            };
            if unit.abbrev {
                text.to_string()
            } else {
                text.get(..1).unwrap_or(text).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("'")
}

fn joined(units: &[&Unit]) -> String {
    units
        .iter()
        .map(|unit| unit.text.as_str())
        .collect::<Vec<_>>()
        .join("'")
}

/// 缓存键。`a`、`e`、`o` 既是音节也是简拼,文本相同但匹配规则不同,要分开;
/// 学习资格(`eligible`,见 [`Lexicon::lookup`])不同的查询结果也不同,同样要分开:
/// 模糊变体与精确单元的读音、字面可能完全相同,只有资格不同。
fn identity(units: &[&Unit], eligible: bool) -> String {
    let mut out = String::new();
    out.push(if eligible { '+' } else { '-' });
    for unit in units {
        out.push_str(&unit.text);
        out.push('/');
        out.push_str(&unit.literal);
        out.push(if unit.abbrev { '*' } else { '\'' });
    }
    out
}

/// 常见单元串的缓存键长度上限。超长时退回堆上的 [`identity`],
/// 正常查询在栈上完成,缓存命中不再分配字符串。
const IDENTITY_MAX: usize = 512;

fn push_identity(buf: &mut [u8], len: &mut usize, bytes: &[u8]) -> bool {
    let Some(end) = len.checked_add(bytes.len()) else {
        return false;
    };
    if end > buf.len() {
        return false;
    }
    buf[*len..end].copy_from_slice(bytes);
    *len = end;
    true
}

fn identity_into<'b>(
    buf: &'b mut [u8; IDENTITY_MAX],
    units: &[&Unit],
    eligible: bool,
) -> Option<&'b str> {
    let mut len = 0;
    if !push_identity(buf, &mut len, if eligible { b"+" } else { b"-" }) {
        return None;
    }
    for unit in units {
        for part in [
            unit.text.as_bytes(),
            b"/",
            unit.literal.as_bytes(),
            if unit.abbrev { b"*" } else { b"'" },
        ] {
            if !push_identity(buf, &mut len, part) {
                return None;
            }
        }
    }
    std::str::from_utf8(&buf[..len]).ok()
}

pub(crate) struct Lexicon<'a> {
    dict: &'a Dictionary,
    user: &'a UserDict,
    total: f64,
    pub(crate) fragment_context: Option<[char; 2]>,
    /// 组级习惯的左邻三态(见 [`crate::user::group_scope`])。
    pub(crate) group_scope: Option<Option<[char; 2]>>,
    /// 单元串 → 命中,以及整串剪枝结果。跨按键保留,由调用方在上文或用户词库修订
    /// 变化时清空。
    cache: LexiconCache,
    /// 同一签名被多串单元共用:模糊读法的声母不变时签名相同。
    signatures: HashMap<String, Rc<Vec<Entry<'a>>>>,
    /// 诊断用的整词屏蔽视图;只在反事实测试里存在。
    mask: Option<&'a WordMask>,
    /// 诊断:本次解码的查词计数,`into_cache` 时一次汇总。
    #[cfg(feature = "perf-metrics")]
    stats: LookupStats,
}

/// 一次解码内的查词局部计数。热循环只做普通 `u64` 加法。
#[cfg(feature = "perf-metrics")]
#[derive(Default)]
struct LookupStats {
    cache_hits: u64,
    cache_misses: u64,
    raw_matches: u64,
    materialized: u64,
    calls_by_length: [u64; perf::LENGTH_BINS],
}

impl<'a> Lexicon<'a> {
    pub(crate) fn new(
        dict: &'a Dictionary,
        user: &'a UserDict,
        total: f64,
        context: &str,
        cache: LexiconCache,
    ) -> Self {
        Self {
            dict,
            user,
            total,
            fragment_context: fragment_context(context),
            group_scope: crate::user::group_scope(context),
            cache,
            signatures: HashMap::new(),
            mask: None,
            #[cfg(feature = "perf-metrics")]
            stats: LookupStats::default(),
        }
    }

    /// 挂上诊断屏蔽视图。命中缓存仍由调用方在上文、用户修订或屏蔽变化时清空。
    pub(crate) fn with_mask(mut self, mask: Option<&'a WordMask>) -> Self {
        self.mask = mask;
        self
    }

    /// 交还查询缓存,供下一次按键复用。
    pub(crate) fn into_cache(self) -> LexiconCache {
        self.flush_stats();
        self.cache
    }

    /// 汇总本次解码的查词计数;未开 `perf-metrics` 时是空函数。
    #[inline]
    fn flush_stats(&self) {
        #[cfg(feature = "perf-metrics")]
        {
            perf::counts(&[
                (perf::Counter::LookupCacheHits, self.stats.cache_hits),
                (perf::Counter::LookupCacheMisses, self.stats.cache_misses),
                (perf::Counter::DictRawMatches, self.stats.raw_matches),
                (perf::Counter::DictHitsMaterialized, self.stats.materialized),
            ]);
            perf::lookup_calls(&self.stats.calls_by_length);
        }
    }

    /// `bonus` 为假时(简拼切进了完整音节),或单元不合格时,这串单元的用户匹配一律不给学习加分。
    pub(crate) fn lookup(&mut self, units: &[&Unit], bonus: bool) -> Arc<Vec<Hit>> {
        let eligible = bonus && bonus_eligible(units);
        let mut stack = [0u8; IDENTITY_MAX];
        let fallback;
        let id = match identity_into(&mut stack, units, eligible) {
            Some(id) => id,
            None => {
                fallback = identity(units, eligible);
                fallback.as_str()
            }
        };
        #[cfg(feature = "perf-metrics")]
        {
            self.stats.calls_by_length[units.len().min(perf::LENGTH_BINS - 1)] += 1;
        }
        if let Some(hits) = self.cache.hits.get(id) {
            #[cfg(feature = "perf-metrics")]
            {
                self.stats.cache_hits += 1;
            }
            return Arc::clone(hits);
        }
        #[cfg(feature = "perf-metrics")]
        {
            self.stats.cache_misses += 1;
        }
        let users = self.user_matches(units, eligible);
        let total = self.total;
        let make_hit = |word: &str, key: Arc<str>, freq: u64| {
            let user = users.get(word);
            let level = user.map_or(0.0, |found| found.level);
            let prior = prior(word, freq.max(1) as f64, total);
            let personal = user_gain(level);
            Hit {
                word: Arc::from(word),
                key,
                prior,
                dictionary: true,
                freq,
                level,
                learned: user.is_some(),
                chars: word.chars().count(),
                personal,
                recall_score: prior + personal,
            }
        };
        let mut hits: Vec<Hit> = if let Some(modern) = self.dict.modern() {
            let mut stack = [lueying_dict::Unit {
                text: "",
                abbrev: false,
            }; MAX_WORD_SYL];
            let heap;
            let dict_units: &[lueying_dict::Unit<'_>] = if units.len() <= MAX_WORD_SYL {
                let len = fill_dict_units(units, &mut stack);
                &stack[..len]
            } else {
                heap = dict_units(units);
                &heap
            };
            let found = modern.lookup(dict_units);
            #[cfg(feature = "perf-metrics")]
            {
                self.stats.raw_matches += found.len() as u64;
            }
            found
                .into_iter()
                .map(|found| {
                    make_hit(
                        found.word,
                        Arc::from(found.syllables().join("'")),
                        found.freq,
                    )
                })
                .collect()
        } else {
            let key = joined(units);
            let entries = if units.iter().any(|unit| unit.abbrev) {
                let scanned = self.scan(&signature(&key));
                within_first_unit(&scanned, units)
                    .iter()
                    .filter(|entry| entry_matches(entry.key, units))
                    .copied()
                    .collect()
            } else {
                self.dict.lookup_exact(&key)
            };
            #[cfg(feature = "perf-metrics")]
            {
                self.stats.raw_matches += entries.len() as u64;
            }
            entries
                .iter()
                .map(|entry| make_hit(entry.word, Arc::from(entry.key), entry.freq))
                .collect()
        };
        // 用户词并入:词典已有的词已带上提频,只补词典没有的。
        for (word, found) in &users {
            // 词典里没有这个词,而且它只靠简拼互认命中:不能凭互认新加进候选。
            if found.mutual {
                continue;
            }
            if !hits.iter().any(|hit| &*hit.word == word.as_str()) {
                let prior = prior(word, USER_ONLY_FREQ, self.total);
                let personal = user_gain(found.level);
                hits.push(Hit {
                    word: Arc::from(word.as_str()),
                    key: Arc::from(found.key.as_str()),
                    prior,
                    dictionary: false,
                    freq: 0,
                    level: found.level,
                    learned: true,
                    chars: word.chars().count(),
                    personal,
                    recall_score: prior + personal,
                });
            }
        }
        // 解码只取前面几条,按语言分排好就不用为其余的词建节点。
        // 诊断屏蔽视图在这里统一过滤:词典命中、用户命中与两者合并后的词形
        // 都按不存在处理,词图节点枚举与直接整词查询因此看到同一份词表。
        if let Some(mask) = self.mask {
            hits.retain(|hit| !mask.contains(hit.word.as_ref()));
        }
        hits.sort_by(|a, b| b.recall_score.total_cmp(&a.recall_score));
        #[cfg(feature = "perf-metrics")]
        {
            self.stats.materialized += hits.len() as u64;
        }
        let hits = Arc::new(hits);
        self.cache.hits.insert(id.to_string(), Arc::clone(&hits));
        hits
    }

    fn scan(&mut self, sig: &str) -> Rc<Vec<Entry<'a>>> {
        if let Some(entries) = self.signatures.get(sig) {
            return Rc::clone(entries);
        }
        let dict = self.dict;
        let entries = Rc::new(dict.lookup_sig(sig, SCAN_VISIT_CAP));
        self.signatures.insert(sig.to_string(), Rc::clone(&entries));
        entries
    }

    /// 能匹配这串单元的用户词及最常用的一条键。词典命中也要用这份结果提频:
    /// 同一个词用简拼学过,换成全拼输入时仍然应该靠前。
    fn user_matches(&self, units: &[&Unit], eligible: bool) -> BTreeMap<String, UserMatch> {
        // 按词排序:同分的用户词按固定顺序进候选,与哈希表的迭代顺序无关。
        let mut users: BTreeMap<String, UserMatch> = BTreeMap::new();
        // 只有合格路径(见 [`bonus_eligible`])才给学习加分;其余路径不建用户候选、不改分数,
        // 手误与模糊碰上的词由原样输入记忆负责。
        if self.user.is_empty() || !eligible {
            return users;
        }
        let abbreviated = units.iter().any(|unit| unit.abbrev);
        // 纯简拼段只有一个字母时太模糊:不吃全拼学过的词的跨形式加分(`d` 不因学过「点」而加分)。
        // 同形式的简拼键(`t` 学过的「他」)不受影响;两个及以上的简拼单元照常。
        let lone_letter = units.len() < 2 && units.iter().all(|unit| unit.abbrev);
        let joined = joined(units);
        let initials = initials_of(units, false);
        let now = crate::user::now();
        for key in self.user.matching_keys(&[initials]) {
            if lone_letter && key.split('\'').all(|part| !is_abbrev_key(part)) {
                continue;
            }
            for entry in self.user.entries(key) {
                if let Some(scope) = &entry.fragment_contexts
                    && !self
                        .fragment_context
                        .is_some_and(|context| scope.contains(&context))
                {
                    continue;
                }
                if !user_key_matches(key, units) {
                    continue;
                }
                if entry.memory.uses == 0 {
                    continue;
                }
                let level = self.user.entry_level(entry, now);
                // 完整音节输入对简拼键:只有词典确认读音的词才能用这条互认。
                let mutual = !abbreviated && key != joined;
                let found = users
                    .entry(entry.word.clone())
                    .or_insert_with(|| UserMatch {
                        level: 0.0,
                        key: key.to_string(),
                        mutual: true,
                    });
                found.mutual &= mutual;
                if level > found.level {
                    found.level = level;
                    found.key = key.to_string();
                }
            }
        }
        users
    }

    /// 还能不能接更长的词:用键或签名前缀判断,避免无意义的组合爆炸。
    ///
    /// 结果与查询一样跨按键缓存,`true` 和 `false` 都留:建图时同一串单元会被多次问到,
    /// 而 PYD4 的长前缀查询要扫桶。剪枝结果不依赖本次 bonus,所以缓存键统一用
    /// `eligible = false` 构造。
    pub(crate) fn may_extend(&mut self, units: &[&Unit]) -> bool {
        let mut stack = [0u8; IDENTITY_MAX];
        let fallback;
        let id = match identity_into(&mut stack, units, false) {
            Some(id) => id,
            None => {
                fallback = identity(units, false);
                fallback.as_str()
            }
        };
        if let Some(&extended) = self.cache.extensions.get(id) {
            return extended;
        }
        let extended = self.compute_extension(units);
        self.cache.extensions.insert(id.to_string(), extended);
        extended
    }

    /// [`Self::may_extend`] 的实际查询。只在前缀缓存没有记录时走到这里。
    fn compute_extension(&mut self, units: &[&Unit]) -> bool {
        // 用户词可能不在主词典的前缀索引里。只查主词典会在用户独有词的
        // 首个音节之后剪枝,整串查询永远命中不了(如「日期」的 `ri'qi`)。
        // 空词库时两种首字母串都不用生成。
        if !self.user.is_empty() {
            let lookups = [initials_of(units, true), initials_of(units, false)];
            if self.user.may_extend(&lookups) {
                return true;
            }
        }
        if let Some(modern) = self.dict.modern() {
            let mut stack = [lueying_dict::Unit {
                text: "",
                abbrev: false,
            }; MAX_WORD_SYL];
            if units.len() <= MAX_WORD_SYL {
                let len = fill_dict_units(units, &mut stack);
                return modern.has_extension(&stack[..len]);
            }
            return modern.has_extension(&dict_units(units));
        }
        let key = joined(units);
        if units.iter().any(|unit| unit.abbrev) {
            return self.dict.has_sig_prefix(&signature(&key));
        }
        self.dict.has_key_prefix(&format!("{key}'"))
    }
}

/// 把单元串填进栈上的字典单位数组,返回填了几个。
///
/// 调用方保证 `units` 不超过固定容量;超出时走 [`dict_units`] 的堆分配分支,
/// 两种路径都不截断单元串。
fn fill_dict_units<'a>(
    units: &[&'a Unit],
    out: &mut [lueying_dict::Unit<'a>; MAX_WORD_SYL],
) -> usize {
    let mut len = 0;
    for (slot, unit) in out.iter_mut().zip(units) {
        *slot = lueying_dict::Unit {
            text: &unit.text,
            abbrev: unit.abbrev,
        };
        len += 1;
    }
    len
}

/// 堆上的兼容路径:单元数超过 [`MAX_WORD_SYL`] 时用。
fn dict_units<'a>(units: &[&'a Unit]) -> Vec<lueying_dict::Unit<'a>> {
    units
        .iter()
        .map(|unit| lueying_dict::Unit {
            text: &unit.text,
            abbrev: unit.abbrev,
        })
        .collect()
}
