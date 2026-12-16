#!/usr/bin/env python3
"""Train the Tiny-AR character-level reranker that the Rust ``SentenceModel`` scores.

The PyTorch forward below is a line-by-line transcription of
``crates/rerank/src/lm/forward.rs`` + ``math.rs`` + ``model.rs``:

* vocab / char->id / ``<unk>``=1 / ``<bos>``=2 and the "drop unknown context
  characters, keep the last ``context_chars`` of them, then prepend BOS" rule
  come from ``SentenceModel::encode`` / ``prefix_tokens``;
* ``tok.weight`` is the input embedding **and** the tied output head, ``pos.weight``
  is the position table, every block is Pre-LN ``ln1 -> qkv -> causal multi-head
  attention -> proj + resid`` then ``ln2 -> fc(4*n_embd) -> gelu_tanh -> out + resid``,
  and a final ``ln_f`` LayerNorm (eps 1e-5) sits before the head;
* ``self_normalized=true`` means the Rust runtime uses the raw dot product
  ``h . tok[token]`` as the log-probability (no ``logsumexp`` subtraction), so the
  trainer adds ``lambda_s * logsumexp(logits)^2`` to drive ``|logZ| -> 0``;
* candidate score = mean per-character self-normalized log-probability of the
  candidate tail conditioned on the committed text, exactly what
  ``SentenceModel::score`` returns.

Two training stages (Codex's plan):

1. character Causal LM + self-normalization on the zero-overlap ``lm_train`` corpus.
   ``--teacher-safetensors`` adds PI-06C's same-vocabulary per-token distillation:
   the shipped Prod72 (9L x 256, W4E8, ``segment.weight``) is dequantised into this
   exact forward, frozen, and evaluated online on the *same* real-text prediction
   positions, so ``L = CE + lambda*logZ^2 + kd_alpha*T^2*KL(p_teacher/T || p_student/T)``
   with no rival candidates and no cached logits;
2. optional short fine-tune with MiniCPM5-2B whole-string scores as a *group
   z-scored* listwise teacher (``L_cand-KD``) plus a pairwise rank term
   (``L_cand-rank``), keeping token CE + self-norm as the main objective.
   The first PI-06C round keeps this stage off (``--stage lm``).

Export reuses ``export_tiny_ar.py``'s quantisers so the file is byte-shaped exactly
like the production ``lueying-rerank-packed-v1`` model (``--quant auto`` = w4e8
group-64 int4 + per-row int8 ``tok``).

Usage::

    python3 tools/ranking/train_tiny_ar.py train --preset tiny_a --smoke
    python3 tools/ranking/train_tiny_ar.py check --model /tmp/x/tiny_a_f32.safetensors
"""

from __future__ import annotations

import argparse
import copy
import gzip
import hashlib
import json
import math
import os
import random
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

sys.path.insert(0, str(Path(__file__).resolve().parent))
import export_tiny_ar  # noqa: E402

PAD, UNK, BOS = 0, 1, 2
DEFAULT_VOCAB_FROM = Path("/home/kk/lueying-ime/lueying/data/rerank/rerank-unified.safetensors")
DEFAULT_DATA_DIR = Path("/home/kk/.cache/lueying-train/kaggle_tiny_ar_data")
LN_EPS = 1e-5  # crates/rerank/src/lm/math.rs::layer_norm_into

PRESETS = {
    "tiny_a": dict(layers=3, embd=128, heads=4),
    "tiny_b": dict(layers=4, embd=160, heads=4),
}


def log(message: str) -> None:
    print(f"[{time.strftime('%H:%M:%S')}] {message}", flush=True)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


# --------------------------------------------------------------------------------------
# tokenisation, exactly SentenceModel::encode / prefix_tokens
# --------------------------------------------------------------------------------------


def load_vocab(args: argparse.Namespace) -> list[str]:
    if getattr(args, "vocab_json", None):
        vocab = json.loads(Path(args.vocab_json).read_text(encoding="utf-8"))
    else:
        vocab = export_tiny_ar.production_vocab(Path(args.vocab_from))
    if not isinstance(vocab, list) or len(vocab) < 3:
        raise SystemExit("vocab must be a JSON list of tokens")
    return vocab


def char_index(vocab: list[str]) -> dict[str, int]:
    # model.rs: a token keys the table only when it is exactly one char.
    return {token: index for index, token in enumerate(vocab) if len(token) == 1}


def codepoint_lut(index: dict[str, int], vocab_size: int) -> np.ndarray:
    lut = np.full(max(0x110000, vocab_size), UNK, dtype=np.uint16)
    for token, identifier in index.items():
        lut[ord(token)] = identifier
    return lut


def encode_str(text: str, index: dict[str, int]) -> list[int]:
    return [index.get(ch, UNK) for ch in text]


#: Sentence-final and pause marks. A ``\n`` that follows one of these is already a visible
#: break, so dropping it loses nothing. A ``\n`` that follows ordinary text is the *only* break
#: in the document, and dropping it silently welds two turns into one sentence -- the PI-05D
#: boundary audit measured 63.66% of newlines in this position, because ``\n`` is not in the
#: 12,288-character vocabulary and ``encode`` drops unknown characters.
BOUNDARY_MARKS = frozenset("，。！？；：、…—")
NEWLINE_PERIOD = "。"


def apply_newline_boundary(text: str, mode: str) -> tuple[str, int]:
    """Rewrite bare newlines to the in-vocabulary full stop before the vocabulary lookup.

    ``mode == "drop"`` is the pre-PI-06D behaviour: every ``\n`` becomes ``<unk>`` and is then
    filtered out, welding the surrounding text. ``mode == "period"`` keeps the vocabulary and
    the Rust forward at exactly 12,288 tokens while making the break *learnable*: a newline
    whose predecessor is neither whitespace nor :data:`BOUNDARY_MARKS` becomes ``。``.

    Runs of newlines only ever produce one period: the second newline sees ``\n`` as whitespace.
    Returns the rewritten text and the number of substitutions.
    """
    if mode != "period" or "\n" not in text:
        return text, 0
    pieces: list[str] = []
    replaced = 0
    for position, character in enumerate(text):
        if character == "\n":
            previous = text[position - 1] if position else ""
            if previous and not previous.isspace() and previous not in BOUNDARY_MARKS:
                pieces.append(NEWLINE_PERIOD)
                replaced += 1
                continue
        pieces.append(character)
    return "".join(pieces), replaced


def prefix_ids(text: str, index: dict[str, int], context_chars: int, max_context: int, longest: int) -> list[int]:
    """``SentenceModel::prefix_tokens`` for the full-sentence variant."""
    room = max_context - longest - 1 if context_chars == 0 else context_chars
    encoded = [token for token in encode_str(text, index) if token != UNK]
    start = max(0, len(encoded) - room)
    return [BOS] + encoded[start:]


# --------------------------------------------------------------------------------------
# model: one-for-one with forward.rs
# --------------------------------------------------------------------------------------


class Block(nn.Module):
    def __init__(self, embd: int, gelu_tanh: bool) -> None:
        super().__init__()
        self.gelu_tanh = gelu_tanh
        self.ln1 = nn.LayerNorm(embd, eps=LN_EPS)
        self.qkv = nn.Linear(embd, 3 * embd)
        self.proj = nn.Linear(embd, embd)
        self.ln2 = nn.LayerNorm(embd, eps=LN_EPS)
        self.fc = nn.Linear(embd, 4 * embd)
        self.out = nn.Linear(4 * embd, embd)


class TinyAR(nn.Module):
    def __init__(self, vocab_size: int, layers: int, embd: int, heads: int, context: int,
                 gelu_tanh: bool = True, self_normalized: bool = True) -> None:
        super().__init__()
        if embd % heads:
            raise SystemExit(f"embd {embd} does not divide into {heads} heads")
        self.vocab_size = vocab_size
        self.layers = layers
        self.embd = embd
        self.heads = heads
        self.context = context
        self.gelu_tanh = gelu_tanh
        self.self_normalized = self_normalized
        self.tok = nn.Embedding(vocab_size, embd)
        self.pos = nn.Parameter(torch.zeros(context, embd))
        # ``SentenceModel`` adds the packed ``segment.weight`` vector to *every* token
        # embedding (forward.rs::forward, model.rs::embed). It is not a learned student
        # parameter, so it stays a plain attribute: ``None`` for students (no change to
        # ``state_dict``/``named_parameters``/exports) and a frozen tensor for the Prod72
        # teacher.
        self.segment: torch.Tensor | None = None
        self.blocks = nn.ModuleList([Block(embd, gelu_tanh) for _ in range(layers)])
        self.ln_f = nn.LayerNorm(embd, eps=LN_EPS)
        self.apply(self._init)

    def _init(self, module: nn.Module) -> None:
        if isinstance(module, nn.Linear):
            nn.init.normal_(module.weight, mean=0.0, std=0.02 / math.sqrt(2 * max(1, self.layers)))
            nn.init.zeros_(module.bias)
        elif isinstance(module, nn.Embedding):
            nn.init.normal_(module.weight, mean=0.0, std=0.02)
        elif isinstance(module, nn.LayerNorm):
            nn.init.ones_(module.weight)
            nn.init.zeros_(module.bias)

    def forward(self, tokens: torch.Tensor, allowed: torch.Tensor | None = None,
                positions: torch.Tensor | None = None) -> torch.Tensor:
        batch, length = tokens.shape
        if positions is None:
            positions = torch.arange(length, device=tokens.device)[None, :].expand(batch, length)
        x = self.tok(tokens) + self.pos[positions.clamp(max=self.context - 1)]
        if self.segment is not None:
            x = x + self.segment
        for block in self.blocks:
            h = block.ln1(x)
            qkv = block.qkv(h)
            q, k, v = qkv.split(self.embd, dim=-1)
            head = self.embd // self.heads
            q = q.view(batch, length, self.heads, head).transpose(1, 2)
            k = k.view(batch, length, self.heads, head).transpose(1, 2)
            v = v.view(batch, length, self.heads, head).transpose(1, 2)
            scores = (q @ k.transpose(-2, -1)) * (1.0 / math.sqrt(head))
            if allowed is not None:
                scores = scores.masked_fill(~allowed, float("-inf"))
            attended = scores.softmax(dim=-1) @ v
            attended = attended.transpose(1, 2).contiguous().reshape(batch, length, self.embd)
            x = x + block.proj(attended)
            h = block.ln2(x)
            h = block.fc(h)
            if self.gelu_tanh:
                h = 0.5 * h * (1.0 + torch.tanh(math.sqrt(2.0 / math.pi) * (h + 0.044715 * h * h * h)))
            else:
                h = F.gelu(h)
            x = x + block.out(h)
        return self.ln_f(x)

    def logits(self, hidden: torch.Tensor) -> torch.Tensor:
        # tied head: exactly `tok.weight @ hidden` (Rust `Matrix::dot_row`).
        return F.linear(hidden, self.tok.weight)


def causal_allowed(length: int, lengths: torch.Tensor, device: torch.device) -> torch.Tensor:
    arange = torch.arange(length, device=device)
    causal = arange[None, :] <= arange[:, None]
    keys = arange[None, :] < lengths[:, None]
    allowed = causal[None, None, :, :] & keys[:, None, None, :]
    # A fully padded query row must still produce a finite state (it is masked out of the loss).
    empty = ~allowed.any(dim=-1, keepdim=True)
    if bool(empty.any()):
        allowed = allowed | (empty & (arange[None, None, None, :] == 0))
    return allowed


