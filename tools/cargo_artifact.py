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
    try:
        artifact = find_artifact(build(cargo_args), args.filename)
        if args.output is not None:
            args.output.parent.mkdir(parents=True, exist_ok=True)
            output = args.output.resolve()
            if artifact != output:
                shutil.copy2(artifact, output)
            artifact = output
    except subprocess.CalledProcessError as error:
        return error.returncode
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    print(artifact)
    return 0


def build(cargo_args):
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
                artifacts.update(Path(path) for path in message["filenames"])
        status = process.wait()
    if status:
        raise subprocess.CalledProcessError(status, command)
    return artifacts


def find_artifact(filenames, filename):
    artifacts = {path.resolve() for path in filenames if path.name == filename}
    if len(artifacts) != 1:
        found = ", ".join(map(str, sorted(artifacts))) or "none"
        raise ValueError(f"Expected one Cargo artifact named {filename}; found {found}")
    artifact = artifacts.pop()
    if not artifact.is_file():
        raise FileNotFoundError(f"Cargo reported a missing artifact: {artifact}")
    return artifact


if __name__ == "__main__":
    sys.exit(main())
