//! Offline observations. No alternate admission path.
use super::*;
use brain_stat::{NEUTRAL_HISTORY, StatBrain, score_delta};
use std::collections::HashSet;

#[derive(Default)]
pub struct Trace {
    pub pool: Vec<Entry>,
    pub surface_lead: i64,
}

pub struct Entry {
    pub action: Action,
    pub before_compositions: Reason,
    pub after_compositions: Reason,
    pub composed_long: bool,
    pub aligned_syllables: Option<usize>,
}

impl Trace {
    pub(super) fn capture(
        &mut self,
        stamp: &InputStamp,
        limits: &[Threshold],
        actions: &[Action],
        before: Vec<Reason>,
        surface_lead: i64,
    ) {
        self.surface_lead = surface_lead;
        // Match reasons by original position, even for equivalent paths.
        let mut ranked: Vec<_> = actions
            .iter()
            .zip(before)
            .filter_map(|(a, before)| {
                Some((
                    action::classified(a.clone(), stamp, limits)?,
                    before,
                    a.quality.reason,
                ))
            })
            .collect();
        let compare = action::comparator(false);
        ranked.sort_by(|a, b| compare(&a.0, &b.0));
        let mut seen = HashSet::new();
        self.pool = ranked
            .into_iter()
            .filter(|(a, ..)| seen.insert(a.effect.clone()))
            .map(|(action, before_compositions, after_compositions)| Entry {
                composed_long: action.composed_long(),
                aligned_syllables: action.chinese_alignment(stamp).map(Iterator::count),
                action,
                before_compositions,
                after_compositions,
            })
            .collect();
    }

    /// Prefix scores include suffix costs and are incomparable.
    pub fn rival(&self, raw: &str) -> Option<usize> {
        let top = &self.pool.first()?.action;
        if top.rest(raw) != Some("") || top.alias() {
            return None;
        }
        self.pool.iter().position(|e| {
            e.action.effect != top.effect && !e.action.alias() && e.action.rest(raw) == Some("")
        })
    }
}

#[derive(serde::Serialize)]
pub struct LanguageFeatures {
    pub unknown: bool,
    pub first: i32,
    pub weakest_transition: Option<i32>,
    pub mean_transition: Option<f64>,
    pub mean_depth: Option<f64>,
    pub longest_backoff: usize,
    pub weak_transitions: usize,
    pub uncovered_boundaries: usize,
    pub min_join_gain: Option<i32>,
    pub bos_gain: i32,
    pub left_gain: Option<i32>,
}

impl CandidateEngine<'_, StatBrain<'_>> {
    /// Cold, neutral compose only. Context gains are computed independently.
    pub fn observe_e1(&self, q: &Query) -> (FrozenPage, Trace) {
        assert!(
            q.goal == Goal::Compose
                && q.scheme.0 == 0
                && !q.grant.personal
                && q.context.left.is_empty()
                && q.context.right.is_empty()
        );
        self.clear();
        let mut trace = Trace::default();
        let page = self.run_inner(q, false, false, true, None, Some(&mut trace));
        (page, trace)
    }

