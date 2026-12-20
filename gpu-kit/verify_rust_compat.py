#!/usr/bin/env python3
"""Verify 100% binary & semantic compatibility of exported artifacts with Stage 3 Rust V1 interfaces.

Checks:
  1. section28_probe.bin against crates/dict/src/v1/language.rs::Language::probe(1, cal_u32)
  2. brain_neural_compat7.bin against crates/core/src/v1/brain_neural.rs::NeuralBrain::load
  3. shared_brain.lyn1 header, 8-byte alignment, tensor directory, golden probes, SHA-256
  4. calibration_table.json & calibration_table.bin against:
       - action.rs::Estimate::new (0 <= good_bp, junk_bp <= 10000, good_bp + junk_bp <= 10000)
       - action.rs::Threshold (min_good >= 9500, max_junk <= 100)
       - brain_stat.rs::Calibration (digest[..4] == cal_u32 LE)
       - solver.rs::BucketId bit layout
  5. Sealed-blind guard (assert_not_sealed_path raises PermissionError on sealed_blind_v1)
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import struct
import sys

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from v1_contract import (
    MAX_JUNK_CEIL_BP,
    MIN_GOOD_FLOOR_BP,
    assert_not_sealed_path,
    calibration_u32_from_digest,
    check_bucket_golden_vectors,
    check_quality_schema,
    compute_bucket_id,
    make_estimate_bp,
    read_lyn1_header_and_dir,
    sha256_file,
    verify_brain_neural_compat7,
    verify_section28_probe,
)


def main() -> int:
    check_bucket_golden_vectors()
    check_quality_schema()
    p = argparse.ArgumentParser(description="Verify exported neural + G3 artifacts against Stage 3 Rust contracts.")
    p.add_argument("--model-dir", required=True)
    p.add_argument("--endpoint", help="optional Rust-rollout LYQ1 file")
    args = p.parse_args()
    d = args.model_dir
    if args.endpoint:
        raw = open(args.endpoint, "rb").read()
        assert raw[:8] == b"LYQ1\x01\x00\x00\x00" and len(raw) >= 40
        ident = raw[8:40]
        assert hashlib.sha256(raw[40:]).digest() == ident
        head = json.loads(raw[40:].decode("utf-8"))
        assert head["schema"] == "lyq1-competition-v1-24x16"
        assert len(head["units"]) == 16 and len(head["probes"]) == 4
        for tail in head["tails"]:
            counts = tail["calibration"]
            n = sum(counts)
            assert n >= 100 and (counts[0] + 1) * 10000 >= 9500 * (n + 3)
            assert (counts[2] + 1) * 10000 <= 100 * (n + 3)
        print(f"[verify_rust_compat] LYQ1 endpoint OK records={len(head['tails'])} probes=4")
        return 0

    # 1. Verify 0C sealed-blind guard works
    blocked = False
    try:
        assert_not_sealed_path("/data/workspace/corpus/sealed_blind_v1/A_oral_meeting.jsonl")
    except PermissionError:
        blocked = True
    assert blocked, "sealed_blind security guard failed to trigger"

    # 2. Verify solver.rs BucketId exact known value (stage3.rs::calibration uses BucketId(320))
    b320 = compute_bucket_id(
        vis_len=3,
        source=0,
        complete=True,
        approx=False,
        edited=False,
        alias=False,
        context=True,
        english=False,
        continuable=True,
    )
    assert b320 == 320, f"Expected BucketId(320), got {b320}"

    # 3. Verify Estimate bp boundary invariants
    for pg, pj in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (0.99999, 0.00005), (0.95001, 0.00999)]:
        gb, jb = make_estimate_bp(pg, pj)
        assert 0 <= gb <= 10000 and 0 <= jb <= 10000 and gb + jb <= 10000

    # 4. Load calibration_table.json & verify calibration digest + strict floors
    cal_json_path = os.path.join(d, "calibration_table.json")
    with open(cal_json_path, "r", encoding="utf-8") as f:
        cal = json.load(f)
    cal_digest = bytes.fromhex(cal["calibration_digest_sha256"])
    cal_u32 = calibration_u32_from_digest(cal_digest)
    assert cal_u32 == cal["calibration_u32"]

    for brain_key in ("stat_brain", "neural_brain"):
        b_cfg = cal[brain_key]
        sel = b_cfg["selected_threshold"]
        assert sel["min_good"] >= MIN_GOOD_FLOOR_BP, f"{brain_key} min_good < 9500"
        assert sel["max_junk"] <= MAX_JUNK_CEIL_BP, f"{brain_key} max_junk > 100"
        for b_id, ent in b_cfg["buckets"].items():
            assert ent["min_good"] >= MIN_GOOD_FLOOR_BP
            assert ent["max_junk"] <= MAX_JUNK_CEIL_BP

    # 5. Verify calibration_table.bin (LYC1)
    cal_bin_path = os.path.join(d, "calibration_table.bin")
    with open(cal_bin_path, "rb") as f:
        cbuf = f.read()
    magic, ver, flags, b_dig, temp, b0, b1, b2, n_rec = struct.unpack("<4sHH32s4fI", cbuf[:60])
    assert magic == b"LYC1" and ver == 1 and flags == 0
    assert b_dig == cal_digest
    assert len(cbuf) == 60 + n_rec * 20

    # 6. Verify section28_probe.bin against Language::probe(1, cal_u32)
    sec28_path = os.path.join(d, "section28_probe.bin")
    with open(sec28_path, "rb") as f:
        sec28 = f.read()
    assert len(sec28) == 20
    assert verify_section28_probe(sec28, ops=1, calibration_u32=cal_u32), "Language::probe(1, cal_u32) FAILED"
    assert not verify_section28_probe(sec28, ops=1, calibration_u32=cal_u32 ^ 1), "Language::probe must reject wrong cal"
    assert not verify_section28_probe(sec28, ops=0, calibration_u32=cal_u32), "Language::probe must reject ops=0"

    # 7. Verify brain_neural_compat7.bin against NeuralBrain::load
    compat7_path = os.path.join(d, "brain_neural_compat7.bin")
    with open(compat7_path, "rb") as f:
        compat7 = f.read()
    ok7, val7 = verify_brain_neural_compat7(compat7)
    assert len(compat7) == 7 and ok7, "NeuralBrain::load 7-byte probe FAILED"

    # 8. Verify shared_brain.lyn1 header, calibration digest sync, golden probes, manifest SHA-256
    lyn1_path = os.path.join(d, "shared_brain.lyn1")
    hdr, directory, raw_lyn1 = read_lyn1_header_and_dir(lyn1_path)
    assert hdr["calibration_digest"] == cal_digest, "LYN1 calibration_digest != calibration_table digest"
    assert hdr["right_keys"] == 6 and hdr["score_scale"] == 256
    for req_probe in ("probe.key_bytes", "probe.ctx_ids", "probe.edge_i32", "probe.qual_f32"):
        assert req_probe in directory, f"Missing golden probe tensor {req_probe}"

    manifest_path = os.path.join(d, "brain_manifest.json")
    with open(manifest_path, "r", encoding="utf-8") as f:
        manifest = json.load(f)
    assert manifest["digests"]["calibration_sha256"] == cal_digest.hex()
    assert manifest["digests"]["calibration_u32"] == cal_u32
    assert manifest["digests"]["shared_brain_lyn1_sha256"] == hashlib.sha256(raw_lyn1).hexdigest()
    assert manifest["digests"]["section28_probe_sha256"] == sha256_file(sec28_path)
    assert manifest["digests"]["brain_neural_compat7_sha256"] == sha256_file(compat7_path)
    assert 1_000_000 <= manifest["param_count"] <= 3_000_000, f"Param count {manifest['param_count']} outside 1M-3M!"

    print(
        f"[verify_rust_compat] ALL CHECKS PASSED\n"
        f"  params={manifest['param_count']:,} | lyn1={len(raw_lyn1)/1024/1024:.2f} MiB ({len(directory)} tensors)\n"
        f"  Language::probe(1, {cal_u32})=OK | NeuralBrain::load(compat7, probe@7={val7})=OK\n"
        f"  LYC1 records={n_rec} | BucketId(320)=OK | 0C sealed-blind guard=OK"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
