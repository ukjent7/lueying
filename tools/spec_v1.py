"""SPEC V1 stage 0. Local inventory and synthetic checks only."""
import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
import hashlib
from itertools import combinations
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import uuid

ROOT = Path(__file__).resolve().parents[1]
SERVER = ROOT / "platforms/windows/server/src"


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def write(path, value):
    with path.open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(value, stream, indent=2, sort_keys=True, ensure_ascii=False, allow_nan=False)
        stream.write("\n")


def fingerprint(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return dict(bytes=path.stat().st_size, sha256=h.hexdigest())


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT).decode("utf-8").strip()


def catalog():
    # Fail closed if the shared Rust declaration changes shape.
    src = (SERVER / "asset_catalog.rs").read_text(encoding="utf-8")
    ids = dict(re.findall(r'pub const (ID_\w+): &str = "([^"]+)"', src))
    entries = re.findall(r'\(\s*(ID_\w+),\s*"([^"]+)",\s*AssetRequirement::(\w+),', src)
    if not ids or Counter(key for key, _, _ in entries) != Counter(ids.keys()):
        raise ValueError("unrecognized production asset catalog")
    return {name: dict(id=ids[key], requirement=level.lower()) for key, name, level in entries}


def source_settings():
    protocol = (ROOT / "crates/protocol/src/lib.rs").read_text(encoding="utf-8")
    versions = re.findall(r"pub const (\w*PROTOCOL_VERSION): u32 = (\d+);", protocol)
    config = (SERVER / "config.rs").read_text(encoding="utf-8")
    defaults = {}
    for name in ("AppConfig", "LongTermMemoryConfig"):
        body = config.split("impl Default for " + name + " {", 1)[1].split("\n}", 1)[0]
        flags = re.findall(r"^\s+(\w+): (true|false),", body, re.M)
        defaults[name] = {k: v == "true" for k, v in flags}
    sync = (SERVER / "sync_rerank.rs").read_text(encoding="utf-8")
    deadline = re.search(r"const SYNC_RERANK_DEADLINE: Duration = Duration::from_millis\((\d+)\)", sync)
    if not versions or not all(defaults.values()) or not deadline:
        raise ValueError("missing source defaults")
    return dict(protocol={k: int(v) for k, v in versions}, defaults=defaults,
                sync_rerank_default_ms=int(deadline[1]))


def inventory(config):
    inputs = config["inputs"]
    data = ROOT / inputs["data"]
    files = {p.relative_to(data).as_posix(): fingerprint(p)
             for p in sorted(data.rglob("*")) if p.is_file()}
    assets = catalog()
    missing = []
    for name, entry in assets.items():
        path = next((p for p in (name, "rerank/" + name) if p in files), None)
        entry.update(path=path, status="present" if path else "missing")
        if not path:
            missing.append(name)
    targets = {}
    for key, target in config["baseline"].items():
        binary = ROOT / inputs["bin"] / target["binary"]
        names = list(assets) if target["assets"] == "catalog" else target["assets"]
        targets[key] = dict(target, assets=names, binary_digest=fingerprint(binary)
                            if binary.is_file() else None,
                            missing=[n for n in names if not assets[n]["path"]] if names else None,
                            observed=dict(loaded_handles=None, model_hits=None, threads=None,
                                          timeout_ms=None, protocol=None, switches=None))
    return dict(head=git("rev-parse", "HEAD"), status=git("status", "--short"),
                config=config, files=files, assets=assets, missing=missing, targets=targets,
                source=source_settings(), environment={k: os.getenv(k) for k in inputs["switches"]})


def previous(output, task, filename):
    candidates = sorted(output.glob("*/" + task + "/report.json"))
    if not candidates:
        raise FileNotFoundError("run " + task.replace("-", " ") + " first")
    return candidates[-1].with_name(filename)


