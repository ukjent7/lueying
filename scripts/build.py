#!/usr/bin/env python3
"""掠影词典构建：语料统计 + 上下文读音 → 多档 main.tsv / main.pyd。

词条与词频只来自 scan.py 的语料统计，混合权重在开发集上学出来；读音优先取 annotate.py
在真实句子上得到的分布，其次是词级词表（phrase-pinyin-data、CC-CEDICT），最后
按最长匹配拼接。词典档位由同一条效用排序截断：

    效用 = 混合概率 × 词表可信度 × 解码必要性

解码必要性来自拿掉这个词后的整句解码：同一拼音仍能解出这个词，说明它可由更短
的词拼出（「的影响」= 的 + 影响），收录它只增加体积，效用打折。这样碎片词自然
沉底，体积与准确率落在同一条曲线上。
"""

from __future__ import annotations

import argparse
import gzip
import json
import math
import os
import pickle
import re
import struct
import sys
import unicodedata
import zlib
from collections import Counter, defaultdict

from legal_syllables import LEGAL_SYLLABLES

MAGIC = b"PYD2\x00\x00\x00\x01"
HANZI = re.compile(r"^[一-鿿]+$")
HANZI_RUN = re.compile("[\u4e00-\u9fff]+")
MAX_LEN = 10
# 与引擎 WORD_PENALTY 同义：路径每多一个词的对数代价。
WORD_PENALTY = 2.2
SCALE = 1_000_000_000
REDUNDANT = 0.05
SPAM_CAP = 500 / SCALE
# 社区词库（万象/白霜）的权重换成概率的量纲：log p = LOG_A + LOG_B * log(weight)。
# 在语料里有观测的 28 万个词上最小二乘拟合，残差 1.52 log 单位（约 4.6 倍），
# 只够当先验，不能当观测——所以零证据词仍单独记账、单独排序。
LOG_A = -18.7364
LOG_B = 0.5902
# 零观测词相对「有观测词」的入档折扣。语料里一次没出现，就不能和观测词同权：
# 一家词库收的条目里混着大量跨词碎片，两家都收才说明有独立的成词依据。
SEED_AGREED = 0.3
SEED_SINGLE = 0.02
SEED_LEXICON = 0.005
# 网页源的刷词判据：df 只有 2 时，同一篇里反复出现的次数不能超过这个倍数。
# 实测 CC 多字词 count/df 中位数 2.0、p99 是 8；刷屏与站群模板在 50 以上。
WEB_SPIKE_RATIO = 8.0
# FineWeb-2 混着成人站模板：自慰 286 ppm，其余来源都不到 4。高出其余来源最高值 SPIKE 倍的
# 部分不算，只有它一家有的词最多算 LONE，这样真词回到真实词频，模板串掉出词典。
SPIKE = 5.0
LONE = 0.5e-6
MIN_SHARE = 0.08
MIN_OBSERVED = 4
AMBIGUOUS = 0.97
# 规范字表也收的异读，g2pW 却几乎只给它：血液 → xie'ye。
MAINLAND = {("血", "xie"): "xue", ("熟", "shou"): "shu"}
NEED_LIMIT = 600_000
WEB_MIN_DF = 8
# 单字读音占比下限：规范字表收录的读音即使语料罕见也要能打出来。
CHAR_FLOOR = 0.002
COMBINING_V = {"ǖ": "v", "ǘ": "v", "ǚ": "v", "ǜ": "v", "ü": "v"}


def toneless(raw: str) -> str:
    """带调拼音 → 引擎音节。ü 要在去调之前处理，否则 ǚ 会被分解成 u。"""
    s = "".join(COMBINING_V.get(ch, ch) for ch in raw.strip().lower()).replace("u:", "v")
    s = unicodedata.normalize("NFD", s)
    s = "".join(ch for ch in s if not unicodedata.combining(ch))
    s = re.sub(r"[0-9]", "", s)
    return {"lue": "lve", "nue": "nve", "r": "er"}.get(s, s)


def split_pinyin(text: str) -> list[str]:
    return [toneless(x) for x in re.split(r"[\s,，、]+", text.strip()) if x.strip()]


def legal_key(word: str, syllables: list[str]) -> str | None:
    if len(word) == len(syllables) and all(s in LEGAL_SYLLABLES for s in syllables):
        return "'".join(syllables)
    return None


def load_8105(path: str) -> dict[str, list[str]]:
    chars: dict[str, list[str]] = {}
    with open(path, encoding="utf-8-sig") as f:
        for raw in f:
            parts = raw.rstrip("\n").split("\t")
            if len(parts) < 3 or len(parts[1].strip()) != 1:
                continue
            ch = parts[1].strip()
            found = [s for s in dict.fromkeys(split_pinyin(parts[2])) if s in LEGAL_SYLLABLES]
            if found:
                chars[ch] = found
    # 这三个字规范读音是成音节鼻音，键盘上按常用近音输入。
    for ch, fallback in {"呒": ["wu"], "呣": ["mu"], "嗯": ["en"]}.items():
        chars.setdefault(ch, fallback)
    return chars


