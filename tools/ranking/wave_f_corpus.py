#!/usr/bin/env python3
"""PI-05D — Wave F 连续中文 / 对话 / 短句语料工厂（32M ⊂ 96M ⊂ 192M + 互斥辅助分片）。

设计要点（与 Codex Wave F §F1 对齐）：

- **先分后切**：整篇文档 / 完整会话 / 短句母体 + 16-gram bottom-k MinHash
  近重复连通分量是原子；同一簇只进一个分片或层级，绝不拆开。
- **严格嵌套**：每个域按确定性簇序累计选文，32M 是 96M 的前缀，96M 是 192M 的前缀；
  逐文档核验 ``set(32M) ⊆ set(96M) ⊆ set(192M)``。
- **互斥辅助片**：rank_train / edit_extra / replay2 / ood 全部在 192M 之外，
  与 192M、32M、96M 以及 v1 全部 6 个冻结片在文档 id / 会话 id / 精确文本 /
  去标点归一化文本 / 16-gram MinHash 近重复簇上 0 交叉。
- **只读授权排除集**：只读 ``dicts/eval-v2-dev.tsv``、``dicts/eval-v3-dev.tsv``、
  ``edit_dev_v2.tsv``、``phase8_holdout_edit_cases.tsv``、``phase8_val_cases.tsv``。
  本脚本 **没有任何**最终盲测集路径，
  也不读取个人记忆目录。
- **编码边界审计**：读 ``kaggle_tiny_ar_v2_data/vocab.json``，统计 UNK 丢弃率、
  ``\\n`` 与句末标点在词表的存活率，以及换行被丢后造成的无声粘连边界数。

用法::

    python3 tools/ranking/wave_f_corpus.py --stage smoke --smoke-chars 1000000
    python3 tools/ranking/wave_f_corpus.py --stage all
    python3 tools/ranking/wave_f_corpus.py --stage verify

大文件默认写 ``~/.cache/lueying-train/wave_f_data/``，报告写
``/tmp/lueying-pi05d-corpus-out/``。
"""

from __future__ import annotations

import argparse
import array
import collections
import gzip
import hashlib
import io
import itertools
import json
import os
import pickle
import random
import re
import shutil
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib
from pathlib import Path

import numpy as np

# ---------------------------------------------------------------------------
# 路径与常量
# ---------------------------------------------------------------------------

SCRIPT = Path(__file__).resolve()
REPO = SCRIPT.parents[2]
CACHE = Path.home() / ".cache" / "lueying-train"
DEFAULT_BASE = CACHE / "context_corpus_v1"
DEFAULT_OUT = CACHE / "wave_f_data"
DEFAULT_REPORT = Path("/tmp/lueying-pi05d-corpus-out")
DEFAULT_SOURCES = REPO / "tools/ranking/wave_f_sources.json"
DEFAULT_VOCAB = CACHE / "kaggle_tiny_ar_v2_data/vocab.json"

SEED = 20261215
V1_SPLITS = ["lm_train", "lm_val", "natural_oof", "natural_replay",
             "edit_train", "edit_val"]

# 只读授权排除集；绝不加入任何最终盲测集。
AUTHORIZED_DEV_FILES = [
    "dicts/eval-v2-dev.tsv",
    "dicts/eval-v3-dev.tsv",
    str(CACHE / "edit_dev_v2/edit_dev_v2.tsv"),
    str(CACHE / "phase8_v4_full/phase8_holdout_edit_cases.tsv"),
    str(CACHE / "phase8_v3_kd/phase8_val_cases.tsv"),
]

NEAR_DUP_THRESHOLD = 6          # 16 个 bottom-k MinHash 值共享 >=6 ⇒ 近重复
GROUP_PAIR_CAP = 256            # 单值挂的文档超过此数视为公共模板，不两两比
SKETCH_K = 16

# ---------------------------------------------------------------------------
# 清洗规则（与 PI-05B / merge.py 同源；保留中文标点与真实换行）
# ---------------------------------------------------------------------------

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
# 网页导航/登录/版权等 boilerplate：只在开头 300 字内出现时丢弃整篇（避免误杀正文提及）。
BOILER = re.compile(r"登录|注册|当前位置|请输入搜索|网站地图|免责声明|版权声明|"
                    r"联系我们|扫码关注|首页\s*>|上一页|下一页")
NSFW_WORDS = re.compile("裸聊|约炮|开房|嫖|援交|口交|肛交|自慰|阴道|射精|做爱|阴茎|"
                        "阴道炎|性交|操逼|鸡巴|肉棒|色情|成人视频|约啪")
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
HAN_SPACE_HAN = re.compile(r"[\u4e00-\u9fff][ \u3000][\u4e00-\u9fff]")
ALNUM = re.compile(r"[0-9A-Za-z]")

DOMAIN_MIN_HAN = {"writing": 40, "dialog": 12, "short": 8, "ood": 40}
DOMAIN_MIN_LEN = {"writing": 100, "dialog": 40, "short": 8, "ood": 100}
DOMAIN_MAX_LEN = {"writing": 4000, "dialog": 2500, "short": 64, "ood": 4000}


def clean_text(text: str, min_han: int) -> tuple[str | None, str]:
    """硬规则清洗。中文字符、标点、数字、英文和真实换行都保留。"""
    if not isinstance(text, str):
        return None, "not_str"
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
        line = MD_LEAD.sub("", line)
        line = line.strip(" \t\u3000")
        line = MULTI_SPACE.sub(" ", line)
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


# ---------------------------------------------------------------------------
# 指纹 / MinHash
# ---------------------------------------------------------------------------

def shingle_hash(s: str) -> int:
    b = s.encode("utf-8")
    return ((zlib.crc32(b) << 32) ^ zlib.crc32(b + b"\x01")) & 0x7FFF_FFFF_FFFF_FFFF


def bottom_k(text: str, k: int = SKETCH_K, stride: int = 2) -> tuple[int, ...]:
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
    return hashlib.blake2b(NORM_STRIP.sub("", text).encode("utf-8"), digest_size=8).digest()


def sketch_array(sketches: list[tuple[int, ...]]) -> np.ndarray:
    """把不等长 sketch 填成 (N,16) int64；不足的用每行唯一负值补齐，绝不误配。"""
    n = len(sketches)
    out = np.empty((n, SKETCH_K), dtype=np.int64)
    for i, sk in enumerate(sketches):
        m = min(len(sk), SKETCH_K)
        if m:
            out[i, :m] = sk[:m]
        if m < SKETCH_K:
            out[i, m:] = -(i + 1)
    return out


class DSU:
    def __init__(self, n: int) -> None:
        self.parent = list(range(n))

    def find(self, x: int) -> int:
        parent = self.parent
        root = x
        while parent[root] != root:
            root = parent[root]
        while parent[x] != root:
            parent[x], x = root, parent[x]
        return root

    def union(self, a: int, b: int) -> None:
        ra, rb = self.find(a), self.find(b)
        if ra != rb:
            if ra < rb:
                self.parent[rb] = ra
            else:
                self.parent[ra] = rb


def sketch_pairs_np(sk: np.ndarray, cap: int = GROUP_PAIR_CAP
                    ) -> tuple[collections.Counter, int, int]:
    """同一 MinHash 值倒排分桶，返回 (pair_counts, hubs, grouped)。

    只处理共享值 >=2 的对；调用方再按阈值连边。用 numpy 排序，避免 Python
    大列表把 1.5M 文档撑爆内存。
    """
    n, k = sk.shape
    vals = sk.reshape(-1)
    docs = np.repeat(np.arange(n, dtype=np.int32), k)
    order = np.argsort(vals, kind="stable")
    vals = vals[order]
    docs = docs[order]
    starts = np.flatnonzero(np.r_[True, vals[1:] != vals[:-1]])
    ends = np.r_[starts[1:], len(vals)]
    pair: collections.Counter = collections.Counter()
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
        items = docs[st:en].tolist()
        for a in range(len(items)):
            ia = items[a]
            for b in range(a + 1, len(items)):
                ib = items[b]
                pair[(ia, ib) if ia < ib else (ib, ia)] += 1
    return pair, hubs, grouped


# ---------------------------------------------------------------------------
# 快速 16-gram 排除哈希（向量化加权和；只用于 dev/冻结集排除，不用于 MinHash）
# ---------------------------------------------------------------------------

_HASH_RNG = np.random.default_rng(SEED + 7)
_W16 = _HASH_RNG.integers(1, 2**63, size=16, dtype=np.uint64)
_MASK64 = np.uint64(0xFFFF_FFFF_FFFF_FFFF)


def window_hash_np(text: str) -> np.ndarray:
    """返回 text 中所有 16 字符窗口的 64 位加权和哈希（uint64）。"""
    n = len(text)
    if n < 16:
        return np.zeros(0, dtype=np.uint64)
    codes = np.frombuffer(text.encode("utf-32-le"), dtype=np.uint32).astype(np.uint64)
    out = np.empty(n - 15, dtype=np.uint64)
    chunk = 1 << 18
    for start in range(0, n - 15, chunk):
        seg = codes[start:start + chunk + 15]
        win = np.lib.stride_tricks.sliding_window_view(seg, 16)
        h = np.sum(win * _W16, axis=1, dtype=np.uint64)
        take = min(chunk, len(out) - start)
        out[start:start + take] = h[:take]
    return out


def field_window_hashes(s: str) -> list[int]:
    """短字符串的 16-gram 哈希，和 window_hash_np 完全一致。"""
    if len(s) < 16:
        return []
    w = [int(x) for x in _W16]
    out = []
    for i in range(len(s) - 15):
        v = 0
        for j in range(16):
            v += w[j] * ord(s[i + j])
        out.append(v & 0xFFFF_FFFF_FFFF_FFFF)
    return out


# ---------------------------------------------------------------------------
# HTTP / gzip / zstd / parquet
# ---------------------------------------------------------------------------

def http_bytes(url: str, *, timeout: int = 240, tries: int = 6,
               nbytes: int | None = None) -> bytes:
    headers = {"User-Agent": "lueying-wave-f-corpus/1"}
    if nbytes:
        headers["Range"] = f"bytes=0-{nbytes - 1}"
    last: Exception | None = None
    for attempt in range(tries):
        try:
            req = urllib.request.Request(url, headers=headers)
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except urllib.error.HTTPError as exc:
            last = exc
            if exc.code == 416:      # Range 超出文件大小：退化为整取
                headers.pop("Range", None)
            elif exc.code in (429, 503):
                time.sleep(min(60, 8 * (attempt + 1)))
            else:
                time.sleep(min(30, 3 * (attempt + 1)))
        except Exception as exc:  # noqa: BLE001 - 网络抖动重试
            last = exc
            time.sleep(min(45, 4 * (attempt + 1)))
    raise RuntimeError(f"GET failed {url}: {last}")


def gz_prefix_lines(raw: bytes):
    """截断的 gzip 前缀：已经解出的完整行仍然可用（只从流首顺序解）。"""
    dec = zlib.decompressobj(16 + zlib.MAX_WBITS)
    try:
        out = dec.decompress(raw)
    except Exception:  # noqa: BLE001 - 尾部截断正常结束
        out = b""
    for line in out.decode("utf-8", "replace").splitlines():
        yield line


def zstd_lines(raw: bytes):
    """截断的 zstd 前缀也能解出前面完整的行（只从流首顺序解）。"""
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


class HttpRangeFile(io.RawIOBase):
    """给 pyarrow 的最小 HTTP Range 随机读文件对象（不依赖 fsspec/aiohttp）。"""

    def __init__(self, url: str) -> None:
        self.url = url
        self.pos = 0
        req = urllib.request.Request(url, method="HEAD",
                                     headers={"User-Agent": "lueying-wave-f-corpus/1"})
        with urllib.request.urlopen(req, timeout=120) as resp:
            self.size = int(resp.headers.get("Content-Length") or 0)
        if self.size <= 0:
            raise RuntimeError(f"no Content-Length for {url}")
        self._cache: dict[tuple[int, int], bytes] = {}

    def readable(self) -> bool:
        return True

    def seekable(self) -> bool:
        return True

    def tell(self) -> int:
        return self.pos

    def seek(self, off: int, whence: int = 0) -> int:
        if whence == 0:
            self.pos = off
        elif whence == 1:
            self.pos += off
        elif whence == 2:
            self.pos = self.size + off
        return self.pos

    def read(self, n: int = -1) -> bytes:
        if n is None or n < 0:
            n = self.size - self.pos
        n = min(n, self.size - self.pos)
        if n <= 0:
            return b""
        start = self.pos
        end = start + n - 1
        key = (start, end)
        cached = self._cache.get(key)
        if cached is not None:
            return cached
        req = urllib.request.Request(
            self.url, headers={"Range": f"bytes={start}-{end}",
                               "User-Agent": "lueying-wave-f-corpus/1"})
        with urllib.request.urlopen(req, timeout=240) as resp:
            data = resp.read()
        self._cache.clear()
        self._cache[key] = data
        self.pos = start + len(data)
        return data

    def readinto(self, b) -> int:  # type: ignore[override]
        data = self.read(len(b))
        b[:len(data)] = data
        return len(data)


# ---------------------------------------------------------------------------
# 源元数据 / 许可核对
# ---------------------------------------------------------------------------

def hf_dataset_meta(repo: str, timeout: int = 60) -> dict:
    url = f"https://huggingface.co/api/datasets/{repo}"
    try:
        raw = http_bytes(url, timeout=timeout, tries=3)
        data = json.loads(raw)
    except Exception as exc:  # noqa: BLE001
        return {"repo": repo, "error": f"{type(exc).__name__}: {exc}"}
    card = data.get("cardData") or {}
    lic = card.get("license")
    if isinstance(lic, list):
        lic = [str(x) for x in lic]
    return {
        "repo": repo,
        "sha": data.get("sha"),
        "last_modified": data.get("lastModified"),
        "license": lic,
        "tags": data.get("tags", [])[:20],
        "error": None,
    }


