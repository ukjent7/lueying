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
            left: lueying_protocol::ContextText::Known(String::new()),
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

fn key_at(sequence: u64, test: bool, key: K) -> Request {
    Request::V1 {
        session: 1,
        op: Op::Key {
            test,
            sequence,
            vk: 0,
            scan: 0,
            modifiers: 0,
            repeat: 0,
            key,
        },
    }
}

/// One physical keypress through the paired test/accept path.
fn press(h: &mut Service, sequence: &mut u64, key: K) -> Reply {
    *sequence += 1;
    h.handle(&key_at(*sequence, true, key), access());
    h.handle(&key_at(*sequence, false, key), access())
}

fn type_raw(h: &mut Service, sequence: &mut u64, text: &str) {
    for c in text.chars() {
        press(
            h,
            sequence,
            if c.is_ascii_alphabetic() {
                K::Letter(c)
            } else {
                K::Punct(c)
            },
        );
    }
}

fn assert_raw(h: &Service, raw: &str, cursor: usize) {
    assert_eq!(&*h.stamp().raw, raw);
    assert_eq!(h.stamp().cursor, cursor);
}

#[test]
fn segment_backspace_deletes_the_last_syllable() {
    // win-e2e check_segment_edit first half: nihao + Ctrl+Backspace leaves
    // ni (Space then commits 你).
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    let mut sequence = 0;
    type_raw(&mut h, &mut sequence, "nihao");
    assert_raw(&h, "nihao", 5);
    press(&mut h, &mut sequence, K::SegmentBackspace);
    assert_raw(&h, "ni", 2);
}

#[test]
fn segment_left_then_backspace_deletes_the_first_syllable() {
    // win-e2e check_segment_edit second half: Ctrl+Left lands on ni|hao,
    // Ctrl+Backspace deletes only ni, leaving hao (Space commits 你好).
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    let mut sequence = 0;
    type_raw(&mut h, &mut sequence, "nihao");
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "nihao", 2);
    press(&mut h, &mut sequence, K::SegmentBackspace);
    assert_raw(&h, "hao", 0);
}

#[test]
fn segment_right_then_delete_deletes_the_following_syllable() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    let mut sequence = 0;
    type_raw(&mut h, &mut sequence, "nihao");
    press(&mut h, &mut sequence, K::SegmentLeft);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "nihao", 0);
    press(&mut h, &mut sequence, K::SegmentRight);
    assert_raw(&h, "nihao", 2);
    press(&mut h, &mut sequence, K::SegmentDelete);
    assert_raw(&h, "ni", 2);
}

