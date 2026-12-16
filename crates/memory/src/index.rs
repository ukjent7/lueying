//! 不可变、有界、确定性的只读记忆索引(规格 4.4 / 4.12 / 7.4)。
//!
//! 首版严格只包含四类索引:
//!
//! 1. 词:学习键 → 词条(规范词面、使用次数、稳定度、最近使用、纠正证据、
//!    来源指纹)。
//! 2. 原串:原始击键串 → 原串记忆条。
//! 3. 词序:前词 → 下一词;`(prev, next)` 二分查询,前词联想有界返回。
//! 4. 整句确认:学习键 → 显式整句确认,和普通子词使用次数完全分开。
//!
//! 查询全部借用 `&str`,未命中时只做二分查找,不分配任何字符串。每组
//! 结果都有硬上限,排序在构建期固定:先按证据强弱,同分按词面字典序,
//! 从不依赖哈希表迭代顺序。构建完成后索引只读,适合放进 `Arc` 供按键
//! 热路径无锁共享。
//!
//! 这里的条数上限是规格要求的首版实验边界,不是已验证的产品参数;
//! 整句预算沿用规格 5B.3 的 16,其余与一次候选翻页/有限联想的规模相当。

use std::cmp::Ordering;
use std::ops::Range;

use crate::event::{MemoryRevision, MemoryScope};
use crate::retention;

/// 单个学习键最多返回的词条数。
pub const MAX_WORDS_PER_KEY: usize = 8;
/// 单个原串最多返回的记忆条数。
pub const MAX_RAW_PER_KEY: usize = 8;
/// 单个前词最多返回的联想下一词数。
pub const MAX_NEXT_PER_PREV: usize = 8;
/// 单个学习键最多返回的整句确认数;与规格 5B.3 的整句预算一致。
pub const MAX_WHOLE_CONFIRMATIONS_PER_KEY: usize = 16;

/// 来源指纹:运行期随机键控的不透明摘要,只用于判断「是不是同一来源」。
///
/// 它不能还原正文、文件名、URL 或窗口标题;`0` 表示来源未知。
/// 不同指纹也不能单独证明来源独立,作用域融合仍须保守取最大值。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct SourceFingerprint(pub u64);

impl SourceFingerprint {
    /// 来源未知。
    pub const UNKNOWN: Self = Self(0);

    /// 是否记录了来源指纹。
    pub const fn is_known(self) -> bool {
        self.0 != 0
    }
}

/// 一条可衰减的纠正证据。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CorrectionEvidence {
    /// 非首选位置被主动选中的次数。
    pub count: u32,
    /// 最近一次纠正的绝对秒。
    pub last_seen: u64,
}

/// 一个学习键下的规范词条。
#[derive(Clone, Debug, PartialEq)]
pub struct WordMemory {
    /// 规范词面。
    pub word: String,
    /// 使用次数;首次使用只是曝光,不计证据。
    pub uses: u32,
    /// 记忆稳定度(天)。
    pub stability: f64,
    /// 最近一次使用的绝对秒。
    pub last_seen: u64,
    /// 纠正证据,与曝光分开记录。
    pub correction: CorrectionEvidence,
    /// 来源指纹,不含任何可读正文。
    pub source: SourceFingerprint,
}

impl WordMemory {
    /// 新建一条没有纠正证据、来源未知的词条。
    pub fn new(word: impl Into<String>, uses: u32, stability: f64, last_seen: u64) -> Self {
        Self {
            word: word.into(),
            uses,
            stability,
            last_seen,
            correction: CorrectionEvidence::default(),
            source: SourceFingerprint::UNKNOWN,
        }
    }

    /// 带上纠正证据。
    pub fn with_correction(mut self, count: u32, last_seen: u64) -> Self {
        self.correction = CorrectionEvidence { count, last_seen };
        self
    }

    /// 带上来源指纹。
    pub fn with_source(mut self, source: SourceFingerprint) -> Self {
        self.source = source;
        self
    }

