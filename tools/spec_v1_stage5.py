"""Local service replay, GPU-kit interoperability and release latency probes."""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
WORK = Path("/tmp/v1-stage5-smoke")
KIT = ROOT.parent / "redesign/gpu-kit"
TASKS = ("windows e2e", "windows switchover", "bundle compat", "g6 calibrated-latency")


def smoke():
    import numpy as np
    subprocess.run(["bash", KIT / "colab_kaggle_run.sh", "--mode", "smoke",
                    "--shards-dir", WORK / "shards", "--out-dir", WORK / "out"],
                   cwd=WORK, check=True, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1",
                                                OMP_NUM_THREADS="1"))
    # Only keys, context IDs and expected outputs are embedded by GPU-kit.
    fields = ("key_len", "ctx_len", "ctx_type", "cand_ids", "cand_len", "span_ends",
              "neg_cand_ids", "target_pos_idx", "stat_features")
    with np.load(WORK / "shards/dev_calib_shard_0000.npz") as z:
        probes = [{k: z[k][i].tolist() for k in fields} for i in range(4)]
    (WORK / "probes.json").write_text(json.dumps(probes))
    vocab = json.loads((WORK / "shards/vocab.json").read_bytes())
    (WORK / "vocab.bin").write_bytes(np.array(vocab["id_to_u16"], dtype="<u2").tobytes())


def test(package, name, ignored=False, **extra):
    cmd = ["cargo", "test", "--offline", "--locked", "--release", "-p", "lueying-" + package,
           "--lib", name, "--", "--exact", "--nocapture"]
    if ignored:
        cmd.append("--ignored")
    env = dict(os.environ, V1_ASSETS=str(WORK))
    for key in ("V1_LATENCY_TABLE", "V1_SAMPLES"):
        env.pop(key, None)
    result = subprocess.run(cmd, cwd=ROOT, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, env={**env, **extra})
    if result.returncode or "test result: ok. 1 passed" not in result.stdout:
        raise RuntimeError(result.stdout[-3000:])
    print(name, "passed", flush=True)
    return result.stdout


def latency():
    # Stress fixture only. Smoke buckets are too sparse to admit long
    # recommendations. Keep the original calibration file untouched.
    records = b"".join(struct.pack("<IHHIII", b, 9500, 100, 10000, 0, 0)
                       for b in (320, 321, 322, 2368, 2369, 2370))
    header = struct.pack("<4sHH32s4fI", b"LYC1", 1, 0, hashlib.sha256(records).digest(),
                         1, 0, 0, 0, len(records) // 20)
    (WORK / "latency.lyc").write_bytes(header + records)
    samples = {"A": [], "B": []}
    passes = {"A": 0, "B": 0}
    cpu = {"A": 0, "B": 0}
    for mode in "ABBA":
        path = WORK / "samples.json"
        extra = {"V1_LATENCY_TABLE": "1"} if mode == "B" else {}
        log = test("core", "v1::stage3::hot", True, V1_SAMPLES=str(path), **extra)
        run = json.loads(re.search(r"STAGE3 hot (.*)", log)[1])
        samples[mode].extend(json.loads(path.read_bytes()))
        passes[mode] += run["passes"]
        cpu[mode] += run["cpu_ns"] * run["keys"]
    metrics = {}
    for mode, times in samples.items():
        times.sort()
        n = len(times)
        if n < 10000:
            raise RuntimeError("insufficient hot samples")
        metrics[mode] = dict(keys=n, passes=passes[mode], cpu_ms=cpu[mode]/n/1e6, p50_ms=times[(n+1)//2-1]/1e6,
                             p99_ms=times[(99*n+99)//100-1]/1e6)
    print("Release ABBA A=abstain B=synthetic LYC1", metrics)
    return metrics


def main(args=None):
    args = sys.argv[1:] if args is None else args
    tasks = [" ".join(args)] if args else TASKS
    if any(t not in TASKS for t in tasks):
        raise SystemExit("choose " + ", ".join(TASKS))
    os.chdir(ROOT)
    WORK.mkdir(exist_ok=True)
    report = dict(device=platform.platform(), release_verified=False, tasks=list(tasks))
    if any(t != "bundle compat" for t in tasks):
        sys.path.insert(0, str(ROOT / "dict/v1"))
        import build
        build.facts(WORK)
        for name, method in (("base.lyb", build.base), ("language.lym", build.language)):
            data = method(WORK)
            (WORK / name).write_bytes(data)
            report[name] = hashlib.sha256(data).hexdigest()
    if "bundle compat" in tasks:
        smoke()
        log = test("core", "v1::stage3::stage5_bundle", True)
        report["bundle"] = re.search(r"LYN1 golden=.*", log)[0]
        print(report["bundle"])
    if "windows switchover" in tasks or "windows e2e" in tasks:
        cmd = ["cargo", "run", "--release", "--locked", "--offline", "-q", "-p",
               "lueying-server", "--bin", "lueying-server", "--", "--v1-switchover-test",
               WORK, report["base.lyb"], report["language.lym"],
               hashlib.sha256(build.inputs[1].read_bytes()).hexdigest()]
        page = json.loads(subprocess.check_output(cmd, input=b"nihao"))
        if not 1 <= len(page) <= 5 or "你好" not in page:
            raise RuntimeError("unexpected V1 service window")
        test("server", "v1_switch::tests::v1_default_and_corrupt")
        test("core", "v1::stage3::stage5_profile")
    if "windows e2e" in tasks:
        test("server", "v1_switch::tests::v1_windows_e2e", True)
    if "g6 calibrated-latency" in tasks:
        report["stat_synthetic_lyc1_abba"] = latency()
    (WORK / "stage5.json").write_text(json.dumps(report, indent=2))
    print("Local replay passed. Windows hardware gates unverified.", WORK / "stage5.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