#[test]
fn segment_keys_stop_at_the_ends_and_respect_explicit_separators() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    let mut sequence = 0;
    type_raw(&mut h, &mut sequence, "nihao");
    press(&mut h, &mut sequence, K::SegmentLeft);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "nihao", 0);
    let reply = press(&mut h, &mut sequence, K::SegmentBackspace);
    assert!(reply.passthrough);
    assert_raw(&h, "nihao", 0);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "nihao", 0);

    press(&mut h, &mut sequence, K::SegmentRight);
    press(&mut h, &mut sequence, K::SegmentRight);
    assert_raw(&h, "nihao", 5);
    press(&mut h, &mut sequence, K::SegmentDelete);
    assert_raw(&h, "nihao", 5);
    press(&mut h, &mut sequence, K::SegmentRight);
    assert_raw(&h, "nihao", 5);

    // A mid-syllable cursor jumps to the enclosing syllable's boundary.
    press(&mut h, &mut sequence, K::Left);
    assert_raw(&h, "nihao", 4);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "nihao", 2);
    press(&mut h, &mut sequence, K::Right);
    press(&mut h, &mut sequence, K::Right);
    assert_raw(&h, "nihao", 4);
    press(&mut h, &mut sequence, K::SegmentRight);
    assert_raw(&h, "nihao", 5);

    // An explicit apostrophe is its own segment between two syllables.
    let mut h = Service::new(&g, 1, 2, 3);
    let mut sequence = 0;
    type_raw(&mut h, &mut sequence, "xi'an");
    assert_raw(&h, "xi'an", 5);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "xi'an", 3);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "xi'an", 2);
    press(&mut h, &mut sequence, K::SegmentLeft);
    assert_raw(&h, "xi'an", 0);
    press(&mut h, &mut sequence, K::End);
    press(&mut h, &mut sequence, K::SegmentBackspace);
    assert_raw(&h, "xi'", 3);
    press(&mut h, &mut sequence, K::SegmentBackspace);
    assert_raw(&h, "xi", 2);
    press(&mut h, &mut sequence, K::SegmentBackspace);
    assert_raw(&h, "", 0);

    // Non-pinyin text cannot be typed through keys, so pin the shared
    // boundary helper directly: per-character segments, char boundaries only.
    use lueying_dict::syllables::{
        next_segment_boundary, previous_segment_boundary, segment_boundaries,
    };
    assert_eq!(segment_boundaries("xi'an"), [0, 2, 3, 5]);
    assert_eq!(segment_boundaries("ni好an"), [0, 2, 5, 7]);
    assert_eq!(previous_segment_boundary("ni好an", 5), 2);
    assert_eq!(next_segment_boundary("ni好an", 2), 5);
    assert_eq!(previous_segment_boundary("", 0), 0);
    assert_eq!(next_segment_boundary("nihao", 99), 5);
    assert_eq!(previous_segment_boundary("nihao", 99), 2);
    assert_eq!(previous_segment_boundary("好", 1), 0);
    assert_eq!(next_segment_boundary("好", 1), 3);
}

/// One physical keypress through test/accept with an explicit adapter grant,
/// returning both replies so preview-stage passthrough is asserted too.
fn press_with(h: &mut Service, sequence: &mut u64, key: K, grant: Grant) -> (Reply, Reply) {
    *sequence += 1;
    let preview = h.handle(&key_at(*sequence, true, key), grant);
    let reply = h.handle(&key_at(*sequence, false, key), grant);
    (preview, reply)
}

#[test]
fn english_fullwidth_idle_printables_flush_fullwidth() {
    // win-e2e check_fullwidth: 英文+全角时 'a' 必须上屏 ａ,不能直通半角 a。
    // server_request 对聚焦的英文+全角会话算出 select=true(fullwidth 放行)。
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    h.output_mode(true, true, false, "app");
    let mut sequence = 0;
    for (key, expected) in [
        (K::Letter('a'), "ａ"),
        (K::Letter('A'), "Ａ"),
        (K::Digit(1), "１"),
        (K::Space, "　"),
        (K::Punct('.'), "．"),
        (K::Punct(','), "，"),
    ] {
        let (preview, reply) = press_with(&mut h, &mut sequence, key, access());
        assert!(!preview.passthrough, "{key:?}");
        assert!(!reply.passthrough, "{key:?}");
        assert_eq!(reply.commits, [expected], "{key:?}");
        assert!(reply.preedit.is_empty(), "{key:?}");
        assert_raw(&h, "", 0);
    }
}

#[test]
fn english_halfwidth_idle_printables_passthrough() {
    // 英文+半角:聚焦会话的 select=false,全部可打印键直通宿主。
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    h.output_mode(false, true, false, "app");
    let no_select = Grant {
        select: false,
        ..access()
    };
    let mut sequence = 0;
    for key in [
        K::Letter('a'),
        K::Letter('A'),
        K::Digit(1),
        K::Space,
        K::Punct('.'),
    ] {
        let (preview, reply) = press_with(&mut h, &mut sequence, key, no_select);
        assert!(preview.passthrough, "{key:?}");
        assert!(reply.passthrough, "{key:?}");
        assert!(reply.commits.is_empty(), "{key:?}");
        assert_raw(&h, "", 0);
    }
}

