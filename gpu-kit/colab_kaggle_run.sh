#!/usr/bin/env bash
set -euo pipefail

# V1 Shared Neural Brain & G3 Calibration Runner
# Supports:
#   --mode smoke   : Fast CPU smoke test (<10s, synthetic 200-sample batch)
#   --mode gpu8g   : 8GB VRAM GPU (e.g. RTX 2070, batch=256, grad_accum=2, fp16 AMP)
#   --mode gpu16g  : 16GB VRAM GPU (Colab T4 / Kaggle P100 or T4, batch=512, grad_accum=1, fp16 AMP)

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODE="gpu16g"
SHARDS_DIR="${SHARDS_DIR:-$SCRIPT_DIR/shards}"
OUT_DIR="${OUT_DIR:-$SCRIPT_DIR/out}"
EPOCHS=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode) MODE="$2"; shift 2 ;;
    --shards-dir) SHARDS_DIR="$2"; shift 2 ;;
    --out-dir) OUT_DIR="$2"; shift 2 ;;
    --epochs) EPOCHS="$2"; shift 2 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$OUT_DIR"

case "$MODE" in
  smoke)
    echo "=== [V1 GPU-Kit] CPU Smoke Test ==="
    python3 "$SCRIPT_DIR/export_shards.py" \
      --synthetic-smoke \
      --out-dir "$SHARDS_DIR"
    python3 "$SCRIPT_DIR/train_shared_brain.py" \
      --shards-dir "$SHARDS_DIR" \
      --out-dir "$OUT_DIR" \
      --epochs "${EPOCHS:-2}" \
      --batch-size 64 \
      --device cpu
    python3 "$SCRIPT_DIR/calibrate_g3.py" \
      --model-dir "$OUT_DIR" \
      --min-bucket-samples 5
    python3 "$SCRIPT_DIR/verify_rust_compat.py" \
      --model-dir "$OUT_DIR"
    ;;
  gpu8g)
    echo "=== [V1 GPU-Kit] 8GB VRAM Training (RTX 2070) ==="
    python3 "$SCRIPT_DIR/train_shared_brain.py" \
      --shards-dir "$SHARDS_DIR" \
      --out-dir "$OUT_DIR" \
      --epochs "${EPOCHS:-8}" \
      --batch-size 256 \
      --grad-accum 2 \
      --lr 2e-3 \
      --device cuda \
      --amp \
      --num-workers 2
    python3 "$SCRIPT_DIR/calibrate_g3.py" \
      --model-dir "$OUT_DIR" \
      --min-bucket-samples 20
    python3 "$SCRIPT_DIR/verify_rust_compat.py" \
      --model-dir "$OUT_DIR"
    ;;
  gpu16g)
    echo "=== [V1 GPU-Kit] 16GB VRAM Training (Colab T4 / Kaggle T4 or P100) ==="
    python3 "$SCRIPT_DIR/train_shared_brain.py" \
      --shards-dir "$SHARDS_DIR" \
      --out-dir "$OUT_DIR" \
      --epochs "${EPOCHS:-8}" \
      --batch-size 512 \
      --grad-accum 1 \
      --lr 2e-3 \
      --device cuda \
      --amp \
      --num-workers 2
    python3 "$SCRIPT_DIR/calibrate_g3.py" \
      --model-dir "$OUT_DIR" \
      --min-bucket-samples 20
    python3 "$SCRIPT_DIR/verify_rust_compat.py" \
      --model-dir "$OUT_DIR"
    ;;
  *)
    echo "Unsupported --mode: $MODE (use smoke | gpu8g | gpu16g)" >&2
    exit 2
    ;;
esac

# Package compact ~2-3 MB transfer bundle (excludes large dev_logits.npz)
BUNDLE="$OUT_DIR/v1_neural_bundle.tar.gz"
tar -czf "$BUNDLE" -C "$OUT_DIR" \
  shared_brain.lyn1 \
  section28_probe.bin \
  brain_neural_compat7.bin \
  calibration_table.bin \
  calibration_table.json \
  risk_coverage_curve.json \
  brain_manifest.json

echo "=== [V1 GPU-Kit] Bundle ready: $BUNDLE ($(du -h "$BUNDLE" | cut -f1)) ==="
