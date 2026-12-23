#[path = "../../../../../xtask/tests/support/release.rs"]
mod cases;
use super::{Grant, Releases, Service};
use lueying_protocol::{KeyMsg, Request};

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
fn invalid_release_never_installs_an_engine() {
    cases::invalid_cases(|case, root, key| {
        assert!(
            Releases::open_root_for_test(root, key, false).is_none(),
            "{case}"
        );
    });
}
