#!/usr/bin/env python3
"""缺陷清单工具的单测。"""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

import bug_inventory


class SurvivalTests(unittest.TestCase):
    def test_all_files_present(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "a.rs").write_text("x", encoding="utf-8")
            (root / "b.rs").write_text("x", encoding="utf-8")
            self.assertEqual(bug_inventory.survival("a.rs,b.rs", root), "是(2/2)")

    def test_partially_gone(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "a.rs").write_text("x", encoding="utf-8")
            self.assertEqual(bug_inventory.survival("a.rs,b.rs", root), "是(1/2)")

    def test_all_gone(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertEqual(bug_inventory.survival("a.rs,b.rs", root), "否(路径已消失)")

    def test_empty_list_is_gone(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(bug_inventory.survival("", Path(tmp)), "否(路径已消失)")


class RewriteTests(unittest.TestCase):
    def test_property_column_comes_from_the_gate(self):
        rows = [["abc123", "2026-01-01", "core", "", "标题", "a.rs", "是"]]
        gate = {"abc123": "落定必须原样上屏"}
        out = bug_inventory.rewrite(rows, Path("/nonexistent-root"), gate)
        self.assertEqual(out[0][3], "落定必须原样上屏")

    def test_missing_gate_commit_is_reported(self):
        rows = [["abc123", "2026-01-01", "core", "", "标题", "a.rs", "是"]]
        self.assertEqual(bug_inventory.missing_gate_rows(rows, {"def456": "x"}), ["def456"])
        self.assertEqual(bug_inventory.missing_gate_rows(rows, {"abc123": "x"}), [])


class GateTests(unittest.TestCase):
    def test_gate_rows_are_parsed(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "gate.tsv"
            path.write_text(
                "# 注释\n997eb6c3\tlueying-core\tchannel_invariants\t属性说明\tcrates/core/src/x.rs\n",
                encoding="utf-8",
            )
            gate = bug_inventory.gate_properties(path)
            self.assertEqual(gate, {"997eb6c3": "属性说明"})


if __name__ == "__main__":
    unittest.main()
