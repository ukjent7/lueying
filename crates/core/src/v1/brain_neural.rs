//! Optional GPU-kit generation. All checks complete before replacing calibration.
use super::*;
use brain_stat::StatBrain;
pub struct NeuralBrain<'a> {
    base: StatBrain<'a>,
    weights: [i8; 3],
    net: Option<network::Network<'a>>,
}
impl<'a> NeuralBrain<'a> {
    /// Three signed weights (input, bias, output) and an i32 probe at x=7.
    pub fn load(
        base: StatBrain<'a>,
        bytes: &[u8],
        calibration: u32,
    ) -> Result<Self, (&'static str, Box<StatBrain<'a>>)> {
        if bytes.len() != 7
            || !base.lm.as_ref().is_some_and(|m| m.probe(1, calibration))
            || base.calibration.digest[..4] != calibration.to_le_bytes()
        {
            return Err((
                "unsupported neural generation; use statistical baseline",
                Box::new(base),
            ));
        }
        let net = Self {
            base,
            weights: std::array::from_fn(|i| bytes[i] as i8),
            net: None,
        };
        if net.encode(7) != i32::from_le_bytes(bytes[3..].try_into().unwrap()) {
            return Err((
                "neural probe failed; use statistical baseline",
                Box::new(net.base),
            ));
        }
        Ok(net)
    }
    fn encode(&self, x: i32) -> i32 {
        let [a, b, c] = self.weights.map(i32::from);
        (a * x + b).max(0) * c
    }
}
use calibration::{sha, u};
pub use network::Probe;
/// External probe inputs omitted by the GPU-kit tensor directory must
/// accompany the artifact. Digests are supplied by the generation verifier.
#[derive(Clone, Copy)]
pub struct Bundle<'a, 'b> {
    pub model: &'a [u8],
    pub table: &'b [u8],
    pub section28: &'b [u8],
    pub vocab: &'b [u8],
    pub probes: &'b [Probe],
    pub model_sha: Digest,
    pub table_sha: Digest,
    pub probe_sha: Digest,
    pub calibration: Digest,
}
impl<'a> NeuralBrain<'a> {
    pub fn load_bundle(
        mut base: StatBrain<'a>,
        b: Bundle<'a, '_>,
    ) -> Result<Self, (&'static str, Box<StatBrain<'a>>)> {
        let check = || {
            if sha(b.model) != b.model_sha
                || sha(b.section28) != b.probe_sha
                || !lueying_dict::v1::Language::probe_bytes(b.section28, 1, u(&b.calibration, 0))
            {
                return None;
            }
            let cal = brain_stat::Calibration::parse(b.table, b.table_sha, b.calibration).ok()?;
            let net = network::Network::parse(b.model, b.vocab, b.calibration, b.probes)?;
            Some((cal, net))
        };
        let Some((cal, net)) = check() else {
            return Err(("invalid neural generation", Box::new(base)));
        };
        base.calibration = cal;
        Ok(Self {
            base,
            net: Some(net),
            weights: [0; 3],
        })
    }
}

// Per-position Prepared slot: q[96] + r[4][2] + qual_kc[128] + top[1] = 233 f32s.
const SLOT_FLOATS: usize = 96 + 8 + 128 + 1;
const SLOT_BYTES: usize = SLOT_FLOATS * 4;
const CACHE_MAGIC: &[u8; 4] = b"NCE1";

#[inline(always)]
fn read_f32_array<const N: usize>(bytes: &[u8]) -> [f32; N] {
    let mut out = [0f32; N];
    for (dst, src) in out.iter_mut().zip(bytes.as_chunks::<4>().0.iter()) {
        *dst = f32::from_le_bytes(*src);
    }
    out
}

#[inline(always)]
fn push_f32_slice(dst: &mut Vec<u8>, src: &[f32]) {
    dst.reserve(src.len() * 4);
    for &v in src {
        dst.extend_from_slice(&v.to_le_bytes());
    }
}

