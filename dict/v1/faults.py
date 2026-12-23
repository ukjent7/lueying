"""Exercise the actual verifier and durable writer, including re-signed bad data."""

import shutil
import struct

from build import check, dump, sha
from release import BASE, LM, CandidateStore, describe, load_candidate, signature, validate


def signed(files, m, key):
    m = dict(m, files={n: describe(b) for n, b in files.items()})
    raw = dump(m)
    return {**files, "manifest.json": raw, "manifest.sig": signature(raw, key)}


def mutate(b, i, fmt="B", value=None):
    a = bytearray(b)
    struct.pack_into("<" + fmt, a, i, b[i] ^ 1 if value is None else value)
    return bytes(a)


def section(b, k):
    return struct.unpack_from("<Q", b, 120 + 32 * (k - 1 if k < 20 else k - 21))[0]


def extension(b, k, required):
    n = struct.unpack_from("<I", b, 12)[0]
    a = bytearray(b)
    for i in range(n):
        off = 120 + 32 * i
        struct.pack_into("<Q", a, off, struct.unpack_from("<Q", a, off)[0] + 32)
    payload = struct.pack("<Ififi", 1, 0.5, 8, 4.0, 42)
    off = 112 + 32 * n
    a.extend(bytes((-len(a)) % 8))
    a[off:off] = struct.pack("<IIQQII", k, required, len(a) + 32, len(payload), len(payload), 0)
    a.extend(payload)
    struct.pack_into("<IQ", a, 12, n + 1, len(a))
    return bytes(a)


def faults(out, files, m, key, public):
    cases = []
    b, l = files[BASE], files[LM]
    for mode, buf, tests in [
        (
            "base",
            b,
            {
                "magic": (0,),
                "endian": (8,),
                "length": (16,),
                "overflow": (120, "Q", 2**64 - 8),
                "bounds": (120, "Q", len(b) + 8),
                "overlap": (152, "Q", section(b, 1)),
                "alignment": (120,),
                "utf8": (section(b, 1), "B", 255),
                "scalar": (section(b, 3), "I", 0xD800),
                "key_id": (section(b, 8) + 4, "H", 0),
                "segment": (section(b, 10) + 8,),
                "sentinel": (section(b, 2) + struct.unpack_from("<Q", b, 160)[0] - 4,),
                "stride": (140,),
                "required": (112, "I", 999),
            },
        ),
        (
            "language",
            l,
            {
                "shard": (section(l, 21) + 65536 * 4,),
                "arc_end": (section(l, 22) + struct.unpack_from("<Q", l, 160)[0] - 4,),
                "degree": (section(l, 22) + 20, "I", 65536),
                "token": (section(l, 23), "H", 0),
                "order": (section(l, 23) + 2, "H", 1),
                "unigram": (section(l, 25),),
                "special": (section(l, 26),),
            },
        ),
    ]:
        for name, args in tests.items():
            validate(mode, mutate(buf, *args), negative=True)
            cases.append(name)
    validate("language", extension(l, 777, False))
    validate("language", extension(l, 777, True), negative=True)
    if "28" in m.get("components", {}):
        validate("language", extension(l, 28, False), negative=True)
        cases.append("duplicate_probe")
    else:
        validate("probe", extension(l, 28, False))
        cases.extend(["probe", "missing_operator", "calibration"])
    cases.extend(["optional", "unknown_required"])
    store = CandidateStore(out / "fault-store", public)
    gen = m["generation"]
    original = signed(files, m, key)
    store.install(original)
    path = store.root / gen
    for name, data in files.items():
        p = path / name
        for i in range(struct.unpack_from("<I", data, 12)[0]):
            off, size = struct.unpack_from("<QQ", data, 120 + i * 32)
            if not size:
                off = 112 + i * 32
            with p.open("r+b") as f:
                f.seek(off)
                f.write(bytes([data[off] ^ 1]))
            check(not store.recover(), ("digest", name, i))
            cases.append(f"digest-{name}-{i}")
            with p.open("r+b") as f:
                f.seek(off)
                f.write(data[off : off + 1])
    (path / "manifest.sig").write_bytes(mutate(original["manifest.sig"], 0))
    check(not store.recover(), "signature")
    cases.append("bad_signature")
    for name, off in [(BASE, 40), (LM, 40), (LM, 24), (LM, 72)]:
        bad = signed({**files, name: mutate(files[name], off)}, m, key)
        for n, v in bad.items():
            (path / n).write_bytes(v)
        check(not load_candidate(path, public), ("mixed", name, off))
        cases.append(f"mixed-{name}-{off}")
    forged = signed(
        {BASE: mutate(b, 40), LM: mutate(l, 40)},
        dict(m, token=mutate(b, 40)[40:72].hex()),
        key,
    )
    for n, v in forged.items():
        (path / n).write_bytes(v)
    check(not load_candidate(path, public), "token contract")
    cases.append("token_contract")
    for n, v in original.items():
        (path / n).write_bytes(v)
    (path / LM).unlink()
    check(not store.recover(), "incomplete generation")
    (path / LM).write_bytes(l)
    cases.append("missing_language")

    def version(i):
        g = sha(bytes([i]))[:16]
        return signed(
            {n: v[:24] + g + v[40:] for n, v in files.items()},
            dict(m, generation=g.hex()),
            key,
        )

    second = version(2)
    third = version(3)

    class PowerLoss(Exception):
        pass

    for cut in range(1, 12):
        step = 0

        def stop(cut=cut):
            nonlocal step
            step += 1
            if step == cut:
                raise PowerLoss()

        root = out / "crash"
        root.mkdir()
        shutil.copytree(path, root / gen)
        (root / "CURRENT").write_text(gen + "\n")
        try:
            CandidateStore(root, public).install(second, stop)
            raise ValueError("missing crash point")
        except PowerLoss:
            recovered = CandidateStore(root, public).recover()
            target = original if cut < 10 else second
            check(recovered == {k: target[k] for k in files}, ("crash", cut))
            cases.append(f"power-{cut}")
        shutil.rmtree(root)
    with store.borrow() as a:
        check(store.install(second), "switch")
        with store.borrow() as b2:
            check(
                not store.install(third) and a == files and b2[BASE] == second[BASE],
                "lease",
            )
        check(store.recover()[LM] == second[LM], "queued")
    check(store.recover()[LM] == third[LM], "drained")
    cases.extend(["old_lease", "queue", "drain"])
    (store.root / store.history()[0] / LM).write_bytes(l)
    check(store.recover()[BASE] == second[BASE], "rollback")
    cases.append("rollback")
    return cases
