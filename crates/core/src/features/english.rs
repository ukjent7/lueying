//! 英文混输召回器。
//!
//! 蓝图 11.1:本模块只负责召回英文候选与证据,不再偷看中文首候选、不再决定
//! 整组前插位置。英文在首屏的位置由 `lueying-ranking` 的唯一发布器按输入意图
//! 与 11.3 的确定性约束安排。
//!
//! 保留的能力:
//!
//! * 英文词表前缀索引与整词命中;
//! * 英文个人记忆(明确确认过的整词/前缀);
//! * 规范大小写(专名、品牌);
//! * 英文内部排名(词频、未打后缀惩罚、专名加权、用户确认)。
//!
//! 召回预算:静态整词全部、静态前缀 16、用户前缀 8、去重后最多 24 条。
//! 展示上限由发布器另行决定。

use std::sync::OnceLock;

use crate::Candidate;
use crate::module::{CandidateContext, Capability, Manifest, Module};
use crate::user::EnglishEntry;

/// 静态前缀补全的召回预算。
const STATIC_PREFIX_RECALL: usize = 16;
/// 用户前缀补全的召回预算。
const USER_PREFIX_RECALL: usize = 8;
/// 去重后的英文召回总数。
const RECALL_LIMIT: usize = 24;

/// `zipf_x100` 还原成 Zipf 值(每十亿词的对数);1.0 就是 10 倍词频。
const ZIPF_SCALE: f64 = 0.01;
/// 整串命中:用户已经打全该词,约 30 倍词频的等效证据。
const EXACT_BONUS: f64 = 1.5;
/// 规范大小写(专名/品牌)本身约 3 倍的弱证据。
const PROPER_BONUS: f64 = 0.5;
/// 3 字以上前缀补全到专名时再加权。中文态里 `goo` 更可能是 Google 而不是
/// 同前缀的普通词:该加权要盖过 `good` 与 `google` 的 Zipf 差(1.26)和两个
/// 未打字母的惩罚(2.0),所以取 3.3。
const BRAND_PREFIX_BONUS: f64 = 3.3;
/// 专名补全只认补上 2~3 个字母的情形:一字之差(`cod`→Cody)交给通用证据。
const BRAND_SUFFIX: std::ops::RangeInclusive<usize> = 2..=3;
/// 每个没打出的字母扣 1.0(10 倍):补全越长,越可能不是用户想要的词。
pub(crate) const SUFFIX_PENALTY: f64 = 1.0;
/// 用户确认过的词直接压过静态词频。
const USER_BONUS: f64 = 6.0;
const USER_WEIGHT: f64 = 0.8;

/// 英文召回的只读拒因。
///
/// 召回器只追加候选、不决定展示位置;这里的记录回答「哪个英文命中为什么没有
/// 进入候选表」,供混输消融对齐首损。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum RecallRefusal {
    /// 当前组合命中快捷触发串,英文模块让位。
    QuickTrigger,
    /// 原始输入不是可召回的英文键(太短或含非小写字母)。
    InputRejected,
    /// 静态前缀超出召回预算。
    StaticPrefixBudget,
    /// 用户前缀超出召回预算。
    UserPrefixBudget,
    /// 同一规范词面已经占位。
    DuplicateWord,
    /// 去重后的召回总数上限。
    RecallLimit,
}

impl RecallRefusal {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QuickTrigger => "quick_trigger",
            Self::InputRejected => "input_rejected",
            Self::StaticPrefixBudget => "static_prefix_budget",
            Self::UserPrefixBudget => "user_prefix_budget",
            Self::DuplicateWord => "duplicate_word",
            Self::RecallLimit => "recall_limit",
        }
    }
}

/// 一条英文召回拒因记录,按(击键键, 规范词面)精确索引。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecallTraceEvent {
    /// 拒因。
    pub reason: RecallRefusal,
    /// 击键键(小写)。
    pub key: String,
    /// 规范词面(专名保留大小写)。
    pub word: String,
}

/// 英文召回的只读追踪。
///
/// 只在显式调用 [`recall_traced`] 时构建:没有追踪时召回不分配任何诊断结构,
/// 追加到候选表的条目与不追踪时逐位相同。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecallTrace {
    events: Vec<RecallTraceEvent>,
}

impl RecallTrace {
    /// 全部拒因记录,按发生顺序。
    pub fn events(&self) -> &[RecallTraceEvent] {
        &self.events
    }

