"""语料扫描 v2：用词典自身分词，统计词次与文档频次。

与 v1（`scan.py`）的区别只有一处：**分词器换成了候选词表本身**。

v1 用 jieba 切词，于是「什么算一个词」由 jieba 的词典决定——那份词典停在 2020 年，
`物联网`/`贴吧`/`拼多多`/`搬砖`/`抱枕` 都不在里面，它们作为整词的次数就永远拿不到，
只能以「跨词边界串」的形式出现在 2/3 元表里。把三张表相加会把 `我也` 这类纯边界串
抬成高频词；只读 1 元表又会把 `物联网` 这类真词丢掉。两个选择都错，因为问题不在读哪张表。

这里改成 Cassotis `count_general_word_frequency.py` 的做法：
  1. 词表 = 外部权威源合并（CC-CEDICT + 万象 + 白霜），不是任何分词器的词典
  2. 第一轮最长匹配起步
  3. 之后每轮用上一轮的词次做动态规划，每词代价 = log p(w) − WORD_COST
  4. 六轮后词次不再移动

`WORD_COST = 1000` 让「少切一刀」永远赢过任何概率差：一段文字若有 n 个词的切法和 n+1 个词
的切法，前者无条件胜出。这一条是「最少词数切分」的名字来源，也是 `化为` 不会在
`转化为` 里被计数的原因。

输出 schema 与 v1 完全一致（`grams[0..2]`、`docs`、`chars`、`tokens`），`build.py` 不用改。
但 `grams[1]`/`grams[2]` 的语义变了：v1 是「jieba 切出来的相邻词拼接」，这里是
「本轮切分里相邻的词典词拼接」。两者都表示跨词边界，都**不**应当作词次使用。
"""

from __future__ import annotations

import argparse
import collections
import gzip
import heapq
import io
import json
import math
import multiprocessing as mp
import os
import pickle
import queue as queues
import re
import sys
import time
import traceback
import urllib.request
import zlib

HANZI_RUN = re.compile(r"[一-鿿]+")
HANZI_CHAR = re.compile(r"[\u4e00-\u9fff]")
SENTENCE_END = re.compile(r"[，。！？；]")
TRAD = re.compile("[這們個為來時國會對於說過還學發經應樣開從點當間現長見關與頭將實體問話給後裡讓]")
SPAM = re.compile("博彩|彩票|百家乐|时时彩|澳门|娱乐城|棋牌|赌场|开户|av|AV|成人|裸聊|一夜情|人妻|无码|三级片|代孕|发票|私服|外围")
# 网页模板行：每条都带，但不是语言。只在与「短行」同时成立时丢弃，避免误伤正文。
TEMPLATE = re.compile("上一篇|下一篇|当前位置|原标题|发布时间|责任编辑|来源：|点击量|浏览量|相关阅读|版权所有")

ONE = 1 << 32
LIMIT = 4_500_000
MAX_DOC = 4000
BATCH = 64
MAX_WORD = 6
STALL = 1800
MIN_YIELD = 0.5
SITE_CAP = 30
SHINGLE = 5
SKETCH = 8
DUP_HITS = 6
SKETCH_CAP = 6_000_000

# 每多切一个词要付的代价（nats）。必须远大于任何词的概率差：
# 常用词与罕见词的 log p 差约 20 nats，而这里一次付 1000。
WORD_COST = 1000.0
# 未观测词的概率平滑。0.5 与 Cassotis 一致，含义是「比观测到一次更不确定」。
SMOOTHING = 0.5
PASSES = 6
# 虚词字，仅供分析脚本做对照；扫描管线不按它过滤任何词。
FUNCTION_CHARS = set("的了着过是在有个么就都也很不没我你他她它们这那哪什怎吗呢吧啊呀哦嗯"
                     "和与把被给对从到说要做会能可以还又才再之其所以为于而且或但如若因")
# GBK/UTF-8 混错的标志串。它们会在乱码页里高频出现，没有任何语言意义。
MOJIBAKE = ("锟斤拷", "烫烫烫", "屯屯屯", "锘", "鎴", "鐨", "浣", "涓")

