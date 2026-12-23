#!/usr/bin/env python3
"""Train & export the V1 1M-3M parameter Shared Neural Brain (PyTorch).

Architecture strictly aligned with SPEC-V1.md (§3.2, §4.3, §7.2) and
crates/core/src/v1/{brain.rs,brain_neural.rs,brain_stat.rs,action.rs}:
  1. Shared Encoder (`prepare`):
     - Finite right-window 1D Conv key encoder (Dependency::RightKeys(6))
     - 96-dim projected recurrent left-context encoder (distinguishing
       CTX_UNKNOWN / CTX_BOS / CTX_PUNCT / CTX_TEXT; zeroed when unauthorized)
  2. Sparse Candidate Proposal & Edge-Score Head (`propose` + `advance_batch`):
     - Shared span-context vector dot-product with sparse candidate embedding
     - Edit/channel/segment residual + keep_hint predictor
  3. Calibrated 3-Class Long-Candidate Quality Head (`finish_batch`):
     - Outputs Good / Other / Junk logits + terminal score on deployment-precision
       int8-dequantized weights for strict G3 calibration (`good_bp`, `junk_bp`)
  4. Exact Rust-Compatible Export:
     - `shared_brain.lyn1`: 8-byte aligned int8 quantized weights + scales + golden probes
     - `section28_probe.bin`: exact 20-byte LYM1 section 28 probe (language.rs::probe)
     - `brain_neural_compat7.bin`: exact 7-byte Stage 3 probe (brain_neural.rs::load)
     - `dev_logits.npz`: deployment-precision dev_calib logits + stat features for calibrate_g3.py
     - `brain_manifest.json`: SHA-256 digests, param count, quantization error, contract metadata
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import struct
import sys
import time
from typing import Dict, List, Tuple

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F
from torch.utils.data import DataLoader, Dataset

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from v1_contract import (
    ALL_NEURAL_OPS,
    CLS_GOOD,
    DTYPE_FLOAT32,
    DTYPE_INT32,
    DTYPE_INT8,
    DTYPE_UINT16,
    RIGHT_KEYS_WINDOW,
    SCORE_SCALE,
    calibration_u32_from_digest,
    pack_brain_neural_compat7,
    pack_section28_probe,
    sha256_file,
    verify_brain_neural_compat7,
    verify_section28_probe,
    write_lyn1,
)

RUST_V1_PROFILE = {"d_model": 128, "d_ctx": 96, "d_key": 64, "stat_dim": 16, "vocab_size": 8128}


class ShardDataset(Dataset):
    """Loads one or more compact .npz shards into contiguous RAM arrays."""

    KEYS = (
        "key_bytes",
        "key_len",
        "ctx_ids",
        "ctx_len",
        "ctx_type",
        "cand_ids",
        "cand_len",
        "span_ends",
        "ambiguous_mask",
        "neg_cand_ids",
        "target_pos_idx",
        "view_type",
        "quality_label",
        "bucket_id",
        "stat_features",
        "keep_hint_target",
        "terminal_target",
        "has_2char_prefix",
        "cluster_hash",
    )

    def __init__(self, shard_paths: List[str]):
        if not shard_paths:
            raise ValueError("No shard files found")
        buckets: Dict[str, List[np.ndarray]] = {k: [] for k in self.KEYS}
        for sp in shard_paths:
            with np.load(sp) as z:
                for k in self.KEYS:
                    buckets[k].append(z[k])
        self.data: Dict[str, np.ndarray] = {
            k: np.concatenate(v, axis=0) for k, v in buckets.items()
        }
        self.n = len(self.data["key_len"])

    def __len__(self) -> int:
        return self.n

    def __getitem__(self, idx: int) -> Dict[str, torch.Tensor]:
        d = self.data
        return {
            "key_bytes": torch.from_numpy(d["key_bytes"][idx].astype(np.int64)),
            "key_len": torch.tensor(int(d["key_len"][idx]), dtype=torch.long),
            "ctx_ids": torch.from_numpy(d["ctx_ids"][idx].astype(np.int64)),
            "ctx_len": torch.tensor(int(d["ctx_len"][idx]), dtype=torch.long),
            "ctx_type": torch.tensor(int(d["ctx_type"][idx]), dtype=torch.long),
            "cand_ids": torch.from_numpy(d["cand_ids"][idx].astype(np.int64)),
            "cand_len": torch.tensor(int(d["cand_len"][idx]), dtype=torch.long),
            "span_ends": torch.from_numpy(d["span_ends"][idx].astype(np.int64)),
            "ambiguous_mask": torch.from_numpy(d["ambiguous_mask"][idx].astype(np.float32)),
            "neg_cand_ids": torch.from_numpy(d["neg_cand_ids"][idx].astype(np.int64)),
            "target_pos_idx": torch.tensor(int(d["target_pos_idx"][idx]), dtype=torch.long),
            "quality_label": torch.tensor(int(d["quality_label"][idx]), dtype=torch.long),
            "bucket_id": torch.tensor(int(d["bucket_id"][idx]), dtype=torch.long),
            "stat_features": torch.from_numpy(d["stat_features"][idx].astype(np.float32)),
            "keep_hint_target": torch.tensor(float(d["keep_hint_target"][idx]), dtype=torch.float32),
            "terminal_target": torch.tensor(float(d["terminal_target"][idx]), dtype=torch.float32),
        }


class RightWindowConvBlock(nn.Module):
    """Finite right-window 1D conv block: looks ahead at most 2 bytes per layer.

    3 stacked blocks => exact Dependency::RightKeys(6) (no future leakage beyond +6 bytes).
    """

    def __init__(self, in_ch: int, out_ch: int, kernel_size: int = 3):
        super().__init__()
        assert kernel_size == 3
        self.conv = nn.Conv1d(in_ch, out_ch, kernel_size=kernel_size, padding=0)
        self.norm = nn.LayerNorm(out_ch)
        self.skip = nn.Conv1d(in_ch, out_ch, kernel_size=1) if in_ch != out_ch else nn.Identity()

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        # x: [B, C, L]; pad right by 2 bytes -> lookahead <= 2 bytes
        h = self.conv(F.pad(x, (0, 2)))
        h = h + self.skip(x)
        h = self.norm(h.transpose(1, 2)).transpose(1, 2)
        return F.gelu(h)


class SharedNeuralBrain(nn.Module):
    """1M-3M parameter Shared Neural Brain matching V1 Brain trait semantics."""

    def __init__(
        self,
        vocab_size: int = 8192,
        d_model: int = 128,
        d_ctx: int = 96,
        d_key: int = 64,
        stat_dim: int = 16,
    ):
        super().__init__()
        self.vocab_size = vocab_size
        self.d_model = d_model
        self.d_ctx = d_ctx
        self.d_key = d_key
        self.stat_dim = stat_dim

        # 1. Authorized Left-Context Encoder (96-dim projected recurrent state, SPEC §3.2.1)
        self.tok_emb = nn.Embedding(vocab_size, d_ctx, padding_idx=0)
        self.ctx_type_emb = nn.Embedding(4, d_ctx)
        self.ctx_gru = nn.GRU(d_ctx, d_ctx, num_layers=1, batch_first=True)
        self.ctx_proj = nn.Linear(d_ctx, d_ctx)

        # 2. Finite Right-Window Key Encoder (`prepare` representation, RightKeys(6))
        self.key_emb = nn.Embedding(128, d_key, padding_idx=0)
        self.conv1 = RightWindowConvBlock(d_key, d_model)
        self.conv2 = RightWindowConvBlock(d_model, d_model)
        self.conv3 = RightWindowConvBlock(d_model, d_model)

        # 3. Sparse Candidate Proposal & Edge-Score Head (`propose` + `advance_batch`)
        self.cand_emb = nn.Embedding(vocab_size, d_ctx, padding_idx=0)
        self.span_to_cand = nn.Linear(d_model + d_ctx, d_ctx)
        self.edge_res_fc1 = nn.Linear(d_ctx + 4, 64)
        self.edge_res_fc2 = nn.Linear(64, 2)  # [learned_residual, keep_hint]

        # 4. Calibrated 3-Class Good / Other / Junk Quality Head (`finish_batch`)
        q_in = d_model + d_ctx + d_ctx + stat_dim
        self.qual_fc1 = nn.Linear(q_in, 128)
        self.qual_ln1 = nn.LayerNorm(128)
        self.qual_fc2 = nn.Linear(128, 64)
        self.qual_out = nn.Linear(64, 4)  # [logit_good, logit_other, logit_junk, terminal_score]

    def encode_context(
        self,
        ctx_ids: torch.Tensor,
        ctx_len: torch.Tensor,
        ctx_type: torch.Tensor,
    ) -> torch.Tensor:
        """Compute 96-dim projected recurrent state; strictly isolated empty state when unauthorized."""
        bsz = ctx_ids.size(0)
        type_vec = self.ctx_type_emb(ctx_type)  # [B, d_ctx]
        # Mask out unauthorized/empty context (ctx_type == 0 or ctx_len == 0)
        has_ctx = (ctx_type > 0) & (ctx_len > 0)
        x = self.tok_emb(ctx_ids)  # [B, Lc, d_ctx]
        out, _ = self.ctx_gru(x)   # [B, Lc, d_ctx]
        last_idx = (ctx_len.clamp(min=1) - 1).view(bsz, 1, 1).expand(bsz, 1, self.d_ctx)
        h_last = out.gather(1, last_idx).squeeze(1)
        h_ctx = torch.where(has_ctx.unsqueeze(1), h_last, torch.zeros_like(h_last))
        return torch.tanh(self.ctx_proj(h_ctx + type_vec))

    def encode_keys(self, key_bytes: torch.Tensor) -> torch.Tensor:
        """Run finite right-window conv encoder -> [B, L, d_model]."""
        x = self.key_emb(key_bytes.clamp(0, 127)).transpose(1, 2)  # [B, d_key, L]
        h = self.conv1(x)
        h = self.conv2(h)
        h = self.conv3(h)
        return h.transpose(1, 2)  # [B, L, d_model]

    def forward(
        self,
        key_bytes: torch.Tensor,
        key_len: torch.Tensor,
        ctx_ids: torch.Tensor,
        ctx_len: torch.Tensor,
        ctx_type: torch.Tensor,
        cand_ids: torch.Tensor,
        cand_len: torch.Tensor,
        span_ends: torch.Tensor,
        neg_cand_ids: torch.Tensor,
        target_pos_idx: torch.Tensor,
        stat_features: torch.Tensor,
    ) -> Dict[str, torch.Tensor]:
        bsz = key_bytes.size(0)
        h_ctx = self.encode_context(ctx_ids, ctx_len, ctx_type)  # [B, d_ctx]
        h_keys = self.encode_keys(key_bytes)                     # [B, L, d_model]

        # Gather span vector at target_pos_idx for sparse edge ranking (`advance_batch`)
        pos_end = span_ends.gather(1, target_pos_idx.unsqueeze(1)).squeeze(1)
        pos_end = (pos_end - 1).clamp(min=0, max=h_keys.size(1) - 1)
        h_span = h_keys.gather(
            1, pos_end.view(bsz, 1, 1).expand(bsz, 1, self.d_model)
        ).squeeze(1)  # [B, d_model]

        q_vec = self.span_to_cand(torch.cat([h_span, h_ctx], dim=-1))  # [B, d_ctx]
        pos_tok = cand_ids.gather(1, target_pos_idx.unsqueeze(1))       # [B, 1]
        all_cands = torch.cat([pos_tok, neg_cand_ids], dim=1)           # [B, 9]
        cand_vecs = self.cand_emb(all_cands)                            # [B, 9, d_ctx]
        # Scaled dot-product score between shared span vector and sparse candidate embeddings
        dot_scores = (cand_vecs * q_vec.unsqueeze(1)).sum(dim=-1) / math.sqrt(self.d_ctx)

        # Residual + keep_hint head (channel/edit flags from stat_features[:, 5:9])
        edge_in = torch.cat([q_vec, stat_features[:, 5:9]], dim=-1)
        edge_out = self.edge_res_fc2(F.relu(self.edge_res_fc1(edge_in)))
        learned_res = edge_out[:, 0]
        keep_hint = edge_out[:, 1]
        # Golden-probe view kept for the frozen LYN1 tensor contract only.
        # The deployed ranking term no longer uses the residual (see below).
        edge_logits = dot_scores.clone()
        edge_logits[:, 0] = edge_logits[:, 0] + 0.25 * learned_res
        # Deployed ranking term (brain_neural.rs `char_term`): every character
        # contributes log softmax over the WHOLE vocabulary at its own reading
        # end, i.e. score(q, c) - logsumexp_v score(q, v).  It is length
        # neutral (<= 0 per character) and has no positive-slot residual.
        vocab_logits = q_vec @ self.cand_emb.weight.t() / math.sqrt(self.d_ctx)

        # Pool terminal key representation & candidate embedding (`finish_batch`)
        last_k = (key_len.clamp(min=1) - 1).view(bsz, 1, 1).expand(bsz, 1, self.d_model)
        h_key_term = h_keys.gather(1, last_k).squeeze(1)

        c_mask = (
            torch.arange(cand_ids.size(1), device=cand_ids.device).unsqueeze(0)
            < cand_len.unsqueeze(1)
        ).float()
        c_embs = self.cand_emb(cand_ids) * c_mask.unsqueeze(-1)
        h_cand_mean = c_embs.sum(dim=1) / c_mask.sum(dim=1, keepdim=True).clamp(min=1.0)

        qual_in = torch.cat([h_key_term, h_ctx, h_cand_mean, stat_features], dim=-1)
        qh = F.gelu(self.qual_ln1(self.qual_fc1(qual_in)))
        qh = F.gelu(self.qual_fc2(qh))
        q_raw = self.qual_out(qh)
        qual_logits = q_raw[:, :3]      # [good, other, junk]
        terminal_score = q_raw[:, 3]

        return {
            "edge_logits": edge_logits,
            "vocab_logits": vocab_logits,
            "pos_tok": pos_tok.squeeze(1),
            "learned_res": learned_res,
            "keep_hint": keep_hint,
            "qual_logits": qual_logits,
            "terminal_score": terminal_score,
        }


def quantize_tensor_int8(arr: np.ndarray) -> Tuple[np.ndarray, np.ndarray]:
    """Symmetric int8 quantization: per-row for 2D/3D weights, per-tensor for 1D."""
    f = arr.astype(np.float32, copy=False)
    if f.ndim >= 2:
        flat = f.reshape(f.shape[0], -1)
        max_abs = np.max(np.abs(flat), axis=1)
        scales = np.where(max_abs > 1e-8, max_abs / 127.0, 1.0).astype(np.float32)
        q = np.clip(np.round(flat / scales[:, None]), -127, 127).astype(np.int8)
        return q.reshape(f.shape), scales
    max_abs = float(np.max(np.abs(f))) if f.size > 0 else 0.0
    scale = np.array([max_abs / 127.0 if max_abs > 1e-8 else 1.0], dtype=np.float32)
    q = np.clip(np.round(f / scale[0]), -127, 127).astype(np.int8)
    return q, scale


def make_quantized_model_copy(model: SharedNeuralBrain) -> Tuple[SharedNeuralBrain, Dict[str, Tuple[np.ndarray, np.ndarray]]]:
    """Create a deployment-precision int8-dequantized copy of the model & return int8 payloads."""
    q_model = SharedNeuralBrain(
        vocab_size=model.vocab_size,
        d_model=model.d_model,
        d_ctx=model.d_ctx,
        d_key=model.d_key,
        stat_dim=model.stat_dim,
    )
    q_state = {}
    exported_tensors: Dict[str, Tuple[np.ndarray, np.ndarray]] = {}
    for name, param in model.state_dict().items():
        arr = param.detach().cpu().numpy().astype(np.float32)
        if arr.ndim >= 2 and "norm" not in name and "ln" not in name:
            q_arr, scales = quantize_tensor_int8(arr)
            deq = (q_arr.reshape(q_arr.shape[0], -1).astype(np.float32) * scales[:, None]).reshape(arr.shape)
            q_state[name] = torch.from_numpy(deq)
            exported_tensors[name] = (q_arr, scales)
        else:
            q_state[name] = torch.from_numpy(arr)
            exported_tensors[name] = (arr, np.array([], dtype=np.float32))
    q_model.load_state_dict(q_state)
    q_model.eval()
    return q_model, exported_tensors


def evaluate_logits(
    model: SharedNeuralBrain,
    loader: DataLoader,
    device: torch.device,
) -> Tuple[np.ndarray, np.ndarray, float, float]:
    model.eval()
    all_logits = []
    all_hints = []
    edge_correct = 0
    edge_total = 0
    qual_correct = 0
    qual_total = 0
    with torch.no_grad():
        for batch in loader:
            b = {k: v.to(device) for k, v in batch.items()}
            out = model(
                b["key_bytes"],
                b["key_len"],
                b["ctx_ids"],
                b["ctx_len"],
                b["ctx_type"],
                b["cand_ids"],
                b["cand_len"],
                b["span_ends"],
                b["neg_cand_ids"],
                b["target_pos_idx"],
                b["stat_features"],
            )
            all_logits.append(out["qual_logits"].cpu().numpy())
            all_hints.append(out["keep_hint"].cpu().numpy())
            # Full-vocabulary top-1 of the true target character on rows whose
            # candidate is the user's text.  The old 9-way metric was always
            # ~1.0 because the residual was added to the positive slot only.
            good = b["quality_label"] == CLS_GOOD
            edge_pred = out["vocab_logits"].argmax(dim=-1)
            edge_correct += int(((edge_pred == out["pos_tok"]) & good).sum().item())
            edge_total += int(good.sum().item())
            q_pred = out["qual_logits"].argmax(dim=-1)
            qual_correct += int((q_pred == b["quality_label"]).sum().item())
            qual_total += q_pred.numel()
    return (
        np.concatenate(all_logits, axis=0),
        np.concatenate(all_hints, axis=0),
        edge_correct / max(1, edge_total),
        qual_correct / max(1, qual_total),
    )


def export_artifacts(
    model: SharedNeuralBrain,
    dev_ds: ShardDataset,
    dev_loader: DataLoader,
    vocab_meta: Dict[str, object],
    out_dir: str,
    device: torch.device,
) -> Dict[str, object]:
    os.makedirs(out_dir, exist_ok=True)
    model_cpu = model.cpu().eval()
    q_model, exported = make_quantized_model_copy(model_cpu)

    # Evaluate both FP32 and deployment-precision INT8-dequantized logits on dev_calib
    fp32_logits, _, fp32_edge_acc, fp32_qual_acc = evaluate_logits(model_cpu, dev_loader, torch.device("cpu"))
    q_logits, q_hints, q_edge_acc, q_qual_acc = evaluate_logits(q_model, dev_loader, torch.device("cpu"))
    quant_mae = float(np.mean(np.abs(fp32_logits - q_logits)))

    # Deterministic golden probe input (first 4 dev samples, verified bit-exact on Rust scalar/SIMD)
    n_probe = min(4, len(dev_ds))
    probe_items = [dev_ds[i] for i in range(n_probe)]
    pb = {k: torch.stack([it[k] for it in probe_items], dim=0) for k in probe_items[0]}
    with torch.no_grad():
        p_out = q_model(
            pb["key_bytes"],
            pb["key_len"],
            pb["ctx_ids"],
            pb["ctx_len"],
            pb["ctx_type"],
            pb["cand_ids"],
            pb["cand_len"],
            pb["span_ends"],
            pb["neg_cand_ids"],
            pb["target_pos_idx"],
            pb["stat_features"],
        )
    probe_edge_i32 = np.round(p_out["edge_logits"].numpy() * SCORE_SCALE).astype(np.int32)
    probe_qual_f32 = p_out["qual_logits"].numpy().astype(np.float32)

    # Pack LYN1 tensor list (weights + scales + golden probes)
    lyn_tensors: List[Tuple[str, int, Tuple[int, ...], bytes]] = []
    for name, (arr, scales) in exported.items():
        short_name = name.replace(".weight", ".w").replace(".bias", ".b")
        if len(short_name) > 30:
            short_name = hashlib.sha1(name.encode()).hexdigest()[:16]
        if arr.dtype == np.int8:
            lyn_tensors.append((short_name, DTYPE_INT8, tuple(arr.shape), arr.tobytes()))
            lyn_tensors.append((f"{short_name}.s", DTYPE_FLOAT32, tuple(scales.shape), scales.tobytes()))
        else:
            f32 = arr.astype(np.float32)
            lyn_tensors.append((short_name, DTYPE_FLOAT32, tuple(f32.shape), f32.tobytes()))

    # Append golden probes into LYN1 so Rust loader can verify scalar/SIMD output bit-for-bit
    lyn_tensors.append(("probe.key_bytes", DTYPE_INT8, tuple(pb["key_bytes"].numpy().astype(np.int8).shape), pb["key_bytes"].numpy().astype(np.int8).tobytes()))
    lyn_tensors.append(("probe.ctx_ids", DTYPE_UINT16, tuple(pb["ctx_ids"].numpy().astype(np.uint16).shape), pb["ctx_ids"].numpy().astype(np.uint16).tobytes()))
    lyn_tensors.append(("probe.edge_i32", DTYPE_INT32, tuple(probe_edge_i32.shape), probe_edge_i32.tobytes()))
    lyn_tensors.append(("probe.qual_f32", DTYPE_FLOAT32, tuple(probe_qual_f32.shape), probe_qual_f32.tobytes()))

    tok_digest = bytes.fromhex(str(vocab_meta["tokenizer_digest_sha256"]))
    feat_schema_digest = hashlib.sha256(b"v1_shared_brain_feat_schema_16d_r6_ctx96").digest()
    # Provisional pre-calibration digest (updated & signed by calibrate_g3.py)
    provisional_cal_digest = hashlib.sha256(
        b"v1_provisional_pre_calib:" + tok_digest + probe_qual_f32.tobytes()
    ).digest()
    cal_u32 = calibration_u32_from_digest(provisional_cal_digest)

    lyn1_path = os.path.join(out_dir, "shared_brain.lyn1")
    lyn1_sha = write_lyn1(
        lyn1_path,
        lyn_tensors,
        tokenizer_digest=tok_digest,
        feature_schema_digest=feat_schema_digest,
        calibration_digest=provisional_cal_digest,
        ops_mask=ALL_NEURAL_OPS,
        right_keys=RIGHT_KEYS_WINDOW,
        score_scale=SCORE_SCALE,
    )

    # Export exact Stage 3 Rust `Language::probe` 20-byte section-28 binary
    key_scale = float(exported["key_emb.weight"][1].mean())
    if not math.isfinite(key_scale) or key_scale <= 0.0:
        key_scale = 0.03125
    sec28_bytes = pack_section28_probe(scale=key_scale, x=7, calibration_u32=cal_u32, ops=1)
    assert verify_section28_probe(sec28_bytes, ops=1, calibration_u32=cal_u32)
    sec28_path = os.path.join(out_dir, "section28_probe.bin")
    with open(sec28_path, "wb") as f:
        f.write(sec28_bytes)

    # Export exact Stage 3 Rust `brain_neural.rs::NeuralBrain::load` 7-byte compat payload
    # Distill signed i8 surrogate (a, b, c) from trained key_emb/conv1 magnitudes
    w_key = model_cpu.key_emb.weight.detach().numpy()
    a_i8 = int(np.clip(round(float(np.mean(np.abs(w_key))) * 120.0), 1, 64))
    b_i8 = int(np.clip(round(float(np.mean(w_key)) * 100.0), -32, 32))
    c_i8 = int(np.clip(round(float(np.std(model_cpu.edge_res_fc2.weight.detach().numpy())) * 120.0), 1, 64))
    compat7_bytes = pack_brain_neural_compat7(a_i8, b_i8, c_i8)
    ok7, probe_val7 = verify_brain_neural_compat7(compat7_bytes)
    assert ok7
    compat7_path = os.path.join(out_dir, "brain_neural_compat7.bin")
    with open(compat7_path, "wb") as f:
        f.write(compat7_bytes)

    # Save deployment-precision dev_calib logits & metadata for calibrate_g3.py
    dev_logits_path = os.path.join(out_dir, "dev_logits.npz")
    np.savez_compressed(
        dev_logits_path,
        neural_logits_q=q_logits.astype(np.float32),
        neural_logits_fp32=fp32_logits.astype(np.float32),
        neural_keep_hint=q_hints.astype(np.float32),
        stat_features=dev_ds.data["stat_features"].astype(np.float32),
        quality_label=dev_ds.data["quality_label"].astype(np.uint8),
        bucket_id=dev_ds.data["bucket_id"].astype(np.uint32),
        cand_len=dev_ds.data["cand_len"].astype(np.uint8),
        view_type=dev_ds.data["view_type"].astype(np.uint8),
        has_2char_prefix=dev_ds.data["has_2char_prefix"].astype(np.uint8),
        cluster_hash=dev_ds.data["cluster_hash"].astype(np.uint32),
    )

    n_params = sum(p.numel() for p in model_cpu.parameters())
    manifest = {
        "format": "v1_shared_neural_brain",
        "param_count": n_params,
        "architecture": {
            "vocab_size": model.vocab_size,
            "d_model": model.d_model,
            "d_ctx": model.d_ctx,
            "d_key": model.d_key,
            "dependency": f"RightKeys({RIGHT_KEYS_WINDOW})",
            "score_scale": SCORE_SCALE,
            "ops_mask": ALL_NEURAL_OPS,
            "tensor_contract": "v1-rust-fixed-2026-12",
            "rust_compatible": bool(
                model.d_model == RUST_V1_PROFILE["d_model"]
                and model.d_ctx == RUST_V1_PROFILE["d_ctx"]
                and model.d_key == RUST_V1_PROFILE["d_key"]
                and model.stat_dim == RUST_V1_PROFILE["stat_dim"]
                and model.vocab_size == RUST_V1_PROFILE["vocab_size"]
            ),
        },
        "digests": {
            "tokenizer_sha256": tok_digest.hex(),
            "feature_schema_sha256": feat_schema_digest.hex(),
            "calibration_sha256": provisional_cal_digest.hex(),
            "calibration_u32": cal_u32,
            "shared_brain_lyn1_sha256": lyn1_sha.hex(),
            "section28_probe_sha256": sha256_file(sec28_path),
            "brain_neural_compat7_sha256": sha256_file(compat7_path),
        },
        "files": {
            "shared_brain_lyn1": {"path": "shared_brain.lyn1", "bytes": os.path.getsize(lyn1_path)},
            "section28_probe": {"path": "section28_probe.bin", "bytes": len(sec28_bytes)},
            "brain_neural_compat7": {"path": "brain_neural_compat7.bin", "bytes": len(compat7_bytes)},
            "dev_logits": {"path": "dev_logits.npz", "bytes": os.path.getsize(dev_logits_path)},
        },
        "dev_metrics": {
            "fp32_edge_top1": round(fp32_edge_acc, 4),
            "int8_edge_top1": round(q_edge_acc, 4),
            "fp32_qual_acc": round(fp32_qual_acc, 4),
            "int8_qual_acc": round(q_qual_acc, 4),
            "quant_logit_mae": round(quant_mae, 6),
        },
        "rust_compat_probes": {
            "section28_probe_ok": True,
            "section28_scale_f32": key_scale,
            "compat7_weights_i8": [a_i8, b_i8, c_i8],
            "compat7_probe_at_7": probe_val7,
        },
    }
    with open(os.path.join(out_dir, "brain_manifest.json"), "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, ensure_ascii=False)
    return manifest


def main() -> int:
    p = argparse.ArgumentParser(description="Train & export V1 Shared Neural Brain (1M-3M params).")
    p.add_argument("--shards-dir", required=True)
    p.add_argument("--out-dir", required=True)
    p.add_argument("--epochs", type=int, default=6)
    p.add_argument("--batch-size", type=int, default=512)
    p.add_argument("--grad-accum", type=int, default=1)
    p.add_argument("--lr", type=float, default=2e-3)
    p.add_argument("--weight-decay", type=float, default=1e-2)
    p.add_argument("--d-model", type=int, default=128)
    p.add_argument("--d-ctx", type=int, default=96)
    p.add_argument("--d-key", type=int, default=64)
    p.add_argument("--seed", type=int, default=20261219)
    p.add_argument("--device", default="auto", choices=["auto", "cpu", "cuda"])
    p.add_argument("--amp", action="store_true", help="Enable fp16 AMP on CUDA")
    p.add_argument("--num-workers", type=int, default=0)
    args = p.parse_args()

    t0 = time.time()
    torch.manual_seed(args.seed)
    np.random.seed(args.seed)

    with open(os.path.join(args.shards_dir, "shard_manifest.json"), "r", encoding="utf-8") as f:
        s_manifest = json.load(f)
    if s_manifest.get("format") != "v2_gpu_shards_npz_terminal_utility":
        raise SystemExit(
            "incompatible shard manifest: regenerate with export_shards.py v2 "
            "so terminal utility and observed same-key negatives are present"
        )
    with open(os.path.join(args.shards_dir, "vocab.json"), "r", encoding="utf-8") as f:
        vocab_meta = json.load(f)

    train_paths = [os.path.join(args.shards_dir, s) for s in s_manifest["train"]["shards"]]
    dev_paths = [os.path.join(args.shards_dir, s) for s in s_manifest["dev_calib"]["shards"]]

    train_ds = ShardDataset(train_paths)
    dev_ds = ShardDataset(dev_paths)

    device = torch.device(
        "cuda" if (args.device == "cuda" or (args.device == "auto" and torch.cuda.is_available())) else "cpu"
    )
    use_amp = bool(args.amp and device.type == "cuda")

    train_loader = DataLoader(
        train_ds,
        batch_size=min(args.batch_size, len(train_ds)),
        shuffle=True,
        num_workers=args.num_workers,
        pin_memory=(device.type == "cuda"),
    )
    dev_loader = DataLoader(
        dev_ds,
        batch_size=min(args.batch_size, len(dev_ds)),
        shuffle=False,
        num_workers=args.num_workers,
    )

    model = SharedNeuralBrain(
        vocab_size=int(vocab_meta["vocab_size"]),
        d_model=args.d_model,
        d_ctx=args.d_ctx,
        d_key=args.d_key,
    ).to(device)

    compatible = (
        model.d_model == RUST_V1_PROFILE["d_model"]
        and model.d_ctx == RUST_V1_PROFILE["d_ctx"]
        and model.d_key == RUST_V1_PROFILE["d_key"]
        and model.stat_dim == RUST_V1_PROFILE["stat_dim"]
        and model.vocab_size == RUST_V1_PROFILE["vocab_size"]
    )
    if not compatible:
        raise SystemExit(
            "requested dimensions are experimental and cannot be exported as a Rust V1 bundle. "
            "Add a new Rust tensor profile before training a wider deployment model."
        )

    n_params = sum(p.numel() for p in model.parameters())
    print(
        f"[train_shared_brain] device={device} amp={use_amp} params={n_params:,} "
        f"train={len(train_ds)} dev_calib={len(dev_ds)} epochs={args.epochs}"
    )

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=args.weight_decay)
    total_steps = max(1, args.epochs * len(train_loader))
    scheduler = torch.optim.lr_scheduler.CosineAnnealingLR(optimizer, T_max=total_steps)
    scaler = torch.amp.GradScaler("cuda", enabled=use_amp)

    # Extra class weight on Junk (index 2) to strongly penalize false-positive junk before G3 calibration
    qual_weights = torch.tensor([1.0, 1.2, 2.5], dtype=torch.float32, device=device)

    for epoch in range(1, args.epochs + 1):
        model.train()
        running_loss = 0.0
        steps = 0
        optimizer.zero_grad(set_to_none=True)
        for step_idx, batch in enumerate(train_loader, 1):
            b = {k: v.to(device, non_blocking=True) for k, v in batch.items()}
            with torch.amp.autocast("cuda", enabled=use_amp):
                out = model(
                    b["key_bytes"],
                    b["key_len"],
                    b["ctx_ids"],
                    b["ctx_len"],
                    b["ctx_type"],
                    b["cand_ids"],
                    b["cand_len"],
                    b["span_ends"],
                    b["neg_cand_ids"],
                    b["target_pos_idx"],
                    b["stat_features"],
                )
                # 1. Edge ranking loss == the deployed per-character term.
                # Runtime adds log softmax over the whole vocabulary of the
                # character at its own reading end (brain_neural.rs
                # `char_term`).  Train exactly that quantity with full
                # softmax cross-entropy, only on rows whose candidate is the
                # user's text.  Competitor / junk rows carry no character
                # target and only supervise the quality head.  The previous
                # 9-way loss added the residual to the positive slot only
                # (label leak, unbounded per-character bonus at runtime) and
                # the reversed hinge pushed target characters from OTHER
                # positions above the competitor, blurring position.
                pos_ambig = b["ambiguous_mask"].gather(1, b["target_pos_idx"].unsqueeze(1)).squeeze(1)
                edge_weight = torch.where(pos_ambig > 0.5, 0.5, 1.0)
                vocab_logits = out["vocab_logits"].float()
                edge_ce = F.cross_entropy(vocab_logits, out["pos_tok"], reduction="none")
                good = (b["quality_label"] == CLS_GOOD).float()
                loss_edge = (good * edge_ce * edge_weight).sum() / good.sum().clamp(min=1.0)
                # Self-normalization (log Z -> 0).  Rust computes the exact
                # partition, so this is not needed for correctness; it makes
                # a later term revision that skips the partition cheap to audit.
                log_z = torch.logsumexp(vocab_logits, dim=-1)
                loss_edge = loss_edge + 0.1 * (good * log_z.pow(2)).sum() / good.sum().clamp(min=1.0)
                # The residual is unused by the deployed ranking term; keep it
                # near zero so the frozen probe view stays well conditioned.
                loss_edge = loss_edge + 1e-3 * out["learned_res"].float().pow(2).mean()

                # 2. Keep-hint regression loss for pre-pruning beam retention
                loss_hint = F.smooth_l1_loss(out["keep_hint"], b["keep_hint_target"])

                # Terminal utility is a first-class target.  Previously z[3]
                # was exported as random, unconstrained noise because no loss
                # reached it.  This target is derived from observed candidate
                # quality and continuation safety, so the terminal head learns
                # a useful ranking signal before strict calibration.
                loss_terminal = F.smooth_l1_loss(
                    torch.tanh(out["terminal_score"]), b["terminal_target"]
                )

                # 3. Calibrated 3-class Good / Other / Junk quality head loss
                loss_qual = F.cross_entropy(out["qual_logits"], b["quality_label"], weight=qual_weights)

                loss = (
                    loss_edge + 0.35 * loss_hint + 0.45 * loss_terminal + 1.25 * loss_qual
                ) / args.grad_accum

            scaler.scale(loss).backward()
            if step_idx % args.grad_accum == 0 or step_idx == len(train_loader):
                scaler.unscale_(optimizer)
                torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0)
                scaler.step(optimizer)
                scaler.update()
                optimizer.zero_grad(set_to_none=True)
            scheduler.step()
            running_loss += float(loss.item() * args.grad_accum)
            steps += 1

        _, _, dev_edge_acc, dev_qual_acc = evaluate_logits(model, dev_loader, device)
        print(
            f"  epoch {epoch}/{args.epochs} | loss={running_loss / max(1, steps):.4f} "
            f"| dev_edge_top1={dev_edge_acc:.4f} | dev_qual_acc={dev_qual_acc:.4f}"
        )

    manifest = export_artifacts(model, dev_ds, dev_loader, vocab_meta, args.out_dir, device)
    elapsed = round(time.time() - t0, 2)
    print(
        f"[train_shared_brain] exported in {elapsed}s -> {args.out_dir}/shared_brain.lyn1 "
        f"({manifest['files']['shared_brain_lyn1']['bytes'] / (1024 * 1024):.2f} MiB, "
        f"quant_mae={manifest['dev_metrics']['quant_logit_mae']:.5f})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