def loss_terms(logits: torch.Tensor, targets: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
    """CE (from logZ - logit_target), logZ and the |logZ| diagnostic, all in f32."""
    logits = logits.float()
    log_z = torch.logsumexp(logits, dim=-1)
    mask = targets.ne(-100)
    safe = targets.clamp(min=0)
    picked = logits.gather(-1, safe.unsqueeze(-1)).squeeze(-1)
    logp = picked - log_z
    count = mask.sum().clamp(min=1)
    ce = -(logp * mask).sum() / count
    self_norm = ((log_z * mask) ** 2).sum() / count
    return ce, self_norm, (log_z.abs() * mask).sum() / count


# --------------------------------------------------------------------------------------
# Prod72: the shipped 7.2M teacher with the *same* 12,288-character vocabulary
# --------------------------------------------------------------------------------------


def packed_matrix(tensors: dict[str, np.ndarray], name: str) -> np.ndarray:
    """Decode one ``lueying-rerank-packed-v1`` matrix to f32, runtime arithmetic included.

    * ``NAME.int4`` + ``NAME.int4.scales``: group-64 nibbles, low nibble first
      (``math.rs``/``export_tiny_ar.py``), scale broadcast across the group;
    * ``NAME`` int8 + ``NAME.scale``: per-row scale (the tied ``tok.weight`` head);
    * anything else: already f32 (LayerNorm, biases, ``pos``, ``segment``).
    """
    packed = tensors.get(f"{name}.int4")
    if packed is not None:
        columns = packed.shape[1] * 2
        if columns % export_tiny_ar.GROUP_SIZE:
            raise SystemExit(f"{name}: {columns} columns do not fit group-{export_tiny_ar.GROUP_SIZE} int4")
        scales = tensors[f"{name}.int4.scales"].astype(np.float32)
        values = _unpack_int4(packed, columns).astype(np.float32)
        return values * np.repeat(scales, export_tiny_ar.GROUP_SIZE, axis=1)
    raw = tensors[name]
    if raw.dtype == np.int8:
        scale = tensors[f"{name}.scale"].astype(np.float32).reshape(-1)
        return raw.astype(np.float32) * scale[:, None]
    return raw.astype(np.float32)


def load_packed_ar(path: Path, device: torch.device) -> tuple[TinyAR, dict, list[str], dict]:
    """Load any packed Tiny-AR archive (Prod72 or an export) into the exact Rust forward."""
    from safetensors import safe_open

    path = Path(path)
    with safe_open(str(path), framework="np") as handle:
        metadata = handle.metadata() or {}
        config = json.loads(metadata["config"])
        vocab = json.loads(metadata["vocab"])
        tensors = {key: handle.get_tensor(key) for key in handle.keys()}
    model = TinyAR(
        config["vocab"], config["n_layer"], config["n_embd"], config["n_head"], config["context"],
        gelu_tanh=bool(config.get("gelu_tanh", True)),
        self_normalized=bool(config.get("self_normalized", True)),
    )
    with torch.no_grad():
        model.tok.weight.copy_(torch.from_numpy(packed_matrix(tensors, "tok.weight")))
        model.pos.copy_(torch.from_numpy(packed_matrix(tensors, "pos.weight")))
        model.ln_f.weight.copy_(torch.from_numpy(tensors["ln_f.weight"].astype(np.float32)))
        model.ln_f.bias.copy_(torch.from_numpy(tensors["ln_f.bias"].astype(np.float32)))
        for layer, block in enumerate(model.blocks):
            prefix = f"blocks.{layer}"
            for name, module in (("qkv", block.qkv), ("proj", block.proj),
                                 ("fc", block.fc), ("out", block.out)):
                module.weight.copy_(torch.from_numpy(packed_matrix(tensors, f"{prefix}.{name}.weight")))
                module.bias.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.bias"].astype(np.float32)))
            for name, norm in (("ln1", block.ln1), ("ln2", block.ln2)):
                norm.weight.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.weight"].astype(np.float32)))
                norm.bias.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.bias"].astype(np.float32)))
    segment = tensors.get("segment.weight")
    model = model.to(device).eval()
    model.requires_grad_(False)
    if segment is not None:
        model.segment = torch.from_numpy(segment.astype(np.float32)).to(device)
    info = {
        "path": str(path),
        "bytes": path.stat().st_size,
        "sha256": sha256_file(path),
        "format": metadata.get("format"),
        "quantization": metadata.get("quantization"),
        "config": config,
        "has_segment": segment is not None,
        "parameters": parameter_count(model),
    }
    return model, config, vocab, info


def token_kd_loss(student_logits: torch.Tensor, teacher_logits: torch.Tensor, valid: torch.Tensor,
                  temperature: float, chunk: int = 1024) -> torch.Tensor:
    """Full-vocabulary per-token KD on the *same* real-text prediction positions.

    ``F.kl_div(log_softmax(student/T), softmax(teacher/T))`` summed over the 12,288 tokens
    is ``KL(p_t || p_s)``; multiplying by ``T^2`` keeps the gradient scale comparable to CE.
    The chunked loop bounds the peak f32 working set (a full 4096-position batch would
    allocate several 4096 x 12288 tensors at once).
    """
    if temperature <= 0:
        raise SystemExit("--kd-temp must be > 0")
    student = student_logits.reshape(-1, student_logits.shape[-1])
    teacher = teacher_logits.reshape(-1, teacher_logits.shape[-1])
    flat = valid.reshape(-1)
    count = flat.sum().clamp(min=1)
    total = student.new_zeros(())
    for start in range(0, student.shape[0], chunk):
        end = min(start + chunk, student.shape[0])
        selected = flat[start:end]
        if not bool(selected.any()):
            continue
        scaled_s = student[start:end].float()[selected] / temperature
        scaled_t = teacher[start:end].float()[selected] / temperature
        log_q = torch.log_softmax(scaled_s, dim=-1)
        target = torch.softmax(scaled_t, dim=-1)
        kl = F.kl_div(log_q, target, reduction="none").sum(dim=-1)
        total = total + kl.sum()
    return total / count * (temperature * temperature)


def teacher_logits_for(model: TinyAR, tokens: torch.Tensor, allowed: torch.Tensor,
                       amp: bool) -> torch.Tensor:
    """One frozen teacher forward on the student's exact token sequence (no_grad, fp16)."""
    device_type = tokens.device.type
    with torch.no_grad(), torch.autocast(device_type=device_type, dtype=torch.float16, enabled=amp):
        hidden = model(tokens, allowed)
        return model.logits(hidden)


# --------------------------------------------------------------------------------------
# LM corpus
# --------------------------------------------------------------------------------------


@dataclass
class Corpus:
    tokens: np.ndarray
    offsets: np.ndarray
    lines: int
    chars: int
    # v2 document corpus keeps provenance for the per-domain / per-position reports.
    domains: np.ndarray | None = None
    domain_names: list[str] | None = None
    position_hist: np.ndarray | None = None
    stats: dict | None = None

    @property
    def lengths(self) -> np.ndarray:
        return np.diff(self.offsets)


def load_lm_corpus(path: Path, lut: np.ndarray, context: int, max_chars: int = 0) -> Corpus:
    chunks: list[np.ndarray] = []
    offsets: list[int] = [0]
    lines = 0
    chars = 0
    with open_text(path) as handle:
        for line in handle:
            text = line.strip()
            if not text:
                continue
            lines += 1
            chars += len(text)
            codepoints = np.frombuffer(text.encode("utf-32-le"), dtype=np.uint32)
            ids = lut[codepoints]
            for start in range(0, len(ids), context - 1):
                chunk = ids[start:start + context - 1]
                row = np.empty(len(chunk) + 1, dtype=np.uint16)
                row[0] = BOS
                row[1:] = chunk
                chunks.append(row)
                offsets.append(offsets[-1] + len(row))
            if max_chars and chars >= max_chars:
                break
    tokens = np.concatenate(chunks) if chunks else np.zeros(0, dtype=np.uint16)
    return Corpus(tokens=tokens, offsets=np.asarray(offsets, dtype=np.int64), lines=lines, chars=chars)


# --------------------------------------------------------------------------------------
# v2 corpus: continuous documents (punctuation kept) -> BOS-anchored sliding windows
# --------------------------------------------------------------------------------------

# (low, high_exclusive, label); the last bucket covers prediction position 96 inclusive because
# position 96 is the first token production ranks after a full 96-character context.
POSITION_BUCKETS = ((0, 8, "0..8"), (8, 16, "8..16"), (16, 32, "16..32"),
                    (32, 64, "32..64"), (64, 97, "64..96"))


def bucket_label(low: int, high: int) -> str:
    for bucket_low, bucket_high, label in POSITION_BUCKETS:
        if (bucket_low, bucket_high) == (low, high):
            return label
    return f"{low}..{high}"


def load_json_documents(path: Path, lut: np.ndarray, window: int, stride: int,
                        max_chars: int = 0, domains: list[str] | None = None,
                        lookahead: int = 1, newline_boundary: str = "drop") -> Corpus:
    """Documents -> BOS-anchored sliding windows that keep every in-vocabulary character.

    ``window`` characters play the role of ``SentenceModel::prefix_tokens`` (BOS + the last
    ``context_chars`` of committed text). The extra ``lookahead`` characters are what
    production ranks right after that prefix, so prediction position ``window`` is *trained*
    instead of remaining a dead row of the position table. Continuation windows keep the real,
    continuous preceding text; BOS only marks the start of the retained window and is never
    inserted inside it. Characters missing from the 12,288-char vocabulary (``\n`` is one) map
    to ``<unk>`` and are dropped exactly like ``SentenceModel::encode`` drops them -- unless
    ``newline_boundary == "period"``, which first rewrites bare newlines to ``。``.
    """
    keep = None if domains is None else set(domains)
    span = window + max(0, lookahead)
    chunks: list[np.ndarray] = []
    offsets = [0]
    hist = np.zeros(span + 1, dtype=np.int64)
    domain_names: list[str] = []
    rows_domain: list[int] = []
    stats: dict = {
        "path": str(path), "window_chars": window, "stride_chars": stride,
        "lookahead": lookahead, "newline_boundary": newline_boundary,
        "documents": 0, "documents_kept": 0,
        "skipped_domain": 0, "empty_documents": 0, "dropped_unk_chars": 0,
        "encoded_chars": 0, "windows": 0, "windows_short": 0, "windows_full": 0,
        "newline_chars": 0, "newline_to_period": 0, "newline_dropped": 0,
        "punct": {mark: 0 for mark in "，。！？；：\n"},
    }
    chars = 0

    def push(seq: np.ndarray, predictions: int, domain_id: int, short: bool) -> None:
        chunks.append(seq.astype(np.uint16))
        offsets.append(offsets[-1] + len(seq))
        hist[:predictions] += 1
        rows_domain.append(domain_id)
        stats["windows"] += 1
        stats["windows_short" if short else "windows_full"] += 1

    with open_text(path) as handle:
        for line in handle:
            row = json.loads(line)
            text = row["text"]
            domain = str(row.get("domain", "unknown"))
            stats["documents"] += 1
            if keep is not None and domain not in keep:
                stats["skipped_domain"] += 1
                continue
            raw_newlines = text.count("\n")
            text, rewrote = apply_newline_boundary(text, newline_boundary)
            stats["newline_chars"] += raw_newlines
            stats["newline_to_period"] += rewrote
            stats["newline_dropped"] += raw_newlines - rewrote
            codepoints = np.frombuffer(text.encode("utf-32-le"), dtype=np.uint32)
            ids = lut[codepoints]
            stats["dropped_unk_chars"] += int((ids == UNK).sum())
            ids = ids[ids != UNK]
            for mark in stats["punct"]:
                stats["punct"][mark] += text.count(mark)
            if ids.size == 0:
                stats["empty_documents"] += 1
                continue
            stats["documents_kept"] += 1
            stats["encoded_chars"] += int(ids.size)
            if domain not in domain_names:
                domain_names.append(domain)
            domain_id = domain_names.index(domain)
            if ids.size <= span:
                seq = np.empty(ids.size + 1, dtype=np.uint16)
                seq[0] = BOS
                seq[1:] = ids
                push(seq, int(ids.size), domain_id, True)
            else:
                starts = list(range(0, int(ids.size) - span + 1, stride))
                if not starts:
                    starts = [0]
                tail = int(ids.size) - span
                if starts[-1] != tail:
                    starts.append(tail)
                for start in starts:
                    seq = np.empty(span + 1, dtype=np.uint16)
                    seq[0] = BOS
                    seq[1:] = ids[start:start + span]
                    push(seq, span, domain_id, False)
            chars += int(ids.size)
            if max_chars and chars >= max_chars:
                break
    tokens = np.concatenate(chunks) if chunks else np.zeros(0, dtype=np.uint16)
    stats["rows"] = stats["windows"]
    stats["chars"] = chars
    stats["position_histogram"] = position_histogram_report(hist, window=window, span=span)
    return Corpus(
        tokens=tokens, offsets=np.asarray(offsets, dtype=np.int64),
        lines=stats["windows"], chars=chars,
        domains=np.asarray(rows_domain, dtype=np.int16) if rows_domain else None,
        domain_names=domain_names, position_hist=hist, stats=stats,
    )


def position_histogram_report(hist: np.ndarray, window: int | None = None,
                              span: int | None = None) -> dict:
    total = int(hist.sum())
    buckets = {}
    for low, high, _ in POSITION_BUCKETS:
        count = int(hist[low:high].sum())
        buckets[bucket_label(low, high)] = {
            "tokens": count, "share": round(count / max(1, total), 6),
        }
    report = {
        "total_predictions": total,
        "buckets": buckets,
        "positions": [int(value) for value in hist],
        "share_position_ge_32": round(int(hist[32:].sum()) / max(1, total), 6),
    }
    if window is not None and span is not None:
        # The rows production actually walks: prefix positions 0..window are the 96 committed
        # characters (plus BOS), and prediction positions window..span-1 are the lookahead tail
        # where the first 32 candidate characters land. Both must be trained, not dead rows.
        prefix = hist[:window + 1]
        tail = hist[window:span]
        report["coverage"] = {
            "prefix_positions": [0, window],
            "prefix_unseen": [int(index) for index, value in enumerate(prefix) if value == 0],
            "tail_prediction_positions": [window, span - 1],
            "tail_tokens": int(tail.sum()),
            "tail_min_per_position": int(tail.min()) if tail.size else 0,
            "tail_unseen": [int(window + index) for index, value in enumerate(tail) if value == 0],
            "trained_positions": int((hist > 0).sum()),
            "full_coverage_0_to_window": bool(prefix.size and prefix.min() > 0),
        }
    return report


def merge_corpora(corpora: list[Corpus]) -> Corpus:
    """Concatenate window corpora; rows are independent so offsets just shift."""
    tokens = np.concatenate([corpus.tokens for corpus in corpora if corpus.tokens.size])
    offsets = [0]
    domains: list[np.ndarray] = []
    names: list[str] = []
    hist = None
    for corpus in corpora:
        if not corpus.tokens.size:
            continue
        offsets.extend((corpus.offsets[1:] + offsets[-1]).tolist())
        names.extend(corpus.domain_names or [])
        if corpus.domains is not None:
            domains.append(corpus.domains)
        if corpus.position_hist is not None:
            hist = corpus.position_hist.copy() if hist is None else hist + corpus.position_hist
    return Corpus(
        tokens=tokens, offsets=np.asarray(offsets, dtype=np.int64),
        lines=len(offsets) - 1, chars=sum(corpus.chars for corpus in corpora),
        domains=np.concatenate(domains) if domains else None, domain_names=names,
        position_hist=hist,
    )


def build_batches(offsets: np.ndarray, batch_tokens: int, max_seqs: int) -> list[np.ndarray]:
    lengths = np.diff(offsets)
    order = np.argsort(lengths, kind="stable")
    batches: list[np.ndarray] = []
    index = 0
    total = len(order)
    while index < total:
        end = index
        words = 0
        while end < total and end - index < max_seqs:
            length = int(lengths[order[end]])
            if end > index and words + length > batch_tokens:
                break
            words += length
            end += 1
        batches.append(order[index:end])
        index = end
    return batches


def split_lm_rows(corpus: Corpus, rows: np.ndarray, micro_tokens: int) -> list[np.ndarray]:
    """Split one logical batch into micro-batches that keep the same number of tokens.

    ``0`` returns the batch untouched, so the pure-LM path stays bit-identical. The rows of
    ``build_batches`` are length-sorted, so contiguous slices also bound padding waste.
    """
    if micro_tokens <= 0:
        return [rows]
    chunks: list[np.ndarray] = []
    current: list[int] = []
    total = 0
    for row in rows:
        length = int(corpus.offsets[row + 1] - corpus.offsets[row])
        if current and total + length > micro_tokens:
            chunks.append(np.asarray(current, dtype=rows.dtype))
            current, total = [], 0
        current.append(int(row))
        total += length
    if current:
        chunks.append(np.asarray(current, dtype=rows.dtype))
    return chunks


def collate_lm(corpus: Corpus, rows: np.ndarray) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor]:
    starts = corpus.offsets[rows]
    lengths = corpus.offsets[rows + 1] - starts
    width = int(lengths.max())
    tokens = np.zeros((len(rows), width), dtype=np.int64)
    for slot, (start, length) in enumerate(zip(starts, lengths)):
        tokens[slot, :length] = corpus.tokens[start:start + length]
    tensor = torch.from_numpy(tokens)
    targets = torch.full_like(tensor, -100)
    targets[:, : width - 1] = tensor[:, 1:]
    valid = torch.arange(width)[None, :] < torch.from_numpy(lengths.astype(np.int64))[:, None] - 1
    targets = torch.where(valid, targets, torch.full_like(targets, -100))
    masks = torch.from_numpy(lengths.astype(np.int64))
    return tensor, targets, masks


