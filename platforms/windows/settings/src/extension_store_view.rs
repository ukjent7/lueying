use super::*;
use crate::ext_store::{self, Official};
use rune::Shape;

const DECK_COLUMNS: usize = 3;
const CARD_HEIGHT: f32 = 242.0;

pub(super) fn deck(
    title: &str,
    groups: &[model::Group],
    kit: &Kit,
    colors: &Colors,
    appearance: theme::Appearance,
) -> El {
    let mut grid = col().w_full().gap(12.0);
    for (row_index, chunk) in groups.chunks(DECK_COLUMNS).enumerate() {
        let mut line = row()
            .key(format!("ext-deck-{title}-{row_index}"))
            .w_full()
            .gap(12.0);
        for (col_index, group) in chunk.iter().enumerate() {
            let ordinal = row_index * DECK_COLUMNS + col_index + 1;
            line = line.child(playing_card(group, ordinal, kit, colors, appearance));
        }
        for pad in chunk.len()..DECK_COLUMNS {
            line = line.child(
                el().key(format!("ext-deck-pad-{row_index}-{pad}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .a11y_hidden(),
            );
        }
        grid = grid.child(line);
    }
    col()
        .key(format!("section-deck-{title}"))
        .w_full()
        .gap(8.0)
        .child(
            text(title.to_string())
                .font(TextStyle::new(12.0, 600.0))
                .color(color(colors.text_secondary))
                .ml(4.0),
        )
        .child(grid)
}

fn playing_card(
    group: &model::Group,
    ordinal: usize,
    kit: &Kit,
    colors: &Colors,
    appearance: theme::Appearance,
) -> El {
    let Some(row_data) = group.rows.first() else {
        return el().grow(1.0).min_w(0.0);
    };
    let Some(button) = extension_card_button(group) else {
        return el().grow(1.0).min_w(0.0);
    };
    let key = format!("{}-{}", button.id.base, button.id.index);
    let official = (button.id.base == crate::settings::view::ids::EXT_STORE)
        .then(|| ext_store::OFFICIAL.get(button.id.index))
        .flatten();
    let (status, summary) = row_data
        .detail
        .split_once(" · ")
        .unwrap_or(("扩展", row_data.detail.as_str()));
    let status_rgb = match status {
        "已启用" => colors.success,
        "待授权" => colors.danger,
        "已安装" => colors.accent,
        _ => colors.text_secondary,
    };
    let emblem_tint = if matches!(appearance, theme::Appearance::HighContrast) {
        color(colors.text)
    } else if status == "已启用" {
        color(colors.success)
    } else {
        color(colors.accent)
    };
    let rank = format!("{ordinal:02}");
    let top_bar = row()
        .w_full()
        .center_y()
        .child(
            text(rank)
                .font(TextStyle::new(11.0, 600.0))
                .color(color(colors.text_tertiary)),
        )
        .child(el().grow(1.0))
        .child(
            el().px(7.0)
                .py(2.0)
                .radius(999.0)
                .fill(color(status_rgb).alpha(0.14))
                .border(1.0, color(status_rgb).alpha(0.32))
                .child(
                    text(status.to_string())
                        .font(TextStyle::new(10.5, 500.0))
                        .color(color(status_rgb)),
                ),
        );

    let emblem = el()
        .size(46.0, 46.0)
        .radius(12.0)
        .fill(emblem_tint.alpha(0.10))
        .border(1.0, emblem_tint.alpha(0.24))
        .center()
        .a11y_hidden()
        .child(
            rune::canvas(emblem_shape(
                official.map(|item| item.id).unwrap_or("local"),
                emblem_tint,
            ))
            .size(28.0, 28.0),
        );

    let footer_hint = official
        .map(|item| {
            if item.shortcut.is_empty() {
                "输入方案"
            } else {
                item.shortcut
            }
            .to_string()
        })
        .unwrap_or_else(|| "本地".to_string());
    let id = button.id.clone();
    let action_btn = KitButton::new(button.text.clone())
        .control_size(ControlSize::Regular)
        .variant(ButtonVariant::Outline)
        .on_press({
            let base = id.base.clone();
            let index = id.index;
            move |s: &mut State| activate(s, base.clone(), index)
        })
        .build(kit);

    let footer = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text(footer_hint)
                .font(TextStyle::new(10.5, 400.0))
                .color(color(colors.text_tertiary))
                .grow(1.0)
                .truncate(),
        )
        .child(action_btn);

    col()
        .key(format!("group-{key}"))
        .grow(1.0)
        .min_w(0.0)
        .h(CARD_HEIGHT)
        .padding(12.0)
        .gap(10.0)
        .radius(14.0)
        .fill(color(colors.surface))
        .border(1.0, color(colors.border))
        .hover(color(colors.hover))
        .cursor(Cursor::Pointer)
        .on_press(move |s: &mut State| activate(s, id.base.clone(), id.index))
        .child(top_bar)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .gap(8.0)
                .pt(4.0)
                .child(row().w_full().center().child(emblem))
                .child(
                    row().w_full().center().child(
                        text(row_data.label.clone())
                            .font(TextStyle::new(15.0, 600.0).lh(20.0))
                            .color(color(colors.text))
                            .truncate(),
                    ),
                )
                .child(
                    text(summary.to_string())
                        .font(TextStyle::new(11.5, 400.0).lh(16.5))
                        .color(color(colors.text_secondary))
                        .w_full(),
                ),
        )
        .child(
            el().w_full()
                .h(1.0)
                .fill(color(colors.border))
                .a11y_hidden(),
        )
        .child(footer)
}

