"""Offline bidirectional boundary probe. No gold labels or complete-sentence constraint."""

import argparse
import json
from collections import defaultdict
from pathlib import Path

import numpy as np
import onnxruntime as ort

from replay import REFERENCE_WINDOW, eligible, read_cases


def needed(paths):
    pairs = {("猴", "爬树"), ("猴", "摘桃"), ("候选", "窗")}
    for path in paths:
        for case in read_cases(path):
            if case["ctx"] or case["skip"]:
                continue
            for stage in ("engine", "settled"):
                pairs.update(tuple(c["w"]) for c in case[stage][:REFERENCE_WINDOW] if eligible(c))
    return pairs


def collect(model_path, vocab_path, pairs):
    vocab = {v: i for i, v in enumerate(vocab_path.read_text().splitlines())}
    cls, sep, mask = (vocab[t] for t in ("[CLS]", "[SEP]", "[MASK]"))
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 4
    opts.inter_op_num_threads = 1
    sess = ort.InferenceSession(str(model_path), opts, providers=["CPUExecutionProvider"])
    inputs = {i.name for i in sess.get_inputs()}
    assert "input_ids" in inputs and inputs <= {"input_ids", "attention_mask", "token_type_ids"}
    assert sess.get_outputs()[0].name == "logits"
    # Keep positions/length matched: withhold the entire target word, then
    # compare visible neighbour vs masked neighbour. Never leak its own chars.
    requests = defaultdict(list)
    for a, b in sorted(pairs):
        if any(c not in vocab for c in a + b):
            continue
        left, right = tuple(map(vocab.__getitem__, a)), tuple(map(vocab.__getitem__, b))
        both = (cls,) + (mask,) * (len(a) + len(b)) + (sep,)
        for side, (seq, offset, target) in enumerate([
            ((cls,) + (mask,) * len(a) + right + (sep,), 1, left),
            ((cls,) + left + (mask,) * len(b) + (sep,), 1 + len(a), right),
        ]):
            for key, sign in [(seq, 1), (both, -1)]:
                requests[key].append((a + " " + b, side, offset, target, sign))
    lengths = defaultdict(list)
    for seq in requests:
        lengths[len(seq)].append(seq)
    results = defaultdict(lambda: [0.0, 0.0])
    for group in lengths.values():
        for start in range(0, len(group), 16):
            batch = group[start:start + 16]
            ids = np.array(batch, dtype=np.int64)
            feed = {"input_ids": ids, "attention_mask": np.ones_like(ids),
                    "token_type_ids": np.zeros_like(ids)}
            (logits,) = sess.run(None, {k: v for k, v in feed.items() if k in inputs})
            logits -= logits.max(axis=-1, keepdims=True)
            logits -= np.log(np.exp(logits).sum(axis=-1, keepdims=True))
            for row, seq in zip(logits, batch, strict=True):
                for key, side, offset, target, sign in requests[seq]:
                    values = [row[offset + j, token] for j, token in enumerate(target)]
                    results[key][side] += sign * float(np.mean(values))
    assert all(np.isfinite(v).all() for v in results.values())
    return results


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", type=Path)
    parser.add_argument("vocabulary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("captures", type=Path, nargs="+")
    args = parser.parse_args()
    pairs = needed(args.captures)
    scores = collect(args.model, args.vocabulary, pairs)
    args.output.write_text(json.dumps(scores, ensure_ascii=False))
    print(f"{len(scores)}/{len(pairs)} junctions have known tokens")
