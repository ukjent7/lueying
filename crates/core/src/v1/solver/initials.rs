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

// Compare the same word with and without cursor history. After four
// tokens the histories coincide, so the rest contributes no context gain.
#[derive(Default)]
struct Support {
    cost: i32,
    gain: i32,
    continuous: bool,
}

impl Support {
    fn measure(lm: &dict::Language<'_>, text: &str, mut left: u64) -> Self {
        let mut h = 0;
        let mut s = Self {
            continuous: true,
            ..Self::default()
        };
        for (i, c) in text.chars().enumerate() {
            let t = token(c);
            let (score, order) = lm.score_with_match(h, t);
            let base = brain_stat::StatBrain::scalar_score(t, score);
            s.cost -= base;
            s.continuous &= order >= i.min(2);
            if left != h {
                s.gain += brain_stat::StatBrain::scalar_score(t, lm.score(left, t)) - base;
            }
            h = h << 16 | u64::from(t);
            left = left << 16 | u64::from(t);
        }
        s
    }
}

// Minimum prior for ordinary admission. Below it we require extra
// evidence and retain the short leader even on a large graph margin.
fn frequency_floor(len: usize) -> u16 {
    match len {
        3 => V1Policy::INITIAL_PRIOR_THREE,
        4 => V1Policy::INITIAL_PRIOR_LONGER,
        _ => V1Policy::INITIAL_PRIOR_FIVE_PLUS,
    }
}

