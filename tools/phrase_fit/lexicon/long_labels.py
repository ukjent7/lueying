"""Independent longer UI labels; intentionally do not filter for a transplanted entry."""

import argparse
import json
from collections import defaultdict
from pathlib import Path

from terms import HAN, flatten, original, reading, source_units


def prepare(root, out):
    vocab = defaultdict(dict)
    for w,k,f in original(root):
        vocab[w][k] = f
    table = flatten(root,vocab)
    labels = {t.translate(table) for po,t in source_units(root,"fcitx5")
              if po and 6<=len(t)<=12 and HAN.fullmatch(t)}
    rows = []
    for t in sorted(labels):
        if all(ch in vocab for ch in t) and (k:=reading(t,vocab)):
            rows.append(dict(group="other-long",cat="ui",key=k.replace("'",""),gold=t,ctx=""))
    (out/"long.json").write_text(json.dumps(rows,ensure_ascii=False))
    (out/"long.tsv").write_text("".join(f"other-long:ui\t{i}\t{r['key']}\t{r['gold']}\n" for i,r in enumerate(rows)))
    print(f"{len(rows)} / {len(labels)} longer labels scorable")


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("root",type=Path)
    p.add_argument("out",type=Path)
    a=p.parse_args()
    prepare(a.root,a.out)
