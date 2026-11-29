"""Candidate-only features; no gold, labels, or fitted parameters enter extraction."""

import argparse
import json
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

import numpy as np
import onnxruntime as ort

from pools import STAGES

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from train import records


def choice_groups(rows):
    groups = set()
    for row in rows:
        for stage in STAGES:
            p = row[stage]
            by_len = defaultdict(set)
            for i, words in p["slots"].items():
                by_len[len(p["base"][int(i)])].add(tuple(words))
            for words in by_len.values():
                if len(words) >= 2:
                    groups.add((row["key"], tuple(sorted(words))))
    return sorted(groups)


def language_scores(texts, binary, data):
    run = subprocess.run([binary, data, "--surface"], check=True, capture_output=True,
                         input="".join(t + "\n" for t in sorted(texts)), text=True)
    return {t: float(score) for t, score in (r.split("\t") for r in run.stdout.splitlines())}


def masked_scores(groups, assets):
    vocab = {t: i for i, t in enumerate((assets / "masked-vocab.txt").read_text().splitlines())}
    cls, sep, mask = [vocab[t] for t in ("[CLS]", "[SEP]", "[MASK]")]
    opts = ort.SessionOptions()
    opts.intra_op_num_threads, opts.inter_op_num_threads = 4, 1
    model = ort.InferenceSession(str(assets / "masked.onnx"), opts, providers=["CPUExecutionProvider"])
    allowed = {x.name for x in model.get_inputs()}
    # Keep only the requested masked position/character logits, not the whole vocabulary.
    requests = defaultdict(set)
    jobs = {}
    for group_id, (_, words) in enumerate(groups):
        text = sorted({"".join(w) for w in words})
        known = [t for t in text if all(c in vocab for c in t)]
        for t in known:
            entries = []
            for j, c in enumerate(t):
                rivals = tuple(sorted({vocab[q[j]] for q in known}))
                if len(rivals) < 2:
                    continue
                ids = [cls, *(vocab[k] for k in t), sep]
                ids[j + 1] = mask
                visible = tuple(ids)
                blank = (cls, *(mask for _ in t), sep)
                for seq in (visible, blank):
                    requests[seq].update((j + 1, v) for v in rivals)
                entries.append((visible, blank, j + 1, vocab[c], rivals))
            jobs[group_id, t] = entries
    results = {}
    ordered = sorted(requests, key=lambda x: (len(x), x))
    for width in sorted({len(x) for x in ordered}):
        seqs = [x for x in ordered if len(x) == width]
        for at in range(0, len(seqs), 24):
            batch = seqs[at:at + 24]
            ids = np.array(batch, dtype=np.int64)
            feed = {"input_ids": ids, "attention_mask": np.ones_like(ids), "token_type_ids": np.zeros_like(ids)}
            logits, = model.run(["logits"], {k: v for k, v in feed.items() if k in allowed})
            for seq, mat in zip(batch, logits, strict=True):
                results[seq] = {(p, token): float(mat[p, token]) for p, token in requests[seq]}
    out = {}
    for kt, entries in jobs.items():
        odds, lifts = [], []
        for actual, empty, pos, token, rivals in entries:
            def log_odds(seq):
                logits = results[seq]
                others = np.array([logits[pos, r] for r in rivals if r != token])
                return logits[pos, token] - np.logaddexp.reduce(others)
            score = log_odds(actual)
            odds.append(score)
            lifts.append(score - log_odds(empty))
        if odds:
            out[kt] = [np.mean(odds), min(odds), np.mean(lifts), min(lifts)]
    return out


def extract(rows, assets, dictionary, binary, data):
    groups = choice_groups(rows)
    terms = {word for _, options in groups for words in options for word in words}
    readings = defaultdict(set)
    for word, key in records(dictionary):
        if word in terms:
            readings[word].add(key.replace("'", ""))
    lm = language_scores({"".join(w) for _, opts in groups for w in opts}, binary, data)
    masked = masked_scores(groups, assets)
    table = []
    for n, (key, opts) in enumerate(groups):
        texts = ["".join(w) for w in opts]
        values = [lm[t] for t in texts if t in lm]
        center = sum(values) / len(values) if values else 0
        feats = {}
        for words, t in zip(opts, texts, strict=True):
            tails = {key}
            for w in words:
                tails = {s[len(p):] for p in readings[w] for s in tails if s.startswith(p)}
            x = [int("" in tails), len(words) / len(t),
                 lm.get(t, center), lm.get(t, center) - center]
            feats[t] = {"x": x + list(masked.get((n, t), [0] * 4)),
                        "lm": t in lm, "bert": (n, t) in masked}
        table.append(feats)
    indices = dict(zip(groups, range(len(groups)), strict=True))
    for row in rows:
        for s in STAGES:
            p = row[s]
            by_len = defaultdict(set)
            for i, w in p["slots"].items():
                by_len[len(p["base"][int(i)])].add(tuple(w))
            p["features"] = {}
            for opts in by_len.values():
                if len(opts) < 2:
                    continue
                feats = table[indices[row["key"], tuple(sorted(opts))]]
                p["features"].update({i: feats[p["base"][int(i)]] for i, w in p["slots"].items()
                                      if tuple(w) in opts})
    return rows


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("pools", "assets", "dictionary", "binary", "rerank", "out"):
        parser.add_argument(name, type=Path)
    a = parser.parse_args()
    rows = extract(json.loads(a.pools.read_text()), a.assets, a.dictionary, a.binary, a.rerank)
    a.out.write_text(json.dumps(rows, ensure_ascii=False, separators=(",", ":"), allow_nan=False))
