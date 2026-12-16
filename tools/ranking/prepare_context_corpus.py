#!/usr/bin/env python3
"""PI-05B — 连续带标点中文 / 真实对话语料工厂（按文档与近重复簇严格分片隔离）。

产出 6 份 `jsonl.gz`（`document_id, conversation_id, source, license, domain, text,
char_len, split`）到 `~/.cache/lueying-train/context_corpus_v1/`，外加 `manifest.json`。

为什么这样做：

- **只要是真实连续文本**。写作域取真实长文/新闻（知乎答案、BAAI/IndustryCorpus），对话域取真实多轮对话（LCCC）、论坛主题＋回复串（MNBVC 树洞）、
  医疗问答（Huatuo）。多轮对话按真实轮次顺序串成一行、轮间用 `\\n` 保留边界；
  短句辅助只从**没被对话池用掉**的真实话轮里取，句子原样保留，绝不拼接伪造上文。
- **分片隔离先于导出**。先对整篇文档/整段对话算精确哈希 + 16 字 shingle 的
  bottom-k MinHash 指纹，用连通分量聚成近重复簇，然后把**簇**（不是文档）按
  伪随机序派给某个 split。因此同一文档及其近重复簇只会落在一个 split。
- **盲测黑盒排除**。`dicts/eval-v2-test.tsv` / `eval-v3-test.tsv` 只读进内存做
  16-gram 排除索引，绝不打印、绝不统计其内容；dev 与旧 304 例编辑验收集同理。
- **清洗规则与 `lueying/dict/scripts/merge.py` 同源**（编码、模板、关键词堆砌、
  周期重复），但**不丢中文标点**：`，。！？；：` 与段落换行全部保留，只把两个汉字
  之间的 ASCII 标点改成中文标点。

用法：

    python3 tools/ranking/prepare_context_corpus.py --stage all
    python3 tools/ranking/prepare_context_corpus.py --stage verify

依赖：`huggingface_hub`、`zstandard`、`numpy`（numpy 只用于近重复配对的分桶排序）。
所有源都走 HF 原始文件或 HTTP Range 前缀，不整盘下载（知乎 93 片共 18GB，只取前几 MB）。
"""

from __future__ import annotations

import argparse
import collections
import gzip
import hashlib
import io
import json
import os
import random
import re
import sys
import time
import urllib.parse
import urllib.request
import zlib
from pathlib import Path

# --- 路径 -------------------------------------------------------------------

SCRIPT = Path(__file__).resolve()
REPO = SCRIPT.parents[2]                       # lueying/
CACHE = Path.home() / ".cache" / "lueying-train"
DEFAULT_OUT = CACHE / "context_corpus_v1"
DEFAULT_REPORT = Path("/tmp/lueying-pi05b-out")

SEED = 20251214

# --- 目标规模（字符；char_len = len(text)，含标点与换行）----------------------

TARGETS: dict[str, dict[str, int]] = {
    "lm_train": {"writing": 16_000_000, "dialog": 10_000_000, "short": 6_000_000},
    "lm_val": {"writing": 900_000, "dialog": 850_000},
    "natural_oof": {"writing": 6_000_000, "dialog": 6_000_000},
    "natural_replay": {"writing": 1_000_000, "dialog": 1_000_000},
    "edit_train": {"writing": 3_500_000, "dialog": 1_500_000},
    "edit_val": {"writing": 1_400_000, "dialog": 600_000},
}
SPLITS = list(TARGETS)

# 采集池 = 目标 × 系数。分片按簇派发，簇会浪费一部分（落在别的 split 的簇不能挪用），
# 所以池子要留余量；`short` 只允许进 lm_train，浪费更多，系数更大。
POOL_FACTOR = {"writing": 1.30, "dialog": 1.30, "short": 1.60}

DOMAIN_MIN_HAN = {"writing": 40, "dialog": 12, "short": 8}
DOMAIN_MIN_LEN = {"writing": 100, "dialog": 40, "short": 8}
DOMAIN_MAX_LEN = {"writing": 4000, "dialog": 2500, "short": 64}
# 需要「充足左右文」的 split 只收够长的文档；lm_train 收全部（含真实短对话）。
SPLIT_MIN_LEN = {"lm_train": 0, "lm_val": 96, "natural_oof": 96,
                 "natural_replay": 128, "edit_train": 128, "edit_val": 128}

# 每个源在各自域池子里的份额（人定，理由写入 manifest）。
SOURCE_SHARE = {
    "zhihu-qa": ("writing", 0.40),
    "industry-zh": ("writing", 0.60),
    "lccc": ("dialog", 0.35),
    "mnbvc-thuhole": ("dialog", 0.35),
    "huatuo26m-lite": ("dialog", 0.30),
    "lccc-short": ("short", 0.70),
    "mnbvc-thuhole-short": ("short", 0.30),
}

# 源元数据：许可证按数据集卡（cardData.license）核对，核对时间见 manifest。
SOURCE_META: dict[str, dict] = {
    "zhihu-qa": {
        "repo": "KrisTHL181/zhihu-qa",
        "url": "https://huggingface.co/datasets/KrisTHL181/zhihu-qa",
        "access": "shards/part-*.jsonl.zst 前若干 MB（HTTP Range + zstd 流式解压）",
        "license": "odc-by", "license_evidence": "dataset card: license: odc-by",
        "boundary": "每行一条知乎答案（content 字段为正文，Markdown）",
        "domain": "writing",
    },
    "lccc-short": {
        "repo": "silver/lccc",
        "url": "https://huggingface.co/datasets/silver/lccc",
        "access": "同 lccc，取每 5 段对话中的第 5 段（与对话池互斥）的单个真实话轮",
        "license": "mit", "license_evidence": "dataset card: license: mit",
        "boundary": "单条真实话轮（原样保留，不拼不造）",
        "domain": "short",
    },
    "mnbvc-thuhole-short": {
        "repo": "liwu/MNBVC",
        "url": "https://huggingface.co/datasets/liwu/MNBVC",
        "access": "同 thuhole，取每 5 个主题帖中的第 5 个（与对话池互斥）的回复楼层",
        "license": "mit", "license_evidence": "dataset card: license: mit",
        "boundary": "单条真实回复楼层（原样保留，不拼不造）",
        "domain": "short",
    },
    "industry-zh": {
        "repo": "BAAI/IndustryCorpus",
        "url": "https://huggingface.co/datasets/BAAI/IndustryCorpus",
        "access": "IndustryCorpus/zh/{new,lit,tech,travel,edu,film,med,fin,agri,emo}/rank_*.jsonl.gz "
                  "各取前 8MB（HTTP Range + gzip 前缀解压）",
        "license": "apache-2.0", "license_evidence": "dataset card: license: apache-2.0",
        "boundary": "每行一条行业文本（新闻/文学/科技/旅游/教育/影视/医疗/金融/农业/情感）",
        "domain": "writing",
    },
    "lccc": {
        "repo": "silver/lccc",
        "url": "https://huggingface.co/datasets/silver/lccc",
        "access": "lccc_base_train.jsonl.gz 整文件（370MB）",
        "license": "mit", "license_evidence": "dataset card: license: mit（LCCC/Weibo 对话）",
        "boundary": "每行一段真实多轮对话（turn 列表，用空格分词，顺序即轮次）",
        "domain": "dialog",
    },
    "mnbvc-thuhole": {
        "repo": "liwu/MNBVC",
        "url": "https://huggingface.co/datasets/liwu/MNBVC",
        "access": "forum/20230253/thuhole.20230253.3.论坛/thuhole_1.jsonl.gz 整文件（78MB）",
        "license": "mit", "license_evidence": "dataset card: license: mit",
        "boundary": "每行一个主题帖（主题 + 有序回复列表 = 真实对话线程）",
        "domain": "dialog",
    },
    "huatuo26m-lite": {
        "repo": "FreedomIntelligence/Huatuo26M-Lite",
        "url": "https://huggingface.co/datasets/FreedomIntelligence/Huatuo26M-Lite",
        "access": "format_data.jsonl 整文件（138MB）",
        "license": "apache-2.0", "license_evidence": "dataset card: license: apache-2.0",
        "boundary": "每行一组医患问答（question + answer = 两轮真实对话）",
        "domain": "dialog",
    },
}

