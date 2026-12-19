//! 会话级动作:按键转换、模式切换、扩展宿主服务与全局 HUD。

use super::*;

/// 协议按键转换成引擎按键。转换放在 Server 边界,协议 crate 不依赖引擎,
/// TSF DLL 也就不会因此链接进整个引擎。`Tab` 是候选窗的展开键,到不了引擎。
pub(crate) fn engine_key(key: KeyMsg) -> Option<Key> {
    Some(match key {
        KeyMsg::Letter(c) => Key::Letter(c),
        KeyMsg::Digit(d) => Key::Digit(d),
        KeyMsg::Space => Key::Space,
        KeyMsg::Enter => Key::Enter,
        KeyMsg::Esc => Key::Esc,
        KeyMsg::Backspace => Key::Backspace,
        KeyMsg::Delete => Key::Delete,
        KeyMsg::SegmentBackspace => Key::SegmentBackspace,
        KeyMsg::SegmentDelete => Key::SegmentDelete,
        KeyMsg::Left => Key::Left,
        KeyMsg::Right => Key::Right,
        KeyMsg::SegmentLeft => Key::SegmentLeft,
        KeyMsg::SegmentRight => Key::SegmentRight,
        KeyMsg::Up => Key::Up,
        KeyMsg::Down => Key::Down,
        KeyMsg::Home => Key::Home,
        KeyMsg::End => Key::End,
        KeyMsg::PageUp => Key::PageUp,
        KeyMsg::PageDown => Key::PageDown,
        KeyMsg::Punct(c) => Key::Punct(c),
        KeyMsg::Shift => Key::Shift,
        KeyMsg::Tab => return None,
    })
}

pub(crate) fn current_mode(state: &State) -> Mode {
    if state.chinese.load(Ordering::Relaxed) {
        Mode::Chinese
    } else {
        Mode::English
    }
}

/// 不带文档改动的应答:只同步全局中/英状态,别把 `Reply::default()` 的 false 当英文。
pub(crate) fn neutral(state: &State) -> Reply {
    Reply {
        chinese: state.chinese.load(Ordering::Relaxed),
        fullwidth: state.fullwidth.load(Ordering::Relaxed),
        ..Reply::default()
    }
}

/// 当前会话状态原样返回(用于被忽略的 Shift)。
pub(crate) fn current_reply(s: &Session) -> Reply {
    let mut reply = Reply {
        preedit: s.view.preedit.clone(),
        chinese: s.engine.mode() == Mode::Chinese,
        ..Reply::default()
    };
    fill_view(&mut reply, &s.view);
    reply
}

/// 把当前候选页附在应答上;TSF 的候选 UI 元素据此回答宿主和读屏软件。
pub(crate) fn fill_view(reply: &mut Reply, view: &SessionView) {
    reply.candidates.clone_from(&view.candidates);
    reply.page = view.page;
    reply.page_size = view.page_size;
    reply.highlight = view.highlight;
    reply.publication_revision = view.publication_revision;
    reply.fullwidth = view.fullwidth;
}