    /// 记录条数。
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// 没有任何拒因。
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// 某个拒因累计拒掉的条数。
    pub fn counted(&self, reason: RecallRefusal) -> usize {
        self.events
            .iter()
            .filter(|event| event.reason == reason)
            .count()
    }

    /// 按规范词面找第一次被拒的记录。
    pub fn refused(&self, word: &str) -> Option<&RecallTraceEvent> {
        self.events.iter().find(|event| event.word == word)
    }

    fn push(&mut self, reason: RecallRefusal, key: &str, word: &str) {
        self.events.push(RecallTraceEvent {
            reason,
            key: key.to_owned(),
            word: word.to_owned(),
        });
    }
}

/// 记录一条拒因;追踪关闭时是一次 `Option` 判空。
fn note(trace: &mut Option<&mut RecallTrace>, reason: RecallRefusal, key: &str, word: &str) {
    if let Some(trace) = trace.as_deref_mut() {
        trace.push(reason, key, word);
    }
}

/// 内置英文混输模块。只召回,不插入固定位置。
#[derive(Default)]
pub struct EnglishModule;

impl Module for EnglishModule {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "english",
            name: "英文混输",
            version: "1.0",
            capabilities: &[Capability::Candidates],
            triggers: &[],
        }
    }

    fn candidates(&self, ctx: &CandidateContext<'_>, cands: &mut Vec<Candidate>) {
        Self::recall_traced(ctx, cands, None);
    }
}

impl EnglishModule {
    /// 英文召回本体。`trace` 只写诊断记录,不改变召回结果。
    fn recall_traced(
        ctx: &CandidateContext<'_>,
        cands: &mut Vec<Candidate>,
        mut trace: Option<&mut RecallTrace>,
    ) {
        // 快捷触发串(v/u 前缀等)由快捷模块接管,英文不掺和。
        if ctx.quick_trigger {
            note(&mut trace, RecallRefusal::QuickTrigger, ctx.raw, ctx.raw);
            return;
        }
        let raw = ctx.raw;
        if raw.len() < 2 || !raw.bytes().all(|b| b.is_ascii_lowercase()) {
            note(&mut trace, RecallRefusal::InputRejected, raw, raw);
            return;
        }
        let users = ctx
            .english_user
            .map(|user| user.english_matches_prefix(raw))
            .unwrap_or_default();
        let wordlist = table();
        let start = wordlist.partition_point(|entry| entry.key < raw);
        let end = start + wordlist[start..].partition_point(|entry| entry.key.starts_with(raw));

        // 用户记忆优先覆盖同键静态词条;其余静态命中全部参与内部排名。
        let mut picks: Vec<Pick<'_>> = Vec::new();
        for entry in &wordlist[start..end] {
            let user = users.iter().copied().find(|user| user.key == entry.key);
            let (word, zipf) = match user {
                Some(user) => (user.word.as_str(), corpus_prior(&user.key)),
                None => (entry.word, entry.zipf_x100),
            };
            picks.push(Pick {
                key: entry.key,
                word,
                score: score(raw, entry.key, word, zipf, user),
                user: user.is_some(),
            });
        }
        for user in &users {
            if wordlist[start..end]
                .iter()
                .any(|entry| entry.key == user.key)
            {
                continue;
            }
            picks.push(Pick {
                key: &user.key,
                word: &user.word,
                score: score(
                    raw,
                    &user.key,
                    &user.word,
                    corpus_prior(&user.key),
                    Some(user),
                ),
                user: true,
            });
        }
        if picks.is_empty() {
            // 词表与个人记忆都没有命中时,保留原来的字面入口。
            if cands.is_empty() {
                cands.push(english_candidate(
                    raw.len(),
                    raw,
                    raw,
                    0.0,
                    lueying_ranking::Source::EnglishDictionary,
                ));
            }
            return;
        }

        // 内部排名:分数降序,键升序保证确定性。
        picks.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.key.cmp(b.key))
                .then_with(|| a.word.cmp(b.word))
        });
        // 召回预算:静态整词全部,静态前缀 16,用户前缀 8,去重后 24。
        let mut static_prefixes = 0usize;
        let mut user_prefixes = 0usize;
        let mut seen = std::collections::HashSet::new();
        let mut recalled: Vec<Pick<'_>> = Vec::with_capacity(RECALL_LIMIT);
        for pick in picks {
            let exact = pick.key == raw;
            if !exact {
                if pick.user {
                    if user_prefixes >= USER_PREFIX_RECALL {
                        note(
                            &mut trace,
                            RecallRefusal::UserPrefixBudget,
                            pick.key,
                            pick.word,
                        );
                        continue;
                    }
                    user_prefixes += 1;
                } else {
                    if static_prefixes >= STATIC_PREFIX_RECALL {
                        note(
                            &mut trace,
                            RecallRefusal::StaticPrefixBudget,
                            pick.key,
                            pick.word,
                        );
                        continue;
                    }
                    static_prefixes += 1;
                }
            }
            if !seen.insert(pick.word) {
                note(
                    &mut trace,
                    RecallRefusal::DuplicateWord,
                    pick.key,
                    pick.word,
                );
                continue;
            }
            if recalled.len() >= RECALL_LIMIT {
                note(&mut trace, RecallRefusal::RecallLimit, pick.key, pick.word);
                continue;
            }
            recalled.push(pick);
        }

        // 只追加召回结果,不改变中文候选的相对顺序。
        for pick in recalled {
            let source = if pick.user {
                lueying_ranking::Source::EnglishMemory
            } else {
                lueying_ranking::Source::EnglishDictionary
            };
            cands.push(english_candidate(
                raw.len(),
                pick.word,
                pick.key,
                pick.score,
                source,
            ));
        }
    }
}

