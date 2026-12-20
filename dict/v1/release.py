"""Single-writer candidate store. Only the caller supplies the trusted key."""

import json
import os
import re
import struct
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path
from threading import RLock

from build import check, dump, inputs, metadata, sha, sources, token_digest

BASE = "base.lyb"
LM = "language.lym"
checker = Path("target/release/v1check" + (".exe" if os.name == "nt" else ""))


def validate(mode, data, *args, negative=False):
    r = subprocess.run(
        [checker, mode, *args], input=data, capture_output=True, check=False
    )
    check(
        r.returncode == (1 if negative else 0),
        (mode, r.returncode, r.stderr.decode()[:1024]),
    )
    return json.loads(r.stdout or b"{}")


def describe(data):
    return {"length": len(data), "sha256": sha(data).hex()}


def manifest(out, files):
    _, gen, td, rd = metadata(out)
    return dump(
        {
            "compatibility": "v1-qrich-bmp",
            "generation": gen.hex(),
            "minimum_reader": 2,
            "files": {k: describe(v) for k, v in files.items()},
            "dependencies": {LM: [BASE]},
            "token": td.hex(),
            "punctuation": sha(Path("dict/v1/punctuation.txt").read_bytes()).hex(),
            "reading_source": sha(inputs[1].read_bytes()).hex(),
            "reading": rd.hex(),
            "layouts": sha(inputs[4].read_bytes()).hex(),
            "syllables": sha((out / "ids.json").read_bytes()).hex(),
            "state": "last4-le-zero-pad",
            "units_per_nat": 512,
            "thresholds": "uncalibrated",
            "isa": "scalar",
            "probes": [],
            "experimental": True,
            "retraining_required": True,
            "release_allowed": False,
            "description": "实验对照表、不可直接发布",
            "licenses": sources(),
            "build": sha(
                b"".join(p.read_bytes() for p in sorted(Path("dict/v1").glob("*.py")))
            ).hex(),
        }
    )


def openssl(*args):
    return subprocess.run(["openssl", *args], capture_output=True, check=True).stdout


def test_key(out):
    key = out / "test-only.pem"
    openssl("genpkey", "-algorithm", "ED25519", "-out", key)
    return key, openssl("pkey", "-in", key, "-pubout")


def signature(data, key):
    with tempfile.TemporaryDirectory() as d:
        p = Path(d) / "message"
        p.write_bytes(data)
        return openssl("pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", p)


def authenticate(data, sig, public):
    with tempfile.TemporaryDirectory() as d:
        p = Path(d)
        for name, b in [("key", public), ("msg", data), ("sig", sig)]:
            (p / name).write_bytes(b)
        openssl(
            "pkeyutl",
            "-verify",
            "-rawin",
            "-pubin",
            "-inkey",
            p / "key",
            "-in",
            p / "msg",
            "-sigfile",
            p / "sig",
        )
    return json.loads(data)


def load(path, public):
    # The verified immutable buffer itself goes to the structural reader.
    files = {}
    try:
        m = authenticate(
            (path / "manifest.json").read_bytes(),
            (path / "manifest.sig").read_bytes(),
            public,
        )
        clean = m["compatibility"] == "v1-clean-bmp"
        check(
            m["generation"] == path.name
            and m["minimum_reader"] == 2
            and m["punctuation"]
            == sha(Path("dict/v1/punctuation.txt").read_bytes()).hex()
            and m["reading_source"]
            == sha(Path("crates/dict/data/readings.tsv").read_bytes()).hex()
            and (clean or m["compatibility"] == "v1-qrich-bmp")
            and m["units_per_nat"] == 512
            and m["experimental"]
            and m["retraining_required"] is (not clean)
            and not m["release_allowed"]
            and m["layouts"] == sha(inputs[4].read_bytes()).hex()
            and m["isa"] == "scalar"
            and m["state"] == "last4-le-zero-pad"
            and (
                m["thresholds"] in ("stat-ladder2048-lyc1", "neural-lyc1")
                if clean
                else m["thresholds"] == "uncalibrated"
            ),
            "compatibility",
        )
        for name, mode in [(BASE, "base"), (LM, "language")]:
            b = (path / name).read_bytes()
            check(
                describe(b) == m["files"][name]
                and b[24:40].hex() == path.name
                and b[40:72].hex() == m["token"]
                and b[72:104].hex() == m["reading"],
                name,
            )
            validate(mode, b)
            if name == BASE or clean:
                # Recompute the contracts from the validated sections, even
                # if both file headers and the signed metadata agree.
                import struct

                sections = {}
                for i in range(struct.unpack_from("<I", b, 12)[0]):
                    kind, _, off, size = struct.unpack_from("<IIQQ", b, 112 + 32 * i)
                    sections[kind] = memoryview(b)[off : off + size]
            if name == LM and clean:
                stat = m["thresholds"] == "stat-ladder2048-lyc1"
                # A statistical generation carries LYC1 (29) and, only when the
                # signed manifest declares it, one PGR1 phrase brain (32).  Any
                # undeclared, missing or neural section still fails below.
                kinds = (
                    {29} | ({32} if "32" in m["components"] else set())
                    if stat
                    else set(range(28, 33))
                )
                check(set(sections) == set(range(21, 28)) | kinds, "component set")
                check(
                    {str(k): describe(sections[k]) for k in kinds} == m["components"],
                    "component digest",
                )
                if stat and 32 in kinds:
                    check(phrase_brain(bytes(sections[32])), "phrase brain")
                table = sections[29]
                check(
                    bytes(table[:8]) == b"LYC1\x01\x00\x00\x00"
                    and len(table) >= 60
                    and table[8:40].hex() == m["calibration_id"]
                    and len(table) == 60 + 20 * int.from_bytes(table[56:60], "little"),
                    "calibration",
                )
            if name == BASE:
                check(
                    token_digest(bytes(sections[3])).hex() == m["token"],
                    "token digest",
                )
                ids = {
                    bytes(sections[4][i : i + 8]).rstrip(b"\0").decode(): i // 8 + 1
                    for i in range(0, len(sections[4]), 8)
                }
                check(sha(dump(ids)).hex() == m["syllables"], "syllable digest")
            files[name] = b
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError):
        pass
    return files


