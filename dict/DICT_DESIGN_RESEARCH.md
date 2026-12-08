# 现代输入法词典调研（2026-12-01）

外部资料 + 一手源码。核心参照对象：`shenmin/cassotis-lexicon`（言泉输入法，2026-11-28 构建，
247,019 条简体，13 个垂直层，公开来源清单与许可证），配学术锚点。

---

## 0. 一句话结论

我们和它的差距不在于「洗没洗干净」，而在于**它把「词频」和「词是否成立」当成两件独立的事，
并且每件事都有可复现的证据链**；我们把它们揉成了一个数（`p[word]`），然后用一组拍脑袋的
系数（`TRUSTED=4.0`、`UNSOLVED=8.0`、`REDUNDANT=0.05`）硬掰。

---

## 1. 分量级对比（实测数据）

| | Cassotis（言泉） | 我们 `main.pyd` |
|---|---|---|
| 条目数 | 247,019 | 611,545 |
| 不同词 | 247,019（1 词 1 条） | 611,545 |
| 最高频权重占比 | **7.26%**（17,944 条） | **47.82%**（292,415 条） |
| 不同权重值 | 1,011 | 21,565 |
| 词长分布 | 2字 30.9%，3字 20.2%，4字 23.8%，5字+ 21.4% | 2字 26.4%，3字 39.3%，4字 29.1%，5字+ 4.9% |
| 5 字以上 | 54,294 条（22.0%） | 18,191 条（3.0%） |
| 权重上限 | 1,235（人工词表可到 700–800） | 51,563,056（无上限，按语料原样缩放） |
| 单字条数 | 24,161（Unihan 全覆盖） | 8,453（只剩 8105） |
| 同键多词 | 未公开，靠 `short_promotion` 表单独处理 | 68,021 个键 / 207,053 词（`yi` 一个键 145 个词） |

**我们的 47.82% 是 bug 不是设计**：`build.py:471`
```python
floor = min((v for v in p.values() if v > 0), default=1e-10)
...
p[word] = max(p.get(word, 0.0), floor)   # 线 487
```
`floor` 取的是「已观测词里的最小概率」，而多数词表词在语料里**一次都没出现**，于是全部被抬到
同一个 `floor`。这个 `floor` 乘以 `SCALE=1e9` 正好是 300。对照 `freq` 分布：

```
1-10      1,001    0.16%
10-100   14,602    2.39%
100-1k  489,762   80.09%   ← 其中 292,415 就是那个假的 300
1k-10k   91,436   14.95%
>=10k    14,744    2.41%
```

48% 的词典条目**没有频率信息**。这就是 pi 当年拿词典抽词让 AI 造句、抽到 `世界花` 的直接原因：
`世界花` 的 300 不是「很少用」，是「从没在语料出现过」。

---

## 2. 现代词典的骨架：五件独立的事

Cassotis 的目录结构直接体现了分工：

```
manifests/
  sources.public.yml              # 来源 + 许可证 + 风险等级 + 是否要求署名
  vertical_layers.public.json     # 13 个隔离层，各自声明来源与权重策略
  general_word_counts.tsv         # 词次（3.1 MB）
  general_char_counts.tsv         # 字次（194 KB）
  conversation_word_counts.tsv    # 对话词次（1.4 MB）
  curated_daily_phrases.tsv       # 人工维护的日常/聊天短语
  pinyin_overrides.sc.tsv         # 词级读音覆盖
  regression_samples.sc.tsv       # 6,178 行端到端回归样本
scripts/
  build_external_cedict.py        # 主构建（11,000+ 行，权重模型在此）
  count_general_word_frequency.py # 词次统计（最少词数切分，6 轮）
  build_word_frequency.py         # 词次 → 100*log10(1+n) 分数
  build_single_char_frequency.py  # 单字按现代语料重排
  validate_regression_samples.py  # 回归校验
data/generated/dict_clean_sc.txt  # 产物：拼音<TAB>词<TAB>权重
```

关键点：**产物是「拼音 + 词 + 权重」的平表，不是一个打包二进制**。所有中间量（词次、字次、
对话词次、人工名单）都是可读 TSV，可以单独 diff、单独审查、单独引用。

---

## 3. 逐部分拆解：它怎么做的，我们差在哪

### 3.1 词次统计：最少词数切分 + 6 轮迭代（**最该抄的一条**）

`count_general_word_frequency.py` 的 docstring 把设计动机写得很清楚：

> A word counts where the segmentation of the text into dictionary words uses it.
> Each stretch of characters that some word holds is cut into the **fewest words**,
> and between cuts of as many words **the most probable one wins, by the counts of
> the pass before**: the first pass takes the longest match first, each later pass
> segments with the counts of the one before it, **six in all** (the counts no longer
> move after the fifth).

