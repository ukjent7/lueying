#!/usr/bin/env python3
"""从真实语料里取决策模型的监督四元组：(上文, 按键, 真词, 候选组)。

决策模型判断的是「这个候选该不该出现在这里」，监督只能来自真实句子里人真的写了
哪个词——不能来自另一个模型的排序（25M 的 KL 已经把文本路径训成复读机，见
`lueying/tools/phrase_fit/contrast/SYSTEM_ONE_2.md`）。所以这里只做一件事：
把语料按项目的分词口径切开，凡是被切成「一个词典词」的位置，就把它的同键候选
整组取出来，标出真词。

候选组 = 词典里与该词同按键的全部词条，按词频降序截到 `--window` 条。这就是引擎
在按键那一刻能给的候选集合（不含学习、模糊与预筛）。真词在组内第几名也就是词频序
名次，是决策模型要压过的基线。

用法：
  python3 decision_pairs.py --dict ../lueying/data/main.pyd4 \\
      --corpus /home/kk/work/merged114.jsonl --out /tmp/pairs.jsonl \\
      --stride 34 --max-docs 20000 --only-disputed --window 96
  （.pyd3/.pyd4 都从桶头 + 默认音 + 例外尾音还原完整读音，也可以直接给 .tsv；
   `--split` 再按文档 90/5/5 写 `<out>.train/.dev/.test.jsonl`）

输出每行：
  {"ctx": "上文（同句内，最多 --ctx 字）", "key": "hou'xuan", "gold": "候选",
   "cands": [["候选", 123], ...], "rank": 1, "src": "zhihu"}

`rank` 是真词在候选组里的名次（1 = 词频序首选）；决策模型的价值就体现在 rank > 1
的那些行上，`--only-disputed` 只留这些。`--exclude` 可同时接受
eval-shared（第 4 列 expected）与 quanpin-words-v1（`w-` id，第 3 列 gold）。
"""

from __future__ import annotations

import argparse
import collections
import glob
import gzip
import json
import os
import re
import sys
import time
import zlib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from dump_pyd import load as load_dict
from scan2 import Segmenter

HAN = re.compile(r"[一-鿿]+")
# 句子边界：句末标点与换行。同上文一起切，保证上文只来自同一句。
BOUNDARY = re.compile(r"[。！？；!?;\n\r]+")


def _load_tsv(path: str) -> dict[str, dict[str, int]]:
    """`词<TAB>词频<TAB>读音键`，build.py 产出的那份。"""
    table: dict[str, dict[str, int]] = collections.defaultdict(dict)
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < 3:
                continue
            word, freq, key = parts[0], parts[1], parts[2]
            table[word][key] = max(table[word].get(key, 0), int(freq))
    return table


def load_entries(path: str) -> dict[str, dict[str, int]]:
    """词 → {键: 词频}。词典里同一词的多条读音各自成键，都要保留。

    PYD3 v2 与 PYD4 都能从桶头、默认读音和例外尾音还原完整读音，所以直接用
    词典文件即可；PYD4 的词频是 8 位对数量化档，同档内按词形定先后。
    """
    if path.endswith(".tsv"):
        return _load_tsv(path)
    table: dict[str, dict[str, int]] = collections.defaultdict(dict)
    for key, word, freq in load_dict(path):
        table[word][key] = max(table[word].get(key, 0), freq)
    return table


def build_index(entries: dict[str, dict[str, int]]) -> tuple[dict[str, list[tuple[str, dict[str, int]]]], set[str]]:
    """按键 → [(词, {键: 词频})]，组内按词频降序；另返回分词用的词表。"""
    by_key: dict[str, list[tuple[str, dict[str, int]]]] = collections.defaultdict(list)
    for word, keys in entries.items():
        if len(word) < 2 or not HAN.fullmatch(word):
            continue
        for key in keys:
            by_key[key].append((word, keys))
    for group in by_key.values():
        group.sort(key=lambda item: (-max(item[1].values()), item[0]))
    return by_key, set(entries)


