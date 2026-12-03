#!/usr/bin/env python3
"""把多个语料源裁成一个共用语料：一次产出，词典与重排训练各取所需。

输出每条记录带来源标签 `s`，下游据此做两件事：

- 词典：`scan_merged.py --corpus merged` 按 `s` 标签分别出统计，`build.py` 的 EM 权重照常学；
- 模型：按 `s` 标签调节各语域在训练集里的配比。

注意：`scan.py` 没有 `--source merged`，那是本文件早期的设想，实际做这件事的是
`scan_merged.py`——它只读一遍本地分片，按标签分流到各自的 pkl。

配额是显式表，不用 EM 决定——EM 只在 build.py 里当报警器：某个源退化成模板时
权重会掉，和配额对不上就说明该源坏了。

清洗规则与 filter_corpus.py 同源（编码、模板、关键词堆砌、重复），另加 blocked.txt。
所有源都过同一套规则，下游不再各自维护一份。

用法：python3 merge.py --out ../corpus/merged --chars 400000000
"""

from __future__ import annotations

import argparse
import collections
import csv
import gzip
import hashlib
import io
import json
import os
import re
import sys
import time
import urllib.request
import zlib

HAN = re.compile(r"[一-鿿]")
BAD = re.compile("[\ufffd\ue000-\uf8ff]")
CLAUSE = re.compile(r"[，。！？；,.!?;]")
HAN_RUN = re.compile(r"[一-鿿]+")
# 行业语料常把中文标点写成 ASCII；只在两个汉字之间替换，保住 1.5/3.14 这类数字。
CN_PUNCT = {",": "，", ".": "。", "!": "！", "?": "？", ";": "；", ":": "："}
# 赌博与灰产招揽：这些不是语言样本，是广告模板。
SPAM = re.compile("|".join(re.escape(w) for w in (
    "彩票", "投注", "赌场", "棋牌", "博彩", "滚球", "万博", "狗万", "开元", "日博",
    "娱乐城", "外围", "时时彩", "快三", "走势图", "注册官网", "提款", "注册送",
    "体育在线", "比分直播", "私服", "代孕", "发票")))
# 网页模板行：行业语料里常带导航/推荐位，短行命中即丢，长文中的「来源：」保留。
TEMPLATE = re.compile("上一篇|下一篇|当前位置|原标题|发布时间|责任编辑|点击量|浏览量|"
                       "相关阅读|版权所有|点击加载更多|加载中|推荐新闻")
# Steam 评论里的刷屏形态：ASCII 艺术、BBCode、纯数字/符号、英文整句。
ASCII_ART = re.compile("[\u2580-\u259f\u2800-\u28ff]{3,}")
BBCODE = re.compile(r"\[/?(?:quote|url|b|i|u|h1|list|\*)[^\]]*\]", re.I)
URL = re.compile(r"https?://\S+|www\.\S+")
LATIN_RUN = re.compile(r"[A-Za-z]{12,}")
# 中文语料里混进来的整段英文（Steam 常见），按汉字占比挡掉。

MAX_LEN = 2000
# 正文下限按汉字算：B站评论均长 24 字，Steam 105 字，按字符数切会把短社媒评论全丢掉。
MIN_HAN = 8


