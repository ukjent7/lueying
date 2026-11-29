"""Turn displaced full candidates into alternative typing intentions, without retuning the lexicon."""

import argparse
import json
from pathlib import Path

from compare import STAGES, read


def alternatives(out):
    rows = json.loads((out/"suite.json").read_text()) + json.loads((out/"long.json").read_text())
    intents = set()
    for r in json.loads((out/"changes.json").read_text()):
        if r["arm"] != "combined":
            continue
        old, new = r["before"], r["after"]
        for j,v in enumerate(old):
            if v["full"] and (v["t"] in r["removed"] or (j == 0 and v["t"] != new[0]["t"])):
                intents.add((r["key"],v["t"],rows[r["i"]]["ctx"]))
    return sorted(intents)


if __name__=="__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("out",type=Path)
    p.add_argument("--report",action="store_true")
    a=p.parse_args()
    intents=alternatives(a.out)
    if not a.report:
        (a.out/"rivals.tsv").write_text("".join(f"rival\t{i}\t{k}\t{w}\t{ctx}\n" for i,(k,w,ctx) in enumerate(intents)))
    else:
        before,after=[read(a.out/(arm+"-rivals.jsonl")) for arm in ("base","combined")]
        result=[]
        for (k,w,ctx),b,v in zip(intents,before,after,strict=True):
            assert all((x["key"],x["gold"])==(k,w) for x in (b,v))
            result.append(dict(key=k,word=w,context=ctx,stages={s:[
                [x[s]["hit"]["rank"],x[s]["keys"]] if x[s]["hit"] else None for x in (b,v)] for s in STAGES}))
        (a.out/"rivals.json").write_text(json.dumps(result,ensure_ascii=False,indent=2))
        print(f"{len(result)} paired alternatives")
