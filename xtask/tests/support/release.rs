//! Shared on-disk cases for packaging and server tests.
#[path = "../../../crates/core/tests/c1/mod.rs"]
mod c1;
use c1::*;
use serde_json::json;
use std::{fs, path::Path};

pub fn profiles() -> impl Iterator<Item = (&'static str, Fixture)> {
    [
        ("StatBrain", stat as fn() -> Parts),
        ("SharedNeuralBrain", neural),
        ("PhraseBrain", phrase),
    ]
    .into_iter()
    .map(|(name, make)| (name, fixture(make())))
}

pub fn write(root: &Path, id: u64, mut f: Fixture) -> [u8; 32] {
    let dir = root.join(id.to_string());
    fs::create_dir_all(&dir).unwrap();
    if f.manifest.get("generation_id").is_none() {
        f.manifest["generation_id"] = json!(id);
    }
    let (raw, sig, key) = sign(&f.manifest);
    fs::write(dir.join("manifest.json"), raw).unwrap();
    fs::write(dir.join("manifest.sig"), sig).unwrap();
    fs::write(dir.join("base.lyb"), f.base).unwrap();
    fs::write(dir.join("language.lym"), f.language).unwrap();
    key
}

pub fn write_unsigned(root: &Path, mut f: Fixture) {
    f.manifest["experimental"] = json!(true);
    f.manifest["release_allowed"] = json!(false);
    f.manifest["licenses"]["synthetic-test-only"]["distribution"] = json!(false);
    write(root, 7, f);
    fs::remove_file(root.join("7/manifest.sig")).unwrap();
}

// Start each case in a fresh directory. Re-sign metadata and recompute the
// component and file hashes for structural faults so validation reaches them.
pub fn invalid_cases(mut check: impl FnMut(&str, &Path, Option<[u8; 32]>)) {
    let mut run = |case: &str, f: Fixture| {
        let root = tempfile::tempdir().unwrap();
        let key = write(root.path(), 7, f);
        check(case, root.path(), Some(key));
        check(case, root.path(), None);
    };
    let mut candidate = fixture(stat());
    candidate.manifest["experimental"] = json!(true);
    candidate.manifest["release_allowed"] = json!(false);
    run("correctly signed experimental candidate", candidate);

    for (path, value) in [
        ("/compatibility", json!("v1-qrich-bmp")),
        ("/thresholds", json!("neural-lyc1")),
        ("/components/29/sha256", json!("00".repeat(32))),
        ("/files/base.lyb/length", json!(1)),
        ("/components/29/length", json!(1)),
    ] {
        let mut f = fixture(stat());
        *f.manifest.pointer_mut(path).unwrap() = value;
        run(path, f);
    }
    let mut f = fixture(stat());
    f.manifest["generation_id"] = json!(8);
    run("directory mismatch", f);
    let mut f = fixture(stat());
    f.manifest["calibration"] = f.manifest["calibration_id"].clone();
    run("legacy calibration", f);
    let mut f = fixture(stat());
    *f.language.last_mut().unwrap() ^= 1;
    run("file digest", f);
    for (section, reason) in [
        (29, "bad LYC1"),
        (30, "bad LYN1"),
        (32, "invalid probe JSON"),
    ] {
        let mut parts = neural();
        parts.get_mut(&section).unwrap()[0] = 0;
        run(reason, fixture(parts));
    }
    let mut p = phrase();
    p.get_mut(&32).unwrap()[7] = 1;
    run("reserved PGR1 byte", fixture(p));
    let mut n = neural();
    n.get_mut(&28).unwrap()[12] ^= 1;
    run("wrong neural probe", fixture(n));
    let mut n = neural();
    let table = n.remove(&29).unwrap();
    let model = n.insert(30, table).unwrap();
    n.insert(29, model);
    run("swapped LYC1 and LYN1", fixture(n));

    let root = tempfile::tempdir().unwrap();
    write_unsigned(root.path(), fixture(stat()));
    for sig in [&[][..], &[0; 63], &[0; 64], &[0; 65]] {
        fs::write(root.path().join("7/manifest.sig"), sig).unwrap();
        check("unexpected signature without key", root.path(), None);
    }

    let root = tempfile::tempdir().unwrap();
    let key = write(root.path(), 7, fixture(stat()));
    fs::write(root.path().join("7/manifest.sig"), [0; 64]).unwrap();
    check("signature", root.path(), Some(key));
    for file in ["manifest.json", "manifest.sig", "base.lyb", "language.lym"] {
        let root = tempfile::tempdir().unwrap();
        let key = write(root.path(), 7, fixture(stat()));
        fs::remove_file(root.path().join("7").join(file)).unwrap();
        check(file, root.path(), Some(key));
        if file != "manifest.sig" {
            check(file, root.path(), None);
        }
    }
}
