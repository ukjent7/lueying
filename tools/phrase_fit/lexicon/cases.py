"""Construct evaluation only after the isolated dictionaries and their SHA-256s are fixed."""

import argparse
import hashlib
import json
from collections import defaultdict
from pathlib import Path

from terms import HERE, HAN, flatten, original, reading, sha, source_units


def fuzz(key, syllables):
    seq = key.split("'")
    result = set()
    for i,s in enumerate(seq):
        for a,b,at_end in (("zh","z",False),("ch","c",False),("sh","s",False),
                           ("l","n",False),("f","h",False),("r","l",False),
                           ("an","ang",True),("en","eng",True),("in","ing",True)):
            for src,dst in ((a,b),(b,a)):
                if at_end and s.endswith(src):
                    t = s[:-len(src)] + dst
                elif not at_end and s.startswith(src):
                    t = dst + s[len(src):]
                else:
                    continue
                if t in syllables and t != s:
                    result.add("'".join(seq[:i]+[t]+seq[i+1:]))
    return sorted(result)


def build(root, out):
    d = json.loads((out/"dictionary.json").read_text())
    assert all(sha(out/(a+".pyd")) == d[a]["sha"] for a in ("domain","general","combined"))
    vocab, homonyms = defaultdict(dict), defaultdict(list)
    for w,k,f in original(root):
        vocab[w][k] = f
        homonyms[k].append((f,w))
    rows = []
    def add(group, cat, key, gold, ctx=""):
        rows.append(dict(group=group, cat=cat, key=key, gold=gold, ctx=ctx))
    def from_tsv(p, group):
        for l in p.read_text().splitlines():
            if l and not l.startswith("#"):
                cat,_,k,w,*ctx = l.split("\t")
                add(group,cat,k,w,ctx[0] if ctx else "")
    # The public benchmark carries other metadata after its context field.
    from_tsv(root/"target/phrase-fit-v1/nightly.tsv","nightly")
    from_tsv(HERE/"fresh.tsv","prospective")
    from_tsv(HERE.parent/"probes.tsv","probes")
    from_tsv(HERE.parent/"continuations/fresh.tsv","v5")
    labels = set()
    simplify = flatten(root, vocab)
    for po, text in source_units(root, "fcitx5"):
        t = text.translate(simplify)
        if po and 3 <= len(t) <= 5 and HAN.fullmatch(t) and all(ch in vocab for ch in t):
            labels.add(t)
    for t in sorted(labels):
        if k := reading(t,vocab):
            add("other-project","ui",k.replace("'",""),t)
    for k in ("houxuanchuan","houxuanchuang"):
        for w in ("候选窗","后宣传","厚宣传","吼宣传","猴宣传"):
            add("diagnostic","ambiguity",k,w)
    for k,w in (("houxuanchuangweizhi","候选窗位置"),("diaozhenghouxuanchuang","调整候选窗"),
                ("houxuanchuan","候选船"),("shijuandai","试卷袋"),("haibaojia","海报架"),
                ("houpashu","猴爬树"),("houzhaitao","猴摘桃"),("xiongpashu","熊爬树"),("fanzhangben","翻账本")):
        add("diagnostic","composition",k,w)

    syllables = {k for w,keys in vocab.items() if len(w)==1 for k in keys}
    for w,k in d["combined"]["entries"]:
        key = k.replace("'","")
        src = "domain" if [w,k] in d["domain"]["entries"] else "general"
        add("admitted",src,key,w)
        if homonyms[k]:
            add("collision","homophone",key,max(homonyms[k])[1])
        variations = fuzz(k,syllables)
        if variations:
            # Stress the strongest existing lexical rival, otherwise choose a stable
            # random-looking legal fuzzy spelling. Never look at treatment pages.
            alt = min(variations, key=lambda v:(-max((f for f,_ in homonyms[v]),default=0),
                                   hashlib.sha256(("alt6:"+w+v).encode()).digest()))
            add("near-key",src,alt.replace("'",""),w)
            if homonyms[alt]:
                add("collision","neighbor",alt.replace("'",""),max(homonyms[alt])[1])
    assert len([r for r in rows if r["group"]=="nightly"]) == 2000
    (out/"suite.json").write_text(json.dumps(rows,ensure_ascii=False))
    (out/"suite.tsv").write_text("".join("\t".join((r["group"]+":"+r["cat"],str(i),r["key"],r["gold"],r["ctx"]))+"\n"
                                  for i,r in enumerate(rows)))
    print(f"{len(rows)} cases; source holdout: {sum(r['group']=='other-project' for r in rows)} scorable / {len(labels)} readable labels")


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root",type=Path)
    ap.add_argument("out",type=Path)
    a = ap.parse_args()
    build(a.root,a.out)
