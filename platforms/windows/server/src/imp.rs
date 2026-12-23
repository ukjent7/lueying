//! Windows 宿主进程:启动、共享状态、会话辅助函数。
//!
//! 请求分发在 `request` 子模块;两边共享 `State`/`Session` 与私有辅助函数,
//! 拆分只改变文件边界,不改变可见性和调用路径。

#[path = "server_request.rs"]
pub(crate) mod request;

#[path = "server_ext.rs"]
mod ext;

#[path = "server_assets.rs"]
pub(super) mod assets;

/// TSF 不覆盖的宿主的回落输入通道(低层钩子)。
#[path = "fallback.rs"]
pub(crate) mod fallback;

mod ops;
pub(crate) use ops::*;

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, mpsc};
use std::time::{Duration, Instant};

use crate::context::ContextProvider;
use crate::pipe::policy::{OwnerError, OwnerRecord, OwnerTable};
use assets::{build_rank_fusion, dict_path, load_dict, load_unified_model, single_instance};
use lueying_core::features::{CustomPhrases, Prediction, ScriptModule};
use lueying_core::input_frame::{
    CancelToken, FrozenInput, MaterializedPage, RetiredPage, SealContextToken,
};
use lueying_core::module::Modules;
use lueying_core::scheme::Scheme;
use lueying_core::{CivilTime, Engine, Event, Key, Mode, SharedUser, UserDict};
use lueying_dict::Dictionary;
use lueying_dict::gram::{ConditionalLoadStatus, Gram};
use lueying_ext::host::{Done, Provider};
use lueying_memory::access::{LearningMode, MemoryAccess, MemoryPolicyInput, PrivacyState};
use lueying_memory::event::{DiscardReason, MemoryRevision, MemoryScope};
use lueying_protocol::{
    CapabilitySet, ConnectionTicket, KeyMsg, Reply, Request, SessionView, TicketRejection,
    pipe_name,
};
use lueying_ranking::admission::{PendingGuard, TransactionKey, TransactionRegistry};
use lueying_rerank::LatencyMetrics;
use lueying_server::active_session::ActiveSession;
use lueying_server::asset_manifest::{
    ManifestStatus, MemoryAvailability, PersonalMemoryStore, memory_availability,
};
use lueying_server::commit_coordinator::CommitCoordinator;
use lueying_server::config::{self, AppConfig};
use lueying_server::ext_link::{ExtLink, Handler, Replier, Request as ExtRequest};
use lueying_server::memory_service::ShutdownReceipt;
use lueying_server::memory_service::{
    MEMORY_WORK_CAPACITY, MemoryRuntimeState, MemoryService, SharedMemoryService,
    confirmed_learning_from_intent,
};
use lueying_server::memory_store::MemoryStore;
use lueying_server::ranking_metrics::RankingMetrics;
use lueying_server::services::{OutputProvider, PanelProvider};
use lueying_server::session_instance::Incarnations;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::HSTRING;

/// 当前系统本地时间。日期/时间候选按宿主时区生成,不靠引擎猜 UTC。
fn local_time() -> CivilTime {
    let st = unsafe { GetLocalTime() };
    CivilTime {
        year: i32::from(st.wYear),
        month: u32::from(st.wMonth),
        day: u32::from(st.wDay),
        hour: u32::from(st.wHour),
        minute: u32::from(st.wMinute),
        second: u32::from(st.wSecond),
        // SYSTEMTIME.wDayOfWeek: 0 = 星期日 … 6 = 星期六。
        weekday: (u32::from(st.wDayOfWeek) + 6) % 7 + 1,
    }
}

