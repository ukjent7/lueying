"""Offline development only. Freeze the source base before moving to the corpus host."""

import argparse
import collections
import json
import os
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

sys.path.insert(0, "dict/v1")
import build
import faults
import release as rel
from build import check, dump, sha, specials

DEV = "7e905f161b82d4e5192aa1ebb239b4ded250eb18de431182876159c41c811817"
PROVENANCE = "09ee4a5a30bc6f688e0d685f94e86091f781f62a2082a508e187cb5fd7eeaba5"
READINGS = Path("crates/dict/data/readings.tsv")


def split(corpus, root, version="v1"):
    """Write the fit/hold task files.  v1 is frozen byte-for-byte; v2 lives in
    tools/evalset_v2.py (context readings, typing-like fragments, separate
    polyphone reachability group)."""
    if version == "v2":
        import evalset_v2

        return evalset_v2.split(corpus, root)
    check(version == "v1", "unknown evalset version")
    dev = (corpus / "train_clean/dev_calib.jsonl").read_bytes()
    check(sha(dev).hex() == DEV, "dev identity")
    readings = {
        c: b.split(",")
        for c, a, b in (line.split("\t") for line in READINGS.read_text().splitlines())
    }
    rows = {"fit": [], "hold": []}
    sources = {}
    seen = set()
    for record in sorted(
        map(json.loads, dev.splitlines()), key=lambda r: sha(r["doc_id"].encode())
    ):
        key = sha(record["doc_id"].encode()).hex()
        part = "hold" if int(key, 16) % 5 == 0 else "fit"
        sources[key[:16]] = record["clean_source"]
        for target in re.findall("[一-鿿]{3,12}", record["text"]):
            if target in seen or not all(
                c in readings and readings[c][0] for c in target
            ):
                continue
            seen.add(target)
            syllables = [readings[c][0] for c in target]
            if not all(re.fullmatch("[a-z]+", s) for s in syllables):
                continue
            for kind, seq in [
                ("full", syllables),
                ("initial", [s[0] for s in syllables]),
            ]:
                rows[part].append(
                    [kind, key[:16], "".join(seq), target, str(len("".join(seq[:2])))]
                )
            break
    rows["hold"] = rows["hold"][:800]
    fit_targets = {row[3] for row in rows["fit"]}
    for line in Path("dicts/eval-clean-extra.tsv").read_text().splitlines():
        if line and not line.startswith("#"):
            raw, target = line.split("\t")[:2]
            if (
                target not in fit_targets
                and raw.isalpha()
                and raw.isascii()
                and 3 <= len(target)
                and len(raw) <= 80
            ):
                rows["hold"].append(["migration", "local", raw, target, "-"])
    for raw, target in [
        ("yinhang", "银行"),
        ("jiaose", "角色"),
        ("chongqing", "重庆"),
        ("yinyue", "音乐"),
        ("zhangda", "长大"),
        ("chongfu", "重复"),
        ("hangye", "行业"),
        ("kuaile", "快乐"),
        ("changdu", "长度"),
        ("xingwei", "行为"),
    ]:
        rows["hold"].append(["poly", "manual", raw, target, "-"])
    check(
        not ({r[1] for r in rows["fit"]} & {r[1] for r in rows["hold"]}),
        "partition leaked",
    )
    (root / "domains.json").write_bytes(
        dump({r[1]: sources[r[1]] for r in rows["hold"] if r[1] in sources})
    )
    check(fit_targets.isdisjoint(r[3] for r in rows["hold"]), "target overlap")
    for part, lines in rows.items():
        (root / part).write_text("".join("\t".join(v) + "\n" for v in lines))
        print(part, len(lines), sha((root / part).read_bytes()).hex(), flush=True)


def sections(data):
    for i in range(struct.unpack_from("<I", data, 12)[0]):
        k, _, off, size = struct.unpack_from("<IIQQ", data, 112 + 32 * i)
        yield k, memoryview(data)[off : off + size]


