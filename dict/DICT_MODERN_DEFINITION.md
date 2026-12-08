# 现代词典的定义与分部分做法

2026-12-01。外部依据：ISO 24613（LMF）、TEI P5 第 10 章、TEI Lex-0、W3C OntoLex-Lemon +
FrAC 模块、Adelman et al. 2006、Cai & Brysbaert 2010；工程参照 `shenmin/cassotis-lexicon`。

---

## 一、问题的形状

我们现在的词典是：

```
词 → 一个整数
```

这看着像「词典」，实际上**丢了四样东西**：

1. **丢掉「这个词是否成立」** — `freq` 同时承担了「成词」和「常用度」两个互相独立的判断
2. **丢掉「来源」** — 一个数出来之后，无法回答「凭什么」
3. **丢掉「观测条件」** — 词次是在什么语料、什么切分口径下数出来的，没有记录
4. **丢掉「不确定性」** — 300 次和「没观测到」在数据里长得一模一样（47.82% 的条目）

结果就是：任何一个改动都无法被判定是好是坏，因为**没有可被证伪的断言**。

---

## 二、外部标准收敛出的模型

三套主流标准（ISO 24613 LMF、TEI、OntoLex-Lemon）互相独立发展，但在**实体划分**上高度一致。
这不是巧合，是词典学的基本结构。

### 2.1 TEI P5 第 10 章：层级 + 组成成分

TEI 把词条拆成**层级**和**成分**两个正交维度：

```
entry                      ← 词条
├── hom                    ← 同形异义词（按词性/词源分）
│   └── sense              ← 义项，可递归嵌套
├── form                   ← 书写/读音形式
│   ├── orth               ← 正字法形式
│   └── pron               ← 读音
├── gramGrp                ← 语法信息（pos/gen/number/...）
├── usg                    ← 用法标签  ★
├── def                    ← 释义
├── etym                   ← 词源
└── cit                    ← 引例（带文献出处）
```

关键设计：**`form` 和 `sense` 是分开的实体**。同一个形式可以有多个义项，同一个义项可以有多个形式。
我们的 `main.pyd` 把 `(word, pinyin_key)` 当成一条记录，等于假设「一词一形一义」。

**`usg`（用法标签）是一等公民**，TEI 明确列出它可以标记的类别：

> Usage labels typically indicate
> - temporal use (archaic, obsolete, etc.)
> - **register (slang, formal, taboo, ironic, facetious, etc.)**
> - style (literal, figurative, etc.)
> - **connotative effect (e.g. derogatory, offensive)**
> - subject field (Astronomy, Philosophy, etc.)
> - national or regional use (Australian, U.S., Midland dialect, etc.)

`usg/@type` 的推荐取值里直接有 `reg`（register）和 `dom`（domain）。
**这就是你要的「负能量语域」在标准里的位置** —— 它不是一个特殊需求，是词典的本职字段。

### 2.2 TEI 的「三种视图」

TEI 还区分同一份词典的三种视图，这条对我们很有用：

| 视图 | 内容 | 我们的对应物 |
|---|---|---|
| typographic（排印） | 印刷版面、换行、字体 | 无 |
| editorial（编辑） | token 序列、标点、条目顺序 | `.tsv` 中间产物 |
| **lexical（词汇）** | 底层信息，不关心文本形式 | `main.pyd` |

TEI 的原话是：计算语言学家通常从 typographic 出发反推 lexical，而出版社从 lexical 出发生成
editorial 和 typographic。**我们只有 lexical 的最末一层，且中间层被丢弃了。**

### 2.3 ISO 24613 LMF：元模型

LMF 是 ISO 标准（2008 首版，2020 修订），分三部分：

- **Part 1 Core model** — 词条的抽象结构
- **Part 2 MRD（machine-readable dictionary）model** — 电子词典子类型的元模型
- **Part 6 Syntax-Semantics module** — 句法-语义接口

LMF 的价值在于它**明确规定了哪些是必选槽位**。TEI 是"允许什么"，LMF 是"必须有什么"。

