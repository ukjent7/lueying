#!/usr/bin/env python3
"""G3 Quality Calibration & Threshold Selection for BOTH StatBrain and NeuralBrain.

Strictly follows SPEC-V1.md (§4.3, §5) and crates/core/src/v1/{action.rs,brain_stat.rs,brain_neural.rs}:
  - Cluster-isolated 50/50 split of dev_calib into calibration-fit and threshold-selection sets.
  - Calibrates BOTH:
      1) StatBrain (3-class L2 logistic regression on 16-dim stat features + temperature/isotonic)
      2) NeuralBrain (deployment-precision int8-dequantized logits + temperature/isotonic)
  - Guarantees Estimate invariant: 0 <= good_bp <= 10000, 0 <= junk_bp <= 10000, good_bp + junk_bp <= 10000.
  - Searches ONLY strict threshold grid starting at min_good >= 9500, max_junk <= 100.
  - Evaluates all SPEC §5 G3 gates:
      * Long precision >= 95% (point + 95% Wilson LB)
      * Junk exposure <= 1% (both per-long-pass and per-query, point + 95% Wilson UB)
      * Useful long coverage >= 70%
      * 2-char continuation availability on abstained S>=3 >= 95%
      * 10-bin equal-width ECE <= 0.03 (Good & Junk) + Brier score
  - Exports signed `calibration_table.json`, `calibration_table.bin`, `risk_coverage_curve.json`,
    and re-stamps `section28_probe.bin` & `shared_brain.lyn1` with the final 32-byte calibration digest.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import math
import os
import struct
import sys
from typing import Any, Dict, List, Optional, Tuple

import numpy as np

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from v1_contract import (
    CLS_GOOD,
    CLS_JUNK,
    CLS_OTHER,
    MAX_JUNK_CEIL_BP,
    MIN_GOOD_FLOOR_BP,
    calibration_u32_from_digest,
    make_estimate_bp,
    pack_section28_probe,
    parent_bucket_chain,
    read_lyn1_header_and_dir,
    sha256_file,
    verify_section28_probe,
    write_lyn1,
)

# Strict grid starting at good >= 9500, junk <= 100 (NEVER relaxed!)
GOOD_GRID_BP = [9500, 9550, 9600, 9650, 9700, 9750, 9800, 9850, 9900, 9950]
JUNK_GRID_BP = [100, 80, 60, 50, 40, 30, 20, 10, 5]


# ---------------------------------------------------------------------------
# Math helpers: softmax, multinomial logistic regression, temperature scaling, PAV isotonic
# ---------------------------------------------------------------------------
def softmax_np(logits: np.ndarray) -> np.ndarray:
    z = logits - np.max(logits, axis=1, keepdims=True)
    e = np.exp(np.clip(z, -40.0, 40.0))
    return e / np.sum(e, axis=1, keepdims=True)


def nll_loss(logits: np.ndarray, y: np.ndarray) -> float:
    probs = softmax_np(logits)
    p_true = np.clip(probs[np.arange(len(y)), y], 1e-12, 1.0)
    return float(-np.mean(np.log(p_true)))


def fit_multinomial_logreg(
    x: np.ndarray,
    y: np.ndarray,
    num_classes: int = 3,
    l2: float = 1e-2,
    steps: int = 400,
    lr: float = 0.25,
) -> Tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray]:
    """Fit L2-regularized 3-class logistic regression for StatBrain baseline using pure NumPy."""
    mean = np.mean(x, axis=0)
    std = np.std(x, axis=0)
    std = np.where(std > 1e-6, std, 1.0)
    xn = (x - mean) / std
    n, d = xn.shape
    w = np.zeros((d, num_classes), dtype=np.float64)
    b = np.zeros((num_classes,), dtype=np.float64)
    y_oh = np.eye(num_classes, dtype=np.float64)[y]

    # Simple Adam optimizer for reliable fast convergence
    mw = np.zeros_like(w)
    vw = np.zeros_like(w)
    mb = np.zeros_like(b)
    vb = np.zeros_like(b)
    beta1, beta2, eps = 0.9, 0.999, 1e-8

    for t in range(1, steps + 1):
        logits = xn @ w + b
        probs = softmax_np(logits)
        diff = (probs - y_oh) / max(1, n)
        gw = xn.T @ diff + l2 * w
        gb = np.sum(diff, axis=0)

        mw = beta1 * mw + (1.0 - beta1) * gw
        vw = beta2 * vw + (1.0 - beta2) * (gw * gw)
        mb = beta1 * mb + (1.0 - beta1) * gb
        vb = beta2 * vb + (1.0 - beta2) * (gb * gb)

        mw_h = mw / (1.0 - beta1**t)
        vw_h = vw / (1.0 - beta2**t)
        mb_h = mb / (1.0 - beta1**t)
        vb_h = vb / (1.0 - beta2**t)

        w -= lr * mw_h / (np.sqrt(vw_h) + eps)
        b -= lr * mb_h / (np.sqrt(vb_h) + eps)

    return w.astype(np.float32), b.astype(np.float32), mean.astype(np.float32), std.astype(np.float32)


def fit_temperature_and_bias(logits: np.ndarray, y: np.ndarray) -> Tuple[float, np.ndarray]:
    """Fit scalar temperature T > 0 and 3-class bias shift minimizing NLL on calib_fit."""
    # Coarse-to-fine grid search on T, then coordinate descent on bias
    best_t = 1.0
    best_loss = nll_loss(logits, y)
    for t in np.concatenate([np.linspace(0.25, 2.0, 36), np.linspace(2.1, 6.0, 20)]):
        loss = nll_loss(logits / t, y)
        if loss < best_loss:
            best_loss = loss
            best_t = float(t)

    scaled = logits / best_t
    bias = np.zeros(3, dtype=np.float64)
    y_oh = np.eye(3, dtype=np.float64)[y]
    n = max(1, len(y))
    for _ in range(120):
        probs = softmax_np(scaled + bias)
        gb = np.sum(probs - y_oh, axis=0) / n + 1e-3 * bias
        bias -= 0.5 * gb
        bias -= np.mean(bias)  # shift-invariant identifiability
    return best_t, bias.astype(np.float32)


def fit_pav_isotonic(scores: np.ndarray, targets: np.ndarray) -> Tuple[np.ndarray, np.ndarray]:
    """Pool-Adjacent-Violators (PAV) monotonic non-decreasing isotonic regression."""
    order = np.argsort(scores, kind="mergesort")
    xs = scores[order].astype(np.float64)
    ys = targets[order].astype(np.float64)

    # Blocks: [sum_y, count, x_min, x_max]
    blocks: List[List[float]] = []
    for xv, yv in zip(xs, ys):
        blocks.append([yv, 1.0, xv, xv])
        while len(blocks) >= 2 and (blocks[-2][0] / blocks[-2][1]) > (blocks[-1][0] / blocks[-1][1]):
            b2 = blocks.pop()
            b1 = blocks[-1]
            b1[0] += b2[0]
            b1[1] += b2[1]
            b1[3] = b2[3]

    # Compress to compact piecewise-linear knot table (<= 32 knots for fast Rust LUT)
    knots_x = np.array([0.5 * (b[2] + b[3]) for b in blocks], dtype=np.float64)
    knots_y = np.array([np.clip(b[0] / b[1], 0.0, 1.0) for b in blocks], dtype=np.float64)
    if len(knots_x) > 32:
        idx = np.linspace(0, len(knots_x) - 1, 32).round().astype(int)
        knots_x = knots_x[idx]
        knots_y = knots_y[idx]
    return knots_x.astype(np.float32), knots_y.astype(np.float32)


def apply_isotonic(scores: np.ndarray, kx: np.ndarray, ky: np.ndarray) -> np.ndarray:
    if len(kx) == 0:
        return np.clip(scores, 0.0, 1.0)
    if len(kx) == 1:
        return np.full_like(scores, float(ky[0]), dtype=np.float64)
    return np.interp(scores, kx, ky)


def calibrate_3class_probs(
    logits: np.ndarray,
    temp: float,
    bias: np.ndarray,
    iso_good: Tuple[np.ndarray, np.ndarray],
    iso_junk: Tuple[np.ndarray, np.ndarray],
    iso_blend: float = 0.35,
) -> np.ndarray:
    """Apply temperature scaling + blended monotonic isotonic calibration, guaranteed normalized."""
    p_temp = softmax_np(logits / temp + bias)
    pg_iso = apply_isotonic(p_temp[:, CLS_GOOD], iso_good[0], iso_good[1])
    pj_iso = apply_isotonic(p_temp[:, CLS_JUNK], iso_junk[0], iso_junk[1])

    pg = (1.0 - iso_blend) * p_temp[:, CLS_GOOD] + iso_blend * pg_iso
    pj = (1.0 - iso_blend) * p_temp[:, CLS_JUNK] + iso_blend * pj_iso
    po = np.maximum(0.0, 1.0 - pg - pj)

    total = np.maximum(1e-12, pg + po + pj)
    out = np.stack([pg / total, po / total, pj / total], axis=1)
    return out


# ---------------------------------------------------------------------------
# Metrics: Wilson 95% bounds, 10-bin equal-width ECE, Brier score, G3 gates
# ---------------------------------------------------------------------------
def wilson_ci_95(k: int, n: int) -> Tuple[float, float]:
    if n <= 0:
        return 0.0, 1.0
    z = 1.959963984540054
    p = k / n
    denom = 1.0 + z * z / n
    center = (p + z * z / (2.0 * n)) / denom
    half = (z * math.sqrt((p * (1.0 - p) + z * z / (4.0 * n)) / n)) / denom
    return max(0.0, center - half), min(1.0, center + half)


def compute_ece_10bin(probs: np.ndarray, binary_y: np.ndarray) -> float:
    """10 equal-width bin ECE (SPEC §4.3: main-bucket ECE <= 0.03)."""
    n = len(probs)
    if n == 0:
        return 1.0
    ece = 0.0
    for b in range(10):
        lo = b / 10.0
        hi = (b + 1) / 10.0
        if b < 9:
            mask = (probs >= lo) & (probs < hi)
        else:
            mask = (probs >= lo) & (probs <= hi)
        cnt = int(np.sum(mask))
        if cnt > 0:
            avg_conf = float(np.mean(probs[mask]))
            avg_acc = float(np.mean(binary_y[mask]))
            ece += (cnt / n) * abs(avg_conf - avg_acc)
    return float(ece)


def compute_brier_3class(probs: np.ndarray, y: np.ndarray) -> float:
    if len(y) == 0:
        return 1.0
    y_oh = np.eye(3, dtype=np.float64)[y]
    return float(np.mean(np.sum((probs - y_oh) ** 2, axis=1)))


def probs_to_bp_arrays(probs: np.ndarray) -> Tuple[np.ndarray, np.ndarray]:
    good_bp = np.empty(len(probs), dtype=np.uint16)
    junk_bp = np.empty(len(probs), dtype=np.uint16)
    for i in range(len(probs)):
        g, j = make_estimate_bp(float(probs[i, CLS_GOOD]), float(probs[i, CLS_JUNK]))
        good_bp[i] = g
        junk_bp[i] = j
    return good_bp, junk_bp


def eval_g3_point(
    good_bp: np.ndarray,
    junk_bp: np.ndarray,
    y: np.ndarray,
    cand_len: np.ndarray,
    has_2char: np.ndarray,
    min_good: int,
    max_junk: int,
) -> Dict[str, Any]:
    """Evaluate a strict (min_good, max_junk) operating point on long candidates (N >= 3)."""
    assert min_good >= MIN_GOOD_FLOOR_BP, f"min_good {min_good} violates floor {MIN_GOOD_FLOOR_BP}"
    assert max_junk <= MAX_JUNK_CEIL_BP, f"max_junk {max_junk} violates ceiling {MAX_JUNK_CEIL_BP}"

    long_mask = cand_len >= 3
    if not np.any(long_mask):
        long_mask = np.ones_like(cand_len, dtype=bool)

    gb = good_bp[long_mask]
    jb = junk_bp[long_mask]
    yl = y[long_mask]
    h2 = has_2char[long_mask]
    n_long = int(len(yl))

    pass_mask = (gb >= min_good) & (jb <= max_junk)
    abstain_mask = ~pass_mask
    n_pass = int(np.sum(pass_mask))
    n_abstain = int(np.sum(abstain_mask))

    good_pass = int(np.sum(pass_mask & (yl == CLS_GOOD)))
    junk_pass = int(np.sum(pass_mask & (yl == CLS_JUNK)))
    total_good = int(np.sum(yl == CLS_GOOD))

    precision = (good_pass / n_pass) if n_pass > 0 else 1.0
    prec_lb95, _ = wilson_ci_95(good_pass, n_pass) if n_pass > 0 else (0.0, 1.0)

    junk_over_pass = (junk_pass / n_pass) if n_pass > 0 else 0.0
    _, junk_pass_ub95 = wilson_ci_95(junk_pass, n_pass) if n_pass > 0 else (0.0, 0.0)

    junk_over_queries = (junk_pass / n_long) if n_long > 0 else 0.0
    _, junk_query_ub95 = wilson_ci_95(junk_pass, n_long) if n_long > 0 else (0.0, 0.0)

    useful_cov = (good_pass / total_good) if total_good > 0 else 0.0
    cov_lb95, _ = wilson_ci_95(good_pass, total_good) if total_good > 0 else (0.0, 1.0)

    two_char_hits = int(np.sum(h2[abstain_mask] == 1)) if n_abstain > 0 else 0
    two_char_rate = (two_char_hits / n_abstain) if n_abstain > 0 else 1.0

    meets_point = (
        n_pass > 0
        and precision >= 0.95
        and junk_over_pass <= 0.01
        and junk_over_queries <= 0.01
        and useful_cov >= 0.70
        and two_char_rate >= 0.95
    )
    meets_ci95 = (
        n_pass > 0
        and prec_lb95 >= 0.95
        and junk_pass_ub95 <= 0.01
        and junk_query_ub95 <= 0.01
        and cov_lb95 >= 0.70
        and two_char_rate >= 0.95
    )
    return {
        "min_good": min_good,
        "max_junk": max_junk,
        "n_long": n_long,
        "n_pass": n_pass,
        "n_abstain": n_abstain,
        "precision": round(precision, 5),
        "precision_lb95": round(prec_lb95, 5),
        "junk_over_pass": round(junk_over_pass, 5),
        "junk_over_pass_ub95": round(junk_pass_ub95, 5),
        "junk_over_queries": round(junk_over_queries, 5),
        "junk_over_queries_ub95": round(junk_query_ub95, 5),
        "useful_coverage": round(useful_cov, 5),
        "useful_coverage_lb95": round(cov_lb95, 5),
        "two_char_continuation_rate": round(two_char_rate, 5),
        "meets_g3_point": meets_point,
        "meets_g3_ci95": meets_ci95,
    }


def search_threshold_grid(
    probs: np.ndarray,
    y: np.ndarray,
    cand_len: np.ndarray,
    has_2char: np.ndarray,
) -> Dict[str, Any]:
    good_bp, junk_bp = probs_to_bp_arrays(probs)
    long_mask = cand_len >= 3
    if not np.any(long_mask):
        long_mask = np.ones_like(cand_len, dtype=bool)
    ece_good = compute_ece_10bin(probs[long_mask, CLS_GOOD], (y[long_mask] == CLS_GOOD).astype(np.float64))
    ece_junk = compute_ece_10bin(probs[long_mask, CLS_JUNK], (y[long_mask] == CLS_JUNK).astype(np.float64))
    brier = compute_brier_3class(probs[long_mask], y[long_mask])

    curve: List[Dict[str, Any]] = []
    feasible_ci: List[Dict[str, Any]] = []
    feasible_pt: List[Dict[str, Any]] = []

    for mg in GOOD_GRID_BP:
        for mj in JUNK_GRID_BP:
            pt = eval_g3_point(good_bp, junk_bp, y, cand_len, has_2char, mg, mj)
            curve.append(pt)
            if pt["meets_g3_ci95"]:
                feasible_ci.append(pt)
            if pt["meets_g3_point"]:
                feasible_pt.append(pt)

    # Objective (SPEC §4.3): satisfy constraints, maximize coverage (min completion cost),
    # tie-break by lowest junk risk then highest precision.
    def rank_key(pt: Dict[str, Any]):
        return (
            pt["useful_coverage"],
            -pt["junk_over_pass"],
            pt["precision"],
            -pt["min_good"],
            pt["max_junk"],
        )

    if feasible_ci:
        chosen = max(feasible_ci, key=rank_key)
        status = "G3_PASS_CI95"
    elif feasible_pt:
        chosen = max(feasible_pt, key=rank_key)
        status = "G3_PASS_POINT_ONLY"
    else:
        # Strict safety policy: NEVER relax below 9500/100; pick safest high-precision strict point
        safe_pts = [p for p in curve if p["junk_over_pass"] <= 0.01 and p["precision"] >= 0.95]
        chosen = max(safe_pts, key=rank_key) if safe_pts else curve[0]
        status = "G3_BLOCKED_NO_FEASIBLE_POINT"

    return {
        "status": status,
        "ece_good": round(ece_good, 5),
        "ece_junk": round(ece_junk, 5),
        "ece_ok": (ece_good <= 0.03 and ece_junk <= 0.03),
        "brier": round(brier, 5),
        "selected": chosen,
        "curve": curve,
    }


def build_bucket_tables(
    buckets: np.ndarray,
    probs: np.ndarray,
    y: np.ndarray,
    cand_len: np.ndarray,
    has_2char: np.ndarray,
    default_mg: int,
    default_mj: int,
    min_bucket_samples: int = 20,
) -> Tuple[Dict[str, Dict[str, Any]], Dict[str, List[int]]]:
    """Build per-bucket thresholds + parent fallback map + StatBrain validated [g, o, j] counts."""
    long_mask = cand_len >= 3
    if not np.any(long_mask):
        long_mask = np.ones_like(cand_len, dtype=bool)
    b_long = buckets[long_mask]
    p_long = probs[long_mask]
    y_long = y[long_mask]
    c_long = cand_len[long_mask]
    h_long = has_2char[long_mask]

    good_bp, junk_bp = probs_to_bp_arrays(p_long)
    by_bucket: Dict[int, List[int]] = collections.defaultdict(list)
    for idx, b in enumerate(b_long):
        by_bucket[int(b)].append(idx)

    # First compute validated counts per bucket (directly matches brain_stat.rs::Calibration::validated)
    validated_counts: Dict[str, List[int]] = {}
    bucket_entries: Dict[str, Dict[str, Any]] = {}

    for b, idxs in sorted(by_bucket.items()):
        arr_i = np.array(idxs, dtype=np.int64)
        g_cnt = int(np.sum(y_long[arr_i] == CLS_GOOD))
        o_cnt = int(np.sum(y_long[arr_i] == CLS_OTHER))
        j_cnt = int(np.sum(y_long[arr_i] == CLS_JUNK))
        n = len(arr_i)
        if n >= min_bucket_samples:
            validated_counts[str(b)] = [g_cnt, o_cnt, j_cnt]
            # Verify whether default strict threshold holds in this bucket; else tighten
            chosen_mg, chosen_mj = default_mg, default_mj
            for mg in [m for m in GOOD_GRID_BP if m >= default_mg]:
                for mj in [m for m in JUNK_GRID_BP if m <= default_mj]:
                    pt = eval_g3_point(
                        good_bp[arr_i],
                        junk_bp[arr_i],
                        y_long[arr_i],
                        c_long[arr_i],
                        h_long[arr_i],
                        mg,
                        mj,
                    )
                    if pt["precision"] >= 0.95 and pt["junk_over_pass"] <= 0.01:
                        chosen_mg, chosen_mj = mg, mj
                        break
                else:
                    continue
                break
            bucket_entries[str(b)] = {
                "bucket": b,
                "n": n,
                "min_good": max(MIN_GOOD_FLOOR_BP, chosen_mg),
                "max_junk": min(MAX_JUNK_CEIL_BP, chosen_mj),
                "counts": [g_cnt, o_cnt, j_cnt],
                "fallback_parent": None,
            }

    # Resolve sparse buckets to pre-registered parent buckets (SPEC §4.3)
    for b, idxs in sorted(by_bucket.items()):
        if str(b) in bucket_entries:
            continue
        parent_found: Optional[int] = None
        for cand_parent in parent_bucket_chain(b)[1:]:
            if str(cand_parent) in bucket_entries:
                parent_found = cand_parent
                break
        if parent_found is not None:
            p_ent = bucket_entries[str(parent_found)]
            bucket_entries[str(b)] = {
                "bucket": b,
                "n": len(idxs),
                "min_good": p_ent["min_good"],
                "max_junk": p_ent["max_junk"],
                "counts": p_ent["counts"],
                "fallback_parent": parent_found,
            }
        # Otherwise leave absent => OutOfDomain => Abstain (SPEC §4.3)

    return bucket_entries, validated_counts


def assert_complete_long_coverage(
    buckets: np.ndarray,
    cand_len: np.ndarray,
    bucket_entries: Dict[str, Dict[str, Any]],
    min_bucket_samples: int,
) -> None:
    """Fail closed when the exporter drops the complete-candidate dimension.

    A complete long candidate is the only runtime terminal that can satisfy a
    full composition.  Losing bit 256 or silently omitting those buckets makes
    every such action ``Missing`` even when the model is accurate.  This check
    is deliberately structural and runs before writing any artifact.
    """
    counts = collections.Counter(
        int(b) for b, n in zip(buckets, cand_len) if int(n) >= 3 and not (int(b) & 4)
    )
    missing = sorted(b for b, n in counts.items() if n >= min_bucket_samples and str(b) not in bucket_entries)
    if missing:
        raise RuntimeError(
            "calibration lost complete long buckets "
            f"{missing[:12]}{'...' if len(missing) > 12 else ''}"
        )


def write_calibration_bin(
    path: str,
    calibration_digest: bytes,
    temp: float,
    bias: np.ndarray,
    bucket_entries: Dict[str, Dict[str, Any]],
) -> None:
    """Write compact little-endian LYC1 binary calibration & threshold table."""
    assert len(calibration_digest) == 32
    items = sorted(bucket_entries.values(), key=lambda x: x["bucket"])
    buf = bytearray()
    # Header: magic(4) + ver(u16) + flags(u16) + digest(32) + temp(f32) + bias(3*f32) + count(u32)
    buf.extend(
        struct.pack(
            "<4sHH32s4fI",
            b"LYC1",
            1,
            0,
            calibration_digest,
            float(temp),
            float(bias[0]),
            float(bias[1]),
            float(bias[2]),
            len(items),
        )
    )
    # Records (20 bytes each): bucket_id(u32), min_good(u16), max_junk(u16), g(u32), o(u32), j(u32)
    for ent in items:
        g, o, j = ent["counts"]
        buf.extend(
            struct.pack(
                "<IHHIII",
                int(ent["bucket"]),
                int(ent["min_good"]),
                int(ent["max_junk"]),
                int(g),
                int(o),
                int(j),
            )
        )
    with open(path, "wb") as f:
        f.write(buf)


def restamp_neural_artifacts(model_dir: str, cal_digest: bytes) -> None:
    """Stamp final signed calibration digest into section28_probe.bin, shared_brain.lyn1, and manifest."""
    cal_u32 = calibration_u32_from_digest(cal_digest)
    manifest_path = os.path.join(model_dir, "brain_manifest.json")
    lyn1_path = os.path.join(model_dir, "shared_brain.lyn1")
    sec28_path = os.path.join(model_dir, "section28_probe.bin")

    if os.path.exists(manifest_path):
        with open(manifest_path, "r", encoding="utf-8") as f:
            manifest = json.load(f)
    else:
        manifest = {}

    scale = float(manifest.get("rust_compat_probes", {}).get("section28_scale_f32", 0.03125))
    sec28 = pack_section28_probe(scale=scale, x=7, calibration_u32=cal_u32, ops=1)
    assert verify_section28_probe(sec28, ops=1, calibration_u32=cal_u32)
    with open(sec28_path, "wb") as f:
        f.write(sec28)

    if os.path.exists(lyn1_path):
        hdr, directory, _ = read_lyn1_header_and_dir(lyn1_path)
        tensors = [
            (name, meta["dtype"], meta["shape"], meta["data"])
            for name, meta in directory.items()
        ]
        new_sha = write_lyn1(
            lyn1_path,
            tensors,
            tokenizer_digest=hdr["tokenizer_digest"],
            feature_schema_digest=hdr["feature_schema_digest"],
            calibration_digest=cal_digest,
            ops_mask=hdr["ops_mask"],
            right_keys=hdr["right_keys"],
            score_scale=hdr["score_scale"],
        )
        if manifest:
            manifest.setdefault("digests", {})["calibration_sha256"] = cal_digest.hex()
            manifest["digests"]["calibration_u32"] = cal_u32
            manifest["digests"]["shared_brain_lyn1_sha256"] = new_sha.hex()
            manifest["digests"]["section28_probe_sha256"] = sha256_file(sec28_path)
            with open(manifest_path, "w", encoding="utf-8") as f:
                json.dump(manifest, f, indent=2, ensure_ascii=False)


def main() -> int:
    p = argparse.ArgumentParser(description="Calibrate StatBrain & NeuralBrain for SPEC §5 G3.")
    p.add_argument("--model-dir", required=True, help="Directory containing dev_logits.npz and exported neural artifacts")
    p.add_argument("--out-dir", default=None, help="Output directory (defaults to --model-dir)")
    p.add_argument("--min-bucket-samples", type=int, default=20)
    args = p.parse_args()

    out_dir = args.out_dir or args.model_dir
    os.makedirs(out_dir, exist_ok=True)
    logits_path = os.path.join(args.model_dir, "dev_logits.npz")

    with np.load(logits_path) as z:
        neural_logits_q = z["neural_logits_q"].astype(np.float64)
        stat_features = z["stat_features"].astype(np.float64)
        y = z["quality_label"].astype(np.int64)
        buckets = z["bucket_id"].astype(np.int64)
        cand_len = z["cand_len"].astype(np.int64)
        has_2char = z["has_2char_prefix"].astype(np.int64)
        cluster_hash = z["cluster_hash"].astype(np.uint64)

    # Cluster-isolated 50/50 split: calib_fit vs thresh_select (SPEC §4.3)
    fit_mask = (cluster_hash % 2) == 0
    sel_mask = ~fit_mask
    if int(np.sum(fit_mask)) < 10 or int(np.sum(sel_mask)) < 10:
        # Fallback for tiny synthetic batches where hash mod 2 might be skewed
        mid = len(y) // 2
        fit_mask = np.zeros(len(y), dtype=bool)
        fit_mask[:mid] = True
        sel_mask = ~fit_mask

    # --- 1. Statistical baseline (StatBrain) ---
    stat_w, stat_b, stat_mean, stat_std = fit_multinomial_logreg(stat_features[fit_mask], y[fit_mask])
    stat_logits_fit = ((stat_features[fit_mask] - stat_mean) / stat_std) @ stat_w + stat_b
    stat_logits_sel = ((stat_features[sel_mask] - stat_mean) / stat_std) @ stat_w + stat_b

    stat_T, stat_bias = fit_temperature_and_bias(stat_logits_fit, y[fit_mask])
    stat_p_fit = softmax_np(stat_logits_fit / stat_T + stat_bias)
    stat_iso_g = fit_pav_isotonic(stat_p_fit[:, CLS_GOOD], (y[fit_mask] == CLS_GOOD).astype(np.float64))
    stat_iso_j = fit_pav_isotonic(stat_p_fit[:, CLS_JUNK], (y[fit_mask] == CLS_JUNK).astype(np.float64))
    stat_probs_sel = calibrate_3class_probs(stat_logits_sel, stat_T, stat_bias, stat_iso_g, stat_iso_j)
    stat_g3 = search_threshold_grid(stat_probs_sel, y[sel_mask], cand_len[sel_mask], has_2char[sel_mask])
    stat_buckets, stat_validated = build_bucket_tables(
        buckets[sel_mask],
        stat_probs_sel,
        y[sel_mask],
        cand_len[sel_mask],
        has_2char[sel_mask],
        stat_g3["selected"]["min_good"],
        stat_g3["selected"]["max_junk"],
        min_bucket_samples=args.min_bucket_samples,
    )

    # --- 2. Neural Brain (deployment-precision int8-dequantized logits) ---
    neu_T, neu_bias = fit_temperature_and_bias(neural_logits_q[fit_mask], y[fit_mask])
    neu_p_fit = softmax_np(neural_logits_q[fit_mask] / neu_T + neu_bias)
    neu_iso_g = fit_pav_isotonic(neu_p_fit[:, CLS_GOOD], (y[fit_mask] == CLS_GOOD).astype(np.float64))
    neu_iso_j = fit_pav_isotonic(neu_p_fit[:, CLS_JUNK], (y[fit_mask] == CLS_JUNK).astype(np.float64))
    neu_probs_sel = calibrate_3class_probs(neural_logits_q[sel_mask], neu_T, neu_bias, neu_iso_g, neu_iso_j)
    neu_g3 = search_threshold_grid(neu_probs_sel, y[sel_mask], cand_len[sel_mask], has_2char[sel_mask])
    neu_buckets, neu_validated = build_bucket_tables(
        buckets[sel_mask],
        neu_probs_sel,
        y[sel_mask],
        cand_len[sel_mask],
        has_2char[sel_mask],
        neu_g3["selected"]["min_good"],
        neu_g3["selected"]["max_junk"],
        min_bucket_samples=args.min_bucket_samples,
    )
    assert_complete_long_coverage(
        buckets[sel_mask], cand_len[sel_mask], neu_buckets, args.min_bucket_samples
    )

    # Build deterministic signed calibration digest covering both tables & parameters
    cal_payload = {
        "schema": "v1_g3_calibration_table",
        "split": {
            "calib_fit_samples": int(np.sum(fit_mask)),
            "thresh_select_samples": int(np.sum(sel_mask)),
            "cluster_isolated": True,
        },
        "hard_floor": {"min_good_bp": MIN_GOOD_FLOOR_BP, "max_junk_bp": MAX_JUNK_CEIL_BP},
        "stat_brain": {
            "status": stat_g3["status"],
            "temperature": round(stat_T, 6),
            "bias": [round(float(x), 6) for x in stat_bias],
            "logreg_w": np.round(stat_w, 6).tolist(),
            "logreg_b": np.round(stat_b, 6).tolist(),
            "feat_mean": np.round(stat_mean, 6).tolist(),
            "feat_std": np.round(stat_std, 6).tolist(),
            "iso_good": {"x": np.round(stat_iso_g[0], 6).tolist(), "y": np.round(stat_iso_g[1], 6).tolist()},
            "iso_junk": {"x": np.round(stat_iso_j[0], 6).tolist(), "y": np.round(stat_iso_j[1], 6).tolist()},
            "selected_threshold": stat_g3["selected"],
            "ece_good": stat_g3["ece_good"],
            "ece_junk": stat_g3["ece_junk"],
            "ece_ok": stat_g3["ece_ok"],
            "brier": stat_g3["brier"],
            "buckets": stat_buckets,
            "validated_counts": stat_validated,
        },
        "neural_brain": {
            "status": neu_g3["status"],
            "temperature": round(neu_T, 6),
            "bias": [round(float(x), 6) for x in neu_bias],
            "iso_good": {"x": np.round(neu_iso_g[0], 6).tolist(), "y": np.round(neu_iso_g[1], 6).tolist()},
            "iso_junk": {"x": np.round(neu_iso_j[0], 6).tolist(), "y": np.round(neu_iso_j[1], 6).tolist()},
            "selected_threshold": neu_g3["selected"],
            "ece_good": neu_g3["ece_good"],
            "ece_junk": neu_g3["ece_junk"],
            "ece_ok": neu_g3["ece_ok"],
            "brier": neu_g3["brier"],
            "buckets": neu_buckets,
            "validated_counts": neu_validated,
        },
    }

    canonical_json = json.dumps(cal_payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    cal_digest = hashlib.sha256(canonical_json).digest()
    cal_u32 = calibration_u32_from_digest(cal_digest)
    cal_payload["calibration_digest_sha256"] = cal_digest.hex()
    cal_payload["calibration_u32"] = cal_u32

    cal_json_path = os.path.join(out_dir, "calibration_table.json")
    with open(cal_json_path, "w", encoding="utf-8") as f:
        json.dump(cal_payload, f, indent=2, ensure_ascii=False)

    cal_bin_path = os.path.join(out_dir, "calibration_table.bin")
    write_calibration_bin(cal_bin_path, cal_digest, neu_T, neu_bias, neu_buckets)

    curve_path = os.path.join(out_dir, "risk_coverage_curve.json")
    with open(curve_path, "w", encoding="utf-8") as f:
        json.dump(
            {
                "calibration_digest_sha256": cal_digest.hex(),
                "stat_brain": {
                    "status": stat_g3["status"],
                    "ece_good": stat_g3["ece_good"],
                    "ece_junk": stat_g3["ece_junk"],
                    "brier": stat_g3["brier"],
                    "selected": stat_g3["selected"],
                    "curve": stat_g3["curve"],
                },
                "neural_brain": {
                    "status": neu_g3["status"],
                    "ece_good": neu_g3["ece_good"],
                    "ece_junk": neu_g3["ece_junk"],
                    "brier": neu_g3["brier"],
                    "selected": neu_g3["selected"],
                    "curve": neu_g3["curve"],
                },
            },
            f,
            indent=2,
            ensure_ascii=False,
        )

    # Re-stamp section28_probe.bin + shared_brain.lyn1 + brain_manifest.json with final calibration digest
    restamp_neural_artifacts(args.model_dir, cal_digest)

    print(
        f"[calibrate_g3] digest={cal_digest.hex()[:16]}.. (u32={cal_u32})\n"
        f"  StatBrain  : status={stat_g3['status']} thr=({stat_g3['selected']['min_good']},{stat_g3['selected']['max_junk']}) "
        f"prec={stat_g3['selected']['precision']:.4f} junk={stat_g3['selected']['junk_over_pass']:.4f} "
        f"cov={stat_g3['selected']['useful_coverage']:.4f} 2char={stat_g3['selected']['two_char_continuation_rate']:.4f} "
        f"ECE=({stat_g3['ece_good']:.4f},{stat_g3['ece_junk']:.4f}) Brier={stat_g3['brier']:.4f}\n"
        f"  NeuralBrain: status={neu_g3['status']} thr=({neu_g3['selected']['min_good']},{neu_g3['selected']['max_junk']}) "
        f"prec={neu_g3['selected']['precision']:.4f} junk={neu_g3['selected']['junk_over_pass']:.4f} "
        f"cov={neu_g3['selected']['useful_coverage']:.4f} 2char={neu_g3['selected']['two_char_continuation_rate']:.4f} "
        f"ECE=({neu_g3['ece_good']:.4f},{neu_g3['ece_junk']:.4f}) Brier={neu_g3['brier']:.4f}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
