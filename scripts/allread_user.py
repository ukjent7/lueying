#!/usr/bin/env python3
"""真实选词上，三种检索口径的召回对比。

决策模型重排候选，救不回「检索阶段就没进来」的词，所以召回是决策模型时代
词典唯一还硬性的指标。口径：

  exact    键必须等于词典给该词的一条读音（一字不差的全拼）；
  abbrev   在 exact 的读音上允许任意位置用首字母/zh-ch-sh 声母（引擎的缩写）；
  radical  不看词典读音，只要求每个字按自己的合法读音集合拼出键，同样允许缩写。

只比 exact 与 abbrev：读法放宽有没有用；只比 abbrev 与 radical：词典读音有没有用。
"""

from __future__ import annotations

import argparse
import collections
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import allread
import allread_headroom as head

HANZI = allread.HANZI
INITIALS = ("zh", "ch", "sh")


def spellings(syllables: set[str]) -> set[str]:
    out: set[str] = set()
    for s in syllables:
        out.add(s)
        out.add(s[0])
        for initial in INITIALS:
            if s.startswith(initial):
                out.add(initial)
                break
    return out


def match(key: str, options: list[set[str]], cap: int = 200000) -> bool:
    """每字一组可选拼写；键能否被逐字消费完。"""
    plain = key.replace("'", "")
    n = len(plain)
    seen: set[tuple[int, int]] = set()
    budget = [cap]

    def walk(at: int, index: int) -> bool:
        if index == len(options):
            return at == n
        if at >= n or n - at < len(options) - index:
            return False
        if (at, index) in seen:
            return False
        seen.add((at, index))
        budget[0] -= 1
        if budget[0] < 0:
            return False
        for piece in options[index]:
            if plain.startswith(piece, at) and walk(at + len(piece), index + 1):
                return True
        return False

    return walk(0, 0)


def by_reading(word: str, key: str, chars: dict[str, set[str]]) -> list[set[str]]:
    return [spellings({s}) for s in key.split("'")]


def by_char(word: str, chars: dict[str, set[str]]) -> list[set[str]]:
    return [spellings(chars.get(ch, set())) for ch in word]


def exact(key: str, word: str, readings: dict[str, dict[str, int]]) -> bool:
    return key in readings.get(word, {})


def abbrev(key: str, word: str, readings: dict[str, dict[str, int]],
           chars: dict[str, set[str]]) -> bool:
    return any(match(key, by_reading(word, k, chars)) for k in readings.get(word, {}))


def radical(key: str, word: str, chars: dict[str, set[str]]) -> bool:
    return match(key, by_char(word, chars))


def load_selections(path: str) -> list[tuple[str, str]]:
    rows = []
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 3 and parts[0] == "w":
                rows.append((parts[1], parts[2]))
    return rows


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--dict", required=True)
    parser.add_argument("--cache", required=True)
    parser.add_argument("--user", required=True)
    args = parser.parse_args()

    chars = allread.load_chars(f"{args.cache}/8105.txt")
    entries = head.load_entries(args.dict)
    readings = {w: dict(r) for w, r in entries.items() if len(w) >= 2}

    rows = [(k, w) for k, w in load_selections(args.user)
            if len(w) > 1 and HANZI.match(w)]
    print(f"[load] 真实汉字多字选词 {len(rows)} 条\n", flush=True)

    counts: collections.Counter = collections.Counter()
    gaps: list[tuple[str, str]] = []
    in_dict = 0
    for key, word in rows:
        if word in readings:
            in_dict += 1
        e = exact(key, word, readings)
        a = e or abbrev(key, word, readings, chars)
        r = a or radical(key, word, chars)
        counts["exact"] += e
        counts["abbrev"] += a
        counts["radical"] += r
        if not r:
            gaps.append((key, word))

    n = len(rows)
    print(f"词条在词典            {in_dict}/{n} = {in_dict / n:.1%}")
    for name, note in (("exact", "键=词典读音（一字不差）"),
                       ("abbrev", "+ 任意位置缩写"),
                       ("radical", "+ 任意合法读音（逐字约束）")):
        print(f"{note:26s} {counts[name]:3d}/{n} = {counts[name] / n:.1%}")
    print(f"\n三种口径都到不了 {len(gaps)} 条:", flush=True)
    for key, word in gaps:
        legal = "".join("/".join(sorted(chars.get(c, set()))) + " " for c in word)
        print(f"  {key:18s} → {word}   合法读音: {legal.strip()}")

    # 逐字约束相对词典读音，多覆盖了多少读音
    extra_words = extra_keys = 0
    for word in readings:
        have = set(readings[word])
        allowed = set(allread.combos(word, chars))
        if allowed - have:
            extra_words += 1
            extra_keys += len(allowed - have)
    print(f"\n[读音空间] 词典 {len(readings):,} 词里，逐字约束比词典多出读音的 "
          f"{extra_words:,} 词，多出 {extra_keys:,} 条读音", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
