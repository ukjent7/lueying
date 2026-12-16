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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, mpsc};
use std::time::Duration;

use crate::context::ContextProvider;
use assets::{build_rank_fusion, dict_path, load_dict, load_unified_model, single_instance};
use lueying_core::features::{CustomPhrases, Prediction, ScriptModule};
use lueying_core::module::Modules;
use lueying_core::scheme::Scheme;
use lueying_core::{CivilTime, Engine, Event, Key, Mode, SharedUser, UserDict};
use lueying_dict::Dictionary;
use lueying_dict::gram::{ConditionalLoadStatus, Gram};
use lueying_ext::host::{Done, Provider};
use lueying_memory::access::{LearningMode, MemoryAccess, MemoryPolicyInput, PrivacyState};
use lueying_memory::event::{DiscardReason, MemoryRevision, MemoryScope};
use lueying_protocol::{KeyMsg, Reply, Request, SessionView, pipe_name};
use lueying_rerank::LatencyMetrics;
use lueying_server::active_session::ActiveSession;
use lueying_server::asset_manifest::{
    ManifestStatus, MemoryAvailability, PersonalMemoryStore, memory_availability,
};
use lueying_server::commit_coordinator::CommitCoordinator;
use lueying_server::config::{self, AppConfig};
use lueying_server::ext_link::{ExtLink, Handler, Replier, Request as ExtRequest};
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
    /// 管道会话号;提交归属链据此区分会话。
    pub(super) session: u64,
    pub(super) engine: Engine,
    pub(super) view: SessionView,
    /// 本会话实例的世代号;同线程号重连后换新号,旧实例的后台决策据此作废。
    pub(super) incarnation: u64,
    /// 客户端连接的协议版本(5 主连接,4/3 兼容监听器);T05/T06 据此判断
    /// 该客户端是否支持写回证明与逐片段确认。
    pub(super) wire_version: u32,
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
}

/// 用引擎当前代次、应用配置与焦点状态构造一次统一的权限输入。
pub(super) fn session_memory_policy(
    engine: &Engine,
    app_learning: LearningMode,
    focused: bool,
    privacy: PrivacyState,
) -> MemoryPolicyInput {
    let access = engine.memory_access();
    MemoryPolicyInput {
        // 用户总配置目前只有「默认学习」;应用层只能在它之上收紧。
        user_learning: LearningMode::Persistent,
        app_learning: Some(app_learning),
        privacy,
        last_privacy: access.privacy,
        focused,
        scope_authorized: true,
        host_read_enabled: true,
        capture_enabled: true,
        expose_enabled: true,
        neural_memory_enabled: true,
        evaluation_enabled: true,
        privacy_generation: access.privacy_generation,
    }
}

impl Session {
    /// 连接建立后登记线上版本;协调器据此判断客户端是否支持写回证明。
    pub(super) fn set_wire_version(&mut self, wire_version: u32) {
        self.wire_version = wire_version;
        self.coordinator.set_wire_version(wire_version);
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

    /// 轻量同步:已发布修订号或暴露状态变化时才替换引擎快照。
    pub(super) fn sync_memory(&mut self) {
        let (revision, expose) = self.shared_memory.signature();
        if revision != self.memory_revision || expose != self.memory_expose {
            self.shared_memory
                .apply_snapshot_to_engine(&mut self.engine, self.memory_scope);
            self.memory_revision = revision;
            self.memory_expose = expose;
        }
    }

    /// 焦点/隐私/会话结束时清理过期批次;返回丢弃的片段数。
    pub(super) fn clear_pending_batches(&mut self, reason: DiscardReason) -> usize {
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

    /// 按给定隐私状态重算并落地本会话权限。
    pub(super) fn apply_privacy(&mut self, privacy: PrivacyState) -> MemoryAccess {
        let input = session_memory_policy(&self.engine, self.app_learning, self.focused, privacy);
        let access = self.engine.apply_memory_policy(&input);
        self.access = access;
        self.private = access.privacy.is_restricted();
        access
    }
}

/// 会话向只读读者发布的状态:候选窗、徽标与扩展宿主只看这里。
#[derive(Clone, PartialEq)]
pub(super) struct Published {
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
            private: s.private,
            host_draws: s.host_draws,
            composing: s.engine.composition().is_some(),
        }
    }

