#!/usr/bin/env python3
"""Exact full-precision semantic + right-context teacher for Phase 8 JSONL.

The teacher is ``openbmb/MiniCPM5-2B-Base`` (a standard ``LlamaForCausalLM``
with a 130,560-token BPE vocabulary, ~5.03 GB in BF16/FP16), scored *offline*
and *exactly*.  The output file is the input file plus three fields, so the
Rust trainer (``tools/ranking/train_phase8_bidirectional.py``) can consume
``ar_scores`` and ``minicpm_scores`` side by side.

Why not a mean per-token log-probability
----------------------------------------
A four-character Chinese candidate can tokenize to one token or to four.  Any
``logP / num_tokens`` normalisation therefore penalises multi-token candidates
by a factor that has nothing to do with how good the candidate is, which
reorders the teacher labels.  This tool only ever uses *whole-string*
conditional log-likelihood differences, all of which are tokenisation-neutral::

    S_L(c) = log P(L + c)          - log P(L)
    S_R(c) = log P(L + c + R)      - log P(L + c)
    G_R(c) = S_R(c) - (log P(L + R) - log P(L))     [= log P(R|L,c) - log P(R|L)]

``G_R`` is the exact pointwise mutual-information gain of candidate ``c`` on
the right context ``R``, already baselined against the same left context, so it
is comparable across groups.  The teacher scalar is::

    score(c) = S_L(c) + right_weight * clamp(G_R(c), -right_clamp, +right_clamp)
    score(c) = S_L(c)                                        # no right text

Exactness of the KV-cache shortcut
----------------------------------
Every string is tokenised *independently* with ``add_special_tokens=True``; the
token ids of ``L`` are never concatenated with the token ids of ``c``, because a
real BPE merges the last left character with the first candidate character and
that changes the token boundaries (``p < len(ids_L)`` below).  That is also why
no per-token subtraction is ever assumed: each sequence keeps its own sum.

For one group we take the longest common token prefix ``p`` of ``ids_L``,
``ids_{L+c_i}``, ``ids_{L+R}`` and ``ids_{L+c_i+R}``.  With ``prefix_len = p-1``
(one shared token is re-fed so every row gets its logits from the same batched
forward) the first ``prefix_len`` log-probabilities are identical for all rows
of the group, hence they cancel in every difference above.  So we run the shared
prefix once, expand that cache to the batch and forward only the suffixes::

    S_L(c) = B(L+c)  - B(L)
    G_R(c) = (B(L+c+R) - B(L+c)) - (B(L+R) - B(L))

where ``B(x)`` is the sum of the suffix log-probabilities only.  This is
mathematically identical to full independent forwards, only cheaper.  If a
``transformers`` version refuses to expand the cache we fall back to full
per-sequence forwards (still exact, just slower) and say so loudly once.

Log-probabilities are accumulated in float64 from float32 ``log_softmax``
output.  Note that the *logits* keep the model dtype: ``--dtype bf16`` has an
8-bit mantissa, so ``--dtype fp16`` (10-bit) is the better default for teacher
labels and ``--dtype fp32`` is the reference (it needs ~10 GB just for the
weights, so it does not fit a 12.7 GB T4 next to the activations).

Usage
-----
    python3 tools/ranking/score_teacher_minicpm5.py \
        --input data/phase8_train.jsonl.gz --output data/phase8_train.minicpm.jsonl.gz \
        --report target/minicpm-report.json --resume

    python3 tools/ranking/score_teacher_minicpm5.py --self-test

``--self-test`` needs neither a GPU nor the 5 GB checkpoint: it validates the
KV-cache/batching algebra against independent full forwards on a randomly
initialised tiny model (``LlamaForCausalLM`` when ``transformers`` is present,
otherwise a miniature pure-Python GQA transformer with the same structure), and
then round-trips ``.jsonl``/``.jsonl.gz`` including ``--resume``.
"""

from __future__ import annotations

import argparse
import contextlib
import gzip
import inspect
import io
import itertools
import json
import math
import os
import sys
import tempfile
import time
from collections.abc import Iterator, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

DEFAULT_MODEL = "openbmb/MiniCPM5-2B-Base"
DEFAULT_MAX_LEFT_CHARS = 128
DEFAULT_MAX_RIGHT_CHARS = 48
DEFAULT_RIGHT_WEIGHT = 0.5
DEFAULT_RIGHT_CLAMP = 8.0
DEFAULT_MAX_BATCH_SEQS = 32
PROGRESS_EVERY = 500

FIELD_LEFT = "minicpm_left_logp"
FIELD_RIGHT = "minicpm_right_gain"
FIELD_SCORES = "minicpm_scores"
OUR_FIELDS = (FIELD_LEFT, FIELD_RIGHT, FIELD_SCORES)

CONTEXT_STATES = ("auto", "text", "empty", "unknown")

# Scratch budget for the float32 log-softmax block.  ``gather`` needs a
# ``[batch, block, vocab]`` float32 tile; with the default batch (32) and the
# MiniCPM vocabulary (130,560) a block of 8 positions costs
# ``32 * 8 * 130560 * 4 B ≈ 128 MiB``, which still fits next to the ~5 GB model
# on a 12.7 GB T4 while keeping the number of CUDA syncs small.
LOGPROB_BLOCK_BYTES = 128 << 20


class ScoringError(RuntimeError):
    """Fatal, user-actionable problem with the data or the environment."""


# --------------------------------------------------------------------------- #
# Group construction: context slots and candidates
# --------------------------------------------------------------------------- #


def resolve_context_slot(
    text: Any,
    state: Any,
    window: int,
    *,
    keep_tail: bool,
) -> str:
    """Return the context text a slot really contributes, honouring its state.

    ``unknown`` means "the business layer never sent this side" and ``empty``
    means "the business layer sent an empty string"; both contribute nothing
    here because the language model gets no synthetic row to look at.  Only
    ``text`` (or ``auto``/absent with a non-empty string, for older JSONL) feeds
    characters, clipped to ``window`` characters from the tail (left context) or
    the head (right context).
    """
    state = str(state or "auto").strip().lower()
    if state not in CONTEXT_STATES:
        state = "auto"
    if state == "unknown" or state == "empty":
        return ""
    raw = "" if text is None else str(text)
    if not raw or window <= 0:
        return ""
    return raw[-window:] if keep_tail else raw[:window]


@dataclass(frozen=True)
class Group:
    """One Phase 8 sample reduced to what the teacher needs."""

    left: str
    right: str
    candidates: tuple[str, ...]


def build_group(
    row: dict[str, Any],
    *,
    max_left_chars: int,
    max_right_chars: int,
) -> Group:
    """Project one JSONL row onto (left, right, candidates).

    Slot 0 of every output vector is the gold reading; the rivals follow in file
    order, so the three appended arrays line up with ``[gold] + rivals``.
    """
    left = resolve_context_slot(
        row.get("left"), row.get("left_state"), max_left_chars, keep_tail=True
    )
    right = resolve_context_slot(
        row.get("right"), row.get("right_state"), max_right_chars, keep_tail=False
    )
    gold = row.get("gold") or ""
    candidates: list[str] = []
    if gold:
        candidates.append(str(gold))
    for rival in row.get("rivals") or []:
        if rival:
            candidates.append(str(rival))
    return Group(left=left, right=right, candidates=tuple(candidates))


# --------------------------------------------------------------------------- #
# Token-level bookkeeping shared by every backend
# --------------------------------------------------------------------------- #


@dataclass(frozen=True)
class TokenBatch:
    """A right-padded batch of token-id sequences.

    ``attention_mask`` covers the cached prefix *and* the new positions, which
    is the layout HuggingFace expects when ``past_key_values`` is passed.
    """

    width: int
    lengths: tuple[int, ...]
    attention_mask: tuple[tuple[int, ...], ...]
    position_ids: tuple[tuple[int, ...], ...]


def build_token_batch(
    sequences: Sequence[Sequence[int]], prefix_len: int = 0
) -> TokenBatch:
    """Right-pad ``sequences`` to a rectangular batch.

    Positions continue from ``prefix_len`` for every row, so the batched forward
    sees exactly the positions a full forward would have seen.  Trailing padding
    never influences a real position: keys are masked out by ``attention_mask``
    and, being at the end of a causal sequence, no real query can attend to them.
    """
    batch = [list(sequence) for sequence in sequences]
    if not batch:
        raise ScoringError("empty sequence batch")
    width = max(len(sequence) for sequence in batch)
    if width <= 0:
        raise ScoringError("empty token sequences")
    lengths: list[int] = []
    masks: list[tuple[int, ...]] = []
    positions: list[tuple[int, ...]] = []
    for sequence in batch:
        length = len(sequence)
        lengths.append(length)
        masks.append(tuple([1] * prefix_len + [1] * length + [0] * (width - length)))
        positions.append(tuple(prefix_len + offset for offset in range(width)))
    return TokenBatch(
        width=width,
        lengths=tuple(lengths),
        attention_mask=tuple(masks),
        position_ids=tuple(positions),
    )


def trim_token_logprobs(row_logprobs: Sequence[float], length: int) -> list[float]:
    """Keep the log-probabilities of positions ``1 .. length-1`` of a row.

    Position 0 has no conditioning context (it is the BOS token), so it never
    contributes.  ``row_logprobs[t]`` must hold ``log P(token[t+1] | token[:t+1])``.
    """
    if length <= 1:
        return []
    return [float(value) for value in row_logprobs[: length - 1]]


def longest_common_token_prefix(first: Sequence[int], second: Sequence[int]) -> int:
    """Length of the shared leading token run of two id sequences."""
    limit = min(len(first), len(second))
    index = 0
    while index < limit and first[index] == second[index]:
        index += 1
    return index


def shared_token_prefix(sequences: Sequence[Sequence[int]]) -> int:
    """Longest prefix shared by *all* sequences (0 for an empty input)."""
    if not sequences:
        return 0
    best = len(sequences[0])
    head = sequences[0]
    for other in sequences[1:]:
        best = min(best, longest_common_token_prefix(head, other))
        if best == 0:
            break
    return best


def plan_prefix_len(sequences: Sequence[Sequence[int]]) -> int:
    """Number of shared tokens to run (and cache) before the batch.

    One shared token is deliberately re-fed (``p - 1``): the logit that predicts
    the first *diverging* token then comes from the same batched forward as all
    the other logits, instead of having to be recovered from the prefix cache.
    When fewer than two tokens are shared there is nothing worth caching.
    """
    common = shared_token_prefix(sequences)
    return common - 1 if common >= 2 else 0


