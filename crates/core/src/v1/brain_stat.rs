use super::solver::policy::V1Policy;
use super::*;
use lueying_dict::v1::Language;
use std::collections::BTreeMap;

/// Counts from a separately validated calibration partition only.
/// Empty by default: the experimental language file has no labels.
#[derive(Default)]
pub struct Calibration {
    pub digest: Digest,
    pub validated: BTreeMap<BucketId, [u32; 3]>,
    pub(super) bounds: BTreeMap<BucketId, (u16, u16)>,
    pub(super) params: [f32; 4],
}
impl Calibration {
    fn threshold(&self, bucket: BucketId) -> Threshold {
        Threshold {
            bucket,
            calibration: self.digest,
            min_good: self
                .bounds
                .get(&bucket)
                .map_or(V1Policy::MIN_GOOD_FLOOR_BP, |v| v.0),
            max_junk: self
                .bounds
                .get(&bucket)
                .map_or(V1Policy::MAX_JUNK_CEIL_BP, |v| v.1),
        }
    }
    pub fn thresholds(&self) -> Vec<Threshold> {
        self.validated
            .keys()
            .map(|&bucket| self.threshold(bucket))
            .collect()
    }
    pub(super) fn estimate(&self, b: BucketId) -> Option<Estimate> {
        let [g, other, j] = self.validated.get(&b)?.map(u64::from);
        let n = g + j + other;
        if n == 0 {
            return None;
        }
        Estimate::new(
            ((g + 1) * 10000 / (n + 3)) as u16,
            ((j + 1) * 10000).div_ceil(n + 3) as u16,
            b,
            self.digest,
        )
    }
}

pub struct StatBrain<'a> {
    pub lm: Option<Language<'a>>,
    pub calibration: Calibration,
}
pub use lueying_dict::v1::token;
pub fn initial(p: &Prepared) -> StateRef {
    StateRef(u64::from_le_bytes(p.0[..8].try_into().unwrap()))
}
impl<'a> StatBrain<'a> {
    pub fn load(bytes: &'a [u8]) -> Result<Self, &'static str> {
        Ok(Self {
            lm: Some(Language::parse(bytes)?),
            calibration: Calibration::default(),
        })
    }
    // UNK is the mass of an entire class. Never assign a run of distinct
    // extension characters the (often near-certain) UNK -> UNK transition.
    // Use a single unseen scalar's log floor, retaining the spelling and state.
    pub(super) fn scalar_score(t: u16, score: i32) -> i32 {
        if t == 3 {
            score.min(V1Policy::UNK_FLOOR)
        } else {
            score
        }
    }
    pub fn score(&self, h: u64, t: u16) -> i32 {
        self.lm
            .as_ref()
            .map_or(0, |m| Self::scalar_score(t, m.score(h, t)))
    }
}

/// Only authorized text can supply a sentence boundary as context.
/// A standalone scoring prior never changes the query's history.
pub(super) const NEUTRAL_HISTORY: u64 = 0;
fn query_history(q: &Query) -> u64 {
    if q.grant.context && !q.context.left.is_empty() {
        lueying_dict::v1::language_history(q.context.left, |_, _| {})
    } else {
        NEUTRAL_HISTORY
    }
}

/// A sentence reset can guide decoding but supplies no lexical context gain.
pub(super) fn contextual_history(q: &Query) -> Option<u64> {
    let h = query_history(q);
    (h != NEUTRAL_HISTORY && h != u64::from(lueying_dict::v1::BOS)).then_some(h)
}

impl Brain for StatBrain<'_> {
    fn contract(&self) -> Contract {
        Contract {
            dependency: Dependency::Causal,
            law: StateLaw::Finite {
                schema: StateSchemaId(1),
            },
            scale: ScoreScale(V1Policy::PERSONAL_UNITS_PER_POINT),
            tokenizer: self.lm.as_ref().map_or([1; 32], |m| m.tokenizer),
            feature_schema: [3; 32],
            limits: WorkLimits {
                columns: 80,
                edges: 65536,
                states: 64,
            },
            calibration: self.calibration.digest,
        }
    }
    fn prepare(&self, q: &Query, cache: &mut EncodeCache) -> Prepared {
        let h = query_history(q);
        cache.0.clear();
        cache.0.extend(h.to_le_bytes());
        cache.0.extend(q.raw.as_bytes());
        Prepared(cache.0.clone())
    }
    fn propose(&self, p: &Prepared, loc: RawRange, out: &mut ProposalSink) {
        // Exact Latin names are proposals only. The channel verifies boundaries.
        let Some(raw) = p.0.get(8 + loc.start().byte()..8 + loc.end().byte()) else {
            return;
        };
        for name in channel::NAMES {
            if raw.eq_ignore_ascii_case(name.as_bytes()) {
                out.push(Edge {
                    span: loc,
                    label: Label::Emit(PieceId(channel::id(name))),
                    kind: ChannelKind::Exact,
                    cost: 0,
                    evidence: channel::evidence(loc, Scope(0), Tier::Regular, 3, None),
                    legal_cuts: vec![loc.end()],
                })
            }
        }
    }
    fn advance_batch(&self, _: &Prepared, legal: &[ParentEdge], out: &mut [Next]) {
        assert_eq!(legal.len(), out.len());
        for (a, b) in legal.iter().zip(out) {
            let Label::Emit(PieceId(t)) = a.edge.label else {
                panic!("expected aligned token")
            };
            b.state = StateRef((a.parent.0 << 16) | t);
            b.delta = Parts {
                channel: -a.edge.cost,
                local: self.score(a.parent.0, t as u16),
                learned: 0,
                personal: 0,
            };
            b.keep_hint = 0;
        }
    }
    fn finish_batch(&self, _: &Prepared, ends: &[Terminal], out: &mut [Finish]) {
        assert_eq!(ends.len(), out.len());
        for (e, f) in ends.iter().zip(out) {
            // A composition is a fragment, even when all keys were consumed.
            // In particular, never append a fictitious EOS to a dictionary word.
            f.terminal = if e.complete {
                V1Policy::TERMINAL_COMPLETE
            } else if e.continuable {
                0
            } else {
                V1Policy::TERMINAL_INCOMPLETE
            };
            f.estimate = self.calibration.estimate(e.bucket);
            f.reason = if f.estimate.is_some() {
                Reason::Calibrated
            } else {
                Reason::Missing
            };
        }
    }
}

