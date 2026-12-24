//! Optional path-history brain.
//!
//! The model is a compact back-off character automaton.  It is deliberately
//! not a second candidate engine: legal edges still come from the channel and
//! the statistical brain still supplies the calibrated terminal estimate.  A
//! path receives only the model's contextual lift over its unigram score.  In
//! particular, a longer path does not receive a reward merely for containing
//! more characters.

use super::{brain_stat::StatBrain, *};

const MAGIC: &[u8; 4] = b"PGR1";
const HEADER: usize = 32;
const NODE: usize = 12;
const EDGE: usize = 12;
const MAX_NODES: u32 = 1_000_000;
const MAX_EDGES: u32 = 8_000_000;

#[derive(Clone, Copy)]
struct Node {
    first: u32,
    count: u32,
    fail: u32,
}

#[derive(Clone, Copy)]
struct Edge {
    token: u16,
    next: u32,
    score: i32,
}

/// Read-only PGR1 view.  The bytes are authenticated by the enclosing LYM
/// generation digest before this type is constructed.
pub struct PhraseModel<'a> {
    bytes: &'a [u8],
    nodes: u32,
    edges: u32,
    weight_q: i32,
    unk: i32,
}

impl<'a> PhraseModel<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, &'static str> {
        if bytes.len() < HEADER || &bytes[..4] != MAGIC {
            return Err("invalid phrase model header");
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        let order = bytes[6];
        let nodes = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let edges = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let weight_q = i32::from_le_bytes(bytes[16..20].try_into().unwrap());
        let unk = i32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let node_bytes = usize::try_from(nodes)
            .ok()
            .and_then(|n| n.checked_mul(NODE))
            .ok_or("phrase model node overflow")?;
        let edge_bytes = usize::try_from(edges)
            .ok()
            .and_then(|n| n.checked_mul(EDGE))
            .ok_or("phrase model edge overflow")?;
        if version != 1
            || bytes.len() > 64 * 1024 * 1024
            || bytes[7] != 0
            || bytes[24..32] != [0; 8]
            || !(1..=8).contains(&order)
            || !(1..=MAX_NODES).contains(&nodes)
            || edges > MAX_EDGES
            || weight_q <= 0
            || weight_q > 1024
            || HEADER
                .checked_add(node_bytes)
                .and_then(|x| x.checked_add(edge_bytes))
                != Some(bytes.len())
        {
            return Err("invalid phrase model shape");
        }
        let model = Self {
            bytes,
            nodes,
            edges,
            weight_q,
            unk,
        };
        let mut first = 0;
        for i in 0..nodes {
            let n = model.node(i);
            if n.first != first
                || n.count > edges - first
                || (i == 0 && n.fail != 0)
                || (i > 0 && n.fail >= i)
            {
                return Err("invalid phrase model index");
            }
            let mut previous = None;
            for j in first..first + n.count {
                let edge = model.edge(j);
                let offset = HEADER + nodes as usize * NODE + j as usize * EDGE;
                if edge.next >= nodes
                    || bytes[offset + 2..offset + 4] != [0, 0]
                    || previous.is_some_and(|t| t >= edge.token)
                {
                    return Err("invalid phrase model edge");
                }
                previous = Some(edge.token);
            }
            first += n.count;
        }
        if first != edges {
            return Err("unreferenced phrase model edges");
        }
        Ok(model)
    }

    #[inline]
    fn node(&self, i: u32) -> Node {
        debug_assert!(i < self.nodes);
        let p = HEADER + i as usize * NODE;
        Node {
            first: u32::from_le_bytes(self.bytes[p..p + 4].try_into().unwrap()),
            count: u32::from_le_bytes(self.bytes[p + 4..p + 8].try_into().unwrap()),
            fail: u32::from_le_bytes(self.bytes[p + 8..p + 12].try_into().unwrap()),
        }
    }

    #[inline]
    fn edge(&self, i: u32) -> Edge {
        debug_assert!(i < self.edges);
        let p = HEADER + self.nodes as usize * NODE + i as usize * EDGE;
        Edge {
            token: u16::from_le_bytes(self.bytes[p..p + 2].try_into().unwrap()),
            next: u32::from_le_bytes(self.bytes[p + 4..p + 8].try_into().unwrap()),
            score: i32::from_le_bytes(self.bytes[p + 8..p + 12].try_into().unwrap()),
        }
    }

    #[inline]
    fn find(&self, state: u32, token: u16) -> Option<Edge> {
        let n = self.node(state);
        let mut lo = n.first;
        let mut hi = n.first + n.count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let e = self.edge(mid);
            match e.token.cmp(&token) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(e),
            }
        }
        None
    }

    /// Advance the automaton and return the contextual log probability.
    /// Missing contexts back off through the suffix failure links.
    #[inline]
    pub fn step(&self, mut state: u32, token: u16) -> (u32, i32) {
        // The production model is a Chinese phrase prior.  Punctuation,
        // latin and digits delimit it instead of creating accidental rewards.
        if !(0x3400..=0x9fff).contains(&token) {
            return (0, 0);
        }
        loop {
            if let Some(edge) = self.find(state, token) {
                return (edge.next, edge.score);
            }
            if state == 0 {
                return (0, self.unk);
            }
            state = self.node(state).fail;
        }
    }

    #[inline]
    fn unigram(&self, token: u16) -> i32 {
        self.find(0, token).map_or(self.unk, |e| e.score)
    }

    #[inline]
    fn residual(&self, state: u32, token: u16) -> i32 {
        let (_, contextual) = self.step(state, token);
        let lift = contextual.saturating_sub(self.unigram(token));
        ((i64::from(lift) * i64::from(self.weight_q)) / 256)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

pub struct PhraseBrain<'a> {
    base: StatBrain<'a>,
    model: PhraseModel<'a>,
}

