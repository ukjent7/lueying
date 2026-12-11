# 拼词首页实验（离线，不改变输入法）

问题不是一句话能否在语料里搜到，而是：在没有上文时，是否应该让这几个字占首页？一项可以是合理的半句话；低频不是负例。这里不设词黑名单，不用个人输入、测试金标或评测句来训练模型，不把候选移出池子。

## 尺子

- `probes.tsv`：9 个开发输入、20 个按词族另外列出的正常拼词、2 个显式上文对照。先定输入和目标，再看当前引擎的页。不是用户流量抽样。
- `weak.tsv`：查看原版键入结束/停顿两阶段各前八项后，**在看实验排序前**标出空上文时特别牵强的候选。「后宣传、厚宣传、吼宣传」不是负例。空白是未标，不表示正确。统计的是这些已标候选在前五的槽位数；输入变体分开计数，不把它当作总体发生率。若从更深处调进原先未标的候选，须直接检查顶上来的文字。
- 公共 `accuracy-v2/nightly` 的 2,000 条固定输入，清空学习。检查真实引擎初排、共享基准的 8M/25M 停顿终排；分别看标准化和严格的首位、前五，配对计新增/丢失。生产逐键调度、重新搜索、输入耗时、用户学习、实际选词成本均不在这个**固定候选池回放**中。
- 共用当前主词典、搭配表、默认模糊音、原排序；缺席的候选不能被回放救回。只在空上文且无置顶/快捷项时处理 3–5 字、正好由两个词组成的整键候选；不处罚词典整词、缩在后面的低质量读法、学习项或补全。两条有上文的例子是“不改原行为”的控制，不是“新模型理解了语境”的证据。

## 各组问的不是同一件事

| 组 | 使用的证据 |
|---|---|
| base | 不动原排序。 |
| word | 用成品词表对独立维基样本最长匹配分词。比较实见次数和“左右词独立”下的期望次数；至少 6 次期望机会且平滑比值低于 1/2 才下调，未见本身不中枪。 |
| class | 精确词对不能判断时，依次看「左词语义类→右词」「左类→右类」。各表用自己的左右边际和总数。训练只用单一语义类的词；判断多义词须所有可能类别同意。 |
| boundary | 现有 8M：比较右词接在左词后、接在句号后、单独出现的逐字均分。连接比分别断开都差一倍才下调；表外字弃权。不是按整串模型分再排一次。 |
| arpa | 独立的 libime 中文 ARPA 的二元部分：直接命中用条件概率，未命中用文件中实际 backoff，表外词弃权。与右词自身概率相比低一倍才下调。不加句末，不重复累加右词词频。不是用另一套输入法的候选当答案。 |
| rescue | 使用同一 ARPA 但不处罚弱证据。只给直接有记录、搭配提升至少四倍、相同输入可逐词精确拼出的候选加分，最多在前 32 项的可动槽位中移动。 |
| masked / masked-rescue | 离线中文 BERT 遮住整个左词或右词，比较另一词可见与同位置也被遮住时的逐字对数概率。两个方向都差才下调、都好才允许精确拼词上调。未知字弃权。模型不进入输入法。 |

下调组只在原前八项中把判弱项稳定移到后面。上调组以原位置的 `log(rank)` 为基础，增益最多 `log(16)`，只重排可动槽位。所有组都校验候选集合不变、窗口以外的次序不变。阈值是本轮固定的实验定义，不是生产参数。

## 结果

后续的[同键多解偏好实验](preferences/README.md)单独训练、冻结参数，并盲审所有新进首页的候选；也未启用。

主仓 `e81a619a`，词库 `v0.3.0-beta.1`。从 48,829 篇文档的 26,586,683 个汉字统计了 9,819,336 次词间衔接。原版抓帧与先前 2,000 条 nightly 的初排、终排严格/标准化首位和前五共八个基线计数逐项一致。下表是固定池回放，不是新引擎的 nightly 门禁或线上效果。

