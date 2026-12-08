#!/usr/bin/env python3
"""语料扫描：流式读取一个来源，统计 1/2/3 元词组的词次与文档频次。

每个来源独立产出一份统计，由 build.py 按语域权重合并。值把词次和文档频次
压进一个整数 (词次 << 32 | 文档数)，同一批键只存一份，内存减半；超过上限时
丢弃低频键（Lossy Counting），只影响长尾。

用法：python3 scan.py --source ultra --max-chars 500000000 --out stats/ultra.pkl
"""

from __future__ import annotations

import argparse
import gzip
import heapq
import io
import json
import multiprocessing as mp
import os
import pickle
import random
import queue as queues
import re

import sys
import time
import traceback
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
# 只有出现这些高频繁体字才走较慢的繁简转换。
HANZI_CHAR = re.compile(r"[\u4e00-\u9fff]")
SENTENCE_END = re.compile(r"[，。！？；]")
WARC_HOST = re.compile(rb"WARC-Target-URI: https?://(?:www\.)?([^/\s:]+)")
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
TRAD = re.compile("[這們個為來時國會對於說過還學發經應樣開從點當間現長見關與頭將實體問話給後裡讓]")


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


def worker(queue, path: str) -> None:
    import jieba
    from zhconv import convert

    jieba.initialize()
    tables = [{}, {}, {}]
    floors = [1, 1, 1]
    docs = chars = tokens = 0
    mark = 0
    while (batch := queue.get()) is not None:
        for text in batch:
            if TRAD.search(text):
                text = convert(text, "zh-hans")
            seen: list[set] = [set(), set(), set()]
            for run in HANZI_RUN.findall(text):
                seq = jieba.lcut(run, HMM=True)
                tokens += len(seq)
                chars += len(run)
                for i, word in enumerate(seq):
                    grams = (word, word + seq[i + 1] if i + 1 < len(seq) else "",
                             word + seq[i + 1] + seq[i + 2] if i + 2 < len(seq) else "")
                    for n, gram in enumerate(grams):
                        # 单个 token 是分词器认定的整词，长词组才受长度上限约束。
                        if not gram or (n and len(gram) > MAX_WORD):
                            continue
                        table = tables[n]
                        if gram in seen[n]:
                            table[gram] += ONE
                        else:
                            seen[n].add(gram)
                            table[gram] = table.get(gram, 0) + ONE + 1
            docs += 1
        for n in (1, 2):
            tables[n], floors[n] = lossy(tables[n], floors[n])
        if chars - mark >= 50_000_000:
            mark = chars
            dump(path, tables, docs, chars, tokens)
    dump(path, tables, docs, chars, tokens)


def dump(path: str, tables: list, docs: int, chars: int, tokens: int) -> None:
    tmp = path + ".tmp"
    with open(tmp, "wb") as f:
        pickle.dump({"grams": tables, "docs": docs, "chars": chars, "tokens": tokens}, f,
                    protocol=pickle.HIGHEST_PROTOCOL)
    os.replace(tmp, path)


def ultra():
    from datasets import load_dataset

    for row in load_dataset("openbmb/Ultra-FineWeb", split="zh", streaming=True):
        yield row.get("content") or row.get("text") or ""


def fineweb2(since: str = "2021"):
    from datasets import load_dataset

    for row in load_dataset("HuggingFaceFW/fineweb-2", name="cmn_Hani", split="train", streaming=True).shuffle(seed=7, buffer_size=2000):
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


def local_corpus(path: str, lccc_json: bool = False):
    """读本地已经落盘的语料，离线复算用。

    远端源每次都要重下几个 GB，验证一个统计口径的改动不该付这个代价。
    `--file` 指向本地文件时走这里，产出与远端源同格式的 pkl。

    本地抓取件没经过行级清洗：`all.txt` 这类文件里 74% 是乱码和导航行，
    直接喂进统计会把词频拉偏。所以这里复用 commoncrawl 的同一套行判据。
    """
    if lccc_json:
        with gzip.open(path, "rt", encoding="utf-8") as f:
            for raw in f:
                row = json.loads(raw)
                dialog = row if isinstance(row, list) else row["dialog"]
                yield "，".join(s.replace(" ", "") for s in dialog)
        return
    if path.endswith(".gz"):
        stream = io.TextIOWrapper(gzip.GzipFile(path), encoding="utf-8", errors="replace")
    else:
        stream = open(path, encoding="utf-8", errors="replace")
    with stream:
        for line in stream:
            line = line.strip()
            if not line:
                continue
            if line.startswith("{"):
                try:
                    row = json.loads(line)
                except json.JSONDecodeError:
                    page = clean_page(line)
                    if page:
                        yield page
                    continue
                yield row.get("content") or row.get("text") or ""
            else:
                page = clean_page(line)
                if page:
                    yield page


