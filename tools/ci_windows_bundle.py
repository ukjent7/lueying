#!/usr/bin/env python3
"""Write, verify, and restore the unsigned Windows release-input bundle.

The bundle is the hand-off between the main Windows job and a tag packaging job.
It has a strict allow-list: four product executables, both TSF DLLs, the E2E
harness, xtask, the three official Wasm components, and fixture-a.  A manifest
binds every byte to the full commit SHA, the build contract, and the toolchain.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from dataclasses import dataclass
from pathlib import Path
import shutil
import subprocess
import sys

SCHEMA = "windows-release-inputs-v1"
MANIFEST = "manifest.json"
PRODUCTS = (
    "lueying-server.exe",
    "lueying-settings.exe",
    "lueying-ext-host.exe",
    "lueying-user.exe",
)
WASM_EXTENSIONS = ("shot-ocr", "clipboard-history", "voice-asr")
X64 = "x86_64-pc-windows-msvc"
ARM64 = "aarch64-pc-windows-msvc"


@dataclass(frozen=True)
class Spec:
    role: str
    path: str
    source: str | None = None

    @property
    def origin(self) -> str:
        return self.source or self.path


SPECS = (
    *(Spec("product", f"target/release/{name}") for name in PRODUCTS),
    Spec("tsf-x64", "target/release/lueying_tsf.dll"),
    Spec(
        "tsf-arm64",
        "target/tsf-arm64/lueying_tsf.dll",
        f"target/{ARM64}/release/lueying_tsf.dll",
    ),
    Spec("harness", "target/release/lueying-win-e2e.exe"),
    Spec("tool", "target/release/xtask.exe"),
    *(
        Spec("wasm", f"extensions/{name}/extension.wasm")
        for name in WASM_EXTENSIONS
    ),
    Spec("fixture", "target/fixture-a.wasm"),
)
BY_PATH = {spec.path: spec for spec in SPECS}

CONTRACT = {
    "name": "lueying-windows-release-inputs",
    "version": 1,
    "profile": "release",
    "locked": True,
    "unsigned": True,
    "products": {"target": X64, "crt": "dynamic"},
    "tsf": [
        {"target": X64, "crt": "static"},
        {"target": ARM64, "crt": "static"},
    ],
    "harness": {"target": X64, "crt": "dynamic"},
    "packaging_tool": {"target": X64, "crt": "dynamic"},
    "wasm": {"target": "wasm32-unknown-unknown", "format": "component"},
}
MANIFEST_KEYS = ("schema", "artifact", "commit", "build_contract", "toolchain", "files")


def sha256(path: Path) -> str:
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def toolchain(root: Path, rustc: str | None, cargo: str | None) -> dict[str, str]:
    def version(command, override):
        if override:
            return override.strip()
        result = subprocess.run(
            [command, "--version"],
            check=True,
            stdout=subprocess.PIPE,
            text=True,
        )
        return result.stdout.strip().splitlines()[0]

    pin = root / "rust-toolchain.toml"
    if not pin.is_file():
        raise ValueError(f"missing toolchain pin: {pin}")
    return {
        "rustc": version("rustc", rustc),
        "cargo": version("cargo", cargo),
        "rust_toolchain_sha256": sha256(pin),
    }


def build_manifest(root: Path, sha: str, rustc: str | None, cargo: str | None) -> dict:
    sha = sha.lower()
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError(f"expected a full 40-character commit SHA; got {sha!r}")
    return {
        "schema": SCHEMA,
        "artifact": f"{SCHEMA}-{sha}",
        "commit": sha,
        "build_contract": CONTRACT,
        "toolchain": toolchain(root, rustc, cargo),
        "files": [],
    }


def create(root: Path, staging: Path, sha: str, rustc: str | None, cargo: str | None) -> dict:
    if staging.resolve() == root.resolve():
        raise ValueError("staging directory must not be the checkout root")
    manifest = build_manifest(root, sha, rustc, cargo)
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True)
    files = []
    for spec in SPECS:
        source = root / spec.origin
        if not source.is_file():
            # 复用路径会通过 restore 把 ARM64 DLL 放到清单路径;冷路径则来自
            # 显式 target 目录。两者都接受,但最后必须存在一个。
            source = root / spec.path
        if not source.is_file():
            raise ValueError(f"missing build input: {root / spec.origin}")
        target = staging / spec.path
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target)
        files.append(
            {
                "role": spec.role,
                "path": spec.path,
                "bytes": target.stat().st_size,
                "sha256": sha256(target),
            }
        )
    manifest["files"] = files
    (staging / MANIFEST).write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    verify(root, staging, sha)
    return manifest


def expected_paths() -> set[str]:
    return set(BY_PATH)


def validate_contract(contract: dict, manifest: dict, root: Path) -> list[str]:
    errors = []
    if contract != CONTRACT:
        errors.append("build contract does not match the Windows release contract")
    pin = root / "rust-toolchain.toml"
    if not pin.is_file():
        errors.append(f"missing toolchain pin: {pin}")
    else:
        toolchain_info = manifest.get("toolchain", {})
        if not isinstance(toolchain_info, dict):
            errors.append("toolchain is not an object")
        else:
            for key in ("rustc", "cargo"):
                if not isinstance(toolchain_info.get(key), str) or not toolchain_info[key]:
                    errors.append(f"toolchain.{key} is missing")
            if toolchain_info.get("rust_toolchain_sha256") != sha256(pin):
                errors.append("toolchain pin does not match the current checkout")
    return errors


def verify(root: Path, staging: Path, sha: str) -> dict:
    path = staging / MANIFEST
    if not path.is_file():
        raise ValueError(f"missing manifest: {path}")
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        raise ValueError(f"invalid manifest JSON: {error}") from error
    if not isinstance(manifest, dict):
        raise ValueError("manifest is not an object")
    missing_keys = [key for key in MANIFEST_KEYS if key not in manifest]
    if missing_keys:
        raise ValueError(f"manifest is missing keys: {', '.join(missing_keys)}")
    if manifest["schema"] != SCHEMA:
        raise ValueError(f"unexpected schema: {manifest['schema']!r}")
    sha = sha.lower()
    if manifest["commit"] != sha:
        raise ValueError(
            f"manifest commit {manifest['commit']!r} does not match {sha!r}"
        )
    if manifest["artifact"] != f"{SCHEMA}-{sha}":
        raise ValueError(f"unexpected artifact name: {manifest['artifact']!r}")
    if not isinstance(manifest["build_contract"], dict):
        raise ValueError("build_contract is not an object")
    errors = validate_contract(manifest["build_contract"], manifest, root)
    if errors:
        raise ValueError("; ".join(errors))
    files = manifest["files"]
    if not isinstance(files, list):
        raise ValueError("files is not a list")
    seen = set()
    for entry in files:
        if not isinstance(entry, dict):
            raise ValueError("a file entry is not an object")
        name = entry.get("path")
        if not isinstance(name, str) or name not in BY_PATH:
            raise ValueError(f"unexpected file in manifest: {name!r}")
        if name in seen:
            raise ValueError(f"duplicate file in manifest: {name}")
        seen.add(name)
        expected_role = BY_PATH[name].role
        if entry.get("role") != expected_role:
            raise ValueError(f"{name}: expected role {expected_role!r}")
        target = staging / name
        if not target.is_file() or target.is_symlink():
            raise ValueError(f"missing regular file: {name}")
        if entry.get("bytes") != target.stat().st_size:
            raise ValueError(f"{name}: size does not match the manifest")
        actual = sha256(target)
        if entry.get("sha256") != actual:
            raise ValueError(f"{name}: SHA-256 does not match the manifest")
    missing = expected_paths() - seen
    if missing:
        raise ValueError(f"manifest is missing: {', '.join(sorted(missing))}")
    extras = {
        item.relative_to(staging).as_posix()
        for item in staging.rglob("*")
        if item.is_file() and item != path
    } - expected_paths()
    if extras:
        raise ValueError(f"unexpected files in bundle: {', '.join(sorted(extras))}")
    return manifest


def restore(root: Path, staging: Path, sha: str) -> None:
    verify(root, staging, sha)
    for spec in SPECS:
        target = root / spec.path
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(staging / spec.path, target)


def parser() -> argparse.ArgumentParser:
    result = argparse.ArgumentParser(description=__doc__)
    commands = result.add_subparsers(dest="command", required=True)
    for name, function in (
        ("create", create),
        ("verify", verify),
        ("restore", restore),
    ):
        command = commands.add_parser(name)
        command.add_argument("--root", type=Path, default=Path.cwd())
        command.add_argument("--staging", type=Path, required=True)
        command.add_argument("--sha", required=True, help="Full 40-character commit SHA")
        command.set_defaults(function=function)
        if name == "create":
            command.add_argument("--rustc", help="Recorded rustc version")
            command.add_argument("--cargo", help="Recorded cargo version")
    return result


def main(argv=None) -> int:
    args = parser().parse_args(argv)
    try:
        if args.command == "create":
            manifest = args.function(
                args.root, args.staging, args.sha, args.rustc, args.cargo
            )
            print(
                f"{manifest['artifact']}: {len(manifest['files'])} files at "
                f"{args.staging}"
            )
        else:
            manifest = args.function(args.root, args.staging, args.sha)
            if args.command == "verify":
                print(f"{manifest['artifact']}: manifest and hashes verified")
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
