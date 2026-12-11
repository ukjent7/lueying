//! 工具栏几何的属性测试:倍率单调、按钮互不重叠、命中与几何一致。
//!
//! 与 `toolbar` 里的定点回归互补:定点只验几个档位,这里把整个允许区间
//! 扫一遍(含越界与 NaN),失败时打印倍率。

use super::*;

/// 允许区间里的采样倍率:等距扫描 + 区间两端 + 各种越界值。
fn scales() -> Vec<f32> {
    let mut out = Vec::new();
    let mut scale = SCALE_MIN - 0.25;
    while scale <= SCALE_MAX + 0.25 {
        out.extend([scale, SCALE_MIN, SCALE_MAX, 1.0]);
        scale += 0.125;
    }
    out.extend([0.0, -1.0, 1.0e9, f32::NAN, f32::INFINITY, f32::NEG_INFINITY]);
    out
}

fn bar(scale: f32) -> Toolbar {
    Toolbar {
        visible: true,
        scale,
        x: 0.0,
        y: 0.0,
        grab: None,
    }
}

#[test]
fn clamped_scale_stays_in_range_and_is_idempotent() {
    for scale in scales() {
        let clamped = clamp_scale(scale);
        assert!(
            (SCALE_MIN..=SCALE_MAX).contains(&clamped),
            "倍率 {scale} 夹成 {clamped} 越界"
        );
        assert_eq!(clamp_scale(clamped), clamped, "夹一次就该稳定:{scale}");
    }
}

#[test]
fn size_and_buttons_grow_monotonically_with_scale() {
    let mut previous: Option<(f32, f32, f32)> = None;
    let mut ordered = scales();
    ordered.sort_by(|a, b| clamp_scale(*a).total_cmp(&clamp_scale(*b)));
    for scale in ordered {
        let bar = bar(scale);
        let (width, height) = bar.size();
        assert!(width > 0.0 && height > 0.0, "倍率 {scale} 不能缩没");
        if let Some((w, h, l)) = previous {
            assert!(width >= w - 0.001, "倍率 {scale}:宽 {width} < {w}");
            assert!(height >= h - 0.001, "倍率 {scale}:高 {height} < {h}");
            assert!(
                button_rect(BUTTONS.len() - 1, scale).left >= l - 0.001,
                "倍率 {scale}:末个按钮左移了"
            );
        }
        previous = Some((width, height, button_rect(BUTTONS.len() - 1, scale).left));

        // 所有按钮都在条体内,且左边界随倍率不倒退。
        for (index, (_, rect)) in bar.buttons().iter().enumerate() {
            assert!(
                rect.left >= -0.001 && rect.right <= width + 0.001,
                "倍率 {scale}:第 {index} 个按钮横向越界"
            );
            assert!(
                rect.top >= -0.001 && rect.bottom <= height + 0.001,
                "倍率 {scale}:第 {index} 个按钮纵向越界"
            );
            if index > 0 {
                let left = button_rect(index, scale);
                let before = button_rect(index - 1, scale);
                assert!(left.left >= before.left, "倍率 {scale}:按钮顺序反了");
                assert!(
                    left.width() >= before.width() - 0.001,
                    "倍率 {scale}:按钮不是一起缩放"
                );
            }
        }
    }
}

#[test]
fn button_rects_never_overlap_and_hit_their_own_action() {
    for scale in scales() {
        let bar = bar(scale);
        let buttons = bar.buttons();
        assert_eq!(buttons.len(), BUTTONS.len());
        for (index, (button, rect)) in buttons.iter().enumerate() {
            // 相邻按钮之间至少留一条缝,点不重叠。
            if index > 0 {
                let before = buttons[index - 1].1;
                assert!(
                    before.right <= rect.left,
                    "倍率 {scale}:第 {index} 个按钮压住前一个"
                );
                assert!(rect.left > before.left);
            }
            for (other, other_rect) in buttons.iter().skip(index + 1) {
                assert!(
                    !overlaps(*rect, *other_rect),
                    "倍率 {scale}:{button:?} 与 {other:?} 的矩形相交"
                );
            }
            let (cx, cy) = (rect.center_x(), rect.center_y());
            assert_eq!(
                bar.hit(cx, cy),
                Some(*button),
                "倍率 {scale}:按钮中心 {button:?} 该命中自己"
            );
            // 四个角的内侧也命中自己,说明整块矩形都属于这个按钮。
            for (x, y) in [
                (rect.left + 0.01, rect.top + 0.01),
                (rect.right - 0.01, rect.top + 0.01),
                (rect.left + 0.01, rect.bottom - 0.01),
                (rect.right - 0.01, rect.bottom - 0.01),
            ] {
                assert_eq!(bar.hit(x, y), Some(*button), "倍率 {scale}:角上也要命中");
            }
        }
        // 条体内、按钮之间的缝不归任何按钮(可以开始拖动)。
        let divider = command_divider_x(scale);
        assert_eq!(bar.hit(divider, bar.size().1 * 0.5), None);
    }
}

#[test]
fn every_button_keeps_its_action_and_label_across_scales() {
    let status = Status {
        chinese: true,
        fullwidth: false,
        punct: true,
        traditional: false,
    };
    for scale in scales() {
        let bar = bar(scale);
        for (button, rect) in bar.buttons() {
            assert!(!label(button, status).is_empty());
            assert_eq!(bar.hit(rect.center_x(), rect.center_y()), Some(button));
        }
        // 隐藏时什么也点不中,与倍率无关。
        let mut hidden = bar;
        hidden.visible = false;
        let first = hidden.buttons()[0].1;
        assert_eq!(hidden.hit(first.center_x(), first.center_y()), None);
    }
    assert_eq!(BUTTONS.len(), 6, "状态四项 + 设置 + 收起");
    assert_eq!(BUTTONS[STATE_COUNT], Button::Settings);
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}
