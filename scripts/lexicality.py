#!/usr/bin/env python3
"""把「这个词凭什么算词」写成可审计的表：lexicality.tsv。

现代词典的定义（DICT_MODERN_DEFINITION.md D4）要求成词性是独立断言，不由词频推出。
这里把每条候选的独立证据摊开：

- 整词证据：分词器把它作为一个词切出的次数与文档频次（grams[0]）
- 边界证据：它被切成两/三段后相邻拼接出现的次数（grams[1]/[2]），只对词表内词有意义
- 词表证据：CC-CEDICT、短语表、万象、白霜
- 字符集：是否全部落在 8105 规范字表内

判定只有三种：verified / provisional / rejected。判据是通用的，不针对任何具体词：

- verified：有整词观测，且至少一条独立成词证据（CEDICT、两家社区词库共有、或跨来源）
- provisional：有整词观测但证据弱；或只有边界/词表证据
- rejected：既没有整词观测，也没有边界+词表证据（纯边界碎片、字符集外）

用法（按源统计）：
  python lexicality.py --stats ../stats/ultra.pkl ../stats/zhihu.pkl ... \
      --cache /path/cache --seeds ../wordlists/wanxiang.dict.yaml ... \
      --out ../stats/lexicality.tsv
"""

from __future__ import annotations

import argparse
import collections
import os
import pickle
import sys

from build import load_8105, load_cedict, load_phrases, load_seeds

HANZI = __import__("re").compile(r"^[一-鿿]+$")
MIN_COUNT = 3
MIN_DF = 2
MIN_BOUNDARY = 3
# 虚词字表与 scan2.py 的分析表一致。它只用于给「首尾是虚词的组合串」降级，
# 不删除任何词：`也是`/`我们的` 仍可由部件拼出，只是不应记为 verified。
FUNCTION_CHARS = set("的了着过是在有个么就都也很不没我你他她它们这那哪什怎吗呢吧啊呀哦嗯"
                     "和与把被给对从到说要做会能可以还又才再之其所以为于而且或但如若因")


def load_source(path: str) -> tuple[list[dict], int, str]:
    with open(path, "rb") as f:
        stats = pickle.load(f)
    tag = os.path.splitext(os.path.basename(path))[0]
    return stats["grams"], stats["tokens"], tag


