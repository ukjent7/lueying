use super::*;

fn hold() -> CaretHold {
    CaretHold {
        rect: (12, 100, 12, 120),
        at: 10.0,
        origin: (640, 100, 640, 120),
        origin_len: 4,
    }
}

#[test]
fn caret_hold_compares_replacements_with_accepted_origin() {
    let h = hold();
    assert_eq!(
        hold_decision(h, (20, 100, 20, 120), 4, 10.01),
        HoldDecision::Restart
    );
    assert_eq!(
        hold_decision(h, (640, 100, 640, 120), 4, 10.01),
        HoldDecision::Accept
    );
}

#[test]
fn caret_hold_same_row_left_move_releases_only_on_clock() {
    let h = hold();
    assert_eq!(
        hold_decision(h, (12, 100, 12, 120), 4, 10.039),
        HoldDecision::Hold
    );
    assert_eq!(
        hold_decision(h, (12, 100, 12, 120), 4, 10.04),
        HoldDecision::Release
    );
}

#[test]
fn caret_hold_right_return_and_deletion_cancel() {
    let h = hold();
    assert_eq!(
        hold_decision(h, (650, 100, 650, 120), 4, 10.01),
        HoldDecision::Accept
    );
    assert_eq!(
        hold_decision(h, (12, 100, 12, 120), 3, 10.01),
        HoldDecision::Accept
    );
}

#[test]
fn caret_hold_640_12_20_640_sequence_never_releases_20() {
    let mut h = hold();
    assert_eq!(
        hold_decision(h, (20, 100, 20, 120), 4, 10.01),
        HoldDecision::Restart
    );
    h.rect = (20, 100, 20, 120);
    h.at = 10.01;
    assert_eq!(
        hold_decision(h, (640, 100, 640, 120), 4, 10.02),
        HoldDecision::Accept
    );
    assert_ne!(
        hold_decision(h, (20, 100, 20, 120), 4, 10.02),
        HoldDecision::Release
    );
}

fn session(page: usize, highlight: usize, expanded: bool, scroll: usize) -> SessionView {
    SessionView {
        page,
        highlight,
        expanded,
        grid_scroll: scroll,
        ..SessionView::default()
    }
}

#[test]
fn selection_animates_only_real_spatial_moves() {
    let strip = session(0, 4, false, 0);
    let next_page = session(1, 1, false, 0);
    let next_item = session(0, 2, false, 0);
    assert!(!selection_animates(Some(&strip), &next_page, false));
    assert!(selection_animates(Some(&strip), &next_item, false));
}

#[test]
fn selection_stays_put_when_nothing_moved() {
    let before = session(0, 1, false, 0);
    let after = session(0, 1, false, 0);
    assert!(!selection_animates(Some(&before), &after, false));
}

#[test]
fn selection_springs_when_the_selected_word_changes() {
    let mut before = session(0, 1, false, 0);
    let mut after = session(0, 1, false, 0);
    before.candidates = vec!["掠影".into(), "我".into()];
    after.candidates = vec!["掠影".into(), "我们".into()];
    assert!(selection_animates(Some(&before), &after, false));
}

#[test]
fn selection_does_not_fly_when_a_strip_page_replaces_every_word() {
    let mut before = session(0, 0, false, 0);
    let mut after = session(1, 0, false, 0);
    before.candidates = vec!["我".into(), "你".into()];
    after.candidates = vec!["他".into(), "她".into()];
    assert!(!selection_animates(Some(&before), &after, false));
}

#[test]
fn selection_follows_form_and_grid_scroll_moves() {
    let strip = session(0, 4, false, 0);
    let grid = session(0, 4, true, 0);
    let scrolled = session(0, 4, true, 6);
    assert!(selection_animates(Some(&strip), &grid, true));
    assert!(selection_animates(Some(&grid), &scrolled, false));
}
