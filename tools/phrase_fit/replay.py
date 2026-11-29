"""Frozen-pool experiment; never drop a candidate or read a user profile."""

import argparse
import json
import math
import sqlite3
from collections import Counter, defaultdict
from functools import cache
from pathlib import Path

WINDOW = 8
REFERENCE_WINDOW = 32
PAGE = 5
NORMALIZE = str.maketrans({"她": "他", "它": "他", "得": "的", "地": "的"})


class Model:
    def __init__(self, db, neural=None, reference=None, masked=None):
        self.db = db
        self.neural = neural
        self.reference = reference
        self.masked = masked
        self.ids = dict(db.execute("select word,id from words"))
        self.groups = defaultdict(list)
        for word, g in db.execute("select word,class from senses"):
            self.groups[word].append(g)
        self.marginals = {}
        for table in ("ww", "cw", "cc"):
            left, right = (dict(db.execute(f"select id,n from {table}_{dim}")) for dim in "lr")
            assert sum(left.values()) == sum(right.values()) > 0
            self.marginals[table] = left, right, sum(left.values())

    @cache
    def evidence(self, table, l, r):
        left, right, total = self.marginals[table]
        exp = left.get(l, 0) * right.get(r, 0) / total
        row = self.db.execute(f"select n from {table} where l=? and r=?", (l, r)).fetchone()
        obs = row[0] if row else 0
        # Two pseudo-observations on each side pull ratios towards independence.
        # Absence alone says nothing if there were few opportunities for the pair.
        ratio = (obs + 2) / (exp + 2)
        verdict = -1 if exp >= 6 and ratio < 0.5 else 1 if obs >= 2 and ratio >= 0.5 else 0
        return verdict, obs, exp

    @cache
    def weak(self, arm, a, b):
        if arm == "boundary":
            return self.neural.get((a, b), 0.0) < -math.log(2)
        if arm == "arpa":
            return self.reference["scores"].get(a + " " + b, (False, 0))[1] < -math.log(2)
        if arm == "masked":
            return max(self.masked.get(a + " " + b, (0, 0))) < -math.log(2)
        i, j = self.ids.get(a), self.ids.get(b)
        exact = self.evidence("ww", i, j)[0]
        if exact or arm == "word":
            return exact == -1
        # Polysemy is a reason to abstain: require every possible reading of
        # the left word to look weak, and never choose a convenient bad sense.
        def weak_class(g):
            specific = self.evidence("cw", g, j)[0]
            if specific:
                return specific == -1
            senses = self.groups.get(b, ())
            return bool(senses) and all(self.evidence("cc", g, h)[0] == -1 for h in senses)

        senses = self.groups.get(a, ())
        return bool(senses) and all(weak_class(g) for g in senses)


def eligible(c):
    return c["eligible"] and len(c["w"]) == 2 and 3 <= len(c["t"]) <= 5


def promote_alternatives(case, items, model, arm):
    if arm == "base" or case["ctx"] or case["skip"]:
        return items
    if arm in ("rescue", "masked-rescue"):
        leading = items[:REFERENCE_WINDOW]
        slots = [i for i, c in enumerate(leading) if eligible(c)]
        if not all(c["eval"] for c in leading):
            return items
        def priority(i):
            a, b = leading[i]["w"]
            direct, lift = model.reference["scores"].get(a + " " + b, (False, 0.0))
            if arm == "masked-rescue":
                direct = a + " " + b in model.masked
                lift = min(model.masked.get(a + " " + b, (0, 0)))
            readings = model.reference["readings"]
            exact = any(case["input"] == x + y for x in readings.get(a, ()) for y in readings.get(b, ()))
            gain = min(math.log(16), lift) if direct and exact and lift >= math.log(4) else 0.0
            return math.log1p(i) - gain
        ordered = sorted(slots, key=priority)
        out = items.copy()
        for slot, winner in zip(slots, ordered, strict=True):
            out[slot] = items[winner]
        return out
    leading = items[:WINDOW]
    if not all(c["eval"] for c in leading):
        return items
    return sorted(leading, key=lambda c: eligible(c) and model.weak(arm, *c["w"])) + items[WINDOW:]