pub trait Proposer: Brain {
    /// Only opt in if advance is exactly the scalar statistical recurrence.
    fn statistical_only(&self) -> bool {
        false
    }
    /// Opt in when neural advance is parent-independent per column edge.
    fn has_neural_fast_path(&self) -> bool {
        false
    }
    fn neural_propose_scores(
        &self,
        _p: &Prepared,
        _end: usize,
        _tokens: &[u16],
        _out: &mut Vec<i32>,
    ) -> bool {
        false
    }
    fn neural_score_edges(
        &self,
        _p: &Prepared,
        _end: usize,
        _edges: &[(i32, ChannelKind, &str, [u8; 8])],
        _out: &mut Vec<(i64, i32)>,
    ) -> bool {
        false
    }
    fn stat(&self) -> &StatBrain<'_>;
}
impl Proposer for StatBrain<'_> {
    fn statistical_only(&self) -> bool {
        true
    }
    fn stat(&self) -> &StatBrain<'_> {
        self
    }
}

/// Same-generation assets or the two pinned clean_v1 training exports.
/// The latter use the readings source hash instead of a facts hash.
/// The caller authenticates the base and its source manifest separately.
pub fn paired<'a>(
    base: &'a [u8],
    lm: &'a [u8],
    readings: Digest,
) -> Result<(channel::Lexicon<'a>, StatBrain<'a>), &'static str> {
    let lex = channel::Lexicon::load(base)?;
    let brain = StatBrain::load(lm)?;
    if base[40..72] != lm[40..72] {
        return Err("token mismatch");
    }
    if base[24..104] != lm[24..104] {
        let hash = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(lm));
        if lm[72..104] != readings
            || !matches!(
                hash.as_str(),
                "27db87065b1135e4fbceba25b20d3c319eae26e35e0ce1a2bb01cde16c543e68"
                    | "dfc90873363f446b0693116a2c6c26f2935c6f6f0124df820403a150dca2270d"
            )
        {
            return Err("generation mismatch");
        }
    }
    Ok((lex, brain))
}

// Stat-only LYC1 profile: temperature placeholder, entry margin,
// strong margin and solver revision. Do not reuse pre-revision tables.
pub(super) const MARGIN_PROFILE: [f32; 4] = V1Policy::MARGIN_PROFILE;
impl Calibration {
    pub(super) fn margin(&self) -> bool {
        self.params == MARGIN_PROFILE
    }
}

