//! Windows 宿主进程:启动、共享状态、会话辅助函数。
//!
//! 请求分发在 `request` 子模块;两边共享 `State`/`Session` 与私有辅助函数,
//! 拆分只改变文件边界,不改变可见性和调用路径。

#[path = "server_request.rs"]
pub(crate) mod request;

#[path = "server_ext.rs"]
mod ext;

/// TSF 不覆盖的宿主的回落输入通道(低层钩子)。
#[path = "fallback.rs"]
pub(crate) mod fallback;

mod ops;
pub(crate) use ops::*;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, mpsc};
use std::time::Duration;

use crate::context::ContextProvider;
use crate::pipe::policy::{OwnerError, OwnerRecord, OwnerTable};
use lueying_ext::host::{Done, Provider};
use lueying_protocol::{
    CapabilitySet, ConnectionTicket, KeyMsg, Reply, Request, SessionView, TicketRejection,
    pipe_name,
};
use lueying_server::active_session::ActiveSession;
use lueying_server::config::{self, AppConfig};
use lueying_server::ext_link::{ExtLink, Handler, Replier, Request as ExtRequest};
use lueying_server::services::{OutputProvider, PanelProvider};
use lueying_server::session_instance::Incarnations;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::HSTRING;

/// 当前会话的单实例锁;返回的句柄要活到进程结束。
pub(super) fn single_instance() -> Option<HANDLE> {
    let pipe = pipe_name();
    let short = pipe.trim_start_matches(r"\\.\pipe\");
    let name = HSTRING::from(format!("Local\\{short}"));
    let handle = unsafe { CreateMutexW(None, true, &name) }.ok()?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(handle)
}

pub(super) struct Session {
    pub(super) v1: Box<lueying_server::v1_switch::Service>,
    /// 管道会话号;提交归属链据此区分会话。
    pub(super) session: u64,
    pub(super) view: SessionView,
    /// 本会话实例的世代号;同线程号重连后换新号,旧实例的后台决策据此作废。
    pub(super) incarnation: u64,
    /// 本会话绑定的连接授权:身份是否验证、线上版本与能力位。
    /// 个人读写/学习只看这里,不再相信静态常量或请求自报的层级。
    pub(super) grant: SessionGrant,
    /// 服务端最近一次成功受理后保存的连接/会话票据。
    /// 旧代、旧连接、旧隐私代次与提权请求都在这里被拒。
    pub(super) ticket: ConnectionTicket,
    /// 候选窗鼠标点选/翻页产生的待写回内容,TSF 的 `Sync` 取走。
    pub(super) ui_reply: Option<Reply>,
    /// 宿主已接管候选绘制;候选窗让位给宿主/读屏。
    pub(super) host_draws: bool,
    /// 当前输入范围是密码/隐私字段;运行期扩展整个跳过。
    pub(super) private: bool,
    /// 当前焦点是否在本输入框;与输入范围隐私一起参与权限求交。
    pub(super) focused: bool,
    pub(super) context_epoch: u64,
}

/// 一条管道连接在会话建立时获得的授权快照。
///
/// 它由 `pipe` 在对端身份采集完成后构造,并随 `Hello` 固定在会话上;
/// 之后同一连接上的每个请求都按这份快照复验。基础输入与个人读写/学习
/// 在这里分开:低完整性、AppContainer、旧协议连接只有基础输入位。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SessionGrant {
    /// 连接号;0 表示服务进程内部调用(UI/单测),不来自管道对端。
    pub(super) connection: u64,
    pub(super) wire_version: u32,
    pub(super) capabilities: CapabilitySet,
}

impl SessionGrant {
    pub(super) const fn new(
        connection: u64,
        wire_version: u32,
        capabilities: CapabilitySet,
    ) -> Self {
        Self {
            connection,
            wire_version,
            capabilities,
        }
    }

    /// 服务进程内部(候选窗、单测)的完全信任快照。
    ///
    /// 进程内不是旧线协议连接:版本标记用 v6,才能保住内部 UI 的
    /// 个人/管理位;管道 v3–v5 仍由 `basic_only` 与显式白名单限制。
    pub(super) const fn in_process() -> Self {
        Self::new(
            0,
            lueying_protocol::V6_PROTOCOL_VERSION,
            CapabilitySet::SERVER_INTERNAL,
        )
    }

