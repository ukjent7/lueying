#!/usr/bin/env python3
"""Build the synthetic edit corpus and export the Rust ``LYBD`` model format.

This tool is the training-side half of the Phase 8 contract; the runtime half
is ``crates/rerank/src/bidirectional.rs``. Both sides implement the same
little-endian layout:

    magic b"LYBD"                        4 bytes
    format version                        u32
    feature buckets                       u32
    interaction buckets                   u32
    vocabulary length                     u32
    segment bias x 5                      f32 * 5  (left,input,candidate,right,interaction)
    intent bias x 4                       f32 * 4  (continuation,insert,replace,local)
    vocabulary * { char scalar u32, bucket u32 }
    left feature weights                  f32 * feature buckets
    input feature weights                 f32 * feature buckets
    candidate feature weights             f32 * feature buckets
    right feature weights                 f32 * feature buckets
    left x right x candidate weights      f32 * interaction buckets
    intent head                           4 * 4 f32
    FNV-1a 64 checksum                    u64

Personal memory is *never* training data. Every input path and every source
declared in the data metadata must pass :func:`ensure_isolated`, which fails
closed for ``user.tsv`` / ``memory/`` / ``snapshots/`` / ``tombstones`` /
``%LOCALAPPDATA%/lueying`` / ``~/.local/share/lueying`` /
``LUEYING_MEMORY_DIR`` and friends. The metadata must additionally declare an
allowed licence source: ``licensed_corpus``, ``synthetic_edit`` or
``explicitly_authorized``.

JSON model shape (weights arrays may hold ints; they are checked as finite f32)::

    {
      "format_version": 1,
      "provenance": {"license": "synthetic_edit", "sources": ["synthetic:..."], ...},
      "feature_buckets": 16,
      "interaction_buckets": 12,
      "bias": {"left": 0.1, "input": 0.0, "candidate": 0.2,
               "right": 0.0, "interaction": 0.0},
      "intent_bias": [0.0, 0.5, 0.25, -0.5],
      "vocabulary": [["我", 3], ["们", 4], ...],       # sorted by scalar
      "weights": {
        "left": [...], "input": [...], "candidate": [...], "right": [...],
        "left_right": [...], "intent_head": [[...], [...], [...], [...]]
      },
      "sentences": [
        {"text": "我们今天下午开会",
         "keys": ["wo", "men", ...], "replacement": "见",
         "right_alternative": "已经很晚了", "homophone": "开慧",
         "english": "meeting", "english_right": "meeting is on Monday"}
      ],
      "samples": [ ... generated edit samples ... ]
    }

Usage:
    python3 tools/ranking/export_bidirectional.py model.json model.bin
    python3 tools/ranking/export_bidirectional.py --check model.json model.bin
    python3 tools/ranking/export_bidirectional.py --samples corpus.json --samples-out samples.json
    python3 tools/ranking/export_bidirectional.py --self-test
"""

from __future__ import annotations

import argparse
import json
import math
import os
import struct
import sys
from pathlib import Path
from typing import Any, Iterable

MAGIC = b"LYBD"
FORMAT_VERSION = 1
MAX_VOCABULARY = 8192
MAX_FEATURE_BUCKETS = 4096
MAX_INTERACTION_BUCKETS = 4096
INTENT_CLASSES = 4
INTENT_FEATURES = 4
CHECKSUM_BYTES = 8

FILE_HEADER = struct.Struct("<4sIIII5f4f")
VOCAB_ENTRY = struct.Struct("<II")
CHECKSUM = struct.Struct("<Q")

FNV_OFFSET = 0xCBF2_9CE4_8422_2325
FNV_PRIME = 0x0000_0100_0000_01B3

LICENSE_SOURCES = frozenset(
    {"licensed_corpus", "synthetic_edit", "explicitly_authorized"}
)
INTENTS = {
    "continuation": 0,
    "insert": 1,
    "replace_selection": 2,
    "local_completion": 3,
}
TASKS = (
    "sentence_start_fill",
    "mid_sentence_insert",
    "selection_replace",
    "counterfactual_right",
)

HERE = Path(__file__).resolve().parent
FIXTURE_JSON = HERE / "fixtures" / "tiny_bidirectional.json"
FIXTURE_BIN = HERE / "fixtures" / "tiny_bidirectional.bin"

# --- Personal-memory isolation -------------------------------------------------
#
# Hard, code-level gate: these names never reach a general-purpose model. The
# check runs on the *resolved* path and is fail-closed on purpose.
PERSONAL_DIR_NAMES = frozenset(
    {
        "memory",
        "memories",
        "snapshots",
        "snapshot",
        "tombstones",
        "tombstone",
        "lueying-memory",
        "personal-memory",
    }
)
PERSONAL_FILE_NAMES = frozenset(
    {
        "user.tsv",
        "users.tsv",
        "personal.tsv",
        "memory.tsv",
        "snapshots.tsv",
        "tombstones.tsv",
        "user.json",
        "personal.json",
        "memory.json",
        "snapshots.json",
    }
)
PERSONAL_ENV_ROOTS = ("LUEYING_MEMORY_DIR",)
PERSONAL_APP_SUFFIXES = (("LOCALAPPDATA", "lueying"), ("APPDATA", "lueying"))


