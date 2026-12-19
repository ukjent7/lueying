//! Optional GPU-kit generation. All checks complete before replacing calibration.
use super::*;
use brain_stat::StatBrain;
pub struct NeuralBrain<'a> {
    base: StatBrain<'a>,
    weights: [i8; 3],
    net: Option<network::Network>,
}
impl<'a> NeuralBrain<'a> {
    /// Three signed weights (input, bias, output) and an i32 probe at x=7.
    pub fn load(
        base: StatBrain<'a>,
        bytes: &[u8],
        calibration: u32,
    ) -> Result<Self, (&'static str, StatBrain<'a>)> {
        if bytes.len() != 7
            || !base.lm.as_ref().is_some_and(|m| m.probe(1, calibration))
            || base.calibration.digest[..4] != calibration.to_le_bytes()
        {
            return Err((
                "unsupported neural generation; use statistical baseline",
                base,
            ));
        }
        let net = Self {
            base,
            weights: std::array::from_fn(|i| bytes[i] as i8),
            net: None,
        };
        if net.encode(7) != i32::from_le_bytes(bytes[3..].try_into().unwrap()) {
            return Err(("neural probe failed; use statistical baseline", net.base));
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
pub struct Bundle<'a> {
    pub model: &'a [u8],
    pub table: &'a [u8],
    pub section28: &'a [u8],
    pub vocab: &'a [u8],
    pub probes: &'a [Probe],
    pub model_sha: Digest,
    pub table_sha: Digest,
    pub probe_sha: Digest,
    pub calibration: Digest,
}
impl<'a> NeuralBrain<'a> {
    pub fn load_bundle(
        mut base: StatBrain<'a>,
        b: Bundle,
    ) -> Result<Self, (&'static str, StatBrain<'a>)> {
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
            return Err(("invalid neural generation", base));
        };
        base.calibration = cal;
        Ok(Self {
            base,
            net: Some(net),
            weights: [0; 3],
        })
    }
}
// Prepared layout: statistical history + raw, context[96], keys[n][128], n.
fn vectors(p: &Prepared, end: usize) -> (Vec<f32>, Vec<f32>) {
    let n = *p.0.last().unwrap() as usize;
    let data = &p.0[8 + n..];
    let read = |i: usize, len: usize| {
        (i..i + len)
            .map(|j| f32::from_bits(u(data, 4 * j)))
            .collect()
    };
    (read(96 + 128 * (end - 1), 128), read(0, 96))
}
fn units(v: f32) -> i32 {
    (v * 256.).round_ties_even() as i32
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
        let mut p = self.base.prepare(q, c);
        if let Some(n) = &self.net {
            let left = if q.grant.context { q.context.left } else { "" };
            let mut ids: Vec<_> = left
                .chars()
                .rev()
                .take(16)
                .map(|x| n.id(brain_stat::token(x)))
                .collect();
            ids.reverse();
            let kind = if !q.grant.context {
                0
            } else if left.is_empty() {
                1
            } else if left.ends_with(['。', '！', '？', '\n']) {
                2
            } else {
                3
            };
            let ctx = n.context(&ids, kind);
            for x in ctx.into_iter().chain(
                n.keys(q.raw.as_bytes())
                    .into_iter()
                    .take(q.raw.len())
                    .flatten(),
            ) {
                p.0.extend(x.to_le_bytes())
            }
            p.0.push(q.raw.len() as u8);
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
            let (k, c) = vectors(p, l.end().byte());
            let (q, _) = n.edge(&k, &c, &[1., 0., 0., 0.]);
            // Rescore only channel-provided single-token candidates.
            o.sort_by_cached_key(|e| {
                std::cmp::Reverse(match e.label {
                    Label::Emit(PieceId(t)) if t <= 65535 => units(n.score(&q, n.id(t as u16))),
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
                let (k, c) = vectors(p, end);
                let exact = (x.edge.cost == 0) as u8 as f32;
                let edit = (x.edge.kind == ChannelKind::Correction) as u8 as f32;
                let (q, r) = n.edge(&k, &c, &[exact, 1. - exact - edit, edit / end as f32, 0.]);
                y.delta.learned = units(n.score(&q, n.id(y.state.0 as u16)) + 0.25 * r[0]);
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
        for (t, y) in a.iter().zip(o) {
            let len = t.cut.byte();
            let (k, c) = vectors(p, len);
            let ids: Vec<_> = t
                .text
                .chars()
                .take(16)
                .map(|x| n.id(brain_stat::token(x)))
                .collect();
            let b = t.bucket.0;
            let flag = |m: u64| (b & m != 0) as u8 as f32;
            let v = visible(&t.text).max(1) as f32;
            let mut f = [0.; 16];
            let mut history = brain_stat::initial(p).0;
            let mut run = 0;
            for x in t.text.chars() {
                let tok = brain_stat::token(x);
                let lp = self.base.score(history, tok) as f32 / 512.;
                f[0] += lp / v;
                f[1] = f32::min(f[1], lp);
                if self
                    .base
                    .lm
                    .as_ref()
                    .and_then(|m| m.lookup(history & 65535, tok))
                    .and_then(|r| r.1)
                    .is_some()
                {
                    f[2] += 1. / v;
                    run = 0
                } else {
                    run += 1;
                    f[3] = f32::max(f[3], run as f32 / v)
                }
                history = history << 16 | tok as u64;
            }
            // Missing competitor and polyphone summaries are neutral.
            f[4..].copy_from_slice(&[
                (b >> 10) as f32 / 5.,
                1. - flag(8),
                flag(8) * (1. - flag(16)),
                flag(16) / len as f32,
                0.,
                v / 16.,
                flag(4),
                flag(64),
                (t.complete || t.continuable) as u8 as f32,
                0.,
                len as f32 / (4. * v),
                flag(32),
            ]);
            let z = n.quality(&k, &c, &ids, &f);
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
impl brain_stat::Proposer for NeuralBrain<'_> {
    fn stat(&self) -> &StatBrain<'_> {
        &self.base
    }
}