def fetch(url: str):
    """Common Crawl 限流时返回 503，退避几次通常就能过。"""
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


def clean_page(body: str) -> str:
    """行级清洗：留下成句的中文，导航、标题列表和重复模板行都不是语言样本。"""
    kept = []
    for line in body.split("\n"):
        han = len(HANZI_CHAR.findall(line))
        if han < 12 or han / len(line) < 0.5 or not SENTENCE_END.search(line):
            continue
        digest = hash(line)
        if digest in SEEN_LINES:
            continue
        SEEN_LINES.add(digest)
        kept.append(line)
    if len(SEEN_LINES) > 8_000_000:
        SEEN_LINES.clear()
    return "\n".join(kept)


def commoncrawl(seed: int = 0, per_crawl: int = 400):
    """2025–2026 快照的 WET 文本。其余语料都停在 2023 年前后，这里是新词的来源。

    每站限额让词频反映「多少站在用」，单站刷词进不了词典；只取统计量，不留原文。
    """
    crawls = [c["id"] for c in json.load(fetch("https://index.commoncrawl.org/collinfo.json"))
              if c["id"] >= "CC-MAIN-2025"]
    rng = random.Random(seed)
    files = []
    for crawl in crawls:
        with fetch(f"https://data.commoncrawl.org/crawl-data/{crawl}/wet.paths.gz") as resp:
            paths = gzip.decompress(resp.read()).decode().split()
        files += rng.sample(paths, per_crawl)
    rng.shuffle(files)
    print(f"[cc] crawls={len(crawls)} files={len(files)}", flush=True)
    sites: dict[str, int] = {}
    for path in files:
        try:
            with fetch("https://data.commoncrawl.org/" + path) as resp:
                records = gzip.GzipFile(fileobj=resp).read().split(b"WARC/1.0\r\n")
        except Exception as exc:  # noqa: BLE001 - 单个分片失败不影响抽样
            print(f"[warn] {path}: {exc}", flush=True)
            continue
        for record in records:
            head, _, body = record.partition(b"\r\n\r\n")
            match = WARC_HOST.search(head)
            if not match or len(body) < 600:
                continue
            text = body.decode("utf-8", "ignore")
            if len(HANZI_CHAR.findall(text[:2000])) < 200:
                continue
            host = match.group(1).decode("ascii", "ignore")
            if sites.get(host, 0) >= SITE_CAP or SPAM.search(text):
                continue
            page = clean_page(text)
            if len(page) >= 200:
                sites[host] = sites.get(host, 0) + 1
                yield page


ZHIHU_SHARD = "https://huggingface.co/datasets/KrisTHL181/zhihu-qa/resolve/main/shards/"
# 知乎答案正文是 Markdown：图片链接和标题符号都会变成孤立词进 1 元表。
MD_IMAGE = re.compile(r"!\[[^\]]*\]\([^)]*\)")
MD_LINK = re.compile(r"\[([^\]]*)\]\([^)]*\)")
MD_MARKS = re.compile(r"[#*>`_~|]+")
HTML_TAG = re.compile(r"<[^>]{1,60}>")


def zhihu(shards: int = 93):
    """知乎答案：2010–2026 的社媒长文，负能量、口语、新词都在这里。

    Ultra/LCCC/CommonCrawl 都把脏话和情绪删干净了，模型在这些语域上必然失准；
    知乎是公开语料里少数还留着完整口语的地方。只读正文，不读问题标题——标题被
    运营改写过，词频不是自然语言。
    """
    import zstandard

    index = [f"part-{i:06d}.jsonl.zst" for i in range(1, shards + 1)]
    for name in index:
        with fetch(ZHIHU_SHARD + name) as resp:
            body = zstandard.ZstdDecompressor().decompress(resp.read(), max_output_size=1 << 31)
        for line in body.decode("utf-8", "replace").splitlines():
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("content") or ""
            if len(text) < 40:
                continue
            text = MD_IMAGE.sub("", text)
            text = MD_LINK.sub(r"\1", text)
            text = HTML_TAG.sub("", text)
            text = MD_MARKS.sub("\n", text)
            yield text