SEEN_LINES: set[int] = set()


def load_dict_words(paths: list[str], agree: bool = False) -> tuple[set[str], set[str], set[str]]:
    """从 Rime 词典和 CC-CEDICT 读分词词表，返回 (分词词表, 权威词集, 两家共有的词)。

    Rime 行格式：`词<TAB>带调拼音<TAB>权重`。只取词形，权重和读音都不读——
    它们的权重是另一套口径，混进来会把词频拉偏。

    `agree=True` 时分词词表取 CC-CEDICT 与两家社区词库的交集。Rime 社区词库
    同时收「词典认可的词」和「输入法要能打的常用搭配」，直接用全表会让
    `工作地点` 这类长搭配抢走 `工作` 的词次；两家独立维护的词库都收，
    才说明这个词有独立的成词依据。
    """
    authority: set[str] = set()
    families: dict[str, set[str]] = {}
    for path in paths:
        name = os.path.basename(path).lower()
        if path.endswith(".gz"):
            stream = gzip.open(path, "rt", encoding="utf-8", errors="replace")
        else:
            stream = open(path, encoding="utf-8", errors="replace")
        with stream:
            if path.endswith("cedict.gz"):
                for line in stream:
                    if line.startswith("#") or not line.strip():
                        continue
                    p = line.split(" ", 2)
                    if len(p) < 3:
                        continue
                    for w in p[1].split():
                        if 2 <= len(w) <= MAX_WORD and HANZI_RUN.fullmatch(w):
                            authority.add(w)
            else:
                family = "wanxiang" if "wanxiang" in name or "jichu" in name else "frost"
                table = families.setdefault(family, set())
                for line in stream:
                    if not line or line.startswith("#"):
                        continue
                    head = line.split("\t", 1)[0].strip()
                    if 2 <= len(head) <= MAX_WORD and HANZI_RUN.fullmatch(head):
                        table.add(head)
    union = set().union(*families.values()) if families else set()
    shared: set[str] = set()
    if agree and len(families) > 1:
        shared = set.intersection(*families.values())
        words = authority | shared
        print(f"[dict] agree: cedict={len(authority):,} "
              f"{'/'.join(f'{k}={len(v):,}' for k, v in families.items())} "
              f"shared={len(shared):,} → {len(words):,}", flush=True)
    else:
        words = authority | union
    return words, authority, shared


class Segmenter:
    """最少词数切分：最长匹配起步，之后按上一轮词次做动态规划。"""

    def __init__(self, words: set[str]):
        self.words = words
        # 前缀集合用来在 DP 里提前剪枝：`物联网` 的 `物联` 是前缀，`物联X` 不是就停。
        self.prefixes = {w[:i] for w in words for i in range(2, len(w) + 1)}
        self.lengths = sorted({len(w) for w in words}, reverse=True)
        self.costs: tuple[dict, dict, float] | None = None

    def set_counts(self, word_counts: collections.Counter, char_counts: collections.Counter) -> None:
        total = sum(word_counts.values()) + sum(char_counts.values()) + 1
        log_total = math.log(total)
        self.costs = (
            {w: math.log(word_counts.get(w, 0) + SMOOTHING) - log_total - WORD_COST
             for w in self.words},
            {c: math.log(n + SMOOTHING) - log_total - WORD_COST for c, n in char_counts.items()},
            math.log(SMOOTHING) - log_total - WORD_COST,
        )

    def longest_first(self, run: str, word_counts, char_counts) -> None:
        i, n = 0, len(run)
        while i < n:
            end = 0
            for length in self.lengths:
                if i + length > n:
                    continue
                if run[i:i + length] in self.words:
                    end = length
                    break
            if end:
                word_counts[run[i:i + end]] += 1
                i += end
            else:
                char_counts[run[i]] += 1
                i += 1

    def cut(self, run: str, word_counts, char_counts) -> None:
        word_cost, char_cost, unknown_cost = self.costs
        n = len(run)
        best = [-math.inf] * (n + 1)
        back = [0] * (n + 1)
        best[0] = 0.0
        for start in range(n):
            base = best[start]
            if base == -math.inf:
                continue
            value = base + char_cost.get(run[start], unknown_cost)
            if value > best[start + 1]:
                best[start + 1] = value
                back[start + 1] = start
            for length in self.lengths:
                end = start + length
                if end > n:
                    continue
                piece = run[start:end]
                if piece not in self.prefixes and piece not in word_cost:
                    continue
                cost = word_cost.get(piece)
                if cost is not None and base + cost > best[end]:
                    best[end] = base + cost
                    back[end] = start
        end = n
        while end > 0:
            start = back[end]
            if end - start == 1:
                char_counts[run[start]] += 1
            else:
                word_counts[run[start:end]] += 1
            end = start


