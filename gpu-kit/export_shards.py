#!/usr/bin/env python3
"""Export compact keystroke/reading-aligned training & dev_calib shards for V1 Shared Neural Brain.

Pure Python standard library (zero external dependencies) so it runs directly
on the cloud CPU box (Python 3.13) and writes standard compressed .npz shards
readable natively by NumPy / PyTorch on Colab, Kaggle, or local RTX GPUs.

Strict invariants:
  - NEVER reads or touches sealed_blind_v1/ (enforced by assert_not_sealed_path).
  - Preserves polyphone ambiguity from readings.tsv (marks ambiguous_mask=1;
    NEVER forces a single textbook reading as unambiguous).
  - Encodes exact Rust solver.rs BucketId and brain_stat.rs token(c) mappings.
  - Emits 6+ training views: full pinyin, initial/abbr, mixed full+abbr,
    synthetic QWERTY typo, clean hard-negatives (Other & Junk), colloquial alias,
    and authorized vs unauthorized left-context + prefix continuations.
"""

from __future__ import annotations

import argparse
import collections
import hashlib
import itertools
import json
import math
import os
import random
import re
import struct
import sys
import time
from typing import Dict, List, Optional, Sequence, Tuple

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from v1_contract import (
    CLS_GOOD,
    CLS_JUNK,
    CLS_OTHER,
    CTX_BOS,
    CTX_PUNCT,
    CTX_TEXT,
    CTX_UNKNOWN,
    MAX_CAND_LEN,
    MAX_CTX_LEN,
    MAX_KEY_LEN,
    NUM_SPECIAL_TOKENS,
    pack_quality_features,
    TOK_ASCII,
    TOK_BOS,
    TOK_EOS,
    TOK_PAD,
    TOK_SEP,
    TOK_UNK,
    assert_not_sealed_path,
    compute_bucket_id,
    is_han,
    rust_token_u16,
    visible_len,
    write_npz_stdlib,
)

# QWERTY neighbor map matching crates/core/src/v1/channel.rs::edit
QWERTY_ROWS = ["qwertyuiop", "asdfghjkl", "zxcvbnm"]
QWERTY_NEIGHBORS: Dict[str, str] = {}
for _r, _row in enumerate(QWERTY_ROWS):
    for _c, _ch in enumerate(_row):
        _nb = []
        for _dr in (-1, 0, 1):
            for _dc in (-1, 0, 1):
                if _dr == 0 and _dc == 0:
                    continue
                _nr, _nc = _r + _dr, _c + _dc
                if 0 <= _nr < len(QWERTY_ROWS) and 0 <= _nc < len(QWERTY_ROWS[_nr]):
                    _nb.append(QWERTY_ROWS[_nr][_nc])
        QWERTY_NEIGHBORS[_ch] = "".join(_nb)

PUNCT_CHARS = set("，。！？；：、,.!?;:()（）【】《》“”‘’\"'—…\n\t ")
SENT_SPLIT_RE = re.compile(r"[。！？!?；;\n\r]+")
HAN_SEQ_RE = re.compile(r"[\u3400-\u9fff]+")

# Built-in synthetic corpus for fast CPU smoke test (--synthetic-smoke)
SYNTHETIC_SENTENCES = [
    "今天天气真不错，我们下午一起去公园散步吧。",
    "这个方案的设计非常清晰，能够有效减少长句生拼和垃圾候选。",
    "明天上午九点半在三号会议室讨论新一代输入法架构评审。",
    "请问你现在方便把昨天整理好的技术文档发给我吗？",
    "银行工作人员提醒大家注意保护个人隐私和账户安全。",
    "他在电影中饰演的角色给观众留下了非常深刻的印象。",
    "我们需要在本地完成轻量校验，把大规模训练任务放到云端显卡执行。",
    "如果长候选置信度不足，就应该果断弃权并优先保留高质量二字接续。",
    "人工智能和大语言模型正在改变软件开发与日常办公的效率。",
    "请把这份配置文件同步到测试服务器，然后再跑一遍完整回归检查。",
    "最近这会儿外面风有点大，出门记得多穿一件外套。",
    "那些看起来很顺畅的长句子，如果没有可靠依据也不能盲目上屏。",
    "开源社区的贡献者们正在不断优化编译器性能和内存占用。",
    "下周二之前必须提交季度总结报告和下一阶段的里程碑计划。",
    "数据清洗和近重复去重是防止评测集泄漏的最基本防线。",
    "我在北京朝阳区的一家书店里买到了两本很实用的算法书。",
]


