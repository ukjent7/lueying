//! Fast CPU implementation for GPU-kit RightKeys(6), bit-exact with the
//! scalar reference on all LYN1 golden probes.
use super::{
    calibration::{h, sha, u},
    *,
};
use std::collections::HashMap;

const INV_SQRT_96: f32 = 0.10206207;

pub struct Network<'a> {
    ids: Box<[u16; 27654]>,
    tok_emb_q: &'a [u8],
    tok_emb_s: Box<[f32]>,
    cand_emb_q: &'a [u8],
    cand_emb_s: Box<[f32]>,
    ctx_type_emb: [[f32; 96]; 4],
    gru_ih_q: &'a [u8],
    gru_ih_s: [f32; 288],
    gru_ih_b: [f32; 288],
    gru_hh_q: &'a [u8],
    gru_hh_s: [f32; 288],
    gru_hh_b: [f32; 288],
    ctx_proj_q: &'a [u8],
    ctx_proj_s: [f32; 96],
    ctx_proj_b: [f32; 96],
    // Precomputed [3][128][128] tables for conv1 + skip fused over 128 key bytes.
    conv1_lut: Box<[f32]>,
    conv1_norm_w: [f32; 128],
    conv1_norm_b: [f32; 128],
    conv2_w0: Box<[f32]>,
    conv2_w1: Box<[f32]>,
    conv2_w2: Box<[f32]>,
    conv2_b: [f32; 128],
    conv2_norm_w: [f32; 128],
    conv2_norm_b: [f32; 128],
    conv3_w0: Box<[f32]>,
    conv3_w1: Box<[f32]>,
    conv3_w2: Box<[f32]>,
    conv3_b: [f32; 128],
    conv3_norm_w: [f32; 128],
    conv3_norm_b: [f32; 128],
    span_w_k: Box<[f32]>,
    span_w_c: Box<[f32]>,
    span_b: [f32; 96],
    edge_fc1_w_q: Box<[f32]>,
    edge_fc1_w_f: [[f32; 4]; 64],
    edge_fc1_b: [f32; 64],
    edge_fc2_w: [[f32; 64]; 2],
    edge_fc2_b: [f32; 2],
    qual_fc1_q: &'a [u8],
    qual_fc1_s: [f32; 128],
    qual_fc1_b: [f32; 128],
    qual_ln1_w: [f32; 128],
    qual_ln1_b: [f32; 128],
    qual_fc2_q: &'a [u8],
    qual_fc2_s: [f32; 64],
    qual_fc2_b: [f32; 64],
    qual_out_w: [[f32; 64]; 4],
    qual_out_b: [f32; 4],
    avx2: bool,
    pub tokenizer: Digest,
    pub schema: Digest,
}

#[derive(Clone, Default)]
pub struct KeyState {
    pub raw: Vec<u8>,
    pub conv1: Vec<[f32; 128]>,
    pub conv2: Vec<[f32; 128]>,
    pub conv3: Vec<[f32; 128]>,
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
    stat_features: Vec<f32>,
}

#[inline(always)]
fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hsum256_ps(v: std::arch::x86_64::__m256) -> f32 {
    use std::arch::x86_64::*;
    let lo = _mm256_castps256_ps128(v);
    let hi = _mm256_extractf128_ps(v, 1);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(shuf, sums);
    _mm_cvtss_f32(_mm_add_ss(sums, shuf2))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let ap = a.as_ptr();
    let bp = b.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0;
    while i + 16 <= n {
        let va0 = unsafe { _mm256_loadu_ps(ap.add(i)) };
        let vb0 = unsafe { _mm256_loadu_ps(bp.add(i)) };
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(va0, vb0));
        let va1 = unsafe { _mm256_loadu_ps(ap.add(i + 8)) };
        let vb1 = unsafe { _mm256_loadu_ps(bp.add(i + 8)) };
        acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(va1, vb1));
        i += 16;
    }
    while i + 8 <= n {
        let va = unsafe { _mm256_loadu_ps(ap.add(i)) };
        let vb = unsafe { _mm256_loadu_ps(bp.add(i)) };
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(va, vb));
        i += 8;
    }
    let mut sum = unsafe { hsum256_ps(_mm256_add_ps(acc0, acc1)) };
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_f32_i8_96_avx2(q: &[f32; 96], row: &[u8]) -> f32 {
    use std::arch::x86_64::*;
    debug_assert_eq!(row.len(), 96);
    let qp = q.as_ptr();
    let rp = row.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0;
    while i < 96 {
        let vq0 = unsafe { _mm256_loadu_ps(qp.add(i)) };
        let r0 = unsafe { _mm_loadl_epi64(rp.add(i) as *const __m128i) };
        let vr0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(r0));
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(vq0, vr0));

        let vq1 = unsafe { _mm256_loadu_ps(qp.add(i + 8)) };
        let r1 = unsafe { _mm_loadl_epi64(rp.add(i + 8) as *const __m128i) };
        let vr1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(r1));
        acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(vq1, vr1));
        i += 16;
    }
    unsafe { hsum256_ps(_mm256_add_ps(acc0, acc1)) }
}

#[inline(always)]
fn dot_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s = 0f32;
    for (&x, &y) in a.iter().zip(b) {
        s += x * y;
    }
    s
}

