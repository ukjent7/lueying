#!/usr/bin/env python3
"""PYD4 布局试验：把「已经被测过没用」的字节拿掉。

三处改动，各自独立、可单独验证：

  1. 词频 u32 → u8 对数分档。桶内顺序本来就等于词频序，词频只用于跨桶归并；
     8 位分档实测 top1 只差 0.008pp（25,119 条金标里 2 条），6 位仍在噪声内。
  2. 桶索引 → 音节号位图。桶名是 (词长, 首音节, 次音节)；407 个音节 × 8 种词长
     的位图 = 165,649 字节，替代 161,416 条 UTF-8 桶键 + 8 字节桶表（2.79 MB）。
  3. 词池 → 每字 2 字节，且不再存偏移。桶名已给出词长，桶内词长一致；词按桶顺序
     连续排，偏移 = 桶基址 + 桶内序号 × 词长 × 2，全部可推算。字符表直接复用默认
     读音表：它正好按码点排好，也正好就是词表用到的 8,105 个字（实测缺失 0）。

用法：
  python3 scripts/experiments/pyd4_layout.py /path/main.pyd3 --out /tmp/main.pyd4
"""

from __future__ import annotations

import argparse
import math
import os
import struct
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))

MAGIC4 = b"PYD4\x00\x00\x00\x01"
HEAD4 = 64
PYD3_HEAD = 48
FREQ_BITS = 8


