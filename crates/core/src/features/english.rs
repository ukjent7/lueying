//! 中文态的英文混输,保留专名大小写。
//!
//! 英文不重排中文,有可信中文时作为后一项。已知英文照常可选和学习,
//! 但早先自动上屏积累的词频不视为主动要求英文优先;可用置顶明确选择。

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::Candidate;

use crate::module::{CandidateContext, Capability, Manifest, Module};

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
        let text = match table().get(raw) {
            Some(&text) => text,
            None if cands.is_empty() => raw,
            None => return,
        };
        let mut cand = Candidate::whole(raw.len(), text, 0.0);
        cand.words.clear();
        cand.full = false;
        cand.verbatim_english = true;
        cand.hint = Some("英文".to_string());
        cand.learn_key = Some(raw.to_string());
        // 同文的显式候选不能被英文装饰去重掉。置顶英文仍按英文上屏,不接入中文词序。
        if let Some(existing) = cands
            .iter_mut()
            .find(|other| other.text == text && (other.pinned || other.quick || other.no_learn))
        {
            if existing.pinned {
                cand.pinned = true;
                *existing = cand;
            }
            return;
        }
        cands.retain(|other| other.text != text);
        let fixed = cands
            .iter()
            .take_while(|other| {
                other.pinned
                    || other.quick
                    || other.no_learn
                    || other.attested_context
                    || other.learned_enough()
            })
            .count();
        let chinese_first =
            !continues_latin_clause(ctx.context) && has_chinese_reading(&cands[fixed..]);
        cands.insert(fixed + usize::from(chinese_first), cand);
    }
}

fn has_chinese_reading(available: &[Candidate]) -> bool {
    available.first().is_some_and(|head| {
        backed_chinese_head(head)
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

fn table() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| {
        include_str!("../../data/en.tsv")
            .lines()
            .filter_map(|line| {
                let (key, word) = line.split_once('\t')?;
                (!key.is_empty() && !word.is_empty()).then_some((key, word))
            })
            .collect()
    })
}

#[cfg(test)]
#[path = "english_tests.rs"]
mod tests;