pub(super) struct Session {
    pub(super) v1: Option<Box<lueying_server::v1_switch::Service>>,
    /// 管道会话号;提交归属链据此区分会话。
    pub(super) session: u64,
    pub(super) engine: Engine,
    pub(super) view: SessionView,
    /// 本会话实例的世代号;同线程号重连后换新号,旧实例的后台决策据此作废。
    pub(super) incarnation: u64,
    /// 客户端连接的协议版本(5 主连接,4/3 兼容监听器);T05/T06 据此判断
    /// 该客户端是否支持写回证明与逐片段确认。
    pub(super) wire_version: u32,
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
    /// 候选窗展开网格;编辑组合的键把它收回去。
    pub(super) expanded: bool,
    /// 滚动后原位置落在跨格候选或行末空白中时,记住原来的屏内位置。
    pub(super) grid_clipped_slot: Option<lueying_render::panel::GridAnchor>,
    /// 当前输入范围是密码/隐私字段;运行期扩展整个跳过。
    pub(super) private: bool,
    /// 应用级学习配置;只能收紧用户总配置,不能被后续上下文回报放宽。
    pub(super) app_learning: LearningMode,
    /// 当前焦点是否在本输入框;与输入范围隐私一起参与权限求交。
    pub(super) focused: bool,
    /// 本会话最近一次统一求值后的有效权限。
    pub(super) access: MemoryAccess,
    pub(super) neural_memory: Option<crate::sync_rerank::SessionMemory>,
    /// 最近一次 Context 的焦点代次;异步 UIA 结果据此丢弃过期文本。
    pub(super) context_epoch: u64,
    /// 每次 Context 自增;同一代次里连开两次组合也能区分旧查询。
    pub(super) context_seq: u64,
    /// 上下文锚点版本;光标/选区/局部提交变化时递增,晚到结果据此丢弃。
    pub(super) anchor_revision: u64,
    /// 出站提交批次与宿主写回证明的事务协调器。
    pub(super) coordinator: CommitCoordinator,
    /// 进程级长期记忆接入层;热路径只读已发布快照与有界通道。
    pub(super) shared_memory: SharedMemoryService,
    /// 本会话读取长期记忆的作用域。首版只写全局基础词汇;分域必须由宿主
    /// 显式授权后另行分配身份。
    pub(super) memory_scope: MemoryScope,
    /// 最近一次安装进引擎的已发布签名;不变时绝不重复替换快照。
    pub(super) memory_revision: MemoryRevision,
    pub(super) memory_expose: bool,
    /// 当前候选页所属的共享可见代;`None` 表示这一页已被撤销/作废。
    ///
    /// 页身份只在两处推进:本请求真的重算了候选(`page_ready_gen`),或
    /// 两段式 `finish` 在短守卫内换上了同代的新页。撤销写侧不碰这里。
    pub(super) page_gen: Option<u64>,
    /// 最近一次从共享读屏障采到的可见代(引擎快照所属代)。
    pub(super) memory_visible_gen: u64,
    /// 下一次两段式封页使用的事务序号。
    ///
    /// 只由 `PreparedRequest::finish` 消费一份令牌时前进一格:同一帧的两份
    /// `prepare` 因此拿到同一个键(第二份是幂等登记),而先后两次请求永远
    /// 不会在同一个序号上撞成重复事务。
    pub(super) seal_seq: u64,
    /// 本请求起点时的引擎输入代;`page_ready_gen` 用它区分「本请求重算出的
    /// 新页」与「原样沿用的旧页」。
    pub(super) request_before_rev: u64,
    /// 旧页被拒绝的次数(只做匿名计数,不含正文)。
    pub(super) stale_pages: u64,
    /// 旧页上到达的 ACK 被拒绝的次数。
    pub(super) stale_acks: u64,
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

/// 用引擎当前代次、应用配置、焦点状态与连接授权构造一次统一的权限输入。
///
/// 这里**不再**把 `scope_authorized` / `host_read_enabled` / `capture_enabled`
/// 写死成 `true`:它们全部从 [`SessionGrant`] 的真实能力位求交。
pub(super) fn session_memory_policy(
    engine: &Engine,
    app_learning: LearningMode,
    focused: bool,
    privacy: PrivacyState,
    grant: SessionGrant,
) -> MemoryPolicyInput {
    let access = engine.memory_access();
    let personal_read = grant.can_read_personal();
    let personal_write = grant.can_write_personal();
    MemoryPolicyInput {
        // 没有个人写入位时连学习强度也压到 Disabled,避免别处只看这项。
        user_learning: if personal_write {
            LearningMode::Persistent
        } else {
            LearningMode::Disabled
        },
        app_learning: Some(app_learning),
        privacy,
        last_privacy: access.privacy,
        focused,
        scope_authorized: grant.personal_scope_authorized(),
        host_read_enabled: personal_read,
        capture_enabled: personal_write,
        expose_enabled: personal_read,
        neural_memory_enabled: personal_write,
        evaluation_enabled: personal_write,
        privacy_generation: access.privacy_generation,
    }
}

impl Session {
    fn composing(&self) -> bool {
        if self.v1.is_some() {
            !self.view.raw.is_empty()
        } else {
            self.engine.composition().is_some()
        }
    }
    fn fence_v1(&mut self) {
        if let Some(service) = &mut self.v1 {
            service.fence();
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
            action_version: self.engine.publication_revision(),
            privacy_gen: self.access.privacy_generation,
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

    /// 连接建立后登记线上版本;协调器据此判断客户端是否支持写回证明。
    pub(super) fn set_wire_version(&mut self, wire_version: u32) {
        self.wire_version = wire_version;
        self.grant.wire_version = wire_version;
        self.coordinator.set_wire_version(wire_version);
    }

    /// 不推进序号的票据复核。
    ///
    /// `authorize_request` 已经把票据推进到本条请求;两段式 `prepare` 在
    /// 会话锁内再核一次「票据仍与实时事实一致」,但绝不第二次推进序号——
    /// 否则客户端下一条严格后继会跳号。
    pub(super) fn verify_ticket(&self, required: CapabilitySet) -> Result<(), SessionDenial> {
        let live = self.live_ticket();
        if !self.ticket.is_issued() || !live.is_issued() {
            return Err(SessionDenial::Ticket(TicketRejection::Unissued));
        }
        if self.ticket.session_id != live.session_id
            || self.ticket.instance_gen != live.instance_gen
        {
            return Err(SessionDenial::Ticket(TicketRejection::InstanceMismatch));
        }
        if live.action_version < self.ticket.action_version {
            return Err(SessionDenial::Ticket(TicketRejection::ActionVersionStale));
        }
        if live.privacy_gen < self.ticket.privacy_gen {
            return Err(SessionDenial::Ticket(
                TicketRejection::PrivacyGenerationStale,
            ));
        }
        if !self.ticket.capability_mask.contains(live.capability_mask) {
            return Err(SessionDenial::Ticket(TicketRejection::CapabilityEscalation));
        }
        if !live.capability_mask.contains(required) {
            return Err(SessionDenial::Ticket(TicketRejection::CapabilityMissing));
        }
        Ok(())
    }

    /// 记录本请求起点的引擎代次;只有本请求真的重算出的页才能换到新代。
    pub(super) fn begin_page_scope(&mut self) {
        self.request_before_rev = self.engine.revision();
    }

    /// 应答发出前把待确认提交与上屏片段绑定。
    pub(super) fn bind_reply(&mut self, reply: &mut Reply) {
        let now = lueying_server::commit_coordinator::now_secs();
        self.coordinator
            .bind_reply(&mut self.engine, self.context_epoch, reply, now);
        // 绑定时可能刚清理掉过期批次;神经缓存要跟上词库的撤回。
        self.flush_neural_revocations();
    }

    /// 宿主写回证明落地。
    pub(super) fn apply_commit_ack(
        &mut self,
        batch: &lueying_protocol::CommitAckBatch,
    ) -> lueying_server::commit_coordinator::AckTotals {
        let now = lueying_server::commit_coordinator::now_secs();
        let totals = self
            .coordinator
            .acknowledge(&mut self.engine, batch, self.context_epoch, now);
        // 只有 ACK 首次确认并真正执行了学习增量的提交才进入长期记忆。
        // 应用禁学、隐私受限或会话不持久化时一律不入队。证据级别随事件
        // 一起交给服务层:默认自动首选不得自强化。
        if self.access.can_learn() && self.access.can_persist {
            for confirmed in self.coordinator.take_confirmed_learning() {
                if let Some((event, grade)) = confirmed_learning_from_intent(
                    &confirmed.intent,
                    self.session,
                    self.memory_scope,
                    now,
                    false,
                ) {
                    self.shared_memory.enqueue_confirmed(event, grade);
                }
            }
        } else {
            // 即使不入队也必须丢弃摘要,避免在受限状态下积累待确认正文。
            let _ = self.coordinator.take_confirmed_learning();
        }
        self.flush_neural_revocations();
        totals
    }

    /// 轻量同步:已发布修订号、暴露状态或可见代变化时才替换引擎快照。
    /// 没有个人读取能力的连接(受限宿主、旧协议)永远不装配个人快照。
    ///
    /// 可见代单独变化(修订号碰巧不变)也必须重装快照并作废当前页:
    /// 撤销已经发生,旧页上的个人投影不得因为「修订号没变」继续可读。
    pub(super) fn sync_memory(&mut self) {
        let stamp = self.shared_memory.read_stamp();
        let generation_changed = stamp.visible_gen != self.memory_visible_gen;
        if self.v1.is_some() {
            if generation_changed {
                // Permission changes invalidate views while preserving stored facts.
                self.fence_v1();
            }
            self.memory_visible_gen = stamp.visible_gen;
            self.page_gen = Some(stamp.visible_gen);
            return;
        }
        if generation_changed {
            self.page_gen = None;
        }
        self.memory_visible_gen = stamp.visible_gen;
        if !self.grant.can_read_personal() {
            return;
        }
        if generation_changed
            || stamp.revision != self.memory_revision
            || stamp.expose != self.memory_expose
        {
            self.shared_memory
                .apply_snapshot_to_engine(&mut self.engine, self.memory_scope);
            self.memory_revision = stamp.revision;
            self.memory_expose = stamp.expose;
        }
    }

    /// 焦点/隐私/会话结束时清理过期批次;返回丢弃的片段数。
    pub(super) fn clear_pending_batches(&mut self, reason: DiscardReason) -> usize {
        self.fence_v1();
        let discarded = self.coordinator.clear(&mut self.engine, reason);
        self.flush_neural_revocations();
        discarded
    }

    /// 把会话/实例/焦点代次写进引擎的提交归属链。焦点代次变化会先断链。
    pub(super) fn sync_commit_scope(&mut self) {
        self.engine
            .set_commit_scope(self.session, self.incarnation, self.context_epoch);
    }

    /// 词库侧已撤回的提交必须同步撤回神经缓存与长期记忆。
    ///
    /// 即使本会话没有神经缓存,撤回也必须送进长期记忆服务;通道拥塞时由
    /// 接入层 fail-safe 关闭暴露,绝不静默放行。
    pub(super) fn flush_neural_revocations(&mut self) {
        let mut revoked = self.coordinator.take_revocations();
        revoked.extend(self.engine.take_revoked_commits());
        if revoked.is_empty() {
            return;
        }
        for commit_id in &revoked {
            if let Some(memory) = &mut self.neural_memory {
                memory.withdraw_commit(*commit_id);
            }
        }
        // 成批提交:一次入队、一次可见性推进与一次落盘标记。
        self.shared_memory.enqueue_revoke_many(&revoked);
    }

    /// 本地明文记录是否被本会话的实时事实允许。
    ///
    /// 除配置总开关外的三道独立闸门:个人写入能力、焦点在输入框、
    /// 隐私状态明确为 Normal。任何一项不成立都立即停收,不能借
    /// 「设置已打开」继续记录。
    pub(super) fn typing_authorized(&self) -> bool {
        self.grant.can_write_personal()
            && self.focused
            && self.access.privacy == PrivacyState::Normal
            && self.access.can_capture
    }

    /// 按给定隐私状态重算并落地本会话权限。
    pub(super) fn apply_privacy(&mut self, privacy: PrivacyState) -> MemoryAccess {
        let input = session_memory_policy(
            &self.engine,
            self.app_learning,
            self.focused,
            privacy,
            self.grant,
        );
        let access = self.engine.apply_memory_policy(&input);
        self.access = access;
        // 不能读宿主正文与隐私/私密同等处理:不读、不学、不留待确认批次。
        self.private = access.privacy.is_restricted() || !access.can_read_host;
        access
    }
}

/// 会话向只读读者发布的状态:候选窗、徽标与扩展宿主只看这里。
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
            readings: s.v1.as_ref().and_then(|service| service.reading_navigation()),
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
            && self.readings == s.v1.as_ref().and_then(|service| service.reading_navigation())
            && self.view == s.view
    }
}

/// 一个会话:独占锁只护住引擎状态,发布视图走 RwLock,检索与读帧都不排队。
pub(super) struct SessionHandle {
    state: Mutex<Session>,
    published: RwLock<PublishedSlot>,
}

/// 已发布视图与它的页身份。
///
/// 页身份(可见代 + 发布序号)与视图放在**同一把写锁**下,任何读者看到的
/// 都是一致的「这一页属于哪一代」;发布序号只增,两段式 `finish` 以它为
/// CAS 凭据,晚到的旧页不可能覆盖新页。
struct PublishedSlot {
    published: Arc<Published>,
    page: PageMeta,
}

/// 一页的匿名身份。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct PageMeta {
    /// 本页所属的共享可见代;`None` 为已作废。
    pub(super) visible_gen: Option<u64>,
    /// 发布序号;每次真正换页/换视图自增一次。
    pub(super) serial: u64,
}

