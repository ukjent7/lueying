//! 候选面板的绘制:由 `panel` 的几何函数取矩形,按 Surface/Palette 落像素。

use super::*;

/// 面板底色由谁提供。
///
/// `Solid` 由本文件画实底、描边与投影;`Glass` 交给宿主用原生材质
/// (macOS 的液态玻璃)做背板,本文件只画内容,底色一律压成半透明,
/// 让材质透出来。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Surface {
    /// 实底:本文件画底色、描边与投影。
    #[default]
    Solid,
    /// 材质背板:宿主提供底色,本文件只画内容。
    Glass,
    /// 宿主已经画了实底和轮廓;控件仍按不透明材质绘制。
    Painted,
}

/// 一帧候选面板的绘制输入。
pub struct Frame<'a> {
    pub spec: &'a PanelSpec,
    pub palette: &'a Palette,
    pub metrics: Metrics,
    /// 底色由谁提供。
    pub surface: Surface,
    /// 页内悬停候选;`None` 表示没有。
    pub hover: Option<usize>,
    /// 悬停的 ⌄ 按钮。
    pub chev: bool,
    /// 鼠标停在棋盘滚动条上;展开到宽态。
    pub scroll_hover: bool,
}

/// 画一帧候选面板:圆角底、固定条或展开网格。///
/// 这是跨平台画布的基准视觉,macOS 直接使用;Windows 的 D2D 路径另有
/// 动效与合成,不经过这里。布局与命中仍共用本文件的几何函数。
pub fn draw(canvas: &mut dyn Canvas, frame: &Frame<'_>, measure: &dyn Measure) {
    draw_with_items(canvas, frame, measure, true, true, true);
}

