"""Compare evidence-gated layouts on exactly the same frozen full-input selection routes."""

import argparse
import hashlib
import json
import sys
from collections import Counter, defaultdict
from pathlib import Path

from evidence import load_pages
from inputs import HERE, STAGES, sha

sys.path.insert(0, str(HERE.parent / "prefix"))
import report as previous

ARMS = ("layout", "useful", "prose", "supported", "fragment", "corroborated", "fork-supported")
GATED = ARMS[2:]


def proof(f, arm, protect):
    prose = f["wiki"] >= (1 if protect else 2) or f["ted"] >= (1 if protect else 3)
    if arm == "prose":
        return prose
    if arm == "corroborated" and not protect:
        return prose and bool(f["lex"])
    return prose or bool(f["lex"]) or (arm == "fragment" and bool(f["longer"]))


def decision(p, inv, facts, arm):
    fork = p["arms"]["fork3"]
    v = fork if fork is not None else p["arms"]["fifth"]
    if arm == "fork-supported" and fork is None:
        return None, "no-fork", []
    if arm == "layout":
        return v, "layout", []
    victim = p["base"][v]
    if victim.startswith(p["prefix"]):
        return None, "displaces-own-completion", []
    # Only a possible saving relative to a direct whole-string pick. Another
    # segmented route may already be cheaper; the held-out route metric tests that.
    useful = [c for c in inv["picks"] if (c["direct"] is None or
              2 + (c["rank"]-1)//5 < 1 + (c["direct"]-1)//5) and inv["at"] > 5]
    if not useful:
        return None, "no-shorter-route", []
    if arm == "useful":
        return v, "useful", []
    if proof(facts[victim], arm, True):
        return None, "victim-supported", []
    witnesses = [c for c in useful if proof(facts[c["text"]], arm, False)]
    return (v, "witness", witnesses) if witnesses else (None, "unattested", [])


def v4_grades(root):
    old = root / "target/phrase-prefix-v4"
    grades = previous.prior(root)
    # The stored ballot is sorted by input and contains the arm-blind numbered texts.
    old_sheet = {}
    for line in (old / "review.ballot").read_text().splitlines():
        if line and not line.startswith("#"):
            k, *terms = line.split()
            old_sheet[k] = [t.split(":", 1)[1] for t in terms]
    for k, v in previous.labels(HERE.parent / "prefix/review.tsv", old_sheet).items():
        assert not grades.setdefault(k, {}).keys() & v.keys()
        grades[k].update(v)
    return grades


def replay(root, out):
    rows, live, pages = load_pages(root, out)
    facts = json.loads((out / "evidence.json").read_text())["terms"]
    outcomes, need, by_input = [], defaultdict(set), {}
    for i, r in enumerate(rows):
        for s in STAGES:
            p = live[i][s] if i in live else {"base": r[s]}
            base = p["base"]
            before = previous.best(p["layouts"]["base"], r["gold"]) if "layouts" in p else None
            for arm in ARMS:
                v, why, witnesses = (decision(p, pages[i, s][1], facts, arm)
                                      if (i, s) in pages else (None, "not-eligible", []))
                identity = r["key"], r["ctx"], s, arm
                prediction = (v, why, tuple(t["text"] for t in witnesses))
                assert by_input.setdefault(identity, prediction) == prediction, (identity, r["gold"])
                result = dict(id=i, source=r["source"], cat=r["cat"], key=r["key"], gold=r["gold"], stage=s,
                              arm=arm, reason=why, base=base, after=base, cost=None, changed=v is not None)
                if v is not None:
                    layout = p["layouts"][str(v + 1)]
                    after = layout["page"]
                    assert all(a == b for j, (a,b) in enumerate(zip(base, after, strict=True)) if j != v)
                    assert not r["ctx"] and v >= 3 and after[v] == p["prefix"]
                    best = previous.best(layout, r["gold"])
                    assert (best is None) == (before is None)
                    result.update(after=after, prefix=p["prefix"], removed=base[v], pos=v+1,
                                  witnesses=[t["text"] for t in witnesses],
                                  cost=[before["keys"], best["keys"]] if best else None)
                    need[r["key"]].update([*base, after[v], *result["witnesses"]])
                outcomes.append(result)
    previous_grades = v4_grades(root)
    sheet = {k: sorted(terms - previous_grades.get(k, {}).keys(),
                       key=lambda t: hashlib.sha256(("continuations:" + k + ":" + t).encode()).digest())
             for k, terms in sorted(need.items()) if terms - previous_grades.get(k, {}).keys()}
    (out / "outcomes.json").write_text(json.dumps(outcomes, ensure_ascii=False, separators=(",", ":")))
    (out / "ballot.json").write_text(json.dumps(sheet, ensure_ascii=False))
    raw = json.dumps(sheet, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()
    print("# ballot-sha256", hashlib.sha256(raw).hexdigest())
    previous.print_sheet(sheet)


def grade(root, out, marks):
    grades = v4_grades(root)
    for k, scores in previous.labels(marks, json.loads((out / "ballot.json").read_text())).items():
        assert not grades.setdefault(k, {}).keys() & scores.keys()
        grades[k].update(scores)
    totals, changes = defaultdict(Counter), []
    for r in json.loads((out / "outcomes.json").read_text()):
        c = Counter(n=1, changed=int(r["changed"]))
        for width in (1, 5):
            for name, norm in (("strict", lambda t: t), ("norm", lambda t: t.translate(previous.NORMAL))):
                b, a = (any(norm(t) == norm(r["gold"]) for t in r[k][:width]) for k in ("base", "after"))
                m = name + str(width)
                c.update({m+"_base": b, m+"_after": a, m+"_won": a and not b, m+"_lost": b and not a})
        assert c["strict1_base"] == c["strict1_after"]
        if r["changed"]:
            g = grades[r["key"]]
            keep = {-1:"weak", 0:"uncertain", 1:"ok"}
            c["removed_"+keep[g[r["removed"]]]] += 1
            c["added_"+keep[g[r["prefix"]]]] += 1
            c["weak_delta"] += (g[r["prefix"]] == -1) - (g[r["removed"]] == -1)
            c["gold_witness"] += r["gold"] in r["witnesses"]
            if r["witnesses"]:
                classes = [g[t] for t in r["witnesses"]]
                c["has_weak_witness"] += -1 in classes
                c["no_clear_witness"] += 1 not in classes
            if r["cost"]:
                b, a = r["cost"]
                c.update(saved=int(b>a), hurt=int(b<a), net_keys=b-a)
            else:
                c["unfinished"] += 1
            if r["arm"] in GATED:
                changes.append(r)
        for group in (r["source"], r["source"] + ":" + r["cat"]):
            totals[group, r["stage"], r["arm"]].update(c)
    result = dict(counts={" ".join(k):dict(c) for k,c in totals.items()}, changes=changes,
                  provenance={s:sha(out / s) for s in ("inventory.jsonl","evidence.json","fresh.jsonl","outcomes.json")})
    (out / "result.json").write_text(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True))


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    ap.add_argument("--marks", type=Path)
    args = ap.parse_args()
    if args.marks:
        grade(args.root, args.out, args.marks)
    else:
        replay(args.root, args.out)
