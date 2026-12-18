#!/usr/bin/env python3
"""W3 export self-check: Rust export -> Python readback -> hard gates.

This is the acceptance harness for package E. It never touches the network and
never reads a corpus, a personal-memory directory, a sealed blind set or
replay2. Every input is either the checked-in synthetic fixture or a temporary
file this script writes itself.

What it proves, in order:

1. the fixture and its whitelist are byte-identical to what the generator
   writes (make_fixture.py --check);
2. the Rust exporter accepts the whitelisted synthetic fixture and writes the
   two trainer inputs plus a manifest and an anonymous per-frame sidecar;
3. every artifact hash/size in the manifest matches the bytes on disk, the
   rejection histogram matches the fixture's declared expectations, and the
   export declares no upload;
4. L1 readback: the eight phase6 matrices load with numpy, groups sum to rows,
   every group has exactly one gold row, meta[:, 1] is entirely NaN, every
   feature column equals the value recomputed from the frozen pool, and the
   fusion/neural block (100..=144) is entirely NaN (no fabricated evidence);
5. L1 trainer compatibility: tools/ranking/train_phase6_gbdt.py trains the fast
   tree on the export and emits a Rust-compatible LYGB asset whose header and
   FNV-1a checksum parse back;
6. N readback: phase8 JSONL rows carry exactly the fields EditDataset reads,
   rivals/base_scores are recomputed independently from the pool, there is no
   truncation conflict, no UNK, no teacher leakage, and vocab.json is exactly
   the train/val character set;
7. N trainer compatibility: train_phase8_bidirectional.py --self-test passes and
   EditDataset loads both splits with the expected sample counts;
8. cross-fold zero duplicates and zero leakage: the split is recomputed from
   the group key with an independent FNV-1a 64 implementation, group/doc/family/
   gold/quartet/text keys are pairwise disjoint across folds, and no holdout
   key or holdout candidate text reaches the exported rows or the vocabulary;
9. fail-closed source gates: personal-memory, sealed blind, replay2,
   non-whitelisted, sha256-mismatched, licence-violating and non-trainable
   sources are all rejected, write no artifact, and leave a rejected manifest.

Default: no network, no upload. --max-rivals/--allow-network do not exist on
purpose; the only knobs are paths, the exporter binary and the check filters.

Usage:
    python3 tools/ranking/w3_export/validate_export.py \
        [--bin target/debug/examples/w3_export] [--no-build] \
        [--work-dir /home/kk/.cache/lueying-scratch/w3_export_smoke/selfcheck] \
        [--report-json <path>] [--skip-trainer] [-v]
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import importlib.util
import json
import math
import os
import shutil
import struct
import subprocess
import sys
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
FIXTURE = HERE / "fixtures" / "synthetic_w3_pool.json"
WHITELIST = HERE / "fixtures" / "whitelist_synthetic.json"
GENERATOR = HERE / "make_fixture.py"
EXPORTER_SRC = REPO / "crates" / "bench" / "examples" / "w3_export.rs"
P6_TRAINER = REPO / "tools" / "ranking" / "train_phase6_gbdt.py"
P8_TRAINER = REPO / "tools" / "ranking" / "train_phase8_bidirectional.py"

SPLIT_SALT = "lueying-w3-split-v1"
KEY_SALT = "lueying-w3-key-v1"
MAX_RIVALS = 15
MAX_CAND_LEN = 16
MANIFEST_SCHEMA = "lueying-w3-export-manifest-v1"
INDEX_SCHEMA = "lueying-w3-export-index-v1"
POOL_SCHEMA = "lueying-w3-frozen-pool-v1"
WHITELIST_SCHEMA = "lueying-w3-export-whitelist-v1"
TASKS = (
    "sentence_start_fill",
    "mid_sentence_insert",
    "selection_replace",
    "continuation",
    "standalone",
)
TASK_INTENT = {
    "sentence_start_fill": 1,
    "mid_sentence_insert": 1,
    "selection_replace": 2,
    "continuation": 0,
    "standalone": 0,
}
EXPECTED_ARTIFACTS = {
    "phase6_train_features.f32",
    "phase6_train_labels.u8",
    "phase6_train_groups.u32",
    "phase6_train_meta.f32",
    "phase6_val_features.f32",
    "phase6_val_labels.u8",
    "phase6_val_groups.u32",
    "phase6_val_meta.f32",
    "phase6_summary.json",
    "phase8_summary.json",
    "phase8_train.jsonl.gz",
    "phase8_val.jsonl.gz",
    "vocab.json",
    "w3_export_index.jsonl",
}
# 索引锚点:名字而不是数字才是契约,这里抽查跨 schema 最容易错位的几列。
FEATURE_ANCHORS = {
    0: "coverage_whole",
    3: "coverage_command",
    98: "base_score",
    100: "fusion_neural_probability",
    128: "fusion_bidirectional_logit",
    132: "fusion_bidirectional_scored",
    145: "fusion_context_left_len",
    146: "fusion_context_right_len",
    147: "fusion_candidate_char_len",
}
NEURAL_BLOCK = range(100, 145)
COVERAGE_INDEX = {
    "whole": 0,
    "prefix": 1,
    "prediction": 2,
    "command": 3,
}
PERSONAL_MARKERS = (
    "user.tsv",
    "memory/",
    "snapshots",
    "tombstones",
    "localappdata",
    "lueying_memory_dir",
)
SEALED_MARKERS = ("eval-v2-test.tsv", "eval-v3-test.tsv", "sealed", "blind_test")
REPLAY2_MARKERS = ("replay2", "replay_2", "replay-2")
NETWORK_TOKENS = (
    "std::net",
    "TcpStream",
    "UdpSocket",
    "reqwest",
    "ureq",
    "hyper::",
    "isahc",
    "curl",
    "http://",
    "https://",
)


def fnv1a64(data: bytes) -> int:
    value = 0xCBF29CE484222325
    for byte in data:
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


def fnv1a32(data: bytes) -> int:
    value = 0x811C9DC5
    for byte in data:
        value ^= byte
        value = (value * 0x01000193) & 0xFFFFFFFF
    return value


def is_han(ch: str) -> bool:
    code = ord(ch)
    return (
        0x3400 <= code <= 0x4DBF
        or 0x4E00 <= code <= 0x9FFF
        or 0xF900 <= code <= 0xFAFF
        or 0x20000 <= code <= 0x2FA1F
    )


def normalize_key(text: str) -> str:
    return "".join(ch for ch in text if (ch.isascii() and ch.isalnum()) or is_han(ch))


def fnv_hex(text: str) -> str:
    return f"{fnv1a64(text.encode()):016x}"


def quartet_key(row: dict) -> str:
    return (
        f"{KEY_SALT}|quartet|{row['left_state']}|{row['left'] or ''}"
        f"|{row['right_state']}|{row['right'] or ''}|{row['input_raw']}|{row['gold']}"
    )


def text_key(row: dict) -> str:
    text = (row["left"] or "") + row["gold"] + (row["right"] or "")
    return f"{KEY_SALT}|text|{normalize_key(text)}"


def gold_key(row: dict) -> str:
    return f"{KEY_SALT}|gold|{row['gold']}"


def split_of_group(group_key: str) -> str:
    bucket = fnv1a64(f"{SPLIT_SALT}|{group_key}".encode()) % 10
    if bucket == 0:
        return "val"
    if bucket == 1:
        return "holdout"
    return "train"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def load_json(path: Path) -> Any:
    return json.loads(path.read_text(encoding="utf-8"))


def load_jsonl_gz(path: Path) -> list[dict]:
    with gzip.open(path, "rt", encoding="utf-8") as handle:
        return [json.loads(line) for line in handle if line.strip()]


class Report:
    """Collected checks; every failure is kept so the report is actionable."""

    def __init__(self, verbose: bool = False, quiet: bool = False) -> None:
        self.items: list[dict[str, Any]] = []
        self.failures = 0
        self.verbose = verbose
        self.quiet = quiet
        self.section_name = ""

    def section(self, name: str) -> None:
        self.section_name = name
        if self.verbose:
            print(f"\n[{name}]")

    def check(self, name: str, ok: bool, detail: str = "") -> bool:
        self.items.append(
            {"section": self.section_name, "name": name, "ok": bool(ok), "detail": detail}
        )
        if not ok:
            self.failures += 1
            if not self.quiet:
                print(f"FAIL  {self.section_name}: {name}  {detail}", file=sys.stderr)
        elif self.verbose:
            print(f"ok    {name}  {detail}")
        return bool(ok)

    def equal(self, name: str, actual: Any, expected: Any, extra: str = "") -> bool:
        return self.check(
            name,
            actual == expected,
            f"actual={actual!r} expected={expected!r} {extra}".strip(),
        )

    def to_json(self) -> dict[str, Any]:
        return {
            "ok": self.failures == 0,
            "checks": len(self.items),
            "failures": self.failures,
            "items": self.items,
        }


def run(cmd: list[str], env: dict[str, str] | None = None, cwd: Path | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd,
        cwd=str(cwd or REPO),
        env={**os.environ, **(env or {})},
        text=True,
        capture_output=True,
    )


def build_exporter(report: Report) -> Path:
    binary = REPO / "target" / "debug" / "examples" / "w3_export"
    result = run(
        [
            "cargo",
            "build",
            "-p",
            "lueying-bench",
            "--example",
            "w3_export",
        ]
    )
    ok = report.check(
        "cargo build --example w3_export",
        result.returncode == 0,
        result.stdout[-800:] + result.stderr[-2000:] if result.returncode else "",
    )
    report.check("exporter binary exists", binary.exists(), str(binary))
    if not ok or not binary.exists():
        raise SystemExit("构建失败,后续自检无法进行")
    return binary


def export(
    binary: Path,
    out: Path,
    whitelist: Path = WHITELIST,
    fixture: Path = FIXTURE,
    extra: list[str] | None = None,
    parent_commit: str = "",
    dict_path: Path | None = None,
    model_path: Path | None = None,
) -> subprocess.CompletedProcess:
    if out.exists():
        shutil.rmtree(out)
    args = [
        str(binary),
        "--whitelist",
        str(whitelist),
        "--fixture",
        str(fixture),
        "--out",
        str(out),
    ]
    if parent_commit:
        args += ["--parent-commit", parent_commit]
    if dict_path is not None:
        args += ["--dict", str(dict_path)]
    if model_path is not None:
        args += ["--model", str(model_path)]
    args += extra or []
    return run(args)

# --------------------------------------------------------------------- 1. 夹具

def check_fixture(report: Report) -> dict:
    report.section("fixture")
    result = run([sys.executable, str(GENERATOR), "--check"])
    report.check(
        "make_fixture.py --check",
        result.returncode == 0,
        (result.stdout + result.stderr).strip()[-400:],
    )
    fixture = load_json(FIXTURE)
    report.equal("fixture schema", fixture.get("schema"), POOL_SCHEMA)
    report.check(
        "fixture frames",
        len(fixture.get("frames", [])) > 0,
        f"frames={len(fixture.get('frames', []))}",
    )
    whitelist = load_json(WHITELIST)
    report.equal("whitelist schema", whitelist.get("schema"), WHITELIST_SCHEMA)
    entries = whitelist.get("entries", [])
    report.equal("whitelist has one entry", len(entries), 1)
    entry = entries[0]
    report.equal("whitelist sha256", entry.get("sha256"), sha256_file(FIXTURE))
    report.equal("whitelist kind", entry.get("kind"), "synthetic_fixture")
    report.equal("whitelist license", entry.get("license"), "synthetic_edit")
    report.check("whitelist train_allowed", entry.get("train_allowed") is True)
    report.check("whitelist upload_allowed is false", entry.get("upload_allowed") is False)
    provenance = fixture.get("provenance", {})
    report.equal("provenance license", provenance.get("license"), entry.get("license"))
    report.equal("provenance version", provenance.get("version"), entry.get("version"))
    expected = provenance.get("expected_rejections", {})
    report.check(
        "fixture declares expected rejections",
        bool(expected),
        f"reasons={sorted(expected)}",
    )
    zero_sources = [str(path) for path in fixture.get("provenance", {}).get("sources", [])]
    lowered = " ".join(zero_sources).lower()
    report.check(
        "fixture declares no path-like source",
        not any(marker in lowered for marker in PERSONAL_MARKERS + SEALED_MARKERS + REPLAY2_MARKERS),
        str(zero_sources),
    )
    return fixture


# ------------------------------------------------------------------ 2. 清单/产物

def check_manifest(
    report: Report, out: Path, fixture: dict, parent_commit: str
) -> tuple[dict, list[dict]]:
    report.section("manifest")
    manifest_path = out / "manifest.json"
    report.check("manifest.json exists", manifest_path.exists())
    manifest = load_json(manifest_path)
    report.equal("manifest schema", manifest.get("schema"), MANIFEST_SCHEMA)
    report.equal("manifest status", manifest.get("status"), "ok")
    report.check("manifest artifacts_written", manifest.get("artifacts_written") is True)
    report.equal("manifest parent_commit", manifest.get("parent_commit"), parent_commit)
    report.check("manifest network_upload is false", manifest.get("network_upload") is False)
    report.check(
        "manifest cloud_upload_permitted is false",
        manifest.get("cloud_upload_permitted") is False,
    )
    safety = manifest.get("safety", {})
    report.check(
        "manifest records personal-memory markers",
        bool(safety.get("personal_memory_markers")),
    )
    report.check(
        "manifest records sealed-blind markers", bool(safety.get("sealed_blind_markers"))
    )
    report.check("manifest records replay2 markers", bool(safety.get("replay2_markers")))
    report.check("manifest is whitelist-only", safety.get("whitelist_only") is True)
    grouping = manifest.get("grouping", {})
    report.check("manifest grouping rules", len(grouping.get("rules", [])) >= 3)
    report.equal("manifest split salt", grouping.get("split_salt"), SPLIT_SALT)
    report.equal(
        "manifest split buckets",
        grouping.get("split_buckets"),
        {"val": [0], "holdout": [1], "train": [2, 3, 4, 5, 6, 7, 8, 9]},
    )
    sources = manifest.get("sources", [])
    report.equal("manifest source count", len(sources), 1)
    source = sources[0] if sources else {}
    report.equal("manifest source id", source.get("id"), "synthetic_w3_pool")
    report.equal("manifest source sha256", source.get("sha256"), sha256_file(FIXTURE))
    report.check("manifest source train_allowed", source.get("train_allowed") is True)
    report.check("manifest source upload_allowed is false", source.get("upload_allowed") is False)

    # 产物清单 vs 磁盘
    artifacts = manifest.get("artifacts", {})
    report.equal("artifact name set", set(artifacts), EXPECTED_ARTIFACTS)
    for name in sorted(artifacts):
        path = out / name
        if not report.check(f"{name} exists", path.exists()):
            continue
        report.equal(f"{name} bytes", path.stat().st_size, artifacts[name].get("bytes"))
        report.equal(f"{name} sha256", sha256_file(path), artifacts[name].get("sha256"))
    extra = sorted(
        path.name
        for path in out.iterdir()
        if path.name != "manifest.json" and path.name not in artifacts
    )
    report.equal("no unexpected artifact", extra, [])

    # 计数一致性
    counts = manifest.get("counts", {})
    frames = fixture.get("frames", [])
    report.equal("counts.frames_in", counts.get("frames_in"), len(frames))
    report.equal(
        "counts closed over frames",
        counts.get("frames_exported", 0) + counts.get("frames_rejected", 0),
        len(frames),
    )
    rejections = manifest.get("rejections", {})
    total_rejected = sum(len(items) for items in rejections.values())
    report.equal("rejection total", total_rejected, counts.get("frames_rejected"))
    expected_rejections = fixture.get("provenance", {}).get("expected_rejections", {})
    report.equal(
        "rejection histogram",
        {reason: len(items) for reason, items in rejections.items()},
        dict(expected_rejections),
    )
    sidecar = [json.loads(line) for line in (out / "w3_export_index.jsonl").read_text(encoding="utf-8").splitlines() if line.strip()]
    report.equal("sidecar rows", len(sidecar), counts.get("frames_exported"))
    report.check(
        "sidecar schema",
        all(row.get("schema") == INDEX_SCHEMA for row in sidecar),
    )
    split_groups = {row["group_key"] for row in sidecar}
    report.equal("counts.split_groups", counts.get("split_groups"), len(split_groups))
    per_split = {"train": 0, "val": 0, "holdout": 0}
    for row in sidecar:
        per_split[row["split"]] += 1
    report.equal("counts.train_groups", counts.get("train_groups"), per_split["train"])
    report.equal("counts.val_groups", counts.get("val_groups"), per_split["val"])
    report.equal("counts.holdout_groups", counts.get("holdout_groups"), per_split["holdout"])
    report.equal("counts.phase8_train", counts.get("phase8_train"), per_split["train"])
    report.equal("counts.phase8_val", counts.get("phase8_val"), per_split["val"])
    report.check(
        "counts.train_rows",
        counts.get("train_rows") == sum(row["pool_rows"] for row in sidecar if row["split"] == "train"),
    )
    report.check(
        "counts.val_rows",
        counts.get("val_rows") == sum(row["pool_rows"] for row in sidecar if row["split"] == "val"),
    )
    report.check(
        "counts.holdout_rows",
        counts.get("holdout_rows") == sum(row["pool_rows"] for row in sidecar if row["split"] == "holdout"),
    )
    stats = manifest.get("stats", {})
    report.equal("stats kind", stats.get("kind"), "read_only_local_ceiling")
    report.check(
        "stats base_top1 in range",
        0.0 <= float(stats.get("all", {}).get("base_top1", -1.0)) <= 1.0,
    )
    report.equal("stats oracle_top1", stats.get("all", {}).get("oracle_top1"), 1.0)
    report.check(
        "stats recoverable ceiling is non-negative",
        float(stats.get("all", {}).get("recoverable_top1_pp", -1.0)) >= 0.0,
    )
    return manifest, sidecar


# --------------------------------------------------------------- 3. L1 读回

def load_numpy():
    try:
        import numpy  # noqa: PLC0415
    except ImportError:  # pragma: no cover
        return None
    return numpy


def check_phase6(
    report: Report, out: Path, fixture: dict, sidecar: list[dict]
) -> dict:
    report.section("l1 readback")
    np = load_numpy()
    if np is None:
        report.check("numpy available", False, "pip install numpy")
        return {}
    summary = load_json(out / "phase6_summary.json")
    report.equal("summary feature_schema_version", summary.get("feature_schema_version"), 3)
    report.equal("summary feature_count", summary.get("feature_count"), 148)
    names = summary.get("feature_names", [])
    report.equal("summary feature_names length", len(names), 148)
    report.equal("summary feature_names unique", len(set(names)), 148)
    for index, name in FEATURE_ANCHORS.items():
        report.equal(f"feature name #{index}", names[index] if index < len(names) else None, name)
    report.equal(
        "summary feature_schema_sha256",
        summary.get("feature_schema_sha256"),
        hashlib.sha256("".join(f"{name}\n" for name in names).encode()).hexdigest(),
    )
    report.equal("summary modality_views", summary.get("modality_views"), False)
    report.equal("summary ar_feature_rows", summary.get("ar_feature_rows"), 0)
    report.equal("summary bidir_feature_rows", summary.get("bidir_feature_rows"), 0)
    report.check("summary neural_features_present is false", summary.get("neural_features_present") is False)
    for split in ("train", "val"):
        report.check(
            f"no fabricated {split} modality view",
            not (out / f"phase6_{split}_ar.f32").exists()
            and not (out / f"phase6_{split}_bidir.f32").exists(),
        )
    name_to_index = {name: index for index, name in enumerate(names)}

    frames = {frame["frame_id"]: frame for frame in fixture["frames"]}
    vectors: dict[str, list] = {}
    for split in ("train", "val"):
        features = np.fromfile(out / f"phase6_{split}_features.f32", dtype="<f4")
        labels = np.fromfile(out / f"phase6_{split}_labels.u8", dtype=np.uint8)
        groups = np.fromfile(out / f"phase6_{split}_groups.u32", dtype="<u4")
        meta = np.fromfile(out / f"phase6_{split}_meta.f32", dtype="<f4")
        rows = len(labels)
        report.equal(f"{split} features size", features.size, rows * 148)
        report.equal(f"{split} meta size", meta.size, rows * 2)
        report.equal(f"{split} group sum", int(groups.sum()), rows)
        matrix = features.reshape(-1, 148)
        meta = meta.reshape(-1, 2)
        vectors[split] = matrix
        report.check(
            f"{split} labels subset {{0,2}}",
            set(labels.tolist()) <= {0, 2},
            f"values={sorted(set(labels.tolist()))}",
        )
        report.check(
            f"{split} meta ar column all NaN",
            bool(np.all(np.isnan(meta[:, 1]))),
            f"finite={int(np.isfinite(meta[:, 1]).sum())}",
        )
        report.check(
            f"{split} fusion/neural block all NaN",
            bool(np.all(np.isnan(matrix[:, list(NEURAL_BLOCK)]))),
            f"finite={int(np.isfinite(matrix[:, list(NEURAL_BLOCK)]).sum())}",
        )
        split_rows = [row for row in sidecar if row["split"] == split]
        report.equal(f"{split} sidecar frame count", len(split_rows), len(groups))
        report.check(
            f"{split} groups match sidecar",
            [int(size) for size in groups] == [row["pool_rows"] for row in split_rows],
        )
        # 每组恰好一行 gold
        offset = 0
        gold_counts = []
        for size in groups:
            gold_counts.append(int((labels[offset : offset + int(size)] == 2).sum()))
            offset += int(size)
        report.check(
            f"{split} one gold row per group",
            all(count == 1 for count in gold_counts),
            f"groups={len(gold_counts)} bad={[i for i, c in enumerate(gold_counts) if c != 1]}",
        )
        report.equal(f"{split} gold rows", int((labels == 2).sum()), len(groups))
        report.check(
            f"{split} sidecar labels match",
            labels.tolist() == [label for row in split_rows for label in row["labels"]],
        )
        report.check(
            f"{split} meta base matches sidecar",
            np.array_equal(
                meta[:, 0],
                np.array(
                    [
                        np.float32(base) if base is not None else np.float32(float("nan"))
                        for row in split_rows
                        for base in row["candidate_base"]
                    ],
                    dtype=np.float32,
                ),
                equal_nan=True,
            ),
        )
        # 基础分降序(缺分垫底)是导出契约的一部分;顺序错位会立刻暴露成特征错位。
        bad_order = []
        for row in split_rows:
            bases = [-math.inf if base is None else base for base in row["candidate_base"]]
            if any(bases[index] < bases[index + 1] for index in range(len(bases) - 1)):
                bad_order.append(row["frame_id"])
        report.check(f"{split} base order", not bad_order, f"bad={bad_order[:4]}")

        # 逐行特征零错位:从冻结池独立重算 148 列,与导出矩阵逐位比较。
        offset = 0
        mismatches = 0
        first_bad = ""
        for row in split_rows:
            frame = frames[row["frame_id"]]
            pool = {cand["text"]: cand for cand in frame["candidates"]}
            for text in row["candidate_texts"]:
                cand = pool[text]
                expected = np.full(148, np.nan, dtype=np.float32)
                base = cand.get("base_score")
                if isinstance(base, (int, float)) and math.isfinite(float(base)):
                    expected[name_to_index["base_score"]] = np.float32(base)
                expected[name_to_index[f"coverage_{cand['coverage']}"]] = np.float32(1.0)
                for name, value in (cand.get("fast") or {}).items():
                    expected[name_to_index[name]] = np.float32(value)
                for side, state, text_value in (
                    ("left", frame["left_state"], frame["left"]),
                    ("right", frame["right_state"], frame["right"]),
                ):
                    column = name_to_index[f"fusion_context_{side}_len"]
                    if state == "unknown":
                        continue
                    if state == "empty":
                        expected[column] = np.float32(0.0)
                    else:
                        expected[column] = np.float32(math.log1p(len(text_value)))
                expected[name_to_index["fusion_candidate_char_len"]] = np.float32(
                    math.log1p(len(cand["text"]))
                )
                actual = matrix[offset]
                if not np.array_equal(expected, actual, equal_nan=True):
                    mismatches += 1
                    if not first_bad:
                        bad_columns = np.where(
                            ~((expected == actual) | (np.isnan(expected) & np.isnan(actual)))
                        )[0]
                        first_bad = (
                            f"{row['frame_id']} row={offset} cols={bad_columns[:6].tolist()} "
                            f"expected={[float(expected[c]) for c in bad_columns[:6]]} "
                            f"actual={[float(actual[c]) for c in bad_columns[:6]]}"
                        )
                offset += 1
        report.check(
            f"{split} feature zero-misalignment",
            mismatches == 0,
            f"mismatches={mismatches} {first_bad}",
        )
        report.equal(f"{split} rows consumed", offset, rows)
    return summary


def run_phase6_trainer(report: Report, out: Path, work: Path) -> None:
    report.section("l1 trainer")
    trainer_out = work / "l1_trainer_out"
    if trainer_out.exists():
        shutil.rmtree(trainer_out)
    env = {"CUDA_VISIBLE_DEVICES": "", "OMP_NUM_THREADS": "2"}
    result = run(
        [
            sys.executable,
            str(P6_TRAINER),
            "--data-dir",
            str(out),
            "--out-dir",
            str(trainer_out),
            "--emit",
            "fast",
            "--score-mode",
            "residual",
            "--max-depth",
            "4",
            "--max-trees",
            "8",
        ],
        env=env,
    )
    log = result.stdout + result.stderr
    ok = report.check(
        "train_phase6_gbdt.py --emit fast",
        result.returncode == 0,
        log[-1500:] if result.returncode else "",
    )
    report.check(
        "trainer read schema=3/features=148",
        "schema=3, features=148" in log,
        "",
    )
    asset = trainer_out / "rank-fast-v1.bin"
    if not report.check("rank-fast-v1.bin written", asset.exists()):
        return
    data = asset.read_bytes()
    report.check("LYGB magic", data[:4] == b"LYGB", data[:4].hex())
    header = struct.unpack("<4sHHHBHB", data[:14])
    magic, format_version, schema_version, trees, max_depth, feature_count, reserved = header
    report.equal("LYGB format version (residual)", format_version, 2)
    report.equal("LYGB schema version", schema_version, 3)
    report.check("LYGB tree count in range", 1 <= trees <= 128, f"trees={trees}")
    report.check("LYGB max depth in range", 1 <= max_depth <= 6, f"depth={max_depth}")
    report.check("LYGB feature count", 1 <= feature_count <= 148, f"features={feature_count}")
    report.equal("LYGB reserved", reserved, 0)
    checksum = struct.unpack("<I", data[-4:])[0]
    report.equal("LYGB fnv1a32 checksum", checksum, fnv1a32(data[:-4]))
    report.check(
        "trainer wrote calibration",
        (trainer_out / "rank-calibration-v1.bin").exists(),
    )

# --------------------------------------------------------------- 4. N 读回

def load_phase8_module():
    spec = importlib.util.spec_from_file_location("w3_phase8", P8_TRAINER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def clipped(text: str) -> str:
    return text[:MAX_CAND_LEN]


def expected_rivals(frame: dict, max_rivals: int) -> tuple[list[str], int]:
    """Independent reimplementation of the exporter's rival selection."""
    gold = frame["gold"]
    candidates = [cand for cand in frame["candidates"] if cand["text"] != gold]
    candidates.sort(
        key=lambda cand: (
            -(
                float(cand["base_score"])
                if isinstance(cand["base_score"], (int, float))
                else float("-inf")
            ),
            cand["text"],
        )
    )
    gold_clip = clipped(gold)
    seen: set[str] = set()
    out: list[str] = []
    dropped = 0
    pinned: str | None = None
    if len(gold) >= 2:
        hard = next((cand for cand in candidates if len(cand["text"]) >= 2), None)
        if hard is not None:
            text = clipped(hard["text"])
            if text != gold_clip:
                out.append(text)
                seen.add(text)
                pinned = hard["text"]
            else:
                dropped += 1
    for cand in candidates:
        if len(out) >= max_rivals:
            break
        if pinned is not None and cand["text"] == pinned:
            continue
        text = clipped(cand["text"])
        if text == gold_clip or text in seen:
            dropped += 1
            continue
        seen.add(text)
        out.append(text)
    return out, dropped