#[inline(always)]
fn dot(avx2: bool, a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        return unsafe { dot_f32_avx2(a, b) };
    }
    let _ = avx2;
    dot_scalar(a, b)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_f32_i8_avx2(x: &[f32], row: &[u8]) -> f32 {
    use std::arch::x86_64::*;
    let n = x.len();
    let xp = x.as_ptr();
    let rp = row.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0;
    while i + 16 <= n {
        let vx0 = unsafe { _mm256_loadu_ps(xp.add(i)) };
        let r0 = unsafe { _mm_loadl_epi64(rp.add(i) as *const __m128i) };
        let vr0 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(r0));
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(vx0, vr0));

        let vx1 = unsafe { _mm256_loadu_ps(xp.add(i + 8)) };
        let r1 = unsafe { _mm_loadl_epi64(rp.add(i + 8) as *const __m128i) };
        let vr1 = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(r1));
        acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(vx1, vr1));
        i += 16;
    }
    while i + 8 <= n {
        let vx = unsafe { _mm256_loadu_ps(xp.add(i)) };
        let r = unsafe { _mm_loadl_epi64(rp.add(i) as *const __m128i) };
        let vr = _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(r));
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(vx, vr));
        i += 8;
    }
    let mut s = unsafe { hsum256_ps(_mm256_add_ps(acc0, acc1)) };
    while i < n {
        s += x[i] * (row[i] as i8) as f32;
        i += 1;
    }
    s
}

#[inline(always)]
fn dot_i8(avx2: bool, x: &[f32], row: &[u8]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        return unsafe { dot_f32_i8_avx2(x, row) };
    }
    let _ = avx2;
    let mut s = 0f32;
    for (&a, &b) in x.iter().zip(row) {
        s += a * (b as i8) as f32;
    }
    s
}

#[inline(always)]
fn dot_i8_96(avx2: bool, q: &[f32; 96], row: &[u8]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        return unsafe { dot_f32_i8_96_avx2(q, row) };
    }
    let _ = avx2;
    let mut s = 0f32;
    for i in 0..96 {
        s += q[i] * (row[i] as i8) as f32;
    }
    s
}

/// Exact i8 x i8 dot product of length 96.  Row bytes are clamped to
/// [-127, 127] (the exporter's symmetric range) in both kernels so the AVX2
/// sign trick and the scalar loop agree on every input.
#[inline(always)]
fn idot_i8_96(avx2: bool, q: &[i8; 96], row: &[u8]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        return unsafe { idot_i8_96_avx2(q, row) };
    }
    let _ = avx2;
    let mut s = 0i32;
    for i in 0..96 {
        s += i32::from(q[i]) * i32::from((row[i] as i8).max(-127));
    }
    s
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn idot_i8_96_avx2(q: &[i8; 96], row: &[u8]) -> i32 {
    unsafe {
        use std::arch::x86_64::*;
        assert!(row.len() >= 96);
        let ones = _mm256_set1_epi16(1);
        let floor = _mm256_set1_epi8(-127);
        let mut acc = _mm256_setzero_si256();
        for k in 0..3 {
            let qv = _mm256_loadu_si256(q.as_ptr().add(32 * k) as *const __m256i);
            let rv = _mm256_max_epi8(
                _mm256_loadu_si256(row.as_ptr().add(32 * k) as *const __m256i),
                floor,
            );
            // |q| * (row * sign(q)): u8 x i8 pairs, |pair sum| <= 2 * 127 * 127.
            let p = _mm256_maddubs_epi16(_mm256_sign_epi8(qv, qv), _mm256_sign_epi8(rv, qv));
            acc = _mm256_add_epi32(acc, _mm256_madd_epi16(p, ones));
        }
        let lo = _mm256_castsi256_si128(acc);
        let hi = _mm256_extracti128_si256(acc, 1);
        let x = _mm_add_epi32(lo, hi);
        let x = _mm_add_epi32(x, _mm_shuffle_epi32(x, 0b01_00_11_10));
        let x = _mm_add_epi32(x, _mm_shuffle_epi32(x, 0b10_11_00_01));
        _mm_cvtsi128_si32(x)
    }
}

#[inline(always)]
fn gelu(x: f32) -> f32 {
    // erf approximation with maximum absolute error 1.5e-7.
    let t = 1. / (1. + 0.3275911 * x.abs() * std::f32::consts::FRAC_1_SQRT_2);
    let tail = (((((1.0614054 * t - 1.4531521) * t + 1.4214138) * t - 0.28449672) * t + 0.2548296)
        * t)
        * (-0.5 * x * x).exp();
    0.5 * x * (1. + x.signum() * (1. - tail))
}