def license_ok(meta: dict, expected: str) -> bool:
    if not meta or meta.get("error"):
        return False
    lic = meta.get("license")
    if lic is None:
        return False
    vals = lic if isinstance(lic, list) else [lic]
    return any(str(v).strip().lower() == expected.lower() for v in vals)


# ---------------------------------------------------------------------------
# 排除索引（只读 5 个授权文件）
# ---------------------------------------------------------------------------

def exclusion_fields(raw: str):
    for line in raw.splitlines():
        line = line.strip()
        if len(line) > 2 and line[0] in "[{" and line[-1] in "]}":
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                pass
            else:
                stack = [obj]
                while stack:
                    cur = stack.pop()
                    if isinstance(cur, str):
                        yield cur
                    elif isinstance(cur, dict):
                        stack.extend(cur.values())
                    elif isinstance(cur, (list, tuple)):
                        stack.extend(cur)
                continue
        yield from line.split("\t")


def build_exclusion_index(paths: list[str], log=print) -> dict:
    keys: set[int] = set()
    sentences: set[str] = set()
    files = []
    for rel in paths:
        path = Path(rel) if os.path.isabs(rel) else REPO / rel
        if not path.exists():
            log(f"[exclude] MISSING {path}")
            continue
        raw = path.read_text(encoding="utf-8", errors="replace")
        kept = 0
        for field in exclusion_fields(raw):
            field = field.strip()
            if len(field) < 6 or not HAN.search(field):
                continue
            sentences.add(field)
            kept += 1
            for h in field_window_hashes(field):
                keys.add(h)
        files.append({"path": str(path), "fields_with_han": kept})
    key_arr = np.array(sorted(keys), dtype=np.uint64)
    log(f"[exclude] files={len(files)} 16gram_keys={len(keys)} "
        f"sentence_keys={len(sentences)}")
    return {"keys": keys, "key_arr": key_arr, "sentences": sentences, "files": files}


def exclusion_hit(text: str, idx: dict) -> str:
    arr = idx.get("key_arr")
    if arr is not None and arr.size and len(text) >= 16:
        h = window_hash_np(text)
        if h.size:
            pos = np.searchsorted(arr, h)
            pos = np.clip(pos, 0, arr.size - 1)
            if np.any(arr[pos] == h):
                return "window16"
    sentences = idx.get("sentences")
    if sentences:
        for seg in re.split(r"[。！？；，、\s]+", text):
            if seg and seg in sentences:
                return "sentence"
    return ""


# ---------------------------------------------------------------------------
# v1 冻结片索引
# ---------------------------------------------------------------------------

def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def fat_int(b: bytes) -> int:
    return int.from_bytes(b, "big") & 0xFFFF_FFFF_FFFF_FFFF


def load_v1_index(base: Path, work: Path, log=print) -> dict:
    """读 v1 六片，缓存 doc/conv/text/norm/sketch 与 SHA。"""
    shas = {}
    for split in V1_SPLITS:
        p = base / f"{split}.jsonl.gz"
        if not p.exists():
            raise SystemExit(f"缺少 v1 冻结片 {p}")
        shas[split] = sha256_file(p)
    cache_meta = work / "v1_cache.json"
    cache_npz = work / "v1_cache.npz"
    if cache_meta.exists() and cache_npz.exists():
        try:
            old = json.loads(cache_meta.read_text())
            if old.get("shas") == shas:
                data = np.load(cache_npz, allow_pickle=False)
                doc_ids = json.loads((work / "v1_doc_ids.json").read_text())
                conv_ids = json.loads((work / "v1_conv_ids.json").read_text())
                log(f"[v1] cache hit docs={len(doc_ids)}")
                return {
                    "shas": shas, "doc_ids": doc_ids, "conv_ids": conv_ids,
                    "text_keys": data["text_keys"], "norm_keys": data["norm_keys"],
                    "sk": data["sk"], "splits": old.get("splits", []),
                }
        except Exception as exc:  # noqa: BLE001 - 缓存坏了就重建
            log(f"[v1] cache unusable ({exc}); rebuilding")

    log("[v1] building fingerprint cache from 6 frozen splits")
    doc_ids: list[str] = []
    conv_ids: list[str] = []
    text_keys: list[int] = []
    norm_keys: list[int] = []
    sketches: list[tuple[int, ...]] = []
    splits: list[str] = []
    for split in V1_SPLITS:
        p = base / f"{split}.jsonl.gz"
        with gzip.open(p, "rt", encoding="utf-8") as f:
            for line in f:
                rec = json.loads(line)
                t = rec["text"]
                doc_ids.append(rec["document_id"])
                conv = rec.get("conversation_id")
                if conv:
                    conv_ids.append(conv)
                text_keys.append(text_key(t))
                norm_keys.append(fat_int(norm_key(t)))
                sketches.append(bottom_k(t))
                splits.append(split)
        log(f"  [v1] {split} docs={len(doc_ids)}")
    sk = sketch_array(sketches)
    np.savez_compressed(cache_npz, text_keys=np.asarray(text_keys, dtype=np.uint64),
                        norm_keys=np.asarray(norm_keys, dtype=np.uint64), sk=sk)
    (work / "v1_doc_ids.json").write_text(json.dumps(doc_ids, ensure_ascii=False))
    (work / "v1_conv_ids.json").write_text(json.dumps(sorted(set(conv_ids)), ensure_ascii=False))
    cache_meta.write_text(json.dumps({"shas": shas, "splits": splits}, indent=1))
    log(f"[v1] cache written docs={len(doc_ids)}")
    return {"shas": shas, "doc_ids": doc_ids, "conv_ids": sorted(set(conv_ids)),
            "text_keys": np.asarray(text_keys, dtype=np.uint64),
            "norm_keys": np.asarray(norm_keys, dtype=np.uint64),
            "sk": sk, "splits": splits}


def build_v1_near_index(v1: dict, log=print) -> dict:
    """value -> v1 doc index 列表，用于新文档与 v1 的近重复簇 0 交叉检查。"""
    sk = v1["sk"]
    index: dict[int, array.array] = {}
    for i in range(sk.shape[0]):
        for v in sk[i].tolist():
            if v < 0:
                continue
            arr = index.get(v)
            if arr is None:
                arr = index[v] = array.array("i")
            if len(arr) < 256:
                arr.append(i)
    log(f"[v1] near-dup index values={len(index)}")
    return index


def v1_conflict(sk: tuple[int, ...] | np.ndarray, index: dict) -> bool:
    hits: dict[int, int] = {}
    for v in sk:
        iv = int(v)
        if iv < 0:
            continue
        arr = index.get(iv)
        if not arr:
            continue
        for j in arr:
            hits[j] = hits.get(j, 0) + 1
            if hits[j] >= NEAR_DUP_THRESHOLD:
                return True
    return False


# ---------------------------------------------------------------------------
# 采集池
# ---------------------------------------------------------------------------

class PoolWriter:
    def __init__(self, path: Path, source: str, log=print):
        self.path = path
        self.tmp = path.with_suffix(path.suffix + ".tmp")
        path.parent.mkdir(parents=True, exist_ok=True)
        if self.tmp.exists():
            self.tmp.unlink()
        self.fh = gzip.open(self.tmp, "wt", encoding="utf-8", compresslevel=6)
        self.source = source
        self.log = log
        self.stats = collections.Counter(raw_docs=0, raw_chars=0,
                                         kept_docs=0, kept_chars=0)
        self.t0 = time.time()
        self.samples: list[str] = []

    def add(self, *, document_id: str, conversation_id: str | None, domain: str,
            text: str, license_id: str, parent_id: str | None = None,
            raw_chars: int | None = None) -> bool:
        self.stats["raw_docs"] += 1
        self.stats["raw_chars"] += raw_chars if raw_chars is not None else len(text)
        body, reason = clean_text(text, DOMAIN_MIN_HAN[domain])
        if body is None:
            self.stats["drop_" + reason] += 1
            return False
        body = clip_text(body, DOMAIN_MAX_LEN[domain])
        if body is None:
            self.stats["drop_clip"] += 1
            return False
        if len(body) < DOMAIN_MIN_LEN[domain]:
            self.stats["drop_short"] += 1
            return False
        rec = {"document_id": document_id, "conversation_id": conversation_id,
               "source": self.source, "license": license_id, "domain": domain,
               "text": body}
        if parent_id:
            rec["parent_id"] = parent_id
        self.fh.write(json.dumps(rec, ensure_ascii=False) + "\n")
        self.stats["kept_docs"] += 1
        self.stats["kept_chars"] += len(body)
        if len(self.samples) < 3:
            self.samples.append(body[:240])
        if self.stats["kept_docs"] % 20000 == 0:
            self.log(f"  [{self.source}] kept={self.stats['kept_docs']} "
                     f"{self.stats['kept_chars'] / 1e6:.1f}M "
                     f"{time.time() - self.t0:.0f}s", flush=True)
        return True

    def close(self, keep: bool = True) -> dict:
        self.fh.close()
        if keep:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            os.replace(self.tmp, self.path)
        elif self.tmp.exists():
            self.tmp.unlink()
        return dict(self.stats)


def source_url_industry(cat: str, rank: int) -> str:
    return ("https://huggingface.co/datasets/BAAI/IndustryCorpus/resolve/main/"
            f"IndustryCorpus/zh/{cat}/rank_{rank}.jsonl.gz")


def source_url_zhihu(shard: int) -> str:
    return ("https://huggingface.co/datasets/KrisTHL181/zhihu-qa/resolve/main/"
            f"shards/part-{shard:06d}.jsonl.zst")


def source_url_mc4(shard: int) -> str:
    return ("https://huggingface.co/datasets/allenai/c4/resolve/main/"
            f"multilingual/c4-zh.tfrecord-{shard:05d}-of-01024.json.gz")


def source_url_parquet(repo: str, path: str) -> str:
    q = urllib.parse.quote(path)
    return f"https://huggingface.co/datasets/{repo}/resolve/main/{q}"


def lccc_turns(obj) -> list[str]:
    turns = obj if isinstance(obj, list) else (obj.get("dialog") or [])
    out: list[str] = []
    for turn in turns:
        if not isinstance(turn, str):
            continue
        body = "".join(turn.split())
        if body:
            out.append(body)
    return out


def hf_cached_file(repo: str, filename: str) -> str:
    try:
        from huggingface_hub import hf_hub_download
    except ImportError as exc:  # pragma: no cover
        raise RuntimeError("huggingface_hub is required for cached lccc") from exc
    return hf_hub_download(repo, filename, repo_type="dataset")


# ---------------------------------------------------------------------------
# 各源采集
# ---------------------------------------------------------------------------

def _harvest_v1pool(specs: list[dict], base: Path, pool_dir: Path, log=print) -> dict:
    selected_path = base / "work" / "selected.jsonl"
    pool_path = base / "work" / "pool.jsonl.gz"
    if not selected_path.exists() or not pool_path.exists():
        raise SystemExit("v1pool 需要 context_corpus_v1/work/{selected.jsonl,pool.jsonl.gz}")
    selected: set[str] = set()
    for line in selected_path.open(encoding="utf-8"):
        selected.add(json.loads(line)["document_id"])
    log(f"[v1pool] exclude {len(selected)} selected v1 docs")

    writers: dict[str, PoolWriter] = {}
    caps: dict[str, int] = {}
    source_of: dict[str, str] = {}
    for spec in specs:
        w = PoolWriter(pool_dir / f"{spec['name']}.jsonl.gz", spec["name"], log)
        writers[spec["name"]] = w
        caps[spec["name"]] = int(spec["budget"])
        for sub in spec.get("sub_sources", []):
            source_of[sub] = spec["name"]

    used = collections.Counter()
    skipped = collections.Counter()
    lic_by_src = {
        "zhihu-qa": "odc-by", "industry-zh": "apache-2.0", "lccc": "mit",
        "lccc-short": "mit", "huatuo26m-lite": "apache-2.0",
        "mnbvc-thuhole": "mit", "mnbvc-thuhole-short": "mit",
    }
    domain_by_src = {
        "zhihu-qa": "writing", "industry-zh": "writing", "lccc": "dialog",
        "lccc-short": "short", "huatuo26m-lite": "dialog",
        "mnbvc-thuhole": "dialog", "mnbvc-thuhole-short": "short",
    }
    with gzip.open(pool_path, "rt", encoding="utf-8") as f:
        for line in f:
            rec = json.loads(line)
            src = rec["source"]
            if src not in source_of:
                skipped["source_not_authorized"] += 1
                continue
            if src.startswith("mnbvc-thuhole"):
                skipped["thuhole_privacy"] += 1
                continue
            if rec["document_id"] in selected:
                skipped["v1_selected"] += 1
                continue
            name = source_of[src]
            if writers[name].stats["kept_chars"] >= caps[name]:
                skipped["cap"] += 1
                continue
            domain = domain_by_src.get(src, rec.get("domain", "writing"))
            ok = writers[name].add(
                document_id=rec["document_id"],
                conversation_id=rec.get("conversation_id"),
                domain=domain, text=rec["text"],
                license_id=lic_by_src.get(src, rec.get("license", "")),
                raw_chars=len(rec["text"]))
            if ok:
                used[name] += len(rec["text"])
    out = {}
    for name, w in writers.items():
        stats = w.close(keep=True)
        out[name] = {"stats": stats, "skipped": dict(skipped)}
        log(f"[v1pool] {name} {stats}")
    return out


