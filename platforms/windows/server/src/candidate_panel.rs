//! 候选面板的共享只读呈现边界:真实候选窗与设置页预览共用的
//! 玻璃光学、材质壳、候选行、墨色与控制箭头。这里不含 IPC、抓屏、
//! 真实组合或宿主机输入状态。

use lueying_render::panel::{self, Item, Measure, Metrics, Palette, Rect};
use rune::tok::motion;
use rune::{Align, Color, El, Pixels, SurfaceFit, TextStyle, Transition, el, text};

use crate::config::UiMaterial;
use crate::theme;

pub mod lens;
pub mod preview;
pub mod preview_fx;

/// 活玻璃面板内部背板的少量亮度采样,供箭头、滚动滑块和悬停轮廓换色。
#[derive(Default)]
pub struct GlassInk(u32);

impl GlassInk {
    /// 从当前背板 RGBA 中按面板内部 8×4 瓦片采样。`panel` 是相对
    /// raw 左上角的物理矩形,调用方已经排除捕获 pad 与收起保持区。
    pub fn update(
        &mut self,
        raw: &[u8],
        size: (u32, u32),
        panel: (i32, i32, i32, i32),
        frost: f32,
    ) -> bool {
        let (rw, rh) = size;
        if rw == 0 || rh == 0 || panel.2 <= 0 || panel.3 <= 0 {
            return false;
        }
        let needed = rw as usize * rh as usize * 4;
        if raw.len() < needed {
            return false;
        }
        let cut = 0.59 + 0.28 * frost.clamp(0.0, 1.0);
        let mut next = self.0;
        for ty in 0..4 {
            for tx in 0..8 {
                let bit = ty * 8 + tx;
                let old_bit = (self.0 >> bit) & 1 != 0;
                let mut luma = 0.0;
                for sy in [1, 3] {
                    for sx in [1, 3] {
                        let x = panel.0 + ((4 * tx + sx) * panel.2) / (4 * 8);
                        let y = panel.1 + ((4 * ty + sy) * panel.3) / (4 * 4);
                        let x = x.clamp(0, rw as i32 - 1) as usize;
                        let y = y.clamp(0, rh as i32 - 1) as usize;
                        let at = (y * rw as usize + x) * 4;
                        let (r, g, b) = (raw[at] as f32, raw[at + 1] as f32, raw[at + 2] as f32);
                        luma += (0.2126 * r + 0.7152 * g + 0.0722 * b) / (4.0 * 255.0);
                    }
                }
                let threshold = cut + if old_bit { -0.025 } else { 0.025 };
                if luma >= threshold {
                    next |= 1u32 << bit;
                } else {
                    next &= !(1u32 << bit);
                }
            }
        }
        let changed = next != self.0;
        self.0 = next;
        changed
    }

    /// 面板归一化坐标处的墨色请求;越界夹到边缘瓦片。
    pub fn dark_at(&self, u: f32, v: f32) -> bool {
        let tx = ((u * 8.0) as usize).min(7);
        let ty = ((v * 4.0) as usize).min(3);
        (self.0 >> (ty * 8 + tx)) & 1 != 0
    }
}

/// 0xRRGGBB → Rune 颜色(线性 sRGB)。
pub fn rgb(v: u32) -> Color {
    theme::srgb(v)
}

/// 0xRRGGBB + 8bit alpha。
pub fn tint(v: u32, alpha: u8) -> Color {
    theme::srgb_alpha(v, f32::from(alpha) / 255.0)
}

/// 一帧候选面板颜色与墨色;真实窗与设置预览共用同一套规则。
pub struct Look<'a> {
    pub palette: &'a Palette,
    pub selected_fill: Color,
    pub selected_ink: Color,
    pub high_contrast: bool,
    pub glass_ink: Option<&'a GlassInk>,
    pub panel_size: (f32, f32),
}

