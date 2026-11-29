//! 工具栏月亮按钮的月相绘制;交互与按钮状态留在 `toolbar.rs`。

use lueying_render::panel::Palette;
use lueying_render::toolbar;
use lueying_server::theme;
use rune::{El, el};

/// 玻璃上的月亮轮廓:扩大真实月盘、收窄影圆后挖空,留下的只是贴着
/// 可见弯月外沿的一圈深色描边;缺月部分保持透明,不再垫黑整盘。
pub(super) fn moon_outline(moon: toolbar::MoonIllumination, size: f32, scale: f32) -> El {
    let r = size * 0.62 / 2.0;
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

/// 月亮按钮:固定的暖黄光源,不跟主题色走——月亮是自己的天体;候选窗
/// 选中胶囊的光沿用主题色,两者互不借色。
/// 盘与月坑放在同一块 d×d 局部层里,
/// 月相只在外面用 `cutout_circle` 挖掉影圆覆盖的部分:缺月处是真
/// 透明,露出条体材料/悬停底,绝不用背景色填出一块假月盘。
/// 盘的高光是盘自身的偏心渐变;条体上的暖光由 `moon_light` 单独铺。
pub(super) fn moon_el(
    moon: toolbar::MoonIllumination,
    box_size: f32,
    high_contrast: bool,
    palette: Palette,
    ceramic_light: bool,
) -> El {
    let d = box_size * 0.62;
    let r = d / 2.0;
    let at = (box_size - d) / 2.0;
    let yellow = theme::srgb(0xfac738);
    // 暖月只在黑瓷里做光源:emitter 标记落在真实月盘实例上,灯位每帧
    // 取自盘心。玻璃兜底与高对比是原生实底 UI,不把暖灯引进光照管线。
    let mut disc = el().absolute(0.0, 0.0).w(d).h(d).radius(r).key("moon-disc");
    if ceramic_light {
        disc = disc.mark(lueying_server::lighting::MARK_EMITTER_WARM);
    }
    disc = if high_contrast {
        // 高对比只保留系统色月相,不加暖光。
        disc.fill(theme::srgb(palette.text))
    } else {
        disc.fill(yellow).radial_gradient(
            [0.64, 0.68],
            d,
            [
                (0.0, theme::srgb(0xffe9a0)),
                (0.38, yellow),
                (1.0, theme::srgb(0xc1871e)),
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