def main() -> int:
    parser = argparse.ArgumentParser(description="生成成词性断言表")
    parser.add_argument("--stats", nargs="+", required=True, help="按源统计 pkl（文件名即源标签）")
    parser.add_argument("--cache", required=True, help="cedict.gz / phrase-pinyin.txt / 8105.txt")
    parser.add_argument("--seeds", nargs="*", default=[], help="万象、白霜 Rime 词库")
    parser.add_argument("--min-count", type=int, default=MIN_COUNT)
    parser.add_argument("--min-df", type=int, default=MIN_DF)
    parser.add_argument("--min-boundary", type=int, default=MIN_BOUNDARY)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    phrases = load_phrases(f"{args.cache}/phrase-pinyin.txt")
    words: dict[str, set[str]] = collections.defaultdict(set)
    cedict = load_cedict(f"{args.cache}/cedict.gz", words)
    official = set(load_8105(f"{args.cache}/8105.txt"))
    seed_weight = load_seeds(args.seeds) if args.seeds else {}
    # 社区词库按文件名分家，和 build.py 一致：两家都收才算强证据。
    families: dict[str, set[str]] = {}
    for path in args.seeds:
        name = "wanxiang" if "wanxiang" in os.path.basename(path).lower() else "frost"
        families.setdefault(name, set()).update(load_seeds([path]))
    agreed = set.intersection(*families.values()) if len(families) > 1 else set()
    known = set(cedict) | set(phrases) | set(seed_weight)
    print(f"[load] cedict={len(cedict):,} phrases={len(phrases):,} "
          f"seeds={len(seed_weight):,} agreed={len(agreed):,} known={len(known):,}",
          flush=True)

    counts: dict[str, int] = collections.Counter()
    dfs: dict[str, int] = collections.Counter()
    boundaries: dict[str, int] = collections.Counter()
    per_source: dict[str, collections.Counter] = {}
    tags = []
    for path in args.stats:
        grams, _tokens, tag = load_source(path)
        tags.append(tag)
        c = per_source.setdefault(tag, collections.Counter())
        for word, packed in grams[0].items():
            count, df = packed >> 32, packed & 0xFFFFFFFF
            if len(word) < 2 or len(word) > 6 or not HANZI.match(word):
                continue
            counts[word] += count
            dfs[word] += df
            c[word] += count
        # 边界表只对词表内词累计；scan2 的按源 pkl 也只写这些词。
        for table in grams[1:3]:
            for word, packed in table.items():
                if word in known:
                    boundaries[word] += packed >> 32

    rows = []
    universe = set(counts) | known
    for word in universe:
        if len(word) < 2 or len(word) > 6 or not HANZI.match(word):
            continue
        count, df, boundary = counts[word], dfs[word], boundaries[word]
        sources = [tag for tag in tags if per_source[tag].get(word)]
        top = max(sources, key=lambda t: per_source[t][word]) if sources else ""
        is_cedict = word in cedict
        is_phrase = word in phrases
        is_agreed = word in agreed
        is_single = word in seed_weight and word not in agreed
        charset = all(ch in official for ch in word)
        # 首尾虚词的组合串（我也/你的/都是/也是）可以由部件直接拼出；
        # 即使两家词库都收，也不把它记成 verified，只记 provisional。
        function_edge = word[0] in FUNCTION_CHARS or word[-1] in FUNCTION_CHARS
        standalone = count >= args.min_count and df >= args.min_df
        boundary_ok = boundary >= args.min_boundary
        lexical = is_cedict or is_phrase or is_agreed or is_single

        if not charset:
            verdict, reason = "rejected", "charset"
        elif standalone and is_cedict:
            verdict, reason = "verified", "standalone+cedict"
        elif standalone and is_agreed and not function_edge:
            verdict, reason = "verified", "standalone+agreed"
        elif standalone and len(sources) >= 2 and not function_edge:
            verdict, reason = "verified", "standalone+cross-source"
        elif standalone and function_edge:
            verdict, reason = "provisional", "standalone+function-edge"
        elif standalone and lexical:
            verdict, reason = "provisional", "standalone+lexicon"
        elif standalone:
            verdict, reason = "provisional", "standalone-only"
        elif boundary_ok and (is_cedict or (is_agreed and not function_edge)):
            verdict, reason = "provisional", "boundary+strong"
        elif boundary_ok and function_edge:
            verdict, reason = "provisional", "boundary+function-edge"
        elif boundary_ok and lexical:
            verdict, reason = "provisional", "boundary+lexicon"
        elif lexical:
            verdict, reason = "provisional", "lexicon-only"
        else:
            verdict, reason = "rejected", "no-standalone"
        rows.append((word, verdict, reason, count, df, boundary, len(sources), top,
                     int(is_cedict), int(is_phrase), int(is_agreed), int(is_single),
                     int(charset), int(function_edge),
                     [per_source[t].get(word, 0) for t in tags]))

    rows.sort(key=lambda r: (-r[3], -r[4], r[0]))
    with open(args.out, "w", encoding="utf-8") as f:
        f.write("word\tverdict\treason\tcount\tdf\tboundary\tsources\ttop_source\t"
                "cedict\tphrases\tseed_agreed\tseed_single\tcharset\tfunction_edge\t"
                + "\t".join(f"c_{t}" for t in tags) + "\n")
        for r in rows:
            f.write("\t".join(map(str, r[:-1])) + "\t" + "\t".join(map(str, r[-1])) + "\n")
    summary = collections.Counter(r[1] for r in rows)
    print(f"[done] {args.out} rows={len(rows)} {dict(summary)}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
