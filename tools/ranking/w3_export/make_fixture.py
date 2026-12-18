#!/usr/bin/env python3
"""Generate the synthetic W3 frozen-pool fixture and its whitelist.

The fixture is a **frozen candidate pool**: one JSON document with a header,
provenance and a list of frames. Each frame carries the exact strings the engine
would see (left/right context plus their business state, the raw pinyin input,
the gold text and every competitive candidate with its base score). Both
trainers are exported from this single pool, so the L1 (phase6) and N (phase8)
packages can never disagree about the pool.

The generator is deterministic: running it twice writes byte-identical files.
It also prints the fixed-hash split distribution so the fixture can be sized to
cover train/val/holdout before any exporter run.

Nothing here reads a corpus, a personal-memory directory or a sealed blind set:
every character in the fixture is written by hand below. The only files this
script touches are the two files it generates inside fixtures/.

Usage:
    python3 tools/ranking/w3_export/make_fixture.py [--check]

    --check   verify the on-disk fixture still matches a fresh generation
              (exit 1 on drift) instead of rewriting it.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
POOL_PATH = FIXTURES / "synthetic_w3_pool.json"
WHITELIST_PATH = FIXTURES / "whitelist_synthetic.json"

POOL_SCHEMA = "lueying-w3-frozen-pool-v1"
WHITELIST_SCHEMA = "lueying-w3-export-whitelist-v1"
SPLIT_SALT = "lueying-w3-split-v1"
SEED = 20261218

# Scenario table: gold, full pinyin, homophone / segmentation rivals.
# Rivals are hand-written so the pool stays a pure synthetic artifact.
SCENARIOS: list[tuple[str, str, list[str]]] = [
    ("今天天气", "jintiantianqi", ["金天天气", "今天天汽", "今田天气"]),
    ("下午开会", "xiawukaihui", ["下午开惠", "夏午开会", "下午开会吧"]),
    ("明天早上", "mingtianzaoshang", ["名天早上", "明天枣上", "明早天小"]),
    ("会议室", "huiyishi", ["会意室", "回议室", "会一室"]),
    ("很高兴认识你", "hengaoxingrenshini", ["很搞兴认识你", "很高兴任识你"]),
    ("天气预报", "tianqiyubao", ["天汽预报", "天启预报", "天奇预报"]),
    ("文件已经发送", "wenjianyijingfasong", ["文件以经发送", "问件已经发送"]),
    ("周末去公园", "zhoumoqugongyuan", ["周未去公园", "周末去公圆", "周么去公园"]),
    ("这个方案可以", "zhegefangankeyi", ["这个方按可以", "这各方案可以"]),
    ("请稍等一下", "qingshaodengyixia", ["请少等一下", "请稍等一吓"]),
    ("我同意你的看法", "wotongyinidekanfa", ["我同义你的看法", "我统一你的看法"]),
    ("项目进度正常", "xiangmujinduzhengchang", ["项目经度正常", "巷目进度正常"]),
    ("数据还没有更新", "shujuhaiyougengxin", ["数据还有没更新", "书据还没有更新"]),
    ("明天的会议", "mingtiandehuiyi", ["名天的会议", "明天的会意", "明天得会议"]),
    ("发送邮件", "fasongyoujian", ["发送由件", "法送邮件"]),
    ("系统提示错误", "xitongtishicuowu", ["系统题是错误", "希统提示错误"]),
    ("用户反馈很好", "yonghufankuihenhao", ["用户反溃很好", "用护反馈很好"]),
    ("网络连接失败", "wangluolianjieshibai", ["网络连节失败", "网洛连接失败"]),
    ("音频输入", "yinpinshuru", ["音瓶输入", "因频输入"]),
    ("我们需要确认", "womenxuyaoqueren", ["我们需要却认", "我门需要确认"]),
    ("明天见面", "mingtianjianmian", ["名天见面", "明天建面"]),
    ("输入法很好用", "shurufahenhaoyong", ["输入发很好用", "数入法很好用"]),
    ("请确认一下", "qingquerenyixia", ["请却认一下", "请确认一吓"]),
    ("打印机坏了", "dayinjihuaiLe".lower(), ["打因机坏了", "打印机怀了"]),
    ("会议记录", "huiyijilu", ["会意记录", "回忆记录"]),
    ("推荐一个方案", "tuijianyigefangan", ["推见一个方案", "推荐一个方按"]),
    ("麻烦看一下", "mafankanyixia", ["麻凡看一下", "麻烦砍一下"]),
    ("我马上回复", "womashanghuifu", ["我码上回复", "我马上回付"]),
    ("服务器重启", "fuwuqizhongqi", ["服务起重启", "服务器的重启"]),
    ("结果已经确认", "jieguoyijingqueren", ["结果以经确认", "接果已经确认"]),
    ("下周安排计划", "xiazhouanpaijihua", ["下周按排计划", "下周安拍计划"]),
    ("清理缓存文件", "qinglihuancunwenjian", ["清里缓存文件", "清理还存文件"]),
]

TASKS = ("sentence_start_fill", "mid_sentence_insert", "selection_replace", "continuation", "standalone")
STYLES = ("full", "fuzzy", "typo", "initials", "mixed")


def fnv1a64(data: bytes) -> int:
    value = 0xCBF29CE484222325
    for byte in data:
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


def split_of_group(group_key: str) -> str:
    bucket = fnv1a64(f"{SPLIT_SALT}|{group_key}".encode()) % 10
    if bucket == 0:
        return "val"
    if bucket == 1:
        return "holdout"
    return "train"


def is_han(ch: str) -> bool:
    code = ord(ch)
    return (
        0x3400 <= code <= 0x4DBF
        or 0x4E00 <= code <= 0x9FFF
        or 0xF900 <= code <= 0xFAFF
        or 0x20000 <= code <= 0x2FA1F
    )


def normalize_key(text: str) -> str:
    return "".join(ch for ch in text if ch.isascii() and ch.isalnum() or is_han(ch))


def candidate(text: str, base: float | None, coverage: str, fast: dict[str, float]) -> dict:
    return {"text": text, "base_score": base, "coverage": coverage, "fast": fast}


def fast_full() -> dict[str, float]:
    return {"reading_full_pinyin": 1.0, "dictionary_trusted_reading": 1.0, "lexical_dictionary_whole": 1.0}


def fast_fuzzy() -> dict[str, float]:
    return {"reading_fuzzy": 1.0, "reading_edits": 1.0, "dictionary_freq": 2.0}


def fast_typo() -> dict[str, float]:
    return {"reading_typo": 1.0, "reading_edits": 1.0}


def fast_prefix() -> dict[str, float]:
    return {"reading_full_pinyin": 1.0, "reading_weaker": 1.0}


def frame(
    frame_id: str,
    doc_id: str,
    task: str,
    intent: int,
    left: str | None,
    left_state: str,
    right: str | None,
    right_state: str,
    input_raw: str,
    gold: str,
    style: str,
    candidates: list[dict],
    family: str | None = None,
    near_dup: str | None = None,
) -> dict:
    body = {
        "frame_id": frame_id,
        "doc_id": doc_id,
        "task": task,
        "intent": intent,
        "left": left,
        "left_state": left_state,
        "right": right,
        "right_state": right_state,
        "input_raw": input_raw,
        "gold": gold,
        "style": style,
        "candidates": candidates,
    }
    if family is not None:
        body["family"] = family
    if near_dup is not None:
        body["near_dup"] = near_dup
    return body


def pool_for(gold: str, rivals: list[str], gold_rank: int) -> list[dict]:
    """Build a pool where gold sits at gold_rank (0-based) in base order."""
    base = 2.60
    row = [candidate(gold, base, "whole", fast_full())]
    for index, rival in enumerate(rivals):
        # gold_rank 是 gold 在基础分降序里的 0 基名次:恰好 gold_rank 条竞争者排在它前面。
        if index < gold_rank:
            rival_base = base + 0.22 * (gold_rank - index)
        else:
            rival_base = base - 0.18 * (index - gold_rank + 1)
        style = fast_fuzzy() if index % 2 == 0 else fast_typo()
        coverage = "whole" if index % 3 != 2 else "prefix"
        row.append(candidate(rival, round(rival_base, 3), coverage, style))
    # 让 gold 真正落在 gold_rank 名:按基础分降序排列池内行。
    row.sort(key=lambda item: (-item["base_score"], item["text"]))
    return row


def valid_frames() -> list[dict]:
    frames: list[dict] = []
    for index, (gold, pinyin, rivals) in enumerate(SCENARIOS):
        doc_a = f"doc-{index + 1:03d}"
        doc_b = f"doc-{index + 101:03d}"
        family = f"fam-{index:02d}" if index in (0, 7, 14) else None
        # A:句中出现,左文已知;两帧共享同一 doc_id(同一文档的多个跨度)。
        frames.append(
            frame(
                f"f-{index:03d}-a",
                doc_a,
                "mid_sentence_insert",
                1,
                "我们昨天讨论过",
                "text",
                "以后再说",
                "text",
                pinyin,
                gold,
                "full",
                pool_for(gold, rivals, 0 if index % 3 else 1),
                family=family,
            )
        )
        frames.append(
            frame(
                f"f-{index:03d}-b",
                doc_a,
                "selection_replace",
                2,
                "把这一段改成",
                "text",
                "整体重写",
                "text",
                pinyin,
                gold,
                "fuzzy" if index % 2 else "typo",
                pool_for(gold, rivals, 1 if index % 4 == 0 else 0),
                family=family,
            )
        )
        # C:句首,左文未知;独立 doc;部分场景与 A 通过 near_dup 相近。
        near_dup = None
        if index in (3, 11):
            near_dup = normalize_key("我们昨天讨论过" + gold + "以后再说")
        frames.append(
            frame(
                f"f-{index:03d}-c",
                doc_b,
                "sentence_start_fill",
                1,
                None,
                "unknown",
                "以后再说",
                "text",
                pinyin,
                gold,
                "initials" if index % 2 else "mixed",
                pool_for(gold, rivals, 2 if index % 5 == 0 else 0),
                near_dup=near_dup,
            )
        )
        # 每 6 个场景补一条续写帧,右文确认为空。
        if index % 6 == 0:
            frames.append(
                frame(
                    f"f-{index:03d}-d",
                    doc_b,
                    "continuation",
                    0,
                    "刚才说到",
                    "text",
                    "",
                    "empty",
                    pinyin,
                    gold,
                    "full",
                    pool_for(gold, rivals, 0),
                )
            )
    # 一条候选带 null 基础分:验证 [gold]+rivals 的对齐允许缺分。
    frames.append(
        frame(
            "f-null-base",
            "doc-201",
            "standalone",
            0,
            None,
            "unknown",
            None,
            "unknown",
            "zhegefangankeyi",
            "这个方案可以",
            "full",
            [
                candidate("这个方案可以", 2.5, "whole", fast_full()),
                candidate("这个方按可以", None, "whole", fast_fuzzy()),
                candidate("这各方案可以", 1.9, "prefix", fast_typo()),
            ],
        )
    )
    # 一条宽池帧:gold + 15 条负例,刚好顶到 rivals 上限。
    wide_rivals = [
        "会议记录表",
        "会议纪绿",
        "会意记录",
        "回忆记录",
        "汇议记录",
        "会议记路",
        "会议己录",
        "灰议记录",
        "会议记录单",
        "会议记得",
        "会已记录",
        "会议纪事",
        "会意记绿",
        "会议计录",
        "慧议记录",
    ]
    frames.append(
        frame(
            "f-wide-pool",
            "doc-204",
            "mid_sentence_insert",
            1,
            "翻一下",
            "text",
            "那份",
            "text",
            "huiyijilu",
            "会议记录",
            "full",
            [candidate("会议记录", 2.7, "whole", fast_full())]
            + [
                candidate(text, round(2.5 - 0.05 * index, 3), "whole" if index % 2 else "prefix", fast_fuzzy())
                for index, text in enumerate(wide_rivals)
            ],
        )
    )
    # 一条截断冲突帧:两条 18 字竞争者前 16 字相同,导出时必须丢一条并计数。
    frames.append(
        frame(
            "f-truncation-conflict",
            "doc-205",
            "mid_sentence_insert",
            1,
            "先看",
            "text",
            "的清单",
            "text",
            "huiyijiluzhengli",
            "会议记录整理",
            "full",
            [
                candidate("会议记录整理", 2.6, "whole", fast_full()),
                candidate("会议记录整理归档清单甲乙丙丁戊己庚辛", 2.3, "whole", fast_fuzzy()),
                candidate("会议记录整理归档清单甲乙丙丁戊己庚壬", 2.2, "whole", fast_fuzzy()),
                candidate("会议记录整理归当", 1.9, "prefix", fast_typo()),
            ],
        )
    )
    # 一条帧内重复候选:只计数,不拒绝,也绝不重复出行。
    frames.append(
        frame(
            "f-duplicate-candidate",
            "doc-202",
            "mid_sentence_insert",
            1,
            "我们先看",
            "text",
            "的结果",
            "text",
            "mingtiandehuiyi",
            "明天的会议",
            "full",
            [
                candidate("明天的会议", 2.4, "whole", fast_full()),
                candidate("名天的会议", 2.1, "whole", fast_fuzzy()),
                candidate("名天的会议", 2.1, "whole", fast_fuzzy()),
                candidate("明天的会意", 1.7, "prefix", fast_typo()),
            ],
        )
    )
    return frames


def invalid_frames() -> tuple[list[dict], dict[str, int]]:
    """Frames that must be rejected, one per stable reason label."""
    gold = "今天的会议"
    rivals = ["今田的会议", "今天的会意"]
    good = [
        candidate(gold, 2.2, "whole", fast_full()),
        candidate(rivals[0], 2.0, "whole", fast_fuzzy()),
        candidate(rivals[1], 1.8, "prefix", fast_typo()),
    ]
    expected: dict[str, int] = {}
    frames: list[dict] = []

    def add(frame_id: str, body: dict, reason: str) -> None:
        frames.append(body)
        expected[reason] = expected.get(reason, 0) + 1

    # 1) gold 不在池内
    body = frame("bad-gold-missing", "doc-bad-01", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", [candidate(rivals[0], 2.0, "whole", fast_fuzzy()),
                                                  candidate(rivals[1], 1.8, "prefix", fast_typo())])
    add("bad-gold-missing", body, "gold_not_in_pool")

    # 2) gold 重复(多义无法对齐)
    body = frame("bad-gold-ambiguous", "doc-bad-02", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", good + [candidate(gold, 1.5, "prefix", fast_prefix())])
    add("bad-gold-ambiguous", body, "ambiguous_gold")

    # 3) 候选出现教师字段
    body = frame("bad-unknown-field", "doc-bad-03", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full",
                 [candidate(gold, 2.2, "whole", fast_full()),
                  dict(candidate(rivals[0], 2.0, "whole", fast_fuzzy()), ar_score=0.75)])
    add("bad-unknown-field", body, "unknown_field")

    # 4) fast 特征落在融合/神经区
    body = frame("bad-non-inference", "doc-bad-04", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full",
                 [candidate(gold, 2.2, "whole", dict(fast_full(), fusion_bidirectional_gain=0.4)),
                  candidate(rivals[0], 2.0, "whole", fast_fuzzy())])
    add("bad-non-inference", body, "non_inference_feature")

    # 5) fast 特征名不在 Feature::ALL
    body = frame("bad-unknown-feature", "doc-bad-05", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full",
                 [candidate(gold, 2.2, "whole", dict(fast_full(), teacher_logit=1.0)),
                  candidate(rivals[0], 2.0, "whole", fast_fuzzy())])
    add("bad-unknown-feature", body, "unknown_feature")

    # 6) intent 与 task 不一致
    body = frame("bad-intent", "doc-bad-06", "mid_sentence_insert", 0, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", good)
    add("bad-intent", body, "intent_mismatch")

    # 7) input_raw 不是小写全拼
    body = frame("bad-input", "doc-bad-07", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "JinTianDeHuiYi", gold, "full", good)
    add("bad-input", body, "input_not_pinyin")

    # 8) 只有一个候选
    body = frame("bad-single", "doc-bad-08", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", [candidate(gold, 2.2, "whole", fast_full())])
    add("bad-single", body, "single_candidate")

    # 9) 上下文槽位状态与文本不一致
    body = frame("bad-state", "doc-bad-09", "mid_sentence_insert", 1, None, "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", good)
    add("bad-state", body, "state_mismatch")

    # 10) task 不在任务表
    body = frame("bad-task", "doc-bad-10", "counterfactual_right", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", good)
    add("bad-task", body, "unknown_task")

    # 11) gold 为空
    body = frame("bad-empty-gold", "doc-bad-11", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", "", "full", good)
    add("bad-empty-gold", body, "empty_gold")

    # 12) 基础分不是有限值
    body = frame("bad-score", "doc-bad-12", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full",
                 [candidate(gold, 2.2, "whole", fast_full()),
                  candidate(rivals[0], "NaN", "whole", fast_fuzzy())])
    add("bad-score", body, "non_finite_score")

    # 13) 候选含非汉字
    body = frame("bad-candidate", "doc-bad-13", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full",
                 [candidate(gold, 2.2, "whole", fast_full()),
                  candidate("abc", 2.0, "whole", fast_fuzzy())])
    add("bad-candidate", body, "candidate_not_han")

    # 14) gold 含非汉字
    body = frame("bad-gold-han", "doc-bad-14", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", "jintian", "full", good)
    add("bad-gold-han", body, "gold_not_han")

    # 15) 候选条数超过 gold + 15
    many = [candidate(gold, 2.2, "whole", fast_full())] + [
        candidate(f"候选{index:02d}", 1.0 + index * 0.01, "whole", fast_fuzzy()) for index in range(32)
    ]
    body = frame("bad-budget", "doc-bad-15", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full", many)
    add("bad-budget", body, "candidate_budget")

    # 16) fast 值不是有限数
    body = frame("bad-fast-value", "doc-bad-16", "mid_sentence_insert", 1, "看", "text", "吧", "text",
                 "jintiandehuiyi", gold, "full",
                 [candidate(gold, 2.2, "whole", dict(fast_full(), dictionary_freq="Infinity")),
                  candidate(rivals[0], 2.0, "whole", fast_fuzzy())])
    add("bad-fast-value", body, "non_finite_feature")

    return frames, expected


def build_pool() -> dict:
    frames = valid_frames()
    bad, expected = invalid_frames()
    return {
        "schema": POOL_SCHEMA,
        "provenance": {
            "license": "synthetic_edit",
            "version": "w3-e-synthetic-v1",
            "generator": "tools/ranking/w3_export/make_fixture.py",
            "seed": SEED,
            "sources": ["synthetic:w3-e-handwritten-pool"],
            "notes": [
                "全部句子、拼音与竞争者均由本脚本手写生成;不读任何语料、个人记忆或盲测集。",
                "同一冻结池同时导出 L1(phase6 Schema v3)与 N(phase8 JSONL)。",
                "包含 16 条故意非法的帧,用于验证拒因与 fail-closed 来源校验。",
            ],
            "expected_rejections": expected,
        },
        "frames": frames + bad,
    }


def split_report(pool: dict) -> dict[str, int]:
    """Recompute the exporter split from doc/family/near_dup connectivity."""
    rows = [row for row in pool["frames"] if row["frame_id"].startswith("f-")]
    parent = list(range(len(rows)))

    def find(x: int) -> int:
        while parent[x] != x:
            parent[x] = parent[parent[x]]
            x = parent[x]
        return x

    def union(a: int, b: int) -> None:
        ra, rb = find(a), find(b)
        if ra != rb:
            parent[rb] = ra

    owners: dict[str, int] = {}
    for index, row in enumerate(rows):
        keys = [f"doc:{row['doc_id']}", f"gold:{row['gold']}"]
        if row.get("family"):
            keys.append(f"family:{row['family']}")
        near = row.get("near_dup") or normalize_key(
            (row.get("left") or "") + row["gold"] + (row.get("right") or "")
        )
        keys.append(f"near:{near}")
        for key in keys:
            if key in owners:
                union(owners[key], index)
            else:
                owners[key] = index
    groups: dict[int, list[int]] = {}
    for index in range(len(rows)):
        groups.setdefault(find(index), []).append(index)
    counts = {"train": 0, "val": 0, "holdout": 0}
    for members in groups.values():
        key = min(rows[index]["doc_id"] for index in members)
        counts[split_of_group(key)] += 1
    return {"groups": len(groups), "train": counts["train"], "val": counts["val"], "holdout": counts["holdout"]}


def whitelist_document(pool_bytes: bytes) -> dict:
    return {
        "schema": WHITELIST_SCHEMA,
        "notes": [
            "只有显式列出的来源允许进入 W3 导出;逐路径匹配规范化的绝对路径。",
            "upload_allowed=false:合成包只在本机自检,禁止上传。",
            "封存盲测、个人记忆与 replay2 三类路径在打开文件之前就被导出器拒绝。",
        ],
        "entries": [
            {
                "id": "synthetic_w3_pool",
                "kind": "synthetic_fixture",
                "path": "tools/ranking/w3_export/fixtures/synthetic_w3_pool.json",
                "sha256": hashlib.sha256(pool_bytes).hexdigest(),
                "license": "synthetic_edit",
                "version": "w3-e-synthetic-v1",
                "train_allowed": True,
                "upload_allowed": False,
                "derived_model_allowed": True,
            }
        ],
    }


def write_outputs() -> dict[str, int]:
    FIXTURES.mkdir(parents=True, exist_ok=True)
    pool = build_pool()
    pool_text = json.dumps(pool, ensure_ascii=False, indent=2) + "\n"
    pool_bytes = pool_text.encode("utf-8")
    POOL_PATH.write_bytes(pool_bytes)
    whitelist = whitelist_document(pool_bytes)
    WHITELIST_PATH.write_text(
        json.dumps(whitelist, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    return split_report(pool)


def check_outputs() -> int:
    if not POOL_PATH.exists() or not WHITELIST_PATH.exists():
        print(f"missing fixture: {POOL_PATH} / {WHITELIST_PATH}", file=sys.stderr)
        return 1
    pool_text = json.dumps(build_pool(), ensure_ascii=False, indent=2) + "\n"
    expected_pool = pool_text.encode("utf-8")
    actual_pool = POOL_PATH.read_bytes()
    if actual_pool != expected_pool:
        print("fixture drift: synthetic_w3_pool.json 需要重新生成", file=sys.stderr)
        return 1
    expected_whitelist = whitelist_document(expected_pool)
    actual_whitelist = json.loads(WHITELIST_PATH.read_text(encoding="utf-8"))
    if actual_whitelist != expected_whitelist:
        print("whitelist drift: whitelist_synthetic.json 需要重新生成", file=sys.stderr)
        return 1
    print("fixture OK: 与生成器逐字节一致")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)
    if args.check:
        return check_outputs()
    report = write_outputs()
    total = len(build_pool()["frames"])
    print(
        f"wrote {POOL_PATH.relative_to(HERE.parents[2])} ({total} frames) and "
        f"{WHITELIST_PATH.relative_to(HERE.parents[2])}"
    )
    print(f"split: {json.dumps(report, ensure_ascii=False)}")
    if report["val"] == 0 or report["holdout"] == 0:
        print("warning: val/holdout 为空,fixture 需要更多独立文档", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
