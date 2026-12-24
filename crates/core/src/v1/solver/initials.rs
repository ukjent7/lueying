//! Direct dictionary actions with abbreviated syllables. Select the graph's
//! starting prior before search; admission never adjusts a path's score.
use super::*;

// LYB1 stores at most eight syllables per word.
const MAX_KEYS: usize = 8;

// Without left context, a whole dictionary abbreviation has a standalone
// start prior. The abbreviation margins compare paths under that prior;
// using the unigram backoff instead can change both the beam and the winner.
// Choose it once, before pruning, for *all* paths including short prefixes.
// This supplies no contextual gain and never certifies a candidate's reading.
impl<B: Proposer> CandidateEngine<'_, B> {
    pub(super) fn graph_history(&self, q: &Query, p: &Prepared) -> StateRef {
        let history = initial(p);
        let raw = q.raw;
        if history.0 != brain_stat::NEUTRAL_HISTORY
            || !self.brain.statistical_only()
            || self.brain.stat().lm.is_none()
            || q.scheme.0 != 0
            || q.goal != Goal::Compose
            || !(3..=MAX_KEYS).contains(&raw.len())
            || !raw.bytes().all(|b| b.is_ascii_lowercase())
        {
            return history;
        }

        // No contextual exception is possible here. The index is ordered
        // by decreasing prior, so one lookup rules out ineligible keys.
        let mut readings = self.lex.initial_readings(raw.as_bytes());
        let floor = prior_floor(raw.len(), readings.len());
        if readings.next().is_none_or(|row| word_prior(row) < floor) {
            return history;
        }

        // Preserve the fragment prior when a full spelling also exists.
        // Even here restrict() still verifies each actual abbreviation.
        let mut exact = [false; MAX_KEYS + 1];
        exact[0] = true;
        for end in 1..=raw.len() {
            exact[end] = (0..end).any(|start| {
                exact[start]
                    && self
                        .lex
                        .spell
                        .get(&raw[start..end])
                        .is_some_and(|row| row.iter().any(|sound| sound.cost == 0))
            });
        }
        if exact[raw.len()] {
            history
        } else {
            StateRef(u64::from(dict::BOS))
        }
    }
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
    if stat.lm.is_none() {
        return false;
    }
    let Some(mut left) = brain_stat::contextual_history(q) else {
        return false;
    };
    let mut neutral = brain_stat::NEUTRAL_HISTORY;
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
// retains the leading distinct ends. Missing competition cannot certify space.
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

// Keep the actual edge proof through pruning. Neither a homograph, a
// correction nor another cut of the same reading can supply this evidence.
#[derive(Clone, Copy)]
pub(super) struct Spelling {
    prior: u16,
    len: u8,
    full: u8,
    trailing_only: bool,
    initials: [u8; 8],
}

impl Spelling {
    pub(super) fn from_edge(q: &Query, lex: &Lexicon, edge: &ArcEdge) -> Option<Self> {
        if edge.start != 0
            || edge.kind != ChannelKind::Abbreviation
            || edge.source != 2
            || edge.ids.len() < 3
        {
            return None;
        }
        let mut start = 0;
        let mut full = 0;
        let mut last_paid = false;
        let mut initials = [0; 8];
        for (i, &id) in edge.ids.iter().enumerate() {
            let end = usize::from(edge.ends[i]);
            let keys = q.raw.get(start..end)?;
            initials[i] = lex.canonical[usize::from(id)].as_bytes()[0];
            // Single-key vowels and m/n can be exact, but they give no
            // extra discrimination over the corresponding initial key.
            last_paid = !lex
                .spellings(keys, q.scheme.0)
                .iter()
                .any(|s| s.syl == id && s.cost == 0);
            full += u8::from(keys.len() > 1 && !last_paid);
            start = q.raw.len() - q.raw[end..].trim_start_matches('\'').len();
        }
        Some(Self {
            prior: edge.prior?,
            len: edge.ids.len() as u8,
            full,
            trailing_only: last_paid && edge.cost == V1Policy::ABBREVIATION_COST,
            initials,
        })
    }

    fn mixed(self, full_spelling: bool, margin: Option<i64>) -> Reason {
        let decisive = margin.is_some_and(|m| m >= V1Policy::INITIAL_FIRST_MARGIN);
        let minimum = if self.full >= 2 && (!self.trailing_only || decisive) {
            V1Policy::INITIAL_PRIOR_FIVE_PLUS
        } else {
            V1Policy::INITIAL_PRIOR
        };
        if self.prior < minimum
            || margin.is_some_and(|m| m < -V1Policy::INITIAL_FOUR_DEFICIT)
            || full_spelling && !decisive
        {
            return Reason::OutOfDomain;
        }
        // One trailing initial can just be the next syllable in progress.
        if !full_spelling
            && !self.trailing_only
            && self.prior >= V1Policy::INITIAL_PRIOR
            && decisive
        {
            Reason::Dictionary
        } else {
            Reason::DictionaryLater
        }
    }
}

