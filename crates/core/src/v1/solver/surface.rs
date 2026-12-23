//! A reading-independent segmentation prior for complete statistical writes.
//! Keep the graph scores for beam search, cross-cut comparisons and calibration.
use super::*;

const K: usize = V1Policy::SURFACE_CANDIDATES;

// Minimum number of internal word boundaries. Every scalar can stand alone.
// Never infer a new channel edge (or lexical admission) from a surface hit.
fn cuts(text: &str, contains: impl Fn(&str) -> bool) -> Option<u8> {
    const MAX: u8 = V1Policy::SURFACE_MAX_CUTS;
    let mut offsets = [0; 81];
    let mut len = 0;
    for (i, c) in text.char_indices() {
        if !plain_han(c) || len == 80 {
            return None;
        }
        offsets[len] = i;
        len += 1;
    }
    if len < 3 {
        return None;
    }
    offsets[len] = text.len();
    // LYB1 words span at most eight scalars. Saturating the cost bounds
    // both the influence of long phrases and the number of lookups.
    let mut parts = [0u8; 81];
    for end in 1..=len {
        let mut best = parts[end - 1].min(MAX);
        for start in end.saturating_sub(8)..end - 1 {
            if parts[start] < best && contains(&text[offsets[start]..offsets[end]]) {
                best = parts[start];
            }
        }
        parts[end] = best + 1;
    }
    Some(parts[len] - 1)
}

#[derive(Default)]
pub struct Guidance {
    pub prefix: Option<[char; 2]>,
    /// Positive only if the original winner also wins on structure.
    pub lead: i64,
    #[cfg(test)]
    pub order: [usize; K],
}

// One slot per output, independent of the number of ways it can be spelled.
// The fast column borrows from its text buffer before discarding losing ends.
pub(super) type Shortlist<'a> = [(Reverse<i64>, &'a str); K + 1];

pub(super) fn shortlist<'a>(candidates: impl Iterator<Item = (i64, &'a str)>) -> Shortlist<'a> {
    // One extra raw score bounds all unseen competitors.
    let mut top = [(Reverse(i64::MIN), ""); K + 1];
    for (score, text) in candidates {
        let key = (Reverse(score), text);
        if key >= top[K] {
            continue;
        }
        let at = top.partition_point(|&old| old < key);
        if top[..at].iter().any(|&(_, t)| t == text) {
            continue;
        }
        let end = top[at..]
            .iter()
            .position(|&(_, t)| t == text)
            .map_or(K, |i| at + i);
        top.copy_within(at..end, at + 1);
        top[at] = key;
    }
    top
}

pub(super) fn rank(top: &Shortlist<'_>, contains: impl Fn(&str) -> bool) -> Guidance {
    // Stop at the first short or non-Han result. Never promote a long
    // continuation over it, or borrow its score as evidence for a phrase.
    let mut ranked = [(Reverse(0), "", 0); K];
    let mut n = 0;
    for (i, &(Reverse(score), text)) in top[..K].iter().enumerate() {
        let Some(count) = cuts(text, &contains) else {
            break;
        };
        let cost = i64::from(count) * V1Policy::SURFACE_BOUNDARY;
        ranked[i] = (Reverse(score - cost), text, i);
        n += 1;
    }
    ranked[..n].sort_unstable();
    let mut result = Guidance::default();
    if n >= 2 {
        let (Reverse(best), text, index) = ranked[0];
        let mut chars = text.chars();
        result.prefix = Some([chars.next().unwrap(), chars.next().unwrap()]);
        // No credit for a missing rival. Even a zero-cost segmentation
        // outside the reranked block must not be able to erase the lead.
        let (Reverse(second), _, _) = ranked[1];
        let (Reverse(outside), _) = top[n];
        if index == 0 {
            result.lead = best.saturating_sub(second.max(outside)).max(0);
        }
    }
    #[cfg(test)]
    {
        result.order = std::array::from_fn(|i| if i < n { ranked[i].2 } else { i });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimum_cuts_are_bounded_and_not_greedy() {
        let lex = |s: &str| matches!(s, "甲乙丙" | "甲乙" | "丙丁戊");
        assert_eq!(cuts("甲乙丙丁戊", lex), Some(1));
        assert_eq!(cuts("甲乙丙", lex), Some(0));
        assert_eq!(cuts("甲乙丙丁戊己庚辛壬癸", lex), Some(4));
        assert_eq!(cuts("甲乙", lex), None);
        assert_eq!(cuts("甲乙a", lex), None);
        assert_eq!(cuts(&"甲".repeat(81), lex), None);
    }

    #[test]
    fn one_slot_per_surface_and_no_reading_bonus() {
        let rows = [
            (0, "环境变成"),
            (-3000, "环境编程"),
            (-500, "环境编程"),
            (-50, "环境变成"),
        ];
        let top = shortlist(rows.into_iter());
        assert_eq!(top[1], (Reverse(-500), "环境编程"));
        assert_eq!(top[2].1, "");
        let g = rank(&top, |s| matches!(s, "环境" | "变成" | "环境编程"));
        assert_eq!(&g.order[..2], &[1, 0]);
        assert_eq!(g.lead, 0);
        assert_eq!(g.prefix, Some(['环', '境']));
        assert_eq!(top, shortlist(rows.into_iter().rev()));
    }

    #[test]
    fn short_effects_block_reranking_and_still_compete() {
        let rows = [
            (0, "甲乙丙"),
            (-600, "甲乙丁"),
            (-700, "甲乙"),
            (-800, "甲乙戊"),
        ];
        let lex = |s: &str| matches!(s, "乙丙" | "甲乙戊");
        let g = rank(&shortlist(rows.into_iter()), lex);
        assert_eq!(&g.order[..4], &[0, 1, 2, 3]);
        assert_eq!(g.lead, 0);
        assert_eq!(rank(&shortlist(rows[..2].iter().copied()), lex).lead, 1624);
        assert_eq!(rank(&shortlist(rows[..1].iter().copied()), lex).lead, 0);
    }

    #[test]
    fn the_first_unranked_effect_bounds_the_margin() {
        let words: Vec<_> = (0..K + 1)
            .map(|i| format!("甲乙{}", char::from_u32(0x4e00 + i as u32).unwrap()))
            .collect();
        let top = shortlist(
            words
                .iter()
                .enumerate()
                .rev()
                .map(|(i, s)| (-(i as i64), s.as_str())),
        );
        assert_eq!(top[K].1, words[K]);
        assert_eq!(rank(&top, |s| s == words[0]).lead, K as i64);
    }

    #[test]
    fn surface_winner_supports_a_second_prefix_without_withdrawing_the_first() {
        let assets = stage3::assets();
        let q = stage3::query("abc", &assets);
        let cut = RawPos::new(q.raw, 2).unwrap();
        let mut actions = [
            write("甲乙丙", q.cursor, vec![], 100),
            write("甲乙", cut, vec![], -800),
            write("甲丁", cut, vec![], -3000),
            write("甲戊", cut, vec![], -3000),
        ];
        for a in &mut actions {
            a.flags.continuable = true;
        }
        support_prefixes(&q, &mut actions, Some(['甲', '丁']));
        assert_eq!(actions.map(|a| a.score), [100, 99, -952, -3000]);
    }
}
