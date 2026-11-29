"""Read an existing IME's word ARPA, not its dictionary or candidate order."""

import argparse
import hashlib
import json
import math
import tarfile
from collections import defaultdict
from pathlib import Path

from replay import REFERENCE_WINDOW, eligible, read_cases
from train import records

SHA = "06808333b9173e5374cf2cb5afc12d08f5625bf9abb536489cac376fc05f2e7f"


def load(path, queries):
    with path.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != SHA:
            raise ValueError("unexpected ARPA revision")
    need = {t.encode() for pair in queries for t in pair}
    terms, edges, declared = {}, {}, {}
    processed = [0, 0, 0]
    with tarfile.open(path, "r|zst") as tar:
        for member in tar:
            if Path(member.name).name != "lm_sc.arpa" or not member.isfile():
                continue
            stream = tar.extractfile(member)
            section = 0
            for line in stream:
                row = line.strip()
                if not row:
                    continue
                if row.startswith(b"ngram "):
                    n, count = row[6:].split(b"=")
                    declared[int(n)] = int(count)
                elif row.startswith(b"\\"):
                    if row in (b"\\end\\", b"\\3-grams:"):
                        break
                    section = {b"\\1-grams:": 1, b"\\2-grams:": 2}.get(row, 0)
                elif section:
                    processed[section] += 1
                    fields = row.split()
                    if fields[1] not in need:
                        continue
                    if section == 1:
                        terms[fields[1].decode()] = (float(fields[0]), float(fields[2]) if len(fields)>2 else 0)
                    elif fields[2] in need:
                        pair = fields[1].decode(), fields[2].decode()
                        if pair in queries:
                            edges[pair] = float(fields[0])
            break
    assert processed[1:] == [declared[1], declared[2]]
    result = {}
    for a, b in queries:
        if a not in terms or b not in terms:
            continue
        direct = (a, b) in edges
        # ARPA stores base-10 log probabilities. A missing bigram backs off to
        # the left unigram's backoff weight plus the right unigram probability.
        diff = edges[a, b] - terms[b][0] if direct else terms[a][1]
        result[a + " " + b] = [direct, math.log(10) * diff]
    return declared, result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("dictionary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("captures", type=Path, nargs="+")
    args = parser.parse_args()
    # Diagnostic junctions are not training data and never affect another pair.
    pairs = {("猴", "爬树"), ("猴", "摘桃"), ("候选", "窗")}
    for path in args.captures:
        for c in read_cases(path):
            if not c["ctx"] and not c["skip"]:
                for stage in ("engine", "settled"):
                    pairs.update(tuple(i["w"]) for i in c[stage][:REFERENCE_WINDOW] if eligible(i))
    sizes, scores = load(args.archive, pairs)
    selected = {t for pair in pairs for t in pair}
    readings = defaultdict(set)
    for word, key in records(args.dictionary):
        if word in selected:
            readings[word].add(key.replace("'", ""))
    args.output.write_text(json.dumps({"arpa": sizes, "scores": scores,
        "readings": {w: sorted(s) for w, s in readings.items()}}, ensure_ascii=False))
    print(sizes, f"{len(scores)}/{len(pairs)} pairs have both words in vocabulary")
