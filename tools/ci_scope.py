#!/usr/bin/env python3
"""Classify a commit diff into CI scenarios without hiding unknown changes.

The classifier is deliberately conservative: dependency manifests, toolchain and
workflow files, and any path it does not recognize force a full run.  Categories
are additive, so a mixed change gets the union of the affected checks.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

DOCS = ("README.md", "ARCHITECTURE.md")
GLOBAL_FILES = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "blood-tools/workspace.blood")
BLOOD_CORE_PREFIXES = (
    "blood-tools/bench-accuracy/",
    "blood-tools/bench-shared/",
    "blood-tools/check-bench-data/",
    "blood-tools/freeze-accuracy-base/",
    "blood-tools/make-dev-v4/",
    "blood-tools/make-eval-v3/",
    "blood-tools/memory-retention/",
    "blood-tools/property-gate/",
)
BLOOD_UI_PREFIXES = ("blood-tools/bench-ui-cost/",)
BLOOD_WINDOWS_PREFIXES = (
    "blood-tools/build-wasm/",
    "blood-tools/cargo-artifact/",
    "blood-tools/ci-windows-bundle/",
)
BLOOD_KNOWN_PREFIXES = BLOOD_CORE_PREFIXES + BLOOD_UI_PREFIXES + BLOOD_WINDOWS_PREFIXES
CORE_PREFIXES = (
    "crates/bench/",
    "crates/core/",
    "crates/dict/",
    "crates/memory/",
    "crates/protocol/",
    "crates/ranking/",
    "crates/rerank/",
    "dicts/",
) + BLOOD_CORE_PREFIXES
CORE_TOOLS = frozenset(
    {
        "tools/bench_accuracy.py",
        "tools/bench_data_manifest.json",
        "tools/bench_shared.py",
        "tools/bench_shard.sh",
        "tools/check_bench_data.py",
        "tools/fetch_dict.sh",
        "tools/fetch_ppocr.sh",
        "tools/fetch_rerank.sh",
        "tools/freeze_accuracy_base.py",
        "tools/make_dev_v4.py",
        "tools/make_eval_v3.py",
        "tools/property-gate.tsv",
        "tools/property_gate.py",
    }
) | frozenset(
    f"tools/accuracy-base-{suite}.json.gz" for suite in ("nightly", "release")
)
UI_PREFIXES = (
    "crates/core/",
    "crates/dict/",
    "crates/render/",
    "crates/bench/src/render/",
    "platforms/windows/server/src/ui/",
) + BLOOD_UI_PREFIXES
UI_FILES = frozenset(
    {
        "crates/bench/examples/ui-order-eval.rs",
        "dicts/eval-shared-v1.tsv",
        "tools/bench_ui_baseline.json",
        "tools/bench_ui_cost.py",
        "tools/fetch_dict.sh",
    }
)
PACKAGING_PREFIXES = (
    "installer/",
    "licenses/",
    "platforms/windows/installer/",
    "xtask/",
)
WIN_E2E_PREFIXES = ("platforms/windows/win-e2e/",)
WINDOWS_PREFIXES = (
    "crates/cli/",
    "crates/ext/",
    "crates/win-keys/",
    "extensions/",
    "platforms/windows/",
) + BLOOD_WINDOWS_PREFIXES
WINDOWS_TOOLS = frozenset(
    {
        "tools/build_wasm.py",
        "tools/cargo_artifact.py",
        "tools/ci_windows_bundle.py",
    }
)
KNOWN_CRATES = frozenset(
    {
        "bench",
        "cli",
        "core",
        "dict",
        "ext",
        "memory",
        "protocol",
        "ranking",
        "render",
        "rerank",
        "win-keys",
    }
)
KNOWN_WINDOWS_PACKAGES = frozenset(
    {"ext-host", "installer", "server", "settings", "tsf", "win-e2e"}
)
OUTPUTS = ("docs_only", "core", "ui_cost", "packaging", "win_e2e", "windows", "full")


def normalize(path: str) -> str:
    path = path.replace("\\", "/")
    return path[2:] if path.startswith("./") else path


def is_docs(path: str) -> bool:
    return path in DOCS or (path.startswith("docs/") and path.endswith(".md"))


def is_global(path: str) -> bool:
    return (
        path in GLOBAL_FILES
        or Path(path).name in ("Cargo.toml", "Cargo.lock")
        or path == ".cargo"
        or path.startswith(".cargo/")
        or path == ".github"
        or path.startswith(".github/")
    )


def is_known(path: str) -> bool:
    if is_docs(path) or is_global(path):
        return True
    if path in CORE_TOOLS or path in UI_FILES or path in WINDOWS_TOOLS:
        return True
    if path.startswith(BLOOD_KNOWN_PREFIXES):
        return True
    if path.startswith("crates/"):
        return path.split("/", 2)[1] in KNOWN_CRATES
    if path.startswith("platforms/windows/"):
        return path.split("/", 3)[2] in KNOWN_WINDOWS_PACKAGES
    if path.startswith("tools/"):
        return False
    return path.startswith(("dicts/", "extensions/", "installer/", "licenses/", "xtask/"))


def classify(paths, *, baseline_missing: bool = False, reason: str = "") -> dict[str, bool]:
    """Return the scenario flags for a list of repository-relative paths."""
    paths = [normalize(path) for path in paths if path]
    full = baseline_missing
    flags = {name: False for name in OUTPUTS}
    for path in paths:
        if is_global(path) or not is_known(path):
            full = True
    flags["full"] = full
    if not paths or full:
        flags["docs_only"] = False
    else:
        flags["docs_only"] = all(is_docs(path) for path in paths)
    for path in paths:
        if path.startswith(CORE_PREFIXES) or path in CORE_TOOLS:
            flags["core"] = True
        if (
            path.startswith(UI_PREFIXES)
            or path in UI_FILES
            or path.startswith("platforms/windows/server/src/candidate_panel")
        ):
            flags["ui_cost"] = True
        if path.startswith(PACKAGING_PREFIXES):
            flags["packaging"] = True
        if path.startswith(WIN_E2E_PREFIXES):
            flags["win_e2e"] = True
        if path.startswith(WINDOWS_PREFIXES) or path in WINDOWS_TOOLS:
            flags["windows"] = True
    if full:
        flags["docs_only"] = False
    if reason:
        flags["reason"] = reason
    return flags


def parse_diff_z(data: str) -> list[str]:
    return [item for item in data.split("\0") if item]


def changed_files(root: Path, base: str, head: str = "HEAD") -> list[str]:
    output = subprocess.run(
        ["git", "-C", str(root), "diff", "--no-renames", "--name-only", "-z", base, head],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    return parse_diff_z(output.stdout)


def forced(reason: str) -> dict[str, bool]:
    return classify([], baseline_missing=True, reason=reason)


def write_outputs(flags: dict[str, bool], stream=None) -> None:
    stream = stream or sys.stdout
    for name in OUTPUTS:
        print(f"{name}={'true' if flags[name] else 'false'}", file=stream)
    if flags.get("reason"):
        print(f"::notice::CI scope: {flags['reason']}")
    summary = ", ".join(f"{name}={str(flags[name]).lower()}" for name in OUTPUTS)
    print(f"CI scope: {summary}", file=sys.stderr)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--base", help="Baseline commit for git diff")
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--full", action="store_true", help="Force a full run")
    parser.add_argument(
        "--github-actions",
        action="store_true",
        help="Append the boolean outputs to GITHUB_OUTPUT",
    )
    args = parser.parse_args(argv)
    if args.github_actions:
        output = Path(os.environ["GITHUB_OUTPUT"])
        with output.open("a", encoding="utf-8") as stream:
            return emit(args, stream)
    return emit(args)


def emit(args, stream=None) -> int:
    if args.full:
        flags = forced("forced full run")
    elif not args.base:
        flags = forced("no baseline commit; running the full suite")
    else:
        try:
            files = changed_files(args.root, args.base, args.head)
        except (OSError, subprocess.CalledProcessError) as error:
            flags = forced(f"git diff failed ({error}); running the full suite")
        else:
            flags = classify(files, reason=f"{len(files)} changed file(s)")
    write_outputs(flags, stream)
    return 0


if __name__ == "__main__":
    sys.exit(main())
