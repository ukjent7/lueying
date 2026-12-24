//! 管道请求分发。
//!
//! 会话表锁只用来查句柄;引擎状态由每个会话自己的锁护住,一次按键不会
//! 把别的窗口排在后面。改动结束把视图发布出去并叫醒候选窗。

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

use super::ext::{command_run, commands_list};
use lueying_protocol::EngineStatus;
/// Shutdown 已完成收尾。管道线程写完并刷新应答后据此退出,不再用定时器赌
/// 应答是否写完;helper 以服务端进程句柄有信号作为完成信号。
static SHUTDOWN_READY: AtomicBool = AtomicBool::new(false);

/// 卸载/更新请求的退出已经走到「应答可以写回」的阶段。
pub(crate) fn shutdown_ready() -> bool {
    SHUTDOWN_READY.load(Ordering::Acquire)
}

pub(crate) fn toggle_mode(state: &State, _session: u64, feedback: ModeFeedback) -> Reply {
    set_global_mode(
        state,
        !state.chinese.load(Ordering::Relaxed),
        None,
        feedback,
    );
    neutral(state)
}
/// 已核句柄 + 锁内活代复验;旧 Arc 不能继续操作替换后的新会话。
fn with_pinned<R>(
    state: &State,
    pinned: &Option<PinnedSession>,
    session: u64,
    f: impl FnOnce(&mut Session) -> R,
) -> Option<R> {
    match pinned {
        Some(pinned) if pinned.session == session => {
            pinned.handle.with_live(state, Some(pinned.instance), f)
        }
        Some(_) => None,
        None => state.with_session(session, f),
    }
}

fn authorize_request(
    state: &State,
    req: &Request,
    grant: Option<SessionGrant>,
    pinned: Option<&PinnedSession>,
) -> Option<SessionDenial> {
    if matches!(req, Request::Hello { .. }) {
        return match grant {
            Some(grant)
                if !grant
                    .effective_capabilities()
                    .contains(req.required_capabilities()) =>
            {
                Some(SessionDenial::CapabilityMissing)
            }
            _ => None,
        };
    }
    if let Some(session) = req.session_id() {
        if let Some(pinned) = pinned {
            if pinned.session != session {
                return Some(SessionDenial::ConnectionMismatch);
            }
            let mut s = pinned.handle.lock();
            if s.incarnation != pinned.instance {
                return Some(SessionDenial::ConnectionMismatch);
            }
            return s
                .authorize_request(grant, req.required_capabilities())
                .err();
        }
        if let Some(handle) = state.session(session) {
            return handle
                .lock()
                .authorize_request(grant, req.required_capabilities())
                .err();
        }
        // 会话不存在时由各分支按既有语义处理(按键直通、轮询中性)。
        return None;
    }
    match grant {
        Some(grant) => {
            let required = req.required_capabilities();
            if !grant.effective_capabilities().contains(required)
                || (required.contains(CapabilitySet::MANAGE) && !grant.can_manage())
            {
                Some(SessionDenial::CapabilityMissing)
            } else {
                None
            }
        }
        None => None,
    }
}

/// 被拒请求的中性应答;按键不能被吞掉,直通给宿主应用。
fn denied_request_reply(state: &State, req: &Request) -> Reply {
    let mut reply = neutral(state);
    if matches!(
        req,
        Request::Key { .. }
            | Request::V1 {
                op: lueying_protocol::v1::Operation::Key { .. },
                ..
            }
    ) {
        reply.passthrough = true;
    }
    reply
}

