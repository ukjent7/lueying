#!/usr/bin/env python3
"""Versioned public accuracy suites; full-suite results are cached by contract + binary.

Use --shard I/N with --partial-out on separate runners, then --merge to compare the
combined rows. A shard never certifies anything by itself; only the merged report gates.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import math
import random
import re
import subprocess
import tempfile
import time
from collections import Counter
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path

from bench_shared import ROOT, mcnemar_exact, normalize, read_result

PROTOCOL = "accuracy-v2"
BASE_REV = "a51ba9e8b91f370d6c460c0768391422766506ad"
DEV = ("eval-v2-dev.tsv", "eval-v3-dev.tsv")
TEST = ("eval-v2-test.tsv", "eval-v3-test.tsv")
SHARED = "eval-shared-v1.tsv"
EXPOSED = (*DEV, "eval-dev-v4.tsv", SHARED, "eval-extra-v1.tsv", "eval.txt", "eval-words.tsv")
# Order protects scarce strata from target/context de-duplication across strata.
QUOTAS = {
    "nightly": {"segment": 300, "noise": 500, "mixed": 600, "daily": 80, "clean": 520},
    "release": {"segment": 300, "noise": 500, "mixed": 600, "clean": 600},
}
MANIFESTS = {
    "nightly": "a94ef65b63c6e11f6d22e76582f1b2654652c23c8592f8d2ecd0e14271a4dcc7",
    "release": "ed9dfaeb46ae98a5c0664c85e8edcf63bc7408d8e10f1b1af73fd2f8b3b9b4c3",
}
STAGES = {"engine": "rank", "8m": "rank_8m", "settled": "rank_settled"}
RANKS = tuple(STAGES.values()) + tuple(f"strict_{s}" for s in STAGES.values())
VALUES = (*RANKS, "picks", "pages", "error_pos")
FULL_MARGIN = -0.02
KYSS_MARGIN = -0.02
FULL_ALPHA = 0.025  # Two co-primary intervals, Bonferroni family coverage >= .95.
CACHE_DIR = ROOT / "target" / "accuracy-cache"  # 同一份二进制/数据/用例清单只跑一次
BASE_SNAPSHOT = ROOT / "tools" / "accuracy-base-{suite}.json.gz"


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def digest(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


@dataclass(frozen=True)
class Case:
    corpus: str
    row: int
    category: str
    source: str
    keys: str
    gold: str
    context: str

    @property
    def ref(self) -> str:
        identity = (self.corpus, self.row, self.category, self.source, self.keys, self.gold, self.context)
        return sha(json.dumps(identity, ensure_ascii=False).encode())

    @property
    def intent(self) -> tuple[str, str]:
        # The legacy normalizer additionally merges 其它/其他. Use it conservatively
        # for de-duplication/overlap detection, not for scoring model ranks.
        return normalize(self.gold), self.context[-64:]

    @property
    def group(self) -> str:
        cat = self.category
        if cat == "daily":
            return "daily"
        if cat.startswith("chunk-full-"):
            return "segment"
        if cat.startswith(("chunk-fuzzy-", "chunk-typo-", "fuzzy-clause-", "typo-clause-")):
            return "noise"
        if cat.startswith(("word-initials-", "word-mixed-", "clause-mixed-")):
            return "mixed"
        if cat.startswith(("word-full-", "clause-full-")):
            return "clean"
        return ""


@lru_cache(maxsize=None)
def corpus(name: str) -> tuple[Case, ...]:
    result = []
    for text in (ROOT / "dicts" / name).read_text(encoding="utf-8").split("\n"):
        if not text or text.startswith("#"):
            continue
        fields = text.split("\t")
        if name in ("eval.txt", "eval-words.tsv") and len(fields) == 2:
            fields = ["legacy", name, *fields]
        if len(fields) not in (4, 5) or not all(fields[:4]) or "\r" in text:
            raise ValueError(f"{name}: malformed input at effective row {len(result) + 1}")
        result.append(Case(name, len(result), *fields[:4], fields[4] if len(fields) == 5 else ""))
    if not result:
        raise ValueError(f"{name}: empty corpus")
    return tuple(result)


@lru_cache(maxsize=1)
def overlap_annotations() -> dict[str, dict[str, list[str]]]:
    """Public exact overlap inventory; never reads user logs or the private archive."""
    result = {}
    for name in EXPOSED:
        rows = corpus(name)
        keyed = {(c.keys, c.intent[0]) for c in rows}
        exact = {(c.keys, c.intent) for c in rows}
        contextual = {c.intent for c in rows if c.intent[1]}
        for test_name in TEST:
            for c in corpus(test_name):
                kind = (
                    "same_key_gold_context" if (c.keys, c.intent) in exact else
                    "same_gold_context" if c.intent in contextual else
                    "same_key_gold_only" if (c.keys, c.intent[0]) in keyed else ""
                )
                if kind:
                    result.setdefault(c.ref, {}).setdefault(kind, []).append(name)
    return result


def choose(suite: str) -> tuple[list[tuple[Case, bool]], Counter]:
    names = (*DEV, SHARED) if suite != "release" else TEST
    overlap = overlap_annotations() if suite == "release" else {}
    used = set()
    picked = []
    excluded = Counter()
    for labels in overlap.values():
        if "same_key_gold_context" in labels or "same_gold_context" in labels:
            excluded["excluded_known_overlap"] += 1
        elif "same_key_gold_only" in labels:
            excluded["flagged_key_gold_only"] += 1
    for group, count in QUOTAS[suite].items():
        for domain in (("daily",) if group == "daily" else ("writing", "dialog")):
            quota = count if domain == "daily" else count // 2
            candidates = sorted(
                (c for name in names for c in corpus(name)
                 if c.group == group and (domain == "daily" or c.category.endswith(f"-{domain}"))
                 and re.fullmatch("[a-z]+", c.keys)),
                key=lambda c: c.ref,
            )
            added = 0
            for c in candidates:
                if c.intent in used or (overlap.get(c.ref, {}).keys() - {"same_key_gold_only"}):
                    continue
                picked.append((c, True))
                used.add(c.intent)
                added += 1
                if added == quota:
                    break
            if added != quota:
                raise ValueError(f"{suite}/{group}/{domain}: {added} of {quota} required unique targets")
    return picked, excluded


def payload(cases: list[tuple[Case, bool]]) -> str:
    return "".join(f"{c.category}\t{c.ref}\t{c.keys}\t{c.gold}\t{c.context}\t{int(settle)}\n"
                   for c, settle in cases)


def assets(root: Path) -> dict[str, str]:
    result = {}
    for script, subdir in (("fetch_dict.sh", ""), ("fetch_rerank.sh", "rerank")):
        text = (ROOT / "tools" / script).read_text(encoding="utf-8")
        pins = dict((name, checksum) for checksum, name in
                    re.findall(r"^[ \t]*fetch[ \t]+([0-9a-f]{64})[ \t]+(\S+)[ \t]*$", text, re.MULTILINE))
        required = ("main.pyd4", "collocation.bin") if not subdir else tuple(
            f"rerank-{tier}.{ext}" for tier in ("8m", "25m") for ext in ("ort", "model.json", "vocab.json")
        )
        for name in required:
            path = Path(subdir, name)
            actual = digest(root / path)
            if pins.get(name) != actual:
                raise ValueError(f"asset missing pin or checksum mismatch: {path} ({actual})")
            result[path.as_posix()] = actual
    return result


def provenance(suite: str) -> dict[str, str]:
    names = set((*DEV, SHARED) if suite != "release" else (*TEST, *EXPOSED))
    return {name: digest(ROOT / "dicts" / name) for name in sorted(names)}


def cache_file(suite: str, contract: dict, binary_sha: str, shard: tuple[int, int]) -> Path:
    key = sha(json.dumps(
        {"suite": suite, "contract": contract, "binary": binary_sha, "shard": shard},
        sort_keys=True, separators=(",", ":"),
    ).encode())
    return CACHE_DIR / f"{suite}-{key}.json"


def load_cached(path: Path, binary_sha: str, contract: dict, expected: dict) -> dict | None:
    try:
        cached = json.loads(path.read_text(encoding="utf-8"))
        if cached.get("binary") != binary_sha or cached.get("contract") != contract:
            return None
        validate(cached["rows"], expected)
        return cached
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        return None


def store_cached(path: Path, binary_sha: str, contract: dict, seconds: float, rows: dict) -> None:
    CACHE_DIR.mkdir(parents=True, exist_ok=True)
    payload = {"binary": binary_sha, "contract": contract, "seconds": seconds, "rows": rows}
    with tempfile.NamedTemporaryFile(
        "w", encoding="utf-8", dir=CACHE_DIR, prefix=f"{path.stem}-", suffix=".tmp", delete=False,
    ) as file:
        json.dump(payload, file, sort_keys=True, separators=(",", ":"))
        temp = Path(file.name)
    temp.replace(path)


def load_base_snapshot(suite: str, contract: dict) -> dict:
    """Frozen a51 rows; avoids compiling current bench against an old engine."""
    path = Path(str(BASE_SNAPSHOT).format(suite=suite))
    try:
        with gzip.open(path, "rt", encoding="utf-8") as file:
            payload = json.load(file)
    except (OSError, ValueError) as error:
        raise ValueError(f"cannot read base snapshot {path}: {error}") from error
    checks = (
        payload.get("schema") == "accuracy-base-v1",
        payload.get("suite") == suite,
        payload.get("protocol") == contract["protocol"],
        payload.get("revision") == contract["reference_revision"],
        payload.get("manifest") == contract["manifest"],
    )
    if not all(checks):
        raise ValueError(f"base snapshot contract mismatch: {path}")
    rows = payload.get("rows")
    if not isinstance(rows, dict):
        raise ValueError(f"invalid base snapshot rows: {path}")
    return rows


def run_arm(binary: Path, data: Path, inputs: str, cases: list[tuple[Case, bool]],
            suite: str, contract: dict, shard: tuple[int, int]) -> dict:
    expected = {c.ref: (c, settle) for c, settle in cases}
    binary_sha = digest(binary)
    cache = cache_file(suite, contract, binary_sha, shard)
    cached = load_cached(cache, binary_sha, contract, expected)
    if cached is not None:
        return {"binary": binary_sha, "seconds": cached.get("seconds", 0.0), "rows": cached["rows"], "cached": True}
    start = time.monotonic()
    # Never leave gold/candidate TSVs in uploadable paths, even on a failed comparison.
    with tempfile.TemporaryDirectory(prefix="lueying-accuracy-") as tmp:
        work = Path(tmp)
        (work / "accuracy.tsv").write_text(inputs, encoding="utf-8")
        command = [
            str(binary), "--dict", str(data / "main.pyd4"), "--gram", str(data / "collocation.bin"),
            "--rerank-dir", str(data / "rerank"), "--only-shared", "--accuracy", "--corpus", "accuracy.tsv",
        ]
        subprocess.run(command, check=True, cwd=work)
        out = work / "target" / "bench"
        if {p.name for p in out.iterdir()} != {"accuracy.0.tsv"}:
            raise ValueError("unexpected output set; expected exactly accuracy.0.tsv")
        meta, kind, rows = read_result(out / "accuracy.0.tsv")
        if meta.get("schema") != "lueying-bench-v2" or meta.get("corpus") != "accuracy" or kind != "items":
            raise ValueError("unexpected result schema, corpus or kind")
    results = {}
    for row in rows:
        ref = row["case_ref"]
        if ref in results or ref not in expected:
            raise ValueError(f"duplicate or unexpected case: {ref}")
        c, settle = expected[ref]
        if (row["category"], row["input"], row["expected"]) != (c.category, c.keys, c.gold):
            raise ValueError(f"case identity fields differ: {ref}")
        results[ref] = {field: int(row[field]) for field in VALUES}
        for field in ("ms", "ms_8m", "ms_25m"):
            ms = float(row[field])
            if not math.isfinite(ms) or ms < 0 or (field == "ms_25m" and not settle and ms != 0):
                raise ValueError(f"invalid {field}: {ref}")
    validate(results, expected)
    seconds = time.monotonic() - start
    store_cached(cache, binary_sha, contract, seconds, results)
    return {"binary": binary_sha, "seconds": seconds, "rows": results, "cached": False}


def validate(results: dict, expected: dict) -> None:
    if results.keys() != expected.keys():
        raise ValueError(f"case set differs: missing {len(expected.keys() - results.keys())}, "
                         f"extra {len(results.keys() - expected.keys())}")
    for ref, row in results.items():
        settle = expected[ref][1]
        if row.keys() != set(VALUES) or any(type(v) is not int for v in row.values()):
            raise ValueError(f"invalid result columns: {ref}")
        for field in RANKS:
            if field.endswith("settled") and not settle:
                if row[field] != -2:
                    raise ValueError(f"expected skipped 25M stage: {ref}")
            elif row[field] < -1:
                raise ValueError(f"missing result for {field}: {ref}")
        for rank in STAGES.values():
            if row[f"strict_{rank}"] >= 0 and not 0 <= row[rank] <= row[f"strict_{rank}"]:
                raise ValueError(f"strict/normalized ranks inconsistent: {ref}")
        if row["picks"] not in {-1, *range(1, 17)} or row["pages"] < 0:
            raise ValueError(f"invalid selection cost: {ref}")
        if row["error_pos"] < -1:
            raise ValueError(f"invalid error position: {ref}")


@lru_cache(maxsize=None)
def log_choose(n: int) -> tuple[float, ...]:
    return tuple(math.lgamma(n + 1) - math.lgamma(k + 1) - math.lgamma(n - k + 1)
                 for k in range(n + 1))


@lru_cache(maxsize=None)
def binomial_upper(n: int, k: int, tail: float) -> float:
    """Clopper–Pearson upper limit: solve Pr_p(X <= k) = tail."""
    if k == n:
        return 1.0
    if k == 0:
        return -math.expm1(math.log(tail) / n)
    lo, hi = k / n, 1.0
    coeffs = log_choose(n)
    if k + 1 > n - k:
        indices = range(k + 1, n + 1)
        target = 1 - tail
    else:
        indices = range(k + 1)
        target = tail
    for _ in range(35):
        p = (lo + hi) / 2
        log_p, log_q = math.log(p), math.log1p(-p)
        prob = math.fsum(math.exp(coeffs[i] + i * log_p + (n - i) * log_q) for i in indices)
        beyond = prob < target if indices.start == 0 else prob > target
        if beyond:
            hi = p
        else:
            lo = p
    return hi


def paired_interval(n: int, up: int, down: int, alpha: float) -> tuple[float, float]:
    # Four one-sided marginal bounds, union bound; conservative even with zero flips.
    tail = alpha / 4
    up_lo = 1 - binomial_upper(n, n - up, tail)
    up_hi = binomial_upper(n, up, tail)
    down_lo = 1 - binomial_upper(n, n - down, tail)
    down_hi = binomial_upper(n, down, tail)
    return max(-1.0, up_lo - down_hi), min(1.0, up_hi - down_lo)


def pair(scope: list[Case], before: dict, after: dict, metric: str, k: int,
         alpha: float) -> tuple[int, int, int, int, float, float, float, float]:
    old = new = up = down = 0
    for c in scope:
        a, b = before[c.ref][metric], after[c.ref][metric]
        was, now = (a >= 0, b >= 0) if metric == "picks" else (0 <= a < k, 0 <= b < k)
        old += was
        new += now
        up += now and not was
        down += was and not now
    n = len(scope)
    lo, hi = paired_interval(n, up, down, alpha)
    return old, new, up, down, (up - down) / n, mcnemar_exact(up, down), lo, hi


def kyss(picks: int, pages: int) -> float | None:
    """每个已选中的用例的理想选择键 / 实际选择键。

    picks 是数字键次数, pages 是翻页次数; 理想情况下每次都从当前页首项选,
    所以理想键数等于 picks。返回 None 表示这条用例没打出来。
    """
    if picks < 0:
        return None
    return picks / (picks + pages)


def _bucket(group: str) -> str:
    return group or "other"


def _length_bucket(chars: int) -> str:
    if chars <= 2:
        return "1-2"
    if chars <= 5:
        return "3-5"
    if chars <= 10:
        return "6-10"
    if chars <= 20:
        return "11-20"
    return "21+"


def _kyss_stats(
    scope: list[Case], base: dict, head: dict
) -> tuple[int, float, float, float, float, float, int, int]:
    # KySS 是语料级比值:总理想键 / 总实际键；不是每条用例比值的平均。
    rows = []
    base_stuck = head_stuck = 0
    for c in scope:
        bp, bg = base[c.ref]["picks"], base[c.ref]["pages"]
        hp, hg = head[c.ref]["picks"], head[c.ref]["pages"]
        base_stuck += bp < 0
        head_stuck += hp < 0
        if bp >= 0 and hp >= 0:
            rows.append((bp, bg, hp, hg))
    if not rows:
        return 0, 0.0, 0.0, 0.0, 0.0, 0.0, base_stuck, head_stuck
    base_keys = base_pages = head_keys = head_pages = 0
    for base_keys_i, base_pages_i, head_keys_i, head_pages_i in rows:
        base_keys += base_keys_i
        base_pages += base_pages_i
        head_keys += head_keys_i
        head_pages += head_pages_i
    before = base_keys / (base_keys + base_pages)
    after = head_keys / (head_keys + head_pages)
    # 固定种子，报告可复现；bootstrap 单位是用例，不是独立用户。
    rng = random.Random(20261129)
    n = len(rows)
    observed = after - before
    boot = []
    for _ in range(500):
        sample = [rows[rng.randrange(n)] for _ in range(n)]
        # 同一份 sample 只走一次循环；整数求和对顺序不敏感，输出与逐列扫四遍完全一致。
        bp = bg = hp = hg = 0
        for base_keys, base_pages, head_keys, head_pages in sample:
            bp += base_keys
            bg += base_pages
            hp += head_keys
            hg += head_pages
        boot.append(hp / (hp + hg) - bp / (bp + bg))
    boot.sort()
    lo = boot[int(0.025 * (len(boot) - 1))]
    hi = boot[int(0.975 * (len(boot) - 1))]
    return n, before, after, observed, lo, hi, base_stuck, head_stuck


def _selection_row(label: str, scope: list[Case], base: dict, head: dict) -> str:
    n, before, after, observed, lo, hi, base_stuck, head_stuck = _kyss_stats(scope, base, head)
    if n == 0:
        return f"| {label} | 0 | - | - | - | - | {base_stuck} | {head_stuck} |"
    return (
        f"| {label} | {n} | {before:.3f} | {after:.3f} | {100 * observed:+.2f} | "
        f"[{100 * lo:+.2f}, {100 * hi:+.2f}] | {base_stuck} | {head_stuck} |"
    )


def selection_report(cases: list[Case], base: dict, head: dict) -> list[str]:
    header = (
        "| Group | n | Base KySS | Head KySS | Delta pp | 95% CI pp | Base stuck | Head stuck |\n"
        "|---|---:|---:|---:|---:|---:|---:|---:|"
    )
    lines = [
        "### Selection cost (KySS, adaptive candidate strip)",
        "",
        "KySS = 语料总理想选择键 / 总实际选择键；按候选条真实自适应页大小计，1 表示每次都在当前页首项，翻页越多越低。",
        "Delta 为 Head - Base；CI 是固定种子的用例级 bootstrap 95% 区间，不是独立用户置信区间。",
        "",
        header,
    ]
    groups = sorted({"all", *(_bucket(c.group) for c in cases)})
    for group in groups:
        scope = cases if group == "all" else [c for c in cases if _bucket(c.group) == group]
        lines.append(_selection_row(group, scope, base, head))

    lines += [
        "",
        "### KySS by expected length",
        "",
        "| Chars | n | Base KySS | Head KySS | Delta pp | 95% CI pp | Base stuck | Head stuck |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for bucket in ("1-2", "3-5", "6-10", "11-20", "21+"):
        scope = [c for c in cases if _length_bucket(len(c.gold)) == bucket]
        lines.append(_selection_row(bucket, scope, base, head))

    lines += [
        "",
        "### First error position",
        "",
        "只为 top-1 未命中的用例统计首个位置（字），用于发现长句中段的结构性错误。",
        "",
        "| First error | Base misses | Head misses |",
        "|---|---:|---:|",
    ]
    buckets = ["0", "1", "2", "3-5", "6-10", "11+"]
    for bucket in buckets:
        counts = []
        for arm in (base, head):
            count = 0
            for c in cases:
                pos = arm[c.ref]["error_pos"]
                if pos < 0:
                    continue
                if bucket == "0" and pos == 0:
                    count += 1
                elif bucket == "1" and pos == 1:
                    count += 1
                elif bucket == "2" and pos == 2:
                    count += 1
                elif bucket == "3-5" and 3 <= pos <= 5:
                    count += 1
                elif bucket == "6-10" and 6 <= pos <= 10:
                    count += 1
                elif bucket == "11+" and pos >= 11:
                    count += 1
            counts.append(count)
        lines.append(f"| {bucket} | {counts[0]} | {counts[1]} |")
    return lines


def _kyss_failures(cases: list[Case], base: dict, head: dict) -> list[str]:
    n, before, after, delta, _, hi, _, _ = _kyss_stats(cases, base, head)
    if n == 0 or hi >= KYSS_MARGIN:
        return []
    return [
        f"all KySS: upper bound {hi:+.2%} below -2 pp "
        f"(base {before:.3f}, head {after:.3f}, delta {100 * delta:+.2f} pp)"
    ]


def compare(suite: str, cases: list[tuple[Case, bool]], base: dict, head: dict) -> tuple[list[str], list[str]]:
    lines = [
        "### Paired accuracy",
        "",
        "| Scope | Metric | n | Base hits | Head hits | + | - | Delta pp | Paired CI pp | Exact p |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    failures = []
    decisions = []
    all_cases = [c for c, _ in cases]
    clean = [c for c in all_cases if c.group in ("daily", "clean")]
    settled = [c for c, enabled in cases if enabled]
    scopes = [(name, "all", all_cases if name != "settled" else settled) for name in STAGES]
    phase = "settled"
    scopes.append((phase, "clean", clean))
    for stage, label, scope in scopes:
        for mode in ("normalized", "strict"):
            for k in (1, 5):
                metric = ("" if mode == "normalized" else "strict_") + STAGES[stage]
                primary = mode == "normalized" and stage == phase and k == 1 and label in ("all", "clean")
                alpha = FULL_ALPHA if primary else 0.05
                old, new, up, down, diff, p, lo, hi = pair(scope, base, head, metric, k, alpha)
                width = f"{100 * (1 - alpha):g}%"
                lines.append(f"| {stage}/{label} | {mode} P@{k}{' *' if primary else ''} | {len(scope)} "
                             f"| {old} | {new} | {up} | {down} | {100 * diff:+.2f} "
                             f"| {width} [{100 * lo:+.2f}, {100 * hi:+.2f}] | {p:.4g} |")
                if not primary:
                    continue
                name = f"{stage}/{label} P@{k}"
                if hi < FULL_MARGIN:
                    failures.append(f"{name}: upper bound {hi:+.2%} below -2 pp")
                elif lo > FULL_MARGIN:
                    decisions.append(f"{name}: proxy non-inferiority above -2 pp")
                else:
                    message = f"{name}: inconclusive at -2 pp"
                    (failures if suite == "release" else decisions).append(message)
    old, new, up, down, diff, p, lo, hi = pair(all_cases, base, head, "picks", 0, 0.05)
    lines.append(f"| settled/all | Oracle completion | {len(all_cases)} "
                 f"| {old} | {new} | {up} | {down} | {100 * diff:+.2f} "
                 f"| 95% [{100 * lo:+.2f}, {100 * hi:+.2f}] | {p:.4g} |")
    lines += ["", "Oracle-completion losses are newly stuck cases; these are not measured user costs."]
    for name, arm in (("Base", base), ("Head", head)):
        completed = [c for c in all_cases if arm[c.ref]["picks"] >= 0]
        if completed:
            keys = sum(len(c.keys) + arm[c.ref]["picks"] + arm[c.ref]["pages"] for c in completed)
            chars = sum(len(c.gold) for c in completed)
            lines.append(f"- {name}: conditional oracle keys/character {keys / chars:.3f}; "
                         f"stuck {len(all_cases) - len(completed)}/{len(all_cases)}.")
    lines += selection_report(all_cases, base, head)
    failures += _kyss_failures(all_cases, base, head)
    lines += ["", "### Diagnostic cells (no gates)",
              "", "| Cell | n | Base/Head P@1 hits | P@1 delta 95% CI pp | + / - P@1 "
              "| Base/Head P@5 hits | P@5 delta 95% CI pp | + / - P@5 | Warning |",
              "|---|---:|---:|---:|---:|---:|---:|---:|---|"]
    for category in sorted({c.category for c in all_cases}):
        subset = [c for c in all_cases if c.category == category]
        cells = []
        for k in (1, 5):
            old, new, up, down, _, _, lo, hi = pair(subset, base, head, STAGES[phase], k, 0.05)
            cells.append(f"{old}/{new} | [{100 * lo:+.2f}, {100 * hi:+.2f}] | {up} / {down}")
        warning = f"small n; one case = {100 / len(subset):.2f} pp" if len(subset) < 50 else ""
        lines.append(f"| {category} | {len(subset)} | {' | '.join(cells)} | {warning} |")
    return lines + ["", *(f"- {message}" for message in decisions)], failures


def parse_shard(text: str) -> tuple[int, int]:
    try:
        at, total = (int(part) for part in text.split("/", 1))
    except (TypeError, ValueError):
        raise argparse.ArgumentTypeError("--shard must be I/N")
    if total < 1 or not 0 <= at < total:
        raise argparse.ArgumentTypeError("--shard must be I/N with 0 <= I < N")
    return at, total


def report_head(suite: str, cases: list[tuple[Case, bool]], contract: dict,
                overlap: Counter) -> list[str]:
    lines = [f"# Accuracy: {suite} ({PROTOCOL})", ""]
    lines += [
        f"- Manifest SHA-256: `{contract['manifest']}`",
        f"- Pinned comparison revision: `{BASE_REV}`",
        f"- Cases: {len(cases)} unique normalized target/context proxies; "
        f"8M enabled {len(cases)}, 25M enabled {sum(settle for _, settle in cases)}.",
    ]
    if suite == "release":
        labels = overlap_annotations()
        flagged = sum("same_key_gold_only" in labels.get(c.ref, {}) for c, _ in cases)
        lines += [f"- Public test pool: {sum(len(corpus(name)) for name in TEST)}; "
                  f"known exact overlaps excluded: {overlap['excluded_known_overlap']}; "
                  f"key/gold-only flags: {overlap['flagged_key_gold_only']} pool, {flagged} selected; "
                  "private acceptance not run."]
    else:
        lines.append("- Dev/public regression data only; not an independent holdout.")
    lines += [f"- Assets: `{json.dumps(contract['assets'], sort_keys=True)}`", ""]
    lines += [f"- Input files: `{json.dumps(provenance(suite), sort_keys=True)}`", ""]
    return lines


def report_footer(failures: list[str], seconds: float, label: str = "evaluation only") -> list[str]:
    return [
        "", "* denotes a co-primary gate metric. No significance gates on diagnostic cells.",
        "Full gate: normalized settled P@1 overall and clean, with simultaneous 97.5% "
        "paired intervals per endpoint and a -2 pp margin. Crossing the margin is "
        "inconclusive (warning in nightly, stop in release).",
        "Selection-cost guardrail: corpus-level KySS all may not fall more than 2 pp "
        "below base (bootstrap 95% upper bound must stay above -2 pp).",
        "Intervals: paired difference from Bonferroni-combined exact binomial bounds; "
        "intervals and exact McNemar p-values use an independent proxy-unit model, not independent users/sessions.",
        "Power illustration (two-sided alpha=.05, 80%, no multiplicity adjustment): "
        "at 10% discordance, 300 independent pairs detect ~5.1 pp and 2,000 ~2.0 pp; "
        "at 20%, ~7.2 pp and ~2.8 pp. This is not power for non-inferiority.",
        f"Wall time ({label}): {seconds:.2f}s.", "",
        *(f"FAIL: {msg}" for msg in failures),
        "Result: FAIL" if failures else "Result: PASS",
    ]


def emit_report(args: argparse.Namespace, report: list[str]) -> None:
    text = "\n".join(report) + "\n"
    if args.report:
        args.report.write_text(text, encoding="utf-8")
    print(text, end="")


def merge_provenance(parts: list[dict]) -> dict[str, str]:
    """Merged shards must come from one head binary and one base binary.

    A per-shard binary mix is not a wider measurement of the same thing: rank
    deltas, McNemar pairs, and the KySS bootstrap would compare different
    engines. Keep the identity in the report and fail before computing stats.
    """
    result = {}
    for field in ("head_binary", "base_binary"):
        values = {part.get(field) for part in parts}
        if None in values or "" in values:
            raise ValueError(f"partial is missing {field}")
        if len(values) != 1:
            raise ValueError(f"mixed {field} identities: {sorted(values)}")
        result[field] = next(iter(values))
    return result


def merge(args: argparse.Namespace) -> int:
    suite = args.suite
    t0 = time.monotonic()
    try:
        parts = [json.loads(path.read_text(encoding="utf-8")) for path in args.merge]
        if not parts:
            raise ValueError("no partial files")
        binaries = merge_provenance(parts)
        contract = parts[0]["contract"]
        if contract.get("protocol") != PROTOCOL or contract.get("reference_revision") != BASE_REV:
            raise ValueError("partial contract has an unexpected protocol or reference revision")
        total = parts[0]["shard"][1]
        seen = {}
        base = {}
        head = {}
        for part in parts:
            if part.get("suite") != suite:
                raise ValueError(f"partial suite differs: {part.get('suite')} != {suite}")
            if part.get("contract") != contract:
                raise ValueError("partial contract differs")
            at, count = part["shard"]
            if count != total:
                raise ValueError(f"partial shard count differs: {count} != {total}")
            if at in seen:
                raise ValueError(f"duplicate shard: {at}")
            seen[at] = part
            for key, target in (("base", base), ("head", head)):
                for ref, row in part[key].items():
                    if ref in target:
                        raise ValueError(f"duplicate case: {ref}")
                    target[ref] = row
        if set(seen) != set(range(total)):
            raise ValueError(f"shards do not cover 0..{total - 1}: {sorted(seen)}")
        cases, overlap = choose(suite)
        expected = {c.ref: (c, settle) for c, settle in cases}
        if sha(payload(cases).encode()) != contract["manifest"]:
            raise ValueError("case manifest mismatch")
        validate(base, expected)
        validate(head, expected)
        report = report_head(suite, cases, contract, overlap)
        report += [f"- Shards: {total}; merged {len(base)} base / {len(head)} head rows; "
                   f"head binary `{binaries['head_binary']}`; "
                   f"base binary `{binaries['base_binary']}`.", ""]
        stats, failures = compare(suite, cases, base, head)
        report.extend(stats)
        report.extend(report_footer(failures, time.monotonic() - t0, "merge only"))
    except (OSError, ValueError, KeyError, TypeError) as error:
        failures = [f"Incomplete merge: {error}"]
        report = [f"# Accuracy: {suite} ({PROTOCOL})", ""]
        report.extend(report_footer(failures, time.monotonic() - t0, "merge only"))
    emit_report(args, report)
    return int(bool(failures))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=(*QUOTAS, "overlap"))
    parser.add_argument("--bin", type=Path)
    parser.add_argument("--base-bin", type=Path,
                        help="optional; otherwise use the frozen tools/accuracy-base-<suite>.json.gz")
    parser.add_argument("--data", type=Path, default=ROOT / "data")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--shard", type=parse_shard, default=(0, 1),
                        help="只跑 I/N 片；配合 --partial-out 供 --merge 合并")
    parser.add_argument("--partial-out", type=Path)
    parser.add_argument("--merge", nargs="+", type=Path,
                        help="合并多个 --partial-out 文件并出完整报告")
    args = parser.parse_args()
    if args.suite == "overlap":
        print(json.dumps(overlap_annotations(), sort_keys=True, indent=1))
        return 0
    if args.merge:
        return merge(args)
    suite = args.suite
    if not args.bin:
        parser.error("--bin is required")
    if args.shard != (0, 1) and not args.partial_out:
        parser.error("--partial-out is required with --shard")
    t0 = time.monotonic()
    report = [f"# Accuracy: {suite} ({PROTOCOL})", ""]
    failures = []
    try:
        cases, overlap = choose(suite)
        full_spec = payload(cases)
        manifest = sha(full_spec.encode())
        if manifest != MANIFESTS[suite]:
            raise ValueError(f"{suite} manifest changed: {manifest}")
        contract = {
            "protocol": PROTOCOL, "manifest": manifest, "assets": assets(args.data),
            "reference_revision": BASE_REV,
        }
        selected = [(c, settle) for index, (c, settle) in enumerate(cases)
                    if index % args.shard[1] == args.shard[0]]
        spec = payload(selected)
        head = run_arm(args.bin.resolve(), args.data.resolve(), spec, selected, suite, contract, args.shard)
        if args.base_bin:
            base = run_arm(args.base_bin.resolve(), args.data.resolve(), spec, selected, suite, contract, args.shard)
        else:
            frozen = load_base_snapshot(suite, contract)
            validate(frozen, {c.ref: (c, settle) for c, settle in cases})
            base = {
                "binary": f"snapshot:{contract['reference_revision']}",
                "seconds": 0.0,
                "rows": {c.ref: frozen[c.ref] for c, _ in selected},
                "cached": True,
            }
        if args.partial_out:
            partial = {
                "suite": suite, "contract": contract, "shard": list(args.shard),
                "head_binary": head["binary"], "base_binary": base["binary"],
                "head": head["rows"], "base": base["rows"],
            }
            args.partial_out.parent.mkdir(parents=True, exist_ok=True)
            args.partial_out.write_text(json.dumps(partial, sort_keys=True, separators=(",", ":")) + "\n",
                                        encoding="utf-8")
            print(f"# Accuracy shard {args.shard[0]}/{args.shard[1]} ({suite})")
            print(f"- Cases: {len(selected)}; head {head['seconds']:.2f}s; base {base['seconds']:.2f}s")
            return 0
        report = report_head(suite, cases, contract, overlap)
        head_time = f"cached (original {head['seconds']:.2f}s)" if head.get("cached") else f"{head['seconds']:.2f}s"
        base_time = f"cached (original {base['seconds']:.2f}s)" if base.get("cached") else f"{base['seconds']:.2f}s"
        report += [f"- Head run: {head_time}; binary SHA-256 `{head['binary']}`."]
        if args.base_bin:
            report += [f"- Base (local reference arm): {base_time}; binary SHA-256 `{base['binary']}`."]
        else:
            report += [f"- Base: frozen snapshot `{contract['reference_revision']}`; "
                       "no base compile in CI."]
        report += [""]
        stats, failures = compare(suite, cases, base["rows"], head["rows"])
        report.extend(stats)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError, SystemExit) as error:
        failures.append(f"Incomplete evaluation: {error}")
    report.extend(report_footer(failures, time.monotonic() - t0))
    emit_report(args, report)
    return int(bool(failures))


if __name__ == "__main__":
    raise SystemExit(main())
