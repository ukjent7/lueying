"""Record prospective cases once; nominate suffix inventories from pages, never from golds."""

import argparse
import hashlib
import json
import re
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
STAGES = ("engine", "settled")
OLD = {
    "manifest.json": "706734db7068ad9c8b5c185b703071999eb2c0415e0eb3cc16b7af2a9d89893c",
    "live.jsonl": "0ab5e07178ef0fad34c254b8a9d7dd93f38a9a8ef85dc88ac9d8ae46d003fcbf",
}


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def lines(path):
    return [json.loads(l) for l in path.read_text().splitlines()]


def data(root, out, captured):
    old = root / "target/phrase-prefix-v4"
    for name, h in OLD.items():
        assert sha(old / name) == h, name
    rows = json.loads((old / "manifest.json").read_text())
    seen_keys, seen_targets = ({r[k] for r in rows} for k in ("key", "gold"))
    for l in (HERE / "fresh.tsv").read_text().splitlines():
        if l and not l.startswith("#"):
            cat, _, key, gold, *ctx = l.split("\t")
            assert key not in seen_keys and gold not in seen_targets and re.fullmatch("[a-z]+", key)
            rows.append(dict(source="prospective", cat=cat, key=key, gold=gold, ctx="".join(ctx), run=True))
    new = [r for r in rows if r["source"] == "prospective"]
    assert Counter(r["cat"] for r in new) == {"literal": 40, "fuzzy": 8, "context": 4}
    assert len({(r["key"], r["ctx"]) for r in new}) == len(new)
    assert {r["gold"] for r in new if r["cat"] != "literal"} <= {r["gold"] for r in new if r["cat"] == "literal"}
    live = lines(old / "live.jsonl") + (lines(out / "fresh.jsonl") if captured else [])
    by_id = {int(x["id"]): x for x in live}
    assert len(by_id) == len(live)
    if captured:
        assert set(by_id) == {i for i, r in enumerate(rows) if r["run"]}
    for i, x in by_id.items():
        assert all(x[k] == rows[i][k] for k in ("key", "gold", "ctx"))
    return rows, by_id


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    ap.add_argument("--inventory", action="store_true")
    a = ap.parse_args()
    rows, live = data(a.root, a.out, a.inventory)
    if not a.inventory:
        (a.out / "fresh-live.tsv").write_text("".join(
            "\t".join((str(i), r["cat"], r["key"], r["gold"], r["ctx"])) + "\n"
            for i, r in enumerate(rows) if r["source"] == "prospective"))
    else:
        prefixes = sorted({(x["key"], x[s]["prefix"]) for x in live.values()
                           for s in STAGES if "prefix" in x[s]})
        (a.out / "inventory.tsv").write_text("".join(
            f"inventory\tprefix\t{key}\t{p}\n" for key, p in prefixes))
