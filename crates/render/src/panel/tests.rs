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
fn a_wider_strip_fits_more_candidates_and_later_pages_keep_their_slots() {
    let metrics = Metrics::standard();
    let width = Estimate.width("候选", metrics.text);
    let fit = |window_width| {
        strip_capacity_for_width(std::iter::repeat_n(width, 9), &metrics, window_width)
    };
    assert!(fit(PANEL_WIDTH_MAX) > fit(PANEL_WIDTH_MIN));
    let count = fit(PANEL_WIDTH_MIN);
    let spec = PanelSpec {
        width: PANEL_WIDTH_MIN,
        max_text_width: 0.0,
        expand: false,
        items: (0..count)
            .map(|_| Item {
                text: "这一页上的候选比第一页更长".into(),
                hint: String::new(),
                selected: false,
            })
            .collect(),
        grid: Vec::new(),
        scroll: None,
        layout: Layout::Wrap,
    };
    assert_eq!(panel_width(&spec, &metrics, &Estimate), PANEL_WIDTH_MIN);
    let cells = item_rects(&spec, &metrics, &Estimate);
    assert_eq!(cells.len(), count);
    let chevron = chevron_rect(&spec, &metrics, &Estimate).unwrap();
    assert!(cells.last().unwrap().right <= chevron.left);
}

#[test]
fn a_fractionally_scaled_strip_keeps_short_words_whole() {
    let metrics = Metrics::scaled(0.73);
    let spec = PanelSpec {
        width: STRIP_W * metrics.scale(),
        max_text_width: 0.0,
        expand: false,
        items: ["掠影", "略影", "掠映", "月影", "略映"]
            .into_iter()
            .map(|text| Item {
                text: text.into(),
                hint: String::new(),
                selected: false,
            })
            .collect(),
        grid: Vec::new(),
        scroll: None,
        layout: Layout::Wrap,
    };
    for (item, rect) in spec
        .items
        .iter()
        .zip(item_rects(&spec, &metrics, &Estimate))
    {
        let budget = item_text_budget(&spec, item, rect, &metrics, &Estimate);
        assert_eq!(
            ellipsize(&item.text, budget, metrics.text, &Estimate),
            item.text
        );
    }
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
fn grid_gives_long_words_more_space_and_caps_them_at_the_rail() {
    let long = "曾在夜色中捕捉微光";
    let very_long = "这个候选句子超过了整行能放下的内容需要保留首尾省略中间部分";
    let texts = [long, "掠影", "空", "飞", very_long, "回声"];
    for factor in [1.0_f32, 1.5] {
        let metrics = Metrics::scaled(factor);
        let spec = PanelSpec {
            width: 0.0,
            max_text_width: 0.0,
            expand: true,
            items: Vec::new(),
            grid: texts
                .iter()
                .enumerate()
                .map(|(index, &text)| GridItem {
                    text: text.into(),
                    index,
                    selected: false,
                })
                .collect(),
            scroll: None,
            layout: Layout::Wrap,
        };
        let cells = grid_cells(&spec, &metrics, &Estimate);
        let rail = chevron_rect(&spec, &metrics, &Estimate).unwrap().left;
        let display = |index: usize| {
            ellipsize(
                texts[index],
                cells[index].width() - 2.0 * GRID_TEXT_PAD * factor,
                metrics.text,
                &Estimate,
            )
        };

        assert_eq!(cells.len(), texts.len());
        assert!(cells[0].width() > cells[1].width());
        assert_eq!(cells[0].top, cells[2].top);
        assert!(cells[3].top > cells[2].top);
        assert_eq!(display(0), long);
        assert!((cells[4].right - rail).abs() <= 0.01);
        assert!(
            display(4)
                .split_once('…')
                .is_some_and(|(head, tail)| { !head.is_empty() && !tail.is_empty() })
        );
        for (index, rect) in cells.iter().enumerate() {
            assert!(rect.right <= rail + 0.01);
            assert_eq!(
                hit_test(&spec, &metrics, &Estimate, rect.center_x(), rect.center_y()),
                Hit::GridItem(index)
            );
        }
        assert!(
            (panel_height(&spec, &metrics, &Estimate)
                - cells.last().unwrap().bottom
                - PAD_Y * factor)
                .abs()
                <= 0.01
        );
    }
}

#[test]
fn grid_navigation_follows_packed_rows_and_spans() {
    let long = "曾在夜色中捕捉微光";
    let first = ["一", "二", "三", "四", long, "五", "六"];
    let grid = GridLayout::new(first.into_iter().chain(std::iter::repeat_n(long, GRID_MAX)));
    let second = grid.step(1, 0, 0, 1);
    assert_eq!(second.highlight, 4);
    assert_eq!(grid.step(4, 0, 1, 0).highlight, 5);
    assert_eq!(grid.step(6, 0, 1, 0).highlight, 7);

    let page = grid.page_offset(0, 1);
    assert_eq!(grid.scroll(page).offset, GRID_ROWS);
    assert!(page < GRID_MAX);
    let anchor = grid.anchor(0, 1).unwrap();
    assert!(
        grid.window(page)
            .contains(&grid.at_anchor(page, anchor).unwrap())
    );
    assert_eq!(grid.at_anchor(0, anchor), Some(1));
}
