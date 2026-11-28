//! 候选窗无头快照:真实材质、几何与运动帧,供视觉审计。

use super::placement::{apply_backdrop, backdrop_area, begin_glass_collapse, geom_of};
use super::*;

/// 构造候选窗调试快照的初始状态:真实布局与内容的一份静止场景。
#[cfg(debug_assertions)]
fn shot_state(high_contrast: bool, expanded: bool, stress: bool) -> Candidate {
    let mut s = Candidate::with_state(imp::visual_state());
    s.material = UiMaterial::Ceramic;
    s.appearance = if high_contrast {
        lueying_server::theme::Appearance::HighContrast
    } else {
        lueying_server::theme::Appearance::Dark
    };
    s.transparency = false;
    s.fx.reduce = true;
    s.fx.above = Some(false);
    s.fx.since = Some(0.0);
    if stress {
        let mut cfg = s.state.config.write().unwrap();
        cfg.ui_font = lueying_server::config::UiFont::Large;
        cfg.ui_layout = UiLayout::Vertical;
    }
    let mut session = SessionView {
        raw: "lue ying".into(),
        preedit: "lueying".into(),
        page_size: 6,
        highlight: 1,
        expanded,
        candidates: [
            "掠影",
            "略影",
            "掠映",
            "月影",
            "略映",
            "掠应",
            "霞光",
            "映像",
            "光影",
            "余晖",
            "夕照",
            "琥珀",
            "行云",
            "晚风",
            "长夜",
            "流星",
            "浮光",
            "微光",
            "金秋",
            "晨光",
            "琉璃",
            "黑瓷",
            "月相",
            "星河",
            "远山",
            "归途",
            "曾在夜色中捕捉一瞬微光",
            "回声",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        ..SessionView::default()
    };
    if stress {
        session.candidates[5] =
            "曾在夜色中捕捉一瞬微光并把这段很长的候选放进列表检查截断效果".to_string();
        session.page_size = 9;
    }
    let geom = geom_of(&mut s, &session);
    // 生产里 sel_rect 由 place 在发布回合算出;冻结快照要胶囊(唯一
    // 光源)在场,按同一条函数补上,否则光照路径无灯直通。
    s.fx.sel_rect = sel_rect_of(&s, &geom);
    let rect = (0, 0, geom.width as i32, geom.height as i32);
    s.fx.placement = Placement {
        window: rect,
        panel: rect,
    };
    s.fx.last = Some(Arc::new(imp::Published {
        view: session,
        private: false,
        host_draws: false,
        composing: true,
    }));
    s.geom = Some(geom);
    s
}

/// 调试快照:独立进程渲染一帧真实候选窗并写 PNG,不读配置、不碰管道、
/// 不拉起宿主,也不接入生产 poll 或事件。只给 `--visual-candidate` 用。
#[cfg(debug_assertions)]
pub(crate) fn snap(scene: &str, output: String) -> Result<(), String> {
    let (expanded, high_contrast, stress) = match scene {
        "strip" => (false, false, false),
        "grid" => (true, false, false),
        "strip-contrast" => (false, true, false),
        "grid-contrast" => (true, true, false),
        "column-stress" => (false, false, true),
        _ => return Err(format!("未知的候选窗快照场景: {scene}")),
    };
    let s = shot_state(high_contrast, expanded, stress);
    let rect = s.fx.placement.window;
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        ..AppSpec::new(
            "Lueying Candidate Snapshot",
            (rect.2 as f32, rect.3 as f32),
            dead_init,
            view,
        )
    };
    App::new(spec)
        .compositor(crate::ui::lens::SurfaceFx::new())
        .init(move || s)
        .args([
            "--snap".into(),
            output,
            "--scale".into(),
            "2".into(),
            "--at".into(),
            "0.35".into(),
        ])
        .try_run()
}

/// 调试动效轮询:虚拟钟跨过 0.25/1.0 时按生产 toggle 提交展开/收起。
#[cfg(debug_assertions)]
fn shot_motion_step(s: &mut Candidate, now: f64, tx: &mut Tx, moving: bool) -> bool {
    s.fx.now = now;
    let expanded = (0.25..1.0).contains(&now);
    let phase = if moving {
        (now * 95.0).round() as i32
    } else {
        0
    };
    let Some(published) = &s.fx.last else {
        return false;
    };
    if published.view.expanded == expanded {
        let expired =
            s.fx.glass_collapse
                .as_ref()
                .is_some_and(|hold| now >= hold.until);
        if expired
            || (moving
                && s.backdrop_read
                    .is_none_or(|(last, _)| now - last >= LIVE_TICK.as_secs_f64()))
        {
            return shot_motion_surface(s, phase);
        }
        return false;
    }
    let mut published = (**published).clone();
    published.view.expanded = expanded;
    let geom = geom_of(s, &published.view);
    let (x, wy, ww, wh) = s.fx.placement.window;
    let h = geom.height as i32;
    let next = Placement {
        window: (x, wy, ww, wh),
        panel: (
            x,
            if s.fx.above == Some(true) {
                wy + wh - h
            } else {
                wy
            },
            geom.width as i32,
            h,
        ),
    };
    let instant = s.fx.reduce;
    begin_glass_collapse(s, next, expanded, instant);
    s.fx.placement = next;
    s.geom = Some(geom);
    s.fx.last = Some(Arc::new(published));
    s.fx.form_changed = true;
    shot_motion_surface(s, phase);
    tx.animated();
    true
}

