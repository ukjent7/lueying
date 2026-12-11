"""Shared JSONL trace helpers for the candidate visual-audit checks.

The three `check-candidate-*.py` scripts read the same 60 Hz Rune trace shape:
a header line, then frames with `m` (mount metadata), `e` (element rects) and
`g` (gone ids). Keeping the parser and the live-rect update in one place means
a field rename or a header change is fixed once, not three times.
"""

from __future__ import annotations

import json


def read_trace(path):
    """Return `(header, frame_iterator)` without materialising the whole trace."""
    stream = open(path, encoding="utf-8")
    try:
        header = json.loads(next(stream))
    except BaseException:
        stream.close()
        raise

    def frames():
        try:
            for line in stream:
                yield json.loads(line)
        finally:
            stream.close()

    return header, frames()


def leaf(name: str) -> str:
    """Last path segment of a Rune control name."""
    return name.rsplit("/", 1)[-1]


def apply_frame(frame: dict, live: dict) -> None:
    """Apply one frame's rect updates and removals to the live id -> rect map."""
    for row in frame.get("e", []):
        live[row[0]] = row[1:]
    for gone in frame.get("g", []):
        live.pop(gone, None)


def center(rect) -> tuple[float, float]:
    x, y, width, height = rect[:4]
    return x + width / 2, y + height / 2
