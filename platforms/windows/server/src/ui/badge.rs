//! 中英、全半与标点切换的短暂反馈。透明、无焦点的 Rune 浮层。

use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lueying_render::{badge, panel};
use lueying_server::theme;
use rune::{
    Curve, Cx, Easing, El, KeyPolicy, OverlayHandle, OverlayInput, OverlayOptions, OverlaySpec,
    TextStyle, Transition, Tx, el, text,
};
use rune_motion::Animated;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUITHREADINFO, GetAncestor, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect,
    GetWindowThreadProcessId,
};

use crate::imp::{ModeHud, State};
use crate::ui::place;

const HOLD: Duration = Duration::from_millis(600);
const EXIT: Duration = Duration::from_millis(300);
const HALF_TURN: Duration = Duration::from_millis(EXIT.as_millis() as u64 / 2);
const CENTER_SCALE: f32 = 2.0;
const CENTER_FILL: f32 = 0.76;
const CARET_FILL: f32 = 0.94;
const CARD_BORDER: f32 = 1.0;

type Rect = (i32, i32, i32, i32);
static HANDLE: OnceLock<OverlayHandle<BadgeHud>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Caret,
    Center,
}

impl Style {
    fn scale(self) -> f32 {
        match self {
            Self::Caret => 1.0,
            Self::Center => CENTER_SCALE,
        }
    }

    fn size(self) -> (f32, f32) {
        let scale = self.scale();
        (badge::WIDTH * scale, badge::HEIGHT * scale)
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    foreground: usize,
    focus: usize,
    deadline: f64,
    label: &'static str,
}

struct Card {
    labels: [&'static str; 2],
    rotation: Animated<f32>,
}

impl Card {
    fn new(label: &'static str, effects: bool, now: f64) -> Self {
        let mut rotation = Animated::new(if effects { FRAC_PI_4 } else { 0.0 });
        rotation.animate_to(
            0.0,
            Curve::tween(HALF_TURN.as_secs_f32(), Easing::EASE_OUT),
            now,
        );
        Self {
            labels: [label; 2],
            rotation,
        }
    }

    fn turn_to(&mut self, label: &'static str, now: f64) {
        let visible = Self::side(self.rotation.sample(now));
        let target = if self.labels[visible] == label {
            visible
        } else {
            1 - visible
        };
        self.labels[target] = label;
        self.rotation.animate_to(
            target as f32 * PI,
            Curve::tween_proportional((2 * HALF_TURN).as_secs_f32(), Easing::EASE_IN_OUT),
            now,
        );
    }

    fn side(angle: f32) -> usize {
        usize::from(angle >= FRAC_PI_2)
    }

    fn face(&self, angle: f32) -> (&'static str, f32) {
        let side = Self::side(angle);
        // 转过中线后展示反面自己的正向字形。
        (self.labels[side], angle - side as f32 * PI)
    }
}

pub(super) struct BadgeHud {
    state: Arc<State>,
    serial: u64,
    anchor: Option<Anchor>,
    resolved: Option<(&'static str, Option<Rect>)>,
    style: Style,
    card: Option<Card>,
    opacity: Animated<f32>,
    frame_at: f64,
    shown_at: Option<f64>,
    appearance: theme::Appearance,
    accent: usize,
    transparency: bool,
    effects: bool,
}

impl BadgeHud {
    fn new(state: Arc<State>) -> Self {
        Self {
            state,
            serial: 0,
            anchor: None,
            resolved: None,
            style: Style::Caret,
            card: None,
            opacity: Animated::new(0.0),
            frame_at: 0.0,
            shown_at: None,
            appearance: theme::Appearance::of_system(),
            accent: 0,
            transparency: true,
            effects: true,
        }
    }

    fn present(&mut self, label: &'static str, now: f64, tx: &mut Tx) {
        self.appearance = theme::Appearance::of_system();
        self.accent = place::ui_options(&self.state).2;
        self.transparency = theme::transparency_enabled();
        self.effects = theme::client_area_animation()
            && self
                .state
                .config
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .effects
            && self.appearance != theme::Appearance::HighContrast;
        self.show_face(label, now, tx);
    }

