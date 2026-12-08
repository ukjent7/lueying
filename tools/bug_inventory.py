#!/usr/bin/env python3
"""重算缺陷清单里「文件仍在」那一列,并把属性测试列接上属性门清单。

两个列的约定:
  * 「文件仍在」说的是**逐个文件**的现状,不是整行一个是非。历史修复大多只改
    少数几个文件,后面重构把这些路径搬走了,所以一行里常常是「还在 2 个、没了 1 个」。
    写成 `是(2/3)` 才不骗人;整行都没了才写 `否(路径已消失)`。
  * 「属性测试」列记的是这条修复有没有对应的属性测试门禁,说法与
    `tools/property-gate.tsv` 里的「属性说明」一致,门禁清单是唯一来源。

用法:
    python3 tools/bug_inventory.py            # 重算并就地写回
    python3 tools/bug_inventory.py --check    # 只校验,不写;不一致时退出码 1
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INVENTORY = ROOT / "tools" / "bug-inventory.tsv"
GATE = ROOT / "tools" / "property-gate.tsv"

HEADER = (
    "# 提交\t日期\t模块\t属性测试\t标题\t涉及文件(前3)\t文件仍在\n"
    "# 「文件仍在」写成 是(还在的文件数/涉及的文件数);整行都没了才写 否(路径已消失)。\n"
    "# 「属性测试」列来自 tools/property-gate.tsv:那条修复有没有对应的属性门禁。\n"
)


def read_rows(path: Path) -> tuple[list[str], list[list[str]]]:
    lines = path.read_text(encoding="utf-8").splitlines()
    comments = [line for line in lines if line.startswith("#")]
    rows = [line.split("\t") for line in lines if line.strip() and not line.startswith("#")]
    return comments, rows


def gate_properties(path: Path) -> dict[str, str]:
    """修复提交前缀 -> 属性说明。"""
    result: dict[str, str] = {}
    if not path.is_file():
        return result
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        parts = line.split("\t")
        if len(parts) < 4:
            continue
        result[parts[0].strip()] = parts[3].strip()
    return result


def split_files(cell: str) -> list[str]:
    return [item.strip() for item in cell.split(",") if item.strip()]


def survival(cell: str, root: Path) -> str:
    files = split_files(cell)
    if not files:
        return "否(路径已消失)"
    alive = sum(1 for rel in files if (root / rel).exists())
    if alive == 0:
        return "否(路径已消失)"
    return f"是({alive}/{len(files)})"


def rewrite(rows: list[list[str]], root: Path, gate: dict[str, str]) -> list[list[str]]:
    out = []
    for row in rows:
        row = list(row) + [""] * (7 - len(row))
        row[3] = gate.get(row[0][:8], row[3] or "")
        row[6] = survival(row[5], root)
        out.append(row[:7])
    return out


def missing_gate_rows(rows: list[list[str]], gate: dict[str, str]) -> list[str]:
    """属性门里引用、缺陷清单里却没有的修复提交。

    清单按提交信息里的「修复」收条目,门禁却可以指向任何提交。两边对不上时
    这里必须报出来,不然门禁那一行的「属性说明」永远填不上。
    """
    known = {row[0][:8] for row in rows}
    return [prefix for prefix in gate if prefix not in known]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true", help="只校验,不写回")
    args = parser.parse_args()

    if not INVENTORY.is_file():
        print(f"缺清单: {INVENTORY}", file=sys.stderr)
        return 1

    _, rows = read_rows(INVENTORY)
    gate = gate_properties(GATE)
    updated = rewrite(rows, ROOT, gate)

    missing = missing_gate_rows(updated, gate)
    if missing:
        print(
            "属性门引用的修复提交不在缺陷清单里: " + ", ".join(missing),
            file=sys.stderr,
        )

    text = HEADER + "".join("\t".join(row) + "\n" for row in updated)
    if args.check:
        current = INVENTORY.read_text(encoding="utf-8")
        if current != text:
            print("缺陷清单与当前代码不同步,跑 python3 tools/bug_inventory.py", file=sys.stderr)
            return 1
        if missing:
            return 1
        print(f"OK {len(updated)} 行与当前代码同步")
        return 0

    INVENTORY.write_text(text, encoding="utf-8")
    alive = sum(1 for row in updated if row[6].startswith("是"))
    gone = len(updated) - alive
    print(f"{len(updated)} 行:还在 {alive},路径已消失 {gone}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
