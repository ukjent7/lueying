#!/usr/bin/env python3
"""Export deterministic *tiny* AR rerank models in the exact packing the Rust runtime reads.

This tool has one job: produce small, byte-legal ``lueying-rerank-packed-v1`` files whose
weights are meaningless but whose **storage format, quantization and tensor geometry** are
identical to the production AR model, so that a latency probe measures the same kernels on
a smaller shape instead of a different code path.

Contract sources (read these before changing anything here):

* ``crates/rerank/src/lm/weights.rs`` — the safetensors reader. It rejects unknown dtypes,
  requires ``{name}.scale`` for ``I8`` tensors, requires ``{name}.int4.scales`` (and an
  optional ``{name}.int4.zeros``) for ``U8`` tensors suffixed ``.int4``, and derives the
  int4 group count from the packed width: ``groups = shape[1] * 2 / 64``.
* ``crates/rerank/src/lm/math.rs`` — the kernels. ``dequant4_*`` and ``dot4_row`` walk a
  row as ``groups = width / group_size`` groups of ``group_size = 64`` nibble pairs, so a
  matrix whose **input width is not a multiple of 64 cannot be stored as group-64 int4**:
  the trailing columns would be decoded as zeros and the dot product would silently skip
  them. ``--quant auto`` therefore uses int4 only where the width divides by 64 and falls
  back to the production per-row int8 layout (the one ``tok.weight`` uses) elsewhere.
* ``crates/rerank/src/lm/model.rs`` — the geometry the loader checks: ``n_embd % n_head ==
  0``, the FFN width is exactly ``4 * n_embd``, ``pos.weight`` is ``[context, n_embd]``,
  ``tok.weight`` is ``[vocab, n_embd]`` with one scale per vocabulary row.

Everything is deterministic: each tensor is drawn from a generator whose stream is derived
from ``blake2b(tag | shape | seed)``, so the same seed and geometry produce the same file
on any machine, and a shape change cannot silently re-use another tensor's numbers.

Usage::

    python3 tools/ranking/export_tiny_ar.py                       # both presets, default dir
    python3 tools/ranking/export_tiny_ar.py --out /tmp/x.safetensors --layers 3 --embd 128

The weights are synthetic. They are *not* trained on any corpus and must never be shipped as
a product model; the ``attribution`` field says so inside the file.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import struct
import sys
from pathlib import Path

import numpy as np

# The production AR model: the vocab, the metadata spelling and the quantization choices are
# copied from it so a probe can compare the two files without a second convention.
PRODUCTION_MODEL = Path(
    "/home/kk/lueying-ime/lueying/data/rerank/rerank-unified.safetensors"
)
DEFAULT_OUT_DIR = Path("/tmp/lueying-pi03a-out")

PACKED_FORMAT = "lueying-rerank-packed-v1"
GROUP_SIZE = 64
# Two's-complement 4-bit range used by the symmetric kernel: -8 .. 7.
INT4_MIN, INT4_MAX = -8, 7
INT8_MAX = 127

ATTRIBUTION = (
    "Synthetic weights from tools/ranking/export_tiny_ar.py (deterministic pseudo-random "
    "initialisation, seed={seed}). Not trained on any corpus; latency probe only."
)


def read_safetensors_header(path: Path) -> dict:
    """Header JSON of an existing safetensors file, metadata included."""
    with open(path, "rb") as handle:
        raw = handle.read(8)
        if len(raw) != 8:
            raise SystemExit(f"{path}: not a safetensors file")
        length = struct.unpack("<Q", raw)[0]
        header = handle.read(length)
    return json.loads(header)


def production_vocab(path: Path) -> list[str]:
    """The 12,288-entry vocabulary exactly as the production file stores it."""
    metadata = read_safetensors_header(path).get("__metadata__", {})
    if "vocab" not in metadata:
        raise SystemExit(f"{path}: no vocab metadata")
    vocab = json.loads(metadata["vocab"])
    if not isinstance(vocab, list) or not all(isinstance(token, str) for token in vocab):
        raise SystemExit(f"{path}: vocab is not a list of strings")
    return vocab


def generator(tag: str, shape: tuple[int, ...], seed: int) -> np.random.Generator:
    """A generator whose stream depends only on tag, shape and seed."""
    key = f"{tag}|{'x'.join(str(dimension) for dimension in shape)}|{seed}".encode()
    digest = hashlib.blake2b(key, digest_size=8).digest()
    return np.random.default_rng(int.from_bytes(digest, "little"))


def normal(tag: str, shape: tuple[int, ...], seed: int, std: float) -> np.ndarray:
    values = generator(tag, shape, seed).standard_normal(shape, dtype=np.float32)
    # Truncating at 3 sigma keeps every tensor in the range a trained model actually shows,
    # which matters here because the quantiser's scale search is sensitive to one outlier.
    return np.clip(values, -3.0, 3.0) * np.float32(std)


def _pack_nibbles(signed: np.ndarray) -> np.ndarray:
    """Two's-complement nibbles, low nibble first: byte i holds value[2i] then value[2i+1]."""
    nibbles = signed.astype(np.uint8) & 0x0F
    low = nibbles[:, 0::2]
    high = nibbles[:, 1::2]
    return (low | (high << 4)).astype(np.uint8)


