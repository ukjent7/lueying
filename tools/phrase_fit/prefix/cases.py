"""Freeze all denominators; skip live replay only if neither archived page can trigger."""

import argparse
import json
import re
from collections import Counter
from pathlib import Path

STAGES = ("engine", "settled")


def possible(row, stage):
    page = row[stage][:5]
    return not row["ctx"] and not row["skip"] and len(page) == 5 and all(
        v["eligible"] and len(v["w"]) >= 2 and 3 <= len(v["t"]) <= 5 for v in page)


def prepare(root, out):
    rows = []
    for src, name in (("nightly", "phrase-fit-v1/nightly"), ("probes", "phrase-fit-v1/probes"),
                      ("panel", "phrase-pref-v2/panel"), ("shortlist", "phrase-shortlist-v3/fresh")):
        with (root / "target" / (name + ".jsonl")).open() as f:
            for line in f:
                r = json.loads(line)
                if src == "panel" and r["cat"] != "test":
                    continue
                rows.append(dict(source=src, cat=r["cat"], key=r["input"], gold=r["expected"], ctx=r["ctx"],
                    **{s: [c["t"] for c in r[s] if c["eval"]][:5] for s in STAGES},
                    run=any(possible(r, s) for s in STAGES) or src == "probes"))
    old_keys, old_targets = ({r[k] for r in rows} for k in ("key", "gold"))
    for line in Path(__file__).with_name("fresh.tsv").read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        cat, _, key, gold, *context = line.split("\t")
        assert key not in old_keys and gold not in old_targets and re.fullmatch("[a-z]+", key)
        rows.append(dict(source="fresh", cat=cat, key=key, gold=gold,
                         ctx=context[0] if context else "", run=True))
    # Evaluate legitimate competing intents separately from the independent corpus.
    for key in ("houxuanchuan", "houxuanchuang"):
        for gold in ("后宣传", "厚宣传", "吼宣传", "猴宣传", "候选窗", "候选穿"):
            rows.append(dict(source="intents", cat="alternate", key=key, gold=gold, ctx="", run=True))
    for key in ("houxuan'chuang", "houxuan'chuan"):
        rows.append(dict(source="intents", cat="separator", key=key, gold="候选窗", ctx="", run=True))
    assert Counter(r["source"] for r in rows) == {
        "nightly": 2000, "probes": 31, "panel": 32, "shortlist": 64, "fresh": 52, "intents": 14}
    (out / "manifest.json").write_text(json.dumps(rows, ensure_ascii=False))
    (out / "live.tsv").write_text("".join("\t".join((str(i), r["source"], r["key"], r["gold"], r["ctx"]))
                                          + "\n" for i, r in enumerate(rows) if r["run"]))
    print("Live cases by source:", Counter(r["source"] for r in rows if r["run"]))


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("output", type=Path)
    a = ap.parse_args()
    prepare(a.root, a.output)
