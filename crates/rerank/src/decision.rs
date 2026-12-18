//! Pure-Rust Set-Transformer decision head used by the experimental zero-settle engine.

use crate::lm::math::{HALF_BLOCK, ROW_BLOCK, dot_block, row_blocks};
use std::collections::HashMap;

use crate::lm::ModelError;

pub const INPUT_DIM: usize = 23;
pub const INPUT_DIM_V2: usize = 34;

#[derive(Clone, Copy, Debug, Default)]
pub struct ChannelMeta {
    pub wlen: usize,
    pub exact: bool,
    pub sentence: bool,
    pub edits: usize,
    pub freq: u64,
    pub correction: bool,
    pub completion: bool,
    pub key_len: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct MondrianThresholds {
    pub ctx_short: f32,
    pub ctx_long: f32,
    pub empty_short: f32,
    pub empty_long: f32,
}

impl MondrianThresholds {
    pub fn uniform(threshold: f32) -> Self {
        Self {
            ctx_short: threshold,
            ctx_long: threshold,
            empty_short: threshold,
            empty_long: threshold,
        }
    }

    pub fn for_candidate(&self, has_ctx: bool, char_len: usize) -> f32 {
        match (has_ctx, char_len <= 3) {
            (true, true) => self.ctx_short,
            (true, false) => self.ctx_long,
            (false, true) => self.empty_short,
            (false, false) => self.empty_long,
        }
    }
}

/// Width of every residual row. The exported head is a fixed geometry, so the loader checks it.
const HEAD_DIM: usize = 64;
const ATTENTION_HEADS: usize = 4;
const FEED_FORWARD_DIM: usize = 2 * HEAD_DIM;

#[derive(Clone, Copy, Debug, Default)]
pub struct DecisionCandidate {
    pub lp: f32,
    pub fused: f32,
    pub score: f32,
    pub channel: f32,
    pub personal: f32,
    pub edited: bool,
    pub composed: bool,
    pub charwise: bool,
    pub trusted: bool,
    pub lexical_evidence: bool,
    pub len: usize,
    pub meta: ChannelMeta,
}

fn engine_term(c: &DecisionCandidate) -> f32 {
    c.score + c.channel - c.personal
}

/// Fold overflow and NaN back into the finite `f32` range.
///
/// Every feature and every head output goes through this: a candidate with an infinite score or
/// a `NaN` from `∞ - ∞` must not be able to poison the ranking, and `f32::MAX` itself has to
/// survive as a value the head can process.
fn finite(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(-f32::MAX, f32::MAX)
    }
}

pub fn feature_matrix(candidates: &[DecisionCandidate], context: &str) -> Vec<[f32; INPUT_DIM]> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let length = |c: &DecisionCandidate| c.len.max(1) as f32;
    // `lp * len` can overflow to `∞`, and `∞ - ∞` is `NaN`; keeping the product finite is what
    // makes every derived feature finite as well.
    let total = |c: &DecisionCandidate| finite(c.lp * length(c));
    let fused = |c: &DecisionCandidate| finite(c.fused);

    // One pass for the maxima and for the margin between the two best fused scores. The margin
    // used to come from a full sort, which allocated a copy and cost O(K log K) for two values.
    let mut max_lp = f32::NEG_INFINITY;
    let mut max_total = f32::NEG_INFINITY;
    let mut max_fused = f32::NEG_INFINITY;
    let mut best = f32::NEG_INFINITY;
    let mut second = f32::NEG_INFINITY;
    for c in candidates {
        max_lp = max_lp.max(finite(c.lp));
        max_total = max_total.max(total(c));
        let value = fused(c);
        if value > best {
            second = best;
            best = value;
        } else if value > second {
            second = value;
        }
        max_fused = max_fused.max(value);
    }
    let gap = if candidates.len() > 1 {
        finite(best - second)
    } else {
        0.0
    };

    // Exponentiate against the maxima so the sums cannot overflow, and accumulate in `f64`. The
    // passes are O(K) and allocate nothing: the window is at most a few hundred candidates, while
    // the old version copied four vectors and sorted one of them.
    let mut total_sum = 0.0f64;
    for c in candidates {
        total_sum += (f64::from(total(c)) - f64::from(max_total)).exp();
    }
    let mut entropy = 0.0f32;
    for c in candidates {
        let probability = ((f64::from(total(c)) - f64::from(max_total)).exp() / total_sum) as f32;
        entropy += probability * probability.max(1e-30).ln();
    }
    let entropy = -entropy;
    let mut fused_sum = 0.0f64;
    for c in candidates {
        fused_sum += (f64::from(fused(c)) - f64::from(max_fused)).exp();
    }

    let has_ctx = if context.is_empty() { 0.0 } else { 1.0 };
    let ctx_norm = (context.chars().count().min(64) as f32) / 64.0;
    let first_total = total(&candidates[0]);
    let first_fused = fused(&candidates[0]);
    let e0 = engine_term(&candidates[0]);
    candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let total = total(c);
            let fused = fused(c);
            let eng = c.score + c.channel - c.personal;
            [
                finite(c.lp.clamp(-20.0, 5.0) / 5.0),
                finite(total / 20.0),
                finite((c.lp - max_lp) / 5.0),
                finite((total - max_total) / 10.0),
                finite((total - first_total) / 10.0),
                finite(fused / 20.0),
                finite((fused - max_fused) / 10.0),
                finite((fused - first_fused) / 10.0),
                finite(gap / 10.0),
                finite(entropy / 4.0),
                ((f64::from(fused) - f64::from(max_fused)).exp() / fused_sum) as f32,
                finite(eng * 0.05),
                finite((eng - e0) * 0.05),
                finite(c.channel / 5.0),
                c.edited as u8 as f32,
                c.composed as u8 as f32,
                c.charwise as u8 as f32,
                c.trusted as u8 as f32,
                c.lexical_evidence as u8 as f32,
                (i == 0) as u8 as f32,
                (c.len.min(20) as f32) / 10.0,
                has_ctx,
                ctx_norm,
            ]
        })
        .collect()
}

