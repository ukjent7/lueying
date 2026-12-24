"""Unit tests for Stage 6 release inventory, rollback drill, and G5 fault gate.

Run from the repository root:
  python3 -m unittest discover -s tools -p test_spec_v1_stage6.py -v
"""

import json
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import spec_v1_clean as clean

import spec_v1_stage6 as s6


def synthetic_pair(gen: bytes):
    """One reading and one unigram, as in crates/core/tests/c1/mod.rs."""
    a = ord("啊")
    scalar = struct.pack("<II", a, a)
    reading = struct.pack("<IHH", a, 1, 3)
    metadata = (scalar, gen, clean.build.token_digest(scalar), clean.sha(b"synthetic reading a"))
    lexicon = {
        1: "啊".encode(), 2: struct.pack("<II", 0, 3), 3: scalar, 4: b"a".ljust(8, bytes(1)),
        5: reading, 6: reading, 7: (s6.ROOT / "extensions/shuangpin/layouts.json").read_bytes(),
        8: b"", 9: bytes([1]), 10: struct.pack("<4I", 1, a, 0, 1),
        11: b"", 12: b"", 13: b"", 14: struct.pack("<4H", 0, ord("a"), 1, 1),
    }
    unigram = bytearray(struct.pack("<h", -10240) * 65536)
    struct.pack_into("<h", unigram, 2 * a, -32)
    language = {
        21: bytes(4) + struct.pack("<I", 1) * 65536,
        22: struct.pack("<6I", 0, 0, 0, 0, 0, 1),
        23: struct.pack("<H", a), 24: bytes([1]), 25: unigram,
        26: clean.specials, 27: b"",
    }
    # Supply synthetic provenance only to the writer. Verification is unmodified.
    with patch.object(clean.build, "metadata", return_value=metadata):
        return (clean.build.container(None, True, lexicon),
                clean.build.container(None, False, language))


def make_minimal_v1_binary(magic: bytes, gen: bytes, tok: bytes, rdg: bytes, payload: bytes = b"hello123") -> bytes:
    """Header-only placeholder: aligned directory, no usable dictionary or model."""
    sec_offset = 144  # 112 header + 32 dir entry (8-byte aligned)
    total_len = sec_offset + len(payload)
    header = bytearray(112)
    struct.pack_into("<4sHHIIQ", header, 0, magic, 1, 0, 0x01020304, 1, total_len)
    header[24:40] = gen
    header[40:72] = tok
    header[72:104] = rdg
    struct.pack_into("<II", header, 104, 512, 0)
    entry = struct.pack("<IIQQII", 21, 1, sec_offset, len(payload), len(payload), 1)
    return bytes(header) + entry + payload