### 2.4 OntoLex-Lemon + FrAC：词频的正式定义

这组标准（W3C Ontology-Lexica 社区组）是唯一把**词频**本身当成建模对象的。
FrAC 模块（Frequency, Attestation and Corpus Information）的核心：

三个顶层概念：
- **`observable`** — 任何可以在语料里被观测的元素（形式、词元、义项、搭配……）
- **`Observation`** — 一次经验性（量化）观测
- **`observedIn`** — 观测发生在哪个语料/文档/集合里

关键条款，逐条对照我们的做法：

| FrAC 要求 | 我们的做法 | 差距 |
|---|---|---|
| 词频必须有 **`unit`**（tokens / types / lemmas / sentences） | 只有 `tokens`，且未记录 | 不知道数的是什么 |
| 词频必须绑定 **`observedIn`**（具体语料） | `p[word]` 是多源 EM 加权后的单一标量 | 来源不可追溯 |
| 相对频次需同时给 **`total`**（语料总量 + 同一 unit） | `tokens` 在 `load_stats` 里读了，但只在 `Lexicon` 内部用于归一 | 外部无法复算 |
| **绝对频次**优先，相对频次可推导 | 只存了相对值（`count / tokens`），且已乘权重 | 推导不回去 |
| 观测缺失 ≠ 频次为零 | `freq == 300` 同时表示「没观测」和「观测到很少」 | **语义冲突** |
| **`attestation`** 是独立于频次的定性证据，可带字符偏移（RFC5147） | 完全没有 | 无法回答「凭什么」 |
| **`collocation`** 是独立的 `Observation`，可带多个 `collocationScore`（MI、log-likelihood 等），且 score **不是** RDF value | 我们算过 PMI，但只作为一次性实验 | 关联强度不是一等公民 |

FrAC 有一句话直接命中我们的病：

> Observations can be made in any kind of (collection or excerpt of) linguistic data at any scale
> ... **The definition above only applies to absolute frequencies.**

我们把「绝对次数」和「权重」和「是否成词」压成了一个整数，**这在标准里是被明确禁止的建模方式**。

### 2.5 三套标准的共同点

剥掉语法差异，三套标准都在说同一件事：

> **一个词条是「一组关于某个语言实体的、带出处的、可被单独质疑的断言」，
> 不是一个数。**

具体地，它们都要求把这五件事分开：

1. **形式**（orth / pron）— 怎么写、怎么读
2. **义项**（sense）— 什么意思
3. **用法**（usg / register / domain）— 在什么语境用
4. **频次**（frequency: 绝对次数 + unit + observedIn + total）— 多常用
5. **证据**（attestation / cit）— 凭什么这么说

---

## 三、`freq` 崩塌的两个实证

我们的 `freq` 现在同时承担 1/4/5 三个职责，而且其中两个是坏的。

### 3.1 缺陷 A：三张 n-gram 表被加成同一个词次

`scan_merged.py` 产出三张表，语义完全不同：

| 表 | 键的构造 | 语义 |
|---|---|---|
| `grams[0]` | `word` | 这个词**作为一个词**出现 |
| `grams[1]` | `word + 下一个词` | 两个词**相邻**，拼接串 |
| `grams[2]` | `word + 后两个词` | 三个词相邻，拼接串 |

`build.py:148` 的 `load_stats` 对**同名字串**把三张表相加：

```python
for table in stats["grams"]:
    for word, packed in table.items():
        count, df = packed >> 32, packed & 0xFFFFFFFF
        ...
        merged[word] = (old[0] + count, max(old[1], df))
```

于是「`和服`」的词次 = 作为词出现 132 次 **+** 「`和|服`」这个切分边界出现 39 次。

4400 万字知乎实测：

| 词 | 作词次数 | 跨词边界次数 | 虚增 |
|---|---|---|---|
| 和服 | 132 | 39 | 22.8% |
| 服务 | 5,012 | 1,877 | 27.2% |
| 的话 | 11,555 | 7,906 | 40.6% |
| 时候 | 40,966 | 20,626 | 33.5% |
| 问题 | 52,464 | 28,186 | 34.9% |
| 才知 | **0** | 11 | **100%** |
| 走了 | **0** | 1,715 | **100%** |
| 我是 | **0** | 5,720 | **100%** |

