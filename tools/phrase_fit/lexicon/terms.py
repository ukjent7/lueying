"""Nominate whole entries from public sources only. No benchmark inputs or decoder output."""

import argparse
import gzip
import hashlib
import json
import re
import struct
import sys
import tarfile
import unicodedata
from collections import Counter, defaultdict
from pathlib import Path, PurePosixPath

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "continuations"))
sys.path.insert(0, str(HERE.parent))
from domain import ZH_PO, docs, translations
from inputs import sha
from train import HAN, PINS, articles

DOMAIN_LIMIT = 96
GENERAL_LIMIT = 128


def original(root):
    path = root / "data/main.pyd"
    assert sha(path) == PINS["main.pyd"]
    data = path.read_bytes()
    magic, n, size = struct.unpack_from("<8sII", data)
    start = 16 + n*14
    assert magic == b"PYD2\0\0\0\1" and len(data) == start + size + n*4
    for o, k, freq, l, m in struct.iter_unpack("<IIIBB", memoryview(data)[16:start]):
        yield data[start+o:start+o+l].decode(), data[start+k:start+k+m].decode(), freq


def reading(word, vocab):
    # If the fewest-piece segmentations disagree (or a constituent's reading isn't
    # dominant), don't fabricate a reading. Count distinct supported syllable strings.
    paths = [(0, {""})]
    for end in range(1, len(word)+1):
        choices = []
        for j in range(end):
            opts = vocab.get(word[j:end])
            if not opts or not paths[j][1]:
                continue
            key, freq = max(opts.items(), key=lambda kv: kv[1])
            keys = [key] if freq >= .90 * sum(opts.values()) else list(opts)
            choices.append((paths[j][0]+1, {f"{a}'{b}".strip("'") for a in paths[j][1] for b in keys}))
        least = min((n for n, _ in choices), default=100)
        paths.append((least, set().union(*(v for n, v in choices if n == least))))
    keys = paths[-1][1]
    return next(iter(keys)) if len(keys) == 1 else None


def source_units(root, family):
    path = root / "target/phrase-continuations-v5" / (family + ".tar.gz")
    pins = json.loads((HERE.parent / "continuations/domain-assets.json").read_text())
    assert sha(path) == pins[family]
    with tarfile.open(path, "r:gz") as tar:
        for m in tar:
            p = PurePosixPath(*PurePosixPath(m.name).parts[1:])
            if not m.isfile() or m.size > 5_000_000:
                continue
            md = p.suffix.lower() in (".md", ".rst") and (len(p.parts) == 1 or p.parts[0] in ("doc", "docs"))
            po = (p.suffix == ".po" and p.stem.lower().replace("-", "_") in ZH_PO
                  and any(d in ("po", "po-conf", "po-properties") for d in p.parts[:-1]))
            if md or po:
                body = tar.extractfile(m).read().decode("utf-8-sig")
                for text in (translations(body) if po else docs(body)):
                    yield po, text.strip()


def flatten(root, vocab):
    path = root / "crates/core/data/s2t_chars.tsv"
    assert sha(path) == "acb0ba52df4bcf36237d9a30ebb6adf5514637789a6345de88dd767bf7a8e5fc"
    inverse = defaultdict(set)
    for l in path.read_text().splitlines():
        s, t = l.split("\t")
        if len(s) == len(t) == 1 and s in vocab and t not in vocab:
            inverse[t].add(s)
    return str.maketrans({t:next(iter(v)) for t,v in inverse.items() if len(v) == 1})


