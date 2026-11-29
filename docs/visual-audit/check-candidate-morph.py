"""Check the 60 Hz glass-down fixture's presented geometry in a Rune JSONL trace."""

import json
import sys


def read_tracks(path):
    keys = ("face", "chev-surface", "chev-left", "chev-right")
    ids, current, frames = {}, {}, []
    with open(path, encoding="utf-8") as stream:
        next(stream)  # Trace header.
        for line in stream:
            frame = json.loads(line)
            for meta in frame.get("m", []):
                leaf = meta["nm"].rsplit("/", 1)[-1]
                name = "selected-cell" if leaf.startswith("cell-0-4-") else leaf
                if name in (*keys, "selected-cell"):
                    if name in ids:
                        raise ValueError(f"{name} remounted in frame {len(frames)}")
                    ids[name] = meta["id"]
            for row in frame.get("e", []):
                current[row[0]] = row[1:5]
            for gone in frame.get("g", []):
                current.pop(gone, None)
            frames.append({name: current[id_] for name, id_ in ids.items()})
    if len(frames) < 100 or len(ids) != len(keys) + 1:
        raise ValueError("Expected the complete glass-down strip -> board -> strip fixture")
    return frames


def center(rect):
    x, y, w, h = rect
    return x + w / 2, y + h / 2


def check(frames):
    heights = [f["chev-surface"][3] for f in frames]
    widths = [f["face"][2] for f in frames]
    # The fixture opens at .25s, closes at 1s, then rests. The rail travels
    # monotonically, while the selected fill intentionally overshoots in both directions.
    narrow, wide = heights[0], heights[57]
    if wide - narrow < 100 or abs(heights[-1] - narrow) > 0.5:
        raise ValueError("The rail did not grow from and return to the cap")
    for segment, sign in [(heights[15:58], 1), (heights[59:], -1)]:
        steps = [(b - a) * sign for a, b in zip(segment, segment[1:])]
        if min(steps) < -0.5 or max(steps) > (wide - narrow) / 2 or sum(s > 1 for s in steps) < 4:
            raise ValueError("The rail snapped or reversed before reaching its endpoint")
    if not (max(widths[16:58]) > widths[57] + 2 and min(widths[60:]) < widths[0] - 2
            and abs(widths[-1] - widths[0]) <= 0.5):
        raise ValueError("The capsule lost its stretch, compression, or resting width")
    for i, f in enumerate(frames):
        for key, target in [("face", center(f["selected-cell"])),
                            ("chev-left", center(frames[0]["chev-left"])),
                            ("chev-right", center(frames[0]["chev-right"]))]:
            if any(abs(a - b) > 1 for a, b in zip(center(f[key]), target)):
                raise ValueError(f"{key} left its centre in frame {i}")
    print(f"{len(frames)} frames: continuous rail, elastic fill, fixed arrow pivots, aligned selection")


if __name__ == "__main__":
    check(read_tracks(sys.argv[1]))
