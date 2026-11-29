"""Post-hoc coverage audit: published IME docs and Chinese UI strings, never a ranking input."""

import argparse
import ast
import json
import re
import tarfile
from collections import defaultdict
from pathlib import Path, PurePosixPath

from inputs import HERE, sha

ZH_PO = {"zh_cn", "zh_tw", "zh_hk", "zh_hans", "zh_hant", "zh"}


def translations(text):
    for entry in re.split(r"\n\s*\n", text):
        if any(l.startswith("#,") and "fuzzy" in l for l in entry.splitlines()):
            continue
        parts = []
        for line in entry.splitlines():
            if m := re.fullmatch(r'msgstr(?:\[\d+\])? (".*")', line):
                if parts:
                    yield "".join(parts)
                parts = [ast.literal_eval(m[1])]
            elif parts and line.startswith('"'):
                parts.append(ast.literal_eval(line))
        if parts:
            yield "".join(parts)


def docs(text):
    fence = ""
    for line in text.splitlines():
        s = line.lstrip()
        if s.startswith(("```", "~~~")):
            if not fence or s.startswith(fence):
                fence = "" if fence else s[:3]
        elif not fence:
            yield line


def audit(root, out):
    table = root / "crates/core/data/s2t_chars.tsv"
    assert sha(table) == "acb0ba52df4bcf36237d9a30ebb6adf5514637789a6345de88dd767bf7a8e5fc"
    pairs = [l.split("\t") for l in table.read_text().splitlines()]
    traditional = str.maketrans({a:b for a,b in pairs})
    terms = json.loads((out / "evidence.json").read_text())["terms"]
    aliases = defaultdict(set)
    for t in terms:
        aliases[t].add(t)
        aliases[t.translate(traditional)].add(t)
    widths = defaultdict(set)
    for alias in aliases:
        widths[alias[:2]].add(len(alias))
    hits, files = {}, {}
    for family, pin in json.loads(HERE.joinpath("domain-assets.json").read_text()).items():
        archive = out / (family + ".tar.gz")
        assert sha(archive) == pin
        files[family] = []
        with tarfile.open(archive, "r:gz") as tar:
            for m in tar:
                p = PurePosixPath(*PurePosixPath(m.name).parts[1:])
                if not m.isfile() or m.size > 5_000_000:
                    continue
                md = (p.suffix.lower() in (".md", ".rst") and
                      (len(p.parts) == 1 or p.parts[0].lower() in ("doc", "docs")))
                po = (p.suffix == ".po" and p.stem.lower().replace("-", "_") in ZH_PO
                      and any(d in ("po", "po-conf", "po-properties") for d in p.parts[:-1]))
                if not (md or po):
                    continue
                body = tar.extractfile(m).read().decode("utf-8-sig")
                files[family].append(str(p))
                for text in (docs(body) if md else translations(body)):
                    for i in range(len(text) - 2):
                        for n in widths.get(text[i:i+2], ()):
                            alias = text[i:i+n]
                            if len(alias) != n:
                                continue
                            for t in aliases.get(alias, ()):
                                record = hits.setdefault(t, {}).setdefault(family, {})
                                examples = record.setdefault(str(p), {})
                                right = text[i+n:i+n+1]
                                if right not in examples:
                                    examples[right] = text[max(0,i-15):i+n+15]
        assert files[family], family
    (out / "domain-audit.json").write_text(json.dumps(dict(files=files, hits=hits), ensure_ascii=False,
                                                       sort_keys=True, indent=2))


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("root", type=Path)
    ap.add_argument("out", type=Path)
    a = ap.parse_args()
    audit(a.root, a.out)
