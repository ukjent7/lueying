//! 词表查询:一串音节单元能读成哪些词。
//!
//! 单元已经由 [`crate::channel`] 定好了读音,这里不再展开模糊音或纠错:全拼单元逐字匹配
//! 键,简拼单元匹配音节前缀。音节图的每条路径对应一次查询,靠键前缀剪枝,相当于沿词典
//! 走一棵音节前缀树。

use std::cell::{Cell, RefCell};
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
use crate::trace::{EventAccess, EventSource, LookupSpec, Tracer};
use crate::user::{RecentPick, UserDict, fragment_context};

pub(crate) const CHAR_BONUS: f64 = 0.5;
const USER_W: f64 = 3.0;
/// 每词固定罚:抵消归一化带来的「分词越少越占优」以外的碎片投机。
/// 2.2 在项目、外部手写、白霜脚本和中立难例上同时不退步。
pub(crate) const WORD_PENALTY: f64 = 2.2;
/// 索引扫描的访问上限(保护首键延迟)。
///
/// 只约束老格式词典(pyd2)的简拼签名扫描。公共查询不按条数截断候选:精确键
/// 查到多少条就返回多少条,新格式(PYD4)的桶扫描也没有结果上限。这个上限是
/// 显式的,并且经查词事件如实上报(`cap`/`scanned`/`scan_complete`),不是隐式截断。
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

// ---------------------------------------------------------------------------
// 查词只读事件接线(PKG-21A)
// ---------------------------------------------------------------------------

thread_local! {
    /// 查词事件的快速开关。
    ///
    /// 关闭时 [Lexicon::lookup] 只多读这一个线程局部位:没有事件、没有闭包调用、
    /// 没有任何堆分配,[TRACE_SINK] 连初始化都不会发生。
    static TRACE_ON: Cell<bool> = const { Cell::new(false) };
    /// 当前线程的追踪器与帧内计数;只在 [LookupTrace] 作用域存在时非空。
    static TRACE_SINK: RefCell<Option<TraceSink>> = const { RefCell::new(None) };
}

/// 作用域内的追踪器,以及事件键要用的帧内计数。
///
/// 追踪器按值暂存:作用域把调用方手里的 [Tracer] 搬进来,结束时原样搬回去。
/// 于是查词热路径既不需要裸指针,也不需要借用穿透。
struct TraceSink {
    tracer: Tracer,
    /// 本帧已记录的查词序号,写进 [LookupSpec::query]。
    query: u64,
    /// (原始区间, 来源) 组内已记录的变体数,写进 [LookupSpec::variant]。
    variants: Vec<((usize, usize, EventSource), u16)>,
}

impl TraceSink {
    fn new(tracer: Tracer) -> Self {
        Self {
            tracer,
            query: 0,
            variants: Vec::new(),
        }
    }

    /// 下一个帧内查词号;从 1 起,0 留给「未分配」。
    fn next_query(&mut self) -> u64 {
        self.query = self.query.saturating_add(1);
        self.query
    }

    /// (原始区间, 来源) 组内的下一个变体号;同组第一条是 0。
    fn next_variant(&mut self, group: (usize, usize, EventSource)) -> u16 {
        if let Some((_, count)) = self.variants.iter_mut().find(|(key, _)| *key == group) {
            let variant = *count;
            *count = count.saturating_add(1);
            return variant;
        }
        self.variants.push((group, 1));
        0
    }
}

/// 查词事件作用域:作用域内把追踪器交给查词热路径。
///
/// 作用域里每一次真正落到词典或用户词库的查词都经 [Tracer::lookup] 记一条只读
/// 事件;作用域外这条路径只剩一次线程局部 bool 判空,候选、顺序与分数逐位不变。
///
/// 只有诊断调用方(单元测试、基准)显式进入;生产解码默认不进入,所以非测试构建
/// 里这些入口保留的是接线价值。作用域可嵌套:内层用完后追踪器回到外层,
/// 事件各归各的追踪器。
#[allow(dead_code)]
pub(crate) struct LookupTrace<'t> {
    /// 追踪器原来的位置,作用域结束时原样搬回。
    slot: &'t mut Tracer,
    /// 外层作用域暂存的追踪器;None 表示这是最外层。
    outer: Option<TraceSink>,
}

