//! 设置页弹层、无头快照与自检。

use super::*;

/// 主窗内的弹层:全窗 scrim + 居中卡片,四种弹层共用。
pub(super) fn overlay_scene(
    s: &State,
    overlay: &Overlay,
    kit: &Kit,
    colors: &Colors,
    prefs: &PageColors,
    appearance: theme::Appearance,
    layers: &mut Vec<El>,
) {
    let (key, title, body): (&str, String, Vec<El>) = match overlay {
        Overlay::None => return,
        Overlay::Extension(id) => {
            store::detail(s, id, kit, colors, prefs, appearance, layers);
            return;
        }
        Overlay::Picker {
            title,
            items,
            action,
        } => {
            // 原生 listbox:方向键巡游焦点,回车/空格确认,焦点与悬停共用一处高亮。
            let n = items.len();
            let mut list = col()
                .key("items")
                .role("listbox")
                .label(title.clone())
                .focus_group()
                .w_full()
                .gap(3.0);
            for (i, item) in items.iter().enumerate() {
                let label = item.clone();
                let picked = *action;
                let row = row()
                    .key(format!("item-{i}"))
                    .role("option")
                    .label(label.clone())
                    .position_in_set(i + 1, n)
                    .focusable(true)
                    .focus_selected(i == 0)
                    .focus_highlight(color(colors.hover))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .radius(8.0)
                    .on_press(move |s: &mut State| pick(s, picked, i))
                    .child(
                        text(label)
                            .font(TextStyle::new(13.0, 400.0))
                            .color(color(colors.text))
                            .truncate(),
                    );
                // 弹层打开先落第一行;无 autofocus 也会落第一个 Tab 停靠点,写上更明确。
                list = list.child(if i == 0 { row.autofocus() } else { row });
            }
            (
                "picker",
                title.clone(),
                vec![
                    list.scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .max_h(340.0),
                ],
            )
        }
        Overlay::Secret { title, .. } => (
            "secret",
            format!("扩展密钥 · {title}"),
            vec![
                text("只保存在本机;留空并保存即删除")
                    .font(TextStyle::new(11.0, 400.0))
                    .color(color(colors.text_secondary)),
                TextInput::new(&s.secret)
                    .width(None)
                    .secure()
                    .label(format!("扩展密钥 · {title}"))
                    .description("只保存在本机;留空并保存即删除")
                    .on_edit(|s: &mut State| &mut s.secret)
                    .build(kit),
            ],
        ),
        Overlay::Text { title, .. } => (
            "text",
            title.clone(),
            vec![
                TextArea::new(&s.text)
                    .width(None)
                    .max_height(320.0)
                    .label(title.clone())
                    .on_edit(|s: &mut State| &mut s.text)
                    .build(kit),
            ],
        ),
        Overlay::Confirm { title, message, .. } => (
            "confirm",
            title.clone(),
            vec![
                text(message.clone())
                    .font(TextStyle::new(13.0, 400.0).lh(20.0))
                    .color(color(colors.text)),
            ],
        ),
    };
    let card = dialog_card(key, &title, body, overlay_actions(kit, overlay), colors);
    // 高对比用不透明系统窗口色遮住背景,普通黑瓷保留原遮挡层。
    let scrim = if matches!(appearance, theme::Appearance::HighContrast) {
        color(colors.bg)
    } else {
        Color::BLACK.alpha(0.42)
    };
    mount_overlay(key, card, layers, scrim);
}

