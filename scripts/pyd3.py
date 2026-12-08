"""PYD3 打包：词只存 (词形, 词频)，完整读音键不进词典。

读音键是 PYD2 体积的主项：同一个音节串在不同词里反复存，约一半字节。版本 2 用
「默认尾音 + 稀疏例外」保住词级读音语义：每个字先取全部词键里最常见的读音当默认，
只有词键尾音不等于默认的少数词才把真实尾音写进例外池。查询仍按词级读音精确匹配，
不会因为「说」有古典 yue 就让所有含「说」的词都能被 yue 打出来。

桶表让查询不必扫全表：桶名是「词长 + 前两个读音」，桶里是这个长度下这两个字能
组成的词，按词频降序。用户打的音节串先定位少数几个桶，再核对尾音。

    头     魔数 8 | 词形数 u32 | 词频总和 u64 | 记录数 u32 | 词池长 u32 | 桶数 u32
           | 桶键池长 u32 | 例外记录数 u32 | 例外尾音池长 u32 | 默认读音表长 u32
    记录   每条 8 字节：(词池偏移 u32, 词频 u32)，按桶分组、组内词频降序
    词池   词形，UTF-8，以 NUL 结尾
    桶表   每桶 8 字节：(桶键池偏移 u32, 起始记录号 u32)
    桶键池 桶名，UTF-8，以 NUL 结尾：第一个字节是词长，其后两个读音，以 0x01 分隔
    例外位图 每条记录 1 位：1 表示该记录在例外尾音池里有真实尾音
    例外偏移 每条例外记录一个 u32，指向尾音池
    尾音池 真实尾音，音节用 `'`、多条用 `;` 分隔，NUL 结尾
    默认表 每个字 u32 码点 + 默认读音，NUL 结尾，按码点升序

格式与 `crates/dict/src/lib3.rs` 一一对应；改任何一侧都要同步改另一边，
`dump_pyd.py --check` 会还原完整读音并逐条和生成输入核对。
"""

from __future__ import annotations

import collections
import struct

MAGIC3 = b"PYD3\x00\x00\x00\x02"
MAGIC3_V1 = b"PYD3\x00\x00\x00\x01"
REC3 = 8
BUCKET = 8
HEADER3 = struct.Struct("<8sIQ7I")
HEAD3 = HEADER3.size
MAX_SYL = 8


def _name(length: int, first: str, second: str) -> bytes:
    out = bytes([length]) + first.encode()
    if second:
        out += b"\x01" + second.encode()
    return out


def _bucket_name(word: str, parts: list[str], primary: dict[str, str]) -> bytes | None:
    """按词的真实读音建桶；只有音节数不匹配时才用字表首选音。"""
    length = len(word)
    if not 1 <= length <= MAX_SYL:
        return None
    if len(parts) == length:
        return _name(length, parts[0], parts[1] if length > 1 else "")
    first = primary.get(word[0])
    second = primary.get(word[1]) if length > 1 else ""
    if first is None or second is None:
        return None
    return _name(length, first, second)


def _word_pool(words: dict[str, None]) -> tuple[bytearray, dict[str, int]]:
    """词尾可指向较长词内部。UTF-8 字符边界和 NUL 结束位置均不变。"""
    carriers: dict[str, str] = {}
    for word in words:
        for at in range(1, len(word)):
            suffix = word[at:]
            if suffix in words:
                previous = carriers.get(suffix)
                if previous is None or len(word) > len(previous):
                    carriers[suffix] = word

    pool = bytearray()
    offsets: dict[str, int] = {}
    for word in words:
        if word not in carriers:
            offsets[word] = len(pool)
            pool.extend(word.encode())
            pool.append(0)
    for suffix, word in carriers.items():
        offsets[suffix] = offsets[word] + len(word[:-len(suffix)].encode())
    return pool, offsets


