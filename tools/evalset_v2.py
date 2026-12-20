"""Evaluation task set v2 (fit/hold) generator.  Offline, deterministic.

v1 (spec_v1_clean.split, unchanged) keys every character with the
alphabetically first readings.tsv entry and takes only the first 3..12 Han
match per document.  v2 differs in exactly three ways:

1. Context readings: the Han run that holds the target is segmented with the
   shipped lexicon (base.lyb sections 1/2/4/5/8/9; minimum word count, ties by
   larger summed prior).  Each segment is keyed with its own lexicon reading:
   explicit multi-reading words take their highest-prior stored reading,
   implicit words and single characters take the section-5 primary reading
   (the dictionary's first, i.e. main, reading -- not the alphabetical one).
2. Typing-like fragments: one fragment per document, (start, end) drawn
   jointly over all lexicon-word-aligned spans of 3..12 Han chars inside one
   Han run of the document (so mostly mid-sentence, never cut inside a
   segmented word), weighted by LENGTH_WEIGHTS of the span length.  Left context of the same document is
   recorded in a sidecar (<part>.ctx.jsonl, one line per task row) and is not
   fed to replay yet.
3. Polyphone reachability is a separate group (<part>.poly): the same target
   keyed with one character switched to another common (flag 3) reading.  It
   is meant for any-position recall only and never enters top-1 statistics.

Partition rule is the v1 one: hold iff int(sha256(doc_id), 16) % 5 == 0, so
fit and hold never share a document; targets are deduplicated globally in
sha256(doc_id) order as in v1, which also keeps fit/hold targets disjoint.
"""

import collections
import json
import random
import re
import struct
from pathlib import Path

from build import check, dump, sha

VERSION = "evalset-v2"
DEV = "7e905f161b82d4e5192aa1ebb239b4ded250eb18de431182876159c41c811817"
READINGS = Path("crates/dict/data/readings.tsv")
HAN = re.compile("[一-鿿]+")
MIN_LEN, MAX_LEN, MAX_WORD = 3, 12, 8
# Relative weights of the target length (Han characters).  A design choice:
# typed chunks are mostly a few words; long chunks stay represented.
LENGTH_WEIGHTS = {3: 12, 4: 16, 5: 14, 6: 13, 7: 11, 8: 10, 9: 8, 10: 6, 11: 5, 12: 5}
LEFT_DOC = 64  # characters of raw same-document text kept as left context


class Lexicon:
    def __init__(self, base):
        b = base
        sec = {}
        for i in range(struct.unpack_from("<I", b, 12)[0]):
            k, _, off, ln, cnt, _ = struct.unpack_from("<IIQQII", b, 112 + 32 * i)
            sec[k] = (off, ln, cnt)
        o, _, c = sec[4]
        syl = [None] + [b[o + 8 * i : o + 8 * i + 8].rstrip(b"\0").decode() for i in range(c)]
        o, _, c = sec[5]
        self.chars = collections.defaultdict(list)  # char -> [(syllable, flag)] main first
        for i in range(c):
            ch, sid, flag = struct.unpack_from("<IHH", b, o + 8 * i)
            self.chars[chr(ch)].append((syl[sid], flag))
        o, _, c = sec[2]
        offs = struct.unpack_from("<%dI" % c, b, o)
        po = sec[1][0]
        o9, cur = sec[9][0], sec[8][0]
        self.words = {}  # word -> (prior, readings or None for implicit)
        for i in range(c - 1):
            w = b[po + offs[i] : po + offs[i + 1]].decode()
            v = b[o9 + i]
            if v == 255:
                n = struct.unpack_from("<H", b, cur)[0]
                cur += 2
                rs = []
                for _ in range(n):
                    prior = b[cur + 1]
                    cur += 2
                    ids = struct.unpack_from("<%dH" % len(w), b, cur)
                    cur += 2 * len(w)
                    rs.append((prior, tuple(syl[x] for x in ids)))
                self.words[w] = (max(p for p, _ in rs), rs)
            else:
                self.words[w] = (v, None)
        check(cur == sec[8][0] + sec[8][1], "lexicon reading table")

    def main(self, ch):
        r = self.chars.get(ch)
        return r[0][0] if r else None

    def segment(self, s):
        """Minimum word count, ties by larger summed prior; returns [(i, j)]."""
        n = len(s)
        best = [None] * (n + 1)
        best[0] = (0, 0, None)
        for i in range(n):
            if best[i] is None:
                continue
            cnt, pri, _ = best[i]
            for j in range(i + 1, min(n, i + MAX_WORD) + 1):
                w = s[i:j]
                e = self.words.get(w)
                if e is None and j - i > 1:
                    continue
                score = (cnt + 1, pri - (e[0] if e else 0), i)
                if best[j] is None or score[:2] < best[j][:2]:
                    best[j] = score
        out, j = [], n
        while j:
            i = best[j][2]
            out.append((i, j))
            j = i
        return out[::-1]

    def reading(self, w):
        """Context reading of one segment, or None."""
        e = self.words.get(w)
        if e is not None and e[1] is not None and len(w) > 1:
            main = [self.main(c) for c in w]
            return list(
                max(
                    e[1],
                    key=lambda pr: (pr[0], sum(a == b for a, b in zip(pr[1], main))),
                )[1]
            )
        rs = [self.main(c) for c in w]
        return rs if all(rs) else None