    fn show_face(&mut self, label: &'static str, now: f64, tx: &mut Tx) {
        self.frame_at = now;
        self.shown_at = Some(now);
        if !self.effects {
            self.card = Some(Card::new(label, false, now));
            self.opacity.set(1.0);
            tx.instant();
            return;
        }
        if let Some(card) = &mut self.card {
            card.turn_to(label, now);
        } else {
            self.card = Some(Card::new(label, true, now));
        }
        self.opacity.animate_to(
            1.0,
            Curve::tween(HALF_TURN.as_secs_f32(), Easing::EASE_OUT),
            now,
        );
    }

    fn step(&mut self, now: f64, tx: &mut Tx) -> bool {
        let Some(at) = self.shown_at else {
            return false;
        };
        let fade_at = at + HOLD.as_secs_f64();
        let end = if self.effects {
            at + (HOLD + EXIT).as_secs_f64()
        } else {
            fade_at
        };
        if now >= end {
            self.hide();
            return true;
        }
        if now >= fade_at {
            self.opacity.animate_to(
                0.0,
                Curve::tween(EXIT.as_secs_f32(), Easing::EASE_IN_OUT),
                fade_at,
            );
        } else {
            tx.wake_at(fade_at);
        }
        let settles_at = self
            .card
            .as_ref()
            .map_or(f64::NEG_INFINITY, |card| card.rotation.settle_time())
            .max(self.opacity.settle_time());
        if now < settles_at {
            tx.wake_after(Duration::ZERO);
        }
        let changed = self.frame_at < settles_at;
        self.frame_at = now;
        changed
    }

