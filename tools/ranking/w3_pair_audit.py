#!/usr/bin/env python3
"""W3-D：off vs round2_rank 的配对复算与 {arm}×{c32,c20,c12} 全交叉归因（只读）。

只读输入：两份 w2_frame_audit s32 账本（off / round2_rank）与可选的 --cross
交叉导出。不做在线决策，不写仓内文件，不读封存盲测或任何个人记忆路径。

复算口径（与 CODEX_W3_PLAN 第三-三节 D 一致）：
  * 631 对开发帧按 (idx, style) 一一配对；
  * 全体 Top5 救/伤 = 8/11；
  * pages.l2_end2end_pred_warm.detail.band 两侧都非零的「共同成功」帧，
    Top5 救/伤 = 6/8；
  * 共同成功集合里同档 3 救 4 伤、异档 3 救 4 伤；
  * 14 个变化帧逐一列出（7584、12192、256、1600、5088、5248、15872、
    4288、10112、13984、15296 等，12192/4288/10112 各有 full 与小鹤两行）。

交叉归因（--cross）：
  * 六个格子逐一复算「准入 → 整批 AR → 融合 → 唯一发布器」；
  * 固定档换臂 = 准入差异；固定臂换档 = 降档差异；两段布尔判定可精确相加；
  * 每对格子都做「共同候选固定证据重放 + 逐个撤换差异槽」离线反事实；
  * 失分帧按证据归入 (a) 旧项被逐出 / (b) 新增候选挤入 / (c) 降档 / 混合。

用法：
  python3 tools/ranking/w3_pair_audit.py \
      --off  /path/off_s32.jsonl --round2 /path/round2_rank_s32.jsonl \
      --cross /path/off.cross.jsonl [--cross /path/round2.cross.jsonl] \
      --out-json report.json --out-md report.md
"""

from __future__ import annotations

import argparse
import hashlib
import json
import struct
import sys
from collections import Counter

PAGE = "l2_end2end_pred_warm"
TIERS = ["c32", "c20", "c12"]
BAND_KEY = {1: "c32", 2: "c20", 3: "c12"}
ARMS = ["off", "round2_rank"]

DEFAULT_OFF = "/home/kk/.cache/lueying-scratch/b4_Ftier/off_s32.jsonl"
DEFAULT_R2 = "/home/kk/.cache/lueying-scratch/b4_Ftier/round2_rank_s32.jsonl"

# 计划 D 表里的 14 个变化行（idx, style）。复算必须逐条命中。
EXPECTED_FRAMES = {
    (256, "typo"),
    (1600, "mixed"),
    (4288, "full"),
    (4288, "xiaohe"),
    (5088, "fuzzy"),
    (5248, "fuzzy"),
    (7584, "full"),
    (10112, "full"),
    (10112, "xiaohe"),
    (12192, "full"),
    (12192, "xiaohe"),
    (13984, "full"),
    (15296, "mixed"),
    (15872, "fuzzy"),
}


def digest_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def read_jsonl(path):
    rows = []
    with open(path, "r", encoding="utf-8") as handle:
        for line_no, line in enumerate(handle, 1):
            line = line.strip()
            if not line:
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError as error:
                raise SystemExit(f"{path}:{line_no}: JSON 解析失败: {error}")
    return rows


def load_ledger(path):
    rows = {}
    for row in read_jsonl(path):
        key = (int(row["idx"]), row["style"])
        if key in rows:
            raise SystemExit(f"{path}: 重复行 {key}")
        rows[key] = row
    return rows


def page_of(row, name=PAGE):
    return row["pages"][name]


def band_of(row):
    detail = page_of(row).get("detail") or {}
    band = detail.get("band")
    return int(band) if isinstance(band, int) else 0


def entry(row, band):
    """某臂在某实际档上的 gold 代表准入状态：入 = 拿到模型槽位。"""
    if band not in BAND_KEY:
        return None
    rep = (row.get("budgets", {}).get(BAND_KEY[band], {}) or {}).get("rep") or {}
    return {
        "outcome": rep.get("outcome"),
        "rank": rep.get("rank"),
        "slot": rep.get("slot"),
        "reject": rep.get("reject"),
        "id": rep.get("id"),
        "bucket": rep.get("bucket"),
        "text": rep.get("text"),
    }


def delta_key(ref_page, page):
    if not ref_page["top5"] and page["top5"]:
        return "save"
    if ref_page["top5"] and not page["top5"]:
        return "hurt"
    return "same"


def brief(page):
    return {
        "top1": bool(page.get("top1")),
        "top5": bool(page.get("top5")),
        "gold_pos": page.get("gold_pos"),
        "head_ids": [item.get("id") for item in page.get("head") or []],
        "head_text": [item.get("text") for item in page.get("head") or []],
        "hidden": page.get("hidden"),
        "order_len": page.get("order_len"),
        "status": page.get("status"),
    }


def effective_pos(page):
    """gold 名次的数值口径：未发布按 order_len+1 计（只用于差值汇总）。"""
    if page.get("gold_pos") is not None:
        return int(page["gold_pos"])
    return int(page.get("order_len") or 0) + 1


