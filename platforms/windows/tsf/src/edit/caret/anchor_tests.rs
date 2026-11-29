use super::anchor::*;

fn viewport() -> Bounds {
    (100, 100, 900, 700)
}

fn cell(x: i32, y: i32) -> Bounds {
    (x, y, x + 8, y + 18)
}

fn edit(anchor: &mut Anchor, rect: Bounds) -> Option<Bounds> {
    anchor.observe(
        Cause::Edit,
        Sample::new(rect, Source::TerminalCell, Some(viewport())),
    )
}

fn layout(anchor: &mut Anchor, rect: Bounds) -> Option<Bounds> {
    anchor.observe(
        Cause::Layout,
        Sample::new(rect, Source::TerminalCell, Some(viewport())),
    )
}

#[test]
fn anchor_terminal_layout_and_far_output_do_not_move() {
    let mut anchor = Anchor::default();
    assert_eq!(layout(&mut anchor, cell(112, 240)), None);
    assert_eq!(
        edit(&mut anchor, (660, 680, 668, 698)),
        Some((660, 680, 668, 698))
    );
    assert_eq!(layout(&mut anchor, cell(112, 240)), None);
    assert_eq!(layout(&mut anchor, cell(112, 360)), None);
    assert_eq!(layout(&mut anchor, cell(120, 680)), None);
    assert_eq!(anchor.accepted(), Some((660, 680, 668, 698)));
}

#[test]
fn anchor_distinct_far_edits_do_not_drift() {
    let mut anchor = Anchor::default();
    assert_eq!(edit(&mut anchor, cell(660, 680)), Some(cell(660, 680)));
    assert_eq!(edit(&mut anchor, cell(120, 220)), None);
    assert_eq!(edit(&mut anchor, cell(140, 420)), None);
    assert_eq!(anchor.accepted(), Some(cell(660, 680)));
}

#[test]
fn anchor_corroborated_far_cell_reanchors() {
    let mut anchor = Anchor::default();
    assert_eq!(edit(&mut anchor, cell(660, 680)), Some(cell(660, 680)));
    assert_eq!(edit(&mut anchor, cell(120, 240)), None);
    assert_eq!(edit(&mut anchor, cell(124, 240)), Some(cell(124, 240)));
}

#[test]
fn anchor_nearby_typing_and_wrap_follow() {
    let mut anchor = Anchor::default();
    assert_eq!(
        edit(&mut anchor, (660, 680, 668, 698)),
        Some((660, 680, 668, 698))
    );
    assert_eq!(
        edit(&mut anchor, (668, 680, 676, 698)),
        Some((668, 680, 676, 698))
    );
    // 接近右缘 -> 下一行左缘,按真实折行接受。
    let mut wrapped = Anchor::default();
    assert_eq!(
        edit(&mut wrapped, (884, 500, 892, 518)),
        Some((884, 500, 892, 518))
    );
    assert_eq!(
        edit(&mut wrapped, (104, 518, 112, 536)),
        Some((104, 518, 112, 536))
    );
}

#[test]
fn anchor_viewport_translation_resize_and_reacquire() {
    let mut anchor = Anchor::default();
    assert_eq!(edit(&mut anchor, cell(660, 680)), Some(cell(660, 680)));
    let moved_viewport = (-200, 180, 600, 780);
    let out = anchor.observe(
        Cause::Layout,
        Sample::new(cell(112, 240), Source::TerminalCell, Some(moved_viewport)),
    );
    assert_eq!(out, Some((360, 760, 368, 778)));

    let resized = (-200, 180, 500, 780);
    assert_eq!(
        anchor.observe(
            Cause::Layout,
            Sample::new(cell(112, 240), Source::TerminalCell, Some(resized)),
        ),
        None
    );
    assert_eq!(anchor.accepted(), None);
    assert_eq!(
        anchor.observe(
            Cause::Layout,
            Sample::new(cell(120, 600), Source::TerminalCell, Some(resized)),
        ),
        None
    );
    assert_eq!(
        anchor.observe(
            Cause::Edit,
            Sample::new(cell(120, 600), Source::TerminalCell, Some(resized)),
        ),
        Some(cell(120, 600))
    );
}

