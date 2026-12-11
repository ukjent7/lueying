//! 管道请求分发。
//!
//! 会话表锁只用来查句柄;引擎状态由每个会话自己的锁护住,一次按键不会
//! 把别的窗口排在后面。改动结束把视图发布出去并叫醒候选窗。

use lueying_protocol::{EngineStatus, RerankLatency};
use lueying_render::panel::GridLayout;

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

use super::ext::{command_run, commands_list, invoke_extension, sync_action};
use crate::sync_rerank::page_index;
use lueying_server::session_instance::Lease;

/// Shutdown 已完成收尾。管道线程写完并刷新应答后据此退出,不再用定时器赌
/// 应答是否写完;helper 以服务端进程句柄有信号作为完成信号。
static SHUTDOWN_READY: AtomicBool = AtomicBool::new(false);

/// 卸载/更新请求的退出已经走到「应答可以写回」的阶段。
pub(crate) fn shutdown_ready() -> bool {
    SHUTDOWN_READY.load(Ordering::Acquire)
}

#[cfg(all(test, debug_assertions))]
#[path = "server_request/tests.rs"]
mod tests;

pub(crate) fn toggle_mode(state: &State, session: u64, feedback: ModeFeedback) -> Reply {
    let _started = crate::sync_rerank::request_start();
    // 会话不存在(焦点在桌面、设置窗这类没有掠影会话的窗口,active 已被
    // Focus{false} 清零)时工具栏与全局热键仍要能切模式:只翻全局位并
    // 遍历所有存活会话,新会话上线时跟随(current_mode)。
    if state.session(session).is_none() {
        set_global_mode(
            state,
            !state.chinese.load(Ordering::Relaxed),
            None,
            feedback,
        );
        return neutral(state);
    }
    state.activate(session);
    let Some(handle) = state.session(session) else {
        return neutral(state);
    };
    let caret = handle.published();
    let caret = caret.view.caret.filter(|_| caret.composing);
    let reply = handle.with(state, |s| {
        let carried = s.ui_reply.take();
        let before_rev = s.engine.revision();
        let events = s.engine.process(Key::Shift);
        if let Some(memory) = &mut s.neural_memory {
            memory.confirm(None, &events, false);
        }
        // 组合被落定时动作也随之撤销,避免下一次组合用旧触发词注入。
        sync_action(state, s);
        if s.engine.revision() != before_rev {
            crate::sync_rerank::apply(state, session, s);
        }
        let mut reply = reply_from(s, &events);
        if let Some(carried) = carried {
            let mut commits = carried.commits;
            commits.extend(reply.commits);
            reply.commits = commits;
        }
        refresh_view(s);
        fill_view(&mut reply, &s.view);
        reply
    });
    set_global_mode(state, reply.chinese, caret, feedback);
    reply
}

