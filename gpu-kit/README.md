# V1 Shared Neural Brain & G3 Quality Calibration Kit (`gpu-kit`)

Strictly implements `redesign/SPEC-V1.md` (§3.2, §4, §5, §7.2–§7.3) and matches the Stage 3 Rust interfaces in:
- `lueying-v1-dev/crates/core/src/v1/{brain.rs,brain_neural.rs,brain_stat.rs,action.rs,solver.rs}`
- `lueying-v1-dev/crates/dict/src/v1/language.rs`

> **0C Isolation Rule**: `export_shards.py` only reads non-sealed corpus files, refuses any `sealed_blind*` path, and unconditionally drops documents with `int(sha256(doc_id), 16) % 5 == 0` from every split. Never upload raw private material or `sealed_blind_v1/` to Colab/Kaggle.

---

## 1. Kit Contents

| File | Purpose | Dependencies |
|---|---|---|
| `v1_contract.py` | Frozen V1 `BucketId`, `token(c)`, `Estimate` bp invariants, `LYN1` binary format, exact `Language::probe` (20B) & `NeuralBrain::load` (7B) encoders/verifiers | Python stdlib only |
| `export_shards.py` | Derives keystroke/reading-aligned `.npz` shards (full pinyin, initial/abbr, mixed, QWERTY typo, Other/Junk hard negatives, colloquial alias, authorized vs empty left-context, prefix cuts); preserves polyphone ambiguity, excludes hold in-code, and bounds candidate/LM tables | Python stdlib only (runs directly on cloud CPU box) |
| `train_shared_brain.py` | PyTorch **~1.84M parameter** Shared Neural Brain (`RightKeys(6)` conv1d + 96-dim projected GRU context + sparse candidate dot-product + `keep_hint` + 3-class `Good/Other/Junk` quality head), int8 quantization & binary export | PyTorch + NumPy |
| `calibrate_g3.py` | Cluster-isolated (`calib_fit` / `thresh_select`) calibration for **both** `StatBrain` & `NeuralBrain`, strict threshold grid search starting at `good >= 9500, junk <= 100`, 10-bin ECE/Brier & risk-coverage curve export, re-stamps `section28_probe.bin` & `shared_brain.lyn1` | NumPy |
| `verify_rust_compat.py` | Verifies 100% binary & semantic agreement with Stage 3 Rust `Language::probe`, `NeuralBrain::load`, `Estimate::new`, `Threshold`, `BucketId`, `LYN1`/`LYC1` | Python stdlib only |
| `colab_kaggle_run.sh` | One-command launcher (`--mode smoke | gpu8g | gpu16g`) that produces `v1_neural_bundle.tar.gz` | Bash |
| `data/{readings,colloquial,conflicts}.tsv` | Canonical reading tables (8,105 chars, 2,120 polyphones) & audited colloquial aliases | — |

The quality feature vector is runtime-closed. Feature 8 (`competitor_margin`)
and feature 13 (polyphone ratio) are neutral in both export and Rust inference.
Observed same-key target/competitor pairs are represented by their Good/Other/
Junk labels and supervise only the quality head.

The edge-ranking loss is exactly the deployed Rust ranking term
(`brain_neural.rs::char_term`): each target character contributes its log
softmax over the **whole vocabulary**, evaluated at the character's own
reading end (`span_ends`).  Rust passes every character of a multi-character
lexicon edge at its own reading end as well (`ArcEdge::ends`), so training
and inference condition on the same key position.  Only rows whose candidate
is the user's text train this loss.  The learned residual is not part of the
ranking term (it is kept only in the frozen LYN1 probe view).  The former
9-way loss added the residual to the positive slot only, which made
`dev_edge_top1` trivially ~1.0 and turned the residual plus the softmax's
free per-position offset into an unbounded per-character bonus at runtime.
The current Rust release still uses
the statistical margin ladder for long-candidate admission and does not consume
a neural quality estimate in that mode. `calibrate_g3.py` fails before writing
artifacts if a complete long-candidate bucket with enough selection samples is
absent. This prevents a bit-256 exporter regression from turning every full
composition into an out-of-domain estimate.

---

## 2. Step-by-Step Workflow

### Step A — Export Shards on the Cloud Dev Box (Pure Stdlib, CPU)
On `instabox` (`/data/workspace/corpus/gpu_kit/`):

```bash
python3 /data/workspace/corpus/gpu_kit/export_shards.py \
  --train-jsonl /data/workspace/corpus/train_clean/train.jsonl \
  --dev-jsonl   /data/workspace/corpus/train_clean/dev_calib.jsonl \
  --out-dir     /data/workspace/corpus/gpu_kit/shards_v1 \
  --shard-size  65536 \
  --max-train-samples 1000000 \
  --max-dev-samples   80000 \
  --seed 20261219
```

Pack the kit + shards for transfer to Colab / Kaggle / extra GPU:
```bash
tar -czf /data/workspace/corpus/gpu_kit/v1_shards_and_kit.tar.gz \
  -C /data/workspace/corpus gpu_kit
```
*(1M train + 80K dev compressed `.npz` shards are ~110–150 MB.)*

