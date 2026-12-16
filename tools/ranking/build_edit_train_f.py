#!/usr/bin/env python3
"""PI-04B-1:Wave F 编辑专项文本工厂(真右文反事实对 + 普通编辑组)。

只读输入
--------
* ``--docs``:严格隔离的连续文档 ``context_corpus_v1/edit_train.jsonl.gz``
  (PI-05B,500 万字);可选 ``--extra-docs`` 并入 PI-05D 的 ``edit_extra.jsonl.gz``。
* ``crates/dict/data/readings.tsv``:单字读音表(与引擎同源)。
* ``data/main.pyd3``:生产词典词频,只用于判断多字 gold 是不是真实词/词串
  (词频够高,或在最优分词里落在词边界上)。不写回、不改词典。
* ``--exclude-edit``:E/H/J/v2-dev/v3-dev。只用它们的 ``(left, gold, right)``
  三元组和 16-gram 做排除;不打开任何 test 盲测集,不读个人记忆目录。

产出(默认 ``~/.cache/lueying-train/wave_f_edit/raw``)
----------------------------------------------------
``cases_{split}.jsonl.gz``         普通组 + 反事实两侧,可直接喂 edit_pool_f
``normal_{split}.jsonl.gz``        普通组单独一份
``pairs_{split}.jsonl.gz``         反事实对整对一条(便于 04B-2 配对采样)
``manifest.json`` / ``stats.json`` 结构、哈希、门禁、缺口倍数
``splits.jsonl.gz``                document_id -> split / cluster
``audit_200_pairs.tsv``            200 对自动质检 + 人工复核用表

四个内部分片按 **文档 / 会话 / 近重复簇** 严格互斥,默认 ``70/10/15/5``:
``model_train / calibrate / tree_train / inner_val``。反事实配对只在同片内联结,
跨片按 ``(left, pinyin)`` 严格去重;普通组也做跨片精确去重。

为什么反事实对要过词边界与搭配门
--------------------------------
"同左文、同拼音、不同同音串"如果只按字面频次挖,会大量挖到跨词边界的碎片,
例如 ``世界|里`` 的 ``界里``、``找到|关键`` 的 ``到关``、``我|代数`` 的 ``我代``。
这些串在真实语料里确实出现,但不是一个可编辑的词/词串,右文也谈不上消歧。
因此多字 gold 必须满足下面任一条件:

* 生产词典词频 >= ``--lex-strong``(当前 5000),或
* 在按词频最优分词的词边界上(分词只用 <=3 字的词条,避免超长短语把真词吞掉)。

单字 gold 不做词表门(汉语单字本身就是可编辑单位),只用左右搭配粘连度过滤
"两边都被更长词吸住"的偶发位置(例如 ``世界`` 里的 ``界`` + ``里面`` 里的 ``里``)。

右文消歧门:两侧的 ``gold + right[0..2]`` 三元组支持度必须严格高于交换 gold 后
的支持度,且每侧自身支持度 >= ``--min-own-support``。右文必须是原文真实续接。

反事实对分两层:``hot``(首字与右文搭配高频)与 ``normal``。左文覆盖 2/3/4/5-8
字,gold 覆盖 1/2/3/4 字。普通组按替换/插入/句首 45/30/25,拼写全拼/混拼/模糊
50/30/20;替换组另含 20% "合理保留原词"样例,且原选中文字绝不写进右文,
intent 只有 ``replace_selection`` / ``insert``,不编码答案。

``--attempts`` 的口径:一个 attempt = 一次普通组槽位构造尝试(槽位按稳定哈希
排序后依次消费)。120000 约产出 5-6 万普通组(其中 model_train 约 4 万)。
反事实挖掘是确定性全扫,不走 attempt 预算,单独汇报扫描/联结计数。

用法
----
    python3 tools/ranking/build_edit_train_f.py \
      --docs ~/.cache/lueying-train/context_corpus_v1/edit_train.jsonl.gz \
      --exclude-edit ~/.cache/lueying-train/edit_dev_v2/edit_dev_v2.tsv \
        ~/.cache/lueying-train/phase8_v4_full/phase8_holdout_edit_cases.tsv \
        ~/.cache/lueying-train/phase8_v3_kd/phase8_val_cases.tsv \
        dicts/eval-v2-dev.tsv dicts/eval-v3-dev.tsv \
      --split 70,10,15,5 --attempts 120000 --left 2,3,4,8 --right 3,24 \
      --seed 20261215 --out ~/.cache/lueying-train/wave_f_edit/raw
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import math
import os
import sys
import time
import zlib
from collections import Counter, defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CACHE = Path.home() / ".cache/lueying-train"
READINGS = ROOT / "crates/dict/data/readings.tsv"
LEXICON = ROOT / "data/main.pyd3"
LEXICON_FALLBACK = ROOT / "data/main.pyd4"
DEFAULT_OUT = CACHE / "wave_f_edit/raw"
DEFAULT_AUDIT_OUT = Path("/tmp/lueying-pi04b1-text-out/audit_200_pairs.tsv")

SENT_END = set("。！？；;!?…\n\r")
HAN_MIN, HAN_MAX = 0x4E00, 0x9FFF
SCHEMA = "lueying-edit-draft-f/1"
WORD_PENALTY = 2.2
GROUP_PAIR_CAP = 256
NEAR_DUP_THRESHOLD = 6
NEAR_DUP_K = 16
NEAR_DUP_STRIDE = 2

# 模糊音:只做真实输入里会出现的几组(与 build_edit_dev.py 同源)。
FUZZY = [
    ("zh", "z"), ("ch", "c"), ("sh", "s"),
    ("ing", "in"), ("eng", "en"), ("ang", "an"),
    ("n", "l"), ("r", "l"),
]

# 反事实桶配额:先保覆盖,再用水的办法把富余分给供给大的桶。
GOLD_SHARE = {1: 0.30, 2: 0.40, 3: 0.20, 4: 0.10}
LEFT_SHARE = {2: 0.20, 3: 0.25, 4: 0.20, "5-8": 0.35}
TASK_SHARE = {"selection_replace": 0.45, "mid_sentence_insert": 0.30, "sentence_start_fill": 0.25}
SPELL_SHARE = {"full": 0.50, "mixed": 0.30, "fuzzy": 0.20}
KEEP_SHARE = 0.20
TAG = {"model_train": "mt", "calibrate": "cal", "tree_train": "tr", "inner_val": "iv"}


# ---------------------------------------------------------------- 基础工具


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def is_han(ch: str) -> bool:
    return HAN_MIN <= ord(ch) <= HAN_MAX


def stable_hash(*parts) -> int:
    text = "\x1f".join(str(p) for p in parts)
    return int(hashlib.blake2b(text.encode("utf-8"), digest_size=8).hexdigest(), 16)


def shingle_hash(text: str) -> int:
    blob = text.encode("utf-8")
    return ((zlib.crc32(blob) << 32) ^ zlib.crc32(blob + b"\x01")) & 0x7FFF_FFFF_FFFF_FFFF


def pct(values: list[int], q: float) -> int:
    if not values:
        return 0
    values = sorted(values)
    return values[min(len(values) - 1, max(0, int(len(values) * q)))]


def log(message: str) -> None:
    print(message, file=sys.stderr, flush=True)


# ---------------------------------------------------------------- 读音 / 拼写


def load_readings() -> tuple[dict[str, list[str]], dict[str, list[str]]]:
    every: dict[str, list[str]] = {}
    primary: dict[str, list[str]] = {}
    with READINGS.open("r", encoding="utf-8") as handle:
        for line in handle:
            parts = line.rstrip("\n").split("\t")
            if len(parts) != 3:
                continue
            ch, all_raw, prim_raw = parts
            every[ch] = [r for r in all_raw.split(",") if r]
            primary[ch] = [r for r in prim_raw.split(",") if r]
    return every, primary


def syllable_of(ch: str, every, primary) -> str | None:
    """规范读音;多音字返回 None。"""
    readings = every.get(ch)
    if not readings:
        return None
    if len(set(readings)) != 1:
        return None
    return primary[ch][0] if primary.get(ch) else readings[0]


def monophonic_syllables(span: str, every, primary) -> list[str] | None:
    out = []
    for ch in span:
        syl = syllable_of(ch, every, primary)
        if syl is None:
            return None
        out.append(syl)
    return out


def fuzzy_variant(syllables: list[str], digest: int) -> str | None:
    """与 build_edit_dev.py 同源的模糊音写法(只改一处)。"""
    options = []
    for index, syl in enumerate(syllables):
        for source, target in FUZZY:
            if syl.startswith(source) and len(syl) > len(source):
                options.append((index, source, target))
            elif source in syl and source != "n":
                options.append((index, source, target))
    if not options:
        return None
    index, source, target = options[digest % len(options)]
    changed = syllables[index].replace(source, target, 1)
    if changed == syllables[index]:
        return None
    out = list(syllables)
    out[index] = changed
    return "".join(out)


def mixed_variant(syllables: list[str]) -> str | None:
    """混拼:首音节全拼 + 其余音节首字母。"""
    if len(syllables) < 2:
        return None
    return syllables[0] + "".join(syl[0] for syl in syllables[1:])


def make_spelling(syllables: list[str], kind: str, digest: int) -> str | None:
    full = "".join(syllables)
    if kind == "full":
        return full
    if kind == "mixed":
        return mixed_variant(syllables)
    if kind == "fuzzy":
        return fuzzy_variant(syllables, digest)
    return None


def spelling_ok(input_text: str, syllables: list[str], kind: str, digest: int) -> bool:
    if kind == "full":
        return input_text == "".join(syllables)
    if kind == "mixed":
        return input_text == mixed_variant(syllables)
    if kind == "fuzzy":
        return input_text == fuzzy_variant(syllables, digest)
    return False


# ---------------------------------------------------------------- 文本切分 / 语料


def split_clauses(text: str) -> list[str]:
    out: list[str] = []
    buf: list[str] = []
    for ch in text:
        if ch in SENT_END:
            if buf:
                out.append("".join(buf))
                buf = []
        else:
            buf.append(ch)
    if buf:
        out.append("".join(buf))
    return out


def usable_clause(clause: str) -> bool:
    if len(clause) < 12:
        return False
    if "http" in clause or "www." in clause:
        return False
    if sum(1 for ch in clause if is_han(ch)) < 10:
        return False
    bad = sum(1 for ch in clause if ch.isascii() and not ch.isspace() and not ch.isdigit())
    return bad <= max(1, len(clause) // 20)


def guard_no_blind_or_memory(path: Path) -> None:
    name = path.name
    lowered = str(path).lower()
    if name in ("eval-v2-test.tsv", "eval-v3-test.tsv"):
        raise SystemExit(f"拒绝打开盲测集: {path}")
    if "memory" in lowered or "personal" in lowered:
        raise SystemExit(f"拒绝打开个人记忆目录: {path}")


def load_documents(paths: list[Path]) -> list[dict]:
    docs: list[dict] = []
    seen: set[str] = set()
    for path in paths:
        guard_no_blind_or_memory(path)
        if not path.exists():
            raise SystemExit(f"语料不存在: {path}")
        with gzip.open(path, "rt", encoding="utf-8") as handle:
            for line in handle:
                if not line.strip():
                    continue
                row = json.loads(line)
                text = row.get("text") or ""
                if not text:
                    continue
                doc_id = row.get("document_id") or f"anon:{len(docs)}"
                if doc_id in seen:
                    continue
                seen.add(doc_id)
                docs.append({
                    "document_id": doc_id,
                    "conversation_id": row.get("conversation_id"),
                    "source": row.get("source") or "unknown",
                    "license": row.get("license"),
                    "domain": row.get("domain") or "unknown",
                    "text": text,
                })
    docs.sort(key=lambda d: (d["domain"], d["document_id"]))
    return docs


# ---------------------------------------------------------------- 近重复簇 / 分片


class DSU:
    def __init__(self, n: int):
        self.parent = list(range(n))

    def find(self, x: int) -> int:
        while self.parent[x] != x:
            self.parent[x] = self.parent[self.parent[x]]
            x = self.parent[x]
        return x

    def union(self, a: int, b: int) -> None:
        a, b = self.find(a), self.find(b)
        if a != b:
            self.parent[b] = a


def bottom_k(text: str, k: int = NEAR_DUP_K, stride: int = NEAR_DUP_STRIDE) -> tuple[int, ...]:
    n = len(text)
    if n < 16:
        return ()
    values = {shingle_hash(text[i:i + 16]) for i in range(0, n - 15, stride)}
    if len(values) <= k:
        return tuple(sorted(values))
    return tuple(sorted(values)[:k])


def assign_splits(docs: list[dict], shares: list[tuple[str, float]],
                  forced_links: list[tuple[int, int]] | None = None) -> tuple[list[str], dict]:
    """按文档 / 会话 / 近重复簇分片;返回每篇文档的 split 与诊断。

    ``forced_links`` 是极少量长 gold 反事实对的文档对:先把两篇文档所在簇并起来,
    保证这一对不会因为 70/10/15/5 的簇派发被拆到两个分片。簇仍然整体只进一个分片,
    文档/会话/近重复隔离不变。
    """
    n = len(docs)
    sketches = [bottom_k(doc["text"]) for doc in docs]
    inverted: dict[int, list[int]] = defaultdict(list)
    for index, sketch in enumerate(sketches):
        for value in sketch:
            inverted[value].append(index)
    pair_counts: Counter = Counter()
    hubs = 0
    for ids in inverted.values():
        if len(ids) > GROUP_PAIR_CAP:
            hubs += 1
            continue
        for a in range(len(ids)):
            for b in range(a + 1, len(ids)):
                pair_counts[(ids[a], ids[b])] += 1
    dsu = DSU(n)
    links = 0
    for (a, b), shared in pair_counts.items():
        if shared >= NEAR_DUP_THRESHOLD:
            dsu.union(a, b)
            links += 1
    first_by_conv: dict[str, int] = {}
    for index, doc in enumerate(docs):
        conv = doc.get("conversation_id")
        if not conv:
            continue
        if conv in first_by_conv:
            dsu.union(index, first_by_conv[conv])
        else:
            first_by_conv[conv] = index
    forced = list(forced_links or [])
    for a, b in forced:
        if 0 <= a < n and 0 <= b < n:
            dsu.union(a, b)
    clusters: dict[int, list[int]] = defaultdict(list)
    for index in range(n):
        clusters[dsu.find(index)].append(index)
    total_chars = sum(len(doc["text"]) for doc in docs)
    target = {split: total_chars * share for split, share in shares}
    used = {split: 0 for split, _ in shares}
    split_of = [""] * n
    order = sorted(
        clusters.values(),
        key=lambda members: min(stable_hash(docs[i]["document_id"]) for i in members),
    )
    for members in order:
        chars = sum(len(docs[i]["text"]) for i in members)
        best, best_score = None, -1.0
        for split, _ in shares:
            score = (target[split] - used[split]) / max(target[split], 1.0)
            if score > best_score:
                best_score, best = score, split
        assert best is not None
        for index in members:
            split_of[index] = best
        used[best] += chars
    # 复核:同一会话、同一簇绝不能跨片。
    doc_split = {docs[i]["document_id"]: split_of[i] for i in range(n)}
    conv_split: dict[str, str] = {}
    for index, doc in enumerate(docs):
        conv = doc.get("conversation_id")
        if not conv:
            continue
        prev = conv_split.get(conv)
        if prev is not None and prev != split_of[index]:
            raise SystemExit(f"会话跨片: {conv}")
        conv_split[conv] = split_of[index]
    cluster_split: dict[int, str] = {}
    for members in clusters.values():
        splits = {split_of[i] for i in members}
        if len(splits) != 1:
            raise SystemExit("近重复簇跨片")
        cluster_split[min(members)] = next(iter(splits))
    for index, doc in enumerate(docs):
        doc["split"] = split_of[index]
        doc["cluster_id"] = f"cl-{min(clusters[dsu.find(index)]):06d}"
    report = {
        "docs": n,
        "chars": total_chars,
        "clusters": len(clusters),
        "minhash_links": links,
        "template_hubs": hubs,
        "forced_long_gold_links": len(forced),
        "cluster_sizes": dict(sorted(Counter(len(c) for c in clusters.values()).items())),
        "char_share_target": {s: round(sh, 4) for s, sh in shares},
        "char_share_actual": {
            s: round(used[s] / max(total_chars, 1), 4) for s, _ in shares
        },
        "docs_by_split": dict(Counter(split_of)),
        "chars_by_split": {
            s: sum(len(docs[i]["text"]) for i in range(n) if split_of[i] == s)
            for s, _ in shares
        },
        "cross_split_conversations": 0,
        "cross_split_clusters": 0,
        "doc_split": doc_split,
    }
    return split_of, report


# ---------------------------------------------------------------- 排除索引


def parse_edit_cases(path: Path) -> list[dict]:
    cases = []
    if not path.exists():
        return cases
    with path.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            if not line or line.startswith("#") or line.startswith("name\t"):
                continue
            fields = line.split("\t")
            if len(fields) < 10:
                continue
            cases.append({
                "task": fields[1], "left": fields[3], "right": fields[4],
                "input": fields[5], "gold": fields[7], "replaced": fields[8],
            })
    return cases


def parse_eval_cases(path: Path) -> list[dict]:
    cases = []
    if not path.exists():
        return cases
    with path.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            fields = line.split("\t")
            if len(fields) < 5:
                continue
            # category / source / pinyin / expected / context
            cases.append({
                "task": fields[0], "left": fields[4], "right": "",
                "input": fields[2], "gold": fields[3], "replaced": "",
            })
    return cases


def load_exclusions(paths: list[Path]) -> dict:
    triples: dict[tuple[str, str, str], str] = {}
    golds: dict[str, str] = {}
    grams: dict[int, str] = {}
    per_file = {}
    for path in paths:
        guard_no_blind_or_memory(path)
        if not path.exists():
            per_file[str(path)] = {"available": False}
            continue
        if path.suffix == ".tsv":
            cases = parse_edit_cases(path) if path.name.endswith("cases.tsv") or path.name == "edit_dev_v2.tsv" else parse_eval_cases(path)
            # 10 列与 5 列自动判别:10 列的 task 是任务名,5 列的 task 是 category。
            if cases and cases[0]["task"] in (
                "sentence_start_fill", "mid_sentence_insert", "selection_replace", "counterfactual_right",
            ):
                pass
        else:
            cases = []
        if not cases:
            # 统一再判一次,避免文件名特例漏判。
            cases = parse_edit_cases(path)
            if not cases:
                cases = parse_eval_cases(path)
        triple_hits = 0
        for case in cases:
            triple = (case["left"], case["gold"], case["right"])
            triples.setdefault(triple, path.name)
            golds.setdefault(case["gold"], path.name)
            fields = [case["left"], case["right"], case["gold"],
                      case["left"] + case["gold"] + case["right"]]
            for field in fields:
                if len(field) < 16:
                    continue
                for i in range(len(field) - 15):
                    grams.setdefault(shingle_hash(field[i:i + 16]), path.name)
            triple_hits += 1
        per_file[str(path)] = {
            "available": True,
            "cases": len(cases),
            "sha256": sha256_file(path),
        }
    return {
        "triples": triples,
        "golds": golds,
        "grams": grams,
        "files": per_file,
    }


def case_windows(left: str, gold: str, right: str, selected: str = "") -> list[str]:
    windows = [left[-8:] + gold + right[:8]]
    if selected and selected != gold:
        windows.append(left[-8:] + selected + right[:8])
    return [window for window in windows if len(window) >= 16]


def trim_right(right: str, forbidden, min_len: int = 3) -> str:
    """把右文截到任一 gold/选中串首次出现之前,保证答案不出现在右文。"""
    cut = len(right)
    for needle in forbidden:
        if not needle:
            continue
        pos = right.find(needle)
        if pos >= 0:
            cut = min(cut, pos)
    right = right[:cut]
    return right if len(right) >= min_len else ""


def exclusion_hit(row: dict, exclude: dict) -> list[str]:
    reasons = []
    triple = (row["left"], row["gold"], row["right"])
    if triple in exclude["triples"]:
        reasons.append(f"triple:{exclude['triples'][triple]}")
    for window in case_windows(row["left"], row["gold"], row["right"], row.get("selected", "")):
        for i in range(len(window) - 15):
            source = exclude["grams"].get(shingle_hash(window[i:i + 16]))
            if source:
                reasons.append(f"16gram:{source}")
                break
        if reasons:
            break
    return reasons


# ---------------------------------------------------------------- n-gram 统计


class NgramStats:
    def __init__(self, docs: list[dict]):
        self.charf: Counter = Counter()
        self.big: Counter = Counter()
        self.tri: Counter = Counter()
        for doc in docs:
            text = doc["text"]
            for ch in text:
                if is_han(ch):
                    self.charf[ch] += 1
            n = len(text)
            for i in range(n - 1):
                window = text[i:i + 2]
                if is_han(window[0]) and is_han(window[1]):
                    self.big[window] += 1
            for i in range(n - 2):
                window = text[i:i + 3]
                if is_han(window[0]) and is_han(window[1]) and is_han(window[2]):
                    self.tri[window] += 1

    def unit_freq(self, gold: str) -> int:
        n = len(gold)
        if n == 1:
            return self.charf.get(gold, 0)
        if n == 2:
            return self.big.get(gold, 0)
        if n == 3:
            return self.tri.get(gold, 0)
        return min(self.tri.get(gold[:3], 0), self.tri.get(gold[-3:], 0))

    def unit_ok(self, gold: str, min2: int = 3, min3: int = 2, min1: int = 5) -> bool:
        n = len(gold)
        if n == 1:
            return self.charf.get(gold, 0) >= min1
        if n == 2:
            return self.big.get(gold, 0) >= min2
        if n == 3:
            return self.tri.get(gold, 0) >= min3
        return (self.tri.get(gold[:3], 0) >= min3
                and self.tri.get(gold[-3:], 0) >= min3)

    def support(self, gold: str, right: str) -> int:
        """gold 与右文交界的三角支持度(最多两个三元组)。"""
        seq = gold + right
        total = 0
        for i in range(max(0, len(gold) - 2), len(gold)):
            total += self.tri.get(seq[i:i + 3], 0)
        return total

    def first_colloc(self, gold: str, right: str) -> int:
        """首字与右文首字的搭配频次,用于 hot / normal 分层。"""
        if not right:
            return 0
        if len(gold) >= 2:
            return self.tri.get(gold[:2] + right[0], 0)
        return self.big.get(gold + right[0], 0)

    def boundary_ok(self, gold: str, left: str, right: str) -> bool:
        """拒绝两边都被更长词吸住的跨边界碎片。

        多字:左右各一个 2 元扩展都远超 gold 自身频次 => 像 ``界里``/``到关``。
        单字:左右 2 元频次都超过字频的 30% => 像 ``世界`` 里的 ``界``。
        """
        if not left or not right:
            return True
        n = len(gold)
        unit = self.unit_freq(gold)
        left_ext = self.big.get(left[-1] + gold[0], 0)
        right_ext = self.big.get(gold[-1] + right[0], 0)
        if n == 1:
            return not (left_ext > max(8, 0.30 * unit)
                        and right_ext > max(8, 0.30 * unit))
        floor = 3 if n < 4 else 20
        return not (left_ext > max(floor, 4 * unit)
                    and right_ext > max(floor, 4 * unit))


# ---------------------------------------------------------------- 词表 / 分词边界


class Lexicon:
    """生产词典的最小只读封装:词频 + <=3 字最优分词边界。"""

    def __init__(self, path: Path | None, strong: int = 5000):
        self.path = path
        self.strong = strong
        self.freq: dict[str, int] = {}
        self.total = 0
        self.available = False
        if path is None or not path.exists():
            return
        sys.path.insert(0, str(ROOT / "dict/scripts"))
        try:
            from dump_pyd import load3, load4  # type: ignore
        except Exception as exc:  # pragma: no cover - 只在词典缺失/损坏时
            log(f"[lex] 无法导入词典读取器: {exc}")
            return
        try:
            if path.suffix == ".pyd3":
                entries = load3(path.read_bytes())
            else:
                entries = load4(path.read_bytes())
            for _key, word, freq in entries:
                if freq > self.freq.get(word, 0):
                    self.freq[word] = freq
            self.total = sum(self.freq.values())
            self.available = bool(self.freq)
        except Exception as exc:  # pragma: no cover
            log(f"[lex] 词典读取失败: {exc}")

    def freq_of(self, word: str) -> int:
        return self.freq.get(word, 0)

    def boundaries(self, clause: str, max_len: int = 3) -> bytearray:
        """每个位置的词边界位图;>3 字词条不参与,避免超长短语吞掉真词。"""
        n = len(clause)
        mask = bytearray(n + 1)
        i = 0
        while i < n:
            if not is_han(clause[i]):
                mask[i] = 1
                mask[i + 1] = 1
                i += 1
                continue
            j = i
            while j < n and is_han(clause[j]):
                j += 1
            run = clause[i:j]
            m = len(run)
            neg = -1e18
            score = [neg] * (m + 1)
            back = [0] * (m + 1)
            score[0] = 0.0
            for a in range(m):
                if score[a] <= neg:
                    continue
                for b in range(a + 1, min(m, a + max_len) + 1):
                    freq = self.freq.get(run[a:b], 0)
                    if not freq:
                        continue
                    cand = score[a] + math.log(freq / self.total) - WORD_PENALTY
                    if cand > score[b]:
                        score[b] = cand
                        back[b] = a
            if score[m] <= neg:
                for a in range(m):
                    mask[i + a] = 1
                    mask[i + a + 1] = 1
            else:
                b = m
                while b > 0:
                    a = back[b] or b - 1
                    mask[i + a] = 1
                    mask[i + b] = 1
                    b = a
            i = j
        return mask

    def lex_ok(self, gold: str, mask: bytearray | None, start: int, end: int,
               strong: int | None = None) -> bool:
        if len(gold) == 1:
            return True
        if self.freq_of(gold) >= (self.strong if strong is None else strong):
            return True
        if mask is None:
            return self.freq_of(gold) > 0
        return bool(mask[start] and mask[end])


# ---------------------------------------------------------------- 稀有长 gold 分片约束


def find_rare_pair_links(docs, stats: NgramStats, lexicon: Lexicon, args,
                         every, primary) -> list[dict]:
    """找出可用的 3/4 字反事实对,并返回需要并簇的文档对。

    3/4 字同音词在 500 万字里本来就少;如果两条真实出现被 70/10/15/5 分到
    不同片,这一对就永远无法在同一分片内联结。这里只对 **稀有长 gold** 做一次
    预扫:把可用对的文档簇并起来,后续分片仍然整簇派发,不破坏隔离。
    """
    if args.max_rare_links <= 0:
        return []
    clauses = []
    for doc_index, doc in enumerate(docs):
        for ci, clause in enumerate(split_clauses(doc["text"])):
            if usable_clause(clause):
                clauses.append((doc_index, ci, clause))
    index: dict[tuple[str, str], dict[str, list[tuple]]] = {}
    bounds_cache: dict[int, bytearray] = {}
    for gold_len in (3, 4):
        for left_len in args.left_lengths:
            for clause_index, (doc_index, ci, clause) in enumerate(clauses):
                mask = None
                if lexicon.available:
                    mask = bounds_cache.get(clause_index)
                    if mask is None:
                        mask = lexicon.boundaries(clause)
                        bounds_cache[clause_index] = mask
                n = len(clause)
                for start in range(left_len, n - 3):
                    end = start + gold_len
                    if end + 3 > n:
                        continue
                    gold = clause[start:end]
                    if not all(is_han(ch) for ch in gold):
                        continue
                    syllables = monophonic_syllables(gold, every, primary)
                    if syllables is None:
                        continue
                    left = clause[start - left_len:start]
                    if not all(is_han(ch) for ch in left):
                        continue
                    right = clause[end:min(n, end + args.max_right)]
                    if len(right) < args.min_right or not is_han(right[0]):
                        continue
                    if not stats.unit_ok(gold):
                        continue
                    if not stats.boundary_ok(gold, left, right):
                        continue
                    if lexicon.available and not lexicon.lex_ok(gold, mask, start, end):
                        continue
                    key = (left, "".join(syllables))
                    golds = index.setdefault(key, {})
                    bucket = golds.setdefault(gold, [])
                    entry = (stats.support(gold, right), right, doc_index, ci, start, end)
                    if len(bucket) < args.max_rights_long:
                        bucket.append(entry)
                    else:
                        weakest = min(range(len(bucket)), key=lambda i: bucket[i][0])
                        if entry[0] > bucket[weakest][0]:
                            bucket[weakest] = entry
    links = []
    for key, golds in index.items():
        left, _pinyin = key
        names = list(golds)
        best = None
        for i in range(len(names)):
            for j in range(i + 1, len(names)):
                ga, gb = names[i], names[j]
                if ga == gb:
                    continue
                for ea in golds[ga]:
                    for eb in golds[gb]:
                        _sa, ra, da, ca, sa_start, sa_end = ea
                        _sb, rb, db, cb, sb_start, sb_end = eb
                        if da == db:
                            continue
                        if ga in left or gb in left:
                            continue
                        ra = trim_right(ra, (ga, gb), args.min_right)
                        rb = trim_right(rb, (ga, gb), args.min_right)
                        if not ra or not rb or ra == rb:
                            continue
                        saa = stats.support(ga, ra)
                        sbb = stats.support(gb, rb)
                        sab = stats.support(ga, rb)
                        sba = stats.support(gb, ra)
                        if saa <= sba or sbb <= sab:
                            continue
                        if min(saa, sbb) < args.min_own_support:
                            continue
                        if not stats.boundary_ok(ga, left, ra) or not stats.boundary_ok(gb, left, rb):
                            continue
                        score = (
                            min(saa - sba, sbb - sab),
                            min(saa, sbb),
                            min(stats.unit_freq(ga), stats.unit_freq(gb)),
                            stable_hash(left, ga, gb) % 1000,
                        )
                        if best is None or score > best[0]:
                            best = (score, da, db, ga, gb)
        if best is not None:
            links.append({
                "left": left,
                "pinyin": key[1],
                "doc_a": best[1],
                "doc_b": best[2],
                "gold_a": best[3],
                "gold_b": best[4],
                "score": best[0],
            })
    links.sort(key=lambda item: (-item["score"][0], -item["score"][1],
                                 stable_hash(args.seed, "rare", item["left"],
                                             item["gold_a"], item["gold_b"])))
    used: set[int] = set()
    kept = []
    for link in links:
        a, b = link["doc_a"], link["doc_b"]
        if a in used or b in used:
            continue
        used.add(a)
        used.add(b)
        kept.append(link)
        if len(kept) >= args.max_rare_links:
            break
    if kept:
        log(f"[cf-rare] 3/4 字跨文档可用对 {len(links)}，并簇约束 {len(kept)}")
        for link in kept:
            log(f"[cf-rare] {link['left']}|{link['pinyin']} "
                f"{link['gold_a']}/{link['gold_b']} docs={link['doc_a']},{link['doc_b']}")
    return kept


# ---------------------------------------------------------------- 反事实配对


class CounterfactualBuilder:
    MAX_RIGHTS = 3
    MAX_GOLDS = 10

    def __init__(self, docs, clauses, stats: NgramStats, lexicon: Lexicon, args, exclude,
                 every, primary):
        self.docs = docs
        self.clauses = clauses
        self.stats = stats
        self.lexicon = lexicon
        self.args = args
        self.exclude = exclude
        self.every = every
        self.primary = primary
        self.bounds_cache: dict[int, bytearray] = {}
        self.current_max_rights = 3
        self.scan_entries = 0
        self.scan_keys = 0
        self.link_candidates = 0
        self.pairs_by_key: dict[tuple[str, str], dict[str, dict]] = {}
        self.dropped = Counter()

    def entry_key(self, left: str, pinyin: str) -> tuple[str, str]:
        return (left, pinyin)

    def clause_bounds(self, clause_index: int) -> bytearray:
        mask = self.bounds_cache.get(clause_index)
        if mask is None:
            mask = self.lexicon.boundaries(self.clauses[clause_index][2])
            self.bounds_cache[clause_index] = mask
        return mask

    def add_entry(self, group: dict, gold: str, entry: tuple) -> None:
        bucket = group.get(gold)
        if bucket is None:
            if len(group) >= self.MAX_GOLDS:
                # 换掉当前最弱的 gold
                weakest = min(group, key=lambda g: max(e[0] for e in group[g]))
                if entry[0] <= max(e[0] for e in group[weakest]):
                    return
                group.pop(weakest)
            bucket = group[gold] = []
        if len(bucket) < self.current_max_rights:
            bucket.append(entry)
        else:
            weakest = min(range(len(bucket)), key=lambda i: bucket[i][0])
            if entry[0] > bucket[weakest][0]:
                bucket[weakest] = entry

    def scan(self) -> None:
        stats = self.stats
        every, primary = self.every, self.primary
        clauses = self.clauses
        gold_lens = range(1, 5)
        for gold_len in gold_lens:
            self.current_max_rights = self.args.max_rights_short if gold_len <= 2 else self.args.max_rights_long
            for left_len in self.args.left_lengths:
                index: dict[tuple[str, str], dict[str, dict[str, list[tuple]]]] = {}
                for clause_index, (doc_index, ci, clause) in enumerate(clauses):
                    doc = self.docs[doc_index]
                    split = doc["split"]
                    n = len(clause)
                    mask = None
                    if gold_len > 1 and self.lexicon.available:
                        mask = self.clause_bounds(clause_index)
                    for start in range(left_len, n - 3):
                        end = start + gold_len
                        if end + 3 > n:
                            continue
                        gold = clause[start:end]
                        if not all(is_han(ch) for ch in gold):
                            continue
                        syllables = monophonic_syllables(gold, every, primary)
                        if syllables is None:
                            continue
                        left = clause[start - left_len:start]
                        if not all(is_han(ch) for ch in left):
                            continue
                        right = clause[end:min(n, end + self.args.max_right)]
                        if len(right) < 3 or not is_han(right[0]):
                            continue
                        if not stats.unit_ok(gold):
                            continue
                        if not stats.boundary_ok(gold, left, right):
                            continue
                        if gold_len > 1 and self.lexicon.available and not self.lexicon.lex_ok(
                            gold, mask, start, end
                        ):
                            continue
                        pinyin = "".join(syllables)
                        key = self.entry_key(left, pinyin)
                        group = index.get(key)
                        if group is None:
                            group = index[key] = {}
                        gold_group = group.get(split)
                        if gold_group is None:
                            gold_group = group[split] = {}
                        support = stats.support(gold, right)
                        entry = (support, right, doc_index, ci, start, end, clause_index)
                        self.add_entry(gold_group, gold, entry)
                        self.scan_entries += 1
                self.link_pairs(index, gold_len, left_len)
                self.scan_keys += len(index)
                log(f"[cf] gl={gold_len} ll={left_len} keys={len(index)} "
                    f"entries={self.scan_entries}")

    def link_pairs(self, index, gold_len: int, left_len: int) -> None:
        stats = self.stats
        for (left, pinyin), by_split in index.items():
            for split, golds in by_split.items():
                best = None
                gold_names = list(golds)
                for i in range(len(gold_names)):
                    for j in range(i + 1, len(gold_names)):
                        ga, gb = gold_names[i], gold_names[j]
                        if ga == gb:
                            continue
                        for ea in golds[ga]:
                            for eb in golds[gb]:
                                self.link_candidates += 1
                                _sa, ra, da, ca, sa_start, sa_end, ga_clause = ea
                                _sb, rb, db, cb, sb_start, sb_end, gb_clause = eb
                                if ra == rb:
                                    continue
                                if ga in left or gb in left:
                                    continue
                                ra = trim_right(ra, (ga, gb), self.args.min_right)
                                rb = trim_right(rb, (ga, gb), self.args.min_right)
                                if not ra or not rb or ra == rb:
                                    continue
                                if ga in rb or gb in ra:
                                    continue
                                saa = stats.support(ga, ra)
                                sbb = stats.support(gb, rb)
                                sab = stats.support(ga, rb)
                                sba = stats.support(gb, ra)
                                if saa <= sba or sbb <= sab:
                                    continue
                                if min(saa, sbb) < self.args.min_own_support:
                                    continue
                                if not stats.boundary_ok(ga, left, ra):
                                    continue
                                if not stats.boundary_ok(gb, left, rb):
                                    continue
                                if not stats.unit_ok(ga) or not stats.unit_ok(gb):
                                    continue
                                tier = self.tier(ga, gb, ra, rb)
                                score = (
                                    int(da != db),
                                    min(saa - sba, sbb - sab),
                                    min(saa, sbb),
                                    min(stats.unit_freq(ga), stats.unit_freq(gb)),
                                    stable_hash(left, pinyin, ga, gb, ra, rb) % 1000,
                                )
                                if best is None or score > best[0]:
                                    best = (
                                        score, ga, ra, da, ca, sa_start, sa_end, ga_clause,
                                        gb, rb, db, cb, sb_start, sb_end, gb_clause,
                                        saa, sab, sbb, sba, tier,
                                    )
                if best is not None:
                    key = (left, pinyin)
                    record = self.pairs_by_key.setdefault(key, {})
                    record[split] = {
                        "left": left, "pinyin": pinyin,
                        "gold_a": best[1], "right_a": best[2], "doc_a": best[3],
                        "clause_a": best[4], "start_a": best[5], "end_a": best[6],
                        "clause_global_a": best[7],
                        "gold_b": best[8], "right_b": best[9], "doc_b": best[10],
                        "clause_b": best[11], "start_b": best[12], "end_b": best[13],
                        "clause_global_b": best[14],
                        "support_aa": best[15], "support_ab": best[16],
                        "support_bb": best[17], "support_ba": best[18],
                        "tier": best[19], "left_len": left_len, "gold_len": gold_len,
                        "score": best[0],
                    }

    def tier(self, ga: str, gb: str, ra: str, rb: str) -> str:
        hot = min(self.stats.first_colloc(ga, ra), self.stats.first_colloc(gb, rb))
        return "hot" if hot >= self.args.hot_colloc else "normal"

    # -- 选择 ---------------------------------------------------------
    def select(self) -> dict[str, list[dict]]:
        args = self.args
        shares = args.split_shares
        available = {split: {} for split, _ in shares}
        contested = []
        for key, by_split in self.pairs_by_key.items():
            splits = list(by_split)
            if len(splits) == 1:
                available[splits[0]][key] = by_split[splits[0]]
            else:
                contested.append((key, by_split))
        desired_total = min(sum(len(v) for v in available.values()) + len(contested),
                            args.max_pairs)
        share_map = dict(shares)
        targets = {split: desired_total * share_map[split] for split, _ in shares}
        # 硬下限只用于分派 contested key,不虚构供给。
        targets["model_train"] = max(targets["model_train"], min(args.model_train_min, desired_total))
        targets["inner_val"] = max(targets["inner_val"], min(args.inner_val_min, desired_total))
        assigned = {split: dict(v) for split, v in available.items()}
        for key, by_split in sorted(
            contested, key=lambda item: stable_hash(args.seed, "cf-link", item[0][0], item[0][1])
        ):
            best_split, best_score = None, -1e18
            for split in by_split:
                ratio = (targets[split] - len(assigned[split])) / max(targets[split], 1.0)
                if ratio > best_score:
                    best_score, best_split = ratio, split
            if best_split is not None:
                assigned[best_split][key] = by_split[best_split]

        final: dict[str, list[dict]] = {}
        for split, _ in shares:
            cands = list(assigned[split].values())
            final[split] = self.pick_balanced(cands, int(round(targets[split])))
        # 同一组 gold/右文换左文不算独立对;全局去重,保留先选中的高质量对。
        seen: set[tuple] = set()
        for split, _ in shares:
            kept = []
            for cand in final[split]:
                signature = (min(cand["gold_a"], cand["gold_b"]), max(cand["gold_a"], cand["gold_b"]),
                             min(cand["right_a"], cand["right_b"]), max(cand["right_a"], cand["right_b"]))
                if signature in seen:
                    continue
                seen.add(signature)
                kept.append(cand)
            final[split] = kept
        return final

    def pick_balanced(self, candidates: list[dict], target: int) -> list[dict]:
        if not candidates:
            return []
        target = min(target, len(candidates))
        cells: dict[tuple[int, str], list[dict]] = defaultdict(list)
        for cand in candidates:
            left_bucket = "5-8" if cand["left_len"] >= 5 else str(cand["left_len"])
            cells[(cand["gold_len"], left_bucket)].append(cand)
        cell_share = {}
        for gl in GOLD_SHARE:
            for lb in LEFT_SHARE:
                cell_share[(gl, lb)] = GOLD_SHARE[gl] * LEFT_SHARE[lb]
        total_share = sum(cell_share.values())
        cell_share = {key: value / total_share for key, value in cell_share.items()}
        alloc = water_fill(
            {key: len(cands) for key, cands in cells.items()},
            {key: target * cell_share.get(key, 0.0) for key in cells},
        )
        # 至少覆盖有供给的桶。
        for key, cands in cells.items():
            if cands and alloc.get(key, 0) == 0:
                alloc[key] = min(len(cands), 1)
        selected: list[dict] = []
        used_left: Counter = Counter()
        used_gold: Counter = Counter()
        for key in sorted(cells):
            cands = sorted(cells[key], key=lambda c: (-c["score"][1], -c["score"][2],
                                                      stable_hash(self.args.seed, c["left"],
                                                                  c["pinyin"], c["gold_a"], c["gold_b"])))
            hot = [c for c in cands if c["tier"] == "hot"]
            normal = [c for c in cands if c["tier"] != "hot"]
            want = alloc.get(key, 0)
            want_hot = min(len(hot), round(want * 0.5))
            want_normal = min(len(normal), want - want_hot)
            take = hot[:want_hot] + normal[:want_normal]
            if len(take) < want:
                rest = [c for c in cands if c not in take]
                take += rest[:want - len(take)]
            for cand in take:
                if used_left[cand["left"]] >= self.args.max_pairs_per_left:
                    continue
                if used_gold[cand["gold_a"]] >= self.args.max_pairs_per_gold:
                    continue
                if used_gold[cand["gold_b"]] >= self.args.max_pairs_per_gold:
                    continue
                selected.append(cand)
                used_left[cand["left"]] += 1
                used_gold[cand["gold_a"]] += 1
                used_gold[cand["gold_b"]] += 1
        if len(selected) < target:
            seen = {(c["left"], c["pinyin"]) for c in selected}
            rest = sorted(
                [c for c in candidates if (c["left"], c["pinyin"]) not in seen],
                key=lambda c: (-c["score"][1], -c["score"][2],
                               stable_hash(self.args.seed, c["left"], c["pinyin"],
                                           c["gold_a"], c["gold_b"])),
            )
            for cand in rest:
                if len(selected) >= target:
                    break
                if used_left[cand["left"]] >= self.args.max_pairs_per_left + 1:
                    continue
                if used_gold[cand["gold_a"]] >= self.args.max_pairs_per_gold + 1:
                    continue
                if used_gold[cand["gold_b"]] >= self.args.max_pairs_per_gold + 1:
                    continue
                selected.append(cand)
                used_left[cand["left"]] += 1
                used_gold[cand["gold_a"]] += 1
                used_gold[cand["gold_b"]] += 1
        selected.sort(key=lambda c: stable_hash(self.args.seed, c["left"], c["pinyin"],
                                                c["gold_a"], c["gold_b"]))
        return selected


def water_fill(avail: dict, desired: dict) -> dict:
    """按额度分水:先满足每个桶的期望值,不足的桶全拿,富余按容量回填。"""
    target = min(sum(avail.values()), int(round(sum(max(0.0, d) for d in desired.values()))))
    alloc = {key: min(avail[key], int(max(0.0, desired.get(key, 0.0)))) for key in avail}
    while sum(alloc.values()) > target:
        key = max(alloc, key=lambda item: alloc[item])
        alloc[key] -= 1
    while sum(alloc.values()) < target:
        caps = {key: avail[key] - alloc[key] for key in avail if avail[key] > alloc[key]}
        if not caps:
            break
        progressed = False
        for key in sorted(caps, key=lambda item: (-caps[item], stable_hash(item))):
            if sum(alloc.values()) >= target:
                break
            alloc[key] += 1
            progressed = True
        if not progressed:
            break
    return alloc


# ---------------------------------------------------------------- 普通编辑组


class NormalBuilder:
    def __init__(self, docs, clauses, stats: NgramStats, lexicon: Lexicon, args, exclude,
                 every, primary):
        self.docs = docs
        self.clauses = clauses
        self.stats = stats
        self.lexicon = lexicon
        self.args = args
        self.exclude = exclude
        self.every = every
        self.primary = primary
        self.by_syllable = self.build_by_syllable()
        self.bounds_cache: dict[int, bytearray] = {}
        self.rows: dict[str, list[dict]] = {split: [] for split, _ in args.split_shares}
        self.cells: dict[str, dict[tuple[str, str, str], int]] = {}
        self.doc_use: Counter = Counter()
        self.doc_task_use: Counter = Counter()
        self.signatures: dict[str, set] = {split: set() for split, _ in args.split_shares}
        self.left_keys: dict[str, set] = {split: set() for split, _ in args.split_shares}
        self.attempts = 0
        self.cell_tries = 0
        self.failures = Counter()
        self.spelling_fallback = Counter()

    def build_by_syllable(self) -> dict[str, list[tuple[int, str]]]:
        every = self.every
        out: dict[str, list[tuple[int, str]]] = defaultdict(list)
        for ch, readings in every.items():
            for syl in set(readings):
                out[syl].append((self.stats.charf.get(ch, 0), ch))
        for syl in out:
            out[syl].sort(reverse=True)
        return out

    def init_cells(self) -> None:
        # 普通组预算按“下游用途”分配,而不是机械照抄字符比:
        # model_train 必须冲 4 万独立组;calibrate/tree/inner 只需各自拟合/验收够用。
        # 数据分片本身仍是 70/10/15/5(见 split_report)。
        rates = {
            "model_train": 0.336,
            "calibrate": 0.0375,
            "tree_train": 0.0567,
            "inner_val": 0.0183,
        }
        counts = {split: int(round(self.args.attempts * rates[split]))
                  for split, _ in self.args.split_shares}
        for split, _ in self.args.split_shares:
            cells = {}
            for task, task_share in TASK_SHARE.items():
                task_total = int(round(counts[split] * task_share))
                for spelling, spell_share in SPELL_SHARE.items():
                    cell = int(round(task_total * spell_share))
                    if task == "selection_replace":
                        cells[(task, spelling, "keep")] = int(round(cell * KEEP_SHARE))
                        cells[(task, spelling, "fix")] = cell - cells[(task, spelling, "keep")]
                    else:
                        cells[(task, spelling, "none")] = cell
            self.cells[split] = cells

    def remaining(self, split: str) -> int:
        return sum(self.cells[split].values())

    def candidate_cells(self, split: str, allow_start: bool) -> list[tuple[str, str, str]]:
        total = max(1, sum(self.cells[split].values()))
        cells = []
        for (task, spelling, mode), left in self.cells[split].items():
            if left <= 0:
                continue
            if task == "sentence_start_fill" and not allow_start:
                continue
            if task != "sentence_start_fill" and allow_start:
                continue
            cells.append((left / total, task, spelling, mode))
        cells.sort(reverse=True)
        return [(task, spelling, mode) for _ratio, task, spelling, mode in cells]

    def span_valid(self, clause: str, start: int, end: int) -> bool:
        if start < 0 or end + 3 > len(clause):
            return False
        gold = clause[start:end]
        if len(gold) < 2 or not all(is_han(ch) for ch in gold):
            return False
        if len(set(gold)) == 1:
            return False
        if not self.stats.unit_ok(gold):
            return False
        if min(self.stats.charf.get(ch, 0) for ch in gold) < self.args.min_char_freq:
            return False
        if monophonic_syllables(gold, self.every, self.primary) is None:
            return False
        return True

    def build_slots(self, split: str) -> list[tuple]:
        slots = []
        for clause_index, (doc_index, ci, clause) in enumerate(self.clauses):
            doc = self.docs[doc_index]
            if doc["split"] != split:
                continue
            n = len(clause)
            if n < 12:
                continue
            # 句首槽:只从句首真实汉字串里取。
            for gold_len in range(2, 7):
                if self.span_valid(clause, 0, gold_len):
                    slots.append((stable_hash(self.args.seed, "slot-s", doc["document_id"],
                                              ci, gold_len), clause_index, 0, gold_len))
            # 句中槽:先选少量汉字起点,再枚举通过词/读音门的 gold 长度。
            starts = [s for s in range(2, n - 4) if is_han(clause[s]) and is_han(clause[s + 1])]
            starts.sort(key=lambda s: stable_hash(self.args.seed, "slot-start",
                                                   doc["document_id"], ci, s))
            for start in starts[:self.args.slots_per_clause]:
                for gold_len in range(2, 7):
                    if self.span_valid(clause, start, start + gold_len):
                        slots.append((stable_hash(self.args.seed, "slot", doc["document_id"],
                                                  ci, start, gold_len), clause_index,
                                      start, gold_len))
        # 句首槽先处理:句首只能从 offset=0 取,供给天然比句中少;先把它填满,
        # 再用剩余 attempt 做插入/替换,避免句首 25% 配额被句中槽位挤掉。
        slots.sort(key=lambda item: (item[2] != 0, item[0]))
        return slots

    def run(self) -> None:
        self.init_cells()
        # 先跑小分片,把全局 attempt 余量留给 model_train,避免它在 70% 硬帽处
        # 因后续分片没用完预算而少收组。各分片仍是独立哈希槽位,处理顺序不改变样本。
        order = sorted(self.args.split_shares, key=lambda item: item[1])
        for split, share in order:
            if split == "model_train":
                cap = max(1, self.args.attempts - self.attempts)
            else:
                cap = max(1, int(round(self.args.attempts * share)))
            local_attempts = 0
            slots = self.build_slots(split)
            for _h, clause_index, start, preferred_len in slots:
                if local_attempts >= cap:
                    break
                if self.remaining(split) <= 0:
                    break
                allow_start = (start == 0)
                if not any(
                    value > 0
                    for (task, _spelling, _mode), value in self.cells[split].items()
                    if (task == "sentence_start_fill") == allow_start
                ):
                    continue
                if self.doc_use[self.docs[self.clauses[clause_index][0]]["document_id"]] >= self.args.per_doc_cap:
                    continue
                # 一个 attempt = 一个槽位;槽位内最多试 cells_per_slot 个任务/拼写格子。
                local_attempts += 1
                self.attempts += 1
                chosen = None
                for task, spelling, mode in self.candidate_cells(split, allow_start=allow_start)[:self.args.cells_per_slot]:
                    self.cell_tries += 1
                    row = self.try_case(split, clause_index, start, task, spelling, mode, preferred_len)
                    if row is None:
                        self.failures[(task, spelling, mode)] += 1
                        continue
                    chosen = (task, spelling, mode)
                    self.cells[split][chosen] -= 1
                    self.rows[split].append(row)
                    break
                if chosen is None:
                    continue
            log(f"[normal] {split} rows={len(self.rows[split])} "
                f"remaining={self.remaining(split)} attempts={local_attempts}")

    def try_case(self, split, clause_index, start, task, spelling, mode,
                 preferred_len: int = 0) -> dict | None:
        doc_index, ci, clause = self.clauses[clause_index]
        doc = self.docs[doc_index]
        n = len(clause)
        lengths = list(dict.fromkeys([preferred_len, 2, 3, 4, 5, 6]))
        if preferred_len == 0:
            lengths = [2, 3, 4, 5, 6]
        if task == "sentence_start_fill":
            start = 0
            gold_lengths = lengths
            left = ""
        else:
            if start < 2:
                return None
            gold_lengths = lengths
            left = clause[max(0, start - self.args.max_left):start]
            if not left:
                return None
        for gold_len in gold_lengths:
            end = start + gold_len
            if end + 3 > n:
                continue
            gold = clause[start:end]
            if len(gold) < 1 or not all(is_han(ch) for ch in gold):
                continue
            if len(set(gold)) == 1:
                continue
            if not self.stats.unit_ok(gold):
                continue
            if self.lexicon.available and len(gold) >= 2:
                mask = self.bounds_cache.get(clause_index)
                if mask is None:
                    mask = self.lexicon.boundaries(clause)
                    self.bounds_cache[clause_index] = mask
                if not self.lexicon.lex_ok(gold, mask, start, end,
                                           strong=self.args.lex_normal_strong):
                    continue
            min_char = self.args.min_char_freq
            if min(self.stats.charf.get(ch, 0) for ch in gold) < min_char:
                continue
            syllables = monophonic_syllables(gold, self.every, self.primary)
            if syllables is None:
                continue
            right = clause[end:min(n, end + self.args.max_right)]
            if len(right) < 3:
                continue
            if task == "sentence_start_fill":
                if not right:
                    continue
            else:
                if len(left) < 1 or len(left) > self.args.max_left:
                    continue
            selected = ""
            keep = False
            if task == "selection_replace":
                if mode == "keep":
                    selected = gold
                    keep = True
                else:
                    selected = self.homophone_replacement(gold, left, right,
                                                          stable_hash(self.args.seed, "rep",
                                                                      doc["document_id"], ci, start, gold_len))
                    if not selected or selected == gold:
                        continue
            right = trim_right(right, (gold, selected), self.args.min_right)
            if not right:
                continue
            if gold in left or gold in right:
                continue
            if gold in selected and selected != gold:
                continue
            digest = stable_hash(self.args.seed, "spell", task, left, gold, right, mode)
            input_text = make_spelling(syllables, spelling, digest)
            if input_text is None:
                self.spelling_fallback[(task, spelling)] += 1
                continue
            actual_spelling = spelling
            if not input_text.isascii() or not input_text.isalpha():
                continue
            signature = (task, left, gold, right, selected)
            if signature in self.signatures[split]:
                continue
            left_key = (task, mode, input_text, left)
            if left_key in self.left_keys[split]:
                continue
            if task == "selection_replace":
                base = left + selected + right
                selection = {"start": len(left), "end": len(left) + len(selected), "text": selected}
                base_real = left + gold + right
                decision = "keep" if keep else "replace"
                intent = "replace_selection"
            else:
                base = left + right
                selection = None
                base_real = left + gold + right
                decision = "insert"
                intent = "insert"
            row = {
                "schema": SCHEMA,
                "kind": "normal",
                "split": split,
                "task": task,
                "decision": decision,
                "keep_original": bool(keep),
                "intent": intent,
                "spelling": actual_spelling,
                "spelling_digest": digest,
                "input": input_text,
                "left": left,
                "right": right,
                "gold": gold,
                "selected": selected,
                "replaced": selected,
                "base": base,
                "base_real": base_real,
                "selection": selection,
                "cursor": len(left) if task != "selection_replace" else None,
                "tier": self.tier_of(gold, right),
                "gold_len": len(gold),
                "left_len": len(left),
                "right_len": len(right),
                "source": {
                    "document_id": doc["document_id"],
                    "conversation_id": doc.get("conversation_id"),
                    "source": doc["source"],
                    "domain": doc["domain"],
                    "cluster_id": doc["cluster_id"],
                    "clause_index": ci,
                    "span": [start, end],
                    "clause": clause,
                },
            }
            if exclusion_hit(row, self.exclude):
                self.failures[("exclude", task, spelling)] += 1
                continue
            self.signatures[split].add(signature)
            self.left_keys[split].add(left_key)
            self.doc_use[doc["document_id"]] += 1
            self.doc_task_use[(doc["document_id"], task)] += 1
            return row
        return None

    def tier_of(self, gold: str, right: str) -> str:
        return "hot" if self.stats.first_colloc(gold, right) >= self.args.hot_colloc else "normal"

    def homophone_replacement(self, gold: str, left: str, right: str, digest: int) -> str | None:
        chars = list(gold)
        target = monophonic_syllables(gold, self.every, self.primary)
        if target is None:
            return None
        for step in range(len(chars)):
            index = (digest // (7 ** step + 1) + step) % len(chars)
            original = chars[index]
            candidates = []
            for syl in set(self.every.get(original, [])):
                for freq, ch in self.by_syllable.get(syl, [])[:40]:
                    if ch == original or ch in gold:
                        continue
                    if self.stats.charf.get(ch, 0) < self.args.min_char_freq:
                        continue
                    candidates.append((freq, ch))
            if not candidates:
                continue
            candidates.sort(reverse=True)
            for pick_index in range(min(len(candidates), 5)):
                _freq, pick = candidates[(digest // 13 + pick_index) % min(len(candidates), 5)]
                trial = list(chars)
                trial[index] = pick
                replaced = "".join(trial)
                if replaced in left:
                    continue
                if monophonic_syllables(replaced, self.every, self.primary) == target:
                    return replaced
        return None


# ---------------------------------------------------------------- 组装 / 校验


class Factory:
    def __init__(self, docs, stats, lexicon, args, exclude, every, primary):
        self.docs = docs
        self.stats = stats
        self.lexicon = lexicon
        self.args = args
        self.exclude = exclude
        self.every = every
        self.primary = primary
        self.doc_map = {doc["document_id"]: index for index, doc in enumerate(docs)}
        self.clauses = []
        for doc_index, doc in enumerate(docs):
            for ci, clause in enumerate(split_clauses(doc["text"])):
                if usable_clause(clause):
                    self.clauses.append((doc_index, ci, clause))
        log(f"[in] 文档 {len(docs)} / 可用子句 {len(self.clauses)}")

    def build(self) -> dict:
        cf = CounterfactualBuilder(self.docs, self.clauses, self.stats, self.lexicon,
                                   self.args, self.exclude, self.every, self.primary)
        if self.args.only_normal:
            pairs = {split: [] for split, _ in self.args.split_shares}
        else:
            cf.scan()
            pairs = cf.select()
        normal = NormalBuilder(self.docs, self.clauses, self.stats, self.lexicon,
                               self.args, self.exclude, self.every, self.primary)
        normal.run()
        return {
            "pairs": pairs,
            "normal": normal.rows,
            "cf_stats": {
                "scan_entries": cf.scan_entries,
                "scan_keys": cf.scan_keys,
                "link_candidates": cf.link_candidates,
                "keys_with_pairs": len(cf.pairs_by_key),
                "selected_pairs": sum(len(v) for v in pairs.values()),
            },
            "normal_stats": {
                "attempts": normal.attempts,
                "cell_tries": normal.cell_tries,
                "failures": {"|".join(map(str, key)): value for key, value in normal.failures.items()},
                "spelling_fallback": {"|".join(map(str, key)): value for key, value in normal.spelling_fallback.items()},
            },
        }

    def materialize(self, pair: dict, pair_id: str) -> tuple[dict, dict]:
        every, primary = self.every, self.primary
        syllables = monophonic_syllables(pair["gold_a"], every, primary)
        assert syllables is not None
        digest = stable_hash(self.args.seed, "cf-spell", pair["left"], pair["pinyin"])
        spelling = "full"
        bucket = digest % 100
        if bucket < 15:
            spelling = "mixed"
        elif bucket < 35:
            spelling = "fuzzy"
        input_text = make_spelling(syllables, spelling, digest)
        if input_text is None:
            spelling = "full"
            input_text = "".join(syllables)
        rows = []
        for side, gold, right, doc_index, ci, start, end, clause_global, support_own, support_cross in (
            ("a", pair["gold_a"], pair["right_a"], pair["doc_a"], pair["clause_a"],
             pair["start_a"], pair["end_a"], pair["clause_global_a"],
             pair["support_aa"], pair["support_ba"]),
            ("b", pair["gold_b"], pair["right_b"], pair["doc_b"], pair["clause_b"],
             pair["start_b"], pair["end_b"], pair["clause_global_b"],
             pair["support_bb"], pair["support_ab"]),
        ):
            doc = self.docs[doc_index]
            rows.append({
                "schema": SCHEMA,
                "kind": "counterfactual",
                "split": doc["split"],
                "task": "counterfactual_right",
                "decision": "choose",
                "keep_original": False,
                "intent": "insert",
                "spelling": spelling,
                "spelling_digest": digest,
                "input": input_text,
                "pinyin": "".join(syllables),
                "left": pair["left"],
                "right": right,
                "gold": gold,
                "selected": "",
                "replaced": "",
                "base": pair["left"] + right,
                "base_real": pair["left"] + gold + right,
                "selection": None,
                "cursor": len(pair["left"]),
                "tier": pair["tier"],
                "gold_len": len(gold),
                "left_len": len(pair["left"]),
                "right_len": len(right),
                "pair_id": pair_id,
                "side": side,
                "support_own": support_own,
                "support_cross": support_cross,
                "source": {
                    "document_id": doc["document_id"],
                    "conversation_id": doc.get("conversation_id"),
                    "source": doc["source"],
                    "domain": doc["domain"],
                    "cluster_id": doc["cluster_id"],
                    "clause_index": ci,
                    "span": [start, end],
                    "clause": self.clauses[clause_global][2],
                },
            })
        return rows[0], rows[1]


# ---------------------------------------------------------------- 质检 / 统计


def fraction_table(counter: Counter, keys: list[str]) -> dict:
    total = sum(counter.values())
    return {key: round(counter.get(key, 0) / total, 4) if total else 0.0 for key in keys}


def audit_pair(row_a: dict, row_b: dict, docs: list[dict], stats: NgramStats,
               lexicon: Lexicon, every, primary, args) -> dict:
    flags = []
    if row_a["left"] != row_b["left"] or row_a["input"] != row_b["input"]:
        flags.append("left/input不一致")
    if row_a["gold"] == row_b["gold"]:
        flags.append("gold相同")
    if row_a["right"] == row_b["right"]:
        flags.append("right相同")
    if row_a["gold"] in row_b["right"] or row_b["gold"] in row_a["right"]:
        flags.append("交叉右文泄漏")
    for row in (row_a, row_b):
        gold = row["gold"]
        if gold in row["left"] or gold in row["right"]:
            flags.append("gold在自身上下文")
        syllables = monophonic_syllables(gold, every, primary)
        if syllables is None:
            flags.append("多音/读音缺失")
        elif not spelling_ok(row["input"], syllables, row["spelling"], row["spelling_digest"]):
            flags.append("拼写回验失败")
        # 真实原文回验:source.clause 是切好的子句,直接用它。
        clause_text = row["source"]["clause"]
        start, end = row["source"]["span"]
        if clause_text[start:end] != gold:
            flags.append("gold非原文")
        if row["left"] != clause_text[max(0, start - len(row["left"])):start]:
            flags.append("left非原文")
        if row["right"] != clause_text[end:end + len(row["right"])]:
            flags.append("right非原文")
        if not stats.unit_ok(gold):
            flags.append("gold非词")
        if len(gold) > 1 and lexicon.available and not lexicon.lex_ok(
            gold, lexicon.boundaries(clause_text), start, end
        ):
            flags.append("跨词边界")
        if not stats.boundary_ok(gold, row["left"], row["right"]):
            flags.append("边界粘连")
    own_a = stats.support(row_a["gold"], row_a["right"])
    cross_a = stats.support(row_b["gold"], row_a["right"])
    own_b = stats.support(row_b["gold"], row_b["right"])
    cross_b = stats.support(row_a["gold"], row_b["right"])
    if own_a <= cross_a or own_b <= cross_b:
        flags.append("弱消歧(own<=cross)")
    if min(own_a, own_b) < args.min_own_support:
        flags.append("弱消歧(own低)")
    weak = any(flag.startswith("弱消歧") for flag in flags)
    hard = [flag for flag in flags if not flag.startswith("弱消歧")]
    return {
        "pair_id": row_a["pair_id"],
        "split": row_a["split"],
        "tier": row_a["tier"],
        "left_len": len(row_a["left"]),
        "gold_len": len(row_a["gold"]),
        "left": row_a["left"],
        "input": row_a["input"],
        "spelling": row_a["spelling"],
        "gold_a": row_a["gold"],
        "right_a": row_a["right"],
        "gold_b": row_b["gold"],
        "right_b": row_b["right"],
        "own_a": own_a,
        "cross_a": cross_a,
        "own_b": own_b,
        "cross_b": cross_b,
        "margin": min(own_a - cross_a, own_b - cross_b),
        "unit_a": stats.unit_freq(row_a["gold"]),
        "unit_b": stats.unit_freq(row_b["gold"]),
        "flags": ";".join(flags),
        "verdict": "bad" if hard else ("weak" if weak else "ok"),
        "doc_a": row_a["source"]["document_id"],
        "doc_b": row_b["source"]["document_id"],
    }


def sample_audit(pairs_by_split: dict[str, list[tuple[dict, dict]]],
                 want: int, seed: int) -> list[tuple[dict, dict]]:
    total = sum(len(v) for v in pairs_by_split.values())
    want = min(want, total)
    if want <= 0:
        return []
    allocations = {}
    for split, items in pairs_by_split.items():
        allocations[split] = len(items)
    selected = []
    # 先按份额取,至少给非空 split 1 个。
    shares = {split: count / max(total, 1) for split, count in allocations.items()}
    for split, items in pairs_by_split.items():
        take = min(len(items), max(1, int(round(want * shares[split]))))
        ordered = sorted(items, key=lambda pair: stable_hash(seed, "audit", pair[0]["pair_id"]))
        selected.extend(ordered[:take])
    if len(selected) < want:
        seen = {pair[0]["pair_id"] for pair in selected}
        rest = [pair for items in pairs_by_split.values() for pair in items
                if pair[0]["pair_id"] not in seen]
        rest.sort(key=lambda pair: stable_hash(seed, "audit-rest", pair[0]["pair_id"]))
        selected.extend(rest[:want - len(selected)])
    selected = selected[:want]
    selected.sort(key=lambda pair: (pair[0]["split"], pair[0]["pair_id"]))
    return selected


def ensure_bucket_coverage(sample: list[tuple[dict, dict]],
                            pair_objects: dict[str, list[tuple[dict, dict]]],
                            want: int) -> list[tuple[dict, dict]]:
    """保证 200 对里 3/4 字稀有桶至少各有一对,其余仍随机。"""
    present = {len(row_a["gold"]) for row_a, _ in sample}
    all_pairs = [pair for items in pair_objects.values() for pair in items]
    forced_indices: set[int] = set()
    for gold_len in (4, 3):
        if gold_len in present:
            continue
        candidates = [pair for pair in all_pairs if len(pair[0]["gold"]) == gold_len]
        if not candidates:
            continue
        candidates.sort(key=lambda pair: stable_hash(20261215, "audit-rare",
                                                     pair[0]["pair_id"]))
        pick = candidates[0]
        counts = Counter(row_a["split"] for row_a, _ in sample)
        if not counts:
            forced_indices.add(len(sample))
            sample.append(pick)
        else:
            split = max(counts, key=counts.get)
            choices = [i for i, (row_a, _) in enumerate(sample)
                       if row_a["split"] == split and i not in forced_indices]
            if not choices:
                forced_indices.add(len(sample))
                sample.append(pick)
            else:
                index = choices[-1]
                sample[index] = pick
                forced_indices.add(index)
        present.add(gold_len)
    return sample[:want]


def check_normal_rows(rows: list[dict], every, primary) -> dict:
    problems = Counter()
    for row in rows:
        gold, left, right = row["gold"], row["left"], row["right"]
        selected = row.get("selected") or ""
        syllables = monophonic_syllables(gold, every, primary)
        if syllables is None:
            problems["gold_polyphonic"] += 1
        elif not spelling_ok(row["input"], syllables, row["spelling"], row["spelling_digest"]):
            problems["spelling_mismatch"] += 1
        if row["task"] == "selection_replace" and selected and selected != gold:
            selected_syllables = monophonic_syllables(selected, every, primary)
            if selected_syllables != syllables:
                problems["selected_pinyin_mismatch"] += 1
        if gold in left or gold in right:
            problems["gold_in_context"] += 1
        if selected and selected in right:
            problems["selected_in_right"] += 1
        if row["task"] == "selection_replace":
            expected = left + selected + right
            if row["base"] != expected:
                problems["base_mismatch"] += 1
            selection = row.get("selection") or {}
            if selection.get("text") != selected or selection.get("start") != len(left) \
                    or selection.get("end") != len(left) + len(selected):
                problems["selection_mismatch"] += 1
            if row.get("keep_original") and selected != gold:
                problems["keep_gold_mismatch"] += 1
            if not row.get("keep_original") and selected == gold:
                problems["fix_selected_equals_gold"] += 1
        else:
            if row["base"] != left + right:
                problems["base_mismatch"] += 1
            if selected:
                problems["insert_has_selected"] += 1
        if row["base_real"] != left + gold + right:
            problems["base_real_mismatch"] += 1
        clause = row["source"]["clause"]
        start, end = row["source"]["span"]
        if clause[start:end] != gold:
            problems["span_mismatch"] += 1
        if not row["input"].isascii() or not row["input"].isalpha():
            problems["input_not_alpha"] += 1
        if row["intent"] not in ("insert", "replace_selection"):
            problems["bad_intent"] += 1
    return {"problems": dict(problems), "problem_count": sum(problems.values()),
            "rows": len(rows)}


def write_audit_tsv(path: Path, rows: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    columns = [
        "pair_id", "split", "tier", "left_len", "gold_len", "left", "input", "spelling",
        "gold_a", "right_a", "gold_b", "right_b", "own_a", "cross_a", "own_b", "cross_b",
        "margin", "unit_a", "unit_b", "verdict", "flags", "doc_a", "doc_b",
    ]
    with path.open("w", encoding="utf-8") as handle:
        handle.write("\t".join(columns) + "\n")
        for row in rows:
            values = []
            for column in columns:
                value = row.get(column, "")
                if isinstance(value, str):
                    value = value.replace("\t", " ").replace("\n", " ")
                values.append(str(value))
            handle.write("\t".join(values) + "\n")


# ---------------------------------------------------------------- 主流程


def parse_split(value: str) -> list[tuple[str, float]]:
    raw = [float(x) for x in value.split(",")]
    if len(raw) != 4 or min(raw) < 0:
        raise SystemExit("--split 需要 4 个非负数,例如 70,10,15,5")
    total = sum(raw)
    if total <= 0:
        raise SystemExit("--split 之和必须 > 0")
    names = ("model_train", "calibrate", "tree_train", "inner_val")
    return [(names[i], raw[i] / total) for i in range(4)]


def parse_left(value: str) -> list[int]:
    parts = sorted({int(x) for x in value.split(",") if x.strip()})
    if not parts:
        raise SystemExit("--left 不能为空")
    lo, hi = parts[0], parts[-1]
    lengths = list(range(lo, hi + 1))
    for part in parts:
        if part not in lengths:
            lengths.append(part)
    return sorted(set(lengths))


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="PI-04B-1 Wave F edit text factory")
    parser.add_argument("--docs", type=Path, required=True)
    parser.add_argument("--extra-docs", type=Path, nargs="*", default=[])
    parser.add_argument("--exclude-edit", type=Path, nargs="*", default=[])
    parser.add_argument("--split", default="70,10,15,5")
    parser.add_argument("--attempts", type=int, default=120000)
    parser.add_argument("--left", default="2,3,4,8")
    parser.add_argument("--right", default="3,24")
    parser.add_argument("--seed", type=int, default=20261215)
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT)
    parser.add_argument("--audit", type=int, default=200)
    parser.add_argument("--audit-out", type=Path, default=DEFAULT_AUDIT_OUT)
    parser.add_argument("--max-right", type=int, default=24)
    parser.add_argument("--max-left", type=int, default=16)
    parser.add_argument("--min-char-freq", type=int, default=3)
    parser.add_argument("--min-own-support", type=int, default=2)
    parser.add_argument("--hot-colloc", type=int, default=20)
    parser.add_argument("--per-doc-cap", type=int, default=12)
    parser.add_argument("--slots-per-clause", type=int, default=6)
    parser.add_argument("--cells-per-slot", type=int, default=6)
    parser.add_argument("--max-pairs", type=int, default=6000)
    parser.add_argument("--max-pairs-per-left", type=int, default=1)
    parser.add_argument("--max-pairs-per-gold", type=int, default=2)
    parser.add_argument("--max-rights-short", type=int, default=3)
    parser.add_argument("--max-rights-long", type=int, default=24)
    parser.add_argument("--model-train-min", type=int, default=500)
    parser.add_argument("--inner-val-min", type=int, default=100)
    parser.add_argument("--max-rare-links", type=int, default=8,
                        help="3/4 字稀有反事实对最多并簇的文档对数;0 关闭")
    parser.add_argument("--lexicon", type=Path, default=LEXICON)
    parser.add_argument("--lex-strong", type=int, default=5000)
    parser.add_argument("--lex-normal-strong", type=int, default=1000)
    parser.add_argument("--no-lexicon", action="store_true")
    parser.add_argument("--only-normal", action="store_true",
                        help="调试用:跳过反事实全扫,只出普通组")
    args = parser.parse_args(argv)

    args.split_shares = parse_split(args.split)
    right_parts = [int(x) for x in args.right.split(",")]
    if len(right_parts) != 2:
        raise SystemExit("--right 需要两个整数:最小,最大")
    right_min, right_max = right_parts
    if right_min < 1 or right_max < right_min:
        raise SystemExit("--right 范围无效")
    args.max_right = right_max
    args.min_right = right_min
    args.left_lengths = parse_left(args.left)

    started = time.time()
    args.out.mkdir(parents=True, exist_ok=True)
    for path in [args.docs, *args.extra_docs]:
        guard_no_blind_or_memory(path)
    docs = load_documents([args.docs, *args.extra_docs])
    log(f"[in] 文档 {len(docs)} / {sum(len(d['text']) for d in docs)} 字")
    every, primary = load_readings()
    stats = NgramStats(docs)
    log(f"[ngram] 汉字 {len(stats.charf)} / 2-gram {len(stats.big)} / 3-gram {len(stats.tri)}")
    lexicon = Lexicon(None if args.no_lexicon else args.lexicon, strong=args.lex_strong)
    log(f"[lex] available={lexicon.available} words={len(lexicon.freq)}")
    rare_links = find_rare_pair_links(docs, stats, lexicon, args, every, primary)
    forced = [(link["doc_a"], link["doc_b"]) for link in rare_links]
    split_of, split_report = assign_splits(docs, args.split_shares, forced)
    kept_links = sum(1 for link in rare_links
                     if docs[link["doc_a"]]["split"] == docs[link["doc_b"]]["split"])
    split_report["rare_pair_links"] = len(rare_links)
    split_report["rare_pair_links_same_split"] = kept_links
    log(f"[split] {split_report['char_share_actual']} docs={split_report['docs_by_split']} "
        f"rare_links={len(rare_links)} same_split={kept_links}")

    exclude_paths = [Path(p) for p in args.exclude_edit]
    exclude = load_exclusions(exclude_paths)
    log(f"[exclude] files={list(exclude['files'])} triples={len(exclude['triples'])} "
        f"grams={len(exclude['grams'])}")

    factory = Factory(docs, stats, lexicon, args, exclude, every, primary)
    factory.every, factory.primary = every, primary
    built = factory.build()
    pairs_by_split = built["pairs"]
    normal_rows = built["normal"]

    # 反事实整对物化 + 结构过滤
    rows_by_split: dict[str, list[dict]] = {split: [] for split, _ in args.split_shares}
    pair_lines: dict[str, list[dict]] = {split: [] for split, _ in args.split_shares}
    pair_objects: dict[str, list[tuple[dict, dict]]] = {split: [] for split, _ in args.split_shares}
    dropped = Counter()
    for split, _ in args.split_shares:
        pairs = pairs_by_split.get(split, [])
        for index, pair in enumerate(pairs):
            pair_id = f"F-{TAG[split]}-cf-{index:05d}"
            row_a, row_b = factory.materialize(pair, pair_id)
            reasons = exclusion_hit(row_a, exclude) or exclusion_hit(row_b, exclude)
            if reasons:
                dropped["exclusion"] += 1
                continue
            if row_a["gold"] in row_b["right"] or row_b["gold"] in row_a["right"]:
                dropped["cross_right"] += 1
                continue
            if row_a["gold"] == row_b["gold"] or row_a["right"] == row_b["right"]:
                dropped["degenerate"] += 1
                continue
            rows_by_split[split].extend([row_a, row_b])
            pair_objects[split].append((row_a, row_b))
            pair_lines[split].append({
                "schema": SCHEMA,
                "kind": "counterfactual_pair",
                "pair_id": pair_id,
                "split": split,
                "left": row_a["left"],
                "input": row_a["input"],
                "spelling": row_a["spelling"],
                "spelling_digest": row_a["spelling_digest"],
                "tier": row_a["tier"],
                "gold_len": row_a["gold_len"],
                "left_len": row_a["left_len"],
                "a": {k: row_a[k] for k in ("gold", "right", "support_own", "support_cross", "source")},
                "b": {k: row_b[k] for k in ("gold", "right", "support_own", "support_cross", "source")},
            })

    # 普通组过滤 + 跨片精确去重
    normal_by_split = {split: [] for split, _ in args.split_shares}
    seen_global: dict[tuple, str] = {}
    for split, _ in args.split_shares:
        for row in normal_rows.get(split, []):
            reasons = exclusion_hit(row, exclude)
            if reasons:
                dropped["normal_exclusion"] += 1
                continue
            key = (row["task"], row["left"], row["gold"], row["right"], row["selected"])
            prev = seen_global.get(key)
            if prev is not None and prev != split:
                dropped["normal_cross_split"] += 1
                continue
            seen_global[key] = split
            normal_by_split[split].append(row)
    for split, _ in args.split_shares:
        rows_by_split[split].extend(normal_by_split[split])
    normal_structure = check_normal_rows(
        [row for split, _ in args.split_shares for row in normal_by_split[split]],
        every, primary,
    )
    if normal_structure["problem_count"]:
        log(f"[!] 普通组结构问题 {normal_structure['problems']}")

    # 跨片 CF (left,pinyin) 复核
    key_sets = {}
    for split, _ in args.split_shares:
        key_sets[split] = {(row["left"], row.get("pinyin", row["input"])) for row in rows_by_split[split]
                           if row["kind"] == "counterfactual"}
    overlap = {}
    splits = [s for s, _ in args.split_shares]
    for i in range(len(splits)):
        for j in range(i + 1, len(splits)):
            count = len(key_sets[splits[i]] & key_sets[splits[j]])
            if count:
                overlap[f"{splits[i]}|{splits[j]}"] = count

    # 编号 / 排序
    for split, _ in args.split_shares:
        rows = rows_by_split[split]
        rows.sort(key=lambda r: (0 if r["kind"] == "counterfactual" else 1,
                                 r.get("pair_id", ""), r.get("side", ""),
                                 stable_hash(args.seed, r["task"], r["left"], r["gold"], r["right"])))
        normal_counter = 0
        cf_counter = 0
        for row in rows:
            if row["kind"] == "normal":
                row["case_id"] = f"F-{TAG[split]}-n-{normal_counter:06d}"
                normal_counter += 1
            else:
                if row["side"] == "a":
                    row["case_id"] = f"F-{TAG[split]}-cf-{cf_counter:05d}a"
                else:
                    row["case_id"] = f"F-{TAG[split]}-cf-{cf_counter:05d}b"
                    cf_counter += 1

    # 审计
    audit = []
    for split, _ in args.split_shares:
        for row_a, row_b in pair_objects[split]:
            audit.append(audit_pair(row_a, row_b, docs, stats, lexicon, every, primary, args))
    sample = sample_audit(pair_objects, args.audit, args.seed)
    sample = ensure_bucket_coverage(sample, pair_objects, args.audit)
    sample_ids = {row_a["pair_id"] for row_a, _ in sample}
    audit_sample = [item for item in audit if item["pair_id"] in sample_ids]
    audit_sample.sort(key=lambda item: (item["split"], item["pair_id"]))
    write_audit_tsv(args.audit_out, audit_sample)
    write_audit_tsv(args.out / "audit_200_pairs.tsv", audit_sample)
    audit_counts = Counter(item["verdict"] for item in audit_sample)
    audit_bad = audit_counts.get("bad", 0) + audit_counts.get("weak", 0)
    audit_rate = audit_bad / max(1, len(audit_sample))
    audit_gate = audit_rate <= 0.10
    long_audit = [item for item in audit if item["gold_len"] >= 3]
    long_counts = Counter(item["verdict"] for item in long_audit)
    write_audit_tsv(args.out / "audit_long_gold.tsv", long_audit)

    # 统计
    def normal_counts(split: str) -> dict:
        rows = [row for row in rows_by_split[split] if row["kind"] == "normal"]
        task_spell = Counter((row["task"], row["spelling"]) for row in rows)
        tasks = Counter(row["task"] for row in rows)
        spell = Counter(row["spelling"] for row in rows)
        return {
            "total": len(rows),
            "by_task": dict(tasks),
            "by_spelling": dict(spell),
            "task_x_spelling": {f"{task}|{sp}": count for (task, sp), count in sorted(task_spell.items())},
            "keep_original": sum(1 for row in rows if row["keep_original"]),
            "replace_fix": sum(1 for row in rows if row["task"] == "selection_replace" and not row["keep_original"]),
            "task_ratio": fraction_table(tasks, list(TASK_SHARE)),
            "spelling_ratio": fraction_table(spell, list(SPELL_SHARE)),
            "keep_ratio_of_replace": round(
                sum(1 for row in rows if row["keep_original"]) / max(1, tasks.get("selection_replace", 0)), 4
            ),
        }

    def cf_counts(split: str) -> dict:
        rows = [row for row in rows_by_split[split] if row["kind"] == "counterfactual"]
        pairs = len(rows) // 2
        left_dist = Counter("2" if len(r["left"]) == 2 else "3" if len(r["left"]) == 3
                            else "4" if len(r["left"]) == 4 else "5-8" if len(r["left"]) >= 5 else "?"
                            for r in rows if r["side"] == "a")
        gold_dist = Counter(str(len(r["gold"])) for r in rows if r["side"] == "a")
        tier_dist = Counter(r["tier"] for r in rows if r["side"] == "a")
        spell_dist = Counter(r["spelling"] for r in rows if r["side"] == "a")
        return {
            "pairs": pairs,
            "rows": len(rows),
            "left_len": dict(sorted(left_dist.items())),
            "gold_len": dict(sorted(gold_dist.items())),
            "tier": dict(tier_dist),
            "spelling": dict(spell_dist),
        }

    split_stats = {}
    for split, share in args.split_shares:
        docs_in = [doc for doc in docs if doc["split"] == split]
        split_stats[split] = {
            "share": round(share, 4),
            "docs": len(docs_in),
            "chars": sum(len(doc["text"]) for doc in docs_in),
            "clusters": len({doc["cluster_id"] for doc in docs_in}),
            "normal": normal_counts(split),
            "counterfactual": cf_counts(split),
            "cases_total": len(rows_by_split[split]),
        }

    # 全局反事实统计
    all_cf_a = [row for split, _ in args.split_shares for row in rows_by_split[split]
                if row["kind"] == "counterfactual" and row["side"] == "a"]
    cf_total = len(all_cf_a)
    cf_left = Counter("2" if len(r["left"]) == 2 else "3" if len(r["left"]) == 3
                      else "4" if len(r["left"]) == 4 else "5-8" if len(r["left"]) >= 5 else "?"
                      for r in all_cf_a)
    cf_gold = Counter(str(len(r["gold"])) for r in all_cf_a)
    cf_tier = Counter(r["tier"] for r in all_cf_a)
    cf_spell = Counter(r["spelling"] for r in all_cf_a)
    cf_domain = Counter(r["source"]["domain"] for r in all_cf_a)

    # 缺口倍数:线性(增量语料可以和老语料配对新 key)与二次(必须新语料内部自足)。
    def gap(actual: int, target: int, chars: int) -> dict:
        if actual >= target:
            return {"met": True, "actual": actual, "target": target,
                    "multiplier_linear": 1.0, "chars_needed_linear": chars,
                    "chars_needed_quadratic": chars, "extra_chars_needed": 0}
        multiplier = target / max(actual, 1)
        return {
            "met": False, "actual": actual, "target": target,
            "multiplier_linear": round(multiplier, 3),
            "multiplier_quadratic": round(math.sqrt(multiplier), 3),
            "chars_needed_linear": int(math.ceil(chars * multiplier)),
            "chars_needed_quadratic": int(math.ceil(chars * math.sqrt(multiplier))),
            "extra_chars_needed_linear": max(0, int(math.ceil(chars * multiplier)) - chars),
        }

    corpus_chars = split_report["chars"]
    gaps = {
        "model_train_pairs_ge_500": gap(split_stats["model_train"]["counterfactual"]["pairs"],
                                        500, corpus_chars),
        "inner_val_pairs_ge_100": gap(split_stats["inner_val"]["counterfactual"]["pairs"],
                                      100, corpus_chars),
    }

    # 泄漏复核汇总
    exclusion_summary = {}
    for path, info in exclude["files"].items():
        exclusion_summary[path] = dict(info)
    exclusion_summary["triple_hits"] = sum(1 for split, _ in args.split_shares
                                           for row in rows_by_split[split]
                                           if (row["left"], row["gold"], row["right"]) in exclude["triples"])
    exclusion_summary["16gram_hits"] = 0
    for split, _ in args.split_shares:
        for row in rows_by_split[split]:
            if any(reason.startswith("16gram:") for reason in exclusion_hit(row, exclude)):
                exclusion_summary["16gram_hits"] += 1
    exclusion_summary["dropped"] = dict(dropped)
    exclusion_summary["gold_string_overlap"] = sum(
        1 for split, _ in args.split_shares for row in rows_by_split[split]
        if row["gold"] in exclude["golds"]
    )

    # 写盘
    out_files = {}
    def write_jsonl_gz(path: Path, rows: list[dict]) -> dict:
        path.parent.mkdir(parents=True, exist_ok=True)
        with gzip.open(path, "wt", encoding="utf-8") as handle:
            for row in rows:
                handle.write(json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n")
        return {"sha256": sha256_file(path), "bytes": path.stat().st_size, "lines": len(rows)}

    for split, _ in args.split_shares:
        out_files[Path(f"cases_{split}.jsonl.gz").name] = write_jsonl_gz(
            args.out / f"cases_{split}.jsonl.gz", rows_by_split[split])
        out_files[Path(f"normal_{split}.jsonl.gz").name] = write_jsonl_gz(
            args.out / f"normal_{split}.jsonl.gz",
            [row for row in rows_by_split[split] if row["kind"] == "normal"])
        out_files[Path(f"pairs_{split}.jsonl.gz").name] = write_jsonl_gz(
            args.out / f"pairs_{split}.jsonl.gz", pair_lines[split])
        out_files[Path(f"keep_original_{split}.jsonl.gz").name] = write_jsonl_gz(
            args.out / f"keep_original_{split}.jsonl.gz",
            [row for row in rows_by_split[split]
             if row["kind"] == "normal" and row["keep_original"]])
    out_files["keep_original_all.jsonl.gz"] = write_jsonl_gz(
        args.out / "keep_original_all.jsonl.gz",
        [row for split, _ in args.split_shares for row in rows_by_split[split]
         if row["kind"] == "normal" and row["keep_original"]])

    split_lines = []
    for doc_index, doc in enumerate(docs):
        split_lines.append({
            "document_id": doc["document_id"],
            "conversation_id": doc.get("conversation_id"),
            "source": doc["source"],
            "domain": doc["domain"],
            "split": doc["split"],
            "cluster_id": doc["cluster_id"],
            "chars": len(doc["text"]),
        })
    out_files["splits.jsonl.gz"] = write_jsonl_gz(args.out / "splits.jsonl.gz", split_lines)

    stats_json = {
        "schema": SCHEMA,
        "phase": "PI-04B-1-text",
        "seed": args.seed,
        "params": {
            "docs": [str(args.docs)] + [str(p) for p in args.extra_docs],
            "exclude_edit": [str(p) for p in exclude_paths],
            "split": args.split,
            "attempts": args.attempts,
            "left": args.left,
            "right": args.right,
            "max_right": args.max_right,
            "min_own_support": args.min_own_support,
            "hot_colloc": args.hot_colloc,
            "per_doc_cap": args.per_doc_cap,
            "max_pairs": args.max_pairs,
            "max_pairs_per_left": args.max_pairs_per_left,
            "max_pairs_per_gold": args.max_pairs_per_gold,
            "max_rights_short": args.max_rights_short,
            "max_rights_long": args.max_rights_long,
            "slots_per_clause": args.slots_per_clause,
            "cells_per_slot": args.cells_per_slot,
            "max_rare_links": args.max_rare_links,
            "lexicon": None if args.no_lexicon else str(args.lexicon),
            "lex_strong": args.lex_strong,
            "attempt_semantics": "一个 attempt = 一个普通组槽位(槽位内最多 cells_per_slot 个任务/拼写尝试);反事实挖掘为确定性全扫",
        },
        "sources": {
            "docs": {
                "path": str(args.docs),
                "sha256": sha256_file(args.docs),
                "docs": len(docs),
                "chars": corpus_chars,
            },
            "extra_docs": [
                {"path": str(p), "sha256": sha256_file(p)} for p in args.extra_docs
            ],
            "readings": {"path": str(READINGS), "sha256": sha256_file(READINGS)},
            "lexicon": {
                "path": None if args.no_lexicon else str(args.lexicon),
                "sha256": sha256_file(args.lexicon) if (not args.no_lexicon and args.lexicon.exists()) else None,
                "words": len(lexicon.freq),
                "available": lexicon.available,
            },
        },
        "split_report": {k: v for k, v in split_report.items() if k != "doc_split"},
        "rare_pair_links": rare_links,
        "split_stats": split_stats,
        "counterfactual_total": {
            "pairs": cf_total,
            "left_len": dict(sorted(cf_left.items())),
            "gold_len": dict(sorted(cf_gold.items())),
            "tier": dict(cf_tier),
            "spelling": dict(cf_spell),
            "by_domain": dict(cf_domain),
            "cross_split_left_pinyin_overlap": overlap,
        },
        "counterfactual_build": built["cf_stats"],
        "normal_build": built["normal_stats"],
        "normal_total": {
            "groups": sum(split_stats[s]["normal"]["total"] for s, _ in args.split_shares),
            "by_task": dict(sum((Counter(split_stats[s]["normal"]["by_task"]) for s, _ in args.split_shares), Counter())),
            "by_spelling": dict(sum((Counter(split_stats[s]["normal"]["by_spelling"]) for s, _ in args.split_shares), Counter())),
            "keep_original": sum(split_stats[s]["normal"]["keep_original"] for s, _ in args.split_shares),
            "structure": normal_structure,
        },
        "gaps": gaps,
        "exclusion": exclusion_summary,
        "audit": {
            "requested": args.audit,
            "sampled": len(audit_sample),
            "verdicts": dict(audit_counts),
            "bad_or_weak_rate": round(audit_rate, 4),
            "gate_le_10pct": audit_gate,
            "gate": "明显多解/错音/右文泄漏 <= 10%",
            "audit_tsv": str(args.audit_out),
            "long_gold": {
                "pairs": len(long_audit),
                "verdicts": dict(long_counts),
                "tsv": str(args.out / "audit_long_gold.tsv"),
            },
        },
        "guarantees": {
            "blind_test_sets_opened": False,
            "personal_memory_opened": False,
            "rust_modified": False,
            "cargo_run": False,
            "cross_split_conversations": 0,
            "cross_split_clusters": 0,
            "cross_split_cf_left_pinyin": sum(overlap.values()),
            "cross_split_cf_left_pinyin_by_pair": overlap,
            "rare_pair_links": len(rare_links),
            "rare_pair_links_same_split": kept_links,
            "exclusion_triple_hits": exclusion_summary["triple_hits"],
            "exclusion_16gram_hits": exclusion_summary["16gram_hits"],
            "selection_text_in_right": sum(
                1 for split, _ in args.split_shares for row in rows_by_split[split]
                if row["kind"] == "normal" and row["selected"] and row["selected"] in row["right"]
            ),
            "intent_encoded_answer": 0,
        },
        "files": out_files,
        "seconds": round(time.time() - started, 1),
    }
    (args.out / "stats.json").write_text(
        json.dumps(stats_json, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    manifest = {
        "schema": SCHEMA,
        "phase": "PI-04B-1-text",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "seed": args.seed,
        "readme": {
            "cases_*": "普通组 + 反事实两侧,一行一个 case。",
            "normal_*": "普通编辑组(替换/插入/句首)。",
            "pairs_*": "反事实对,一行一整对(a/b 两侧都在,便于同 batch)。",
            "splits.jsonl.gz": "document_id -> split / cluster,供复核隔离。",
            "audit_200_pairs.tsv": "200 对自动质检与人工复核表。",
        },
        "files": out_files,
        "stats_sha256": sha256_file(args.out / "stats.json"),
    }
    (args.out / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    (args.out / "audit_200_pairs.json").write_text(
        json.dumps(audit_sample, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    log(f"[out] {args.out}")
    log(f"[cf] pairs={cf_total} by_split=" +
        str({s: split_stats[s]['counterfactual']['pairs'] for s, _ in args.split_shares}))
    log(f"[normal] groups={stats_json['normal_total']['groups']} "
        f"by_split=" + str({s: split_stats[s]['normal']['total'] for s, _ in args.split_shares}))
    log(f"[audit] sampled={len(audit_sample)} verdicts={dict(audit_counts)} "
        f"bad_or_weak_rate={audit_rate:.3f} gate={audit_gate}")
    log(f"[gaps] {json.dumps(gaps, ensure_ascii=False)}")
    log(f"[guarantees] {json.dumps(stats_json['guarantees'], ensure_ascii=False)}")
    if not audit_gate:
        log("[!] 200 对质检未过 10% 门禁,先修过滤规则再重出。")
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