def _harvest_lccc(spec: dict, pool_dir: Path, dialog_budget: int, short_budget: int,
                  log=print) -> dict:
    path = hf_cached_file(spec["repo"], "lccc_base_train.jsonl.gz")
    dw = PoolWriter(pool_dir / "lccc-dialog.jsonl.gz", "lccc", log)
    sw = PoolWriter(pool_dir / "lccc-short.jsonl.gz", "lccc-short", log)
    start = int(spec.get("start_index", 0))
    scanned = 0
    try:
        with gzip.open(path, "rt", encoding="utf-8", errors="replace") as f:
            for idx, line in enumerate(f):
                if idx < start:
                    continue
                scanned += 1
                if (dw.stats["kept_chars"] >= dialog_budget
                        and sw.stats["kept_chars"] >= short_budget):
                    break
                if idx % 5 != 4 and dw.stats["kept_chars"] >= dialog_budget:
                    continue
                if idx % 5 == 4 and sw.stats["kept_chars"] >= short_budget:
                    continue
                try:
                    obj = json.loads(line)
                except json.JSONDecodeError:
                    continue
                turns = lccc_turns(obj)
                if not turns:
                    continue
                if idx % 5 == 4:
                    for j, turn in enumerate(turns):
                        if sw.stats["kept_chars"] >= short_budget:
                            break
                        if 8 <= len(turn) <= 64:
                            sw.add(document_id=f"lccc2-short:{idx}:{j}",
                                   conversation_id=f"lccc2:{idx}",
                                   domain="short", text=turn, license_id="mit",
                                   parent_id=f"lccc2:{idx}", raw_chars=len(turn))
                else:
                    if dw.stats["kept_chars"] >= dialog_budget or len(turns) < 2:
                        continue
                    text = "\n".join(turns)
                    dw.add(document_id=f"lccc2:{idx}",
                           conversation_id=f"lccc2:{idx}", domain="dialog",
                           text=text, license_id="mit", raw_chars=len(text))
    finally:
        ds = dw.close(keep=True)
        ss = sw.close(keep=True)
    log(f"[lccc] scanned={scanned} dialog={ds} short={ss}")
    return {"lccc-dialog": {"stats": ds, "scanned": scanned, "start_index": start},
            "lccc-short": {"stats": ss, "scanned": scanned, "start_index": start}}


def _harvest_industry(spec: dict, pool_dir: Path, log=print) -> dict:
    w = PoolWriter(pool_dir / f"{spec['name']}.jsonl.gz", spec["name"], log)
    nbytes = int(spec.get("prefix_bytes", 5 << 20))
    budget = int(spec["budget"])
    fetched = 0
    for cat, rank in spec["picks"]:
        if w.stats["kept_chars"] >= budget:
            break
        url = source_url_industry(cat, rank)
        try:
            raw = http_bytes(url, nbytes=nbytes, timeout=300)
        except Exception as exc:  # noqa: BLE001
            log(f"  [industry] skip {cat}/{rank}: {exc}")
            continue
        fetched += len(raw)
        kept_before = w.stats["kept_chars"]
        for line in gz_prefix_lines(raw):
            if w.stats["kept_chars"] >= budget:
                break
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("text") or row.get("content") or ""
            if not isinstance(text, str) or len(text) < 80:
                continue
            doc_id = (f"industry2:{cat}:{rank}:" +
                      hashlib.blake2b(text[:200].encode(), digest_size=8).hexdigest())
            w.add(document_id=doc_id, conversation_id=None, domain="writing",
                  text=text, license_id=spec["license"], raw_chars=len(text))
        log(f"  [industry] {cat}/{rank} kept_delta="
            f"{(w.stats['kept_chars'] - kept_before) / 1e6:.1f}M "
            f"total={w.stats['kept_chars'] / 1e6:.1f}M", flush=True)
    return {"stats": w.close(keep=True), "fetched_bytes": fetched,
            "url": spec["url"], "license": spec["license"]}


def _harvest_zhihu(spec: dict, pool_dir: Path, log=print) -> dict:
    w = PoolWriter(pool_dir / f"{spec['name']}.jsonl.gz", spec["name"], log)
    nbytes = int(spec.get("prefix_bytes", 8 << 20))
    budget = int(spec["budget"])
    fetched = 0
    for shard in spec["shards"]:
        if w.stats["kept_chars"] >= budget:
            break
        url = source_url_zhihu(shard)
        try:
            raw = http_bytes(url, nbytes=nbytes, timeout=300)
        except Exception as exc:  # noqa: BLE001
            log(f"  [zhihu] skip shard {shard}: {exc}")
            continue
        fetched += len(raw)
        before = w.stats["kept_chars"]
        for line in zstd_lines(raw):
            if w.stats["kept_chars"] >= budget:
                break
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("content") or row.get("text") or ""
            if not isinstance(text, str) or len(text) < 80:
                continue
            doc_id = ("zhihu2:" + str(row.get("id") or row.get("answer_id")
                                      or hashlib.blake2b(line.encode(), digest_size=8).hexdigest()))
            w.add(document_id=doc_id, conversation_id=None, domain="writing",
                  text=text, license_id=spec["license"], raw_chars=len(text))
        log(f"  [zhihu] shard={shard} kept_delta="
            f"{(w.stats['kept_chars'] - before) / 1e6:.1f}M "
            f"total={w.stats['kept_chars'] / 1e6:.1f}M", flush=True)
    return {"stats": w.close(keep=True), "fetched_bytes": fetched,
            "url": spec["url"], "license": spec["license"]}


def _harvest_mc4(spec: dict, pool_dir: Path, log=print) -> dict:
    w = PoolWriter(pool_dir / f"{spec['name']}.jsonl.gz", spec["name"], log)
    nbytes = int(spec.get("prefix_bytes", 3 << 20))
    budget = int(spec["budget"])
    fetched = 0
    for shard in spec["shards"]:
        if w.stats["kept_chars"] >= budget:
            break
        url = source_url_mc4(shard)
        try:
            raw = http_bytes(url, nbytes=nbytes, timeout=300)
        except Exception as exc:  # noqa: BLE001
            log(f"  [mc4] skip shard {shard}: {exc}")
            continue
        fetched += len(raw)
        before = w.stats["kept_chars"]
        for line in gz_prefix_lines(raw):
            if w.stats["kept_chars"] >= budget:
                break
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("text") or ""
            if not isinstance(text, str) or len(text) < 100:
                continue
            if BOILER.search(text[:300]):
                w.stats["drop_boilerplate"] += 1
                continue
            doc_id = ("mc4:" + str(shard) + ":" +
                      hashlib.blake2b(text[:200].encode(), digest_size=8).hexdigest())
            w.add(document_id=doc_id, conversation_id=None, domain="writing",
                  text=text, license_id=spec["license"], raw_chars=len(text))
        log(f"  [mc4] shard={shard} kept_delta="
            f"{(w.stats['kept_chars'] - before) / 1e6:.1f}M "
            f"total={w.stats['kept_chars'] / 1e6:.1f}M", flush=True)
    return {"stats": w.close(keep=True), "fetched_bytes": fetched,
            "url": spec["url"], "license": spec["license"]}


def _split_sentences(text: str) -> list[str]:
    """把真实长文切成真实句子/段落片段；不拼接、不改写。"""
    parts = re.split(r"(?<=[。！？!?…；;])|\n", text)
    out = []
    for part in parts:
        p = part.strip(" \t\u3000")
        p = MULTI_SPACE.sub(" ", p)
        if 8 <= len(p) <= 64:
            out.append(p)
    return out


def _harvest_industry_short(spec: dict, pool_dir: Path, log=print) -> dict:
    w = PoolWriter(pool_dir / f"{spec['name']}.jsonl.gz", spec["name"], log)
    nbytes = int(spec.get("prefix_bytes", 5 << 20))
    budget = int(spec["budget"])
    fetched = 0
    for cat, rank in spec["picks"]:
        if w.stats["kept_chars"] >= budget:
            break
        url = source_url_industry(cat, rank)
        try:
            raw = http_bytes(url, nbytes=nbytes, timeout=300)
        except Exception as exc:  # noqa: BLE001
            log(f"  [industry-short] skip {cat}/{rank}: {exc}")
            continue
        fetched += len(raw)
        before = w.stats["kept_chars"]
        for line in gz_prefix_lines(raw):
            if w.stats["kept_chars"] >= budget:
                break
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            text = row.get("text") or ""
            if not isinstance(text, str) or len(text) < 100:
                continue
            body, reason = clean_text(text, DOMAIN_MIN_HAN["writing"])
            if body is None:
                continue
            body = clip_text(body, DOMAIN_MAX_LEN["writing"])
            if body is None:
                continue
            parent = (f"industry-short:{cat}:{rank}:" +
                      hashlib.blake2b(body[:200].encode(), digest_size=8).hexdigest())
            for k, sent in enumerate(_split_sentences(body)[:40]):
                if w.stats["kept_chars"] >= budget:
                    break
                if HAN.search(sent) and len(HAN.findall(sent)) >= 8:
                    w.add(document_id=f"{parent}:s{k}", conversation_id=parent,
                          domain="short", text=sent, license_id=spec["license"],
                          parent_id=parent, raw_chars=len(sent))
        log(f"  [industry-short] {cat}/{rank} kept_delta="
            f"{(w.stats['kept_chars'] - before) / 1e6:.1f}M "
            f"total={w.stats['kept_chars'] / 1e6:.1f}M", flush=True)
    return {"stats": w.close(keep=True), "fetched_bytes": fetched,
            "url": spec["url"], "license": spec["license"]}


def _harvest_parquet(spec: dict, pool_dir: Path, log=print) -> dict:
    import pyarrow.parquet as pq

    w = PoolWriter(pool_dir / f"{spec['name']}.jsonl.gz", spec["name"], log)
    budget = int(spec["budget"])
    url = source_url_parquet(spec["repo"], spec["parquet"])
    f = HttpRangeFile(url)
    pf = pq.ParquetFile(f)
    log(f"  [{spec['name']}] rows={pf.metadata.num_rows} rgs={pf.metadata.num_row_groups}")
    fetched_groups = 0
    for rg in spec["row_groups"]:
        if w.stats["kept_chars"] >= budget:
            break
        if rg >= pf.metadata.num_row_groups:
            continue
        try:
            tbl = pf.read_row_group(rg, columns=["text"])
        except Exception as exc:  # noqa: BLE001
            log(f"  [{spec['name']}] skip rg {rg}: {exc}")
            continue
        fetched_groups += 1
        before = w.stats["kept_chars"]
        for row in tbl.to_pylist():
            if w.stats["kept_chars"] >= budget:
                break
            text = row.get("text") or ""
            if not isinstance(text, str) or len(text) < 100:
                continue
            if spec.get("domain") == "writing" and BOILER.search(text[:300]):
                w.stats["drop_boilerplate"] += 1
                continue
            if spec.get("domain") == "ood":
                trad = len(TRAD_RE.findall(text[:4000]))
                if trad:
                    simp = len(SIMP_RE.findall(text[:4000]))
                    if trad / max(1, trad + simp) > 0.05:
                        w.stats["drop_traditional"] += 1
                        continue
            dh = hashlib.blake2b(text[:200].encode(), digest_size=8).hexdigest()
            doc_id = f"{spec['name']}:{rg}:{dh}"
            domain = spec["domain"]
            w.add(document_id=doc_id, conversation_id=None, domain=domain,
                  text=text, license_id=spec["license"], raw_chars=len(text))
        log(f"  [{spec['name']}] rg={rg} kept_delta="
            f"{(w.stats['kept_chars'] - before) / 1e6:.1f}M "
            f"total={w.stats['kept_chars'] / 1e6:.1f}M", flush=True)
    return {"stats": w.close(keep=True), "fetched_row_groups": fetched_groups,
            "url": spec["url"], "license": spec["license"]}


# ---------------------------------------------------------------------------
# 采集主流程
# ---------------------------------------------------------------------------

