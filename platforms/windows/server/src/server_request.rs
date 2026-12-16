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
use lueying_memory::access::{LearningMode, PrivacyState};
use lueying_ranking::admission::CancelReason;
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
        s.sync_commit_scope();
        let events = s.engine.process(Key::Shift);
        if let Some(memory) = &mut s.neural_memory {
            memory.confirm(&s.engine, &events);
        }
        // 组合被落定时动作也随之撤销,避免下一次组合用旧触发词注入。
        sync_action(state, s);
        if s.engine.revision() != before_rev {
            crate::sync_rerank::apply(state, session, s);
        }
        let mut reply = reply_from(s, &events);
        if let Some(carried) = carried {
            reply.merge_carried(carried);
        }
        refresh_view(s);
        fill_view(&mut reply, &s.view);
        s.bind_reply(&mut reply);
        reply
    });
    set_global_mode(state, reply.chinese, caret, feedback);
    reply
}

pub(crate) fn dispatch(state: &State, req: Request) -> Reply {
    // 无论从管道还是测试入口进来,事务起点都只在这里捕获一次;嵌套的
    // RequestStart 保留最外层时刻,不会给重排层重新发一窗。
    let _started = crate::sync_rerank::request_start();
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
            if let Some(previous) = previous {
                // 旧实例的在途事务与待确认提交都不能留给重连后的新会话,
                // 更不能在以后被一条迟到 ACK 晋升。
                let previous_incarnation = previous.lock().incarnation;
                crate::sync_rerank::cancel_transaction(
                    session,
                    previous_incarnation,
                    CancelReason::Reconnected,
                );
                previous
                    .lock()
                    .clear_pending_batches(lueying_memory::event::DiscardReason::Cancelled);
                if state.sync_tx.as_ref().is_some_and(|tx| tx.memory_enabled()) {
                    previous.close_memory();
                }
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
            // 应用禁学只能收紧用户配置;把结果记在会话里,后续普通 Context
            // 重算权限时仍取同一个应用约束,不能覆盖回 learning=true。
            let app_learning = if app.learning == Some(false) {
                LearningMode::Disabled
            } else {
                LearningMode::Persistent
            };
            let access = engine.apply_memory_policy(&session_memory_policy(
                &engine,
                app_learning,
                true,
                PrivacyState::Normal,
            ));
            let chinese = engine.mode() == Mode::Chinese;
            let incarnation = state.incarnations.issue();
            // 新实例的请求序号从头开始;旧实例的键带旧 incarnation,无法命中。
            crate::sync_rerank::forget_transactions(session);
            // 写回证明是学习生效的唯一入口:v5 回 ACK 才晋升;v3/v4 没有
            // 证明,提交照常上屏,待确认意图在应答后立即作废。
            lueying_server::commit_coordinator::CommitCoordinator::defer_learning(&mut engine);
            let mut session_state = Session {
                session,
                expanded: false,
                grid_clipped_slot: None,
                incarnation,
                wire_version: lueying_protocol::PROTOCOL_VERSION,
                engine,
                view: SessionView {
                    host,
                    chinese,
                    fullwidth: state.fullwidth.load(Ordering::Relaxed),
                    ..SessionView::default()
                },
                ui_reply: None,
                host_draws: false,
                private: access.privacy.is_restricted(),
                app_learning,
                focused: true,
                access,
                neural_memory: state
                    .sync_tx
                    .as_ref()
                    .and_then(|tx| tx.session_memory(Lease::new(session, incarnation))),
                context_epoch: 0,
                context_seq: 0,
                anchor_revision: 0,
                coordinator: lueying_server::commit_coordinator::CommitCoordinator::new(
                    session,
                    incarnation,
                    lueying_protocol::PROTOCOL_VERSION,
                ),
                shared_memory: state.shared_memory.clone(),
                memory_scope: MemoryScope::Global,
                memory_revision: MemoryRevision(0),
                memory_expose: false,
            };
            // Hello 当帧就安装最新不可变快照;之后的按键只在签名变化时重装。
            state
                .shared_memory
                .apply_snapshot_to_engine(&mut session_state.engine, session_state.memory_scope);
            let (memory_revision, memory_expose) = state.shared_memory.signature();
            session_state.memory_revision = memory_revision;
            session_state.memory_expose = memory_expose;
            let handle = SessionHandle::new(session_state);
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
                        reply.merge_carried(carried);
                    }
                    return reply;
                }
                let before_mode = s.engine.mode();
                let before_rev = s.engine.revision();
                let was_composing = s.engine.composition().is_some();
                // 每次按键刷新本地时间,跨午夜/夏令时切换后日期仍然正确。
                s.engine.set_now(local_time());
                s.engine.set_typing_log(typing_on(state));
                // 提交归属链的作用域在按键前更新:焦点代次变化会先断链,
                // 新提交不会与旧焦点下的片段拼成同一条可学习链。
                s.sync_commit_scope();
                if carried.is_some() {
                    // 还有候选窗点选结果没写回时,宿主文档末尾不能证明是
                    // 本 IME 刚提交的片段:退格不得据此撤回任何学习。
                    s.engine.invalidate_continuity();
                }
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
                    memory.confirm(&s.engine, &events);
                }
                s.flush_neural_revocations();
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
                        reply.merge_carried(carried);
                    }
                }
                refresh_view(s);
                if s.engine.composition().is_none() {
                    s.expanded = false;
                    s.view.expanded = false;
                }
                fill_view(&mut reply, &s.view);
                s.bind_reply(&mut reply);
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
                // 轮询只暴露已经封口的页:若还有遗留 Pending,先撤销它,
                // 迟到增强包之后再也无法改写这一版候选。
                crate::sync_rerank::cancel_transaction(
                    session,
                    s.incarnation,
                    CancelReason::CompositionEnded,
                );
                let mut reply = s.ui_reply.take().unwrap_or_default();
                reply.preedit = s.view.preedit.clone();
                reply.chinese = state.chinese.load(Ordering::Relaxed);
                fill_view(&mut reply, &s.view);
                s.bind_reply(&mut reply);
                reply
            }) else {
                return neutral(state);
            };
            reply
        }
        Request::Context { session, payload } => {
            let mut want_uia = crate::uia::MissingSides::default();
            let mut uia_seq = 0;
            let mut uia_incarnation = 0;
            let mut uia_anchor = 0;
            let mut uia_engine_anchor = 0;
            let _ = state.with_session(session, |s| {
                // 输入范围每次焦点/组合开始都重报;只把它作为一个约束,
                // 与应用禁学、焦点与授权一起求交集。普通回报不能放宽应用禁学。
                // v5 三态直接进统一权限:Unknown 按无法判断处理(禁采),
                // 不再把「未知」误当成普通字段。
                let privacy = match payload.privacy {
                    lueying_protocol::WirePrivacyState::Unknown => PrivacyState::Unknown,
                    lueying_protocol::WirePrivacyState::Normal => PrivacyState::Normal,
                    lueying_protocol::WirePrivacyState::Private => PrivacyState::Private,
                };
                let access = s.apply_privacy(privacy);
                let private = access.is_restricted();
                let epoch_changed = s.context_epoch != payload.epoch;
                if private || epoch_changed {
                    // 隐私收紧/新焦点代次立即撤销在途增强,旧页不得封口。
                    crate::sync_rerank::cancel_transaction(
                        session,
                        s.incarnation,
                        CancelReason::PrivacyChanged,
                    );
                }
                // 神经域先按权限与代次失效:旧域里排队的记录/撤回都不再属于
                // 这次输入流,随后清理待确认批次时也不会把逐条撤回发进旧域。
                // 词库、协调器与长期记忆的完整撤回链仍然照常传播。
                if let Some(memory) = &mut s.neural_memory {
                    if !access.can_use_neural_memory || epoch_changed {
                        memory.reset();
                    }
                }
                if private {
                    // 私密切换后旧写回证明不再有效;待确认学习一律丢弃。
                    s.clear_pending_batches(lueying_memory::event::DiscardReason::PrivacyChanged);
                }
                if let Some(memory) = &mut s.neural_memory {
                    // 应用禁学/失焦同样必须关闭神经记忆,不能只看「非私密」。
                    if access.can_use_neural_memory {
                        memory.open();
                    }
                }
                if private {
                    // 双侧正文与挂起的局部上下文都在切到受限状态时清掉。
                    s.engine.update_host_context(None);
                }
                s.context_epoch = payload.epoch;
                s.context_seq = s.context_seq.wrapping_add(1);
                s.anchor_revision = s.anchor_revision.wrapping_add(1);
                uia_seq = s.context_seq;
                uia_incarnation = s.incarnation;
                uia_anchor = s.anchor_revision;
                let context_before = s.engine.context().to_owned();
                if !private {
                    let mut context = s.engine.surrounding_context().clone();
                    context.epoch = payload.epoch;
                    context.sequence = payload.sequence;
                    context.private = false;
                    context.left = match &payload.left {
                        lueying_protocol::ContextText::Known(text) => {
                            context.left_source = Some(lueying_core::ContextSource::Tsf);
                            lueying_core::ContextSide::Known(text.clone())
                        }
                        lueying_protocol::ContextText::Unknown => {
                            context.left_source = None;
                            lueying_core::ContextSide::Unknown
                        }
                    };
                    context.right = match &payload.right {
                        lueying_protocol::ContextText::Known(text) => {
                            context.right_source = Some(lueying_core::ContextSource::Tsf);
                            lueying_core::ContextSide::Known(text.clone())
                        }
                        lueying_protocol::ContextText::Unknown => {
                            context.right_source = None;
                            lueying_core::ContextSide::Unknown
                        }
                    };
                    // 编辑意图由宿主事实推断(规格 5.8):非空选区 → 选区替换
                    // (被替换的正文不在包里,也不可能是右文);否则有非空右文
                    // → 句中插入;其余 → 普通续写。局部补全由 Core 按本会话已
                    // 提交的局部片段另行判断。
                    context.edit_intent =
                        context.infer_edit_intent(payload.selection_non_empty, false);
                    let _ = s.engine.update_surrounding_context(
                        context,
                        lueying_core::ContextUpdateMode::ForNextInput,
                    );
                    if s.engine.surrounding_context().has_right_text() {
                        state.ranking_metrics.right_context_available();
                    }
                }
                if let Some(memory) = &mut s.neural_memory
                    && !private
                {
                    memory.observe_context(&context_before, s.engine.context());
                }
                uia_engine_anchor = s.engine.anchor_revision();
                want_uia = crate::uia::MissingSides {
                    left: !private && payload.fallback_left,
                    right: !private && payload.fallback_right,
                };
            });
            if want_uia.any()
                && payload.hwnd != 0
                && let Some(tx) = state.uia_tx.as_ref()
            {
                crate::uia::say(&format!(
                    "UIA: 回退受理 hwnd={} 左={} 右={}",
                    payload.hwnd, want_uia.left, want_uia.right
                ));
                let _ = tx.try_send(crate::uia::Work::Caret(crate::uia::Job {
                    session,
                    incarnation: uia_incarnation,
                    hwnd: payload.hwnd,
                    epoch: payload.epoch,
                    seq: uia_seq,
                    anchor_revision: uia_anchor,
                    engine_anchor: uia_engine_anchor,
                    missing: want_uia,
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
                s.sync_commit_scope();
                // 组合中切模式要先把拼音原样落定,不能直接清掉用户敲了一半的内容。
                let events = switch_mode(s, chinese);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(&s.engine, &events);
                }
                if s.engine.revision() != before_rev {
                    crate::sync_rerank::apply(state, session, s);
                }
                let mut reply = reply_from(s, &events);
                if let Some(carried) = carried {
                    reply.merge_carried(carried);
                }
                refresh_view(s);
                fill_view(&mut reply, &s.view);
                s.bind_reply(&mut reply);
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
                // 隐私状态属于上一个输入范围:回报前按 Unknown 处理,不读取/采集
                // 正文,也不允许私密字段里尚未落定的片段被学习。
                s.focused = focused;
                let _ = s.apply_privacy(PrivacyState::Unknown);
                crate::sync_rerank::cancel_transaction(
                    session,
                    s.incarnation,
                    CancelReason::FocusChanged,
                );
                // 换焦点/输入范围的旧批次不能等到下一次 ACK 才失效。
                s.clear_pending_batches(lueying_memory::event::DiscardReason::PrivacyChanged);
                s.context_epoch = s.context_epoch.wrapping_add(1);
                s.context_seq = s.context_seq.wrapping_add(1);
                s.anchor_revision = s.anchor_revision.wrapping_add(1);
                let carried = s.ui_reply.take();
                if !focused {
                    // 失焦:把敲了一半的拼音整串落定,再清上下文。
                    // 只按一次空格会留下吃前缀候选之后的残余拼音。
                    s.engine.set_typing_log(typing_on(state));
                    let events = s.engine.flush();
                    send_typing(state, &mut s);
                    reply = reply_from(&s, &events);
                    if let Some(carried) = carried {
                        reply.merge_carried(carried);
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
                s.bind_reply(&mut reply);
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
                crate::sync_rerank::cancel_transaction(
                    session,
                    s.incarnation,
                    CancelReason::CompositionEnded,
                );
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
                s.sync_commit_scope();
                let before = s.engine.revision();
                let events = s.engine.pick_in_page(slot);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(&s.engine, &events);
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
                s.sync_commit_scope();
                let before = s.engine.revision();
                let events = s.engine.pick(index);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(&s.engine, &events);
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
                s.bind_reply(&mut reply);
                reply
            }) {
                reply = out;
            }
            reply
        }
        Request::PickAt {
            session,
            slot,
            publication_revision,
        } => {
            state.activate(session);
            let mut reply = Reply::default();
            if let Some(out) = state.with_session(session, |s| {
                if s.engine.publication_revision() != publication_revision {
                    // 过期操作不执行错误候选,只返回当前视图。
                    let mut reply = current_reply(s);
                    fill_view(&mut reply, &s.view);
                    return reply;
                }
                let before = s.engine.revision();
                let events = s.engine.pick_in_page(slot);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(&s.engine, &events);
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
                let mut reply = reply_from(s, &events);
                fill_view(&mut reply, &s.view);
                s.bind_reply(&mut reply);
                reply
            }) {
                reply = out;
            }
            reply
        }
        Request::PinAt {
            session,
            slot,
            publication_revision,
        } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.engine.publication_revision() == publication_revision {
                    s.engine.pin_in_page(slot);
                    refresh_view(s);
                }
            });
            Reply::default()
        }
        Request::DemoteAt {
            session,
            slot,
            publication_revision,
        } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.engine.publication_revision() != publication_revision {
                    return;
                }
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
        Request::PickIndexAt {
            session,
            index,
            publication_revision,
        } => {
            state.activate(session);
            let mut reply = Reply::default();
            if let Some(out) = state.with_session(session, |s| {
                if s.engine.publication_revision() != publication_revision {
                    let mut reply = current_reply(s);
                    fill_view(&mut reply, &s.view);
                    return reply;
                }
                let before = s.engine.revision();
                let events = s.engine.pick(index);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(&s.engine, &events);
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
                let mut reply = reply_from(s, &events);
                fill_view(&mut reply, &s.view);
                s.bind_reply(&mut reply);
                reply
            }) {
                reply = out;
            }
            reply
        }
        Request::PinIndexAt {
            session,
            gidx,
            publication_revision,
        } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.engine.publication_revision() == publication_revision {
                    s.engine.pin(gidx);
                    refresh_view(s);
                }
            });
            Reply::default()
        }
        Request::DemoteIndexAt {
            session,
            gidx,
            publication_revision,
        } => {
            state.activate(session);
            let _ = state.with_session(session, |s| {
                if s.engine.publication_revision() != publication_revision {
                    return;
                }
                if let Some(memory) = &mut s.neural_memory {
                    memory.withdraw_pick(&s.engine, gidx);
                }
                s.engine.demote(gidx);
                refresh_view(s);
            });
            Reply::default()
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
                crate::sync_rerank::cancel_transaction(
                    session,
                    s.incarnation,
                    CancelReason::CompositionEnded,
                );
                if let Some(carried) = carried {
                    reply.merge_carried(carried);
                }
                refresh_view(s);
                fill_view(&mut reply, &s.view);
                s.bind_reply(&mut reply);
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
            let rerank_loaded = state.sync_tx.is_some();
            let mut ranking = state.ranking_metrics.snapshot(sync_latency.timeouts);
            ranking.dict_source = state.dict_source.to_string();
            let conditional =
                lueying_server::ranking_metrics::conditional_summary(state.gram.as_deref());
            // 统一 5 级标签:搭配表缺失时条件模型必然不可用,归入 no_conditional。
            ranking.degraded_level =
                lueying_server::ranking_metrics::degraded_level_with_conditional(
                    state.dict_source,
                    state.gram.is_some(),
                    conditional.status == "loaded",
                    rerank_loaded,
                )
                .to_string();
            ranking.asset_bundle = lueying_server::ranking_metrics::asset_bundle(
                state.dict_source,
                state.gram.is_some(),
                rerank_loaded,
            )
            .to_string();
            ranking.conditional_status = conditional.status.to_string();
            ranking.conditional_revision = conditional.revision;
            ranking.conditional_index = conditional.index.to_string();
            ranking.assets_manifest_status = state.assets_manifest.as_str().to_string();
            // 个人记忆是独立维度:公共资产怎么降级都不影响这里。
            // 长期记忆服务 fail-safe 关闭暴露时,状态也反映为不可用。
            ranking.memory_availability =
                if state.memory_availability == MemoryAvailability::Available {
                    state.shared_memory.availability()
                } else {
                    state.memory_availability
                }
                .as_str()
                .to_string();
            Reply {
                status: Some(EngineStatus {
                    dict_words: state.dict.len(),
                    dict_source: state.dict_source.to_string(),
                    gram: state.gram.is_some(),
                    rerank_loaded,
                    ranking,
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
            // 先让后台整理线程处理完队列并落盘,再做最后一道显式 flush。
            state.shared_memory.shutdown();
            if let Ok(mut service) = state.memory_service.lock() {
                let _ = service.flush();
            }
            state.ext.terminate_host();
            SHUTDOWN_READY.store(true, Ordering::Release);
            Reply::default()
        }
        Request::CommitAck(batch) => {
            // 事务协调:校验会话实例、焦点代次与批次号后,才决定是否执行
            // 学习增量。报文只含提交身份与状态,不含正文。
            if let Some(handle) = state.session(batch.session) {
                let _totals = handle.lock().apply_commit_ack(&batch);
            }
            Reply::default()
        }
        Request::Goodbye { session } => {
            let previous = state
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&session);
            if let Some(previous) = previous {
                let previous_incarnation = previous.lock().incarnation;
                crate::sync_rerank::cancel_transaction(
                    session,
                    previous_incarnation,
                    CancelReason::CompositionEnded,
                );
                previous
                    .lock()
                    .clear_pending_batches(lueying_memory::event::DiscardReason::Cancelled);
                if state.sync_tx.as_ref().is_some_and(|tx| tx.memory_enabled()) {
                    previous.close_memory();
                }
                crate::sync_rerank::forget_transactions(session);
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