def pack_pyd3(entries: list[tuple[str, str, int]], path: str,
              primary: dict[str, str] | None = None) -> dict:
    """`entries` 是 `(词, 读音键, 词频)`，与 `pack_pyd` 同一份输入。

    `primary` 是每个字的词典首选读音，只在读音键形状不对（音节数与字数不符）时用。
    同一个词的多条读音键都保留为记录（多音词的每个读音都要查得到），词频按词形取
    最大值。返回体积与计数，供构建报告使用。

    版本 2 再补一层「词级尾部例外」：每个字先取全部词键里最常见的读音当默认尾音，
    只有少数词的键尾不等于默认时才把真实尾音存进例外池。这样查询仍按词级读音精确
    匹配，不会因为「说」有古典 yue 就让所有含「说」的词都能被 yue 打出来。
    """
    best: dict[str, int] = {}
    counts: dict[str, collections.Counter] = collections.defaultdict(collections.Counter)
    buckets: dict[bytes, dict[str, str | set[str]]] = collections.defaultdict(dict)
    dropped: list[str] = []
    stored: dict[str, None] = {}
    total = 0
    primary = primary or {}
    for word, key, freq in entries:
        best[word] = max(best.get(word, 0), freq)
        total += max(freq, 1)
        parts = key.split("'") if key else []
        exact = len(parts) == len(word)
        if exact:
            for ch, syllable in zip(word, parts):
                counts[ch][syllable] += 1
        name = _bucket_name(word, parts, primary)
        if name is None:
            dropped.append(word)
            continue
        stored[word] = None
        group = buckets[name]
        tail = "'".join(parts[2:]) if exact else ""
        old = group.setdefault(word, tail)
        if isinstance(old, set):
            if tail:
                old.add(tail)
        elif tail and tail != old:
            group[word] = {old, tail} if old else tail

    default = {
        ch: max(seen.items(), key=lambda kv: (kv[1], kv[0]))[0]
        for ch, seen in counts.items()
    }
    if dropped:
        sample = ", ".join(sorted(set(dropped))[:8])
        print(f"[pyd3] {len(dropped)} 条记录没有对应桶（{sample}…）", flush=True)
    pool, word_at = _word_pool(stored)

    default_data = bytearray()
    for ch in sorted(default):
        default_data += struct.pack("<I", ord(ch))
        default_data += default[ch].encode() + b"\x00"

    names = sorted(buckets)
    recs = bytearray()
    table = bytearray()
    keys = bytearray()
    records = 0
    bitmap = bytearray()
    offsets = bytearray()
    tails = bytearray()
    tail_at: dict[str, int] = {}
    for name in names:
        table += struct.pack("<II", len(keys), records)
        keys += name + b"\x00"
        group = buckets[name]
        for word in sorted(group, key=lambda word: (-best[word], word)):
            recs += struct.pack("<II", word_at[word], min(best[word], 0xFFFFFFFF))
            if records % 8 == 0:
                bitmap.append(0)
            tail = group[word]
            if isinstance(tail, set) or (
                tail and tail != "'".join(default.get(ch, "") for ch in word[2:])
            ):
                packed = ";".join(sorted(tail)) if isinstance(tail, set) else tail
                off = tail_at.get(packed)
                if off is None:
                    off = len(tails)
                    tails += packed.encode() + b"\x00"
                    tail_at[packed] = off
                offsets += struct.pack("<I", off)
                bitmap[-1] |= 1 << (records % 8)
            records += 1

    out = bytearray(HEADER3.pack(
        MAGIC3, len(stored), total, records, len(pool), len(names), len(keys),
        len(offsets) // 4, len(tails), len(default_data),
    ))
    out += recs
    out += pool
    out += table
    out += keys
    out += bitmap
    out += offsets
    out += tails
    out += default_data
    with open(path, "wb") as f:
        f.write(out)
    return {
        "words": len(stored),
        "records": records,
        "buckets": len(names),
        "bytes": len(out),
        "exceptions": len(offsets) // 4,
    }