class ExportError(ValueError):
    """The model, the corpus or the encoded bytes violate the contract."""


class MemoryIsolationError(ExportError):
    """An input path or declared source is personal memory."""


def _resolve(path: Path | str) -> Path:
    expanded = Path(os.path.expandvars(str(path))).expanduser()
    try:
        return expanded.resolve()
    except OSError:  # pragma: no cover - only for exotic platform paths
        return expanded.absolute()


def personal_roots() -> list[Path]:
    """Every personal-memory root this process can know about, resolved."""
    roots: list[Path] = []
    for variable in PERSONAL_ENV_ROOTS:
        value = os.environ.get(variable)
        if value:
            roots.append(Path(value))
    for variable, app in PERSONAL_APP_SUFFIXES:
        value = os.environ.get(variable)
        if value:
            roots.append(Path(value) / app)
    home = Path.home()
    roots.extend(
        [
            home / ".local" / "share" / "lueying",
            home / ".local" / "state" / "lueying",
            home / "AppData" / "Local" / "lueying",
            home / ".lueying",
        ]
    )
    resolved: list[Path] = []
    for root in roots:
        candidate = _resolve(root)
        if candidate not in resolved:
            resolved.append(candidate)
    return resolved


def _looks_like_path(value: str) -> bool:
    return "/" in value or "\\" in value or value.lower().endswith(
        (".tsv", ".json", ".txt", ".jsonl", ".csv", ".bin")
    )


def ensure_isolated(path: Path | str, role: str) -> Path:
    """Reject any path that is, contains or sits inside personal memory."""
    resolved = _resolve(path)
    for root in personal_roots():
        if resolved == root or root in resolved.parents:
            raise MemoryIsolationError(
                f"{role} {path} 位于个人记忆路径 {root};"
                "长期个人记忆默认永不进入通用模型训练"
            )
    for part in resolved.parts:
        if part.lower() in PERSONAL_DIR_NAMES:
            raise MemoryIsolationError(
                f"{role} {path} 含个人记忆目录名 {part!r};拒绝"
            )
    name = resolved.name.lower()
    if name in PERSONAL_FILE_NAMES or "tombstone" in name or name.startswith("snapshot"):
        raise MemoryIsolationError(
            f"{role} {path} 是个人记忆文件 {resolved.name!r};拒绝"
        )
    return resolved


def ensure_licensed(metadata: Any, role: str) -> str:
    """Require an explicit allowed licence source and gate declared sources."""
    if not isinstance(metadata, dict):
        raise ExportError(
            f"{role}: 缺少 provenance 元信息,必须声明 licence 来源 "
            f"({'/'.join(sorted(LICENSE_SOURCES))})"
        )
    licence = metadata.get("license")
    if not isinstance(licence, str) or licence.strip().lower() not in LICENSE_SOURCES:
        raise ExportError(
            f"{role}: licence {licence!r} 不在允许来源 "
            f"{sorted(LICENSE_SOURCES)};长期个人记忆永不进入通用模型训练"
        )
    sources = metadata.get("sources", [])
    if not isinstance(sources, list):
        raise ExportError(f"{role}: provenance.sources 必须是列表")
    for index, source in enumerate(sources):
        if not isinstance(source, str) or not source.strip():
            raise ExportError(f"{role}: provenance.sources[{index}] 必须是非空字符串")
        if _looks_like_path(source):
            ensure_isolated(Path(source), f"{role} 来源 sources[{index}]")
    return licence.strip().lower()


def load_json(path: Path, role: str) -> dict[str, Any]:
    ensure_isolated(path, role)
    try:
        with path.open("r", encoding="utf-8") as handle:
            document = json.load(handle)
    except json.JSONDecodeError as error:
        raise ExportError(f"{path}: 非法 JSON: {error}") from error
    if not isinstance(document, dict):
        raise ExportError(f"{path}: 顶层必须是对象")
    ensure_licensed(document.get("provenance"), role)
    return document


# --- Value validation ----------------------------------------------------------
def _integer(value: Any, name: str, minimum: int | None = None,
             maximum: int | None = None) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ExportError(f"{name} 必须是整数")
    if minimum is not None and value < minimum:
        raise ExportError(f"{name}={value} 小于 {minimum}")
    if maximum is not None and value > maximum:
        raise ExportError(f"{name}={value} 大于 {maximum}")
    return value


def _f32(value: Any, name: str) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ExportError(f"{name} 必须是数字")
    result = float(value)
    if not math.isfinite(result):
        raise ExportError(f"{name} 必须是有限值")
    try:
        struct.pack("<f", result)
    except (OverflowError, struct.error) as error:
        raise ExportError(f"{name}={result} 超出 f32 范围") from error
    return result


def _float_list(value: Any, name: str, count: int | None = None) -> list[float]:
    if not isinstance(value, list):
        raise ExportError(f"{name} 必须是列表")
    if count is not None and len(value) != count:
        raise ExportError(f"{name} 需要 {count} 个值,实际 {len(value)}")
    return [_f32(item, f"{name}[{index}]") for index, item in enumerate(value)]


