#!/usr/bin/env python3
"""Tests for the Windows release-input bundle manifest."""

from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

import ci_windows_bundle as bundle

SHA = "b578bb8139f2d5dd64d3754fcc37794a4456dfdc"


class BundleTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name) / "checkout"
        self.staging = Path(self._tmp.name) / "staging"
        self.root.mkdir()
        (self.root / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "1.100.1"\n', encoding="utf-8"
        )
        for index, spec in enumerate(bundle.SPECS):
            source = self.root / spec.origin
            source.parent.mkdir(parents=True, exist_ok=True)
            source.write_bytes(f"payload-{index}".encode())

    def tearDown(self):
        self._tmp.cleanup()

    def create(self):
        return bundle.create(self.root, self.staging, SHA, "rustc test", "cargo test")

    def verify(self):
        return bundle.verify(self.root, self.staging, SHA)

    def test_create_writes_complete_allow_list(self):
        manifest = self.create()
        self.assertEqual(manifest["schema"], bundle.SCHEMA)
        self.assertEqual(manifest["commit"], SHA)
        self.assertEqual(manifest["artifact"], f"{bundle.SCHEMA}-{SHA}")
        self.assertEqual({entry["path"] for entry in manifest["files"]}, bundle.expected_paths())
        self.assertEqual(len(manifest["files"]), 12)
        self.assertEqual(manifest["toolchain"]["rustc"], "rustc test")
        self.assertTrue((self.staging / bundle.MANIFEST).is_file())
        self.verify()

    def test_every_file_hash_is_checked(self):
        self.create()
        target = self.staging / "target/release/lueying-server.exe"
        target.write_bytes(b"tampered!")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            self.verify()

    def test_missing_file_is_rejected(self):
        self.create()
        (self.staging / "extensions/shot-ocr/extension.wasm").unlink()
        with self.assertRaisesRegex(ValueError, "missing regular file"):
            self.verify()

    def test_extra_file_is_rejected(self):
        self.create()
        (self.staging / "target" / "notes.txt").write_text("extra", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "unexpected files"):
            self.verify()

    def test_short_sha_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "full 40-character"):
            bundle.create(self.root, self.staging, "b578bb8", "rustc", "cargo")

    def test_wrong_sha_is_rejected(self):
        self.create()
        with self.assertRaisesRegex(ValueError, "does not match"):
            bundle.verify(self.root, self.staging, "0" * 40)

    def test_contract_mismatch_is_rejected(self):
        manifest = self.create()
        manifest["build_contract"] = dict(manifest["build_contract"], unsigned=False)
        (self.staging / bundle.MANIFEST).write_text(json.dumps(manifest), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "build contract"):
            self.verify()

    def test_role_mismatch_is_rejected(self):
        manifest = self.create()
        manifest["files"][0]["role"] = "fixture"
        (self.staging / bundle.MANIFEST).write_text(json.dumps(manifest), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "expected role"):
            self.verify()

    def test_toolchain_pin_mismatch_is_rejected(self):
        self.create()
        (self.root / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "1.101.0"\n', encoding="utf-8"
        )
        with self.assertRaisesRegex(ValueError, "toolchain pin"):
            self.verify()

    def test_restore_copies_every_file(self):
        self.create()
        shutil_root = Path(self._tmp.name) / "restore"
        shutil_root.mkdir()
        (shutil_root / "rust-toolchain.toml").write_text(
            (self.root / "rust-toolchain.toml").read_text(encoding="utf-8"),
            encoding="utf-8",
        )
        bundle.restore(shutil_root, self.staging, SHA)
        for spec in bundle.SPECS:
            self.assertEqual(
                (shutil_root / spec.path).read_bytes(),
                (self.staging / spec.path).read_bytes(),
            )

    def test_missing_source_is_reported(self):
        (self.root / "target/release/xtask.exe").unlink()
        with self.assertRaisesRegex(ValueError, "missing build input"):
            self.create()

    def test_staging_cannot_be_the_checkout_root(self):
        with self.assertRaisesRegex(ValueError, "must not be the checkout root"):
            bundle.create(self.root, self.root, SHA, "rustc", "cargo")

    def test_arm64_dll_uses_its_own_directory(self):
        manifest = self.create()
        paths = {entry["path"] for entry in manifest["files"]}
        self.assertIn("target/tsf-arm64/lueying_tsf.dll", paths)
        arm64 = next(entry for entry in manifest["files"] if entry["role"] == "tsf-arm64")
        self.assertEqual(arm64["path"], "target/tsf-arm64/lueying_tsf.dll")

    def test_restored_bundle_can_be_recreated(self):
        first = self.create()
        reused = Path(self._tmp.name) / "reused-checkout"
        reused.mkdir()
        (reused / "rust-toolchain.toml").write_text(
            (self.root / "rust-toolchain.toml").read_text(encoding="utf-8"),
            encoding="utf-8",
        )
        bundle.restore(reused, self.staging, SHA)
        second_staging = Path(self._tmp.name) / "second-staging"
        second = bundle.create(reused, second_staging, SHA, "rustc test", "cargo test")
        self.assertEqual(first["files"], second["files"])


if __name__ == "__main__":
    unittest.main()
