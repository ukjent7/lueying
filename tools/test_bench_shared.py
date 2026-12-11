import argparse
import io
import json
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

import bench_shared as shared


class MsimeImportTests(unittest.TestCase):
    def test_category_keeps_multi_hyphen_categories_and_rejects_opaque_ids(self):
        cases = {
            "clause-full-writing-42": "clause-full-writing",
            "word-initials-dialog-0": "word-initials-dialog",
            "w-00001": "w",
            "b42a9b67": "unknown",
            "b42a9b67-extra": "unknown",  # trailing segment is not a numeric index
            "": "unknown",
            "-3": "unknown",
            "daily-3": "daily",
        }
        for case_id, expected in cases.items():
            with self.subTest(case_id=case_id):
                self.assertEqual(expected, shared.msime_category(case_id))

    def test_import_msime_handles_hyphenated_ids_and_normalization(self):
        dump = [
            {"id": "clause-full-writing-7", "input": "qita", "gold": "其他",
             "candidates": [{"text": "其它"}, {"text": "其他"}]},
            {"id": "b42a9b67", "input": "ni", "gold": "你",
             "candidates": ["他", "你"]},
            {"id": "word-full-writing-0", "input": "ta", "gold": "他",
             "candidates": []},
        ]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "dump.jsonl"
            source.write_text("\n".join(map(json.dumps, dump)) + "\n", encoding="utf-8")
            out = root / "result.tsv"
            args = argparse.Namespace(dump=source, out=out, engine_version="msime")
            with redirect_stdout(io.StringIO()):
                self.assertEqual(0, shared.cmd_import_msime(args))
            meta, kind, rows = shared.read_result(out)
        self.assertEqual("items", kind)
        self.assertEqual("msime", meta["engine"])
        self.assertEqual(
            [("clause-full-writing", "qita", "其他", "0", "其它"),
             ("unknown", "ni", "你", "1", "他"),
             ("word-full-writing", "ta", "他", "-1", "")],
            [(row["category"], row["input"], row["expected"], row["rank"], row["top1"])
             for row in rows],
        )


if __name__ == "__main__":
    unittest.main()
