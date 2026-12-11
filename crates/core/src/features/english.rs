//! 中文态的英文混输,保留专名大小写。
//!
//! 英文不重排中文;可信中文整词与短英文撞车时英文退到其后。前缀补全与
//! 用户明确学过的英文词按英文自身的证据竞争,必要时直接占首位。可用置顶
//! 明确选择,置顶优先于这里的语言仲裁。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::Candidate;
use crate::module::{CandidateContext, Capability, Manifest, Module};
use crate::user::EnglishEntry;

/// 每个组合最多发布的英文候选数,避免前缀补全刷屏。
const ENGLISH_LIMIT: usize = 4;
/// 单字中文整词达到这个词频,才视为压过英文的常用词。
const STRONG_CHINESE_FREQ: u64 = 1_000;
/// 用户重复主动确认后,短英文词可以越过中文首位。
const REPEATED_CONFIRMATIONS: u32 = 2;
/// 没有可信中文读音时,最多保留几条前缀补全。
const PREFIX_COMPLETIONS: usize = 3;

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
const SUFFIX_PENALTY: f64 = 1.0;
/// 用户确认过的词直接压过静态词频。
const USER_BONUS: f64 = 6.0;
const USER_WEIGHT: f64 = 0.8;

/// 内置英文混输模块。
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
        // 快捷触发串(v/u 前缀等)由快捷模块接管,英文不掺和。
        if ctx.quick_trigger {
            return;
        }
        let raw = ctx.raw;
        if raw.len() < 2 || !raw.bytes().all(|b| b.is_ascii_lowercase()) {
            return;
        }
        let latin = continues_latin_clause(ctx.context);
        let wordlist = table();
        let start = wordlist.partition_point(|entry| entry.key < raw);
        let end = start + wordlist[start..].partition_point(|entry| entry.key.starts_with(raw));
        let users = ctx
            .english_user
            .map(|user| user.english_matches_prefix(raw))
            .unwrap_or_default();
        let mut overrides: HashMap<_, _> = users
            .iter()
            .map(|&user| (user.key.as_str(), user))
            .collect();
        let mut top: [Option<Pick<'_>>; ENGLISH_LIMIT] = [None; ENGLISH_LIMIT];
        for entry in &wordlist[start..end] {
            let user = overrides.remove(entry.key);
            let word = user.map_or(entry.word, |user| user.word.as_str());
            offer(
                &mut top,
                Pick {
                    key: entry.key,
                    word,
                    score: score(raw, entry.key, word, entry.zipf_x100, user),
                    confirmations: user.map_or(0, |user| user.confirmations),
                    user: user.is_some(),
                },
            );
        }
        for user in &users {
            if !overrides.contains_key(user.key.as_str()) {
                continue;
            }
            offer(
                &mut top,
                Pick {
                    key: &user.key,
                    word: &user.word,
                    score: score(
                        raw,
                        &user.key,
                        &user.word,
                        corpus_prior(&user.key),
                        Some(user),
                    ),
                    confirmations: user.confirmations,
                    user: true,
                },
            );
        }
        if top[0].is_none() {
            // 词表与个人记忆都没有命中时,保留原来的字面入口。
            if cands.is_empty() {
                cands.push(english_candidate(raw.len(), raw, raw, 0.0));
            }
            return;
        }

        let chinese = !latin && has_chinese_reading(&cands[leading_protected(cands)..]);
        let mut picks = Vec::new();
        if let Some(exact) = exact_pick(raw, &users) {
            picks.push(exact);
        }
        if chinese {
            if raw.len() >= 3
                && let Some(user) = user_prefix_pick(raw, &users)
            {
                picks.push(user);
            }
        } else {
            let mut prefixes = 0;
            for pick in top.iter().flatten() {
                if pick.key == raw
                    || prefixes == PREFIX_COMPLETIONS
                    || picks.iter().any(|known| known.key == pick.key)
                {
                    continue;
                }
                picks.push(*pick);
                prefixes += 1;
            }
            picks.sort_by(|a, b| b.score.total_cmp(&a.score));
        }

        let mut group = Vec::new();
        for pick in &picks {
            let text = pick.word;
            if group.iter().any(|(known, _)| *known == text) {
                continue;
            }
            if let Some(existing) = cands
                .iter_mut()
                .find(|other| other.text == text && other.pinned)
            {
                let mut cand = english_candidate(raw.len(), text, pick.key, pick.score);
                cand.pinned = true;
                *existing = cand;
                continue;
            }
            if cands
                .iter()
                .any(|other| other.text == text && (other.quick || other.no_learn))
            {
                continue;
            }
            group.push((
                text,
                english_candidate(raw.len(), text, pick.key, pick.score),
            ));
        }
        for (text, _) in &group {
            cands.retain(|other| other.text != *text);
        }

        let protected = leading_protected(cands);
        let strong = strong_chinese_head(cands, protected);
        let after_chinese = strong.map_or(protected + 1, |index| (index + 1).max(protected + 1));
        let english_first = !chinese
            || picks.first().is_some_and(|pick| {
                pick.key == raw && pick.confirmations >= REPEATED_CONFIRMATIONS
            });
        let first = if english_first {
            protected
        } else {
            after_chinese
        };
        for (_, cand) in group.into_iter().rev() {
            // Confirmed exact hits may take the top slot, but a learned prefix still
            // stays behind the backed Chinese head.
            let at = if chinese && cand.learn_key.as_deref() != Some(raw) {
                after_chinese
            } else {
                first
            };
            cands.insert(at, cand);
        }
    }
}