/// 弹层底部的取消与确认/保存按钮。
pub(super) fn overlay_actions(kit: &Kit, overlay: &Overlay) -> El {
    let cancel = KitButton::new("取消")
        .variant(ButtonVariant::Outline)
        .on_press(|s: &mut State| {
            let cancelled_install = matches!(
                &s.overlay,
                Overlay::Confirm {
                    action: ConfirmAction::Install,
                    ..
                }
            );
            s.overlay = Overlay::None;
            if cancelled_install {
                // 取消安装不动 Available 状态,只给一句可见反馈。
                s.core
                    .settings
                    .say(Notice::Info, "已取消安装,可以再点「安装」重试");
            }
        })
        .build(kit);
    let confirm = match overlay {
        Overlay::Picker { .. } | Overlay::Extension(_) | Overlay::None => el(),
        Overlay::Confirm { action, .. } => {
            let label = match action {
                ConfirmAction::Install => "安装更新",
                ConfirmAction::Consent { .. } => "同意",
            };
            KitButton::new(label)
                .variant(ButtonVariant::Contrast)
                .on_press(|s: &mut State| {
                    let Overlay::Confirm { action, .. } = &s.overlay else {
                        return;
                    };
                    let action = action.clone();
                    confirm(s, action);
                })
                .build(kit)
        }
        Overlay::Secret { ext, key, .. } => {
            let ext = ext.clone();
            let key = key.clone();
            KitButton::new("保存")
                .variant(ButtonVariant::Contrast)
                .on_press(move |s: &mut State| save_secret(s, ext.clone(), key.clone()))
                .build(kit)
        }
        Overlay::Text { path, kind, .. } => {
            let path = path.clone();
            let kind = *kind;
            KitButton::new("保存")
                .variant(ButtonVariant::Contrast)
                .on_press(move |s: &mut State| save_text(s, path.clone(), kind))
                .build(kit)
        }
    };
    row().gap(8.0).child(cancel).child(confirm)
}

pub(super) fn dialog_card(
    key: &str,
    title: &str,
    body: Vec<El>,
    actions: El,
    colors: &Colors,
) -> El {
    let mut card = col()
        .key(format!("{key}-dialog"))
        .role("dialog")
        .label(title.to_string())
        .w_full()
        .max_w(480.0)
        .max_h(520.0)
        .padding(16.0)
        .gap(12.0)
        .radius(12.0)
        .fill(color(colors.surface))
        .border(1.0, color(colors.border))
        .modal(true, |s: &mut State| s.overlay = Overlay::None);
    card = card.child(
        text(title.to_string())
            .font(TextStyle::new(15.0, 600.0))
            .color(color(colors.text)),
    );
    for part in body {
        card = card.child(part);
    }
    card.child(actions)
}

pub(super) fn mount_overlay(key: &str, card: El, layers: &mut Vec<El>, scrim: Color) {
    layers.push(
        el().key(format!("{key}-scrim"))
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(scrim)
            .a11y_hidden(),
    );
    layers.push(
        col()
            .key(format!("{key}-layer"))
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .child(card),
    );
}

/// 调试快照:独立进程渲染真实候选外观设置页并写 PNG,不读配置、不开窗口、
/// 不接管道。default/stress 保留;材质场景固定系统透明开关,只改草稿材质。
#[cfg(debug_assertions)]
pub fn snap_candidate(scene: &str, output: String) -> Result<(), String> {
    let stress = scene == "stress";
    let mut state = State {
        appearance: Some(theme::Appearance::Dark),
        reduced_motion: Some(true),
        transparency: Some(true),
        ..State::default()
    };
    state.core.settings.page = PageId::Candidate;
    let size = if stress {
        (760.0, 800.0)
    } else {
        (960.0, 680.0)
    };
    if scene == "sequence" {
        state.core.settings.cfg.ui_glass_frost = 0.0;
    }
    if stress {
        state.core.settings.cfg.ui_layout = config::UiLayout::Vertical;
        state.core.settings.cfg.ui_font = config::UiFont::Large;
        state.core.settings.cfg.page_size = 9;
    }
    match scene {
        "default" | "stress" | "sequence" => {}
        "clear" => {
            state.core.settings.cfg.ui_glass_frost = 0.0;
        }
        "frosted" => {
            state.core.settings.cfg.ui_glass_frost = 1.0;
        }
        "solid" => {
            state.core.settings.cfg.effects = false;
            state.core.settings.cfg.ui_glass_frost = 0.0;
        }
        "ceramic" => {
            state.core.settings.cfg.ui_material = config::UiMaterial::Ceramic;
        }
        "contrast" => {
            state.core.settings.cfg.ui_material = config::UiMaterial::Ceramic;
            state.appearance = Some(theme::Appearance::HighContrast);
        }
        _ => return Err(format!("未知场景: {scene}")),
    }
    if scene == "sequence" {
        return snap_sequence(state, output);
    }
    snap_state(state, size, output)
}