def _bias(model: dict[str, Any]) -> list[float]:
    raw = model.get("bias", {})
    if isinstance(raw, list):
        return _float_list(raw, "bias", 5)
    if not isinstance(raw, dict):
        raise ExportError("bias 必须是对象或 5 元列表")
    return [
        _f32(raw.get(name, 0.0), f"bias.{name}")
        for name in ("left", "input", "candidate", "right", "interaction")
    ]


def _vocabulary(model: dict[str, Any], feature_buckets: int) -> list[tuple[int, int]]:
    raw = model.get("vocabulary")
    if not isinstance(raw, list) or not raw:
        raise ExportError("vocabulary 必须是非空列表")
    if len(raw) > MAX_VOCABULARY:
        raise ExportError(f"vocabulary {len(raw)} 条,超过上限 {MAX_VOCABULARY}")
    entries: list[tuple[int, int]] = []
    for index, item in enumerate(raw):
        if isinstance(item, dict):
            character = item.get("char")
            bucket = item.get("bucket")
        elif isinstance(item, (list, tuple)) and len(item) == 2:
            character, bucket = item
        else:
            raise ExportError(f"vocabulary[{index}] 必须是 [char, bucket]")
        if not isinstance(character, str) or len(character) != 1:
            raise ExportError(f"vocabulary[{index}].char 必须是单个字符")
        bucket = _integer(
            bucket, f"vocabulary[{index}].bucket", 0, feature_buckets - 1
        )
        entries.append((ord(character), bucket))
    entries.sort(key=lambda entry: entry[0])
    for index in range(1, len(entries)):
        if entries[index][0] == entries[index - 1][0]:
            raise ExportError(f"vocabulary 第 {index} 条重复")
    for index, (scalar, _) in enumerate(entries):
        if 0xD800 <= scalar <= 0xDFFF:
            raise ExportError(f"vocabulary[{index}] 标量 {scalar:#x} 不是 Unicode")
    return entries


def _intent_head(raw: Any) -> list[list[float]]:
    if not isinstance(raw, list) or len(raw) != INTENT_CLASSES:
        raise ExportError(f"weights.intent_head 需要 {INTENT_CLASSES} 行")
    rows: list[list[float]] = []
    for class_index, row in enumerate(raw):
        rows.append(
            _float_list(row, f"weights.intent_head[{class_index}]", INTENT_FEATURES)
        )
    return rows


def parse_model(model: dict[str, Any]) -> dict[str, Any]:
    """Validate a JSON model once and return the canonical structure."""
    if not isinstance(model, dict):
        raise ExportError("模型必须是对象")
    ensure_licensed(model.get("provenance"), "模型")
    version = _integer(
        model.get("format_version", FORMAT_VERSION), "format_version", 0, 0xFFFF
    )
    if version != FORMAT_VERSION:
        raise ExportError(f"format_version {version} 不受支持({FORMAT_VERSION})")
    feature_buckets = _integer(
        model.get("feature_buckets"), "feature_buckets", 1, MAX_FEATURE_BUCKETS
    )
    interaction_buckets = _integer(
        model.get("interaction_buckets"),
        "interaction_buckets",
        1,
        MAX_INTERACTION_BUCKETS,
    )
    bias = _bias(model)
    intent_bias = _float_list(model.get("intent_bias"), "intent_bias", INTENT_CLASSES)
    vocabulary = _vocabulary(model, feature_buckets)
    weights = model.get("weights")
    if not isinstance(weights, dict):
        raise ExportError("weights 必须是对象")
    segments = {
        name: _float_list(weights.get(name), f"weights.{name}", feature_buckets)
        for name in ("left", "input", "candidate", "right")
    }
    interaction = _float_list(
        weights.get("left_right"), "weights.left_right", interaction_buckets
    )
    intent_head = _intent_head(weights.get("intent_head"))
    return {
        "format_version": version,
        "feature_buckets": feature_buckets,
        "interaction_buckets": interaction_buckets,
        "bias": bias,
        "intent_bias": intent_bias,
        "vocabulary": vocabulary,
        "left": segments["left"],
        "input": segments["input"],
        "candidate": segments["candidate"],
        "right": segments["right"],
        "left_right": interaction,
        "intent_head": intent_head,
    }


def encode_model(model: dict[str, Any]) -> bytes:
    """Validate a JSON model and return its canonical binary encoding."""
    parsed = parse_model(model)
    body = bytearray()
    body += FILE_HEADER.pack(
        MAGIC,
        parsed["format_version"],
        parsed["feature_buckets"],
        parsed["interaction_buckets"],
        len(parsed["vocabulary"]),
        *parsed["bias"],
        *parsed["intent_bias"],
    )
    for scalar, bucket in parsed["vocabulary"]:
        body += VOCAB_ENTRY.pack(scalar, bucket)
    for weights in (
        parsed["left"],
        parsed["input"],
        parsed["candidate"],
        parsed["right"],
        parsed["left_right"],
    ):
        for weight in weights:
            body += struct.pack("<f", weight)
    for row in parsed["intent_head"]:
        for weight in row:
            body += struct.pack("<f", weight)
    body += CHECKSUM.pack(fnv1a_64(bytes(body)))
    return bytes(body)


