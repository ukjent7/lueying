#!/usr/bin/env python3
"""Frozen V1 Rust-Python binary, tokenization, bucket, and probe contracts.

Strictly matches:
  - crates/core/src/v1/brain.rs
  - crates/core/src/v1/brain_stat.rs
  - crates/core/src/v1/brain_neural.rs
  - crates/core/src/v1/action.rs
  - crates/core/src/v1/solver.rs
  - crates/dict/src/v1/language.rs
  - redesign/SPEC-V1.md (§3.2, §4, §5, §7.2)

Uses ONLY Python standard library so it works identically on the pure-stdlib
cloud CPU box and on PyTorch GPU nodes (Colab / Kaggle / RTX 2070).
"""

from __future__ import annotations

import hashlib
import io
import json
import math
import os
import struct
import zipfile
from typing import Any, Dict, Iterable, List, Sequence, Tuple

# ---------------------------------------------------------------------------
# Frozen V1 constants matching Rust
# ---------------------------------------------------------------------------
SPEC_VERSION = "V1"
LYN1_MAGIC = b"LYN1"
LYN1_MAJOR = 1
LYN1_MINOR = 0
ENDIAN_MARKER = 0x01020304

# Dependency::RightKeys(6) and ScoreScale(256)
RIGHT_KEYS_WINDOW = 6
SCORE_SCALE = 256
MAX_KEY_LEN = 80
MAX_CTX_LEN = 16
MAX_CAND_LEN = 16

# Versioned quality-head schema.  Rust's `v1::quality` is the runtime source
# of the same ordering.  A model artifact must be regenerated when this list
# changes instead of silently reusing an old calibration table.
QUALITY_FEATURE_SCHEMA_VERSION = 2
QUALITY_FEATURE_NAMES = (
    "mean_logp", "min_logp", "bigram_coverage", "max_backoff_run",
    "source", "exact_ratio", "abbreviation_ratio", "edit_rate",
    "competitor_margin", "visible_length", "incomplete",
    "authorized_context", "continuable", "polyphone_ratio",
    "key_density", "audited_alias",
)
assert len(QUALITY_FEATURE_NAMES) == 16

def pack_quality_features(**values: float) -> List[float]:
    """Build the fixed quality vector by semantic name, never by offsets."""
    unknown = set(values) - set(QUALITY_FEATURE_NAMES)
    if unknown:
        raise KeyError(f"unknown quality feature(s): {sorted(unknown)}")
    out = [float(values.get(name, 0.0)) for name in QUALITY_FEATURE_NAMES]
    if not all(math.isfinite(v) for v in out):
        raise ValueError("quality features must be finite")
    return out

# V1Policy values are kept here beside the binary contract so exporters and
# the Rust solver have one reviewable list of score units and budgets.
POLICY = {
    "page_limit": 128,
    "abbreviation_parent_limit": 4,
    "column_expansion_limit": 512,
    "graph_visit_limit": 256,
    "prefix_protection": 2048,
    "abbreviation_cost": 1450,
    "edit_omission": 1700,
    "edit_extra": 2300,
    "unk_floor": -10240,
    "terminal_complete": 3072,
    "terminal_incomplete": -6000,
    "suffix_step": 4096,
    "min_good_floor_bp": 9500,
    "max_junk_ceil_bp": 100,
}

# Special tokens matching crates/dict/src/v1/language.rs & brain_stat.rs
TOK_PAD = 0
TOK_EOS = 1
TOK_BOS = 2
TOK_UNK = 3
TOK_ASCII = 4
TOK_SEP = 5
NUM_SPECIAL_TOKENS = 6

# Context-type markers (SPEC §3.2.1: distinguish unknown, BOS, punct, unconfirmed/text)
CTX_UNKNOWN = 0      # unauthorized or missing context
CTX_BOS = 1          # true beginning of sentence
CTX_PUNCT = 2        # preceded by punctuation / boundary
CTX_TEXT = 3         # authorized normal left text (or unconfirmed echo)

# Quality 3-class IDs (SPEC §4.3)
CLS_GOOD = 0
CLS_OTHER = 1
CLS_JUNK = 2

# Strict G3 hard threshold floors/ceilings (SPEC §4.3, action.rs)
MIN_GOOD_FLOOR_BP = 9500
MAX_JUNK_CEIL_BP = 100