def alternatives(lex, ch, current):
    return [s for s, flag in lex.chars.get(ch, ()) if flag == 3 and s != current]


def split(corpus, root):
    dev = (corpus / "train_clean/dev_calib.jsonl").read_bytes()
    check(sha(dev).hex() == DEV, "dev identity")
    base = (root / "base.lyb").read_bytes()
    lex = Lexicon(base)
    v1read = {
        c: b.split(",")
        for c, a, b in (line.split("\t") for line in READINGS.read_text().splitlines())
    }
    rows = {"fit": [], "hold": []}
    ctx = {"fit": [], "hold": []}
    poly = {"fit": [], "hold": []}
    sources = {}
    seen = set()
    stats = collections.Counter()
    for record in sorted(
        map(json.loads, dev.splitlines()), key=lambda r: sha(r["doc_id"].encode())
    ):
        key = sha(record["doc_id"].encode()).hex()
        part = "hold" if int(key, 16) % 5 == 0 else "fit"
        sources[key[:16]] = record["clean_source"]
        text = record["text"]
        rng = random.Random(sha(b"evalset-v2\0" + record["doc_id"].encode()))
        stats[part + "_docs"] += 1
        spans = []  # (run match, segmentation, word index, end), all word-aligned
        for m in HAN.finditer(text):
            if len(m.group()) < MIN_LEN:
                continue
            seg = lex.segment(m.group())
            for k in range(len(seg)):
                for _, j in seg[k:]:
                    if MIN_LEN <= j - seg[k][0] <= MAX_LEN:
                        spans.append((m, seg, k, j))
        # Joint draw over (start, end): every word boundary can start a typed
        # chunk, the length prior is LENGTH_WEIGHTS; draws without replacement.
        order = []
        weights = [LENGTH_WEIGHTS[j - seg[k][0]] for m, seg, k, j in spans]
        while spans and len(order) < 64:
            x = rng.choices(range(len(spans)), weights=weights)[0]
            order.append(spans[x])
            weights[x] = 0
            if not any(weights):
                break
        for m, seg, k, j in order:
            s = m.group()
            i = seg[k][0]
            target = s[i:j]
            if target in seen:
                continue
            syl = []
            for a, b in seg[k:]:
                if b > j:
                    break
                r = lex.reading(s[a:b])
                if r is None:
                    break
                syl += r
            if len(syl) != len(target) or not all(re.fullmatch("[a-z]+", x) for x in syl):
                continue
            seen.add(target)
            for kind, seq in [("full", syl), ("initial", [x[0] for x in syl])]:
                rows[part].append(
                    [kind, key[:16], "".join(seq), target, str(len("".join(seq[:2])))]
                )
                ctx[part].append(
                    {
                        "kind": kind,
                        "doc": key[:16],
                        "offset": m.start() + i,
                        "run_offset": i,
                        "run_len": len(s),
                        "left_run": s[:i],
                        "left_doc": text[max(0, m.start() + i - LEFT_DOC) : m.start() + i],
                        "right_run": s[j:],
                    }
                )
            # statistics against the v1 keying rule
            old = [v1read.get(c, [""])[0] for c in target]
            stats[part + "_chars"] += len(target)
            stats[part + "_chars_changed"] += sum(a != b for a, b in zip(old, syl))
            stats[part + "_targets_changed"] += old != syl
            stats[part + "_chars_not_main"] += sum(
                x != lex.main(c) for c, x in zip(target, syl)
            )
            # polyphone reachability: switch the first polyphonic char
            for p, (c, x) in enumerate(zip(target, syl)):
                alts = [a for a in alternatives(lex, c, x) if re.fullmatch("[a-z]+", a)]
                if alts:
                    alt = syl[:p] + [alts[0]] + syl[p + 1 :]
                    poly[part].append(
                        ["polyreach", key[:16], "".join(alt), target, str(len("".join(alt[:2])))]
                    )
                    break
            break
    check(
        not ({r[1] for r in rows["fit"]} & {r[1] for r in rows["hold"]}),
        "partition leaked",
    )
    fit_targets = {r[3] for r in rows["fit"]}
    check(fit_targets.isdisjoint(r[3] for r in rows["hold"]), "target overlap")
    (root / "domains.json").write_bytes(
        dump({r[1]: sources[r[1]] for r in rows["hold"] if r[1] in sources})
    )
    manifest = {"version": VERSION, "dev": DEV, "base": sha(base).hex(),
                "readings": sha(READINGS.read_bytes()).hex(), "files": {}}
    for part in ("fit", "hold"):
        for name, data in [
            (part, "".join("\t".join(v) + "\n" for v in rows[part])),
            (part + ".poly", "".join("\t".join(v) + "\n" for v in poly[part])),
            (part + ".ctx.jsonl", "".join(json.dumps(c, ensure_ascii=False) + "\n" for c in ctx[part])),
        ]:
            (root / name).write_text(data)
            manifest["files"][name] = sha((root / name).read_bytes()).hex()
            print(name, data.count("\n"), manifest["files"][name], flush=True)
    manifest["counters"] = dict(sorted(stats.items()))
    (root / "evalset.json").write_bytes(dump(manifest))