#[test]
fn chinese_fullwidth_idle_digit_and_space_flush_but_letters_compose() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    h.output_mode(true, true, true, "app");
    let mut sequence = 0;
    for (key, expected) in [(K::Digit(1), "１"), (K::Space, "　")] {
        let (preview, reply) = press_with(&mut h, &mut sequence, key, access());
        assert!(!preview.passthrough, "{key:?}");
        assert!(!reply.passthrough, "{key:?}");
        assert_eq!(reply.commits, [expected], "{key:?}");
        assert_raw(&h, "", 0);
    }
    // 中文全角下字母仍是拼音组句入口,不能被全角化。
    let reply = press(&mut h, &mut sequence, K::Letter('a'));
    assert!(reply.commits.is_empty());
    assert_eq!(reply.preedit, "a");
    assert_raw(&h, "a", 1);
    press(&mut h, &mut sequence, K::Esc);
    assert_raw(&h, "", 0);
}

fn prefix(epoch: u64, sequence: u64, privacy: WirePrivacyState, text: Option<&str>) -> Request {
    let mut req = probe(epoch, sequence, privacy);
    let Request::Context { payload, .. } = &mut req else {
        unreachable!()
    };
    payload.left = lueying_protocol::ContextText::from_known(text);
    req
}

#[test]
fn session_only_prefix_reaches_first_and_following_keys_without_profile_or_learning() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let session_only = Grant {
        personal: false,
        learn: false,
        ..access()
    };
    for (privacy, grant) in [(Normal, session_only), (ContextOnly, access())] {
        let mut h = Service::new(&g, 1, 2, 3);
        h.handle(&prefix(1, 1, privacy, Some("今天")), grant);
        h.handle(&snapshot(1), grant);
        for (i, letter) in ['a', 'a'].into_iter().enumerate() {
            for test in [true, false] {
                h.handle(&key_at(i as u64 + 1, test, K::Letter(letter)), grant);
                assert_eq!(h.left, "今天");
                let s = h.stamp();
                assert_eq!(s.context, sha("今天".as_bytes()));
                assert!(s.grant.context && !s.grant.personal && !s.grant.learn);
            }
        }
        assert_raw(&h, "aa", 2);
        if privacy == ContextOnly {
            assert!(h.private() && !h.ranges);
            let mut n = 2;
            // The synthetic dictionary contains a → 啊.
            press(&mut h, &mut n, K::Backspace);
            let reply = press(&mut h, &mut n, K::Digit(1));
            assert_eq!(reply.commits, ["啊"]);
            assert!(h.pending.is_none());
            assert!(h.bridge.export_backup().auto_facts.is_empty());
        }
    }
}

#[test]
fn unreadable_context_revokes_previous_grants_but_known_empty_is_authorized() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    for (privacy, text, grant) in [
        (Normal, None, access()),
        (Private, Some("禁止"), access()),
        (Unknown, Some("未知"), access()),
        (
            Normal,
            Some("无权"),
            Grant {
                context: false,
                ..access()
            },
        ),
        (
            Normal,
            Some("失焦"),
            Grant {
                select: false,
                ..access()
            },
        ),
    ] {
        let mut h = Service::new(&g, 1, 2, 3);
        h.handle(&prefix(1, 1, Normal, Some("")), access());
        assert!(h.stamp().grant.context);
        h.handle(&prefix(1, 2, Normal, Some("旧")), access());
        h.handle(&snapshot(2), access());
        assert!(h.stamp().grant.learn);
        h.handle(&prefix(1, 3, privacy, text), grant);
        h.handle(&snapshot(3), access());
        assert!(h.left.is_empty() && h.private() && !h.ranges);
        let s = h.stamp();
        assert_eq!(s.context, [0; 32]);
        assert!(!s.grant.context && !s.grant.learn && !s.grant.personal);
        if privacy == Private {
            assert!(h.handle(&key(true), access()).passthrough);
        }
    }
}

