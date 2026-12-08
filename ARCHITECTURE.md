# 掠影：唯一主路径

> **这份文件是仓库入口。读这个仓库先读这一页。**
> 与本文冲突的其它文档以本文为准；本文没提到的旧描述一律视为历史。

## 1. 现在是什么

主路径 = **单阶段决策模型**：一次前向 + Set-Transformer 残差头，无停顿、无极联、无预筛。

旧架构 = **8M 每键同步 + 25M 停顿裁决 + 8M 预筛**。产品侧已下线；代码还在树里，
唯一合法用途是当决策模型的**对照臂**（`crates/bench/src/pareto.rs` 里那两条 `rank_context_prefiltered`）。

## 2. 「逻辑不统一」的量化（2026-12-08 实测引用面）

| 路径 | 引用它的文件数 | 代表符号 |
|---|---:|---|
| **主路径** | **3** | `decide_unified_realtime`、`rank_realtime_*`、`DecisionHead` |
| 旧架构 | **20** | `decide_settled*`、`rank_with_local_context*`、`prefiltered_order`、`PREFILTER_POOL`、`SETTLE_COMPARED_*`、`can_skip_25m`、`RerankModels` |

**20 : 3。** 这个比例就是「一会决策模型一会重排模型」的来源：旧架构的符号面比主路径大 6 倍，
任何按符号搜索的动作都会先撞到旧架构。

## 3. 只读这些（主路径，可改）

| 层 | 文件 | 行数 | 职责 |
|---|---|---:|---|
| 决策头 | `crates/rerank/src/decision.rs` | 535 | Set-Transformer 残差头（打分 / 剪枝） |
| 单阶段入口 | `crates/rerank/src/lib.rs:899` `decide_unified_realtime` | — | trie 预算窗口 → LM 打分 → 头 → 剪枝，一次走完 |
| 训练与回放 | `tools/phrase_fit/`、`crates/bench/src/pareto.rs` | — | 训练、量化、回放、预算臂 |
| 文档 | `docs/decision-model-experiments.md` | 86 | 实验索引（唯一活文档） |
| 模型 | `target/pareto/stage1_v2/results/pareto-v2-w4e8-qat.safetensors` | 5.87 MiB | 主口径；`deq-f32` 是对照，不可发布 |

## 4. 不要读、不要新增引用（旧架构，待归档）

| 文件 | 行数 | 是什么 | 何时走 |
|---|---:|---|---|
| `crates/rerank/src/lib.rs`（级联部分） | ~600/1532 | `decide_settled*`、`rank_with_local_context*`、`prefiltered_order`、`settle_budget()`、`prefilter_pool()` | 第 1 步 |
| `platforms/windows/server/src/settle.rs` | 316 | 25M 停顿线程、模型装载与 TTL 卸载 | 第 2 步 |
| `platforms/windows/server/src/sync_rerank.rs` | 163 | 每键 8M 重排线程（走 `rank_context_with_gap` → 96/384 窗口） | 第 2 步 |
| `crates/core/src/session.rs` | ~120/399 | `rank_context*`、`decide_settled`、`can_skip_25m` | 第 3 步 |
| `crates/bench/src/{settle,attribution,noise,learn_sim,shared,conversion,prod_order,pool_dump,prod_order_route}.rs` | — | 级联时代的评测器 | 第 4 步 |
| `data/rerank/rerank-8m.ort`、`rerank-25m.ort` | 37.27 MiB | 级联权重 | 第 5 步 |

## 5. 数据资产：只有四份是活的

