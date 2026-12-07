#!/usr/bin/env python3
"""Build with Cargo and locate an exact artifact from compiler-artifact messages."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="Copy the artifact to this file")
    parser.add_argument("filename", help="Exact artifact filename from Cargo")
    parser.add_argument("cargo_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    cargo_args = args.cargo_args
    if cargo_args[:1] == ["--"]:
        cargo_args = cargo_args[1:]
    if not cargo_args:
        parser.error("pass the Cargo build arguments after the artifact name")
    return stage(args.filename, args.output, cargo_args)


def stage(filename, output, cargo_args):
    command = ["cargo", "build", "--message-format=json-render-diagnostics", *cargo_args]
    artifacts = set()
    with subprocess.Popen(command, stdout=subprocess.PIPE, encoding="utf-8") as process:
        for line in process.stdout:
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                print(line, file=sys.stderr, end="")
                continue
            if message["reason"] == "compiler-artifact":
                for candidate in message["filenames"]:
                    path = Path(candidate)
                    if path.name == filename:
                        artifacts.add(path.resolve())
        status = process.wait()
    if status:
        return status
    if len(artifacts) != 1:
        found = ", ".join(map(str, sorted(artifacts))) or "none"
        print(f"Expected one Cargo artifact named {filename}; found {found}", file=sys.stderr)
        return 1
    artifact = artifacts.pop()
    if not artifact.is_file():
        print(f"Cargo reported a missing artifact: {artifact}", file=sys.stderr)
        return 1
    if output is not None:
        output.parent.mkdir(parents=True, exist_ok=True)
        if artifact != output.resolve():
            shutil.copy2(artifact, output)
        artifact = output.resolve()
    print(artifact)
    return 0


if __name__ == "__main__":
    sys.exit(main())
