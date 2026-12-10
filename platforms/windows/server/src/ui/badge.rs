//! 中英、全半与标点切换的短暂反馈。透明、无焦点的 Rune 浮层。

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lueying_render::{badge, panel};
use lueying_server::theme;
use rune::{
    Curve, Cx, El, KeyPolicy, OverlayHandle, OverlayInput, OverlayOptions, OverlaySpec, TextStyle,
    Transition, Tx, el, text,
};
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

#[derive(Clone, Copy)]
enum Turn {
    Rest,
    Prepare(&'static str),
    TowardEdge { next: &'static str, at_edge: f64 },
}

pub(super) struct BadgeHud {
    state: Arc<State>,
    serial: u64,
    anchor: Option<Anchor>,
    resolved: Option<(&'static str, Option<Rect>)>,
    style: Style,
    face: Option<&'static str>,
    turn: Turn,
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
            face: None,
            turn: Turn::Rest,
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
        self.shown_at = Some(now);
        self.turn = match (self.effects, self.face, self.turn) {
            (false, _, _) => {
                self.face = Some(label);
                tx.instant();
                Turn::Rest
            }
            (true, None, _) => {
                self.face = Some(previous_face(label));
                Turn::Prepare(label)
            }
            (true, Some(face), _) if face == label => {
                tx.animated();
                Turn::Rest
            }
            (true, _, Turn::TowardEdge { at_edge, .. }) => Turn::TowardEdge {
                next: label,
                at_edge,
            },
            (true, _, _) => Turn::TowardEdge {
                next: label,
                at_edge: now + HALF_TURN.as_secs_f64(),
            },
        };
        if self.effects {
            tx.animated();
        }
    }

    fn step(&mut self, now: f64, tx: &mut Tx) -> bool {
        let Some(at) = self.shown_at else {
            return false;
        };
        if now >= at + (HOLD + EXIT).as_secs_f64() {
            self.shown_at = None;
            self.face = None;
            self.turn = Turn::Rest;
            if let Some(handle) = HANDLE.get() {
                handle.hide();
            }
            return false;
        }
        if now >= at + HOLD.as_secs_f64() {
            tx.wake_at(at + (HOLD + EXIT).as_secs_f64());
            if self.face.take().is_some() {
                self.turn = Turn::Rest;
                tx.animated();
                return true;
            }
            return false;
        }
        tx.wake_at(at + HOLD.as_secs_f64());
        match self.turn {
            Turn::Rest => false,
            Turn::Prepare(next) => {
                self.turn = Turn::TowardEdge {
                    next,
                    at_edge: now + HALF_TURN.as_secs_f64(),
                };
                tx.wake_at(now + HALF_TURN.as_secs_f64());
                tx.animated();
                true
            }
            Turn::TowardEdge { next, at_edge } if now >= at_edge => {
                self.face = Some(next);
                self.turn = Turn::Rest;
                tx.animated();
                true
            }
            Turn::TowardEdge { at_edge, .. } => {
                tx.wake_at(at_edge);
                false
            }
        }
    }
}

fn previous_face(label: &'static str) -> &'static str {
    match label {
        "中" => "英",
        "英" => "中",
        "全" => "半",
        "半" => "全",
        "，。" => ",.",
        ",." => "，。",
        _ => label,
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
    let session_pid = (s.state.active.load(Ordering::Relaxed) >> 32) as u32;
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
                            let showing = s.shown_at.is_some();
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
    let host_pid = (state.active.load(Ordering::Relaxed) >> 32) as u32;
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
        if let Some(hud) = hud.filter(|hud| hud.foreground == foreground()) {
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
        if matches!(s.turn, Turn::Prepare(_)) {
            tx.wake_at(now);
            return true;
        }
        s.step(now, tx);
        return true;
    }
    s.step(now, tx)
}

fn badge_view(s: &BadgeHud, cx: &mut Cx<BadgeHud>) -> El {
    cx.reduced_motion(cx.system_reduced_motion());
    let Some(face) = s.face else { return el() };
    let colors = theme::colors_with(s.appearance, s.accent);
    let (w, h) = s.style.size();
    let closing = matches!(s.turn, Turn::TowardEdge { .. });
    let border = 1.0;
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
    let curve = Curve::ease_in_out(HALF_TURN.as_secs_f32());
    let face_plate = super::material::rounded_surface(
        el().key("card").w(if closing { border } else { w }).h(h),
        radius,
    )
    .frame_motion(curve)
    .fill(fill)
    .border(border, theme::srgb(colors.border))
    .transition(Transition::none());
    let glyph = text(face)
        .key("glyph")
        .font(TextStyle::new(badge::TEXT_SIZE * s.style.scale(), 600.0))
        .color(ink)
        .scale(if closing { 0.0 } else { 1.0 })
        .scale_motion(curve)
        .transition(Transition::none())
        .a11y_hidden();
    el().size(w, h)
        .key("mode-hud")
        .role("status")
        .label_static(face)
        .transition(Transition::opacity())
        .child(
            el().absolute(0.0, 0.0)
                .size(w, h)
                .center()
                .child(face_plate),
        )
        .child(el().absolute(0.0, 0.0).size(w, h).center().child(glyph))
}

#[cfg(debug_assertions)]
pub(crate) fn snap(scene: &str, output: String, frames: String) -> Result<(), String> {
    fn poll(s: &mut BadgeHud, now: f64, tx: &mut Tx) -> bool {
        if s.serial == 0 && now >= 0.25 {
            s.serial = 1;
            s.show_face("英", now, tx);
            if matches!(s.turn, Turn::Prepare(_)) {
                tx.wake_at(now);
            }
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
    fn card_turns_at_the_edge_and_can_reverse_before_changing_face() {
        let mut state = BadgeHud::new(crate::imp::visual_state());
        state.effects = true;
        state.appearance = theme::Appearance::Dark;
        state.face = Some("中");
        let (width, height) = state.style.size();
        let mut rt = rune::Runtime::new(
            state,
            badge_view,
            (width, height),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.update(|s, tx| s.show_face("英", 0.0, tx));
        rt.frame(HALF_TURN.as_secs_f64() / 2.0);
        let [x, _, w, _] = rt.presented("card").unwrap().0;
        assert!(w > 1.0 && w < width, "card width {w}");
        assert!((x + w / 2.0 - width / 2.0).abs() <= 1.0);
        assert_eq!(rt.state.face, Some("中"));
        rt.update(|s, tx| s.show_face("中", HALF_TURN.as_secs_f64() / 2.0, tx));
        rt.frame(HALF_TURN.as_secs_f64());
        assert_eq!(rt.state.face, Some("中"));
        assert!((rt.presented("card").unwrap().0[2] - width).abs() <= 1.0);
        rt.update(|s, tx| s.show_face("英", 0.25, tx));
        rt.frame(HALF_TURN.as_secs_f64());
        assert!(rt.presented("card").unwrap().0[2] <= 2.0);
        rt.update(|s, tx| {
            s.step(0.25 + HALF_TURN.as_secs_f64(), tx);
        });
        rt.frame(HALF_TURN.as_secs_f64());
        assert_eq!(rt.state.face, Some("英"));
        assert!((rt.presented("card").unwrap().0[2] - width).abs() <= 1.0);
    }
}
