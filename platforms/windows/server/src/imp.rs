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
use assets::{dict_path, load_dict, load_model, single_instance};
use lueying_core::features::{CustomPhrases, Prediction, ScriptModule};
use lueying_core::module::Modules;
use lueying_core::scheme::Scheme;
use lueying_core::{CivilTime, Engine, Event, Key, Mode, SharedUser, UserDict};
use lueying_dict::Dictionary;
use lueying_dict::gram::Gram;
use lueying_ext::host::{Done, Provider};
use lueying_protocol::{KeyMsg, Reply, Request, SessionView, pipe_name};
use lueying_rerank::{LatencyMetrics, Model};
use lueying_server::config::{self, AppConfig};
use lueying_server::ext_link::{ExtLink, Handler, Replier, Request as ExtRequest};
use lueying_server::services::{OutputProvider, PanelProvider};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent};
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
    pub(super) engine: Engine,
    pub(super) view: SessionView,
    /// 停顿重排算出、等下一次 `Sync` 生效的候选顺序。
    pub(super) settle_pick: Option<crate::settle::SettlePick>,
    /// 8M 判断无需 25M 的候选版本与上下文代次。
    pub(super) skip_25m_at: Option<(u64, u64)>,
    /// 候选窗鼠标点选/翻页产生的待写回内容,TSF 的 `Sync` 取走。
    pub(super) ui_reply: Option<Reply>,
    /// 宿主已接管候选绘制;候选窗让位给宿主/读屏。
    pub(super) host_draws: bool,
    /// 候选窗展开网格;编辑组合的键把它收回去。
    pub(super) expanded: bool,
    /// 当前输入范围是密码/隐私字段;运行期扩展整个跳过。
    pub(super) private: bool,
    /// 最近一次 Context 的焦点代次;异步 UIA 结果据此丢弃过期文本。
    pub(super) context_epoch: u64,
    /// 每次 Context 自增;同一代次里连开两次组合也能区分旧查询。
    pub(super) context_seq: u64,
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

    /// 独占会话跑一段逻辑;结束时发布视图,有变化就叫醒候选窗。
    pub(super) fn with<R>(&self, state: &State, f: impl FnOnce(&mut Session) -> R) -> R {
        let mut s = self.lock();
        let out = f(&mut s);
        if self.publish(&s) {
            touch_view(state);
        }
        out
    }

    /// 把会话当前状态发给只读读者;内容没变就返回 false,调用方不必重绘。
    pub(super) fn publish(&self, s: &Session) -> bool {
        let next = Published::of(s);
        let mut current = self.published.write().unwrap_or_else(|p| p.into_inner());
        if **current == next {
            return false;
        }
        *current = Arc::new(next);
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

/// 界面线程的唤醒事件:请求线程改了候选、徽标或选择面板的数据后触发它,
/// 界面线程的消息循环据此醒来逐个窗口检查。
///
/// `HANDLE` 里的裸指针不自动 Send/Sync;而 SetEvent 是线程安全的内核调用,
/// 句柄值本身跨线程传递没有共享可变状态。
#[derive(Clone, Copy)]
pub(super) struct Wake(HANDLE);

// SAFETY: 只按值传递句柄用于线程安全的内核调用,句柄在进程内不关闭。
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

impl Wake {
    /// 建一个自动复位事件;建不出来时退化成空句柄,循环改走定时。
    pub(super) fn create() -> Self {
        Self(unsafe { CreateEventW(None, false, false, None) }.unwrap_or_default())
    }

    /// 触发一次,叫醒界面线程。
    pub(super) fn set(self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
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
    /// 界面线程的唤醒事件;候选、徽标、工具栏与选择面板的数据变了都触发它。
    pub(super) wake_ui: Wake,
    pub(super) mode_hud: Mutex<Option<ModeHud>>,
    /// 候选窗当前贴光标的上方还是下方;模式徽标据此躲到另一侧。
    pub(super) candidate_above: AtomicBool,
    /// 候选窗的目标矩形(屏幕物理像素);None 为停靠。
    pub(super) candidate_rect: Mutex<Option<(i32, i32, i32, i32)>>,
    /// Rune 本帧绘制的面板矩形(窗口逻辑点)，供回落钩子筛选鼠标事件。
    pub(super) candidate_drawn: rune::Live<[f32; 4]>,
    /// 最近收到按键/光标上报的会话,候选窗只跟它。
    pub(super) active: AtomicU64,
    /// 三档降级后实际生效的主词典来源:`pyd`、`tsv` 或 `builtin`。
    pub(super) dict_source: &'static str,
    pub(super) sync_model: Option<Model>,
    pub(super) settled_model: Option<crate::settle::ModelSource>,
    pub(super) settled_resident: AtomicBool,
    /// 8M 按键重排的作业通道;按键只发快照,推理在后台。
    pub(super) sync_tx: Option<mpsc::SyncSender<crate::sync_rerank::Job>>,
    /// 8M 按键同步重排的延迟分布;所有会话共享一份。
    pub(super) rerank_sync_metrics: Arc<LatencyMetrics>,
    /// 25M 停顿重排的延迟分布;所有会话共享一份。
    pub(super) rerank_settle_metrics: Arc<LatencyMetrics>,
    pub(super) settle_queue: Option<crate::settle::Queue>,
    /// 一体化零停顿引擎的 34 维决策头;`unified_rerank` 为真时才有意义。
    pub(super) decision_head: Option<Arc<lueying_rerank::decision::DecisionHead>>,
    /// 一体化零停顿模式:同步档一次决策完成重排与剪枝,无 25M、无停顿槽。
    pub(super) unified_rerank: bool,
    /// TSF 读不到左邻文本时交给 UIA 线程补读;队列满时丢新任务。
    pub(super) uia_tx: Option<mpsc::SyncSender<crate::uia::Work>>,
    /// 回落宿主的候选窗锚点查询;独立线程,不排在上下文读取后面。
    pub(super) anchor_tx: Option<mpsc::Sender<crate::uia::AnchorJob>>,
    /// 回落宿主上报的「当前输入法是否掠影」;按键钩子据此让路。
    pub(super) fallback_active: Mutex<HashMap<u32, bool>>,
    /// 所有会话共用一份学习结果。
    pub(super) user: SharedUser,
    /// 本地打字记录的落盘通道;记录关闭时没有句子进来。
    pub(super) typing_tx: mpsc::Sender<Vec<lueying_core::typing_log::Sentence>>,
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
    Arc::new(State {
        dict: Arc::new(Dictionary::builtin()),
        dict_source: "builtin",
        gram: None,
        sessions: Mutex::new(HashMap::new()),
        conns: Mutex::new(HashMap::new()),
        version: AtomicU64::new(0),
        hud_serial: AtomicU64::new(0),
        wake_ui: Wake(HANDLE::default()),
        mode_hud: Mutex::new(None),
        candidate_above: AtomicBool::new(false),
        candidate_rect: Mutex::new(None),
        candidate_drawn: rune::Live::new([0.0; 4]),
        active: AtomicU64::new(0),
        sync_model: None,
        settled_model: None,
        settled_resident: AtomicBool::new(false),
        sync_tx: None,
        rerank_sync_metrics: Arc::new(LatencyMetrics::default()),
        rerank_settle_metrics: Arc::new(LatencyMetrics::default()),
        settle_queue: None,
        decision_head: None,
        unified_rerank: false,
        uia_tx: None,
        anchor_tx: None,
        fallback_active: Mutex::new(HashMap::new()),
        user: Arc::new(RwLock::new(UserDict::new())),
        typing_tx: mpsc::channel().0,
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
        if self.active.swap(session, Ordering::Relaxed) != session {
            touch_view(self);
        }
    }

    /// 当前活动会话的发布视图。
    pub(super) fn active_published(&self) -> Option<Arc<Published>> {
        self.session(self.active.load(Ordering::Relaxed))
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

/// 候选窗的数据变了:版本号自增并叫醒界面线程与候选窗。
pub(super) fn touch_view(state: &State) {
    state.version.fetch_add(1, Ordering::Release);
    state.wake_ui.set();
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
    state.wake_ui.set();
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
    let memory = crate::residency::Budget::start();
    // 三档降级:二进制(mmap 零解析) → 文本(兼容旧数据) → 内置迷你词库。
    // 对应 WeType 的 "safe mode, just load buildin dict":词典坏了输入法仍可用。
    // `main.pyd4` / `main.pyd` / `main.tsv` 查询接口相同,谁在都能启动;
    // 打包时优先放 `.pyd4`(6.62 MiB,等价性已验,同质量),`main.pyd`(21.50)
    // 只为旧版本回滚保留。PYD3 已退役:读路径删除,回滚档要先转成 PYD4
    // (`dict/scripts/pyd4.py`)。
    let loaded = ["main.pyd4", "main.pyd", "main.tsv"]
        .iter()
        .find_map(|name| {
            dict_path(name)
                .and_then(load_dict)
                .map(|dict| (dict, *name))
        });
    let (dict, dict_source) = match loaded {
        Some((dict, name)) => (
            dict,
            if name == "main.tsv" {
                "tsv"
            } else if name == "main.pyd4" {
                "pyd4"
            } else {
                "pyd"
            },
        ),
        None => {
            println!("主词典缺失或损坏,退回内置迷你词库");
            (Dictionary::builtin(), "builtin")
        }
    };
    // 语言模型/搭配表是可选数据:缺失或格式不符就退化为纯词频,不影响输入。
    let gram = dict_path("collocation.bin").and_then(|p| match Gram::open(&p) {
        Ok(g) => {
            println!("搭配表/语法模型 ← {}", p.display());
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
    // 单模型档不读取另一组文件;缺失或损坏时保留词频候选。
    use config::RerankModels::{Only8M, Only25M, Unified};
    let mut unified_rerank = false;
    let mut decision_head = None;
    let (sync_model, settled_model) = if app_config.rerank_models == Unified {
        match assets::load_unified_model() {
            Some(model) => {
                unified_rerank = true;
                decision_head = assets::load_decision_head();
                println!(
                    "重排模式: 一体化零停顿 (决策头={})",
                    decision_head.is_some()
                );
                (Some(model), None)
            }
            None => {
                // 一体化模型未安装(如开发机只有旧档):退回双模型旧架构。
                println!("一体化重排模型缺失,退回 8M+25M 旧架构");
                (
                    load_model("rerank-8m"),
                    crate::settle::ModelSource::open(app_config.rerank_25m_idle_secs),
                )
            }
        }
    } else {
        (
            (app_config.rerank_models != Only25M)
                .then(|| load_model("rerank-8m"))
                .flatten(),
            (app_config.rerank_models != Only8M)
                .then(|| crate::settle::ModelSource::open(app_config.rerank_25m_idle_secs))
                .flatten(),
        )
    };
    let settled_resident = AtomicBool::new(matches!(
        settled_model,
        Some(crate::settle::ModelSource::Preloaded(_))
    ));
    // 一体化模式没有停顿槽:即使同步档在场也不建 25M 的 settle 队列。
    let settle_available = !unified_rerank && (settled_model.is_some() || sync_model.is_some());
    // 用户词库是可选数据:读不到就从空开始,坏行跳过。
    let user_path = crate::user_store::path();
    let user = Arc::new(RwLock::new(match &user_path {
        Some(path) => crate::user_store::load(path),
        None => {
            println!("用户词库不可持久化:LOCALAPPDATA 缺失");
            UserDict::new()
        }
    }));
    if let Some(path) = user_path {
        crate::user_store::spawn(Arc::clone(&user), path);
    }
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
    let settle_queue = settle_available.then(crate::settle::Queue::new);
    let (sync_tx, sync_rx) = mpsc::sync_channel(1);
    let sync_tx = sync_model.as_ref().map(|_| sync_tx);
    let (uia_tx, uia_rx) = mpsc::sync_channel::<crate::uia::Work>(4);
    let (anchor_tx, anchor_rx) = mpsc::channel();
    // 界面线程与所有窗口共用一个唤醒事件;建不出事件时循环退化成定时轮询。
    let wake_ui = Wake::create();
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
        wake_ui,
        mode_hud: Mutex::new(None),
        candidate_above: AtomicBool::new(false),
        candidate_rect: Mutex::new(None),
        candidate_drawn: rune::Live::new([0.0; 4]),
        active: AtomicU64::new(0),
        sync_model,
        settled_model,
        settled_resident,
        decision_head,
        unified_rerank,
        rerank_sync_metrics: Arc::new(LatencyMetrics::default()),
        rerank_settle_metrics: Arc::new(LatencyMetrics::default()),
        sync_tx,
        settle_queue,
        uia_tx: Some(uia_tx),
        anchor_tx: Some(anchor_tx),
        fallback_active: Mutex::new(HashMap::new()),
        user,
        typing_tx: lueying_server::typing_store::spawn(),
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
            if let Some(state) = weak.upgrade() {
                state.wake_ui.set();
                crate::ui::kick_candidate();
            }
        });
    }
    if state.settle_queue.is_some() {
        crate::settle::spawn(Arc::clone(&state));
    }
    if state.sync_tx.is_some() {
        crate::sync_rerank::spawn(Arc::clone(&state), sync_rx);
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
            s.engine.set_scheme(Arc::clone(scheme));
        }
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

/// 应用一条左邻文本;组合已建立时排一次同步重排。
fn apply_context(state: &State, session: u64, s: &mut Session, text: &str) {
    // 组合里已经上屏过分段词时,左邻文本不含这些词,不能用它覆盖。
    if s.engine.composition().is_some() && s.engine.composition_committed() {
        return;
    }
    // 焦点探测已经应用过空上下文时,UIA 的空结果不再触发一次重排。
    if text.is_empty() && s.engine.context().is_empty() {
        return;
    }
    s.engine.set_context(text);
    if s.engine.composition().is_none() {
        return;
    }
    // 用户已经翻页/移动高亮时不再改变候选顺序;仍要撤掉旧停顿任务。
    if s.engine.page() == 0 && s.engine.highlight() == 0 {
        crate::sync_rerank::schedule(state, session, s);
        refresh_view(s);
        // 在途的按键应答/点选待写回里还是重排前的内联文本。
        sync_pending(s);
    }
    crate::settle::schedule(state, session, s);
}

/// UIA 线程读完左邻文本后调用;会话、代次或引擎上下文过期就丢弃。
pub(super) fn apply_uia_context(state: &State, job: &crate::uia::Job, text: &str) {
    if state.active.load(Ordering::Relaxed) != job.session {
        return;
    }
    let Some(handle) = state.session(job.session) else {
        return;
    };
    let mut s = handle.lock();
    if s.context_epoch != job.epoch
        || s.context_seq != job.seq
        || s.engine.context() != job.context.as_str()
    {
        return;
    }
    // UIA 选区可能停在组句文本之后;组句还没上屏,不能混进左邻上下文。
    // Chrome 的文档选择还常把 U+FFFC 占位符/换行留在末尾,先清掉再比对预编辑。
    let mut text = text.to_string();
    trim_uia_tail(&mut text);
    let preedit = s.view.preedit.as_str();
    if !preedit.is_empty() {
        while text.ends_with(preedit) {
            text.truncate(text.len() - preedit.len());
            trim_uia_tail(&mut text);
        }
    }
    apply_context(state, job.session, &mut s, &text);
    if handle.publish(&s) {
        touch_view(state);
    }
}

/// 去掉 UIA 文本末尾的对象占位符(U+FFFC)和空白;它们不是左邻文字,
/// 但足以让 `ends_with(preedit)` 失配,把当前拼音带进模型上下文。
fn trim_uia_tail(text: &mut String) {
    while let Some(c) = text.chars().next_back() {
        if c == '\u{fffc}' || c.is_whitespace() {
            text.pop();
        } else {
            break;
        }
    }
}

/// 待写回的鼠标点选/跨窗口切模式内容:只更新内联文本与模式,
/// 已经取到的上屏文本保持不变。
fn sync_ui_reply(s: &mut Session) {
    if let Some(pending) = s.ui_reply.as_mut() {
        pending.preedit = s.view.preedit.clone();
        pending.chinese = s.view.chinese;
        pending.fullwidth = s.view.fullwidth;
    }
}

/// 后台重排落地后,把在途应答里的候选与内联文本同步到当前引擎状态。
/// 按键应答在重排完成前就已生成,不同步的话 TSF 会写回旧顺序。
pub(super) fn sync_pending(s: &mut Session) {
    if let Some(pending) = s.ui_reply.as_mut() {
        pending.preedit = s.view.preedit.clone();
        pending.candidates.clone_from(&s.view.candidates);
        pending.page = s.view.page;
        pending.page_size = s.view.page_size;
        pending.highlight = s.view.highlight;
    }
}

/// 同步会话视图(候选窗渲染的数据源)。
pub(super) fn refresh_view(s: &mut Session) {
    lueying_core::session::refresh(&s.engine, &mut s.view);
    s.view.expanded = s.expanded;
    // 展开棋盘的滚动起点:夹进可滚范围并保持整行对齐,高亮始终在窗口里。
    let len = s.view.candidates.len();
    let cap = lueying_render::panel::GRID_MAX;
    if s.view.expanded {
        s.view.grid_scroll = lueying_render::panel::grid_clamp_scroll(s.view.grid_scroll, len);
        if s.view.highlight < s.view.grid_scroll || s.view.highlight >= s.view.grid_scroll + cap {
            s.view.grid_scroll = lueying_render::panel::grid_scroll_for(s.view.highlight, len);
        }
    } else {
        s.view.grid_scroll = 0;
    }
}
