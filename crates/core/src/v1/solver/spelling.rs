//! Intersect a complete typed word with installed regular readings. Branch on
//! raw boundaries and canonical initials, never on every possible expansion
//! of an abbreviated syllable. The initial index is only a shortlist: verify
//! each syllable (including layout alternates) before constructing an edge.
use super::*;

#[derive(Clone, Copy, Default)]
struct Span<'a> {
    end: usize,
    next: usize,
    letters: u32,
    sounds: &'a [Sound],
}

struct Walk<'a> {
    lex: &'a Lexicon<'a>,
    spans: Vec<Vec<Span<'a>>>,
    // Contiguous pinyin initials are already in the reusable span cache.
    simple: bool,
    shortest: [usize; 81],
    limit: usize,
    remaining: usize,
    found: Vec<ArcEdge>,
}

impl<'a> Walk<'a> {
    fn visit(&mut self, at: usize, key: &mut [u8; 8], path: &mut [Span<'a>; 8], depth: usize) {
        if self.remaining == 0 || self.shortest[at] > key.len() - depth {
            return;
        }
        self.remaining -= 1;
        if at == self.spans.len() {
            if depth >= 2 && !(self.simple && depth == at) {
                self.intersect(&key[..depth], &path[..depth]);
            }
            return;
        }
        for i in 0..self.spans[at].len() {
            let span = self.spans[at][i];
            path[depth] = span;
            let mut letters = span.letters;
            while letters != 0 {
                key[depth] = b'a' + letters.trailing_zeros() as u8;
                letters &= letters - 1;
                self.visit(span.next, key, path, depth + 1);
            }
        }
    }

    fn intersect(&mut self, key: &[u8], spans: &[Span]) {
        // All-exact walks already have a separate budget and index.
        if spans
            .iter()
            .all(|span| span.sounds.iter().all(|s| s.cost == 0))
        {
            return;
        }
        let mut ends = NO_ENDS;
        for (end, span) in ends.iter_mut().zip(spans) {
            *end = span.end as u8;
        }
        for row in self.lex.initial_readings(key) {
            let ids = &self.lex.reading(row)[..key.len()];
            let Some(cost) = ids.iter().zip(spans).try_fold(0, |cost, (&id, span)| {
                let sound = span.sounds.iter().find(|s| s.syl == id)?;
                Some(cost + sound.cost)
            }) else {
                continue;
            };
            if cost == 0 {
                continue;
            }
            // Preserve the best paid readings across all legal splits. Bound
            // allocation even for a two-syllable bucket with a very long tail.
            let prior = word_prior(row);
            let rank = (cost, Reverse(prior));
            let pos = self
                .found
                .partition_point(|e| (e.cost, Reverse(e.prior.unwrap())) <= rank);
            if pos < self.limit {
                if self.found.len() == self.limit {
                    self.found.pop();
                }
                self.found.insert(
                    pos,
                    ArcEdge {
                        start: 0,
                        end: self.spans.len(),
                        text: EdgeText::from_str(self.lex.surface(word_id(row))),
                        ids: EdgeIds::from_slice(ids),
                        prior: Some(prior),
                        cost,
                        kind: ChannelKind::Abbreviation,
                        source: 2,
                        pin: None,
                        ends,
                    },
                );
            }
        }
    }
}

pub(super) fn propose(
    lex: &Lexicon,
    raw: &str,
    layout: u64,
    exhaustive: bool,
    out: &mut Vec<ArcEdge>,
) {
    if lex.base.is_none() || raw.len() < 3 || raw.starts_with('\'') {
        return;
    }
    let mut walk = Walk {
        lex,
        spans: (0..raw.len()).map(|_| Vec::new()).collect(),
        simple: layout == 0 && !raw.contains('\''),
        shortest: [usize::MAX; 81],
        limit: if exhaustive {
            usize::MAX
        } else {
            V1Policy::INITIAL_READINGS
        },
        remaining: if exhaustive {
            usize::MAX
        } else {
            V1Policy::GRAPH_VISIT_LIMIT
        },
        found: Vec::new(),
    };
    // Dead suffixes and words longer than LYB1's eight syllables never
    // consume a visit. Prefer longer, more specific spellings under pressure.
    walk.shortest[raw.len()] = 0;
    for at in (0..raw.len()).rev() {
        let part = raw[at..].split('\'').next().unwrap();
        for len in (1..=part.len().min(if layout == 0 { 8 } else { 2 })).rev() {
            let end = at + len;
            let next = raw.len() - raw[end..].trim_start_matches('\'').len();
            if walk.shortest[next] >= 8 {
                continue;
            }
            // A layout's one-key row is exactly the union of its installed
            // pairs. No correction or tail completion can enter this walk.
            let sounds = lex.spellings(&part[..len], layout);
            if sounds.is_empty() {
                continue;
            }
            let mut letters = 0;
            for s in sounds {
                let Some(initial) = lex
                    .canonical
                    .get(usize::from(s.syl))
                    .and_then(|name| name.bytes().next())
                else {
                    continue;
                };
                letters |= 1 << (initial - b'a');
            }
            walk.shortest[at] = walk.shortest[at].min(1 + walk.shortest[next]);
            walk.spans[at].push(Span {
                end,
                next,
                letters,
                sounds,
            });
        }
    }
    walk.visit(0, &mut [0; 8], &mut [Span::default(); 8], 0);
    out.extend(walk.found);
}

#[cfg(test)]
mod tests {
    use super::*;
    use brain_stat::StatBrain;

