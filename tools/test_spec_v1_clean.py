"""Run from the repository root with python3 -m unittest discover -s tools -p test_spec_v1_clean.py."""

import struct
import unittest
from unittest.mock import patch

import spec_v1_clean as clean


class Contracts(unittest.TestCase):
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