impl SessionHandle {
    fn new(session: Session) -> Arc<Self> {
        let published = Arc::new(Published::of(&session));
        let page = PageMeta {
            visible_gen: session.page_gen,
            serial: 0,
        };
        Arc::new(Self {
            state: Mutex::new(session),
            published: RwLock::new(PublishedSlot { published, page }),
        })
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Session> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn close_memory(&self) {
        self.lock().neural_memory = None;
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
        let _started = crate::sync_rerank::request_start();
        let mut s = self.lock();
        if expected.is_some_and(|instance| s.incarnation != instance) {
            return None;
        }
        // 只读比较修订号/暴露状态/可见代;变化时才安装新的不可变快照。
        s.sync_memory();
        // 本请求重算出的页属于本次入口采到的快照代;沿用的旧页保持旧代。
        s.begin_page_scope();
        let was_private = s.private;
        let out = f(&mut s);
        if s.private
            && !was_private
            && s.neural_memory.is_none()
            && let Some(tx) = &state.sync_tx
        {
            tx.clear_history();
        }
        if let Some(generation) = page_ready_gen(state, &s) {
            s.page_gen = Some(generation);
        }
        if self.publish(&s) {
            touch_view(state);
        }
        Some(out)
    }

    /// 把会话当前状态发给只读读者;内容没变就返回 false,调用方不必重绘。
    pub(super) fn publish(&self, s: &Session) -> bool {
        let mut current = self.published.write().unwrap_or_else(|p| p.into_inner());
        // 先比对再克隆:按键路径的每帧发布不必复制一整页候选。
        if current.published.matches(s) && current.page.visible_gen == s.page_gen {
            return false;
        }
        let serial = current.page.serial.wrapping_add(1);
        current.page = PageMeta {
            visible_gen: s.page_gen,
            serial,
        };
        current.published = Arc::new(Published::of(s));
        true
    }

    /// 原始发布视图(不做活代核验);取页入口一律走 [`State::live_published`]。
    #[allow(dead_code)]
    pub(super) fn published(&self) -> Arc<Published> {
        Arc::clone(
            &self
                .published
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .published,
        )
    }

    /// 当前页身份快照。
    pub(super) fn page_meta(&self) -> PageMeta {
        self.published
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .page
    }

    /// 只在页仍属于活可见代时给出发布视图;旧页一律拒绝。
    pub(super) fn published_page(&self, live: u64) -> Option<Arc<Published>> {
        let current = self.published.read().unwrap_or_else(|p| p.into_inner());
        if current.page.visible_gen == Some(live) {
            Some(Arc::clone(&current.published))
        } else {
            None
        }
    }
}

/// 本请求当前页的可见代(读屏障)。
///
/// 撤销写侧只推进共享可见代,不取会话锁;这里逐值比较:
/// * `memory_visible_gen` 必须等于最新可见代,否则本次请求入口装的快照已过期;
/// * 只有在本次请求里真的重算过候选(`revision` 变化且发布帧属于同一代),
///   才允许把页身份推进到最新代;
/// * 否则只接受原本就在这一代上的页。
///
/// 任何一项不成立都返回 `None`:旧页立即拒绝,由调用方给中性应答或重新取页。
pub(super) fn page_ready_gen(state: &State, s: &Session) -> Option<u64> {
    let live = state.shared_memory.read_stamp().visible_gen;
    if s.memory_visible_gen != live {
        return None;
    }
    if s.engine.revision() != s.request_before_rev
        && s.engine.rank_frame_engine_revision() == Some(s.engine.revision())
    {
        return Some(live);
    }
    s.page_gen.filter(|&generation| generation == live)
}

/// 旧页/旧应答统一拒绝:作废页身份、清掉缓存应答并计数。
///
/// 返回 `true` 表示这一页已经不能再用;调用方不得再从 `view`/`ui_reply`
/// 发布任何候选,只能给中性应答或重新取当前安全页。
pub(super) fn reject_stale_page(state: &State, s: &mut Session) -> bool {
    if let Some(generation) = page_ready_gen(state, s) {
        // 本请求刚重算出的页可以归到当前代。
        s.page_gen = Some(generation);
        return false;
    }
    s.stale_pages = s.stale_pages.saturating_add(1);
    s.page_gen = None;
    s.ui_reply = None;
    true
}

/// 旧页上的中性应答:保留内联文本与模式,不携带任何候选。
pub(super) fn stale_page_reply(state: &State, s: &Session) -> Reply {
    Reply {
        preedit: s.view.preedit.clone(),
        chinese: s.engine.mode() == Mode::Chinese,
        fullwidth: state.fullwidth.load(Ordering::Relaxed),
        ..Reply::default()
    }
}

/// 只取仍在活代上的缓存应答;旧页的待写回内容一律丢弃。
pub(super) fn take_live_ui_reply(state: &State, s: &mut Session) -> Option<Reply> {
    if reject_stale_page(state, s) {
        return None;
    }
    s.ui_reply.take()
}

/// 旧页失效只叫醒一次 UI;同一可见代不重复递增版本,避免重绘循环。
pub(super) fn invalidate_view_once(state: &State, live: u64) {
    let mut previous = state.invalidated_gen.load(Ordering::Relaxed);
    while previous < live {
        match state.invalidated_gen.compare_exchange_weak(
            previous,
            live,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                state.version.fetch_add(1, Ordering::Release);
                crate::ui::kick_candidate();
                return;
            }
            Err(current) => previous = current,
        }
    }
}

thread_local! {
    /// 本线程当前请求的绝对截止线;入口只发一次,后续只减不重发。
    static REQUEST_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// 请求入口的截止线作用域;嵌套入口只保留最外层。
pub(super) struct RequestDeadlineScope(Option<Instant>);

pub(super) fn request_deadline_scope() -> RequestDeadlineScope {
    let previous = REQUEST_DEADLINE.with(Cell::get);
    if previous.is_none() {
        REQUEST_DEADLINE.with(|cell| cell.set(Some(Instant::now() + request_window())));
    }
    RequestDeadlineScope(previous)
}

impl Drop for RequestDeadlineScope {
    fn drop(&mut self) {
        REQUEST_DEADLINE.with(|cell| cell.set(self.0));
    }
}

fn request_window() -> Duration {
    static WINDOW: OnceLock<Duration> = OnceLock::new();
    *WINDOW.get_or_init(|| {
        let raw = std::env::var("LUEYING_SYNC_RERANK_DEADLINE_MS").ok();
        Duration::from_millis(
            lueying_ranking::admission::resolve_sync_deadline_ms(raw.as_deref()).millis,
        )
    })
}

fn request_deadline() -> Instant {
    REQUEST_DEADLINE
        .with(Cell::get)
        .unwrap_or_else(|| Instant::now() + request_window())
}

/// 两段式第一段被拒的原因;只进日志/测试,不含正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PrepareRejection {
    InstanceMismatch,
    Denied(SessionDenial),
    StalePage,
    SlotNotPending,
}

impl PrepareRejection {
    /// 稳定的匿名原因码;只进日志与报告,不含任何正文。
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::InstanceMismatch => "instance_mismatch",
            Self::Denied(_) => "denied",
            Self::StalePage => "stale_page",
            Self::SlotNotPending => "slot_not_pending",
        }
    }
}

/// 两段式第二段被拒的原因;旧页一个字节都不落地。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum FinishRejection {
    #[default]
    None,
    Session,
    VisibleGen,
    SlotNotPending,
    InputGeneration,
}

impl FinishRejection {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Session => "session",
            Self::VisibleGen => "visible_gen",
            Self::SlotNotPending => "slot_not_pending",
            Self::InputGeneration => "input_generation",
        }
    }
}

