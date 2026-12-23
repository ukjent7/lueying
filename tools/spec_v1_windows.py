"""Bounded service replay against existing local regression assets, never a release signature."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def sha(b):
    return hashlib.sha256(b).hexdigest()


def fixture(source, dest, neural):
    dest.mkdir()
    base = (source / "base.lyb").read_bytes()
    lm = (source / "language.lym").read_bytes()
    if len(base) < 112 or len(lm) < 112 or 112 + 32 * struct.unpack_from("<I", lm, 12)[0] > len(lm):
        raise ValueError("truncated local input")
    m = dict(compatibility="v1-qrich-bmp", minimum_reader=2, units_per_nat=512,
             state="last4-le-zero-pad", isa="scalar", experimental=True,
             retraining_required=True, release_allowed=False,
             dependencies={"language.lym": ["base.lyb"]}, thresholds="uncalibrated",
             licenses={"local": {"distribution": False}}, build=sha(Path(__file__).read_bytes()),
             generation=base[24:40].hex(), token=base[40:72].hex(), reading=base[72:104].hex())
    for k, f in [("syllables", source / "ids.json"), ("reading_source", ROOT / "crates/dict/data/readings.tsv"),
                 ("layouts", ROOT / "extensions/shuangpin/layouts.json"), ("punctuation", ROOT / "dict/v1/punctuation.txt")]:
        m[k] = sha(f.read_bytes())
    if neural:
        out = source / "out"
        extra = [(out / f).read_bytes() for f in ("section28_probe.bin", "calibration_table.bin", "shared_brain.lyn1")]
        extra += [(source / f).read_bytes() for f in ("vocab.bin", "probes.json")]
        m.update(compatibility="v1-clean-bmp", thresholds="neural-lyc1",
                 retraining_required=False, calibration_id=extra[1][8:40].hex(),
                 neural_tokenizer=sha(extra[3]), feature_schema=extra[2][64:96].hex(),
                 probes=[28, 32], components={
                     str(28+i): dict(length=len(b), sha256=sha(b)) for i, b in enumerate(extra)
                 })
        n, = struct.unpack_from("<I", lm, 12)
        pos = 112 + n * 32
        buf = bytearray(lm[:pos] + bytes(160) + lm[pos:])
        for i in range(120, pos, 32):
            struct.pack_into("<Q", buf, i, struct.unpack_from("<Q", lm, i)[0] + 160)
        for i, b in enumerate(extra):
            buf.extend(bytes(-len(buf) % 8))
            struct.pack_into("<IIQQII", buf, pos + 32*i, 28+i, 0, len(buf), len(b), len(b), 0)
            buf.extend(b)
        struct.pack_into("<IQ", buf, 12, n+5, len(buf))
        lm = bytes(buf)
    m["files"] = {}
    for name, data in [("base.lyb", base), ("language.lym", lm)]:
        (dest / name).write_bytes(data)
        m["files"][name] = dict(length=len(data), sha256=sha(data))
    raw = json.dumps(m, sort_keys=True).encode()
    (dest / "manifest.json").write_bytes(raw)
    with tempfile.TemporaryDirectory(dir=dest) as folder:
        key = Path(folder) / "test.pem"
        subprocess.check_call(["openssl", "genpkey", "-algorithm", "ED25519", "-out", key])
        pub = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "DER"])
        (dest / "test.pub").write_text(pub[-32:].hex())
        subprocess.check_call(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in",
                               dest / "manifest.json", "-out", dest / "manifest.sig"])
    return m["files"]


def run(report, config, dest):
    source = Path(os.environ.get("V1_ASSETS", "/tmp/v1-stage5-smoke"))
    report.update(expected=24, scope="local service replay", desktop_verified=False,
                  unavailable_ids=["native-edit", "office", "browser", "screen-reader", "upgrade", "authorized-history"])
    report["assets"] = {"stat": fixture(source, dest / "stat", False)}
    try:
        report["assets"]["neural"] = fixture(source, dest / "neural", True)
    except FileNotFoundError as exc:
        report["unavailable_ids"].append(str(exc))
    report["passed_ids"] = []
    env = dict(os.environ, LUEYING_NO_UIACCESS="1", V1_ASSETS=str(dest))
    base = ["cargo", "test", "--offline", "--locked", "-j2", "-p", "lueying-server"]
    def check(name, cmd, environ):
        result = subprocess.run(cmd, cwd=ROOT, env=environ, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        (dest / (name + ".log")).write_bytes(result.stdout)
        if b"running 1 test" in result.stdout:
            report["executed"] += 1
        if result.returncode or b"test result: ok. 1 passed" not in result.stdout:
            report["failed_ids"].append(name)
        else:
            report["passed_ids"].append(name)
    checks = ("interaction_matrix", "rotation_matrix", "restart_matrix")
    tsf = base[:-1] + ["lueying-tsf", "--lib"]
    migration = "migrate_check_untranslatable_auto_quarantine"
    check("linux-migration", base + ["--lib", migration], env)
    check("linux-disk", base + ["--lib", "durable_matrix"], env)
    check("linux-acp", tsf + ["acp_matrix"], env)
    for case in ("service_matrix", "signed_matrix", *checks):
        if case == "signed_matrix" and "neural" not in report["assets"]:
            continue
        check(case, base + ["--lib", case, "--", "--ignored", "--nocapture"], env)
    if os.name != "nt" and not (shutil.which("powershell.exe") and shutil.which("wslpath")):
        report["unavailable_ids"].append("PE")
        return
    target = [] if os.name == "nt" else ["--target", "x86_64-pc-windows-gnu"]
    build = subprocess.run(base + target + ["--lib", "--bin", "lueying-server", "--no-run", "--message-format=json"],
                           cwd=ROOT, env=env, stdout=subprocess.PIPE)
    if build.returncode:
        report["failed_ids"].append("PE-build")
        return
    binaries = {r["target"]["kind"][0]: r["executable"] for r in map(json.loads, build.stdout.splitlines())
                if r.get("executable")}
    if not {"lib", "bin"} <= binaries.keys():
        report["unavailable_ids"].append("server-test-executable")
        return
    parent = None
    if os.name != "nt":
        tmp = subprocess.check_output(["powershell.exe", "-NoProfile", "-Command", "$env:TEMP"], text=True).strip()
        parent = subprocess.check_output(["wslpath", "-u", tmp], text=True).strip()
    with tempfile.TemporaryDirectory(dir=parent) as folder:
        pe = Path(folder) / "server.exe"
        lib = Path(folder) / "service.exe"
        shutil.copyfile(binaries["bin"], pe)
        shutil.copyfile(binaries["lib"], lib)
        shutil.copytree(dest / "stat", Path(folder) / "stat")
        env.update(V1_ASSETS=folder, WSLENV="V1_ASSETS/p")
        check("windows-migration", [lib, migration, "--nocapture"], env)
        check("windows-disk", [lib, "durable_matrix", "--nocapture"], env)
        crt = dict(env, RUSTFLAGS="-C target-feature=+crt-static")
        ts = subprocess.run(tsf + target + ["--no-run", "--message-format=json"],
                            cwd=ROOT, env=crt, stdout=subprocess.PIPE)
        if ts.returncode:
            report["failed_ids"].append("tsf-build")
        else:
            exe = next(r["executable"] for r in map(json.loads, ts.stdout.splitlines()) if r.get("executable"))
            dll_tests = Path(folder) / "tsf.exe"
            shutil.copyfile(exe, dll_tests)
            check("windows-acp", [dll_tests, "acp_matrix"], env)
        for case in checks:
            check("windows-" + case, [lib, case, "--ignored", "--nocapture"], env)
        check("windows-service", [lib, "service_matrix", "--ignored", "--nocapture"], env)
        if "neural" in report["assets"]:
            shutil.copytree(dest / "neural", Path(folder) / "neural")
            check("windows-neural", [lib, "signed_matrix", "--ignored", "--nocapture"], env)
        env.update(V1_ASSETS=str(Path(folder) / "stat"))
        check("windows-wire", [pe, "stage5_wire", "--ignored", "--nocapture"], env)
        check("legacy-wire", [pe, "v6_host_ack_confirms_exactly_once", "--nocapture"], env)