def baseline(report, config, dest):
    snap = inventory(config)
    report["snapshot"] = snap
    report["scope"] = "disk and source inventory only"
    report["known_failures"] = ["windows-first-save", "windows-cng-lifetime", "windows-dacl"]
    # No live service or proxy trace in this local collector.
    unavailable = report["unavailable_ids"]
    for key, target in snap["targets"].items():
        write(dest / (key + ".json"), target)
        if not target["binary_digest"]:
            unavailable.append(key + ".binary")
        unavailable.append(key + ".runtime_trace")
    unavailable.extend(snap["missing"])
    report.update(executed=len(snap["assets"]) - len(snap["missing"]), expected=len(snap["assets"]),
                  denominator="catalog files", comparison_ready=False)
    if report["task"] == "baseline-verify":
        ref = previous(dest.parent.parent, "baseline-capture", "report.json")
        report["reference"] = ref.parent.parent.name
        captured = read(ref)
        if captured["failed_ids"]:
            report["failed_ids"].append("failed_capture")
        old = captured["snapshot"]
        for field in sorted(set(old) | set(snap)):
            if old.get(field) != snap.get(field):
                report["failed_ids"].append(field)
        for key, target in old["targets"].items():
            if read(ref.with_name(key + ".json")) != target:
                report["failed_ids"].append(key + ".json")
        report["inventory_matches"] = not report["failed_ids"]


def fixtures():
    event = dict(schema=1, instance="synthetic-1", seq=1, mode="pinyin", edit={"insert": "nihao"},
                 page_ticket=7, action="commit", cut=5, target="你好", ack="Applied",
                 authorization_epoch=3, timestamp_us=1000)
    cases = []

    def group(gate, good, **faults):
        for label, delta in [("positive", {})] + list(faults.items()):
            cases.append(dict(id=gate + "." + label, gate=gate, event=event,
                              observations=dict(good, **delta), expect=not delta))

    group("G0", dict(reference=["你好", "拟好"], ranked=["你好", "拟好"],
                     consumed=5, written="你好", score_error=0),
          zero_progress=dict(consumed=0), wrong_write=dict(written="拟好"))
    group("G1", dict(reference=["你", "拟", "泥"], pages=[["你"], ["拟", "泥"]],
                     cursors=[0, 1, 3], regular_first="你", after_relaxed="你"),
          stalled_cursor=dict(cursors=[0, 0, 3]), relaxed_changes_first=dict(after_relaxed="拟"),
          duplicate=dict(pages=[["你"], ["拟", "泥", "泥"]]))
    group("G2", dict(scalar=[12, 7], simd=[12, 7], unpruned_error=0,
                     top1_delta_lower_pp=-0.5, top5_delta_lower_pp=0),
          simd_mismatch=dict(simd=[12, 8]), quantization=dict(top1_delta_lower_pp=-0.51))
    # Synthetic independent updates. One ordinary page per update, one eligible task each.
    group("G3", dict(updates=10000, exposed=10000, good=10000, junk=0, junk_updates=0,
                     covered=10000, coverage_delta_lower_pp=0, page_changes=0),
          abstain_all=dict(exposed=0, good=0, covered=0),
          junk_full_page=dict(exposed=50000, good=0, junk=50000, junk_updates=10000, covered=0),
          low_coverage=dict(covered=5000), page_reordered=dict(page_changes=1),
          junk_rate=dict(good=9800, junk=200, junk_updates=200))
    group("G4", dict(current_page=7, current_epoch=3, authorized=True, effects=1,
                     trajectories=100000, differences=0),
          stale_page=dict(current_page=8), unauthorized=dict(authorized=False),
          revoked=dict(current_epoch=4), replay=dict(effects=2))
    group("G5", dict(rounds=1000, deleted=["word-1"], restored=["word-2"],
                     cross_domain=0, plaintext=0, false_durable_ack=0, top5_delta_lower_pp=-1),
          resurrected=dict(restored=["word-1"]), false_ack=dict(false_durable_ack=1))
    group("G6", dict(keys=10000, hot_p99_ms=3.9, reply_p99_ms=7.9, cpu_ms=2.5,
                     selectable_p99_ms=25, cold_ms=300, working_mib=80, sync_writes=0),
          hot_timeout=dict(hot_p99_ms=4), sync_io=dict(sync_writes=1))
    group("G7", dict(generation=2, segments=[2, 2], checksums=[True, True],
                     trusted_slot=True, lost_keys=0, resurrected=0),
          corrupt_segment=dict(checksums=[True, False]), mixed_generation=dict(segments=[1, 2]),
          bad_slot=dict(trusted_slot=False))
    return cases


