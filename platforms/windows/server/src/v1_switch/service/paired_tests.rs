//! Exercise the live dispatcher with a synthetic signed release (no V1_ASSETS).
use super::*;
use lueying_protocol::{ContextPayload, WirePrivacyState::*};

fn access() -> Grant {
    Grant {
        select: true,
        context: true,
        personal: true,
        learn: true,
        ..Default::default()
    }
}

fn probe(epoch: u64, sequence: u64, privacy: WirePrivacyState) -> Request {
    Request::Context {
        session: 1,
        payload: ContextPayload {
            epoch,
            sequence,
            anchor_revision: sequence,
            privacy,
            ..Default::default()
        },
    }
}

fn snapshot(anchor: u64) -> Request {
    Request::V1 {
        session: 1,
        op: Op::Snapshot {
            document: 8,
            revision: 21,
            anchor,
            position: 11,
        },
    }
}

fn key(test: bool) -> Request {
    Request::V1 {
        session: 1,
        op: Op::Key {
            test,
            sequence: 1,
            vk: 65,
            scan: 0,
            modifiers: 0,
            repeat: 0,
            key: K::Letter('a'),
        },
    }
}

#[test]
fn late_probe_and_snapshot_preserve_the_draft_without_changing_its_grants() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    for primed in [false, true] {
        let mut h = Service::new(&g, 1, 2, 3);
        if primed {
            h.handle(&probe(1, 1, Normal), access());
        }
        let before = h.stamp();
        assert_eq!(before.grant.context, primed);
        for _ in 0..2 {
            let reply = h.handle(&key(true), access());
            assert!(!reply.passthrough && reply.preedit.is_empty());
        }
        // Snapshot(1) would reset the primed session even with no Context change.
        for req in [snapshot(1), probe(1, 2, Normal), snapshot(2)] {
            h.handle(&req, access());
            assert!(h.draft.is_some(), "primed={primed}, {req:?}");
            assert_eq!(h.stamp(), before);
            assert!(!h.ranges);
        }
        for _ in 0..2 {
            assert_eq!(h.handle(&key(false), access()).preedit, "a");
            assert!(h.draft.is_none());
        }
    }
}

#[test]
fn privacy_epoch_and_permission_changes_invalidate_the_draft() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let no_context = Grant {
        context: false,
        ..access()
    };
    let no_select = Grant {
        select: false,
        ..access()
    };
    let no_personal = Grant {
        personal: false,
        learn: false,
        ..access()
    };
    let no_learn = Grant {
        learn: false,
        ..access()
    };
    for (req, grant) in [
        (probe(1, 2, Private), access()),
        (probe(1, 2, Unknown), access()),
        (probe(2, 1, Normal), access()),
        (probe(1, 2, Normal), no_context),
        (probe(1, 1, Normal), no_select),
        (snapshot(1), no_context),
        (probe(1, 2, Normal), no_personal),
        (snapshot(1), no_learn),
        (
            Request::Focus {
                session: 1,
                focused: false,
            },
            access(),
        ),
    ] {
        let mut h = Service::new(&g, 1, 2, 3);
        h.handle(&probe(1, 1, Normal), access());
        h.handle(&snapshot(1), access());
        assert!(h.stamp().grant.learn);
        h.handle(&key(true), access());
        assert!(h.draft.is_some());
        h.handle(&req, grant);
        assert!(h.draft.is_none(), "{req:?}");
        assert!(h.handle(&key(false), access()).preedit.is_empty());
        assert_eq!(h.accepted, 0);
    }
}