# Neural operator bitmask in LYN1 & Language::probe
OP_SCALAR_PROBE = 1 << 0   # required by Language::probe(1, calibration)
OP_CONV1D_RIGHT = 1 << 1   # finite right-window conv1d
OP_PROJ_GRU_96 = 1 << 2    # 96-dim projected recurrent left-context encoder
OP_SPARSE_DOT_I8 = 1 << 3  # int8 quantized sparse candidate dot product
OP_QUALITY_MLP = 1 << 4    # 3-class Good/Other/Junk quality head
ALL_NEURAL_OPS = (
    OP_SCALAR_PROBE
    | OP_CONV1D_RIGHT
    | OP_PROJ_GRU_96
    | OP_SPARSE_DOT_I8
    | OP_QUALITY_MLP
)

# Tensor dtype codes in LYN1
DTYPE_INT8 = 1
DTYPE_FLOAT32 = 2
DTYPE_INT32 = 3
DTYPE_UINT16 = 4

DTYPE_TO_STRUCT = {
    DTYPE_INT8: ("b", 1),
    DTYPE_FLOAT32: ("f", 4),
    DTYPE_INT32: ("i", 4),
    DTYPE_UINT16: ("H", 2),
}


# ---------------------------------------------------------------------------
# Token & BucketId matching Rust bit-for-bit
# ---------------------------------------------------------------------------
def rust_token_u16(ch: str) -> int:
    """Exact replica of crates/core/src/v1/brain_stat.rs::token(char)."""
    cp = ord(ch)
    if 0x3400 <= cp <= 0x9FFF:
        return cp
    if cp < 128:
        return TOK_ASCII
    return TOK_UNK


def is_han(ch: str) -> bool:
    cp = ord(ch)
    return 0x3400 <= cp <= 0x9FFF


def visible_len(text: str) -> int:
    """Approximate SPEC §4.1 visible grapheme count (Han + alnum, excluding ws/ctrl/punct)."""
    n = 0
    for ch in text:
        cp = ord(ch)
        if 0x3400 <= cp <= 0x9FFF or ch.isalnum():
            n += 1
    return n


def compute_bucket_id(
    vis_len: int,
    source: int = 0,
    complete: bool = True,
    approx: bool = False,
    edited: bool = False,
    alias: bool = False,
    context: bool = False,
    english: bool = False,
    continuable: bool = False,
) -> int:
    """Exact replica of crates/core/src/v1/solver.rs lines 501-515."""
    if vis_len <= 4:
        length_code = 0
    elif vis_len <= 8:
        length_code = 1
    else:
        length_code = 2
    return (
        int(source) * 1024
        + length_code
        + 4 * (0 if complete else 1)
        + 8 * (1 if approx else 0)
        + 16 * (1 if edited else 0)
        + 32 * (1 if alias else 0)
        + 64 * (1 if context else 0)
        + 128 * (1 if english else 0)
        + 256 * (1 if continuable else 0)
    )


# Cross-language probe vectors. Rust's policy module asserts the same values.
BUCKET_GOLDEN_VECTORS = (
    ((False, 3, 0, True, False, False, False, False, False), 0),
    ((False, 5, 1, False, True, False, False, True, True), 1421),
    ((True, 9, 3, True, False, True, True, False, False), 3186),
)


def check_bucket_golden_vectors() -> None:
    for (context, width, source, complete, approx, edited, alias, english, more), expected in BUCKET_GOLDEN_VECTORS:
        got = compute_bucket_id(width, source, complete, approx, edited, alias, context, english, more)
        if got != expected:
            raise AssertionError(f"bucket vector mismatch: {got} != {expected}")
    # A complete terminal may still have a valid continuation into the next
    # query.  This is deliberately a separate bit from completeness.  Keeping
    # the assertion here prevents the historical exporter regression that
    # silently removed all complete long-candidate buckets.
    complete = compute_bucket_id(5, complete=True, continuable=True)
    if complete != 257:
        raise AssertionError(f"complete continuation bucket mismatch: {complete}")


def check_quality_schema() -> None:
    """Exercise the named feature builder used by every shard exporter."""
    values = {name: float(i) for i, name in enumerate(QUALITY_FEATURE_NAMES)}
    packed = pack_quality_features(**values)
    if packed != [float(i) for i in range(16)]:
        raise AssertionError(f"quality feature order mismatch: {packed}")


def decode_bucket_id(bucket: int) -> Dict[str, Any]:
    source = bucket // 1024
    rem = bucket % 1024
    length_code = rem & 3
    return {
        "bucket": bucket,
        "source": source,
        "length_code": length_code,
        "complete": not bool(rem & 4),
        "approx": bool(rem & 8),
        "edited": bool(rem & 16),
        "alias": bool(rem & 32),
        "context": bool(rem & 64),
        "english": bool(rem & 128),
        "continuable": bool(rem & 256),
    }


