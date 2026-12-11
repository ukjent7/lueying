#!/usr/bin/env python3
"""Build with Cargo and locate exact artifacts from compiler-artifact messages.

The original single-artifact interface is unchanged:

    cargo_artifact.py --output target/release/foo.exe foo.exe -- --release ...

Several artifacts can be collected from one Cargo invocation by repeating
``--artifact NAME[=OUTPUT]``:

    cargo_artifact.py \
      --artifact foo.exe=target/release/foo.exe \
      --artifact bar.exe \
      -- --release -p foo -p bar
"""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import sys


def parse_artifacts(specs):
    """Parse repeated ``NAME`` / ``NAME=OUTPUT`` options."""
    result = []
    for spec in specs:
        name, separator, output = spec.partition("=")
        if not name:
            raise ValueError("--artifact needs a non-empty artifact filename")
        result.append((name, Path(output) if separator else None))
    return result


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


def place(artifact, output):
    """Copy ``artifact`` to ``output`` when requested; return the final path."""
    if output is None:
        return artifact
    output.parent.mkdir(parents=True, exist_ok=True)
    output = output.resolve()
    if artifact != output:
        shutil.copy2(artifact, output)
    return output


def collect(artifacts, specs):
    """Resolve and place every ``(name, output)`` spec from one build result."""
    return [place(find_artifact(artifacts, name), output) for name, output in specs]


def main(argv=None):
    raw = list(sys.argv[1:] if argv is None else argv)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="Copy the artifact to this file")
    parser.add_argument(
        "--artifact",
        action="append",
        default=[],
        metavar="NAME[=OUTPUT]",
        help="Collect another artifact by exact filename, optionally copying it to OUTPUT",
    )
    parser.add_argument("filename", nargs="?", help="Exact artifact filename from Cargo")
    parser.add_argument("cargo_args", nargs=argparse.REMAINDER)
    # Split on the conventional ``--`` ourselves. With no positional filename an
    # optional positional followed by REMAINDER would otherwise consume the first
    # Cargo argument as the filename in multi-artifact mode.
    if "--" in raw:
        split = raw.index("--")
        args = parser.parse_args(raw[:split])
        cargo_args = raw[split + 1 :]
    else:
        args = parser.parse_args(raw)
        cargo_args = args.cargo_args
    if not cargo_args:
        parser.error("pass the Cargo build arguments after the artifact name")
    if args.filename is None and not args.artifact:
        parser.error("pass an artifact filename or at least one --artifact")
    if args.filename is None and args.output is not None:
        parser.error("--output requires the positional artifact filename")
    try:
        specs = parse_artifacts(args.artifact)
        artifacts = build(cargo_args)
        outputs = []
        if args.filename is not None:
            outputs.append(place(find_artifact(artifacts, args.filename), args.output))
        outputs.extend(collect(artifacts, specs))
    except subprocess.CalledProcessError as error:
        return error.returncode
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    for output in outputs:
        print(output)
    return 0


if __name__ == "__main__":
    sys.exit(main())