def extend(data, extra):
    n = struct.unpack_from("<I", data, 12)[0]
    shift = len(extra) * 32
    start = 112 + n * 32
    out = bytearray(data[:start] + bytes(shift) + data[start:])
    for i in range(n):
        p = 120 + 32 * i
        struct.pack_into("<Q", out, p, struct.unpack_from("<Q", data, p)[0] + shift)
    for k, payload in sorted(extra.items()):
        out.extend(bytes(-len(out) % 8))
        struct.pack_into(
            "<IIQQII", out, start, k, 0, len(out), len(payload), len(payload), 0
        )
        start += 32
        out.extend(payload)
    struct.pack_into("<IQ", out, 12, n + len(extra), len(out))
    return bytes(out)


def pair(args, extra):
    check(not (args.bundle and args.phrase_model), "cannot mix neural and phrase components")
    root = args.root
    seed = json.loads((root / "seed.json").read_bytes())
    base = (root / rel.BASE).read_bytes()
    check(rel.describe(base) == seed["files"][rel.BASE], "source base")
    rel.validate("base", base)
    src = args.corpus / "models/clean_v1"
    provenance = (src / "provenance.json").read_bytes()
    check(sha(provenance).hex() == PROVENANCE, "training record")
    info = json.loads(provenance)
    lm = (src / f"language_clean_{args.clean}.lym").read_bytes()
    model = info[args.clean]
    check(
        sha(lm).hex() == model["sha256"]
        and lm[40:72].hex() == model["token_digest"]
        and sha(READINGS.read_bytes()) == lm[72:104]
        and seed["reading_source"] == lm[72:104].hex()
        and base[72:104].hex() == seed["reading"],
        "training export",
    )
    rel.validate("language", lm)
    scalar = bytes(dict(sections(base))[3])
    td = build.token_digest(scalar)
    check(
        sha(scalar + specials) == lm[40:72]
        and base[40:72] in (lm[40:72], td)
        and info["punctuation_from_4dc0"] == build.punctuation()
        and info["other_punctuation"] == "4dff",
        "tokens",
    )
    lm = extend(lm, extra)
    packaging = sha(Path(__file__).read_bytes())
    gen = sha(
        sha(base) + sha(lm) + td + sha(dump(seed)) + (packaging if extra else b"")
    )[:16]
    header = gen + td + base[72:104]
    files = {
        name: b[:24] + header + b[104:] for name, b in [(rel.BASE, base), (rel.LM, lm)]
    }
    is_neural = 30 in extra
    is_margin = 29 in extra and struct.unpack_from("<4f", extra[29], 40) == LADDER
    check(seed["experimental"] is True and seed["release_allowed"] is False,
          "clean packaging accepts only experimental seeds")
    seed.update(
        generation=gen.hex(),
        token=td.hex(),
        files={k: rel.describe(v) for k, v in files.items()},
        compatibility="v1-clean-bmp",
        training=PROVENANCE,
        source_model=model["sha256"],
        thresholds="neural-lyc1" if is_neural else "stat-ladder2048-lyc1",
        components={str(k): rel.describe(v) for k, v in extra.items()},
        description="Development only, no blind or human quality evidence",
        retraining_required=False,
        calibration_id=extra[29][8:40].hex() if 29 in extra else None,
        calibration_source=DEV if (not is_neural or is_margin) else "external-gpu-kit",
        feature_schema=extra[30][64:96].hex()
        if is_neural
        else sha(LADDER_ID).hex(),
        neural_tokenizer=extra[30][32:64].hex() if is_neural else None,
        probes=[28, 32] if is_neural else [],
        packaging=packaging.hex(),
        source_base=sha(base).hex(),
    )
    return files, dump(seed)


