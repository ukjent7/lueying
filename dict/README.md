# 掠影词典 (Lueying Dict)

掠影输入法的自研词库。词频来自语料统计；读音用《通用规范汉字表》、pinyin-data、
phrase-pinyin-data 与 CC-CEDICT 生成。万象和白霜的词形参与同一条候选排序，
它们的词频与读音都不读取。

## 流水线

| 阶段 | 脚本 | 产物 |
|---|---|---|
| 语料清洗合并 | `scripts/merge.py` | 一份 `{t,s}` 共用语料，词典与决策模型同读 |
| 语料统计 | `scripts/scan2.py --split-tags` | 每个来源一份词次与文档频次 |
| 选词打包 | `scripts/build.py --weights` | 多档 `main-<档位>.tsv` / `.pyd` / `.pyd4` |
| 决策模型语料 | `scripts/decision_pairs.py` | `(上文, 按键, 真词, 候选组)` 四元组，可切 train/dev/test |
| 门禁 | `scripts/evaluate.py` | 词形、读音、可达性检查 |

各阶段通过中间文件衔接，换掉一个阶段（新的语料、新的读音表）不影响其余部分。
构建在本地 CPU 上就能跑完：不需要 GPU，也不需要云端流水线（Kaggle 那条已经下线）。
词典作为 Release 资产随主仓（`dict/`）一起发布：`tools/fetch_dict.sh` 钉标签与 sha256，
`.github/workflows/dict-release.yml` 只搬这三个 pin 住的字节，发布后再触发基准。

`.pyd4` 是发布格式：词池定长 3 字节/字、桶索引改音节位图，体积从 21.50 MiB 降到
6.62 MiB；读写路径、体积与准确率实测见 [PARETO_PYD4](docs/PARETO_PYD4.md)。`.pyd` 只作旧版本回滚。

## 选词

语料由 `merge.py` 按来源配额合成一份 `{t,s}` 语料：基础层（Ultra-FineWeb、知乎、
MNBVC）、对话/社区（Steam、B站）和领域层（医药、体育、新闻、科技、影视、食谱）。
`scan2.py` 只扫一遍，按 `s` 把每个来源写成独立 pkl；`build.py --weights` 用显式配额
混合，开发集 EM 权重只打印为漂移告警。词典产物只使用可再分发的来源；Steam/B站/食谱
等只进决策模型训练。

所有档位由同一条效用排序截断：混合概率 × 词表可信度 × 解码必要性。解码必要性来自
拿掉这个词后的整句解码，同一拼音仍能解出原词就说明它可以由更短的词拼出，收录它
只增加体积。

语料追不上最新的词，所以万象和白霜的词形作为候选参与同一条排序，和词表收录的词同样加权，
入选与否仍看效用。构建时用 `--seeds` 传入社区词库快照；更新的词交给输入法的自造词。

## 构建

```bash
# 先装依赖：pip install -r requirements.txt
# scan2 按顺序流读 merge.py 的分片，.jsonl 与 .jsonl.gz 都收。
python3 scripts/scan2.py --source local --file 'merged/part-*.jsonl.gz' \
  --dict cache/cedict.gz /path/to/wanxiang.dict.yaml /path/to/frost-base.dict.yaml \
  --agreed --split-tags --out stats/merged.pkl --split-dir stats/tags
python3 scripts/build.py --stats stats/tags/ultra.pkl stats/tags/zhihu.pkl stats/tags/mnbvc.pkl \
  --weights ultra=32,zhihu=20,mnbvc=8 --cache cache \
  --dev sampled.jsonl.gz --exclude eval-shared-v1.tsv \
  --seeds /path/to/wanxiang.dict.yaml /path/to/frost-base.dict.yaml
python3 scripts/evaluate.py output/main-400k.tsv
```

`cache/` 放 `8105.txt`、`pinyin-data.txt`、`phrase-pinyin.txt`、`cedict.gz`。
`scan2.py` 的扫描用 Aho–Corasick 枚举词表里实际命中的子串（依赖 `pyahocorasick`）：
同一份 200 万字、单 worker，从 25.78 秒降到 15.51 秒，词次与边界统计逐项相同；构建侧
600k/1M 两档从 144.51 秒降到 99.20 秒，TSV 与 PYD2 逐字节相同。实测见
[CORPUS_SOURCES](docs/CORPUS_SOURCES.md)。

## 新词

不维护人工补词表。新词由语料观测与社区词库证据产生；`scripts/lexicality.py`
把每条候选的成词证据写成可审计的 `lexicality.tsv`。

## 许可

词典以 GPL-3.0-or-later 随掠影分发，数据来源见 [NOTICE](NOTICE)。
