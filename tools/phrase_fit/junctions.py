"""Extract pairs for the offline 8M control; never use the expected answer."""

import sys
from pathlib import Path

from replay import WINDOW, eligible, read_cases


def pairs(paths):
    for path in paths:
        for case in read_cases(path):
            if not case["ctx"] and not case["skip"]:
                for stage in ("engine", "settled"):
                    for c in case[stage][:WINDOW]:
                        if eligible(c):
                            yield tuple(c["w"])


if __name__ == "__main__":
    for left, right in sorted(set(pairs(map(Path, sys.argv[1:])))):
        print(left, right, sep="\t")
