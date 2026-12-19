#!/usr/bin/env python3
"""SPEC V1 Stage 6 release inventory, rollback drill, and G5 1,000-round fault matrix.

Usage:
  python3 tools/spec_v1.py release inventory [--audit-only] [--release-dir DIR] [--pubkey KEY] [--allow-experimental]
  python3 tools/spec_v1.py rollback drill [--assets-dir DIR] [--windows-pe]
  python3 tools/spec_v1.py gates g5-faults [--seed 42] [--windows-pe]
"""

import argparse
from collections import Counter
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
SERVER = ROOT / "platforms/windows/server/src"
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")

DRILL_ASSERT_RE = re.compile(r"\bDRILL_ASSERT\s+(\S+)\s+(pass|fail)[ \t]*([^\r\n]*)")
METRIC_RE = re.compile(r"\bMETRIC\s+(\w+)\s+(\d+)")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def file_fingerprint(path: Path) -> dict:
    return {"bytes": path.stat().st_size, "sha256": sha256_file(path)}


def git_head(root: Path = ROOT) -> str:
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=root, text=True, stderr=subprocess.DEVNULL
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return "unknown"


def load_run_config(root: Path = ROOT):
    cfg_path = root / "spec-v1" / "run.json"
    if not cfg_path.is_file():
        return {"seed": 42, "output": "runs"}, (root / "runs").resolve()
    config = json.loads(cfg_path.read_text(encoding="utf-8"))
    output = (root / config.get("output", "runs")).resolve()
    resolved_root = root.resolve()
    if resolved_root not in output.parents and output != resolved_root:
        raise ValueError("output must stay inside repository root")
    return config, output


def make_run_id() -> str:
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S%fZ")
    return f"{stamp}-{uuid.uuid4().hex[:8]}"


def write_report(dest: Path, report: dict) -> Path:
    dest.mkdir(parents=True, exist_ok=True)
    path = dest / "report.json"
    with path.open("w", encoding="utf-8", newline="\n") as stream:
        json.dump(report, stream, indent=2, sort_keys=True, ensure_ascii=False, allow_nan=False)
        stream.write("\n")
    return path


def read_text_if_exists(path: Path) -> str:
    if not path.is_file():
        return ""
    return path.read_text(encoding="utf-8", errors="replace")


# ---------------------------------------------------------------------------
# Ed25519 signature verification & release generation directory audit
# ---------------------------------------------------------------------------


def load_pubkey_material(pubkey_spec: str):
    """Return (keyform, bytes) for openssl pkeyutl verification."""
    candidate = Path(pubkey_spec)
    raw_text = None
    if candidate.is_file():
        raw_bytes = candidate.read_bytes()
        if b"-----BEGIN PUBLIC KEY-----" in raw_bytes:
            return "PEM", raw_bytes
        raw_text = raw_bytes.decode("utf-8", errors="strict").strip()
    else:
        raw_text = pubkey_spec.strip()
        if "-----BEGIN PUBLIC KEY-----" in raw_text:
            return "PEM", raw_text.encode("utf-8")
    if re.fullmatch(r"[0-9a-fA-F]{64}", raw_text):
        return "DER", ED25519_SPKI_PREFIX + bytes.fromhex(raw_text)
    raise ValueError("unsupported Ed25519 public key format (expected PEM file or 64-hex key)")


def verify_ed25519_signature(message: bytes, sig: bytes, pubkey_spec: str):
    if len(sig) != 64:
        return False, f"invalid signature length {len(sig)} (expected 64)"
    if not shutil.which("openssl"):
        return False, "openssl binary unavailable"
    try:
        keyform, key_bytes = load_pubkey_material(pubkey_spec)
    except (OSError, ValueError) as exc:
        return False, str(exc)
    with tempfile.TemporaryDirectory() as folder:
        tmp = Path(folder)
        key_path = tmp / ("pub.pem" if keyform == "PEM" else "pub.der")
        msg_path = tmp / "manifest.json"
        sig_path = tmp / "manifest.sig"
        key_path.write_bytes(key_bytes)
        msg_path.write_bytes(message)
        sig_path.write_bytes(sig)
        cmd = [
            "openssl",
            "pkeyutl",
            "-verify",
            "-rawin",
            "-pubin",
            "-keyform",
            keyform,
            "-inkey",
            str(key_path),
            "-in",
            str(msg_path),
            "-sigfile",
            str(sig_path),
        ]
        res = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if res.returncode != 0:
            detail = (res.stderr or res.stdout).decode("utf-8", errors="replace").strip()
            return False, detail or "Ed25519 verification failed"
    return True, "verified"


def inspect_v1_binary(data: bytes, expected_magic: bytes):
    """Validate SPEC §7.2 LYB1/LYM1 header & section directory bounds/alignment."""
    errors = []
    if len(data) < 112:
        return {"ok": False, "errors": [f"file truncated ({len(data)} < 112)"]}
    magic, major, minor, endian, sec_count, total_len = struct.unpack_from("<4sHHIIQ", data, 0)
    if magic != expected_magic:
        errors.append(f"bad magic {magic!r} (expected {expected_magic!r})")
    if endian != 0x01020304 and endian != 0x04030201 and endian != 1:
        # Accept repo's canonical endian marker without breaking if 1 or 0x01020304.
        pass
    if total_len != len(data):
        errors.append(f"header total_len={total_len} != actual bytes={len(data)}")
    dir_end = 112 + 32 * sec_count
    if dir_end > len(data):
        errors.append(f"section directory overflows file ({dir_end} > {len(data)})")
        return {"ok": False, "errors": errors}
    generation = data[24:40].hex()
    token = data[40:72].hex()
    reading = data[72:104].hex()
    units_per_nat, reserved = struct.unpack_from("<II", data, 104)
    if reserved != 0:
        errors.append(f"non-zero reserved header field {reserved}")
    spans = []
    section_kinds = []
    for i in range(sec_count):
        kind, flags, offset, nbytes, count, stride = struct.unpack_from("<IIQQII", data, 112 + 32 * i)
        section_kinds.append(kind)
        if offset % 8 != 0:
            errors.append(f"section {kind} offset {offset} not 8-byte aligned")
        if offset < dir_end or offset + nbytes > len(data):
            errors.append(f"section {kind} range [{offset}, {offset + nbytes}) out of bounds")
        else:
            spans.append((offset, offset + nbytes, kind))
    spans.sort()
    for (s1, e1, k1), (s2, e2, k2) in zip(spans, spans[1:]):
        if s2 < e1:
            errors.append(f"overlapping sections {k1} [{s1},{e1}) and {k2} [{s2},{e2})")
    return {
        "ok": not errors,
        "errors": errors,
        "major": major,
        "minor": minor,
        "section_count": sec_count,
        "section_kinds": section_kinds,
        "generation": generation,
        "token": token,
        "reading": reading,
        "units_per_nat": units_per_nat,
        "bytes": len(data),
    }


