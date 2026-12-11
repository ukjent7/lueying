import argparse
import copy
import io
import json
import random
import subprocess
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


def _product_tree(root: Path) -> tuple[Path, dict[str, str]]:
    tools = root / "tools"
    data = root / "data"
    tools.mkdir(parents=True)
    (data / "rerank").mkdir(parents=True)
    bodies = {
        "main.pyd4": b"dict",
        "collocation.bin": b"gram",
        "rerank/rerank-unified.safetensors": b"unified",
        "rerank/rerank-head.safetensors": b"head",
    }
    shas = {}
    for relative, body in bodies.items():
        (data / relative).write_bytes(body)
        shas[relative] = accuracy.sha(body)
    (tools / "fetch_dict.sh").write_text(
        f"fetch {shas['main.pyd4']} main.pyd4\n"
        f"fetch {shas['collocation.bin']} collocation.bin\n",
        encoding="utf-8",
    )
    (tools / "fetch_rerank.sh").write_text(
        "fetch 1111111111111111111111111111111111111111111111111111111111111111 rerank-8m.ort\n"
        f'fetch_from "$UNIFIED_URL" {shas["rerank/rerank-unified.safetensors"]} '
        "rerank-unified.safetensors\n"
        f'fetch_from "$UNIFIED_URL" {shas["rerank/rerank-head.safetensors"]} '
        "rerank-head.safetensors\n",
        encoding="utf-8",
    )
    return data, shas


def _product_result(
    shas: dict[str, str],
    *,
    cases: int = 100,
    top1: int = 90,
    top5: int = 95,
    oracle: int = 97,
    head_pruned: int = 0,
    physical_keys: int = 3000,
    committed_chars: int = 1000,
    failed_cases: int = 0,
) -> dict:
    if not top1 <= top5 <= oracle <= cases:
        raise ValueError("invalid product fixture")
    remaining = cases - top5 - head_pruned
    if remaining < 0:
        raise ValueError("invalid product fixture attribution")
    attribution = {name: 0 for name in accuracy.PRODUCT_ATTRIBUTIONS}
    attribution["hit_top5"] = top5
    attribution["head_pruned"] = head_pruned
    attribution["dict_pool_unreachable"] = remaining
    kspc = physical_keys / committed_chars if committed_chars else None
    assets = {
        role: {"path": f"/tmp/{relative}", "bytes": 1, "sha256": shas[relative]}
        for role, relative in accuracy.PRODUCT_ASSET_ROLES.items()
    }
    return {
        "mode": "product-path",
        "corpus": "fixture.tsv",
        "malformed": 0,
        "variables": {
            "corpus_cases": cases,
            "evaluated_cases": cases,
            "limit": None,
            "workers": 1,
        },
        "policy": {
            "driver": accuracy.PRODUCT_DRIVER,
            "apply": accuracy.PRODUCT_APPLY,
            "head_loaded": True,
            "expanded": False,
            "notes": "",
        },
        "assets": assets,
        "report": {
            "cases": cases,
            "quality": {
                "strict_top1": {"hits": top1, "total": cases, "pct": 100.0 * top1 / cases},
                "strict_top5": {"hits": top5, "total": cases, "pct": 100.0 * top5 / cases},
                "oracle_recall": {"hits": oracle, "total": cases, "pct": 100.0 * oracle / cases},
            },
            "attribution": attribution,
            "coverage": {
                "denominator": cases,
                "model_applied": cases,
                "protected_pinned": 0,
                "skipped_no_composition": 0,
                "note": "",
            },
            "kspc": {
                "physical_keys": physical_keys,
                "letters": physical_keys - 10,
                "pages": 0,
                "picks": 10,
                "correct_committed_chars": committed_chars,
                "expected_chars": committed_chars + 10 * failed_cases,
                "kspc": kspc,
                "completed_cases": cases - failed_cases,
                "failed_cases": failed_cases,
                "completed_only": {
                    "keys": physical_keys,
                    "correct_committed_chars": committed_chars,
                    "kspc": kspc,
                },
            },
            "decision": {"admitted_total": 10, "trie_nodes_total": 20, "pruned_total": 5},
        },
    }


def _product_metrics(shas: dict[str, str], **kwargs) -> dict:
    return accuracy.product_metrics(_product_result(shas, **kwargs), shas)


