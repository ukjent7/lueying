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
use lueying_server::memory_service::ShutdownReceipt;
use lueying_server::session_instance::{Lease, freezes_reordering};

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
    if state.v1.is_some() {
        set_global_mode(
            state,
            !state.chinese.load(Ordering::Relaxed),
            None,
            feedback,
        );
        return neutral(state);
    }
    toggle_mode_with(state, session, None, feedback)
}

fn toggle_mode_with(
    state: &State,
    session: u64,
    pinned: Option<&PinnedSession>,
    feedback: ModeFeedback,
) -> Reply {
    let _started = crate::sync_rerank::request_start();
    let _deadline = request_deadline_scope();
    // 会话不存在(焦点在桌面、设置窗这类没有掠影会话的窗口,active 已被
    // Focus{false} 清零)时工具栏与全局热键仍要能切模式:只翻全局位并
    // 遍历所有存活会话,新会话上线时跟随(current_mode)。
    if session_handle_ref(state, pinned, session).is_none() {
        set_global_mode(
            state,
            !state.chinese.load(Ordering::Relaxed),
            None,
            feedback,
        );
        return neutral(state);
    }
    state.activate(session);
    let Some(handle) = session_handle_ref(state, pinned, session) else {
        return neutral(state);
    };
    let caret = state.live_published(session);
    let caret = caret
        .as_ref()
        .map(|published| published.view.caret.filter(|_| published.composing))
        .unwrap_or(None);
    let Some(reply) = handle.with_live(state, pinned.map(|p| p.instance), |s| {
        let carried = take_live_ui_reply(state, s);
        let before_rev = s.engine.revision();
        s.sync_commit_scope();
        let events = s.engine.process(Key::Shift);
        if let Some(memory) = &mut s.neural_memory {
            memory.confirm(&s.engine, &events);
        }
        // 组合被落定时动作也随之撤销,避免下一次组合用旧触发词注入。
        sync_action(state, s);
        let seal = seal_after_rerank(state, session, s, s.engine.revision() != before_rev);
        let mut reply = reply_from(s, &events);
        if let Some(carried) = carried {
            reply.merge_carried(carried);
        }
        refresh_view(s);
        fill_page(state, s, &mut reply);
        s.bind_reply(&mut reply);
        (reply, seal)
    }) else {
        return neutral(state);
    };
    let (mut reply, seal) = reply;
    if let Some(instance) = seal {
        // 会话锁已经释放:两段式封页只在锁外进行,回包取已封页。
        seal_prepared_page(state, &handle, instance);
        fill_sealed_reply(state, &handle, instance, &mut reply);
    }
    set_global_mode(state, reply.chinese, caret, feedback);
    reply
}

/// 会话/连接请求的统一门禁。
///
/// * `Hello` 是会话建立请求,由管道层先完成对端身份与连接表冲突校验,
///   这里只按连接能力位拒绝明显越权的建立请求(正常只有基础输入位)。
/// * 其余绑定会话的请求:连接号必须与会话授权快照一致,所需能力位必须
///   已授予,票据必须是上一条的严格后继。
/// * 无会话的管理请求(导出/导入/退出等):连接必须真的持有相应能力位。
/// 已核 Arc 优先;没有 pinned 时才是进程内/单测入口,按会话号回表。
fn session_handle(
    state: &State,
    pinned: &Option<PinnedSession>,
    session: u64,
) -> Option<Arc<SessionHandle>> {
    match pinned {
        Some(pinned) if pinned.session == session => Some(Arc::clone(&pinned.handle)),
        Some(_) => None,
        None => state.session(session),
    }
}

fn session_handle_ref(
    state: &State,
    pinned: Option<&PinnedSession>,
    session: u64,
) -> Option<Arc<SessionHandle>> {
    match pinned {
        Some(pinned) if pinned.session == session => Some(Arc::clone(&pinned.handle)),
        Some(_) => None,
        None => state.session(session),
    }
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
    if matches!(req, Request::Key { .. }) {
        reply.passthrough = true;
    }
    reply
}

/// 锁内判定:本请求重算出的页必须在锁释放后走两段式封页。
///
/// 返回 `Some(instance)` 时调用方**必须**在 `with_live`/`with` 之外调用
/// [`seal_prepared_page`]:会话锁在 `prepare` 返回时就已经释放,评分与融合
/// 在锁外完成,最终只由唯一 `finish` 落地一页。
///
/// 不适用增强的入口在这里**显式**撤销在途增强,并显式只保留引擎自算的
/// 安全基础页:私密输入、用户正在翻页/选词(冻结重排)、组合已经结束。
/// 这三条都不建事务槽,因此也不存在任何"稍后回到旧增强路径"的可能。
fn seal_after_rerank(state: &State, session: u64, s: &Session, reranked: bool) -> Option<u64> {
    if !reranked {
        return None;
    }
    let incarnation = s.incarnation;
    if s.private {
        // 私密输入不发布新页:撤掉在途增强,基础键照常应答。
        crate::sync_rerank::cancel_transaction(session, incarnation, CancelReason::PrivacyChanged);
        state.ranking_metrics.skipped_private();
        return None;
    }
    if freezes_reordering(s.expanded, s.engine.page(), s.engine.highlight()) {
        // 用户正在翻页/移动高亮:显式只封基础页,不冻结用户看到的列表。
        crate::sync_rerank::cancel_transaction(session, incarnation, CancelReason::NewKey);
        state.ranking_metrics.skipped_expanded();
        return None;
    }
    if s.engine.composition().is_none() {
        // 组合结束:没有可封的页,但必须撤销在途增强,避免迟到增强复活旧页。
        crate::sync_rerank::cancel_transaction(
            session,
            incarnation,
            CancelReason::CompositionEnded,
        );
        return None;
    }
    Some(incarnation)
}

