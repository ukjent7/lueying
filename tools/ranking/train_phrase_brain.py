#!/usr/bin/env python3
"""Build the compact PGR1 causal phrase brain.

The input is ordinary authorised JSONL with ``doc_id`` and ``text`` fields.
The script intentionally trains on text, never on evaluator targets or Rust
candidate labels.  A dev file is optional only to exclude its document IDs;
hold documents are always excluded by the same sha256 rule used by the final
evaluation.

Example::

  python3 tools/ranking/train_phrase_brain.py \
      --train-jsonl /data/workspace/corpus/train.jsonl \
      --dev-jsonl /data/workspace/corpus/train_clean/dev_calib.jsonl \
      --out phrase.pgr --max-order 8 --min-count 2 --weight 0.50

PGR1 is a deterministic finite-state back-off character model.  Runtime uses
score(context, char) - score(unigram, char), so it supplies contextual lift
without a per-character length bonus.  Rust's parser is the final authority
for the binary contract; this writer mirrors it byte-for-byte.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import json
import math
import resource
import struct
import sys
import time
from pathlib import Path

HAN = lambda c: "\u3400" <= c <= "\u9fff"
HEADER = 32
NODE = 12
EDGE = 12


_T0 = time.monotonic()


def progress(stage: str, **fields: object) -> None:
    # Progress goes to stderr only; it never influences the written model.
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss // 1024
    print(json.dumps({"stage": stage, "t": round(time.monotonic() - _T0, 1),
                      "maxrss_mib": rss, **fields}, ensure_ascii=False),
          file=sys.stderr, flush=True)


def hold(doc_id: str) -> bool:
    return int(hashlib.sha256(doc_id.encode()).hexdigest(), 16) % 5 == 0


def logq(value: float) -> int:
    # The Rust brain uses 1/256 nat and accepts ordinary i32 scores.
    return int(round(256.0 * math.log(max(value, 1e-12))))


def read_runs(path: Path, excluded: set[str], max_chars: int) -> list[str]:
    runs: list[str] = []
    chars = 0
    with path.open(encoding="utf-8") as source:
        for line in source:
            row = json.loads(line)
            doc_id = str(row["doc_id"])
            if doc_id in excluded or hold(doc_id):
                continue
            text = str(row.get("text", ""))
            run: list[str] = []
            for c in text:
                if HAN(c):
                    run.append(c)
                elif run:
                    s = "".join(run)
                    runs.append(s)
                    chars += len(s)
                    run.clear()
                    if max_chars and chars >= max_chars:
                        return runs
            if run:
                s = "".join(run)
                runs.append(s)
                chars += len(s)
                if max_chars and chars >= max_chars:
                    return runs
    return runs


def context_totals(runs: list[str], max_order: int, min_count: int,
                   keep: int) -> list[dict[str, int]]:
    """Exact totals for every context that can enter the ranked top ``keep``.

    A context's total is the number of times it is followed by another Han
    character in the same run.  Extending a context on either side can only
    lower that total, so contexts are counted level by level (Apriori): a
    length-L string is counted only if both its length-(L-1) prefix and suffix
    survived.  ``floor`` is the ``keep``-th largest exact total seen so far,
    which can never exceed the final ``keep``-th largest total, so no context
    that the ranking could select is ever dropped.  Peak memory is bounded by
    the surviving candidates of one level instead of all distinct n-grams.
    """
    levels: list[dict[str, int]] = [{}]
    floor = min_count if keep > 0 else float("inf")
    for size in range(1, max_order):
        prev = levels[size - 1]
        if size > 1 and not prev:
            levels.append({})
            continue
        found: dict[str, int] = {}
        get = found.get
        for run in runs:
            n = len(run) - size
            if n <= 0:
                continue
            if size == 1:
                for j in range(n):
                    g = run[j]
                    found[g] = get(g, 0) + 1
                continue
            m = size - 1
            ok = [run[j:j + m] in prev for j in range(n + 1)]
            for j in range(n):
                if ok[j] and ok[j + 1]:
                    g = run[j:j + size]
                    found[g] = get(g, 0) + 1
        levels.append({g: v for g, v in found.items() if v >= floor})
        candidates = len(found)
        del found
        values = [v for level in levels for v in level.values()]
        if keep > 0 and len(values) >= keep:
            values.sort(reverse=True)
            floor = max(floor, values[keep - 1])
            for i, level in enumerate(levels):
                if any(v < floor for v in level.values()):
                    levels[i] = {g: v for g, v in level.items() if v >= floor}
        del values
        progress("totals", size=size, candidates=candidates, kept=len(levels[size]),
                 retained=sum(map(len, levels)), floor=floor)
    return levels


def select_contexts(levels: list[dict[str, int]], max_nodes: int) -> list[str]:
    # Every retained context's suffixes are retained too.  When the corpus
    # yields more than max_nodes contexts, the most frequent win, ties going to
    # longer then lexicographically larger contexts.
    ranked = sorted(
        (ctx for level in levels for ctx in level),
        key=lambda ctx: (levels[len(ctx)][ctx], len(ctx), ctx),
        reverse=True,
    )[: max_nodes - 1]
    contexts = {""}
    for ctx in ranked:
        contexts.update(ctx[n:] for n in range(len(ctx) + 1))
    if len(contexts) > max_nodes:
        contexts = {""} | set(sorted(contexts - {""}, key=lambda x: (len(x), x))[:max_nodes - 1])
    return sorted(contexts, key=lambda x: (len(x), x))


def next_counts(runs: list[str], size: int, wanted: set[str]) -> dict[str, dict[str, int]]:
    """Next-character counts for the wanted length-``size`` contexts.

    Runs are scanned in corpus order, so each context's tokens keep their
    first-occurrence order; Counter.most_common breaks count ties by it.
    """
    table: dict[str, dict[str, int]] = {}
    intern: dict[str, str] = {}
    for run in runs:
        for i in range(size, len(run)):
            ctx = run[i - size:i]
            if ctx not in wanted:
                continue
            row = table.get(ctx)
            if row is None:
                row = table[ctx] = {}
            token = run[i]
            value = row.get(token)
            if value is None:
                row[intern.setdefault(token, token)] = 1
            else:
                row[token] = value + 1
    return table


def build(runs: list[str], max_order: int, min_count: int, branch: int,
          max_nodes: int, weight: float) -> bytes:
    # A node is a context of at most max_order - 1 characters.  Contexts are
    # exact strings, so there is no hash collision in the offline construction.
    levels = context_totals(runs, max_order, min_count, max_nodes - 1)
    ordered = select_contexts(levels, max_nodes)
    del levels
    progress("selected", nodes=len(ordered))
    index = {ctx: i for i, ctx in enumerate(ordered)}

    # Failure is the longest proper suffix that is itself a retained context.
    nodes = bytearray(NODE * len(ordered))
    edges = bytearray()
    edge_count = 0
    start = 0
    while start < len(ordered):
        size = len(ordered[start])
        stop = start
        while stop < len(ordered) and len(ordered[stop]) == size:
            stop += 1
        wanted = set(ordered[start:stop])
        table = next_counts(runs, size, wanted)
        del wanted
        for i in range(start, stop):
            ctx = ordered[i]
            fail = 0
            for n in range(1, len(ctx)):
                if ctx[n:] in index:
                    fail = index[ctx[n:]]
                    break
            nexts = collections.Counter(table.pop(ctx, {}))
            if ctx:
                nexts = collections.Counter({k: v for k, v in nexts.items() if v >= min_count})
                selected = nexts.most_common(branch)
            else:
                selected = nexts.most_common()
            total = sum(nexts.values())
            # Add-one smoothing keeps a finite root score for all emitted chars;
            # absent tokens use the shared unknown floor in the header.
            denom = total + max(1, len(nexts))
            row = []
            for token, count in selected:
                extended = ctx + token
                target = 0
                for n in range(len(extended)):
                    if extended[n:] in index:
                        target = index[extended[n:]]
                        break
                prob = (count + 1) / denom
                row.append((ord(token), target, logq(prob)))
            row.sort()
            struct.pack_into("<III", nodes, NODE * i, edge_count, len(row), fail)
            for token, target, score in row:
                edges += struct.pack("<HHIi", token, 0, target, score)
            edge_count += len(row)
        del table
        progress("rows", size=size, nodes=stop, edges=edge_count)
        start = stop

    weight_q = max(1, min(1024, round(weight * 256)))
    unknown = logq(1e-12)
    header = bytearray(HEADER)
    header[:4] = b"PGR1"
    struct.pack_into("<HBBIIii", header, 4, 1, max_order, 0, len(ordered), edge_count, weight_q, unknown)
    return bytes(header + nodes + edges)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--train-jsonl", type=Path, required=True)
    ap.add_argument("--dev-jsonl", type=Path)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--max-order", type=int, default=8, choices=range(1, 9))
    ap.add_argument("--min-count", type=int, default=2, choices=range(1, 1000))
    ap.add_argument("--branch", type=int, default=128, choices=range(1, 65536))
    ap.add_argument("--max-nodes", type=int, default=500_000, choices=range(1, 1_000_001))
    ap.add_argument("--weight", type=float, default=0.5)
    ap.add_argument("--max-chars", type=int, default=0)
    a = ap.parse_args()
    if not 0 < a.weight <= 4:
        ap.error("--weight must be in (0, 4]")
    excluded: set[str] = set()
    if a.dev_jsonl:
        with a.dev_jsonl.open(encoding="utf-8") as f:
            excluded = {str(json.loads(line)["doc_id"]) for line in f}
    runs = read_runs(a.train_jsonl, excluded, a.max_chars)
    progress("read", runs=len(runs), chars=sum(map(len, runs)), excluded_dev=len(excluded))
    data = build(runs, a.max_order, a.min_count, a.branch, a.max_nodes, a.weight)
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.out.write_bytes(data)
    nodes = struct.unpack_from("<I", data, 8)[0]
    edges = struct.unpack_from("<I", data, 12)[0]
    print(json.dumps({"runs": len(runs), "chars": sum(map(len, runs)),
                      "nodes": nodes, "edges": edges, "bytes": len(data),
                      "weight": a.weight}, ensure_ascii=False))


if __name__ == "__main__":
    main()