def read_cases(path):
    with path.open() as f:
        for line in f:
            yield json.loads(line)


def order(items):
    return [c["t"] for c in items if c["eval"]]


def evaluate(model, path, detail, labels, arms):
    totals, changes = Counter(), []
    for case in read_cases(path):
        cat, gold = case["cat"], case["expected"]
        weak = labels.get(case["input"]) if not case["ctx"] else None
        for stage in ("engine", "settled"):
            items = case[stage]
            base = order(items)
            for arm in arms:
                result = promote_alternatives(case, items, model, arm)
                texts = order(result)
                width = REFERENCE_WINDOW if arm.endswith("rescue") else WINDOW
                assert Counter(texts[:width]) == Counter(base[:width]) and texts[width:] == base[width:]
                for group in ("all", cat):
                    key = (stage, arm, group)
                    totals[key, "n"] += 1
                    for k in (1, PAGE):
                        p, q = base[:k], texts[:k]
                        for metric, norm in [("strict", False), ("norm", True)]:
                            if norm:
                                a = any(t.translate(NORMALIZE) == gold.translate(NORMALIZE) for t in p)
                                b = any(t.translate(NORMALIZE) == gold.translate(NORMALIZE) for t in q)
                            else:
                                a, b = gold in p, gold in q
                            totals[key, f"{metric}{k}"] += b
                            totals[key, f"{metric}{k}+"] += b and not a
                            totals[key, f"{metric}{k}-"] += a and not b
                    totals[key, "page_changed"] += texts[:PAGE] != base[:PAGE]
                    if weak is not None:
                        totals[key, "labeled_pages"] += 1
                        totals[key, "weak_slots"] += sum(t in weak for t in texts[:PAGE])
                if detail or texts[:PAGE] != base[:PAGE]:
                    changes.append(dict(arm=arm, stage=stage, cat=cat, input=case["input"],
                                        context=case["ctx"], target=gold, before=base[:PAGE],
                                        after=texts[:PAGE], rank=texts.index(gold)+1 if gold in texts else None))
    rollup = {" ".join(key): {m: totals[key, m] for k, m in totals if k == key}
              for key, metric in totals if metric == "n"}
    return {"counts": rollup, "pages": changes}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("database", type=Path)
    parser.add_argument("capture", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--all-pages", action="store_true")
    parser.add_argument("--neural", type=Path)
    parser.add_argument("--reference", type=Path)
    parser.add_argument("--masked", type=Path)
    parser.add_argument("--labels", type=Path)
    parser.add_argument("--arms", nargs="+", help="only evaluate these configured arms")
    args = parser.parse_args()
    db = sqlite3.connect(f"{args.database.resolve().as_uri()}?mode=ro", uri=True)
    neural = None
    if args.neural:
        neural = {}
        for line in args.neural.read_text().splitlines():
            a, b, adj, broken, iso = line.split("\t")
            neural[a, b] = float(adj) - min(float(broken), float(iso))
    labels = {}
    if args.labels:
        for line in args.labels.read_text().splitlines():
            if line and not line.startswith("#"):
                key, _, words = line.partition("\t")
                labels[key] = set(words.split())
    reference = json.loads(args.reference.read_text()) if args.reference else None
    masked = json.loads(args.masked.read_text()) if args.masked else None
    if masked is not None and reference is None:
        parser.error("--masked needs --reference for the same exact-reading guard")
    configured = ["base", "word", "class"]
    if neural is not None:
        configured.append("boundary")
    if reference is not None:
        configured += ["arpa", "rescue"]
    if masked is not None:
        configured += ["masked", "masked-rescue"]
    if args.arms and set(args.arms) - set(configured):
        parser.error("requested arms require their matching --neural/--reference/--masked assets")
    report = evaluate(Model(db, neural, reference, masked), args.capture, args.all_pages, labels,
                      args.arms or configured)
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    for k, row in sorted(report["counts"].items()):
        if k.endswith(" all"):
            print(k, row)