impl Look<'_> {
    pub fn tint(&self, v: u32, alpha: u8) -> Color {
        tint(v, alpha)
    }

    pub fn dark_at(&self, r: Rect) -> bool {
        self.glass_ink.is_some_and(|ink| {
            ink.dark_at(
                r.center_x() / self.panel_size.0.max(1.0),
                r.center_y() / self.panel_size.1.max(1.0),
            )
        })
    }

    /// 玻璃有烟熏底,候选字直接用面板调色板。
    pub fn word_ink(&self, selected: bool, small: bool) -> Color {
        if selected {
            self.selected_ink
        } else if small && !self.high_contrast {
            rgb(self.palette.text_tertiary)
        } else {
            rgb(self.palette.text)
        }
    }

    pub fn control_ink(&self, rect: Rect) -> Color {
        if self.dark_at(rect) {
            rgb(0x141518)
        } else if self.high_contrast {
            rgb(self.palette.text)
        } else {
            rgb(self.palette.text_secondary)
        }
    }
}

/// 候选窗调色板:实底跟系统主题,玻璃/黑瓷用材质自己的墨色;
/// 高对比度一律让位系统色。
pub fn palette(
    material: UiMaterial,
    accent: usize,
    script_accent: Option<u32>,
    high_contrast: bool,
) -> Palette {
    let look = if high_contrast {
        theme::Appearance::HighContrast
    } else {
        theme::Appearance::Dark
    };
    let colors = match script_accent {
        Some(v) if !high_contrast => theme::colors_with_accent(look, v),
        _ => theme::colors_with(look, accent),
    };
    let palette = theme::palette(colors);
    match material {
        UiMaterial::Ceramic if !high_contrast => theme::ceramic_panel_palette(palette),
        UiMaterial::Glass if !high_contrast => theme::glass_panel_palette(palette),
        _ => palette,
    }
}

/// 捕获外扩量(物理像素):盖住 lens 棱缘折射采样半径。
pub fn capture_pad(scale: f32) -> i32 {
    (22.0 * scale).ceil() as i32 + 2
}

/// 抓屏外扩环的环境亮度(sRGB 0..1),量化到 0.05 挡逐帧微抖。
pub fn ring_luma(raw: &[u8], w: u32, h: u32, pad: i32) -> f32 {
    let (w, h) = (w as usize, h as usize);
    let pad = (pad.max(0) as usize).min(w / 2).min(h / 2);
    if pad == 0 || w == 0 {
        return 0.5;
    }
    let mut sum = 0.0f32;
    let mut n = 0u32;
    for y in (0..h).step_by(4) {
        for x in (0..w).step_by(4) {
            if y < pad || y >= h - pad || x < pad || x >= w - pad {
                let i = (y * w + x) * 4;
                sum += 0.2126 * raw[i] as f32
                    + 0.7152 * raw[i + 1] as f32
                    + 0.0722 * raw[i + 2] as f32;
                n += 1;
            }
        }
    }
    if n == 0 {
        return 0.5;
    }
    ((sum / (n as f32 * 255.0)) * 20.0).round() / 20.0
}

/// 方向感知的 padded glass optics:捕获输入比面板大一圈 pad,输出由
/// 未外扩的面板圆角 mask 裁回;lens 与像素在同一 keyed 外层变换里。
pub fn optics(
    backdrop: &Pixels,
    panel: Rect,
    radius: f32,
    pad: f32,
    above: bool,
    frost: f32,
    env: f32,
) -> El {
    let (w, h) = (panel.width(), panel.height());
    let lens = lens::glass_surface(frost, env)
        .absolute(pad, pad)
        .w(w)
        .h(h)
        .radius(radius)
        .transition(Transition::none());
    let sample = el()
        .absolute(-pad, -pad)
        .w(w + 2.0 * pad)
        .h(h + 2.0 * pad)
        .radius(radius + pad)
        .clip_rounded(radius + pad)
        .transition(Transition::none())
        .pixels_fit(backdrop, SurfaceFit::Fill)
        .surface_unscaled(true)
        .surface_anchor(Align::Start, if above { Align::End } else { Align::Start })
        .child(lens);
    el().key("candidate-glass")
        .absolute(panel.left, panel.top)
        .w(w)
        .h(h)
        .radius(radius)
        .clip_rounded(radius)
        .transition(Transition::offset(0.0, 6.0).combined(Transition::opacity()))
        .motion(motion::SETTLE)
        .child(sample)
}

