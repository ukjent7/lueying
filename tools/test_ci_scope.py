#!/usr/bin/env python3
"""Tests for the scenario-adaptive CI scope classifier."""

from __future__ import annotations

import io
import subprocess
import tempfile
import unittest
from pathlib import Path

import ci_scope


class ClassifyTests(unittest.TestCase):
    def flags(self, *paths, **kwargs):
        return ci_scope.classify(paths, **kwargs)

    def test_docs_only(self):
        flags = self.flags("README.md", "docs/benchmark-design.md")
        self.assertTrue(flags["docs_only"])
        self.assertFalse(flags["full"])
        self.assertFalse(flags["core"])

    def test_empty_diff_is_not_docs_only(self):
        flags = self.flags()
        self.assertFalse(flags["docs_only"])
        self.assertFalse(flags["full"])

    def test_mixed_docs_and_code_runs_code(self):
        flags = self.flags("README.md", "crates/core/src/lib.rs")
        self.assertFalse(flags["docs_only"])
        self.assertTrue(flags["core"])
        self.assertTrue(flags["ui_cost"])

    def test_core_and_dictionary(self):
        flags = self.flags("crates/dict/src/lib.rs", "dicts/eval-shared-v1.tsv")
        self.assertTrue(flags["core"])
        self.assertTrue(flags["ui_cost"])
        self.assertFalse(flags["windows"])

    def test_render_is_ui_cost_not_core(self):
        flags = self.flags("crates/render/src/lib.rs")
        self.assertTrue(flags["ui_cost"])
        self.assertFalse(flags["core"])

    def test_ui_server_files(self):
        flags = self.flags("platforms/windows/server/src/ui/panel.rs")
        self.assertTrue(flags["ui_cost"])
        self.assertTrue(flags["windows"])

    def test_candidate_panel_is_ui_cost(self):
        flags = self.flags("platforms/windows/server/src/candidate_panel.rs")
        self.assertTrue(flags["ui_cost"])

    def test_packaging(self):
        for path in (
            "installer/lueying.iss",
            "platforms/windows/installer/src/lib.rs",
            "xtask/src/pack.rs",
            "licenses/CC-BY-4.0.txt",
        ):
            with self.subTest(path=path):
                flags = self.flags(path)
                self.assertTrue(flags["packaging"])
                self.assertFalse(flags["full"])

    def test_win_e2e(self):
        flags = self.flags("platforms/windows/win-e2e/src/install.rs")
        self.assertTrue(flags["win_e2e"])
        self.assertTrue(flags["windows"])

    def test_windows_products_and_extensions(self):
        for path in (
            "platforms/windows/server/src/main.rs",
            "platforms/windows/settings/src/main.rs",
            "platforms/windows/tsf/src/lib.rs",
            "crates/win-keys/src/lib.rs",
            "crates/ext/src/lib.rs",
            "extensions/shot-ocr/src/lib.rs",
            "tools/build_wasm.py",
            "tools/cargo_artifact.py",
            "blood-tools/build-wasm/main.blood",
            "blood-tools/cargo-artifact/main.blood",
            "blood-tools/ci-windows-bundle/main.blood",
        ):
            with self.subTest(path=path):
                flags = self.flags(path)
                self.assertTrue(flags["windows"])
                self.assertFalse(flags["full"])

    def test_blood_tools_categories(self):
        for path in (
            "blood-tools/bench-accuracy/main.blood",
            "blood-tools/bench-shared/main.blood",
            "blood-tools/check-bench-data/main.blood",
            "blood-tools/freeze-accuracy-base/main.blood",
            "blood-tools/make-dev-v4/main.blood",
            "blood-tools/make-eval-v3/main.blood",
            "blood-tools/memory-retention/main.blood",
            "blood-tools/property-gate/main.blood",
        ):
            with self.subTest(path=path):
                flags = self.flags(path)
                self.assertTrue(flags["core"])
                self.assertFalse(flags["full"])
        flags = self.flags("blood-tools/bench-ui-cost/main.blood")
        self.assertTrue(flags["ui_cost"])
        self.assertFalse(flags["full"])
        flags = self.flags("blood-tools/ci-scope/main.blood")
        self.assertTrue(flags["full"])
        flags = self.flags("blood-tools/workspace.blood")
        self.assertTrue(flags["full"])

    def test_global_and_toolchain_files_force_full(self):
        for path in (
            "Cargo.toml",
            "crates/foo/Cargo.toml",
            "Cargo.lock",
            ".cargo/config.toml",
            "rust-toolchain.toml",
            ".github/workflows/ci.yml",
        ):
            with self.subTest(path=path):
                flags = self.flags(path)
                self.assertTrue(flags["full"])
                self.assertFalse(flags["docs_only"])

    def test_unknown_paths_force_full(self):
        for path in (
            "new-file.txt",
            "docs/visual-audit/evidence/shot.png",
            "docs/visual-audit/check.py",
            "tools/unknown.py",
            "crates/newcrate/src/lib.rs",
            "platforms/windows/unknown/src/lib.rs",
        ):
            with self.subTest(path=path):
                flags = self.flags(path)
                self.assertTrue(flags["full"])

    def test_union_of_categories(self):
        flags = self.flags(
            "crates/core/src/lib.rs",
            "platforms/windows/server/src/ui/panel.rs",
            "installer/lueying.iss",
        )
        self.assertTrue(flags["core"])
        self.assertTrue(flags["ui_cost"])
        self.assertTrue(flags["windows"])
        self.assertTrue(flags["packaging"])
        self.assertFalse(flags["full"])

    def test_baseline_missing_is_full(self):
        flags = self.flags("README.md", baseline_missing=True)
        self.assertTrue(flags["full"])
        self.assertFalse(flags["docs_only"])

    def test_normalize_windows_separators_and_dot_prefix(self):
        self.assertEqual(ci_scope.normalize(".\\crates\\core\\src\\x.rs"), "crates/core/src/x.rs")
        self.assertEqual(ci_scope.normalize("./docs/a.md"), "docs/a.md")
        self.assertEqual(ci_scope.normalize(".github/workflows/ci.yml"), ".github/workflows/ci.yml")

    def test_parse_diff_z(self):
        self.assertEqual(
            ci_scope.parse_diff_z("a.rs\0dir/b.md\0\0"),
            ["a.rs", "dir/b.md"],
        )

    def test_classify_reason_is_retained(self):
        flags = self.flags("README.md", reason="1 changed file(s)")
        self.assertEqual(flags["reason"], "1 changed file(s)")