#[test]
fn anchor_weak_sources_never_displace_precise() {
    let mut anchor = Anchor::default();
    let view = Sample::new((100, 700, 100, 700), Source::View, Some(viewport()));
    assert_eq!(
        anchor.observe(Cause::Layout, view),
        Some((100, 700, 100, 700))
    );
    let line = Sample::new((420, 680, 420, 698), Source::Line, Some(viewport()));
    assert_eq!(
        anchor.observe(Cause::Layout, line),
        Some((420, 680, 420, 698))
    );
    let caret = Sample::new((640, 680, 640, 698), Source::Caret, Some(viewport()));
    assert_eq!(
        anchor.observe(Cause::Layout, caret),
        Some((640, 680, 640, 698))
    );
    assert_eq!(anchor.observe(Cause::Layout, view), None);
    assert_eq!(anchor.observe(Cause::Layout, line), None);
    assert_eq!(anchor.accepted(), Some((640, 680, 640, 698)));
}

#[test]
fn anchor_weak_view_follows_viewport_relocation_until_precision_arrives() {
    let mut anchor = Anchor::default();
    let first_view = Some(viewport());
    let first = Sample::new((100, 700, 100, 700), Source::View, first_view);
    assert_eq!(anchor.observe(Cause::Layout, first), Some(first.rect));
    let moved_viewport = (-200, 180, 600, 780);
    let moved = Sample::new((-200, 780, -200, 780), Source::View, Some(moved_viewport));
    assert_eq!(anchor.observe(Cause::Layout, moved), Some(moved.rect));
    let precise = Sample::new((150, 700, 150, 718), Source::Caret, Some(moved_viewport));
    assert_eq!(anchor.observe(Cause::Layout, precise), Some(precise.rect));
    let stale_view = Sample::new((-200, 780, -200, 780), Source::View, Some(moved_viewport));
    assert_eq!(anchor.observe(Cause::Layout, stale_view), None);
}

#[test]
fn anchor_zero_width_true_caret_moves_immediately() {
    let mut anchor = Anchor::default();
    let first = Sample::new((640, 680, 640, 698), Source::Caret, Some(viewport()));
    let second = Sample::new((120, 680, 120, 698), Source::Caret, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Edit, first), Some(first.rect));
    assert_eq!(anchor.observe(Cause::Layout, second), Some(second.rect));
}

#[test]
fn anchor_range_blind_conversion_keeps_first_edit_origin() {
    let mut anchor = Anchor::default();
    let precise = Sample::new((660, 680, 660, 698), Source::Caret, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Edit, precise), Some(precise.rect));
    assert_eq!(edit(&mut anchor, cell(112, 240)), None);
    assert_eq!(layout(&mut anchor, cell(120, 300)), None);
    assert_eq!(anchor.accepted(), Some(precise.rect));
}

#[test]
fn anchor_new_composition_or_focus_reset_acquires_fresh() {
    let mut anchor = Anchor::default();
    assert_eq!(edit(&mut anchor, cell(660, 680)), Some(cell(660, 680)));
    anchor.reset();
    assert_eq!(layout(&mut anchor, cell(120, 240)), None);
    assert_eq!(edit(&mut anchor, cell(120, 300)), Some(cell(120, 300)));
}

#[test]
fn anchor_late_explicit_imm_can_upgrade_view_but_stays_guarded() {
    let mut anchor = Anchor::default();
    let view = Sample::new((100, 700, 100, 700), Source::View, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Layout, view), Some(view.rect));
    let mut imm = Sample::new((660, 680, 661, 698), Source::TerminalCell, Some(viewport()));
    imm.layout_seed = true;
    assert_eq!(anchor.observe(Cause::Layout, imm), Some(imm.rect));
    let far = Sample::new((112, 240, 113, 258), Source::TerminalCell, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Layout, far), None);
    assert_eq!(anchor.observe(Cause::Edit, far), None);
    assert_eq!(anchor.accepted(), Some(imm.rect));
}

#[test]
fn anchor_unflagged_imm_reanchor_scenario() {
    let mut anchor = Anchor::default();
    // 冷启动只能由弱视口兜底;没有 credible TSF 几何时显式 IMM 可在布局中升级它。
    let weak = Sample::new((100, 700, 100, 700), Source::View, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Layout, weak), Some(weak.rect));
    let mut imm = Sample::new((660, 680, 661, 698), Source::TerminalCell, Some(viewport()));
    imm.layout_seed = true;
    assert_eq!(anchor.observe(Cause::Layout, imm), Some(imm.rect));
    // 终端输出重绘到上方/左方:布局与下一次远跳编辑都不拖动输入行锚点。
    let redraw = Sample::new((112, 240, 113, 258), Source::TerminalCell, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Layout, redraw), None);
    assert_eq!(anchor.observe(Cause::Edit, redraw), None);
    assert_eq!(anchor.accepted(), Some(imm.rect));
    // 同一行的小步移动仍是真实打字。
    let typed = Sample::new((668, 680, 669, 698), Source::TerminalCell, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Edit, typed), Some(typed.rect));
}

