#!/usr/bin/env python3
"""PI-04A:从隔离编辑语料构造 ≥2,000 例独立编辑开发集(edit_dev_v2)。

只读输入
--------
* ``~/.cache/lueying-train/context_corpus_v1/edit_val.jsonl.gz``
  PI-05B 的隔离分片(writing 1.4M + dialog 0.6M,``all_gates_pass: true``),
  与 ``lm_train / natural_oof / edit_train`` 文档级零重叠。
* ``crates/dict/data/readings.tsv``
  单字读音表(与词典/引擎同源),把汉字正文反推成用户会打的拼音串。

产出(默认 ``~/.cache/lueying-train/edit_dev_v2``)
-------------------------------------------------
``edit_dev_v2.tsv``              ``lueying-bench edit-eval --cases`` 原生 10 列
``edit_dev_v2_no_right.tsv``     右文真置空对照(结构交付:当前冻结二进制对
                                 mid/start/counterfactual 拒绝空右文)
``edit_dev_v2_blank_control.tsv``右文换成中性标点的可运行对照(冻结二进制可读)
``edit_dev_v2_rank_eval.tsv``    左文条件(无右文)版,给 rank-eval 算 Top5/MRR
``manifest.json``                结构统计、种子、泄漏复核与 SHA-256

硬约束
------
* 只读:不写回任何语料/评测集/Rust 源码;不打开 ``eval-v2-test`` / ``eval-v3-test``。
* 确定性:相同输入 + 相同种子逐字节重现(排序与抽样全走 blake2b 稳定哈希)。
* 反事实对:同一 ``pair`` 的两条用例 ``left`` 与 ``input`` 完全相同,``right`` 不同,
  ``gold`` 不同,且两侧都是真实文档里出现过的同音写法。
* 选区替换:``replaced`` 是同一条拼音的高频误选写法,且不出现在左文/右文。
* 答案不得泄漏:任何任务的 gold 都不出现在它自己的左文/右文里。
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import subprocess
import sys
from collections import Counter, defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HOME = Path.home() / ".cache/lueying-train"
CORPUS = HOME / "context_corpus_v1/edit_val.jsonl.gz"
READINGS = ROOT / "crates/dict/data/readings.tsv"
OLD_CASES = HOME / "phase8_v3_kd/phase8_val_cases.tsv"
TRAIN_SPLITS = [
    HOME / "context_corpus_v1/lm_train.jsonl.gz",
    HOME / "context_corpus_v1/natural_oof.jsonl.gz",
    HOME / "context_corpus_v1/edit_train.jsonl.gz",
]

SEED = 20250404
TAG = {
    "sentence_start_fill": "sent",
    "mid_sentence_insert": "mid",
    "selection_replace": "selr",
    "counterfactual_right": "coun",
}
TASKS = ("sentence_start_fill", "mid_sentence_insert", "selection_replace", "counterfactual_right")
INTENTS = {
    "sentence_start_fill": "insert",
    "mid_sentence_insert": "insert",
    "selection_replace": "replace_selection",
    "counterfactual_right": "insert",
}
SENT_END = set("。！？；;!?…\n\r")
HAN_MIN, HAN_MAX = 0x4E00, 0x9FFF

# 普通话常见模糊音:只做真实输入里会出现的几组。
FUZZY = [
    ("zh", "z"), ("ch", "c"), ("sh", "s"),
    ("ing", "in"), ("eng", "en"), ("ang", "an"),
    ("n", "l"), ("r", "l"),
]
# 右文中性对照:标点不带词义,同时满足冻结二进制的「右文非空」校验。
NEUTRAL_RIGHT_A = "。"
NEUTRAL_RIGHT_B = "，"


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


def load_readings() -> tuple[dict[str, list[str]], dict[str, list[str]]]:
    every: dict[str, list[str]] = {}
    primary: dict[str, list[str]] = {}
    with READINGS.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            if not line:
                continue
            parts = line.split("\t")
            if len(parts) != 3:
                continue
            ch, all_raw, prim_raw = parts
            every[ch] = [r for r in all_raw.split(",") if r]
            primary[ch] = [r for r in prim_raw.split(",") if r]
    return every, primary


def load_documents() -> list[dict]:
    docs = []
    with gzip.open(CORPUS, "rt", encoding="utf-8") as handle:
        for line in handle:
            row = json.loads(line)
            text = row.get("text") or ""
            if text:
                docs.append({
                    "document_id": row.get("document_id"),
                    "domain": row.get("domain") or "unknown",
                    "source": row.get("source"),
                    "text": text,
                })
    docs.sort(key=lambda d: (d["domain"], d["document_id"] or ""))
    return docs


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


def pick_input(syllables: list[str], digest: int) -> tuple[str, str]:
    """(input, variant):全拼为主,含少量模糊音与混拼。"""
    bucket = digest % 100
    if bucket < 78:
        return "".join(syllables), "plain"
    if bucket < 88:
        fuzzy = fuzzy_variant(syllables, digest // 100)
        if fuzzy:
            return fuzzy, "fuzzy"
    mixed = mixed_variant(syllables)
    if mixed:
        return mixed, "mixed"
    return "".join(syllables), "plain"


# ---------------------------------------------------------------- 构造


class Builder:
    def __init__(self, every, primary, docs, args):
        self.every = every
        self.primary = primary
        self.docs = docs
        self.args = args
        self.char_freq: Counter = Counter()
        self.gram_freq: Counter = Counter()
        self.bigram_freq: Counter = Counter()
        self.by_syllable: dict[str, list[tuple[int, str]]] = defaultdict(list)
        self.rows: list[dict] = []
        self.exact_keys: set[tuple] = set()
        self.left_keys: set[tuple] = set()
        self.doc_use: Counter = Counter()
        self.cf_made = 0
        self.cf_candidates = 0

    # -- 统计 ---------------------------------------------------------
    def build_statistics(self) -> None:
        for doc in self.docs:
            text = doc["text"]
            for ch in text:
                if is_han(ch):
                    self.char_freq[ch] += 1
            for index in range(len(text) - 2):
                window = text[index:index + 3]
                if all(is_han(ch) for ch in window):
                    self.gram_freq[window] += 1
            for index in range(len(text) - 1):
                window = text[index:index + 2]
                if all(is_han(ch) for ch in window):
                    self.bigram_freq[window] += 1
        for ch, freq in self.char_freq.items():
            for syl in {syl for syl in self.every.get(ch, [])}:
                self.by_syllable[syl].append((freq, ch))
        for syl in self.by_syllable:
            self.by_syllable[syl].sort(reverse=True)

    # -- 行 -----------------------------------------------------------
    def row(self, task, variant, left, right, input_text, gold, replaced, pair, side, domain):
        for field in (left, right, gold, replaced, input_text):
            if "\t" in field or "\n" in field or "\r" in field:
                return None
        return {
            "task": task, "variant": variant, "left": left, "right": right,
            "input": input_text, "intent": INTENTS[task], "gold": gold,
            "replaced": replaced, "pair": pair, "side": side, "domain": domain,
            "name": "",
        }

    def add(self, row) -> bool:
        if row is None:
            return False
        key = (row["task"], row["left"], row["gold"], row["right"])
        if key in self.exact_keys:
            return False
        if not row["pair"]:
            # 非反事实:同一 (任务, 输入, 左文) 只能出现一次,保证案例互相独立。
            lkey = (row["task"], row["input"], row["left"])
            if lkey in self.left_keys:
                return False
            self.left_keys.add(lkey)
        self.exact_keys.add(key)
        self.rows.append(row)
        return True

    def answer_clean(self, gold, left, right) -> bool:
        return gold not in left and gold not in right

    def unit_like(self, gold: str) -> bool:
        """gold 是否像一个能独立成词/成短语的字面:首尾三元组在真实语料里反复出现。"""
        if len(gold) == 2:
            return self.bigram_freq.get(gold, 0) >= 2
        if self.gram_freq.get(gold[:3], 0) < 2:
            return False
        return len(gold) < 4 or self.gram_freq.get(gold[-3:], 0) >= 2

    # -- 句首 / 句中 / 选区 --------------------------------------------
    def cursor_cases(self) -> None:
        for doc in self.docs:
            clauses = [c for c in split_clauses(doc["text"]) if usable_clause(c)]
            for clause_index, clause in enumerate(clauses):
                self.scan_clause(doc, clause, clause_index)

    def scan_clause(self, doc, clause, clause_index) -> None:
        args = self.args
        length = len(clause)
        for start in range(length):
            # 句首:左文为空,gold 必须是这一句真正的开头。
            if start == 0:
                for gold_len in (2, 3, 4, 5):
                    if self.try_start(doc, clause, gold_len):
                        break
                continue
            if start < 4:
                continue
            for gold_len in (2, 3, 4, 5, 6):
                end = start + gold_len
                if end + 2 > length:
                    continue
                digest = stable_hash(doc["document_id"], clause_index, start, gold_len)
                bucket = digest % 1000
                if bucket >= args.replace_pct:
                    continue
                gold = clause[start:end]
                if not all(is_han(ch) for ch in gold) or len(set(gold)) == 1:
                    continue
                syllables = monophonic_syllables(gold, self.every, self.primary)
                if syllables is None:
                    continue
                if min(self.char_freq.get(ch, 0) for ch in gold) < args.min_char_freq:
                    continue
                if not self.unit_like(gold):
                    continue
                left = clause[max(0, start - args.max_left):start]
                right = clause[end:min(length, end + args.max_right)]
                if len(right) < 2 or not self.answer_clean(gold, left, right):
                    continue
                if bucket < args.mid_pct:
                    self.try_mid(doc, left, gold, syllables, right, digest)
                else:
                    self.try_replace(doc, left, gold, syllables, right, digest)

    def try_start(self, doc, clause, gold_len) -> bool:
        args = self.args
        gold = clause[:gold_len]
        if not all(is_han(ch) for ch in gold) or len(set(gold)) == 1:
            return False
        right = clause[gold_len:gold_len + args.max_right]
        if len(right) < 3 or not self.answer_clean(gold, "", right):
            return False
        syllables = monophonic_syllables(gold, self.every, self.primary)
        if syllables is None:
            return False
        if min(self.char_freq.get(ch, 0) for ch in gold) < args.min_char_freq:
            return False
        if not self.unit_like(gold):
            return False
        if self.doc_use[(doc["document_id"], "start")] >= args.per_doc_cap:
            return False
        digest = stable_hash(doc["document_id"], "start", gold)
        input_text, variant = pick_input(syllables, digest)
        row = self.row("sentence_start_fill", variant, "", right, input_text, gold, "",
                       "", "", doc["domain"])
        if self.add(row):
            self.doc_use[(doc["document_id"], "start")] += 1
            return True
        return False

    def try_mid(self, doc, left, gold, syllables, right, digest) -> None:
        if self.doc_use[(doc["document_id"], "mid")] >= self.args.per_doc_cap:
            return
        input_text, variant = pick_input(syllables, digest)
        row = self.row("mid_sentence_insert", variant, left, right, input_text, gold, "",
                       "", "", doc["domain"])
        if self.add(row):
            self.doc_use[(doc["document_id"], "mid")] += 1

    def try_replace(self, doc, left, gold, syllables, right, digest) -> None:
        if self.doc_use[(doc["document_id"], "replace")] >= self.args.per_doc_cap:
            return
        replaced = self.homophone_replacement(gold, digest)
        if not replaced:
            return
        if replaced in left or replaced in right or replaced in gold:
            return
        input_text, variant = pick_input(syllables, digest)
        row = self.row("selection_replace", variant, left, right, input_text, gold,
                       replaced, "", "", doc["domain"])
        if self.add(row):
            self.doc_use[(doc["document_id"], "replace")] += 1

    def homophone_replacement(self, gold: str, digest: int) -> str | None:
        """同音高频误选写法:换一个字,整串规范读音不变。"""
        chars = list(gold)
        target = monophonic_syllables(gold, self.every, self.primary)
        for step in range(len(chars)):
            index = (digest // (7 ** step + 1) + step) % len(chars)
            original = chars[index]
            candidates = []
            for syl in set(self.every.get(original, [])):
                for freq, ch in self.by_syllable.get(syl, [])[:40]:
                    if ch == original or ch in gold:
                        continue
                    if self.char_freq[ch] < self.args.min_char_freq:
                        continue
                    candidates.append((freq, ch))
            if not candidates:
                continue
            candidates.sort(reverse=True)
            freq, pick_char = candidates[(digest // 13) % min(len(candidates), 5)]
            trial = list(chars)
            trial[index] = pick_char
            replaced = "".join(trial)
            if monophonic_syllables(replaced, self.every, self.primary) == target:
                return replaced
        return None

    # -- 反事实对 -------------------------------------------------------
    def counterfactual_pairs(self) -> None:
        index: dict[tuple[str, str], list[tuple[str, str]]] = defaultdict(list)
        for doc in self.docs:
            clauses = [c for c in split_clauses(doc["text"]) if usable_clause(c)]
            for clause in clauses:
                length = len(clause)
                for left_len in (2, 3, 4):
                    for start in range(left_len, length - 4):
                        for gold_len in (2,):
                            end = start + gold_len
                            if end + 3 > length:
                                continue
                            gold = clause[start:end]
                            if not all(is_han(ch) for ch in gold):
                                continue
                            syllables = monophonic_syllables(gold, self.every, self.primary)
                            if syllables is None:
                                continue
                            left = clause[start - left_len:start]
                            if not all(is_han(ch) for ch in left):
                                continue
                            index[(left, "".join(syllables))].append(
                                (gold, clause[end:min(length, end + 14)])
                            )

        best_pairs = []
        for (left, pinyin), entries in index.items():
            if len(entries) < 2:
                continue
            unique: dict[str, str] = {}
            for gold, right in entries:
                if len(right) < 3:
                    continue
                if gold not in unique or len(right) > len(unique[gold]):
                    unique[gold] = right
            if len(unique) < 2:
                continue
            golds = sorted(unique)
            best = None
            for i in range(len(golds)):
                for j in range(i + 1, len(golds)):
                    gold_a, gold_b = golds[i], golds[j]
                    right_a, right_b = unique[gold_a], unique[gold_b]
                    if right_a == right_b:
                        continue
                    pair_freq = min(self.bigram_freq.get(gold_a, 0), self.bigram_freq.get(gold_b, 0))
                    if pair_freq < self.args.pair_min_gram:
                        continue
                    # 搭配强度:gold + 右文首字 这个三元组在全语料里的频次,
                    # 越高说明该 gold 有稳定的续接字面,右文才真的在消歧。
                    colloc = min(self.gram_freq.get(gold_a + right_a[0], 0),
                                 self.gram_freq.get(gold_b + right_b[0], 0))
                    if colloc < self.args.pair_min_colloc:
                        continue
                    key = (colloc, pair_freq, -len(left),
                           stable_hash(left, pinyin, gold_a, gold_b) % 97)
                    if best is None or key > best[0]:
                        best = (key, (gold_a, right_a), (gold_b, right_b))
            if best is None:
                continue
            best_pairs.append((best[0], left, pinyin, best[1], best[2]))

        # 搭配强度 → 词频 → 更长左文 → 稳定哈希,全部确定性。
        best_pairs.sort(key=lambda item: (-item[0][0], -item[0][1], item[0][2], item[0][3]))
        self.cf_candidates = len(best_pairs)
        used_left: set[str] = set()
        used_gold: Counter = Counter()
        for _key, left, pinyin, case_a, case_b in best_pairs:
            if self.cf_made >= self.args.pairs:
                break
            if left in used_left:
                continue
            gold_a, right_a = case_a
            gold_b, right_b = case_b
            if used_gold[gold_a] >= 2 or used_gold[gold_b] >= 2:
                continue
            # 交叉泄漏:一侧的答案不能出现在另一侧的右文里。
            if gold_a in right_b or gold_b in right_a:
                continue
            if gold_a in left or gold_b in left:
                continue
            if not (self.answer_clean(gold_a, left, right_a)
                    and self.answer_clean(gold_b, left, right_b)):
                continue
            syllables = monophonic_syllables(gold_a, self.every, self.primary)
            if syllables is None:
                continue
            digest = stable_hash(left, pinyin)
            input_text, variant = pick_input(syllables, digest)
            pair_id = f"cf2-{self.cf_made:04d}"
            rows = [
                self.row("counterfactual_right", variant, left, right_a, input_text, gold_a,
                         "", pair_id, "a", "pair"),
                self.row("counterfactual_right", variant, left, right_b, input_text, gold_b,
                         "", pair_id, "b", "pair"),
            ]
            if any(row is None for row in rows):
                continue
            if self.add(rows[0]) and self.add(rows[1]):
                used_left.add(left)
                used_gold[gold_a] += 1
                used_gold[gold_b] += 1
                self.cf_made += 1
            else:
                self.rows = [r for r in self.rows if r.get("pair") != pair_id]
        print(f"[cf] 合格候选对 {self.cf_candidates} 组,收下 {self.cf_made} 对", file=sys.stderr)

    # -- 汇总 -----------------------------------------------------------
    def finalize(self) -> list[dict]:
        order = {task: idx for idx, task in enumerate(TASKS)}
        targets = {
            "sentence_start_fill": self.args.target_start,
            "mid_sentence_insert": self.args.target_mid,
            "selection_replace": self.args.target_replace,
        }
        rows = sorted(self.rows, key=lambda r: (
            order[r["task"]], r["domain"], stable_hash(r["task"], r["left"], r["gold"], r["right"])))
        kept: list[dict] = []
        for task in TASKS:
            group = [r for r in rows if r["task"] == task]
            if task == "counterfactual_right":
                kept.extend(group)
                continue
            wanted = targets[task]
            writing = [r for r in group if r["domain"] == "writing"]
            dialog = [r for r in group if r["domain"] != "writing"]
            # 固定 40/60 域配比;一侧不足时由另一侧补齐,保持总量。
            take_writing = min(len(writing), round(wanted * 0.4))
            take_dialog = min(len(dialog), wanted - take_writing)
            if take_writing + take_dialog < wanted:
                take_writing = min(len(writing), wanted - take_dialog)
            selected = writing[:take_writing] + dialog[:take_dialog]
            if len(selected) < wanted:
                extra = [r for r in (writing + dialog) if r not in selected]
                selected += extra[:wanted - len(selected)]
            kept.extend(selected)
        kept.sort(key=lambda r: (order[r["task"]],
                                 stable_hash(r["task"], r["left"], r["gold"], r["right"], SEED)))
        return kept


def name_rows(rows: list[dict]) -> list[dict]:
    order = {task: idx for idx, task in enumerate(TASKS)}
    rows.sort(key=lambda r: (order[r["task"]],
                             stable_hash(r["task"], r["left"], r["gold"], r["right"], SEED)))
    counters: Counter = Counter()
    for row in rows:
        counters[row["task"]] += 1
        row["name"] = f"ed2-{TAG[row['task']]}-{counters[row['task']]:05d}-{row['domain']}"
    return rows


def drop_pairs(rows: list[dict], predicate) -> tuple[list[dict], int]:
    """按谓词丢行;反事实对必须整对丢,不能留半个 pair。"""
    bad_pairs = {r["pair"] for r in rows if r["pair"] and predicate(r)}
    kept = [r for r in rows if not (r["pair"] and r["pair"] in bad_pairs) and not predicate(r)]
    return kept, len(rows) - len(kept)


# ---------------------------------------------------------------- 写盘


def write_edit_tsv(path: Path, rows: list[dict], right_mode: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8") as handle:
        handle.write("# edit_dev_v2 (PI-04A): name task variant left right input intent "
                     "gold replaced pair\n")
        handle.write(f"# right_mode={right_mode} rows={len(rows)}\n")
        handle.write("name\ttask\tvariant\tleft\tright\tinput\tintent\tgold\treplaced\tpair\n")
        for row in rows:
            right = row["right"]
            if right_mode == "empty":
                right = ""
            elif right_mode == "neutral":
                right = NEUTRAL_RIGHT_B if row["side"] == "b" else NEUTRAL_RIGHT_A
            fields = [row["name"], row["task"], row["variant"], row["left"], right,
                      row["input"], row["intent"], row["gold"], row["replaced"], row["pair"]]
            handle.write("\t".join(fields) + "\n")
    return path


def write_rank_eval_tsv(path: Path, rows: list[dict]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8") as handle:
        handle.write("# PI-04A:edit_dev_v2 左文条件(无右文)补充集,给 rank-eval 算 Top5/MRR\n")
        for row in rows:
            fields = [row["task"], row["variant"], row["input"], row["gold"], row["left"]]
            handle.write("\t".join(fields) + "\n")
    return path


# ---------------------------------------------------------------- 复核


def _window_of(row: dict) -> str:
    return row["left"][-8:] + row["gold"] + row["right"][:8]


def old_gold_strings() -> set[str]:
    out: set[str] = set()
    if not OLD_CASES.exists():
        return out
    with OLD_CASES.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            if not line or line.startswith("#") or line.startswith("name\t"):
                continue
            fields = line.split("\t")
            if len(fields) == 10:
                out.add(fields[7])
    return out


def check_structure(rows: list[dict]) -> dict:
    problems = []
    by_pair = defaultdict(list)
    for row in rows:
        gold, left, right, replaced = row["gold"], row["left"], row["right"], row["replaced"]
        task = row["task"]
        if task == "sentence_start_fill":
            if left or not right or row["intent"] != "insert":
                problems.append(f"{row['name']}: 句首补全形状错")
        elif task == "mid_sentence_insert":
            if not left or not right or row["intent"] != "insert":
                problems.append(f"{row['name']}: 句中插入形状错")
        elif task == "selection_replace":
            if row["intent"] != "replace_selection" or not replaced:
                problems.append(f"{row['name']}: 选区替换意图/选区缺失")
            if replaced and (replaced in left or replaced in right):
                problems.append(f"{row['name']}: 被替换选区泄漏进上下文")
            if replaced == gold:
                problems.append(f"{row['name']}: 被替换选区与 gold 相同")
        else:
            by_pair[row["pair"]].append(row)
            if not row["pair"] or not right:
                problems.append(f"{row['name']}: 反事实字段缺失")
        if gold in left or gold in right:
            problems.append(f"{row['name']}: gold 出现在自己的上下文里")
        if not row["input"].isascii() or not row["input"].isalpha():
            problems.append(f"{row['name']}: 输入不是纯字母拼音")
    for pair, members in by_pair.items():
        if len(members) != 2:
            problems.append(f"{pair}: 成员数 {len(members)} != 2")
            continue
        a, b = members
        if a["left"] != b["left"] or a["input"] != b["input"]:
            problems.append(f"{pair}: 左文/输入不一致")
        if a["right"] == b["right"]:
            problems.append(f"{pair}: 右文相同")
        if a["gold"] == b["gold"]:
            problems.append(f"{pair}: gold 相同")
        if a["gold"] in b["right"] or b["gold"] in a["right"]:
            problems.append(f"{pair}: 交叉泄漏")
    return {
        "problems": problems[:40],
        "problem_count": len(problems),
        "counts": dict(Counter(row["task"] for row in rows)),
        "pairs": len(by_pair),
    }


def check_old_overlap(rows: list[dict]) -> dict:
    if not OLD_CASES.exists():
        return {"available": False}
    old = []
    with OLD_CASES.open("r", encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            if not line or line.startswith("#") or line.startswith("name\t"):
                continue
            fields = line.split("\t")
            if len(fields) != 10:
                continue
            old.append({"task": fields[1], "left": fields[3], "right": fields[4],
                        "input": fields[5], "gold": fields[7], "replaced": fields[8]})
    old_text = {f"{r['left']}\x1f{r['gold']}\x1f{r['right']}" for r in old}
    old_inputs = {(r["task"], r["input"], r["left"]) for r in old}
    same_context = sum(1 for row in rows
                       if f"{row['left']}\x1f{row['gold']}\x1f{row['right']}" in old_text)
    same_input_left = sum(1 for row in rows
                          if (row["task"], row["input"], row["left"]) in old_inputs)
    same_gold = sum(1 for row in rows if row["gold"] in {r["gold"] for r in old})
    return {
        "available": True,
        "old_cases": len(old),
        "same_left_gold_right": same_context,
        "same_task_input_left": same_input_left,
        "same_gold_string": same_gold,
        "gold_string_overlap_rate": round(same_gold / max(1, len(rows)), 4),
    }


def case_windows(rows: list[dict]) -> dict[str, list[str]]:
    """泄漏复核窗口。

    ``long`` 是 ≥16 字的窗口(左文 8 字 + gold + 右文 8 字)。PI-05B 的分片隔离
    保证的就是 16 字 shingle 不跨 split,所以这一档命中必须是 0。
    ``short`` 是 10..15 字的窗口,只作参考:这么短的常见搭配在任何中文语料里都会
    重复出现,它命中说明不了文档重叠。
    """
    long_windows, short_windows = set(), set()
    for row in rows:
        window = row["left"][-8:] + row["gold"] + row["right"][:8]
        if len(window) >= 16:
            long_windows.add(window)
        elif len(window) >= 10:
            short_windows.add(window)
    return {"long": sorted(long_windows), "short": sorted(short_windows)}


def prepare_plain_splits() -> dict:
    """把训练分片解压到 /tmp 一次,后面 rg 只需扫明文。"""
    out = {}
    workdir = Path("/tmp/lueying-pi04a-out/leak")
    workdir.mkdir(parents=True, exist_ok=True)
    for split in TRAIN_SPLITS:
        if not split.exists():
            out[split.name] = {"available": False}
            continue
        plain = workdir / (split.stem.replace(".jsonl", "") + ".jsonl")
        if not plain.exists():
            with gzip.open(split, "rt", encoding="utf-8") as src, plain.open("w", encoding="utf-8") as dst:
                for line in src:
                    dst.write(line)
        out[split.name] = {"available": True, "plain": plain, "bytes": plain.stat().st_size}
    return out


def rg_hits(plain: Path, pattern_file: Path, mode: str) -> tuple[int, list[str]]:
    """mode=occ 统计命中次数,mode=examples 取示例。"""
    if mode == "occ":
        command = f"rg -a -F -f '{pattern_file}' -o '{plain}' | wc -l"
        proc = subprocess.run(command, shell=True, capture_output=True, text=True)
        value = proc.stdout.strip()
        return (int(value) if value.isdigit() else 0), []
    command = (f"rg -a -F -f '{pattern_file}' -o '{plain}' | sort | uniq -c "
               f"| sort -rn | head -5")
    proc = subprocess.run(command, shell=True, capture_output=True, text=True)
    return 0, [ln.strip() for ln in proc.stdout.splitlines() if ln.strip()]


def leak_windows(splits: dict, windows: dict[str, list[str]]) -> dict:
    result = {"long": {"checked": len(windows["long"]), "hits": 0, "splits": {}},
              "short": {"checked": len(windows["short"]), "hits": 0, "splits": {}},
              "hits": 0}
    for tier in ("long", "short"):
        pattern_file = Path(f"/tmp/lueying-pi04a-out/leak_windows_{tier}.txt")
        pattern_file.parent.mkdir(parents=True, exist_ok=True)
        pattern_file.write_text("\n".join(windows[tier]) + "\n", encoding="utf-8")
        for name, info in splits.items():
            if not info.get("available"):
                result[tier]["splits"][name] = {"available": False}
                continue
            occurrences, _ = rg_hits(info["plain"], pattern_file, "occ")
            _, examples = rg_hits(info["plain"], pattern_file, "examples")
            result[tier]["splits"][name] = {"occurrences": occurrences, "examples": examples[:3]}
            result[tier]["hits"] += occurrences
        result["hits" if tier == "long" else "short_hits"] = result[tier]["hits"]
    return result


def leaking_windows(splits: dict, windows: list[str]) -> set[str]:
    """返回真正在训练分片里出现过的窗口字面(用于把这些用例剔掉)。"""
    if not windows:
        return set()
    pattern_file = Path("/tmp/lueying-pi04a-out/leak_probe.txt")
    pattern_file.parent.mkdir(parents=True, exist_ok=True)
    pattern_file.write_text("\n".join(windows) + "\n", encoding="utf-8")
    found: set[str] = set()
    for info in splits.values():
        if not info.get("available"):
            continue
        command = f"rg -a -F -f '{pattern_file}' -o -N '{info['plain']}' | sort -u"
        proc = subprocess.run(command, shell=True, capture_output=True, text=True)
        found.update(line for line in proc.stdout.splitlines() if line.strip())
    return found


def leak_doc_ids(splits: dict, doc_ids: list[str]) -> dict:
    pattern_file = Path("/tmp/lueying-pi04a-out/leak_docids.txt")
    pattern_file.parent.mkdir(parents=True, exist_ok=True)
    # 带引号的整串 id:避免 huatuo:15 命中 huatuo:150 这种子串误报。
    pattern_file.write_text("\n".join(f'"{doc_id}"' for doc_id in doc_ids) + "\n",
                            encoding="utf-8")
    result = {"checked_ids": len(doc_ids), "splits": {}, "hits": 0}
    for name, info in splits.items():
        if not info.get("available"):
            result["splits"][name] = {"available": False}
            continue
        occurrences, _ = rg_hits(info["plain"], pattern_file, "occ")
        _, examples = rg_hits(info["plain"], pattern_file, "examples")
        result["splits"][name] = {"occurrences": occurrences, "examples": examples}
        result["hits"] += occurrences
    return result


# ---------------------------------------------------------------- 主流程


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="PI-04A edit_dev_v2 builder")
    parser.add_argument("--out-dir", type=Path, default=HOME / "edit_dev_v2")
    parser.add_argument("--max-left", type=int, default=16)
    parser.add_argument("--max-right", type=int, default=14)
    parser.add_argument("--min-char-freq", type=int, default=6)
    parser.add_argument("--per-doc-cap", type=int, default=3)
    parser.add_argument("--start-pct", type=int, default=0)  # 保留位
    parser.add_argument("--mid-pct", type=int, default=240)
    parser.add_argument("--replace-pct", type=int, default=400)
    parser.add_argument("--pairs", type=int, default=210)
    parser.add_argument("--target-start", type=int, default=480)
    parser.add_argument("--target-mid", type=int, default=760)
    parser.add_argument("--target-replace", type=int, default=760)
    parser.add_argument("--pair-min-gram", type=int, default=2)
    parser.add_argument("--pair-min-colloc", type=int, default=1)
    parser.add_argument("--skip-leak", dest="leak", action="store_false", default=True)
    parser.add_argument("--rng-seed", type=int, default=SEED)
    args = parser.parse_args(argv)

    args.out_dir.mkdir(parents=True, exist_ok=True)
    every, primary = load_readings()
    docs = load_documents()
    print(f"[in] 文档 {len(docs)} / {sum(len(d['text']) for d in docs)} 字 / 读音表 {len(every)} 字",
          file=sys.stderr)

    builder = Builder(every, primary, docs, args)
    builder.build_statistics()
    print(f"[in] 汉字 {len(builder.char_freq)} 种 / 三元组 {len(builder.gram_freq)} 种",
          file=sys.stderr)
    builder.cursor_cases()
    builder.counterfactual_pairs()
    rows = builder.finalize()

    # 与原 346 例的 gold 字面也一律不重合(比"整例不重合"更严)。
    old_golds = old_gold_strings()
    rows, dropped_old = drop_pairs(rows, lambda r: r["gold"] in old_golds)
    print(f"[filter] 与原 346 例 gold 字面撞车:丢掉 {dropped_old} 行", file=sys.stderr)

    dropped_leak = 0
    if args.leak:
        splits = prepare_plain_splits()
        for _round in range(3):
            windows = case_windows(rows)["long"]
            leaked = leaking_windows(splits, windows)
            if not leaked:
                break
            rows, dropped = drop_pairs(rows, lambda r, leaked=leaked: _window_of(r) in leaked)
            dropped_leak += dropped
            print(f"[filter] 16 字窗口命中训练分片:丢掉 {dropped} 行 "
                  f"(命中窗口 {len(leaked)})", file=sys.stderr)
        windows = case_windows(rows)
        leak = leak_windows(splits, windows)
        doc_leak = leak_doc_ids(splits, sorted({d["document_id"] for d in docs if d["document_id"]}))
    else:
        leak, doc_leak = {"skipped": True}, {"skipped": True}

    rows = name_rows(rows)
    structure = check_structure(rows)
    old = check_old_overlap(rows)

    full = write_edit_tsv(args.out_dir / "edit_dev_v2.tsv", rows, "real")
    no_right = write_edit_tsv(args.out_dir / "edit_dev_v2_no_right.tsv", rows, "empty")
    neutral = write_edit_tsv(args.out_dir / "edit_dev_v2_blank_control.tsv", rows, "neutral")
    rank_eval = write_rank_eval_tsv(args.out_dir / "edit_dev_v2_rank_eval.tsv", rows)

    manifest = {
        "schema": "lueying-edit-dev/2",
        "phase": "PI-04A",
        "seed": args.rng_seed,
        "source": {
            "corpus": str(CORPUS), "corpus_sha256": sha256_file(CORPUS),
            "readings": str(READINGS), "readings_sha256": sha256_file(READINGS),
            "docs": len(docs), "chars": sum(len(d["text"]) for d in docs),
        },
        "counts": structure["counts"],
        "pairs": structure["pairs"],
        "dropped": {"old_gold_collision": dropped_old, "leak_window": dropped_leak},
        "minimums_met": {
            "mid_sentence_insert_ge_600": structure["counts"].get("mid_sentence_insert", 0) >= 600,
            "selection_replace_ge_600": structure["counts"].get("selection_replace", 0) >= 600,
            "sentence_start_fill_ge_400": structure["counts"].get("sentence_start_fill", 0) >= 400,
            "counterfactual_pairs_ge_200": structure["pairs"] >= 200,
            "total_ge_2000": sum(structure["counts"].values()) >= 2000,
        },
        "variant_counts": dict(Counter(r["variant"] for r in rows)),
        "by_domain": dict(Counter(r["domain"] for r in rows)),
        "gold_len": dict(sorted(Counter(len(r["gold"]) for r in rows).items())),
        "left_len": dict(sorted(Counter(len(r["left"]) for r in rows).items())),
        "right_len": dict(sorted(Counter(len(r["right"]) for r in rows).items())),
        "structure": structure,
        "old_case_overlap": old,
        "leak_window_check": leak,
        "leak_doc_id_check": doc_leak,
        "files": {},
        "blank_control": {
            "neutral_right": [NEUTRAL_RIGHT_A, NEUTRAL_RIGHT_B],
            "note": "右文换成中性标点(无词义),冻结二进制可读;用于真实右文 vs 右文置空对照",
        },
        "no_right": {
            "note": "右文真置空;edit-eval 的 validate_facts 对 mid_sentence_insert / "
                    "sentence_start_fill / counterfactual_right 要求非空右文,当前冻结二进制"
                    "会拒绝这份表,留作 PI-04B 的跑数入口",
        },
    }
    for path in (full, no_right, neutral, rank_eval):
        manifest["files"][path.name] = {
            "sha256": sha256_file(path),
            "bytes": path.stat().st_size,
            "lines": sum(1 for _ in path.open("r", encoding="utf-8")),
        }
    (args.out_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    print(json.dumps({k: manifest[k] for k in
                      ("counts", "pairs", "variant_counts", "by_domain", "gold_len")},
                     ensure_ascii=False), file=sys.stderr)
    print(f"[leak] windows={leak.get('hits')} doc_ids={doc_leak.get('hits')}", file=sys.stderr)
    print(f"[old] {json.dumps(old, ensure_ascii=False)}", file=sys.stderr)
    for path in (full, neutral, no_right, rank_eval):
        print(f"[out] {path}", file=sys.stderr)
    if structure["problem_count"]:
        print(f"[!] 结构问题 {structure['problem_count']} 条: {structure['problems'][:5]}",
              file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