class OutputTests(unittest.TestCase):
    def test_write_outputs_uses_github_actions_booleans(self):
        stream = io.StringIO()
        flags = ci_scope.classify(["docs/benchmark-design.md"])
        ci_scope.write_outputs(flags, stream)
        lines = stream.getvalue().splitlines()
        self.assertIn("docs_only=true", lines)
        self.assertIn("full=false", lines)
        self.assertIn("windows=false", lines)

    def test_forced_full_outputs_every_key(self):
        stream = io.StringIO()
        ci_scope.write_outputs(ci_scope.forced("no baseline"), stream)
        text = stream.getvalue()
        self.assertIn("full=true", text)
        self.assertIn("docs_only=false", text)


class GitDiffTests(unittest.TestCase):
    def test_changed_files_disables_renames(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.email", "ci@example.invalid"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.name", "CI"], cwd=root, check=True)
            (root / "old.txt").write_text("x", encoding="utf-8")
            subprocess.run(["git", "add", "old.txt"], cwd=root, check=True)
            subprocess.run(["git", "commit", "-qm", "first"], cwd=root, check=True)
            first = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
            (root / "old.txt").rename(root / "new.txt")
            subprocess.run(["git", "add", "-A"], cwd=root, check=True)
            subprocess.run(["git", "commit", "-qm", "rename"], cwd=root, check=True)
            self.assertEqual(
                sorted(ci_scope.changed_files(root, first, "HEAD")),
                ["new.txt", "old.txt"],
            )


if __name__ == "__main__":
    unittest.main()
