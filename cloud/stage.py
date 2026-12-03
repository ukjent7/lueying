"""Kaggle 内核主体。pipeline.py 在文件开头写入 STAGE、REF 与 ARGS。"""

import glob
import json
import os
import pickle
import shutil
import subprocess
import sys
import time
from collections import Counter, defaultdict

OUT = "/kaggle/working"
REPO = "/kaggle/temp/lueying-dict"
CACHE = "/kaggle/temp/cache"
# 词典只收可再分发的三个源；Steam/B站/领域源留在共用语料里给模型训练用。
STATS = ("ultra", "zhihu", "mnbvc")
# 显式配额：ultra 给书面词频底座，zhihu 给负能量语域与新词，mnbvc 给论坛口语。
# 开发集 EM 权重只作漂移告警（build.py 会打印）。
WEIGHTS = "ultra=32,zhihu=20,mnbvc=8"
# 网页抓取源：成词门槛按站点多样性判，人工整理过的源只看出现次数。
WEB = "ultra"
# 新词候选，半年更新一次：万象（CC BY 4.0）与白霜（GPL-3.0），只取词形。
RAW = "https://raw.githubusercontent.com"
SEEDS = (f"{RAW}/amzxyz/rime-wanxiang/b41495a9d257920eca6d5f50ef2fb693d6d6f779/dicts/jichu.dict.yaml",
         f"{RAW}/gaboolic/rime-frost/3ba4f1df224823079b947ce1553441c36097b124/cn_dicts/base.dict.yaml",
         f"{RAW}/gaboolic/rime-frost/3ba4f1df224823079b947ce1553441c36097b124/cn_dicts/ext.dict.yaml",
         f"{RAW}/gaboolic/rime-frost/3ba4f1df224823079b947ce1553441c36097b124/cn_dicts/tencent.dict.yaml")
SEED_NAMES = ("wanxiang-jichu.yaml", "frost-base.yaml", "frost-ext.yaml", "frost-tencent.yaml")


def sh(cmd: str) -> None:
    print("$", cmd, flush=True)
    subprocess.run(cmd, shell=True, check=True)


def find(name: str) -> str:
    """内核产物优先于数据集里的同名文件。"""
    paths = glob.glob(f"/kaggle/input/**/{name}", recursive=True)
    if not paths:
        raise SystemExit(f"数据集与上游内核产物里都找不到 {name}")
    return sorted(paths, key=lambda path: "lueying-dict-work" in path)[0]


def find_opt(name: str) -> str:
    paths = glob.glob(f"/kaggle/input/**/{name}", recursive=True)
    return sorted(paths, key=lambda path: "lueying-dict-work" in path)[0] if paths else ""


def checkout() -> None:
    sh(f"git init -q {REPO} && cd {REPO} && "
       f"git fetch -q --depth 1 https://github.com/ukjent7/lueying-dict {REF} && git checkout -q FETCH_HEAD")
    os.chdir(f"{REPO}/scripts")
    # Kaggle 上传数据集时会解压 .gz，所以数据集里改了扩展名，这里还原。
    os.makedirs(CACHE, exist_ok=True)
    for source, target in (("8105.txt", "8105.txt"), ("pinyin-data.txt", "pinyin-data.txt"),
                           ("phrase-pinyin.txt", "phrase-pinyin.txt"), ("cedict-gz.bin", "cedict.gz"),
                           ("sampled-gz.bin", "sampled.jsonl.gz")):
        shutil.copy(find(source), f"{CACHE}/{target}")


def seed_files() -> list[str]:
    paths = []
    for name, url in zip(SEED_NAMES, SEEDS):
        path = f"{CACHE}/{name}"
        sh(f"curl -fsSL --retry 3 -o {path} {url}")
        paths.append(path)
    return paths


def corpus_args(readings: str) -> str:
    """build/need 阶段的统计输入：上游 scan 内核产出的 per-source pkl 优先，

    没有时才退回数据集里的旧统计（spike1 时代的 cc1/cc2 等）。`need` 阶段只
    用来导出待注音词表，统计可以粗；build 阶段要求三源齐全，缺就直接报错。
    """
    stats = [find_opt(f"{name}.pkl") for name in STATS]
    if all(stats):
        mix = f"--weights {WEIGHTS} --web {WEB} "
    elif STAGE == "need":
        # need 只导出待注音词表，回到数据集里的旧统计把候选捞全即可。
        stats, mix = [find("cc1.pkl"), find("cc2.pkl")], "--web cc1 cc2 "
    else:
        raise SystemExit(f"build 需要 scan 内核产出的 {STATS}，只找到 {[s for s in stats if s]}")
    return (f"--stats {' '.join(stats)} {mix}"
            f"--dev {CACHE}/sampled.jsonl.gz --exclude {find('eval-shared-v1.tsv')} "
            f"--readings {readings} --cache {CACHE} "
            f"--colloquial ../wordlists/colloquial.tsv "
            f"--blocked ../wordlists/blocked.txt")