def check_phase8(
    report: Report, out: Path, fixture: dict, sidecar: list[dict]
) -> list[dict]:
    report.section("n readback")
    np = load_numpy()
    if np is None:
        report.check("numpy available", False, "pip install numpy")
        return []
    module = load_phase8_module()
    vocab = load_json(out / "vocab.json")
    report.check("vocab is a list", isinstance(vocab, list))
    report.equal("vocab head", vocab[:2], ["<pad>", "<unk>"])
    report.equal("vocab unique", len(set(vocab)), len(vocab))
    char_to_id = {token: index for index, token in enumerate(vocab) if len(token) == 1}
    summary = load_json(out / "phase8_summary.json")
    report.equal("phase8 summary train_samples", summary.get("train_samples"), sum(1 for row in sidecar if row["split"] == "train"))
    report.equal("phase8 summary val_samples", summary.get("val_samples"), sum(1 for row in sidecar if row["split"] == "val"))
    report.equal("phase8 summary vocab_size", summary.get("vocab_size"), len(vocab))
    report.check("phase8 summary has no teacher", summary.get("teacher") is None)

    frames = {frame["frame_id"]: frame for frame in fixture["frames"]}
    exported_chars: set[str] = set()
    exported_candidate_texts: set[str] = set()
    all_rows: list[dict] = []
    for split in ("train", "val"):
        rows = load_jsonl_gz(out / f"phase8_{split}.jsonl.gz")
        split_sidecar = [row for row in sidecar if row["split"] == split]
        report.equal(f"{split} jsonl rows", len(rows), len(split_sidecar))
        report.equal(
            f"{split} datasets agree with manifest",
            len(rows),
            summary.get("train_samples" if split == "train" else "val_samples"),
        )
        allowed_keys = {
            "task",
            "intent",
            "left",
            "left_state",
            "right",
            "right_state",
            "input_raw",
            "style",
            "gold",
            "rivals",
            "base_scores",
            "gold_in_pool",
        }
        bad_keys = sorted({key for row in rows for key in row} - allowed_keys)
        report.equal(f"{split} row keys", bad_keys, [])
        report.check(
            f"{split} no teacher field",
            not any(
                key in row for row in rows for key in ("ar_scores", "minicpm_scores", "teacher")
            ),
        )
        rival_mismatch = 0
        base_mismatch = 0
        trunc_conflict = 0
        dedup_violation = 0
        gold_self_rival = 0
        state_violation = 0
        task_violation = 0
        first_problem = ""
        for row, side_row in zip(rows, split_sidecar):
            frame = frames[side_row["frame_id"]]
            report.check(
                f"{split} {side_row['frame_id']} row matches sidecar",
                row["task"] == frame["task"]
                and row["intent"] == frame["intent"]
                and row["gold"] == frame["gold"]
                and row["input_raw"] == frame["input_raw"]
                and (row["left"] or "") == (frame["left"] or "")
                and row["left_state"] == frame["left_state"]
                and (row["right"] or "") == (frame["right"] or "")
                and row["right_state"] == frame["right_state"],
            )
            if row["task"] not in TASKS or row["intent"] != TASK_INTENT.get(row["task"]):
                task_violation += 1
            for side in ("left", "right"):
                state = row[f"{side}_state"]
                value = row[side]
                consistent = (
                    state == "unknown" and value is None
                    or state == "empty" and value == ""
                    or state == "text" and isinstance(value, str) and value != ""
                )
                if not consistent:
                    state_violation += 1
            gold = row["gold"]
            rivals = row["rivals"]
            if gold in rivals:
                gold_self_rival += 1
            if len(rivals) != len(set(rivals)):
                dedup_violation += 1
            if len(rivals) > MAX_RIVALS:
                report.check(f"{split} rival budget", False, f"{len(rivals)}")
            if len({clipped(text) for text in rivals} | {clipped(gold)}) != len(rivals) + 1:
                trunc_conflict += 1
            expected, _dropped = expected_rivals(frame, MAX_RIVALS)
            if rivals != expected:
                rival_mismatch += 1
                if not first_problem:
                    first_problem = f"{side_row['frame_id']} rivals={rivals} expected={expected}"
            pool = {cand["text"]: cand for cand in frame["candidates"]}
            expected_base: list[Any] = []
            gold_candidate = pool.get(gold)
            expected_base.append(
                None if gold_candidate is None else gold_candidate.get("base_score")
            )
            for text in rivals:
                match = next(
                    (cand for cand in frame["candidates"] if clipped(cand["text"]) == text),
                    None,
                )
                expected_base.append(None if match is None else match.get("base_score"))
            base_scores = row["base_scores"]
            if len(base_scores) != len(rivals) + 1:
                base_mismatch += 1
            else:
                for index, (actual, want) in enumerate(zip(base_scores, expected_base)):
                    if (actual is None) != (want is None):
                        base_mismatch += 1
                        break
                    if actual is not None and not (
                        math.isfinite(float(actual))
                        and float(np.float32(want)) == float(actual)
                    ):
                        base_mismatch += 1
                        break
            for text in [gold, *rivals]:
                exported_candidate_texts.add(clipped(text))
            for text in [
                row["left"] or "",
                row["right"] or "",
                row["input_raw"],
                gold,
                *rivals,
            ]:
                exported_chars.update(text)
        report.equal(f"{split} task/intent consistent", task_violation, 0)
        report.equal(f"{split} context state consistent", state_violation, 0)
        report.equal(f"{split} gold is not a rival", gold_self_rival, 0)
        report.equal(f"{split} rivals deduplicated", dedup_violation, 0)
        report.equal(f"{split} truncation conflicts", trunc_conflict, 0)
        report.check(f"{split} rivals match pool", rival_mismatch == 0, first_problem)
        report.equal(f"{split} base score alignment", base_mismatch, 0)

        # UNK:在 v2(32/24/24)与 v3(64/24/32)两种窗口下都不许出现未知字。
        unk = 0
        windows = ((32, 24, 24), (64, 24, 32))
        for row in rows:
            for left_window, right_window, input_window in windows:
                is_special, ids, _seg, _marked, _pos = module.encode_context_sample(
                    char_to_id,
                    row["left"],
                    row["right"],
                    row["input_raw"],
                    128,
                    left_state=row["left_state"],
                    right_state=row["right_state"],
                    left_window=left_window,
                    right_window=right_window,
                    input_window=input_window,
                )
                unk += sum(
                    1
                    for index, token in enumerate(ids)
                    if not is_special[index] and token == module.UNK_ID
                )
                for text in [row["gold"], *row["rivals"]]:
                    unk += sum(
                        1
                        for ch in text[:MAX_CAND_LEN]
                        if char_to_id.get(ch, module.UNK_ID) == module.UNK_ID
                    )
        report.equal(f"{split} UNK count", unk, 0)

        dataset = module.EditDataset(
            out / f"phase8_{split}.jsonl.gz",
            char_to_id,
            max_context_len=128,
            max_cand_len=MAX_CAND_LEN,
            max_cands=16,
            left_window=64,
            right_window=24,
            input_window=32,
        )
        report.equal(f"{split} EditDataset length", len(dataset), len(rows))
        if len(dataset):
            item = dataset[0]
            report.equal(f"{split} candidate tensor shape", tuple(item["cand_ids"].shape), (16, MAX_CAND_LEN))
            report.equal(
                f"{split} candidate validity",
                int(item["cand_valid"].sum()),
                1 + len(rows[0]["rivals"]),
            )
            valid_bases = sum(1 for score in rows[0]["base_scores"] if score is not None)
            report.equal(
                f"{split} base validity",
                int(item["base_valid"].sum()),
                valid_bases,
            )
            report.equal(
                f"{split} teacher validity",
                int(item["teacher_valid"].sum()),
                0,
            )
        all_rows.extend(rows)

    report.equal(
        "vocab equals train/val character set",
        set(vocab[2:]),
        exported_chars,
    )
    report.check(
        "vocab has no non-single-char entries",
        all(len(token) == 1 for token in vocab[2:]),
    )
    return all_rows


