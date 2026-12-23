"""Run from the repository root with python3 -m unittest discover -s tools -p test_spec_v1_clean.py."""

import struct
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import spec_v1_clean as clean


class Contracts(unittest.TestCase):
    def test_rust_python_bucket_golden_vectors(self):
        import importlib.util
        from pathlib import Path
        path = Path(__file__).resolve().parents[2] / "redesign/gpu-kit/v1_contract.py"
        spec = importlib.util.spec_from_file_location("v1_contract", path)
        contract = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(contract)
        contract.check_bucket_golden_vectors()
        self.assertEqual(contract.POLICY["page_limit"], 128)

    def test_ordered_punctuation(self):
        build = clean.build
        punctuation = build.punctuation()
        before = build.token_digest(b"x")
        with patch.object(build, "punctuation", return_value=punctuation[::-1]):
            self.assertNotEqual(build.token_digest(b"x"), before)
        self.assertNotEqual(before, build.sha(b"x" + build.specials))

    def test_extension_relocates_unchanged_payloads(self):
        header = bytearray(112)
        struct.pack_into("<IQ", header, 12, 1, 147)
        data = bytes(header) + struct.pack("<IIQQII", 21, 1, 144, 3, 3, 1) + b"abc"
        new = clean.extend(data, {29: b"LYC1", 28: b"x"})
        self.assertEqual(dict(clean.sections(new)), {21: b"abc", 28: b"x", 29: b"LYC1"})
        self.assertEqual(struct.unpack_from("<Q", new, 16)[0], len(new))
        for i in range(3):
            self.assertEqual(struct.unpack_from("<Q", new, 120 + 32 * i)[0] % 8, 0)

    def test_restamp_neural_updates_calibration_id_only(self):
        orig_id = bytes(range(32))
        new_id = bytes(range(32, 64))
        probe = struct.pack("<IfiII", 1, 0.5, 4, struct.unpack("<I", struct.pack("<f", 2.0))[0], struct.unpack("<I", orig_id[:4])[0])
        model = b"LYN1" + bytes(92) + orig_id + b"WEIGHTS_AND_PROBES"
        table = struct.pack("<4sI32s4fI", b"LYC1", 1, new_id, *clean.LADDER, 0)
        extra = {28: probe, 29: b"old", 30: model, 31: b"vocab", 32: b"probes"}
        stamped = clean.restamp_neural(extra, table)
        self.assertEqual(stamped[28][:16], probe[:16])
        self.assertEqual(stamped[28][16:20], new_id[:4])
        self.assertEqual(stamped[30][:96], model[:96])
        self.assertEqual(stamped[30][96:128], new_id)
        self.assertEqual(stamped[30][128:], model[128:])
        self.assertEqual(stamped[29], table)

    def test_margin_ladder_selects_lowest_strict_tail(self):
        s = clean.LADDER_SHIFT
        # Group 832: the whole level-0 tail (450 hits, 1 miss) clears the
        # strict gate ((1+1)/454 -> 45 bp), so level 0 stores the full tail.
        counts = {832: [300, 0, 1], 832 | 9 << s: [150, 0, 0], 320: [5, 0, 5]}
        out = clean.ladder(counts)
        self.assertEqual(out, {320: [5, 0, 5], 832: [450, 0, 1]})
        # Ten misses at level 0 sink it; levels >= 1 hold 150 clean labels.
        counts = {832: [300, 0, 10], 832 | 1 << s: [50, 0, 0], 832 | 15 << s: [100, 0, 0]}
        out = clean.ladder(counts)
        self.assertEqual(out, {832 | 1 << s: [150, 0, 0]})
        # Too little evidence anywhere keeps the rejected level-0 tail.
        out = clean.ladder({2880: [60, 0, 0]})
        self.assertEqual(out, {2880: [60, 0, 0]})
        self.assertFalse(clean.strict_pass(60, 0))
        self.assertTrue(clean.strict_pass(97, 0))
        self.assertFalse(clean.strict_pass(96, 0))

    def test_phrase_asset_isolated_in_optional_section(self):
        with tempfile.NamedTemporaryFile() as f:
            f.write(struct.pack("<4sHBBIIii8x", b"PGR1", 1, 1, 0, 1, 0, 128, -9000) + bytes(12))
            f.flush()
            self.assertEqual(clean.phrase(Path(f.name))[32][:4], b"PGR1")

    def test_release_phrase_brain_structure_is_fail_closed(self):
        head = bytearray(32)
        head[:4] = b"PGR1"
        struct.pack_into("<HBBIIii", head, 4, 1, 8, 0, 2, 3, 128, -9000)
        nodes = struct.pack("<6I", 0, 2, 0, 2, 1, 0)
        edges = b"".join(struct.pack("<HHIi", ord(c), 0, 1, -100) for c in "乙甲甲")
        good = bytes(head) + nodes + edges
        self.assertTrue(clean.rel.phrase_brain(good))
        bad = [
            b"",
            good[:31],
            good[:-1],
            good + b"\0",
            b"PGR2" + good[4:],
            good[:4] + struct.pack("<H", 2) + good[6:],
            good[:6] + b"\0" + good[7:],
            good[:7] + b"\1" + good[8:],
            good[:8] + struct.pack("<I", 0) + good[12:],
            good[:24] + b"\1" + good[25:],
        ]
        for b in bad:
            self.assertFalse(clean.rel.phrase_brain(b), b[:32])

    def test_export_shards_complete_bit256_and_no_margin_leak(self):
        import importlib.util
        import random
        from pathlib import Path

        kit_dir = Path(__file__).resolve().parents[2] / "redesign/gpu-kit"
        if not (kit_dir / "export_shards.py").exists():
            self.skipTest("redesign/gpu-kit not present")
        spec = importlib.util.spec_from_file_location("export_shards", kit_dir / "export_shards.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        rt = mod.ReadingTable(
            str(Path(__file__).resolve().parents[1] / "crates/dict/data/readings.tsv"),
            str(kit_dir / "data/colloquial.tsv"),
        )
        lm = mod.LightweightLMStats()
        lm.observe("你好世界今天天气不错我们一起去公园散步")
        buf = mod.ShardBuffer()
        stats = {}
        import collections
        stats = collections.Counter()
        rng = random.Random(123)
        for _ in range(40):
            mod.emit_sample(buf, "今天", "天气不错", mod.CTX_TEXT, 7, rt, lm, rng, stats)
        self.assertGreater(buf.count, 0)
        complete_count = 0
        for i in range(buf.count):
            (bkt,) = struct.unpack_from("<I", buf.bucket_id, 4 * i)
            feats = struct.unpack_from("<16f", buf.stat_features, 64 * i)
            self.assertEqual(feats[8], 0.0)
            # Feature 13 is intentionally neutral.  Rust does not carry a
            # per-terminal polyphone ratio into the quality head, so training
            # must not learn from a value inference cannot reproduce.
            self.assertEqual(feats[13], 0.0)
            if (bkt & 4) == 0:
                complete_count += 1
                self.assertEqual(bkt & 256, 256)
        self.assertGreater(complete_count, 0)