def fnv1a_64(data: bytes) -> int:
    """64-bit FNV-1a, identical to Rust ``fnv1a64``."""
    value = FNV_OFFSET
    for byte in data:
        value ^= byte
        value = (value * FNV_PRIME) & 0xFFFF_FFFF_FFFF_FFFF
    return value


# --- Independent binary validator ---------------------------------------------
def check_encoded(data: bytes) -> dict[str, int]:
    """Minimal independent decoder; raises on any contract violation."""
    minimum = FILE_HEADER.size + CHECKSUM_BYTES
    if len(data) < minimum:
        raise ExportError(f"模型被截断:需要至少 {minimum} 字节,只有 {len(data)}")
    body = data[:-CHECKSUM_BYTES]
    declared = CHECKSUM.unpack_from(data, len(body))[0]
    actual = fnv1a_64(body)
    if declared != actual:
        raise ExportError(f"校验和 {declared:#018x} 与实际 {actual:#018x} 不符")
    (
        magic,
        version,
        feature_buckets,
        interaction_buckets,
        vocabulary_len,
        *rest,
    ) = FILE_HEADER.unpack_from(body, 0)
    if magic != MAGIC:
        raise ExportError(f"魔数不符: {magic!r}")
    if version != FORMAT_VERSION:
        raise ExportError(f"格式版本 {version} 不受支持")
    if not 1 <= feature_buckets <= MAX_FEATURE_BUCKETS:
        raise ExportError(f"feature_buckets {feature_buckets} 越界")
    if not 1 <= interaction_buckets <= MAX_INTERACTION_BUCKETS:
        raise ExportError(f"interaction_buckets {interaction_buckets} 越界")
    if vocabulary_len > MAX_VOCABULARY:
        raise ExportError(f"词表 {vocabulary_len} 条超过上限 {MAX_VOCABULARY}")
    for index, value in enumerate(rest):
        if not math.isfinite(value):
            raise ExportError(f"偏置[{index}] 不是有限值")

    at = FILE_HEADER.size
    expected = (
        at
        + vocabulary_len * VOCAB_ENTRY.size
        + (4 * feature_buckets + interaction_buckets + 4 * INTENT_FEATURES) * 4
    )
    if len(body) < expected:
        raise ExportError(f"模型被截断:需要 {expected} 字节,只有 {len(body)}")
    if len(body) > expected:
        raise ExportError(f"模型尾部多出 {len(body) - expected} 字节")

    previous = -1
    for index in range(vocabulary_len):
        scalar, bucket = VOCAB_ENTRY.unpack_from(body, at)
        at += VOCAB_ENTRY.size
        if 0xD800 <= scalar <= 0xDFFF:
            raise ExportError(f"词表第 {index} 条标量 {scalar:#x} 不是 Unicode")
        if scalar <= previous:
            raise ExportError(f"词表第 {index} 条没有严格升序")
        previous = scalar
        if bucket >= feature_buckets:
            raise ExportError(f"词表第 {index} 条桶 {bucket} 越界")

    weights = []
    for count in (feature_buckets, feature_buckets, feature_buckets,
                  feature_buckets, interaction_buckets):
        row = []
        for index in range(count):
            (value,) = struct.unpack_from("<f", body, at)
            at += 4
            if not math.isfinite(value):
                raise ExportError(f"权重[{len(weights)}][{index}] 不是有限值")
            row.append(value)
        weights.append(row)
    for class_index in range(INTENT_CLASSES):
        for slot in range(INTENT_FEATURES):
            (value,) = struct.unpack_from("<f", body, at)
            at += 4
            if not math.isfinite(value):
                raise ExportError(f"intent_head[{class_index}][{slot}] 不是有限值")
    if at != len(body):
        raise ExportError(f"{len(body) - at} 个尾部字节未被消费")
    return {
        "format_version": version,
        "feature_buckets": feature_buckets,
        "interaction_buckets": interaction_buckets,
        "vocabulary_len": vocabulary_len,
        "checksum": declared,
    }


# --- Synthetic edit corpus -----------------------------------------------------
def _sentence_text(entry: dict[str, Any], role: str) -> tuple[list[str], list[str]]:
    if not isinstance(entry, dict):
        raise ExportError(f"{role} 必须是对象")
    text = entry.get("text")
    if not isinstance(text, str) or not text.strip():
        raise ExportError(f"{role}.text 必须是非空字符串")
    keys = entry.get("keys")
    characters = list(text)
    if not isinstance(keys, list) or len(keys) < len(characters):
        raise ExportError(f"{role}.keys 至少要覆盖 {len(characters)} 个字符")
    for index, key in enumerate(keys):
        if not isinstance(key, str) or not key:
            raise ExportError(f"{role}.keys[{index}] 必须是非空字符串")
    return characters, keys


def _word(entry: dict[str, Any], field: str, role: str) -> str:
    value = entry.get(field)
    if not isinstance(value, str) or not value.strip():
        raise ExportError(f"{role}.{field} 必须是非空字符串")
    return value


def _sample(
    *,
    task: str,
    variant: str,
    group: str,
    left: str,
    input_raw: str,
    candidate: str,
    right: str,
    intent: str,
    replaced: str = "",
    sentence: int,
) -> dict[str, Any]:
    return {
        "task": task,
        "variant": variant,
        "group": group,
        "left": left,
        "input": input_raw,
        "candidate": candidate,
        "right": right,
        "edit_intent": intent,
        "replaced": replaced,
        "source_sentence": sentence,
    }