def evaluate_lm(model: TinyAR, corpus: Corpus, device: torch.device, batch_tokens: int = 2048,
                max_seqs: int = 128, max_batches: int = 0) -> dict:
    model.eval()
    batches = build_batches(corpus.offsets, batch_tokens, max_seqs)
    if max_batches:
        batches = batches[:max_batches]
    total_logp = 0.0
    total_tokens = 0
    total_abs = 0.0
    with torch.inference_mode():
        for rows in batches:
            tokens, targets, lengths = collate_lm(corpus, rows)
            tokens = tokens.to(device)
            targets = targets.to(device)
            masks = lengths.to(device)
            allowed = causal_allowed(tokens.shape[1], masks, device)
            hidden = model(tokens, allowed)
            logits = model.logits(hidden).float()
            log_z = torch.logsumexp(logits, dim=-1)
            valid = targets.ne(-100)
            picked = logits.gather(-1, targets.clamp(min=0).unsqueeze(-1)).squeeze(-1)
            logp = picked - log_z
            total_logp += float((logp * valid).sum())
            total_abs += float((log_z.abs() * valid).sum())
            total_tokens += int(valid.sum())
    mean_logp = total_logp / max(1, total_tokens)
    return {
        "tokens": total_tokens,
        "mean_logp_per_char": mean_logp,
        "ppl": math.exp(-mean_logp),
        "mean_abs_logz": total_abs / max(1, total_tokens),
    }


def evaluate_lm_positional(model: TinyAR, corpus: Corpus, device: torch.device,
                           batch_tokens: int = 2048, max_seqs: int = 128,
                           buckets=POSITION_BUCKETS) -> dict:
    """Full-vocabulary NLL split by prediction position (the hidden state's index)."""
    model.eval()
    batches = build_batches(corpus.offsets, batch_tokens, max_seqs)
    totals = {
        label: {"logp": 0.0, "abs_logz": 0.0, "tokens": 0}
        for _, _, label in buckets
    }
    with torch.inference_mode():
        for rows in batches:
            tokens, targets, lengths = collate_lm(corpus, rows)
            tokens = tokens.to(device)
            targets = targets.to(device)
            masks = lengths.to(device)
            allowed = causal_allowed(tokens.shape[1], masks, device)
            hidden = model(tokens, allowed)
            logits = model.logits(hidden).float()
            log_z = torch.logsumexp(logits, dim=-1)
            valid = targets.ne(-100)
            picked = logits.gather(-1, targets.clamp(min=0).unsqueeze(-1)).squeeze(-1)
            logp = picked - log_z
            positions = torch.arange(tokens.shape[1], device=device)[None, :]
            for low, high, label in buckets:
                selected = valid & (positions >= low) & (positions < high)
                count = int(selected.sum())
                if not count:
                    continue
                entry = totals[label]
                entry["logp"] += float((logp * selected).sum())
                entry["abs_logz"] += float((log_z.abs() * selected).sum())
                entry["tokens"] += count
    report = {}
    for low, high, label in buckets:
        entry = totals[label]
        if not entry["tokens"]:
            report[label] = {
                "tokens": 0, "nll": None, "ppl": None, "mean_abs_logz": None,
            }
            continue
        nll = -entry["logp"] / entry["tokens"]
        report[label] = {
            "tokens": entry["tokens"],
            "nll": nll,
            "ppl": math.exp(nll),
            "mean_abs_logz": entry["abs_logz"] / entry["tokens"],
        }
    return report


def combine_positional(reports: dict[str, dict]) -> dict:
    """Token-weighted merge of per-domain bucket reports."""
    labels: list[str] = []
    for report in reports.values():
        for label in report:
            if label not in labels:
                labels.append(label)
    combined = {}
    for label in labels:
        tokens = sum(int(report.get(label, {}).get("tokens") or 0) for report in reports.values())
        if not tokens:
            combined[label] = {"tokens": 0, "nll": None, "ppl": None, "mean_abs_logz": None}
            continue
        nll = sum((report.get(label, {}).get("nll") or 0.0) * (report.get(label, {}).get("tokens") or 0)
                  for report in reports.values()) / tokens
        abs_logz = sum((report.get(label, {}).get("mean_abs_logz") or 0.0)
                       * (report.get(label, {}).get("tokens") or 0)
                       for report in reports.values()) / tokens
        combined[label] = {
            "tokens": tokens, "nll": nll, "ppl": math.exp(nll), "mean_abs_logz": abs_logz,
        }
    return combined


def load_context_samples(path: Path, lut: np.ndarray, domains: tuple[str, ...], count: int,
                         needed: int) -> list[np.ndarray]:
    """Deterministic first-`count` long documents per domain, in file order."""
    keep = set(domains)
    samples: list[np.ndarray] = []
    with open_text(path) as handle:
        for line in handle:
            row = json.loads(line)
            if str(row.get("domain")) not in keep:
                continue
            codepoints = np.frombuffer(row["text"].encode("utf-32-le"), dtype=np.uint32)
            ids = lut[codepoints]
            ids = ids[ids != UNK].astype(np.int64)
            if ids.size < needed:
                continue
            samples.append(ids)
            if len(samples) >= count:
                break
    return samples


def score_target_batch(model: TinyAR, sequences: list[np.ndarray], prefix_tokens: int,
                       target_tokens: int, device: torch.device) -> tuple[np.ndarray, np.ndarray]:
    """NLL and raw self-normalized score of the target span after a fixed prefix."""
    tokens = torch.from_numpy(np.asarray(sequences, dtype=np.int64)).to(device)
    lengths = torch.full((tokens.shape[0],), tokens.shape[1], dtype=torch.long, device=device)
    allowed = causal_allowed(tokens.shape[1], lengths, device)
    with torch.inference_mode():
        hidden = model(tokens, allowed)
        logits = model.logits(hidden).float()
        index = torch.arange(prefix_tokens - 1, prefix_tokens - 1 + target_tokens, device=device)
        window = logits[:, index, :]
        log_z = torch.logsumexp(window, dim=-1)
        target = tokens[:, index + 1]
        picked = window.gather(-1, target.unsqueeze(-1)).squeeze(-1)
        nll = (log_z - picked).mean(dim=1)
        raw = picked.mean(dim=1)
    return nll.cpu().numpy(), raw.cpu().numpy()


def context_curve(model: TinyAR, samples: list[np.ndarray], device: torch.device,
                  contexts=(0, 8, 16, 32, 64), target_len: int = 16, anchor: int = 96,
                  seed: int = 20261214, batch: int = 256) -> list[dict]:
    """Real vs shuffled committed context, plus the raw self-normalized saturation rate."""
    curves = []
    if not samples:
        return [{"context_chars": context, "samples": 0, "nll_real": None,
                 "nll_shuffled": None, "nll_delta": None, "raw_mean_real": None,
                 "raw_mean_shuffled": None, "saturated_le_minus4_real": None,
                 "saturated_le_minus4_shuffled": None} for context in contexts]
    for context in contexts:
        real, shuffled = [], []
        for number, ids in enumerate(samples):
            committed = ids[anchor - context:anchor] if context else ids[anchor:anchor]
            target = ids[anchor:anchor + target_len]
            real.append(np.concatenate(([BOS], committed, target)))
            if context:
                rng = np.random.default_rng((seed, number, context))
                mixed = committed.copy()
                rng.shuffle(mixed)
                shuffled.append(np.concatenate(([BOS], mixed, target)))
        prefix = 1 + context
        nll_real, raw_real = [], []
        for start in range(0, len(real), batch):
            nll, raw = score_target_batch(model, real[start:start + batch], prefix, target_len, device)
            nll_real.append(nll)
            raw_real.append(raw)
        nll_real = np.concatenate(nll_real)
        raw_real = np.concatenate(raw_real)
        record = {
            "context_chars": context,
            "samples": int(len(real)),
            "nll_real": float(nll_real.mean()),
            "raw_mean_real": float(raw_real.mean()),
            "saturated_le_minus4_real": float((raw_real <= -4.0).mean()),
        }
        if shuffled:
            nll_mixed, raw_mixed = [], []
            for start in range(0, len(shuffled), batch):
                nll, raw = score_target_batch(model, shuffled[start:start + batch], prefix, target_len, device)
                nll_mixed.append(nll)
                raw_mixed.append(raw)
            nll_mixed = np.concatenate(nll_mixed)
            raw_mixed = np.concatenate(raw_mixed)
            record.update({
                "nll_shuffled": float(nll_mixed.mean()),
                "nll_delta": float(nll_real.mean() - nll_mixed.mean()),
                "raw_mean_shuffled": float(raw_mixed.mean()),
                "saturated_le_minus4_shuffled": float((raw_mixed <= -4.0).mean()),
            })
        else:
            record.update({
                "nll_shuffled": None, "nll_delta": None,
                "raw_mean_shuffled": None, "saturated_le_minus4_shuffled": None,
            })
        curves.append(record)
    return curves


def context_curve_report(model: TinyAR, path: Path, lut: np.ndarray, domains: dict[str, tuple[str, ...]],
                         device: torch.device, count: int, window: int, target_len: int,
                         contexts, seed: int) -> dict:
    report = {}
    for name, domain_names in domains.items():
        samples = load_context_samples(path, lut, domain_names, count, window + target_len)
        report[name] = {
            "documents": len(samples),
            "anchor_context_chars": window,
            "target_chars": target_len,
            "curves": context_curve(model, samples, device, contexts, target_len, window, seed),
        }
        def fmt(value) -> str:
            return "n/a" if value is None else f"{value:.3f}"

        log(f"context curve[{name}]: documents={len(samples)} " + "  ".join(
            f"c{c['context_chars']}: nll {fmt(c['nll_real'])} vs {fmt(c['nll_shuffled'])}"
            for c in report[name]["curves"]
        ))
    return report


def selfnorm_polish(model: TinyAR, corpus: Corpus, device: torch.device, steps: int, lr: float,
                    lam: float, target: float, batch_tokens: int, max_seqs: int,
                    grad_clip: float, seed: int) -> dict:
    """Tiny AdamW tail that pushes mean |logZ| under the gate without touching the data."""
    optimizer = torch.optim.AdamW(model.parameters(), lr=lr, eps=1e-8)
    batches = build_batches(corpus.offsets, batch_tokens, max_seqs)
    rng = np.random.default_rng(seed)
    record = {"steps": 0, "target": target}
    model.train()
    for step in range(steps):
        rows = batches[int(rng.integers(len(batches)))]
        tokens, targets, lengths = collate_lm(corpus, rows)
        tokens = tokens.to(device)
        targets = targets.to(device)
        lengths = lengths.to(device)
        allowed = causal_allowed(tokens.shape[1], lengths, device)
        logits = model.logits(model(tokens, allowed))
        ce, self_norm, abs_logz = loss_terms(logits, targets)
        loss = ce + lam * self_norm
        optimizer.zero_grad(set_to_none=True)
        loss.backward()
        torch.nn.utils.clip_grad_norm_(model.parameters(), grad_clip)
        optimizer.step()
        record["steps"] = step + 1
        record["last_ce"] = float(ce.detach())
        record["last_abs_logz"] = float(abs_logz.detach())
        if float(abs_logz.detach()) <= target:
            break
    return record


# --------------------------------------------------------------------------------------
# MiniCPM5 preference data (stage 2)
# --------------------------------------------------------------------------------------


@dataclass
class KDSample:
    left: str
    candidates: list[str]
    teacher_z: np.ndarray  # NaN = missing
    weight: float
    gold_admitted: bool
    gold_in_pool: bool
    task: str


def open_text(path: Path):
    return gzip.open(path, "rt", encoding="utf-8") if path.suffix == ".gz" else path.open("r", encoding="utf-8")


def resolve_data(data_dir: Path, name: str) -> Path:
    """Accept both ``name.gz`` and the plain ``name`` Kaggle leaves after decompression."""
    path = Path(data_dir) / name
    if path.is_file():
        return path
    if name.endswith(".gz"):
        plain = Path(data_dir) / name[:-3]
        if plain.is_file():
            return plain
    raise FileNotFoundError(f"{name} not found in {data_dir}")


def load_kd_samples(path: Path, limit: int = 0) -> list[KDSample]:
    samples: list[KDSample] = []
    with open_text(path) as handle:
        for line in handle:
            row = json.loads(line)
            candidates = [row["gold"]] + list(row["rivals"])
            raw = np.asarray([np.nan if s is None else float(s) for s in row["minicpm_scores"]], dtype=np.float64)
            finite = np.isfinite(raw)
            if int(finite.sum()) < 2 or len(candidates) != len(raw):
                continue
            mean = raw[finite].mean()
            std = raw[finite].std()
            if not np.isfinite(std) or std < 1e-6:
                std = 1e-6
            z = (raw - mean) / std
            z[~finite] = np.nan
            admitted = bool(row["gold_admitted"])
            in_pool = bool(row["gold_in_pool"])
            # Unreachable samples (gold outside the real pool) get a small weight; admitted gold
            # is the objective the online pipeline actually asks for.
            weight = 1.0 if admitted else (0.5 if in_pool else 0.15)
            samples.append(
                KDSample(
                    left=row["left"],
                    candidates=candidates,
                    teacher_z=z,
                    weight=weight,
                    gold_admitted=admitted,
                    gold_in_pool=in_pool,
                    task=row.get("task", "unknown"),
                )
            )
            if limit and len(samples) >= limit:
                break
    return samples