def phrase_brain(b):
    """Structural PGR1 contract: 32-byte header, then 12-byte nodes and edges."""
    if len(b) < 32 or len(b) > 64 * 1024**2 or b[:4] != b"PGR1":
        return False
    version, order, reserved, nodes, edges = struct.unpack_from("<HBBII", b, 4)
    return (
        version == 1
        and order >= 1
        and reserved == 0
        and nodes >= 1
        and b[24:32] == bytes(8)
        and len(b) == 32 + 12 * (nodes + edges)
    )


def persist(path, b):
    with path.open("wb") as f:
        f.write(b)
        f.flush()
        os.fsync(f.fileno())


def sync(path):
    if os.name != "nt":
        fd = os.open(path, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


class Store:
    def __init__(self, root, public):
        self.root = root
        root.mkdir(exist_ok=True)
        self.public = public
        self.pointer = root / "CURRENT"
        self.live = {}
        self.pending = []
        self.lock = RLock()

    def history(self):
        try:
            names = self.pointer.read_text().splitlines()
            return [x for x in names if re.fullmatch("[0-9a-f]{32}", x)][:2]
        except (OSError, UnicodeError):
            return []

    def recover(self):
        best = {}
        for name in self.history():
            files = load(self.root / name, self.public)
            if len(files) > len(best):
                best = files
            if len(best) == 2:
                break
        return best

    @contextmanager
    def borrow(self):
        with self.lock:
            files = self.recover()
            gen = files.get(BASE, b"")[24:40].hex()
            self.live[gen] = self.live.get(gen, 0) + 1
        try:
            yield files
        finally:
            with self.lock:
                self.live[gen] -= 1
                if not self.live[gen]:
                    del self.live[gen]
                while (
                    self.pending and len(set(self.history()[:1]) | self.live.keys()) < 2
                ):
                    self.activate(self.pending.pop(0))

    def activate(self, gen, point=lambda: None):
        with self.lock:
            old = self.history()
            if len(set(old[:1]) | self.live.keys() | {gen}) > 2:
                self.pending.append(gen)
                return False
            check(len(load(self.root / gen, self.public)) == 2, "invalid generation")
            previous = next(
                (
                    x
                    for x in old
                    if x != gen and len(load(self.root / x, self.public)) == 2
                ),
                "",
            )
            temp = self.root / "CURRENT.new"
            persist(temp, (gen + "\n" + previous + "\n").encode())
            point()
            os.replace(temp, self.pointer)
            point()
            sync(self.root)
            point()
            return True

    def install(self, package, point=lambda: None):
        gen = json.loads(package["manifest.json"])["generation"]
        check(re.fullmatch("[0-9a-f]{32}", gen), "generation")
        tmp = Path(tempfile.mkdtemp(dir=self.root))
        point()
        for name in (BASE, LM, "manifest.json", "manifest.sig"):
            persist(tmp / name, package[name])
            point()
        sync(tmp)
        point()
        target = self.root / gen
        if not target.exists():
            tmp.rename(target)
        else:
            import shutil

            shutil.rmtree(tmp)
        point()
        sync(self.root)
        point()
        return self.activate(gen, point)