    /// 旧协议、未验证对端与回落宿主只拿基础输入。
    pub(super) const fn basic_only(connection: u64, wire_version: u32) -> Self {
        Self::new(connection, wire_version, CapabilitySet::BASIC_INPUT)
    }

    /// 线上版本上限与连接实授能力位求交后的有效能力。
    ///
    /// 上限必须走 R15P 的显式白名单:只有 v6 有个人与管理上限,
    /// v3/v4/v5 即使被错误构造了个人位,也不能在会话里重新长出学习/管理。
    pub(super) const fn effective_capabilities(self) -> CapabilitySet {
        match lueying_protocol::version::negotiate_v6(self.wire_version) {
            Ok(ceiling) => self.capabilities.intersection(ceiling),
            Err(_) => CapabilitySet::NONE,
        }
    }

    pub(super) const fn can_read_personal(self) -> bool {
        self.effective_capabilities()
            .contains(CapabilitySet::PERSONAL_READ)
    }

    pub(super) const fn can_write_personal(self) -> bool {
        self.effective_capabilities()
            .contains(CapabilitySet::PERSONAL_WRITE)
    }

    /// 个人输入范围必须同时能读与能写;只给一半时仍按 fail-closed。
    pub(super) const fn personal_scope_authorized(self) -> bool {
        self.can_read_personal() && self.can_write_personal()
    }

    pub(super) const fn can_manage(self) -> bool {
        self.effective_capabilities()
            .contains(CapabilitySet::MANAGE)
    }
}

/// 会话请求被拒的原因;只进日志,不含正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionDenial {
    /// 请求来自另一条连接(会话已被重连或抢占)。
    ConnectionMismatch,
    /// 请求所需能力不在本会话的授权快照里。
    CapabilityMissing,
    /// 票据校验失败。
    Ticket(TicketRejection),
}

impl SessionDenial {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionMismatch => "连接与会话不匹配",
            Self::CapabilityMissing => "会话能力位不足",
            Self::Ticket(reason) => reason.as_str(),
        }
    }
}

impl Session {
    fn composing(&self) -> bool {
        !self.view.raw.is_empty()
    }
    pub(super) fn fence_v1(&mut self) {
        self.v1.fence();
        self.ui_reply = None;
        self.private = true;
        self.context_epoch = self.context_epoch.saturating_add(1);
        self.view = SessionView {
            host: self.view.host.clone(),
            chinese: self.view.chinese,
            fullwidth: self.view.fullwidth,
            ..Default::default()
        };
    }

    /// 本会话当前事实对应的候选票据(尚未提交)。
    pub(super) fn live_ticket(&self) -> ConnectionTicket {
        // 线上版本是能力上限之一:即使调用方把 grant 构造错了,旧协议也
        // 不能在这里重新长出个人读写或管理位。
        let ceiling = self.grant.effective_capabilities();
        ConnectionTicket {
            session_id: self.session,
            instance_gen: self.incarnation,
            request_seq: self.ticket.request_seq,
            page_id: self.view.page as u64,
            action_version: self.v1.publication_revision(),
            privacy_gen: self.context_epoch,
            capability_mask: ceiling,
        }
    }

    /// 先验票据与连接,再允许任何状态变更。
    ///
    /// 返回 `Ok` 时才把票据推进到这一条请求;拒绝路径不改会话状态,
    /// 也就不会给旧连接留下继续写入学习或管理权限的机会。
    pub(super) fn authorize_request(
        &mut self,
        grant: Option<SessionGrant>,
        required: CapabilitySet,
    ) -> Result<(), SessionDenial> {
        if let Some(grant) = grant
            && grant.connection != self.grant.connection
        {
            return Err(SessionDenial::ConnectionMismatch);
        }
        if !self.grant.effective_capabilities().contains(required) {
            return Err(SessionDenial::CapabilityMissing);
        }
        let live = self.live_ticket().next_request();
        self.ticket
            .validate(&live, required)
            .map_err(SessionDenial::Ticket)?;
        self.ticket = live;
        Ok(())
    }
}
#[derive(Clone, PartialEq)]
pub(super) struct Published {
    pub(super) readings: Option<lueying_server::v1_switch::ReadingNavigation>,
    pub(super) view: SessionView,
    pub(super) private: bool,
    pub(super) host_draws: bool,
    /// 引擎里有组合,不论候选窗是否让位给宿主。
    pub(super) composing: bool,
}

