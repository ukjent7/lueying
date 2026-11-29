//! 设置页候选预览的共享面板场景。这里只描述与排版/绘制;GPU 子场景
//!  compositor 在 `preview_fx` 中,设置进程不碰真实输入法状态。

use std::cell::RefCell;

use lueying_render::panel::{self, Item, Layout, Measure, Metrics, PanelSpec, Rect};
use rune::{Color, Cx, El, Pixels, TextStyle, el};
use rune_text::TextSystem;

use crate::config::UiMaterial;

use super::{GlassInk, Look, capture_pad, chevron_arms, optics, palette, rgb, ring_luma, shell};

const MAX_TEXT_WIDTH: f32 = 490.0;
const STAGE_ART_W: u32 = 512;
const STAGE_ART_H: u32 = 256;

/// 一页设置草稿里会影响候选预览的部分;不含真实组合与任何进程状态。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreviewStyle {
    pub accent: usize,
    pub font_scale: f32,
    pub vertical: bool,
    pub page_size: usize,
    pub candidates: &'static [&'static str],
    pub material: UiMaterial,
    pub frost: f32,
    pub effects: bool,
    pub transparency: bool,
    pub high_contrast: bool,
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
pub fn stage_art() -> Pixels {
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
        width: 0.0,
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
            .take(style.page_size.clamp(1, 9))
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
        let cap = panel::strip_capacity(
            style
                .candidates
                .iter()
                .map(|text| measure.width(text, metrics.text)),
            metrics,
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
    pub radius: f32,
    pub pad: f32,
    pub dpi: f32,
    pub palette: lueying_render::panel::Palette,
    pub selected_fill: Color,
    pub selected_ink: Color,
    pub glass_ink: GlassInk,
    pub glass_env: f32,
    pub backdrop: Pixels,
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
            metrics: Metrics::scaled(style.font_scale),
            panel_size: (0.0, 0.0),
            origin: (0.0, 0.0),
            radius: 0.0,
            pad: 0.0,
            dpi,
            palette,
            selected_fill,
            selected_ink,
            glass_ink: GlassInk::default(),
            glass_env: 0.5,
            backdrop: Pixels::new(),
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
        let first_metrics = Metrics::scaled(style.font_scale);
        let (_, natural_w, natural_h) = measure_spec(&style, &first_metrics, &measure);
        let margin = 18.0;
        let fit = ((slot.0 - margin * 2.0) / natural_w.max(1.0))
            .min((slot.1 - margin * 2.0) / natural_h.max(1.0))
            .min(1.0)
            .clamp(0.32, 1.0);
        let metrics = Metrics::scaled(style.font_scale * fit);
        let (spec, width, height) = measure_spec(&style, &metrics, &measure);
        let origin = (
            ((slot.0 - width) * 0.5).max(margin.min(slot.0 * 0.5)),
            ((slot.1 - height) * 0.5).max(margin.min(slot.1 * 0.5)),
        );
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
            let rw = ((width + 2.0 * pad) * dpi).ceil().max(1.0) as u32;
            let rh = ((height + 2.0 * pad) * dpi).ceil().max(1.0) as u32;
            let mut shape = style;
            shape.frost = self.style.frost;
            let reuse = self.glass
                && self.style == shape
                && self.slot == slot
                && self.dpi == dpi
                && self.art_size == (rw, rh)
                && !self.art_raw.is_empty();
            if !reuse {
                let mut raw = Vec::with_capacity(rw as usize * rh as usize * 4);
                for y in 0..rh {
                    for x in 0..rw {
                        let gx = origin.0 - pad + x as f32 / dpi;
                        let gy = origin.1 - pad + y as f32 / dpi;
                        raw.extend_from_slice(&art_at(
                            (gx / slot.0.max(1.0)).clamp(0.0, 1.0),
                            (gy / slot.1.max(1.0)).clamp(0.0, 1.0),
                        ));
                    }
                }
                self.backdrop.set(rw, rh, raw.clone());
                self.art_raw = raw;
                self.art_size = (rw, rh);
            }
            self.glass_ink.update(
                &self.art_raw,
                (rw, rh),
                (
                    pad_px,
                    pad_px,
                    (width * dpi).round() as i32,
                    (height * dpi).round() as i32,
                ),
                style.frost,
            );
            glass_env = ring_luma(&self.art_raw, rw, rh, pad_px);
        }
        self.style = style;
        self.slot = slot;
        self.spec = spec;
        self.metrics = metrics;
        self.panel_size = (width, height);
        self.origin = origin;
        self.radius = radius;
        self.pad = pad;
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
pub fn panel_preview_view(s: &PanelPreview, _cx: &mut Cx<PanelPreview>) -> El {
    let scale = s.metrics.scale();
    let look = Look {
        palette: &s.palette,
        selected_fill: s.selected_fill,
        selected_ink: s.selected_ink,
        high_contrast: s.style.high_contrast,
        glass_ink: s.glass.then_some(&s.glass_ink),
        panel_size: s.panel_size,
    };
    let panel_rect = Rect::from_xywh(s.origin.0, s.origin.1, s.panel_size.0, s.panel_size.1);
    let mut root = el().w_full().h_full().key("candidate-preview-panel");
    if s.glass {
        root = root.child(optics(
            &s.backdrop,
            panel_rect,
            s.radius,
            s.pad,
            false,
            s.style.frost,
            s.glass_env,
        ));
    }
    let mut content = el().absolute(0.0, 0.0).w(s.panel_size.0).h(s.panel_size.1);
    if let Some(rect) = super::selected_rect(&s.spec, &s.metrics, s) {
        content = content.child(
            super::selected_face(rect, scale, &look, s.style.material).key("preview-selection"),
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
                    .transition(rune::Transition::none()),
                format!("preview-word-{index}"),
            )
        },
    );
    if s.spec.is_strip()
        && let Some(cap) = panel::chevron_rect(&s.spec, &s.metrics, s)
    {
        content = chevron_arms(
            content,
            cap,
            scale,
            false,
            false,
            rgb(if s.style.high_contrast {
                s.palette.text
            } else {
                s.palette.text_secondary
            }),
        );
    }
    let frame = el()
        .absolute(s.origin.0, s.origin.1)
        .w(s.panel_size.0)
        .h(s.panel_size.1)
        .child(content);
    root.child(shell(
        frame,
        s.radius,
        scale,
        &look,
        s.style.material,
        s.glass,
    ))
}