def parent_bucket_chain(bucket: int) -> List[int]:
    """Pre-registered deterministic parent-bucket fallback order (SPEC §4.3).

    Drops less-critical context/continuable flags first, then english/alias,
    then collapses source to 0 (composed), preserving length/completeness/approx/edited.
    """
    info = decode_bucket_id(bucket)
    chain = [bucket]
    # 1. Drop continuable & context
    b1 = compute_bucket_id(
        [3, 6, 10][info["length_code"]],
        source=info["source"],
        complete=info["complete"],
        approx=info["approx"],
        edited=info["edited"],
        alias=info["alias"],
        context=False,
        english=info["english"],
        continuable=False,
    )
    if b1 not in chain:
        chain.append(b1)
    # 2. Collapse source -> 0, drop english
    b2 = compute_bucket_id(
        [3, 6, 10][info["length_code"]],
        source=0,
        complete=info["complete"],
        approx=info["approx"],
        edited=info["edited"],
        alias=info["alias"],
        context=False,
        english=False,
        continuable=False,
    )
    if b2 not in chain:
        chain.append(b2)
    # 3. Collapse to length + completeness + approx (strictly never merging alias/edited into exact)
    if not info["alias"]:
        b3 = compute_bucket_id(
            [3, 6, 10][info["length_code"]],
            source=0,
            complete=info["complete"],
            approx=info["approx"] or info["edited"],
            edited=False,
            alias=False,
            context=False,
            english=False,
            continuable=False,
        )
        if b3 not in chain:
            chain.append(b3)
    return chain


def make_estimate_bp(p_good: float, p_junk: float) -> Tuple[int, int]:
    """Convert calibrated probabilities to valid Estimate (good_bp, junk_bp).

    Guarantees action.rs::Estimate::new invariant:
      0 <= good_bp <= 10000, 0 <= junk_bp <= 10000, good_bp + junk_bp <= 10000.
    Uses conservative floor on good_bp and ceil on junk_bp so rounding never
    weakens the G3 safety gate.
    """
    pg = max(0.0, min(1.0, float(p_good)))
    pj = max(0.0, min(1.0, float(p_junk)))
    good_bp = int(math.floor(pg * 10000.0 + 1e-12))
    junk_bp = int(math.ceil(pj * 10000.0 - 1e-12))
    good_bp = max(0, min(10000, good_bp))
    junk_bp = max(0, min(10000, junk_bp))
    if good_bp + junk_bp > 10000:
        # Conservatively reduce good_bp first to preserve junk_bp upper bound
        good_bp = max(0, 10000 - junk_bp)
    assert 0 <= good_bp <= 10000 and 0 <= junk_bp <= 10000 and good_bp + junk_bp <= 10000
    return good_bp, junk_bp


# ---------------------------------------------------------------------------
# Stage 3 Rust exact binary probe encoders & verifiers
# ---------------------------------------------------------------------------
def calibration_u32_from_digest(digest_bytes: bytes) -> int:
    if len(digest_bytes) != 32:
        raise ValueError(f"Expected 32-byte digest, got {len(digest_bytes)}")
    return struct.unpack("<I", digest_bytes[:4])[0]


def pack_section28_probe(
    scale: float,
    x: int,
    calibration_u32: int,
    ops: int = 1,
) -> bytes:
    """Pack exact 20-byte LYM1 section 28 probe for crates/dict/src/v1/language.rs::Language::probe."""
    if not (-32768 <= x <= 32767):
        raise ValueError(f"Probe input x={x} must fit in i16")
    if not math.isfinite(scale) or scale <= 0.0:
        raise ValueError(f"Probe scale={scale} must be finite and > 0")
    scale_f32 = struct.unpack("<f", struct.pack("<f", float(scale)))[0]
    prod_f32 = struct.unpack("<f", struct.pack("<f", float(x) * scale_f32))[0]
    expected_bits = struct.unpack("<I", struct.pack("<f", prod_f32))[0]
    return struct.pack("<IfiII", int(ops), scale_f32, int(x), expected_bits, int(calibration_u32) & 0xFFFFFFFF)


