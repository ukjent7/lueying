#!/usr/bin/env python3
"""Offline stage 1 checks. Each invocation gets its own stage1/report.json."""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
CORE = "lueying-core"
BRIDGE = ("lueying-server", "v1_shadow::tests::v1_shadow")
PROTOCOL = ("lueying-protocol", "v1_tests::v1_identity")


def core(*names):
    return [(CORE, "v1::tests::" + name) for name in names]


TASKS = {
    "action-diff": core("action_diff", "action_quality", "action_slots", "action_sparse"),
    "session-replay": core("session_replay") + [BRIDGE],
    "session-stale": core("session_stale") + [PROTOCOL],
    "ack-matrix": core("ack_matrix", "ack_window"),
    "session-fuzz": core("session_fuzz", "ack_window"),
    "shadow-legacy": core("shadow_legacy") + [BRIDGE],
}


def run(report, dest, traces):
    task = report["task"]
    env = dict(os.environ, V1_SEED=str(report["seed"]), V1_TRACES=str(traces))
    for package, test in TASKS[task]:
        command = ["cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                   test, "--", "--exact", "--nocapture"]
        result = subprocess.run(command, cwd=ROOT, text=True, errors="replace", env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        log = result.stdout
        (dest / (test.split("::")[-1] + ".log")).write_text(log, encoding="utf-8")
        if result.returncode:
            report["failed_ids"].append(test)
            report["failed_ids"].extend(re.findall(r"trace \d+", log))
            print(log[-2000:], file=sys.stderr)
            continue
        if "test result: ok. 1 passed" not in log:
            report["unavailable_ids"].append(test)
            continue
        metrics = {k: int(v) for k, v in re.findall(r"METRIC (\w+) (\d+)", log)}
        report["buckets"].update(metrics)
        report["passed_ids"].append(test)
        if test.endswith("session_fuzz"):
            report["executed"] = metrics.get("traces", 0)
        elif task != "session-fuzz":
            report["executed"] += 1
    if report["failed_ids"] or report["unavailable_ids"]:
        return
    if task == "session-fuzz" and report["executed"] == traces:
        report["violations"] = dict(unauthorized=0, duplicate_learning=0, stale_page=0,
                                    illegal_consumption=0)
    if task == "shadow-legacy":
        report.update(unexplained_differences=[], external_side_effects=0,
                      runtime_baselines={key: "unobserved" for key in ("P", "L", "O")})
    if task in ("ack-matrix", "shadow-legacy"):
        report["learning_exclusions"] = ["partial", "unproven", "cancelled", "unknown",
                                         "end_failed", "stale", "revoked", "replayed"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group")
    parser.add_argument("action")
    parser.add_argument("--traces", type=int, default=100000)
    args = parser.parse_args()
    task = args.group + "-" + args.action
    if task not in TASKS:
        parser.error("choose " + ", ".join(TASKS))
    started = time.monotonic()
    run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ-") + uuid.uuid4().hex[:8]
    dest = ROOT / "runs" / run_id / "stage1"
    report = dict(task=task, run_id=run_id, executed=0, passed_ids=[], failed_ids=[],
                  expected=args.traces if task == "session-fuzz" else len(TASKS[task]),
                  unavailable_ids=[], release_verified=False, device=platform.platform(),
                  scope="in-memory Core and synthetic host replay", buckets={}, intervals=None,
                  loaded_files=None)
    try:
        config = json.loads((ROOT / "spec-v1/run.json").read_text(encoding="utf-8"))
        output = (ROOT / config["output"]).resolve()
        if (ROOT not in output.parents or config["schema"] != 1 or config["shard"] != [0, 1]
                or config["policy"] != "stage0_local_only" or not config["authorization"]
                or not isinstance(config["seed"], int) or args.traces < 0):
            raise ValueError("unsupported run configuration")
        dest = output / run_id / "stage1"
        dest.mkdir(parents=True)
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True)
        report.update(config=config, seed=config["seed"], head=head.strip())
        if report["expected"]:
            run(report, dest, args.traces)
    except FileNotFoundError as exc:
        report["unavailable_ids"].append(str(exc))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        report["failed_ids"].append(str(exc))
    code = 0
    if report["failed_ids"]:
        code = 1
    elif (report["unavailable_ids"] or not report["executed"]
          or report["executed"] != report["expected"]):
        code = 2
    report.update(exit_code=code, status=["pass", "fail", "incomplete"][code],
                  elapsed_s=round(time.monotonic() - started, 3))
    dest.mkdir(parents=True, exist_ok=True)
    path = dest / "report.json"
    path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{task} {report['status']} {report['executed']}/{report['expected']} "
          f"{report['elapsed_s']}s {report['buckets']} {path.relative_to(ROOT)}")
    return code


if __name__ == "__main__":
    sys.exit(main())
