//! Opening candidate window diversity; the deferred readings remain selectable.

use crate::Candidate;

pub(crate) fn arrange(cands: &mut Vec<Candidate>, window: usize) {
    if window == 0 || cands.len() <= window {
        return;
    }
    let mut primary = Vec::with_capacity(window);
    let mut deferred = Vec::new();
    let mut end = 0;
    for (index, cand) in cands.iter().enumerate() {
        if primary.len() == window {
            break;
        }
        end = index + 1;
        if eligible(cand) && primary.iter().any(|&i| same_family(&cands[i], cand)) {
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

// Exact composed paths are not marked trusted; that bit belongs to single-word paths.
fn eligible(cand: &Candidate) -> bool {
    cand.full
        && cand.words.len() > 1
        && cand.consume >= 8
        && cand.exact
        && cand.edits == 0
        && !cand.correction
        && !cand.completion
        && !cand.quick
        && !cand.no_learn
        && !cand.pinned
        && !cand.attested_context
        && !cand.learned_enough()
        && !cand.rejected
        && !cand.weaker_reading
        && !cand.needs_clause_prefix
        && cand.action.is_none()
        && cand.learn_key.is_some()
}

fn same_family(leader: &Candidate, candidate: &Candidate) -> bool {
    if !eligible(leader)
        || leader.learn_key != candidate.learn_key
        || leader.spans != candidate.spans
        || leader.consume != candidate.consume
        || leader.text.chars().count() != leader.consume
        || candidate.text.chars().count() != candidate.consume
    {
        return false;
    }
    let mut changed = false;
    for (left, right) in leader.text.chars().zip(candidate.text.chars()) {
        if left != right {
            if changed
                || !matches!(left, '\u{4e00}'..='\u{9fff}')
                || !matches!(right, '\u{4e00}'..='\u{9fff}')
            {
                return false;
            }
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests;