def load_pinyin_data(path: str) -> dict[str, list[str]]:
    chars: dict[str, list[str]] = {}
    with open(path, encoding="utf-8") as f:
        for raw in f:
            m = re.match(r"U\+([0-9A-Fa-f]+):\s*([^#]+)", raw)
            if m:
                found = [s for s in dict.fromkeys(split_pinyin(m.group(2))) if s in LEGAL_SYLLABLES]
                if found:
                    chars[chr(int(m.group(1), 16))] = found
    return chars


def load_phrases(path: str) -> dict[str, set[str]]:
    words: dict[str, set[str]] = defaultdict(set)
    with open(path, encoding="utf-8") as f:
        for raw in f:
            if raw.startswith("#") or ":" not in raw:
                continue
            word, pinyin = (x.strip() for x in raw.split("#")[0].split(":", 1))
            if HANZI.match(word) and 2 <= len(word) <= MAX_LEN:
                key = legal_key(word, split_pinyin(pinyin))
                if key:
                    words[word].add(key)
    return words


def load_cedict(path: str, words: dict[str, set[str]]) -> set[str]:
    """CC-CEDICT 的简体词条。

    以前按「拼音首字母大写」把专名排除在通用词表外。那个判据把 `物联网`、`拼多多`、
    `中国大陆`、`一带一路` 一并排掉了：它们是多字新词，CEDICT 的拼音首字母正好大写，
    于是一边进不了候选池，一边也进不了边界计数的放行集合，语料里出现六千次也收不进来。
    专名与普通词的区别不影响本项目的用途（词形、读音、词频都由语料给），所以全收。
    """
    common: set[str] = set()
    with gzip.open(path, "rt", encoding="utf-8") as f:
        for raw in f:
            m = re.match(r"\S+ (\S+) \[([^\]]+)\]", raw)
            if not m or raw.startswith("#"):
                continue
            word, pinyin = m.groups()
            if not HANZI.match(word) or not 2 <= len(word) <= MAX_LEN:
                continue
            key = legal_key(word, split_pinyin(pinyin.replace("5", "").lower()))
            if key:
                words[word].add(key)
                common.add(word)
    return common


def load_tsv(path: str) -> list[list[str]]:
    if not path or not os.path.exists(path):
        return []
    with open(path, encoding="utf-8") as f:
        return [line.rstrip("\n").split("\t") for line in f if line.strip() and not line.startswith("#")]


def load_stats(path: str) -> tuple[dict[str, tuple[int, int]], int]:
    """一个来源的词次与文档频次，低频长尾不进内存。

    只取 `grams[0]`。`grams[1]`/`grams[2]` 的键是**相邻词拼接串**：`和服` 出现在
    `grams[1]` 里表示「和|服」这个切分边界，与 `grams[0]` 里同名的词条是两回事。
    把三张表同名字串的次数相加，等于把「作词次数」和「跨词边界次数」混成一个数，
    `我也`/`你的`/`走了` 这类纯边界串就会以高词次进入候选——实测知乎 4400 万字上，
    2 字串有 29.9%、3 字串有 71.9% 的次数来自边界。

    边界计数另走 `load_boundary`：只给词表已经收录的词补词次，不给新串开门。
    """
    with open(path, "rb") as f:
        stats = pickle.load(f)
    merged: dict[str, tuple[int, int]] = {}
    for word, packed in stats["grams"][0].items():
        count, df = packed >> 32, packed & 0xFFFFFFFF
        if count >= 2 or len(word) == 1:
            merged[word] = (count, df)
    print(f"[stats] {path} tokens={stats['tokens']/1e6:.0f}M chars={stats['chars']/1e6:.0f}M "
          f"words={len(merged)}", flush=True)
    return merged, stats["tokens"]


