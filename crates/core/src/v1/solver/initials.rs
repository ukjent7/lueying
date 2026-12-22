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

// Measure the word independently of the cursor. A likely prefix in
// context must not license a rare ending. Order counts history tokens,
// so order >= 2 links overlapping triples across the entire word.
struct Support {
    cost: i32,
    triples: bool,
    longest: bool,
}

impl Support {
    fn isolated(lm: &dict::Language<'_>, text: &str) -> Self {
        let mut h = 0;
        let mut support = Self {
            cost: 0,
            triples: true,
            longest: true,
        };
        for (i, c) in text.chars().enumerate() {
            let t = token(c);
            let (score, order) = lm.score_with_match(h, t);
            support.cost -= brain_stat::StatBrain::scalar_score(t, score);
            support.triples &= order >= i.min(2);
            support.longest &= order == i.min(4);
            h = h << 16 | u64::from(t);
        }
        support
    }

    fn admits(&self, len: usize, prior: u16) -> bool {
        let budget =
            V1Policy::INITIAL_ISOLATED_COST + (len as i32 - 4) * V1Policy::INITIAL_EXTRA_COST;
        if prior >= V1Policy::INITIAL_PRIOR_LONGER {
            // Allow a missing link for frequent words, within the same
            // cost budget, or a costly start with continuous support.
            return self.triples || self.cost <= budget;
        }
        if prior == V1Policy::INITIAL_MODAL_PRIOR {
            return self.longest && self.cost <= budget - V1Policy::INITIAL_EXTRA_COST;
        }
        prior > V1Policy::INITIAL_MODAL_PRIOR && self.triples && self.cost <= budget
    }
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
    let relief = (q.raw.len() as i64 - 3).min(2) * V1Policy::INITIAL_MARGIN_STEP;
    if lead < -V1Policy::INITIAL_MAX_DEFICIT - relief {
        Reason::OutOfDomain
    } else if lead >= (first - relief).max(1) {
        Reason::Dictionary
    } else {
        Reason::DictionaryLater
    }
}

pub(super) fn restrict(
    q: &Query,
    raw: &str,
    lex: &Lexicon<'_>,
    lm: Option<&dict::Language<'_>>,
    actions: &mut [Action],
) {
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
    let winner = if initials {
        // The graph's bounded, prior-ordered index gives the strongest
        // matching reading per surface. Skip further readings once tested.
        let mut readings = [("", 0); V1Policy::INITIAL_READINGS];
        for (slot, (row, _)) in readings.iter_mut().zip(lex.abbreviated(raw.as_bytes())) {
            *slot = (lex.surface(word_id(row)), word_prior(row));
        }
        words.sort_by_key(|(_, a)| Reverse(a.score));
        let mut checked = [false; V1Policy::INITIAL_READINGS];
        words.into_iter().find_map(|(i, a)| {
            let j = readings
                .iter()
                .position(|&(text, _)| text == a.display.as_ref())?;
            let (text, prior) = readings[j];
            if checked[j] || prior < V1Policy::INITIAL_MODAL_PRIOR {
                return None;
            }
            checked[j] = true;
            let admit = if raw.len() == 3 {
                prior >= V1Policy::INITIAL_PRIOR_THREE
            } else if let Some(model) = lm {
                Support::isolated(model, text).admits(raw.len(), prior)
            } else {
                prior >= V1Policy::INITIAL_PRIOR_LONGER
            };
            admit.then(|| (i, placement(q, actions, a)))
        })
    } else {
        // Other modes retain the historical short-input cap only.
        if raw.len() > 5 {
            return;
        }
        words
            .into_iter()
            .min_by_key(|(_, a)| Reverse(a.score))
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
    fn weaker_priors_require_more_continuous_support() {
        let modal = V1Policy::INITIAL_MODAL_PRIOR;
        let mut support = Support {
            cost: V1Policy::INITIAL_ISOLATED_COST,
            triples: true,
            longest: false,
        };
        assert!(support.admits(4, modal + 1));
        assert!(!support.admits(4, modal));
        support.longest = true;
        assert!(!support.admits(4, modal));
        assert!(support.admits(5, modal));
        assert!(!support.admits(5, modal - 1));
        support.longest = false;
        support.triples = false;
        assert!(!support.admits(5, modal + 1));
        assert!(support.admits(5, V1Policy::INITIAL_PRIOR_LONGER));
        support.cost += 1;
        assert!(!support.admits(4, V1Policy::INITIAL_PRIOR_LONGER));
    }

    #[test]
    fn longer_inputs_relax_competition_but_never_win_on_a_tie() {
        let raw = "bcdfgh";
        let assets = stage3::assets();
        let mut q = stage3::query(raw, &assets);
        q.context.left = "有前文";
        let end = RawPos::new(raw, raw.len()).unwrap();
        let word = write("甲乙丙丁戊己", end, vec![], 0);
        let mut other = write("甲乙丙丁戊庚", end, vec![], 0);
        let compare = |a: &Action| placement(&q, std::slice::from_ref(a), &word);
        assert_eq!(compare(&other), Reason::DictionaryLater);
        other.score = -V1Policy::INITIAL_MARGIN_STEP;
        assert_eq!(compare(&other), Reason::Dictionary);
        other.score = V1Policy::INITIAL_MAX_DEFICIT + 1;
        assert_eq!(compare(&other), Reason::DictionaryLater);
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