/// 调试序列专用的草稿时钟;生产设置轮询不参与这条固定时间线。
#[cfg(debug_assertions)]
fn sequence_poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let frost = if (0.25..1.0).contains(&now) { 1.0 } else { 0.0 };
    if now < 1.0 {
        tx.wake_after(Duration::from_secs_f64(if now < 0.25 {
            0.25 - now
        } else {
            1.0 - now
        }));
    }
    if s.core.settings.cfg.ui_glass_frost == frost {
        return false;
    }
    s.core.settings.cfg.ui_glass_frost = frost;
    tx.instant();
    true
}

/// 同一挂载窗口的磨砂草稿序列:90 帧覆盖 0.15/0.55/1.4s 三个采样点。
#[cfg(debug_assertions)]
fn snap_sequence(state: State, output: String) -> Result<(), String> {
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        poll: Some(sequence_poll),
        ..AppSpec::new(
            "Lueying Settings Sequence",
            (960.0, 680.0),
            State::default,
            view,
        )
    };
    let dir = output;
    App::new(spec)
        .tab_visits_controls(true)
        .compositor(PreviewFx::new(preview_fetch))
        .init(move || state)
        .args([
            "--frames".into(),
            "90".into(),
            "--fps".into(),
            "60".into(),
            "--scale".into(),
            "1".into(),
            "--out".into(),
            dir,
        ])
        .try_run()
}

#[cfg(debug_assertions)]
pub(super) fn snap_state(state: State, size: (f32, f32), output: String) -> Result<(), String> {
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        ..AppSpec::new("Lueying Settings Snapshot", size, State::default, view)
    };
    App::new(spec)
        .tab_visits_controls(true)
        .compositor(PreviewFx::new(preview_fetch))
        .init(move || state)
        .args([
            "--snap".into(),
            output,
            "--scale".into(),
            "1".into(),
            "--at".into(),
            "0.35".into(),
        ])
        .try_run()
}

/// 调试快照:渲染指定设置页,统一用最小支持窗口宽度。
#[cfg(debug_assertions)]
pub fn snap_page(scene: &str, output: String) -> Result<(), String> {
    let page = match scene {
        "input" => PageId::Input,
        "candidate" => PageId::Candidate,
        "extensions" => PageId::Extensions,
        "dictionary" => PageId::Dictionary,
        "about" => PageId::About,
        "search" => PageId::Input,
        _ => return Err(format!("未知场景: {scene}")),
    };
    let mut state = State {
        appearance: Some(theme::Appearance::Dark),
        reduced_motion: Some(true),
        ..State::default()
    };
    state.core.settings.page = page;
    state.core.settings.current = update::current_version();
    if scene == "search" {
        state.search = TextEdit::new("候选".to_owned());
        state.core.settings.set_search("候选".to_owned());
    }
    snap_state(state, (760.0, 480.0), output)
}

/// 自检:写报告并返回成败;首行必须是「结果:通过/失败」。
pub fn selftest(report: &Path) -> Result<(), String> {
    let mut lines: Vec<String> = Vec::new();
    let result = selftest_run(&mut lines);
    lines.push(match &result {
        Ok(()) => "结果:通过".to_string(),
        Err(error) => format!("结果:失败 — {error}"),
    });
    let _ = std::fs::write(report, lines.join("\n"));
    result
}

pub(super) fn selftest_run(lines: &mut Vec<String>) -> Result<(), String> {
    let settings = Settings {
        current: update::current_version(),
        ..Settings::default()
    };
    // 自检按实际设置窗材质构建:固定中性黑瓷,不跟系统深浅走。
    let appearance = theme::Appearance::Dark;
    let colors = theme::ceramic_colors();
    let pc = page_colors(&colors, appearance);
    let kit = Kit::from_palette(PaletteSeed {
        bg: color(colors.bg),
        fg: color(colors.text),
        accent: color(colors.accent),
    });
    let mut total = 0usize;
    let mut ids: Vec<String> = Vec::new();
    for page in PageId::ALL {
        let view = settings.page_view(page, &pc);
        let rows: usize = view.groups.iter().map(|group| group.rows.len()).sum();
        if rows == 0 {
            return Err(format!("页面 {:?} 一行都没有", page));
        }
        total += rows;
        ids.extend(view.nav.iter().map(|item| item.id.base.clone()));
        ids.extend(
            view.footer_buttons
                .iter()
                .map(|button| button.id.base.clone()),
        );
        if let Some(button) = &view.header_button {
            ids.push(button.id.base.clone());
        }
        for group in &view.groups {
            for row in &group.rows {
                control_ids(&row.control, &mut ids);
            }
        }
        // 每页构造一次控件树;panic 即视为链路断了。
        let _ = page_scene(&view, &kit, &colors, appearance);
        lines.push(format!("页面 {:?}: {rows} 行,控件树构造成功", page));
    }
    for want in [
        "nav-input",
        "nav-candidate",
        "nav-extensions",
        "nav-dictionary",
        "nav-about",
        "aux",
        "update",
        "phrases",
        "punct",
        "backup-export",
        "diagnostics",
        "close",
        "save",
    ] {
        if !ids.iter().any(|id| id == want) {
            return Err(format!("找不到关键控件 id: {want}"));
        }
    }
    lines.push(format!(
        "模型 {} 页共 {total} 行,关键控件 {} 个在位",
        PageId::ALL.len(),
        13
    ));
    let state = State::default();
    let _ = scene(&state);
    keyboard_selftest(lines)?;
    store::selftest()?;
    lines.push("扩展商店:点卡片、查看权限、启用与快捷键通过".to_string());
    Ok(())
}

