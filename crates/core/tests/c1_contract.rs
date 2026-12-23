//! C1: signed bytes through the public generation boundary.
mod c1;
use c1::*;
use lueying_core::v1::generation::{Generation, LoadedBrain, Manifest};
use serde_json::json;

fn load(f: &Fixture) -> Result<Generation<'_>, &'static str> {
    let (raw, sig, key) = sign(&f.manifest);
    Manifest::release(&raw, &sig, key)?.load(&f.base, &f.language)
}

#[test]
fn valid_profiles_load_the_declared_brain() {
    assert!(matches!(
        load(&fixture(stat())).unwrap().brain,
        LoadedBrain::Stat(_)
    ));
    assert!(matches!(
        load(&fixture(phrase())).unwrap().brain,
        LoadedBrain::Phrase(_)
    ));
    assert!(matches!(
        load(&fixture(neural())).unwrap().brain,
        LoadedBrain::Neural(_)
    ));
}

#[test]
fn signature_covers_exact_bytes_and_uses_trusted_key() {
    let (mut raw, mut sig, key) = sign(&fixture(stat()).manifest);
    assert!(Manifest::release(&raw, &sig, key).is_ok());
    let other = ed25519_dalek::SigningKey::from_bytes(&[42; 32])
        .verifying_key()
        .to_bytes();
    assert!(Manifest::release(&raw, &sig, other).is_err());
    assert!(Manifest::release(&raw, &sig[..63], key).is_err());
    raw.push(b' ');
    assert!(Manifest::release(&raw, &sig, key).is_err());
    raw.pop();
    sig[0] ^= 1;
    assert!(Manifest::release(&raw, &sig, key).is_err());
}

#[test]
fn experimental_requires_explicit_candidate_path() {
    let mut f = fixture(stat());
    let (raw, sig, key) = sign(&f.manifest);
    assert!(Manifest::candidate(&raw, &sig, key).is_err());
    f.manifest["experimental"] = json!(true);
    f.manifest["release_allowed"] = json!(false);
    let (raw, sig, key) = sign(&f.manifest);
    assert!(Manifest::release(&raw, &sig, key).is_err());
    let candidate = Manifest::candidate(&raw, &sig, key).unwrap();
    assert!(matches!(
        candidate.load(&f.base, &f.language).unwrap().brain,
        LoadedBrain::Stat(_)
    ));
}

#[test]
fn signed_policy_violations_are_rejected() {
    let f = fixture(stat());
    for (field, value) in [
        ("experimental", true),
        ("release_allowed", false),
        ("retraining_required", true),
        ("distribution", false),
        ("quarantine", true),
    ] {
        let mut m = f.manifest.clone();
        m[field] = json!(value);
        let (raw, sig, key) = sign(&m);
        assert!(Manifest::release(&raw, &sig, key).is_err(), "{field}");
    }
    let mut control = f.manifest.clone();
    control["licenses"]["second-test-input"] = json!({"distribution":true});
    let (raw, sig, key) = sign(&control);
    Manifest::release(&raw, &sig, key).unwrap();
    for license in [
        json!({}),
        json!({"distribution":false}),
        json!({"distribution":true,"quarantine":true}),
        json!({"distribution":true,"license":"unknown"}),
        json!({"distribution":true,"release_allowed":false}),
    ] {
        let mut m = control.clone();
        m["licenses"]["second-test-input"] = license;
        let (raw, sig, key) = sign(&m);
        assert!(
            Manifest::release(&raw, &sig, key).is_err(),
            "{}",
            m["licenses"]["second-test-input"]
        );
    }
}

#[test]
fn signed_release_rejects_incompatible_profiles_and_legacy_fields() {
    let f = fixture(neural());
    let m = &f.manifest;
    for (field, value) in [
        ("compatibility", json!("v2-unknown")),
        ("compatibility", json!("v1-qrich-bmp")),
        ("brain", json!("neural")),
        ("calibration", m["calibration_id"].clone()),
        ("table_sha", m["components"]["29"]["sha256"].clone()),
        ("model_sha", m["components"]["30"]["sha256"].clone()),
        ("probe_sha", m["components"]["28"]["sha256"].clone()),
    ] {
        let mut bad = m.clone();
        bad[field] = value;
        let (raw, sig, key) = sign(&bad);
        assert!(
            Manifest::release(&raw, &sig, key).is_err(),
            "{field}: {}",
            bad[field]
        );
    }
}