pub(super) fn restrict_margin(q: &Query, actions: &mut [Action], calibration: &Calibration) {
    let complete = |a: &&Action| a.rest(q.raw) == Some("") && !a.alias();
    let best = actions.iter().filter(complete).max_by_key(|a| a.score);
    let allowed = best.and_then(|b| {
        let runner = actions
            .iter()
            .filter(complete)
            .filter(|a| a.effect != b.effect)
            .map(|a| a.score)
            .max()?;
        let lead = b.score.saturating_sub(runner);
        (lead >= V1Policy::PREFIX_PROTECTION
            && q.context.left.is_empty()
            && q.scheme.0 == 0
            && q.goal == Goal::Compose)
            .then(|| (b.effect.clone(), b.score, lead))
    });
    for a in actions {
        // Lexical dictionary words are independently trusted and must remain
        // visible even when margin calibration selects a different winner.
        // They do not lend confidence to composed phrases.
        if a.trusted_lexical_long() || a.quality.reason.rejected() {
            continue;
        }
        if let Some(est) = a.quality.estimate
            && let (Route::Abstain, reason) =
                quality::admit(est, &[calibration.threshold(est.bucket)])
        {
            a.quality.reason = reason;
            continue;
        }
        if !a.flags.exact
            || a.alias()
            || Some((&a.effect, a.score)) != allowed.as_ref().map(|v| (&v.0, v.1))
        {
            a.quality.estimate = None;
            // No applicable margin estimate. An independent text proof
            // remains possible; an explicit rejection above is final.
            a.quality.reason = Reason::Missing;
        } else if let Some((_, _, margin)) = allowed.as_ref()
            && visible(&a.display) > 2
        {
            // Exact complete effects only. Reconstruct the winning evidence's
            // key, pool the width classes and place the candidate on its
            // margin ladder level.  Level l means "margin >= 2048 + 256 l".
            // The fitted table stores one nested tail cell per group at the
            // lowest level whose whole tail clears the strict gate, so look
            // downward: a candidate at or above that threshold receives the
            // estimate of the entire released tail, one below it receives
            // nothing.  No fallback to an unlabelled or non-margin bucket.
            let source = if a.evidence.len() == 1 {
                a.evidence[0].source.0
            } else {
                0
            };
            let english = a.evidence.iter().any(|e| e.source == SourceId(3));
            let key = solver::bucket(
                q,
                visible(&a.display),
                source,
                true,
                false,
                false,
                false,
                english,
                true,
            );
            let level = ((margin - V1Policy::PREFIX_PROTECTION) / V1Policy::MARGIN_STEP)
                .min(V1Policy::MARGIN_LEVELS as i64 - 1) as u64;
            let group = key.0 & !3 | 512;
            a.quality.estimate = (0..=level).rev().find_map(|l| {
                calibration.estimate(BucketId(group | l << V1Policy::MARGIN_LEVEL_SHIFT))
            });
            a.quality.reason = if a.quality.estimate.is_some() {
                Reason::Calibrated
            } else {
                Reason::Missing
            };
        }
    }
}

/// Changing the starting history affects at most four scores in a 5-gram LM.
pub(super) fn score_delta(
    mut history: u64,
    steps: &[(u16, i32)],
    score: &impl Fn(u64, u16) -> (i32, usize),
) -> i32 {
    let mut delta = 0;
    for &(t, original) in steps.iter().take(4) {
        delta += score(history, t).0 - original;
        history = (history << 16) | u64::from(t);
    }
    delta
}

// Both minima matter only until both tests fail. A profitable but
// depth-penalized split cannot end the scan while later cuts can veto it.
struct Join {
    adjusted: i32,
    min_gain: i32,
}