| 文件 | MiB | 状态 |
|---|---:|---|
| `data/main.pyd3` | 13.46 | **已退役**：Rust 读写路径都已删除；要回滚得先用 `lueying-dict/scripts/pyd4.py` 转成 pyd4 |
| `data/main.pyd4` | **6.62** | **已发布并接线**：`v0.3.0-beta.1` 资产，sha256 `9b5e0ba2…`；`fetch_dict.sh` 已钉；服务端/设置/打包/安装器四处优先它。尺子 `--dict` 与 assets 校验收口已切到 pyd4（2026-12-08） |
| `data/collocation.bin` | 4.77 | 决策模型 23 维特征依赖它，**训练期间不许动** |
| `pareto-v2-w4e8-qat.safetensors` | 5.87 | 主口径模型 |
| `data/main.pyd` | 21.50 | 旧格式，只作回滚 |
| `data/rerank/*` | 37.27 | 旧架构，只作对照臂 |

内存账：改造前基线 55.50 MiB（pyd3+搭配表+8M+25M）→ 目标 17.26 MiB（pyd4+搭配表+决策模型），
**少 38.24 MiB**。换模型占 31.40，换词典占 6.84。
### 5.1 尺子、产品、发布三处都量 pyd4（2026-12-08 收口）

| 谁 | 用哪份 | 证据 |
|---|---|---|
| **CI 准确率尺子** | `data/main.pyd4`（6.62 MiB） | `tools/bench_accuracy.py:181`（assets）与 `:265`（`--dict`），sha256 钉在 `tools/fetch_dict.sh` |
| **运行时** | 优先 `main.pyd4`，回滚 `main.pyd`（pyd3 已退役） | `platforms/windows/server/src/imp.rs` 优先加载列表 |
| **本轮所有实验** | `data/main.pyd4` | 命令里的 `--dict data/main.pyd4` |
| **发布** | `data/main.pyd4`（6.62 MiB） | Release `v0.3.0-beta.1` 资产，`fetch_dict.sh` 钉 `9b5e0ba2…`，实跑下载校验通过 |

**2026-12-08 之前这里是裂的**：尺子量 `main.pyd`（PYD2，11-29），产品跑 `main.pyd3`（12-04），
两份内容不同——pyd3 是 main.pyd 的真子集，少 16 个词（长专名/俗语）和 741 条异读，反方向 0 条。
于是任何「准确率掉了/涨了」的判断都可能只是两份词典的差，这是「一会一个数」在数据层的根源。

**现在两边都是 pyd4。** 同命令对照（50 例 / 1,142 键）：`top1 = 29/50 = 58.0%` 两份完全相同，
词典耗时 1605.9 → 828.4 ms（简拼 1096.1 → 446.6），引擎 p50 4.79 → 3.94、p99 18.15 → 14.16。

仍然读 PYD2 的地方（内容口径与 pyd4 差那 16 个词）：`tools/phrase_fit/{train.py,lexicon/terms.py,
lexicon/pack.py,shortlist/prepare.py,junction_gain/replay.py,shape_shortlist/replay.py,
continuations/evidence.py}`、`tools/bench_shard.sh`。它们直接解析 PYD2 记录，切过去需要 PYD4 的
Python 读取器；这是数据准备管线，不影响尺子与产品。

### 5.2 决策模型有 175 MB 变体：报数必须带文件名

`target/pareto/stage1_v2/results/` 里同名不同义，这是「一会一个数」的另一个来源：

| 文件 | 字节 | 是什么 |
|---|---:|---|
| `pareto-v2-w4e8-qat.safetensors` | 6,154,592 = **5.87 MiB** | 4 位权重 8 组，**当前主口径** |
| `pareto-v2-w4e4-qat.safetensors` | 4,879,088 = 4.65 MiB | 4 位权重 4 组 |
| `pareto-v2-distill-int8.safetensors` | 8,421,328 = 8.03 MiB | int8 蒸馏 |
| `*-deq-f32.safetensors` | 31,907,728 = 30.43 MiB | 反量化对照，**不是可发布档** |

另有一个易混口径：文档里「39.25 → 30.93 MB」说的是**单份 25M 兼任预筛与裁决**的旧方案，
和上表的 5.87 MiB 不是一回事。光说「模型多大」没有意义，必须带文件名。

