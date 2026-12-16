//! TSF DLL 与 Server 进程间的协议。传输为命名管道上的长度前缀 postcard 帧
//! (4 字节小端长度 + 编码体,请求-应答串行);帧上限与坏对端防护见 [`MAX_FRAME`]。

use std::io::Read;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(windows)]
mod spawn;
#[cfg(windows)]
pub use spawn::{spawn_detached, spawn_detached_args};
pub mod v3;
pub mod v4;
pub mod version;

/// 当前协议版本。管道名与上下文元信息都带版本号。
pub const PROTOCOL_VERSION: u32 = 5;
/// 过渡期兼容的 v4 协议版本。
pub const V4_PROTOCOL_VERSION: u32 = 4;
/// 过渡期兼容的 v3 协议版本。
pub const LEGACY_PROTOCOL_VERSION: u32 = 3;
/// v5 管道名(版本号入名,协议不兼容时换版本号)。
pub const PIPE_NAME: &str = r"\\.\pipe\lueying-v5";
/// v4 兼容监听器使用的旧管道名。新 DLL 只连 v5,不会把 v5 数据写进这里。
pub const PIPE_NAME_V4: &str = r"\\.\pipe\lueying-v4";
/// v3 兼容监听器使用的旧管道名。新 DLL 只连 v5,不会把 v5 数据写进这里。
pub const PIPE_NAME_V3: &str = r"\\.\pipe\lueying-v3";

/// 带每用户、每会话后缀的 v5 管道名:用户名哈希 + 登录会话号入名。
///
/// 只按用户区分时,RDP/快速用户切换下同一用户的两个会话会连到同一个
/// Server,候选窗可能出现在另一个桌面。会话号由系统分配,两端在同一
/// 会话里得到同一个名字。
///
/// `LUEYING_PIPE_SUFFIX` 只给自动化测试隔离用,避免连到本机已安装的服务。
pub fn pipe_name() -> String {
    pipe_name_with(PIPE_NAME)
}

/// v4 兼容监听器的管道名。后缀规则与 v5 完全一致。
pub fn pipe_name_v4() -> String {
    pipe_name_with(PIPE_NAME_V4)
}

/// 过渡期 v3 兼容监听器的管道名。后缀规则与 v5 完全一致。
pub fn pipe_name_v3() -> String {
    pipe_name_with(PIPE_NAME_V3)
}

fn pipe_name_with(base: &str) -> String {
    if let Ok(suffix) = std::env::var("LUEYING_PIPE_SUFFIX") {
        let cleaned = clean_suffix(&suffix);
        if !cleaned.is_empty() {
            return format!("{base}.t{cleaned}");
        }
    }
    default_pipe_name(base)
}

/// 显式给出测试后缀的管道名。
///
/// 安装 E2E 里子进程从 `LUEYING_PIPE_SUFFIX` 得到后缀,父进程没有这个
/// 环境变量;父进程要等同一根管道,不能自己再算一遍默认名。清洗规则与
/// [`pipe_name`] 保持一致。
pub fn pipe_name_for_suffix(suffix: &str) -> String {
    pipe_name_for(base_with_suffix(PIPE_NAME, suffix))
}

/// 显式给出测试后缀的 v4 管道名。
pub fn pipe_name_v4_for_suffix(suffix: &str) -> String {
    pipe_name_for(base_with_suffix(PIPE_NAME_V4, suffix))
}

/// 显式给出测试后缀的 v3 管道名。
pub fn pipe_name_v3_for_suffix(suffix: &str) -> String {
    pipe_name_for(base_with_suffix(PIPE_NAME_V3, suffix))
}

fn base_with_suffix(base: &str, suffix: &str) -> String {
    let cleaned = clean_suffix(suffix);
    if cleaned.is_empty() {
        base.to_string()
    } else {
        format!("{base}.t{cleaned}")
    }
}

fn pipe_name_for(base: String) -> String {
    if base.ends_with(|c: char| c.is_ascii_alphanumeric()) {
        return base;
    }
    default_pipe_name(PIPE_NAME)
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
fn default_pipe_name(base: &str) -> String {
    let user = match std::env::var("USERNAME") {
        Ok(user) if !user.is_empty() => {
            let hash = user
                .bytes()
                .fold(5381u64, |h, b| h.wrapping_mul(33).wrapping_add(b as u64));
            format!(".u{hash:x}")
        }
        _ => String::new(),
    };
    format!("{base}{user}.s{}", current_session())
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

/// 线上的单侧正文。`Unknown` 与 `Known("")` 严格区分。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum ContextText {
    /// 这一侧无法取得。
    #[default]
    Unknown,
    /// 已取得;空串表示确认该侧为空。
    Known(String),
}

impl ContextText {
    /// 用可选的采集结果构造:`Some` 是确认结果,`None` 是未知。
    pub fn from_known(text: Option<impl Into<String>>) -> Self {
        text.map_or(Self::Unknown, |text| Self::Known(text.into()))
    }

    pub fn is_known(&self) -> bool {
        matches!(self, Self::Known(_))
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Known(text) => Some(text),
        }
    }
}