#[inline(always)]
fn sigmoid(x: f32) -> f32 {
    1. / (1. + (-x).exp())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
// ln2 hi/lo split below uses full-precision literals on purpose.
#[allow(clippy::excessive_precision)]
unsafe fn exp_neg_ps_avx2(x: std::arch::x86_64::__m256) -> std::arch::x86_64::__m256 {
    use std::arch::x86_64::*;
    // Accurate to ~1.5e-7 for x <= 0 (used by gelu's exp(-0.5*v^2)).
    let min_x = _mm256_set1_ps(-87.33654f32);
    let xc = _mm256_max_ps(x, min_x);
    let log2e = _mm256_set1_ps(std::f32::consts::LOG2_E);
    let ln2_hi = _mm256_set1_ps(0.693359375f32);
    let ln2_lo = _mm256_set1_ps(-2.12194440e-4f32);
    let kf = _mm256_round_ps(
        _mm256_mul_ps(xc, log2e),
        _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC,
    );
    let r = _mm256_sub_ps(
        _mm256_sub_ps(xc, _mm256_mul_ps(kf, ln2_hi)),
        _mm256_mul_ps(kf, ln2_lo),
    );
    let mut p = _mm256_set1_ps(1.0 / 720.0);
    p = _mm256_add_ps(_mm256_mul_ps(p, r), _mm256_set1_ps(1.0 / 120.0));
    p = _mm256_add_ps(_mm256_mul_ps(p, r), _mm256_set1_ps(1.0 / 24.0));
    p = _mm256_add_ps(_mm256_mul_ps(p, r), _mm256_set1_ps(1.0 / 6.0));
    p = _mm256_add_ps(_mm256_mul_ps(p, r), _mm256_set1_ps(0.5));
    p = _mm256_add_ps(_mm256_mul_ps(p, r), _mm256_set1_ps(1.0));
    p = _mm256_add_ps(_mm256_mul_ps(p, r), _mm256_set1_ps(1.0));
    let ki = _mm256_cvtps_epi32(kf);
    let pow2k = _mm256_castsi256_ps(_mm256_slli_epi32(
        _mm256_add_epi32(ki, _mm256_set1_epi32(127)),
        23,
    ));
    let res = _mm256_mul_ps(p, pow2k);
    let mask = _mm256_cmp_ps(x, min_x, _CMP_GT_OQ);
    _mm256_and_ps(res, mask)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn gelu_slice_avx2(xs: &mut [f32]) {
    use std::arch::x86_64::*;
    let abs_mask = _mm256_castsi256_ps(_mm256_set1_epi32(0x7fff_ffffu32 as i32));
    let sign_mask = _mm256_castsi256_ps(_mm256_set1_epi32(0x8000_0000u32 as i32));
    let one = _mm256_set1_ps(1.0);
    let half = _mm256_set1_ps(0.5);
    let neg_half = _mm256_set1_ps(-0.5);
    let c_p = _mm256_set1_ps(0.3275911 * std::f32::consts::FRAC_1_SQRT_2);
    let a5 = _mm256_set1_ps(1.0614054);
    let a4 = _mm256_set1_ps(-1.4531521);
    let a3 = _mm256_set1_ps(1.4214138);
    let a2 = _mm256_set1_ps(-0.28449672);
    let a1 = _mm256_set1_ps(0.2548296);

    let mut i = 0;
    let ptr = xs.as_mut_ptr();
    while i + 8 <= xs.len() {
        let x = unsafe { _mm256_loadu_ps(ptr.add(i)) };
        let ax = _mm256_and_ps(x, abs_mask);
        let t = _mm256_div_ps(one, _mm256_add_ps(one, _mm256_mul_ps(c_p, ax)));
        let poly = _mm256_add_ps(_mm256_mul_ps(a5, t), a4);
        let poly = _mm256_add_ps(_mm256_mul_ps(poly, t), a3);
        let poly = _mm256_add_ps(_mm256_mul_ps(poly, t), a2);
        let poly = _mm256_add_ps(_mm256_mul_ps(poly, t), a1);
        let poly = _mm256_mul_ps(poly, t);
        let e = unsafe { exp_neg_ps_avx2(_mm256_mul_ps(neg_half, _mm256_mul_ps(x, x))) };
        let erf_abs = _mm256_sub_ps(one, _mm256_mul_ps(poly, e));
        // sign(x) * erf_abs (note: for x == 0, x * (...) == 0 regardless of sign bit)
        let erf_signed = _mm256_or_ps(erf_abs, _mm256_and_ps(x, sign_mask));
        let out = _mm256_mul_ps(_mm256_mul_ps(half, x), _mm256_add_ps(one, erf_signed));
        unsafe { _mm256_storeu_ps(ptr.add(i), out) };
        i += 8;
    }
    while i < xs.len() {
        xs[i] = gelu(xs[i]);
        i += 1;
    }
}

#[inline(always)]
fn gelu_slice(avx2: bool, xs: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        unsafe { gelu_slice_avx2(xs) };
        return;
    }
    let _ = avx2;
    for v in xs.iter_mut() {
        *v = gelu(*v);
    }
}

#[inline(always)]
fn norm_gelu_128(avx2: bool, x: &mut [f32; 128], w: &[f32; 128], b: &[f32; 128]) {
    let mut sum = 0f32;
    for &v in x.iter() {
        sum += v;
    }
    let m = sum * (1.0 / 128.0);
    let mut var = 0f32;
    for &v in x.iter() {
        let d = v - m;
        var += d * d;
    }
    let inv_sd = 1.0 / (var * (1.0 / 128.0) + 1e-5).sqrt();
    for i in 0..128 {
        x[i] = (x[i] - m) * inv_sd * w[i] + b[i];
    }
    gelu_slice(avx2, x);
}

fn dequant_matrix(q: &[u8], s: &[f32]) -> Option<Vec<f32>> {
    if s.is_empty() || !q.len().is_multiple_of(s.len()) {
        return None;
    }
    let stride = q.len() / s.len();
    let mut out = Vec::with_capacity(q.len());
    for (row, &scale) in q.chunks_exact(stride).zip(s) {
        if !scale.is_finite() || scale <= 0. {
            return None;
        }
        for &v in row {
            out.push((v as i8) as f32 * scale);
        }
    }
    Some(out)
}

type Conv128Triple = (Box<[f32]>, Box<[f32]>, Box<[f32]>);

fn repack_conv128_from_q(q: &[u8], s: &[f32]) -> Option<Conv128Triple> {
    if q.len() != 128 * 128 * 3 || s.len() != 128 {
        return None;
    }
    let mut w0 = vec![0f32; 128 * 128];
    let mut w1 = vec![0f32; 128 * 128];
    let mut w2 = vec![0f32; 128 * 128];
    for o in 0..128 {
        let scale = s[o];
        if !scale.is_finite() || scale <= 0. {
            return None;
        }
        for c in 0..128 {
            let base = (o * 128 + c) * 3;
            w0[o * 128 + c] = (q[base] as i8) as f32 * scale;
            w1[o * 128 + c] = (q[base + 1] as i8) as f32 * scale;
            w2[o * 128 + c] = (q[base + 2] as i8) as f32 * scale;
        }
    }
    Some((
        w0.into_boxed_slice(),
        w1.into_boxed_slice(),
        w2.into_boxed_slice(),
    ))
}

impl<'a> Network<'a> {
    pub fn parse(b: &'a [u8], vocab: &[u8], id: Digest, probes: &[Probe]) -> Option<Self> {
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
        let mut ids = vec![3u16; 27654].into_boxed_slice();
        for (i, t) in vocab.as_chunks::<2>().0.iter().enumerate() {
            let t = h(t, 0) as usize;
            if i < 6 && t != i {
                return None;
            }
            if (0x3400..=0x9fff).contains(&t) {
                ids[6 + (t - 0x3400)] = i as u16;
            }
        }
        // GPU-kit trained ASCII as one class. Keep this adaptor out of LYM1.
        ids[4] = 4;
        ids[5] = 4;
        let ids: Box<[u16; 27654]> = ids.try_into().ok()?;

        let mut q_raw: HashMap<&str, &'a [u8]> = HashMap::new();
        let mut f_raw: HashMap<&str, Vec<f32>> = HashMap::new();
        let mut golden: HashMap<&str, &[u8]> = HashMap::new();
        let mut cursor = 128 + n * 72;
        for (line, d) in lines.zip(b[128..].as_chunks::<72>().0.iter()) {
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
                q_raw.insert(name, r);
                continue;
            }
            let data: Vec<f32> = r
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_bits(u(v, 0)))
                .collect();
            if data.iter().any(|x| !x.is_finite() || x.abs() > 128.) {
                return None;
            }
            if name.ends_with(".s") && data.iter().any(|&s| s <= 0.) {
                return None;
            }
            f_raw.insert(name, data);
        }
        if cursor != b.len() {
            return None;
        }

        let take_dequant = |q_raw: &mut HashMap<&str, &'a [u8]>,
                            f_raw: &mut HashMap<&str, Vec<f32>>,
                            name: &str,
                            scale_name: &str|
         -> Option<Vec<f32>> {
            let q = q_raw.remove(name)?;
            let s = f_raw.remove(scale_name)?;
            dequant_matrix(q, &s)
        };
        let take_arr = |f_raw: &mut HashMap<&str, Vec<f32>>, name: &str| -> Option<Vec<f32>> {
            f_raw.remove(name)
        };

        let tok_emb_q = q_raw.remove("tok_emb.w")?;
        let tok_emb_s = take_arr(&mut f_raw, "tok_emb.w.s")?.into_boxed_slice();
        let cand_emb_q = q_raw.remove("cand_emb.w")?;
        let cand_emb_s = take_arr(&mut f_raw, "cand_emb.w.s")?.into_boxed_slice();
        // The current Rust kernel is one explicit tensor profile.  Reject a
        // mismatched graph before any fixed-array conversion or slicing so a
        // wider experimental model fails closed instead of panicking or being
        // silently interpreted with the wrong layout.
        if tok_emb_q.len() != 8128 * 96
            || tok_emb_s.len() != 8128
            || cand_emb_q.len() != 8128 * 96
            || cand_emb_s.len() != 8128
        {
            return None;
        }

        let ctx_type_flat =
            take_dequant(&mut q_raw, &mut f_raw, "ctx_type_emb.w", "ctx_type_emb.w.s")?;
        let ctx_type_emb: [[f32; 96]; 4] =
            std::array::from_fn(|i| ctx_type_flat[i * 96..(i + 1) * 96].try_into().unwrap());

        let gru_ih_q = q_raw.remove("ctx_gru.w_ih_l0")?;
        let gru_ih_s: [f32; 288] = take_arr(&mut f_raw, "ctx_gru.w_ih_l0.s")?.try_into().ok()?;
        let gru_ih_b: [f32; 288] = take_arr(&mut f_raw, "ctx_gru.b_ih_l0")?.try_into().ok()?;
        let gru_hh_q = q_raw.remove("ctx_gru.w_hh_l0")?;
        let gru_hh_s: [f32; 288] = take_arr(&mut f_raw, "ctx_gru.w_hh_l0.s")?.try_into().ok()?;
        let gru_hh_b: [f32; 288] = take_arr(&mut f_raw, "ctx_gru.b_hh_l0")?.try_into().ok()?;
        let ctx_proj_q = q_raw.remove("ctx_proj.w")?;
        let ctx_proj_s: [f32; 96] = take_arr(&mut f_raw, "ctx_proj.w.s")?.try_into().ok()?;
        let ctx_proj_b: [f32; 96] = take_arr(&mut f_raw, "ctx_proj.b")?.try_into().ok()?;
        if ctx_proj_q.len() != 96 * 96 || ctx_proj_s.len() != 96 {
            return None;
        }

        // Build fused conv1 + skip LUT directly from int8 tensors (no intermediate f32 matrices).
        let key_emb_q = q_raw.remove("key_emb.w")?;
        let key_emb_s = take_arr(&mut f_raw, "key_emb.w.s")?;
        let conv1_q = q_raw.remove("conv1.conv.w")?;
        let conv1_s = take_arr(&mut f_raw, "conv1.conv.w.s")?;
        let conv1_b = take_arr(&mut f_raw, "conv1.conv.b")?;
        let conv1_skip_q = q_raw.remove("conv1.skip.w")?;
        let conv1_skip_s = take_arr(&mut f_raw, "conv1.skip.w.s")?;
        let conv1_skip_b = take_arr(&mut f_raw, "conv1.skip.b")?;
        let mut conv1_lut = vec![0f32; 3 * 128 * 128];
        for b_idx in 0..128 {
            let ks = key_emb_s[b_idx];
            let ke = &key_emb_q[b_idx * 64..(b_idx + 1) * 64];
            for o in 0..128 {
                let cs = conv1_s[o];
                let ss = conv1_skip_s[o];
                let mut s0 = conv1_b[o] + conv1_skip_b[o];
                let mut s1 = 0f32;
                let mut s2 = 0f32;
                for c in 0..64 {
                    let x = (ke[c] as i8) as f32 * ks;
                    let base = (o * 64 + c) * 3;
                    let w0 = (conv1_q[base] as i8) as f32 * cs
                        + (conv1_skip_q[o * 64 + c] as i8) as f32 * ss;
                    s0 += w0 * x;
                    s1 += ((conv1_q[base + 1] as i8) as f32 * cs) * x;
                    s2 += ((conv1_q[base + 2] as i8) as f32 * cs) * x;
                }
                conv1_lut[b_idx * 128 + o] = s0;
                conv1_lut[(128 + b_idx) * 128 + o] = s1;
                conv1_lut[(256 + b_idx) * 128 + o] = s2;
            }
        }
        let conv1_norm_w: [f32; 128] = take_arr(&mut f_raw, "conv1.norm.w")?.try_into().ok()?;
        let conv1_norm_b: [f32; 128] = take_arr(&mut f_raw, "conv1.norm.b")?.try_into().ok()?;

        let (conv2_w0, conv2_w1, conv2_w2) = repack_conv128_from_q(
            q_raw.remove("conv2.conv.w")?,
            &take_arr(&mut f_raw, "conv2.conv.w.s")?,
        )?;
        let conv2_b: [f32; 128] = take_arr(&mut f_raw, "conv2.conv.b")?.try_into().ok()?;
        let conv2_norm_w: [f32; 128] = take_arr(&mut f_raw, "conv2.norm.w")?.try_into().ok()?;
        let conv2_norm_b: [f32; 128] = take_arr(&mut f_raw, "conv2.norm.b")?.try_into().ok()?;

        let (conv3_w0, conv3_w1, conv3_w2) = repack_conv128_from_q(
            q_raw.remove("conv3.conv.w")?,
            &take_arr(&mut f_raw, "conv3.conv.w.s")?,
        )?;
        let conv3_b: [f32; 128] = take_arr(&mut f_raw, "conv3.conv.b")?.try_into().ok()?;
        let conv3_norm_w: [f32; 128] = take_arr(&mut f_raw, "conv3.norm.w")?.try_into().ok()?;
        let conv3_norm_b: [f32; 128] = take_arr(&mut f_raw, "conv3.norm.b")?.try_into().ok()?;

        let span_w = take_dequant(&mut q_raw, &mut f_raw, "span_to_cand.w", "span_to_cand.w.s")?;
        let mut span_w_k = Vec::with_capacity(96 * 128);
        let mut span_w_c = Vec::with_capacity(96 * 96);
        for row in span_w.as_chunks::<224>().0.iter() {
            span_w_k.extend_from_slice(&row[..128]);
            span_w_c.extend_from_slice(&row[128..224]);
        }
        let span_b: [f32; 96] = take_arr(&mut f_raw, "span_to_cand.b")?.try_into().ok()?;

        let edge1_w = take_dequant(&mut q_raw, &mut f_raw, "edge_res_fc1.w", "edge_res_fc1.w.s")?;
        let mut edge_fc1_w_q = Vec::with_capacity(64 * 96);
        let mut edge_fc1_w_f = [[0f32; 4]; 64];
        for (i, row) in edge1_w.as_chunks::<100>().0.iter().enumerate() {
            edge_fc1_w_q.extend_from_slice(&row[..96]);
            edge_fc1_w_f[i].copy_from_slice(&row[96..100]);
        }
        let edge_fc1_b: [f32; 64] = take_arr(&mut f_raw, "edge_res_fc1.b")?.try_into().ok()?;

        let edge2_w = take_dequant(&mut q_raw, &mut f_raw, "edge_res_fc2.w", "edge_res_fc2.w.s")?;
        let edge_fc2_w: [[f32; 64]; 2] =
            std::array::from_fn(|i| edge2_w[i * 64..(i + 1) * 64].try_into().unwrap());
        let edge_fc2_b: [f32; 2] = take_arr(&mut f_raw, "edge_res_fc2.b")?.try_into().ok()?;

        let qual_fc1_q = q_raw.remove("qual_fc1.w")?;
        let qual_fc1_s: [f32; 128] = take_arr(&mut f_raw, "qual_fc1.w.s")?.try_into().ok()?;
        let qual_fc1_b: [f32; 128] = take_arr(&mut f_raw, "qual_fc1.b")?.try_into().ok()?;
        let qual_ln1_w: [f32; 128] = take_arr(&mut f_raw, "qual_ln1.w")?.try_into().ok()?;
        let qual_ln1_b: [f32; 128] = take_arr(&mut f_raw, "qual_ln1.b")?.try_into().ok()?;
        let qual_fc2_q = q_raw.remove("qual_fc2.w")?;
        let qual_fc2_s: [f32; 64] = take_arr(&mut f_raw, "qual_fc2.w.s")?.try_into().ok()?;
        let qual_fc2_b: [f32; 64] = take_arr(&mut f_raw, "qual_fc2.b")?.try_into().ok()?;
        let qout_w = take_dequant(&mut q_raw, &mut f_raw, "qual_out.w", "qual_out.w.s")?;
        let qual_out_w: [[f32; 64]; 4] =
            std::array::from_fn(|i| qout_w[i * 64..(i + 1) * 64].try_into().unwrap());
        let qual_out_b: [f32; 4] = take_arr(&mut f_raw, "qual_out.b")?.try_into().ok()?;

        let net = Self {
            ids,
            tok_emb_q,
            tok_emb_s,
            cand_emb_q,
            cand_emb_s,
            ctx_type_emb,
            gru_ih_q,
            gru_ih_s,
            gru_ih_b,
            gru_hh_q,
            gru_hh_s,
            gru_hh_b,
            ctx_proj_q,
            ctx_proj_s,
            ctx_proj_b,
            conv1_lut: conv1_lut.into_boxed_slice(),
            conv1_norm_w,
            conv1_norm_b,
            conv2_w0,
            conv2_w1,
            conv2_w2,
            conv2_b,
            conv2_norm_w,
            conv2_norm_b,
            conv3_w0,
            conv3_w1,
            conv3_w2,
            conv3_b,
            conv3_norm_w,
            conv3_norm_b,
            span_w_k: span_w_k.into_boxed_slice(),
            span_w_c: span_w_c.into_boxed_slice(),
            span_b,
            edge_fc1_w_q: edge_fc1_w_q.into_boxed_slice(),
            edge_fc1_w_f,
            edge_fc1_b,
            edge_fc2_w,
            edge_fc2_b,
            qual_fc1_q,
            qual_fc1_s,
            qual_fc1_b,
            qual_ln1_w,
            qual_ln1_b,
            qual_fc2_q,
            qual_fc2_s,
            qual_fc2_b,
            qual_out_w,
            qual_out_b,
            avx2: has_avx2(),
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
                .as_chunks::<2>()
                .0
                .iter()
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
            let mut ks = KeyState::default();
            net.encode_keys_incremental(&mut ks, keys);
            let span_c = net.span_c_bias(&c);
            let q = net.span_q(&ks.conv3[pos - 1], &span_c);
            let f4: [f32; 4] = p.stat_features[5..9].try_into().ok()?;
            let res = net.edge_res_from_q(&q, &f4);
            for (l, &t) in std::iter::once(&cand[j]).chain(&p.neg_cand_ids).enumerate() {
                let v = net.score(&q, t) + if l == 0 { res[0] * 0.25 } else { 0. };
                if !v.is_finite()
                    || (v * 256.).round_ties_even() as i32
                        != u(golden["probe.edge_i32"], 4 * (9 * i + l)) as i32
                {
                    return None;
                }
            }
            let qual_c = net.qual_c_bias(&c);
            let kc = net.qual_kc(&ks.conv3[p.key_len - 1], &qual_c);
            let f16: [f32; 16] = p.stat_features.as_slice().try_into().ok()?;
            let y = net.quality_fast(&kc, cand, &f16);
            for (l, x) in y[..3].iter().enumerate() {
                let diff = x - f32::from_bits(u(golden["probe.qual_f32"], 4 * (3 * i + l)));
                if !diff.is_finite() || diff.abs() > 0.00005 {
                    return None;
                }
            }
        }
        Some(net)
    }

    #[inline(always)]
    pub fn id(&self, t: u16) -> usize {
        if (0x3400..=0x9fff).contains(&t) {
            self.ids[6 + (t as usize - 0x3400)] as usize
        } else if t <= 5 {
            self.ids[t as usize] as usize
        } else {
            3
        }
    }

    pub fn context(&self, ids: &[usize], kind: usize) -> [f32; 96] {
        let mut h = [0f32; 96];
        if kind != 0 && !ids.is_empty() {
            let mut x = [0f32; 96];
            let mut a = [0f32; 288];
            let mut b = [0f32; 288];
            for &i in ids {
                let s = self.tok_emb_s[i];
                let qrow = &self.tok_emb_q[i * 96..i * 96 + 96];
                for j in 0..96 {
                    x[j] = (qrow[j] as i8) as f32 * s;
                }
                for o in 0..288 {
                    a[o] = dot_i8_96(self.avx2, &x, &self.gru_ih_q[o * 96..o * 96 + 96])
                        * self.gru_ih_s[o]
                        + self.gru_ih_b[o];
                    b[o] = dot_i8_96(self.avx2, &h, &self.gru_hh_q[o * 96..o * 96 + 96])
                        * self.gru_hh_s[o]
                        + self.gru_hh_b[o];
                }
                for j in 0..96 {
                    let r = sigmoid(a[j] + b[j]);
                    let z = sigmoid(a[96 + j] + b[96 + j]);
                    h[j] = z * h[j] + (1. - z) * (a[192 + j] + r * b[192 + j]).tanh();
                }
            }
        }
        let tvec = &self.ctx_type_emb[kind];
        for j in 0..96 {
            h[j] += tvec[j];
        }
        let mut out = [0f32; 96];
        for o in 0..96 {
            out[o] = (dot_i8_96(self.avx2, &h, &self.ctx_proj_q[o * 96..o * 96 + 96])
                * self.ctx_proj_s[o]
                + self.ctx_proj_b[o])
                .tanh();
        }
        out
    }

    /// Incremental RightKeys(6) key encoder. Returns the count of prefix
    /// positions in `state.conv3` that remained bit-exact from the prior call.
    pub fn encode_keys_incremental(&self, state: &mut KeyState, raw: &[u8]) -> usize {
        let common = state
            .raw
            .iter()
            .zip(raw)
            .take_while(|(a, b)| a == b)
            .count();
        let n = raw.len().min(80);
        let total_len = (raw.len() + 6).min(80);
        let need1 = (n + 4).min(total_len);
        let need2 = (n + 2).min(total_len);
        let need3 = n;

        let keep1 = if state.raw.len() == raw.len() && common == raw.len() {
            state.conv1.len().min(need1)
        } else {
            common.saturating_sub(2).min(state.conv1.len()).min(need1)
        };
        let keep2 = if state.raw.len() == raw.len() && common == raw.len() {
            state.conv2.len().min(need2)
        } else {
            common.saturating_sub(4).min(state.conv2.len()).min(need2)
        };
        let keep3 = if state.raw.len() == raw.len() && common == raw.len() {
            state.conv3.len().min(need3)
        } else {
            common.saturating_sub(6).min(state.conv3.len()).min(need3)
        };

        state.conv1.resize(need1, [0f32; 128]);
        let byte_at =
            |idx: usize| -> usize { raw.get(idx).copied().unwrap_or(0).min(127) as usize };
        for (i, slot) in state.conv1.iter_mut().enumerate().skip(keep1) {
            let b0 = byte_at(i);
            let mut y = [0f32; 128];
            y.copy_from_slice(&self.conv1_lut[b0 * 128..(b0 + 1) * 128]);
            if i + 1 < total_len {
                let b1 = byte_at(i + 1);
                let l1 = &self.conv1_lut[(128 + b1) * 128..(128 + b1 + 1) * 128];
                for o in 0..128 {
                    y[o] += l1[o];
                }
            }
            if i + 2 < total_len {
                let b2 = byte_at(i + 2);
                let l2 = &self.conv1_lut[(256 + b2) * 128..(256 + b2 + 1) * 128];
                for o in 0..128 {
                    y[o] += l2[o];
                }
            }
            norm_gelu_128(self.avx2, &mut y, &self.conv1_norm_w, &self.conv1_norm_b);
            *slot = y;
        }

        state.conv2.resize(need2, [0f32; 128]);
        if keep2 < need2 {
            self.run_conv128_range(
                &state.conv1,
                &mut state.conv2,
                keep2,
                need2,
                total_len,
                &self.conv2_w0,
                &self.conv2_w1,
                &self.conv2_w2,
                &self.conv2_b,
                &self.conv2_norm_w,
                &self.conv2_norm_b,
            );
        }

        state.conv3.resize(need3, [0f32; 128]);
        if keep3 < need3 {
            self.run_conv128_range(
                &state.conv2,
                &mut state.conv3,
                keep3,
                need3,
                total_len,
                &self.conv3_w0,
                &self.conv3_w1,
                &self.conv3_w2,
                &self.conv3_b,
                &self.conv3_norm_w,
                &self.conv3_norm_b,
            );
        }

        state.raw.clear();
        state.raw.extend_from_slice(raw);
        keep3
    }

    #[allow(clippy::too_many_arguments)]
    fn run_conv128_range(
        &self,
        inp: &[[f32; 128]],
        out: &mut [[f32; 128]],
        start: usize,
        end: usize,
        total_len: usize,
        w0: &[f32],
        w1: &[f32],
        w2: &[f32],
        b: &[f32; 128],
        norm_w: &[f32; 128],
        norm_b: &[f32; 128],
    ) {
        let avx2 = self.avx2;
        // Loop output channel outer so weights stay in L1 cache across all positions.
        for o in 0..128 {
            let row0 = &w0[o * 128..o * 128 + 128];
            let row1 = &w1[o * 128..o * 128 + 128];
            let row2 = &w2[o * 128..o * 128 + 128];
            let bo = b[o];
            for i in start..end {
                let mut acc = bo + inp[i][o] + dot(avx2, row0, &inp[i]);
                if i + 1 < total_len {
                    acc += dot(avx2, row1, &inp[i + 1]);
                }
                if i + 2 < total_len {
                    acc += dot(avx2, row2, &inp[i + 2]);
                }
                out[i][o] = acc;
            }
        }
        for slot in &mut out[start..end] {
            norm_gelu_128(self.avx2, slot, norm_w, norm_b);
        }
    }

    pub fn span_c_bias(&self, c: &[f32; 96]) -> [f32; 96] {
        let mut out = [0f32; 96];
        for o in 0..96 {
            out[o] = self.span_b[o] + dot(self.avx2, &self.span_w_c[o * 96..o * 96 + 96], c);
        }
        out
    }

    pub fn span_q(&self, k: &[f32; 128], c_bias: &[f32; 96]) -> [f32; 96] {
        let mut out = [0f32; 96];
        for o in 0..96 {
            out[o] = c_bias[o] + dot(self.avx2, &self.span_w_k[o * 128..o * 128 + 128], k);
        }
        out
    }

    pub fn edge_res_from_q(&self, q: &[f32; 96], f: &[f32; 4]) -> [f32; 2] {
        let mut h = [0f32; 64];
        for o in 0..64 {
            let wf = &self.edge_fc1_w_f[o];
            let v = self.edge_fc1_b[o]
                + dot(self.avx2, &self.edge_fc1_w_q[o * 96..o * 96 + 96], q)
                + wf[0] * f[0]
                + wf[1] * f[1]
                + wf[2] * f[2]
                + wf[3] * f[3];
            h[o] = v.max(0.);
        }
        [
            self.edge_fc2_b[0] + dot(self.avx2, &self.edge_fc2_w[0], &h),
            self.edge_fc2_b[1] + dot(self.avx2, &self.edge_fc2_w[1], &h),
        ]
    }

    /// Precompute edge_res outputs for all 4 (exact, edit) combinations at `end`.
    /// Index = (exact as usize) | ((edit as usize) << 1).
    pub fn edge_res_all(&self, q: &[f32; 96], end: usize) -> [[f32; 2]; 4] {
        let mut base = [0f32; 64];
        for o in 0..64 {
            base[o] =
                self.edge_fc1_b[o] + dot(self.avx2, &self.edge_fc1_w_q[o * 96..o * 96 + 96], q);
        }
        let inv_end = 1.0 / end as f32;
        let feats: [[f32; 4]; 4] = [
            [0., 1., 0., 0.],       // exact=0, edit=0
            [1., 0., 0., 0.],       // exact=1, edit=0
            [0., 0., inv_end, 0.],  // exact=0, edit=1
            [1., -1., inv_end, 0.], // exact=1, edit=1
        ];
        let mut out = [[0f32; 2]; 4];
        let mut h = [0f32; 64];
        for (idx, f) in feats.iter().enumerate() {
            for o in 0..64 {
                let wf = &self.edge_fc1_w_f[o];
                h[o] = (base[o] + wf[0] * f[0] + wf[1] * f[1] + wf[2] * f[2]).max(0.);
            }
            out[idx] = [
                self.edge_fc2_b[0] + dot(self.avx2, &self.edge_fc2_w[0], &h),
                self.edge_fc2_b[1] + dot(self.avx2, &self.edge_fc2_w[1], &h),
            ];
        }
        out
    }

    /// Largest candidate logit over the whole vocabulary, used as the
    /// per-position normalizer of the learned ranking term.  Computed once
    /// per key position in `prepare`, so the fast column path and the scalar
    /// path read the same stored value.
    ///
    /// The query is quantized to i8 once and every row dot product is an
    /// exact i32, so the AVX2 and scalar kernels agree bit for bit.  The
    /// normalizer is only an offset shared by every character at the
    /// position; its quantization error (~1e-3 nat) never reorders
    /// hypotheses that place characters at the same positions.
    pub fn max_logit(&self, q: &[f32; 96]) -> f32 {
        let amax = q.iter().fold(0f32, |m, v| m.max(v.abs()));
        if !(amax.is_finite() && amax > 0.) {
            return (0..self.cand_emb_s.len())
                .map(|i| self.score(q, i))
                .fold(f32::NEG_INFINITY, f32::max);
        }
        let inv = 127. / amax;
        let mut qi = [0i8; 96];
        for (d, &v) in qi.iter_mut().zip(q) {
            *d = (v * inv).round_ties_even().clamp(-127., 127.) as i8;
        }
        let mut best = f32::NEG_INFINITY;
        for (i, &s) in self.cand_emb_s.iter().enumerate() {
            let acc = idot_i8_96(self.avx2, &qi, &self.cand_emb_q[i * 96..i * 96 + 96]);
            best = best.max(acc as f32 * s);
        }
        best * (amax / 127.) * INV_SQRT_96
    }

    #[inline(always)]
    pub fn score(&self, q: &[f32; 96], i: usize) -> f32 {
        // Keep only the quantized embedding and its per-row scale.  The old
        // loader materialized a second scaled table solely for this multiply,
        // adding ~3 MiB to every resident Network.  Scaling is one scalar per
        // candidate and is lost in the noise beside the 96-wide dot product.
        dot_i8_96(self.avx2, q, &self.cand_emb_q[i * 96..i * 96 + 96])
            * self.cand_emb_s[i]
            * INV_SQRT_96
    }

    pub fn qual_c_bias(&self, c: &[f32; 96]) -> [f32; 128] {
        let mut out = [0f32; 128];
        for o in 0..128 {
            let row = &self.qual_fc1_q[o * 336 + 128..o * 336 + 224];
            out[o] = self.qual_fc1_b[o] + dot_i8_96(self.avx2, c, row) * self.qual_fc1_s[o];
        }
        out
    }

    pub fn qual_kc(&self, k: &[f32; 128], c_bias: &[f32; 128]) -> [f32; 128] {
        let mut out = [0f32; 128];
        for o in 0..128 {
            let row = &self.qual_fc1_q[o * 336..o * 336 + 128];
            out[o] = c_bias[o] + dot_i8(self.avx2, k, row) * self.qual_fc1_s[o];
        }
        out
    }

    pub fn quality_fast(&self, kc: &[f32; 128], ids: &[usize], f: &[f32; 16]) -> [f32; 4] {
        let mut avg = [0f32; 96];
        if !ids.is_empty() {
            let inv = 1.0 / ids.len() as f32;
            for &i in ids {
                let s = self.cand_emb_s[i] * inv;
                let qrow = &self.cand_emb_q[i * 96..i * 96 + 96];
                for j in 0..96 {
                    avg[j] += (qrow[j] as i8) as f32 * s;
                }
            }
        }
        let mut x = *kc;
        for o in 0..128 {
            let base = o * 336;
            let s = self.qual_fc1_s[o];
            let avg_dot = dot_i8_96(self.avx2, &avg, &self.qual_fc1_q[base + 224..base + 320]);
            let f_dot = dot_i8(self.avx2, f, &self.qual_fc1_q[base + 320..base + 336]);
            x[o] += (avg_dot + f_dot) * s;
        }
        norm_gelu_128(self.avx2, &mut x, &self.qual_ln1_w, &self.qual_ln1_b);
        let mut y = self.qual_fc2_b;
        for o in 0..64 {
            y[o] += dot_i8(self.avx2, &x, &self.qual_fc2_q[o * 128..o * 128 + 128])
                * self.qual_fc2_s[o];
        }
        gelu_slice(self.avx2, &mut y);
        std::array::from_fn(|o| self.qual_out_b[o] + dot(self.avx2, &self.qual_out_w[o], &y))
    }
}

#[cfg(test)]
mod kernel_tests {
    #[test]
    fn integer_dot_kernels_agree() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..4000 {
            let mut q = [0i8; 96];
            let mut row = [0u8; 96];
            for j in 0..96 {
                q[j] = ((next() % 255) as i32 - 127) as i8;
                row[j] = next() as u8;
            }
            let scalar = super::idot_i8_96(false, &q, &row);
            let fast = super::idot_i8_96(super::has_avx2(), &q, &row);
            assert_eq!(scalar, fast);
        }
    }
}