fn emblem_shape(id: &str, tint: Color) -> Shape {
    let soft = tint.alpha(0.45);
    match id {
        "shuangpin" => Shape::new()
            .stroke(
                [
                    [3.0, 8.0],
                    [12.0, 8.0],
                    [12.0, 19.0],
                    [3.0, 19.0],
                    [3.0, 8.0],
                ],
                1.6,
                tint,
            )
            .stroke(
                [
                    [16.0, 8.0],
                    [25.0, 8.0],
                    [25.0, 19.0],
                    [16.0, 19.0],
                    [16.0, 8.0],
                ],
                1.6,
                tint,
            )
            .stroke([[6.0, 15.5], [9.0, 15.5]], 1.6, soft)
            .stroke([[19.0, 15.5], [22.0, 15.5]], 1.6, soft),
        "shot-ocr" => Shape::new()
            .stroke([[4.0, 9.5], [4.0, 4.0], [9.5, 4.0]], 1.8, tint)
            .stroke([[18.5, 4.0], [24.0, 4.0], [24.0, 9.5]], 1.8, tint)
            .stroke([[24.0, 18.5], [24.0, 24.0], [18.5, 24.0]], 1.8, tint)
            .stroke([[9.5, 24.0], [4.0, 24.0], [4.0, 18.5]], 1.8, tint)
            .stroke([[7.5, 14.0], [20.5, 14.0]], 1.6, soft),
        "voice-asr" => Shape::new()
            .stroke([[5.5, 11.5], [5.5, 16.5]], 2.0, soft)
            .stroke([[9.75, 8.0], [9.75, 20.0]], 2.0, tint)
            .stroke([[14.0, 5.0], [14.0, 23.0]], 2.0, tint)
            .stroke([[18.25, 9.0], [18.25, 19.0]], 2.0, tint)
            .stroke([[22.5, 12.0], [22.5, 16.0]], 2.0, soft),
        "clipboard-history" => Shape::new()
            .stroke(
                [
                    [7.0, 7.0],
                    [21.0, 7.0],
                    [21.0, 23.5],
                    [7.0, 23.5],
                    [7.0, 7.0],
                ],
                1.7,
                tint,
            )
            .stroke([[10.5, 4.5], [17.5, 4.5]], 2.2, tint)
            .stroke([[10.5, 12.5], [17.5, 12.5]], 1.5, soft)
            .stroke([[10.5, 17.5], [16.0, 17.5]], 1.5, soft),
        _ => Shape::new().stroke(
            [
                [14.0, 4.0],
                [24.0, 14.0],
                [14.0, 24.0],
                [4.0, 14.0],
                [14.0, 4.0],
            ],
            1.8,
            tint,
        ),
    }
}

