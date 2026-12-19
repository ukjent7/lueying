//! Scalar reference for GPU-kit RightKeys(6). Dequantize once at load.
use super::{
    calibration::{h, sha, u},
    *,
};
use std::collections::HashMap;
type V = Vec<f32>;
type Weights = HashMap<String, V>;
pub struct Network {
    w: Weights,
    ids: Vec<usize>,
    pub tokenizer: Digest,
    pub schema: Digest,
}
#[derive(serde::Deserialize)]
pub struct Probe {
    key_len: usize,
    ctx_len: usize,
    ctx_type: usize,
    cand_ids: Vec<usize>,
    cand_len: usize,
    span_ends: Vec<usize>,
    neg_cand_ids: Vec<usize>,
    target_pos_idx: usize,
    stat_features: V,
}
fn dot(x: &[f32], y: &[f32]) -> f32 {
    x.iter().zip(y).map(|(a, b)| a * b).sum()
}
fn gelu(x: f32) -> f32 {
    // erf approximation with maximum absolute error 1.5e-7.
    let t = 1. / (1. + 0.3275911 * x.abs() * std::f32::consts::FRAC_1_SQRT_2);
    let tail = (((((1.0614054 * t - 1.4531521) * t + 1.4214138) * t - 0.28449672) * t + 0.2548296)
        * t)
        * (-0.5 * x * x).exp();
    0.5 * x * (1. + x.signum() * (1. - tail))
}
fn sigmoid(x: f32) -> f32 {
    1. / (1. + (-x).exp())
}
impl Network {
    pub fn parse(b: &[u8], vocab: &[u8], id: Digest, probes: &[Probe]) -> Option<Self> {
        let schema = sha(b"v1_shared_brain_feat_schema_16d_r6_ctx96");
        let tokenizer = sha(vocab);
        let lines = include_str!("../../../../dict/v1/lyn1.schema").lines();
        let n = lines.clone().count();
        if b.len() < 128 + 72 * n
            || &b[..4] != b"LYN1"
            || u(b, 4) != 1
            || u(b, 8) != 0x01020304
            || u(b, 12) as usize != n
            || b[16..24] != (b.len() as u64).to_le_bytes()
            || u(b, 24) != 31
            || h(b, 28) != 6
            || h(b, 30) != 256
            || b[32..64] != tokenizer
            || b[64..96] != schema
            || b[96..128] != id
            || vocab.len() != 8128 * 2
            || probes.len() != 4
        {
            return None;
        }
        let mut ids = vec![3; 65536];
        for (i, t) in vocab.chunks_exact(2).enumerate() {
            let t = h(t, 0) as usize;
            if i < 6 && t != i {
                return None;
            }
            if t >= 0x3400 {
                ids[t] = i
            }
        }
        // GPU-kit trained ASCII as one class. Keep this adaptor out of LYM1.
        ids[4] = 4;
        ids[5] = 4;
        let mut w = Weights::new();
        let mut cursor = 128 + n * 72;
        let mut golden = HashMap::new();
        for (line, d) in lines.zip(b[128..].chunks_exact(72)) {
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            let ty = fields.next()?.parse::<u32>().ok()?;
            let dims: Vec<u32> = fields.map(|s| s.parse().unwrap()).collect();
            let size = dims.iter().product::<u32>() as usize
                * match ty {
                    1 => 1,
                    4 => 2,
                    _ => 4,
                };
            if d[..name.len()] != *name.as_bytes()
                || d[name.len()..32].iter().any(|&v| v != 0)
                || u(d, 32) != ty
                || u(d, 36) as usize != dims.len()
                || (0..4).any(|j| u(d, 40 + 4 * j) != dims.get(j).copied().unwrap_or(0))
                || d[56..64] != (cursor as u64).to_le_bytes()
                || d[64..72] != (size as u64).to_le_bytes()
            {
                return None;
            }
            let r = b.get(cursor..cursor + size)?;
            cursor = (cursor + size).next_multiple_of(8);
            if name.starts_with("probe.") {
                golden.insert(name, r);
                continue;
            }
            if ty == 1 {
                w.insert(name.into(), r.iter().map(|&v| v as i8 as f32).collect());
                continue;
            }
            let data: V = r.chunks_exact(4).map(|v| f32::from_bits(u(v, 0))).collect();
            if data.iter().any(|x| !x.is_finite() || x.abs() > 128.) {
                return None;
            }
            if let Some(k) = name.strip_suffix(".s") {
                let a = w.get_mut(k)?;
                let stride = a.len() / data.len();
                for (row, s) in a.chunks_exact_mut(stride).zip(data) {
                    if s <= 0. {
                        return None;
                    }
                    for x in row {
                        *x *= s
                    }
                }
            } else {
                w.insert(name.into(), data);
            }
        }
        if cursor != b.len() {
            return None;
        }
        let net = Self {
            w,
            ids,
            tokenizer,
            schema,
        };
        for (i, p) in probes.iter().enumerate() {
            let keys = &golden["probe.key_bytes"][80 * i..80 * i + 80];
            let ctx = &golden["probe.ctx_ids"][32 * i..32 * i + 32];
            let j = p.target_pos_idx;
            if p.ctx_type >= 4
                || p.ctx_len > 16
                || !(1..=80).contains(&p.key_len)
                || p.cand_len > 16
                || j >= p.cand_len
                || p.neg_cand_ids.len() != 8
                || p.stat_features.len() != 16
            {
                return None;
            }
            let cand = p.cand_ids.get(..p.cand_len)?;
            let pos = *p.span_ends.get(j)?;
            let ctx: Vec<_> = ctx
                .chunks_exact(2)
                .take(p.ctx_len)
                .map(|v| h(v, 0) as usize)
                .collect();
            if !(1..=80).contains(&pos)
                || ctx
                    .iter()
                    .chain(cand)
                    .chain(&p.neg_cand_ids)
                    .any(|&x| x >= 8128)
            {
                return None;
            }
            let c = net.context(&ctx, p.ctx_type);
            let k = net.keys(keys);
            let (q, res) = net.edge(&k[pos - 1], &c, &p.stat_features[5..9]);
            for (l, &t) in std::iter::once(&cand[j]).chain(&p.neg_cand_ids).enumerate() {
                let v = net.score(&q, t) + if l == 0 { res[0] * 0.25 } else { 0. };
                if !v.is_finite()
                    || (v * 256.).round_ties_even() as i32
                        != u(golden["probe.edge_i32"], 4 * (9 * i + l)) as i32
                {
                    return None;
                }
            }
            let y = net.quality(&k[p.key_len - 1], &c, cand, &p.stat_features);
            for (l, x) in y[..3].iter().enumerate() {
                let diff = x - f32::from_bits(u(golden["probe.qual_f32"], 4 * (3 * i + l)));
                if !diff.is_finite() || diff.abs() > 0.00005 {
                    return None;
                }
            }
        }
        Some(net)
    }
    pub fn id(&self, t: u16) -> usize {
        self.ids[t as usize]
    }
    fn linear(&self, name: &str, x: &[f32]) -> V {
        let (weight, bias) = if let Some(s) = name.strip_prefix("gru.") {
            (format!("ctx_gru.w_{s}_l0"), format!("ctx_gru.b_{s}_l0"))
        } else {
            (format!("{name}.w"), format!("{name}.b"))
        };
        self.w[&weight]
            .chunks_exact(x.len())
            .zip(&self.w[&bias])
            .map(|(row, b)| dot(row, x) + b)
            .collect()
    }
    fn norm(&self, name: &str, x: &mut [f32]) {
        let m = x.iter().sum::<f32>() / x.len() as f32;
        let sd = (x.iter().map(|v| (v - m).powi(2)).sum::<f32>() / x.len() as f32 + 1e-5).sqrt();
        for ((v, w), b) in x
            .iter_mut()
            .zip(&self.w[&format!("{name}.w")])
            .zip(&self.w[&format!("{name}.b")])
        {
            *v = gelu((*v - m) / sd * w + b)
        }
    }
    pub fn context(&self, ids: &[usize], kind: usize) -> V {
        let mut h = vec![0.; 96];
        if kind != 0 {
            for &i in ids {
                let a = self.linear("gru.ih", &self.w["tok_emb.w"][i * 96..i * 96 + 96]);
                let b = self.linear("gru.hh", &h);
                for j in 0..96 {
                    let r = sigmoid(a[j] + b[j]);
                    let z = sigmoid(a[96 + j] + b[96 + j]);
                    h[j] = z * h[j] + (1. - z) * (a[192 + j] + r * b[192 + j]).tanh()
                }
            }
        }
        for (j, v) in h.iter_mut().enumerate() {
            *v += self.w["ctx_type_emb.w"][kind * 96 + j]
        }
        self.linear("ctx_proj", &h)
            .into_iter()
            .map(f32::tanh)
            .collect()
    }
    pub fn keys(&self, raw: &[u8]) -> Vec<V> {
        let mut x: Vec<V> = raw
            .iter()
            .copied()
            .chain(std::iter::repeat(0))
            .take((raw.len() + 6).min(80))
            .map(|v| {
                let i = v.min(127) as usize * 64;
                self.w["key_emb.w"][i..i + 64].to_vec()
            })
            .collect();
        for layer in 1..=3 {
            let name = format!("conv{layer}");
            x = (0..x.len())
                .map(|i| {
                    let mut flat = vec![];
                    for j in 0..x[i].len() {
                        for t in i..i + 3 {
                            flat.push(x.get(t).map_or(0., |r| r[j]))
                        }
                    }
                    let mut y = self.linear(&format!("{name}.conv"), &flat);
                    let skip = if layer == 1 {
                        self.linear("conv1.skip", &x[i])
                    } else {
                        x[i].clone()
                    };
                    for (a, b) in y.iter_mut().zip(skip) {
                        *a += b
                    }
                    self.norm(&format!("{name}.norm"), &mut y);
                    y
                })
                .collect()
        }
        x
    }
    pub fn edge(&self, k: &[f32], c: &[f32], f: &[f32]) -> (V, V) {
        let q = self.linear("span_to_cand", &[k, c].concat());
        let mut x = self.linear("edge_res_fc1", &[&q[..], f].concat());
        for v in &mut x {
            *v = v.max(0.)
        }
        (q, self.linear("edge_res_fc2", &x))
    }
    fn emb(&self, i: usize) -> &[f32] {
        &self.w["cand_emb.w"][96 * i..96 * i + 96]
    }
    pub fn score(&self, q: &[f32], i: usize) -> f32 {
        dot(q, self.emb(i)) / 96f32.sqrt()
    }
    pub fn quality(&self, k: &[f32], c: &[f32], ids: &[usize], f: &[f32]) -> V {
        let mut avg = vec![0.; 96];
        for &i in ids {
            for (v, e) in avg.iter_mut().zip(self.emb(i)) {
                *v += e / ids.len() as f32
            }
        }
        let mut x = self.linear("qual_fc1", &[k, c, &avg, f].concat());
        self.norm("qual_ln1", &mut x);
        let mut y = self.linear("qual_fc2", &x);
        for v in &mut y {
            *v = gelu(*v)
        }
        self.linear("qual_out", &y)
    }
}
