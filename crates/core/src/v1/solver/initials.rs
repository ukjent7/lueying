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

fn placement(q: &Query, actions: &[Action], word: &Action) -> Reason {
    // A prefix pays for all the keys still to type. Comparing against it
    // alone inflates the apparent confidence of a complete dictionary hit.
    // The fast terminal search retains the top two distinct effects plus
    // every dictionary effect, sufficient for this comparison.
    let runner = actions
        .iter()
        .filter(|a| !a.alias() && a.effect != word.effect && a.rest(q.raw) == Some(""))
        .map(|a| a.score)
        .max();
    let Some(score) = runner else {
        return Reason::DictionaryLater;
    };
    let lead = word.score.saturating_sub(score);
    let first = if q.grant.context && !q.context.left.is_empty() {
        V1Policy::INITIAL_FIRST_MARGIN
    } else {
        V1Policy::INITIAL_FIRST_WITHOUT_CONTEXT
    };
    if lead < -V1Policy::INITIAL_MAX_DEFICIT {
        Reason::OutOfDomain
    } else if lead >= first {
        Reason::Dictionary
    } else {
        Reason::DictionaryLater
    }
}

pub(super) fn restrict(q: &Query, raw: &str, lex: &Lexicon<'_>, actions: &mut [Action]) {
    if !(3..=8).contains(&raw.len()) || raw.contains('\'') {
        return;
    }
    let mut words: Vec<_> = actions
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
    if initials {
        // Read from the same prior-ordered index as the graph. This keeps
        // frequency metadata out of the beam, cache and public action type.
        let floor = if raw.len() == 3 {
            V1Policy::INITIAL_PRIOR_THREE
        } else {
            V1Policy::INITIAL_PRIOR_LONGER
        };
        let common: Vec<_> = lex
            .abbreviated(raw.as_bytes())
            .take(V1Policy::INITIAL_READINGS)
            .take_while(|(row, _)| word_prior(row) >= floor)
            .map(|(row, _)| lex.surface(word_id(row)))
            .collect();
        words.retain(|(_, a)| common.contains(&a.display.as_ref()));
    } else if raw.len() > 5 {
        // Other modes retain the historical short-input cap only.
        return;
    }
    let winner = words
        .into_iter()
        .min_by_key(|(_, a)| Reverse(a.score))
        .map(|(i, a)| {
            (
                i,
                if initials {
                    placement(q, actions, a)
                } else {
                    Reason::Missing
                },
            )
        });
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
    fn full_spelling_allows_alternative_syllable_cuts() {
        let lex = Lexicon::small(&[("xian", "先"), ("xi", "西"), ("an", "安"), ("nan", "南")]);
        assert!(full_spelling(&lex, "xianan"));
        assert!(full_spelling(&lex, "xinan"));
        assert!(!full_spelling(&lex, "xna"));
    }

    #[test]
    fn only_distinct_complete_writes_determine_the_lead() {
        let raw = "xyz";
        let assets = stage3::assets();
        let mut q = stage3::query(raw, &assets);
        let candidate =
            |text, cut, score| write(text, RawPos::new(raw, cut).unwrap(), vec![], score);
        let word = candidate("甲乙丙", 3, 0);
        let mut others = vec![candidate("甲乙丙", 3, 1), candidate("甲", 1, 100)];
        assert_eq!(placement(&q, &others, &word), Reason::DictionaryLater);
        others.push(candidate("甲乙丁", 3, -V1Policy::INITIAL_FIRST_MARGIN));
        assert_eq!(placement(&q, &others, &word), Reason::DictionaryLater);
        q.context.left = "有前文";
        assert_eq!(placement(&q, &others, &word), Reason::Dictionary);
        q.grant.context = false;
        assert_eq!(placement(&q, &others, &word), Reason::DictionaryLater);
        others[2].score = -V1Policy::INITIAL_FIRST_WITHOUT_CONTEXT;
        assert_eq!(placement(&q, &others, &word), Reason::Dictionary);
        others[2].score = V1Policy::INITIAL_MAX_DEFICIT;
        assert_eq!(placement(&q, &others, &word), Reason::DictionaryLater);
        others[2].score += 1;
        assert_eq!(placement(&q, &others, &word), Reason::OutOfDomain);
    }
}
