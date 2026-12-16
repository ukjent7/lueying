#!/usr/bin/env python3
"""Train the Phase 8 compact Bidirectional Transformer on Kaggle/Colab GPU.

Produces exact Rust-compatible Safetensors matching
``crates/rerank/src/bidirectional_transformer.rs`` layer-for-layer.

Default output is the v2 format (``lueying-bidirectional-transformer-v2``):

* ``rerank-bidirectional-v1.safetensors`` — per-row symmetric I8 quantized
  matrices + F32 vectors, including ``cand_bi_proj.weight``/``.scale``/``.bias``
  and a ``5 * n_embd``-wide ``cand_fc1``;
* ``rank-bidir-calibration-v1.txt`` — zero-centred temperature scaling
  ``sigmoid(a * logit)`` for ``bidirectional_logit``: the intercept is pinned
  to 0 so ``logit 0`` decodes to ``p = 0.5`` and exactly zero gain;
* ``phase8_train_report.json`` and checkpoints (best/last).

``--format v1`` still exports the original 4-wide candidate layout so existing
v1 assets remain loadable.  ``--arch v3`` exports
``lueying-bidirectional-transformer-v3``: the v2 candidate MLP plus a shared
context local cross encoder (``ctx_k_proj`` / ``ctx_v_proj`` /
``cand_q_proj`` / 3-tap ``cand_conv_*`` / ``cand_cross_ln`` /
``cand_cross_pos``).  ``--init-from-safetensors`` hot-starts v3 from a deployed
v2 asset by copying every matching tensor and the first ``5 * n_embd``
columns of ``cand_fc1.weight``.

The candidate MLP and the adjacent-character pair term mirror Rust exactly:

    p    = cand_bi_proj(token[c[j]])
    nxt  = token[c[j + 1]]
    s_bi = mean_j(dot(p, nxt)) / sqrt(n_embd)      (L >= 2, else 0)
    e_bi = mean_j(p * nxt)                         (L >= 2, else zeros)
    feat = [e_mean, h_mask*e_mean, h_left*e_first, h_right*e_last, e_bi]

Zero personal memory data is ever read or accepted. ``--self-test`` runs on a
pure-Python tiny v2 export plus a pure-Python calibrator fit and needs neither
PyTorch nor NumPy nor SciPy.
"""

from __future__ import annotations

import argparse
import gzip
import json
import math
import random
import struct
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Iterable

FORMAT_V1 = "lueying-bidirectional-transformer-v1"
FORMAT_V2 = "lueying-bidirectional-transformer-v2"
FORMAT_V3 = "lueying-bidirectional-transformer-v3"
DEFAULT_FORMAT = "v2"
DEFAULT_ARCH = "v2"
UNK_ID = 1
SPECIAL_CLS = 0
SPECIAL_MASK = 1
SPECIAL_SEP = 2
SPECIAL_EMPTY_LEFT = 3
SPECIAL_EMPTY_RIGHT = 4
SPECIAL_UNKNOWN_LEFT = 5
SPECIAL_UNKNOWN_RIGHT = 6
SEGMENT_SPECIAL = 0
SEGMENT_LEFT = 1
SEGMENT_RIGHT = 2
SEGMENT_INPUT = 3
LEFT_WINDOW = 32
RIGHT_WINDOW = 24
INPUT_WINDOW = 24
# v3 training defaults; v1/v2 keep the historical 32 / 24 / 24 windows.
V3_LEFT_WINDOW = 64
V3_RIGHT_WINDOW = 24
V3_INPUT_WINDOW = 32
V3_D_CROSS = 64
V3_MAX_CONTEXT_LEN = 128
D_CROSS_MIN = 16
D_CROSS_MAX = 128
INTENT_CLASSES = 4
PHASE8_TASK_NAMES = (
    "sentence_start_fill",
    "mid_sentence_insert",
    "selection_replace",
    "continuation",
)
TASK_TO_ID = {name: index for index, name in enumerate(PHASE8_TASK_NAMES)}
# 无上下文独立词/短语仍是续写意图,单独命名但映射到 continuation 指标桶。
TASK_TO_ID["standalone"] = TASK_TO_ID["continuation"]
CONTEXT_STATES = frozenset(("auto", "unknown", "empty", "text"))

# Heavy dependencies are optional so ``--self-test`` runs on a bare Python.
try:
    import numpy as np
except ImportError:  # pragma: no cover - exercised by the self-test environment
    np = None

try:
    import torch
    import torch.nn as nn
    import torch.nn.functional as F
    from torch.utils.data import DataLoader, Dataset
except ImportError:  # pragma: no cover
    torch = None
    nn = None
    F = None
    DataLoader = None
    Dataset = None

_ModuleBase = nn.Module if nn is not None else object
_DatasetBase = Dataset if Dataset is not None else object


def require_training_deps() -> None:
    missing = []
    if torch is None:
        missing.append("torch")
    if np is None:
        missing.append("numpy")
    if missing:
        raise SystemExit(
            "training requires "
            + ", ".join(missing)
            + "; install with `pip install torch numpy` "
            "(``--self-test`` works without them)"
        )


def gelu_tanh(x: "torch.Tensor") -> "torch.Tensor":
    return F.gelu(x, approximate="tanh")


def _torch_no_grad(func):
    """``torch.no_grad`` decorator that is inert when PyTorch is absent."""
    if torch is None:
        return func
    return torch.no_grad()(func)


class BiBlock(_ModuleBase):
    def __init__(self, n_embd: int, n_head: int, d_ff: int, dropout: float = 0.0):
        super().__init__()
        self.n_embd = n_embd
        self.n_head = n_head
        self.head_dim = n_embd // n_head
        self.ln1 = nn.LayerNorm(n_embd, eps=1e-5)
        self.qkv = nn.Linear(n_embd, 3 * n_embd)
        self.proj = nn.Linear(n_embd, n_embd)
        self.ln2 = nn.LayerNorm(n_embd, eps=1e-5)
        self.fc = nn.Linear(n_embd, d_ff)
        self.out = nn.Linear(d_ff, n_embd)
        # Dropout is train-only and adds no parameters, so exported shapes stay
        # identical to the inference graph.
        self.drop = nn.Dropout(dropout) if dropout > 0 else nn.Identity()

    def forward(self, x: "torch.Tensor", attn_mask: "torch.Tensor") -> "torch.Tensor":
        # x: [B, T, D], attn_mask: [B, 1, 1, T] (True = keep, False = pad)
        B, T, D = x.shape
        h = self.ln1(x)
        qkv = self.qkv(h).view(B, T, 3, self.n_head, self.head_dim)
        q = qkv[:, :, 0].transpose(1, 2)  # [B, H, T, Dh]
        k = qkv[:, :, 1].transpose(1, 2)
        v = qkv[:, :, 2].transpose(1, 2)
        # Full bidirectional attention (NO causal mask), only masking padding.
        attn = F.scaled_dot_product_attention(q, k, v, attn_mask=attn_mask, is_causal=False)
        attn = attn.transpose(1, 2).contiguous().view(B, T, D)
        x = x + self.drop(self.proj(attn))
        x = x + self.drop(self.out(gelu_tanh(self.fc(self.ln2(x)))))
        return x


class BidirectionalTransformerNet(_ModuleBase):
    def __init__(
        self,
        vocab: int,
        n_layer: int = 4,
        n_head: int = 6,
        n_embd: int = 192,
        d_ff: int = 512,
        max_context_len: int = 96,
        max_cand_len: int = 16,
        format_version: str = DEFAULT_FORMAT,
        dropout: float = 0.0,
        left_window: int = LEFT_WINDOW,
        right_window: int = RIGHT_WINDOW,
        input_window: int = INPUT_WINDOW,
        d_cross: int = 0,
    ):
        super().__init__()
        if format_version not in ("v1", "v2", "v3"):
            raise ValueError(f"unknown format {format_version!r}")
        if format_version == "v3":
            if not (D_CROSS_MIN <= d_cross <= D_CROSS_MAX):
                raise ValueError(
                    f"v3 d_cross must be in [{D_CROSS_MIN}, {D_CROSS_MAX}], got {d_cross}"
                )
            required = left_window + right_window + input_window + 4
            if max_context_len < required:
                raise ValueError(
                    f"max_context_len {max_context_len} cannot hold windows {required}"
                )
        elif d_cross != 0:
            raise ValueError("d_cross is only valid for the v3 architecture")
        self.format_version = format_version
        self.is_v1 = format_version == "v1"
        self.is_v2 = format_version == "v2"
        self.is_v3 = format_version == "v3"
        self.uses_pairs = format_version in ("v2", "v3")
        self.cfg = {
            "vocab": vocab,
            "n_layer": n_layer,
            "n_head": n_head,
            "n_embd": n_embd,
            "d_ff": d_ff,
            "max_context_len": max_context_len,
            "max_cand_len": max_cand_len,
        }
        if format_version == "v3" or (
            left_window,
            right_window,
            input_window,
        ) != (LEFT_WINDOW, RIGHT_WINDOW, INPUT_WINDOW):
            self.cfg.update(
                {
                    "left_window": left_window,
                    "right_window": right_window,
                    "input_window": input_window,
                }
            )
        if format_version == "v3":
            self.cfg["d_cross"] = d_cross
        self.token = nn.Embedding(vocab, n_embd)
        self.special = nn.Embedding(8, n_embd)
        self.segment = nn.Embedding(4, n_embd)
        self.intent = nn.Embedding(INTENT_CLASSES, n_embd)
        self.pos = nn.Embedding(max_context_len, n_embd)
        self.cand_pos = nn.Embedding(max_cand_len, n_embd)
        self.blocks = nn.ModuleList(
            [BiBlock(n_embd, n_head, d_ff, dropout) for _ in range(n_layer)]
        )
        self.final_ln = nn.LayerNorm(n_embd, eps=1e-5)
        self.intent_head = nn.Linear(n_embd, INTENT_CLASSES)
        self.cloze_proj = nn.Linear(n_embd, n_embd)
        self.left_proj = nn.Linear(n_embd, n_embd)
        self.right_proj = nn.Linear(n_embd, n_embd)
        if self.uses_pairs:
            self.cand_bi_proj = nn.Linear(n_embd, n_embd)
            feature_width = 5 * n_embd
        else:
            self.cand_bi_proj = None
            feature_width = 4 * n_embd
        if self.is_v3:
            self.ctx_k_proj = nn.Linear(n_embd, d_cross)
            self.ctx_v_proj = nn.Linear(n_embd, d_cross)
            self.cand_q_proj = nn.Linear(n_embd, d_cross)
            self.cand_conv_prev = nn.Linear(d_cross, d_cross, bias=False)
            self.cand_conv_self = nn.Linear(d_cross, d_cross, bias=False)
            self.cand_conv_next = nn.Linear(d_cross, d_cross, bias=False)
            # 独立模块只为让 state_dict 键恰好是 Rust 期望的
            # ``cand_conv.bias``(Parameter 名不允许含点)。
            self.cand_conv = nn.Module()
            self.cand_conv.bias = nn.Parameter(torch.zeros(d_cross))
            self.cand_cross_ln = nn.LayerNorm(d_cross, eps=1e-5)
            self.cand_cross_pos = nn.Embedding(max_cand_len, d_cross)
            feature_width = 5 * n_embd + 2 * d_cross + 1
        else:
            self.ctx_k_proj = None
            self.ctx_v_proj = None
            self.cand_q_proj = None
            self.cand_conv_prev = None
            self.cand_conv_self = None
            self.cand_conv_next = None
            self.cand_conv = None
            self.cand_cross_ln = None
            self.cand_cross_pos = None
        self.cand_fc1 = nn.Linear(feature_width, n_embd)
        self.cand_fc2 = nn.Linear(n_embd, 1)
        self.cand_drop = nn.Dropout(dropout) if dropout > 0 else nn.Identity()
        self._init_weights()
        if self.is_v3:
            nn.init.zeros_(self.cand_conv.bias)

    def _init_weights(self) -> None:
        for mod in self.modules():
            if isinstance(mod, nn.Linear):
                nn.init.normal_(mod.weight, mean=0.0, std=0.02)
                if mod.bias is not None:
                    nn.init.zeros_(mod.bias)
            elif isinstance(mod, nn.Embedding):
                nn.init.normal_(mod.weight, mean=0.0, std=0.02)

    def forward(
        self,
        is_special: "torch.Tensor",  # [B, T] bool
        ids: "torch.Tensor",         # [B, T] long
        seg: "torch.Tensor",         # [B, T] long
        marked: "torch.Tensor",      # [B, T] bool (CLS and MASK)
        valid_len: "torch.Tensor",   # [B] long
        mask_pos: "torch.Tensor",    # [B] long
        intent_idx: "torch.Tensor",  # [B] long
        cand_ids: "torch.Tensor",    # [B, K, C] long
        cand_lens: "torch.Tensor",   # [B, K] long
    ) -> tuple["torch.Tensor", "torch.Tensor"]:
        B, T = ids.shape
        D = self.cfg["n_embd"]
        device = ids.device

        pos_idx = torch.arange(T, device=device).unsqueeze(0).expand(B, T)
        tok_e = self.token(ids.clamp(0, self.cfg["vocab"] - 1))
        spc_e = self.special(ids.clamp(0, 7))
        x = torch.where(is_special.unsqueeze(-1), spc_e, tok_e)
        x = x + self.pos(pos_idx) + self.segment(seg)
        intent_e = self.intent(intent_idx).unsqueeze(1)  # [B, 1, D]
        x = x + torch.where(marked.unsqueeze(-1), intent_e, torch.zeros_like(x))

        attn_mask = (pos_idx < valid_len.unsqueeze(1)).unsqueeze(1).unsqueeze(2)  # [B, 1, 1, T]
        for blk in self.blocks:
            x = blk(x, attn_mask)

        batch_idx = torch.arange(B, device=device)
        if self.is_v3:
            # v3 对整条序列做末层归一化,这样每个上下文 token 都有可投影的
            # H_norm;[CLS]/[MASK]/边界取值与 v1/v2 完全一致。
            h_all = self.final_ln(x)
            h_cls = h_all[:, 0]
            h_mask = h_all[batch_idx, mask_pos]
            h_left = h_all[batch_idx, mask_pos - 1]
            h_right = h_all[batch_idx, mask_pos + 1]
        else:
            h_cls = self.final_ln(x[:, 0])
            h_mask = self.final_ln(x[batch_idx, mask_pos])
            h_left = self.final_ln(x[batch_idx, mask_pos - 1])
            h_right = self.final_ln(x[batch_idx, mask_pos + 1])

        intent_logits = self.intent_head(h_cls)  # [B, 4]
        h_cloze = self.cloze_proj(h_mask)        # [B, D]
        h_l = self.left_proj(h_left)             # [B, D]
        h_r = self.right_proj(h_right)           # [B, D]

        # Candidate scoring: cand_ids [B, K, C]
        _, K, C = cand_ids.shape
        c_pos = torch.arange(C, device=device)
        c_mask = c_pos.view(1, 1, C) < cand_lens.unsqueeze(-1)  # [B, K, C]
        c_emb = self.token(cand_ids)                            # [B, K, C, D]
        c_emb_pos = c_emb + self.cand_pos(c_pos).view(1, 1, C, D)

        denom = cand_lens.clamp(min=1).unsqueeze(-1).to(c_emb.dtype)  # [B, K, 1]
        e_mean = (c_emb_pos * c_mask.unsqueeze(-1)).sum(dim=2) / denom  # [B, K, D]
        e_first = c_emb[:, :, 0, :]  # [B, K, D]
        last_idx = (cand_lens - 1).clamp(min=0).view(B, K, 1, 1).expand(B, K, 1, D)
        e_last = c_emb.gather(dim=2, index=last_idx).squeeze(2)  # [B, K, D]

        inv_sqrt = 1.0 / math.sqrt(D)
        # s_cloze = mean_j dot(h_cloze, c_emb_j) / sqrt(D)
        cloze_dots = (c_emb * h_cloze.view(B, 1, 1, D)).sum(dim=-1)  # [B, K, C]
        s_cloze = ((cloze_dots * c_mask).sum(dim=-1) / cand_lens.clamp(min=1).to(c_emb.dtype)) * inv_sqrt
        s_left = (e_first * h_l.unsqueeze(1)).sum(dim=-1) * inv_sqrt
        s_right = (e_last * h_r.unsqueeze(1)).sum(dim=-1) * inv_sqrt

        if self.uses_pairs:
            # Adjacent-character pair fluency inside one candidate. Positions
            # j and j+1 are both real only when j < cand_len - 1; L <= 1 is
            # exactly zero, matching Rust.
            if C >= 2:
                pair_mask = (
                    torch.arange(C - 1, device=device).view(1, 1, C - 1)
                    < (cand_lens - 1).unsqueeze(-1)
                )  # [B, K, C-1]
                projected = self.cand_bi_proj(c_emb[:, :, :-1, :])
                next_emb = c_emb[:, :, 1:, :]
                products = projected * next_emb * pair_mask.unsqueeze(-1)
                pairs = (cand_lens - 1).clamp(min=1).to(c_emb.dtype).unsqueeze(-1)
                has_pair = (cand_lens >= 2).to(c_emb.dtype)
                e_bi = products.sum(dim=2) / pairs
                s_bi = products.sum(dim=(2, 3)) / pairs.squeeze(-1) * inv_sqrt
                e_bi = e_bi * has_pair.unsqueeze(-1)
                s_bi = s_bi * has_pair
            else:
                e_bi = torch.zeros((B, K, D), device=device, dtype=c_emb.dtype)
                s_bi = torch.zeros((B, K), device=device, dtype=c_emb.dtype)
        else:
            e_bi = torch.zeros((B, K, D), device=device, dtype=c_emb.dtype)
            s_bi = torch.zeros((B, K), device=device, dtype=c_emb.dtype)

        if self.is_v3:
            d_cross = self.cfg["d_cross"]
            cross_scale = 1.0 / math.sqrt(d_cross)
            # 每个键只算一次的共享 K/V bank。
            k_ctx = self.ctx_k_proj(h_all)  # [B, T, d_cross]
            v_ctx = self.ctx_v_proj(h_all)  # [B, T, d_cross]

            # 唯一字符投影由 PyTorch 的嵌入表批量完成,语义等同 Rust 的
            # 逐唯一 token 缓存:同一个 token id 只乘一次 cand_q_proj。
            q_char = self.cand_q_proj(c_emb)  # [B, K, C, d_cross]
            x_cross = q_char + self.cand_cross_pos(c_pos).view(1, 1, C, d_cross)
            # Padding 位置必须先清成 0,否则 3-tap 会把 padding 的 q_char
            # 泄给最后一个真实字符。
            x_cross = x_cross * c_mask.unsqueeze(-1)
            zeros = torch.zeros(
                (B, K, 1, d_cross), device=device, dtype=x_cross.dtype
            )
            padded = torch.cat([zeros, x_cross, zeros], dim=2)  # [B, K, C+2, dc]
            previous = padded[:, :, 0:C, :]
            current = padded[:, :, 1 : C + 1, :]
            following = padded[:, :, 2 : C + 2, :]
            conv = (
                self.cand_conv_prev(previous)
                + self.cand_conv_self(current)
                + self.cand_conv_next(following)
                + self.cand_conv.bias.view(1, 1, 1, d_cross)
            )
            local = x_cross + gelu_tanh(conv)
            h_cross = self.cand_cross_ln(local) * c_mask.unsqueeze(-1)

            ctx_mask = (pos_idx < valid_len.unsqueeze(1)).view(B, 1, 1, T)
            scores = (
                torch.matmul(h_cross, k_ctx.unsqueeze(1).transpose(-2, -1)).float()
                * cross_scale
            )
            scores = scores.masked_fill(~ctx_mask, -1e9)
            attention = torch.softmax(scores, dim=-1).to(v_ctx.dtype)
            context = torch.matmul(attention, v_ctx.unsqueeze(1))  # [B, K, C, d_cross]
            pair = h_cross * context
            lens = cand_lens.clamp(min=1).to(c_emb.dtype)
            cross_mul = (pair * c_mask.unsqueeze(-1)).sum(dim=2) / lens.unsqueeze(-1)
            cross_ctx = (context * c_mask.unsqueeze(-1)).sum(dim=2) / lens.unsqueeze(-1)
            cross_dot = ((pair.sum(dim=-1) * c_mask).sum(dim=-1) / lens) * cross_scale

            features = [
                e_mean,
                h_cloze.unsqueeze(1) * e_mean,
                h_l.unsqueeze(1) * e_first,
                h_r.unsqueeze(1) * e_last,
                e_bi,
                cross_mul,
                cross_ctx,
                cross_dot.unsqueeze(-1),
            ]
            feat = torch.cat(features, dim=-1)
            mlp = self.cand_fc2(self.cand_drop(gelu_tanh(self.cand_fc1(feat)))).squeeze(-1)
            cand_logits = mlp + s_cloze + s_left + s_right + s_bi + cross_dot
            return cand_logits, intent_logits

        features = [
            e_mean,
            h_mask.unsqueeze(1) * e_mean,
            h_left.unsqueeze(1) * e_first,
            h_right.unsqueeze(1) * e_last,
        ]
        if self.uses_pairs:
            features.append(e_bi)

        feat = torch.cat(features, dim=-1)  # [B, K, 4*D] or [B, K, 5*D]
        mlp = self.cand_fc2(self.cand_drop(gelu_tanh(self.cand_fc1(feat)))).squeeze(-1)
        cand_logits = mlp + s_cloze + s_left + s_right
        if self.uses_pairs:
            cand_logits = cand_logits + s_bi
        return cand_logits, intent_logits