def kd_records(sample: KDSample, index: dict[str, int], context: int, context_chars: int):
    prefix = prefix_ids(sample.left, index, context_chars, context, 0)
    limit = max(1, context - len(prefix))
    records = []
    for text in sample.candidates:
        tail = encode_str(text, index)[:limit]
        if not tail:
            records.append(None)
            continue
        ids = np.asarray(prefix + tail, dtype=np.int64)
        records.append((len(prefix), len(tail), ids))
    return records


def collate_records(records: list[tuple[int, int, np.ndarray]] | None):
    """Pad a flat list of (prefix_len, cand_len, ids) records into one batch."""
    width = max(len(record[2]) for record in records)
    size = len(records)
    tokens = np.zeros((size, width), dtype=np.int64)
    lengths = np.zeros(size, dtype=np.int64)
    prefix_len = np.zeros(size, dtype=np.int64)
    cand_len = np.zeros(size, dtype=np.int64)
    for slot, record in enumerate(records):
        _, tail, ids = record
        tokens[slot, : len(ids)] = ids
        lengths[slot] = len(ids)
        prefix_len[slot] = len(ids) - tail
        cand_len[slot] = tail
    return (
        torch.from_numpy(tokens),
        torch.from_numpy(lengths),
        torch.from_numpy(prefix_len),
        torch.from_numpy(cand_len),
    )


def sequence_scores(model: TinyAR, records, device: torch.device, context: int) -> tuple[torch.Tensor, torch.Tensor]:
    """Per-sequence mean self-normalized log-probability and the per-token logZ mean."""
    tokens, lengths, prefix_len, cand_len = collate_records(records)
    tokens = tokens.to(device)
    lengths = lengths.to(device)
    prefix_len = prefix_len.to(device)
    cand_len = cand_len.to(device)
    allowed = causal_allowed(tokens.shape[1], lengths, device)
    hidden = model(tokens, allowed)
    logits = model.logits(hidden).float()
    arange = torch.arange(tokens.shape[1], device=device)[None, :]
    pred = (arange >= (prefix_len - 1)[:, None]) & (arange < (lengths - 1)[:, None])
    targets = torch.zeros_like(tokens)
    targets[:, :-1] = tokens[:, 1:]
    log_z = torch.logsumexp(logits, dim=-1)
    picked = logits.gather(-1, targets.unsqueeze(-1)).squeeze(-1)
    logp = picked - log_z
    score = (logp * pred).sum(dim=1) / cand_len.clamp(min=1)
    logz_mean = (log_z.abs() * pred).sum() / pred.sum().clamp(min=1)
    return score, logz_mean


def kd_batch_tensors(model: TinyAR, batch: list["KDSample"], index, context, context_chars,
                     device: torch.device):
    records = []
    owner = []
    candidate = []
    for slot, sample in enumerate(batch):
        for position, record in enumerate(kd_records(sample, index, context, context_chars)):
            records.append(record)
            owner.append(slot)
            candidate.append(position)
    # Drop empty candidates but keep each sample's original candidate numbering.
    keep = [i for i, record in enumerate(records) if record is not None]
    kept = [records[i] for i in keep]
    owner = [owner[i] for i in keep]
    candidate = [candidate[i] for i in keep]
    tokens, lengths, prefix_len, cand_len = collate_records(kept)
    tokens = tokens.to(device)
    lengths = lengths.to(device)
    prefix_len = prefix_len.to(device)
    cand_len = cand_len.to(device)
    allowed = causal_allowed(tokens.shape[1], lengths, device)
    hidden = model(tokens, allowed)
    logits = model.logits(hidden).float()
    arange = torch.arange(tokens.shape[1], device=device)[None, :]
    valid = arange < (lengths - 1)[:, None]
    cand = (arange >= (prefix_len - 1)[:, None]) & valid
    targets = torch.zeros_like(tokens)
    targets[:, :-1] = tokens[:, 1:]
    log_z = torch.logsumexp(logits, dim=-1)
    picked = logits.gather(-1, targets.unsqueeze(-1)).squeeze(-1)
    logp = picked - log_z
    count = valid.sum(dim=1).clamp(min=1)
    ce = -(logp * valid).sum(dim=1) / count
    sn = ((log_z * valid) ** 2).sum(dim=1) / count
    score = (logp * cand).sum(dim=1) / cand_len.clamp(min=1)
    abs_logz = (log_z.abs() * valid).sum() / valid.sum().clamp(min=1)

    size = len(batch)
    width = max(len(sample.candidates) for sample in batch)
    score_matrix = torch.full((size, width), -1e30, device=device)
    owner_index = torch.tensor(owner, dtype=torch.long, device=device)
    cand_index = torch.tensor(candidate, dtype=torch.long, device=device)
    score_matrix[owner_index, cand_index] = score
    teacher = np.full((size, width), np.nan, dtype=np.float32)
    for slot, sample in enumerate(batch):
        teacher[slot, : len(sample.teacher_z)] = sample.teacher_z.astype(np.float32)
    return {
        "scores": score_matrix,
        "ce": ce,
        "sn": sn,
        "abs_logz": abs_logz,
        "teacher": torch.from_numpy(teacher).to(device),
        "weights": torch.tensor([sample.weight for sample in batch], dtype=torch.float32, device=device),
        "admitted": np.asarray([sample.gold_admitted for sample in batch], dtype=bool),
        "owner": owner,
    }


def sample_losses(column, batch_size: int, teacher: torch.Tensor, weights: torch.Tensor,
                  lambda_kd: float, lambda_rank: float, temperature: float) -> tuple[torch.Tensor, dict]:
    """Listwise KD + pairwise rank losses, vectorised over the whole candidate matrix."""
    scores = column["scores"]
    valid = torch.isfinite(teacher) & (scores > -1e29)
    counts = valid.sum(dim=-1)
    usable = counts >= 2
    masked_scores = scores.masked_fill(~valid, -1e30)
    masked_teacher = (teacher / temperature).masked_fill(~valid, -1e30)
    logq = torch.log_softmax(masked_scores, dim=-1)
    probability = torch.softmax(masked_teacher, dim=-1)
    kd = -(probability * logq).sum(dim=-1)

    teacher_gap = masked_teacher[:, :, None] - masked_teacher[:, None, :]
    pair_valid = valid[:, :, None] & valid[:, None, :] & (teacher_gap > 0.25)
    pair = F.softplus(-(masked_scores[:, :, None] - masked_scores[:, None, :]))
    pair_count = pair_valid.sum(dim=(1, 2)).clamp(min=1)
    rank = (pair * pair_valid).sum(dim=(1, 2)) / pair_count

    sample_weight = weights * usable
    total = (sample_weight * (lambda_kd * kd + lambda_rank * rank)).sum() / sample_weight.sum().clamp(min=1)
    stats = {
        "kd": float((sample_weight * kd).sum().detach() / sample_weight.sum().clamp(min=1)),
        "rank": float((sample_weight * rank).sum().detach() / sample_weight.sum().clamp(min=1)),
        "samples": int(usable.sum()),
    }
    return total, stats


