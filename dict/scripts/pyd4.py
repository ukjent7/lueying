#!/usr/bin/env python3
"""PYD4 打包入口。编码实现见 `scripts/experiments/pyd4_encode.py`。

build.py 在写出 `.pyd3` 之后调用 `pack_pyd4`，产物与 PYD3 逐条等价（自校验）。
"""

from __future__ import annotations

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "experiments"))

import pyd4_encode  # noqa: E402

# 逐条等价自校验要跑满全部读音对：main 档（611,529 个读音对）实测 4.8 秒，发版必须开；
# 本地反复调构建时置 `LY_PYD4_NOCHECK=1` 跳过。
NOCHECK = os.environ.get("LY_PYD4_NOCHECK") == "1"


def pack_pyd4(src: str, dst: str, check: bool | None = None) -> dict:
    """把 `src`（PYD3）编码成 PYD4 写到 `dst`，返回统计。"""
    blob = open(src, "rb").read()
    lay = pyd4_encode.read_pyd3(blob)
    out, parts = pyd4_encode.build(lay)
    with open(dst, "wb") as f:
        f.write(out)
    if check if check is not None else not NOCHECK:
        pyd4_encode.verify(lay, out)
    return {
        "words": lay["count"],
        "records": lay["records"],
        "buckets": len(lay["buckets"]),
        "bytes": len(out),
        "mib": len(out) / 2**20,
        "ratio": 1 - len(out) / len(blob) if blob else 0.0,
        "parts": parts,
    }