    /// 仅曝光记忆的有效层级。
    pub fn level(&self, now_secs: u64) -> f64 {
        retention::level(
            self.uses,
            retention::days_between(self.last_seen, now_secs),
            self.stability,
        )
    }

    /// 纠正证据的有效权重。
    pub fn corrected_level(&self, now_secs: u64, half_life_days: f64) -> f64 {
        retention::corrected_level(
            self.correction.count,
            retention::days_between(self.correction.last_seen, now_secs),
            half_life_days,
        )
    }

    /// 曝光记忆加纠正证据;调用方负责不把同一份收益再加一次。
    pub fn total_level(&self, now_secs: u64, half_life_days: f64) -> f64 {
        self.level(now_secs) + self.corrected_level(now_secs, half_life_days)
    }
}

/// 一个原始击键串下的原串记忆条。
#[derive(Clone, Debug, PartialEq)]
pub struct RawMemory {
    /// 该击键串实际选择过的规范词面。
    pub word: String,
    pub uses: u32,
    pub stability: f64,
    pub last_seen: u64,
    pub source: SourceFingerprint,
}

impl RawMemory {
    pub fn new(word: impl Into<String>, uses: u32, stability: f64, last_seen: u64) -> Self {
        Self {
            word: word.into(),
            uses,
            stability,
            last_seen,
            source: SourceFingerprint::UNKNOWN,
        }
    }

    pub fn with_source(mut self, source: SourceFingerprint) -> Self {
        self.source = source;
        self
    }

    /// 原串记忆的有效层级。
    ///
    /// 这里使用统一的曝光层级公式;原串首次选择特有的首位上限属于旧词库
    /// 适配策略,由证据装配层决定,本索引不偷偷改变它。
    pub fn level(&self, now_secs: u64) -> f64 {
        retention::level(
            self.uses,
            retention::days_between(self.last_seen, now_secs),
            self.stability,
        )
    }
}

/// 前词 → 下一词的词序记忆。
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionMemory {
    /// 紧跟前词的下一词规范词面。
    pub next: String,
    pub uses: u32,
    pub stability: f64,
    pub last_seen: u64,
    pub source: SourceFingerprint,
}

impl TransitionMemory {
    pub fn new(next: impl Into<String>, uses: u32, stability: f64, last_seen: u64) -> Self {
        Self {
            next: next.into(),
            uses,
            stability,
            last_seen,
            source: SourceFingerprint::UNKNOWN,
        }
    }

    pub fn with_source(mut self, source: SourceFingerprint) -> Self {
        self.source = source;
        self
    }

    /// 词序记忆的有效层级。
    pub fn level(&self, now_secs: u64) -> f64 {
        retention::level(
            self.uses,
            retention::days_between(self.last_seen, now_secs),
            self.stability,
        )
    }
}

/// 一条显式整句确认。
///
/// `confirmations` 只统计用户明确确认整句的次数,不读取任何子词
/// `uses`,避免同一份证据既做词级加分又做整句加分。
#[derive(Clone, Debug, PartialEq)]
pub struct WholeConfirmation {
    /// 被确认的完整规范文本。
    pub text: String,
    /// 显式整句确认次数。
    pub confirmations: u32,
    pub last_seen: u64,
    pub source: SourceFingerprint,
}

impl WholeConfirmation {
    pub fn new(text: impl Into<String>, confirmations: u32, last_seen: u64) -> Self {
        Self {
            text: text.into(),
            confirmations,
            last_seen,
            source: SourceFingerprint::UNKNOWN,
        }
    }

    pub fn with_source(mut self, source: SourceFingerprint) -> Self {
        self.source = source;
        self
    }
}

#[derive(Clone, Debug)]
struct KeySlot {
    key: Box<str>,
    range: Range<usize>,
}

