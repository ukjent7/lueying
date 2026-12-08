#!/usr/bin/env python3
"""决策模型视角的词典契约：召回是第一位的，排序不是。

决策模型自己算 P(正确 | 上文, 按键)，会覆盖词频序，所以「正确词在词频序第几名」
在决策模型上不再成立。词典只剩三件硬事：

  召回   正确词有没有进入该按键的候选集；没进来的词，任何模型都看不见；
  规模   模型按条打分，候选集越大延迟越高；
  存储   .pyd 字节数（mmap 后即驻留内存）。

四种检索口径（都不需要往词典里多存读音）：
  key     按键等于词典给该词的一条读音（今天的引擎，再叠拼合路径）；
  fuzzy   同上，允许 zh/z、ch/c、sh/s、n/l、r/l、f/h 这类模糊音（引擎信道已有）；
  char    不比读音，只要求每个字按自己的合法读音集合拼出按键（逐字约束）；
  char+   逐字约束 + 模糊音 + 任意位置缩写。
"""

from __future__ import annotations

import argparse
import collections
import os
import random
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import allread
import allread_headroom as head

HANZI = allread.HANZI
INITIALS = ("zh", "ch", "sh")
FUZZY = [
    {"zh", "z"}, {"ch", "c"}, {"sh", "s"}, {"n", "l"}, {"r", "l"}, {"f", "h"},
]


def fuzzy_forms(syllable: str) -> set[str]:
    out = {syllable}
    for group in FUZZY:
        for member in group:
            if syllable.startswith(member):
                rest = syllable[len(member):]
                for other in group:
                    if other != member:
                        out.add(other + rest)
    return out


def spellings(options: set[str], fuzzy: bool, abbrev: bool) -> set[str]:
    out: set[str] = set()
    for s in options:
        for form in (fuzzy_forms(s) if fuzzy else {s}):
            out.add(form)
            out.add(form[0])
            if abbrev:
                for initial in INITIALS:
                    if form.startswith(initial):
                        out.add(initial)
                        break
    return out


def consumes(plain: str, options: list[set[str]], cap: int = 100000) -> bool:
    """按键是否逐字消费完，落到这组逐字可选拼写上。"""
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


def readings_ok(plain: str, word: str, readings: dict[str, dict[str, int]],
                chars: dict[str, set[str]], fuzzy: bool) -> bool:
    for key in readings.get(word, ()):
        if key.replace("'", "") == plain:
            return True
        if fuzzy and consumes(plain, [spellings({s}, True, False) for s in key.split("'")]):
            return True
    return False


def chars_ok(plain: str, word: str, chars: dict[str, set[str]], fuzzy: bool,
             abbrev: bool) -> bool:
    options = [spellings(chars.get(ch, set()), fuzzy, abbrev) for ch in word]
    if any(not o for o in options):
        return False
    return consumes(plain, options)


def per_char_pool(key: str, readings: dict[str, dict[str, int]], chars: dict[str, set[str]],
                  by_len: dict[int, list[str]], cap: int = 500) -> int:
    """按键在逐字约束下的候选数（只用来估规模，封顶 cap）。"""
    plain = key.replace("'", "")
    count = 0
    for length, words in by_len.items():
        if count >= cap:
            break
        for word in words:
            if chars_ok(plain, word, chars, False, False):
                count += 1
                if count >= cap:
                    break
    return count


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
    parser.add_argument("--gold", required=True)
    parser.add_argument("--user", required=True)
    parser.add_argument("--pool-keys", type=int, default=80)
    parser.add_argument("--out", default="output")
    args = parser.parse_args()

    chars = allread.load_chars(f"{args.cache}/8105.txt")
    entries = head.load_entries(args.dict)
    readings = {w: dict(r) for w, r in entries.items() if len(w) >= 2}
    gold = allread.load_gold(args.gold)

    full = [(p, w) for p, w in gold if chars_ok(p.replace("'", ""), w, chars, False, False)]
    print(f"[金标] {len(gold):,} 行，逐字约束下按键能拼出的 {len(full):,}，"
          f"其余 {len(gold) - len(full):,} 是金标 input 截断或词不在字表", flush=True)

    user_rows = [(k, w) for k, w in load_selections(args.user)
                 if len(w) > 1 and HANZI.match(w)]
    print(f"[真实选词] 汉字多字词 {len(user_rows)} 条", flush=True)

    regimes = (
        ("key     键=词典读音", "key"),
        ("fuzzy   + 模糊音", "fuzzy"),
        ("char    逐字约束", "char"),
        ("char+   逐字+模糊+缩写", "char+"),
    )
    report = {}
    for name, data in (("金标完整", full), ("真实选词", user_rows)):
        print(f"\n=== {name} ({len(data)} 条) ===", flush=True)
        for label, kind in regimes:
            hit = 0
            for plain, word in data:
                plain = plain.replace("'", "")
                if kind == "key":
                    ok = any(k.replace("'", "") == plain for k in readings.get(word, ()))
                elif kind == "fuzzy":
                    ok = readings_ok(plain, word, readings, chars, True)
                elif kind == "char":
                    ok = chars_ok(plain, word, chars, False, False)
                else:
                    ok = chars_ok(plain, word, chars, True, True)
                hit += ok
            print(f"  {label:24s} {hit:5d}/{len(data)} = {hit / len(data):6.1%}", flush=True)
            report[f"{name}/{kind}"] = hit / len(data)

    keys = sorted({k for row in readings.values() for k in row})
    random.seed(7)
    sampled = random.sample(keys, min(args.pool_keys, len(keys)))
    by_len: dict[int, list[str]] = collections.defaultdict(list)
    for word in readings:
        by_len[len(word)].append(word)
    sizes = []
    for key in sampled:
        exact_pool = sum(1 for w in readings if key in readings[w])
        sizes.append((exact_pool, per_char_pool(key, readings, chars, by_len)))
    exact = sorted(a for a, _ in sizes)
    wide = sorted(b for _, b in sizes)
    n = len(sizes)
    print(f"\n[词典键抽样 {n}] 候选集大小")
    print(f"  精确键     p50={exact[n // 2]} p90={exact[int(n * 0.9)]} 最大={exact[-1]}")
    print(f"  逐字约束   p50={wide[n // 2]} p90={wide[int(n * 0.9)]} 最大={wide[-1]}")

    import json
    os.makedirs(args.out, exist_ok=True)
    with open(f"{args.out}/contract.json", "w", encoding="utf-8") as f:
        json.dump({"recall": report, "pool_exact": exact, "pool_char": wide},
                  f, ensure_ascii=False, indent=2)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
