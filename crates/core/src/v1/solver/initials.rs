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

// Raw reading count is a cheap measure of key ambiguity, including the
// tail outside the proposal budget. A polyphonic word still competes as
// one write. On sparse long keys keep the historical modal bin.
fn prior_floor(len: usize, readings: usize) -> u16 {
    if len >= 5 {
        return V1Policy::INITIAL_PRIOR_FIVE_PLUS;
    }
    V1Policy::INITIAL_PRIOR + V1Policy::INITIAL_PRIOR_DOUBLING * readings.max(1).ilog2() as u16
}

// Only a crowded key can need this check. History may disambiguate a
// familiar word, never lift an unobserved one above the lexical minimum.
// Compare against the same text in isolation. The graph already includes
// the authorized history, so this difference is never added to its score.
fn contextual(q: &Query, stat: &brain_stat::StatBrain<'_>, text: &str) -> bool {
    if !q.grant.context || q.context.left.is_empty() || stat.lm.is_none() {
        return false;
    }
    let mut left = dict::language_history(q.context.left, |_, _| {});
    if left == u64::from(dict::BOS) {
        return false;
    }
    let mut neutral = 0;
    let mut gain = 0;
    for t in text.chars().take(4).map(token) {
        gain += i64::from(stat.score(left, t)) - i64::from(stat.score(neutral, t));
        left = left << 16 | u64::from(t);
        neutral = neutral << 16 | u64::from(t);
    }
    gain >= V1Policy::INITIAL_CONTEXT_GAIN
}

// Prefixes pay a suffix estimate and have no completion bonus. Only compare
// with other complete writes, including losing compositions. The fast path
// retains the best two distinct ends. Missing competition cannot certify space.
fn placement(len: usize, lead: Option<i64>) -> Reason {
    let Some(lead) = lead else {
        return Reason::DictionaryLater;
    };
    let first = V1Policy::INITIAL_FIRST_MARGIN;
    match len {
        3 if lead < V1Policy::INITIAL_THREE_LEAD => Reason::OutOfDomain,
        3 if lead < first + V1Policy::INITIAL_THREE_LEAD => Reason::DictionaryLater,
        4 if lead < -V1Policy::INITIAL_FOUR_DEFICIT => Reason::OutOfDomain,
        _ if lead < first => Reason::DictionaryLater,
        _ => Reason::Dictionary,
    }
}

fn lead(raw: &str, word: &Action, actions: &[Action]) -> Option<i64> {
    actions
        .iter()
        .filter(|a| !a.alias() && a.rest(raw) == Some("") && a.effect != word.effect)
        .map(|a| a.score)
        .max()
        .map(|other| word.score.saturating_sub(other))
}

pub(super) fn restrict(
    q: &Query,
    raw: &str,
    lex: &Lexicon<'_>,
    stat: &brain_stat::StatBrain<'_>,
    actions: &mut [Action],
) {
    if !(3..=8).contains(&raw.len()) || raw.contains('\'') {
        return;
    }
    let words: Vec<_> = actions
        .iter()
        .enumerate()
        .filter(|(_, a)| a.rest(raw) == Some("") && a.trusted_lexical_long())
        .collect();
    if words.is_empty() {
        return;
    }
    let initials = q.scheme.0 == 0
        && q.goal == Goal::Compose
        && q.raw == raw
        && words.iter().all(|(_, a)| !a.flags.exact)
        && !full_spelling(lex, raw);
    let winner = if initials {
        // Without a full spelling every whole reading has nonzero channel
        // cost, so these are exactly the graph's bounded proposals. Use the
        // graph once for ranking, with no second prior bonus or fallback
        // through weaker words when the strongest fails competition.
        let readings = lex.initial_readings(raw.as_bytes());
        let floor = prior_floor(raw.len(), readings.len());
        let minimum = prior_floor(raw.len(), 1);
        readings
            .take(V1Policy::INITIAL_READINGS)
            .take_while(|row| word_prior(row) >= minimum)
            .filter_map(|row| {
                let text = lex.surface(word_id(row));
                let (i, a) = words
                    .iter()
                    .copied()
                    .filter(|(_, a)| a.display.as_ref() == text)
                    .min_by_key(|(_, a)| Reverse(a.score))?;
                Some((i, a, word_prior(row)))
            })
            .min_by_key(|(_, a, _)| Reverse(a.score))
            .map(|(i, a, prior)| {
                let mut reason = placement(raw.len(), lead(raw, a, actions));
                if reason != Reason::OutOfDomain
                    && prior < floor
                    && !contextual(q, stat, &a.display)
                {
                    reason = Reason::OutOfDomain;
                }
                (i, reason)
            })
    } else {
        // Other modes retain the historical short-input cap only.
        if raw.len() > 5 {
            return;
        }
        words
            .into_iter()
            .max_by_key(|(_, a)| a.score)
            .map(|(i, _)| (i, Reason::Missing))
    };
    for (i, a) in actions.iter_mut().enumerate() {
        if a.trusted_lexical_long() {
            a.quality.reason = match winner {
                Some((j, reason)) if i == j => reason,
                _ => Reason::OutOfDomain,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_floor_counts_the_tail_beyond_the_beam() {
        assert_eq!(prior_floor(3, 1), 100);
        assert_eq!(prior_floor(4, 3), 110);
        assert_eq!(prior_floor(4, 4), 120);
        assert_eq!(prior_floor(3, 64), 160);
        assert_eq!(prior_floor(5, 2), 82);
    }

    #[test]
    fn display_and_space_need_different_evidence() {
        assert_eq!(placement(3, Some(511)), Reason::OutOfDomain);
        assert_eq!(placement(3, Some(512)), Reason::DictionaryLater);
        assert_eq!(placement(3, Some(1535)), Reason::DictionaryLater);
        assert_eq!(placement(3, Some(1536)), Reason::Dictionary);
        assert_eq!(placement(4, Some(-1025)), Reason::OutOfDomain);
        assert_eq!(placement(4, Some(-1024)), Reason::DictionaryLater);
        assert_eq!(placement(4, Some(1023)), Reason::DictionaryLater);
        assert_eq!(placement(4, Some(1024)), Reason::Dictionary);
        assert_eq!(placement(4, None), Reason::DictionaryLater);
        assert_eq!(placement(5, Some(-4000)), Reason::DictionaryLater);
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
        assert_eq!(lead(raw, &word, &others), None);
        others.push(candidate("甲乙丁", 3, -100));
        assert_eq!(lead(raw, &word, &others), Some(100));
        assert_eq!(lead(raw, &others[2], &others), Some(-101));
    }
}