    #[test]
    fn arbitrary_mixtures_keep_cuts_and_installed_polyphonic_readings() {
        let (base, lm) = stage3::tiny_assets(160);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let assets = stage3::assets();
        for (syllables, ids) in [(["ha", "ha", "ge"], [1, 1, 2]), (["ha"; 3], [1; 3])] {
            for mask in 0..8u32 {
                for sep in ["", "'"] {
                    let mut raw = String::new();
                    let mut cuts = NO_ENDS;
                    for (i, syl) in syllables.iter().enumerate() {
                        if i != 0 {
                            raw.push_str(sep);
                        }
                        raw.push_str(if mask & (1 << i) == 0 { syl } else { &syl[..1] });
                        cuts[i] = raw.len() as u8;
                    }
                    let q = stage3::query(&raw, &assets);
                    let p = e.brain.prepare(&q, &mut EncodeCache(vec![]));
                    let graph = e.graph(&q, &p, &raw, false, 0);
                    let edge = graph[raw.len()]
                        .iter()
                        .find(|edge| {
                            edge.start == 0 && edge.text.as_str() == "哈哈蛤" && *edge.ids == ids
                        })
                        .unwrap_or_else(|| panic!("missing {raw}"));
                    assert_eq!(edge.ends, cuts);
                    assert_eq!(
                        edge.cost,
                        mask.count_ones() as i32 * V1Policy::ABBREVIATION_COST
                    );
                    assert_eq!(e.offline(&q, true, true), e.cold_check(&q), "{raw}");
                }
            }
        }
        for raw in ["ha'h'ge", "hahge", "hhge", "ha'h'ge'", "hahg", "hha'ge"] {
            let q = stage3::query(raw, &assets);
            let page = e.offline(&q, true, true);
            assert_eq!(page, e.cold_check(&q));
            let a = page
                .first_window()
                .iter()
                .find(|a| a.display.as_ref() == "哈哈蛤")
                .unwrap_or_else(|| panic!("{raw}"));
            assert!(a.trusted_lexical_long() && !a.flags.exact && !a.flags.automatic);
            assert_eq!(a.rest(raw), Some(""));
            assert_eq!(a.learn, [LearnPolicy::None]);
            assert_eq!(
                a.evidence[0].reading.as_ref().unwrap().id,
                reading_id(&[1, 1, 2])
            );
        }
        for raw in ["h'a'hge", "hagh", "hhg'e"] {
            let mut edges = vec![];
            propose(&e.lex, raw, 0, false, &mut edges);
            assert!(edges.is_empty(), "{raw}");
        }
    }