# 主动弃用的候选源：许可证或文档边界不成立（见 manifest.skipped_sources）。
SKIPPED_SOURCES = [
    {"repo": "HuggingFaceFW/fineweb-2", "config": "cmn_Hani",
     "reason": "抽检 30,997 篇原始文档：21.5% 残留 HTML 碎片（quot;/nbsp;/&amp;），"
               "18.6% 为碎片化短行堆叠，且存在关键词拼接（如「平溪线是qq视频欢乐斗地主县境内…」「明陞88」）；"
               "判定为不适合当「真实连续中文」，本轮改用 zhihu-qa + IndustryCorpus 作写作域"},
    {"repo": "Midsummra/bilibilicomment", "reason": "数据集卡无 license 字段；单条评论无对话边界"},
    {"repo": "adde023/steam-reviews", "reason": "数据集卡无 license 字段；评论无真实对话边界"},
    {"repo": "thu-coai/CDial-GPT", "reason": "HF 仓库无文件（仅代码），无法直接取证数据边界"},
    {"repo": "openbmb/Ultra-FineWeb", "reason": "zh 分片在仓库中为空（data/ultrafineweb_zh 无数据文件）"},
]

# --- 清洗规则（与 lueying/dict/scripts/merge.py 同源，保留标点）---------------

HAN = re.compile(r"[一-鿿]")
BAD = re.compile("[\ufffd\ue000-\uf8ff]")
CLAUSE = re.compile(r"[，。！？；：,.!?;:]")
SENT_END = re.compile(r"[。！？!?…]+")
CN_PUNCT = {",": "，", ".": "。", "!": "！", "?": "？", ";": "；", ":": "："}
SPAM = re.compile("|".join(re.escape(w) for w in (
    "彩票", "投注", "赌场", "棋牌", "博彩", "滚球", "万博", "狗万", "开元", "日博",
    "娱乐城", "外围", "时时彩", "快三", "走势图", "注册官网", "提款", "注册送",
    "体育在线", "比分直播", "私服", "代孕", "发票", "百家乐", "六合彩", "北京赛车",
    "幸运飞艇", "竞彩网", "彩金", "娱乐平台", "娱乐官网", "娱乐网址", "配资", "办证",
    "刻章", "代开发票", "网赚", "助孕")))
TEMPLATE = re.compile("上一篇|下一篇|当前位置|原标题|发布时间|责任编辑|点击量|浏览量|"
                      "相关阅读|版权所有|点击加载更多|加载中|推荐新闻|登录后|扫码关注")
ASCII_ART = re.compile("[\u2580-\u259f\u2800-\u28ff]{3,}")
BBCODE = re.compile(r"\[/?(?:quote|url|b|i|u|h1|list|\*)[^\]]*\]", re.I)
URL = re.compile(r"https?://\S+|www\.\S+")
HTML_TAG = re.compile(r"<[^>]{1,120}>")
MD_IMAGE = re.compile(r"!\[[^\]]*\]\([^)]*\)")
MD_LINK = re.compile(r"\[([^\]]*)\]\([^)]*\)")
MD_LEAD = re.compile(r"^\s*(?:[#>*+\-\u2022]+\s*|\d+[.\uff09)\uff1a]\s*)")
CTRL = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
MULTI_SPACE = re.compile(r"[ \t\u3000]{2,}")
# 树洞/论坛里的成人话题标记：IME 语料不收。
NSFW_TAGS = ("[性相关]", "[政治相关]", "[举报]", "[NSFW]")
NSFW_WORDS = re.compile("裸聊|约炮|开房|嫖|援交|口交|肛交|自慰|阴道|射精|做爱|阴茎|"
                        "阴道炎|性交|操逼|鸡巴|肉棒|色情|成人视频|约啪")
# 繁体文档不进简体 IME 语料：用高频「繁/简」对照字算比例（阈值 0.25）。
TRAD_CHARS = ("這個說時們會為對開關於後裡過還進邊頭見現點電門問間東車馬鳥魚學國圖麼幾機氣"
              "無體從眾優傳傷價務動勞勢區醫華單賣衛廠歷壓縣變號聽員響嗎場壞聲處備復夠夾奪"
              "奮婦媽寶實宮寬賓專導歲島師帶幫廣慶應錄別將層屬頁風飛飯飲館驗發鬥麗黃齊龍龜"
              "內兩並來兒與沒該當經給種樣題")
SIMP_CHARS = ("这个说时们会为对开关于后里过还进边头见现点电门问间东车马鸟鱼学国图么几机气"
              "无体从众优传伤价务动劳势区医华单卖卫厂历压县变号听员响吗场坏声处备复够夹夺"
              "奋妇妈宝实宫宽宾专导岁岛师带帮广庆应录别将层属页风飞饭饮馆验发斗丽黄齐龙龟"
              "内两并来儿与没该当经给种样题")
assert len(TRAD_CHARS) == len(SIMP_CHARS)
TRAD_RE = re.compile("[" + TRAD_CHARS + "]")
SIMP_RE = re.compile("[" + SIMP_CHARS + "]")
# 汉字之间夹空格 = 分词/机翻痕迹，不适合当连续中文。
HAN_SPACE_HAN = re.compile(r"[\u4e00-\u9fff][ \u3000][\u4e00-\u9fff]")
ALNUM = re.compile(r"[0-9A-Za-z]")


