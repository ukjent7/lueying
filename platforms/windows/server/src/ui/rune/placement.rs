//! 候选窗摆位、背板捕获/发布与场景提交。

use lueying_server::work_area;

use super::*;

#[cfg(test)]
mod tests;

/// 组合结束或没有候选可画:reduce 直接停靠;否则窗口留在原地淡出,
/// 到期由轮询停靠。后续键补上内容时,fresh 会取消排队中的 Hide。
pub(super) fn retract(s: &mut Candidate, tx: &mut Tx) {
    s.fx.scroll_drag = None;
    if s.fx.reduce || s.fx.last.is_none() {
        s.fx.clear();
        park(s);
        return;
    }
    s.fx.caret_hold = None;
    if !s.fx.fading() {
        s.fx.presence = Presence::FadingOut(s.fx.now + HIDE_FADE.as_secs_f64());
        s.fx.menu = Menu::Closed;
        s.fx.hover = None;
        if let Some(handle) = HANDLE.get() {
            handle.set_input(OverlayInput::None);
            handle.fade_out(HIDE_FADE);
        }
        tx.wake_after(HIDE_FADE + Duration::from_millis(40));
    }
    publish_state(s, None);
}

/// 选中矩形变化是否值得走弹簧。固定条翻页不飞:胶囊会盖住别的候选,
/// 那一拍由页级 stage 整页推入。同页换高亮、形态切换、棋盘滚动,
/// 以及同槽换字把胶囊撑宽或收窄(我→我们),都走弹簧。
fn selection_animates(
    previous: Option<&SessionView>,
    current: &SessionView,
    form_changed: bool,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    // 固定条翻页:内容与选中同帧落在新页里,不跨页飞。
    if !previous.expanded && !current.expanded && previous.page != current.page {
        return false;
    }
    if previous.highlight != current.highlight {
        return true;
    }
    if form_changed {
        return true;
    }
    if previous.expanded && current.expanded && previous.grid_scroll != current.grid_scroll {
        return true;
    }
    previous.candidates.get(previous.highlight) != current.candidates.get(current.highlight)
}

/// 当前真正画出来的那一窗候选。横排展开是棋盘滚动窗,其余是当前页。
fn drawn_range(s: &Candidate, view: &SessionView) -> std::ops::Range<usize> {
    let (layout, _, _) = place::ui_options(&s.state);
    let len = view.candidates.len();
    if view.expanded && matches!(layout, UiLayout::Horizontal) {
        panel::GridLayout::new(view.candidates.iter().map(String::as_str)).window(view.grid_scroll)
    } else {
        panel::page_bounds(view.page, view.page_size, len)
    }
}

/// 同一形态里,屏幕上的词变了。翻页和条↔棋盘不算:那两拍另有舞台。
fn visible_words_changed(s: &Candidate, previous: &SessionView, current: &SessionView) -> bool {
    if !previous.expanded && !current.expanded && previous.page != current.page {
        return false;
    }
    if previous.expanded != current.expanded {
        return false;
    }
    let before = drawn_range(s, previous);
    let after = drawn_range(s, current);
    previous.candidates.get(before) != current.candidates.get(after)
}

/// 同步选中胶囊目标。同页换字即使宽度没变也要播字的淡入;
/// 翻页、首轮与即时模式不在这里开启动画。
pub(super) fn sync_selection(
    s: &mut Candidate,
    view: &SessionView,
    next: Option<Rect>,
    fresh: bool,
    instant: bool,
    tx: &mut Tx,
) {
    let previous = s.fx.last.as_ref().map(|last| &last.view);
    let words_changed =
        !fresh && !instant && previous.is_some_and(|prev| visible_words_changed(s, prev, view));
    if next != s.fx.sel_rect {
        let animate = !fresh
            && !instant
            && next.is_some()
            && s.fx.sel_rect.is_some()
            && (selection_animates(previous, view, s.fx.form_changed) || words_changed);
        if animate {
            tx.animated();
            // 同页换高亮:上一格在胶囊飞走前继续浮在蓝底上。时长就是
            // 胶囊自己的 SETTLE,不另定。
            if let Some(prev) = previous
                && prev.highlight != view.highlight
            {
                let hold = f64::from(rune::tok::motion::SETTLE.duration);
                s.fx.lifted = Some((prev.highlight, s.fx.now + hold));
                tx.wake_after(Duration::from_secs_f64(hold));
            }
        }
        s.fx.sel_rect = next;
    } else if words_changed && !fresh && !instant {
        // 同宽换字(掠影→略影)胶囊不动,字本身仍要淡入。
        tx.animated();
    }
}