def lossy(table: dict, floor: int) -> tuple[dict, int]:
    if len(table) <= LIMIT:
        return table, floor
    while True:
        floor += 1
        kept = {k: v for k, v in table.items() if (v >> 32) >= floor}
        if len(kept) <= LIMIT // 2:
            return kept, floor


class Dedup:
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


def worker(queue, path: str, dict_paths: list[str], agree: bool = False,
           split: bool = False) -> None:
    from zhconv import convert

    words, authority, shared = load_dict_words(dict_paths, agree)
    # 边界证据只对词表已收录的词有意义：非词表串的 g1/g2 是跨词边界碎片。
    boundary_known = authority | shared
    seg = Segmenter(words)
    char_vocab = {w[i:i + n] for w in words for n in (2, 3)
                  for i in range(len(w) - n + 1)}
    print(f"[worker] 词表 {len(words)} 权威 {len(authority)} 前缀 {len(seg.prefixes)} "
          f"字符片段 {len(char_vocab):,}", flush=True)

    # 每个 worker 各自跑满 PASSES 轮：语料是流式的，不能像 Cassotis 那样先落盘再遍历六遍。
    # 代价是内存里要留一批文本；按 MAX_DOC 截断后 64 条一批，约 250KB。
    pending: list[tuple[str, str | None]] = []
    word_counts: collections.Counter = collections.Counter()
    char_counts: collections.Counter = collections.Counter()
    tables = [{}, {}, {}]
    floors = [1, 1, 1]
    chargrams = [{}, {}, {}]
    char_floors = [1, 1, 1]
    docs = chars = tokens = 0
    # 按源统计：g0 全量；g1/g2 只收词表内词（边界证据），避免 5 份亿级表。
    # 不按源分表时保持旧行为，一个 tag 也不建。
    tag_tables: dict[str, dict] = {}

    def tag_state(tag: str) -> dict:
        return tag_tables.setdefault(tag, {
            "grams": [{}, {}, {}], "docs": 0, "chars": 0, "tokens": 0,
        })

    def run_pass(batch: list[tuple[str, str | None]], first: bool) -> None:
        nonlocal word_counts, char_counts
        wc: collections.Counter = collections.Counter()
        cc: collections.Counter = collections.Counter()
        for text, _ in batch:
            for run in HANZI_RUN.findall(text):
                if first:
                    seg.longest_first(run, wc, cc)
                else:
                    seg.cut(run, wc, cc)
        word_counts, char_counts = wc, cc

    def final_count(batch: list[tuple[str, str | None]]) -> None:
        nonlocal tokens
        for text, tag in batch:
            tt = tag_state(tag) if split and tag else None
            for run in HANZI_RUN.findall(text):
                seq = split_with(seg, run)
                tokens += len(seq)
                if tt is not None:
                    tt["tokens"] += len(seq)
                seen = [set(), set(), set()]
                for i, word in enumerate(seq):
                    grams = (word,
                             word + seq[i + 1] if i + 1 < len(seq) else "",
                             word + seq[i + 1] + seq[i + 2] if i + 2 < len(seq) else "")
                    for n, gram in enumerate(grams):
                        if not gram or (n and len(gram) > MAX_WORD):
                            continue
                        repeat = gram in seen[n]
                        if not repeat:
                            seen[n].add(gram)
                        table = tables[n]
                        if repeat:
                            table[gram] += ONE
                        else:
                            table[gram] = table.get(gram, 0) + ONE + 1
                        # 按源：g0 全量，g1/g2 只收词表内词——它们才可能是被切碎的真词。
                        if tt is not None and (n == 0 or gram in boundary_known):
                            ttab = tt["grams"][n]
                            if repeat:
                                ttab[gram] += ONE
                            else:
                                ttab[gram] = ttab.get(gram, 0) + ONE + 1
                cseen = [set(), set(), set()]
                for i, ch in enumerate(run):
                    for n, gram in enumerate((ch, run[i:i + 2], run[i:i + 3])):
                        if len(gram) < n + 1 or (n and gram not in char_vocab):
                            continue
                        table = chargrams[n]
                        if gram in cseen[n]:
                            table[gram] += ONE
                        else:
                            cseen[n].add(gram)
                            table[gram] = table.get(gram, 0) + ONE + 1

    mark = 0
    while (batch := queue.get()) is not None:
        texts: list[tuple[str, str | None]] = []
        for text, tag in batch:
            if TRAD.search(text):
                text = convert(text, "zh-hans")
            texts.append((text, tag))
            cjk = sum(1 for ch in text if "一" <= ch <= "鿿")
            chars += cjk
            docs += 1
            if split and tag:
                tt = tag_state(tag)
                tt["chars"] += cjk
                tt["docs"] += 1
        pending.extend(texts)

        # 攒够一个 pass 的量就跑一轮；不够就继续攒。
        if chars - mark >= 20_000_000:
            mark = chars
            for p in range(PASSES):
                t = time.time()
                run_pass(pending, p == 0)
                if p + 1 < PASSES:
                    seg.set_counts(word_counts, char_counts)
                print(f"[pass {p+1}/{PASSES}] docs={docs} 词次={sum(word_counts.values()):,} "
                      f"单字={sum(char_counts.values()):,} {time.time()-t:.1f}s", flush=True)
            # 最终词次落进 1 元表；2/3 元表用最后一轮的切分重新统计相邻对。
            final_count(pending)
            pending.clear()
            for n in (1, 2):
                tables[n], floors[n] = lossy(tables[n], floors[n])
            for n in (1, 2):
                chargrams[n], char_floors[n] = lossy(chargrams[n], char_floors[n])
            dump(path, tables, chargrams, docs, chars, tokens,
                 tag_tables if split else None)
    # 收尾：剩下的不足一轮也跑一遍，不浪费。
    if pending:
        for p in range(PASSES):
            run_pass(pending, p == 0)
            if p + 1 < PASSES:
                seg.set_counts(word_counts, char_counts)
        final_count(pending)
    dump(path, tables, chargrams, docs, chars, tokens,
         tag_tables if split else None)