def summarize_pairs(off, r2):
    pairs = sorted(set(off) & set(r2))
    missing_off = sorted(set(r2) - set(off))
    missing_r2 = sorted(set(off) - set(r2))
    common = []
    for key in pairs:
        a = page_of(off[key])
        b = page_of(r2[key])
        band_a = band_of(off[key])
        band_b = band_of(r2[key])
        common.append(
            {
                "key": key,
                "band_off": band_a,
                "band_r2": band_b,
                "top5_off": bool(a["top5"]),
                "top5_r2": bool(b["top5"]),
                "gold_pos_off": a.get("gold_pos"),
                "gold_pos_r2": b.get("gold_pos"),
                "top1_off": bool(a["top1"]),
                "top1_r2": bool(b["top1"]),
                "delta": delta_key(a, b),
                "both_band": band_a > 0 and band_b > 0,
                "same_band": band_a == band_b,
                "admit_off": entry(off[key], band_a),
                "admit_r2": entry(r2[key], band_b),
            }
        )
    both = [row for row in common if row["both_band"]]
    all_save = [row for row in common if row["delta"] == "save"]
    all_hurt = [row for row in common if row["delta"] == "hurt"]
    both_save = [row for row in both if row["delta"] == "save"]
    both_hurt = [row for row in both if row["delta"] == "hurt"]
    same_save = [row for row in both if row["same_band"] and row["delta"] == "save"]
    same_hurt = [row for row in both if row["same_band"] and row["delta"] == "hurt"]
    diff_save = [row for row in both if not row["same_band"] and row["delta"] == "save"]
    diff_hurt = [row for row in both if not row["same_band"] and row["delta"] == "hurt"]
    return {
        "pairs": pairs,
        "common": common,
        "missing_in_off": missing_off,
        "missing_in_r2": missing_r2,
        "both_band": both,
        "changed": [row for row in both if row["delta"] != "same"],
        "all_save": all_save,
        "all_hurt": all_hurt,
        "both_save": both_save,
        "both_hurt": both_hurt,
        "same_save": same_save,
        "same_hurt": same_hurt,
        "diff_save": diff_save,
        "diff_hurt": diff_hurt,
    }


def reproduction_checks(summary):
    """把计划里可复算的 8/11、6/8、3/4/3/4 与 14 帧写成硬断言。"""
    checks = []

    def check(name, got, want):
        checks.append({"name": name, "got": got, "want": want, "ok": got == want})

    check("配对数", len(summary["pairs"]), 631)
    check("全体 Top5 救", len(summary["all_save"]), 8)
    check("全体 Top5 伤", len(summary["all_hurt"]), 11)
    check("共同成功帧", len(summary["both_band"]), 521)
    check("共同成功 Top5 救", len(summary["both_save"]), 6)
    check("共同成功 Top5 伤", len(summary["both_hurt"]), 8)
    check("同档 Top5 救", len(summary["same_save"]), 3)
    check("同档 Top5 伤", len(summary["same_hurt"]), 4)
    check("异档 Top5 救", len(summary["diff_save"]), 3)
    check("异档 Top5 伤", len(summary["diff_hurt"]), 4)
    frames = {row["key"] for row in summary["changed"]}
    check("14 变化帧集合", sorted(frames), sorted(EXPECTED_FRAMES))
    return checks


def classify_frame(row):
    """入/出：gold 代表是否拿到模型槽位；救/伤：Top5 布尔变化。"""
    off_adm = row["admit_off"] or {}
    r2_adm = row["admit_r2"] or {}
    off_in = off_adm.get("outcome") == "admitted"
    r2_in = r2_adm.get("outcome") == "admitted"
    if row["delta"] == "same":
        kind = "no_top5_change"
    elif off_in and not r2_in:
        kind = "adm_in_to_out"
    elif r2_in and not off_in:
        kind = "adm_out_to_in"
    elif off_in and r2_in:
        kind = "adm_in_to_in"
    else:
        kind = "adm_out_to_out"
    return {
        "off_admitted": off_in,
        "r2_admitted": r2_in,
        "admission_class": kind,
    }


# ---------------------------------------------------------------------------
# 交叉导出
# ---------------------------------------------------------------------------


def load_cross(path):
    rows = {}
    for row in read_jsonl(path):
        rows[(int(row["idx"]), row["style"])] = row
    return rows


def cell_brief(row, arm, tier):
    return brief(row["matrix"][arm][tier]["page"])


def cell_plan_ids(row, arm, tier):
    return row["matrix"][arm][tier]["plan"]["ids"]


def matrix_briefs(row):
    return {arm: {tier: cell_brief(row, arm, tier) for tier in TIERS} for arm in ARMS}


def matrix_replication(row, ledger_off, ledger_r2):
    """矩阵里「该臂 × 该臂实际档」必须与历史账本页逐条一致（内容与计时无关）。"""
    problems = []
    key = (int(row["idx"]), row["style"])
    for arm, ledger in (("off", ledger_off), ("round2_rank", ledger_r2)):
        if key not in ledger:
            problems.append(f"{arm}: 账本缺行 {key}")
            continue
        band = band_of(ledger[key])
        if band not in BAND_KEY:
            continue
        want = brief(page_of(ledger[key]))
        got = cell_brief(row, arm, BAND_KEY[band])
        for field in ("top5", "top1", "gold_pos", "hidden", "order_len", "head_ids"):
            if got[field] != want[field]:
                problems.append(
                    f"{arm}/{BAND_KEY[band]} {field}: matrix={got[field]!r} ledger={want[field]!r}"
                )
    return problems


def canonical_cross(row):
    """跨进程一致性投影：矩阵与反事实（去掉计时）。"""
    keep = {}
    for arm in ARMS:
        keep[arm] = {}
        for tier in TIERS:
            cell = row["matrix"][arm][tier]
            keep[arm][tier] = {
                "plan": cell["plan"],
                "page": cell["page"],
                "decision": cell["fusion"]["decision"],
                "fallback": cell["fusion"]["fallback"],
                "missing": cell["score"]["missing"],
            }
    return {
        "idx": row["idx"],
        "style": row["style"],
        "status": row.get("status"),
        "gold_ids": row.get("gold_ids"),
        "matrix": keep,
        "pairs": row.get("pairs"),
        "summary": {
            key: value
            for key, value in (row.get("summary") or {}).items()
            if key
            not in {
                "fusions",
                "actual_band",
                "actual_cell_match",
                "actual_arm",
                "estimated_band",
            }
        },
    }


def cross_pair(row, frm, to):
    for pair in row.get("pairs") or []:
        if pair["from"] == frm and pair["to"] == to:
            return pair
    return None


