//! 窗顶日月的轨道、UTC 月相、暗夜极光和 Rune 画布。

use std::f32::consts::PI;
use std::f64::consts::TAU;

const HALF_CYCLE: f64 = 360.0;
const CYCLE: f64 = 2.0 * HALF_CYCLE;
const SWITCH_SECS: f64 = 0.7;
const MID_ARC: f64 = HALF_CYCLE / 2.0;
const RADIUS: f32 = 10.0;
const HORIZON: f32 = 36.0;
const ARC_HEIGHT: f32 = 19.0;
const EDGE_INSET: f32 = 32.0;
// 名义窗宽沿用历史行程。宽屏居中限制行程，60 Hz 下横向每帧最多 0.038 pt。
const MAX_TRAVEL: f32 = 800.0;
const SYNODIC_DAYS: f64 = 29.530_588_853;
const NEW_MOON_UTC: f64 = 947_182_440.0;
const J2000_NOON_UTC: f64 = 946_728_000.0;
const DAY_SECS: f64 = 86_400.0;
const AURORA_MOONLIGHT_LIMIT: f32 = 0.35;

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 月球相对太阳的有向黄经差，归一化为一圈。用平均朔望月推算平距角，
/// 再加 Meeus《Astronomical Algorithms》(46.4) 的主要周期项。
fn moon_phase(utc: f64) -> f64 {
    ((lunar_elongation(utc) - lunar_elongation(NEW_MOON_UTC)) / 360.0).rem_euclid(1.0)
}

fn lunar_elongation(utc: f64) -> f64 {
    const ELONGATION_RATE: f64 = 360.0 / SYNODIC_DAYS;
    const EPOCH_ELONGATION: f64 =
        297.850_192_1 + (NEW_MOON_UTC - J2000_NOON_UTC) / DAY_SECS * ELONGATION_RATE;
    #[allow(
        clippy::approx_constant,
        reason = "Meeus (46.4) lunar anomaly coefficient in degrees"
    )]
    const LUNAR_ANOMALY_DEG: f64 = 6.280;
    let centuries = (utc - J2000_NOON_UTC) / (DAY_SECS * 36_525.0);
    let mean = EPOCH_ELONGATION + (utc - NEW_MOON_UTC) / DAY_SECS * ELONGATION_RATE;
    let d = mean.rem_euclid(360.0).to_radians();
    let solar = (357.529_109_2 + 35_999.050_290_9 * centuries)
        .rem_euclid(360.0)
        .to_radians();
    let lunar = (134.963_396_4 + 477_198.867_505_5 * centuries)
        .rem_euclid(360.0)
        .to_radians();
    mean + LUNAR_ANOMALY_DEG * lunar.sin() - 2.100 * solar.sin()
        + 1.274 * (2.0 * d - lunar).sin()
        + 0.658 * (2.0 * d).sin()
        + 0.214 * (2.0 * lunar).sin()
        + 0.110 * d.sin()
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct LunarLight {
    /// 盈月右边亮，亏月左边亮。
    side: f32,
    /// 有符号的椭圆半径。正号为蛾眉月，负号为凸月，零为笔直的弦。
    terminator: f32,
}

impl LunarLight {
    fn new(phase: f64) -> Self {
        let cosine = match phase {
            0.25 | 0.75 => 0.0,
            _ => (TAU * phase).cos() as f32,
        };
        Self {
            side: if phase <= 0.5 { 1.0 } else { -1.0 },
            terminator: RADIUS * cosine,
        }
    }

    fn illuminated(self) -> f32 {
        (1.0 - self.terminator / RADIUS) * 0.5
    }

    fn terminator_at(self, y: f32) -> f32 {
        let section = (1.0 - (y / RADIUS).powi(2)).max(0.0).sqrt();
        self.side * self.terminator * section
    }