#[derive(Clone, Copy)]
struct Pick<'a> {
    key: &'a str,
    word: &'a str,
    score: f64,
    user: bool,
}

/// 词频先验 + 未打后缀惩罚 + 专名/品牌加权 + 用户确认次数。
fn score(raw: &str, key: &str, word: &str, zipf_x100: u16, user: Option<&EnglishEntry>) -> f64 {
    let suffix = key.len().saturating_sub(raw.len());
    let proper = proper_case(word);
    let mut score = ZIPF_SCALE * f64::from(zipf_x100);
    if key == raw {
        score += EXACT_BONUS;
    }
    if proper {
        score += PROPER_BONUS;
        // 只把补上两三个字母的专名当作品牌补全;差一个字母交给通用证据。
        if raw.len() >= 3 && BRAND_SUFFIX.contains(&suffix) {
            score += BRAND_PREFIX_BONUS;
        }
    }
    score -= SUFFIX_PENALTY * suffix as f64;
    if let Some(user) = user {
        score += memory_gain(user);
    }
    score
}

/// 用户英文记忆的确认加分。
///
/// 英文模块的场景分与个人证据 `english_confirmation_gain` 共用这一条换算,
/// 装配器不另造权重。个人证据只记录事实,不把这笔分再次加进个人总分。
pub(crate) fn memory_gain(entry: &EnglishEntry) -> f64 {
    USER_BONUS + USER_WEIGHT * (f64::from(entry.confirmations) + f64::from(entry.uses)).ln_1p()
}

fn corpus_prior(key: &str) -> u16 {
    static_entry(key).map_or(0, |entry| entry.zipf_x100)
}

fn proper_case(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() || chars.any(|ch| ch.is_ascii_uppercase())
}

/// 英文命中:混合解码只消费这些证据,不复制召回器内部排名。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EnglishHit {
    /// 小写击键键。
    pub key: String,
    /// 规范词面(专名保留大小写)。
    pub word: String,
    /// 与英文模块共用同一条内部评分。
    pub score: f64,
    /// 来自用户明确确认的英文记忆。
    pub personal: bool,
    /// 规范词面是专名或品牌写法。
    pub proper: bool,
}

/// 整词命中:静态词表、可靠专名或已确认个人英文词。
///
/// 只查完整键,不做前缀展开;混合解码必须自己决定前缀是否允许。
pub(crate) fn complete_word(key: &str, user: Option<&crate::UserDict>) -> Option<EnglishHit> {
    if key.len() < 2 || !key.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    let personal = user.and_then(|user| user.english_entry(key));
    let entry = static_entry(key);
    match (personal, entry) {
        (None, None) => None,
        (Some(user), _) => Some(hit_from_personal(key, user, corpus_prior(key), key)),
        (None, Some(entry)) => Some(hit_from_static(entry, key)),
    }
}