pub fn feature_matrix_v2(
    candidates: &[DecisionCandidate],
    context: &str,
) -> Vec<[f32; INPUT_DIM_V2]> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let base = feature_matrix(candidates, context);
    let n = candidates.len().max(1) as f32;
    let log_freqs: Vec<f32> = candidates
        .iter()
        .map(|c| (c.meta.freq as f32 + 1.0).ln())
        .collect();
    let max_lf = log_freqs.iter().copied().fold(0.0f32, f32::max);
    candidates
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut row = [0.0f32; INPUT_DIM_V2];
            row[..INPUT_DIM].copy_from_slice(&base[i]);
            let len_f = c.len.max(1) as f32;
            let wlen_f = c.meta.wlen.max(1) as f32;
            row[23] = (c.meta.wlen.min(10) as f32) / 5.0;
            row[24] = (len_f / wlen_f).min(6.0) / 4.0;
            row[25] = c.meta.exact as u8 as f32;
            row[26] = c.meta.sentence as u8 as f32;
            row[27] = (c.meta.edits.min(4) as f32) / 2.0;
            row[28] = log_freqs[i] / 15.0;
            row[29] = c.meta.correction as u8 as f32;
            row[30] = c.meta.completion as u8 as f32;
            row[31] = ((c.meta.key_len as f32) / len_f).clamp(0.0, 6.0) / 4.0;
            row[32] = (log_freqs[i] - max_lf) / 10.0;
            row[33] = i as f32 / n;
            row
        })
        .collect()
}

/// Lightweight discrete MMR/DPP diversity on ranks 3..9 (strictly preserves top-3!).
pub fn diversify_tail(
    order: &mut [usize],
    score_of: &HashMap<usize, f32>,
    texts: &[&str],
    lambda: f32,
) {
    if lambda <= 0.0 || order.len() <= 4 {
        return;
    }
    let protect = 3usize.min(order.len());
    let target_end = 9usize.min(order.len());
    let pool_end = 24usize.min(order.len());
    let sim = |a: &str, b: &str| -> f32 {
        let mut ac = a.chars();
        let mut bc = b.chars();
        let mut shared = 0usize;
        let mut first_eq = 0.0f32;
        let mut idx = 0usize;
        loop {
            match (ac.next(), bc.next()) {
                (Some(x), Some(y)) if x == y => {
                    if idx == 0 {
                        first_eq = 1.0;
                    }
                    shared += 1;
                    idx += 1;
                }
                _ => break,
            }
        }
        let max_len = a.chars().count().max(b.chars().count()).max(1) as f32;
        0.6 * (shared as f32 / max_len) + 0.4 * first_eq
    };
    for slot in protect..target_end {
        let mut best_pos = slot;
        let mut best_obj = f32::NEG_INFINITY;
        for cand_pos in slot..pool_end {
            let idx = order[cand_pos];
            let base = score_of.get(&idx).copied().unwrap_or(0.0);
            let max_sim = order[..slot]
                .iter()
                .map(|&prev| sim(texts[idx], texts[prev]))
                .fold(0.0f32, f32::max);
            let obj = base - lambda * max_sim;
            if obj > best_obj {
                best_obj = obj;
                best_pos = cand_pos;
            }
        }
        if best_pos != slot {
            let chosen = order[best_pos];
            order[slot..=best_pos].rotate_right(1);
            order[slot] = chosen;
        }
    }
}

#[derive(Clone)]
struct Dense {
    weight: Vec<f32>,
    bias: Vec<f32>,
    rows: usize,
    cols: usize,
}

impl Dense {
    fn apply(&self, input: &[f32], out: &mut [f32]) {
        debug_assert_eq!(input.len(), self.cols);
        debug_assert_eq!(out.len(), self.rows);
        for (row, out) in out.iter_mut().enumerate() {
            let start = row * self.cols;
            let weights = &self.weight[start..start + self.cols];
            let mut total = 0.0f64;
            for (&weight, &value) in weights.iter().zip(input) {
                total += f64::from(weight) * f64::from(value);
            }
            *out = finite(total as f32 + self.bias[row]);
        }
    }
    fn apply_batch(&self, input: &[f32], rows: usize, out: &mut [f32], transposed: &mut Vec<f32>) {
        let blocks = row_blocks(rows);
        let blocked: usize = blocks.clone().map(|(_, size)| size).sum();
        transposed.clear();
        transposed.resize(blocked * self.cols, 0.0);
        for (start, size) in blocks.clone() {
            let target = &mut transposed[start * self.cols..(start + size) * self.cols];
            for row in 0..size {
                let source = &input[(start + row) * self.cols..(start + row + 1) * self.cols];
                for (input_index, &value) in source.iter().enumerate() {
                    target[input_index * size + row] = value;
                }
            }
        }
        for index in 0..self.rows {
            let weights = &self.weight[index * self.cols..(index + 1) * self.cols];
            for (start, size) in blocks.clone() {
                let block = &transposed[start * self.cols..(start + size) * self.cols];
                let mut dots = [0.0f32; ROW_BLOCK];
                match size {
                    ROW_BLOCK => dots = dot_block::<ROW_BLOCK>(block, weights),
                    _ => {
                        dots[..HALF_BLOCK].copy_from_slice(&dot_block::<HALF_BLOCK>(block, weights))
                    }
                }
                for (row, value) in dots[..size].iter().enumerate() {
                    out[(start + row) * self.rows + index] = finite(*value + self.bias[index]);
                }
            }
        }
        for row in blocked..rows {
            let source = &input[row * self.cols..(row + 1) * self.cols];
            let target = &mut out[row * self.rows..(row + 1) * self.rows];
            self.apply(source, target);
        }
    }
}

#[derive(Clone)]
struct LayerNorm {
    weight: Vec<f32>,
    bias: Vec<f32>,
}

impl LayerNorm {
    fn apply(&self, input: &[f32], out: &mut [f32]) {
        debug_assert_eq!(out.len(), input.len());
        debug_assert_eq!(self.weight.len(), input.len());
        debug_assert_eq!(self.bias.len(), input.len());
        let count = input.len() as f64;
        let mean = input.iter().map(|&x| f64::from(x)).sum::<f64>() / count;
        let variance = input
            .iter()
            .map(|&x| {
                let centred = f64::from(x) - mean;
                centred * centred
            })
            .sum::<f64>()
            / count;
        let inverse = 1.0 / (variance + 1e-5).sqrt();
        for ((out, &x), (&w, &b)) in out
            .iter_mut()
            .zip(input)
            .zip(self.weight.iter().zip(&self.bias))
        {
            let normalised = ((f64::from(x) - mean) * inverse) as f32;
            *out = finite(normalised * w + b);
        }
    }
}

