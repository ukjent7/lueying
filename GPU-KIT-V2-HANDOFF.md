# GPU-kit v2 交接单

本版把终点 `terminal_score` 纳入训练，目标为真实候选质量效用。训练负样本只取训练语料中真实出现、且逐字满足同一声韵键可达性的竞争串，缺少可证明竞争者时丢弃样本。`shared_brain.lyn1` manifest 记录 tensor profile，Rust loader 对固定 profile 做 fail-closed 校验。门禁仍是 `good >= 9500 bp`、`junk <= 100 bp`，没有使用 sealed blind 或放宽阈值。

## 云端 CPU 导出

```bash
cd /home/kk/lueying-ime/redesign/gpu-kit
python3 export_shards.py \
  --train-jsonl /data/workspace/corpus/train_clean/train.jsonl \
  --dev-jsonl /data/workspace/corpus/train_clean/dev_calib.jsonl \
  --out-dir /data/workspace/gpu-kit-v2/shards \
  --max-train-samples 1850000 --max-dev-samples 80000
```

不要把 `/data/workspace/corpus/sealed_blind_v1/` 作为任何输入。导出完成后把 `shards/` 原样同步到 Colab/Kaggle。

## Colab T4 / Kaggle GPU 训练

```bash
cd /content/gpu-kit
SHARDS_DIR=/content/gpu-kit-v2/shards \
OUT_DIR=/content/gpu-kit-v2/out \
bash colab_kaggle_run.sh --mode gpu16g \
  --shards-dir "$SHARDS_DIR" --out-dir "$OUT_DIR" --epochs 8
```

回传 `out/v1_neural_bundle.tar.gz`、`out/brain_manifest.json`、`out/calibration_table.json`、训练日志和实际 seed。先执行 smoke 互操作，再提交云端评测。

## 本地 Rust 金样互操作

```bash
cd /home/kk/lueying-ime/lueying-gpu-kit-v2
python3 tools/spec_v1_stage5.py 'bundle compat'
python3 tools/spec_v1_stage5.py 'g6 calibrated-latency'
```

## 云端 15,002 键评测

```bash
cd /home/kk/lueying-ime/lueying-v1-dev
python3 tools/spec_v1_clean.py quality dev \
  --clean std --root /data/workspace/clean-eval-runs/v2 \
  --bundle /data/workspace/gpu-kit-v2/out/v1_neural_bundle.tar.gz \
  --shards /data/workspace/gpu-kit-v2/shards
python3 tools/spec_v1_stage5.py 'g6 calibrated-latency'
```

评测报告必须保留 15,002 键分母、fit/hold digest、seed、bundle digest、每桶 good/junk/abstain 和 ABBA 顺序。不得把 hold（`sha256(doc_id) % 5 == 0`）回灌到训练、特征选择或阈值拟合。