/// 锁外两段式封页的唯一入口:`prepare` → 释放会话锁 → `run_worker`。
fn seal_prepared_page(state: &State, handle: &Arc<SessionHandle>, instance: u64) {
    use crate::sync_rerank::{self, Stage};
    let freeze = Stage::Freeze.start();
    let result = handle.prepare(state, instance, CapabilitySet::BASIC_INPUT);
    drop(freeze);
    match result {
        Ok(prepared) => {
            sync_rerank::run_worker(state, handle, prepared);
        }
        Err(rejection) => {
            // 旧页/旧槽/旧代:一个字节都不落地,只记匿名原因。
            println!("封页拒绝({}): 会话实例={instance}", rejection.label());
            state.ranking_metrics.stale_result();
        }
    }
}

/// 锁外封页的唯一收尾:按已核句柄走两段式,再按需把已封页投影进回包。
///
/// 句柄只在这里解析一次;已核 `pinned` 优先,进程内入口才按会话号回表。
fn seal_after_unlock(
    state: &State,
    pinned: &Option<PinnedSession>,
    session: u64,
    seal: Option<u64>,
    reply: Option<&mut Reply>,
) {
    let Some(instance) = seal else {
        return;
    };
    let Some(handle) = session_handle(state, pinned, session) else {
        return;
    };
    seal_prepared_page(state, &handle, instance);
    if let Some(reply) = reply {
        fill_sealed_reply(state, &handle, instance, reply);
    }
}

/// 已封页回包:候选与页身份只取活可见代上的封口页。
///
/// 封口失败(撤销/旧代)时 `fill_page` 会清空候选与本次上屏片段,只留
/// 内联文本与模式,绝不把旧页冒充成新页。
fn fill_sealed_reply(state: &State, handle: &Arc<SessionHandle>, instance: u64, reply: &mut Reply) {
    let Some(mut s) = handle.lock_live(instance) else {
        return;
    };
    s.sync_memory();
    fill_page(state, &mut s, reply);
    reply.preedit = s.view.preedit.clone();
    reply.chinese = s.engine.mode() == Mode::Chinese;
    reply.fullwidth = s.view.fullwidth;
}

/// 把当前页写给宿主;v6 动作表与页面同源于 R19C 的 `current_page_identity()`。
///
/// 返回 `false` 表示这一页已经失效:候选被清空,不得从 `view` 或缓存应答里
/// 再发布任何个人投影。
fn fill_page(state: &State, s: &mut Session, reply: &mut Reply) -> bool {
    if reject_stale_page(state, s) {
        // 旧页整份拒绝:候选与本次上屏片段都不发布,只留内联文本与模式。
        reply.candidates.clear();
        reply.commits.clear();
        reply.commit_parts.clear();
        reply.commit_batch = None;
        reply.page = 0;
        reply.highlight = 0;
        reply.page_size = s.view.page_size;
        reply.publication_revision = 0;
        reply.fullwidth = s.view.fullwidth;
        return false;
    }
    match s.engine.current_page_identity() {
        Some(identity) => {
            reply.candidates.clear();
            reply
                .candidates
                .extend(identity.actions.iter().map(|action| action.text.clone()));
            reply.page = identity.page;
            reply.page_size = identity.page_size;
            reply.highlight = identity.highlight;
            reply.publication_revision = s.engine.publication_revision();
            reply.fullwidth = s.view.fullwidth;
            true
        }
        None => {
            // 没有组合/没有发布帧:空页是安全页,沿用视图即可。
            fill_view(reply, &s.view);
            true
        }
    }
}

/// 只带当前安全页的应答;旧页只能给中性响应。
fn page_reply(state: &State, s: &mut Session) -> Reply {
    // current_reply 先带上内联文本与模式;候选随后由当前页身份覆盖,
    // 旧页在这里被清空而不是原样返回。
    let mut reply = current_reply(s);
    fill_page(state, s, &mut reply);
    reply
}