def load_boundary(path: str, known: set[str], min_count: int) -> dict[str, tuple[int, int]]:
    """词表已收录、但分词器不整词切出的词，用跨词边界计数补上真实词次。

    分词器切不出的词，`grams[0]` 里永远是 0 或严重低估，词频只能来自词表先验——
    `都会` 在 3 亿字语料里出现 27,313 次、`有了` 16,108 次、`第一时间` 13,089 次，
    却全被记成「没观测到」。`更多` 更典型：`grams[0]` 只有 527 次（jieba 恰好整词切出的
    那些），`grams[1]` 有 90,652 次（切成 `更|多` 的那些），后者才是真实词次。

    `grams[1]`/`grams[2]` 的计数是**真实字符串出现次数**，不是上界：

    - 2 字词切成 `a|b` 才进 `grams[1]`，一次出现记一次；实测 90,698 个 2 字串的
      `grams[1]` 计数没有一个超过首字或次字的单独计数。
    - 3 字词切成 2 段进 `grams[1]`、切成 3 段进 `grams[2]`，两种切法互斥（实测只有 2.4%
      的 3 字串两边都有），所以两者相加就是真实次数。
    - 4-6 字词切成 4 段以上时三张表都看不见，`grams[1]+grams[2]` 只是下界。

    所以词次取 `grams[0] + grams[1] + grams[2]`，三个切法互不重叠。

    只认 `known` 里的词：`grams[1]` 里 1,955 万个 2-6 字串绝大多数是 `自己的`/`也是`/
    `的重要` 这种跨词边界，它们在 CEDICT 和短语表里一个都没有；反过来，被切碎的真词
    `都会`/`尤其是`/`第一时间` 全部在 CEDICT 里。所以「词表内」就是这条通道的放行条件。
    """
    with open(path, "rb") as f:
        stats = pickle.load(f)
    grams = stats["grams"]
    found: dict[str, tuple[int, int]] = {}
    for table in grams[:3]:
        for word, packed in table.items():
            if word not in known:
                continue
            count, df = packed >> 32, packed & 0xFFFFFFFF
            old_count, old_df = found.get(word, (0, 0))
            found[word] = (old_count + count, old_df + df)
    return {w: (c, d) for w, (c, d) in found.items() if c >= min_count}


def dev_tokens(path: str, exclude: str) -> Counter:
    """开发集词频：ctx-v1 按 unit 取偶数半，另一半留给 evaluate.py。各来源等权。"""
    import jieba

    with open(exclude, encoding="utf-8") as f:
        held_out = {line.rstrip("\n").split("\t")[3] for line in f
                    if not line.startswith("#") and line.count("\t") >= 3}
    groups: dict[str, Counter] = defaultdict(Counter)
    with gzip.open(path, "rt", encoding="utf-8") as f:
        for case in map(json.loads, f):
            if zlib.crc32(case["unit"].encode()) % 2 or case["gold"] in held_out:
                continue
            for text in (case["gold"], case.get("context") or ""):
                for run in HANZI_RUN.findall(text):
                    groups[case["source"]].update(jieba.lcut(run, HMM=True))
    tokens: Counter = Counter()
    for group in groups.values():
        total = sum(group.values())
        for word, count in group.items():
            tokens[word] += count / total
    print(f"[dev] groups={ {k: sum(v.values()) for k, v in groups.items()} } types={len(tokens)}", flush=True)
    return tokens


def learn_weights(paths: list[str], tokens: Counter, rounds: int = 200) -> list[float]:
    """EM 求混合权重：让线性插值的 unigram 在开发集上似然最大。"""
    probs: list[dict[str, float]] = []
    for path in paths:
        table, total = load_stats(path)
        probs.append({w: table[w][0] / total for w in tokens if w in table})
    weights = [1.0 / len(paths)] * len(paths)
    mass = sum(tokens.values())
    for _ in range(rounds):
        resp = [0.0] * len(paths)
        for word, count in tokens.items():
            parts = [lam * p.get(word, 0.0) for lam, p in zip(weights, probs)]
            norm = sum(parts)
            if norm > 0:
                for i, part in enumerate(parts):
                    resp[i] += count * part / norm
        total = sum(resp) or mass
        weights = [r / total for r in resp]
    return weights


def load_seeds(paths: list[str]) -> dict[str, int]:
    """社区词库补语料还没沉淀下来的新词。词形、权重都取，读音和词频仍由本项目计算。

    同一词条在两份词库里各有一个权重，取大的那个。权重是词库作者按使用频率标定的
    整数，不是词频：实测 log(权重) 与 log(语料概率) 的斜率是 0.59，只能当排序先验。
    """
    words: dict[str, int] = {}
    for path in paths:
        with open(path, encoding="utf-8") as f:
            for line in f:
                if "\t" not in line or line.startswith("#"):
                    continue
                parts = line.rstrip("\n").split("\t")
                if len(parts) < 3:
                    continue
                word = parts[0]
                if not (2 <= len(word) <= 6 and HANZI.match(word)):
                    continue
                try:
                    weight = int(parts[-1])
                except ValueError:
                    continue
                words[word] = max(words.get(word, 0), weight)
    return words


def seed_prior(weight: int) -> float:
    """社区词库权重 → 先验概率。权重缺省的条目按 1 算，落在语料可观测下限之下。"""
    return math.exp(LOG_A + LOG_B * math.log(max(weight, 1)))