/// Compare the continuous reading with restarting at every possible cut.
/// This includes dictionary boundaries without depending on which equivalent
/// segmentation won. A strong word on either side cancels in the difference.
fn weakest_join(
    steps: &[(u16, i32)],
    gaps: u128,
    score: &impl Fn(u64, u16) -> (i32, usize),
) -> Join {
    let mut weakest = i32::MAX;
    let mut min_gain = i32::MAX;
    for cut in 1..steps.len() {
        let gain = -score_delta(NEUTRAL_HISTORY, &steps[cut..], score);
        min_gain = min_gain.min(gain);
        if gain <= 0 {
            return Join {
                adjusted: -1,
                min_gain,
            };
        }
        // Two self-contained fragments need stronger evidence than a
        // single character attached at the edge. A spanning 3–5 gram
        // earns one step of credit. Bit zero is the rightmost boundary.
        let right = steps.len() - cut;
        let depth = cut.min(right).min(4) as i32;
        let covered = gaps & (1 << (right - 1)) == 0;
        let floor = (depth - i32::from(covered)) * V1Policy::COMPOSED_JOIN_STEP;
        weakest = weakest.min(gain - floor);
        if weakest < 0 && min_gain < V1Policy::COMPOSED_JOIN_STEP {
            break;
        }
    }
    Join {
        adjusted: weakest,
        min_gain,
    }
}

// Smallest raw lead at which the winner can earn display with corroboration.
const MIN_COMPOSED_LEAD: i64 = V1Policy::COMPOSED_MARGIN / 2;

fn composition_reason(
    q: &Query,
    text: &str,
    margin: i64,
    surface_lead: i64,
    plain_winner: impl FnOnce() -> bool,
    score: impl Fn(u64, u16) -> (i32, usize),
) -> Reason {
    if margin < MIN_COMPOSED_LEAD
        || margin < V1Policy::COMPOSED_MARGIN && surface_lead < V1Policy::COMPOSED_MARGIN
    {
        return Reason::OutOfDomain;
    }
    // One key per Han scalar at minimum. Only score complete candidates.
    let mut steps = [(0, 0); 80];
    let mut len = 0;
    let mut history = NEUTRAL_HISTORY;
    let mut total = 0;
    let mut gaps = 0u128;
    let mut weak = 0;
    let mut backed_off = false;
    for t in text.chars().map(token) {
        if len == steps.len() || t == 3 {
            return Reason::OutOfDomain;
        }
        let (value, matched) = score(history, t);
        if len > 0 {
            backed_off |= matched == 0;
            weak += u32::from(value < V1Policy::COMPOSED_MIN_TRANSITION);
            // A later 3–5 gram can still cover an earlier boundary.
            gaps = (gaps << 1) | 1;
            if matched >= 2 {
                gaps &= !((1u128 << matched) - 1);
            }
        }
        steps[len] = (t, value);
        len += 1;
        total += value;
        history = (history << 16) | u64::from(t);
    }
    weak += gaps.count_ones();
    if len < 3 || weak > 1 {
        return Reason::OutOfDomain;
    }
    let steps = &steps[..len];
    // Authorized context already affects competition. It may help a
    // fragment reach the display mean, never repair a join or grant first.
    let floor = V1Policy::COMPOSED_MIN_MEAN * len as i32;
    let adjustment = contextual_history(q).map_or(0, |left| score_delta(left, steps, &score));
    let cap = V1Policy::COMPOSED_CONTEXT_CAP;
    let strong_lead = weak == 0 && margin >= V1Policy::COMPOSED_FIRST_MARGIN;
    let min_join = if margin < V1Policy::COMPOSED_MARGIN {
        // Both rankings must agree. Treat a weak raw lead like a weak
        // transition: the alternative lead plus the weakest join must
        // meet the existing combined threshold. Later slots only.
        if len < 5 || weak != 0 || total < floor || adjustment < 0 {
            return Reason::OutOfDomain;
        }
        MIN_COMPOSED_LEAD.max(V1Policy::COMPOSED_WEAK_MARGIN - surface_lead) as i32
    } else if total + adjustment.clamp(-cap, cap) < floor {
        // The unconditional first token can dominate a short phrase's mean.
        // For later slots only, accept the transitions alone with first-slot
        // evidence everywhere else. Never override adverse left context.
        let body = total - steps[0].1;
        if !strong_lead || adjustment < 0 || body < V1Policy::COMPOSED_MIN_MEAN * (len as i32 - 1) {
            return Reason::OutOfDomain;
        }
        V1Policy::COMPOSED_JOIN_STEP
    } else {
        0
    };

    let join = weakest_join(steps, gaps, &score);
    // The depth charge grows with the shorter fragment. When
    // the raw and segmentation rankings agree, a fully covered winner
    // may instead prove every cut directly. Keep the depth charge for
    // space, and never combine this with a weak span or a context rescue.
    if join.adjusted < 0
        && margin >= V1Policy::COMPOSED_MARGIN
        && surface_lead >= V1Policy::COMPOSED_MARGIN
        && weak == 0
        && !backed_off
        && total >= floor
        && query_history(q) == NEUTRAL_HISTORY
        && join.min_gain >= V1Policy::COMPOSED_JOIN_STEP
        && plain_winner()
    {
        return Reason::Heuristic;
    }
    if join.adjusted < min_join
        || (weak != 0 && margin < V1Policy::COMPOSED_WEAK_MARGIN - i64::from(join.adjusted))
    {
        Reason::OutOfDomain
    } else if strong_lead && total >= floor && join.adjusted >= V1Policy::COMPOSED_JOIN_STEP {
        Reason::HeuristicFirst
    } else {
        Reason::Heuristic
    }
}