#[allow(dead_code)]
impl<'t> LookupTrace<'t> {
    /// 进入作用域。调用方必须持有 &mut Tracer;生产解码不调用。
    pub(crate) fn attach(slot: &'t mut Tracer) -> Self {
        let live = std::mem::take(slot);
        let outer = TRACE_SINK.with(|sink| sink.borrow_mut().replace(TraceSink::new(live)));
        TRACE_ON.with(|on| on.set(true));
        Self { slot, outer }
    }
}

impl Drop for LookupTrace<'_> {
    fn drop(&mut self) {
        // 先关开关再搬追踪器:搬动期间查词热路径看不到半截状态。
        TRACE_ON.with(|on| on.set(false));
        let live = TRACE_SINK
            .with(|sink| sink.borrow_mut().take())
            .map(|sink| sink.tracer)
            .expect("查词事件作用域必须持有追踪器");
        *self.slot = live;
        let active = self.outer.is_some();
        TRACE_SINK.with(|sink| *sink.borrow_mut() = self.outer.take());
        TRACE_ON.with(|on| on.set(active));
    }
}

/// 一次查词实际覆盖的范围与完整性。只在追踪作用域存在时填写。
#[derive(Clone, Copy, Default)]
struct LookupScan {
    /// 扫过的词典记录数。
    scanned: u32,
    /// 生效的结果上限;0 表示不截断。
    cap: u32,
    /// 查询达到上限,答案可能不完整。
    cap_hit: bool,
}

impl LookupScan {
    /// 不设上限的查询:只记扫过的记录数。
    fn uncapped(scanned: usize) -> Self {
        Self {
            scanned: saturating_u32(scanned),
            cap: 0,
            cap_hit: false,
        }
    }

    /// 有访问上限的查询:命中上限时答案可能不完整,如实上报。
    fn capped(scanned: usize, cap: usize) -> Self {
        Self {
            scanned: saturating_u32(scanned),
            cap: saturating_u32(cap),
            cap_hit: scanned >= cap,
        }
    }
}

fn saturating_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// 记录一次真实查词。
///
/// 先读开关:关闭时立刻返回,连事件的字符串载荷都不会构造。开启时把实际读法
/// 事实(模糊、手误、简拼)、访问范围、扫描覆盖与负例交给 [Tracer::lookup]。
/// 事件只描述「查到了什么」,从不参与排序或改写结果。
fn record_lookup(units: &[&Unit], hits: &[Hit], scan: LookupScan) {
    if !TRACE_ON.with(Cell::get) {
        return;
    }
    let Some((raw_start, raw_end)) = raw_span(units) else {
        return;
    };
    // 规范音节用 + 连接,与 ChannelLookupEvent 的 syllable 约定一致。
    let syllable = units
        .iter()
        .map(|unit| unit.text.as_str())
        .collect::<Vec<_>>()
        .join("+");
    let typo = units.iter().any(|unit| unit.typo);
    let fuzzy = units.iter().any(|unit| unit.edits > 0 || unit.groups != 0);
    let source = if typo {
        EventSource::Typo
    } else if fuzzy {
        EventSource::Fuzzy
    } else if units.iter().any(|unit| unit.abbrev) {
        EventSource::Abbreviation
    } else {
        EventSource::Literal
    };
    // 访问范围按本次结果判定:命中主词典记 lexicon,只命中用户词记 user_lexicon,
    // 一条都没有就是负例。
    let negative = hits.is_empty();
    let access = if negative || hits.iter().any(|hit| hit.dictionary) {
        EventAccess::Lexicon
    } else {
        EventAccess::UserLexicon
    };
    // 这串单元全由精确全拼音节组成:没有借简拼、手误或模糊改动。
    let complete = units
        .iter()
        .all(|unit| !unit.abbrev && !unit.typo && unit.edits == 0);
    TRACE_SINK.with(|sink| {
        let mut sink = sink.borrow_mut();
        let Some(sink) = sink.as_mut() else {
            return;
        };
        let query = sink.next_query();
        let variant = sink.next_variant((raw_start, raw_end, source));
        let _ = sink.tracer.lookup(LookupSpec {
            raw_start,
            raw_end,
            syllable: syllable.as_str(),
            access,
            source,
            fuzzy,
            typo,
            variant,
            query,
            scanned: scan.scanned,
            cap: scan.cap,
            cap_hit: scan.cap_hit,
            complete,
            negative,
            ..LookupSpec::default()
        });
    });
}