#[derive(Clone)]
struct EncoderLayer {
    norm1: LayerNorm,
    norm2: LayerNorm,
    in_proj: Dense,
    out_proj: Dense,
    linear1: Dense,
    linear2: Dense,
}

#[derive(Clone)]
pub struct DecisionHead {
    /// Row width and feed-forward width; the loader pins both to the exported geometry, while the
    /// tests build narrower heads so a window sweep does not cost a full model's arithmetic.
    dim: usize,
    feed_forward: usize,
    in_proj: Dense,
    in_norm: LayerNorm,
    layers: Vec<EncoderLayer>,
    out_norm: LayerNorm,
    rank_head: Dense,
    veto_head: Dense,
}

/// Buffers reused across layers and across calls to one head.
///
/// The old implementation allocated every intermediate once per layer, and the attention row
/// buffer was a fixed `[f32; 96]`, which panicked for a window deeper than 96 candidates.
#[derive(Default)]
struct HeadScratch {
    hidden: Vec<f32>,
    normalized: Vec<f32>,
    qkv: Vec<f32>,
    attended: Vec<f32>,
    projected: Vec<f32>,
    feed_forward: Vec<f32>,
    back: Vec<f32>,
    logits: Vec<f32>,
    transposed: Vec<f32>,
}

struct TensorInfo {
    dtype: String,
    shape: Vec<usize>,
    begin: usize,
    end: usize,
}

fn f16(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0f32 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let frac = (bits & 0x3ff) as f32;
    if exp == 0 {
        sign * frac * 2f32.powi(-24)
    } else if exp == 31 {
        if frac == 0.0 {
            sign * f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15)
    }
}

fn tensor_f32(
    name: &str,
    bytes: &[u8],
    tensors: &HashMap<String, TensorInfo>,
    data_base: usize,
) -> Result<Vec<f32>, ModelError> {
    let info = tensors
        .get(name)
        .ok_or_else(|| ModelError::Header(format!("{name}: missing")))?;
    let width = match info.dtype.as_str() {
        "F16" => 2,
        "F32" => 4,
        "I8" => 1,
        other => return Err(ModelError::Header(format!("{name}: dtype {other}"))),
    };
    let count = info
        .shape
        .iter()
        .try_fold(1usize, |total, &dimension| total.checked_mul(dimension))
        .ok_or_else(|| ModelError::Header(format!("{name}: shape overflows")))?;
    let start = data_base
        .checked_add(info.begin)
        .ok_or_else(|| ModelError::Header(format!("{name}: offset overflows")))?;
    let end = data_base
        .checked_add(info.end)
        .ok_or_else(|| ModelError::Header(format!("{name}: offset overflows")))?;
    let raw = bytes
        .get(start..end)
        .ok_or_else(|| ModelError::Header(format!("{name}: outside the file")))?;
    let expected = count
        .checked_mul(width)
        .ok_or_else(|| ModelError::Header(format!("{name}: shape overflows")))?;
    if raw.len() != expected {
        return Err(ModelError::Header(format!(
            "{name}: {} bytes for a {count}-value {} tensor",
            raw.len(),
            info.dtype
        )));
    }
    let values: Vec<f32> = match info.dtype.as_str() {
        "F16" => (0..count)
            .map(|i| f16(u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]])))
            .collect(),
        "F32" => (0..count)
            .map(|i| f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap()))
            .collect(),
        _ => raw[..count].iter().map(|&v| (v as i8) as f32).collect(),
    };
    if values.iter().any(|value| !value.is_finite()) {
        return Err(ModelError::Header(format!("{name}: non-finite weight")));
    }
    Ok(values)
}

fn shape2(name: &str, info: &TensorInfo) -> Result<(usize, usize), ModelError> {
    let rows = *info
        .shape
        .first()
        .ok_or_else(|| ModelError::Header(format!("{name}: no shape")))?;
    let cols = info.shape.get(1).copied().unwrap_or(1);
    if rows == 0 || cols == 0 {
        return Err(ModelError::Header(format!("{name}: empty shape")));
    }
    Ok((rows, cols))
}

fn dense_parts(
    weight_name: &str,
    bias_name: &str,
    bytes: &[u8],
    tensors: &HashMap<String, TensorInfo>,
    data_base: usize,
) -> Result<Dense, ModelError> {
    let int8 = format!("{weight_name}.int8");
    let (weight, rows, cols) = if let Some(info) = tensors.get(&int8) {
        let (rows, cols) = shape2(&int8, info)?;
        let mut weight = tensor_f32(&int8, bytes, tensors, data_base)?;
        let scales = tensor_f32(&format!("{weight_name}.scale"), bytes, tensors, data_base)?;
        if scales.len() != rows {
            return Err(ModelError::Header(format!(
                "{int8}: {} scales for {rows} rows",
                scales.len()
            )));
        }
        for row in 0..rows {
            for col in 0..cols {
                weight[row * cols + col] *= scales[row];
            }
        }
        if weight.iter().any(|value| !value.is_finite()) {
            return Err(ModelError::Header(format!("{int8}: scale overflow")));
        }
        (weight, rows, cols)
    } else if let Some(info) = tensors.get(weight_name) {
        let (rows, cols) = shape2(weight_name, info)?;
        (
            tensor_f32(weight_name, bytes, tensors, data_base)?,
            rows,
            cols,
        )
    } else {
        return Err(ModelError::Header(format!("{weight_name}: missing")));
    };
    let bias = tensor_f32(bias_name, bytes, tensors, data_base)?;
    Ok(Dense {
        weight,
        bias,
        rows,
        cols,
    })
}

fn dense(
    name: &str,
    bytes: &[u8],
    tensors: &HashMap<String, TensorInfo>,
    data_base: usize,
) -> Result<Dense, ModelError> {
    dense_parts(
        &format!("{name}.weight"),
        &format!("{name}.bias"),
        bytes,
        tensors,
        data_base,
    )
}

fn norm(
    name: &str,
    bytes: &[u8],
    tensors: &HashMap<String, TensorInfo>,
    data_base: usize,
) -> Result<LayerNorm, ModelError> {
    Ok(LayerNorm {
        weight: tensor_f32(&format!("{name}.weight"), bytes, tensors, data_base)?,
        bias: tensor_f32(&format!("{name}.bias"), bytes, tensors, data_base)?,
    })
}