def culprits(pair, baseline_page, target_page):
    """逐槽撤换里，单独一个撤/加/交换/恢复就能复现观察变化的候选。

    正向：从参考集合出发，撤一个旧槽或加一个新槽。
    反向：从目标集合出发，把被逐出的旧槽按原证据加回，或撤掉一个新增槽；
    能恢复参考 Top5 的那一项就是该方向上的唯一因果候选。
    """
    result = {
        "drops": [],
        "adds": [],
        "swaps": [],
        "restore_evict": [],
        "restore_intrude": [],
    }
    if baseline_page["top5"] == target_page["top5"]:
        return result
    want = target_page["top5"]
    for item in pair["marginals"]["drop"]:
        if item["page"]["top5"] == want:
            result["drops"].append(item["drop"])
    for item in pair["marginals"]["add"]:
        if item["page"]["top5"] == want:
            result["adds"].append(item["add"])
    for item in pair["swaps"]:
        if item["page"]["top5"] == want:
            result["swaps"].append((item["drop"], item["add"]))
    back = baseline_page["top5"]
    for item in pair["marginals"].get("undo_drop") or []:
        if item["page"]["top5"] == back:
            result["restore_evict"].append(item["drop"])
    for item in pair["marginals"].get("undo_add") or []:
        if item["page"]["top5"] == back:
            result["restore_intrude"].append(item["add"])
    return result


def candidate_facts(row):
    facts = {}
    for cand in row.get("candidates") or []:
        facts[int(cand["id"])] = cand
    return facts


def decompose(row, off_row, r2_row):
    """固定档换臂 + 固定臂换档 + 观察值的精确布尔两段分解。"""
    band_off = band_of(off_row)
    band_r2 = band_of(r2_row)
    ref = brief(page_of(off_row))
    target = brief(page_of(r2_row))
    out = {
        "band_off": band_off,
        "band_r2": band_r2,
        "ref": ref,
        "target": target,
        "observed": delta_key(ref, target),
        "gp_delta": effective_pos(target) - effective_pos(ref),
        "tier_off": BAND_KEY.get(band_off),
        "tier_r2": BAND_KEY.get(band_r2),
    }
    if band_off not in BAND_KEY or band_r2 not in BAND_KEY:
        out["mechanism"] = "deadline"
        out["factors"] = []
        out["band_sufficient"] = False
        out["adm_sufficient"] = False
        return out
    t_off = BAND_KEY[band_off]
    t_r2 = BAND_KEY[band_r2]
    m = row["matrix"]
    band_only = brief(m["off"][t_r2]["page"])
    adm_off_band = brief(m["round2_rank"][t_off]["page"])
    out.update(
        {
            "band_only": band_only,
            "adm_at_off_band": adm_off_band,
            # 路径 A（先降档、再换臂）：ref --band--> band_only --adm--> target
            "band_step": delta_key(ref, band_only),
            "adm_step": delta_key(band_only, target),
            "band_dgp": effective_pos(band_only) - effective_pos(ref),
            "adm_dgp": effective_pos(target) - effective_pos(band_only),
            "band_top1": delta_key({"top5": ref["top1"]}, {"top5": band_only["top1"]}),
            "adm_top1": delta_key({"top5": band_only["top1"]}, {"top5": target["top1"]}),
        }
    )
    # 路径 B（先换臂、再降档）：ref --adm--> adm_off_band --band--> target
    out["adm_at_off_band_delta"] = delta_key(ref, adm_off_band)
    out["band_at_r2_delta"] = delta_key(adm_off_band, target)
    out["adm_old_dgp"] = effective_pos(adm_off_band) - effective_pos(ref)
    out["band_r2_dgp"] = effective_pos(target) - effective_pos(adm_off_band)
    out["path_b_agrees"] = (
        out["adm_at_off_band_delta"] == out["band_at_r2_delta"]
    ) or out["observed"] == "same"
    # 反事实对子：准入对（固定新档）与（固定旧档）以及降档对（固定两臂）
    pair_adm = cross_pair(row, f"off/{t_r2}", f"round2_rank/{t_r2}")
    pair_adm_old = cross_pair(row, f"off/{t_off}", f"round2_rank/{t_off}")
    pair_band_off = cross_pair(row, f"off/{t_off}", f"off/{t_r2}")
    pair_band_r2 = cross_pair(row, f"round2_rank/{t_off}", f"round2_rank/{t_r2}")
    out["adm_culprits"] = culprits(pair_adm, band_only, target) if pair_adm else None
    out["adm_old_culprits"] = (
        culprits(pair_adm_old, ref, adm_off_band) if pair_adm_old else None
    )
    out["band_off_culprits"] = (
        culprits(pair_band_off, ref, band_only) if pair_band_off else None
    )
    out["band_r2_culprits"] = (
        culprits(pair_band_r2, adm_off_band, target) if pair_band_r2 else None
    )
    out["pairs"] = {
        "admission_at_new_band": pair_adm,
        "admission_at_old_band": pair_adm_old,
        "band_off": pair_band_off,
        "band_r2": pair_band_r2,
    }
    # 单因素回退：撤销换臂（off@新档）或撤销降档（r2@旧档）能否回到参考 Top5。
    out["undo_adm_restores"] = band_only["top5"] == ref["top5"]
    out["undo_band_restores"] = adm_off_band["top5"] == ref["top5"]
    # 每个因素是否「单独足以」复现观察变化（两条路径各自精确布尔相加）。
    obs = out["observed"]
    out["band_sufficient"] = obs != "same" and (
        out["band_step"] == obs or out["band_at_r2_delta"] == obs
    )
    out["adm_sufficient"] = obs != "same" and (
        out["adm_step"] == obs or out["adm_at_off_band_delta"] == obs
    )
    out["factors"] = factor_set(out)
    out["mechanism"] = mechanism(out)
    return out


def merge_culprits(*sets):
    merged = {
        "drops": [],
        "adds": [],
        "swaps": [],
        "restore_evict": [],
        "restore_intrude": [],
    }
    for item in sets:
        if not item:
            continue
        for key in ("drops", "adds", "restore_evict", "restore_intrude"):
            for ident in item.get(key) or []:
                if ident not in merged[key]:
                    merged[key].append(ident)
        for pair in item.get("swaps") or []:
            if pair not in merged["swaps"]:
                merged["swaps"].append(pair)
    return merged


