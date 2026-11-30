#!/usr/bin/env python3
"""Verify the committed benchmark data card against the actual files."""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "tools" / "bench_data_manifest.json"


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def rows(path: Path) -> int:
    return sum(1 for line in path.read_bytes().splitlines()
               if line and not line.startswith(b"#"))


def expected(entry: dict, root: Path) -> dict:
    path = root / entry["path"]
    if not path.is_file():
        raise FileNotFoundError(path)
    return {"bytes": path.stat().st_size, "sha256": digest(path), "rows": rows(path)}


def check(data: dict, root: Path) -> list[str]:
    errors: list[str] = []
    if data.get("schema") != "bench-data-v1":
        return ["manifest schema is not bench-data-v1"]
    for entry in data.get("corpora", []):
        try:
            actual = expected(entry, root)
        except OSError as error:
            errors.append(f"{entry.get('path')}: {error}")
            continue
        for field in ("bytes", "sha256", "rows"):
            if actual[field] != entry.get(field):
                errors.append(
                    f"{entry['path']}: {field} {actual[field]!r} != manifest {entry.get(field)!r}"
                )
    private = data.get("private", {})
    if private:
        try:
            actual = expected(private, root)
        except OSError as error:
            errors.append(f"{private.get('path')}: {error}")
        else:
            for field in ("bytes", "sha256"):
                if actual[field] != private.get(field):
                    errors.append(
                        f"{private['path']}: {field} {actual[field]!r} != manifest {private.get(field)!r}"
                    )
    return errors


def update(data: dict, root: Path) -> None:
    for entry in data.get("corpora", []):
        entry.update(expected(entry, root))
    private = data.get("private", {})
    if private:
        actual = expected(private, root)
        private.update({"bytes": actual["bytes"], "sha256": actual["sha256"]})


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--update", action="store_true",
                        help="rewrite hashes/counts; review the diff before committing")
    args = parser.parse_args()
    try:
        data = json.loads(args.manifest.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        print(f"FAIL: cannot read manifest: {error}")
        return 1
    if args.update:
        try:
            update(data, ROOT)
        except OSError as error:
            print(f"FAIL: {error}")
            return 1
        args.manifest.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n",
                                 encoding="utf-8")
        print(f"updated {args.manifest}")
        return 0
    errors = check(data, ROOT)
    if errors:
        print("FAIL:")
        for error in errors:
            print(f"- {error}")
        return 1
    corpora = len(data.get("corpora", []))
    print(f"PASS: {corpora} corpora + private archive")
    return 0


if __name__ == "__main__":
    sys.exit(main())
