#!/usr/bin/env python3
"""Regenerate the frozen base rows used by the accuracy gate.

Run only when intentionally moving BASE_REV or changing the shared result schema:

    python3 tools/freeze_accuracy_base.py --base-bin /path/to/accuracy-base

The resulting `tools/accuracy-base-<suite>.json.gz` files are committed; CI then
runs only the head binary and never compiles current bench code against an old engine.
"""

from __future__ import annotations

import argparse
import gzip
import json
import time
from pathlib import Path

import bench_accuracy as accuracy


def freeze(base: Path, data: Path, suite: str) -> Path:
    cases, _ = accuracy.choose(suite)
    contract = {
        "protocol": accuracy.PROTOCOL,
        "manifest": accuracy.MANIFESTS[suite],
        "assets": accuracy.assets(data),
        "reference_revision": accuracy.BASE_REV,
    }
    started = time.monotonic()
    got = accuracy.run_arm(base, data, accuracy.payload(cases), cases, suite, contract, (0, 1))
    out = Path("tools") / f"accuracy-base-{suite}.json.gz"
    payload = {
        "schema": "accuracy-base-v1",
        "suite": suite,
        "protocol": accuracy.PROTOCOL,
        "revision": accuracy.BASE_REV,
        "manifest": accuracy.MANIFESTS[suite],
        "rows": got["rows"],
    }
    with gzip.open(out, "wt", encoding="utf-8", compresslevel=9) as file:
        json.dump(payload, file, sort_keys=True, separators=(",", ":"))
    print(f"{suite}: {len(got['rows'])} rows, {time.monotonic() - started:.1f}s, {out}")
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-bin", type=Path, required=True)
    parser.add_argument("--data", type=Path, default=Path("data"))
    parser.add_argument("--suite", choices=("nightly", "release", "both"), default="both")
    args = parser.parse_args()
    data = args.data.resolve()
    suites = ("nightly", "release") if args.suite == "both" else (args.suite,)
    for suite in suites:
        freeze(args.base_bin.resolve(), data, suite)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
