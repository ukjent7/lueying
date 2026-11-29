"""Compare complete-page outcomes and actual successful post-typing key sequences."""

import argparse
import hashlib
import json
import sys
from collections import Counter, defaultdict
from pathlib import Path

import numpy as np

from cases import STAGES

PARENT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PARENT / "preferences"))
from fit import NORMAL, labels
from pools import print_sheet

ARMS = ("fifth", "fork3", "fork4")


def prior(root):
    v2 = {}
    for line in (root / "target/phrase-pref-v2/review.ballot").read_text().splitlines():
        key, *numbered = line.split()
        v2[key] = [item.split(":", 1)[1] for item in numbered]
    result = labels(PARENT / "preferences/review-labels.tsv", v2)
    v3 = json.loads((root / "target/phrase-shortlist-v3/ballot.json").read_text())
    for key, grades in labels(PARENT / "shortlist/review.tsv", v3).items():
        assert not result.setdefault(key, {}).keys() & grades.keys()
        result[key].update(grades)
    return result


def load(out):
    rows = json.loads((out / "manifest.json").read_text())
    live = {}
    for line in (out / "live.jsonl").read_text().splitlines():
        r = json.loads(line)
        i = int(r["id"])
        assert i not in live and all(r[k] == rows[i][k] for k in ("key", "gold", "ctx"))
        live[i] = r
        for s in STAGES:
            if s in rows[i]:
                assert r[s]["base"] == rows[i][s], (i, s, r["key"])
            if "layouts" in r[s]:
                layouts = r[s]["layouts"]
                base = tails(layouts["base"])
                assert all(tails(layout) == base for layout in layouts.values())
    assert {i for i, r in enumerate(rows) if r["run"]} == live.keys()
    return rows, live


def tails(layout):
    result = {}
    for route in layout["routes"]:
        first, *rest = route["steps"]
        k = first["commit"], first["raw"]
        assert k not in result
        result[k] = route["ok"], route["tail"], rest
    return result


def sheet_for(rows, live, previous):
    terms = defaultdict(set)
    for i, r in live.items():
        for stage in STAGES:
            p = r[stage]
            if "arms" in p:
                terms[r["key"]].update([p["prefix"], *p["base"]])
    sheet = {}
    for key, texts in sorted(terms.items()):
        unseen = texts - previous.get(key, {}).keys()
        if unseen:
            sheet[key] = sorted(unseen, key=lambda t: hashlib.sha256(("prefix:" + key + ":" + t).encode()).digest())
    return sheet


def best(layout, gold):
    routes = layout["routes"]
    for route in routes:
        steps = route["steps"]
        assert route["keys"] == sum(1 + (s["rank"]-1)//5 for s in steps)
        assert route["ok"] == (not steps[-1]["raw"] and "".join(s["commit"] for s in steps) == gold)
    return min((r for r in routes if r["ok"]), key=lambda r: (r["keys"], len(r["steps"]),
               r["steps"][0]["rank"]), default=None)


def stats(rows, live, grades):
    totals, pages, diffs = defaultdict(Counter), [], defaultdict(list)
    for i, r in enumerate(rows):
        gold, key = r["gold"], r["key"]
        for stage in STAGES:
            p = live[i][stage] if i in live else {"base": r[stage]}
            base = p["base"]
            baseline = best(p["layouts"]["base"], gold) if "arms" in p else None
            for arm in ARMS:
                victim = p.get("arms", {}).get(arm)
                after = base
                cnt = Counter(n=1, eligible=int("arms" in p))
                key_delta = 0
                if victim is not None:
                    assert not r["ctx"] and victim in (3, 4)
                    layout = p["layouts"][str(victim+1)]
                    after = layout["page"]
                    assert len(after) == len(base) == 5 and after[victim] == p["prefix"]
                    assert all(after[j] == base[j] for j in range(5) if j != victim)
                    route = best(layout, gold)
                    assert (baseline is None) == (route is None)
                    nominee, = (x for x in layout["routes"] if x["steps"][0]["rank"] == victim+1)
                    label = {-1: "weak", 0: "uncertain", 1: "ok"}
                    cnt.update(changed=1, helped_prefix=int(nominee["ok"]), both_done=int(route is not None),
                               **{"removed_" + label[grades[key][base[victim]]]: 1,
                                  "added_" + label[grades[key][p["prefix"]]]: 1})
                    if route:
                        key_delta = route["keys"] - baseline["keys"]
                        cnt.update(saves=int(key_delta < 0), costs=int(key_delta > 0),
                                   same=int(key_delta == 0), keys_before=baseline["keys"], keys_after=route["keys"])
                    pages.append(dict(source=r["source"], cat=r["cat"], key=key, gold=gold, stage=stage,
                        arm=arm, removed=base[victim], prefix=p["prefix"], at=victim+1,
                        old_prefix_rank=layout["before_rank"], before=baseline, after=route, nominee=nominee))
                for n in (1, 5):
                    for norm in (False, True):
                        match = (lambda t: t.translate(NORMAL)) if norm else (lambda t: t)
                        b = any(match(t) == match(gold) for t in base[:n])
                        a = any(match(t) == match(gold) for t in after[:n])
                        metric = ("norm" if norm else "strict") + str(n)
                        cnt[metric + "_before"] += b
                        cnt[metric + "_after"] += a
                        cnt[metric + "_won"] += a and not b
                        cnt[metric + "_lost"] += b and not a
                assert cnt["norm1_before"] == cnt["norm1_after"]
                for group in (r["source"], r["source"] + ":" + r["cat"]):
                    totals[group, stage, arm].update(cnt)
                if r["source"] == "fresh" and r["cat"] == "literal":
                    # Unchanged order has zero paired difference even without replay.
                    # Unreachable under both layouts contributes no net key savings.
                    diffs[stage, arm].append(key_delta)
    intervals = {}
    for k, d in diffs.items():
        assert len(d) == 40
        rng = np.random.default_rng(20261129)
        boot = rng.choice(d, (20000, len(d)), replace=True).mean(axis=1)
        intervals[" ".join(k)] = list(map(float, (np.mean(d), *np.quantile(boot, [.025, .975]))))
    return dict(counts={" ".join(k): dict(c) for k, c in totals.items()}, pages=pages, paired_keys=intervals)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    ap.add_argument("--marks", type=Path)
    a = ap.parse_args()
    rows, live = load(a.out)
    grades = prior(a.root)
    sheet = sheet_for(rows, live, grades)
    if a.marks:
        for k, v in labels(a.marks, sheet).items():
            grades.setdefault(k, {}).update(v)
        result = stats(rows, live, grades)
        (a.out / "result.json").write_text(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True))
    else:
        raw = json.dumps(sheet, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()
        print("# ballot-sha256", hashlib.sha256(raw).hexdigest())
        print_sheet(sheet)
