import itertools
import random
import unittest

from pykey import to_key


def oracle(spelling, keyed):
    """Brute-force definition of to_key for a spelling without apostrophes."""
    if spelling in keyed:
        return spelling
    matches = [key for key in keyed if key.replace("'", "") == spelling]
    return matches[0] if len(matches) == 1 else None


class ToKeyPropertyTests(unittest.TestCase):
    def test_unique_key_does_not_require_keyed_suffixes(self):
        self.assertEqual("ni'hao", to_key("nihao", {"ni'hao"}))
        self.assertEqual("ni'hao", to_key("NI HAO", {"ni'hao"}))
        self.assertEqual("ni'hao'ma", to_key("nihaoma", {"ni'hao'ma"}))
        self.assertIsNone(to_key("nihao", set()))

    def test_apostrophe_spelling_only_accepts_a_real_key(self):
        self.assertEqual("ni'hao", to_key("ni'hao", {"ni'hao"}))
        self.assertIsNone(to_key("ni'hao", {"nihao"}))

    def test_against_brute_force_on_generated_dictionaries(self):
        rng = random.Random(20261208)
        syllables = ("a", "ai", "an", "ba", "hao", "ni", "shi", "zhong")
        for _ in range(400):
            keyed = set()
            for _ in range(rng.randint(0, 12)):
                parts = [rng.choice(syllables) for _ in range(rng.randint(1, 4))]
                keyed.add("'".join(parts))
            spellings = {key.replace("'", "") for key in keyed}
            for _ in range(6):
                spellings.add("".join(rng.choice(syllables) for _ in range(rng.randint(1, 5))))
            for spelling in spellings:
                with self.subTest(keyed=keyed, spelling=spelling):
                    self.assertEqual(oracle(spelling, keyed), to_key(spelling, keyed))

    def test_every_key_round_trips_through_its_flattened_spelling(self):
        keys = {
            "'".join(parts)
            for length in (1, 2, 3)
            for parts in itertools.product(("a", "ba", "shan"), repeat=length)
        }
        for key in keys:
            with self.subTest(key=key):
                self.assertEqual(key, to_key(key.replace("'", ""), keys))
                self.assertEqual(key, to_key(key, keys))


if __name__ == "__main__":
    unittest.main()