#[derive(Clone, Debug)]
struct TransitionSlot {
    key: Box<str>,
    /// 按 `next` 字典序排列的完整词序条,供 `(prev, next)` 二调查询。
    range: Range<usize>,
    /// 前词联想的有限返回顺序(组内下标),按证据强弱截断。
    ranked: Box<[usize]>,
}

/// 一份不可变、只读、线程安全的记忆索引。
///
/// 构造只能通过 [`MemoryIndexBuilder`];发布后没有任何 `&mut self` 接口。
/// 所有查询都按 `&str` 借用,未命中时零字符串分配。
#[derive(Debug)]
pub struct MemoryIndex {
    revision: MemoryRevision,
    scope: MemoryScope,
    words: Vec<WordMemory>,
    word_slots: Vec<KeySlot>,
    raw: Vec<RawMemory>,
    raw_slots: Vec<KeySlot>,
    transitions: Vec<TransitionMemory>,
    transition_slots: Vec<TransitionSlot>,
    whole: Vec<WholeConfirmation>,
    whole_slots: Vec<KeySlot>,
}

impl MemoryIndex {
    /// 这份索引的不可变修订号。
    pub fn revision(&self) -> MemoryRevision {
        self.revision
    }

    /// 这份索引的归属作用域。
    pub fn scope(&self) -> MemoryScope {
        self.scope
    }

    /// 四类索引是否全空。
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.raw.is_empty()
            && self.transitions.is_empty()
            && self.whole.is_empty()
    }

    /// 四类索引的条目总数(不含查询截断)。
    pub fn entry_count(&self) -> usize {
        self.words.len() + self.raw.len() + self.transitions.len() + self.whole.len()
    }

    /// 学习键下的词条。最多 [`MAX_WORDS_PER_KEY`] 条,顺序在构建期固定。
    pub fn words(&self, key: &str) -> &[WordMemory] {
        group(&self.words, &self.word_slots, key)
    }

    /// 原串下的原串记忆条。最多 [`MAX_RAW_PER_KEY`] 条。
    pub fn raw_memories(&self, raw: &str) -> &[RawMemory] {
        group(&self.raw, &self.raw_slots, raw)
    }

    /// 前词联想。最多 [`MAX_NEXT_PER_PREV`] 条,按确定性顺序迭代。
    pub fn next_words<'a>(&'a self, prev: &str) -> NextWords<'a> {
        let Ok(at) = self
            .transition_slots
            .binary_search_by(|slot| slot.key.as_ref().cmp(prev))
        else {
            return NextWords::empty();
        };
        let slot = &self.transition_slots[at];
        NextWords {
            entries: &self.transitions[slot.range.clone()],
            ranked: &slot.ranked,
            at: 0,
        }
    }

    /// `(prev, next)` 精确词序查询;组内按 `next` 二分,不扫描整组。
    pub fn transition(&self, prev: &str, next: &str) -> Option<&TransitionMemory> {
        let at = self
            .transition_slots
            .binary_search_by(|slot| slot.key.as_ref().cmp(prev))
            .ok()?;
        let slot = &self.transition_slots[at];
        let entries = &self.transitions[slot.range.clone()];
        let found = entries
            .binary_search_by(|entry| entry.next.as_str().cmp(next))
            .ok()?;
        entries.get(found)
    }

    /// 学习键下的显式整句确认。最多 [`MAX_WHOLE_CONFIRMATIONS_PER_KEY`] 条。
    pub fn whole_confirmations(&self, key: &str) -> &[WholeConfirmation] {
        group(&self.whole, &self.whole_slots, key)
    }
}

fn group<'a, T>(entries: &'a [T], slots: &'a [KeySlot], key: &str) -> &'a [T] {
    let Ok(at) = slots.binary_search_by(|slot| slot.key.as_ref().cmp(key)) else {
        return &[];
    };
    let range = &slots[at].range;
    entries.get(range.clone()).unwrap_or(&[])
}

