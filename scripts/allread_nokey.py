#!/usr/bin/env python3
"""不存读音的词典能不能成立：逐字匹配 + 词频截断后的召回。

决策模型接管排序以后，词典不需要再回答「这个词怎么读」，只需要回答
「这个词存在吗、多常见」。于是读音键整列可以删掉，查询时按单字读音集合
逐字展开。这个脚本量代价：展开后的候选池有多大，按词频截到第 N 名还能召回多少。

池子大小是唯一风险点，所以真实按键与金标分开报，并区分全拼与缩写。
"""

from __future__ import annotations

import argparse
import collections
import random
import sys

import allread

HANZI = allread.HANZI
MAX_SYL = 6
# 一个字的读音集合最多 400 多条，64 位放不下；每字固定占一段。
STRIDE = 512
STRIDE_MASK = (1 << STRIDE) - 1


class SylTable:
    """字 → 读音 id 集合，以及每个前缀能展开成哪些音节。"""

    def __init__(self, chars: dict[str, set[str]]):
        names = sorted({s for v in chars.values() for s in v})
        self.names = names
        self.id = {s: i for i, s in enumerate(names)}
        self.mask: dict[str, int] = {}
        for ch, values in chars.items():
            m = 0
            for s in values:
                m |= 1 << self.id[s]
            self.mask[ch] = m
        self.starts: dict[str, set[str]] = collections.defaultdict(set)
        for s in names:
            for k in range(1, len(s) + 1):
                self.starts[s[:k]].add(s)
        self.letters = {c for c in "abcdefghijklmnopqrstuvwxyz"}

    def word_mask(self, word: str) -> int | None:
        packed = 0
        for i, ch in enumerate(word):
            m = self.mask.get(ch)
            if m is None:
                return None
            packed |= m << (STRIDE * i)
        return packed

    def segments(self, plain: str, cap: int = 256) -> list[list[str]]:
        """无空格全拼的全部音节切法（每段仍可能被前缀放宽，所以留原串）。"""
        out: list[list[str]] = []
        n = len(plain)

        def walk(at: int, acc: list[str]) -> None:
            if len(out) >= cap:
                return
            if at == n:
                out.append(list(acc))
                return
            for end in range(at + 1, min(n, at + MAX_SYL) + 1):
                piece = plain[at:end]
                if piece in self.starts:
                    acc.append(piece)
                    walk(end, acc)
                    acc.pop()

        walk(0, [])
        return out


def fits(packed: int, pieces: list[str], table: SylTable) -> bool:
    """每个字只要有一条读音以前缀 piece 开头即可（全拼、缩写、模糊共用一个判据）。"""
    for i, piece in enumerate(pieces):
        mask = (packed >> (STRIDE * i)) & STRIDE_MASK
        if not any(mask >> table.id[s] & 1 for s in table.starts[piece]):
            return False
    return True


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dict", required=True)
    parser.add_argument("--cache", required=True)
    parser.add_argument("--gold", required=True)
    parser.add_argument("--user", required=True)
    parser.add_argument("--gold-sample", type=int, default=3000)
    parser.add_argument("--max-len", type=int, default=6)
    args = parser.parse_args()

    chars = allread.load_chars(f"{args.cache}/8105.txt")
    table = SylTable(chars)
    freq, _ = allread.load_dict(args.dict)

    words: list[tuple[str, int]] = []
    packed: list[int] = []
    for word, value in freq.items():
        if not (2 <= len(word) <= args.max_len) or not HANZI.match(word):
            continue
        p = table.word_mask(word)
        if p is None:
            continue
        words.append((word, value))
        packed.append(p)
    print(f"[词典] {len(words):,} 个多字词（2–{args.max_len} 字，字都在 8105）", flush=True)

    # 桶键 = (词长, 首字第一条读音的首字母)；桶内按词频降序。
    buckets: dict[tuple[int, str], list[int]] = collections.defaultdict(list)
    for i, (word, _) in enumerate(words):
        first = table.mask[word[0]]
        letters = set()
        m = first
        while m:
            low = m & -m
            letters.add(table.names[low.bit_length() - 1][0])
            m ^= low
        for letter in letters:
            buckets[(len(word), letter)].append(i)
    for idx in buckets.values():
        idx.sort(key=lambda i: -words[i][1])
    print(f"[索引] {len(buckets):,} 个桶，平均 {sum(map(len, buckets.values())) / len(buckets):.0f} 条", flush=True)

    def lookup(key: str) -> list[int]:
        plain = key.replace("'", "")
        hit: set[int] = set()
        for pieces in table.segments(plain):
            for i in buckets.get((len(pieces), pieces[0][0]), ()):
                if i not in hit and fits(packed[i], pieces, table):
                    hit.add(i)
        return sorted(hit, key=lambda i: -words[i][1])

    def rank_of(key: str, word: str) -> tuple[int | None, int]:
        pool = lookup(key)
        for pos, i in enumerate(pool, 1):
            if words[i][0] == word:
                return pos, len(pool)
        return None, len(pool)

    real = []
    with open(args.user, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 3 and parts[0] == "w" and 2 <= len(parts[2]) <= args.max_len \
                    and HANZI.match(parts[2]):
                real.append((parts[1], parts[2]))

    gold = []
    for plain, word in allread.load_gold(args.gold):
        if 2 <= len(word) <= args.max_len and table.word_mask(word) is not None \
                and table.segments(plain.replace("'", "")):
            gold.append((plain.replace("'", ""), word))
    random.seed(11)
    if len(gold) > args.gold_sample:
        gold = random.sample(gold, args.gold_sample)
    print(f"[样本] 真实按键 {len(real)} 条，金标 {len(gold)} 条（可逐字拼出的全集已抽样）", flush=True)

    for name, data in (("真实按键", real), ("金标", gold)):
        rows = [(rank_of(key, word)) for key, word in data]
        n = len(rows)
        sizes = sorted(s for _, s in rows)
        print(f"\n=== {name} ({n} 条) ===")
        print(f"  候选池 p50={sizes[n // 2]} p90={sizes[int(n * .9)]} "
              f"p99={sizes[int(n * .99)]} 最大={sizes[-1]}")
        for cut in (8, 16, 32, 64, 96, 192, 384):
            hit = sum(1 for pos, _ in rows if pos and pos <= cut)
            print(f"  召回@{cut:<4} {hit:5d}/{n} = {hit / n:6.2%}", flush=True)
        lost = [(k, w) for (k, w), (pos, _) in zip(data, rows) if pos is None]
        if lost:
            print(f"  完全没进池 {len(lost)} 条: {lost[:8]}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
