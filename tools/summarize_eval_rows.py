#!/usr/bin/env python3
"""Summarize legacy RUN_MODE=eval ROW output for baseline comparison."""
import json
import sys
from collections import Counter


def main(path):
    rows = [json.loads(line[4:]) for line in open(path, encoding="utf-8") if line.startswith("ROW ")]
    if not rows:
        raise SystemExit("no ROW records")
    out = Counter(rows=len(rows))
    for row in rows:
        # clean_eval's stable eval row schema
        out["target_top1"] += int(row[1] == 0)
        out["target_top5"] += int(row[1] is not None and row[1] < 5)
        # row[1] is the target rank in the open page.  row[9] records whether
        # any complete long candidate exists and is unrelated to target hit.
        out["target_any"] += int(row[1] is not None)
        out["long_first_window"] += int(row[2] > 0)
        out["long_any"] += int(row[3] > 0)
        out["long_count_first_window"] += row[2]
        out["long_count_page"] += row[3]
    n = out["rows"]
    print(json.dumps({
        "rows": n,
        "target_top1_rate": out["target_top1"] / n,
        "target_top5_rate": out["target_top5"] / n,
        "target_any_rate": out["target_any"] / n,
        "long_first_window_rate": out["long_first_window"] / n,
        "long_any_rate": out["long_any"] / n,
        "long_count_first_window": out["long_count_first_window"],
        "long_count_page": out["long_count_page"],
    }, ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("usage: summarize_eval_rows.py REPLAY_LOG")
    main(sys.argv[1])