| 组 | 20 条正常拼词终排首位 / 前五 | 这 20 页中已标的牵强项（少为好） | 2,000 条终排首位 / 前五（标准化） |
|---|---:|---:|---:|
| base | 10 / 15 | 23 | 1510 / 1634 |
| word | 10 / 15 | 23 | 1510 / 1634 |
| class | 10 / 15 | 24 | 1510 / 1634 |
| boundary | 10 / 16 | 24 | 1510 / 1634 |
| arpa | 10 / 14 | 26 | 1508 / 1634 |
| rescue | 11 / 16 | 23 | 1510 / 1634 |
| masked | 7 / 14 | 28 | 1507 / 1631 |
| masked-rescue | 10 / 15 | 22 | 1509 / 1634 |

- `houxuanchuan`：基线依次是「后宣传、厚宣传、吼宣传、猴宣传、候选穿」。小语料中四个「…＋宣传」都零次，即使左右词独立，`猴＋宣传` 的期望也只有 **0.012 次**，零并不反常。语义类数据有「猴子」却没有裸词「猴」；没有为这个例子手工补类。
- libime 参考模型有 4,789,953 个二元项。在它的二元概率中，「猴＋宣传」和「猴＋爬树」都回退，扣除右词边际后，两个接法的修正**完全相同**。负向使用反而把「后宣传」挪出了首页。8M 则把「吼宣传」从第 3 挪出首页，「猴宣传」从第 4 升到第 3。
- `rescue` 把「签订单」从第 8 拉到第 1，前五确实多了一个好答案，但没救「猴宣传」。这一组在公共 2,000 条上连首页次序都没有改变，不能据此声称提升了整体准确率。「猴爬树」在生产基线第 24，「猴摘桃」在第 151；只在前八里降权不能把它们提进来。
- BERT 的双向负证据把原先终排第一的「熊爬树」也判弱了。BERT 正向组看似少一个已标负例，逐页看却把原前八之外的「考怯子」提进了「烤茄子」那一页。这种“换一种怪法”不算改善。初排的失败也不能靠终排掩盖：8M 边界组在正常拼词里把「留预算」从第 1 挪到了第 5。
- **结论：没有一组同时清掉问题首页、保住原本合理的组合、且在公共回归上不退。均不启用。** 这些数据不否定所有 n-gram、BERT 或联合解码；本轮测的是明确定义的附加信号，不是把整个词图换成另一套解码器。下一次值得验证的是用同一拼音下真实竞争的候选来训练相对偏好；独立盲评所有新进首页的文字，而不只数已知坏例。

## 复现

从仓库根目录执行。资源均为**研究输入**；不随仓库或安装包分发。下载到新的临时目录，勿使用用户配置目录。命令中的 `python3` 对 ARPA 的 `tarfile` zstd 支持需要 Python 3.14+；其余非神经分析只依赖标准库。