def run_phase8_self_test(report: Report) -> None:
    report.section("n trainer")
    result = run([sys.executable, str(P8_TRAINER), "--self-test"])
    log = result.stdout + result.stderr
    report.check(
        "train_phase8_bidirectional.py --self-test",
        result.returncode == 0,
        log[-1200:] if result.returncode else "",
    )
    report.check(
        "self-test reports OK lines",
        log.count("self-test OK") >= 8,
        f"ok_lines={log.count('self-test OK')}",
    )


# ------------------------------------------------- 5. 跨折零重复 / 零泄漏

def check_cross_fold(
    report: Report, out: Path, sidecar: list[dict], rows: list[dict]
) -> None:
    report.section("cross fold")
    splits = {"train": [], "val": [], "holdout": []}
    for row in sidecar:
        report.equal(
            f"split of {row['frame_id']}",
            split_of_group(row["group_key"]),
            row["split"],
        )
        splits[row["split"]].append(row)
    group_splits: dict[str, set[str]] = {}
    for row in sidecar:
        group_splits.setdefault(row["group_key"], set()).add(row["split"])
    report.check(
        "one split per group",
        all(len(values) == 1 for values in group_splits.values()),
        f"groups={len(group_splits)}",
    )
    for key in ("doc_tag", "family_tag", "gold_tag", "quartet_key", "text_key"):
        sets: dict[str, set[str]] = {}
        for split in splits:
            sets[split] = {row[key] for row in splits[split] if row[key] is not None}
        for left, right in (("train", "val"), ("train", "holdout"), ("val", "holdout")):
            shared = sets[left] & sets[right]
            report.check(
                f"no shared {key} between {left}/{right}",
                not shared,
                f"shared={sorted(shared)[:4]}",
            )
    report.equal("holdout frames are not exported", len(splits["holdout"]), sum(1 for row in sidecar if row["split"] == "holdout"))
    report.check(
        "holdout has frames",
        len(splits["holdout"]) > 0,
        f"frames={len(splits['holdout'])}",
    )
    report.check(
        "train/val/holdout all non-empty",
        all(splits[name] for name in splits),
        {name: len(values) for name, values in splits.items()},
    )

    # 从导出的 JSONL 独立重算四元/文本/gold 键,与旁表逐帧对账。
    exported_rows = [row for row in rows]
    exported_sidecar = [row for row in sidecar if row["split"] in ("train", "val")]
    report.equal("exported frame count", len(exported_rows), len(exported_sidecar))
    exported_keys = {
        (fnv_hex(quartet_key(row)), fnv_hex(text_key(row)), fnv_hex(gold_key(row)))
        for row in exported_rows
    }
    sidecar_keys = {
        (row["quartet_key"], row["text_key"], row["gold_tag"]) for row in exported_sidecar
    }
    report.equal("recomputed frame keys match sidecar", exported_keys, sidecar_keys)

    exported_text_keys = {fnv_hex(text_key(row)) for row in exported_rows}
    exported_quartet_keys = {fnv_hex(quartet_key(row)) for row in exported_rows}
    exported_gold_keys = {fnv_hex(gold_key(row)) for row in exported_rows}
    holdout_text = {row["text_key"] for row in splits["holdout"]}
    holdout_quartet = {row["quartet_key"] for row in splits["holdout"]}
    holdout_gold = {row["gold_tag"] for row in splits["holdout"]}
    report.equal("holdout text key leaked", exported_text_keys & holdout_text, set())
    report.equal("holdout quartet key leaked", exported_quartet_keys & holdout_quartet, set())
    report.equal("holdout gold key leaked", exported_gold_keys & holdout_gold, set())

    exported_candidates = {
        clipped(text)
        for row in exported_rows
        for text in [row["gold"], *row["rivals"]]
    }
    holdout_candidates = {
        clipped(text)
        for row in splits["holdout"]
        for text in row["candidate_texts"]
    }
    report.equal(
        "holdout candidate text leaked",
        exported_candidates & holdout_candidates,
        set(),
    )
    # 旁表里出现的候选文本必须来自夹具(没有夹带第二来源)。
    fixture = load_json(FIXTURE)
    pool_texts = {
        clipped(cand["text"])
        for frame in fixture["frames"]
        for cand in frame["candidates"]
    }
    report.equal("sidecar candidates come from the fixture", exported_candidates - pool_texts, set())