/// [`MemoryIndex::next_words`] 的有界迭代器;不分配内存。
#[derive(Clone, Debug)]
pub struct NextWords<'a> {
    entries: &'a [TransitionMemory],
    ranked: &'a [usize],
    at: usize,
}

impl<'a> NextWords<'a> {
    const fn empty() -> Self {
        Self {
            entries: &[],
            ranked: &[],
            at: 0,
        }
    }

    /// 当前迭代器是否已经没有下一词。
    pub fn is_empty(&self) -> bool {
        self.at >= self.ranked.len()
    }

    /// 剩余条数,不超过 [`MAX_NEXT_PER_PREV`]。
    pub fn len(&self) -> usize {
        self.ranked.len().saturating_sub(self.at)
    }
}

impl<'a> Iterator for NextWords<'a> {
    type Item = &'a TransitionMemory;

    fn next(&mut self) -> Option<Self::Item> {
        let &local = self.ranked.get(self.at)?;
        self.at += 1;
        self.entries.get(local)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len();
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for NextWords<'_> {}

/// [`MemoryIndex`] 的唯一构造入口。
///
/// 构建期完成分组、去重、确定性排序与硬上限截断;构建完成后不可再改。
#[derive(Debug)]
pub struct MemoryIndexBuilder {
    revision: MemoryRevision,
    scope: MemoryScope,
    words: Vec<(String, WordMemory)>,
    raw: Vec<(String, RawMemory)>,
    transitions: Vec<(String, TransitionMemory)>,
    whole: Vec<(String, WholeConfirmation)>,
}

impl MemoryIndexBuilder {
    /// 新建一份索引构建器;修订号与作用域随索引一起冻结。
    pub fn new(revision: MemoryRevision, scope: MemoryScope) -> Self {
        Self {
            revision,
            scope,
            words: Vec::new(),
            raw: Vec::new(),
            transitions: Vec::new(),
            whole: Vec::new(),
        }
    }

    /// 追加一个学习键下的词条。
    pub fn push_word(&mut self, key: &str, entry: WordMemory) -> &mut Self {
        self.words.push((key.to_owned(), entry));
        self
    }

    /// 追加一个原串记忆条。
    pub fn push_raw(&mut self, raw: &str, entry: RawMemory) -> &mut Self {
        self.raw.push((raw.to_owned(), entry));
        self
    }

    /// 追加一条前词 → 下一词记忆。
    pub fn push_transition(&mut self, prev: &str, entry: TransitionMemory) -> &mut Self {
        self.transitions.push((prev.to_owned(), entry));
        self
    }

    /// 追加一条显式整句确认。
    pub fn push_whole(&mut self, key: &str, entry: WholeConfirmation) -> &mut Self {
        self.whole.push((key.to_owned(), entry));
        self
    }

    /// 完成分组、去重、排序与截断,生成只读索引。
    pub fn build(self) -> MemoryIndex {
        let (words, word_slots) = pack_groups(
            self.words,
            |entry| entry.word.as_str(),
            |left, right| {
                right
                    .uses
                    .cmp(&left.uses)
                    .then_with(|| right.correction.count.cmp(&left.correction.count))
                    .then_with(|| right.stability.total_cmp(&left.stability))
                    .then_with(|| right.last_seen.cmp(&left.last_seen))
                    .then_with(|| left.word.cmp(&right.word))
            },
            merge_word,
            MAX_WORDS_PER_KEY,
        );
        let (raw, raw_slots) = pack_groups(
            self.raw,
            |entry| entry.word.as_str(),
            |left, right| {
                right
                    .uses
                    .cmp(&left.uses)
                    .then_with(|| right.stability.total_cmp(&left.stability))
                    .then_with(|| right.last_seen.cmp(&left.last_seen))
                    .then_with(|| left.word.cmp(&right.word))
            },
            merge_raw,
            MAX_RAW_PER_KEY,
        );
        let (transitions, transition_slots) = pack_transitions(self.transitions, MAX_NEXT_PER_PREV);
        let (whole, whole_slots) = pack_groups(
            self.whole,
            |entry| entry.text.as_str(),
            |left, right| {
                right
                    .confirmations
                    .cmp(&left.confirmations)
                    .then_with(|| right.last_seen.cmp(&left.last_seen))
                    .then_with(|| left.text.cmp(&right.text))
            },
            merge_whole,
            MAX_WHOLE_CONFIRMATIONS_PER_KEY,
        );
        MemoryIndex {
            revision: self.revision,
            scope: self.scope,
            words,
            word_slots,
            raw,
            raw_slots,
            transitions,
            transition_slots,
            whole,
            whole_slots,
        }
    }
}

/// 按 `(key, text)` 排序去重,再对每组按证据排序并截断。
fn pack_groups<T>(
    mut entries: Vec<(String, T)>,
    text: fn(&T) -> &str,
    rank: fn(&T, &T) -> Ordering,
    merge: fn(&mut T, &T),
    cap: usize,
) -> (Vec<T>, Vec<KeySlot>) {
    entries.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| text(&left.1).cmp(text(&right.1)))
    });
    entries.dedup_by(|later, earlier| {
        if later.0 == earlier.0 && text(&later.1) == text(&earlier.1) {
            merge(&mut earlier.1, &later.1);
            true
        } else {
            false
        }
    });

    let boundaries = group_boundaries(&entries);
    let mut packed = Vec::with_capacity(entries.len());
    let mut slots = Vec::with_capacity(boundaries.len());
    let mut iter = entries.into_iter();
    for (key, length) in boundaries {
        let mut members: Vec<(String, T)> = iter.by_ref().take(length).collect();
        members.sort_by(|left, right| {
            rank(&left.1, &right.1).then_with(|| text(&left.1).cmp(text(&right.1)))
        });
        members.truncate(cap);
        let start = packed.len();
        packed.extend(members.into_iter().map(|(_, entry)| entry));
        slots.push(KeySlot {
            key: key.into_boxed_str(),
            range: start..packed.len(),
        });
    }
    debug_assert!(iter.next().is_none(), "分组边界必须覆盖全部条目");
    (packed, slots)
}