#[cfg(debug_assertions)]
fn shot_motion_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    shot_motion_step(s, now, tx, false)
}

/// 飞行场景:条态不换形态,0.3/0.9/1.5 秒换高亮(1→4→0→2),
/// 胶囊弹簧飞行是黑瓷光照「光跟灯走」的终极目验——灯位每帧
/// 取自元件矩形,飞行途中光池必须贴着胶囊走。
#[cfg(debug_assertions)]
fn shot_flight_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    s.fx.now = now;
    let highlight = if now < 0.3 {
        1
    } else if now < 0.9 {
        4
    } else if now < 1.5 {
        0
    } else {
        2
    };
    let Some(published) = &s.fx.last else {
        return false;
    };
    if published.view.highlight == highlight {
        return false;
    }
    let mut published = (**published).clone();
    published.view.highlight = highlight;
    s.fx.last = Some(Arc::new(published.clone()));
    // 胶囊矩形来自 fx.sel_rect(发布路径算出),harness 改高亮
    // 必须按同一条函数补算,否则胶囊永远停在初始槽。
    let geom = geom_of(s, &published.view);
    s.fx.sel_rect = sel_rect_of(s, &geom);
    s.geom = Some(geom);
    tx.animated();
    true
}

#[cfg(debug_assertions)]
fn shot_live_motion_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    shot_motion_step(s, now, tx, true)
}

/// 合成条纹背板:图案按桌面坐标锚定,换表面不重置;面板外不铺像素,
/// 仍由真实背景透出(不造假桌面)。
#[cfg(debug_assertions)]
fn shot_motion_surface(s: &mut Candidate, phase: i32) -> bool {
    let (x, y, w, h) = s.fx.placement.panel;
    let (_, wy, _, wh) = s.fx.placement.window;
    let y = if s.fx.above == Some(true) {
        wy + wh - h
    } else {
        y
    };
    s.fx.placement.panel = (x, y, w, h);
    if !s.material.is_glass() {
        return false;
    }
    let Some(area) = backdrop_area(s) else {
        return false;
    };
    let (x, y, w, h) = area.rect;
    s.backdrop_read = Some((s.fx.now, area.rect));
    let pad = capture_pad(s.scale);
    let rw = (w + 2 * pad) as u32;
    let rh = (h + 2 * pad) as u32;
    let mut raw = Vec::with_capacity((rw * rh * 4) as usize);
    for row in 0..rh as i32 {
        for col in 0..rw as i32 {
            let sx = x - pad + col;
            let sy = y - pad + row + phase;
            let horizontal = sy.div_euclid(18).rem_euclid(2) == 0;
            let v = if horizontal { 225 } else { 65 };
            let rgb = if sx < 160 {
                [v, v, v]
            } else if sx < 320 {
                [v, v / 2, v / 3]
            } else {
                [v / 3, v / 2, v]
            };
            raw.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
    }
    apply_backdrop(s, area, pad, rw, rh, raw)
}

/// 调试动效帧带:窗口固定为横排棋盘最大高度,只改变窗口内的面板矩形。
/// 时序来自 headless 的合成虚拟钟,证明动效路径,不代表真实输入。
/// `glass_up` 变体用合成条纹桌面作背板,面板钉在窗口底边上扩;
/// `moving` 让合成桌面逐帧滚动,验证收起保持期内背板仍直播。
#[cfg(debug_assertions)]
pub(crate) fn snap_motion(
    reduce: bool,
    glass_up: bool,
    moving: bool,
    flight: bool,
    output: String,
    frames: String,
) -> Result<(), String> {
    let mut s = shot_state(false, false, false);
    s.fx.reduce = reduce;
    let (x, y, w, _) = s.fx.placement.window;
    s.fx.placement.window = (x, y, w, WRAP_WINDOW_H as i32);
    if glass_up {
        s.material = UiMaterial::Glass;
        s.fx.above = Some(true);
        s.transparency = true;
        shot_motion_surface(&mut s, 0);
    }
    // 时序来自 headless 虚拟钟;这是动效路径的证据,不是真实输入。
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        poll: Some(if moving {
            shot_live_motion_poll
        } else if flight {
            shot_flight_poll
        } else {
            shot_motion_poll
        }),
        ..AppSpec::new(
            "Lueying Candidate Motion",
            (w as f32, WRAP_WINDOW_H),
            dead_init,
            view,
        )
    };
    App::new(spec)
        .compositor(crate::ui::lens::SurfaceFx::new())
        .init(move || s)
        .args([
            "--strip".into(),
            output,
            "--out".into(),
            frames,
            "--scale".into(),
            std::env::var("LYSCALE").unwrap_or_else(|_| "1".into()),
            "--frames".into(),
            std::env::var("LYFRAMES").unwrap_or_else(|_| "102".into()),
            "--fps".into(),
            "60".into(),
            "--every".into(),
            "3".into(),
            "--cols".into(),
            "4".into(),
        ])
        .try_run()
}