def generate_samples(document: dict[str, Any]) -> list[dict[str, Any]]:
    """Turn licensed sentence samples into the four Phase 8 edit tasks."""
    ensure_licensed(document.get("provenance"), "编辑语料")
    sentences = document.get("sentences")
    if not isinstance(sentences, list) or len(sentences) < 2:
        raise ExportError("sentences 至少需要 2 条许可句子")
    samples: list[dict[str, Any]] = []
    for index, entry in enumerate(sentences):
        role = f"sentences[{index}]"
        characters, keys = _sentence_text(entry, role)
        if len(characters) < 5:
            raise ExportError(f"{role}.text 至少 5 个字才能构造四段样本")
        replacement = _word(entry, "replacement", role)
        right_alternative = _word(entry, "right_alternative", role)
        homophone = _word(entry, "homophone", role)
        english = _word(entry, "english", role)
        english_right = _word(entry, "english_right", role)
        joined = "".join(characters)
        # 1. 句首补词:空左文 + 非空右文。
        samples.append(
            _sample(
                task="sentence_start_fill",
                variant="plain",
                group=f"start-{index}",
                left="",
                input_raw=keys[0],
                candidate=characters[0],
                right="".join(characters[1:]),
                intent="insert",
                sentence=index,
            )
        )
        # 2. 句中插入:两侧都有可靠正文。
        samples.append(
            _sample(
                task="mid_sentence_insert",
                variant="plain",
                group=f"mid-{index}",
                left=characters[0],
                input_raw=keys[1],
                candidate=characters[1],
                right="".join(characters[2:]),
                intent="insert",
                sentence=index,
            )
        )
        # 3. 选区替换:左文 + 被替换选区 + 右文 = 原句;选区文本不得出现在右文。
        left = "".join(characters[:2])
        replaced = "".join(characters[2:4])
        right = "".join(characters[4:])
        if replaced in right:
            raise ExportError(
                f"{role}: 被替换选区 {replaced!r} 出现在右文 {right!r};拒绝"
            )
        samples.append(
            _sample(
                task="selection_replace",
                variant="plain",
                group=f"replace-{index}",
                left=left,
                input_raw=keys[2],
                candidate=replacement,
                right=right,
                intent="replace_selection",
                replaced=replaced,
                sentence=index,
            )
        )
        # 4. 反事实右文:同一 [LEFT] + [INPUT] + [CANDIDATE],两条不同右文。
        for variant, cf_right in (("right_a", joined[2:]), ("right_b", right_alternative)):
            samples.append(
                _sample(
                    task="counterfactual_right",
                    variant=variant,
                    group=f"cf-{index}",
                    left=characters[0],
                    input_raw=keys[1],
                    candidate=characters[1],
                    right=cf_right,
                    intent="insert",
                    sentence=index,
                )
            )
        # 同音消歧:同一左文、输入与右文,只换同音候选。
        samples.append(
            _sample(
                task="counterfactual_right",
                variant="homophone",
                group=f"homophone-{index}",
                left=characters[0],
                input_raw=keys[1],
                candidate=homophone,
                right="".join(characters[2:]),
                intent="insert",
                sentence=index,
            )
        )
        # 中英文切换:中文左文 + 英文右文,候选保持中文。
        samples.append(
            _sample(
                task="counterfactual_right",
                variant="language_switch",
                group=f"switch-{index}",
                left=characters[0],
                input_raw=keys[1],
                candidate=characters[1],
                right=english_right,
                intent="insert",
                sentence=index,
            )
        )
    validate_samples(samples)
    return samples


