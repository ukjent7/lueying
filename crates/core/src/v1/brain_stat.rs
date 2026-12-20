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
    pub fn thresholds(&self) -> Vec<Threshold> {
        self.validated
            .keys()
            .map(|&bucket| Threshold {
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
            })
            .collect()
    }
    pub(super) fn estimate(&self, b: BucketId) -> Option<Estimate> {
        // Calibration buckets are a deployment partition, not an excuse to
        // turn a sparse cell into OutOfDomain.  Back off only across the
        // independent runtime dimensions, keeping source and length intact.
        // The table still supplies the strict threshold for the bucket that
        // supplied the evidence.
        let (calibrated_bucket, counts) = self.lookup(b)?;
        let [g, other, j] = counts.map(u64::from);
        let n = g + j + other;
        if n == 0 {
            return None;
        }
        Estimate::new(
            ((g + 1) * 10000 / (n + 3)) as u16,
            ((j + 1) * 10000).div_ceil(n + 3) as u16,
            calibrated_bucket,
            self.digest,
        )
    }

    pub(super) fn lookup(&self, bucket: BucketId) -> Option<(BucketId, &[u32; 3])> {
        if let Some(v) = self.validated.get_key_value(&bucket) {
            return Some((*v.0, v.1));
        }
        // Context, continuation, edit, approximation, and alias are the
        // dimensions for which the fit may legitimately have no cell.  Never
        // cross source (bits 10+) or length (bits 0..2) while backing off.
        const DROP: [u64; 5] = [64, 256, 16, 8, 32];
        let mut b = bucket.0;
        for bit in DROP {
            if b & bit != 0 {
                b &= !bit;
                if let Some(v) = self.validated.get_key_value(&BucketId(b)) {
                    return Some((*v.0, v.1));
                }
            }
        }
        None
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
impl Brain for StatBrain<'_> {
    fn contract(&self) -> Contract {
        Contract {
            dependency: Dependency::Causal,
            law: StateLaw::Finite {
                schema: StateSchemaId(1),
            },
            scale: ScoreScale(256),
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
        let h = if q.grant.context {
            lueying_dict::v1::language_history(q.context.left, |_, _| {})
        } else {
            0
        };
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
        _edges: &[(i32, ChannelKind, &str)],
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
        (b.score - runner >= V1Policy::PREFIX_PROTECTION
            && q.context.left.is_empty()
            && q.scheme.0 == 0
            && q.goal == Goal::Compose)
            .then(|| (b.effect.clone(), b.score - runner >= V1Policy::SUFFIX_STEP))
    });
    for a in actions {
        if Some(&a.effect) != allowed.as_ref().map(|v| &v.0) {
            a.quality.estimate = None;
            a.quality.reason = Reason::OutOfDomain;
        } else if allowed.as_ref().is_some_and(|v| v.1) && a.flags.exact && visible(&a.display) > 2
        {
            // Exact complete effects only. Reconstruct the winning evidence's
            // key even if the weaker margin stratum lacks support.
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
            a.quality.estimate = calibration.estimate(BucketId(key.0 | 512));
            a.quality.reason = if a.quality.estimate.is_some() {
                Reason::Calibrated
            } else {
                Reason::Missing
            };
        }
    }
}

/// Apply the strong-margin calibration stratum without deleting the ordinary
/// pool.  Margin is evidence for the winning complete effect, not a second
/// admission gate.  Keeping the other estimates lets the shared quality gate
/// make the final fail-closed decision and keeps scalar and fast paths aligned.
pub(super) fn promote_margin(q: &Query, actions: &mut [Action], calibration: &Calibration) {
    let complete = |a: &&Action| a.rest(q.raw) == Some("") && !a.alias();
    let Some(best) = actions.iter().filter(complete).max_by_key(|a| a.score) else {
        return;
    };
    let best_effect = best.effect.clone();
    let Some(runner) = actions
        .iter()
        .filter(complete)
        .filter(|a| a.effect != best_effect)
        .map(|a| a.score)
        .max()
    else {
        return;
    };
    if best.score - runner < V1Policy::PREFIX_PROTECTION
        || !q.context.left.is_empty()
        || q.scheme.0 != 0
        || q.goal != Goal::Compose
        || best.score - runner < V1Policy::SUFFIX_STEP
    {
        return;
    }
    for a in actions.iter_mut().filter(|a| a.effect == best_effect) {
        if !a.flags.exact || visible(&a.display) <= 2 {
            continue;
        }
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
        a.quality.estimate = calibration.estimate(BucketId(key.0 | 512));
        a.quality.reason = if a.quality.estimate.is_some() {
            Reason::Calibrated
        } else {
            Reason::Missing
        };
    }
}