def domain(root, vocab):
    table = flatten(root, vocab)
    stats = {}
    for family in ("weasel", "ibus"):
        units = set()
        for po, unit in source_units(root, family):
            unit = unit.translate(table)
            if unit in units:
                continue
            units.add(unit)
            seen = set()
            for run in HAN.findall(unit):
                for n in range(3, min(5, len(run))+1):
                    for i in range(len(run)-n+1):
                        t = run[i:i+n]
                        if t in vocab or not all(ch in vocab for ch in t):
                            continue
                        d = stats.setdefault(t, dict(n=0, projects=set(), l=set(), r=set(), label=False))
                        d["l"].add(run[i-1] if i else "^")
                        d["r"].add(run[i+n] if i+n < len(run) else "$")
                        d["label"] |= po and unit == t
                        d["projects"].add(family)
                        seen.add(t)
            for t in seen:
                stats[t]["n"] += 1
    rows = []
    for t,d in stats.items():
        if not (d["label"] or (d["n"] >= 2 and min(len(d["l"]), len(d["r"])) >= 2)):
            continue
        key = reading(t, vocab)
        if key:
            rows.append(dict(word=t, key=key, units=d["n"], families=sorted(d["projects"]), label=d["label"]))
    rows.sort(key=lambda v: (-len(v["families"]), -v["units"], -v["label"], v["word"]))
    return rows[:DOMAIN_LIMIT], len(rows)


def counts(units, need):
    result, seen_units = Counter(), set()
    for unit in units:
        unit = unit.strip()
        h = hashlib.sha256(unit.encode()).digest()
        if not unit or h in seen_units:
            continue
        seen_units.add(h)
        hit = set()
        for run in HAN.findall(unit):
            for n in range(3, min(len(run), 5)+1):
                for i in range(len(run)-n+1):
                    t = run[i:i+n]
                    if t in need:
                        hit.add(t)
        result.update(hit)
    return result


def general(root, vocab):
    d = root / "target/phrase-continuations-v5"
    pins = json.loads((HERE.parent / "continuations/assets.json").read_text())
    assert sha(d / "wanxiang.yaml") == pins["wanxiang"] and sha(d / "ted.zh.gz") == pins["ted"]
    wiki = root / "target/phrase-fit-v1/wiki.prefix"
    assert sha(wiki) == PINS["wiki.prefix"]
    lex = {}
    with (d / "wanxiang.yaml").open() as f:
        for line in f:
            fields = line.rstrip().split("\t")
            if len(fields) != 3:
                continue
            w, pronounce, _ = fields
            if not (3 <= len(w) <= 5 and w not in vocab and all(ch in vocab for ch in w) and HAN.fullmatch(w)):
                continue
            # Strip tones but preserve u-umlaut before removing the combining marks.
            p = unicodedata.normalize("NFD", pronounce.lower()).replace("u\u0308", "v")
            syllables = "".join(c for c in p if not unicodedata.combining(c)).split()
            syllables = [{"lue":"lve", "nue":"nve"}.get(s, s) for s in syllables]
            if len(syllables) != len(w) or any(s not in vocab[ch] for ch,s in zip(w, syllables)):
                continue
            key = "'".join(syllables)
            if lex.setdefault(w, key) != key:
                lex[w] = None
    with gzip.open(d / "ted.zh.gz", "rt") as f:
        ted = counts(f, lex)
    survivors = {w for w,n in ted.items() if n >= 2 and lex[w]}
    wik = counts(articles(wiki), survivors)
    rows = [dict(word=w, key=lex[w], wiki=n, ted=ted[w]) for w,n in wik.items() if n >= 2]
    rows.sort(key=lambda v: (-min(v["wiki"],v["ted"]), -sum((v["wiki"],v["ted"])), v["word"]))
    return rows[:GENERAL_LIMIT], len(rows)


def nominations(root, out):
    vocab = defaultdict(dict)
    for w,k,f in original(root):
        vocab[w][k] = f
    d, nd = domain(root, vocab)
    g, ng = general(root, vocab)
    blob = json.dumps(dict(domain=d, general=g, available=[nd,ng]), ensure_ascii=False, sort_keys=True)
    (out / "nominees.json").write_text(blob)
    # Review both sources uniformly, before building experimental dictionaries or
    # viewing held-out keys. Freeze the spellings as well as the row numbers.
    sheet = sorted({(v["word"],v["key"]) for v in d+g},
                   key=lambda p: hashlib.sha256(("lex6:"+"/".join(p)).encode()).digest())
    text = "".join(f"{i}\t{w}\t{k}\n" for i,(w,k) in enumerate(sheet,1))
    (out / "terms.ballot").write_text(text)
    print(f"{len(d)}/{nd} domain, {len(g)}/{ng} general; ballot SHA-256 {sha(out/'terms.ballot')}")


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    a = ap.parse_args()
    nominations(a.root, a.out)