/// Finite logits make this safe even for extreme candidates: `f32::MAX - f32::MAX` is zero and
/// the opposite extreme underflows to `-∞`, whose exponential is zero, never `NaN`.
fn softmax(values: &mut [f32]) {
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.0f32;
    for value in values.iter_mut() {
        *value = (*value - max).exp();
        sum += *value;
    }
    if sum > 0.0 && sum.is_finite() {
        for value in values {
            *value /= sum;
        }
    }
}

fn erf(x: f32) -> f32 {
    // Abramowitz-Stegun 7.1.26; max error about 1.5e-7.
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0
        - (((((1.061_405_4 * t - 1.453_152_1) * t) + 1.421_413_8) * t - 0.284_496_72) * t
            + 0.254_829_6)
            * t
            * (-x * x).exp();
    sign * y
}

fn gelu(x: f32) -> f32 {
    finite(0.5 * x * (1.0 + erf(x / std::f32::consts::SQRT_2)))
}

/// Geometry the exported head must have: every layer is the same width, and the loader checks
/// these shapes so a malformed file cannot reach the indexing in [`DecisionHead::score`].
fn expect_dense(name: &str, dense: &Dense, rows: usize, cols: usize) -> Result<(), ModelError> {
    if dense.rows != rows
        || dense.cols != cols
        || dense.weight.len() != rows * cols
        || dense.bias.len() != rows
    {
        return Err(ModelError::Header(format!(
            "{name}: {}x{} weights and {} biases, wanted {rows}x{cols} and {rows}",
            dense.weight.len(),
            dense.cols,
            dense.bias.len()
        )));
    }
    Ok(())
}

fn expect_norm(name: &str, norm: &LayerNorm, width: usize) -> Result<(), ModelError> {
    if norm.weight.len() != width || norm.bias.len() != width {
        return Err(ModelError::Header(format!(
            "{name}: {} weight and {} bias values, wanted {width}",
            norm.weight.len(),
            norm.bias.len()
        )));
    }
    Ok(())
}

/// Scalar attention loop, kept as the fallback and as the AVX2 target body.
#[inline(always)]
fn attn_head_loop(
    qkv: &[f32],
    k: usize,
    dim: usize,
    heads: usize,
    attn_out: &mut [f32],
    weights: &mut [f32],
) {
    let head_width = dim / heads;
    let stride = 3 * dim;
    let scale = 1.0 / (head_width as f32).sqrt();
    for head in 0..heads {
        let q_off = head * head_width;
        let k_off = dim + q_off;
        let v_off = 2 * dim + q_off;
        for row in 0..k {
            let query = &qkv[row * stride + q_off..row * stride + q_off + head_width];
            for other in 0..k {
                let key = &qkv[other * stride + k_off..other * stride + k_off + head_width];
                let mut sum = 0.0f32;
                for at in 0..head_width {
                    sum += query[at] * key[at];
                }
                weights[other] = finite(sum * scale);
            }
            softmax(&mut weights[..k]);
            let dst = &mut attn_out[row * dim + q_off..row * dim + q_off + head_width];
            for other in 0..k {
                let weight = weights[other];
                let value = &qkv[other * stride + v_off..other * stride + v_off + head_width];
                for at in 0..head_width {
                    dst[at] += weight * value[at];
                }
            }
        }
    }
}

#[allow(unsafe_code)]
fn attn_heads(
    qkv: &[f32],
    k: usize,
    dim: usize,
    heads: usize,
    attn_out: &mut [f32],
    weights: &mut [f32],
) {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        fn avx2(
            qkv: &[f32],
            k: usize,
            dim: usize,
            heads: usize,
            attn_out: &mut [f32],
            weights: &mut [f32],
        ) {
            attn_head_loop(qkv, k, dim, heads, attn_out, weights);
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support checked above.
            return unsafe { avx2(qkv, k, dim, heads, attn_out, weights) };
        }
    }
    attn_head_loop(qkv, k, dim, heads, attn_out, weights);
}

impl DecisionHead {
    /// Reads `path` and parses the decision head safetensors in one call.
    pub fn load_file(path: &std::path::Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        Self::load(&bytes).map_err(|error| format!("{}: {error}", path.display()))
    }

