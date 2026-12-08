# 项目现状（2026-12-08 收口）

一句话：**架构已定成单阶段决策模型，并行工作只有它的调优。** 词典侧（PYD4）已实现、已验证、
未接线，冻结。除此之外的一切——8M+25M 级联、停顿线程、8M 预筛池——都是**待拆的旧路径**，
它们的历史数字只能当对照，不能再拿来当决策依据。

这份文件只做一件事：把「哪个是现在、哪个是过去、哪个是未来」写死，省得每次实验都重新争一次口径。

---

## 1. 三套代码同时在树里，只有一套是未来

| 代号 | 是什么 | 入口 | 资产 | 判定 |
|---|---|---|---:|---|
| **A 级联** | 8M 每键同步 + 25M 停顿裁决，8M 兼任预筛 | `platforms/windows/server/src/sync_rerank.rs:140`、`settle.rs:224` | 8M 7.85 + 25M 29.42 = **37.27 MiB** | **已下线**（用户口径）。树里仍是默认（`config.rs:287` `RerankModels::Dual`），属待拆。 |
| **B 单阶段决策** | 一次前向 + Set-Transformer 残差头，无停顿、无级联、无预筛 | `crates/rerank/src/decision.rs`、`crates/rerank/src/lib.rs:899 decide_unified_realtime` | `pareto-v2-w4e8-qat` **5.87 MiB** | **已定为目标。** 本树里只接在 `crates/bench/src/pareto.rs`。 |
| **C 重排器时代** | 4.25M / 24.9M 纯重排 | 已删除 | — | 死。任何「4.25M vs 24.9M」类结论作废。 |

判定规则：**以产品口径为准，不以本树默认配置为准。** 所以 A 的每一处代码都按「待拆」记账，
但**在拆掉之前不要删**——它还在 `main.rs:192 mod settle;` 上，删了这棵树编不过。

## 2. 换架构到底换到了什么（数据资产账）

| 组成 | 现在（A + PYD3） | 目标（B + PYD4） |
|---|---:|---:|
| 词典 | `main.pyd3` 13.46 MiB | `main.pyd4` **6.62 MiB** |
| 搭配表 | `collocation.bin` 4.77 MiB | 4.77 MiB（未动） |
| 模型 | 8M 7.85 + 25M 29.42 = 37.27 MiB | `pareto-v2-w4e8-qat` **5.87 MiB** |
| **合计** | **55.50 MiB** | **17.26 MiB** |

**少 38.24 MiB。** 130 MiB 常驻门限下，换模型省下的 31.40 MiB 是词典能省的 6.84 MiB 的 4.6 倍。
这也解释了为什么「决策模型定了」之后，词典的 PYD4 从「主要收益」变成「顺手收尾」。

## 3. 词典：`data/` 里三个文件并存，线上只认一个

| 文件 | 字节 | MiB | 状态 |
|---|---:|---:|---|
| `main.pyd` | 22,547,652 | 21.50 | 旧格式，留作回滚 |
| `main.pyd3` | 14,112,950 | 13.46 | **线上**（`imp.rs:518` 的加载列表第一个） |
| `main.pyd4` | 6,945,229 | **6.62** | **已实现、已验证、未接线** |

PYD4 已完成的部分（都有实测）：编码器 `scripts/experiments/pyd4_encode.py`；Rust 读取器
`crates/dict/src/lib3.rs`；等价性 `crates/dict/examples/pyd4.rs`（词形集合 0 差异、609,764 候选
集合不一致 0、简拼 20,468 键 0 差异）；native 引擎段 p99 16.96→14.21 ms；映射页常驻
13.46→6.62 MiB。详见 `PARETO_PYD4.md` §12。

**上线只差三件事**：`imp.rs:518` 的 `["main.pyd3", "main.pyd", "main.tsv"]` 加 `main.pyd4` 放最前；
打包脚本带上新文件；保留 `main.pyd3` 作回滚。**已冻结，等决策模型收口再动。**

仍未修的用户可见 bug：`celue`（策略）/ `nue`（虐待）整串无候选——词典里只有 `lve`/`nve`，
缺 `lue`/`nue` 拼写归一。零字节可修，但属输入法 Unit 层，不在词典仓。

## 4. 决策模型：已经定了，先把数字口径对齐

`target/pareto/stage1_v2/results/` 里现在有 **175 MB 的变体**，同名不同义，这是「一会一个数」的
主要来源：

| 文件 | 字节 | 是什么 |
|---|---:|---|
| `pareto-v2-w4e8-qat.safetensors` | 6,154,592 = **5.87 MiB** | 4 位权重 8 组，**当前主口径** |
| `pareto-v2-w4e4-qat.safetensors` | 4,879,088 = 4.65 MiB | 4 位权重 4 组 |
| `pareto-v2-distill-int8.safetensors` | 8,421,328 = 8.03 MiB | int8 蒸馏 |
| `*-deq-f32.safetensors` | 31,907,728 = 30.43 MiB | 反量化对照，**不是可发布档** |

