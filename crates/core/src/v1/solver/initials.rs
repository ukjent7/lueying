//! Direct dictionary actions for one key per syllable. Leave graph scores
//! intact: they also support prefixes and compete with sentence hypotheses.
use super::*;

// Some strings of initials are also ordinary full spellings. Preserve the
// existing page for every exact syllable segmentation, even if the beam
// dropped all complete exact paths. The caller bounds this walk to 8 bytes.
fn full_spelling(lex: &Lexicon<'_>, raw: &str) -> bool {
    let mut reachable = [false; 9];
    reachable[0] = true;
    for end in 1..=raw.len() {
        reachable[end] = (0..end).any(|start| {
            reachable[start]
                && lex
                    .spell
                    .get(&raw[start..end])
                    .is_some_and(|sounds| sounds.iter().any(|s| s.cost == 0))
        });
    }
    reachable[raw.len()]
}

// Minimum prior for an abbreviated dictionary word. The installed asset only
// stores this quantised prior, so admission uses it directly instead of adding
// a second, weakly calibrated confidence model.
fn frequency_floor(len: usize) -> u16 {
    match len {
        3 => V1Policy::INITIAL_PRIOR_THREE,
        4 => V1Policy::INITIAL_PRIOR_LONGER,
        _ => V1Policy::INITIAL_PRIOR_FIVE_PLUS,
    }
}

// Admission and first-slot competition are separate questions. A word must
// clear the lexical floor first. Its graph margin then decides whether it may
// be the implicit first choice. Every admitted word remains available later.
fn placement(len: usize, prior: u16, lead: Option<i64>) -> Reason {
    if prior < frequency_floor(len) {
        return Reason::OutOfDomain;
    }
    if lead.is_some_and(|m| m >= V1Policy::INITIAL_FIRST_MARGIN) {
        Reason::Dictionary
    } else {
        Reason::DictionaryLater
    }
}

// Never compare a prefix (charged for the unconsumed keys) or a second
// explanation of the same effect. The fast search retains two distinct ends.
fn competition<'a>(raw: &str, actions: &'a [Action]) -> impl Fn(&Action) -> Option<i64> + use<'a> {
    let complete = actions
        .iter()
        .filter(|a| !a.alias() && a.rest(raw) == Some(""));
    let best = complete.clone().max_by_key(|a| a.score);
    let runner = best.and_then(|top| {
        complete
            .filter(|a| a.effect != top.effect)
            .max_by_key(|a| a.score)
    });
    move |word| {
        let other = best.filter(|a| a.effect != word.effect).or(runner)?;
        Some(word.score.saturating_sub(other.score))
    }
}

// Rank only to choose among admitted dictionary surfaces. Space decisions use
// the original graph score and the explicit Dictionary/Later reason.
fn rank(score: i64, prior: u16) -> i64 {
    score.saturating_add(ArcEdge::log_prior(prior))
}

pub(super) fn restrict(
    q: &Query,
    raw: &str,
    lex: &Lexicon<'_>,
    _lm: Option<&dict::Language<'_>>,
    actions: &mut [Action],
) {
    if !(3..=8).contains(&raw.len()) || raw.contains('\'') {
        return;
    }
    let words = actions
        .iter()
        .enumerate()
        .filter(|(_, a)| a.rest(raw) == Some("") && a.trusted_lexical_long())
        .map(|(i, a)| (i, a.display.to_string(), a.score, a.flags.exact))
        .collect::<Vec<_>>();
    if words.is_empty() {
        return;
    }
    let initials = q.scheme.0 == 0
        && q.goal == Goal::Compose
        && q.raw == raw
        && words.iter().all(|(_, _, _, exact)| !exact)
        && !full_spelling(lex, raw);
    if !initials {
        // Other modes retain the historical short-input cap only.
        if raw.len() > 5 {
            return;
        }
        let winner = words
            .iter()
            .max_by_key(|(_, _, score, _)| *score)
            .map(|(i, _, _, _)| *i);
        for (i, a) in actions.iter_mut().enumerate() {
            if a.trusted_lexical_long() {
                a.quality.reason = if Some(i) == winner {
                    Reason::Missing
                } else {
                    Reason::OutOfDomain
                };
            }
        }
        return;
    }

    // The lexicon stream is prior ordered and already bounded for the fast
    // path. Keep a few distinct surfaces, rather than letting one homophone
    // consume the whole recall budget.
    let lead = competition(raw, actions);
    let mut admitted = Vec::<(i64, usize, Reason)>::new();
    for (row, _) in lex
        .abbreviated(raw.as_bytes())
        .take(V1Policy::INITIAL_READINGS)
    {
        let surface = lex.surface(word_id(row));
        let Some((index, _, score, _)) = words
            .iter()
            .filter(|(_, text, _, _)| text == surface)
            .max_by_key(|(_, _, score, _)| *score)
        else {
            continue;
        };
        let reason = placement(raw.len(), word_prior(row), lead(&actions[*index]));
        if reason != Reason::OutOfDomain {
            admitted.push((rank(*score, word_prior(row)), *index, reason));
        }
    }
    admitted.sort_unstable_by_key(|(score, _, _)| Reverse(*score));
    admitted.truncate(V1Policy::INITIAL_DICTIONARY_CANDIDATES);
    let mut reasons = std::collections::HashMap::new();
    for (_, index, reason) in admitted {
        reasons.insert(index, reason);
    }
    drop(lead);
    for (i, a) in actions.iter_mut().enumerate() {
        if a.trusted_lexical_long() {
            a.quality.reason = reasons.get(&i).copied().unwrap_or(Reason::OutOfDomain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prior_floor_is_length_sensitive() {
        assert_eq!(placement(3, 139, Some(4000)), Reason::OutOfDomain);
        assert_eq!(placement(3, 140, Some(4000)), Reason::Dictionary);
        assert_eq!(placement(4, 119, Some(4000)), Reason::OutOfDomain);
        assert_eq!(placement(4, 120, Some(0)), Reason::DictionaryLater);
        assert_eq!(placement(5, 81, None), Reason::OutOfDomain);
        assert_eq!(placement(5, 82, None), Reason::DictionaryLater);
    }

    #[test]
    fn first_slot_requires_a_clear_graph_lead() {
        assert_eq!(placement(4, 120, Some(1023)), Reason::DictionaryLater);
        assert_eq!(placement(4, 120, Some(1024)), Reason::Dictionary);
        assert_eq!(placement(4, 120, None), Reason::DictionaryLater);
    }

    #[test]
    fn full_spelling_allows_alternative_syllable_cuts() {
        let lex = Lexicon::small(&[("xian", "先"), ("xi", "西"), ("an", "安"), ("nan", "南")]);
        assert!(full_spelling(&lex, "xianan"));
        assert!(full_spelling(&lex, "xinan"));
        assert!(!full_spelling(&lex, "xna"));
    }

    #[test]
    fn only_distinct_complete_writes_determine_the_lead() {
        let raw = "xyz";
        let candidate =
            |text, cut, score| write(text, RawPos::new(raw, cut).unwrap(), vec![], score);
        let word = candidate("甲乙丙", 3, 0);
        let mut others = vec![candidate("甲乙丙", 3, 1), candidate("甲", 1, 100)];
        assert_eq!(competition(raw, &others)(&word), None);
        others.push(candidate("甲乙丁", 3, -100));
        let lead = competition(raw, &others);
        assert_eq!(lead(&word), Some(100));
        assert_eq!(lead(&others[2]), Some(-101));
    }
}