它举的反例正是我们的病：

- `化为` 不该在 `转化为` 里计数
- `才|知道` 远比 `才知|道` 合理，最长匹配会让 `才知` 偷走 `知道`
- `和|服务` 远比 `和服|务` 合理，最长匹配会让 `和服` 偷走 `和服务`
- `十月|中旬` 远比 `十月中|旬` 合理

**我们现在的做法**：`scan.py` 用 `jieba.lcut(run, HMM=True)` 切完直接数词。jieba 本身带一个
`dict.txt` 词表，所以：统计口径受 jieba 词表支配 → 词典收录又依赖这个统计 → 形成闭环。
`化为`/`转化为` 这类嵌套词的计数是错的，而且错得系统化。

**可验证的代价**：Cassotis 明说 `懂了` 因为 `就懂|了` 的重切，从 5,022 掉到 4,395（-12.5%）。
这说明它不是「理论上更好」，而是**实际改变了 12% 的计数**。

### 3.2 词频 → 权重：显式的对数压缩

```python
scores[word] = round(100.0 * math.log10(1 + count))   # build_word_frequency.py
```

1,000 次 → 300；1,000,000 次 → 600。**权重上限天然有限**（我们的做法是 `p * 1e9` 直出，
上限 5,150 万）。

更重要的是它**不把词次当唯一信号**。`_compute_weight_with_signals` 收 10 个信号：
语料使用度、跨源命中数、pageview、wiki 标题命中、core 词条加成、POS 类别偏置、单字常用度……
而且这些偏置是**命名函数、可单独审查**：

```python
def _cap_low_independent_prefix_fragment_weights(...)   # 低独立性的前缀碎片降权
def _cap_low_signal_reduplicated_term_weights(...)      # AA 叠词降权
def _looks_like_low_signal_person_name(...)
def _looks_like_low_signal_place_name(...)
def _looks_like_low_signal_literary_term(...)
```

而我们的对应物是五个裸常数：`REDUNDANT=0.05`、`TRUSTED=4.0`、`UNSOLVED=8.0`、
`WORD_PENALTY=2.2`、`SPIKE=5.0`，全塞在一个表达式里：

```python
utility = p[w] * (need[w] or REDUNDANT) * ((TRUSTED * UNSOLVED if ...) if w in common else 1.0)
```

**这里有个可以直接引用的证据**：它处理「是长词前缀的短词」用的是**加权降权 + 多重豁免**，
理由是 `核试` 必须可见但不能压过普通同键词：

> Formal long terms should remain strong exact entries (for example 核试验),
> while their low-independent-signal prefixes (for example 核试) stay visible
> but should not dominate common exact alternatives.

这正是你纠正我的那条：`侠侣`/`取宠`/`边幅` 被成语切出来，但它们**能独立使用**，所以
「是长词前缀」只能是**降权信号**，不能是**删除判据**。我上一轮把它们归成碎片是错的。
它的做法：只有同时满足「独立信号弱 + 页游热度低 + 跨源命中少 + POS 是虚词/动名」才降权，
且降权只是 `cap = 480/540`，**不删**。

### 3.3 单字：按现代语料重排，且拿未见文本验收益

`build_single_char_frequency.py` 的 docstring 是全仓库最有价值的一段，因为它**给了前后对比**：

> under zhen, 甄, 贞, 榛, 斟, 臻, 砧, 祯 and 桢 stood above 帧, which video and games
> write far more often today.

它把每个读音原有的**权重池重新分配**给该读音的字，按现代用量排序。判定用**几何平均**：

> the geometric mean of a character's occurrences (general_char_counts) and of its
> occurrences **on its own** (general_char_counts − occurrences inside dictionary words).
> Either alone misleads: 镇 stands alone in town names more often than 真 (390,586 against
> 256,449), and 失 occurs a million times, nearly all inside 失去 and 失败.

**验证方式（这是我最想让你看的部分）**：在**计数没见过的文本**上测，用 pypinyin 断句判断：

| 场景 | 首字命中率 | 首页命中率 |
|---|---|---|
| 未见过的聊天消息 | 72.5% → **75.3%** | 96.6% → **98.5%** |
| 泛化文本验证集 | 55.3% → **58.9%** | 91.4% → **94.4%** |
| 未见过的长篇小说 | 61.2% → **62.5%** | 92.9% → **95.2%** |

这才叫「有证据支持」。我们的 `evaluate.py` 门限（probes 1.0 / recall 0.85 / reach 0.985 /
reading 0.985）是**防退步**用的，而且它自己的注释承认金标就是旧词典：

```
# 词形金标偏旧：600k 同键召回 87%，端到端已超过旧词典，门限只防退步。
```

也就是说：**我们没有办法证明任何改动是「变好」的，只能证明「没变差」**。这是你要的
「衡量标准」缺的那一块。