#[inline(always)]
fn slot_bytes(p: &Prepared, end: usize) -> &[u8] {
    let base = u(&p.0, p.0.len() - 4) as usize;
    let off = base + (end - 1) * SLOT_BYTES;
    &p.0[off..off + SLOT_BYTES]
}

#[inline(always)]
fn slot_f32<const N: usize>(bytes: &[u8]) -> &[f32; N] {
    #[cfg(target_endian = "little")]
    {
        // Slots are appended from `f32::to_le_bytes` at a four-byte boundary.
        // Every byte pattern is a valid `f32`, so the aligned view is valid.
        let (head, body, tail) = unsafe { bytes.align_to::<f32>() };
        assert!(head.is_empty() && tail.is_empty() && body.len() == N);
        body.try_into().unwrap()
    }
    #[cfg(target_endian = "big")]
    {
        let _ = bytes;
        unreachable!("neural assets require little-endian targets")
    }
}

#[inline(always)]
fn slot_q(p: &Prepared, end: usize) -> &[f32; 96] {
    slot_f32(&slot_bytes(p, end)[..96 * 4])
}

#[inline(always)]
fn slot_r(p: &Prepared, end: usize, exact: bool, edit: bool) -> &[f32; 2] {
    let idx = (exact as usize) | ((edit as usize) << 1);
    let off = (96 + 2 * idx) * 4;
    slot_f32(&slot_bytes(p, end)[off..off + 8])
}

#[inline(always)]
fn slot_qual_kc(p: &Prepared, end: usize) -> &[f32; 128] {
    slot_f32(&slot_bytes(p, end)[(96 + 8) * 4..(96 + 8 + 128) * 4])
}

/// Largest candidate logit over the whole vocabulary at this key position.
#[inline(always)]
fn slot_top(p: &Prepared, end: usize) -> f32 {
    let b = &slot_bytes(p, end)[(96 + 8 + 128) * 4..SLOT_BYTES];
    f32::from_le_bytes(b.try_into().unwrap())
}

/// Learned per-character ranking term in 1/256 nat.  Each neural logit unit
/// contributes 256 graph units (equivalent to 0.5 LM nat), from frozen
/// weights independent of LYM1, evaluated at the
/// character's own reading end: `logit(c) - max_v logit(v)` over the whole
/// vocabulary, i.e. the log-softmax of `c` plus the per-position constant
/// `logsumexp - max >= 0`.
///
/// * It is invariant to the per-position offset that a softmax-trained head
///   leaves free.  The former `logit + 0.25 * residual` term added that
///   arbitrary offset (and a residual that training only ever added to the
///   positive slot) once per character, so every extra character was a
///   bonus: fit replays of neural_v4 chose more characters than the target
///   in 6,926 of 21,272 full tasks (stat: 41) and complete-effect top-1 fell
///   from 60.5% to 41.7%.
/// * It is <= 0, and exactly 0 where the path agrees with the head's own
///   best character, so it charges only disagreement.  A plain log-softmax
///   (<= 0 everywhere) instead charges every character its cross-entropy
///   and pushed complete compositions below short prefixes in the open page
///   (local std-neural full open1 233 -> 184).
///
/// Differences between hypotheses with the same character positions are
/// exactly log-softmax differences, which is what gpu-kit trains.
#[inline(always)]
fn char_term(score: f32, top: f32) -> i32 {
    units(score - top)
}

#[inline(always)]
fn units(v: f32) -> i32 {
    (v * 256.).round_ties_even() as i32
}

struct CachedEncode {
    ctx_key: [u8; 34],
    span_c: [f32; 96],
    qual_c: [f32; 128],
    keys: network::KeyState,
    slots: Vec<u8>,
}