    #[test]
    fn short_spelling_never_proves_an_unrelated_reading_or_an_edit() {
        let (base, lm) = stage3::tiny_assets(160);
        // The same initial can stand for either syllable; only the
        // retroflex one accepts sh. Reuse the ordinary channel's rows.
        let mut lex = Lexicon::load(&base).unwrap();
        let channel = Lexicon::small(&[("sha", "哈"), ("sa", "蛤")]);
        lex.spell.extend(channel.spell);
        let e = CandidateEngine::new(lex, StatBrain::load(&lm).unwrap(), Default::default());
        let mut edges = Vec::new();
        propose(&e.lex, "shhage", 0, false, &mut edges);
        let edge = edges.iter().find(|e| e.text.as_str() == "哈哈蛤").unwrap();
        assert_eq!(edge.ends[..3], [2, 4, 6]);
        assert_eq!(edge.cost, V1Policy::ABBREVIATION_COST);
        assert_eq!(&*edge.ids, &[1, 1, 2]);
        edges.clear();
        propose(&e.lex, "hahash", 0, false, &mut edges);
        assert!(!edges.is_empty() && edges.iter().all(|e| e.ids[2] == 1));
        for raw in ["s'hhage", "shaghe", "shhgei"] {
            edges.clear();
            propose(&e.lex, raw, 0, false, &mut edges);
            assert!(edges.is_empty());
        }
    }

    #[test]
    fn layout_abbreviations_match_only_installed_pairs() {
        let (base, lm) = stage3::tiny_assets(160);
        let mut lex = Lexicon::load(&base).unwrap();
        for layout in 0..4 {
            lex.add_pair(layout, *b"ba", 1);
            lex.add_pair(layout, *b"c;", 2);
        }
        let e = CandidateEngine::new(lex, StatBrain::load(&lm).unwrap(), Default::default());
        let assets = stage3::assets();
        for layout in 1..=4 {
            for raw in ["b'bac;", "bab'c;", "b'b'c;", "babac"] {
                let mut q = stage3::query(raw, &assets);
                q.scheme = SchemeId(layout);
                q.stamp.scheme = q.scheme;
                let page = e.offline(&q, true, true);
                assert_eq!(page, e.cold_check(&q));
                assert!(
                    page.items().iter().any(|a| a.trusted_lexical_long()
                        && !a.flags.exact
                        && &*a.display == "哈哈蛤"),
                    "{raw}"
                );
            }
        }
    }

    #[test]
    fn a_single_key_syllable_cannot_exclude_an_abbreviation_at_the_same_cut() {
        let e = CandidateEngine::new(
            Lexicon::small(&[
                ("ta", "他"),
                ("m", "呣"),
                ("men", "们"),
                ("jia", "家"),
                ("you", "有"),
            ]),
            StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            Default::default(),
        );
        let assets = stage3::assets();
        let page = e.offline(&stage3::query("tmjy", &assets), false, true);
        assert!(
            page.first_window()
                .iter()
                .any(|a| &*a.display == "他们" && a.rest("tmjy") == Some("jy") && !a.flags.exact)
        );
    }

    #[test]
    fn compose_cuts_follow_complete_syllables_but_explicit_cuts_stay_selectable() {
        let e = CandidateEngine::new(
            Lexicon::small(&[
                ("qu", "曲"),
                ("bu", "不"),
                ("tong", "同"),
                ("shi", "是"),
                ("de", "的"),
                ("e", "饿"),
            ]),
            StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            Default::default(),
        );
        let assets = stage3::assets();
        for (raw, word, cut, short) in [
            ("qu", "曲", 2, 1),
            ("butong", "不同", 6, 3),
            ("shide", "是的", 5, 4),
            ("shidequ", "是的", 5, 4),
        ] {
            let mut q = stage3::query(raw, &assets);
            let page = e.offline(&q, true, true);
            let cuts: Vec<_> = page
                .items()
                .iter()
                .filter(|a| &*a.display == word)
                .map(|a| a.cut().unwrap().byte())
                .collect();
            assert_eq!(cuts, [cut], "{raw}");
            q.goal = Goal::ToCut(RawPos::new(raw, short).unwrap());
            q.stamp.goal = q.goal.clone();
            assert!(
                e.offline(&q, false, true)
                    .items()
                    .iter()
                    .any(|a| &*a.display == word && a.rest(raw) == Some(&raw[short..]))
            );
        }
    }
}
