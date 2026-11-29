"""Review reordered text without showing condition, original rank, or intended answer."""

import argparse
import hashlib
import json
from collections import Counter, defaultdict
from pathlib import Path

from fit import ARMS, STAGES, change, exchange, labels
from pools import print_sheet


def review_set(rows, cfg):
    unions = defaultdict(set)
    for row in rows:
        if row["ctx"] or row["src"] == "panel" and row["split"] != "test":
            continue
        for stage in STAGES:
            p = row[stage]
            for arm in ARMS:
                after, swaps = exchange(p, arm, cfg[arm])
                if row["src"] != "nightly" or swaps:
                    unions[row["key"]].update(p["base"][:5] + after[:5])
    return {k: sorted(v, key=lambda t: hashlib.sha256(("review-v2:" + k + ":" + t).encode()).digest())
            for k, v in sorted(unions.items())}


def report(rows, cfg, marks):
    counts, examples = defaultdict(Counter), []
    for row in rows:
        src, key = row["src"], row["key"]
        if src == "panel" and row["split"] != "test":
            continue
        group = "hold" if src == "panel" else src
        for stage in STAGES:
            p = row[stage]
            for arm in ARMS:
                after, swaps = exchange(p, arm, cfg[arm])
                assess = not row["ctx"] and (src != "nightly" or bool(swaps))
                changes = change(p["base"], after, row["gold"], marks[key] if assess else None)
                counts[group, stage, arm].update(changes)
                if assess:
                    counts[group, stage, arm]["reviewed"] += 1
                if src == "nightly":
                    counts["cell:" + row["split"], stage, arm].update(changes)
                if swaps:
                    examples.append(dict(src=src, key=key, gold=row["gold"], stage=stage, arm=arm,
                        before=p["base"][:5], after=after[:5],
                        transfers=[(p["base"][i], marks[key][p["base"][i]], p["base"][j],
                                    marks[key][p["base"][j]], j + 1) for i, j in swaps]))
    return {"counts": {" ".join(k): dict(v) for k, v in sorted(counts.items())}, "changes": examples}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("features", "frozen"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--marks", type=Path)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    rows, cfg = (json.loads(p.read_text()) for p in (args.features, args.frozen))
    sheet = review_set(rows, cfg)
    if not args.marks:
        print_sheet(sheet)
    else:
        marks = labels(args.marks, sheet)
        args.out.write_text(json.dumps(report(rows, cfg, marks), ensure_ascii=False, indent=2) + "\n")