def corpus_file() -> tuple[str, int]:
    """共用语料：merge.py 的 part-*.jsonl 顺序拼成一份，供 scan2 单遍扫描。

    Kaggle 数据集会把 .gz 解压，所以上传后是纯 .jsonl；这里两种都认，拼完统一
    按 gzip 重压。总字数取自 manifest.json，scan2 的「读得太少直接失败」判据
    需要它，不能沿用与语料无关的固定预算。
    """
    parts = sorted(glob.glob(f"/kaggle/input/**/part-*.jsonl*", recursive=True))
    if not parts:
        raise SystemExit("数据集里没有 merge.py 的 part-*.jsonl(.gz)")
    total = 0
    manifests = glob.glob("/kaggle/input/lueying-dict-corpus/manifest.json")
    if manifests:
        with open(manifests[0], encoding="utf-8") as f:
            total = int(json.load(f).get("total_chars") or 0)
    merged = f"{CACHE}/merged.jsonl.gz"
    sh(f"python -c \"import gzip,shutil; "
       f"out=gzip.open('{merged}','wb'); "
       f"[shutil.copyfileobj(gzip.open(p,'rb') if p.endswith('.gz') else open(p,'rb'), out) "
       f"for p in {parts!r}]; out.close()\"")
    return merged, total


def scan() -> None:
    sh("pip install -q jieba zhconv datasets zstandard")
    checkout()
    seed = f"--seed {ARGS['seed']}" if "seed" in ARGS else ""
    seeds = " ".join(seed_files())
    corpus, total = corpus_file()
    budget = min(ARGS["chars"], total) if total else ARGS["chars"]
    sh(f"python scan2.py --source local --file {corpus} --max-chars {budget} {seed} "
       f"--workers 2 --dict {CACHE}/cedict.gz {seeds} --agreed --split-tags "
       f"--out {OUT}/merged.pkl --split-dir {OUT}/tags")


def need() -> None:
    sh("pip install -q jieba zhconv")
    checkout()
    sh(f"python build.py {corpus_args(find('readings-seed.pkl'))} --need {OUT}/need.txt --out {OUT}/tmp")
    shutil.rmtree(f"{OUT}/tmp", ignore_errors=True)


def annotate() -> None:
    sh("pip install -q g2pw jieba zhconv datasets")
    # g2pw 依赖 CPU 版 onnxruntime，它和 GPU 版共用包目录，必须清掉重装。
    sh("pip uninstall -y -q onnxruntime onnxruntime-gpu || true")
    sh("pip install -q --force-reinstall --no-deps onnxruntime-gpu")
    sh("pip install -q nvidia-cudnn-cu12 nvidia-cublas-cu12 nvidia-cuda-runtime-cu12 "
       "nvidia-cufft-cu12 nvidia-curand-cu12 nvidia-cuda-nvrtc-cu12")
    checkout()
    hours = ARGS["hours"]
    words = find("need.txt")
    # 两卡共用一份模型缓存会读到半截文件，先让一张卡把模型下载完。
    sh("python -c \"from g2pw import G2PWConverter; G2PWConverter(style='pinyin')\"")
    procs = [subprocess.Popen([sys.executable, "annotate.py", "--need", words, "--hours", str(hours),
                               "--shard", f"{i}/2", "--out", f"{OUT}/part{i}.pkl"],
                              env=dict(os.environ, CUDA_VISIBLE_DEVICES=str(i))) for i in (0, 1)]
    # 语料流卡住时不空等：检查点每 10 分钟落盘一次，合并现有结果即可。
    end = time.time() + hours * 3600 + 1800
    for proc in procs:
        try:
            proc.wait(timeout=max(1, end - time.time()))
        except subprocess.TimeoutExpired:
            proc.terminate()
    chars, grams, seen = defaultdict(Counter), defaultdict(Counter), 0
    for path in glob.glob(f"{OUT}/part*.pkl"):
        with open(path, "rb") as f:
            part = pickle.load(f)
        seen += part["seen"]
        for target, source in ((chars, part["chars"]), (grams, part["grams"])):
            for key, value in source.items():
                target[key].update(value)
        os.remove(path)
    if not seen:
        raise SystemExit("两张卡都没有产出")
    with open(f"{OUT}/readings.pkl", "wb") as f:
        pickle.dump({"chars": dict(chars), "grams": dict(grams), "seen": seen}, f,
                    protocol=pickle.HIGHEST_PROTOCOL)
    print("merged", seen, len(grams), flush=True)


def build() -> None:
    sh("pip install -q jieba zhconv datasets")
    checkout()
    sh(f"python build.py {corpus_args(find('readings.pkl'))} --seeds {' '.join(seed_files())} "
       f"--sizes {ARGS['sizes']} --out {OUT}")
    tier = f"{int(ARGS['default']) // 1000}k"
    gate = "" if ARGS["gate"] else " || true"
    sh(f"python evaluate.py {OUT}/main-{tier}.tsv --eval-dir {os.path.dirname(find('eval-words.tsv'))} "
       f"--context {CACHE}/sampled.jsonl.gz{gate}")
    # 外部金标：微软 SampleIME 全量 25,119 条，与词表构建无关，比 eval-words 子集宽一倍。
    sh(f"python evaluate_external.py {OUT}/main-{tier}.pyd --gold {find('quanpin-words-v1.tsv')} "
       f"--cedict {CACHE}/cedict.gz")
    limit = ARGS["pairs"]
    sh(f"python collocate.py {OUT}/main-{tier}.tsv --max-chars {ARGS['chars']} --limits {limit} "
       f"--clips 6 --workers 4 --out {OUT}/colloc")
    shutil.move(f"{OUT}/colloc/collocation-{limit // 1000}k-c6.bin", f"{OUT}/collocation.bin")
    shutil.rmtree(f"{OUT}/colloc")
    shutil.copy(f"{OUT}/main-{tier}.pyd", f"{OUT}/main.pyd")
    for path in glob.glob(f"{OUT}/main-*.tsv"):
        os.remove(path)


{"scan": scan, "need": need, "annotate": annotate, "build": build}[STAGE]()