/// 末端前缀补全:静态词表与个人记忆的前缀命中。
///
/// 调用方负责保证“只在末端”这条规则;这里只返回候选与证据。
pub(crate) fn terminal_prefixes(
    prefix: &str,
    user: Option<&crate::UserDict>,
    limit: usize,
) -> Vec<EnglishHit> {
    if prefix.len() < 2 || !prefix.bytes().all(|b| b.is_ascii_lowercase()) || limit == 0 {
        return Vec::new();
    }
    let wordlist = table();
    let start = wordlist.partition_point(|entry| entry.key < prefix);
    let end = start + wordlist[start..].partition_point(|entry| entry.key.starts_with(prefix));
    let users = user
        .map(|user| user.english_matches_prefix(prefix))
        .unwrap_or_default();
    let mut hits: Vec<EnglishHit> = Vec::new();
    for entry in &wordlist[start..end] {
        if entry.key == prefix {
            continue;
        }
        let personal = users.iter().copied().find(|user| user.key == entry.key);
        match personal {
            Some(user) => hits.push(hit_from_personal(entry.key, user, entry.zipf_x100, prefix)),
            None => hits.push(hit_from_static(entry, prefix)),
        }
    }
    for user in &users {
        if user.key == prefix || wordlist[start..end].iter().any(|e| e.key == user.key) {
            continue;
        }
        hits.push(hit_from_personal(
            &user.key,
            user,
            corpus_prior(&user.key),
            prefix,
        ));
    }
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| a.word.cmp(&b.word))
    });
    let mut seen = std::collections::HashSet::new();
    hits.retain(|hit| seen.insert(hit.word.clone()));
    hits.truncate(limit);
    hits
}

fn hit_from_static(entry: &StaticEntry, typed: &str) -> EnglishHit {
    EnglishHit {
        key: entry.key.to_string(),
        word: entry.word.to_string(),
        score: score(typed, entry.key, entry.word, entry.zipf_x100, None),
        personal: false,
        proper: proper_case(entry.word),
    }
}

fn hit_from_personal(key: &str, user: &EnglishEntry, zipf_x100: u16, typed: &str) -> EnglishHit {
    EnglishHit {
        key: key.to_string(),
        word: user.word.clone(),
        score: score(typed, key, &user.word, zipf_x100, Some(user)),
        personal: true,
        proper: proper_case(&user.word),
    }
}

fn english_candidate(
    raw_len: usize,
    text: &str,
    key: &str,
    score: f64,
    source: lueying_ranking::Source,
) -> Candidate {
    let mut cand = Candidate::whole(raw_len, text, score);
    cand.words.clear();
    cand.full = false;
    cand.verbatim_english = true;
    cand.hint = Some("英文".to_string());
    cand.learn_key = Some(key.to_string());
    cand.source = Some(source);
    cand
}

fn static_entry(key: &str) -> Option<&'static StaticEntry> {
    let words = table();
    let index = words.partition_point(|entry| entry.key < key);
    words.get(index).filter(|entry| entry.key == key)
}

struct StaticEntry {
    key: &'static str,
    word: &'static str,
    /// wordfreq 的 Zipf 词频 ×100;0 表示语料表外,只用其余证据。
    zipf_x100: u16,
}

/// 兼容两列(旧表)与三列(`key\tdisplay\tzipf_x100`)两种格式。
fn parse_table(text: &'static str) -> Vec<StaticEntry> {
    let mut entries: Vec<StaticEntry> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let key = fields.next()?;
            let word = fields.next()?;
            let zipf_x100 = fields
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            (!key.is_empty() && !word.is_empty()).then_some(StaticEntry {
                key,
                word,
                zipf_x100,
            })
        })
        .collect();
    entries.sort_unstable_by(|a, b| a.key.cmp(b.key));
    entries
}

fn table() -> &'static [StaticEntry] {
    static TABLE: OnceLock<Vec<StaticEntry>> = OnceLock::new();
    TABLE.get_or_init(|| parse_table(include_str!("../../data/en.tsv")))
}

#[cfg(test)]
#[path = "english_tests.rs"]
mod tests;

#[cfg(test)]
mod trace_tests {
    use super::*;
    use crate::{Candidate, CivilTime, UserDict};

    /// 一个只读上下文:与引擎装配时的字段一一对应,不含任何个人数据。
    fn context<'a>(raw: &'a str, user: &'a UserDict, quick_trigger: bool) -> CandidateContext<'a> {
        CandidateContext {
            raw,
            query: raw,
            scheme: "full",
            quick_trigger,
            context: "",
            host: "",
            now: CivilTime {
                year: 2026,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                weekday: 4,
            },
            previous: None,
            user,
            english_user: Some(user),
        }
    }