def export_model_file(model: TinyAR, path: Path, vocab: list[str], context_chars: int,
                      quant: str, attribution: str, license_name: str) -> dict:
    from safetensors.numpy import save_file

    tensors: dict[str, np.ndarray] = {}
    fallbacks: list[str] = []

    def add(name: str, matrix: np.ndarray, mode: str) -> None:
        resolved = export_tiny_ar.tensor_mode(mode, name)
        if resolved == "auto":
            # `auto` is a *decision*, not a layout: it picks int4 only where the group-64 kernel
            # can address every column, so a 160-wide file is mostly int8 while a 192-wide file
            # is all int4. Record the decision the file actually made.
            resolved = "int4" if matrix.shape[1] % export_tiny_ar.GROUP_SIZE == 0 else "int8"
            if resolved == "int8":
                fallbacks.append(name)
        produced, _ = export_tiny_ar.quantize_matrix(name, np.ascontiguousarray(matrix, dtype=np.float32), resolved)
        tensors.update(produced)

    with torch.no_grad():
        tok = model.tok.weight.detach().float().cpu().numpy()
        add("tok.weight", tok, "int8" if quant == "auto" else quant)
        tensors["pos.weight"] = model.pos.detach().float().cpu().numpy().copy()
        tensors["ln_f.weight"] = model.ln_f.weight.detach().float().cpu().numpy().copy()
        tensors["ln_f.bias"] = model.ln_f.bias.detach().float().cpu().numpy().copy()
        for layer, block in enumerate(model.blocks):
            prefix = f"blocks.{layer}"
            for name, module in (("qkv", block.qkv), ("proj", block.proj), ("fc", block.fc), ("out", block.out)):
                add(f"{prefix}.{name}.weight", module.weight.detach().float().cpu().numpy(), quant)
                tensors[f"{prefix}.{name}.bias"] = module.bias.detach().float().cpu().numpy().copy()
            for name, norm in (("ln1", block.ln1), ("ln2", block.ln2)):
                tensors[f"{prefix}.{name}.weight"] = norm.weight.detach().float().cpu().numpy().copy()
                tensors[f"{prefix}.{name}.bias"] = norm.bias.detach().float().cpu().numpy().copy()

    config = {
        "context": model.context,
        "context_chars": context_chars,
        "gelu_tanh": model.gelu_tanh,
        "n_embd": model.embd,
        "n_head": model.heads,
        "n_layer": model.layers,
        "self_normalized": model.self_normalized,
        "vocab": model.vocab_size,
    }
    if quant == "auto":
        if fallbacks:
            quantization = (
                "w4e8 mse-optimal group-64 int4 blocks + per-row int8 tok; "
                "per-row int8 on matrices whose width is not a multiple of 64 "
                f"({', '.join(fallbacks)})"
            )
        else:
            quantization = "w4e8 mse-optimal group-64 int4 blocks + per-row int8 tok"
    elif quant == "b_compat":
        quantization = (
            "per-row symmetric int8 qkv/proj/fc/tok + w4e8 mse-optimal group-64 int4 out "
            "(the 4L x 160 auto layout, pinned for cross-width comparison)"
        )
    else:
        quantization = "unquantized f32, every matrix"
    metadata = {
        "format": export_tiny_ar.PACKED_FORMAT,
        "config": json.dumps(config, separators=(",", ":"), sort_keys=True),
        "vocab": json.dumps(vocab, separators=(",", ":"), ensure_ascii=False),
        "attribution": attribution,
        "license": license_name,
        "quantization": quantization,
        "stage": "trained-tiny-ar",
        "quant_mode": quant,
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    save_file(tensors, str(path), metadata=metadata)
    problems = verify_export(path, config, vocab, quant)
    return {
        "path": str(path),
        "bytes": path.stat().st_size,
        "sha256": sha256_file(path),
        "config": config,
        "quantization": quantization,
        "problems": problems,
    }


def verify_export(path: Path, config: dict, vocab: list[str], quant: str) -> list[str]:
    if quant in ("auto", "b_compat"):
        problems = export_tiny_ar.verify(path, config, vocab)
        if quant == "b_compat":
            # The runtime-detected layout must be the *pinned* one, not whatever auto would pick.
            header = export_tiny_ar.read_safetensors_header(path)
            for layer in range(config["n_layer"]):
                prefix = f"blocks.{layer}"
                for suffix in ("qkv", "proj", "fc"):
                    if f"{prefix}.{suffix}.weight" not in header:
                        problems.append(f"{prefix}.{suffix}.weight: expected per-row int8")
                if f"{prefix}.out.weight.int4" not in header:
                    problems.append(f"{prefix}.out.weight: expected group-64 int4")
            if "tok.weight" not in header:
                problems.append("tok.weight: expected per-row int8")
        return problems
    header = export_tiny_ar.read_safetensors_header(path)
    metadata = header.pop("__metadata__", {})
    problems: list[str] = []
    if json.loads(metadata.get("config", "{}")) != config:
        problems.append("config metadata round-trip")
    if json.loads(metadata.get("vocab", "[]")) != vocab:
        problems.append("vocab metadata round-trip")
    embd = config["n_embd"]
    expected = [("tok.weight", [config["vocab"], embd]), ("pos.weight", [config["context"], embd])]
    for layer in range(config["n_layer"]):
        prefix = f"blocks.{layer}"
        for suffix, shape in (
            ("qkv.weight", [3 * embd, embd]),
            ("proj.weight", [embd, embd]),
            ("fc.weight", [4 * embd, embd]),
            ("out.weight", [embd, 4 * embd]),
        ):
            expected.append((f"{prefix}.{suffix}", shape))
    for name, shape in expected:
        entry = header.get(name)
        if entry is None:
            problems.append(f"{name}: missing")
        elif entry.get("dtype") != "F32" or entry.get("shape") != shape:
            problems.append(f"{name}: dtype/shape {entry.get('dtype')}/{entry.get('shape')}")
    return problems


def _unpack_int4(packed: np.ndarray, columns: int) -> np.ndarray:
    raw = packed.astype(np.int32)
    low = raw & 0x0F
    high = (raw >> 4) & 0x0F
    low = np.where(low >= 8, low - 16, low)
    high = np.where(high >= 8, high - 16, high)
    values = np.empty((packed.shape[0], columns), dtype=np.int8)
    values[:, 0::2] = low.astype(np.int8)
    values[:, 1::2] = high.astype(np.int8)
    return values


def dequantize_like_export(matrix: np.ndarray, mode: str) -> np.ndarray:
    """Quantise then decode with the runtime's arithmetic (int8: dot*scale; int4: group-64)."""
    if mode == "f32":
        return matrix.astype(np.float32)
    if mode in ("auto", "int4") and matrix.shape[1] % export_tiny_ar.GROUP_SIZE == 0:
        packed, scales = export_tiny_ar.quantize_int4_group64(matrix.astype(np.float32))
        values = _unpack_int4(packed, matrix.shape[1]).astype(np.float32)
        expanded = np.repeat(scales.astype(np.float32), export_tiny_ar.GROUP_SIZE, axis=1)
        return values * expanded
    values, scale = export_tiny_ar.quantize_int8_row(matrix.astype(np.float32))
    return values.astype(np.float32) * scale.astype(np.float32)[:, None]


def simulated_quantized(model: TinyAR, quant: str = "auto") -> TinyAR:
    """Round-trip the weights through `quant` so validation sees the deployed arithmetic."""
    other = copy.deepcopy(model)
    with torch.no_grad():
        other.tok.weight.copy_(
            torch.from_numpy(dequantize_like_export(
                other.tok.weight.detach().cpu().numpy(),
                export_tiny_ar.tensor_mode(quant, "tok.weight")))
        )
        for layer, block in enumerate(other.blocks):
            for name, module in (("qkv", block.qkv), ("proj", block.proj),
                                 ("fc", block.fc), ("out", block.out)):
                mode = export_tiny_ar.tensor_mode(quant, f"blocks.{layer}.{name}.weight")
                module.weight.copy_(
                    torch.from_numpy(dequantize_like_export(module.weight.detach().cpu().numpy(), mode))
                )
    return other


def parameter_count(model: TinyAR) -> int:
    return sum(parameter.numel() for parameter in model.parameters())


# --------------------------------------------------------------------------------------
# training
# --------------------------------------------------------------------------------------


def lr_lambda(step: int, total: int, warmup: float) -> float:
    warm = max(1, int(total * warmup))
    if step < warm:
        return (step + 1) / warm
    progress = (step - warm) / max(1, total - warm)
    return 0.1 + 0.9 * 0.5 * (1.0 + math.cos(math.pi * min(1.0, progress)))


def evaluate_kd_top1(model: TinyAR, samples: list["KDSample"], index, context, context_chars,
                     device: torch.device, batch_samples: int = 8) -> dict:
    model.eval()
    admitted_hits = admitted_total = 0
    all_hits = all_total = 0
    with torch.inference_mode():
        for start in range(0, len(samples), batch_samples):
            group = samples[start:start + batch_samples]
            records = []
            spans = []
            for sample in group:
                raw = kd_records(sample, index, context, context_chars)
                positions = [i for i, record in enumerate(raw) if record is not None]
                kept = [record for record in raw if record is not None]
                spans.append((len(records), len(records) + len(kept), positions))
                records.extend(kept)
            if not records:
                continue
            scores, _ = sequence_scores(model, records, device, context)
            scores = scores.cpu()
            for sample, (begin, end, positions) in zip(group, spans):
                if end <= begin:
                    continue
                best = int(torch.argmax(scores[begin:end]).item())
                hit = positions[best] == 0
                all_total += 1
                all_hits += int(hit)
                if sample.gold_admitted:
                    admitted_total += 1
                    admitted_hits += int(hit)
    return {
        "admitted_top1": admitted_hits / max(1, admitted_total),
        "admitted_samples": admitted_total,
        "all_top1": all_hits / max(1, all_total),
        "all_samples": all_total,
    }


def save_checkpoint(path: Path, model: TinyAR, meta: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    torch.save({"state_dict": model.state_dict(), "meta": json.dumps(meta, sort_keys=True)}, path)


def load_checkpoint(path: Path, model: TinyAR, device: torch.device) -> dict:
    try:
        payload = torch.load(path, map_location=device, weights_only=True)
    except TypeError:  # older torch
        payload = torch.load(path, map_location=device)
    model.load_state_dict(payload["state_dict"])
    return json.loads(payload["meta"]) if isinstance(payload.get("meta"), str) else {}


def train_run(args: argparse.Namespace) -> int:
    started = time.time()
    torch.manual_seed(args.seed)
    np.random.seed(args.seed)
    random.seed(args.seed)
    device = torch.device(args.device if torch.cuda.is_available() else "cpu")
    log(f"device={device} torch={torch.__version__}")

    vocab = load_vocab(args)
    index = char_index(vocab)
    lut = codepoint_lut(index, len(vocab))
    log(f"vocab={len(vocab)} single-char ids={len(index)}")

    preset = PRESETS.get(args.preset)
    layers = args.layers or (preset["layers"] if preset else 0)
    embd = args.embd or (preset["embd"] if preset else 0)
    heads = args.heads or (preset["heads"] if preset else 4)
    if not layers or not embd:
        raise SystemExit("--preset or --layers/--embd required")
    name = args.name or args.preset or f"tiny_{layers}x{embd}"
    data_dir = Path(args.data_dir)
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    is_documents = args.lm_format == "jsonl" or (
        args.lm_format == "auto" and (data_dir / "lm_train.jsonl.gz").is_file()
    )
    context = args.context or (128 if is_documents else 256)
    if context <= args.context_chars + args.lookahead:
        raise SystemExit(
            f"--context {context} must exceed context_chars {args.context_chars} + lookahead "
            f"{args.lookahead}; the position table has to cover the last trained position"
        )
    log(f"corpus={'jsonl documents' if is_documents else 'text lines'} window={args.context_chars} "
        f"stride={args.stride_chars} lookahead={args.lookahead} context={context}")

    model = TinyAR(len(vocab), layers, embd, heads, context).to(device)
    parameters = parameter_count(model)
    log(f"model={name} layers={layers} embd={embd} heads={heads} context={context} "
        f"context_chars={args.context_chars} params={parameters:,}")

    lm_corpus = None
    val_corpora: dict[str, Corpus] = {}
    if is_documents:
        val_path = resolve_data(data_dir, "lm_val.jsonl.gz")
        if args.stage in ("lm", "both"):
            lm_path = resolve_data(data_dir, "lm_train.jsonl.gz")
            log(f"loading LM documents {lm_path}")
            lm_corpus = load_json_documents(
                lm_path, lut, args.context_chars, args.stride_chars,
                args.max_train_chars, lookahead=args.lookahead,
                newline_boundary=args.newline_boundary,
            )
            log(f"LM corpus: {lm_corpus.stats['documents_kept']:,} docs / "
                f"{lm_corpus.chars:,} chars / {lm_corpus.lines:,} windows / "
                f"{len(lm_corpus.tokens):,} tokens")
            hist = lm_corpus.stats["position_histogram"]
            log("train position histogram: " + " ".join(
                f"{label}={entry['tokens']:,}({entry['share']:.1%})"
                for label, entry in hist["buckets"].items()
            ))
            log(f"train pos>=32 share={hist['share_position_ge_32']:.1%} "
                f"punct={json.dumps(lm_corpus.stats['punct'], ensure_ascii=False)} "
                f"dropped_unk={lm_corpus.stats['dropped_unk_chars']:,} "
                f"newline={json.dumps({key: lm_corpus.stats[key] for key in ('newline_boundary', 'newline_chars', 'newline_to_period', 'newline_dropped')}, ensure_ascii=False)}")
            coverage = hist.get("coverage", {})
            if coverage:
                log(f"position coverage: prefix 0..{coverage['prefix_positions'][1]} "
                    f"full={coverage['full_coverage_0_to_window']} "
                    f"tail={coverage['tail_prediction_positions'][0]}.."
                    f"{coverage['tail_prediction_positions'][1]} "
                    f"min/pos={coverage['tail_min_per_position']:,} "
                    f"unseen={coverage['tail_unseen']}")
        val_corpora = {
            domain: load_json_documents(
                val_path, lut, args.context_chars, args.stride_chars,
                args.val_max_chars, domains=[domain], lookahead=args.lookahead,
                newline_boundary=args.newline_boundary,
            )
            for domain in ("writing", "dialog")
        }
        val_corpus = merge_corpora(list(val_corpora.values()))
        log("LM val: " + " ".join(
            f"{domain}: {corpus.chars:,} chars / {corpus.lines:,} windows"
            for domain, corpus in val_corpora.items()
        ))
    else:
        if args.stage in ("lm", "both"):
            lm_path = resolve_data(data_dir, "lm_train.txt.gz")
            log(f"loading LM corpus {lm_path}")
            lm_corpus = load_lm_corpus(lm_path, lut, context, args.max_train_chars)
            log(f"LM corpus: {lm_corpus.lines:,} lines / {lm_corpus.chars:,} chars / "
                f"{len(lm_corpus.offsets) - 1:,} sequences")
        val_corpus = load_lm_corpus(resolve_data(data_dir, "lm_val.txt.gz"), lut, context, 0)
        log(f"LM val: {val_corpus.lines:,} lines / {val_corpus.chars:,} chars")

    amp = args.amp == "fp16" and device.type == "cuda"
    scaler = torch.amp.GradScaler("cuda", enabled=amp) if hasattr(torch, "amp") else torch.cuda.amp.GradScaler(enabled=amp)
    if not hasattr(torch.amp, "GradScaler"):
        scaler = torch.cuda.amp.GradScaler(enabled=amp)
    autocast = torch.autocast(device_type=device.type, dtype=torch.float16, enabled=amp)

    # Prod72 teacher: frozen, same vocabulary, resolved *before* the summary so every run
    # records exactly which weights produced the distillation target.
    teacher = None
    teacher_info = None
    teacher_amp = args.teacher_dtype == "fp16" and device.type == "cuda"
    if args.teacher_safetensors and args.stage in ("lm", "both"):
        if not is_documents:
            raise SystemExit("--teacher-safetensors requires the jsonl document corpus (stage 1)")
        teacher, teacher_config, teacher_vocab, teacher_info = load_packed_ar(
            Path(args.teacher_safetensors), device
        )
        if teacher_vocab != vocab:
            raise SystemExit(
                "teacher vocabulary differs from the student vocabulary; token-KD needs identical ids"
            )
        if int(teacher_config["context"]) < context:
            raise SystemExit(
                f"teacher context {teacher_config['context']} is shorter than the student window {context}"
            )
        teacher_info["kd_alpha"] = float(args.kd_alpha)
        teacher_info["kd_temp"] = float(args.kd_temp)
        teacher_info["kd_chunk"] = int(args.kd_chunk)
        teacher_info["autocast_fp16"] = bool(teacher_amp)
        log(f"teacher {teacher_info['path']} sha256={teacher_info['sha256'][:16]} "
            f"layers={teacher_config['n_layer']} embd={teacher_config['n_embd']} "
            f"context={teacher_config['context']} context_chars={teacher_config.get('context_chars')} "
            f"segment={teacher_info['has_segment']} params={teacher_info['parameters']:,}")
        log(f"token-KD objective: ce + {args.lambda_selfnorm}*logZ^2 + "
            f"{args.kd_alpha}*KL(teacher/T={args.kd_temp}) on every real-text position")

    summary: dict = {
        "name": name,
        "preset": args.preset,
        "parameters": parameters,
        "config": {
            "context": context,
            "context_chars": args.context_chars,
            "gelu_tanh": True,
            "n_embd": embd,
            "n_head": heads,
            "n_layer": layers,
            "self_normalized": True,
            "vocab": len(vocab),
        },
        "data": {
            "lm_train": {"lines": lm_corpus.lines, "chars": lm_corpus.chars} if lm_corpus else None,
            "lm_val": {"lines": val_corpus.lines, "chars": val_corpus.chars},
            "lm_format": "jsonl" if is_documents else "txt",
        },
        "stage1": None,
        "stage2": None,
        "teacher": teacher_info,
        "kd_token": {
            "alpha": float(args.kd_alpha),
            "temperature": float(args.kd_temp),
            "chunk_positions": int(args.kd_chunk),
            "micro_batch_tokens": int(args.micro_batch_tokens),
            "teacher_dtype": args.teacher_dtype,
        } if teacher else None,
        "exports": {},
        "timing": {},
    }

    # ---------------------------------------------------------------- stage 1: LM
    if args.stage in ("lm", "both"):
        optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, betas=(0.9, 0.98),
                                      weight_decay=args.weight_decay, eps=1e-8)
        batches = build_batches(lm_corpus.offsets, args.batch_tokens, args.max_seqs_batch)
        steps_per_epoch = len(batches)
        total_steps = args.lm_steps if args.lm_steps else int(steps_per_epoch * args.lm_epochs)
        log(f"stage1: batches/epoch={steps_per_epoch:,} epochs={args.lm_epochs} steps={total_steps:,}")
        rng = np.random.default_rng(args.seed)
        schedule = torch.optim.lr_scheduler.LambdaLR(
            optimizer, lambda step: lr_lambda(step, total_steps, args.warmup_frac)
        )
        model.train()
        history = []
        running_ce = 0.0
        running_sn = 0.0
        running_abs = 0.0
        running_kl = 0.0
        running_tokens = 0
        last_kl = None
        last_time = time.time()
        last_tokens = 0
        step = 0
        epoch_order: list[np.ndarray] = []
        while step < total_steps:
            if not epoch_order:
                epoch_order = [batches[i] for i in rng.permutation(len(batches))]
            rows = epoch_order.pop()
            chunks = split_lm_rows(lm_corpus, rows, args.micro_batch_tokens)
            batch_tokens_valid = sum(
                int(lm_corpus.offsets[int(row) + 1] - lm_corpus.offsets[int(row)]) - 1 for row in rows
            )
            loss = None
            for chunk in chunks:
                tokens, targets, lengths = collate_lm(lm_corpus, chunk)
                tokens = tokens.to(device)
                targets = targets.to(device)
                lengths = lengths.to(device)
                allowed = causal_allowed(tokens.shape[1], lengths, device)
                with autocast:
                    hidden = model(tokens, allowed)
                    logits = model.logits(hidden)
                ce, self_norm, abs_logz = loss_terms(logits, targets)
                finite_mask = int((targets != -100).sum())
                share = finite_mask / max(1, batch_tokens_valid)
                piece = (ce + args.lambda_selfnorm * self_norm) * share
                kd = None
                if teacher is not None:
                    teacher_logits = teacher_logits_for(teacher, tokens, allowed, teacher_amp)
                    kd = token_kd_loss(logits, teacher_logits, targets.ne(-100),
                                       args.kd_temp, args.kd_chunk)
                    piece = piece + args.kd_alpha * kd * share
                loss = piece if loss is None else loss + piece
                running_ce += float(ce.detach()) * finite_mask
                running_sn += float(self_norm.detach()) * finite_mask
                running_abs += float(abs_logz.detach()) * finite_mask
                if kd is not None:
                    running_kl += float(kd.detach()) * finite_mask
                    last_kl = float(kd.detach())
                running_tokens += finite_mask
            assert loss is not None
            optimizer.zero_grad(set_to_none=True)
            scaler.scale(loss).backward()
            scaler.unscale_(optimizer)
            torch.nn.utils.clip_grad_norm_(model.parameters(), args.grad_clip)
            scaler.step(optimizer)
            scaler.update()
            schedule.step()
            step += 1
            if step % args.log_every == 0 or step == total_steps:
                lr_now = schedule.get_last_lr()[0]
                now = time.time()
                rate = (step * args.batch_tokens - last_tokens) / max(1e-9, now - last_time)
                last_time, last_tokens = now, step * args.batch_tokens
                kd_text = (f" kl={running_kl / running_tokens:.4f}" if teacher is not None else "")
                log(f"stage1 step {step}/{total_steps} ce={running_ce / running_tokens:.4f} "
                    f"logz2={running_sn / running_tokens:.4f} |logZ|={running_abs / running_tokens:.4f}"
                    f"{kd_text} lr={lr_now:.2e} tok/s={rate:,.0f}")
                entry = {
                    "step": step,
                    "ce": running_ce / running_tokens,
                    "logz_squared": running_sn / running_tokens,
                    "mean_abs_logz": running_abs / running_tokens,
                    "lr": lr_now,
                }
                if teacher is not None:
                    entry["kd"] = running_kl / running_tokens
                history.append(entry)
                running_ce = running_sn = running_abs = running_kl = 0.0
                running_tokens = 0

        metrics = evaluate_lm(model, val_corpus, device)
        log(f"stage1 val: ppl={metrics['ppl']:.3f} mean_abs_logz={metrics['mean_abs_logz']:.4f}")
        v2_report = None
        if is_documents:
            polish = None
            if args.lm_polish_steps > 0 and metrics["mean_abs_logz"] > args.lm_polish_target:
                polish = selfnorm_polish(
                    model, lm_corpus, device, args.lm_polish_steps, args.lm_polish_lr,
                    args.lm_polish_lambda, args.lm_polish_target, args.batch_tokens,
                    args.max_seqs_batch, args.grad_clip, args.seed + 11,
                )
                metrics = evaluate_lm(model, val_corpus, device)
                log(f"selfnorm polish {polish['steps']} steps: ppl={metrics['ppl']:.3f} "
                    f"|logZ|={metrics['mean_abs_logz']:.4f}")
            positional = {domain: evaluate_lm_positional(model, corpus, device)
                          for domain, corpus in val_corpora.items()}
            positional["combined"] = combine_positional(positional)
            log("val NLL by position (f32): " + "  ".join(
                f"{label}={entry['nll']:.3f}" for label, entry in positional["combined"].items()
            ))
            curve = context_curve_report(
                model, val_path, lut, {"writing": ("writing",), "dialog": ("dialog",)},
                device, args.val_context_samples, args.context_chars,
                args.val_context_target, args.val_context_lengths, args.seed,
            )
            quantized = simulated_quantized(model, "auto")
            metrics_w4e8 = evaluate_lm(quantized, val_corpus, device)
            positional_w4e8 = {domain: evaluate_lm_positional(quantized, corpus, device)
                               for domain, corpus in val_corpora.items()}
            positional_w4e8["combined"] = combine_positional(positional_w4e8)
            log("val NLL by position (w4e8): " + "  ".join(
                f"{label}={entry['nll']:.3f}" for label, entry in positional_w4e8["combined"].items()
            ))
            curve_w4e8 = context_curve_report(
                quantized, val_path, lut, {"combined": ("writing", "dialog")},
                device, args.val_context_samples, args.context_chars,
                args.val_context_target, args.val_context_lengths, args.seed,
            )
            v2_report = {
                "train_corpus": lm_corpus.stats,
                "val_corpus": {domain: corpus.stats for domain, corpus in val_corpora.items()},
                "train_position_histogram": lm_corpus.stats["position_histogram"],
                "val_by_position_f32": positional,
                "val_by_position_w4e8": positional_w4e8,
                "context_curve_f32": curve,
                "context_curve_w4e8": curve_w4e8,
                "selfnorm_polish": polish,
                "quantization_delta": {
                    "nll_f32": -metrics["mean_logp_per_char"],
                    "nll_w4e8": -metrics_w4e8["mean_logp_per_char"],
                    "mean_abs_logz_f32": metrics["mean_abs_logz"],
                    "mean_abs_logz_w4e8": metrics_w4e8["mean_abs_logz"],
                },
            }
        summary["stage1"] = {
            "steps": total_steps,
            "epochs": args.lm_epochs,
            "steps_per_epoch": steps_per_epoch,
            "history": history,
            "val": metrics,
            "v2": v2_report,
            "kd_token": {
                "enabled": teacher is not None,
                "teacher": teacher_info,
                "alpha": float(args.kd_alpha),
                "temperature": float(args.kd_temp),
                "last_batch_kl": last_kl,
                "final_kl_window": (history[-1].get("kd") if history and teacher is not None else None),
            } if teacher is not None else {"enabled": False},
            "seconds": round(time.time() - started, 1),
        }
        save_checkpoint(out_dir / f"{name}_lm.pt", model, {"name": name, "stage": "lm", "step": total_steps})
        export = export_model_file(
            model, out_dir / f"{name}_lm.safetensors", vocab, args.context_chars, args.quant,
            args.attribution, args.license,
        )
        export["val"] = metrics
        if v2_report is not None:
            export["val_w4e8"] = v2_report["quantization_delta"]
        summary["exports"]["lm"] = export
        log(f"exported {export['path']} ({export['bytes']:,} bytes) problems={export['problems']}")
        if args.export_f32:
            f32 = export_model_file(
                model, out_dir / f"{name}_lm_f32.safetensors", vocab, args.context_chars, "f32",
                args.attribution, args.license,
            )
            summary["exports"]["lm_f32"] = f32
            log(f"exported {f32['path']} ({f32['bytes']:,} bytes) problems={f32['problems']}")
        if args.export_b_compat:
            compat = export_model_file(
                model, out_dir / f"{name}_lm_bcompat.safetensors", vocab, args.context_chars,
                "b_compat", args.attribution, args.license,
            )
            summary["exports"]["lm_b_compat"] = compat
            log(f"exported {compat['path']} ({compat['bytes']:,} bytes) problems={compat['problems']}")
        summary["timing"]["stage1_seconds"] = round(time.time() - started, 1)
        summary["timing"]["stage1_tokens_per_second"] = round(
            total_steps * args.batch_tokens / max(1e-9, time.time() - started), 1
        )

    # ---------------------------------------------------------------- stage 2: KD
    if args.stage in ("kd", "both"):
        if args.init:
            meta = load_checkpoint(Path(args.init), model, device)
            log(f"stage2 init from {args.init} ({json.dumps(meta)[:160]})")
        train_samples = load_kd_samples(resolve_data(data_dir, "phase8_train.jsonl.gz"), args.kd_train_limit)
        val_samples = load_kd_samples(resolve_data(data_dir, "phase8_val.jsonl.gz"), args.kd_val_limit)
        admitted = [sample for sample in val_samples if sample.gold_admitted]
        log(f"stage2: train={len(train_samples):,} val={len(val_samples):,} admitted={len(admitted):,}")

        optimizer = torch.optim.AdamW(model.parameters(), lr=args.kd_lr, betas=(0.9, 0.98),
                                      weight_decay=args.weight_decay, eps=1e-8)
        steps_per_epoch = math.ceil(len(train_samples) / args.kd_batch_samples)
        total_steps = args.kd_steps if args.kd_steps else int(steps_per_epoch * args.kd_epochs)
        milestones = {}
        for fraction in args.kd_checkpoints:
            step = int(round(fraction * steps_per_epoch))
            if 0 < step <= total_steps:
                milestones[step] = fraction
        log(f"stage2: steps/epoch={steps_per_epoch} epochs={args.kd_epochs} steps={total_steps} "
            f"checkpoints={sorted(milestones)}")
        schedule = torch.optim.lr_scheduler.LambdaLR(
            optimizer, lambda step: lr_lambda(step, total_steps, args.warmup_frac)
        )
        rng = np.random.default_rng(args.seed + 1)
        order = rng.permutation(len(train_samples))
        cursor = 0
        model.train()
        history = []
        results: dict[float, dict] = {}
        best = None
        running = {"ce": 0.0, "sn": 0.0, "kd": 0.0, "rank": 0.0, "abs": 0.0, "samples": 0}
        stage_started = time.time()
        total_tokens = 0
        for step in range(1, total_steps + 1):
            if cursor + args.kd_batch_samples > len(order):
                order = rng.permutation(len(train_samples))
                cursor = 0
            batch_indices = order[cursor:cursor + args.kd_batch_samples]
            cursor += args.kd_batch_samples
            batch = [train_samples[int(i)] for i in batch_indices]
            with autocast:
                column = kd_batch_tensors(model, batch, index, args.context, args.context_chars, device)
            owner_index = torch.tensor(column["owner"], dtype=torch.long, device=device)
            sequence_weights = column["weights"][owner_index]
            ce = (column["ce"] * sequence_weights).sum() / sequence_weights.sum()
            sn = (column["sn"] * sequence_weights).sum() / sequence_weights.sum()
            aux, aux_stats = sample_losses(
                column, len(batch), column["teacher"], column["weights"],
                args.lambda_kd, args.lambda_rank, args.kd_teacher_temp,
            )
            loss = ce + args.lambda_selfnorm * sn + aux
            optimizer.zero_grad(set_to_none=True)
            scaler.scale(loss).backward()
            scaler.unscale_(optimizer)
            torch.nn.utils.clip_grad_norm_(model.parameters(), args.grad_clip)
            scaler.step(optimizer)
            scaler.update()
            schedule.step()
            running["ce"] += float(ce.detach()) * len(batch)
            running["sn"] += float(sn.detach()) * len(batch)
            running["kd"] += aux_stats["kd"] * len(batch)
            running["rank"] += aux_stats["rank"] * len(batch)
            running["abs"] += float(column["abs_logz"].detach()) * len(batch)
            running["samples"] += len(batch)
            total_tokens += int(column["ce"].numel())
            if step % args.log_every == 0 or step in milestones or step == total_steps:
                n = max(1, running["samples"])
                log(f"stage2 step {step}/{total_steps} ce={running['ce'] / n:.4f} "
                    f"logz2={running['sn'] / n:.4f} kd={running['kd'] / n:.4f} "
                    f"rank={running['rank'] / n:.4f} |logZ|={running['abs'] / n:.4f} "
                    f"lr={schedule.get_last_lr()[0]:.2e} seq/s={total_tokens / max(1e-9, time.time() - stage_started):,.0f}")
                history.append({
                    "step": step,
                    "ce": running["ce"] / n,
                    "logz_squared": running["sn"] / n,
                    "kd": running["kd"] / n,
                    "rank": running["rank"] / n,
                    "mean_abs_logz": running["abs"] / n,
                    "lr": schedule.get_last_lr()[0],
                })
                running = {"ce": 0.0, "sn": 0.0, "kd": 0.0, "rank": 0.0, "abs": 0.0, "samples": 0}
            if step in milestones or step == total_steps:
                fraction = milestones.get(step, round(step / steps_per_epoch, 3))
                f32_metrics = evaluate_kd_top1(model, admitted, index, args.context, args.context_chars, device)
                quant_metrics = evaluate_kd_top1(
                    simulated_quantized(model, "auto"), admitted, index, args.context, args.context_chars, device
                )
                lm_metrics = evaluate_lm(model, val_corpus, device) if args.kd_eval_lm else None
                record = {
                    "step": step,
                    "epoch": fraction,
                    "kd_val_f32": f32_metrics,
                    "kd_val_w4e8": quant_metrics,
                    "lm_val": lm_metrics,
                }
                results[fraction] = record
                checkpoint_line = (
                    f"stage2 checkpoint epoch={fraction} f32_top1={f32_metrics['admitted_top1']:.4f} "
                    f"w4e8_top1={quant_metrics['admitted_top1']:.4f} "
                    f"ppl={lm_metrics['ppl']:.3f}" if lm_metrics else
                    f"stage2 checkpoint epoch={fraction} f32_top1={f32_metrics['admitted_top1']:.4f} "
                    f"w4e8_top1={quant_metrics['admitted_top1']:.4f}"
                )
                log(checkpoint_line)
                save_checkpoint(
                    out_dir / f"{name}_kd_ep{fraction}.pt", model,
                    {"name": name, "stage": "kd", "step": step, "epoch": fraction,
                     "admitted_top1": quant_metrics["admitted_top1"]},
                )
                key = (quant_metrics["admitted_top1"], quant_metrics["all_top1"], fraction)
                if best is None or key > best[0]:
                    best = (key, copy.deepcopy(model.state_dict()), record)
                    log(f"stage2 new best at epoch {fraction} -> {key[0]:.4f}")
                model.train()

        assert best is not None
        model.load_state_dict(best[1])
        best_record = best[2]
        before = evaluate_lm(model, val_corpus, device)
        pre_top1 = evaluate_kd_top1(
            simulated_quantized(model, "auto"), admitted, index, args.context, args.context_chars, device
        )
        log(f"stage2 pre-polish: ppl={before['ppl']:.3f} |logZ|={before['mean_abs_logz']:.4f} "
            f"w4e8_top1={pre_top1['admitted_top1']:.4f}")
        polish_record = {
            "before": before,
            "before_w4e8_top1": pre_top1,
            "target": args.selfnorm_polish_target,
            "steps": 0,
        }
        if args.selfnorm_polish_steps > 0 and before["mean_abs_logz"] > args.selfnorm_polish_target:
            polish_batches = build_batches(lm_corpus.offsets, args.batch_tokens, args.max_seqs_batch)
            optimizer = torch.optim.AdamW(model.parameters(), lr=args.selfnorm_polish_lr, eps=1e-8)
            model.train()
            polish_started = time.time()
            polish_rng = np.random.default_rng(args.seed + 7)
            for step in range(args.selfnorm_polish_steps):
                rows = polish_batches[int(polish_rng.integers(len(polish_batches)))]
                tokens, targets, lengths = collate_lm(lm_corpus, rows)
                tokens = tokens.to(device)
                targets = targets.to(device)
                lengths = lengths.to(device)
                allowed = causal_allowed(tokens.shape[1], lengths, device)
                with autocast:
                    logits = model.logits(model(tokens, allowed))
                ce, self_norm, _ = loss_terms(logits, targets)
                loss = ce + args.selfnorm_polish_lambda * self_norm
                optimizer.zero_grad(set_to_none=True)
                scaler.scale(loss).backward()
                scaler.unscale_(optimizer)
                torch.nn.utils.clip_grad_norm_(model.parameters(), args.grad_clip)
                scaler.step(optimizer)
                scaler.update()
                polish_record["steps"] = step + 1
                if (step + 1) % 20 == 0 or step + 1 == args.selfnorm_polish_steps:
                    probe = evaluate_lm(model, val_corpus, device, max_batches=24)
                    model.train()
                    if probe["mean_abs_logz"] <= args.selfnorm_polish_target:
                        break
            after = evaluate_lm(model, val_corpus, device)
            post_top1 = evaluate_kd_top1(
                simulated_quantized(model, "auto"), admitted, index, args.context, args.context_chars, device
            )
            polish_record.update({
                "after": after,
                "after_w4e8_top1": post_top1,
                "seconds": round(time.time() - polish_started, 1),
            })
            log(f"stage2 polish ({polish_record['steps']} steps): |logZ| "
                f"{before['mean_abs_logz']:.4f} -> {after['mean_abs_logz']:.4f}, "
                f"ppl {before['ppl']:.3f} -> {after['ppl']:.3f}, "
                f"w4e8_top1 {pre_top1['admitted_top1']:.4f} -> {post_top1['admitted_top1']:.4f}")
            if post_top1["admitted_top1"] < pre_top1["admitted_top1"] - 0.01:
                log("stage2 polish warning: admitted Top-1 dropped by more than 1 point; reverting")
                model.load_state_dict(best[1])
                polish_record["reverted"] = True
                polish_record["after"] = before
                after = before
        model.eval()
        metrics = polish_record.get("after", before)
        quantized = simulated_quantized(model, "auto")
        quant_lm = evaluate_lm(quantized, val_corpus, device)
        export = export_model_file(
            model, out_dir / f"{name}_kd.safetensors", vocab, args.context_chars, args.quant,
            args.attribution, args.license,
        )
        export["val_f32"] = metrics
        export["val_w4e8"] = quant_lm
        export["best_epoch"] = best_record["epoch"]
        summary["exports"]["kd"] = export
        log(f"exported {export['path']} ({export['bytes']:,} bytes) problems={export['problems']}")
        if args.export_f32:
            f32 = export_model_file(
                model, out_dir / f"{name}_kd_f32.safetensors", vocab, args.context_chars, "f32",
                args.attribution, args.license,
            )
            summary["exports"]["kd_f32"] = f32
        summary["stage2"] = {
            "steps": total_steps,
            "epochs": args.kd_epochs,
            "steps_per_epoch": steps_per_epoch,
            "history": history,
            "checkpoints": {str(k): v for k, v in sorted(results.items())},
            "best": best_record,
            "lambda_kd": args.lambda_kd,
            "lambda_rank": args.lambda_rank,
            "lambda_selfnorm": args.lambda_selfnorm,
            "val_lm_after": metrics,
            "val_lm_after_w4e8": quant_lm,
            "selfnorm_polish": polish_record,
            "seconds": round(time.time() - stage_started, 1),
        }

    summary["timing"]["total_seconds"] = round(time.time() - started, 1)
    if device.type == "cuda":
        summary["timing"]["cuda_peak_allocated_mb"] = round(torch.cuda.max_memory_allocated(device) / (1 << 20), 1)
        summary["timing"]["cuda_peak_reserved_mb"] = round(torch.cuda.max_memory_reserved(device) / (1 << 20), 1)
    summary_path = out_dir / f"{name}_summary.json"
    summary_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    log(f"summary -> {summary_path}")
    return 0


# --------------------------------------------------------------------------------------
# Prod72 parity gate: Python dequant/forward vs the frozen Rust binary
# --------------------------------------------------------------------------------------


def teacher_candidate_scores(teacher: TinyAR, index: dict[str, int], left: str,
                             candidates: list[str], window: int, context: int,
                             device: torch.device, amp: bool) -> list[float]:
    """``SentenceModel::score`` for one context and its candidates, in one padded batch."""
    encoded = [token for token in encode_str(left, index) if token != UNK]
    room = window if window else max(1, context - 1)
    prefix = [BOS] + encoded[max(0, len(encoded) - room):]
    limit = max(1, context - len(prefix))
    pads = max(len(encode_str(text, index)[:limit]) for text in candidates)
    width = len(prefix) + pads
    tokens = torch.zeros((len(candidates), width), dtype=torch.long, device=device)
    lengths = torch.zeros(len(candidates), dtype=torch.long, device=device)
    tails: list[list[int]] = []
    for slot, text in enumerate(candidates):
        tail = encode_str(text, index)[:limit]
        tails.append(tail)
        ids = prefix + tail
        tokens[slot, :len(ids)] = torch.tensor(ids, dtype=torch.long, device=device)
        lengths[slot] = len(ids)
    allowed = causal_allowed(width, lengths, device)
    logits = teacher_logits_for(teacher, tokens, allowed, amp).float()
    scores = []
    for slot, tail in enumerate(tails):
        start = len(prefix) - 1
        picked = [float(logits[slot, start + step, token]) for step, token in enumerate(tail)]
        scores.append(float(np.mean(picked)) if picked else float("nan"))
    return scores


def teacher_check_run(args: argparse.Namespace) -> int:
    from safetensors import safe_open  # noqa: F401 - load_packed_ar validates the archive

    device = torch.device(args.device if torch.cuda.is_available() else "cpu")
    teacher, config, vocab, info = load_packed_ar(Path(args.model), device)
    index = char_index(vocab)
    window = int(config.get("context_chars") or 0)
    context = int(config["context"])
    log(f"teacher {info['path']} sha256={info['sha256'][:16]} window={window} context={context} "
        f"segment={info['has_segment']} dtype=f32 device={device}")

    rows: list[dict] = []
    with open_text(Path(args.cases)) as handle:
        for line in handle:
            row = json.loads(line)
            if row.get("right"):
                continue  # right-context scoring adds continuation gain; the KD path never does
            scores = row.get("ar_scores")
            if not scores or not any(value is not None for value in scores):
                continue
            rows.append(row)
            if len(rows) >= args.limit:
                break
    if not rows:
        raise SystemExit(f"{args.cases} has no left-only rows with ar_scores")

    samples = []
    deltas: list[float] = []
    for number, row in enumerate(rows):
        candidates = [row["gold"]] + [str(text) for text in row["rivals"]]
        rust = row["ar_scores"]
        python = teacher_candidate_scores(
            teacher, index, str(row.get("left") or ""), candidates, window, context, device, False
        )
        pairs = []
        for text, reference, value in zip(candidates, rust, python):
            if reference is None or not math.isfinite(float(reference)) or not math.isfinite(value):
                continue
            delta = abs(float(reference) - value)
            deltas.append(delta)
            pairs.append({"candidate": text, "rust": float(reference), "python": value,
                          "abs_delta": delta})
        samples.append({
            "sample": number,
            "task": row.get("task"),
            "left_chars": len(str(row.get("left") or "")),
            "pairs": pairs,
            "max_abs_delta": max((pair["abs_delta"] for pair in pairs), default=None),
        })
        if pairs:
            log(f"sample {number:>2} task={row.get('task'):<18} left={len(row.get('left') or ''):>3} "
                f"pairs={len(pairs)} max|d|={samples[-1]['max_abs_delta']:.3e}")

    report = {
        "model": info,
        "cases": str(args.cases),
        "samples": len(samples),
        "pairs": len(deltas),
        "max_abs_delta": max(deltas) if deltas else None,
        "mean_abs_delta": float(np.mean(deltas)) if deltas else None,
        "gate": {
            "max_abs_tolerance": args.max_abs_tolerance,
            "mean_abs_tolerance": args.mean_abs_tolerance,
            "passed": bool(deltas) and max(deltas) <= args.max_abs_tolerance
            and float(np.mean(deltas)) <= args.mean_abs_tolerance,
        },
        "detail": samples,
    }
    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    log(f"pairs={report['pairs']} max|d|={report['max_abs_delta']:.4e} "
        f"mean|d|={report['mean_abs_delta']:.4e} gate={'PASS' if report['gate']['passed'] else 'FAIL'}")
    log(f"parity report -> {out}")
    return 0 if report["gate"]["passed"] else 1


# --------------------------------------------------------------------------------------
# numerical parity: PyTorch vs a line-by-line numpy transcription of the Rust kernels
# --------------------------------------------------------------------------------------


def rust_dot(a: np.ndarray, b: np.ndarray) -> np.float32:
    """math.rs::dot_kernel: eight independent lane accumulators, then the tail."""
    lanes = 8
    partial = np.zeros(lanes, dtype=np.float32)
    body = (len(a) // lanes) * lanes
    for index in range(0, body, lanes):
        partial += a[index:index + lanes] * b[index:index + lanes]
    total = np.float32(0.0)
    for lane in range(lanes):
        total = np.float32(total + partial[lane])
    for index in range(body, len(a)):
        total = np.float32(total + a[index] * b[index])
    return total


class RustEmulator:
    """Independent numpy transposition of forward.rs / math.rs for f32 packed files.

    Every step keeps the Rust order of operations: Pre-LN, qkv/proj, per-head scaled dot
    attention with a causal mask, gelu_tanh, residuals, final LN with eps 1e-5. The linear
    layers accumulate eight interleaved lanes and then sum the lanes in order (``dot`` in
    math.rs); only the within-lane reduction is vectorised.
    """

    def __init__(self, tensors: dict[str, np.ndarray], config: dict) -> None:
        self.vocab = config["vocab"]
        self.context = config["context"]
        self.embd = config["n_embd"]
        self.heads = config["n_head"]
        self.layers = config["n_layer"]
        self.tok = tensors["tok.weight"].astype(np.float32)
        self.pos = tensors["pos.weight"].astype(np.float32)
        self.ln_f_w = tensors["ln_f.weight"].astype(np.float32)
        self.ln_f_b = tensors["ln_f.bias"].astype(np.float32)
        self.blocks = []
        for layer in range(self.layers):
            prefix = f"blocks.{layer}"
            self.blocks.append({
                "ln1_w": tensors[f"{prefix}.ln1.weight"].astype(np.float32),
                "ln1_b": tensors[f"{prefix}.ln1.bias"].astype(np.float32),
                "qkv_w": tensors[f"{prefix}.qkv.weight"].astype(np.float32),
                "qkv_b": tensors[f"{prefix}.qkv.bias"].astype(np.float32),
                "proj_w": tensors[f"{prefix}.proj.weight"].astype(np.float32),
                "proj_b": tensors[f"{prefix}.proj.bias"].astype(np.float32),
                "ln2_w": tensors[f"{prefix}.ln2.weight"].astype(np.float32),
                "ln2_b": tensors[f"{prefix}.ln2.bias"].astype(np.float32),
                "fc_w": tensors[f"{prefix}.fc.weight"].astype(np.float32),
                "fc_b": tensors[f"{prefix}.fc.bias"].astype(np.float32),
                "out_w": tensors[f"{prefix}.out.weight"].astype(np.float32),
                "out_b": tensors[f"{prefix}.out.bias"].astype(np.float32),
            })

    @staticmethod
    def layer_norm(x: np.ndarray, weight: np.ndarray, bias: np.ndarray) -> np.ndarray:
        mean = x.mean(axis=-1, keepdims=True, dtype=np.float32)
        centered = x - mean
        variance = (centered * centered).mean(axis=-1, keepdims=True, dtype=np.float32)
        inverse = np.float32(1.0) / np.sqrt(variance + np.float32(LN_EPS))
        return (centered * inverse * weight + bias).astype(np.float32)

    @staticmethod
    def linear(x: np.ndarray, weight: np.ndarray, bias: np.ndarray) -> np.ndarray:
        """Rows of `x` dotted with every weight row; eight lane sums, summed in order."""
        lanes = 8
        width = x.shape[-1]
        total = np.zeros(x.shape[:-1] + (weight.shape[0],), dtype=np.float32)
        for lane in range(lanes):
            product = x[..., None, lane::lanes] * weight[None, :, lane::lanes]
            total += product.sum(axis=-1, dtype=np.float32)
        return total + bias

    def forward(self, ids: list[int]) -> np.ndarray:
        length = len(ids)
        hidden = self.embd
        heads = self.heads
        head = hidden // heads
        scale = np.float32(1.0 / math.sqrt(head))
        x = self.tok[np.asarray(ids)] + self.pos[:length]
        causal = np.tril(np.ones((length, length), dtype=bool))
        for block in self.blocks:
            h = self.layer_norm(x, block["ln1_w"], block["ln1_b"])
            qkv = self.linear(h, block["qkv_w"], block["qkv_b"])
            q = qkv[:, :hidden].reshape(length, heads, head).transpose(1, 0, 2)
            k = qkv[:, hidden:2 * hidden].reshape(length, heads, head).transpose(1, 0, 2)
            v = qkv[:, 2 * hidden:].reshape(length, heads, head).transpose(1, 0, 2)
            scores = np.matmul(q, k.transpose(0, 2, 1)) * scale
            scores = np.where(causal[None, :, :], scores, np.float32(-np.inf))
            highest = scores.max(axis=-1, keepdims=True)
            weights = np.exp(scores - highest)
            weights = weights / weights.sum(axis=-1, keepdims=True)
            attended = np.matmul(weights, v).transpose(1, 0, 2).reshape(length, hidden)
            x = x + self.linear(attended, block["proj_w"], block["proj_b"])
            h = self.layer_norm(x, block["ln2_w"], block["ln2_b"])
            ffn = self.linear(h, block["fc_w"], block["fc_b"])
            ffn = np.float32(0.5) * ffn * (
                np.float32(1.0)
                + np.tanh(np.float32(math.sqrt(2.0 / math.pi)) * (ffn + np.float32(0.044715) * ffn * ffn * ffn))
            )
            x = x + self.linear(ffn, block["out_w"], block["out_b"])
        return self.layer_norm(x, self.ln_f_w, self.ln_f_b)

    def score(self, context_ids: list[int], candidate_ids: list[int]) -> tuple[float, np.ndarray]:
        ids = context_ids + candidate_ids
        hidden = self.forward(ids[:-1] if len(ids) > 1 else ids)
        offset = len(context_ids)
        logprobs = np.asarray(
            [float(rust_dot(hidden[offset - 1 + index], self.tok[token]))
             for index, token in enumerate(candidate_ids)],
            dtype=np.float64,
        )
        return float(logprobs.mean()), logprobs


def torch_score(model: TinyAR, context_ids: list[int], candidate_ids: list[int],
                device: torch.device) -> tuple[float, np.ndarray]:
    ids = context_ids + candidate_ids
    tokens = torch.tensor([ids[:-1] if len(ids) > 1 else ids], dtype=torch.long, device=device)
    lengths = torch.tensor([tokens.shape[1]], dtype=torch.long, device=device)
    allowed = causal_allowed(tokens.shape[1], lengths, device)
    with torch.inference_mode():
        hidden = model(tokens, allowed)
        logits = model.logits(hidden).float()[0]
    offset = len(context_ids)
    values = []
    for index, token in enumerate(candidate_ids):
        values.append(float(logits[offset - 1 + index, token]))
    values = np.asarray(values, dtype=np.float64)
    return float(values.mean()), values


def check_run(args: argparse.Namespace) -> int:
    from safetensors.numpy import load_file

    path = Path(args.model)
    header = export_tiny_ar.read_safetensors_header(path)
    metadata = header["__metadata__"]
    config = json.loads(metadata["config"])
    vocab = json.loads(metadata["vocab"])
    tensors = load_file(str(path))
    index = char_index(vocab)
    emulator = RustEmulator(tensors, config)
    device = torch.device(args.device if torch.cuda.is_available() else "cpu")
    model = TinyAR(config["vocab"], config["n_layer"], config["n_embd"], config["n_head"],
                   config["context"], gelu_tanh=config.get("gelu_tanh", True),
                   self_normalized=config.get("self_normalized", True)).to(device)
    with torch.no_grad():
        model.tok.weight.copy_(torch.from_numpy(tensors["tok.weight"]))
        model.pos.copy_(torch.from_numpy(tensors["pos.weight"]))
        model.ln_f.weight.copy_(torch.from_numpy(tensors["ln_f.weight"]))
        model.ln_f.bias.copy_(torch.from_numpy(tensors["ln_f.bias"]))
        for layer, block in enumerate(model.blocks):
            prefix = f"blocks.{layer}"
            for name, module in (("qkv", block.qkv), ("proj", block.proj), ("fc", block.fc), ("out", block.out)):
                module.weight.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.weight"]))
                module.bias.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.bias"]))
            for name, norm in (("ln1", block.ln1), ("ln2", block.ln2)):
                norm.weight.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.weight"]))
                norm.bias.copy_(torch.from_numpy(tensors[f"{prefix}.{name}.bias"]))
    model.float().eval()
    log(f"model={path} config={json.dumps(config, sort_keys=True)}")

    rng = random.Random(args.seed)
    lines = []
    with open_text(Path(args.val_data)) as handle:
        for line in handle:
            text = line.strip()
            if len(text) >= 8:
                lines.append(text)
            if len(lines) >= 4000:
                break
    lines.sort(key=len, reverse=True)
    # A context longer than context_chars, assembled from several val lines, exercises the
    # "keep only the last context_chars characters" rule of prefix_tokens.
    long_context = "".join(lines[:40])
    rng.shuffle(lines)
    cases: list[tuple[list[int], list[int], str]] = []
    for number in range(args.cases):
        text = lines[number % len(lines)]
        split = max(1, min(len(text) - 2, len(text) // 2))
        context = text[:split]
        candidate = text[split:split + 12]
        prefix = prefix_ids(context, index, config["context_chars"], config["context"], len(candidate))
        tail = encode_str(candidate, index)[: max(1, config["context"] - len(prefix))]
        cases.append((prefix, tail, f"full:{len(context)}->{len(candidate)}"))
    # Add cases with a long context (trimmed to context_chars) and an empty one.
    for filler, label in ((200, "trim"), (0, "empty")):
        context = long_context[:filler] if filler else ""
        candidate = lines[1][:10]
        prefix = prefix_ids(context, index, config["context_chars"], config["context"], len(candidate))
        tail = encode_str(candidate, index)[: max(1, config["context"] - len(prefix))]
        cases.append((prefix, tail, label))

    worst_mean = 0.0
    worst_token = 0.0
    logz_values = []
    print(f"\n{'case':<16} {'ctx':>4} {'cand':>5} {'torch':>12} {'rust-emu':>12} {'|d mean|':>10} {'max |d tok|':>12}")
    for prefix, tail, label in cases:
        torch_mean, torch_values = torch_score(model, prefix, tail, device)
        rust_mean, rust_values = emulator.score(prefix, tail)
        delta_mean = abs(torch_mean - rust_mean)
        delta_token = float(np.max(np.abs(torch_values - rust_values))) if len(tail) else 0.0
        worst_mean = max(worst_mean, delta_mean)
        worst_token = max(worst_token, delta_token)
        print(f"{label:<16} {len(prefix):>4} {len(tail):>5} {torch_mean:>12.6f} {rust_mean:>12.6f} "
              f"{delta_mean:>10.2e} {delta_token:>12.2e}")
        logz_values.append((prefix, tail))

    # |logZ| of the exported model on the same prefixes, in torch f32.
    abs_values = []
    with torch.inference_mode():
        for prefix, tail, _ in cases:
            ids = prefix + tail
            tokens = torch.tensor([ids], dtype=torch.long, device=device)
            lengths = torch.tensor([tokens.shape[1]], dtype=torch.long, device=device)
            allowed = causal_allowed(tokens.shape[1], lengths, device)
            hidden = model(tokens, allowed)
            logits = model.logits(hidden).float()
            abs_values.append(float(torch.logsumexp(logits[0, max(0, len(prefix) - 1):], dim=-1).abs().mean()))
    logz = float(np.mean(abs_values))
    print(f"\nmean |logZ| over prediction positions: {logz:.4f}")
    print(f"worst mean-score |torch - rust-emu|: {worst_mean:.3e}")
    print(f"worst per-token |torch - rust-emu|:  {worst_token:.3e}")
    tolerance = args.tolerance
    ok = worst_mean <= tolerance and worst_token <= 1e-3
    print(f"parity gate (mean <= {tolerance:g}, token <= 1e-3): {'PASS' if ok else 'FAIL'}")
    return 0 if ok else 1


# --------------------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------------------


def common(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--vocab-from", type=Path, default=DEFAULT_VOCAB_FROM)
    parser.add_argument("--vocab-json", type=Path, default=None)
    parser.add_argument("--device", default="cuda")
    parser.add_argument("--seed", type=int, default=20261214)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)

    train = sub.add_parser("train", help="train / fine-tune / export")
    common(train)
    train.add_argument("--preset", choices=sorted(PRESETS), default="tiny_a")
    train.add_argument("--name", default="")
    train.add_argument("--layers", type=int, default=0)
    train.add_argument("--embd", type=int, default=0)
    train.add_argument("--heads", type=int, default=0)
    train.add_argument("--context", type=int, default=0,
                       help="position-table size; 0 = 128 for jsonl documents, 256 for text lines")
    train.add_argument("--context-chars", type=int, default=96)
    train.add_argument("--lm-format", choices=["auto", "txt", "jsonl"], default="auto")
    train.add_argument("--newline-boundary", choices=["period", "drop"], default="drop",
                       help="document corpora only: a '\\n' whose predecessor is neither "
                            "whitespace nor a sentence/pause mark is rewritten to the "
                            "in-vocabulary '。' (period) instead of vanishing as <unk>; "
                            "'drop' is the pre-PI-06D behaviour that welded 63.66%% of turns")
    train.add_argument("--stride-chars", type=int, default=64,
                       help="sliding-window stride over long documents (jsonl corpus)")
    train.add_argument("--lookahead", type=int, default=1,
                       help="extra characters after the window so position context_chars is trained")
    train.add_argument("--val-max-chars", type=int, default=0,
                       help="cap per-domain validation characters (smoke runs)")
    train.add_argument("--lm-polish-steps", type=int, default=300)
    train.add_argument("--lm-polish-target", type=float, default=0.05)
    train.add_argument("--lm-polish-lr", type=float, default=2e-4)
    train.add_argument("--lm-polish-lambda", type=float, default=1.0)
    train.add_argument("--val-context-lengths", type=int, nargs="+", default=[0, 8, 16, 32, 64])
    train.add_argument("--val-context-samples", type=int, default=500)
    train.add_argument("--val-context-target", type=int, default=16)
    train.add_argument("--data-dir", type=Path, default=DEFAULT_DATA_DIR)
    train.add_argument("--out-dir", type=Path, default=Path("/tmp/lueying-pi03b-out/smoke"))
    train.add_argument("--stage", choices=["lm", "kd", "both"], default="both")
    train.add_argument("--init", type=Path, default=None)
    train.add_argument("--max-train-chars", type=int, default=0)
    train.add_argument("--lm-epochs", type=float, default=3.0)
    train.add_argument("--lm-steps", type=int, default=0)
    train.add_argument("--kd-epochs", type=float, default=2.0)
    train.add_argument("--kd-steps", type=int, default=0)
    train.add_argument("--kd-checkpoints", type=float, nargs="+", default=[0.5, 1.0, 2.0])
    train.add_argument("--kd-train-limit", type=int, default=0)
    train.add_argument("--kd-val-limit", type=int, default=0)
    train.add_argument("--batch-tokens", type=int, default=4096)
    train.add_argument("--max-seqs-batch", type=int, default=512)
    train.add_argument("--kd-batch-samples", type=int, default=8)
    train.add_argument("--lr", type=float, default=2e-3)
    train.add_argument("--kd-lr", type=float, default=3e-4)
    train.add_argument("--weight-decay", type=float, default=0.01)
    train.add_argument("--warmup-frac", type=float, default=0.03)
    train.add_argument("--grad-clip", type=float, default=1.0)
    train.add_argument("--lambda-selfnorm", type=float, default=0.1)
    train.add_argument("--lambda-kd", type=float, default=0.5)
    train.add_argument("--lambda-rank", type=float, default=0.3)
    train.add_argument("--kd-teacher-temp", type=float, default=1.0)
    train.add_argument("--kd-eval-lm", action="store_true", default=True)
    train.add_argument("--selfnorm-polish-steps", type=int, default=300)
    train.add_argument("--selfnorm-polish-target", type=float, default=0.07)
    train.add_argument("--selfnorm-polish-lambda", type=float, default=1.0)
    train.add_argument("--selfnorm-polish-lr", type=float, default=2e-4)
    train.add_argument("--no-kd-eval-lm", dest="kd_eval_lm", action="store_false")
    train.add_argument("--teacher-safetensors", type=Path, default=None,
                       help="Prod72 packed teacher; enables same-vocabulary per-token KL in the LM stage")
    train.add_argument("--kd-alpha", type=float, default=0.5,
                       help="weight of the per-token KL term (0 disables the teacher loss)")
    train.add_argument("--kd-temp", type=float, default=2.0, help="distillation temperature")
    train.add_argument("--kd-chunk", type=int, default=1024,
                       help="prediction positions per KL chunk (bounds the 12288-wide f32 working set)")
    train.add_argument("--micro-batch-tokens", type=int, default=0,
                       help="0 = one forward per batch; else accumulate micro-batches of this size")
    train.add_argument("--teacher-dtype", choices=["fp16", "f32"], default="fp16",
                       help="autocast dtype for the frozen teacher forward")
    train.add_argument("--amp", choices=["fp16", "off"], default="fp16")
    train.add_argument("--quant", choices=["auto", "b_compat", "f32"], default="auto")
    train.add_argument("--export-f32", action="store_true")
    train.add_argument("--export-b-compat", action="store_true",
                       help="also export {name}_lm_bcompat.safetensors: the 4L x 160 auto "
                            "layout (int8 qkv/proj/fc, group-64 int4 out, int8 tok) pinned at "
                            "any width, so width is not confounded with precision")
    train.add_argument("--log-every", type=int, default=50)
    train.add_argument("--license", default="Apache-2.0")
    train.add_argument("--attribution", default=(
        "lueying Tiny-AR trained on the zero-overlap lueying LM corpus "
        "(lyruns_p8_blocks + lyruns_oof_tail, filtered against lyruns_p6_oof_blocks "
        "and dicts/eval-*.tsv) and MiniCPM5-2B-Base whole-string preference scores."
    ))

    check = sub.add_parser("check", help="PyTorch vs Rust-kernel parity on an f32 export")
    common(check)
    check.add_argument("--model", type=Path, required=True)
    check.add_argument("--val-data", type=Path, default=DEFAULT_DATA_DIR / "lm_val.txt.gz")
    check.add_argument("--cases", type=int, default=6)
    check.add_argument("--tolerance", type=float, default=1e-4)

    parity = sub.add_parser(
        "teacher-check",
        help="Python Prod72 dequant/forward vs the frozen Rust binary's ar_scores (hard gate 1)",
    )
    common(parity)
    parity.add_argument("--model", type=Path, required=True)
    parity.add_argument("--cases", type=Path, required=True,
                        help="phase8_*.jsonl.gz written by `lueying-bench dump-train-data --ar-model`")
    parity.add_argument("--out", type=Path, required=True)
    parity.add_argument("--limit", type=int, default=40)
    parity.add_argument("--max-abs-tolerance", type=float, default=0.05)
    parity.add_argument("--mean-abs-tolerance", type=float, default=0.005)
    return parser


def main(argv: list[str]) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "train":
        return train_run(args)
    if args.command == "teacher-check":
        return teacher_check_run(args)
    return check_run(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