    pub fn load(bytes: &[u8]) -> Result<Self, ModelError> {
        if bytes.len() < 8 {
            return Err(ModelError::Header("short safetensors".into()));
        }
        let header_len = usize::try_from(u64::from_le_bytes(bytes[..8].try_into().unwrap()))
            .map_err(|_| ModelError::Header("short safetensors".into()))?;
        let header_end = header_len
            .checked_add(8)
            .ok_or_else(|| ModelError::Header("short header".into()))?;
        let header_bytes = bytes
            .get(8..header_end)
            .ok_or_else(|| ModelError::Header("short header".into()))?;
        let header: serde_json::Value =
            serde_json::from_slice(header_bytes).map_err(|e| ModelError::Header(e.to_string()))?;
        let mut tensors = HashMap::new();
        if let Some(obj) = header.as_object() {
            for (name, value) in obj {
                if name == "__metadata__" {
                    continue;
                }
                let offsets = value["data_offsets"]
                    .as_array()
                    .ok_or_else(|| ModelError::Header(format!("{name}: offsets")))?;
                if offsets.len() != 2 {
                    return Err(ModelError::Header(format!("{name}: offsets")));
                }
                let offset = |index: usize| {
                    offsets[index]
                        .as_u64()
                        .map(|value| value as usize)
                        .ok_or_else(|| ModelError::Header(format!("{name}: offsets")))
                };
                let (begin, end) = (offset(0)?, offset(1)?);
                if begin > end {
                    return Err(ModelError::Header(format!("{name}: reversed offsets")));
                }
                let shape = match value["shape"].as_array() {
                    Some(shape) => shape
                        .iter()
                        .map(|dimension| {
                            dimension
                                .as_u64()
                                .map(|value| value as usize)
                                .ok_or_else(|| ModelError::Header(format!("{name}: shape")))
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                    None => return Err(ModelError::Header(format!("{name}: shape"))),
                };
                tensors.insert(
                    name.clone(),
                    TensorInfo {
                        dtype: value["dtype"].as_str().unwrap_or("").to_string(),
                        shape,
                        begin,
                        end,
                    },
                );
            }
        }
        let base = header_end;
        let in_proj = dense("in_proj", bytes, &tensors, base)?;
        if in_proj.cols != INPUT_DIM && in_proj.cols != INPUT_DIM_V2 {
            return Err(ModelError::Header(format!(
                "in_proj: {} columns, wanted {INPUT_DIM} or {INPUT_DIM_V2}",
                in_proj.cols
            )));
        }
        expect_dense("in_proj", &in_proj, HEAD_DIM, in_proj.cols)?;
        let in_norm = norm("in_norm", bytes, &tensors, base)?;
        expect_norm("in_norm", &in_norm, HEAD_DIM)?;
        let mut layers = Vec::new();
        for index in 0..2 {
            let p = format!("encoder.layers.{index}");
            let layer = EncoderLayer {
                norm1: norm(&format!("{p}.norm1"), bytes, &tensors, base)?,
                norm2: norm(&format!("{p}.norm2"), bytes, &tensors, base)?,
                in_proj: dense_parts(
                    &format!("{p}.self_attn.in_proj_weight"),
                    &format!("{p}.self_attn.in_proj_bias"),
                    bytes,
                    &tensors,
                    base,
                )?,
                out_proj: dense(&format!("{p}.self_attn.out_proj"), bytes, &tensors, base)?,
                linear1: dense(&format!("{p}.linear1"), bytes, &tensors, base)?,
                linear2: dense(&format!("{p}.linear2"), bytes, &tensors, base)?,
            };
            expect_norm(&format!("{p}.norm1"), &layer.norm1, HEAD_DIM)?;
            expect_norm(&format!("{p}.norm2"), &layer.norm2, HEAD_DIM)?;
            expect_dense(
                &format!("{p}.self_attn.in_proj"),
                &layer.in_proj,
                3 * HEAD_DIM,
                HEAD_DIM,
            )?;
            expect_dense(
                &format!("{p}.self_attn.out_proj"),
                &layer.out_proj,
                HEAD_DIM,
                HEAD_DIM,
            )?;
            expect_dense(
                &format!("{p}.linear1"),
                &layer.linear1,
                FEED_FORWARD_DIM,
                HEAD_DIM,
            )?;
            expect_dense(
                &format!("{p}.linear2"),
                &layer.linear2,
                HEAD_DIM,
                FEED_FORWARD_DIM,
            )?;
            layers.push(layer);
        }
        let out_norm = norm("out_norm", bytes, &tensors, base)?;
        expect_norm("out_norm", &out_norm, HEAD_DIM)?;
        let rank_head = dense("rank_head", bytes, &tensors, base)?;
        expect_dense("rank_head", &rank_head, 1, HEAD_DIM)?;
        let veto_head = dense("veto_head", bytes, &tensors, base)?;
        expect_dense("veto_head", &veto_head, 1, HEAD_DIM)?;
        Ok(Self {
            dim: HEAD_DIM,
            feed_forward: FEED_FORWARD_DIM,
            in_proj,
            in_norm,
            layers,
            out_norm,
            rank_head,
            veto_head,
        })
    }

    pub fn input_dim(&self) -> usize {
        self.in_proj.cols
    }

    pub fn score_candidates(
        &self,
        candidates: &[DecisionCandidate],
        context: &str,
    ) -> (Vec<f32>, Vec<f32>) {
        if self.in_proj.cols == INPUT_DIM_V2 {
            let feats = feature_matrix_v2(candidates, context);
            let rows: Vec<&[f32]> = feats.iter().map(|r| r.as_slice()).collect();
            self.score_rows(&rows)
        } else {
            let feats = feature_matrix(candidates, context);
            self.score(&feats)
        }
    }

    /// Rank deltas and removal probabilities, one row per feature row.
    ///
    /// An empty window returns empty vectors; no window size can panic, because every workspace
    /// grows with the window instead of living in a fixed-size array.
    pub fn score(&self, features: &[[f32; INPUT_DIM]]) -> (Vec<f32>, Vec<f32>) {
        let rows: Vec<&[f32]> = features.iter().map(|row| row.as_slice()).collect();
        self.score_rows(&rows)
    }

    fn score_rows(&self, features: &[&[f32]]) -> (Vec<f32>, Vec<f32>) {
        let mut scratch = HeadScratch::default();
        self.score_into(features, &mut scratch)
    }

    fn score_into(&self, features: &[&[f32]], scratch: &mut HeadScratch) -> (Vec<f32>, Vec<f32>) {
        let rows = features.len();
        if rows == 0 {
            return (Vec::new(), Vec::new());
        }
        let d = self.dim;
        let feed_forward = self.feed_forward;
        debug_assert_eq!(d % ATTENTION_HEADS, 0);
        scratch.hidden.clear();
        scratch.hidden.resize(rows * d, 0.0);
        let mut projected = [0.0f32; HEAD_DIM];
        let mut normed = [0.0f32; HEAD_DIM];
        for row in 0..rows {
            self.in_proj.apply(features[row], &mut projected[..d]);
            self.in_norm.apply(&projected[..d], &mut normed[..d]);
            scratch.hidden[row * d..(row + 1) * d].copy_from_slice(&normed[..d]);
        }
        for layer in &self.layers {
            // Pre-norm self attention.
            scratch.normalized.clear();
            scratch.normalized.resize(rows * d, 0.0);
            for row in 0..rows {
                layer
                    .norm1
                    .apply(&scratch.hidden[row * d..(row + 1) * d], &mut normed[..d]);
                scratch.normalized[row * d..(row + 1) * d].copy_from_slice(&normed[..d]);
            }
            scratch.qkv.clear();
            scratch.qkv.resize(rows * 3 * d, 0.0);
            layer.in_proj.apply_batch(
                &scratch.normalized,
                rows,
                &mut scratch.qkv,
                &mut scratch.transposed,
            );
            scratch.attended.clear();
            scratch.attended.resize(rows * d, 0.0);
            scratch.logits.clear();
            scratch.logits.resize(rows, 0.0);
            attn_heads(
                &scratch.qkv,
                rows,
                d,
                ATTENTION_HEADS,
                &mut scratch.attended,
                &mut scratch.logits,
            );
            scratch.projected.clear();
            scratch.projected.resize(rows * d, 0.0);
            layer.out_proj.apply_batch(
                &scratch.attended,
                rows,
                &mut scratch.projected,
                &mut scratch.transposed,
            );
            for (hidden, &value) in scratch.hidden.iter_mut().zip(&scratch.projected) {
                *hidden = finite(*hidden + value);
            }
            // Pre-norm feed-forward.
            scratch.normalized.clear();
            scratch.normalized.resize(rows * d, 0.0);
            for row in 0..rows {
                layer
                    .norm2
                    .apply(&scratch.hidden[row * d..(row + 1) * d], &mut normed[..d]);
                scratch.normalized[row * d..(row + 1) * d].copy_from_slice(&normed[..d]);
            }
            scratch.feed_forward.clear();
            scratch.feed_forward.resize(rows * feed_forward, 0.0);
            layer.linear1.apply_batch(
                &scratch.normalized,
                rows,
                &mut scratch.feed_forward,
                &mut scratch.transposed,
            );
            for value in &mut scratch.feed_forward {
                *value = gelu(*value);
            }
            scratch.back.clear();
            scratch.back.resize(rows * d, 0.0);
            layer.linear2.apply_batch(
                &scratch.feed_forward,
                rows,
                &mut scratch.back,
                &mut scratch.transposed,
            );
            for (hidden, &value) in scratch.hidden.iter_mut().zip(&scratch.back) {
                *hidden = finite(*hidden + value);
            }
        }
        let mut rank = Vec::with_capacity(rows);
        let mut veto = Vec::with_capacity(rows);
        for row in 0..rows {
            self.out_norm
                .apply(&scratch.hidden[row * d..(row + 1) * d], &mut normed[..d]);
            let mut r = [0.0];
            let mut v = [0.0];
            self.rank_head.apply(&normed[..d], &mut r);
            self.veto_head.apply(&normed[..d], &mut v);
            rank.push(finite(r[0]));
            veto.push(finite(1.0 / (1.0 + (-v[0]).exp())));
        }
        (rank, veto)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lm::fixtures::Stream;

    fn candidate(lp: f32, fused: f32, len: usize) -> DecisionCandidate {
        DecisionCandidate {
            lp,
            fused,
            len,
            ..Default::default()
        }
    }

    #[test]
    fn feature_shape() {
        let c = candidate(-1.0, -2.0, 2);
        let x = feature_matrix(&[c, c], "上下文");
        assert_eq!(x.len(), 2);
        assert_eq!(x[0].len(), INPUT_DIM);
    }

    /// Deterministic weights, narrow enough that sweeping every window size stays cheap.
    fn head(dim: usize, layers: usize) -> DecisionHead {
        let feed_forward = 2 * dim;
        let dense = |rows: usize, cols: usize, salt: usize| Dense {
            weight: (0..rows * cols)
                .map(|i| (((i * 7 + salt) % 23) as f32 - 11.0) / 64.0)
                .collect(),
            bias: (0..rows)
                .map(|i| (((i * 3 + salt) % 19) as f32 - 9.0) / 64.0)
                .collect(),
            rows,
            cols,
        };
        let norm = |salt: usize| LayerNorm {
            weight: (0..dim)
                .map(|i| 1.0 + (((i + salt) % 5) as f32 - 2.0) / 16.0)
                .collect(),
            bias: (0..dim)
                .map(|i| (((i * 3 + salt) % 19) as f32 - 9.0) / 128.0)
                .collect(),
        };
        let layer = |index: usize| EncoderLayer {
            norm1: norm(index),
            norm2: norm(index + 3),
            in_proj: dense(3 * dim, dim, index + 5),
            out_proj: dense(dim, dim, index + 7),
            linear1: dense(feed_forward, dim, index + 9),
            linear2: dense(dim, feed_forward, index + 11),
        };
        DecisionHead {
            dim,
            feed_forward,
            in_proj: dense(dim, INPUT_DIM, 1),
            in_norm: norm(2),
            layers: (0..layers).map(layer).collect(),
            out_norm: norm(13),
            rank_head: dense(1, dim, 17),
            veto_head: dense(1, dim, 19),
        }
    }

    fn features(rows: usize, seed: u64) -> Vec<[f32; INPUT_DIM]> {
        let mut state = seed;
        (0..rows)
            .map(|_| {
                let mut row = [0.0f32; INPUT_DIM];
                for value in &mut row {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    *value = (state % 2001) as f32 / 1000.0 - 1.0;
                }
                row
            })
            .collect()
    }

    #[test]
    fn score_never_panics_for_any_window_up_to_130() {
        // One attention layer is where the old fixed 96-row buffer panicked; a narrow width keeps
        // the whole sweep inside the default test budget.
        let head = head(4, 1);
        for rows in 0..=130 {
            let (rank, veto) = head.score(&features(rows, rows as u64 + 1));
            assert_eq!(rank.len(), rows);
            assert_eq!(veto.len(), rows);
            assert!(rank.iter().chain(&veto).all(|value| value.is_finite()));
        }
    }

    #[test]
    fn extreme_finite_features_produce_finite_scores() {
        let head = head(HEAD_DIM, 2);
        for extreme in [f32::MAX, f32::MIN, -f32::MAX] {
            let mut values = Vec::new();
            for index in 0..7 {
                let sign = if index % 2 == 0 { 1.0 } else { -1.0 };
                values.push(DecisionCandidate {
                    lp: extreme,
                    fused: sign * extreme,
                    score: sign * extreme,
                    channel: extreme,
                    personal: -extreme,
                    len: usize::MAX,
                    ..Default::default()
                });
            }
            let x = feature_matrix(&values, "很长很长的上文");
            assert!(
                x.iter().flatten().all(|value| value.is_finite()),
                "features escaped the finite range"
            );
            let (rank, veto) = head.score(&x);
            assert!(rank.iter().chain(&veto).all(|value| value.is_finite()));
        }
    }

    #[test]
    fn permuting_rows_permutes_head_outputs() {
        let head = head(8, 2);
        let input = features(9, 17);
        let (rank, veto) = head.score(&input);
        let mut order: Vec<usize> = (0..input.len()).collect();
        // A fixed derangement-free shuffle is enough; the head has no positional input.
        order.rotate_left(4);
        let shuffled: Vec<_> = order.iter().map(|&index| input[index]).collect();
        let (shuffled_rank, shuffled_veto) = head.score(&shuffled);
        for (slot, &index) in order.iter().enumerate() {
            assert!((rank[index] - shuffled_rank[slot]).abs() < 1e-4);
            assert!((veto[index] - shuffled_veto[slot]).abs() < 1e-4);
        }
    }

    fn safetensors(tensors: Vec<(String, String, Vec<usize>, Vec<u8>)>) -> Vec<u8> {
        let mut header = serde_json::Map::new();
        let mut data = Vec::new();
        for (name, dtype, shape, bytes) in tensors {
            let start = data.len();
            data.extend_from_slice(&bytes);
            header.insert(
                name,
                serde_json::json!({
                    "dtype": dtype,
                    "shape": shape,
                    "data_offsets": [start, data.len()],
                }),
            );
        }
        let mut header = serde_json::to_vec(&serde_json::Value::Object(header)).unwrap();
        header.resize(header.len().next_multiple_of(8), b' ');
        let mut out = (header.len() as u64).to_le_bytes().to_vec();
        out.extend_from_slice(&header);
        out.extend_from_slice(&data);
        out
    }

    /// A complete head file whose tensors are F32, with one tensor overridable per test.
    fn head_file(overrides: &[(&str, Vec<usize>, Vec<f32>)]) -> Vec<u8> {
        let mut tensors: Vec<(String, Vec<usize>, Vec<f32>)> = Vec::new();
        let mut push = |name: &str, shape: Vec<usize>, values: Vec<f32>| {
            tensors.push((name.to_owned(), shape, values));
        };
        let filled = |count: usize, salt: usize| {
            (0..count)
                .map(|i| (((i * 7 + salt) % 23) as f32 - 11.0) / 64.0)
                .collect::<Vec<_>>()
        };
        push(
            "in_proj.weight",
            vec![HEAD_DIM, INPUT_DIM],
            filled(HEAD_DIM * INPUT_DIM, 1),
        );
        push("in_proj.bias", vec![HEAD_DIM], filled(HEAD_DIM, 2));
        for (name, width) in [("in_norm.weight", HEAD_DIM), ("in_norm.bias", HEAD_DIM)] {
            push(name, vec![width], vec![1.0; width]);
        }
        for index in 0..2 {
            let p = |suffix: &str| format!("encoder.layers.{index}.{suffix}");
            push(&p("norm1.weight"), vec![HEAD_DIM], vec![1.0; HEAD_DIM]);
            push(&p("norm1.bias"), vec![HEAD_DIM], vec![0.0; HEAD_DIM]);
            push(&p("norm2.weight"), vec![HEAD_DIM], vec![1.0; HEAD_DIM]);
            push(&p("norm2.bias"), vec![HEAD_DIM], vec![0.0; HEAD_DIM]);
            push(
                &p("self_attn.in_proj_weight"),
                vec![3 * HEAD_DIM, HEAD_DIM],
                filled(3 * HEAD_DIM * HEAD_DIM, index + 3),
            );
            push(
                &p("self_attn.in_proj_bias"),
                vec![3 * HEAD_DIM],
                filled(3 * HEAD_DIM, index + 4),
            );
            push(
                &p("self_attn.out_proj.weight"),
                vec![HEAD_DIM, HEAD_DIM],
                filled(HEAD_DIM * HEAD_DIM, index + 5),
            );
            push(
                &p("self_attn.out_proj.bias"),
                vec![HEAD_DIM],
                filled(HEAD_DIM, index + 6),
            );
            push(
                &p("linear1.weight"),
                vec![FEED_FORWARD_DIM, HEAD_DIM],
                filled(FEED_FORWARD_DIM * HEAD_DIM, index + 7),
            );
            push(
                &p("linear1.bias"),
                vec![FEED_FORWARD_DIM],
                filled(FEED_FORWARD_DIM, index + 8),
            );
            push(
                &p("linear2.weight"),
                vec![HEAD_DIM, FEED_FORWARD_DIM],
                filled(HEAD_DIM * FEED_FORWARD_DIM, index + 9),
            );
            push(
                &p("linear2.bias"),
                vec![HEAD_DIM],
                filled(HEAD_DIM, index + 10),
            );
        }
        push("out_norm.weight", vec![HEAD_DIM], vec![1.0; HEAD_DIM]);
        push("out_norm.bias", vec![HEAD_DIM], vec![0.0; HEAD_DIM]);
        push("rank_head.weight", vec![1, HEAD_DIM], filled(HEAD_DIM, 21));
        push("rank_head.bias", vec![1], vec![0.0]);
        push("veto_head.weight", vec![1, HEAD_DIM], filled(HEAD_DIM, 22));
        push("veto_head.bias", vec![1], vec![0.0]);
        for (name, shape, values) in overrides {
            match tensors.iter_mut().find(|(existing, _, _)| existing == name) {
                Some(entry) => {
                    entry.1 = shape.clone();
                    entry.2 = values.clone();
                }
                None => tensors.push(((*name).to_owned(), shape.clone(), values.clone())),
            }
        }
        safetensors(
            tensors
                .into_iter()
                .map(|(name, shape, values)| {
                    (
                        name,
                        "F32".to_owned(),
                        shape,
                        values.iter().flat_map(|v| v.to_le_bytes()).collect(),
                    )
                })
                .collect(),
        )
    }

    #[test]
    fn loader_accepts_the_expected_geometry_and_rejects_mismatches() {
        let bytes = head_file(&[]);
        let head = DecisionHead::load(&bytes).expect("synthetic head loads");
        let (rank, veto) = head.score(&features(5, 3));
        assert!(rank.iter().chain(&veto).all(|value| value.is_finite()));

        let bad = head_file(&[(
            "in_proj.weight",
            vec![HEAD_DIM, INPUT_DIM - 1],
            vec![0.0; HEAD_DIM * (INPUT_DIM - 1)],
        )]);
        assert!(
            DecisionHead::load(&bad).is_err(),
            "wrong in_proj width accepted"
        );

        let bad = head_file(&[("rank_head.bias", vec![1], vec![0.0, 0.0])]);
        assert!(
            DecisionHead::load(&bad).is_err(),
            "bias of the wrong length accepted"
        );

        let bad = head_file(&[("out_norm.weight", vec![HEAD_DIM], vec![1.0; HEAD_DIM - 1])]);
        assert!(DecisionHead::load(&bad).is_err(), "short norm accepted");

        let bad = head_file(&[(
            "encoder.layers.1.linear2.weight",
            vec![HEAD_DIM, FEED_FORWARD_DIM / 2],
            vec![0.0; HEAD_DIM * FEED_FORWARD_DIM / 2],
        )]);
        assert!(
            DecisionHead::load(&bad).is_err(),
            "wrong linear2 width accepted"
        );

        let bad = head_file(&[("veto_head.weight", vec![], vec![0.0])]);
        assert!(
            DecisionHead::load(&bad).is_err(),
            "shapeless weight accepted"
        );
    }

    #[test]
    fn loader_rejects_truncated_and_non_finite_tensors() {
        let bytes = head_file(&[]);
        assert!(DecisionHead::load(&bytes[..bytes.len() - 4]).is_err());
        assert!(DecisionHead::load(&bytes[..3]).is_err());
        let mut huge = bytes.clone();
        huge[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(
            DecisionHead::load(&huge).is_err(),
            "overflowing header length accepted"
        );

        let mut raw = head_file(&[]);
        // Overwrite the final four bytes, which are the last bias value, with a NaN.
        let end = raw.len();
        raw[end - 4..].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(DecisionHead::load(&raw).is_err(), "NaN weight accepted");
    }

    /// The original vector-and-sort feature construction, kept as an oracle for the single-pass
    /// version so the refactor cannot silently change a feature.
    fn feature_oracle(candidates: &[DecisionCandidate], context: &str) -> Vec<[f32; INPUT_DIM]> {
        let lp: Vec<f32> = candidates.iter().map(|c| c.lp).collect();
        let length: Vec<f32> = candidates.iter().map(|c| c.len.max(1) as f32).collect();
        let total: Vec<f32> = lp.iter().zip(&length).map(|(l, n)| l * n).collect();
        let fused: Vec<f32> = candidates.iter().map(|c| c.fused).collect();
        let max_lp = lp.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let max_total = total.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let max_fused = fused.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let mut sorted = fused.clone();
        sorted.sort_by(|a, b| b.total_cmp(a));
        let gap = if sorted.len() > 1 {
            sorted[0] - sorted[1]
        } else {
            0.0
        };
        let mut probs: Vec<f32> = total.iter().map(|v| (v - max_total).exp()).collect();
        let sum: f32 = probs.iter().sum();
        for p in &mut probs {
            *p /= sum;
        }
        let entropy: f32 = -probs.iter().map(|&p| p * p.max(1e-30).ln()).sum::<f32>();
        let mut fp: Vec<f32> = fused.iter().map(|v| (v - max_fused).exp()).collect();
        let fsum: f32 = fp.iter().sum();
        for p in &mut fp {
            *p /= fsum;
        }
        let has_ctx = if context.is_empty() { 0.0 } else { 1.0 };
        let ctx_norm = (context.chars().count().min(64) as f32) / 64.0;
        let e0 = candidates.first().map(engine_term).unwrap_or(0.0);
        candidates
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let eng = engine_term(c);
                [
                    c.lp.clamp(-20.0, 5.0) / 5.0,
                    total[i] / 20.0,
                    (c.lp - max_lp) / 5.0,
                    (total[i] - max_total) / 10.0,
                    (total[i] - total[0]) / 10.0,
                    c.fused / 20.0,
                    (c.fused - max_fused) / 10.0,
                    (c.fused - fused[0]) / 10.0,
                    gap / 10.0,
                    entropy / 4.0,
                    fp[i],
                    eng * 0.05,
                    (eng - e0) * 0.05,
                    c.channel / 5.0,
                    c.edited as u8 as f32,
                    c.composed as u8 as f32,
                    c.charwise as u8 as f32,
                    c.trusted as u8 as f32,
                    c.lexical_evidence as u8 as f32,
                    (i == 0) as u8 as f32,
                    (c.len.min(20) as f32) / 10.0,
                    has_ctx,
                    ctx_norm,
                ]
            })
            .collect()
    }

    #[test]
    fn single_pass_features_match_the_sorting_oracle() {
        let mut stream = Stream(0x0dec_1510);
        for round in 0..48 {
            let count = 1 + stream.below(12);
            let candidates: Vec<DecisionCandidate> = (0..count)
                .map(|_| DecisionCandidate {
                    lp: stream.unit() * 3.0 - 1.0,
                    fused: stream.unit() * 12.0,
                    score: stream.unit() * 8.0,
                    channel: stream.unit() * 2.0,
                    personal: stream.unit(),
                    edited: stream.below(3) == 0,
                    composed: stream.below(3) == 0,
                    charwise: stream.below(4) == 0,
                    trusted: stream.below(5) == 0,
                    lexical_evidence: stream.below(4) == 0,
                    len: stream.below(9),
                    ..Default::default()
                })
                .collect();
            let context = if round % 3 == 0 { "" } else { "上下文" };
            let actual = feature_matrix(&candidates, context);
            let expected = feature_oracle(&candidates, context);
            for (row, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
                for (feature, (left, right)) in actual.iter().zip(expected).enumerate() {
                    assert!(
                        (left - right).abs() <= 2e-5,
                        "round {round} row {row} feature {feature}: {left} != {right}"
                    );
                }
            }
        }
    }

    #[test]
    fn stage3b_head_matches_pytorch_reference() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../experiments/decision-stage3b");
        let (Ok(reference), Ok(bytes)) = (
            std::fs::read(fixture.join("sethead-reference.json")),
            std::fs::read(fixture.join("sethead-w4e8-int8.safetensors")),
        ) else {
            // 实验材料只在本地保留,不入库;缺失时跳过这组参考值比对。
            return;
        };
        let reference: serde_json::Value = serde_json::from_slice(&reference).unwrap();
        let x: Vec<[f32; INPUT_DIM]> = serde_json::from_value(reference["x"].clone()).unwrap();
        let head = DecisionHead::load(&bytes).unwrap();
        let (rank, veto) = head.score(&x);
        let expected_rank = reference["int8"]["rank"].as_array().unwrap();
        let expected_veto = reference["int8"]["p_remove"].as_array().unwrap();
        assert_eq!(rank.len(), expected_rank.len());
        assert_eq!(veto.len(), expected_veto.len());
        for (i, (&rank, &veto)) in rank.iter().zip(&veto).enumerate() {
            let er = (rank - expected_rank[i].as_f64().unwrap() as f32).abs();
            let ev = (veto - expected_veto[i].as_f64().unwrap() as f32).abs();
            assert!(er < 1e-3, "rank[{i}] error {er}");
            assert!(ev < 1e-3, "veto[{i}] error {ev}");
        }
    }
}