/// Allows a host to draw transitioning candidate cells separately.
pub fn draw_with_items(
    canvas: &mut dyn Canvas,
    frame: &Frame<'_>,
    measure: &dyn Measure,
    items: bool,
    arrow: bool,
    rail: bool,
) {
    let s = frame.metrics.scale();
    let width = panel_width(frame.spec, &frame.metrics, measure);
    let height = panel_height(frame.spec, &frame.metrics, measure);
    let body = Rect::from_xywh(0.5 * s, 0.5 * s, width - s, height - s);
    let radius = surface_radius(frame.spec.is_strip(), width, height, s);
    let glass = frame.surface == Surface::Glass;
    // 材质背板上不透明色块会盖住材质,统一压成半透明。
    let tint = |rgb: u32, alpha: u8| {
        if glass {
            Color::with_alpha(rgb, alpha)
        } else {
            Color::opaque(rgb)
        }
    };
    if glass {
        // 材质自带边缘,这里只留一道极淡的描边把轮廓点出来。
        canvas.stroke_rrect(body, radius, s, tint(frame.palette.border_strong, 0x4d));
    } else if frame.surface == Surface::Solid {
        canvas.shadow_rrect(
            Rect::from_xywh(2.0 * s, 3.0 * s, width - 4.0 * s, height - 6.0 * s),
            (radius - s).max(0.0),
            16.0 * s,
            Color::with_alpha(0x000000, 56),
        );
        canvas.fill_rrect(body, radius, Color::opaque(frame.palette.bg));
        canvas.stroke_rrect(
            Rect::from_xywh(
                body.left + 0.5 * s,
                body.top + 0.5 * s,
                (width - 2.0 * s).max(0.0),
                (height - 2.0 * s).max(0.0),
            ),
            (radius - 0.5 * s).max(0.0),
            s,
            Color::opaque(frame.palette.border),
        );
    }

    if items && frame.spec.expand && matches!(frame.spec.layout, Layout::Wrap) {
        // 棋盘:所有候选一样大,文字居中;收起按钮浮在首行右端。
        let cells = grid_cells(frame.spec, &frame.metrics, measure);
        for (index, (item, rect)) in frame.spec.items.iter().zip(&cells).enumerate() {
            draw_cell(
                canvas,
                frame,
                measure,
                &item.text,
                *rect,
                item.selected,
                frame.hover == Some(index),
                glass,
            );
        }
        for (index, (cell, rect)) in frame
            .spec
            .grid
            .iter()
            .zip(cells.iter().skip(frame.spec.items.len()))
            .enumerate()
        {
            draw_cell(
                canvas,
                frame,
                measure,
                &cell.text,
                *rect,
                cell.selected,
                frame.hover == Some(frame.spec.items.len() + index),
                glass,
            );
        }
    } else if items {
        let rects = item_rects(frame.spec, &frame.metrics, measure);
        for (index, (item, rect)) in frame.spec.items.iter().zip(&rects).enumerate() {
            draw_item(canvas, frame, measure, item, *rect, index, glass);
        }
        let grid = grid_rects(frame.spec, &frame.metrics, measure);
        for (cell, rect) in frame.spec.grid.iter().zip(&grid) {
            // 网格候选没有序号与注音;文字收进单元矩形,超宽按矩形截断。
            let text = ellipsize(
                &cell.text,
                rect.width() - 8.0 * s,
                frame.metrics.text,
                measure,
            );
            canvas.text(
                &text,
                crate::paint::Point::new(rect.left + 8.0 * s, rect.center_y()),
                frame.metrics.text,
                Color::opaque(frame.palette.text),
                Some(rect.width() - 8.0 * s),
            );
        }
    }

    // 右侧控制轨:一条很淡的竖槽把收起钮和滚动条收进同一件控件。
    if rail && let Some(rail) = rail_rect(frame.spec, &frame.metrics, measure, height) {
        canvas.fill_rrect(rail, rail.width() * 0.5, Color::with_alpha(0x000000, 0x34));
        canvas.stroke_rrect(
            rail,
            rail.width() * 0.5,
            s,
            Color::with_alpha(0xffffff, 0x14),
        );
    }
    if rail
        && let Some(scroll) = frame.spec.scroll
        && let Some((track, thumb)) =
            scrollbar_rects(scroll, width, height, &frame.metrics, frame.scroll_hover)
    {
        let radius = track.width() * 0.5;
        let (track_a, thumb_a) = if frame.scroll_hover {
            (0x55, 0xdd)
        } else {
            (0x40, 0xbb)
        };
        canvas.fill_rrect(track, radius, tint(frame.palette.text_tertiary, track_a));
        canvas.fill_rrect(thumb, radius, tint(frame.palette.text_tertiary, thumb_a));
    }

    // 条尾箭头:悬停底色 + 矢量折线;展开且有滚动条时缩成顶帽里的小箭头,
    // 与下方轨道合成一根控制轨。
    if let Some(rect) = chevron_rect(frame.spec, &frame.metrics, measure) {
        let expanded = frame.spec.expand && matches!(frame.spec.layout, Layout::Wrap);
        let scrollable = frame
            .spec
            .scroll
            .is_some_and(|scroll| scroll.cap > 0 && scroll.len > scroll.cap);
        if !rail {
            // The host supplies the button surface as part of its retained rail.
        } else if expanded && scrollable {
            if frame.chev {
                canvas.fill_rrect(
                    rect,
                    rect.height() * 0.5,
                    Color::with_alpha(frame.palette.border, 0x66),
                );
            }
        } else if expanded {
            canvas.fill_rrect(
                rect,
                rect.height() * 0.5,
                Color::with_alpha(frame.palette.border, if frame.chev { 0x66 } else { 0x38 }),
            );
        } else if frame.chev {
            canvas.fill_rrect(rect, rect.height() * 0.5, tint(frame.palette.border, 0x4d));
        }
        if !arrow {
            return;
        }
        let glyph = if expanded && scrollable {
            let size = 14.0 * s;
            Rect::from_xywh(
                rect.center_x() - size * 0.5,
                rect.center_y() - size * 0.5,
                size,
                size,
            )
        } else {
            rect
        };
        let alpha = if expanded && scrollable && !frame.chev {
            0x8c
        } else {
            0xff
        };
        let (color, width) = (
            Color::with_alpha(frame.palette.text_secondary, alpha),
            1.6 * s,
        );
        let turn = if frame.spec.expand {
            std::f32::consts::PI
        } else {
            0.0
        };
        let [a, b, c] = chevron_points_turn(glyph, turn, s);
        canvas.line(a, b, width, color);
        canvas.line(b, c, width, color);
    }
}

/// 选中槽:整行高的胶囊,上亮下深的釉面 + 贴边镜面 + 底缘釉根。
/// 固定条、竖排与棋盘共用;形状与平台无关,材质由 glass 决定。
fn draw_selection(canvas: &mut dyn Canvas, frame: &Frame<'_>, rect: Rect, glass: bool) {
    draw_selection_capsule(
        canvas,
        rect,
        frame.metrics.scale(),
        frame.palette.selected_bg,
        glass,
        255,
    );
}