/// 一条已经验票、同步可见代并冻结基础页的请求。
///
/// 它拥有自己的帧、页面与令牌:`FrozenInput` 不借用活引擎,D 批 R19S 可以
/// 在会话锁外继续构增强页。`PreparedRequest` 不可 `Clone`,只能被 `finish`
/// 消费一次,因此同一个令牌不存在第二终态。
#[allow(dead_code)]
pub(super) struct PreparedRequest {
    handle: Arc<SessionHandle>,
    session: u64,
    instance: u64,
    visible_gen: u64,
    revision: u64,
    published_serial: u64,
    token: SealContextToken,
    deadline: Instant,
    cancel: CancelToken,
    frozen: Option<FrozenInput>,
    base: Option<MaterializedPage>,
    published: Arc<Published>,
    reply: Reply,
    guard: Option<PendingGuard>,
}

/// 两段式第二段的结果。
///
/// `retired` 在 `finish` 返回时已经离开会话锁;调用方析构本结构时才做旧页
/// 的深释放,临界区里只有固定数交换。
#[allow(dead_code)]
pub(super) struct FinishedRequest {
    pub(super) installed: bool,
    pub(super) rejection: FinishRejection,
    pub(super) reply: Reply,
    retired: Option<RetiredPage>,
}

impl FinishedRequest {
    fn rejected(reply: Reply, rejection: FinishRejection) -> Self {
        Self {
            installed: false,
            rejection,
            reply,
            retired: None,
        }
    }

    /// 换下来的旧页条数;为 0 表示这一页没有落地。
    pub(super) fn retired_len(&self) -> usize {
        self.retired.as_ref().map_or(0, RetiredPage::len)
    }

    /// 把旧页交回调用方,由它在锁外析构。
    pub(super) fn take_retired(&mut self) -> Option<RetiredPage> {
        self.retired.take()
    }
}

/// 当前帧上的事务键。
///
/// `memory_epoch` 用可见代(而不是修订号)参与键相等:撤销可能只推进可见代
/// 而修订号不变,旧键因此必须失效。
fn page_transaction_key(
    state: &State,
    s: &Session,
    request_seq: u64,
    visible_gen: u64,
) -> TransactionKey {
    TransactionKey {
        session: s.session,
        incarnation: s.incarnation,
        request_seq,
        engine_instance: s.incarnation,
        engine_revision: s.engine.revision(),
        pool_revision: s.engine.publication_revision(),
        context_seq: s.context_seq,
        context_epoch: s.context_epoch,
        anchor_revision: s.anchor_revision,
        privacy_epoch: s.access.privacy_generation,
        memory_epoch: visible_gen,
        asset_version: asset_identity(state),
        composition_hash: composition_identity(s),
    }
}

/// 词典/语法/方案的进程内身份;换资产后旧事务不得命中。
fn asset_identity(state: &State) -> u64 {
    let dict = Arc::as_ptr(&state.dict) as usize as u64;
    let gram = state
        .gram
        .as_ref()
        .map_or(0, |gram| Arc::as_ptr(gram) as usize as u64);
    let modules = Arc::as_ptr(&state.modules) as usize as u64;
    dict ^ gram.rotate_left(17) ^ modules.rotate_left(34)
}

/// 组合原文与光标的稳定哈希(不含原文)。
fn composition_identity(s: &Session) -> u64 {
    let Some(composition) = s.engine.composition() else {
        return 0;
    };
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    for byte in composition.raw.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ u64::try_from(composition.cursor).unwrap_or(u64::MAX)
}

impl SessionHandle {
    /// 两段式第一段:会话锁内验票、同步 `read_stamp()`、冻结基础页与输入。
    ///
    /// 返回的对象拥有原句柄、不可复用令牌、原始截止线与取消源;锁外可以继续
    /// 构增强页,但最终只能经 [`PreparedRequest::finish`] 落地一次。
    #[allow(dead_code)]
    pub(super) fn prepare(
        self: &Arc<Self>,
        state: &State,
        instance: u64,
        required: CapabilitySet,
    ) -> Result<PreparedRequest, PrepareRejection> {
        let mut s = self.lock();
        if s.incarnation != instance {
            return Err(PrepareRejection::InstanceMismatch);
        }
        s.verify_ticket(required)
            .map_err(PrepareRejection::Denied)?;
        s.sync_memory();
        s.begin_page_scope();
        if page_ready_gen(state, &s).is_none() {
            s.stale_pages = s.stale_pages.saturating_add(1);
            s.page_gen = None;
            s.ui_reply = None;
            return Err(PrepareRejection::StalePage);
        }
        let visible_gen = s.memory_visible_gen;
        let revision = s.engine.revision();
        // 封页事务序号:同一帧的两份 `prepare` 必须命中同一个键(第二份是
        // 幂等登记),所以这里不能每次现取一个新序号;序号只在 `finish` 消费
        // 一份令牌时前进一格。同一会话只增不回退,旧帧永远盖不上新页。
        let seq = s.seal_seq;
        let deadline = request_deadline();
        let generations = s.engine.seal_generations_with_page(
            s.session,
            s.incarnation,
            instance,
            seq,
            visible_gen,
            s.context_seq,
            s.context_epoch,
        );
        let token =
            SealContextToken::new_with_identity(generations, instance, seq, visible_gen, deadline);
        let cancel = CancelToken::new();
        let frozen = s.engine.freeze_current_for_seal(token);
        let base = frozen.as_ref().and_then(|frozen| {
            frozen
                .build_draft(None, &cancel)
                .ok()
                .map(|prepared| prepared.into_selected())
        });
        let key = page_transaction_key(state, &s, seq, visible_gen);
        if !state.transactions.begin(key).accepted() {
            s.stale_pages = s.stale_pages.saturating_add(1);
            return Err(PrepareRejection::SlotNotPending);
        }
        let Some(guard) = state.transactions.pending_guard(key) else {
            return Err(PrepareRejection::SlotNotPending);
        };
        let published_serial = self.page_meta().serial;
        // `install_prepared` 换页会把页号与高亮复位到第一条;预建视图必须
        // 与落位后的引擎一致,不能让读者看到「页号还是旧的」的发布快照。
        let mut view = s.view.clone();
        view.page = 0;
        view.highlight = 0;
        view.grid_scroll = 0;
        let published = Arc::new(Published {
            readings: None,
            view,
            private: s.private,
            host_draws: s.host_draws,
            composing: s.composing(),
        });
        // 锁外预建应答:候选与页身份都来自同一个已物化基础页。
        let mut reply = Reply {
            preedit: s.view.preedit.clone(),
            chinese: s.engine.mode() == Mode::Chinese,
            fullwidth: s.view.fullwidth,
            ..Reply::default()
        };
        if let Some(page) = &base {
            let identity = page.page_identity(0, s.view.page_size, 0);
            reply.candidates = identity
                .actions
                .iter()
                .map(|action| action.text.clone())
                .collect();
            reply.page = identity.page;
            reply.page_size = identity.page_size;
            reply.highlight = identity.highlight;
            reply.publication_revision = s.engine.publication_revision();
        }
        Ok(PreparedRequest {
            handle: Arc::clone(self),
            session: s.session,
            instance,
            visible_gen,
            revision,
            published_serial,
            token,
            deadline,
            cancel,
            frozen,
            base,
            published,
            reply,
            guard: Some(guard),
        })
    }
}

impl PreparedRequest {
    /// 本页令牌;锁外草案必须用同一份。
    pub(super) fn token(&self) -> SealContextToken {
        self.token
    }

    /// 页身份里的共享可见代。
    pub(super) fn visible_gen(&self) -> u64 {
        self.visible_gen
    }

    /// 请求入口的原始截止线,后续不再重发一窗。
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// 协作取消源;隐私收紧/新键到达时由 `SealSlot` 置位。
    pub(super) fn cancel(&self) -> &CancelToken {
        &self.cancel
    }

    /// 冻结输入;D 批 R19S 在锁外继续构增强页。
    pub(super) fn frozen(&self) -> Option<&FrozenInput> {
        self.frozen.as_ref()
    }

    /// 已物化的基础安全页。
    pub(super) fn base(&self) -> Option<&MaterializedPage> {
        self.base.as_ref()
    }