def source_name(path: str) -> str:
    """统计文件名 → 源标签。scan_merged.py 输出 `{tag}.pkl`，tag 就是源名。"""
    return os.path.splitext(os.path.basename(path))[0]


def is_spiky(path: str) -> bool:
    return os.path.basename(path).startswith("fineweb")


class Lexicon:
    """混合语料概率：各来源先归一到词次比例，再按学到的权重线性插值。

    Common Crawl 未经人工筛选，只在它一家出现的词要有更多站点支持才算成词。
    """

    def __init__(self, paths: list[str], weights: list[float], min_count: int, min_df: int,
                 web_df: int = WEB_MIN_DF, web: set[str] = frozenset(),
                 known: set[str] = frozenset()):
        self.p: dict[str, float] = defaultdict(float)
        self.supported: set[str] = set()
        # 各来源观测到的词次总数（未加权），用来给「语料里一次没出现」的词一个显式先验。
        self.tokens = 0
        # 分词器切不出、但词表收录、且确实在语料里出现的词。词次来自三个切法相加，
        # 单列一张表：不能并进 `p`（那是整词概率），也不能当零观测丢掉。
        self.boundary: dict[str, float] = defaultdict(float)
        reference: dict[str, float] = defaultdict(float)
        # FineWeb-2 最后算，它要拿其余来源当参照。
        for path, weight in sorted(zip(paths, weights), key=lambda s: is_spiky(s[0])):
            table, tokens = load_stats(path)
            # 网页抓取未经人工筛选，成词门槛比人工整理过的源严：哪些源算网页由调用方点名，
            # 以前靠文件名是否以 cc 开头猜，换语料清单后静默失效。
            web_source = source_name(path) in web
            spiky = is_spiky(path)
            self.tokens += tokens
            for word, (count, df) in table.items():
                share = count / tokens
                if spiky:
                    bound = max(reference[word] * SPIKE, LONE)
                    if scheme == "raw":
                        pass
                    elif scheme == "soft":
                        # 超出封顶的部分按 excess 线性折扣保留。
                        share = min(share, bound) + excess * max(share - bound, 0.0)
                    elif scheme == "pow":
                        # 超出部分按幂律收缩：bound·(share/bound)^excess。
                        # 极端尖峰（30~1000 倍，模板签名）被压在 bound 的小倍数上；
                        # 5~20 倍的真高频词按比例多留住证据。
                        if share > bound:
                            share = bound * (share / bound) ** excess
                    else:
                        share = min(share, bound)
                else:
                    reference[word] = max(reference[word], share)
                self.p[word] += share * weight
                if count >= min_count and self._support(df, count, web_source, web_df, min_df):
                    self.supported.add(word)
            del table
            # 边界证据只补「g0 里完全没有」的词，有整词词次的不重复计。
            if known:
                for word, (count, df) in load_boundary(path, known, min_count).items():
                    if word not in self.p:
                        self.boundary[word] += count / tokens * weight

    @staticmethod
    def _support(df: int, count: int, web_source: bool, web_df: int, min_df: int) -> bool:
        """够不够格算「语料支持」的成词证据。

        网页源看站点多样性：df 高说明很多站都在用，是真词；df 只有 2、但同一篇里
        反复出现（count/df 大）是刷词或模板，不算。人工整理过的源本来就干净，
        只要求最低的出现次数。
        """
        if not web_source:
            return df >= min_df
        if df >= web_df:
            return True
        return df >= min_df and count / df <= WEB_SPIKE_RATIO

    def unseen(self) -> float:
        """语料里一次都没出现过的词的词次占比。

        `p` 的观测下限是 1/tokens 量级（某个词只出现一两次）。原先 `floor` 取
        「已观测词的最小概率」，于是词表里所有未观测词都被抬到这个值——它取决于
        语料规模和外来源权重，是个会漂的哨兵值，而不是一个可解释的先验。
        这里改用「一次都没出现」，它同样小、但含义固定：这个词在本语料里的期望次数是 0。
        """
        return 0.5 / self.tokens if self.tokens else 1e-10


def standardize(observed: dict[str, Counter], official: dict[str, list[str]]) -> dict[str, Counter]:
    """把 g2pW 的台湾读音收敛到普通话：规范字表没有的读音改成表里的唯一读音。"""
    def syllable(ch: str, s: str) -> str | None:
        s = MAINLAND.get((ch, s), s)
        legal = official.get(ch)
        if not legal or s in legal:
            return s
        return legal[0] if len(legal) == 1 else None

    result: dict[str, Counter] = defaultdict(Counter)
    for word, seen in observed.items():
        for key, count in seen.items():
            keys = [syllable(ch, s) for ch, s in zip(word, key.split("'"))]
            if all(keys):
                result[word]["'".join(keys)] += count
    return dict(result)


