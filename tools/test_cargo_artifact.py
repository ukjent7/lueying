#!/usr/bin/env python3
"""Tests for the Cargo artifact helper."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path
from unittest import mock

import cargo_artifact


class FindTests(unittest.TestCase):
    def test_finds_exactly_one_artifact(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            wanted = root / "a" / "foo.exe"
            other = root / "b" / "bar.exe"
            wanted.parent.mkdir()
            other.parent.mkdir()
            wanted.write_text("wanted", encoding="utf-8")
            other.write_text("other", encoding="utf-8")
            self.assertEqual(cargo_artifact.find_artifact({wanted, other}, "foo.exe"), wanted.resolve())

    def test_duplicate_names_are_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            first = root / "a" / "foo.exe"
            second = root / "b" / "foo.exe"
            first.parent.mkdir()
            second.parent.mkdir()
            first.write_text("a", encoding="utf-8")
            second.write_text("b", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "Expected one"):
                cargo_artifact.find_artifact({first, second}, "foo.exe")

    def test_missing_artifact_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(ValueError, "found none"):
                cargo_artifact.find_artifact({Path(tmp) / "bar.exe"}, "foo.exe")


class MultiArtifactTests(unittest.TestCase):
    def test_parse_name_only_and_output(self):
        self.assertEqual(
            cargo_artifact.parse_artifacts(["a.exe", "b.exe=out/b.exe"]),
            [("a.exe", None), ("b.exe", Path("out/b.exe"))],
        )

    def test_parse_rejects_empty_name(self):
        with self.assertRaises(ValueError):
            cargo_artifact.parse_artifacts(["=out.exe"])

    def test_collects_all_from_one_build_result(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = {root / name for name in ("a.exe", "b.dll")}
            for artifact in artifacts:
                artifact.write_text(artifact.name, encoding="utf-8")
            outputs = cargo_artifact.collect(
                artifacts,
                [("a.exe", root / "out" / "a.exe"), ("b.dll", root / "out" / "b.dll")],
            )
            self.assertEqual(
                outputs,
                [root / "out" / "a.exe", root / "out" / "b.dll"],
            )
            self.assertEqual((root / "out" / "a.exe").read_text(encoding="utf-8"), "a.exe")

    def test_collect_without_output_keeps_source_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifact = root / "a.exe"
            artifact.write_text("a", encoding="utf-8")
            self.assertEqual(
                cargo_artifact.collect({artifact}, [("a.exe", None)]),
                [artifact.resolve()],
            )

    def test_legacy_cli_and_multi_cli_share_one_build(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifacts = {root / name for name in ("a.exe", "b.dll")}
            for artifact in artifacts:
                artifact.write_text(artifact.name, encoding="utf-8")
            with mock.patch.object(cargo_artifact, "build", return_value=artifacts) as build:
                self.assertEqual(
                    cargo_artifact.main(["--output", str(root / "legacy.exe"), "a.exe", "--", "--release"]),
                    0,
                )
                self.assertTrue((root / "legacy.exe").is_file())
                self.assertEqual(
                    cargo_artifact.main(
                        [
                            "--artifact",
                            f"a.exe={root / 'multi-a.exe'}",
                            "--artifact",
                            f"b.dll={root / 'multi-b.dll'}",
                            "--",
                            "--release",
                        ]
                    ),
                    0,
                )
                self.assertTrue((root / "multi-a.exe").is_file())
                self.assertTrue((root / "multi-b.dll").is_file())
                self.assertEqual(build.call_count, 2)


if __name__ == "__main__":
    unittest.main()