def harvest(sources: list[dict], out: Path, log=print, budget_scale: float = 1.0,
            smoke_chars: int | None = None) -> dict:
    pool_dir = out / "work" / "pool"
    pool_dir.mkdir(parents=True, exist_ok=True)
    state_path = out / "work" / "state.json"
    state = {}
    if state_path.exists():
        try:
            state = json.loads(state_path.read_text())
        except Exception:  # noqa: BLE001
            state = {}
    done = state.setdefault("sources", {})
    t0 = time.time()

    def scaled(spec: dict, key: str = "budget") -> int:
        b = int(spec.get(key, 0))
        if smoke_chars is not None:
            # 冒烟：每个源最多 ~120k 字，多源合计约 1M+
            return min(b, max(20000, smoke_chars // max(1, len(sources))))
        return int(b * budget_scale)

    # 1) v1pool 先做（本地、免费）
    v1_specs = [s for s in sources if s["kind"] == "v1pool"]
    if v1_specs:
        adjusted = []
        for s in v1_specs:
            s2 = dict(s)
            s2["budget"] = scaled(s)
            adjusted.append(s2)
        if not done.get("v1pool"):
            try:
                res = _harvest_v1pool(adjusted, DEFAULT_BASE, pool_dir, log)
                done["v1pool"] = {"done": True, "result": res,
                                  "seconds": round(time.time() - t0)}
                state_path.write_text(json.dumps(state, ensure_ascii=False, indent=1))
            except Exception as exc:  # noqa: BLE001
                log(f"[v1pool] FAILED {type(exc).__name__}: {exc}")
                done["v1pool"] = {"done": False, "error": str(exc)}
        else:
            log("[v1pool] state says done; skip")

    # 2) LCCC 本地文件（对话 + 短句一起扫）
    lccc_specs = [s for s in sources if s["kind"] == "lccc"]
    for spec in lccc_specs:
        name = spec["name"]
        if done.get(name, {}).get("done"):
            log(f"[lccc] state says done; skip")
            continue
        try:
            db = scaled(spec, "budget")
            sb = scaled(spec, "budget_short")
            res = _harvest_lccc(spec, pool_dir, db, sb, log)
            done[name] = {"done": True, "result": res,
                          "seconds": round(time.time() - t0)}
            state_path.write_text(json.dumps(state, ensure_ascii=False, indent=1))
        except Exception as exc:  # noqa: BLE001
            log(f"[lccc] FAILED {type(exc).__name__}: {exc}")
            done[name] = {"done": False, "error": str(exc)}

    # 3) 网络源：按 JSON 顺序
    handlers = {
        "industry_gz": _harvest_industry,
        "zhihu_zst": _harvest_zhihu,
        "mc4_gz": _harvest_mc4,
        "industry_short_gz": _harvest_industry_short,
        "hf_parquet": _harvest_parquet,
    }
    meta_cache: dict[str, dict] = {}
    meta_path = out / "work" / "source_meta.json"
    if meta_path.exists():
        try:
            meta_cache = json.loads(meta_path.read_text())
        except Exception:  # noqa: BLE001
            meta_cache = {}
    for spec in sources:
        kind = spec["kind"]
        if kind in ("v1pool", "lccc"):
            continue
        name = spec["name"]
        if done.get(name, {}).get("done"):
            log(f"[{name}] state says done; skip")
            continue
        repo = spec.get("repo", "")
        expected = spec.get("license", "")
        if repo and not repo.startswith("context_corpus_v1"):
            meta = meta_cache.get(repo)
            if meta is None:
                meta = hf_dataset_meta(repo)
                meta_cache[repo] = meta
                meta_path.write_text(json.dumps(meta_cache, ensure_ascii=False, indent=1))
            if meta.get("error") or not license_ok(meta, expected):
                msg = (f"license unverified: card={meta.get('license')} "
                       f"expected={expected} error={meta.get('error')}")
                log(f"[{name}] SKIP {msg}")
                done[name] = {"done": False, "skipped": True, "reason": msg,
                              "meta": meta}
                state_path.write_text(json.dumps(state, ensure_ascii=False, indent=1))
                continue
        spec2 = dict(spec)
        spec2["budget"] = scaled(spec)
        if kind == "lccc":  # not reached
            continue
        try:
            res = handlers[kind](spec2, pool_dir, log)
            done[name] = {"done": True, "result": res,
                          "seconds": round(time.time() - t0),
                          "meta": meta_cache.get(repo, {})}
            state_path.write_text(json.dumps(state, ensure_ascii=False, indent=1))
        except Exception as exc:  # noqa: BLE001
            log(f"[{name}] FAILED {type(exc).__name__}: {exc}")
            done[name] = {"done": False, "error": f"{type(exc).__name__}: {exc}"}
            state_path.write_text(json.dumps(state, ensure_ascii=False, indent=1))

    # 汇总实际 pool
    summary = {}
    for p in sorted(pool_dir.glob("*.jsonl.gz")):
        summary[p.stem] = {"path": str(p), "bytes": p.stat().st_size}
    state["pool"] = summary
    state["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%S")
    state["seconds"] = round(time.time() - t0)
    state_path.write_text(json.dumps(state, ensure_ascii=False, indent=1))
    return state


# ---------------------------------------------------------------------------
# build
# ---------------------------------------------------------------------------

def load_pool(pool_dir: Path):
    files = sorted(pool_dir.glob("*.jsonl.gz"))
    if not files:
        raise SystemExit(f"没有 pool 分片：{pool_dir}")
    for p in files:
        with gzip.open(p, "rt", encoding="utf-8") as f:
            for line in f:
                yield json.loads(line)


def build_candidates(out: Path, alloc: dict, log=print) -> dict:
    """过滤 + 去重 + 近重复聚类 + 嵌套/互斥分配。"""
    work = out / "work"
    pool_dir = work / "pool"
    excl = build_exclusion_index(AUTHORIZED_DEV_FILES, log=log)
    v1 = load_v1_index(DEFAULT_BASE, work, log=log)
    v1_doc = set(v1["doc_ids"])
    v1_conv = set(v1["conv_ids"])
    v1_text = set(int(x) for x in v1["text_keys"].tolist())
    v1_norm = set(int(x) for x in v1["norm_keys"].tolist())
    v1_near = build_v1_near_index(v1, log=log)

    metas: list[dict] = []
    sk_flat = array.array("q")
    seen_doc: set[str] = set()
    seen_text: set[int] = set()
    seen_norm: set[int] = set()
    drops = collections.Counter()
    t0 = time.time()
    for rec in load_pool(pool_dir):
        doc = rec["document_id"]
        conv = rec.get("conversation_id")
        text = rec["text"]
        if doc in seen_doc or doc in v1_doc:
            drops["dup_or_v1_doc_id"] += 1
            continue
        seen_doc.add(doc)
        if conv and conv in v1_conv:
            drops["conv_v1"] += 1
            continue
        hit = exclusion_hit(text, excl)
        if hit:
            drops["exclude_" + hit] += 1
            continue
        tk = text_key(text)
        if tk in v1_text:
            drops["v1_exact_text"] += 1
            continue
        if tk in seen_text:
            drops["dup_exact"] += 1
            continue
        seen_text.add(tk)
        nk = fat_int(norm_key(text))
        if nk in v1_norm:
            drops["v1_norm_text"] += 1
            continue
        if nk in seen_norm:
            drops["dup_normalized"] += 1
            continue
        seen_norm.add(nk)
        sk = bottom_k(text)
        if v1_near and v1_conflict(sk, v1_near):
            drops["v1_near_dup"] += 1
            continue
        metas.append({
            "document_id": doc,
            "conversation_id": sys.intern(conv) if conv else None,
            "source": sys.intern(rec["source"]),
            "license": sys.intern(rec["license"]),
            "domain": sys.intern(rec["domain"]), "n": len(text), "key": tk,
            "parent_id": sys.intern(rec["parent_id"]) if rec.get("parent_id") else None,
        })
        row = len(metas) - 1
        m = min(len(sk), SKETCH_K)
        sk_flat.extend(sk[:m])
        for _ in range(m, SKETCH_K):
            sk_flat.append(-(row + 1))
        if len(metas) % 100000 == 0:
            log(f"  [candidates] {len(metas)} kept "
                f"({sum(m['n'] for m in metas) / 1e6:.1f}M chars) "
                f"{time.time() - t0:.0f}s", flush=True)
    log(f"[build] candidates={len(metas)} drops={dict(drops)} "
        f"chars={sum(m['n'] for m in metas) / 1e6:.1f}M")
    if not metas:
        raise SystemExit("candidates empty")
    # 过滤阶段的大索引不再需要；先释放，给聚类/修复留内存。
    del v1_near, v1_text, v1_norm, v1_doc, v1_conv, seen_text, seen_norm, seen_doc
    del v1

    sk = np.frombuffer(sk_flat, dtype=np.int64).reshape(-1, SKETCH_K)
    # 同一短句母体的所有片段强制同簇
    dsu = DSU(len(metas))
    hint_first: dict[str, int] = {}
    for i, m in enumerate(metas):
        h = m.get("parent_id") or m.get("conversation_id")
        if h:
            j = hint_first.setdefault(h, i)
            if j != i:
                dsu.union(i, j)
    log("[build] MinHash pairs")
    pair, hubs, grouped = sketch_pairs_np(sk)
    linked = 0
    for (ia, ib), shared in pair.items():
        if shared >= NEAR_DUP_THRESHOLD:
            dsu.union(ia, ib)
            linked += 1
    n = len(metas)
    roots = np.empty(n, dtype=np.int64)
    for i in range(n):
        roots[i] = dsu.find(i)
    order = np.argsort(roots, kind="stable")
    sorted_roots = roots[order]
    starts = np.flatnonzero(np.r_[True, sorted_roots[1:] != sorted_roots[:-1]])
    ends = np.r_[starts[1:], n]
    C = len(starts)
    cl_key = np.empty(C, dtype=np.uint64)
    cl_w = np.zeros(C, dtype=np.int64)
    cl_d = np.zeros(C, dtype=np.int64)
    cl_s = np.zeros(C, dtype=np.int64)
    cl_o = np.zeros(C, dtype=np.int64)
    for c in range(C):
        key = None
        w = d = sh = o = 0
        for i in order[starts[c]:ends[c]].tolist():
            m = metas[i]
            nn = m["n"]
            dom = m["domain"]
            if dom == "writing":
                w += nn
            elif dom == "dialog":
                d += nn
            elif dom == "short":
                sh += nn
            elif dom == "ood":
                o += nn
            k = m["key"]
            if key is None or k < key:
                key = k
        cl_key[c] = key if key is not None else 0
        cl_w[c] = w
        cl_d[c] = d
        cl_s[c] = sh
        cl_o[c] = o
    log(f"[build] clusters={C} minhash_links={linked} hubs={hubs} "
        f"grouped={grouped} pairs={len(pair)}")

    # 域配额（由 main 传入，含 CLI 覆盖的 sizes/extra sizes）
    sizes = alloc["sizes"]
    core_share = alloc["core_share"]
    tier_names = ["t32", "t96", "t192"]
    # 关键：96M/192M 是累计文件；分配时 t96/t192 只拿「增量」，
    # 否则 32+96+192 三个 bucket 会变成 336M。t32=32, t96=64, t192=96。
    incremental = [sizes[0], sizes[1] - sizes[0], sizes[2] - sizes[1]]
    tier_total = {name: size for name, size in zip(tier_names, incremental)}
    quotas: dict[str, dict[str, int]] = {}
    for name in tier_names:
        quotas[name] = {d: int(round(tier_total[name] * core_share[d])) for d in core_share}
    extra_quotas: dict[str, dict[str, int]] = {}
    for name, share in alloc["extras"].items():
        total = int(alloc["extra_sizes"][name])
        extra_quotas[name] = {d: int(round(total * v)) for d, v in share.items()}
    if alloc["ood_size"]:
        extra_quotas["ood"] = {"ood": int(alloc["ood_size"])}

    # 先分 OOD（保证与训练完全互斥），再分核心三层与辅助片。
    # 用紧凑 numpy 数组表示簇，避免几百万个小 dict 把内存打爆。
    bucket_names = tier_names + ["rank_train", "edit_extra", "replay2", "ood"]
    bucket_id = {b: i for i, b in enumerate(bucket_names)}
    assign_bucket = np.full(C, -1, dtype=np.int8)
    used_mask = np.zeros(C, dtype=bool)
    used: dict[str, collections.Counter] = {b: collections.Counter() for b in bucket_names}

    def take(c: int, bucket: str) -> None:
        assign_bucket[c] = bucket_id[bucket]
        used_mask[c] = True
        used[bucket]["writing"] += int(cl_w[c])
        used[bucket]["dialog"] += int(cl_d[c])
        used[bucket]["short"] += int(cl_s[c])
        used[bucket]["ood"] += int(cl_o[c])

    by_key = np.argsort(cl_key, kind="stable")
    if "ood" in extra_quotas:
        quota = extra_quotas["ood"]["ood"]
        for c in by_key.tolist():
            if used["ood"]["ood"] >= quota:
                break
            if cl_o[c] > 0:
                take(c, "ood")

    domain_arrays = {"writing": cl_w, "dialog": cl_d, "short": cl_s}
    domain_order = ["writing", "dialog", "short"]
    bucket_order = tier_names + ["rank_train", "edit_extra", "replay2"]
    for domain in domain_order:
        arr = domain_arrays[domain]
        active = (arr > 0) & (~used_mask)
        cand = by_key[active[by_key]]
        pos = 0
        for bucket in bucket_order:
            qmap = quotas.get(bucket) or extra_quotas.get(bucket) or {}
            goal = qmap.get(domain, 0)
            if goal <= 0:
                continue
            while used[bucket][domain] < goal and pos < len(cand):
                c = int(cand[pos])
                pos += 1
                if used_mask[c]:
                    continue
                take(c, bucket)
            if used[bucket][domain] < goal:
                log(f"[build] shortfall {bucket}/{domain}: "
                    f"{used[bucket][domain]} / {goal}")
    log("[build] allocation " + json.dumps(
        {b: {k: v for k, v in used[b].items() if v} for b in bucket_names},
        ensure_ascii=False))

    # ---- 近重复修复：在「已选文档」集合上重算簇 ----
    # build 阶段为了性能对 >256 文档的公共 shingle 跳过两两比对；当选中的文档
    # 变少时，同一个 shingle 可能不再算 hub，verify 会重新看到跨 bucket 的
    # >=6 共享。这里在最终选中集合上重算一次，把任何跨 bucket 的近重复簇
    # 合并到同一个 bucket，保证下游 verify 的 0 冲突。
    idx_parts = []
    b_parts = []
    for c in range(C):
        bi = int(assign_bucket[c])
        if bi < 0:
            continue
        seg = order[starts[c]:ends[c]]
        idx_parts.append(seg)
        b_parts.append(np.full(len(seg), bi, dtype=np.int8))
    if idx_parts:
        sel_idx = np.concatenate(idx_parts)
        sel_bucket = np.concatenate(b_parts)
    else:
        sel_idx = np.zeros(0, dtype=np.int64)
        sel_bucket = np.zeros(0, dtype=np.int8)
    del idx_parts, b_parts, order, starts, ends, roots
    sel_sk = np.ascontiguousarray(sk[sel_idx])
    del sk, sk_flat
    pair2, hubs2, grouped2 = sketch_pairs_np(sel_sk)
    dsu2 = DSU(len(sel_idx))
    links2 = 0
    for (ia, ib), shared in pair2.items():
        if shared >= NEAR_DUP_THRESHOLD:
            dsu2.union(int(ia), int(ib))
            links2 += 1
    roots2 = np.empty(len(sel_idx), dtype=np.int64)
    for k in range(len(sel_idx)):
        roots2[k] = dsu2.find(k)
    ord2 = np.argsort(roots2, kind="stable")
    sroots = roots2[ord2]
    st2 = np.flatnonzero(np.r_[True, sroots[1:] != sroots[:-1]])
    en2 = np.r_[st2[1:], len(sel_idx)]
    repair_groups = 0
    repair_docs = 0
    for a, b in zip(st2.tolist(), en2.tolist()):
        if b - a < 2:
            continue
        members = ord2[a:b]
        bvals = sel_bucket[members]
        if int(bvals.min()) == int(bvals.max()):
            continue
        buckets = {bucket_names[int(x)] for x in np.unique(bvals).tolist()}
        if "ood" in buckets:
            target = "ood"          # OOD 永远保持独立，宁可少几篇训练文档
        else:
            core = [t for t in tier_names if t in buckets]
            if core:
                target = core[0]    # 最低层级优先，保持 32 ⊂ 96 ⊂ 192
            else:
                target = next(t for t in ["rank_train", "edit_extra", "replay2"]
                              if t in buckets)
        tid = bucket_id[target]
        sel_bucket[members] = tid
        repair_groups += 1
        repair_docs += int(np.sum(bvals != tid))
    log(f"[build] near-dup repair groups={repair_groups} moved={repair_docs} "
        f"links={links2} hubs={hubs2}")
    del sel_sk, pair2, dsu2, roots2, ord2, sroots, st2, en2

    # 修复后重新统计实际用量
    used = {b: collections.Counter() for b in bucket_names}
    for k, i in enumerate(sel_idx.tolist()):
        m = metas[i]
        used[bucket_names[int(sel_bucket[k])]][m["domain"]] += m["n"]

    # 落盘选择
    sel_path = work / "selected.jsonl"
    selected_docs = len(sel_idx)
    with sel_path.open("w", encoding="utf-8") as f:
        for k, i in enumerate(sel_idx.tolist()):
            m = metas[i]
            f.write(json.dumps({
                "document_id": m["document_id"],
                "bucket": bucket_names[int(sel_bucket[k])],
                "domain": m["domain"], "source": m["source"],
                "n": m["n"], "key": m["key"],
            }, ensure_ascii=False) + "\n")
    log(f"[build] selected {selected_docs} docs -> {sel_path}")

    return {
        "drops": dict(drops), "candidates": len(metas),
        "candidate_chars": sum(m["n"] for m in metas),
        "selected_docs": selected_docs,
        "clusters_n": C, "minhash_links": linked,
        "template_hubs": hubs, "pairs": len(pair),
        "repair_groups": repair_groups, "repair_docs_moved": repair_docs,
        "repair_links": links2, "repair_hubs": hubs2,
        "used": {b: {k: v for k, v in used[b].items() if v} for b in bucket_names},
        "quotas": quotas, "extra_quotas": extra_quotas,
        "seconds": round(time.time() - t0),
    }


def load_allocation() -> dict:
    return json.loads((DEFAULT_SOURCES).read_text())["allocation"]


OUTPUTS = {
    "t32": [("32m", "lm_train.jsonl.gz", "lm_train")],
    "t96": [("96m", "lm_train.jsonl.gz", "lm_train")],
    "t192": [("192m", "lm_train.jsonl.gz", "lm_train")],
    "rank_train": [("", "rank_train.jsonl.gz", "rank_train")],
    "edit_extra": [("", "edit_extra.jsonl.gz", "edit_extra")],
    "replay2": [("", "replay2.jsonl.gz", "replay2")],
    "ood": [("", "ood.jsonl.gz", "ood")],
}


def write_outputs(out: Path, build: dict, log=print) -> dict:
    work = out / "work"
    sel_path = work / "selected.jsonl"
    sel: dict[str, str] = {}
    for line in sel_path.open(encoding="utf-8"):
        rec = json.loads(line)
        sel[rec["document_id"]] = rec["bucket"]
    # bucket -> 所有要写入的输出文件
    bucket_out: dict[str, list[tuple[Path, str]]] = {}
    for bucket, items in OUTPUTS.items():
        files = []
        for subdir, fname, split in items:
            p = (out / subdir / fname) if subdir else (out / fname)
            files.append((p, split))
        bucket_out[bucket] = files
    # tier 包含关系：t32 进 t32/t96/t192，t96 进 t96/t192，t192 只进 t192
    tier_chain = {"t32": ["t32", "t96", "t192"],
                  "t96": ["t96", "t192"],
                  "t192": ["t192"]}
    handles: dict[Path, gzip.GzipFile] = {}
    written: dict[Path, set[str]] = collections.defaultdict(set)
    counters: dict[Path, collections.Counter] = collections.defaultdict(collections.Counter)
    chars: dict[Path, collections.Counter] = collections.defaultdict(collections.Counter)
    src_docs: dict[Path, collections.Counter] = collections.defaultdict(collections.Counter)
    src_chars: dict[Path, collections.Counter] = collections.defaultdict(collections.Counter)
    try:
        for bucket, files in bucket_out.items():
            for p, split in files:
                p.parent.mkdir(parents=True, exist_ok=True)
                handles[p] = gzip.open(p, "wt", encoding="utf-8", compresslevel=6)
        for rec in load_pool(work / "pool"):
            doc = rec["document_id"]
            bucket = sel.get(doc)
            if not bucket:
                continue
            targets = []
            if bucket in tier_chain:
                for b in tier_chain[bucket]:
                    targets.extend(bucket_out[b])
            else:
                targets.extend(bucket_out[bucket])
            for p, split in targets:
                if doc in written[p]:
                    continue
                written[p].add(doc)
                out_rec = {"document_id": doc,
                           "conversation_id": rec.get("conversation_id"),
                           "source": rec["source"], "license": rec["license"],
                           "domain": rec["domain"], "text": rec["text"],
                           "char_len": len(rec["text"]), "split": split}
                handles[p].write(json.dumps(out_rec, ensure_ascii=False) + "\n")
                counters[p][rec["domain"]] += 1
                chars[p][rec["domain"]] += len(rec["text"])
                src_docs[p][rec["source"]] += 1
                src_chars[p][rec["source"]] += len(rec["text"])
    finally:
        for h in handles.values():
            h.close()
    result = {}
    for p in sorted(handles):
        result[str(p.relative_to(out))] = {
            "docs": sum(counters[p].values()),
            "chars_by_domain": dict(chars[p]),
            "chars_by_source": dict(src_chars[p]),
            "by_source": dict(src_docs[p]),
            "chars": sum(chars[p].values()),
            "bytes": p.stat().st_size,
            "sha256": sha256_file(p),
        }
    log("[write] " + json.dumps(result, ensure_ascii=False))
    return result


# ---------------------------------------------------------------------------
# 编码边界审计
# ---------------------------------------------------------------------------

BOUNDARY_PUNCT = set("。！？!?…；;，,、：:")


def load_vocab(path: Path) -> list[str]:
    vocab = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(vocab, list) or not vocab:
        raise SystemExit(f"vocab 不是非空 list: {path}")
    return vocab


def audit_boundaries(docs, vocab: list[str], max_docs: int | None = None) -> dict:
    vset = set(vocab)
    puncts = list("，。！？；：、…—\"'“”‘’（）《》【】")
    st = {
        "docs": 0, "chars": 0, "unk_chars": 0, "encoded_chars": 0,
        "newlines": 0, "newline_boundaries_kept": 0, "silent_joins": 0,
        "docs_with_newline": 0, "docs_with_silent_join": 0,
        "punct_counts": collections.Counter(),
        "punct_in_vocab": {p: p in vset for p in puncts},
        "newline_in_vocab": "\n" in vset,
        "space_in_vocab": " " in vset,
        "by_domain": collections.defaultdict(lambda: collections.Counter()),
    }
    for rec in docs:
        if max_docs is not None and st["docs"] >= max_docs:
            break
        text = rec["text"]
        domain = rec["domain"]
        st["docs"] += 1
        st["chars"] += len(text)
        st["by_domain"][domain]["docs"] += 1
        st["by_domain"][domain]["chars"] += len(text)
        unk = sum(1 for ch in text if ch not in vset)
        st["unk_chars"] += unk
        st["encoded_chars"] += len(text) - unk
        st["by_domain"][domain]["unk_chars"] += unk
        nl = text.count("\n")
        st["newlines"] += nl
        st["by_domain"][domain]["newlines"] += nl
        if nl:
            st["docs_with_newline"] += 1
        # 每行去掉 UNK 后，看行间是否还有字符可粘
        lines = text.split("\n")
        kept_lines = []
        for line in lines:
            kept = "".join(ch for ch in line if ch in vset)
            if kept:
                kept_lines.append(kept)
        silent = 0
        for a, b in zip(kept_lines, kept_lines[1:]):
            st["newline_boundaries_kept"] += 1
            if a[-1] not in BOUNDARY_PUNCT and b[0] not in BOUNDARY_PUNCT:
                silent += 1
        st["silent_joins"] += silent
        st["by_domain"][domain]["silent_joins"] += silent
        if silent:
            st["docs_with_silent_join"] += 1
        for p in puncts:
            c = text.count(p)
            if c:
                st["punct_counts"][p] += c
                st["by_domain"][domain]["punct_" + p] += c
    out = dict(st)
    out["by_domain"] = {d: dict(c) for d, c in st["by_domain"].items()}
    out["punct_counts"] = dict(st["punct_counts"])
    out["unk_newlines"] = 0 if out["newline_in_vocab"] else out["newlines"]
    out["unk_other"] = out["unk_chars"] - out["unk_newlines"]
    out["unk_rate_pct"] = round(100 * out["unk_chars"] / max(1, out["chars"]), 4)
    out["unk_newline_share_pct"] = round(
        100 * out["unk_newlines"] / max(1, out["unk_chars"]), 2)
    out["newline_survival_pct"] = 100.0 if out["newline_in_vocab"] else 0.0
    out["silent_join_pct_of_newlines"] = round(
        100 * out["silent_joins"] / max(1, out["newlines"]), 3)
    out["silent_join_pct_of_newline_boundaries"] = round(
        100 * out["silent_joins"] / max(1, out["newline_boundaries_kept"]), 3)
    out["silent_join_pct_of_docs"] = round(
        100 * out["docs_with_silent_join"] / max(1, out["docs"]), 3)
    out["punct_per_1k_chars"] = round(
        1000 * sum(out["punct_counts"].values()) / max(1, out["chars"]), 2)
    return out


# ---------------------------------------------------------------------------
# verify
# ---------------------------------------------------------------------------

def _iter_output(out: Path, rel: str):
    p = out / rel
    with gzip.open(p, "rt", encoding="utf-8") as f:
        for line in f:
            yield json.loads(line)


def _file_stats(out: Path, rel: str, excl: dict, vocab: list[str]) -> dict:
    p = out / rel
    st = {"docs": 0, "chars": 0, "by_source": collections.Counter(),
          "chars_by_source": collections.Counter(), "by_domain": collections.Counter(),
          "chars_by_domain": collections.Counter(), "licenses": collections.Counter(),
          "dup_doc": 0, "exclusion_hits": collections.Counter(),
          "len": [], "comma_docs": 0, "comma_chars": 0,
          "sent_end_docs": 0, "no_punct_docs": 0}
    seen = set()
    for rec in _iter_output(out, rel):
        t = rec["text"]
        n = len(t)
        doc = rec["document_id"]
        if doc in seen:
            st["dup_doc"] += 1
        seen.add(doc)
        st["docs"] += 1
        st["chars"] += n
        st["by_source"][rec["source"]] += 1
        st["chars_by_source"][rec["source"]] += n
        st["by_domain"][rec["domain"]] += 1
        st["chars_by_domain"][rec["domain"]] += n
        st["licenses"][rec["license"]] += 1
        st["comma_docs"] += "，" in t
        st["comma_chars"] += t.count("，")
        st["sent_end_docs"] += bool(SENT_END.search(t))
        st["no_punct_docs"] += not CLAUSE.search(t)
        st["len"].append(n)
        hit = exclusion_hit(t, excl)
        if hit:
            st["exclusion_hits"][hit] += 1
    lens = sorted(st["len"])
    total = st["chars"] or 1
    return {
        "docs": st["docs"], "chars": st["chars"], "bytes": p.stat().st_size,
        "sha256": sha256_file(p),
        "by_source": dict(st["by_source"]),
        "chars_by_source": dict(st["chars_by_source"]),
        "by_domain": dict(st["by_domain"]),
        "chars_by_domain": dict(st["chars_by_domain"]),
        "licenses": dict(st["licenses"]),
        "dup_doc": st["dup_doc"],
        "exclusion_hits": dict(st["exclusion_hits"]),
        "comma_docs_pct": round(100 * st["comma_docs"] / max(1, st["docs"]), 2),
        "comma_per_1k": round(1000 * st["comma_chars"] / total, 2),
        "sent_end_docs_pct": round(100 * st["sent_end_docs"] / max(1, st["docs"]), 2),
        "no_punct_docs_pct": round(100 * st["no_punct_docs"] / max(1, st["docs"]), 2),
        "len_p50": percentile(lens, 0.5), "len_p90": percentile(lens, 0.9),
        "len_p99": percentile(lens, 0.99), "len_max": lens[-1] if lens else 0,
        "share_len_ge_32": round(100 * sum(1 for x in lens if x >= 32) / max(1, len(lens)), 2),
        "share_len_ge_64": round(100 * sum(1 for x in lens if x >= 64) / max(1, len(lens)), 2),
        "share_len_ge_256": round(100 * sum(1 for x in lens if x >= 256) / max(1, len(lens)), 2),
    }


def percentile(sorted_vals: list[int], q: float) -> int:
    if not sorted_vals:
        return 0
    i = int(round(q * (len(sorted_vals) - 1)))
    return sorted_vals[max(0, min(i, len(sorted_vals) - 1))]


def _read_partition(out: Path, rels: list[str]) -> dict:
    """读互斥分片（t192 + extras + ood），返回唯一文档表。"""
    docs: list[dict] = []
    sk_flat = array.array("q")
    labels: list[str] = []
    seen: set[tuple[str, str]] = set()
    for rel in rels:
        label = rel.split("/")[-1].replace(".jsonl.gz", "")
        if rel.startswith("192m"):
            label = "t192"
        for rec in _iter_output(out, rel):
            doc = rec["document_id"]
            if (label, doc) in seen:
                continue
            seen.add((label, doc))
            t = rec["text"]
            docs.append({
                "document_id": doc, "conversation_id": rec.get("conversation_id"),
                "text_key": text_key(t), "norm_key": fat_int(norm_key(t)),
                "domain": rec["domain"], "source": rec["source"],
                "license": rec["license"], "n": len(t),
            })
            sk = bottom_k(t)
            row = len(docs) - 1
            m = min(len(sk), SKETCH_K)
            sk_flat.extend(sk[:m])
            for _ in range(m, SKETCH_K):
                sk_flat.append(-(row + 1))
            labels.append(label)
    sk = np.frombuffer(sk_flat, dtype=np.int64).reshape(-1, SKETCH_K)
    return {"docs": docs, "sk": sk, "labels": labels}


def verify(out: Path, log=print) -> dict:
    work = out / "work"
    manifest_path = out / "manifest.json"
    if not manifest_path.exists():
        raise SystemExit(f"缺少 {manifest_path}；先跑 --stage all")
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    frozen = manifest.get("frozen_v1", {}).get("shas", {})
    v1 = load_v1_index(DEFAULT_BASE, work, log=log)
    sha_ok = {}
    for split in V1_SPLITS:
        cur = sha256_file(DEFAULT_BASE / f"{split}.jsonl.gz")
        sha_ok[split] = {"expected": frozen.get(split), "actual": cur,
                         "match": frozen.get(split) == cur}
    excl = build_exclusion_index(AUTHORIZED_DEV_FILES, log=log)
    vocab = load_vocab(DEFAULT_VOCAB)

    log("[verify] per-file stats")
    files = {
        "32m/lm_train.jsonl.gz": _file_stats(out, "32m/lm_train.jsonl.gz", excl, vocab),
        "96m/lm_train.jsonl.gz": _file_stats(out, "96m/lm_train.jsonl.gz", excl, vocab),
        "192m/lm_train.jsonl.gz": _file_stats(out, "192m/lm_train.jsonl.gz", excl, vocab),
        "rank_train.jsonl.gz": _file_stats(out, "rank_train.jsonl.gz", excl, vocab),
        "edit_extra.jsonl.gz": _file_stats(out, "edit_extra.jsonl.gz", excl, vocab),
        "replay2.jsonl.gz": _file_stats(out, "replay2.jsonl.gz", excl, vocab),
        "ood.jsonl.gz": _file_stats(out, "ood.jsonl.gz", excl, vocab),
    }

    log("[verify] nesting")
    ids = {}
    for rel in ("32m/lm_train.jsonl.gz", "96m/lm_train.jsonl.gz",
                "192m/lm_train.jsonl.gz"):
        ids[rel] = {r["document_id"] for r in _iter_output(out, rel)}
    nesting = {
        "32_in_96": ids["32m/lm_train.jsonl.gz"] <= ids["96m/lm_train.jsonl.gz"],
        "96_in_192": ids["96m/lm_train.jsonl.gz"] <= ids["192m/lm_train.jsonl.gz"],
        "32_docs": len(ids["32m/lm_train.jsonl.gz"]),
        "96_docs": len(ids["96m/lm_train.jsonl.gz"]),
        "192_docs": len(ids["192m/lm_train.jsonl.gz"]),
    }
    log(f"[verify] nesting={nesting}")

    log("[verify] unique partition / conflicts")
    part = _read_partition(out, ["192m/lm_train.jsonl.gz", "rank_train.jsonl.gz",
                                 "edit_extra.jsonl.gz", "replay2.jsonl.gz",
                                 "ood.jsonl.gz"])
    docs = part["docs"]
    labels = part["labels"]
    sk = part["sk"]
    # 文档/会话/精确文本/归一化文本交叉
    by_label: dict[str, set[str]] = collections.defaultdict(set)
    conv_by_label: dict[str, set[str]] = collections.defaultdict(set)
    text_by_label: dict[str, set[int]] = collections.defaultdict(set)
    norm_by_label: dict[str, set[int]] = collections.defaultdict(set)
    for d, lab in zip(docs, labels):
        by_label[lab].add(d["document_id"])
        if d["conversation_id"]:
            conv_by_label[lab].add(d["conversation_id"])
        text_by_label[lab].add(d["text_key"])
        norm_by_label[lab].add(d["norm_key"])
    mutually_exclusive = ["t192", "rank_train", "edit_extra", "replay2", "ood"]
    conflicts = collections.Counter()
    for a, b in itertools.combinations(mutually_exclusive, 2):
        conflicts["document_id"] += len(by_label[a] & by_label[b])
        conflicts["conversation_id"] += len(conv_by_label[a] & conv_by_label[b])
        conflicts["exact_text"] += len(text_by_label[a] & text_by_label[b])
        conflicts["norm_text"] += len(norm_by_label[a] & norm_by_label[b])
    # 与 v1 六片
    v1_doc = set(v1["doc_ids"])
    v1_conv = set(v1["conv_ids"])
    v1_text = set(int(x) for x in v1["text_keys"].tolist())
    v1_norm = set(int(x) for x in v1["norm_keys"].tolist())
    for d in docs:
        if d["document_id"] in v1_doc:
            conflicts["v1_document_id"] += 1
        if d["conversation_id"] and d["conversation_id"] in v1_conv:
            conflicts["v1_conversation_id"] += 1
        if d["text_key"] in v1_text:
            conflicts["v1_exact_text"] += 1
        if d["norm_key"] in v1_norm:
            conflicts["v1_norm_text"] += 1
    # 近重复簇：新片内部（互斥对）+ 对 v1
    v1_near = build_v1_near_index(v1, log=log)
    near_v1 = 0
    for i, d in enumerate(docs):
        if v1_conflict(sk[i], v1_near):
            near_v1 += 1
    pair, hubs, grouped = sketch_pairs_np(sk)
    near_internal = 0
    near_examples = []
    for (ia, ib), shared in pair.items():
        if shared < NEAR_DUP_THRESHOLD:
            continue
        la, lb = labels[ia], labels[ib]
        if la == lb:
            continue
        near_internal += 1
        if len(near_examples) < 5:
            near_examples.append({"a": la, "b": lb, "shared": shared})
    conflicts["near_dup_internal"] = near_internal
    conflicts["near_dup_v1"] = near_v1
    log(f"[verify] conflicts={dict(conflicts)} near_pairs={len(pair)} hubs={hubs}")

    log("[verify] boundary audit on 192m")
    boundary = audit_boundaries(_iter_output(out, "192m/lm_train.jsonl.gz"), vocab)
    boundary_extra = audit_boundaries(
        itertools.chain(_iter_output(out, "rank_train.jsonl.gz"),
                        _iter_output(out, "edit_extra.jsonl.gz"),
                        _iter_output(out, "replay2.jsonl.gz"),
                        _iter_output(out, "ood.jsonl.gz")), vocab)
    boundary["extras"] = boundary_extra

    # 标点/长度只统计 lm_train 192m + extras
    punctuation = {
        "192m": {
            "comma_docs_pct": files["192m/lm_train.jsonl.gz"]["comma_docs_pct"],
            "sent_end_docs_pct": files["192m/lm_train.jsonl.gz"]["sent_end_docs_pct"],
            "share_len_ge_64": files["192m/lm_train.jsonl.gz"]["share_len_ge_64"],
            "share_len_ge_256": files["192m/lm_train.jsonl.gz"]["share_len_ge_256"],
        },
        **{k: {"comma_docs_pct": v["comma_docs_pct"],
               "sent_end_docs_pct": v["sent_end_docs_pct"],
               "share_len_ge_64": v["share_len_ge_64"]}
           for k, v in files.items() if k != "192m/lm_train.jsonl.gz"}
    }

    targets = manifest.get("targets", {})
    gates = {
        "v1_sha_unchanged": all(x["match"] for x in sha_ok.values()),
        "nesting_32_in_96": nesting["32_in_96"],
        "nesting_96_in_192": nesting["96_in_192"],
        "conflicts_all_zero": sum(conflicts.values()) == 0,
        "dev_leaks_zero": sum(sum(v["exclusion_hits"].values()) for v in files.values()) == 0,
        "chars_192m_at_least_98pct": files["192m/lm_train.jsonl.gz"]["chars"] >= 0.98 * targets.get("192m", 1),
        "chars_96m_in_range": 0.95 * targets.get("96m", 1) <= files["96m/lm_train.jsonl.gz"]["chars"] <= 1.08 * targets.get("96m", 1),
        "chars_32m_in_range": 0.95 * targets.get("32m", 1) <= files["32m/lm_train.jsonl.gz"]["chars"] <= 1.08 * targets.get("32m", 1),
        "punctuation_present": punctuation["192m"]["comma_docs_pct"] > 0 and punctuation["192m"]["sent_end_docs_pct"] > 0,
        "long_docs_present": punctuation["192m"]["share_len_ge_64"] > 0,
        "blind_isolation_string": manifest.get("blind_test_isolation") == "unverified_dev_and_v1_isolated_only",
    }
    gates["all_gates_pass"] = all(bool(v) for v in gates.values() if isinstance(v, bool))
    log("[verify] gates=" + json.dumps(gates, ensure_ascii=False))

    result = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "v1_shas": sha_ok,
        "files": files,
        "nesting": nesting,
        "conflicts": dict(conflicts),
        "near_dup": {"pairs": len(pair), "hubs": hubs, "grouped": grouped,
                     "examples": near_examples,
                     "threshold_shared_minhash": NEAR_DUP_THRESHOLD},
        "boundary_audit": boundary,
        "punctuation": punctuation,
        "exclusion": {k: v for k, v in excl.items() if k not in ("keys", "key_arr", "sentences")},
        "gates": gates,
    }
    (work / "verify.json").write_text(json.dumps(result, ensure_ascii=False, indent=1))
    manifest["verify"] = result
    manifest["gates"] = gates
    manifest["generated_at_verify"] = result["generated_at"]
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=1) + "\n")
    return result


