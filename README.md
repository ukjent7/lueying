# 掠影词典 (Lueying Dict)

掠影输入法的自研词库。词频来自语料统计，读音来自真实句子上的上下文注音。万象和白霜
只提供新词候选的词形，它们的词频和读音都不读取。

## 流水线

| 阶段 | 脚本 | 产物 |
|---|---|---|
| 语料统计 | `scripts/scan.py` | 每个来源一份词次与文档频次 |
| 上下文注音 | `scripts/annotate.py` | 词的实际读音分布（g2pW，需要 GPU） |
| 选词打包 | `scripts/build.py` | 多档 `main-<档位>.tsv` / `.pyd` |
| 门禁 | `scripts/evaluate.py` | 词形、读音、可达性检查 |

各阶段通过中间文件衔接，换掉一个阶段（新的注音模型、新的语料）不影响其余部分。
全流程在云上自动跑：手动触发 `pipeline` 工作流，`cloud/pipeline.py` 在 Kaggle 上依次跑完各阶段，
门禁通过后发 Release 并调用主仓基准。需要仓库密钥 `KAGGLE_API_TOKEN`。

## 选词

语料分四类：网页基础层（Ultra-FineWeb、FineWeb-2）、对话（LCCC）、2025–2026 新文本
（Common Crawl）。混合权重用 EM 在开发集上学，不手工指定；新词随新语料进入词频。

所有档位由同一条效用排序截断：混合概率 × 词表可信度 × 解码必要性。解码必要性来自
拿掉这个词后的整句解码，同一拼音仍能解出原词就说明它可以由更短的词拼出，收录它
只增加体积。

语料追不上最新的词，所以万象和白霜的词形作为候选参与同一条排序，和词表收录的词同样加权，
入选与否仍看效用。候选来源半年更新一次，钉在 `cloud/stage.py`；更新的词交给输入法的自造词。

## 构建

```bash
python3 scripts/scan.py --source ultra --max-chars 600000000 --out stats/ultra.pkl
python3 scripts/annotate.py --max-chars 80000000 --out stats/readings.pkl
python3 scripts/build.py --stats stats/*.pkl --readings stats/readings.pkl --cache cache \
  --dev sampled.jsonl.gz --exclude eval-shared-v1.tsv
python3 scripts/evaluate.py output/main-400k.tsv
```

`cache/` 放 `8105.txt`、`pinyin-data.txt`、`phrase-pinyin.txt`、`cedict.gz`。

## 许可

词典以 GPL-3.0-or-later 随掠影分发，数据来源见 [NOTICE](NOTICE)。
