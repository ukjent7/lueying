#!/usr/bin/env python3
"""决策模型视角下词典唯一还负责的事：候选集召回，以及召回缺口的成因。

决策模型自己算 P(正确 | 上文, 按键)，它会覆盖词频序，所以 top1/top8 这类
「排在词频序第几名」的数字在决策模型上不再成立。剩下的只有：

  召回   正确词有没有进入这个按键的候选集。没进来的词，模型看不见，救不回来。
  规模   模型按条打分，候选集越大延迟越高。
  体积   词典本身的存储代价。

召回缺口逐条归因：
  hit        词典里有该词条，键命中；
  reading    词条在，但键不是词典收录的读音（全读音想救的就是这一类）；
  truncated  金标 input 是完整拼音的前缀（金标自身的截断，与词典无关）；
  missing    词条根本不在词典。
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import allread
import allread_headroom as head


def classify(plain: str, word: str, readings: dict[str, dict[str, int]],
             chars: dict[str, set[str]], allowed: list[str]) -> str:
    keys = readings.get(word)
    if not keys:
        return "missing"
    for key in keys:
        if key.replace("'", "") == plain:
            return "hit"
    legal = [k for k in allowed if k.replace("'", "") == plain]
    if legal:
        return "reading"
    if any(k.replace("'", "").startswith(plain) for k in allowed):
        return "truncated"
    return "other"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dict", required=True)
    parser.add_argument("--cache", required=True)
    parser.add_argument("--gold", required=True)
    parser.add_argument("--out", default="output")
    args = parser.parse_args()

    chars = allread.load_chars(f"{args.cache}/8105.txt")
    entries = head.load_entries(args.dict)
    gold = allread.load_gold(args.gold)
    base = {w: dict(r) for w, r in entries.items() if len(w) >= 2}
    wide = head.build_append(entries, chars)

    report = {}
    for label, readings in (("基线", base), ("全读音", wide)):
        ranker = head.Ranker(readings, chars)
        buckets: collections.Counter = collections.Counter()
        examples: dict[str, list[str]] = collections.defaultdict(list)
        sizes = []
        for plain, word in gold:
            allowed = allread.combos(word, chars, cap=64) if word in readings else []
            kind = classify(plain, word, readings, chars, allowed)
            buckets[kind] += 1
            if len(examples[kind]) < 10:
                examples[kind].append(f"{word}({plain})")
            sizes.append(len(ranker.candidates(plain)))
        n = len(gold)
        sizes.sort()
        recall = (n - buckets["missing"] - buckets["truncated"] - buckets["other"]) / n
        row = {
            "label": label,
            "n": n,
            "recall": recall,
            **{k: v for k, v in buckets.items()},
            "cand_p50": sizes[n // 2],
            "cand_p99": sizes[int(n * 0.99)],
            "cand_mean": sum(sizes) / n,
            "keys": sum(len(v) for v in readings.values()),
            "examples": dict(examples),
        }
        report[label] = row
        print(f"[{label}] 召回={recall:.2%}  "
              + "  ".join(f"{k}={v}" for k, v in sorted(buckets.items()) if k != "hit")
              + f"  | 命中={buckets['hit']}"
              + f"  候选 均值={row['cand_mean']:.1f} p50={row['cand_p50']} "
                f"p99={row['cand_p99']}  键={row['keys']:,}", flush=True)
        for kind in ("reading", "truncated", "missing", "other"):
            if examples.get(kind):
                print(f"    {kind}: {', '.join(examples[kind])}", flush=True)

    os.makedirs(args.out, exist_ok=True)
    with open(f"{args.out}/recall.json", "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=2)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
