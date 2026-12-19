//! Optional experimental single hidden unit. No live switching or score fusion.
use super::*;
use brain_stat::StatBrain;
pub struct NeuralBrain<'a> {
    base: StatBrain<'a>,
    weights: [i8; 3],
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
impl Brain for NeuralBrain<'_> {
    fn contract(&self) -> Contract {
        Contract {
            feature_schema: [4; 32],
            ..self.base.contract()
        }
    }
    fn prepare(&self, q: &Query, c: &mut EncodeCache) -> Prepared {
        let mut p = self.base.prepare(q, c);
        for x in q.raw.bytes() {
            p.0.extend(self.encode(x.into()).to_le_bytes())
        }
        p
    }
    fn propose(&self, p: &Prepared, l: RawRange, o: &mut ProposalSink) {
        self.base.propose(p, l, o)
    }
    fn advance_batch(&self, p: &Prepared, a: &[ParentEdge], o: &mut [Next]) {
        self.base.advance_batch(p, a, o);
        for (x, y) in a.iter().zip(o) {
            let i = 8 + (p.0.len() - 8) / 5 + 4 * (x.edge.span.end().byte() - 1);
            y.delta.learned = i32::from_le_bytes(p.0[i..i + 4].try_into().unwrap())
                * ((y.state.0 & 7) as i32 - 3)
                / 1024;
        }
    }
    fn finish_batch(&self, p: &Prepared, a: &[Terminal], o: &mut [Finish]) {
        self.base.finish_batch(p, a, o)
    }
}
impl brain_stat::Proposer for NeuralBrain<'_> {
    fn stat(&self) -> &StatBrain<'_> {
        &self.base
    }
}
