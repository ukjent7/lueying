"""Fit only within-key comparisons; freeze the operating point on separate dev keys."""

import argparse
import hashlib
import json
import math
from collections import Counter
from pathlib import Path

import numpy as np

from pools import STAGES, ballot

ARMS = ("surface", "masked-fixed", "light", "pair")
NORMAL = str.maketrans("她它地得", "他他的的")


def labels(path, sheet):
    digest = hashlib.sha256(json.dumps(sheet, sort_keys=True, ensure_ascii=False,
                                       separators=(",", ":")).encode()).hexdigest()
    lines = path.read_text().splitlines()
    if f"# ballot-sha256 {digest}" not in lines:
        raise ValueError("ballot changed; index labels must not be reused")
    result = {}
    for line in lines:
        if not line or line.startswith("#"):
            continue
        key, accept, *rest = line.split("\t")
        weak = rest[0] if rest else ""
        assert len(rest) <= 1
        assert key not in result
        pos, neg = ({int(i) for i in part.split() if i != "-"} for part in (accept, weak))
        assert not pos & neg and all(1 <= i <= len(sheet[key]) for i in pos | neg), key
        result[key] = {t: int(i in pos) - int(i in neg)
                       for i, t in enumerate(sheet[key], 1)}
    assert set(result) == set(sheet)
    return result


def dimension(arm):
    return 4 if arm == "light" else 8


def known(item, arm):
    return item["lm"] and (arm in ("surface", "light") or item["bert"])


def fit(rows, marks, arm):
    xs, ys, weights, diffs, pair_weights = [], [], [], [], []
    n = dimension(arm)
    nkeys = 0
    for row in rows:
        p, judge = row["engine"], marks[row["key"]]
        choices = [(p["base"][int(i)], v["x"][:n]) for i, v in p["features"].items() if known(v, arm)]
        pairs = [(a, b) for a, x in choices for b, y in choices
                 if len(a) == len(b) and judge[a] == 1 and judge[b] == -1]
        if not pairs:
            continue
        nkeys += 1
        by_text = dict(choices)
        for a, b in pairs:
            diffs.append(np.subtract(by_text[a], by_text[b]))
            pair_weights.append(1 / len(pairs))
        for sign in (-1, 1):
            side = [v for t, v in choices if judge[t] == sign]
            xs.extend(side)
            ys.extend([sign] * len(side))
            weights.extend([1 / (2 * len(side))] * len(side))
    x = np.array(xs)
    mu = np.average(x, axis=0, weights=weights)
    sd = np.sqrt(np.average((x - mu)**2, axis=0, weights=weights)).clip(.15)
    d = np.array(diffs) / sd
    w = np.array(pair_weights) / nkeys
    beta = np.zeros(n)
    # L2-regularized Bradley-Terry loss; each phonetic input has equal total weight.
    for _ in range(24):
        err = 1 / (1 + np.exp(np.clip(d @ beta, -40, 40)))
        grad = .15 * beta - d.T @ (w * err)
        hess = .15 * np.eye(n) + d.T @ ((w * err * (1 - err))[:, None] * d)
        step = np.linalg.solve(hess, grad)
        beta -= step
        if np.max(np.abs(step)) < 1e-9:
            break
    scores = ((x - mu) / sd) @ beta
    def quantile(sign, q):
        sel = np.array(ys) == sign
        val, wt = scores[sel], np.array(weights)[sel]
        idx = val.argsort()
        return float(val[idx][np.searchsorted(np.cumsum(wt[idx]), q * wt.sum())])
    return dict(mu=mu.tolist(), sd=sd.tolist(), beta=beta.tolist(), keys=nkeys, pairs=len(diffs),
                cuts=[(quantile(1, q), quantile(-1, 1-q)) for q in (.25, .5, .75)])


def utility(item, arm, cfg):
    x = item["x"]
    if arm == "surface":
        return x[2]
    if arm == "masked-fixed":
        return x[4]
    return sum(b * (a-m) / s for a, b, m, s in
               zip(x[:dimension(arm)], cfg["beta"], cfg["mu"], cfg["sd"], strict=True))


