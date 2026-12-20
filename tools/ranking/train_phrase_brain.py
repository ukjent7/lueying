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
import struct
from pathlib import Path

HAN = lambda c: "\u3400" <= c <= "\u9fff"
HEADER = 32
NODE = 12
EDGE = 12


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


def build(runs: list[str], max_order: int, min_count: int, branch: int,
          max_nodes: int, weight: float) -> bytes:
    # A node is a context of at most max_order - 1 characters.  Counter keys
    # are tuples, so there is no hash collision in the offline construction.
    counts: dict[tuple[str, ...], collections.Counter[str]] = collections.defaultdict(collections.Counter)
    for text in runs:
        chars = tuple(text)
        for i, token in enumerate(chars):
            lo = max(0, i - max_order + 1)
            for start in range(lo, i + 1):
                ctx = chars[start:i]
                counts[ctx][token] += 1

    root = tuple()
    contexts = {root}
    for ctx, nexts in counts.items():
        if sum(nexts.values()) < min_count and ctx:
            continue
        for n in range(len(ctx) + 1):
            contexts.add(ctx[n:])

    # Keep the most useful contexts if a broad corpus would exceed the bounded
    # runtime asset.  Every retained context's suffixes are retained too.
    if len(contexts) > max_nodes:
        ranked = sorted(
            (ctx for ctx in contexts if ctx),
            key=lambda ctx: (sum(counts.get(ctx, {}).values()), len(ctx), ctx),
            reverse=True,
        )[: max_nodes - 1]
        contexts = {root}
        for ctx in ranked:
            contexts.update(ctx[n:] for n in range(len(ctx) + 1))
        if len(contexts) > max_nodes:
            contexts = {root} | set(sorted(contexts - {root}, key=lambda x: (len(x), x))[:max_nodes - 1])

    ordered = sorted(contexts, key=lambda x: (len(x), x))
    index = {ctx: i for i, ctx in enumerate(ordered)}

    # Failure is the longest proper suffix that is itself a retained context.
    fail: list[int] = []
    for ctx in ordered:
        f = root
        for n in range(1, len(ctx)):
            suffix = ctx[n:]
            if suffix in index and len(suffix) > len(f):
                f = suffix
        fail.append(index[f])

    rows: list[list[tuple[int, int, int]]] = []
    for ctx in ordered:
        nexts = counts.get(ctx, collections.Counter())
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
            extended = ctx + (token,)
            target = root
            for n in range(len(extended)):
                suffix = extended[n:]
                if suffix in index and len(suffix) > len(target):
                    target = suffix
            prob = (count + 1) / denom
            row.append((ord(token), index[target], logq(prob)))
        rows.append(sorted(row))

    edges: list[tuple[int, int, int]] = []
    nodes: list[tuple[int, int, int]] = []
    for i, row in enumerate(rows):
        first = len(edges)
        edges.extend(row)
        nodes.append((first, len(row), fail[i]))

    weight_q = max(1, min(1024, round(weight * 256)))
    unknown = logq(1e-12)
    out = bytearray(HEADER + NODE * len(nodes) + EDGE * len(edges))
    out[:4] = b"PGR1"
    struct.pack_into("<HBBIIii", out, 4, 1, max_order, 0, len(nodes), len(edges), weight_q, unknown)
    for i, (first, count, failure) in enumerate(nodes):
        struct.pack_into("<III", out, HEADER + i * NODE, first, count, failure)
    edge_base = HEADER + NODE * len(nodes)
    for i, (token, target, score) in enumerate(edges):
        struct.pack_into("<HHIi", out, edge_base + i * EDGE, token, 0, target, score)
    return bytes(out)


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