impl Published {
    fn of(s: &Session) -> Self {
        Self {
            view: s.view.clone(),
            readings: s.v1.reading_navigation(),
            private: s.private,
            host_draws: s.host_draws,
            composing: s.composing(),
        }
    }

    /// 不复制视图就能判断发布内容是否变化;候选列表只在真的变了才克隆。
    fn matches(&self, s: &Session) -> bool {
        self.private == s.private
            && self.host_draws == s.host_draws
            && self.composing == s.composing()
            && self.readings == s.v1.reading_navigation()
            && self.view == s.view
    }
}

/// 一个会话:独占锁只护住引擎状态,发布视图走 RwLock,检索与读帧都不排队。
pub(super) struct SessionHandle {
    state: Mutex<Session>,
    published: RwLock<Arc<Published>>,
}

impl SessionHandle {
    fn new(session: Session) -> Arc<Self> {
        let published = Arc::new(Published::of(&session));

        Arc::new(Self {
            state: Mutex::new(session),
            published: RwLock::new(published),
        })
    }
    pub(super) fn lock(&self) -> MutexGuard<'_, Session> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 只在活代仍匹配时拿锁;旧连接/旧实例拿不到新会话。
    pub(super) fn lock_live(&self, instance: u64) -> Option<MutexGuard<'_, Session>> {
        let s = self.lock();
        (s.incarnation == instance).then_some(s)
    }

    /// 独占会话跑一段逻辑;结束时发布视图,有变化就叫醒候选窗。
    pub(super) fn with<R>(&self, state: &State, f: impl FnOnce(&mut Session) -> R) -> R {
        self.with_live(state, None, f)
            .expect("无活代期望时必须执行会话闭包")
    }

    /// 与 [`Self::with`] 相同,但在锁内复验实例代次。
    ///
    /// 请求已经持有 Hello 时核实的 Arc;这里再核一次活代,防止 Arc 在
    /// 替换/断线后继续操作新会话。
    pub(super) fn with_live<R>(
        &self,
        state: &State,
        expected: Option<u64>,
        f: impl FnOnce(&mut Session) -> R,
    ) -> Option<R> {
        let mut s = self.lock();
        if expected.is_some_and(|instance| s.incarnation != instance) {
            return None;
        }
        let out = f(&mut s);
        if self.publish(&s) {
            touch_view(state);
        }
        Some(out)
    }

    /// 把会话当前状态发给只读读者;内容没变就返回 false,调用方不必重绘。
    pub(super) fn publish(&self, s: &Session) -> bool {
        let mut current = self.published.write().unwrap_or_else(|p| p.into_inner());

        if current.matches(s) {
            return false;
        }
        *current = Arc::new(Published::of(s));
        true
    }
}
/// 一次用户主动的模式变化;候选窗同进程的徽标据此短暂显示「中」「英」「全」「半」。
#[derive(Clone, Copy)]
pub(super) struct ModeHud {
    pub(super) label: &'static str,
    pub(super) foreground: usize,
    pub(super) caret: Option<(i32, i32, i32, i32)>,
}