/// 退出时只等一次记忆回执;重复 Shutdown 不第二次等盘。
fn memory_shutdown_receipt(state: &State) -> ShutdownReceipt {
    let mut slot = state
        .shutdown_receipt
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(receipt) = *slot {
        return receipt;
    }
    let receipt = state.shared_memory.shutdown();
    *slot = Some(receipt);
    receipt
}

/// 把 R17M 的删除事实显式映射成协议等级,不把内存态冒充持久删除。
fn deletion_level(receipt: &ShutdownReceipt) -> lueying_protocol::v6::V6DeletionLevel {
    use lueying_protocol::v6::V6DeletionLevel;
    if receipt.process_watermark == 0 && receipt.durable_watermark == 0 && !receipt.pending {
        return V6DeletionLevel::None;
    }
    if receipt.durable_watermark != 0
        && receipt.durability == lueying_server::memory_store::DurabilityAckLevel::PowerLossVerified
        && !receipt.pending
    {
        return V6DeletionLevel::Physical;
    }
    V6DeletionLevel::Logical
}

fn import_failed(state: &State, reason: &str) -> Reply {
    let mut reply = neutral(state);
    reply.ext = Some(lueying_protocol::ExtReply {
        ok: false,
        value: serde_json::Value::Null,
        error: reason.to_string(),
    });
    reply
}

/// Hello 的唯一安装路径:构造会话后按 owner+instance 原子安装。
///
/// 管道/v6 走这里并带上所有者记录;进程内调用传 `owner=None`。
/// 这里的 app_host 来自内核核实的映像名,应用策略绝不取 Host 自报名称。
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_hello_verified(
    state: &State,
    session: u64,
    host: String,
    app_host: Option<String>,
    session_grant: SessionGrant,
    incarnation: u64,
    owner: Option<crate::pipe::policy::OwnerRecord>,
) -> Result<Reply, crate::pipe::policy::OwnerError> {
    let policy_host = app_host
        .or_else(|| crate::pipe::policy::host_policy_name(&host))
        .unwrap_or_default();

    // 按应用覆盖:apps.toml 已经并进配置层,这里只查表。
    let app = state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .app_override(&policy_host);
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
    // 初始隐私态是未知:在收到明确非私密且已授权的上下文之前,
    // 不读取、不学习、不暴露任何个人证据(Fail-Closed)。
    let access = engine.apply_memory_policy(&session_memory_policy(
        &engine,
        app_learning,
        true,
        PrivacyState::Unknown,
        session_grant,
    ));
    let chinese = engine.mode() == Mode::Chinese;
    // 新实例的请求序号从头开始;旧实例的键带旧 incarnation,无法命中。
    crate::sync_rerank::forget_transactions(session);
    // 写回证明是学习生效的唯一入口:v5 回 ACK 才晋升;v3/v4 没有
    // 证明,提交照常上屏,待确认意图在应答后立即作废。
    lueying_server::commit_coordinator::CommitCoordinator::defer_learning(&mut engine);
    let mut session_state = Session {
        v1: state.v1.as_ref().map(|g| {
            Box::new(lueying_server::v1_switch::Service::new(
                g,
                session,
                session_grant.connection,
                incarnation,
            ))
        }),
        session,
        expanded: false,
        grid_clipped_slot: None,
        incarnation,
        wire_version: session_grant.wire_version,
        // 票据按线上版本提出:旧协议在这里自动降为仅基础输入。
        ticket: ConnectionTicket::issued_for_wire(
            session_grant.wire_version,
            session,
            incarnation,
            session_grant.capabilities,
        ),
        grant: session_grant,
        engine,
        view: SessionView {
            host: if state.v1.is_some() {
                policy_host
            } else {
                host
            },
            chinese,
            fullwidth: state.fullwidth.load(Ordering::Relaxed),
            ..SessionView::default()
        },
        ui_reply: None,
        host_draws: false,
        private: access.privacy.is_restricted() || !access.can_read_host,
        app_learning,
        focused: true,
        access,
        // 没有个人写入能力的连接不建立神经记忆域;基础打字照常。
        neural_memory: if state.v1.is_none() && session_grant.can_write_personal() {
            state
                .sync_tx
                .as_ref()
                .and_then(|tx| tx.session_memory(Lease::new(session, incarnation)))
        } else {
            None
        },
        context_epoch: 0,
        context_seq: 0,
        anchor_revision: 0,
        coordinator: lueying_server::commit_coordinator::CommitCoordinator::new(
            session,
            incarnation,
            session_grant.wire_version,
        ),
        shared_memory: state.shared_memory.clone(),
        memory_scope: MemoryScope::Global,
        memory_revision: MemoryRevision(0),
        memory_expose: false,
        // Hello 时还没有组合:空页在任何代上都不含个人投影。
        page_gen: Some(state.shared_memory.read_stamp().visible_gen),
        memory_visible_gen: state.shared_memory.read_stamp().visible_gen,
        // 新实例从 0 起算:重连后旧序号的令牌连水位都对不上。
        seal_seq: 0,
        request_before_rev: 0,
        stale_pages: 0,
        stale_acks: 0,
    };
    // Hello 当帧就安装最新不可变快照;没有个人读取位的连接不得装配。
    // 这里显式再登记一次线上版本:协调器与票据都按同一版本解释。
    session_state.set_wire_version(session_grant.wire_version);
    if state.v1.is_none() && session_grant.can_read_personal() {
        state
            .shared_memory
            .apply_snapshot_to_engine(&mut session_state.engine, session_state.memory_scope);
        let stamp = state.shared_memory.read_stamp();
        session_state.memory_revision = stamp.revision;
        session_state.memory_expose = stamp.expose;
        session_state.memory_visible_gen = stamp.visible_gen;
        session_state.page_gen = Some(stamp.visible_gen);
    }
    session_state.begin_page_scope();
    let handle = SessionHandle::new(session_state);
    let previous = state.install_session(session, incarnation, handle, owner)?;
    if let Some(previous) = previous {
        cleanup_previous_session(state, session, previous);
    }
    state.activate(session);
    touch_view(state);
    Ok(neutral(state))
}

