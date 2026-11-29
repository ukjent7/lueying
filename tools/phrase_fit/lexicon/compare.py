"""Paired dictionary recall/ranking replay. A better rank for a donor is not a held-out win."""

import argparse
import hashlib
import json
from collections import Counter, defaultdict
from pathlib import Path

from terms import sha

ARMS = ("domain", "general", "combined", "exact-only")
STAGES = ("engine", "settled")
NORMAL = str.maketrans("她它地得", "他他的的")


def read(path):
    with path.open() as f:
        return [json.loads(l) for l in f]


def choose(r, b, after, keys):
    if r["ctx"] or r["key"] not in keys or b["fixed"] or after["fixed"] or not b["page"]:
        return b
    top = b["page"][0]
    if (top["full"] and top["exact"] and top["w"] == [top["t"]] and top["freq"] > 0
            or any(c["protected"] for c in b["page"])):
        return b
    return after


def facts(r, b, a):
    before, after, gold = b["hit"], a["hit"], r["gold"]
    c = Counter(n=1, before_pool=bool(before), after_pool=bool(after),
                recalled=not before and bool(after), lost_pool=bool(before) and not after)
    if before and after:
        c.update(better_rank=after["rank"] < before["rank"], worse_rank=after["rank"] > before["rank"],
                 pieces_to_entry=len(before["w"]) > 1 and after["w"] == [gold] and after["freq"] > 0)
        if "keys" in b:
            c.update(saved=b["keys"] > a["keys"], hurt=b["keys"] < a["keys"], net_keys=b["keys"]-a["keys"])
    single = bool(after and after["w"] == [gold] and after["freq"] > 0)
    c.update(single=single, exact_single=bool(single and after["exact"]),
             before_direct5=bool(before and before["rank"] <= 5),
             after_direct5=bool(after and after["rank"] <= 5))
    for n in (1,5):
        for name, norm in (("strict",lambda t:t), ("norm",lambda t:t.translate(NORMAL))):
            b_hit, a_hit = (any(norm(t)==norm(gold) for t in p["visible"][:n]) for p in (b,a))
            metric = name+str(n)
            c.update({metric+"_before":b_hit,metric+"_after":a_hit,metric+"_wins":a_hit and not b_hit,
                      metric+"_losses":b_hit and not a_hit})
    return c


