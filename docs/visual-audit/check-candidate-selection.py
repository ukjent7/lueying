"""Check Rune traces for stationary text updates and selection across page changes."""

import json
import sys


def check(path, typing):
    live, faces, words = {}, set(), set()
    positions = []
    with open(path, encoding="utf-8") as stream:
        header = json.loads(next(stream))
        for frame in map(json.loads, stream):
            for meta in frame.get("m", []):
                name = meta["nm"].rsplit("/", 1)[-1]
                if name == "face":
                    faces.add(meta["id"])
                elif name.startswith("word-"):
                    words.add(name)
            for row in frame.get("e", []):
                live[row[0]] = row[1:6]
            for gone in frame.get("g", []):
                live.pop(gone, None)
            if len(faces) != 1 or not faces.issubset(live):
                raise ValueError(f"{path}: selection disappeared or remounted at {frame['t']}")
            x, y, w, h, opacity = live[next(iter(faces))]
            if min(w, h) <= 0 or opacity < 0.99:
                raise ValueError(f"{path}: selection is not fully visible at {frame['t']}")
            positions.append((x, y, w, h))
            if typing and frame["quality"]["animating"]:
                raise ValueError(f"{path}: text-only update started motion at {frame['t']}")
    if header["hz"] != 60 or len(positions) < 120:
        raise ValueError(f"{path}: expected the complete 60 Hz fixture")
    if typing:
        if len({w for w in words if w.startswith("word-0-0-")}) != 7 or len(set(positions)) != 1:
            raise ValueError(f"{path}: expected six word replacements with a stationary selection")
    elif not any(w.startswith("word-0-7-") for w in words) or len(set(positions)) <= 4:
        raise ValueError(f"{path}: expected a page change and intermediate selection positions")


if __name__ == "__main__":
    check(sys.argv[1], typing=True)
    check(sys.argv[2], typing=False)
    print("Stationary typing and page-change selection checks passed")