pub(crate) fn dispatch_hello_verified(
    state: &State,
    session: u64,
    host: String,
    app_host: Option<String>,
    session_grant: SessionGrant,
    incarnation: u64,
    owner: Option<crate::pipe::policy::OwnerRecord>,
) -> Result<Reply, crate::pipe::policy::OwnerError> {
    // Tool connections must not take focus from a typing session. Use only
    // the kernel-reported executable name. A TSF host does not request MANAGE.
    let management = app_host.as_deref().is_some_and(|name| {
        name.eq_ignore_ascii_case("lueying-settings.exe")
            || ((name.eq_ignore_ascii_case("lueying.exe")
                || name.eq_ignore_ascii_case("lueying-user.exe"))
                && !session_grant.personal_scope_authorized())
    }) && session_grant.can_manage();
    let policy_host = app_host
        .or_else(|| crate::pipe::policy::host_policy_name(&host))
        .unwrap_or_default();

    let Some(g) = &state.v1 else {
        return Err(OwnerError::Stale);
    };
    let session_state = Session {
        v1: Box::new(lueying_server::v1_switch::Service::new(
            g,
            session,
            session_grant.connection,
            incarnation,
        )),
        session,
        incarnation,
        // 票据按线上版本提出:旧协议在这里自动降为仅基础输入。
        ticket: ConnectionTicket::issued_for_wire(
            session_grant.wire_version,
            session,
            incarnation,
            session_grant.capabilities,
        ),
        grant: session_grant,
        view: SessionView {
            host: policy_host,
            chinese: state.chinese.load(Ordering::Relaxed),
            fullwidth: state.fullwidth.load(Ordering::Relaxed),
            ..SessionView::default()
        },
        ui_reply: None,
        host_draws: false,

        private: true,
        focused: !management,
        context_epoch: 0,
    };
    let handle = SessionHandle::new(session_state);
    let previous = state.install_session(session, incarnation, handle, owner)?;
    if let Some(previous) = previous {
        previous.lock().fence_v1();
    }
    if !management {
        state.activate(session);
        touch_view(state);
    }
    Ok(neutral(state))
}

pub(crate) fn dispatch(state: &State, req: Request) -> Reply {
    dispatch_with_grant(state, req, None)
}

/// 带已核会话句柄的分发入口。管道在 Hello 后按 owner+instance 取一次 Arc,
/// 整条请求都持有它;锁内复验活代,不再按裸会话号找新会话。
pub(crate) fn dispatch_with_grant_pinned(
    state: &State,
    req: Request,
    grant: Option<SessionGrant>,
    pinned: Option<PinnedSession>,
) -> Reply {
    dispatch_inner(state, req, grant, pinned)
}

/// 带连接授权的请求分发。
///
/// **先验证再变更**:任何会话请求都要先过连接归属、能力位与票据三道关;
/// 拒绝路径不改会话状态,也不会把旧连接的请求晋升成学习或管理动作。
pub(crate) fn dispatch_with_grant(
    state: &State,
    req: Request,
    grant: Option<SessionGrant>,
) -> Reply {
    dispatch_inner(state, req, grant, None)
}