    fn texts(cands: &[Candidate]) -> Vec<String> {
        cands.iter().map(|cand| cand.text.clone()).collect()
    }

    /// 追踪开/关的召回结果必须逐位一致,并返回拒因记录。
    fn recall_both(raw: &str, user: &UserDict, quick_trigger: bool) -> (Vec<String>, RecallTrace) {
        let ctx = context(raw, user, quick_trigger);
        let mut plain = Vec::new();
        EnglishModule::recall_traced(&ctx, &mut plain, None);
        let mut traced = Vec::new();
        let mut trace = RecallTrace::default();
        EnglishModule::recall_traced(&ctx, &mut traced, Some(&mut trace));
        assert_eq!(texts(&plain), texts(&traced), "{raw}: 追踪改变了英文召回");
        (texts(&plain), trace)
    }

    /// 同前缀的 10 条用户英文词:用来验证用户前缀预算与召回总数上限。
    fn user_with_prefix_words(prefix: &str) -> UserDict {
        let mut user = UserDict::new();
        for suffix in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
            user.learn_english(&format!("{prefix}{suffix}"));
        }
        user
    }

    /// 开启追踪不得改变召回候选的顺序与内容。
    #[test]
    fn tracing_does_not_change_recalled_words() {
        let user = user_with_prefix_words("zzzq");
        for raw in [
            "ba", "bu", "co", "go", "goo", "goog", "hello", "zzzq", "zzz", "a", "B", "rq",
        ] {
            recall_both(raw, &user, false);
        }
        recall_both("rq", &user, true);
    }

    /// 每条被拒的命中都有明确拒因,且按(键, 规范词面)可精确查回。
    #[test]
    fn trace_names_why_a_pick_was_not_recalled() {
        let user = UserDict::new();
        // 输入不合法:太短。
        let (words, trace) = recall_both("a", &user, false);
        assert!(words.is_empty());
        assert_eq!(trace.counted(RecallRefusal::InputRejected), 1);
        assert_eq!(
            trace.refused("a").map(|event| event.reason),
            Some(RecallRefusal::InputRejected)
        );
        // 输入不合法:含大写。
        let (words, trace) = recall_both("B", &user, false);
        assert!(words.is_empty());
        assert_eq!(trace.counted(RecallRefusal::InputRejected), 1);
        // 快捷触发串:英文让位,一条候选都不追加。
        let (words, trace) = recall_both("rq", &user, true);
        assert!(words.is_empty());
        assert_eq!(trace.counted(RecallRefusal::QuickTrigger), 1);
        // 静态前缀预算:he 的前缀命中远超 16 条。
        let (words, trace) = recall_both("he", &user, false);
        assert!(!words.is_empty());
        assert!(
            trace.counted(RecallRefusal::StaticPrefixBudget) > 0,
            "he 的前缀命中远超 16 条: {}",
            trace.len()
        );
        for event in trace.events() {
            assert!(event.key.starts_with("he"), "{event:?}");
            assert!(!event.reason.as_str().is_empty());
            assert!(!event.word.is_empty());
        }
        // 召回总数上限:exact 1 条 + 静态前缀 16 条 + 用户前缀 8 条 = 24,
        // 第 25 条命中只能被上限拒掉。
        let learned = user_with_prefix_words("he");
        let (words, trace) = recall_both("he", &learned, false);
        assert_eq!(words.len(), RECALL_LIMIT, "{words:?}");
        assert!(
            trace.counted(RecallRefusal::RecallLimit) > 0,
            "去重后仍超过 24 条: {}",
            trace.len()
        );
        for event in trace.events() {
            if event.reason == RecallRefusal::RecallLimit {
                assert!(event.key.starts_with("he"), "{event:?}");
            }
        }
        // 用户前缀预算:同前缀 10 条用户词只召回 8 条。
        let learned = user_with_prefix_words("zzzq");
        let (words, trace) = recall_both("zzzq", &learned, false);
        assert_eq!(words.len(), USER_PREFIX_RECALL, "{words:?}");
        assert_eq!(trace.counted(RecallRefusal::UserPrefixBudget), 2);
        assert_eq!(trace.len(), 2);
        for event in trace.events() {
            assert!(event.reason == RecallRefusal::UserPrefixBudget);
            assert!(event.key.starts_with("zzzq"), "{event:?}");
        }
    }
}