/// 固定条翻页的页级事务。页内容与选中胶囊一起进入按页重建的 stage,
/// 旧页整体退出;减动效/关闭特效/展开棋盘不做空间滑动。
pub(super) fn sync_page_slide(s: &mut Candidate, view: &SessionView, tx: &mut Tx) {
    let changed = s.effects()
        && !s.fx.reduce
        && !view.expanded
        && s.fx
            .last
            .as_ref()
            .is_some_and(|last| !last.view.expanded && last.view.page != view.page);
    if changed {
        s.fx.page_epoch = s.fx.page_epoch.wrapping_add(1);
        s.fx.hover = None;
        s.fx.lifted = None;
        tx.animated();
    }
}

/// 一轮摆位:脚本补丁到了就应用;版本变了就摆位与出内容。
pub(super) fn place(s: &mut Candidate, tx: &mut Tx, instant_motion: bool) {
    let Some(published) = place::snapshot(&s.state) else {
        retract(s, tx);
        return;
    };
    let view = &published.view;
    s.private = published.private;
    // 组合在但没有候选可画(裸 v/u 的表达式与问字空档、v1x 打到运算
    // 符还没出结果):空条渲染出来就是一根牙签。按组合结束同一条路径
    // 收起;键补上候选时 fresh 取消排队中的 Hide,候选窗正常出现。
    if view.candidates.is_empty() && published.readings.is_none() {
        retract(s, tx);
        return;
    }
    // 新组句还没收到光标时,不复显上一轮窗口,也不提前启动入场。
    if view.caret.is_none() {
        s.fx.clear();
        park(s);
        return;
    }
    let active_session = s.state.active.get();
    let session_changed = s.fx.session != Some(active_session);
    if session_changed {
        s.fx.caret_hold = None;
    }
    let fresh = session_changed || s.fx.last.is_none() || s.fx.fading();
    if fresh {
        s.fx.session = Some(active_session);
        s.comp = s.comp.wrapping_add(1);
        // 新组合撞上进半路的淡出:handle.show 取消排队中的 Hide 请求。
        // 不取消的话,s.visible 仍为真、show() 提前返回,fade_out
        // 照常跑完——这一条组合的候选窗从头到尾不会出现。
        if s.fx.fading()
            && let Some(handle) = HANDLE.get()
        {
            handle.show();
        }
        // 新一次组合重新判断候选窗朝向;候选行数变化时不会上下翻跳。
        s.fx.above = None;
        s.fx.page_epoch = 0;
        s.fx.lifted = None;
        s.fx.caret_hold = None;
        s.fx.glass_collapse = None;
        s.fx.menu = Menu::Closed;
        s.fx.hover = None;
        s.fx.since = Some(s.fx.now);
        // 入场过渡只在 animated 提交里播;这一条提交把它打出来。
        tx.animated();
    }
    s.fx.presence = Presence::Idle;
    // 挂起中的可疑光标始终与「已接受原点」比较,不能拿上一份被挂起的
    // 报告当新基线。返回/右移/删除取消;另一个仍可疑的左移只重置复核期。
    let mut holding = s.fx.caret_hold.take();
    let mut released = false;
    if let Some(mut hold) = holding
        && let Some(report) = view.caret
    {
        match hold_decision(hold, report, view.raw.len(), s.fx.now) {
            HoldDecision::Accept => holding = None,
            HoldDecision::Release => {
                holding = None;
                released = true;
            }
            HoldDecision::Hold => holding = Some(hold),
            HoldDecision::Restart => {
                hold.rect = report;
                hold.at = s.fx.now;
                tx.wake_at(hold.at + CARET_HOLD.as_secs_f64());
                holding = Some(hold);
            }
        }
    }
    // 组合没变短而锚点左移:多半是宿主排版中途的陈旧测量,退化宿主还
    // 会落到组合行框或视图左缘,直接上屏就是打字时偶发的一帧左抽。挂
    // 起一拍:期间更新的报告照常覆盖;没人覆盖就按持久移动放行。
    let mut fresh_hold = None;
    if holding.is_none()
        && !released
        && !fresh
        && let Some(new) = view.caret
        && let Some((old, old_len)) =
            s.fx.last
                .as_ref()
                .and_then(|last| last.view.caret.map(|caret| (caret, last.view.raw.len())))
        && new.0.min(new.2) < old.0.min(old.2)
        && view.raw.len() >= old_len
    {
        fresh_hold = Some(CaretHold {
            rect: new,
            at: s.fx.now,
            origin: old,
            origin_len: old_len,
        });
        tx.wake_at(s.fx.now + CARET_HOLD.as_secs_f64());
    }
    s.fx.caret_hold = fresh_hold.or(holding);
    // 绘制几何只算一份:摆位(宽高)、命中与控件树共用。挂起回合用
    // 沿用摆位对应的缩放;正常回合先按新光标换缩放再量。
    let effective_caret = s.fx.caret_hold.map(|hold| hold.origin).or(view.caret);
    if let Some((l, _, r, b)) = effective_caret {
        s.scale = place::scale_at(l.min(r), b);
    }
    // 条宽夹进光标所在屏的工作区:容量与最终窗口宽度必须按同一份算。
    let available = effective_caret.map_or(f32::INFINITY, |(l, _, r, b)| {
        let work = place::work_area_at(l.min(r), b);
        (work.right - work.left).max(1) as f32
    });
    let mut geom = geom_of(s, view, available);
    if view.candidates.is_empty() {
        // Reserve one non-selectable status line even in the vertical layout.
        geom.height = panel::rows_height(1, &geom.metrics);
        geom.fit = view.page_size;
    }
    // 展开/收起是形态变化;先记下来,选中同步需要据此决定是否飞胶囊。
    let toggled = !fresh
        && s.fx
            .last
            .as_ref()
            .is_some_and(|last| last.view.expanded != view.expanded);
    s.fx.form_changed = toggled;
    if fresh || toggled || !geom.spec.expand || geom.spec.scroll.is_none() {
        s.fx.scroll_drag = None;
    }
    let dragging = s.fx.scroll_drag.is_some();
    let instant_motion = instant_motion || dragging;
    // 页级 stage 在提交内容前换 key;翻页内容与选中一起滑。
    sync_page_slide(s, view, tx);
    // 选中矩形只是记录:胶囊元素 keyed 持久,矩形渐变由 Rune 原生
    // motion 推进;是否开启动画事务集中由 sync_selection 判定。
    let cur_sel = sel_rect_of(s, &geom);
    if geom.grid_scrolled {
        s.fx.lifted = None;
    }
    sync_selection(
        s,
        view,
        cur_sel,
        fresh,
        instant_motion || geom.grid_scrolled,
        tx,
    );
    // 挂起回合也用 accepted caret 重新计算:条/棋盘尺寸、缩放与翻边随
    // 当前内容更新,只是不按可疑新坐标移动锚点。
    let placement = rect_for_caret(s, view, &geom, effective_caret);
    if placement.panel.2 == 0 {
        // 独占全屏:停靠窗口,并清掉冻结内容,
        // 下一次组合按新组合出现,不会接着上一次的状态。
        s.fx.presence = Presence::Idle;
        s.fx.last = None;
        s.fx.sentence_reveal
            .step(sentence_diff::RevealEvent::Reset, tx);
        park(s);
        return;
    }
    let same_rows = s.geom.as_ref().is_some_and(|old| {
        old.spec.grid.iter().map(|c| (c.index, &c.text)).eq(geom
            .spec
            .grid
            .iter()
            .map(|c| (c.index, &c.text)))
    });
    if toggled
        && geom.spec.expand
        && !instant_motion
        && geom.grid_labels.iter().any(|l| l.marker.is_some())
    {
        s.fx.sentence_reveal
            .step(sentence_diff::RevealEvent::Expand { now: s.fx.now }, tx);
    } else if fresh || toggled || !geom.spec.expand || instant_motion || !same_rows {
        s.fx.sentence_reveal
            .step(sentence_diff::RevealEvent::Reset, tx);
    }
    // 展开/收起:面板矩形在这一提交里变化,交给 Rune 的布局弹簧;
    // 手搓的逐帧改高整套删除。
    if toggled {
        begin_glass_collapse(s, placement, view.expanded, instant_motion);
        tx.animated();
        // 槽位重排后旧的悬停坐标已失效;箭头在棋盘里换了格子。
        s.fx.hover = None;
    }
    // 同页换高亮、换字由上面的同步开启动画;翻页不飞胶囊。
    // 棋盘滚动起点变化:animated 提交让滑块沿布局弹簧行进去——行进
    // 时后缘欠阻尼,撞端过冲即压缩、回弹复原。poll 引发的提交默认
    // 全部即时落地,必须显式要动画,否则滑块瞬移而原生果冻不播。
    if !instant_motion && s.effects() && !fresh && geom.grid_scrolled {
        tx.animated();
    }
    if dragging {
        tx.instant();
    }
    s.fx.placement = placement;
    // 徽标按候选窗的目标矩形避让。
    *s.state
        .candidate_rect
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(placement.panel);
    layout(s, placement.window);
    if !s.private {
        submit_scene(s, view);
    }
    publish_state(s, Some(view));
    // 先落内容再出帧;淡出期间用的就是这份冻结内容,与发布队列共享一份。
    s.geom = Some(geom);
    s.fx.last = Some(published);
    show(s);
    if let Some(handle) = HANDLE.get() {
        handle.set_input(OverlayInput::Regions);
    }
}

