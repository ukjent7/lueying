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