class ReadingTable:
    """Loads readings.tsv, colloquial.tsv, conflicts.tsv with full polyphone tracking."""

    def __init__(self, readings_path: str, colloquial_path: str, conflicts_path: Optional[str] = None):
        self.all_readings: Dict[str, List[str]] = {}
        self.canon_readings: Dict[str, List[str]] = {}
        self.reading_to_chars: Dict[str, List[str]] = collections.defaultdict(list)
        self.initial_to_chars: Dict[str, List[str]] = collections.defaultdict(list)
        self.colloquial: Dict[str, List[str]] = {}
        self.conflicts: Dict[str, List[str]] = {}

        with open(readings_path, "r", encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if not line or line.startswith("#"):
                    continue
                parts = line.split("\t")
                if len(parts) < 2:
                    continue
                ch = parts[0]
                all_r = [r.strip() for r in parts[1].split(",") if r.strip()]
                canon_raw = parts[2] if len(parts) > 2 else parts[1]
                canon_r = []
                for r in canon_raw.split(","):
                    r = r.strip()
                    if r and r not in canon_r:
                        canon_r.append(r)
                if not all_r:
                    continue
                self.all_readings[ch] = all_r
                self.canon_readings[ch] = canon_r if canon_r else [all_r[0]]
                for r in all_r:
                    self.reading_to_chars[r].append(ch)
                    init = self.syllable_initial(r)
                    self.initial_to_chars[init].append(ch)

        if colloquial_path and os.path.exists(colloquial_path):
            with open(colloquial_path, "r", encoding="utf-8") as f:
                for line in f:
                    line = line.strip()
                    if not line or line.startswith("#"):
                        continue
                    parts = line.split("\t")
                    if len(parts) >= 2:
                        self.colloquial[parts[0]] = parts[1].split("'")

        if conflicts_path and os.path.exists(conflicts_path):
            with open(conflicts_path, "r", encoding="utf-8") as f:
                for line in f:
                    line = line.strip()
                    if not line or line.startswith("#"):
                        continue
                    parts = line.split("\t")
                    if len(parts) >= 2:
                        self.conflicts[parts[0]] = parts[1].split("'")

        # Build dense vocab (0..5 specials + sorted Han chars from readings.tsv -> padded to 8192)
        self.char_to_id: Dict[str, int] = {}
        self.id_to_u16: List[int] = [TOK_PAD, TOK_EOS, TOK_BOS, TOK_UNK, TOK_ASCII, TOK_SEP]
        for ch in sorted(self.all_readings.keys(), key=ord):
            idx = len(self.id_to_u16)
            self.char_to_id[ch] = idx
            self.id_to_u16.append(rust_token_u16(ch))
        # Pad vocab size to clean multiple of 64 (8192 for 8105 chars + 6 specials)
        self.vocab_size = ((len(self.id_to_u16) + 63) // 64) * 64
        while len(self.id_to_u16) < self.vocab_size:
            self.id_to_u16.append(TOK_PAD)

        self.all_chars: List[str] = list(self.all_readings.keys())

    @staticmethod
    def syllable_initial(syl: str) -> str:
        if len(syl) >= 2 and syl[:2] in ("zh", "ch", "sh"):
            return syl[:2]
        return syl[:1]

    def is_polyphone(self, ch: str) -> bool:
        return len(self.all_readings.get(ch, ())) > 1

    def encode_char(self, ch: str) -> int:
        if ch in self.char_to_id:
            return self.char_to_id[ch]
        cp = ord(ch)
        if cp < 128:
            return TOK_ASCII
        return TOK_UNK

    def sample_reading(self, ch: str, rng: random.Random) -> Tuple[str, bool]:
        """Return (syllable, is_ambiguous). Polyphones are NEVER marked unambiguous."""
        all_r = self.all_readings.get(ch)
        if not all_r:
            return "", True
        canon_r = self.canon_readings[ch]
        ambiguous = len(all_r) > 1
        if not ambiguous:
            return all_r[0], False
        # 80% sample across canonical readings, 20% across full reading set
        if rng.random() < 0.80:
            return rng.choice(canon_r), True
        return rng.choice(all_r), True

    def vocab_metadata(self) -> Dict[str, object]:
        table_bytes = struct.pack(f"<{len(self.id_to_u16)}H", *self.id_to_u16)
        tok_digest = hashlib.sha256(table_bytes).hexdigest()
        return {
            "vocab_size": self.vocab_size,
            "num_specials": NUM_SPECIAL_TOKENS,
            "num_han": len(self.char_to_id),
            "polyphone_count": sum(1 for c in self.all_readings if len(self.all_readings[c]) > 1),
            "colloquial_count": len(self.colloquial),
            "tokenizer_digest_sha256": tok_digest,
            "id_to_u16": self.id_to_u16,
        }


def apply_channel_typo(keys: str, rng: random.Random) -> Tuple[str, bool]:
    """Apply 1 realistic edit matching crates/core/src/v1/channel.rs::edit."""
    if len(keys) < 2:
        return keys, False
    op = rng.choice(["sub", "swap", "dup", "del", "ins"])
    pos = rng.randrange(len(keys))
    if op == "sub":
        ch = keys[pos]
        nbs = QWERTY_NEIGHBORS.get(ch, "")
        if nbs:
            rep = rng.choice(nbs)
            return keys[:pos] + rep + keys[pos + 1 :], True
    elif op == "swap" and len(keys) >= 2:
        p = rng.randrange(len(keys) - 1)
        if keys[p] != keys[p + 1]:
            return keys[:p] + keys[p + 1] + keys[p] + keys[p + 2 :], True
    elif op == "dup":
        return (keys[: pos + 1] + keys[pos] + keys[pos + 1 :])[:MAX_KEY_LEN], True
    elif op == "del" and len(keys) >= 3:
        return keys[:pos] + keys[pos + 1 :], True
    elif op == "ins":
        ch = keys[pos]
        nbs = QWERTY_NEIGHBORS.get(ch, "aeiou")
        rep = rng.choice(nbs)
        return (keys[:pos] + rep + keys[pos:])[:MAX_KEY_LEN], True
    return keys, False


def build_key_sequence(
    syllables: Sequence[str],
    mode: str,
    rng: random.Random,
) -> Tuple[str, List[int], bool, bool]:
    """Build keystroke string + per-char end offsets + (approx, edited)."""
    parts: List[str] = []
    approx = False
    edited = False
    for idx, syl in enumerate(syllables):
        if mode == "full":
            p = syl
        elif mode == "abbr":
            approx = True
            if rng.random() < 0.35 and len(syl) >= 2 and syl[:2] in ("zh", "ch", "sh"):
                p = syl[:2]
            else:
                p = syl[:1]
        elif mode == "mixed":
            approx = True
            if rng.random() < 0.55:
                p = syl
            else:
                p = syl[:1]
        elif mode == "typo":
            p = syl
        else:
            p = syl
        parts.append(p)

    # Optionally insert separator apostrophe on ~8% of full pinyin boundaries
    raw_parts: List[str] = []
    span_ends: List[int] = []
    cursor = 0
    for i, p in enumerate(parts):
        if i > 0 and mode == "full" and rng.random() < 0.08 and cursor + 1 + len(p) <= MAX_KEY_LEN:
            raw_parts.append("'")
            cursor += 1
        if cursor + len(p) > MAX_KEY_LEN:
            p = p[: max(0, MAX_KEY_LEN - cursor)]
        raw_parts.append(p)
        cursor += len(p)
        span_ends.append(max(1, cursor))
    raw_keys = "".join(raw_parts)

    if mode == "typo":
        mutated, did_edit = apply_channel_typo(raw_keys, rng)
        if did_edit:
            approx = True
            edited = True
            delta = len(mutated) - len(raw_keys)
            raw_keys = mutated
            if delta != 0 and span_ends:
                span_ends[-1] = max(1, min(MAX_KEY_LEN, span_ends[-1] + delta))
                for i in range(len(span_ends) - 1):
                    span_ends[i] = min(span_ends[i], span_ends[-1])
    return raw_keys, span_ends, approx, edited


class LightweightLMStats:
    """Fast unigram + bigram frequency table computed strictly from train corpus for stat_features."""

    def __init__(self, max_bigrams: int = 1_000_000) -> None:
        self.uni: Dict[str, int] = collections.Counter()
        self.bi: Dict[Tuple[str, str], int] = collections.Counter()
        self.total_uni: int = 0
        self.max_bigrams = max(1, int(max_bigrams))

    def observe(self, text: str) -> None:
        prev = ""
        for ch in text:
            if is_han(ch):
                self.uni[ch] += 1
                self.total_uni += 1
                if prev:
                    pair = (prev, ch)
                    # Keep updating known pairs, while refusing to create an
                    # unbounded Python object table on a large warm-up corpus.
                    if pair in self.bi or len(self.bi) < self.max_bigrams:
                        self.bi[pair] += 1
                prev = ch
            else:
                prev = ""

    def score_sequence(self, left_char: str, text: str) -> Tuple[float, float, float, float]:
        """Return (mean_logp, min_logp, bigram_cov, max_backoff_run)."""
        if not text:
            return -12.0, -12.0, 0.0, 0.0
        denom_uni = max(1, self.total_uni + 8192)
        prev = left_char if left_char and is_han(left_char) else ""
        logps: List[float] = []
        bi_hits = 0
        run = 0
        max_run = 0
        for ch in text:
            if prev and (prev, ch) in self.bi and self.uni.get(prev, 0) > 0:
                p = (self.bi[(prev, ch)] + 0.1) / (self.uni[prev] + 10.0)
                bi_hits += 1
                run = 0
            else:
                p = (self.uni.get(ch, 0) + 0.5) / denom_uni
                run += 1
                if run > max_run:
                    max_run = run
            logps.append(math.log(max(p, 1e-9)))
            prev = ch
        mean_lp = sum(logps) / len(logps)
        min_lp = min(logps)
        bi_cov = bi_hits / len(text)
        return mean_lp, min_lp, bi_cov, float(max_run)


class ObservedCandidatePool:
    """Candidates observed as contiguous corpus spans.

    Quality negatives must come from the same distribution as the solver's
    competition pool.  This pool deliberately stores only corpus spans and
    never fabricates characters by homophone substitution.
    """

    def __init__(self, max_len: int = 12, max_per_len: int = 8192) -> None:
        self.by_len: Dict[int, List[str]] = collections.defaultdict(list)
        # The old exporter retained every unique corpus substring.  On the
        # real corpus that became millions of Python objects before the first
        # shard was flushed.  Keep a deterministic reservoir per length so
        # negative generation has a stable, bounded memory footprint.
        self.max_per_len = max(1, int(max_per_len))
        self._retained: Dict[int, set[str]] = collections.defaultdict(set)
        self._seen_count: Dict[int, int] = collections.defaultdict(int)
        self._span_signatures: Dict[str, List[Tuple[str, ...]]] = {}
        self.by_signature: Dict[Tuple[str, ...], List[str]] = collections.defaultdict(list)
        self.max_len = max_len

    def _index(self, span: str, rt: Optional["ReadingTable"]) -> None:
        if rt is None:
            return
        choices = [rt.all_readings.get(ch, ()) for ch in span]
        if any(not x for x in choices):
            return
        # Polyphone combinations are capped per span.  This covers ordinary
        # ambiguity exactly while preventing a pathological all-polyphone
        # string from multiplying the bounded reservoir.
        sigs: List[Tuple[str, ...]] = []
        for sig in itertools.islice(itertools.product(*choices), 64):
            sigs.append(tuple(sig))
            self.by_signature[sigs[-1]].append(span)
        self._span_signatures[span] = sigs

    def _unindex(self, span: str) -> None:
        for sig in self._span_signatures.pop(span, ()):
            row = self.by_signature.get(sig)
            if row:
                try:
                    row.remove(span)
                except ValueError:
                    pass
                if not row:
                    self.by_signature.pop(sig, None)

    def observe(self, text: str, rt: Optional["ReadingTable"] = None) -> None:
        for run in HAN_SEQ_RE.findall(text):
            run = "".join(c for c in run if is_han(c))
            for n in range(2, min(self.max_len, len(run)) + 1):
                for i in range(0, len(run) - n + 1):
                    span = run[i : i + n]
                    if span in self._retained[n]:
                        continue
                    self._seen_count[n] += 1
                    row = self.by_len[n]
                    if len(row) < self.max_per_len:
                        row.append(span)
                        self._retained[n].add(span)
                        self._index(span, rt)
                        continue
                    # Reservoir sampling without a mutable RNG.  The stable
                    # digest makes repeated exports identical for the same
                    # corpus and avoids retaining an unbounded "seen" set.
                    h = int.from_bytes(hashlib.blake2b(
                        span.encode("utf-8"), digest_size=8
                    ).digest(), "little")
                    slot = h % self._seen_count[n]
                    if slot < self.max_per_len:
                        old = row[slot]
                        self._retained[n].remove(old)
                        self._unindex(old)
                        row[slot] = span
                        self._retained[n].add(span)
                        self._index(span, rt)

    def sample(self, target: str, syllables: Sequence[str], rt: "ReadingTable", rng: random.Random) -> Optional[Tuple[str, int]]:
        # Exact same-key lookup avoids scanning the entire corpus reservoir on
        # every negative.  The exporter still rejects arbitrary homophones.
        pool = self.by_signature.get(tuple(syllables), ())
        if not pool:
            return None
        # A real competitor must be reachable through the same entered key.
        # Keep only observed spans whose characters all admit that position's
        # sampled reading.  This rejects arbitrary corpus text masquerading as
        # a negative while preserving genuine homophone competition.
        keyed = [
            x for x in pool
            if x != target
            and len(x) == len(syllables)
            and all(s in rt.all_readings.get(ch, ()) for ch, s in zip(x, syllables))
        ]
        if not keyed:
            return None
        near = [x for x in keyed if sum(a == b for a, b in zip(x, target)) >= max(1, len(target) - 1)]
        candidates = near or keyed
        if not candidates:
            return None
        cand = rng.choice(candidates)
        overlap = sum(a == b for a, b in zip(cand, target))
        return cand, (CLS_OTHER if overlap >= max(1, len(target) - 1) else CLS_JUNK)


def make_hard_negative_candidate(
    target: str,
    syllables: Sequence[str],
    rt: ReadingTable,
    lm: LightweightLMStats,
    kind: str,
    rng: random.Random,
) -> Tuple[str, int]:
    """Deprecated synthetic generator kept for old callers.

    Production export no longer calls this function.  Keeping it local avoids
    breaking old notebooks while making the observed-corpus path explicit.
    """
    chars = list(target)
    n = len(chars)
    if kind == "other":
        # Replace 1 character with a common same-reading homophone (plausible near-miss, not pure junk)
        idx = rng.randrange(n)
        syl = syllables[idx]
        cands = [c for c in rt.reading_to_chars.get(syl, []) if c != chars[idx]]
        if cands:
            # Pick among higher-frequency homophones
            cands.sort(key=lambda c: lm.uni.get(c, 0), reverse=True)
            chars[idx] = rng.choice(cands[: min(8, len(cands))])
        else:
            chars[idx] = rng.choice(rt.all_chars)
        return "".join(chars), CLS_OTHER

    # kind == "junk": severe splicing / rare-homophone salad / incoherent sequence
    n_corrupt = max(2, (n + 1) // 2) if n >= 3 else max(1, n)
    indices = rng.sample(range(n), min(n, n_corrupt))
    for idx in indices:
        syl = syllables[idx]
        cands = [c for c in rt.reading_to_chars.get(syl, []) if c != chars[idx]]
        if cands and rng.random() < 0.75:
            # Prefer low-frequency / incoherent homophones to simulate free-splice junk
            cands.sort(key=lambda c: lm.uni.get(c, 0))
            chars[idx] = rng.choice(cands[: min(16, len(cands))])
        else:
            chars[idx] = rng.choice(rt.all_chars)
    return "".join(chars), CLS_JUNK


def sample_neg_tokens(
    pos_ch: str,
    pos_syl: str,
    rt: ReadingTable,
    rng: random.Random,
    k: int = 8,
) -> List[int]:
    """Sample k hard negative candidate token IDs (same-reading + same-initial + random)."""
    negs: List[int] = []
    seen = {pos_ch}
    same_syl = [c for c in rt.reading_to_chars.get(pos_syl, []) if c not in seen]
    rng.shuffle(same_syl)
    for c in same_syl[:4]:
        seen.add(c)
        negs.append(rt.encode_char(c))
    init = rt.syllable_initial(pos_syl)
    same_init = [c for c in rt.initial_to_chars.get(init, []) if c not in seen]
    if same_init:
        for _ in range(min(3, k - len(negs))):
            c = rng.choice(same_init)
            if c not in seen:
                seen.add(c)
                negs.append(rt.encode_char(c))
    while len(negs) < k:
        c = rng.choice(rt.all_chars)
        if c not in seen:
            seen.add(c)
            negs.append(rt.encode_char(c))
    return negs[:k]


class ShardBuffer:
    """In-memory columnar buffer flushed directly to .npz via pure stdlib."""

    def __init__(self) -> None:
        self.key_bytes = bytearray()
        self.key_len = bytearray()
        self.ctx_ids = bytearray()
        self.ctx_len = bytearray()
        self.ctx_type = bytearray()
        self.cand_ids = bytearray()
        self.cand_len = bytearray()
        self.span_ends = bytearray()
        self.ambiguous_mask = bytearray()
        self.neg_cand_ids = bytearray()
        self.target_pos_idx = bytearray()
        self.view_type = bytearray()
        self.quality_label = bytearray()
        self.bucket_id = bytearray()
        self.stat_features = bytearray()
        self.keep_hint_target = bytearray()
        self.terminal_target = bytearray()
        self.has_2char_prefix = bytearray()
        self.cluster_hash = bytearray()
        self.count = 0

    def append(
        self,
        raw_keys: str,
        ctx_ids: Sequence[int],
        ctx_type: int,
        cand_ids: Sequence[int],
        span_ends: Sequence[int],
        ambig_mask: Sequence[int],
        neg_ids: Sequence[int],
        target_pos: int,
        view_type: int,
        quality_label: int,
        bucket_id: int,
        stat_feats: Sequence[float],
        keep_hint: float,
        terminal_target: float,
        has_2char_prefix: int,
        cluster_hash: int,
    ) -> None:
        kb = raw_keys.encode("ascii", errors="ignore")[:MAX_KEY_LEN]
        self.key_bytes.extend(kb + b"\x00" * (MAX_KEY_LEN - len(kb)))
        self.key_len.append(len(kb))

        cl = min(len(ctx_ids), MAX_CTX_LEN)
        ctx_pad = list(ctx_ids[-cl:]) if cl > 0 else []
        ctx_pad = ctx_pad + [TOK_PAD] * (MAX_CTX_LEN - len(ctx_pad))
        self.ctx_ids.extend(struct.pack(f"<{MAX_CTX_LEN}H", *ctx_pad))
        self.ctx_len.append(cl)
        self.ctx_type.append(ctx_type)

        tl = min(len(cand_ids), MAX_CAND_LEN)
        cand_pad = list(cand_ids[:tl]) + [TOK_PAD] * (MAX_CAND_LEN - tl)
        se_pad = list(span_ends[:tl]) + [0] * (MAX_CAND_LEN - tl)
        am_pad = list(ambig_mask[:tl]) + [0] * (MAX_CAND_LEN - tl)
        self.cand_ids.extend(struct.pack(f"<{MAX_CAND_LEN}H", *cand_pad))
        self.cand_len.append(tl)
        self.span_ends.extend(bytes(max(0, min(MAX_KEY_LEN, x)) for x in se_pad))
        self.ambiguous_mask.extend(bytes(1 if x else 0 for x in am_pad))

        self.neg_cand_ids.extend(struct.pack("<8H", *neg_ids[:8]))
        self.target_pos_idx.append(max(0, min(tl - 1, target_pos)))
        self.view_type.append(view_type)
        self.quality_label.append(quality_label)
        self.bucket_id.extend(struct.pack("<I", bucket_id))
        self.stat_features.extend(struct.pack("<16f", *stat_feats[:16]))
        self.keep_hint_target.extend(struct.pack("<f", float(keep_hint)))
        self.terminal_target.extend(struct.pack("<f", float(terminal_target)))
        self.has_2char_prefix.append(1 if has_2char_prefix else 0)
        self.cluster_hash.extend(struct.pack("<I", cluster_hash & 0xFFFFFFFF))
        self.count += 1

    def flush(self, path: str) -> int:
        n = self.count
        if n == 0:
            return 0
        arrays = {
            "key_bytes": ("|u1", (n, MAX_KEY_LEN), bytes(self.key_bytes)),
            "key_len": ("|u1", (n,), bytes(self.key_len)),
            "ctx_ids": ("<u2", (n, MAX_CTX_LEN), bytes(self.ctx_ids)),
            "ctx_len": ("|u1", (n,), bytes(self.ctx_len)),
            "ctx_type": ("|u1", (n,), bytes(self.ctx_type)),
            "cand_ids": ("<u2", (n, MAX_CAND_LEN), bytes(self.cand_ids)),
            "cand_len": ("|u1", (n,), bytes(self.cand_len)),
            "span_ends": ("|u1", (n, MAX_CAND_LEN), bytes(self.span_ends)),
            "ambiguous_mask": ("|u1", (n, MAX_CAND_LEN), bytes(self.ambiguous_mask)),
            "neg_cand_ids": ("<u2", (n, 8), bytes(self.neg_cand_ids)),
            "target_pos_idx": ("|u1", (n,), bytes(self.target_pos_idx)),
            "view_type": ("|u1", (n,), bytes(self.view_type)),
            "quality_label": ("|u1", (n,), bytes(self.quality_label)),
            "bucket_id": ("<u4", (n,), bytes(self.bucket_id)),
            "stat_features": ("<f4", (n, 16), bytes(self.stat_features)),
            "keep_hint_target": ("<f4", (n,), bytes(self.keep_hint_target)),
            "terminal_target": ("<f4", (n,), bytes(self.terminal_target)),
            "has_2char_prefix": ("|u1", (n,), bytes(self.has_2char_prefix)),
            "cluster_hash": ("<u4", (n,), bytes(self.cluster_hash)),
        }
        write_npz_stdlib(path, arrays)
        self.__init__()
        return n


def extract_spans_from_text(
    text: str,
    rt: ReadingTable,
    rng: random.Random,
    max_spans_per_doc: int = 8,
) -> List[Tuple[str, str, int]]:
    """Extract (left_context, target_span, ctx_type) tuples from a document."""
    out: List[Tuple[str, str, int]] = []
    sentences = [s.strip() for s in SENT_SPLIT_RE.split(text) if s.strip()]
    if not sentences:
        return out
    if len(sentences) > max_spans_per_doc:
        sentences = rng.sample(sentences, max_spans_per_doc)
    for sent in sentences:
        for m in HAN_SEQ_RE.finditer(sent):
            seg = m.group(0)
            # Keep only segments whose chars are in readings.tsv
            valid_seg = "".join(c for c in seg if c in rt.all_readings)
            if len(valid_seg) < 2:
                continue
            start_in_sent = m.start()
            raw_left = sent[max(0, start_in_sent - MAX_CTX_LEN) : start_in_sent]
            # Pick a sub-span of length 2..=12 (weighted toward 3..=8 long candidates + 2-char prefixes)
            if len(valid_seg) <= 12:
                sub_start = 0
                sub_len = len(valid_seg)
            else:
                sub_len = rng.choice([2, 3, 4, 4, 5, 6, 7, 8, 10, 12])
                sub_len = min(sub_len, len(valid_seg))
                sub_start = rng.randrange(0, len(valid_seg) - sub_len + 1)
            target = valid_seg[sub_start : sub_start + sub_len]
            left_text = (raw_left + valid_seg[:sub_start])[-MAX_CTX_LEN:]
            if not left_text:
                ctype = CTX_BOS
            elif left_text[-1] in PUNCT_CHARS:
                ctype = CTX_PUNCT
            else:
                ctype = CTX_TEXT
            out.append((left_text, target, ctype))
            if len(out) >= max_spans_per_doc:
                return out
    return out


def emit_sample(
    buf: ShardBuffer,
    left_text: str,
    target: str,
    ctx_type: int,
    cluster_hash: int,
    rt: ReadingTable,
    lm: LightweightLMStats,
    rng: random.Random,
    stats_counter: Dict[str, int],
    candidate_pool: Optional[ObservedCandidatePool] = None,
) -> None:
    """Derive 1 realistic aligned sample with exact V1 bucket, polyphone mask, and stat features."""
    # Decide whether context is authorized (70%) or unauthorized empty (30%, SPEC §3.2.1 & §8)
    grant_context = rng.random() < 0.70 and len(left_text) > 0
    if grant_context:
        ctx_ids = [rt.encode_char(c) for c in left_text[-MAX_CTX_LEN:]]
        eff_ctx_type = ctx_type
        left_ch = left_text[-1]
    else:
        ctx_ids = []
        eff_ctx_type = CTX_UNKNOWN
        left_ch = ""

    # Check if target matches an audited colloquial alias
    use_alias = target in rt.colloquial and rng.random() < 0.35
    if use_alias:
        syllables = rt.colloquial[target]
        ambig_mask = [1 if rt.is_polyphone(c) else 0 for c in target]
        view_type = 6
        mode = "full"
        alias = True
        source = 5
    else:
        syllables = []
        ambig_mask = []
        for ch in target:
            syl, amb = rt.sample_reading(ch, rng)
            if not syl:
                return
            syllables.append(syl)
            ambig_mask.append(1 if amb else 0)
        alias = False
        source = 2 if (len(target) <= 4 and rng.random() < 0.35) else (1 if len(target) == 1 else 0)

        # Sample view distribution covering all required modes
        r = rng.random()
        if r < 0.36:
            view_type, mode = 0, "full"
        elif r < 0.50:
            view_type, mode = 1, "abbr"
        elif r < 0.62:
            view_type, mode = 2, "mixed"
        elif r < 0.72:
            view_type, mode = 3, "typo"
        elif r < 0.84:
            view_type, mode = 4, "full" if rng.random() < 0.7 else "mixed"
        else:
            view_type, mode = 5, "full" if rng.random() < 0.5 else "abbr"

    raw_keys, span_ends, approx, edited = build_key_sequence(syllables, mode, rng)
    if not raw_keys:
        return

    # Prefix cut simulation on ~22% of samples with len >= 4 (SPEC §4.3 prefix quality training)
    # Match Rust solver.rs: complete candidates (cut == n) have continuation[n] = True (bit 256 set).
    complete = True
    continuable = True
    cand_text = target
    if len(target) >= 4 and view_type in (0, 1, 2, 4, 5) and rng.random() < 0.22:
        cut_chars = rng.choice([2, 3, min(4, len(target) - 1)])
        cand_text = target[:cut_chars]
        span_ends = span_ends[:cut_chars]
        ambig_mask = ambig_mask[:cut_chars]
        syllables = syllables[:cut_chars]
        complete = False
        continuable = rng.random() < 0.88

    # Construct candidate text & 3-class Good / Other / Junk label.  For the
    # observed-competition views retain both sides of a real same-key pair.
    # The previous exporter replaced the target with its competitor, so the
    # quality head still saw an overwhelmingly synthetic all-positive stream
    # and never learned the deployed question "which complete effect wins?".
    paired_target: Optional[str] = None
    if view_type in (4, 5):
        observed = candidate_pool.sample(cand_text, syllables, rt, rng) if candidate_pool is not None else None
        # Do not create a label for a candidate that was not observed.  This
        # keeps calibration honest when a small smoke corpus lacks rivals.
        if observed is None:
            return
        paired_target = cand_text
        cand_text, qlabel = observed
    else:
        qlabel = CLS_GOOD
        # Uncontinuable broken prefix cannot be Good (SPEC §4.3: "前段可接续")
        if not complete and not continuable:
            qlabel = CLS_JUNK

    cand_ids = [rt.encode_char(c) for c in cand_text]
    if not cand_ids:
        return

    # Step-level positive & hard-negative candidate tokens for advance_batch
    tpos = rng.randrange(len(cand_text))
    neg_ids = sample_neg_tokens(cand_text[tpos], syllables[tpos], rt, rng, k=8)
    if paired_target is not None:
        # Put the actual target tokens first in the competitor's sampled
        # negative set. The edge hinge can then compare the two observed
        # same-key effects directly instead of relying only on random tokens.
        pair_ids = [rt.encode_char(c) for c in paired_target]
        neg_ids = (pair_ids + [x for x in neg_ids if x not in pair_ids])[:8]
        neg_ids += [0] * (8 - len(neg_ids))

    # Compute LM & channel statistical features (16-dim, SPEC §4.3)
    mean_lp, min_lp, bi_cov, max_run = lm.score_sequence(left_ch, cand_text)
    vis = visible_len(cand_text)
    # The Rust finish path has no per-terminal reading ambiguity signal.  It
    # therefore emits the neutral value for feature 13.  Keep the export
    # identical to runtime instead of training on a feature that inference
    # silently replaces with zero.
    poly_ratio = 0.0
    exact_ratio = 0.0 if (approx or edited) else 1.0
    abbr_ratio = 1.0 if view_type == 1 else (0.5 if view_type == 2 else 0.0)
    edit_rate = (1.0 / max(1, len(raw_keys))) if edited else 0.0

    # The Rust runtime currently supplies no candidate-relative feature to the
    # neural quality head. Keep this slot neutral for every exported row. The
    # paired target/competitor signal is carried by the class label and the
    # edge-ranking loss, which are both present at inference time.
    margin = 0.0

    # 2-char continuation availability (SPEC §5 G3: >=95% on abstained S>=3)
    has_2char = 1 if (len(target) >= 3 and all(c in rt.all_readings for c in target[:2])) else 0
    if has_2char and rng.random() < 0.015:
        # Small realistic miss rate (~1.5%) so 2-char continuation gate is meaningfully tested
        has_2char = 0

    bucket = compute_bucket_id(
        vis_len=vis,
        source=source,
        complete=complete,
        approx=approx,
        edited=edited,
        alias=alias,
        context=grant_context,
        english=False,
        continuable=continuable,
    )

    stat_feats = pack_quality_features(
        mean_logp=mean_lp,
        min_logp=min_lp,
        bigram_coverage=bi_cov,
        max_backoff_run=max_run / max(1.0, float(vis)),
        source=float(source) / 5.0,
        exact_ratio=exact_ratio,
        abbreviation_ratio=abbr_ratio,
        edit_rate=edit_rate,
        competitor_margin=margin,
        visible_length=float(vis) / 16.0,
        incomplete=0.0 if complete else 1.0,
        authorized_context=1.0 if grant_context else 0.0,
        continuable=1.0 if (complete or continuable) else 0.0,
        polyphone_ratio=poly_ratio,
        key_density=float(len(raw_keys)) / max(1.0, float(vis) * 4.0),
        audited_alias=1.0 if alias else 0.0,
    )
    keep_hint = (1.0 if qlabel == CLS_GOOD else (0.35 if qlabel == CLS_OTHER else -1.0)) * (
        1.0 if (complete or continuable) else 0.25
    )
    terminal_target = (1.0 if qlabel == CLS_GOOD else (0.0 if qlabel == CLS_OTHER else -1.0))
    if not complete and not continuable:
        terminal_target = min(terminal_target, -0.5)

    buf.append(
        raw_keys=raw_keys,
        ctx_ids=ctx_ids,
        ctx_type=eff_ctx_type,
        cand_ids=cand_ids,
        span_ends=span_ends,
        ambig_mask=ambig_mask,
        neg_ids=neg_ids,
        target_pos=tpos,
        view_type=view_type,
        quality_label=qlabel,
        bucket_id=bucket,
        stat_feats=stat_feats,
        keep_hint=keep_hint,
        terminal_target=terminal_target,
        has_2char_prefix=has_2char,
        cluster_hash=cluster_hash,
    )

    stats_counter["total"] += 1
    stats_counter[f"view_{view_type}"] += 1
    stats_counter[f"cls_{qlabel}"] += 1
    if any(ambig_mask):
        stats_counter["with_polyphone_marked"] += 1

    # Emit the target half of an observed same-key pair as an explicit positive
    # row.  Keep the exact key, context, and channel view identical so the
    # training task differs only in candidate text and its structural scores.
    if paired_target is not None and paired_target != cand_text:
        t_mean, t_min, t_bi, t_run = lm.score_sequence(left_ch, paired_target)
        t_vis = visible_len(paired_target)
        t_feats = list(stat_feats)
        t_feats[0] = t_mean
        t_feats[1] = t_min
        t_feats[2] = t_bi
        t_feats[3] = t_run / max(1.0, float(t_vis))
        t_feats[5] = exact_ratio
        t_feats[6] = abbr_ratio
        t_feats[8] = 0.0
        t_feats[9] = float(t_vis) / 16.0
        t_feats[14] = float(len(raw_keys)) / max(1.0, float(t_vis) * 4.0)
        t_ids = [rt.encode_char(c) for c in paired_target]
        if t_ids:
            target_neg_ids = [rt.encode_char(c) for c in cand_text]
            target_neg_ids += sample_neg_tokens(paired_target[0], syllables[0], rt, rng, k=8)
            target_neg_ids = target_neg_ids[:8]
            target_neg_ids += [0] * (8 - len(target_neg_ids))
            buf.append(
                raw_keys=raw_keys,
                ctx_ids=ctx_ids,
                ctx_type=eff_ctx_type,
                cand_ids=t_ids,
                span_ends=span_ends,
                ambig_mask=ambig_mask,
                neg_ids=target_neg_ids,
                target_pos=0,
                view_type=view_type,
                quality_label=CLS_GOOD,
                bucket_id=compute_bucket_id(
                    vis_len=t_vis, source=source, complete=complete,
                    approx=approx, edited=edited, alias=alias,
                    context=grant_context, english=False,
                    continuable=continuable,
                ),
                stat_feats=t_feats,
                keep_hint=1.0 if (complete or continuable) else 0.25,
                terminal_target=1.0 if (complete or continuable) else -0.5,
                has_2char_prefix=has_2char,
                cluster_hash=cluster_hash,
            )
            stats_counter["total"] += 1
            stats_counter[f"view_{view_type}"] += 1
            stats_counter["paired_target"] += 1
            stats_counter["cls_0"] += 1


def is_hold_doc(doc_id: str, modulus: int = 5, residue: int = 0) -> bool:
    """Return the sealed hold partition assignment used by the corpus build."""
    if modulus <= 0:
        raise ValueError("hold modulus must be positive")
    return int(hashlib.sha256(doc_id.encode("utf-8")).hexdigest(), 16) % modulus == residue


def iter_jsonl_docs(path: str, max_docs: Optional[int] = None, *,
                    hold_modulus: int = 5, hold_residue: int = 0):
    assert_not_sealed_path(path)
    with open(path, "r", encoding="utf-8") as f:
        for i, line in enumerate(f):
            if max_docs is not None and i >= max_docs:
                break
            line = line.strip()
            if not line:
                continue
            obj = json.loads(line)
            text = obj.get("text", "")
            doc_id = str(obj.get("doc_id", obj.get("cluster_id", i)))
            # Hold exclusion is enforced here, inside the exporter.  A caller
            # cannot accidentally calibrate on full dev_calib.jsonl.
            if is_hold_doc(doc_id, hold_modulus, hold_residue):
                continue
            if text:
                yield doc_id, text


def export_split(
    split_name: str,
    docs_iter,
    rt: ReadingTable,
    lm: LightweightLMStats,
    out_dir: str,
    shard_size: int,
    max_samples: int,
    seed: int,
    candidate_pool: Optional[ObservedCandidatePool] = None,
    hold_modulus: int = 5,
    hold_residue: int = 0,
) -> Dict[str, object]:
    rng = random.Random(seed)
    buf = ShardBuffer()
    shard_paths: List[str] = []
    stats_counter: Dict[str, int] = collections.Counter()
    shard_idx = 0
    total_emitted = 0

    for doc_id, text in docs_iter:
        chash = struct.unpack("<I", hashlib.blake2b(doc_id.encode("utf-8"), digest_size=4).digest())[0]
        spans = extract_spans_from_text(text, rt, rng, max_spans_per_doc=6)
        for left_text, target, ctype in spans:
            before = buf.count
            emit_sample(buf, left_text, target, ctype, chash, rt, lm, rng, stats_counter, candidate_pool)
            total_emitted += buf.count - before
            if buf.count >= shard_size:
                sp = os.path.join(out_dir, f"{split_name}_shard_{shard_idx:04d}.npz")
                buf.flush(sp)
                shard_paths.append(os.path.basename(sp))
                shard_idx += 1
            if total_emitted >= max_samples:
                break
        if total_emitted >= max_samples:
            break

    if buf.count > 0:
        sp = os.path.join(out_dir, f"{split_name}_shard_{shard_idx:04d}.npz")
        buf.flush(sp)
        shard_paths.append(os.path.basename(sp))

    return {
        "split": split_name,
        "num_samples": total_emitted,
        "num_shards": len(shard_paths),
        "shards": shard_paths,
        "counts": dict(sorted(stats_counter.items())),
    }


def main() -> int:
    p = argparse.ArgumentParser(description="Export V1 Shared Neural Brain training & dev_calib shards.")
    p.add_argument("--train-jsonl", default="/data/workspace/corpus/train_clean/train.jsonl")
    p.add_argument("--dev-jsonl", default="/data/workspace/corpus/train_clean/dev_calib.jsonl")
    p.add_argument("--readings-tsv", default=os.path.join(SCRIPT_DIR, "data", "readings.tsv"))
    p.add_argument("--colloquial-tsv", default=os.path.join(SCRIPT_DIR, "data", "colloquial.tsv"))
    p.add_argument("--conflicts-tsv", default=os.path.join(SCRIPT_DIR, "data", "conflicts.tsv"))
    p.add_argument("--out-dir", required=True)
    p.add_argument("--shard-size", type=int, default=65536)
    p.add_argument("--max-train-samples", type=int, default=1_000_000)
    p.add_argument("--max-dev-samples", type=int, default=80_000)
    p.add_argument("--lm-warmup-docs", type=int, default=50_000, help="Docs from train.jsonl to estimate bigram/unigram stats")
    p.add_argument("--seed", type=int, default=20261219)
    p.add_argument("--hold-modulus", type=int, default=5,
                   help="sealed hold hash modulus, enforced for every input split")
    p.add_argument("--hold-residue", type=int, default=0,
                   help="sealed hold hash residue, enforced for every input split")
    p.add_argument("--synthetic-smoke", action="store_true", help="Generate fast 200-sample synthetic batch for CPU smoke test")
    args = p.parse_args()

    t0 = time.time()
    os.makedirs(args.out_dir, exist_ok=True)

    rt = ReadingTable(args.readings_tsv, args.colloquial_tsv, args.conflicts_tsv)
    lm = LightweightLMStats()
    candidate_pool = ObservedCandidatePool()

    if args.synthetic_smoke:
        # Repeat synthetic sentences with distinct synthetic cluster IDs for smoke test (~280 samples)
        train_docs = [(f"syn_tr_{i}", SYNTHETIC_SENTENCES[i % len(SYNTHETIC_SENTENCES)]) for i in range(180)]
        dev_docs = [(f"syn_dv_{i}", SYNTHETIC_SENTENCES[(i + 3) % len(SYNTHETIC_SENTENCES)]) for i in range(130)]
        for _, txt in train_docs:
            lm.observe(txt)
            candidate_pool.observe(txt, rt)
        max_tr = min(args.max_train_samples, 200)
        max_dv = min(args.max_dev_samples, 120)
        shard_sz = min(args.shard_size, 128)
        train_info = export_split("train", train_docs, rt, lm, args.out_dir, shard_sz, max_tr, args.seed, candidate_pool)
        dev_info = export_split("dev_calib", dev_docs, rt, lm, args.out_dir, shard_sz, max_dv, args.seed + 1, candidate_pool)
    else:
        assert_not_sealed_path(args.train_jsonl)
        assert_not_sealed_path(args.dev_jsonl)
        # Pass 1: estimate lightweight unigram/bigram counts strictly from train_clean/train.jsonl
        for _, txt in iter_jsonl_docs(args.train_jsonl, max_docs=args.lm_warmup_docs,
                                      hold_modulus=args.hold_modulus,
                                      hold_residue=args.hold_residue):
            lm.observe(txt)
            candidate_pool.observe(txt, rt)
        train_info = export_split(
            "train",
            iter_jsonl_docs(args.train_jsonl, hold_modulus=args.hold_modulus,
                            hold_residue=args.hold_residue),
            rt,
            lm,
            args.out_dir,
            args.shard_size,
            args.max_train_samples,
            args.seed,
            candidate_pool,
        )
        dev_info = export_split(
            "dev_calib",
            iter_jsonl_docs(args.dev_jsonl, hold_modulus=args.hold_modulus,
                            hold_residue=args.hold_residue),
            rt,
            lm,
            args.out_dir,
            args.shard_size,
            args.max_dev_samples,
            args.seed + 1,
            candidate_pool,
        )

    vocab_meta = rt.vocab_metadata()
    vocab_path = os.path.join(args.out_dir, "vocab.json")
    with open(vocab_path, "w", encoding="utf-8") as f:
        json.dump(vocab_meta, f, ensure_ascii=False)

    manifest = {
        "format": "v2_gpu_shards_npz_terminal_utility",
        "quality_schema_version": 2,
        "negative_policy": "observed_same_key_only",
        "candidate_pool_policy": "bounded_deterministic_reservoir",
        "candidate_pool_max_per_len": candidate_pool.max_per_len,
        "lm_policy": "bounded_bigram_table",
        "lm_max_bigrams": lm.max_bigrams,
        "hold_policy": {
            "sha256_doc_id_modulus": args.hold_modulus,
            "excluded_residue": args.hold_residue,
            "enforced_in_iter_jsonl_docs": True,
        },
        "seed": args.seed,
        "synthetic_smoke": args.synthetic_smoke,
        "vocab_size": vocab_meta["vocab_size"],
        "tokenizer_digest_sha256": vocab_meta["tokenizer_digest_sha256"],
        "polyphone_policy": "preserve_all_readings_and_mark_ambiguous_mask",
        "train": train_info,
        "dev_calib": dev_info,
        "elapsed_sec": round(time.time() - t0, 3),
    }
    manifest_path = os.path.join(args.out_dir, "shard_manifest.json")
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2, ensure_ascii=False)

    print(
        f"[export_shards] done in {manifest['elapsed_sec']}s | "
        f"train={train_info['num_samples']} ({train_info['num_shards']} shards), "
        f"dev_calib={dev_info['num_samples']} ({dev_info['num_shards']} shards), "
        f"vocab={vocab_meta['vocab_size']} (polyphones={vocab_meta['polyphone_count']})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