pub(super) struct State {
    pub(super) v1: Option<Arc<lueying_server::v1_switch::Releases>>,
    pub(super) sessions: Mutex<HashMap<u64, Arc<SessionHandle>>>,
    /// 会话所有权与连接绑定。Hello 原子写入,重连/替换/断线/Goodbye
    /// 都只按 owner+instance 条件更新;更大连接号本身不构成接管理由。
    pub(super) owners: Mutex<OwnerTable>,
    /// 每次会话变化自增,候选窗据此决定刷新。
    pub(super) version: AtomicU64,
    /// 每次中英切换自增,模式徽标据此决定是否重新显示。
    pub(super) hud_serial: AtomicU64,
    pub(super) mode_hud: Mutex<Option<ModeHud>>,
    /// 候选窗当前贴光标的上方还是下方;模式徽标据此躲到另一侧。
    pub(super) candidate_above: AtomicBool,
    /// 候选窗的目标矩形(屏幕物理像素);None 为停靠。
    pub(super) candidate_rect: Mutex<Option<(i32, i32, i32, i32)>>,
    /// Rune 本帧绘制的面板矩形(窗口逻辑点)，供回落钩子筛选鼠标事件。
    pub(super) candidate_drawn: rune::Live<[f32; 4]>,
    /// 最近收到按键/光标上报的会话,候选窗只跟它。
    pub(super) active: ActiveSession,
    /// 每个新会话实例领一个世代号;同线程号重连不会复用旧号。
    pub(super) incarnations: Incarnations,
    /// 回落宿主的候选窗锚点查询由独立线程执行。
    pub(super) anchor_tx: Option<mpsc::Sender<crate::uia::AnchorJob>>,
    /// 回落宿主上报的「当前输入法是否掠影」;按键钩子据此让路。
    pub(super) fallback_active: Mutex<HashMap<u32, bool>>,
    /// 设置窗保存的配置;新会话取它,重载时下发给所有会话。
    pub(super) config: RwLock<AppConfig>,
    /// 扩展宿主连接:配置、上下文、外观提交与动作命令都经它转给宿主进程。
    pub(super) ext: Arc<lueying_server::ext_link::ExtLink>,
    /// 扩展 `panel.show` 的宿主选择面板;界面线程启动时装填。
    pub(super) panel_service: Arc<lueying_server::services::PanelProvider>,
    pub(super) config_path: Option<PathBuf>,
    /// 全局中/英模式:所有应用共享,微软拼音同款;新会话上线时跟随。
    pub(super) chinese: AtomicBool,
    /// 全局全角/半角:Shift+Space 或系统转换模式切换;新会话上线时跟随。
    pub(super) fullwidth: AtomicBool,
    memory: Option<Arc<crate::residency::Budget>>,
}

/// 调试快照专用状态:按生产 [`State`] 的形状填默认值,不读配置、不碰
/// 词典/模型/用户数据,也不拉起任何线程或宿主。
#[cfg(debug_assertions)]
pub(crate) fn visual_state() -> Arc<State> {
    let app_config = AppConfig::default();
    Arc::new(State {
        v1: None,
        sessions: Mutex::new(HashMap::new()),
        owners: Mutex::new(OwnerTable::default()),
        version: AtomicU64::new(0),
        hud_serial: AtomicU64::new(0),
        mode_hud: Mutex::new(None),
        candidate_above: AtomicBool::new(false),
        candidate_rect: Mutex::new(None),
        candidate_drawn: rune::Live::new([0.0; 4]),
        active: ActiveSession::new(),
        incarnations: Incarnations::new(),
        anchor_tx: None,
        fallback_active: Mutex::new(HashMap::new()),
        config: RwLock::new(app_config),
        ext: Arc::new(lueying_server::ext_link::ExtLink::disconnected()),
        panel_service: Arc::new(lueying_server::services::PanelProvider::new()),
        config_path: None,
        chinese: AtomicBool::new(true),
        fullwidth: AtomicBool::new(false),
        memory: None,
    })
}

/// 管道与候选窗共用的请求入口;实现放在 `request` 子模块。
///
/// 没有连接上下文的调用(候选窗 UI、单测)按服务进程内部信任处理;
/// 管道必须走 [`handle_with_grant`] 并带上真实连接授权。
pub(crate) fn handle(state: &State, req: Request) -> Reply {
    handle_with_grant(state, req, None)
}

pub(crate) fn handle_with_grant(state: &State, req: Request, grant: Option<SessionGrant>) -> Reply {
    if matches!(
        &req,
        Request::Key { .. }
            | Request::V1 { .. }
            | Request::Expand { .. }
            | Request::Page { .. }
            | Request::Pick { .. }
            | Request::ScrollTo { .. }
    ) && let Some(budget) = &state.memory
    {
        budget.input();
    }
    request::dispatch_with_grant(state, req, grant)
}

/// 一条请求已经核实过的会话句柄。Hello 时按 owner+instance 取一次,
/// 之后整条请求只使用这个 Arc,不再按裸会话号回表找新会话。
#[derive(Clone)]
pub(super) struct PinnedSession {
    pub(super) session: u64,
    pub(super) instance: u64,
    pub(super) handle: Arc<SessionHandle>,
}

