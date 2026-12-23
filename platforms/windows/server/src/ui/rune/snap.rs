//! 候选窗无头快照:真实材质、几何与运动帧,供视觉审计。

use super::placement::{
    apply_backdrop, backdrop_area, begin_glass_collapse, geom_of, sync_page_slide, sync_selection,
};
use super::*;

/// 构造候选窗调试快照的初始状态:真实布局与内容的一份静止场景。
#[cfg(debug_assertions)]
fn shot_state(
    high_contrast: bool,
    expanded: bool,
    stress: bool,
    highlight: usize,
    long: bool,
) -> Candidate {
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
        highlight,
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
    if long {
        session.candidates[0] = "曾在夜色捕捉微光".into();
        for candidate in &mut session.candidates[4..8] {
            *candidate = "候选中间实在太长但结尾可见".into();
        }
        session.candidates[7] =
            "即使这句候选跨满了整行也可能放不下全部内容此时保留首尾更容易辨认".into();
    }
    let geom = geom_of(&mut s, &session, f32::INFINITY);
    // 生产里 sel_rect 由 place 在发布回合算出;冻结快照要胶囊在场,
    // 按同一条函数补上。
    s.fx.sel_rect = sel_rect_of(&s, &geom);
    let rect = (0, 0, geom.width as i32, geom.height as i32);
    s.fx.placement = Placement {
        window: rect,
        panel: rect,
    };
    s.fx.last = Some(Arc::new(imp::Published {
        readings: None,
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
    let glass_sample = matches!(
        scene,
        "glass-white" | "glass-dark" | "glass-split" | "glass-grid-white"
    );
    let (expanded, high_contrast, stress) = match scene {
        "strip" => (false, false, false),
        "grid" | "grid-long" => (true, false, false),
        "strip-contrast" => (false, true, false),
        "grid-contrast" => (true, true, false),
        "column-stress" => (false, false, true),
        "glass-white" | "glass-dark" | "glass-split" => (false, false, false),
        "glass-grid-white" => (true, false, false),
        _ => return Err(format!("未知的候选窗快照场景: {scene}")),
    };
    let mut s = shot_state(
        high_contrast,
        expanded,
        stress,
        if scene == "grid-long" { 0 } else { 1 },
        scene == "grid-long",
    );
    if glass_sample {
        s.material = UiMaterial::Glass;
        s.frost = 0.0;
        s.transparency = true;
        let area = backdrop_area(&mut s).unwrap();
        let (_, _, w, h) = area.rect;
        let pad = capture_pad(s.scale);
        let raw_w = (w + 2 * pad) as u32;
        let raw_h = (h + 2 * pad) as u32;
        let mut raw = Vec::with_capacity((raw_w * raw_h * 4) as usize);
        for _row in 0..raw_h as i32 {
            for col in 0..raw_w as i32 {
                let rgb = match scene {
                    "glass-white" | "glass-grid-white" => [255, 255, 255],
                    "glass-dark" => [24, 24, 24],
                    "glass-split" => {
                        let interior_x = col >= pad && col < pad + w;
                        let interior_y = _row >= pad && _row < pad + h;
                        if interior_x && interior_y && col < pad + w / 2 {
                            [255, 255, 255]
                        } else {
                            [24, 24, 24]
                        }
                    }
                    _ => unreachable!(),
                };
                raw.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        apply_backdrop(&mut s, area, pad, raw_w, raw_h, raw);
    }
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
        .window_options(rune::WindowOptions::default().transparent(glass_sample))
        .compositor(crate::ui::lens::LensFx::new())
        .init(move || s)
        .args([
            "--snap".into(),
            output,
            "--scale".into(),
            if glass_sample { "1".into() } else { "2".into() },
            "--at".into(),
            "0.35".into(),
        ])
        .try_run()
}

/// 调试动效轮询:虚拟钟跨过 0.25/1.0 时按生产 toggle 提交展开/收起。
#[cfg(debug_assertions)]
fn shot_motion_step(s: &mut Candidate, now: f64, tx: &mut Tx, moving: bool) -> bool {
    shot_morph(s, now, tx, moving, (0.25..1.0).contains(&now))
}

#[cfg(debug_assertions)]
fn shot_morph(s: &mut Candidate, now: f64, tx: &mut Tx, moving: bool, expanded: bool) -> bool {
    s.fx.now = now;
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
    let geom = geom_of(s, &published.view, f32::INFINITY);
    s.fx.sel_rect = sel_rect_of(s, &geom);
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MotionKind {
    Morph,
    Reverse,
    Difference,
    Typing,
    Flight,
    FlightPage,
}

#[cfg(debug_assertions)]
fn sync_shot_selection(s: &mut Candidate, view: &SessionView, tx: &mut Tx) {
    let geom = geom_of(s, view, f32::INFINITY);
    let next = sel_rect_of(s, &geom);
    sync_selection(s, view, next, false, s.fx.reduce, tx);
    s.geom = Some(geom);
}

/// 文本只在原地重写的场景:选中的第 2 项按固定时刻换成宽度不同的词
/// (含单字/双字)。换字由 sync_selection 标成动画:字原地微柔焦淡入,
/// 不缩放;胶囊弹簧跟新字宽。这里不另外手工 animated。
#[cfg(debug_assertions)]
fn shot_typing_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    s.fx.now = now;
    const WORDS: [&str; 7] = ["略影", "我", "我们", "你", "你们", "他", "他们"];
    const RAW: [&str; 7] = ["lve ying", "wo", "wo men", "ni", "ni men", "ta", "ta men"];
    let index = if now < 0.30 {
        0
    } else if now < 0.48 {
        1
    } else if now < 0.66 {
        2
    } else if now < 0.84 {
        3
    } else if now < 1.02 {
        4
    } else if now < 1.20 {
        5
    } else {
        6
    };
    let Some(published) = &s.fx.last else {
        return false;
    };
    if published.view.candidates[1] == WORDS[index] {
        return false;
    }
    let mut published = (**published).clone();
    published.view.candidates[1] = WORDS[index].to_string();
    published.view.raw = RAW[index].to_string();
    sync_shot_selection(s, &published.view, tx);
    s.fx.last = Some(Arc::new(published));
    true
}

#[cfg(debug_assertions)]
fn shot_motion_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    shot_motion_step(s, now, tx, false)
}

/// 在展开途中收起，收起途中再展开，最后稳定回到候选条。
#[cfg(debug_assertions)]
fn shot_reverse_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    let expanded = (0.25..0.35).contains(&now) || (0.45..1.0).contains(&now);
    shot_morph(s, now, tx, false, expanded)
}

#[cfg(debug_assertions)]
fn shot_difference_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    if (0.82..1.0).contains(&now)
        && let Some(last) = &s.fx.last
        && last.view.candidates[1] != "请问他家的联系地址到底是多少"
    {
        let mut last = (**last).clone();
        last.view.candidates[1] = "请问他家的联系地址到底是多少".into();
        sync_shot_selection(s, &last.view, tx);
        s.fx.last = Some(Arc::new(last));
        s.fx.form_changed = false;
        s.fx.sentence_reveal
            .step(sentence_diff::RevealEvent::Reset, tx);
        tx.instant();
        return true;
    }
    let changed = shot_motion_step(s, now, tx, false);
    if changed {
        if !s.fx.reduce
            && s.geom
                .as_ref()
                .is_some_and(|g| g.spec.expand && g.grid_labels.iter().any(|l| l.marker.is_some()))
        {
            s.fx.sentence_reveal
                .step(sentence_diff::RevealEvent::Expand { now }, tx);
        } else {
            s.fx.sentence_reveal
                .step(sentence_diff::RevealEvent::Reset, tx);
        }
    }
    s.fx.sentence_reveal.step(
        sentence_diff::RevealEvent::Tick {
            now,
            instant: s.fx.reduce,
        },
        tx,
    ) || changed
}

/// 飞行场景:条态不换形态,0.3/0.9/1.5 秒换高亮(1→4→0→2),
/// 用生产共享的选中同步检验胶囊弹簧飞行与快速 retarget。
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
    // 胶囊矩形与动画事务都走生产共享的 sync_selection;上一份视图必须
    // 留到同步之后,否则换高亮会被误判成同一项的文字替换。harness 只
    // 提交真实视图变化,不人工标记 animated。
    sync_shot_selection(s, &published.view, tx);
    s.fx.last = Some(Arc::new(published));
    true
}

/// 快速 retarget 与翻页:页码始终按全局 highlight/page_size 同步,
/// 选中项从不离开实际页面;carrier key 不随页切换重挂。
#[cfg(debug_assertions)]
fn shot_flight_page_poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    s.fx.now = now;
    let highlight = if now < 0.30 {
        1
    } else if now < 0.40 {
        4
    } else if now < 0.85 {
        0
    } else if now < 1.25 {
        7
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
    published.view.page = highlight / published.view.page_size.max(1);
    sync_page_slide(s, &published.view, tx);
    sync_shot_selection(s, &published.view, tx);
    s.fx.last = Some(Arc::new(published));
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
/// 玻璃变体用合成条纹桌面作背板,按 `glass_above` 钉在窗口底边或顶边;
/// `moving` 让合成桌面逐帧滚动,验证收起保持期内背板仍直播。
#[cfg(debug_assertions)]
pub(crate) fn snap_motion(
    reduce: bool,
    glass_above: Option<bool>,
    moving: bool,
    kind: MotionKind,
    output: String,
    frames: String,
) -> Result<(), String> {
    let mut s = shot_state(
        false,
        false,
        false,
        if matches!(
            kind,
            MotionKind::Typing | MotionKind::Flight | MotionKind::FlightPage
        ) {
            1
        } else {
            4
        },
        false,
    );
    s.fx.reduce = reduce;
    if kind == MotionKind::Difference {
        let mut published = (**s.fx.last.as_ref().unwrap()).clone();
        for (slot, text) in published.view.candidates.iter_mut().zip([
            "请问他家的联系电话到底是多少",
            "请问他家的联系邮箱到底是多少",
            "请问你家的联系电话到底是多少",
            "今晚有空一起去看电影吗",
        ]) {
            *slot = text.into();
        }
        let geom = geom_of(&mut s, &published.view, f32::INFINITY);
        s.fx.sel_rect = sel_rect_of(&s, &geom);
        s.fx.placement.panel.2 = geom.width as i32;
        s.fx.placement.panel.3 = geom.height as i32;
        s.geom = Some(geom);
        s.fx.last = Some(Arc::new(published));
    }
    let (x, y, w, _) = s.fx.placement.window;
    s.fx.placement.window = (x, y, w, WRAP_WINDOW_H as i32);
    if let Some(above) = glass_above {
        s.material = UiMaterial::Glass;
        s.fx.above = Some(above);
        s.transparency = true;
        shot_motion_surface(&mut s, 0);
    }
    // 时序来自 headless 虚拟钟;这是动效路径的证据,不是真实输入。
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        poll: Some(if moving {
            shot_live_motion_poll
        } else {
            match kind {
                MotionKind::Morph => shot_motion_poll,
                MotionKind::Reverse => shot_reverse_poll,
                MotionKind::Difference => shot_difference_poll,
                MotionKind::Typing => shot_typing_poll,
                MotionKind::Flight => shot_flight_poll,
                MotionKind::FlightPage => shot_flight_page_poll,
            }
        }),
        ..AppSpec::new(
            "Lueying Candidate Motion",
            (w as f32, WRAP_WINDOW_H),
            dead_init,
            view,
        )
    };
    let mut args = vec![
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
    ];
    if let Ok(trace) = std::env::var("LYMOTIONTRACE") {
        args.extend(["--trace".to_owned(), trace]);
    }
    App::new(spec)
        .window_options(rune::WindowOptions::default().transparent(true))
        .compositor(crate::ui::lens::LensFx::new())
        .init(move || s)
        .args(args)
        .try_run()
}

#[cfg(all(test, debug_assertions))]
#[test]
fn moving_chevron_is_the_live_click_target() {
    let mut state = shot_state(false, false, false, 4, false);
    state.fx.reduce = false;
    state.fx.above = Some(true);
    state.fx.placement.window.3 = WRAP_WINDOW_H as i32;
    state.fx.placement.panel.1 = state.fx.placement.window.3 - state.fx.placement.panel.3;
    let size = (state.fx.placement.window.2 as f32, WRAP_WINDOW_H);
    let mut runtime = rune::Runtime::new(state, view, size, rune::Env::new(true, 1.0));
    let arrow = |rt: &rune::Runtime<Candidate>| {
        let [lx, ly, lw, lh] = rt.presented("chev-left").unwrap().0;
        let [rx, ry, rw, rh] = rt.presented("chev-right").unwrap().0;
        (
            (lx + lw * 0.5 + rx + rw * 0.5) * 0.5,
            (ly + lh * 0.5 + ry + rh * 0.5) * 0.5,
        )
    };
    runtime.frame(0.0);
    let start = arrow(&runtime).1;
    for expanded in [true, false] {
        runtime.update(|s, tx| {
            shot_morph(s, 0.0, tx, false, expanded);
        });
        for _ in 0..6 {
            runtime.frame(1.0 / 60.0);
        }
        let (x, y) = arrow(&runtime);
        assert!(y < start);
        let [left, top, width, height] = runtime.state.state.candidate_drawn.get();
        assert!(x >= left && x < left + width && y >= top && y < top + height);
        if !expanded {
            assert!(y < runtime.state.fx.placement.panel.1 as f32);
        }
        let hit = runtime
            .element_at_with(x, y, rune::Pick::new().interactive(true))
            .unwrap();
        assert_eq!(hit.key(), Some("chev"));
    }
}

#[cfg(all(test, debug_assertions))]
#[test]
fn scrollable_grid_expands_long_labels_and_ellipsizes_overflow() {
    let long = "曾在夜色中捕捉微光";
    let very_long = "这个候选句子超过了整行能放下的内容需要保留首尾省略中间部分";
    let mut state = shot_state(false, true, false, 0, false);
    let mut view = state.fx.last.as_ref().unwrap().view.clone();
    view.candidates = [long, very_long]
        .into_iter()
        .chain(std::iter::repeat_n(long, panel::GRID_MAX))
        .map(String::from)
        .collect();
    let geom = geom_of(&mut state, &view, f32::INFINITY);
    let scroll = geom.spec.scroll.unwrap();
    assert!(scroll.len > scroll.cap);
    assert!(geom.spec.grid.len() < panel::GRID_MAX);
    assert_eq!(geom.grid_labels[0].text, long);
    assert!(geom.grid_cells[1].width() > geom.grid_cells[0].width());
    assert!(
        geom.grid_labels[1]
            .text
            .split_once('…')
            .is_some_and(|(head, tail)| {
                very_long.starts_with(head)
                    && very_long.ends_with(tail)
                    && !head.is_empty()
                    && !tail.is_empty()
            })
    );
}

#[cfg(all(test, debug_assertions))]
#[test]
fn grid_page_scroll_keeps_the_capsule_at_the_same_position() {
    let slot = 1;
    let mut state = shot_state(false, true, false, slot, false);
    state.fx.reduce = false;
    let mut published = (**state.fx.last.as_ref().unwrap()).clone();
    published
        .view
        .candidates
        .resize(2 * panel::GRID_MAX, "短词".into());
    // 下一屏的第二行有长词,首行同一个短词格仍与上一屏对齐。
    published.view.candidates[panel::GRID_MAX + panel::GRID_COLS] = "曾在夜色中捕捉一瞬微光".into();
    let geom = geom_of(&mut state, &published.view, f32::INFINITY);
    state.fx.sel_rect = sel_rect_of(&state, &geom);
    let size = (geom.width, geom.height);
    state.geom = Some(geom);
    state.fx.last = Some(Arc::new(published));
    let mut runtime = rune::Runtime::new(state, view, size, rune::Env::new(true, 1.0));
    runtime.frame(0.0);
    let before = runtime.presented("face").unwrap().0;

    for offset in [panel::GRID_MAX, 0, panel::GRID_MAX, 0] {
        runtime.update(|s, tx| {
            let mut published = (**s.fx.last.as_ref().unwrap()).clone();
            published.view.grid_scroll = offset;
            published.view.highlight = offset + slot;
            sync_shot_selection(s, &published.view, tx);
            s.fx.last = Some(Arc::new(published));
        });
        runtime.frame(1.0 / 60.0);
        assert_eq!(runtime.presented("face").unwrap().0, before);
    }
}

#[cfg(all(test, debug_assertions))]
#[test]
fn rapid_grid_scroll_keeps_candidate_text_full_size() {
    let mut state = shot_state(false, true, false, panel::GRID_MAX - 1, false);
    state.fx.reduce = false;
    let mut published = (**state.fx.last.as_ref().unwrap()).clone();
    published.view.candidates = (0..3 * panel::GRID_MAX)
        .map(|index| format!("候选{index:02}"))
        .collect();
    let geom = geom_of(&mut state, &published.view, f32::INFINITY);
    state.fx.sel_rect = sel_rect_of(&state, &geom);
    let size = (geom.width, geom.height);
    state.geom = Some(geom);
    state.fx.last = Some(Arc::new(published));
    let mut runtime = rune::Runtime::new(state, view, size, rune::Env::new(true, 1.0));
    runtime.frame(0.0);

    let mut scrolled_up = false;
    let mut scrolled_down = false;
    let directions = std::iter::repeat_n(1, panel::GRID_ROWS)
        .chain(std::iter::repeat_n(-1, 2 * panel::GRID_ROWS))
        .chain(std::iter::repeat_n(1, 2 * panel::GRID_ROWS));
    for direction in directions {
        let before = runtime.state.fx.last.as_ref().unwrap().view.grid_scroll;
        runtime.update(|s, tx| {
            let mut published = (**s.fx.last.as_ref().unwrap()).clone();
            let view = &mut published.view;
            let grid = panel::GridLayout::new(view.candidates.iter().map(String::as_str));
            let step = grid.step(view.highlight, view.grid_scroll, 0, direction);
            view.highlight = step.highlight;
            view.grid_scroll = step.scroll;
            sync_shot_selection(s, view, tx);
            s.fx.last = Some(Arc::new(published));
        });
        runtime.frame(1.0 / 60.0);
        let after = runtime.state.fx.last.as_ref().unwrap().view.grid_scroll;
        scrolled_up |= after < before;
        scrolled_down |= after > before;
        let words = runtime.elements().into_iter().filter(|node| {
            node.key
                .as_deref()
                .is_some_and(|key| key.starts_with("word-"))
        });
        let mut visible = 0;
        for word in words {
            assert!(!word.exiting, "ghost word while scrolling: {word:?}");
            assert_eq!(word.scale, 1.0, "word shrank while scrolling: {word:?}");
            assert_eq!(word.opacity, 1.0, "word faded while scrolling: {word:?}");
            assert!(
                (word.rect[1] - word.target[1]).abs() <= 1.0,
                "word lagged behind its row while scrolling: {word:?}"
            );
            visible += 1;
        }
        assert_eq!(visible, panel::GRID_MAX);
    }
    assert!(scrolled_up && scrolled_down);
}

#[cfg(all(test, debug_assertions))]
#[test]
fn scrollbar_follows_pointer_inside_a_row_and_releases_to_the_row() {
    let mut state = shot_state(false, true, false, 4, false);
    state.fx.reduce = false;
    let geom = state.geom.as_ref().unwrap();
    let scroll = geom.spec.scroll.unwrap();
    let (track, thumb) =
        panel::scrollbar_rects(scroll, geom.width, geom.height, &geom.metrics, true).unwrap();
    let size = (geom.width, geom.height);
    let mut runtime = rune::Runtime::new(state, view, size, rune::Env::new(true, 1.0));
    runtime.frame(0.0);
    let rendered_y = |rt: &rune::Runtime<Candidate>| rt.presented("grid-thumb").unwrap().0[1];
    let start = rendered_y(&runtime);
    let (x, y) = (thumb.center_x(), thumb.center_y());
    let delta = (track.height() - thumb.height()) * 0.25;
    runtime.pointer_down(x, y);
    runtime.frame(0.0);
    runtime.pointer_move(x, y + delta);
    runtime.frame(0.0);
    assert!((rendered_y(&runtime) - start - delta).abs() <= 1.0);
    assert_eq!(
        runtime
            .state
            .geom
            .as_ref()
            .unwrap()
            .spec
            .scroll
            .unwrap()
            .offset,
        scroll.offset
    );
    runtime.pointer_move(x, y + delta * 0.5);
    runtime.frame(0.0);
    assert!((rendered_y(&runtime) - start - delta * 0.5).abs() <= 1.0);
    runtime.pointer_up(x, y + delta * 0.5);
    runtime.frame(1.0 / 60.0);
    let settling = runtime.presented("grid-thumb").unwrap().0;
    assert!(settling[1] > start && settling[1] < start + delta * 0.5);
    let y = settling[1] + settling[3] * 0.5;
    runtime.pointer_down(x, y);
    runtime.frame(0.0);
    assert!((rendered_y(&runtime) - settling[1]).abs() <= 1.0);
    runtime.pointer_move(x, y + delta * 0.5);
    runtime.frame(0.0);
    assert!((rendered_y(&runtime) - settling[1] - delta * 0.5).abs() <= 1.0);
    runtime.pointer_up(x, y + delta * 0.5);
    for _ in 0..60 {
        runtime.frame(1.0 / 60.0);
    }
    assert!(runtime.state.fx.scroll_drag.is_none());
    assert!((rendered_y(&runtime) - start).abs() <= 1.0);
}
