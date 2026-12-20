# core-v5 交接

## 根因判断

根因在交付链路的校准所有权和隐式门禁，不在排序模型本身。

1. `tools/spec_v1_clean.py package` 原先把 GPU bundle 中的 `calibration_table.bin` 丢弃，改用 Rust `fit` 生成的 `neural.lyc`。该表只从 Rust 的稀疏 margin 候选收集样本，且每个 bucket 使用 `(g+1)/(n+3)`、`(j+1)/(n+3)`。低于约 100 个样本时，即使没有 junk 也无法满足 `junk <= 100`。
2. 这张表使用 `[1,2048,4096,2]` profile。Rust 每次生产查询随后调用 `restrict_margin`，只保留满足 2048/4096 分差的完整候选，其余候选先被清空，再进入严格质量门禁。评测里的 `filtered_all` 漏斗正是这一清场的结果。开池排序更好因此不能转化为交付。
3. GPU `calibrate_g3.py` 报告的是完整 dev_calib 上的神经质量校准，和被 package 覆盖的 Rust margin 表不是同一张表，故二者覆盖率差距巨大。

这解释了纯统计和神经档放行几乎一致，也解释了 `open5` 明显优于 P 而 `released_exact` 接近零。严格 `good >= 9500`、`junk <= 100` 没有放宽。

## 本分支改动

- package 直接携带 GPU bundle 的 `calibration_table.bin`，只做 digest 校验和 neural artifact restamp。Rust `fit` 仍运行，作为候选链路结构回放，不再覆盖 GPU G3 校准。
- 新表使用 quality profile `[1,0,0,0]`。运行时启用 NeuralBrain quality head，取消生产查询中隐式 `restrict_margin` 清场。旧 margin helper 和相关单测仍保留，便于兼容性测试。
- `Calibration::lookup` 对缺失 cell 只沿 context、continuation、edit、approx、alias 维度确定性回退，保持 source 与长度维度不变。回退返回的 bucket 同时用于 estimate 和 threshold lookup，因此仍是 fail-closed 的严格门禁。
- loader 接受非 margin 的 quality profile。元数据阈值名改为 `stat-quality-lyc1` / `neural-quality-lyc1`。
- 新增 `quality_profile_accepts_parent_bucket_backoff` 单测。

## 已实测

- `cargo test --offline -p lueying-core --lib --no-fail-fast`
  - 463 passed，8 ignored，0 failed。
- 新增 quality profile / parent bucket 回退测试通过。
- `git diff --check` 通过。

本机没有等待中的 `eval-assets/READY`，因此没有做 800 题真实 Rust 回放，也没有做 ABBA、云端训练或 Windows 构建。

## PI 执行命令

等待 `/home/kk/lueying-ime/redesign/eval-assets/READY` 出现后，在本分支同步源码并执行四档。下面的 `ROOT` 是 PI 自己的隔离输出目录。

```bash
ROOT=/home/kk/lueying-ime/redesign/core-v5-run
CORPUS=/home/kk/lueying-ime/redesign/eval-assets/corpus
BUNDLE=/home/kk/lueying-ime/redesign/neural_v3/v1_neural_bundle.tar.gz
SHARDS=/home/kk/lueying-ime/redesign/neural_v3

python3 tools/spec_v1.py train calibrate --clean std --root "$ROOT" --corpus "$CORPUS"
python3 tools/spec_v1.py pack release --clean std --root "$ROOT" --corpus "$CORPUS"
python3 tools/spec_v1.py pack reproduce --clean std --root "$ROOT" --corpus "$CORPUS"
python3 tools/spec_v1.py update faults --clean std --root "$ROOT" --corpus "$CORPUS"
python3 tools/spec_v1.py quality dev --clean std --root "$ROOT" --corpus "$CORPUS"

python3 tools/spec_v1.py train calibrate --clean std --root "$ROOT" --corpus "$CORPUS" --bundle "$BUNDLE" --shards "$SHARDS"
python3 tools/spec_v1.py pack release --clean std --root "$ROOT" --corpus "$CORPUS" --bundle "$BUNDLE" --shards "$SHARDS"
python3 tools/spec_v1.py pack reproduce --clean std --root "$ROOT" --corpus "$CORPUS" --bundle "$BUNDLE" --shards "$SHARDS"
python3 tools/spec_v1.py update faults --clean std --root "$ROOT" --corpus "$CORPUS" --bundle "$BUNDLE" --shards "$SHARDS"
python3 tools/spec_v1.py quality dev --clean std --root "$ROOT" --corpus "$CORPUS" --bundle "$BUNDLE" --shards "$SHARDS"
```

将 `std` 替换为 `lite` 重复一次。四档都要检查 `pack release == pack reproduce`、faults 全通过、`good >= 9500`、`junk <= 100`、hold 仍只用于最终评测。重点验收 `filtered_all` 显著下降、`released_exact` 增加且放行项全部命中。若 quality dev 仍显示 GPU bundle 被覆盖，说明 cloud 侧没有使用本提交的 `tools/spec_v1_clean.py`。

不需要重训 GPU，也不需要重导 shards。只有当 bundle digest、vocab 或 probes 与 `neural_v3` 不一致时，才停止并重新取得同一 bundle，而不是在 hold 上拟合阈值。