#[test]
fn signed_profile_metadata_must_match_embedded_components() {
    let stat = fixture(stat());
    let neural = fixture(neural());
    for (actual, other) in [(&stat, &neural), (&neural, &stat)] {
        for field in [
            "thresholds",
            "components",
            "probes",
            "neural_tokenizer",
            "feature_schema",
        ] {
            let mut bad = actual.manifest.clone();
            bad[field] = other.manifest[field].clone();
            let (raw, sig, key) = sign(&bad);
            let manifest = Manifest::release(&raw, &sig, key).unwrap();
            assert!(
                manifest.load(&actual.base, &actual.language).is_err(),
                "{} accepted mismatched {field}",
                actual.manifest["thresholds"]
            );
        }
    }
}

#[test]
fn signed_digests_bind_files_components_and_identity() {
    let mut f = fixture(phrase());
    let original = f.manifest.clone();
    for path in [
        "/files/base.lyb/sha256",
        "/files/language.lym/sha256",
        "/components/29/sha256",
        "/components/32/sha256",
        "/calibration_id",
        "/reading",
        "/token",
        "/syllables",
        "/feature_schema",
    ] {
        f.manifest = original.clone();
        *f.manifest.pointer_mut(path).unwrap() = json!("ab".repeat(32));
        assert!(load(&f).is_err(), "{path}");
    }
    for key in ["base.lyb", "language.lym"] {
        f.manifest = original.clone();
        f.manifest["files"].as_object_mut().unwrap().remove(key);
        assert!(load(&f).is_err(), "{key}");
    }
    f.manifest = original;
    f.manifest["components"]
        .as_object_mut()
        .unwrap()
        .remove("32");
    assert!(load(&f).is_err());
}

#[test]
fn missing_buffers_or_mixed_generations_fail() {
    let mut f = fixture(stat());
    let (raw, sig, key) = sign(&f.manifest);
    let m = Manifest::release(&raw, &sig, key).unwrap();
    assert!(m.load(&[], &f.language).is_err());
    assert!(m.load(&f.base, &[]).is_err());
    f.language[24] ^= 1;
    f.manifest["files"]["language.lym"] = describe(&f.language);
    assert!(load(&f).is_err());
}

#[test]
fn malformed_optional_directory_is_rejected_even_when_signed() {
    // The only extension follows the seven mandatory LYM sections.
    let d = 112 + 7 * 32;
    for (offset, value) in [(0, 33), (4, 1), (8, 1), (24, 0), (28, 1)] {
        let mut f = fixture(stat());
        assert_eq!(f.language[d], 29);
        f.language[d + offset] = value;
        f.manifest["files"]["language.lym"] = describe(&f.language);
        assert!(load(&f).is_err(), "directory field {offset}");
    }
}

#[test]
fn corrupted_pgr1_or_calibration_cannot_fall_back_to_stat() {
    for (section, offset) in [
        (32, 0),
        (32, 7),
        (32, 24),
        (32, 40),
        (32, 48),
        (29, 0),
        (29, 56),
        (29, 65), // High byte of the good floor: force it above 10,000 bp.
    ] {
        let mut parts = phrase();
        parts.get_mut(&section).unwrap()[offset] ^= 0x80;
        assert!(load(&fixture(parts)).is_err(), "{section}:{offset}");
    }
    assert!(load(&fixture(Parts::new())).is_err());
}

#[test]
fn neural_sections_are_mandatory_and_position_sensitive() {
    let parts = neural();
    for k in 28..=32 {
        let mut partial = parts.clone();
        partial.remove(&k);
        assert!(load(&fixture(partial)).is_err(), "missing {k}");
    }
    let mut swapped = parts;
    let table = swapped.remove(&29).unwrap();
    let model = swapped.insert(30, table).unwrap();
    swapped.insert(29, model);
    assert!(load(&fixture(swapped)).is_err());
}

#[test]
fn signed_neural_payloads_must_agree_with_probes_and_calibration() {
    let parts = neural();
    for (section, offset) in [(28, 12), (28, 16), (29, 0), (30, 96), (31, 0), (32, 0)] {
        let mut bad = parts.clone();
        bad.get_mut(&section).unwrap()[offset] ^= 1;
        assert!(load(&fixture(bad)).is_err(), "{section}:{offset}");
    }
    let mut empty = parts.clone();
    let table = empty.get_mut(&29).unwrap();
    table.truncate(60);
    table[56..].fill(0);
    assert!(load(&fixture(empty)).is_err());

    // Change an expected edge score while retaining a well-formed tensor.
    let mut bad = parts;
    let model = bad.get_mut(&30).unwrap();
    let entry = model[128..]
        .chunks_exact(72)
        .find(|d| d.starts_with(b"probe.edge_i32"))
        .unwrap();
    let start = u64::from_le_bytes(entry[56..64].try_into().unwrap()) as usize;
    model[start] = 1;
    assert!(load(&fixture(bad)).is_err());
}