另有一个容易混的口径：文档里「39.25 → 30.93 MB」说的是**单份 25M 兼任预筛与裁决**的旧方案，
和上表的 5.87 MiB 不是一回事。报数时必须带文件名，光说「模型多大」没有意义。

## 5. 工作区到底乱在哪（量化）

| 位置 | 数字 | 说明 |
|---|---|---|
| `lueying/target/` | **70 GB，70 个顶层实验目录** | 其中 15G windows-gnu、12G debug、10G dependency-check-windows 是可再生构建产物 |
| `lueying` 工作树 | 25 改 + 24 未跟踪 | 16 个在 `crates/bench`，13 个在 `crates/dict`，10 个在 `crates/core` |
| `lueying-dict` 工作树 | 9 改 + 6 删 + 11 未跟踪 | 含本轮 PYD4 的三个文件 |
| `lueying/data/` | 三份词典 + 两份模型 + 一份搭配表 | 见 §3、§2 |

## 6. 清理清单（分三档；**我一份都没删**）

| 档 | 对象 | 可回收 | 风险 |
|---|---|---:|---|
| **可删** | `target/x86_64-pc-windows-gnu`、`target/debug`、`target/dependency-check-windows`、`target/badge-commit-check` | ~37 GB | 全是 `cargo` 可再生；删完下次构建慢一次 |
| **要先问** | `target/phrase-decision-v25` 7.4G、`target/phrase-system-one-v31` 2.2G、`target/e2e` 2.2G、`target/checkpoint-build` 2.2G、`target/decision-e2e` 1.5G | ~15 GB | 都是历史回放资产，可能还在被引用 |
| **别动** | `target/release`、`target/pareto_v2`、`target/pareto`、决策模型变体 | — | 并行工作在跑 |
| **别动** | `data/rerank/*`、`platforms/windows/server/src/settle.rs` | — | 级联还没拆，删了编不过 |

## 7. 冻结线（从今天起）

| 冻结 | 理由 |
|---|---|
| 词典格式（PYD4 / 2 字节词池） | 已实现未接线，等决策模型收口 |
| 比选窗口常量（`SETTLE_COMPARED_*` / `COMPARED_MAX` / `PREFILTER_POOL`） | 属于级联，随 A 一起拆 |
| tokenizer / vocab | 决策模型调优的地基，动了所有历史回放作废 |
| 搭配表 `collocation.bin` | 决策模型 23 维特征里 `fused` 依赖它，调优期间不许动 |

**唯一可动**：决策模型的训练、量化、回放（`tools/phrase_fit/`、`crates/bench/src/pareto.rs`、
`crates/rerank/src/decision.rs`）。

## 8. 报数纪律（这次的教训）

任何结论必须同时写清三件事，缺一条就不算数：

1. **走哪个入口**——级联 `decide_settled_prefiltered`、还是有上文排序 `rank_with_local_context`、
   还是单阶段 `decide_unified_realtime`。同一个常量在不同入口下含义不同。
2. **哪份资产**——`main.pyd3` 还是 `.pyd4`，`w4e8-qat` 还是 `deq-f32`。
3. **什么口径**——语料文件、条数、是否带上文。

反例：本轮我先量了 `decide_settled_prefiltered`（级联入口）却按「线上停顿」讲，入口选错，
整段框架跟着错。数字本身在级联入口下是对的（96→384 = +86% p50、0.0pp 精度），
但**它不回答产品的问题**，因为产品没有那个入口了。

## 9. 一页速查

| 我要问 | 看哪里 |
|---|---|
| 现在产品怎么选候选 | `platforms/windows/server/src/sync_rerank.rs`（每键）、`crates/core/src/session.rs` |
| 决策模型怎么接、怎么训 | `crates/rerank/src/decision.rs`、`crates/bench/src/pareto.rs`、`docs/decision-model-experiments.md` |
| 决策模型的历史实验 | `tools/phrase_fit/`、`docs/decision-model-experiments.md` |
| 词典体积/格式 | `PARETO_PYD4.md` §1–§3、§12 |
| 词典质量（可达率/生存率） | `PARETO_PYD4.md` §4–§6、`scripts/allread_headroom.py` |
| 基准与尺子 | `docs/benchmark-design.md`、`docs/benchmark-data.md`、`PARETO_PYD4.md` §4 |
| 已被否定的方案 | `docs/CORPUS_SOURCES.md`、`docs/decision-model-experiments.md` §生产基线 |