    fn outline(self) -> Vec<[f32; 2]> {
        if self.terminator >= RADIUS {
            return Vec::new();
        }
        // 从北极到南极沿亮侧半圆，再沿明暗交界的半椭圆返回。对小月盘进行
        // 24 等分，弦与圆弧最大偏差约 0.022 pt；两个极点直接共用。
        const SEGMENTS: u8 = 24;
        let arc = |i: u8, rx: f32| {
            let (sin, cos) = (PI * f32::from(i) / f32::from(SEGMENTS)).sin_cos();
            [self.side * rx * sin, -RADIUS * cos]
        };
        let mut points = Vec::with_capacity(2 * usize::from(SEGMENTS));
        points.push([0.0, -RADIUS]);
        points.extend((1..SEGMENTS).map(|i| arc(i, RADIUS)));
        points.push([0.0, RADIUS]);
        if self.terminator != 0.0 {
            points.extend((1..SEGMENTS).rev().map(|i| arc(i, self.terminator)));
        }
        points
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ArcPoint {
    progress: f32,
    height: f32,
    alpha: f32,
}

impl ArcPoint {
    fn new(progress: f64) -> Self {
        let progress = progress as f32;
        let height = (progress * PI).sin().max(0.0);
        Self {
            progress,
            height,
            alpha: smoothstep(3.0 * height),
        }
    }

    fn center(self, width: f32) -> [f32; 2] {
        let travel = (width - 2.0 * EDGE_INSET).clamp(0.0, MAX_TRAVEL);
        [
            width * 0.5 + (self.progress - 0.5) * travel,
            HORIZON - ARC_HEIGHT * self.height,
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    arc: ArcPoint,
    night: f32,
}

fn aurora_strength(frame: Frame, illuminated: f32) -> f32 {
    let darkness = (AURORA_MOONLIGHT_LIMIT - illuminated) / AURORA_MOONLIGHT_LIMIT;
    frame.night * frame.arc.alpha * smoothstep(darkness)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Aurora {
    strength: f32,
    seconds: f64,
}

impl Aurora {
    fn new(frame: Frame, light: LunarLight, now: f64, reduced_motion: bool) -> Option<Self> {
        let strength = aurora_strength(frame, light.illuminated());
        (strength > 0.0).then_some(Self {
            strength,
            seconds: if reduced_motion { 0.0 } else { now },
        })
    }
}

struct Curtain {
    // 水平位置与半宽以窗顶行程为单位，高度与半高以点为单位。
    anchor: [f32; 2],
    radius: [f32; 2],
    period: f64,
    phase: f64,
    peak_alpha: f32,
}

const CURTAINS: [Curtain; 3] = [
    Curtain {
        anchor: [-0.18, 19.0],
        radius: [0.24, 18.0],
        period: 28.0,
        phase: 0.0,
        peak_alpha: 0.085,
    },
    Curtain {
        anchor: [0.09, 11.0],
        radius: [0.21, 14.0],
        period: 36.0,
        phase: 1.0 / 3.0,
        peak_alpha: 0.05,
    },
    Curtain {
        anchor: [0.24, 25.0],
        radius: [0.19, 17.0],
        period: 22.0,
        phase: 2.0 / 3.0,
        peak_alpha: 0.042,
    },
];

#[derive(Clone, Copy, Debug, PartialEq)]
struct CurtainFrame {
    center: [f32; 2],
    radius: [f32; 2],
    alpha: f32,
}

impl Curtain {
    fn frame(&self, width: f32, aurora: Aurora) -> CurtainFrame {
        let phase = TAU * (aurora.seconds.rem_euclid(self.period) / self.period + self.phase);
        let (sway, breath) = phase.sin_cos();
        let (sway, breath) = (sway as f32, breath as f32);
        let span = width.min(MAX_TRAVEL);
        CurtainFrame {
            center: [
                width * 0.5 + span * self.anchor[0] + 6.0 * sway,
                self.anchor[1] + breath,
            ],
            radius: [span * self.radius[0], self.radius[1]],
            alpha: aurora.strength * self.peak_alpha * (0.86 + 0.14 * breath),
        }
    }
}

impl CurtainFrame {
    fn outline(self) -> [[f32; 2]; 12] {
        let [x, y] = self.center;
        let [rx, ry] = self.radius;
        // 扇开的帷幕有起伏的下缘，两端落在径向渐变的透明区。
        [
            [x - rx, y],
            [x - 0.72 * rx, y - 0.53 * ry],
            [x - 0.36 * rx, y - 0.69 * ry],
            [x, y - 0.56 * ry],
            [x + 0.42 * rx, y - 0.38 * ry],
            [x + 0.76 * rx, y - 0.45 * ry],
            [x + rx, y],
            [x + 0.67 * rx, y + 0.69 * ry],
            [x + 0.33 * rx, y + 0.92 * ry],
            [x, y + 0.73 * ry],
            [x - 0.36 * rx, y + ry],
            [x - 0.72 * rx, y + 0.71 * ry],
        ]
    }
}

#[derive(Clone, Copy)]
pub(super) struct Preferences {
    pub(super) visible: bool,
    pub(super) high_contrast: bool,
    pub(super) reduced_motion: bool,
}

impl Preferences {
    fn shows_sky(self) -> bool {
        self.visible && !self.high_contrast
    }

    fn animates(self) -> bool {
        self.shows_sky() && !self.reduced_motion
    }
}

struct Orbit {
    offset: f64,
    switch_started_at: Option<f64>,
    still_night: Option<bool>,
}

impl Orbit {
    fn new(utc: f64, reduced_motion: bool) -> Self {
        let offset = utc.rem_euclid(CYCLE);
        Self {
            offset,
            switch_started_at: None,
            still_night: reduced_motion.then_some(offset >= HALF_CYCLE),
        }
    }

    fn cycle_at(&self, now: f64) -> f64 {
        (self.offset + now).rem_euclid(CYCLE)
    }

    fn frame(&self, now: f64) -> Frame {
        if let Some(night) = self.still_night {
            return Frame {
                arc: ArcPoint::new(0.5),
                night: f32::from(night),
            };
        }
        let cycle = self.cycle_at(now);
        let blend = self.switch_started_at.map_or(0.0, |start| {
            smoothstep(((now - start) / SWITCH_SECS) as f32)
        });
        Frame {
            arc: ArcPoint::new(cycle.rem_euclid(HALF_CYCLE) / HALF_CYCLE),
            night: if cycle < HALF_CYCLE {
                blend
            } else {
                1.0 - blend
            },
        }
    }

    fn finish_switch(&mut self, now: f64) {
        if self
            .switch_started_at
            .is_some_and(|start| now >= start + SWITCH_SECS)
        {
            self.switch_started_at = None;
            self.offset = (self.offset + HALF_CYCLE).rem_euclid(CYCLE);
        }
    }

    fn set_reduced_motion(&mut self, now: f64, reduced: bool) {
        match (reduced, self.still_night) {
            (true, None) => {
                self.still_night = Some(self.frame(now).night >= 0.5);
                self.switch_started_at = None;
            }
            (false, Some(night)) => {
                // 从定格处接着走，切回动画时位置与天体都连续。
                self.offset = (MID_ARC + f64::from(night) * HALF_CYCLE - now).rem_euclid(CYCLE);
                self.still_night = None;
            }
            _ => {}
        }
    }

    fn toggle(&mut self, now: f64) {
        self.finish_switch(now);
        if let Some(night) = &mut self.still_night {
            *night = !*night;
        } else if self.switch_started_at.is_none() {
            self.switch_started_at = Some(now);
        }
    }
}

#[cfg(windows)]
mod rune_sky {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use rune::{Color, El, LiveRev, Shape, ShapeGradient, Tx, WakeKey, canvas_with_live, col, el};

    use super::*;
    use crate::settings_rune::{State, color};

    const STRIP_HEIGHT: f32 = HORIZON + RADIUS;
    const HIT_RADIUS: f32 = RADIUS + 3.0;
    const FRAME_WAKE: WakeKey = WakeKey::new(0x534b59);

    const STARS: [(f32, f32, f32); 8] = [
        (0.09, 14.0, 0.65),
        (0.19, 27.0, 0.45),
        (0.29, 11.0, 0.55),
        (0.43, 24.0, 0.65),
        (0.56, 9.0, 0.45),
        (0.69, 21.0, 0.60),
        (0.80, 13.0, 0.50),
        (0.92, 28.0, 0.55),
    ];
    // 与历史工具栏月亮相同的三粒月坑，坐标及直径是月盘直径的比例。
    const CRATERS: [(f32, f32, f32); 3] =
        [(0.66, 0.70, 0.17), (0.76, 0.45, 0.12), (0.56, 0.80, 0.09)];
    // 557.7 nm 氧发射、630.0 nm 氧发射与氮色晕、寒靛尾韵。
    const AURORA_COLORS: [u32; 3] = [0x3bbf93, 0xc382bd, 0x647ac8];

    #[derive(Clone, Copy, PartialEq)]
    struct Sky {
        frame: Frame,
        light: LunarLight,
        aurora: Option<Aurora>,
    }

    impl Sky {
        fn new(orbit: &Orbit, light: LunarLight, now: f64) -> Self {
            let frame = orbit.frame(now);
            Self {
                frame,
                light,
                aurora: Aurora::new(frame, light, now, orbit.still_night.is_some()),
            }
        }
    }

    struct CanvasState {
        sky: Cell<Sky>,
        hit_center: Cell<Option<[f32; 2]>>,
    }

    pub(in crate::settings_rune) struct Celestial {
        orbit: Orbit,
        canvas: Rc<CanvasState>,
        light: LunarLight,
        revision: LiveRev,
    }

    impl Celestial {
        pub(in crate::settings_rune) fn new(reduced: bool) -> Self {
            let utc = utc_now();
            let orbit = Orbit::new(utc, reduced);
            let light = LunarLight::new(moon_phase(utc));
            Self {
                canvas: Rc::new(CanvasState {
                    sky: Cell::new(Sky::new(&orbit, light, 0.0)),
                    hit_center: Cell::new(None),
                }),
                orbit,
                light,
                revision: LiveRev::new(),
            }
        }

        pub(in crate::settings_rune) fn suspend(&self, tx: &mut Tx) {
            tx.cancel_wake(FRAME_WAKE);
        }

        pub(in crate::settings_rune) fn poll(
            &mut self,
            now: f64,
            prefs: Preferences,
            refresh_utc: bool,
            tx: &mut Tx,
        ) {
            self.orbit.finish_switch(now);
            self.orbit.set_reduced_motion(now, prefs.reduced_motion);
            if !prefs.shows_sky() {
                self.suspend(tx);
                return;
            }
            if refresh_utc {
                self.light = LunarLight::new(moon_phase(utc_now()));
            }
            if prefs.animates() {
                // Rune 将零延迟请求交给显示刷新节拍，隐藏后由可见性 poll 撤销。
                tx.wake_after_key(FRAME_WAKE, Duration::ZERO);
            } else {
                tx.cancel_wake(FRAME_WAKE);
            }
            self.publish(now);
        }

        fn publish(&self, now: f64) {
            let sky = Sky::new(&self.orbit, self.light, now);
            if self.canvas.sky.replace(sky) != sky {
                self.revision.bump();
            }
        }

        pub(in crate::settings_rune) fn header(&self, header: El) -> El {
            let canvas = Rc::clone(&self.canvas);
            // 渲染时获取实际宽度；光晕在整个标题区背后，只有上方留出的窄带接收点击。
            let paint = canvas_with_live(&self.revision, move |[width, height], _, shape| {
                let sky = canvas.sky.get();
                let center = sky.frame.arc.center(width);
                canvas
                    .hit_center
                    .set((sky.frame.arc.alpha >= 0.1).then_some(center));
                draw(shape, width, height, center, sky)
            })
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .pixel_snap(false)
            .a11y_hidden();
            let input = el()
                .key("celestial-toggle")
                .w_full()
                .h(STRIP_HEIGHT)
                .role("button")
                .label("切换窗顶日月")
                .focusable(true)
                .focus_ring(1.0, -2.0, color(0x9ca7bb))
                .on_press(press);
            col()
                .key("celestial-header")
                .w_full()
                .child(paint)
                .child(input)
                .child(header)
        }
    }

    fn utc_now() -> f64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_secs_f64(),
            Err(error) => -error.duration().as_secs_f64(),
        }
    }

    fn press(state: &mut State, tx: &mut Tx) {
        tx.live_only();
        let Some(sky) = &mut state.celestial else {
            return;
        };
        if let Some(point) = tx.press_point() {
            let Some([x, y]) = sky.canvas.hit_center.get() else {
                return;
            };
            if (point.x - x).hypot(point.y - y) > HIT_RADIUS {
                return;
            }
        }
        sky.orbit.toggle(tx.clock());
        sky.publish(tx.clock());
        tx.request_poll();
    }

    fn draw(mut shape: Shape, width: f32, height: f32, center: [f32; 2], sky: Sky) -> Shape {
        let Frame { arc, night } = sky.frame;
        let [x, y] = center;
        let day = 1.0 - night;
        let sun = color(0xff9a50).mix(color(0xffefbe), arc.height);
        let moon = color(0xdfe8f5);
        let tint = sun.mix(moon, night);
        let light = arc.alpha * (0.45 + 0.55 * arc.height);
        if light <= 0.0 {
            return shape;
        }
        let ridge = sky.aurora.map_or(tint, |aurora| {
            let glaze = color(AURORA_COLORS[0]).mix(color(AURORA_COLORS[1]), arc.progress);
            tint.mix(glaze, 0.18 * aurora.strength)
        });
        shape = shape
            .rect_gradient(
                [0.0, 0.0, width, height],
                halo(center, [180.0, 78.0], tint, light * 0.022),
            )
            .rect_gradient(
                [0.0, 0.0, width, 1.5],
                halo([x, 0.5], [114.0, 2.0], ridge, light * 0.22),
            );
        if night > 0.0 {
            for (fraction, y, radius) in STARS {
                shape = disc(
                    shape,
                    [width * fraction, y],
                    radius,
                    moon.alpha(light * night * 0.14),
                );
            }
        }
        if let Some(aurora) = sky.aurora {
            for (curtain, rgb) in CURTAINS.iter().zip(AURORA_COLORS) {
                let frame = curtain.frame(width, aurora);
                let tint = color(rgb);
                shape = shape.fill_gradient(
                    frame.outline(),
                    ShapeGradient::radial(
                        frame.center,
                        frame.radius,
                        [
                            (0.0, tint.alpha(frame.alpha)),
                            (0.42, tint.alpha(frame.alpha * 0.24)),
                            (1.0, Color::TRANSPARENT),
                        ],
                    ),
                );
            }
        }
        if day > 0.0 {
            shape = shape.rect_gradient(
                [x - 19.0, y - 19.0, 38.0, 38.0],
                halo(center, [19.0; 2], sun, light * day * 0.34),
            );
            shape = disc(shape, center, RADIUS, sun.alpha(light * day));
        }
        if night > 0.0 {
            shape = moon_disc(shape, center, sky.light, arc.alpha * night);
        }
        shape
    }

    fn halo(center: [f32; 2], radius: [f32; 2], tint: Color, alpha: f32) -> ShapeGradient {
        ShapeGradient::radial(
            center,
            radius,
            [(0.0, tint.alpha(alpha)), (1.0, Color::TRANSPARENT)],
        )
    }

    fn disc(shape: Shape, [x, y]: [f32; 2], radius: f32, color: Color) -> Shape {
        shape.rounded_rect(
            [x - radius, y - radius, 2.0 * radius, 2.0 * radius],
            radius,
            color,
        )
    }

    fn moon_disc(mut shape: Shape, center: [f32; 2], light: LunarLight, alpha: f32) -> Shape {
        let [x, y] = center;
        // 地球照：一圈冷银微光和暗盘，新月时仍能看清边缘。
        shape = disc(shape, center, RADIUS, color(0x424e61).alpha(alpha));
        shape = disc(shape, center, RADIUS - 0.65, color(0x27313f).alpha(alpha));
        let mut outline = light.outline();
        for point in &mut outline {
            point[0] += x;
            point[1] += y;
        }
        shape = shape.fill(outline, color(0xdfe8f5).alpha(alpha));
        for (fx, fy, size) in CRATERS {
            let dx = (2.0 * fx - 1.0) * RADIUS;
            let dy = (2.0 * fy - 1.0) * RADIUS;
            let radius = RADIUS * size;
            let distance = light.side * (dx - light.terminator_at(dy));
            let lit = smoothstep(0.5 + distance / (2.0 * radius));
            let tint = color(0x161e29).mix(color(0x9aa4b8), lit);
            shape = disc(
                shape,
                [x + dx, y + dy],
                radius,
                tint.alpha(alpha * (0.42 + 0.28 * lit)),
            );
        }
        shape
    }

    #[cfg(test)]
    #[test]
    fn rune_header_clicks_use_the_drawn_disc_and_leave_the_update_control_reachable() {
        use rune::{Cx, Env, Runtime, row};

        fn view(state: &State, _: &mut Cx<State>) -> El {
            let header = row().w_full().h(58.0).child(el().grow(1.0)).child(
                el().key("update")
                    .size(100.0, 32.0)
                    .on_press(|s: &mut State| s.file_operation_pending = true),
            );
            state.celestial.as_ref().unwrap().header(header)
        }

        let mut sky = Celestial::new(true);
        sky.orbit = Orbit::new(MID_ARC, true);
        sky.light = LunarLight::new(0.0);
        sky.publish(0.0);
        let state = State {
            celestial: Some(sky),
            ..State::default()
        };
        let mut runtime = Runtime::new(state, view, (760.0, 200.0), Env::new(true, 1.25));
        runtime.frame(0.0);
        let start = runtime.state.celestial.as_ref().unwrap().canvas.sky.get();
        assert!(start.aurora.is_none());
        runtime.pointer_down(30.0, 17.0);
        runtime.pointer_up(30.0, 17.0);
        runtime.frame(0.0);
        let sky = runtime.state.celestial.as_ref().unwrap();
        assert_eq!(sky.canvas.sky.get().frame, start.frame);
        let [x, y] = sky.canvas.hit_center.get().unwrap();
        runtime.pointer_down(x, y);
        runtime.pointer_up(x, y);
        runtime.frame(0.0);
        let night = runtime.state.celestial.as_ref().unwrap().canvas.sky.get();
        assert_eq!(night.frame.night, 1.0);
        assert!(night.aurora.is_some());
        let (x, y) = runtime.find("update").unwrap();
        runtime.pointer_down(x, y);
        runtime.pointer_up(x, y);
        runtime.frame(0.0);
        assert!(runtime.state.file_operation_pending);
    }
}

#[cfg(windows)]
pub(super) use rune_sky::Celestial;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moon_phase_matches_usno_times() {
        // US Naval Observatory, Dates of Primary Phases of the Moon (UT):
        // https://aa.usno.navy.mil/calculated/moon/phases?year=2025
        let events = [
            (NEW_MOON_UTC, 0.0),     // 2000-01-06 18:14 (epoch)
            (1_736_207_760.0, 0.25), // 2025-01-06 23:56
            (1_736_807_220.0, 0.50), // 2025-01-13 22:27
            (1_737_491_460.0, 0.75), // 2025-01-21 20:31
            (1_738_154_160.0, 0.0),  // 2025-01-29 12:36
            (1_741_278_660.0, 0.25), // 2025-03-06 16:31
            (1_741_935_300.0, 0.50), // 2025-03-14 06:55
            (1_742_642_940.0, 0.75), // 2025-03-22 11:29
            (1_743_245_880.0, 0.0),  // 2025-03-29 10:58
        ];
        for (utc, expected) in events {
            let phase = moon_phase(utc);
            let error = (phase - expected + 0.5).rem_euclid(1.0) - 0.5;
            // 0.4° 相当于 10 pt 半径下不足 0.07 pt 的交界线误差。
            assert!(
                360.0 * error.abs() < 0.4,
                "{utc}: phase {phase}, expected {expected}"
            );
        }
        assert!(moon_phase(NEW_MOON_UTC - 3_600.0) > 0.99);
        assert!(moon_phase(NEW_MOON_UTC + 3_600.0) < 0.01);
    }

    #[test]
    fn lunar_terminator_has_correct_side_curvature_and_area() {
        let disk_area = PI * RADIUS.powi(2);
        for phase in [0.0, 0.08, 0.25, 0.37, 0.5, 0.63, 0.75, 0.92] {
            let light = LunarLight::new(phase);
            let outline = light.outline();
            if phase == 0.0 {
                assert!(outline.is_empty());
            } else {
                assert_eq!(outline[0], [0.0, -RADIUS]);
                assert!(outline.contains(&[0.0, RADIUS]));
                assert_eq!(outline[12][0], light.side * RADIUS);
                assert!(outline[12][1].abs() < 1e-6);
            }
            let area = outline
                .iter()
                .zip(outline.iter().cycle().skip(1))
                .map(|(a, b)| a[0] * b[1] - a[1] * b[0])
                .sum::<f32>()
                .abs()
                * 0.5;
            let fraction = (1.0 - (TAU * phase).cos()) as f32 * 0.5;
            assert!((area / disk_area - fraction).abs() < 0.003);
            assert_eq!(light.side, if phase <= 0.5 { 1.0 } else { -1.0 });
            assert_eq!(light.terminator_at(0.0), light.side * light.terminator);
            if matches!(phase, 0.25 | 0.75) {
                assert_eq!(outline.len(), 25);
                for y in [-RADIUS, -5.0, 0.0, 5.0, RADIUS] {
                    assert_eq!(light.terminator_at(y), 0.0);
                }
            }
        }
    }

    #[test]
    fn aurora_requires_night_and_a_dim_moon() {
        let day = Orbit::new(MID_ARC, false).frame(0.0);
        let night = Orbit::new(HALF_CYCLE + MID_ARC, false).frame(0.0);
        assert_eq!(aurora_strength(day, 0.0), 0.0);
        assert_eq!(aurora_strength(night, AURORA_MOONLIGHT_LIMIT), 0.0);
        for phase in [0.25, 0.5, 0.75] {
            let light = LunarLight::new(phase);
            assert!(light.illuminated() >= AURORA_MOONLIGHT_LIMIT);
            assert_eq!(aurora_strength(night, light.illuminated()), 0.0);
            assert!(Aurora::new(night, light, 0.0, false).is_none());
        }
        for phases in [[0.0, 0.08, 0.14, 0.20], [0.0, 0.92, 0.86, 0.80]] {
            let strengths = phases.map(|phase| {
                let light = LunarLight::new(phase);
                assert!(
                    (light.illuminated() - ((1.0 - (TAU * phase).cos()) * 0.5) as f32).abs() < 1e-6
                );
                aurora_strength(night, light.illuminated())
            });
            assert_eq!(strengths[0], 1.0);
            assert!(strengths[3] > 0.0);
            assert!(strengths.windows(2).all(|pair| pair[0] > pair[1]));
        }
        let near_cutoff = aurora_strength(night, AURORA_MOONLIGHT_LIMIT - 0.001);
        assert!(near_cutoff > 0.0 && near_cutoff < 0.000_03);
    }

    #[test]
    fn aurora_fades_at_the_horizon_and_follows_click_blending() {
        let night = Orbit::new(HALF_CYCLE, false);
        let strength = |orbit: &Orbit, time| aurora_strength(orbit.frame(time), 0.0);
        assert_eq!(strength(&night, 0.0), 0.0);
        assert!(strength(&night, 0.01) < 1e-6);
        assert!(strength(&night, 18.0) > strength(&night, 9.0));
        assert!(strength(&night, HALF_CYCLE - 0.01) < 1e-6);

        let mut orbit = Orbit::new(MID_ARC, false);
        for (start, from, to) in [(0.0, 0.0, 1.0), (1.0, 1.0, 0.0)] {
            orbit.toggle(start);
            let end = start + SWITCH_SECS;
            assert_eq!(strength(&orbit, start), from);
            assert_eq!(strength(&orbit, start + SWITCH_SECS / 2.0), 0.5);
            assert_eq!(strength(&orbit, end), to);
            orbit.finish_switch(end);
            assert_eq!(strength(&orbit, end), to);
        }
    }

    #[test]
    fn aurora_curtains_drift_smoothly_at_sixty_hertz_and_wrap() {
        let frame = Orbit::new(HALF_CYCLE + MID_ARC, false).frame(0.0);
        let light = LunarLight::new(0.0);
        for curtain in CURTAINS {
            let sample = |t| curtain.frame(960.0, Aurora::new(frame, light, t, false).unwrap());
            assert_eq!(sample(0.0), sample(curtain.period));
            assert_ne!(sample(0.0), sample(1.0));
            let mut previous = sample(0.0);
            for tick in 1..=(curtain.period * 60.0) as u32 {
                let next = sample(f64::from(tick) / 60.0);
                assert!(next.alpha > 0.0 && next.alpha <= curtain.peak_alpha);
                for ([x, y], [nx, ny]) in previous.outline().into_iter().zip(next.outline()) {
                    assert!((nx - x).hypot(ny - y) < 0.03);
                }
                assert!((next.alpha - previous.alpha).abs() < 0.000_1);
                previous = next;
            }
        }
    }

    #[test]
    fn reduced_motion_keeps_aurora_at_a_fixed_phase() {
        let orbit = Orbit::new(HALF_CYCLE, true);
        let light = LunarLight::new(0.08);
        let sample = |t| Aurora::new(orbit.frame(t), light, t, true).unwrap();
        let start = sample(0.0);
        assert!(start.strength > 0.0);
        for curtain in CURTAINS {
            let still = curtain.frame(760.0, start);
            assert_eq!(still, curtain.frame(760.0, sample(12.0)));
            assert_eq!(still, curtain.frame(760.0, sample(4_000.0)));
        }
    }

    #[test]
    fn orbit_repeats_every_twelve_minutes_and_fades_at_both_horizons() {
        let orbit = Orbit::new(0.0, false);
        let sunrise = orbit.frame(0.0);
        let noon = orbit.frame(180.0);
        let sunset = orbit.frame(359.999);
        let moonrise = orbit.frame(360.0);
        let midnight = orbit.frame(540.0);
        assert_eq!(sunrise.night, 0.0);
        assert_eq!(moonrise.night, 1.0);
        assert_eq!(sunrise.arc.alpha, 0.0);
        assert_eq!(moonrise.arc.alpha, 0.0);
        assert!(sunset.arc.alpha < 1e-8);
        assert_eq!(noon.arc, midnight.arc);
        assert_eq!(orbit.frame(720.0), sunrise);
        assert_eq!(orbit.frame(900.0), noon);
        assert_eq!(noon.arc.center(960.0), [480.0, HORIZON - ARC_HEIGHT]);
        assert_eq!(noon.arc.alpha, 1.0);
        let ascents = [0.0, 9.0, 18.0, 27.0].map(|t| orbit.frame(t).arc.alpha);
        assert!(ascents.windows(2).all(|pair| pair[0] < pair[1]));
        assert!((orbit.frame(18.0).arc.alpha - orbit.frame(342.0).arc.alpha).abs() < 1e-6);
    }

    #[test]
    fn drift_stays_subpixel_at_all_supported_window_widths() {
        let orbit = Orbit::new(0.0, false);
        for width in [760.0, 960.0, 2560.0, 3840.0] {
            for time in [1.0, 90.0, 180.0, 270.0, 359.0, 540.0] {
                let [x, y] = orbit.frame(time).arc.center(width);
                let [nx, ny] = orbit.frame(time + 1.0 / 60.0).arc.center(width);
                let step = (nx - x).hypot(ny - y);
                assert!(step > 0.0 && step < 0.04, "{width} at {time}: {step}");
            }
        }
    }

    #[test]
    fn click_eases_to_other_half_then_keeps_drifting() {
        let mut orbit = Orbit::new(90.0, false);
        let before = orbit.frame(2.0);
        orbit.toggle(2.0);
        assert_eq!(orbit.frame(2.0), before);
        assert!(orbit.frame(2.0 + SWITCH_SECS / 4.0).night < 0.25);
        orbit.toggle(2.2);
        assert_eq!(orbit.switch_started_at, Some(2.0));
        assert_eq!(orbit.frame(2.0 + SWITCH_SECS / 2.0).night, 0.5);
        assert!(orbit.frame(2.0 + 3.0 * SWITCH_SECS / 4.0).night > 0.75);
        let end = 2.0 + SWITCH_SECS;
        let before_finish = orbit.frame(end);
        orbit.finish_switch(end);
        assert!(orbit.switch_started_at.is_none());
        assert_eq!(orbit.frame(end), before_finish);
        assert_eq!(orbit.frame(end + 1.0).night, 1.0);
        assert!(orbit.frame(end + 1.0).arc.progress > before_finish.arc.progress);
        orbit.toggle(end + 1.0);
        orbit.finish_switch(end + 1.0 + SWITCH_SECS);
        assert_eq!(orbit.frame(end + 1.0 + SWITCH_SECS).night, 0.0);
    }

    #[test]
    fn reduced_motion_freezes_both_halves_and_switches_without_animation() {
        let mut orbit = Orbit::new(55.0, true);
        let still = orbit.frame(0.0);
        assert_eq!(still, orbit.frame(360.0));
        assert_eq!(still.arc, ArcPoint::new(0.5));
        orbit.toggle(360.0);
        let night = orbit.frame(360.0);
        assert_eq!(night.night, 1.0);
        assert_eq!(night, orbit.frame(4_000.0));
        assert!(orbit.switch_started_at.is_none());
        orbit.set_reduced_motion(4_000.0, false);
        assert_eq!(orbit.frame(4_000.0), night);
        assert!(orbit.frame(4_001.0).arc.progress > night.arc.progress);
        orbit.toggle(4_001.0);
        orbit.set_reduced_motion(4_001.5, true);
        assert_eq!(orbit.frame(4_002.0), still);
        assert!(orbit.switch_started_at.is_none());
    }

    #[test]
    fn visibility_and_accessibility_gate_sky_paint_and_animation() {
        for visible in [false, true] {
            for high_contrast in [false, true] {
                for reduced_motion in [false, true] {
                    let prefs = Preferences {
                        visible,
                        high_contrast,
                        reduced_motion,
                    };
                    assert_eq!(prefs.shows_sky(), visible && !high_contrast);
                    assert_eq!(
                        prefs.animates(),
                        visible && !high_contrast && !reduced_motion
                    );
                }
            }
        }
    }
}
