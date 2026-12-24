"""Transport to Core v1verify. No Python implementation of the asset contract."""

from functools import cache
import json
import os
from pathlib import Path
import struct
import subprocess

ROOT = Path(__file__).resolve().parents[2]
SPKI = bytes.fromhex("302a300506032b6570032100")


@cache
def verifier():
    # Resolve the current checkout's executable even with CARGO_TARGET_DIR.
    result = subprocess.run(
        [os.environ.get("CARGO", "cargo"), "build", "--locked", "--offline", "--release", "-p",
         "lueying-core", "--bin", "v1verify", "--message-format=json"],
        cwd=ROOT, capture_output=True, check=True,
    )
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if item.get("executable") and item["target"]["name"] == "v1verify":
            return item["executable"]
    raise ValueError("v1verify unavailable")


def public_hex(public):
    if public.startswith(b"-----BEGIN PUBLIC KEY-----"):
        public = subprocess.run(
            ["openssl", "pkey", "-pubin", "-outform", "DER"],
            input=public, capture_output=True, check=True,
        ).stdout
    if len(public) == 32:
        return public.hex()
    if len(public) == len(SPKI) + 32 and public.startswith(SPKI):
        return public[len(SPKI):].hex()
    raise ValueError("expected Ed25519 public key")


def verify(package, public, directory, *, candidate=False):
    if public is None and "manifest.sig" in package:
        raise ValueError("manifest.sig present without a public key")
    mode = "candidate" if candidate else "release"
    command = [verifier(), mode]
    if public is not None:
        command.append(public_hex(public))
    command.append(directory)
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as proc:
        try:
            with proc.stdin:
                for name in ("manifest.json", "manifest.sig", "base.lyb", "language.lym"):
                    data = b"" if name == "manifest.sig" and public is None else package[name]
                    proc.stdin.write(struct.pack("<I", len(data)))
                    proc.stdin.write(data)
        except BrokenPipeError:
            # Early rejection (e.g. signature) before large files were consumed.
            pass
        output = proc.stdout.read()
        error = proc.stderr.read()
        if proc.wait() or output.strip() != b"verified":
            raise ValueError(error.decode(errors="replace") or "generation rejected")


def read_verified(path, public=None, *, candidate=False):
    package = {}
    for name, limit in (("manifest.json", 65536), ("manifest.sig", 64),
                        ("base.lyb", 536870912), ("language.lym", 536870912)):
        if name == "manifest.sig" and public is None:
            try:
                (path / name).lstat()
            except FileNotFoundError:
                continue
            raise ValueError("manifest.sig present without a public key")
        with (path / name).open("rb") as f:
            data = f.read(limit + 1)
        if len(data) > limit:
            raise ValueError(f"{name} too large")
        package[name] = data
    verify(package, public, path.name, candidate=candidate)
    return package
