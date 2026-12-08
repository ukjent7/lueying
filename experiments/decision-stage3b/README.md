# 6.23 MB 决策模型实验存档

目标是用一轮计算接替 8M 同步和 25M 停顿重排，同时减少引擎拼出来的无用候选。Colab 先蒸馏并量化 W4E8 语言模型，再训练一个集合决策头。决策头给同批候选输出排序调整量和删词概率。Rust 回放按候选共享前缀后的实际节点数控制计算量。

本目录保存 Devin Stage 3b 评测使用的 W4E8 权重（6,154,592 字节）和 INT8 决策头（76,736 字节）。权重的原始元数据和署名随文件保留。可用 `sha256sum -c SHA256SUMS` 核验。Rust 决策头测试用本目录的合成输入和对应的 PyTorch 输出做数值对照。

## 原始评测

原始结果来自本地 Linux Rust 离线回放，使用 `data/main.pyd` 和 `data/collocation.bin`。下表取同一配置 `trie-512-a002`，双模型列取 `both`。KySS 越高，按回放模型算出的选词成本越低。

| 数据集 | 首选命中率，8M+25M → W4E8 | KySS，8M+25M → W4E8 |
|---|---:|---:|
| holdout-387 | 63.6% → 63.8% | 0.2776 → 0.3039 |
| v30-test-320 | 80.3% → 77.5% | 0.3548 → 0.3454 |
| user-v4-50 | 60.0% → 56.0% | 0.2318 → 0.2672 |

- 模型权重总计 39.25 MB → 6.23 MB，减少 84.1%。
- 757 句中发出 14,573 条删词决定。逐字完全匹配的目标涉及 0 句，按评测的文本归一化口径匹配的目标涉及 15 句。总删词数包含模型决定删除的所有候选。
- `trie-512` 逐键模型耗时 p50 / p95 为 15.87 / 39.79 ms。双模型同步段为 4.25 / 13.70 ms，两段都执行时为 69.51 / 150.85 ms。三组数字来自相同的 100 句开发集，计时路径各自不同。
- 4.96 MB 的 W4E4 对照在 `trie-512-a002` 删掉了 2 句精确目标。全量汇总见 [Stage 3b 回放](devin-stage3b-results.md)。

## 回放入口

从仓库根目录运行。原实验的 holdout 分片和 v30 样本通过本地路径传入，报告仅保留聚合数据。使用任意兼容 TSV 可以确认权重加载和推理。Windows 真机输入延迟和 130/200 MB 进程内存目标待测。

```sh
cargo run --release -p lueying-bench -- pareto unified \
  --dict data/main.pyd --gram data/collocation.bin --rerank-dir data/rerank \
  --model-file experiments/decision-stage3b/pareto-v2-w4e8-qat.safetensors \
  --head-file experiments/decision-stage3b/sethead-w4e8-int8.safetensors \
  --corpus dicts/eval-user-v4.tsv --skip-latency \
  --a001 0.843 --a002 0.800 --out target/pareto/replay.json
```

原始汇总来自 Devin 的实验工作树。此存档的回放以当前主线候选生成和双模型规则为基线。Windows 发布仍使用现有双模型配置。

存档复核重跑了 `user-v4-50`。双模型首选 60.0%，W4E8 首选 56.0%。W4E8 的 KySS 为 0.2672，共发出 1,974 条删词决定，涉及 0 句精确目标、3 句归一化匹配目标，与原汇总一致。
