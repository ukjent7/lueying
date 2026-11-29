"""Materialize isolated v6 dictionaries. This step has no access to evaluation rows."""

import argparse
import json
import struct
from pathlib import Path

from terms import HERE, PINS, original, sha


def pack(rows):
    rows = sorted(rows, key=lambda r: (r[1], -r[2], r[0]))
    blob, rec = bytearray(), bytearray()
    last, ko = None, 0
    for word, key, freq in rows:
        w, k = word.encode(), key.encode()
        wo = len(blob)
        blob.extend(w)
        if key != last:
            ko, last = len(blob), key
            blob.extend(k)
        rec.extend(struct.pack("<IIIBB", wo, ko, freq, len(w), len(k)))
    order = sorted(range(len(rows)), key=lambda i: "".join(s[0] for s in rows[i][1].split("'")))
    return struct.pack("<8sII", b"PYD2\0\0\0\1", len(rows), len(blob))+rec+blob+struct.pack(f"<{len(order)}I", *order)


def materialize(root, out):
    assert out.resolve() != (root/"data").resolve()
    ballot = out / "terms.ballot"
    marks = (HERE/"term-review.txt").read_text().splitlines()
    assert f"# ballot-sha256 {sha(ballot)}" in marks
    sheet = [l.split("\t") for l in ballot.read_text().splitlines()]
    selected = set()
    for l in marks:
        if not l or l.startswith("#"):
            continue
        for idx in map(int, l.split()):
            assert 1 <= idx <= len(sheet) and (pair := tuple(sheet[idx-1][1:])) not in selected
            selected.add(pair)
    nominations = json.loads((out/"nominees.json").read_text())
    parts = {k: sorted((x["word"], x["key"]) for x in nominations[k] if (x["word"], x["key"]) in selected)
             for k in ("domain", "general")}
    assert set(parts["domain"]) | set(parts["general"]) == selected
    base = list(original(root))
    assert pack(base) == (root/"data/main.pyd").read_bytes()
    old_words = {w for w,_,_ in base}
    assert not old_words & {w for w,_ in selected}
    meta = {}
    for arm, extras in [*parts.items(), ("combined", sorted(selected))]:
        path = out / (arm + ".pyd")
        path.write_bytes(pack(base + [(w,k,1) for w,k in extras]))
        meta[arm] = dict(entries=extras, n=len(extras), extra_bytes=path.stat().st_size-(root/"data/main.pyd").stat().st_size,
                         sha=sha(path))
    meta["base_sha"] = PINS["main.pyd"]
    (out/"dictionary.json").write_text(json.dumps(meta, ensure_ascii=False, indent=2))
    print({a:(meta[a]["n"], meta[a]["extra_bytes"]) for a in ("domain","general","combined")})


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    a = ap.parse_args()
    materialize(a.root, a.out)