    /// Neutral LM diagnostics without heuristic early exits.
    pub fn e1_language(
        &self,
        entry: &Entry,
        authorized_left: Option<&str>,
    ) -> Option<LanguageFeatures> {
        let lm = self.brain.lm.as_ref()?;
        let score = |h, t| lm.score_with_match(h, t);
        let mut history = NEUTRAL_HISTORY;
        let mut steps = Vec::new();
        let mut covered = Vec::new();
        let (mut depth, mut run, mut longest_backoff) = (0, 0, 0);
        for t in entry.action.display.chars().map(token) {
            let (value, matched) = score(history, t);
            if !steps.is_empty() {
                depth += matched;
                run = if matched == 0 { run + 1 } else { 0 };
                longest_backoff = longest_backoff.max(run);
                covered.push(false);
                if matched >= 2 {
                    for gap in covered.iter_mut().rev().take(matched) {
                        *gap = true;
                    }
                }
            }
            steps.push((t, value));
            history = (history << 16) | u64::from(t);
        }
        let first = steps.first()?.1;
        let body = steps[1..].iter().map(|s| s.1);
        let mean = |sum: i64| (steps.len() > 1).then(|| sum as f64 / (steps.len() - 1) as f64);
        let bos = u64::from(dict::BOS);
        let left_gain = authorized_left
            .map(|text| dict::language_history(text, |_, _| {}))
            .filter(|&h| h != NEUTRAL_HISTORY && h != bos)
            .map(|h| score_delta(h, &steps, &score));
        Some(LanguageFeatures {
            unknown: steps.iter().any(|s| s.0 == 3),
            first,
            weakest_transition: body.clone().min(),
            mean_transition: mean(body.clone().map(i64::from).sum()),
            mean_depth: mean(depth as i64),
            longest_backoff,
            weak_transitions: body
                .filter(|&v| v < V1Policy::COMPOSED_MIN_TRANSITION)
                .count(),
            uncovered_boundaries: covered.iter().filter(|&&v| !v).count(),
            min_join_gain: (1..steps.len())
                .map(|cut| -score_delta(NEUTRAL_HISTORY, &steps[cut..], &score))
                .min(),
            bos_gain: score_delta(bos, &steps, &score),
            left_gain,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observation_preserves_entire_production_page() {
        let engine = CandidateEngine::new(
            Lexicon::small(&[("ni", "你拟"), ("hao", "好"), ("ma", "吗")]),
            StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            Default::default(),
        );
        let assets = Assets {
            digest: [0; 32],
            brain: engine.contract(),
        };
        for raw in ["ni", "nihaoma", "ni'hao", "x", ""] {
            let q = stage3::query(raw, &assets);
            let expected = engine.offline(&q, false, true);
            let (actual, trace) = engine.observe_e1(&q);
            assert_eq!(expected, actual);
            let mut effects = HashSet::new();
            assert!(trace.pool.iter().all(|e| effects.insert(&e.action.effect)));
            if raw == "ni" {
                assert!(!trace.pool.is_empty());
            }
        }
    }

    #[test]
    fn neutral_joins_and_authorized_history_are_independent() {
        let (base, lm) = stage3::tiny_assets(100);
        let engine = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let assets = Assets {
            digest: [0; 32],
            brain: engine.contract(),
        };
        let q = stage3::query("hahaha", &assets);
        let (page, trace) = engine.observe_e1(&q);
        let entry = trace
            .pool
            .iter()
            .find(|e| &*e.action.display == "哈哈哈")
            .unwrap();
        let neutral = engine.e1_language(entry, None).unwrap();
        assert_eq!(neutral.left_gain, None);
        assert_eq!(neutral.uncovered_boundaries, 2);
        assert_eq!(neutral.longest_backoff, 2);
        assert_eq!(neutral.min_join_gain, Some(0));
        let reset = engine.e1_language(entry, Some("笑。")).unwrap();
        assert_eq!(reset.left_gain, None);
        let lexical = engine.e1_language(entry, Some("笑")).unwrap();
        assert!(lexical.left_gain.unwrap() > 0);
        assert_eq!(lexical.min_join_gain, neutral.min_join_gain);
        assert_eq!(page, engine.offline(&q, false, true));
        let single = trace
            .pool
            .iter()
            .find(|e| &*e.action.display == "哈")
            .unwrap();
        let lm = engine.e1_language(single, None).unwrap();
        assert_eq!(lm.min_join_gain, None);
        assert_eq!(lm.mean_transition, None);
    }

    #[test]
    fn rejected_word_stays_first_and_rival_skips_duplicates_prefixes_and_aliases() {
        let raw = "abc";
        let stamp = InputStamp {
            raw: raw.into(),
            cursor: 3,
            grant: Grant {
                select: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let make = |text: &str, end, score, tier| {
            let span = RawRange::new(raw, 0, end).unwrap();
            write(
                text,
                span.end(),
                vec![evidence(span, Scope(0), tier, 2, None)],
                score,
            )
        };
        let mut top = make("甲乙丙", 3, 90, Tier::Regular);
        top.flags.lexical_dictionary = true;
        top.flags.exact = true;
        top.quality.reason = Reason::OutOfDomain;
        let actions = [
            make("甲乙丙", 3, 80, Tier::Regular),
            make("甲乙丙", 2, 85, Tier::Regular),
            make("丁", 3, 95, Tier::AuditedAlias),
            make("戊", 3, 50, Tier::Regular),
            top,
        ];
        let mut trace = Trace::default();
        trace.capture(
            &stamp,
            &[],
            &actions,
            vec![Reason::Missing; actions.len()],
            7,
        );
        assert_eq!(trace.pool.len(), 4);
        let first = &trace.pool[0];
        assert_eq!(first.action.score, 90);
        assert_eq!(first.action.quality.route, Route::Abstain);
        assert!(!first.composed_long);
        assert_eq!(trace.rival(raw), Some(2));
        trace.pool.remove(2);
        assert_eq!(trace.rival(raw), None);
        trace.pool.swap(0, 1);
        assert_eq!(trace.rival(raw), None);
        trace.pool.swap(0, 2);
        assert_eq!(trace.rival(raw), None);
    }
}
