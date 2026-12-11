//! Quality and diversity of composed sentences.

use crate::Candidate;

/// One fallback and up to four alternatives, fitting the default five-item page.
pub(crate) const MAX_COMPOSITIONS: usize = 5;
/// At most two close same-reading variants in that budget.
const MAX_NEAR_VARIANTS: usize = 2;

pub(crate) fn unlearned_composition(cand: &Candidate) -> bool {
    cand.words.len() > 1 && !cand.trusted && cand.freq == 0 && !cand.learned && cand.personal <= 0.0
}

pub(crate) fn select_compositions(
    cands: &[Candidate],
    input_end: usize,
    ranked: &[usize],
    folded: &[usize],
) -> Vec<usize> {
    use crate::decoder::{EXACT_SENTENCE_MARGIN, EXACT_WORD_MARGIN};

    let covers_input = |cand: &Candidate| {
        cand.full
            && cand.spans.first().is_some_and(|span| span.0 == 0)
            && cand.spans.last().is_some_and(|span| span.1 == input_end)
    };
    let composed = |index: usize| {
        let cand = &cands[index];
        unlearned_composition(cand) && covers_input(cand) && folded.binary_search(&index).is_err()
    };
    let fallback = if !cands.is_empty() && composed(0) {
        Some(0)
    } else {
        (0..cands.len())
            .find(|&i| composed(i) && !cands[i].rejected)
            .or_else(|| (0..cands.len()).find(|&i| composed(i)))
    };
    let mut selected = Vec::with_capacity(MAX_COMPOSITIONS);
    if let Some(best) = fallback {
        if composed(0) {
            selected.push((0, false));
        }
        for &index in ranked {
            if selected.len() == MAX_COMPOSITIONS {
                break;
            }
            if composed(index) && !selected.iter().any(|&(i, _)| i == index) {
                selected.push((index, false));
            }
        }
        if selected.is_empty() {
            selected.push((best, false));
        }
        let mut near_variants = 0;
        for (index, cand) in cands.iter().enumerate() {
            if selected.len() == MAX_COMPOSITIONS {
                break;
            }
            if selected.iter().any(|&(i, _)| i == index)
                || !composed(index)
                || cand.rejected
                || cand.correction
                || cand.completion
                || cand.weaker_reading
                || cand.channel > EXACT_WORD_MARGIN
            {
                continue;
            }
            let singles = cand
                .words
                .iter()
                .filter(|word| word.chars().count() == 1)
                .count();
            if !cand.lexical_evidence && singles > cand.text.chars().count() / 2 {
                continue;
            }
            let margin = if cand.lexical_evidence || singles == 0 && cand.channel == 0.0 {
                EXACT_SENTENCE_MARGIN
            } else {
                2.0 * EXACT_WORD_MARGIN
            };
            if cand.score + margin < cands[best].score {
                continue;
            }
            let near = selected.iter().filter(|&&(_, near)| !near).any(|&(i, _)| {
                let leader = &cands[i];
                same_family(leader, cand) && (leader.lexical_evidence || !cand.lexical_evidence)
            });
            if near && (near_variants == MAX_NEAR_VARIANTS || cand.channel > 0.0) {
                continue;
            }
            near_variants += usize::from(near);
            selected.push((index, near));
        }
    }
    selected.into_iter().map(|(index, _)| index).collect()
}

pub(crate) fn front_candidate(cand: &Candidate) -> bool {
    cand.pinned
        || cand.quick
        || cand.no_learn
        || cand.verbatim_english
        || cand.attested_context
        || cand.full
            && (cand.learned
                || cand.personal > 0.0
                || cand.trusted && !cand.weaker_reading && !cand.rejected)
}