/// v5 的三态隐私状态。
///
/// v3/v4 只有布尔 `private`;转换时 `true → Private`、`false → Normal`,
/// 不会凭空产生 `Unknown`。`Unknown` 是本端确实无法判断,按禁采处理。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum WirePrivacyState {
    /// 当前输入范围无法判断是否私密。
    #[default]
    Unknown,
    /// 已确认是普通输入范围。
    Normal,
    /// 已确认是密码/隐私字段。
    Private,
}

impl WirePrivacyState {
    /// 线上用与布尔位不重叠的标签:v4 的 `false/true`(0/1)在 v5 解码器里
    /// 直接报错,v5 标签在 v4 布尔解码器里也越界。版本隔离不靠调用方自觉。
    const WIRE_UNKNOWN: u8 = 0xA1;
    const WIRE_NORMAL: u8 = 0xA2;
    const WIRE_PRIVATE: u8 = 0xA3;

    const fn wire_tag(self) -> u8 {
        match self {
            Self::Unknown => Self::WIRE_UNKNOWN,
            Self::Normal => Self::WIRE_NORMAL,
            Self::Private => Self::WIRE_PRIVATE,
        }
    }

    const fn from_wire_tag(tag: u8) -> Option<Self> {
        match tag {
            Self::WIRE_UNKNOWN => Some(Self::Unknown),
            Self::WIRE_NORMAL => Some(Self::Normal),
            Self::WIRE_PRIVATE => Some(Self::Private),
            _ => None,
        }
    }

    /// 未知标签必须失败关闭,不能当成 `Unknown` 或 `Normal` 继续跑。
    fn deserialize_wire<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let tag = u8::deserialize(deserializer)?;
        Self::from_wire_tag(tag)
            .ok_or_else(|| <D::Error as serde::de::Error>::custom("未知的 v5 隐私状态标签"))
    }

    fn serialize_wire<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.wire_tag())
    }
}

impl Serialize for WirePrivacyState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize_wire(serializer)
    }
}

impl<'de> Deserialize<'de> for WirePrivacyState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize_wire(deserializer)
    }
}

impl WirePrivacyState {
    /// v3/v4 布尔位到 v5 三态的映射:旧协议没有 `Unknown`。
    pub const fn from_legacy_private(private: bool) -> Self {
        if private { Self::Private } else { Self::Normal }
    }

    pub const fn is_private(self) -> bool {
        matches!(self, Self::Private)
    }

    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
    }
}

impl From<bool> for WirePrivacyState {
    fn from(private: bool) -> Self {
        Self::from_legacy_private(private)
    }
}

/// v5 上下文报文:双侧正文 + 锚点/版本/三态隐私。
///
/// 协议层不依赖 Core 或 ranking 的内部结构;Server 在边界转换成
/// `SurroundingContext`。`fallback_left/right` 只表示该侧缺文本、可交给 UIA 补读,
/// 不代表 TSF 读到了空字符串。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ContextPayload {
    pub left: ContextText,
    pub right: ContextText,

    pub privacy: WirePrivacyState,
    pub hwnd: u64,

    /// 焦点代次。
    pub epoch: u64,
    /// 同一代次内的采集序号。
    pub sequence: u64,
    /// 宿主锚点版本(光标/选区变化)。
    pub anchor_revision: u64,

    pub fallback_left: bool,
    pub fallback_right: bool,

    /// 宿主当前选区是否**非空**(规格 5.8 的编辑意图证据)。
    ///
    /// 只传一个布尔位,**绝不传**被选中的正文:被替换的选区文本在上屏后不再
    /// 存在,不能当作仍然存在的右文。`false` 也是「未探测/读取失败」的保守值。
    ///
    /// `#[serde(default)]` 让缺少该字段的旧版 v3/v4/v5 报文负载无损解码
    /// (旧v3/v4 转换路径与自描述 fixture 都按 `false` 处理)。
    #[serde(default)]
    pub selection_non_empty: bool,
}

impl ContextPayload {
    /// 兼容旧调用点的布尔判断;`Unknown` 与 `Private` 都按受限处理。
    pub const fn is_private(&self) -> bool {
        !matches!(self.privacy, WirePrivacyState::Normal)
    }

