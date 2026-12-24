"""Verify the immutable dev whitelist without regenerating any fold."""
import argparse
import hashlib
import json
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def check(path, suite=None):
    manifest = json.loads((ROOT / "manifest.json").read_text())
    data = path.read_bytes()
    rows, clusters = {}, {}
    counts = Counter()
    for i, line in enumerate(data.decode().splitlines(), 1):
        row, cluster, fold = line.split("\t")
        if not row or row in rows or not cluster or fold not in {"fit", "cal", "audit"}:
            raise ValueError(f"invalid split row {i}")
        if clusters.setdefault(cluster, fold) != fold:
            raise ValueError(f"cross-fold cluster at row {i}")
        rows[row] = cluster
        counts[fold] += 1
    digest = hashlib.sha256(data).hexdigest()
    if digest != manifest["files"]["splits.tsv"]:
        raise ValueError("split SHA-256 mismatch")
    if suite:
        seen = set()
        with suite.open(encoding="utf8") as stream:
            for line in stream:
                item = json.loads(line)
                row = item["row_id"]
                if row in rows:
                    if (row in seen or rows[row] != item["cluster_id"]
                            or not row.startswith(("eval-v2-dev:", "eval-v3-dev:"))):
                        raise ValueError("suite whitelist mismatch")
                    seen.add(row)
        if seen != rows.keys():
            raise ValueError("suite missing frozen dev rows")
    print(digest, "rows", dict(counts), "clusters", dict(Counter(clusters.values())),
          "cross_fold=0")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--splits", type=Path, default=ROOT / "splits.tsv")
    parser.add_argument("--suite", type=Path)
    args = parser.parse_args()
    check(args.splits, args.suite)
