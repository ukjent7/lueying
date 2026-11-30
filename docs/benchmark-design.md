# 基准设计

这份文档说明：我们为什么测、测什么、怎么判、哪些数字可以信。  
目标不是让 CI 变绿，而是让每次改引擎时，能回答一个产品问题：

> 用户打字是更准了、更快了，还是只是某几条测试更好看了？

## 一句话原则

**Top-1 只在“产品明确要求它必须第一”时才是门禁；同音词、单音节、写法差异只查“能不能出来”。**

## 1. 先定用途

### 要测的真实能力

- 中文拼音输入：全拼、简拼、口语异读（zhei/nei）
- 模糊音、手误、缺字母补全
- 词、短语、整句、带上下文的输入
- 候选可达性：正确项在不在前五，翻页能不能找到
- 学习/个性化：选过一次后是否更容易再选到
- 交互性能：p50/p95 延迟、首键开销、按键/选词成本
- 稳定性：不崩、不丢候选、不误上屏

### 不测什么

- 不把 UI 像素、日志写入、模型加载时间混进准确率
- 不把“AI 觉得应该第一”当成用户事实
- 不拿训练/调参用过的数据当最终准确率
- 不用 25 条探针代表整体准确率

## 2. 能力矩阵（ECBD）

参考 ECBD 的五个模块：Capability、Content、Adaptation、Assembly、Evidence。

| 能力 | 证据 | 当前落点 |
|---|---|---|
| 精确全拼/简拼 | top-1、top-5 | 共享语料、主词典探针 |
| 模糊音/手误 | top-1、纠错成功率 | 模糊/手误语料、探针 |
| 补全/缺字母 | 首选、是否出现 | `dianna` 补全探针 |
| 分词/整句 | top-1、CER | 整句语料 |
| 上下文 | 有/无上下文对比 | 共享语料 context 列 |
| 候选可达性 | top-5、翻页/选中成本 | 候选准确率报告 |
| 学习 | 重复输入后的提升 | 学习模拟 |
| 性能 | p50/p95/p99 | 延迟基准 |
| 稳定性 | 不崩、不误上屏 | 场景 E2E |

每个测试都应该能回答：

```text
它测的是哪个能力？
这个输入为什么能代表真实使用？
失败时说明产品出了什么问题？
```

## 3. 四层测试

| 层 | 内容 | 频率 | 是否门禁 |
|---|---|---|---|
| L0 行为 | 词存在、补全、标点、不崩 | 每个 PR | 是 |
| L1 场景 | 固定输入 + 固定上下文 + 明确断言 | 每个 PR | 是 |
| L2 统计 | held-out 语料的 top-1/top-5/CER | nightly/release | 是（看趋势） |
| L3 体验 | 延迟、按键/选词成本、学习 | nightly | 看门限 |
| L4 挑战 | 真实用户失败案例、动态新增 | 定期/手动 | 不进日常 CI |

L0/L1 用 CheckList 的三种测试：

- **MFT（最小功能）**：`nihao` 必须能出「你好」；由场景和主词典探针承担
- **INV（不变性）**：同一输入冷启动重复、PageDown/PageUp 往返后候选顺序不变；
  实现在 `crates/bench/src/behavioral.rs`
- **DIR（方向性）**：补全更多字母后正确项不能从有到无/变差；有搭配表时，
  上文应把正确项往前提。无搭配表时上下文项标 `SKIP`，不把“没有模型”
  当成失败。`gongshi→公司` 是反例，只做诊断，不判红。

## 4. 探针规则

代码在 `crates/bench/src/scenarios.rs`，`Probe` 有两种执行方式：

```rust
ProbeKind::Top       // 只用于高频、基本无歧义、产品确认过的词
ProbeKind::Contains  // 只要求候选里能出现，不规定第一
```

规则：

1. 同音词都成立 → `Contains`
2. 单音节没有上下文 → `Contains`
3. 只是写法不同 → `Contains`
4. 补全/异读行为 → 可以用 `Top`，但说明写清楚
5. 没有来源的主观偏好 → 不进 CI
6. 以后需要“相对排名”时再加 `Above`，不要用 `Top` 硬凑

### 当前探针清单

**Top（高频/行为明确）**

`nihao→你好`、`dianna→电脑`（补全）、`xiexie→谢谢`、`zhongguo→中国`、`women→我们`、`xianzai→现在`、`diannao→电脑`、`gongzuo→工作`、`shangban→上班`、`xuexi→学习`、`jintian→今天`、`tianqi→天气`、`zheige→这个`、`neige→那个`、`zheixie→这些`、`shima→是吗`、`neng→能`、`deng→等`

**Contains（有歧义，只查存在）**

`shijian→时间`、`shide→是的`、`nanshen→男神`、`wasai→哇塞`、`di→第`、`yue→月`、`rui→睿`

**已删除**

`zhonghe→中和` 不再做 top-1 门禁。  
「中和」和更常用的模糊词「综合」都成立；谁第一是产品取舍，不是客观对错。如果产品要锁精确读音优先，应先改引擎策略，再用带上下文的真实用例验收。

## 5. 数据与防过拟合

### 数据来源

- 真实语料优先：共享语料、SIGHAN/CSC 类语料、实际打字记录
- 探针只做冒烟，不当准确率
- 每个用例写明来源：真实语料 / 产品确认 / 仅冒烟

### 训练/开发/测试

- 调词典、调权重、调阈值用 **dev**
- 最终数字只看 **test**
- test 标签冻结；不能因为当前输出变了就改期望
- 需要改期望时，必须记录“为什么改”，并确认不是为了让 CI 变绿

### 防过拟合