def factor_set(info):
    obs = info["observed"]
    if obs == "same":
        return []
    factors = []
    if info.get("band_sufficient"):
        factors.append("c")
    if info.get("adm_sufficient"):
        merged = merge_culprits(info.get("adm_culprits"), info.get("adm_old_culprits"))
        evict = bool(merged["drops"] or merged["restore_evict"])
        intrude = bool(merged["adds"] or merged["restore_intrude"])
        if evict:
            factors.append("a")
        if intrude:
            factors.append("b")
        if not evict and not intrude:
            factors.append("adm_set")
    return factors


def signature_label(frame):
    factors = frame.get("factors") or []
    return "+".join(sorted(factors)) if factors else "none"


def mechanism(info):
    obs = info["observed"]
    if obs == "same":
        return "none"
    factors = info["factors"]
    has_band = "c" in factors
    has_adm = any(name in factors for name in ("a", "b", "adm_set"))
    if has_band and not has_adm:
        return "c_band"
    if has_adm and not has_band:
        if "a" in factors and "b" in factors:
            return "a_plus_b"
        if "a" in factors:
            return "a_evict"
        if "b" in factors:
            return "b_intrude"
        if "adm_set" in factors:
            return "adm_set"
        return "unexpected"
    if has_band and has_adm:
        return "c_plus_adm"
    return "unexpected"


def fmt_page(page):
    if page is None:
        return "-"
    gp = page.get("gold_pos")
    gp_text = "出" if gp is None else str(gp)
    mark = "T1" if page["top1"] else ("T5" if page["top5"] else "×")
    return f"{mark}/{gp_text}"


def fmt_ids(ids, facts, limit=6):
    if not ids:
        return "-"
    parts = []
    for ident in ids[:limit]:
        cand = facts.get(int(ident)) or {}
        text = cand.get("text") or "?"
        parts.append(f"{ident}:{text}")
    if len(ids) > limit:
        parts.append(f"…+{len(ids) - limit}")
    return "、".join(parts)


def gold_view(row, arm, tier):
    facts = candidate_facts(row)
    gold_ids = [int(x) for x in row.get("gold_ids") or []]
    out = []
    for ident in gold_ids:
        cand = facts.get(ident)
        if not cand:
            continue
        post = (cand.get("post") or {}).get(f"{arm}/{tier}") or {}
        ev = (cand.get("evidence") or {}).get(f"{arm}/{tier}") or {}
        adm = (cand.get("admission") or {}).get(f"{arm}/{tier}") or {}
        out.append(
            {
                "id": ident,
                "text": cand.get("text"),
                "base_rank": cand.get("base_rank"),
                "admitted": (adm or {}).get("outcome") == "admitted",
                "slot": (adm or {}).get("slot"),
                "reject": (adm or {}).get("reject"),
                "fused_rank": post.get("fused_rank"),
                "published_pos": post.get("published_pos"),
                "valid_evidence": bool(ev.get("valid")),
                "candidate_logp_sum": ev.get("candidate_logp_sum"),
                "known_ratio": ev.get("known_ratio"),
                "in_top5": post.get("in_top5"),
                "loss": post.get("loss"),
                "publish_bucket": post.get("publish_bucket"),
            }
        )
    return out


def top5_members(row, arm, tier):
    plan_ids = set(cell_plan_ids(row, arm, tier))
    members = []
    for item in row["matrix"][arm][tier]["page"]["head"]:
        ident = int(item["id"])
        members.append(
            {
                "id": ident,
                "text": item.get("text"),
                "in_plan": ident in plan_ids,
            }
        )
    return members


def ulp32_key(value):
    bits = struct.unpack("<I", struct.pack("<f", float(value)))[0]
    return (0x80000000 - bits) if bits & 0x80000000 else bits


def evidence_noise(rows):
    """同名候选在不同格子里的证据差：只看两边都准入且都拿到分的候选。"""
    pairs_with_differ = 0
    ids_differ = 0
    max_ulp = 0
    right_context_diffs = 0
    examples = []
    for key, row in sorted(rows.items()):
        facts = candidate_facts(row)
        for pair in row.get("pairs") or []:
            if not pair.get("shared_evidence_differ"):
                continue
            pairs_with_differ += 1
            frm, to = pair["from"], pair["to"]
            for ident, cand in facts.items():
                adm = cand.get("admission") or {}
                ev = cand.get("evidence") or {}
                if not (adm.get(frm) and adm.get(to)):
                    continue
                left, right = ev.get(frm), ev.get(to)
                if not left or not right:
                    continue
                if (
                    left.get("right_logp_sum") is not None
                    or right.get("right_logp_sum") is not None
                ):
                    right_context_diffs += 1
                if left == right:
                    continue
                ids_differ += 1
                a = left.get("candidate_logp_sum")
                b = right.get("candidate_logp_sum")
                if a is None or b is None:
                    examples.append(
                        {"key": key, "from": frm, "to": to, "id": ident, "kind": "missing"}
                    )
                    continue
                gap = abs(ulp32_key(a) - ulp32_key(b))
                max_ulp = max(max_ulp, gap)
                examples.append(
                    {
                        "key": key,
                        "from": frm,
                        "to": to,
                        "id": ident,
                        "kind": "ulp",
                        "ulp": gap,
                        "from_logp": a,
                        "to_logp": b,
                    }
                )
    return {
        "pairs_with_differ": pairs_with_differ,
        "ids_differ": ids_differ,
        "max_ulp": max_ulp,
        "right_context_diffs": right_context_diffs,
        "examples": examples[:12],
    }