2 字串整体：跨词边界占总次数的 **29.90%**；3 字串 **71.87%**。
「表 1 有、表 0 无」的纯边界串共 **892,460 个**。

**后果直接出现在词典最高频段**：

```
我也(1,196,876)  你的(1,125,051)  也是(1,038,053)  我的(1,031,788)
```

`也是` 排在 `工作`(1,032,115) 之前。top1000 多字词里 **279 个（28%）** 是首尾挂高频虚词的跨词串。

这些是**基于分词的统计产物**，不是词。输入 `wo ye` 不该出现「我也」。

### 3.2 缺陷 B：`floor` 把「没观测到」变成「观测到 300 次」

`build.py:471`：

```python
floor = min((v for v in p.values() if v > 0), default=1e-10)
...
for word in common:
    p[word] = max(p.get(word, 0.0), floor)
```

`floor` 取「已观测词的最小概率」，于是**所有词表里存在、语料里一次都没出现的词**，
被抬到同一个 `floor`，乘 `SCALE=1e9` 后恰好是 **300**。

结果：**292,415 / 611,545 = 47.82%** 的条目 `freq == 300`。
`世界花` 的 300 不是"很少用"，是"从没在语料出现过"。pi 当年抽到它去生成句子，根因在此。

### 3.3 两个缺陷的叠加效应

A 让**不该有的词进来**（`我也`、`你的`、`走了`），B 让**该区分的词无法区分**（48% 同一个数）。
两者都指向同一件事：**我们没有「断言」这一层，只有一个坍缩后的标量**。

---

## 四、现代词典的定义

基于以上，给出一份可操作的判定条款。一个词典条目要被称为「现代」，需要满足：

### D1. 形式与频次分离
`(word, reading)` 是形式实体的标识；频次是**关于**这个实体的一条观测，
不是实体本身的属性。同一形式可以有多个 frequency 观测（不同语料、不同 unit、不同时期）。

### D2. 每条频次观测必须自带四元组
`(绝对次数, unit, observedIn, total)`。缺任何一个都不合格 —— 因为无法复算、无法比较、无法审计。

### D3. 「未观测」与「观测到零次」与「观测到很少」三者必须可区分
不允许用一个哨兵值（如 300）同时表达多种状态。

### D4. 成词性（lexicality）是独立断言，不由频次推出
`我也` 频次再高也不是词。成词性有自己的证据来源（词典收词、跨源一致、结构判据、人工判定），
且必须**可单独推翻**。

### D5. 用法/语域是独立字段
按 TEI `usg` 的类别建模，至少覆盖 `reg`（语域：口语/书面/俚语/粗俗/贬义……）、
`dom`（领域）、`time`（时代）、`geo`（地域）。这是负能量语料的**正式归宿**，
不是黑名单补丁。

### D6. 每条断言可追溯到来源，且来源带许可证
来源不是"哪个 HF 数据集"，而是 `(数据集, 版本/commit, 许可证, 再分发许可)`。
一条断言的来源决定它能否进入可分发的产物。

### D7. 断言有状态：verified / provisional / rejected
参考 IJSRA 那篇新词论文的要求。允许「暂时收录但标记为未验证」，也允许明确拒绝（且有理由）。

### D8. 产物可重建，中间层不丢弃
从语料 → 统计 → 断言 → 打包，每一步的中间物都是可读、可 diff、可单独审查的。
现在 `.tsv` 之后直接进 `.pyd`，中间层（尤其是「为什么这个排序」）丢了。

### D9. 有一把不依赖自身旧版本的尺子
用留出语料 + 端到端回归样本（含 `!禁止词` 断言）衡量，而不是拿旧词典当金标。
见 `build_single_char_frequency.py` 的 72.5%→75.3% 那组对比。

---

## 五、分部分的具体做法

按「先拆结构，再填内容」排。

### 第 1 部分：形式层（form）