impl<'a> PhraseBrain<'a> {
    pub fn load(
        base: StatBrain<'a>,
        bytes: &'a [u8],
    ) -> Result<Self, (&'static str, Box<StatBrain<'a>>)> {
        let model = match PhraseModel::parse(bytes) {
            Ok(model) => model,
            Err(error) => return Err((error, Box::new(base))),
        };
        Ok(Self { base, model })
    }

    #[cfg(test)]
    pub(crate) fn stat_mut(&mut self) -> &mut StatBrain<'a> {
        &mut self.base
    }
}

impl Brain for PhraseBrain<'_> {
    fn contract(&self) -> Contract {
        let mut c = self.base.contract();
        c.law = StateLaw::Finite {
            schema: StateSchemaId(2),
        };
        c.feature_schema = [0x50; 32];
        c
    }

    fn prepare(&self, q: &Query, cache: &mut EncodeCache) -> Prepared {
        self.base.prepare(q, cache)
    }

    fn initial_state(&self, q: &Query) -> BrainState {
        let mut state = 0;
        if q.grant.context {
            for c in q.context.left.chars() {
                let t = brain_stat::token(c);
                if !(0x3400..=0x9fff).contains(&t) {
                    state = 0;
                } else {
                    state = self.model.step(state, t).0;
                }
            }
        }
        BrainState { state }
    }

    fn propose(&self, p: &Prepared, loc: RawRange, out: &mut ProposalSink) {
        self.base.propose(p, loc, out)
    }

    fn advance_batch(&self, p: &Prepared, legal: &[ParentEdge], out: &mut [Next]) {
        self.base.advance_batch(p, legal, out);
        for (parent, next) in legal.iter().zip(out) {
            let token = match parent.edge.label {
                Label::Emit(PieceId(t)) => t as u16,
                _ => {
                    next.brain_state = BrainState::default();
                    continue;
                }
            };
            let state = parent.brain_state.state;
            let (next_state, _) = self.model.step(state, token);
            next.brain_state = BrainState { state: next_state };
            next.delta.learned = self.model.residual(state, token);
        }
    }

    fn finish_batch(&self, p: &Prepared, ends: &[Terminal], out: &mut [Finish]) {
        self.base.finish_batch(p, ends, out)
    }
}

impl brain_stat::Proposer for PhraseBrain<'_> {
    fn stat(&self) -> &StatBrain<'_> {
        &self.base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        // root: 甲 -> node 1, -100; node 1: 乙 -> root, -50.
        let mut b = vec![0; HEADER + NODE * 2 + EDGE * 2];
        b[..4].copy_from_slice(MAGIC);
        b[4..6].copy_from_slice(&1u16.to_le_bytes());
        b[6] = 2;
        b[8..12].copy_from_slice(&2u32.to_le_bytes());
        b[12..16].copy_from_slice(&2u32.to_le_bytes());
        b[16..20].copy_from_slice(&256i32.to_le_bytes());
        b[20..24].copy_from_slice(&(-9000i32).to_le_bytes());
        // root edge 0, node 1 edge 1; both nodes fail root.
        b[HEADER..HEADER + 4].copy_from_slice(&0u32.to_le_bytes());
        b[HEADER + 4..HEADER + 8].copy_from_slice(&1u32.to_le_bytes());
        b[HEADER + 8..HEADER + 12].copy_from_slice(&0u32.to_le_bytes());
        b[HEADER + NODE..HEADER + NODE + 4].copy_from_slice(&1u32.to_le_bytes());
        b[HEADER + NODE + 4..HEADER + NODE + 8].copy_from_slice(&1u32.to_le_bytes());
        b[HEADER + NODE + 8..HEADER + NODE + 12].copy_from_slice(&0u32.to_le_bytes());
        let e = HEADER + NODE * 2;
        b[e..e + 2].copy_from_slice(&('甲' as u16).to_le_bytes());
        b[e + 4..e + 8].copy_from_slice(&1u32.to_le_bytes());
        b[e + 8..e + 12].copy_from_slice(&(-100i32).to_le_bytes());
        b[e + EDGE..e + EDGE + 2].copy_from_slice(&('乙' as u16).to_le_bytes());
        b[e + EDGE + 4..e + EDGE + 8].copy_from_slice(&0u32.to_le_bytes());
        b[e + EDGE + 8..e + EDGE + 12].copy_from_slice(&(-50i32).to_le_bytes());
        b
    }

    #[test]
    fn automaton_and_residual_are_deterministic() {
        let bytes = fixture();
        let m = PhraseModel::parse(&bytes).unwrap();
        let (s, score) = m.step(0, '甲' as u16);
        assert_eq!((s, score), (1, -100));
        assert_eq!(m.residual(s, '乙' as u16), 8950);
        assert_eq!(m.residual(0, '甲' as u16), 0);
        assert_eq!(m.step(s, '、' as u16), (0, 0));
    }

    #[test]
    fn rejects_bad_index() {
        let mut b = fixture();
        b[HEADER + 8..HEADER + 12].copy_from_slice(&9u32.to_le_bytes());
        assert!(matches!(
            PhraseModel::parse(&b),
            Err("invalid phrase model index")
        ));
    }
}