    /// 右文是否真的可以作为候选之后的正文参与评分。
    ///
    /// 选区替换时右文仅指选区之后的真实正文;被替换的选区正文从不入包,
    /// 所以这里只看 `right` 本身。
    pub fn has_right_text(&self) -> bool {
        matches!(&self.right, ContextText::Known(text) if !text.is_empty())
    }
}

/// 提交身份在管道上的稳定无符号表示。
///
/// 与 Core/记忆层的 `CommitId { instance, counter }` 字段一一对应;
/// 协议 crate 不依赖引擎,所以在这里冻结独立的 wire 类型。
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct WireCommitId {
    pub instance: u64,
    pub counter: u64,
}

impl WireCommitId {
    /// 尚未分配真实身份;只用于 T04 兼容路径与测试。
    pub const UNASSIGNED: Self = Self {
        instance: 0,
        counter: 0,
    };

    pub const fn is_assigned(self) -> bool {
        self.instance != 0 && self.counter != 0
    }
}

impl From<(u64, u64)> for WireCommitId {
    fn from((instance, counter): (u64, u64)) -> Self {
        Self { instance, counter }
    }
}

/// 应答里一段上屏文本的边界与身份。
///
/// `text` 与应答的 `commits[i]` 逐项一致;`utf16_len` 是 `text.encode_utf16()`
/// 的长度,供宿主校验实际写入范围;`ordinal` 是本应答内的 0 基顺序号。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommitPart {
    pub commit_id: WireCommitId,
    pub text: String,
    pub utf16_len: u32,
    pub ordinal: u32,
}

impl CommitPart {
    /// 按文本长度计算 `utf16_len` 并登记一段提交。
    pub fn new(commit_id: WireCommitId, text: impl Into<String>, ordinal: u32) -> Self {
        let text = text.into();
        let utf16_len = u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX);
        Self {
            commit_id,
            text,
            utf16_len,
            ordinal,
        }
    }

    /// 尚无真实身份时的片段;T05 接入真实 `DoEditSession` 后替换。
    pub fn unassigned(text: impl Into<String>, ordinal: u32) -> Self {
        Self::new(WireCommitId::UNASSIGNED, text, ordinal)
    }
}

/// 宿主对一次物理写回的细分证明。绝不携带正文、文档内容或原始拼音。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum WireWriteProof {
    /// 编辑会话整体成功,文本范围与提交片段精确对应。
    Applied,
    /// 同批整体写入成功,但只有部分片段能精确映射。
    AppliedPartial,
    /// 正文写入成功,但 `EndComposition` 失败。
    EndCompositionFailed,
    /// 写入失败。
    Failed,
    /// 编辑会话被取消。
    Cancelled,
    /// 实际写入范围不确定,或文本被宿主改写。
    Ambiguous,
    /// 旧上下文/过期 guard,证明失效。
    Stale,
}

/// 出站提交批次的身份。TSF 原样带回 [`CommitAckBatch`],Server 据此校验
/// 会话实例、焦点代次与批次顺序。只含标量,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CommitBatchMeta {
    pub session: u64,
    pub incarnation: u64,
    pub focus_epoch: u64,
    pub batch_id: u64,
}

/// 一批写回证明。`outcomes` 只含身份与状态,不含任何文本。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommitAckBatch {
    pub session: u64,
    pub incarnation: u64,
    pub focus_epoch: u64,
    pub batch_id: u64,
    pub outcomes: Vec<(WireCommitId, WireWriteProof)>,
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
    /// v5 双侧上下文:左右正文分别携带,附锚点、序号与三态隐私状态。
    /// 旧 v3/v4 客户端由独立兼容监听器解码后转换成这条请求。
    Context {
        session: u64,
        payload: ContextPayload,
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
    /// 带发布版本的槽位点选。发布版本过期时不执行错误候选、不写学习记录。
    PickAt {
        session: u64,
        slot: usize,
        publication_revision: u64,
    },
    PinAt {
        session: u64,
        slot: usize,
        publication_revision: u64,
    },
    DemoteAt {
        session: u64,
        slot: usize,
        publication_revision: u64,
    },
    PickIndexAt {
        session: u64,
        index: usize,
        publication_revision: u64,
    },
    PinIndexAt {
        session: u64,
        gidx: usize,
        publication_revision: u64,
    },
    DemoteIndexAt {
        session: u64,
        gidx: usize,
        publication_revision: u64,
    },
    /// v5 宿主写回证明批次。只含提交身份与状态,不含正文;
    /// 编排与学习事务在 Server 侧(T05),这里先安全应答。
    CommitAck(CommitAckBatch),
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
            Self::PickAt { .. } => "PickAt",
            Self::PinAt { .. } => "PinAt",
            Self::DemoteAt { .. } => "DemoteAt",
            Self::PickIndexAt { .. } => "PickIndexAt",
            Self::PinIndexAt { .. } => "PinIndexAt",
            Self::DemoteIndexAt { .. } => "DemoteIndexAt",
            Self::CommitAck(_) => "CommitAck",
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
    /// 与 `commits` 逐项对齐的片段身份/边界;旧路径暂时是未分配身份。
    /// v3/v4 应答不写这个字段,只有 v5 连接看得到。
    #[serde(default)]
    pub commit_parts: Vec<CommitPart>,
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
    /// 这份候选名单的发布版本;带版本的点选在过期时不得落地。
    #[serde(default)]
    pub publication_revision: u64,
    /// 本应答里 `commit_parts` 所属的出站提交批次;没有可确认片段时为 `None`。
    /// TSF 写回后原样带回,Server 据此校验会话实例与焦点代次。
    #[serde(default)]
    pub commit_batch: Option<CommitBatchMeta>,
    /// 通用扩展请求的应答(仅 `Ext` 使用)。
    #[serde(default)]
    pub ext: Option<ExtReply>,
}

