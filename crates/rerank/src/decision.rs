//! Pure-Rust Set-Transformer decision head used by the experimental zero-settle engine.

use crate::lm::math::{HALF_BLOCK, ROW_BLOCK, dot, dot_block, row_blocks};
use std::collections::HashMap;

use crate::lm::ModelError;

pub const INPUT_DIM: usize = 23;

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
}

fn engine_term(c: &DecisionCandidate) -> f32 {
    c.score + c.channel - c.personal
}

pub fn feature_matrix(candidates: &[DecisionCandidate], context: &str) -> Vec<[f32; INPUT_DIM]> {
    if candidates.is_empty() {
        return Vec::new();
    }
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
    let zmax = max_total;
    let mut probs: Vec<f32> = total.iter().map(|v| (v - zmax).exp()).collect();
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
            *out = dot(&self.weight[start..start + self.cols], input) + self.bias[row];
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
                    out[(start + row) * self.rows + index] = *value + self.bias[index];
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
        let mean = input.iter().sum::<f32>() / input.len() as f32;
        let var = input.iter().map(|x| (x - mean) * (x - mean)).sum::<f32>() / input.len() as f32;
        let inv = 1.0 / (var + 1e-5).sqrt();
        for ((out, &x), (&w, &b)) in out
            .iter_mut()
            .zip(input)
            .zip(self.weight.iter().zip(&self.bias))
        {
            *out = (x - mean) * inv * w + b;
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
    in_proj: Dense,
    in_norm: LayerNorm,
    layers: Vec<EncoderLayer>,
    out_norm: LayerNorm,
    rank_head: Dense,
    veto_head: Dense,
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
    let raw = &bytes[data_base + info.begin..data_base + info.end];
    let count = info.shape.iter().product::<usize>();
    let values = match info.dtype.as_str() {
        "F16" => (0..count)
            .map(|i| f16(u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]])))
            .collect(),
        "F32" => (0..count)
            .map(|i| f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap()))
            .collect(),
        "I8" => raw[..count].iter().map(|&v| (v as i8) as f32).collect(),
        other => return Err(ModelError::Header(format!("{name}: dtype {other}"))),
    };
    Ok(values)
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
        let rows = info.shape[0];
        let cols = info.shape[1];
        let mut w = tensor_f32(&int8, bytes, tensors, data_base)?;
        let scales = tensor_f32(&format!("{weight_name}.scale"), bytes, tensors, data_base)?;
        for row in 0..rows {
            for col in 0..cols {
                w[row * cols + col] *= scales[row];
            }
        }
        (w, rows, cols)
    } else if let Some(info) = tensors.get(weight_name) {
        let rows = info.shape[0];
        let cols = info.shape.get(1).copied().unwrap_or(1);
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

fn softmax(values: &mut [f32]) {
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let mut sum = 0.0;
    for v in values.iter_mut() {
        *v = (*v - max).exp();
        sum += *v;
    }
    for v in values {
        *v /= sum;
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
    0.5 * x * (1.0 + erf(x / std::f32::consts::SQRT_2))
}

impl DecisionHead {
    pub fn load(bytes: &[u8]) -> Result<Self, ModelError> {
        if bytes.len() < 8 {
            return Err(ModelError::Header("short safetensors".into()));
        }
        let header_len = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
        let header_bytes = bytes
            .get(8..8 + header_len)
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
                tensors.insert(
                    name.clone(),
                    TensorInfo {
                        dtype: value["dtype"].as_str().unwrap_or("").to_string(),
                        shape: value["shape"]
                            .as_array()
                            .unwrap_or(&Vec::new())
                            .iter()
                            .filter_map(|v| v.as_u64().map(|x| x as usize))
                            .collect(),
                        begin: offsets[0].as_u64().unwrap_or(0) as usize,
                        end: offsets[1].as_u64().unwrap_or(0) as usize,
                    },
                );
            }
        }
        let base = 8 + header_len;
        let in_proj = dense("in_proj", bytes, &tensors, base)?;
        let in_norm = norm("in_norm", bytes, &tensors, base)?;
        let mut layers = Vec::new();
        for index in 0..2 {
            let p = format!("encoder.layers.{index}");
            layers.push(EncoderLayer {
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
            });
        }
        Ok(Self {
            in_proj,
            in_norm,
            layers,
            out_norm: norm("out_norm", bytes, &tensors, base)?,
            rank_head: dense("rank_head", bytes, &tensors, base)?,
            veto_head: dense("veto_head", bytes, &tensors, base)?,
        })
    }

    pub fn score(&self, features: &[[f32; INPUT_DIM]]) -> (Vec<f32>, Vec<f32>) {
        let k = features.len();
        if k == 0 {
            return (Vec::new(), Vec::new());
        }
        let d = 64;
        let mut h = vec![0.0; k * d];
        let mut projected = [0.0f32; 64];
        let mut normed = [0.0f32; 64];
        for row in 0..k {
            self.in_proj.apply(&features[row], &mut projected);
            self.in_norm.apply(&projected, &mut normed);
            h[row * d..(row + 1) * d].copy_from_slice(&normed);
        }
        let mut dense_scratch = Vec::new();
        for layer in &self.layers {
            // Pre-norm self attention.
            let mut xn = vec![0.0; k * d];
            for row in 0..k {
                let mut out = [0.0f32; 64];
                layer.norm1.apply(&h[row * d..(row + 1) * d], &mut out);
                xn[row * d..(row + 1) * d].copy_from_slice(&out);
            }
            let mut qkv = vec![0.0; k * 192];
            layer
                .in_proj
                .apply_batch(&xn, k, &mut qkv, &mut dense_scratch);
            let heads = 4;
            let hd = 16;
            let scale = 1.0 / (hd as f32).sqrt();
            let mut attn_out = vec![0.0; k * d];
            for head in 0..heads {
                for i in 0..k {
                    let mut weights = [0.0f32; 96];
                    for j in 0..k {
                        weights[j] = dot(
                            &qkv[i * 192 + head * hd..i * 192 + (head + 1) * hd],
                            &qkv[j * 192 + 64 + head * hd..j * 192 + 64 + (head + 1) * hd],
                        ) * scale;
                    }
                    softmax(&mut weights[..k]);
                    for j in 0..k {
                        let weight = weights[j];
                        for e in 0..hd {
                            attn_out[i * d + head * hd + e] +=
                                weight * qkv[j * 192 + 128 + head * hd + e];
                        }
                    }
                }
            }
            let mut projected_attn = vec![0.0; k * d];
            layer
                .out_proj
                .apply_batch(&attn_out, k, &mut projected_attn, &mut dense_scratch);
            for e in 0..k * d {
                h[e] += projected_attn[e];
            }
            // Pre-norm feed-forward.
            let mut xn2 = vec![0.0; k * d];
            for row in 0..k {
                let mut out = [0.0f32; 64];
                layer.norm2.apply(&h[row * d..(row + 1) * d], &mut out);
                xn2[row * d..(row + 1) * d].copy_from_slice(&out);
            }
            let mut ff = vec![0.0; k * 128];
            layer
                .linear1
                .apply_batch(&xn2, k, &mut ff, &mut dense_scratch);
            for v in &mut ff {
                *v = gelu(*v);
            }
            let mut back = vec![0.0; k * d];
            layer
                .linear2
                .apply_batch(&ff, k, &mut back, &mut dense_scratch);
            for e in 0..k * d {
                h[e] += back[e];
            }
        }
        let mut rank = Vec::with_capacity(k);
        let mut veto = Vec::with_capacity(k);
        for row in 0..k {
            let mut out = [0.0f32; 64];
            self.out_norm.apply(&h[row * d..(row + 1) * d], &mut out);
            let mut r = [0.0];
            let mut v = [0.0];
            self.rank_head.apply(&out, &mut r);
            self.veto_head.apply(&out, &mut v);
            rank.push(r[0]);
            veto.push(1.0 / (1.0 + (-v[0]).exp()));
        }
        (rank, veto)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_shape() {
        let c = DecisionCandidate {
            lp: -1.0,
            fused: -2.0,
            len: 2,
            ..Default::default()
        };
        let x = feature_matrix(&[c, c], "上下文");
        assert_eq!(x.len(), 2);
        assert_eq!(x[0].len(), INPUT_DIM);
    }

    #[test]
    fn stage3b_head_matches_pytorch_reference() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../experiments/decision-stage3b");
        let reference = std::fs::read(fixture.join("sethead-reference.json")).unwrap();
        let reference: serde_json::Value = serde_json::from_slice(&reference).unwrap();
        let x: Vec<[f32; INPUT_DIM]> = serde_json::from_value(reference["x"].clone()).unwrap();
        let bytes = std::fs::read(fixture.join("sethead-w4e8-int8.safetensors")).unwrap();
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