pub(crate) fn handle_with_grant_pinned(
    state: &State,
    req: Request,
    grant: Option<SessionGrant>,
    pinned: Arc<SessionHandle>,
) -> Reply {
    if matches!(
        &req,
        Request::Key { .. }
            | Request::V1 { .. }
            | Request::Expand { .. }
            | Request::Page { .. }
            | Request::Pick { .. }
            | Request::ScrollTo { .. }
    ) && let Some(budget) = &state.memory
    {
        budget.input();
    }
    let session = pinned.lock().session;
    let instance = pinned.lock().incarnation;
    request::dispatch_with_grant_pinned(
        state,
        req,
        grant,
        Some(PinnedSession {
            session,
            instance,
            handle: pinned,
        }),
    )
}

impl State {
    /// 按线程号取会话;只取句柄,不碰会话锁。
    pub(super) fn session(&self, id: u64) -> Option<Arc<SessionHandle>> {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .cloned()
    }

    /// 独占一个会话跑一段逻辑;结束时把视图发布出去,有变化就叫醒候选窗。
    pub(super) fn with_session<R>(&self, id: u64, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        Some(self.session(id)?.with(self, f))
    }

    /// 会话表锁只在这里短暂持有;随后按 owner+instance 复验活代。
    /// 这里返回的 Arc 就是本次请求要一直持有的已核句柄,后续处理不再
    /// 按裸会话号回到 `sessions` 表里找新会话。
    pub(super) fn pin_owned(
        &self,
        session: u64,
        connection: u64,
        instance: u64,
    ) -> Option<Arc<SessionHandle>> {
        let owner = self
            .owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve(session)?;
        if owner.connection != connection || owner.instance != instance {
            return None;
        }
        let handle = self.session(session)?;
        if handle.lock().incarnation != instance {
            return None;
        }
        Some(handle)
    }

    /// 登记连接存活。连接结束前,同进程的另一个连接不能抢占它的会话。
    pub(super) fn register_connection(&self, connection: u64) {
        self.owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .register(connection);
    }

    /// Hello 前的所有权预检:不改任何状态。
    pub(super) fn check_owner(&self, owner: &OwnerRecord) -> Result<(), OwnerError> {
        self.owners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .check_install(owner)
    }

    /// Hello 原子安装:所有者表与句柄表在同一次临界区里更新。
    ///
    /// 返回被替换的旧句柄;调用方在锁外取消旧实例的在途事务。
    pub(super) fn install_session(
        &self,
        session: u64,
        instance: u64,
        handle: Arc<SessionHandle>,
        owner: Option<OwnerRecord>,
    ) -> Result<Option<Arc<SessionHandle>>, OwnerError> {
        let Some(owner) = owner else {
            return Ok(self
                .sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session, handle));
        };
        if owner.session != session || owner.instance != instance {
            return Err(OwnerError::Stale);
        }
        let mut owners = self.owners.lock().unwrap_or_else(|p| p.into_inner());
        owners.check_install(&owner)?;
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        // 进程内/回落会话没有管道所有者:管道不能借一次 Hello 把它接管。
        if sessions.contains_key(&session) && owners.resolve(session).is_none() {
            return Err(OwnerError::OwnerAlive);
        }
        let previous = sessions.insert(session, handle);
        owners.install(owner)?;
        Ok(previous)
    }

    /// Goodbye/断线:只有 owner 与活代都匹配才移除句柄。
    pub(super) fn remove_session_owned(
        &self,
        session: u64,
        connection: u64,
        instance: u64,
    ) -> Option<Arc<SessionHandle>> {
        let mut owners = self.owners.lock().unwrap_or_else(|p| p.into_inner());
        let removed = owners.remove_if(session, connection, instance)?;
        let _ = removed;
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let handle = sessions.get(&session)?;
        if handle.lock().incarnation != instance {
            return None;
        }
        sessions.remove(&session)
    }

    /// 连接断开:只清理仍归这条连接所有的会话。
    pub(super) fn release_connection(
        &self,
        connection: u64,
    ) -> Option<(OwnerRecord, Arc<SessionHandle>)> {
        let mut owners = self.owners.lock().unwrap_or_else(|p| p.into_inner());
        let owner = owners.release(connection)?;
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let handle = sessions.get(&owner.session)?;
        if handle.lock().incarnation != owner.instance {
            return None;
        }
        let handle = sessions.remove(&owner.session)?;
        Some((owner, handle))
    }

    /// 全部会话的句柄快照;遍历时不再持有会话表锁。
    pub(super) fn all_sessions(&self) -> Vec<(u64, Arc<SessionHandle>)> {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(&id, handle)| (id, Arc::clone(handle)))
            .collect()
    }

    /// 标记活动会话;换了会话就叫醒候选窗,窗口只跟一个宿主。
    pub(super) fn activate(&self, session: u64) {
        if self.active.activate(session) {
            touch_view(self);
        }
    }

    /// 当前活动会话的发布视图。
    pub(super) fn active_published(&self) -> Option<Arc<Published>> {
        self.live_published(self.active.get())
    }

    pub(super) fn live_published(&self, session: u64) -> Option<Arc<Published>> {
        let handle = self.session(session)?;
        Some(Arc::clone(
            &handle.published.read().unwrap_or_else(|p| p.into_inner()),
        ))
    }
    /// 回落宿主是否正用掠影;没上报过按「不用」处理,先把键让给系统输入法。
    pub(super) fn fallback_active(&self, pid: u32) -> bool {
        *self
            .fallback_active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&pid)
            .unwrap_or(&false)
    }

    /// 记下宿主上报的状态;返回是否发生变化。
    pub(super) fn set_fallback_active(&self, pid: u32, active: bool) -> bool {
        self.fallback_active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(pid, active)
            != Some(active)
    }
}