def read_layout(blob: bytes) -> dict:
    """把 PYD3 v2 拆成构建 PYD4 的中间量，逐记录保留桶内顺序。"""
    count, total, records, word_len, bucket_count, key_len, tail_count, tail_len, default_len = \
        struct.unpack_from("<IQ7I", blob, 8)
    recs_at = PYD3_HEAD
    words_at = recs_at + records * 8
    buckets_at = words_at + word_len
    keys_at = buckets_at + bucket_count * 8
    bits_at = keys_at + key_len
    offsets_at = bits_at + (records + 7) // 8
    tails_at = offsets_at + tail_count * 4
    defaults_at = tails_at + tail_len
    if defaults_at + default_len != len(blob):
        raise ValueError("PYD3 分段长度与文件不符")

    default: dict[str, str] = {}
    alphabet: list[str] = []
    pos = defaults_at
    while pos < len(blob):
        ch, = struct.unpack_from("<I", blob, pos)
        pos += 4
        end = blob.index(b"\x00", pos)
        default[chr(ch)] = blob[pos:end].decode("utf-8")
        alphabet.append(chr(ch))
        pos = end + 1
    if alphabet != sorted(alphabet):
        raise ValueError("默认读音表未按码点排序")
    code = {ch: i for i, ch in enumerate(alphabet)}

    pool = blob[words_at:buckets_at]
    keys = blob[keys_at:bits_at]
    tails = blob[tails_at:defaults_at]

    buckets: list[dict] = []
    exception = 0
    for i in range(bucket_count):
        key_off, start = struct.unpack_from("<II", blob, buckets_at + i * 8)
        end = (struct.unpack_from("<I", blob, buckets_at + (i + 1) * 8 + 4)[0]
               if i + 1 < bucket_count else records)
        if not start < end <= records:
            raise ValueError(f"桶 {i} 区间无效")
        name = keys[key_off:keys.index(b"\x00", key_off)]
        length = name[0]
        prefix = name[1:].decode("utf-8").split("\x01")
        rows = []
        for j in range(start, end):
            off, freq = struct.unpack_from("<II", blob, recs_at + j * 8)
            word = pool[off:pool.index(b"\x00", off)].decode("utf-8")
            if len(word) != length:
                raise ValueError(f"桶 {i} 词长不符: {word}")
            if blob[bits_at + j // 8] & (1 << (j % 8)):
                tail_off, = struct.unpack_from("<I", blob, offsets_at + exception * 4)
                exception += 1
                raw = tails[tail_off:tails.index(b"\x00", tail_off)].decode("utf-8")
                variants = raw.split(";")
            else:
                variants = [None]
            rows.append((word, freq, variants))
        buckets.append({"length": length, "prefix": prefix, "rows": rows,
                        "start": start, "end": end})
    if exception != tail_count:
        raise ValueError("例外计数不符")
    return {"count": count, "total": total, "records": records,
            "alphabet": alphabet, "code": code, "default": default,
            "buckets": buckets, "skipped_words": 0}


def freq_step(max_freq: int):
    hi = math.log2(max(max_freq, 2))
    steps = (1 << FREQ_BITS) - 1

    def q(freq: int) -> int:
        if freq <= 1:
            return 0
        return min(steps, max(0, round(math.log2(freq) / hi * steps)))
    return q


def build(lay: dict) -> tuple[bytes, dict]:
    q = freq_step(max(f for b in lay["buckets"] for _, f, _ in b["rows"]))
    code = lay["code"]

    syllables = sorted({s for b in lay["buckets"] for s in b["prefix"]})
    sid = {s: i for i, s in enumerate(syllables)}
    S = len(syllables)
    lens = sorted({b["length"] for b in lay["buckets"]})
    lid = {n: i for i, n in enumerate(lens)}

    cells = len(lens) * S * S
    bitmap = bytearray((cells + 7) // 8)
    sizes = bytearray()
    records = bytearray()
    words = bytearray()
    exc_bits = bytearray((lay["records"] + 7) // 8)
    exc_offsets = bytearray()
    tails = bytearray()
    tail_at: dict[str, int] = {}
    tail_count = 0
    index = 0
    for b in lay["buckets"]:
        first = b["prefix"][0]
        second = b["prefix"][1] if len(b["prefix"]) > 1 else first
        cell = lid[b["length"]] * S * S + sid[first] * S + sid[second]
        if bitmap[cell // 8] >> (cell % 8) & 1:
            raise ValueError(f"位图冲突: {b['prefix']}")
        bitmap[cell // 8] |= 1 << (cell % 8)

        rows = sorted(b["rows"], key=lambda r: (-q(r[1]), r[0]))
        sizes += struct.pack("<H", len(rows))
        for word, freq, variants in rows:
            records.append(q(freq))
            for ch in word:
                words += struct.pack("<H", code[ch])
            if variants != [None]:
                packed = ";".join(sorted(variants))
                off = tail_at.get(packed)
                if off is None:
                    off = len(tails)
                    tails += packed.encode() + b"\x00"
                    tail_at[packed] = off
                exc_bits[index // 8] |= 1 << (index % 8)
                exc_offsets += struct.pack("<I", off)
                tail_count += 1
            index += 1

    defaults = bytearray()
    for ch in lay["alphabet"]:
        defaults += struct.pack("<I", ord(ch))
        defaults += lay["default"][ch].encode() + b"\x00"
    syl_bytes = bytearray()
    for s in syllables:
        syl_bytes += s.encode() + b"\x00"

    out = bytearray(HEAD4)
    out += syl_bytes
    out += bytes(lens)
    out += bitmap
    out += sizes
    out += records
    out += words
    out += exc_bits
    out += exc_offsets
    out += tails
    out += defaults
    struct.pack_into("<8sIQ7Ih", out, 0, MAGIC4, lay["count"], lay["total"],
                     lay["records"], S, len(lens), len(lay["buckets"]), tail_count,
                     len(tails), len(defaults), FREQ_BITS)
    parts = {"header": HEAD4, "syllables": len(syl_bytes), "lens": len(lens),
             "bucket_bitmap": len(bitmap), "bucket_sizes": len(sizes),
             "records": len(records), "words": len(words),
             "exc_bitmap": len(exc_bits), "exc_offsets": len(exc_offsets),
             "tails": len(tails), "defaults": len(defaults)}
    if sum(parts.values()) != len(out):
        raise ValueError(f"分段和 {sum(parts.values())} != {len(out)}")
    return bytes(out), parts


class Reader:
    """只靠 PYD4 字节还原桶、记录、词形、读音；用来做独立校验与打分。"""

    def __init__(self, blob: bytes):
        (magic, self.count, self.total, self.records, nsyl, nlens, self.nbucket,
         self.tail_count, tail_len, default_len, freq_bits) = \
            struct.unpack_from("<8sIQ7Ih", blob, 0)
        if magic != MAGIC4:
            raise ValueError("魔数不符")
        self.freq_bits = freq_bits
        at = HEAD4
        self.syllables = []
        for _ in range(nsyl):
            end = blob.index(b"\x00", at)
            self.syllables.append(blob[at:end].decode())
            at = end + 1
        self.nsyl = nsyl
        self.lens = list(blob[at:at + nlens]); at += nlens
        cells = nlens * nsyl * nsyl
        self.bitmap = blob[at:at + (cells + 7) // 8]
        at += (cells + 7) // 8
        self.sizes = struct.unpack_from(f"<{self.nbucket}H", blob, at)
        at += self.nbucket * 2
        self.freq = blob[at:at + self.records]; at += self.records
        self.pool_at = at
        lens_of = [self.lens[c // (nsyl * nsyl)] for c in range(cells)]
        self.present = [c for c in range(cells) if self.bitmap[c // 8] >> (c % 8) & 1]
        if len(self.present) != self.nbucket:
            raise ValueError("位图置位数与桶数不符")
        self.start = []
        self.pool_base = []
        rec = 0
        poo = 0
        for i, c in enumerate(self.present):
            self.start.append(rec)
            self.pool_base.append(poo)
            rec += self.sizes[i]
            poo += self.sizes[i] * lens_of[c] * 2
        if rec != self.records:
            raise ValueError("sizes 之和与记录数不符")
        self.pool_end = at + poo
        self.exc_bits_at = self.pool_end
        self.exc_offsets_at = self.exc_bits_at + (self.records + 7) // 8
        self.tails_at = self.exc_offsets_at + self.tail_count * 4
        self.defaults_at = self.tails_at + tail_len
        self.end = self.defaults_at + default_len
        self.rank = []
        seen = 0
        for i in range(self.records):
            self.rank.append(seen)
            if self.exc_bits_at and blob[self.exc_bits_at + i // 8] >> (i % 8) & 1:
                seen += 1
        # 默认读音表：同时就是字符表，序号即 2 字节码
        self.alphabet = []
        self.default = {}
        pos = self.defaults_at
        while pos < self.end:
            ch, = struct.unpack_from("<I", blob, pos)
            pos += 4
            stop = blob.index(b"\x00", pos)
            self.alphabet.append(chr(ch))
            self.default[chr(ch)] = blob[pos:stop].decode()
            pos = stop + 1
        self.blob = blob

    def bucket_name(self, i: int) -> tuple[int, str, str]:
        c = self.present[i]
        s2 = c % self.nsyl
        rest = c // self.nsyl
        s1 = rest % self.nsyl
        return self.lens[rest // self.nsyl], self.syllables[s1], self.syllables[s2]

    def word(self, i: int) -> str:
        length = self.lens[self.present[i] // (self.nsyl * self.nsyl)]
        rows = self.sizes[i]
        # 桶内位置需要从记录序号反推；这里给出整桶的词序列
        at = self.pool_at + self.pool_base[i]
        out = []
        for _ in range(rows):
            out.append("".join(
                self.alphabet[struct.unpack_from("<H", self.blob, at + k * 2)[0]]
                for k in range(length)))
            at += length * 2
        return out

    def tail(self, j: int) -> str | None:
        if not (self.blob[self.exc_bits_at + j // 8] >> (j % 8) & 1):
            return None
        off, = struct.unpack_from("<I", self.blob, self.exc_offsets_at + self.rank[j] * 4)
        stop = self.blob.index(b"\x00", self.tails_at + off)
        return self.blob[self.tails_at + off:stop].decode()

    def key_variants(self, i: int, j: int) -> list[str]:
        length, first, second = self.bucket_name(i)
        head = [first] if length == 1 else [first, second]
        raw = self.tail(j)
        if raw is not None:
            return ["'".join(head + t.split("'")) for t in raw.split(";")]
        word = self.word(i)[j - self.start[i]]
        tail = [self.default.get(ch, "") for ch in word[2:]]
        return ["'".join(head + tail)]


def verify(lay: dict, blob4: bytes) -> None:
    q = freq_step(max(f for b in lay["buckets"] for _, f, _ in b["rows"]))
    r = Reader(blob4)
    if r.end != len(blob4):
        raise ValueError(f"分段和 {r.end} != 文件 {len(blob4)}")
    bad_word = bad_key = 0
    total_pairs = 0
    for i, b in enumerate(lay["buckets"]):
        got_len, got_first, got_second = r.bucket_name(i)
        if (got_len, got_first) != (b["length"], b["prefix"][0]):
            raise ValueError(f"桶 {i} 桶名不符: {(got_len, got_first)} vs {b['prefix']}")
        if len(b["prefix"]) > 1 and got_second != b["prefix"][1]:
            raise ValueError(f"桶 {i} 次音节不符: {got_second} vs {b['prefix'][1]}")
        got_words = r.word(i)
        want = sorted(b["rows"], key=lambda r: (-q(r[1]), r[0]))
        for k, (word, freq, variants) in enumerate(want):
            if got_words[k] != word:
                bad_word += 1
            j = r.start[i] + k
            got_keys = r.key_variants(i, j)
            if variants == [None]:
                want_keys = ["'".join(b["prefix"] + [
                    lay["default"].get(ch, "") for ch in word[2:]])]
            else:
                want_keys = ["'".join(b["prefix"] + v.split("'")) for v in variants]
            total_pairs += len(want_keys)
            if got_keys != want_keys:
                bad_key += 1
    print(f"[校验] 词形不符 {bad_word}  读音不符 {bad_key}  比对读音对 {total_pairs:,}")
    if bad_word or bad_key:
        raise SystemExit("校验失败")
    print("[校验] 全部词形与读音逐条一致")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dictionary")
    parser.add_argument("--out", default="/tmp/main.pyd4")
    args = parser.parse_args()

    blob = open(args.dictionary, "rb").read()
    lay = read_layout(blob)
    print(f"[读入] {os.path.basename(args.dictionary)}  {len(blob):,} B  "
          f"词形 {lay['count']:,} 记录 {lay['records']:,} 桶 {len(lay['buckets']):,}")
    out, parts = build(lay)
    with open(args.out, "wb") as f:
        f.write(out)
    print(f"[写出] {args.out}  {len(out):,} B = {len(out)/2**20:.2f} MiB  "
          f"比 PYD3 ({(1-len(out)/len(blob))*100:.1f}% 更小)")
    for name, n in parts.items():
        print(f"  {name:14s}{n:12,}{n/len(out):8.1%}")
    verify(lay, out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
