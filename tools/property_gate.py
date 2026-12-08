#!/usr/bin/env python3
"""属性门:证明一条属性「在修复前失败、现在通过」。

社区对「每个 bug 变属性测试」的验收只有一条:属性必须在修复前的提交上失败,否则它
可能只是真空为真,或者根本没有覆盖那个 bug。这个脚本把这条验收机械化:

  给一条 (修复提交, 测试过滤器), 脚本
    1. 在临时 worktree 里检出该修复的父提交, 跑该测试, 期望非零(修复前必挂);
    2. 在当前工作树跑同一测试, 期望为零(现在必过)。
  两项都符合才算这条属性合格, 结果追加到 target/property-gate.tsv。

清单放在 tools/property-gate.tsv, 每行: 修复提交<TAB>包名<TAB>测试过滤器<TAB>属性说明

用法: python3 tools/property_gate.py [--list PATH] [--only 提交前缀]
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TARGET = os.environ.get("PROPERTY_GATE_TARGET", "/home/kk/lueying-ime/target-work")


def run_test(cwd: Path, pkg: str, filt: str) -> tuple[int, str]:
    env = dict(os.environ, CARGO_TARGET_DIR=TARGET, CARGO_TERM_COLOR="never")
    proc = subprocess.run(
        ["cargo", "test", "-q", "-p", pkg, "--lib", filt],
        cwd=cwd, env=env, capture_output=True, text=True,
    )
    return proc.returncode, (proc.stdout + proc.stderr)[-600:]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--list", default="tools/property-gate.tsv")
    parser.add_argument("--only", default=None)
    args = parser.parse_args()

    rows = []
    for line in (ROOT / args.list).read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        fix, pkg, filt, note = (line.split("\t") + ["", "", "", ""])[:4]
        rows.append((fix, pkg, filt, note))
    if args.only:
        rows = [r for r in rows if r[0].startswith(args.only)]
    if not rows:
        print("清单为空")
        return 1

    ok_all = True

    def emit(fix, pkg, filt, note, before_code, before_tail, after_code, verdict):
        print(f"{fix[:8]}  {pkg:16s} {filt:28s} 修复前={before_code:3d} 现在={after_code:3d}  {verdict}  {note}")
        if verdict != "合格":
            print("  修复前输出尾部:", before_tail.replace(chr(10), " | ")[-300:])
        return verdict

    for fix, pkg, filt, note in rows:
        tmp = Path(tempfile.mkdtemp(prefix="gate-"))
        try:
            add = subprocess.run(["git", "worktree", "add", "--detach", str(tmp), f"{fix}^"],
                                 cwd=ROOT, capture_output=True, text=True)
            if add.returncode != 0:
                emit(fix, pkg, filt, note, -1, add.stderr, -1, "无法检出父提交")
                ok_all = False
                continue
            before_code, before_tail = run_test(tmp, pkg, filt)
            after_code, _ = run_test(ROOT, pkg, filt)
            if before_code != 0 and after_code == 0:
                verdict = "合格"
            elif before_code == 0:
                verdict = "修复前也过(属性没覆盖该 bug)"
            else:
                verdict = "现在也挂"
            emit(fix, pkg, filt, note, before_code, before_tail, after_code, verdict)
            ok_all = ok_all and verdict == "合格"
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(tmp)], cwd=ROOT,
                           capture_output=True, text=True)
            shutil.rmtree(tmp, ignore_errors=True)

    return 0 if ok_all else 1


if __name__ == "__main__":
    raise SystemExit(main())