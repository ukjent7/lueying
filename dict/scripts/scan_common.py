"""scan.py / scan2.py / scan_merged.py 共用的清洗、去重与来源读取。

三份扫描器面向不同语料（远端源、本地合并语料、按源分流），但下面这些东西
必须只有一份实现，否则一处改了口径、另一处还在用旧判据：

- 词次/文档频次压缩格式和 Lossy Counting 截断
- 文档级近重复检测（bottom-k 草图）
- 网页行清洗、SPAM 判据、繁简标志
- 远端来源的流式读取与限流退避

只放与扫描 schema 无关的代码；`dump` / `merge` 的结构不同，留在各自文件里。
"""

from __future__ import annotations

import gzip
import heapq
import io
import json
import re
import time
import urllib.request
import zlib

ONE = 1 << 32
LIMIT = 4_500_000
MAX_DOC = 4000
BATCH = 64
MAX_WORD = 6
STALL = 1800
MIN_YIELD = 0.5

HANZI_RUN = re.compile(r"[一-鿿]+")
HANZI_CHAR = re.compile(r"[\u4e00-\u9fff]")
SENTENCE_END = re.compile(r"[，。！？；]")
TRAD = re.compile("[這們個為來時國會對於說過還學發經應樣開從點當間現長見關與頭將實體問話給後裡讓]")
# 采样站点里占比最大的两类垃圾：博彩和色情，词频会被它们的固定话术污染。
SPAM = re.compile("博彩|彩票|百家乐|时时彩|澳门|娱乐城|棋牌|赌场|开户|av|AV|成人|裸聊|一夜情|人妻|无码|三级片|代孕|发票|私服|外围")
SITE_CAP = 30
# 跨站转载挡不住：SITE_CAP 让每站各算一次，同一篇通稿被 200 个站转就拿到 200 份词频。
# 文档级近重复检测用 5 字 shingle 的 bottom-k 草图：近重复稿共享大部分最小哈希，
# 与已见草图重合 6/8 以上就整篇丢掉。
SHINGLE = 5
SKETCH = 8
DUP_HITS = 6
SKETCH_CAP = 6_000_000
SEEN_LINES: set[int] = set()


def lossy(table: dict, floor: int) -> tuple[dict, int]:
    if len(table) <= LIMIT:
        return table, floor
    while True:
        floor += 1
        kept = {k: v for k, v in table.items() if (v >> 32) >= floor}
        if len(kept) <= LIMIT // 2:
            return kept, floor


class Dedup:
    """文档级近重复检测：bottom-k 草图命中数达标即判重复。

    只存 32 位草图值（每篇 8 个），比存整篇签名省一个量级；近重复稿共享 6 个以上
    最小 shingle 哈希，随机稿件共享 0 个，所以不会误伤。
    """

    def __init__(self) -> None:
        self.seen: set[int] = set()
        self.dropped = 0
        self.capped = False

    def duplicate(self, text: str) -> bool:
        if self.capped or len(text) < 200:
            return False
        hashes = [zlib.crc32(text[i:i + SHINGLE].encode()) for i in range(0, len(text) - SHINGLE, 2)]
        if len(hashes) < SKETCH * 2:
            return False
        sketch = heapq.nsmallest(SKETCH, hashes)
        hits = sum(h in self.seen for h in sketch)
        if len(self.seen) < SKETCH_CAP:
            self.seen.update(sketch)
        else:
            self.capped = True
            print("[dedup] sketch cap reached, dedup off", flush=True)
        if hits >= DUP_HITS:
            self.dropped += 1
            return True
        return False


def fetch(url: str):
    """Common Crawl / 知乎限流时返回 503，退避几次通常就能过。"""
    req = urllib.request.Request(url, headers={"User-Agent": "lueying-dict"})
    for wait in (30, 60, 120, 300, 600):
        try:
            return urllib.request.urlopen(req, timeout=120)
        except OSError as exc:
            if getattr(exc, "code", None) == 404:
                raise
            print(f"[retry] {url}: {exc}", flush=True)
            time.sleep(wait)
    return urllib.request.urlopen(req, timeout=120)


def clean_page(body: str, template: re.Pattern | None = None) -> str:
    """行级清洗：留下成句的中文，导航、标题列表和重复模板行都不是语言样本。

    `template` 给出时，命中模板且少于 40 字的行也丢掉；正文里偶尔出现的固定短语
    仍保留。扫描 v1 不带模板表，扫描 v2 和合并语料共用同一张表。
    """
    kept = []
    for line in body.split("\n"):
        han = len(HANZI_CHAR.findall(line))
        if han < 12 or han / len(line) < 0.5 or not SENTENCE_END.search(line):
            continue
        if template is not None and template.search(line) and han < 40:
            continue
        digest = hash(line)
        if digest in SEEN_LINES:
            continue
        SEEN_LINES.add(digest)
        kept.append(line)
    if len(SEEN_LINES) > 8_000_000:
        SEEN_LINES.clear()
    return "\n".join(kept)


def ultra():
    from datasets import load_dataset

    for row in load_dataset("openbmb/Ultra-FineWeb", split="zh", streaming=True):
        yield row.get("content") or row.get("text") or ""


def fineweb2(since: str = "2021"):
    from datasets import load_dataset

    for row in load_dataset("HuggingFaceFW/fineweb-2", name="cmn_Hani", split="train",
                            streaming=True).shuffle(seed=7, buffer_size=2000):
        if row["date"] >= since:
            yield row["text"]


def lccc():
    url = "https://huggingface.co/datasets/silver/lccc/resolve/main/lccc_base_train.jsonl.gz"
    req = urllib.request.Request(url, headers={"User-Agent": "lueying-dict"})
    # 远端连接可能中途断开；读到多少算多少，调用方换别的来源继续。
    try:
        with urllib.request.urlopen(req, timeout=120) as resp:
            for raw in io.TextIOWrapper(gzip.GzipFile(fileobj=resp), encoding="utf-8"):
                row = json.loads(raw)
                dialog = row if isinstance(row, list) else row["dialog"]
                yield "，".join(s.replace(" ", "") for s in dialog)
    except (EOFError, OSError) as exc:
        print(f"[warn] lccc stopped: {exc}", flush=True)
