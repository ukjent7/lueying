//! 工具栏静态字形的绘制助手;按钮逻辑留在 `toolbar.rs`。

use lueying_render::toolbar::Button;
use rune::{Color, El, Shape, canvas, el};

/// 玻璃上的浅色静态字形只描字形本体的深色边:四方向偏移实色底稿,
/// 顶层再画真墨色;按钮自身不垫不透明板。
pub(super) fn outlined_glyph(size: f32, scale: f32, ink: Color, glyph: impl Fn(Color) -> El) -> El {
    let under = lueying_server::theme::srgb(0x141518);
    let d = 0.85 * scale;
    let mut group = el().w(size).h(size).center().a11y_hidden();
    for (x, y) in [(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d)] {
        group = group.child(
            el().absolute(x, y)
                .w(size)
                .h(size)
                .center()
                .child(glyph(under)),
        );
    }
    group.child(glyph(ink))
}

/// 设置与收起的线性图标:居中画在按钮里,不依赖字体里的符号资产。
pub(super) fn command_glyph(button: Button, scale: f32, ink: Color) -> El {
    let stroke = |shape: Shape, points: &[[f32; 2]]| {
        shape.stroke(
            points
                .iter()
                .map(|p| [p[0] * scale, p[1] * scale])
                .collect::<Vec<_>>(),
            1.45 * scale,
            ink,
        )
    };
    let shape = match button {
        Button::Settings => {
            let mut shape = Shape::new();
            for (y, x) in [(4.25, 5.0), (8.0, 10.5), (11.75, 6.5)] {
                shape = stroke(shape, &[[2.75, y], [13.25, y]]);
                shape = stroke(shape, &[[x, y - 1.4], [x, y + 1.4]]);
            }
            shape
        }
        Button::Hide => stroke(Shape::new(), &[[4.0, 6.25], [8.0, 10.25], [12.0, 6.25]]),
        _ => unreachable!(),
    };
    canvas(shape).w(16.0 * scale).h(16.0 * scale).a11y_hidden()
}
