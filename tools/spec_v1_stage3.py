#!/usr/bin/env python3
"""Local V1 regression probes. A successful run does not authorize release."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import uuid
from datetime import UTC, datetime

ROOT = Path(__file__).resolve().parents[1]
GATES = ("G0", "G1", "G2", "G3", "G4")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def completed_packages():
    return sorted(p.parent for p in ROOT.glob("runs/*/stage2/manifest.sig")
                  if (p.parent / "report.json").is_file())


def package(path):
    if path is None:
        found = completed_packages()
        if not found:
            subprocess.run([sys.executable, "tools/spec_v1.py", "pack", "release"],
                           cwd=ROOT, check=True)
            found = completed_packages()
        path = found[-1]
    report = json.loads((path / "report.json").read_bytes())
    if report["status"] != "pass":
        raise ValueError("incomplete stage2 run")
    for name in ("base.lyb", "language.lym"):
        if digest(path / name) != report["assets"][name]["sha256"]:
            raise ValueError("stage2 digest mismatch " + name)
    return path.resolve(), report["assets"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group", choices=["gates"])
    parser.add_argument("action", choices=["run"])
    parser.add_argument("gates", nargs="*")
    parser.add_argument("--assets", type=Path)
    parser.add_argument("--traces", type=int, default=100000)
    args = parser.parse_args()
    gates = set(args.gates or GATES)
    if gates.difference(GATES) or args.traces < 20000:
        parser.error("choose G0 through G4, at least 20000 traces")
    run = datetime.now(UTC).strftime("%Y%m%dT%H%M%S%fZ-") + uuid.uuid4().hex[:8]
    dest = ROOT / "runs" / run / "stage3"
    dest.mkdir(parents=True)
    metrics = {}
    report = dict(requested=sorted(gates), run_id=run, seed=42, device=platform.platform(),
                  head=subprocess.check_output(["git", "rev-parse", "HEAD"],
                                               cwd=ROOT, text=True).strip(),
                  experimental=True, release_verified=False, retraining_required=True,
                  intervals=None, metrics=metrics, failed_ids=[], unavailable_ids=[],
                  scope="Local regression only. No validated quality buckets, blind labels, "
                        "Windows runtime, production baseline or trained neural model.")
    env = dict(os.environ, V1_TRACES=str(args.traces))
    env.pop("V1_EVAL", None)
    try:
        tests = []
        if "G0" in gates:
            tests.extend(["oracle", "calibration"])
        if gates - {"G4"}:
            path, report["loaded_files"] = package(args.assets)
            env["V1_ASSETS"] = str(path)
            tests.append("installed")
        if gates & {"G2", "G3"}:
            env["V1_EVAL"] = "1"
            report["sample"] = dict(file="dicts/eval-clean-extra.tsv", selection="first 32 eligible",
                                    sha256=digest(ROOT / "dicts/eval-clean-extra.tsv"))
        if "G4" in gates:
            tests.append("traces")
        for name in tests:
            ident = "v1::stage3::" + name
            result = subprocess.run(["cargo", "test", "--offline", "--locked", "--release",
                                     "-p", "lueying-core", "--lib", ident, "--", "--exact",
                                     "--include-ignored", "--nocapture"], cwd=ROOT, env=env,
                                    text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            (dest / (name + ".log")).write_text(result.stdout)
            for key, data in re.findall(r"STAGE3 (\w+) (\{.*\})", result.stdout):
                metrics[key] = json.loads(data)
            if result.returncode or "test result: ok. 1 passed" not in result.stdout:
                report["failed_ids"].append(ident)
                print(result.stdout[-1500:], file=sys.stderr)
        if "G3" in metrics and metrics["G2"]["long"]:
            metrics["filtered_fraction"] = 1 - metrics["G3"]["long"] / metrics["G2"]["long"]
        report["unavailable_ids"].extend(sorted(gates.difference(metrics)))
    except (OSError, ValueError, KeyError, IndexError, subprocess.CalledProcessError) as exc:
        report["unavailable_ids"].append(str(exc))
    code = 1 if report["failed_ids"] else 2 if report["unavailable_ids"] else 0
    report.update(exit_code=code, status=["regression_completed", "fail", "incomplete"][code])
    (dest / "report.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    print(report["status"], metrics, dest / "report.json")
    return code


if __name__ == "__main__":
    sys.exit(main())