def wilson(hits, total, sign):
    z = 1.96
    p = hits / total
    radius = z * ((p * (1 - p) + z*z / (4*total)) / total)**0.5
    return (p + z*z / (2*total) + sign * radius) / (1 + z*z / total)


def judge(gate, event, x):
    if gate == "G0":
        return (x["reference"] == x["ranked"] and x["score_error"] == 0
                and 0 < x["consumed"] == event["cut"] <= len(event["edit"]["insert"])
                and x["written"] == event["target"])
    if gate == "G1":
        cursors = x["cursors"]
        items = [item for page in x["pages"] for item in page]
        return (len(cursors) == len(x["pages"]) + 1
                and all(a < b for a, b in zip(cursors, cursors[1:]))
                and len(items) == len(set(items)) and set(items) == set(x["reference"])
                and x["regular_first"] == x["after_relaxed"])
    if gate == "G2":
        return (x["scalar"] == x["simd"] and x["unpruned_error"] == 0
                and min(x["top1_delta_lower_pp"], x["top5_delta_lower_pp"]) >= -0.5)
    if gate == "G3":
        n, m = x["updates"], x["exposed"]
        return (n > 0 and m > 0 and wilson(x["good"], m, -1) >= .95
                and wilson(x["junk"], m, 1) <= .01 and wilson(x["junk_updates"], n, 1) <= .01
                and wilson(x["covered"], n, -1) >= .70 and x["coverage_delta_lower_pp"] >= -1
                and x["page_changes"] == 0)
    if gate == "G4":
        return (x["trajectories"] >= 100000 and x["differences"] == 0 and x["authorized"]
                and x["current_page"] == event["page_ticket"] and x["effects"] == 1
                and x["current_epoch"] == event["authorization_epoch"] and event["ack"] == "Applied")
    if gate == "G5":
        return (x["rounds"] >= 1000 and set(x["deleted"]).isdisjoint(x["restored"])
                and x["cross_domain"] == x["plaintext"] == x["false_durable_ack"] == 0
                and x["top5_delta_lower_pp"] >= -1)
    if gate == "G6":
        return (x["keys"] >= 10000 and x["hot_p99_ms"] < 4 and x["reply_p99_ms"] < 8
                and x["cpu_ms"] <= 2.5 and x["selectable_p99_ms"] <= 25
                and x["cold_ms"] <= 300 and x["working_mib"] <= 80 and x["sync_writes"] == 0)
    if gate == "G7":
        return (x["trusted_slot"] and len(x["segments"]) == len(x["checksums"]) > 0
                and all(x["checksums"]) and set(x["segments"]) == {x["generation"]}
                and x["lost_keys"] == x["resurrected"] == 0)
    raise ValueError(gate)


