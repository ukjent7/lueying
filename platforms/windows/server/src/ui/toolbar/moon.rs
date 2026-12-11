//! 工具栏月亮按钮的月相绘制;交互与按钮状态留在 `toolbar.rs`。

use lueying_render::panel::Palette;
use lueying_render::toolbar;
use lueying_server::theme;
use rune::{Color, El, el};

pub(super) const DISC_DIAMETER_RATIO: f32 = 0.62;

/// 暖光随可见月面增亮，从月盘边缘向按钮边缘收尽。
pub(super) fn moon_glow(moon: toolbar::MoonIllumination, size: f32) -> El {
    let radius = size * 0.5;
    let warm = theme::srgb_alpha(0xfac738, 0.16 * moon.emitting_area_ratio);
    el().absolute(0.0, 0.0)
        .size(size, size)
        .radius(radius)
        .radial_gradient(
            [0.5, 0.5],
            radius,
            [
                (0.0, warm),
                (DISC_DIAMETER_RATIO, warm),
                (1.0, Color::TRANSPARENT),
            ],
        )
        .a11y_hidden()
}

/// 玻璃上的月亮轮廓:扩大真实月盘、收窄影圆后挖空,留下的只是贴着
/// 可见弯月外沿的一圈深色描边;缺月部分保持透明,不再垫黑整盘。
pub(super) fn moon_outline(moon: toolbar::MoonIllumination, size: f32, scale: f32) -> El {
    let r = size * DISC_DIAMETER_RATIO / 2.0;
    let edge = 0.85 * scale;
    let rr = r + edge;
    let at = size * 0.5 - rr;
    let shadow = moon.shadow_distance * toolbar::FRAC_1_SQRT_2;
    let cut = (moon.shadow_radius - edge).max(0.0);
    el().absolute(at, at)
        .w(2.0 * rr)
        .h(2.0 * rr)
        .radius(rr)
        .fill(theme::srgb(0x141518))
        .cutout_circle([rr - shadow, rr - shadow], cut, cut)
        .a11y_hidden()
}

/// 暖月用 Rune 的原生径向渐变和挖空绘制，月坑跟随月盘一起裁切。
pub(super) fn moon_el(
    moon: toolbar::MoonIllumination,
    box_size: f32,
    high_contrast: bool,
    palette: Palette,
) -> El {
    let d = box_size * DISC_DIAMETER_RATIO;
    let r = d / 2.0;
    let at = (box_size - d) / 2.0;
    let yellow = theme::srgb(0xfac738);
    let disc = el().absolute(0.0, 0.0).w(d).h(d).radius(r).key("moon-disc");
    let disc = if high_contrast {
        disc.fill(theme::srgb(palette.text))
    } else {
        // 月牙的高光贴着亮区，满月时回到盘心并提亮整个盘面。
        let center = 0.5 + moon.centroid_offset * toolbar::FRAC_1_SQRT_2 / d;
        let highlight = theme::srgb(0xffe9a0);
        let lit = moon.emitting_area_ratio;
        disc.fill(yellow).radial_gradient(
            [center, center],
            d,
            [
                (0.0, highlight),
                (0.38, yellow.mix(highlight, lit)),
                (1.0, theme::srgb(0xc1871e).mix(yellow, lit)),
            ],
        )
    };
    let mut layer = el().absolute(at, at).w(d).h(d).child(disc);
    // 月坑:右下亮区三粒,弯月时亮区也能看见两粒。
    for (index, (fx, fy, fd)) in [(0.66, 0.70, 0.17), (0.76, 0.45, 0.12), (0.56, 0.80, 0.09)]
        .into_iter()
        .enumerate()
    {
        layer = layer.child(
            el().absolute((fx - fd / 2.0) * d, (fy - fd / 2.0) * d)
                .w(fd * d)
                .h(fd * d)
                .radius(fd * d / 2.0)
                .fill(if high_contrast {
                    theme::srgb_alpha(palette.bg, 0.55)
                } else {
                    theme::srgb_alpha(0x9a6b12, 0.32)
                })
                .key(format!("crater-{index}")),
        );
    }
    // 影圆与亮区共用同一份几何:影圆中心沿对角退到 -dist,满月时
    // 正好与盘相切;缺月处是真透明,不是背景色补丁。
    let shadow = moon.shadow_distance * toolbar::FRAC_1_SQRT_2;
    layer.key("moon").cutout_circle(
        [r - shadow, r - shadow],
        moon.shadow_radius,
        moon.shadow_radius,
    )
}