/// 背板覆盖区:一次采样覆盖的屏幕物理矩形与当时圆角;收起保持期沿用旧的大区。
#[derive(Clone, Copy)]
pub(super) struct BackdropArea {
    pub(super) rect: (i32, i32, i32, i32),
}

/// 收起保持:过期时间、该次提交的窗口矩形与保持的大采样区;区内背板照常直播。
pub(super) struct GlassCollapse {
    pub(super) until: f64,
    pub(super) window: (i32, i32, i32, i32),
    pub(super) area: BackdropArea,
}

/// 一次摆位:overlay 窗口与面板内容各自的屏幕物理矩形。
/// 同属一次摆放,只整体赋值;拆成两个字段的旧写法在移动瞬间会错位。
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Placement {
    /// overlay 窗口矩形;背板捕获与内容偏移用它。
    pub(super) window: (i32, i32, i32, i32),
    /// 面板内容矩形;回落点击转发与扩展发布的矩形用它。
    pub(super) panel: (i32, i32, i32, i32),
}

/// 候选面板圆角:固定条用胶囊,展开与竖排用独立面板圆角。
pub(super) fn candidate_radius(rect: (i32, i32, i32, i32), geom: &Geom) -> f32 {
    panel::surface_radius(
        geom.spec.is_strip(),
        rect.2 as f32,
        rect.3 as f32,
        geom.metrics.scale(),
    )
}