/// 候选窗的数据变了:版本号自增并叫醒候选窗。
pub(super) fn touch_view(state: &State) {
    state.version.fetch_add(1, Ordering::Release);
    crate::ui::kick_candidate();
    // 输入上下文跟着视图走:隐私门禁与热键的 when 判断在宿主侧用它。
    let active = state.active_published();
    state.ext.set_context(lueying_ext::proto::link::Context {
        private: active.as_ref().is_some_and(|published| published.private),
        editable: active.is_some(),
        composing: active.as_ref().is_some_and(|published| published.composing),
    });
}

/// 模式徽标该刷新了。
pub(super) fn touch_hud(state: &State) {
    state.hud_serial.fetch_add(1, Ordering::Release);
    // 候选窗与徽标是独立 overlay,各自要叫醒。
    crate::ui::kick_hud();
}

/// 把三个标准句柄接到 NUL。进程被无控制台、无句柄继承的方式拉起时,
/// `GetStdHandle` 返回空句柄,`println!` 写失败会直接 panic。
fn attach_null_stdio() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::Console::{
        STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let Ok(nul) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("NUL")
    else {
        return;
    };
    let handle = HANDLE(nul.as_raw_handle());
    unsafe {
        let _ = SetStdHandle(STD_INPUT_HANDLE, handle);
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
        let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
    }
    // 标准句柄要用到进程结束,句柄不能随局部变量关闭。
    std::mem::forget(nul);
}

/// 标准输出已经被调用方重定向(E2E 把 stdout 收进自己的日志)时不再接管。
fn output_redirected() -> bool {
    use windows::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};
    // let-else 的判定式不能以块结尾,括号是语法需要的。
    let Ok(handle) = (unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }) else {
        return false;
    };
    !handle.is_invalid() && !handle.0.is_null()
}

/// 把标准输出与错误接到日志文件;超过 1 MB 先滚动一份。
///
/// 服务以「无句柄」方式被拉起时,`println!` 的启动与降级信息原本全进 NUL。
/// 接到文件以后,启动、降级与 panic 才有据可查,设置里也能把日志导出去。
/// 调用方显式接管标准输出时(自动化测试)保持原样;失败时保留
/// [`attach_null_stdio`] 设好的 NUL 句柄。
fn attach_log_stdio() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};

    const LIMIT: u64 = 1024 * 1024;
    let Some(path) = config::log_path() else {
        return false;
    };
    let Some(dir) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > LIMIT) {
        let old = path.with_file_name("server.log.1");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, &old);
    }
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return false;
    };
    let handle = HANDLE(file.as_raw_handle());
    unsafe {
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
        let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
    }
    // 句柄要用到进程结束,不能随局部变量关闭。
    std::mem::forget(file);
    println!(
        "\n--- lueying-server {} 启动 ---",
        env!("CARGO_PKG_VERSION")
    );
    true
}

