"""Project a preselected evaluator JSONL pool into separate stage A and key files."""
import argparse
import hashlib
import json
from pathlib import Path

from validate_e1 import blind_ids, digest, nonempty, records, require

FIELDS = "row_id cluster_id fold category pool_rank target_text arm_scores_json disagreement_tags".split()


def export(args):
    private, public = args.key.resolve(), args.out.resolve()
    require(not private.is_relative_to(public.parent)
            and not args.pool.resolve().is_relative_to(public.parent), "isolate blind directory")
    pool_sha = hashlib.sha256(args.pool.read_bytes()).hexdigest()
    items = []
    for r in records(args.pool):
        text, row = r["candidate_text"], r["row_id"]
        require(nonempty(row) and nonempty(text), "ambiguous blind input")
        key = hashlib.sha256(f"E1-blind-v1:{row}:{text}".encode()).hexdigest()
        blind = dict(schema_version="e1-blind-v1", stage=args.stage, blind_id=key,
                     candidate_text=text, left_context=None, candidate_char_len=len(text))
        require(type(r["pool_rank"]) is int and r["pool_rank"] >= 0, "invalid pool rank")
        scores = r["arm_scores_json"]
        if isinstance(scores, str):
            scores = json.loads(scores)
        require(isinstance(scores, dict), "invalid arm scores")
        r["arm_scores_json"] = json.dumps(scores, sort_keys=True, allow_nan=False, separators=(",", ":"))
        r["pool_rank"] = str(r["pool_rank"])
        fields = [key] + [r[f] for f in FIELDS]
        require(all(nonempty(s) and not set("\r\n\t").intersection(s) for s in fields), "invalid TSV")
        items.append((key, blind, "\t".join(fields)))
    items.sort(key=lambda x: x[0])
    blind_ids(b for _, b, _ in items)
    require(all(map(digest, args.prompt_sha256)), "invalid frozen prompt hash")
    blind_data = "".join(json.dumps(blind, ensure_ascii=False) + "\n"
                         for _, blind, _ in items).encode("utf8")
    public.parent.mkdir(parents=True, exist_ok=True)
    private.parent.mkdir(parents=True, exist_ok=True)
    manifest = private.with_suffix(".manifest.json")
    require(not any(p.exists() for p in (manifest, private, public)), "output already exists")
    require(pool_sha == hashlib.sha256(args.pool.read_bytes()).hexdigest(), "pool changed")
    with manifest.open("x", encoding="utf8") as f:
        json.dump(dict(stage=args.stage, prompt_sha256=args.prompt_sha256,
                       sampling="all preselected rows; immutable upstream tags",
                       pool_sha256=pool_sha, blind_sha256=hashlib.sha256(blind_data).hexdigest()), f)
    with private.open("x", encoding="utf8") as f:
        print("\t".join(["blind_id", *FIELDS]), file=f)
        for _, _, line in items:
            print(line, file=f)
    with public.open("xb") as f:
        f.write(blind_data)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    for name in ("pool", "out", "key"):
        p.add_argument("--" + name, required=True, type=Path)
    p.add_argument("--stage", choices=["text_only"], default="text_only")
    p.add_argument("--prompt-sha256", action="append", default=[])
    export(p.parse_args())