impl CachedEncode {
    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < 4 + 34 + (96 + 128) * 4 + 4 || &buf[..4] != CACHE_MAGIC {
            return None;
        }
        let mut pos = 4;
        let ctx_key: [u8; 34] = buf[pos..pos + 34].try_into().ok()?;
        pos += 34;
        let span_c: [f32; 96] = read_f32_array(&buf[pos..pos + 96 * 4]);
        pos += 96 * 4;
        let qual_c: [f32; 128] = read_f32_array(&buf[pos..pos + 128 * 4]);
        pos += 128 * 4;
        let raw_len = buf[pos] as usize;
        let n1 = buf[pos + 1] as usize;
        let n2 = buf[pos + 2] as usize;
        let n3 = buf[pos + 3] as usize;
        pos += 4;
        let need = raw_len + (n1 + n2 + n3) * 128 * 4 + n3 * SLOT_BYTES;
        if buf.len() != pos + need {
            return None;
        }
        let raw = buf[pos..pos + raw_len].to_vec();
        pos += raw_len;
        let read_vecs = |pos: &mut usize, count: usize| -> Vec<[f32; 128]> {
            let mut out = Vec::with_capacity(count);
            for _ in 0..count {
                out.push(read_f32_array(&buf[*pos..*pos + 128 * 4]));
                *pos += 128 * 4;
            }
            out
        };
        let conv1 = read_vecs(&mut pos, n1);
        let conv2 = read_vecs(&mut pos, n2);
        let conv3 = read_vecs(&mut pos, n3);
        let slots = buf[pos..pos + n3 * SLOT_BYTES].to_vec();
        Some(Self {
            ctx_key,
            span_c,
            qual_c,
            keys: network::KeyState {
                raw,
                conv1,
                conv2,
                conv3,
            },
            slots,
        })
    }

    fn encode(&self, dst: &mut Vec<u8>) {
        dst.clear();
        let n1 = self.keys.conv1.len();
        let n2 = self.keys.conv2.len();
        let n3 = self.keys.conv3.len();
        dst.reserve(
            4 + 34
                + (96 + 128) * 4
                + 4
                + self.keys.raw.len()
                + (n1 + n2 + n3) * 128 * 4
                + self.slots.len(),
        );
        dst.extend_from_slice(CACHE_MAGIC);
        dst.extend_from_slice(&self.ctx_key);
        push_f32_slice(dst, &self.span_c);
        push_f32_slice(dst, &self.qual_c);
        dst.push(self.keys.raw.len() as u8);
        dst.push(n1 as u8);
        dst.push(n2 as u8);
        dst.push(n3 as u8);
        dst.extend_from_slice(&self.keys.raw);
        for v in &self.keys.conv1 {
            push_f32_slice(dst, v);
        }
        for v in &self.keys.conv2 {
            push_f32_slice(dst, v);
        }
        for v in &self.keys.conv3 {
            push_f32_slice(dst, v);
        }
        dst.extend_from_slice(&self.slots);
    }
}

