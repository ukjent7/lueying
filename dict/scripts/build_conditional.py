"""Extract continuous Han runs from training-only JSONL (field t), one run per line.

python3 dict/scripts/build_conditional.py TRAIN/*.jsonl > runs.txt
cargo run --release -p lueying-dict --example build_conditional -- data/main.pyd4 runs.txt data/conditional.bin
"""
import json
import re
import sys

runs = re.compile(r"[一-鿿]+[。！？!?]?")
for source in sys.argv[1:]:
    with open(source, encoding="utf-8") as stream:
        for line in stream:
            for match in runs.finditer(json.loads(line)["t"]):
                print(match[0])
