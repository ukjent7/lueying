#!/usr/bin/env python3
"""Aggregate ROW output from clean_eval RUN_MODE=long."""
import json
import sys
from collections import Counter


def main(path):
    rows = []
    for line in open(path, encoding="utf-8"):
        if line.startswith("ROW "):
            rows.append(json.loads(line[4:]))
    if not rows:
        raise SystemExit("no ROW records")
    n = len(rows)
    sums = Counter()
    groups = {}
    for row in rows:
        group = groups.setdefault(row["kind"], Counter())
        for key in (
            "long_first_window", "long_any", "target_first", "target_top5",
            "target_any", "long_count", "dictionary_long", "composed_long",
            "wrong_long_strict",
        ):
            value = row[key]
            if isinstance(value, bool):
                value = int(value)
            elif key == "target_first":
                value = int(value == 0)
            group[key] += value
            sums[key] += value
        group["rows"] += 1
        sums["rows"] += 1
    def finish(c):
        total = c["rows"]
        return {
            "rows": total,
            "long_first_window_rate": c["long_first_window"] / total,
            "long_any_rate": c["long_any"] / total,
            "target_top1_rate": c["target_first"] / total,
            "target_top5_rate": c["target_top5"] / total,
            "target_any_rate": c["target_any"] / total,
            "long_count": c["long_count"],
            "dictionary_long": c["dictionary_long"],
            "composed_long": c["composed_long"],
            "wrong_long_strict": c["wrong_long_strict"],
            "wrong_long_per_row": c["wrong_long_strict"] / total,
        }
    print(json.dumps({"all": finish(sums), "by_kind": {k: finish(v) for k, v in sorted(groups.items())}}, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: summarize_long_eval.py REPLAY_LOG")
    main(sys.argv[1])