/// Publish model-ranked sentences and keep all remaining sentences after the singles.
/// `folded` contains sorted display positions marked for removal by the model.
pub(crate) fn publish_ranked(
    cands: &mut Vec<Candidate>,
    input_end: usize,
    ranked: &[usize],
    folded: &[usize],
) -> bool {
    if !cands
        .iter()
        .any(|cand| cand.full && unlearned_composition(cand))
    {
        return false;
    }
    let selected = select_compositions(cands, input_end, ranked, folded);
    let tiers: Vec<_> = cands
        .iter()
        .enumerate()
        .map(|(index, cand)| {
            if index == 0 || selected.contains(&index) || front_candidate(cand) {
                0
            } else if cand.full && unlearned_composition(cand) {
                3
            } else if !cand.full && cand.text.chars().count() == 1 {
                2
            } else {
                1
            }
        })
        .collect();
    if tiers.is_sorted() {
        return false;
    }
    let mut later = [Vec::new(), Vec::new(), Vec::new()];
    let old = std::mem::take(cands);
    cands.reserve(old.len());
    for (cand, tier) in old.into_iter().zip(tiers) {
        if tier == 0 {
            cands.push(cand);
        } else {
            later[tier - 1].push(cand);
        }
    }
    cands.extend(later.into_iter().flatten());
    true
}

pub(crate) fn arrange(cands: &mut Vec<Candidate>, window: usize) {
    if window == 0 || cands.len() <= window {
        return;
    }
    let mut primary = Vec::with_capacity(window);
    let mut deferred = Vec::new();
    let mut end = 0;
    for (index, cand) in cands.iter().enumerate() {
        if primary.len() == window || !cand.full {
            break;
        }
        end = index + 1;
        if eligible(cand)
            && primary
                .iter()
                .any(|&i| eligible(&cands[i]) && same_family(&cands[i], cand))
        {
            deferred.push(index);
        } else {
            primary.push(index);
        }
    }
    if primary.len() != window || deferred.is_empty() {
        return;
    }
    let mut primary = primary.into_iter().peekable();
    let mut alternatives = Vec::with_capacity(deferred.len());
    let mut old = std::mem::take(cands).into_iter();
    let mut sorted = Vec::with_capacity(old.len());
    for (index, cand) in old.by_ref().take(end).enumerate() {
        if primary.peek() == Some(&index) {
            primary.next();
            sorted.push(cand);
        } else {
            alternatives.push(cand);
        }
    }
    sorted.extend(alternatives);
    sorted.extend(old);
    *cands = sorted;
}

fn eligible(cand: &Candidate) -> bool {
    cand.full
        && unlearned_composition(cand)
        && cand.consume >= 8
        && cand.exact
        && cand.edits == 0
        && !cand.correction
        && !cand.completion
        && !cand.quick
        && !cand.no_learn
        && !cand.pinned
        && !cand.attested_context
        && !cand.rejected
        && !cand.weaker_reading
        && !cand.needs_clause_prefix
        && cand.action.is_none()
        && cand.learn_key.is_some()
}

fn han(ch: char) -> bool {
    matches!(ch, '\u{4e00}'..='\u{9fff}')
}

/// Texts that differ at one Han character share the prefix and suffix around it.
pub(crate) fn near_text_signatures(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.char_indices()
        .filter(|&(_, ch)| han(ch))
        .map(|(index, ch)| (&text[..index], &text[index + ch.len_utf8()..]))
}

fn same_family(leader: &Candidate, candidate: &Candidate) -> bool {
    let Some(key) = leader.learn_key.as_deref() else {
        return false;
    };
    if !leader.exact
        || !candidate.exact
        || leader.learn_key != candidate.learn_key
        || leader.spans != candidate.spans
        || leader.consume != candidate.consume
        || !key.split('\'').all(lueying_dict::syllables::is_syllable)
        || leader.text.chars().count() != leader.consume
        || candidate.text.chars().count() != candidate.consume
    {
        return false;
    }
    let mut changed = false;
    for (left, right) in leader.text.chars().zip(candidate.text.chars()) {
        if left != right {
            if changed || !han(left) || !han(right) {
                return false;
            }
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests;
