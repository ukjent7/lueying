//! 设置页候选预览的共享面板场景。这里只描述与排版/绘制;GPU 子场景
//!  compositor 在 `preview_fx` 中,设置进程不碰真实输入法状态。

use std::cell::RefCell;

use lueying_render::panel::{self, Item, Layout, Measure, Metrics, PanelSpec};
use rune::tok::motion;
use rune::{Color, Cx, El, Pixels, TextStyle, Transition, el};
use rune_text::TextSystem;

use crate::config::{CANDIDATE_SCALE_MAX, PAGE_SIZE_MAX, UiMaterial};

use super::{GlassInk, Look, capture_pad, chevron_arms, lens, palette, rgb, ring_luma, shell};

const MAX_TEXT_WIDTH: f32 = 490.0;
const STAGE_ART_W: u32 = 512;
const STAGE_ART_H: u32 = 256;
pub const STAGE_HEIGHT: f32 = 300.0;

/// 一页设置草稿里会影响候选预览的部分;不含真实组合与任何进程状态。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreviewStyle {
    pub accent: usize,
    pub scale: f32,
    pub width: f32,
    pub vertical: bool,
    pub page_size: usize,
    pub candidates: &'static [&'static str],
    pub material: UiMaterial,
    pub frost: f32,
    pub effects: bool,
    pub transparency: bool,
    pub high_contrast: bool,
    pub reduced_motion: bool,
}

impl PreviewStyle {
    pub(super) fn geometry_changed(&self, other: &Self) -> bool {
        self.vertical != other.vertical
            || self.scale != other.scale
            || if self.vertical {
                self.page_size != other.page_size
            } else {
                self.width != other.width
            }
    }

    pub(super) fn animates(&self) -> bool {
        self.effects && !self.high_contrast && !self.reduced_motion
    }
}
/// 归一化舞台坐标(u,v)的示例背景:深青向暖沙/陶土扫过,斜向窄带
/// 穿过面板上下。同一个函数同时画舞台与面板背板,坐标系只有一份。
fn art_at(u: f32, v: f32) -> [u8; 4] {
    let sweep = (u * 0.72 + v * 0.52).clamp(0.0, 1.0);
    let teal = [18.0, 78.0, 84.0];
    let sand = [203.0, 154.0, 103.0];
    let mut rgb = [0.0; 3];
    for i in 0..3 {
        rgb[i] = teal[i] + (sand[i] - teal[i]) * sweep;
    }
    let band = ((u * 1.9 - v * 0.82 + 0.13) * 5.0).fract();
    let narrow = 1.0 - ((band - 0.5).abs() / 0.10).clamp(0.0, 1.0);
    if narrow > 0.0 {
        let terra = [164.0, 82.0, 61.0];
        let k = narrow * narrow * 0.38;
        for i in 0..3 {
            rgb[i] = rgb[i] * (1.0 - k) + terra[i] * k;
        }
    }
    [
        rgb[0].round() as u8,
        rgb[1].round() as u8,
        rgb[2].round() as u8,
        255,
    ]
}

