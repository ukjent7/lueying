"""CLI regression tests using entirely synthetic records."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent


def write(path, *rows):
    path.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf8")
    return path


class E1(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = root = Path(tmp.name)
        self.blind = root / "public/e1-blind-v1.jsonl"
        pool = write(root / "pool", *(dict(row_id=str(i), cluster_id="c", fold="fit",
                     category="demo", pool_rank=0, target_text="目标", arm_scores_json={},
                     disagreement_tags="both_admit", candidate_text=t)
                     for i, t in enumerate(["甲", "乙"])))
        key = root / "e1-key-v1.tsv"
        subprocess.run([sys.executable, ROOT / "export_blind.py", "--pool", pool,
                        "--key", key, "--out", self.blind, "--prompt-sha256", "a"*64], check=True)
        self.rows = list(map(json.loads, self.blind.read_text().splitlines()))
        ids = [hashlib.sha256(f"E1-blind-v1:{i}:{t}".encode()).hexdigest()
               for i, t in enumerate("甲乙")]
        self.assertEqual([r["blind_id"] for r in self.rows], sorted(ids))
        self.assertEqual(len(key.read_text().splitlines()), 3)
        label = dict(schema_version="e1-label-v1", blind_id=ids[0], label="good",
                     rationale_codes=[], adjudication_of=None)
        self.h = dict(label, annotator_kind="human", annotator_id="h", trained=True, consent_ref="c")
        self.m = dict(label, annotator_kind="model", annotator_id="m",
                      model=dict(name="x", version="1", prompt_sha256="a"*64))
        self.ledger = write(root / "ledger", dict(consent_ref="c", annotator_id="h",
                                                trained=True, active=True))

    def check(self, *labels, ok=False, certify=False, manifest=False, error=None):
        cmd = [sys.executable, ROOT / "validate_e1.py", "--blind", self.blind,
               "--consent-ledger", self.ledger]
        for i, label in enumerate(labels):
            cmd.extend(["--labels", write(self.base / str(i), label)])
        if manifest:
            cmd.extend(["--manifest", self.base / "e1-key-v1.manifest.json"])
        if certify:
            cmd.append("--certify")
        result = subprocess.run(cmd, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0 if ok else 2, result.stderr)
        if error:
            self.assertIn(error, result.stderr)

    def test_allowlist(self):
        for key in "margin row_id cluster_id fold category source_file expected target pinyin pred_x arm model_x pool_rank admit reason extra".split():
            with self.subTest(key=key):
                write(self.blind, dict(self.rows[0], **{key: 1}))
                self.check(error="blind field")

    def test_provenance(self):
        self.check(self.h, ok=True)
        self.check(self.m, ok=True)
        for kind in ("Human", "HUMAN", "", "Model", None):
            self.check(dict(self.h, annotator_kind=kind))
        for field in ("annotator_kind", "model"):
            self.check({k: v for k, v in self.m.items() if k != field})
        for field in self.m["model"]:
            self.check(dict(self.m, model=dict(self.m["model"], **{field: ""})))
        self.check(dict(self.h, model=None))
        self.check(dict(self.h, trained=False))
        self.check(dict(self.h, consent_ref="unknown"))
        self.check(dict(self.h, label="G"))

    def test_frozen_prompt(self):
        self.check(self.m, ok=True, manifest=True)
        self.check(dict(self.m, model=dict(self.m["model"], prompt_sha256="b"*64)),
                   manifest=True, error="unregistered")
        write(self.blind, self.rows[0])
        self.check(manifest=True, error="digest mismatch")

    def test_separation(self):
        same = dict(self.m, annotator_id="h")
        self.check(self.h, same, error="collision")
        self.check(same, self.h, error="collision")
        self.check(self.m, self.h, certify=True, error="mixed run")
        self.check(self.m, certify=True, error="only human")


if __name__ == "__main__":
    unittest.main()