pub(crate) fn dispatch(state: &State, req: Request) -> Reply {
    match req {
        Request::Hello { session, host } => {
            println!("会话 {session} 上线({host})");
            // 同一线程号重新上线(Server 重启、DLL 重连)必须从头开始,
            // 不能继承上一个线程留下的组合与待办。
            let previous = state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session);
            if let Some(previous) = previous
                && state.sync_tx.as_ref().is_some_and(|tx| tx.memory_enabled())
            {
                previous.close_memory();
            }
            // 按应用覆盖:apps.toml 已经并进配置层,这里只查表。
            let app = state
                .config
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .app_override(&host);
            let mut engine = {
                let mut cfg = state
                    .config
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .engine();
                if let Some(punct) = app.punct {
                    cfg.chinese_punct = punct;
                }
                let scheme = {
                    let guard = state.scheme.read().unwrap_or_else(|p| p.into_inner());
                    Arc::clone(&*guard)
                };
                Engine::new(Arc::clone(&state.dict), cfg)
                    .with_user(Arc::clone(&state.user))
                    .with_modules(Arc::clone(&state.modules))
                    .with_scheme(scheme)
                // 句级摘要会把近似变体推到下一页之后；当前基准显示
                // P@5 和翻页成本都回退，先不启用，代码保留待重设计。
            };
            if let Some(g) = &state.gram {
                engine = engine.with_gram(Arc::clone(g));
            }
            engine.set_mode(current_mode(state));
            engine.set_fullwidth(state.fullwidth.load(Ordering::Relaxed));
            engine.set_now(local_time());
            engine.set_host(&host);
            if app.learning == Some(false) {
                engine.set_learning(false);
            }
            let chinese = engine.mode() == Mode::Chinese;
            let incarnation = state.incarnations.issue();
            let handle = SessionHandle::new(Session {
                expanded: false,
                grid_clipped_slot: None,
                incarnation,
                engine,
                view: SessionView {
                    host,
                    chinese,
                    fullwidth: state.fullwidth.load(Ordering::Relaxed),
                    ..SessionView::default()
                },
                ui_reply: None,
                host_draws: false,
                private: false,
                neural_memory: state
                    .sync_tx
                    .as_ref()
                    .and_then(|tx| tx.session_memory(Lease::new(session, incarnation))),
                context_epoch: 0,
                context_seq: 0,
            });
            state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session, handle);
            state.activate(session);
            touch_view(state);
            neutral(state)
        }
        Request::Key { session, key } => {
            state.activate(session);
            let Some(handle) = state.session(session) else {
                // 会话已经下线(Server 刚重启/宿主走了 Goodbye):让键直通,
                // 不能返回一个「已消费」的空应答把按键吞掉。
                return Reply {
                    passthrough: true,
                    chinese: state.chinese.load(Ordering::Relaxed),
                    fullwidth: state.fullwidth.load(Ordering::Relaxed),
                    ..Reply::default()
                };
            };
            let mut switched = None;
            let reply = handle.with(state, |s| {
                // 鼠标点选可能还没被 TSF 的 Sync 取走;先记下,和本次按键的
                // 结果一起写,避免快速连打把点选上屏吞掉。
                let carried = s.ui_reply.take();
                // 组句中 Tab 切固定条/展开网格;空闲 Tab 直通给应用(缩进)。
                if key == KeyMsg::Tab {
                    let composing = s.engine.composition().is_some();
                    if composing {
                        if s.expanded {
                            s.expanded = false;
                            refresh_view(s);
                        } else {
                            expand_grid(s);
                        }
                    }
                    if let Some(carried) = carried {
                        s.ui_reply = Some(carried);
                    }
                    // 带回当前内联文本,免得 TSF 的应用路径清掉组合。
                    let mut reply = current_reply(s);
                    reply.passthrough = !composing;
                    return reply;
                }
                // 编辑组合的键把展开网格收回去;展开/选词键保持不动。
                if matches!(
                    key,
                    KeyMsg::Letter(_)
                        | KeyMsg::Digit(_)
                        | KeyMsg::Backspace
                        | KeyMsg::Delete
                        | KeyMsg::SegmentBackspace
                        | KeyMsg::SegmentDelete
                ) {
                    s.expanded = false;
                }
                let Some(engine_key) = engine_key(key) else {
                    if let Some(carried) = carried {
                        s.ui_reply = Some(carried);
                    }
                    return Reply {
                        passthrough: true,
                        chinese: state.chinese.load(Ordering::Relaxed),
                        fullwidth: state.fullwidth.load(Ordering::Relaxed),
                        ..Reply::default()
                    };
                };
                // 候选浏览:固定条是摘要,展开棋盘是一屏连续滚动。
                // 组合中 - / = / PageUp / PageDown / ↓ 展开;展开后
                // 这些键整屏滚,上下左右按格挪高亮。
                if s.engine.composition().is_some() && s.engine.candidates().len() > 1 {
                    let page_key = matches!(
                        engine_key,
                        Key::Punct('=') | Key::Punct('-') | Key::PageUp | Key::PageDown
                    );
                    if page_key {
                        if s.expanded {
                            let delta = if matches!(engine_key, Key::Punct('-') | Key::PageUp) {
                                -1
                            } else {
                                1
                            };
                            scroll_grid(s, delta);
                        } else {
                            expand_grid(s);
                        }
                        if let Some(carried) = carried {
                            s.ui_reply = Some(carried);
                        }
                        return current_reply(s);
                    }
                    if !s.expanded && engine_key == Key::Down {
                        expand_grid(s);
                        if let Some(carried) = carried {
                            s.ui_reply = Some(carried);
                        }
                        return current_reply(s);
                    }
                    let (dc, dr) = match engine_key {
                        Key::Left => (-1, 0),
                        Key::Right => (1, 0),
                        Key::Up if s.expanded => (0, -1),
                        Key::Down if s.expanded => (0, 1),
                        Key::Up => (-1, 0),
                        _ => (0, 0),
                    };
                    if dc != 0 || dr != 0 {
                        if s.expanded {
                            step_grid(s, dc, dr);
                        } else {
                            let len = s.engine.candidates().len();
                            let last = len - 1;
                            let step = if dc < 0 { -1 } else { 1 };
                            let target =
                                (s.engine.highlight() as i64 + step).clamp(0, last as i64) as usize;
                            s.engine.set_highlight(target);
                            refresh_view(s);
                        }
                        if let Some(carried) = carried {
                            s.ui_reply = Some(carried);
                        }
                        return current_reply(s);
                    }
                }
                let shift_toggle = state
                    .config
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .shift_toggle;
                if engine_key == Key::Shift && !shift_toggle {
                    // 不切模式,但要把当前内联文本原样带回,免得 TSF 清掉组合。
                    let mut reply = current_reply(s);
                    if let Some(carried) = carried {
                        let mut commits = carried.commits;
                        commits.extend(reply.commits);
                        reply.commits = commits;
                    }
                    return reply;
                }
                let before_mode = s.engine.mode();
                let before_rev = s.engine.revision();
                let was_composing = s.engine.composition().is_some();
                // 每次按键刷新本地时间,跨午夜/夏令时切换后日期仍然正确。
                s.engine.set_now(local_time());
                s.engine.set_typing_log(typing_on(state));
                let confirmation = s
                    .neural_memory
                    .as_ref()
                    .and_then(|memory| memory.capture_key(&s.engine, engine_key));
                let events = s.engine.process(engine_key);
                if let Some(memory) = &mut s.neural_memory {
                    if matches!(engine_key, Key::Backspace | Key::SegmentBackspace)
                        && !was_composing
                        && carried.is_none()
                        && events
                            .iter()
                            .any(|event| matches!(event, Event::Passthrough(_)))
                    {
                        memory.withdraw_last();
                    }
                    memory.confirm(confirmation, &events, engine_key == Key::Space);
                }
                // TSF 在写回新组句后才报光标,首帧不能沿用上一轮坐标。
                // 回落通道起句前已量光标,必须保留。
                if !was_composing
                    && s.engine.composition().is_some()
                    && session != crate::imp::fallback::SESSION
                {
                    s.view.caret = None;
                }
                send_typing(state, s);
                // 触发词整串匹配时把动作交给引擎注入候选;命令是否可执行看标题表。
                sync_action(state, s);
                // 只有候选集合重算过才重排;翻页/移动高亮不能把用户的选择重置。
                if s.engine.revision() != before_rev {
                    crate::sync_rerank::apply(state, session, s);
                }
                // 选中动作候选:执行扩展命令,不上屏文字。
                for event in &events {
                    if let Event::Action(id) = event {
                        invoke_extension(state, id);
                    }
                }
                let mut reply = reply_from(s, &events);
                if let Some(carried) = carried {
                    if reply.passthrough {
                        // 直通键不经过编辑会话,点选结果留给下一次 Sync。
                        s.ui_reply = Some(carried);
                    } else {
                        let mut commits = carried.commits;
                        commits.extend(reply.commits);
                        reply.commits = commits;
                    }
                }
                refresh_view(s);
                if s.engine.composition().is_none() {
                    s.expanded = false;
                    s.view.expanded = false;
                }
                fill_view(&mut reply, &s.view);
                if s.engine.mode() != before_mode {
                    switched = Some((
                        s.engine.mode() == Mode::Chinese,
                        s.view.caret.filter(|_| was_composing),
                    ));
                }
                reply
            });
            if let Some((chinese, caret)) = switched {
                set_global_mode(state, chinese, caret, ModeFeedback::Badge);
            }
            reply
        }
        Request::ToggleMode { session } => toggle_mode(state, session, ModeFeedback::Badge),
        Request::Sync { session } => {
            let Some(reply) = state.with_session(session, |s| {
                let mut reply = s.ui_reply.take().unwrap_or_default();
                reply.preedit = s.view.preedit.clone();
                reply.chinese = state.chinese.load(Ordering::Relaxed);
                fill_view(&mut reply, &s.view);
                reply
            }) else {
                return neutral(state);
            };
            reply
        }
        Request::Context {
            session,
            text,
            private,
            fallback,
            hwnd,
            epoch,
        } => {
            let mut want_uia = false;
            let mut uia_context = String::new();
            let mut uia_seq = 0;
            let mut uia_incarnation = 0;
            let _ = state.with_session(session, |s| {
                let before = if let Some(memory) = &mut s.neural_memory {
                    if private || s.context_epoch != epoch {
                        memory.reset();
                    }
                    if !private {
                        memory.open();
                    }
                    (!private && (!fallback || !text.is_empty()))
                        .then(|| s.engine.context().to_owned())
                } else {
                    None
                };
                // 输入范围每次焦点/组合开始都重报;私密字段不学、不记前文。
                s.engine.set_learning(!private);
                s.private = private;
                s.context_epoch = epoch;
                s.context_seq = s.context_seq.wrapping_add(1);
                uia_seq = s.context_seq;
                uia_incarnation = s.incarnation;
                if private {
                    s.engine.update_host_context(None);
                } else {
                    apply_context(s, &text);
                }
                if let Some(before) = before
                    && let Some(memory) = &mut s.neural_memory
                {
                    memory.observe_context(&before, s.engine.context());
                }
                want_uia = !private && fallback && hwnd != 0;
                if want_uia {
                    // UIA 回来时若这里已经因为上屏而变化,就丢弃旧文本。
                    uia_context = s.engine.context().to_string();
                }
            });
            if want_uia && let Some(tx) = state.uia_tx.as_ref() {
                crate::uia::say(&format!("UIA: 回退受理 hwnd={hwnd}"));
                // 空上下文已经先应用;UIA 结果回来再按实例/代次/页/高亮
                // 决定是否采用。队列满时直接丢新任务。
                let _ = tx.try_send(crate::uia::Work::Caret(crate::uia::Job {
                    session,
                    incarnation: uia_incarnation,
                    hwnd,
                    epoch,
                    seq: uia_seq,
                    context: uia_context,
                }));
            }
            Reply::default()
        }
        Request::SetMode { session, chinese } => {
            state.activate(session);
            let Some(handle) = state.session(session) else {
                return neutral(state);
            };
            let caret = handle.published();
            let caret = caret.view.caret.filter(|_| caret.composing);
            let reply = handle.with(state, |s| {
                let carried = s.ui_reply.take();
                let before_rev = s.engine.revision();
                // 组合中切模式要先把拼音原样落定,不能直接清掉用户敲了一半的内容。
                let events = switch_mode(s, chinese);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(None, &events, false);
                }
                if s.engine.revision() != before_rev {
                    crate::sync_rerank::apply(state, session, s);
                }
                let mut reply = reply_from(s, &events);
                if let Some(carried) = carried {
                    let mut commits = carried.commits;
                    commits.extend(reply.commits);
                    reply.commits = commits;
                }
                refresh_view(s);
                fill_view(&mut reply, &s.view);
                reply
            });
            set_global_mode(state, chinese, caret, ModeFeedback::Badge);
            reply
        }
        Request::ToggleFullwidth { session } => {
            // 会话不存在时同 ToggleMode:全局位照翻,新会话上线时跟随。
            if state.session(session).is_none() {
                set_global_fullwidth(state, !state.fullwidth.load(Ordering::Relaxed));
                return neutral(state);
            }
            state.activate(session);
            let fullwidth = !state.fullwidth.load(Ordering::Relaxed);
            set_global_fullwidth(state, fullwidth);
            neutral(state)
        }
        Request::SetFullwidth { session, fullwidth } => {
            state.activate(session);
            if state.session(session).is_none() {
                return neutral(state);
            }
            set_global_fullwidth(state, fullwidth);
            // 系统 compartment 的回调可能正组着句;带上当前内联文本,
            // 让 TSF 的 apply_reply 重写同一份预编辑而不是把它清掉。
            let mut reply = neutral(state);
            if let Some(published) = state.session(session).map(|handle| handle.published()) {
                reply.preedit = published.view.preedit.clone();
                fill_view(&mut reply, &published.view);
            }
            reply
        }
        Request::Focus { session, focused } => {
            // 失焦通知可能晚于新窗口的聚焦通知;只允许聚焦者抢占 active,
            // 失焦只清理自己,避免候选窗跟到已经切走的旧输入框。
            if focused {
                state.activate(session);
            } else {
                // 失焦通知可能晚于新窗口的聚焦:只清自己,不清别人。
                state.active.blur(session);
            }
            let mut reply = neutral(state);
            if let Some(handle) = state.session(session) {
                let mut s = handle.lock();
                if let Some(memory) = &mut s.neural_memory {
                    memory.reset();
                }
                // 失焦/换输入框时作废在途的 UIA 读取;新 Context 会带来新代次。
                // 隐私标记属于上一个输入范围,新 Context 上报前先清掉。
                s.private = false;
                s.context_epoch = s.context_epoch.wrapping_add(1);
                s.context_seq = s.context_seq.wrapping_add(1);
                let carried = s.ui_reply.take();
                if !focused {
                    // 失焦:把敲了一半的拼音整串落定,再清上下文。
                    // 只按一次空格会留下吃前缀候选之后的残余拼音。
                    s.engine.set_typing_log(typing_on(state));
                    let events = s.engine.flush();
                    send_typing(state, &mut s);
                    reply = reply_from(&s, &events);
                    if let Some(carried) = carried {
                        let mut commits = carried.commits;
                        commits.extend(reply.commits);
                        reply.commits = commits;
                    }
                    s.engine.clear_context();
                } else {
                    // 回到本线程/新输入框:若上一次失焦通知丢了,残留组合
                    // 不能带进新上下文。正常失焦已由上面的 false 分支落定。
                    if s.engine.composition().is_some() {
                        let _ = s.engine.process(Key::Esc);
                    }
                    // 点击候选后应用可能强行结束组句;保留待写文本,
                    // 下一次按键或 Sync 再补进文档。
                    s.ui_reply = carried;
                    s.engine.clear_context();
                }
                refresh_view(&mut s);
                fill_view(&mut reply, &s.view);
                // 清组合/换输入框后,待写回的内联文本必须跟上当前状态。
                sync_ui_reply(&mut s);
                if handle.publish(&s) {
                    touch_view(state);
                }
            }
            reply
        }
        Request::CompositionTerminated { session } => {
            let _ = state.with_session(session, |s| {
                if let Some(memory) = &mut s.neural_memory {
                    memory.reset();
                }
                let _ = s.engine.process(Key::Esc);
                // 已点选、还没写回的文本不能丢;下次按键/Sync 继续带上。
                refresh_view(s);
                sync_ui_reply(s);
            });
            neutral(state)
        }
        Request::Caret {
            session,
            left,
            top,
            right,
            bottom,
        } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                s.view.caret = Some((left, top, right, bottom));
            });
            Reply::default()
        }
        Request::Pick { session, slot } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                let before = s.engine.revision();
                let confirmation = s.neural_memory.as_ref().and_then(|memory| {
                    memory.capture_pick(&s.engine, page_index(&s.engine, slot)?)
                });
                let events = s.engine.pick_in_page(slot);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(confirmation, &events, true);
                }
                for event in &events {
                    if let Event::Action(id) = event {
                        invoke_extension(state, id);
                    }
                }
                if s.engine.revision() != before {
                    crate::sync_rerank::apply(state, session, s);
                }
                refresh_view(s);
                queue_pick(s, &events);
            });
            Reply::default()
        }
        Request::Pin { session, slot } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                s.engine.pin_in_page(slot);
                refresh_view(s);
            });
            Reply::default()
        }
        Request::Demote { session, slot } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if let Some(memory) = &mut s.neural_memory
                    && let Some(index) = page_index(&s.engine, slot)
                {
                    memory.withdraw_pick(&s.engine, index);
                }
                s.engine.demote_in_page(slot);
                refresh_view(s);
            });
            Reply::default()
        }
        Request::PinIndex { session, gidx } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                s.engine.pin(gidx);
                refresh_view(s);
            });
            Reply::default()
        }
        Request::DemoteIndex { session, gidx } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if let Some(memory) = &mut s.neural_memory {
                    memory.withdraw_pick(&s.engine, gidx);
                }
                s.engine.demote(gidx);
                refresh_view(s);
            });
            Reply::default()
        }
        Request::PickIndex { session, index } => {
            state.activate(session);
            let mut reply = Reply::default();
            if let Some(out) = state.with_session(session, |s| {
                let before = s.engine.revision();
                let confirmation = s
                    .neural_memory
                    .as_ref()
                    .and_then(|memory| memory.capture_pick(&s.engine, index));
                let events = s.engine.pick(index);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(confirmation, &events, true);
                }
                for event in &events {
                    if let Event::Action(id) = event {
                        invoke_extension(state, id);
                    }
                }
                if s.engine.revision() != before {
                    crate::sync_rerank::apply(state, session, s);
                }
                refresh_view(s);
                queue_pick(s, &events);
                // 宿主自绘候选时由 TSF 直接收走上屏文本并写进文档,
                // 不走候选窗的 Sync 队列。
                let mut reply = reply_from(s, &events);
                fill_view(&mut reply, &s.view);
                reply
            }) {
                reply = out;
            }
            reply
        }
        Request::Finalize { session } => {
            state.activate(session);
            let Some(reply) = state.with_session(session, |s| {
                let carried = s.ui_reply.take();
                let mut reply = Reply {
                    chinese: s.engine.mode() == Mode::Chinese,
                    ..Reply::default()
                };
                if let Some(text) = s.engine.finalize_raw() {
                    if let Some(memory) = &mut s.neural_memory {
                        memory.forget_adjacent_commit();
                    }
                    reply.commits.push(text);
                }
                if let Some(carried) = carried {
                    let mut commits = carried.commits;
                    commits.extend(reply.commits);
                    reply.commits = commits;
                }
                refresh_view(s);
                fill_view(&mut reply, &s.view);
                reply
            }) else {
                return neutral(state);
            };
            reply
        }
        Request::SelectIndex { session, index } => {
            state.activate(session);
            let mut reply = Reply::default();
            let _ = state.with_session(session, |s| {
                if index < s.engine.candidates_detailed().len() {
                    s.grid_clipped_slot = None;
                }
                if s.engine.set_highlight(index) {
                    // 用户正在挑候选,停顿重排不能把高亮挪走。
                    refresh_view(s);
                    sync_ui_reply(s);
                }
                fill_view(&mut reply, &s.view);
                reply.preedit = s
                    .engine
                    .composition()
                    .map(|c| c.raw.clone())
                    .unwrap_or_default();
                reply.chinese = s.engine.mode() == Mode::Chinese;
            });
            reply
        }
        Request::Page { session, delta } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.expanded {
                    // 用户正在滚动候选,别让停顿重排回来把列表换掉。
                    scroll_grid(s, delta);
                    sync_ui_reply(s);
                }
            });
            Reply::default()
        }
        Request::ScrollTo { session, offset } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.expanded {
                    // 拖动滚动条期间同样冻结重排,列表不会在指下换词。
                    let layout = GridLayout::new(s.view.candidates.iter().map(String::as_str));
                    scroll_grid_to(s, &layout, offset);
                    sync_ui_reply(s);
                }
            });
            Reply::default()
        }
        Request::SetPageSize { session, size } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                s.engine.set_page_size(size);
                refresh_view(s);
            });
            neutral(state)
        }
        Request::Expand { session } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.expanded {
                    s.expanded = false;
                    refresh_view(s);
                } else {
                    expand_grid(s);
                }
            });
            neutral(state)
        }
        Request::UiMode {
            session,
            host_draws,
        } => {
            let _ = state.with_session(session, |s| {
                s.host_draws = host_draws;
            });
            neutral(state)
        }
        Request::ReloadConfig => {
            if let Some(path) = &state.config_path {
                let cfg = config::load(path);
                apply_config(state, cfg);
            }
            Reply::default()
        }
        Request::TogglePunct => {
            let before = state
                .config
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let cfg = AppConfig {
                chinese_punct: !before.chinese_punct,
                ..before.clone()
            };
            // Ctrl+. 是隐藏快捷键;借模式徽标短暂显示「，。」或「,.」,让用户知道切换结果。
            let label = if cfg.chinese_punct { "，。" } else { ",." };
            println!("切换中文标点 → {}", cfg.chinese_punct);
            match &state.config_path {
                Some(path) => match config::save(path, &before, &cfg) {
                    Ok(()) => println!("配置已保存 {}", path.display()),
                    Err(e) => println!("保存配置 {} 失败: {e}", path.display()),
                },
                None => println!("切换中文标点未保存: 没有配置路径"),
            }
            apply_config(state, cfg);
            show_hud(state, label, None);
            neutral(state)
        }
        Request::ExportUser => Reply {
            user: state
                .user
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .export(),
            ..Reply::default()
        },
        Request::ImportUser { text } => {
            state
                .user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .import(&text);
            if let Some(path) = crate::user_store::path() {
                crate::user_store::flush(&state.user, &path);
            }
            let cfg = state
                .config
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            apply_config(state, cfg);
            group_reply(&state.user)
        }
        Request::FuzzyStats => group_reply(&state.user),
        Request::Status => {
            let sync_latency = state.rerank_sync_metrics.snapshot();
            Reply {
                status: Some(EngineStatus {
                    dict_words: state.dict.len(),
                    dict_source: state.dict_source.to_string(),
                    gram: state.gram.is_some(),
                    rerank_loaded: state.sync_tx.is_some(),
                    rerank_latency: RerankLatency {
                        count: sync_latency.count,
                        p50_us: sync_latency.p50_us,
                        p95_us: sync_latency.p95_us,
                        p99_us: sync_latency.p99_us,
                        max_us: sync_latency.max_us,
                        mean_us: sync_latency.mean_us,
                    },
                    server_version: env!("CARGO_PKG_VERSION").to_string(),
                }),
                ..Reply::default()
            }
        }
        Request::Ext { id, method } => {
            let result = match method.as_str() {
                "commands.list" => commands_list(state),
                "command.run" => command_run(state, &id),
                _ => Err(format!(
                    "扩展方法 {method:?} 不存在;宿主提供 commands.list / command.run"
                )),
            };
            let ext = match result {
                Ok(value) => lueying_protocol::ExtReply {
                    ok: true,
                    value,
                    error: String::new(),
                },
                Err(error) => lueying_protocol::ExtReply {
                    ok: false,
                    value: serde_json::Value::Null,
                    error,
                },
            };
            Reply {
                ext: Some(ext),
                ..Reply::default()
            }
        }
        Request::Shutdown => {
            // 顺序固定:先禁止扩展宿主重拉,再同步落盘,最后终止宿主 Job 并
            // 等它的进程句柄。管道线程写完这条应答后按 SHUTDOWN_READY 退出。
            state.ext.stop_respawn();
            if let Some(path) = crate::user_store::path() {
                crate::user_store::flush(&state.user, &path);
            }
            state.ext.terminate_host();
            SHUTDOWN_READY.store(true, Ordering::Release);
            Reply::default()
        }
        Request::Goodbye { session } => {
            let previous = state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session);
            if let Some(previous) = previous {
                if state.sync_tx.as_ref().is_some_and(|tx| tx.memory_enabled()) {
                    previous.close_memory();
                }
                println!("会话 {session} 下线");
            }
            state.active.blur(session);
            touch_view(state);
            Reply::default()
        }
    }
}