def documents(root: str):
    """共用语料目录（part-*.jsonl.gz）或单文件；每条给 (正文, 来源标签)。"""
    paths = sorted(glob.glob(os.path.join(root, "part-*.jsonl*")))
    if not paths:
        paths = [root]
    for path in paths:
        opener = gzip.open if path.endswith(".gz") else open
        with opener(path, "rt", encoding="utf-8", errors="replace") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    row = json.loads(line)
                except json.JSONDecodeError:
                    continue
                text = row.get("t") or ""
                if len(text) >= 8:
                    yield text, row.get("s") or "local"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dict", required=True, help="main.pyd4 / main.pyd 或 main-*.tsv")
    parser.add_argument("--corpus", required=True, help="merge.py 的目录或单个 jsonl(.gz)")
    parser.add_argument("--out", required=True)
    parser.add_argument("--max-docs", type=int, default=0, help="只取 N 篇（采样后），0 为不限")
    parser.add_argument("--stride", type=int, default=1,
                        help="每 N 篇取一篇；配合 --max-docs 可跨来源均匀抽样")
    parser.add_argument("--window", type=int, default=96, help="候选组截断")
    parser.add_argument("--ctx", type=int, default=48, help="上文最多保留多少字")
    parser.add_argument("--min-len", type=int, default=2)
    parser.add_argument("--max-len", type=int, default=6)
    parser.add_argument("--only-disputed", action="store_true",
                        help="只写候选组 ≥2 且真词不是词频首位的行")
    parser.add_argument("--exclude", default="", help="评测 tsv，逗号分隔；这些词与键不进训练集")
    parser.add_argument("--split", action="store_true",
                        help="按文档 crc32 写 <out>.train/.dev/.test.jsonl（90/5/5），不写单一文件")
    args = parser.parse_args()

    started = time.time()
    entries = load_entries(args.dict)
    by_key, words = build_index(entries)
    print(f"[dict] {len(entries):,} 词 {len(by_key):,} 键", flush=True)

    excluded_words: set[str] = set()
    for path in filter(None, args.exclude.split(",")):
        if not os.path.exists(path):
            continue
        with open(path, encoding="utf-8") as f:
            for line in f:
                if line.startswith("#") or "\t" not in line:
                    continue
                fields = line.rstrip("\n").split("\t")
                if fields[0] in ("id", "category", "source"):
                    continue
                # eval-shared: category, source, pinyin, expected, context
                # quanpin-words-v1: id(w-…), input, gold, syllables, tags
                if fields[0].startswith("w-") and len(fields) >= 3:
                    excluded_words.add(fields[2])
                elif len(fields) >= 4:
                    excluded_words.add(fields[3])
    if excluded_words:
        print(f"[exclude] {len(excluded_words):,} 个评测词不进训练集", flush=True)

    segmenter = Segmenter(words)
    lengths = segmenter.lengths
    docs = clauses = chars = tokens = kept = 0
    seen = 0
    disputed = rank_hist = 0
    rank_counts: collections.Counter = collections.Counter()
    by_source: collections.Counter = collections.Counter()
    hit_keys = collections.Counter()
    split_files = (
        {
            name: open(f"{args.out}.{name}.jsonl", "w", encoding="utf-8")
            for name in ("train", "dev", "test")
        }
        if args.split
        else {}
    )
    split_counts: collections.Counter = collections.Counter()

    with open(args.out, "w", encoding="utf-8") as out:
        for text, source in documents(args.corpus):
            seen += 1
            if args.stride > 1 and (seen - 1) % args.stride:
                continue
            if args.max_docs and docs >= args.max_docs:
                break
            docs += 1
            # 按文档切分，同一篇的上文不会一半在 train、一半在 test。
            part = "train"
            if args.split:
                bucket = zlib.crc32(text.encode("utf-8")) % 100
                part = "train" if bucket < 90 else "dev" if bucket < 95 else "test"
            target = out
            if args.split:
                target = split_files[part]
            split_counts[part] += 1
            for sentence in BOUNDARY.split(text):
                if not sentence:
                    continue
                clauses += 1
                chars += len(sentence)
                # 最长匹配切分，同时给出每段在句中的起点：上文必须是这句话里、
                # 这个词之前的原文，不能跨句、不能拼凑。
                spans = longest_match(sentence, words, lengths)
                tokens += len(spans)
                for word, start in spans:
                    if not (args.min_len <= len(word) <= args.max_len):
                        continue
                    if word in excluded_words:
                        continue
                    context = sentence[max(0, start - args.ctx):start]
                    for key in entries[word]:
                        group = by_key.get(key)
                        if not group:
                            continue
                        cands = [[w, max(f.values())] for w, f in group[: args.window]]
                        rank = next((i for i, (w, _) in enumerate(cands, 1) if w == word), 0)
                        if not rank:
                            continue
                        if len(group) > 1:
                            disputed += 1
                            hit_keys[key] += 1
                        rank_counts[rank if rank <= 8 else 9] += 1
                        if args.only_disputed and (len(group) < 2 or rank == 1):
                            continue
                        by_source[source] += 1
                        kept += 1
                        target.write(json.dumps({
                            "ctx": context, "key": key, "gold": word, "rank": rank,
                            "cands": cands, "src": source,
                        }, ensure_ascii=False) + "\n")

    if args.split:
        for handle in split_files.values():
            handle.close()
        try:
            os.remove(args.out)
        except OSError:
            pass
        print("  文档切分 " + "  ".join(f"{k}:{v:,}" for k, v in split_counts.items()), flush=True)

    elapsed = time.time() - started
    print(
        f"[done] 文档 {docs:,} 句 {clauses:,} 字 {chars:,} 词 {tokens:,} 四元组 {kept:,} "
        f"({kept / max(1, docs):.1f}/篇, {kept / max(1, tokens):.2%}/词)",
        flush=True,
    )
    print(f"  多候选组 {disputed:,} / 全部词 {kept + rank_counts[1]:,}", flush=True)
    print("  词频序名次 " + "  ".join(f"{r}:{rank_counts[r]}" for r in sorted(rank_counts)), flush=True)
    print("  来源 " + "  ".join(f"{s}:{n:,}" for s, n in by_source.most_common()), flush=True)
    print(f"  用时 {elapsed:.1f}s → {args.out}", flush=True)
    return 0


def longest_match(sentence: str, words: set[str], lengths: list[int]) -> list[tuple[str, int]]:
    """最长匹配切分，返回 [(词, 起点)]。词典外片段按单字跳过。"""
    at, n = 0, len(sentence)
    out: list[tuple[str, int]] = []
    while at < n:
        for length in lengths:
            if at + length <= n and sentence[at:at + length] in words:
                out.append((sentence[at:at + length], at))
                at += length
                break
        else:
            at += 1
    return out


if __name__ == "__main__":
    raise SystemExit(main())
