"""Count directed word junctions in an independent, pinned Wikipedia sample."""

import argparse
import hashlib
import json
import re
import sqlite3
import struct
import zipfile
from collections import Counter, defaultdict
from pathlib import Path

HAN = re.compile(r"[\u3400-\u4dbf\u4e00-\u9fff]+")
PINS = {
    "wiki.prefix": "44e7a7fc22672858cbfdac31884148d59c4bf96c1023fa6750895b1f5115f300",
    "cow.tab": "379fd2e41d3e1395f9f27cf23a39c6181849ffb4020c14a07ed2a4d4dd651122",
    "wordnet.zip": "cbda5ea6eef7f36a97a43d4a75f85e07fccbb4f23657d27b4ccbc93e2646ab59",
    "main.pyd": "1f52f2f218c08514eaca323c76c16a2a87b00681309eed06c6f1e9276d08d85d",
}


def records(path):
    data = path.read_bytes()
    magic, n, size = struct.unpack_from("<8sII", data)
    start = 16 + 14 * n
    assert magic == b"PYD2\0\0\0\1" and len(data) == start + size + 4 * n
    for off, key, _, length, nkey in struct.iter_unpack("<IIIBB", memoryview(data)[16:start]):
        yield (data[start + off:start + off + length].decode(),
               data[start + key:start + key + nkey].decode())


def classes(cow, wn):
    lex = {}
    with zipfile.ZipFile(wn) as z:
        for pos, name in zip("nvar", ("noun", "verb", "adj", "adv"), strict=True):
            for line in z.read("wordnet/data." + name).splitlines():
                if line[:1].isdigit():
                    synset, group, _ = line.split(maxsplit=2)
                    lex[synset.decode() + "-" + pos] = int(group)
    result = defaultdict(set)
    for line in cow.read_text().splitlines():
        if line.startswith("#"):
            continue
        synset, rel, word = line.split("\t")
        if rel == "cmn:lemma" and synset in lex:
            result[word].add(lex[synset])
    return result


def articles(path):
    # This revision is a pretty-printed array with a single JSON string on each
    # completion line. Discard only the incomplete line at the byte-range boundary.
    with path.open("rb") as stream:
        for line in stream:
            if not line.endswith(b"\n"):
                break
            prefix = b'"completion": '
            line = line.lstrip()
            if line.startswith(prefix):
                yield json.loads(line[len(prefix):].rstrip().removesuffix(b","))


def segment(text, vocab):
    at = 0
    while at < len(text):
        for end in range(min(at + 8, len(text)), at + 1, -1):
            if text[at:end] in vocab:
                break
        else:
            end = at + 1
        yield text[at:end]
        at = end


def train(root, dictionary):
    assets = [root / name for name in ("wiki.prefix", "cow.tab", "wordnet.zip")] + [dictionary]
    destination = root / "counts.sqlite"
    if destination.exists():
        raise FileExistsError(f"choose a new output directory: {destination}")
    sha = {}
    for p in assets:
        with p.open("rb") as f:
            sha[p.name] = hashlib.file_digest(f, "sha256").hexdigest()
    if sha != PINS:
        raise ValueError(f"unexpected training inputs: {sha}")
    vocab = {w for w, _ in records(dictionary)}
    groups = classes(root / "cow.tab", root / "wordnet.zip")
    ids = {}
    left, right, pairs = Counter(), Counter(), Counter()
    docs = chars = 0
    for article in articles(root / "wiki.prefix"):
        docs += 1
        for run in HAN.findall(article):
            chars += len(run)
            prev = None
            for word in segment(run, vocab):
                token = ids.setdefault(word, len(ids))
                if prev is not None:
                    left[prev] += 1
                    right[token] += 1
                    pairs[prev, token] += 1
                prev = token
    total = left.total()
    assert docs > 100 and total == right.total() == pairs.total() and total > 100_000

    # Train class evidence on unambiguous labels only. Marginals for each table
    # come from exactly its own population, not from all corpus tokens.
    group = {i: next(iter(groups[w])) for w, i in ids.items() if len(groups.get(w, ())) == 1}
    cw, cc = Counter(), Counter()
    for (l, r), count in pairs.items():
        if l in group:
            cw[group[l], r] += count
            if r in group:
                cc[group[l], group[r]] += count

    db = sqlite3.connect(destination)
    try:
        db.execute("create table meta (name text primary key, value text)")
        metrics = dict(documents=docs, han_chars=chars, junctions=total, vocab=len(ids),
                       distinct_pairs=len(pairs), files=sha)
        db.executemany("insert into meta values (?, ?)",
                       ((k, json.dumps(v)) for k, v in metrics.items()))
        db.execute("create table words (word text primary key, id integer)")
        db.executemany("insert into words values (?, ?)", ids.items())
        db.execute("create table senses (word text, class integer, primary key(word,class))")
        db.executemany("insert into senses values (?, ?)",
                       ((w, g) for w, senses in groups.items() for g in senses))
        for name, pairs_table in [("ww", pairs), ("cw", cw), ("cc", cc)]:
            db.execute(f"create table {name} (l integer,r integer,n integer,primary key(l,r)) without rowid")
            db.executemany(f"insert into {name} values (?,?,?)",
                           ((l, r, n) for (l, r), n in pairs_table.items()))
            for dim in ("l", "r"):
                db.execute(f"create table {name}_{dim} (id integer primary key,n integer)")
                db.execute(f"insert into {name}_{dim} select {dim},sum(n) from {name} group by {dim}")
        db.commit()
        print(json.dumps(metrics, indent=2))
    finally:
        db.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dir", type=Path)
    parser.add_argument("dictionary", type=Path)
    args = parser.parse_args()
    train(args.dir, args.dictionary)
