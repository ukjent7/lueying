#!/usr/bin/env python3
"""Local stage 2 verification. Each command gets a fresh evidence directory."""

import argparse
import json
import os
import struct
import subprocess
import sys
import uuid
from datetime import UTC, datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "dict/v1"))
import build
import faults
import release as rel

TASKS = [
    "facts-build",
    "facts-audit",
    "pack-base",
    "readings-exhaustive",
    "pack-language",
    "model-parity",
    "pack-release",
    "pack-reproduce",
    "update-faults",
]


def run(task, out, r):
    config = json.loads(Path("spec-v1/run.json").read_bytes())
    build.check(
        config["seed"] == 42
        and config["policy"] == "stage0_local_only"
        and config["inputs"]["data"] == str(build.inputs[0].parent),
        "configuration",
    )
    r.update(
        config=config,
        head=subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
    )
    r["facts"] = build.facts(out)
    r["evidence"] = {
        p.name: rel.describe(p.read_bytes())
        for p in sorted(out.iterdir())
        if p.is_file()
    }
    if task.startswith("facts"):
        return len(r["facts"])
    subprocess.run(
        [
            "cargo",
            "build",
            "--offline",
            "--release",
            "-p",
            "lueying-dict",
            "--bin",
            "v1check",
        ],
        check=True,
    )
    files = {}
    if task not in ("pack-language", "model-parity"):
        files[rel.BASE] = build.base(out)
        rel.validate("base", files[rel.BASE])
        (out / rel.BASE).write_bytes(files[rel.BASE])
    if task not in ("pack-base", "readings-exhaustive"):
        files[rel.LM] = build.language(out)
        rel.validate("language", files[rel.LM])
        (out / rel.LM).write_bytes(files[rel.LM])
    r["assets"] = {n: rel.describe(b) for n, b in files.items()}
    if task == "readings-exhaustive":
        build.oracle(out)
        r["expected"] = 3 * len((out / "oracle.tsv").read_text().splitlines())
        r["G1"] = rel.validate(
            "exhaustive",
            files[rel.BASE],
            out / "facts.tsv",
            out / "channel.tsv",
            out / "oracle.tsv",
        )
        return r["G1"]["queries"] * 3
    if task == "model-parity":
        with build.inputs[5].open("rb") as f:
            n, e = struct.unpack("<II", f.read(8))
        r["expected"] = n + e + 3 * ((n + 126) // 127 + int((n - 1) % 127 != 0))
        r["G2_read_only"] = rel.validate("parity", files[rel.LM], build.inputs[5])
        return sum(r["G2_read_only"].values())
    if task == "pack-language":
        (out / "manifest.json").write_bytes(
            build.dump(
                {
                    "experimental": True,
                    "retraining_required": True,
                    "description": "实验对照表、不可直接发布",
                    "files": r["assets"],
                    "release_allowed": False,
                }
            )
        )
    if len(files) == 1:
        return 1
    raw = rel.manifest(out, files)
    r["manifest"] = rel.describe(raw)
    key, public = rel.test_key(out)
    (out / "test-only.pub").write_bytes(public)
    package = {**files, "manifest.json": raw, "manifest.sig": rel.signature(raw, key)}
    for name in ("manifest.json", "manifest.sig"):
        (out / name).write_bytes(package[name])
    store = rel.CandidateStore(out / "generations", public)
    store.install(package)
    build.check(store.recover() == files, "release")
    if task == "pack-reproduce":
        other = out / "repeat"
        other.mkdir()
        build.facts(other)
        again = {rel.BASE: build.base(other), rel.LM: build.language(other)}
        build.check(
            again == files and rel.manifest(other, again) == raw, "reproducibility"
        )
        r["repeat"] = {n: rel.describe(b) for n, b in again.items()}
    if task == "update-faults":
        r["G7"] = faults.faults(out, files, json.loads(raw), key, public)
        return len(r["G7"])
    return 3


def main():
    os.chdir(ROOT)
    parser = argparse.ArgumentParser()
    parser.add_argument("group")
    parser.add_argument("action")
    args = parser.parse_args()
    task = args.group + "-" + args.action
    if task not in TASKS:
        parser.error(", ".join(TASKS))
    ident = datetime.now(UTC).strftime("%Y%m%dT%H%M%S%fZ") + "-" + uuid.uuid4().hex[:8]
    out = Path("runs") / ident / "stage2"
    out.mkdir(parents=True)
    r = {
        "task": task,
        "run_id": ident,
        "executed": 0,
        "expected": {
            "facts-build": 11,
            "facts-audit": 11,
            "pack-base": 1,
            "pack-language": 1,
            "pack-release": 3,
            "pack-reproduce": 3,
            "update-faults": 69,
        }.get(task, 0),
        "failed_ids": [],
        "unavailable_ids": [],
        "experimental": True,
        "retraining_required": True,
        "release_verified": False,
    }
    try:
        count = run(task, out, r)
        r.update(executed=count)
        code = 0 if count and count == r["expected"] else 2
    except FileNotFoundError as e:
        r["unavailable_ids"].append(str(e))
        code = 2
    except (
        struct.error,
        ValueError,
        OSError,
        RuntimeError,
        IndexError,
        KeyError,
        TypeError,
        AssertionError,
        subprocess.CalledProcessError,
    ) as e:
        import traceback

        traceback.print_exc()
        r["failed_ids"].append(repr(e))
        code = 1
    r.update(exit_code=code, status=["pass", "fail", "incomplete"][code])
    r["digest"] = build.sha(build.dump(r)).hex()
    (out / "report.json").write_bytes(build.dump(r))
    print(task, r["status"], r["executed"], out / "report.json")
    return code


if __name__ == "__main__":
    sys.exit(main())
