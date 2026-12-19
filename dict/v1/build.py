"""Local, quarantined historical inputs. No network or training."""

import hashlib
import itertools
import json
import re
import struct
import sys
from pathlib import Path

sys.path.insert(0, "dict/scripts/experiments")
from pyd4_encode import Reader

inputs = list(
    map(
        Path,
        [
            "../lueying/data/main.pyd4",
            "../lueying/crates/dict/data/readings.tsv",
            "../lueying/dict/wordlists/colloquial.tsv",
            "crates/dict/src/syllables.rs",
            "extensions/shuangpin/layouts.json",
            "../redesign/lab/out/qrich.bin",
            "dict/NOTICE",
            "dict/scripts/experiments/pyd4_encode.py",
            "dict/v1/conflicts.tsv",
        ],
    )
)
pack = struct.pack


def sha(data):
    return hashlib.sha256(data).digest()


def dump(value):
    return json.dumps(
        value, ensure_ascii=False, sort_keys=True, separators=(",", ":")
    ).encode()


def check(ok, what):
    if not ok:
        raise ValueError(what)


def sources():
    return {
        p.name: {
            "url": str(p),
            "version": sha(p.read_bytes()).hex(),
            "collection": "local regression",
            "derivation": "experiment only",
            "distribution": False,
            "attribution": "dict/NOTICE where applicable, upstream batch rights unverified",
            "license": "unverified",
            "quarantine": True,
        }
        for p in inputs
    }


def readings():
    return {
        c: (set(a.split(",")), set(b.split(",")))
        for c, a, b in (line.split("\t") for line in inputs[1].read_text().splitlines())
    }