pub(super) fn detail(
    s: &State,
    id: &str,
    kit: &Kit,
    colors: &Colors,
    prefs: &PageColors,
    appearance: theme::Appearance,
    layers: &mut Vec<El>,
) {
    let settings = &s.core.settings;
    let official = ext_store::find(id);
    let installed = settings.scripts.iter().find(|script| script.id == id);
    let name = official
        .map(|item| item.name)
        .or_else(|| installed.map(|script| script.name.as_str()))
        .unwrap_or(id);
    let line = |value: String| {
        text(value)
            .font(TextStyle::new(13.0, 400.0).lh(20.0))
            .color(color(colors.text))
    };
    let mut content = col().key("extension-content").w_full().gap(8.0);
    if let Some(item) = official {
        content = content.child(line(item.detail.into()));
        if !item.shortcut.is_empty() {
            content = content.child(line(format!("建议快捷键：{}", item.shortcut)));
        }
    }
    let close = KitButton::new("关闭")
        .variant(ButtonVariant::Outline)
        .on_press(|s: &mut State| s.overlay = Overlay::None)
        .build(kit);
    let mut buttons = row().gap(8.0).child(close);
    if let Some(script) = installed {
        if official.is_some() {
            content = content.child(line(format!("当前安装：{}", script.name)));
        }
        let enabled = settings.cfg.extensions.iter().any(|entry| entry == id);
        let approved = script.consent == ConsentState::Approved;
        if !approved {
            content = content.child(line(crate::settings::consent::prompt(script)));
        } else {
            content = content.child(line(
                if enabled {
                    "已启用"
                } else {
                    "已安装，尚未启用"
                }
                .into(),
            ));
        }
        let target = id.to_string();
        let label = if enabled && approved {
            "停用"
        } else if approved {
            "启用"
        } else {
            "同意并启用"
        };
        buttons = buttons.child(
            KitButton::new(label)
                .on_press(move |s: &mut State| change_enabled(s, &target, !enabled || !approved))
                .build(kit),
        );
        buttons = buttons.child(
            KitButton::new("保存")
                .variant(ButtonVariant::Contrast)
                .on_press(save)
                .build(kit),
        );
        if enabled
            && approved
            && let Some(item) = official
            && !item.shortcut.is_empty()
        {
            let binding = settings
                .cfg
                .bindings
                .iter()
                .find(|(_, command)| command == item.command);
            if let Some((combo, _)) = binding {
                content = content.child(line(format!("已配置快捷键：{combo}")));
            } else {
                content = content.child(
                    KitButton::new("使用建议快捷键")
                        .variant(ButtonVariant::Outline)
                        .on_press(move |s: &mut State| bind_shortcut(&mut s.core.settings, item))
                        .build(kit),
                );
            }
        }
        let rows = settings
            .extension_settings(id)
            .into_iter()
            .flat_map(|group| group.rows)
            .chain(settings.extension_ocr_rows(id, prefs));
        for (index, setting) in rows.enumerate() {
            content =
                content.child(setting_row(&setting, kit, colors).key(format!("prefs-{index}")));
        }
    } else if let Some(item) = official {
        let downloading = s.downloading_extension == Some(item.id);
        let permissions = item.permission_preview();
        let can_install = permissions.is_ok();
        let summary = match permissions {
            Ok(items) if items.is_empty() => "不申请额外权限".into(),
            Ok(items) => format!("启用时会请求：{}", items.join("、")),
            Err(_) => "无法核对扩展权限，暂不可安装".into(),
        };
        content = content.child(line(summary));
        content = content.child(line(if downloading {
            "正在下载安装包…".into()
        } else {
            format!("官方可选下载 · v{} · 安装后可启用", item.version)
        }));
        buttons = buttons.child(
            KitButton::new(if downloading {
                "下载中"
            } else {
                "下载并安装"
            })
            .variant(ButtonVariant::Contrast)
            .disabled(!can_install || s.downloading_extension.is_some())
            .on_press(move |s: &mut State| download(s, item))
            .build(kit),
        );
    }
    if !settings.message.is_empty() {
        content = content.child(line(settings.message.clone()));
    }
    let body = el()
        .w_full()
        .max_h(355.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(content);
    let card = dialog_card("extension", name, vec![body], buttons, colors);
    let scrim = if matches!(appearance, theme::Appearance::HighContrast) {
        color(colors.bg)
    } else {
        Color::BLACK.alpha(0.42)
    };
    mount_overlay("extension", card, layers, scrim);
}

fn bind_shortcut(settings: &mut Settings, item: Official) {
    use lueying_ext::host::bindings::parse;

    let Ok(hotkey) = parse(item.shortcut) else {
        return;
    };
    if settings
        .cfg
        .bindings
        .iter()
        .any(|(combo, _)| parse(combo).ok().as_ref() == Some(&hotkey))
    {
        settings.say(
            Notice::Error,
            "建议快捷键已分配给其他功能，没有替换原有绑定",
        );
        return;
    }
    settings
        .cfg
        .bindings
        .push((item.shortcut.into(), item.command.into()));
    settings.say(Notice::Info, "保存后可使用快捷键");
}

fn change_enabled(s: &mut State, id: &str, enabled: bool) {
    let settings = &mut s.core.settings;
    if enabled
        && settings
            .scripts
            .iter()
            .any(|script| script.id == id && script.consent != ConsentState::Approved)
    {
        approve_and_enable(s, id.to_string(), "已同意，保存后生效".into(), false);
        return;
    }
    settings.set_extension_enabled(id, enabled);
    if settings.message.is_empty() {
        settings.say(Notice::Info, "保存后生效");
    }
}

fn download(s: &mut State, item: Official) {
    let Some(handle) = ui_handle() else {
        return;
    };
    if s.downloading_extension.is_some()
        || s.core
            .settings
            .scripts
            .iter()
            .any(|script| script.id == item.id)
    {
        return;
    }
    s.downloading_extension = Some(item.id);
    s.core.settings.clear_notice();
    if let Err(error) = rune::task::spawn("extension-store", move || {
        let result = item.download();
        let scripts = actions::installed_scripts();
        handle.update(move |s: &mut State, _| {
            s.downloading_extension = None;
            s.core.settings.scripts = scripts;
            match result {
                Ok(()) => s
                    .core
                    .settings
                    .say(Notice::Success, "已安装，启用并保存后可用"),
                Err(error) => s.core.settings.say(Notice::Error, error),
            }
        });
    }) {
        s.downloading_extension = None;
        s.core
            .settings
            .say(Notice::Error, format!("无法开始下载: {error}"));
    }
}

pub(super) fn selftest() -> Result<(), String> {
    type Rt = rune::Runtime<State>;

    fn click(rt: &mut Rt, rect: [f32; 4], offset: f32) {
        let [x, y, w, h] = rect;
        let x = x + w * offset;
        let y = y + h / 2.0;
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(0.0);
    }

    fn button(rt: &Rt, label: &str) -> Result<[f32; 4], String> {
        rt.elements()
            .into_iter()
            .find(|el| el.role == "button" && el.label.as_deref() == Some(label) && !el.inert)
            .map(|el| el.visible)
            .filter(|rect| rect[2] > 0.0 && rect[3] > 0.0)
            .ok_or_else(|| format!("扩展卡片找不到按钮:{label}"))
    }

    let mut state = State::default();
    state.core.settings.set_page(PageId::Extensions);
    let mut rt = Rt::new(state, view, (760.0, 480.0), rune::Env::new(false, 1.0));
    rt.frame(0.0);
    let cards: Vec<_> = (0..ext_store::OFFICIAL.len())
        .map(|i| {
            let key = format!("group-ext-store-{i}");
            rt.elements()
                .into_iter()
                .find(|el| el.key.as_deref() == Some(key.as_str()))
                .ok_or_else(|| format!("找不到扩展卡片:{key}"))
        })
        .collect::<Result<_, _>>()?;
    for card in &cards {
        let [_, _, w, h] = card.rect;
        if !(w > 0.0 && h > w * 1.15) {
            return Err(format!(
                "扩展卡片应为竖向扑克牌比例,实际 rect={:?}",
                card.rect
            ));
        }
    }
    for (index, card) in cards.iter().enumerate().skip(1) {
        let prev = &cards[index - 1];
        let aligned = if index % DECK_COLUMNS == 0 {
            (card.rect[0] - cards[0].rect[0]).abs() <= 2.0 && card.rect[1] > prev.rect[1]
        } else {
            (card.rect[1] - prev.rect[1]).abs() <= 2.0 && card.rect[0] > prev.rect[0]
        };
        if !aligned {
            return Err(format!(
                "官方扩展卡片排列错位，实际 {:?} 与 {:?}",
                prev.rect, card.rect
            ));
        }
    }
    let card = &cards[0];
    click(&mut rt, card.visible, 0.5);
    if !matches!(&rt.state.overlay, Overlay::Extension(id) if id == "shot-ocr") {
        return Err("点截图识别卡片没有打开详情".into());
    }
    button(&rt, "下载并安装")?;
    if !rt.elements().iter().any(|el| {
        el.text
            .as_deref()
            .is_some_and(|s| s.contains("启用时会请求"))
    }) {
        return Err("下载前没有显示扩展权限".into());
    }

    rt.update(|s, _| {
        let mut shot = crate::settings::view::ScriptEntry::new("shot-ocr", "截图识别");
        shot.consent = ConsentState::Missing;
        s.core.settings.scripts.push(shot);
    });
    rt.frame(1.0 / 60.0);
    button(&rt, "同意并启用")?;
    if !rt.state.core.settings.cfg.extensions.is_empty() {
        return Err("扩展未授权就已启用".into());
    }

    rt.update(|s, _| s.core.settings.scripts[0].consent = ConsentState::Approved);
    rt.frame(1.0 / 60.0);
    rt.settle_all();
    rt.frame(0.0);
    let enable = button(&rt, "启用")?;
    click(&mut rt, enable, 0.5);
    if rt.state.core.settings.cfg.extensions != ["shot-ocr"] {
        return Err("点启用没有选中截图识别".into());
    }
    let shortcut = button(&rt, "使用建议快捷键")?;
    click(&mut rt, shortcut, 0.5);
    let settings = &rt.state.core.settings;
    if settings.cfg.extensions != ["shot-ocr"]
        || !settings
            .cfg
            .bindings
            .iter()
            .any(|(_, command)| command == "shot-ocr.run")
        || !settings.saved.extensions.is_empty()
    {
        return Err("启用或快捷键没有写入待保存的设置".into());
    }
    Ok(())
}