def split_with(seg: Segmenter, run: str) -> list[str]:
    """返回切分序列（与 cut 的 DP 同一套代价）。"""
    word_cost, char_cost, unknown_cost = seg.costs
    n = len(run)
    best = [-math.inf] * (n + 1)
    back = [0] * (n + 1)
    best[0] = 0.0
    for start in range(n):
        base = best[start]
        if base == -math.inf:
            continue
        value = base + char_cost.get(run[start], unknown_cost)
        if value > best[start + 1]:
            best[start + 1] = value
            back[start + 1] = start
        for length in seg.lengths:
            end = start + length
            if end > n:
                continue
            piece = run[start:end]
            if piece not in seg.prefixes and piece not in word_cost:
                continue
            cost = word_cost.get(piece)
            if cost is not None and base + cost > best[end]:
                best[end] = base + cost
                back[end] = start
    out = []
    end = n
    while end > 0:
        start = back[end]
        out.append(run[start:end])
        end = start
    out.reverse()
    return out


def dump(path: str, tables: list, chargrams: list, docs: int, chars: int, tokens: int,
         tags: dict | None = None) -> None:
    tmp = path + ".tmp"
    with open(tmp, "wb") as f:
        pickle.dump({"grams": tables, "chargrams": chargrams,
                     "docs": docs, "chars": chars, "tokens": tokens,
                     "tags": tags or {}}, f,
                    protocol=pickle.HIGHEST_PROTOCOL)
    os.replace(tmp, path)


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
    try:
        with urllib.request.urlopen(req, timeout=120) as resp:
            for raw in io.TextIOWrapper(gzip.GzipFile(fileobj=resp), encoding="utf-8"):
                row = json.loads(raw)
                dialog = row if isinstance(row, list) else row["dialog"]
                yield "，".join(s.replace(" ", "") for s in dialog)
    except (EOFError, OSError) as exc:
        print(f"[warn] lccc stopped: {exc}", flush=True)


