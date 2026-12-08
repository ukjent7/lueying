"""分层尺子 v2：用词典自己的键做词表，多解时逐个键查期望词。

修复 v1 的两个错误：
  1. 自己构造音节表 → ai'guo'zhu'yi 这种非最小切分被判成无解
  2. 多解直接放弃 → 896 条金标被误判为缺席

多解的正确处理：把所有合法切分都映射到词典键，只要有一个键里含期望词就算命中；
若多个键都含，取排名最好的那个（宽松口径，会在报告里注明）。
"""
import argparse
import collections
import gzip
import re

from dump_pyd import MAGIC3_V1, load as load_binary
from pykey import key_syllables, all_keys

HANZI = re.compile(r"^[\u4e00-\u9fff]+$")


def load_pyd(path):
    """读 PYD2、PYD3 v2、PYD4 或 TSV，按完整读音建索引。"""
    if path.endswith(".tsv"):
        keyed = collections.defaultdict(dict)
        with open(path, encoding="utf-8") as f:
            for line in f:
                word, freq, key = line.rstrip("\n").split("\t")
                keyed[key][word] = max(keyed[key].get(word, 0), int(freq))
        return keyed
    with open(path, "rb") as f:
        if f.read(8) == MAGIC3_V1:
            raise ValueError("PYD3 v1 只有桶首音节，无法评测完整读音")
    keyed = collections.defaultdict(dict)
    for key, word, freq in load_binary(path):
        if freq > keyed[key].get(word, 0):
            keyed[key][word] = freq
    return keyed


def load_cedict(path):
    out = set()
    with gzip.open(path, "rt", encoding="utf-8") as f:
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            parts = line.split("/", 1)[0].split()
            if len(parts) >= 2:
                out.add(parts[1])
    return out


def load_gold(path):
    rows = []
    for line in open(path, encoding="utf-8"):
        if line.startswith("#") or not line.strip():
            continue
        f = line.rstrip("\n").split("\t")
        # 5 列格式（chinese-ime-lm quanpin-words-v1）首列是 id，拼音在第二列。
        if f and f[0].startswith("w-") and len(f) >= 3:
            f = f[1:]
        if len(f) >= 2 and HANZI.match(f[1]):
            rows.append((f[0], f[1]))
    return rows


class Scorer:
    def __init__(self, path):
        keyed = load_pyd(path)
        for key, bucket in keyed.items():
            ordered = sorted(bucket, key=lambda word: (-bucket[word], word))
            keyed[key] = {word: i for i, word in enumerate(ordered, 1)}
        self.keyed = keyed
        self.sylls = key_syllables(keyed)
        self.maxlen = max(map(len, self.sylls), default=0)

    def rank(self, pinyin, word):
        """命中返回排名；在桶里找不到返回 -1；键都切不出返回 None。"""
        keys = all_keys(pinyin, self.keyed, self.sylls, self.maxlen)
        if not keys:
            plain = pinyin.lower().replace(" ", "")
            keys = [plain] if plain in self.keyed else []
        if not keys:
            return None
        best = None
        for key in keys:
            rank = self.keyed[key].get(word)
            if rank is not None:
                best = rank if best is None else min(best, rank)
        return -1 if best is None else best


def score(scorer, gold):
    n = len(gold)
    t1 = t8 = miss = 0
    for pinyin, word in gold:
        r = scorer.rank(pinyin, word)
        if r is None or r == -1:
            miss += 1
            continue
        t1 += r == 1
        t8 += r <= 8
    return dict(n=n, top1=t1 / n, top8=t8 / n, miss=miss / n)


def main():
    parser = argparse.ArgumentParser(description="用外部金标衡量词典，不拿旧词典考自己。")
    parser.add_argument("dicts", nargs="+", help="一个或多个 PYD2、PYD3 v2、PYD4 或 TSV 词典")
    parser.add_argument("--gold", default="/tmp/dictwork/eval-words.tsv",
                        help="全拼<TAB>期望词；来源 Microsoft SampleIMESimplifiedQuanPin (MIT)")
    parser.add_argument("--cedict", default="/tmp/cache/cedict.gz",
                        help="CC-CEDICT (CC BY-SA 4.0)，用来分出真词层和词组层")
    args = parser.parse_args()

    gold = load_gold(args.gold)
    ced = load_cedict(args.cedict)
    print(f"金标 {len(gold)} 条 | CC-CEDICT {len(ced):,} 词\n")

    tiers = [
        ("全部", gold),
        ("CEDICT 认可（真词层）", [(p, w) for p, w in gold if w in ced]),
        ("CEDICT 不认（词组层）", [(p, w) for p, w in gold if w not in ced]),
        ("2字", [(p, w) for p, w in gold if len(w) == 2]),
        ("3字", [(p, w) for p, w in gold if len(w) == 3]),
        ("4字+", [(p, w) for p, w in gold if len(w) >= 4]),
    ]

    scorers = [(p, Scorer(p)) for p in args.dicts]
    head = f"{'层':26s} {'n':>5s}"
    for path, _ in scorers:
        tag = path.rsplit("/", 1)[-1].rsplit(".", 1)[0]
        head += f" {tag[:11]:>11s}"
    print(head)
    for name, rows in tiers:
        line = f"{name:26s} {len(rows):5d}"
        for _, sc in scorers:
            s = score(sc, rows)
            line += f"  {s['top1']:4.1%}/{s['top8']:4.1%}/{s['miss']:4.1%}"
        print(line)
    print("\n每列是 top1 / top8 / 缺席率")


if __name__ == "__main__":
    main()