- 不用测试集调参
- 不反复用同一批 probe 调词典
- 保留 held-out；有条件时加动态挑战集
- 定期做 contamination 检查
- 数据卡与私有 holdout 规则见 [基准数据卡](benchmark-data.md)
- 报告样本量和不确定性；25 条不能代表 2000 条
- 做错误分类：未入池、解码没组出、重排没顶上、门控拦下

参考：Construct Validity 的 8 条建议（定义现象、只测该现象、代表性数据、复用说明、防污染、统计、错误分析、说明有效性）。

## 6. 指标

| 指标 | 说明 | 用途 |
|---|---|---|
| top-1 | 正确项第一 | 主准确率，但只在有标注语料上 |
| top-5 | 正确项前五 | 候选可达性 |
| KySS | 理想选择键 / 实际选择键；候选条按 10 字截断后的实际容量（1..9 条/页）计算 | 候选条选择成本 |
| 首错位置 | top-1 第一个不同字的位置 | 长句中段错误 |
| CER | 字符错误率 | 整句/纠错 |
| 选词/按键成本 | 打完整句需要几次选择/翻页 | 真实输入效率 |
| p50/p95/p99 | 延迟分布 | 交互体验 |
| 学习提升 | 重复输入后的变化 | 个性化 |

当前 `tools/bench_accuracy.py` 已按分组输出：

- KySS：`picks / (picks + pages)`，候选条按 `strip_capacity` 自适应页大小；正文最多 10 个全角字，长句头尾省略；只统计能打出来的用例
- KySS 分组：`segment`（词/短语）、`daily`、`clean`、`noise`、`mixed`
- KySS 长度分层：`1-2 / 3-5 / 6-10 / 11-20 / 21+` 字
- KySS 差值 95% CI：固定种子的用例级 bootstrap，未做多重比较校正
- KySS 门禁：全体用例的语料级 KySS 不得比 base 低超过 2pp；95% bootstrap 上界低于 -2pp 即失败
- 棋盘不走候选条分页；棋盘成本应另算滚动/移动键，不能混进这个 KySS
- 首错位置：按 `0 / 1 / 2 / 3-5 / 6-10 / 11+` 分桶

报告时同时给：

- 样本数
- 变化前后的差值
- 置信区间/波动范围（至少不要拿 1 条变化当结论）

## 7. CI 怎么放

- **PR**：fmt、engine、L0/L1、必要的 Windows 编译检查；准确率门禁同时看 P@1 和 KySS
- **main**：完整 Windows 构建、场景 E2E、探针；UI 成本任务只跑 main/schedule
- **nightly/release**：全量共享语料、延迟、学习、模型；KySS 退步会判红
- **UI 成本**：`ui-cost` job 跑 `ui-order-eval --adaptive-strip`，基线在
  `tools/bench_ui_baseline.json`；P@5、棋盘首屏、KySS 任一超过容差即失败。
  这个 job 暂不跑 PR，避免每次提交多花约 9 分钟；UI 改动仍应在合并前手动跑一次。
- **不确定的偏好**：只报告，不判红

## 8. 旧实验重跑

旧实验不要无差别重跑；先看 [旧实验重跑清单](benchmark-reevaluation.md)。KySS 只可能改判“候选顺序/页数/选择路径”相关的实验。

## 9. 基线与快照

准确率基准不再在 CI 里把当前 bench 源码复制进旧引擎树重新编译。`a51ba9e8` 的
逐条结果冻结在：

```text
tools/accuracy-base-nightly.json.gz
tools/accuracy-base-release.json.gz
```

CI 只构建当前 head，base 行直接从快照读。这样引擎 API 变化不会再把 base
构建弄坏，也不会出现“旧引擎 + 当前 bench”的混合二进制。

需要有意更新基线时：

```bash
python3 tools/freeze_accuracy_base.py --base-bin /path/to/accuracy-base
```

只在移动 `BASE_REV` 或改变共享结果 schema 时做；更新后同时检查
`protocol`/`manifest`/`revision` 与报告，不要为了消红改快照。本地调试仍可用
`--base-bin` 临时覆盖快照。

## 9. 参考文献

- CheckList: https://aclanthology.org/2020.acl-main.442/
- ECBD: https://aclanthology.org/2024.acl-long.861/
- Construct Validity: https://proceedings.neurips.cc/paper_files/paper/2025/hash/1967e0fc3aa6cbbace562f5cb8e3954e-Abstract-Datasets_and_Benchmarks_Track.html
- Dynabench: https://aclanthology.org/2021.naacl-main.324/
- IME benchmark (LREC 2026): https://aclanthology.org/2026.lrec-1.337.pdf
- Chinese GPT for Pinyin IME (ACL 2022): https://aclanthology.org/2022.acl-long.133/
- KySS 1.0 (IJCNLP 2013): https://aclanthology.org/I13-1170/
- KSPC/MSD (CHI 2003): https://dl.acm.org/doi/10.1145/642611.642632
- Wobbrock, Measures of text entry performance (2007)
- Dror et al., The Hitchhiker's Guide to Testing Statistical Significance in NLP (ACL 2018): https://aclanthology.org/P18-1128/
- Card et al., With Little Power Comes Great Responsibility (EMNLP 2020): https://aclanthology.org/2020.emnlp-main.750/
- The Benchmark Lottery (2021): https://arxiv.org/abs/2107.07002
- Datasheets for Datasets (2021): https://arxiv.org/abs/1803.09010
- Data Statements for NLP (TACL 2018): https://aclanthology.org/Q18-1041/

其中 KySS/KSPC/MSD 是当前尺子的直接来源；Dror/Card/Benchmark Lottery 是统计与
防过拟合的待落地项；Datasheets/Data Statements 是数据治理的待落地项。