/// 一份待复核的光标矩形(屏幕物理像素)与挂起起点。
#[derive(Clone, Copy)]
pub(super) struct CaretHold {
    pub(super) rect: (i32, i32, i32, i32),
    pub(super) at: f64,
    origin: (i32, i32, i32, i32),
    origin_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldDecision {
    Accept,
    Hold,
    Release,
    Restart,
}

/// 挂起复核的纯判定:所有替换报告都与 accepted origin 比较,不与被挂起
/// 报告本身比较。返回/右移/删除取消;同一报告到期才放行。
fn hold_decision(
    hold: CaretHold,
    report: (i32, i32, i32, i32),
    raw_len: usize,
    now: f64,
) -> HoldDecision {
    let left = |rect: (i32, i32, i32, i32)| rect.0.min(rect.2);
    if raw_len < hold.origin_len || report == hold.origin || left(report) >= left(hold.origin) {
        return HoldDecision::Accept;
    }
    if report == hold.rect {
        return if now >= hold.at + CARET_HOLD.as_secs_f64() {
            HoldDecision::Release
        } else {
            HoldDecision::Hold
        };
    }
    if left(report) < left(hold.origin) {
        return HoldDecision::Restart;
    }
    HoldDecision::Accept
}

/// 光标位置算出的摆位;宽为 0 表示这次不弹。
/// 横排窗口恒为展开棋盘的尺寸,条贴光标侧,其余区域透明且指针穿透;
/// 竖排窗口与面板同矩形。几何(宽高、自适应条数)取摆位前算好的那
/// 一份,不再重测。
fn rect_for_caret(
    s: &mut Candidate,
    view: &SessionView,
    geom: &Geom,
    caret: Option<(i32, i32, i32, i32)>,
) -> Placement {
    let (layout, _, _) = place::ui_options(&s.state);
    let host_pid = (s.state.active.get() >> 32) as u32;
    let Some((l, t, r, b)) = caret else {
        s.fx.above = None;
        s.state.candidate_above.store(false, Ordering::Relaxed);
        return Placement::default();
    };
    let left = l.min(r);
    let s_factor = geom.metrics.scale();
    if geom.fit != view.page_size {
        let session = s.state.active.get();
        let _ = imp::handle(
            &s.state,
            Request::SetPageSize {
                session,
                size: geom.fit,
            },
        );
    }
    // 窗口宽高都夹进光标所在屏的工作区;只夹宽时,比工作区更高的窗口
    // (横排恒高棋盘、大字号、竖屏缩放)会从下缘溢出屏幕。
    let work = place::work_area_at(left, b);
    let work = work_area::Rect::new(work.left, work.top, work.right, work.bottom);
    let (w, h) = work_area::clamp_size(geom.width as i32, geom.height as i32, work);
    let gap = (place::CARET_GAP * s_factor) as i32;
    // 独占全屏/无边框全屏里不弹候选窗,否则会盖在游戏画面上。
    let hidden = place::foreground_fullscreen_at(left, b, host_pid);
    if hidden {
        return Placement::default();
    }
    let horizontal = matches!(layout, UiLayout::Horizontal);
    if horizontal {
        // 横排:窗口恒为棋盘高度;条贴光标侧,展开向上/向下长满整窗。
        let (w, h_win) = work_area::clamp_size(w, (WRAP_WINDOW_H * s_factor) as i32, work);
        // 面板不能比窗口高:收起时窗口小、面板高会画出窗口外。
        let h = h.min(h_win);
        let below = b + gap;
        let above = t - gap - h_win;
        // 同一次组合内优先留在已选的一侧;只有这一侧放不下才翻边。
        // 副屏可以位于主屏上方,`top` 是负数,不能直接 `.max(0)`。
        let fits_below = below + h_win <= work.bottom;
        let fits_above = above >= work.top;
        let prefer_above = match s.fx.above {
            Some(previous) if previous && fits_above => true,
            Some(previous) if !previous && fits_below => false,
            _ => !fits_below && fits_above,
        };
        s.fx.above = Some(prefer_above);
        // 徽标据此躲到候选窗的另一侧,两者不互相遮挡。
        s.state
            .candidate_above
            .store(prefer_above, Ordering::Relaxed);
        let (x, y) = work_area::clamp_origin(
            left,
            if prefer_above { above } else { below },
            (w, h_win),
            work,
        );
        let body_y = if prefer_above { y + h_win - h } else { y };
        Placement {
            window: (x, y, w, h_win),
            panel: (x, body_y, w, h),
        }
    } else {
        // 竖排:窗口与面板同矩形,自然高度随行数。
        let below = b + gap;
        let over = t - h - gap;
        let fits_below = below + h <= work.bottom;
        let fits_above = over >= work.top;
        let prefer_above = match s.fx.above {
            Some(previous) if previous && fits_above => true,
            Some(previous) if !previous && fits_below => false,
            _ => !fits_below && fits_above,
        };
        s.fx.above = Some(prefer_above);
        s.state
            .candidate_above
            .store(prefer_above, Ordering::Relaxed);
        let rect = work_area::contain(left, if prefer_above { over } else { below }, w, h, work);
        let rect = (rect.left, rect.top, rect.width(), rect.height());
        Placement {
            window: rect,
            panel: rect,
        }
    }
}

/// 当前视图的绘制几何;摆位、命中测试与控件树共用同一份。
pub(super) fn geom_of(s: &mut Candidate, view: &SessionView, available_width: f32) -> Geom {
    let (layout, scale, width) = {
        let cfg = s.state.config.read().unwrap_or_else(|p| p.into_inner());
        (
            cfg.ui_layout,
            cfg.candidate_scale() * s.scale,
            cfg.ui_candidate_width,
        )
    };
    let metrics = Metrics::scaled(scale);
    let grid_layout = (view.expanded && matches!(layout, UiLayout::Horizontal))
        .then(|| panel::GridLayout::new(view.candidates.iter().map(String::as_str)));
    // 设置页拉长的条宽只是 100% 下的值,等比缩放与工作区宽度都在这里兑现。
    let width = (width * scale).min(available_width);
    let (mut spec, fit) = place::spec_of(view, layout, &metrics, width, s, grid_layout.as_ref());
    spec.max_text_width = MAX_TEXT_WIDTH * scale;
    // 竖排宽度按全量候选估,翻页时保持同一宽;横排/棋盘宽度固定,
    // 交给 panel_width。终值回写 spec,后续行矩形与命中共用。
    if matches!(spec.layout, panel::Layout::Column) {
        spec.width = panel::measure_items_width(
            view.candidates.iter().enumerate().map(|(index, text)| {
                (
                    text.as_str(),
                    view.hints.get(index).map_or("", String::as_str),
                )
            }),
            &metrics,
            s,
        );
    }
    let width = panel::panel_width(&spec, &metrics, s);
    spec.width = width;
    let grid_cells = if spec.expand {
        panel::grid_cells(&spec, &metrics, s)
    } else {
        Vec::new()
    };
    let grid_scrolled = s
        .geom
        .as_ref()
        .and_then(|old| old.spec.scroll)
        .zip(spec.scroll)
        .is_some_and(|(old, new)| old.offset != new.offset);
    let reference = sentence_diff::reference(&spec.grid);
    let grid_labels = spec
        .grid
        .iter()
        .zip(&grid_cells)
        .map(|(item, rect)| sentence_diff::grid_label(s, reference, &item.text, *rect, &metrics))
        .collect();
    Geom {
        width,
        height: panel::panel_height(&spec, &metrics, s),
        spec,
        grid_layout,
        grid_cells,
        grid_labels,
        grid_scrolled,
        metrics,
        fit,
    }
}

/// 摆位并把表面尺寸对上;矩形是屏幕物理像素。
fn layout(s: &mut Candidate, rect: (i32, i32, i32, i32)) {
    if rect.2 <= 0 || rect.3 <= 0 {
        return;
    }
    if let Some(handle) = HANDLE.get() {
        handle.set_placement(Some(placement_rect(rect, s.scale)));
    }
}

/// 物理矩形 → placement 的主屏本地逻辑坐标;徽标与候选窗共用。
pub(crate) fn placement_rect(rect: (i32, i32, i32, i32), scale: f32) -> OverlayPlacement {
    let ((ox, oy), ps) = place::primary_basis();
    OverlayPlacement::Rect {
        x: (rect.0 - ox) as f32 / ps,
        y: (rect.1 - oy) as f32 / ps,
        width: rect.2 as f32 / scale,
        height: rect.3 as f32 / scale,
    }
}

/// 挪到屏幕外并隐藏;停靠点按当前虚拟桌面算。
pub(super) fn park(s: &mut Candidate) {
    s.fx.caret_hold = None;
    // mimalloc 的缓存页默认留着不还 OS;候选窗收起即输入间歇,
    // 趁空闲把本线程堆的空闲段还给系统,压住常驻内存水位。
    unsafe { libmimalloc_sys::mi_collect(true) };
    if s.visible
        && let Some(handle) = HANDLE.get()
    {
        handle.hide();
    }
    s.visible = false;
    let (x, y) = place::park_point();
    if let Some(handle) = HANDLE.get() {
        handle.set_placement(Some(placement_rect((x, y, 1, 1), s.scale)));
    }
    *s.state
        .candidate_rect
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
    s.state.candidate_drawn.set([0.0; 4]);
    s.backdrop = None;
    s.backdrop_read = None;
    s.backdrop_spare.clear();
    s.fx.sel_rect = None;
    publish_state(s, None);
}

/// 首帧真正提交后再显示;无焦点显示,不抢宿主焦点。
fn show(s: &mut Candidate) {
    if s.visible {
        return;
    }
    if let Some(handle) = HANDLE.get() {
        handle.show();
    }
    s.visible = true;
}

/// 同窗口收起且已有更高的背板:在弹簧收尾期内保持大采样区,到期重采。
pub(super) fn begin_glass_collapse(
    s: &mut Candidate,
    next: Placement,
    expanded: bool,
    instant_motion: bool,
) {
    let retain = !expanded
        && !instant_motion
        && s.material.is_glass()
        && !s.private
        && s.transparency
        && s.fx.placement.window == next.window
        && s.backdrop
            .as_ref()
            .is_some_and(|p| p.size().1 > next.panel.3 as u32);
    s.fx.glass_collapse = if retain {
        s.geom.as_ref().map(|_geom| GlassCollapse {
            until: s.fx.now + GLASS_COLLAPSE_HOLD,
            window: next.window,
            area: BackdropArea {
                rect: s.fx.placement.panel,
            },
        })
    } else {
        None
    };
}

/// 当前背板覆盖区:收起保持期内沿用收起前的大区,其余按当前面板矩形。
pub(super) fn backdrop_area(s: &mut Candidate) -> Option<BackdropArea> {
    if let Some(hold) = &s.fx.glass_collapse
        && s.fx.now < hold.until
        && !s.fx.reduce
        && s.fx.placement.window == hold.window
        && s.backdrop.is_some()
    {
        return Some(hold.area);
    }
    s.fx.glass_collapse = None;
    let rect = s.fx.placement.panel;
    Some(BackdropArea { rect })
}

/// 抓取面板矩形外扩折射带宽的桌面像素,过液体玻璃光学后作为玻璃背板;
/// 每帧重捕,背景变动跟随。面板外的空带不铺像素,直接透出真桌面。
pub(super) fn capture_backdrop(s: &mut Candidate) -> bool {
    let Some(area) = backdrop_area(s) else {
        return s.drop_backdrop();
    };
    let (x, y, w, h) = area.rect;
    if w <= 0 || h <= 0 {
        return s.drop_backdrop();
    }
    let pad = capture_pad(s.scale);
    let reuse = std::mem::take(&mut s.backdrop_spare);
    let Some((raw_w, raw_h, raw)) = crate::ui::material::capture_rect(
        x - pad,
        y - pad,
        (w + 2 * pad) as u32,
        (h + 2 * pad) as u32,
        reuse,
    ) else {
        // 采样失败:旧桌面截图不能继续冒充当前玻璃。
        return s.drop_backdrop();
    };
    apply_backdrop(s, area, pad, raw_w, raw_h, raw)
}

/// 背板捕获的外扩量(物理像素):盖住 lens 棱缘折射的采样半径,棱缘
/// 才有真实桌面可采,不落到透明外边。bevel 14pt 的位移在 2x 下约
/// 28px,留到 22pt 等量;捕获成本随面积线性,这点外扩可忽略。
pub(crate) fn capture_pad(scale: f32) -> i32 {
    lueying_server::candidate_panel::capture_pad(scale)
}

/// 原图送入 GPU 做折射。边缘光采外扩环,候选字的墨色采面板内部;
/// 保留大采样区时,即使像素未变,当前面板也可能换到其中另一块。
pub(super) fn apply_backdrop(
    s: &mut Candidate,
    area: BackdropArea,
    pad: i32,
    raw_w: u32,
    raw_h: u32,
    raw: Vec<u8>,
) -> bool {
    let (x, y, w, h) = s.fx.placement.panel;
    let ink_changed = s.glass_ink.update(
        &raw,
        (raw_w, raw_h),
        (x - area.rect.0 + pad, y - area.rect.1 + pad, w, h),
        s.frost,
    );
    if s.backdrop
        .as_ref()
        .and_then(|pixels| pixels.with_rgba(|w, h, old| (w, h) == (raw_w, raw_h) && old == raw))
        .unwrap_or(false)
    {
        s.backdrop_spare = raw;
        return ink_changed;
    }
    let env = crate::ui::material::ring_luma(&raw, raw_w, raw_h, pad);
    let env_changed = s.glass_env != env;
    s.glass_env = env;
    let (changed, old) = crate::ui::material::set_stream(&mut s.backdrop, (raw_w, raw_h), raw);
    s.backdrop_spare = old;
    changed || env_changed || ink_changed
}

/// 把候选窗的当前状态发布给订阅的原生扩展;内容没变就不发。
/// 受限输入不向扩展发布任何候选状态。
pub(super) fn publish_state(s: &mut Candidate, view: Option<&SessionView>) {
    let (x, y, w, h) = s.fx.placement.panel;
    if s.private {
        s.sent = None;
        return;
    }
    let mut state = lueying_ext::proto::candidate::CandidateState {
        visible: s.visible,
        composing: view.is_some(),
        rect: [x, y, w, h],
        ..Default::default()
    };
    if let Some(view) = view {
        state.raw.clone_from(&view.raw);
        state.page = view.page;
        state.page_size = view.page_size;
        state.highlight = view.highlight;
        state.candidates.clone_from(&view.candidates);
    }
    if s.sent.as_ref() == Some(&state) {
        return;
    }
    s.state.ext.publish_candidates(state.clone());
    s.sent = Some(state);
}

/// 把场景发给外观扩展;主题色与私密标记都带上。
fn submit_scene(s: &Candidate, view: &SessionView) {
    let now = s.fx.now;
    let (_, _, accent) = place::ui_options(&s.state);
    let appearance = s.appearance;
    let high_contrast = matches!(appearance, lueying_server::theme::Appearance::HighContrast);
    let colors = match s.script_accent {
        Some(rgb) if !high_contrast => lueying_server::theme::colors_with_accent(appearance, rgb),
        _ => lueying_server::theme::colors_with(appearance, accent),
    };
    let page_size = view.page_size.max(1);
    let page = panel::page_bounds(view.page, page_size, view.candidates.len());
    let candidates = page.len();
    let selected = if candidates == 0 {
        0
    } else {
        view.highlight
            .saturating_sub(page.start)
            .min(candidates - 1)
    };
    let scene = lueying_ext::proto::SceneIn {
        composing: true,
        page: (view.page + 1) as u32,
        pages: view.candidates.len().div_ceil(page_size).max(1) as u32,
        candidates: candidates as u32,
        selected: selected as u32,
        accent: colors.accent,
        dark: matches!(appearance, lueying_server::theme::Appearance::Dark),
        high_contrast,
        reduce_motion: s.fx.reduce,
        time: s.clock(now),
        anim: s.anim(now),
        private: s.private,
        ..lueying_ext::proto::SceneIn::default()
    };
    s.state.ext.submit_scene(scene);
}
