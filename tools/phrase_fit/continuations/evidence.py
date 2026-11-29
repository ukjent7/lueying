"""Collect positive evidence for complete engine-produced strings, not for the prefix alone."""

import argparse
import gzip
import hashlib
import json
import re
import sys
from collections import defaultdict
from pathlib import Path

from inputs import HERE, STAGES, data, lines, sha

sys.path.insert(0, str(HERE.parent))
from train import HAN, PINS, articles, records

LEX = ("main", "wanxiang", "ext", "tencent")


def load_pages(root, out):
    rows, live = data(root, out, True)
    inventories = {(x["key"], x["prefix"]): x for x in lines(out / "inventory.jsonl")}
    expected = {(x["key"], x[s]["prefix"]) for x in live.values() for s in STAGES if "prefix" in x[s]}
    assert set(inventories) == expected and len(expected) == len(lines(out / "inventory.jsonl"))
    pages = {}
    for i, r in enumerate(rows):
        for stage in STAGES:
            p = live[i][stage] if i in live else {"base": r[stage]}
            if stage in r:
                assert r[stage] == p["base"]
            if "prefix" not in p:
                continue
            l = p["layouts"]["base"]
            route, = (x for x in l["routes"] if x["steps"][0]["rank"] == l["at"])
            inventory = inventories[r["key"], p["prefix"]][stage]
            assert (route["steps"][0]["commit"], route["steps"][0]["raw"], route["tail"], l["at"]) == (
                p["prefix"], inventory["raw"], inventory["first"], inventory["at"])
            assert all(t["text"].startswith(p["prefix"]) and 1 <= t["rank"] <= 10 for t in inventory["picks"])
            pages[i, stage] = (p, inventory)
    return rows, live, pages


def lexicon(path):
    with path.open() as f:
        for line in f:
            if line.strip() == "...":
                break
        else:
            raise ValueError(f"not a Rime dictionary: {path.name}")
        for line in f:
            word, sep, _ = line.partition("\t")
            if sep and HAN.fullmatch(word):
                yield word


def collect(root, out, pins):
    rows, _, pages = load_pages(root, out)
    # Neither gold nor a suffix selected by the simulated gold-aware typist is a query.
    terms = {t for p, inv in pages.values() for t in [*p["base"], *(c["text"] for c in inv["picks"])]}
    paths = {k: out / v for k, v in (
        ("ted", "ted.zh.gz"), ("wanxiang", "wanxiang.yaml"), ("ext", "ext.yaml"), ("tencent", "tencent.yaml"))}
    paths.update(main=root / "data/main.pyd", wiki=root / "target/phrase-fit-v1/wiki.prefix")
    actual = {k: sha(path) for k, path in paths.items()}
    assert actual == {**pins, "main": PINS["main.pyd"], "wiki": PINS["wiki.prefix"]}, actual
    facts = {t: dict(lex=[], longer={}, wiki=0, ted=0) for t in sorted(terms)}
    sizes, snippets = {}, defaultdict(dict)
    for k in LEX:
        entries = (w for w, _ in records(paths[k])) if k == "main" else lexicon(paths[k])
        longer = defaultdict(set)
        n = 0
        for w in entries:
            n += 1
            if w in facts and k not in facts[w]["lex"]:
                facts[w]["lex"].append(k)
            for extra in (1, 2):
                if len(w) > extra and w[:-extra] in facts and HAN.fullmatch(w):
                    longer[w[:-extra]].add(w)
        for t, more in longer.items():
            facts[t]["longer"][k] = sorted(more)[:4]
        sizes[k] = n
        assert n > 10_000, (k, n)

    # Overlapping hits matter (e.g. a longer lexical head inside another matched form).
    # A small trie keyed by the first two characters avoids a corpus x vocabulary scan.
    table = defaultdict(set)
    for t in terms:
        table[t[:2]].add(len(t))

    def scan(k, units):
        seen_units = set()
        for unit in units:
            unit = unit.strip()
            digest = hashlib.sha256(unit.encode()).digest()
            if not unit or digest in seen_units:
                continue
            seen_units.add(digest)
            seen = set()
            for m in HAN.finditer(unit):
                run = m.group()
                for i in range(len(run) - 2):
                    for n in table.get(run[i:i+2], ()):
                        t = run[i:i+n]
                        if len(t) != n or t not in facts or t in seen:
                            continue
                        seen.add(t)
                        facts[t][k] += 1
                        if k not in snippets[t]:
                            at = m.start() + i
                            snippets[t][k] = unit[max(0, at-12):at+n+12]
        sizes[k] = len(seen_units)
        assert sizes[k] > 10_000

    scan("wiki", articles(paths["wiki"]))
    with gzip.open(paths["ted"], "rt") as f:
        scan("ted", f)
    (out / "evidence.json").write_text(json.dumps(dict(sizes=sizes, terms=facts, sha=actual),
                                                   sort_keys=True, ensure_ascii=False))
    (out / "context-examples.json").write_text(json.dumps(snippets, sort_keys=True, ensure_ascii=False))
    print(f"{len(terms)} distinct forms across {len(pages)} eligible first pages; units:", sizes)


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    a = ap.parse_args()
    collect(a.root, a.out, json.loads(HERE.joinpath("assets.json").read_text()))