def verify_section28_probe(data: bytes, ops: int, calibration_u32: int) -> bool:
    """Exact replica of crates/dict/src/v1/language.rs::Language::probe."""
    if len(data) != 20:
        return False
    p_ops, scale, x, expected_bits, p_cal = struct.unpack("<IfiII", data)
    if p_ops != 1 or (ops & 1) == 0:
        return False
    if not math.isfinite(scale) or scale <= 0.0:
        return False
    if not (-32768 <= x <= 32767):
        return False
    prod = float(x) * float(scale)
    if not math.isfinite(prod):
        return False
    prod_bits = struct.unpack("<I", struct.pack("<f", prod))[0]
    return prod_bits == expected_bits and p_cal == (calibration_u32 & 0xFFFFFFFF)


def pack_brain_neural_compat7(a: int, b: int, c: int) -> bytes:
    """Pack exact 7-byte payload for crates/core/src/v1/brain_neural.rs::NeuralBrain::load."""
    for name, v in (("a", a), ("b", b), ("c", c)):
        if not (-128 <= int(v) <= 127):
            raise ValueError(f"Weight {name}={v} out of i8 range")
    a, b, c = int(a), int(b), int(c)
    expected = max(a * 7 + b, 0) * c
    return struct.pack("<bbbi", a, b, c, expected)


def verify_brain_neural_compat7(data: bytes) -> Tuple[bool, int]:
    """Exact replica of crates/core/src/v1/brain_neural.rs::NeuralBrain::load probe check."""
    if len(data) != 7:
        return False, 0
    a, b, c, expected = struct.unpack("<bbbi", data)
    actual = max(a * 7 + b, 0) * c
    return actual == expected, actual


# ---------------------------------------------------------------------------
# Sealed-blind safety guard (0C isolation)
# ---------------------------------------------------------------------------
def assert_not_sealed_path(path: str) -> None:
    norm = os.path.abspath(path).lower()
    if "sealed_blind" in norm or "seal_manifest" in norm:
        raise PermissionError(
            f"SECURITY GUARD: Refusing to access 0C sealed blind path: {path}"
        )


# ---------------------------------------------------------------------------
# Pure-stdlib NumPy .npy / .npz writer (no numpy dependency needed on cloud CPU)
# ---------------------------------------------------------------------------
def encode_npy_bytes(dtype_descr: str, shape: Tuple[int, ...], raw_bytes: bytes) -> bytes:
    """Encode a valid NumPy .npy v1.0 byte buffer using only stdlib."""
    header_dict = (
        f"{{'descr': '{dtype_descr}', 'fortran_order': False, 'shape': {repr(tuple(shape))}, }}"
    )
    header_bytes = header_dict.encode("latin1") + b"\n"
    # Magic (6) + version (2) + header_len (2) = 10 bytes; pad total to 64-byte alignment
    pad_len = (64 - ((10 + len(header_bytes)) % 64)) % 64
    header_padded = header_bytes[:-1] + (b" " * pad_len) + b"\n"
    out = bytearray()
    out.extend(b"\x93NUMPY")
    out.extend(struct.pack("<BBH", 1, 0, len(header_padded)))
    out.extend(header_padded)
    out.extend(raw_bytes)
    return bytes(out)


def write_npz_stdlib(path: str, arrays: Dict[str, Tuple[str, Tuple[int, ...], bytes]]) -> None:
    """Write a standard compressed .npz archive readable by numpy.load()."""
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with zipfile.ZipFile(path, mode="w", compression=zipfile.ZIP_DEFLATED, compresslevel=4) as zf:
        for name, (descr, shape, raw_bytes) in arrays.items():
            zf.writestr(f"{name}.npy", encode_npy_bytes(descr, shape, raw_bytes))


# ---------------------------------------------------------------------------
# LYN1 full neural weights binary writer & reader (8-byte aligned, little-endian)
# ---------------------------------------------------------------------------
LYN1_HEADER_SIZE = 128
LYN1_HEADER_FMT = "<4sHHIIQIHH32s32s32s"
LYN1_ENTRY_SIZE = 72
LYN1_ENTRY_FMT = "<32sII4IQQ"
assert struct.calcsize(LYN1_HEADER_FMT) == LYN1_HEADER_SIZE
assert struct.calcsize(LYN1_ENTRY_FMT) == LYN1_ENTRY_SIZE