/// 键盘旅程:真实 headless Runtime 走一遍搜索、导航、页内滚动、开关与页脚。
pub(super) fn keyboard_selftest(lines: &mut Vec<String>) -> Result<(), String> {
    fn focus_desc(el: &rune::ElementInfo) -> String {
        el.key
            .clone()
            .or_else(|| el.label.clone())
            .unwrap_or_else(|| el.role.to_string())
    }
    fn focused(rt: &rune::Runtime<State>) -> Option<rune::ElementInfo> {
        rt.elements()
            .into_iter()
            .find(|el| el.focused && el.focus_visible)
    }
    fn typing_log_switch(rt: &rune::Runtime<State>) -> Option<rune::ElementInfo> {
        rt.elements()
            .into_iter()
            .find(|el| el.role == "switch" && el.label.as_deref() == Some("本地打字记录"))
    }

    let state = State {
        appearance: Some(theme::Appearance::Dark),
        reduced_motion: Some(true),
        ..State::default()
    };
    let mut rt = rune::Runtime::new(state, view, (760.0, 480.0), rune::Env::new(true, 1.0));
    // 系统「全键盘控制」关闭时,应用的 Tab 巡游仍要覆盖所有控件。
    rt.set_full_keyboard_access(false);
    rt.set_tab_visits_controls(true);
    rt.frame(0.0);
    let key = |rt: &mut rune::Runtime<State>, key: rune::Key, shift: bool| {
        rt.key(rune::KeyEvent {
            key,
            mods: rune::Mods {
                shift,
                ..rune::Mods::default()
            },
        });
        rt.frame(0.0);
    };

    // a. 首个 Tab 到搜索框。
    key(&mut rt, rune::Key::Tab, false);
    let at_search = focused(&rt).ok_or_else(|| "键盘: Tab 后没有可见焦点".to_string())?;
    if at_search.key.as_deref() != Some("search") && at_search.label.as_deref() != Some("搜索设置")
    {
        return Err(format!(
            "键盘: 首个 Tab 应到搜索框,实际 key={:?} label={:?} role={}",
            at_search.key, at_search.label, at_search.role
        ));
    }
    lines.push(format!(
        "键盘: 首个 Tab 停在搜索框(key={:?}, label={:?})",
        at_search.key, at_search.label
    ));

    // b. 搜索框里回车不能落到保存。
    key(&mut rt, rune::Key::Enter, false);
    let settings = &rt.state.core.settings;
    if settings.notice == Notice::Error {
        return Err(format!(
            "键盘: 搜索框回车触发了保存/错误提示: {}",
            settings.message
        ));
    }
    lines.push(format!(
        "键盘: 搜索框回车不保存、无错误(notice={:?})",
        settings.notice
    ));

    // c. 左栏:Tab 到输入分类,Down 到候选,Enter 切页。
    key(&mut rt, rune::Key::Tab, false);
    let nav = focused(&rt).ok_or_else(|| "键盘: Tab 后没有可见焦点".to_string())?;
    if nav.key.as_deref() != Some("nav-nav-input") {
        return Err(format!(
            "键盘: Tab 应到左侧「输入」,实际 key={:?} label={:?}",
            nav.key, nav.label
        ));
    }
    key(&mut rt, rune::Key::Down, false);
    let nav = focused(&rt).ok_or_else(|| "键盘: Down 后没有可见焦点".to_string())?;
    if nav.key.as_deref() != Some("nav-nav-candidate") {
        return Err(format!(
            "键盘: Down 应到左侧「候选」,实际 key={:?} label={:?}",
            nav.key, nav.label
        ));
    }
    key(&mut rt, rune::Key::Enter, false);
    if rt.state.core.settings.page != PageId::Candidate {
        return Err(format!(
            "键盘: 在左侧「候选」回车没有切页,实际 {:?}",
            rt.state.core.settings.page
        ));
    }
    lines.push("键盘: Tab→nav-input,Down→nav-candidate,Enter 切到候选页".into());

    // 切回输入页测底部开关滚入与空格翻转。
    key(&mut rt, rune::Key::Up, false);
    key(&mut rt, rune::Key::Enter, false);
    if rt.state.core.settings.page != PageId::Input {
        return Err(format!(
            "键盘: 在左侧「输入」回车没有切回输入页,实际 {:?}",
            rt.state.core.settings.page
        ));
    }

    // d. 「本地打字记录」初始被页底裁掉;Tab 走到它时页要滚动并留出边距。
    let typing = typing_log_switch(&rt)
        .ok_or_else(|| "键盘: 输入页找不到「本地打字记录」开关".to_string())?;
    let (rect, visible) = (typing.rect, typing.visible);
    if visible[3] >= rect[3] - 1.0 {
        return Err(format!(
            "键盘: 「本地打字记录」初始应被页底裁掉,rect={rect:?} visible={visible:?}"
        ));
    }
    lines.push(format!(
        "键盘: 「本地打字记录」初始在视口外(rect y={:.1}..{:.1}, visible y={:.1}..{:.1})",
        rect[1],
        rect[1] + rect[3],
        visible[1],
        visible[1] + visible[3]
    ));

    let mut tab_count = 0usize;
    let mut reached = Vec::new();
    loop {
        if tab_count == 24 {
            return Err(format!(
                "键盘: Tab 24 次仍未到「本地打字记录」;途经 {:?}",
                reached
            ));
        }
        key(&mut rt, rune::Key::Tab, false);
        tab_count += 1;
        let el =
            focused(&rt).ok_or_else(|| format!("键盘: 第 {tab_count} 次 Tab 后没有可见焦点"))?;
        reached.push(focus_desc(&el));
        if el.role == "switch" && el.label.as_deref() == Some("本地打字记录") {
            break;
        }
    }
    let typing = typing_log_switch(&rt)
        .ok_or_else(|| "键盘: 聚焦后找不到「本地打字记录」开关".to_string())?;
    let (rect, visible) = (typing.rect, typing.visible);
    if (visible[2] - rect[2]).abs() > 1.0 || (visible[3] - rect[3]).abs() > 1.0 {
        return Err(format!(
            "键盘: Tab 到「本地打字记录」后仍被裁,rect={rect:?} visible={visible:?} scrolled={:?}",
            typing.scrolled
        ));
    }
    if typing.scrolled[1] <= 0.0 {
        return Err(format!(
            "键盘: Tab 到「本地打字记录」后页面没有滚动,scrolled={:?} rect={rect:?} visible={visible:?}",
            typing.scrolled
        ));
    }
    lines.push(format!(
        "键盘: Tab {tab_count} 次到「本地打字记录」({}),整行可见并滚动 {:.1}pt;途经 {:?}",
        focus_desc(&typing),
        typing.scrolled[1],
        reached
    ));

    // e. 空格翻转开关。
    let before = rt.state.core.settings.cfg.typing_log;
    key(&mut rt, rune::Key::Text(" ".into()), false);
    let after = rt.state.core.settings.cfg.typing_log;
    if after == before {
        return Err(format!(
            "键盘: 空格没有翻转「本地打字记录」({before} -> {after}),当前焦点 {:?}",
            focused(&rt).as_ref().map(focus_desc)
        ));
    }
    lines.push(format!("键盘: 空格翻转「本地打字记录」{before} -> {after}"));

    // f. 页脚顺序:关闭、保存;Shift+Tab 回关闭,再 Tab 回保存。
    let expect_focus =
        |rt: &mut rune::Runtime<State>, want: &str, shift: bool| -> Result<(), String> {
            key(rt, rune::Key::Tab, shift);
            let el = focused(rt).ok_or_else(|| {
                format!(
                    "键盘: {}Tab 后没有可见焦点",
                    if shift { "Shift+" } else { "" }
                )
            })?;
            if el.key.as_deref() != Some(want) {
                return Err(format!(
                    "键盘: {}Tab 应到 {want},实际 key={:?} label={:?}",
                    if shift { "Shift+" } else { "" },
                    el.key,
                    el.label
                ));
            }
            Ok(())
        };
    for step in 1..=6 {
        key(&mut rt, rune::Key::Tab, false);
        let el =
            focused(&rt).ok_or_else(|| format!("键盘: 往页脚第 {step} 次 Tab 后没有可见焦点"))?;
        if el.key.as_deref() == Some("footer-close") {
            break;
        }
        if step == 6 {
            return Err(format!(
                "键盘: 往页脚 Tab 6 次仍未到 footer-close,实际 key={:?} label={:?}",
                el.key, el.label
            ));
        }
    }
    expect_focus(&mut rt, "footer-save", false)?;
    expect_focus(&mut rt, "footer-close", true)?;
    expect_focus(&mut rt, "footer-save", false)?;
    lines.push("键盘: 页脚 Tab→关闭→保存,Shift+Tab→关闭,Tab→保存".into());

    // g. 保存按钮的回车走真实回调;无配置路径时只报错,不写文件。
    key(&mut rt, rune::Key::Enter, false);
    let settings = &rt.state.core.settings;
    if settings.notice != Notice::Error || settings.message != "没有可写的配置路径" {
        return Err(format!(
            "键盘: 保存回车没有执行真实回调: notice={:?} message={:?}",
            settings.notice, settings.message
        ));
    }
    lines.push(format!(
        "键盘: 保存回车触发真实回调 -> Error「{}」(未写文件)",
        settings.message
    ));
    Ok(())
}

