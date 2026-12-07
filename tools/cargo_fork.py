#!/usr/bin/env python3
"""Run the Cargo fork pinned for Lueying, or add it to a GitHub Actions job."""

import hashlib
import io
import os
from pathlib import Path
import platform
import stat
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile

RELEASE = "0.103.0-2"
ASSETS = {
    ("Linux", "x86_64"): ("x86_64-unknown-linux-gnu", "7a5eb5296399fb78794c70b430ebef2ada53cc88eccbb020fab42417ed7118af"),
    ("Linux", "aarch64"): ("aarch64-unknown-linux-gnu", "15eacd248ad92bb040f059e5f247d434c194233e2ce0fbca16d17664ae57bbbc"),
    ("Darwin", "x86_64"): ("x86_64-apple-darwin", "7d1574659a66ebf179808ff371d89bc3be8ba67734b598029deeb7b3d01bfc8a"),
    ("Darwin", "aarch64"): ("aarch64-apple-darwin", "70107075c534d89d22c422974c32db9b8566d6669a067800b37a9a158c24341f"),
    ("Windows", "x86_64"): ("x86_64-pc-windows-msvc", "08a4ee20632364c124eba82358d3cc22d5ebe8c107050f40687987615e3f4fdf"),
}


def install(directory):
    system = platform.system()
    arch = platform.machine().lower()
    arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(arch, arch)
    asset = ASSETS.get((system, arch))
    if asset is None:
        raise SystemExit(f"No upstream Cargo fork release for {system} {arch}")
    target, expected = asset
    windows = system == "Windows"
    filename = "cargo.exe" if windows else "cargo"
    destination = directory / RELEASE / target / filename
    if destination.is_file():
        return destination
    extension = "zip" if windows else "tar.gz"
    url = (
        f"https://github.com/huacnlee/cargo/releases/download/v{RELEASE}/"
        f"cargo-{RELEASE}-{target}.{extension}"
    )
    with urllib.request.urlopen(url) as response:
        archive = response.read()
    if hashlib.sha256(archive).hexdigest() != expected:
        raise SystemExit(f"Checksum mismatch for {url}")
    if windows:
        with zipfile.ZipFile(io.BytesIO(archive)) as source:
            content = source.read(filename)
    else:
        with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as source:
            content = source.extractfile(filename).read()
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as temp:
        temp.write(content)
        staged = Path(temp.name)
    try:
        staged.chmod(stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)
        os.replace(staged, destination)
    finally:
        staged.unlink(missing_ok=True)
    return destination


def main():
    if sys.argv[1:] == ["--github-actions"]:
        cargo = install(Path(os.environ["RUNNER_TEMP"]) / "lueying-cargo-fork")
        with open(os.environ["GITHUB_PATH"], "a", encoding="utf-8") as path:
            print(cargo.parent, file=path)
        with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as env:
            print("CARGO_FORK_AUTO_UPDATE=0", file=env)
        return 0
    cache = Path(os.environ.get("LOCALAPPDATA", Path.home() / ".cache"))
    cargo = install(cache / "lueying-cargo-fork")
    path = os.pathsep.join((str(cargo.parent), os.environ.get("PATH", "")))
    env = dict(os.environ, CARGO_FORK_AUTO_UPDATE="0", PATH=path)
    return subprocess.call([str(cargo), *sys.argv[1:]], env=env)


if __name__ == "__main__":
    sys.exit(main())
