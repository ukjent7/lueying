#[path = "../../../../../xtask/tests/support/release.rs"]
mod cases;
use super::{Grant, Releases, Service};
use lueying_protocol::{KeyMsg, Request};

impl Releases {
    pub(in crate::v1_switch) fn synthetic(root: &std::path::Path) -> std::sync::Arc<Self> {
        let (_, fixture) = cases::profiles().next().unwrap();
        let key = cases::write(root, 7, fixture);
        Self::open_root_for_test(root, key, false).unwrap().1
    }
}

#[test]
fn signed_engines_serve_the_synthetic_reading() {
    for (model, f) in cases::profiles() {
        let root = tempfile::tempdir().unwrap();
        let key = cases::write(root.path(), 7, f);
        let (id, releases) = Releases::open_root_for_test(root.path(), key, false).unwrap();
        assert_eq!(id, 7);
        assert_eq!(releases.model(), model);
        let mut service = Service::new(&releases, 1, 2, 3);
        let reply = service.handle(
            &Request::Key {
                session: 1,
                key: KeyMsg::Letter('a'),
            },
            Grant {
                select: true,
                ..Default::default()
            },
        );
        assert_eq!(reply.preedit, "a", "{model}");
        assert!(
            reply.candidates.iter().any(|s| s == "啊"),
            "{model}: {:?}",
            reply.candidates
        );
    }
}

#[test]
fn unsigned_experimental_profiles_keep_their_engine() {
    for (model, f) in cases::profiles() {
        let root = tempfile::tempdir().unwrap();
        cases::write_unsigned(root.path(), f);
        let (id, generation) = Releases::initial(root.path(), None, &mut None).unwrap();
        assert_eq!(
            Releases::initial(&root.path().join("7"), None, &mut None)
                .unwrap()
                .1
                .model(),
            model
        );
        assert_eq!(id, 7);
        assert_eq!(generation.model(), model);
    }
}

#[test]
#[ignore = "set LUEYING_V1_RELEASE to an unsigned statistical generation"]
fn unsigned_stat_directory() {
    let dir = std::path::PathBuf::from(std::env::var_os("LUEYING_V1_RELEASE").unwrap());
    assert!(!dir.join("manifest.sig").exists());
    let releases = Releases::configured().unwrap();
    assert_eq!(releases.model(), "StatBrain");
}

#[test]
fn startup_requires_a_verified_generation() {
    let dir = tempfile::tempdir().unwrap();
    let err = Releases::initial(dir.path(), None, &mut None)
        .err()
        .unwrap();
    assert!(err.contains("manifest.json"), "{err}");
    std::fs::create_dir(dir.path().join("7")).unwrap();
    std::fs::write(dir.path().join("7/manifest.json"), b"{}").unwrap();
    let err = Releases::initial(dir.path(), None, &mut None)
        .err()
        .unwrap();
    assert!(err.contains('7'), "{err}");
}

#[test]
fn invalid_release_never_installs_an_engine() {
    cases::invalid_cases(|case, root, key| {
        let mut rejection = None;
        assert!(
            Releases::initial(root, key, &mut rejection).is_err(),
            "{case}"
        );
        assert!(rejection.is_some(), "missing diagnostic for {case}");
    });
}
