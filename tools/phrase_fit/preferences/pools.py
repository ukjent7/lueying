"""Freeze only information available when choosing between displayed candidates."""

import argparse
import hashlib
import json
from collections import defaultdict
from pathlib import Path

WIDTH = 32
CAP = 12
STAGES = ("engine", "settled")


def read(path):
    with path.open() as f:
        for line in f:
            yield json.loads(line)


def stage_data(row, stage):
    pool = row[stage]
    first = pool[:WIDTH]
    slots = [i for i, c in enumerate(first) if c["eligible"] and len(c["w"]) >= 2
             and 3 <= len(c["t"]) <= 5 and "".join(c["w"]) == c["t"]][:CAP]
    if row["ctx"] or row["skip"] or not all(c["eval"] for c in first):
        slots = []
    return {
        "base": [c["t"] for c in pool if c["eval"]][:WIDTH],
        "slots": {i: first[i]["w"] for i in slots},
    }


def freeze(source, paths, out):
    data = []
    for src, path in zip(source, paths, strict=True):
        for row in read(path):
            data.append(dict(src=src, split=row["cat"], key=row["input"], gold=row["expected"],
                             ctx=row["ctx"], **{s: stage_data(row, s) for s in STAGES}))
    out.write_text(json.dumps(data, ensure_ascii=False, separators=(",", ":")))


def ballot(rows, splits):
    by_key = defaultdict(set)
    for r in rows:
        if r["src"] != "panel" or r["split"] not in splits:
            continue
        for s in STAGES:
            p = r[s]
            by_key[r["key"]].update(p["base"][:5])
            by_key[r["key"]].update(p["base"][int(i)] for i in p["slots"])
    return {k: sorted(ts, key=lambda t: hashlib.sha256((k + ":" + t).encode()).digest())
            for k, ts in sorted(by_key.items())}


def print_sheet(sheet):
    for k, ts in sheet.items():
        print(k, " ".join(f"{i}:{t}" for i, t in enumerate(ts, 1)))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("panel", type=Path)
    parser.add_argument("probes", type=Path)
    parser.add_argument("nightly", type=Path)
    args = parser.parse_args()
    freeze(["panel", "probes", "nightly"], [args.panel, args.probes, args.nightly], args.out)
    print_sheet(ballot(json.loads(args.out.read_text()), {"train", "dev"}))