# ---------------------------------------------------------------------------
# manifest / attribution / license / report
# ---------------------------------------------------------------------------

def source_revisions(out: Path) -> dict:
    p = out / "work" / "source_meta.json"
    if p.exists():
        try:
            return json.loads(p.read_text())
        except Exception:  # noqa: BLE001
            return {}
    return {}


def full_source_specs(sources: list[dict]) -> list[dict]:
    """完整源清单；为 LCCC 的短句池补一个派生条目，便于 attribution 精确到许可。"""
    specs = [dict(s) for s in sources]
    names = {s["name"] for s in specs}
    for s in list(specs):
        if s.get("kind") == "lccc" and "lccc-short" not in names:
            short = dict(s)
            short["name"] = "lccc-short"
            short["domain"] = "short"
            short["budget"] = int(s.get("budget_short", 0))
            short.pop("budget_short", None)
            short["access"] = ("lccc_base_train.jsonl.gz 本地 HF 缓存整文件；"
                               "idx%5==4 的独立会话真实单轮，8-64 字，原样保留")
            short["boundary"] = "单条真实话轮，绝不与对话池共用同一会话，不拼接"
            specs.append(short)
    return specs


def _revision_for(repo: str, revisions: dict) -> dict:
    if not repo or repo.startswith("context_corpus_v1"):
        return revisions.get(repo, {"repo": repo, "sha": None, "license": None,
                                    "error": "local frozen pool; see context_corpus_v1/manifest.json"})
    meta = revisions.get(repo)
    if meta is None or not meta.get("sha"):
        meta = hf_dataset_meta(repo)
        revisions[repo] = meta
    return meta


