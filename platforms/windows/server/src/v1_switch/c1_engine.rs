#[path = "../../../../../xtask/tests/support/release.rs"]
mod cases;
use super::{Admission, Grant, Releases, Service};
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
        let (id, generation) =
            Releases::initial(root.path(), Admission::UnsignedCandidate, &mut None).unwrap();
        assert_eq!(
            Releases::initial(
                &root.path().join("7"),
                Admission::UnsignedCandidate,
                &mut None
            )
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
#[ignore = "set LUEYING_V1_ALLOW_CANDIDATE=1 and LUEYING_V1_RELEASE to an unsigned statistical generation"]
fn unsigned_stat_directory() {
    let dir = std::path::PathBuf::from(std::env::var_os("LUEYING_V1_RELEASE").unwrap());
    assert!(!dir.join("manifest.sig").exists());
    let releases = Releases::configured().unwrap();
    assert_eq!(releases.model(), "StatBrain");
}

#[test]
fn startup_requires_a_verified_generation() {
    let dir = tempfile::tempdir().unwrap();
    let err = Releases::initial(dir.path(), Admission::UnsignedCandidate, &mut None)
        .err()
        .unwrap();
    assert!(err.contains("manifest.json"), "{err}");
    std::fs::create_dir(dir.path().join("7")).unwrap();
    std::fs::write(dir.path().join("7/manifest.json"), b"{}").unwrap();
    let err = Releases::initial(dir.path(), Admission::UnsignedCandidate, &mut None)
        .err()
        .unwrap();
    assert!(err.contains('7'), "{err}");
}

#[test]
fn invalid_release_never_installs_an_engine() {
    cases::invalid_cases(|case, root, key| {
        let mut rejection = None;
        assert!(
            Releases::initial(
                root,
                key.map_or(Admission::UnsignedCandidate, Admission::Release),
                &mut rejection
            )
            .is_err(),
            "{case}"
        );
        assert!(rejection.is_some(), "missing diagnostic for {case}");
    });
}

#[test]
fn signed_candidate_cannot_replace_a_live_release() {
    let root = tempfile::tempdir().unwrap();
    let releases = Releases::synthetic(root.path());
    let (_, mut candidate) = cases::profiles().next().unwrap();
    candidate.manifest["experimental"] = true.into();
    candidate.manifest["release_allowed"] = false.into();
    let key = cases::write(root.path(), 8, candidate);
    assert_eq!(releases.model(), "StatBrain");
    drop(releases);
    let mut rejection = None;
    let (id, _) = Releases::initial(root.path(), Admission::Release(key), &mut rejection).unwrap();
    assert!(rejection.unwrap().contains("experimental=false"));
    assert_eq!(id, 7);
}

#[test]
fn update_waits_for_restart_and_corruption_rolls_back() {
    let root = tempfile::tempdir().unwrap();
    let mut profiles = cases::profiles();
    let (first, old) = profiles.next().unwrap();
    let (second, update) = profiles.next().unwrap();
    let key = cases::write(root.path(), 7, old);
    let start = |rejection: &mut Option<String>| {
        Releases::initial(root.path(), Admission::Release(key), rejection).unwrap()
    };
    let (id, generation) = start(&mut None);
    assert_eq!(id, 7);
    let live = std::sync::Arc::new(Releases::new(generation));
    let lease = std::sync::Arc::downgrade(live.current());
    let press = |s: &mut Service| {
        let reply = s.handle(
            &Request::Key {
                session: 1,
                key: KeyMsg::Letter('a'),
            },
            Grant {
                select: true,
                ..Default::default()
            },
        );
        assert!(reply.candidates.iter().any(|s| s == "啊"));
    };
    let mut active = Service::new(&live, 1, 2, 3);
    press(&mut active);
    cases::write(root.path(), 8, update);
    press(&mut Service::new(&live, 1, 4, 5));
    assert_eq!(live.model(), first);
    drop((active, live));
    assert!(lease.upgrade().is_none());

    std::fs::create_dir(root.path().join("9")).unwrap();
    let mut rejection = None;
    let (id, updated) = start(&mut rejection);
    assert!(rejection.unwrap().contains("generation 9"));
    assert_eq!((id, updated.model()), (8, second));
    drop(updated);

    std::fs::remove_dir(root.path().join("9")).unwrap();
    let language = root.path().join("8/language.lym");
    let mut bytes = std::fs::read(&language).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(language, bytes).unwrap();
    for _ in 0..2 {
        let mut rejection = None;
        let (id, recovered) = start(&mut rejection);
        assert!(rejection.unwrap().contains("generation 8"));
        assert_eq!((id, recovered.model()), (7, first));
    }
}