## 6. 归档顺序（每步都能编过；未执行，等安静窗口）

| 步 | 动作 | 为什么零破坏 |
|---|---|---|
| 1 | 把级联的 `impl Rerank` 块整体挪到 `crates/rerank/src/cascade.rs`，`lib.rs` 里 `mod cascade; pub use cascade::*;` | Rust 允许 impl 分文件；`pub use` 让 20 个调用点**一行不改** |
| 2 | `settle.rs` / `sync_rerank.rs` → `platforms/windows/server/src/cascade/`；`RerankModels` 只剩单模型 | 只影响默认配置，bench 仍可显式选对照臂 |
| 3 | `crates/core/src/session.rs` 的级联函数改 `#[deprecated(note = "旧架构，随级联拆除")]` | 只出警告，不改语义 |
| 4 | 9 个级联评测器移进 `crates/bench/src/archive/`（保留 `pareto.rs` 的对照臂） | 对照臂不拆，验收才有参照 |
| 5 | 删 `data/rerank/*`、`data/main.pyd`；文档 `benchmark-reevaluation.md` 进 `docs/archive/` | 数据与文档，最后动 |

**第 1 步是分水岭**：做完之后，`crates/rerank/src/lib.rs` 只剩主路径 + 共享打分原语，
「按符号找代码」不会再先撞到旧架构。

## 7. 冻结线（决策模型调优期间）

| 冻结 | 理由 |
|---|---|
| tokenizer / vocab | 动了所有历史回放作废 |
| `collocation.bin` | 决策模型特征依赖 |
| 词典格式 / 发布资产 | PYD4 已发布（`v0.3.0-beta.1`，sha 钉在 `fetch_dict.sh`）；再改必须同步 Release + pin + re-baseline |
| 比选窗口常量 | 属于旧架构，随级联一起走 |

**唯一可动**：`tools/phrase_fit/`、`crates/bench/src/pareto.rs`、`crates/rerank/src/decision.rs`。

## 8. 报数纪律

任何结论必须同时写清三件事，缺一条不算数：

1. **走哪个入口**——`decide_unified_realtime` / `rank_with_local_context` / `decide_settled_prefiltered`。
2. **哪份资产**——`main.pyd4` 还是 `main.pyd`，`w4e8-qat` 还是 `deq-f32`。
3. **什么口径**——语料文件、条数、是否带上文。

反例：曾用级联入口 `decide_settled_prefiltered` 的数字去回答决策模型的问题，入口错、全段错。

## 9. 速查

| 我要问 | 看哪里 |
|---|---|
| 现在产品怎么选候选 | `platforms/windows/server/src/sync_rerank.rs`（每键）、`crates/core/src/session.rs` |
| 决策模型怎么接、怎么训 | `crates/rerank/src/decision.rs`、`crates/bench/src/pareto.rs`、`docs/decision-model-experiments.md` |
| 决策模型的历史实验 | `tools/phrase_fit/`、`docs/decision-model-experiments.md` |
| 词典体积 / 格式 | `PARETO_PYD4.md` §1–§3、§12（在 lueying-dict 仓） |
| 词典质量（可达率 / 生存率） | `PARETO_PYD4.md` §4–§6、`scripts/allread_headroom.py` |
| 基准与尺子 | `docs/benchmark-design.md`、`docs/benchmark-data.md`、`tools/bench_accuracy.py` |
| 哪些实验别重跑 | `docs/benchmark-reevaluation.md` |

## 10. 工作区现状（会变，别当永久事实）

2026-12-08：`target/` **70 GB / 70 个实验目录**，其中约 37 GB 是可再生的
（`windows-gnu` 15G、`debug` 12G、`dependency-check-windows` 10G、`badge-commit-check` 1G）。
`data/` 两份活词典（pyd4 线上、pyd 回滚；pyd3 已退役）+ 搭配表 + 38 MB 级联权重。
清 `target` 只删上面四类，别碰 `release`、`pareto*`。
