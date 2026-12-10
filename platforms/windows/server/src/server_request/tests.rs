use super::*;
use lueying_render::panel::{GRID_COLS, GRID_MAX};

#[test]
fn grid_scrolling_restores_the_selected_slot_after_an_incomplete_last_row() {
    let mut state = crate::imp::visual_state();
    let len = 2 * GRID_MAX + 1;
    let entries: String = (0..len)
        .map(|i| format!("{}\t1000\tni\n", char::from_u32(0x4e00 + i as u32).unwrap()))
        .collect();
    let (dict, bad) = Dictionary::from_text(&entries);
    assert_eq!(bad, 0);
    Arc::get_mut(&mut state).unwrap().dict = Arc::new(dict);
    let session = 1;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "grid-scroll-test".into(),
    });
    for c in ['n', 'i'] {
        send(Request::Key {
            session,
            key: KeyMsg::Letter(c),
        });
    }
    let snapshot = || state.active_published().unwrap().view.clone();
    assert_eq!(snapshot().candidates.len(), len);
    let last_offset =
        GridLayout::new(snapshot().candidates.iter().map(String::as_str)).page_offset(0, i32::MAX);
    send(Request::Expand { session });
    let slot = GRID_MAX - 1;
    send(Request::SelectIndex {
        session,
        index: slot,
    });

    for _ in 0..2 {
        send(Request::Page { session, delta: 1 });
        assert_eq!(snapshot().highlight - snapshot().grid_scroll, slot);
        send(Request::Page { session, delta: 1 });
        send(Request::Page { session, delta: 1 });
        assert_eq!(snapshot().grid_scroll, last_offset);
        assert_eq!(snapshot().highlight, len - 1);
        send(Request::Page { session, delta: -1 });
        assert_eq!(snapshot().highlight - snapshot().grid_scroll, slot);
        send(Request::Page { session, delta: -1 });
        assert_eq!(snapshot().highlight, slot);
    }

    send(Request::ScrollTo {
        session,
        offset: last_offset,
    });
    assert_eq!(snapshot().highlight, len - 1);
    send(Request::ScrollTo { session, offset: 0 });
    assert_eq!(snapshot().highlight, slot);

    send(Request::ScrollTo {
        session,
        offset: GRID_COLS,
    });
    let view = snapshot();
    assert_eq!(view.highlight - view.grid_scroll, slot);
    let reply = send(Request::Key {
        session,
        key: KeyMsg::Space,
    });
    assert_eq!(reply.commits, [view.candidates[view.highlight].clone()]);
}