fn cleanup_previous_session(state: &State, session: u64, previous: Arc<SessionHandle>) {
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
    // 无论从管道还是测试入口进来,事务起点都只在这里捕获一次;嵌套的
    // RequestStart 保留最外层时刻,不会给重排层重新发一窗。
    let _started = crate::sync_rerank::request_start();
    let _deadline = request_deadline_scope();
    if let Some(reason) = authorize_request(state, &req, grant, pinned.as_ref()) {
        println!(
            "拒绝会话请求 {}({}): 会话={:?}",
            req.kind(),
            reason.as_str(),
            req.session_id()
        );
        return denied_request_reply(state, &req);
    }
    if state.v1.is_some()
        && let Some(session) = req.session_id()
        && !matches!(req, Request::Hello { .. } | Request::Goodbye { .. })
    {
        return dispatch_v1(state, &pinned, session, &req);
    }
    match req {
        Request::V1 { .. } => denied_request_reply(state, &req),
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
        Request::Key { session, key } => {
            state.activate(session);
            let Some(handle) = session_handle(state, &pinned, session) else {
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
                // 已核 Arc 在锁内再核活代:替换后的新会话不能被旧请求操作。
                if pinned.as_ref().is_some_and(|p| s.incarnation != p.instance) {
                    return (
                        Reply {
                            passthrough: true,
                            chinese: state.chinese.load(Ordering::Relaxed),
                            fullwidth: state.fullwidth.load(Ordering::Relaxed),
                            ..Reply::default()
                        },
                        None,
                    );
                }
                // 鼠标点选可能还没被 TSF 的 Sync 取走;先记下,和本次按键的
                // 结果一起写,避免快速连打把点选上屏吞掉。旧页上的缓存应答
                // 在这里被拒绝并丢弃,不再参与本次上屏。
                let carried = take_live_ui_reply(state, s);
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
                    let mut reply = page_reply(state, s);
                    reply.passthrough = !composing;
                    return (reply, None);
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
                    return (
                        Reply {
                            passthrough: true,
                            chinese: state.chinese.load(Ordering::Relaxed),
                            fullwidth: state.fullwidth.load(Ordering::Relaxed),
                            ..Reply::default()
                        },
                        None,
                    );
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
                        return (page_reply(state, s), None);
                    }
                    if !s.expanded && engine_key == Key::Down {
                        expand_grid(s);
                        if let Some(carried) = carried {
                            s.ui_reply = Some(carried);
                        }
                        return (page_reply(state, s), None);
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
                        return (page_reply(state, s), None);
                    }
                }
                let shift_toggle = state
                    .config
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .shift_toggle;
                if engine_key == Key::Shift && !shift_toggle {
                    // 不切模式,但要把当前内联文本原样带回,免得 TSF 清掉组合。
                    let mut reply = page_reply(state, s);
                    if let Some(carried) = carried {
                        reply.merge_carried(carried);
                    }
                    return (reply, None);
                }
                let before_mode = s.engine.mode();
                let before_rev = s.engine.revision();
                let was_composing = s.engine.composition().is_some();
                // 每次按键刷新本地时间,跨午夜/夏令时切换后日期仍然正确。
                s.engine.set_now(local_time());
                let typing = typing_on(state, &s);
                s.engine.set_typing_log(typing);
                // 提交归属链的作用域在按键前更新:焦点代次变化会先断链,
                // 新提交不会与旧焦点下的片段拼成同一条可学习链。
                s.sync_commit_scope();
                if carried.is_some() {
                    // 还有候选窗点选结果没写回时,宿主文档末尾不能证明是
                    // 本 IME 刚提交的片段:退格不得据此撤回任何学习。
                    s.engine.invalidate_continuity();
                }
                let pool = crate::sync_rerank::Stage::Process.start();
                let events = s.engine.process(engine_key);
                drop(pool);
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
                // 锁内只判定;真正的两段式封页在锁释放之后。
                let seal = seal_after_rerank(state, session, s, s.engine.revision() != before_rev);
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
                fill_page(state, s, &mut reply);
                s.bind_reply(&mut reply);
                if s.engine.mode() != before_mode {
                    switched = Some((
                        s.engine.mode() == Mode::Chinese,
                        s.view.caret.filter(|_| was_composing),
                    ));
                }
                (reply, seal)
            });
            let (mut reply, seal) = reply;
            if let Some(instance) = seal {
                // 会话锁已经释放:prepare → run_worker → 已封页回包。
                seal_prepared_page(state, &handle, instance);
                fill_sealed_reply(state, &handle, instance, &mut reply);
            }
            if let Some((chinese, caret)) = switched {
                set_global_mode(state, chinese, caret, ModeFeedback::Badge);
            }
            reply
        }
        Request::ToggleMode { session } => {
            toggle_mode_with(state, session, pinned.as_ref(), ModeFeedback::Badge)
        }
        Request::Sync { session } => {
            let Some(reply) = with_pinned(state, &pinned, session, |s| {
                // 轮询也是取页入口:旧页立即拒绝,只给中性应答。
                if reject_stale_page(state, s) {
                    return stale_page_reply(state, s);
                }
                // 轮询只暴露已经封口的页:若还有遗留 Pending,先撤销它,
                // 迟到增强包之后再也无法改写这一版候选。
                crate::sync_rerank::cancel_transaction(
                    session,
                    s.incarnation,
                    CancelReason::CompositionEnded,
                );
                let mut reply = take_live_ui_reply(state, s).unwrap_or_default();
                reply.preedit = s.view.preedit.clone();
                reply.chinese = state.chinese.load(Ordering::Relaxed);
                fill_page(state, s, &mut reply);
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
            let _ = with_pinned(state, &pinned, session, |s| {
                // 输入范围每次焦点/组合开始都重报;只把它作为一个约束,
                // 与应用禁学、焦点与授权一起求交集。普通回报不能放宽应用禁学。
                // v5 三态直接进统一权限:Unknown 按无法判断处理(禁采),
                // 不再把「未知」误当成普通字段。
                let privacy = match payload.privacy {
                    lueying_protocol::WirePrivacyState::Unknown => PrivacyState::Unknown,
                    lueying_protocol::WirePrivacyState::Normal => PrivacyState::Normal,
                    lueying_protocol::WirePrivacyState::Private => PrivacyState::Private,
                };
                let was_private = s.private;
                let access = s.apply_privacy(privacy);
                let private = access.is_restricted() || !access.can_read_host;
                let epoch_changed = s.context_epoch != payload.epoch;
                if private || epoch_changed {
                    // 隐私收紧/新焦点代次立即撤销在途增强,旧页不得封口。
                    crate::sync_rerank::cancel_transaction(
                        session,
                        s.incarnation,
                        CancelReason::PrivacyChanged,
                    );
                }
                if private && !was_private {
                    // 私密切换:旧页、旧票、待确认、句流与神经状态一起作废。
                    // 旧页上的页身份与缓存应答立即失效,不再参与任何发布。
                    s.page_gen = None;
                    s.ui_reply = None;
                    s.ticket = s.ticket.with_page(0).with_action_version(0);
                    state.transactions.cancel_session(
                        session,
                        s.incarnation,
                        CancelReason::PrivacyChanged,
                    );
                    s.engine.set_typing_log(false);
                    let _ = s.engine.take_typing_log();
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
            let Some(handle) = session_handle(state, &pinned, session) else {
                return neutral(state);
            };
            let caret = state.live_published(session);
            let caret = caret
                .as_ref()
                .map(|published| published.view.caret.filter(|_| published.composing))
                .unwrap_or(None);
            let reply = handle.with(state, |s| {
                if pinned.as_ref().is_some_and(|p| s.incarnation != p.instance) {
                    return (neutral(state), None);
                }
                let carried = take_live_ui_reply(state, s);
                let before_rev = s.engine.revision();
                s.sync_commit_scope();
                // 组合中切模式要先把拼音原样落定,不能直接清掉用户敲了一半的内容。
                let events = switch_mode(s, chinese);
                if let Some(memory) = &mut s.neural_memory {
                    memory.confirm(&s.engine, &events);
                }
                let seal = seal_after_rerank(state, session, s, s.engine.revision() != before_rev);
                let mut reply = reply_from(s, &events);
                if let Some(carried) = carried {
                    reply.merge_carried(carried);
                }
                refresh_view(s);
                fill_page(state, s, &mut reply);
                s.bind_reply(&mut reply);
                (reply, seal)
            });
            let (mut reply, seal) = reply;
            if let Some(instance) = seal {
                seal_prepared_page(state, &handle, instance);
                fill_sealed_reply(state, &handle, instance, &mut reply);
            }
            set_global_mode(state, chinese, caret, ModeFeedback::Badge);
            reply
        }
        Request::ToggleFullwidth { session } => {
            // 会话不存在时同 ToggleMode:全局位照翻,新会话上线时跟随。
            if session_handle(state, &pinned, session).is_none() {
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
            if session_handle(state, &pinned, session).is_none() {
                return neutral(state);
            }
            set_global_fullwidth(state, fullwidth);
            // 系统 compartment 的回调可能正组着句;带上当前内联文本,
            // 让 TSF 的 apply_reply 重写同一份预编辑而不是把它清掉。
            let mut reply = neutral(state);
            if let Some(published) = state.live_published(session) {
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
            if let Some(handle) = session_handle(state, &pinned, session) {
                let Some(mut s) = (match pinned.as_ref() {
                    Some(pinned) if pinned.session == session => handle.lock_live(pinned.instance),
                    _ => Some(handle.lock()),
                }) else {
                    return reply;
                };
                s.begin_page_scope();
                if let Some(memory) = &mut s.neural_memory {
                    memory.reset();
                }
                // 失焦/换输入框时作废在途的 UIA 读取;新 Context 会带来新代次。
                // 隐私状态属于上一个输入范围:回报前按 Unknown 处理,不读取/采集
                // 正文,也不允许私密字段里尚未落定的片段被学习。
                s.focused = focused;
                let _ = s.apply_privacy(PrivacyState::Unknown);
                // 换焦点/输入范围以后旧页不再属于当前输入;隐私未知时连
                // 旧票与句流都立即作废,绝不把上一个输入范围的候选带过来。
                s.page_gen = None;
                s.ui_reply = None;
                s.ticket = s.ticket.with_page(0).with_action_version(0);
                state.transactions.cancel_session(
                    session,
                    s.incarnation,
                    CancelReason::FocusChanged,
                );
                s.engine.set_typing_log(false);
                let _ = s.engine.take_typing_log();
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
                let carried = take_live_ui_reply(state, &mut s);
                if !focused {
                    // 失焦:把敲了一半的拼音整串落定,再清上下文。
                    // 只按一次空格会留下吃前缀候选之后的残余拼音。
                    let typing = typing_on(state, &s);
                    s.engine.set_typing_log(typing);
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
                fill_page(state, &mut s, &mut reply);
                // 清组合/换输入框后,待写回的内联文本必须跟上当前状态。
                sync_ui_reply(state, &mut s);
                s.bind_reply(&mut reply);
                if handle.publish(&s) {
                    touch_view(state);
                }
            }
            reply
        }
        Request::CompositionTerminated { session } => {
            let _ = with_pinned(state, &pinned, session, |s| {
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
                sync_ui_reply(state, s);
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
            let _ = with_pinned(state, &pinned, session, |s| {
                s.view.caret = Some((left, top, right, bottom));
            });
            Reply::default()
        }
        Request::Pick { session, slot } => {
            state.activate(session);
            let seal = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return None;
                }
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
                let seal = seal_after_rerank(state, session, s, s.engine.revision() != before);
                refresh_view(s);
                queue_pick(s, &events);
                seal
            });
            // 点选上屏已经排进待写回队列;封页只发生在会话锁之外。
            seal_after_unlock(state, &pinned, session, seal.flatten(), None);
            Reply::default()
        }
        Request::Pin { session, slot } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
                s.engine.pin_in_page(slot);
                refresh_view(s);
            });
            Reply::default()
        }
        Request::Demote { session, slot } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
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
        Request::PinIndex { session, gidx } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
                s.engine.pin(gidx);
                refresh_view(s);
            });
            Reply::default()
        }
        Request::DemoteIndex { session, gidx } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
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
        Request::PickIndex { session, index } => {
            state.activate(session);
            let mut reply = Reply::default();
            if let Some((out, seal)) = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return (stale_page_reply(state, s), None);
                }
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
                let seal = seal_after_rerank(state, session, s, s.engine.revision() != before);
                refresh_view(s);
                queue_pick(s, &events);
                // 宿主自绘候选时由 TSF 直接收走上屏文本并写进文档,
                // 不走候选窗的 Sync 队列。
                let mut reply = reply_from(s, &events);
                fill_page(state, s, &mut reply);
                s.bind_reply(&mut reply);
                (reply, seal)
            }) {
                reply = out;
                seal_after_unlock(state, &pinned, session, seal, Some(&mut reply));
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
            if let Some((out, seal)) = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return (stale_page_reply(state, s), None);
                }
                if s.engine.publication_revision() != publication_revision {
                    // 过期操作不执行错误候选,只返回当前安全页。
                    return (page_reply(state, s), None);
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
                let seal = seal_after_rerank(state, session, s, s.engine.revision() != before);
                refresh_view(s);
                queue_pick(s, &events);
                let mut reply = reply_from(s, &events);
                fill_page(state, s, &mut reply);
                s.bind_reply(&mut reply);
                (reply, seal)
            }) {
                reply = out;
                seal_after_unlock(state, &pinned, session, seal, Some(&mut reply));
            }
            reply
        }
        Request::PinAt {
            session,
            slot,
            publication_revision,
        } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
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
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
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
            if let Some((out, seal)) = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return (stale_page_reply(state, s), None);
                }
                if s.engine.publication_revision() != publication_revision {
                    return (page_reply(state, s), None);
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
                let seal = seal_after_rerank(state, session, s, s.engine.revision() != before);
                refresh_view(s);
                queue_pick(s, &events);
                let mut reply = reply_from(s, &events);
                fill_page(state, s, &mut reply);
                s.bind_reply(&mut reply);
                (reply, seal)
            }) {
                reply = out;
                seal_after_unlock(state, &pinned, session, seal, Some(&mut reply));
            }
            reply
        }
        Request::PinIndexAt {
            session,
            gidx,
            publication_revision,
        } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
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
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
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
            let Some(reply) = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return stale_page_reply(state, s);
                }
                let carried = take_live_ui_reply(state, s);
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
                fill_page(state, s, &mut reply);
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
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
                if index < s.engine.candidates_detailed().len() {
                    s.grid_clipped_slot = None;
                }
                if s.engine.set_highlight(index) {
                    // 用户正在挑候选,停顿重排不能把高亮挪走。
                    refresh_view(s);
                    sync_ui_reply(state, s);
                }
                fill_page(state, s, &mut reply);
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
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
                if s.expanded {
                    // 用户正在滚动候选,别让停顿重排回来把列表换掉。
                    scroll_grid(s, delta);
                    sync_ui_reply(state, s);
                }
            });
            Reply::default()
        }
        Request::ScrollTo { session, offset } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
                if s.expanded {
                    // 拖动滚动条期间同样冻结重排,列表不会在指下换词。
                    let layout = GridLayout::new(s.view.candidates.iter().map(String::as_str));
                    scroll_grid_to(s, &layout, offset);
                    sync_ui_reply(state, s);
                }
            });
            Reply::default()
        }
        Request::SetPageSize { session, size } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
                s.engine.set_page_size(size);
                refresh_view(s);
            });
            neutral(state)
        }
        Request::Expand { session } => {
            state.activate(session);
            let _ = with_pinned(state, &pinned, session, |s| {
                if reject_stale_page(state, s) {
                    return;
                }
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
            let _ = with_pinned(state, &pinned, session, |s| {
                s.host_draws = host_draws;
            });
            neutral(state)
        }
        Request::ReloadConfig => {
            if let Some(path) = &state.config_path {
                let cfg = config::load(path);
                let typing = apply_config(state, cfg);
                if let Some(error) = typing.error() {
                    // 撤权失败不能拿一个空应答冒充成功;调用方必须知道
                    // 写屏障未确认/通道锁闭。
                    let mut reply = neutral(state);
                    reply.ext = Some(lueying_protocol::ExtReply {
                        ok: false,
                        value: serde_json::Value::Null,
                        error: error.to_string(),
                    });
                    return reply;
                }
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
        Request::ExportUser => {
            // 只导出显式来源。自动学习证据留在可撤销事件层,绝不因为一次
            // 设置窗导出就整份变成明文;日志与应答计数明确区分两者。
            let (text, entries) = {
                let explicit = state
                    .explicit_user
                    .read()
                    .unwrap_or_else(|p| p.into_inner());
                (explicit.export(), explicit.len())
            };
            println!("导出显式词库 {entries} 条(自动学习证据不参与导出)");
            Reply {
                user: text,
                user_entries: entries,
                ..Reply::default()
            }
        }
        Request::ImportUser { text } => {
            // R17D 单次来源边界:先在临时 UserDict 解析现有 manual + 新文本,
            // 只有整份可解析且 save_manual 成功后,才切换只读投影。
            // 失败(旧档案/损坏/读错/坏行)不碰原文件,也不改现有 manual。
            if !state.manual_overwrite_allowed.load(Ordering::Acquire) {
                println!("拒绝导入:目标不是可覆盖的显式快照,原件保留");
                return import_failed(state, "目标用户词库不是可覆盖的显式快照;原件保留");
            }
            let baseline = state
                .explicit_user
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .export();
            let mut staging = UserDict::new();
            let mut skipped = 0usize;
            for chunk in [baseline.as_str(), text.as_str()] {
                let report = staging.import_explicit_snapshot(chunk);
                skipped += report.skipped;
            }
            if skipped > 0 {
                println!("拒绝导入:{skipped} 行无法解析;整份拒收,原件保留");
                return import_failed(state, "导入内容有无法解析的行;整份拒绝,原件保留");
            }
            let Some(path) = crate::user_store::path() else {
                return import_failed(state, "用户词库不可持久化;导入未生效");
            };
            if let Err(error) = crate::user_store::save_manual(&staging, &path) {
                println!("导入落盘失败:{error};原件保留,投影未切换");
                return import_failed(state, "显式词库落盘失败;原件保留");
            }
            // 只有持久化成功后才切换只读投影与运行期混合词库。
            let imported = staging.len();
            *state
                .explicit_user
                .write()
                .unwrap_or_else(|p| p.into_inner()) = staging;
            state
                .user
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .import(&text);
            state
                .manual_overwrite_allowed
                .store(true, Ordering::Release);
            println!("导入显式词库:当前显式快照 {imported} 条(自动学习不写盘)");
            let cfg = state
                .config
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            apply_config(state, cfg);
            group_reply(&state.explicit_user)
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
            // 顺序固定:先禁止扩展宿主重拉,再让后台整理线程处理完队列并落盘。
            // **绝不**在退出时把共享混合 UserDict 导出到 user.tsv:自动学习
            // 证据只留在可撤销事件层,退出不是隐式明文导出边界。
            state.ext.stop_respawn();
            // R17M 的唯一回执只等一次;删除等级显式映射,不把内存态
            // 冒充持久删除。重复 Shutdown 直接复用同一份回执。
            let receipt = memory_shutdown_receipt(state);
            let level = deletion_level(&receipt);
            println!(
                "服务退出:不导出共享混合词库,user.tsv 保持最后一份显式快照;可见代={}, 删除等级={:?}, 待完成={}",
                receipt.visible_gen, level, receipt.pending
            );
            state.ext.terminate_host();
            SHUTDOWN_READY.store(true, Ordering::Release);
            Reply::default()
        }
        Request::CommitAck(batch) => {
            // 事务协调:校验会话实例、焦点代次与批次号后,才决定是否执行
            // 学习增量。报文只含提交身份与状态,不含正文。
            if let Some(handle) = session_handle(state, &pinned, batch.session) {
                let live = match pinned.as_ref() {
                    Some(pinned) if pinned.session == batch.session => {
                        handle.lock_live(pinned.instance)
                    }
                    _ => Some(handle.lock()),
                };
                if let Some(mut s) = live {
                    s.begin_page_scope();
                    // 旧页上的 ACK 不得学习:可见代已经推进时整条拒绝,
                    // 并清掉待确认摘要,不让旧正文留在内存里。
                    if reject_stale_page(state, &mut s) {
                        s.stale_acks = s.stale_acks.saturating_add(1);
                        let _ = s
                            .clear_pending_batches(lueying_memory::event::DiscardReason::Cancelled);
                        if handle.publish(&s) {
                            touch_view(state);
                        }
                    } else {
                        let _totals = s.apply_commit_ack(&batch);
                    }
                }
            }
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
                cleanup_previous_session(state, session, previous);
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
fn typing_on(state: &State, s: &Session) -> bool {
    // 配置总开关之外还有三道实时闸门:个人写入、焦点、隐私 Normal。
    state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .typing_log
        && s.typing_authorized()
}

/// 把引擎里收齐的句子交给落盘线程;没有句子时什么也不做。
/// 授权在最后一刻再核一次:隐私/焦点/写入位在按键中途变化时不得落盘。
fn send_typing(state: &State, s: &mut Session) {
    // 发送前再核一次活代:旧页上的句子绝不能写进新代的明文记录。
    if !typing_on(state, s) || reject_stale_page(state, s) {
        s.engine.set_typing_log(false);
        let _ = s.engine.take_typing_log();
        return;
    }
    let sentences = s.engine.take_typing_log();
    if !sentences.is_empty() {
        let _ = state.typing_tx.send(sentences);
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
        let releases = state.v1.as_ref().unwrap();
        let deleting = matches!(op, Operation::DeleteAuto);
        let mut watermark = releases.watermark();
        let mut ok = {
            let Some(mut owner) = p.handle.lock_live(p.instance) else {
                return denied_request_reply(state, req);
            };
            if !owner.grant.can_manage() {
                return denied_request_reply(state, req);
            }
            let service = owner.v1.as_mut().unwrap();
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
                    ok &= s.v1.as_mut().unwrap().delete_auto();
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
        Request::ToggleMode { .. }
        | Request::Key {
            key: KeyMsg::Shift, ..
        } => return toggle_mode(state, session, ModeFeedback::Toolbar),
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
        let (cfg, scheme) = {
            let c = state.config.read().unwrap();
            (c.long_term_memory, c.scheme)
        };
        let personal = s.grant.personal_scope_authorized()
            && cfg.expose
            && cfg.word_level
            && s.app_learning != LearningMode::Disabled;
        let access = Grant {
            select: s.focused && s.view.chinese,
            context: s.grant.can_read_personal() && s.focused,
            personal,
            learn: personal,
            ..Default::default()
        };
        let service = s.v1.as_mut().expect("startup switch");
        service.output_mode(
            s.view.fullwidth,
            state.config.read().unwrap().chinese_punct,
            &s.view.host,
        );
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