def replay(path, mode, tasks, verified=None):
    command = [
        "cargo",
        "test",
        "--offline",
        "--release",
        "-p",
        "lueying-core",
        "--lib",
        "v1::clean_eval::replay",
        "--",
        "--ignored",
        "--exact",
        "--nocapture",
    ]
    log = subprocess.check_output(
        command,
        env=dict(
            os.environ,
            V1_ASSETS=str(Path(path).resolve()),
            RUN_MODE=mode,
            VERIFIED_SHA=json.dumps(verified),
            TASKS=str(tasks.resolve()),
        ),
        text=True,
    )
    rows = [json.loads(l[4:]) for l in log.splitlines() if l.startswith("ROW ")]
    check(
        len(rows) == (1 if mode == "hot" else len(tasks.read_text().splitlines()))
        and rows,
        "replay size",
    )
    return rows


# Margin ladder (must match V1Policy::MARGIN_PROFILE and restrict_margin):
# temperature, eligibility margin, ladder step, ladder levels.  A winning
# exact >2-grapheme complete effect at margin d >= 2048 lands on level
# min(15, (d - 2048) // 256) of its width-pooled structural group (bit 512).
LADDER = (1.0, 2048.0, 256.0, 16.0)
LADDER_ID = b"margin-ladder-2048-256x16-v3"
# Neural ranking term (brain_neural.rs `char_term`): full-vocabulary log
# softmax of each character at its own reading end.  Tables fitted under the
# former unnormalized per-character term must not be reused.
NEURAL_TERM_ID = b"neural-char-logsoftmax-own-end-v1"
LADDER_SHIFT = 13