/// 词序另有按 `next` 排序的完整分组与独立的有限返回顺序。
fn pack_transitions(
    mut entries: Vec<(String, TransitionMemory)>,
    cap: usize,
) -> (Vec<TransitionMemory>, Vec<TransitionSlot>) {
    entries.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.next.cmp(&right.1.next))
    });
    entries.dedup_by(|later, earlier| {
        if later.0 == earlier.0 && later.1.next == earlier.1.next {
            merge_transition(&mut earlier.1, &later.1);
            true
        } else {
            false
        }
    });

    let boundaries = group_boundaries(&entries);
    let mut packed = Vec::with_capacity(entries.len());
    let mut slots = Vec::with_capacity(boundaries.len());
    let mut iter = entries.into_iter();
    for (key, length) in boundaries {
        let mut members: Vec<(String, TransitionMemory)> = iter.by_ref().take(length).collect();
        // 组内先按 next 复原字典序,保证 (prev, next) 可以二分。
        members.sort_by(|left, right| left.1.next.cmp(&right.1.next));
        let mut order: Vec<usize> = (0..members.len()).collect();
        order.sort_by(|&left, &right| {
            let left = &members[left].1;
            let right = &members[right].1;
            right
                .uses
                .cmp(&left.uses)
                .then_with(|| right.stability.total_cmp(&left.stability))
                .then_with(|| right.last_seen.cmp(&left.last_seen))
                .then_with(|| left.next.cmp(&right.next))
        });
        order.truncate(cap);
        let start = packed.len();
        packed.extend(members.into_iter().map(|(_, entry)| entry));
        slots.push(TransitionSlot {
            key: key.into_boxed_str(),
            range: start..packed.len(),
            ranked: order.into_boxed_slice(),
        });
    }
    debug_assert!(iter.next().is_none(), "分组边界必须覆盖全部条目");
    (packed, slots)
}

