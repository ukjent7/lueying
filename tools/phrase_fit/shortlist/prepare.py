"""Freeze nomination before judging: four challengers, never four guaranteed page slots."""

import argparse
import hashlib
import json
import sys
from collections import Counter, defaultdict
from functools import lru_cache
from pathlib import Path

PARENT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PARENT / "preferences"))
from features import language_scores
from fit import exchange
from pools import CAP, STAGES, WIDTH, read, stage_data
from train import HAN, PINS, articles, records

DEPTH, EXTRA = 192, 4
ARMS = ("old", "near", "literal", "spread", "witness")
CFG_SHA = "b7ec52fc484a10160bcf775e84a34a2ed16307e2b6bfd06eaa2d16c160e3406f"


def sha(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def scorer(path):
    doc = json.loads(path.read_text())
    canonical = json.dumps(doc, ensure_ascii=False, indent=2, allow_nan=False, sort_keys=True) + "\n"
    assert hashlib.sha256(canonical.encode()).hexdigest() == CFG_SHA
    return doc["light"]


def load_captures(paths):
    rows = []
    for src, path in paths:
        for c in read(path):
            if src == "panel" and c["cat"] != "test":
                continue
            r = dict(src=src, cat=c["cat"], key=c["input"], gold=c["expected"], ctx=c["ctx"])
            for s in STAGES:
                raw = c[s]
                p = stage_data(c, s)
                opts = {}
                if not (c["ctx"] or c["skip"]) and all(v["eval"] for v in raw[:WIDTH]):
                    for i, v in enumerate(raw[:DEPTH]):
                        if not v["eval"]:
                            break  # Keep physical and benchmark slot indices identical.
                        words = v["w"]
                        if (v["eligible"] and len(words) >= 2 and 3 <= len(v["t"]) <= 5
                                and "".join(words) == v["t"]):
                            opts[i] = tuple(words)
                head = list(p["slots"])
                assert head == [i for i in opts if i < WIDTH][:CAP]
                r[s] = {"base": [v["t"] for v in raw if v["eval"]], "opts": opts, "head": head}
            rows.append(r)
    return rows


def annotate(rows, dictionary):
    assert sha(dictionary) == PINS["main.pyd"]
    words = {w for r in rows for s in STAGES for tokens in r[s]["opts"].values() for w in tokens}
    readings = defaultdict(set)
    for word, key in records(dictionary):
        if word in words:
            readings[word].add(key.replace("'", ""))

    @lru_cache(131072)
    def spells(key, tokens):
        tails = {key}
        for w in tokens:
            tails = {s[len(p):] for p in readings[w] for s in tails if s.startswith(p)}
        return "" in tails

    for r in rows:
        for s in STAGES:
            p = r[s]
            p["exact"] = [i for i, w in p["opts"].items() if spells(r["key"], w)]


def frequencies(path, targets):
    assert sha(path) == PINS["wiki.prefix"]
    prefixes = defaultdict(set)
    for t in targets:
        prefixes[t[:2]].add(len(t))
    freq = Counter()
    for article in articles(path):
        seen = set()
        for m in HAN.finditer(article):
            seq = m.group()
            for i in range(len(seq) - 2):
                for n in prefixes.get(seq[i:i+2], ()):
                    t = seq[i:i+n]
                    if len(t) == n and t in targets:
                        seen.add(t)
        freq.update(seen)
    return freq


def nominations(p, df):
    base, opts, head = p["base"], p["opts"], p["head"]
    used = {base[i] for i in head} | set(base[:5])
    rest = []
    for i in opts:
        if i >= 5 and base[i] not in used:
            rest.append(i)
            used.add(base[i])
    exact = set(p["exact"])
    literal = [i for i in rest if i in exact]

    def balance(chosen):
        first = Counter(opts[i][0] for i in head + chosen)
        remaining = set(literal) - set(chosen)
        while remaining and len(chosen) < EXTRA:
            i = min(remaining, key=lambda j: (first[opts[j][0]], j))
            remaining.remove(i)
            chosen.append(i)
            first[opts[i][0]] += 1
        return chosen

    witnessed = [i for i in literal if df[base[i]] >= 2]
    seed = literal[:2]
    extra = [i for i in sorted(witnessed, key=lambda j: (-df[base[j]], j)) if i not in seed]
    return dict(old=[], near=rest[:EXTRA], literal=literal[:EXTRA],
                spread=balance(seed.copy()), witness=balance((seed + extra)[:EXTRA]))


def prepare(root, out):
    v1, v2 = (root / "target" / name for name in ("phrase-fit-v1", "phrase-pref-v2"))
    cfg = scorer(v2 / "frozen.json")
    rows = load_captures([("fresh", out / "fresh.jsonl"), ("panel", v2 / "panel.jsonl"),
                          ("probes", v1 / "probes.jsonl"), ("nightly", v1 / "nightly.jsonl")])
    assert Counter(r["src"] for r in rows) == {"fresh": 64, "panel": 32, "probes": 31, "nightly": 2000}
    annotate(rows, root / "data/main.pyd")
    candidates = {r[s]["base"][i] for r in rows for s in STAGES for i in r[s]["exact"]}
    df = frequencies(v1 / "wiki.prefix", candidates)
    cached, prev = {}, defaultdict(list)
    for r in json.loads((v2 / "features.json").read_text()):
        for s in STAGES:
            p = r[s]
            for i, v in p["features"].items():
                t = p["base"][int(i)]
                if v["lm"]:
                    assert cached.setdefault(t, v["x"][2]) == v["x"][2]
        prev[r["src"], r["split"], r["key"], r["gold"], r["ctx"]].append(r)
    fresh = [r for r in rows if r["src"] == "fresh"]
    assert Counter(r["cat"] for r in fresh) == {"literal": 48, "fuzzy": 12, "context": 4}
    assert not {r["key"] for r in fresh} & {k for _, _, k, _, _ in prev}
    assert not {r["gold"] for r in fresh} & {t for _, _, _, t, _ in prev}
    assert {r["gold"] for r in fresh if r["cat"] != "literal"} <= {
        r["gold"] for r in fresh if r["cat"] == "literal"}
    need = set()
    for r in rows:
        for s in STAGES:
            p = r[s]
            p["extras"] = nominations(p, df)
            for ids in [p["head"], *p["extras"].values()]:
                need.update(p["base"][i] for i in ids)
    fresh_scores = language_scores(need - cached.keys(), root / "target/release/examples/join-evidence",
                                   root / "data/rerank")
    cached.update(fresh_scores)
    for r in rows:
        former = (None if r["src"] == "fresh" else
                  prev[r["src"], r["cat"], r["key"], r["gold"], r["ctx"]].pop(0))
        for s in STAGES:
            p = r[s]
            opts, head, base = p.pop("opts"), p["head"], p["base"]
            exact = set(p["exact"])
            # A candidate's extra competitors cannot change its utility. Use the
            # original comparison group's mean, not the expanded pool's mean.
            groups = defaultdict(set)
            for i in head:
                groups[len(base[i])].add(opts[i])
            center = {}
            for n, group in groups.items():
                values = [cached[t] for w in sorted(group) if (t := "".join(w)) in cached]
                if len(group) >= 2 and values:
                    center[n] = sum(values) / len(values)
            ids = set(head).union(*p["extras"].values())
            p["features"] = {i: {"lm": True, "x": [int(i in exact), len(opts[i])/len(base[i]),
                                    cached[base[i]], cached[base[i]] - center[len(base[i])]]}
                             for i in sorted(ids) if base[i] in cached and len(base[i]) in center}
            if former:
                h = {i: v for i, v in p["features"].items() if i in head}
                old, swaps = exchange(dict(base=base, features=h), "light", cfg)
                check, check_swaps = exchange(former[s], "light", cfg)
                assert swaps == check_swaps and old[:WIDTH] == check, (r["key"], s)
    (out / "capture.json").write_text(json.dumps(rows, ensure_ascii=False, separators=(",", ":")))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("out", type=Path)
    a = parser.parse_args()
    prepare(a.root.resolve(), a.out)