def validate_samples(samples: Iterable[dict[str, Any]]) -> None:
    """Structural gate shared by the generator, the CLI and the fixture check."""
    seen: set[str] = set()
    pairs: dict[str, list[tuple[str, str, str]]] = {}
    homophone = False
    switch = False
    for index, sample in enumerate(samples):
        role = f"samples[{index}]"
        task = sample.get("task")
        if task not in TASKS:
            raise ExportError(f"{role}.task {task!r} 不受支持")
        seen.add(task)
        intent = sample.get("edit_intent")
        if intent not in INTENTS:
            raise ExportError(f"{role}.edit_intent {intent!r} 不受支持")
        left = sample.get("left")
        right = sample.get("right")
        candidate = sample.get("candidate")
        input_raw = sample.get("input")
        for field, value in (
            ("left", left),
            ("right", right),
            ("candidate", candidate),
            ("input", input_raw),
        ):
            if not isinstance(value, str):
                raise ExportError(f"{role}.{field} 必须是字符串")
        if not candidate:
            raise ExportError(f"{role}.candidate 不能为空")
        if not input_raw:
            raise ExportError(f"{role}.input 不能为空")
        if task == "sentence_start_fill":
            if left != "" or right == "" or intent != "insert":
                raise ExportError(f"{role}: 句首补词需要 left='',right!='',intent=insert")
        elif task == "mid_sentence_insert":
            if left == "" or right == "" or intent != "insert":
                raise ExportError(f"{role}: 句中插入需要 left!='',right!='',intent=insert")
        elif task == "selection_replace":
            replaced = sample.get("replaced")
            if not isinstance(replaced, str) or not replaced:
                raise ExportError(f"{role}: 选区替换必须记录 replaced")
            if intent != "replace_selection":
                raise ExportError(f"{role}: 选区替换意图必须是 replace_selection")
            if replaced in right or replaced in candidate:
                raise ExportError(
                    f"{role}: 被替换选区 {replaced!r} 进入了右文或候选;拒绝"
                )
        else:
            if not right:
                raise ExportError(f"{role}: 反事实样本必须有右文")
            variant = sample.get("variant")
            if variant == "homophone":
                homophone = True
            if variant == "language_switch":
                switch = True
            group = sample.get("group")
            if isinstance(group, str) and group.startswith("cf-"):
                pairs.setdefault(group, []).append((left, input_raw, right))
    missing = set(TASKS) - seen
    if missing:
        raise ExportError(f"样本缺少任务 {sorted(missing)}")
    if not pairs:
        raise ExportError("样本缺少反事实右文对照")
    for group, members in pairs.items():
        if len(members) != 2:
            raise ExportError(f"{group}: 反事实组必须恰好两条")
        (left_a, input_a, right_a), (left_b, input_b, right_b) = members
        if left_a != left_b or input_a != input_b:
            raise ExportError(f"{group}: 两条反事实样本的左文与输入必须相同")
        if right_a == right_b:
            raise ExportError(f"{group}: 两条反事实样本的右文必须不同")
    if not homophone:
        raise ExportError("样本缺少同音消歧")
    if not switch:
        raise ExportError("样本缺少中英文切换")


# --- Deterministic reference scoring (parity with the Rust runtime) ------------
SALT_LEFT = 0x10
SALT_INPUT = 0x20
SALT_CANDIDATE = 0x30
SALT_RIGHT = 0x40
SALT_INTERACTION = 0x50
SALT_LEFT_SIGNATURE = 0x60


def _fnv(seed: int, chunks: Iterable[bytes]) -> int:
    value = FNV_OFFSET ^ seed
    for chunk in chunks:
        for byte in chunk:
            value ^= byte
            value = (value * FNV_PRIME) & 0xFFFF_FFFF_FFFF_FFFF
    return value


def _position_bucket(seed: int, position: int, value: int, buckets: int) -> int:
    payload = (min(position, 7)).to_bytes(8, "little") + value.to_bytes(4, "little")
    return _fnv(seed, [payload]) % buckets


def _text_features(text: str, salt: int, buckets: int,
                   vocab: dict[str, int]) -> list[int]:
    features = []
    for position, character in enumerate(text):
        bucket = vocab.get(character)
        if bucket is not None:
            features.append(_position_bucket(salt, position, bucket, buckets))
    return features


def _keystroke_features(text: str, buckets: int) -> list[int]:
    return [
        _position_bucket(SALT_INPUT, position, ord(character), buckets)
        for position, character in enumerate(text)
    ]


def _segment_score(buckets: list[int], weights: list[float], bias: float) -> float:
    if not buckets:
        return bias
    total = sum(weights[bucket] for bucket in sorted(buckets))
    return bias + total / len(buckets)


def _signature(buckets: list[int]) -> int:
    payload = b"".join(bucket.to_bytes(4, "little") for bucket in buckets)
    return _fnv(SALT_LEFT_SIGNATURE, [payload])


def _interaction(left: list[int], right: list[int], candidate: list[int],
                 weights: list[float], bias: float) -> float:
    if not left or not right or not candidate:
        return bias
    marker = _signature(left)
    total = 0.0
    count = 0
    for right_bucket in right:
        for candidate_bucket in candidate:
            payload = (
                marker.to_bytes(8, "little")
                + right_bucket.to_bytes(4, "little")
                + candidate_bucket.to_bytes(4, "little")
            )
            index = _fnv(SALT_INTERACTION, [payload]) % len(weights)
            total += weights[index]
            count += 1
    return bias + total / count


def score_model(model: dict[str, Any], *, left: str, input_raw: str,
                candidate: str, right: str, intent: str) -> dict[str, Any]:
    """Score one sample exactly like ``BidirectionalModel::score``."""
    parsed = parse_model(model)
    buckets = parsed["feature_buckets"]
    vocab = {chr(scalar): bucket for scalar, bucket in parsed["vocabulary"]}
    left_features = _text_features(left, SALT_LEFT, buckets, vocab)
    input_features = _keystroke_features(input_raw, buckets)
    candidate_features = _text_features(candidate, SALT_CANDIDATE, buckets, vocab)
    right_features = _text_features(right, SALT_RIGHT, buckets, vocab)
    bias = parsed["bias"]
    logit = (
        _segment_score(left_features, parsed["left"], bias[0])
        + _segment_score(input_features, parsed["input"], bias[1])
        + _segment_score(candidate_features, parsed["candidate"], bias[2])
        + _segment_score(right_features, parsed["right"], bias[3])
        + _interaction(
            left_features,
            right_features,
            candidate_features,
            parsed["left_right"],
            bias[4],
        )
        + parsed["intent_bias"][INTENTS[intent]]
    )
    return {"logit": logit, "probability": 1.0 / (1.0 + math.exp(-logit))}


