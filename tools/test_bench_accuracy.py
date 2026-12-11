import argparse
import io
import json
import random
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

import bench_accuracy as accuracy
import bench_shared as legacy


class AccuracyTests(unittest.TestCase):
    def test_assets_read_indented_fetch_calls(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            tools = root / "tools"
            data = root / "data"
            tools.mkdir()
            (data / "rerank").mkdir(parents=True)
            expected = {}
            models = [f"rerank/rerank-{tier}.{ext}" for tier in ("8m", "25m")
                      for ext in ("ort", "model.json", "vocab.json")]
            for script, names in (
                ("fetch_dict.sh", ["main.pyd4", "collocation.bin"]),
                ("fetch_rerank.sh", models),
            ):
                calls = []
                for name in names:
                    path = data / name
                    path.write_bytes(name.encode())
                    expected[name] = accuracy.digest(path)
                    calls.append(f"  fetch {expected[name]} {path.name}\n")
                (tools / script).write_text("if true; then\n" + "".join(calls) + "fi\n",
                                            encoding="utf-8")
            with patch.object(accuracy, "ROOT", root):
                self.assertEqual(expected, accuracy.assets(data))
                (data / models[0]).write_bytes(b"corrupt")
                with self.assertRaisesRegex(ValueError, "checksum mismatch"):
                    accuracy.assets(data)

    def test_frozen_suites_and_release_overlap(self):
        for suite, n, n_settled in (("nightly", 2000, 2000), ("release", 2000, 2000)):
            with self.subTest(suite=suite):
                cases, _ = accuracy.choose(suite)
                self.assertEqual(n, len({c.intent for c, _ in cases}))
                self.assertEqual(n_settled, sum(enabled for _, enabled in cases))
                self.assertEqual(accuracy.MANIFESTS[suite], accuracy.sha(accuracy.payload(cases).encode()))
                if suite == "release":
                    overlaps = accuracy.overlap_annotations()
                    self.assertTrue(any("same_gold_context" in kinds for kinds in overlaps.values()))
                    for case, _ in cases:
                        self.assertFalse(overlaps.get(case.ref, {}).keys() - {"same_key_gold_only"})

    def test_frozen_base_snapshot_matches_contract(self):
        for suite in ("nightly", "release"):
            with self.subTest(suite=suite):
                cases, _ = accuracy.choose(suite)
                contract = {
                    "protocol": accuracy.PROTOCOL,
                    "manifest": accuracy.MANIFESTS[suite],
                    "reference_revision": accuracy.BASE_REV,
                }
                rows = accuracy.load_base_snapshot(suite, contract)
                self.assertEqual(len(cases), len(rows))
                accuracy.validate(rows, {case.ref: (case, settle) for case, settle in cases})

    def test_numerical_interval_keeps_uncertainty_when_there_are_no_flips(self):
        lo, hi = accuracy.paired_interval(600, 0, 0, 0.025)
        self.assertAlmostEqual(-0.00842295, lo, places=7)
        self.assertAlmostEqual(-lo, hi)
        self.assertAlmostEqual(0.98304757249, accuracy.binomial_upper(3, 2, 0.05), places=8)

    def test_p1_regression_fails_full_gate(self):
        cases = [(accuracy.Case("fixture", i, "word-full-writing", "gov", "a", "阿", str(i)), True)
                 for i in range(300)]
        base = {}
        head = {}
        for i, (case, _) in enumerate(cases):
            ranks = dict(dict.fromkeys(accuracy.RANKS, 0), picks=1, pages=0, error_pos=-1)
            base[case.ref] = dict(ranks)
            head[case.ref] = dict(ranks)
            if i < 24:
                head[case.ref]["rank_settled"] = head[case.ref]["strict_rank_settled"] = 8
        expected = {case.ref: (case, True) for case, _ in cases}
        accuracy.validate(base, expected)
        accuracy.validate(head, expected)
        lines, failures = accuracy.compare("nightly", cases, base, head)
        self.assertTrue(any("settled/all P@1" in failure for failure in failures))
        self.assertIn("| settled/all | normalized P@1 *", "\n".join(lines))
        del head[next(iter(head))]
        with self.assertRaisesRegex(ValueError, "missing 1"):
            accuracy.validate(head, expected)

    def test_legacy_pairing_uses_ids_and_does_not_take_intersection(self):
        repeat = {"category": "daily", "input": "ni", "expected": "你", "rank": "0"}
        base = [dict(repeat, case_ref="a"), dict(repeat, case_ref="b", rank="5")]
        head = [dict(repeat, case_ref="b", rank="3"), dict(repeat, case_ref="a", rank="5")]
        pairs = legacy.paired(base, head)["daily"]
        self.assertEqual((0, 1), (pairs["top1"]["improved"], pairs["top1"]["regressed"]))
        self.assertEqual((1, 1), (pairs["top5"]["improved"], pairs["top5"]["regressed"]))
        with self.assertRaisesRegex(SystemExit, "用例不一致"):
            legacy.paired(base, head[:1])
        with self.assertRaisesRegex(SystemExit, "重复键"):
            legacy.paired([repeat, repeat], [repeat, repeat])
        with self.assertRaisesRegex(SystemExit, "字段不一致"):
            legacy.paired(base, [dict(head[0], expected="泥"), head[1]])

    def test_shard_parser(self):
        self.assertEqual((0, 4), accuracy.parse_shard("0/4"))
        self.assertEqual((3, 4), accuracy.parse_shard("3/4"))
        for bad in ("4/4", "1", "x/2"):
            with self.subTest(bad=bad), self.assertRaises(Exception):
                accuracy.parse_shard(bad)

    def test_kyss_and_error_position_report(self):
        self.assertAlmostEqual(1.0, accuracy.kyss(1, 0))
        self.assertAlmostEqual(0.5, accuracy.kyss(1, 1))
        self.assertIsNone(accuracy.kyss(-1, 0))
        case = accuracy.Case("fixture", 0, "word-full-writing", "gov", "a", "阿", "")
        base = {case.ref: {"picks": 1, "pages": 0, "error_pos": 0}}
        head = {case.ref: {"picks": 1, "pages": 1, "error_pos": 1}}
        lines = "\n".join(accuracy.selection_report([case], base, head))
        self.assertIn("### Selection cost (KySS, adaptive candidate strip)", lines)
        self.assertIn("| clean | 1 | 1.000 | 0.500 | -50.00 | [-50.00, -50.00] | 0 | 0 |", lines)
        self.assertIn("| 0 | 1 | 0 |", lines)
        self.assertIn("| 1 | 0 | 1 |", lines)

    def test_kyss_is_corpus_ratio_not_case_mean(self):
        cases = [
            accuracy.Case("fixture", i, "word-full-writing", "gov", "a", "阿", "")
            for i in range(2)
        ]
        base = {
            cases[0].ref: {"picks": 1, "pages": 0, "error_pos": -1},
            cases[1].ref: {"picks": 1, "pages": 9, "error_pos": -1},
        }
        head = {key: dict(value) for key, value in base.items()}
        lines = "\n".join(accuracy.selection_report(cases, base, head))
        # 2 个理想键 / (2 个理想键 + 9 次翻页) = 0.182；不是 (1 + 0.1) / 2。
        self.assertIn("| all | 2 | 0.182 | 0.182 |", lines)

    def test_kyss_regression_fails_gate(self):
        cases = [(accuracy.Case("fixture", i, "word-full-writing", "gov", "a", "阿", str(i)), True)
                 for i in range(100)]
        base = {case.ref: dict(dict.fromkeys(accuracy.RANKS, 0), picks=1, pages=0, error_pos=-1)
                for case, _ in cases}
        head = {case.ref: dict(dict.fromkeys(accuracy.RANKS, 0), picks=1, pages=1, error_pos=-1)
                for case, _ in cases}
        lines, failures = accuracy.compare("nightly", cases, base, head)
        self.assertTrue(any("all KySS" in failure for failure in failures), failures)
        self.assertIn("all KySS", "\n".join(lines + failures))

    def test_inconclusive_interval_stops_release_but_not_nightly(self):
        cases = [(accuracy.Case("fixture", i, "word-full-writing", "gov", "a", "阿", str(i)), True)
                 for i in range(100)]
        scores = {case.ref: dict(dict.fromkeys(accuracy.RANKS, 0), picks=1, pages=0, error_pos=-1) for case, _ in cases}
        nightly, failures = accuracy.compare("nightly", cases, scores, scores)
        self.assertFalse(failures)
        self.assertIn("settled/all P@1: inconclusive at -2 pp", "\n".join(nightly))
        _, failures = accuracy.compare("release", cases, scores, scores)
        self.assertEqual(["settled/all P@1: inconclusive at -2 pp",
                          "settled/clean P@1: inconclusive at -2 pp"], failures)


class MergeProvenanceTests(unittest.TestCase):
    def test_mixed_head_or_base_binaries_are_rejected(self):
        good = {"head_binary": "head-a", "base_binary": "base-a"}
        for field in ("head_binary", "base_binary"):
            with self.subTest(field=field):
                parts = [good, dict(good, **{field: "other"})]
                with self.assertRaisesRegex(ValueError, f"mixed {field}"):
                    accuracy.merge_provenance(parts)
        with self.assertRaisesRegex(ValueError, "missing head_binary"):
            accuracy.merge_provenance([{"base_binary": "base-a"}])

    def test_mixed_binary_partial_fails_the_merge_report(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            paths = []
            for index, head in enumerate(("head-a", "head-b")):
                path = root / f"part-{index}.json"
                path.write_text(json.dumps({
                    "head_binary": head,
                    "base_binary": "base-a",
                }), encoding="utf-8")
                paths.append(path)
            report = root / "report.md"
            with redirect_stdout(io.StringIO()):
                status = accuracy.merge(argparse.Namespace(
                    suite="nightly", merge=paths, report=report))
            self.assertEqual(1, status)
            text = report.read_text(encoding="utf-8")
            self.assertIn("mixed head_binary", text)
            self.assertIn("Result: FAIL", text)


def _reference_kyss_stats(scope, base, head):
    """The original four-pass implementation, kept as an equivalence oracle."""
    rows = []
    for c in scope:
        bp, bg = base[c.ref]["picks"], base[c.ref]["pages"]
        hp, hg = head[c.ref]["picks"], head[c.ref]["pages"]
        if bp >= 0 and hp >= 0:
            rows.append((bp, bg, hp, hg))
    base_stuck = sum(base[c.ref]["picks"] < 0 for c in scope)
    head_stuck = sum(head[c.ref]["picks"] < 0 for c in scope)
    if not rows:
        return 0, 0.0, 0.0, 0.0, 0.0, 0.0, base_stuck, head_stuck
    base_keys = sum(r[0] for r in rows)
    base_pages = sum(r[1] for r in rows)
    head_keys = sum(r[2] for r in rows)
    head_pages = sum(r[3] for r in rows)
    before = base_keys / (base_keys + base_pages)
    after = head_keys / (head_keys + head_pages)
    rng = random.Random(20261129)
    n = len(rows)
    observed = after - before
    boot = []
    for _ in range(500):
        sample = [rows[rng.randrange(n)] for _ in range(n)]
        bp = sum(r[0] for r in sample)
        bg = sum(r[1] for r in sample)
        hp = sum(r[2] for r in sample)
        hg = sum(r[3] for r in sample)
        boot.append(hp / (hp + hg) - bp / (bp + bg))
    boot.sort()
    lo = boot[int(0.025 * (len(boot) - 1))]
    hi = boot[int(0.975 * (len(boot) - 1))]
    return n, before, after, observed, lo, hi, base_stuck, head_stuck


class KyssEquivalenceTests(unittest.TestCase):
    def test_single_pass_bootstrap_matches_four_pass_reference(self):
        rng = random.Random(20261208)
        for trial in range(40):
            size = rng.randint(0, 25)
            cases = [accuracy.Case("fixture", i, "word-full-writing", "gov", "a", "阿", "")
                     for i in range(size)]
            base, head = {}, {}
            for case in cases:
                base[case.ref] = {"picks": rng.choice([-1, *range(1, 17)]),
                                  "pages": rng.randint(0, 20)}
                head[case.ref] = {"picks": rng.choice([-1, *range(1, 17)]),
                                  "pages": rng.randint(0, 20)}
            with self.subTest(trial=trial):
                self.assertEqual(_reference_kyss_stats(cases, base, head),
                                 accuracy._kyss_stats(cases, base, head))


if __name__ == "__main__":
    unittest.main()