---

### Step B — Train & Calibrate on GPU (Colab / Kaggle / RTX 2070)

Unpack on your GPU node and run `colab_kaggle_run.sh`:

#### Option 1: Google Colab (T4 16GB) or Kaggle (T4 / P100 16GB)
```bash
tar -xzf v1_shards_and_kit.tar.gz
bash gpu_kit/colab_kaggle_run.sh \
  --mode gpu16g \
  --shards-dir gpu_kit/shards_v1 \
  --out-dir    gpu_kit/out_v1 \
  --epochs 8
```

#### Option 2: Extra GPU (RTX 2070 8GB VRAM)
```bash
tar -xzf v1_shards_and_kit.tar.gz
bash gpu_kit/colab_kaggle_run.sh \
  --mode gpu8g \
  --shards-dir gpu_kit/shards_v1 \
  --out-dir    gpu_kit/out_v1 \
  --epochs 8
```

#### Option 3: Fast CPU Smoke Test (<10 seconds, 200 synthetic samples)
```bash
bash gpu_kit/colab_kaggle_run.sh \
  --mode smoke \
  --shards-dir /tmp/v1_smoke_shards \
  --out-dir    /tmp/v1_smoke_out
```

---

## 3. VRAM Budget & Expected Throughput (~1.84M Parameters)

| Hardware | Mode | Batch × Accum | AMP | Peak VRAM | Est. Time / Epoch (1M samples) | 8 Epochs Total |
|---|---|---|---|---|---|---|
| **RTX 2070 (8 GB)** | `gpu8g` | `256 × 2` (eff 512) | fp16 | **~1.4 GB** | ~35–50 s | **~5–7 min** |
| **Colab T4 (16 GB)** | `gpu16g` | `512 × 1` | fp16 | **~2.1 GB** | ~25–35 s | **~4–5 min** |
| **Kaggle P100 / T4 (16 GB)** | `gpu16g` | `512 × 1` | fp16 | **~2.1 GB** | ~20–35 s | **~3–5 min** |
| **CPU Smoke (200 samples)** | `smoke` | `64 × 1` | off | RAM <300 MB | ~0.5 s | **<5 s** |

---

## 4. Exported Bundle & Bring-Back to `lueying-v1-dev` (G2 / G3 / G6)

`colab_kaggle_run.sh` packages `out_v1/v1_neural_bundle.tar.gz` (**~1.8–2.5 MB** compressed, ~2.0 MB uncompressed int8):

| Artifact | Size | Rust Consumer |
|---|---|---|
| `shared_brain.lyn1` | ~1.95 MB | Full V1 `NeuralBrain` int8 weights + scales + golden scalar/SIMD probes |
| `section28_probe.bin` | 20 B | `LYM1` optional section 28 -> `crates/dict/src/v1/language.rs::Language::probe(1, cal_u32)` |
| `brain_neural_compat7.bin` | 7 B | Stage 3 scaffold -> `crates/core/src/v1/brain_neural.rs::NeuralBrain::load` |
| `calibration_table.bin` | ~1–4 KB | `LYC1` per-bucket `[min_good, max_junk]` + validated counts (`brain_stat.rs::Calibration`) |
| `calibration_table.json` | ~10–30 KB | Human-readable signed thresholds, temperature/isotonic LUT, `calibration_digest_sha256` |
| `risk_coverage_curve.json` | ~20 KB | Full `StatBrain` vs `NeuralBrain` risk-coverage curve, 10-bin ECE & Brier |
| `brain_manifest.json` | ~2 KB | SHA-256 checksums, param count, `RightKeys(6)`, `ScoreScale(256)`, quant MAE |

### Bring-Back & Verification Steps
1. Download ONLY `v1_neural_bundle.tar.gz` (~2 MB) back to the cloud CPU box (and/or Windows MSVC build box).
2. Extract into the isolated V1 asset build directory (e.g. `spec-v1/assets_neural/`) and re-verify digests & probes on CPU:
   ```bash
   python3 gpu_kit/verify_rust_compat.py --model-dir spec-v1/assets_neural
   ```
3. Inspect `calibration_table.json` -> confirm `neural_brain.status == "G3_PASS_CI95"` and `ece_ok == true` (`ECE <= 0.03`) before embedding `section28_probe.bin` + `shared_brain.lyn1` + `calibration_table.bin` into `language.lym`.
4. Run Stage 3 Rust G2/G3/G6 verification in `lueying-v1-dev`:
   ```bash
   V1_ASSETS=spec-v1/assets_neural V1_EVAL=1 \
     cargo test --release -p lueying-core v1::stage3:: -- --ignored --nocapture
   ```

## Runtime calibration boundary

GPU 训练负责共享编码、边排序和终点 utility 预训练。部署前必须使用 Rust
`clean_eval` 的 `quality dev` 回放，在真实候选和同键竞争上生成最终
`neural.lyc`。该 LYC1 文件才是生产准入依据。不要用 `dev_logits.npz` 或
合成 `margin` 字段替代真实 Rust 回放，也不要因为某个桶样本不足而放宽
`good >= 9500 bp` / `junk <= 100 bp`。