**标准要求**（TEI `form`/`orth`/`pron`；LMF `Form`）：
形式是独立实体，正字法和读音分开，允许变体（`orth type="variant"`）、允许部分读音（`pron extent="part"`）。

**我们现状**：
`main.pyd` 记录 `<word_off, key_off, freq, len_w, len_k>`。
`(word, key)` 是一条记录，`freq` 挂在上面。变体形式（繁简、异体）没有建模，靠 `read_keys` 现场推。

**做法**：
1. 先建一张 `forms.tsv`：`form_id, orth, reading, kind(main/variant/abbrev), source`
2. `main.pyd` 改为引用 `form_id`，`freq` 移出记录
3. 读音覆盖表（对标 Cassotis `pinyin_overrides.sc.tsv`）单独存，带理由

**验证**：同一 `form_id` 下的多个 `reading` 能正确展开；繁简/异体不重复计数。

### 第 2 部分：成词性层（lexicality）

**标准要求**：TEI 用 `entry` 的存在与否表达；LMF 无直接对应；**这块标准给得最少，
所以最需要自建证据链**。

**我们现状**：`pool` 里三样东西混在一起 —— `lex.supported`（语料支持）、`common`（词表收录）、
`new_words`（人工）。三者进同一个 `utility` 排序，**没有任何一层记录"这个词凭什么算词"**。

> 2026-12-03：`new_words` 已移除；`scan2.py --split-tags` 产出按源统计，
> `lexicality.py` 已按下面的证据链生成 `lexicality.tsv`。本段保留为设计动机。

**做法**（这是修 3.1 缺陷的地方）：
1. **语料侧必须区分「作词次数」和「跨词边界次数」** —— `scan_merged.py` 已经产出三张表，
   只要 `load_stats` 不再相加就能分开。**这是最小改动，收益最大。**
2. 更彻底的做法是对标 Cassotis：**最少词数切分 + 多轮迭代**，让"作词"的定义本身更准。
3. 建 `lexicality.tsv`：`word, verdict(verified/provisional/rejected), evidence_kind, evidence_ref`
   证据种类至少要有：`dictionary_agreement`（多源词典一致）、`corpus_standalone`（独立成词）、
   `structural`（结构判据：PMI/边界/形态）、`manual`（人工）。
4. **「是长词前缀」只能作为降权信号，不能作为删除判据**（Cassotis 的
   `_cap_low_independent_prefix_fragment_weights` 就是这么做的；也是用户 2026-12-01 的纠正）。

**验证**：`我也`/`你的`/`走了`/`才知` 这类纯边界串的 verdict 必须是 `rejected`，且理由可查。

### 第 3 部分：频次层（frequency）

**标准要求**（FrAC）：`(绝对次数, unit, observedIn, total)` 四元组，绝对频次优先。

**我们现状**：`p[word]` = 多源 EM 加权后的相对概率，乘 `1e9` 直出。

**做法**：
1. 原始统计产物保留**绝对次数**，不要提前归一。归一放到消费端。
2. 每个来源单独保留 `(count, df, tokens, chars)`，`observedIn` 是来源 ID。
3. 词频和权重分开：`count` 是观测，`weight` 是决策。现在两者是同一个数。
4. 高频截断用显式公式（`100 * log10(1+n)` 这种），而不是无上限直出。
5. **`df`（文档频次）提升为主信号**。依据：
   - Adelman, Brown & Quesada 2006（*Psych Sci* 17:814–823，被引 1,100+）：
     contextual diversity 比 word frequency 更能预测词汇判断，WF 在 CD 之外几乎无独立解释力。
   - 我们的 `SPIKE=5.0` + `SITE_CAP=30` 是在用阈值硬补「刷量」问题，方向对但主次颠倒。
6. 口语/对话语料单独出一张频次表（对标 Cassotis `conversation_word_counts.tsv`）。
   依据：Cai & Brysbaert 2010（SUBTLEX-CH）证明影视字幕词频比书面语料多解释约 10% 方差。

**验证**：任一词的频次都能回算出「在哪个来源、多少次、占多少 token」；换语料后差异可解释。