/// 面板外壳:真玻璃只裁内容不画底,黑瓷画不透明石墨胎体与极轻釉面,
/// 其它/兜底路径画实底系统色。
pub fn shell(
    frame: El,
    radius: f32,
    scale: f32,
    look: &Look,
    material: UiMaterial,
    glass: bool,
) -> El {
    let mut body = if glass && matches!(material, UiMaterial::Glass) {
        frame.radius(radius).clip_rounded(radius)
    } else {
        frame
            .radius(radius)
            .continuous_corners()
            .clip_rounded(radius)
    };
    match (material, glass) {
        (UiMaterial::Glass, true) => {}
        (UiMaterial::Ceramic, _) if !look.high_contrast => {
            body = ceramic_fill(body, look.palette, scale, look.panel_size);
        }
        _ => {
            body = body
                .fill(rgb(look.palette.bg))
                .border(1.0 * scale, rgb(look.palette.border));
        }
    }
    body
}

/// 候选窗、工具栏与预览共用同一片黑瓷表面。
pub fn ceramic_fill(face: El, palette: &Palette, stroke: f32, (width, height): (f32, f32)) -> El {
    face.fill(rgb(palette.bg))
        .radial_gradient(
            [0.5, 0.0],
            [width, height],
            [(0.0, rgb(palette.surface_alt)), (1.0, rgb(palette.bg))],
        )
        .border_gradient(stroke, rgb(palette.border_strong), rgb(palette.border))
}

/// 同槽换字:旧字淡出、新字淡入,各带一点柔焦,原地换,不缩放。
///
/// `1.0` pt 是只够柔化笔画边缘的微柔焦,落在 `Effect::kit_rules` 规定的
/// 模糊 sigma ≤ 4 pt 里;不用缩放,字就不会先向内挤再胀开。弹簧用
/// `motion::pair::SNAP` (小控件 0.25s 进入 / 0.20s 退出),不另造时长。
/// 格子和选中胶囊仍走 SETTLE,所以蓝底贴着字宽一起伸缩。减动效时
/// Rune 把模糊收成瞬时;关闭特效的提交不标 animated,字就当帧换上。
pub fn word_swap() -> Transition {
    Transition::blur(1.0).springs(motion::pair::SNAP)
}

/// 一条带序号的候选行文字。调用方拥有外壳 key、事件与命中;这里只放
/// 共享的序号、正文与 hint 墨迹,不复制另一套排版规则。
pub struct IndexedCell<'a, 'l> {
    pub metrics: &'a Metrics,
    pub look: &'a Look<'l>,
    pub item: &'a Item,
    pub rect: Rect,
    pub index: usize,
    pub word_key: String,
    pub shown: String,
    pub shown_width: f32,
    pub strip: bool,
    pub hide_selected_index: bool,
}

pub fn indexed_cell(frame: El, cell: IndexedCell<'_, '_>) -> El {
    let IndexedCell {
        metrics,
        look,
        item,
        rect,
        index,
        word_key,
        shown,
        shown_width,
        strip,
        hide_selected_index,
    } = cell;
    let scale = metrics.scale();
    let index_ink = look.word_ink(item.selected, true);
    let mut cell = frame
        .child(
            text(format!("{}", index + 1))
                .absolute(
                    panel::ITEM_PAD * scale,
                    panel::ink_y(rect.height(), metrics.small),
                )
                .w(20.0 * scale)
                .key("index")
                .transition(Transition::none())
                .opacity(if hide_selected_index && item.selected {
                    0.0
                } else {
                    1.0
                })
                .font(TextStyle::new(metrics.small, 400.0))
                .color(index_ink)
                .a11y_hidden(),
        )
        .child(
            text(shown)
                .absolute(
                    panel::TEXT_X * scale,
                    panel::ink_y(rect.height(), metrics.text),
                )
                .key(word_key)
                .transition(word_swap())
                .font(TextStyle::new(metrics.text, 400.0))
                .color(look.word_ink(item.selected, false))
                .a11y_hidden(),
        );
    if !strip && !item.hint.is_empty() {
        let hint_x = panel::TEXT_X * scale + shown_width + 4.0 * scale;
        cell = cell.child(
            text(item.hint.clone())
                .absolute(hint_x, panel::ink_y(rect.height(), metrics.small))
                .w(100.0 * scale)
                .key("hint")
                .transition(Transition::none())
                .font(TextStyle::new(metrics.small, 400.0))
                .color(look.word_ink(item.selected, true)),
        );
    }
    cell
}

