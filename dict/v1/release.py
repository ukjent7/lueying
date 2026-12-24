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

from build import check, dump, inputs, metadata, sha, sources
from verification import read_verified, verifier, verify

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


def load(path, public=None, *, candidate=False):
    """Load a signed release or an explicitly requested offline candidate."""
    package = read_verified(path, public, candidate=candidate)
    return {name: package[name] for name in (BASE, LM)}


def load_candidate(path, public):
    """Offline store only. Candidate paths must match the embedded generation."""
    try:
        package = read_verified(path, public, candidate=True)
        check(package[BASE][24:40].hex() == path.name, "candidate store path")
        return {name: package[name] for name in (BASE, LM)}
    except (OSError, ValueError, subprocess.CalledProcessError):
        return {}


def phrase_brain(data):
    """Offline inspection only. The production loader verifies embedded components."""
    if len(data) > 64 * 1024**2:
        return False
    result = subprocess.run([verifier(), "phrase"], capture_output=True,
                            input=struct.pack("<I", len(data)) + data)
    return result.returncode == 0 and result.stdout.strip() == b"verified"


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


class CandidateStore:
    def __init__(self, root, public=None):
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
        for name in self.history():
            files = load_candidate(self.root / name, self.public)
            if files:
                return files
        return {}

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
            check(re.fullmatch("[0-9a-f]{32}", gen), "generation")
            old = self.history()
            if len(set(old[:1]) | self.live.keys() | {gen}) > 2:
                self.pending.append(gen)
                return False
            check(len(load_candidate(self.root / gen, self.public)) == 2, "invalid generation")
            previous = next(
                (
                    x
                    for x in old
                    if x != gen and len(load_candidate(self.root / x, self.public)) == 2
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
        gen = package[BASE][24:40].hex()
        verify(package, self.public, gen, candidate=True)
        check(re.fullmatch("[0-9a-f]{32}", gen), "generation")
        tmp = Path(tempfile.mkdtemp(dir=self.root))
        point()
        for name in (BASE, LM, "manifest.json", "manifest.sig"):
            if name == "manifest.sig" and self.public is None:
                continue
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