def facts(out):
    rd = readings()
    r = Reader(inputs[0].read_bytes())
    check(r.end == len(r.blob), "PYD4 end")
    words = {}
    for i, size in enumerate(r.sizes):
        for j in range(size):
            w = r.word(i, j)
            keys = words.setdefault(w, {})
            for k in r.keys(i, j):
                keys[k] = max(keys.get(k, 0), r.freq[r.start[i] + j])
    counts = [
        len(rd),
        sum(len(b) for a, b in rd.values()),
        sum(len(a) for a, b in rd.values()),
        len(words) - len(rd),
        0,
        0,
        0,
        0,
        0,
        0,
        0,
    ]
    extra = {}
    for line in inputs[2].read_text().splitlines():
        if line and not line.startswith("#"):
            w, k = line.split("\t")
            extra.setdefault(w, set()).add(k)
    check(extra.keys() <= words.keys() and rd.keys() <= words.keys(), "missing surface")
    with (out / "facts.tsv").open("w") as f, (out / "diff.tsv").open("w") as diff:
        print(
            "canonical surface script reading tone alignment scope source confidence flags prior".replace(
                " ", "\t"
            ),
            file=f,
        )
        print("surface", "reading", "difference", sep="\t", file=diff)
        for w in sorted(words, key=lambda w: (len(w), w)):
            keys = words[w]

            def emit(k, src, flag, q=0, w=w):
                print(
                    w,
                    w,
                    "Han",
                    k,
                    "unknown",
                    "1:1",
                    "installed",
                    src,
                    "historical",
                    flag,
                    q,
                    sep="\t",
                    file=f,
                )

            for k, q in sorted(keys.items()):
                ss = k.split("'")
                check(len(ss) == len(w), (w, k))
                counts[9] += 1
                counts[4] += int(len(w) > 1)
                flag = "exact"
                for col in (1, 0):
                    bad = [i for i, c in enumerate(w) if ss[i] not in rd[c][col]]
                    if bad:
                        counts[8 - col] += 1
                        counts[6 - col] += int(len(w) > 1)
                        print(
                            w,
                            k,
                            ("outside_full", "outside_norm")[col],
                            *bad,
                            sep="\t",
                            file=diff,
                        )
                        flag = "word_only"
                emit(k, "main.pyd4", flag, q)
            if w in rd:
                for k in sorted(rd[w][0] | rd[w][1]):
                    emit(k, "readings.tsv", "normal" if k in rd[w][1] else "rare")
                    if k not in rd[w][1] or k not in rd[w][0]:
                        print(
                            w,
                            k,
                            "full_only" if k in rd[w][0] else "norm_only",
                            sep="\t",
                            file=diff,
                        )
            for k in sorted(extra.get(w, ())):
                emit(k, "colloquial.tsv", "colloquial")
            counts[10] += sum(
                "'".join(ss) not in keys
                for ss in itertools.product(*(rd[c][0] for c in w))
            )
    names = "chars norm full words multi_pairs norm_missing full_missing norm_missing_all full_missing_all old added"
    result = dict(zip(names.split(), counts))
    print(result, flush=True)
    check(
        counts
        == [8105, 8453, 10931, 600008, 603076, 564, 145, 568, 148, 611529, 1614279],
        result,
    )
    (out / "audit.json").write_bytes(dump(result))
    (out / "ledger.json").write_bytes(
        dump(
            {
                "inputs": sources(),
                "seed": 42,
                "python": sys.version,
                "cleaning": "exact surface, set per column, maximum PYD4 prior",
                "training": False,
            }
        )
    )
    (out / "text.tsv").write_text(
        "document_cluster\tdomain\ttime_slice\ttoken_stream\tboundaries\tweight\n"
    )
    layouts = json.loads(inputs[4].read_bytes())
    syl = set(
        re.findall(
            '"([a-z]+)"',
            inputs[3].read_text().split("pub const SYLLABLES:")[1].split("];")[0],
        )
    )
    syl.update(("lue", "nue"))
    with (out / "channel.tsv").open("w") as f:
        print(
            "layout typed_keys intended_reading alignment edit_trace enabled_rules picked_action confirmed_text outcome confidence_source".replace(
                " ", "\t"
            ),
            file=f,
        )
        for name, d in sorted(layouts.items()):
            for a, b in itertools.product("abcdefghijklmnopqrstuvwxyz", d["finals"]):
                z = d["zero"].get(a, [])
                ends = d["finals"][b]
                opts = (
                    [a + b]
                    + ends
                    + [s for s in z if s in ends]
                    + ([a] if a == b else [])
                )
                opts = [s for s in opts if s in z]
                for end in ends:
                    s = d["initials"].get(a, a) + end
                    opts.append(s.replace("v", "u") if s[0] in "jqxy" else s)
                for s in opts:
                    if s in syl:
                        print(
                            name,
                            a + b,
                            s,
                            "2:1",
                            "none",
                            "off",
                            "none",
                            "-",
                            "clean",
                            "synthetic",
                            sep="\t",
                            file=f,
                        )
                        break
    (out / "vectors.json").write_bytes(
        dump(
            {
                "layout_order": sorted(layouts),
                "initial": {s: s[0] for s in syl},
                "aliases": {"nue": "nve", "lue": "lve", "ü": "v"},
                "boundaries": ["xi'an", "xian", "jiao'se"],
                "fuzzy_off": ["zhei'ge", "chi"],
            }
        )
    )
    (out / "syllables.txt").write_text("\n".join(sorted(syl)))
    return result


schema = {
    int(k): int(s)
    for k, name, s in (
        line.split() for line in Path("dict/v1/schema").read_text().splitlines()
    )
}
specials = pack("<6H", 0, 1, 2, 3, 4, 5)  # padding, EOS, BOS, UNK, digits, English


def punctuation():
    value = json.loads(Path("dict/v1/punctuation.txt").read_bytes())
    check(len(set(value)) == len(value) == 60, "punctuation slots")
    return value


def token_digest(tokens):
    slots = b"".join(
        pack("<II", ord(c), 0x4DC0 + i) for i, c in enumerate(punctuation())
    )
    return sha(tokens + specials + slots + pack("<II", 0xFFFFFFFF, 0x4DFF))


def metadata(out):
    tokens = b"".join(
        pack("<II", ord(c), ord(c) if ord(c) < 65536 else 3) for c in sorted(readings())
    )
    td = token_digest(tokens)
    rd = sha((out / "facts.tsv").read_bytes())
    gen = sha(
        td
        + rd
        + dump(sources())
        + Path("dict/v1/schema").read_bytes()
        + Path("dict/v1/punctuation.txt").read_bytes()
        + Path(__file__).read_bytes()
    )[:16]
    return tokens, gen, td, rd