```sh
D=target/phrase-fit-v1
mkdir -p "$D"

W=https://huggingface.co/datasets/pleisto/wikipedia-cn-20230720-filtered/resolve/4cef256a3f426ae1d3f6930c8cd59a32d785d99d
curl -fsSL --range 0-100663295 --max-filesize 100663296 "$W/wikipedia-cn-20230720-filtered.json?phrase-fit=96MiB" -o "$D/wiki.prefix"
C=https://raw.githubusercontent.com/omwn/omw-data/406bf83b3c507a3d1f26e88252d5d66893fd36bf/wns/cow
curl -fsSL "$C/LICENSE" -o "$D/cow.LICENSE"
curl -fsSL "$C/wn-data-cmn.tab" -o "$D/cow.tab"
curl -fsSL https://raw.githubusercontent.com/nltk/nltk_data/550b6625bcef1f2abff2ff770a5a0d272c9c6b2a/packages/corpora/wordnet.zip -o "$D/wordnet.zip"
curl -fsSL https://download.fcitx-im.org/data/lm_sc.arpa-20260629.tar.zst -o "$D/reference.arpa.tar.zst"
python3 tools/phrase_fit/train.py "$D" data/main.pyd

PYTHONPATH=tools python3 -c 'from bench_accuracy import *; import sys; rows=payload(choose("nightly")[0]); assert sha(rows.encode())==MANIFESTS["nightly"]; assets(ROOT/"data"); sys.stdout.write(rows)' > "$D/nightly.tsv"
cargo build --locked --release -p lueying-bench --no-default-features --bin lueying-bench --example join-evidence
B=target/release/lueying-bench
for corpus in tools/phrase_fit/probes.tsv "$D/nightly.tsv"; do
    "$B" pool-dump --page-orders --corpus "$corpus" --dict data/main.pyd --gram data/collocation.bin \
        --rerank-dir data/rerank --out "$D/$(basename "$corpus" .tsv).jsonl"
done
python3 tools/phrase_fit/junctions.py "$D/probes.jsonl" "$D/nightly.jsonl" | \
    target/release/examples/join-evidence data/rerank > "$D/boundary.tsv"
python3 tools/phrase_fit/reference.py "$D/reference.arpa.tar.zst" data/main.pyd "$D/reference.json" "$D/nightly.jsonl" "$D/probes.jsonl"
python3 tools/phrase_fit/replay.py "$D/counts.sqlite" "$D/probes.jsonl" "$D/probe-final.json" \
    --neural "$D/boundary.tsv" --reference "$D/reference.json" --labels tools/phrase_fit/weak.tsv --all-pages
python3 tools/phrase_fit/replay.py "$D/counts.sqlite" "$D/nightly.jsonl" "$D/nightly-summary.json" \
    --neural "$D/boundary.tsv" --reference "$D/reference.json"
```

训练输入：Pleisto 的简体中文维基样本（CC BY-SA 3.0）；Chinese Open Wordnet（Francis Bond、Shan Wang）与 Princeton WordNet 3.0 的词义类；ARPA 版本及摘要取自 fcitx/libime 的 `data/CMakeLists.txt`。实验不对第三方资产的再分发作许可结论。维基样本是固定字节前缀，不代表对话或用户实际输入。

可选的 BERT 对照仅用于研究。模型为 `Xenova/bert-base-chinese`（量化填空模型），两个回放仍使用完全相同的冻结候选，仅对新增组评分：

`numpy` 与 `onnxruntime` 钉在具体版本：新版会改变同一模型的分数，复现已有报告时不要升级。

```sh
M=https://huggingface.co/Xenova/bert-base-chinese/resolve/18b8e1c8e40928dbaa1f7e7f49a4c64c94f6785b
curl -fsSL "$M/onnx/model_quantized.onnx" -o "$D/masked.onnx"
curl -fsSL "$M/vocab.txt" -o "$D/masked-vocab.txt"
uv venv --python 3.12 "$D/ort-env"
uv pip install --python "$D/ort-env/bin/python" numpy==2.2.6 onnxruntime==1.22.1
"$D/ort-env/bin/python" tools/phrase_fit/masked.py "$D/masked.onnx" "$D/masked-vocab.txt" \
    "$D/masked.json" "$D/nightly.jsonl" "$D/probes.jsonl"
python3 tools/phrase_fit/replay.py "$D/counts.sqlite" "$D/probes.jsonl" "$D/masked-probes.json" \
    --masked "$D/masked.json" --reference "$D/reference.json" --arms masked masked-rescue --all-pages --labels tools/phrase_fit/weak.tsv
python3 tools/phrase_fit/replay.py "$D/counts.sqlite" "$D/nightly.jsonl" "$D/masked-nightly.json" \
    --masked "$D/masked.json" --reference "$D/reference.json" --arms masked masked-rescue
```
