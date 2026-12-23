"""PGR1 trainer: the bounded-memory builder must match the original writer.

``reference_build`` is the unbounded in-memory builder from commit 5cf13211,
kept verbatim (renamed) as the byte-level oracle.
"""

from __future__ import annotations

import collections
import importlib.util
import json
import random
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("train_phrase_brain", HERE / "ranking" / "train_phrase_brain.py")
tpb = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(tpb)
HEADER, NODE, EDGE, logq = tpb.HEADER, tpb.NODE, tpb.EDGE, tpb.logq


def reference_build(runs: list[str], max_order: int, min_count: int, branch: int,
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



def random_runs(seed: int, alphabet: int, runs: int, longest: int) -> list[str]:
    rng = random.Random(seed)
    chars = [chr(0x4E00 + i * 7) for i in range(alphabet)]
    weights = [1.0 / (i + 1) for i in range(alphabet)]
    out = []
    for _ in range(runs):
        out.append("".join(rng.choices(chars, weights, k=rng.randint(1, longest))))
    return out


class BoundedBuilderMatchesReference(unittest.TestCase):
    def assert_same(self, runs, **kw):
        args = (kw["max_order"], kw["min_count"], kw["branch"], kw["max_nodes"], kw["weight"])
        self.assertEqual(tpb.build(runs, *args), reference_build(runs, *args), kw)

    def test_randomised_corpora_and_limits(self):
        cases = 0
        for seed in range(6):
            runs = random_runs(seed, alphabet=6 + 5 * seed, runs=120 + 40 * seed, longest=14)
            for max_order in (1, 2, 3, 5, 8):
                for min_count in (1, 2, 3):
                    for branch in (1, 2, 128):
                        for max_nodes in (1, 2, 7, 40, 300, 500_000):
                            self.assert_same(runs, max_order=max_order, min_count=min_count,
                                             branch=branch, max_nodes=max_nodes, weight=0.5)
                            cases += 1
        self.assertGreater(cases, 1000)

    def test_degenerate_inputs(self):
        for runs in ([], ["\u4e00"], ["\u4e00\u4e00\u4e00\u4e00"], ["\u4e00\u4e01"] * 3):
            for max_nodes in (1, 3, 500_000):
                self.assert_same(runs, max_order=8, min_count=2, branch=128,
                                 max_nodes=max_nodes, weight=1.25)

    def test_header_is_pgr1(self):
        data = tpb.build(random_runs(9, 12, 200, 10), 8, 2, 128, 500, 0.5)
        self.assertEqual(data[:4], b"PGR1")
        nodes, edges = struct.unpack_from("<II", data, 8)
        self.assertEqual(len(data), HEADER + NODE * nodes + EDGE * edges)

    def test_cli_excludes_dev_and_hold_documents(self):
        def hold(doc_id):
            return tpb.hold(doc_id)
        docs = [f"d{i}" for i in range(40)]
        kept = [d for d in docs if not hold(d)]
        held = [d for d in docs if hold(d)]
        self.assertTrue(held and len(kept) > 3)
        dev = kept[:2]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            rows = []
            for i, d in enumerate(docs):
                rows.append({"doc_id": d, "text": "\u4e00\u4e01\u4e02，" + chr(0x5000 + i) * 3})
            (tmp / "train.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
            (tmp / "dev.jsonl").write_text("".join(json.dumps({"doc_id": d, "text": "x"}) + "\n" for d in dev), encoding="utf-8")
            out = tmp / "p.pgr"
            subprocess.run([sys.executable, str(HERE / "ranking" / "train_phrase_brain.py"),
                            "--train-jsonl", str(tmp / "train.jsonl"), "--dev-jsonl", str(tmp / "dev.jsonl"),
                            "--out", str(out), "--min-count", "1"], check=True, capture_output=True)
            expected_runs = tpb.read_runs(tmp / "train.jsonl", set(dev), 0)
            self.assertEqual(len(expected_runs), 2 * (len(kept) - len(dev)))
            self.assertEqual(out.read_bytes(), reference_build(expected_runs, 8, 1, 128, 500_000, 0.5))
            present = {ord(c) for r in expected_runs for c in r}
            for i, d in enumerate(docs):
                self.assertEqual(0x5000 + i in present, d in kept and d not in dev)


if __name__ == "__main__":
    unittest.main()
