"""Local service replay, GPU-kit interoperability and release latency probes."""
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import tempfile
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
WORK = Path("/tmp/v1-stage5-smoke")
KIT = ROOT.parent / "redesign/gpu-kit"
TASKS = ("windows e2e", "windows switchover", "bundle compat", "g6 calibrated-latency")


def smoke():
    subprocess.run(["bash", KIT / "colab_kaggle_run.sh", "--mode", "smoke",
                    "--shards-dir", WORK / "shards", "--out-dir", WORK / "out"],
                   cwd=WORK, check=True, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1",
                                                OMP_NUM_THREADS="1"))
    vocab, probes = probe_inputs(WORK / "shards")
    (WORK / "vocab.bin").write_bytes(vocab)
    (WORK / "probes.json").write_bytes(probes)


def probe_inputs(shards):
    import numpy as np
    # Only keys, context IDs and expected outputs are embedded by GPU-kit.
    fields = ("key_len", "ctx_len", "ctx_type", "cand_ids", "cand_len", "span_ends",
              "neg_cand_ids", "target_pos_idx", "stat_features")
    with np.load(shards / "dev_calib_shard_0000.npz") as z:
        probes = [{k: z[k][i].tolist() for k in fields} for i in range(4)]
    vocab = json.loads((shards / "vocab.json").read_bytes())
    return np.array(vocab["id_to_u16"], dtype="<u2").tobytes(), json.dumps(probes).encode()


def test(package, name, ignored=False, **extra):
    cmd = ["cargo", "test", "--offline", "--locked", "--release", "-p", "lueying-" + package,
           "--lib", name, "--", "--exact", "--nocapture"]
    if ignored:
        cmd.append("--ignored")
    env = dict(os.environ, V1_ASSETS=str(WORK))
    for key in ("V1_LATENCY_TABLE", "V1_SAMPLES", "V1_ACTION_TRACE"):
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

    def linux(**extra):
        return test("core", "v1::stage3::hot", True, **extra)

    results = {"linux": abba(linux, WORK)}
    if shutil.which("powershell.exe") and shutil.which("wslpath"):
        results["windows-gnu"] = windows_latency()
    return results


def windows_latency():
    # WSL interop launches the PE on the Windows kernel. Keep all inputs
    # on NTFS and let WSLENV translate the paths for the child process.
    cmd = ["cargo", "test", "--release", "--offline", "--locked", "-p", "lueying-core",
           "--lib", "--target", "x86_64-pc-windows-gnu", "--no-run", "--message-format=json"]
    log = subprocess.check_output(cmd, env=dict(os.environ, LUEYING_NO_UIACCESS="1"))
    exe, = [r["executable"] for r in map(json.loads, log.splitlines()) if r.get("executable")]
    tmp = subprocess.check_output(["powershell.exe", "-NoProfile", "-Command", "$env:TEMP"],
                                  text=True).strip()
    parent = subprocess.check_output(["wslpath", "-u", tmp], text=True).strip()
    with tempfile.TemporaryDirectory(dir=parent) as folder:
        root = Path(folder)
        for name in ("base.lyb", "language.lym", "latency.lyc"):
            shutil.copyfile(WORK / name, root / name)
        shutil.copyfile(exe, root / "hot.exe")

        def native(**extra):
            env = dict(os.environ, V1_ASSETS=folder,
                       WSLENV="V1_ASSETS/p:V1_SAMPLES/p:V1_LATENCY_TABLE:V1_ACTION_TRACE/p")
            for key in ("V1_LATENCY_TABLE", "V1_SAMPLES", "V1_ACTION_TRACE"):
                env.pop(key, None)
            return subprocess.check_output([root / "hot.exe", "--exact", "v1::stage3::hot",
                                            "--ignored", "--nocapture"], text=True,
                                           stderr=subprocess.STDOUT, env={**env, **extra})
        return abba(native, root)


# 74ccb077 with timing and trace probes. Each ABBA leg repeats the
# same 639 key edits eight times, clearing the engine between tasks.
GOLDEN = {
    "A": "3c071e042d03815c5dcb77320e4a7458cb4fe9a823a3d4fd9361d8a1f9cf0e16",
    "B": "50201fad9725f1799df8bf3595488c3bd7a8b981a81cec129c57f0b413f307d5",
}


def abba(run_hot, root):
    rss = {"A": 0, "B": 0}
    for mode, expected in GOLDEN.items():
        path = root / f"actions-{mode}.txt"
        extra = {"V1_LATENCY_TABLE": "1"} if mode == "B" else {}
        path.unlink(missing_ok=True)
        run_hot(V1_ACTION_TRACE=str(path), **extra)
        rows = path.read_bytes().splitlines()
        if len(rows) != 10224:
            raise RuntimeError("unexpected Action trace length")
        for start in range(0, len(rows), 639):
            block = b"\n".join(rows[start:start + 639])
            if hashlib.sha256(block).hexdigest() != expected:
                raise RuntimeError(f"ordered Action trace differs from 74ccb077 in {mode} at block {start}")
        print(run_hot.__name__, mode, "10224 ordered pages match 74ccb077", flush=True)
    samples = {"A": [], "B": []}
    passes = {"A": 0, "B": 0}
    cpu = {"A": 0, "B": 0}
    for mode in "ABBA":
        path = root / "samples.json"
        extra = {"V1_LATENCY_TABLE": "1"} if mode == "B" else {}
        log = run_hot(V1_SAMPLES=str(path), **extra)
        run = json.loads(re.search(r"STAGE3 hot (.*)", log)[1])
        samples[mode].extend(json.loads(path.read_bytes()))
        passes[mode] += run["passes"]
        rss[mode] = max(rss[mode], run["rss"])
        cpu[mode] += run["cpu_ns"] * run["keys"]
    metrics = {}
    for mode, times in samples.items():
        times.sort()
        n = len(times)
        if n != 10224 or passes[mode] != (6928 if mode == "B" else 0):
            raise RuntimeError("unexpected hot replay coverage")
        metrics[mode] = dict(keys=n, passes=passes[mode], cpu_ms=cpu[mode]/n/1e6, p50_ms=times[(n+1)//2-1]/1e6,
                             rss_mib=rss[mode]/2**20, p95_ms=times[(95*n+99)//100-1]/1e6,
                             p99_ms=times[(99*n+99)//100-1]/1e6)
    print(run_hot.__name__, "Release ABBA A=abstain B=synthetic LYC1", metrics)
    return metrics


def clean_abba():
    """Serial Linux diagnostics, separate process and RSS sample per arm."""
    import argparse
    from spec_v1_clean import check, dump, rel, replay, sha

    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, required=True)
    root = parser.parse_args(sys.argv[3:]).root
    tasks = root / "hold"
    digest = sha(tasks.read_bytes()).hex()
    results = []
    for name in ("std", "lite", "lite", "std"):
        out = root / name
        report = json.loads((out / "quality-dev.json").read_bytes())
        check(report["hold"] == digest, "wrong latency tasks")
        path = out / "generations" / report["generation"]
        files = rel.load(path, (out / "test-only.pub").read_bytes())
        verified = [list(sha(files[k])) for k in (rel.BASE, rel.LM)]
        check(report["manifest"] == rel.describe((path / "manifest.json").read_bytes()),
              "wrong latency generation")
        del files
        metrics = replay(path, "hot", tasks, verified)[0]
        results.append(dict(model=name, generation=path.name, **metrics))
        print(results[-1], flush=True)
    (root / "clean-abba.json").write_bytes(dump(dict(hold=digest, runs=results)))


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
    print("Local replay passed. Full MSVC hardware gates unverified.", WORK / "stage5.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