### 3.4 回归样本：6,178 行，含 23 条禁止项

格式极简，但覆盖了三种断言：

```
# pinyin<TAB>expected_text<TAB>max_rank(optional, default=10)
bei	臂	9
jiao	嚼	9
haolei	好嘞	5
pianduan	!片断        ← 禁止项：片断 不许出现
moban	!模版           ← 模版 不许出现
chongdian	!重点        ← 重点 不许出现在 chongdian 下
```

禁止项这条设计很关键：它把「同音错词污染」变成了可回归的断言。我们的 `evaluate.py` 只有
「金标词排第几」，没有「错词不许出现」。而 `blocked` 机制是关键词黑名单，粒度不对。

它的校验器 `validate_regression_samples.py` 还处理了**隔音符号**：

> Explicit syllable boundaries are distinct exact keys. Folding lu'an into luan here
> would validate a candidate set the engine deliberately no longer returns for a direct
> luan query.

### 3.5 垂直分层：13 个隔离层

`vertical_layers.public.json` 里 13 层，每层声明来源、优先级、权重上限：

```
fiction_entities  proper_nouns  people_names  place_names  idioms_allusions
computing  civic  architecture_terms  architecture_entities  gaming  game_dev
specialist_terms  medicine
```

政策一句话：**垂直层只加词，不继承日常权重，不参与短前缀补全**

> Vertical layers add domain vocabulary without inheriting daily/chat priority weighting.
> Specialist vocabulary is added only for missing entries at low weights, **without
> boosting existing words or characters**.

我们的对应物是 `wordlists/new_words.tsv`（45 条）+ `colloquial` 表，没有层、没有权重上限、
没有「只加不抬」的约束。`new_words` 的 freq 直接按 `int(row[1])/SCALE` 打进 `p`，会**覆盖**
语料观测值——如果它和语料不一致，语料就白测了。

> 2026-12-03：`new_words.tsv` 与 `jieba_tune.py` 已删除，本文这一段是改造前分析。
> 当前实现（按源 pkl、显式 `--weights`、`lexicality.tsv`）见 `docs/CORPUS_SOURCES.md`。

### 3.6 来源治理：许可证是一等公民

`sources.public.yml` 每条带 `license` / `risk_level` / `redistribution_class` /
`attribution_required`，`attribution/ATTRIBUTION.md` 自动同步。这条对你有直接价值：
**一份语料喂两个消费者时，许可证决定它能进哪个**。知乎 ODC-BY、Steam 无许可证字段、
MNBVC 各子集不同——这些必须在 manifest 里，不能只活在对话里。

---

## 4. 学术锚点：为什么「词频」不该是主排序键

这条直接挑战我们的 `utility = p[w] * ...` 设计。

**Adelman, Brown & Quesada (2006), *Psychological Science* 17:814–823** —「Contextual
Diversity, Not Word Frequency, Determines Word-Naming and Lexical Decision Times」。
被引 1,100+。结论：**词出现在多少个不同文档里（CD）比总词次（WF）更能预测识别速度**；
WF 在 CD 之外几乎没有独立解释力。后续在儿童阅读者（2013）、口语识别（2012）上重复。

**为什么这对输入法成立**：用户在打一个新词时，需要的是「这个词在多少**不同场合**出现过」，
而不是「它在一篇文章里刷了多少次」。一个在 5,000 篇不同知乎回答里各出现 1 次的词，
比一个在 3 篇营销稿里各出现 1,700 次的词更该排在候选前面——**而我们的 `SPIKE=5.0` +
`SITE_CAP=30` 是在用阈值硬补这件事**，补的方向对，但没有把它变成主信号。

**Cai & Brysbaert (2010), PLoS ONE 5(6):e10729** — SUBTLEX-CH，4,680 万字的影视字幕语料，
证明**字幕语料的词频比书面语料词频更能解释词汇判断反应时**（在书面语词频之外多解释约 10%
的方差）。对我们有两条直接含义：

1. 口语/对话语料（LCCC、B 站、Steam）不只是「负能量补充」，是**排序主信号的一部分**；
   Cassotis 单独做了一张 `conversation_word_counts.tsv`（111,390 词），正是这个道理。
2. 我们现在的 `QUOTA = {ultra 0.40, zhihu 0.30, steam 0.15, lccc 0.10, bili 0.05}` 是
   **按来源**配比。arXiv 2502.16802（Topic Over Source）的结论是**按主题配比稳定优于按来源配比**。
   这条可以等规模上去了再动，现在不是瓶颈。

---

## 5. PMI 该放在哪（今天实测的结论）

4400 万字知乎，只算过 `min_count=3 & min_df=2` 的 743,019 个词：