/// 单元串在原始输入上的字节区间;跨界换位时算上后半段。
fn raw_span(units: &[&Unit]) -> Option<(usize, usize)> {
    let first = units.first()?;
    let last = units.last()?;
    Some((first.span.0, last.end()))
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
        // 诊断:只在事件作用域存在时才统计扫描范围与上限;关闭时只多一次
        // 线程局部 bool 读取,不构造事件、不分配。
        let tracing = TRACE_ON.with(Cell::get);
        let mut scan = LookupScan::default();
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
            if tracing {
                // 新格式的桶扫描没有结果上限:扫过多少条、是否截断都由词典如实回答。
                let stats = modern.scan_stats(dict_units);
                scan = LookupScan {
                    scanned: stats.scanned,
                    cap: stats.cap,
                    cap_hit: stats.cap_hit,
                };
            }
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
                if tracing {
                    // 老格式的简拼签名扫描有显式访问上限,命中即答案可能不完整。
                    scan = LookupScan::capped(scanned.len(), SCAN_VISIT_CAP);
                }
                within_first_unit(&scanned, units)
                    .iter()
                    .filter(|entry| entry_matches(entry.key, units))
                    .copied()
                    .collect()
            } else {
                let entries = self.dict.lookup_exact(&key);
                if tracing {
                    // 精确键查询不截断:同键有多少条就返回多少条。
                    scan = LookupScan::uncapped(entries.len());
                }
                entries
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
        if tracing {
            // 事件读的是这次查询排好序的最终结果:只描述事实,不参与排序。
            record_lookup(units, &hits, scan);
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

#[cfg(test)]
mod lookup_trace_tests {
    use lueying_dict::Dictionary3;

    use super::*;
    use crate::trace::{
        ChannelLookupEvent, EventBuffer, EventKind, ReadEvent, StageWiring, Tracer,
    };

    fn pack(entries: Vec<(String, u64, String)>) -> Dictionary {
        Dictionary::from_binary(&Dictionary3::pack(&entries)).expect("PYD4 字节应能建立词典")
    }

    /// 现代格式(PYD4)词典:精确键查询与桶扫描计数都走 Dictionary3。
    fn modern(words: &[(&str, u64, &str)]) -> Dictionary {
        pack(
            words
                .iter()
                .map(|&(word, freq, key)| (word.to_owned(), freq, key.to_owned()))
                .collect(),
        )
    }

    fn full(text: &str, span: (usize, usize)) -> Unit {
        Unit {
            text: text.to_owned(),
            literal: text.to_owned(),
            abbrev: false,
            span,
            cost: 0.0,
            edits: 0,
            groups: 0,
            typo: false,
            paired: None,
        }
    }

    fn abbrev(text: &str, span: (usize, usize)) -> Unit {
        Unit {
            abbrev: true,
            ..full(text, span)
        }
    }

    fn lex<'a>(dict: &'a Dictionary, user: &'a UserDict, cache: LexiconCache) -> Lexicon<'a> {
        Lexicon::new(dict, user, dict.total_weight() as f64, "", cache)
    }

    /// 命中的完整指纹:词形、词频、各分项位型与来源标记;逐位比较用它。
    fn fingerprint(hits: &[Hit]) -> Vec<(String, u64, u64, u64, u64, bool, bool)> {
        hits.iter()
            .map(|hit| {
                (
                    hit.word.to_string(),
                    hit.freq,
                    hit.prior.to_bits(),
                    hit.personal.to_bits(),
                    hit.recall_score.to_bits(),
                    hit.dictionary,
                    hit.learned,
                )
            })
            .collect()
    }

    fn event_count(tracer: &Tracer) -> usize {
        tracer.report().events.as_ref().map_or(0, EventBuffer::len)
    }

    fn channel_events(tracer: &Tracer) -> Vec<ChannelLookupEvent> {
        tracer
            .report()
            .events
            .as_ref()
            .map(|buffer| {
                buffer
                    .events()
                    .iter()
                    .filter_map(|event| match event {
                        ReadEvent::Channel(channel) => Some(channel.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    // 公共查询没有隐式条数上限:同键的全部命中都要回来,缓存前后逐位相同。
    #[test]
    fn lookup_returns_every_hit_and_cache_keeps_results_bit_identical() {
        let picks: Vec<char> = "一二三四五六七八九十甲乙丙丁戊".chars().collect();
        let words: Vec<(String, u64, String)> = (0..200u64)
            .map(|i| {
                let word = format!(
                    "{}{}",
                    picks[i as usize % picks.len()],
                    picks[i as usize / picks.len()]
                );
                (word, 1_000 - i, "yi'yi".to_owned())
            })
            .collect();
        let dict = pack(words);
        let user = UserDict::new();
        let first = full("yi", (0, 2));
        let second = full("yi", (2, 4));
        let units = [&first, &second];
        let mut lex = lex(&dict, &user, LexiconCache::default());
        let hits = lex.lookup(&units, true);
        assert_eq!(hits.len(), 200, "精确键查询不能截断命中");
        let cache = lex.into_cache();
        let mut again = Lexicon::new(&dict, &user, dict.total_weight() as f64, "", cache);
        let cached = again.lookup(&units, true);
        assert_eq!(
            fingerprint(&hits),
            fingerprint(&cached),
            "缓存命中必须逐位相同"
        );
    }

    // 开启追踪能录到真实查词事件,候选与分数逐位不变;缓存命中不重复记录。
    #[test]
    fn tracing_records_the_real_lookup_and_keeps_results() {
        let dict = modern(&[
            ("你", 9000, "ni"),
            ("尼", 4000, "ni"),
            ("你好", 9000, "ni'hao"),
        ]);
        let mut user = UserDict::new();
        user.learn("ni", "你");
        user.learn("ni'hao", "你好");
        let unit = full("ni", (0, 2));
        let units = [&unit];
        let total = dict.total_weight() as f64;

        let plain = lex(&dict, &user, LexiconCache::default()).lookup(&units, true);

        let mut tracer = Tracer::default();
        tracer.begin_frame(7);
        let mut lex = Lexicon::new(&dict, &user, total, "", LexiconCache::default());
        let scope = LookupTrace::attach(&mut tracer);
        let traced = lex.lookup(&units, true);
        let repeated = lex.lookup(&units, true);
        drop(scope);

        assert_eq!(
            fingerprint(&plain),
            fingerprint(&traced),
            "追踪不得改变候选"
        );
        assert_eq!(
            fingerprint(&traced),
            fingerprint(&repeated),
            "重复查同一串单元,结果必须逐位相同"
        );

        let events = channel_events(&tracer);
        assert_eq!(events.len(), 1, "一次真实查词一条事件,缓存命中不重复记");
        let event = &events[0];
        assert_eq!(event.key.frame, 7);
        assert_eq!((event.key.raw_start, event.key.raw_end), (0, 2));
        assert_eq!(event.key.syllable, "ni");
        assert_eq!(event.key.source, EventSource::Literal);
        assert_eq!(event.key.variant, 0);
        assert_eq!(event.access, EventAccess::Lexicon);
        assert!(!event.fuzzy && !event.typo && !event.boundary_swap);
        assert_eq!(event.query, 1);
        assert!(!event.negative);
        assert!(event.scanned > 0, "新格式要报出真实扫描记录数");
        assert_eq!(event.cap, 0, "主查询没有上限");
        assert!(event.scan_complete, "没有截断就是完整答案");
        assert!(event.complete, "整串全拼单元");
        let report = tracer.report();
        assert!(report.stage_completion.is_wired(EventKind::Channel));
        assert_eq!(
            report.stage_completion.status(EventKind::Channel),
            StageWiring::WiredZero,
            "finish() 之前已接线但尚未汇总"
        );

        // 作用域已经结束:再查一次不会再有事件。
        let other = full("hao", (0, 3));
        let mut lex = Lexicon::new(&dict, &user, total, "", LexiconCache::default());
        assert!(lex.lookup(&[&other], true).is_empty());
        assert_eq!(event_count(&tracer), 1, "作用域结束后不得再记录");
    }

    // 模糊、手误、只命中用户词与负例都要如实入账。
    #[test]
    fn tracing_records_fuzzy_typo_user_and_negative_lookups() {
        let dict = modern(&[("知", 9000, "zhi"), ("好", 9000, "hao")]);
        let mut user = UserDict::new();
        user.learn("ma", "吗");
        let total = dict.total_weight() as f64;
        let fuzzy_unit = Unit {
            edits: 1,
            groups: 0b1,
            ..full("zhi", (0, 3))
        };
        let typo_unit = Unit {
            typo: true,
            ..full("hao", (0, 3))
        };
        let user_unit = full("ma", (0, 2));
        let missing = full("zzz", (0, 3));

        let mut tracer = Tracer::default();
        tracer.begin_frame(11);
        let mut lex = Lexicon::new(&dict, &user, total, "", LexiconCache::default());
        let scope = LookupTrace::attach(&mut tracer);
        let fuzzy_hits = lex.lookup(&[&fuzzy_unit], true);
        let typo_hits = lex.lookup(&[&typo_unit], true);
        let user_hits = lex.lookup(&[&user_unit], true);
        let negative_hits = lex.lookup(&[&missing], true);
        drop(scope);

        assert_eq!(
            fuzzy_hits
                .iter()
                .map(|hit| hit.word.as_ref())
                .collect::<Vec<_>>(),
            ["知"],
            "模糊读法仍然命中词典词"
        );
        assert_eq!(
            typo_hits
                .iter()
                .map(|hit| hit.word.as_ref())
                .collect::<Vec<_>>(),
            ["好"]
        );
        assert_eq!(
            user_hits
                .iter()
                .map(|hit| hit.word.as_ref())
                .collect::<Vec<_>>(),
            ["吗"],
            "只命中用户词也不该为空"
        );
        assert!(negative_hits.is_empty());

        let events = channel_events(&tracer);
        assert_eq!(events.len(), 4);
        let fuzzy = &events[0];
        assert!(fuzzy.fuzzy && !fuzzy.typo);
        assert_eq!(fuzzy.key.source, EventSource::Fuzzy);
        assert_eq!(fuzzy.access, EventAccess::Lexicon);
        assert!(!fuzzy.negative);
        assert!(!fuzzy.complete, "模糊单元不算精确全拼");

        let typo = &events[1];
        assert!(typo.typo && !typo.fuzzy);
        assert_eq!(typo.key.source, EventSource::Typo);
        assert_eq!(typo.access, EventAccess::Lexicon);
        assert!(!typo.negative);

        let user_event = &events[2];
        assert_eq!(user_event.access, EventAccess::UserLexicon, "只命中用户词");
        assert!(!user_event.negative);
        assert!(!user_event.fuzzy && !user_event.typo);
        assert!(user_event.complete);

        let negative = &events[3];
        assert!(negative.negative, "查不到就是负例");
        assert_eq!(negative.access, EventAccess::Lexicon);
        assert_eq!(negative.scanned, 0, "没有桶就没有扫描记录");
        assert_eq!(negative.cap, 0);
        assert!(negative.scan_complete, "空答案也是完整答案");
        assert_eq!(negative.query, 4, "帧内查词号单调递增");
        assert!(
            events.iter().all(|event| event.key.variant == 0),
            "四个事件的原始区间与来源各不相同"
        );
    }

    // 追踪关闭(生产默认)零事件:引擎就算开了追踪,没有作用域也不记录任何查词。
    #[test]
    fn tracing_off_records_no_event_and_leaves_no_sink() {
        let dict = modern(&[("你", 9000, "ni")]);
        let user = UserDict::new();
        let unit = full("ni", (0, 2));
        let mut tracer = Tracer::default();
        tracer.begin_frame(3);
        let mut lex = lex(&dict, &user, LexiconCache::default());
        let hits = lex.lookup(&[&unit], true);
        assert!(!hits.is_empty());
        assert!(!TRACE_ON.with(Cell::get), "关闭时开关必须为假");
        assert!(
            TRACE_SINK.with(|sink| sink.borrow().is_none()),
            "关闭时连追踪器都不该挂上(没有额外分配)"
        );
        assert_eq!(event_count(&tracer), 0, "关闭时零事件");
        let report = tracer.report();
        assert_eq!(
            report.stage_completion.status(EventKind::Channel),
            StageWiring::NotWired,
            "关闭时不接线"
        );
    }

    // 作用域可嵌套:内层的查词归内层,结束后外层从自己的帧内序号继续。
    #[test]
    fn tracing_scopes_nest_and_restore_the_outer_tracer() {
        let dict = modern(&[("你", 9000, "ni")]);
        let user = UserDict::new();
        let total = dict.total_weight() as f64;
        let ni = full("ni", (0, 2));
        let hao = full("hao", (0, 3));
        let ma = full("ma", (0, 2));
        let mut outer = Tracer::default();
        outer.begin_frame(1);
        let mut inner = Tracer::default();
        inner.begin_frame(2);
        let mut lex = Lexicon::new(&dict, &user, total, "", LexiconCache::default());
        {
            let _outer = LookupTrace::attach(&mut outer);
            lex.lookup(&[&ni], true);
            {
                let _inner = LookupTrace::attach(&mut inner);
                lex.lookup(&[&hao], true);
            }
            lex.lookup(&[&ma], true);
        }
        let outer_events = channel_events(&outer);
        assert_eq!(outer_events.len(), 2);
        assert_eq!(
            outer_events
                .iter()
                .map(|event| event.query)
                .collect::<Vec<_>>(),
            vec![1, 2],
            "外层帧内查词号不被内层打断"
        );
        let inner_events = channel_events(&inner);
        assert_eq!(inner_events.len(), 1);
        assert!(inner_events[0].negative, "hao 不在这个词典里");
    }

    // 老格式简拼签名扫描的上限是显式的:如实上报 cap 与完整性,不是隐式截断。
    #[test]
    fn legacy_signature_scan_reports_its_cap() {
        let (dict, bad) =
            Dictionary::from_text("你好\t9000\tni'hao\n你还\t5000\tni'hai\n你\t8000\tni\n");
        assert_eq!(bad, 0, "测试词典有坏行");
        assert!(dict.modern().is_none(), "from_text 建立的是老格式词典");
        let user = UserDict::new();
        let total = dict.total_weight() as f64;
        let n = abbrev("n", (0, 1));
        let h = abbrev("h", (1, 2));
        let ni = full("ni", (0, 2));
        let hao = full("hao", (2, 5));
        let mut tracer = Tracer::default();
        tracer.begin_frame(5);
        let mut lex = Lexicon::new(&dict, &user, total, "", LexiconCache::default());
        let scope = LookupTrace::attach(&mut tracer);
        let abbrev_hits = lex.lookup(&[&n, &h], true);
        let exact_hits = lex.lookup(&[&ni, &hao], true);
        drop(scope);

        assert_eq!(abbrev_hits.len(), 2, "签名 nh 命中你好、你还,不按条数截断");
        assert_eq!(exact_hits.len(), 1);
        let events = channel_events(&tracer);
        assert_eq!(events.len(), 2);
        let scanned = &events[0];
        assert_eq!(scanned.key.source, EventSource::Abbreviation);
        assert_eq!(
            scanned.cap, SCAN_VISIT_CAP as u32,
            "上限是显式的,要写进事件"
        );
        assert_eq!(scanned.scanned, 2, "签名块里两条记录都被扫过");
        assert!(!scanned.cap_hit && scanned.scan_complete);
        assert!(!scanned.complete, "简拼单元不是整串全拼");
        let exact = &events[1];
        assert_eq!(exact.key.source, EventSource::Literal);
        assert_eq!(exact.cap, 0, "精确键查询没有上限");
        assert!(exact.scan_complete);
        assert_eq!(exact.scanned, 1, "ni'hao 只有一条记录");
    }
    /// 候选的逐位指纹:文字、分数位型、消耗与词频。
    fn candidate_signature(
        cand: &Candidate,
    ) -> (String, u64, usize, u64, usize, bool, bool, usize) {
        (
            cand.text.clone(),
            cand.score.to_bits(),
            cand.consume,
            cand.freq,
            cand.spans.len(),
            cand.exact,
            cand.full,
            cand.edits,
        )
    }

    // 引擎级不变性:追踪开与关,整池候选的顺序、分数位与数量逐位一致。
    #[test]
    fn engine_trace_toggle_keeps_the_whole_pool_bit_identical() {
        let words = "你\t9000\tni\n尼\t4000\tni\n泥\t3000\tni\n你好\t9000\tni'hao\n好\t8000\thao\n";
        let build = || {
            let (dict, bad) = Dictionary::from_text(words);
            assert_eq!(bad, 0, "测试词典有坏行");
            crate::Engine::new(Arc::new(dict), crate::Config::default())
        };
        for raw in ["nihao", "nih", "hoa", "zzz"] {
            let mut plain = build();
            let mut traced = build();
            traced.enable_trace();
            for engine in [&mut plain, &mut traced] {
                for ch in raw.chars() {
                    assert!(engine.process(crate::Key::Letter(ch)).is_empty());
                }
            }
            let want: Vec<_> = plain
                .candidates_detailed()
                .iter()
                .map(candidate_signature)
                .collect();
            let got: Vec<_> = traced
                .candidates_detailed()
                .iter()
                .map(candidate_signature)
                .collect();
            assert_eq!(want, got, "{raw}:追踪开关不得改变候选池");
            assert!(
                traced.trace_report().is_some(),
                "{raw}:引擎追踪应处于开启状态"
            );
        }
    }
}