def synthetic(report, config, dest):
    cases = fixtures()
    for index in range(8):
        labels = {c["expect"] for c in cases if c["gate"] == f"G{index}"}
        if labels != {True, False}:
            raise ValueError(f"G{index}.missing_polarity")
    if len({c["id"] for c in cases}) != len(cases):
        raise ValueError("duplicate fixture ID")
    report.update(scope="synthetic predicate checks only", expected=len(cases),
                  denominator="fixture cases", buckets=dict(Counter(c["gate"] for c in cases)))
    if report["task"] == "fixtures-build":
        path = dest / "fixtures.json"
        write(path, cases)
        if read(path) != cases:
            raise ValueError("fixture round trip")
        report["executed"] = len(cases)
    else:
        path = previous(dest.parent.parent, "fixtures-build", "fixtures.json")
        report["reference"] = path.parent.parent.name
        actual = read(path)
        if not actual:
            report["unavailable_ids"].append("fixtures")
            return
        if actual != cases:
            report["failed_ids"].append("fixture_inventory_changed")
            return
        results = {}
        for case in actual:
            runs = [judge(case["gate"], case["event"], case["observations"]) for _ in range(2)]
            results[case["id"]] = dict(expected=case["expect"], accepted=runs[0], repeat=runs[1])
            if any(result is not case["expect"] for result in runs):
                report["failed_ids"].append(case["id"])
        report.update(results=results, executed=len(results), repetitions=2)
        sample = next(c["observations"] for c in cases if c["id"] == "G3.positive")
        report["intervals"] = {
            key: [wilson(sample[key], sample[base], sign) for sign in (-1, 1)]
            for key, base in (("good", "exposed"), ("junk", "exposed"),
                              ("covered", "updates"), ("junk_updates", "updates"))
        }
    report["fixture_digest"] = fingerprint(path)


def cluster(path, line):
    if path.suffix == ".jsonl":
        row = json.loads(line)
        target, left = row["gold"], row.get("context", "")
    else:
        cols = line.split("\t")
        if path.stem.endswith("-intervals"):
            target, left = cols[1], ""
        elif len(cols) in (2, 3):
            target, left = cols[1], cols[2] if len(cols) == 3 else ""
        elif len(cols) in (4, 5):
            target, left = cols[3], cols[4] if len(cols) == 5 else ""
        else:
            raise ValueError("column count")
    if not isinstance(target, str) or not target or not isinstance(left, str):
        raise ValueError("invalid target/context")
    return target, left


def audit(report, config, dest):
    groups = defaultdict(lambda: defaultdict(list))
    folder = ROOT / config["inputs"]["eval"]
    counts = {}
    report.update(scope="historical regression files only", denominator="non-comment rows",
                  buckets=counts, excluded=["eval-private.tar.gpg"])
    for path in sorted(folder.glob("eval*")):
        if path.suffix not in (".tsv", ".txt", ".jsonl"):
            continue
        name = path.name
        stats = counts[name] = dict(fingerprint(path), rows=0, duplicate_rows=0)
        with path.open(encoding="utf-8-sig") as stream:
            for number, raw in enumerate(stream, 1):
                line = raw.rstrip("\r\n")
                if not line.strip() or line.startswith("#"):
                    continue
                report["expected"] += 1
                try:
                    key = cluster(path, line)
                except (ValueError, IndexError, KeyError, TypeError):
                    report["failed_ids"].append(f"{name}:{number}")
                    continue
                rows = groups[key][name]
                stats["duplicate_rows"] += bool(rows)
                rows.append(number)
                stats["rows"] += 1
                report["executed"] += 1
        if not stats["rows"]:
            report["unavailable_ids"].append(name)
    overlaps = Counter()
    conflicts = {}
    for key, members in groups.items():
        if len(members) == 1 and len(next(iter(members.values()))) == 1:
            continue
        encoded = json.dumps(key, ensure_ascii=False).encode("utf-8")
        ident = hashlib.sha256(encoded).hexdigest()
        conflicts[ident] = members
        if len(members) > 1:
            report["failed_ids"].append(ident)
            for a, b in combinations(members, 2):
                overlaps[a + " / " + b] += 1
    write(dest / "clusters.json", conflicts)
    report.update(unique_clusters=len(groups), pair_overlaps=dict(overlaps),
                  cross_file_clusters=sum(len(v) > 1 for v in conflicts.values()),
                  duplicate_rows=sum(v["duplicate_rows"] for v in counts.values()))