def is_mojibake(text: str) -> bool:
    """乱码页检测。GBK 与 UTF-8 混错时会出现固定串，整页都不可用。"""
    return any(mark in text for mark in MOJIBAKE)


def local_corpus(path: str, lccc_json: bool = False, tagged: bool = False):
    """读本地已经落盘的语料。

    本地抓取件没经过行级清洗：`all.txt` 这类文件里绝大多数是乱码和导航行，
    直接喂进统计会把词频拉偏。所以这里复用 commoncrawl 的同一套行判据，
    并且同样走 SPAM 过滤——C4 分片里博彩站占比不低，`棋牌`/`时时彩`/`娱乐城`
    这些词在不过滤时能进 top 30。

    `tagged=True` 时返回 `(正文, 源标签)`：merge.py 的产物带 `s`，按源分表要用它。
    没有标签的旧文件按 `local` 记。
    """
    def emit(text: str, tag: str = "local"):
        return (text, tag) if tagged else text

    if lccc_json:
        with gzip.open(path, "rt", encoding="utf-8") as f:
            for raw in f:
                row = json.loads(raw)
                dialog = row if isinstance(row, list) else row["dialog"]
                yield emit("，".join(s.replace(" ", "") for s in dialog))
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
                    if page and not SPAM.search(page) and not is_mojibake(page):
                        yield emit(page)
                    continue
                if "t" in row:
                    # merge.py 的产物：清洗已在上游统一完成，扫描器不再二次过滤。
                    text = row["t"]
                    if text:
                        yield emit(text, row.get("s") or "local")
                    continue
                text = row.get("content") or row.get("text") or ""
            else:
                text = clean_page(line)
            if text and not SPAM.search(text) and not is_mojibake(text):
                yield emit(text)


def fetch(url: str):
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
    """行级清洗：留下成句的中文，导航、标题列表和重复模板行都不是语言样本。

    模板行（`上一篇`/`当前位置`/`发布时间`/`原标题`）会在每个页面出现一次，
    累起来能进高频段，但它们不是语言。这类行有个稳定特征：包含固定短语，
    且长度短、没有句末标点。
    """
    kept = []
    for line in body.split("\n"):
        han = len(HANZI_CHAR.findall(line))
        if han < 12 or han / len(line) < 0.5 or not SENTENCE_END.search(line):
            continue
        if TEMPLATE.search(line) and han < 40:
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
    import random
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
        except Exception as exc:  # noqa: BLE001
            print(f"[warn] {path}: {exc}", flush=True)
            continue
        for record in records:
            head, _, body = record.partition(b"\r\n\r\n")
            match = re.search(rb"WARC-Target-URI: https?://(?:www\.)?([^/\s:]+)", head)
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


MD_IMAGE = re.compile(r"!\[[^\]]*\]\([^)]*\)")
MD_LINK = re.compile(r"\[([^\]]*)\]\([^)]*\)")
MD_MARKS = re.compile(r"[#*>`_~|]+")
HTML_TAG = re.compile(r"<[^>]{1,60}>")