def write_lyn1(
    path: str,
    tensors: List[Tuple[str, int, Tuple[int, ...], bytes]],
    tokenizer_digest: bytes,
    feature_schema_digest: bytes,
    calibration_digest: bytes,
    ops_mask: int = ALL_NEURAL_OPS,
    right_keys: int = RIGHT_KEYS_WINDOW,
    score_scale: int = SCORE_SCALE,
) -> bytes:
    """Write LYN1 binary package and return its SHA-256 digest."""
    assert len(tokenizer_digest) == 32
    assert len(feature_schema_digest) == 32
    assert len(calibration_digest) == 32

    n = len(tensors)
    dir_end = LYN1_HEADER_SIZE + n * LYN1_ENTRY_SIZE
    cursor = (dir_end + 7) & ~7

    entries = []
    blobs = []
    for name, dtype_code, shape, raw in tensors:
        name_b = name.encode("utf-8")
        if len(name_b) > 32:
            raise ValueError(f"Tensor name too long (>32B): {name}")
        if len(shape) > 4:
            raise ValueError(f"Tensor ndim > 4 not supported: {name} {shape}")
        padded_shape = list(shape) + [0] * (4 - len(shape))
        _, itemsize = DTYPE_TO_STRUCT[dtype_code]
        expected_nbytes = itemsize
        for d in shape:
            expected_nbytes *= d
        if len(raw) != expected_nbytes:
            raise ValueError(f"Tensor {name} nbytes mismatch: {len(raw)} != {expected_nbytes}")
        offset = cursor
        entries.append(
            struct.pack(
                LYN1_ENTRY_FMT,
                name_b.ljust(32, b"\x00"),
                dtype_code,
                len(shape),
                padded_shape[0],
                padded_shape[1],
                padded_shape[2],
                padded_shape[3],
                offset,
                len(raw),
            )
        )
        blobs.append((offset, raw))
        cursor = (offset + len(raw) + 7) & ~7

    total_bytes = cursor
    header = struct.pack(
        LYN1_HEADER_FMT,
        LYN1_MAGIC,
        LYN1_MAJOR,
        LYN1_MINOR,
        ENDIAN_MARKER,
        n,
        total_bytes,
        ops_mask,
        right_keys,
        score_scale,
        tokenizer_digest,
        feature_schema_digest,
        calibration_digest,
    )
    assert len(header) == LYN1_HEADER_SIZE

    buf = bytearray(total_bytes)
    buf[0:LYN1_HEADER_SIZE] = header
    pos = LYN1_HEADER_SIZE
    for ent in entries:
        buf[pos : pos + LYN1_ENTRY_SIZE] = ent
        pos += LYN1_ENTRY_SIZE
    for offset, raw in blobs:
        buf[offset : offset + len(raw)] = raw

    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "wb") as f:
        f.write(buf)
    return hashlib.sha256(buf).digest()


def read_lyn1_header_and_dir(path: str) -> Tuple[Dict[str, Any], Dict[str, Dict[str, Any]], bytes]:
    with open(path, "rb") as f:
        buf = f.read()
    if len(buf) < LYN1_HEADER_SIZE:
        raise ValueError("LYN1 file too short")
    (
        magic,
        major,
        minor,
        endian,
        n,
        total_bytes,
        ops_mask,
        right_keys,
        score_scale,
        tok_dig,
        feat_dig,
        cal_dig,
    ) = struct.unpack(LYN1_HEADER_FMT, buf[:LYN1_HEADER_SIZE])
    if magic != LYN1_MAGIC or endian != ENDIAN_MARKER or total_bytes != len(buf):
        raise ValueError("Invalid LYN1 header")
    header = {
        "major": major,
        "minor": minor,
        "num_tensors": n,
        "total_bytes": total_bytes,
        "ops_mask": ops_mask,
        "right_keys": right_keys,
        "score_scale": score_scale,
        "tokenizer_digest": tok_dig,
        "feature_schema_digest": feat_dig,
        "calibration_digest": cal_dig,
    }
    directory: Dict[str, Dict[str, Any]] = {}
    pos = LYN1_HEADER_SIZE
    for _ in range(n):
        raw_name, dtype_code, ndim, s0, s1, s2, s3, offset, nbytes = struct.unpack(
            LYN1_ENTRY_FMT, buf[pos : pos + LYN1_ENTRY_SIZE]
        )
        pos += LYN1_ENTRY_SIZE
        name = raw_name.split(b"\x00", 1)[0].decode("utf-8")
        if offset % 8 != 0 or offset + nbytes > total_bytes:
            raise ValueError(f"Invalid tensor span for {name}")
        shape = tuple([s0, s1, s2, s3][:ndim])
        directory[name] = {
            "dtype": dtype_code,
            "shape": shape,
            "offset": offset,
            "nbytes": nbytes,
            "data": buf[offset : offset + nbytes],
        }
    return header, directory, buf


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()
