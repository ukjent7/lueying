#!/usr/bin/env python3
"""PYD4 编码器（pool_kind=0：定长 3 字节/字的 UTF-8 池，可零拷贝借用）。

三处改动，各自独立可验证：
  1. 词频 u32 → u8 对数分档。桶内顺序本来就是词频序，词频只用于跨桶归并；
     8 位分档实测 top1 差 0.008pp（25,119 条金标里 2 条）。
  2. 桶索引 → 音节号位图。桶名 = (词长, 首音节, 次音节)；407 音节 × 8 词长的
     位图 = 165,649 字节，替代 161,416 条 UTF-8 桶键 + 桶表（2,792,722 字节）。
  3. 词池 → 定长 3 字节/字，不存偏移、不存 NUL。桶名已给出词长，桶内词长一致，
     词按桶顺序连续排，偏移 = 桶基址 + 桶内序号 × 3 × 词长，全部可推算。
     汉字在 UTF-8 里都是 3 字节，所以切片仍是合法 UTF-8，读取端可以零拷贝借用。
     极少数落在 CJK 扩展 B 区（4 字节 UTF-8）的词，槽位写 0xFF 哨兵 + 索引，
     正文放宽字池；0xFF 在合法 UTF-8 里不会出现。

用法：
  python3 scripts/experiments/pyd4_encode.py /path/main.pyd3 --out /tmp/main.pyd4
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
STRIDE = 3
WIDE = 0xFF
# 宽字词池偏移存在槽位第 2/3 字节，桶内记录数存在 u16；两者都不能静默截断。
U16_MAX = (1 << 16) - 1


def quantize_ratio(ratio: float, steps: int = (1 << FREQ_BITS) - 1) -> int:
    """把 [0, 1] 的归一化对数频率映射到码点。

    用 Python 内建 `round()`，也就是 half-to-even（与 `f64::round_ties_even`
    同一规则）。这里刻意不写 `int(x + 0.5)`：那会把 0.5 / 1.5 / 2.5 全部推高，
    编码和校验就会对不上同一份词频，读取端的码点也跟着错一档。
    """
    return min(steps, max(0, round(ratio * steps)))


def quantize(freq: int, freq_max: int) -> int:
    """词频 → 8 位对数码点。`freq_max` 必须是全词典最大词频。"""
    if freq <= 1:
        return 0
    hi = math.log2(max(freq_max, 2))
    return quantize_ratio(math.log2(freq) / hi)


def read_pyd3(blob: bytes) -> dict:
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

    default = {}
    pos = defaults_at
    while pos < len(blob):
        ch, = struct.unpack_from("<I", blob, pos)
        pos += 4
        end = blob.index(b"\x00", pos)
        default[chr(ch)] = blob[pos:end].decode("utf-8")
        pos = end + 1

    pool = blob[words_at:buckets_at]
    keys = blob[keys_at:bits_at]
    tails = blob[tails_at:defaults_at]

    buckets = []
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
        buckets.append({"length": length, "prefix": prefix, "rows": rows})
    if exception != tail_count:
        raise ValueError("例外计数不符")
    return {"count": count, "total": total, "records": records,
            "default": default, "buckets": buckets}


def build(lay: dict) -> tuple[bytes, dict]:
    freq_max = max(f for b in lay["buckets"] for _, f, _ in b["rows"])

    def q(freq: int) -> int:
        return quantize(freq, freq_max)

    syllables = sorted({s for b in lay["buckets"] for s in b["prefix"]})
    sid = {s: i for i, s in enumerate(syllables)}
    S = len(syllables)
    lens = sorted({b["length"] for b in lay["buckets"]})
    lid = {n: i for i, n in enumerate(lens)}

    cells = len(lens) * S * S
    bitmap = bytearray((cells + 7) // 8)
    sizes = bytearray()
    records = bytearray()
    pool = bytearray()
    wide = bytearray()
    wide_at: dict[str, int] = {}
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
        if len(rows) > U16_MAX:
            raise ValueError(f"桶 {b['prefix']} 记录数 {len(rows)} 超出 u16")
        sizes += struct.pack("<H", len(rows))
        if b["length"] > 0xFF:
            raise ValueError(f"词长 {b['length']} 超出 u8")
        stride = STRIDE * b["length"]
        for word, freq, variants in rows:
            records.append(q(freq))
            if all(len(ch.encode()) == STRIDE for ch in word):
                pool += word.encode()
            else:
                off = wide_at.get(word)
                if off is None:
                    off = len(wide)
                    if off > U16_MAX:
                        raise ValueError(
                            f"宽字词池偏移 {off} 超出 u16（词 {word!r}）；"
                            "PYD4 槽位只有 2 字节偏移")
                    wide += word.encode() + b"\x00"
                    wide_at[word] = off
                slot = bytearray([WIDE] * stride)
                slot[1] = off & 0xFF
                slot[2] = (off >> 8) & 0xFF
                pool += slot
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
    for ch in sorted(lay["default"]):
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
    out += pool
    out += wide
    out += exc_bits
    out += exc_offsets
    out += tails
    out += defaults
    struct.pack_into("<8sIQ7I3IBBH", out, 0, MAGIC4, lay["count"], lay["total"],
                     lay["records"], S, len(lens), len(lay["buckets"]), tail_count,
                     len(tails), len(defaults), freq_max, len(pool), len(wide),
                     STRIDE, FREQ_BITS, 0)
    parts = {"header": HEAD4, "syllables": len(syl_bytes), "lens": len(lens),
             "bucket_bitmap": len(bitmap), "bucket_sizes": len(sizes),
             "records": len(records), "words": len(pool), "wide": len(wide),
             "exc_bitmap": len(exc_bits), "exc_offsets": len(exc_offsets),
             "tails": len(tails), "defaults": len(defaults)}
    if sum(parts.values()) != len(out):
        raise ValueError(f"分段和 {sum(parts.values())} != {len(out)}")
    return bytes(out), parts


class Reader:
    """只靠 PYD4 字节还原桶、记录、词形、读音；用来独立校验。"""

    def __init__(self, blob: bytes):
        (magic, self.count, self.total, self.records, self.nsyl, self.nlens,
         self.nbucket, self.tail_count, self.tail_len, self.default_len,
         self.freq_max, self.pool_len, self.wide_len, self.stride,
         self.freq_bits, _pad) = struct.unpack_from("<8sIQ7I3IBBH", blob, 0)
        if magic != MAGIC4:
            raise ValueError("魔数不符")
        at = HEAD4
        self.syl_at = []
        self.syllables = []
        for _ in range(self.nsyl):
            end = blob.index(b"\x00", at)
            self.syl_at.append(at)
            self.syllables.append(blob[at:end].decode())
            at = end + 1
        self.lens = list(blob[at:at + self.nlens]); at += self.nlens
        cells = self.nlens * self.nsyl * self.nsyl
        self.bitmap = blob[at:at + (cells + 7) // 8]; at += (cells + 7) // 8
        self.sizes = struct.unpack_from(f"<{self.nbucket}H", blob, at); at += self.nbucket * 2
        self.freq = blob[at:at + self.records]; at += self.records
        self.pool_at = at; at += self.pool_len
        self.wide_at = at; at += self.wide_len
        self.exc_at = at; at += (self.records + 7) // 8
        self.exc_off_at = at; at += self.tail_count * 4
        self.tails_at = at; at += self.tail_len
        self.defaults_at = at; self.end = at + self.default_len
        self.present = [c for c in range(cells) if self.bitmap[c // 8] >> (c % 8) & 1]
        if len(self.present) != self.nbucket:
            raise ValueError("位图置位数与桶数不符")
        self.start = []
        self.base = []
        rec = poo = 0
        for i, c in enumerate(self.present):
            self.start.append(rec)
            self.base.append(poo)
            stride = self.stride * self.lens[c // (self.nsyl * self.nsyl)]
            rec += self.sizes[i]
            poo += self.sizes[i] * stride
        if rec != self.records:
            raise ValueError("sizes 之和与记录数不符")
        if poo != self.pool_len:
            raise ValueError("词池长度与推算不符")
        self.blob = blob
        self._defaults = None
        self.rank = []
        seen = 0
        for i in range(self.records):
            self.rank.append(seen)
            if blob[self.exc_at + i // 8] >> (i % 8) & 1:
                seen += 1

    def cell(self, i: int) -> int:
        return self.present[i]

    def bucket_name(self, i: int) -> tuple[int, str, str]:
        c = self.cell(i)
        s2 = c % self.nsyl
        rest = c // self.nsyl
        s1 = rest % self.nsyl
        length = self.lens[rest // self.nsyl]
        if length == 1:
            return length, self.syllables[s1], ""
        return length, self.syllables[s1], self.syllables[s2]

    def word(self, i: int, k: int) -> str:
        length = self.bucket_name(i)[0]
        stride = self.stride * length
        at = self.pool_at + self.base[i] + k * stride
        slot = self.blob[at:at + stride]
        if slot[0] == WIDE:
            off = slot[1] | (slot[2] << 8)
            stop = self.blob.index(b"\x00", self.wide_at + off)
            return self.blob[self.wide_at + off:stop].decode()
        return slot.decode()

    def tail(self, j: int) -> str | None:
        if not (self.blob[self.exc_at + j // 8] >> (j % 8) & 1):
            return None
        off, = struct.unpack_from("<I", self.blob, self.exc_off_at + self.rank[j] * 4)
        stop = self.blob.index(b"\x00", self.tails_at + off)
        return self.blob[self.tails_at + off:stop].decode()

    def default(self, ch: str) -> str | None:
        # 默认读音表按字乱序，逐字线性扫一遍是 O(表长)；每条记录每个字都要问一次，
        # 于是整份词典的读取退化成 O(记录 × 字 × 表长)（main.pyd4 实测 582 秒）。
        # 表只读一次，缓存进字典后同样的读法几秒内跑完。
        if self._defaults is None:
            table = {}
            pos = self.defaults_at
            while pos < self.end:
                code, = struct.unpack_from("<I", self.blob, pos)
                pos += 4
                stop = self.blob.index(b"\x00", pos)
                table[chr(code)] = self.blob[pos:stop].decode()
                pos = stop + 1
            self._defaults = table
        return self._defaults.get(ch)

    def keys(self, i: int, k: int) -> list[str]:
        length, first, second = self.bucket_name(i)
        head = [first] if length == 1 else [first, second]
        j = self.start[i] + k
        raw = self.tail(j)
        if raw is not None:
            return ["'".join(head + t.split("'")) for t in raw.split(";")]
        word = self.word(i, k)
        return ["'".join(head + [self.default(ch) or "" for ch in word[2:]])]


def verify(lay: dict, blob4: bytes) -> None:
    r = Reader(blob4)
    if r.end != len(blob4):
        raise ValueError(f"分段和 {r.end} != 文件 {len(blob4)}")
    freq_max = max(f for b in lay["buckets"] for _, f, _ in b["rows"])
    bad = 0
    pairs = 0
    for i, b in enumerate(lay["buckets"]):
        length, first, second = r.bucket_name(i)
        if (length, first) != (b["length"], b["prefix"][0]):
            raise ValueError(f"桶 {i} 桶名不符")
        if len(b["prefix"]) > 1 and second != b["prefix"][1]:
            raise ValueError(f"桶 {i} 次音节不符")
        rows = b["rows"]
        want = sorted(rows, key=lambda x: (-quantize(x[1], freq_max), x[0]))
        for k, (word, _freq, variants) in enumerate(want):
            if r.word(i, k) != word:
                bad += 1
            got = r.keys(i, k)
            if variants == [None]:
                exp = ["'".join(b["prefix"] + [lay["default"].get(ch, "") for ch in word[2:]])]
            else:
                exp = ["'".join(b["prefix"] + v.split("'")) for v in variants]
            pairs += len(exp)
            if got != exp:
                bad += 1
    print(f"[校验] 不一致 {bad} 条；比对读音对 {pairs:,}")
    if bad:
        raise SystemExit("校验失败")
    print("[校验] 全部词形与读音逐条一致")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dictionary")
    parser.add_argument("--out", default="/tmp/main.pyd4")
    args = parser.parse_args()
    blob = open(args.dictionary, "rb").read()
    lay = read_pyd3(blob)
    print(f"[读入] {os.path.basename(args.dictionary)}  {len(blob):,} B  "
          f"词形 {lay['count']:,} 记录 {lay['records']:,} 桶 {len(lay['buckets']):,}")
    out, parts = build(lay)
    with open(args.out, "wb") as f:
        f.write(out)
    print(f"[写出] {args.out}  {len(out):,} B = {len(out)/2**20:.2f} MiB  "
          f"比 PYD3 {(1-len(out)/len(blob))*100:.1f}% 更小")
    for name, n in parts.items():
        print(f"  {name:14s}{n:12,}{n/len(out):8.1%}")
    verify(lay, out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
