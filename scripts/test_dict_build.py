from collections import Counter
from contextlib import redirect_stdout
import io
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from dump_pyd import check, load
from pyd3 import pack_pyd3
from scan2 import Segmenter, split_with


class PackTests(unittest.TestCase):
    def test_tail_merge_preserves_polyphonic_keys_and_checks_corruption(self):
        entries = [
            ("乙行", "yi'xing", 30),
            ("甲乙行", "jia'yi'hang", 10),
            ("甲乙行", "jia'yi'xing", 20),
            ("重庆市", "chong'qing'shi", 40),
            ("重庆市", "zhong'qing'shi", 5),
        ]
        with TemporaryDirectory() as directory:
            path = Path(directory) / "test.pyd3"
            pack_pyd3(entries, path)
            with path.with_suffix(".tsv").open("w", encoding="utf-8") as stream:
                for word, key, freq in entries:
                    stream.write(f"{word}\t{freq}\t{key}\n")
            blob = path.read_bytes()
            self.assertEqual(blob.count("乙行\0".encode()), 1)
            self.assertEqual(set(load(path)), {
                ("yi'xing", "乙行", 30),
                ("jia'yi'hang", "甲乙行", 20),
                ("jia'yi'xing", "甲乙行", 20),
                ("chong'qing'shi", "重庆市", 40),
                ("zhong'qing'shi", "重庆市", 40),
            })
            with redirect_stdout(io.StringIO()):
                self.assertEqual(check(path), 0)
                path.write_bytes(blob.replace(b"hang;xing\0", b"hang;ping\0", 1))
                self.assertEqual(check(path), 1)


class SegmentationTests(unittest.TestCase):
    def test_equal_scores_keep_the_earliest_start(self):
        segmenter = Segmenter({"甲乙", "乙丙"})
        segmenter.set_counts(Counter(), Counter())
        self.assertEqual(split_with(segmenter, "甲乙丙"), ["甲", "乙丙"])
        words, chars = Counter(), Counter()
        segmenter.cut("甲乙丙", words, chars)
        self.assertEqual(words, {"乙丙": 1})
        self.assertEqual(chars, {"甲": 1})


if __name__ == "__main__":
    unittest.main()