fn art_buffer(w: u32, h: u32, mut at: impl FnMut(f32, f32) -> [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h {
        for x in 0..w {
            out.extend_from_slice(&at(x as f32 / w.max(1) as f32, y as f32 / h.max(1) as f32));
        }
    }
    out
}

/// 设置页舞台用的一张归一化示例背景。调用方用 Fill 拉到槽位大小;
/// 子场景背板按同一归一化坐标取样。
fn stage_art() -> Pixels {
    thread_local! {
        static ART: std::cell::OnceCell<Pixels> = const { std::cell::OnceCell::new() };
    }
    ART.with(|slot| {
        slot.get_or_init(|| {
            let pixels = Pixels::new();
            pixels.set(
                STAGE_ART_W,
                STAGE_ART_H,
                art_buffer(STAGE_ART_W, STAGE_ART_H, art_at),
            );
            pixels
        })
        .clone()
    })
}

#[derive(Clone, Copy)]
struct MeasureText;

thread_local! {
    static PREVIEW_MEASURE: RefCell<TextSystem> = RefCell::new(TextSystem::new(
        &[],
        ("Noto Sans SC", "Noto Sans SC"),
    ));
}

impl Measure for MeasureText {
    fn width(&self, text: &str, size: f32) -> f32 {
        PREVIEW_MEASURE.with(|measure| {
            measure
                .borrow_mut()
                .measure(text, TextStyle::new(size, 400.0), 4.0)
                .0
        })
    }
}

fn measure_spec(
    style: &PreviewStyle,
    metrics: &Metrics,
    measure: &dyn Measure,
) -> (PanelSpec, f32, f32) {
    let mut spec = PanelSpec {
        width: style.width * metrics.scale(),
        max_text_width: MAX_TEXT_WIDTH * metrics.scale(),
        expand: false,
        items: Vec::new(),
        grid: Vec::new(),
        scroll: None,
        layout: if style.vertical {
            Layout::Column
        } else {
            Layout::Wrap
        },
    };
    let highlight = if style.candidates.len() > 1 { 1 } else { 0 };
    if style.vertical {
        spec.items = style
            .candidates
            .iter()
            .take(style.page_size.min(PAGE_SIZE_MAX))
            .enumerate()
            .map(|(index, text)| Item {
                text: (*text).to_string(),
                hint: String::new(),
                selected: index == highlight,
            })
            .collect();
        spec.width = panel::measure_items_width(
            style.candidates.iter().map(|text| (*text, "")),
            metrics,
            measure,
        );
    } else {
        // 用 100% 的候选度量决定条数，缩放只改变几何，不挤掉候选。
        let standard = Metrics::standard();
        let cap = panel::strip_capacity_for_width(
            style
                .candidates
                .iter()
                .map(|text| measure.width(text, standard.text)),
            &standard,
            style.width,
        );
        spec.items = style
            .candidates
            .iter()
            .take(cap.max(1))
            .enumerate()
            .map(|(index, text)| Item {
                text: (*text).to_string(),
                hint: String::new(),
                selected: index == highlight,
            })
            .collect();
    }
    spec.width = panel::panel_width(&spec, metrics, measure);
    let width = spec.width;
    let height = panel::panel_height(&spec, metrics, measure);
    (spec, width, height)
}

/// 静态、只读的真实候选面板场景。GPU compositor 在同一个实例上按
/// 槽位尺寸/草稿重配;它没有事件、IPC、抓屏或配置访问。
pub struct PanelPreview {
    pub style: PreviewStyle,
    pub spec: PanelSpec,
    pub metrics: Metrics,
    pub panel_size: (f32, f32),
    pub origin: (f32, f32),
    pub zoom: f32,
    pub radius: f32,
    pub dpi: f32,
    pub palette: lueying_render::panel::Palette,
    pub selected_fill: Color,
    pub selected_ink: Color,
    pub glass_ink: GlassInk,
    pub glass_env: f32,
    pub glass: bool,
    slot: (f32, f32),
    art_raw: Vec<u8>,
    art_size: (u32, u32),
    measure: MeasureText,
}

impl PanelPreview {
    pub fn new(style: PreviewStyle, slot: (f32, f32), dpi: f32) -> Self {
        let palette = palette(style.material, style.accent, None, style.high_contrast);
        let (selected_fill, selected_ink) = if style.high_contrast {
            (rgb(palette.selected_bg), rgb(palette.selected_text))
        } else {
            crate::theme::capsule_colors(palette.accent)
        };
        let mut preview = Self {
            style,
            spec: PanelSpec {
                width: 0.0,
                max_text_width: MAX_TEXT_WIDTH,
                expand: false,
                items: Vec::new(),
                grid: Vec::new(),
                scroll: None,
                layout: Layout::Wrap,
            },
            metrics: Metrics::standard(),
            panel_size: (0.0, 0.0),
            origin: (0.0, 0.0),
            zoom: 1.0,
            radius: 0.0,
            dpi,
            palette,
            selected_fill,
            selected_ink,
            glass_ink: GlassInk::default(),
            glass_env: 0.5,
            glass: false,
            slot,
            art_raw: Vec::new(),
            art_size: (0, 0),
            measure: MeasureText,
        };
        preview.reconfigure(style, slot, dpi);
        preview
    }

    /// 在同一个场景状态上应用草稿/尺寸变化。排版测量器、玻璃墨色
    /// 滞回状态与 Pixels 身份都保留, keyed 图像节点不因滑杆输入重挂。
    pub fn reconfigure(&mut self, style: PreviewStyle, slot: (f32, f32), dpi: f32) {
        let measure = self.measure;
        let margin = 18.0;
        // 用当前排版的最大尺寸适配舞台，与滑杆值无关。小窗里的横排
        // 可以用足预览宽度；竖排留出完整的九行。
        let max_width = panel::PANEL_WIDTH_MAX * CANDIDATE_SCALE_MAX;
        let max_rows = if style.vertical { PAGE_SIZE_MAX } else { 1 };
        let max_height = panel::rows_height(max_rows, &Metrics::scaled(CANDIDATE_SCALE_MAX));
        let fit = ((slot.0 - margin * 2.0).max(1.0) / max_width)
            .min((slot.1 - margin * 2.0).max(1.0) / max_height)
            .min(1.0);
        // Rune 等比变换整个面板，文字也能随外壳连续缩放。
        let zoom = fit * style.scale;
        let metrics = Metrics::standard();
        let (spec, width, height) = measure_spec(&style, &metrics, &measure);
        let origin = ((slot.0 - width) * 0.5, (slot.1 - height) * 0.5);
        let scale = metrics.scale();
        let radius = panel::surface_radius(spec.is_strip(), width, height, scale);
        let palette = palette(style.material, style.accent, None, style.high_contrast);
        let (selected_fill, selected_ink) = if style.high_contrast {
            (rgb(palette.selected_bg), rgb(palette.selected_text))
        } else {
            crate::theme::capsule_colors(palette.accent)
        };
        let glass = matches!(style.material, UiMaterial::Glass)
            && style.effects
            && style.transparency
            && !style.high_contrast;
        let dpi = dpi.max(0.25);
        let pad = capture_pad(dpi) as f32 / dpi;
        let mut glass_env = 0.5;
        if glass {
            let pad_px = (pad * dpi).ceil() as i32;
            let scaled_w = width * zoom;
            let scaled_h = height * zoom;
            let rw = ((scaled_w + 2.0 * pad) * dpi).ceil().max(1.0) as u32;
            let rh = ((scaled_h + 2.0 * pad) * dpi).ceil().max(1.0) as u32;
            let reuse = self.glass
                && self.origin == origin
                && self.zoom == zoom
                && self.slot == slot
                && self.dpi == dpi
                && self.art_size == (rw, rh)
                && !self.art_raw.is_empty();
            if !reuse {
                self.art_raw.clear();
                let x0 = (slot.0 - scaled_w) * 0.5 - pad;
                let y0 = (slot.1 - scaled_h) * 0.5 - pad;
                for y in 0..rh {
                    for x in 0..rw {
                        let gx = x0 + x as f32 / dpi;
                        let gy = y0 + y as f32 / dpi;
                        self.art_raw.extend_from_slice(&art_at(
                            (gx / slot.0.max(1.0)).clamp(0.0, 1.0),
                            (gy / slot.1.max(1.0)).clamp(0.0, 1.0),
                        ));
                    }
                }
                self.art_size = (rw, rh);
            }
            self.glass_ink.update(
                &self.art_raw,
                (rw, rh),
                (
                    pad_px,
                    pad_px,
                    (scaled_w * dpi).round() as i32,
                    (scaled_h * dpi).round() as i32,
                ),
                style.frost,
            );
            glass_env = ring_luma(&self.art_raw, rw, rh, pad_px);
        }
        self.style = style;
        self.slot = slot;
        self.spec = spec;
        self.metrics = metrics;
        self.zoom = zoom;
        self.panel_size = (width, height);
        self.origin = origin;
        self.radius = radius;
        self.dpi = dpi;
        self.palette = palette;
        self.selected_fill = selected_fill;
        self.selected_ink = selected_ink;
        self.glass_env = glass_env;
        self.glass = glass;
    }
}

impl Measure for PanelPreview {
    fn width(&self, text: &str, size: f32) -> f32 {
        self.measure.width(text, size)
    }
}

/// 真实候选面板只读视图:生产同款的玻璃 optics/壳、候选行墨色、
/// 选中胶囊与条尾双臂箭头;没有任何 press/hover handler。
pub fn panel_preview_view(s: &PanelPreview, cx: &mut Cx<PanelPreview>) -> El {
    cx.reduced_motion(!s.style.animates());
    let scale = s.metrics.scale();
    let look = Look {
        palette: &s.palette,
        selected_fill: s.selected_fill,
        selected_ink: s.selected_ink,
        high_contrast: s.style.high_contrast,
        glass_ink: s.glass.then_some(&s.glass_ink),
        panel_size: s.panel_size,
    };
    let mut root = el().w_full().h_full();
    if !s.style.high_contrast {
        root = root.child(
            el().key("preview-art")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .pixels_fit(&stage_art(), rune::SurfaceFit::Fill),
        );
    }
    let mut panel = el()
        .key("candidate-preview-panel")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .scale(s.zoom)
        .scale_motion(motion::SETTLE);
    if s.glass {
        panel = panel.child(
            lens::glass_surface(s.style.frost, s.glass_env)
                .key("preview-glass")
                .absolute(s.origin.0, s.origin.1)
                .w(s.panel_size.0)
                .h(s.panel_size.1)
                .radius(s.radius)
                .motion(motion::SETTLE),
        );
    }
    let mut content = el()
        .key("preview-rows")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full();
    if let Some(rect) = super::selected_rect(&s.spec, &s.metrics, s) {
        content = content.child(
            super::selected_face(rect, scale, &look)
                .key("preview-selection")
                .motion(motion::SETTLE),
        );
    }
    content = super::item_rows(
        content,
        &s.spec,
        &s.metrics,
        s,
        &look,
        false,
        |index, item, rect| {
            (
                el().absolute(rect.left, rect.top)
                    .w(rect.width())
                    .h(rect.height())
                    .radius(rect.height() * 0.5)
                    .role("text")
                    .label(item.text.clone())
                    .key(format!("preview-cell-{index}"))
                    .motion(motion::SETTLE)
                    .transition(Transition::opacity()),
                format!("preview-word-{index}"),
            )
        },
    );
    if s.spec.is_strip()
        && let Some(cap) = panel::chevron_rect(&s.spec, &s.metrics, s)
    {
        content = chevron_arms(content, cap, scale, false, false, look.control_ink(cap));
    }
    let frame = el()
        .key("preview-shell")
        .absolute(s.origin.0, s.origin.1)
        .w(s.panel_size.0)
        .h(s.panel_size.1)
        .motion(motion::SETTLE)
        .child(content);
    root.child(panel.child(shell(
        frame,
        s.radius,
        scale,
        &look,
        s.style.material,
        s.glass,
    )))
}
