use super::*;
use crate::memory_store::MemoryStore;
use lueying_protocol::ContextPayload;

#[test]
#[ignore = "V1_READINGS_FIXTURE=signed generation with test.pub"]
fn nihao_applied_and_delete() {
    assert!(std::env::var_os("LUEYING_V1_IMPORT").is_none());
    let path = std::path::PathBuf::from(std::env::var_os("V1_READINGS_FIXTURE").unwrap());
    let mut releases = Releases::test_fixture(&path).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("db");
    #[cfg(windows)]
    let store = MemoryStore::new(db);
    #[cfg(not(windows))]
    let store =
        MemoryStore::with_protector(db, Box::new(crate::memory_store::test_support::envelope(9)));
    std::sync::Arc::get_mut(&mut releases).unwrap().personal =
        personal::Personal::open(store).unwrap();
    let mut h = Service::new(&releases, 1, 2, 3);
    h.output_mode(false, true, true, "c3");
    let access = Grant {
        select: true,
        context: true,
        personal: true,
        learn: true,
        ..Default::default()
    };
    let op = |op| Request::V1 { session: 1, op };
    let press = |h: &mut Service, key| h.handle(&Request::Key { session: 1, key }, access);

    // Keep the same session and app but reset left context for each comparison.
    let query = |h: &mut Service, epoch, raw: &str| {
        h.handle(
            &Request::Context {
                session: 1,
                payload: ContextPayload {
                    epoch,
                    sequence: 1,
                    privacy: WirePrivacyState::Normal,
                    left: lueying_protocol::ContextText::Known(String::new()),
                    anchor_revision: 1,
                    ..Default::default()
                },
            },
            access,
        );
        h.handle(
            &op(Op::Snapshot {
                document: epoch,
                revision: 2,
                anchor: 1,
                position: 10,
            }),
            access,
        );
        assert!(h.stamp().grant.personal && h.stamp().grant.learn);
        for c in raw.chars() {
            press(h, if c == '\'' { K::Punct(c) } else { K::Letter(c) });
        }
        assert_eq!(h.stamp().raw.as_ref(), raw);
        let (index, action) = h
            .session()
            .visible_actions()
            .iter()
            .enumerate()
            .find(|(_, a)| {
                a.display.as_ref() == "你好" && a.cut().is_some_and(|cut| cut.byte() == raw.len())
            })
            .unwrap_or_else(|| panic!("{raw}: {:?}", h.view().candidates));
        (index as u8 + 1, action.score)
    };

    let separated = query(&mut h, 1, "ni'hao").1;
    assert!(press(&mut h, K::Esc).preedit.is_empty());
    let (digit, joined) = query(&mut h, 2, "nihao");
    let write = press(&mut h, K::Digit(digit));
    assert_eq!(write.commits, ["你好"]);
    assert_eq!(write.commit_parts.len(), 1);
    assert!(
        h.pending
            .as_ref()
            .is_some_and(|(_, ctx)| ctx.explicit_selection)
    );
    assert!(h.bridge.export_backup().auto_facts.is_empty());
    assert!(releases.personal.snapshot().1.is_none());
    let id = write.commit_parts[0].commit_id;
    h.handle(
        &op(Op::Applied {
            meta: write.commit_batch.unwrap(),
            parts: vec![RangePart {
                id,
                ordinal: 0,
                utf16_len: 2,
                status: WireWriteProof::Applied,
                document: 2,
                revision: 3,
                anchor: 1,
                start: 10,
                end: 12,
            }],
        }),
        access,
    );
    assert!(h.pending.is_none());
    assert_eq!(h.stamp().revision, Revision(3));
    assert_eq!(h.stamp().utf16_pos, 12);
    releases.personal.barrier();
    let saved = releases
        .personal
        .snapshot()
        .1
        .expect("Applied must publish a profile");
    assert!(releases.profile_status().1.is_process_crash_safe());
    let fact = saved
        .auto_facts
        .iter()
        .find(|f| f.kind == profile::AutoFactKind::Word && f.canonical_text == "你好")
        .unwrap_or_else(|| panic!("missing word: {:?}", saved.auto_facts));
    assert_eq!(fact.canonical_key, "ni'hao");
    assert!(
        fact.recent_evidence
            .iter()
            .any(|e| e.commit == CommitId(id.counter) && e.delta > 0.0)
    );

    // The dictionary already offers 你好. Compare visible action scores per spelling.
    let scores = |h: &mut Service, epoch| {
        let a = query(h, epoch, "nihao").1;
        assert!(press(h, K::Esc).preedit.is_empty());
        let b = query(h, epoch + 1, "ni'hao").1;
        assert!(press(h, K::Esc).preedit.is_empty());
        (a, b)
    };
    let learned = scores(&mut h, 3);
    assert!(h.delete_auto());
    assert!(
        releases
            .personal
            .snapshot()
            .1
            .unwrap()
            .auto_facts
            .is_empty()
    );
    assert_eq!(scores(&mut h, 5), (joined, separated));
    assert!(
        learned.0 > joined && learned.1 > separated,
        "expected boosts for (nihao, ni'hao): base=({joined}, {separated}), learned={learned:?}"
    );
}