/// 返回 `(key, 该组条目数)`;`entries` 已按 key 排好序。
fn group_boundaries<T>(entries: &[(String, T)]) -> Vec<(String, usize)> {
    let mut boundaries = Vec::new();
    let mut at = 0;
    while at < entries.len() {
        let key = &entries[at].0;
        let start = at;
        while at < entries.len() && &entries[at].0 == key {
            at += 1;
        }
        boundaries.push((key.clone(), at - start));
    }
    boundaries
}

fn merge_word(earlier: &mut WordMemory, later: &WordMemory) {
    // 同一键、同一词面的重复事实保守合并:每个字段取最大值,绝不相加。
    earlier.uses = earlier.uses.max(later.uses);
    earlier.stability = earlier.stability.max(later.stability);
    earlier.last_seen = earlier.last_seen.max(later.last_seen);
    earlier.correction.count = earlier.correction.count.max(later.correction.count);
    earlier.correction.last_seen = earlier.correction.last_seen.max(later.correction.last_seen);
    earlier.source = merge_source(earlier.source, later.source);
}

fn merge_raw(earlier: &mut RawMemory, later: &RawMemory) {
    earlier.uses = earlier.uses.max(later.uses);
    earlier.stability = earlier.stability.max(later.stability);
    earlier.last_seen = earlier.last_seen.max(later.last_seen);
    earlier.source = merge_source(earlier.source, later.source);
}

fn merge_transition(earlier: &mut TransitionMemory, later: &TransitionMemory) {
    earlier.uses = earlier.uses.max(later.uses);
    earlier.stability = earlier.stability.max(later.stability);
    earlier.last_seen = earlier.last_seen.max(later.last_seen);
    earlier.source = merge_source(earlier.source, later.source);
}

fn merge_whole(earlier: &mut WholeConfirmation, later: &WholeConfirmation) {
    earlier.confirmations = earlier.confirmations.max(later.confirmations);
    earlier.last_seen = earlier.last_seen.max(later.last_seen);
    earlier.source = merge_source(earlier.source, later.source);
}