def zhihu(shards: int = 93):
    import zstandard
    from huggingface_hub import hf_hub_download

    for i in range(1, shards + 1):
        path = hf_hub_download(repo_id="KrisTHL181/zhihu-qa",
                               filename=f"shards/part-{i:06d}.jsonl.zst", repo_type="dataset")
        with open(path, "rb") as f:
            body = zstandard.ZstdDecompressor().decompress(f.read(), max_output_size=1 << 31)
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


SOURCES = {"ultra": ultra, "fineweb2": fineweb2, "lccc": lccc,
           "commoncrawl": commoncrawl, "zhihu": zhihu}


def send(queue, item, procs=None) -> None:
    """入队；worker 死掉时立即报错，避免队列满了以后主进程空等。"""
    deadline = time.time() + STALL
    while True:
        try:
            queue.put(item, timeout=5)
            return
        except queues.Full:
            dead = [p for p in (procs or ()) if not p.is_alive()]
            if dead:
                detail = ", ".join(f"pid={p.pid} exit={p.exitcode}" for p in dead)
                raise RuntimeError(f"worker 已退出: {detail}")
            if time.time() > deadline:
                raise RuntimeError("队列 1800s 没有推进")
            if procs is None:
                raise


def run(main) -> None:
    code = 1
    try:
        main()
        code = 0
    except BaseException:  # noqa: BLE001
        traceback.print_exc()
        for proc in mp.active_children():
            proc.terminate()
            proc.join(timeout=5)
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(code)


def merge(paths: list[str], out: str) -> dict:
    total = None
    for path in paths:
        with open(path, "rb") as f:
            part = pickle.load(f)
        if total is None:
            total = part
            total.setdefault("tags", {})
            continue
        for mine, theirs in zip(total["grams"], part["grams"]):
            for key, value in theirs.items():
                mine[key] = mine.get(key, 0) + value
        for mine, theirs in zip(total["chargrams"], part["chargrams"]):
            for key, value in theirs.items():
                mine[key] = mine.get(key, 0) + value
        for name in ("docs", "chars", "tokens"):
            total[name] += part[name]
        for tag, theirs in part.get("tags", {}).items():
            mine = total["tags"].setdefault(tag, {
                "grams": [{}, {}, {}], "docs": 0, "chars": 0, "tokens": 0})
            for n in range(3):
                for key, value in theirs["grams"][n].items():
                    mine["grams"][n][key] = mine["grams"][n].get(key, 0) + value
            for name in ("docs", "chars", "tokens"):
                mine[name] += theirs[name]
    with open(out, "wb") as f:
        pickle.dump(total, f, protocol=pickle.HIGHEST_PROTOCOL)
    print(f"[done] {out} docs={total['docs']} chars={total['chars']} tokens={total['tokens']} "
          f"grams={[len(t) for t in total['grams']]} tags={len(total.get('tags') or {})}",
          flush=True)
    return total