def exchange(p, arm, cfg):
    base = p["base"]
    if arm == "base":
        return base, []
    hi, lo = cfg["cut"]
    items = {int(i): (utility(v, arm, cfg), v["x"][0]) for i, v in p["features"].items()
             if known(v, arm)}
    contests = []
    for i, (old, exact) in items.items():
        if not 1 <= i < 5 or old > lo:
            continue
        for j, (new, challenger_exact) in items.items():
            if (j < 5 or new < hi or challenger_exact < exact or len(base[i]) != len(base[j])
                    or base[j] in base[:5]):
                continue
            delta = new - old - .15 * math.log((1+j)/(1+i))
            if delta >= cfg["margin"]:
                contests.append((-delta, i, j))
    out, used, swaps = base.copy(), set(), []
    for _, i, j in sorted(contests):
        if i in used or j in used or base[j] in out[:5]:
            continue
        out[i], out[j] = out[j], out[i]
        swaps.append((i, j))
        used.update((i, j))
        if len(swaps) == 2:
            break
    assert out[:1] == base[:1] and Counter(out) == Counter(base)
    return out, swaps


def change(old, new, gold, judge=None):
    a, b = old[:5], new[:5]
    def hit(texts):
        return any(t.translate(NORMAL) == gold.translate(NORMAL) for t in texts)
    result = Counter(pages=1, changed=int(a != b), hits=int(hit(b)), base_hits=int(hit(a)),
                     won=int(hit(b) and not hit(a)), lost=int(hit(a) and not hit(b)),
                     strict_won=int(gold in b and gold not in a), strict_lost=int(gold in a and gold not in b))
    if judge is not None:
        ca, cb = Counter(a), Counter(b)
        for text in ca.keys() | cb.keys():
            # Require a verdict or an explicit abstention for every candidate.
            v = judge[text]
            field = {-1: "weak", 0: "uncertain", 1: "ok"}[v]
            result["before_" + field] += ca[text]
            result["after_" + field] += cb[text]
            result["in_" + field] += max(0, cb[text] - ca[text])
            result["out_" + field] += max(0, ca[text] - cb[text])
    return result


def assess(rows, marks, arm, cfg):
    by_stage = {}
    for stage in STAGES:
        c = Counter()
        for r in rows:
            p = r[stage]
            view, _ = exchange(p, arm, cfg)
            c.update(change(p["base"], view, r["gold"], marks[r["key"]]))
        by_stage[stage] = c
    return by_stage


def acceptable(metrics):
    return all(not (v["lost"] or v["strict_lost"] or v["in_weak"] or v["out_ok"])
               and v["out_weak"] > v["in_weak"] for v in metrics.values())


def main(feats, marks_file):
    panel = [r for r in feats if r["src"] == "panel" and r["split"] in ("train", "dev")]
    marks = labels(marks_file, ballot(panel, {"train", "dev"}))
    train = [r for r in panel if r["split"] == "train"]
    dev = [r for r in panel if r["split"] == "dev"]
    configs = {}
    for arm in ARMS:
        if arm in ("surface", "masked-fixed"):
            # Label-free controls: use the raw forward LM or the mean masked
            # log odds within this candidate set, not supervised utilities.
            cfg = dict(cut=[-1000, 1000], margin=1.25)
            cfg["dev"] = assess(dev, marks, arm, cfg)
            cfg["admitted"] = acceptable(cfg["dev"])
        else:
            cfg = fit(train, marks, arm)
            trials = []
            for idx, cut in enumerate(cfg["cuts"]):
                trial = dict(cfg, cut=cut, margin=.75)
                m = assess(dev, marks, arm, trial)
                trials.append((acceptable(m), sum(c["out_weak"] - c["in_weak"] for c in m.values()), idx, m))
            # If none survives dev, still expose the strictest as a diagnostic,
            # never rescue it by looking at held-out pages or an anecdote.
            valid = [t for t in trials if t[0]]
            ok, _, i, m = max(valid) if valid else trials[-1]
            cfg.update(cut=cfg["cuts"][i], cut_index=i, margin=.75, admitted=ok,
                       dev=m, dev_grid=[t[-1] for t in trials])
        configs[arm] = cfg
    return configs


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("features", "labels", "out"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    cfg = main(json.loads(args.features.read_text()), args.labels)
    args.out.write_text(json.dumps(cfg, ensure_ascii=False, indent=2, allow_nan=False, sort_keys=True) + "\n")
    print("Frozen configuration:", hashlib.sha256(args.out.read_bytes()).hexdigest())
    for arm, c in cfg.items():
        print(arm, "admitted", c["admitted"], "pairs", c.get("pairs"), "cut", c["cut"], c["dev"])