/// 合并后的来源指纹保持确定性;它不用于证明来源独立。
fn merge_source(earlier: SourceFingerprint, later: SourceFingerprint) -> SourceFingerprint {
    SourceFingerprint(earlier.0.min(later.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::ScopeId;

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = retention::SECS_PER_DAY;

    fn word(text: &str, uses: u32, last_seen: u64) -> WordMemory {
        WordMemory::new(text, uses, 2.0, last_seen)
    }

    fn raw(text: &str, uses: u32, last_seen: u64) -> RawMemory {
        RawMemory::new(text, uses, 2.0, last_seen)
    }

    fn transition(next: &str, uses: u32, last_seen: u64) -> TransitionMemory {
        TransitionMemory::new(next, uses, 2.0, last_seen)
    }

    fn whole(text: &str, confirmations: u32, last_seen: u64) -> WholeConfirmation {
        WholeConfirmation::new(text, confirmations, last_seen)
    }

    fn built() -> MemoryIndex {
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(9), MemoryScope::Global);
        builder
            .push_word("ni", word("你", 4, NOW))
            .push_word("ni", word("妮", 2, NOW))
            .push_word("ni", word("泥", 1, NOW))
            .push_word("ni'hao", word("你好", 3, NOW));
        builder
            .push_raw("ni", raw("你", 3, NOW))
            .push_raw("ni", raw("尼", 1, NOW));
        builder
            .push_transition("你", transition("好", 5, NOW))
            .push_transition("你", transition("吗", 2, NOW));
        builder.push_whole("ni'hao", whole("你好", 2, NOW));
        builder.build()
    }

    #[test]
    fn builds_all_four_index_kinds() {
        let index = built();
        assert_eq!(index.revision(), MemoryRevision(9));
        assert_eq!(index.scope(), MemoryScope::Global);
        assert!(!index.is_empty());
        assert_eq!(index.entry_count(), 3 + 1 + 2 + 2 + 1);

        let words: Vec<&str> = index.words("ni").iter().map(|e| e.word.as_str()).collect();
        assert_eq!(words, ["你", "妮", "泥"], "按使用次数降序");
        assert_eq!(index.words("ni'hao")[0].word, "你好");

        let raws: Vec<&str> = index
            .raw_memories("ni")
            .iter()
            .map(|e| e.word.as_str())
            .collect();
        assert_eq!(raws, ["你", "尼"]);

        let nexts: Vec<&str> = index
            .next_words("你")
            .map(|entry| entry.next.as_str())
            .collect();
        assert_eq!(nexts, ["好", "吗"]);
        assert_eq!(index.transition("你", "好").map(|e| e.uses), Some(5));
        assert!(index.transition("你", "吧").is_none());

        assert_eq!(
            index
                .whole_confirmations("ni'hao")
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            ["你好"]
        );
    }

    #[test]
    fn misses_are_empty_without_any_entries() {
        let empty = MemoryIndexBuilder::new(MemoryRevision(1), MemoryScope::Global).build();
        assert!(empty.is_empty());
        assert!(empty.words("ni").is_empty());
        assert!(empty.raw_memories("ni").is_empty());
        assert!(empty.next_words("你").is_empty());
        assert_eq!(empty.next_words("你").len(), 0);
        assert!(empty.transition("你", "好").is_none());
        assert!(empty.whole_confirmations("ni'hao").is_empty());

        let index = built();
        assert!(index.words("不存在").is_empty());
        assert!(index.raw_memories("不存在").is_empty());
        assert!(index.next_words("不存在").is_empty());
        assert!(index.transition("不存在", "好").is_none());
        assert!(index.whole_confirmations("不存在").is_empty());
    }

    #[test]
    fn every_query_kind_is_hard_bounded() {
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(2), MemoryScope::Global);
        for number in 0..40 {
            let text = format!("词{number:02}");
            let next = format!("续{number:02}");
            builder
                .push_word("key", word(&text, 1, NOW))
                .push_raw("key", raw(&text, 1, NOW))
                .push_transition("前", transition(&next, 1, NOW))
                .push_whole("key", whole(&text, 1, NOW));
        }
        let index = builder.build();

        assert_eq!(index.words("key").len(), MAX_WORDS_PER_KEY);
        assert_eq!(index.raw_memories("key").len(), MAX_RAW_PER_KEY);
        assert_eq!(index.next_words("前").len(), MAX_NEXT_PER_PREV);
        assert_eq!(
            index.whole_confirmations("key").len(),
            MAX_WHOLE_CONFIRMATIONS_PER_KEY
        );
        assert_eq!(index.words("key").first().unwrap().word, "词00");
        assert_eq!(index.next_words("前").next().unwrap().next.as_str(), "续00");
        // 截断只影响联想顺序,精确词序查询仍能命中完整分组。
        assert!(index.transition("前", "续39").is_some());
    }

    #[test]
    fn ties_break_by_lexicographic_surface_not_insertion_order() {
        let mut forward = MemoryIndexBuilder::new(MemoryRevision(3), MemoryScope::Global);
        for text in ["你", "妮", "泥"] {
            forward.push_word("ni", word(text, 2, NOW));
            forward.push_raw("ni", raw(text, 2, NOW));
            forward.push_transition("前", transition(text, 2, NOW));
            forward.push_whole("k", whole(text, 2, NOW));
        }
        let forward = forward.build();

        let mut reverse = MemoryIndexBuilder::new(MemoryRevision(3), MemoryScope::Global);
        for text in ["泥", "妮", "你"] {
            reverse.push_word("ni", word(text, 2, NOW));
            reverse.push_raw("ni", raw(text, 2, NOW));
            reverse.push_transition("前", transition(text, 2, NOW));
            reverse.push_whole("k", whole(text, 2, NOW));
        }
        let reverse = reverse.build();

        let words = |index: &MemoryIndex| {
            index
                .words("ni")
                .iter()
                .map(|e| e.word.clone())
                .collect::<Vec<_>>()
        };
        let raws = |index: &MemoryIndex| {
            index
                .raw_memories("ni")
                .iter()
                .map(|e| e.word.clone())
                .collect::<Vec<_>>()
        };
        let nexts = |index: &MemoryIndex| {
            index
                .next_words("前")
                .map(|e| e.next.clone())
                .collect::<Vec<_>>()
        };
        let wholes = |index: &MemoryIndex| {
            index
                .whole_confirmations("k")
                .iter()
                .map(|e| e.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(words(&forward), words(&reverse));
        assert_eq!(raws(&forward), raws(&reverse));
        assert_eq!(nexts(&forward), nexts(&reverse));
        assert_eq!(wholes(&forward), wholes(&reverse));
        assert_eq!(words(&forward), ["你", "妮", "泥"]);
    }

    #[test]
    fn duplicate_facts_merge_conservatively_instead_of_double_counting() {
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(4), MemoryScope::Global);
        builder
            .push_word("ni", word("你", 2, NOW).with_correction(1, NOW))
            .push_word("ni", word("你", 5, NOW + DAY).with_correction(3, NOW + DAY))
            .push_raw("ni", raw("你", 2, NOW))
            .push_raw("ni", raw("你", 4, NOW + DAY))
            .push_transition("你", transition("好", 2, NOW))
            .push_transition("你", transition("好", 6, NOW))
            .push_whole("k", whole("你好", 1, NOW))
            .push_whole("k", whole("你好", 4, NOW));
        let index = builder.build();

        assert_eq!(index.words("ni").len(), 1);
        let entry = &index.words("ni")[0];
        assert_eq!(entry.uses, 5, "重复事实取最大值,不相加");
        assert_eq!(entry.correction.count, 3);
        assert_eq!(entry.last_seen, NOW + DAY);
        assert_eq!(index.raw_memories("ni").len(), 1);
        assert_eq!(index.raw_memories("ni")[0].uses, 4);
        assert_eq!(index.transition("你", "好").unwrap().uses, 6);
        assert_eq!(index.whole_confirmations("k").len(), 1);
        assert_eq!(index.whole_confirmations("k")[0].confirmations, 4);
    }

    #[test]
    fn entry_levels_use_the_shared_memory_curve() {
        let entry = WordMemory::new("你", 3, 5.0, NOW - 5 * DAY).with_correction(2, NOW - 42 * DAY);
        assert!((entry.level(NOW) - retention::level(3, 5.0, 5.0)).abs() < 1e-12);
        assert!((entry.corrected_level(NOW, 42.0) - 1.0).abs() < 1e-12);
        assert!((entry.total_level(NOW, 42.0) - (entry.level(NOW) + 1.0)).abs() < 1e-12);

        let tail = TransitionMemory::new("好", 2, 1.0, NOW - DAY);
        assert!((tail.level(NOW) - retention::level(2, 1.0, 1.0)).abs() < 1e-12);
        let bound = RawMemory::new("你", 3, 2.0, NOW);
        assert_eq!(bound.level(NOW), 2.0);
    }

    #[test]
    fn domain_scope_is_carried_without_any_readable_identity() {
        let index =
            MemoryIndexBuilder::new(MemoryRevision(7), MemoryScope::Domain(ScopeId(0x5eed)))
                .build();
        assert_eq!(index.scope().domain_id(), Some(ScopeId(0x5eed)));
        assert!(!index.scope().is_global());
    }
}