pub(super) fn control_ids(control: &Control, ids: &mut Vec<String>) {
    match control {
        Control::Toggle { id, .. }
        | Control::Segment { id, .. }
        | Control::Slider { id, .. }
        | Control::Preview { id, .. } => ids.push(id.base.clone()),
        Control::Buttons { items } | Control::ButtonsToggle { items, .. } => {
            ids.extend(items.iter().map(|button| button.id.base.clone()));
        }
        Control::None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    /// 行标题由设置行渲染;开关与分段组只把它作为无障碍标签,不再画第二份。
    fn view(_: &State, _: &mut Cx<State>) -> El {
        let colors = theme::ceramic_colors();
        let kit = Kit::from_palette(PaletteSeed {
            bg: color(colors.bg),
            fg: color(colors.text),
            accent: color(colors.accent),
        });
        let toggle = Control::Toggle {
            id: model::Id::new("fixture-toggle", 0),
            on: true,
        };
        let segment = Control::Segment {
            id: model::Id::new("fixture-segment", 0),
            options: vec![
                model::SegmentOption::new("标准"),
                model::SegmentOption::new("紧凑"),
            ],
            selected: 0,
            cell_width: None,
        };
        col()
            .gap(8.0)
            .child(control_el(
                &toggle,
                &kit,
                &colors,
                "候选窗动画",
                theme::Appearance::Dark,
            ))
            .child(control_el(
                &segment,
                &kit,
                &colors,
                "候选窗排列",
                theme::Appearance::Dark,
            ))
    }

    #[test]
    fn switch_and_segment_nodes_carry_the_row_label() {
        let mut rt = Runtime::new(State::default(), view, (480.0, 160.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let elements = rt.elements();
        let switch = elements
            .iter()
            .find(|element| element.role == "switch")
            .expect("开关节点");
        assert_eq!(switch.label.as_deref(), Some("候选窗动画"));
        let group = elements
            .iter()
            .find(|element| element.role == "radiogroup")
            .expect("分段组节点");
        assert_eq!(group.label.as_deref(), Some("候选窗排列"));
    }

    #[test]
    fn early_poll_does_not_sample_system_preferences() {
        let mut state = State {
            next_poll_at: 0.5,
            ..State::default()
        };
        assert!(!settings_poll(&mut state, 0.25, &mut Tx::default()));
        assert_eq!(state.next_poll_at, 0.5);
        assert!(
            state.appearance.is_none(),
            "must not query system preferences yet"
        );
    }
}