fn placement(len: usize, prior: u16, support: &Support, lead: Option<i64>) -> Reason {
    let strong = prior >= frequency_floor(len);
    let supported = support.gain >= V1Policy::INITIAL_CONTEXT_GAIN;
    let budget = V1Policy::INITIAL_ISOLATED_COST + (len as i32 - 4) * V1Policy::INITIAL_EXTRA_COST;
    // With only three initials rely on the high frequency floor. For
    // longer words cap isolated cost even when the context fits well.
    if (len > 3 || !strong) && support.cost > budget {
        return Reason::OutOfDomain;
    }
    // A marginal reading must win on its own graph score. For dense
    // initials also require independent evidence from the left context.
    if !strong {
        return if support.continuous && lead.is_some_and(|m| m > 0) && (len >= 5 || supported) {
            Reason::DictionaryLater
        } else {
            Reason::OutOfDomain
        };
    }
    let first = if supported {
        V1Policy::INITIAL_FIRST_MARGIN
    } else {
        V1Policy::INITIAL_FIRST_WITHOUT_CONTEXT
    };
    match lead {
        Some(m) if m < -V1Policy::INITIAL_MAX_DEFICIT => Reason::OutOfDomain,
        Some(m) if m >= first => Reason::Dictionary,
        _ => Reason::DictionaryLater,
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

// Rank by the sum of graph and dictionary scores only to choose among
// direct words. Neither the space margin nor graph scores get this bonus.
fn rank(score: i64, prior: u16) -> i64 {
    score.saturating_add(ArcEdge::log_prior(prior))
}

// Sentence boundaries reset the model even with a nonempty editor buffer.
fn left_history(q: &Query) -> u64 {
    if !q.grant.context || q.context.left.is_empty() {
        return 0;
    }
    let h = dict::language_history(q.context.left, |_, _| {});
    if h == u64::from(dict::BOS) { 0 } else { h }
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
    let mut words = actions
        .iter()
        .enumerate()
        .filter(|(_, a)| a.rest(raw) == Some("") && a.trusted_lexical_long())
        .peekable();
    if words.peek().is_none() {
        return;
    }
    let initials = q.scheme.0 == 0
        && q.goal == Goal::Compose
        && q.raw == raw
        && words.clone().all(|(_, a)| !a.flags.exact)
        && !full_spelling(lex, raw);
    let winner = if initials {
        let len = raw.len();
        let left = left_history(q);
        // Keep the best graph path per surface in the same bounded
        // reading index as the fast search. Readings are prior-ordered.
        let mut readings = [("", 0, None); V1Policy::INITIAL_READINGS];
        for (slot, (row, _)) in readings.iter_mut().zip(lex.abbreviated(raw.as_bytes())) {
            *slot = (lex.surface(word_id(row)), word_prior(row), None);
        }
        for (i, a) in words {
            if let Some((_, _, best)) = readings.iter_mut().find(|r| r.0 == a.display.as_ref())
                && best.is_none_or(|j: usize| actions[j].score < a.score)
            {
                *best = Some(i);
            }
        }
        let minimum = match len {
            3 => V1Policy::INITIAL_PRIOR_LONGER,
            4 => V1Policy::INITIAL_MODAL_PRIOR + 1,
            _ => V1Policy::INITIAL_MODAL_PRIOR,
        };
        let lead = competition(raw, actions);
        let mut winner = None;
        for (text, prior, index) in readings {
            let Some(i) = index else { continue };
            if prior < minimum || (len < 5 && left == 0 && prior < frequency_floor(len)) {
                continue;
            }
            let a = &actions[i];
            let value = rank(a.score, prior);
            if winner.is_some_and(|(v, _, _)| v >= value) {
                continue;
            }
            let margin = lead(a);
            if margin.is_some_and(|m| m < -V1Policy::INITIAL_MAX_DEFICIT) {
                continue;
            }
            let support = match lm {
                None if prior < V1Policy::INITIAL_PRIOR_LONGER => continue,
                _ if len == 3 && left == 0 => Support::default(),
                Some(model) => Support::measure(model, text, left),
                None => Support::default(),
            };
            let reason = placement(len, prior, &support, margin);
            if reason != Reason::OutOfDomain {
                winner = Some((value, i, reason));
            }
        }
        winner.map(|(_, i, reason)| (i, reason))
    } else {
        // Other modes retain the historical short-input cap only.
        if raw.len() > 5 {
            return;
        }
        words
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
    fn prior_can_break_close_contests_but_cannot_buy_space() {
        assert!(rank(-300, 120) > rank(0, 105));
        assert!(rank(-900, 120) < rank(0, 105));
        let s = Support::default();
        assert_eq!(placement(4, 120, &s, Some(-300)), Reason::DictionaryLater);
        assert_eq!(placement(4, 120, &s, None), Reason::DictionaryLater);
        assert_eq!(placement(5, 120, &s, Some(1)), Reason::DictionaryLater);
        assert_eq!(placement(4, 120, &s, Some(-1025)), Reason::OutOfDomain);
    }

    #[test]
    fn weak_words_need_corroboration_and_never_take_space() {
        let mut s = Support {
            continuous: true,
            ..Support::default()
        };
        assert_eq!(placement(4, 100, &s, Some(2000)), Reason::OutOfDomain);
        assert_eq!(placement(5, 82, &s, Some(2000)), Reason::DictionaryLater);
        s.gain = V1Policy::INITIAL_CONTEXT_GAIN;
        assert_eq!(placement(4, 100, &s, Some(2000)), Reason::DictionaryLater);
        assert_eq!(placement(4, 100, &s, Some(0)), Reason::OutOfDomain);
        s.continuous = false;
        assert_eq!(placement(4, 100, &s, Some(2000)), Reason::OutOfDomain);
        s.cost = V1Policy::INITIAL_ISOLATED_COST + 1;
        assert_eq!(placement(4, 130, &s, Some(2000)), Reason::OutOfDomain);
    }

    #[test]
    fn only_authorized_in_sentence_history_counts() {
        let assets = stage3::assets();
        let mut q = stage3::query("xyz", &assets);
        q.context.left = "前文。";
        assert_eq!(left_history(&q), 0);
        q.context.left = "前文";
        assert_ne!(left_history(&q), 0);
        q.grant.context = false;
        assert_eq!(left_history(&q), 0);
    }

    #[test]
    fn actual_gain_reduces_space_margin() {
        let mut s = Support::default();
        let margin = Some(V1Policy::INITIAL_FIRST_MARGIN);
        assert_eq!(placement(4, 120, &s, margin), Reason::DictionaryLater);
        s.gain = V1Policy::INITIAL_CONTEXT_GAIN;
        assert_eq!(placement(4, 120, &s, margin), Reason::Dictionary);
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
