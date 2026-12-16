#!/usr/bin/env python3
"""Export a JSON GBDT definition to the Rust ``TreeEnsemble`` binary format.

This tool intentionally uses only the Python standard library. It is the
training-side half of the model contract; ``crates/ranking/src/fast_rank.rs`` is
the runtime half. Both sides implement the same little-endian layout:

    magic b"LYGB"         4 bytes
    format version        u16
    feature schema        u16
    tree count            u16
    max depth             u8
    feature count         u16
    reserved               u8 (must be 0)
    [format 3 only: alpha f32, lambda f32, clamp f32]
    tree * { node count u16, node * 16 bytes }
    FNV-1a checksum       u32

A node is ``kind u8, default_left u8, feature u16, threshold f32,
left u16, right u16, weight f32`` (16 bytes, no padding).

JSON shape (node indices are local to each tree, root is 0)::

    {
      "feature_schema_version": 3,
      "score_mode": "neural_residual",
      "neural_residual": {"alpha": 0.75, "lambda": 0.5, "clamp": 2.0},
      "max_depth": 2,
      "feature_count": 148,
      "trees": [
        {"nodes": [
          {"kind": "internal", "feature": 62, "threshold": 0.5,
           "default_left": true, "left": 1, "right": 2},
          {"kind": "leaf", "weight": -0.5},
          {"kind": "leaf", "weight": 1.25}
        ]}
      ]
    }

Usage:
    python3 tools/ranking/export_gbdt.py model.json model.bin
    python3 tools/ranking/export_gbdt.py --check model.json model.bin
    python3 tools/ranking/export_gbdt.py --self-test
"""

from __future__ import annotations

import argparse
import json
import math
import struct
import sys
from pathlib import Path
from typing import Any

MAGIC = b"LYGB"
FORMAT_VERSION = 1
FORMAT_VERSION_RESIDUAL = 2
FORMAT_VERSION_NEURAL_RESIDUAL = 3
SUPPORTED_FORMAT_VERSIONS = (
    FORMAT_VERSION,
    FORMAT_VERSION_RESIDUAL,
    FORMAT_VERSION_NEURAL_RESIDUAL,
)
MIN_SUPPORTED_FEATURE_SCHEMA_VERSION = 2
FEATURE_SCHEMA_VERSION = 3
SCHEMA_V2_MAX_FEATURES = 132
MAX_TREES = 128
MAX_DEPTH = 6
MAX_FEATURES = 148
NEURAL_RESIDUAL_ALPHA_MAX = 4.0
NEURAL_RESIDUAL_LAMBDA_MAX = 4.0
NEURAL_RESIDUAL_CLAMP_MAX = 16.0
NEURAL_RESIDUAL_PARAMS = struct.Struct("<fff")
MAX_NODES_PER_TREE = (1 << (MAX_DEPTH + 1)) - 1
NODE_BYTES = 16
HEADER_BYTES = 14
FNV_OFFSET_BASIS = 0x811C9DC5
FNV_PRIME = 0x01000193
NODE_HEADER = struct.Struct("<BBHfHHf")
FILE_HEADER = struct.Struct("<4sHHHBHB")

HERE = Path(__file__).resolve().parent
FIXTURE_JSON = HERE / "fixtures" / "tiny_gbdt.json"
FIXTURE_BIN = HERE / "fixtures" / "tiny_gbdt.bin"


class ExportError(ValueError):
    """The JSON model or encoded bytes violate the export contract."""


def fnv1a_32(data: bytes) -> int:
    """32-bit FNV-1a, identical to Rust ``fnv1a_32``."""
    value = FNV_OFFSET_BASIS
    for byte in data:
        value ^= byte
        value = (value * FNV_PRIME) & 0xFFFFFFFF
    return value


def _integer(value: Any, name: str, minimum: int | None = None,
             maximum: int | None = None) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ExportError(f"{name} must be an integer")
    if minimum is not None and value < minimum:
        raise ExportError(f"{name} {value} is below {minimum}")
    if maximum is not None and value > maximum:
        raise ExportError(f"{name} {value} is above {maximum}")
    return value