def analyze_cross(cross_off_path, cross_r2_path, ledger_off, ledger_r2):
    cross_off = load_cross(cross_off_path)
    cross_r2 = load_cross(cross_r2_path) if cross_r2_path else None
    keys = sorted(cross_off)
    report = {
        "off_path": cross_off_path,
        "off_digest": digest_file(cross_off_path),
        "r2_path": cross_r2_path,
        "r2_digest": digest_file(cross_r2_path) if cross_r2_path else None,
        "rows": len(keys),
        "frames": [],
        "replication_problems": [],
        "cross_agreement": None,
        "invariants": {
            "shared_evidence_differ": 0,
            "from_replay_mismatch": 0,
            "to_replay_exact": 0,
            "pairs": 0,
            "fusions": 0,
            "missing_evidence": 0,
        },
        "evidence_noise": evidence_noise(cross_off),
    }
    # 双进程一致性：矩阵与反事实投影逐条相同。
    if cross_r2 is not None:
        diff_keys = sorted(set(cross_off) ^ set(cross_r2))
        mismatched = []
        for key in sorted(set(cross_off) & set(cross_r2)):
            if canonical_cross(cross_off[key]) != canonical_cross(cross_r2[key]):
                mismatched.append(key)
        report["cross_agreement"] = {
            "only_in_off": diff_keys[:8],
            "count_only_in_off": len([k for k in diff_keys if k in cross_off]),
            "count_only_in_r2": len([k for k in diff_keys if k in cross_r2]),
            "mismatched": mismatched[:8],
            "count_mismatched": len(mismatched),
            "ok": not diff_keys and not mismatched,
        }
    for key in keys:
        row = cross_off[key]
        if row.get("status") != "ok":
            continue
        summary = row.get("summary") or {}
        inv = report["invariants"]
        inv["shared_evidence_differ"] += int(summary.get("shared_evidence_differ") or 0)
        inv["from_replay_mismatch"] += int(summary.get("from_replay_mismatch") or 0)
        inv["to_replay_exact"] += int(summary.get("to_replay_exact") or 0)
        inv["pairs"] += int(summary.get("pairs") or 0)
        inv["fusions"] += int(summary.get("fusions") or 0)
        inv["missing_evidence"] += int(summary.get("missing_evidence") or 0)
        problems = matrix_replication(row, ledger_off, ledger_r2)
        if problems:
            report["replication_problems"].append({"key": key, "problems": problems[:8]})
        for arm in ARMS:
            for tier in TIERS:
                cell = row["matrix"][arm][tier]
                if cell["score"]["missing"]:
                    report["replication_problems"].append(
                        {
                            "key": key,
                            "problems": [f"{arm}/{tier} 缺分 {cell['score']['missing']}"],
                        }
                    )
        if key not in ledger_off or key not in ledger_r2:
            report["frames"].append({"key": key, "status": "missing-ledger"})
            continue
        info = decompose(row, ledger_off[key], ledger_r2[key])
        facts = candidate_facts(row)
        info["key"] = key
        info["gold_ids"] = [int(x) for x in row.get("gold_ids") or []]
        info["focus"] = row.get("focus")
        info["actual"] = row.get("actual")
        info["matrix_briefs"] = matrix_briefs(row)
        info["admissible_cells"] = {
            f"{arm}/{tier}": {
                "plan_len": row["matrix"][arm][tier]["plan"]["len"],
                "trie": row["matrix"][arm][tier]["plan"]["trie"],
                "scored": row["matrix"][arm][tier]["score"]["scored"],
                "missing": row["matrix"][arm][tier]["score"]["missing"],
                "decision": row["matrix"][arm][tier]["fusion"]["decision"],
            }
            for arm in ARMS
            for tier in TIERS
        }
        info["gold_views"] = {
            f"{arm}/{tier}": gold_view(row, arm, tier)
            for arm in ARMS
            for tier in TIERS
        }
        info["top5"] = {
            f"{arm}/{tier}": top5_members(row, arm, tier)
            for arm in ARMS
            for tier in TIERS
        }
        info["ref_facts"] = {
            ident: {
                "text": cand.get("text"),
                "base_rank": cand.get("base_rank"),
                "prot": cand.get("prot"),
                "legacy_score": cand.get("legacy_score"),
            }
            for ident, cand in facts.items()
        }
        report["frames"].append(info)
    return report


# ---------------------------------------------------------------------------
# Markdown
# ---------------------------------------------------------------------------


def table(headers, rows):
    out = ["| " + " | ".join(headers) + " |"]
    out.append("|" + "|".join(["---"] * len(headers)) + "|")
    for row in rows:
        out.append("| " + " | ".join(str(item) for item in row) + " |")
    return "\n".join(out)


def frame_label(key):
    return f"{key[0]}/{key[1]}"


