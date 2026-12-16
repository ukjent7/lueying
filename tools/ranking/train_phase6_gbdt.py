#!/usr/bin/env python3
"""Train Phase 6 GBDT rankers (Schema v2/v3, LYGB Format v2/v3).

Designed to run on Kaggle/Colab or locally. The script is intentionally
backward compatible with existing Phase 6 v2 exports (132 features) while
preferring the Rust-exported modality matrices of Schema v3 (148 features):

  - phase6_{split}_ar.f32 / phase6_{split}_bidir.f32
        Extracted by ``RankFusion::extract_batch_features`` from the real
        AR-only and bidirectional-only batches. When present they are the
        authoritative pure-modality views (``103``/``132..148`` are bit-for-bit
        identical to the online path). When absent the script falls back to
        masking the joint matrix, preserving the old workflow.

Outputs exact Rust-compatible assets:

  - rank-fast-v1.bin         (Fast features 0..100 only)
  - rank-fusion-v1.bin       (shared AR/Bidir/Both tree)
  - rank-fusion-ar-v1.bin    (dedicated AR view, when AR data exists)
  - rank-fusion-bidir-v1.bin (dedicated Bidir view, when Bidir data exists)
  - rank-fusion-clean-v1.bin (shared tree with Language* sub-scores masked)
  - rank-calibration-v1.bin  (lueying-calibration 1 text format for AR probs)
  - phase6_train_report.json

Four-way gates only need one ensemble per run. ``--emit {fast,fusion,fusion_ar,
fusion_bidir,fusion_clean}`` trains exactly that one tree (single in-place view,
no 3-view concatenation), ``--frozen-calibrator <path>`` reuses a frozen AR
calibrator that the exporter already applied to ``112/113`` (verified on the
real matrix), and ``--fixed-trees`` always emits ``--max-trees`` trees so every
configuration pays the same budget instead of early-selecting on validation.

Format v3 (``score_mode=neural_residual``) keeps the bare bidirectional gain:

    final = base + alpha * G_B + lambda * clamp(tree, -clamp, clamp)

and stores ``alpha/lambda/clamp`` in the 12-byte parameter block after the
14-byte LYGB header. Format v1/v2 encodings are byte-for-byte unchanged.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import struct
import sys
from pathlib import Path
from typing import Any

import lightgbm as lgb
import numpy as np
from scipy.optimize import minimize

# ---- LYGB binary encoder (bit-exact with tools/ranking/export_gbdt.py & Rust fast_rank.rs) ----
MAGIC = b"LYGB"
FORMAT_VERSION = 1
FORMAT_VERSION_RESIDUAL = 2
FORMAT_VERSION_NEURAL_RESIDUAL = 3
FEATURE_SCHEMA_VERSION = 3
MIN_SUPPORTED_FEATURE_SCHEMA_VERSION = 2
SCHEMA_V2_MAX_FEATURES = 132
MAX_TREES = 128
MAX_DEPTH = 6
MAX_FEATURES = 148
FAST_FEATURE_COUNT = 100
RESIDUAL_SCORE_CLAMP = 8.0
NEURAL_RESIDUAL_ALPHA_MAX = 4.0
NEURAL_RESIDUAL_LAMBDA_MAX = 4.0
NEURAL_RESIDUAL_CLAMP_MAX = 16.0
FNV_OFFSET_BASIS = 0x811C9DC5
FNV_PRIME = 0x01000193
NODE_HEADER = struct.Struct("<BBHfHHf")
FILE_HEADER = struct.Struct("<4sHHHBHB")
NEURAL_PARAMS = struct.Struct("<fff")

GRID_ALPHA = (0.0, 0.5, 0.75, 1.0)
GRID_LAMBDA = (0.25, 0.5, 0.75, 1.0)
GRID_CLAMP = (1.0, 2.0, 4.0)
ITERATION_CANDIDATES = (8, 16, 24, 32, 48, 64, 80, 96, 112, 128)

# Feature indices matching crates/ranking/src/features.rs
FEAT_LANG_START = 34
FEAT_LANG_END = 45
FEAT_MODEL_AVAILABLE = 81
FEAT_MODEL_SCORED = 82
FEAT_AR_PROB = 100
FEAT_AR_LOGIT = 101
FEAT_AR_SCORED = 102
FEAT_NEURAL_KNOWN_RATIO = 103
FEAT_AR_MARGIN = 104
FEAT_RIGHT_GAIN = 105
FEAT_COMP_SHARE = 111
FEAT_CAL_CONF = 112
FEAT_CAL_APPLIED = 113
FEAT_NEURAL_MISSING = 122
FEAT_CAL_MISSING = 123
FEAT_RIGHT_MISSING = 126
FEAT_BIDIR_START = 128
FEAT_BIDIR_END = 132
# Schema v3 additions.
FEAT_BIDIR_SCORED = 132
FEAT_ANY_NEURAL_SCORED = 133
FEAT_BIDIR_KNOWN_RATIO = 134
FEAT_BIDIR_DELTA_MAX = 135
FEAT_BIDIR_DELTA_BASE_LEADER = 136
FEAT_BIDIR_RANK = 137
FEAT_BIDIR_TOP12_GAP = 138
FEAT_BIDIR_LOG_SHARE = 139
FEAT_BIDIR_ZSCORE = 140
FEAT_BIDIR_COVERAGE = 141
FEAT_WHOLE_BIDIR_DELTA_MAX = 142
FEAT_WHOLE_BIDIR_RANK = 143
FEAT_WHOLE_COMPETITION_GAP = 144
FEAT_CONTEXT_LEFT_LEN = 145
FEAT_CONTEXT_RIGHT_LEN = 146
FEAT_CANDIDATE_CHAR_LEN = 147
FEAT_BIDIR_GROUP_START = 134
FEAT_BIDIR_GROUP_END = 145
FEAT_BIDIR_GAIN = 131


def fnv1a_32(data: bytes) -> int:
    value = FNV_OFFSET_BASIS
    for byte in data:
        value ^= byte
        value = (value * FNV_PRIME) & 0xFFFFFFFF
    return value


def sha256_file(path: Path) -> str | None:
    try:
        digest = hashlib.sha256()
        with path.open("rb") as handle:
            for chunk in iter(lambda: handle.read(1 << 20), b""):
                digest.update(chunk)
        return digest.hexdigest()
    except OSError:
        return None


def max_features_for_schema(schema: int) -> int:
    if schema == MIN_SUPPORTED_FEATURE_SCHEMA_VERSION:
        return SCHEMA_V2_MAX_FEATURES
    if schema == FEATURE_SCHEMA_VERSION:
        return MAX_FEATURES
    raise ValueError(
        f"feature_schema_version {schema} is not supported "
        f"({MIN_SUPPORTED_FEATURE_SCHEMA_VERSION} or {FEATURE_SCHEMA_VERSION})"
    )


def convert_lgb_tree(
    tree_structure: dict[str, Any], max_feature: int
) -> tuple[list[dict[str, Any]], int]:
    """Convert one LightGBM tree dict into flat pre-order LYGB nodes + max depth."""
    nodes: list[dict[str, Any]] = []
    max_depth_seen = 0

    def visit(node: dict[str, Any], depth: int) -> int:
        nonlocal max_depth_seen
        if depth > max_depth_seen:
            max_depth_seen = depth
        idx = len(nodes)
        if "split_feature" not in node:
            weight = float(node["leaf_value"])
            if not math.isfinite(weight):
                weight = 0.0
            nodes.append({"kind": "leaf", "weight": weight})
            return idx
        feature = int(node["split_feature"])
        if not (0 <= feature < max_feature):
            raise ValueError(f"feature {feature} out of bounds [0, {max_feature})")
        threshold = float(node["threshold"])
        if not math.isfinite(threshold):
            threshold = 0.0
        else:
            # LightGBM can emit f64 DBL_MAX (~1.79e308) on degenerate splits;
            # clamp into finite f32 range.
            threshold = max(-1.0e30, min(1.0e30, threshold))
        # Rust compares `value_f32 <= threshold_f32`. LightGBM's boundary is a
        # float64 midpoint, so round-to-nearest can land exactly on an observed
        # f32 value and flip the branch (a real 5e-02 residual error was
        # reproduced this way). Rounding *down* to the largest f32 <= threshold
        # is exact: for any f32 x, `x <= thr_f64` iff `x <= floor_f32(thr)`.
        threshold_f32 = np.float32(threshold)
        if float(threshold_f32) > threshold:
            threshold_f32 = np.nextafter(threshold_f32, np.float32(-np.inf))
        threshold = float(threshold_f32)
        default_left = bool(node.get("default_left", True))
        nodes.append(
            {
                "kind": "internal",
                "feature": feature,
                "threshold": threshold,
                "default_left": default_left,
                "left": 0,
                "right": 0,
            }
        )
        left_idx = visit(node["left_child"], depth + 1)
        right_idx = visit(node["right_child"], depth + 1)
        nodes[idx]["left"] = left_idx
        nodes[idx]["right"] = right_idx
        return idx

    visit(tree_structure, 0)
    return nodes, max_depth_seen


def validate_neural_params(params: dict[str, float]) -> dict[str, float]:
    alpha = float(params["alpha"])
    lambda_ = float(params["lambda"])
    clamp = float(params["clamp"])
    if not math.isfinite(alpha) or not 0.0 <= alpha <= NEURAL_RESIDUAL_ALPHA_MAX:
        raise ValueError(
            f"alpha {alpha} is outside [0, {NEURAL_RESIDUAL_ALPHA_MAX}]"
        )
    if not math.isfinite(lambda_) or not 0.0 <= lambda_ <= NEURAL_RESIDUAL_LAMBDA_MAX:
        raise ValueError(
            f"lambda {lambda_} is outside [0, {NEURAL_RESIDUAL_LAMBDA_MAX}]"
        )
    if not math.isfinite(clamp) or not 0.0 < clamp <= NEURAL_RESIDUAL_CLAMP_MAX:
        raise ValueError(
            f"clamp {clamp} is outside (0, {NEURAL_RESIDUAL_CLAMP_MAX}]"
        )
    return {"alpha": alpha, "lambda": lambda_, "clamp": clamp}


def encode_lygb(
    trees: list[list[dict[str, Any]]],
    max_depth: int,
    feature_count: int,
    score_mode: str,
    neural_params: dict[str, float] | None,
    schema_version: int = FEATURE_SCHEMA_VERSION,
) -> bytes:
    if not (1 <= len(trees) <= MAX_TREES):
        raise ValueError(f"tree count {len(trees)} out of [1, {MAX_TREES}]")
    if not (1 <= max_depth <= MAX_DEPTH):
        raise ValueError(f"max_depth {max_depth} out of [1, {MAX_DEPTH}]")
    max_schema_features = max_features_for_schema(schema_version)
    if not (1 <= feature_count <= max_schema_features):
        raise ValueError(
            f"feature_count {feature_count} out of [1, {max_schema_features}]"
        )
    if score_mode == "absolute":
        format_version = FORMAT_VERSION
    elif score_mode == "residual":
        format_version = FORMAT_VERSION_RESIDUAL
    elif score_mode == "neural_residual":
        format_version = FORMAT_VERSION_NEURAL_RESIDUAL
    else:
        raise ValueError(f"score_mode {score_mode!r} is not supported")
    if format_version == FORMAT_VERSION_NEURAL_RESIDUAL:
        if neural_params is None:
            raise ValueError("neural_residual score mode requires parameters")
        neural_params = validate_neural_params(neural_params)
    elif neural_params is not None:
        raise ValueError("neural_residual parameters require neural_residual mode")

    buf = bytearray()
    buf.extend(
        FILE_HEADER.pack(
            MAGIC,
            format_version,
            schema_version,
            len(trees),
            max_depth,
            feature_count,
            0,
        )
    )
    if neural_params is not None:
        buf.extend(
            NEURAL_PARAMS.pack(
                neural_params["alpha"],
                neural_params["lambda"],
                neural_params["clamp"],
            )
        )
    for nodes in trees:
        buf.extend(struct.pack("<H", len(nodes)))
        for node in nodes:
            if node["kind"] == "internal":
                buf.extend(
                    NODE_HEADER.pack(
                        0,
                        1 if node["default_left"] else 0,
                        node["feature"],
                        float(np.float32(node["threshold"])),
                        node["left"],
                        node["right"],
                        0.0,
                    )
                )
            else:
                buf.extend(
                    NODE_HEADER.pack(
                        1,
                        0,
                        0,
                        0.0,
                        0,
                        0,
                        float(np.float32(node["weight"])),
                    )
                )
    buf.extend(struct.pack("<I", fnv1a_32(bytes(buf))))
    return bytes(buf)


def eval_lygb_batch(trees: list[list[dict[str, Any]]], features: np.ndarray) -> np.ndarray:
    """Reference float32 evaluator mirroring Rust TreeEnsemble::score."""
    n = features.shape[0]
    out = np.zeros(n, dtype=np.float32)
    for nodes in trees:
        for i in range(n):
            idx = 0
            row = features[i]
            while True:
                node = nodes[idx]
                if node["kind"] == "leaf":
                    out[i] += np.float32(node["weight"])
                    break
                val = row[node["feature"]]
                if np.isfinite(val):
                    go_left = val <= np.float32(node["threshold"])
                else:
                    go_left = node["default_left"]
                idx = node["left"] if go_left else node["right"]
    return out


def group_metrics(
    scores: np.ndarray, binary_labels: np.ndarray, groups: np.ndarray
) -> dict[str, float]:
    top1 = 0
    top5 = 0
    mrr = 0.0
    total = len(groups)
    offset = 0
    for g in groups:
        g = int(g)
        s = scores[offset : offset + g]
        y = binary_labels[offset : offset + g]
        offset += g
        order = np.argsort(-s, kind="mergesort")
        ordered_y = y[order]
        if ordered_y[0] == 1:
            top1 += 1
        gold_pos = np.where(ordered_y == 1)[0]
        if len(gold_pos) > 0:
            rank = int(gold_pos[0]) + 1
            if rank <= 5:
                top5 += 1
            mrr += 1.0 / rank
    return {
        "groups": int(total),
        "top1": top1 / max(total, 1),
        "top5": top5 / max(total, 1),
        "mrr": mrr / max(total, 1),
    }


def load_split(
    data_dir: Path, split: str, feature_count: int
) -> tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray]:
    feat = np.fromfile(
        data_dir / f"phase6_{split}_features.f32", dtype="<f4"
    ).reshape(-1, feature_count)
    raw_labels = np.fromfile(data_dir / f"phase6_{split}_labels.u8", dtype=np.uint8)
    labels = (raw_labels == 2).astype(np.uint8)
    groups = np.fromfile(data_dir / f"phase6_{split}_groups.u32", dtype="<u4")
    meta = np.fromfile(data_dir / f"phase6_{split}_meta.f32", dtype="<f4").reshape(-1, 2)
    assert len(labels) == feat.shape[0] == meta.shape[0], f"row mismatch in {split}"
    assert int(groups.sum()) == len(labels), f"group sum mismatch in {split}"
    return feat, labels, groups, meta


def load_optional_view(
    data_dir: Path, split: str, suffix: str, rows: int, feature_count: int
) -> np.ndarray | None:
    path = data_dir / f"phase6_{split}_{suffix}.f32"
    if not path.exists():
        return None
    values = np.fromfile(path, dtype="<f4")
    if values.size != rows * feature_count:
        raise ValueError(
            f"{path}: expected {rows * feature_count} values, got {values.size}"
        )
    return values.reshape(-1, feature_count)


def clean_base(meta: np.ndarray) -> np.ndarray:
    base = meta[:, 0].astype(np.float64)
    return np.where(np.isfinite(base), base, 0.0)


def fit_platt_calibrator(
    ar_probs: np.ndarray, binary_labels: np.ndarray, out_path: Path
) -> dict[str, Any]:
    """Fit Platt scaling sigmoid(a * logit(p) + b) with a > 0."""
    mask = np.isfinite(ar_probs) & (ar_probs > 0.0) & (ar_probs < 1.0)
    if int(mask.sum()) < 50:
        text = "lueying-calibration 1\nbase identity\npoints 0\n"
        out_path.write_text(text, encoding="utf-8")
        return {"kind": "identity", "samples": int(mask.sum())}

    p = np.clip(ar_probs[mask].astype(np.float64), 1e-6, 1.0 - 1e-6)
    logits = np.log(p / (1.0 - p))
    y = binary_labels[mask].astype(np.float64)

    def nll(params: np.ndarray) -> float:
        a = math.exp(float(params[0]))
        b = float(params[1])
        z = np.clip(a * logits + b, -30.0, 30.0)
        loss = np.mean(np.logaddexp(0.0, z) - y * z)
        return float(loss) + 1e-4 * (a - 1.0) ** 2

    res = minimize(nll, np.array([0.0, 0.0]), method="BFGS")
    a = float(np.clip(math.exp(float(res.x[0])), 1e-3, 100.0))
    b = float(np.clip(float(res.x[1]), -50.0, 50.0))
    text = f"lueying-calibration 1\nbase platt {a:.6f} {b:.6f}\npoints 0\n"
    out_path.write_text(text, encoding="utf-8")
    print(
        f"[calibration] platt a={a:.6f} b={b:.6f} "
        f"samples={int(mask.sum())} nll={res.fun:.4f}"
    )
    return {"kind": "platt", "a": a, "b": b, "samples": int(mask.sum()), "nll": float(res.fun)}


def load_frozen_calibrator(
    path: Path, out_path: Path, features: np.ndarray, feature_count: int
) -> dict[str, Any]:
    """Reuse a frozen AR calibrator instead of fitting a new Platt curve.

    The exporter must already have applied the very same calibrator to 112/113
    (``dump-train-data --calibrator <path>``); otherwise training and runtime
    would see different AR confidence columns. That premise is verified on the
    real exported matrix instead of being assumed.
    """
    text = path.read_text(encoding="utf-8")
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    if len(lines) < 2 or lines[0] != "lueying-calibration 1":
        raise ValueError(f"frozen calibrator {path} is not a lueying-calibration 1 file")
    parts = lines[1].split()
    if parts and parts[0] == "base":
        # 文本格式是 `base platt a b` / `base identity`。
        parts = parts[1:]
    if not parts:
        raise ValueError(f"frozen calibrator {path} has an empty base line")
    if parts[0] == "identity":
        report: dict[str, Any] = {"kind": "identity", "frozen": True}
    elif parts[0] == "platt" and len(parts) == 3:
        a = float(parts[1])
        b = float(parts[2])
        if not math.isfinite(a) or a <= 0.0 or not math.isfinite(b):
            raise ValueError(f"frozen calibrator {path} has invalid platt params")
        report = {"kind": "platt", "a": a, "b": b, "frozen": True}
    else:
        raise ValueError(f"frozen calibrator {path} has unsupported base {lines[1]!r}")
    out_path.write_text(text, encoding="utf-8")
    report["source"] = str(path)
    report["sha256"] = sha256_file(out_path)
    report["export_match"] = _verify_export_calibration(features, feature_count, report)
    if report["export_match"] is False:
        raise ValueError(
            f"exported AR columns were not produced with frozen calibrator {path}; "
            "rerun dump-train-data with --calibrator pointing at the same file"
        )
    return report


def _verify_export_calibration(
    features: np.ndarray, feature_count: int, cal: dict[str, Any]
) -> bool | None:
    """Check 112 == sigmoid(a*logit(100)+b) on a deterministic row sample."""
    if feature_count <= FEAT_CAL_CONF or cal.get("kind") != "platt":
        return None
    probs = features[:, FEAT_AR_PROB]
    calibrated = features[:, FEAT_CAL_CONF]
    mask = np.isfinite(probs) & np.isfinite(calibrated) & (probs > 0.0) & (probs < 1.0)
    rows = np.flatnonzero(mask)
    if rows.size == 0:
        return None
    sample = rows[:: max(1, rows.size // 4096)][:4096]
    p = np.clip(probs[sample].astype(np.float64), 1e-6, 1.0 - 1e-6)
    logits = np.log(p / (1.0 - p))
    z = np.clip(float(cal["a"]) * logits + float(cal["b"]), -30.0, 30.0)
    expected = 1.0 / (1.0 + np.exp(-z))
    deviation = float(np.max(np.abs(expected - calibrated[sample].astype(np.float64))))
    print(
        f"[calibration] frozen verifier rows={sample.size} "
        f"max_abs_dev={deviation:.3e} (tolerance 5e-06)"
    )
    return deviation <= 5e-06


def apply_platt_to_features(
    features: np.ndarray, cal: dict[str, Any], feature_count: int
) -> None:
    """Apply fitted AR Platt calibrator to cols 112/113 in-place."""
    if cal.get("kind") != "platt" or feature_count <= FEAT_CAL_APPLIED:
        return
    a = float(cal["a"])
    b = float(cal["b"])
    probs = features[:, FEAT_AR_PROB]
    mask = np.isfinite(probs) & (probs > 0.0) & (probs < 1.0)
    if not np.any(mask):
        return
    p = np.clip(probs[mask].astype(np.float64), 1e-6, 1.0 - 1e-6)
    logits = np.log(p / (1.0 - p))
    z = np.clip(a * logits + b, -30.0, 30.0)
    cal_p = (1.0 / (1.0 + np.exp(-z))).astype(np.float32)
    features[mask, FEAT_CAL_CONF] = cal_p
    features[mask, FEAT_CAL_APPLIED] = 1.0


def apply_ar_only(features: np.ndarray, feature_count: int) -> None:
    """In-place pure AR view: all bidirectional evidence missing.

    Schema v3 context/candidate-length features (145..148) are modality
    independent and stay valid; only 128..144 change.
    """
    features[:, FEAT_BIDIR_START : min(FEAT_BIDIR_END, feature_count)] = np.nan
    if feature_count > FEAT_BIDIR_SCORED:
        features[:, FEAT_BIDIR_SCORED] = 0.0
        ar_scored = features[:, FEAT_AR_SCORED]
        features[:, FEAT_ANY_NEURAL_SCORED] = np.where(
            np.isfinite(ar_scored) & (ar_scored > 0.0), 1.0, 0.0
        )
        features[
            :, FEAT_BIDIR_GROUP_START : min(FEAT_BIDIR_GROUP_END, feature_count)
        ] = np.nan
        # 双向有效候选数为 0:覆盖率是帧级真实零,不是缺失。
        features[:, FEAT_BIDIR_COVERAGE] = 0.0


def mask_ar_only(features: np.ndarray, feature_count: int) -> np.ndarray:
    """Copying wrapper around :func:`apply_ar_only`."""
    out = features.copy()
    apply_ar_only(out, feature_count)
    return out


def apply_bidir_only(features: np.ndarray, feature_count: int) -> None:
    """In-place pure Bidir view without any AR evidence.

    This is only a fallback for old exports. New exports should provide
    ``phase6_{split}_bidir.f32`` from the Rust constructor so that 103 and
    134 keep their exact online sources.
    """
    features[:, FEAT_MODEL_SCORED] = 0.0
    for col in (
        FEAT_AR_PROB,
        FEAT_AR_LOGIT,
        FEAT_AR_MARGIN,
        FEAT_RIGHT_GAIN,
        FEAT_COMP_SHARE,
        FEAT_CAL_CONF,
    ):
        features[:, col] = np.nan
    features[:, FEAT_AR_SCORED] = 0.0
    features[:, FEAT_CAL_APPLIED] = 0.0
    features[:, FEAT_NEURAL_MISSING] = 1.0
    features[:, FEAT_CAL_MISSING] = 1.0
    features[:, FEAT_RIGHT_MISSING] = 1.0
    if feature_count > FEAT_BIDIR_SCORED:
        bidir_scored = np.where(
            np.isfinite(features[:, FEAT_BIDIR_START]), 1.0, 0.0
        ).astype(np.float32)
        features[:, FEAT_BIDIR_SCORED] = bidir_scored
        features[:, FEAT_ANY_NEURAL_SCORED] = bidir_scored
        # Best-effort reconstruction when the authoritative f32 file is absent.
        ratio = features[:, FEAT_BIDIR_KNOWN_RATIO]
        features[:, FEAT_NEURAL_KNOWN_RATIO] = np.where(
            np.isfinite(ratio), ratio, np.nan
        )


def mask_bidir_only(features: np.ndarray, feature_count: int) -> np.ndarray:
    """Copying wrapper around :func:`apply_bidir_only`."""
    out = features.copy()
    apply_bidir_only(out, feature_count)
    return out


def apply_disabled_features(features: np.ndarray, columns: list[int]) -> None:
    if columns:
        features[:, columns] = np.nan


def apply_language_mask(features: np.ndarray, feature_count: int) -> None:
    features[:, FEAT_LANG_START : min(FEAT_LANG_END, feature_count)] = np.nan


def gain_column(features: np.ndarray, feature_count: int) -> np.ndarray:
    if feature_count <= FEAT_BIDIR_GAIN:
        return np.zeros(features.shape[0], dtype=np.float64)
    return np.nan_to_num(
        features[:, FEAT_BIDIR_GAIN].astype(np.float64),
        nan=0.0,
        posinf=0.0,
        neginf=0.0,
    )


def _final_scores(
    base: np.ndarray,
    gains: np.ndarray,
    residual: np.ndarray,
    score_mode: str,
    neural_params: dict[str, float] | None,
) -> np.ndarray:
    if score_mode == "absolute":
        return residual
    if score_mode == "neural_residual":
        assert neural_params is not None
        clipped = np.clip(
            residual, -neural_params["clamp"], neural_params["clamp"]
        )
        return (
            base
            + neural_params["alpha"] * gains
            + neural_params["lambda"] * clipped
        )
    clipped = np.clip(residual, -RESIDUAL_SCORE_CLAMP, RESIDUAL_SCORE_CLAMP)
    return base + clipped


def _init_scores(
    base: np.ndarray,
    gains: np.ndarray,
    score_mode: str,
    alpha: float,
) -> np.ndarray:
    if score_mode == "neural_residual":
        return base + alpha * gains
    return base


def _iteration_candidates(num_trees: int) -> list[int]:
    values = sorted({k for k in ITERATION_CANDIDATES if k <= num_trees})
    if num_trees not in values:
        values.append(num_trees)
    return values


def _view_score(
    base: np.ndarray,
    gains: np.ndarray,
    residual: np.ndarray,
    score_mode: str,
    params: dict[str, float] | None,
) -> np.ndarray:
    return _final_scores(base, gains, residual, score_mode, params)


def train_residual_ranker(
    name: str,
    x_train: np.ndarray,
    y_train: np.ndarray,
    g_train: np.ndarray,
    base_train: np.ndarray,
    gain_train: np.ndarray,
    val_views: dict[str, tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray, np.ndarray]],
    max_feature: int,
    feature_count: int,
    schema_version: int,
    out_path: Path,
    score_mode: str,
    neural_params: dict[str, float] | None,
    max_trees: int,
    max_depth: int,
    grid_search: bool = False,
    extra_params: dict[str, Any] | None = None,
    fixed_iterations: bool = False,
) -> dict[str, Any]:
    def make_params() -> dict[str, Any]:
        params = {
            "objective": "lambdarank",
            "label_gain": [0, 1],
            "metric": "ndcg",
            "ndcg_eval_at": [1, 3, 5],
            "lambdarank_truncation_level": 12,
            "boosting_type": "gbdt",
            "num_leaves": 23,
            "max_depth": max_depth,
            "learning_rate": 0.05,
            "min_data_in_leaf": 120,
            "feature_fraction": 0.75,
            "bagging_fraction": 0.85,
            "bagging_freq": 1,
            "lambda_l1": 1.0,
            "lambda_l2": 25.0,
            "max_delta_step": 1.5,
            "use_missing": True,
            "zero_as_missing": False,
            "verbosity": -1,
            "seed": 20261213,
            "n_jobs": -1,
        }
        if extra_params:
            params.update(extra_params)
        # CLI max depth always wins over per-model defaults.
        params["max_depth"] = max_depth
        return params

    primary_name = next(iter(val_views))
    x_p, y_p, g_p, b_p, gain_p = val_views[primary_name]
    params = make_params()
    grid_rows: list[dict[str, Any]] = []
    best: dict[str, Any] | None = None
    boosters: dict[float, lgb.Booster] = {}

    def train_one(alpha: float) -> lgb.Booster:
        init_train = _init_scores(base_train, gain_train, score_mode, alpha)
        init_val = _init_scores(b_p, gain_p, score_mode, alpha)
        dtrain = lgb.Dataset(
            x_train,
            label=y_train,
            group=g_train,
            init_score=init_train,
            free_raw_data=False,
        )
        dval = lgb.Dataset(
            x_p,
            label=y_p,
            group=g_p,
            init_score=init_val,
            reference=dtrain,
            free_raw_data=False,
        )
        return lgb.train(
            params,
            dtrain,
            num_boost_round=max_trees,
            valid_sets=[dval],
            valid_names=[primary_name],
        )

    def evaluate(
        booster: lgb.Booster,
        alpha: float,
        lambda_: float,
        clamp: float,
        k: int,
        record: bool,
    ) -> tuple[float, dict[str, dict[str, float]], dict[str, float] | None]:
        cfg = (
            {"alpha": alpha, "lambda": lambda_, "clamp": clamp}
            if score_mode == "neural_residual"
            else None
        )
        view_metrics: dict[str, dict[str, float]] = {}
        objectives = []
        for vname, (xv, yv, gv, bv, gainv) in val_views.items():
            residual = booster.predict(xv, num_iteration=k).astype(np.float64)
            final = _view_score(bv, gainv, residual, score_mode, cfg)
            metrics = group_metrics(final, yv, gv)
            view_metrics[vname] = metrics
            objectives.append(metrics["top1"] + 0.1 * metrics["mrr"])
        objective = float(np.mean(objectives))
        if record:
            row = {
                "alpha": alpha,
                "lambda": lambda_,
                "clamp": clamp,
                "iteration": k,
                "objective": objective,
                "val_views": view_metrics,
            }
            grid_rows.append(row)
        return objective, view_metrics, cfg

    if grid_search:
        if score_mode != "neural_residual":
            raise ValueError("grid search requires score_mode=neural_residual")
        for alpha in GRID_ALPHA:
            print(f"  [{name}] grid alpha={alpha} training")
            booster = train_one(alpha)
            boosters[alpha] = booster
            for k in _iteration_candidates(max_trees):
                if k > booster.num_trees():
                    continue
                for lambda_ in GRID_LAMBDA:
                    for clamp in GRID_CLAMP:
                        objective, metrics, cfg = evaluate(
                            booster, alpha, lambda_, clamp, k, record=True
                        )
                        if best is None or objective > best["objective"]:
                            best = {
                                "objective": objective,
                                "alpha": alpha,
                                "lambda": lambda_,
                                "clamp": clamp,
                                "iteration": k,
                                "params": cfg,
                                "val_views": metrics,
                            }
        assert best is not None and best["params"] is not None
        booster = boosters[best["alpha"]]
        best_iter = int(best["iteration"])
        neural_params = best["params"]
        best_view_metrics = best["val_views"]
        print(
            f"  [{name}] grid best alpha={best['alpha']} "
            f"lambda={best['lambda']} clamp={best['clamp']} "
            f"iter={best_iter} objective={best['objective']:.4f}"
        )
    elif fixed_iterations:
        # 固定树数:验证集只用于报告,不再参与「选第几棵树」,4 个对照配置
        # 因此是真正同预算比较,而不是各自偷看验证集挑最优迭代。
        booster = train_one(neural_params["alpha"] if neural_params else 0.0)
        best_iter = max_trees
        if score_mode == "neural_residual":
            assert neural_params is not None
            _, best_view_metrics, _ = evaluate(
                booster,
                neural_params["alpha"],
                neural_params["lambda"],
                neural_params["clamp"],
                max_trees,
                record=False,
            )
        else:
            _, best_view_metrics, _ = evaluate(booster, 0.0, 0.0, 0.0, max_trees, record=False)
        parts = " ".join(
            f"{vname}={m['top1']:.4f}" for vname, m in best_view_metrics.items()
        )
        print(f"  [{name}] iter={max_trees:3d} {parts} (fixed)")
    else:
        booster = train_one(neural_params["alpha"] if neural_params else 0.0)
        best_iter = max_trees
        best_obj = -1.0
        best_view_metrics: dict[str, dict[str, float]] = {}
        for k in _iteration_candidates(max_trees):
            if k > booster.num_trees():
                continue
            if score_mode == "neural_residual":
                assert neural_params is not None
                objective, metrics, _ = evaluate(
                    booster,
                    neural_params["alpha"],
                    neural_params["lambda"],
                    neural_params["clamp"],
                    k,
                    record=False,
                )
            else:
                objective, metrics, _ = evaluate(
                    booster, 0.0, 0.0, 0.0, k, record=False
                )
            parts = " ".join(
                f"{vname}={m['top1']:.4f}" for vname, m in metrics.items()
            )
            print(f"  [{name}] iter={k:3d} {parts}")
            if objective > best_obj:
                best_obj = objective
                best_iter = k
                best_view_metrics = metrics

    dump = booster.dump_model(num_iteration=best_iter)
    trees: list[list[dict[str, Any]]] = []
    max_depth_seen = 0
    for info in dump["tree_info"][:max_trees]:
        nodes, depth = convert_lgb_tree(info["tree_structure"], max_feature)
        trees.append(nodes)
        max_depth_seen = max(max_depth_seen, depth)
    max_depth_seen = max(max_depth_seen, 1)
    if max_depth_seen > MAX_DEPTH:
        raise ValueError(
            f"{name}: actual tree depth {max_depth_seen} exceeds LYGB limit {MAX_DEPTH}"
        )

    blob = encode_lygb(
        trees,
        max_depth_seen,
        feature_count,
        score_mode,
        neural_params,
        schema_version,
    )
    out_path.write_bytes(blob)

    lgb_val = booster.predict(x_p, num_iteration=len(trees)).astype(np.float32)
    check_n = min(512, x_p.shape[0])
    ref_val = eval_lygb_batch(trees, x_p[:check_n])
    max_diff = float(np.max(np.abs(lgb_val[:check_n] - ref_val)))
    res_p50 = float(np.median(np.abs(lgb_val)))
    res_p95 = float(np.percentile(np.abs(lgb_val), 95))
    res_max = float(np.max(np.abs(lgb_val)))

    print(
        f"[{name}] trees={len(trees)} depth={max_depth_seen} bytes={len(blob)} "
        f"|res| p50={res_p50:.3f} p95={res_p95:.3f} max={res_max:.3f} "
        f"max_eval_diff={max_diff:.2e}"
    )
    for vname, m in best_view_metrics.items():
        print(
            f"  [{name}::{vname}] val_top1={m['top1']:.4f} "
            f"val_top5={m['top5']:.4f} val_mrr={m['mrr']:.4f}"
        )

    report: dict[str, Any] = {
        "file": out_path.name,
        "score_mode": score_mode,
        "format_version": (
            FORMAT_VERSION_NEURAL_RESIDUAL
            if score_mode == "neural_residual"
            else FORMAT_VERSION_RESIDUAL
        ),
        "schema_version": schema_version,
        "feature_count": feature_count,
        "bytes": len(blob),
        "sha256": sha256_file(out_path),
        "trees": len(trees),
        "max_depth": max_depth_seen,
        "val_views": best_view_metrics,
        "residual_abs_stats": {"p50": res_p50, "p95": res_p95, "max": res_max},
        "max_eval_diff": max_diff,
    }
    if neural_params is not None:
        report["neural_residual"] = neural_params
    if grid_search:
        report["grid_search"] = {
            "alpha": list(GRID_ALPHA),
            "lambda": list(GRID_LAMBDA),
            "clamp": list(GRID_CLAMP),
            "best": {
                "alpha": best["alpha"],
                "lambda": best["lambda"],
                "clamp": best["clamp"],
                "iteration": best_iter,
                "objective": best["objective"],
            },
            "rows": grid_rows,
        }
    return report


def discover_data_dir(explicit: str | None) -> Path:
    if explicit:
        return Path(explicit)
    kaggle_input = Path("/kaggle/input")
    if kaggle_input.is_dir():
        for candidate in kaggle_input.rglob("phase6_summary.json"):
            return candidate.parent
    return Path("/tmp/lueying-train/phase6_v2")


def parse_disable_features(text: str | None, feature_count: int) -> list[int]:
    if not text:
        return []
    columns: list[int] = []
    for piece in text.split(","):
        piece = piece.strip()
        if not piece:
            continue
        value = int(piece)
        if not 0 <= value < feature_count:
            raise ValueError(
                f"--disable-features index {value} is outside 0..{feature_count}"
            )
        columns.append(value)
    return sorted(set(columns))


def prepare_view(
    features: np.ndarray,
    feature_count: int,
    disabled: list[int],
    mask_language: bool,
) -> np.ndarray:
    out = features.copy()
    apply_disabled_features(out, disabled)
    if mask_language:
        apply_language_mask(out, feature_count)
    return out


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--data-dir", default=None)
    parser.add_argument(
        "--out-dir",
        default="/kaggle/working" if Path("/kaggle/working").is_dir() else ".",
    )
    parser.add_argument(
        "--disable-features",
        default=None,
        help="comma-separated feature indices to set to NaN in every view",
    )
    parser.add_argument(
        "--mask-language",
        action="store_true",
        help="mask Language* sub-scores 34..45 (G2 ablation)",
    )
    parser.add_argument(
        "--mask-language-scope",
        choices=("all", "dedicated", "shared"),
        default="all",
        help="which trees receive --mask-language",
    )
    parser.add_argument(
        "--score-mode",
        choices=("residual", "neural_residual"),
        default="residual",
        help="residual (Format v2) or neural_residual (Format v3)",
    )
    parser.add_argument("--alpha", type=float, default=1.0)
    parser.add_argument("--lambda", dest="lambda_", type=float, default=0.5)
    parser.add_argument("--clamp", type=float, default=2.0)
    parser.add_argument("--max-depth", type=int, default=5)
    parser.add_argument("--max-trees", type=int, default=MAX_TREES)
    parser.add_argument(
        "--emit",
        choices=(
            "all",
            "fast",
            "fast_clean",
            "fusion",
            "fusion_ar",
            "fusion_bidir",
            "fusion_clean",
        ),
        default="all",
        help="train and emit exactly one ensemble instead of the full set",
    )
    parser.add_argument(
        "--frozen-calibrator",
        default=None,
        help="reuse this AR calibrator instead of fitting a new Platt curve; the "
        "export must already have applied the same calibrator to 112/113",
    )
    parser.add_argument(
        "--fixed-trees",
        action="store_true",
        help="always emit --max-trees trees; validation only reports, never selects",
    )
    parser.add_argument(
        "--grid-search-neural-residual",
        action="store_true",
        help="scan alpha/lambda/clamp on validation and keep the best",
    )
    args = parser.parse_args()

    if args.grid_search_neural_residual:
        args.score_mode = "neural_residual"
    if not 1 <= args.max_depth <= MAX_DEPTH:
        parser.error(f"--max-depth must be in 1..={MAX_DEPTH}")
    if not 1 <= args.max_trees <= MAX_TREES:
        parser.error(f"--max-trees must be in 1..={MAX_TREES}")
    neural_params = None
    if args.score_mode == "neural_residual":
        try:
            neural_params = validate_neural_params(
                {"alpha": args.alpha, "lambda": args.lambda_, "clamp": args.clamp}
            )
        except ValueError as error:
            parser.error(str(error))

    data_dir = discover_data_dir(args.data_dir)
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    summary = json.loads((data_dir / "phase6_summary.json").read_text(encoding="utf-8"))
    feature_count = int(summary.get("feature_count", MAX_FEATURES))
    schema_version = int(
        summary.get("feature_schema_version", FEATURE_SCHEMA_VERSION)
    )
    if feature_count > max_features_for_schema(schema_version):
        raise ValueError(
            f"summary feature_count {feature_count} exceeds schema "
            f"{schema_version} limit {max_features_for_schema(schema_version)}"
        )
    disabled = parse_disable_features(args.disable_features, feature_count)
    print(
        f"Loading Phase 6 dataset from {data_dir} "
        f"(schema={schema_version}, features={feature_count}) -> {out_dir}"
    )

    x_tr, y_tr, g_tr, m_tr = load_split(data_dir, "train", feature_count)
    x_va, y_va, g_va, m_va = load_split(data_dir, "val", feature_count)

    base_tr = clean_base(m_tr)
    base_va = clean_base(m_va)
    base_val_metrics = group_metrics(base_va, y_va, g_va)
    print(
        f"[baseline_base_score] val_top1={base_val_metrics['top1']:.4f} "
        f"val_top5={base_val_metrics['top5']:.4f} val_mrr={base_val_metrics['mrr']:.4f} "
        f"(published_val_top1={summary.get('val_baseline_top1', 0.0):.4f})"
    )

    # 1. AR 校准器:默认按训练集重拟合;给出 --frozen-calibrator 时直接复用
    # 固定资产,并要求导出矩阵的 112/113 已经用同一份校准器算过。
    if args.frozen_calibrator:
        cal_report = load_frozen_calibrator(
            Path(args.frozen_calibrator),
            out_dir / "rank-calibration-v1.bin",
            x_tr,
            feature_count,
        )
    else:
        cal_report = fit_platt_calibrator(
            m_tr[:, 1] if m_tr.shape[1] > 1 else np.full(x_tr.shape[0], np.nan),
            y_tr,
            out_dir / "rank-calibration-v1.bin",
        )
        apply_platt_to_features(x_tr, cal_report, feature_count)
        apply_platt_to_features(x_va, cal_report, feature_count)

    emit = args.emit
    needs_fast = emit in ("all", "fast")
    needs_fast_clean = emit in ("all", "fast_clean")
    needs_ar = emit in ("all", "fusion_ar")
    needs_bidir = emit in ("all", "fusion_bidir")
    needs_joint = emit in ("all", "fusion", "fusion_clean")
    needs_clean = emit in ("all", "fusion_clean")
    # 单树模式只训练一棵树,允许在原地掩码 x_tr / x_va:峰值内存减半,
    # 掩码后的列与 --emit all 时逐位相同。all 模式保持原有拷贝语义。
    in_place = emit != "all"

    mask_dedicated = args.mask_language and args.mask_language_scope in (
        "all",
        "dedicated",
    )
    mask_shared = args.mask_language and args.mask_language_scope in (
        "all",
        "shared",
    )

    ar_tr_file = ar_va_file = bidir_tr_file = bidir_va_file = None
    if emit == "all":
        # 单模态视图矩阵只在 all 模式读取;单树模式用原地掩码,不额外驻留一份
        # 148 维矩阵。
        ar_tr_file = load_optional_view(
            data_dir, "train", "ar", x_tr.shape[0], feature_count
        )
        ar_va_file = load_optional_view(
            data_dir, "val", "ar", x_va.shape[0], feature_count
        )
        bidir_tr_file = load_optional_view(
            data_dir, "train", "bidir", x_tr.shape[0], feature_count
        )
        bidir_va_file = load_optional_view(
            data_dir, "val", "bidir", x_va.shape[0], feature_count
        )

    has_ar = (
        ar_tr_file is not None
        or np.any(np.isfinite(x_tr[:, FEAT_AR_PROB]))
    )
    has_bidir = (
        bidir_tr_file is not None
        or (
            feature_count > FEAT_BIDIR_START
            and np.any(np.isfinite(x_tr[:, FEAT_BIDIR_START]))
        )
    )
    print(
        f"[modalities] emit={emit} has_ar={has_ar} has_bidir={has_bidir} "
        f"ar_file={ar_tr_file is not None} bidir_file={bidir_tr_file is not None}"
    )
    if emit == "fusion_ar" and not has_ar:
        raise ValueError("--emit fusion_ar requires AR evidence in the exported matrix")
    if emit == "fusion_bidir" and not has_bidir:
        raise ValueError("--emit fusion_bidir requires bidirectional evidence")

    views_tr: dict[str, np.ndarray] = {}
    views_va: dict[str, np.ndarray] = {}

    # 2. FastRanker 只用 0..100,并把模型可用位固定为 0。
    fast_report = None
    fast_clean_report = None
    x_tr_fast = x_va_fast = None
    if needs_fast or needs_fast_clean:
        if in_place:
            x_tr_fast = x_tr
            x_va_fast = x_va
        else:
            x_tr_fast = x_tr.copy()
            x_va_fast = x_va.copy()
        x_tr_fast[:, FAST_FEATURE_COUNT:] = np.nan
        x_va_fast[:, FAST_FEATURE_COUNT:] = np.nan
        x_tr_fast[:, FEAT_MODEL_AVAILABLE] = 0.0
        x_tr_fast[:, FEAT_MODEL_SCORED] = 0.0
        x_va_fast[:, FEAT_MODEL_AVAILABLE] = 0.0
        x_va_fast[:, FEAT_MODEL_SCORED] = 0.0
        if in_place:
            apply_disabled_features(x_tr_fast, disabled)
            apply_disabled_features(x_va_fast, disabled)
            if mask_dedicated:
                apply_language_mask(x_tr_fast, feature_count)
                apply_language_mask(x_va_fast, feature_count)
        else:
            x_tr_fast = prepare_view(x_tr_fast, feature_count, disabled, mask_dedicated)
            x_va_fast = prepare_view(x_va_fast, feature_count, disabled, mask_dedicated)

    fast_params = {
        "num_leaves": 15,
        "learning_rate": 0.04,
        "min_data_in_leaf": 150,
        "lambda_l1": 2.0,
        "lambda_l2": 40.0,
        "max_delta_step": 1.0,
    }

    if needs_fast:
        fast_report = train_residual_ranker(
            "rank-fast-v1",
            x_tr_fast,
            y_tr,
            g_tr,
            base_tr,
            gain_column(x_tr_fast, feature_count),
            {"fast": (x_va_fast, y_va, g_va, base_va, gain_column(x_va_fast, feature_count))},
            FAST_FEATURE_COUNT,
            feature_count,
            schema_version,
            out_dir / "rank-fast-v1.bin",
            args.score_mode,
            neural_params,
            args.max_trees,
            args.max_depth,
            grid_search=False,
            extra_params=fast_params,
            fixed_iterations=args.fixed_trees,
        )

    if needs_fast_clean:
        if needs_fast and not in_place:
            x_tr_fast_clean = x_tr_fast.copy()
            x_va_fast_clean = x_va_fast.copy()
            apply_language_mask(x_tr_fast_clean, feature_count)
            apply_language_mask(x_va_fast_clean, feature_count)
        else:
            x_tr_fast_clean = x_tr_fast
            x_va_fast_clean = x_va_fast
            apply_language_mask(x_tr_fast_clean, feature_count)
            apply_language_mask(x_va_fast_clean, feature_count)
        fast_clean_report = train_residual_ranker(
            "rank-fast-clean-v1",
            x_tr_fast_clean,
            y_tr,
            g_tr,
            base_tr,
            gain_column(x_tr_fast_clean, feature_count),
            {
                "fast_clean": (
                    x_va_fast_clean,
                    y_va,
                    g_va,
                    base_va,
                    gain_column(x_va_fast_clean, feature_count),
                )
            },
            FAST_FEATURE_COUNT,
            feature_count,
            schema_version,
            out_dir / "rank-fast-clean-v1.bin",
            args.score_mode,
            neural_params,
            args.max_trees,
            args.max_depth,
            grid_search=False,
            extra_params=fast_params,
            fixed_iterations=args.fixed_trees,
        )
        if needs_fast and not in_place:
            del x_tr_fast_clean, x_va_fast_clean

    # 3. 真实模态视图:all 模式下 Rust 导出的单模态矩阵优先;单树模式直接在
    # 联合矩阵上原地掩码(对树实际使用的列逐位等价)。
    if needs_ar:
        if in_place:
            apply_ar_only(x_tr, feature_count)
            apply_ar_only(x_va, feature_count)
            apply_disabled_features(x_tr, disabled)
            apply_disabled_features(x_va, disabled)
            if mask_dedicated:
                apply_language_mask(x_tr, feature_count)
                apply_language_mask(x_va, feature_count)
            views_tr["ar_only"] = x_tr
            views_va["ar_only"] = x_va
        else:
            x_tr_ar = ar_tr_file if ar_tr_file is not None else mask_ar_only(x_tr, feature_count)
            x_va_ar = ar_va_file if ar_va_file is not None else mask_ar_only(x_va, feature_count)
            views_tr["ar_only"] = prepare_view(
                x_tr_ar, feature_count, disabled, mask_dedicated
            )
            views_va["ar_only"] = prepare_view(
                x_va_ar, feature_count, disabled, mask_dedicated
            )
    if needs_bidir:
        if in_place:
            # 与 needs_ar 互斥:单树模式一次只构造一种模态视图。
            apply_bidir_only(x_tr, feature_count)
            apply_bidir_only(x_va, feature_count)
            apply_disabled_features(x_tr, disabled)
            apply_disabled_features(x_va, disabled)
            if mask_dedicated:
                apply_language_mask(x_tr, feature_count)
                apply_language_mask(x_va, feature_count)
            views_tr["bidir_only"] = x_tr
            views_va["bidir_only"] = x_va
        else:
            x_tr_bi = (
                bidir_tr_file
                if bidir_tr_file is not None
                else mask_bidir_only(x_tr, feature_count)
            )
            x_va_bi = (
                bidir_va_file
                if bidir_va_file is not None
                else mask_bidir_only(x_va, feature_count)
            )
            views_tr["bidir_only"] = prepare_view(
                x_tr_bi, feature_count, disabled, mask_dedicated
            )
            views_va["bidir_only"] = prepare_view(
                x_va_bi, feature_count, disabled, mask_dedicated
            )

    shared_tr: dict[str, np.ndarray] = {}
    shared_va: dict[str, np.ndarray] = {}
    if needs_joint:
        if in_place:
            joint_tr = x_tr
            joint_va = x_va
            apply_disabled_features(joint_tr, disabled)
            apply_disabled_features(joint_va, disabled)
            if mask_shared:
                apply_language_mask(joint_tr, feature_count)
                apply_language_mask(joint_va, feature_count)
        else:
            joint_tr = prepare_view(x_tr, feature_count, disabled, mask_shared)
            joint_va = prepare_view(x_va, feature_count, disabled, mask_shared)
        if in_place:
            shared_tr = {"joint": joint_tr}
            shared_va = {"joint": joint_va}
        elif has_ar and has_bidir:
            shared_tr = {
                "ar_only": views_tr["ar_only"],
                "bidir_only": views_tr["bidir_only"],
                "ar_plus_bidir": joint_tr,
            }
            shared_va = {
                "ar_only": views_va["ar_only"],
                "bidir_only": views_va["bidir_only"],
                "ar_plus_bidir": joint_va,
            }
        elif has_ar:
            shared_tr = {"ar_plus_bidir": views_tr["ar_only"]}
            shared_va = {"ar_plus_bidir": views_va["ar_only"]}
        elif has_bidir:
            shared_tr = {"ar_plus_bidir": views_tr["bidir_only"]}
            shared_va = {"ar_plus_bidir": views_va["bidir_only"]}
        else:
            shared_tr = {"full": joint_tr}
            shared_va = {"full": joint_va}

    def make_views(
        train: dict[str, np.ndarray], val: dict[str, np.ndarray]
    ) -> tuple[
        np.ndarray,
        np.ndarray,
        np.ndarray,
        np.ndarray,
        np.ndarray,
        dict[str, tuple[Any, ...]],
    ]:
        names = list(train.keys())
        if len(names) == 1:
            only = names[0]
            x_train = train[only]
            y_train = y_tr
            g_train = g_tr
            b_train = base_tr
            gain_train = gain_column(train[only], feature_count)
        else:
            x_train = np.concatenate([train[name] for name in names], axis=0)
            y_train = np.concatenate([y_tr for _ in names], axis=0)
            g_train = np.concatenate([g_tr for _ in names], axis=0)
            b_train = np.concatenate([base_tr for _ in names], axis=0)
            gain_train = np.concatenate(
                [gain_column(train[name], feature_count) for name in names], axis=0
            )
        val_views = {
            name: (
                val[name],
                y_va,
                g_va,
                base_va,
                gain_column(val[name], feature_count),
            )
            for name in val
        }
        return x_train, y_train, g_train, b_train, gain_train, val_views

    fusion_report = None
    if needs_joint:
        x_tr_shared, y_tr_shared, g_tr_shared, b_tr_shared, gain_tr_shared, val_shared = (
            make_views(shared_tr, shared_va)
        )
        fusion_report = train_residual_ranker(
            "rank-fusion-v1",
            x_tr_shared,
            y_tr_shared,
            g_tr_shared,
            b_tr_shared,
            gain_tr_shared,
            val_shared,
            feature_count,
            feature_count,
            schema_version,
            out_dir / "rank-fusion-v1.bin",
            args.score_mode,
            neural_params,
            args.max_trees,
            args.max_depth,
            grid_search=args.grid_search_neural_residual,
            fixed_iterations=args.fixed_trees,
        )

    fusion_ar_report = None
    if needs_ar:
        fusion_ar_report = train_residual_ranker(
            "rank-fusion-ar-v1",
            views_tr["ar_only"],
            y_tr,
            g_tr,
            base_tr,
            gain_column(views_tr["ar_only"], feature_count),
            {
                "ar_only": (
                    views_va["ar_only"],
                    y_va,
                    g_va,
                    base_va,
                    gain_column(views_va["ar_only"], feature_count),
                )
            },
            feature_count,
            feature_count,
            schema_version,
            out_dir / "rank-fusion-ar-v1.bin",
            args.score_mode,
            neural_params,
            args.max_trees,
            args.max_depth,
            grid_search=args.grid_search_neural_residual,
            fixed_iterations=args.fixed_trees,
        )

    fusion_bidir_report = None
    if needs_bidir:
        fusion_bidir_report = train_residual_ranker(
            "rank-fusion-bidir-v1",
            views_tr["bidir_only"],
            y_tr,
            g_tr,
            base_tr,
            gain_column(views_tr["bidir_only"], feature_count),
            {
                "bidir_only": (
                    views_va["bidir_only"],
                    y_va,
                    g_va,
                    base_va,
                    gain_column(views_va["bidir_only"], feature_count),
                )
            },
            feature_count,
            feature_count,
            schema_version,
            out_dir / "rank-fusion-bidir-v1.bin",
            args.score_mode,
            neural_params,
            args.max_trees,
            args.max_depth,
            grid_search=args.grid_search_neural_residual,
            fixed_iterations=args.fixed_trees,
        )

    # Clean 树:无论 --mask-language 如何,Language* 子分一律掩码(Phase 6 v3 现有行为)。
    fusion_clean_report = None
    if needs_clean:
        clean_tr = {name: view.copy() for name, view in shared_tr.items()}
        clean_va = {name: view.copy() for name, view in shared_va.items()}
        for name in clean_tr:
            apply_language_mask(clean_tr[name], feature_count)
            apply_language_mask(clean_va[name], feature_count)
        (
            x_tr_clean,
            y_tr_clean,
            g_tr_clean,
            b_tr_clean,
            gain_tr_clean,
            val_clean,
        ) = make_views(clean_tr, clean_va)
        fusion_clean_report = train_residual_ranker(
            "rank-fusion-clean-v1",
            x_tr_clean,
            y_tr_clean,
            g_tr_clean,
            b_tr_clean,
            gain_tr_clean,
            val_clean,
            feature_count,
            feature_count,
            schema_version,
            out_dir / "rank-fusion-clean-v1.bin",
            args.score_mode,
            neural_params,
            args.max_trees,
            args.max_depth,
            grid_search=args.grid_search_neural_residual,
            fixed_iterations=args.fixed_trees,
        )

    emitted_reports = [
        report
        for report in (
            fast_report,
            fast_clean_report,
            fusion_report,
            fusion_ar_report,
            fusion_bidir_report,
            fusion_clean_report,
        )
        if report is not None
    ]
    final_neural_params = (
        emitted_reports[0].get("neural_residual")
        if args.score_mode == "neural_residual" and emitted_reports
        else None
    )
    if args.emit != "all" and len(emitted_reports) != 1:
        raise ValueError(
            f"--emit {args.emit} must train exactly one ensemble, "
            f"got {len(emitted_reports)}"
        )
    input_files = sorted(
        path
        for path in data_dir.glob("phase6_*")
        if path.is_file()
    )
    report = {
        "schema_version": schema_version,
        "feature_schema_version": schema_version,
        "feature_count": feature_count,
        "format_version": (
            FORMAT_VERSION_NEURAL_RESIDUAL
            if args.score_mode == "neural_residual"
            else FORMAT_VERSION_RESIDUAL
        ),
        "score_mode": args.score_mode,
        "neural_residual": final_neural_params,
        "residual_clamp": RESIDUAL_SCORE_CLAMP,
        "max_depth": args.max_depth,
        "max_trees": args.max_trees,
        "fixed_trees": args.fixed_trees,
        "emit": args.emit,
        "disable_features": disabled,
        "mask_language": args.mask_language,
        "mask_language_scope": args.mask_language_scope,
        "dataset_summary": summary,
        "baseline_val_base_score": base_val_metrics,
        "rank_fast": fast_report,
        "rank_fast_clean": fast_clean_report,
        "rank_fusion": fusion_report,
        "rank_fusion_ar": fusion_ar_report,
        "rank_fusion_bidir": fusion_bidir_report,
        "rank_fusion_clean": fusion_clean_report,
        "calibration": cal_report,
        "views": {
            "in_place_masks": in_place,
            "shared": sorted(shared_tr.keys()),
            "modality": sorted(views_tr.keys()),
        },
        "inputs": {
            path.name: {"sha256": sha256_file(path), "bytes": path.stat().st_size}
            for path in input_files
        },
        "exports": {
            name: {
                "sha256": sha256_file(out_dir / name),
                "bytes": (out_dir / name).stat().st_size,
            }
            for name in (
                "rank-fast-v1.bin",
                "rank-fast-clean-v1.bin",
                "rank-fusion-v1.bin",
                "rank-fusion-ar-v1.bin",
                "rank-fusion-bidir-v1.bin",
                "rank-fusion-clean-v1.bin",
                "rank-calibration-v1.bin",
            )
            if (out_dir / name).is_file()
        },
    }
    (out_dir / "phase6_train_report.json").write_text(
        json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    print("Phase 6 GBDT training complete!")
    return 0


if __name__ == "__main__":
    sys.exit(main())