    /// 锁外预建的发布快照(基础页版本);守卫内只做 Arc 指针交换。
    pub(super) fn published(&self) -> Arc<Published> {
        Arc::clone(&self.published)
    }

    /// 锁外预建的应答(基础页版本)。
    pub(super) fn reply(&self) -> Reply {
        self.reply.clone()
    }

    /// 第二段:短守卫内只比较与换指针。
    ///
    /// 锁顺序固定为 **会话 → 共享可见代读屏障 → R24S 事务槽**。旧页/旧代/
    /// 已换主的槽一律拒绝,一个字节都不落地;换下来的 [`RetiredPage`] 随返回值
    /// 离开临界区,由调用方在锁外析构。
    #[allow(dead_code)]
    pub(super) fn finish(
        self,
        state: &State,
        page: Option<MaterializedPage>,
        published: Arc<Published>,
        reply: Reply,
    ) -> FinishedRequest {
        let PreparedRequest {
            handle,
            session: _session,
            instance,
            visible_gen,
            revision,
            published_serial,
            token,
            deadline: _deadline,
            cancel,
            frozen: _frozen,
            base,
            published: _prebuilt,
            reply: _prebuilt_reply,
            guard,
        } = self;
        // 任何拒绝都置位本次请求自己的取消源:锁外草案不会在旧页上继续跑完。
        struct CancelOnReject<'a>(&'a CancelToken, bool);
        impl Drop for CancelOnReject<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.cancel();
                }
            }
        }
        let mut cancel_on_reject = CancelOnReject(&cancel, false);
        let mut s = handle.lock();
        // 令牌一旦进入终检就消费掉一个事务序号:成功、拒绝、放弃都一样。
        // 下一份 `prepare` 因此换新序号,旧令牌也不可能借同一序号重开。
        s.seal_seq = s.seal_seq.wrapping_add(1);
        // 1) 会话维:实例/输入代/发布序号必须仍是 prepare 时那一份。
        if s.incarnation != instance
            || s.engine.revision() != revision
            || handle.page_meta().serial != published_serial
        {
            drop(s);
            return FinishedRequest::rejected(reply, FinishRejection::Session);
        }
        // 2) 共享可见代读屏障:撤销写侧不取会话锁,这里逐值比较。
        let read = state.shared_memory.published_guard();
        let live = read.visible_generation();
        if live != visible_gen || s.memory_visible_gen != visible_gen {
            s.stale_pages = s.stale_pages.saturating_add(1);
            s.page_gen = None;
            s.ui_reply = None;
            drop(read);
            drop(s);
            invalidate_view_once(state, live);
            return FinishedRequest::rejected(reply, FinishRejection::VisibleGen);
        }
        // 3) R24S 事务槽:终态一次,过期守卫不得复活。
        let Some(guard) = guard else {
            drop(read);
            drop(s);
            return FinishedRequest::rejected(reply, FinishRejection::SlotNotPending);
        };
        if !guard.is_pending() {
            drop(read);
            drop(s);
            return FinishedRequest::rejected(reply, FinishRejection::SlotNotPending);
        }
        let page = page.or(base);
        // 页必须用 prepare 的同一份不可复用令牌构造,且属于当前输入代。
        if let Some(page) = &page
            && (page.token() != token || page.input_gen() != s.engine.revision())
        {
            drop(read);
            drop(s);
            return FinishedRequest::rejected(reply, FinishRejection::InputGeneration);
        }
        let enhanced = page.as_ref().is_some_and(MaterializedPage::enhanced);
        // 终态先于换指针:守卫已经失效时不得留下任何第二终态。
        let terminal = if enhanced {
            guard.finish_enhanced()
        } else {
            guard.finish_base()
        };
        if !terminal {
            drop(read);
            drop(s);
            return FinishedRequest::rejected(reply, FinishRejection::SlotNotPending);
        }
        let retired = page.map(|page| s.engine.install_prepared(page));
        // `install_prepared` 把页号/高亮复位到第一条;会话视图同步这三个
        // 标量,下一次 publish 才不会把落位前的位置又贴回去。
        s.view.page = 0;
        s.view.highlight = 0;
        s.view.grid_scroll = 0;
        s.page_gen = Some(visible_gen);
        s.memory_visible_gen = visible_gen;
        {
            let mut slot = handle.published.write().unwrap_or_else(|p| p.into_inner());
            let serial = slot.page.serial.wrapping_add(1);
            slot.page = PageMeta {
                visible_gen: Some(visible_gen),
                serial,
            };
            slot.published = published;
        }
        drop(read);
        drop(s);
        touch_view(state);
        cancel_on_reject.1 = true;
        FinishedRequest {
            installed: true,
            rejection: FinishRejection::None,
            reply,
            retired,
        }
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
    pub(super) dict: Arc<Dictionary>,
    pub(super) gram: Option<Arc<Gram>>,
    pub(super) sessions: Mutex<HashMap<u64, Arc<SessionHandle>>>,
    /// 会话所有权与连接绑定。Hello 原子写入,重连/替换/断线/Goodbye
    /// 都只按 owner+instance 条件更新;更大连接号本身不构成接管理由。
    pub(super) owners: Mutex<OwnerTable>,
    /// 显式用户词库是否允许被覆盖。启动时由 `load_profile` 单次判定;
    /// 旧档案/损坏/读错保持 false,导入成功后才置 true。
    pub(super) manual_overwrite_allowed: AtomicBool,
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
    /// 三档降级后实际生效的主词典来源:`pyd`、`tsv` 或 `builtin`。
    pub(super) dict_source: &'static str,
    /// 候选重算后在此请求纯神经评分,结果由唯一发布链落地。
    pub(super) sync_tx: Option<crate::sync_rerank::LatestSender<crate::sync_rerank::Job>>,
    /// 第二级融合排序:快速模型 + 可选 `rank-fusion-v1.bin` + 校准器。
    /// 没有融合模型时走确定性纯评分融合,排序结果仍然确定可复现。
    pub(super) rank_fusion: Arc<lueying_ranking::RankFusion>,
    /// 按键重排的延迟分布;所有会话共享一份。
    pub(super) rerank_sync_metrics: Arc<LatencyMetrics>,
    /// 同步重排的请求、跳过、超时与应用计数;只保存聚合数字。
    pub(super) ranking_metrics: Arc<RankingMetrics>,
    /// 启动时 `assets-manifest.json` 的校验结果;旧发布包为 missing。
    pub(super) assets_manifest: ManifestStatus,
    /// 个人词库与长期记忆的可用性;只由个人存储决定,公共资产故障不影响它。
    pub(super) memory_availability: MemoryAvailability,
    /// 进程级整理器;后台线程独占,热路径不取这把锁。
    ///
    /// 字段是服务生命周期的锚点;退出等待只走 R17M 的唯一回执,这里不再
    /// 第二次 `flush`。
    #[allow(dead_code)]
    pub(super) memory_service: Arc<Mutex<MemoryService>>,
    /// 非阻塞工作通道与所有会话共享的只读发布快照。
    pub(super) shared_memory: SharedMemoryService,
    /// TSF 读不到左邻文本时交给 UIA 线程补读;队列满时丢新任务。
    pub(super) uia_tx: Option<mpsc::SyncSender<crate::uia::Work>>,
    /// 回落宿主的候选窗锚点查询;独立线程,不排在上下文读取后面。
    pub(super) anchor_tx: Option<mpsc::Sender<crate::uia::AnchorJob>>,
    /// 回落宿主上报的「当前输入法是否掠影」;按键钩子据此让路。
    pub(super) fallback_active: Mutex<HashMap<u32, bool>>,
    /// 所有会话共用一份自动学习结果。
    pub(super) user: SharedUser,
    /// 显式来源词库:只装用户主动导入/既有显式文件的内容。
    /// 导出与导入落盘只读这一份,自动学习到的证据不得被静默写进明文 TSV。
    pub(super) explicit_user: SharedUser,
    /// 本地打字记录的落盘通道;默认关闭,功能关闭时热路径只丢弃并计数。
    pub(super) typing_tx: lueying_server::typing_store::TypingSender,
    /// 宿主组合好的可选功能模块;所有会话共享同一组注册表。
    pub(super) modules: Arc<Modules>,
    /// 自定义短语模块;设置重载时重新读文件。
    pub(super) phrases: Option<Arc<CustomPhrases>>,
    /// 下一词联想模块;设置页直接翻它的开关,不必重建注册表。
    pub(super) prediction: Arc<Prediction>,
    /// 简繁转换模块;设置重载时切换目标字形,不必重建注册表。
    pub(super) script: Arc<ScriptModule>,
    /// 当前输入方案;设置切换后新会话与现有会话都跟着换。
    pub(super) scheme: RwLock<Arc<dyn Scheme>>,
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
    /// R24S 事务槽:两段式 prepare/finish 的唯一终态入口。
    ///
    /// D 批 R19S 把锁外增强接到同一张槽上;本批先提供接口和基础路径。
    pub(super) transactions: TransactionRegistry,
    /// 已经通知过 UI 的失效可见代;同一代只叫醒一次,避免重绘循环。
    pub(super) invalidated_gen: AtomicU64,
    /// 退出时唯一的记忆回执;重复 Shutdown 不第二次等盘。
    pub(super) shutdown_receipt: Mutex<Option<ShutdownReceipt>>,
    memory: Option<Arc<crate::residency::Budget>>,
}

