#!/usr/bin/env python3
"""读 main.pyd / main.pyd3 / main.pyd4：词 -> [(key, freq)]，另可模拟 unigram 路径分比较整词 vs 单字拼合。

PYD3 v2 与 PYD4 都从桶头、默认读音和例外尾音还原每个完整读音。
两者的差别在词频：PYD4 存 8 位对数量化档（单调，但会把相邻词频并成一档），
要精确词频只能用 PYD3 或同名 TSV，所以 `--check` 只认 PYD3。
"""
import math
import os
import struct
import sys
from collections import defaultdict

from legal_syllables import LEGAL_SYLLABLES
from pyd3 import HEAD3, MAGIC3, MAGIC3_V1

MAGIC = b"PYD2\x00\x00\x00\x01"
MAGIC4 = b"PYD4\x00\x00\x00\x01"
WORD_PENALTY = 2.2  # 与 build.py / 引擎同
SCALE = 1_000_000_000


def load(path):
    with open(path, "rb") as f:
        blob = f.read()
    if blob[:8] in (MAGIC3, MAGIC3_V1):
        return load3(blob)
    if blob[:8] == MAGIC4:
        return load4(blob)
    assert blob[:8] == MAGIC, blob[:8]
    n, dlen = struct.unpack_from("<II", blob, 8)
    recs = blob[16 : 16 + n * 14]
    data = blob[16 + n * 14 : 16 + n * 14 + dlen]
    entries = []  # (key, word, freq)
    for i in range(n):
        wo, ko, freq, wl, kl = struct.unpack_from("<IIIBB", recs, i * 14)
        word = data[wo : wo + wl].decode()
        key = data[ko : ko + kl].decode()
        entries.append((key, word, freq))
    return entries


def load3(blob):
    _words, _records, _buckets, entries = parse3(blob)
    return entries


def load4(blob):
    """返回 [(键, 词形, 词频档)]。词频档是 0~255 的对数量化值，只保证单调。"""
    experiments = os.path.join(os.path.dirname(os.path.abspath(__file__)), "experiments")
    if experiments not in sys.path:
        sys.path.insert(0, experiments)
    from pyd4_encode import Reader

    reader = Reader(blob)
    entries = []
    for i in range(reader.nbucket):
        for k in range(reader.sizes[i]):
            word = reader.word(i, k)
            code = reader.freq[reader.start[i] + k]
            # 同桶多读音在 PYD4 里是记录的例外尾音，一个记录可以还原出多个键。
            for key in reader.keys(i, k):
                entries.append((key, word, code))
    return entries


def _cstring(pool, offset):
    return pool[offset:pool.index(b"\x00", offset)].decode("utf-8")


