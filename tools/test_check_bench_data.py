import json
import tempfile
import unittest
from pathlib import Path

import check_bench_data


class DataCardTests(unittest.TestCase):
    def test_check_detects_changed_rows_and_update_repairs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "eval.tsv"
            corpus.write_text("# header\nni\t你\nhao\t好\n", encoding="utf-8")
            manifest = {
                "schema": "bench-data-v1",
                "corpora": [{"path": "eval.tsv"}],
                "private": {},
            }
            check_bench_data.update(manifest, root)
            self.assertEqual([], check_bench_data.check(manifest, root))
            corpus.write_text("ni\t你\n", encoding="utf-8")
            errors = check_bench_data.check(manifest, root)
            self.assertTrue(any("sha256" in error for error in errors), errors)
            self.assertTrue(any("bytes" in error for error in errors), errors)
            self.assertTrue(any("rows" in error for error in errors), errors)
            check_bench_data.update(manifest, root)
            self.assertEqual([], check_bench_data.check(manifest, root))

    def test_schema_mismatch_fails(self):
        self.assertEqual(["manifest schema is not bench-data-v1"],
                         check_bench_data.check({}, Path(".")))


if __name__ == "__main__":
    unittest.main()