/// 两条固定中心的圆端胶囊臂:V 经水平连续折成 ^。只画不点。
pub fn chevron_arms(
    mut layer: El,
    cap: Rect,
    scale: f32,
    expanded: bool,
    anim: bool,
    color: Color,
) -> El {
    let [a, b, c] = panel::chevron_points_turn(cap, 0.0, scale);
    let width = 1.6 * scale;
    for (key, p, q) in [("chev-left", a, b), ("chev-right", b, c)] {
        let dx = q.x - p.x;
        let dy = q.y - p.y;
        let len = dx.hypot(dy);
        let cx = (p.x + q.x) * 0.5;
        let cy = (p.y + q.y) * 0.5;
        let tilt = dy.atan2(dx);
        let arm = el()
            .key(key)
            .absolute(cx - len / 2.0, cy - width / 2.0)
            .w(len)
            .h(width)
            .radius(width / 2.0)
            .fill(color)
            .rotate(if expanded { -tilt } else { tilt })
            .transition(Transition::none())
            .a11y_hidden();
        let arm = if anim {
            arm.animated_changes().rotate_motion(motion::SETTLE)
        } else {
            arm.instant_changes()
        };
        layer = layer.child(arm);
    }
    layer
}

/// 共享选中胶囊面。实心主题色与原生描边覆盖两种材质。
pub fn selected_face(rect: Rect, scale: f32, look: &Look) -> El {
    crate::capsule::selection_capsule(rect, scale, look.selected_fill, look.high_contrast)
}

/// 当前选中槽的矩形;真实窗命中/运动与只读预览共用同一份 panel 计算。
pub fn selected_rect(
    spec: &panel::PanelSpec,
    metrics: &Metrics,
    measure: &dyn Measure,
) -> Option<Rect> {
    let cells = panel::item_rects(spec, metrics, measure);
    spec.items
        .iter()
        .zip(cells)
        .find(|(item, _)| item.selected)
        .map(|(_, rect)| rect)
}

/// 条/竖排候选行迭代:排版、截断与墨迹共享;宿主只提供带事件/key 的
/// 透明行框与字的持久 key。
pub fn item_rows(
    mut flow: El,
    spec: &panel::PanelSpec,
    metrics: &Metrics,
    measure: &dyn Measure,
    look: &Look,
    hide_selected_index: bool,
    mut host: impl FnMut(usize, &Item, Rect) -> (El, String),
) -> El {
    for (index, (item, rect)) in spec
        .items
        .iter()
        .zip(panel::item_rects(spec, metrics, measure))
        .enumerate()
    {
        let (frame, word_key) = host(index, item, rect);
        let budget = panel::item_text_budget(spec, item, rect, metrics, measure);
        let shown = panel::ellipsize(&item.text, budget, metrics.text, measure);
        let shown_width = if !spec.is_strip() && !item.hint.is_empty() {
            measure.width(&shown, metrics.text)
        } else {
            0.0
        };
        flow = flow.child(indexed_cell(
            frame,
            IndexedCell {
                metrics,
                look,
                item,
                rect,
                index,
                word_key,
                shown,
                shown_width,
                strip: spec.is_strip(),
                hide_selected_index,
            },
        ));
    }
    flow
}