### 第 4 部分：语域层（register / usage）

**标准要求**（TEI `usg`）：`reg` / `dom` / `time` / `geo` / `style` / `plev` 六类标签，
可挂在 entry、sense、form 任一层级。

**我们现状**：无。只有 `blocked`（关键词黑名单）和 `colloquial`（一张 2 列的 tsv）。

**做法**：
1. 建 `usage.tsv`：`word_or_form_id, usg_type, usg_value, source, confidence`
2. 语域先用**语料来源 + 词面**两层粗分，再用分类器细化（ToxiCN 词表可作种子）
3. **粗俗/辱骂/性/暴力是 `reg` 的正常取值**，不是需要屏蔽的异常 —— 但它们要有标记，
   因为不同消费端（词典候选 vs 模型训练）的取舍不同

**验证**：抽 200 个词，人工判断语域标签，准确率可量化。

### 第 5 部分：证据层（attestation）

**标准要求**（FrAC）：`attestation` 指向具体出现位置（RFC5147 字符偏移 / NIF / Web Annotation），
`quotedText` 可与原文不同。

**我们现状**：完全没有。改了参数之后无法回答"为什么这个词排这里"。

**做法**：
1. 每个 `provisional`/`rejected` 的判定至少留一条 attestation
2. 存储上不必存全文，存 `(source_id, doc_hash, char_offset, length)` 即可，能回查就行
3. 这块**不阻塞主线**，但一旦开始做语域标注就必须有，否则标注无法复核

### 第 6 部分：衡量标准（the ruler）

**标准要求**：无标准直接给，但 Cassotis 给了一个可复制的工程范式。

**做法**（这是第 0 步，前置）：
1. **端到端回归集**：`拼音<TAB>期望词<TAB>最大排名`，外加 `拼音<TAB>!禁止词`
   - 禁止项是新增能力，我们完全没有。`我也`/`你的` 这类应该是第一批禁止项
   - 来源按你的要求：**不用输入日志**（隐私 + 风格不一致），改用
     公开词表交叉 + 留出语料 + 人工标注
2. **留出语料**：统计时留 5–10% 不参与，只在最后测
3. **单字首命中率**：不依赖词形金标，只用 pypinyin 断句，最容易做，也最能反映排序质量
4. 所有指标必须能报**改动前 → 改动后**的两个数

---

## 六、建议的落地顺序（按依赖和收益）

```
① 拆开三张 n-gram 表（修 3.1）      零依赖，改动 10 行内，收益最大
② 修 floor（修 3.2）                零依赖，48% 的假数据
③ 建回归集 + 留出集                 ← 从这之后所有改动才有判定依据
④ 成词性层                         依赖 ① 和 ③
⑤ 频次四元组 + df 主信号            依赖 ④
⑥ 语域层                           依赖 ⑤（要频次才能算语料来源分布）
⑦ 证据层、垂直分层、来源 manifest   可并行
⑧ 换最少词数切分                    破坏性最强，放最后，有 ③ 才敢动
```

**① 和 ② 可以立刻做**，因为它们不依赖任何前置，而且**都能用「词典里还有没有 `我也`/`世界花`」
这种一眼可查的方式验证**，不需要尺子。

---

## 七、和「一份语料两个消费者」的关系

这份定义直接服务于你的大目标：

| 定义条款 | 对模型训练的价值 |
|---|---|
| D2 频次四元组 | 训练时能做 per-source 加权，不用猜 |
| D4 成词性独立 | 负样本可以来自 `rejected` 断言，而不是随机采 |
| D5 语域字段 | 模型能学到「辱骂/阴阳」是语域，不是随机噪声 |
| D6 来源带许可证 | 决定哪些能进可分发的模型/词典 |
| D7 断言状态 | 教师模型生成的合成数据可以标 `provisional`，不污染 `verified` |
| D9 尺子 | 词典和模型用同一套留出集，指标可比 |

**换句话说：定义对了，共用语料才有意义；定义不对，共用只是把同一个错误复制给两个消费者。**
