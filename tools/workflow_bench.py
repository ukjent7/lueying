#!/usr/bin/env python3
"""工作流基准:先量,再谈提速。

四项硬要求的共同前提是「有基准」——没有基准,提速结论不可证伪,删除无法判断是否搞坏,
属性测试不知道自己在守护什么。这里把会被反复执行的工作流逐个计时,写一份
`target/workflow-baseline.json`;任何提速或瘦身提交都拿它做前后对照。

口径:
  - 每项跑 --runs 次,报中位数与首轮值(首轮含冷启动)。
  - 需要「改一行再重编译」的项先 touch 一只叶子源文件,保证量的是重编译而不是空转;
    touch 只动 mtime,不改内容。

用法: python3 tools/workflow_bench.py [--runs 3] [--only NAME ...] [--json PATH]
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# 名字 -> (命令, 工作目录, 先 touch 的文件)
WORKFLOWS = {
    # 改一行 core 后的最低检查成本:日常编辑循环。
    "check-core": (["cargo", "check", "-q", "-p", "lueying-core"], ".", "crates/core/src/lib.rs"),
    # 改一行 core 后的整仓检查:提交前。
    "check-workspace": (["cargo", "check", "-q", "--workspace"], ".", "crates/core/src/lib.rs"),
    # 测试编译(不跑):CI engine 作业的主体成本。
    "test-build-workspace": (["cargo", "test", "-q", "--workspace", "--no-run"], ".", None),
    # 真跑核心测试。
    "test-core": (["cargo", "test", "-q", "-p", "lueying-core", "--lib"], ".", None),
    # 词典侧 Python 测试。scan2 依赖 pyahocorasick,系统 Python 若无该包可用 PY=... 指定解释器。
    "test-dict-py": (["{py}", "-m", "unittest", "test_dict_build"], "dict/scripts", None),
    # 发版级重编译:改 core 后重建基准器。
    "build-bench-release": (["cargo", "build", "-q", "--release", "-p", "lueying-bench"], ".", "crates/core/src/lib.rs"),
}


def dict_python() -> str | None:
    """找一个装了 pyahocorasick 的解释器;找不到就让该项跳过,而不是记成失败。"""
    for candidate in (os.environ.get("PY"), "/tmp/dvenv/bin/python", sys.executable):
        if candidate and Path(candidate).exists():
            probe = subprocess.run([candidate, "-c", "import ahocorasick"], capture_output=True)
            if probe.returncode == 0:
                return candidate
    return None


def measure(cmd: list[str], cwd: str, dirty: str | None, runs: int) -> dict:
    if dirty:
        path = ROOT / dirty
        if path.exists():
            os.utime(path, None)
    times = []
    for _ in range(runs):
        started = time.perf_counter()
        proc = subprocess.run(cmd, cwd=ROOT / cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        times.append((time.perf_counter() - started) * 1000)
        if proc.returncode != 0:
            return {"cmd": " ".join(cmd), "ok": False, "code": proc.returncode}
    return {
        "cmd": " ".join(cmd),
        "ok": True,
        "first_ms": round(times[0], 1),
        "median_ms": round(statistics.median(times), 1),
        "best_ms": round(min(times), 1),
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--only", nargs="*", default=None)
    parser.add_argument("--json", default="target/workflow-baseline.json")
    args = parser.parse_args()

    names = [n for n in WORKFLOWS if not args.only or n in args.only]
    result = {}
    print(f"{'工作流':<22} {'中位数 ms':>10} {'首轮 ms':>10} {'最好 ms':>10}  状态")
    py = dict_python()
    for name in names:
        cmd, cwd, dirty = WORKFLOWS[name]
        if "{py}" in cmd:
            if py is None:
                print(f"{name:<22} {'-':>10} {'-':>10} {'-':>10}  skipped(没有装 pyahocorasick 的解释器,可用 PY=... 指定)")
                result[name] = {"cmd": " ".join(cmd), "ok": True, "skipped": "pyahocorasick"}
                continue
            cmd = [py if c == "{py}" else c for c in cmd]
        row = measure(cmd, cwd, dirty, args.runs)
        result[name] = row
        if row["ok"]:
            print(f"{name:<22} {row['median_ms']:>10.1f} {row['first_ms']:>10.1f} {row['best_ms']:>10.1f}  ok")
        else:
            print(f"{name:<22} {'-':>10} {'-':>10} {'-':>10}  FAIL code={row['code']}")

    out = ROOT / args.json
    out.parent.mkdir(parents=True, exist_ok=True)
    meta = {
        "runs": args.runs,
        "commit": subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip(),
        "cargo": subprocess.run(["cargo", "--version"], cwd=ROOT, capture_output=True, text=True).stdout.strip(),
        "workflows": result,
    }
    out.write_text(json.dumps(meta, ensure_ascii=False, indent=2))
    print(f"\n基线写入 {out}")
    return 0 if all(v["ok"] for v in result.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())