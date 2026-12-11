#!/usr/bin/env python3
"""Add traceable English word-frequency priors to ``crates/core/data/en.tsv``.

The table has three tab-separated columns::

    key<TAB>display<TAB>zipf_x100

``zipf_x100`` is ``round(zipf_frequency(key, "en") * 100)`` stored as an integer,
so ``good`` -> 612, ``google`` -> 486, ``goose`` -> 384.  The value is the Zipf
frequency (base-10 log of occurrences per billion words) proposed by
Brysbaert & New (2009) for SUBTLEX and computed by ``wordfreq``.  ``wordfreq``
already stores its lists in 0.01-Zipf bins, so multiplying by 100 loses no
precision.  Words that ``wordfreq`` does not know (many product names, typos,
and invented strings) get 0, which the Rust side treats as "no corpus prior".

Data source and provenance
--------------------------
* Package: ``wordfreq`` 3.1.1 (released 2023-11-21), by Robyn Speer / Luminoso.
  https://github.com/rspeer/wordfreq/  ``pip install wordfreq==3.1.1``
* English list: the default ``wordlist="best"``, which resolves to ``large_en``
  (words occurring at least once per 100 million tokens).
* Corpora compiled by the Exquisite Corpus project and documented in the
  wordfreq README: Wikipedia (2020 dump), Reddit (through 2019), Twitter
  (2020 sample), OSCAR/ParaCrawl web text (2021 build), OpenSubtitles 2018,
  NewsCrawl 2014, Google Books Ngrams 2019, and the SUBTLEX word lists.
  wordfreq combines them with an outlier-trimmed mean ("figure-skating"
  method: drop the highest and lowest source per word, average the rest).
* License: wordfreq code is Apache-2.0; its bundled frequency data is
  CC-BY-SA 4.0.  This table only stores derived integer priors.
* Scope: the values describe general written English up to roughly 2020, not
  this project's users.  Personal evidence is learned at runtime and is not
  baked into the table.

Usage
-----
Create a throwaway environment (the repo venv does not need wordfreq)::

    python3 -m venv /tmp/wfvenv
    /tmp/wfvenv/bin/pip install wordfreq==3.1.1
    /tmp/wfvenv/bin/python tools/enrich_en_freq.py \
        crates/core/data/en.tsv

The script rewrites the file in place, keeps the existing row count and the
strict ``key`` ordering, and fails instead of guessing if the input is not a
clean 2- or 3-column table.  ``--check`` recomputes the values without writing
(exit status 1 on drift), and ``--stats`` only prints coverage.
"""

from __future__ import annotations

import argparse
import importlib.metadata
import itertools
import math
import os
import sys

EXPECTED_VERSION = "3.1.1"
MAX_ZIPF_X100 = 65_535


def zipf_to_x100(value: float) -> int:
    """Round half up, matching the u16 table representation."""
    return min(MAX_ZIPF_X100, max(0, math.floor(value * 100 + 0.5)))


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "path",
        nargs="?",
        default="crates/core/data/en.tsv",
        help="en.tsv to enrich (default: crates/core/data/en.tsv)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify the third column instead of rewriting the file",
    )
    parser.add_argument(
        "--stats",
        action="store_true",
        help="print coverage only, leaving the file untouched",
    )
    parser.add_argument(
        "--allow-version",
        action="store_true",
        help=f"proceed even if wordfreq is not {EXPECTED_VERSION}",
    )
    args = parser.parse_args(argv)

    try:
        from wordfreq import zipf_frequency
    except ImportError:
        print(
            "wordfreq is not installed; see this file's docstring for the "
            "throwaway-venv recipe",
            file=sys.stderr,
        )
        return 2

    version = importlib.metadata.version("wordfreq")
    if version != EXPECTED_VERSION and not args.allow_version:
        print(
            f"wordfreq {version} found, but this table was generated with "
            f"{EXPECTED_VERSION}; pass --allow-version to override",
            file=sys.stderr,
        )
        return 2

    with open(args.path, "r", encoding="utf-8") as handle:
        raw_lines = handle.read().splitlines()

    rows: list[tuple[str, str, int]] = []
    existed = 0
    for number, line in enumerate(raw_lines, 1):
        fields = line.split("\t")
        if len(fields) not in (2, 3) or not fields[0] or not fields[1]:
            print(
                f"{args.path}:{number}: expected 2 or 3 non-empty fields",
                file=sys.stderr,
            )
            return 1
        key, display = fields[0], fields[1]
        previous = None
        if len(fields) == 3:
            try:
                previous = int(fields[2])
            except ValueError:
                print(
                    f"{args.path}:{number}: zipf_x100 is not an integer",
                    file=sys.stderr,
                )
                return 1
            existed += 1
        rows.append((key, display, previous if previous is not None else -1))

    if len({key for key, _, _ in rows}) != len(rows):
        print(f"{args.path}: duplicate keys", file=sys.stderr)
        return 1
    before = sum(1 for a, b in itertools.pairwise(rows) if a[0] > b[0])
    if before:
        print(f"{args.path}: keys are not sorted ({before} descents)", file=sys.stderr)
        return 1

    enriched: list[tuple[str, str, int]] = []
    changed = 0
    missing = 0
    for key, display, previous in rows:
        value = zipf_to_x100(zipf_frequency(key, "en"))
        enriched.append((key, display, value))
        if previous == -1:
            missing += 1
        elif previous != value:
            changed += 1

    nonzero = sum(1 for _, _, value in enriched if value)
    zeros = len(enriched) - nonzero
    print(
        f"wordfreq {version}: {len(enriched)} rows, {nonzero} with a prior "
        f"({nonzero / len(enriched):.1%}), {zeros} at 0"
    )
    for key in ("good", "google", "goose", "nuevo", "github", "docker"):
        match = next((value for k, _, value in enriched if k == key), None)
        if match is not None:
            print(f"  {key:10s} {match:4d}  ({match / 100:.2f})")

    if args.stats:
        return 0
    if args.check:
        if changed or missing:
            print(
                f"{args.path}: {changed} rows drifted, "
                f"{missing} rows lack a third column",
                file=sys.stderr,
            )
            return 1
        print(f"{args.path}: up to date")
        return 0

    output = "".join(f"{key}\t{display}\t{value}\n" for key, display, value in enriched)
    temp = f"{args.path}.tmp"
    with open(temp, "w", encoding="utf-8", newline="\n") as handle:
        handle.write(output)
    os.replace(temp, args.path)
    print(
        f"wrote {args.path} (was {existed} rows with a third column, {changed} changed)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