def make_release_dir(
    folder: Path,
    root: Path = s6.ROOT,
    *,
    experimental: bool = False,
    release_allowed: bool = True,
    distribution: bool = True,
    gen_byte: int = 0x11,
    mix_lm_gen: bool = False,
    placeholder: bool = False,
):
    folder.mkdir(parents=True, exist_ok=True)
    gen = bytes([gen_byte]) * 16
    base_bytes, lm_bytes = synthetic_pair(gen)
    tok, rdg = base_bytes[40:72], base_bytes[72:104]
    calibration = bytes([0x17]) * 32
    table = struct.pack("<4sI32s4f6I", b"LYC1", 1, calibration, *clean.LADDER,
                        1, 0, 9900, 1000, 0, 0)
    lm_bytes = clean.extend(lm_bytes, {29: table})
    if placeholder:
        base_bytes = make_minimal_v1_binary(b"LYB1", gen, tok, rdg)
        lm_bytes = make_minimal_v1_binary(b"LYM1", gen, tok, rdg)
    if mix_lm_gen:
        lm_bytes = lm_bytes[:24] + bytes([gen_byte ^ 0xFF]) * 16 + lm_bytes[40:]
    (folder / "base.lyb").write_bytes(base_bytes)
    (folder / "language.lym").write_bytes(lm_bytes)
    manifest = {
        "compatibility": "v1-clean-bmp",
        "minimum_reader": 2,
        "units_per_nat": 512,
        "state": "last4-le-zero-pad",
        "isa": "scalar",
        "experimental": experimental,
        "retraining_required": False,
        "release_allowed": release_allowed,
        "dependencies": {"language.lym": ["base.lyb"]},
        "thresholds": "stat-ladder2048-lyc1",
        "licenses": {"synthetic-test-only": {"distribution": distribution}},
        "components": {"29": clean.rel.describe(table)},
        "calibration_id": calibration.hex(),
        "feature_schema": s6.sha256_bytes(clean.LADDER_ID),
        "neural_tokenizer": None,
        "probes": [],
        "build": s6.sha256_bytes(b"unit-test-build"),
        "generation": gen.hex(),
        "token": tok.hex(),
        "reading": rdg.hex(),
        "syllables": s6.sha256_bytes(clean.dump({"a": 1})),
        "reading_source": s6.sha256_file(root / "crates/dict/data/readings.tsv"),
        "layouts": s6.sha256_file(root / "extensions/shuangpin/layouts.json"),
        "punctuation": s6.sha256_file(root / "dict/v1/punctuation.txt"),
        "files": {
            "base.lyb": {"length": len(base_bytes), "sha256": s6.sha256_bytes(base_bytes)},
            "language.lym": {"length": len(lm_bytes), "sha256": s6.sha256_bytes(lm_bytes)},
        },
    }
    raw = json.dumps(manifest, sort_keys=True).encode("utf-8")
    (folder / "manifest.json").write_bytes(raw)