def render_markdown(meta, summary, checks, cross):
    lines = []
    lines.append("## W3-D 复算与全交叉归因（自动生成）")
    lines.append("")
    lines.append("### 输入")
    lines.append("")
    inputs = [
        ["off 账本", meta["off"]["path"], meta["off"]["rows"], meta["off"]["digest"]],
        ["round2_rank 账本", meta["r2"]["path"], meta["r2"]["rows"], meta["r2"]["digest"]],
    ]
    if cross:
        inputs.append(["off 运行交叉导出", cross["off_path"], cross["rows"], cross["off_digest"]])
        inputs.append(
            [
                "round2 运行交叉导出",
                cross["r2_path"] or "-",
                cross["rows"] if cross["r2_path"] else "-",
                cross["r2_digest"] or "-",
            ]
        )
    lines.append(table(["输入", "路径", "行数", "SHA256"], inputs))
    lines.append("")
    lines.append("### 复算断言")
    lines.append("")
    lines.append(
        table(
            ["检查", "复算值", "计划值", "结论"],
            [
                [item["name"], item["got"], item["want"], "PASS" if item["ok"] else "FAIL"]
                for item in checks
            ],
        )
    )
    lines.append("")

    lines.append("### 14 个变化帧：档位与准入状态")
    lines.append("")
    rows = []
    for row in summary["changed"]:
        cls = classify_frame(row)
        rows.append(
            [
                frame_label(row["key"]),
                f"{row['band_off']}→{row['band_r2']}",
                ("入" if cls["off_admitted"] else "出")
                + "→"
                + ("入" if cls["r2_admitted"] else "出"),
                cls["admission_class"],
                f"{row['gold_pos_off'] if row['gold_pos_off'] is not None else '出'}→{row['gold_pos_r2'] if row['gold_pos_r2'] is not None else '出'}",
                f"{int(row['top5_off'])}→{int(row['top5_r2'])}",
                row["delta"],
                "同档" if row["same_band"] else "异档",
            ]
        )
    lines.append(
        table(
            ["帧", "档", "准入", "类别", "gold 名次", "Top5", "变化", "档差"],
            rows,
        )
    )
    lines.append("")

    lines.append("### 631 对分解")
    lines.append("")
    lines.append(
        table(
            ["集合", "救", "伤", "净"],
            [
                [
                    "全体（含回退帧）",
                    len(summary["all_save"]),
                    len(summary["all_hurt"]),
                    len(summary["all_save"]) - len(summary["all_hurt"]),
                ],
                [
                    "共同成功（两侧档非零）",
                    len(summary["both_save"]),
                    len(summary["both_hurt"]),
                    len(summary["both_save"]) - len(summary["both_hurt"]),
                ],
                [
                    "同档",
                    len(summary["same_save"]),
                    len(summary["same_hurt"]),
                    len(summary["same_save"]) - len(summary["same_hurt"]),
                ],
                [
                    "异档",
                    len(summary["diff_save"]),
                    len(summary["diff_hurt"]),
                    len(summary["diff_save"]) - len(summary["diff_hurt"]),
                ],
            ],
        )
    )
    lines.append("")
    if len(summary["common"]) != 631:
        lines.append(
            f"- 配对缺口：off 缺 {summary['missing_in_off']}，round2 缺 {summary['missing_in_r2']}"
        )
        lines.append("")

    if not cross:
        lines.append("### 交叉归因")
        lines.append("")
        lines.append("未提供 --cross，本节跳过。")
        lines.append("")
        return "\n".join(lines)

    lines.append("### 交叉导出不变量")
    lines.append("")
    inv = cross["invariants"]
    lines.append(
        table(
            ["不变量", "值", "要求"],
            [
                ["格子对数", inv["pairs"], "21 行 × 9 对（14 变化行 + 旁证行）"],
                ["反事实融合次数", inv["fusions"], "-"],
                [
                    "共同候选证据位差",
                    inv["shared_evidence_differ"],
                    "只有 ≤1 ULP 的批量求和末位差（见下）",
                ],
                ["自反重放失败", inv["from_replay_mismatch"], "0"],
                ["固定证据重放=目标页", inv["to_replay_exact"], "= 格子对数"],
                ["缺分格", inv["missing_evidence"], "0"],
                ["矩阵复现历史账本问题", len(cross["replication_problems"]), "0"],
            ],
        )
    )
    noise = cross.get("evidence_noise") or {}
    if noise:
        lines.append(
            f"- 证据位差的实质（重点候选逐值核对）：{noise['pairs_with_differ']} 对里有 "
            f"{noise['ids_differ']} 个候选分差，最大 {noise['max_ulp']} ULP，"
            f"右文分差异 {noise['right_context_diffs']} 处；全量位差计数见上表。"
            "同一候选只差批量求和的末位舍入，不是标尺漂移。"
        )
    lines.append("")
    if cross["cross_agreement"] is not None:
        agree = cross["cross_agreement"]
        lines.append(
            f"- 双进程交叉一致性：{'PASS' if agree['ok'] else 'FAIL'}"
            f"（仅 off {agree['count_only_in_off']}，仅 r2 {agree['count_only_in_r2']}，"
            f"不一致 {agree['count_mismatched']}）"
        )
        lines.append("")

    frames = {tuple(frame["key"]): frame for frame in cross["frames"]}
    lines.append("### 六格矩阵（Top1/Top5/gold 名次，「出」=未发布）")
    lines.append("")
    rows = []
    for key in sorted(frames):
        if key not in EXPECTED_FRAMES:
            continue
        frame = frames[key]
        cells = frame["matrix_briefs"]
        rows.append(
            [
                frame_label(key),
                f"{frame['band_off']}→{frame['band_r2']}",
                fmt_page(cells["off"]["c32"]),
                fmt_page(cells["off"]["c20"]),
                fmt_page(cells["off"]["c12"]),
                fmt_page(cells["round2_rank"]["c32"]),
                fmt_page(cells["round2_rank"]["c20"]),
                fmt_page(cells["round2_rank"]["c12"]),
                frame["observed"],
            ]
        )
    lines.append(
        table(
            ["帧", "档", "off@32", "off@20", "off@12", "r2@32", "r2@20", "r2@12", "实际"],
            rows,
        )
    )
    lines.append("")
    lines.append("### 六格 Top5 计数（14 帧）")
    lines.append("")
    counts = Counter()
    for key in EXPECTED_FRAMES:
        frame = frames.get(key)
        if not frame:
            continue
        for arm in ARMS:
            for tier in TIERS:
                cell = frame["matrix_briefs"][arm][tier]
                if cell["top5"]:
                    counts[f"{arm}/{tier}"] += 1
    lines.append(
        table(
            ["臂/档", "Top5 帧数", "备注"],
            [
                [
                    f"{arm}/{tier}",
                    counts.get(f"{arm}/{tier}", 0),
                    "旧档" if arm == "off" else "新臂",
                ]
                for arm in ARMS
                for tier in TIERS
            ],
        )
    )
    lines.append("")
    lines.append("### 回退帧旁证（全体 8/11 中比共同成功多出的行）")
    lines.append("")
    extra_rows = []
    for key in sorted(frames):
        if key in EXPECTED_FRAMES:
            continue
        frame = frames[key]
        if frame["observed"] == "same":
            continue
        extra_rows.append(
            [
                frame_label(key),
                f"{frame['band_off']}→{frame['band_r2']}",
                fmt_page(frame["ref"]),
                fmt_page(frame["matrix_briefs"]["round2_rank"]["c32"]),
                fmt_page(frame["matrix_briefs"]["round2_rank"]["c20"]),
                fmt_page(frame["matrix_briefs"]["round2_rank"]["c12"]),
                frame["observed"],
                "档位为零：基页回退" if frame["band_off"] == 0 or frame["band_r2"] == 0 else "—",
            ]
        )
    if extra_rows:
        lines.append(
            table(
                ["帧", "档", "off@旧档", "r2@32", "r2@20", "r2@12", "实际", "性质"],
                extra_rows,
            )
        )
    lines.append("")
    lines.append("### 两段分解（先降档再换臂；布尔可精确相加）")
    lines.append("")
    rows = []
    for key in sorted(frames):
        frame = frames[key]
        if key not in EXPECTED_FRAMES:
            continue
        rows.append(
            [
                frame_label(key),
                fmt_page(frame["ref"]),
                fmt_page(frame["band_only"]),
                fmt_page(frame["target"]),
                f"{frame['band_step']} / {frame['band_dgp']:+d}",
                f"{frame['adm_step']} / {frame['adm_dgp']:+d}",
                f"{frame['observed']} / {frame['gp_delta']:+d}",
                frame["mechanism"],
                "恢复" if frame.get("undo_adm_restores") else "不恢复",
                "恢复" if frame.get("undo_band_restores") else "不恢复",
            ]
        )
    lines.append(
        table(
            [
                "帧",
                "off@旧档",
                "off@新档",
                "r2@新档",
                "降档(Δ)",
                "换臂(Δ)",
                "观察(Δ)",
                "机制",
                "撤销换臂",
                "撤销降档",
            ],
            rows,
        )
    )
    lines.append("")

    mech = Counter()
    for key in sorted(frames):
        if key in EXPECTED_FRAMES:
            mech[frames[key]["mechanism"]] += 1
    factor_counts = Counter()
    factor_loss = Counter()
    loss_gp_frames = 0
    band_sum = adm_sum = 0
    band_b_sum = adm_b_sum = 0
    for key in sorted(frames):
        if key not in EXPECTED_FRAMES:
            continue
        frame = frames[key]
        if frame["observed"] == "same":
            continue
        factor_counts[signature_label(frame)] += 1
        if frame["observed"] == "hurt":
            factor_loss[signature_label(frame)] += 1
            loss_gp_frames += 1
            band_sum += frame.get("band_dgp", 0)
            adm_sum += frame.get("adm_dgp", 0)
            band_b_sum += frame.get("band_r2_dgp", 0)
            adm_b_sum += frame.get("adm_old_dgp", 0)
    lines.append("### 变化帧的充分因素（14 帧）")
    lines.append("")
    lines.append(
        table(
            ["充分因素", "变化帧数", "其中失分帧"],
            [
                [name, factor_counts.get(name, 0), factor_loss.get(name, 0)]
                for name in [
                    "c",
                    "a",
                    "b",
                    "a+b",
                    "adm_set",
                    "a+c",
                    "b+c",
                    "a+b+c",
                    "adm_set+c",
                ]
                if factor_counts.get(name, 0)
            ],
        )
    )
    lines.append("")
    lines.append(
        f"- gold 名次损失合计（路径 A，先降档再换臂）：降档 {band_sum:+d}，换臂 {adm_sum:+d}，"
        f"失分帧 {loss_gp_frames} 个。"
    )
    lines.append(
        f"- gold 名次损失合计（路径 B，先换臂再降档）：换臂 {adm_b_sum:+d}，降档 {band_b_sum:+d}。"
    )
    lines.append("")
    lines.append("### 机制统计（14 帧）")
    lines.append("")
    lines.append(
        table(
            ["机制", "帧数", "含义"],
            [
                [name, mech.get(name, 0), MEANING.get(name, "")]
                for name in [
                    "a_evict",
                    "b_intrude",
                    "a_plus_b",
                    "a_b_swap",
                    "adm_set",
                    "c_band",
                    "c_plus_adm",
                    "deadline",
                    "none",
                    "unexpected",
                ]
            ],
        )
    )
    lines.append("")

    lines.append("### 逐帧差异槽与撤换反事实")
    lines.append("")
    for key in sorted(frames):
        if key not in EXPECTED_FRAMES:
            continue
        frame = frames[key]
        facts = frame["ref_facts"]
        lines.append(
            f"#### {frame_label(key)} · 档 {frame['band_off']}→{frame['band_r2']} · {frame['mechanism']}"
        )
        lines.append("")
        lines.append(f"- 目标 Top5：{fmt_page(frame['ref'])} → {fmt_page(frame['target'])}")
        seen_pairs = set()
        for name in ("admission_at_new_band", "admission_at_old_band", "band_off", "band_r2"):
            pair = (frame.get("pairs") or {}).get(name)
            if not pair:
                continue
            signature = (pair["from"], pair["to"])
            if signature in seen_pairs:
                continue
            seen_pairs.add(signature)
            lines.append(
                f"- 反事实 {pair['from']} → {pair['to']}："
                f"撤离 {fmt_ids(pair['from_only'], facts, 8)}；"
                f"新增 {fmt_ids(pair['to_only'], facts, 8)}；"
                f"共同候选证据位差 {pair['shared_evidence_differ']}；"
                f"固定证据重放={'一致' if pair['replay']['to_exact'] else '不一致'}"
            )
        merged = merge_culprits(frame.get("adm_culprits"), frame.get("adm_old_culprits"))
        lines.append(
            f"- 准入撤换因子（新旧档各一对）：正向 撤 {fmt_ids(merged.get('drops'), facts)} / "
            f"加 {fmt_ids(merged.get('adds'), facts)}；反向 撤销新增 "
            f"{fmt_ids(merged.get('restore_intrude'), facts)} / 加回旧槽 "
            f"{fmt_ids(merged.get('restore_evict'), facts)}；交换 {len(merged.get('swaps') or [])} 组"
        )
        band_culprits = frame.get("band_off_culprits") or {}
        if band_culprits:
            lines.append(f"- 降档对撤换因子：撤 {fmt_ids(band_culprits.get('drops'), facts)}")
        target_head = (
            frame["top5"].get(f"round2_rank/{frame['tier_r2']}", [])
            if frame.get("tier_r2")
            else []
        )
        ref_head = (
            frame["top5"].get(f"off/{frame['tier_off']}", [])
            if frame.get("tier_off")
            else []
        )
        target_ids = {int(item["id"]) for item in target_head}
        ref_ids = {int(item["id"]) for item in ref_head}
        entered = [item for item in target_head if int(item["id"]) not in ref_ids]
        evicted = [item for item in ref_head if int(item["id"]) not in target_ids]
        lines.append(
            f"- 挤入目标前五：{fmt_ids([item['id'] for item in entered], facts, 8)}；"
            f"跌出前五：{fmt_ids([item['id'] for item in evicted], facts, 8)}"
        )
        gold = frame["gold_views"]
        gold_cells = []
        for cell in (
            "off/c32",
            "off/c20",
            "off/c12",
            "round2_rank/c32",
            "round2_rank/c20",
            "round2_rank/c12",
        ):
            items = gold.get(cell) or []
            if not items:
                continue
            item = items[0]
            gold_cells.append(
                f"{cell}: 融合#{item['fused_rank']}/发布#{item['published_pos']}"
                f"/准入{'入' if item['admitted'] else '出'}"
                f"/证据{'有效' if item['valid_evidence'] else '缺'}"
            )
        if gold_cells:
            lines.append("- gold：" + "；".join(gold_cells))
        lines.append("")

    lines.append("### 交叉复现问题")
    lines.append("")
    if cross["replication_problems"]:
        for item in cross["replication_problems"][:16]:
            lines.append(f"- {frame_label(item['key'])}: {'; '.join(item['problems'])}")
    else:
        lines.append("- 无：矩阵在两侧历史账本的实际档上逐条复现（Top5/名次/隐藏/前五 ID/长度）。")
    lines.append("")
    return "\n".join(lines)


