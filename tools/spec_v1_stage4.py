#!/usr/bin/env python3
"""Stage 4 Personal Data & ProfileView runner (pure Python stdlib).

Usage:
  python3 tools/spec_v1_stage4.py profile migrate-check
  python3 tools/spec_v1_stage4.py gates run G4_profile G5
  python3 tools/spec_v1_stage4.py
"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import platform
import re
import subprocess
import sys
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]

SUITES = {
    "migrate-check": [
        ("lueying-server", "v1_profile::tests::migrate_check_manual_preservation_and_diff_blocking"),
        ("lueying-server", "v1_profile::tests::migrate_check_untranslatable_auto_quarantine"),
        ("lueying-server", "v1_profile::tests::migrate_check_single_writer_handoff_enforced"),
        ("lueying-server", "v1_profile::tests::migrate_check_deletion_watermark_preserved_across_engine_rollback"),
    ],
    "G4_profile": [
        ("lueying-core", "v1::profile::tests::permission_gated_projection_returns_empty_with_zero_storage_probes"),
        ("lueying-core", "v1::profile::tests::scoring_formula_decay_cap_demotion_and_single_source_dedup"),
        ("lueying-core", "v1::profile::tests::cross_app_scope_isolation_and_latin_prefix_lookup"),
        ("lueying-core", "v1::profile::tests::exact_commit_revocation_cascades_to_dependent_phrases_and_protects_parents"),
        ("lueying-core", "v1::profile::tests::recent_commit_window_cap_2048_never_folds_protected_parent_ahead_of_child"),
        ("lueying-core", "v1::profile::tests::internal_token_ids_and_sensitive_text_are_rejected"),
        ("lueying-server", "v1_profile::tests::g4_privacy_unknown_private_empty_zero_probes"),
        ("lueying-server", "v1_profile::tests::g4_cross_app_isolation_and_single_source_dedup"),
        ("lueying-server", "v1_profile::tests::g4_commit_undo_and_dependent_phrase_cascade"),
        ("lueying-server", "v1_profile::tests::g4_revocation_epoch_invalidation"),
    ],
    "G5": [
        ("lueying-core", "v1::profile::tests::auto_lexeme_cap_10000_evicts_lowest_utility_and_preserves_manual"),
        ("lueying-core", "v1::profile::tests::deletion_watermark_prevents_backup_resurrection_and_permission_epoch_fences_stale"),
        ("lueying-server", "v1_profile::tests::g5_deletion_non_resurrection_across_ab_backup_slots"),
        ("lueying-server", "v1_profile::tests::g5_untrusted_corrupt_store_fails_closed_quarantined"),
        ("lueying-server", "memory_store::v1_disk::tests::g5_fault_matrix_1000_rounds"),
    ],
}

TEST_LINE_RE = re.compile(
    r"^test\s+(\S+)\s+\.\.\.\s+(?:[^\n]*\n)*?(ok|FAILED|ignored)\s*$",
    re.MULTILINE,
)
SUMMARY_RE = re.compile(
    r"^test result:\s+(ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored;",
    re.MULTILINE,
)
METRIC_RE = re.compile(r"METRIC\s+(\w+)\s+(\d+)")


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group", nargs="?", choices=["profile", "gates", "all"], default="all")
    parser.add_argument("action", nargs="?")
    parser.add_argument("targets", nargs="*")
    args = parser.parse_args(argv)

    if args.group == "all":
        return "stage4-all", ["migrate-check", "G4_profile", "G5"]
    if args.group == "profile":
        if args.action != "migrate-check" or args.targets:
            parser.error("expected: profile migrate-check")
        return "profile-migrate-check", ["migrate-check"]
    if args.group == "gates":
        if args.action != "run":
            parser.error("expected: gates run [G4_profile] [G5]")
        chosen = args.targets or ["G4_profile", "G5"]
        invalid = [g for g in chosen if g not in ("G4_profile", "G5")]
        if invalid:
            parser.error(f"unsupported gates: {', '.join(invalid)} (choose G4_profile, G5)")
        # Preserve caller order without duplicates.
        ordered = list(dict.fromkeys(chosen))
        return "gates-run", ordered
    parser.error("invalid arguments")


def run_package_tests(package, tests, log_path):
    cmd = [
        "cargo",
        "test",
        "--offline",
        "--locked",
        "-p",
        package,
        "--lib",
        "--",
        "--exact",
        "--nocapture",
        "--test-threads=1",
        *tests,
    ]
    proc = subprocess.run(
        cmd,
        cwd=ROOT,
        text=True,
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    log_path.write_text(proc.stdout, encoding="utf-8")
    statuses = {name: status for name, status in TEST_LINE_RE.findall(proc.stdout)}
    metrics = {k: int(v) for k, v in METRIC_RE.findall(proc.stdout)}
    summary = SUMMARY_RE.search(proc.stdout)
    # Cross-check summary counts against matched test lines.
    if summary is None or int(summary.group(2)) != sum(1 for v in statuses.values() if v == "ok"):
        statuses = {}
    return proc.returncode, statuses, metrics, proc.stdout


def main(argv=None):
    task, selected_suites = parse_args(sys.argv[1:] if argv is None else argv)
    started = time.monotonic()
    run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ-") + uuid.uuid4().hex[:8]
    dest = ROOT / "runs" / run_id / "stage4"

    expected_items = []
    for suite in selected_suites:
        expected_items.extend(SUITES[suite])

    report = {
        "stage": 4,
        "task": task,
        "requested": selected_suites,
        "run_id": run_id,
        "executed": 0,
        "expected": len(expected_items),
        "passed_ids": [],
        "failed_ids": [],
        "unavailable_ids": [],
        "gates": {},
        "metrics": {},
        "release_verified": False,
        "device": platform.platform(),
        "scope": "Stage 4 personal profile projection, migration, G4_profile and G5 durability checks",
    }

    try:
        cfg_path = ROOT / "spec-v1" / "run.json"
        if cfg_path.is_file():
            config = json.loads(cfg_path.read_text(encoding="utf-8"))
            output_root = (ROOT / config.get("output", "runs")).resolve()
            if ROOT not in output_root.parents and output_root != ROOT:
                raise ValueError("output directory escapes repository root")
            dest = output_root / run_id / "stage4"
            report["seed"] = config.get("seed", 42)
            report["config"] = config
        else:
            report["seed"] = 42

        dest.mkdir(parents=True, exist_ok=True)
        head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        report["head"] = head

        # Group requested tests by package so each crate builds & runs once.
        by_package = {}
        for package, test_name in expected_items:
            by_package.setdefault(package, [])
            if test_name not in by_package[package]:
                by_package[package].append(test_name)

        all_statuses = {}
        for package, tests in by_package.items():
            rc, statuses, metrics, raw_log = run_package_tests(
                package, tests, dest / f"{package}.log"
            )
            report["metrics"].update(metrics)
            for t in tests:
                all_statuses[(package, t)] = statuses.get(t)
            if rc != 0:
                print(raw_log[-2000:], file=sys.stderr)

        for suite in selected_suites:
            suite_items = SUITES[suite]
            s_passed, s_failed, s_unavail = [], [], []
            for package, test_name in suite_items:
                ident = f"{package}::{test_name}"
                st = all_statuses.get((package, test_name))
                if st == "ok":
                    s_passed.append(ident)
                    report["passed_ids"].append(ident)
                elif st == "FAILED":
                    s_failed.append(ident)
                    report["failed_ids"].append(ident)
                else:
                    s_unavail.append(ident)
                    report["unavailable_ids"].append(ident)
            report["gates"][suite] = {
                "status": "fail" if s_failed else ("incomplete" if s_unavail else "pass"),
                "executed": len(s_passed),
                "expected": len(suite_items),
                "passed_ids": s_passed,
                "failed_ids": s_failed,
                "unavailable_ids": s_unavail,
            }

        report["executed"] = len(report["passed_ids"])
        if not report["failed_ids"] and not report["unavailable_ids"]:
            report["violations"] = {
                "unauthorized_projection": 0,
                "cross_domain_promotion": report["metrics"].get("cross_domain", 0),
                "deletion_resurrections": report["metrics"].get("resurrections", 0),
                "plaintext_degradations": report["metrics"].get("plaintext", 0),
                "false_durable_acks": report["metrics"].get("false_durable_ack", 0),
                "manual_records_dropped": 0,
            }
    except FileNotFoundError as exc:
        report["unavailable_ids"].append(str(exc))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        report["failed_ids"].append(str(exc))

    if report["failed_ids"]:
        code = 1
    elif report["unavailable_ids"] or report["executed"] != report["expected"] or not report["expected"]:
        code = 2
    else:
        code = 0

    report["exit_code"] = code
    report["status"] = ["pass", "fail", "incomplete"][code]
    report["elapsed_s"] = round(time.monotonic() - started, 3)

    dest.mkdir(parents=True, exist_ok=True)
    report_path = dest / "report.json"
    report_path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    rel = report_path.relative_to(ROOT)
    print(
        f"stage4 {task} {report['status']} {report['executed']}/{report['expected']} "
        f"{report['elapsed_s']}s {rel}"
    )
    return code


if __name__ == "__main__":
    sys.exit(main())