def parse3(blob):
    """返回 (词形数, 记录数, 桶列表, [(键, 词, 词频)])。

    旧 v1 没有完整读音，仍返回桶首音节供人工查看。
    """
    magic = blob[:8]
    if magic not in (MAGIC3, MAGIC3_V1):
        raise ValueError("不是 PYD3")
    modern = magic == MAGIC3
    head = HEAD3 if modern else 36
    n, _total, records, word_len, bucket_count, key_len = struct.unpack_from("<IQIIII", blob, 8)
    tail_count, tail_len, default_len = struct.unpack_from("<III", blob, 36) if modern else (0, 0, 0)
    word_at = head + records * 8
    bucket_at = word_at + word_len
    key_at = bucket_at + bucket_count * 8
    bits_at = key_at + key_len
    offsets_at = bits_at + ((records + 7) // 8 if modern else 0)
    tails_at = offsets_at + tail_count * 4
    defaults_at = tails_at + tail_len
    if defaults_at + default_len != len(blob):
        raise ValueError("PYD3 各段长度与文件长度不符")
    pool = blob[word_at:bucket_at]
    keys = blob[key_at:bits_at]
    tails = blob[tails_at:defaults_at]
    default = {}
    pos = defaults_at
    while pos < len(blob):
        ch, = struct.unpack_from("<I", blob, pos)
        pos += 4
        end = blob.index(b"\x00", pos)
        if chr(ch) in default:
            raise ValueError("默认读音表包含重复字")
        default[chr(ch)] = blob[pos:end].decode("utf-8")
        pos = end + 1

    entries = []
    buckets = []
    exception = 0
    previous_end = 0
    previous_name = b""
    for i in range(bucket_count):
        key_off, start = struct.unpack_from("<II", blob, bucket_at + i * 8)
        end = struct.unpack_from("<I", blob, bucket_at + (i + 1) * 8 + 4)[0] if i + 1 < bucket_count else records
        if start != previous_end or not start < end <= records:
            raise ValueError(f"桶 {i} 的记录区间无效")
        previous_end = end
        name = keys[key_off:keys.index(b"\x00", key_off)]
        if modern and name <= previous_name:
            raise ValueError(f"桶 {i} 无序或重复")
        previous_name = name
        buckets.append((name, start, end))
        length = name[0]
        prefix = name[1:].decode("utf-8").split("\x01")
        if len(prefix) != min(length, 2) or not all(prefix) or (
            modern and not all(syllable in LEGAL_SYLLABLES for syllable in prefix)
        ):
            raise ValueError(f"桶 {i} 的读音无效")
        previous_rank = None
        for j in range(start, end):
            off, freq = struct.unpack_from("<II", blob, head + j * 8)
            word = _cstring(pool, off)
            rank = (-freq, word)
            if modern and previous_rank is not None and previous_rank >= rank:
                raise ValueError(f"桶 {i} 的记录无序或重复")
            previous_rank = rank
            if len(word) != length:
                raise ValueError(f"桶 {i} 的词长与词形不符")
            if modern and blob[bits_at + j // 8] & (1 << (j % 8)):
                if length <= 2 or exception >= tail_count:
                    raise ValueError(f"记录 {j} 的例外尾音无效")
                tail_off, = struct.unpack_from("<I", blob, offsets_at + exception * 4)
                exception += 1
                variants = [tail.split("'") for tail in _cstring(tails, tail_off).split(";")]
            elif modern:
                variants = [[default.get(ch, "") for ch in word[2:]]]
            else:
                variants = [[]]
            for tail in variants:
                if modern and (
                    len(tail) != max(length - 2, 0)
                    or not all(syllable in LEGAL_SYLLABLES for syllable in tail)
                ):
                    raise ValueError(f"记录 {j} 的尾音不完整")
                entries.append(("'".join(prefix + tail), word, freq))
    if previous_end != records or exception != tail_count:
        raise ValueError("PYD3 的桶或例外计数不符")
    return n, records, buckets, entries


def check(path):
    """对照同名 TSV，核验 PYD3 v2 全部读音和现行词形级词频。"""
    tsv = os.path.splitext(path)[0] + ".tsv"
    if not os.path.exists(tsv):
        print(f"缺少 {tsv}，无法核对")
        return 1
    expected = set()
    best = defaultdict(int)
    want_total = 0
    with open(tsv, encoding="utf-8") as f:
        for line in f:
            word, freq, key = line.rstrip("\n").split("\t")
            freq = int(freq)
            expected.add((key, word))
            best[word] = max(best[word], freq)
            want_total += max(freq, 1)
    try:
        with open(path, "rb") as f:
            blob = f.read()
        if blob[:8] != MAGIC3:
            raise ValueError("完整读音核对需要 PYD3 v2（PYD4 只存词频档）")
        n, records, buckets, entries = parse3(blob)
        total, = struct.unpack_from("<Q", blob, 12)
    except (ValueError, IndexError, struct.error) as err:
        print(f"{os.path.basename(path)}: {err}")
        return 1

    seen = set()
    bad_freq = duplicates = extra = 0
    for key, word, freq in entries:
        pair = (key, word)
        duplicates += pair in seen
        seen.add(pair)
        extra += pair not in expected
        if word in best:
            bad_freq += freq != min(best[word], 0xFFFFFFFF)
    missing = expected - seen
    print(
        f"{os.path.basename(path)}: 词形 {n} 记录 {records} 桶 {len(buckets)} "
        f"| 完整读音 {len(seen)} 词频总和 {total:,}（TSV {want_total:,}）"
        f"| 词频不符 {bad_freq} 读音多出 {extra} 重复 {duplicates} 缺失 {len(missing)}"
    )
    for key, word in sorted(missing)[:10]:
        print(f"  缺失 {word} {key}")
    return int(bool(bad_freq or missing or extra or duplicates or total != want_total or n != len(best)))


def main():
    path = sys.argv[1]
    if "--check" in sys.argv:
        raise SystemExit(check(path))
    entries = load(path)
    by_key = defaultdict(list)
    by_word = defaultdict(list)
    for key, word, freq in entries:
        by_key[key].append((word, freq))
        by_word[word].append((key, freq))

    print(f"entries={len(entries)} words={len(by_word)}")
    if len(sys.argv) > 2:
        for w in sys.argv[2:]:
            for key, freq in by_word.get(w, []):
                print(f"  word {w}\t{key}\tfreq={freq}\tp={freq/SCALE:.3e}")
            if w not in by_word:
                print(f"  word {w}\tNOT IN DICT")
        return

    # 交互模式省略；默认 dump 指定键
    for key in ("sha'bi", "sha", "bi"):
        top = sorted(by_key.get(key, []), key=lambda x: -x[1])[:10]
        print(f"key {key}: {top}")


if __name__ == "__main__":
    main()
