"""Validate stage A and independent label files. Never issues a certificate."""
import argparse
import hashlib
import json
import re
from pathlib import Path

BLIND = set("schema_version stage blind_id candidate_text left_context candidate_char_len".split())
LABEL = set("schema_version blind_id annotator_kind annotator_id label rationale_codes adjudication_of".split())


def require(ok, why):
    if not ok:
        raise ValueError(why)


def nonempty(s):
    return isinstance(s, str) and s.strip() and s == s.strip()


def digest(s):
    return isinstance(s, str) and re.fullmatch("[0-9a-f]{64}", s)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def records(path):
    with path.open(encoding="utf8") as f:
        for line in f:
            row = json.loads(line, object_pairs_hook=unique)
            require(isinstance(row, dict), "expected JSON object")
            yield row
        require(f.tell() > 0, "empty file")


def blind_ids(rows):
    ids = set()
    previous = ""
    for r in rows:
        require(r.keys() == BLIND, "forbidden or missing blind field")
        require(r["schema_version"] == "e1-blind-v1" and r["stage"] == "text_only"
                and r["left_context"] is None, "invalid stage A")
        text, size = r["candidate_text"], r["candidate_char_len"]
        require(nonempty(text) and type(size) is int and size == len(text), "candidate length")
        key = r["blind_id"]
        require(digest(key) and key > previous, "invalid, repeated or unordered blind_id")
        ids.add(key)
        previous = key
    require(ids, "empty blind view")
    return ids


def validate(args):
    ids = blind_ids(records(args.blind))
    prompts = None
    if args.manifest:
        manifest = json.loads(args.manifest.read_text(encoding="utf8"), object_pairs_hook=unique)
        require(manifest["stage"] == "text_only" and manifest["blind_sha256"]
                == hashlib.sha256(args.blind.read_bytes()).hexdigest(), "blind digest mismatch")
        prompts = manifest["prompt_sha256"]
        require(isinstance(prompts, list) and all(map(digest, prompts)), "bad prompt manifest")
    consent = {}
    human_ids = set()
    if args.consent_ledger:
        for r in records(args.consent_ledger):
            ref = r["consent_ref"]
            require(ref not in consent, "duplicate consent_ref")
            human_ids.add(r["annotator_id"])
            if r["trained"] is True and r["active"] is True:
                consent[ref] = r["annotator_id"]
            else:
                consent[ref] = None
    people = {"human": set(), "model": set()}
    votes, appeals, models = {}, {}, {}
    for path in args.labels:
        owner = None
        for r in records(path):
            kind, who, key = r["annotator_kind"], r["annotator_id"], r["blind_id"]
            require(kind in people and nonempty(who), "invalid annotator")
            require(owner in (None, (kind, who)), "multiple annotators per file")
            owner = kind, who
            people[kind].add(who)
            require(not people["human"] & people["model"], "annotator ID collision")
            require(r["schema_version"] == "e1-label-v1" and key in ids, "unknown label")
            codes = r["rationale_codes"]
            require(r["label"] in ("good", "junk", "other")
                    and isinstance(codes, list) and all(map(nonempty, codes)), "invalid verdict")
            if kind == "model":
                require(who not in human_ids, "annotator ID collision with ledger")
                require(r.keys() == LABEL | {"model"}, "invalid model fields")
                m = r["model"]
                require(isinstance(m, dict) and m.keys() == {"name", "version", "prompt_sha256"}
                        and nonempty(m["name"]) and nonempty(m["version"])
                        and digest(m["prompt_sha256"]), "missing model provenance")
                require(prompts is None or m["prompt_sha256"] in prompts, "unregistered model prompt")
                require(models.setdefault(who, m) == m, "model provenance changed")
            else:
                require(r.keys() == LABEL | {"consent_ref", "trained"}, "invalid human fields")
                ref = r["consent_ref"]
                require(nonempty(ref) and r["trained"] is True and consent.get(ref) == who,
                        "unverified consent or training")
            require((key, who) not in votes, "duplicate vote")
            adj = r["adjudication_of"]
            votes[key, who] = kind if adj is None else "adjudicator"
            if adj is not None:
                require(kind == "human" and isinstance(adj, dict)
                        and adj.keys() == {"blind_id", "annotator_ids"}
                        and adj["blind_id"] == key and key not in appeals, "bad adjudication")
                pair = adj["annotator_ids"]
                require(isinstance(pair, list) and len(pair) == len(set(pair)) == 2
                        and who not in pair, "bad original pair")
                appeals[key] = pair
    for key, pair in appeals.items():
        require(all(votes.get((key, who)) == "human" for who in pair), "missing human originals")
    kinds = {k for k in people if people[k]}
    mixed = len(kinds) > 1
    print(json.dumps({"mixed_annotator_kind": mixed, "blind": len(ids),
                      "labels": len(votes), "certified": False}))
    require(not mixed, "mixed run rejected; validate each kind separately")
    if args.require_kind:
        require(kinds == {args.require_kind}, "wrong or missing annotator kind")
    if args.certify:
        require(kinds == {"human"}, "only human reviews eligible")
        for key in ids:
            require(sum(votes.get((key, who)) == "human" for who in people["human"]) == 2,
                    "two independent reviews required")
        raise ValueError("schema validation alone cannot certify quality")


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--blind", required=True, type=Path)
    p.add_argument("--labels", action="append", type=Path, default=[])
    p.add_argument("--manifest", type=Path)
    p.add_argument("--consent-ledger", type=Path)
    p.add_argument("--require-kind", choices=["model", "human"])
    p.add_argument("--certify", action="store_true")
    try:
        validate(p.parse_args())
    except (ValueError, KeyError, TypeError, OSError) as e:
        p.error(str(e))