def write_tags(total: dict, out: str) -> None:
    """把合并后的按源统计写成独立 pkl：`{out}/{tag}.pkl`，build.py 直接当 --stats。"""
    tags = total.get("tags") or {}
    if not tags:
        print("[tags] 没有按源数据：输入没有 `s` 标签，或没开 --split-tags", flush=True)
        return
    os.makedirs(out, exist_ok=True)
    manifest = {}
    for tag, tt in sorted(tags.items()):
        path = os.path.join(out, f"{tag}.pkl")
        with open(path, "wb") as f:
            pickle.dump({"grams": tt["grams"], "chargrams": [{}, {}, {}],
                         "docs": tt["docs"], "chars": tt["chars"], "tokens": tt["tokens"],
                         "tags": {}}, f, protocol=pickle.HIGHEST_PROTOCOL)
        manifest[tag] = {"observedIn": tag, "unit": "tokens", "total": tt["tokens"],
                         "docs": tt["docs"], "chars": tt["chars"],
                         "words": len(tt["grams"][0])}
        print(f"[tags] {path} docs={tt['docs']} chars={tt['chars']/1e6:.1f}M "
              f"tokens={tt['tokens']/1e6:.1f}M words={len(tt['grams'][0])}", flush=True)
    with open(os.path.join(out, "manifest.json"), "w", encoding="utf-8") as f:
        json.dump(manifest, f, ensure_ascii=False, indent=1)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", choices=("ultra", "fineweb2", "lccc", "commoncrawl", "zhihu", "local"),
                        required=True)
    parser.add_argument("--file", default="")
    parser.add_argument("--lccc-json", action="store_true")
    parser.add_argument("--dict", nargs="+", required=True,
                        help="候选词形来源：Rime 词典 + cedict.gz。分词词表就是这张表。")
    parser.add_argument("--agreed", action="store_true",
                        help="分词词表取 CC-CEDICT 与两家社区词库一致的部分，避免长搭配抢词次")
    parser.add_argument("--max-chars", type=int, default=500_000_000)
    parser.add_argument("--workers", type=int, default=2)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--out", required=True)
    parser.add_argument("--split-tags", action="store_true",
                        help="按 merge.py 的 `s` 标签分源统计（只对带标签的本地合并语料有意义）")
    parser.add_argument("--split-dir", default="",
                        help="按源 pkl 的输出目录，默认 <out>.tags")
    args = parser.parse_args()

    os.makedirs(os.path.dirname(args.out) or ".", exist_ok=True)
    queue = mp.Queue(maxsize=args.workers * 8)
    parts = [f"{args.out}.part{i}" for i in range(args.workers)]
    procs = [mp.Process(target=worker,
                        args=(queue, p, args.dict, args.agreed, args.split_tags))
            for p in parts]
    for proc in procs:
        proc.start()

    dedup = Dedup()
    skipped = 0
    sent = docs = 0
    batch: list[tuple[str, str | None]] = []
    started = time.time()
    try:
        if args.source == "commoncrawl":
            stream = commoncrawl(args.seed)
        elif args.source == "local":
            if not args.file:
                raise SystemExit("--source local 需要 --file")
            stream = local_corpus(args.file, args.lccc_json, tagged=args.split_tags)
        else:
            stream = SOURCES[args.source]()
        if args.split_tags and args.source != "local":
            stream = ((text, args.source) for text in stream)
        for item in stream:
            if isinstance(item, tuple):
                text, tag = item
            else:
                text, tag = item, None
            text = text[:MAX_DOC]
            cjk = sum(1 for ch in text if "一" <= ch <= "鿿")
            if cjk < 1:
                continue
            if dedup.duplicate(text):
                skipped += 1
                continue
            batch.append((text, tag))
            sent += cjk
            docs += 1
            if len(batch) >= BATCH:
                send(queue, batch, procs)
                batch = []
            if docs % 5000 == 0:
                print(f"[scan] {args.source} docs={docs} chars={sent/1e6:.0f}M {time.time()-started:.0f}s",
                      flush=True)
            if sent >= args.max_chars:
                break
    except queues.Full:
        raise
    except Exception as exc:  # noqa: BLE001
        print(f"[warn] stream stopped: {exc}", flush=True)
    if batch:
        send(queue, batch, procs)
    for _ in procs:
        send(queue, None, procs)
    for proc in procs:
        proc.join()
        if proc.exitcode:
            raise RuntimeError(f"worker pid={proc.pid} 退出码 {proc.exitcode}")
    if skipped:
        print(f"[dedup] dropped={skipped} ({skipped/max(skipped+docs,1):.2%})", flush=True)
    total = merge(parts, args.out)
    for path in parts:
        os.remove(path)
    if args.split_tags:
        write_tags(total, args.split_dir or args.out + ".tags")
    if sent < args.max_chars * MIN_YIELD:
        raise SystemExit(f"{args.source} 只读到 {sent} 字，要求 {args.max_chars}")


if __name__ == "__main__":
    run(main)
