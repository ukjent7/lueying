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
    full_order: bool,
}

impl Support {
    fn measure(lm: &dict::Language<'_>, text: &str, mut left: u64) -> Self {
        let mut h = 0;
        let mut s = Self {
            continuous: true,
            full_order: true,
            ..Self::default()
        };
        for (i, c) in text.chars().enumerate() {
            let t = token(c);
            let (score, order) = lm.score_with_match(h, t);
            let base = brain_stat::StatBrain::scalar_score(t, score);
            s.cost -= base;
            s.continuous &= order >= i.min(2);
            s.full_order &= order == i.min(4);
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

// Page admission answers "is this a familiar unit?" independently of
// space selection. A strong context may resolve ambiguity but cannot make
// a rare string common. Missing model evidence only supports the prior tier.
fn placement(len: usize, prior: u16, support: &Support, lead: Option<i64>) -> Reason {
    let floor = frequency_floor(len);
    let common = prior >= floor;
    let contextual = support.gain >= V1Policy::INITIAL_CONTEXT_GAIN;
    let budget = V1Policy::INITIAL_ISOLATED_COST + (len as i32 - 4) * V1Policy::INITIAL_EXTRA_COST;
    // A weaker dictionary prior must be matched by a stronger standalone
    // likelihood, in the same log units. At the modal code there is no
    // useful frequency resolution left, so require every history to match.
    let surplus = ArcEdge::log_prior(prior) - ArcEdge::log_prior(floor);
    let margin = lead.unwrap_or_default();
    if !common {
        // A graph deficit consumes the remaining budget. Backoff alone
        // cannot rescue a losing word, even when its characters are cheap.
        let deficit = margin.min(0);
        let headroom = i64::from(budget - support.cost) + surplus;
        // Three initials have many unrelated readings. Require enough
        // positive evidence to offset the prior shortfall as well.
        if (len == 3 && !contextual && margin < -surplus)
            || !support.continuous
            || ((prior == V1Policy::INITIAL_MODAL_PRIOR || deficit < 0) && !support.full_order)
            || headroom + deficit < 0
        {
            return Reason::OutOfDomain;
        }
    } else if len > 3 && support.cost > budget {
        return Reason::OutOfDomain;
    }

    // The graph already includes the left context. Don't add its gain
    // again. Only a common word with an independent lead may take space.
    let first = if contextual || (len >= 4 && prior >= V1Policy::INITIAL_PRIOR_THREE) {
        V1Policy::INITIAL_FIRST_MARGIN
    } else {
        V1Policy::INITIAL_FIRST_WITHOUT_CONTEXT
    };
    if common && lead.is_some_and(|m| m >= first) {
        return Reason::Dictionary;
    }

    // Use the same prior adjustment as word selection, centered at the
    // length-specific floor.
    if margin.saturating_add(surplus) >= 0 || contextual {
        Reason::DictionaryLater
    } else {
        Reason::DictionaryReserve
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
        let minimum = if len == 3 || lm.is_none() {
            V1Policy::INITIAL_PRIOR_LONGER
        } else {
            V1Policy::INITIAL_MODAL_PRIOR
        };
        let lead = competition(raw, actions);
        let mut winner = None;
        for (text, prior, index) in readings {
            let Some(i) = index else { continue };
            if prior < minimum {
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
                _ if len == 3 && left == 0 && prior >= frequency_floor(len) => Support::default(),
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
        assert_eq!(placement(4, 120, &s, Some(1024)), Reason::Dictionary);
    }

    #[test]
    fn lower_frequency_requires_independent_support_and_never_takes_space() {
        let mut s = Support::default();
        assert_eq!(placement(4, 100, &s, Some(2000)), Reason::OutOfDomain);
        s.continuous = true;
        assert_eq!(placement(4, 100, &s, Some(-300)), Reason::OutOfDomain);
        assert_eq!(placement(4, 82, &s, Some(2000)), Reason::OutOfDomain);
        s.full_order = true;
        assert_eq!(placement(4, 82, &s, Some(2000)), Reason::DictionaryLater);
        assert_eq!(placement(3, 110, &s, Some(0)), Reason::OutOfDomain);
        s.gain = V1Policy::INITIAL_CONTEXT_GAIN;
        assert_eq!(placement(3, 110, &s, Some(0)), Reason::DictionaryLater);
        s.cost = V1Policy::INITIAL_ISOLATED_COST;
        assert_eq!(placement(4, 82, &s, Some(2000)), Reason::OutOfDomain);
        s.cost += 1;
        assert_eq!(placement(4, 130, &s, Some(2000)), Reason::OutOfDomain);
    }

    #[test]
    fn lost_graph_score_spends_isolated_support_once() {
        let mut s = Support {
            cost: V1Policy::INITIAL_ISOLATED_COST - 5 * 36 - 300,
            continuous: true,
            full_order: true,
            ..Default::default()
        };
        assert_eq!(placement(4, 100, &s, Some(-300)), Reason::DictionaryReserve);
        assert_eq!(placement(4, 100, &s, Some(-301)), Reason::OutOfDomain);
        s.gain = V1Policy::INITIAL_CONTEXT_GAIN;
        assert_eq!(placement(4, 99, &s, Some(-300)), Reason::OutOfDomain);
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
        assert_eq!(placement(3, 120, &s, margin), Reason::DictionaryLater);
        s.gain = V1Policy::INITIAL_CONTEXT_GAIN;
        assert_eq!(placement(3, 120, &s, margin), Reason::Dictionary);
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