def clean_text(text: str, min_han: int) -> tuple[str | None, str]:
    """硬规则清洗。中文字符、标点、数字、英文都保留；只删模板垃圾。"""
    t = text.replace("\r\n", "\n").replace("\r", "\n")
    t = CTRL.sub("", t)
    if BAD.search(t):
        return None, "bad_codepoint"
    t = URL.sub(" ", t)
    t = BBCODE.sub(" ", t)
    t = ASCII_ART.sub(" ", t)
    t = MD_IMAGE.sub(" ", t)
    t = MD_LINK.sub(r"\1", t)
    t = HTML_TAG.sub(" ", t)
    lines: list[str] = []
    for line in t.split("\n"):
        line = MD_LEAD.sub("", line)          # 行首的 # > - * 列表/标题标记
        line = line.strip(" \t\u3000")
        line = MULTI_SPACE.sub(" ", line)
        # 纯符号/emoji 行（没有任何汉字或字母数字）对语言建模无用
        if line and (HAN.search(line) or ALNUM.search(line)):
            lines.append(line)
    t = "\n".join(lines)
    if not t:
        return None, "empty"
    if SPAM.search(t):
        return None, "spam"
    han = len(HAN.findall(t))
    if han < min_han:
        return None, "min_han"
    if han < len(t) * 0.5:
        return None, "han_ratio"
    trad = len(TRAD_RE.findall(t))
    if trad:
        simp = len(SIMP_RE.findall(t))
        if trad / (trad + simp) > 0.25:
            return None, "traditional"
    if len(HAN_SPACE_HAN.findall(t)) > han * 0.05:
        return None, "spaced_han"
    # 只在两个汉字之间把 ASCII 标点换成中文标点，1.5 / 3.14 这类数字不受影响。
    t = re.sub(r"(?<=[\u4e00-\u9fff])[,\.!\?;:](?=[\u4e00-\u9fff])",
               lambda m: CN_PUNCT[m.group()], t)
    if han > 24 and not CLAUSE.search(t):
        return None, "no_punct"
    if TEMPLATE.search(t) and han < 40:
        return None, "template"
    for period in range(1, min(9, len(t) // 3) + 1):
        unit = t[:period]
        if len(t) % period == 0 and unit * (len(t) // period) == t:
            return None, "periodic"
    for period in range(1, 5):
        unit = t[:period]
        if unit and len(t) >= 12 and t.count(unit) * period > len(t) * 0.6:
            return None, "periodic_loose"
    windows = collections.Counter(t[i:i + 10] for i in range(0, max(1, len(t) - 10), 5))
    if windows and windows.most_common(1)[0][1] >= 4:
        return None, "repeat_window"
    return t, ""


def clip_text(text: str, limit: int) -> str | None:
    """超长文档在真实句子/段落边界截断，不做句子中间切断。"""
    if len(text) <= limit:
        return text
    head = text[:limit]
    best = -1
    for m in SENT_END.finditer(head):
        best = max(best, m.end())
    if best < limit * 0.5:
        nl = head.rfind("\n")
        if nl > best:
            best = nl
    if best < limit * 0.5:
        return None
    tail = head[:best].rstrip()
    return tail or None


# --- 采集 --------------------------------------------------------------------


def http_bytes(url: str, *, timeout: int = 240, tries: int = 6,
               nbytes: int | None = None) -> bytes:
    headers = {"User-Agent": "lueying-context-corpus/1"}
    if nbytes:
        headers["Range"] = f"bytes=0-{nbytes - 1}"
    last: Exception | None = None
    for attempt in range(tries):
        try:
            req = urllib.request.Request(url, headers=headers)
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except Exception as exc:  # noqa: BLE001 - 网络抖动重试
            last = exc
            time.sleep(min(45, 4 * (attempt + 1)))
    raise RuntimeError(f"GET failed {url}: {last}")


def hf_path(repo: str, filename: str) -> str:
    """缓存优先的 HF 文件下载（venv 里有 huggingface_hub 就用它，断点续传）。"""
    try:
        from huggingface_hub import hf_hub_download
    except ImportError:  # pragma: no cover - 只在缺依赖时走 urllib
        target = CACHE / "context_corpus_v1" / "work" / "hf" / filename.replace("/", "_")
        target.parent.mkdir(parents=True, exist_ok=True)
        if not target.exists() or target.stat().st_size == 0:
            url = f"https://huggingface.co/datasets/{repo}/resolve/main/{urllib.parse.quote(filename)}"
            target.write_bytes(http_bytes(url, timeout=1800))
        return str(target)
    return hf_hub_download(repo, filename, repo_type="dataset")


def gz_lines(path: str):
    with gzip.open(path, "rt", encoding="utf-8", errors="replace") as f:
        for line in f:
            yield line


def zstd_lines(raw: bytes):
    """截断的 zstd 前缀也能解出前面完整的行。"""
    import zstandard
    d = zstandard.ZstdDecompressor()
    try:
        with d.stream_reader(io.BytesIO(raw)) as r:
            tw = io.TextIOWrapper(r, encoding="utf-8", errors="replace")
            while True:
                line = tw.readline()
                if not line:
                    break
                yield line
    except Exception:  # noqa: BLE001 - 尾部截断正常结束
        return


def gz_prefix_lines(raw: bytes):
    """截断的 gzip 前缀：已经解出的完整行仍然可用。"""
    for line in zlib_decompress(raw).decode("utf-8", "replace").splitlines():
        yield line


def zlib_decompress(raw: bytes) -> bytes:
    dec = zlib.decompressobj(16 + zlib.MAX_WBITS)
    try:
        return dec.decompress(raw)
    except Exception:  # noqa: BLE001
        return b""


class Pool:
    """把清洗后的候选文档流式写进 work/pool.jsonl.gz，并在内存里记统计。"""

    def __init__(self, path: Path, scale: float = 1.0, log=print):
        self.path = path
        self.scale = scale
        self.fh = gzip.open(path, "wt", encoding="utf-8", compresslevel=6)
        self.kept = collections.Counter()
        self.stats: dict[str, dict] = {}
        self.log = log
        self.t0 = time.time()
        self.calls = 0

    def _stat(self, source: str) -> dict:
        if source not in self.stats:
            self.stats[source] = collections.Counter(
                raw_docs=0, raw_chars=0, kept_docs=0, kept_chars=0)
        return self.stats[source]

    def add(self, source: str, domain: str, doc_id: str, conv_id: str | None,
            text: str, license_id: str) -> bool:
        st = self._stat(source)
        self.calls += 1
        st["raw_docs"] += 1
        st["raw_chars"] += len(text)
        body, reason = clean_text(text, DOMAIN_MIN_HAN[domain])
        if body is None:
            st["drop_" + reason] += 1
            return False
        body = clip_text(body, DOMAIN_MAX_LEN[domain])
        if body is None:
            st["drop_clip"] += 1
            return False
        if len(body) < DOMAIN_MIN_LEN[domain]:
            st["drop_short"] += 1
            return False
        rec = {"document_id": doc_id, "conversation_id": conv_id, "source": source,
               "license": license_id, "domain": domain, "text": body}
        self.fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
        st["kept_docs"] += 1
        st["kept_chars"] += len(body)
        self.kept[domain] += len(body)
        if st["kept_docs"] % 20000 == 0:
            self.log(f"  [{source}] kept={st['kept_docs']} "
                     f"{st['kept_chars'] / 1e6:.1f}M kept_total="
                     f"{ {k: round(v / 1e6, 1) for k, v in self.kept.items()} } "
                     f"{time.time() - self.t0:.0f}s", flush=True)
        return True

    def close(self) -> None:
        self.fh.close()


def pool_budget(domain: str, scale: float = 1.0) -> int:
    total = sum(t.get(domain, 0) for t in TARGETS.values())
    return int(total * POOL_FACTOR[domain] * scale)


def source_budget(source: str, scale: float = 1.0) -> int:
    domain, share = SOURCE_SHARE[source]
    return int(pool_budget(domain, scale) * share)


def harvest_zhihu(pool: Pool, scale: float, shards: int = 10,
                  nbytes: int = 6 << 20, log=print) -> None:
    need = source_budget("zhihu-qa", scale)
    base = ("https://huggingface.co/datasets/KrisTHL181/zhihu-qa/resolve/main/"
            "shards/part-{n:06d}.jsonl.zst")
    for shard in range(1, shards + 1):
        if pool.stats.get("zhihu-qa", {}).get("kept_chars", 0) >= need:
            break
        raw = http_bytes(base.format(n=shard), nbytes=nbytes, timeout=300)
        for line in zstd_lines(raw):
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("content") or row.get("text") or row.get("answer") or ""
            if not isinstance(text, str) or len(text) < 80:
                pool._stat("zhihu-qa")["drop_short"] += 1
                continue
            text = MD_IMAGE.sub(" ", text)
            text = MD_LINK.sub(r"\1", text)
            text = re.sub(r"^\s*[#>*+\-]+\s*", "", text, flags=re.M)
            doc_id = "zhihu:" + str(row.get("id") or row.get("aid") or row.get("qid")
                                   or hashlib.blake2b(line.encode(), digest_size=8).hexdigest())
            pool.add("zhihu-qa", "writing", doc_id, None, text, "odc-by")
        log(f"  [zhihu] shard={shard} kept="
            f"{pool.stats.get('zhihu-qa', {}).get('kept_chars', 0) / 1e6:.1f}M", flush=True)


INDUSTRY_PICKS = [("new", 1268), ("lit", 1242), ("tech", 1070), ("travel", 941),
                  ("edu", 1154), ("film", 1135), ("med", 980), ("fin", 1207),
                  ("agri", 1009), ("emo", 958)]


def harvest_industry(pool: Pool, scale: float, nbytes: int = 8 << 20,
                     log=print) -> None:
    need = source_budget("industry-zh", scale)
    for category, rank in INDUSTRY_PICKS:
        if pool.stats.get("industry-zh", {}).get("kept_chars", 0) >= need:
            break
        path = f"IndustryCorpus/zh/{category}/rank_{rank}.jsonl.gz"
        url = f"https://huggingface.co/datasets/BAAI/IndustryCorpus/resolve/main/{path}"
        try:
            raw = http_bytes(url, nbytes=nbytes, timeout=300)
        except RuntimeError as exc:
            log(f"  [industry] {category} 失败: {exc}")
            continue
        for line in gz_prefix_lines(raw):
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("text") or row.get("content") or ""
            if not isinstance(text, str) or not text:
                continue
            doc_id = f"industry:{category}:" + hashlib.blake2b(
                text[:200].encode(), digest_size=8).hexdigest()
            pool.add("industry-zh", "writing", doc_id, None, text, "apache-2.0")
        log(f"  [industry] {category}/{rank} kept="
            f"{pool.stats.get('industry-zh', {}).get('kept_chars', 0) / 1e6:.1f}M", flush=True)


def lccc_turns(obj) -> list[str]:
    turns = obj if isinstance(obj, list) else (obj.get("dialog") or [])
    out: list[str] = []
    for turn in turns:
        if not isinstance(turn, str):
            continue
        # LCCC 用空格切词，去空格恢复原句；标点也保留（它们本身就是 token）。
        body = "".join(turn.split())
        if body:
            out.append(body)
    return out


def harvest_lccc(pool: Pool, scale: float, log=print) -> None:
    dialog_need = source_budget("lccc", scale)
    short_need = source_budget("lccc-short", scale)
    path = hf_path("silver/lccc", "lccc_base_train.jsonl.gz")
    for idx, line in enumerate(gz_lines(path)):
        if pool.stats.get("lccc", {}).get("kept_chars", 0) >= dialog_need \
                and pool.stats.get("lccc-short", {}).get("kept_chars", 0) >= short_need:
            break
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        turns = lccc_turns(obj)
        if not turns:
            continue
        if idx % 5 == 4:
            # 每 5 段对话留 1 段做短句池，且这段绝不进对话池 —— 两池互斥。
            for j, turn in enumerate(turns):
                if 8 <= len(turn) <= 64:
                    pool.add("lccc-short", "short", f"lccc-short:{idx}:{j}",
                             f"lccc:{idx}", turn, "mit")
            continue
        if len(turns) < 2:
            continue
        text = "\n".join(turns)
        pool.add("lccc", "dialog", f"lccc:{idx}", f"lccc:{idx}", text, "mit")
        if idx % 100000 == 0:
            log(f"  [lccc] idx={idx} kept="
                f"{pool.stats.get('lccc', {}).get('kept_chars', 0) / 1e6:.1f}M", flush=True)


def thuhole_threads(path: str, log=print):
    for idx, line in enumerate(gz_lines(path)):
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        topic = (row.get("主题") or "").strip()
        replies = []
        for reply in row.get("回复") or []:
            text = reply.get("回复") if isinstance(reply, dict) else reply
            if isinstance(text, str) and text.strip():
                replies.append(text.strip())
        yield idx, str(row.get("ID") or idx), topic, replies


def harvest_thuhole(pool: Pool, scale: float, log=print) -> None:
    dialog_need = source_budget("mnbvc-thuhole", scale)
    short_need = source_budget("mnbvc-thuhole-short", scale)
    path = hf_path("liwu/MNBVC", "forum/20230253/thuhole.20230253.3.论坛/thuhole_1.jsonl.gz")
    for idx, tid, topic, replies in thuhole_threads(path, log):
        if pool.stats.get("mnbvc-thuhole", {}).get("kept_chars", 0) >= dialog_need \
                and pool.stats.get("mnbvc-thuhole-short", {}) \
                .get("kept_chars", 0) >= short_need:
            break
        joined = topic + "\n" + "\n".join(replies[:40])
        if any(tag in topic for tag in NSFW_TAGS) or NSFW_WORDS.search(joined):
            pool._stat("mnbvc-thuhole")["drop_nsfw"] += 1
            continue
        if idx % 5 == 4:
            for j, reply in enumerate(replies):
                if 8 <= len(reply) <= 64:
                    pool.add("mnbvc-thuhole-short", "short", f"thuhole-short:{tid}:{j}",
                             f"thuhole:{tid}", reply, "mit")
            continue
        if len(replies) < 2:
            continue
        body = "\n".join([topic] + replies[:40]) if topic else "\n".join(replies[:40])
        pool.add("mnbvc-thuhole", "dialog", f"thuhole:{tid}", f"thuhole:{tid}",
                 body, "mit")


def harvest_huatuo(pool: Pool, scale: float, log=print) -> None:
    need = source_budget("huatuo26m-lite", scale)
    path = hf_path("FreedomIntelligence/Huatuo26M-Lite", "format_data.jsonl")
    with open(path, encoding="utf-8", errors="replace") as f:
        for idx, line in enumerate(f):
            if pool.stats.get("huatuo26m-lite", {}).get("kept_chars", 0) >= need:
                break
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            question = (row.get("question") or "").strip()
            answer = (row.get("answer") or "").strip()
            if not question or not answer:
                continue
            pool.add("huatuo26m-lite", "dialog", f"huatuo:{idx}", f"huatuo:{idx}",
                     question + "\n" + answer, "apache-2.0")
            if idx % 50000 == 0:
                log(f"  [huatuo] idx={idx} kept="
                    f"{pool.stats.get('huatuo26m-lite', {}).get('kept_chars', 0) / 1e6:.1f}M",
                    flush=True)


# --- 黑盒排除索引 ------------------------------------------------------------

EXCLUSION_FILES = [
    "dicts/eval-v2-dev.tsv",
    "dicts/eval-v2-test.tsv",
    "dicts/eval-v3-dev.tsv",
    "dicts/eval-v3-test.tsv",
    "dicts/eval-context.tsv",
    "dicts/eval-dev-v4.tsv",
    "dicts/eval-extra-v1.tsv",
    "dicts/eval-neutral.tsv",
    "dicts/eval-shared-v1.tsv",
    "dicts/eval-clean-extra.tsv",
    "dicts/eval-frost.tsv",
    "dicts/eval-words.tsv",
    "dicts/eval-user-v1.tsv",
    "dicts/eval-user-v2.tsv",
    "dicts/eval-user-v3.tsv",
    "dicts/eval-user-v4.tsv",
    "dicts/eval-probes-v1.jsonl",
    "dicts/eval.txt",
    "dicts/mini.txt",
]
# 盲测集：只作为不透明哈希输入，绝不打印/统计内容。
BLACKBOX_FILES = {"dicts/eval-v2-test.tsv", "dicts/eval-v3-test.tsv"}
# 旧 304 例编辑验收集的实际用例文件（从 edit_eval_w1_baseline.json 的 assets.sources 读到）。
# 实测：这些用例的 left 均值 0.9 字（最长 22 字），能提供的 ≥16 字连续中文锚点几乎为零；
# 仍读入做句子级黑盒排除，但如实记在 manifest 里，不夸大。
EXTRA_EXCLUSION_FILES = [
    CACHE / "phase8_v3_kd" / "phase8_val_cases.tsv",
    CACHE / "phase8_v3_kd" / "phase8_val.jsonl.gz",
]


def _json_strings(obj) -> list[str]:
    out: list[str] = []
    stack = [obj]
    while stack:
        cur = stack.pop()
        if isinstance(cur, str):
            out.append(cur)
        elif isinstance(cur, dict):
            stack.extend(cur.values())
        elif isinstance(cur, (list, tuple)):
            stack.extend(cur)
    return out


def exclusion_fields(raw: str):
    """从排除文件里取「文本候选字段」。

    JSONL 先解析再把所有字符串值取出来（否则整行 JSON 的 16-gram 会把浮点分数
    也编进索引，几百万条垃圾键）；其余按 tab/换行切列，列里没有汉字的效果自然被跳过。
    """
    for line in raw.splitlines():
        line = line.strip()
        if len(line) > 2 and line[0] in "[{" and line[-1] in "]}":
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                pass
            else:
                yield from _json_strings(obj)
                continue
        yield from line.split("\t")


def build_exclusion_index(log=print) -> dict:
    ex16: set[int] = set()
    sentences: set[str] = set()
    files = []
    for rel in EXCLUSION_FILES + [str(p) for p in EXTRA_EXCLUSION_FILES]:
        path = Path(rel) if os.path.isabs(rel) else REPO / rel
        if not path.exists():
            continue
        if path.suffix == ".gz":
            raw = gzip.open(path, "rt", encoding="utf-8", errors="replace").read()
        else:
            raw = path.read_text(encoding="utf-8", errors="replace")
        kept = 0
        for field in exclusion_fields(raw):
            if len(field) < 6 or not HAN.search(field):
                continue
            sentences.add(field)
            kept += 1
            if len(field) >= 16:
                for i in range(len(field) - 15):
                    ex16.add(shingle_hash(field[i:i + 16]))
        files.append({"path": str(path.relative_to(REPO)) if not os.path.isabs(rel) else rel,
                      "black_box": rel in BLACKBOX_FILES,
                      "fields_with_han": None if rel in BLACKBOX_FILES else kept})
    log(f"[exclude] files={len(files)} 16gram_keys={len(ex16)} sentence_keys={len(sentences)}")
    return {"ex16": ex16, "sentences": sentences, "files": files}


def exclusion_hit(text: str, idx: dict) -> str:
    ex16 = idx["ex16"]
    if ex16:
        for i in range(len(text) - 15):
            if shingle_hash(text[i:i + 16]) in ex16:
                return "window16"
    sentences = idx["sentences"]
    if sentences:
        for seg in re.split(r"[。！？；，、\s]+", text):
            if seg and seg in sentences:
                return "sentence"
    return ""


# --- 指纹与聚类 --------------------------------------------------------------

# 确定性 64 位 shingle 哈希：crc32 两次拼成，跨进程可复现（Python 内置 hash() 会被
# PYTHONHASHSEED 搅乱，同一份语料重跑会得到不同的近重复簇）。

def shingle_hash(s: str) -> int:
    b = s.encode("utf-8")
    return ((zlib.crc32(b) << 32) ^ zlib.crc32(b + b"\x01")) & 0x7FFF_FFFF_FFFF_FFFF


NEAR_DUP_THRESHOLD = 6      # 16 个 MinHash 值中共享 ≥6 个 ⇒ 估计 Jaccard ≥ 0.375
GROUP_PAIR_CAP = 256        # 单个 shingle 值挂的文档超过这个数 = 公共模板片段，不再两两比


def bottom_k(text: str, k: int = 16, stride: int = 2) -> tuple[int, ...]:
    n = len(text)
    if n < 16:
        return ()
    vals = {shingle_hash(text[i:i + 16]) for i in range(0, n - 15, stride)}
    if len(vals) <= k:
        return tuple(sorted(vals))
    return tuple(sorted(vals)[:k])


def text_key(text: str) -> int:
    return int.from_bytes(hashlib.blake2b(text.encode("utf-8"), digest_size=8).digest(), "big")


NORM_STRIP = re.compile(r"[^\u4e00-\u9fff0-9A-Za-z]+")


def norm_key(text: str) -> bytes:
    """去标点/空白的归一化哈希：同句子不同标点的变体算同一篇。"""
    return hashlib.blake2b(NORM_STRIP.sub("", text).encode("utf-8"), digest_size=8).digest()


def sketch_pairs(sketches: list[tuple[int, ...]], cap: int = GROUP_PAIR_CAP
                 ) -> tuple[collections.Counter, int, int]:
    """把「共享 MinHash 值」变成「每对文档共享几个值」。用 numpy 排序分桶，内存友好。

    返回 (pair_counts, hub_groups, groups_with_pairs)。pair key = (小索引, 大索引)。
    """
    import numpy as np

    docs: list[int] = []
    vals: list[int] = []
    for i, sk in enumerate(sketches):
        for v in sk:
            vals.append(v)
            docs.append(i)
    total = len(vals)
    pair: collections.Counter = collections.Counter()
    if total == 0:
        return pair, 0, 0
    v_arr = np.asarray(vals, dtype=np.int64)
    d_arr = np.asarray(docs, dtype=np.int64)
    order = np.lexsort((d_arr, v_arr))
    v_arr = v_arr[order]
    d_arr = d_arr[order]
    starts = np.flatnonzero(np.r_[True, v_arr[1:] != v_arr[:-1]])
    ends = np.r_[starts[1:], total]
    hubs = 0
    grouped = 0
    for st, en in zip(starts.tolist(), ends.tolist()):
        size = en - st
        if size < 2:
            continue
        if size > cap:
            hubs += 1
            continue
        grouped += 1
        items = d_arr[st:en].tolist()
        for a in range(len(items)):
            ia = items[a]
            for b in range(a + 1, len(items)):
                ib = items[b]
                pair[(ia, ib) if ia < ib else (ib, ia)] += 1
    return pair, hubs, grouped


class DSU:
    def __init__(self) -> None:
        self.parent: dict[int, int] = {}

    def find(self, x: int) -> int:
        parent = self.parent
        root = x
        while parent.get(root, root) != root:
            root = parent[root]
        while parent.get(x, x) != root:
            parent[x], x = root, parent[x]
        return root

    def union(self, a: int, b: int) -> None:
        ra, rb = self.find(a), self.find(b)
        if ra != rb:
            if ra < rb:
                self.parent[rb] = ra
            else:
                self.parent[ra] = rb


# --- build 阶段 --------------------------------------------------------------

def stage_harvest(out: Path, scale: float, log=print) -> dict:
    work = out / "work"
    work.mkdir(parents=True, exist_ok=True)
    pool = Pool(work / "pool.jsonl.gz", scale=scale, log=log)
    t0 = time.time()
    for name, fn in (
        ("zhihu", harvest_zhihu),
        ("industry", harvest_industry),
        ("lccc", harvest_lccc),
        ("thuhole", harvest_thuhole),
        ("huatuo", harvest_huatuo),
    ):
        try:
            fn(pool, scale, log=log)
        except Exception as exc:  # noqa: BLE001 - 单源失败不该毁掉整份语料
            log(f"[warn] {name} stopped: {type(exc).__name__}: {exc}", flush=True)
        log(f"[harvest] {name} done kept="
            f"{ {k: round(v / 1e6, 2) for k, v in pool.kept.items()} } "
            f"pool_targets={ {d: round(pool_budget(d, scale) / 1e6, 2) for d in POOL_FACTOR} }",
            flush=True)
    pool.close()
    report = {
        "pool_path": str(work / "pool.jsonl.gz"),
        "seconds": round(time.time() - t0),
        "kept_chars": dict(pool.kept),
        "pool_targets": {d: pool_budget(d, scale) for d in POOL_FACTOR},
        "stats": {k: dict(v) for k, v in pool.stats.items()},
        "source_budgets": {s: source_budget(s, scale) for s in SOURCE_SHARE},
        "scale": scale,
    }
    (work / "harvest.json").write_text(json.dumps(report, ensure_ascii=False, indent=1))
    return report


def stage_build(out: Path, scale: float, log=print) -> dict:
    work = out / "work"
    pool_path = work / "pool.jsonl.gz"
    if not pool_path.exists():
        raise SystemExit(f"缺少 {pool_path}；先跑 --stage harvest")
    excl = build_exclusion_index(log=log)
    log("[build] 过滤 + 指纹")
    meta_path = work / "meta.jsonl"
    drops = collections.Counter()
    metas: list[dict] = []
    seen_keys: set[int] = set()
    seen_norm: set[bytes] = set()
    with gzip.open(pool_path, "rt", encoding="utf-8") as f, \
            open(meta_path, "w", encoding="utf-8") as mf:
        for line in f:
            rec = json.loads(line)
            text = rec["text"]
            hit = exclusion_hit(text, excl)
            if hit:
                drops["exclude_" + hit] += 1
                continue
            key = text_key(text)
            if key in seen_keys:
                drops["dup_exact"] += 1
                continue
            seen_keys.add(key)
            nk = norm_key(text)
            if nk in seen_norm:        # 去标点后同一个句子 = 同一篇
                drops["dup_normalized"] += 1
                continue
            seen_norm.add(nk)
            meta = {"document_id": rec["document_id"], "conversation_id": rec["conversation_id"],
                    "source": rec["source"], "license": rec["license"],
                    "domain": rec["domain"], "n": len(text), "key": key,
                    "sk": list(bottom_k(text))}
            metas.append(meta)
            mf.write(json.dumps(meta, ensure_ascii=False) + "\n")
    log(f"[build] 候选 {len(metas)} 篇，丢弃 {dict(drops)}")
    if not metas:
        raise SystemExit("候选为空：检查网络与 pool")

    # 近重复簇：bottom-k MinHash 两两共享计数 + 并查集连通分量。
    log("[build] 近重复配对")
    pair, hubs, grouped = sketch_pairs([tuple(m["sk"]) for m in metas])
    dsu = DSU()
    linked = 0
    for (ia, ib), shared in pair.items():
        if shared >= NEAR_DUP_THRESHOLD:
            dsu.union(ia, ib)
            linked += 1
    log(f"[build] 共现对 {len(pair)}（共享≥{NEAR_DUP_THRESHOLD} 连边 {linked}，"
        f"跳过模板组 {hubs}，参与两两比对的组 {grouped}）")
    clusters: dict[int, dict] = {}
    for i, meta in enumerate(metas):
        root = dsu.find(i)
        cl = clusters.get(root)
        if cl is None:
            cl = clusters[root] = {"key": meta["key"], "docs": [], "chars": collections.Counter(),
                                   "domains": set(), "max_len": 0}
        cl["docs"].append(i)
        cl["chars"][meta["domain"]] += meta["n"]
        cl["domains"].add(meta["domain"])
        cl["max_len"] = max(cl.get("max_len", 0), meta["n"])
        cl["key"] = min(cl["key"], meta["key"])
    order = sorted(clusters.values(), key=lambda c: c["key"])
    log(f"[build] 簇 {len(order)} 个（MinHash 连边 {linked}，跳过模板 hub {hubs}）")

    # 派发：簇按伪随机序走一遍，每次给「缺口比例」最大的 (split, domain)。
    target = {s: {d: int(v * scale) for d, v in TARGETS[s].items()} for s in SPLITS}
    used = {s: collections.Counter() for s in SPLITS}
    for cl in order:
        best = None
        best_score = 0.0
        for split in SPLITS:
            floor = SPLIT_MIN_LEN[split]
            for domain in cl["domains"]:
                goal = target[split].get(domain, 0)
                if goal <= 0:
                    continue
                if cl.get("max_len", 0) < floor:
                    continue
                remain = goal - used[split][domain]
                if remain <= 0:
                    continue
                score = remain / goal
                if score > best_score:
                    best_score, best = score, (split, domain)
        if best is None:
            continue
        split, domain = best
        cl["split"] = split
        used[split][domain] += min(cl["chars"][domain], target[split][domain]
                                   - used[split][domain])

    # 落盘选择：同一 split 内按簇序取文档，直到配额到顶。
    taken = {s: collections.Counter() for s in SPLITS}
    selected: list[dict] = []
    chosen_ids: set[str] = set()
    for split in SPLITS:
        for cl in order:
            if cl.get("split") != split:
                continue
            for i in sorted(cl["docs"], key=lambda j: (metas[j]["domain"], metas[j]["key"])):
                meta = metas[i]
                goal = target[split].get(meta["domain"], 0)
                if goal <= 0 or taken[split][meta["domain"]] >= goal:
                    continue
                if meta["n"] < SPLIT_MIN_LEN[split]:
                    continue
                if meta["document_id"] in chosen_ids:
                    continue
                chosen_ids.add(meta["document_id"])
                taken[split][meta["domain"]] += meta["n"]
                selected.append({"split": split, "document_id": meta["document_id"],
                                 "domain": meta["domain"], "n": meta["n"],
                                 "key": meta["key"]})
    log(f"[build] 选中 {len(selected)} 篇：" +
        json.dumps({s: dict(v) for s, v in taken.items()}, ensure_ascii=False))
    (work / "selected.jsonl").write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in selected) + "\n")

    # 写产物：再读一遍 pool，只落被选中的文档。
    want = {r["document_id"]: r for r in selected}
    handles = {s: gzip.open(out / f"{s}.jsonl.gz", "wt", encoding="utf-8", compresslevel=6)
               for s in SPLITS}
    counts = {s: collections.Counter() for s in SPLITS}
    chars_by_source = collections.Counter()
    written = 0
    try:
        with gzip.open(pool_path, "rt", encoding="utf-8") as f:
            for line in f:
                rec = json.loads(line)
                pick = want.pop(rec["document_id"], None)   # 同一 id 只落一次
                if pick is None:
                    continue
                split = pick["split"]
                if counts[split][rec["domain"]] >= target[split].get(rec["domain"], 0):
                    continue
                out_rec = {"document_id": rec["document_id"],
                           "conversation_id": rec["conversation_id"],
                           "source": rec["source"], "license": rec["license"],
                           "domain": rec["domain"], "text": rec["text"],
                           "char_len": len(rec["text"]), "split": split}
                handles[split].write(json.dumps(out_rec, ensure_ascii=False) + "\n")
                counts[split][rec["domain"]] += len(rec["text"])
                chars_by_source[rec["source"]] += len(rec["text"])
                written += 1
    finally:
        for h in handles.values():
            h.close()
    log(f"[build] 写出 {written} 篇")
    return {"selected": len(selected), "written": written, "drops": dict(drops),
            "clusters": len(order), "minhash_links": linked, "template_hubs": hubs,
            "candidates": len(metas),
            "chars": {s: dict(v) for s, v in counts.items()},
            "chars_by_source": dict(chars_by_source),
            "targets": target,
            "exclusion": {k: v for k, v in excl.items() if k != "ex16" and k != "sentences"},
            "work": str(work)}


# --- verify 阶段 -------------------------------------------------------------

POS_BINS = [(0, 0), (1, 7), (8, 15), (16, 31), (32, 63), (64, 10 ** 9)]
BIN_LABELS = ["0", "1-7", "8-15", "16-31", "32-63", "64+"]


def percentile(sorted_vals: list[int], q: float) -> int:
    if not sorted_vals:
        return 0
    i = int(round(q * (len(sorted_vals) - 1)))
    return sorted_vals[max(0, min(i, len(sorted_vals) - 1))]


def stage_verify(out: Path, scale: float = 1.0, log=print) -> dict:
    excl = build_exclusion_index(log=log)
    results: dict[str, dict] = {}
    key_split: dict[int, str] = {}
    doc_id_split: dict[str, str] = {}
    conv_split: dict[str, str] = {}
    leaks = collections.Counter()
    sentence_positions = 0
    sample_rng = random.Random(SEED + 1)
    sample_cap = 6000
    natural_pairs: list[tuple[int, int]] = []
    natural_docs = 0
    all_splits: list[str] = []
    all_sks: list[tuple[int, ...]] = []

    for split in SPLITS:
        path = out / f"{split}.jsonl.gz"
        if not path.exists():
            continue
        stat = {"docs": 0, "chars": 0, "by_source": collections.Counter(),
                "chars_by_source": collections.Counter(),
                "by_domain": collections.Counter(), "chars_by_domain": collections.Counter(),
                "comma_docs": 0, "comma_chars": 0, "sent_end_docs": 0, "sent_end_chars": 0,
                "colon_docs": 0, "len": [], "pos_hist": collections.Counter(),
                "char_len_mismatch": 0, "licenses": collections.Counter(),
                "no_punct_docs": 0, "dom": {}}
        labs = ["0-0", "1-7", "8-15", "16-31", "32-63", "64+"]

        def bump(acc: dict, text: str, n: int) -> None:
            acc["docs"] += 1
            acc["chars"] += n
            acc["comma_docs"] += "，" in text
            acc["comma_chars"] += text.count("，")
            acc["sent_end_docs"] += bool(SENT_END.search(text))
            acc["sent_end_chars"] += len(SENT_END.findall(text))
            acc["colon_docs"] += "：" in text
            acc["no_punct_docs"] += not CLAUSE.search(text)
            acc["len"].append(n)
            lead_n = n - len(text.lstrip())
            for lo, hi in POS_BINS:
                span = min(hi, n - 1 - lead_n) - lo + 1
                if span > 0:
                    acc["pos_hist"][f"{lo}-{hi}" if hi < 10 ** 9 else f"{lo}+"] += span
        with gzip.open(path, "rt", encoding="utf-8") as f:
            for line in f:
                rec = json.loads(line)
                text = rec["text"]
                n = len(text)
                if rec.get("char_len") != n:
                    stat["char_len_mismatch"] += 1
                prev = doc_id_split.get(rec["document_id"])
                if prev is not None:
                    leaks["dup_id"] += 1
                    if prev != split:
                        leaks["document_id"] += 1
                doc_id_split[rec["document_id"]] = split
                conv = rec.get("conversation_id")
                if conv:
                    cprev = conv_split.get(conv)
                    if cprev is not None and cprev != split:
                        leaks["conversation_id"] += 1
                    conv_split[conv] = split
                k = text_key(text)
                if k in key_split and key_split[k] != split:
                    leaks["exact_text"] += 1
                key_split[k] = split
                all_splits.append(split)
                all_sks.append(bottom_k(text))
                hit = exclusion_hit(text, excl)
                if hit:
                    leaks["exclusion_" + hit] += 1
                stat["by_source"][rec["source"]] += 1
                stat["chars_by_source"][rec["source"]] += n
                stat["by_domain"][rec["domain"]] += 1
                stat["chars_by_domain"][rec["domain"]] += n
                stat["licenses"][rec["license"]] += 1
                dom = stat["dom"].get(rec["domain"])
                if dom is None:
                    dom = stat["dom"][rec["domain"]] = {
                        "docs": 0, "chars": 0, "comma_docs": 0, "comma_chars": 0,
                        "sent_end_docs": 0, "sent_end_chars": 0, "colon_docs": 0,
                        "no_punct_docs": 0, "len": [], "pos_hist": collections.Counter()}
                bump(dom, text, n)
                bump(stat, text, n)
                lead = n - len(text.lstrip())
                if split == "natural_oof":
                    natural_docs += 1
                    lead_free = n - lead
                    if lead_free > 0:
                        # 模拟自然输入采样：文档内均匀取点 + 真实句首取点
                        pos = sample_rng.randrange(lead, n) - lead
                        starts = [m.end() - lead for m in SENT_END.finditer(text)]
                        sentence_positions += bool(starts)
                        ss = sample_rng.choice(starts) if starts else 0
                        if len(natural_pairs) < sample_cap:
                            natural_pairs.append((pos, ss))
                        else:
                            j = sample_rng.randrange(natural_docs)
                            if j < sample_cap:
                                natural_pairs[j] = (pos, ss)
        lens = sorted(stat["len"])
        total_chars = stat["chars"] or 1
        results[split] = {
            "docs": stat["docs"], "chars": stat["chars"],
            "bytes": path.stat().st_size,
            "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
            "by_source": dict(stat["by_source"]),
            "chars_by_source": dict(stat["chars_by_source"]),
            "by_domain": dict(stat["by_domain"]),
            "chars_by_domain": dict(stat["chars_by_domain"]),
            "licenses": dict(stat["licenses"]),
            "comma_docs_pct": round(100 * stat["comma_docs"] / max(1, stat["docs"]), 2),
            "comma_chars_per_1k": round(1000 * stat["comma_chars"] / total_chars, 2),
            "sent_end_docs_pct": round(100 * stat["sent_end_docs"] / max(1, stat["docs"]), 2),
            "sent_end_per_1k_chars": round(1000 * stat["sent_end_chars"] / total_chars, 2),
            "colon_docs_pct": round(100 * stat["colon_docs"] / max(1, stat["docs"]), 2),
            "no_punct_docs_pct": round(100 * stat["no_punct_docs"] / max(1, stat["docs"]), 2),
            "len_p50": percentile(lens, 0.5), "len_p90": percentile(lens, 0.9),
            "len_p99": percentile(lens, 0.99), "len_max": lens[-1] if lens else 0,
            "share_len_ge_32": round(100 * sum(1 for n in lens if n >= 32) / max(1, len(lens)), 2),
            "share_len_ge_64": round(100 * sum(1 for n in lens if n >= 64) / max(1, len(lens)), 2),
            "share_len_ge_256": round(100 * sum(1 for n in lens if n >= 256) / max(1, len(lens)), 2),
            "char_len_mismatch": stat["char_len_mismatch"],
            "pos_hist": {k: stat["pos_hist"].get(k, 0) for k in labs},
            "pos_hist_pct": {k: round(100 * stat["pos_hist"].get(k, 0) / total_chars, 2)
                             for k in labs},
            "by_domain_stats": {
                d: {
                    "docs": acc["docs"], "chars": acc["chars"],
                    "comma_docs_pct": round(100 * acc["comma_docs"] / max(1, acc["docs"]), 2),
                    "comma_per_1k": round(1000 * acc["comma_chars"] / max(1, acc["chars"]), 2),
                    "sent_end_docs_pct": round(
                        100 * acc["sent_end_docs"] / max(1, acc["docs"]), 2),
                    "sent_end_per_1k": round(
                        1000 * acc["sent_end_chars"] / max(1, acc["chars"]), 2),
                    "len_p50": percentile(sorted(acc["len"]), 0.5),
                    "len_p90": percentile(sorted(acc["len"]), 0.9),
                    "share_len_ge_32": round(100 * sum(1 for x in acc["len"] if x >= 32)
                                             / max(1, acc["docs"]), 2),
                    "share_len_ge_64": round(100 * sum(1 for x in acc["len"] if x >= 64)
                                             / max(1, acc["docs"]), 2),
                    "pos_hist_pct": {k: round(100 * acc["pos_hist"].get(k, 0)
                                              / max(1, acc["chars"]), 2) for k in labs},
                } for d, acc in sorted(stat["dom"].items())
            },
        }

    def frac(vals: list[int], t: int) -> float:
        return round(100 * sum(1 for v in vals if v >= t) / max(1, len(vals)), 2)

    # 跨 split 近重复检查：直接在导出的文本上重算 bottom-k 指纹，按「同一 shingle 值」分桶，
    # 再统计每对文档共事多少个 MinHash 值。规则与聚类完全一致（≥6 个 = 近重复）。
    nd_pair, nd_hubs, nd_groups = sketch_pairs(all_sks)
    by_shared: collections.Counter = collections.Counter()
    cross_pairs = 0
    max_shared = 0
    for (ia, ib), shared in nd_pair.items():
        if all_splits[ia] == all_splits[ib]:
            continue
        cross_pairs += 1
        by_shared[shared] += 1
        max_shared = max(max_shared, shared)
    near_dup_conflicts = sum(n for k, n in by_shared.items() if k >= NEAR_DUP_THRESHOLD)
    near_dup = {
        "threshold_shared_minhash": NEAR_DUP_THRESHOLD,
        "approx_jaccard": round(NEAR_DUP_THRESHOLD / 16, 3),
        "rule": "两篇文档的 16 个 bottom-k 16-gram MinHash 值共事 ≥6 个 ⇒ 判为近重复同一簇",
        "docs_checked": len(all_sks),
        "pairs_with_any_shared": len(nd_pair),
        "cross_split_pairs_with_any_shared": cross_pairs,
        "cross_split_max_shared": max_shared,
        "cross_split_pairs_by_shared": dict(sorted(by_shared.items())),
        "cross_split_near_dup_pairs": near_dup_conflicts,
        "template_groups_skipped": nd_hubs,
    }

    uniform_left = sorted(p for p, _ in natural_pairs)
    ss_left = sorted(s for _, s in natural_pairs)
    natural = {
        "docs_in_natural_oof": natural_docs,
        "samples": len(natural_pairs),
        "sampler": "reservoir(Algorithm R) over docs; 1 point/doc each for uniform & sentence-start",
        "uniform_left32_pct": frac(uniform_left, 32),
        "uniform_left64_pct": frac(uniform_left, 64),
        "uniform_left_median": percentile(uniform_left, 0.5),
        "sentence_start_left32_pct": frac(ss_left, 32),
        "sentence_start_left64_pct": frac(ss_left, 64),
        "sentence_start_left_median": percentile(ss_left, 0.5),
        "sentence_start_left_max": ss_left[-1] if ss_left else 0,
        "sentence_starts_found": sentence_positions,
    }
    gates = {
        "cross_split_document_overlap": leaks["document_id"],
        "cross_split_exact_text_overlap": leaks["exact_text"],
        "cross_split_near_dup_pairs": near_dup_conflicts,
        "cross_split_max_shared_sketch": max_shared,
        "cross_split_conversation_overlap": leaks["conversation_id"],
        "dup_document_id_in_split": leaks["dup_id"],
        "exclusion_leaks": {k: v for k, v in leaks.items() if k.startswith("exclusion_")},
        "char_len_field_mismatch": sum(r["char_len_mismatch"] for r in results.values()),
        "lm_train_chars": results.get("lm_train", {}).get("chars", 0),
        "lm_train_short_chars": results.get("lm_train", {}).get(
            "chars_by_domain", {}).get("short", 0),
        "lm_train_comma_docs_pct": results.get("lm_train", {}).get("comma_docs_pct", 0.0),
        "lm_train_sent_end_docs_pct": results.get("lm_train", {}).get(
            "sent_end_docs_pct", 0.0),
        "lm_train_pos_ge64_pct": results.get("lm_train", {}).get(
            "pos_hist_pct", {}).get("64+", 0.0),
        "natural_oof_comma_docs_pct": results.get("natural_oof", {}).get(
            "comma_docs_pct", 0.0),
        "natural_oof_left32_pct_uniform": natural["uniform_left32_pct"],
        "natural_oof_left32_pct_sentence_start": natural["sentence_start_left32_pct"],
        "natural_oof_left64_pct_uniform": natural["uniform_left64_pct"],
        "natural_oof_left64_pct_sentence_start": natural["sentence_start_left64_pct"],
    }
    gates["all_gates_pass"] = (
        gates["cross_split_document_overlap"] == 0
        and gates["cross_split_exact_text_overlap"] == 0
        and gates["cross_split_near_dup_pairs"] == 0
        and gates["cross_split_conversation_overlap"] == 0
        and gates["dup_document_id_in_split"] == 0
        and sum(gates["exclusion_leaks"].values()) == 0
        and gates["char_len_field_mismatch"] == 0
        and gates["lm_train_chars"] >= 0.93 * 32_000_000 * scale
        and gates["lm_train_short_chars"] <= 6_100_000 * scale
        and gates["lm_train_comma_docs_pct"] > 0
        and gates["lm_train_sent_end_docs_pct"] > 0
        and gates["natural_oof_comma_docs_pct"] > 0
        and gates["natural_oof_left32_pct_uniform"] >= 40.0
        and gates["natural_oof_left64_pct_uniform"] > 0.0
    )
    log("[verify] " + json.dumps({k: v for k, v in gates.items()}, ensure_ascii=False))
    return {"splits": results, "natural_sampling": natural, "near_dup": near_dup,
            "gates": gates,
            "exclusion": {k: v for k, v in excl.items() if k not in ("ex16", "sentences")}}


# --- 主流程 ------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="PI-05B 上下文中日韩…（中文）语料工厂")
    ap.add_argument("--stage", default="all",
                    choices=["all", "harvest", "build", "verify"])
    ap.add_argument("--out", default=str(DEFAULT_OUT))
    ap.add_argument("--report-dir", default=str(DEFAULT_REPORT))
    ap.add_argument("--scale", type=float, default=1.0,
                    help="目标规模缩放（冒烟测试用，例如 0.02）")
    ap.add_argument("--skip-harvest", action="store_true")
    args = ap.parse_args(argv)

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    report_dir = Path(args.report_dir)
    report_dir.mkdir(parents=True, exist_ok=True)
    work = out / "work"
    work.mkdir(parents=True, exist_ok=True)
    log_path = work / "run.log"
    log_file = open(log_path, "a", encoding="utf-8")

    def log(*parts, **kw) -> None:
        msg = " ".join(str(p) for p in parts)
        print(msg, **kw)
        log_file.write(msg + "\n")
        log_file.flush()

    t0 = time.time()
    log(f"[run] stage={args.stage} out={out} scale={args.scale} "
        f"start={time.strftime('%Y-%m-%dT%H:%M:%S')}")

    harvest = None
    build = None
    verify = None
    if args.stage in ("all", "harvest") and not args.skip_harvest:
        harvest = stage_harvest(out, args.scale, log=log)
    elif (work / "harvest.json").exists():
        harvest = json.loads((work / "harvest.json").read_text())
    if args.stage in ("all", "build"):
        build = stage_build(out, args.scale, log=log)
    if args.stage in ("all", "build", "verify"):
        verify = stage_verify(out, args.scale, log=log)

    manifest = {
        "schema": "lueying-context-corpus/1",
        "phase": "PI-05B",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "script": str(SCRIPT.relative_to(REPO)),
        "seed": SEED,
        "scale": args.scale,
        "seconds": round(time.time() - t0),
        "targets": TARGETS,
        "pool_factor": POOL_FACTOR,
        "domain_limits": {"min_han": DOMAIN_MIN_HAN, "min_len": DOMAIN_MIN_LEN,
                          "max_len": DOMAIN_MAX_LEN},
        "sources": {},
        "skipped_sources": SKIPPED_SOURCES,
        "access_note": "知乎 / IndustryCorpus 走 HTTP Range 前缀 + gzip/zstd 流式解压；"
                       "LCCC / MNBVC / Huatuo 走 HF 整文件（断点续传缓存）",
        "isolation": {
            "unit": "文档 / 对话 + 近重复簇（16 字 shingle 的 bottom-16 MinHash 倒排连通分量）",
            "assignment": "簇按伪随机序派给 split，按各 split 缺口比例贪心；同一簇绝不跨 split",
            "guarantees_checked": [
                "跨 split 文档 id 重合 = 0",
                "跨 split 精确文本重合 = 0",
                "跨 split 近重复指纹（bottom-k MinHash）冲突 = 0",
                "跨 split conversation_id 重合 = 0",
                "输出文本对排除索引的 16-gram / 整句命中 = 0",
            ],
            "black_box": "dicts/eval-v2-test.tsv 与 dicts/eval-v3-test.tsv 只读进内存做 16-gram/整句排除键；未打印、未统计它们的任何内容（manifest 中不对它们做任何分项统计）。",
            "not_claimed": "仅对 manifest.verify.exclusion.files 列出的本地评测文件做了黑盒排除；不声称对未列出的其他评测集/历史训练集绝对无重叠。",
            "verbatim": "正文原样保留中文标点与段落/轮次边界，只删 URL/HTML/BBCode/ASCII 画/模板行与繁体推送；未做 PII 脱敏（源均为公开数据集）。",
            "splits_are_paired": "lm_train/lm_val 与 natural_*/edit_* 互斥；同一文档不会出现在两个输出文件",
        },
        "harvest": harvest,
        "build": build,
        "verify": verify,
    }
    for name, meta in SOURCE_META.items():
        entry = dict(meta)
        entry["records_written"] = {}
        manifest["sources"][name] = entry
    if verify:
        for split, res in verify["splits"].items():
            for source, docs in res["by_source"].items():
                entry = manifest["sources"].setdefault(source, {"license": None})
                entry.setdefault("records_written", {})[split] = docs
        for split, res in verify["splits"].items():
            for source in res["by_source"]:
                if manifest["sources"][source].get("license") is None:
                    manifest["sources"][source]["license"] = res["licenses"]
    manifest_path = out / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=1) + "\n")
    (report_dir / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=1) + "\n")
    log(f"[run] manifest → {manifest_path} / {report_dir / 'manifest.json'} "
        f"in {round(time.time() - t0)}s")
    log_file.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
