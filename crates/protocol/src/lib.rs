//! TSF DLL 与 Server 进程间的协议。传输为命名管道上的长度前缀 postcard 帧
//! (4 字节小端长度 + 编码体,请求-应答串行);帧上限与坏对端防护见 [`MAX_FRAME`]。

use std::io::Read;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(windows)]
mod spawn;
#[cfg(windows)]
pub use spawn::{spawn_detached, spawn_detached_args};
pub mod version;

/// 管道名(版本号入名,协议不兼容时换版本号)。
pub const PIPE_NAME: &str = r"\\.\pipe\lueying-v3";

/// 带每用户、每会话后缀的管道名:用户名哈希 + 登录会话号入名。
///
/// 只按用户区分时,RDP/快速用户切换下同一用户的两个会话会连到同一个
/// Server,候选窗可能出现在另一个桌面。会话号由系统分配,两端在同一
/// 会话里得到同一个名字。
///
/// `LUEYING_PIPE_SUFFIX` 只给自动化测试隔离用,避免连到本机已安装的服务。
pub fn pipe_name() -> String {
    if let Ok(suffix) = std::env::var("LUEYING_PIPE_SUFFIX") {
        let cleaned = clean_suffix(&suffix);
        if !cleaned.is_empty() {
            return format!("{PIPE_NAME}.t{cleaned}");
        }
    }
    default_pipe_name()
}

/// 显式给出测试后缀的管道名。
///
/// 安装 E2E 里子进程从 `LUEYING_PIPE_SUFFIX` 得到后缀,父进程没有这个
/// 环境变量;父进程要等同一根管道,不能自己再算一遍默认名。清洗规则与
/// [`pipe_name`] 保持一致。
pub fn pipe_name_for_suffix(suffix: &str) -> String {
    let cleaned = clean_suffix(suffix);
    if cleaned.is_empty() {
        return default_pipe_name();
    }
    format!("{PIPE_NAME}.t{cleaned}")
}

/// 测试后缀只留 ASCII 字母数字,最多 16 个字符。
fn clean_suffix(suffix: &str) -> String {
    suffix
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect()
}

/// 每用户、每会话的默认管道名。
fn default_pipe_name() -> String {
    let user = match std::env::var("USERNAME") {
        Ok(user) if !user.is_empty() => {
            let hash = user
                .bytes()
                .fold(5381u64, |h, b| h.wrapping_mul(33).wrapping_add(b as u64));
            format!(".u{hash:x}")
        }
        _ => String::new(),
    };
    format!("{PIPE_NAME}{user}.s{}", current_session())
}

/// 当前进程所属的 Windows 登录会话号;非 Windows 构建固定为 0。
fn current_session() -> u32 {
    #[cfg(windows)]
    {
        use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        let mut session = 0u32;
        // 查询失败时退回 0:最坏情况是两个会话共用名字,不影响单会话输入。
        unsafe {
            let _ = ProcessIdToSessionId(std::process::id(), &mut session);
        }
        session
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// 单帧上限:一条请求或应答的最大字节数。坏对端不能把内存撑爆,超限断线。
pub const MAX_FRAME: usize = 1024 * 1024;

/// 编解码失败的人话原因。
#[derive(Debug, PartialEq, Eq)]
pub enum CodecError {
    /// 帧体超过 [`MAX_FRAME`]。
    TooLarge(usize),
    /// 对端在帧中途关闭或写入截断。
    Truncated,
    /// postcard 编解码失败。
    Format(postcard::Error),
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(len) => write!(f, "帧体 {len} 字节,超过上限 {MAX_FRAME}"),
            Self::Truncated => f.write_str("对端在帧中途关闭"),
            Self::Format(error) => write!(f, "编码错误: {error}"),
        }
    }
}

impl std::error::Error for CodecError {}