SOURCES = {"ultra": ultra, "fineweb2": fineweb2, "lccc": lccc, "commoncrawl": commoncrawl,
           "zhihu": zhihu}


def send(queue, item) -> None:
    """worker 崩溃后队列不再被消费，等太久就报错，别永远阻塞。"""
    queue.put(item, timeout=STALL)


def run(main) -> None:
    """跑完立即退出：datasets 的流式读取留有后台线程，解释器退不出去，内核会一直挂着。"""
    code = 1
    try:
        main()
        code = 0
    except BaseException:  # noqa: BLE001 - 失败路径同样要退出
        traceback.print_exc()
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(code)


def merge(paths: list[str], out: str) -> None:
    total = None
    for path in paths:
        with open(path, "rb") as f:
            part = pickle.load(f)
        if total is None:
            total = part
            continue
        for mine, theirs in zip(total["grams"], part["grams"]):
            for key, value in theirs.items():
                mine[key] = mine.get(key, 0) + value
        for name in ("docs", "chars", "tokens"):
            total[name] += part[name]
    with open(out, "wb") as f:
        pickle.dump(total, f, protocol=pickle.HIGHEST_PROTOCOL)
    print(f"[done] {out} docs={total['docs']} chars={total['chars']} tokens={total['tokens']} "
          f"grams={[len(t) for t in total['grams']]}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", choices=("ultra", "fineweb2", "lccc", "commoncrawl", "zhihu", "local"),
                        required=True)
    parser.add_argument("--file", default="", help="--source local 时读的本地语料；lccc jsonl 用 --lccc-json 解码")
    parser.add_argument("--lccc-json", action="store_true", help="本地文件是 LCCC 的 jsonl 对话格式")
    parser.add_argument("--max-chars", type=int, default=500_000_000)
    parser.add_argument("--workers", type=int, default=2)
    parser.add_argument("--seed", type=int, default=0, help="commoncrawl 抽样种子")
    parser.add_argument("--out", required=True)
    args = parser.parse_args()

    os.makedirs(os.path.dirname(args.out) or ".", exist_ok=True)
    queue = mp.Queue(maxsize=args.workers * 8)
    parts = [f"{args.out}.part{i}" for i in range(args.workers)]
    procs = [mp.Process(target=worker, args=(queue, p)) for p in parts]
    for proc in procs:
        proc.start()

    dedup = Dedup()
    skipped = 0
    sent = docs = 0
    batch: list[str] = []
    started = time.time()
    try:
        if args.source == "commoncrawl":
            stream = commoncrawl(args.seed)
        elif args.source == "local":
            if not args.file:
                raise SystemExit("--source local 需要 --file")
            stream = local_corpus(args.file, args.lccc_json)
        else:
            stream = SOURCES[args.source]()
        for text in stream:
            text = text[:MAX_DOC]
            cjk = sum(1 for ch in text if "一" <= ch <= "鿿")
            if cjk < (4 if args.source == "lccc" else 20):
                continue
            if dedup.duplicate(text):
                skipped += 1
                continue
            batch.append(text)
            sent += cjk
            docs += 1
            if len(batch) >= BATCH:
                send(queue, batch)
                batch = []
            if docs % 5000 == 0:
                print(f"[scan] {args.source} docs={docs} chars={sent/1e6:.0f}M {time.time()-started:.0f}s", flush=True)
            if sent >= args.max_chars:
                break
    except queues.Full:
        raise
    except Exception as exc:  # noqa: BLE001 - 流中断时保留已统计的部分
        print(f"[warn] stream stopped: {exc}", flush=True)
    if batch:
        send(queue, batch)
    for _ in procs:
        send(queue, None)
    for proc in procs:
        proc.join()
    if skipped:
        print(f"[dedup] dropped={skipped} ({skipped/max(skipped+docs,1):.2%})", flush=True)
    merge(parts, args.out)
    for path in parts:
        os.remove(path)
    # 流中断时保留已统计的部分，但太少就是来源出了问题，不能当成功往下走。
    if sent < args.max_chars * MIN_YIELD:
        raise SystemExit(f"{args.source} 只读到 {sent} 字，要求 {args.max_chars}")


if __name__ == "__main__":
    run(main)
