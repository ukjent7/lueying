"""Size and round-trip probe for MARISA word IDs and bit-packed PYD3 records.

Requires numpy and marisa-trie. The resulting file is a research artifact.
"""

import argparse
from pathlib import Path
import struct
import sys
from time import perf_counter

import marisa_trie
import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from pyd3 import HEAD3, MAGIC3, REC3


def probe(source_path: Path, output_path: Path) -> None:
    started = perf_counter()
    source = source_path.read_bytes()
    if source[:8] != MAGIC3:
        raise ValueError("expected PYD3 v2")
    words_count, _, records_count, words_bytes = struct.unpack_from("<IQII", source, 8)
    if not records_count:
        raise ValueError("expected at least one record")

    records = np.frombuffer(source, dtype="<u4", count=records_count * 2, offset=HEAD3)
    records = records.reshape(records_count, 2)
    words_start = HEAD3 + records_count * REC3
    words_end = words_start + words_bytes
    pool = source[words_start:words_end]
    offsets, record_to_offset = np.unique(records[:, 0], return_inverse=True)
    words = [pool[offset:pool.index(b"\0", offset)].decode("utf-8") for offset in offsets]
    trie = marisa_trie.Trie(words)
    if len(trie) != words_count:
        raise ValueError("word count does not match header")
    ids = np.fromiter((trie.key_id(word) for word in words), dtype=np.uint32, count=len(words))
    frequencies, record_to_freq = np.unique(records[:, 1], return_inverse=True)

    word_bits = (words_count - 1).bit_length()
    freq_bits = (len(frequencies) - 1).bit_length()
    width = word_bits + freq_bits
    ids_per_record = ids[record_to_offset]
    packed = ids_per_record.astype(np.uint64) | (record_to_freq.astype(np.uint64) << word_bits)
    shifts = np.arange(width, dtype=np.uint64)
    bits = (packed[:, None] >> shifts) & 1
    packed_bytes = np.packbits(bits.astype(np.uint8), bitorder="little").tobytes()
    trie_bytes = trie.tobytes()

    header = struct.pack(
        "<8s6I", b"LXD-PROT", records_count, word_bits, freq_bits, len(trie_bytes),
        len(frequencies), len(packed_bytes),
    )
    output_path.write_bytes(
        header + source[:HEAD3] + trie_bytes + frequencies.astype("<u4").tobytes()
        + packed_bytes + source[words_end:]
    )
    elapsed = perf_counter() - started

    unpacked = np.unpackbits(
        np.frombuffer(packed_bytes, dtype=np.uint8),
        count=records_count * width,
        bitorder="little",
    )
    decoded = (unpacked.reshape(records_count, width) * (1 << shifts)).sum(axis=1, dtype=np.uint64)
    if not np.array_equal(frequencies[decoded >> word_bits], records[:, 1]):
        raise ValueError("frequency round-trip mismatch")
    if not np.array_equal(decoded & ((1 << word_bits) - 1), ids_per_record):
        raise ValueError("word ID round-trip mismatch")
    restored = marisa_trie.Trie().frombytes(trie_bytes)
    if any(restored.restore_key(int(index)) != word for word, index in zip(words, ids)):
        raise ValueError("word round-trip mismatch")

    print(f"{source_path.name}: {len(source):,} → {output_path.stat().st_size:,} bytes, "
          f"{records_count:,} records checked, encode {elapsed:.2f}s")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dictionary", type=Path)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    if args.dictionary.resolve() == args.out.resolve():
        parser.error("--out must differ from the input dictionary")
    probe(args.dictionary, args.out)


if __name__ == "__main__":
    main()