def clean(text: str) -> str | None:
    """硬规则清洗。负能量语域不惩罚——脏话不是垃圾。
    """
    t = text.strip()
    if len(t) > MAX_LEN:
        return None
    if BAD.search(t) or SPAM.search(t):
        return None
    t = ASCII_ART.sub(" ", t)
    t = BBCODE.sub(" ", t)
    t = URL.sub("", t)
    t = re.sub(r"(?<=[\u4e00-\u9fff])[,\.!\?;:](?=[\u4e00-\u9fff])",
               lambda m: CN_PUNCT[m.group()], t)
    han = len(HAN.findall(t))
    # 短句（Steam/B站）允许更低绝对量，但汉字占比必须过半，否则是英文或符号。
    if han < 8 or han < len(t) * 0.5:
        return None
    if TEMPLATE.search(t) and han < 40:
        return None
    # 关键词堆砌：成段却没有标点。
    if han > 24 and not CLAUSE.search(t):
        return None
    # 模板化：短周期反复（好玩好玩好玩 / 哈哈哈哈），或 10 字窗口重复 4 次以上。
    for period in range(1, min(9, len(t) // 3) + 1):
        unit = t[:period]
        if len(t) % period == 0 and unit * (len(t) // period) == t:
            return None
    # 非整除的近似重复：某个 2-4 字单元占了全文一半以上。
    for period in range(1, 5):
        unit = t[:period]
        if unit and len(t) >= 12 and t.count(unit) * period > len(t) * 0.6:
            return None
    windows = collections.Counter(t[i:i + 10] for i in range(0, max(1, len(t) - 10), 5))
    if windows and windows.most_common(1)[0][1] >= 4:
        return None
    t = re.sub(r"\s+", " ", t).strip()
    return t if len(HAN.findall(t)) >= MIN_HAN else None


def sketch(text: str) -> bytes:
    return hashlib.blake2b(text.encode("utf-8"), digest_size=8).digest()


def fetch(url: str, timeout: int = 900):
    req = urllib.request.Request(url, headers={"User-Agent": "lueying-dict"})
    for wait in (30, 60, 120, 300):
        try:
            return urllib.request.urlopen(req, timeout=timeout)
        except OSError as exc:
            print(f"[retry] {url}: {exc}", flush=True)
            time.sleep(wait)
    return urllib.request.urlopen(req, timeout=timeout)


# --- 源 -------------------------------------------------------------------

def ultra():
    from datasets import load_dataset

    for row in load_dataset("openbmb/Ultra-FineWeb", split="zh", streaming=True):
        yield row.get("content") or row.get("text") or ""


def zhihu(shards: int = 93):
    """知乎答案：长文社媒，负能量与口语都还留着。正文是 Markdown，先剥标记。"""
    import zstandard
    from huggingface_hub import hf_hub_download

    image = re.compile(r"!\[[^\]]*\]\([^)]*\)")
    link = re.compile(r"\[([^\]]*)\]\([^)]*\)")
    marks = re.compile(r"[#*>`_~|]+")
    tag = re.compile(r"<[^>]{1,60}>")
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
            text = image.sub("", text)
            text = link.sub(r"\1", text)
            text = tag.sub("", text)
            yield marks.sub("\n", text)


def steam(shards: int = 665):
    """Steam 简中评论：公开语料里辱骂与涉性密度最高的地方。"""
    import pyarrow.parquet as pq
    from huggingface_hub import hf_hub_download

    for i in range(shards):
        path = hf_hub_download(repo_id="adde023/steam-reviews",
                               filename=f"part.{i}.parquet", repo_type="dataset")
        table = pq.read_table(path, columns=["language", "review"])
        rows = table.to_pydict()
        for lang, body in zip(rows["language"], rows["review"]):
            if lang == "schinese" and body:
                yield body


def lccc():
    """LCCC 对话：真实口语与短句。远端会断，读到多少算多少。"""
    url = "https://huggingface.co/datasets/silver/lccc/resolve/main/lccc_base_train.jsonl.gz"
    try:
        with fetch(url) as resp:
            for raw in io.TextIOWrapper(gzip.GzipFile(fileobj=resp), encoding="utf-8"):
                row = json.loads(raw)
                dialog = row if isinstance(row, list) else row["dialog"]
                yield "，".join(s.replace(" ", "") for s in dialog)
    except (EOFError, OSError) as exc:
        print(f"[warn] lccc stopped: {exc}", flush=True)


# 配额：人定的，EM 不参与。改这里就是改配比，依据见 docs/CORPUS_SOURCES.md。
#
# 每一项都由实测密度定价（每百万字，8M 汉字样本，远端直接读 HF 原始文件）：
#   ultra  安全性 25.7（知乎 8.4 / Steam 0.1 / B站 0.9）——书面派生词只有它够
#   steam  傻逼 239.5、恶心 432.1——辱骂语域的主力；B站 傻逼 是 0
#   mnbvc  强奸 18.4——五个源里唯一有实质数值的真实冲突场景
#   bili   妈的 68.0、均长 26 字——只贡献句式，不贡献脏词
#   zhihu  2026-10 的新词覆盖，补掉了 Common Crawl 的独有性
#
# lccc 退出：它的角色由 B站 + 里屋承担，且 LCCC 官方清洗已删掉脏字。
# cc 退出：每百万字只产 264 个 CEDICT 真词，Ultra 是 1116，同样预算给 Ultra 产出 4 倍。
QUOTA = {
    "ultra": 0.40,
    "zhihu": 0.25,
    "steam": 0.20,
    "mnbvc": 0.10,
    "bili": 0.05,
}
# 可分发性：词典随软件分发，只能收可再分发的源；模型权重不分发语料，五个源都行。
# Steam 无 license 字段、B站 AGPL-3.0，这两个不进词典产物。
REDISTRIBUTABLE = {"ultra", "zhihu", "mnbvc"}


MNBVC_LIWU = "forum/20230253/liwu.20230253.1.论坛/liwu_253874_com.jsonl.gz"


def mnbvc():
    """MNBVC 里屋论坛：公开语料里唯一还留着真实人际冲突的体裁。

    里屋的 强奸 密度 18.4/百万字，五个源里唯一有实质数值。单文件 260MB，
    用 huggingface_hub 下载（断点续传、重试），再流式读 gzip；整文件读进
    内存会在网络抖动时丢成 IncompleteRead。
    """
    from huggingface_hub import hf_hub_download

    path = hf_hub_download(repo_id="liwu/MNBVC", filename=MNBVC_LIWU, repo_type="dataset")
    with gzip.open(path, "rt", encoding="utf-8", errors="replace") as f:
        for line in f:
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            topic = row.get("主题") or ""
            if topic:
                yield topic
            for reply in row.get("回复") or []:
                if isinstance(reply, str):
                    text = reply
                elif isinstance(reply, dict):
                    text = reply.get("回复") or reply.get("text") or ""
                else:
                    continue
                if text:
                    yield text
    print("[mnbvc] liwu done", flush=True)


def bili():
    """B站 2023 评论：短句、口语碎句。只贡献句式，不贡献脏词。"""
    from huggingface_hub import hf_hub_download

    path = hf_hub_download(repo_id="Midsummra/bilibilicomment",
                           filename="bilibili.csv", repo_type="dataset")
    with open(path, encoding="utf-8", errors="replace") as f:
        for row in csv.DictReader(f):
            text = row.get("message") or ""
            if text:
                yield text


def fetch_range(url: str, nbytes: int, timeout: int = 300) -> str:
    """只取 gzip 文件的开头一段，解出足够多的正文。

    IndustryCorpus 的单文件常有 10GB 以上，整文件下载不现实；HF 的 resolve URL
    支持 Range，gzip 流从头解压到截断处即可拿到前若干 MB 文本。
    """
    req = urllib.request.Request(url, headers={
        "User-Agent": "lueying-dict",
        "Range": f"bytes=0-{nbytes - 1}",
    })
    raw = b""
    for wait in (30, 60, 120, 300):
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read()
            break
        except OSError as exc:
            print(f"[retry] {url}: {exc}", flush=True)
            time.sleep(wait)
    if not raw:
        raise OSError(f"range read failed: {url}")
    decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
    try:
        body = decomp.decompress(raw)
    except zlib.error:
        # 截断的 gzip 尾部会报错；已经解出的前缀仍然可用。
        body = b""
    return body.decode("utf-8", "replace")


# BAAI/IndustryCorpus（apache-2.0）的中文行业分层。取每类第一个分片的前 8MB gzip，
# 约 20M 汉字；对一个 10-30M 字的领域配额足够，且不必下载 10GB 整文件。
INDUSTRY = {
    "med": ("med", 980),
    "sport": ("sport", 1018),
    "news": ("new", 1268),
    "tech": ("tech", 1070),
    "film": ("film", 1135),
}


def industry(category: str, rank: int, max_bytes: int = 8 << 20):
    path = f"IndustryCorpus/zh/{category}/rank_{rank}.jsonl.gz"
    url = f"https://huggingface.co/datasets/BAAI/IndustryCorpus/resolve/main/{path}"
    body = fetch_range(url, max_bytes)
    for line in body.splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        text = row.get("text") or ""
        if text:
            yield text


def industry_series(category: str, ranks: list[int], max_bytes: int = 8 << 20):
    """同一行业的连续分片；单分片约 4M 汉字，扩量时按需加 rank。"""
    for rank in ranks:
        yield from industry(category, rank, max_bytes)


def huatuo():
    """华佗 26M 精选版：医疗问答，apache-2.0。"""
    from datasets import load_dataset

    for row in load_dataset("FreedomIntelligence/Huatuo26M-Lite", split="train", streaming=True):
        text = "\n".join(x for x in (row.get("question"), row.get("answer")) if x)
        if text:
            yield text


def food():
    """下厨房食谱语料：菜名、描述、配料、步骤，MIT（数据集卡标注）。"""
    from datasets import load_dataset

    for row in load_dataset("xzm1999/XiaChuFang_Recipe_Corpus", split="train", streaming=True):
        parts = [row.get("name") or "", row.get("description") or ""]
        parts += [str(x) for x in (row.get("recipeIngredient") or [])]
        parts += [str(x) for x in (row.get("recipeInstructions") or [])]
        text = "\n".join(x for x in parts if x)
        if text:
            yield text


def local_tagged(paths: list[str]):
    """本地已经带 `s` 标签的分片（B站等，无法直连下载的源）。"""
    for path in paths:
        opener = gzip.open if path.endswith(".gz") else open
        with opener(path, "rt", encoding="utf-8") as f:
            for line in f:
                try:
                    yield json.loads(line)["t"]
                except (json.JSONDecodeError, KeyError):
                    continue


# 函数定义完之后再建表：mnbvc 在下面才定义。
SOURCES = {"ultra": ultra, "zhihu": zhihu, "steam": steam, "mnbvc": mnbvc, "bili": bili,
           "huatuo": huatuo, "food": food}
SOURCES.update({name: (lambda c=cat, r=rank: industry(c, r))
                for name, (cat, rank) in INDUSTRY.items()})
# 扩量试点：单分片约 4M 汉字，5 片约 20M。
INDUSTRY_SERIES = {"med5": ("med", [980, 981, 982, 983, 984])}
SOURCES.update({name: (lambda c=cat, rs=ranks: industry_series(c, rs))
                for name, (cat, ranks) in INDUSTRY_SERIES.items()})


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", required=True, help="输出目录")
    parser.add_argument("--chars", type=int, default=400_000_000, help="总字数")
    parser.add_argument("--quota", default="", help="覆盖配额，如 ultra=0.4,steam=0.2")
    parser.add_argument("--bili", nargs="*", default=[], help="B站分片（本地，含 s 标签）")
    parser.add_argument("--shard-mb", type=int, default=256)
    parser.add_argument("--only", nargs="*", default=[], help="只跑这些源")
    args = parser.parse_args()

    quota = dict(QUOTA)
    for item in filter(None, args.quota.split(",")):
        name, _, value = item.partition("=")
        quota[name.strip()] = float(value)
    total_q = sum(quota.values())
    budget = {name: int(args.chars * share / total_q) for name, share in quota.items()}
    if args.bili:
        SOURCES["bili"] = lambda: local_tagged(args.bili)
    if args.only:
        missing = [name for name in args.only if name not in quota]
        if missing:
            raise SystemExit(f"--only 里的来源没有配额：{missing}；先用 --quota {missing[0]}=1.0")
        # 单源/少源试跑时按所选来源重新归一，否则 --quota med=1.0 只拿到一半预算。
        selected = sum(quota[name] for name in args.only) or 1.0
        budget = {name: int(args.chars * quota[name] / selected) for name in args.only}

    os.makedirs(args.out, exist_ok=True)
    seen: set[bytes] = set()
    stats = collections.Counter()
    shard = 0
    written = 0
    path = os.path.join(args.out, f"part-{shard:03d}.jsonl.gz")
    out = gzip.open(path, "wt", encoding="utf-8")
    started = time.time()

    for name, chars_budget in budget.items():
        kept = chars = dropped = 0
        print(f"[source] {name} budget={chars_budget/1e6:.0f}M", flush=True)
        try:
            stream = SOURCES[name]()
        except KeyError:
            print(f"[warn] 未知来源 {name}", flush=True)
            continue
        try:
            for text in stream:
                if chars >= chars_budget:
                    break
                body = clean(text)
                if body is None:
                    dropped += 1
                    continue
                key = sketch(body[:120])
                if key in seen:
                    dropped += 1
                    continue
                seen.add(key)
                out.write(json.dumps({"t": body, "s": name}, ensure_ascii=False) + "\n")
                kept += 1
                chars += len(body)
                written += len(body.encode())
                if written >= args.shard_mb << 20:
                    out.close()
                    shard += 1
                    written = 0
                    path = os.path.join(args.out, f"part-{shard:03d}.jsonl.gz")
                    out = gzip.open(path, "wt", encoding="utf-8")
                if kept % 20000 == 0:
                    print(f"  {name} kept={kept} {chars/1e6:.0f}M {time.time()-started:.0f}s",
                          flush=True)
        except Exception as exc:  # noqa: BLE001 - 单个源断了不该毁掉整份语料
            print(f"[warn] {name} stopped: {exc}", flush=True)
        stats[name] = (kept, chars)
        print(f"[done] {name} kept={kept} chars={chars/1e6:.1f}M dropped={dropped}", flush=True)

    out.close()
    total_chars = sum(c for _, c in stats.values())
    report = {"quota": quota, "budget": budget,
              "kept": {k: v[0] for k, v in stats.items()},
              "chars": {k: v[1] for k, v in stats.items()},
              "total_chars": total_chars, "shards": shard + 1,
              "secs": round(time.time() - started)}
    with open(os.path.join(args.out, "manifest.json"), "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=1)
    print(json.dumps(report, ensure_ascii=False), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