/// 编码一条消息为帧:4 字节小端长度 + postcard 体。
pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, CodecError> {
    // 先在 4 字节占位头后面直接编码:省掉「先编到独立 Vec 再整帧拷一遍」。
    let mut frame = postcard::to_extend(value, vec![0u8; 4]).map_err(CodecError::Format)?;
    let len = frame.len() - 4;
    if len > MAX_FRAME {
        return Err(CodecError::TooLarge(len));
    }
    frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
    Ok(frame)
}

/// 帧头声明的帧体长度;超过 [`MAX_FRAME`] 是坏对端,调用方应断线。
/// `take_frame` 与 `read_frame` 共用这一份校验,两条读路径不会各写一条上限。
fn frame_len(header: [u8; 4]) -> Result<usize, CodecError> {
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err(CodecError::TooLarge(len));
    }
    Ok(len)
}

/// 解码一条帧体(不含长度头)。
pub fn decode<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, CodecError> {
    postcard::from_bytes(body).map_err(CodecError::Format)
}

/// 从字节流缓冲里取一条完整帧,返回帧体;不完整返回 `None`。
/// 头部声明的长度超过 [`MAX_FRAME`] 视为对端损坏,调用方应断线。
pub fn take_frame(pending: &mut Vec<u8>) -> Result<Option<Vec<u8>>, CodecError> {
    let Some(&header) = pending.first_chunk::<4>() else {
        return Ok(None);
    };
    let len = frame_len(header)?;
    let end = 4 + len;
    if pending.len() < end {
        return Ok(None);
    }
    // 帧体只拷一次(旧实现经 Drain + collect 拷两遍),再把缓冲整体前移。
    let body = pending[4..end].to_vec();
    pending.drain(..end);
    Ok(Some(body))
}

/// 阻塞读一条完整帧(4 字节头 + 体)。对端关闭或截断时报 [`CodecError::Truncated`]。
pub fn read_frame(reader: &mut impl Read) -> Result<Vec<u8>, CodecError> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .map_err(|_| CodecError::Truncated)?;
    let len = frame_len(header)?;
    // `take` + `read_to_end` 直接读进已分配容量的 Vec,省掉先清零再覆盖一遍。
    let mut body = Vec::with_capacity(len);
    reader
        .by_ref()
        .take(len as u64)
        .read_to_end(&mut body)
        .map_err(|_| CodecError::Truncated)?;
    if body.len() != len {
        return Err(CodecError::Truncated);
    }
    Ok(body)
}

/// `serde_json::Value` 在 postcard 帧里以 JSON 字符串过桥:postcard 是非自描述
/// 格式,`Value` 的 `deserialize_any` 走不通;字符串字段畅通。
mod value_as_json {
    use serde::{Deserialize, Deserializer, Serializer};
    use serde_json::Value;

    pub(super) fn serialize<S: Serializer>(
        value: &Value,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&serde_json::to_string(value).unwrap_or_default())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Value, D::Error> {
        let text = String::deserialize(deserializer)?;
        serde_json::from_str(&text).map_err(serde::de::Error::custom)
    }
}

/// 线上的按键。协议 crate 只描述管道格式,不依赖引擎;转换在 Server 边界做。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum KeyMsg {
    Letter(char),
    Digit(u8),
    Space,
    Enter,
    Esc,
    Backspace,
    Delete,
    SegmentBackspace,
    SegmentDelete,
    Left,
    Right,
    SegmentLeft,
    SegmentRight,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Punct(char),
    Shift,
    /// 组句中切候选窗的固定条/展开网格(编到枚举尾部,旧报文序号不变)。
    Tab,
}