impl Brain for NeuralBrain<'_> {
    fn contract(&self) -> Contract {
        let mut c = self.base.contract();
        if let Some(n) = &self.net {
            c.dependency = Dependency::RightKeys(6);
            c.law = StateLaw::UniquePath;
            c.feature_schema = n.schema;
            c.tokenizer = n.tokenizer;
        } else {
            c.feature_schema = [4; 32]
        }
        c
    }
    fn prepare(&self, q: &Query, c: &mut EncodeCache) -> Prepared {
        let mut stat_cache = EncodeCache(Vec::with_capacity(8 + q.raw.len()));
        let mut p = self.base.prepare(q, &mut stat_cache);
        if let Some(n) = &self.net {
            let left = if q.grant.context { q.context.left } else { "" };
            let mut ids = [0usize; 16];
            let mut id_len = 0usize;
            for x in left.chars().rev().take(16) {
                ids[id_len] = n.id(brain_stat::token(x));
                id_len += 1;
            }
            ids[..id_len].reverse();
            let kind = if !q.grant.context {
                0
            } else if left.is_empty() {
                1
            } else if left.ends_with(['。', '！', '？', '\n']) {
                2
            } else {
                3
            };
            let mut ctx_key = [0u8; 34];
            ctx_key[0] = kind as u8;
            ctx_key[1] = id_len as u8;
            for i in 0..id_len {
                let bytes = (ids[i] as u16).to_le_bytes();
                ctx_key[2 + 2 * i] = bytes[0];
                ctx_key[2 + 2 * i + 1] = bytes[1];
            }

            let mut state = CachedEncode::decode(&c.0).unwrap_or_else(|| CachedEncode {
                ctx_key: [0xff; 34],
                span_c: [0.; 96],
                qual_c: [0.; 128],
                keys: network::KeyState::default(),
                slots: Vec::new(),
            });

            let margin_mode = self.base.calibration.margin();
            let ctx_same = state.ctx_key == ctx_key;
            if !ctx_same {
                let ctx = n.context(&ids[..id_len], kind);
                state.ctx_key = ctx_key;
                state.span_c = n.span_c_bias(&ctx);
                state.qual_c = if margin_mode {
                    [0.; 128]
                } else {
                    n.qual_c_bias(&ctx)
                };
            }

            let keep3 = n.encode_keys_incremental(&mut state.keys, q.raw.as_bytes());
            let raw_len = q.raw.len().min(80);
            let keep_slots = if ctx_same {
                keep3.min(state.slots.len() / SLOT_BYTES).min(raw_len)
            } else {
                0
            };
            state.slots.truncate(keep_slots * SLOT_BYTES);
            state.slots.reserve((raw_len - keep_slots) * SLOT_BYTES);
            for i in keep_slots..raw_len {
                let k = &state.keys.conv3[i];
                let qv = n.span_q(k, &state.span_c);
                let rv = n.edge_res_all(&qv, i + 1);
                push_f32_slice(&mut state.slots, &qv);
                for pair in &rv {
                    push_f32_slice(&mut state.slots, pair);
                }
                if margin_mode {
                    state.slots.resize(state.slots.len() + 128 * 4, 0);
                } else {
                    let kc = n.qual_kc(k, &state.qual_c);
                    push_f32_slice(&mut state.slots, &kc);
                }
                push_f32_slice(&mut state.slots, &[n.max_logit(&qv)]);
            }

            let pad = (4 - p.0.len() % 4) % 4;
            p.0.resize(p.0.len() + pad, 0);
            let base = p.0.len() as u32;
            p.0.extend_from_slice(&state.slots);
            p.0.extend_from_slice(&base.to_le_bytes());

            state.encode(&mut c.0);
        } else {
            for x in q.raw.bytes() {
                p.0.extend(self.encode(x.into()).to_le_bytes())
            }
        }
        p
    }
    fn propose(&self, p: &Prepared, l: RawRange, o: &mut ProposalSink) {
        self.base.propose(p, l, o);
        if let Some(n) = &self.net {
            let q = slot_q(p, l.end().byte());
            // Rescore only channel-provided single-token candidates.
            o.sort_by_cached_key(|e| {
                std::cmp::Reverse(match e.label {
                    Label::Emit(PieceId(t)) if t <= 65535 => units(n.score(q, n.id(t as u16))),
                    _ => 0,
                })
            });
        }
    }
    fn advance_batch(&self, p: &Prepared, a: &[ParentEdge], o: &mut [Next]) {
        self.base.advance_batch(p, a, o);
        for (x, y) in a.iter().zip(o) {
            let end = x.edge.span.end().byte();
            if let Some(n) = &self.net {
                let q = slot_q(p, end);
                let exact = x.edge.cost == 0;
                let edit = x.edge.kind == ChannelKind::Correction;
                let r = slot_r(p, end, exact, edit);
                y.delta.learned = char_term(n.score(q, n.id(y.state.0 as u16)), slot_top(p, end));
                y.keep_hint = units(r[1]);
            } else {
                let i = 8 + (p.0.len() - 8) / 5 + 4 * (end - 1);
                y.delta.learned = (u(&p.0, i) as i32) * ((y.state.0 & 7) as i32 - 3) / 1024;
            }
        }
    }
    fn finish_batch(&self, p: &Prepared, a: &[Terminal], o: &mut [Finish]) {
        self.base.finish_batch(p, a, o);
        let Some(n) = &self.net else { return };
        if self.base.calibration.margin() {
            return;
        }
        for (t, y) in a.iter().zip(o) {
            let len = t.cut.byte();
            let kc = slot_qual_kc(p, len);
            let mut ids = [0usize; 16];
            let mut id_len = 0usize;
            for x in t.text.chars().take(16) {
                ids[id_len] = n.id(brain_stat::token(x));
                id_len += 1;
            }
            let b = t.bucket.0;
            let flag = |m: u64| (b & m != 0) as u8 as f32;
            let v = visible(&t.text).max(1) as f32;
            let inv_v = 1. / v;
            let mut f = quality::Features::default();
            // `min_logp` is a real feature, rather than a sentinel.  The old
            // zero initialisation made every candidate look as if its least
            // likely character had log-probability zero.  That value never
            // occurs in the exporter and pushed the quality head out of its
            // calibrated domain for otherwise ordinary long candidates.
            // Internal accumulator sentinel. It is replaced by a finite value
            // before the feature vector crosses the quality-head boundary.
            f.0[1] = f32::INFINITY;
            let mut history = brain_stat::initial(p).0;
            let mut run = 0;
            for x in t.text.chars() {
                let tok = brain_stat::token(x);
                let (raw_s, bi) = self
                    .base
                    .lm
                    .as_ref()
                    .map_or((0, false), |m| m.score_and_bigram(history, tok));
                let lp = brain_stat::StatBrain::scalar_score(tok, raw_s) as f32 * (1. / 512.);
                f.0[0] += lp * inv_v;
                f.0[1] = f32::min(f.0[1], lp);
                if bi {
                    f.0[2] += inv_v;
                    run = 0
                } else {
                    run += 1;
                    f.0[3] = f32::max(f.0[3], run as f32 * inv_v)
                }
                history = history << 16 | tok as u64;
            }
            if !f.0[1].is_finite() {
                // Keep the serialized feature finite for an empty/unsupported
                // terminal.  Such a terminal is rejected by the normal action
                // validation path, but the quality head must remain total.
                f.0[1] = 0.;
            }
            // Missing competitor and polyphone summaries are neutral.  These
            // named setters make the Rust side auditable against the Python
            // contract and prevent an offset shift from silently changing the
            // calibrated model.
            f.set_source((b >> 10) as f32 / 5.);
            f.set_exact_ratio(1. - flag(8));
            f.set_abbreviation_ratio(flag(8) * (1. - flag(16)));
            f.set_edit_rate(flag(16) / len as f32);
            f.set_competitor_margin(0.);
            f.set_visible_length(v / 16.);
            f.set_incomplete(flag(4));
            f.set_authorized_context(flag(64));
            f.set_continuable((t.complete || t.continuable) as u8 as f32);
            f.set_polyphone_ratio(0.);
            f.set_key_density(len as f32 / (4. * v));
            f.set_audited_alias(flag(32));
            let z = n.quality_fast(kc, &ids[..id_len], &f.0);
            y.terminal = y.terminal.saturating_add(units(z[3]));
            y.estimate = if t.text.chars().count() > 16 {
                None
            } else {
                self.base.calibration.neural(t.bucket, &z)
            };
            y.reason = if y.estimate.is_some() {
                Reason::Calibrated
            } else {
                Reason::Missing
            };
        }
    }
}