def read_keys(word: str, observed: dict[str, Counter], phrases: dict[str, set[str]],
              primary: dict[str, str]) -> list[tuple[str, float]]:
    """词的读音及占比。语料观测与词表合并，都没有时最长匹配拼接。"""
    seen = observed.get(word, Counter())
    total = sum(seen.values())
    if total < MIN_OBSERVED:
        seen, total = Counter(), 0
    # 词表读音保底占一半：观测带模型偏差，词表又漏口语音（还款、都会），两边都留。
    merged = seen + Counter({key: max(total, 1) for key in phrases.get(word, ())})
    if merged:
        total = sum(merged.values())
        kept = [(k, c / total) for k, c in merged.most_common() if c / total >= MIN_SHARE]
        norm = sum(s for _, s in kept)
        if kept:
            return [(k, s / norm) for k, s in kept]
    if len(word) == 1:
        return [(primary[word], 1.0)] if word in primary else []
    parts: list[str] = []
    i = 0
    while i < len(word):
        for j in range(min(len(word), i + 6), i, -1):
            piece = word[i:j]
            found = None
            if j - i == 1:
                found = primary.get(piece)
            elif piece in phrases:
                # 词表里的读音可能不止一个（CC-CEDICT 把 重點 的 chong2 变体也并进来了）。
                # 取「与逐字首选读音一致的位置最多」的那个，别用字母序——字母序会稳定地
                # 把 重点 → chong'dian，把带 重点 的四字串整条读错。
                found = min(phrases[piece],
                            key=lambda k: (-sum(1 for ch, s in zip(piece, k.split("'"))
                                               if primary.get(ch) == s), k))
            elif piece in observed and sum(observed[piece].values()) >= MIN_OBSERVED:
                found = observed[piece].most_common(1)[0][0]
            if found:
                parts.append(found)
                i = j
                break
        else:
            return []
    return [("'".join(parts), 1.0)]


def necessity(entries: dict[str, list[tuple[str, float]]], p: dict[str, float]) -> dict[str, float]:
    """拿掉词本身后解码它的拼音：解回原词就是冗余。

    解码用与引擎同形的 unigram 路径分：Σ ln P(词) − 词数 × WORD_PENALTY。
    """
    best: dict[tuple[str, ...], list[tuple[float, str]]] = defaultdict(list)
    for word, keys in entries.items():
        lp = math.log(max(p.get(word, 0.0), 1e-12))
        for key, share in keys:
            best[tuple(key.split("'"))].append((lp + math.log(max(share, 1e-6)), word))
    for key, items in best.items():
        items.sort(reverse=True)
        del items[2:]

    def decode(syl: tuple[str, ...], banned: str) -> str:
        n = len(syl)
        score: list[float] = [-1e18] * (n + 1)
        back: list[tuple[int, str]] = [(0, "")] * (n + 1)
        score[0] = 0.0
        for i in range(n):
            if score[i] <= -1e18:
                continue
            for j in range(i + 1, min(n, i + 6) + 1):
                for lp, word in best.get(syl[i:j], ()):
                    if word == banned:
                        continue
                    cand = score[i] + lp - WORD_PENALTY
                    if cand > score[j]:
                        score[j] = cand
                        back[j] = (i, word)
                    break
        if score[n] <= -1e18:
            return ""
        out = []
        at = n
        while at:
            at, word = back[at][0], back[at][1]
            out.append(word)
        return "".join(reversed(out))

    result: dict[str, float] = {}
    for word, keys in entries.items():
        if len(word) == 1:
            result[word] = 1.0
            continue
        syl = tuple(keys[0][0].split("'"))
        result[word] = 0.0 if decode(syl, word) == word else 1.0
    return result


