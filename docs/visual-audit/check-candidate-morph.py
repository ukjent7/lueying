"""Check presented geometry in the 60 Hz Rune candidate morph fixtures."""

import json
import sys


def read_tracks(path, *, with_hits=False):
    keys = ("body", "face", "chev-surface", "chev-left", "chev-right")
    if with_hits:
        keys += ("chev", "rail-hit")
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
        raise ValueError("Expected the complete strip and board fixture")
    return frames


def center(rect):
    x, y, w, h = rect
    return x + w / 2, y + h / 2


def check_reverse(frames, *, above=False, reduced=False):
    bodies = [f["body"] for f in frames]
    edge = bodies[0][1] + (bodies[0][3] if above else 0)
    edge_error = max(abs(y + (h if above else 0) - edge) for _, y, _, h in bodies)
    selection_error = max(
        abs(a - b)
        for f in frames
        for a, b in zip(center(f["face"]), center(f["selected-cell"]))
    )
    if edge_error > 1 or selection_error > 1:
        raise ValueError("The anchored edge or the selection drifted")
    for i, frame in enumerate(frames):
        if any(abs(a - b) > 1 for a, b in zip(frame["rail-hit"], frame["chev-surface"])):
            raise ValueError(f"The rail hit target left its surface in frame {i}")
        arrow = [center(frame[key]) for key in ("chev-left", "chev-right")]
        if any(abs(at - (a + b) / 2) > 1 for at, a, b in zip(center(frame["chev"]), *arrow)):
            raise ValueError(f"The button hit target left its arrow in frame {i}")
    for key in ("body", "chev-surface"):
        heights = [f[key][3] for f in frames]
        closed, opened = heights[0], heights[59]
        if opened - closed < 100 or abs(heights[-1] - closed) > 0.5:
            raise ValueError(f"{key} did not reach both endpoints")
        if reduced:
            if set(heights) != {closed, opened}:
                raise ValueError(f"{key} showed intermediate heights with Reduce Motion")
            continue
        # Close at frame 21, reopen at frame 27. Each reversal starts between
        # endpoints, then travels in the new direction before the next input.
        before_close, before_reopen = heights[21], heights[27]
        if not closed < before_reopen < before_close < opened:
            raise ValueError(f"{key} did not reverse from an intermediate height")
        if not (heights[22] < before_close and heights[29] > before_reopen):
            raise ValueError(f"{key} responded late to a reversal")
        if max(abs(b - a) for a, b in zip(heights, heights[1:])) > (opened - closed) / 2:
            raise ValueError(f"{key} jumped between frames")
    print(f"{len(frames)} frames: edge drift {edge_error:.2f} pt, selection drift {selection_error:.2f} pt"
          + (", endpoint-only Reduce Motion" if reduced else ", both reversals continuous"))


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
    if len(sys.argv) == 2:
        check(read_tracks(sys.argv[1]))
    elif len(sys.argv) == 5 and sys.argv[1] == "--reverse":
        check_reverse(read_tracks(sys.argv[2], with_hits=True))
        check_reverse(read_tracks(sys.argv[3], with_hits=True), above=True)
        check_reverse(read_tracks(sys.argv[4], with_hits=True), reduced=True)
    else:
        raise SystemExit("usage: check-candidate-morph.py TRACE | --reverse DOWN UP REDUCED")