# --- Self-test -----------------------------------------------------------------
def _expect_error(label: str, function: Any, kind: type[Exception] = ExportError) -> None:
    try:
        function()
    except kind:
        return
    raise ExportError(f"self-test: {label} 应当被拒绝")


def _bad_samples(samples: list[dict[str, Any]], mutate: Any) -> list[dict[str, Any]]:
    copied = json.loads(json.dumps(samples))
    mutate(copied)
    return copied


def _move_replaced_into_right(samples: list[dict[str, Any]]) -> None:
    for sample in samples:
        if sample["task"] == "selection_replace":
            sample["right"] = sample["replaced"] + sample["right"]
            return
    raise ExportError("self-test: 夹具缺少选区替换样本")


def self_test() -> None:
    model = load_json(FIXTURE_JSON, "夹具模型")
    encoded = encode_model(model)
    expected = FIXTURE_BIN.read_bytes()
    if encoded != expected:
        raise ExportError("self-test: 编码结果与 fixtures/tiny_bidirectional.bin 不同")
    summary = check_encoded(expected)
    if summary["vocabulary_len"] != len(model["vocabulary"]):
        raise ExportError("self-test: 词表长度不符")
    if summary["checksum"] != fnv1a_64(expected[:-CHECKSUM_BYTES]):
        raise ExportError("self-test: FNV-1a 不符")

    # 四类合成编辑样本必须由许可句子重新生成,并与夹具逐字段一致。
    generated = generate_samples(model)
    embedded = model.get("samples")
    if not isinstance(embedded, list):
        raise ExportError("self-test: 夹具缺少 samples")
    if generated != embedded:
        raise ExportError("self-test: 样本生成结果与夹具内 samples 不一致")
    validate_samples(embedded)
    tasks = {sample["task"] for sample in embedded}
    if tasks != set(TASKS):
        raise ExportError("self-test: 夹具没有覆盖全部四类任务")
    counterfactual = [sample for sample in embedded
                      if sample["task"] == "counterfactual_right"]
    group = next(
        sample["group"]
        for sample in counterfactual
        if sample["variant"] == "right_a"
    )
    pair = [sample for sample in counterfactual if sample["group"] == group]
    if len(pair) != 2:
        raise ExportError("self-test: 反事实对照样本数量不对")
    first = score_model(model, left=pair[0]["left"], input_raw=pair[0]["input"],
                        candidate=pair[0]["candidate"], right=pair[0]["right"],
                        intent=pair[0]["edit_intent"])
    second = score_model(model, left=pair[1]["left"], input_raw=pair[1]["input"],
                         candidate=pair[1]["candidate"], right=pair[1]["right"],
                         intent=pair[1]["edit_intent"])
    if first["logit"] == second["logit"]:
        raise ExportError("self-test: 不同右文给出相同 logit,反事实没有进入判别式")

    # 个人记忆路径:文件、目录、环境变量与应用数据目录都要拒绝。
    _expect_error(
        "user.tsv",
        lambda: ensure_isolated(Path.home() / ".local/share/lueying/user.tsv", "语料"),
        MemoryIsolationError,
    )
    _expect_error(
        "memory/",
        lambda: ensure_isolated("/tmp/lueying-test/memory/notes.json", "语料"),
        MemoryIsolationError,
    )
    _expect_error(
        "snapshots/",
        lambda: ensure_isolated("/tmp/lueying-test/snapshots/2026.json", "语料"),
        MemoryIsolationError,
    )
    _expect_error(
        "tombstones",
        lambda: ensure_isolated("/tmp/lueying-test/tombstones.json", "语料"),
        MemoryIsolationError,
    )
    previous = os.environ.get("LUEYING_MEMORY_DIR")
    os.environ["LUEYING_MEMORY_DIR"] = "/tmp/lueying-memory-dir"
    try:
        _expect_error(
            "LUEYING_MEMORY_DIR",
            lambda: ensure_isolated("/tmp/lueying-memory-dir/export.tsv", "语料"),
            MemoryIsolationError,
        )
    finally:
        if previous is None:
            del os.environ["LUEYING_MEMORY_DIR"]
        else:
            os.environ["LUEYING_MEMORY_DIR"] = previous
    previous = os.environ.get("LOCALAPPDATA")
    os.environ["LOCALAPPDATA"] = "/tmp/lueying-localappdata"
    try:
        _expect_error(
            "%LOCALAPPDATA%/lueying",
            lambda: ensure_isolated(
                "/tmp/lueying-localappdata/lueying/user.tsv", "语料"
            ),
            MemoryIsolationError,
        )
    finally:
        if previous is None:
            del os.environ["LOCALAPPDATA"]
        else:
            os.environ["LOCALAPPDATA"] = previous

    # 未声明许可来源的元信息一律拒绝。
    _expect_error(
        "缺少 provenance",
        lambda: ensure_licensed(None, "语料"),
    )
    _expect_error(
        "未知 licence",
        lambda: ensure_licensed({"license": "user_memory"}, "语料"),
    )
    _expect_error(
        "来源路径命中个人记忆",
        lambda: ensure_licensed(
            {
                "license": "licensed_corpus",
                "sources": ["/var/lib/lueying/memory/user.tsv"],
            },
            "语料",
        ),
        MemoryIsolationError,
    )

    # 被替换选区进入右文必须在编码/生成/校验三处都被拦下。
    _expect_error(
        "选区误进右文",
        lambda: validate_samples(_bad_samples(embedded, _move_replaced_into_right)),
    )

    # 非法权重与结构。
    def with_weight(value: Any) -> dict[str, Any]:
        broken = json.loads(json.dumps(model))
        broken["weights"]["candidate"][0] = value
        return broken

    _expect_error("NaN 权重", lambda: encode_model(with_weight(float("nan"))))
    _expect_error("非数字权重", lambda: encode_model(with_weight("1.0")))
    _expect_error(
        "权重长度错误",
        lambda: encode_model(
            {**model, "weights": {**model["weights"], "left": [0.0]}}
        ),
    )
    broken = json.loads(json.dumps(model))
    broken["vocabulary"][0][1] = model["feature_buckets"]
    _expect_error("词表桶越界", lambda: encode_model(broken))
    broken = json.loads(json.dumps(model))
    broken["vocabulary"].append(list(broken["vocabulary"][0]))
    _expect_error("词表重复", lambda: encode_model(broken))
    _expect_error(
        "桶数为零",
        lambda: encode_model({**model, "feature_buckets": 0}),
    )

    # 二进制损坏。
    _expect_error("坏魔数", lambda: check_encoded(b"XXXX" + expected[4:]))
    broken = bytearray(expected)
    broken[4:8] = struct.pack("<I", FORMAT_VERSION + 1)
    broken[-CHECKSUM_BYTES:] = CHECKSUM.pack(fnv1a_64(bytes(broken[:-CHECKSUM_BYTES])))
    _expect_error("坏版本", lambda: check_encoded(bytes(broken)))
    broken = bytearray(expected)
    broken[-1] ^= 0xFF
    _expect_error("坏校验和", lambda: check_encoded(bytes(broken)))
    broken = bytearray(expected)
    broken[FILE_HEADER.size - 4 : FILE_HEADER.size] = struct.pack("<f", float("inf"))
    broken[-CHECKSUM_BYTES:] = CHECKSUM.pack(fnv1a_64(bytes(broken[:-CHECKSUM_BYTES])))
    _expect_error("非有限偏置", lambda: check_encoded(bytes(broken)))
    _expect_error("截断", lambda: check_encoded(expected[:-1]))
    _expect_error("尾部多余", lambda: check_encoded(expected + b"\x00"))

    print(
        "self-test ok: "
        f"{len(expected)} bytes, {summary['vocabulary_len']} chars, "
        f"feature {summary['feature_buckets']}, interaction "
        f"{summary['interaction_buckets']}, {len(embedded)} samples, "
        f"fnv1a {summary['checksum']:#018x}"
    )