pub(crate) fn commits_of(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Commit(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

pub(crate) fn reply_from(s: &Session, events: &[Event]) -> Reply {
    Reply {
        commits: commits_of(events),
        preedit: s
            .engine
            .composition()
            .map(|c| c.raw.clone())
            .unwrap_or_default(),
        chinese: s.engine.mode() == Mode::Chinese,
        passthrough: events.iter().any(|e| matches!(e, Event::Passthrough(_))),
        ..Reply::default()
    }
}

/// 切模式并把组合里的内容落定。`process(Shift)` 本身会先原样上屏拼音再切。
pub(crate) fn switch_mode(s: &mut Session, chinese: bool) -> Vec<Event> {
    if (s.engine.mode() == Mode::Chinese) == chinese {
        Vec::new()
    } else {
        s.engine.process(Key::Shift)
    }
}

pub(crate) enum ModeFeedback {
    Badge,
    Toolbar,
}

/// 中/英是全局状态:一个应用里切了,所有会话与之后的候选窗都跟着变。
pub(crate) fn set_global_mode(
    state: &State,
    chinese: bool,
    caret: Option<(i32, i32, i32, i32)>,
    feedback: ModeFeedback,
) {
    let changed = state.chinese.swap(chinese, Ordering::Relaxed) != chinese;
    let target = if chinese {
        Mode::Chinese
    } else {
        Mode::English
    };
    let mut touched = false;
    for (_, handle) in state.all_sessions() {
        let mut s = handle.lock();
        if s.v1.is_some() {
            if s.view.chinese != chinese {
                s.fence_v1();
                s.view.chinese = chinese;
            }
            touched |= handle.publish(&s);
            continue;
        }
        if s.engine.mode() != target {
            // 别的窗口可能正组合着。清掉组合前先整串落定,把上屏文本放进
            // ui_reply,由那个窗口自己的轮询写进文档;否则内联拼音会僵住。
            let events = switch_mode(&mut s, chinese);
            let commits = commits_of(&events);
            if !commits.is_empty()
                && let Some(memory) = &mut s.neural_memory
            {
                memory.forget_adjacent_commit();
            }
            refresh_view(&mut s);
            if !commits.is_empty() {
                let pending = s.ui_reply.get_or_insert_with(Reply::default);
                pending.commits.extend(commits);
                // v5 的逐片段元数据必须跟 commits 同步;真实身份由 T05 填。
                pending.align_commit_parts();
            }
            let preedit = s.view.preedit.clone();
            let fullwidth = s.view.fullwidth;
            if let Some(pending) = s.ui_reply.as_mut() {
                pending.preedit = preedit;
                pending.chinese = chinese;
                pending.fullwidth = fullwidth;
            }
        } else if s.view.chinese != chinese {
            s.view.chinese = chinese;
        }
        touched |= handle.publish(&s);
    }
    if touched {
        touch_view(state);
    }
    if changed {
        match feedback {
            ModeFeedback::Badge => show_hud(state, if chinese { "中" } else { "英" }, caret),
            ModeFeedback::Toolbar => {
                // 按钮自己显示新模式。上一回键盘切换的中英徽标也应消失。
                let dismissed = state
                    .mode_hud
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take_if(|hud| matches!(hud.label, "中" | "英"))
                    .is_some();
                if dismissed {
                    touch_hud(state);
                } else {
                    crate::ui::kick_toolbar();
                }
            }
        }
    }
}

/// 让模式徽标在光标旁短暂显示一个标记。
pub(crate) fn show_hud(state: &State, label: &'static str, caret: Option<(i32, i32, i32, i32)>) {
    let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    let caret = caret.or_else(|| {
        state
            .active_published()
            .filter(|published| published.composing)
            .and_then(|published| published.view.caret)
    });
    *state.mode_hud.lock().unwrap_or_else(|p| p.into_inner()) = Some(ModeHud {
        label,
        foreground: foreground.0 as usize,
        caret,
    });
    touch_hud(state);
}

/// 全角/半角是全局状态;只改后续输出,不落定已有组合。
pub(crate) fn set_global_fullwidth(state: &State, fullwidth: bool) {
    let changed = state.fullwidth.swap(fullwidth, Ordering::Relaxed) != fullwidth;
    let mut touched = false;
    for (_, handle) in state.all_sessions() {
        let mut s = handle.lock();
        s.engine.set_fullwidth(fullwidth);
        s.view.fullwidth = fullwidth;
        if let Some(reply) = s.ui_reply.as_mut() {
            reply.fullwidth = fullwidth;
        }
        touched |= handle.publish(&s);
    }
    if touched {
        touch_view(state);
    }
    if changed {
        show_hud(state, if fullwidth { "全" } else { "半" }, None);
    }
}

/// 设置窗读取/重置模糊组学习后的应答。
pub(crate) fn group_reply(user: &SharedUser) -> Reply {
    let user = user.read().unwrap_or_else(|p| p.into_inner());
    Reply {
        groups: user
            .group_stats()
            .into_iter()
            .map(|(name, count)| (name.to_string(), count))
            .collect(),
        user_entries: user.len(),
        ..Reply::default()
    }
}

/// 私密字段下可收到输入的扩展(见 [`lueying_ext::host::private_recipients`])。
/// 同意记录与清单在服务端读取:联网扩展未确认私密使用时不在名单里。
pub(crate) fn private_recipients(order: &[String]) -> Vec<String> {
    let (Some(root), Some(path)) = (config::extensions_dir(), config::extensions_consent_path())
    else {
        return Vec::new();
    };
    let book = lueying_ext::host::ConsentBook::load(&path);
    lueying_ext::host::private_recipients(&root, &book, order)
}

/// 拉起扩展宿主进程(`lueying-ext-host`,与服务端同目录)。
/// 宿主请求的服务只有输出、选择面板与上下文,它们要碰服务端的窗口与会话,留在这里完成。
pub(crate) fn spawn_ext_host(panel: Arc<PanelProvider>, context: Arc<ContextProvider>) -> ExtLink {
    let exe = std::env::current_exe()
        .map(|path| path.with_file_name("lueying-ext-host.exe"))
        .unwrap_or_default();
    let (data, local) = config::ext_host_dirs().unwrap_or_default();
    let log = local.join("logs").join("ext-host.log");
    let args = vec![data.display().to_string(), local.display().to_string()];
    let handler: Handler = Arc::new(move |_id, request, replier| {
        route_request(&panel, &context, request, replier);
    });
    ExtLink::spawn(exe, args, Some(log), handler)
}

/// 宿主请求的服务在服务端完成;结果经 `replier` 异步回送,超时由宿主侧的调用负责。
pub(crate) fn route_request(
    panel: &PanelProvider,
    context: &ContextProvider,
    request: ExtRequest,
    replier: Replier,
) {
    /// 选择面板要等用户操作,应答等待给足时间。
    const REPLY_WAIT: Duration = Duration::from_secs(300);
    let (done, receiver) = Done::channel();
    let started = match request.service.as_str() {
        "output" => OutputProvider.call(&request.caller, &request.method, &request.args, done),
        "panel" => panel.call(&request.caller, &request.method, &request.args, done),
        "context" => context.call(&request.caller, &request.method, &request.args, done),
        other => Err(format!("服务端没有服务 {other:?}")),
    };
    match started {
        Err(error) => replier.send(Err(error)),
        Ok(()) => {
            let _ = std::thread::Builder::new()
                .name("ext-reply".into())
                .spawn(move || {
                    let result = receiver
                        .recv_timeout(REPLY_WAIT)
                        .unwrap_or_else(|_| Err("服务端没有回传结果".to_string()));
                    replier.send(result);
                });
        }
    }
}
