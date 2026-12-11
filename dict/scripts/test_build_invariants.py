import io
import pickle
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

import build


def packed(count: int, df: int) -> int:
    return (count << 32) | df


class ReadingPrecedenceTests(unittest.TestCase):
    def test_whole_word_reading_wins_over_per_character_fallback(self):
        primary = {"重": "zhong", "点": "dian", "人": "ren"}
        self.assertEqual([("chong'dian", 1.0)],
                         build.read_keys("重点", {"重点": {"chong'dian"}}, primary))

    def test_fallback_uses_the_longest_known_piece_and_prefers_primary_readings(self):
        primary = {"重": "zhong", "点": "dian", "人": "ren", "银": "yin", "行": "xing",
                   "家": "jia"}
        phrases = {"重点": {"chong'dian", "zhong'dian"}, "银行": {"yin'hang"}}
        self.assertEqual([("zhong'dian'ren", 1.0)], build.read_keys("重点人", phrases, primary))
        self.assertEqual([("yin'hang'jia", 1.0)], build.read_keys("银行家", phrases, primary))

    def test_no_reading_returns_empty_instead_of_inventing_one(self):
        self.assertEqual([], build.read_keys("甲乙", {}, {"甲": "jia"}))


class StatsReadingTests(unittest.TestCase):
    def test_whole_word_table_is_read_and_boundary_tables_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stats.pkl"
            path.write_bytes(pickle.dumps({
                "grams": [{"甲": packed(1, 1), "乙词": packed(1, 1),
                           "丙词": packed(3, 2)},
                          {"丙词": packed(1000, 1000)},
                          {"界面": packed(1000, 1000)}],
                "tokens": 10_000, "chars": 1, "docs": 1,
            }, protocol=pickle.HIGHEST_PROTOCOL))
            with redirect_stdout(io.StringIO()):
                table, tokens = build.load_stats(str(path))
        self.assertEqual(10_000, tokens)
        self.assertEqual({"甲": (1, 1), "丙词": (3, 2)}, table)

    def test_boundary_reading_sums_only_known_words_across_three_tables(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stats.pkl"
            path.write_bytes(pickle.dumps({
                "grams": [{"都会": packed(2, 2), "陌生": packed(1000, 1000)},
                          {"都会": packed(3, 1)},
                          {"都会": packed(4, 2)}],
                "tokens": 10_000, "chars": 1, "docs": 1,
            }, protocol=pickle.HIGHEST_PROTOCOL))
            found = build.load_boundary(str(path), {"都会"}, min_count=5)
        self.assertEqual({"都会": (9, 5)}, found)
        self.assertNotIn("陌生", found)

    def test_boundary_min_count_filters_the_sum_not_each_table(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stats.pkl"
            path.write_bytes(pickle.dumps({
                "grams": [{"都会": packed(2, 1)}, {"都会": packed(2, 1)},
                          {"都会": packed(2, 1)}],
                "tokens": 10_000, "chars": 1, "docs": 1,
            }, protocol=pickle.HIGHEST_PROTOCOL))
            self.assertEqual({"都会": (6, 3)}, build.load_boundary(str(path), {"都会"}, min_count=6))
            self.assertEqual({}, build.load_boundary(str(path), {"都会"}, min_count=7))


class BlocklistTests(unittest.TestCase):
    def test_blocklist_is_literal_and_comments_are_ignored(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "blocked.txt"
            path.write_text("# comment\n坏.词 骗子\n", encoding="utf-8")
            spam = build.load_blocklist(str(path))
        self.assertTrue(spam.search("坏.词"))
        self.assertFalse(spam.search("坏x词"))

    def test_empty_blocklist_blocks_nothing(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "blocked.txt"
            path.write_text("# only a comment\n\n", encoding="utf-8")
            spam = build.load_blocklist(str(path))
        self.assertFalse(spam.search("任何词"))

    def test_known_blocked_words_are_capped_and_unknown_ones_are_dropped(self):
        candidates = {"坏词": [], "骗子": [], "好词": []}
        common = {"坏词", "好词"}
        p = {"坏词": 0.01, "好词": 0.01}
        import re
        spam = re.compile("坏词|骗子")
        blocked = build.apply_blocklist(candidates, common, p, spam)
        self.assertEqual(["坏词", "骗子"], blocked)
        self.assertEqual(build.SPAM_CAP, p["坏词"])
        self.assertEqual(0.01, p["好词"])
        self.assertEqual({"坏词", "好词"}, set(candidates))

    def test_cap_never_raises_a_lower_frequency(self):
        candidates = {"坏词": []}
        p = {"坏词": 1e-9}
        import re
        build.apply_blocklist(candidates, {"坏词"}, p, re.compile("坏词"))
        self.assertEqual(1e-9, p["坏词"])


class SupportInvariantTests(unittest.TestCase):
    def test_web_sources_need_site_diversity_or_bounded_spike(self):
        self.assertTrue(build.Lexicon._support(df=8, count=100, web_source=True,
                                               web_df=8, min_df=2))
        self.assertTrue(build.Lexicon._support(df=2, count=16, web_source=True,
                                               web_df=8, min_df=2))
        self.assertFalse(build.Lexicon._support(df=2, count=17, web_source=True,
                                                web_df=8, min_df=2))
        self.assertTrue(build.Lexicon._support(df=1, count=100, web_source=False,
                                               web_df=8, min_df=1))


class LexiconSpikeTests(unittest.TestCase):
    def make_stats(self, directory: Path, name: str, count: int) -> Path:
        path = directory / name
        path.write_bytes(pickle.dumps({
            "grams": [{"词": packed(count, 10)}, {}, {}],
            "tokens": 1000, "chars": 1000, "docs": 1,
        }, protocol=pickle.HIGHEST_PROTOCOL))
        return path

    def test_cap_and_raw_schemes_use_the_non_spiky_reference(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            reference = self.make_stats(root, "ref.pkl", 100)
            spiky = self.make_stats(root, "fineweb2.pkl", 1000)
            with redirect_stdout(io.StringIO()):
                capped = build.Lexicon([reference, spiky], [0.5, 0.5], 1, 1,
                                      spike_scheme="cap", excess=0.3)
                raw = build.Lexicon([reference, spiky], [0.5, 0.5], 1, 1,
                                    spike_scheme="raw", excess=0.3)
        self.assertAlmostEqual(0.30, capped.p["词"])
        self.assertAlmostEqual(0.55, raw.p["词"])

    def test_soft_scheme_keeps_part_of_the_excess(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            reference = self.make_stats(root, "ref.pkl", 100)
            spiky = self.make_stats(root, "fineweb2.pkl", 1000)
            with redirect_stdout(io.StringIO()):
                soft = build.Lexicon([reference, spiky], [0.5, 0.5], 1, 1,
                                     spike_scheme="soft", excess=0.3)
        self.assertAlmostEqual(0.375, soft.p["词"])


if __name__ == "__main__":
    unittest.main()