/// 调试快照专用状态:按生产 [`State`] 的形状填默认值,不读配置、不碰
/// 词典/模型/用户数据,也不拉起任何线程或宿主。
#[cfg(debug_assertions)]
pub(crate) fn visual_state() -> Arc<State> {
    let app_config = AppConfig::default();
    let prediction = Arc::new(Prediction::with_enabled(app_config.predict));
    let script = Arc::new(ScriptModule::new(app_config.script()));
    let scheme = lueying_server::shuangpin::scheme(&app_config);
    let memory_service = Arc::new(Mutex::new(MemoryService::new()));
    let shared_memory =
        SharedMemoryService::spawn(Arc::clone(&memory_service), MEMORY_WORK_CAPACITY);
    Arc::new(State {
        v1: None,
        dict: Arc::new(Dictionary::builtin()),
        dict_source: "builtin",
        gram: None,
        sessions: Mutex::new(HashMap::new()),
        owners: Mutex::new(OwnerTable::default()),
        manual_overwrite_allowed: AtomicBool::new(false),
        version: AtomicU64::new(0),
        hud_serial: AtomicU64::new(0),
        mode_hud: Mutex::new(None),
        candidate_above: AtomicBool::new(false),
        candidate_rect: Mutex::new(None),
        candidate_drawn: rune::Live::new([0.0; 4]),
        active: ActiveSession::new(),
        incarnations: Incarnations::new(),
        sync_tx: None,
        rank_fusion: Arc::new(lueying_ranking::RankFusion::baseline()),
        rerank_sync_metrics: Arc::new(LatencyMetrics::default()),
        ranking_metrics: Arc::new(RankingMetrics::default()),
        assets_manifest: ManifestStatus::Missing,
        memory_availability: MemoryAvailability::Available,
        memory_service,
        shared_memory,
        uia_tx: None,
        anchor_tx: None,
        fallback_active: Mutex::new(HashMap::new()),
        user: Arc::new(RwLock::new(UserDict::new())),
        explicit_user: Arc::new(RwLock::new(UserDict::new())),
        typing_tx: lueying_server::typing_store::TypingSender::disabled(),
        modules: crate::modules::registry(None, Arc::clone(&prediction), Arc::clone(&script)),
        phrases: None,
        prediction,
        script,
        scheme: RwLock::new(scheme),
        config: RwLock::new(app_config),
        ext: Arc::new(lueying_server::ext_link::ExtLink::disconnected()),
        panel_service: Arc::new(lueying_server::services::PanelProvider::new()),
        config_path: None,
        chinese: AtomicBool::new(true),
        fullwidth: AtomicBool::new(false),
        transactions: TransactionRegistry::new(),
        invalidated_gen: AtomicU64::new(0),
        shutdown_receipt: Mutex::new(None),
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
    let _started = crate::sync_rerank::request_start();
    // 请求入口只发一次绝对截止线;嵌套入口沿用最外层。
    let _deadline = request_deadline_scope();
    if matches!(
        &req,
        Request::Key { .. }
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
    let _started = crate::sync_rerank::request_start();
    // 与未 pinned 入口同一个作用域:只保留最外层截止线。
    let _deadline = request_deadline_scope();
    if matches!(
        &req,
        Request::Key { .. }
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

    /// 按会话取仍属于活可见代的发布视图。
    ///
    /// 旧页(撤销后仍持有旧可见代的页)在这里被拒绝,并且只叫醒一次 UI。
    /// 这里**不取会话锁**:撤销写侧与候选窗轮询都不得被慢会话挡住。
    pub(super) fn live_published(&self, session: u64) -> Option<Arc<Published>> {
        let live = self.shared_memory.read_stamp().visible_gen;
        let handle = self.session(session)?;
        let published = handle.published_page(live);
        if published.is_none() {
            invalidate_view_once(self, live);
        }
        published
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

/// 启动长期记忆:有 `%LOCALAPPDATA%\lueying` 就从双槽存储恢复,否则退回
/// 纯内存服务。任何存储问题都不阻断输入服务启动。
///
/// Windows 上 `MemoryStore::new` 强制 DPAPI + AES-256-GCM;保护层不可用时
/// 服务进入禁持久化降级态(见 `MemoryService::protection_failed`),这里把
/// 可用性一并返回给 `State`。诊断只写固定文本,不含任何记忆正文。
fn open_memory_service() -> (
    Arc<Mutex<MemoryService>>,
    SharedMemoryService,
    MemoryRuntimeState,
) {
    // 纯内存会话态必须**显式**选择:目录缺失/创建失败默认关闭功能,
    // 绝不静默降级成一个看起来可用的非持久化服务。
    let volatile_requested =
        std::env::var_os("LUEYING_MEMORY_VOLATILE").is_some_and(|value| value == "1");
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|base| base.join("lueying"));
    let service = match base {
        Some(dir) => match std::fs::create_dir_all(&dir) {
            Ok(()) => MemoryService::load(MemoryStore::new(dir.join("memory"))),
            Err(_) if volatile_requested => MemoryService::volatile(),
            Err(_) => MemoryService::disabled(),
        },
        None if volatile_requested => MemoryService::volatile(),
        None => MemoryService::disabled(),
    };
    match service.runtime_state() {
        MemoryRuntimeState::Ready => {
            if service.protection_failed() {
                println!(
                    "个人记忆加密保护不可用: 已按 fail-closed 禁用持久化与读取, 旧数据不会被覆盖"
                );
            } else if service
                .last_load()
                .is_some_and(|load| load.degraded.is_some())
            {
                println!("个人记忆存储降级: 已禁用持久化与读取, 保留原始证据");
            }
        }
        MemoryRuntimeState::Quarantined => {
            println!("个人记忆已隔离: 禁暴露禁写盘, 拒绝从旧代恢复");
        }
        MemoryRuntimeState::Disabled => {}
        MemoryRuntimeState::Volatile => {}
    }
    let runtime = service.runtime_state();
    let service = Arc::new(Mutex::new(service));
    let shared = SharedMemoryService::spawn(Arc::clone(&service), MEMORY_WORK_CAPACITY);
    (service, shared, runtime)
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
    if let Some(g) = &v1 {
        println!(
            "V1 完整性与结构校验通过，模型 {}，个人库 {:?}",
            g.model(),
            g.profile_status()
        );
    }
    let memory = crate::residency::Budget::start();
    let (dict, dict_source) = match dict_path("main.pyd4").and_then(load_dict) {
        Some(dict) => (dict, "pyd4"),
        None => {
            println!("主词典缺失或损坏，使用内置迷你词库");
            (Dictionary::builtin(), "builtin")
        }
    };
    // 语言模型/搭配表是可选数据:缺失或格式不符就退化为纯词频,不影响输入。
    let gram = dict_path("collocation.bin").and_then(|p| match Gram::open(&p) {
        Ok(g) => {
            println!("搭配表/语法模型 ← {}", p.display());
            match g.conditional_status() {
                ConditionalLoadStatus::Loaded => println!(
                    "条件模型 ← {} (revision {:016x}, lyci {})",
                    p.with_file_name("conditional.bin").display(),
                    g.conditional_revision().unwrap_or(0),
                    g.conditional_index_status().as_str(),
                ),
                ConditionalLoadStatus::Missing => {}
                ConditionalLoadStatus::Corrupt => {
                    println!("条件模型 conditional.bin 损坏或不可用,退回 LYCL 标量查询");
                }
            }
            Some(Arc::new(g))
        }
        Err(e) => {
            println!("搭配表/语法模型 {} 不可用: {e}", p.display());
            None
        }
    });
    // 首次整句解码要算词频总和;放在启动时空转一次,别让首键承担。
    let _ = dict.total_weight();
    let config_path = config::path();
    let watch_path = config_path.clone();
    let app_config = config_path
        .as_ref()
        .map_or_else(AppConfig::default, |path| config::load(path));
    if let Some(path) = &config_path {
        println!("配置 ← {}", path.display());
    }
    let rerank_sync_metrics = Arc::new(LatencyMetrics::default());
    let sync_tx = load_unified_model()
        .map(|model| crate::sync_rerank::spawn(model, Arc::clone(&rerank_sync_metrics)));
    // 两级训练排序模型是可选资产:一级快速排序与二级融合模型都在这里装配。
    // 缺失或损坏只退回确定性融合,不阻断启动。
    let rank_fusion = Arc::new(build_rank_fusion(
        assets::load_rank_fast_model(),
        assets::load_rank_fusion_model(),
        assets::load_rank_calibration(),
    ));
    // 双向/填空编辑模型(Phase 8):本版本只做加载校验与诊断,不接线到现网
    // 排序。缺失或损坏时返回 `None`,五级降级与排序结果逐位不变;T20B 的离线
    // 评测门禁达标后才切生产评分器。
    let _bidirectional_model = assets::load_bidirectional_model();
    // 双向 Transformer 编码器(Stage M1):同样只做加载校验与诊断,不接线到现网
    // 排序。缺失或损坏时返回 `None`,AR 路径、五级降级与排序结果逐位不变;
    // `edit-eval` 在真实词典 + 真实 AR 模型上同一 12ms 预算达标后才切生产评分器。
    let _bidirectional_transformer = assets::load_bidirectional_transformer();
    // 正式资产清单:有则校验并上报,旧包没有时按逐文件探测照旧工作。
    let assets_manifest = assets::assets_manifest_status();
    if assets_manifest.is_present() {
        println!("正式资产清单: {}", assets_manifest.as_str());
    }
    // 用户词库是可选数据:读不到就从空开始,坏行跳过。
    // R17D 单次加载:文件边界只经 `load_profile` 读一次,manual 是唯一
    // 持久源;运行期投影由这份 manual 导出后重建,不再二次读盘。
    let user_path = crate::user_store::path();
    let user_persistable = user_path.is_some();
    let (user, explicit_user, manual_overwrite_allowed) = match &user_path {
        Some(path) => {
            let profile = crate::user_store::load_profile(path);
            let origin = profile.origin;
            let manual_entries = profile.manual.len();
            let manual_text = profile.manual.export();
            let mut runtime = UserDict::new();
            if !manual_text.is_empty() {
                runtime.import(&manual_text);
            }
            println!(
                "用户词库 ← {} ({}:{} 条);manual 单次加载,不二次读盘",
                path.display(),
                origin.as_str(),
                manual_entries
            );
            (runtime, profile.manual, profile.overwrite_allowed)
        }
        None => {
            println!("用户词库不可持久化:LOCALAPPDATA 缺失");
            (UserDict::new(), UserDict::new(), false)
        }
    };
    let user = Arc::new(RwLock::new(user));
    let explicit_user = Arc::new(RwLock::new(explicit_user));
    if let Some(path) = user_path {
        // 自动学习不再有后台明文 export,Shutdown 也不再 flush 混合态;
        // 只有 ImportUser 会原子写回显式来源。
        println!(
            "用户词库 {}:自动学习不自动写盘,退出不导出混合词库",
            path.display()
        );
    }
    // 个人记忆可用性只看个人存储:上面主词典/模型怎么降级都不参与。
    // 四态生命周期决定对外可用性:只有 Ready 才是可写;显式 Volatile 只能
    // 报降级只读;Disabled/Quarantined 一律不可用。
    let (memory_service, shared_memory, memory_runtime) = open_memory_service();
    let memory_state = match memory_runtime {
        MemoryRuntimeState::Ready if user_persistable => {
            memory_availability(PersonalMemoryStore::Writable)
        }
        MemoryRuntimeState::Volatile if user_persistable => {
            memory_availability(PersonalMemoryStore::ReadOnly)
        }
        _ => memory_availability(PersonalMemoryStore::Unavailable),
    };
    // 自定义短语是可选用户数据:缺失时写一份带注释的模板,读不到就空表。
    let phrases = config::phrases_path().map(|path| {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if !path.exists() {
            let _ = std::fs::write(&path, lueying_core::features::phrases::TEMPLATE);
        }
        Arc::new(CustomPhrases::load(path))
    });
    let scheme = lueying_server::shuangpin::scheme(&app_config);
    let prediction = Arc::new(Prediction::with_enabled(app_config.predict));
    let script = Arc::new(ScriptModule::new(app_config.script()));
    let (uia_tx, uia_rx) = mpsc::sync_channel::<crate::uia::Work>(4);
    let (anchor_tx, anchor_rx) = mpsc::channel();
    let panel_service = Arc::new(lueying_server::services::PanelProvider::new());
    let ext = Arc::new(spawn_ext_host(
        Arc::clone(&panel_service),
        Arc::new(crate::context::ContextProvider::new(uia_tx.clone())),
    ));
    ext.set_config(
        lueying_server::shuangpin::runtime_extensions(&app_config),
        app_config.bindings.clone(),
        app_config.ocr_backend == config::OcrBackend::Ppocr,
        private_recipients(&app_config.extensions),
    );
    let state = Arc::new(State {
        v1,
        dict: Arc::new(dict),
        dict_source,
        gram,
        sessions: Mutex::new(HashMap::new()),
        owners: Mutex::new(OwnerTable::default()),
        manual_overwrite_allowed: AtomicBool::new(manual_overwrite_allowed),
        version: AtomicU64::new(0),
        hud_serial: AtomicU64::new(0),
        mode_hud: Mutex::new(None),
        candidate_above: AtomicBool::new(false),
        candidate_rect: Mutex::new(None),
        candidate_drawn: rune::Live::new([0.0; 4]),
        active: ActiveSession::new(),
        incarnations: Incarnations::new(),
        rerank_sync_metrics,
        sync_tx,
        rank_fusion,
        ranking_metrics: Arc::new(RankingMetrics::default()),
        assets_manifest,
        memory_availability: memory_state,
        memory_service,
        shared_memory,
        uia_tx: Some(uia_tx),
        anchor_tx: Some(anchor_tx),
        fallback_active: Mutex::new(HashMap::new()),
        user,
        explicit_user,
        typing_tx: lueying_server::typing_store::spawn(app_config.typing_log),
        modules: crate::modules::registry(
            phrases.clone(),
            Arc::clone(&prediction),
            Arc::clone(&script),
        ),
        phrases,
        prediction,
        script,
        scheme: RwLock::new(scheme),
        config: RwLock::new(app_config),
        ext: Arc::clone(&ext),
        panel_service,
        config_path,
        chinese: AtomicBool::new(true),
        fullwidth: AtomicBool::new(false),
        transactions: TransactionRegistry::new(),
        invalidated_gen: AtomicU64::new(0),
        shutdown_receipt: Mutex::new(None),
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
    crate::uia::spawn(Arc::clone(&state), uia_rx);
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
                        let typing = apply_config(&state, cfg);
                        if let Some(error) = typing.error() {
                            println!("配置重载未确认: {error}");
                        }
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

/// 设置重载:写回内存配置,并让所有现有会话按新配置重算。
///
/// 打字记录关闭时先停收并等写屏障,再同步清空全部引擎里的待写句子。
/// 只要屏障未确认或进入失败锁闭,返回值就带失败,调用方不得回答成功。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TypingApplyReport {
    pub(crate) enabled: bool,
    pub(crate) revoked: bool,
    pub(crate) rejected: bool,
    pub(crate) barrier_acked: bool,
    pub(crate) locked: bool,
}

impl TypingApplyReport {
    pub(crate) const fn failed(self) -> bool {
        self.rejected || (self.revoked && (!self.barrier_acked || self.locked))
    }

    pub(crate) const fn error(self) -> Option<&'static str> {
        if self.rejected {
            return Some("打字记录开启失败:写盘通道已锁闭");
        }
        if !self.revoked {
            return None;
        }
        if self.locked {
            Some("打字记录撤销失败:写盘通道已锁闭")
        } else if !self.barrier_acked {
            Some("打字记录撤销失败:写屏障未确认,不能声称零明文")
        } else {
            None
        }
    }
}

/// 配置关闭时同步清掉所有引擎里的记录授权与待写句子。
fn clear_all_typing(state: &State) {
    for (_, handle) in state.all_sessions() {
        let mut s = handle.lock();
        s.engine.set_typing_log(false);
        // `set_typing_log(false)` 已丢弃引擎内部未落定/已收齐句子;
        // 再取一次只是防御性确认,返回值不写盘。
        let _ = s.engine.take_typing_log();
    }
}

pub(crate) fn apply_config(state: &State, mut cfg: AppConfig) -> TypingApplyReport {
    let engine_cfg = cfg.engine();
    // 打字记录是严格 opt-in:开关变化立即作用于发送端,关闭后队列中的
    // 批次在写盘前丢弃,磁盘不再新增明文。关闭是显式用户动作,这里可以
    // 等写屏障;开启被失败锁闭拒绝时不能让配置继续显示为已开启。
    let old = state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let typing = if old.typing_log && !cfg.typing_log {
        let report = state.typing_tx.revoke();
        clear_all_typing(state);
        TypingApplyReport {
            enabled: false,
            revoked: true,
            rejected: false,
            barrier_acked: report.barrier_acked,
            locked: report.locked,
        }
    } else if cfg.typing_log {
        let receipt = state.typing_tx.authorize(true);
        if !receipt.enabled {
            cfg.typing_log = false;
        }
        TypingApplyReport {
            enabled: receipt.enabled,
            revoked: false,
            rejected: !receipt.enabled,
            barrier_acked: true,
            locked: receipt.locked,
        }
    } else {
        // 从未开启/已经是关闭态:没有任何在途授权可撤销。
        TypingApplyReport {
            enabled: false,
            revoked: false,
            rejected: false,
            barrier_acked: true,
            locked: state.typing_tx.locked(),
        }
    };
    state.ext.set_config(
        lueying_server::shuangpin::runtime_extensions(&cfg),
        cfg.bindings.clone(),
        cfg.ocr_backend == config::OcrBackend::Ppocr,
        private_recipients(&cfg.extensions),
    );
    // 配置文本不变时，布局包也可能已安装或移除。按实际方案切换会话，
    // 避免无关的配置重载重置当前输入和神经记忆。
    let next = lueying_server::shuangpin::scheme(&cfg);
    let scheme = {
        let mut current = state.scheme.write().unwrap_or_else(|p| p.into_inner());
        (current.manifest().id != next.manifest().id).then(|| {
            *current = Arc::clone(&next);
            next
        })
    };
    let predict = cfg.predict;
    let script = cfg.script();
    *state.config.write().unwrap_or_else(|p| p.into_inner()) = cfg;
    if let Some(phrases) = &state.phrases {
        phrases.reload();
    }
    state.prediction.set_enabled(predict);
    state.script.set_script(script);
    // 工具栏的状态字(标点/简繁)与倍率都从配置对读;有会话时下面的
    // touch_view 也会叫醒它,这里补上无会话的场景。
    crate::ui::kick_toolbar();
    for (_, handle) in state.all_sessions() {
        let mut s = handle.lock();
        if s.v1.is_some() {
            s.fence_v1();
            s.app_learning = if state
                .config
                .read()
                .unwrap()
                .app_override(&s.view.host)
                .learning
                == Some(false)
            {
                LearningMode::Disabled
            } else {
                LearningMode::Persistent
            };
            handle.publish(&s);
            continue;
        }
        s.begin_page_scope();
        if let Some(scheme) = &scheme {
            if let Some(memory) = &mut s.neural_memory {
                memory.reset();
            }
            s.engine.set_scheme(Arc::clone(scheme));
        }
        // 长期记忆总闸门与分级开关独立于普通配置字段;先写入再重算,
        // 保证配置重载当帧的候选已按新分级装配。
        s.engine.set_long_term_rollout(engine_cfg.long_term_rollout);
        s.engine.set_expose_new_memory(engine_cfg.expose_new_memory);
        s.engine.set_config(engine_cfg.clone());
        // 配置刷新不得给同样过期的个人基础页重新盖新代:可见代没变或本请求
        // 没有真的重算时,只把会话标成失效,不发布旧候选。
        if reject_stale_page(state, &mut s) {
            let _ = handle.publish(&s);
            continue;
        }
        refresh_view(&mut s);
        // 点选待写回的文本保留,但内联文本要跟上新配置。
        let preedit = s.view.preedit.clone();
        let chinese = s.view.chinese;
        let fullwidth = s.view.fullwidth;
        if let Some(pending) = s.ui_reply.as_mut() {
            pending.preedit = preedit;
            pending.chinese = chinese;
            pending.fullwidth = fullwidth;
        }
        let _ = handle.publish(&s);
    }
    // 纯材质/主题配置不会改变会话发布内容,候选窗也必须收到一次 touch:
    // 全部 session 先发布完再递增版本,组字中与无候选两种情况下都能对齐。
    touch_view(state);
    typing
}

/// 更新后续候选要用的左邻文本。宿主读取可能迟于首键,在途组合的名单已发布。
/// UIA 线程读完缺失的一侧后调用;会话、代次、锚点或隐私状态过期就丢弃。
pub(super) fn apply_uia_context(
    state: &State,
    job: &crate::uia::Job,
    left: Option<&str>,
    right: Option<&str>,
) {
    if state.active.get() != job.session {
        return;
    }
    let Some(handle) = state.session(job.session) else {
        return;
    };
    let mut s = handle.lock();
    if s.private
        || s.incarnation != job.incarnation
        || s.context_epoch != job.epoch
        || s.context_seq != job.seq
        || s.anchor_revision != job.anchor_revision
        || s.engine.anchor_revision() != job.engine_anchor
    {
        return;
    }
    let mut context = s.engine.surrounding_context().clone();
    if job.missing.left
        && let Some(left) = left
    {
        // UIA 选区停在组句文本之后;组句还没上屏,不能混进左邻上下文。
        context.left = lueying_core::ContextSide::Known(
            lueying_server::uia_text::context_before_preedit(left, &s.view.preedit),
        );
        context.left_source = Some(lueying_core::ContextSource::Uia);
    }
    if job.missing.right
        && let Some(right) = right
    {
        context.right =
            lueying_core::ContextSide::Known(lueying_server::uia_text::context_after_preedit(
                right,
                &s.view.preedit,
                lueying_server::uia_text::RangeState::After,
            ));
        context.right_source = Some(lueying_core::ContextSource::Uia);
    }
    context.epoch = s.context_epoch;
    context.sequence = s.context_seq;
    // UIA 补回的右文让「句中插入」第一次成立:只把普通续写升级成插入,
    // 绝不改写宿主已经给出的选区替换。
    if context.edit_intent == lueying_core::EditIntent::Continuation && context.has_right_text() {
        context.edit_intent = lueying_core::EditIntent::Insert;
    }
    let _ = s
        .engine
        .update_surrounding_context(context, lueying_core::ContextUpdateMode::ForNextInput);
}

/// 待写回的鼠标点选/跨窗口切模式内容:只更新内联文本与模式,
/// 已经取到的上屏文本保持不变。旧页上的缓存应答先被拒绝并丢弃。
fn sync_ui_reply(state: &State, s: &mut Session) {
    if reject_stale_page(state, s) {
        return;
    }
    lueying_server::pending::sync(&mut s.ui_reply, &s.view);
}

/// 同步会话视图(候选窗渲染的数据源)。
pub(super) fn refresh_view(s: &mut Session) {
    lueying_core::session::refresh(&s.engine, &mut s.view);
    s.view.expanded = s.expanded;
    // 展开棋盘的滚动起点:夹进可滚范围并保持整行对齐,高亮始终在窗口里。
    if s.view.expanded {
        let grid =
            lueying_render::panel::GridLayout::new(s.view.candidates.iter().map(String::as_str));
        let window = grid.window(s.view.grid_scroll);
        s.view.grid_scroll = if window.contains(&s.view.highlight) {
            window.start
        } else {
            grid.centered_offset(s.view.highlight)
        };
    } else {
        s.view.grid_scroll = 0;
        s.grid_clipped_slot = None;
    }
}