def main():
    if len(sys.argv) >= 3:
        task = "-".join(sys.argv[1:3])
        if task in {"release-inventory", "rollback-drill", "gates-g5-faults"}:
            import spec_v1_stage6
            return spec_v1_stage6.main()
        if "--clean" in sys.argv and task in {"pack-seed", "pack-release", "pack-reproduce",
                "update-faults", "train-calibrate", "quality-dev", "quality-legacy", "quality-compare"}:
            import spec_v1_clean
            return spec_v1_clean.main()
        import spec_v1_stage5
        if task == "g6-clean":
            return spec_v1_stage5.clean_abba()
        if " ".join(sys.argv[1:3]) in spec_v1_stage5.TASKS:
            return spec_v1_stage5.main()
        if task == "profile-migrate-check":
            import spec_v1_stage4
            return spec_v1_stage4.main()
        if task == "gates-run" and set(sys.argv[3:]) & {"G4_profile", "G5", "G6", "G7"}:
            requested = sys.argv[3:]
            earlier = [g for g in requested if g not in {"G4_profile", "G5", "G6", "G7"}]
            codes = []
            if earlier:
                codes.append(subprocess.call([sys.executable, __file__, "gates", "run", *earlier]))
            personal = [g for g in requested if g in {"G4_profile", "G5"}]
            if personal:
                import spec_v1_stage4
                codes.append(spec_v1_stage4.main(["gates", "run", *personal]))
            if "G6" in requested:
                spec_v1_stage5.main(["g6", "calibrated-latency"])
            if set(requested) & {"G6", "G7"}:
                print("Incomplete Windows device or release evidence")
                codes.append(2)
            return 1 if 1 in codes else max(codes)
        import spec_v1_stage1
        if task in spec_v1_stage1.TASKS:
            return spec_v1_stage1.main()
        if task == "gates-run":
            import spec_v1_stage3
            return spec_v1_stage3.main()
        if sys.argv[1] in {"facts", "pack", "readings", "model", "update"}:
            import spec_v1_stage2
            return spec_v1_stage2.main()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group")
    parser.add_argument("action")
    args = parser.parse_args()
    task = args.group + "-" + args.action
    import spec_v1_windows
    tasks = {"windows-e2e": spec_v1_windows.run, "baseline-capture": baseline, "baseline-verify": baseline,
             "fixtures-build": synthetic, "gates-selftest": synthetic, "split-audit": audit}
    if task not in tasks:
        parser.error("choose " + ", ".join(k.replace("-", " ") for k in tasks))
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    run = stamp + "-" + uuid.uuid4().hex[:8]
    report = dict(task=task, run_id=run, executed=0, expected=0, failed_ids=[],
                  unavailable_ids=[], release_verified=False, device=platform.platform(),
                  intervals=None, buckets={}, loaded_files=None)
    output = ROOT / "runs"
    try:
        config = read(ROOT / "spec-v1/run.json")
        if (config["schema"] != 1 or set(config["baseline"]) != {"P", "L", "O"}
                or not config["device"] or not config["authorization"]
                or not isinstance(config["seed"], int)
                or config["shard"] != [0, 1] or config["policy"] != "stage0_local_only"):
            raise ValueError("unsupported run configuration")
        configured = (ROOT / config["output"]).resolve()
        if ROOT not in configured.parents:
            raise ValueError("output must stay inside this worktree")
        output = configured
        report.update(head=git("rev-parse", "HEAD"), seed=config["seed"], config=config)
        dest = output / run / task
        dest.mkdir(parents=True)
        tasks[task](report, config, dest)
    except (FileNotFoundError, subprocess.CalledProcessError) as exc:
        report["unavailable_ids"].append(str(exc))
    except (OSError, ValueError, KeyError, TypeError, IndexError) as exc:
        report["failed_ids"].append(str(exc))
    if report["failed_ids"]:
        code = 1
    elif report["unavailable_ids"] or not report["executed"] or report["executed"] != report["expected"]:
        code = 2
    else:
        code = 0
    report.update(exit_code=code, status=["pass", "fail", "incomplete"][code])
    dest = output / run / task
    dest.mkdir(parents=True, exist_ok=True)
    write(dest / "report.json", report)
    print(f"{task} {report['status']} {report['executed']}/{report['expected']} "
          f"failed={len(report['failed_ids'])} unavailable={len(report['unavailable_ids'])} "
          f"{dest / 'report.json'}")
    return code


if __name__ == "__main__":
    raise SystemExit(main())
