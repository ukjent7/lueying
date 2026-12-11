#!/usr/bin/env python3
"""工作流基准:先量,再谈提速。

四项硬要求的共同前提是「有基准」——没有基准,提速结论不可证伪,删除无法判断是否搞坏,
属性测试不知道自己在守护什么。这里把会被反复执行的工作流逐个计时,写一份
`target/workflow-baseline.json`;任何提速或瘦身提交都拿它做前后对照。

口径:
  - 需要「改一行再重编译」的项先 touch 一只叶子源文件,单独量一次脏构建;
    touch 只动 mtime,不改内容。
  - 脏构建之后,再跑 --runs 次热检查,只报这组热检查的首轮、中位数和最好值。
    两类数字不混在一起:脏构建回答「改一行要等多久」,热检查回答「已编译后再跑多快」。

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
    """找一个装了 pyahocorasick 的解释器;找不到就让该项跳过,而不是记成失败。

    候选有三处:环境变量 PY 指定的解释器、仓库自己的 .venv/,以及当前解释器。
    机器专属的绝对路径不留在这里 —— 换台机器这个脚本就该找不到,而不是
    悄悄量到别人的环境。
    """
    candidates = [os.environ.get("PY"), str(ROOT / ".venv" / "bin" / "python"), sys.executable]
    for candidate in candidates:
        if candidate and Path(candidate).exists():
            probe = subprocess.run([candidate, "-c", "import ahocorasick"], capture_output=True)
            if probe.returncode == 0:
                return candidate
    return None


def toolchain_channel() -> str:
    """rust-toolchain.toml 里钉的通道;读不到就空着。"""
    path = ROOT / "rust-toolchain.toml"
    if not path.is_file():
        return ""
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.strip().startswith("channel"):
            return line.split("=", 1)[1].strip().strip('"')
    return ""


def timed(cmd: list[str], cwd: str) -> tuple[float, int]:
    started = time.perf_counter()
    proc = subprocess.run(cmd, cwd=ROOT / cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return (time.perf_counter() - started) * 1000, proc.returncode


def measure(cmd: list[str], cwd: str, dirty: str | None, runs: int) -> dict:
    row: dict = {"cmd": " ".join(cmd), "ok": True}
    if dirty:
        path = ROOT / dirty
        if path.exists():
            # 只动 mtime,保证这一次量的确实是重编译,而不是 cargo 的空转缓存。
            os.utime(path, None)
            dirty_ms, code = timed(cmd, cwd)
            if code:
                return {**row, "ok": False, "phase": "dirty", "code": code}
            row["dirty_ms"] = round(dirty_ms, 1)
    warm: list[float] = []
    for _ in range(runs):
        warm_ms, code = timed(cmd, cwd)
        if code:
            return {**row, "ok": False, "phase": "warm", "code": code,
                    "warm_ms": [round(value, 1) for value in warm]}
        warm.append(warm_ms)
    row.update({
        "warm_runs": len(warm),
        "warm_first_ms": round(warm[0], 1),
        "warm_median_ms": round(statistics.median(warm), 1),
        "warm_best_ms": round(min(warm), 1),
        "warm_ms": [round(value, 1) for value in warm],
    })
    return row


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--only", nargs="*", default=None)
    parser.add_argument("--json", default="target/workflow-baseline.json")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be >= 1")

    names = [n for n in WORKFLOWS if not args.only or n in args.only]
    result = {}
    print(f"{'工作流':<22} {'脏构建 ms':>10} {'热检查中位':>10} {'热检查最好':>10}  状态")
    py = dict_python()
    for name in names:
        cmd, cwd, dirty = WORKFLOWS[name]
        if "{py}" in cmd:
            if py is None:
                print(f"{name:<22} {'-':>10} {'-':>10} {'-':>10}  skipped(没有装 pyahocorasick 的解释器,可用 PY=... 指定)")
                # 跳过不是成功:ok 记 None,汇总时单独数,别让它冒充通过。
                result[name] = {
                    "cmd": " ".join(cmd).replace("{py}", "<python>"),
                    "ok": None,
                    "skipped": "pyahocorasick",
                }
                continue
            cmd = [py if c == "{py}" else c for c in cmd]
        row = measure(cmd, cwd, dirty, args.runs)
        result[name] = row
        if row["ok"]:
            dirty_ms = f"{row['dirty_ms']:>10.1f}" if "dirty_ms" in row else f"{'-':>10}"
            print(f"{name:<22} {dirty_ms} {row['warm_median_ms']:>10.1f} "
                  f"{row['warm_best_ms']:>10.1f}  ok")
        else:
            print(f"{name:<22} {'-':>10} {'-':>10} {'-':>10}  "
                  f"FAIL {row.get('phase', 'run')} code={row['code']}")

    out = ROOT / args.json
    out.parent.mkdir(parents=True, exist_ok=True)
    meta = {
        "runs": args.runs,
        "commit": subprocess.run(["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, capture_output=True, text=True).stdout.strip(),
        # 版本要连工具链一起记:PATH 里的 cargo 未必是项目 pin 的那一个。
        "cargo": subprocess.run(["cargo", "--version"], cwd=ROOT, capture_output=True, text=True).stdout.strip(),
        "rustc": subprocess.run(["rustc", "--version"], cwd=ROOT, capture_output=True, text=True).stdout.strip(),
        "toolchain": toolchain_channel(),
        "workflows": result,
    }
    out.write_text(json.dumps(meta, ensure_ascii=False, indent=2))
    failed = [name for name, row in result.items() if row["ok"] is False]
    skipped = [name for name, row in result.items() if row["ok"] is None]
    print(f"\n基线写入 {out}")
    if skipped:
        print(f"跳过 {len(skipped)} 项: {', '.join(skipped)}")
    if failed:
        print(f"失败 {len(failed)} 项: {', '.join(failed)}")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())