/// 服务只把标准输出当日志:先把空句柄接到 NUL,再尽量改接到文件。
fn attach_stdio() {
    if output_redirected() {
        return;
    }
    attach_null_stdio();
    attach_log_stdio();
}

/// 选择面板自检入口:`lueying-server.exe --panel-selftest <报告>`。
/// 独立进程跑,不碰单实例锁、管道与 TSF;结论写文件供 win-e2e 断言。
pub(super) fn panel_selftest() {
    let report = std::env::args()
        .nth(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/panel-selftest.txt"));
    let result = crate::ui::picker::selftest(&report);
    std::process::exit(if result.is_ok() { 0 } else { 1 });
}

pub(super) fn real_main() {
    // 安装器/TSF 用「不继承句柄」的方式拉起服务,标准句柄为空;而 println!
    // 在写失败时会 panic。先统一接到 NUL,再尽量接到日志文件。
    attach_stdio();
    // 候选窗坐标来自 TSF 的物理像素光标矩形;进程必须 Per-Monitor V2,
    // 否则 SetWindowPos 会被系统按 96 DPI 虚拟化,副屏与高缩放下会偏移。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    // 同一登录会话只允许一个 Server:否则两个进程会各建管道实例,
    // 用户的词库学习和候选窗状态会分裂到不同进程。
    let Some(_instance) = single_instance() else {
        println!("已有 lueying-server 在运行,本进程退出");
        return;
    };
    let v1 = lueying_server::v1_switch::Releases::configured().unwrap_or_else(|error| {
        println!("LUEYING_V1_RELEASE 准入失败，服务拒绝启动: {error}");
        std::process::exit(1);
    });
    println!(
        "V1 完整性与结构校验通过，模型 {}，个人库 {:?}",
        v1.model(),
        v1.profile_status()
    );
    let memory = crate::residency::Budget::start();
    let config_path = config::path();
    let watch_path = config_path.clone();
    let app_config = config_path
        .as_ref()
        .map_or_else(AppConfig::default, |path| config::load(path));
    if let Some(path) = &config_path {
        println!("配置 ← {}", path.display());
    }
    let (uia_tx, uia_rx) = mpsc::sync_channel::<crate::uia::Work>(4);
    let (anchor_tx, anchor_rx) = mpsc::channel();
    let panel_service = Arc::new(lueying_server::services::PanelProvider::new());
    let ext = Arc::new(spawn_ext_host(
        Arc::clone(&panel_service),
        Arc::new(crate::context::ContextProvider::new(uia_tx)),
    ));
    ext.set_config(
        lueying_server::shuangpin::runtime_extensions(&app_config),
        app_config.bindings.clone(),
        app_config.ocr_backend == config::OcrBackend::Ppocr,
        private_recipients(&app_config.extensions),
    );
    let state = Arc::new(State {
        v1: Some(v1),
        sessions: Mutex::new(HashMap::new()),
        owners: Mutex::new(OwnerTable::default()),
        version: AtomicU64::new(0),
        hud_serial: AtomicU64::new(0),
        mode_hud: Mutex::new(None),
        candidate_above: AtomicBool::new(false),
        candidate_rect: Mutex::new(None),
        candidate_drawn: rune::Live::new([0.0; 4]),
        active: ActiveSession::new(),
        incarnations: Incarnations::new(),
        anchor_tx: Some(anchor_tx),
        fallback_active: Mutex::new(HashMap::new()),
        config: RwLock::new(app_config),
        ext: Arc::clone(&ext),
        panel_service,
        config_path,
        chinese: AtomicBool::new(true),
        fullwidth: AtomicBool::new(false),
        memory,
    });
    {
        // 外观补丁到达:叫醒候选窗重绘。状态对象只弱引用,不随宿主连接成环。
        let weak = Arc::downgrade(&state);
        state.ext.on_patch(move || {
            if let Some(_state) = weak.upgrade() {
                crate::ui::kick_candidate();
            }
        });
    }
    crate::uia::spawn(uia_rx);
    crate::uia::spawn_anchor(anchor_rx);
    // R15S:独立 v6 监听。管道名与版本显式匹配;v5/v4/v3 旧监听器只拿
    // 基础输入,个人与管理通道在旧协议上明确报不支持。
    let v6_pipe = lueying_protocol::pipe_name_v6();
    println!("lueying-server v6 监听 {v6_pipe}");
    {
        let state = Arc::clone(&state);
        std::thread::spawn(move || crate::pipe::listen_v6(&v6_pipe, state));
    }
    let pipe = pipe_name();
    println!("lueying-server 监听 {pipe}");
    {
        // 管道服务在后台线程;主线程跑 Rune App(候选窗、徽标、工具栏
        // 与宿主选择面板全在这一个事件循环里)。
        let state = Arc::clone(&state);
        std::thread::spawn(move || crate::pipe::listen(&pipe, state));
    }
    // 过渡期 v4 兼容监听器:旧 DLL 按 v4 编解码,Server 边界转换成 v5 请求,
    // 回复再按 v4 结构写回。连接之间不共享未隔离的版本状态。
    let v4_pipe = lueying_protocol::pipe_name_v4();
    println!("lueying-server v4 兼容监听 {v4_pipe}");
    {
        let state = Arc::clone(&state);
        std::thread::spawn(move || crate::pipe::listen_v4(&v4_pipe, state));
    }
    // 过渡期 v3 兼容监听器:旧 DLL 按 v3 编解码,Server 边界转换成 v5 请求,
    // 回复再按 v3 结构写回。两个连接不共享未隔离的版本状态。
    let legacy_pipe = lueying_protocol::pipe_name_v3();
    println!("lueying-server 兼容监听 {legacy_pipe}");
    {
        let state = Arc::clone(&state);
        std::thread::spawn(move || crate::pipe::listen_v3(&legacy_pipe, state));
    }
    // 配置文件热重载:设置窗的保存走请求路径,手改 config.toml 也要
    // 生效(临时调参键靠它)。mtime 轮询足够:保存是低频事件。
    if let Some(path) = watch_path {
        let state = Arc::clone(&state);
        std::thread::spawn(move || {
            let mut last = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(800));
                let current = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                if current.is_some() && current != last {
                    last = current;
                    let cfg = config::load(&path);
                    // 解析失败(未知键、语法错)时整份文件都是默认值:
                    // 保留现配置别把用户设置冲掉,错误打进 server.log。
                    let broken = cfg.config_issues.iter().any(|issue| {
                        issue.layer == "config.toml" && issue.message.contains("TOML 解析失败")
                    });
                    if broken {
                        for issue in &cfg.config_issues {
                            println!("配置问题({}): {}", issue.layer, issue.message);
                        }
                        println!("config.toml 解析失败,保留当前配置");
                    } else {
                        apply_config(&state, cfg);
                    }
                }
            }
        });
    }
    // 无桌面会话(CI/服务)没有窗口站;界面不建,进程只留管道服务。
    if std::env::var_os("LUEYING_SERVER_NO_UI").is_some() {
        loop {
            std::thread::park();
        }
    }
    // 回落广播的消息桥在子线程;候选窗合成器在主线程。
    let ui_state = Arc::clone(&state);
    let ui = std::thread::Builder::new()
        .name("lueying-ui".into())
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::ui::run(ui_state);
            }))
            .is_err()
            {
                println!("界面线程崩溃,继续无界面服务");
            }
        });
    if let Err(error) = ui {
        println!("界面线程启动失败,继续无界面服务: {error}");
    }
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::ui::run_candidate(state);
    }))
    .is_err()
    {
        println!("候选窗崩溃,输入法照常工作");
    }
    loop {
        std::thread::park();
    }
}

pub(crate) fn apply_config(state: &State, cfg: AppConfig) {
    state.ext.set_config(
        lueying_server::shuangpin::runtime_extensions(&cfg),
        cfg.bindings.clone(),
        cfg.ocr_backend == config::OcrBackend::Ppocr,
        private_recipients(&cfg.extensions),
    );

    *state.config.write().unwrap_or_else(|p| p.into_inner()) = cfg;
    crate::ui::kick_toolbar();
    for (_, handle) in state.all_sessions() {
        let mut s = handle.lock();
        s.fence_v1();
        handle.publish(&s);
    }
    touch_view(state);
}
