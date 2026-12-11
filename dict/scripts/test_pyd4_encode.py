import math
import random
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "experiments"))

import pyd4_encode


def layout(rows, length, prefix=("a", "b")):
    return {
        "count": len(rows),
        "total": sum(freq for _, freq, _ in rows),
        "records": len(rows),
        "default": {},
        "buckets": [{"length": length, "prefix": list(prefix), "rows": rows}],
    }


class QuantizerTests(unittest.TestCase):
    def test_half_steps_round_to_even(self):
        # steps=4 makes the half steps exact binary fractions, so this tests the
        # rounding rule rather than libm noise: 1.5 -> 2, 2.5 -> 2, 3.5 -> 4, 4.5 -> 4.
        for ratio, expected in ((0.375, 2), (0.625, 2), (0.875, 4), (1.0, 4)):
            with self.subTest(ratio=ratio):
                self.assertEqual(expected, pyd4_encode.quantize_ratio(ratio, 4))

    def test_quantize_matches_python_round_reference(self):
        rng = random.Random(20261208)
        for _ in range(500):
            freq_max = rng.randint(2, 1_000_000)
            freq = rng.randint(1, freq_max)
            want = 0 if freq <= 1 else min(
                255, max(0, round(math.log2(freq) / math.log2(freq_max) * 255)))
            with self.subTest(freq=freq, freq_max=freq_max):
                self.assertEqual(want, pyd4_encode.quantize(freq, freq_max))

    def test_frequency_at_or_below_one_is_code_zero(self):
        for freq in (-1, 0, 1):
            self.assertEqual(0, pyd4_encode.quantize(freq, 1000))


class BoundsTests(unittest.TestCase):
    def test_wide_pool_offset_overflow_is_rejected(self):
        # Every word is two 4-byte characters, so the pool crosses 65535 bytes
        # long before the row count exceeds u16. The encoder must not mask the
        # offset into the two slot bytes.
        rows = []
        for index in range(8000):
            word = chr(0x20000 + index * 2) + chr(0x20001 + index * 2)
            rows.append((word, 10, [None]))
        with self.assertRaisesRegex(ValueError, "宽字词池偏移.*u16"):
            pyd4_encode.build(layout(rows, 2))

    def test_u16_bucket_row_count_overflow_is_rejected(self):
        rows = [(chr(0x4E00 + index), 10, [None]) for index in range(1 << 16)]
        with self.assertRaisesRegex(ValueError, "记录数.*u16"):
            pyd4_encode.build(layout(rows, 1, prefix=("a",)))


if __name__ == "__main__":
    unittest.main()
