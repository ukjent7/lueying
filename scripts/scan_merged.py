#!/usr/bin/env python3
"""扫描共用语料：一份合并语料，每个来源标签各出一份统计。

语料由 merge.py 产出，每条带 `s` 标签。这里按标签分流到各自的工作队列，
每个标签一份 `{out}/{tag}.pkl`，build.py 直接照旧吃这几份。

与原先 `--source ultra` 一次扫一个远端源相比，这里只读一遍本地文件，来源
增减都不改扫描逻辑：配额变了重新跑 merge.py 即可。

用法：python3 scan.py --corpus ../corpus/merged --out ../stats --max-chars 400000000
"""

from __future__ import annotations

import argparse
import collections
import gzip
import heapq
import json
import multiprocessing as mp
import os
import pickle
import queue as queues
import re
import sys
import time
import traceback
import zlib

ONE = 1 << 32
LIMIT = 4_500_000
BATCH = 64
MAX_WORD = 6
STALL = 1800
HANZI_RUN = re.compile(r"[一-鿿]+")
TRAD = re.compile("[這們個為來時國會對於說過還學發經應樣開從點當間現長見關與頭將實體問話給後裡讓]")


def lossy(table: dict, floor: int) -> tuple[dict, int]:
    if len(table) <= LIMIT:
        return table, floor
    while True:
        floor += 1
        kept = {k: v for k, v in table.items() if (v >> 32) >= floor}
        if len(kept) <= LIMIT // 2:
            return kept, floor


def worker(jobs, results) -> None:
    import jieba
    from zhconv import convert

    jieba.initialize()
    tables: dict[str, list] = collections.defaultdict(lambda: [{}, {}, {}])
    floors: dict[str, list] = collections.defaultdict(lambda: [1, 1, 1])
    counts: dict[str, list] = collections.defaultdict(lambda: [0, 0, 0])  # docs, chars, tokens
    # 字符级 n 元计数，只到 3 元：2 字词的 PMI 只需要字二元，3 字词需要字三元。
    # 4 字以上词的字符四元表在 4 亿字规模下无法常驻内存，这些词不做 PMI 过滤。
    chargrams: dict[str, list] = collections.defaultdict(lambda: [{}, {}, {}])
    char_floors: dict[str, list] = collections.defaultdict(lambda: [1, 1, 1])
    while (job := jobs.get()) is not None:
        tag, batch = job
        for text in batch:
            if TRAD.search(text):
                text = convert(text, "zh-hans")
            seen = [set(), set(), set()]
            cseen = [set(), set(), set()]
            for run in HANZI_RUN.findall(text):
                seq = jieba.lcut(run, HMM=True)
                counts[tag][0] += 1
                counts[tag][1] += len(run)
                counts[tag][2] += len(seq)
                for i in range(len(run)):
                    for n in (1, 2, 3):
                        gram = run[i:i + n]
                        if len(gram) < n:
                            continue
                        table = chargrams[tag][n - 1]
                        if gram in cseen[n - 1]:
                            table[gram] += ONE
                        else:
                            cseen[n - 1].add(gram)
                            table[gram] = table.get(gram, 0) + ONE + 1
                for i, word in enumerate(seq):
                    # 只统计真的跨词边界：末尾 token 没有下一个词时，grams[1]/[2]
                    # 会退化成 word 本身，把同一个 token 重复计三次。
                    bigram = word + seq[i + 1] if i + 1 < len(seq) else ""
                    trigram = bigram + seq[i + 2] if i + 2 < len(seq) else ""
                    for n, gram in enumerate((word, bigram, trigram)):
                        if not gram or (n and len(gram) > MAX_WORD):
                            continue
                        table = tables[tag][n]
                        if gram in seen[n]:
                            table[gram] += ONE
                        else:
                            seen[n].add(gram)
                            table[gram] = table.get(gram, 0) + ONE + 1
        for tag in tables:
            for n in (1, 2):
                tables[tag][n], floors[tag][n] = lossy(tables[tag][n], floors[tag][n])
        # 字二元/三元只保留出现 2 次以上的键，否则长尾把内存吃光而 PMI 用不到。
        for tag in chargrams:
            for n in (0, 1, 2):
                chargrams[tag][n], char_floors[tag][n] = lossy(chargrams[tag][n], char_floors[tag][n])
    results.put({tag: {"grams": tables[tag], "chargrams": chargrams[tag],
                       "docs": counts[tag][0], "chars": counts[tag][1],
                       "tokens": counts[tag][2]}
                 for tag in tables})


