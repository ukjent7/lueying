#!/usr/bin/env python3
"""用外部领域词表测语料对各领域的覆盖：哪些专业词能靠语料自己长出来。

金标是 THUOCL（清华开放中文词库，MIT），11 个领域各自独立编纂，不来自本项目任何源。
判据与 build.py 同源，避免两套口径：

- 入档：`count >= MIN_COUNT` 且过 `_support`（网页源看 df，人工源看 df 下限）；
- 排位：在全部入档多字词里按 `p` 降序，看领域词落在第几百分位。

两种口径都报：

- `支持率`：领域词里有多少进了档位。这是「语料能不能产出这个词」；
- `词典率`：如果拿真词典比，领域词里有多少在 CEDICT/phrase-pinyin 里。作为参照，
  区分「语料没看见」和「这个词本来就不是通用词」。

用法：python3 domain_cover.py --stats ../stats/ultra.pkl --web ultra \
      --gold /tmp/thuocl.json --cache ../cache --json out.json
"""
from __future__ import annotations

import argparse
import gzip
import json
import os
import pickle
import re
import sys

MIN_COUNT = 3
MIN_DF = 2
WEB_MIN_DF = 8
WEB_SPIKE_RATIO = 8.0
MAX_WORD = 6
# build.py 的候选资格：纯汉字、2..6 字。不加这一条，`C语言`/`32位`/`i++`
# 会被算成「语料没产出」，其实它们从来就不是候选。
HANZI = re.compile(r"^[一-鿿]+$")


def eligible(word: str) -> bool:
    return 2 <= len(word) <= MAX_WORD and bool(HANZI.match(word))


def load_stats(path: str) -> tuple[dict[str, tuple[int, int]], int]:
    with open(path, "rb") as f:
        body = pickle.load(f)
    table = {}
    for word, packed in body["grams"][0].items():
        table[word] = (packed >> 32, packed & 0xFFFFFFFF)
    return table, body["tokens"]


def support(df: int, count: int, web: bool, web_df: int, min_df: int) -> bool:
    if not web:
        return df >= min_df
    if df >= web_df:
        return True
    return df >= min_df and count / df <= WEB_SPIKE_RATIO


def load_cedict(path: str) -> set[str]:
    """CC-CEDICT：`繁体 简体 [拼音] /释义/`，词形取第二列。"""
    words: set[str] = set()
    if not path or not os.path.exists(path):
        return words
    with open(path, "rb") as raw:
        stream = gzip.GzipFile(fileobj=raw) if path.endswith(".bin") or path.endswith(".gz") else raw
        for line in stream:
            text = line.decode("utf-8", "replace")
            if text.startswith("#"):
                continue
            parts = text.split()
            if len(parts) >= 3 and parts[2].startswith("["):
                words.add(parts[1])
    return words


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--stats", required=True, help="scan_merged.py 产出的 {tag}.pkl")
    parser.add_argument("--web", nargs="*", default=[], help="哪些源算网页抓取")
    parser.add_argument("--gold", required=True, help="THUOCL 解析出的 json：{域: [[词, 频], ...]}")
    parser.add_argument("--cache", default="", help="可选：cedict.gz 所在目录")
    parser.add_argument("--min-df-web", type=int, default=WEB_MIN_DF)
    parser.add_argument("--min-count", type=int, default=MIN_COUNT)
    parser.add_argument("--min-df", type=int, default=MIN_DF)
    parser.add_argument("--json", default="", help="把结果写成 json")
    args = parser.parse_args()

    tag = os.path.splitext(os.path.basename(args.stats))[0]
    web = tag in set(args.web)
    table, tokens = load_stats(args.stats)
    print(f"[load] {tag} words={len(table)} tokens={tokens/1e6:.1f}M web={web}", flush=True)

    # 按 p 排序只排入档多字词：单字不进多字档位，MAX_WORD 之外的不进。
    ranked = []
    for word, (count, df) in table.items():
        if not eligible(word):
            continue
        if count < args.min_count:
            continue
        if not support(df, count, web, args.min_df_web, args.min_df):
            continue
        ranked.append((count / tokens, word))
    ranked.sort(reverse=True)
    rank = {w: i for i, (_, w) in enumerate(ranked)}
    print(f"[rank] supported multi-char words={len(ranked)}", flush=True)

    common = load_cedict(os.path.join(args.cache, "cedict-gz.bin")) if args.cache else set()
    if common:
        print(f"[load] cedict={len(common)}", flush=True)

    with open(args.gold, encoding="utf-8") as f:
        gold = json.load(f)

    report = {}
    for domain, rows in gold.items():
        words = [w for w, _ in rows if eligible(w)]
        if not words:
            continue
        hit = [w for w in words if w in rank]
        # 名次分位：入档词里的相对位置，1.0 是最常见。
        pct = [1 - rank[w] / len(ranked) for w in hit]
        row = {
            "words": len(words),
            "supported": len(hit),
            "support_rate": len(hit) / len(words),
            "median_pct": sorted(pct)[len(pct) // 2] if pct else 0.0,
            "p25_pct": sorted(pct)[len(pct) // 4] if pct else 0.0,
        }
        if common:
            in_common = [w for w in words if w in common]
            row["in_cedict"] = len(in_common)
            row["cedict_rate"] = len(in_common) / len(words)
        report[domain] = row

    order = sorted(report, key=lambda d: -report[d]["support_rate"])
    header = f"{'domain':14s} {'words':>6s} {'hit':>6s} {'rate':>7s} {'med%':>6s} {'p25%':>6s}"
    if common:
        header += f" {'cedict':>7s}"
    print(header)
    for d in order:
        r = report[d]
        line = (f"{d:14s} {r['words']:6d} {r['supported']:6d} {r['support_rate']:7.1%} "
                f"{r['median_pct']:6.1%} {r['p25_pct']:6.1%}")
        if common:
            line += f" {r['cedict_rate']:7.1%}"
        print(line)

    # 未覆盖的样例，按 THUOCL 自己的频次降序：高频却没进档的才说明问题。
    print("\n[miss] 按 THUOCL 频次排前 8 的未入档词：")
    for d in order:
        misses = [w for w, _ in sorted(gold[d], key=lambda r: -r[1])
                  if eligible(w) and w not in rank][:8]
        print(f"  {d:14s} {' '.join(misses)}")

    if args.json:
        with open(args.json, "w", encoding="utf-8") as f:
            json.dump(report, f, ensure_ascii=False, indent=1)
        print(f"[done] {args.json}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