    /// 不复制视图就能判断发布内容是否变化;候选列表只在真的变了才克隆。
    fn matches(&self, s: &Session) -> bool {
        self.private == s.private
            && self.host_draws == s.host_draws
            && self.composing == s.engine.composition().is_some()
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

    pub(super) fn close_memory(&self) {
        self.lock().neural_memory = None;
    }

    /// 独占会话跑一段逻辑;结束时发布视图,有变化就叫醒候选窗。
    pub(super) fn with<R>(&self, state: &State, f: impl FnOnce(&mut Session) -> R) -> R {
        let _started = crate::sync_rerank::request_start();
        let mut s = self.lock();
        // 只读比较修订号/暴露状态;变化时才安装新的不可变快照。
        s.sync_memory();
        let was_private = s.private;
        let out = f(&mut s);
        if s.private
            && !was_private
            && s.neural_memory.is_none()
            && let Some(tx) = &state.sync_tx
        {
            tx.clear_history();
        }
        if self.publish(&s) {
            touch_view(state);
        }
        out
    }

    /// 把会话当前状态发给只读读者;内容没变就返回 false,调用方不必重绘。
    pub(super) fn publish(&self, s: &Session) -> bool {
        let mut current = self.published.write().unwrap_or_else(|p| p.into_inner());
        // 先比对再克隆:按键路径的每帧发布不必复制一整页候选。
        if current.matches(s) {
            return false;
        }
        *current = Arc::new(Published::of(s));
        true
    }

    pub(super) fn published(&self) -> Arc<Published> {
        Arc::clone(&self.published.read().unwrap_or_else(|p| p.into_inner()))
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
    pub(super) dict: Arc<Dictionary>,
    pub(super) gram: Option<Arc<Gram>>,
    pub(super) sessions: Mutex<HashMap<u64, Arc<SessionHandle>>>,
    /// 会话 → 当前管道的连接号。宿主崩溃后按连接清理,避免会话与缓存常驻。
    pub(super) conns: Mutex<HashMap<u64, u64>>,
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
    pub(super) memory_service: Arc<Mutex<MemoryService>>,
    /// 非阻塞工作通道与所有会话共享的只读发布快照。
    pub(super) shared_memory: SharedMemoryService,
    /// TSF 读不到左邻文本时交给 UIA 线程补读;队列满时丢新任务。
    pub(super) uia_tx: Option<mpsc::SyncSender<crate::uia::Work>>,
    /// 回落宿主的候选窗锚点查询;独立线程,不排在上下文读取后面。
    pub(super) anchor_tx: Option<mpsc::Sender<crate::uia::AnchorJob>>,
    /// 回落宿主上报的「当前输入法是否掠影」;按键钩子据此让路。
    pub(super) fallback_active: Mutex<HashMap<u32, bool>>,
    /// 所有会话共用一份学习结果。
    pub(super) user: SharedUser,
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
    memory: Option<Arc<crate::residency::Budget>>,
}

/// 调试快照专用状态:按生产 [`State`] 的形状填默认值,不读配置、不碰
/// 词典/模型/用户数据,也不拉起任何线程或宿主。
#[cfg(debug_assertions)]
pub(crate) fn visual_state() -> Arc<State> {
    let app_config = AppConfig::default();
    let prediction = Arc::new(Prediction::with_enabled(app_config.predict));
    let script = Arc::new(ScriptModule::new(app_config.script()));
    let scheme = lueying_core::schemes::scheme(app_config.scheme, app_config.aux);
    let memory_service = Arc::new(Mutex::new(MemoryService::new()));
    let shared_memory =
        SharedMemoryService::spawn(Arc::clone(&memory_service), MEMORY_WORK_CAPACITY);
    Arc::new(State {
        dict: Arc::new(Dictionary::builtin()),
        dict_source: "builtin",
        gram: None,
        sessions: Mutex::new(HashMap::new()),
        conns: Mutex::new(HashMap::new()),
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
        memory: None,
    })
}

/// 管道与候选窗共用的请求入口;实现放在 `request` 子模块。
pub(crate) fn handle(state: &State, req: Request) -> Reply {
    let _started = crate::sync_rerank::request_start();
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
    request::dispatch(state, req)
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
        self.session(self.active.get())
            .map(|handle| handle.published())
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
    let volatile_requested = std::env::var_os("LUEYING_MEMORY_VOLATILE")
        .is_some_and(|value| value == "1");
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
    let user_path = crate::user_store::path();
    let user_persistable = user_path.is_some();
    let user = Arc::new(RwLock::new(match &user_path {
        Some(path) => crate::user_store::load(path),
        None => {
            println!("用户词库不可持久化:LOCALAPPDATA 缺失");
            UserDict::new()
        }
    }));
    if let Some(path) = user_path {
        // 自动学习不再有后台明文 export:词库只在显式导入/显式退出时落盘。
        println!("用户词库 {}:自动学习不自动写盘", path.display());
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
    let scheme = lueying_core::schemes::scheme(app_config.scheme, app_config.aux);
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
        app_config.extensions.clone(),
        app_config.bindings.clone(),
        app_config.ocr_backend == config::OcrBackend::Ppocr,
        private_recipients(&app_config.extensions),
    );
    let state = Arc::new(State {
        dict: Arc::new(dict),
        dict_source,
        gram,
        sessions: Mutex::new(HashMap::new()),
        conns: Mutex::new(HashMap::new()),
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

/// 设置重载:写回内存配置,并让所有现有会话按新配置重算。
pub(crate) fn apply_config(state: &State, cfg: AppConfig) {
    let engine_cfg = cfg.engine();
    // 打字记录是严格 opt-in:开关变化立即作用于发送端,关闭后队列中的
    // 批次在写盘前丢弃,磁盘不再新增明文。
    state.typing_tx.set_enabled(cfg.typing_log);
    state.ext.set_config(
        cfg.extensions.clone(),
        cfg.bindings.clone(),
        cfg.ocr_backend == config::OcrBackend::Ppocr,
        private_recipients(&cfg.extensions),
    );
    let old = state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let scheme = (old.scheme != cfg.scheme || old.aux != cfg.aux)
        .then(|| lueying_core::schemes::scheme(cfg.scheme, cfg.aux));
    let predict = cfg.predict;
    let script = cfg.script();
    if let Some(scheme) = &scheme {
        *state.scheme.write().unwrap_or_else(|p| p.into_inner()) = Arc::clone(scheme);
    }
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
/// 已经取到的上屏文本保持不变。
fn sync_ui_reply(s: &mut Session) {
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
