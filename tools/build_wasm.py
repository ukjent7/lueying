#!/usr/bin/env python3
"""Build the official extensions and Rust test fixtures as Wasm components."""

import argparse
from pathlib import Path
import subprocess
import sys

from cargo_artifact import build, find_artifact


OFFICIAL = ("shot-ocr", "clipboard-history", "voice-asr")
FIXTURES = {"fixture-a": [], "fixture-b": ["--features", "variant-b"]}
BUILD_ARGS = ["--release", "--locked", "--target", "wasm32-unknown-unknown"]
FIXTURE_MANIFEST = "crates/ext/tests/fixture-guest/Cargo.toml"


def component(module, output):
    output.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(["wasm-tools", "component", "new", module, "-o", output], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("components", nargs="+", choices=("official", *OFFICIAL, *FIXTURES))
    requested = parser.parse_args().components
    extensions = [name for name in OFFICIAL if "official" in requested or name in requested]
    try:
        if extensions:
            packages = [arg for name in extensions for arg in ("--package", name)]
            artifacts = build([*BUILD_ARGS, *packages])
            for name in extensions:
                filename = name.replace("-", "_") + ".wasm"
                output = Path("extensions", name, "extension.wasm")
                component(find_artifact(artifacts, filename), output)
        for name, features in FIXTURES.items():
            if name in requested:
                artifacts = build([*BUILD_ARGS, "--manifest-path", FIXTURE_MANIFEST, *features])
                output = Path("target", f"{name}.wasm")
                component(find_artifact(artifacts, "fixture_guest.wasm"), output)
    except subprocess.CalledProcessError as error:
        return error.returncode
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