def _finite(value: Any, name: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ExportError(f"{name} must be a number")
    result = float(value)
    if not math.isfinite(result):
        raise ExportError(f"{name} must be finite")
    return result


def _boolean(value: Any, name: str) -> bool:
    if not isinstance(value, bool):
        raise ExportError(f"{name} must be a boolean")
    return value


def _max_features_for_schema(schema: int) -> int:
    if schema == MIN_SUPPORTED_FEATURE_SCHEMA_VERSION:
        return SCHEMA_V2_MAX_FEATURES
    if schema == FEATURE_SCHEMA_VERSION:
        return MAX_FEATURES
    raise ExportError(
        f"feature_schema_version {schema} is not supported "
        f"({MIN_SUPPORTED_FEATURE_SCHEMA_VERSION} or {FEATURE_SCHEMA_VERSION})"
    )


def _neural_residual_params(value: Any) -> tuple[float, float, float]:
    if not isinstance(value, dict):
        raise ExportError("neural_residual must be an object")
    alpha = _finite(value.get("alpha"), "neural_residual.alpha")
    lambda_ = _finite(value.get("lambda"), "neural_residual.lambda")
    clamp = _finite(value.get("clamp"), "neural_residual.clamp")
    if not 0.0 <= alpha <= NEURAL_RESIDUAL_ALPHA_MAX:
        raise ExportError(
            f"neural_residual.alpha {alpha} is outside "
            f"[0, {NEURAL_RESIDUAL_ALPHA_MAX}]"
        )
    if not 0.0 <= lambda_ <= NEURAL_RESIDUAL_LAMBDA_MAX:
        raise ExportError(
            f"neural_residual.lambda {lambda_} is outside "
            f"[0, {NEURAL_RESIDUAL_LAMBDA_MAX}]"
        )
    if not 0.0 < clamp <= NEURAL_RESIDUAL_CLAMP_MAX:
        raise ExportError(
            f"neural_residual.clamp {clamp} is outside "
            f"(0, {NEURAL_RESIDUAL_CLAMP_MAX}]"
        )
    return alpha, lambda_, clamp


def _node_kind(value: Any, name: str) -> str:
    if value in (0, "internal"):
        return "internal"
    if value in (1, "leaf"):
        return "leaf"
    raise ExportError(f"{name} must be 'internal'/'leaf' or 0/1")


def _validate_tree(
    nodes: list[dict[str, Any]],
    tree_index: int,
    max_depth: int,
    feature_count: int,
) -> list[dict[str, Any]]:
    if not nodes:
        raise ExportError(f"tree {tree_index} has no nodes")
    if len(nodes) > MAX_NODES_PER_TREE:
        raise ExportError(
            f"tree {tree_index} has {len(nodes)} nodes, max {MAX_NODES_PER_TREE}"
        )
    parsed = []
    for node_index, raw in enumerate(nodes):
        if not isinstance(raw, dict):
            raise ExportError(f"tree {tree_index} node {node_index} must be an object")
        kind = _node_kind(raw.get("kind"), f"tree {tree_index} node {node_index} kind")
        if kind == "internal":
            feature = _integer(
                raw.get("feature"),
                f"tree {tree_index} node {node_index} feature",
                0,
                feature_count - 1,
            )
            threshold = _finite(
                raw.get("threshold"),
                f"tree {tree_index} node {node_index} threshold",
            )
            default_left = _boolean(
                raw.get("default_left", False),
                f"tree {tree_index} node {node_index} default_left",
            )
            left = _integer(
                raw.get("left"),
                f"tree {tree_index} node {node_index} left",
                0,
                len(nodes) - 1,
            )
            right = _integer(
                raw.get("right"),
                f"tree {tree_index} node {node_index} right",
                0,
                len(nodes) - 1,
            )
            parsed.append(
                {
                    "kind": 0,
                    "default_left": int(default_left),
                    "feature": feature,
                    "threshold": threshold,
                    "left": left,
                    "right": right,
                    "weight": 0.0,
                }
            )
        else:
            weight = _finite(
                raw.get("weight"),
                f"tree {tree_index} node {node_index} weight",
            )
            parsed.append(
                {
                    "kind": 1,
                    "default_left": 0,
                    "feature": 0,
                    "threshold": 0.0,
                    "left": 0,
                    "right": 0,
                    "weight": weight,
                }
            )

    visited: set[int] = set()
    stack = [(0, 0)]
    while stack:
        index, depth = stack.pop()
        if index in visited:
            raise ExportError(f"tree {tree_index} node {index} is reached more than once")
        visited.add(index)
        if depth > max_depth:
            raise ExportError(
                f"tree {tree_index} node {index} depth {depth} exceeds {max_depth}"
            )
        node = parsed[index]
        if node["kind"] == 0:
            stack.append((node["right"], depth + 1))
            stack.append((node["left"], depth + 1))
    if len(visited) != len(parsed):
        missing = next(index for index in range(len(parsed)) if index not in visited)
        raise ExportError(f"tree {tree_index} node {missing} is unreachable")
    return parsed


def encode_model(model: dict[str, Any]) -> bytes:
    """Validate a JSON model and return its canonical binary encoding."""
    if not isinstance(model, dict):
        raise ExportError("model must be an object")
    schema = _integer(
        model.get("feature_schema_version", FEATURE_SCHEMA_VERSION),
        "feature_schema_version",
        0,
        0xFFFF,
    )
    max_schema_features = _max_features_for_schema(schema)
    max_depth = _integer(model.get("max_depth"), "max_depth", 1, MAX_DEPTH)
    feature_count = _integer(
        model.get("feature_count"), "feature_count", 1, max_schema_features
    )
    trees = model.get("trees")
    if not isinstance(trees, list):
        raise ExportError("trees must be a list")
    if not 1 <= len(trees) <= MAX_TREES:
        raise ExportError(f"tree count {len(trees)} is outside 1..={MAX_TREES}")

    encoded_trees: list[list[dict[str, Any]]] = []
    for tree_index, tree in enumerate(trees):
        if isinstance(tree, dict):
            nodes = tree.get("nodes")
        else:
            nodes = tree
        if not isinstance(nodes, list):
            raise ExportError(f"tree {tree_index} nodes must be a list")
        encoded_trees.append(
            _validate_tree(nodes, tree_index, max_depth, feature_count)
        )

    score_mode = model.get("score_mode")
    declared_format = model.get("format_version")
    if score_mode is None:
        if declared_format is None:
            score_mode = "absolute"
        else:
            format_version = _integer(
                declared_format,
                "format_version",
                0,
                0xFFFF,
            )
            score_mode = {
                FORMAT_VERSION: "absolute",
                FORMAT_VERSION_RESIDUAL: "residual",
                FORMAT_VERSION_NEURAL_RESIDUAL: "neural_residual",
            }.get(format_version)
            if score_mode is None:
                raise ExportError(f"unsupported format_version {format_version}")
    if score_mode == "absolute":
        format_version = FORMAT_VERSION
    elif score_mode == "residual":
        format_version = FORMAT_VERSION_RESIDUAL
    elif score_mode == "neural_residual":
        format_version = FORMAT_VERSION_NEURAL_RESIDUAL
    else:
        raise ExportError(
            f"score_mode {score_mode!r} must be 'absolute', 'residual', "
            "or 'neural_residual'"
        )
    if declared_format is not None:
        declared = _integer(declared_format, "format_version", 0, 0xFFFF)
        if declared != format_version:
            raise ExportError(
                f"format_version {declared} conflicts with score_mode "
                f"{score_mode!r} ({format_version})"
            )

    neural_params = None
    if format_version == FORMAT_VERSION_NEURAL_RESIDUAL:
        neural_params = _neural_residual_params(model.get("neural_residual"))

    body = bytearray()
    body += FILE_HEADER.pack(
        MAGIC,
        format_version,
        schema,
        len(encoded_trees),
        max_depth,
        feature_count,
        0,
    )
    if neural_params is not None:
        body += NEURAL_RESIDUAL_PARAMS.pack(*neural_params)
    for tree in encoded_trees:
        body += struct.pack("<H", len(tree))
        for node in tree:
            body += NODE_HEADER.pack(
                node["kind"],
                node["default_left"],
                node["feature"],
                node["threshold"],
                node["left"],
                node["right"],
                node["weight"],
            )
    checksum = fnv1a_32(bytes(body))
    body += struct.pack("<I", checksum)
    return bytes(body)


def check_encoded(data: bytes) -> dict[str, int]:
    """Minimal independent validator for an encoded model.

    Returns a small summary. Raises :class:`ExportError` for any structural,
    version, range, or checksum problem.
    """
    if len(data) < HEADER_BYTES + 4:
        raise ExportError(
            f"model is truncated: needs {HEADER_BYTES + 4} bytes, has {len(data)}"
        )
    magic, format_version, schema, tree_count, max_depth, feature_count, reserved = (
        FILE_HEADER.unpack_from(data, 0)
    )
    if magic != MAGIC:
        raise ExportError(f"bad magic {magic!r}")
    if format_version not in SUPPORTED_FORMAT_VERSIONS:
        raise ExportError(f"unsupported format {format_version}")
    max_schema_features = _max_features_for_schema(schema)
    if reserved != 0:
        raise ExportError(f"reserved header byte is {reserved}, not 0")
    data_len = len(data) - 4
    stored = struct.unpack_from("<I", data, data_len)[0]
    actual = fnv1a_32(data[:data_len])
    if stored != actual:
        raise ExportError(f"checksum {stored:#010x} does not match {actual:#010x}")
    if not 1 <= tree_count <= MAX_TREES:
        raise ExportError(f"tree count {tree_count} is outside 1..={MAX_TREES}")
    if not 1 <= max_depth <= MAX_DEPTH:
        raise ExportError(f"max depth {max_depth} is outside 1..={MAX_DEPTH}")
    if not 1 <= feature_count <= max_schema_features:
        raise ExportError(
            f"feature count {feature_count} is outside 1..={max_schema_features}"
        )

    cursor = HEADER_BYTES
    if format_version == FORMAT_VERSION_NEURAL_RESIDUAL:
        if data_len - cursor < NEURAL_RESIDUAL_PARAMS.size:
            raise ExportError("neural residual parameter block is truncated")
        alpha, lambda_, clamp = NEURAL_RESIDUAL_PARAMS.unpack_from(data, cursor)
        _neural_residual_params(
            {"alpha": alpha, "lambda": lambda_, "clamp": clamp}
        )
        cursor += NEURAL_RESIDUAL_PARAMS.size
    for tree_index in range(tree_count):
        if data_len - cursor < 2:
            raise ExportError(f"tree {tree_index} node count is truncated")
        node_count = struct.unpack_from("<H", data, cursor)[0]
        cursor += 2
        if not 1 <= node_count <= MAX_NODES_PER_TREE:
            raise ExportError(
                f"tree {tree_index} node count {node_count} is outside "
                f"1..={MAX_NODES_PER_TREE}"
            )
        if cursor + node_count * NODE_BYTES > data_len:
            raise ExportError(f"tree {tree_index} nodes are truncated")
        nodes = []
        for node_index in range(node_count):
            kind, default_left, feature, threshold, left, right, weight = (
                NODE_HEADER.unpack_from(data, cursor)
            )
            cursor += NODE_BYTES
            if kind not in (0, 1):
                raise ExportError(f"tree {tree_index} node {node_index} kind {kind}")
            if default_left not in (0, 1):
                raise ExportError(
                    f"tree {tree_index} node {node_index} default_left {default_left}"
                )
            if not math.isfinite(threshold):
                raise ExportError(
                    f"tree {tree_index} node {node_index} threshold is not finite"
                )
            if not math.isfinite(weight):
                raise ExportError(
                    f"tree {tree_index} node {node_index} weight is not finite"
                )
            if kind == 0 and feature >= feature_count:
                raise ExportError(
                    f"tree {tree_index} node {node_index} feature {feature} "
                    f"is outside 0..{feature_count}"
                )
            nodes.append((kind, feature, left, right))
        visited: set[int] = set()
        stack = [(0, 0)]
        while stack:
            index, depth = stack.pop()
            if index >= node_count:
                raise ExportError(f"tree {tree_index} child {index} is out of range")
            if index in visited:
                raise ExportError(
                    f"tree {tree_index} node {index} is reached more than once"
                )
            visited.add(index)
            if depth > max_depth:
                raise ExportError(
                    f"tree {tree_index} node {index} depth {depth} exceeds {max_depth}"
                )
            kind, _, left, right = nodes[index]
            if kind == 0:
                stack.append((right, depth + 1))
                stack.append((left, depth + 1))
        if len(visited) != node_count:
            missing = next(index for index in range(node_count) if index not in visited)
            raise ExportError(f"tree {tree_index} node {missing} is unreachable")
    if cursor != data_len:
        raise ExportError(f"{data_len - cursor} trailing bytes")
    summary: dict[str, Any] = {
        "format_version": format_version,
        "feature_schema_version": schema,
        "tree_count": tree_count,
        "max_depth": max_depth,
        "feature_count": feature_count,
        "checksum": stored,
    }
    if format_version == FORMAT_VERSION_NEURAL_RESIDUAL:
        summary["neural_residual"] = {
            "alpha": alpha,
            "lambda": lambda_,
            "clamp": clamp,
        }
    return summary


def load_model(path: Path) -> dict[str, Any]:
    try:
        with path.open("r", encoding="utf-8") as handle:
            return json.load(handle)
    except json.JSONDecodeError as error:
        raise ExportError(f"{path}: invalid JSON: {error}") from error


def _expect_error(label: str, function: Any) -> None:
    try:
        function()
    except ExportError:
        return
    raise ExportError(f"self-test: {label} should have been rejected")


def self_test() -> None:
    model = load_model(FIXTURE_JSON)
    encoded = encode_model(model)
    expected = FIXTURE_BIN.read_bytes()
    if encoded != expected:
        raise ExportError(
            "self-test: encoder output differs from fixtures/tiny_gbdt.bin"
        )
    summary = check_encoded(expected)
    if summary["tree_count"] != 2:
        raise ExportError("self-test: unexpected fixture tree count")
    if summary["feature_schema_version"] != MIN_SUPPORTED_FEATURE_SCHEMA_VERSION:
        raise ExportError("self-test: unexpected fixture schema")
    if summary["checksum"] != fnv1a_32(expected[:-4]):
        raise ExportError("self-test: FNV-1a mismatch")

    # Minimal decoder rejects corruption and contract violations.
    _expect_error("bad magic", lambda: check_encoded(b"XXXX" + expected[4:]))
    bad_format = bytearray(expected)
    bad_format[4:6] = struct.pack("<H", 99)
    _expect_error("bad format", lambda: check_encoded(bytes(bad_format)))
    bad_schema = bytearray(expected)
    bad_schema[6:8] = struct.pack("<H", FEATURE_SCHEMA_VERSION + 1)
    _expect_error("bad schema", lambda: check_encoded(bytes(bad_schema)))
    bad_checksum = bytearray(expected)
    bad_checksum[-1] ^= 0xFF
    _expect_error("bad checksum", lambda: check_encoded(bytes(bad_checksum)))
    _expect_error("truncated", lambda: check_encoded(expected[:-1]))

    bad_kind = bytearray(expected)
    bad_kind[HEADER_BYTES + 2] = 9
    bad_kind[-4:] = struct.pack("<I", fnv1a_32(bytes(bad_kind[:-4])))
    _expect_error("bad node kind", lambda: check_encoded(bytes(bad_kind)))

    _expect_error(
        "too many trees",
        lambda: encode_model(
            {
                "feature_schema_version": FEATURE_SCHEMA_VERSION,
                "max_depth": 1,
                "feature_count": 1,
                "trees": [[{"kind": "leaf", "weight": 0.0}]] * (MAX_TREES + 1),
            }
        ),
    )
    _expect_error(
        "too deep",
        lambda: encode_model(
            {
                "feature_schema_version": FEATURE_SCHEMA_VERSION,
                "max_depth": MAX_DEPTH + 1,
                "feature_count": 1,
                "trees": [[{"kind": "leaf", "weight": 0.0}]],
            }
        ),
    )
    _expect_error(
        "too many features",
        lambda: encode_model(
            {
                "feature_schema_version": FEATURE_SCHEMA_VERSION,
                "max_depth": 1,
                "feature_count": MAX_FEATURES + 1,
                "trees": [[{"kind": "leaf", "weight": 0.0}]],
            }
        ),
    )
    _expect_error(
        "non-finite weight",
        lambda: encode_model(
            {
                "feature_schema_version": FEATURE_SCHEMA_VERSION,
                "max_depth": 1,
                "feature_count": 1,
                "trees": [[{"kind": "leaf", "weight": float("nan")}]],
            }
        ),
    )
    _expect_error(
        "feature out of range",
        lambda: encode_model(
            {
                "feature_schema_version": FEATURE_SCHEMA_VERSION,
                "max_depth": 1,
                "feature_count": 8,
                "trees": [
                    [
                        {
                            "kind": "internal",
                            "feature": 8,
                            "threshold": 0.0,
                            "default_left": True,
                            "left": 1,
                            "right": 2,
                        },
                        {"kind": "leaf", "weight": 0.0},
                        {"kind": "leaf", "weight": 0.0},
                    ]
                ],
            }
        ),
    )

    # Format v2 残差往返(保持既有 Schema v2 资产契约)。
    residual_model = {
        "score_mode": "residual",
        "feature_schema_version": MIN_SUPPORTED_FEATURE_SCHEMA_VERSION,
        "max_depth": 1,
        "feature_count": SCHEMA_V2_MAX_FEATURES,
        "trees": [
            [
                {
                    "kind": "internal",
                    "feature": SCHEMA_V2_MAX_FEATURES - 1,
                    "threshold": 0.0,
                    "default_left": True,
                    "left": 1,
                    "right": 2,
                },
                {"kind": "leaf", "weight": -0.5},
                {"kind": "leaf", "weight": 0.5},
            ]
        ],
    }
    residual_bytes = encode_model(residual_model)
    residual_summary = check_encoded(residual_bytes)
    assert residual_summary["format_version"] == FORMAT_VERSION_RESIDUAL
    assert residual_summary["feature_schema_version"] == 2
    assert encode_model(residual_model) == residual_bytes

    # Schema v3 / Format v3 往返:148 特征 + 12 字节参数块。
    neural_model = {
        "score_mode": "neural_residual",
        "feature_schema_version": FEATURE_SCHEMA_VERSION,
        "max_depth": 1,
        "feature_count": MAX_FEATURES,
        "neural_residual": {"alpha": 0.75, "lambda": 0.5, "clamp": 2.0},
        "trees": [
            [
                {
                    "kind": "internal",
                    "feature": MAX_FEATURES - 1,
                    "threshold": 0.0,
                    "default_left": True,
                    "left": 1,
                    "right": 2,
                },
                {"kind": "leaf", "weight": -0.5},
                {"kind": "leaf", "weight": 0.5},
            ]
        ],
    }
    neural_bytes = encode_model(neural_model)
    neural_summary = check_encoded(neural_bytes)
    assert neural_summary["format_version"] == FORMAT_VERSION_NEURAL_RESIDUAL
    assert neural_summary["feature_schema_version"] == FEATURE_SCHEMA_VERSION
    assert neural_summary["feature_count"] == MAX_FEATURES
    assert neural_summary["neural_residual"] == {
        "alpha": 0.75,
        "lambda": 0.5,
        "clamp": 2.0,
    }
    # 校验和覆盖参数块。
    bad_param = bytearray(neural_bytes)
    bad_param[HEADER_BYTES : HEADER_BYTES + 4] = struct.pack("<f", float("nan"))
    _expect_error("bad neural alpha", lambda: check_encoded(bytes(bad_param)))
    bad_param_checksum = bytearray(neural_bytes)
    bad_param_checksum[HEADER_BYTES : HEADER_BYTES + 4] = struct.pack("<f", 4.5)
    bad_param_checksum[-4:] = struct.pack(
        "<I", fnv1a_32(bytes(bad_param_checksum[:-4]))
    )
    _expect_error(
        "out of range neural alpha",
        lambda: check_encoded(bytes(bad_param_checksum)),
    )

    # Schema v2 不能声明超过 132 个特征;Schema v3 可以到 148。
    _expect_error(
        "schema v2 too many features",
        lambda: encode_model(
            {
                "score_mode": "residual",
                "feature_schema_version": 2,
                "max_depth": 1,
                "feature_count": SCHEMA_V2_MAX_FEATURES + 1,
                "trees": [[{"kind": "leaf", "weight": 0.0}]],
            }
        ),
    )
    _expect_error(
        "schema v3 too many features",
        lambda: encode_model(
            {
                "feature_schema_version": FEATURE_SCHEMA_VERSION,
                "max_depth": 1,
                "feature_count": MAX_FEATURES + 1,
                "trees": [[{"kind": "leaf", "weight": 0.0}]],
            }
        ),
    )
    for invalid in (
        {"alpha": -0.1, "lambda": 0.5, "clamp": 2.0},
        {"alpha": 0.5, "lambda": 4.1, "clamp": 2.0},
        {"alpha": 0.5, "lambda": 0.5, "clamp": 0.0},
        {"alpha": 0.5, "lambda": 0.5, "clamp": 16.1},
        {"alpha": float("nan"), "lambda": 0.5, "clamp": 2.0},
    ):
        _expect_error(
            "invalid neural residual params",
            lambda invalid=invalid: encode_model(
                {
                    **neural_model,
                    "neural_residual": invalid,
                }
            ),
        )
    print(
        "self-test ok: "
        f"{len(expected)} bytes fixture + {len(neural_bytes)} bytes v3, "
        f"{summary['tree_count']} fixture trees, "
        f"schema {summary['feature_schema_version']} fixture / "
        f"{neural_summary['feature_schema_version']} v3, "
        f"fnv1a {summary['checksum']:#010x}"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Export a JSON GBDT to the Rust TreeEnsemble format."
    )
    parser.add_argument("input", nargs="?", type=Path, help="JSON model path")
    parser.add_argument("output", nargs="?", type=Path, help="binary output path")
    parser.add_argument(
        "--check",
        action="store_true",
        help="encode JSON and compare with an existing binary instead of writing",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="validate the shared fixture and encoder/decoder contract",
    )
    args = parser.parse_args(argv)

    try:
        if args.self_test:
            if args.input is not None or args.output is not None:
                parser.error("--self-test does not accept input/output paths")
            self_test()
            return 0
        if args.input is None or args.output is None:
            parser.error("input and output are required unless --self-test is used")
        encoded = encode_model(load_model(args.input))
        if args.check:
            existing = args.output.read_bytes()
            if existing != encoded:
                raise ExportError(
                    f"{args.output}: binary does not match the JSON definition"
                )
            summary = check_encoded(existing)
            print(
                f"check ok: {args.output} ({len(existing)} bytes, "
                f"{summary['tree_count']} trees)"
            )
            return 0
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(encoded)
        summary = check_encoded(encoded)
        print(
            f"exported {args.output}: {len(encoded)} bytes, "
            f"{summary['tree_count']} trees, fnv1a {summary['checksum']:#010x}"
        )
        return 0
    except (ExportError, OSError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