def merge_parts(parts: list[dict]) -> dict:
    total: dict[str, dict] = {}
    for part in parts:
        for tag, body in part.items():
            if tag not in total:
                total[tag] = body
                continue
            target = total[tag]
            for mine, theirs in zip(target["grams"], body["grams"]):
                for key, value in theirs.items():
                    mine[key] = mine.get(key, 0) + value
            for mine, theirs in zip(target["chargrams"], body["chargrams"]):
                for key, value in theirs.items():
                    mine[key] = mine.get(key, 0) + value
            for name in ("docs", "chars", "tokens"):
                target[name] += body[name]
    return total


def read_corpus(root: str):
    """按分片顺序读合并语料，产出 (标签, 正文)。"""
    for name in sorted(os.listdir(root)):
        if not name.startswith("part-") or not name.endswith(".jsonl.gz"):
            continue
        with gzip.open(os.path.join(root, name), "rt", encoding="utf-8") as f:
            for line in f:
                try:
                    row = json.loads(line)
                except json.JSONDecodeError:
                    continue
                text = row.get("t") or ""
                if len(text) >= 20:
                    yield row.get("s") or "unknown", text


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--corpus", required=True, help="merge.py 的输出目录")
    parser.add_argument("--out", required=True, help="统计输出目录")
    parser.add_argument("--max-chars", type=int, default=400_000_000)
    parser.add_argument("--workers", type=int, default=4)
    args = parser.parse_args()

    os.makedirs(args.out, exist_ok=True)
    started = time.time()
    jobs: mp.Queue = mp.Queue(maxsize=args.workers * 8)
    results: mp.Queue = mp.Queue()
    procs = [mp.Process(target=worker, args=(jobs, results)) for _ in range(args.workers)]
    for proc in procs:
        proc.start()

    batches: dict[str, list[str]] = collections.defaultdict(list)
    sent = docs = 0
    try:
        for tag, text in read_corpus(args.corpus):
            batches[tag].append(text)
            sent += len(text)
            docs += 1
            if len(batches[tag]) >= BATCH:
                jobs.put((tag, batches[tag]))
                batches[tag] = []
            if docs % 20000 == 0:
                print(f"[scan] docs={docs} chars={sent/1e6:.0f}M {time.time()-started:.0f}s",
                      flush=True)
            if sent >= args.max_chars:
                break
    except Exception as exc:  # noqa: BLE001 - 语料读到一半断了也要保留已统计部分
        print(f"[warn] corpus stopped: {exc}", flush=True)
    for tag in list(batches):
        if batches[tag]:
            jobs.put((tag, batches[tag]))
    for _ in procs:
        jobs.put(None)

    parts = []
    for _ in procs:
        parts.append(results.get(timeout=STALL))
    for proc in procs:
        proc.join()
        if proc.exitcode:
            print(f"[warn] worker exit {proc.exitcode}", flush=True)
    total = merge_parts(parts)
    for tag, body in total.items():
        path = os.path.join(args.out, f"{tag}.pkl")
        with open(path, "wb") as f:
            pickle.dump(body, f, protocol=pickle.HIGHEST_PROTOCOL)
        print(f"[done] {path} docs={body['docs']} chars={body['chars']/1e6:.0f}M "
              f"grams={[len(t) for t in body['grams']]}", flush=True)
    if not total:
        raise SystemExit("语料是空的，检查 merge.py 的输出")
    print(f"[wall] {time.time()-started:.0f}s", flush=True)


if __name__ == "__main__":
    sys.exit(main())