def _slot_window_tokens(
    char_to_id: dict[str, int],
    text: str | None,
    state: str,
    window: int,
    keep_tail: bool,
) -> tuple[list[int], int | None]:
    """Return ``(tokens, special_id)`` for one context side.

    ``special_id`` is ``None`` when real text tokens must be written.  State
    overrides the string: ``unknown`` must never fall back to ``EMPTY`` merely
    because the text happens to be empty.
    """
    state = (state or "auto").lower()
    if text is None or state == "unknown":
        return [], SPECIAL_UNKNOWN_LEFT if keep_tail else SPECIAL_UNKNOWN_RIGHT
    text = str(text)
    if state == "empty" or (state == "auto" and text == ""):
        return [], SPECIAL_EMPTY_LEFT if keep_tail else SPECIAL_EMPTY_RIGHT
    clipped = text[-window:] if keep_tail else text[:window]
    tokens = [char_to_id.get(ch, UNK_ID) for ch in clipped]
    if not tokens:
        return [], SPECIAL_EMPTY_LEFT if keep_tail else SPECIAL_EMPTY_RIGHT
    return tokens, None


def encode_context_sample(
    char_to_id: dict[str, int],
    left: str | None,
    right: str | None,
    input_raw: str,
    max_context_len: int,
    left_state: str = "auto",
    right_state: str = "auto",
    left_window: int = LEFT_WINDOW,
    right_window: int = RIGHT_WINDOW,
    input_window: int = INPUT_WINDOW,
) -> tuple[list[bool], list[int], list[int], list[bool], int]:
    """Exact mirror of crates/rerank/src/bidirectional_transformer.rs::encode_key.

    ``unknown`` and ``empty`` are deliberately distinct special rows, matching
    the Rust inference path (``None`` vs ``Some("")``).  The three windows are
    configuration values: v1/v2 default to 32 / 24 / 24, v3 trains with
    64 / 24 / 32.
    """
    left_tokens, left_special = _slot_window_tokens(
        char_to_id, left, left_state, left_window, True
    )
    right_tokens, right_special = _slot_window_tokens(
        char_to_id, right, right_state, right_window, False
    )

    left_cap = max(max_context_len - 4, 1)
    if len(left_tokens) > left_cap:
        left_tokens = left_tokens[-left_cap:]
    left_slots = max(len(left_tokens), 1)
    right_cap = max(max_context_len - (3 + left_slots), 1)
    right_tokens = right_tokens[:right_cap]

    is_special: list[bool] = []
    ids: list[int] = []
    seg: list[int] = []
    marked: list[bool] = []

    is_special.append(True); ids.append(SPECIAL_CLS); seg.append(SEGMENT_SPECIAL); marked.append(True)
    if left_tokens:
        for t in left_tokens:
            is_special.append(False); ids.append(t); seg.append(SEGMENT_LEFT); marked.append(False)
    else:
        is_special.append(True); ids.append(left_special or SPECIAL_EMPTY_LEFT); seg.append(SEGMENT_LEFT); marked.append(False)

    mask_pos = len(ids)
    is_special.append(True); ids.append(SPECIAL_MASK); seg.append(SEGMENT_SPECIAL); marked.append(True)

    if right_tokens:
        for t in right_tokens:
            is_special.append(False); ids.append(t); seg.append(SEGMENT_RIGHT); marked.append(False)
    else:
        is_special.append(True); ids.append(right_special or SPECIAL_EMPTY_RIGHT); seg.append(SEGMENT_RIGHT); marked.append(False)

    is_special.append(True); ids.append(SPECIAL_SEP); seg.append(SEGMENT_SPECIAL); marked.append(False)

    room = max_context_len - len(ids)
    for ch in input_raw[: min(input_window, room)]:
        is_special.append(False); ids.append(char_to_id.get(ch, UNK_ID)); seg.append(SEGMENT_INPUT); marked.append(False)

    return is_special, ids, seg, marked, mask_pos


def _normalize_context_state(value: Any) -> str:
    state = str(value or "auto").lower()
    return state if state in CONTEXT_STATES else "auto"


def _finite_score(value: Any) -> float | None:
    """Teacher/base score parser: only finite real numbers are valid.

    ``None``/missing/NaN all mean "no such score" and stay ``None``.  Never
    coerce a missing teacher value to 0.0.
    """
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    score = float(value)
    return score if math.isfinite(score) else None


def _aligned_score(raw: Any, index: int) -> float | None:
    if not isinstance(raw, list) or index >= len(raw):
        return None
    return _finite_score(raw[index])


def _standardize_valid_scores(
    values: list[float | None],
) -> list[float | None]:
    """Zero-mean unit-variance normalisation inside one candidate group.

    The mean/stddev are computed only over the valid subset.  Missing entries
    stay ``None`` and must never be coerced to 0.0.
    """
    indices = [index for index, value in enumerate(values) if value is not None]
    if not indices:
        return [None] * len(values)
    valid = [float(values[index]) for index in indices]
    mean = sum(valid) / len(valid)
    variance = sum((value - mean) ** 2 for value in valid) / len(valid)
    std = max(math.sqrt(variance), 1e-3)
    standardised: list[float | None] = [None] * len(values)
    for index in indices:
        standardised[index] = (float(values[index]) - mean) / std
    return standardised


def _blend_teacher_scores(
    ar_scores: list[float | None],
    minicpm_scores: list[float | None],
    minicpm_weight: float,
    ar_weight: float,
) -> list[float | None]:
    """Per-group z-score blend of MiniCPM and AR teachers.

    Candidates where both teachers are valid use ``w_m * z_m + w_a * z_a``.
    Candidates with only one valid teacher fall back to that teacher's
    standardised value.  Candidates with neither stay ``None``.
    """
    if len(ar_scores) != len(minicpm_scores):
        raise ValueError("teacher score lists must align")
    ar_z = _standardize_valid_scores(ar_scores)
    mini_z = _standardize_valid_scores(minicpm_scores)
    blended: list[float | None] = []
    for ar_value, mini_value in zip(ar_z, mini_z):
        if ar_value is not None and mini_value is not None:
            blended.append(minicpm_weight * mini_value + ar_weight * ar_value)
        elif mini_value is not None:
            blended.append(mini_value)
        elif ar_value is not None:
            blended.append(ar_value)
        else:
            blended.append(None)
    return blended


def _select_teacher_scores(
    ar_scores: list[float | None],
    minicpm_scores: list[float | None],
    teacher_field: str,
    minicpm_weight: float,
    ar_weight: float,
) -> tuple[float | None, ...]:
    if teacher_field == "ar_scores":
        return tuple(ar_scores)
    if teacher_field == "minicpm_scores":
        return tuple(minicpm_scores)
    if teacher_field == "blend":
        return tuple(
            _blend_teacher_scores(
                ar_scores, minicpm_scores, minicpm_weight, ar_weight
            )
        )
    raise ValueError(f"unknown teacher field {teacher_field!r}")


def _teacher_scores_for_group(
    raw_ar: Any,
    raw_minicpm: Any,
    count: int,
    teacher_field: str,
    minicpm_weight: float,
    ar_weight: float,
) -> tuple[float | None, ...]:
    """Parse one candidate group (gold + rivals) for the selected teacher."""
    ar_scores = [_aligned_score(raw_ar, index) for index in range(count)]
    minicpm_scores = [_aligned_score(raw_minicpm, index) for index in range(count)]
    return _select_teacher_scores(
        ar_scores, minicpm_scores, teacher_field, minicpm_weight, ar_weight
    )