fn dispatch_inner(
    state: &State,
    req: Request,
    grant: Option<SessionGrant>,
    pinned: Option<PinnedSession>,
) -> Reply {
    if let Some(reason) = authorize_request(state, &req, grant, pinned.as_ref()) {
        println!(
            "拒绝会话请求 {}({}): 会话={:?}",
            req.kind(),
            reason.as_str(),
            req.session_id()
        );
        return denied_request_reply(state, &req);
    }

    if let Some(session) = req.session_id()
        && !matches!(req, Request::Hello { .. } | Request::Goodbye { .. })
    {
        return dispatch_v1(state, &pinned, session, &req);
    }
    match req {
        Request::Hello { session, host } => {
            // 没有连接上下文的 Hello 默认是服务进程内部信任;回落通道例外:
            // 它服务的全是系统 shell/输入宿主(AppContainer/低完整性),
            // 按规格只能安全基础打字,绝不能沿用进程内全权限。
            let session_grant = grant.unwrap_or_else(|| {
                if session == crate::imp::fallback::SESSION {
                    SessionGrant::basic_only(0, lueying_protocol::PROTOCOL_VERSION)
                } else {
                    SessionGrant::in_process()
                }
            });
            let app_host = crate::pipe::policy::host_policy_name(&host);
            match dispatch_hello_verified(
                state,
                session,
                host,
                app_host,
                session_grant,
                state.incarnations.issue(),
                None,
            ) {
                Ok(reply) => reply,
                Err(error) => {
                    println!("拒绝 Hello({}): 会话={session}", error.as_str());
                    denied_request_reply(
                        state,
                        &Request::Hello {
                            session,
                            host: String::new(),
                        },
                    )
                }
            }
        }
        Request::ReloadConfig => {
            let result = state
                .config_path
                .as_deref()
                .ok_or_else(|| "重载失败：没有配置路径".to_owned())
                .and_then(config::load_for_reload)
                .map(|cfg| apply_config(state, cfg));
            Reply {
                ext: Some(lueying_protocol::ExtReply::reload(result)),
                ..neutral(state)
            }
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

        Request::ExportUser | Request::ImportUser { .. } | Request::FuzzyStats => Reply {
            ext: Some(lueying_protocol::ExtReply {
                ok: false,
                error: "V1 不支持旧词库管理请求".into(),
                value: serde_json::Value::Null,
            }),
            ..neutral(state)
        },
        Request::Status => {
            let mut status = EngineStatus {
                dict_source: "v1".into(),
                server_version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            };
            if let Some(g) = &state.v1 {
                status.ranking.dict_source = status.dict_source.clone();
                status.ranking.asset_bundle = g.model().into();
                status.ranking.assets_manifest_status = "verified".into();
                status.ranking.memory_availability = format!("{:?}", g.profile_status().0);
            }
            Reply {
                status: Some(status),
                ..neutral(state)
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
            state.ext.stop_respawn();

            if let Some(g) = &state.v1 {
                g.flush_profile();
            }
            state.ext.terminate_host();
            SHUTDOWN_READY.store(true, Ordering::Release);
            Reply::default()
        }
        Request::Goodbye { session } => {
            // 管道连接只按 owner+instance 条件移除;旧连接不能把已重连的
            // 新会话删掉。进程内/回落调用仍保留无所有者的兼容路径。
            let previous = match pinned.as_ref() {
                Some(pinned) if pinned.session == session => {
                    let connection = grant.map_or(0, |grant| grant.connection);
                    state.remove_session_owned(session, connection, pinned.instance)
                }
                Some(_) => None,
                None => state
                    .sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&session),
            };
            if let Some(previous) = previous {
                previous.lock().fence_v1();
                println!("会话 {session} 下线");
            }
            state.active.blur(session);
            touch_view(state);
            Reply::default()
        }

        _ => denied_request_reply(state, &req),
    }
}
fn dispatch_v1(
    state: &State,
    pinned: &Option<PinnedSession>,
    session: u64,
    req: &Request,
) -> Reply {
    use lueying_core::v1::Grant;
    use lueying_protocol::{WirePrivacyState, v1::Operation};
    if let Request::V1 {
        op: op @ (Operation::DeleteAuto | Operation::ProfileStatus),
        ..
    } = req
    {
        let Some(p) = pinned else {
            return denied_request_reply(state, req);
        };
        let Some(releases) = &state.v1 else {
            return denied_request_reply(state, req);
        };
        let deleting = matches!(op, Operation::DeleteAuto);
        let mut watermark = releases.watermark();
        let mut ok = {
            let Some(mut owner) = p.handle.lock_live(p.instance) else {
                return denied_request_reply(state, req);
            };
            if !owner.grant.can_manage() {
                return denied_request_reply(state, req);
            }
            let service = &mut owner.v1;
            let success = !deleting || service.delete_auto();
            watermark = watermark.max(service.watermark());
            success
        };
        if deleting {
            for (_, handle) in state.all_sessions() {
                let mut s = handle.lock();
                if s.session != session
                    && releases.profile_status().0
                        == lueying_core::v1::profile::ProfileStateKind::Volatile
                {
                    ok &= s.v1.delete_auto();
                }
                s.fence_v1();
                handle.publish(&s);
            }
            touch_view(state);
        }
        let (kind, level) = releases.profile_status();
        return Reply {
            ext: Some(lueying_protocol::ExtReply {
                ok,
                error: if ok {
                    String::new()
                } else {
                    "profile unavailable or commit failed".into()
                },
                value: serde_json::json!({"state":format!("{kind:?}"),"durability":format!("{level:?}"),"watermark":if ok{watermark}else{0}}),
            }),
            ..neutral(state)
        };
    }
    match req {
        Request::Focus { focused: true, .. } => state.activate(session),
        Request::Focus { focused: false, .. } => {
            state.active.blur(session);
        }
        Request::ToggleMode { .. } => return toggle_mode(state, session, ModeFeedback::Toolbar),
        Request::Key {
            key: KeyMsg::Shift, ..
        } => return toggle_mode(state, session, ModeFeedback::Badge),
        Request::SetMode { chinese, .. } => {
            set_global_mode(state, *chinese, None, ModeFeedback::Toolbar);
            return neutral(state);
        }
        Request::SetFullwidth { fullwidth, .. } => {
            set_global_fullwidth(state, *fullwidth);
            return neutral(state);
        }
        Request::ToggleFullwidth { .. } => {
            set_global_fullwidth(state, !state.fullwidth.load(Ordering::Relaxed));
            return neutral(state);
        }
        _ => {}
    }
    with_pinned(state, pinned, session, |s| {
        match req {
            Request::Focus { focused, .. } => {
                s.focused = *focused;
                s.private = true;
                s.ui_reply = None;
            }
            Request::Context { payload, .. } => {
                s.private =
                    payload.privacy != WirePrivacyState::Normal || !s.grant.can_read_personal();
                s.ui_reply = None;
            }
            Request::CompositionTerminated { .. } => s.ui_reply = None,
            Request::Caret {
                left,
                top,
                right,
                bottom,
                ..
            } => {
                s.view.caret = Some((*left, *top, *right, *bottom));
                return neutral(state);
            }
            Request::UiMode { host_draws, .. } => s.host_draws = *host_draws,
            _ => {}
        }

        let (cfg, scheme, app, punct) = {
            let c = state.config.read().unwrap_or_else(|p| p.into_inner());
            let app = c.app_override(&s.view.host);
            (
                c.long_term_memory,
                c.scheme,
                app,
                app.punct.unwrap_or(c.chinese_punct),
            )
        };
        let personal = s.grant.personal_scope_authorized()
            && cfg.expose
            && cfg.word_level
            && app.learning != Some(false);
        let access = Grant {
            // 英文+全角空闲时可打印键要上屏全角字符,不能在 Service 门口直通;
            // 英文+半角与失焦仍直通,私密场景由 Service 的 Privacy 门继续拦截。
            select: s.focused && (s.view.chinese || s.view.fullwidth),
            context: s.grant.can_read_personal() && s.focused,
            personal,
            learn: personal,
            ..Default::default()
        };

        let service = &mut s.v1;
        service.output_mode(s.view.fullwidth, punct, s.view.chinese, &s.view.host);
        service.scheme(scheme);
        let mut r = service.handle(req, access);
        s.private = service.private();
        if matches!(
            req,
            Request::Context { .. }
                | Request::Focus { .. }
                | Request::CompositionTerminated { .. }
                | Request::V1 {
                    op: lueying_protocol::v1::Operation::Snapshot { .. }
                        | lueying_protocol::v1::Operation::CancelWrite
                        | lueying_protocol::v1::Operation::Undo(_),
                    ..
                }
        ) {
            s.context_epoch = s.context_epoch.saturating_add(1);
        }
        r.chinese = s.view.chinese;
        r.fullwidth = s.view.fullwidth;
        s.view.raw = r.preedit.clone();
        s.view.preedit = r.preedit.clone();
        s.view.candidates = r.candidates.clone();
        s.view.page_size = r.page_size.max(1);
        s.view.highlight = r.highlight;
        s.view.publication_revision = r.publication_revision;
        if pinned.is_none()
            && matches!(req, Request::PickAt { .. } | Request::PickIndexAt { .. })
            && !r.commits.is_empty()
        {
            s.ui_reply = Some(r.clone());
        } else if matches!(
            req,
            Request::Sync { .. }
                | Request::Key { .. }
                | Request::V1 {
                    op: lueying_protocol::v1::Operation::Key { test: false, .. },
                    ..
                }
        ) && let Some(carried) = s.ui_reply.take()
        {
            if r.commits.is_empty() {
                r.commits = carried.commits;
                r.commit_parts = carried.commit_parts;
                r.commit_batch = carried.commit_batch;
                r.passthrough = false;
            } else {
                // Only unproven hosts can issue another write before Sync.
                r.merge_carried(carried);
            }
        }
        r
    })
    .unwrap_or_else(|| denied_request_reply(state, req))
}

#[cfg(all(test, debug_assertions))]
mod settings_tests {
    use super::*;

    #[test]
    fn management_replies_identify_status_retirement_and_missing_config() {
        let state = crate::imp::visual_state();
        let status = dispatch(&state, Request::Status).status.unwrap();
        assert!(!status.server_version.is_empty());
        assert_eq!(status.dict_source, "v1");
        let reload = dispatch(&state, Request::ReloadConfig).ext.unwrap();
        assert!(!reload.ok && !reload.error.is_empty());
        for request in [
            Request::ExportUser,
            Request::ImportUser {
                text: "test".into(),
            },
            Request::FuzzyStats,
        ] {
            let reply = dispatch(&state, request);
            assert!(reply.user.is_empty());
            let ext = reply.ext.unwrap();
            assert!(!ext.ok && ext.error.contains("V1 不支持"));
        }
    }
}
