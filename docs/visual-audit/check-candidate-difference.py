"""Check the 60 Hz normal/reduced candidate difference preview traces."""

import json
import sys


def check(path, reduced):
    meta, live = {}, {}
    first, changed = [], []
    with open(path, encoding="utf-8") as stream:
        assert json.loads(next(stream))["hz"] == 60
        for frame in map(json.loads, stream):
            t = frame["t"] / 1000.0
            for item in frame.get("m", []):
                meta[item["id"]] = (item["nm"], item.get("pv"))
            for row in frame.get("e", []):
                live[row[0]] = row[1:6]
            for gone in frame.get("g", []):
                live.pop(gone, None)
            markers = {
                name: (identity, parent)
                for identity, (name, parent) in meta.items()
                if name.endswith("/sentence-diff") and identity in live
            }
            if t < 0.23 or t >= 1.04:
                assert not markers, (t, markers)
            for name, (identity, parent) in markers.items():
                assert any(text in name for text in ("联系邮箱", "你家", "联系地址")), name
                x, y, width, height, opacity = live[identity]
                if 0.68 <= t < 0.81 or reduced:
                    cx, cy, cw, ch, _ = live[parent]
                    assert width > 1 and height > 0, (name, t, live[identity])
                    assert cx - 1 <= x < x + width <= cx + cw + 1, (name, t)
                    assert cy - 1 <= y < y + height <= cy + ch + 1, (name, t)
                if "联系邮箱" in name:
                    first.append((t, identity, opacity))
                if "联系地址" in name:
                    changed.append((t, opacity))

    assert len(first) >= 20 and len({identity for _, identity, _ in first}) == 1, first
    assert max(t for t, _, _ in first) < 0.85, first[-1]
    final = max(a for _, _, a in first)
    assert final > 0.45, final
    if reduced:
        assert min(a for _, _, a in first) >= final * 0.95, first
    else:
        assert all(a < 0.06 for t, _, a in first if t < 0.52), first
        assert any(0.08 < a < final * 0.90 for _, _, a in first), first
        assert all(right + 0.02 >= left for (_, _, left), (_, _, right) in zip(first, first[1:])), first
        assert any(t < 0.78 and a >= final * 0.95 for t, _, a in first), first
    assert changed and changed[0][0] < 0.85, changed
    assert min(a for _, a in changed) >= final * 0.95, changed
    print(f"{path}: reveal once, aligned cue, instant text update, no cue on strip")


if __name__ == "__main__":
    check(sys.argv[1], reduced=False)
    check(sys.argv[2], reduced=True)