# --- CLI -----------------------------------------------------------------------
def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="生成离线编辑样本并导出 Rust LYBD 双向模型。"
    )
    parser.add_argument("input", nargs="?", type=Path, help="JSON 模型路径")
    parser.add_argument("output", nargs="?", type=Path, help="二进制输出路径")
    parser.add_argument(
        "--check",
        action="store_true",
        help="只编码并与现有二进制比较,不写文件",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="验证夹具、样本生成、隔离门禁与编码/解码契约",
    )
    parser.add_argument("--samples", type=Path, help="许可句子语料路径")
    parser.add_argument("--samples-out", type=Path, help="标准化编辑样本输出路径")
    args = parser.parse_args(argv)

    try:
        if args.self_test:
            if args.input is not None or args.output is not None:
                parser.error("--self-test 不接受输入/输出路径")
            self_test()
            return 0
        if args.samples is not None or args.samples_out is not None:
            if args.samples is None or args.samples_out is None:
                parser.error("--samples 与 --samples-out 必须同时给出")
            if args.input is not None or args.output is not None:
                parser.error("样本生成不接受模型输入/输出路径")
            ensure_isolated(args.samples_out, "样本输出")
            document = load_json(args.samples, "编辑语料")
            samples = generate_samples(document)
            payload = {
                "provenance": document["provenance"],
                "samples": samples,
            }
            args.samples_out.parent.mkdir(parents=True, exist_ok=True)
            args.samples_out.write_text(
                json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
                encoding="utf-8",
            )
            print(f"wrote {args.samples_out}: {len(samples)} edit samples")
            return 0
        if args.input is None or args.output is None:
            parser.error("需要输入与输出路径,或使用 --self-test / --samples")
        ensure_isolated(args.output, "模型输出")
        encoded = encode_model(load_json(args.input, "模型"))
        if args.check:
            existing = args.output.read_bytes()
            if existing != encoded:
                raise ExportError(f"{args.output}: 二进制与 JSON 定义不一致")
            summary = check_encoded(existing)
            print(
                f"check ok: {args.output} ({len(existing)} bytes, "
                f"{summary['vocabulary_len']} chars)"
            )
            return 0
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_bytes(encoded)
        summary = check_encoded(encoded)
        print(
            f"exported {args.output}: {len(encoded)} bytes, "
            f"{summary['vocabulary_len']} chars, fnv1a {summary['checksum']:#018x}"
        )
        return 0
    except (ExportError, OSError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
