"""Evaluate shortlist coverage, realized rank changes, and blind whole-page judgments."""

import argparse
import hashlib
import json
from collections import Counter, defaultdict
from pathlib import Path

import numpy as np

from prepare import ARMS, STAGES, exchange, scorer
from fit import NORMAL, change, labels
from pools import print_sheet

POLICIES = (*ARMS, "literal-only")


def replay(p, cfg, arm):
    base = p["base"]
    head = p["head"]
    extra = p["extras"][arm.removesuffix("-only")]
    ids = {i for i in head if not arm.endswith("-only") or i < 5} | set(extra)
    facts = {i: v for k, v in p["features"].items() if (i := int(k)) in ids}
    after, swaps = exchange(dict(base=base, features=facts), "light", cfg)
    assert all(i in head and (j in extra or j in head) for i, j in swaps)
    assert len(extra) <= 4 and not set(extra) & set(head)
    if arm not in ("old", "near"):
        assert set(extra) <= set(p["exact"])
    return after, swaps, extra, facts


def digest(sheet):
    return hashlib.sha256(json.dumps(sheet, sort_keys=True, ensure_ascii=False,
                                     separators=(",", ":")).encode()).hexdigest()


def collect(rows, cfg):
    outcomes, needed = [], defaultdict(set)
    for row in rows:
        for stage in STAGES:
            p, key, gold = row[stage], row["key"], row["gold"]
            base = p["base"]
            old, _, _, _ = replay(p, cfg, "old")
            for arm in POLICIES:
                after, swaps, extra, facts = replay(p, cfg, arm)
                assert not row["ctx"] or not swaps and not extra
                visible = base[:5]
                review = not row["ctx"] and (row["src"] != "nightly" or visible != after[:5] or visible != old[:5])
                if review:
                    needed[key].update(visible + after[:5] + old[:5])
                def rank(texts):
                    return texts.index(gold)+1 if gold in texts else None
                in_old = gold in visible or any(base[i] == gold for i in p["head"])
                outcomes.append(dict(src=row["src"], cat=row["cat"], key=key, ctx=row["ctx"],
                    stage=stage, arm=arm, gold=gold, base=visible, old=old[:5], after=after[:5],
                    review=review, full_rank=rank(base), after_rank=rank(after), in_old=in_old,
                    covered=(gold in visible or (not arm.endswith("-only") and in_old)
                             or any(base[i] == gold for i in extra)),
                    scorable=gold in visible or any(base[i] == gold for i in facts),
                    picks=[(i+1, base[i], i in facts) for i in extra],
                    swaps=[(i+1, j+1) for i, j in swaps], nhead=len(p["head"])))
    return outcomes, needed


def additional(needed, prev):
    result = {}
    for key, texts in sorted(needed.items()):
        more = texts - prev.get(key, {}).keys()
        if more:
            result[key] = sorted(more, key=lambda t: hashlib.sha256(("shortlist:" + key + ":" + t).encode()).digest())
    return result


def analyze(outcomes, marks):
    counts = defaultdict(Counter)
    by_page = defaultdict(list)
    gains = defaultdict(list)
    for r in outcomes:
        gold, b, o, a = r["gold"], r["base"], r["old"], r["after"]
        m = marks[r["key"]] if r["review"] else None
        groups = [r["src"]]
        if r["src"] in ("fresh", "nightly"):
            groups.append(f"{r['src']}:{r['cat']}")
        c = change(b, a, gold, m)
        baseline = change(o, a, gold, m)
        c.update(extra=len(r["picks"]), old_slots=r["nhead"], covered=r["covered"],
                 old_covered=r["in_old"], scorable=r["scorable"], available=r["full_rank"] is not None,
                 before1=bool(b and b[0].translate(NORMAL) == gold.translate(NORMAL)),
                 after1=bool(a and a[0].translate(NORMAL) == gold.translate(NORMAL)),
                 reviewed=r["review"])
        assert c["before1"] == c["after1"]
        for k, v in baseline.items():
            c["vs_old_" + k] += v
        for g in groups:
            counts[g, r["stage"], r["arm"]].update(c)
        if m is not None and r["src"] == "fresh" and r["cat"] == "literal":
            for name, before in (("live", b), ("old", o)):
                by_page[name, r["stage"], r["arm"]].append(
                    sum(m[t] == -1 for t in a) - sum(m[t] == -1 for t in before))
        if baseline["won"] or baseline["lost"]:
            gains[r["arm"], r["stage"]].append([r["src"], r["cat"], r["key"], gold, baseline["won"] - baseline["lost"]])
    ci = {}
    for k, delta in by_page.items():
        assert len(delta) == 48
        rng = np.random.default_rng(20261129)
        boot = rng.choice(delta, size=(20000, len(delta)), replace=True).mean(axis=1)
        ci[" ".join(k)] = dict(delta=np.mean(delta), lower=np.quantile(boot, .025),
                               upper=np.quantile(boot, .975))
    return dict(counts={" ".join(k): dict(c) for k, c in counts.items()}, paired_weak=ci,
                gained_lost_vs_old={" ".join(k): v for k, v in gains.items()})


def main(root, out, marks_path):
    v2 = root / "target/phrase-pref-v2"
    cfg_path = v2 / "frozen.json"
    cfg = scorer(cfg_path)
    v2_sheet = {}
    for line in (v2 / "review.ballot").read_text().splitlines():
        key, *items = line.split()
        numbered = [item.split(":", 1) for item in items]
        assert [int(i) for i, _ in numbered] == list(range(1, len(items)+1))
        v2_sheet[key] = [text for _, text in numbered]
    previous = labels(root / "tools/phrase_fit/preferences/review-labels.tsv", v2_sheet)
    if not marks_path:
        outcomes, needed = collect(json.loads((out / "capture.json").read_text()), cfg)
        sheet = additional(needed, previous)
        (out / "choices.json").write_text(json.dumps(outcomes, ensure_ascii=False, separators=(",", ":")))
        (out / "ballot.json").write_text(json.dumps(sheet, ensure_ascii=False))
        print("# ballot-sha256", digest(sheet))
        print_sheet(sheet)
    else:
        outcomes = json.loads((out / "choices.json").read_text())
        sheet = json.loads((out / "ballot.json").read_text())
        for key, entries in labels(marks_path, sheet).items():
            assert not previous.setdefault(key, {}).keys() & entries.keys()
            previous[key].update(entries)
        result = analyze(outcomes, previous)
        (out / "result.json").write_text(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("--marks", type=Path)
    a = parser.parse_args()
    main(a.root.resolve(), a.out, a.marks)
