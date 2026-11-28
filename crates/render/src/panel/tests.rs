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