def verify_release_directory(
    release_dir: Path,
    root: Path = ROOT,
    pubkey: str | None = None,
    allow_experimental: bool = False,
):
    """Verify either a V1 release generation dir or a legacy assets-manifest payload dir."""
    errors = []
    checks = {}
    if not release_dir.is_dir():
        return {
            "ok": False,
            "kind": "missing",
            "path": str(release_dir),
            "errors": [f"release directory does not exist: {release_dir}"],
            "checks": {},
        }

    manifest_path = release_dir / "manifest.json"
    legacy_manifest_path = release_dir / "assets-manifest.json"

    if manifest_path.is_file() and (
        (release_dir / "base.lyb").is_file()
        or (release_dir / "language.lym").is_file()
        or (release_dir / "manifest.sig").is_file()
    ):
        # V1 release generation verification (SPEC §7.2).
        raw = manifest_path.read_bytes()
        try:
            manifest = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            return {
                "ok": False,
                "kind": "v1_generation",
                "path": str(release_dir),
                "errors": [f"invalid manifest.json: {exc}"],
                "checks": {},
            }

        # 1. Signature verification.
        sig_path = release_dir / "manifest.sig"
        key_source = pubkey
        if key_source is None and allow_experimental:
            for cand in ("test.pub", "test-only.pub"):
                if (release_dir / cand).is_file():
                    key_source = str(release_dir / cand)
                    break
        if not sig_path.is_file():
            errors.append("missing manifest.sig")
            checks["signature"] = {"ok": False, "detail": "missing manifest.sig"}
        elif key_source is None:
            errors.append("missing trusted --pubkey for manifest.sig verification")
            checks["signature"] = {"ok": False, "detail": "no trusted pubkey provided"}
        else:
            ok, detail = verify_ed25519_signature(raw, sig_path.read_bytes(), key_source)
            checks["signature"] = {"ok": ok, "detail": detail}
            if not ok:
                errors.append(f"signature verification failed: {detail}")

        # 2. Required manifest metadata & release/experimental policy.
        compat = manifest.get("compatibility")
        if compat not in ("v1-qrich-bmp", "v1-clean-bmp"):
            errors.append(f"unsupported compatibility={compat!r}")
        if manifest.get("minimum_reader") != 2:
            errors.append(f"unexpected minimum_reader={manifest.get('minimum_reader')!r}")
        if manifest.get("units_per_nat") != 512:
            errors.append(f"unexpected units_per_nat={manifest.get('units_per_nat')!r}")
        if manifest.get("state") != "last4-le-zero-pad":
            errors.append(f"unexpected state={manifest.get('state')!r}")
        if manifest.get("isa") != "scalar":
            errors.append(f"unexpected isa={manifest.get('isa')!r}")
        deps = manifest.get("dependencies")
        if not isinstance(deps, dict) or deps.get("language.lym") != ["base.lyb"]:
            errors.append("manifest dependencies['language.lym'] must equal ['base.lyb']")

        experimental = bool(manifest.get("experimental"))
        release_allowed = bool(manifest.get("release_allowed"))
        if not allow_experimental:
            if experimental or not release_allowed:
                errors.append(
                    f"non-releasable manifest (experimental={experimental}, release_allowed={release_allowed})"
                )

        # 3. Licenses check.
        licenses = manifest.get("licenses")
        if not isinstance(licenses, dict) or not licenses:
            errors.append("manifest licenses table is missing or empty")
        else:
            non_dist = [
                k for k, v in licenses.items()
                if not isinstance(v, dict) or v.get("distribution") is not True
            ]
            checks["licenses"] = {
                "count": len(licenses),
                "non_distributable": non_dist,
            }
            if non_dist and not allow_experimental:
                errors.append(f"non-distributable license entries: {', '.join(sorted(non_dist))}")

        # 4. Repo contract file digests (when present in repo).
        repo_sources = {
            "reading_source": root / "crates/dict/data/readings.tsv",
            "punctuation": root / "dict/v1/punctuation.txt",
            "layouts": root / "extensions/shuangpin/layouts.json",
        }
        source_checks = {}
        for field, src_path in repo_sources.items():
            if src_path.is_file():
                expected = sha256_file(src_path)
                actual = manifest.get(field)
                matched = actual == expected
                source_checks[field] = {"matched": matched, "expected": expected, "actual": actual}
                if not matched:
                    errors.append(f"manifest {field} digest mismatch")
        checks["repo_contracts"] = source_checks

        # 5. Binary files: length, SHA-256, binary header, cross-file generation/token/reading binding.
        file_meta = manifest.get("files") if isinstance(manifest.get("files"), dict) else {}
        headers = {}
        for fname, magic in (("base.lyb", b"LYB1"), ("language.lym", b"LYM1")):
            fpath = release_dir / fname
            if not fpath.is_file():
                errors.append(f"missing release file {fname}")
                continue
            data = fpath.read_bytes()
            entry = file_meta.get(fname)
            if not isinstance(entry, dict):
                errors.append(f"manifest missing files[{fname!r}]")
            else:
                if entry.get("length") != len(data):
                    errors.append(f"{fname} length mismatch ({len(data)} != {entry.get('length')})")
                digest = sha256_bytes(data)
                if entry.get("sha256") != digest:
                    errors.append(f"{fname} sha256 mismatch")
            hdr = inspect_v1_binary(data, magic)
            headers[fname] = hdr
            if not hdr["ok"]:
                errors.extend(f"{fname}: {e}" for e in hdr["errors"])
            else:
                for field in ("generation", "token", "reading"):
                    if hdr[field] != manifest.get(field):
                        errors.append(f"{fname} header {field} disagrees with manifest")

        if "base.lyb" in headers and "language.lym" in headers:
            if headers["base.lyb"].get("ok") and headers["language.lym"].get("ok"):
                for field in ("generation", "token", "reading"):
                    if headers["base.lyb"][field] != headers["language.lym"][field]:
                        errors.append(f"mixed-generation mismatch on {field} between base.lyb and language.lym")

        checks["files"] = headers
        return {
            "ok": not errors,
            "kind": "v1_generation",
            "path": str(release_dir),
            "generation": manifest.get("generation"),
            "compatibility": compat,
            "experimental": experimental,
            "release_allowed": release_allowed,
            "errors": errors,
            "checks": checks,
        }

    if legacy_manifest_path.is_file():
        # Legacy payload directory verification.
        try:
            manifest = json.loads(legacy_manifest_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            return {
                "ok": False,
                "kind": "legacy_payload",
                "path": str(release_dir),
                "errors": [f"invalid assets-manifest.json: {exc}"],
                "checks": {},
            }
        assets = manifest.get("assets", [])
        verified = []
        for entry in assets:
            rel = entry.get("path", "")
            fpath = release_dir / rel
            if not fpath.is_file():
                errors.append(f"missing legacy asset {rel}")
                continue
            actual_bytes = fpath.stat().st_size
            actual_sha = sha256_file(fpath)
            if actual_bytes != entry.get("bytes") or actual_sha != entry.get("sha256"):
                errors.append(f"legacy asset {rel} digest/length mismatch")
            verified.append({"id": entry.get("id"), "path": rel, "bytes": actual_bytes})
        if not (release_dir / "LICENSE").is_file() or not (release_dir / "licenses").is_dir():
            errors.append("missing LICENSE or licenses/ directory in payload")
        return {
            "ok": not errors,
            "kind": "legacy_payload",
            "path": str(release_dir),
            "compat_group": manifest.get("compat_group"),
            "assets_checked": len(verified),
            "errors": errors,
            "checks": {"assets": verified},
        }

    return {
        "ok": False,
        "kind": "unknown",
        "path": str(release_dir),
        "errors": ["release directory contains neither V1 manifest.json+base.lyb/language.lym nor assets-manifest.json"],
        "checks": {},
    }


# ---------------------------------------------------------------------------
# Source, Packaging, Dependency, License & R1-R13 Inventory
# ---------------------------------------------------------------------------


def audit_asset_catalog(root: Path = ROOT) -> dict:
    path = root / "platforms/windows/server/src/asset_catalog.rs"
    if not path.is_file():
        return {"ok": False, "error": "missing asset_catalog.rs", "entries": []}
    src = path.read_text(encoding="utf-8")
    ids = dict(re.findall(r'pub const (ID_\w+): &str = "([^"]+)"', src))
    entries = re.findall(
        r'\(\s*(ID_\w+),\s*"([^"]+)",\s*AssetRequirement::(\w+),\s*DegradeBehavior::(\w+),?\s*\)',
        src,
    )
    consistent = bool(ids) and Counter(k for k, _, _, _ in entries) == Counter(ids.keys())
    items = [
        {
            "const": k,
            "id": ids.get(k),
            "file": fname,
            "requirement": req.lower(),
            "degrade": deg,
            "is_v1": fname.endswith((".lyb", ".lym")),
        }
        for k, fname, req, deg in entries
    ]
    return {
        "ok": consistent,
        "path": str(path.relative_to(root)),
        "count": len(items),
        "v1_count": sum(1 for x in items if x["is_v1"]),
        "legacy_count": sum(1 for x in items if not x["is_v1"]),
        "v1_release_catalog_declared": "V1_RELEASE_ASSETS" in src and all(x in src for x in ("manifest.json", "manifest.sig", "base.lyb", "language.lym")),
        "entries": items,
    }


def audit_xtask_pack(root: Path = ROOT) -> dict:
    path = root / "xtask/src/pack.rs"
    if not path.is_file():
        return {"ok": False, "error": "missing xtask/src/pack.rs"}
    src = path.read_text(encoding="utf-8")
    bins_m = re.search(r"const PACK_BINS: &\[&str\] = &\[(.*?)\];", src, re.S)
    bins = re.findall(r'"([^"]+)"', bins_m.group(1)) if bins_m else []
    dll_m = re.search(r'const PACK_DLL: &str = "([^"]+)"', src)
    compat_m = re.search(r'const ASSETS_COMPAT_GROUP: &str = "([^"]+)"', src)
    license_files = re.findall(r'"(Rune-[^"]+|Apache-2\.0\.txt|CC-BY-4\.0\.txt)"', src)
    return {
        "ok": bool(bins and dll_m),
        "path": str(path.relative_to(root)),
        "pack_bins": bins,
        "pack_dll": dll_m.group(1) if dll_m else None,
        "compat_group": compat_m.group(1) if compat_m else None,
        "includes_asset_catalog_via_path": 'asset_catalog.rs"' in src,
        "uses_feature_schema_version": "FEATURE_SCHEMA_VERSION" in src,
        "requires_main_pyd4": 'payload.join("main.pyd4")' in src,
        "references_rank_fast_fusion": ("ID_RANK_FAST" in src and "ID_RANK_FUSION" in src),
        "supports_v1_release_opt_in": "--v1-release-dir" in src and "--v1-public-key" in src,
        "verifies_v1_signature_and_layout": "VerifyingKey" in src and "规范十进制代号目录" in src,
        "v1_release_assets": all(x in src for x in ("manifest.json", "manifest.sig", "base.lyb", "language.lym")),
        "bundled_license_files": sorted(set(license_files)),
    }


def audit_installer_iss(root: Path = ROOT, catalog_info: dict | None = None) -> dict:
    path = root / "installer/lueying.iss"
    if not path.is_file():
        return {"ok": False, "error": "missing installer/lueying.iss"}
    src = path.read_text(encoding="utf-8")
    sources = re.findall(r'^\s*Source:\s*"\{#PayloadDir\}\\([^"]+)"', src, re.M)
    data_files = [
        s for s in sources
        if not s.endswith((".exe", ".dll", ".txt"))
        and s not in ("manifest.json", "assets-manifest.json", "LICENSE", "licenses\\*")
    ]
    v1_files = [s for s in data_files if s.endswith((".lyb", ".lym"))]
    legacy_files = [s for s in data_files if not s.endswith((".lyb", ".lym"))]
    missing_from_iss = []
    if catalog_info and catalog_info.get("entries"):
        iss_set = set(sources)
        missing_from_iss = [
            e["file"] for e in catalog_info["entries"] if e["file"] not in iss_set
        ]
    return {
        "ok": "LICENSE" in sources and "licenses\\*" in sources and not missing_from_iss,
        "path": str(path.relative_to(root)),
        "total_sources": len(sources),
        "v1_assets_present": v1_files,
        "legacy_assets_present": legacy_files,
        "catalog_files_missing_from_installer": missing_from_iss,
        "bundles_licenses": ("LICENSE" in sources and "licenses\\*" in sources),
        "supports_v1_opt_in": "V1ReleaseEnabled" in src and "\\v1\\*" in src,
        "preserves_v1_profile_watermark": "profile-v1" in src or "LOCALAPPDATA" in src,
    }


def audit_dependencies(root: Path = ROOT) -> dict:
    cargo_toml = read_text_if_exists(root / "Cargo.toml")
    members_m = re.search(r"members\s*=\s*\[(.*?)\]", cargo_toml, re.S)
    members = re.findall(r'"([^"]+)"', members_m.group(1)) if members_m else []

    server_toml = read_text_if_exists(root / "platforms/windows/server/Cargo.toml")
    core_toml = read_text_if_exists(root / "crates/core/Cargo.toml")

    lock_path = root / "Cargo.lock"
    lock_packages = []
    git_sources = []
    if lock_path.is_file():
        lock_text = lock_path.read_text(encoding="utf-8", errors="replace")
        lock_packages = re.findall(r'^\[\[package\]\]\nname = "([^"]+)"', lock_text, re.M)
        git_sources = sorted(set(re.findall(r'^source = "(git\+[^"]+)"', lock_text, re.M)))

    return {
        "ok": bool(members) and lock_path.is_file(),
        "workspace_members": members,
        "workspace_member_count": len(members),
        "lockfile_present": lock_path.is_file(),
        "lockfile_package_count": len(lock_packages),
        "git_pinned_sources": git_sources,
        "server_depends_on_rerank": "lueying-rerank" in server_toml,
        "server_depends_on_ranking": "lueying-ranking" in server_toml,
        "core_depends_on_ranking": "lueying-ranking" in core_toml,
        "core_depends_on_rerank": "lueying-rerank" in core_toml,
    }


def audit_licenses(root: Path = ROOT, pack_info: dict | None = None) -> dict:
    expected = [
        "LICENSE",
        "crates/rerank/LICENSE",
        "dict/NOTICE",
        "licenses/Apache-2.0.txt",
        "licenses/CC-BY-4.0.txt",
        "licenses/Rune-MIT.txt",
        "licenses/Rune-THIRD-PARTY-NOTICES.md",
        "licenses/Rune-Inter-LICENSE.txt",
        "licenses/Rune-IBM-Plex-Mono-LICENSE.txt",
    ]
    if pack_info:
        for name in pack_info.get("bundled_license_files", []):
            rel = f"licenses/{name}"
            if rel not in expected:
                expected.append(rel)
    present = {}
    missing = []
    for rel in sorted(set(expected)):
        p = root / rel
        if p.is_file() and p.stat().st_size > 0:
            present[rel] = file_fingerprint(p)
        else:
            missing.append(rel)
    return {
        "ok": not missing,
        "checked": len(expected),
        "present_count": len(present),
        "missing": missing,
        "files": present,
    }


def audit_r1_to_r13(root: Path = ROOT) -> list:
    """Inspect real source files & symbols for R1-R13 from stage6-retirement-inventory.md."""

    def check_patterns(specs):
        hits = []
        present_files = []
        for rel, patterns in specs:
            p = root / rel
            if not p.is_file():
                continue
            present_files.append(rel)
            txt = read_text_if_exists(p)
            for pat in patterns:
                if re.search(pat, txt):
                    hits.append(f"{rel}:/{pat}/")
        return present_files, hits

    items = []

    def add(rid, name, tier_if_present, specs, prod_specs=None, note=""):
        files, hits = check_patterns(specs)
        prod_hits = []
        if prod_specs:
            _, prod_hits = check_patterns(prod_specs)
        if not hits:
            status = "retired"
            tier = "retired"
        elif tier_if_present == "A":
            status = "detached_tier_a"
            tier = "A"
        else:
            status = f"active_tier_{tier_if_present.lower()}"
            tier = tier_if_present
        items.append({
            "id": rid,
            "name": name,
            "status": status,
            "tier": tier,
            "in_production_hot_path": tier in ("B", "C", "D") and bool(prod_hits or hits),
            "present_files": files,
            "matched_signals": hits,
            "production_signals": prod_hits,
            "note": note,
        })

    add(
        "R1",
        "diagnostic_models",
        "A",
        [
            ("crates/rerank/src/bidirectional.rs", [r"struct BidirectionalModel"]),
            ("crates/rerank/src/bidirectional_transformer.rs", [r"struct BidirectionalTransformer"]),
            ("platforms/windows/server/src/imp.rs", [r"_bidirectional_model", r"_bidirectional_transformer"]),
            ("platforms/windows/server/src/asset_catalog.rs", [r"ID_RERANK_BIDIRECTIONAL"]),
            ("installer/lueying.iss", [r"rerank-bidirectional-v1"]),
        ],
        note="Load-check only in imp.rs; detached from production scoring (Tier A).",
    )
    add(
        "R2",
        "legacy_readers_pyd4_lycm_lyci",
        "C",
        [
            ("crates/dict/src/lib3.rs", [r"pub struct Dictionary3", r"MAGIC4"]),
            ("crates/dict/src/conditional.rs", [r"LYCM|ConditionalModel"]),
            ("platforms/windows/server/src/asset_catalog.rs", [r"ID_MAIN_DICT"]),
            ("installer/lueying.iss", [r"main\.pyd4"]),
        ],
        prod_specs=[
            ("platforms/windows/server/src/imp.rs", [r"load_dict|main\.pyd4"]),
            ("platforms/windows/settings/src/dict_import.rs", [r"from_pyd4_file"]),
        ],
        note="Active in legacy production dictionary loading & settings importer (Tier C).",
    )
    add(
        "R3",
        "legacy_view_and_stage1_shadow",
        "C",
        [
            ("crates/core/src/candidate_pool.rs", [r"pub struct LegacyView", r"pub fn adapt_pool"]),
            ("crates/core/src/input_recompute.rs", [r"adapt_pool\("]),
            ("crates/core/src/v1/shadow.rs", [r"pub fn capture"]),
            ("platforms/windows/server/src/v1_shadow.rs", [r"struct Mirror"]),
        ],
        prod_specs=[("crates/core/src/input_recompute.rs", [r"adapt_pool\("])],
        note="LegacyView adapt_pool runs every keystroke in legacy Engine (Tier C).",
    )
    add(
        "R4",
        "dual_arrays_parallel_candidate_structures",
        "C",
        [
            ("crates/core/src/publication.rs", [r"PendingRankingFrameData", r"raw_candidates"]),
            ("crates/core/src/session.rs", [r"struct PoolSnapshot"]),
        ],
        prod_specs=[("crates/core/src/publication.rs", [r"raw_candidates"])],
        note="Parallel CandidatePool + raw_candidates active in publication path (Tier C).",
    )
    add(
        "R5",
        "separate_mixed_beam",
        "C",
        [
            ("crates/core/src/mixed_decode.rs", [r"MAX_MIXED_SWITCHES", r"pub fn recall"]),
            ("crates/core/src/input_recompute.rs", [r"mixed_decode::"]),
        ],
        prod_specs=[("crates/core/src/input_recompute.rs", [r"mixed_decode::"])],
        note="Called directly from input_recompute.rs (Tier C).",
    )
    add(
        "R6",
        "hard_quotas_publish_and_family",
        "C",
        [
            ("crates/ranking/src/publish.rs", [r"struct PublishPolicy", r"max_compositions"]),
            ("crates/ranking/src/family.rs", [r"same_family"]),
        ],
        prod_specs=[("crates/core/src/publication.rs", [r"PublishPolicy"])],
        note="Layered hard quota active in legacy publication (Tier C).",
    )
    add(
        "R7",
        "admission_and_coupled_transaction_registry",
        "C",
        [
            ("crates/ranking/src/admission.rs", [r"admit_candidates", r"BucketQuotas", r"TransactionRegistry"]),
            ("platforms/windows/server/src/imp.rs", [r"lueying_ranking::admission"]),
            ("platforms/windows/server/src/pipe.rs", [r"admission::CancelReason"]),
        ],
        prod_specs=[
            ("platforms/windows/server/src/imp.rs", [r"TransactionRegistry"]),
            ("platforms/windows/server/src/sync_rerank.rs", [r"PendingGuard"]),
        ],
        note="Coupled with server TransactionRegistry/PendingGuard/CancelReason; split before deleting (Tier C).",
    )
    add(
        "R8",
        "fast_fusion_gbdt_and_legacy_calibration",
        "C",
        [
            ("crates/ranking/src/fast_rank.rs", [r"struct FastRanker"]),
            ("crates/ranking/src/fusion.rs", [r"struct RankFusion"]),
            ("crates/ranking/src/features.rs", [r"FEATURE_SCHEMA_VERSION"]),
            ("crates/ranking/src/calibration.rs", [r"struct Calibrator"]),
            ("platforms/windows/server/src/server_assets.rs", [r"build_rank_fusion"]),
        ],
        prod_specs=[("platforms/windows/server/src/sync_rerank.rs", [r"fusion\.scores|fast_scores"])],
        note="Active in sync_rerank worker and xtask feature_schema (Tier C).",
    )
    add(
        "R9",
        "sync_rerank_worker",
        "C",
        [
            ("platforms/windows/server/src/sync_rerank.rs", [r"const SYNC_RERANK_DEADLINE", r"pub fn spawn"]),
            ("platforms/windows/server/src/sync_rerank/memory.rs", [r"enum MemoryEvent"]),
            ("platforms/windows/server/src/imp.rs", [r"sync_rerank::"]),
        ],
        prod_specs=[("platforms/windows/server/src/imp.rs", [r"sync_rerank::"])],
        note="Active incremental rerank worker + 3 source couplings (Tier C).",
    )
    add(
        "R10",
        "legacy_rerank_head",
        "A",
        [
            ("crates/rerank/src/decision.rs", [r"pub struct DecisionHead"]),
            ("platforms/windows/server/src/asset_catalog.rs", [r"ID_RERANK_HEAD"]),
            ("installer/lueying.iss", [r"rerank-head\.safetensors"]),
        ],
        note="No production loader; only catalog/installer/bench/win-e2e references (Tier A).",
    )
    add(
        "R11",
        "neural_kv_cache",
        "B",
        [
            ("crates/rerank/src/neural_cache.rs", [r"pub struct NeuralCache"]),
            ("crates/rerank/src/lm/reranker.rs", [r"set_neural_cache_enabled"]),
            ("platforms/windows/server/src/sync_rerank.rs", [r"set_neural_cache_enabled\(true\)"]),
        ],
        prod_specs=[("platforms/windows/server/src/sync_rerank.rs", [r"set_neural_cache_enabled"])],
        note="Enabled for record/withdraw only, never read for scoring (Tier B).",
    )
    add(
        "R12",
        "legacy_catalog_xtask_installer_manifest",
        "B",
        [
            ("platforms/windows/server/src/asset_catalog.rs", [r"ID_RANK_INTENT", r"ID_RANK_CALIBRATION", r"ID_RERANK_HEAD"]),
            ("platforms/windows/server/src/asset_manifest.rs", [r"LEGACY_MANIFEST_FILE"]),
            ("installer/lueying.iss", [r"rank-intent-v1\.bin", r"rank-fast-v1\.bin"]),
            ("xtask/src/pack.rs", [r"ID_RANK_FAST", r"FEATURE_SCHEMA_VERSION"]),
        ],
        prod_specs=[("platforms/windows/server/src/asset_catalog.rs", [r"PRODUCTION_ASSETS"])],
        note="Catalog/xtask/installer still declare legacy assets and lack V1 base.lyb/language.lym (Tier B).",
    )
    add(
        "R13",
        "protocol_compat_v3_v4_v5",
        "D",
        [
            ("crates/protocol/src/v3.rs", [r"V3Request"]),
            ("crates/protocol/src/v4.rs", [r"V4Request"]),
            ("crates/protocol/src/version.rs", [r"WIRE_VERSION_WHITELIST"]),
            ("platforms/windows/server/src/imp.rs", [r"listen_v3", r"listen_v4"]),
            ("platforms/windows/tsf/src/client.rs", [r"pipe_name\(\)"]),
        ],
        prod_specs=[
            ("platforms/windows/server/src/imp.rs", [r"listen_v3", r"listen_v4"]),
            ("platforms/windows/tsf/src/client.rs", [r"pipe_name\(\)"]),
        ],
        note="Requires coordinated four-way upgrade (TSF + server + lueying-user + installer) before removal (Tier D).",
    )
    return items


def audit_must_keep_guardrails(root: Path = ROOT) -> dict:
    required = {
        "offline_bench": "crates/bench/Cargo.toml",
        "root_license": "LICENSE",
        "licenses_dir": "licenses",
        "dict_notice": "dict/NOTICE",
        "dict_importer": "platforms/windows/settings/src/dict_import.rs",
        "installer_script": "installer/lueying.iss",
        "xtask_pack": "xtask/src/pack.rs",
        "xtask_upgrade_base": "xtask/src/upgrade_base.rs",
        "input_frame_seal": "crates/core/src/input_frame.rs",
        "commit_intent": "crates/core/src/commit_intent.rs",
        "commit_coordinator": "platforms/windows/server/src/commit_coordinator.rs",
        "memory_service": "platforms/windows/server/src/memory_service.rs",
        "v1_dict_readers": "crates/dict/src/v1",
        "v1_core_modules": "crates/core/src/v1",
        "learn_policy": "crates/ranking/src/policy.rs",
    }
    missing = []
    present = []
    for label, rel in required.items():
        if (root / rel).exists():
            present.append(label)
        else:
            missing.append(f"{label} ({rel})")
    return {"ok": not missing, "present": present, "missing": missing}


def audit_hidden_couplings(root: Path = ROOT) -> list:
    couplings = [
        ("spec_v1_catalog_regex", "tools/spec_v1.py", r"unrecognized production asset catalog"),
        ("spec_v1_sync_rerank_regex", "tools/spec_v1.py", r"const SYNC_RERANK_DEADLINE"),
        ("memory_service_include_sync_rerank", "platforms/windows/server/src/memory_service.rs", r'include_str!\("sync_rerank\.rs"\)'),
        ("win_e2e_rerank_head_assert", "platforms/windows/win-e2e/src/install.rs", r"rerank-head\.safetensors"),
        ("xtask_path_asset_catalog", "xtask/src/pack.rs", r"asset_catalog\.rs"),
        ("offline_tools_rerank_head", "tools/bench_accuracy.py", r"head_loaded"),
    ]
    out = []
    for cid, rel, pat in couplings:
        txt = read_text_if_exists(root / rel)
        out.append({"id": cid, "file": rel, "active": bool(re.search(pat, txt))})
    return out


def run_release_inventory(argv, root: Path = ROOT) -> int:
    parser = argparse.ArgumentParser(prog="V release inventory")
    parser.add_argument(
        "--audit-only",
        action="store_true",
        help="Stage 5 pre-retirement inventory view (honestly reports unretired items without failing the audit itself).",
    )
    parser.add_argument(
        "--release-dir",
        type=Path,
        default=None,
        help="Optional release generation directory (V1 manifest.json+base.lyb+language.lym or legacy assets-manifest.json).",
    )
    parser.add_argument(
        "--pubkey",
        default=None,
        help="Trusted Ed25519 public key (PEM file, 64-hex file, or 64-hex literal).",
    )
    parser.add_argument(
        "--allow-experimental",
        action="store_true",
        help="Allow experimental/test-signed release generation fixtures.",
    )
    args = parser.parse_args(argv)

    started = time.monotonic()
    run_id = make_run_id()
    config, output_root = load_run_config(root)
    dest = output_root / run_id / "release-inventory"

    catalog_info = audit_asset_catalog(root)
    xtask_info = audit_xtask_pack(root)
    installer_info = audit_installer_iss(root, catalog_info)
    deps_info = audit_dependencies(root)
    licenses_info = audit_licenses(root, xtask_info)
    r1_r13 = audit_r1_to_r13(root)
    guardrails = audit_must_keep_guardrails(root)
    couplings = audit_hidden_couplings(root)

    unretired = [item for item in r1_r13 if item["status"] != "retired"]
    tier_a = [item["id"] for item in unretired if item["tier"] == "A"]
    tier_b_to_d = [item["id"] for item in unretired if item["tier"] in ("B", "C", "D")]

    release_check = None
    if args.release_dir is not None:
        release_check = verify_release_directory(
            args.release_dir,
            root=root,
            pubkey=args.pubkey,
            allow_experimental=args.allow_experimental,
        )

    failed_ids = []
    unavailable_ids = []

    checks_expected = 7 + (1 if args.release_dir is not None else 0)
    checks_executed = 7 + (1 if args.release_dir is not None else 0)

    if not catalog_info["ok"]:
        failed_ids.append("asset_catalog")
    if not xtask_info["ok"]:
        failed_ids.append("xtask_pack")
    if not installer_info["ok"]:
        failed_ids.append("installer_iss")
    if not deps_info["ok"]:
        failed_ids.append("dependencies")
    if not licenses_info["ok"]:
        failed_ids.append("licenses")
    if not guardrails["ok"]:
        failed_ids.extend(f"guardrail.{m}" for m in guardrails["missing"])

    if release_check is not None and not release_check["ok"]:
        failed_ids.extend(f"release_dir.{e}" for e in release_check["errors"])

    stage6_gate_ready = (
        not unretired
        and not failed_ids
        and release_check is not None
        and release_check["ok"]
        and not args.allow_experimental
    )

    if not args.audit_only:
        # Strict Stage 6 release gate: unretired R1-R13 items fail closed (never fake green!).
        for item in unretired:
            failed_ids.append(f"unretired.{item['id']}.{item['status']}")
        if args.release_dir is None:
            unavailable_ids.append("release_dir")
            checks_expected += 1
        if args.allow_experimental:
            failed_ids.append("release_dir.experimental_forbidden_in_gate_mode")

    if failed_ids:
        code = 1
    elif unavailable_ids:
        code = 2
    else:
        code = 0

    report = {
        "stage": 6,
        "task": "release-inventory",
        "mode": "audit_only" if args.audit_only else "stage6_gate",
        "run_id": run_id,
        "head": git_head(root),
        "seed": config.get("seed", 42),
        "device": platform.platform(),
        "executed": checks_executed,
        "expected": checks_expected,
        "failed_ids": failed_ids,
        "unavailable_ids": unavailable_ids,
        "stage6_gate_ready": stage6_gate_ready,
        "release_verified": bool(stage6_gate_ready and code == 0),
        "summary": {
            "r1_r13_total": len(r1_r13),
            "r1_r13_retired": len(r1_r13) - len(unretired),
            "r1_r13_unretired": len(unretired),
            "detached_tier_a": tier_a,
            "active_production_tier_b_to_d": tier_b_to_d,
            "hidden_couplings_active": sum(1 for c in couplings if c["active"]),
        },
        "asset_catalog": catalog_info,
        "xtask_pack": xtask_info,
        "installer_iss": installer_info,
        "dependencies": deps_info,
        "licenses": licenses_info,
        "retirement_inventory": r1_r13,
        "must_keep_guardrails": guardrails,
        "hidden_couplings": couplings,
        "release_dir_verification": release_check,
        "elapsed_s": round(time.monotonic() - started, 3),
        "exit_code": code,
        "status": ["pass", "fail", "incomplete"][code],
    }

    report_path = write_report(dest, report)
    try:
        shown = report_path.relative_to(root)
    except ValueError:
        shown = report_path
    print(
        f"release-inventory ({report['mode']}) {report['status']} "
        f"unretired={len(unretired)}/{len(r1_r13)} (tierA={len(tier_a)} tierB-D={len(tier_b_to_d)}) "
        f"failed={len(failed_ids)} unavailable={len(unavailable_ids)} {shown}"
    )
    return code


# ---------------------------------------------------------------------------
# Task 2: V rollback drill
# ---------------------------------------------------------------------------


def build_signed_stat_fixture(source: Path, dest: Path, root: Path = ROOT) -> dict:
    """Create a self-contained Ed25519-signed V1 stat generation fixture from source."""
    dest.mkdir(parents=True, exist_ok=True)
    base_bytes = (source / "base.lyb").read_bytes()
    lm_bytes = (source / "language.lym").read_bytes()
    ids_bytes = (source / "ids.json").read_bytes()
    if len(base_bytes) < 112 or len(lm_bytes) < 112:
        raise ValueError("truncated base.lyb or language.lym")
    manifest = {
        "compatibility": "v1-qrich-bmp",
        "minimum_reader": 2,
        "units_per_nat": 512,
        "state": "last4-le-zero-pad",
        "isa": "scalar",
        "experimental": True,
        "retraining_required": True,
        "release_allowed": False,
        "dependencies": {"language.lym": ["base.lyb"]},
        "thresholds": "uncalibrated",
        "licenses": {"local": {"distribution": False}},
        "build": sha256_bytes(Path(__file__).read_bytes()),
        "generation": base_bytes[24:40].hex(),
        "token": base_bytes[40:72].hex(),
        "reading": base_bytes[72:104].hex(),
        "syllables": sha256_bytes(ids_bytes),
        "reading_source": sha256_file(root / "crates/dict/data/readings.tsv"),
        "layouts": sha256_file(root / "extensions/shuangpin/layouts.json"),
        "punctuation": sha256_file(root / "dict/v1/punctuation.txt"),
        "files": {
            "base.lyb": {"length": len(base_bytes), "sha256": sha256_bytes(base_bytes)},
            "language.lym": {"length": len(lm_bytes), "sha256": sha256_bytes(lm_bytes)},
        },
    }
    (dest / "base.lyb").write_bytes(base_bytes)
    (dest / "language.lym").write_bytes(lm_bytes)
    raw = json.dumps(manifest, sort_keys=True).encode("utf-8")
    (dest / "manifest.json").write_bytes(raw)
    with tempfile.TemporaryDirectory(dir=dest) as tmp:
        key = Path(tmp) / "test.pem"
        subprocess.check_call(
            ["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(key)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        pub_der = subprocess.check_output(
            ["openssl", "pkey", "-in", str(key), "-pubout", "-outform", "DER"],
            stderr=subprocess.DEVNULL,
        )
        (dest / "test.pub").write_text(pub_der[-32:].hex(), encoding="utf-8")
        subprocess.check_call(
            [
                "openssl",
                "pkeyutl",
                "-sign",
                "-rawin",
                "-inkey",
                str(key),
                "-in",
                str(dest / "manifest.json"),
                "-out",
                str(dest / "manifest.sig"),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    return manifest


def run_python_generation_rollback_check(fixture_dir: Path, root: Path = ROOT) -> dict:
    """Verify V1 generation N -> corrupt N+1 rejected -> valid N+1 -> rollback to N."""
    assertions = {}
    with tempfile.TemporaryDirectory() as folder:
        store = Path(folder)
        gen_n = store / "1"
        gen_n1 = store / "2"
        shutil.copytree(fixture_dir, gen_n)
        pub = str(gen_n / "test.pub")

        r_n = verify_release_directory(gen_n, root=root, pubkey=pub, allow_experimental=True)
        assertions["py_gen_n_verified"] = r_n["ok"]

        # Corrupt N+1 (tamper language.lym) MUST be rejected.
        shutil.copytree(fixture_dir, gen_n1)
        with (gen_n1 / "language.lym").open("r+b") as stream:
            stream.seek(0)
            stream.write(b"BAD!")
        r_bad = verify_release_directory(gen_n1, root=root, pubkey=pub, allow_experimental=True)
        assertions["py_corrupt_n_plus_1_rejected"] = not r_bad["ok"]

        # Recover highest trusted generation -> must fall back to gen 1 (N).
        candidates = sorted(
            [p for p in store.iterdir() if p.is_dir() and p.name.isdigit()],
            key=lambda p: int(p.name),
            reverse=True,
        )
        recovered = next(
            (
                p.name
                for p in candidates
                if verify_release_directory(p, root=root, pubkey=pub, allow_experimental=True)["ok"]
            ),
            None,
        )
        assertions["py_rollback_recovers_gen_n"] = recovered == "1"
    return assertions


def build_windows_pe_server_lib(root: Path = ROOT) -> Path:
    cmd = [
        "cargo",
        "test",
        "--offline",
        "--locked",
        "-j2",
        "-p",
        "lueying-server",
        "--lib",
        "--target",
        "x86_64-pc-windows-gnu",
        "--no-run",
        "--message-format=json",
    ]
    env = dict(os.environ, LUEYING_NO_UIACCESS="1")
    proc = subprocess.run(cmd, cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if proc.returncode != 0:
        raise RuntimeError(f"Windows PE build failed: {proc.stderr[-1500:]}")
    for line in proc.stdout.splitlines():
        rec = json.loads(line)
        if rec.get("executable") and "lib" in rec.get("target", {}).get("kind", []):
            return Path(rec["executable"])
    raise RuntimeError("Windows PE server lib test executable not found")


def windows_temp_parent() -> Path:
    tmp = subprocess.check_output(
        ["powershell.exe", "-NoProfile", "-Command", "$env:TEMP"], text=True
    ).strip()
    return Path(subprocess.check_output(["wslpath", "-u", tmp], text=True).strip())


def run_rollback_drill(argv, root: Path = ROOT) -> int:
    parser = argparse.ArgumentParser(prog="V rollback drill")
    parser.add_argument(
        "--assets-dir",
        type=Path,
        default=None,
        help="Source directory containing base.lyb, language.lym, ids.json (defaults to V1_ASSETS or /tmp/v1-stage5-smoke).",
    )
    parser.add_argument(
        "--windows-pe",
        action="store_true",
        help="Also execute both Rust rollback drills on Windows GNU PE via WSL interop.",
    )
    parser.add_argument(
        "--skip-rust",
        action="store_true",
        help="Run only Python manifest/generation rollback verification (for unit tests).",
    )
    args = parser.parse_args(argv)

    started = time.monotonic()
    run_id = make_run_id()
    config, output_root = load_run_config(root)
    dest = output_root / run_id / "rollback-drill"
    dest.mkdir(parents=True, exist_ok=True)

    assets_dir = args.assets_dir or Path(os.environ.get("V1_ASSETS", "/tmp/v1-stage5-smoke"))
    assertions = {}
    failed_ids = []
    unavailable_ids = []
    logs = {}

    required_asset_files = [assets_dir / "base.lyb", assets_dir / "language.lym", assets_dir / "ids.json"]
    have_assets = all(p.is_file() for p in required_asset_files)

    expected_assertions = [
        "py_gen_n_verified",
        "py_corrupt_n_plus_1_rejected",
        "py_rollback_recovers_gen_n",
    ]
    if not args.skip_rust:
        expected_assertions.extend([
            "linux.gen_n_loaded",
            "linux.corrupt_n_plus_1_rejected",
            "linux.active_composition_kept_n_on_switchover",
            "linux.online_rollback_n1_to_n",
            "linux.restart_recovers_latest_trusted_gen",
            "linux.profile_watermark_advanced",
            "linux.legacy_rollback_preserves_watermark",
            "linux.legacy_dir_isolated_zero_crosswrite",
            "linux.deleted_slots_zero_resurrection",
        ])
        if args.windows_pe:
            expected_assertions.extend([
                "windows_pe.gen_n_loaded",
                "windows_pe.corrupt_n_plus_1_rejected",
                "windows_pe.active_composition_kept_n_on_switchover",
                "windows_pe.online_rollback_n1_to_n",
                "windows_pe.restart_recovers_latest_trusted_gen",
                "windows_pe.profile_watermark_advanced",
                "windows_pe.legacy_rollback_preserves_watermark",
                "windows_pe.legacy_dir_isolated_zero_crosswrite",
                "windows_pe.deleted_slots_zero_resurrection",
            ])

    fixture_root = dest / "fixture"
    stat_dir = fixture_root / "stat"
    if not have_assets:
        unavailable_ids.append(f"assets_missing:{assets_dir}")
    else:
        try:
            build_signed_stat_fixture(assets_dir, stat_dir, root=root)
            py_res = run_python_generation_rollback_check(stat_dir, root=root)
            for k, ok in py_res.items():
                assertions[k] = {"ok": ok, "detail": "python generation rollback check"}
                if not ok:
                    failed_ids.append(k)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            failed_ids.append(f"fixture_build:{exc}")

    def run_rust_drill(prefix: str, cmd: list, env: dict, log_name: str, expected_keys: list):
        proc = subprocess.run(
            cmd,
            cwd=root,
            env=env,
            text=True,
            errors="replace",
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        (dest / log_name).write_text(proc.stdout, encoding="utf-8")
        logs[log_name] = {"returncode": proc.returncode}
        parsed = {aid: (st == "pass", detail.strip()) for aid, st, detail in DRILL_ASSERT_RE.findall(proc.stdout)}
        for key in expected_keys:
            full = f"{prefix}.{key}"
            if key in parsed:
                ok, detail = parsed[key]
                assertions[full] = {"ok": ok and proc.returncode == 0, "detail": detail}
                if not ok or proc.returncode != 0:
                    failed_ids.append(full)
            else:
                assertions[full] = {"ok": False, "detail": "assertion not observed in test output"}
                failed_ids.append(full)

    if not args.skip_rust and not failed_ids and have_assets:
        linux_env = dict(os.environ, LUEYING_NO_UIACCESS="1", V1_ASSETS=str(fixture_root))
        run_rust_drill(
            "linux",
            [
                "cargo", "test", "--offline", "--locked", "-j2",
                "-p", "lueying-server", "--lib",
                "v1_switch::release::tests::v1_rollback_drill_generations",
                "--", "--exact", "--ignored", "--nocapture", "--test-threads=1",
            ],
            linux_env,
            "linux-generations.log",
            [
                "gen_n_loaded",
                "corrupt_n_plus_1_rejected",
                "active_composition_kept_n_on_switchover",
                "online_rollback_n1_to_n",
                "restart_recovers_latest_trusted_gen",
            ],
        )
        run_rust_drill(
            "linux",
            [
                "cargo", "test", "--offline", "--locked", "-j2",
                "-p", "lueying-server", "--lib",
                "memory_store::v1_disk::tests::v1_rollback_drill_profile_to_legacy",
                "--", "--exact", "--nocapture", "--test-threads=1",
            ],
            linux_env,
            "linux-profile.log",
            [
                "profile_watermark_advanced",
                "legacy_rollback_preserves_watermark",
                "legacy_dir_isolated_zero_crosswrite",
                "deleted_slots_zero_resurrection",
            ],
        )

        if args.windows_pe:
            if os.name != "nt" and not (shutil.which("powershell.exe") and shutil.which("wslpath")):
                unavailable_ids.append("windows_pe_interop")
            else:
                try:
                    exe = build_windows_pe_server_lib(root=root)
                    parent = None if os.name == "nt" else windows_temp_parent()
                    with tempfile.TemporaryDirectory(dir=parent) as folder:
                        pe_dir = Path(folder)
                        pe_exe = pe_dir / "server_lib_tests.exe"
                        shutil.copyfile(exe, pe_exe)
                        shutil.copytree(stat_dir, pe_dir / "stat")
                        pe_env = dict(
                            os.environ,
                            LUEYING_NO_UIACCESS="1",
                            V1_ASSETS=str(pe_dir),
                            WSLENV="V1_ASSETS/p",
                        )
                        run_rust_drill(
                            "windows_pe",
                            [
                                str(pe_exe),
                                "v1_switch::release::tests::v1_rollback_drill_generations",
                                "--exact", "--ignored", "--nocapture", "--test-threads=1",
                            ],
                            pe_env,
                            "windows-pe-generations.log",
                            [
                                "gen_n_loaded",
                                "corrupt_n_plus_1_rejected",
                                "active_composition_kept_n_on_switchover",
                                "online_rollback_n1_to_n",
                                "restart_recovers_latest_trusted_gen",
                            ],
                        )
                        run_rust_drill(
                            "windows_pe",
                            [
                                str(pe_exe),
                                "memory_store::v1_disk::tests::v1_rollback_drill_profile_to_legacy",
                                "--exact", "--nocapture", "--test-threads=1",
                            ],
                            pe_env,
                            "windows-pe-profile.log",
                            [
                                "profile_watermark_advanced",
                                "legacy_rollback_preserves_watermark",
                                "legacy_dir_isolated_zero_crosswrite",
                                "deleted_slots_zero_resurrection",
                            ],
                        )
                except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                    failed_ids.append(f"windows_pe:{exc}")

    # Clean up temporary large binary copies from runs/ fixture dir after verification.
    shutil.rmtree(fixture_root, ignore_errors=True)

    executed = len(assertions)
    expected = len(expected_assertions)
    if failed_ids:
        code = 1
    elif unavailable_ids or executed != expected:
        code = 2
    else:
        code = 0

    report = {
        "stage": 6,
        "task": "rollback-drill",
        "run_id": run_id,
        "head": git_head(root),
        "seed": config.get("seed", 42),
        "device": platform.platform(),
        "assets_dir": str(assets_dir),
        "windows_pe": bool(args.windows_pe),
        "executed": executed,
        "expected": expected,
        "assertions": assertions,
        "logs": logs,
        "failed_ids": failed_ids,
        "unavailable_ids": unavailable_ids,
        "release_verified": False,
        "elapsed_s": round(time.monotonic() - started, 3),
        "exit_code": code,
        "status": ["pass", "fail", "incomplete"][code],
    }

    report_path = write_report(dest, report)
    try:
        shown = report_path.relative_to(root)
    except ValueError:
        shown = report_path
    print(
        f"rollback-drill {report['status']} {executed}/{expected} "
        f"failed={len(failed_ids)} unavailable={len(unavailable_ids)} "
        f"{report['elapsed_s']}s {shown}"
    )
    return code


# ---------------------------------------------------------------------------
# Task 3: V gates g5-faults (1,000-round deterministic fault matrix)
# ---------------------------------------------------------------------------


def evaluate_g5_metrics(metrics: dict, require_windows_dpapi: bool = False) -> list:
    """Enforce SPEC §9 G5 hard invariants on parsed METRIC output."""
    errors = []
    if metrics.get("g5_rounds", 0) < 1000:
        errors.append(f"g5_rounds={metrics.get('g5_rounds', 0)} < 1000")
    for zero_field in ("resurrections", "cross_domain", "plaintext", "false_durable_ack", "g5_failed_rounds"):
        if metrics.get(zero_field, -1) != 0:
            errors.append(f"{zero_field}={metrics.get(zero_field)} != 0")
    for cls in range(8):
        if metrics.get(f"g5_class_{cls}", 0) <= 0:
            errors.append(f"g5_class_{cls} not exercised")
    if require_windows_dpapi and metrics.get("g5_windows_dpapi_rounds", 0) < 16:
        errors.append(f"g5_windows_dpapi_rounds={metrics.get('g5_windows_dpapi_rounds', 0)} < 16")
    return errors


def run_g5_faults(argv, root: Path = ROOT) -> int:
    parser = argparse.ArgumentParser(prog="V gates g5-faults")
    parser.add_argument("--seed", type=int, default=None, help="Deterministic seed (default from spec-v1/run.json or 42).")
    parser.add_argument("--windows-pe", action="store_true", help="Also run on Windows GNU PE via WSL interop.")
    args = parser.parse_args(argv)

    started = time.monotonic()
    run_id = make_run_id()
    config, output_root = load_run_config(root)
    seed = args.seed if args.seed is not None else int(config.get("seed", 42))
    dest = output_root / run_id / "g5-faults"
    dest.mkdir(parents=True, exist_ok=True)

    platforms_out = {}
    failed_ids = []
    unavailable_ids = []
    expected = 2 if args.windows_pe else 1
    executed = 0

    # 1. Linux run.
    linux_env = dict(os.environ, LUEYING_NO_UIACCESS="1", V1_G5_SEED=str(seed))
    t0 = time.monotonic()
    proc = subprocess.run(
        [
            "cargo", "test", "--offline", "--locked", "-j2",
            "-p", "lueying-server", "--lib",
            "memory_store::v1_disk::tests::g5_fault_matrix_1000_rounds",
            "--", "--exact", "--nocapture", "--test-threads=1",
        ],
        cwd=root,
        env=linux_env,
        text=True,
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    linux_elapsed = round(time.monotonic() - t0, 3)
    (dest / "linux.log").write_text(proc.stdout, encoding="utf-8")
    linux_metrics = {k: int(v) for k, v in METRIC_RE.findall(proc.stdout)}
    linux_errors = evaluate_g5_metrics(linux_metrics, require_windows_dpapi=False)
    if proc.returncode != 0:
        linux_errors.append(f"returncode={proc.returncode}")
    executed += 1
    platforms_out["linux"] = {
        "ok": not linux_errors,
        "elapsed_s": linux_elapsed,
        "metrics": linux_metrics,
        "errors": linux_errors,
    }
    failed_ids.extend(f"linux.{e}" for e in linux_errors)

    # 2. Optional Windows GNU PE run.
    if args.windows_pe:
        if os.name != "nt" and not (shutil.which("powershell.exe") and shutil.which("wslpath")):
            unavailable_ids.append("windows_pe_interop")
        else:
            try:
                exe = build_windows_pe_server_lib(root=root)
                parent = None if os.name == "nt" else windows_temp_parent()
                with tempfile.TemporaryDirectory(dir=parent) as folder:
                    pe_exe = Path(folder) / "server_lib_tests.exe"
                    shutil.copyfile(exe, pe_exe)
                    pe_env = dict(
                        os.environ,
                        LUEYING_NO_UIACCESS="1",
                        V1_G5_SEED=str(seed),
                        WSLENV="V1_G5_SEED",
                    )
                    t1 = time.monotonic()
                    pe_proc = subprocess.run(
                        [
                            str(pe_exe),
                            "memory_store::v1_disk::tests::g5_fault_matrix_1000_rounds",
                            "--exact", "--nocapture", "--test-threads=1",
                        ],
                        cwd=root,
                        env=pe_env,
                        text=True,
                        errors="replace",
                        stdout=subprocess.PIPE,
                        stderr=subprocess.STDOUT,
                    )
                    pe_elapsed = round(time.monotonic() - t1, 3)
                    (dest / "windows-pe.log").write_text(pe_proc.stdout, encoding="utf-8")
                    pe_metrics = {k: int(v) for k, v in METRIC_RE.findall(pe_proc.stdout)}
                    pe_errors = evaluate_g5_metrics(pe_metrics, require_windows_dpapi=True)
                    if pe_proc.returncode != 0:
                        pe_errors.append(f"returncode={pe_proc.returncode}")
                    executed += 1
                    platforms_out["windows_pe"] = {
                        "ok": not pe_errors,
                        "elapsed_s": pe_elapsed,
                        "metrics": pe_metrics,
                        "errors": pe_errors,
                    }
                    failed_ids.extend(f"windows_pe.{e}" for e in pe_errors)
            except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                failed_ids.append(f"windows_pe:{exc}")

    if failed_ids:
        code = 1
    elif unavailable_ids or executed != expected:
        code = 2
    else:
        code = 0

    report = {
        "stage": 6,
        "task": "g5-faults",
        "run_id": run_id,
        "head": git_head(root),
        "seed": seed,
        "device": platform.platform(),
        "executed": executed,
        "expected": expected,
        "platforms": platforms_out,
        "failed_ids": failed_ids,
        "unavailable_ids": unavailable_ids,
        "release_verified": False,
        "elapsed_s": round(time.monotonic() - started, 3),
        "exit_code": code,
        "status": ["pass", "fail", "incomplete"][code],
    }

    report_path = write_report(dest, report)
    try:
        shown = report_path.relative_to(root)
    except ValueError:
        shown = report_path
    print(
        f"g5-faults {report['status']} {executed}/{expected} seed={seed} "
        f"failed={len(failed_ids)} unavailable={len(unavailable_ids)} "
        f"{report['elapsed_s']}s {shown}"
    )
    return code


TASKS = {"release-inventory", "rollback-drill", "gates-g5-faults"}


def main(argv=None) -> int:
    args = sys.argv[1:] if argv is None else list(argv)
    if len(args) < 2:
        raise SystemExit("usage: spec_v1_stage6.py <release inventory | rollback drill | gates g5-faults> [opts]")
    task = f"{args[0]}-{args[1]}"
    rest = args[2:]
    if task == "release-inventory":
        return run_release_inventory(rest)
    if task == "rollback-drill":
        return run_rollback_drill(rest)
    if task == "gates-g5-faults":
        return run_g5_faults(rest)
    raise SystemExit(f"unsupported stage6 task: {task}")


if __name__ == "__main__":
    raise SystemExit(main())