pub(super) fn restrict(
    q: &Query,
    lex: &Lexicon<'_>,
    stat: &brain_stat::StatBrain<'_>,
    proofs: &[(usize, Spelling)],
    full_spelling: bool,
    actions: &mut [Action],
) {
    let raw = q.raw;
    let complete = |a: &Action| a.rest(raw) == Some("") && a.trusted_lexical_long();
    let exact = actions
        .iter()
        .enumerate()
        .filter(|(_, a)| complete(a) && a.flags.exact)
        .max_by_key(|(_, a)| a.score)
        .map(|(i, _)| i);
    // Keep the historical one-word cap for short exact inputs.
    if exact.is_some() && raw.len() <= 5 && !raw.contains('\'') {
        for (i, a) in actions.iter_mut().enumerate() {
            if Some(i) != exact && complete(a) {
                a.quality.reason = Reason::OutOfDomain;
            }
        }
        return;
    }
    if q.goal != Goal::Compose || !actions.iter().any(|a| complete(a) && !a.flags.exact) {
        return;
    }

    let mut candidates = Vec::new();
    let mut crowd = None;
    for (i, spelling) in proofs {
        let i = *i;
        let a = &actions[i];
        if !complete(a) || a.flags.exact || a.quality.reason.rejected() || exact.is_some() {
            continue;
        }
        let prior = spelling.prior;
        let len = usize::from(spelling.len);
        let margin = lead(raw, a, actions);
        let reason = if spelling.full == 0 {
            // Include the tail even for separated initials and layouts. A
            // canonical initial may cover more syllables than a typed digraph.
            let key = &spelling.initials[..len];
            let count = match crowd {
                Some((previous, count)) if previous == key => count,
                _ => {
                    let count = lex.initial_readings(key).len();
                    crowd = Some((key, count));
                    count
                }
            };
            let floor = prior_floor(len, count);
            let minimum = prior_floor(len, 1);
            if prior < minimum {
                continue;
            }
            // The full tail remains a veto on space. For a secondary slot,
            // cap the collision tax at three frequency doublings and require
            // a close race against *all* complete writes, including phrases.
            let strong = prior >= floor || contextual(q, stat, &a.display);
            let placement = placement(len, margin);
            if strong && placement != Reason::OutOfDomain {
                placement
            } else if !full_spelling
                && prior >= floor.min(V1Policy::INITIAL_FAMILIAR)
                && margin.is_some_and(|m| m >= -V1Policy::INITIAL_THREE_LEAD)
            {
                Reason::DictionaryReserve
            } else {
                continue;
            }
        } else {
            spelling.mixed(full_spelling, margin)
        };
        if !reason.rejected() {
            candidates.push((i, reason, prior));
        }
    }
    candidates.sort_by_key(|&(i, _, prior)| (Reverse(actions[i].score), Reverse(prior), i));
    let winner = candidates.first().copied();
    // Two very familiar, nearly tied writes can share secondary slots. Never
    // relax the first-position test or spend a slot on a duplicate reading.
    let pair = winner.and_then(|(i, reason, prior)| {
        if reason == Reason::Dictionary || prior < V1Policy::INITIAL_FAMILIAR || full_spelling {
            return None;
        }
        candidates
            .iter()
            .find(|&&(j, r, p)| {
                r == Reason::DictionaryReserve
                    && p >= V1Policy::INITIAL_FAMILIAR
                    && actions[j].effect != actions[i].effect
                    && actions[i].score.saturating_sub(actions[j].score)
                        <= V1Policy::INITIAL_THREE_LEAD
            })
            .map(|&(j, _, _)| j)
    });
    for (i, a) in actions.iter_mut().enumerate() {
        if complete(a) && !a.flags.exact {
            a.quality.reason = match winner {
                Some((j, _, _)) if pair.is_some() && (i == j || Some(i) == pair) => {
                    Reason::DictionaryReserve
                }
                Some((j, reason, _)) if i == j => reason,
                _ if a.quality.reason.rejected() => a.quality.reason,
                _ => Reason::OutOfDomain,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Single-key syllables m/n and the split ha/ha coexist with longer readings.
    fn ambiguous_base(prior: u8) -> Vec<u8> {
        let rows = [
            ("a", '啊'),
            ("ha", '哈'),
            ("hao", '好'),
            ("m", '呣'),
            ("n", '嗯'),
            ("ming", '明'),
            ("nian", '年'),
            ("ni", '你'),
            ("men", '们'),
            ("mei", '没'),
            ("na", '那'),
            ("me", '么'),
        ];
        let mut syllables = Vec::new();
        let mut chars = Vec::new();
        let mut readings = Vec::new();
        let mut trie = Vec::<[u16; 4]>::new();
        for (i, (name, ch)) in rows.into_iter().enumerate() {
            let id = i as u16 + 1;
            syllables.extend_from_slice(name.as_bytes());
            syllables.resize((i + 1) * 8, 0);
            chars.extend([ch as u32, ch as u32]);
            readings.extend([ch as u32, u32::from(id) | (3 << 16)]);
            let mut node = 0;
            for key in name.bytes().map(u16::from) {
                node = if let Some(edge) = trie.iter().find(|e| e[0] == node && e[1] == key) {
                    edge[2]
                } else {
                    let next = trie.len() as u16 + 1;
                    trie.push([node, key, next, 0]);
                    next
                };
            }
            trie[node as usize - 1][3] = id;
        }
        let readings = readings
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let segments = [
            4,
            '好' as u32,
            0,
            1,
            4,
            '明' as u32,
            1,
            2,
            4,
            '没' as u32,
            2,
            3,
        ];
        stage3::asset_file(
            b"LYB1",
            0x10001,
            1,
            &[
                (0, "好啊好啊明年你们没你那么".as_bytes()),
                (4, &[0, 12, 24, 36].map(u32::to_le_bytes).concat()),
                (
                    8,
                    &chars
                        .into_iter()
                        .flat_map(u32::to_le_bytes)
                        .collect::<Vec<_>>(),
                ),
                (8, &syllables),
                (8, &readings),
                (8, &readings),
                (
                    0,
                    include_bytes!("../../../../../extensions/shuangpin/layouts.json"),
                ),
                (0, &[]),
                (1, &[prior; 3]),
                (16, &segments.map(u32::to_le_bytes).concat()),
                (4, &[]),
                (16, &[]),
                (6, &[]),
                (
                    8,
                    &trie
                        .into_iter()
                        .flatten()
                        .flat_map(u16::to_le_bytes)
                        .collect::<Vec<_>>(),
                ),
            ],
        )
    }

    #[test]
    fn standalone_initials_use_one_start_prior_without_context_credit() {
        let assets = stage3::assets();
        let (base, lm) = stage3::tiny_assets(prior_floor(3, 2) as u8);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            brain_stat::StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let bos = u64::from(dict::BOS);
        for (raw, allowed, left, expected) in [
            ("hhh", true, "", bos),
            ("hhh", false, "笑", bos),
            ("hhh", true, "笑。", bos),
            ("hhh", true, "笑", (bos << 16) | u64::from(token('笑'))),
            ("hhg", true, "", bos),
            ("hgg", true, "", brain_stat::NEUTRAL_HISTORY),
            ("hahaha", true, "", brain_stat::NEUTRAL_HISTORY),
        ] {
            let mut q = stage3::query(raw, &assets);
            q.grant.context = allowed;
            q.stamp.grant = q.grant;
            q.context.left = left;
            let p = e.brain.prepare(&q, &mut EncodeCache(vec![]));
            assert_eq!(
                e.graph_history(&q, &p).0,
                expected,
                "{raw} {allowed} {left}"
            );
            if expected == bos {
                assert!(!contextual(&q, &e.brain, "哈哈蛤"));
            }
        }

        // Crossing the abbreviation boundary changes the starting state
        // even if reusable statistical columns share every preceding key.
        for raw in ["hh", "hhh", "hhhh", "hhh", "hh"] {
            let q = stage3::query(raw, &assets);
            assert_eq!(e.offline(&q, true, true), e.cold_check(&q), "{raw}");
            let expected = if raw == "hhh" {
                bos
            } else {
                brain_stat::NEUTRAL_HISTORY
            };
            assert_eq!(e.cache.borrow().as_ref().unwrap().cols[0][0].h.0, expected);
        }

        // The same lexical row is too weak for the crowded key but meets
        // the minimum on its alternate reading.
        let (base, lm) = stage3::tiny_assets(prior_floor(3, 1) as u8);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            brain_stat::StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        for (raw, expected) in [("hhh", brain_stat::NEUTRAL_HISTORY), ("hhg", bos)] {
            let q = stage3::query(raw, &assets);
            let p = e.brain.prepare(&q, &mut EncodeCache(vec![]));
            assert_eq!(e.graph_history(&q, &p).0, expected, "{raw}");
        }
    }

    #[test]
    fn mnnm_and_haha_cannot_borrow_an_unrelated_exact_cut() {
        let assets = stage3::assets();
        let (_, lm) = stage3::tiny_assets(100);
        for prior in [82, 110] {
            let base = ambiguous_base(prior);
            let e = CandidateEngine::new(
                Lexicon::load(&base).unwrap(),
                brain_stat::StatBrain::load(&lm).unwrap(),
                Default::default(),
            );
            for (raw, expected) in [
                ("mnnm", &["明年你们", "没你那么"][..]),
                ("haha", &["好啊好啊"][..]),
            ] {
                let q = stage3::query(raw, &assets);
                let p = e.brain.prepare(&q, &mut EncodeCache(vec![]));
                assert_eq!(e.graph_history(&q, &p), initial(&p));
                let mut actions = e.search(&q, raw, "", false, false, Ends::All);
                for &word in expected {
                    assert!(
                        actions.iter().any(|a| a.trusted_lexical_long()
                            && !a.flags.exact
                            && &*a.display == word),
                        "{word}"
                    );
                }
                // Isolate the prior floor by supplying a decisive graph lead.
                // The real page below retains the actual graph competition.
                let winning =
                    actions.iter().map(|a| a.score).max().unwrap() + V1Policy::INITIAL_FIRST_MARGIN;
                actions
                    .iter_mut()
                    .find(|a| a.trusted_lexical_long())
                    .unwrap()
                    .score = winning;
                let graph = e.graph(&q, &p, raw, false, 0);
                for a in &mut actions {
                    a.quality.reason = Reason::Missing;
                }
                let proofs: Vec<_> = actions
                    .iter()
                    .enumerate()
                    .filter_map(|(i, a)| {
                        let edge = graph[raw.len()].iter().find(|e| {
                            e.text.as_str() == a.display.as_ref() && e.source == 2 && e.start == 0
                        })?;
                        Some((i, Spelling::from_edge(&q, &e.lex, edge)?))
                    })
                    .collect();
                restrict(&q, &e.lex, &e.brain, &proofs, true, &mut actions);
                let admitted = actions
                    .iter()
                    .filter(|a| a.trusted_lexical_long() && a.quality.reason != Reason::OutOfDomain)
                    .count();
                assert_eq!(admitted, usize::from(prior == 110), "{raw} {prior}");
                let page = e.offline(&q, true, true);
                assert_eq!(page, e.cold_check(&q));
                if prior == 82 || raw == "haha" {
                    assert!(!page.items().iter().any(Action::trusted_lexical_long));
                }
            }
            let q = stage3::query("haoahaoa", &assets);
            assert!(
                e.offline(&q, false, true)
                    .items()
                    .iter()
                    .any(|a| a.flags.exact && &*a.display == "好啊好啊")
            );
        }
    }

    #[test]
    fn close_familiar_initials_share_only_secondary_slots() {
        let assets = stage3::assets();
        let (base, lm) = stage3::tiny_assets(150);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            brain_stat::StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let q = stage3::query("hhh", &assets);
        let mut actions = e.search(&q, q.raw, "", false, false, Ends::All);
        let mut proofs = vec![];
        for (i, a) in actions.iter_mut().enumerate() {
            a.score = if a.trusted_lexical_long() {
                a.quality.reason = Reason::Missing;
                let prior = if proofs.is_empty() { 150 } else { 135 };
                proofs.push((
                    i,
                    Spelling {
                        prior,
                        len: 3,
                        full: 0,
                        trailing_only: false,
                        initials: *b"hhh\0\0\0\0\0",
                    },
                ));
                1000 - proofs.len() as i64 * 200
            } else {
                0
            };
        }
        assert_eq!(proofs.len(), 2);
        for prior in [99, 135] {
            proofs[1].1.prior = prior;
            let mut pool = actions.clone();
            restrict(&q, &e.lex, &e.brain, &proofs, false, &mut pool);
            let page = project(q.stamp.clone(), pool, &[]);
            assert_eq!(page.items()[0].quality.route, Route::Short);
            let long: Vec<_> = page
                .first_window()
                .iter()
                .filter(|a| a.trusted_lexical_long())
                .collect();
            assert_eq!(long.len(), if prior == 99 { 1 } else { 2 });
            assert!(long.iter().all(|a| a.quality.route == Route::PassLater));
        }
    }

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