impl Reply {
    /// 逐片段顺序拼接上屏文本(等价于旧 `commits.concat()`)。
    pub fn concat_commits(&self) -> String {
        self.commits.concat()
    }

    /// 让 `commit_parts` 与 `commits` 逐项对齐。
    ///
    /// 已对齐且前缀文本一致时原样保留既有身份与 `ordinal`;缺失的片段用
    /// 未分配身份补齐,`ordinal` 从最后一段继续递增;多余的片段丢弃。
    /// 只动元数据,不改 `commits` 本身。
    pub fn align_commit_parts(&mut self) {
        let keep = self
            .commit_parts
            .iter()
            .zip(&self.commits)
            .take_while(|(part, text)| part.text == **text)
            .count();
        self.commit_parts.truncate(keep);
        let mut next = self
            .commit_parts
            .last()
            .map_or(0, |part| part.ordinal.saturating_add(1));
        for text in &self.commits[keep..] {
            self.commit_parts
                .push(CommitPart::unassigned(text.clone(), next));
            next = next.saturating_add(1);
        }
    }

    /// 把一份队列应答的片段接到本应答前面,并保持与 `commits` 对齐。
    pub fn merge_carried(&mut self, mut carried: Reply) {
        // 两边先各自补齐,合并后的前缀文本才与片段一一对应;否则一边缺
        // 元数据时会在合并后整体重建,丢掉另一边已有的真实身份。
        carried.align_commit_parts();
        self.align_commit_parts();
        let mut parts = carried.commit_parts;
        parts.append(&mut self.commit_parts);
        let mut commits = carried.commits;
        commits.append(&mut self.commits);
        self.commits = commits;
        self.commit_parts = parts;
        // 合并后片段集合已变,旧的批次身份不再覆盖整份应答;由 Server
        // 在发送前重新绑定(重复调用是幂等的)。
        self.commit_batch = None;
        self.align_commit_parts();
    }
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
    /// 同步重排的请求、跳过、超时与应用计数。
    #[serde(default)]
    pub ranking: RankingStatus,
    /// 常驻服务版本。
    pub server_version: String,
}