/// The same finish is used at rest and while the selected capsule is in flight.
pub fn draw_selection_capsule(
    canvas: &mut dyn Canvas,
    rect: Rect,
    s: f32,
    selected_bg: u32,
    glass: bool,
    alpha: u8,
) {
    let fade = |a: u8| (u16::from(a) * u16::from(alpha) / 255) as u8;
    let radius = rect.height() * 0.5;
    let (top, bottom) = selection_stops(selected_bg, glass);
    canvas.fill_rrect_vertical(
        rect,
        radius,
        Color::with_alpha(top, alpha),
        Color::with_alpha(bottom, alpha),
    );
    let (shine, root) = if glass {
        (0xfff3cf, 0x6b4300)
    } else {
        (0xffffff, 0x000000)
    };
    let top_y = rect.top + 1.5 * s;
    let inset = capsule_inset(rect, top_y) + s;
    canvas.line(
        Point::new(rect.left + inset, top_y),
        Point::new(rect.right - inset, top_y),
        s,
        Color::with_alpha(shine, fade(if glass { 0x66 } else { 0x2e })),
    );
    let bottom_y = rect.bottom - 1.5 * s;
    let inset = capsule_inset(rect, bottom_y) + s;
    canvas.line(
        Point::new(rect.left + inset, bottom_y),
        Point::new(rect.right - inset, bottom_y),
        s,
        Color::with_alpha(root, fade(if glass { 0x4d } else { 0x26 })),
    );
}

/// 棋盘的一格:选中时垫同款黄釉胶囊,文字在格内居中。
/// 棋盘不画序号与注音,所有格保持同一套排印,列与列才对得齐。
#[allow(clippy::too_many_arguments)]
fn draw_cell(
    canvas: &mut dyn Canvas,
    frame: &Frame<'_>,
    measure: &dyn Measure,
    text: &str,
    rect: Rect,
    selected: bool,
    hovered: bool,
    glass: bool,
) {
    let s = frame.metrics.scale();
    if selected {
        draw_selection(canvas, frame, rect, glass);
    } else if hovered {
        let hover = if glass {
            Color::with_alpha(frame.palette.hover, 0x66)
        } else {
            Color::opaque(frame.palette.hover)
        };
        canvas.fill_rrect(rect, rect.height() * 0.5, hover);
    }
    let budget = (rect.width() - 16.0 * s).max(1.0);
    let shown = ellipsize(text, budget, frame.metrics.text, measure);
    canvas.text_centered(
        &shown,
        Rect::from_xywh(rect.left + 8.0 * s, rect.top, budget, rect.height()),
        frame.metrics.text,
        Color::opaque(if selected {
            frame.palette.selected_text
        } else {
            frame.palette.text
        }),
    );
}

/// 画一条候选:选中胶囊、序号与文字;固定条按条尾边界截断,
/// 一条候选占满整条时也不会越过窗口。
fn draw_item(
    canvas: &mut dyn Canvas,
    frame: &Frame<'_>,
    measure: &dyn Measure,
    item: &Item,
    rect: Rect,
    index: usize,
    glass: bool,
) {
    let s = frame.metrics.scale();
    let tint = |rgb: u32, alpha: u8| {
        if glass {
            Color::with_alpha(rgb, alpha)
        } else {
            Color::opaque(rgb)
        }
    };
    if item.selected {
        draw_selection(canvas, frame, rect, glass);
    } else if frame.hover == Some(index) {
        canvas.fill_rrect(rect, rect.height() * 0.5, tint(frame.palette.hover, 0x66));
    }
    canvas.text(
        &format!("{}", index + 1),
        Point::new(rect.left + ITEM_PAD * s, rect.center_y()),
        frame.metrics.small,
        Color::opaque(if item.selected {
            frame.palette.accent_text
        } else {
            frame.palette.text_tertiary
        }),
        Some(20.0 * s),
    );
    let text_x = rect.left + TEXT_X * s;
    // 固定条:截到条尾;展开与竖排:整词,max_text_width 兜底。
    let budget = if frame.spec.is_strip() {
        let width = panel_width(frame.spec, &frame.metrics, measure);
        (width - PAD_X * s - text_x - ITEM_PAD * s).max(1.0)
    } else {
        frame.spec.max_text_width.max(1.0)
    };
    let text = ellipsize(&item.text, budget, frame.metrics.text, measure);
    canvas.text(
        &text,
        crate::paint::Point::new(text_x, rect.center_y()),
        frame.metrics.text,
        Color::opaque(if item.selected {
            frame.palette.selected_text
        } else {
            frame.palette.text
        }),
        Some(budget),
    );
    if !frame.spec.is_strip() && !item.hint.is_empty() {
        let text_width = measure.width(&text, frame.metrics.text);
        canvas.text(
            &item.hint,
            crate::paint::Point::new(text_x + text_width + 4.0 * s, rect.center_y()),
            frame.metrics.small,
            Color::opaque(frame.palette.text_tertiary),
            Some(100.0 * s),
        );
    }
}
