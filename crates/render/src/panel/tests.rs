use super::*;

#[test]
fn surface_rounding_tracks_form_and_bounds() {
    assert_eq!(surface_radius(true, 480.0, 40.0, 1.0), 20.0);
    assert_eq!(surface_radius(true, 196.0, 36.0, 1.0), 18.0);
    assert_eq!(surface_radius(true, 10.0, 36.0, 1.0), 5.0);
    assert_eq!(surface_radius(false, 480.0, 230.0, 1.25), 25.0);
    assert_eq!(surface_radius(false, 480.0, 20.0, 1.25), 10.0);
}

#[test]
fn strip_caps_long_items_to_two_per_page() {
    let metrics = Metrics::standard();
    let text = "这一条候选是很长的整句词条内容超宽";
    let width = Estimate.width(text, metrics.text);
    assert_eq!(strip_capacity(std::iter::repeat_n(width, 3), &metrics), 2);
    let spec = PanelSpec {
        width: 0.0,
        max_text_width: 0.0,
        expand: false,
        items: (0..3)
            .map(|_| Item {
                text: text.into(),
                hint: String::new(),
                selected: false,
            })
            .collect(),
        grid: Vec::new(),
        scroll: None,
        layout: Layout::Wrap,
    };
    let rects = item_rects(&spec, &metrics, &Estimate);
    assert_eq!(rects.len(), 2);
    let cap = strip_text_max(&metrics) + (TEXT_X + ITEM_PAD) * metrics.scale();
    assert!(rects.iter().all(|rect| rect.width() <= cap + 0.001));
}

#[test]
fn scaled_rows_keep_last_cell_inside_panel() {
    for factor in [0.88_f32, 1.15, 1.5] {
        for (layout, count) in [(Layout::Column, 9), (Layout::Wrap, 24)] {
            let metrics = Metrics::scaled(factor);
            let spec = PanelSpec {
                width: 0.0,
                max_text_width: 0.0,
                expand: layout == Layout::Wrap,
                items: if layout == Layout::Column {
                    (0..count)
                        .map(|_| Item {
                            text: "示例".into(),
                            hint: String::new(),
                            selected: false,
                        })
                        .collect()
                } else {
                    Vec::new()
                },
                grid: if layout == Layout::Wrap {
                    (0..count)
                        .map(|index| GridItem {
                            text: "示例".into(),
                            index,
                            selected: false,
                        })
                        .collect()
                } else {
                    Vec::new()
                },
                scroll: None,
                layout,
            };
            let cells = if spec.expand {
                grid_cells(&spec, &metrics, &Estimate)
            } else {
                item_rects(&spec, &metrics, &Estimate)
            };
            let height = panel_height(&spec, &metrics, &Estimate);

            assert_eq!(cells.len(), count);
            let rows: Vec<_> = cells
                .iter()
                .step_by(if spec.expand { GRID_COLS } else { 1 })
                .collect();
            for pair in rows.windows(2) {
                assert!((pair[1].top - pair[0].top - metrics.row).abs() < 0.001);
            }
            assert!((height - cells.last().unwrap().bottom - PAD_Y * factor).abs() < 0.001);
        }
    }
}

#[test]
fn ellipsize_keeps_grapheme_clusters_whole() {
    // e + 两个组合附加符号是一个 grapheme；旧实现会切在第一个 e 后。
    let text = "e\u{0301}\u{0301}e\u{0301}\u{0301}";
    let out = ellipsize(text, 5.0, 1.0, &Estimate);
    assert_eq!(out, "e\u{0301}\u{0301}…");
}

#[test]
fn ellipsize_preserves_head_and_tail() {
    let text = "甲乙丙丁戊己庚辛";
    assert_eq!(ellipsize(text, 5.0, 1.0, &Estimate), "甲乙…庚辛");
    assert_eq!(ellipsize(text, 8.0, 1.0, &Estimate), text);
    assert_eq!(ellipsize(text, 1.0, 1.0, &Estimate), "…");
    assert_eq!(ellipsize(text, 0.5, 1.0, &Estimate), "");

    let text = "e\u{0301}中间长内容👩\u{200d}💻";
    assert_eq!(
        ellipsize(text, 6.0, 1.0, &Estimate),
        "e\u{0301}…👩\u{200d}💻"
    );
}

#[test]
fn grid_rows_redistribute_only_spare_width() {
    for factor in [1.0_f32, 1.5] {
        let metrics = Metrics::scaled(factor);
        let rows: [Vec<&str>; 3] = [
            vec!["曾在夜色捕捉微光", "掠影", "空", "飞"],
            vec!["这一句话确实非常非常长"; 4],
            vec!["曾在夜色捕捉微光"],
        ];
        let grid: Vec<_> = rows
            .concat()
            .into_iter()
            .enumerate()
            .map(|(i, text)| GridItem {
                text: text.into(),
                index: 8 + i,
                selected: false,
            })
            .collect();
        let spec = PanelSpec {
            width: 0.0,
            max_text_width: 0.0,
            expand: true,
            items: Vec::new(),
            grid,
            scroll: None,
            layout: Layout::Wrap,
        };
        let measure = Estimate;
        let cells = grid_cells(&spec, &metrics, &measure);
        assert_eq!(cells.len(), 9);
        let width = panel_width(&spec, &metrics, &measure);
        let base = cell_width(width, factor);
        let rail = chevron_rect(&spec, &metrics, &measure).unwrap().left;

        assert!(cells[0].width() > cells[4].width());
        assert!(
            cells[0].width() - 2.0 * GRID_TEXT_PAD * factor
                >= measure.width(&spec.grid[0].text, metrics.text)
        );
        for index in 1..4 {
            assert!(
                measure.width(&spec.grid[index].text, metrics.text)
                    <= cells[index].width() - 2.0 * GRID_TEXT_PAD * factor
            );
        }
        for (index, rect) in cells.iter().enumerate() {
            assert!(rect.width() >= 64.0 * factor);
            assert!(rect.right <= rail + 0.01);
            assert!(
                (rect.top - (PAD_Y * factor + (index / GRID_COLS) as f32 * metrics.row)).abs()
                    < 0.001
            );
            assert!(rect.contains(rect.center_x(), rect.center_y()));
            assert_eq!(
                hit_test(&spec, &metrics, &measure, rect.center_x(), rect.center_y()),
                Hit::GridItem(8 + index)
            );
        }
        let shown = ellipsize(
            &spec.grid[4].text,
            cells[4].width() - 2.0 * GRID_TEXT_PAD * factor,
            metrics.text,
            &measure,
        );
        assert!(
            shown
                .split_once('…')
                .is_some_and(|(head, tail)| { !head.is_empty() && !tail.is_empty() })
        );
        assert!(cells[8].width() > base);
        assert!(cells[8].right <= rail + 0.01);
    }
}