#[test]
fn classifier_positive_range_aware_and_unflagged_single_char_ambiguous() {
    let start = (200, 200, 200, 218);
    let caret = (208, 200, 208, 218);
    let whole = (200, 200, 208, 218);
    assert_eq!(
        classify_end(
            Some((caret, false)),
            Some((start, false)),
            Some((whole, false)),
            Some(viewport()),
            1,
            false,
            false,
            true,
        ),
        End::Precise(caret)
    );
    // 三个同尺寸 cell 在串行查询间挪动,不是 range-aware 证据。
    assert_eq!(
        classify_end(
            Some((cell(160, 680), false)),
            Some((cell(168, 680), false)),
            Some((cell(176, 680), false)),
            Some(viewport()),
            2,
            false,
            false,
            true,
        ),
        End::Missing
    );
    let same = cell(160, 680);
    assert_eq!(
        classify_end(
            Some((same, false)),
            Some((same, false)),
            Some((same, false)),
            Some(viewport()),
            1,
            false,
            false,
            true,
        ),
        End::Ambiguous(same)
    );
}

#[test]
fn anchor_endpoint_only_editor_can_scroll_without_a_full_range() {
    let mut anchor = Anchor::default();
    for (x, y) in [(600, 650), (200, 340)] {
        let rect = (x, y, x, y + 18);
        let end = classify_end(
            Some((rect, false)),
            None,
            None,
            Some(viewport()),
            2,
            false,
            false,
            true,
        );
        let sample = select_sample(end, None, None, None, Some(viewport()), false).unwrap();
        assert_eq!(anchor.observe(Cause::Layout, sample), Some(rect));
        let imm = cell(120, 250);
        let explicit = select_sample(end, Some(imm), None, None, Some(viewport()), false).unwrap();
        assert_eq!(
            (explicit.source, explicit.rect),
            (Source::TerminalCell, imm)
        );
    }
}

#[test]
fn classifier_guarded_inconsistent_stays_guarded_and_invalid_is_missing() {
    let caret = cell(160, 680);
    let other = cell(180, 240);
    assert_eq!(
        classify_end(
            Some((caret, false)),
            Some((other, false)),
            Some((other, false)),
            Some(viewport()),
            2,
            false,
            true,
            true,
        ),
        End::Ambiguous(caret)
    );
    assert_eq!(
        classify_end(
            Some((caret, false)),
            None,
            None,
            Some(viewport()),
            2,
            false,
            true,
            true,
        ),
        End::Ambiguous(caret)
    );
    assert_eq!(
        classify_end(
            Some((caret, false)),
            Some((other, true)),
            Some((other, false)),
            Some(viewport()),
            2,
            false,
            true,
            true,
        ),
        End::Ambiguous(caret)
    );
    let outside = cell(920, 680);
    assert_eq!(
        classify_end(
            Some((outside, false)),
            Some((outside, false)),
            Some((outside, false)),
            Some(viewport()),
            2,
            false,
            true,
            true,
        ),
        End::Missing
    );
    // 没有 viewport 时,已知 guarded provider 不能被无容器证据升成 precise。
    let start = (200, 200, 200, 218);
    let end = (208, 200, 208, 218);
    let whole = (200, 200, 208, 218);
    assert_eq!(
        classify_end(
            Some((end, false)),
            Some((start, false)),
            Some((whole, false)),
            None,
            2,
            false,
            true,
            true,
        ),
        End::Ambiguous(end)
    );
}