def container(out, base, sections):
    _, g, t, r = metadata(out)
    offset = 112 + 32 * len(sections)
    directory = bytearray()
    data = bytearray()
    for kind, b in sorted(sections.items()):
        pad = (-offset) % 8
        offset += pad
        data.extend(bytes(pad))
        stride = schema[kind]
        check(len(b) % (stride or 1) == 0, kind)
        directory.extend(
            pack("<IIQQII", kind, 1, offset, len(b), len(b) // (stride or 1), stride)
        )
        data.extend(b)
        offset += len(b)
    head = pack(
        "<4sHHIIQ16s32s32sII",
        b"LYB1" if base else b"LYM1",
        1,
        int(base),
        0x01020304,
        len(sections),
        offset,
        g,
        t,
        r,
        512,
        0,
    )
    return head + directory + data


def base(out):
    rd = readings()
    syl = set((out / "syllables.txt").read_text().splitlines())
    for a, b in rd.values():
        syl.update(a | b)
    with (out / "facts.tsv").open() as f:
        next(f)
        for line in f:
            syl.update(line.split("\t")[3].split("'"))
    ids = {s: i + 1 for i, s in enumerate(sorted(syl))}
    # Prefer the most frequent inherited alignment, breaking ties by ID.
    from collections import Counter

    counts = Counter()
    with (out / "facts.tsv").open() as f:
        next(f)
        for line in f:
            row = line.split("\t")
            if row[7] == "main.pyd4":
                counts.update(zip(row[0], row[3].split("'")))
    primary = {c: min(a, key=lambda t: (-counts[c, t], t)) for c, (a, _) in rd.items()}
    (out / "ids.json").write_bytes(dump(ids))
    table = [
        (ord(c), ids[s], int(s in b) + 2 * int(s in a))
        for c, (a, b) in rd.items()
        for s in a | b
    ]
    views = [
        b"".join(
            pack("<IHH", *row)
            for row in sorted(
                table,
                key=lambda x: (
                    (x[1], x[0]) if k else (x[0], x[1] != ids[primary[chr(x[0])]], x[1])
                ),
            )
        )
        for k in (0, 1)
    ]
    pool = bytearray()
    offsets = bytearray(pack("<I", 0))
    keys = bytearray()
    ko = bytearray()
    segments = []
    exceptions = []
    rules = []
    with (out / "facts.tsv").open() as f:
        next(f)
        for i, (w, group) in enumerate(
            itertools.groupby(
                (line.rstrip().split("\t") for line in f), lambda row: row[0]
            )
        ):
            pool.extend(w.encode())
            offsets.extend(pack("<I", len(pool)))
            seg = (len(w), ord(w[0]))
            if not segments or segments[-1][:2] != seg:
                segments.append((*seg, i))
            records = []
            for row in group:
                if row[7] == "readings.tsv":
                    continue
                ss = row[3].split("'")
                if any(s not in rd[c][0] for s, c in zip(ss, w)):
                    exceptions.append(i)
                check(len(ss) == len(w), "alignment")
                records.append((1 if row[7] == "main.pyd4" else 2, int(row[-1]), ss))
            if (
                len(records) == 1
                and records[0][0] == 1
                and records[0][1] < 255
                and records[0][2] == [primary[c] for c in w]
            ):
                ko.append(records[0][1])
            else:
                ko.append(255)
                keys.extend(pack("<H", len(records)))
                for src, prior, ss in records:
                    keys.extend(
                        pack(f"<BB{len(w)}H", src, prior, *(ids[t] for t in ss))
                    )
    for line in inputs[8].read_text().splitlines():
        w, k = line.split("\t")
        a, b = k.split("'")
        rules.append(pack("<IIII", ord(w[0]), ids[a], ord(w[1]), ids[b]))
    segdata = b"".join(
        pack("<4I", *s, end)
        for s, end in zip(segments, [s[2] for s in segments[1:]] + [i + 1])
    )
    # Parent-before-child syllable trie. State zero is the root.
    states = {"": 0}
    transitions = bytearray()
    for syllable in ids:
        for n in range(1, len(syllable) + 1):
            prefix = syllable[:n]
            if prefix not in states:
                states[prefix] = len(states)
                transitions.extend(
                    pack(
                        "<HHHH",
                        states[prefix[:-1]],
                        ord(prefix[-1]),
                        states[prefix],
                        ids.get(prefix, 0),
                    )
                )
    layouts = sorted(json.loads(inputs[4].read_bytes()))
    pairs = b"".join(
        pack("<BBH", layouts.index(name), 0, ids[s]) + key.encode()
        for name, key, s, *rest in (
            line.split("\t")
            for line in (out / "channel.tsv").read_text().splitlines()[1:]
        )
    )
    return container(
        out,
        True,
        dict(
            enumerate(
                [
                    pool,
                    offsets,
                    metadata(out)[0],
                    b"".join(pack("8s", s.encode()) for s in ids),
                    *views,
                    inputs[4].read_bytes(),
                    keys,
                    ko,
                    segdata,
                    b"".join(pack("<I", i) for i in sorted(set(exceptions))),
                    b"".join(rules),
                    pairs,
                    transitions,
                ],
                1,
            )
        ),
    )


def language(out):
    b = inputs[5].read_bytes()
    n, e = struct.unpack_from("<II", b)
    p = 8 + 65537 * 4
    a = p + 12 * (n + 1)
    check(a + 3 * e == len(b), "qrich length")
    arcs = struct.unpack_from(f"<{e}H", b, a)
    scores = b[a + 2 * e :]
    tokens = bytearray()
    values = bytearray()
    uni = [-10240] * 65536
    start = 0
    for i in range(n):
        end = struct.unpack_from("<I", b, p + 20 + 12 * i)[0]
        for t, v in sorted(zip(arcs[start:end], scores[start:end])):
            tokens.extend(pack("<H", t))
            values.append(v)
            if i == 0:
                uni[t] = -32 * v
        start = end
    return container(
        out,
        False,
        {
            21: b[8:p],
            22: b[p:a],
            23: tokens,
            24: values,
            25: pack("<65536h", *uni),
            26: specials,
            27: b"",
        },
    )


def oracle(out):
    # No segment directory, compiled IDs or conflict state shared with Rust.
    tests = [
        "jiao'se",
        "jue'se",
        "yin'xing",
        "yin'hang",
        "zhei'ge",
        "chi",
        "zhong'qing",
        "yin'le",
        "gei'yu",
        "chang'da",
        "hang'zou",
        "a'gu",
        "jiao'du",
        "lao'ting",
        "gei'bai",
        "ban'gan'bu'ga",
        "mu",
        "en",
        "e",
        "gu'heng",
        "zhei'ge'ge",
        "shi",
        "yi",
        "ni'hao",
        "gu'lu",
        "lao'yue",
        "lao",
        "gei",
        "xi'an",
        "xian",
    ]
    rd = readings()
    words = {}
    with (out / "facts.tsv").open() as f:
        next(f)
        for line in f:
            row = line.split("\t")
            keys = words.setdefault(row[0], set())
            if row[7] != "readings.tsv":
                keys.add(row[3])
    import random

    rng = random.Random(42)
    for w in rng.sample(list(words), 64):
        tests.append(rng.choice(sorted(words[w])))
        tests.append("'".join(rng.choice(sorted(rd[c][0])) for c in w))
    hits = {k: set() for k in tests}
    direct = {}
    for w, keys in words.items():
        for k in keys:
            if k in hits:
                hits[k].add(w)
                direct.setdefault(k, w)
        for ss in itertools.product(*(rd[c][0] for c in w)):
            k = "'".join(ss)
            if k in hits:
                hits[k].add(w)
    with (out / "oracle.tsv").open("w") as f:
        for k, v in hits.items():
            for spelling in [k, "jiaose"] if k == "jiao'se" else [k]:
                print(spelling, direct.get(k, "-"), *sorted(v), sep="\t", file=f)