/// DLL → Server。
#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// 会话上线(会话号 = 宿主进程 id 高 32 位 + 线程 id 低 32 位;
    /// host 为宿主 exe 名,兼容性判断用)。
    Hello { session: u64, host: String },
    /// 一次按键:Server 直接给出这次的应答,由 TSF 在按键阶段应用到文档。
    Key { session: u64, key: KeyMsg },
    /// 停顿轮询:只读当前内联文本,供 TSF 定时器把异步重排后的首选写回文档。
    Sync { session: u64 },
    /// TSF 读到的光标前文本;组合开始时上报,让重排从第一个候选就有上下文。
    /// `private` 来自输入范围 `IS_PRIVATE`(私密字段),只影响学习,不影响输入。
    /// `fallback` 表示 TSF 没读到可信文本(Office/自绘宿主),Server 可改用 UIA;
    /// `hwnd` 是焦点窗口,`epoch` 是焦点代次,异步 UIA 结果回来时据此丢弃过期文本。
    Context {
        session: u64,
        text: String,
        #[serde(default)]
        private: bool,
        #[serde(default)]
        fallback: bool,
        #[serde(default)]
        hwnd: u64,
        #[serde(default)]
        epoch: u64,
    },
    /// DLL 侧直接设置模式(CapsLock 大写锁定、系统转换模式等)。
    SetMode { session: u64, chinese: bool },
    /// 语言栏/右键菜单切中英;不受「Shift 单击切换」开关限制。
    ToggleMode { session: u64 },
    /// Shift+Space 切换全角/半角;全局状态,不写配置。
    ToggleFullwidth { session: u64 },
    /// 系统「转换模式」compartment 的 FULLSHAPE 位变化。
    SetFullwidth { session: u64, fullwidth: bool },
    /// 设置窗保存后通知 Server 重新读配置文件。
    ReloadConfig,
    /// 保留键 Ctrl+.：切换中文标点并持久化。
    TogglePunct,
    /// 设置窗导出用户词库文本。
    ExportUser,
    /// 设置窗导入用户词库文本(与现有词条合并)。
    ImportUser { text: String },
    /// 设置窗读取模糊组学习统计。
    FuzzyStats,
    /// 设置窗读取引擎资源状态(词典与模型的加载情况)。
    Status,
    /// 安装器卸载前让常驻服务干净退出。
    Shutdown,
    /// 焦点变化(切窗口时 Server 收候选窗)。
    Focus { session: u64, focused: bool },
    /// 应用强行终止了组句。
    CompositionTerminated { session: u64 },
    /// 组句/光标的屏幕矩形(编辑会话里量得,候选窗定位用)。
    Caret {
        session: u64,
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    },
    /// 候选窗鼠标点选:当前页内 0 基序号。
    Pick { session: u64, slot: usize },
    /// 候选窗右键置顶:当前页内 0 基序号,该键下此后直接放首位。
    Pin { session: u64, slot: usize },
    /// 候选窗右键降权:当前页内 0 基序号,同键减弱一次记忆。
    Demote { session: u64, slot: usize },
    /// 宿主自绘候选时按全局候选序号点选。
    PickIndex { session: u64, index: usize },
    /// 宿主要求原样落定当前显示文本(`FinalizeExactCompositionString`)。
    Finalize { session: u64 },
    /// 宿主自绘候选时移动高亮(不提交)。
    SelectIndex { session: u64, index: usize },
    /// 候选窗滚轮翻页:`delta` 为 ±1。
    Page { session: u64, delta: i32 },
    /// 宿主经 TSF `BeginUIElement`/`Show` 接管了候选绘制;Server 收起自己的窗口。
    UiMode { session: u64, host_draws: bool },
    /// 切候选窗固定条/展开网格(Tab 键与条尾 ⌄ 共用;同样编在尾部)。
    Expand { session: u64 },
    /// 固定条按内容自适应条数;UI 量出放得下几条就设几条(1..=9)。
    SetPageSize { session: u64, size: usize },
    /// 通用扩展请求:`id` 是扩展(命令方法里是完整命令 id),`method`
    /// 由宿主分派。宿主提供 `commands.list`(已加载命令的标题表)与
    /// `command.run`(外部启动器触发扩展命令,CLI `lueying ext run` 走这条)。
    Ext { id: String, method: String },
    /// 会话下线。
    Goodbye { session: u64 },
    /// 拖动棋盘滚动条:直接定位到绝对候选序号(编在尾部,旧报文序号不变)。
    ScrollTo { session: u64, offset: usize },
    /// 候选窗右键置顶(全局候选序号):展开棋盘里页外行也能直达;
    /// `Pin` 只有页内槽位,按不到它。
    PinIndex { session: u64, gidx: usize },
    /// 候选窗右键降权(全局候选序号),与 `PinIndex` 配对。
    DemoteIndex { session: u64, gidx: usize },
}

