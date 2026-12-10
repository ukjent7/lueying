"""Check Rune traces for same-slot text swaps and selection across page changes."""

import json
import math
import sys


def check(path, typing):
    live, faces, words, cells = {}, set(), set(), set()
    positions = []
    page_slide = {"left": False, "right": False}
    saw_motion = False
    width = None
    with open(path, encoding="utf-8") as stream:
        header = json.loads(next(stream))
        width = header["width"]
        for frame in map(json.loads, stream):
            for meta in frame.get("m", []):
                name = meta["nm"].rsplit("/", 1)[-1]
                if name == "face":
                    faces.add(meta["id"])
                elif name.startswith("word-"):
                    words.add(name)
                elif name.startswith("cell-0-"):
                    cells.add(meta["id"])
            for row in frame.get("e", []):
                live[row[0]] = row[1:6]
            for gone in frame.get("g", []):
                live.pop(gone, None)
            current_faces = [face for face in faces if face in live]
            if not current_faces:
                raise ValueError(f"{path}: selection disappeared at {frame['t']}")
            if typing and len(current_faces) != 1:
                raise ValueError(f"{path}: typing selection remounted at {frame['t']}")
            # Same-page selection flights intentionally move the fill away
            # from the stationary selected cell. Check alignment for typing
            # (width changes) and across both page changes, where the text
            # identity changes and the fill must snap with it.
            t = frame["t"] / 1000.0
            check_alignment = typing or 0.84 <= t <= 1.45
            centers = [
                (rect[0] + rect[2] / 2, rect[1] + rect[3] / 2)
                for cell in cells
                if (rect := live.get(cell)) is not None
            ]
            for face in current_faces:
                x, y, w, h, opacity = live[face]
                if min(w, h) <= 0 or (typing and opacity < 0.99):
                    raise ValueError(f"{path}: selection is not fully visible at {frame['t']}")
                positions.append((x, y, w, h))
                if check_alignment and centers:
                    fx, fy = x + w / 2, y + h / 2
                    if min(math.hypot(fx - cx, fy - cy) for cx, cy in centers) > 1.5:
                        raise ValueError(
                            f"{path}: selection fill left its page cell at {frame['t']}"
                        )
            if not typing and (0.85 <= t <= 1.05 or 1.25 <= t <= 1.45):
                for cell in cells:
                    if (rect := live.get(cell)) is not None:
                        if rect[0] < 0:
                            page_slide["left"] = True
                        if rect[0] + rect[2] > width:
                            page_slide["right"] = True
            if typing and frame["quality"]["animating"]:
                saw_motion = True
    if header["hz"] != 60 or len(positions) < 120:
        raise ValueError(f"{path}: expected the complete 60 Hz fixture")
    if typing:
        if len({w for w in words if w.startswith("word-0-1-")}) != 7:
            raise ValueError(f"{path}: expected seven selected-word replacements")
        if len(set(positions)) < 2:
            raise ValueError(f"{path}: replacement words never changed the selection width")
        if not saw_motion:
            raise ValueError(f"{path}: text replacement never animated")
        # 单字和双字只有两个落点。弹簧途中还会经过中间宽度;直接跳变不会。
        if len({round(position[2], 1) for position in positions}) < 4:
            raise ValueError(f"{path}: selection width snapped instead of springing")
    elif not any(w.startswith("word-0-7-") for w in words) or len(set(positions)) <= 4:
        raise ValueError(f"{path}: expected a page change and intermediate selection positions")
    elif not all(page_slide.values()):
        raise ValueError(f"{path}: expected page content to move through both edges")


if __name__ == "__main__":
    check(sys.argv[1], typing=True)
    check(sys.argv[2], typing=False)
    print("Stationary typing and page-change selection checks passed")
