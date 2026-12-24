#[path = "../tests/support/release.rs"]
mod cases;
use super::copy_v1_release;
use lueying_core::v1::generation::Admission;
use std::fs;

#[test]
fn packages_exact_signed_bytes_and_records_lengths() {
    for (model, f) in cases::profiles() {
        let root = tempfile::tempdir().unwrap();
        let key = cases::write(root.path(), 10, f);
        let payload = root.path().join("payload");
        let mut files = Vec::new();
        copy_v1_release(root.path(), &payload, Admission::Release(key), &mut files).unwrap();
        assert_eq!(files.len(), 4, "{model}");
        for name in ["manifest.json", "manifest.sig", "base.lyb", "language.lym"] {
            let path = format!("v1/10/{name}");
            let expected = fs::read(root.path().join("10").join(name)).unwrap();
            let actual = fs::read(payload.join(&path)).unwrap();
            assert!(actual == expected, "{model}: {path}");
            assert!(
                files.contains(&(path, expected.len() as u64)),
                "{model}: {name}"
            );
        }
    }
}

#[test]
fn packages_unsigned_experimental_profiles() {
    for (model, f) in cases::profiles() {
        let root = tempfile::tempdir().unwrap();
        cases::write_unsigned(root.path(), f);
        let payload = root.path().join("payload");
        let mut files = Vec::new();
        copy_v1_release(
            root.path(),
            &payload,
            Admission::UnsignedCandidate,
            &mut files,
        )
        .unwrap();
        assert_eq!(files.len(), 3, "{model}");
        assert!(!payload.join("v1/7/manifest.sig").exists());
        for name in ["manifest.json", "base.lyb", "language.lym"] {
            assert!(
                fs::read(root.path().join("7").join(name)).unwrap()
                    == fs::read(payload.join("v1/7").join(name)).unwrap()
            );
        }
    }
}

#[test]
fn rejects_invalid_release_before_publishing_any_file() {
    cases::invalid_cases(|case, root, key| {
        let payload = root.join("payload");
        let mut files = Vec::new();
        let mode = key.map_or(Admission::UnsignedCandidate, Admission::Release);
        assert!(
            copy_v1_release(root, &payload, mode, &mut files).is_err(),
            "{case}"
        );
        assert!(files.is_empty() && !payload.exists(), "{case}");
    });
}

#[test]
fn verifies_installed_payload_and_rejects_missing_or_tampered_assets() {
    let dir = tempfile::tempdir().unwrap();
    let verify = || {
        super::verify_assets(super::VerifyAssetsArgs {
            v1: super::V1Options {
                candidate: true,
                ..Default::default()
            },
            dir: dir.path().to_owned(),
        })
    };
    assert!(verify().is_err());
    let root = dir.path().join("v1");
    fs::create_dir(&root).unwrap();
    assert!(verify().is_err());
    let (_, f) = cases::profiles().next().unwrap();
    cases::write_unsigned(&root, f);
    verify().unwrap();
    fs::write(root.join("7/language.lym"), b"corrupt").unwrap();
    assert!(verify().is_err());
}

#[test]
fn release_is_default_and_key_requests_cannot_be_downgraded() {
    let mut options = super::V1Options::default();
    assert!(options.admission().is_err());
    options.candidate = true;
    options.cli_key = Some("01".repeat(32));
    assert!(matches!(options.admission(), Ok(Admission::Release(_))));
    options.env_key = Some("02".repeat(32).into());
    assert!(options.admission().is_err());
    options.cli_key = None;
    assert!(matches!(options.admission(), Ok(Admission::Release(_))));
    options.env_key = Some("".into());
    assert!(options.admission().is_err());
}