def strict_pass(good, junk):
    """Exactly the Rust Calibration::estimate rounding and the release floors."""
    n = good + junk
    return (
        n > 0
        and (good + 1) * 10000 // (n + 3) >= 9500
        and -(-((junk + 1) * 10000) // (n + 3)) <= 100
    )


def ladder(counts):
    """Collapse per-level margin counts into one nested tail cell per group.

    Level l of a group is the event "margin >= 2048 + 256 l".  The tail
    counts of the lowest level that clears the strict gate are stored at that
    level; the runtime looks downward from a candidate's own level, so every
    candidate at or above the selected threshold receives the estimate of the
    whole released tail, and nothing below it is released.  A group without a
    passing tail keeps its level-0 tail, which the gate rejects.
    """
    out = {}
    groups = collections.defaultdict(lambda: [[0, 0, 0] for _ in range(int(LADDER[3]))])
    for k, v in counts.items():
        k = int(k)
        if k & 512:
            groups[k & ((1 << LADDER_SHIFT) - 1)][k >> LADDER_SHIFT] = list(v)
        else:
            out[k] = list(v)
    for g, levels in groups.items():
        tails, acc = [], [0, 0, 0]
        for v in reversed(levels):
            acc = [a + b for a, b in zip(acc, v)]
            tails.append(acc)
        tails.reverse()
        chosen = next(
            (
                l
                for l, t in enumerate(tails)
                if sum(t) >= 100 and t[1] == 0 and strict_pass(t[0], t[2])
            ),
            0,
        )
        out[g | chosen << LADDER_SHIFT] = tails[chosen]
    return out


def restamp_neural(extra, table):
    cal_id = table[8:40]
    check(len(cal_id) == 32 and len(extra[28]) == 20 and len(extra[30]) >= 128, "restamp")
    cal_u32 = struct.unpack_from("<I", cal_id, 0)[0]
    probe = extra[28][:16] + struct.pack("<I", cal_u32)
    model = extra[30][:96] + cal_id + extra[30][128:]
    return {28: probe, 29: table, 30: model, 31: extra[31], 32: extra[32]}


def fit(args, out):
    raw_base, _ = pair(args, {})
    if args.bundle:
        extra = neural(args.bundle, args.shards)
        files, _ = pair(args, extra)
        verified = [list(sha(files[k])) for k in (rel.BASE, rel.LM)]
    elif args.phrase_model:
        extra = phrase(args.phrase_model)
        files, _ = pair(args, extra)
        # Fit collection intentionally uses the unsigned path, just like the
        # statistical baseline.  The diagnostic loader still instantiates the
        # PGR1 brain, but calibration is supplied by the collection harness.
        verified = None
    else:
        extra = None
        files = raw_base
        verified = None
    with tempfile.TemporaryDirectory(dir=out) as d:
        for name, b in files.items():
            (Path(d) / name).write_bytes(b)
        from concurrent.futures import ThreadPoolExecutor

        lines = (args.root / "fit").read_bytes().splitlines(keepends=True)
        size = (len(lines) + 3) // 4
        shards = []
        for i in range(0, len(lines), size):
            task = Path(d) / f"fit-{i}"
            task.write_bytes(b"".join(lines[i : i + size]))
            shards.append(task)
        with ThreadPoolExecutor(max_workers=4) as pool:
            rows = [
                r
                for part in pool.map(lambda t: replay(d, "fit", t, verified), shards)
                for r in part
            ]
    counts = collections.defaultdict(lambda: [0, 0, 0])
    for row in rows:
        for bucket, hit, _, _ in row:
            counts[bucket][0 if hit else 2] += 1
    print(counts, flush=True)
    records = b"".join(
        struct.pack("<IHHIII", k, 9500, 100, *v)
        for k, v in sorted(ladder(counts).items())
        if sum(v) >= 100
    )
    check(records, "no supported buckets")
    if args.bundle:
        identity = sha(
            sha(raw_base[rel.LM])
            + sha(extra[30])
            + sha((args.root / "fit").read_bytes())
            + b"neural-" + NEURAL_TERM_ID + LADDER_ID
            + records
        )
        out_name = "neural.lyc"
    else:
        identity = sha(
            sha(raw_base[rel.LM])
            + sha((args.root / "fit").read_bytes())
            + LADDER_ID
            + (sha(extra[32]) + b"phrase-pgr1" if extra else b"")
            + records
        )
        out_name = "stat.lyc"
    table = (
        struct.pack(
            "<4sI32s4fI", b"LYC1", 1, identity, *LADDER, len(records) // 20
        )
        + records
    )
    (out / out_name).write_bytes(table)
    (out / "counts.json").write_bytes(dump(dict(counts)))


def neural(bundle, shards):

    with tarfile.open(bundle, "r:gz") as tar:

        def read(name):
            member = tar.getmember(name)
            check(member.isfile() and member.size < 16 * 1024**2, name)
            return tar.extractfile(member).read()

        meta = json.loads(read("brain_manifest.json"))["digests"]
        model = read("shared_brain.lyn1")
        table = read("calibration_table.bin")
        probe = read("section28_probe.bin")
        check(
            sha(model).hex() == meta["shared_brain_lyn1_sha256"]
            and sha(probe).hex() == meta["section28_probe_sha256"]
            and table[8:40].hex() == meta["calibration_sha256"],
            "bundle digests",
        )
    # The published tar omits these tensors. Use exactly the training export.
    import spec_v1_stage5

    check(
        shards is not None,
        "pass --shards with the matching vocabulary and probe inputs",
    )
    if (shards / "vocab.bin").exists():
        vocab = (shards / "vocab.bin").read_bytes()
        probes = (shards / "probes.json").read_bytes()
    else:
        vocab, probes = spec_v1_stage5.probe_inputs(shards)
    check(sha(vocab).hex() == meta["tokenizer_sha256"], "neural tokenizer")
    return {28: probe, 29: table, 30: model, 31: vocab, 32: probes}


def phrase(path):
    data = path.read_bytes()
    check(rel.phrase_brain(data), "invalid phrase brain")
    return {32: data}


def package(args, out):
    raw_base, _ = pair(args, {})
    if args.bundle:
        extra = neural(args.bundle, args.shards)
        table = (out / "neural.lyc").read_bytes()
        identity = sha(
            sha(raw_base[rel.LM])
            + sha(extra[30])
            + sha((args.root / "fit").read_bytes())
            + b"neural-" + NEURAL_TERM_ID + LADDER_ID
            + table[60:]
        )
        check(table[8:40] == identity, "wrong neural calibration partition or generation")
        extra = restamp_neural(extra, table)
    else:
        table = (out / "stat.lyc").read_bytes()
        extra = phrase(args.phrase_model) if args.phrase_model else {}
        identity = sha(
            sha(raw_base[rel.LM])
            + sha((args.root / "fit").read_bytes())
            + LADDER_ID
            + (sha(extra[32]) + b"phrase-pgr1"
               if args.phrase_model else b"")
            + table[60:]
        )
        check(table[8:40] == identity, "wrong calibration partition or generation")
        extra[29] = table
    files, raw = pair(args, extra)
    if args.command in ("pack reproduce", "quality dev"):
        check((files, raw) == pair(args, extra), "reproduce")
    key = out / "test-only.pem"
    if key.exists():
        pub = rel.openssl("pkey", "-in", key, "-pubout")
    else:
        key, pub = rel.test_key(out)
    (out / "test-only.pub").write_bytes(pub)
    store = rel.CandidateStore(out / "generations", pub)
    check(
        store.install(faults.signed(files, json.loads(raw), key))
        and store.recover() == files,
        "release",
    )
    path = store.root / store.history()[0]
    check((path / "manifest.json").read_bytes() == raw, "manifest")
    trial = out / "trial"
    trial.write_text((args.root / "hold").read_text().splitlines()[0] + "\n")
    verified = [list(sha(files[k])) for k in (rel.BASE, rel.LM)]
    replay(path, "eval", trial, verified)
    result = {
        "manifest": rel.describe(raw),
        "generation": path.name,
        "hold": sha((args.root / "hold").read_bytes()).hex(),
        "fit": sha((args.root / "fit").read_bytes()).hex(),
        "release_allowed": False,
        "labels": "single-reference exact target, never human Good/Junk",
    }
    if args.command in ("update faults", "quality dev"):
        with tempfile.TemporaryDirectory(dir=out) as d:
            result["faults"] = faults.faults(Path(d), files, json.loads(raw), key, pub)
    if args.command == "quality dev":
        rows = replay(path, "eval", args.root / "hold", verified)
        (out / "rows.json").write_bytes(dump(rows))
        result["rows"] = sha(dump(rows)).hex()
        result["metrics"] = summary(args.root / "hold", rows)
        result["hot"] = replay(path, "hot", args.root / "hold", verified)[0]
    (out / (args.command.replace(" ", "-") + ".json")).write_bytes(dump(result))
    print(json.dumps(result, indent=2))


def summary(tasks, rows):
    groups = collections.defaultdict(list)
    domains = json.loads(tasks.with_name("domains.json").read_bytes())
    for task, row in zip(tasks.read_text().splitlines(), rows, strict=True):
        kind, doc, _, target, _ = task.split("\t")
        groups[kind].append(row)
        if kind in ("full", "initial"):
            groups["dev"].append(row)
            groups[domains[doc]].append(row)
            groups[
                "3-4" if len(target) <= 4 else "5-8" if len(target) <= 8 else "9+"
            ].append(row)
    result = {}
    for k, items in groups.items():
        abstain = [r for r in items if not r[9]]
        # Keep the historical counters above for JSON compatibility. These
        # mutually exclusive counters describe the actual per-sample funnel.
        # A sample is classified by the first blocking stage that was visible
        # in the replay row, so aggregate percentages cannot double count it.
        funnel = collections.Counter()
        for r in abstain:
            if r[8] > 0 and r[3] == 0:
                funnel["filtered_all"] += 1
            elif r[2] == 0 and r[6] == 5:
                funnel["short_five"] += 1
            elif r[4]:
                funnel["two_prefix"] += 1
            else:
                funnel["other"] += 1
        result[k] = {
            "n": len(items),
            "open1": sum(r[0] == 0 for r in items),
            "open5": sum(r[0] is not None and r[0] < 5 for r in items),
            "pool": sum(r[0] is not None for r in items),
            "top1": sum(r[1] == 0 for r in items),
            "top5": sum(r[1] is not None for r in items),
            "long": sum(r[2] for r in items),
            "allLong": sum(r[3] for r in items),
            "abstain": len(abstain),
            "sample_abstain": len(abstain),
            "released_exact": sum(bool(r[9]) for r in items),
            "abstain_filtered_all": funnel["filtered_all"],
            "abstain_short_five": funnel["short_five"],
            "abstain_two_prefix": funnel["two_prefix"],
            "abstain_other": funnel["other"],
            "noProposal": sum(r[8] == 0 for r in items),
            "shortFive": sum(r[2] == 0 and r[6] == 5 for r in items),
            "two": sum(r[4] for r in abstain),
            "done": sum(r[5] for r in abstain),
            "penalized_steps": sum(r[10] if r[5] else 16 for r in abstain),
            "long_updates": sum(r[2] > 0 for r in items),
            "filtered_all": sum(r[8] > 0 and r[3] == 0 for r in items),
            "long_only_later": sum(r[2] == 0 and r[3] > 0 for r in items),
            "all_long_updates": sum(r[3] > 0 for r in items),
            "slots": dict(collections.Counter(r[6] for r in items)),
        }
        labels = [v for r in items for v in r[7]]
        if labels:
            result[k]["estimates"] = len(labels)
            for i, key in [(2, "target"), (3, "miss")]:
                bins = collections.defaultdict(float)
                brier = 0
                for v in labels:
                    delta = v[i] / 10000 - int(v[1] == (i == 2))
                    bins[min(9, v[i] // 1000)] += delta
                    brier += delta**2
                result[k][key] = [
                    sum(map(abs, bins.values())) / len(labels),
                    brier / len(labels),
                ]
    return result


def compare(root, out):
    """Pair by the frozen hold-file order, cluster full/initial by document."""
    import random

    tasks = (root / "hold").read_text().splitlines()
    digest = sha((root / "hold").read_bytes()).hex()
    report = json.loads((out / "quality-dev.json").read_bytes())
    pages = json.loads((root / "pages.json").read_bytes())
    v1 = json.loads((out / "rows.json").read_bytes())
    check(
        report["hold"] == digest and report["rows"] == sha(dump(v1)).hex(), "V1 pairing"
    )
    check(
        (root / "P.tsv").read_text().splitlines()
        == ["\t".join(t.split("\t")[:4]) for t in tasks],
        "legacy pairing",
    )
    groups = collections.defaultdict(list)
    for line, row, old in zip(tasks, v1, pages, strict=True):
        kind, key, _, _, cut = line.split("\t")
        old_rank, old_long, _, actual, done, steps = old
        two = actual is not None and str(actual) == cut
        item = (key, row, old_rank, old_long, two, done and two, steps)
        groups[kind].append(item)
        if kind in ("full", "initial"):
            groups["dev"].append(item)
    result = {}
    for kind, items in groups.items():
        abstain = [r for r in items if not r[1][9]]
        funnel = collections.Counter()
        for r in abstain:
            row = r[1]
            if row[8] > 0 and row[3] == 0:
                funnel["filtered_all"] += 1
            elif row[2] == 0 and row[6] == 5:
                funnel["short_five"] += 1
            elif r[4]:
                funnel["two_prefix"] += 1
            else:
                funnel["other"] += 1
        result[kind] = {
            "n": len(items),
            "P1": sum(r[2] == 0 for r in items),
            "P5": sum(r[2] is not None for r in items),
            "P_long": sum(r[3] for r in items),
            "P_two": sum(r[4] for r in abstain),
            "P_done": sum(r[5] for r in abstain),
            "sample_abstain": len(abstain),
            "released_exact": sum(bool(r[1][9]) for r in items),
            "abstain_filtered_all": funnel["filtered_all"],
            "abstain_short_five": funnel["short_five"],
            "abstain_two_prefix": funnel["two_prefix"],
            "abstain_other": funnel["other"],
            "P_penalized_steps": sum(r[6] if r[5] else 16 for r in abstain),
            "win5": sum(r[1][1] is not None and r[2] is None for r in items),
            "loss5": sum(r[1][1] is None and r[2] is not None for r in items),
        }
    dev = groups["dev"]
    pairs = collections.defaultdict(list)
    for key, r, rank, *_ in dev:
        pairs[key].append(int(r[1] is not None) - int(rank is not None))
    check(all(len(v) == 2 for v in pairs.values()), "two forms per document")
    delta = [sum(v) / 2 for v in pairs.values()]
    rng = random.Random(42)
    samples = sorted(
        sum(rng.choices(delta, k=len(delta))) / len(delta) for _ in range(10000)
    )
    result["dev"]["delta5_bootstrap"] = [
        samples[249],
        sum(delta) / len(delta),
        samples[9749],
    ]
    (out / "paired.json").write_bytes(dump(result))
    print(json.dumps(result, indent=2))


def baseline(args):
    root = args.root
    hold = root / "hold"
    corpus = root / "P.tsv"
    corpus.write_text(
        "".join(
            "\t".join(line.split("\t")[:4]) + "\n"
            for line in hold.read_text().splitlines()
        )
    )
    subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "--offline",
            "--no-default-features",
            "-j1",
            "-p",
            "lueying-bench",
            "--bin",
            "lueying-bench",
        ],
        check=True,
    )
    data = args.data
    subprocess.run(
        [
            "target/release/lueying-bench",
            "pareto",
            "product-path",
            "--workers",
            "1",
            "--dict",
            data / "main.pyd4",
            "--gram",
            data / "collocation.bin",
            "--rerank-dir",
            data / "rerank",
            "--corpus",
            corpus,
            "--out",
            root / "P.json",
            "--paired-rows",
            root / "pages.json",
        ],
        check=True,
    )
    print("hold", sha(hold.read_bytes()).hex())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clean", choices=["std", "lite"], required=True)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--corpus", type=Path, default=Path("/data/workspace/corpus"))
    parser.add_argument("--data", type=Path, default=Path("../lueying/data"))
    parser.add_argument(
        "--reuse", action="store_true", help="use an existing bound statistical table"
    )
    parser.add_argument("--bundle", type=Path)
    parser.add_argument("--shards", type=Path)
    parser.add_argument("--phrase-model", type=Path)
    parser.add_argument("--evalset", choices=["v1", "v2"], default="v1")
    args = parser.parse_args(sys.argv[3:])
    if args.bundle and args.phrase_model:
        parser.error("--bundle and --phrase-model are mutually exclusive")
    args.command = " ".join(sys.argv[1:3])
    args.root.mkdir(exist_ok=True, parents=True)
    out = args.root / (args.clean + ("-neural" if args.bundle else "-phrase" if args.phrase_model else ""))
    out.mkdir(exist_ok=True)
    if args.command == "pack seed":
        build.facts(args.root)
        b = build.base(args.root)
        (args.root / rel.BASE).write_bytes(b)
        (args.root / "seed.json").write_bytes(rel.manifest(args.root, {rel.BASE: b}))
        return
    if args.command == "quality compare":
        return compare(args.root, out)
    if args.command == "quality legacy":
        return baseline(args)
    subprocess.run(
        [
            "cargo",
            "build",
            "--release",
            "--offline",
            "-p",
            "lueying-dict",
            "--bin",
            "v1check",
        ],
        check=True,
    )
    if args.command in ("quality dev", "train calibrate"):
        split(args.corpus, args.root, args.evalset)
        if not args.reuse:
            fit(args, out)
        if args.command == "train calibrate":
            return
    package(args, out)