def replay(root, out):
    rows = json.loads((out/"suite.json").read_text()) + json.loads((out/"long.json").read_text())
    d = json.loads((out/"dictionary.json").read_text())
    donors = {w for w,_ in d["combined"]["entries"]}
    keys = {k for _,s in d["combined"]["entries"] for k in (s,s.replace("'",""))}
    streams = {arm:read(out/(arm+".jsonl")) + read(out/(arm+"-long.jsonl")) for arm in ("base", *ARMS[:-1])}
    assert all(len(s) == len(rows) for s in streams.values())
    # Original main runs predate clock injection. Replace ONLY the actual dynamic
    # item with its fixed-clock recapture, never alter the other paired observations.
    clock = {arm:out/(arm+"-clock.jsonl") for arm in streams}
    if any(p.exists() for p in clock.values()):
        for arm,p in clock.items():
            replacement, = read(p)
            i, = (j for j,x in enumerate(streams[arm]) if any(x[s]["fixed"] for s in STAGES))
            old = streams[arm][i]
            assert all(old[k] == replacement[k] for k in ("cat","key","gold"))
            assert all(old[s]["visible"] == replacement[s]["visible"] for s in STAGES)
            streams[arm][i] = replacement
    public = iter(read(root/"target/phrase-fit-v1/nightly.jsonl"))
    pairs, changes = defaultdict(Counter), []
    review = set()
    for i,r in enumerate(rows):
        if r["group"] == "nightly":
            old = next(public)
            assert (old["input"],old["expected"],old["ctx"]) == (r["key"],r["gold"],r["ctx"])
            for s in STAGES:
                assert streams["base"][i][s]["visible"] == [c["t"] for c in old[s] if c["eval"]][:5]
        for arm in streams:
            x = streams[arm][i]
            assert (r["key"],r["gold"],r["group"]+":"+r["cat"]) == (x["key"],x["gold"],x["cat"])
            for s in STAGES:
                h = x[s]["hit"]
                if h and r["group"] != "nightly":
                    assert x[s]["keys"] == 1 + (h["rank"]-1)//5
        for s in STAGES:
            b = streams["base"][i][s]
            for arm in ARMS:
                a = (choose(r,b,streams["combined"][i][s],keys) if arm == "exact-only" else streams[arm][i][s])
                c = facts(r,b,a)
                bp, ap = ([v["t"] for v in p["page"]] for p in (b,a))
                c.update(changed=bp != ap, head_change=bp[:1]!=ap[:1])
                if bp != ap:
                    entered, gone = set(ap)-set(bp), set(bp)-set(ap)
                    c.update(added_terms=len(entered & donors), removed_terms=len(gone & donors))
                    changes.append(dict(i=i, group=r["group"], cat=r["cat"], stage=s, arm=arm, key=r["key"],
                        gold=r["gold"], before=b["page"], after=a["page"], old_hit=b["hit"], new_hit=a["hit"],
                        new=sorted(entered), removed=sorted(gone)))
                    # Review linguistic readability separately from phonetic suitability,
                    # which is checked by input-specific exact/fuzzy and accuracy metrics.
                    for t in set(bp+ap):
                        review.add((r["ctx"],t))
                for group in (r["group"], r["group"]+":"+r["cat"]):
                    pairs[group,s,arm].update(c)
                if r["group"] == "other-project":
                    pairs["other-project:"+("admitted" if r["gold"] in donors else "other"),s,arm].update(c)
    assert next(public,None) is None
    sheet = sorted(review,key=lambda p:hashlib.sha256(("lx6:"+p[0]+"\t"+p[1]).encode()).digest())
    ballot = "".join(f"{i}\t{ctx}\t{t}\n" for i,(ctx,t) in enumerate(sheet,1))
    (out/"review.ballot").write_text(ballot)
    (out/"changes.json").write_text(json.dumps(changes,ensure_ascii=False,separators=(",",":")))
    (out/"result.json").write_text(json.dumps({"counts":{" ".join(k):dict(v) for k,v in pairs.items()},
        "inputs":{k+suffix:sha(out/(k+suffix+".jsonl")) for k in streams for suffix in ("","-long","-clock")
                  if (out/(k+suffix+".jsonl")).exists()},"ballot":sha(out/"review.ballot")},
        ensure_ascii=False,sort_keys=True,indent=2))


def audit(out, marks):
    ballot = out/"review.ballot"
    sheet = [tuple(l.split("\t")[1:]) for l in ballot.read_text().splitlines()]
    header, *lines = marks.read_text().splitlines()
    assert header == "# ballot-sha256 " + sha(ballot)
    grades = {}
    for l in lines:
        if l and not l.startswith("#"):
            cat, *numbers = l.split()
            assert cat in ("ok","weak","uncertain")
            for idx in map(int,numbers):
                assert 1 <= idx <= len(sheet) and sheet[idx-1] not in grades
                grades[sheet[idx-1]] = cat
    assert grades.keys()==set(sheet), (len(grades),len(sheet))
    rows = json.loads((out/"suite.json").read_text()) + json.loads((out/"long.json").read_text())
    totals = defaultdict(Counter)
    for r in json.loads((out/"changes.json").read_text()):
        ctx = rows[r["i"]]["ctx"]
        c = Counter(changed=1)
        for k in ("new","removed"):
            c.update(k+"_"+grades[ctx,t] for t in r[k])
        if r["before"][0]["t"] != r["after"][0]["t"]:
            c.update(head_change=1)
            c["head_"+grades[ctx,r["before"][0]["t"]]+"_to_"+grades[ctx,r["after"][0]["t"]]]+=1
        totals[r["group"],r["stage"],r["arm"]].update(c)
    (out/"reviewed.json").write_text(json.dumps({" ".join(k):dict(v) for k,v in totals.items()},sort_keys=True,indent=2))


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root",type=Path)
    ap.add_argument("out",type=Path)
    ap.add_argument("--marks",type=Path)
    a = ap.parse_args()
    if a.marks:
        audit(a.out,a.marks)
    else:
        replay(a.root,a.out)