impl<'a> NeuralBrain<'a> {
    pub(super) fn propose_scores_fast(
        &self,
        p: &Prepared,
        end: usize,
        tokens: &[u16],
        out: &mut Vec<i32>,
    ) -> bool {
        let Some(n) = &self.net else {
            return false;
        };
        let q = slot_q(p, end);
        let unk = units(n.score(q, 3));
        out.clear();
        out.reserve(tokens.len());
        for &tok in tokens {
            let id = n.id(tok);
            out.push(if id == 3 { unk } else { units(n.score(q, id)) });
        }
        true
    }

    /// Score all edges ending at `end` once per column, independent of parent.
    pub(super) fn score_column_edges(
        &self,
        p: &Prepared,
        end: usize,
        edges: &[(i32, ChannelKind, &str, [u8; 8])],
        out: &mut Vec<(i64, i32)>,
    ) -> bool {
        let Some(n) = &self.net else {
            return false;
        };
        let q = slot_q(p, end);
        let lse = slot_top(p, end);
        let r0 = slot_r(p, end, false, false);
        let r1 = slot_r(p, end, true, false);
        let r2 = slot_r(p, end, false, true);
        let r3 = slot_r(p, end, true, true);
        let rs = [r0, r1, r2, r3];
        // Candidate ids are the stable vocabulary index used by the model.
        // A complete-vocabulary scratch array used to live here.  Apart from
        // being needlessly large for ordinary columns, its initialization
        // wrote 32 KiB to the stack on every call.  Columns normally contain
        // only a few dozen distinct ids, so use a small open-addressed cache
        // and fall back to the model for a pathological collision-heavy
        // column.  The cache is deliberately local to preserve the immutable
        // Brain contract and avoid cross-query state.
        const CACHE_SLOTS: usize = 512;
        const CACHE_MASK: usize = CACHE_SLOTS - 1;
        let mut cache_ids = [u16::MAX; CACHE_SLOTS];
        let mut cache_scores = [0f32; CACHE_SLOTS];
        let mut score_id = |id: usize| -> f32 {
            // The shipped vocabulary is below u16::MAX.  Keep larger ids
            // uncached so a future model cannot truncate an index.
            let Ok(key) = u16::try_from(id) else {
                return n.score(q, id);
            };
            let mut slot = (usize::from(key).wrapping_mul(17)) & CACHE_MASK;
            for _ in 0..CACHE_SLOTS {
                let cached = cache_ids[slot];
                if cached == key {
                    let score = cache_scores[slot];
                    if score.is_finite() {
                        return score;
                    }
                    break;
                }
                if cached == u16::MAX {
                    let score = n.score(q, id);
                    if score.is_finite() {
                        cache_ids[slot] = key;
                        cache_scores[slot] = score;
                    }
                    return score;
                }
                slot = (slot + 1) & CACHE_MASK;
            }
            // Full tables and non-finite scores are intentionally uncached.
            n.score(q, id)
        };
        out.clear();
        out.reserve(edges.len());
        for &(cost, kind, text, ends) in edges {
            let edit = (kind == ChannelKind::Correction) as usize;
            let mut learned = 0i64;
            let mut hint = 0i32;
            for (pos, c) in text.chars().enumerate() {
                let exact = (pos > 0 || cost == 0) as usize;
                let id = n.id(brain_stat::token(c));
                // Same per-character contract as `advance_batch`: score each
                // character at its own reading end when the channel knows it.
                let own = ends
                    .get(pos)
                    .map_or(end, |&v| if v == 0 { end } else { v as usize });
                if own == end {
                    let r = rs[exact | (edit << 1)];
                    learned += i64::from(char_term(score_id(id), lse));
                    hint = units(r[1]);
                } else {
                    let r = slot_r(p, own, exact != 0, edit != 0);
                    learned += i64::from(char_term(n.score(slot_q(p, own), id), slot_top(p, own)));
                    hint = units(r[1]);
                }
            }
            out.push((learned, hint));
        }
        true
    }
    #[cfg(test)]
    pub(super) fn stat_mut(&mut self) -> &mut StatBrain<'a> {
        &mut self.base
    }
}

impl brain_stat::Proposer for NeuralBrain<'_> {
    fn has_neural_fast_path(&self) -> bool {
        self.net.is_some()
    }
    fn neural_propose_scores(
        &self,
        p: &Prepared,
        end: usize,
        tokens: &[u16],
        out: &mut Vec<i32>,
    ) -> bool {
        self.propose_scores_fast(p, end, tokens, out)
    }
    fn neural_score_edges(
        &self,
        p: &Prepared,
        end: usize,
        edges: &[(i32, ChannelKind, &str, [u8; 8])],
        out: &mut Vec<(i64, i32)>,
    ) -> bool {
        self.score_column_edges(p, end, edges, out)
    }
    fn stat(&self) -> &StatBrain<'_> {
        &self.base
    }
}
