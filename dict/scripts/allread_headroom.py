#!/usr/bin/env python3
"""全读音变体的「决策模型无关」指标：窗口生存率与候选集大小。

`allread.py` 用的尺子是词频序下的 top1/top8，那是旧引擎的排序。决策模型
自己算 P(候选正确 | 上文, 按键)，会覆盖掉词频序，所以那两项在决策模型上
不再成立。仍成立的只有三件事：

  1. 可达性:  某个词的某种合法读音，能不能在按键下被检索到（模型救不了查不到的词）；
  2. 窗口生存: 正确词在按键下排到第几名。引擎用 384 的预筛池、96 的停顿窗口
     喂给模型；掉到池外的词，任何模型都看不见；
  3. 候选集大小: 模型按条打分，候选变多就是延迟变多。

同时把「生成读音」的实现选择拆开，只为回答一个问题：如果全读音在旧尺子上
有损失，这个损失来自「多读音」这个想法本身，还是来自「给不存在的读音编了
一个词频」这个实现细节。

用法:
  python allread_headroom.py --dict main-1000k.tsv --seeds wanxiang.dict.yaml \\
      frost-base.dict.yaml frost-ext.dict.yaml --cache cache \\
      --gold quanpin-words-v1.tsv --out /tmp/headroom
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import allread


def load_entries(path: str) -> dict[str, dict[str, int]]:
    """`词<TAB>词频<TAB>键` → 词 → {键: 词频}。保留同一词的多条读音。"""
    table: dict[str, dict[str, int]] = {}
    with open(path, encoding="utf-8") as f:
        for line in f:
            word, value, key = line.rstrip("\n").split("\t")
            row = table.setdefault(word, {})
            row[key] = max(row.get(key, 0), int(value))
    return table


def extra_readings(word: str, chars: dict[str, set[str]], have: set[str]) -> list[str]:
    return [k for k in allread.combos(word, chars) if k not in have]


def build_append(entries, chars):
    """原有读音一字不动，合法但未收录的读音各补一条 freq=1 的记录。"""
    out = {}
    for word, row in entries.items():
        if len(word) < 2:
            continue
        table = dict(row)
        for key in extra_readings(word, chars, table.keys()):
            table[key] = 1
        out[word] = table
    return out


def build_primary(entries, chars, discount):
    """原有读音按原词频，补充读音按 discount × 该词词频。"""
    out = {}
    for word, row in entries.items():
        if len(word) < 2:
            continue
        table = dict(row)
        top = max(row.values())
        for key in extra_readings(word, chars, table.keys()):
            table[key] = max(1, round(top * discount))
        out[word] = table
    return out


class Ranker:
    """按键 → 排好序的候选；外加可达性与窗口生存查询。"""

    def __init__(self, readings: dict[str, dict[str, int]], chars: dict[str, set[str]]):
        by_key: dict[str, list[tuple[int, str]]] = collections.defaultdict(list)
        for word, row in readings.items():
            for key, freq in row.items():
                by_key[key].append((freq, word))
        self.rank: dict[str, dict[str, int]] = {}
        self.size: dict[str, int] = {}
        for key, items in by_key.items():
            items.sort(key=lambda kv: (-kv[0], kv[1]))
            self.rank[key] = {word: i for i, (_, word) in enumerate(items, 1)}
            self.size[key] = len(items)
        self.by_key = by_key
        self.readings = readings
        self.syllables = {s for values in chars.values() for s in values}
        self.maxlen = max(map(len, self.syllables))

    def segment(self, plain: str, cap: int = 64) -> list[tuple[str, ...]]:
        out: list[tuple[str, ...]] = []
        n = len(plain)

        def walk(at: int, acc: list[str]) -> None:
            if len(out) >= cap:
                return
            if at == n:
                out.append(tuple(acc))
                return
            for end in range(at + 1, min(n, at + self.maxlen) + 1):
                piece = plain[at:end]
                if piece in self.syllables:
                    acc.append(piece)
                    walk(end, acc)
                    acc.pop()
                    if len(out) >= cap:
                        return

        walk(0, [])
        return out

    def candidates(self, plain: str) -> set[str]:
        words: set[str] = set()
        for seg in self.segment(plain):
            words.update(word for _, word in self.by_key.get("'".join(seg), ()))
        return words

    def rank_of(self, word: str, plain: str) -> int | None:
        """该词通过「读音恰好等于 gold 拼音」的键拿到的名次。"""
        best = None
        for key in self.readings.get(word, ()):
            if key.replace("'", "") != plain:
                continue
            found = self.rank.get(key, {}).get(word)
            if found and (best is None or found < best):
                best = found
        return best


def measure(ranker: Ranker, gold, windows=(96, 384)) -> dict:
    ranks = []
    sizes = []
    for plain, word in gold:
        rank = ranker.rank_of(word, plain)
        ranks.append(rank)
        sizes.append(len(ranker.candidates(plain)))
    n = len(gold)
    hit = sum(1 for r in ranks if r == 1)
    top8 = sum(1 for r in ranks if r and r <= 8)
    absent = sum(1 for r in ranks if r is None)
    out = {
        "n": n,
        "top1": hit / n,
        "top8": top8 / n,
        "absent": absent / n,
        "keys": sum(len(v) for v in ranker.readings.values()),
        "words": len(ranker.readings),
    }
    for w in windows:
        out[f"survive{w}"] = sum(1 for r in ranks if r and r <= w) / n
    ordered = sorted(sizes)
    out["cand_mean"] = sum(sizes) / n
    out["cand_p50"] = ordered[n // 2]
    out["cand_p90"] = ordered[int(n * 0.9)]
    out["cand_p99"] = ordered[int(n * 0.99)]
    out["cand_max"] = ordered[-1]
    return out


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dict", required=True)
    parser.add_argument("--seeds", nargs="*", default=[])
    parser.add_argument("--cache", required=True)
    parser.add_argument("--gold", required=True)
    parser.add_argument("--discounts", default="0.5,0.2,0.05")
    parser.add_argument("--out", default="output")
    args = parser.parse_args()

    chars = allread.load_chars(f"{args.cache}/8105.txt")
    entries = load_entries(args.dict)
    gold = allread.load_gold(args.gold)
    print(f"[load] 字表 {len(chars):,} 词典 {len(entries):,} 词 金标 {len(gold):,}", flush=True)

    variants: list[tuple[str, dict[str, dict[str, int]]]] = [
        ("基线（构建产物原样）", {w: dict(r) for w, r in entries.items() if len(w) >= 2}),
        ("补记录 freq=1（不动原排序）", build_append(entries, chars)),
    ]
    for d in [float(x) for x in args.discounts.split(",")]:
        variants.append((f"补充读音 ×{d} 词频", build_primary(entries, chars, d)))
    if args.seeds:
        seed = allread.load_seed(args.seeds)
        freq = {w: max(r.values()) for w, r in entries.items()}
        for d in [float(x) for x in args.discounts.split(",")]:
            readings, _ = allread.build(freq, chars, seed, d)
            variants.append((f"全读音重排 ×{d}（旧尺子口径）", readings))

    os.makedirs(args.out, exist_ok=True)
    report = []
    for label, readings in variants:
        ranker = Ranker(readings, chars)
        result = measure(ranker, gold)
        result["label"] = label
        pyd = f"{args.out}/{label.split('（')[0].replace(' ', '-')}.pyd"
        allread.write_pyd(readings, pyd)
        result["mib"] = os.path.getsize(pyd) / 2**20
        os.remove(pyd)
        print(
            f"[{label}] top1={result['top1']:.2%} top8={result['top8']:.2%} "
            f"缺席={result['absent']:.2%} 生存96={result['survive96']:.2%} "
            f"生存384={result['survive384']:.2%} 候选 p50={result['cand_p50']} "
            f"p90={result['cand_p90']} p99={result['cand_p99']} 最大={result['cand_max']} "
            f"键={result['keys']:,} {result['mib']:.1f}MiB",
            flush=True,
        )
        report.append(result)

    with open(f"{args.out}/headroom.json", "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=2)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