#[test]
fn selection_prioritizes_precise_explicit_imm_then_native_then_line_view() {
    let precise = (200, 200, 200, 218);
    let imm = (160, 680, 161, 698);
    let native = (300, 680, 300, 698);
    let line = (400, 680, 400, 698);
    let sample = select_sample(
        End::Precise(precise),
        Some(imm),
        Some(native),
        Some(line),
        Some(viewport()),
        false,
    )
    .unwrap();
    assert_eq!((sample.source, sample.rect), (Source::Caret, precise));

    let ambiguous = cell(150, 680);
    let sample = select_sample(
        End::Ambiguous(ambiguous),
        Some(imm),
        Some(native),
        Some(line),
        Some(viewport()),
        false,
    )
    .unwrap();
    assert_eq!(
        (sample.source, sample.rect, sample.layout_seed),
        (Source::TerminalCell, imm, true)
    );

    let sample = select_sample(
        End::Ambiguous(ambiguous),
        None,
        Some(native),
        Some(line),
        Some(viewport()),
        false,
    )
    .unwrap();
    assert_eq!(
        (sample.source, sample.rect),
        (Source::TerminalCell, ambiguous)
    );

    let sample = select_sample(
        End::Missing,
        Some(imm),
        Some(native),
        Some(line),
        Some(viewport()),
        true,
    )
    .unwrap();
    assert_eq!((sample.source, sample.rect), (Source::TerminalCell, imm));

    let sample = select_sample(
        End::Missing,
        None,
        Some(native),
        Some(line),
        Some(viewport()),
        false,
    )
    .unwrap();
    assert_eq!((sample.source, sample.rect), (Source::Caret, native));

    let sample = select_sample(
        End::Missing,
        None,
        Some(native),
        None,
        Some(viewport()),
        true,
    )
    .unwrap();
    assert_eq!(sample.source, Source::View);
}

#[test]
fn anchor_layout_recovery_cancels_far_pending_confirmation() {
    let mut anchor = Anchor::default();
    assert_eq!(edit(&mut anchor, cell(660, 680)), Some(cell(660, 680)));
    assert_eq!(edit(&mut anchor, cell(112, 240)), None);
    assert_eq!(layout(&mut anchor, cell(660, 680)), None);
    assert_eq!(edit(&mut anchor, cell(112, 240)), None);
    assert_eq!(anchor.accepted(), Some(cell(660, 680)));
    // 第二次 far 是新的唯一 pending;邻近的一份真实编辑仍能 corroborate。
    assert_eq!(edit(&mut anchor, cell(116, 240)), Some(cell(116, 240)));
}

#[test]
fn anchor_resize_does_not_let_weak_view_replace_invalidated_pin() {
    let mut anchor = Anchor::default();
    assert_eq!(edit(&mut anchor, cell(660, 680)), Some(cell(660, 680)));
    let resized = (100, 100, 700, 700);
    assert_eq!(
        anchor.observe(
            Cause::Layout,
            Sample::new(cell(112, 240), Source::TerminalCell, Some(resized)),
        ),
        None
    );
    assert_eq!(
        anchor.observe(
            Cause::Layout,
            Sample::new((100, 700, 100, 700), Source::View, Some(resized)),
        ),
        None
    );
    assert_eq!(anchor.accepted(), None);
    assert_eq!(
        anchor.observe(
            Cause::Edit,
            Sample::new(cell(120, 600), Source::TerminalCell, Some(resized)),
        ),
        Some(cell(120, 600))
    );
}

#[test]
fn delivery_retries_accepted_until_successful_send() {
    let rect = cell(660, 680);
    assert_eq!(delivery_target(Some(rect), None), Some(rect));
    // 第一次发送失败:delivered 仍为 None;后续坏样本被拒绝也仍应重试。
    assert_eq!(delivery_target(Some(rect), None), Some(rect));
    assert_eq!(delivery_target(Some(rect), Some(rect)), None);
    let corrected = cell(668, 680);
    assert_eq!(
        delivery_target(Some(corrected), Some(rect)),
        Some(corrected)
    );
}

#[test]
fn unflagged_single_char_uses_classifier_guarded_state_not_layout_caret() {
    let same = cell(160, 680);
    let end = classify_end(
        Some((same, false)),
        Some((same, false)),
        Some((same, false)),
        Some(viewport()),
        1,
        false,
        false,
        true,
    );
    assert_eq!(end, End::Ambiguous(same));
    let sample = select_sample(
        end,
        None,
        Some((300, 680, 300, 698)),
        None,
        Some(viewport()),
        false,
    )
    .expect("ambiguous end selects guarded sample");
    assert_eq!(sample.source, Source::TerminalCell);
    let mut anchor = Anchor::default();
    assert_eq!(anchor.observe(Cause::Layout, sample), None);
    assert_eq!(anchor.observe(Cause::Edit, sample), Some(same));
    let redraw = Sample::new(cell(112, 240), Source::TerminalCell, Some(viewport()));
    assert_eq!(anchor.observe(Cause::Layout, redraw), None);
    assert_eq!(anchor.accepted(), Some(same));
}
