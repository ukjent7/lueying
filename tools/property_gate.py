#!/usr/bin/env python3
"""属性门:证明一条属性「在修复前的代码上失败、现在通过」。

社区的验收只有一条:属性必须在修复前的提交上失败,否则它可能真空为真、或者根本没覆盖
那个 bug。语义要点:拿**现在这份测试**去跑**修复前的代码**——用父提交自带的测试不算数,
因为当时的测试常带着已知失败台账(ratchet),它本来就会过。

做法:
  1. 在临时 worktree 里检出该修复的父提交;
  2. 把清单里声明的测试文件从当前树覆盖进去;
  3. 跑该测试,期望非零;
  4. 在当前树跑同一测试,期望为零。

两个坑(都实际踩过):
  - 父提交与当前树**不能共用 CARGO_TARGET_DIR**。同名同版本的包在两个 checkout 之间会
    拿到同一份产物,于是「现在」那一侧其实在跑父提交的代码,结论完全反了。父提交固定用
    独立目录(默认 /home/kk/lueying-ime/target-gate),当前树用调用方默认的 target。
  - 用父提交自带的测试文件会得到假阴性(ratchet),所以必须覆盖成当前版本。

清单 tools/property-gate.tsv, 每行: 修复提交<TAB>包名<TAB>测试过滤器<TAB>属性说明<TAB>测试文件(逗号分隔)
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
# 父提交那一侧必须用**独立的** CARGO_TARGET_DIR(见下面的坑)。默认放在仓库自己的
# target/ 下,换台机器也能跑;要指到别处就用 PROPERTY_GATE_TARGET 覆盖。
PARENT_TARGET = os.environ.get(
    "PROPERTY_GATE_TARGET", str(ROOT / "target" / "property-gate-parent")
)


def declare_module(tree: Path, rel: str) -> None:
    """把 <crate>/src/<name>.rs 注册进父提交的 lib.rs。

    修复提交常常连带新增测试模块,父提交那时既没有文件也没有 mod 声明;只拷文件不注册,
    测试根本不会被编译,门禁会得到假的「修复前也过」。
    """
    path = Path(rel)
    if path.parent.name != "src" or path.name in ("lib.rs", "main.rs"):
        return
    lib = tree / path.parent / "lib.rs"
    if not lib.exists():
        return
    name = path.stem
    text = lib.read_text(encoding="utf-8")
    if f"mod {name};" in text:
        return
    lib.write_text(text + f"\n#[cfg(test)]\nmod {name};\n", encoding="utf-8")


def run_test(cwd: Path, pkg: str, filt: str, target: str | None) -> tuple[int, str]:
    env = dict(os.environ, CARGO_TERM_COLOR="never")
    if target:
        env["CARGO_TARGET_DIR"] = target
    else:
        env.pop("CARGO_TARGET_DIR", None)
    proc = subprocess.run(
        ["cargo", "test", "-q", "-p", pkg, "--lib", filt],
        cwd=cwd, env=env, capture_output=True, text=True,
    )
    return proc.returncode, (proc.stdout + proc.stderr)[-400:]


def is_compile_error(tail: str) -> bool:
    """区分「属性断言失败」和「根本没编过」。

    编译错误也会让 cargo 返回非零,当成「修复前失败」就是把门禁变成空转:
    这条属性压根没跑起来,却算成了合格。
    """
    markers = ("could not compile", "error[E", "error: aborting", "unresolved import")
    return any(marker in tail for marker in markers)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--list", default="tools/property-gate.tsv")
    parser.add_argument("--only", default=None)
    args = parser.parse_args()

    rows = []
    for line in (ROOT / args.list).read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        rows.append((line.split("\t") + ["", "", "", "", ""])[:5])
    if args.only:
        rows = [r for r in rows if r[0].startswith(args.only)]
    if not rows:
        print("清单为空")
        return 1

    ok_all = True
    for fix, pkg, filt, note, files in rows:
        tmp = Path(tempfile.mkdtemp(prefix="gate-"))
        try:
            add = subprocess.run(["git", "worktree", "add", "--detach", str(tmp), f"{fix}^"],
                                 cwd=ROOT, capture_output=True, text=True)
            if add.returncode != 0:
                print(f"{fix[:8]} 检出父提交失败: {add.stderr.strip()[:200]}")
                ok_all = False
                continue
            missing = False
            for rel in [f.strip() for f in files.split(",") if f.strip()]:
                src, dst = ROOT / rel, tmp / rel
                if not src.exists():
                    print(f"{fix[:8]} 测试文件不存在: {rel}")
                    ok_all = False
                    missing = True
                    continue
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(src, dst)
                declare_module(tmp, rel)
            if missing:
                print(f"{fix[:8]}  测试文件缺失,这一行判据无效")
                continue
            before_code, before_tail = run_test(tmp, pkg, filt, PARENT_TARGET)
            after_code, after_tail = run_test(ROOT, pkg, filt, None)
            if before_code != 0 and after_code == 0:
                if is_compile_error(before_tail):
                    verdict = "修复前编不过(判据无效,不算合格)"
                else:
                    verdict = "合格"
            elif before_code == 0:
                verdict = "修复前也过(属性没覆盖该 bug)"
            else:
                verdict = "现在也挂"
            print(f"{fix[:8]}  {pkg:16s} {filt:22s} 修复前={before_code:3d} 现在={after_code:3d}  {verdict}  {note}")
            if verdict != "合格":
                print("  修复前:", before_tail.replace("\n", " | ")[-220:])
                print("  现在  :", after_tail.replace("\n", " | ")[-220:])
            ok_all = ok_all and verdict == "合格"
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(tmp)], cwd=ROOT,
                           capture_output=True, text=True)
            shutil.rmtree(tmp, ignore_errors=True)

    return 0 if ok_all else 1


if __name__ == "__main__":
    raise SystemExit(main())