def pack_pyd(entries: list[tuple[str, str, int]], path: str) -> None:
    """PYD2：记录 14 字节，相邻同键共用字符串，签名表只存下标（与 crates/dict 同构）。"""
    data = bytearray()
    recs = bytearray()
    last_key, key_off = None, 0
    for word, key, freq in entries:
        wb, kb = word.encode(), key.encode()
        word_off = len(data)
        data += wb
        if key != last_key:
            key_off = len(data)
            data += kb
            last_key = key
        recs += struct.pack("<IIIBB", word_off, key_off, min(freq, 0xFFFFFFFF), len(wb), len(kb))
    order = sorted(range(len(entries)),
                   key=lambda i: ("".join(s[0] for s in entries[i][1].split("'")), i))
    with open(path, "wb") as f:
        f.write(MAGIC + struct.pack("<II", len(entries), len(data)))
        f.write(recs)
        f.write(data)
        f.write(struct.pack(f"<{len(order)}I", *order))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--stats", nargs="+", required=True, help="各来源统计，文件名去掉 .pkl 就是源标签")
    parser.add_argument("--min-df-web", type=int, default=WEB_MIN_DF,
                        help="网页源的文档频次门槛，按站点多样性判成词")
    parser.add_argument("--web", nargs="*", default=[],
                        help="哪些源算网页抓取（用 --stats 里的标签），空则所有源同一门槛")
    parser.add_argument("--dev", required=True, help="开发集 sampled.jsonl.gz，用来学混合权重")
    parser.add_argument("--exclude", required=True, help="eval-shared-v1.tsv，从开发集里剔除")
    parser.add_argument("--readings", required=True, help="annotate.py 的输出")
    parser.add_argument("--cache", required=True, help="8105.txt pinyin-data.txt phrase-pinyin.txt cedict.gz")
    parser.add_argument("--colloquial", default="wordlists/colloquial.tsv")
    parser.add_argument("--blocked", default="wordlists/blocked.txt")
    parser.add_argument("--seeds", nargs="*", default=[],
                        help="社区词库：第一个是万象，其余是白霜；权重用作零证据词的先验")
    parser.add_argument("--weights", default="",
                        help="显式源权重，如 ultra=0.4,zhihu=0.25；空则用开发集 EM 权重。"
                             "显式配额与 EM 的差只作漂移告警，不影响构建")
    parser.add_argument("--seed-agreed", type=float, default=SEED_AGREED,
                        help="两家词库共有的零观测词的入档折扣")
    parser.add_argument("--seed-single", type=float, default=SEED_SINGLE,
                        help="只有一家词库收录的零观测词的入档折扣")
    parser.add_argument("--seed-lexicon", type=float, default=SEED_LEXICON,
                        help="只在 CEDICT/phrase-pinyin 里的零观测词的入档折扣")
    parser.add_argument("--sizes", default="200000,400000,600000,800000", help="多字词条档位")
    parser.add_argument("--min-count", type=int, default=3)
    parser.add_argument("--min-df", type=int, default=2)
    parser.add_argument("--need", default="", help="导出待注音词表后退出")
    parser.add_argument("--redundant", type=float, default=REDUNDANT, help="解码得出的词的效用折扣")
    parser.add_argument("--charset-gate", type=int, default=1,
                        help="多字词只收 8105 规范字表内的字（0 关闭，用于对照）")
    parser.add_argument("--spike-scheme", default="cap",
                        choices=("cap", "raw", "soft", "pow"),
                        help="FineWeb-2 尖峰处理: cap=现行硬封顶; raw=不封顶; soft/pow=超出部分线性/幂律折扣")
    parser.add_argument("--excess", type=float, default=0.3,
                        help="soft 的线性保留率 / pow 的指数")
    parser.add_argument("--colloquial-freq", default="",
                        help="口语词频下限表（词\\t每十亿次计数），词频低于下限的抬到下限")
    parser.add_argument("--lex-floor", type=int, default=0,
                        help="词表验证词的词频下限(每十亿次计数),只抬 need=1 的词;"
                             "人工校验词的保守先验(100~300)")
    parser.add_argument("--trusted-redundant", type=float, default=0.0,
                        help="词表验证词的冗余折扣;>0 时替代 --redundant 用于可信词"
                             "(0.05 的池内冗余判定对在发货词典里拼不出的词过于激进)")
    parser.add_argument("--out", default="output")
    args = parser.parse_args()
    os.makedirs(args.out, exist_ok=True)

    cache = args.cache
    official = load_8105(f"{cache}/8105.txt")
    pinyin_data = load_pinyin_data(f"{cache}/pinyin-data.txt")
    phrases = load_phrases(f"{cache}/phrase-pinyin.txt")
    # 社区词库按来源分家：入档门槛看「两家是否都收」，排序看权重。
    # 一家可能拆成多个文件（白霜是 base+ext），所以按文件名归组，不看参数顺序。
    families: dict[str, set[str]] = {}
    seed_weight: dict[str, int] = {}
    for path in args.seeds:
        name = "wanxiang" if "wanxiang" in os.path.basename(path).lower() else "frost"
        table = load_seeds([path])
        families.setdefault(name, set()).update(table)
        for word, weight in table.items():
            seed_weight[word] = max(seed_weight.get(word, 0), weight)
    agreed = set.intersection(*families.values()) if len(families) > 1 else set()
    cedict_common = load_cedict(f"{cache}/cedict.gz", phrases)
    common = set(phrases) | set(cedict_common) | set(seed_weight)
    print(f"[load] official={len(official)} pinyin_data={len(pinyin_data)} phrases={len(phrases)} "
          f"common={len(common)} seeds={len(seed_weight)} agreed={len(agreed)} "
          f"families={ {k: len(v) for k, v in families.items()} }", flush=True)

    with open(args.readings, "rb") as f:
        observed_all = pickle.load(f)
    # 不足 MIN_OBSERVED 的观测 read_keys 不会用，先丢掉：几百万个 Counter 占内存最多。
    observed = standardize({w: c for w, c in observed_all["grams"].items()
                            if sum(c.values()) >= MIN_OBSERVED}, official)
    char_seen = standardize(observed_all["chars"], official)
    del observed_all

    em_weights = learn_weights(args.stats, dev_tokens(args.dev, args.exclude))
    names = [os.path.splitext(os.path.basename(p))[0] for p in args.stats]
    if args.weights:
        fixed: dict[str, float] = {}
        for item in filter(None, args.weights.split(",")):
            name, _, value = item.partition("=")
            fixed[name.strip()] = float(value)
        missing = [n for n in names if n not in fixed]
        if missing:
            raise SystemExit(f"--weights 缺少来源：{missing}（统计里有 {names}）")
        weights = [fixed[n] for n in names]
        total = sum(weights) or 1.0
        weights = [w / total for w in weights]
        print("[mix] em=", {n: round(w, 4) for n, w in zip(names, em_weights)},
              "fixed=", {n: round(w, 4) for n, w in zip(names, weights)},
              "drift=", {n: round(w - e, 4) for n, w, e in zip(names, weights, em_weights)},
              flush=True)
    else:
        weights = em_weights
        print("[mix] em=", {n: round(w, 4) for n, w in zip(names, weights)}, flush=True)
    # 边界计数只救「有独立成词证据」的词：CC-CEDICT 收录，或两家社区词库都收。
    # 只有一家词库收的搭配串（也是/我们的）不走这条通道，避免用跨词边界把
    # 它们抬成高频词；它们仍可作为候选，只按社区词库先验排在后面。
    strong = set(cedict_common) | agreed
    lex = Lexicon(args.stats, weights, args.min_count, args.min_df,
                  web_df=args.min_df_web, web=set(args.web), known=strong)
    p = lex.p

    if args.need:
        # 实际读音已经一边倒的字（的、在、是）不算多音，别把 GPU 花在它们身上。
        def ambiguous(ch: str, opts: list[str]) -> bool:
            seen = char_seen.get(ch)
            total = sum(seen.values()) if seen else 0
            return len(opts) > 1 and (total < 50 or max(seen.values()) / total < AMBIGUOUS)

        poly = {ch for ch, opts in {**pinyin_data, **official}.items() if ambiguous(ch, opts)}
        words = [w for w in lex.supported if 2 <= len(w) <= 6 and HANZI.match(w)
                 and w not in phrases and any(ch in poly for ch in w)]
        words.sort(key=lambda w: -p[w])
        with open(args.need, "w", encoding="utf-8") as f:
            f.write("\n".join(words[:NEED_LIMIT]))
        print(f"[need] {min(len(words), NEED_LIMIT)}/{len(words)} {words[:12]}", flush=True)
        return 0

    # 单字：规范字表全收；读音占比取语料观测，未观测的规范读音保留下限。
    primary: dict[str, str] = {}
    char_keys: dict[str, list[tuple[str, float]]] = {}
    for ch in set(official) | set(pinyin_data):
        # 规范字表按字母排序，常用读音的先后看 pinyin-data。
        usual = pinyin_data.get(ch, [])
        options = sorted(official.get(ch) or usual,
                         key=lambda s: usual.index(s) if s in usual else len(usual))
        seen = char_seen.get(ch, Counter())
        total = sum(seen.values())
        shares = {s: (seen.get(s, 0) / total if total else 0.0) for s in options}
        for s, c in seen.items():
            if total and c / total >= MIN_SHARE and s not in shares:
                shares[s] = c / total
        if not total:
            shares = {s: 1.0 / (i + 1) ** 2 for i, s in enumerate(options)}
        ordered = sorted(shares, key=lambda s: -shares[s])
        primary[ch] = ordered[0]
        norm = sum(max(v, CHAR_FLOOR) for v in shares.values())
        char_keys[ch] = [(s, max(shares[s], CHAR_FLOOR) / norm) for s in ordered]

    # 多字候选：语料支持的词 + 词表收录的词。
    candidates: dict[str, list[tuple[str, float]]] = {}
    floor = lex.unseen()
    pool = {w for w in lex.supported if 2 <= len(w) <= MAX_LEN} | {w for w in common if len(w) <= 6}
    gated = 0
    unseen_words: set[str] = set()
    for word in pool:
        if not HANZI.match(word) or not all(ch in primary for ch in word):
            continue
        # 单字只发 8105 内的字，多字词却可以是 保険/対応/経験 这种日文汉字——同一个字符集口径下
        # 这些字连单字词条都没有，整词留着只会去抢同键排序。
        if args.charset_gate and not all(ch in official for ch in word):
            gated += 1
            continue
        keys = read_keys(word, observed, phrases, primary)
        if keys:
            candidates[word] = keys
            if word not in p and word not in lex.boundary:
                unseen_words.add(word)
    # 词表里有、语料里一次没出现的词：先验来自社区词库标定的权重，且单独记账。
    # 不能把它们混进 p 当作观测——那正是 freq==300 占 48% 的来源。
    # 边界表只给分词器切不出的已知词补词次；chargrams 是字符级精确计数，
    # 含更长词内部的子串，不能直接当词次，留给成词性判据用。
    for word in common:
        if word not in p:
            if word in lex.boundary:
                p[word] = lex.boundary[word]
            else:
                p[word] = seed_prior(seed_weight[word]) if word in seed_weight else floor
                unseen_words.add(word)
    # 网页语料里垃圾站的刷词清不干净：词表收录的词频封顶（别压过 自卫），别的直接不收。
    with open(args.blocked, encoding="utf-8") as f:
        spam = re.compile("|".join(w for line in f if not line.startswith("#") for w in line.split()))
    blocked = [w for w in candidates if spam.search(w)]
    for word in blocked:
        if word in common:
            p[word] = min(p[word], SPAM_CAP)
        else:
            del candidates[word]
    print(f"[select] candidates={len(candidates)} blocked={len(blocked)} charset_gated={gated} "
          f"unseen={len(unseen_words)}", flush=True)

    singles = {ch: keys for ch, keys in char_keys.items() if ch in official}
    need = necessity({**singles, **candidates}, p)
    # 入档分两类，先语料后词表：
    #   有观测 —— 候选由语料自己产生（lex.supported），按观测概率排；
    #   零观测 —— 只在词表里出现。优先级由外部证据给：
    #     两家社区词库共有：有独立成词证据，折算后按先验排；
    #     单家词库：混着大量碎片（忘了/让您/给你介绍），大幅折扣；
    #     只在 CEDICT/phrase-pinyin：词典编纂认可，但完全没有使用证据，给最低档。
    # 这样语料里的稳健词不会被 23 万个零证据条目挤出档位。
    def evidence(word: str) -> float:
        if word not in unseen_words:
            return 1.0
        if word in agreed:
            return args.seed_agreed
        if word in seed_weight:
            return args.seed_single
        return args.seed_lexicon
    utility = {w: p[w] * (need[w] or args.redundant)
               * evidence(w)
               for w in candidates}
    ranked = sorted(candidates, key=lambda w: (-utility[w], w))
    redundant = sum(1 for w in candidates if not need[w])
    print(f"[select] redundant={redundant} ({redundant/len(candidates):.1%})", flush=True)

    colloquial = load_tsv(args.colloquial)
    report = {}
    for size in (int(x) for x in args.sizes.split(",")):
        chosen = set(ranked[:size])
        rows: dict[tuple[str, str], int] = {}
        for ch, keys in singles.items():
            base = max(p.get(ch, 0.0), 1e-9)
            for key, share in keys:
                rows[(ch, key)] = max(1, round(base * share * SCALE))
        for word in chosen:
            for key, share in candidates.get(word, []):
                rows[(word, key)] = max(1, round(p[word] * share * SCALE))
        for word, key in ((r[0], r[1]) for r in colloquial):
            best = max((f for (w, _), f in rows.items() if w == word), default=0)
            if best:
                rows[(word, key)] = best
        entries = sorted(((w, k, f) for (w, k), f in rows.items()), key=lambda e: (e[1], -e[2], e[0]))
        tag = f"{size // 1000}k"
        with open(f"{args.out}/main-{tag}.tsv", "w", encoding="utf-8") as f:
            for word, key, freq in entries:
                f.write(f"{word}\t{freq}\t{key}\n")
        pack_pyd(entries, f"{args.out}/main-{tag}.pyd")
        # 未观测词单独落盘：它们的 freq 是先验不是观测，审查和后续分层都要用。
        with open(f"{args.out}/unseen-{tag}.tsv", "w", encoding="utf-8") as f:
            for word in sorted(w for w in chosen if w in unseen_words):
                f.write(f"{word}\n")
        mib = os.path.getsize(f"{args.out}/main-{tag}.pyd") / 2**20
        report[tag] = {"entries": len(entries), "mib": round(mib, 2),
                       "words": len({w for w, _, _ in entries})}
        print(f"[pack] {tag} entries={len(entries)} {mib:.2f} MiB", flush=True)
    with open(f"{args.out}/build_report.json", "w", encoding="utf-8") as f:
        json.dump({"tiers": report, "candidates": len(candidates), "redundant": redundant,
                   "mix": dict(zip(map(os.path.basename, args.stats), weights)),
                   "em": dict(zip(map(os.path.basename, args.stats), em_weights))}, f,
                  ensure_ascii=False, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