#[test]
fn focus_boundary_rejects_late_same_document_prefix_even_at_a_higher_sequence() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    h.handle(&prefix(1, 1, Normal, Some("旧窗口")), access());
    h.handle(&snapshot(1), access());
    h.handle(&key(true), access());
    for focused in [false, true] {
        h.handle(
            &Request::Focus {
                session: 1,
                focused,
            },
            access(),
        );
    }
    h.handle(&prefix(1, 50, Normal, Some("迟到")), access());
    h.handle(&snapshot(50), access());
    assert!(h.left.is_empty() && h.draft.is_none() && !h.ranges);
    assert!(!h.stamp().grant.context && !h.stamp().grant.learn);
    h.handle(&prefix(3, 1, Normal, Some("新窗口")), access());
    assert_eq!(h.left, "新窗口");
}

#[test]
fn read_only_prefix_is_bounded_and_a_disabled_writer_does_not_disable_normal_context() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    let left = "旧文0123456789abcdef";
    h.handle(&prefix(1, 1, ContextOnly, Some(left)), access());
    assert_eq!(h.left, "0123456789abcdef");
    h.handle(
        &prefix(1, 2, ContextOnly, Some("旧😀123456789012345")),
        access(),
    );
    assert_eq!(h.left, "123456789012345");
    assert!(h.private());
    let no_learning = Grant {
        learn: false,
        ..access()
    };
    h.handle(&prefix(1, 3, Normal, Some(left)), no_learning);
    h.handle(&snapshot(3), no_learning);
    assert_eq!(h.left, left);
    assert!(h.stamp().grant.context && !h.stamp().grant.learn);
    h.handle(&key(true), no_learning);
    h.handle(&prefix(1, 4, Normal, None), no_learning);
    assert!(h.draft.is_none() && h.left.is_empty() && !h.stamp().grant.context);
}

#[test]
fn unknown_fences_old_observations_and_commits_chinese_without_privileges() {
    let root = tempfile::tempdir().unwrap();
    let g = Releases::synthetic(root.path());
    let mut h = Service::new(&g, 1, 2, 3);
    let full = Grant {
        extensions: true,
        ..access()
    };
    h.handle(&prefix(1, 1, Normal, Some("旧窗口")), full);
    h.handle(&snapshot(1), full);
    h.handle(&key(true), full);
    assert!(h.draft.is_some() && h.stamp().grant.learn && h.ranges);
    h.handle(&prefix(2, 1, Unknown, None), full);
    assert!(h.draft.is_none() && h.pending.is_none() && h.last.is_none());
    assert!(h.deferred.is_empty());
    h.handle(&prefix(1, 99, Normal, Some("迟到")), full);
    h.handle(&snapshot(1), full);

    let isolated = |h: &Service| {
        let s = h.stamp();
        assert!(h.private() && h.left.is_empty() && !h.ranges);
        assert_eq!(s.context, [0; 32]);
        assert_eq!((s.document.0, s.anchor.0, s.revision.0), (0, 0, 0));
        let g = s.grant;
        assert!(g.select && !g.context && !g.personal && !g.learn && !g.extensions);
    };
    isolated(&h);
    let mut n = 1;
    let page = press(&mut h, &mut n, K::Letter('a'));
    assert!(!page.passthrough && !page.candidates.is_empty());
    assert_raw(&h, "a", 1);
    isolated(&h);
    let reply = press(&mut h, &mut n, K::Digit(1));
    assert_eq!(reply.commits, ["啊"]);
    isolated(&h);
    assert!(h.pending.is_none() && h.bridge.export_backup().auto_facts.is_empty());

    h.handle(&prefix(3, 1, Private, None), full);
    for test in [true, false] {
        let reply = h.handle(&key_at(4, test, K::Letter('a')), full);
        assert!(reply.passthrough && reply.commits.is_empty() && reply.preedit.is_empty());
        assert!(h.draft.is_none() && h.pending.is_none());
        isolated(&h);
    }
}