class EditDataset(_DatasetBase):
    """Compact Phase 8 dataset.

    Each sample is a small tuple of strings instead of the parsed JSON dict, and
    contexts/candidates are truncated to the windows the model can see. 500k
    samples therefore stay comfortably inside a Colab T4's 12.7 GB RAM.

    ``left_state``/``right_state`` default to ``auto`` for older JSONL, but new
    exports carry the exact business state so ``UNKNOWN_*`` and ``EMPTY_*`` never
    collapse into the same training row.
    """

    def __init__(
        self,
        path: Path,
        char_to_id: dict[str, int],
        max_context_len: int = 96,
        max_cand_len: int = 16,
        max_cands: int = 16,
        teacher_field: str = "ar_scores",
        minicpm_weight: float = 0.7,
        ar_weight: float = 0.3,
        left_window: int = LEFT_WINDOW,
        right_window: int = RIGHT_WINDOW,
        input_window: int = INPUT_WINDOW,
    ):
        self.samples: list[tuple[Any, ...]] = []
        self.char_to_id = char_to_id
        self.max_context_len = max_context_len
        self.max_cand_len = max_cand_len
        self.max_cands = max_cands
        self.teacher_field = teacher_field
        self.minicpm_weight = minicpm_weight
        self.ar_weight = ar_weight
        self.left_window = left_window
        self.right_window = right_window
        self.input_window = input_window
        keep_rivals = max(max_cands - 1, 1)
        with gzip.open(path, "rt", encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                row = json.loads(line)
                gold = row.get("gold") or ""
                raw_rivals = row.get("rivals") or []
                if not gold or not raw_rivals:
                    continue
                task_id = TASK_TO_ID.get(row.get("task", ""), -1)
                if task_id < 0:
                    continue
                raw_ar = row.get("ar_scores")
                raw_minicpm = row.get("minicpm_scores")
                raw_base = row.get("base_scores")
                rivals: list[str] = []
                ar_rivals: list[float | None] = []
                minicpm_rivals: list[float | None] = []
                base_rivals: list[float | None] = []
                for index, text in enumerate(raw_rivals):
                    if len(rivals) >= keep_rivals:
                        break
                    if not text:
                        continue
                    clipped = str(text)[:max_cand_len]
                    if not clipped:
                        continue
                    rivals.append(clipped)
                    ar_rivals.append(_aligned_score(raw_ar, index + 1))
                    minicpm_rivals.append(_aligned_score(raw_minicpm, index + 1))
                    base_rivals.append(_aligned_score(raw_base, index + 1))
                if not rivals:
                    continue
                intent = int(row.get("intent", 0))
                # 旧 JSONL 没有 state 字段:缺失的左/右文按旧的空串语义处理;
                # 显式 null 才是 unknown。
                left = row["left"] if "left" in row else ""
                right = row["right"] if "right" in row else ""
                left = None if left is None else str(left)
                right = None if right is None else str(right)
                left_state = _normalize_context_state(row.get("left_state"))
                right_state = _normalize_context_state(row.get("right_state"))
                input_raw = str(row.get("input_raw") or "")[: self.input_window]
                ar_scores = [_aligned_score(raw_ar, 0)] + ar_rivals
                minicpm_scores = [_aligned_score(raw_minicpm, 0)] + minicpm_rivals
                teacher_scores = _select_teacher_scores(
                    ar_scores,
                    minicpm_scores,
                    teacher_field,
                    minicpm_weight,
                    ar_weight,
                )
                base_scores = (
                    (_aligned_score(raw_base, 0),)
                    + tuple(base_rivals)
                )
                self.samples.append(
                    (
                        intent,
                        task_id,
                        left,
                        left_state,
                        right,
                        right_state,
                        input_raw,
                        gold[:max_cand_len],
                        tuple(rivals),
                        teacher_scores,
                        base_scores,
                    )
                )

    def __len__(self) -> int:
        return len(self.samples)

    def __getitem__(self, idx: int) -> dict[str, Any]:
        (
            intent,
            task_id,
            left,
            left_state,
            right,
            right_state,
            input_raw,
            gold,
            rivals,
            teacher_scores,
            base_scores,
        ) = self.samples[idx]
        is_sp, ids, seg, mk, mask_pos = encode_context_sample(
            self.char_to_id,
            left,
            right,
            input_raw,
            self.max_context_len,
            left_state=left_state,
            right_state=right_state,
            left_window=self.left_window,
            right_window=self.right_window,
            input_window=self.input_window,
        )
        cands = (gold,) + rivals
        cand_ids = np.zeros((self.max_cands, self.max_cand_len), dtype=np.int64)
        cand_lens = np.zeros(self.max_cands, dtype=np.int64)
        cand_valid = np.zeros(self.max_cands, dtype=np.bool_)
        teacher = np.zeros(self.max_cands, dtype=np.float32)
        teacher_valid = np.zeros(self.max_cands, dtype=np.bool_)
        base = np.zeros(self.max_cands, dtype=np.float32)
        base_valid = np.zeros(self.max_cands, dtype=np.bool_)
        for k, text in enumerate(cands):
            toks = [self.char_to_id.get(ch, UNK_ID) for ch in text[: self.max_cand_len]]
            if not toks:
                toks = [UNK_ID]
            cand_ids[k, : len(toks)] = toks
            cand_lens[k] = len(toks)
            cand_valid[k] = True
            if k < len(teacher_scores) and teacher_scores[k] is not None:
                teacher[k] = teacher_scores[k]
                teacher_valid[k] = True
            if k < len(base_scores) and base_scores[k] is not None:
                base[k] = base_scores[k]
                base_valid[k] = True
        return {
            "is_special": is_sp,
            "ids": ids,
            "seg": seg,
            "marked": mk,
            "mask_pos": mask_pos,
            "intent": intent,
            "task": PHASE8_TASK_NAMES[task_id],
            "cand_ids": cand_ids,
            "cand_lens": cand_lens,
            "cand_valid": cand_valid,
            "teacher_scores": teacher,
            "teacher_valid": teacher_valid,
            "base_scores": base,
            "base_valid": base_valid,
        }


def collate_batch(items: list[dict[str, Any]]) -> dict[str, Any]:
    B = len(items)
    max_t = max(len(x["ids"]) for x in items)
    is_sp = torch.zeros((B, max_t), dtype=torch.bool)
    ids = torch.zeros((B, max_t), dtype=torch.long)
    seg = torch.zeros((B, max_t), dtype=torch.long)
    mk = torch.zeros((B, max_t), dtype=torch.bool)
    vlen = torch.zeros(B, dtype=torch.long)
    mpos = torch.zeros(B, dtype=torch.long)
    intent = torch.zeros(B, dtype=torch.long)
    cand_ids = torch.from_numpy(np.stack([x["cand_ids"] for x in items]))
    cand_lens = torch.from_numpy(np.stack([x["cand_lens"] for x in items]))
    cand_valid = torch.from_numpy(np.stack([x["cand_valid"] for x in items]))
    teacher_scores = torch.from_numpy(np.stack([x["teacher_scores"] for x in items]))
    teacher_valid = torch.from_numpy(np.stack([x["teacher_valid"] for x in items]))
    base_scores = torch.from_numpy(np.stack([x["base_scores"] for x in items]))
    base_valid = torch.from_numpy(np.stack([x["base_valid"] for x in items]))
    for i, x in enumerate(items):
        L = len(x["ids"])
        is_sp[i, :L] = torch.tensor(x["is_special"], dtype=torch.bool)
        ids[i, :L] = torch.tensor(x["ids"], dtype=torch.long)
        seg[i, :L] = torch.tensor(x["seg"], dtype=torch.long)
        mk[i, :L] = torch.tensor(x["marked"], dtype=torch.bool)
        vlen[i] = L
        mpos[i] = x["mask_pos"]
        intent[i] = x["intent"]
    return {
        "is_special": is_sp,
        "ids": ids,
        "seg": seg,
        "marked": mk,
        "valid_len": vlen,
        "mask_pos": mpos,
        "intent": intent,
        "cand_ids": cand_ids,
        "cand_lens": cand_lens,
        "cand_valid": cand_valid,
        "teacher_scores": teacher_scores,
        "teacher_valid": teacher_valid,
        "base_scores": base_scores,
        "base_valid": base_valid,
        "tasks": [x["task"] for x in items],
    }


def compute_kd_loss(
    cand_logits: "torch.Tensor",
    teacher_scores: "torch.Tensor",
    teacher_valid: "torch.Tensor",
    cand_valid: "torch.Tensor",
    temperature: float = 2.0,
    wrong_scale: float = 0.3,
    weight: float = 0.5,
    neg_only_weight: float = 0.0,
) -> "torch.Tensor":
    """Listwise distillation split into gold-covered and negative-only groups.

    Missing teacher entries are masked out; they are never treated as 0.0.
    Groups with fewer than two valid teacher candidates contribute no KL.  A
    group whose gold has no teacher score is *negative-only*: it is excluded
    entirely at the default ``neg_only_weight == 0.0`` and only contributes
    when the caller explicitly opts in.
    """
    zero = cand_logits.sum() * 0.0
    if weight == 0.0 or cand_logits.shape[1] < 2:
        return zero
    # 蒸馏 softmax 始终在 FP32 里做:AMP 的 FP16 logits 会让 -inf 掩码与
    # 小温度 softmax 变得不稳定。
    logits = cand_logits.float()
    teacher_values = teacher_scores.float()
    valid = teacher_valid.bool() & cand_valid.bool()
    counts = valid.sum(dim=-1)
    neg_inf = torch.full_like(logits, torch.finfo(logits.dtype).min)
    teacher = torch.where(valid, teacher_values, neg_inf)
    student = torch.where(valid, logits, neg_inf)
    log_p_t = torch.log_softmax(teacher / temperature, dim=-1)
    log_p_s = torch.log_softmax(student / temperature, dim=-1)
    p_t = log_p_t.exp()
    kl = (p_t * (log_p_t - log_p_s)).sum(dim=-1)
    wrong = teacher.argmax(dim=-1) != 0
    scale = torch.where(
        wrong, torch.full_like(kl, float(wrong_scale)), torch.ones_like(kl)
    )
    grouped = counts >= 2
    gold_covered = grouped & valid[:, 0]
    neg_only = grouped & ~valid[:, 0]
    if not bool(gold_covered.any()) and neg_only_weight <= 0.0:
        return zero
    terms = kl * scale
    parts = []
    if bool(gold_covered.any()):
        parts.append(terms[gold_covered].mean())
    if neg_only_weight > 0.0 and bool(neg_only.any()):
        parts.append(terms[neg_only].mean() * neg_only_weight)
    if not parts:
        return zero
    loss = parts[0] if len(parts) == 1 else parts[0] + parts[1]
    return loss * weight * (temperature ** 2)


def kd_group_counts(
    teacher_valid: "torch.Tensor", cand_valid: "torch.Tensor"
) -> tuple[int, int]:
    """Return ``(gold-covered groups, negative-only groups)`` for logging."""
    valid = teacher_valid.bool() & cand_valid.bool()
    grouped = valid.sum(dim=-1) >= 2
    gold_covered = grouped & valid[:, 0]
    neg_only = grouped & ~valid[:, 0]
    return int(gold_covered.sum().item()), int(neg_only.sum().item())


def compute_hard_pair_loss(
    cand_logits: "torch.Tensor",
    cand_valid: "torch.Tensor",
    margin: float = 0.3,
    topk: int = 4,
    weight: float = 0.25,
) -> "torch.Tensor":
    """Hard-negative pairwise ranking over the top-k valid non-gold candidates."""
    zero = cand_logits.sum() * 0.0
    if weight == 0.0 or cand_logits.shape[1] < 2 or topk <= 0:
        return zero
    logits = cand_logits.float()
    valid = cand_valid.bool()
    gold_valid = valid[:, 0]
    neg_valid = valid.clone()
    neg_valid[:, 0] = False
    masked_neg = logits.masked_fill(
        ~neg_valid, torch.finfo(logits.dtype).min
    )
    k = min(topk, logits.shape[1] - 1)
    top_values, top_index = masked_neg.topk(k, dim=-1)
    chosen = torch.gather(neg_valid, 1, top_index)
    # 有效负样本不足 topk 时,topk 会带出哨兵值;先归零再算 softplus,
    # 避免 0 * 极大值在 FP16/AMP 下产生 NaN。
    top_values = torch.where(chosen, top_values, torch.zeros_like(top_values))
    pair_terms = F.softplus(margin - (logits[:, 0:1] - top_values))
    count = chosen.sum(dim=-1)
    per_sample = (pair_terms * chosen).sum(dim=-1) / count.clamp(min=1)
    used = (count > 0) & gold_valid
    if not bool(used.any()):
        return zero
    return per_sample[used].mean() * weight


def _combine_training_losses(
    rank_loss: Any, kd_loss: Any, pair_loss: Any, intent_loss: Any, intent_weight: float
) -> Any:
    """Add the optional intent term only when its weight is positive.

    This avoids the ``0.0 * NaN == NaN`` trap: with the default weight 0.0 the
    intent branch is not part of the graph at all.
    """
    total = rank_loss + kd_loss + pair_loss
    if intent_weight > 0.0:
        total = total + intent_weight * intent_loss
    return total


def _softmax_reference(values: list[float]) -> list[float]:
    top = max(values)
    exps = [math.exp(value - top) for value in values]
    total = sum(exps)
    return [value / total for value in exps]


def _log_softmax_reference(values: list[float]) -> list[float]:
    top = max(values)
    log_total = top + math.log(sum(math.exp(value - top) for value in values))
    return [value - log_total for value in values]


def _kd_loss_reference(
    student_logits: list[float],
    teacher_scores: list[float | None],
    teacher_valid: list[bool],
    temperature: float = 2.0,
    wrong_scale: float = 0.3,
    weight: float = 0.5,
    neg_only_weight: float = 0.0,
) -> float:
    """Pure-Python reference for one sample; used by ``--self-test``."""
    valid = [bool(flag) for flag in teacher_valid]
    indices = [i for i, flag in enumerate(valid) if flag]
    if len(indices) < 2:
        return 0.0
    teacher = [float(teacher_scores[i]) for i in indices]
    student = [float(student_logits[i]) / temperature for i in indices]
    teacher_scaled = [value / temperature for value in teacher]
    p_t = _softmax_reference(teacher_scaled)
    log_p_t = _log_softmax_reference(teacher_scaled)
    log_p_s = _log_softmax_reference(student)
    kl = sum(p * (lt - ls) for p, lt, ls in zip(p_t, log_p_t, log_p_s))
    wrong = max(range(len(teacher)), key=lambda i: teacher[i]) != 0
    scale = wrong_scale if wrong else 1.0
    loss = weight * (temperature ** 2) * kl * scale
    if valid[0]:
        return loss
    return loss * neg_only_weight


def _hard_pair_loss_reference(
    student_logits: list[float],
    cand_valid: list[bool],
    margin: float = 0.3,
    topk: int = 4,
    weight: float = 0.25,
) -> float:
    """Pure-Python reference for one sample; used by ``--self-test``."""
    if not cand_valid or not cand_valid[0]:
        return 0.0
    negatives = [
        (float(student_logits[i]), i)
        for i in range(1, len(student_logits))
        if cand_valid[i]
    ]
    if not negatives:
        return 0.0
    negatives.sort(key=lambda item: item[0], reverse=True)
    chosen = negatives[: max(0, topk)]
    if not chosen:
        return 0.0
    terms = [
        _softplus(margin - (float(student_logits[0]) - value))
        for value, _ in chosen
    ]
    return weight * sum(terms) / len(terms)


def quantize_i8_per_row(tensor: "np.ndarray") -> tuple["np.ndarray", "np.ndarray"]:
    """Symmetric per-row int8 quantization matching crates/rerank/src/lm/weights.rs."""
    assert tensor.ndim == 2
    t = tensor.astype(np.float32)
    max_abs = np.max(np.abs(t), axis=1)
    scales = np.where(max_abs > 0.0, max_abs / 127.0, 1.0).astype(np.float32)
    q = np.clip(np.rint(t / scales[:, None]), -127, 127).astype(np.int8)
    return q, scales


class _PureArray:
    """Minimal shape + flat floats so ``--self-test`` runs without NumPy."""

    def __init__(self, shape: Iterable[int], values: Iterable[float]):
        self.shape = tuple(shape)
        self._values = [float(value) for value in values]

    def __len__(self) -> int:
        return len(self._values)

    def __iter__(self):
        return iter(self._values)


def _array_shape(array: Any) -> tuple[int, ...]:
    return tuple(int(dim) for dim in array.shape)


def _array_count(array: Any) -> int:
    shape = _array_shape(array)
    count = 1
    for dim in shape:
        count *= dim
    return count


def _array_data_len(array: Any) -> int:
    if np is not None and isinstance(array, np.ndarray):
        return int(array.size)
    return len(array)


def _array_tobytes(array: Any, dtype: str) -> bytes:
    if np is not None and isinstance(array, np.ndarray):
        return np.ascontiguousarray(array, dtype=dtype).tobytes()
    values = list(array)
    if dtype == "<f4":
        return struct.pack(f"<{len(values)}f", *[float(value) for value in values])
    if dtype == "i1":
        return struct.pack(f"<{len(values)}b", *[int(value) for value in values])
    raise ValueError(f"unsupported dtype {dtype}")


def _quantize_rows(array: Any) -> tuple[bytes, bytes, int, int]:
    """Return ``(int8 bytes, f32 scale bytes, rows, columns)`` for a 2-D matrix."""
    shape = _array_shape(array)
    if len(shape) != 2:
        raise ValueError(f"matrix must be 2-D, got shape {shape}")
    rows, columns = shape
    if np is not None and isinstance(array, np.ndarray):
        q, scales = quantize_i8_per_row(array)
        return q.reshape(-1).tobytes(), scales.astype("<f4").tobytes(), rows, columns
    values = list(array)
    if len(values) != rows * columns:
        raise ValueError("matrix data length does not match shape")
    quantized = [0] * len(values)
    scales = [1.0] * rows
    for row in range(rows):
        start = row * columns
        row_values = values[start : start + columns]
        max_abs = max((abs(value) for value in row_values), default=0.0)
        scale = max_abs / 127.0 if max_abs > 0.0 else 1.0
        scales[row] = scale
        for offset, value in enumerate(row_values):
            quantized[start + offset] = max(-127, min(127, int(round(value / scale))))
    return (
        struct.pack(f"<{len(quantized)}b", *quantized),
        struct.pack(f"<{len(scales)}f", *scales),
        rows,
        columns,
    )


def matrix_names_for(state: dict[str, Any]) -> set[str]:
    names = {
        "token.weight",
        "intent_head.weight",
        "cloze_proj.weight",
        "left_proj.weight",
        "right_proj.weight",
        "cand_fc1.weight",
    }
    for name in (
        "cand_bi_proj.weight",
        "ctx_k_proj.weight",
        "ctx_v_proj.weight",
        "cand_q_proj.weight",
        "cand_conv_prev.weight",
        "cand_conv_self.weight",
        "cand_conv_next.weight",
    ):
        if name in state:
            names.add(name)
    for name in state:
        if name.endswith(".weight") and (
            ".qkv." in name or ".proj." in name or ".fc." in name or ".out." in name
        ):
            names.add(name)
    return names


def write_safetensors_from_state(
    state: dict[str, Any],
    cfg: dict[str, int],
    vocab: list[str],
    out_path: Path,
    format_tag: str,
    quantize_i8: bool = True,
) -> int:
    """Write exact Rust-compatible Safetensors from a name -> array mapping."""
    matrix_names = matrix_names_for(state)
    header: dict[str, Any] = {
        "__metadata__": {
            "format": format_tag,
            "config": json.dumps(cfg, separators=(",", ":")),
            "vocab": json.dumps(vocab, ensure_ascii=False, separators=(",", ":")),
            "license": "GPL-3.0-or-later",
            "attribution": "Trained on licensed Chinese text corpus (zero personal memory)",
        }
    }
    chunks: list[bytes] = []
    offset = 0

    def add_tensor(name: str, raw: bytes, dtype_tag: str, shape: tuple[int, ...]) -> None:
        nonlocal offset
        header[name] = {
            "dtype": dtype_tag,
            "shape": list(shape),
            "data_offsets": [offset, offset + len(raw)],
        }
        chunks.append(raw)
        offset += len(raw)

    for name in sorted(state.keys()):
        array = state[name]
        shape = _array_shape(array)
        if _array_count(array) != _array_data_len(array):
            raise ValueError(
                f"{name}: shape {shape} does not match data length {_array_data_len(array)}"
            )
        if quantize_i8 and name in matrix_names:
            raw, raw_scale, rows, columns = _quantize_rows(array)
            add_tensor(name, raw, "I8", (rows, columns))
            add_tensor(f"{name}.scale", raw_scale, "F32", (rows,))
        else:
            add_tensor(name, _array_tobytes(array, "<f4"), "F32", shape)

    header_bytes = json.dumps(header, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    with open(out_path, "wb") as f:
        f.write(struct.pack("<Q", len(header_bytes)))
        f.write(header_bytes)
        for chunk in chunks:
            f.write(chunk)
    return out_path.stat().st_size


def load_safetensors_state(
    path: Path,
) -> tuple[dict[str, tuple[tuple[int, ...], list[float]]], dict[str, int], list[str], str]:
    """Read a Safetensors asset and dequantize I8 matrices back to FP32.

    Returns ``(state, cfg, vocab, format_tag)``.  Missing scales or unsupported
    dtypes fail loudly instead of silently producing a zero-initialized model.
    """
    header, data = _read_safetensors(path)
    metadata = header.pop("__metadata__", {})
    state: dict[str, tuple[tuple[int, ...], list[float]]] = {}
    for name, entry in header.items():
        if name.endswith(".scale"):
            continue
        dtype = entry["dtype"]
        shape = tuple(int(dim) for dim in entry["shape"])
        start, end = entry["data_offsets"]
        raw = data[start:end]
        count = 1
        for dim in shape:
            count *= dim
        if dtype == "F32":
            values = list(struct.unpack(f"<{count}f", raw))
        elif dtype == "I8":
            if len(shape) != 2:
                raise ValueError(f"{name}: I8 tensor is not 2-D")
            scale_entry = header.get(f"{name}.scale")
            if scale_entry is None:
                raise ValueError(f"{name}: missing I8 scale")
            s_start, s_end = scale_entry["data_offsets"]
            rows, columns = shape
            scales = struct.unpack(f"<{rows}f", data[s_start:s_end])
            quantized = struct.unpack(f"<{rows * columns}b", raw)
            values = [
                quantized[row * columns + column] * scales[row]
                for row in range(rows)
                for column in range(columns)
            ]
        else:
            raise ValueError(f"{name}: unsupported dtype {dtype}")
        state[name] = (shape, [float(value) for value in values])
    cfg = json.loads(metadata["config"])
    vocab = json.loads(metadata["vocab"])
    format_tag = str(metadata.get("format", ""))
    return state, cfg, vocab, format_tag


def init_model_from_safetensors(
    model: "BidirectionalTransformerNet", path: Path
) -> dict[str, Any]:
    """Initialize an FP32 training model from a deployed quantized asset.

    v3 accepts a v2 asset as a warm start: every tensor with a matching shape
    is copied, ``pos.weight`` / ``cand_pos.weight`` copy their common prefix,
    and ``cand_fc1.weight`` copies the first ``5 * n_embd`` columns.  The new
    cross-encoder tensors keep their small random initialisation.
    """
    require_training_deps()
    state, cfg, vocab, format_tag = load_safetensors_state(path)
    source_arch = {
        FORMAT_V1: "v1",
        FORMAT_V2: "v2",
        FORMAT_V3: "v3",
    }.get(format_tag)
    if source_arch is None:
        raise ValueError(f"--init-from-safetensors unknown format {format_tag!r}")
    hot_start = source_arch == "v2" and model.is_v3
    if source_arch != model.format_version and not hot_start:
        raise ValueError(
            f"--init-from-safetensors {source_arch} asset cannot initialize a "
            f"{model.format_version} model"
        )
    if len(vocab) != int(model.cfg["vocab"]):
        raise ValueError(
            f"--init-from-safetensors vocab {len(vocab)} != model {model.cfg['vocab']}"
        )
    for key, value in cfg.items():
        if key in model.cfg and int(value) != int(model.cfg[key]):
            if hot_start and key in ("max_context_len", "max_cand_len", "n_layer"):
                continue
            raise ValueError(
                f"--init-from-safetensors config {key}={value} != model {model.cfg[key]}"
            )
    tensors = {}
    for name, (shape, values) in state.items():
        array = np.asarray(values, dtype=np.float32).reshape(shape)
        tensors[name] = torch.from_numpy(array)

    target = model.state_dict()
    copied: list[str] = []
    partial: list[str] = []
    skipped: list[str] = []
    with torch.no_grad():
        for name, tensor in tensors.items():
            if name == "cand_fc1.weight" and hot_start:
                columns = min(tensor.shape[1], target[name].shape[1])
                target[name][:, :columns].copy_(tensor[:, :columns])
                partial.append(name)
                continue
            if name in ("pos.weight", "cand_pos.weight") and hot_start:
                rows = min(tensor.shape[0], target[name].shape[0])
                target[name][:rows].copy_(tensor[:rows])
                if rows == target[name].shape[0] and rows == tensor.shape[0]:
                    copied.append(name)
                else:
                    partial.append(name)
                continue
            if name in target and target[name].shape == tensor.shape:
                target[name].copy_(tensor)
                copied.append(name)
            else:
                skipped.append(name)
        if not hot_start:
            model.load_state_dict(tensors, strict=True)

    report = {
        "path": str(path),
        "format": format_tag,
        "tensors": len(tensors),
        "vocab": len(vocab),
        "hot_start": hot_start,
        "matched": len(copied),
        "partial": partial,
        "skipped": sorted(skipped),
    }
    if hot_start:
        print(
            "v2 -> v3 hot start: "
            f"matched={len(copied)} partial={partial} skipped={sorted(skipped)}"
        )
    return report


def _state_values(state: dict[str, Any], name: str) -> list[float]:
    entry = state[name]
    if isinstance(entry, tuple) and len(entry) == 2 and isinstance(entry[0], tuple):
        return entry[1]
    return [float(value) for value in entry]


def _state_shape(state: dict[str, Any], name: str) -> tuple[int, ...]:
    entry = state[name]
    if isinstance(entry, tuple) and len(entry) == 2 and isinstance(entry[0], tuple):
        return entry[0]
    return _array_shape(entry)


def _linear_vector(
    x: list[float], weight: list[float], bias: list[float], out_dim: int, in_dim: int
) -> list[float]:
    out: list[float] = []
    for row in range(out_dim):
        base = row * in_dim
        total = bias[row] if bias is not None else 0.0
        for column in range(in_dim):
            total += x[column] * weight[base + column]
        out.append(total)
    return out


def _layer_norm(
    x: list[float], weight: list[float], bias: list[float], eps: float = 1e-5
) -> list[float]:
    mean = sum(x) / len(x)
    variance = sum((value - mean) ** 2 for value in x) / len(x)
    inv = 1.0 / math.sqrt(variance + eps)
    return [
        (value - mean) * inv * weight[i] + bias[i] for i, value in enumerate(x)
    ]


def _gelu_tanh_value(x: float) -> float:
    return 0.5 * x * (1.0 + math.tanh(math.sqrt(2.0 / math.pi) * (x + 0.044715 * x * x * x)))


def _pure_forward_logits(
    state: dict[str, Any],
    cfg: dict[str, int],
    is_special: list[bool],
    ids: list[int],
    seg: list[int],
    marked: list[bool],
    mask_pos: int,
    intent: int,
    cand_ids: list[list[int]],
    cand_lens: list[int],
) -> list[float]:
    """Small pure-Python forward used to verify dequantized safetensors."""
    width = int(cfg["n_embd"])
    n_head = int(cfg["n_head"])
    d_ff = int(cfg["d_ff"])
    head_dim = width // n_head
    inv_sqrt = 1.0 / math.sqrt(width)
    inv_head = 1.0 / math.sqrt(head_dim)
    length = len(ids)

    token = _state_values(state, "token.weight")
    special = _state_values(state, "special.weight")
    segment = _state_values(state, "segment.weight")
    intent_embedding = _state_values(state, "intent.weight")
    position = _state_values(state, "pos.weight")

    x: list[list[float]] = []
    for at in range(length):
        if is_special[at]:
            row = special[ids[at] * width : (ids[at] + 1) * width]
        else:
            row = token[ids[at] * width : (ids[at] + 1) * width]
        pos = position[at * width : (at + 1) * width]
        seg_vec = segment[seg[at] * width : (seg[at] + 1) * width]
        intent_vec = intent_embedding[intent * width : (intent + 1) * width]
        x.append(
            [
                row[d]
                + pos[d]
                + seg_vec[d]
                + (intent_vec[d] if marked[at] else 0.0)
                for d in range(width)
            ]
        )

    for layer in range(int(cfg["n_layer"])):
        prefix = f"blocks.{layer}."
        ln1w = _state_values(state, prefix + "ln1.weight")
        ln1b = _state_values(state, prefix + "ln1.bias")
        qkvw = _state_values(state, prefix + "qkv.weight")
        qkvb = _state_values(state, prefix + "qkv.bias")
        projw = _state_values(state, prefix + "proj.weight")
        projb = _state_values(state, prefix + "proj.bias")
        ln2w = _state_values(state, prefix + "ln2.weight")
        ln2b = _state_values(state, prefix + "ln2.bias")
        fcw = _state_values(state, prefix + "fc.weight")
        fcb = _state_values(state, prefix + "fc.bias")
        outw = _state_values(state, prefix + "out.weight")
        outb = _state_values(state, prefix + "out.bias")

        normalized = [_layer_norm(row, ln1w, ln1b) for row in x]
        qkv = [
            _linear_vector(row, qkvw, qkvb, 3 * width, width) for row in normalized
        ]
        attended: list[list[float]] = []
        for query in range(length):
            merged = [0.0] * width
            for head in range(n_head):
                start = head * head_dim
                scores = []
                for key in range(length):
                    dot = sum(
                        qkv[query][start + d] * qkv[key][width + start + d]
                        for d in range(head_dim)
                    )
                    scores.append(dot * inv_head)
                probs = _softmax_reference(scores)
                for d in range(head_dim):
                    merged[start + d] = sum(
                        probs[key] * qkv[key][2 * width + start + d]
                        for key in range(length)
                    )
            attended.append(merged)
        projected = [
            _linear_vector(row, projw, projb, width, width) for row in attended
        ]
        x = [[x[t][d] + projected[t][d] for d in range(width)] for t in range(length)]

        normalized = [_layer_norm(row, ln2w, ln2b) for row in x]
        hidden = [_linear_vector(row, fcw, fcb, d_ff, width) for row in normalized]
        hidden = [[_gelu_tanh_value(value) for value in row] for row in hidden]
        output = [_linear_vector(row, outw, outb, width, d_ff) for row in hidden]
        x = [[x[t][d] + output[t][d] for d in range(width)] for t in range(length)]

    finalw = _state_values(state, "final_ln.weight")
    finalb = _state_values(state, "final_ln.bias")
    final = [_layer_norm(row, finalw, finalb) for row in x]
    h_cls = final[0]
    h_mask = final[mask_pos]
    h_left = final[mask_pos - 1]
    h_right = final[mask_pos + 1]
    h_cloze = _linear_vector(
        h_mask,
        _state_values(state, "cloze_proj.weight"),
        _state_values(state, "cloze_proj.bias"),
        width,
        width,
    )
    h_l = _linear_vector(
        h_left,
        _state_values(state, "left_proj.weight"),
        _state_values(state, "left_proj.bias"),
        width,
        width,
    )
    h_r = _linear_vector(
        h_right,
        _state_values(state, "right_proj.weight"),
        _state_values(state, "right_proj.bias"),
        width,
        width,
    )

    cand_pos_values = _state_values(state, "cand_pos.weight")
    cand_raw: list[list[list[float]]] = []
    for text in cand_ids:
        cand_raw.append(
            [token[token_id * width : (token_id + 1) * width] for token_id in text]
        )

    is_v2 = "cand_bi_proj.weight" in state
    is_v3 = "ctx_k_proj.weight" in state
    d_cross = int(cfg.get("d_cross", 0)) if is_v3 else 0
    if is_v3:
        feature_width = 5 * width + 2 * d_cross + 1
    elif is_v2:
        feature_width = 5 * width
    else:
        feature_width = 4 * width
    biw = _state_values(state, "cand_bi_proj.weight") if is_v2 else []
    bib = _state_values(state, "cand_bi_proj.bias") if is_v2 else []
    fc1w = _state_values(state, "cand_fc1.weight")
    fc1b = _state_values(state, "cand_fc1.bias")
    fc2w = _state_values(state, "cand_fc2.weight")
    fc2b = _state_values(state, "cand_fc2.bias")

    k_ctx: list[list[float]] = []
    v_ctx: list[list[float]] = []
    if is_v3:
        ctx_kw = _state_values(state, "ctx_k_proj.weight")
        ctx_kb = _state_values(state, "ctx_k_proj.bias")
        ctx_vw = _state_values(state, "ctx_v_proj.weight")
        ctx_vb = _state_values(state, "ctx_v_proj.bias")
        cand_qw = _state_values(state, "cand_q_proj.weight")
        cand_qb = _state_values(state, "cand_q_proj.bias")
        conv_prev = _state_values(state, "cand_conv_prev.weight")
        conv_self = _state_values(state, "cand_conv_self.weight")
        conv_next = _state_values(state, "cand_conv_next.weight")
        conv_bias = _state_values(state, "cand_conv.bias")
        cross_ln_w = _state_values(state, "cand_cross_ln.weight")
        cross_ln_b = _state_values(state, "cand_cross_ln.bias")
        cross_pos = _state_values(state, "cand_cross_pos.weight")
        inv_sqrt_cross = 1.0 / math.sqrt(d_cross)
        k_ctx = [_linear_vector(row, ctx_kw, ctx_kb, d_cross, width) for row in final]
        v_ctx = [_linear_vector(row, ctx_vw, ctx_vb, d_cross, width) for row in final]

    logits: list[float] = []
    for raw, cand_len in zip(cand_raw, cand_lens):
        limit = max(1, int(cand_len))
        e_mean = [0.0] * width
        for at in range(limit):
            pos = cand_pos_values[at * width : (at + 1) * width]
            for d in range(width):
                e_mean[d] += raw[at][d] + pos[d]
        e_mean = [value / limit for value in e_mean]
        e_first = raw[0]
        e_last = raw[limit - 1]
        cloze = 0.0
        for at in range(limit):
            cloze += sum(raw[at][d] * h_cloze[d] for d in range(width))
        s_cloze = cloze / limit * inv_sqrt
        s_left = sum(e_first[d] * h_l[d] for d in range(width)) * inv_sqrt
        s_right = sum(e_last[d] * h_r[d] for d in range(width)) * inv_sqrt

        if is_v3:
            features = (
                list(e_mean)
                + [h_cloze[d] * e_mean[d] for d in range(width)]
                + [h_l[d] * e_first[d] for d in range(width)]
                + [h_r[d] * e_last[d] for d in range(width)]
            )
        else:
            features = (
                list(e_mean)
                + [h_mask[d] * e_mean[d] for d in range(width)]
                + [h_left[d] * e_first[d] for d in range(width)]
                + [h_right[d] * e_last[d] for d in range(width)]
            )
        s_bi = 0.0
        e_bi = [0.0] * width
        if is_v2:
            pairs = max(limit - 1, 1)
            if limit >= 2:
                for j in range(limit - 1):
                    projected = _linear_vector(raw[j], biw, bib, width, width)
                    for d in range(width):
                        e_bi[d] += projected[d] * raw[j + 1][d]
                        s_bi += projected[d] * raw[j + 1][d]
                e_bi = [value / pairs for value in e_bi]
                s_bi = s_bi / pairs * inv_sqrt
            features += e_bi

        cross_dot = 0.0
        if is_v3:
            q_rows = [
                _linear_vector(raw[at], cand_qw, cand_qb, d_cross, width)
                for at in range(limit)
            ]
            x_cross = [
                [
                    q_rows[at][d] + cross_pos[at * d_cross + d]
                    for d in range(d_cross)
                ]
                for at in range(limit)
            ]
            padded = [[0.0] * d_cross] + x_cross + [[0.0] * d_cross]
            h_cross: list[list[float]] = []
            for j in range(limit):
                conv = [0.0] * d_cross
                for row in range(d_cross):
                    total = conv_bias[row]
                    base = row * d_cross
                    for column in range(d_cross):
                        total += (
                            padded[j][column] * conv_prev[base + column]
                            + padded[j + 1][column] * conv_self[base + column]
                            + padded[j + 2][column] * conv_next[base + column]
                        )
                    conv[row] = total
                local = [
                    x_cross[j][d] + _gelu_tanh_value(conv[d])
                    for d in range(d_cross)
                ]
                h_cross.append(_layer_norm(local, cross_ln_w, cross_ln_b))

            cross_mul = [0.0] * d_cross
            cross_ctx = [0.0] * d_cross
            dot_sum = 0.0
            for j in range(limit):
                scores = [
                    sum(h_cross[j][d] * k_ctx[s][d] for d in range(d_cross))
                    * inv_sqrt_cross
                    for s in range(length)
                ]
                probs = _softmax_reference(scores)
                context = [
                    sum(probs[s] * v_ctx[s][d] for s in range(length))
                    for d in range(d_cross)
                ]
                for d in range(d_cross):
                    cross_mul[d] += h_cross[j][d] * context[d]
                    cross_ctx[d] += context[d]
                dot_sum += sum(h_cross[j][d] * context[d] for d in range(d_cross))
            cross_mul = [value / limit for value in cross_mul]
            cross_ctx = [value / limit for value in cross_ctx]
            cross_dot = dot_sum / limit * inv_sqrt_cross
            features += cross_mul + cross_ctx + [cross_dot]

        hidden = _linear_vector(features, fc1w, fc1b, width, feature_width)
        hidden = [_gelu_tanh_value(value) for value in hidden]
        mlp = _linear_vector(hidden, fc2w, fc2b, 1, width)[0]
        logits.append(mlp + s_cloze + s_left + s_right + s_bi + cross_dot)
    return logits


def write_safetensors(
    model: "BidirectionalTransformerNet",
    vocab: list[str],
    out_path: Path,
    format_tag: str,
    quantize_i8: bool = True,
) -> int:
    state = {
        key: value.detach().cpu().float().numpy()
        for key, value in model.state_dict().items()
    }
    expected = {
        "v1": FORMAT_V1,
        "v2": FORMAT_V2,
        "v3": FORMAT_V3,
    }[model.format_version]
    if format_tag != expected:
        raise ValueError(f"format {format_tag} does not match model {model.format_version}")
    return write_safetensors_from_state(state, model.cfg, vocab, out_path, format_tag, quantize_i8)


@_torch_no_grad
def evaluate(
    model: "BidirectionalTransformerNet",
    loader: "DataLoader",
    device: "torch.device",
) -> tuple[dict[str, Any], "np.ndarray", "np.ndarray"]:
    model.eval()
    total = 0
    correct = 0
    intent_correct = 0
    teacher_total = 0
    teacher_top1 = 0
    teacher_agreement = 0
    kd_gold_covered_groups = 0
    kd_neg_only_groups = 0
    by_task: dict[str, list[int]] = {}
    all_logits: list[np.ndarray] = []
    all_labels: list[np.ndarray] = []

    for batch in loader:
        cand_logits, intent_logits = model(
            batch["is_special"].to(device),
            batch["ids"].to(device),
            batch["seg"].to(device),
            batch["marked"].to(device),
            batch["valid_len"].to(device),
            batch["mask_pos"].to(device),
            batch["intent"].to(device),
            batch["cand_ids"].to(device),
            batch["cand_lens"].to(device),
        )
        valid = batch["cand_valid"].to(device)
        masked = cand_logits.masked_fill(~valid, -1e9)
        preds = masked.argmax(dim=-1).cpu()
        ipreds = intent_logits.argmax(dim=-1).cpu()
        intent_correct += int((ipreds == batch["intent"]).sum())

        for i, task in enumerate(batch["tasks"]):
            hit = int(preds[i].item() == 0)
            correct += hit
            total += 1
            stat = by_task.setdefault(task, [0, 0])
            stat[0] += hit
            stat[1] += 1

        # 只在学生与 Teacher 都有效的共同候选子集上比较,避免把缺失位
        # 当成负样本或用 0 分伪装 Teacher。
        teacher = batch["teacher_scores"].to(device)
        teacher_valid = batch["teacher_valid"].to(device).bool()
        common = valid & teacher_valid
        counts = common.sum(dim=-1)
        student_common = cand_logits.masked_fill(~common, -1e9).argmax(dim=-1)
        teacher_common = teacher.masked_fill(~common, -1e9).argmax(dim=-1)
        usable = counts >= 2
        teacher_total += int(usable.sum().item())
        teacher_top1 += int(((student_common == 0) & usable).sum().item())
        teacher_agreement += int(
            ((student_common == teacher_common) & usable).sum().item()
        )
        gold_groups, neg_groups = kd_group_counts(teacher_valid, valid)
        kd_gold_covered_groups += gold_groups
        kd_neg_only_groups += neg_groups

        c_np = cand_logits.cpu().numpy()
        v_np = batch["cand_valid"].numpy()
        for i in range(c_np.shape[0]):
            k = int(v_np[i].sum())
            all_logits.append(c_np[i, :k])
            lbl = np.zeros(k, dtype=np.float64)
            lbl[0] = 1.0
            all_labels.append(lbl)

    metrics = {
        "total": total,
        "top1": correct / max(total, 1),
        "intent_acc": intent_correct / max(total, 1),
        "common_valid_candidates": teacher_total,
        "kd_gold_covered_groups": kd_gold_covered_groups,
        "kd_neg_only_groups": kd_neg_only_groups,
        "common_valid_top1": (
            teacher_top1 / teacher_total if teacher_total else None
        ),
        "val_top1_common_valid": (
            teacher_top1 / teacher_total if teacher_total else None
        ),
        "teacher_agreement": (
            teacher_agreement / teacher_total if teacher_total else None
        ),
        "val_teacher_agreement": (
            teacher_agreement / teacher_total if teacher_total else None
        ),
        "by_task": {
            t: {"top1": c / max(n, 1), "correct": c, "total": n}
            for t, (c, n) in sorted(by_task.items())
        },
    }
    if all_logits:
        return metrics, np.concatenate(all_logits), np.concatenate(all_labels)
    return metrics, np.zeros(0, dtype=np.float64), np.zeros(0, dtype=np.float64)


# 双向校准斜率的上/下界。写出时按六位小数格式化,而
# ``crates/ranking/src/calibration.rs`` 只接受 ``a > 0``,所以下界必须能印成
# 正数;上界防止完全可分的验证池把斜率推到没有意义的极端值。
BIDIR_SLOPE_MIN = 1e-3
BIDIR_SLOPE_MAX = 100.0
# 拉向「不缩放」斜率的轻微岭项,强度沿用旧拟合的取值。它是可分子集
# (每个正样本都排在负样本之上)里唯一能盯住 ``a`` 的东西——只算似然时
# 最优解是 ``a -> inf``。
BIDIR_SLOPE_RIDGE = 1e-4
BIDIR_LOGIT_CLAMP = 30.0


def _bidir_weighted_terms(
    logits: Iterable[float], labels: Iterable[float]
) -> list[tuple[float, float, float]]:
    """返回 ``(logit, 目标, 权重)``,并让正负两类各占一半总权重。

    验证池是 1 正 : 15 负,直接按样本平均会把类先验当成信号读进截距;
    这里用标准的 ``class_weight="balanced"`` 口径
    (``n_samples / (n_classes * 类计数)``,再归一化成权重和 1)。
    """
    xs = [min(max(float(value), -BIDIR_LOGIT_CLAMP), BIDIR_LOGIT_CLAMP) for value in logits]
    ys = [1.0 if float(value) > 0.5 else 0.0 for value in labels]
    if len(xs) != len(ys):
        raise ValueError(f"calibration needs one label per logit ({len(xs)} != {len(ys)})")
    n_pos = sum(1 for y in ys if y > 0.5)
    n_neg = len(ys) - n_pos
    w_pos = 0.5 / n_pos if n_pos else 0.0
    w_neg = 0.5 / n_neg if n_neg else 0.0
    return [(x, y, w_pos if y > 0.5 else w_neg) for x, y in zip(xs, ys)]


def _softplus(z: float) -> float:
    """``ln(1 + exp(z))``,在 ``|z|`` 很大时不溢出。"""
    return z + math.log1p(math.exp(-z)) if z > 0.0 else math.log1p(math.exp(z))


def _logistic(z: float) -> float:
    if z >= 0.0:
        return 1.0 / (1.0 + math.exp(-z))
    exp_z = math.exp(z)
    return exp_z / (1.0 + exp_z)


def _bidir_nll(a: float, terms: list[tuple[float, float, float]]) -> float:
    """``sigmoid(a * logit)`` 的类均衡负对数似然。"""
    total = 0.0
    for x, y, weight in terms:
        z = a * x
        total += weight * (_softplus(z) - y * z)
    return total + BIDIR_SLOPE_RIDGE * (a - 1.0) ** 2


def _bidir_nll_gradient(a: float, terms: list[tuple[float, float, float]]) -> float:
    """``_bidir_nll`` 对 ``a`` 的导数;随 ``a`` 单调不减(目标函数是凸的)。"""
    total = 0.0
    for x, y, weight in terms:
        total += weight * x * (_logistic(a * x) - y)
    return total + 2.0 * BIDIR_SLOPE_RIDGE * (a - 1.0)


def _write_bidir_calibration(out_path: Path, a: float) -> None:
    """写出 Rust 可解析的资产;截距永远是精确的 ``0.000000``。"""
    out_path.write_text(
        f"lueying-calibration 1\nbase platt {a:.6f} 0.000000\npoints 0\n", encoding="utf-8"
    )


def fit_bidir_calibrator(
    logits: Iterable[float], labels: Iterable[float], out_path: Path
) -> dict[str, Any]:
    """在 logit 空间拟合零居中温度缩放 ``sigmoid(a * logit)``。

    ``crates/ranking/src/evidence.rs::bidirectional_gain`` 把校准后的 logit 当作
    ``ln(p / (1 - p))`` 读,并把 0 当作「没有方向性增益」,所以截距必须固定为
    精确的 0:``logit 0`` 只能解出 ``p = 0.5``。若在 1 正 : 15 负的验证池上自由
    拟合截距,``b`` 会把类先验 ``ln(1 / 15)`` 当成信号吸收进去,回退/融合路径
    的每个准入候选都被平白扣掉约 2.7 分。这里只拟合斜率,用凸目标上的
    二分法求导数为零的点。
    """
    terms = _bidir_weighted_terms(logits, labels)
    if not terms:
        _write_bidir_calibration(out_path, 1.0)
        return {"kind": "platt", "a": 1.0, "b": 0.0, "nll": 0.0}

    low, high = BIDIR_SLOPE_MIN, BIDIR_SLOPE_MAX
    if _bidir_nll_gradient(low, terms) > 0.0:
        slope = low
    elif _bidir_nll_gradient(high, terms) <= 0.0:
        slope = high
    else:
        # 目标函数在 ``a`` 上是凸的,导数单调不减,所以收缩到浮点分辨率
        # 就得到唯一的极小点,不需要库优化器。
        while True:
            middle = 0.5 * (low + high)
            if middle <= low or middle >= high:
                break
            if _bidir_nll_gradient(middle, terms) > 0.0:
                high = middle
            else:
                low = middle
        slope = 0.5 * (low + high)

    _write_bidir_calibration(out_path, slope)
    return {"kind": "platt", "a": slope, "b": 0.0, "nll": _bidir_nll(slope, terms)}


def discover_data_dir(explicit: str | None) -> Path:
    if explicit:
        return Path(explicit)
    kaggle_input = Path("/kaggle/input")
    if kaggle_input.is_dir():
        for candidate in kaggle_input.rglob("phase8_summary.json"):
            return candidate.parent
    return Path("/tmp/lueying-train/phase8")


def _tiny_v2_state(vocab_size: int, cfg: dict[str, int]) -> tuple[dict[str, Any], list[str]]:
    rng = random.Random(20261213)
    width = cfg["n_embd"]
    d_ff = cfg["d_ff"]

    def array(*shape: int) -> _PureArray:
        count = 1
        for dim in shape:
            count *= dim
        return _PureArray(shape, [rng.uniform(-0.5, 0.5) for _ in range(count)])

    vocab = ["<pad>", "<unk>"] + [
        "你", "好", "我", "天", "气", "吗", "们", "开", "会", "中", "国", "世", "界", "时", "间",
        "电",
    ][: vocab_size - 2]
    if len(vocab) != vocab_size:
        raise ValueError("tiny vocabulary size mismatch")
    state: dict[str, Any] = {
        "token.weight": array(vocab_size, width),
        "special.weight": array(8, width),
        "segment.weight": array(4, width),
        "intent.weight": array(INTENT_CLASSES, width),
        "pos.weight": array(cfg["max_context_len"], width),
        "cand_pos.weight": array(cfg["max_cand_len"], width),
        "final_ln.weight": array(width),
        "final_ln.bias": array(width),
        "intent_head.weight": array(INTENT_CLASSES, width),
        "intent_head.bias": array(INTENT_CLASSES),
        "cloze_proj.weight": array(width, width),
        "cloze_proj.bias": array(width),
        "left_proj.weight": array(width, width),
        "left_proj.bias": array(width),
        "right_proj.weight": array(width, width),
        "right_proj.bias": array(width),
        "cand_bi_proj.weight": array(width, width),
        "cand_bi_proj.bias": array(width),
        "cand_fc1.weight": array(width, 5 * width),
        "cand_fc1.bias": array(width),
        "cand_fc2.weight": array(1, width),
        "cand_fc2.bias": array(1),
    }
    for suffix, shape in [
        ("ln1.weight", (width,)),
        ("ln1.bias", (width,)),
        ("qkv.weight", (3 * width, width)),
        ("qkv.bias", (3 * width,)),
        ("proj.weight", (width, width)),
        ("proj.bias", (width,)),
        ("ln2.weight", (width,)),
        ("ln2.bias", (width,)),
        ("fc.weight", (d_ff, width)),
        ("fc.bias", (d_ff,)),
        ("out.weight", (width, d_ff)),
        ("out.bias", (width,)),
    ]:
        state[f"blocks.0.{suffix}"] = array(*shape)
    return state, vocab


def _tiny_v3_state(vocab_size: int, cfg: dict[str, int]) -> tuple[dict[str, Any], list[str]]:
    """Tiny v3 fixture: the v2 tensors plus the shared cross encoder."""
    state, vocab = _tiny_v2_state(vocab_size, cfg)
    rng = random.Random(20261214)
    width = cfg["n_embd"]
    d_cross = cfg["d_cross"]

    def array(*shape: int) -> _PureArray:
        count = 1
        for dim in shape:
            count *= dim
        return _PureArray(shape, [rng.uniform(-0.5, 0.5) for _ in range(count)])

    state["cand_fc1.weight"] = array(width, 5 * width + 2 * d_cross + 1)
    state.update(
        {
            "ctx_k_proj.weight": array(d_cross, width),
            "ctx_k_proj.bias": array(d_cross),
            "ctx_v_proj.weight": array(d_cross, width),
            "ctx_v_proj.bias": array(d_cross),
            "cand_q_proj.weight": array(d_cross, width),
            "cand_q_proj.bias": array(d_cross),
            "cand_conv_prev.weight": array(d_cross, d_cross),
            "cand_conv_self.weight": array(d_cross, d_cross),
            "cand_conv_next.weight": array(d_cross, d_cross),
            "cand_conv.bias": array(d_cross),
            "cand_cross_ln.weight": array(d_cross),
            "cand_cross_ln.bias": array(d_cross),
            "cand_cross_pos.weight": array(cfg["max_cand_len"], d_cross),
        }
    )
    return state, vocab


def _read_safetensors(path: Path) -> tuple[dict[str, Any], bytes]:
    raw = path.read_bytes()
    if len(raw) < 8:
        raise AssertionError("self-test file is truncated")
    header_len = struct.unpack("<Q", raw[:8])[0]
    header = json.loads(raw[8 : 8 + header_len].decode("utf-8"))
    return header, raw[8 + header_len :]


def _self_test_bidir_calibrator() -> str:
    """1 正 : 15 负的校准池必须落在 ``logit 0`` 这个零增益中点上。"""
    positive_logits = [1.35]
    negative_logits = [
        -1.8,
        -1.2,
        -0.9,
        -0.6,
        -0.35,
        -0.2,
        -0.1,
        0.05,
        0.18,
        0.3,
        0.45,
        0.62,
        0.8,
        1.05,
        1.4,
    ]
    logits = positive_logits + negative_logits
    labels = [1.0] * len(positive_logits) + [0.0] * len(negative_logits)
    with tempfile.TemporaryDirectory(prefix="lueying-cal-selftest-") as directory:
        path = Path(directory) / "rank-bidir-calibration-v1.txt"
        report = fit_bidir_calibrator(logits, labels, path)
        # 类先验不允许泄露到截距:在 1:15 上自由拟合的 ``b`` 会落到
        # ``ln(1 / 15)`` 附近,再把约 2.7 分从每个准入候选上白扣掉。
        assert report["b"] == 0.0, report
        assert report["a"] > 0.0, report
        assert BIDIR_SLOPE_MIN <= report["a"] <= BIDIR_SLOPE_MAX, report
        # 写出格式必须能被 Rust 解析器接受:两参数的 base 行,且 ``a > 0``。
        text = path.read_text(encoding="utf-8")
        assert text.splitlines() == [
            "lueying-calibration 1",
            f"base platt {report['a']:.6f} 0.000000",
            "points 0",
        ], text
        printed = text.splitlines()[1].split()
        assert printed[:2] == ["base", "platt"], printed
        assert float(printed[2]) > 0.0, printed
        assert printed[3] == "0.000000", printed
        # ``logit 0`` -> ``p = 0.5`` -> ``ln(0.5 / 0.5) == 0`` 双向增益。
        assert report["a"] * 0.0 + report["b"] == 0.0, report
        # 斜率是真的拟合出来的,不是占位值:均衡目标的极小点就在这里。
        terms = _bidir_weighted_terms(logits, labels)
        assert len(terms) == len(logits), terms
        assert all(weight > 0.0 for _, _, weight in terms), terms
        assert abs(sum(weight for _, _, weight in terms) - 1.0) <= 1e-12, terms
        best = _bidir_nll(report["a"], terms)
        assert _bidir_nll(0.5 * report["a"], terms) > best, report
        assert _bidir_nll(2.0 * report["a"], terms) > best, report
        # 空输入保持恒等形状的资产,截距仍然是精确的零。
        empty_path = Path(directory) / "empty.txt"
        empty = fit_bidir_calibrator([], [], empty_path)
        assert empty["a"] == 1.0 and empty["b"] == 0.0, empty
        assert empty_path.read_text(encoding="utf-8") == (
            "lueying-calibration 1\nbase platt 1.000000 0.000000\npoints 0\n"
        )
    return f"calibrator centred on logit 0, a={report['a']:.4f}, b=0 on 1:{len(negative_logits)}"


def _self_test_context_states() -> str:
    char_to_id = {"我": 10, "天": 11}

    def encode(left, right, left_state, right_state):
        return encode_context_sample(
            char_to_id, left, right, "wo", 32, left_state, right_state
        )

    _, ids, _, _, mask = encode("我", "天", "unknown", "unknown")
    assert ids[mask - 1] == SPECIAL_UNKNOWN_LEFT, ids
    assert ids[mask + 1] == SPECIAL_UNKNOWN_RIGHT, ids
    _, ids, _, _, mask = encode("我", "天", "empty", "empty")
    assert ids[mask - 1] == SPECIAL_EMPTY_LEFT, ids
    assert ids[mask + 1] == SPECIAL_EMPTY_RIGHT, ids
    _, ids, _, _, mask = encode("我", "天", "text", "text")
    assert ids[mask - 1] == 10 and ids[mask + 1] == 11, ids
    _, ids, _, _, mask = encode("", "", "auto", "auto")
    assert ids[mask - 1] == SPECIAL_EMPTY_LEFT, ids
    assert ids[mask + 1] == SPECIAL_EMPTY_RIGHT, ids
    _, ids, _, _, mask = encode(None, None, "auto", "auto")
    assert ids[mask - 1] == SPECIAL_UNKNOWN_LEFT, ids
    assert ids[mask + 1] == SPECIAL_UNKNOWN_RIGHT, ids
    # 声明 text 但实际为空时回退到 EMPTY,与 Rust 的 `expect(known non-empty
    # always has tokens)` 契约一致。
    _, ids, _, _, mask = encode("", "", "text", "text")
    assert ids[mask - 1] == SPECIAL_EMPTY_LEFT, ids
    assert ids[mask + 1] == SPECIAL_EMPTY_RIGHT, ids
    return "context states unknown/empty/text encode to distinct special rows"


def _numeric_partial(func, values: list[float], index: int, step: float = 1e-5) -> float:
    up = list(values)
    down = list(values)
    up[index] += step
    down[index] -= step
    return (func(up) - func(down)) / (2.0 * step)


def _self_test_kd_loss() -> str:
    student = [1.0, 0.0, -1.0]
    teacher = [2.0, 0.5, None]
    valid = [True, True, False]
    base = _kd_loss_reference(student, teacher, valid)
    # 无效位改成任意有限值/NaN 都不能改变损失。
    for replacement in (999.0, -999.0, float("nan"), float("inf")):
        changed = list(teacher)
        changed[2] = replacement
        assert _kd_loss_reference(student, changed, valid) == base
    # teacher 选错时整组按 kd_wrong_scale 缩放。
    wrong_teacher = [0.0, 2.0, 0.5]
    full = _kd_loss_reference(student, wrong_teacher, [True, True, True], wrong_scale=1.0)
    scaled = _kd_loss_reference(
        student, wrong_teacher, [True, True, True], wrong_scale=0.3
    )
    assert full > 0.0 and abs(scaled - 0.3 * full) <= 1e-12, (full, scaled)
    # 无效候选位上的学生梯度严格为 0;有效位有非零梯度。
    grad = [
        _numeric_partial(
            lambda values: _kd_loss_reference(values, teacher, valid), student, i
        )
        for i in range(3)
    ]
    assert abs(grad[2]) <= 1e-9, grad
    assert abs(grad[0]) > 1e-6 and abs(grad[1]) > 1e-6, grad

    # 无 gold 老师分的 negative-only 组默认完全不混入 KD。
    neg_student = [1.0, 0.0, -1.0]
    neg_teacher = [None, 1.0, 0.5]
    neg_valid = [False, True, True]
    assert (
        _kd_loss_reference(
            neg_student, neg_teacher, neg_valid, neg_only_weight=0.0
        )
        == 0.0
    )
    assert (
        _kd_loss_reference(
            neg_student, neg_teacher, neg_valid, neg_only_weight=0.5
        )
        > 0.0
    )
    # 有 torch 时用真实张量再验一遍分区行为。
    if torch is not None:
        logits = torch.tensor([neg_student], dtype=torch.float32, requires_grad=True)
        scores = torch.tensor([[0.0, 1.0, 0.5]], dtype=torch.float32)
        t_valid = torch.tensor([[False, True, True]])
        c_valid = torch.tensor([[True, True, True]])
        no_neg = compute_kd_loss(
            logits, scores, t_valid, c_valid, neg_only_weight=0.0
        )
        assert float(no_neg.item()) == 0.0, no_neg
        with_neg = compute_kd_loss(
            logits, scores, t_valid, c_valid, neg_only_weight=0.5
        )
        assert float(with_neg.item()) > 0.0, with_neg
        with_neg.backward()
        assert logits.grad is not None and torch.isfinite(logits.grad).all()
    return "KD masks null entries, splits gold/negative-only groups, scales wrong-teacher groups"


def _self_test_teacher_blend() -> str:
    """Blend standardises each teacher per group and preserves null masks."""
    ar_scores = [-50.0, -30.0, None, None]
    minicpm_scores = [-3.0, None, -1.0, None]
    blended = _blend_teacher_scores(ar_scores, minicpm_scores, 0.7, 0.3)
    # ar 有效子集 [-50, -30] 的 z 分为 [-1, 1];MiniCPM 有效子集
    # [-3, -1] 的 z 分也是 [-1, 1]。尺度悬殊不应主导混合。
    assert abs(blended[0] - (-1.0)) <= 1e-12, blended
    assert abs(blended[1] - 1.0) <= 1e-12, blended
    assert abs(blended[2] - 1.0) <= 1e-12, blended
    assert blended[3] is None, blended
    # ar_scores 模式完全保持旧行为;minicpm 模式只读自己的字段。
    ar_only = _teacher_scores_for_group(
        ar_scores, minicpm_scores, 4, "ar_scores", 0.7, 0.3
    )
    assert ar_only == (-50.0, -30.0, None, None), ar_only
    mini_only = _teacher_scores_for_group(
        ar_scores, minicpm_scores, 4, "minicpm_scores", 0.7, 0.3
    )
    assert mini_only == (-3.0, None, -1.0, None), mini_only
    # 常量老师组的 std 被夹到 1e-3,结果为 0 而不是 NaN。
    constant = _blend_teacher_scores([2.0, 2.0], [None, None], 0.7, 0.3)
    assert constant == [0.0, 0.0], constant
    return "teacher blend z-scores each group and keeps missing scores masked"


def _self_test_intent_weight() -> str:
    """Zero intent weight must not multiply a NaN into the total loss."""
    total = _combine_training_losses(1.0, 2.0, 3.0, float("nan"), 0.0)
    assert total == 6.0 and math.isfinite(total), total
    weighted = _combine_training_losses(1.0, 2.0, 3.0, float("nan"), 1.0)
    assert math.isnan(weighted), weighted
    if torch is not None:
        rank = torch.tensor(1.0, requires_grad=True)
        kd = torch.tensor(2.0)
        pair = torch.tensor(3.0)
        intent = torch.tensor(float("nan"))
        loss = _combine_training_losses(rank, kd, pair, intent, 0.0)
        assert torch.isfinite(loss).all(), loss
        loss.backward()
        assert rank.grad is not None and torch.isfinite(rank.grad).all()
    return "intent_weight=0 skips the intent term and backpropagates finite gradients"


def _self_test_hard_pair_loss() -> str:
    student = [3.0, 2.0, 1.5, 0.0, -1.0]
    valid = [True, True, True, True, True]
    loss = _hard_pair_loss_reference(student, valid, margin=0.3, topk=2, weight=0.25)
    expected = 0.25 * (
        _softplus(0.3 - (3.0 - 2.0)) + _softplus(0.3 - (3.0 - 1.5))
    ) / 2.0
    assert abs(loss - expected) <= 1e-12, (loss, expected)
    assert loss > 0.0
    grad = [
        _numeric_partial(
            lambda values: _hard_pair_loss_reference(
                values, valid, margin=0.3, topk=2, weight=0.25
            ),
            student,
            i,
        )
        for i in range(5)
    ]
    assert grad[0] < 0.0 and grad[1] > 0.0 and grad[2] > 0.0, grad
    assert abs(grad[3]) <= 1e-9 and abs(grad[4]) <= 1e-9, grad
    return "hard-pair loss selects top-k valid negatives and has correct gradient"


def _self_test_init_from_safetensors() -> str:
    cfg = {
        "vocab": 18,
        "n_layer": 1,
        "n_head": 2,
        "n_embd": 16,
        "d_ff": 16,
        "max_context_len": 32,
        "max_cand_len": 8,
    }
    state, vocab = _tiny_v2_state(cfg["vocab"], cfg)
    with tempfile.TemporaryDirectory(prefix="lueying-init-selftest-") as directory:
        path = Path(directory) / "tiny-v2.safetensors"
        write_safetensors_from_state(state, cfg, vocab, path, FORMAT_V2, quantize_i8=True)
        loaded, loaded_cfg, loaded_vocab, format_tag = load_safetensors_state(path)
        assert loaded_cfg == cfg and loaded_vocab == vocab and format_tag == FORMAT_V2
        for name, (shape, values) in loaded.items():
            original = _state_values(state, name)
            assert tuple(shape) == _state_shape(state, name)
            assert len(values) == len(original)
            largest = max(
                (abs(float(a) - float(b)) for a, b in zip(original, values)),
                default=0.0,
            )
            assert largest <= 0.02, f"{name}: dequant error {largest}"

        char_to_id = {tok: i for i, tok in enumerate(vocab) if len(tok) == 1}
        is_sp, ids, seg, marked, mask_pos = encode_context_sample(
            char_to_id, "我们", "天气", "women", cfg["max_context_len"], "text", "text"
        )
        candidates = [
            [char_to_id["我"], char_to_id["们"]],
            [char_to_id["我"]],
            [char_to_id["天"]],
        ]
        original_logits = _pure_forward_logits(
            state, cfg, is_sp, ids, seg, marked, mask_pos, 0, candidates, [2, 1, 1]
        )
        loaded_logits = _pure_forward_logits(
            loaded, cfg, is_sp, ids, seg, marked, mask_pos, 0, candidates, [2, 1, 1]
        )
        assert all(math.isfinite(value) for value in loaded_logits), loaded_logits
        for original, restored in zip(original_logits, loaded_logits):
            assert math.isfinite(restored), restored
            assert abs(original - restored) <= 0.1, (original, restored)
    return "init-from-safetensors dequantizes v2 asset and matches forward logits"


def _v3_tiny_config() -> dict[str, int]:
    return {
        "vocab": 18,
        "n_layer": 1,
        "n_head": 2,
        "n_embd": 16,
        "d_ff": 16,
        "max_context_len": 128,
        "max_cand_len": 8,
        "left_window": 64,
        "right_window": 24,
        "input_window": 32,
        "d_cross": 16,
    }


def _v3_case(
    state: dict[str, Any],
    cfg: dict[str, int],
    char_to_id: dict[str, int],
    left: str | None,
    right: str | None,
    input_raw: str,
    intent: int,
    candidates: list[str],
) -> dict[str, Any]:
    left_state = "unknown" if left is None else ("empty" if left == "" else "text")
    right_state = "unknown" if right is None else ("empty" if right == "" else "text")
    is_sp, ids, seg, marked, mask_pos = encode_context_sample(
        char_to_id,
        left,
        right,
        input_raw,
        cfg["max_context_len"],
        left_state,
        right_state,
        left_window=cfg["left_window"],
        right_window=cfg["right_window"],
        input_window=cfg["input_window"],
    )
    cand_ids: list[list[int]] = []
    cand_lens: list[int] = []
    for text in candidates:
        row = [char_to_id.get(ch, UNK_ID) for ch in text[: cfg["max_cand_len"]]]
        if not row:
            row = [UNK_ID]
        cand_ids.append(row)
        cand_lens.append(len(row))
    expected = _pure_forward_logits(
        state, cfg, is_sp, ids, seg, marked, mask_pos, intent, cand_ids, cand_lens
    )
    return {
        "left": left,
        "right": right,
        "input_raw": input_raw,
        "intent": intent,
        "candidates": candidates,
        "expected": expected,
        "is_special": is_sp,
        "ids": ids,
        "seg": seg,
        "marked": marked,
        "mask_pos": mask_pos,
        "cand_ids": cand_ids,
        "cand_lens": cand_lens,
    }


def _v3_cases(
    state: dict[str, Any], cfg: dict[str, int], vocab: list[str]
) -> list[dict[str, Any]]:
    char_to_id = {tok: i for i, tok in enumerate(vocab) if len(tok) == 1}
    long_left = "我们" * (cfg["left_window"] // 2)
    return [
        _v3_case(
            state, cfg, char_to_id, "我们", "天气", "women", 1,
            ["我们", "们我", "你", "我们天气"],
        ),
        _v3_case(
            state, cfg, char_to_id, long_left, None, "", 0,
            ["我", "你好", "好你", "我们"],
        ),
        _v3_case(
            state, cfg, char_to_id, "你", "", "hao", 0,
            ["好", "你好", "好吗", "你"],
        ),
        _v3_case(
            state, cfg, char_to_id, None, "吗你", "ni", 1,
            ["你好", "好你", "你"],
        ),
        _v3_case(
            state, cfg, char_to_id, "我们开会", "天气好吗", "", 2,
            ["开会", "会开", "我们", "天气"],
        ),
    ]


def export_v3_parity(directory: Path) -> int:
    """Write the tiny v3 fixtures consumed by the Rust parity test."""
    directory.mkdir(parents=True, exist_ok=True)
    cfg = _v3_tiny_config()
    state, vocab = _tiny_v3_state(cfg["vocab"], cfg)
    f32_path = directory / "tiny-v3.safetensors"
    i8_path = directory / "tiny-v3-i8.safetensors"
    write_safetensors_from_state(state, cfg, vocab, f32_path, FORMAT_V3, quantize_i8=False)
    write_safetensors_from_state(state, cfg, vocab, i8_path, FORMAT_V3, quantize_i8=True)
    cases = _v3_cases(state, cfg, vocab)
    cases_path = directory / "tiny-v3-cases.json"
    cases_path.write_text(
        json.dumps(
            {"format": FORMAT_V3, "config": cfg, "cases": cases},
            ensure_ascii=False,
            indent=2,
        ),
        encoding="utf-8",
    )
    print(
        f"exported v3 parity fixture: {f32_path} ({f32_path.stat().st_size} bytes), "
        f"{i8_path} ({i8_path.stat().st_size} bytes), {len(cases)} cases -> {cases_path}"
    )
    return 0


def _torch_batch_from_case(
    case: dict[str, Any], device: "torch.device"
) -> dict[str, "torch.Tensor"]:
    cand_ids = case["cand_ids"]
    cand_lens = case["cand_lens"]
    width = max(cand_lens)
    padded = [row + [0] * (width - len(row)) for row in cand_ids]
    return {
        "is_special": torch.tensor([case["is_special"]], dtype=torch.bool, device=device),
        "ids": torch.tensor([case["ids"]], dtype=torch.long, device=device),
        "seg": torch.tensor([case["seg"]], dtype=torch.long, device=device),
        "marked": torch.tensor([case["marked"]], dtype=torch.bool, device=device),
        "valid_len": torch.tensor([len(case["ids"])], dtype=torch.long, device=device),
        "mask_pos": torch.tensor([case["mask_pos"]], dtype=torch.long, device=device),
        "intent": torch.tensor([case["intent"]], dtype=torch.long, device=device),
        "cand_ids": torch.tensor([padded], dtype=torch.long, device=device),
        "cand_lens": torch.tensor([cand_lens], dtype=torch.long, device=device),
    }


def _self_test_v3_export() -> str:
    """v3 F32/I8 export, PyTorch/pure-forward agreement, and v2 -> v3 init."""
    cfg = _v3_tiny_config()
    state, vocab = _tiny_v3_state(cfg["vocab"], cfg)
    with tempfile.TemporaryDirectory(prefix="lueying-v3-selftest-") as directory:
        root = Path(directory)
        f32_path = root / "tiny-v3.safetensors"
        i8_path = root / "tiny-v3-i8.safetensors"
        write_safetensors_from_state(
            state, cfg, vocab, f32_path, FORMAT_V3, quantize_i8=False
        )
        write_safetensors_from_state(
            state, cfg, vocab, i8_path, FORMAT_V3, quantize_i8=True
        )
        loaded, loaded_cfg, loaded_vocab, format_tag = load_safetensors_state(f32_path)
        assert format_tag == FORMAT_V3, format_tag
        assert loaded_cfg == cfg, loaded_cfg
        assert loaded_vocab == vocab
        cases = _v3_cases(state, cfg, vocab)
        for case in cases:
            restored = _pure_forward_logits(
                loaded,
                cfg,
                case["is_special"],
                case["ids"],
                case["seg"],
                case["marked"],
                case["mask_pos"],
                case["intent"],
                case["cand_ids"],
                case["cand_lens"],
            )
            for original, value in zip(case["expected"], restored):
                assert math.isfinite(value)
                assert abs(original - value) <= 1e-5, (original, value)

        loaded_i8, _, _, format_tag_i8 = load_safetensors_state(i8_path)
        assert format_tag_i8 == FORMAT_V3
        for case in cases:
            restored = _pure_forward_logits(
                loaded_i8,
                cfg,
                case["is_special"],
                case["ids"],
                case["seg"],
                case["marked"],
                case["mask_pos"],
                case["intent"],
                case["cand_ids"],
                case["cand_lens"],
            )
            for original, value in zip(case["expected"], restored):
                assert math.isfinite(value)
                assert abs(original - value) <= 0.2, (original, value)

        if torch is not None:
            device = torch.device("cpu")
            net = BidirectionalTransformerNet(
                vocab=len(vocab),
                n_layer=cfg["n_layer"],
                n_head=cfg["n_head"],
                n_embd=cfg["n_embd"],
                d_ff=cfg["d_ff"],
                max_context_len=cfg["max_context_len"],
                max_cand_len=cfg["max_cand_len"],
                format_version="v3",
                dropout=0.0,
                left_window=cfg["left_window"],
                right_window=cfg["right_window"],
                input_window=cfg["input_window"],
                d_cross=cfg["d_cross"],
            ).to(device)
            tensors = {
                name: torch.from_numpy(
                    np.asarray(values, dtype=np.float32).reshape(shape)
                )
                for name, (shape, values) in loaded.items()
            }
            net.load_state_dict(tensors, strict=True)
            net.eval()
            case = cases[0]
            batch = _torch_batch_from_case(case, device)
            with torch.no_grad():
                logits, _ = net(
                    batch["is_special"],
                    batch["ids"],
                    batch["seg"],
                    batch["marked"],
                    batch["valid_len"],
                    batch["mask_pos"],
                    batch["intent"],
                    batch["cand_ids"],
                    batch["cand_lens"],
                )
            difference = max(
                abs(float(a) - float(b))
                for a, b in zip(logits[0].tolist(), case["expected"])
            )
            assert difference <= 1e-4, difference

            # v2 -> v3 hot start: every matching tensor and the first 5*D
            # cand_fc1 columns are copied, new cross layers stay finite.
            v2_cfg = {
                "vocab": cfg["vocab"],
                "n_layer": 1,
                "n_head": 2,
                "n_embd": 16,
                "d_ff": 16,
                "max_context_len": 32,
                "max_cand_len": 8,
            }
            v2_state, v2_vocab = _tiny_v2_state(v2_cfg["vocab"], v2_cfg)
            v2_path = root / "tiny-v2.safetensors"
            write_safetensors_from_state(
                v2_state, v2_cfg, v2_vocab, v2_path, FORMAT_V2, quantize_i8=False
            )
            hot = BidirectionalTransformerNet(
                vocab=len(vocab),
                n_layer=cfg["n_layer"],
                n_head=cfg["n_head"],
                n_embd=cfg["n_embd"],
                d_ff=cfg["d_ff"],
                max_context_len=cfg["max_context_len"],
                max_cand_len=cfg["max_cand_len"],
                format_version="v3",
                dropout=0.0,
                left_window=cfg["left_window"],
                right_window=cfg["right_window"],
                input_window=cfg["input_window"],
                d_cross=cfg["d_cross"],
            )
            report = init_model_from_safetensors(hot, v2_path)
            assert report["hot_start"] is True, report
            assert report["matched"] > 0, report
            assert "cand_fc1.weight" in report["partial"], report
            source = {
                name: torch.from_numpy(
                    np.asarray(values, dtype=np.float32).reshape(shape)
                )
                for name, (shape, values) in load_safetensors_state(v2_path)[0].items()
            }
            hot_state = hot.state_dict()
            assert torch.equal(hot_state["token.weight"], source["token.weight"])
            width = cfg["n_embd"]
            assert torch.equal(
                hot_state["cand_fc1.weight"][:, : 5 * width],
                source["cand_fc1.weight"],
            )
            assert torch.isfinite(hot_state["cand_q_proj.weight"]).all()
            assert torch.equal(
                hot_state["pos.weight"][: source["pos.weight"].shape[0]],
                source["pos.weight"],
            )
    return "v3 F32/I8 export round-trips, PyTorch agrees with the pure forward, v2 hot start copies"


def _self_test_training_forward_backward() -> str:
    """v2 and v3 training forwards/backwards stay finite on padded candidates."""
    if torch is None:
        return "torch unavailable; training forward/backward check skipped"
    device = torch.device("cpu")
    vocab = ["<pad>", "<unk>"] + list("你好我们天气吗开会")
    char_to_id = {tok: i for i, tok in enumerate(vocab) if len(tok) == 1}
    for arch in ("v2", "v3"):
        max_context = 128 if arch == "v3" else 32
        is_sp, ids, seg, marked, mask_pos = encode_context_sample(
            char_to_id, "我们", "天气", "women", max_context, "text", "text"
        )
        candidates = [
            [char_to_id["你"], char_to_id["好"]],
            [char_to_id["好"]],
            [char_to_id["我"], char_to_id["们"], char_to_id["天"]],
            [char_to_id["我"]],
        ]
        width = max(len(row) for row in candidates)
        padded = [row + [0] * (width - len(row)) for row in candidates]
        net = BidirectionalTransformerNet(
            vocab=len(vocab),
            n_layer=1,
            n_head=2,
            n_embd=16,
            d_ff=16,
            max_context_len=max_context,
            max_cand_len=8,
            format_version=arch,
            dropout=0.0,
            d_cross=16 if arch == "v3" else 0,
        )
        logits, intent_logits = net(
            torch.tensor([is_sp], dtype=torch.bool, device=device),
            torch.tensor([ids], dtype=torch.long, device=device),
            torch.tensor([seg], dtype=torch.long, device=device),
            torch.tensor([marked], dtype=torch.bool, device=device),
            torch.tensor([len(ids)], dtype=torch.long, device=device),
            torch.tensor([mask_pos], dtype=torch.long, device=device),
            torch.tensor([1], dtype=torch.long, device=device),
            torch.tensor([padded], dtype=torch.long, device=device),
            torch.tensor([[len(row) for row in candidates]], dtype=torch.long, device=device),
        )
        assert torch.isfinite(logits).all(), arch
        assert torch.isfinite(intent_logits).all(), arch
        (logits.sum() + intent_logits.sum()).backward()
        for name, parameter in net.named_parameters():
            if parameter.grad is not None:
                assert torch.isfinite(parameter.grad).all(), (arch, name)
    return "v2 and v3 forwards/backwards stay finite with padded candidates"


def self_test() -> int:
    """Pure-Python tiny v2 export + structural/I8 round-trip verification."""
    cfg = {
        "vocab": 18,
        "n_layer": 1,
        "n_head": 2,
        "n_embd": 16,
        "d_ff": 16,
        "max_context_len": 32,
        "max_cand_len": 8,
    }
    state, vocab = _tiny_v2_state(cfg["vocab"], cfg)
    with tempfile.TemporaryDirectory(prefix="lueying-v2-selftest-") as directory:
        path = Path(directory) / "tiny-v2.safetensors"
        size = write_safetensors_from_state(state, cfg, vocab, path, FORMAT_V2, quantize_i8=True)
        header, data = _read_safetensors(path)
        metadata = header.pop("__metadata__")
        assert metadata["format"] == FORMAT_V2, metadata["format"]
        assert json.loads(metadata["config"]) == cfg
        assert json.loads(metadata["vocab"]) == vocab
        matrix_names = matrix_names_for(state)
        expected = set(state) | {f"{name}.scale" for name in matrix_names}
        assert set(header) == expected, sorted(set(header) ^ expected)
        for name, array in state.items():
            entry = header[name]
            shape = _array_shape(array)
            assert entry["shape"] == list(shape), f"{name}: shape {entry['shape']} != {list(shape)}"
            start, end = entry["data_offsets"]
            if name in matrix_names:
                rows, columns = shape
                assert entry["dtype"] == "I8", f"{name}: {entry['dtype']}"
                assert end - start == rows * columns, f"{name}: I8 byte length"
                scale_entry = header[f"{name}.scale"]
                assert scale_entry["dtype"] == "F32"
                assert scale_entry["shape"] == [rows]
                scale_start, scale_end = scale_entry["data_offsets"]
                assert scale_end - scale_start == rows * 4
                scales = struct.unpack(f"<{rows}f", data[scale_start:scale_end])
                quantized = struct.unpack(f"<{rows * columns}b", data[start:end])
                values = list(array)
                for row in range(rows):
                    row_values = values[row * columns : (row + 1) * columns]
                    max_abs = max(abs(value) for value in row_values)
                    expected_scale = max_abs / 127.0 if max_abs > 0.0 else 1.0
                    assert math.isfinite(scales[row]) and scales[row] > 0.0
                    assert abs(scales[row] - expected_scale) <= 1e-6, (
                        f"{name}.scale[{row}]"
                    )
                    for column in range(columns):
                        value = row_values[column]
                        reconstructed = quantized[row * columns + column] * scales[row]
                        assert abs(value - reconstructed) <= scales[row] / 2.0 + 1e-6, (
                            f"{name}[{row},{column}] quantization error"
                        )
            else:
                assert entry["dtype"] == "F32", f"{name}: {entry['dtype']}"
                assert end - start == _array_count(array) * 4
                values = struct.unpack(f"<{_array_count(array)}f", data[start:end])
                for original, restored in zip(array, values):
                    assert abs(float(original) - restored) <= 1e-6, f"{name}: F32 round-trip"
        print(
            f"self-test OK: {FORMAT_V2}, {len(state)} tensors, "
            f"{len(matrix_names)} I8 matrices, {size} bytes"
        )
    print(f"self-test OK: {_self_test_bidir_calibrator()}")
    print(f"self-test OK: {_self_test_context_states()}")
    print(f"self-test OK: {_self_test_kd_loss()}")
    print(f"self-test OK: {_self_test_teacher_blend()}")
    print(f"self-test OK: {_self_test_intent_weight()}")
    print(f"self-test OK: {_self_test_hard_pair_loss()}")
    print(f"self-test OK: {_self_test_init_from_safetensors()}")
    print(f"self-test OK: {_self_test_v3_export()}")
    print(f"self-test OK: {_self_test_training_forward_backward()}")
    return 0


def _load_checkpoint(path: Path, device: "torch.device") -> dict[str, Any]:
    return torch.load(path, map_location=device, weights_only=False)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--data-dir", default=None)
    parser.add_argument(
        "--out-dir",
        default="/kaggle/working" if Path("/kaggle/working").is_dir() else ".",
    )
    parser.add_argument("--format", choices=("v1", "v2"), default=None)
    parser.add_argument(
        "--arch",
        choices=("v2", "v3"),
        default=None,
        help="model architecture (default v2; --format v1 still selects v1)",
    )
    parser.add_argument("--d-cross", type=int, default=V3_D_CROSS)
    parser.add_argument("--left-window", type=int, default=None)
    parser.add_argument("--right-window", type=int, default=RIGHT_WINDOW)
    parser.add_argument("--input-window", type=int, default=None)
    parser.add_argument("--epochs", type=int, default=8)
    parser.add_argument("--batch-size", type=int, default=256)
    parser.add_argument("--lr", type=float, default=6e-4)
    parser.add_argument("--n-layer", type=int, default=4)
    parser.add_argument("--n-head", type=int, default=6)
    parser.add_argument("--n-embd", type=int, default=192)
    parser.add_argument("--d-ff", type=int, default=512)
    parser.add_argument("--max-context-len", type=int, default=None)
    parser.add_argument("--max-cand-len", type=int, default=16)
    parser.add_argument("--max-cands", type=int, default=16)
    parser.add_argument("--dropout", type=float, default=0.05)
    parser.add_argument("--label-smoothing", type=float, default=0.01)
    parser.add_argument("--kd-weight", type=float, default=0.5)
    parser.add_argument("--kd-temp", type=float, default=2.0)
    parser.add_argument("--kd-wrong-scale", type=float, default=0.3)
    parser.add_argument("--kd-neg-only-weight", type=float, default=0.0)
    parser.add_argument(
        "--teacher-field",
        choices=("ar_scores", "minicpm_scores", "blend"),
        default="ar_scores",
    )
    parser.add_argument("--minicpm-weight", type=float, default=0.7)
    parser.add_argument("--ar-weight", type=float, default=0.3)
    parser.add_argument("--pair-weight", type=float, default=0.25)
    parser.add_argument("--pair-margin", type=float, default=0.3)
    parser.add_argument("--pair-topk", type=int, default=4)
    parser.add_argument("--intent-weight", type=float, default=0.0)
    parser.add_argument(
        "--init-from-safetensors",
        default=None,
        help=(
            "dequantize an existing v1/v2/v3 safetensors asset into the FP32 "
            "model; v2 -> v3 is a logged hot start"
        ),
    )
    parser.add_argument("--num-workers", type=int, default=2)
    parser.add_argument("--resume", default=None, help="checkpoint path, or 'auto'")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument(
        "--export-v3-parity",
        default=None,
        metavar="DIR",
        help=("write the tiny v3 F32/I8 fixtures and Python reference logits for "
              "the Rust parity test"),
    )
    args = parser.parse_args()

    if args.export_v3_parity:
        return export_v3_parity(Path(args.export_v3_parity))
    if args.self_test:
        return self_test()
    require_training_deps()
    if not (0.0 <= args.dropout < 1.0):
        raise SystemExit("--dropout must be in [0, 1)")
    if not (0.0 <= args.label_smoothing < 1.0):
        raise SystemExit("--label-smoothing must be in [0, 1)")
    for name in ("kd_weight", "pair_weight", "intent_weight", "kd_neg_only_weight"):
        if getattr(args, name) < 0.0:
            raise SystemExit(f"--{name.replace('_', '-')} must be >= 0")
    if args.minicpm_weight < 0.0 or args.ar_weight < 0.0:
        raise SystemExit("--minicpm-weight and --ar-weight must be >= 0")
    if args.teacher_field == "blend" and (
        args.minicpm_weight == 0.0 and args.ar_weight == 0.0
    ):
        raise SystemExit("--minicpm-weight and --ar-weight cannot both be 0")
    if args.kd_temp <= 0.0:
        raise SystemExit("--kd-temp must be > 0")
    if not (0.0 <= args.kd_wrong_scale <= 1.0):
        raise SystemExit("--kd-wrong-scale must be in [0, 1]")
    if args.pair_topk < 1:
        raise SystemExit("--pair-topk must be >= 1")
    if args.pair_margin < 0.0:
        raise SystemExit("--pair-margin must be >= 0")

    if args.arch == "v3" and args.format is not None:
        raise SystemExit("--arch v3 cannot be combined with --format v1/v2")
    if args.arch == "v2" and args.format == "v1":
        raise SystemExit("--arch v2 cannot be combined with --format v1")
    arch = args.arch or args.format or DEFAULT_ARCH
    left_window = (
        args.left_window
        if args.left_window is not None
        else (V3_LEFT_WINDOW if arch == "v3" else LEFT_WINDOW)
    )
    right_window = args.right_window
    input_window = (
        args.input_window
        if args.input_window is not None
        else (V3_INPUT_WINDOW if arch == "v3" else INPUT_WINDOW)
    )
    max_context_len = (
        args.max_context_len
        if args.max_context_len is not None
        else (V3_MAX_CONTEXT_LEN if arch == "v3" else 96)
    )
    d_cross = args.d_cross if arch == "v3" else 0
    if min(left_window, right_window, input_window) < 1:
        raise SystemExit("context windows must be >= 1")
    if arch == "v3":
        if not (D_CROSS_MIN <= d_cross <= D_CROSS_MAX):
            raise SystemExit(f"--d-cross must be in [{D_CROSS_MIN}, {D_CROSS_MAX}]")
        required = left_window + right_window + input_window + 4
        if max_context_len < required:
            raise SystemExit(
                f"--max-context-len {max_context_len} cannot hold windows {required}"
            )
    format_tag = {
        "v1": FORMAT_V1,
        "v2": FORMAT_V2,
        "v3": FORMAT_V3,
    }[arch]
    torch.manual_seed(20261213)
    np.random.seed(20261213)
    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    data_dir = discover_data_dir(args.data_dir)
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    print(
        f"Device={device} format={arch} data_dir={data_dir} out_dir={out_dir} "
        f"windows={left_window}/{right_window}/{input_window} d_cross={d_cross} "
        f"max_context={max_context_len} "
        f"dropout={args.dropout} label_smoothing={args.label_smoothing} "
        f"kd={args.kd_weight}@T{args.kd_temp} kd_neg_only={args.kd_neg_only_weight} "
        f"teacher={args.teacher_field} "
        f"(minicpm={args.minicpm_weight}, ar={args.ar_weight}) "
        f"pair={args.pair_weight}@m{args.pair_margin} intent={args.intent_weight}"
    )

    vocab: list[str] = json.loads((data_dir / "vocab.json").read_text(encoding="utf-8"))
    char_to_id = {tok: i for i, tok in enumerate(vocab) if len(tok) == 1}
    print(f"Loaded vocab: {len(vocab)} tokens ({len(char_to_id)} single-char entries)")

    train_ds = EditDataset(
        data_dir / "phase8_train.jsonl.gz",
        char_to_id,
        max_context_len=max_context_len,
        max_cand_len=args.max_cand_len,
        max_cands=args.max_cands,
        teacher_field=args.teacher_field,
        minicpm_weight=args.minicpm_weight,
        ar_weight=args.ar_weight,
        left_window=left_window,
        right_window=right_window,
        input_window=input_window,
    )
    val_ds = EditDataset(
        data_dir / "phase8_val.jsonl.gz",
        char_to_id,
        max_context_len=max_context_len,
        max_cand_len=args.max_cand_len,
        max_cands=args.max_cands,
        teacher_field=args.teacher_field,
        minicpm_weight=args.minicpm_weight,
        ar_weight=args.ar_weight,
        left_window=left_window,
        right_window=right_window,
        input_window=input_window,
    )
    print(f"Samples: train={len(train_ds)} val={len(val_ds)}")

    train_loader = DataLoader(
        train_ds,
        batch_size=args.batch_size,
        shuffle=True,
        num_workers=args.num_workers,
        pin_memory=device.type == "cuda",
        collate_fn=collate_batch,
    )
    val_loader = DataLoader(
        val_ds,
        batch_size=args.batch_size,
        shuffle=False,
        num_workers=args.num_workers,
        pin_memory=device.type == "cuda",
        collate_fn=collate_batch,
    )

    model = BidirectionalTransformerNet(
        vocab=len(vocab),
        n_layer=args.n_layer,
        n_head=args.n_head,
        n_embd=args.n_embd,
        d_ff=args.d_ff,
        max_context_len=max_context_len,
        max_cand_len=args.max_cand_len,
        format_version=arch,
        dropout=args.dropout,
        left_window=left_window,
        right_window=right_window,
        input_window=input_window,
        d_cross=d_cross,
    ).to(device)
    init_report: dict[str, Any] | None = None
    if args.init_from_safetensors:
        init_report = init_model_from_safetensors(
            model, Path(args.init_from_safetensors)
        )
        model.to(device)
        print(f"Initialized from {init_report}")
    n_params = sum(p.numel() for p in model.parameters())
    print(f"Model params: {n_params:,} (format={format_tag})")

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=0.01)
    total_steps = args.epochs * len(train_loader)
    warmup_steps = max(total_steps // 20, 1)

    def lr_lambda(step: int) -> float:
        if step < warmup_steps:
            return float(step + 1) / warmup_steps
        progress = (step - warmup_steps) / max(total_steps - warmup_steps, 1)
        return 0.05 + 0.95 * 0.5 * (1.0 + math.cos(math.pi * progress))

    scheduler = torch.optim.lr_scheduler.LambdaLR(optimizer, lr_lambda)
    scaler = torch.amp.GradScaler("cuda", enabled=device.type == "cuda")

    start_epoch = 1
    best_top1 = -1.0
    best_state: dict[str, torch.Tensor] | None = None
    best_metrics: dict[str, Any] | None = None
    history: list[dict[str, Any]] = []
    if args.resume:
        resume_path = (
            out_dir / "phase8_train_checkpoint.pt"
            if args.resume == "auto"
            else Path(args.resume)
        )
        checkpoint = _load_checkpoint(resume_path, device)
        model.load_state_dict(checkpoint["model"])
        optimizer.load_state_dict(checkpoint["optimizer"])
        if "scheduler" in checkpoint:
            scheduler.load_state_dict(checkpoint["scheduler"])
        if "scaler" in checkpoint:
            scaler.load_state_dict(checkpoint["scaler"])
        start_epoch = int(checkpoint.get("epoch", 0)) + 1
        best_top1 = float(checkpoint.get("best_top1", -1.0))
        best_state = checkpoint.get("best_state")
        best_metrics = checkpoint.get("best_metrics")
        history = list(checkpoint.get("history", []))
        print(f"Resumed {resume_path} at epoch {start_epoch}, best_top1={best_top1:.4f}")

    t0 = time.time()
    last_epoch_losses: dict[str, float] = {}
    for epoch in range(start_epoch, args.epochs + 1):
        model.train()
        loss_sum = 0.0
        rank_sum = 0.0
        kd_sum = 0.0
        pair_sum = 0.0
        intent_sum = 0.0
        kd_gold_covered_groups = 0
        kd_neg_only_groups = 0
        steps = 0
        for batch in train_loader:
            optimizer.zero_grad(set_to_none=True)
            with torch.amp.autocast("cuda", enabled=device.type == "cuda"):
                cand_logits, intent_logits = model(
                    batch["is_special"].to(device, non_blocking=True),
                    batch["ids"].to(device, non_blocking=True),
                    batch["seg"].to(device, non_blocking=True),
                    batch["marked"].to(device, non_blocking=True),
                    batch["valid_len"].to(device, non_blocking=True),
                    batch["mask_pos"].to(device, non_blocking=True),
                    batch["intent"].to(device, non_blocking=True),
                    batch["cand_ids"].to(device, non_blocking=True),
                    batch["cand_lens"].to(device, non_blocking=True),
                )
                valid = batch["cand_valid"].to(device, non_blocking=True)
                masked = cand_logits.masked_fill(~valid, -1e4)
                targets = torch.zeros(masked.shape[0], dtype=torch.long, device=device)
                rank_loss = F.cross_entropy(
                    masked, targets, label_smoothing=args.label_smoothing
                )
                teacher_scores = batch["teacher_scores"].to(
                    device, non_blocking=True
                )
                teacher_valid = batch["teacher_valid"].to(
                    device, non_blocking=True
                )
                kd_loss = compute_kd_loss(
                    cand_logits,
                    teacher_scores,
                    teacher_valid,
                    valid,
                    temperature=args.kd_temp,
                    wrong_scale=args.kd_wrong_scale,
                    weight=args.kd_weight,
                    neg_only_weight=args.kd_neg_only_weight,
                )
                gold_groups, neg_groups = kd_group_counts(teacher_valid, valid)
                kd_gold_covered_groups += gold_groups
                kd_neg_only_groups += neg_groups
                pair_loss = compute_hard_pair_loss(
                    cand_logits,
                    valid,
                    margin=args.pair_margin,
                    topk=args.pair_topk,
                    weight=args.pair_weight,
                )
                if args.intent_weight > 0.0:
                    intent_loss = F.cross_entropy(
                        intent_logits,
                        batch["intent"].to(device, non_blocking=True),
                        label_smoothing=args.label_smoothing,
                    )
                else:
                    intent_loss = torch.zeros((), device=device)
                loss = _combine_training_losses(
                    rank_loss, kd_loss, pair_loss, intent_loss, args.intent_weight
                )
            scaler.scale(loss).backward()
            scaler.unscale_(optimizer)
            torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0)
            scaler.step(optimizer)
            scaler.update()
            scheduler.step()
            loss_sum += float(loss.item())
            rank_sum += float(rank_loss.item())
            kd_sum += float(kd_loss.item())
            pair_sum += float(pair_loss.item())
            intent_sum += float(intent_loss.item())
            steps += 1

        scale_steps = max(steps, 1)
        last_epoch_losses = {
            "rank_loss": rank_sum / scale_steps,
            "kd_loss": kd_sum / scale_steps,
            "pair_loss": pair_sum / scale_steps,
            "intent_loss": intent_sum / scale_steps,
        }
        val_metrics, _, _ = evaluate(model, val_loader, device)
        elapsed = time.time() - t0
        common_top1 = val_metrics["common_valid_top1"]
        agreement = val_metrics["teacher_agreement"]
        print(
            f"Epoch {epoch}/{args.epochs} ({elapsed:.0f}s) "
            f"train_loss={loss_sum / scale_steps:.4f} "
            f"rank={last_epoch_losses['rank_loss']:.4f} "
            f"kd={last_epoch_losses['kd_loss']:.4f} "
            f"pair={last_epoch_losses['pair_loss']:.4f} "
            f"intent={last_epoch_losses['intent_loss']:.4f} "
            f"kd_gold_covered_groups={kd_gold_covered_groups} "
            f"kd_neg_only_groups={kd_neg_only_groups} "
            f"val_kd_gold_covered_groups={val_metrics['kd_gold_covered_groups']} "
            f"val_kd_neg_only_groups={val_metrics['kd_neg_only_groups']} "
            f"val_top1={val_metrics['top1']:.4f} "
            f"val_common_top1={common_top1 if common_top1 is not None else float('nan'):.4f} "
            f"val_teacher_agreement={agreement if agreement is not None else float('nan'):.4f} "
            f"tasks={ {k: round(v['top1'], 4) for k, v in val_metrics['by_task'].items()} }",
            flush=True,
        )
        history.append(
            {
                "epoch": epoch,
                "train_loss": loss_sum / scale_steps,
                "train_components": last_epoch_losses,
                "train_kd_gold_covered_groups": kd_gold_covered_groups,
                "train_kd_neg_only_groups": kd_neg_only_groups,
                "val": val_metrics,
            }
        )
        if val_metrics["top1"] > best_top1:
            best_top1 = val_metrics["top1"]
            best_state = {k: v.detach().cpu().clone() for k, v in model.state_dict().items()}
            best_metrics = val_metrics
            torch.save(
                {
                    "format": format_tag,
                    "config": model.cfg,
                    "epoch": epoch,
                    "model": best_state,
                    "val": best_metrics,
                },
                out_dir / "phase8_best.pt",
            )
        torch.save(
            {
                "format": format_tag,
                "config": model.cfg,
                "epoch": epoch,
                "model": model.state_dict(),
                "optimizer": optimizer.state_dict(),
                "scheduler": scheduler.state_dict(),
                "scaler": scaler.state_dict(),
                "best_top1": best_top1,
                "best_state": best_state,
                "best_metrics": best_metrics,
                "history": history,
            },
            out_dir / "phase8_train_checkpoint.pt",
        )

    if best_state is not None:
        model.load_state_dict(best_state)
        model.to(device)
    final_metrics, val_logits, val_labels = evaluate(model, val_loader, device)
    model_path = out_dir / "rerank-bidirectional-v1.safetensors"
    model_bytes = write_safetensors(model, vocab, model_path, format_tag, quantize_i8=True)
    cal_report = fit_bidir_calibrator(
        val_logits, val_labels, out_dir / "rank-bidir-calibration-v1.txt"
    )

    report = {
        "format": format_tag,
        "architecture": arch,
        "config": model.cfg,
        "params": n_params,
        "model_file": model_path.name,
        "model_bytes": model_bytes,
        "dropout": args.dropout,
        "label_smoothing": args.label_smoothing,
        "kd_weight": args.kd_weight,
        "kd_temp": args.kd_temp,
        "kd_wrong_scale": args.kd_wrong_scale,
        "kd_neg_only_weight": args.kd_neg_only_weight,
        "teacher_field": args.teacher_field,
        "minicpm_weight": args.minicpm_weight,
        "ar_weight": args.ar_weight,
        "pair_weight": args.pair_weight,
        "pair_margin": args.pair_margin,
        "pair_topk": args.pair_topk,
        "intent_weight": args.intent_weight,
        "init_from_safetensors": init_report,
        "rank_loss": last_epoch_losses.get("rank_loss"),
        "kd_loss": last_epoch_losses.get("kd_loss"),
        "pair_loss": last_epoch_losses.get("pair_loss"),
        "intent_loss": last_epoch_losses.get("intent_loss"),
        "train_losses": last_epoch_losses,
        "best_val_top1": best_top1,
        "val_top1": final_metrics["common_valid_top1"],
        "val_top1_common_valid": final_metrics["common_valid_top1"],
        "val_top1_all_candidates": final_metrics["top1"],
        "val_teacher_agreement": final_metrics["teacher_agreement"],
        "final_val_top1": final_metrics["top1"],
        "final_val_common_top1": final_metrics["common_valid_top1"],
        "final_val_teacher_agreement": final_metrics["teacher_agreement"],
        "final_val": final_metrics,
        "calibrator": cal_report,
        "history": history,
    }
    (out_dir / "phase8_train_report.json").write_text(
        json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    print(
        f"Saved {model_path.name} ({model_bytes / (1024 * 1024):.2f} MiB), "
        f"best_val_top1={best_top1:.4f}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
