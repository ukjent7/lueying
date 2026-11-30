#!/usr/bin/env python3
"""Gate candidate-strip selection cost and reachability against a frozen baseline.

The input is the JSON printed by `lueying-bench --example ui-order-eval`.
It is deliberately separate from accuracy-v2: this suite models the real
candidate strip (adaptive capacity + 10-character display cap), not engine rank.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

BASELINE_SCHEMA = "ui-order-eval-v1"


def kyss(actual: dict) -> float:
    typing = actual["typing"]
    picks = typing["selection_keys"]
    pages = typing["page_keys"]
    return picks / (picks + pages)


def metrics(actual: dict) -> dict[str, float | int]:
    return {
        "cases": actual["cases"],
        "top1": actual["engine_order"]["top1"],
        "top5": actual["engine_order"]["top5"],
        "found": actual["engine_order"]["found"],
        "completed": actual["typing"]["successful_cases"],
        "selection_keys": actual["typing"]["selection_keys"],
        "page_keys": actual["typing"]["page_keys"],
        "kyss": round(kyss(actual), 6),
        "first_page_hits": actual["ui_order"]["first_page_hits"],
        "grid_first_screen": actual["grid"]["first_screen_hits"],
    }


def compare(actual: dict, baseline: dict) -> list[str]:
    errors: list[str] = []
    if baseline.get("schema") != BASELINE_SCHEMA:
        return [f"baseline schema is not {BASELINE_SCHEMA}"]
    current = metrics(actual)
    base = baseline["metrics"]
    n = int(base["cases"])
    if current["cases"] != n:
        errors.append(f"cases {current['cases']} != baseline {n}")
        return errors
    # Absolute tolerances: one case is 100/n pp. These are guardrails, not
    # significance tests; the accuracy suite owns statistical inference.
    lower = {
        "top1": 1.0,
        "top5": 2.0,
        "found": 0.5,
        "completed": 0.5,
        "first_page_hits": 2.0,
        "grid_first_screen": 2.0,
    }
    for key, pp in lower.items():
        allowed = max(1, round(n * pp / 100))
        if current[key] < base[key] - allowed:
            errors.append(
                f"{key} {current[key]} < baseline {base[key]} - {allowed} "
                f"({pp:g} pp)"
            )
    if current["kyss"] < base["kyss"] - 0.02:
        errors.append(
            f"KySS {current['kyss']:.3f} < baseline {base['kyss']:.3f} - 0.020"
        )
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--actual", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, default=Path("tools/bench_ui_baseline.json"))
    parser.add_argument("--update", action="store_true", help="write current metrics as baseline")
    args = parser.parse_args()
    try:
        actual = json.loads(args.actual.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        print(f"FAIL: cannot read actual result: {error}")
        return 1
    current = metrics(actual)
    if args.update:
        payload = {
            "schema": BASELINE_SCHEMA,
            "corpus": "dicts/eval-shared-v1.tsv",
            "metrics": current,
        }
        args.baseline.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
                                 encoding="utf-8")
        print(f"updated {args.baseline}")
        return 0
    try:
        baseline = json.loads(args.baseline.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        print(f"FAIL: cannot read baseline: {error}")
        return 1
    errors = compare(actual, baseline)
    base = baseline["metrics"]
    print("| Metric | Baseline | Actual | Delta |")
    print("|---|---:|---:|---:|")
    for key in ("top1", "top5", "found", "completed", "selection_keys",
                "page_keys", "kyss", "first_page_hits", "grid_first_screen"):
        old, new = base[key], current[key]
        delta = new - old if isinstance(old, int) else f"{new - old:+.3f}"
        print(f"| {key} | {old} | {new} | {delta} |")
    if errors:
        print("\nFAIL:")
        for error in errors:
            print(f"- {error}")
        return 1
    print("\nResult: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
