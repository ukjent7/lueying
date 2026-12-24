//! C1: generation bytes through the public generation boundary.
mod c1;
use c1::*;
use lueying_core::v1::generation::{Admission, Generation, LoadedBrain, Manifest};
use serde_json::json;

fn load(f: &Fixture) -> Result<Generation<'_>, &'static str> {
    let (raw, sig, key) = sign(&f.manifest);
    Manifest::release(&raw, &sig, key)?.load(&f.base, &f.language)
}

#[test]
fn candidate_opt_in_never_overrides_a_key() {
    assert!(Admission::configured(None, false).is_err());
    assert!(matches!(
        Admission::configured(None, true),
        Ok(Admission::UnsignedCandidate)
    ));
    assert!(Admission::configured(Some(""), true).is_err());
    assert!(matches!(
        Admission::configured(Some(&"01".repeat(32)), true),
        Ok(Admission::Release(_))
    ));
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
    assert!(Manifest::release(&raw, &[], None).is_err());
    assert!(Manifest::release(&raw, &sig, None).is_err());
    assert!(Manifest::candidate(&raw, &sig, key).is_err());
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
fn unsigned_experimental_profiles_load_without_changing_brain() {
    for parts in [stat(), phrase(), neural()] {
        let mut f = fixture(parts);
        f.manifest["experimental"] = json!(true);
        f.manifest["release_allowed"] = json!(false);
        f.manifest["licenses"]["synthetic-test-only"] =
            json!({"distribution":false,"quarantine":true,"license":"unverified"});
        f.manifest["generation_id"] = json!(7);
        let raw = serde_json::to_vec(&f.manifest).unwrap();
        let m = Manifest::candidate(&raw, &[], None).unwrap();
        m.check_directory("7").unwrap();
        assert!(m.check_directory("8").is_err());
        let unsigned = m.load(&f.base, &f.language).unwrap();
        let (raw, sig, key) = sign(&f.manifest);
        assert!(Manifest::release(&raw, &sig, key).is_err());
        assert!(Manifest::candidate(&raw, &sig, None).is_err());
        assert!(Manifest::candidate(&raw, &[], key).is_err());
        let signed = Manifest::candidate(&raw, &sig, key)
            .unwrap()
            .load(&f.base, &f.language)
            .unwrap();
        assert_eq!(
            std::mem::discriminant(&unsigned.brain),
            std::mem::discriminant(&signed.brain)
        );
    }
}

#[test]
fn signed_release_rejects_incompatible_profiles_and_legacy_fields() {
    let f = fixture(neural());
    let m = &f.manifest;
    for (field, value) in [
        ("experimental", json!(true)),
        ("release_allowed", json!(false)),
        ("experimental", json!(null)),
        ("release_allowed", json!(null)),
        ("retraining_required", json!(true)),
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
        .as_chunks::<72>()
        .0
        .iter()
        .find(|d| d.starts_with(b"probe.edge_i32"))
        .unwrap();
    let start = u64::from_le_bytes(entry[56..64].try_into().unwrap()) as usize;
    model[start] = 1;
    assert!(load(&fixture(bad)).is_err());
}