/// 同步重排的累计计数。生产默认只保存聚合数字,不记录候选文字或用户上下文。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankingStatus {
    /// 进入同步重排入口的请求数。
    pub requests: u64,
    /// 通过组合态与视图门控、可以提交重排的请求数。
    pub eligible: u64,
    /// 实际提交给推理线程的请求数。
    pub submitted: u64,
    /// 推理线程在截止时间前返回结果的请求数。
    pub completed: u64,
    /// 结果通过版本门控并落到候选表的请求数。
    pub applied: u64,
    /// 超过 12ms 截止时间的同步重排次数(含排队耗尽预算)。
    pub timeouts: u64,
    /// 新任务替换了尚未执行的旧任务的次数。
    pub queue_replaced: u64,
    /// 私密输入或私密字段跳过的次数。
    pub skipped_private: u64,
    /// 候选窗展开、翻页、高亮或固定候选导致交互中跳过的次数。
    pub skipped_expanded: u64,
    /// 请求进入时已经耗尽同步预算的次数。
    pub skipped_budget: u64,
    /// 结果晚到、版本已经变化而丢弃的次数。
    pub stale_results: u64,
    /// 收到确认非空右侧正文的次数。
    pub right_context_available: u64,
    /// 右侧正文实际参与基础排序的次数(没有神经模型也计数)。
    pub right_context_used: u64,
    /// 条件模型 `conditional.bin` 的加载状态:loaded / missing / corrupt。
    #[serde(default)]
    pub conditional_status: String,
    /// 已加载条件模型的内容修订(FNV-1a);未加载时为零。
    #[serde(default)]
    pub conditional_revision: u64,
    /// 条件索引 `conditional.lyci` 的加载状态:loaded / missing / corrupt。
    #[serde(default)]
    pub conditional_index: String,
    /// 实际生效的主词典来源:pyd4 / tsv / builtin。
    pub dict_source: String,
    /// 当前降级等级:full / no_neural / no_conditional / dictionary_only / emergency。
    pub degraded_level: String,
    /// 实际资产组合名:full / no_gram / no_rerank / dictionary_only / emergency。
    pub asset_bundle: String,
    /// 个人词库与长期记忆的可用性:available / degraded_read_only / unavailable。
    ///
    /// 与公共资产降级完全解耦:主词典或模型故障时这里仍是 `available`。
    #[serde(default)]
    pub memory_availability: String,
    /// 正式资产清单 `assets-manifest.json` 的校验状态:
    /// missing(旧包)/ verified / degraded / corrupt。
    #[serde(default)]
    pub assets_manifest_status: String,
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
    /// 候选名单发布版本;按槽位/全局序号的操作必须附带它。
    pub publication_revision: u64,
    /// 与 `candidates` 对齐的候选 ID;跨版本引用必须重新解析。
    pub candidate_ids: Vec<u32>,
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
mod status_tests {
    use super::{EngineStatus, RankingStatus};

    #[test]
    fn an_old_status_payload_without_ranking_still_decodes() {
        let old = r#"{
            "dict_words": 123,
            "dict_source": "pyd4",
            "gram": true,
            "rerank_loaded": true,
            "rerank_latency": {"count": 0, "p50_us": 0, "p95_us": 0, "p99_us": 0, "max_us": 0, "mean_us": 0},
            "server_version": "0.1.0"
        }"#;
        let status: EngineStatus = serde_json::from_str(old).expect("old payload");
        assert_eq!(status.dict_words, 123);
        assert_eq!(status.dict_source, "pyd4");
        assert_eq!(status.ranking, RankingStatus::default());
        assert_eq!(status.ranking.timeouts, 0);
        assert_eq!(status.ranking.applied, 0);
    }

    #[test]
    fn ranking_counters_round_trip_without_text() {
        let status = RankingStatus {
            requests: 10,
            submitted: 8,
            applied: 7,
            timeouts: 1,
            skipped_private: 1,
            skipped_expanded: 1,
            degraded_level: "full".into(),
            asset_bundle: "full".into(),
            ..RankingStatus::default()
        };
        let text = serde_json::to_string(&status).expect("encode");
        assert!(!text.contains("候选"));
        let back: RankingStatus = serde_json::from_str(&text).expect("decode");
        assert_eq!(back, status);
    }

    /// 新增条件模型字段必须可缺省:旧版 payload 仍能完整解码。
    #[test]
    fn an_old_ranking_payload_without_conditional_fields_still_decodes() {
        let mut value = serde_json::to_value(RankingStatus::default()).expect("encode");
        let object = value.as_object_mut().expect("object");
        for key in [
            "conditional_status",
            "conditional_revision",
            "conditional_index",
        ] {
            assert!(object.remove(key).is_some(), "{key} 应在新版序列化里出现");
        }
        let status: RankingStatus = serde_json::from_value(value).expect("old payload");
        assert_eq!(status, RankingStatus::default());
        assert_eq!(status.conditional_status, "");
        assert_eq!(status.conditional_revision, 0);
        assert_eq!(status.conditional_index, "");
    }

    /// 旧版 Server 的 payload 没有资产清单与记忆可用性字段,必须无损解码。
    #[test]
    fn an_old_ranking_payload_without_asset_fields_still_decodes() {
        let mut value = serde_json::to_value(RankingStatus::default()).expect("encode");
        let object = value.as_object_mut().expect("object");
        for key in ["memory_availability", "assets_manifest_status"] {
            assert!(object.remove(key).is_some(), "{key} 应在新版序列化里出现");
        }
        let status: RankingStatus = serde_json::from_value(value).expect("old payload");
        assert_eq!(status, RankingStatus::default());
        assert_eq!(status.memory_availability, "");
        assert_eq!(status.assets_manifest_status, "");
    }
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

#[cfg(test)]
#[path = "compat_tests.rs"]
mod compat_tests;