def plan_sequence_batches(
    sequences: Sequence[Sequence[int]],
    batch_size: int,
) -> Iterator[tuple[list[list[int]], int]]:
    """Split ``sequences`` into equal-size chunks, padding the tail with clones.

    Every yielded chunk has the same length, which lets the caller expand the
    shared KV cache exactly once (the ``transformers`` expansion API mutates the
    cache in place) and reuse it for all chunks.  Chunks are as large as
    possible without exceeding ``batch_size``: ``ceil(total / ceil(total/limit))``
    keeps the batch full instead of rounding up to ``limit`` and wasting a whole
    forward.  ``keep`` is the number of genuinely new rows in the chunk.
    """
    total = len(sequences)
    if total <= 0:
        return
    limit = max(1, int(batch_size))
    if total <= limit:
        yield [list(sequence) for sequence in sequences], total
        return
    chunk_count = -(-total // limit)
    size = -(-total // chunk_count)
    for start in range(0, total, size):
        chunk = [list(sequence) for sequence in sequences[start : start + size]]
        keep = len(chunk)
        while len(chunk) < size:
            chunk.append(list(chunk[0]))
        yield chunk, keep


@dataclass
class PrefixState:
    """Opaque cache of the shared left prefix, created once per group."""

    ids: tuple[int, ...]
    past: Any = None


# --------------------------------------------------------------------------- #
# KV-cache expansion (transformers DynamicCache / legacy tuple / pure Python)
# --------------------------------------------------------------------------- #


def _repeat_batch(value: Any, batch_size: int) -> Any:
    """Repeat every batch row ``batch_size`` times, keeping row order."""
    repeat = getattr(value, "repeat_interleave", None)
    if callable(repeat):
        return repeat(batch_size, dim=0)
    if isinstance(value, list):
        expanded: list[Any] = []
        for row in value:
            expanded.extend([row] * batch_size)
        return expanded
    raise TypeError(f"cannot repeat cache entry of type {type(value)!r}")


def expand_kv_cache(past: Any, batch_size: int) -> Any:
    """Broadcast a batch-1 prefix cache to ``batch_size`` rows.

    Returns ``None`` when the cache format is unknown, which makes the caller
    fall back to full per-sequence forwards (exact, just slower) with a one-time
    warning -- never a silently wrong score.

    ``transformers`` ``Cache`` objects are expanded through their own
    ``batch_repeat_interleave`` API, which mutates the cache in place, so this is
    called exactly once per group and the result is the only copy reused.  Older
    ``DynamicCache`` objects expose ``key_cache``/``value_cache`` lists and are
    rebuilt from the legacy tuple layout instead.
    """
    if past is None or batch_size <= 1:
        return past
    repeat = getattr(past, "batch_repeat_interleave", None)
    if callable(repeat):
        try:
            repeat(batch_size)
            return past
        except Exception:  # pragma: no cover - depends on the transformers build
            pass
    key_cache = getattr(past, "key_cache", None)
    value_cache = getattr(past, "value_cache", None)
    if key_cache is not None and value_cache is not None:
        try:
            pairs = [
                (_repeat_batch(key, batch_size), _repeat_batch(value, batch_size))
                for key, value in zip(key_cache, value_cache)
            ]
            if all(pair[0] is not None for pair in pairs):
                return type(past).from_legacy_cache(tuple(pairs))
        except Exception:  # pragma: no cover - depends on the transformers build
            pass
    if isinstance(past, (tuple, list)):
        try:
            return tuple(
                (_repeat_batch(key, batch_size), _repeat_batch(value, batch_size))
                for key, value in past
            )
        except Exception:  # pragma: no cover - depends on the cache contents
            pass
    return None


def truncate_kv_cache(past: Any, length: int) -> bool:
    """Trim an expanded cache back to ``length`` positions, in place.

    A forward pass *appends* its new keys/values to the cache it is given, so a
    cache reused for a second chunk would make later rows attend to the earlier
    chunk's tokens -- silently wrong scores.  ``crop`` is the only portable way
    to roll that back; it takes a negative token count on current versions and
    also accepts one on 4.38+, hence the negative delta below.
    """
    crop = getattr(past, "crop", None)
    length_of = getattr(past, "get_seq_length", None)
    if not callable(crop) or not callable(length_of):
        return False
    try:
        current = int(length_of())
    except Exception:  # pragma: no cover - depends on the cache class
        return False
    if current == length:
        return True
    if current < length:
        return False
    try:
        crop(length - current)
    except Exception:  # pragma: no cover - depends on the cache class
        return False
    try:
        return int(length_of()) == length
    except Exception:  # pragma: no cover - depends on the cache class
        return False


# --------------------------------------------------------------------------- #
# Group scoring (shared by the HuggingFace and the self-test backend)
# --------------------------------------------------------------------------- #


def _finite(value: Any) -> float | None:
    """Return ``value`` as a finite float, else ``None``.

    A teacher score of 0.0 would be indistinguishable from "the candidate is
    neutral", so non-finite values are always reported as ``None``.
    """
    if value is None or isinstance(value, bool):
        return None
    try:
        number = float(value)
    except (TypeError, ValueError):
        return None
    return number if math.isfinite(number) else None


def _clamp(value: float, limit: float) -> float:
    return max(-limit, min(limit, value))


@dataclass(frozen=True)
class GroupResult:
    """Teacher values for one group, aligned with ``[gold] + rivals``."""

    left_logp: tuple[float | None, ...]
    right_gain: tuple[float | None, ...]
    scores: tuple[float | None, ...]

    def as_fields(self) -> dict[str, list[float | None]]:
        return {
            FIELD_LEFT: list(self.left_logp),
            FIELD_RIGHT: list(self.right_gain),
            FIELD_SCORES: list(self.scores),
        }


def score_group(
    backend: Any,
    group: Group,
    *,
    right_weight: float = DEFAULT_RIGHT_WEIGHT,
    right_clamp: float = DEFAULT_RIGHT_CLAMP,
    max_batch_seqs: int = DEFAULT_MAX_BATCH_SEQS,
) -> GroupResult:
    """Compute exact ``S_L``, ``G_R`` and the teacher scalar for one group.

    One prefix forward covers the whole group; every other string is tokenised
    independently and forwarded as a suffix of that prefix.
    """
    texts = list(dict.fromkeys(group.candidates))
    if not texts:
        return GroupResult((), (), ())

    ids_left = backend.encode(group.left)
    sequences = [ids_left] + [backend.encode(group.left + text) for text in texts]
    use_right = bool(group.right)
    if use_right:
        sequences.append(backend.encode(group.left + group.right))
        sequences.extend(
            backend.encode(group.left + text + group.right) for text in texts
        )

    prefix_len = plan_prefix_len(sequences)
    state = backend.build_prefix(tuple(sequences[0][:prefix_len]))
    suffixes = [list(ids[prefix_len:]) for ids in sequences]
    token_logps = backend.suffix_logprobs(state, suffixes, prefix_len, max_batch_seqs)
    tails = [math.fsum(values) for values in token_logps]

    tail_left = tails[0]
    left_raw = [tails[1 + index] - tail_left for index in range(len(texts))]
    gains: list[float | None] = [None] * len(texts)
    if use_right:
        base = 1 + len(texts)
        # log P(R | L) - the same-left-context baseline for the right gain.
        anchor = tails[base] - tail_left
        for index in range(len(texts)):
            gains[index] = (tails[base + 1 + index] - tails[1 + index]) - anchor

    left_values: list[float | None] = []
    gain_values: list[float | None] = []
    score_values: list[float | None] = []
    for index in range(len(texts)):
        left_value = _finite(left_raw[index])
        gain_value = _finite(gains[index]) if use_right else None
        if left_value is None:
            score_value: float | None = None
        elif not use_right:
            score_value = left_value
        elif gain_value is None:
            score_value = None
        else:
            score_value = left_value + right_weight * _clamp(gain_value, right_clamp)
        left_values.append(left_value)
        gain_values.append(gain_value)
        score_values.append(_finite(score_value))

    position = {text: index for index, text in enumerate(texts)}
    order = [position[text] for text in group.candidates]
    left_aligned = tuple(left_values[index] for index in order)
    gain_aligned = tuple(gain_values[index] for index in order)
    score_aligned = tuple(score_values[index] for index in order)
    return GroupResult(
        left_logp=left_aligned,
        right_gain=gain_aligned,
        scores=score_aligned,
    )


def reference_group_values(
    backend: Any,
    group: Group,
    memo: dict[tuple[int, ...], float] | None = None,
) -> tuple[list[float], list[float | None]]:
    """Slow ground truth: one independent full forward per string, no cache.

    Used by ``--self-test`` only.  It is the definition from the docstring
    evaluated literally, so it is the reference the batched path must match.
    ``memo`` caches whole-string sums by token ids across calls, which keeps the
    self-test cheap when several scenarios share the same strings.
    """

    def total(text: str) -> float:
        ids = tuple(backend.encode(text))
        if memo is not None and ids in memo:
            return memo[ids]
        value = math.fsum(backend.token_logprobs(list(ids)))
        if memo is not None:
            memo[ids] = value
        return value

    total_left = total(group.left)
    total_right = total(group.left + group.right) if group.right else 0.0
    left_values: list[float] = []
    gain_values: list[float | None] = []
    for text in group.candidates:
        total_candidate = total(group.left + text)
        left_values.append(total_candidate - total_left)
        if not group.right:
            gain_values.append(None)
            continue
        total_candidate_right = total(group.left + text + group.right)
        candidate_gain = total_candidate_right - total_candidate
        gain_values.append(candidate_gain - (total_right - total_left))
    return left_values, gain_values


# --------------------------------------------------------------------------- #
# HuggingFace backend
# --------------------------------------------------------------------------- #


class TorchBackend:
    """``LlamaForCausalLM`` + BPE tokenizer backend (real MiniCPM run)."""

    def __init__(self, tokenizer: Any, model: Any, device: Any, dtype: Any, torch: Any):
        self.torch = torch
        self.tokenizer = tokenizer
        self.model = model
        self.device = device
        self.dtype = dtype
        pad_token_id = getattr(tokenizer, "pad_token_id", None)
        if pad_token_id is None:
            pad_token_id = getattr(model.config, "pad_token_id", None)
        self.pad_token_id = int(pad_token_id) if pad_token_id is not None else 0
        self._warned_expand = False
        # transformers 5 renamed the ``past_key_values`` argument to ``cache``
        # and warns on every call that uses the old name; 4.x has no ``cache``.
        try:
            parameters = inspect.signature(model.forward).parameters
            self._cache_kwarg = "cache" if "cache" in parameters else "past_key_values"
        except (TypeError, ValueError):  # pragma: no cover - exotic model wrappers
            self._cache_kwarg = "past_key_values"

    def describe(self) -> str:
        return (
            f"device={self.device} dtype={self.dtype} "
            f"vocab={getattr(self.model.config, 'vocab_size', '?')}"
        )

    def encode(self, text: str) -> list[int]:
        return list(self.tokenizer.encode(text, add_special_tokens=True))

    def _call_model(self, **kwargs: Any) -> Any:
        cache = kwargs.pop("past_key_values", None)
        if cache is not None:
            kwargs[self._cache_kwarg] = cache
        try:
            return self.model(**kwargs)
        except TypeError as error:  # pragma: no cover - transformers version drift
            other = "past_key_values" if self._cache_kwarg == "cache" else "cache"
            if self._cache_kwarg in kwargs and other in str(error):
                kwargs[other] = kwargs.pop(self._cache_kwarg)
                return self.model(**kwargs)
            raise

    @staticmethod
    def _output_cache(output: Any) -> Any:
        """The returned KV cache, on both the 4.x and the 5.x output layout."""
        cache = getattr(output, "cache", None)
        if cache is not None:
            return cache
        return getattr(output, "past_key_values", None)

    def build_prefix(self, ids: Sequence[int]) -> PrefixState:
        if not ids:
            return PrefixState(ids=tuple(ids), past=None)
        torch = self.torch
        input_ids = torch.tensor([list(ids)], dtype=torch.long, device=self.device)
        with torch.inference_mode():
            output = self._call_model(
                input_ids=input_ids,
                attention_mask=torch.ones_like(input_ids),
                use_cache=True,
            )
        return PrefixState(ids=tuple(ids), past=self._output_cache(output))

    def _raw_logprobs(
        self,
        sequences: Sequence[Sequence[int]],
        prefix_len: int,
        past: Any,
    ) -> list[list[float]]:
        """Per-position log-probabilities for ``token[1..width-1]`` of each row."""
        torch = self.torch
        # An all-masked row (possible only without a BOS token and an empty
        # prefix) would make softmax divide by zero; a single pad token keeps
        # the row finite, and the caller trims it away by the original length.
        safe = [
            list(sequence) if sequence else [self.pad_token_id]
            for sequence in sequences
        ]
        batch = build_token_batch(safe, prefix_len)
        width = batch.width
        padded = [
            list(sequence) + [self.pad_token_id] * (width - len(sequence))
            for sequence in safe
        ]
        ids = torch.tensor(padded, dtype=torch.long, device=self.device)
        mask = torch.tensor(
            [list(row) for row in batch.attention_mask],
            dtype=torch.long,
            device=self.device,
        )
        positions = torch.tensor(
            [list(row) for row in batch.position_ids],
            dtype=torch.long,
            device=self.device,
        )
        kwargs: dict[str, Any] = {
            "input_ids": ids,
            "attention_mask": mask,
            "position_ids": positions,
            "use_cache": False,
        }
        if past is not None:
            kwargs["past_key_values"] = past
        with torch.inference_mode():
            logits = self._call_model(**kwargs).logits
        targets = ids[:, 1:]
        # Never materialise a [batch, width, vocab] float32 tile: it is ~1 GB
        # for the defaults.  Slice a few positions at a time instead.
        rows_per_step = max(
            1, LOGPROB_BLOCK_BYTES // max(1, 4 * len(sequences) * logits.shape[-1])
        )
        chunks: list[Any] = []
        for start in range(0, width - 1, rows_per_step):
            stop = min(start + rows_per_step, width - 1)
            block = logits[:, start:stop, :].float()
            block = torch.log_softmax(block, dim=-1)
            gathered = block.gather(2, targets[:, start:stop].unsqueeze(-1))
            chunks.append(gathered.squeeze(-1).cpu())
            del block
        if chunks:
            stacked = torch.cat(chunks, dim=1).tolist()
        else:
            stacked = [[] for _ in sequences]
        return [[float(value) for value in row] for row in stacked]

    def _degraded(
        self,
        state: PrefixState,
        chunk: Sequence[Sequence[int]],
        prefix_len: int,
    ) -> list[list[float]]:
        """Exact fallback: recompute prefix+suffix per row without a cache.

        Returns the same slice as the cached path: the log-probabilities of the
        absolute positions ``prefix_len+1 .. n-1``.  The shared prefix
        contributions cancel in every difference this tool takes, so this is
        numerically identical to the batched path -- only slower.
        """
        if prefix_len <= 0:
            raw = self._raw_logprobs(chunk, 0, None)
            return [
                trim_token_logprobs(row, len(sequence))
                for row, sequence in zip(raw, chunk)
            ]
        rows = [list(state.ids) + list(sequence) for sequence in chunk]
        raw = self._raw_logprobs(rows, 0, None)
        results: list[list[float]] = []
        for row_logprobs, full_row in zip(raw, rows):
            trimmed = trim_token_logprobs(row_logprobs, len(full_row))
            results.append(trimmed[prefix_len:])
        return results

    def _warn_degraded(self, reason: str) -> None:
        if self._warned_expand:
            return
        self._warned_expand = True
        print(
            f"warning: {reason}; falling back to full per-sequence forwards "
            "(exact, slower)",
            file=sys.stderr,
        )

    def suffix_logprobs(
        self,
        state: PrefixState,
        suffixes: Sequence[Sequence[int]],
        prefix_len: int,
        max_batch_seqs: int,
    ) -> list[list[float]]:
        plan = list(plan_sequence_batches(suffixes, max_batch_seqs))
        if not plan:
            return []
        past = None
        if state.past is not None:
            past = expand_kv_cache(state.past, len(plan[0][0]))
            if past is None:
                self._warn_degraded("cannot expand the KV cache of this build")
        results: list[list[float]] = []
        for index, (chunk, keep) in enumerate(plan):
            if state.past is not None and past is None:
                rows = self._degraded(state, chunk, prefix_len)
            else:
                raw = self._raw_logprobs(chunk, prefix_len, past)
                rows = [
                    trim_token_logprobs(row, len(sequence))
                    for row, sequence in zip(raw, chunk)
                ]
                if (
                    past is not None
                    and index + 1 < len(plan)
                    # The forward appended this chunk's tokens to the cache, so
                    # roll it back before the next chunk reuses the prefix.
                    and not truncate_kv_cache(past, prefix_len)
                ):
                    self._warn_degraded("cannot truncate the KV cache of this build")
                    past = None
            results.extend(rows[:keep])
        return results

    def token_logprobs(self, ids: Sequence[int]) -> list[float]:
        raw = self._raw_logprobs([list(ids)], 0, None)[0]
        return trim_token_logprobs(raw, len(ids))


# --------------------------------------------------------------------------- #
# Pure-Python self-test backend (no torch, no transformers)
# --------------------------------------------------------------------------- #


class _Lcg:
    """Deterministic 64-bit LCG so the self-test is bit-identical everywhere."""

    _A = 6364136223846793005
    _C = 1442695040888963407
    _M = 1 << 64

    def __init__(self, seed: int):
        self._state = seed & (self._M - 1)

    def uniform(self, scale: float) -> float:
        self._state = (self._A * self._state + self._C) % self._M
        unit = (self._state >> 11) / float(1 << 53)
        return (unit * 2.0 - 1.0) * scale

    def matrix(self, rows: int, cols: int, scale: float) -> list[list[float]]:
        return [[self.uniform(scale) for _ in range(cols)] for _ in range(rows)]


def _matvec(vector: Sequence[float], weight: Sequence[Sequence[float]]) -> list[float]:
    return [
        sum(value * row[index] for index, value in enumerate(vector))
        for row in weight
    ]


def _rmsnorm(vector: Sequence[float], gain: Sequence[float]) -> list[float]:
    mean_square = sum(value * value for value in vector) / len(vector)
    scale = 1.0 / math.sqrt(mean_square + 1e-6)
    return [value * scale * weight for value, weight in zip(vector, gain)]


def _rope(
    vector: Sequence[float], position: int, inv_freq: Sequence[float]
) -> list[float]:
    """Rotate every head slice of ``vector`` by ``position`` (Llama style)."""
    out = list(vector)
    half = len(inv_freq)
    head_dim = 2 * half
    for head_start in range(0, len(vector), head_dim):
        for index in range(half):
            angle = position * inv_freq[index]
            cos = math.cos(angle)
            sin = math.sin(angle)
            even = head_start + 2 * index
            odd = even + 1
            left = vector[even]
            right = vector[odd]
            out[even] = left * cos - right * sin
            out[odd] = left * sin + right * cos
    return out


def _softmax_logprobs(values: Sequence[float]) -> list[float]:
    peak = max(values)
    exps = [math.exp(value - peak) for value in values]
    total = sum(exps)
    return [value - peak - math.log(total) for value in values]


def _silu(value: float) -> float:
    return value / (1.0 + math.exp(-value))


class TinyPureCausalLM:
    """A miniature Llama-shaped causal LM in plain Python.

    Same structure as the real teacher (RMSNorm, RoPE, grouped-query attention,
    SwiGLU MLP) but ``d_model=16`` and a 64-token vocabulary, so ``--self-test``
    runs in well under a second on any CPU without torch installed.  ``forward``
    accepts a KV cache and a batched right-padded ``attention_mask`` exactly like
    the HuggingFace path, which is what makes the cache/pos/mask algebra testable.
    """

    def __init__(
        self,
        vocab: int = 64,
        d_model: int = 16,
        layers: int = 2,
        heads: int = 4,
        kv_heads: int = 2,
        ffn: int = 24,
        seed: int = 20240517,
    ):
        if d_model % heads or heads % kv_heads:
            raise ScoringError("tiny model dims must be divisible")
        self.vocab = vocab
        self.d = d_model
        self.heads = heads
        self.kv_heads = kv_heads
        self.dh = d_model // heads
        self.kvd = self.dh * kv_heads
        if self.dh % 2:
            raise ScoringError("RoPE needs an even head dimension")
        rng = _Lcg(seed)
        scale = 0.4
        self.embed = rng.matrix(vocab, d_model, scale)
        self.lm_head = rng.matrix(vocab, d_model, scale)
        self.norm_gain = [1.0 + rng.uniform(0.1) for _ in range(d_model)]
        self.blocks: list[dict[str, Any]] = []
        for _ in range(layers):
            self.blocks.append(
                {
                    "wq": rng.matrix(d_model, d_model, scale),
                    "wk": rng.matrix(self.kvd, d_model, scale),
                    "wv": rng.matrix(self.kvd, d_model, scale),
                    "wo": rng.matrix(d_model, d_model, scale),
                    "w1": rng.matrix(ffn, d_model, scale),
                    "w2": rng.matrix(d_model, ffn, scale),
                    "g1": [1.0 + rng.uniform(0.1) for _ in range(d_model)],
                    "g2": [1.0 + rng.uniform(0.1) for _ in range(d_model)],
                }
            )
        self.inv_freq = [
            1.0 / (10000.0 ** (2 * i / self.dh)) for i in range(self.dh // 2)
        ]

    def forward(
        self,
        rows: Sequence[Sequence[int]],
        attention_mask: Sequence[Sequence[int]],
        position_ids: Sequence[Sequence[int]],
        past: Any = None,
    ) -> tuple[list[list[list[float]]], Any]:
        """Return ``(logits[batch][time][vocab], new_cache)``."""
        cached = 0 if past is None else len(past[0][0][0])
        hidden = [[list(self.embed[token]) for token in row] for row in rows]
        new_past: list[Any] = []
        for layer_index, block in enumerate(self.blocks):
            normed = [
                [_rmsnorm(vector, block["g1"]) for vector in row] for row in hidden
            ]
            queries = [
                [
                    _rope(
                        _matvec(vector, block["wq"]),
                        position_ids[row_index][time_index],
                        self.inv_freq,
                    )
                    for time_index, vector in enumerate(row)
                ]
                for row_index, row in enumerate(normed)
            ]
            keys = [
                [
                    _rope(
                        _matvec(vector, block["wk"]),
                        position_ids[row_index][time_index],
                        self.inv_freq,
                    )
                    for time_index, vector in enumerate(row)
                ]
                for row_index, row in enumerate(normed)
            ]
            values = [
                [_matvec(vector, block["wv"]) for vector in row] for row in normed
            ]
            group_size = self.heads // self.kv_heads
            layer_keys = [] if past is None else past[layer_index][0]
            layer_values = [] if past is None else past[layer_index][1]
            attended: list[list[list[float]]] = []
            for row_index in range(len(rows)):
                # ``layer_keys`` holds the RoPE'd keys of the cached prefix only.
                key_rows = (
                    list(layer_keys[row_index]) + keys[row_index]
                    if past is not None
                    else list(keys[row_index])
                )
                value_rows = (
                    list(layer_values[row_index]) + values[row_index]
                    if past is not None
                    else list(values[row_index])
                )
                mask = attention_mask[row_index]
                out_row: list[list[float]] = []
                for time_index in range(len(rows[row_index])):
                    absolute = cached + time_index
                    head_outputs: list[float] = []
                    for head in range(self.heads):
                        kv_head = head // group_size
                        slice_start = kv_head * self.dh
                        query = queries[row_index][time_index][
                            head * self.dh : (head + 1) * self.dh
                        ]
                        allowed = [
                            key_index
                            for key_index in range(absolute + 1)
                            if mask[key_index]
                        ]
                        scores = [
                            sum(
                                query[offset]
                                * key_rows[key_index][slice_start + offset]
                                for offset in range(self.dh)
                            )
                            / math.sqrt(self.dh)
                            for key_index in allowed
                        ]
                        peak = max(scores)
                        weights = [math.exp(score - peak) for score in scores]
                        total = sum(weights)
                        head_output = [0.0] * self.dh
                        for weight, key_index in zip(weights, allowed):
                            scaled = weight / total
                            value = value_rows[key_index]
                            for offset in range(self.dh):
                                target = value[slice_start + offset]
                                head_output[offset] += scaled * target
                        head_outputs.extend(head_output)
                    out_row.append(head_outputs)
                attended.append(out_row)
            projected = [
                [_matvec(vector, block["wo"]) for vector in row] for row in attended
            ]
            for row_index, row in enumerate(hidden):
                for time_index, vector in enumerate(row):
                    for offset in range(self.d):
                        vector[offset] += projected[row_index][time_index][offset]
            normed2 = [
                [_rmsnorm(vector, block["g2"]) for vector in row] for row in hidden
            ]
            ffn_out = [
                [
                    _matvec(
                        [
                            _silu(value)
                            for value in _matvec(vector, block["w1"])
                        ],
                        block["w2"],
                    )
                    for vector in row
                ]
                for row in normed2
            ]
            for row_index, row in enumerate(hidden):
                for time_index, vector in enumerate(row):
                    for offset in range(self.d):
                        vector[offset] += ffn_out[row_index][time_index][offset]
            new_past.append(
                (
                    [
                        (list(layer_keys[row_index]) if past is not None else [])
                        + keys[row_index]
                        for row_index in range(len(rows))
                    ],
                    [
                        (list(layer_values[row_index]) if past is not None else [])
                        + values[row_index]
                        for row_index in range(len(rows))
                    ],
                )
            )
        logits: list[list[list[float]]] = []
        for row in hidden:
            row_logits = []
            for vector in row:
                normed_vector = _rmsnorm(vector, self.norm_gain)
                row_logits.append(_matvec(normed_vector, self.lm_head))
            logits.append(row_logits)
        return logits, tuple(new_past)


class TinyPureBackend:
    """Self-test-only backend around :class:`TinyPureCausalLM`."""

    pad_token_id = 0

    def __init__(self, model: TinyPureCausalLM, tokenizer: Any):
        self.model = model
        self.tokenizer = tokenizer

    def describe(self) -> str:
        return f"pure-python tiny GQA (d={self.model.d}, vocab={self.model.vocab})"

    def encode(self, text: str) -> list[int]:
        return list(self.tokenizer.encode(text, add_special_tokens=True))

    def build_prefix(self, ids: Sequence[int]) -> PrefixState:
        if not ids:
            return PrefixState(ids=tuple(ids), past=None)
        _, past = self.model.forward(
            [list(ids)], [[1] * len(ids)], [list(range(len(ids)))], None
        )
        return PrefixState(ids=tuple(ids), past=past)

    def _raw_logprobs(
        self,
        sequences: Sequence[Sequence[int]],
        prefix_len: int,
        past: Any,
    ) -> list[list[float]]:
        # See ``TorchBackend._raw_logprobs``: never forward an all-masked row.
        rows = [
            list(sequence) if sequence else [self.pad_token_id]
            for sequence in sequences
        ]
        batch = build_token_batch(rows, prefix_len)
        logits, _ = self.model.forward(
            rows,
            [list(row) for row in batch.attention_mask],
            [list(row) for row in batch.position_ids],
            past,
        )
        raw: list[list[float]] = []
        for row_index, ids in enumerate(rows):
            logprobs = [
                _softmax_logprobs(logits[row_index][time_index])
                for time_index in range(len(ids) - 1)
            ]
            raw.append(
                [
                    logprobs[time_index][ids[time_index + 1]]
                    for time_index in range(len(ids) - 1)
                ]
            )
        return raw

    def suffix_logprobs(
        self,
        state: PrefixState,
        suffixes: Sequence[Sequence[int]],
        prefix_len: int,
        max_batch_seqs: int,
    ) -> list[list[float]]:
        plan = list(plan_sequence_batches(suffixes, max_batch_seqs))
        if not plan:
            return []
        past = None
        if state.past is not None:
            past = expand_kv_cache(state.past, len(plan[0][0]))
            if past is None:
                raise ScoringError("pure-python KV cache failed to expand")
        results: list[list[float]] = []
        for chunk, keep in plan:
            raw = self._raw_logprobs(chunk, prefix_len, past)
            rows = [
                trim_token_logprobs(row, len(sequence))
                for row, sequence in zip(raw, chunk)
            ]
            results.extend(rows[:keep])
        return results

    def token_logprobs(self, ids: Sequence[int]) -> list[float]:
        raw = self._raw_logprobs([list(ids)], 0, None)[0]
        return trim_token_logprobs(raw, len(ids))


# --------------------------------------------------------------------------- #
# JSONL / JSONL.GZ streaming I/O
# --------------------------------------------------------------------------- #


def _path_is_gzip(path: Path) -> bool:
    if str(path).endswith(".gz"):
        return True
    try:
        with open(path, "rb") as handle:
            return handle.read(2) == b"\x1f\x8b"
    except OSError:
        return False


@contextlib.contextmanager
def _open_text_reader(path: Path) -> Iterator[io.TextIOBase]:
    with open(path, "rb") as raw:
        stream: Any = raw
        if _path_is_gzip(path):
            stream = gzip.GzipFile(fileobj=raw, mode="rb")
        text = io.TextIOWrapper(stream, encoding="utf-8", newline="\n")
        try:
            yield text
        finally:
            with contextlib.suppress(Exception):
                text.detach()


def iter_json_rows(path: Path) -> Iterator[dict[str, Any]]:
    """Stream parsed rows out of a ``.jsonl`` / ``.jsonl.gz`` file."""
    with _open_text_reader(path) as handle:
        for number, line in enumerate(handle, start=1):
            line = line.strip()
            if not line:
                continue
            try:
                row = json.loads(line)
            except json.JSONDecodeError as error:
                raise ScoringError(
                    f"{path}:{number}: invalid JSON ({error})"
                ) from error
            if not isinstance(row, dict):
                raise ScoringError(f"{path}:{number}: row is not a JSON object")
            yield row


def count_jsonl_rows(path: Path) -> int:
    """Number of non-blank lines, for the ETA only."""
    with _open_text_reader(path) as handle:
        return sum(1 for line in handle if line.strip())


class AtomicJsonlWriter:
    """Write JSONL to ``<path>.tmp`` and rename on success.

    A crash therefore never leaves a half-written training file behind, and
    ``--resume`` can trust whatever file it finds.
    """

    def __init__(self, path: Path):
        self.path = path
        self.tmp = Path(str(path) + ".tmp")
        self._raw: Any = None
        self._sink: Any = None

    def __enter__(self) -> AtomicJsonlWriter:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self._raw = open(self.tmp, "wb")
        if _path_is_gzip(self.path):
            self._sink = gzip.GzipFile(
                filename="", fileobj=self._raw, mode="wb", mtime=0
            )
        else:
            self._sink = self._raw
        return self

    def write(self, row: dict[str, Any]) -> None:
        line = json.dumps(row, ensure_ascii=False) + "\n"
        self._sink.write(line.encode("utf-8"))

    def flush(self) -> None:
        self._sink.flush()
        self._raw.flush()

    def _close(self) -> None:
        """Close the sink (the gzip trailer is written here) and the raw file.

        A failing close must not be swallowed: the file would be published
        without its gzip trailer, i.e. corrupt.  The raw handle is always closed
        first, then the original error is re-raised.
        """
        failure: BaseException | None = None
        try:
            self._sink.close()
        except BaseException as error:  # noqa: BLE001 - re-raised below
            failure = error
        with contextlib.suppress(Exception):
            self._raw.close()
        if failure is not None:
            raise failure

    def __exit__(
        self, exc_type: object, exc: object, traceback: object
    ) -> bool:
        if exc_type is not None:
            with contextlib.suppress(BaseException):
                self._close()
            with contextlib.suppress(OSError):
                self.tmp.unlink()
            return False
        try:
            self._close()
            os.replace(self.tmp, self.path)
        except BaseException:
            with contextlib.suppress(OSError):
                self.tmp.unlink()
            raise
        return False


def row_payload(row: dict[str, Any]) -> dict[str, Any]:
    """The row without the three fields this tool appends."""
    return {key: value for key, value in row.items() if key not in OUR_FIELDS}


# --------------------------------------------------------------------------- #
# Coverage bookkeeping and the report
# --------------------------------------------------------------------------- #


@dataclass
class _Bucket:
    groups: int = 0
    candidates: int = 0
    left_valid: int = 0
    right_slots: int = 0
    right_valid: int = 0
    gold_slots: int = 0
    gold_valid: int = 0

    def merge(self, other: _Bucket) -> None:
        self.groups += other.groups
        self.candidates += other.candidates
        self.left_valid += other.left_valid
        self.right_slots += other.right_slots
        self.right_valid += other.right_valid
        self.gold_slots += other.gold_slots
        self.gold_valid += other.gold_valid

    def as_row(self) -> dict[str, Any]:
        return {
            "groups": self.groups,
            "candidates": self.candidates,
            "left_logp_ratio": _ratio(self.left_valid, self.candidates),
            "right_gain_ratio": _ratio(self.right_valid, self.right_slots),
            "gold_ratio": _ratio(self.gold_valid, self.gold_slots),
        }

    def as_coverage(self) -> dict[str, Any]:
        return {
            "left_logp": {
                "valid": self.left_valid,
                "slots": self.candidates,
                "ratio": _ratio(self.left_valid, self.candidates),
            },
            "right_gain": {
                "valid": self.right_valid,
                "slots": self.right_slots,
                "ratio": _ratio(self.right_valid, self.right_slots),
            },
            "gold": {
                "valid": self.gold_valid,
                "slots": self.gold_slots,
                "ratio": _ratio(self.gold_valid, self.gold_slots),
            },
        }


def _ratio(numerator: int, denominator: int) -> float | None:
    if denominator <= 0:
        return None
    return numerator / denominator


@dataclass
class Coverage:
    """Coverage counters over every row that ended up in the output file."""

    total: _Bucket = field(default_factory=_Bucket)
    style: dict[str, _Bucket] = field(default_factory=dict)
    task: dict[str, _Bucket] = field(default_factory=dict)
    max_right_chars: int = DEFAULT_MAX_RIGHT_CHARS

    def add(self, row: dict[str, Any]) -> None:
        left = row.get(FIELD_LEFT)
        gains = row.get(FIELD_RIGHT)
        scores = row.get(FIELD_SCORES)
        for name, values in (
            (FIELD_LEFT, left),
            (FIELD_RIGHT, gains),
            (FIELD_SCORES, scores),
        ):
            if not isinstance(values, list):
                raise ScoringError(f"output row is missing {name}")
        if not (len(left) == len(gains) == len(scores)):
            raise ScoringError("output row has misaligned minicpm_* arrays")
        has_gold = bool(row.get("gold"))
        # Slots that *should* carry a right gain come from the row's own context
        # state, not from the values we happened to produce: a coverage report
        # that counts only successes is not a coverage report.
        expects_right = bool(
            resolve_context_slot(
                row.get("right"),
                row.get("right_state"),
                self.max_right_chars,
                keep_tail=False,
            )
        )
        bucket = _Bucket(
            groups=1,
            candidates=len(left),
            left_valid=sum(value is not None for value in left),
            right_slots=len(gains) if expects_right else 0,
            right_valid=sum(value is not None for value in gains),
            gold_slots=1 if has_gold else 0,
            gold_valid=1 if has_gold and left and left[0] is not None else 0,
        )
        self.total.merge(bucket)
        style = str(row.get("style") or "unknown")
        self.style.setdefault(style, _Bucket()).merge(bucket)
        self.task.setdefault(str(row.get("task") or "unknown"), _Bucket()).merge(bucket)

    def as_report(self) -> dict[str, Any]:
        return {
            "coverage": self.total.as_coverage(),
            "style_coverage": {
                name: bucket.as_row() for name, bucket in sorted(self.style.items())
            },
            "task_coverage": {
                name: bucket.as_row() for name, bucket in sorted(self.task.items())
            },
        }


def _format_seconds(seconds: float) -> str:
    if not math.isfinite(seconds) or seconds < 0:
        return "--:--"
    total = int(seconds + 0.5)
    return f"{total // 60:02d}:{total % 60:02d}"


def _percent(ratio: float | None) -> str:
    return "n/a" if ratio is None else f"{100.0 * ratio:.1f}%"


def write_report(path: Path, payload: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = Path(str(path) + ".tmp")
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump(payload, handle, ensure_ascii=False, indent=2, sort_keys=True)
        handle.write("\n")
    os.replace(tmp, path)


# --------------------------------------------------------------------------- #
# Environment: device, dtype, model loading
# --------------------------------------------------------------------------- #

TORCH_DTYPES = {
    "fp16": "float16",
    "bf16": "bfloat16",
    "fp32": "float32",
}


def pick_device(torch: Any, requested: str) -> str:
    """``auto`` prefers CUDA, then Apple MPS, then CPU."""
    requested = (requested or "auto").strip().lower()
    if requested != "auto":
        return requested
    if torch.cuda.is_available():
        return "cuda"
    mps = getattr(torch.backends, "mps", None)
    if mps is not None and mps.is_available():
        return "mps"
    return "cpu"


def pick_dtype(torch: Any, requested: str, device: str) -> tuple[Any, str]:
    """Resolve ``auto`` to fp16/bf16/fp32 and return ``(dtype, name)``.

    ``auto`` follows what the hardware does well: pre-Ampere CUDA parts (T4,
    compute < 8.0) have no native BF16, Ampere and newer prefer BF16, CPU is
    always FP32 because half precision there is slow and poorly supported.
    """
    requested = (requested or "auto").strip().lower()
    name = requested
    if requested == "auto":
        if device == "cuda":
            major, _minor = torch.cuda.get_device_capability(0)
            name = "bf16" if major >= 8 else "fp16"
        elif device == "mps":
            name = "fp16"
        else:
            name = "fp32"
    if device == "cpu" and name in ("fp16", "bf16"):
        print(
            f"note: {name} on CPU is unsupported here; using fp32 instead",
            file=sys.stderr,
        )
        name = "fp32"
    return getattr(torch, TORCH_DTYPES[name]), name


def _describe_device(torch: Any, device: str) -> str:
    try:
        if device == "cuda":
            name = torch.cuda.get_device_name(0)
            total = torch.cuda.get_device_properties(0).total_memory / (1 << 30)
            return f"cuda ({name}, {total:.1f} GiB)"
        if device == "cpu":
            return "cpu"
        return device
    except Exception:  # pragma: no cover - driver dependent
        return device


def load_torch_backend(args: argparse.Namespace) -> tuple[TorchBackend, dict[str, Any]]:
    """Load the tokenizer and the causal LM, returning the scoring backend."""
    try:
        import torch
    except ImportError as error:
        raise ScoringError(
            "torch is required for real scoring (pip install torch); "
            "--self-test does not need it"
        ) from error
    try:
        import transformers
        from transformers import AutoModelForCausalLM, AutoTokenizer
    except ImportError as error:
        raise ScoringError(
            "transformers is required for real scoring "
            "(pip install transformers); --self-test does not need it"
        ) from error

    device = pick_device(torch, args.device)
    try:
        torch.empty(0, device=device)
    except Exception as error:
        raise ScoringError(f"cannot use device {device!r}: {error}") from error
    torch_dtype, dtype_name = pick_dtype(torch, args.dtype, device)
    device_label = _describe_device(torch, device)
    print(f"[model] {args.model} | {device_label} | dtype={dtype_name}", flush=True)

    try:
        tokenizer = AutoTokenizer.from_pretrained(args.model)
    except Exception as error:
        raise ScoringError(f"cannot load tokenizer {args.model}: {error}") from error
    load_kwargs: dict[str, Any] = {"low_cpu_mem_usage": True}
    try:
        model = AutoModelForCausalLM.from_pretrained(
            args.model, torch_dtype=torch_dtype, **load_kwargs
        )
    except TypeError:
        # transformers >= 4.56 renamed ``torch_dtype`` to ``dtype``.
        model = AutoModelForCausalLM.from_pretrained(
            args.model, dtype=torch_dtype, **load_kwargs
        )
    except Exception as error:
        raise ScoringError(f"cannot load model {args.model}: {error}") from error
    model.to(device)
    model.eval()

    backend = TorchBackend(tokenizer, model, device, torch_dtype, torch)
    info = {
        "model": args.model,
        "device": device,
        "device_label": device_label,
        "dtype": dtype_name,
        "torch": getattr(torch, "__version__", "?"),
        "transformers": getattr(transformers, "__version__", "?"),
        "vocab_size": int(getattr(model.config, "vocab_size", 0) or 0),
        "backend": backend.describe(),
    }
    return backend, info


# --------------------------------------------------------------------------- #
# The scoring run
# --------------------------------------------------------------------------- #


def _validate_args(args: argparse.Namespace) -> None:
    if not math.isfinite(args.right_weight):
        raise ScoringError("--right-weight must be a finite number")
    if not math.isfinite(args.right_clamp) or args.right_clamp <= 0:
        raise ScoringError("--right-clamp must be a finite number > 0")
    if args.max_left_chars < 0:
        raise ScoringError("--max-left-chars must be >= 0")
    if args.max_right_chars < 0:
        raise ScoringError("--max-right-chars must be >= 0")
    if args.max_batch_seqs < 1:
        raise ScoringError("--max-batch-seqs must be >= 1")
    if args.limit is not None and args.limit < 0:
        raise ScoringError("--limit must be >= 0")
    if not args.input.exists():
        raise ScoringError(f"input does not exist: {args.input}")
    if str(args.input.resolve()) == str(args.output.resolve()):
        raise ScoringError("--output must differ from --input")


def _resume_iterator(
    output: Path, resume: bool
) -> Iterator[dict[str, Any]] | None:
    if not resume or not output.exists():
        return None
    return iter_json_rows(output)


def run_scoring(
    args: argparse.Namespace,
    backend: Any = None,
    *,
    progress_every: int = PROGRESS_EVERY,
    quiet: bool = False,
) -> dict[str, Any]:
    """Score ``--input`` into ``--output`` and return the report payload."""
    _validate_args(args)
    started = time.monotonic()
    info: dict[str, Any] = {"backend": "injected"}
    if backend is None:
        backend, info = load_torch_backend(args)
    elif not quiet:
        print(f"[backend] {backend.describe()}", flush=True)

    input_rows_total = count_jsonl_rows(args.input)
    limit = args.limit
    planned = input_rows_total if limit is None else min(input_rows_total, limit)
    if not quiet:
        print(
            f"[plan] input={args.input} rows={input_rows_total} "
            f"planned={planned} output={args.output} resume={args.resume}",
            flush=True,
        )

    coverage = Coverage(max_right_chars=args.max_right_chars)
    resumed = 0
    scored = 0
    written = 0
    model_seconds = 0.0
    last_tick_time = started
    last_tick_written = 0
    stream = iter_json_rows(args.input)
    rows = stream if limit is None else itertools.islice(stream, limit)
    resume_stream = _resume_iterator(args.output, args.resume)
    try:
        with AtomicJsonlWriter(args.output) as writer:
            for row in rows:
                if resume_stream is not None:
                    existing = next(resume_stream, None)
                    if existing is None:
                        resume_stream = None
                    else:
                        if row_payload(existing) != row_payload(row):
                            raise ScoringError(
                                "--resume output does not match the input "
                                f"at row {written + 1}; delete {args.output} "
                                "or drop --resume"
                            )
                        coverage.add(existing)
                        writer.write(existing)
                        resumed += 1
                        written += 1
                        continue
                group = build_group(
                    row,
                    max_left_chars=args.max_left_chars,
                    max_right_chars=args.max_right_chars,
                )
                group_started = time.monotonic()
                result = score_group(
                    backend,
                    group,
                    right_weight=args.right_weight,
                    right_clamp=args.right_clamp,
                    max_batch_seqs=args.max_batch_seqs,
                )
                model_seconds += time.monotonic() - group_started
                output_row = dict(row)
                output_row.update(result.as_fields())
                coverage.add(output_row)
                writer.write(output_row)
                scored += 1
                written += 1
                if progress_every > 0 and written % progress_every == 0:
                    writer.flush()
                    now = time.monotonic()
                    window = max(now - last_tick_time, 1e-9)
                    rate = (written - last_tick_written) / window
                    remaining = max(planned - written, 0)
                    eta = remaining / rate if rate > 0 else float("inf")
                    last_tick_time = now
                    last_tick_written = written
                    if not quiet:
                        bucket = coverage.total
                        left_ratio = _ratio(bucket.left_valid, bucket.candidates)
                        right_ratio = _ratio(bucket.right_valid, bucket.right_slots)
                        gold_ratio = _ratio(bucket.gold_valid, bucket.gold_slots)
                        print(
                            f"[{written}/{planned}] {rate:.1f} groups/s | "
                            f"left {_percent(left_ratio)} "
                            f"right {_percent(right_ratio)} "
                            f"gold {_percent(gold_ratio)} | "
                            f"eta {_format_seconds(eta)}",
                            flush=True,
                        )
            if (
                limit is None
                and resume_stream is not None
                and next(resume_stream, None) is not None
            ):
                raise ScoringError(
                    f"{args.output} has more rows than {args.input}; "
                    "delete it or drop --resume"
                )
    finally:
        stream.close()
        if resume_stream is not None:
            resume_stream.close()

    elapsed = time.monotonic() - started
    bucket = coverage.total
    report: dict[str, Any] = {
        "input": str(args.input),
        "output": str(args.output),
        "params": {
            "max_left_chars": args.max_left_chars,
            "max_right_chars": args.max_right_chars,
            "right_weight": args.right_weight,
            "right_clamp": args.right_clamp,
            "max_batch_seqs": args.max_batch_seqs,
            "limit": limit,
        },
        "model": info,
        "groups_total": bucket.groups,
        "groups_scored": scored,
        "groups_resumed": resumed,
        "candidates_total": bucket.candidates,
        "timing": {
            "elapsed_s": elapsed,
            "scoring_s": model_seconds,
            "mean_ms_per_group": (
                1000.0 * model_seconds / scored if scored else None
            ),
            "groups_per_s": scored / model_seconds if model_seconds > 0 else None,
        },
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    report.update(coverage.as_report())
    write_report(args.report, report)
    if not quiet:
        mean_ms = report["timing"]["mean_ms_per_group"]
        speed = f"{mean_ms:.1f} ms/group" if mean_ms is not None else "n/a"
        print(
            f"[done] groups={bucket.groups} scored={scored} resumed={resumed} "
            f"candidates={bucket.candidates} {speed} "
            f"elapsed={_format_seconds(elapsed)}",
            flush=True,
        )
        print(
            f"[coverage] left {_percent(_ratio(bucket.left_valid, bucket.candidates))} "
            f"right {_percent(_ratio(bucket.right_valid, bucket.right_slots))} "
            f"gold {_percent(_ratio(bucket.gold_valid, bucket.gold_slots))} "
            f"| report {args.report}",
            flush=True,
        )
    return report


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Score Phase 8 JSONL(.gz) samples with exact whole-string MiniCPM "
            "log-likelihoods (left semantic score + right-context mutual "
            "information gain)."
        ),
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument("--input", type=Path, help=".jsonl or .jsonl.gz dataset")
    parser.add_argument("--output", type=Path, help=".jsonl or .jsonl.gz destination")
    parser.add_argument("--model", default=DEFAULT_MODEL, help="HF model id or path")
    parser.add_argument(
        "--dtype",
        default="auto",
        choices=("auto", "fp16", "bf16", "fp32"),
        help="auto: fp16 below compute 8.0, bf16 on Ampere+, fp32 on CPU",
    )
    parser.add_argument("--device", default="auto", help="auto, cuda, cuda:1, mps, cpu")
    parser.add_argument(
        "--max-left-chars",
        type=int,
        default=DEFAULT_MAX_LEFT_CHARS,
        help="keep the last N characters of the left context",
    )
    parser.add_argument(
        "--max-right-chars",
        type=int,
        default=DEFAULT_MAX_RIGHT_CHARS,
        help="keep the first N characters of the right context",
    )
    parser.add_argument(
        "--right-weight",
        type=float,
        default=DEFAULT_RIGHT_WEIGHT,
        help="weight of the clamped right-context gain",
    )
    parser.add_argument(
        "--right-clamp",
        type=float,
        default=DEFAULT_RIGHT_CLAMP,
        help="clamp |right gain| to this many nats",
    )
    parser.add_argument(
        "--max-batch-seqs",
        type=int,
        default=DEFAULT_MAX_BATCH_SEQS,
        help="sequences per forward, lower it if long groups run out of memory",
    )
    parser.add_argument("--limit", type=int, default=None, help="only the first N rows")
    parser.add_argument(
        "--resume", action="store_true", help="skip rows already present in --output"
    )
    parser.add_argument(
        "--report",
        type=Path,
        default=Path("target/minicpm_teacher_report.json"),
        help="statistics JSON: coverage, gold coverage, ms/group, per style",
    )
    parser.add_argument("--self-test", action="store_true", help="run the self-test")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test()
    if args.input is None or args.output is None:
        parser.error("--input and --output are required (or use --self-test)")
    try:
        run_scoring(args)
    except ScoringError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    return 0


# --------------------------------------------------------------------------- #
# Self-test
# --------------------------------------------------------------------------- #


class MergeTokenizer:
    """Character tokenizer with BPE-style merges, for boundary-merge tests."""

    def __init__(self, alphabet: str, merges: Sequence[tuple[str, str]] = ()):
        self.bos_id = 0
        self._ids = {char: index + 1 for index, char in enumerate(alphabet)}
        self._merges: dict[tuple[int, int], int] = {}
        next_id = len(alphabet) + 1
        for left, right in merges:
            self._merges[(self._ids[left], self._ids[right])] = next_id
            next_id += 1
        self.vocab_size = next_id

    def encode(self, text: str, add_special_tokens: bool = True) -> list[int]:
        ids = [self._ids[char] for char in text]
        while True:
            merged: list[int] = []
            changed = False
            index = 0
            while index < len(ids):
                if index + 1 < len(ids):
                    token = self._merges.get((ids[index], ids[index + 1]))
                    if token is not None:
                        merged.append(token)
                        index += 2
                        changed = True
                        continue
                merged.append(ids[index])
                index += 1
            ids = merged
            if not changed:
                break
        if add_special_tokens:
            ids = [self.bos_id] + ids
        return ids


def _try_torch_backend(tokenizer: Any, vocab_size: int) -> TorchBackend | None:
    """Tiny random ``LlamaForCausalLM`` when torch+transformers are installed."""
    try:
        import torch
        from transformers import LlamaConfig, LlamaForCausalLM
    except Exception:
        return None
    torch.manual_seed(0)
    config = LlamaConfig(
        vocab_size=max(vocab_size, 32) + 4,
        hidden_size=64,
        intermediate_size=128,
        num_hidden_layers=2,
        num_attention_heads=4,
        num_key_value_heads=2,
    )
    config._attn_implementation = "eager"
    model = LlamaForCausalLM(config).eval()
    for parameter in model.parameters():
        parameter.requires_grad_(False)
    try:
        model = model.double()
    except Exception:  # pragma: no cover - some builds dislike float64
        model = model.float()
    return TorchBackend(tokenizer, model, torch.device("cpu"), model.dtype, torch)


def _build_tiny_backend(tokenizer: Any) -> tuple[Any, str]:
    backend = _try_torch_backend(tokenizer, tokenizer.vocab_size)
    if backend is not None:
        return backend, f"transformers.LlamaForCausalLM ({backend.describe()})"
    model = TinyPureCausalLM(vocab=max(tokenizer.vocab_size, 32) + 4)
    backend = TinyPureBackend(model, tokenizer)
    return backend, f"pure-python tiny GQA (d_model={model.d}, vocab={model.vocab})"


def _check(label: str, ok: bool, detail: str, failures: list[str]) -> None:
    status = "ok  " if ok else "FAIL"
    print(f"  [{status}] {label}: {detail}", flush=True)
    if not ok:
        failures.append(f"{label}: {detail}")


def _max_error(left: Sequence[Any], right: Sequence[Any]) -> float:
    errors = []
    for got, want in zip(left, right):
        if got is None or want is None:
            if got is not want:
                return float("inf")
            continue
        errors.append(abs(float(got) - float(want)))
    return max(errors) if errors else 0.0


def _self_test_numeric(failures: list[str], tolerance: float = 1e-4) -> None:
    print("[self-test] numeric: shared KV cache vs independent full forwards")
    alphabet = "我们今天下午开会见吧好"
    left = "我们今天"
    right = "下午开会"
    candidates = ("见", "吧好")

    plain = MergeTokenizer(alphabet)
    backend, label = _build_tiny_backend(plain)
    print(f"  model: {label}", flush=True)

    # Scenario A: no BPE boundary merging -- ids_L is a full token prefix.
    group_plain = Group(left=left, right=right, candidates=candidates)
    ids_left = backend.encode(left)
    sequences = [ids_left] + [backend.encode(left + text) for text in candidates]
    common = shared_token_prefix(sequences)
    _check(
        "no-merge case keeps ids_L as a token prefix",
        common == len(ids_left),
        f"shared={common} len(ids_L)={len(ids_left)}",
        failures,
    )
    fast = score_group(
        backend, group_plain, right_weight=0.5, right_clamp=8.0, max_batch_seqs=3
    )
    memo: dict[tuple[int, ...], float] = {}
    left_ref, gain_ref = reference_group_values(backend, group_plain, memo)
    left_error = _max_error(fast.left_logp, left_ref)
    gain_error = _max_error(fast.right_gain, gain_ref)
    _check(
        "S_L(c) matches logP(L+c)-logP(L)",
        left_error < tolerance,
        f"max |diff| = {left_error:.3e} (tol {tolerance:g})",
        failures,
    )
    _check(
        "G_R(c) matches the mutual-information gain",
        gain_error < tolerance,
        f"max |diff| = {gain_error:.3e} (tol {tolerance:g})",
        failures,
    )

    # Scenario B: the last left character merges with the first candidate
    # character, so ``p < len(ids_L)`` and no per-token cancellation is valid.
    merged = MergeTokenizer(alphabet, merges=[("天", "见")])
    backend_merged, _ = _build_tiny_backend(merged)
    ids_left = backend_merged.encode(left)
    sequences = [ids_left] + [backend_merged.encode(left + text) for text in candidates]
    common = shared_token_prefix(sequences)
    _check(
        "BPE boundary merge shortens the shared prefix",
        common < len(ids_left),
        f"shared={common} len(ids_L)={len(ids_left)}"
        f" -> prefix_len={plan_prefix_len(sequences)}",
        failures,
    )
    fast = score_group(
        backend_merged,
        group_plain,
        right_weight=0.5,
        right_clamp=8.0,
        max_batch_seqs=3,
    )
    left_ref, gain_ref = reference_group_values(backend_merged, group_plain, {})
    left_error = _max_error(fast.left_logp, left_ref)
    gain_error = _max_error(fast.right_gain, gain_ref)
    _check(
        "S_L(c) stays exact under boundary merging",
        left_error < tolerance,
        f"max |diff| = {left_error:.3e} (tol {tolerance:g})",
        failures,
    )
    _check(
        "G_R(c) stays exact under boundary merging",
        gain_error < tolerance,
        f"max |diff| = {gain_error:.3e} (tol {tolerance:g})",
        failures,
    )

    # Scenario C: multi-chunk batching (more sequences than --max-batch-seqs).
    many = Group(left=left, right=right, candidates=candidates * 3 + ("好",))
    fast = score_group(
        backend, many, right_weight=0.5, right_clamp=8.0, max_batch_seqs=2
    )
    left_ref, gain_ref = reference_group_values(backend, many, memo)
    left_error = _max_error(fast.left_logp, left_ref)
    gain_error = _max_error(fast.right_gain, gain_ref)
    _check(
        "chunked batches match (batch size 2 < 12 sequences)",
        left_error < tolerance and gain_error < tolerance,
        f"S_L {left_error:.3e}, G_R {gain_error:.3e}",
        failures,
    )
    _check(
        "duplicate candidates share one score",
        len(set(fast.left_logp)) <= len(set(many.candidates)),
        f"{len(fast.left_logp)} slots, {len(set(many.candidates))} distinct texts",
        failures,
    )

    # Scenario D: the teacher scalar, including clamp and weights.
    fast = score_group(
        backend,
        group_plain,
        right_weight=0.5,
        right_clamp=0.25,
        max_batch_seqs=3,
    )
    expected = [
        None
        if left_value is None or gain_value is None
        else left_value + 0.5 * max(-0.25, min(0.25, gain_value))
        for left_value, gain_value in zip(fast.left_logp, fast.right_gain)
    ]
    error = _max_error(fast.scores, expected)
    _check(
        "score = S_L + right_weight * clamp(G_R)",
        error < 1e-12,
        f"max |diff| = {error:.3e}",
        failures,
    )
    no_right = Group(left=left, right="", candidates=candidates)
    fast_no_right = score_group(
        backend, no_right, right_weight=0.5, right_clamp=8.0, max_batch_seqs=3
    )
    _check(
        "no right text -> right gain None and score == S_L",
        all(value is None for value in fast_no_right.right_gain)
        and list(fast_no_right.scores) == list(fast_no_right.left_logp),
        f"gains={list(fast_no_right.right_gain)}",
        failures,
    )


def _self_test_degraded(failures: list[str], backend: Any) -> None:
    """When the cache cannot be reused the scores must still be exact."""
    print("[self-test] fallback: unusable KV cache stays exact")
    if not isinstance(backend, TorchBackend):
        print("  [skip] needs the HuggingFace backend (torch is not installed)")
        return
    print("  (the warning below is expected: the fallback is forced here)")
    group = Group(left="我们今天", right="下午开会", candidates=("见", "吧好", "好"))
    left_ref, gain_ref = reference_group_values(backend, group)
    saved_expand = globals()["expand_kv_cache"]
    saved_truncate = globals()["truncate_kv_cache"]
    try:
        globals()["expand_kv_cache"] = lambda past, batch_size: None
        degraded = score_group(
            backend, group, right_weight=0.5, right_clamp=8.0, max_batch_seqs=2
        )
        globals()["expand_kv_cache"] = saved_expand
        globals()["truncate_kv_cache"] = lambda past, length: False
        # More sequences than the batch size, so the second chunk must crop.
        truncated = score_group(
            backend, group, right_weight=0.5, right_clamp=8.0, max_batch_seqs=2
        )
    finally:
        globals()["expand_kv_cache"] = saved_expand
        globals()["truncate_kv_cache"] = saved_truncate
    for label, result in (
        ("no cache expansion", degraded),
        ("no cache truncation", truncated),
    ):
        left_error = _max_error(result.left_logp, left_ref)
        gain_error = _max_error(result.right_gain, gain_ref)
        _check(
            label,
            left_error < 1e-4 and gain_error < 1e-4,
            f"S_L {left_error:.3e}, G_R {gain_error:.3e}",
            failures,
        )
    _check(
        "the fallback is announced once",
        backend._warned_expand,
        "warning emitted on stderr",
        failures,
    )


def _self_test_states(failures: list[str], backend: Any) -> None:
    print("[self-test] context states: unknown/empty/text")
    base_row = {
        "task": "continuation",
        "style": "continuation_whole",
        "gold": "见",
        "rivals": ["吧"],
        "left": "我们今天",
        "left_state": "text",
        "right": "下午开会",
        "right_state": "text",
    }
    unknown_left = dict(base_row, left_state="unknown")
    unknown_right = dict(base_row, right_state="unknown")
    empty_left = dict(base_row, left="", left_state="empty")
    empty_right = dict(base_row, right="", right_state="empty")

    group = build_group(unknown_left, max_left_chars=128, max_right_chars=48)
    _check(
        "left_state=unknown drops the left text",
        group.left == "",
        f"left={group.left!r}",
        failures,
    )
    group = build_group(unknown_right, max_left_chars=128, max_right_chars=48)
    _check(
        "right_state=unknown drops the right text",
        group.right == "",
        f"right={group.right!r}",
        failures,
    )
    group = build_group(empty_left, max_left_chars=128, max_right_chars=48)
    _check("left_state=empty drops the left text", group.left == "", "ok", failures)
    group = build_group(empty_right, max_left_chars=128, max_right_chars=48)
    _check("right_state=empty drops the right text", group.right == "", "ok", failures)

    with_left = Group(left="我们今天", right="", candidates=("见", "吧"))
    without_left = Group(left="", right="", candidates=("见", "吧"))
    fast_left = score_group(backend, with_left, max_batch_seqs=4)
    fast_empty = score_group(backend, without_left, max_batch_seqs=4)
    _check(
        "the left context actually changes the score",
        any(
            got is not None and want is not None and abs(got - want) > 1e-6
            for got, want in zip(fast_left.left_logp, fast_empty.left_logp)
        ),
        f"with={fast_left.left_logp} without={fast_empty.left_logp}",
        failures,
    )
    _check(
        "unknown right context yields None gains, never 0.0",
        all(value is None for value in fast_empty.right_gain)
        and all(value is not None for value in fast_empty.left_logp),
        f"gains={fast_empty.right_gain}",
        failures,
    )
    clipped = build_group(
        dict(base_row, left="X" * 500, right="Y" * 500),
        max_left_chars=8,
        max_right_chars=5,
    )
    _check(
        "context windows clip from the correct side",
        len(clipped.left) <= 8 and len(clipped.right) <= 5,
        f"|left|={len(clipped.left)} |right|={len(clipped.right)}",
        failures,
    )


def _expected_slots(row: dict[str, Any]) -> int:
    """Candidate slots of a row: the gold reading plus every rival."""
    return (1 if row.get("gold") else 0) + len(row.get("rivals") or [])


def _self_test_io(failures: list[str], backend: Any) -> None:
    print("[self-test] io: .jsonl.gz round-trip, --resume, atomic writes")
    rows = [
        {
            "task": "continuation",
            "intent": 0,
            "left": "我们今天",
            "left_state": "text",
            "right": "下午开会",
            "right_state": "text",
            "input_raw": "j",
            "style": "continuation_short",
            "gold": "见",
            "rivals": ["吧", "好"],
            "base_scores": [1.5, 0.25, None],
            "ar_scores": [-1.25, -2.5, -3.0],
        },
        {
            "task": "standalone",
            "intent": 1,
            "left": "",
            "left_state": "empty",
            "right": "",
            "right_state": "empty",
            "input_raw": "wo",
            "style": "left_only",
            "gold": "好",
            "rivals": [],
        },
        {
            "task": "continuation",
            "intent": 0,
            "left": None,
            "left_state": "unknown",
            "right": "开会",
            "right_state": "text",
            "input_raw": "ni",
            "style": "both",
            "gold": "吧",
            "rivals": ["见", "好"],
            "ar_scores": [-0.5, None, -9.0],
        },
        {
            "task": "continuation",
            "intent": 2,
            "left": "我们",
            "left_state": "text",
            "right": "",
            "right_state": "unknown",
            "input_raw": "ta",
            "style": "right_only",
            "gold": "今天",
            "rivals": ["今天", "下午"],
        },
        {
            # No gold and no rival: still a row, still three (empty) arrays.
            "task": "insert_start",
            "intent": 2,
            "left": "我们",
            "left_state": "text",
            "right": "开会",
            "right_state": "text",
            "input_raw": "z",
            "style": "empty",
            "gold": "",
            "rivals": [],
        },
    ]
    directory = Path(tempfile.mkdtemp(prefix="minicpm-selftest-"))
    try:
        source = directory / "train.jsonl.gz"
        with gzip.open(source, "wt", encoding="utf-8", newline="\n") as handle:
            for row in rows:
                handle.write(json.dumps(row, ensure_ascii=False) + "\n")

        for suffix in (".jsonl.gz", ".jsonl"):
            target = directory / f"scored{suffix}"
            report_path = directory / f"report{suffix}.json"
            args = build_parser().parse_args(
                [
                    "--input",
                    str(source),
                    "--output",
                    str(target),
                    "--report",
                    str(report_path),
                    "--max-batch-seqs",
                    "3",
                ]
            )
            report = run_scoring(args, backend=backend, progress_every=2, quiet=True)
            written = list(iter_json_rows(target))
            _check(
                f"{suffix}: row count and order preserved",
                len(written) == len(rows)
                and [row["task"] for row in written] == [row["task"] for row in rows],
                f"{len(written)} rows",
                failures,
            )
            _check(
                f"{suffix}: original fields byte-identical",
                all(row_payload(a) == b for a, b in zip(written, rows)),
                "payload diff empty",
                failures,
            )
            _check(
                f"{suffix}: three aligned arrays appended",
                all(
                    len(row[FIELD_LEFT])
                    == len(row[FIELD_RIGHT])
                    == len(row[FIELD_SCORES])
                    == _expected_slots(row)
                    for row in written
                ),
                "aligned with [gold] + rivals",
                failures,
            )
            _check(
                f"{suffix}: candidate-free row keeps three empty arrays",
                any(
                    row[FIELD_LEFT] == []
                    and row[FIELD_RIGHT] == []
                    and row[FIELD_SCORES] == []
                    for row in written
                ),
                "empty lists, not missing keys",
                failures,
            )
            _check(
                f"{suffix}: no right text -> no right gain",
                all(
                    all(value is None for value in row[FIELD_RIGHT])
                    for row in written
                    if row["right_state"] != "text"
                )
                and all(
                    all(value is not None for value in row[FIELD_LEFT])
                    for row in written
                ),
                "None where unknown/empty",
                failures,
            )
            _check(
                f"{suffix}: report covers everything",
                report["groups_total"] == len(rows)
                and report["groups_scored"] == len(rows)
                and report["candidates_total"]
                == sum(_expected_slots(row) for row in rows)
                and report["coverage"]["left_logp"]["ratio"] == 1.0,
                f"groups={report['groups_total']} "
                f"cands={report['candidates_total']}",
                failures,
            )
            _check(
                f"{suffix}: report written",
                report_path.exists(),
                str(report_path.name),
                failures,
            )

        # --resume: append the missing rows and never duplicate what exists.
        target = directory / "partial.jsonl.gz"
        args = build_parser().parse_args(
            [
                "--input",
                str(source),
                "--output",
                str(target),
                "--report",
                str(directory / "partial-report.json"),
                "--limit",
                "2",
            ]
        )
        first = run_scoring(args, backend=backend, progress_every=0, quiet=True)
        partial = list(iter_json_rows(target))
        args = build_parser().parse_args(
            [
                "--input",
                str(source),
                "--output",
                str(target),
                "--report",
                str(directory / "partial-report.json"),
                "--resume",
            ]
        )
        second = run_scoring(args, backend=backend, progress_every=0, quiet=True)
        resumed_rows = list(iter_json_rows(target))
        _check(
            "resume: skipped rows are reused verbatim",
            partial == resumed_rows[: len(partial)] and first["groups_scored"] == 2,
            f"resumed={second['groups_resumed']}",
            failures,
        )
        _check(
            "resume: finishes the file without duplicates",
            len(resumed_rows) == len(rows)
            and [row["gold"] for row in resumed_rows] == [row["gold"] for row in rows]
            and second["groups_resumed"] == 2
            and second["groups_scored"] == len(rows) - 2,
            f"{len(resumed_rows)} rows, scored={second['groups_scored']}",
            failures,
        )
        _check(
            "resume: report covers resumed rows too",
            second["groups_total"] == len(rows)
            and second["coverage"]["left_logp"]["valid"]
            == first["coverage"]["left_logp"]["valid"]
            + sum(_expected_slots(row) for row in rows[2:]),
            f"total={second['groups_total']}",
            failures,
        )
        _check(
            "resume: re-running a finished file is a no-op",
            _resume_is_noop(source, target, directory, backend),
            "no model calls",
            failures,
        )

        # A corrupted prefix must fail closed and leave the file untouched.
        tampered = directory / "tampered.jsonl"
        tampered_rows = list(iter_json_rows(target))
        tampered_rows[0]["gold"] = "好"
        with open(tampered, "w", encoding="utf-8") as handle:
            for row in tampered_rows:
                handle.write(json.dumps(row, ensure_ascii=False) + "\n")
        before = tampered.read_bytes()
        args = build_parser().parse_args(
            [
                "--input",
                str(source),
                "--output",
                str(tampered),
                "--report",
                str(directory / "tampered-report.json"),
                "--resume",
            ]
        )
        failed = False
        try:
            run_scoring(args, backend=backend, progress_every=0, quiet=True)
        except ScoringError:
            failed = True
        _check(
            "resume: mismatched prefix fails closed, output untouched",
            failed
            and tampered.read_bytes() == before
            and not Path(str(tampered) + ".tmp").exists(),
            "ScoringError raised, bytes unchanged",
            failures,
        )

        # A failing close (a full disk while writing the gzip trailer) must
        # never publish a truncated training file.
        broken = directory / "broken.jsonl.gz"
        writer = AtomicJsonlWriter(broken)
        writer.__enter__()
        writer.write({"task": "continuation"})

        class _FailingSink:
            def write(self, data: bytes) -> None:
                return None

            def flush(self) -> None:
                return None

            def close(self) -> None:
                raise OSError("simulated disk full")

        writer._sink = _FailingSink()
        raised = False
        try:
            writer.__exit__(None, None, None)
        except OSError:
            raised = True
        _check(
            "a failing close never publishes the file",
            raised
            and not broken.exists()
            and not Path(str(broken) + ".tmp").exists(),
            "OSError propagated, nothing published",
            failures,
        )
    finally:
        for child in sorted(directory.rglob("*"), reverse=True):
            if child.is_file():
                child.unlink()
            else:
                child.rmdir()
        directory.rmdir()


def _resume_is_noop(source: Path, target: Path, directory: Path, backend: Any) -> bool:
    args = build_parser().parse_args(
        [
            "--input",
            str(source),
            "--output",
            str(target),
            "--report",
            str(directory / "noop-report.json"),
            "--resume",
        ]
    )

    class _Forbidden:
        def __getattr__(self, name: str) -> Any:
            raise AssertionError(f"resume touched the model ({name})")

    report = run_scoring(args, backend=_Forbidden(), progress_every=0, quiet=True)
    return report["groups_scored"] == 0


class _StubDynamicCache:
    """Shape of the 4.36-4.5x ``DynamicCache``: per-layer key/value lists."""

    def __init__(self, pairs: Sequence[tuple[Any, Any]]):
        self.key_cache = [pair[0] for pair in pairs]
        self.value_cache = [pair[1] for pair in pairs]

    @classmethod
    def from_legacy_cache(cls, pairs: Any) -> type:
        return cls(list(pairs))


def _self_test_cache_compat(failures: list[str]) -> None:
    """The KV-cache/argument shims, with duck-typed stubs (no torch needed)."""
    print("[self-test] transformers cache/argument compatibility")
    # A batch-1 cache: [layer][batch=1][time][features].
    prefix_k = [[[0.5, 1.5], [0.25, 0.75]]]
    prefix_v = [[[4.5, 5.5], [4.25, 4.75]]]

    # 1) legacy tuple layout (transformers <= 4.36, pure-Python tiny cache)
    legacy = (
        ([prefix_k[0]], [prefix_v[0]]),
        ([list(row) for row in prefix_k[0]], [list(row) for row in prefix_v[0]]),
    )
    expanded = expand_kv_cache(legacy, 3)
    _check(
        "legacy tuple cache repeats rows in order",
        isinstance(expanded, tuple)
        and [len(layer[0]) for layer in expanded[:1]] == [3]
        and [list(row) for row in expanded[0][0]] == [prefix_k[0]] * 3,
        f"{len(expanded)} layers, {len(expanded[0][0])} rows",
        failures,
    )

    # 2) DynamicCache with key_cache/value_cache (4.36-4.5x)
    stub = _StubDynamicCache(
        [
            ([prefix_k[0]], [prefix_v[0]]),
            ([prefix_k[0]], [prefix_v[0]]),
        ]
    )
    rebuilt = expand_kv_cache(stub, 2)
    _check(
        "DynamicCache key_cache/value_cache is rebuilt, not mutated",
        rebuilt is not None
        and rebuilt is not stub
        and len(stub.key_cache[0]) == 1
        and [list(row) for row in rebuilt.key_cache[0]] == [prefix_k[0]] * 2,
        f"{len(rebuilt.key_cache[0]) if rebuilt else 0} rows after expansion",
        failures,
    )

    # 3) unknown cache format degrades instead of corrupting scores
    class _Weird:
        pass

    _check(
        "unknown cache format returns None (= loud fallback)",
        expand_kv_cache(_Weird(), 4) is None,
        "caller degrades",
        failures,
    )

    # 4) truncate_kv_cache: v5 wants a negative token count, 4.38+ accepts it
    class _CropCache:
        def __init__(self, length: int, negative_only: bool):
            self.length = length
            self.negative_only = negative_only

        def get_seq_length(self) -> int:
            return self.length

        def crop(self, argument: int) -> None:
            if self.negative_only and argument > 0:
                raise ValueError("use a negative integer")
            self.length = self.length + argument if argument < 0 else argument

    _check(
        "truncate_kv_cache rolls a chunk back (negative-only crop)",
        truncate_kv_cache(_CropCache(9, negative_only=True), 4),
        "target 4 reached",
        failures,
    )
    cache_ok = _CropCache(9, negative_only=True)
    truncate_kv_cache(cache_ok, 4)
    _check(
        "truncated cache length", cache_ok.length == 4, str(cache_ok.length), failures
    )
    _check(
        "cache without crop is reported as unusable",
        not truncate_kv_cache(_Weird(), 4),
        "caller degrades",
        failures,
    )

    # 5) the ``past_key_values`` -> ``cache`` rename is picked from the signature
    class _Config:
        pad_token_id = 0
        vocab_size = 11

    class _Tokenizer:
        pad_token_id = 0

    class _CacheModel:
        """Signatures of the two shipped layouts; anything else is a TypeError."""

        config = _Config()

        def __init__(self) -> None:
            self.calls: list[dict[str, Any]] = []

        def __call__(self, **kwargs: Any) -> Any:
            return self.forward(**kwargs)

    class _NewCacheModel(_CacheModel):
        def forward(
            self,
            input_ids: Any = None,
            attention_mask: Any = None,
            position_ids: Any = None,
            cache: Any = None,
            use_cache: Any = None,
        ) -> Any:
            self.calls.append({"cache": cache})
            return {"ok": True}

    class _OldCacheModel(_CacheModel):
        def forward(
            self,
            input_ids: Any = None,
            attention_mask: Any = None,
            position_ids: Any = None,
            past_key_values: Any = None,
            use_cache: Any = None,
        ) -> Any:
            self.calls.append({"past_key_values": past_key_values})
            return {"ok": True}

    for model_class, expected in (
        (_NewCacheModel, "cache"),
        (_OldCacheModel, "past_key_values"),
    ):
        stub_model = model_class()
        backend = TorchBackend(_Tokenizer(), stub_model, "cpu", None, None)
        sentinel = object()
        output = backend._call_model(input_ids=None, past_key_values=sentinel)
        _check(
            f"KV cache is passed as {expected!r}",
            backend._cache_kwarg == expected
            and output == {"ok": True}
            and stub_model.calls[-1].get(expected) is sentinel,
            f"kwargs={sorted(stub_model.calls[-1])}",
            failures,
        )


def run_self_test() -> int:
    started = time.monotonic()
    failures: list[str] = []
    backend: Any = None
    try:
        _self_test_numeric(failures)
        _self_test_cache_compat(failures)
        backend, _label = _build_tiny_backend(MergeTokenizer("我们今天下午开会见吧好"))
        _self_test_degraded(failures, backend)
        _self_test_states(failures, backend)
        _self_test_io(failures, backend)
    except Exception as error:  # noqa: BLE001 - self-test must report, not crash
        import traceback

        traceback.print_exc()
        failures.append(f"unexpected exception: {error!r}")
    elapsed = time.monotonic() - started
    if failures:
        print(f"[self-test] FAILED ({len(failures)} problem(s), {elapsed:.2f}s)")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print(f"[self-test] all checks passed in {elapsed:.2f}s")
    return 0


if __name__ == "__main__":
    sys.exit(main())