// Recheck a narrow fragment win against the same leading alternatives
// under the standalone prior. Only the first four conditional scores can
// change. This never changes graph rank, supplies context or licenses space.
fn standalone_score(a: &Action, lm: &Language<'_>) -> i64 {
    let mut fragment = NEUTRAL_HISTORY;
    let mut standalone = u64::from(lueying_dict::v1::BOS);
    let mut score = a.score;
    for t in a.display.chars().take(4).map(token) {
        let value = |h| i64::from(StatBrain::scalar_score(t, lm.score(h, t)));
        score = score.saturating_add(value(standalone) - value(fragment));
        fragment = fragment << 16 | u64::from(t);
        standalone = standalone << 16 | u64::from(t);
    }
    score
}

// A gap to third place says nothing about the stronger alternative. Only
// consider a statistical runner inside the unresolved top pair, and require
// the whole text to be attested independently of its spelling. This can
// support alternate readings but grants no lexical or first-slot privileges.
fn supported_runner(deficit: i64, text: &str, lex: &channel::Lexicon<'_>) -> bool {
    deficit < MIN_COMPOSED_LEAD
        && lex
            .base
            .as_ref()
            .is_some_and(|base| base.contains_surface(text))
}

pub(super) fn admit_compositions(
    q: &Query,
    actions: &mut [Action],
    stat: Option<(&Language<'_>, &channel::Lexicon<'_>)>,
    surface_lead: i64,
    plain: bool,
) {
    // Measure each of the first two distinct complete writes against its
    // own next rival. The runner can earn display only; it never inherits
    // the winner's surface lead. Missing competition is not evidence.
    let best = |except: &[&Action]| {
        actions
            .iter()
            .filter(|a| {
                a.rest(q.raw) == Some("")
                    && !a.alias()
                    && a.quality.route != Route::Explicit
                    && !except.iter().any(|b| b.effect == a.effect)
            })
            .max_by_key(|a| (a.score, a.flags.exact, std::cmp::Reverse(&a.display)))
    };
    let Some(first) = best(&[]) else { return };
    let Some(second) = best(&[first]) else { return };
    let eligible = |a: &Action| {
        a.composed_long()
            && !a.quality.reason.rejected()
            && (stat.is_some() || a.evidence.iter().all(|e| e.source == SourceId(2)))
    };
    let check = |candidate: &Action, next: &Action, later: bool| {
        if !actions
            .iter()
            .any(|a| a.effect == candidate.effect && a.score == candidate.score && eligible(a))
        {
            return None;
        }
        let margin = candidate.score.saturating_sub(next.score);
        let reason = if let Some((lm, _)) = stat {
            // Check the pool only for an otherwise qualifying depth deficit.
            // A prefix ahead of this write or an independent explanation of
            // its effect must not lose its slot to a different attribution.
            let plain_winner = || {
                plain
                    && !later
                    && actions.iter().all(|a| {
                        if a.effect == candidate.effect {
                            a.composed_long()
                                && a.quality.reason == Reason::Missing
                                && a.quality.estimate.is_none()
                        } else {
                            a.alias() || a.flags.pin.is_none() && a.score < candidate.score
                        }
                    })
            };
            let evaluate = |lead, surface| {
                composition_reason(
                    q,
                    &candidate.display,
                    lead,
                    surface,
                    plain_winner,
                    |h, t| lm.score_with_match(h, t),
                )
            };
            let reason = evaluate(margin, if later { 0 } else { surface_lead });
            if !later
                && reason == Reason::OutOfDomain
                && (MIN_COMPOSED_LEAD..V1Policy::COMPOSED_MARGIN).contains(&margin)
                && query_history(q) == NEUTRAL_HISTORY
            {
                let mut rival = standalone_score(second, lm);
                if let Some(third) = best(&[first, second]) {
                    rival = rival.max(standalone_score(third, lm));
                }
                let lead = standalone_score(first, lm).saturating_sub(rival);
                match evaluate(lead, 0) {
                    Reason::HeuristicFirst => Reason::Heuristic,
                    other => other,
                }
            } else {
                reason
            }
        } else if margin >= V1Policy::LEGACY_COMPOSED_MARGIN {
            Reason::HeuristicFirst
        } else {
            return None;
        };
        let reason = if later && reason == Reason::HeuristicFirst {
            Reason::Heuristic
        } else {
            reason
        };
        Some((candidate.effect.clone(), candidate.score, reason))
    };
    let deficit = first.score.saturating_sub(second.score);
    let runner = if deficit > 0
        && stat.is_none_or(|(_, lex)| supported_runner(deficit, &second.display, lex))
    {
        best(&[first, second]).and_then(|next| check(second, next, true))
    } else {
        None
    };
    let decisions = [check(first, second, false), runner];
    for (effect, score, reason) in decisions.into_iter().flatten() {
        for a in actions.iter_mut() {
            if a.score == score && a.effect == effect && eligible(a) {
                a.quality.reason = reason;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_history_needs_authorized_evidence_for_bos_or_context() {
        let assets = stage3::assets();
        let mut q = stage3::query("abc", &assets);
        let brain = StatBrain {
            lm: None,
            calibration: Default::default(),
        };
        let bos = u64::from(lueying_dict::v1::BOS);
        let word = (bos << 16) | u64::from(token('笑'));
        for (allowed, left, expected, gain) in [
            (true, "", 0, None),
            (false, "", 0, None),
            (false, "笑", 0, None),
            (true, "笑。", bos, None),
            (true, "笑", word, Some(word)),
        ] {
            q.grant.context = allowed;
            q.context.left = left;
            let p = brain.prepare(&q, &mut EncodeCache(vec![]));
            assert_eq!(initial(&p).0, expected);
            assert_eq!(contextual_history(&q), gain);
        }
    }

    fn plain() -> bool {
        true
    }

    // The third scalar gets most of its support from the first two.
    fn coherent(h: u64, _: u16) -> (i32, usize) {
        match h {
            0 => (-4000, 0),
            1..=65535 => (-2000, 1),
            _ => (-1000, 2),
        }
    }

    #[test]
    fn joins_use_the_whole_conditional_window_and_both_sides() {
        let steps = [(1, -4000), (2, -2000), (3, -1000), (4, -1000)];
        // Cut after 1: 2000 + 1000. After 2: 3000 + 1000 less one
        // join step. After 3: 3000. All subsequent scores cancel.
        assert_eq!(weakest_join(&steps, 0, &coherent).adjusted, 3000);
        // The middle cut gains only from the *second* scalar on the
        // right. A high score for the isolated pair cancels that gain.
        let restart = |h, t| match (h, t) {
            (0, 3) => (-1000, 0),
            (3, 4) => (-1256, 1),
            _ => coherent(h, t),
        };
        assert_eq!(weakest_join(&steps, 0, &restart).adjusted, 0);
        assert!(weakest_join(&steps, 0b010, &restart).adjusted < 0);
        assert_eq!(weakest_join(&steps, 0b001, &restart).adjusted, 0);
        let weaker = weakest_join(&steps, 0, &|h, t| match (h, t) {
            (3, 4) => (-1255, 1),
            _ => restart(h, t),
        });
        assert!(weaker.adjusted < 0);
    }

    #[test]
    fn covered_deep_split_needs_two_leads_and_a_full_step_at_every_cut() {
        let assets = stage3::assets();
        let mut q = stage3::query("abcdef", &assets);
        let lead = V1Policy::COMPOSED_MARGIN;
        let step = V1Policy::COMPOSED_JOIN_STEP;
        // At the 3+3 cut only 丁 contributes: 戊 scores the same
        // after restarting. The ordinary depth charge is two steps.
        let check = |q: &Query, margin, surface, plain, gain, last, depth| {
            composition_reason(
                q,
                "甲乙丙丁戊己",
                margin,
                surface,
                || plain,
                |h, t| match t {
                    t if t == token('丁') && h == 0 => (-1000 - gain, 0),
                    t if t == token('戊') && h != 0 => (-1000, coherent(h, t).1),
                    t if t == token('己') && h != 0 => (last, depth),
                    _ => coherent(h, t),
                },
            )
        };
        let first = V1Policy::COMPOSED_FIRST_MARGIN;
        let no = Reason::OutOfDomain;
        assert_eq!(
            check(&q, lead, lead, true, step, -1000, 2),
            Reason::Heuristic
        );
        assert_eq!(
            check(&q, first, first, true, step, -1000, 2),
            Reason::Heuristic
        );
        assert_eq!(check(&q, lead - 1, lead, true, step, -1000, 2), no);
        assert_eq!(check(&q, lead, lead - 1, true, step, -1000, 2), no);
        assert_eq!(check(&q, first, first, false, step, -1000, 2), no);
        assert_eq!(check(&q, first, first, true, step - 1, -1000, 2), no);
        // Don't stop at the first depth deficit and miss a worse final cut.
        assert_eq!(check(&q, first, first, true, step, -4001 + step, 2), no);
        assert_eq!(check(&q, first, first, true, step, -1000, 1), no);
        assert_eq!(
            check(&q, first, first, true, 3 * step, -1000, 2),
            Reason::HeuristicFirst
        );
        q.context.left = "左";
        assert_eq!(check(&q, first, first, true, step, -1000, 2), no);
    }

    #[test]
    fn deep_split_cannot_combine_exceptions() {
        let assets = stage3::assets();
        let q = stage3::query("abcdef", &assets);
        let check = |second, depth, first| {
            let score = |h, t| match t {
                t if t == token('甲') => (first, 0),
                t if t == token('乙') && h != 0 => (second, depth),
                // Plenty of raw gain even when 乙 is weak. The next
                // trigram covers both boundaries even if 乙 backed off.
                t if t == token('乙') => (-6000, 0),
                t if t == token('丁') && h == 0 => (-1300, 0),
                t if t == token('戊') && h != 0 => (-1000, coherent(h, t).1),
                _ => coherent(h, t),
            };
            composition_reason(&q, "甲乙丙丁戊己", 4096, 4096, plain, score)
        };
        assert_eq!(check(-2000, 1, -4000), Reason::Heuristic);
        assert_eq!(check(-2000, 0, -4000), Reason::OutOfDomain);
        assert_eq!(check(-4000, 1, -4000), Reason::OutOfDomain);
        assert_eq!(check(-2000, 1, -10000), Reason::OutOfDomain);
    }

    #[test]
    fn high_margin_cannot_certify_independent_triples() {
        let assets = stage3::assets();
        let q = stage3::query("abcdef", &assets);
        // Even a stored trigram can have no predictive advantage.
        let split = |h, t| match t {
            t if t == token('丁') => (-3000, coherent(h, t).1),
            t if t == token('戊') && h != 0 => (-1000, coherent(h, t).1),
            _ => coherent(h, t),
        };
        assert_eq!(
            composition_reason(&q, "甲乙丙丁戊己", i64::MAX, i64::MAX, plain, split),
            Reason::OutOfDomain
        );
    }

    #[test]
    fn one_supported_exception_is_later_only() {
        let assets = stage3::assets();
        let q = stage3::query("abcde", &assets);
        let check = |value, matched| {
            composition_reason(&q, "甲乙丙丁戊", 4096, 0, plain, |h, t| {
                if t == '乙' as u16 && h != 0 {
                    (value, 1)
                } else if t == '丙' as u16 && h > 65535 {
                    (-1000, matched)
                } else {
                    coherent(h, t)
                }
            })
        };
        let floor = V1Policy::COMPOSED_MIN_TRANSITION;
        assert_eq!(check(floor, 2), Reason::HeuristicFirst);
        assert_eq!(check(floor - 1, 2), Reason::Heuristic);
        assert_eq!(check(-2000, 1), Reason::Heuristic);
        assert_eq!(check(floor - 1, 1), Reason::OutOfDomain);
    }

    #[test]
    fn weak_join_needs_extra_competition_and_cannot_take_space() {
        let assets = stage3::assets();
        let q = stage3::query("abcd", &assets);
        // Only the final boundary is uncovered. Its gain of 512 leaves
        // 256 after paying for the missing higher-order hit.
        let check = |margin| {
            composition_reason(&q, "甲乙丙丁", margin, 0, plain, |h, t| {
                if t == token('丁') && h != 0 {
                    (-3488, 1)
                } else if t == token('甲') {
                    (-3500, 0)
                } else {
                    coherent(h, t)
                }
            })
        };
        let threshold = V1Policy::COMPOSED_WEAK_MARGIN - 256;
        assert_eq!(check(threshold - 1), Reason::OutOfDomain);
        assert_eq!(check(threshold), Reason::Heuristic);
        assert_eq!(check(i64::MAX), Reason::Heuristic);
    }

    #[test]
    fn surface_support_is_later_only_and_needs_strong_long_joins() {
        let assets = stage3::assets();
        let q = stage3::query("abcde", &assets);
        let margin = V1Policy::COMPOSED_MARGIN / 2;
        let check = |text, raw, lead, join| {
            composition_reason(&q, text, raw, lead, plain, |h, t| {
                if t == token('戊') && h == 0 {
                    (-1000 - join, 0)
                } else {
                    coherent(h, t)
                }
            })
        };
        let text = "甲乙丙丁戊";
        assert_eq!(check(text, margin, 1280, 512), Reason::Heuristic);
        assert_eq!(check(text, margin, 1279, 512), Reason::OutOfDomain);
        assert_eq!(check(text, margin, 1023, 1024), Reason::OutOfDomain);
        assert_eq!(check(text, margin, 2048, 511), Reason::OutOfDomain);
        assert_eq!(check(text, margin - 1, 2048, 512), Reason::OutOfDomain);
        assert_eq!(check("甲乙丙丁", margin, 2048, 512), Reason::OutOfDomain);
    }

    #[test]
    fn transition_mean_only_rescues_strong_later_candidates() {
        let assets = stage3::assets();
        let mut q = stage3::query("abc", &assets);
        let mean = V1Policy::COMPOSED_MIN_MEAN;
        let lead = V1Policy::COMPOSED_FIRST_MARGIN;
        let step = V1Policy::COMPOSED_JOIN_STEP;
        let check = |q: &Query, margin, deficit, gain| {
            composition_reason(q, "甲乙丙", margin, 0, plain, |h, t| match (h, t) {
                (0, t) if t == token('丙') => (mean - gain, 0),
                (0, _) => (-4000, 0),
                (_, t) if t == token('甲') => (-4001, 1),
                (_, t) if t == token('乙') => (mean - deficit, 1),
                _ => (mean, coherent(h, t).1),
            })
        };
        assert_eq!(check(&q, lead, 0, step), Reason::Heuristic);
        assert_eq!(check(&q, i64::MAX, 0, step), Reason::Heuristic);
        assert_eq!(check(&q, lead - 1, 0, step), Reason::OutOfDomain);
        assert_eq!(check(&q, lead, 1, step), Reason::OutOfDomain);
        assert_eq!(check(&q, lead, 0, step - 1), Reason::OutOfDomain);
        q.context.left = "左";
        assert_eq!(check(&q, lead, 0, step), Reason::OutOfDomain);
    }

    #[test]
    fn context_is_bounded_permissioned_and_cannot_promote_to_first() {
        let assets = stage3::assets();
        let mut q = stage3::query("abc", &assets);
        q.context.left = "左";
        let check = |q: &Query, deficit| {
            composition_reason(q, "甲乙丙", 4096, 0, plain, |h, t| {
                if t == '甲' as u16 && h == 0 {
                    (3 * V1Policy::COMPOSED_MIN_MEAN + 5200 - deficit, 0)
                } else if h != 0 && t != token('甲') {
                    // Keep the transition mean below the independent display floor.
                    (-2600, coherent(h, t).1)
                } else {
                    coherent(h, t)
                }
            })
        };
        let cap = V1Policy::COMPOSED_CONTEXT_CAP;
        assert_eq!(check(&q, 0), Reason::HeuristicFirst);
        assert_eq!(check(&q, cap), Reason::Heuristic);
        assert_eq!(check(&q, cap + 1), Reason::OutOfDomain);
        q.grant.context = false;
        assert_eq!(check(&q, 1), Reason::OutOfDomain);
        q.grant.context = true;
        q.context.left = "左。";
        assert_eq!(check(&q, 1), Reason::OutOfDomain);
    }
}