def quantize_int4_group64(matrix: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Symmetric group-64 int4 with an MSE-optimal per-group scale, stored as f16.

    ``matrix`` is ``[rows, columns]`` with ``columns % 64 == 0``. Returns the packed bytes
    ``[rows, columns // 2]`` and the scales ``[rows, columns // 64]``. The scale that ends up
    in the file is rounded to f16 *before* the values are chosen, so the kernel decoding it
    reproduces exactly the numbers this function measured.
    """
    rows, columns = matrix.shape
    if columns % GROUP_SIZE:
        raise ValueError(f"int4 group-64 needs a width multiple of 64, got {columns}")
    groups = columns // GROUP_SIZE
    flat = matrix.reshape(rows * groups, GROUP_SIZE)
    magnitude = np.abs(flat).max(axis=1)
    # A candidate set rather than one formula: the truncator's optimum is not the amplitude
    # divided by a fixed number, and picking per group by measured error is the whole point
    # of "mse-optimal". The last candidate is a couple of refinement steps from the first.
    candidates = [magnitude / 7.0, magnitude / 7.5, magnitude / 8.0]
    refined = np.where(magnitude > 0, magnitude / 7.0, 1.0).astype(np.float32)
    for _ in range(4):
        quantised = np.clip(np.round(flat / refined[:, None]), INT4_MIN, INT4_MAX)
        denominator = (quantised * quantised).sum(axis=1)
        proposed = np.where(
            denominator > 0,
            (flat * quantised).sum(axis=1) / np.maximum(denominator, 1e-30),
            refined,
        )
        refined = np.where(proposed > 0, proposed, refined).astype(np.float32)
    candidates.append(refined)

    best_error = np.full(flat.shape[0], np.inf, dtype=np.float64)
    best_scale = np.ones(flat.shape[0], dtype=np.float32)
    best_values = np.zeros(flat.shape, dtype=np.int8)
    for candidate in candidates:
        scale = np.where(magnitude > 0, candidate, 0.0).astype(np.float16).astype(np.float32)
        safe = np.where(scale > 0, scale, 1.0)
        values = np.clip(np.round(flat / safe[:, None]), INT4_MIN, INT4_MAX)
        error = ((flat - safe[:, None] * values) ** 2).sum(axis=1).astype(np.float64)
        better = error < best_error
        best_error = np.where(better, error, best_error)
        best_scale = np.where(better, scale, best_scale)
        best_values[better] = values[better].astype(np.int8)

    packed = _pack_nibbles(best_values.reshape(rows * groups, GROUP_SIZE))
    return packed.reshape(rows, columns // 2), best_scale.reshape(rows, groups).astype(np.float16)


def quantize_int8_row(matrix: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """The per-output-row symmetric int8 layout ``tok.weight`` uses in production."""
    magnitude = np.abs(matrix).max(axis=1)
    scale = np.where(magnitude > 0, magnitude / INT8_MAX, 1.0).astype(np.float32)
    values = np.clip(np.round(matrix / scale[:, None]), -INT8_MAX, INT8_MAX).astype(np.int8)
    return values, scale


def tensor_mode(quant: str, name: str) -> str:
    """The storage for one weight matrix under a named quantization scheme.

    ``auto`` is the production layout: int4 wherever the group-64 kernel can address every
    column, per-row int8 for ``tok`` and for any width that is not a multiple of 64. Because
    that decision depends on ``n_embd``, an ``auto`` export of 160-wide and 192-wide models
    ends up in *different* formats: 192/64 == 3, so every block matrix becomes int4. That
    confounds width with precision, so ``b_compat`` pins the *4L x 160* layout explicitly --
    ``qkv``/``proj``/``fc`` per-row int8, ``out`` group-64 int4, ``tok`` per-row int8 --
    whatever the width is. Comparing 160``auto`` against 192``b_compat`` then isolates width.
    """
    if quant == "b_compat":
        return "int4" if name.endswith(".out.weight") else "int8"
    if name == "tok.weight":
        return "int8" if quant == "auto" else quant
    return quant


def quantize_matrix(
    name: str, matrix: np.ndarray, mode: str
) -> tuple[dict[str, np.ndarray], list[str]]:
    """One weight matrix in the requested storage, plus the names it used."""
    mode = tensor_mode(mode, name)
    if mode == "f32":
        return {name: matrix.astype(np.float32)}, []
    if mode == "int4":
        packed, scales = quantize_int4_group64(matrix)
        return {f"{name}.int4": packed, f"{name}.int4.scales": scales}, []
    if mode == "int8":
        values, scales = quantize_int8_row(matrix)
        return {name: values, f"{name}.scale": scales}, []
    # auto: the production choice wherever the group-64 kernel can address every column.
    if matrix.shape[1] % GROUP_SIZE == 0:
        packed, scales = quantize_int4_group64(matrix)
        return {f"{name}.int4": packed, f"{name}.int4.scales": scales}, []
    values, scales = quantize_int8_row(matrix)
    return {name: values, f"{name}.scale": scales}, ["int8-fallback"]


def build_tensors(
    args: argparse.Namespace, vocab: list[str]
) -> tuple[dict, dict, dict, list[str]]:
    """Tensors, metadata, config and the list of int8 fallbacks for one model."""
    layers, embd, heads = args.layers, args.embd, args.heads
    ffn, context, seed = args.ffn, args.context, args.seed
    if embd % heads:
        raise SystemExit(f"--embd {embd} does not divide into --heads {heads}")
    if ffn != 4 * embd:
        raise SystemExit(
            f"--ffn {ffn}: the runtime hardcodes the FFN width to 4 * n_embd = {4 * embd} "
            "(crates/rerank/src/lm/model.rs, check_geometry)"
        )
    if args.context_chars > context:
        raise SystemExit(f"--context-chars {args.context_chars} exceeds --context {context}")

    tensors: dict[str, np.ndarray] = {}
    fallbacks: list[str] = []

    def add(name: str, matrix: np.ndarray, mode: str) -> None:
        produced, notes = quantize_matrix(name, matrix, mode)
        tensors.update(produced)
        fallbacks.extend(f"{name}:{note}" for note in notes)

    # Embeddings and the vocabulary projection. `tok.weight` doubles as the output projection,
    # which is why the production file quantizes it per row instead of in 64-wide groups: one
    # scale per vocabulary row is also what makes `dot_row` a single i8 dot product.
    add(
        "tok.weight",
        normal("tok.weight", (len(vocab), embd), seed, 0.02),
        "int8" if args.quant == "auto" else args.quant,
    )
    tensors["pos.weight"] = normal("pos.weight", (context, embd), seed, 0.01)
    tensors["ln_f.weight"] = np.ones(embd, dtype=np.float32)
    tensors["ln_f.bias"] = np.zeros(embd, dtype=np.float32)

    for layer in range(layers):
        prefix = f"blocks.{layer}"
        add(
            f"{prefix}.qkv.weight",
            normal(f"{prefix}.qkv", (3 * embd, embd), seed, 0.02),
            args.quant,
        )
        tensors[f"{prefix}.qkv.bias"] = np.zeros(3 * embd, dtype=np.float32)
        add(
            f"{prefix}.proj.weight",
            normal(f"{prefix}.proj", (embd, embd), seed, 0.02),
            args.quant,
        )
        tensors[f"{prefix}.proj.bias"] = np.zeros(embd, dtype=np.float32)
        add(
            f"{prefix}.fc.weight",
            normal(f"{prefix}.fc", (ffn, embd), seed, 0.02),
            args.quant,
        )
        tensors[f"{prefix}.fc.bias"] = np.zeros(ffn, dtype=np.float32)
        add(
            f"{prefix}.out.weight",
            normal(f"{prefix}.out", (embd, ffn), seed, 0.02),
            args.quant,
        )
        tensors[f"{prefix}.out.bias"] = np.zeros(embd, dtype=np.float32)
        for norm in ("ln1", "ln2"):
            tensors[f"{prefix}.{norm}.weight"] = np.ones(embd, dtype=np.float32)
            tensors[f"{prefix}.{norm}.bias"] = np.zeros(embd, dtype=np.float32)

    config = {
        "context": context,
        "context_chars": args.context_chars,
        "gelu_tanh": args.gelu_tanh,
        "n_embd": embd,
        "n_head": heads,
        "n_layer": layers,
        "self_normalized": args.self_normalized,
        "vocab": len(vocab),
    }
    if args.quant == "auto":
        if fallbacks:
            quantization = (
                "w4e8 mse-optimal group-64 int4 blocks + per-row int8 tok; "
                "per-row int8 on matrices whose width is not a multiple of 64 "
                f"({', '.join(fallbacks)})"
            )
        else:
            quantization = "w4e8 mse-optimal group-64 int4 blocks + per-row int8 tok"
    elif args.quant == "b_compat":
        quantization = (
            "per-row symmetric int8 qkv/proj/fc/tok + w4e8 mse-optimal group-64 int4 out "
            "(the 4L x 160 auto layout, pinned for cross-width comparison)"
        )
    elif args.quant == "int4":
        quantization = "w4e8 mse-optimal group-64 int4 blocks + per-row int8 tok"
    elif args.quant == "int8":
        quantization = "per-row symmetric int8, every matrix"
    else:
        quantization = "unquantized f32, every matrix"

    metadata = {
        "format": PACKED_FORMAT,
        "config": json.dumps(config, separators=(",", ":"), sort_keys=True),
        "vocab": json.dumps(vocab, separators=(",", ":"), ensure_ascii=False),
        "attribution": ATTRIBUTION.format(seed=seed),
        "license": args.license,
        "quantization": quantization,
        "stage": "synthetic-latency-probe",
    }
    return tensors, metadata, config, fallbacks


def parameter_count(config: dict) -> int:
    """Logical f32-equivalent parameters, counted the way ``SentenceModel`` stores them."""
    vocab, embd, layers, context = (
        config["vocab"],
        config["n_embd"],
        config["n_layer"],
        config["context"],
    )
    per_layer = 12 * embd * embd + 9 * embd + 4 * embd
    return vocab * embd + context * embd + layers * per_layer + 2 * embd


def verify(path: Path, config: dict, vocab: list[str]) -> list[str]:
    """Re-read the written file and hold it to the loader's contract, independently."""
    header = read_safetensors_header(path)
    metadata = header.pop("__metadata__", {})
    problems: list[str] = []

    def check(condition: bool, message: str) -> None:
        if not condition:
            problems.append(message)

    check(metadata.get("format") == PACKED_FORMAT, "format metadata")
    check(json.loads(metadata.get("config", "{}")) == config, "config metadata round-trip")
    check(json.loads(metadata.get("vocab", "[]")) == vocab, "vocab metadata round-trip")
    check(bool(metadata.get("quantization")), "quantization metadata")
    check(bool(metadata.get("attribution")), "attribution metadata")

    entries = {name: entry for name, entry in header.items()}
    embd, context = config["n_embd"], config["context"]
    expectations = [("tok.weight", None), ("pos.weight", ("F32", [context, embd]))]
    expectations.append(("ln_f.weight", ("F32", [embd])))
    expectations.append(("ln_f.bias", ("F32", [embd])))
    for layer in range(config["n_layer"]):
        prefix = f"blocks.{layer}"
        expectations.extend(
            [
                (f"{prefix}.qkv.bias", ("F32", [3 * embd])),
                (f"{prefix}.proj.bias", ("F32", [embd])),
                (f"{prefix}.fc.bias", ("F32", [4 * embd])),
                (f"{prefix}.out.bias", ("F32", [embd])),
            ]
        )
        for norm in ("ln1", "ln2"):
            expectations.append((f"{prefix}.{norm}.weight", ("F32", [embd])))
            expectations.append((f"{prefix}.{norm}.bias", ("F32", [embd])))
        for suffix, rows, columns in (
            ("qkv.weight", 3 * embd, embd),
            ("proj.weight", embd, embd),
            ("fc.weight", 4 * embd, embd),
            ("out.weight", embd, 4 * embd),
        ):
            stored = f"{prefix}.{suffix}"
            if f"{stored}.int4" in entries:
                entry = entries[f"{stored}.int4"]
                scales = entries.get(f"{stored}.int4.scales", {})
                check(
                    entry["dtype"] == "U8" and entry["shape"] == [rows, columns // 2],
                    f"{stored}.int4 shape/dtype",
                )
                check(
                    columns % GROUP_SIZE == 0
                    and scales.get("dtype") == "F16"
                    and scales.get("shape") == [rows, columns // GROUP_SIZE],
                    f"{stored}.int4.scales shape/dtype",
                )
            elif stored in entries:
                entry = entries[stored]
                scales = entries.get(f"{stored}.scale", {})
                check(
                    entry["dtype"] == "I8" and entry["shape"] == [rows, columns],
                    f"{stored} shape/dtype",
                )
                check(
                    scales.get("dtype") == "F32" and scales.get("shape") == [rows],
                    f"{stored}.scale shape/dtype",
                )
            else:
                problems.append(f"{stored}: missing")

    token_entry = entries.get("tok.weight", {})
    token_scale = entries.get("tok.weight.scale", {})
    check(
        token_entry.get("dtype") == "I8"
        and token_entry.get("shape") == [config["vocab"], embd],
        "tok.weight shape/dtype",
    )
    check(
        token_scale.get("dtype") == "F32"
        and token_scale.get("shape") == [config["vocab"]],
        "tok.weight.scale shape/dtype",
    )
    for name, wanted in expectations:
        entry = entries.get(name)
        if entry is None:
            problems.append(f"{name}: missing")
        elif wanted is not None:
            check(entry.get("dtype") == wanted[0], f"{name} dtype")
            check(entry.get("shape") == wanted[1], f"{name} shape")
    return problems


def export(args: argparse.Namespace, vocab: list[str], out: Path) -> dict:
    tensors, metadata, config, fallbacks = build_tensors(args, vocab)
    out.parent.mkdir(parents=True, exist_ok=True)
    from safetensors.numpy import save_file

    save_file(tensors, str(out), metadata=metadata)
    problems = verify(out, config, vocab)
    parameters = parameter_count(config)
    report = {
        "path": str(out),
        "bytes": out.stat().st_size,
        "parameters": parameters,
        "config": config,
        "quantization": metadata["quantization"],
        "int8_fallbacks": fallbacks,
        "tensors": len(tensors),
        "problems": problems,
    }
    print(f"\n== {out.name}")
    print(
        f"   layers={config['n_layer']} embd={config['n_embd']} heads={config['n_head']} "
        f"ffn={4 * config['n_embd']} context={config['context']} "
        f"context_chars={config['context_chars']} vocab={config['vocab']}"
    )
    print(
        f"   parameters={parameters:,} ({parameters / 1e6:.2f}M)  "
        f"bytes={report['bytes']:,} ({report['bytes'] / 1024 / 1024:.2f} MiB)  "
        f"tensors={report['tensors']}"
    )
    print(f"   quantization: {metadata['quantization']}")
    print(f"   format: {metadata['format']}  config: {metadata['config']}")
    print("   loader contract: " + ("PASS" if not problems else "FAIL " + "; ".join(problems)))
    if fallbacks:
        print(
            "   note: group-64 int4 addresses only whole 64-wide column groups; "
            f"{len(fallbacks)} matrix/matrices kept the per-row int8 layout instead."
        )
    return report


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Export deterministic tiny AR rerank models for latency probes.",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument("--layers", type=int, default=3)
    parser.add_argument("--embd", type=int, default=128)
    parser.add_argument("--heads", type=int, default=4)
    parser.add_argument("--ffn", type=int, default=0, help="0 means 4 * embd (the only legal value)")
    parser.add_argument("--context", type=int, default=256)
    parser.add_argument("--context-chars", type=int, default=64)
    parser.add_argument(
        "--self-normalized",
        nargs="?",
        const="on",
        default="on",
        choices=["on", "off"],
        help="skip the vocabulary log-softmax, as the production AR model does",
    )
    parser.add_argument(
        "--gelu-tanh",
        nargs="?",
        const="on",
        default="on",
        choices=["on", "off"],
    )
    parser.add_argument("--seed", type=int, default=20240613)
    parser.add_argument(
        "--quant",
        choices=["auto", "b_compat", "int4", "int8", "f32"],
        default="auto",
        help="auto = production layout (int4 group-64, int8 where the width forbids it); "
        "b_compat = the 4L x 160 auto layout pinned at any width "
        "(int8 qkv/proj/fc, group-64 int4 out, int8 tok)",
    )
    parser.add_argument("--license", default="Apache-2.0")
    parser.add_argument(
        "--vocab-from",
        type=Path,
        default=PRODUCTION_MODEL,
        help="safetensors file whose vocab metadata is copied verbatim",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=None,
        help="output file; without it both presets are written to the default directory",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=DEFAULT_OUT_DIR,
        help="directory used when --out is not given",
    )
    args = parser.parse_args(argv)
    args.self_normalized = args.self_normalized == "on"
    args.gelu_tanh = args.gelu_tanh == "on"
    args.ffn = args.ffn or 4 * args.embd
    return args


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    vocab = production_vocab(args.vocab_from)
    print(f"vocab: {len(vocab)} tokens from {args.vocab_from}")

    if args.out is not None:
        report = export(args, vocab, args.out)
        return 0 if not report["problems"] else 1

    presets = [
        ("tiny_a_3x128.safetensors", dict(layers=3, embd=128, heads=4)),
        ("tiny_b_4x160.safetensors", dict(layers=4, embd=160, heads=4)),
    ]
    total_problems = 0
    for filename, shape in presets:
        shape_args = argparse.Namespace(**vars(args))
        for key, value in shape.items():
            setattr(shape_args, key, value)
        shape_args.ffn = 4 * shape_args.embd
        report = export(shape_args, vocab, args.out_dir / filename)
        total_problems += len(report["problems"])

    # Keep the production json import local so a plain `export` run has no side effects.
    import json as _json

    index = {
        "out_dir": str(args.out_dir),
        "vocab_from": str(args.vocab_from),
        "presets": [name for name, _ in presets],
    }
    (args.out_dir / "export_index.json").write_text(
        _json.dumps(index, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return 0 if total_problems == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