/// 回落宿主 → 常驻服务的窗口消息:宿主线程当前选中的输入法是否为本产品。
/// AppContainer 宿主连不上服务管道,UIPI 过滤后改用这条轻量通道。
/// `wparam` = active(0/1),`lparam` = 宿主进程 id。
pub const FALLBACK_ACTIVE_MESSAGE: u32 = 0x8000 + 0x4C59;

/// 请求的特权层级。管道 ACL 必须放行低完整性宿主(UWP 打字所需),分级
/// 由服务端在处理前按客户端身份校验;键入流永不设限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privilege {
    /// 打字流:任何管道客户端都可发,低完整性宿主靠它打出中文。
    Host,
    /// 只读引擎状态:拒绝 AppContainer 客户端。
    Read,
    /// 改配置/词库/服务生命周期:拒绝 AppContainer,且只认本产品的工具进程。
    Manage,
}

/// [`Privilege::Manage`] 允许的客户端映像名(不带目录:安装器可从任意位置
/// 运行,CLI 在开发期从 target 目录运行)。AppContainer 拦截才是主闸门,
/// 名单挡的是误用与沙箱逃逸,不指望同名进程防住同用户攻击者。
pub const MANAGE_CLIENTS: &[&str] = &["lueying-settings.exe", "lueying.exe", "lueying-user.exe"];

impl Request {
    /// 变体名;慢请求日志与诊断用。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "Hello",
            Self::Key { .. } => "Key",
            Self::Sync { .. } => "Sync",
            Self::Context { .. } => "Context",
            Self::SetMode { .. } => "SetMode",
            Self::ToggleMode { .. } => "ToggleMode",
            Self::ToggleFullwidth { .. } => "ToggleFullwidth",
            Self::SetFullwidth { .. } => "SetFullwidth",
            Self::ReloadConfig => "ReloadConfig",
            Self::TogglePunct => "TogglePunct",
            Self::ExportUser => "ExportUser",
            Self::ImportUser { .. } => "ImportUser",
            Self::FuzzyStats => "FuzzyStats",
            Self::Status => "Status",
            Self::Shutdown => "Shutdown",
            Self::Focus { .. } => "Focus",
            Self::CompositionTerminated { .. } => "CompositionTerminated",
            Self::Caret { .. } => "Caret",
            Self::Pick { .. } => "Pick",
            Self::Pin { .. } => "Pin",
            Self::Demote { .. } => "Demote",
            Self::PickIndex { .. } => "PickIndex",
            Self::Finalize { .. } => "Finalize",
            Self::SelectIndex { .. } => "SelectIndex",
            Self::Page { .. } => "Page",
            Self::UiMode { .. } => "UiMode",
            Self::Expand { .. } => "Expand",
            Self::SetPageSize { .. } => "SetPageSize",
            Self::Ext { .. } => "Ext",
            Self::Goodbye { .. } => "Goodbye",
            Self::ScrollTo { .. } => "ScrollTo",
            Self::PinIndex { .. } => "PinIndex",
            Self::DemoteIndex { .. } => "DemoteIndex",
        }
    }

    /// 请求的特权层级。`TogglePunct` 等是用户按键,都归 [`Privilege::Host`]。
    pub fn privilege(&self) -> Privilege {
        match self {
            Request::Status => Privilege::Read,
            Request::ReloadConfig
            | Request::ExportUser
            | Request::ImportUser { .. }
            | Request::FuzzyStats
            | Request::Shutdown
            | Request::Ext { .. } => Privilege::Manage,
            _ => Privilege::Host,
        }
    }
}

