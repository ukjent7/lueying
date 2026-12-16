#!/usr/bin/env python3
"""Aggregate ``lueying-bench rank-eval --ablate`` output into a structured report.

Input is the pair of files written by the diagnostic ablation entry point:

  - ``--meta``       ``*-ablate.json``: assets, per-arm masks, tree metadata and
                     the Rust-side per-arm counters (used here only as a
                     cross-check of this script's own aggregation).
  - ``--cases-jsonl`` per-case truth: candidate indices, ranks, bucket, gold
                     state, scored/unscored overtake counts. No candidate text
                     and no personal data is stored or read.

Outputs (``--out-dir``):

  - ``report.json``  every metric per arm, per bucket, per gold state, plus
                     paired bootstrap 95% intervals against the reference arm.
  - ``summary.md``   the same numbers as human-readable tables.

Statistical conventions are fixed and documented in ``report.json -> method``:

  * Top1/Top5 are measured on the **published** order (the same order the
    acceptance gate uses), not on the pre-publish order.
  * ``rescue`` = baseline Top1 wrong and arm Top1 right; ``damage`` = the
    opposite; ``net`` = rescue - damage.
  * ``scored overtakes unscored`` counts candidate pairs of different role
    whose relative order flips against the base-score order; see
    ``crates/bench/src/rank_eval.rs::overtakes`` for the exact definition.
  * Paired bootstrap resamples **cases** (not arms) 2,000 times with a fixed
    seed, so the interval is over the paired per-case difference.

Only the Python standard library is required.
"""

from __future__ import annotations

import argparse
import json
import random
import statistics
import sys
from collections import defaultdict
from pathlib import Path
from typing import Any

BOOTSTRAP_ROUNDS = 2000
BOOTSTRAP_SEED = 20261214
CI_LOW = 0.025
CI_HIGH = 0.975

# 参考臂:消融臂相对谁做配对 bootstrap。
REFERENCE_OF = {
    "A1": "A0",
    "A2": "A0",
    "A3": "A0",
    "B1": "B0",
    "B2": "B0_w1",
    "B2G": "B0_w1",
}


def parse_expect(raw: str | None) -> dict[str, int]:
    """``A0=4142,B0=3669`` → ``{"A0": 4142, "B0": 3669}``."""
    out: dict[str, int] = {}
    if not raw:
        return out
    for chunk in raw.split(","):
        chunk = chunk.strip()
        if not chunk:
            continue
        key, _, value = chunk.partition("=")
        out[key.strip()] = int(value)
    return out