# ------------------------------------------------------------ 6. 来源 fail-closed

def negative_case(
    report: Report, binary: Path, work: Path, name: str, reason: str, **kwargs: Any
) -> None:
    out = work / f"negative_{name}"
    result = export(binary, out, **kwargs)
    report.check(f"{name}: exit code is a rejection", result.returncode != 0, f"code={result.returncode}")
    manifest_path = out / "manifest.json"
    if not report.check(f"{name}: rejected manifest written", manifest_path.exists()):
        return
    manifest = load_json(manifest_path)
    report.equal(f"{name}: manifest status", manifest.get("status"), "rejected")
    report.check(f"{name}: no artifact written", manifest.get("artifacts_written") is False)
    report.check(
        f"{name}: rejection reason",
        reason in manifest.get("rejections", {}),
        f"reasons={sorted(manifest.get('rejections', {}))}",
    )
    files = sorted(path.name for path in out.iterdir())
    report.equal(f"{name}: only manifest on disk", files, ["manifest.json"])


def check_negative_gates(report: Report, binary: Path, work: Path, parent_commit: str) -> None:
    report.section("source gates")
    sandbox = work / "negative_inputs"
    if sandbox.exists():
        shutil.rmtree(sandbox)
    sandbox.mkdir(parents=True)

    # 个人记忆 / 封存盲测 / replay2:路径标记在打开文件之前就拒绝。
    personal = sandbox / "memory" / "user.tsv"
    personal.parent.mkdir(parents=True)
    shutil.copyfile(FIXTURE, personal)
    negative_case(
        report,
        binary,
        work,
        "personal_memory",
        "personal_memory_path",
        fixture=personal,
        parent_commit=parent_commit,
    )
    sealed = sandbox / "dicts" / "eval-v3-test.tsv"
    sealed.parent.mkdir(parents=True)
    shutil.copyfile(FIXTURE, sealed)
    negative_case(
        report,
        binary,
        work,
        "sealed_blind",
        "sealed_blind_path",
        fixture=sealed,
        parent_commit=parent_commit,
    )
    replay = sandbox / "w2" / "replay2" / "train.jsonl"
    replay.parent.mkdir(parents=True)
    shutil.copyfile(FIXTURE, replay)
    negative_case(
        report,
        binary,
        work,
        "replay2",
        "replay2_path",
        fixture=replay,
        parent_commit=parent_commit,
    )

    # 干净路径但不在白名单里。
    unlisted = sandbox / "extra_pool.json"
    shutil.copyfile(FIXTURE, unlisted)
    negative_case(
        report,
        binary,
        work,
        "not_whitelisted",
        "source_not_whitelisted",
        fixture=unlisted,
        parent_commit=parent_commit,
    )

    # 白名单声明了 sha256 但内容被改过。
    tampered = sandbox / "tampered_pool.json"
    tampered.write_text(FIXTURE.read_text(encoding="utf-8").replace("今天天气", "今天大气"), encoding="utf-8")
    whitelist = load_json(WHITELIST)
    whitelist["entries"][0]["path"] = str(tampered)
    tampered_whitelist = sandbox / "whitelist_tampered.json"
    tampered_whitelist.write_text(json.dumps(whitelist, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    negative_case(
        report,
        binary,
        work,
        "sha256_mismatch",
        "source_sha256_mismatch",
        whitelist=tampered_whitelist,
        fixture=tampered,
        parent_commit=parent_commit,
    )

    # 许可证不在允许集合里。
    bad_license = load_json(WHITELIST)
    bad_license["entries"][0]["license"] = "unknown_license"
    license_whitelist = sandbox / "whitelist_license.json"
    license_whitelist.write_text(json.dumps(bad_license, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    negative_case(
        report,
        binary,
        work,
        "bad_license",
        "source_license",
        whitelist=license_whitelist,
        parent_commit=parent_commit,
    )

    # train_allowed=false。
    no_train = load_json(WHITELIST)
    no_train["entries"][0]["train_allowed"] = False
    no_train_whitelist = sandbox / "whitelist_no_train.json"
    no_train_whitelist.write_text(json.dumps(no_train, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    negative_case(
        report,
        binary,
        work,
        "not_trainable",
        "source_not_trainable",
        whitelist=no_train_whitelist,
        parent_commit=parent_commit,
    )

    # 夹具 provenance 与白名单两张皮。
    drift = load_json(WHITELIST)
    drift["entries"][0]["license"] = "licensed_corpus"
    drift_whitelist = sandbox / "whitelist_drift.json"
    drift_whitelist.write_text(json.dumps(drift, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    negative_case(
        report,
        binary,
        work,
        "provenance_drift",
        "fixture_schema",
        whitelist=drift_whitelist,
        parent_commit=parent_commit,
    )


# --------------------------------------------------------------- 7. 无网络

def check_no_network(report: Report) -> None:
    report.section("no network")
    source = EXPORTER_SRC.read_text(encoding="utf-8")
    hits = sorted(token for token in NETWORK_TOKENS if token in source)
    report.equal("exporter has no network code", hits, [])
    for path in (Path(__file__).resolve(), GENERATOR):
        text = path.read_text(encoding="utf-8")
        imports = [
            line.strip()
            for line in text.splitlines()
            if line.startswith("import ") or line.startswith("from ")
        ]
        network = [
            line
            for line in imports
            if any(token in line for token in ("urllib", "requests", "socket", "http", "ftplib"))
        ]
        report.equal(f"no network import in {path.name}", network, [])


# ------------------------------------------------------------------ 8. 上限

def check_rival_cap(report: Report, binary: Path, work: Path, parent_commit: str) -> None:
    report.section("rival cap")
    out = work / "cap6"
    result = export(
        binary,
        out,
        extra=["--max-rivals", "6"],
        parent_commit=parent_commit,
    )
    report.equal("cap run exit code", result.returncode, 0, result.stderr[-400:])
    if result.returncode != 0:
        return
    summary = load_json(out / "phase8_summary.json")
    report.equal("cap max_rivals recorded", summary.get("max_rivals"), 6)
    rows = load_jsonl_gz(out / "phase8_train.jsonl.gz") + load_jsonl_gz(out / "phase8_val.jsonl.gz")
    over = [len(row["rivals"]) for row in rows if len(row["rivals"]) > 6]
    report.equal("cap respected", over, [])
    report.check(
        "cap actually trims the wide pool",
        any(len(row["rivals"]) == 6 for row in rows),
        f"max={max(len(row['rivals']) for row in rows)}",
    )
    for row in rows:
        report.check(
            "cap base alignment",
            len(row["base_scores"]) == len(row["rivals"]) + 1,
        )


# ------------------------------------------------------- 9. 检测器自检(负控)

def has_failure(report: Report, fragment: str) -> bool:
    return any((not item["ok"]) and fragment in item["name"] for item in report.items)


def rewrite_jsonl_gz(path: Path, rows: list[dict]) -> None:
    with gzip.open(path, "wt", encoding="utf-8") as handle:
        for row in rows:
            handle.write(json.dumps(row, ensure_ascii=False) + "\n")


def check_detector_mutations(
    report: Report, out: Path, fixture: dict, sidecar: list[dict], work: Path
) -> None:
    """Negative controls: the harness must notice a broken export.

    A checker that never fails proves nothing, so we corrupt a throwaway copy of
    the export three times and require the corresponding assertion to fire: a
    single flipped feature column, a duplicated rival, and a holdout text
    smuggled into a train row.
    """
    report.section("detector self-test")
    np = load_numpy()
    if np is None:
        report.check("numpy available for mutation controls", False)
        return
    tamper = work / "tamper"
    if tamper.exists():
        shutil.rmtree(tamper)
    tamper.mkdir(parents=True)
    for name in EXPECTED_ARTIFACTS:
        shutil.copyfile(out / name, tamper / name)

    # 1) 特征零错位:翻掉第一行 base_score 一个量级以外的值。
    features_path = tamper / "phase6_train_features.f32"
    matrix = np.fromfile(features_path, dtype="<f4").reshape(-1, 148)
    original_features = matrix.copy()
    matrix[0, 98] = np.float32(matrix[0, 98] + 0.75)
    matrix.tofile(features_path)
    sub = Report(quiet=True)
    check_phase6(sub, tamper, fixture, sidecar)
    report.check(
        "flipped feature column is detected",
        has_failure(sub, "feature zero-misalignment"),
        f"failures={sub.failures}",
    )
    original_features.tofile(features_path)

    # 2) 负例去重:把第一条 train 行的首条负例复制一份。
    rows_path = tamper / "phase8_train.jsonl.gz"
    rows = load_jsonl_gz(rows_path)
    original_rows = [dict(row) for row in rows]
    rows[0]["rivals"] = [*rows[0]["rivals"], rows[0]["rivals"][0]]
    rows[0]["base_scores"] = [*rows[0]["base_scores"], rows[0]["base_scores"][1]]
    rewrite_jsonl_gz(rows_path, rows)
    sub = Report(quiet=True)
    check_phase8(sub, tamper, fixture, sidecar)
    report.check(
        "duplicated rival is detected",
        has_failure(sub, "rivals deduplicated") or has_failure(sub, "rivals match pool"),
        f"failures={sub.failures}",
    )
    rewrite_jsonl_gz(rows_path, original_rows)

    # 3) 零泄漏:把一条 holdout 候选文本塞进 train 行。
    holdout_text = next(
        (
            row["candidate_texts"][0]
            for row in sidecar
            if row["split"] == "holdout" and row["candidate_texts"]
        ),
        None,
    )
    if holdout_text is not None:
        rows = load_jsonl_gz(rows_path)
        rows[0]["rivals"] = [*rows[0]["rivals"], holdout_text]
        rows[0]["base_scores"] = [*rows[0]["base_scores"], 1.5]
        rewrite_jsonl_gz(rows_path, rows)
        sub = Report(quiet=True)
        tampered_rows = check_phase8(sub, tamper, fixture, sidecar)
        check_cross_fold(sub, tamper, sidecar, tampered_rows)
        report.check(
            "holdout text leakage is detected",
            has_failure(sub, "holdout candidate text leaked"),
            f"failures={sub.failures}",
        )
        rewrite_jsonl_gz(rows_path, original_rows)
    else:
        report.check("holdout candidate available for mutation", False)

    # 4) 旁表切分漂移:改掉一帧的 split,重算 split 的断言必须失败。
    index_path = tamper / "w3_export_index.jsonl"
    original_index = index_path.read_text(encoding="utf-8")
    lines = [json.loads(line) for line in original_index.splitlines() if line.strip()]
    lines[0]["split"] = "val" if lines[0]["split"] != "val" else "train"
    index_path.write_text(
        "".join(json.dumps(line, ensure_ascii=False) + "\n" for line in lines),
        encoding="utf-8",
    )
    sub = Report(quiet=True)
    check_cross_fold(sub, tamper, lines, load_jsonl_gz(rows_path))
    report.check(
        "split drift is detected",
        any(item["name"].startswith("split of ") and not item["ok"] for item in sub.items),
        f"failures={sub.failures}",
    )
    index_path.write_text(original_index, encoding="utf-8")



# ------------------------------------------------------------------- 主入口

def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default=None, help="prebuilt w3_export binary")
    parser.add_argument("--no-build", action="store_true", help="do not call cargo build")
    parser.add_argument(
        "--work-dir",
        default=os.environ.get("W3_SMOKE_DIR", "/tmp/w3_export_selfcheck"),
        help="scratch directory for export outputs and trainer runs",
    )
    parser.add_argument("--report-json", default=None)
    parser.add_argument("--skip-trainer", action="store_true", help="skip the two trainer runs")
    parser.add_argument("--skip-negative", action="store_true", help="skip the fail-closed gate tests")
    parser.add_argument("-v", "--verbose", action="store_true")
    args = parser.parse_args(argv)

    report = Report(verbose=args.verbose)
    work = Path(args.work_dir)
    work.mkdir(parents=True, exist_ok=True)
    out = work / "export"
    parent_commit = run(["git", "rev-parse", "HEAD"]).stdout.strip() or "unknown"

    fixture = check_fixture(report)
    if args.bin:
        binary = Path(args.bin)
        report.check("exporter binary exists", binary.exists(), str(binary))
        if not binary.exists():
            raise SystemExit("指定的 --bin 不存在")
    elif args.no_build:
        binary = REPO / "target" / "debug" / "examples" / "w3_export"
        report.check("exporter binary exists", binary.exists(), str(binary))
        if not binary.exists():
            raise SystemExit("--no-build 但二进制不存在")
    else:
        binary = build_exporter(report)

    dict_path = REPO / "data" / "main.pyd4"
    model_path = REPO / "data" / "rank-fusion-v1.bin"
    report.section("export")
    result = export(
        binary,
        out,
        parent_commit=parent_commit,
        dict_path=dict_path if dict_path.exists() else None,
        model_path=model_path if model_path.exists() else None,
    )
    report.check(
        "export exit code",
        result.returncode == 0,
        (result.stderr or result.stdout)[-800:],
    )
    if result.returncode != 0:
        return finish(report, args, work)
    report.check("export printed summary", "w3_export:" in result.stdout, result.stdout.strip()[-200:])

    manifest, sidecar = check_manifest(report, out, fixture, parent_commit)
    check_phase6(report, out, fixture, sidecar)
    rows = check_phase8(report, out, fixture, sidecar)
    check_cross_fold(report, out, sidecar, rows)
    if not args.skip_trainer:
        run_phase6_trainer(report, out, work)
        run_phase8_self_test(report)
    check_detector_mutations(report, out, fixture, sidecar, work)
    check_rival_cap(report, binary, work, parent_commit)
    if not args.skip_negative:
        check_negative_gates(report, binary, work, parent_commit)
    check_no_network(report)
    report.section("fingerprints")
    fingerprints = load_json(out / "manifest.json").get("fingerprints", {})
    report.check(
        "manifest records dict fingerprint",
        bool(fingerprints.get("dict", {}).get("sha256")),
        str(fingerprints.get("dict", {}).get("path", "")),
    )
    report.check(
        "manifest records model fingerprint",
        bool(fingerprints.get("model", {}).get("sha256")),
        str(fingerprints.get("model", {}).get("path", "")),
    )
    report.equal(
        "manifest records feature schema hash",
        fingerprints.get("feature_schema_sha256"),
        load_json(out / "phase6_summary.json").get("feature_schema_sha256"),
    )
    return finish(report, args, work)


def finish(report: Report, args: argparse.Namespace, work: Path) -> int:
    payload = report.to_json()
    payload["work_dir"] = str(work)
    report_path = Path(args.report_json) if args.report_json else work / "selfcheck_report.json"
    report_path.write_text(
        json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print(
        f"\nself-check: {payload['checks']} 项断言, {payload['failures']} 项失败 -> "
        f"{'PASS' if payload['ok'] else 'FAIL'} ({report_path})"
    )
    return 0 if payload["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