/// Server → DLL。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Reply {
    /// 要写进文档的上屏文本(按序)。
    pub commits: Vec<String>,
    /// 组合内联文本(空 = 无组合)。
    pub preedit: String,
    /// 当前是否中文模式(语言栏指示用)。
    pub chinese: bool,
    /// 当前是否全角模式(语言栏/模式徽标用)。
    #[serde(default)]
    pub fullwidth: bool,
    /// 键应直通给应用。
    pub passthrough: bool,
    /// 模糊组统计(仅设置窗的 `FuzzyStats` 应答使用)。
    #[serde(default)]
    pub groups: Vec<(String, u32)>,
    /// 用户词库文本(仅 `ExportUser` 应答使用)。
    #[serde(default)]
    pub user: String,
    /// 用户词库条数(仅 `ImportUser` 应答使用;词库有上限,导入后看这个数)。
    #[serde(default)]
    pub user_entries: usize,
    /// 引擎资源状态(仅 `Status` 应答使用)。
    #[serde(default)]
    pub status: Option<EngineStatus>,
    /// 全部候选(按页切片由 `page`/`page_size` 决定),供 TSF 的
    /// `ITfCandidateListUIElement` 回答宿主与读屏软件。
    #[serde(default)]
    pub candidates: Vec<String>,
    /// 当前页号与每页候选数(候选 UI 元素的分页信息)。
    #[serde(default)]
    pub page: usize,
    #[serde(default)]
    pub page_size: usize,
    /// 全局候选序号中的高亮项。
    #[serde(default)]
    pub highlight: usize,
    /// 通用扩展请求的应答(仅 `Ext` 使用)。
    #[serde(default)]
    pub ext: Option<ExtReply>,
}

/// 通用扩展请求的结果:成功带值,失败带人话原因。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtReply {
    pub ok: bool,
    #[serde(default, with = "value_as_json")]
    pub value: Value,
    #[serde(default)]
    pub error: String,
}

/// 单阶段重排延迟分布;百分位按固定桶上界给出,count 为 0 时全为 0。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerankLatency {
    pub count: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub mean_us: u64,
}

/// 引擎资源加载状态;设置窗展示与诊断导出用。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct EngineStatus {
    /// 主词典词条数;`builtin` 来源时是内置迷你词库的词条数。
    pub dict_words: usize,
    /// 主词典来源为 pyd4 或 builtin。
    pub dict_source: String,
    /// 搭配表(`collocation.bin`)是否已加载。
    pub gram: bool,
    /// 一体化重排模型是否已加载。
    pub rerank_loaded: bool,
    /// 按键重排耗时。
    pub rerank_latency: RerankLatency,
    /// 常驻服务版本。
    pub server_version: String,
}

/// 会话快照(Server 内部与候选窗渲染共用)。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionView {
    /// 组合的原始拼音(含用户输入的隔音符),候选窗首行显示它。
    pub raw: String,
    /// 内联拼音原文(空 = 无组合),TSF 把它写进文档组句。
    pub preedit: String,
    /// 候选窗当前是不是展开网格。
    pub expanded: bool,
    pub candidates: Vec<String>,
    /// 与 `candidates` 一一对应的注音提示;空串表示不显示。
    pub hints: Vec<String>,
    pub page: usize,
    pub page_size: usize,
    pub highlight: usize,
    /// 展开棋盘的滚动起点(绝对候选序号);收起时为 0。
    pub grid_scroll: usize,
    pub chinese: bool,
    pub fullwidth: bool,
    /// 停顿重排换过首选的次数;候选窗据此做一次轻微提示。
    pub promotions: u32,
    pub caret: Option<(i32, i32, i32, i32)>,
    pub host: String,
}

#[cfg(test)]
mod pipe_tests {
    use super::{PIPE_NAME, pipe_name_for_suffix};

    #[test]
    fn suffix_keeps_ascii_alphanumerics_only() {
        assert_eq!(
            pipe_name_for_suffix("a-b/c_12"),
            format!("{PIPE_NAME}.tabc12")
        );
    }

    #[test]
    fn empty_suffix_falls_back_to_default_name() {
        let fallback = pipe_name_for_suffix("---");
        assert!(fallback.starts_with(PIPE_NAME));
        assert!(!fallback.contains(".t"));
    }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod frame_tests;