#[derive(Clone, Copy)]
struct Pick<'a> {
    key: &'a str,
    word: &'a str,
    score: f64,
    confirmations: u32,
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
        score += USER_BONUS
            + USER_WEIGHT * (f64::from(user.confirmations) + f64::from(user.uses)).ln_1p();
    }
    score
}

fn exact_pick<'a>(raw: &str, users: &[&'a EnglishEntry]) -> Option<Pick<'a>> {
    if let Some(user) = users.iter().copied().find(|user| user.key == raw) {
        return Some(Pick {
            key: &user.key,
            word: &user.word,
            score: score(
                raw,
                &user.key,
                &user.word,
                corpus_prior(&user.key),
                Some(user),
            ),
            confirmations: user.confirmations,
            user: true,
        });
    }
    let entry = static_entry(raw)?;
    Some(Pick {
        key: entry.key,
        word: entry.word,
        score: score(raw, entry.key, entry.word, entry.zipf_x100, None),
        confirmations: 0,
        user: false,
    })
}

fn user_prefix_pick<'a>(raw: &str, users: &[&'a EnglishEntry]) -> Option<Pick<'a>> {
    users
        .iter()
        .copied()
        .filter(|user| user.key != raw)
        .map(|user| Pick {
            key: &user.key,
            word: &user.word,
            score: score(
                raw,
                &user.key,
                &user.word,
                corpus_prior(&user.key),
                Some(user),
            ),
            confirmations: user.confirmations,
            user: true,
        })
        .max_by(|a, b| a.score.total_cmp(&b.score))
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

fn offer<'a>(top: &mut [Option<Pick<'a>>], pick: Pick<'a>) {
    if let Some(slot) = top
        .iter_mut()
        .find(|slot| slot.is_some_and(|known| known.key == pick.key))
    {
        let known = slot.as_ref().expect("matched occupied slot");
        if pick.user && !known.user || pick.score >= known.score {
            *slot = Some(pick);
        }
    } else if let Some(slot) = top.iter_mut().find(|slot| slot.is_none()) {
        *slot = Some(pick);
    } else {
        let Some((index, worst)) = top
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.map(|pick| (index, pick.score)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
        else {
            return;
        };
        if pick.score <= worst {
            return;
        }
        top[index] = Some(pick);
    }
    top.sort_by(|a, b| match (a, b) {
        (Some(a), Some(b)) => b.score.total_cmp(&a.score).then_with(|| a.key.cmp(b.key)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    });
}

fn english_candidate(raw_len: usize, text: &str, key: &str, score: f64) -> Candidate {
    let mut cand = Candidate::whole(raw_len, text, score);
    cand.words.clear();
    cand.full = false;
    cand.verbatim_english = true;
    cand.hint = Some("英文".to_string());
    cand.learn_key = Some(key.to_string());
    cand
}

fn static_entry(key: &str) -> Option<&'static StaticEntry> {
    let words = table();
    let index = words.partition_point(|entry| entry.key < key);
    words.get(index).filter(|entry| entry.key == key)
}

fn leading_protected(cands: &[Candidate]) -> usize {
    cands
        .iter()
        .take_while(|cand| cand.pinned || cand.quick || cand.no_learn)
        .count()
}

fn strong_chinese_head(cands: &[Candidate], from: usize) -> Option<usize> {
    if !has_chinese_reading(&cands[from..]) {
        return None;
    }
    let index = backed_chinese_head_index(cands, from)?;
    let head = &cands[index];
    ((head.words.len() == 1 && head.freq >= STRONG_CHINESE_FREQ) || head.learned_enough())
        .then_some(index)
}

fn backed_chinese_head_index(cands: &[Candidate], from: usize) -> Option<usize> {
    cands
        .iter()
        .enumerate()
        .skip(from)
        .find(|(_, cand)| backed_chinese_head(cand))
        .map(|(index, _)| index)
}

fn has_chinese_reading(available: &[Candidate]) -> bool {
    available.first().is_some_and(|head| {
        backed_chinese_head(head)
            // A dictionary-backed typo correction is still a Chinese reading.
            || (head.correction
                && head.edits > 0
                && head.freq > 0
                && head.spans.last().is_some_and(|span| span.1 >= 3)
                && usable_chinese(head))
            // A literal full spelling can justify staying in Chinese when the decoder
            // prefers a backed fuzzy reading, not when it only offers an unsupported join.
            || (head.edits > 0
                && head.lexical_evidence
                && usable_chinese(head)
                && available
                    .iter()
                    .any(|other| other.lexical_evidence && backed_chinese_head(other)))
    })
}

// 组合路径不能借用去重时由被舍弃整词带来的 trusted 位;必须有内部搭配证据。
fn backed_chinese_head(cand: &Candidate) -> bool {
    cand.exact
        && cand.edits == 0
        && usable_chinese(cand)
        && ((cand.words.len() == 1 && cand.trusted && cand.freq > 0) || cand.lexical_evidence)
}

fn usable_chinese(cand: &Candidate) -> bool {
    cand.full
        && !cand.rejected
        && !cand.weaker_reading
        && !cand.needs_clause_prefix
        && !cand.completion
}

fn continues_latin_clause(context: &str) -> bool {
    // A word boundary and a Latin-only current clause distinguish `I went` from `用 GitHub 写...`.
    if !context.ends_with(' ') {
        return false;
    }
    let clause = context
        .rsplit(['。', '！', '？', '；', '\n', '\r', '!', '?', ';'])
        .next()
        .unwrap_or_default();
    let clause = clause.rsplit_once(". ").map_or(clause, |(_, tail)| tail);
    clause.bytes().any(|b| b.is_ascii_alphabetic())
        && clause
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || matches!(b, b' ' | b'\''))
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