class ProductPathTests(unittest.TestCase):
    def setUp(self):
        self.tmp = TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.data, self.shas = _product_tree(self.root)
        self.corpus_sha = "f" * 64

    def test_assets_validate_four_production_files_and_ignore_retired_ort(self):
        with patch.object(accuracy, "ROOT", self.root):
            self.assertEqual(self.shas, accuracy.product_assets(self.data))
            (self.data / "rerank/rerank-head.safetensors").write_bytes(b"tampered")
            with self.assertRaisesRegex(ValueError, "checksum mismatch"):
                accuracy.product_assets(self.data)

    def test_assets_reject_missing_file_or_pin(self):
        with patch.object(accuracy, "ROOT", self.root):
            (self.data / "collocation.bin").unlink()
            with self.assertRaisesRegex(ValueError, "missing"):
                accuracy.product_assets(self.data)
            (self.data / "collocation.bin").write_bytes(b"gram")
            script = self.root / "tools/fetch_rerank.sh"
            lines = [
                line for line in script.read_text(encoding="utf-8").splitlines()
                if "rerank-head.safetensors" not in line
            ]
            script.write_text("\n".join(lines) + "\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "missing pin"):
                accuracy.product_assets(self.data)

    def test_zero_cases_is_a_hard_failure(self):
        result = _product_result(self.shas, cases=1, top1=1, top5=1, oracle=1)
        result["report"]["cases"] = 0
        with self.assertRaisesRegex(ValueError, "zero denominator"):
            accuracy.product_metrics(result, self.shas)

    def test_parse_full_result(self):
        metrics = _product_metrics(self.shas)
        self.assertEqual(100, metrics["cases"])
        self.assertEqual(
            (90, 95, 97),
            (
                metrics["strict_top1_hits"],
                metrics["strict_top5_hits"],
                metrics["oracle_recall_hits"],
            ),
        )
        self.assertEqual(0, metrics["attribution"]["head_pruned"])
        self.assertAlmostEqual(3.0, metrics["kspc"])
        self.assertEqual(self.shas, metrics["asset_sha256"])
        self.assertEqual(100, metrics["coverage"]["model_applied"])

    def test_rejects_inconsistent_json(self):
        def mutate(path: tuple[str, ...], value):
            def apply(result: dict) -> None:
                target = result
                for key in path[:-1]:
                    target = target[key]
                target[path[-1]] = value

            return apply

        mutations = [
            (("report", "cases"), 0, "zero denominator"),
            (("report", "quality", "strict_top5", "total"), 99, "total"),
            (("report", "attribution", "hit_top5"), 96, "sums to"),
            (("report", "kspc", "physical_keys"), 3001, "physical_keys"),
            (("report", "kspc", "kspc"), 9.9, "kspc"),
            (("report", "coverage", "model_applied"), 99, "coverage"),
            (("policy", "head_loaded"), False, "head_loaded"),
            (("policy", "driver"), "other", "production path"),
            (("policy", "expanded"), True, "expanded"),
            (("assets", "decision_head"), None, "decision_head"),
            (("assets", "lm", "sha256"), "0" * 64, "SHA-256"),
        ]
        for path, value, message in mutations:
            with self.subTest(path=path):
                result = copy.deepcopy(_product_result(self.shas))
                mutate(path, value)(result)
                with self.assertRaisesRegex(ValueError, message):
                    accuracy.product_metrics(result, self.shas)

    def test_no_committed_characters_has_no_kspc(self):
        metrics = _product_metrics(
            self.shas, committed_chars=0, physical_keys=10, failed_cases=100
        )
        self.assertIsNone(metrics["kspc"])

    def test_kspc_keeps_failed_cases_in_the_denominator(self):
        kwargs = dict(cases=10, top1=8, top5=9, oracle=9,
                      physical_keys=40, committed_chars=10, failed_cases=2)
        metrics = _product_metrics(self.shas, **kwargs)
        self.assertEqual(2, metrics["failed_cases"])
        self.assertEqual(8, metrics["completed_cases"])
        self.assertAlmostEqual(4.0, metrics["kspc"])
        result = _product_result(self.shas, **kwargs)
        result["report"]["kspc"]["completed_cases"] = 10
        with self.assertRaisesRegex(ValueError, "completed\\+failed"):
            accuracy.product_metrics(result, self.shas)

    def test_baseline_passes_and_blocks_regressions(self):
        good = _product_metrics(self.shas)
        baseline = accuracy.product_baseline_payload("nightly", self.corpus_sha, good)
        self.assertEqual([], accuracy.compare_product(good, baseline, self.corpus_sha, "nightly"))
        for label, changes in (
            ("Top-1 margin", dict(top1=89)),
            ("Top-5 margin", dict(top5=93)),
            ("head budget", dict(top5=94, head_pruned=1)),
        ):
            with self.subTest(label=label):
                metrics = _product_metrics(self.shas, **changes)
                self.assertEqual(
                    [], accuracy.compare_product(metrics, baseline, self.corpus_sha, "nightly")
                )
        regressions = [
            ("Top-1", dict(top1=88), "Top-1"),
            ("Top-5", dict(top5=92), "Top-5"),
            ("oracle", dict(top5=92, oracle=94), "oracle recall"),
            ("head_pruned", dict(top5=94, head_pruned=2), "head_pruned"),
            ("KSPC", dict(physical_keys=3021), "KSPC"),
        ]
        for label, changes, message in regressions:
            with self.subTest(label=label):
                metrics = _product_metrics(self.shas, **changes)
                errors = accuracy.compare_product(metrics, baseline, self.corpus_sha, "nightly")
                self.assertTrue(any(message in error for error in errors), errors)

    def test_baseline_identity_mismatches_fail(self):
        good = _product_metrics(self.shas)
        baseline = accuracy.product_baseline_payload("nightly", self.corpus_sha, good)
        errors = accuracy.compare_product(good, baseline, "0" * 64, "nightly")
        self.assertTrue(any("corpus SHA-256" in error for error in errors), errors)
        errors = accuracy.compare_product(good, baseline, self.corpus_sha, "release")
        self.assertTrue(any("baseline suite" in error for error in errors), errors)
        tampered = copy.deepcopy(baseline)
        tampered["assets"]["main.pyd4"] = "0" * 64
        errors = accuracy.compare_product(good, tampered, self.corpus_sha, "nightly")
        self.assertTrue(any("production asset" in error for error in errors), errors)
        short = copy.deepcopy(baseline)
        short["metrics"]["cases"] = 99
        errors = accuracy.compare_product(good, short, self.corpus_sha, "nightly")
        self.assertTrue(any("cases" in error for error in errors), errors)
        errors = accuracy.compare_product(good, {"schema": "other"}, self.corpus_sha, "nightly")
        self.assertTrue(any("schema" in error for error in errors), errors)

    def test_cli_modes(self):
        parser = accuracy.build_parser()
        self.assertTrue(parser.parse_args(["--product-path", "--bin", "x"]).product_path)
        self.assertEqual(
            "product-path", parser.parse_args(["--mode", "product-path", "--bin", "x"]).mode
        )
        self.assertEqual(
            "product-path", parser.parse_args(["product-path", "--bin", "x"]).suite
        )
        legacy_args = parser.parse_args(["nightly", "--bin", "x"])
        self.assertFalse(legacy_args.product_path)
        self.assertIsNone(legacy_args.mode)

    def _run_args(self, **overrides) -> argparse.Namespace:
        binary = self.root / "lueying-bench"
        binary.write_bytes(b"bench")
        corpus = self.root / "corpus.tsv"
        corpus.write_text(
            "".join("daily\tsource\tni\t你\t\n" for _ in range(100)), encoding="utf-8"
        )
        args = argparse.Namespace(
            bin=binary,
            data=self.data,
            corpus=corpus,
            report=None,
            baseline=None,
            save_baseline=None,
        )
        for key, value in overrides.items():
            setattr(args, key, value)
        return args

    def _run(self, result: dict, args: argparse.Namespace) -> tuple[int, str, list[list[str]]]:
        calls = []

        def fake_run(command, **_kwargs):
            calls.append(command)
            Path(command[command.index("--out") + 1]).write_text(
                json.dumps(result), encoding="utf-8"
            )
            return subprocess.CompletedProcess(command, 0)

        with patch.object(accuracy, "ROOT", self.root), patch.object(
            accuracy.subprocess, "run", side_effect=fake_run
        ):
            output = io.StringIO()
            with redirect_stdout(output):
                status = accuracy.run_product_path(args, "nightly")
        return status, output.getvalue(), calls

    def test_runner_saves_baseline_then_blocks_regression(self):
        args = self._run_args(save_baseline=self.root / "baseline.json")
        status, text, calls = self._run(_product_result(self.shas), args)
        self.assertEqual(0, status, text)
        self.assertIn("Result: PASS", text)
        self.assertIn("strict top-1", text)
        self.assertIn("head_pruned", text)
        self.assertTrue(args.save_baseline and args.save_baseline.is_file())
        command = calls[0]
        self.assertIn("product-path", command)
        self.assertIn("--rerank-dir", command)
        self.assertIn("--head-file", command)
        self.assertIn("--gram", command)
        self.assertNotIn("--only-shared", command)

        args.baseline = args.save_baseline
        args.save_baseline = None
        status, text, _ = self._run(
            _product_result(
                self.shas, top1=88, top5=92, oracle=94, head_pruned=2, physical_keys=3100
            ),
            args,
        )
        self.assertEqual(1, status, text)
        for expected in ("Top-1", "Top-5", "head_pruned", "KSPC", "Result: FAIL"):
            self.assertIn(expected, text)

    def test_runner_zero_cases_fails_without_dividing(self):
        args = self._run_args()
        result = _product_result(self.shas)
        result["report"]["cases"] = 0
        status, text, _ = self._run(result, args)
        self.assertEqual(1, status, text)
        self.assertIn("zero denominator", text)
        self.assertIn("Result: FAIL", text)

    def test_runner_generates_the_frozen_corpus_when_omitted(self):
        case = accuracy.Case("fixture", 0, "daily", "src", "ni", "你", "")
        cases = [(case, True)]
        manifest = accuracy.sha(accuracy.payload(cases).encode())
        self.assertEqual(
            "daily\tsrc\tni\t你\t\n", accuracy.product_corpus(cases)
        )
        args = self._run_args(corpus=None)
        with patch.object(accuracy, "choose", return_value=(cases, {})), patch.dict(
            accuracy.MANIFESTS, {"nightly": manifest}
        ):
            status, text, _ = self._run(
                _product_result(self.shas, cases=1, top1=1, top5=1, oracle=1), args
            )
        self.assertEqual(0, status, text)
        self.assertIn("frozen nightly accuracy suite", text)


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