    fn hide(&mut self) {
        self.shown_at = None;
        self.card = None;
        self.opacity.set(0.0);
        if let Some(handle) = HANDLE.get() {
            handle.hide();
        }
    }
}

fn foreground() -> usize {
    unsafe { GetForegroundWindow() }.0 as usize
}

fn hwnd(value: usize) -> HWND {
    HWND(value as *mut _)
}

fn window_rect(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    Some(rect)
}

fn gui_info(window: HWND) -> Option<(u32, GUITHREADINFO)> {
    let mut pid = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if thread == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some((pid, info))
}

fn native_caret(info: &GUITHREADINFO) -> Option<Rect> {
    let caret = info.hwndCaret;
    if caret.is_invalid()
        || info.hwndFocus.is_invalid()
        || unsafe { GetAncestor(caret, GA_ROOT) } != unsafe { GetAncestor(info.hwndFocus, GA_ROOT) }
    {
        return None;
    }
    let mut start = POINT {
        x: info.rcCaret.left,
        y: info.rcCaret.top,
    };
    let mut end = POINT {
        x: info.rcCaret.right,
        y: info.rcCaret.bottom,
    };
    if unsafe { ClientToScreen(caret, &mut start) }.as_bool()
        && unsafe { ClientToScreen(caret, &mut end) }.as_bool()
    {
        Some((start.x, start.y, end.x, end.y))
    } else {
        None
    }
}

/// 光标下缘可以超出控件 4px，与 `uia::inside` 给字体下沉留的余量相同。
const CARET_SLACK: i32 = 4;

fn caret_shape((l, t, r, b): Rect) -> bool {
    let width = i64::from(r) - i64::from(l);
    let height = i64::from(b) - i64::from(t);
    height > 0 && width >= 0 && width <= height * 2
}

fn usable_caret(rect: Rect, bounds: RECT) -> bool {
    let (l, t, r, b) = rect;
    caret_shape(rect)
        && l >= bounds.left - CARET_SLACK
        && r <= bounds.right + CARET_SLACK
        && t >= bounds.top - CARET_SLACK
        && b <= bounds.bottom + CARET_SLACK
}

fn root_hwnd(focus: HWND, foreground: HWND) -> HWND {
    if focus.is_invalid() {
        return foreground;
    }
    let root = unsafe { GetAncestor(focus, GA_ROOT) };
    if root.is_invalid() { foreground } else { root }
}

/// 前台窗口的外框。UIA 已经核对过焦点元素，这里只拒绝跑出这个窗口的矩形。
fn host_bounds(focus: HWND, foreground: HWND) -> Option<RECT> {
    window_rect(root_hwnd(focus, foreground))
        .or_else(|| window_rect(foreground))
        .or_else(|| window_rect(focus))
}

/// 校验光标确实属于当前前台输入点；跨进程自绘控件用现有 UIA 工作线程查询。
fn start_anchor(s: &mut BadgeHud, hud: ModeHud, now: f64) {
    let window = hwnd(hud.foreground);
    let Some((pid, info)) = gui_info(window) else {
        s.resolved = Some((hud.label, None));
        return;
    };
    let bounds = if info.hwndFocus.is_invalid() {
        None
    } else {
        window_rect(info.hwndFocus)
    };
    let session_pid = (s.state.active.get() >> 32) as u32;
    // 组句光标就是候选窗正在用的那一份。焦点控件的窗口矩形经常包不住它，
    // 再滤掉就会掉到屏幕中间。
    let session_caret = hud
        .caret
        .filter(|_| session_pid == pid)
        .filter(|rect| caret_shape(*rect));
    let caret = session_caret.or_else(|| {
        native_caret(&info).filter(|rect| bounds.is_some_and(|bounds| usable_caret(*rect, bounds)))
    });
    // 没有 Win32 光标时也要问 UIA。hwndFocus 为空不能直接当「没有光标」。
    if caret.is_some() || pid == std::process::id() {
        s.resolved = Some((hud.label, caret));
        return;
    }
    let anchor = Anchor {
        foreground: hud.foreground,
        focus: info.hwndFocus.0 as usize,
        deadline: now + crate::uia::ANCHOR_WAIT.as_secs_f64(),
        label: hud.label,
    };
    let serial = s.serial;
    let sent = s.state.anchor_tx.as_ref().is_some_and(|worker| {
        worker
            .send(crate::uia::AnchorJob {
                pid,
                hwnd: hud.foreground as u64,
                delay_ms: 0,
                insertion_only: true,
                reply: Box::new(move |rect| {
                    if let Some(handle) = HANDLE.get() {
                        handle.update(move |s: &mut BadgeHud, _| {
                            if s.serial != serial {
                                return;
                            }
                            let waiting = s.anchor.take().is_some();
                            let showing = s.card.is_some();
                            if !waiting && !showing && s.resolved.is_none() {
                                return;
                            }
                            if foreground() != anchor.foreground {
                                return;
                            }
                            if anchor.focus != 0
                                && !gui_info(hwnd(anchor.foreground)).is_some_and(|(_, info)| {
                                    info.hwndFocus.0 as usize == anchor.focus
                                })
                            {
                                return;
                            }
                            let rect = rect.filter(|rect| {
                                host_bounds(hwnd(anchor.focus), hwnd(anchor.foreground))
                                    .is_some_and(|bounds| usable_caret(*rect, bounds))
                            });
                            // 已经按光标摆过就不要被迟到的空结果拉回屏幕中间。
                            if rect.is_none() && !waiting {
                                return;
                            }
                            s.resolved = Some((anchor.label, rect));
                        });
                    }
                }),
            })
            .is_ok()
    });
    if sent {
        s.anchor = Some(anchor);
    } else {
        s.resolved = Some((hud.label, None));
    }
}

fn layout_badge(
    work: RECT,
    dpi: f32,
    style: Style,
    caret: Option<Rect>,
    candidate: Option<Rect>,
) -> Option<Rect> {
    let (w, h) = style.size();
    let w = (w * dpi).round() as i32;
    let h = (h * dpi).round() as i32;
    let center_x = work.left + (work.right - work.left) / 2;
    let x = caret.map_or(center_x, |(l, _, r, _)| l + (r - l) / 2) - w / 2;
    let x = x.clamp(work.left, (work.right - w).max(work.left));
    let y = if let Some((_, top, _, bottom)) = caret {
        let gap = (place::CARET_GAP * dpi).round() as i32;
        let below = bottom + gap;
        let above = top - h - gap;
        let in_work = |y: i32| y >= work.top && y + h <= work.bottom;
        let clear = |y: i32| {
            candidate.is_none_or(|(cx, cy, cw, ch)| {
                x >= cx + cw || x + w <= cx || y >= cy + ch || y + h <= cy
            })
        };
        // 上下都被候选窗挡住时仍留在光标旁，不要改去屏幕中间。
        [below, above]
            .into_iter()
            .find(|y| in_work(*y) && clear(*y))
            .or_else(|| [below, above].into_iter().find(|y| in_work(*y)))
            .unwrap_or_else(|| below.clamp(work.top, (work.bottom - h).max(work.top)))
    } else {
        let y = work.top + (work.bottom - work.top) * 3 / 4 - h / 2;
        y.clamp(work.top, (work.bottom - h).max(work.top))
    };
    Some((x, y, w, h))
}

fn placement(state: &State, window: usize, caret: Option<Rect>) -> Option<(Rect, f32, Style)> {
    let (work, dpi) = place::foreground_work_area(hwnd(window));
    let anchor = caret.map_or(
        (
            work.left + (work.right - work.left) / 2,
            work.top + (work.bottom - work.top) / 2,
        ),
        |(l, t, r, b)| (l + (r - l) / 2, t + (b - t) / 2),
    );
    let host_pid = (state.active.get() >> 32) as u32;
    if place::foreground_fullscreen_at(anchor.0, anchor.1, host_pid) {
        return None;
    }
    if caret.is_some() {
        let work = place::work_area_at(anchor.0, anchor.1);
        let dpi = place::scale_at(anchor.0, anchor.1);
        let candidate = *state
            .candidate_rect
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(rect) = layout_badge(work, dpi, Style::Caret, caret, candidate) {
            return Some((rect, dpi, Style::Caret));
        }
    }
    let rect = layout_badge(work, dpi, Style::Center, None, None)?;
    Some((rect, dpi, Style::Center))
}

pub(super) fn register<T: 'static>(app: &mut rune::App<T>, state: Arc<State>) {
    let overlay = OverlaySpec::new("lueying-mode-hud", Style::Caret.size(), badge_view)
        .options(OverlayOptions {
            keys: KeyPolicy::None,
            input: OverlayInput::None,
            ..Default::default()
        })
        .animate_reveal()
        .release_gpu_when_hidden()
        .poll(badge_poll);
    let _ = HANDLE.set(app.overlay(overlay, BadgeHud::new(state)));
}

pub(super) fn kick() {
    if let Some(handle) = HANDLE.get() {
        handle.update(|_: &mut BadgeHud, _| {});
    }
}

fn badge_poll(s: &mut BadgeHud, now: f64, tx: &mut Tx) -> bool {
    let serial = s.state.hud_serial.load(Ordering::Acquire);
    if serial != s.serial {
        s.serial = serial;
        s.anchor = None;
        s.resolved = None;
        let hud = *s.state.mode_hud.lock().unwrap_or_else(|p| p.into_inner());
        let Some(hud) = hud else {
            s.hide();
            return false;
        };
        if hud.foreground == foreground() {
            start_anchor(s, hud, now);
        }
    }
    if let Some(anchor) = s.anchor {
        if now < anchor.deadline {
            tx.wake_at(anchor.deadline);
        } else {
            s.anchor = None;
            if foreground() == anchor.foreground
                && gui_info(hwnd(anchor.foreground))
                    .is_some_and(|(_, info)| info.hwndFocus.0 as usize == anchor.focus)
            {
                s.resolved = Some((anchor.label, None));
            }
        }
    }
    if let Some((label, caret)) = s.resolved.take()
        && let Some((rect, dpi, style)) = placement(&s.state, foreground(), caret)
    {
        s.style = style;
        s.present(label, now, tx);
        if let Some(handle) = HANDLE.get() {
            handle.set_placement(Some(super::rune::placement_rect(rect, dpi)));
            handle.show();
        }
        s.step(now, tx);
        return true;
    }
    s.step(now, tx)
}

fn badge_view(s: &BadgeHud, cx: &mut Cx<BadgeHud>) -> El {
    let reduced = cx.system_reduced_motion();
    cx.reduced_motion(reduced);
    let Some(card) = &s.card else { return el() };
    let target = card.rotation.target();
    let (face, angle) = card.face(if reduced {
        target
    } else {
        card.rotation.sample(s.frame_at)
    });
    let colors = theme::colors_with(s.appearance, s.accent);
    let (w, h) = s.style.size();
    let radius = (badge::RADIUS * s.style.scale()).min(panel::capsule_radius(w, h));
    let fill = theme::srgb(colors.bg).alpha(
        if s.transparency && s.appearance != theme::Appearance::HighContrast {
            match s.style {
                Style::Caret => CARET_FILL,
                Style::Center => CENTER_FILL,
            }
        } else {
            1.0
        },
    );
    let ink = theme::srgb(colors.text);
    // 牌面沿原地收窄，字随之淡隐。直接画卡片和文字，省掉整卡的中间纹理。
    let width_scale = angle.cos().max(0.0);
    let width = width_scale * w;
    let border = theme::srgb(colors.border);
    let font_size = badge::TEXT_SIZE * s.style.scale();
    let label_space =
        (font_size * face.chars().count() as f32 + 2.0 * CARD_BORDER).min(w - CARD_BORDER);
    let label_opacity = ((width - label_space) / (w - label_space)).clamp(0.0, 1.0);
    let face_plate = if width <= CARD_BORDER {
        // 正对卡边时仍能看见描边的厚度，跨到另一面时不会整张闪空。
        el().size(CARD_BORDER, h)
            .radius(CARD_BORDER / 2.0)
            .fill(border)
    } else {
        super::material::rounded_surface(el().size(width, h).center(), radius)
            .fill(fill)
            .border(CARD_BORDER, border)
            .child(
                el().size(width, h).clip_x().child(
                    el().absolute((width - w) / 2.0, 0.0)
                        .size(w, h)
                        .center()
                        .child(
                            text(face)
                                .font(TextStyle::new(font_size, 600.0))
                                .color(ink)
                                .opacity(label_opacity)
                                .opacity_motion(Curve::Instant)
                                .transition(Transition::none())
                                .a11y_hidden(),
                        ),
                ),
            )
    };
    el().size(w, h)
        .center()
        .key("mode-hud")
        .role("status")
        .label_static(card.labels[Card::side(target)])
        .opacity(s.opacity.sample(s.frame_at))
        .opacity_motion(Curve::Instant)
        .transition(Transition::none())
        .child(
            face_plate
                .key("card")
                .frame_motion(Curve::Instant)
                .transition(Transition::none()),
        )
}

#[cfg(debug_assertions)]
pub(crate) fn snap(scene: &str, output: String, frames: String) -> Result<(), String> {
    fn shot(s: &mut BadgeHud, now: f64, tx: &mut Tx, cues: &[(f64, &'static str)]) -> bool {
        if let Some(&(at, label)) = cues.get(s.serial as usize)
            && now >= at
        {
            s.serial += 1;
            s.show_face(label, now, tx);
            s.step(now, tx);
            return true;
        }
        s.step(now, tx)
    }
    let mut s = BadgeHud::new(crate::imp::visual_state());
    s.style = if scene == "caret" {
        Style::Caret
    } else {
        Style::Center
    };
    s.appearance = if scene == "light" {
        theme::Appearance::Light
    } else {
        theme::Appearance::Dark
    };
    s.effects = scene != "reduced";
    let poll: fn(&mut BadgeHud, f64, &mut Tx) -> bool = match scene {
        "turn" => |s, now, tx| shot(s, now, tx, &[(0.25, "英"), (0.50, "中")]),
        "reverse" => |s, now, tx| shot(s, now, tx, &[(0.25, "英"), (0.50, "中"), (0.60, "英")]),
        _ => |s, now, tx| shot(s, now, tx, &[(0.25, "英")]),
    };
    let spec = rune::AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        poll: Some(poll),
        ..rune::AppSpec::new(
            "Lueying Mode Badge",
            s.style.size(),
            || unreachable!(),
            badge_view,
        )
    };
    let mut args = vec![
        "--strip".into(),
        output,
        "--out".into(),
        frames,
        "--frames".into(),
        "72".into(),
        "--fps".into(),
        "60".into(),
        "--scale".into(),
        "2".into(),
    ];
    if let Ok(trace) = std::env::var("LYMOTIONTRACE") {
        args.extend(["--trace".into(), trace]);
    }
    rune::App::new(spec)
        .window_options(rune::WindowOptions::default().transparent(true))
        .init(move || s)
        .args(args)
        .try_run()
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    #[test]
    fn badge_uses_the_active_work_area_and_avoids_candidates() {
        let work = RECT {
            left: -1920,
            top: 40,
            right: 0,
            bottom: 1120,
        };
        let (x, y, w, h) = layout_badge(work, 1.5, Style::Center, None, None).unwrap();
        assert_eq!((x + w / 2, y + h / 2), (-960, 850));
        let caret = (-960, 500, -958, 524);
        let candidate = (-1000, 530, 400, 50);
        let (_, y, _, h) =
            layout_badge(work, 1.5, Style::Caret, Some(caret), Some(candidate)).unwrap();
        assert!(y + h < caret.1);
        assert!(usable_caret(caret, work));
        assert!(!usable_caret((120, 500, 122, 524), work));
        assert!(!usable_caret((-960, 500, -720, 524), work));
        let tight = RECT {
            left: 0,
            top: 100,
            right: 400,
            bottom: 200,
        };
        assert!(usable_caret((10, 98, 12, 122), tight));
        assert!(!usable_caret((10, 70, 12, 122), tight));
    }

    #[test]
    fn badge_stays_beside_the_caret_when_the_candidate_covers_both_sides() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let caret = (400, 500, 402, 524);
        let candidate = (300, 400, 500, 300);
        let (_, y, _, h) =
            layout_badge(work, 1.0, Style::Caret, Some(caret), Some(candidate)).unwrap();
        let gap = (crate::ui::place::CARET_GAP).round() as i32;
        assert_eq!(y, caret.3 + gap);
        assert!(y + h < 700, "fell through to the screen fallback: {y}");
    }

    #[test]
    fn card_changes_face_at_the_edge_and_reverses_from_the_current_angle() {
        let mut card = Card::new("中", false, 0.0);
        let half = HALF_TURN.as_secs_f64();
        card.turn_to("英", 0.0);
        let turning = card.rotation.sample(half / 2.0);
        assert!(turning > 0.0 && turning < FRAC_PI_2);
        assert_eq!(card.face(turning).0, "中");

        card.turn_to("中", half / 2.0);
        assert!((card.rotation.sample(half / 2.0) - turning).abs() < f32::EPSILON);
        assert_eq!(card.rotation.sample(2.0 * half), 0.0);

        card.turn_to("英", 2.0 * half);
        assert_eq!(card.face(card.rotation.sample(2.5 * half)).0, "中");
        assert_eq!(card.face(card.rotation.sample(3.5 * half)).0, "英");
        assert_eq!(card.face(card.rotation.sample(5.0 * half)), ("英", 0.0));
    }

    #[test]
    fn first_badge_shows_new_label_and_fades_without_cutting_off() {
        let mut badge = BadgeHud::new(crate::imp::visual_state());
        badge.effects = true;
        let mut tx = Tx::default();
        badge.show_face("英", 0.0, &mut tx);
        let card = badge.card.as_ref().unwrap();
        assert_eq!(card.face(card.rotation.sample(0.0)), ("英", FRAC_PI_4));
        assert_eq!(
            card.face(card.rotation.sample(HALF_TURN.as_secs_f64())),
            ("英", 0.0)
        );

        let fade = HOLD.as_secs_f64();
        let end = fade + EXIT.as_secs_f64();
        let mid = f64::midpoint(fade, end);
        assert!(badge.step(mid, &mut tx));
        let alpha = badge.opacity.sample(mid);
        assert!(alpha > 0.0 && alpha < 1.0);
        badge.show_face("中", mid, &mut tx);
        assert!((badge.opacity.sample(mid) - alpha).abs() < f32::EPSILON);
        let new_end = mid + (HOLD + EXIT).as_secs_f64();
        assert!(badge.step(new_end, &mut tx));
        assert!(badge.card.is_none());
        assert_eq!(badge.opacity.sample(new_end), 0.0);
    }
}
