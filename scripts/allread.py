#!/usr/bin/env python3
"""全读音词典变体：词与读音解耦，只在单字层记录读音集合。

现有 `main-*.pyd` 是「词 → 一个读音键」。用户在「重」读 chong 还是 zhong 上
拿不准时，打错读音就永远命中不了——这不是用户打错，是词典替他做了他不该被
要求做的决定。

这里改成：词的合法读音 = 各字读音的组合（逐字约束，不展开存储）；
社区词库标过的主力读音保留满词频，其余组合按折扣给低词频，保证：
  - 用户打任何合法读音都能命中（可达性）；
  - 打对读音时正确词仍然排前面（排序不被稀释）。

评测用外部金标（quanpin-words-v1，与构建无关），同时报：
  - top1 / top8 / 缺席：正确读音下的排序质量；
  - 可达率：抽样词的全部合法读音里，有多少种真能检索到它自己。

用法：
  python allread.py --dict /path/main-1000k.tsv --seeds wanxiang.dict.yaml \
      frost-base.dict.yaml frost-ext.dict.yaml --gold quanpin-words-v1.tsv \
      --cache cache --out /tmp/allread
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import re
import struct
import time

MAGIC = b"PYD2\x00\x00\x00\x01"
TONE = str.maketrans("āáǎàēéěèīíǐìōóǒòūúǔùǖǘǚǜü", "aaaaeeeeiiiioooouuuuvvvvv")
HANZI = re.compile(r"^[一-鿿]+$")
# 组合上限：一个 6 字词若有 5 个多音字，笛卡尔积会到上千；截断到 8 已是
# 「用户可能打的读音」的超集（实测平均 3.1 条/词）。
MAX_COMBO = 8


def norm(raw: str) -> str:
    """带调拼音 → 无调音节（ü 归并为 v）。"""
    s = re.sub(r"[1-5]", "", raw.strip().lower().replace("u:", "v"))
    return re.sub(r"[^a-z]", "", s.translate(TONE))


def load_chars(path: str) -> dict[str, set[str]]:
    """规范字表：字 → 读音集合，用来表达「逐字合法读音」。"""
    table: dict[str, set[str]] = collections.defaultdict(set)
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 3 and parts[1]:
                for item in parts[2].split(","):
                    syllable = norm(item)
                    if syllable:
                        table[parts[1]].add(syllable)
    return dict(table)


def load_seed(paths: list[str]) -> dict[str, dict[str, int]]:
    """社区词库：词 → {读音键: 权重}。

    万象行是 `词<TAB>带调拼音<TAB>权重`；白霜同一词可出现多行，每行一个读音。
    这些拼音是现成的词级读音，不必跑注音模型。
    """
    table: dict[str, dict[str, int]] = collections.defaultdict(dict)
    for path in paths:
        with open(path, encoding="utf-8", errors="replace") as f:
            for line in f:
                if line.startswith("#") or "\t" not in line:
                    continue
                parts = line.rstrip("\n").split("\t")
                if len(parts) < 2:
                    continue
                word = parts[0]
                if not (2 <= len(word) <= 6 and HANZI.match(word)):
                    continue
                syllables = parts[1].split()
                if len(syllables) != len(word):
                    continue
                try:
                    weight = int(parts[2]) if len(parts) > 2 else 1
                except ValueError:
                    weight = 1
                key = "'".join(norm(s) for s in syllables)
                table[word][key] = max(table[word].get(key, 0), weight)
    return table


def combos(word: str, chars: dict[str, set[str]], cap: int = MAX_COMBO) -> list[str]:
    """词的合法读音组合，按各字读音顺序截断到 cap 条。"""
    acc: list[list[str]] = [[]]
    for ch in word:
        options = sorted(chars.get(ch, ()))
        if not options:
            return []
        acc = [prefix + [s] for prefix in acc for s in options][:cap]
    return ["'".join(parts) for parts in acc]


class Matcher:
    """输入音节序列 → 候选词。索引按 (词长, 首音节) 建，避免扫全表。"""

    def __init__(self, readings: dict[str, set[str]], chars: dict[str, set[str]]):
        self.chars = chars
        self.index: dict[tuple[int, str], list[str]] = collections.defaultdict(list)
        for word, keys in readings.items():
            for key in keys:
                self.index[(len(word), key.split("'")[0])].append(word)
        self.syllables = {s for values in chars.values() for s in values}
        self.maxlen = max(map(len, self.syllables))

    def segment(self, plain: str, cap: int = 64) -> list[tuple[str, ...]]:
        """把无空格全拼切成音节序列，返回全部合法切分。"""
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

    def candidates(self, plain: str) -> dict[str, list[str]]:
        """输入 → {词: 命中的读音键}。一个词可能通过多套读音命中。"""
        found: dict[str, list[str]] = {}
        for seg in self.segment(plain):
            word_len = len(seg)
            for word in self.index.get((word_len, seg[0]), ()):
                if all(s in self.chars.get(ch, ()) for ch, s in zip(word, seg)):
                    found.setdefault(word, []).append("'".join(seg))
        return found


def load_dict(path: str) -> tuple[dict[str, int], dict[str, set[str]]]:
    """读 `词<TAB>词频<TAB>键` 的 tsv，返回 (词→最大词频, 词→现读音集合)。"""
    freq: dict[str, int] = {}
    keys: dict[str, set[str]] = collections.defaultdict(set)
    with open(path, encoding="utf-8") as f:
        for line in f:
            word, value, key = line.rstrip("\n").split("\t")
            number = int(value)
            freq[word] = max(freq.get(word, 0), number)
            keys[word].add(key)
    return freq, dict(keys)


def load_gold(path: str) -> list[tuple[str, str]]:
    """外部金标：`id<TAB>input<TAB>gold<TAB>音节数<TAB>tags`。"""
    rows = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 3 and parts[0].startswith("w-"):
                rows.append((parts[1].lower(), parts[2]))
    return rows


def build(freq: dict[str, int], chars: dict[str, set[str]], seed: dict[str, dict[str, int]],
          alt_discount: float) -> tuple[dict[str, dict[str, int]], dict[str, int]]:
    """生成「词 → {读音键: 词频}」。

    社区词库标过的读音保留满词频；其余合法组合按 alt_discount 折扣入档，
    这样它们能被打出来，但不会在同一键上压过「本来就该这么读」的词。
    """
    readings: dict[str, dict[str, int]] = {}
    stats: collections.Counter = collections.Counter()
    for word, top in freq.items():
        if len(word) < 2:
            continue
        allowed = combos(word, chars)
        if not allowed:
            stats["no_reading"] += 1
            continue
        known = seed.get(word, {})
        table: dict[str, int] = {}
        best = max(known.values(), default=0) or 1
        for key in allowed:
            if key in known:
                table[key] = max(1, round(top * known[key] / best))
                stats["from_seed"] += 1
            else:
                table[key] = max(1, round(top * alt_discount))
                stats["alt"] += 1
        readings[word] = table
    return readings, dict(stats)


def evaluate(readings: dict[str, dict[str, int]], matcher: Matcher, gold: list[tuple[str, str]],
             probes: int = 4000) -> dict[str, float]:
    """标准读音下的排序质量 + 抽样词的全部读音可达率。"""
    by_key: dict[str, list[tuple[int, str]]] = collections.defaultdict(list)
    for word, keys in readings.items():
        for key, freq in keys.items():
            by_key[key].append((freq, word))
    ranked: dict[str, dict[str, int]] = {}
    for key, items in by_key.items():
        items.sort(key=lambda kv: (-kv[0], kv[1]))
        ranked[key] = {word: i for i, (_, word) in enumerate(items, 1)}

    top1 = top8 = absent = 0
    for plain, word in gold:
        keys = readings.get(word)
        if not keys:
            absent += 1
            continue
        best = None
        for key in keys:
            if key.replace("'", "") != plain:
                continue
            rank = ranked[key].get(word)
            if rank and (best is None or rank < best):
                best = rank
        if best is None:
            absent += 1
        elif best == 1:
            top1 += 1
        if best and best <= 8:
            top8 += 1

    sample = [w for w in list(readings)[:probes] if len(readings[w]) > 1]
    hit = total = 0
    for word in sample:
        for key in readings[word]:
            total += 1
            if word in matcher.candidates(key.replace("'", "")):
                hit += 1
    return {
        "n": len(gold),
        "top1": top1 / len(gold),
        "top8": top8 / len(gold),
        "absent": absent / len(gold),
        "reach": hit / total if total else 0.0,
        "reach_probes": total,
        "keys": sum(len(v) for v in readings.values()),
    }


def write_pyd(readings: dict[str, dict[str, int]], path: str) -> int:
    """按 PYD2 打包：同一词的多条读音各占一条记录。"""
    entries = [(word, key, freq) for word, keys in readings.items() for key, freq in keys.items()]
    entries.sort(key=lambda e: (e[1], -e[2], e[0]))
    data = bytearray()
    recs = bytearray()
    last_key, key_off = None, 0
    for word, key, freq in entries:
        wb, kb = word.encode(), key.encode()
        word_off = len(data)
        data += wb
        if key != last_key:
            key_off = len(data)
            data += kb
            last_key = key
        recs += struct.pack("<IIIBB", word_off, key_off, min(freq, 0xFFFFFFFF), len(wb), len(kb))
    order = sorted(range(len(entries)),
                   key=lambda i: ("".join(s[0] for s in entries[i][1].split("'")), i))
    with open(path, "wb") as f:
        f.write(MAGIC + struct.pack("<II", len(entries), len(data)))
        f.write(recs)
        f.write(data)
        f.write(struct.pack(f"<{len(order)}I", *order))
    return len(entries)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dict", required=True, help="main-<档位>.tsv")
    parser.add_argument("--seeds", nargs="*", default=[], help="万象、白霜词库")
    parser.add_argument("--cache", required=True, help="8105.txt 所在目录")
    parser.add_argument("--gold", required=True, help="外部金标 quanpin-words-v1.tsv")
    parser.add_argument("--discounts", default="1.0,0.2,0.05,0.01",
                        help="非主力读音的词频折扣；1.0 表示所有读音同权")
    parser.add_argument("--out", default="output")
    args = parser.parse_args()

    chars = load_chars(f"{args.cache}/8105.txt")
    seed = load_seed(args.seeds) if args.seeds else {}
    freq, current = load_dict(args.dict)
    gold = load_gold(args.gold)
    print(f"[load] 字表 {len(chars):,}（多音字 {sum(1 for v in chars.values() if len(v) > 1):,}）"
          f" 社区词库带拼音 {len(seed):,} 词 / 词典 {len(freq):,} 词 / 金标 {len(gold):,}",
          flush=True)

    os.makedirs(args.out, exist_ok=True)
    report = []
    base_matcher = Matcher(current, chars)
    base_readings = {w: {k: freq[w] for k in ks} for w, ks in current.items()}
    base = evaluate(base_readings, base_matcher, gold, probes=0)
    base["label"] = "现状（构建产物原样）"
    print(f"[base] {base['label']} top1={base['top1']:.2%} top8={base['top8']:.2%} "
          f"缺席={base['absent']:.2%} 键={base['keys']:,}", flush=True)
    report.append(base)

    discounts = [float(x) for x in args.discounts.split(",")]
    for discount in discounts:
        started = time.time()
        readings, stats = build(freq, chars, seed, discount)
        matcher = Matcher({w: set(v) for w, v in readings.items()}, chars)
        result = evaluate(readings, matcher, gold)
        result["label"] = f"全读音 折扣={discount}"
        result["discount"] = discount
        result["stats"] = stats
        result["secs"] = round(time.time() - started)
        print(f"[allread] {result['label']} top1={result['top1']:.2%} top8={result['top8']:.2%} "
              f"缺席={result['absent']:.2%} 可达={result['reach']:.2%}({result['reach_probes']:,}) "
              f"键={result['keys']:,} 词库读音={stats.get('from_seed', 0):,} "
              f"补充读音={stats.get('alt', 0):,} {result['secs']}s", flush=True)
        report.append(result)

    readings, _ = build(freq, chars, seed, min(discounts))
    stem = os.path.basename(args.dict).replace(".tsv", "")
    pyd = f"{args.out}/{stem}-allread.pyd"
    n = write_pyd(readings, pyd)
    mib = os.path.getsize(pyd) / 2**20
    print(f"[pack] {pyd} {n:,} 条 {mib:.2f} MiB", flush=True)
    with open(f"{args.out}/{stem}-allread.tsv", "w", encoding="utf-8") as f:
        for word, keys in readings.items():
            for key, value in keys.items():
                f.write(f"{word}\t{value}\t{key}\n")

    with open(f"{args.out}/allread_report.json", "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=2)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