def make_signed_release_dir(folder, **kwargs):
    make_release_dir(folder, **kwargs)
    key = folder / "signing.pem"
    pub_pem = folder / "signing.pub"
    subprocess.check_call(
        ["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(key)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    subprocess.check_call(
        ["openssl", "pkey", "-in", str(key), "-pubout", "-out", str(pub_pem)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    pub_der = subprocess.check_output(
        ["openssl", "pkey", "-in", str(key), "-pubout", "-outform", "DER"],
        stderr=subprocess.DEVNULL,
    )
    pub_hex = pub_der[-32:].hex()
    (folder / "test.pub").write_text(pub_hex, encoding="utf-8")
    subprocess.check_call(
        [
            "openssl", "pkeyutl", "-sign", "-rawin",
            "-inkey", str(key),
            "-in", str(folder / "manifest.json"),
            "-out", str(folder / "manifest.sig"),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    key.unlink()
    return pub_pem, pub_hex


class ReleaseInventoryTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_audit_only_and_gate_mode_distinction(self):
        # Audit-only mode reports remaining compatibility code without faking gate_ready.
        fake_cfg = {"seed": 42, "output": "runs"}
        orig_load = s6.load_run_config
        s6.load_run_config = lambda root=s6.ROOT: (fake_cfg, self.tmp)
        try:
            rc_audit = s6.run_release_inventory(["--audit-only"], root=s6.ROOT)
            rc_gate = s6.run_release_inventory([], root=s6.ROOT)
        finally:
            s6.load_run_config = orig_load

        self.assertEqual(rc_audit, 0)
        self.assertEqual(rc_gate, 1)

        reports = sorted(self.tmp.glob("*/release-inventory/report.json"))
        self.assertEqual(len(reports), 2)
        audit_rep = json.loads(reports[0].read_text(encoding="utf-8"))
        gate_rep = json.loads(reports[1].read_text(encoding="utf-8"))

        self.assertEqual(audit_rep["mode"], "audit_only")
        self.assertFalse(audit_rep["stage6_gate_ready"])
        self.assertFalse(audit_rep["release_verified"])
        self.assertEqual(audit_rep["summary"]["r1_r13_total"], 13)
        self.assertEqual(audit_rep["summary"]["r1_r13_unretired"], 1)
        self.assertEqual(sorted(audit_rep["summary"]["detached_tier_a"]), [])
        self.assertEqual(audit_rep["summary"]["active_production_tier_b_to_d"], ["R13"])
        r13 = next(r for r in audit_rep["retirement_inventory"] if r["id"] == "R13")
        self.assertEqual(r13["v5_client_signals"], [])
        self.assertTrue(any("pipe::listen" in hit for hit in r13["v5_server_signals"]))
        self.assertTrue(audit_rep["asset_catalog"]["ok"])
        self.assertTrue(audit_rep["xtask_pack"]["ok"])
        self.assertTrue(audit_rep["installer_iss"]["ok"])
        self.assertTrue(audit_rep["licenses"]["ok"])
        self.assertTrue(audit_rep["must_keep_guardrails"]["ok"])

        self.assertEqual(gate_rep["mode"], "stage6_gate")
        self.assertEqual(gate_rep["exit_code"], 1)
        self.assertFalse(gate_rep["stage6_gate_ready"])
        self.assertTrue(any(f.startswith("unretired.R13.") for f in gate_rep["failed_ids"]))
        self.assertFalse(any(f.startswith("unretired.R2.") for f in gate_rep["failed_ids"]))
        self.assertIn("release_dir", gate_rep["unavailable_ids"])

    def test_r13_detects_client_regression_without_listener(self):
        path = self.tmp / "platforms/windows/tsf/src/client.rs"
        path.parent.mkdir(parents=True)
        for expr in ("pipe_name()", "pipe_name_for_suffix(s)", "protocol::PIPE_NAME"):
            path.write_text(expr, encoding="utf-8")
            item = s6.audit_r1_to_r13(self.tmp)[-1]
            self.assertTrue(item["v5_client_signals"])
            self.assertFalse(item["v5_server_signals"])
        path.write_text("pipe_name_v6()", encoding="utf-8")
        self.assertEqual(s6.audit_r1_to_r13(self.tmp)[-1]["status"], "retired")

    def test_release_dir_rejects_signed_header_only_files(self):
        path = self.tmp / "placeholder"
        pem, key = make_signed_release_dir(path, placeholder=True)
        result = s6.verify_release_directory(path, pubkey=key)
        self.assertFalse(result["ok"])
        with self.assertRaisesRegex(ValueError, r"\S"):
            clean.rel.load(path, pem.read_bytes())

    def test_unsigned_experimental_candidate(self):
        path = self.tmp / "7"
        make_release_dir(path, experimental=True, release_allowed=False, distribution=False)
        self.assertFalse(s6.verify_release_directory(path)["ok"])
        result = s6.verify_release_directory(path, allow_experimental=True)
        self.assertTrue(result["ok"], result["errors"])
        self.assertEqual(result["checks"]["signature"], {"skipped": True})
        self.assertEqual(clean.rel.load(path, candidate=True), {
            name: (path / name).read_bytes() for name in ("base.lyb", "language.lym")
        })
        manifest = json.loads((path / "manifest.json").read_bytes())
        manifest["generation_id"] = 8
        (path / "manifest.json").write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "generation_id mismatch"):
            clean.rel.load(path, candidate=True)
        manifest["generation_id"] = 7
        (path / "manifest.json").write_text(json.dumps(manifest))
        language = path / "language.lym"
        with language.open("r+b") as stream:
            stream.seek(144)
            stream.write(b"TAMPERED")
        with self.assertRaisesRegex(ValueError, "sha256 mismatch"):
            clean.rel.load(path, candidate=True)
        language.unlink()
        with self.assertRaises(FileNotFoundError):
            clean.rel.load(path, candidate=True)

    def test_signed_stat_release_and_rejections(self):
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            good = base / "good"
            pub_pem, pub_hex = make_signed_release_dir(good)

            res_pem = s6.verify_release_directory(good, root=s6.ROOT, pubkey=str(pub_pem))
            self.assertTrue(res_pem["ok"], res_pem["errors"])
            res_hex = s6.verify_release_directory(good, root=s6.ROOT, pubkey=pub_hex)
            self.assertTrue(res_hex["ok"], res_hex["errors"])
            self.assertEqual(res_pem, res_hex)
            self.assertFalse(res_hex["experimental"])
            self.assertTrue(res_hex["release_allowed"])
            self.assertTrue(res_hex["checks"]["signature"]["ok"])
            self.assertFalse(s6.verify_release_directory(good)["ok"])
            expected = {name: (good / name).read_bytes() for name in ("base.lyb", "language.lym")}
            self.assertEqual(clean.rel.load(good, pub_pem.read_bytes()), expected)
            self.assertEqual(clean.rel.load(good, bytes.fromhex(pub_hex)), expected)
            manifest = json.loads((good / "manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["compatibility"], "v1-clean-bmp")
            self.assertEqual(len(manifest["generation"]), 32)
            self.assertEqual(len(pub_hex), 64)

            # Bad signature -> rejected.
            bad_sig = base / "bad_sig"
            shutil.copytree(good, bad_sig)
            (bad_sig / "manifest.sig").write_bytes(bytes(64))
            res_bad_sig = s6.verify_release_directory(bad_sig, root=s6.ROOT, pubkey=pub_hex)
            self.assertFalse(res_bad_sig["ok"])
            self.assertTrue(any("signature" in e for e in res_bad_sig["errors"]))

            # Tampered language.lym -> rejected.
            bad_lm = base / "bad_lm"
            shutil.copytree(good, bad_lm)
            with (bad_lm / "language.lym").open("r+b") as f:
                f.seek(144)
                f.write(b"TAMPERED")
            res_bad_lm = s6.verify_release_directory(bad_lm, root=s6.ROOT, pubkey=pub_hex)
            self.assertFalse(res_bad_lm["ok"])
            with self.assertRaisesRegex(ValueError, "sha256 mismatch"):
                clean.rel.load(bad_lm, pub_pem.read_bytes())
            self.assertTrue(any("sha256" in e for e in res_bad_lm["errors"]))

            # Mixed generation ID between base.lyb and language.lym -> rejected.
            mixed = base / "mixed"
            _, mixed_hex = make_signed_release_dir(mixed, mix_lm_gen=True)
            res_mixed = s6.verify_release_directory(mixed, root=s6.ROOT, pubkey=mixed_hex)
            self.assertFalse(res_mixed["ok"])
            self.assertTrue(any("generation" in e for e in res_mixed["errors"]))

            # A valid signature cannot promote a candidate to a release.
            exp = base / "exp"
            _, exp_hex = make_signed_release_dir(exp, experimental=True, release_allowed=False, distribution=False)
            self.assertFalse(s6.verify_release_directory(exp, pubkey=exp_hex)["ok"])
            self.assertFalse(s6.verify_release_directory(exp, allow_experimental=True)["ok"])
            self.assertFalse(s6.verify_release_directory(exp, pubkey=pub_hex)["ok"])
            candidate = s6.verify_release_directory(exp, pubkey=exp_hex, allow_experimental=True)
            self.assertTrue(candidate["ok"], candidate["errors"])

            (exp / "manifest.sig").unlink()
            self.assertFalse(s6.verify_release_directory(exp, pubkey=exp_hex)["ok"])

            nodist = base / "nodist"
            _, nodist_hex = make_signed_release_dir(nodist, experimental=False, release_allowed=True, distribution=False)
            res_nodist = s6.verify_release_directory(nodist, root=s6.ROOT, pubkey=nodist_hex)
            self.assertTrue(res_nodist["ok"], res_nodist["errors"])

    def test_legacy_payload_is_not_a_v1_release(self):
        with tempfile.TemporaryDirectory() as folder:
            payload = Path(folder)
            data = b"dummy-dict-bytes"
            (payload / "main.pyd4").write_bytes(data)
            (payload / "LICENSE").write_text("GPL", encoding="utf-8")
            (payload / "licenses").mkdir()
            manifest = {
                "schema_version": 1,
                "compat_group": "lueying-assets-v1",
                "assets": [
                    {
                        "id": "main-dict-v4",
                        "path": "main.pyd4",
                        "bytes": len(data),
                        "sha256": s6.sha256_bytes(data),
                    }
                ],
            }
            (payload / "assets-manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            self.assertFalse(s6.verify_release_directory(payload, root=s6.ROOT)["ok"])

            (payload / "main.pyd4").write_bytes(b"corrupted")
            self.assertFalse(s6.verify_release_directory(payload, root=s6.ROOT)["ok"])


class RollbackDrillAndG5UnitTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_rollback_drill_python_mode_and_missing_assets(self):
        with tempfile.TemporaryDirectory() as folder:
            src = Path(folder) / "assets"
            src.mkdir()
            base, lm = synthetic_pair(bytes([0x44]) * 16)
            (src / "base.lyb").write_bytes(base)
            (src / "language.lym").write_bytes(lm)
            (src / "ids.json").write_bytes(clean.dump({"a": 1}))

            fake_cfg = {"seed": 42, "output": "runs"}
            orig_load = s6.load_run_config
            s6.load_run_config = lambda root=s6.ROOT: (fake_cfg, self.tmp)
            try:
                rc_ok = s6.run_rollback_drill(["--assets-dir", str(src), "--skip-rust"], root=s6.ROOT)
                rc_missing = s6.run_rollback_drill(["--assets-dir", str(Path(folder) / "nope"), "--skip-rust"], root=s6.ROOT)
            finally:
                s6.load_run_config = orig_load

        self.assertEqual(rc_ok, 0)
        self.assertEqual(rc_missing, 2)
        reports = sorted(self.tmp.glob("*/rollback-drill/report.json"))
        self.assertEqual(len(reports), 2)
        ok_rep = json.loads(reports[0].read_text(encoding="utf-8"))
        self.assertEqual(ok_rep["status"], "pass")
        self.assertFalse(ok_rep["release_verified"])
        self.assertTrue(ok_rep["assertions"]["py_gen_n_verified"]["ok"])
        self.assertTrue(ok_rep["assertions"]["py_corrupt_n_plus_1_rejected"]["ok"])
        self.assertTrue(ok_rep["assertions"]["py_rollback_recovers_gen_n"]["ok"])

    def test_g5_metric_evaluator_enforces_hard_invariants(self):
        good = {
            "g5_rounds": 1000,
            "resurrections": 0,
            "cross_domain": 0,
            "plaintext": 0,
            "false_durable_ack": 0,
            "g5_failed_rounds": 0,
            **{f"g5_class_{i}": 125 for i in range(8)},
            "g5_windows_dpapi_rounds": 16,
        }
        self.assertEqual(s6.evaluate_g5_metrics(good, require_windows_dpapi=True), [])

        for field, bad_val in [
            ("g5_rounds", 999),
            ("resurrections", 1),
            ("cross_domain", 1),
            ("plaintext", 1),
            ("false_durable_ack", 1),
            ("g5_failed_rounds", 1),
            ("g5_class_7", 0),
        ]:
            mut = dict(good)
            mut[field] = bad_val
            errs = s6.evaluate_g5_metrics(mut, require_windows_dpapi=False)
            self.assertTrue(errs, f"expected failure when {field}={bad_val}")

        no_dpapi = dict(good, g5_windows_dpapi_rounds=0)
        self.assertTrue(s6.evaluate_g5_metrics(no_dpapi, require_windows_dpapi=True))

    def test_inline_nocapture_parsers(self):
        sample = (
            "test foo::bar ... DRILL_ASSERT first_item pass gen=1\n"
            "DRILL_ASSERT second_item pass watermark=3\n"
            "test baz::qux ... METRIC g5_seed 42\n"
            "METRIC g5_rounds 1000\n"
        )
        drills = {k: (st, d.strip()) for k, st, d in s6.DRILL_ASSERT_RE.findall(sample)}
        self.assertEqual(drills, {"first_item": ("pass", "gen=1"), "second_item": ("pass", "watermark=3")})
        metrics = {k: int(v) for k, v in s6.METRIC_RE.findall(sample)}
        self.assertEqual(metrics, {"g5_seed": 42, "g5_rounds": 1000})


if __name__ == "__main__":
    unittest.main()