def write_root_attribution(out: Path, manifest: dict, log=print) -> None:
    specs = manifest.get("source_specs", [])
    revisions = manifest.get("source_revisions", {}) or {}
    lines = [
        "Wave F / PI-05D 根目录数据出处与署名",
        "=" * 40,
        "",
        "各层级/辅助分片的逐源字符归属见 32m/attribution.txt、96m/attribution.txt、",
        "192m/attribution.txt；本文件给出全部源、revision 与许可。",
        "",
    ]
    lic = [
        "Wave F / PI-05D 根目录许可证汇总",
        "=" * 40,
        "",
    ]
    for s in specs:
        repo = s.get("repo", "")
        meta = _revision_for(repo, revisions)
        rev = meta.get("sha") or "n/a"
        lic_val = meta.get("license") or s.get("license", "see per-tier license.txt")
        lines.append(f"- source: {s.get('name')}")
        lines.append(f"  domain: {s.get('domain')}")
        lines.append(f"  repo: {repo}")
        lines.append(f"  revision: {rev}")
        lines.append(f"  license: {s.get('license')}")
        lines.append(f"  card_license: {lic_val}")
        lines.append(f"  budget: {s.get('budget')}")
        lines.append(f"  access: {s.get('access', '')}")
        lines.append(f"  boundary: {s.get('boundary', '')}")
        lines.append("")
        lic.append(f"- {s.get('name')}: {s.get('license')} "
                   f"({repo} @ {rev})")
    lic += [
        "",
        "许可证原文与数据卡：",
    ]
    for repo, meta in revisions.items():
        if not meta or not meta.get("license"):
            continue
        lic.append(f"- {repo}: {meta.get('license')} "
                   f"sha={meta.get('sha')} "
                   f"https://huggingface.co/datasets/{repo}")
    lic += [
        "",
        "维基百科文本按 CC-BY-SA-3.0 / GFDL 提供；仅用于 192M 之外的 ood 留出，不进入训练。",
        "LCCC 为 MIT；IndustryCorpus 为 Apache-2.0；知乎问答为 ODC-BY；"
        "FineWeb-2 / mC4 为 ODC-BY。",
        "树洞（thuhole）未进入任何新分片；Huatuo 限 3M 字。",
    ]
    (out / "attribution.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    (out / "license.txt").write_text("\n".join(lic) + "\n", encoding="utf-8")
    log("[attribution] root attribution.txt / license.txt")


def refresh_source_metadata(out: Path, sources: list[dict], manifest: dict,
                            log=print) -> dict:
    manifest["source_specs"] = full_source_specs(sources)
    revisions = manifest.get("source_revisions") or {}
    for s in manifest["source_specs"]:
        repo = s.get("repo", "")
        _revision_for(repo, revisions)
    manifest["source_revisions"] = revisions
    (out / "manifest.json").write_text(
        json.dumps(manifest, ensure_ascii=False, indent=1) + "\n")
    write_root_attribution(out, manifest, log=log)
    return manifest


def write_attribution(out: Path, manifest: dict, files: dict, log=print) -> dict:
    revisions = manifest.get("source_revisions") or source_revisions(out)
    src_meta = {s["name"]: s for s in manifest.get("source_specs", [])}
    for rel, st in files.items():
        if not rel.endswith("lm_train.jsonl.gz") and "/" not in rel:
            continue
        # 目录级 attribution/license
        p = out / rel
        target_dir = p.parent
        used = st["chars_by_source"]
        lines = ["Wave F / PI-05D 数据出处与署名", "=" * 36, ""]
        lic_lines = ["Wave F / PI-05D 数据许可证汇总", "=" * 36, ""]
        for source, chars in sorted(used.items(), key=lambda x: -x[1]):
            spec = src_meta.get(source, {})
            repo = spec.get("repo", "context_corpus_v1")
            rev = revisions.get(repo, {}).get("sha") or "n/a"
            lic = spec.get("license", "see license.txt")
            lines.append(f"- source: {source}")
            lines.append(f"  repo: {repo}")
            lines.append(f"  revision: {rev}")
            lines.append(f"  license: {lic}")
            lines.append(f"  chars: {chars}")
            lines.append(f"  access: {spec.get('access', '')}")
            lines.append("")
            lic_lines.append(f"- {source}: {lic} ({repo} @ {rev})")
        lic_lines.append("")
        lic_lines.append("许可证原文与数据卡：")
        for repo, meta in revisions.items():
            if not meta.get("license"):
                continue
            lic_lines.append(f"- {repo}: {meta.get('license')} "
                             f"sha={meta.get('sha')} "
                             f"https://huggingface.co/datasets/{repo}")
        lic_lines.append("")
        lic_lines.append("维基百科文本按 CC-BY-SA-3.0 / GFDL 提供；"
                         "仅用于 192M 之外的 ood 留出，不进入训练。")
        (target_dir / "attribution.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
        (target_dir / "license.txt").write_text("\n".join(lic_lines) + "\n", encoding="utf-8")
        log(f"[attribution] {target_dir}")
    return {"revisions": revisions}


def write_manifest(out: Path, sources: list[dict], alloc: dict, build: dict | None,
                   files: dict | None, log=print) -> dict:
    harvest_state = json.loads((out / "work" / "state.json").read_text()) \
        if (out / "work" / "state.json").exists() else {}
    revisions = source_revisions(out)
    frozen = {}
    for split in V1_SPLITS:
        p = DEFAULT_BASE / f"{split}.jsonl.gz"
        frozen[split] = sha256_file(p) if p.exists() else None
    manifest = {
        "schema": "lueying-wave-f-corpus/1",
        "phase": "PI-05D",
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        "script": str(SCRIPT.relative_to(REPO)),
        "source_spec_file": str(DEFAULT_SOURCES.relative_to(REPO)),
        "seed": SEED,
        "base": str(DEFAULT_BASE),
        "out": str(out),
        "blind_test_isolation": "unverified_dev_and_v1_isolated_only",
        "blind_test_note": (
            "本脚本没有任何最终盲测集路径，未打开、未读取、未统计最终盲测集；"
            "只对 5 个授权 dev/冻结编辑集与 v1 六片做隔离。"
            "因此不能宣称已通过最终盲测隔离。"),
        "authorized_dev_exclusions": AUTHORIZED_DEV_FILES,
        "frozen_v1": {"base": str(DEFAULT_BASE), "shas": frozen,
                      "lm_val_link": str(DEFAULT_BASE / "lm_val.jsonl.gz")},
        "targets": alloc.get("targets", {}),
        "target_ratios": alloc.get("core_share", {}),
        "source_specs": full_source_specs(sources),
        "source_revisions": revisions,
        "harvest": {
            "seconds": harvest_state.get("seconds"),
            "sources": harvest_state.get("sources", {}),
            "pool": harvest_state.get("pool", {}),
        },
        "build": {k: v for k, v in (build or {}).items() if k != "metas"},
        "outputs": files or {},
        "access_note": (
            "IndustryCorpus/zhihu/mC4 走 HTTP Range 前缀 + gzip/zstd 流首解压；"
            "FineWeb-2/Wikipedia 走 HTTP Range parquet 行组随机读；"
            "LCCC/v1pool 走本地冻结文件。gzip 绝不从中间字节跳入。"),
        "privacy_notes": [
            "mnbvc-thuhole / thuhole-short（树洞）全部跳过，未进入任何新分片。",
            "Huatuo 医患问答限 3M 字，只复用 v1 已清洗的未选文档，不扩医患隐私。",
            "未做额外 PII 脱敏；源均为公开数据集，正文原样保留真实标点与换行。",
        ],
        "limitations": [
            "blind_test_isolation=unverified_dev_and_v1_isolated_only：未做最终盲测隔离。",
            "v1pool 复用 context_corpus_v1/work/pool.jsonl.gz 中未进入 v1 六片的文档；"
            "新片与 v1 全部六片在文档 id/会话 id/精确文本/归一化文本/16-gram MinHash 近重复"
            "上均 0 交叉。新 lm_train 不是 v1 lm_train 的超集，而是独立新文档集合；"
            "v1 lm_val 原样复制为三个层级的验证片。",
            "FineWeb-2 / mC4 为 CommonCrawl 清洗语料，仍有少量模板/噪声；已按同一硬规则过滤。",
            "短句来自独立文档真实句子片段或 LCCC 独立话轮，未拼接伪造长文。",
        ],
    }
    manifest["source_specs"] = full_source_specs(sources)
    for s in manifest["source_specs"]:
        _revision_for(s.get("repo", ""), revisions)
    manifest["source_revisions"] = revisions
    (out / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=1) + "\n")
    write_root_attribution(out, manifest, log=log)
    log(f"[manifest] {out / 'manifest.json'}")
    return manifest


def link_lm_val(out: Path, log=print) -> None:
    src = DEFAULT_BASE / "lm_val.jsonl.gz"
    for sub in ("32m", "96m", "192m"):
        d = out / sub
        d.mkdir(parents=True, exist_ok=True)
        dst = d / "lm_val.jsonl.gz"
        if dst.exists() or dst.is_symlink():
            dst.unlink()
        shutil.copyfile(src, dst)
        a = sha256_file(src)
        b = sha256_file(dst)
        if a != b:
            raise SystemExit(f"lm_val copy mismatch {dst}")
        log(f"[lm_val] {dst} sha256={b}")


# ---------------------------------------------------------------------------
# smoke
# ---------------------------------------------------------------------------

def stage_smoke(sources: list[dict], out: Path, smoke_chars: int, log=print) -> dict:
    smoke_dir = out / "smoke"
    if smoke_dir.exists():
        shutil.rmtree(smoke_dir)
    smoke_dir.mkdir(parents=True, exist_ok=True)
    log(f"[smoke] target ~{smoke_chars} chars across {len(sources)} sources")
    # 独立 state，避免污染正式 build
    state = harvest(sources, smoke_dir, log=log, smoke_chars=smoke_chars)
    report = {"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
              "smoke_chars_target": smoke_chars, "sources": {}, "state": state}
    samples = []
    for p in sorted((smoke_dir / "work" / "pool").glob("*.jsonl.gz")):
        stats = collections.Counter()
        chars = 0
        by_source = collections.Counter()
        by_domain = collections.Counter()
        with gzip.open(p, "rt", encoding="utf-8") as f:
            for line in f:
                rec = json.loads(line)
                stats["docs"] += 1
                chars += len(rec["text"])
                by_source[rec["source"]] += 1
                by_domain[rec["domain"]] += 1
                if stats["docs"] <= 2:
                    samples.append({"pool": p.stem, "source": rec["source"],
                                    "domain": rec["domain"],
                                    "text": rec["text"][:240]})
        report["sources"][p.stem] = {
            "docs": stats["docs"], "chars": chars,
            "by_source": dict(by_source), "by_domain": dict(by_domain),
            "bytes": p.stat().st_size,
        }
    report["total_chars"] = sum(v["chars"] for v in report["sources"].values())
    (smoke_dir / "report.json").write_text(
        json.dumps(report, ensure_ascii=False, indent=1) + "\n")
    (smoke_dir / "samples.txt").write_text(
        "\n\n".join(f"[{s['pool']}] {s['source']} ({s['domain']})\n{s['text']}"
                    for s in samples), encoding="utf-8")
    log(f"[smoke] total_chars={report['total_chars']} -> {smoke_dir}")
    return report


# ---------------------------------------------------------------------------
# report
# ---------------------------------------------------------------------------

def write_report(report_dir: Path, out: Path, manifest: dict, verify_res: dict,
                 log=print) -> None:
    report_dir.mkdir(parents=True, exist_ok=True)
    files = verify_res["files"]
    gates = verify_res["gates"]
    conf = verify_res["conflicts"]
    b = verify_res["boundary_audit"]
    p192 = files["192m/lm_train.jsonl.gz"]
    smoke = None
    smoke_path = out / "work" / "smoke_report.json"
    if smoke_path.exists():
        try:
            smoke = json.loads(smoke_path.read_text())
        except Exception:  # noqa: BLE001
            smoke = None

    def fmt_chars(n: int) -> str:
        return f"{n / 1e6:.2f}M"

    rows = []
    for rel, st in files.items():
        rows.append(f"| `{rel}` | {st['docs']} | {fmt_chars(st['chars'])} | "
                    f"{st['bytes'] / 1e6:.1f} MB | {st['share_len_ge_64']}% | "
                    f"{st['comma_docs_pct']}% | {st['sent_end_docs_pct']}% |")
    md = [
        "# PI-05D Wave F 连续中文语料工厂 — 完成报告",
        "",
        f"- 生成时间：`{verify_res['generated_at']}`",
        f"- 输出目录：`{out}`",
        f"- 种子：`{manifest.get('seed')}`",
        f"- 盲测隔离状态：`{manifest.get('blind_test_isolation')}`",
        "",
        "## 1. 产出总览",
        "",
        "| 文件 | 文档 | 有效字 | 压缩字节 | ≥64 字文档占比 | 含逗号文档 | 含句末标点文档 |",
        "|---|---:|---:|---:|---:|---:|---:|",
        *rows,
        "",
        "严格嵌套：`32M ⊂ 96M ⊂ 192M` = "
        f"`{verify_res['nesting']['32_in_96']}` / "
        f"`{verify_res['nesting']['96_in_192']}`。",
        "",
    ]
    if smoke:
        md += [
            "## 2. 1M 多源冒烟抽检",
            "",
            f"- 冒烟总量：`{smoke.get('total_chars', 0)}` 字，"
            f"覆盖 `{len(smoke.get('sources', {}))}` 个池。",
            "- 真实样本：`work/smoke_samples.txt`；逐源统计：`work/smoke_report.json`。",
            "- 许可证：`work/source_meta.json` 记录每个 HF 源卡 `cardData.license` 与 revision；"
            "未核实或许可不符的源在 harvest 阶段直接跳过。",
            "",
            "| 冒烟池 | 文档 | 字 |",
            "|---|---:|---:|",
        ]
        for name, st in sorted(smoke.get("sources", {}).items()):
            md.append(f"| `{name}` | {st.get('docs', 0)} | {st.get('chars', 0)} |")
        md += [""]
    md += [
        "## 3. 验收门禁",
        "",
        "| 门禁 | 结果 |",
        "|---|---|",
    ]
    for k, v in gates.items():
        md.append(f"| `{k}` | {'✅' if v else '❌'} |")
    md += [
        "",
        "冲突计数（文档 / 会话 / 精确文本 / 归一化文本 / 内部近重复 / 对 v1 近重复）："
        f"`{conf.get('document_id',0)}` / `{conf.get('conversation_id',0)}` / "
        f"`{conf.get('exact_text',0)}` / `{conf.get('norm_text',0)}` / "
        f"`{conf.get('near_dup_internal',0)}` / `{conf.get('near_dup_v1',0)}`。",
        "",
        "## 4. 来源与比例",
        "",
        "| 分片 | 写作 | 对话 | 短句 | OOD |",
        "|---|---:|---:|---:|---:|",
    ]
    for rel in ("32m/lm_train.jsonl.gz", "96m/lm_train.jsonl.gz",
                "192m/lm_train.jsonl.gz", "rank_train.jsonl.gz",
                "edit_extra.jsonl.gz", "replay2.jsonl.gz", "ood.jsonl.gz"):
        st = files[rel]
        d = st["chars_by_domain"]
        md.append(f"| `{rel}` | {fmt_chars(d.get('writing',0))} | "
                  f"{fmt_chars(d.get('dialog',0))} | {fmt_chars(d.get('short',0))} | "
                  f"{fmt_chars(d.get('ood',0))} |")
    md += [
        "",
        "192M 写作/对话/短句实际比例：" +
        f"{p192['chars_by_domain'].get('writing',0)/max(1,p192['chars'])*100:.2f}% / "
        f"{p192['chars_by_domain'].get('dialog',0)/max(1,p192['chars'])*100:.2f}% / "
        f"{p192['chars_by_domain'].get('short',0)/max(1,p192['chars'])*100:.2f}%。",
        "",
        "### 4.1 192M 逐源字符",
        "",
        "| source | license | chars | share |",
        "|---|---|---:|---:|",
    ]
    src_meta = {s["name"]: s for s in manifest.get("source_specs", [])}
    for src, ch in sorted(p192["chars_by_source"].items(), key=lambda x: -x[1]):
        lic = src_meta.get(src, {}).get("license", "")
        md.append(f"| `{src}` | {lic} | {ch} | {100*ch/max(1,p192['chars']):.2f}% |")
    md += [
        "",
        "revision / shard / access 见 `manifest.json` 的 `source_specs` 与 "
        "`source_revisions`；逐源署名见 `192m/attribution.txt`。",
        "",
        "### 4.2 来源取舍与缺口（诚实记录）",
        "",
        f"- 对话：LCCC 共 `{(p192['chars_by_source'].get('lccc',0)+p192['chars_by_source'].get('v1pool-dialog',0))/1e6:.2f}M`"
        f"（`{100*(p192['chars_by_source'].get('lccc',0)+p192['chars_by_source'].get('v1pool-dialog',0))/max(1,p192['chars_by_domain'].get('dialog',1)):.2f}%`），"
        f"Huatuo `{p192['chars_by_source'].get('v1pool-huatuo',0)/1e6:.2f}M`。"
        "树洞（thuhole）全部跳过；未再引入其他公开问答源，因为 LCCC 供给已足够，"
        "其余候选存在隐私或许可不明确风险。这是主动的合规取舍，不是静默替换。",
        f"- 短句：LCCC 独立会话单轮 `{p192['chars_by_source'].get('lccc-short',0)/1e6:.2f}M`，"
        f"独立文档真实片段 `{p192['chars_by_source'].get('industry-short',0)/1e6:.2f}M`，"
        f"v1pool-short `{p192['chars_by_source'].get('v1pool-short',0)/1e3:.1f}k`。"
        "目标约为 16M 单轮 + 8M 片段；实际偏向文档片段，因为 v1pool 的短句母体大多已被"
        " v1 会话占用（conv_v1 过滤），而 IndustryCorpus 独立文档片段合规且量足。",
        f"- 写作：IndustryCorpus `{p192['chars_by_source'].get('industry-zh',0)/1e6:.2f}M`"
        f"（写作域 `{100*p192['chars_by_source'].get('industry-zh',0)/max(1,p192['chars_by_domain'].get('writing',1)):.2f}%`，"
        f"高于 36-48M 指引），FineWeb-2 `{p192['chars_by_source'].get('fineweb-2-cmn',0)/1e6:.2f}M`、"
        f"mC4 `{p192['chars_by_source'].get('mc4-zh',0)/1e6:.2f}M`（低于 24-30M / 12M 指引），"
        f"知乎 `{p192['chars_by_source'].get('zhihu-qa',0)/1e6:.2f}M` 在范围内。"
        "差额按实测合规多源补齐并在此记录。",
        f"- OOD：Wikipedia 中文条目 `{files['ood.jsonl.gz']['chars']/1e6:.2f}M`"
        f"（{files['ood.jsonl.gz']['docs']} 篇），独立来源；含少量繁体/混合文，"
        "UNK 率略高于训练片，仅作域外留出，不进入任何训练片。",
        "",
        "## 5. 编码边界审计（vocab.json）",
        "",
        f"- 词表大小：`{len(load_vocab(DEFAULT_VOCAB))}`；`\\n` 在词表：`{b['newline_in_vocab']}`；"
        f"空格在词表：`{b['space_in_vocab']}`。",
        f"- 192M 总字 `{b['chars']}`，UNK 丢字 `{b['unk_chars']}`，"
        f"UNK 率 `{b['unk_rate_pct']}%`，编码后保留 `{b['encoded_chars']}`。",
        f"- UNK 中 `\\n` 占 `{b.get('unk_newlines', 0)}` 个"
        f"（`{b.get('unk_newline_share_pct', 0)}%`），其余真实缺字仅 "
        f"`{b.get('unk_other', 0)}` 个"
        f"（`{round(100 * b.get('unk_other', 0) / max(1, b['chars']), 4)}%`）。",
        f"- 换行总数 `{b['newlines']}`；换行存活率 `{b['newline_survival_pct']}%`。"
        f"去掉 UNK 后仍能粘上的换行边界 `{b['silent_joins']}` "
        f"（占换行边界 `{b['silent_join_pct_of_newline_boundaries']}%`，"
        f"占含换行文档 `{b['silent_join_pct_of_docs']}%`）。",
        f"- 标点在词表存活：" + "，".join(
            f"`{p}`={'是' if ok else '否'}" for p, ok in b["punct_in_vocab"].items()) + "。",
        f"- 标点密度：`{b['punct_per_1k_chars']}` 个/千字。",
        f"- 若把 `\\n` 加入词表，UNK 率可从 `{b['unk_rate_pct']}%` 降到约 "
        f"`{round(100 * b.get('unk_other', 0) / max(1, b['chars']), 4)}%`；"
        f"这是本轮最值得先修的编码边界问题。",
        "",
        "**结论**：`\\n` 不在 12,288 词表中，`train_tiny_ar.py` 的丢 UNK 逻辑会把对话轮间"
        "换行静默删除；上表给出确切的无标点粘连边界数。建议下一轮训练前把 `\\n` 加入词表"
        "（词汇表 12,289，成本极小），或在编码前把无标点的轮间换行替换为 `。`/`；`。"
        "禁止让轮间边界无声粘成一句话。",
        "",
        "## 6. 隔离与诚实边界",
        "",
        "- v1 六片 SHA 全部未变：`" + str(gates["v1_sha_unchanged"]) + "`。",
        "- 只读 5 个授权 dev/冻结编辑集做 16-gram 与整句排除；"
        "**没有打开任何最终盲测集**。",
        "- 盲测隔离状态按事实标注为 `unverified_dev_and_v1_isolated_only`，"
        "不冒称已通过最终盲测隔离。",
        "- 树洞（thuhole）全部跳过；Huatuo 限 3M 字；短句不拼接。",
        "",
        "## 7. 复现命令",
        "",
        "```bash",
        "python3 tools/ranking/wave_f_corpus.py --stage smoke --smoke-chars 1000000",
        "python3 tools/ranking/wave_f_corpus.py --stage all",
        "python3 tools/ranking/wave_f_corpus.py --stage verify",
        "```",
        "",
        f"完整机器可读结果见 `{report_dir / 'report.json'}`；"
        f"数据清单见 `{out / 'manifest.json'}`。",
        "",
    ]
    (report_dir / "summary.md").write_text("\n".join(md), encoding="utf-8")
    report = {
        "phase": "PI-05D",
        "generated_at": verify_res["generated_at"],
        "out": str(out),
        "blind_test_isolation": manifest.get("blind_test_isolation"),
        "headline": {
            "192m_chars": p192["chars"],
            "192m_docs": p192["docs"],
            "96m_chars": files["96m/lm_train.jsonl.gz"]["chars"],
            "96m_docs": files["96m/lm_train.jsonl.gz"]["docs"],
            "32m_chars": files["32m/lm_train.jsonl.gz"]["chars"],
            "32m_docs": files["32m/lm_train.jsonl.gz"]["docs"],
            "rank_train_chars": files["rank_train.jsonl.gz"]["chars"],
            "edit_extra_chars": files["edit_extra.jsonl.gz"]["chars"],
            "replay2_chars": files["replay2.jsonl.gz"]["chars"],
            "ood_chars": files["ood.jsonl.gz"]["chars"],
        },
        "gates": gates,
        "conflicts": conf,
        "nesting": verify_res["nesting"],
        "boundary_audit": b,
        "files": {
            rel: {"docs": st["docs"], "chars": st["chars"],
                  "chars_by_domain": st["chars_by_domain"],
                  "chars_by_source": st["chars_by_source"],
                  "share_len_ge_64": st["share_len_ge_64"],
                  "comma_docs_pct": st["comma_docs_pct"],
                  "sent_end_docs_pct": st["sent_end_docs_pct"],
                  "exclusion_hits": st["exclusion_hits"]}
            for rel, st in files.items()
        },
        "source_gaps": {
            "dialog_lccc_share_pct": round(
                100 * (p192["chars_by_source"].get("lccc", 0)
                       + p192["chars_by_source"].get("v1pool-dialog", 0))
                / max(1, p192["chars_by_domain"].get("dialog", 1)), 2),
            "dialog_huatuo_chars": p192["chars_by_source"].get("v1pool-huatuo", 0),
            "short_single_turn_chars": p192["chars_by_source"].get("lccc-short", 0),
            "short_doc_fragment_chars": p192["chars_by_source"].get("industry-short", 0),
            "writing_industry_chars": p192["chars_by_source"].get("industry-zh", 0),
            "writing_fineweb_chars": p192["chars_by_source"].get("fineweb-2-cmn", 0),
            "writing_mc4_chars": p192["chars_by_source"].get("mc4-zh", 0),
            "thuhole_included": False,
            "ood_docs": files["ood.jsonl.gz"]["docs"],
            "ood_chars": files["ood.jsonl.gz"]["chars"],
            "ood_note": "Wikipedia zh; mixed traditional/simplified; OOD only",
        },
        "smoke": {
            "total_chars": (smoke or {}).get("total_chars"),
            "sources": (smoke or {}).get("sources", {}),
            "report_path": "work/smoke_report.json",
            "samples_path": "work/smoke_samples.txt",
        },
        "v1_shas": verify_res["v1_shas"],
        "limitations": manifest.get("limitations", []),
    }
    (report_dir / "report.json").write_text(
        json.dumps(report, ensure_ascii=False, indent=1) + "\n")
    log(f"[report] {report_dir / 'summary.md'} / {report_dir / 'report.json'}")


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

def load_sources(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def main(argv: list[str] | None = None) -> int:
    global DEFAULT_BASE, DEFAULT_SOURCES, DEFAULT_VOCAB
    ap = argparse.ArgumentParser(description="PI-05D Wave F 中文语料工厂")
    ap.add_argument("--stage", default="all", choices=["smoke", "all", "verify"])
    ap.add_argument("--base", default=str(DEFAULT_BASE))
    ap.add_argument("--out", default=str(DEFAULT_OUT))
    ap.add_argument("--sources", default=str(DEFAULT_SOURCES))
    ap.add_argument("--report-dir", default=str(DEFAULT_REPORT))
    ap.add_argument("--sizes", nargs=3, type=int, default=[32_000_000, 96_000_000, 192_000_000])
    ap.add_argument("--rank", type=int, default=8_000_000)
    ap.add_argument("--edit-extra", type=int, default=20_000_000)
    ap.add_argument("--replay", type=int, default=4_000_000)
    ap.add_argument("--ood", type=int, default=2_000_000)
    ap.add_argument("--seed", type=int, default=SEED)
    ap.add_argument("--smoke-chars", type=int, default=1_000_000)
    args = ap.parse_args(argv)

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    work = out / "work"
    work.mkdir(parents=True, exist_ok=True)
    report_dir = Path(args.report_dir)
    report_dir.mkdir(parents=True, exist_ok=True)
    log_file = open(work / "run.log", "a", encoding="utf-8")

    def log(*parts, **kw) -> None:
        msg = " ".join(str(p) for p in parts)
        print(msg, **kw)
        log_file.write(msg + "\n")
        log_file.flush()

    t0 = time.time()
    log(f"[run] stage={args.stage} out={out} "
        f"start={time.strftime('%Y-%m-%dT%H:%M:%S')}")

    DEFAULT_BASE = Path(args.base)
    DEFAULT_SOURCES = Path(args.sources)
    spec = load_sources(DEFAULT_SOURCES)
    sources = spec["sources"]
    alloc = dict(spec.get("allocation", {}))
    alloc["sizes"] = args.sizes
    alloc["extra_sizes"] = {"rank_train": args.rank, "edit_extra": args.edit_extra,
                            "replay2": args.replay}
    alloc["ood_size"] = args.ood
    alloc["targets"] = {"32m": args.sizes[0], "96m": args.sizes[1],
                        "192m": args.sizes[2], "rank_train": args.rank,
                        "edit_extra": args.edit_extra, "replay2": args.replay,
                        "ood": args.ood}

    if args.stage == "smoke":
        rep = stage_smoke(sources, out, args.smoke_chars, log=log)
        log_file.close()
        return 0

    if args.stage == "all":
        harvest(sources, out, log=log)
        build = build_candidates(out, alloc, log=log)
        files = write_outputs(out, build, log=log)
        link_lm_val(out, log=log)
        manifest = write_manifest(out, sources, alloc, build, files, log=log)
        write_attribution(out, manifest, files, log=log)
        log(f"[run] all done in {round(time.time() - t0)}s")
        log_file.close()
        return 0

    # verify
    res = verify(out, log=log)
    manifest = json.loads((out / "manifest.json").read_text(encoding="utf-8"))
    manifest = refresh_source_metadata(out, sources, manifest, log=log)
    # 重新生成 attribution 以带上 verify 后的源统计
    write_attribution(out, manifest, res["files"], log=log)
    write_report(report_dir, out, manifest, res, log=log)
    log(f"[run] verify done in {round(time.time() - t0)}s "
        f"all_gates_pass={res['gates']['all_gates_pass']}")
    log_file.close()
    return 0 if res["gates"]["all_gates_pass"] else 1


if __name__ == "__main__":
    sys.exit(main())