/// 点选把上屏文本排进会话的待写回队列。
///
/// 固定条点选(`Pick`)与展开棋盘点选(`PickIndex`)走同一条路径;UI 发起的
/// 请求返回值会被丢掉,所以上屏文本必须进队列等 TSF 的 `Sync` 取走。
fn queue_pick(s: &mut Session, events: &[Event]) {
    lueying_server::pending::queue_commits(&mut s.ui_reply, events, &s.view);
}

/// 打开棋盘:以高亮所在行为中心取第一屏,并冻结后台重排。
fn expand_grid(s: &mut Session) {
    s.expanded = true;
    s.grid_clipped_slot = None;
    let layout = GridLayout::new(s.view.candidates.iter().map(String::as_str));
    s.view.grid_scroll = layout.centered_offset(s.view.highlight);
    // 棋盘打开后列表冻结,停顿重排不能再换首选。
    refresh_view(s);
}

/// 棋盘整屏滚动;高亮留在屏内原格,内容整行推进。
fn scroll_grid(s: &mut Session, delta: i32) {
    let layout = GridLayout::new(s.view.candidates.iter().map(String::as_str));
    let offset = layout.page_offset(s.view.grid_scroll, delta);
    scroll_grid_to(s, &layout, offset);
}

/// 滚轮、翻页键和滚动条都保留屏内的高亮槽位。
fn scroll_grid_to(s: &mut Session, layout: &GridLayout, offset: usize) {
    let old = layout.window(s.view.grid_scroll).start;
    let scroll = layout.window(offset).start;
    if scroll == old {
        return;
    }
    let highlight = s.engine.highlight();
    let anchor = s
        .grid_clipped_slot
        .filter(|&anchor| layout.at_anchor(old, anchor) == Some(highlight))
        .or_else(|| layout.anchor(old, highlight));
    let Some((anchor, target)) = anchor.and_then(|anchor| {
        layout
            .at_anchor(scroll, anchor)
            .map(|target| (anchor, target))
    }) else {
        return;
    };
    s.grid_clipped_slot = (layout.anchor(scroll, target) != Some(anchor)).then_some(anchor);
    s.view.grid_scroll = scroll;
    s.engine.set_highlight(target);
    refresh_view(s);
}

/// 棋盘里按格移动;到底行/顶行时整屏滚一行。
fn step_grid(s: &mut Session, dc: i32, dr: i32) {
    let layout = GridLayout::new(s.view.candidates.iter().map(String::as_str));
    let step = layout.step(s.engine.highlight(), s.view.grid_scroll, dc, dr);
    s.grid_clipped_slot = None;
    s.view.grid_scroll = step.scroll;
    s.engine.set_highlight(step.highlight);
    refresh_view(s);
}

/// 本地打字记录是否开着(设置里的开关,保存后经 ReloadConfig 生效)。
fn typing_on(state: &State) -> bool {
    state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .typing_log
}

/// 把引擎里收齐的句子交给落盘线程;没有句子时什么也不做。
fn send_typing(state: &State, s: &mut Session) {
    let sentences = s.engine.take_typing_log();
    if !sentences.is_empty() {
        let _ = state.typing_tx.send(sentences);
    }
}