MEANING = {
    "a_evict": "旧领先项/旧槽被逐出（撤离单独复现损失）",
    "b_intrude": "新增候选挤入（单独加入即复现损失）",
    "a_plus_b": "撤离与挤入都能单独复现",
    "a_b_swap": "只有交换组合复现",
    "adm_set": "准入集合整体变化（无单槽复现；固定证据全集重放=目标页）",
    "c_band": "降档单独解释",
    "c_plus_adm": "降档与换臂同向",
    "deadline": "一侧档位为零（死线回退），交叉矩阵仍给出三档对照",
    "none": "无 Top5 变化",
    "unexpected": "两段布尔不相容（理论不可达）",
}


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--off", default=DEFAULT_OFF, help="off 臂 s32 账本")
    parser.add_argument("--round2", default=DEFAULT_R2, help="round2_rank 臂 s32 账本")
    parser.add_argument(
        "--cross",
        action="append",
        default=[],
        help="交叉导出 JSONL（可给两次做双进程对账）",
    )
    parser.add_argument("--out-json", help="机器可读报告")
    parser.add_argument("--out-md", help="Markdown 报告")
    parser.add_argument("--strict", action="store_true", help="任一断言失败即非零退出")
    args = parser.parse_args(argv)

    off = load_ledger(args.off)
    r2 = load_ledger(args.round2)
    summary = summarize_pairs(off, r2)
    checks = reproduction_checks(summary)
    meta = {
        "off": {"path": args.off, "rows": len(off), "digest": digest_file(args.off)},
        "r2": {"path": args.round2, "rows": len(r2), "digest": digest_file(args.round2)},
    }
    cross = None
    if args.cross:
        cross = analyze_cross(
            args.cross[0], args.cross[1] if len(args.cross) > 1 else None, off, r2
        )

    report = {
        "meta": meta,
        "summary": {
            "pairs": len(summary["pairs"]),
            "both_band": len(summary["both_band"]),
            "all_save": len(summary["all_save"]),
            "all_hurt": len(summary["all_hurt"]),
            "both_save": len(summary["both_save"]),
            "both_hurt": len(summary["both_hurt"]),
            "same_save": len(summary["same_save"]),
            "same_hurt": len(summary["same_hurt"]),
            "diff_save": len(summary["diff_save"]),
            "diff_hurt": len(summary["diff_hurt"]),
        },
        "checks": checks,
        "frames": [dict(row, **classify_frame(row)) for row in summary["changed"]],
        "all_changed": [
            dict(row, **classify_frame(row))
            for row in summary["common"]
            if row["delta"] != "same"
        ],
        "cross": cross,
    }

    markdown = render_markdown(meta, summary, checks, cross)
    if args.out_json:
        with open(args.out_json, "w", encoding="utf-8") as handle:
            json.dump(report, handle, ensure_ascii=False, indent=1)
    if args.out_md:
        with open(args.out_md, "w", encoding="utf-8") as handle:
            handle.write(markdown + "\n")
    print(markdown)

    failures = [item for item in checks if not item["ok"]]
    if cross:
        if cross["replication_problems"]:
            failures.append(
                {"name": "矩阵复现历史账本", "got": len(cross["replication_problems"])}
            )
        if cross["invariants"]["from_replay_mismatch"]:
            failures.append(
                {"name": "自反重放", "got": cross["invariants"]["from_replay_mismatch"]}
            )
        if cross["invariants"]["to_replay_exact"] != cross["invariants"]["pairs"]:
            failures.append(
                {
                    "name": "固定证据重放",
                    "got": cross["invariants"]["to_replay_exact"],
                    "want": cross["invariants"]["pairs"],
                }
            )
        noise = cross.get("evidence_noise") or {}
        missing_diffs = len(
            [item for item in noise.get("examples") or [] if item.get("kind") == "missing"]
        )
        if (
            noise.get("max_ulp", 0) > 1
            or noise.get("right_context_diffs", 0)
            or missing_diffs
        ):
            failures.append(
                {
                    "name": "共同候选证据语义漂移",
                    "got": {
                        "max_ulp": noise.get("max_ulp"),
                        "right_context_diffs": noise.get("right_context_diffs"),
                        "missing_diffs": missing_diffs,
                    },
                }
            )
        if cross["cross_agreement"] is not None and not cross["cross_agreement"]["ok"]:
            failures.append({"name": "双进程交叉一致", "got": False})
    if args.strict and failures:
        print(f"\n失败 {len(failures)} 项：{failures}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