| | 词数 | p1 | p5 | 中位 | p75 |
|---|---|---|---|---|---|
| 2 字 | 170,355 | −3.65 | −2.10 | 1.68 | 4.43 |
| 3 字 | 572,664 | −2.88 | −1.47 | 1.65 | 3.24 |

分档中位 PMI（2 字）：3–9 次 0.99 → 10–99 次 2.33 → 100–999 次 4.23 → ≥1k 次 5.48。

**PMI 和词次强相关**（单调递增）。所以：

- ❌ 不能当全局闸门——那等于把词次信息重复算一遍，还会误伤高频虚词组合
- ✅ 可以当**低频区的碎片过滤器**（只在 `count < 10` 区间用）
- ✅ 更好的用法是**当特征**：`PMI` 和 `df` 一起进权重模型，而不是二值判断

阈值杀伤面（参考）：`PMI < −2` 删 3.43% 的词、占 1.14% token；`PMI < −3` 删 1.12% 的词、
占 0.36% token。**被杀的高频词全是 `的我` `了的` `是的` `你来` `的的` 这类跨词边界碎片**。

Cassotis 没有用 PMI，它用的是**结构判据 + 多信号阈值**（3.2 节的 `_cap_low_independent_prefix_fragment_weights`）。
两种都行，但它的路子更稳，因为它不依赖一个全局标量阈值。

---

## 6. 建议的搭建顺序（外部证据优先）

按「先有尺子，再有零件」排。每一步都有可验证的产出。

### 第 0 步：造尺子（前置，不做完后面都是猜）
对标 `validate_regression_samples.py` + `build_single_char_frequency.py` 的验证法。

1. **端到端回归集**：`拼音<TAB>期望词<TAB>最大排名`，**外加 `!禁止词`**。
   来源不能是旧词典（否则又是自我循环）。来源应该是：
   - 真实输入日志（如果有）
   - 公开的高频词表交叉验证（THUOCL / SUBTLEX-CH 前 N）
   - 人工抽检 + 明确标注「为什么这个词该排前面」
2. **留出验证集**：语料切分时留 5–10% 不参与统计，只在最后测。这是 Cassotis 三行
   对比表（72.5→75.3% 等）成立的前提。
3. **单字首命中率**作为独立指标——它不依赖词形金标，只用 pypinyin 断句，最容易做。

### 第 1 步：修 floor（独立、可立即验证）
`build.py:471/487` 那个 `floor` 把 48% 的词钉死在 300。
修法不是调常数，是**让「没观测到」和「观测到但很少」在数据里可区分**：
无观测的词进单独的 `unobserved` 层（对标 Cassotis 的 `catalog-only` 概念），
权重用一个显式的、不用语料概率的公式（比如按来源覆盖面 / 人工优先级），
**并且不进 `p`**。

可验证产出：`freq == 300` 的条目从 292,415 降到接近 0；`世界花` 这类词的来源可追溯。

### 第 2 步：换词次统计口径（6 轮最少词数切分）
替换 `jieba.lcut` 直接计数。这一步会**改变大量词的计数**（Cassotis 实测 `懂了` −12.5%），
所以必须 第 0 步 做完才能判断是不是变好。

可验证产出：`化为`/`转化为`、`才知`/`知道`、`和服`/`和服务` 这四组的计数对比表。

### 第 3 步：拆开「词次」和「权重」
现在是 `p[w] * 一堆常数`。应该变成：
`weight = f(词次, 文档频率, 跨源覆盖面, PMI, POS/类别, 层优先级)`
其中 `f` 是**分项可加/可乘、每项单独可测**的，不是一个表达式。

可验证产出：每个分项单独消融（ablation），看留出集上首命中率变化。

### 第 4 步：垂直分层
把 `new_words.tsv`（45 条）、`colloquial`、PMI 过滤后的专业词分开，各自声明：
来源、权重上限、是否参与短前缀补全、是否参与同键竞争。

### 第 5 步：来源 manifest（许可证 + 风险等级）
把知乎/Steam/MNBVC/B站 的许可证、是否可再分发、是否需要署名写进 `sources.public.yml` 式清单。
这一步对「一份语料喂两个消费者」是硬约束——模型训练可以吃的东西，词典不一定能打包分发。

---

## 7. 需要你拍板的三件事

1. **尺子从哪来**：有没有真实用户输入日志？如果有，第 0 步的回归集可以直接从日志挖，
   质量远高于任何公开词表。如果没有，只能用公开词表交叉 + 人工标注。
2. **是否接受「计数口径改变会让大量词频变化」**：第 2 步是破坏性的，必须先有尺子。
3. **垂直分层要不要现在就做**：我们现在只有 45 条 `new_words`，分层收益小；
   但如果 Steam/知乎 语料进来后会大量新词，分层就是必需的。