def load_cases(path: Path) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    with path.open(encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            rows.append(json.loads(line))
    return rows


def arm_keys(rows: list[dict[str, Any]]) -> list[str]:
    keys: list[str] = []
    for row in rows:
        for key in row.get("arms", {}):
            if key not in keys:
                keys.append(key)
    return keys


def gold_state(row: dict[str, Any]) -> str:
    if row.get("gold_admitted"):
        return "admitted"
    if row.get("gold_in_pool"):
        return "in_pool_not_admitted"
    return "unreachable"


GOLD_STATE_LABEL = {
    "admitted": "已准入",
    "in_pool_not_admitted": "在池未准入",
    "unreachable": "不可达",
}


class Tally:
    """One (arm, subset) counter block."""

    __slots__ = (
        "total",
        "top1",
        "top5",
        "rr_sum",
        "published",
        "rescue",
        "damage",
        "scored_over",
        "unscored_over",
        "scored_pairs",
        "cases_with_scored_over",
        "cases_with_unscored_over",
        "tree_applied",
        "diag_order_mismatch",
    )

    def __init__(self) -> None:
        self.total = 0
        self.top1 = 0
        self.top5 = 0
        self.rr_sum = 0.0
        self.published = 0
        self.rescue = 0
        self.damage = 0
        self.scored_over = 0
        self.unscored_over = 0
        self.scored_pairs = 0
        self.cases_with_scored_over = 0
        self.cases_with_unscored_over = 0
        self.tree_applied = 0
        self.diag_order_mismatch = 0

    def add(self, row: dict[str, Any], outcome: dict[str, Any] | None) -> None:
        self.total += 1
        if outcome is None:
            return
        rank = outcome.get("rank")
        head = outcome.get("head")
        if head is not None:
            self.published += 1
        if rank == 0:
            self.top1 += 1
        if rank is not None and rank < 5:
            self.top5 += 1
        if rank is not None:
            self.rr_sum += 1.0 / (rank + 1)
        if outcome.get("tree"):
            self.tree_applied += 1
        if not outcome.get("diag_order_matches_engine", True):
            self.diag_order_mismatch += 1
        base_correct = row.get("baseline", {}).get("rank") == 0
        arm_correct = rank == 0
        if base_correct and not arm_correct:
            self.damage += 1
        elif arm_correct and not base_correct:
            self.rescue += 1
        scored = int(outcome.get("scored") or 0)
        unscored = int(outcome.get("unscored") or 0)
        self.scored_pairs += scored * unscored
        scored_over = int(outcome.get("scored_overtakes_unscored") or 0)
        unscored_over = int(outcome.get("unscored_overtakes_scored") or 0)
        self.scored_over += scored_over
        self.unscored_over += unscored_over
        if scored_over:
            self.cases_with_scored_over += 1
        if unscored_over:
            self.cases_with_unscored_over += 1

    def to_json(self) -> dict[str, Any]:
        total = self.total or 1
        return {
            "total": self.total,
            "published": self.published,
            "top1": self.top1,
            "top1_pct": 100.0 * self.top1 / total,
            "top5": self.top5,
            "top5_pct": 100.0 * self.top5 / total,
            "mrr": self.rr_sum / total,
            "rescue": self.rescue,
            "damage": self.damage,
            "net": self.rescue - self.damage,
            "tree_applied_pct": 100.0 * self.tree_applied / total,
            "diag_order_mismatch": self.diag_order_mismatch,
            "overtakes": {
                "scored_overtakes_unscored": self.scored_over,
                "unscored_overtakes_scored": self.unscored_over,
                "scored_unscored_pairs": self.scored_pairs,
                "scored_overtakes_per_1000_pairs": (
                    1000.0 * self.scored_over / self.scored_pairs if self.scored_pairs else None
                ),
                "unscored_overtakes_per_1000_pairs": (
                    1000.0 * self.unscored_over / self.scored_pairs if self.scored_pairs else None
                ),
                "cases_with_scored_overtake_pct": 100.0 * self.cases_with_scored_over / total,
                "cases_with_unscored_overtake_pct": 100.0
                * self.cases_with_unscored_over
                / total,
                "scored_overtakes_per_case": self.scored_over / total,
                "unscored_overtakes_per_case": self.unscored_over / total,
            },
        }


def head_disagreement(rows: list[dict[str, Any]], key: str) -> dict[str, Any]:
    """基础第一名 vs 神经第一名(融合全序首位)一致/分歧时的正确率。"""
    agree = {"cases": 0, "arm_top1": 0, "base_top1": 0}
    disagree = {
        "cases": 0,
        "arm_top1": 0,
        "base_top1": 0,
        "both": 0,
        "arm_only": 0,
        "base_only": 0,
        "neither": 0,
    }
    for row in rows:
        outcome = row.get("arms", {}).get(key)
        if outcome is None:
            continue
        arm_head = outcome.get("head")
        base_head = row.get("base_head")
        arm_correct = outcome.get("rank") == 0
        base_correct = row.get("baseline", {}).get("rank") == 0
        if arm_head is not None and arm_head == base_head:
            agree["cases"] += 1
            agree["arm_top1"] += int(arm_correct)
            agree["base_top1"] += int(base_correct)
            continue
        disagree["cases"] += 1
        disagree["arm_top1"] += int(arm_correct)
        disagree["base_top1"] += int(base_correct)
        if arm_correct and base_correct:
            disagree["both"] += 1
        elif arm_correct:
            disagree["arm_only"] += 1
        elif base_correct:
            disagree["base_only"] += 1
        else:
            disagree["neither"] += 1

    def pct(part: int, whole: int) -> float | None:
        return 100.0 * part / whole if whole else None

    return {
        "definition": (
            "base_head = 基础分第一位(核心 base_top1 规则);"
            "head = 该臂融合全序第一位(发布前);两者文本不同即分歧。"
            "正确率按发布后 Top1 判定。"
        ),
        "agree": {
            "cases": agree["cases"],
            "arm_top1_pct": pct(agree["arm_top1"], agree["cases"]),
            "base_top1_pct": pct(agree["base_top1"], agree["cases"]),
        },
        "disagree": {
            "cases": disagree["cases"],
            "share_pct": pct(disagree["cases"], agree["cases"] + disagree["cases"]),
            "arm_top1_pct": pct(disagree["arm_top1"], disagree["cases"]),
            "base_top1_pct": pct(disagree["base_top1"], disagree["cases"]),
            "both_correct": disagree["both"],
            "arm_only_correct": disagree["arm_only"],
            "base_only_correct": disagree["base_only"],
            "neither_correct": disagree["neither"],
        },
    }


def per_case_vectors(rows: list[dict[str, Any]], key: str) -> dict[str, list[float]]:
    top1: list[float] = []
    top5: list[float] = []
    rr: list[float] = []
    for row in rows:
        outcome = row.get("arms", {}).get(key)
        rank = None if outcome is None else outcome.get("rank")
        top1.append(1.0 if rank == 0 else 0.0)
        top5.append(1.0 if (rank is not None and rank < 5) else 0.0)
        rr.append(0.0 if rank is None else 1.0 / (rank + 1))
    return {"top1": top1, "top5": top5, "mrr": rr}


def bootstrap_paired(
    arm: list[float],
    reference: list[float],
    rng: random.Random,
) -> dict[str, float | None]:
    """Paired bootstrap over cases; returns percentile CI of the mean delta."""
    n = len(arm)
    if n == 0:
        return {"mean": None, "low": None, "high": None}
    diff = [a - r for a, r in zip(arm, reference)]
    observed = statistics.fmean(diff)
    if all(value == 0.0 for value in diff):
        return {"mean": 0.0, "low": 0.0, "high": 0.0}
    means: list[float] = []
    for _ in range(BOOTSTRAP_ROUNDS):
        # `choices` 是 C 实现的等概率抽样,与逐次 `randrange` 的重采样等价,
        # 但在 7,746 例 × 2,000 轮的量级下快一个数量级。
        means.append(statistics.fmean(rng.choices(diff, k=n)))
    means.sort()
    low = means[int(CI_LOW * (BOOTSTRAP_ROUNDS - 1))]
    high = means[int(CI_HIGH * (BOOTSTRAP_ROUNDS - 1))]
    return {"mean": observed, "low": low, "high": high}


def bootstrap_block(
    rows: list[dict[str, Any]],
    key: str,
    reference: str,
    rng: random.Random,
) -> dict[str, Any]:
    arm_vectors = per_case_vectors(rows, key)
    ref_vectors = per_case_vectors(rows, reference)
    out: dict[str, Any] = {
        "reference": reference,
        "rounds": BOOTSTRAP_ROUNDS,
        "seed": BOOTSTRAP_SEED,
        "unit": "case (paired)",
        "ci": f"{int((CI_HIGH - CI_LOW) * 100)}% percentile",
    }
    for metric in ("top1", "top5", "mrr"):
        result = bootstrap_paired(arm_vectors[metric], ref_vectors[metric], rng)
        scale = 100.0 if metric in ("top1", "top5") else 1.0
        unit = "pp" if metric in ("top1", "top5") else "mrr"
        out[metric] = {
            "delta": None if result["mean"] is None else result["mean"] * scale,
            "low": None if result["low"] is None else result["low"] * scale,
            "high": None if result["high"] is None else result["high"] * scale,
            "unit": unit,
            "excludes_zero": (
                None
                if result["low"] is None
                else (result["low"] > 0.0) or (result["high"] < 0.0)
            ),
        }
    return out


def summarize_arm(
    rows: list[dict[str, Any]],
    key: str,
) -> dict[str, Any]:
    overall = Tally()
    by_bucket: dict[str, Tally] = defaultdict(Tally)
    by_register: dict[str, Tally] = defaultdict(Tally)
    by_gold: dict[str, Tally] = defaultdict(Tally)
    for row in rows:
        outcome = row.get("arms", {}).get(key)
        overall.add(row, outcome)
        by_bucket[row.get("bucket", "?")].add(row, outcome)
        by_register[row.get("register", "")].add(row, outcome)
        by_gold[gold_state(row)].add(row, outcome)
    return {
        "overall": overall.to_json(),
        "by_bucket": {name: tally.to_json() for name, tally in sorted(by_bucket.items())},
        "by_register": {
            name: tally.to_json() for name, tally in sorted(by_register.items()) if name
        },
        "by_gold_state": {
            GOLD_STATE_LABEL.get(name, name): tally.to_json()
            for name, tally in sorted(by_gold.items())
        },
        "head_disagreement": head_disagreement(rows, key),
    }


def check_invariants(rows: list[dict[str, Any]], keys: list[str]) -> dict[str, Any]:
    """证明各臂共享同一帧 / 同一准入名单 / 同一批次,并核对逐例自洽性。"""
    with_frame = sum(1 for row in rows if row.get("pool_size", 0) > 0)
    per_arm_missing = {key: 0 for key in keys}
    diag_mismatch = {key: 0 for key in keys}
    rank_out_of_range = {key: 0 for key in keys}
    for row in rows:
        admitted = row.get("admitted_count", 0)
        for key in keys:
            outcome = row.get("arms", {}).get(key)
            if outcome is None:
                if row.get("pool_size", 0) > 0:
                    per_arm_missing[key] += 1
                continue
            if not outcome.get("diag_order_matches_engine", True):
                diag_mismatch[key] += 1
            rank = outcome.get("rank")
            if rank is not None and admitted and rank > admitted:
                rank_out_of_range[key] += 1
    return {
        "cases": len(rows),
        "cases_with_frame": with_frame,
        "note": (
            "frame_hash / admit_hash / ar_batch_hash / bidir_batch_hash 是逐例字段,"
            "与臂无关:同一例的所有臂共用同一帧、同一准入名单与同一份完整神经批次。"
        ),
        "arms_without_outcome": per_arm_missing,
        "arms_diagnostic_order_mismatch": diag_mismatch,
        "arms_rank_beyond_admitted": rank_out_of_range,
    }


def fmt(value: float | None, digits: int = 2, suffix: str = "") -> str:
    if value is None:
        return "—"
    return f"{value:.{digits}f}{suffix}"


def render_dataset(dataset: dict[str, Any], out: list[str]) -> None:
    meta = dataset["meta"]
    label = meta["dataset"]
    out.append(f"## {label}")
    out.append("")
    out.append(
        f"- 评测集 `{meta['cases_path']}` 共 {meta['case_count']} 例;词典 `{meta['dict_path']}`"
    )
    out.append(
        f"- 逐例 JSONL `{meta['cases_jsonl']}`;汇总 JSON `{meta['meta_json']}`;"
        f"线程 {meta['threads']};bootstrap {BOOTSTRAP_ROUNDS} 次 / 种子 {BOOTSTRAP_SEED}"
    )
    out.append(f"- baseline Top1 = {dataset['baseline']['top1']}/{dataset['baseline']['total']}")
    out.append("")
    inv = dataset["invariants"]
    out.append("### 不变量")
    out.append("")
    out.append(
        f"- 有排序帧的样本 {inv['cases_with_frame']}/{inv['cases']};"
        "各臂缺少结果的样本 "
        + ", ".join(f"{k}={v}" for k, v in inv["arms_without_outcome"].items())
    )
    out.append(
        "- 诊断全序与引擎发布前顺序不一致的次数 "
        + ", ".join(f"{k}={v}" for k, v in inv["arms_diagnostic_order_mismatch"].items())
    )
    out.append("")
    out.append("### 主表(发布后 Top1/Top5/MRR,相对 baseline 的救回/破坏)")
    out.append("")
    out.append("| 臂 | 说明 | Top1 | % | Top5 | % | MRR | 救回 | 破坏 | 净 |")
    out.append("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|")
    for key, arm in dataset["arms"].items():
        overall = arm["metrics"]["overall"]
        out.append(
            "| {key} | {label} | {top1} | {top1_pct} | {top5} | {top5_pct} | {mrr} |"
            " {rescue} | {damage} | {net:+d} |".format(
                key=key,
                label=arm["label"],
                top1=overall["top1"],
                top1_pct=fmt(overall["top1_pct"]),
                top5=overall["top5"],
                top5_pct=fmt(overall["top5_pct"]),
                mrr=fmt(overall["mrr"], 4),
                rescue=overall["rescue"],
                damage=overall["damage"],
                net=overall["net"],
            )
        )
    out.append("")
    out.append("### 消融列(实际置缺失 / 置 0 / 置 1 的列)")
    out.append("")
    for key, arm in dataset["arms"].items():
        mask = arm["mask"]
        if not mask:
            out.append(f"- **{key}**:无消融(完整对照臂)")
            continue
        detail = ", ".join(
            f"{item['index']} `{item['name']}` → {item['write']}" for item in mask
        )
        extra = " + 关闭 `alpha*G_B` 直接项" if arm["neural_residual_gain_disabled"] else ""
        out.append(f"- **{key}**{extra}:{detail}")
    out.append("")
    out.append("### 相对参考臂的 paired bootstrap 95% 置信区间")
    out.append("")
    out.append("| 臂 | 参考 | ΔTop1 (pp) | 95% CI | ΔTop5 (pp) | 95% CI | ΔMRR | 95% CI |")
    out.append("|---|---|---:|---|---:|---|---:|---|")
    for key, arm in dataset["arms"].items():
        boot = arm.get("bootstrap")
        if not boot:
            continue
        top1 = boot["top1"]
        top5 = boot["top5"]
        mrr = boot["mrr"]
        star = lambda item: "*" if item["excludes_zero"] else ""  # noqa: E731
        out.append(
            f"| {key} | {boot['reference']} | {top1['delta']:+.2f}{star(top1)} |"
            f" [{top1['low']:+.2f}, {top1['high']:+.2f}] | {top5['delta']:+.2f}{star(top5)} |"
            f" [{top5['low']:+.2f}, {top5['high']:+.2f}] | {mrr['delta']:+.4f}{star(mrr)} |"
            f" [{mrr['low']:+.4f}, {mrr['high']:+.4f}] |"
        )
    out.append("")
    out.append("`*` = 95% 区间不含 0。")
    out.append("")
    out.append("### 按输入分桶的 Top1(%)")
    out.append("")
    buckets = sorted(
        {bucket for arm in dataset["arms"].values() for bucket in arm["metrics"]["by_bucket"]}
    )
    out.append("| 臂 | " + " | ".join(buckets) + " |")
    out.append("|---|" + "---:|" * len(buckets))
    for key, arm in dataset["arms"].items():
        cells = []
        for bucket in buckets:
            entry = arm["metrics"]["by_bucket"].get(bucket)
            cells.append("—" if entry is None else f"{entry['top1_pct']:.1f}")
        out.append(f"| {key} | " + " | ".join(cells) + " |")
    out.append("")
    out.append("### 按 Gold 状态的 Top1(%)")
    out.append("")
    states = ["已准入", "在池未准入", "不可达"]
    out.append("| 臂 | " + " | ".join(states) + " |")
    out.append("|---|" + "---:|" * len(states))
    for key, arm in dataset["arms"].items():
        cells = []
        for state in states:
            entry = arm["metrics"]["by_gold_state"].get(state)
            if entry is None:
                cells.append("—")
            else:
                cells.append(f"{entry['top1_pct']:.1f} ({entry['top1']}/{entry['total']})")
        out.append(f"| {key} | " + " | ".join(cells) + " |")
    out.append("")
    out.append("### 已评分 / 未评分候选相互超越(整个候选池全序)")
    out.append("")
    out.append(
        "| 臂 | 已评分越过未评分 | 未评分越过已评分 | 跨角色对数 | 每千对(已评>) | 每千对(未评>) |"
    )
    out.append("|---|---:|---:|---:|---:|---:|")
    for key, arm in dataset["arms"].items():
        over = arm["metrics"]["overall"]["overtakes"]
        out.append(
            f"| {key} | {over['scored_overtakes_unscored']} | {over['unscored_overtakes_scored']} |"
            f" {over['scored_unscored_pairs']} |"
            f" {fmt(over['scored_overtakes_per_1000_pairs'])} |"
            f" {fmt(over['unscored_overtakes_per_1000_pairs'])} |"
        )
    out.append("")
    out.append("### 基础第一名 vs 神经第一名(融合全序首位)")
    out.append("")
    out.append(
        "| 臂 | 一致 n | 一致 Top1% | 分歧 n | 分歧占比% | 分歧时臂 Top1% | 分歧时 base Top1%"
        " | 臂独胜 | base 独胜 | 都不对 |"
    )
    out.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for key, arm in dataset["arms"].items():
        head = arm["metrics"]["head_disagreement"]
        agree = head["agree"]
        disagree = head["disagree"]
        out.append(
            f"| {key} | {agree['cases']} | {fmt(agree['arm_top1_pct'], 1)} | {disagree['cases']} |"
            f" {fmt(disagree['share_pct'], 1)} | {fmt(disagree['arm_top1_pct'], 1)} |"
            f" {fmt(disagree['base_top1_pct'], 1)} | {disagree['arm_only_correct']} |"
            f" {disagree['base_only_correct']} | {disagree['neither_correct']} |"
        )
    out.append("")
    gate = dataset.get("gate")
    if gate:
        out.append("### 门禁核对")
        out.append("")
        out.append("| 臂 | 期望 Top1 | 实测 Top1 | 结果 |")
        out.append("|---|---:|---:|---|")
        for key, item in gate["checks"].items():
            out.append(
                f"| {key} | {item['expected']} | {item['observed']} |"
                f" {'PASS' if item['pass'] else 'FAIL'} |"
            )
        out.append("")


def render_summary(report: dict[str, Any]) -> str:
    out: list[str] = []
    out.append(f"# PI-01 同批证据消融与融合归因{report.get('title_suffix', '')}")
    out.append("")
    out.append("固定不变量:同一解码帧、同一准入名单、同一份完整神经评分批次;")
    out.append("消融只发生在特征提取之后、树评分之前。没有 `--ablate` 的生产路径逐位不变。")
    out.append("")
    overall_gate = report.get("gate")
    if overall_gate:
        out.append(f"**门禁总体: {'PASS' if overall_gate['pass'] else 'FAIL'}**")
        out.append("")
    for note in report.get("notes", []):
        out.append(f"> {note}")
        out.append("")
    for dataset in report["datasets"].values():
        render_dataset(dataset, out)
    out.append("## 方法")
    out.append("")
    for key, value in report["method"].items():
        out.append(f"- `{key}`:{value}")
    out.append("")
    return "\n".join(out) + "\n"


def analyze_dataset(
    label: str,
    meta_path: Path,
    cases_path: Path,
    expects: dict[str, int],
) -> dict[str, Any]:
    """一个 (评测集, 词典) 组合的完整统计。"""
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    rows = load_cases(cases_path)
    keys = arm_keys(rows)
    if not rows:
        raise SystemExit(f"analyze_ablation: {cases_path} 为空")
    if not keys:
        raise SystemExit(f"analyze_ablation: {cases_path} 里没有任何消融臂")

    meta_arms = {arm["key"]: arm for arm in meta.get("arms", [])}
    arms: dict[str, Any] = {}
    gate_checks: dict[str, Any] = {}
    for key in keys:
        summary = summarize_arm(rows, key)
        arm_meta = meta_arms.get(key, {})
        entry = {
            "label": arm_meta.get("label", key),
            "neural": arm_meta.get("neural"),
            "tree_role": arm_meta.get("tree_role"),
            "tree_sha256": arm_meta.get("tree_sha256"),
            "tree": arm_meta.get("tree"),
            "score_mode": arm_meta.get("effective_model_score_mode"),
            "mask": arm_meta.get("ablation", []),
            "neural_residual_gain_disabled": arm_meta.get("neural_residual_gain_disabled", False),
            "metrics": summary,
        }
        reference = REFERENCE_OF.get(key)
        if reference and reference in keys:
            entry["bootstrap"] = bootstrap_block(
                rows, key, reference, random.Random(BOOTSTRAP_SEED)
            )
        arms[key] = entry
        if key in expects:
            observed = summary["overall"]["top1"]
            gate_checks[key] = {
                "expected": expects[key],
                "observed": observed,
                "pass": observed == expects[key],
            }
        # 与 Rust 侧汇总逐项交叉校验,防止两侧口径漂移。
        rust = arm_meta.get("totals")
        if rust:
            mine = summary["overall"]
            mine_overtakes = mine["overtakes"]
            mismatched = [
                field
                for field, observed, theirs in (
                    ("top1", mine["top1"], rust["top1"]),
                    ("top5", mine["top5"], rust["top5"]),
                    ("total", mine["total"], rust["total"]),
                    ("rescue", mine["rescue"], rust["rescue"]),
                    ("damage", mine["damage"], rust["damage"]),
                    (
                        "scored_overtakes_unscored",
                        mine_overtakes["scored_overtakes_unscored"],
                        rust["scored_overtakes_unscored"],
                    ),
                    (
                        "unscored_overtakes_scored",
                        mine_overtakes["unscored_overtakes_scored"],
                        rust["unscored_overtakes_scored"],
                    ),
                )
                if observed != theirs
            ]
            if mismatched:
                raise SystemExit(f"analyze_ablation: {label} 臂 {key} 与 Rust 汇总不一致: {mismatched}")
            if abs(mine["mrr"] - rust["mrr"]) > 1e-9:
                raise SystemExit(f"analyze_ablation: {label} 臂 {key} MRR 与 Rust 汇总不一致")

    dataset = {
        "meta": {
            "dataset": label,
            "cases_path": meta.get("cases", {}).get("path"),
            "case_count": len(rows),
            "dict_path": next(
                (
                    entry.get("path")
                    for entry in meta.get("manifest", [])
                    if entry.get("role") == "dict"
                ),
                None,
            ),
            "threads": meta.get("threads"),
            "meta_json": str(meta_path.resolve()),
            "cases_jsonl": str(cases_path.resolve()),
            "manifest": meta.get("manifest", []),
            "budget": meta.get("budget"),
        },
        "invariants": check_invariants(rows, keys),
        "baseline": {
            "top1": sum(1 for row in rows if row.get("baseline", {}).get("rank") == 0),
            "total": len(rows),
        },
        "arms": arms,
    }
    if expects:
        dataset["gate"] = {
            "checks": gate_checks,
            "pass": all(item["pass"] for item in gate_checks.values())
            and len(gate_checks) == len(expects),
        }
    return dataset


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--suite",
        action="append",
        default=[],
        metavar="LABEL|META|CASES",
        help="一个评测集:标签|汇总 JSON|逐例 JSONL;可重复",
    )
    parser.add_argument("--out-dir", required=True, help="report.json / summary.md 输出目录")
    parser.add_argument(
        "--expect",
        action="append",
        default=[],
        metavar="LABEL:ARM=COUNT",
        help="门禁期望(只核对 Top1 题数);可重复,如 `v2-dev:A0=4142`",
    )
    parser.add_argument("--title-suffix", default="", help="标题后缀,用于区分主报告与交叉核对")
    parser.add_argument(
        "--note",
        action="append",
        default=[],
        help="写进 summary.md 顶部的说明(可重复)",
    )
    args = parser.parse_args(argv)
    if not args.suite:
        parser.error("至少给一个 --suite LABEL|META|CASES")

    expects: dict[str, dict[str, int]] = defaultdict(dict)
    for raw in args.expect:
        label, _, rest = raw.partition(":")
        if not label or not rest:
            parser.error(f"--expect 需要 LABEL:ARM=COUNT,收到 {raw!r}")
        expects[label].update(parse_expect(rest))

    datasets: dict[str, Any] = {}
    for raw in args.suite:
        parts = raw.split("|")
        if len(parts) != 3:
            parser.error(f"--suite 需要 LABEL|META|CASES,收到 {raw!r}")
        label, meta_path, cases_path = parts
        datasets[label] = analyze_dataset(
            label,
            Path(meta_path),
            Path(cases_path),
            expects.get(label, {}),
        )

    gate_reports = [dataset["gate"] for dataset in datasets.values() if "gate" in dataset]
    report: dict[str, Any] = {
        "tool": "analyze_ablation",
        "title_suffix": args.title_suffix,
        "notes": args.note,
        "method": {
            "top1_top5": "发布后顺序(与门禁同一口径)",
            "rescue": "baseline Top1 错 且 该臂 Top1 对",
            "damage": "baseline Top1 对 且 该臂 Top1 错",
            "net": "rescue - damage",
            "mrr": "发布后 gold 位置的 1/(rank+1) 均值;未发布记 0",
            "bucket": "TSV category 去掉最后一段(writing/dialog)",
            "gold_state": "已准入 = gold 在准入名单;在池未准入 = 在池但未准入;不可达 = 不在池",
            "overtakes": (
                "候选池全序里角色不同的一对候选,相对基础分顺序翻转即记一次;"
                "定义见 crates/bench/src/rank_eval.rs::overtakes"
            ),
            "head_disagreement": (
                "base_head = 基础分第一位(核心 base_top1 规则);"
                "head = 该臂融合全序第一位(发布前);两者不同即分歧;正确率按发布后 Top1"
            ),
            "bootstrap": (
                f"配对按 case 重采样 {BOOTSTRAP_ROUNDS} 次,种子 {BOOTSTRAP_SEED},百分位区间"
            ),
            "privacy": "只读候选下标、数值、分桶与正确性;不含候选文本或个人记忆数据",
        },
        "datasets": datasets,
    }
    if gate_reports:
        report["gate"] = {
            "pass": all(item["pass"] for item in gate_reports),
            "datasets": {
                label: dataset["gate"]
                for label, dataset in datasets.items()
                if "gate" in dataset
            },
        }

    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "report.json").write_text(
        json.dumps(report, ensure_ascii=False, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
    )
    (out_dir / "summary.md").write_text(render_summary(report), encoding="utf-8")
    print(f"report: {out_dir / 'report.json'}")
    print(f"summary: {out_dir / 'summary.md'}")
    if report.get("gate") and not report["gate"]["pass"]:
        print("门禁未通过", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
