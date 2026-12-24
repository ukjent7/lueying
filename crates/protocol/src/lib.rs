//! TSF DLL 与 Server 进程间的协议。传输为命名管道上的长度前缀 postcard 帧
//! (4 字节小端长度 + 编码体,请求-应答串行);帧上限与坏对端防护见 [`MAX_FRAME`]。

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[cfg(windows)]
mod spawn;
#[cfg(windows)]
pub use spawn::{spawn_detached, spawn_detached_args};
pub mod client;
pub mod version;

/// 当前协议版本。管道名与上下文元信息都带版本号。
///
/// v6 是独立线协议,不改这个常量,也不改 v5 的管道名与结构;
/// 见 [`V6_PROTOCOL_VERSION`]、[`PIPE_NAME_V6`] 与 [`V6Request`]。
pub const PROTOCOL_VERSION: u32 = 5;
/// 独立 v6 线协议版本号。只有显式使用 v6 入口的调用方才会看到它。
pub const V6_PROTOCOL_VERSION: u32 = 6;
/// v5 管道名(版本号入名,协议不兼容时换版本号)。
pub const PIPE_NAME: &str = r"\\.\pipe\lueying-v5";
/// 独立 v6 管道名。v5 与 v6 的帧结构完全不同,不共享监听器。
pub const PIPE_NAME_V6: &str = r"\\.\pipe\lueying-v6";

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
    base_with_suffix(PIPE_NAME, suffix)
}

/// v6 独立监听器的管道名。后缀规则与 v5 完全一致。
pub fn pipe_name_v6() -> String {
    pipe_name_with(PIPE_NAME_V6)
}

/// 显式给出测试后缀的 v6 管道名。
pub fn pipe_name_v6_for_suffix(suffix: &str) -> String {
    base_with_suffix(PIPE_NAME_V6, suffix)
}

fn base_with_suffix(base: &str, suffix: &str) -> String {
    let cleaned = clean_suffix(suffix);
    if cleaned.is_empty() {
        default_pipe_name(base)
    } else {
        format!("{base}.t{cleaned}")
    }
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

/// 输入范围隐私。v6 的只读状态只能在协商 CONTEXT_READ 后使用。
///
/// Unknown 只允许无上文的基础输入，禁止采集、个人投影、学习、扩展和回包缓存。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum WirePrivacyState {
    /// 当前输入范围无法判断是否私密。
    #[default]
    Unknown,
    /// 已确认是普通输入范围。
    Normal,
    /// 已独立核实的非密码编辑框，仅供当前组句，不开放个人数据与学习。
    ContextOnly,
    /// 已确认是密码/隐私字段。
    Private,
}

impl WirePrivacyState {
    /// 线上用与布尔位不重叠的标签:未知标签直接报错。
    /// 版本隔离不靠调用方自觉。
    const WIRE_UNKNOWN: u8 = 0xA1;
    const WIRE_NORMAL: u8 = 0xA2;
    const WIRE_PRIVATE: u8 = 0xA3;
    const WIRE_CONTEXT_ONLY: u8 = 0xA4;

    const fn wire_tag(self) -> u8 {
        match self {
            Self::Unknown => Self::WIRE_UNKNOWN,
            Self::Normal => Self::WIRE_NORMAL,
            Self::ContextOnly => Self::WIRE_CONTEXT_ONLY,
            Self::Private => Self::WIRE_PRIVATE,
        }
    }

    const fn from_wire_tag(tag: u8) -> Option<Self> {
        match tag {
            Self::WIRE_UNKNOWN => Some(Self::Unknown),
            Self::WIRE_NORMAL => Some(Self::Normal),
            Self::WIRE_CONTEXT_ONLY => Some(Self::ContextOnly),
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
    /// 范围判定独立于 BASIC_INPUT、焦点与编辑会话校验。
    pub const fn allows_composition(self) -> bool {
        !self.is_private()
    }

    /// 单次左文上限（UTF-16 单元）。TSF 在读取前和 Server 在接收时分别执行。
    pub const fn left_limit(self) -> Option<usize> {
        match self {
            Self::Normal => Some(128),
            Self::ContextOnly => Some(16),
            Self::Private | Self::Unknown => None,
        }
    }

    pub const fn is_private(self) -> bool {
        matches!(self, Self::Private)
    }

    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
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
    /// #[serde(default)] 让缺少该字段的旧版 v5 报文负载无损解码
    /// (旧负载按 false 处理)。
    #[serde(default)]
    pub selection_non_empty: bool,
}

impl ContextPayload {
    pub fn carries_host_data(&self) -> bool {
        self.left.is_known()
            || self.right.is_known()
            || self.fallback_left
            || self.fallback_right
            || self.selection_non_empty
            || self.hwnd != 0
    }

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

/// 一条连接/会话被服务端授予的能力位。
///
/// 基础输入与个人读写、管理是**彼此独立**的授权:低完整性宿主、
/// AppContainer 可单独申请会话左文，旧协议仅基础输入。不能借
/// 「能打字」推出「能读写个人证据」或「能管理」。[`Self::MANAGE`] 只在
/// 连接身份、映像名与安装目录都通过校验后由服务端单独加上,不由版本协商
/// 自动授予。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CapabilitySet {
    bits: u32,
}

impl CapabilitySet {
    /// 空集。默认值就是空集,fail-closed。
    pub const NONE: Self = Self { bits: 0 };
    /// 安全基础打字:按键、组合、光标与中性应答。
    pub const BASIC_INPUT: Self = Self { bits: 1 << 0 };
    /// 读取个人证据:个人词库与长期记忆快照。
    pub const PERSONAL_READ: Self = Self { bits: 1 << 1 };
    /// 写入个人证据:学习、候选确认与长期记忆入队。
    pub const PERSONAL_WRITE: Self = Self { bits: 1 << 2 };
    /// 改配置、词库与服务生命周期。
    pub const MANAGE: Self = Self { bits: 1 << 3 };
    /// v6 当前焦点的临时左文，独立于个人读写和管理。
    pub const CONTEXT_READ: Self = Self { bits: 1 << 4 };
    /// 服务进程内部(UI 线程、单测)的完全信任位。**不发给管道对端**。
    pub const SERVER_INTERNAL: Self = Self {
        bits: Self::BASIC_INPUT.bits
            | Self::PERSONAL_READ.bits
            | Self::PERSONAL_WRITE.bits
            | Self::CONTEXT_READ.bits
            | Self::MANAGE.bits,
    };

    /// 原始位;serde 与诊断用。
    pub const fn bits(self) -> u32 {
        self.bits
    }

    /// 从原始位构造;未定义的位一律拒绝,不能悄悄降成已知子集。
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::SERVER_INTERNAL.bits == 0 {
            Some(Self { bits })
        } else {
            None
        }
    }

    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    /// `self` 是否包含 `required` 的全部位。
    pub const fn contains(self, required: Self) -> bool {
        self.bits & required.bits == required.bits
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            bits: self.bits | other.bits,
        }
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self {
            bits: self.bits & other.bits,
        }
    }

    pub const fn without(self, other: Self) -> Self {
        Self {
            bits: self.bits & !other.bits,
        }
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.bits & other.bits != 0
    }
}

/// 服务端签发的连接/会话票据。
///
/// 票据只由服务端在已验证的连接上签发并保存在会话里;客户端报文不携带它,
/// 因此不存在客户端自签、升级能力位的入口。所有字段都是单调代次或当前
/// 请求/页面身份:旧代、旧连接、旧隐私代次与旧动作版本不能借票据复活。
///
/// 低于当前版本的旧协议协商时 ConnectionTicket::issued_for_wire 会把
/// 能力位压到 CapabilitySet::BASIC_INPUT,不授予学习与管理权限。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ConnectionTicket {
    /// 会话号。
    pub session_id: u64,
    /// 会话实例代次;重连换新号后旧票据立即失效。
    pub instance_gen: u64,
    /// 会话内单调请求序号;重放或跨代续用会失败。
    pub request_seq: u64,
    /// 当前候选页号(仅作身份记录;翻页允许回退)。
    pub page_id: u64,
    /// 动作/发布版本;必须单调不退。
    pub action_version: u64,
    /// 隐私代次;必须单调不退。
    pub privacy_gen: u64,
    /// 本次连接实际获授的能力位。
    pub capability_mask: CapabilitySet,
}

/// 票据校验失败原因;每一种都对应一个 fail-closed 分支。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TicketRejection {
    /// 票据从未签发(会话号或实例代次为 0)。
    Unissued,
    /// 会话号不一致。
    SessionMismatch,
    /// 实例代次不一致:旧连接/重连前的票据。
    InstanceMismatch,
    /// 请求序号不是上一条的严格后继:重放、跳号或跨代合并。
    RequestSequence,
    /// 动作版本回退:旧页不得借旧票据落动作。
    ActionVersionStale,
    /// 隐私代次回退。
    PrivacyGenerationStale,
    /// 实时能力位超出已签发票据:存在提权。
    CapabilityEscalation,
    /// 本次请求所需能力不在实时能力位里。
    CapabilityMissing,
}

impl TicketRejection {
    /// 写日志用人话;不携带任何正文。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unissued => "票据未签发",
            Self::SessionMismatch => "会话号不一致",
            Self::InstanceMismatch => "实例代次不一致",
            Self::RequestSequence => "请求序号不连续",
            Self::ActionVersionStale => "动作版本回退",
            Self::PrivacyGenerationStale => "隐私代次回退",
            Self::CapabilityEscalation => "能力位提权",
            Self::CapabilityMissing => "所需能力未授权",
        }
    }
}

impl ConnectionTicket {
    /// 服务端在会话建立时签发一张空序号、空动作版本的票据。
    pub const fn issue(session_id: u64, instance_gen: u64, capability_mask: CapabilitySet) -> Self {
        Self {
            session_id,
            instance_gen,
            request_seq: 0,
            page_id: 0,
            action_version: 0,
            privacy_gen: 0,
            capability_mask,
        }
    }

    /// 按线上版本签发:旧协议自动降为仅基础输入。
    pub fn issued_for_wire(
        wire_version: u32,
        session_id: u64,
        instance_gen: u64,
        granted: CapabilitySet,
    ) -> Self {
        let capability_mask = granted.intersection(version::capability_ceiling(wire_version));
        Self::issue(session_id, instance_gen, capability_mask)
    }

    pub const fn is_issued(self) -> bool {
        self.session_id != 0 && self.instance_gen != 0
    }

    pub const fn allows(self, required: CapabilitySet) -> bool {
        self.capability_mask.contains(required)
    }

    /// 下一条请求的候选票据(尚未提交)。
    pub const fn next_request(self) -> Self {
        Self {
            request_seq: self.request_seq.wrapping_add(1),
            ..self
        }
    }

    pub const fn with_page(mut self, page_id: u64) -> Self {
        self.page_id = page_id;
        self
    }

    pub const fn with_action_version(mut self, action_version: u64) -> Self {
        self.action_version = action_version;
        self
    }

    pub const fn with_privacy_generation(mut self, privacy_gen: u64) -> Self {
        self.privacy_gen = privacy_gen;
        self
    }

    pub const fn with_capabilities(mut self, capability_mask: CapabilitySet) -> Self {
        self.capability_mask = capability_mask;
        self
    }

    /// 校验 `live` 是否是本票据的合法下一跳。
    ///
    /// `self` 是会话上次成功受理后保存的票据,`live` 是按当前会话事实构造的
    /// 候选票据。只有全部单调量、实例与会话身份、能力上限都通过才返回
    /// `Ok`;调用方在 `Ok` 之后才把 `self` 替换成 `live`。
    pub fn validate(&self, live: &Self, required: CapabilitySet) -> Result<(), TicketRejection> {
        if !self.is_issued() || !live.is_issued() {
            return Err(TicketRejection::Unissued);
        }
        if self.session_id != live.session_id {
            return Err(TicketRejection::SessionMismatch);
        }
        if self.instance_gen != live.instance_gen {
            return Err(TicketRejection::InstanceMismatch);
        }
        if live.request_seq != self.request_seq.wrapping_add(1) {
            return Err(TicketRejection::RequestSequence);
        }
        if live.action_version < self.action_version {
            return Err(TicketRejection::ActionVersionStale);
        }
        if live.privacy_gen < self.privacy_gen {
            return Err(TicketRejection::PrivacyGenerationStale);
        }
        // 实时能力只允许收缩,不能借新一次求值放大。
        if !self.capability_mask.contains(live.capability_mask) {
            return Err(TicketRejection::CapabilityEscalation);
        }
        if !live.capability_mask.contains(required) {
            return Err(TicketRejection::CapabilityMissing);
        }
        Ok(())
    }
}

/// v6 应答结果码。
///
/// 解码时的默认值是 [`V6Status::Unresolved`],不是 `Accepted`;缺少新票或
/// 原 Reply 的连接级应答也会被 [`V6Reply::effective_status`] 降为
/// `Unresolved`,调用方不能把「字段缺失」当成成功。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum V6Status {
    /// 请求已按 v6 票据与前驱顺序受理。
    Accepted,
    /// 能力、版本、意图或证明不匹配。
    Denied,
    /// 旧连接、旧实例、旧页或过期核实窗口。
    Stale,
    /// 重复的请求序号或重复确认的批次。
    Duplicate,
    /// 元数据/动作/批次在原服务端表里找不到。
    #[default]
    Unresolved,
}

impl V6Status {
    const WIRE_ACCEPTED: u8 = 0xD1;
    const WIRE_DENIED: u8 = 0xD2;
    const WIRE_STALE: u8 = 0xD3;
    const WIRE_DUPLICATE: u8 = 0xD4;
    const WIRE_UNRESOLVED: u8 = 0xD5;

    pub const fn wire_tag(self) -> u8 {
        match self {
            Self::Accepted => Self::WIRE_ACCEPTED,
            Self::Denied => Self::WIRE_DENIED,
            Self::Stale => Self::WIRE_STALE,
            Self::Duplicate => Self::WIRE_DUPLICATE,
            Self::Unresolved => Self::WIRE_UNRESOLVED,
        }
    }

    pub const fn from_wire_tag(tag: u8) -> Option<Self> {
        match tag {
            Self::WIRE_ACCEPTED => Some(Self::Accepted),
            Self::WIRE_DENIED => Some(Self::Denied),
            Self::WIRE_STALE => Some(Self::Stale),
            Self::WIRE_DUPLICATE => Some(Self::Duplicate),
            Self::WIRE_UNRESOLVED => Some(Self::Unresolved),
            _ => None,
        }
    }
}

impl Serialize for V6Status {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.wire_tag())
    }
}

impl<'de> Deserialize<'de> for V6Status {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let tag = u8::deserialize(deserializer)?;
        Self::from_wire_tag(tag)
            .ok_or_else(|| <D::Error as serde::de::Error>::custom("未知的 v6 结果码"))
    }
}

/// v6 动作种类。序号固定,新种类只能追加。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum V6ActionKind {
    /// 上屏提交片段。
    Commit,
    /// 候选点选。
    Pick,
    /// 候选置顶。
    Pin,
    /// 候选降权。
    Demote,
    /// 翻页/滚轮翻页。
    Page,
    /// 高亮移动。
    Navigate,
    /// 原样落定。
    Finalize,
    /// 其他会话控制动作。
    Other,
}

/// 动作消耗/计量单位。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum V6ConsumeUnit {
    /// UTF-8 字节。
    Byte,
    /// UTF-16 码元。
    Utf16,
    /// Unicode 标量。
    Scalar,
    /// 字素簇(宿主显示单位)。
    Grapheme,
}

/// 服务端保留的动作表条目。
///
/// 服务端保存整张同页表,`resolve` 逐字段比较并把字节范围回查原文;
/// 不以哈希代替正文比较。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ActionId {
    /// 本页显示顺序中的 0 基序号。
    pub page_ordinal: u32,
    /// 动作种类。
    pub kind: V6ActionKind,
    /// 原始字节起点(闭)。
    pub byte_start: u64,
    /// 原始字节终点(开)。
    pub byte_end: u64,
    /// 消耗/计量单位。
    pub unit: V6ConsumeUnit,
    /// 动作之后剩余量。
    pub remaining: u32,
    /// 精确文本;不允许用哈希替代。
    pub text: String,
}

impl ActionId {
    /// 从原始字节构造并核对范围与精确文本。
    #[allow(clippy::too_many_arguments)]
    pub fn from_source(
        page_ordinal: u32,
        kind: V6ActionKind,
        source: &[u8],
        byte_start: usize,
        byte_end: usize,
        unit: V6ConsumeUnit,
        remaining: u32,
        text: impl Into<String>,
    ) -> Result<Self, V6Rejection> {
        let text = text.into();
        if byte_end < byte_start || byte_end > source.len() {
            return Err(V6Rejection::ActionOverflow);
        }
        if source.get(byte_start..byte_end) != Some(text.as_bytes()) {
            return Err(V6Rejection::ActionMismatch);
        }
        Ok(Self {
            page_ordinal,
            kind,
            byte_start: u64::try_from(byte_start).map_err(|_| V6Rejection::ActionOverflow)?,
            byte_end: u64::try_from(byte_end).map_err(|_| V6Rejection::ActionOverflow)?,
            unit,
            remaining,
            text,
        })
    }

    /// 在原文里复核这条动作的字节范围与精确文本。
    pub fn validate_against(&self, source: &[u8]) -> Result<(), V6Rejection> {
        let start = usize::try_from(self.byte_start).map_err(|_| V6Rejection::ActionOverflow)?;
        let end = usize::try_from(self.byte_end).map_err(|_| V6Rejection::ActionOverflow)?;
        if end < start || end > source.len() {
            return Err(V6Rejection::ActionOverflow);
        }
        if source.get(start..end) != Some(self.text.as_bytes()) {
            return Err(V6Rejection::ActionMismatch);
        }
        Ok(())
    }
}

/// 同一页的完整动作表。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct V6PageTable {
    page_id: u64,
    generation: u64,
    source: Vec<u8>,
    actions: Vec<ActionId>,
}

impl V6PageTable {
    /// 从原 Reply 的规范编码建立完整动作表。
    ///
    /// 候选文本按显示顺序在前,提交片段在后;每条都记录原始字节范围与
    /// 精确文本。编码超限或文本不在原文里会失败,不会发布半张表。
    pub fn build(page_id: u64, generation: u64, reply: &Reply) -> Result<Self, V6Rejection> {
        let frame = encode(reply).map_err(|_| V6Rejection::PageTooLarge)?;
        let source = frame.get(4..).ok_or(V6Rejection::MissingMetadata)?.to_vec();
        let mut actions = Vec::new();
        let mut next_ordinal = 0u32;
        for text in &reply.candidates {
            let start = find_text(&source, text.as_bytes()).ok_or(V6Rejection::MissingAction)?;
            let end = start
                .checked_add(text.len())
                .ok_or(V6Rejection::ActionOverflow)?;
            let remaining = u32::try_from(text.encode_utf16().count())
                .map_err(|_| V6Rejection::ActionOverflow)?;
            actions.push(ActionId::from_source(
                next_ordinal,
                V6ActionKind::Pick,
                &source,
                start,
                end,
                V6ConsumeUnit::Utf16,
                remaining,
                text.clone(),
            )?);
            next_ordinal = next_ordinal
                .checked_add(1)
                .ok_or(V6Rejection::ActionOverflow)?;
        }
        for part in &reply.commit_parts {
            let start =
                find_text(&source, part.text.as_bytes()).ok_or(V6Rejection::MissingAction)?;
            let end = start
                .checked_add(part.text.len())
                .ok_or(V6Rejection::ActionOverflow)?;
            actions.push(ActionId::from_source(
                next_ordinal,
                V6ActionKind::Commit,
                &source,
                start,
                end,
                V6ConsumeUnit::Utf16,
                part.utf16_len,
                part.text.clone(),
            )?);
            next_ordinal = next_ordinal
                .checked_add(1)
                .ok_or(V6Rejection::ActionOverflow)?;
        }
        Ok(Self {
            page_id,
            generation,
            source,
            actions,
        })
    }

    pub const fn page_id(&self) -> u64 {
        self.page_id
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub fn source(&self) -> &[u8] {
        &self.source
    }

    pub fn actions(&self) -> &[ActionId] {
        &self.actions
    }

    /// 逐字段核对动作并回查原文;未知序号返回 `MissingAction`。
    pub fn resolve(&self, action: &ActionId) -> Result<&ActionId, V6Rejection> {
        let found = self
            .actions
            .get(action.page_ordinal as usize)
            .ok_or(V6Rejection::MissingAction)?;
        if found != action {
            return Err(V6Rejection::ActionMismatch);
        }
        found.validate_against(&self.source)?;
        Ok(found)
    }

    /// 按页内槽位解析候选动作。
    pub fn resolve_slot(&self, slot: usize) -> Result<&ActionId, V6Rejection> {
        let ordinal = u32::try_from(slot).map_err(|_| V6Rejection::ActionOverflow)?;
        let found = self
            .actions
            .iter()
            .find(|action| action.kind == V6ActionKind::Pick && action.page_ordinal == ordinal)
            .ok_or(V6Rejection::MissingAction)?;
        self.resolve(found)
    }

    /// 按全局候选序号解析当前页动作。
    pub fn resolve_index(&self, index: usize) -> Result<&ActionId, V6Rejection> {
        self.resolve_slot(index)
    }
}

fn find_text(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 删除回执。只含状态、代、水位与等级;没有正文,也没有客户端上报入口。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct V6DeletionReceipt {
    pub status: V6DeletionStatus,
    pub generation: u64,
    pub watermark: u64,
    pub level: V6DeletionLevel,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum V6DeletionStatus {
    /// 尚未收到删除请求/尚未执行。
    #[default]
    NotDeployed,
    /// 已登记,等待水位。
    Pending,
    /// 已执行到水位。
    Applied,
    /// 服务端拒绝执行。
    Rejected,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum V6DeletionLevel {
    /// 无删除。
    #[default]
    None,
    /// 逻辑删除:不再读取/学习,但物理文件可能仍在。
    Logical,
    /// 物理删除并覆盖。
    Physical,
}

impl V6DeletionReceipt {
    pub const fn is_empty(self) -> bool {
        matches!(self.status, V6DeletionStatus::NotDeployed)
    }
}

/// 服务端签发的 v6 票据。
///
/// 明确带 `connection_id` 与全部单调代次;字段顺序固定为
/// 连接/会话/实例、请求序号、输入与页、动作版本、焦点/锚点/上下文/
/// 隐私/可见/策略代次,最后是能力位。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct V6Ticket {
    pub connection_id: u64,
    pub session_id: u64,
    pub instance_gen: u64,
    pub request_seq: u64,
    pub input_gen: u64,
    pub page_id: u64,
    pub action_version: u64,
    pub focus_epoch: u64,
    pub anchor_gen: u64,
    pub context_gen: u64,
    pub privacy_gen: u64,
    pub visible_gen: u64,
    pub policy_gen: u64,
    pub capability_mask: CapabilitySet,
}

impl V6Ticket {
    /// 服务端在确认连接身份后签发的首张票。
    pub const fn issue(
        connection_id: u64,
        session_id: u64,
        instance_gen: u64,
        capability_mask: CapabilitySet,
    ) -> Self {
        Self {
            connection_id,
            session_id,
            instance_gen,
            request_seq: 0,
            input_gen: 0,
            page_id: 0,
            action_version: 0,
            focus_epoch: 0,
            anchor_gen: 0,
            context_gen: 0,
            privacy_gen: 0,
            visible_gen: 0,
            policy_gen: 0,
            capability_mask,
        }
    }

    /// 按显式白名单签发;未知版本返回 `None`。
    pub const fn issued_for_wire(
        wire_version: u32,
        connection_id: u64,
        session_id: u64,
        instance_gen: u64,
        requested: CapabilitySet,
    ) -> Option<Self> {
        match version::negotiate_v6(wire_version) {
            Ok(ceiling) => Some(Self::issue(
                connection_id,
                session_id,
                instance_gen,
                requested.intersection(ceiling),
            )),
            Err(_) => None,
        }
    }

    pub const fn is_issued(self) -> bool {
        self.connection_id != 0 && self.session_id != 0 && self.instance_gen != 0
    }

    pub const fn allows(self, required: CapabilitySet) -> bool {
        self.capability_mask.contains(required)
    }

    /// 构造下一张票;序号必须严格相邻,溢出返回 `None`。
    pub const fn checked_next(self, next_seq: u64) -> Option<Self> {
        match self.request_seq.checked_add(1) {
            Some(expected) if expected == next_seq => Some(Self {
                connection_id: self.connection_id,
                session_id: self.session_id,
                instance_gen: self.instance_gen,
                request_seq: next_seq,
                input_gen: self.input_gen,
                page_id: self.page_id,
                action_version: self.action_version,
                focus_epoch: self.focus_epoch,
                anchor_gen: self.anchor_gen,
                context_gen: self.context_gen,
                privacy_gen: self.privacy_gen,
                visible_gen: self.visible_gen,
                policy_gen: self.policy_gen,
                capability_mask: self.capability_mask,
            }),
            _ => None,
        }
    }
}

/// v6 请求意图。用于把页代次的签发规则与服务端动作表绑定。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum V6Intent {
    /// 新按键输入;签发新页与输入代次。
    Input,
    /// 停顿同步;不签发新页,不推进输入/可见/动作代次。
    Sync,
    /// 上下文采集;推进上下文/锚点代次,不换页。
    Context,
    /// 页内动作;必须能解析到服务端保留的动作。
    Action,
    /// 显式翻页/滚动;签发新页与动作版本。
    Page,
    /// 会话控制(焦点、模式、光标、候选 UI 生命周期);不换页。
    Control,
    /// 写回证明。
    Commit,
    /// 管理/配置类请求。
    Manage,
}

impl V6Intent {
    /// 从原 Request 推断意图;`Hello` 不能出现在 Dispatch 里。
    pub fn classify(request: &Request) -> Result<Self, V6Rejection> {
        match request {
            Request::V1 {
                op: v1::Operation::DeleteAuto | v1::Operation::ProfileStatus,
                ..
            } => Ok(Self::Manage),
            Request::Hello { .. } => Err(V6Rejection::InvalidHello),
            Request::V1 {
                op: v1::Operation::Key { test: true, .. },
                ..
            } => Ok(Self::Control),
            Request::Key { .. } | Request::V1 { .. } => Ok(Self::Input),
            Request::Sync { .. } => Ok(Self::Sync),
            Request::Context { .. } => Ok(Self::Context),
            Request::Page { .. } | Request::ScrollTo { .. } => Ok(Self::Page),
            Request::CommitAck(_) => Ok(Self::Commit),
            Request::ReloadConfig
            | Request::ExportUser
            | Request::ImportUser { .. }
            | Request::FuzzyStats
            | Request::Status
            | Request::Shutdown
            | Request::Ext { .. } => Ok(Self::Manage),
            Request::TogglePunct
            | Request::SetMode { .. }
            | Request::ToggleMode { .. }
            | Request::ToggleFullwidth { .. }
            | Request::SetFullwidth { .. }
            | Request::Focus { .. }
            | Request::CompositionTerminated { .. }
            | Request::Caret { .. }
            | Request::Finalize { .. }
            | Request::SelectIndex { .. }
            | Request::UiMode { .. }
            | Request::Expand { .. }
            | Request::SetPageSize { .. }
            | Request::Goodbye { .. } => Ok(Self::Control),
            _ => Ok(Self::Action),
        }
    }

    /// 新输入与明确翻页才签发新的页 ID/动作版本。
    pub const fn issues_page(self) -> bool {
        matches!(self, Self::Input | Self::Page)
    }

    pub const fn requires_action(self) -> bool {
        matches!(self, Self::Action)
    }
}

/// 写回证明的一条逐项记录;不含正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct V6CommitProof {
    pub commit_id: WireCommitId,
    pub ordinal: u32,
    pub utf16_len: u32,
    pub proof: WireWriteProof,
}

/// 宿主带回的原批次确认;服务端按签发时的原批逐项核对。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct V6HostAckBatch {
    pub batch_id: u64,
    /// 按出站顺序排列,不可重排、不可缺项。
    pub proofs: Vec<V6CommitProof>,
}

/// v6 帧魔数。高位置 1,旧版 postcard 枚举判别式无法把它当成合法变体;
/// v6 解码器也只认这个魔数,因此 v5 帧与 v6 帧不会互相误吃。
pub const V6_WIRE_MAGIC: u32 = 0x8000_0006;

/// v6 请求外壳。v5 的 Request 只作为 Dispatch.body 的原请求,
/// 不修改它的字节布局。序列化时额外带 [`V6_WIRE_MAGIC`],与旧帧显式隔离。
#[derive(Debug)]
pub enum V6Request {
    /// 建立 v6 会话;服务端返回自己签发的 [`V6Ticket`]。
    Hello {
        session: u64,
        host: String,
        requested: CapabilitySet,
    },
    /// 携带上一张服务端票、下一请求序号、意图与原 Request。
    Dispatch {
        previous: V6Ticket,
        next_seq: u64,
        intent: V6Intent,
        body: Request,
    },
    /// 写回证明:原签发票 + 原批次 + 按序证明。
    HostAck {
        previous: V6Ticket,
        next_seq: u64,
        issued: V6Ticket,
        batch: V6HostAckBatch,
    },
    /// 同一已验宿主的短时只读核实;不恢复旧学习。
    QueryOutcome {
        original_connection: u64,
        instance: u64,
        seq: u64,
    },
}

impl V6Request {
    pub fn hello(session: u64, host: impl Into<String>, requested: CapabilitySet) -> Self {
        Self::Hello {
            session,
            host: host.into(),
            requested,
        }
    }

    pub fn dispatch(previous: V6Ticket, next_seq: u64, intent: V6Intent, body: Request) -> Self {
        Self::Dispatch {
            previous,
            next_seq,
            intent,
            body,
        }
    }

    pub fn host_ack(
        previous: V6Ticket,
        next_seq: u64,
        issued: V6Ticket,
        batch: V6HostAckBatch,
    ) -> Self {
        Self::HostAck {
            previous,
            next_seq,
            issued,
            batch,
        }
    }

    pub const fn query_outcome(original_connection: u64, instance: u64, seq: u64) -> Self {
        Self::QueryOutcome {
            original_connection,
            instance,
            seq,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "Hello",
            Self::Dispatch { .. } => "Dispatch",
            Self::HostAck { .. } => "HostAck",
            Self::QueryOutcome { .. } => "QueryOutcome",
        }
    }
}

/// 序列化借用的镜像;`Request` 不要求 `Clone`,直接按引用写入。
#[derive(Serialize)]
enum V6RequestRef<'a> {
    Hello {
        session: &'a u64,
        host: &'a str,
        requested: &'a CapabilitySet,
    },
    Dispatch {
        previous: &'a V6Ticket,
        next_seq: &'a u64,
        intent: &'a V6Intent,
        body: &'a Request,
    },
    HostAck {
        previous: &'a V6Ticket,
        next_seq: &'a u64,
        issued: &'a V6Ticket,
        batch: &'a V6HostAckBatch,
    },
    QueryOutcome {
        original_connection: &'a u64,
        instance: &'a u64,
        seq: &'a u64,
    },
}

impl<'a> From<&'a V6Request> for V6RequestRef<'a> {
    fn from(request: &'a V6Request) -> Self {
        match request {
            V6Request::Hello {
                session,
                host,
                requested,
            } => Self::Hello {
                session,
                host,
                requested,
            },
            V6Request::Dispatch {
                previous,
                next_seq,
                intent,
                body,
            } => Self::Dispatch {
                previous,
                next_seq,
                intent,
                body,
            },
            V6Request::HostAck {
                previous,
                next_seq,
                issued,
                batch,
            } => Self::HostAck {
                previous,
                next_seq,
                issued,
                batch,
            },
            V6Request::QueryOutcome {
                original_connection,
                instance,
                seq,
            } => Self::QueryOutcome {
                original_connection,
                instance,
                seq,
            },
        }
    }
}

/// 反序列化的拥有型镜像。
#[derive(Deserialize)]
enum V6RequestWire {
    Hello {
        session: u64,
        host: String,
        requested: CapabilitySet,
    },
    Dispatch {
        previous: V6Ticket,
        next_seq: u64,
        intent: V6Intent,
        body: Request,
    },
    HostAck {
        previous: V6Ticket,
        next_seq: u64,
        issued: V6Ticket,
        batch: V6HostAckBatch,
    },
    QueryOutcome {
        original_connection: u64,
        instance: u64,
        seq: u64,
    },
}

impl From<V6RequestWire> for V6Request {
    fn from(request: V6RequestWire) -> Self {
        match request {
            V6RequestWire::Hello {
                session,
                host,
                requested,
            } => Self::Hello {
                session,
                host,
                requested,
            },
            V6RequestWire::Dispatch {
                previous,
                next_seq,
                intent,
                body,
            } => Self::Dispatch {
                previous,
                next_seq,
                intent,
                body,
            },
            V6RequestWire::HostAck {
                previous,
                next_seq,
                issued,
                batch,
            } => Self::HostAck {
                previous,
                next_seq,
                issued,
                batch,
            },
            V6RequestWire::QueryOutcome {
                original_connection,
                instance,
                seq,
            } => Self::QueryOutcome {
                original_connection,
                instance,
                seq,
            },
        }
    }
}

impl Serialize for V6Request {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (V6_WIRE_MAGIC, V6RequestRef::from(self)).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for V6Request {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (magic, wire) = <(u32, V6RequestWire)>::deserialize(deserializer)?;
        if magic != V6_WIRE_MAGIC {
            return Err(serde::de::Error::custom("v6 帧魔数/版本不匹配"));
        }
        Ok(wire.into())
    }
}

/// v6 应答外壳:回显 seq、结果码、新票、原 Reply 与按显示顺序的动作表。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct V6Reply {
    pub seq: u64,
    pub status: V6Status,
    pub ticket: Option<V6Ticket>,
    pub reply: Option<Reply>,
    pub actions: Vec<ActionId>,
    /// 删除回执独立携带;客户端不能上报,只由服务端状态生成。
    pub deletion: Option<V6DeletionReceipt>,
}

impl V6Reply {
    pub fn accepted(seq: u64, ticket: V6Ticket, reply: Reply, actions: Vec<ActionId>) -> Self {
        Self {
            seq,
            status: V6Status::Accepted,
            ticket: Some(ticket),
            reply: Some(reply),
            actions,
            deletion: None,
        }
    }

    pub fn rejected(seq: u64, status: V6Status) -> Self {
        Self {
            seq,
            status,
            ..Self::default()
        }
    }

    /// 结果码的最低可信读法:`Accepted` 但缺票或缺原 Reply 时降为
    /// `Unresolved`,绝不把缺元数据当成成功。
    pub fn effective_status(&self) -> V6Status {
        if self.status == V6Status::Accepted
            && (self.ticket.is_none_or(|ticket| !ticket.is_issued()) || self.reply.is_none())
        {
            V6Status::Unresolved
        } else {
            self.status
        }
    }

    pub const fn metadata_complete(&self) -> bool {
        self.ticket.is_some() && self.reply.is_some()
    }
}

/// v6 拒绝原因;每一种都映射到固定的结果码。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum V6Rejection {
    UnknownWireVersion,
    InvalidHello,
    UnissuedTicket,
    ConnectionMismatch,
    SessionMismatch,
    InstanceMismatch,
    StaleTicket,
    DuplicateSequence,
    SequenceGap,
    SequenceOverflow,
    CounterOverflow,
    IntentMismatch,
    CapabilityEscalation,
    CapabilityMissing,
    MissingMetadata,
    MissingAction,
    ActionMismatch,
    ActionOverflow,
    PageTooLarge,
    UnknownBatch,
    BatchMismatch,
    DuplicateBatch,
    QueryStale,
    QueryFuture,
    QueryUnresolved,
}

impl V6Rejection {
    pub const fn status(self) -> V6Status {
        match self {
            Self::DuplicateSequence | Self::DuplicateBatch => V6Status::Duplicate,
            Self::ConnectionMismatch
            | Self::SessionMismatch
            | Self::InstanceMismatch
            | Self::StaleTicket
            | Self::QueryStale => V6Status::Stale,
            Self::MissingMetadata
            | Self::MissingAction
            | Self::UnknownBatch
            | Self::QueryFuture
            | Self::QueryUnresolved => V6Status::Unresolved,
            _ => V6Status::Denied,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownWireVersion => "未知线上版本",
            Self::InvalidHello => "非法 Hello",
            Self::UnissuedTicket => "票据未签发",
            Self::ConnectionMismatch => "连接号不一致",
            Self::SessionMismatch => "会话号不一致",
            Self::InstanceMismatch => "实例代次不一致",
            Self::StaleTicket => "票据已过期",
            Self::DuplicateSequence => "请求序号重复",
            Self::SequenceGap => "请求序号跳号",
            Self::SequenceOverflow => "请求序号溢出",
            Self::CounterOverflow => "并发代次溢出",
            Self::IntentMismatch => "意图与原请求不一致",
            Self::CapabilityEscalation => "能力位提权",
            Self::CapabilityMissing => "所需能力未授权",
            Self::MissingMetadata => "缺少应答元数据",
            Self::MissingAction => "动作不在服务端同页表里",
            Self::ActionMismatch => "动作字段与原文不一致",
            Self::ActionOverflow => "动作字节范围溢出",
            Self::PageTooLarge => "页动作表超过帧上限",
            Self::UnknownBatch => "批次未签发",
            Self::BatchMismatch => "批次逐项核对失败",
            Self::DuplicateBatch => "批次重复确认",
            Self::QueryStale => "只读核实窗口已过",
            Self::QueryFuture => "只读核实序号尚未发生",
            Self::QueryUnresolved => "只读核实无法解析",
        }
    }
}

/// 宿主短时只读核实的窗口(请求序号差)。
///
/// 只允许核实最近已受理的请求;旧学习状态从不因 QueryOutcome 恢复。
pub const V6_QUERY_WINDOW: u64 = 8;

/// 服务端保留的原批次:只含身份、顺序与长度,不含正文。
#[derive(Clone, Debug, Eq, PartialEq)]
struct V6BatchItem {
    commit_id: WireCommitId,
    ordinal: u32,
    utf16_len: u32,
}

/// 一个已签发批次的期望值。HostAck 必须逐项与它相同。
#[derive(Clone, Debug, Eq, PartialEq)]
struct V6BatchExpectation {
    batch_id: u64,
    issued_ticket: V6Ticket,
    items: Vec<V6BatchItem>,
}

impl V6BatchExpectation {
    fn from_reply(ticket: &V6Ticket, reply: &Reply) -> Result<Option<Self>, V6Rejection> {
        let Some(meta) = reply.commit_batch else {
            return Ok(None);
        };
        if meta.session != ticket.session_id
            || meta.incarnation != ticket.instance_gen
            || meta.focus_epoch != ticket.focus_epoch
            || reply.commit_parts.is_empty()
        {
            return Err(V6Rejection::BatchMismatch);
        }
        let items = reply
            .commit_parts
            .iter()
            .map(|part| V6BatchItem {
                commit_id: part.commit_id,
                ordinal: part.ordinal,
                utf16_len: part.utf16_len,
            })
            .collect();
        Ok(Some(Self {
            batch_id: meta.batch_id,
            issued_ticket: *ticket,
            items,
        }))
    }
}

fn bump_counter(value: u64) -> Result<u64, V6Rejection> {
    value.checked_add(1).ok_or(V6Rejection::CounterOverflow)
}

/// v6 服务端状态机。
///
/// 生产入口 [`V6Server::accept`] 先走显式版本白名单,再签发服务端票;
/// 每次 Dispatch/HostAck 都要求票据、序号、能力、意图与页动作表同时成立。
#[derive(Debug, Default)]
pub struct V6Server {
    wire_version: u32,
    accepted: bool,
    connection_id: u64,
    session_id: u64,
    instance_gen: u64,
    last_ticket: Option<V6Ticket>,
    next_connection: u64,
    next_page_id: u64,
    last_privacy: WirePrivacyState,
    pages: BTreeMap<u64, V6PageTable>,
    current_page: Option<u64>,
    batches: BTreeMap<u64, V6BatchExpectation>,
    acked_batches: BTreeSet<u64>,
    deletion_status: V6DeletionStatus,
    deletion_generation: u64,
    deletion_watermark: u64,
    deletion_level: V6DeletionLevel,
}

impl V6Server {
    /// 建立 v6 会话。失败时不留下可继续使用的票。
    pub fn accept(
        &mut self,
        wire_version: u32,
        session: u64,
        host: &str,
        requested: CapabilitySet,
    ) -> V6Reply {
        let instance = self.instance_gen.saturating_add(1);
        self.accept_instance(wire_version, session, host, requested, instance)
    }

    /// A per-pipe state machine must use the same server-issued incarnation
    /// as the V1 session that will produce commit batches.
    pub fn accept_instance(
        &mut self,
        wire_version: u32,
        session: u64,
        host: &str,
        requested: CapabilitySet,
        next_instance: u64,
    ) -> V6Reply {
        let Ok(ceiling) = version::negotiate_v6(wire_version) else {
            self.reset_after_failed_hello(wire_version);
            return V6Reply::rejected(0, V6Status::Denied);
        };
        if session == 0 || host.trim().is_empty() {
            self.reset_after_failed_hello(wire_version);
            return V6Reply::rejected(0, V6Status::Denied);
        }
        let Some(next_connection) = self.next_connection.checked_add(1) else {
            self.reset_after_failed_hello(wire_version);
            return V6Reply::rejected(0, V6Status::Denied);
        };
        if next_instance <= self.instance_gen {
            self.reset_after_failed_hello(wire_version);
            return V6Reply::rejected(0, V6Status::Denied);
        };
        let capability_mask = requested.intersection(ceiling);
        let ticket = V6Ticket::issue(next_connection, session, next_instance, capability_mask);
        self.wire_version = wire_version;
        self.accepted = true;
        self.connection_id = next_connection;
        self.session_id = session;
        self.instance_gen = next_instance;
        self.next_connection = next_connection;
        self.last_ticket = Some(ticket);
        self.next_page_id = 0;
        self.last_privacy = WirePrivacyState::Unknown;
        self.pages.clear();
        self.current_page = None;
        self.batches.clear();
        self.acked_batches.clear();
        self.deletion_status = V6DeletionStatus::NotDeployed;
        self.deletion_generation = 0;
        self.deletion_watermark = 0;
        self.deletion_level = V6DeletionLevel::None;
        V6Reply::accepted(0, ticket, Reply::default(), Vec::new())
    }

    fn reset_after_failed_hello(&mut self, wire_version: u32) {
        self.wire_version = wire_version;
        self.accepted = false;
        self.last_ticket = None;
        self.current_page = None;
        self.pages.clear();
        self.batches.clear();
        self.acked_batches.clear();
    }

    /// 统一入口。`wire_version` 是管道监听器声明的版本;已受理会话不能
    /// 被另一个版本的帧续用。
    pub fn handle(&mut self, wire_version: u32, request: &V6Request, reply: Reply) -> V6Reply {
        match request {
            V6Request::Hello {
                session,
                host,
                requested,
            } => self.accept(wire_version, *session, host, *requested),
            V6Request::Dispatch {
                previous,
                next_seq,
                intent,
                body,
            } => {
                if let Err(rejection) = self.check_wire_version(wire_version) {
                    return V6Reply::rejected(*next_seq, rejection.status());
                }
                self.dispatch(previous, *next_seq, *intent, body, reply)
            }
            V6Request::HostAck {
                previous,
                next_seq,
                issued,
                batch,
            } => {
                if let Err(rejection) = self.check_wire_version(wire_version) {
                    return V6Reply::rejected(*next_seq, rejection.status());
                }
                self.host_ack(previous, *next_seq, issued, batch)
            }
            V6Request::QueryOutcome {
                original_connection,
                instance,
                seq,
            } => {
                if let Err(rejection) = self.check_wire_version(wire_version) {
                    return V6Reply::rejected(*seq, rejection.status());
                }
                self.query_outcome(*original_connection, *instance, *seq)
            }
        }
    }

    fn check_wire_version(&self, wire_version: u32) -> Result<(), V6Rejection> {
        if !self.accepted {
            return Err(V6Rejection::UnissuedTicket);
        }
        if wire_version != self.wire_version || !version::is_known_wire_version(wire_version) {
            return Err(V6Rejection::StaleTicket);
        }
        Ok(())
    }

    fn check_predecessor(
        &self,
        previous: &V6Ticket,
        next_seq: u64,
    ) -> Result<V6Ticket, V6Rejection> {
        if !self.accepted {
            return Err(V6Rejection::UnissuedTicket);
        }
        let last = self.last_ticket.ok_or(V6Rejection::UnissuedTicket)?;
        if !previous.is_issued() {
            return Err(V6Rejection::UnissuedTicket);
        }
        if previous.connection_id != last.connection_id {
            return Err(V6Rejection::ConnectionMismatch);
        }
        if previous.session_id != last.session_id {
            return Err(V6Rejection::SessionMismatch);
        }
        if previous.instance_gen != last.instance_gen {
            return Err(V6Rejection::InstanceMismatch);
        }
        if previous != &last {
            return Err(if previous.request_seq < last.request_seq {
                V6Rejection::DuplicateSequence
            } else {
                V6Rejection::StaleTicket
            });
        }
        if last.request_seq == u64::MAX {
            return Err(V6Rejection::SequenceOverflow);
        }
        if next_seq == last.request_seq {
            return Err(V6Rejection::DuplicateSequence);
        }
        if next_seq < last.request_seq {
            return Err(V6Rejection::StaleTicket);
        }
        last.checked_next(next_seq).ok_or(V6Rejection::SequenceGap)
    }

    /// 处理一次页内请求。`reply` 由调用方在服务端引擎求值后传入;
    /// 协议层只负责元数据、页动作表与批次证明。
    pub fn dispatch(
        &mut self,
        previous: &V6Ticket,
        next_seq: u64,
        intent: V6Intent,
        body: &Request,
        reply: Reply,
    ) -> V6Reply {
        let mut ticket = match self.check_predecessor(previous, next_seq) {
            Ok(ticket) => ticket,
            Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
        };
        let actual_intent = match V6Intent::classify(body) {
            Ok(intent) => intent,
            Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
        };
        if actual_intent != intent {
            return V6Reply::rejected(next_seq, V6Rejection::IntentMismatch.status());
        }
        if let Some(session) = body.session_id()
            && session != ticket.session_id
        {
            return V6Reply::rejected(next_seq, V6Rejection::SessionMismatch.status());
        }
        if !ticket.allows(body.required_capabilities()) {
            return V6Reply::rejected(next_seq, V6Rejection::CapabilityMissing.status());
        }

        let mut new_page = None;
        if intent.issues_page() {
            let page_id = match bump_counter(self.next_page_id) {
                Ok(page_id) => page_id,
                Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
            };
            let action_version = match bump_counter(ticket.action_version) {
                Ok(version) => version,
                Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
            };
            let visible_gen = match bump_counter(ticket.visible_gen) {
                Ok(generation) => generation,
                Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
            };
            let input_gen = if intent == V6Intent::Input {
                match bump_counter(ticket.input_gen) {
                    Ok(generation) => generation,
                    Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
                }
            } else {
                ticket.input_gen
            };
            let table = match V6PageTable::build(page_id, action_version, &reply) {
                Ok(table) => table,
                Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
            };
            ticket.page_id = page_id;
            ticket.input_gen = input_gen;
            ticket.action_version = action_version;
            ticket.visible_gen = visible_gen;
            new_page = Some(table);
        }

        let mut next_privacy = None;
        match body {
            Request::Context { payload, .. } => {
                ticket.context_gen = match bump_counter(ticket.context_gen) {
                    Ok(generation) => generation,
                    Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
                };
                ticket.anchor_gen = match bump_counter(ticket.anchor_gen) {
                    Ok(generation) => generation,
                    Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
                };
                if payload.privacy != self.last_privacy {
                    ticket.privacy_gen = match bump_counter(ticket.privacy_gen) {
                        Ok(generation) => generation,
                        Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
                    };
                    next_privacy = Some(payload.privacy);
                }
            }
            Request::Focus { focused: true, .. } => {
                ticket.focus_epoch = match bump_counter(ticket.focus_epoch) {
                    Ok(epoch) => epoch,
                    Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
                };
            }
            _ => {}
        }
        if intent == V6Intent::Manage {
            ticket.policy_gen = match bump_counter(ticket.policy_gen) {
                Ok(generation) => generation,
                Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
            };
        }

        if intent.requires_action() {
            let Some(page_id) = self.current_page else {
                return V6Reply::rejected(next_seq, V6Rejection::MissingAction.status());
            };
            let Some(table) = self.pages.get(&page_id) else {
                return V6Reply::rejected(next_seq, V6Rejection::MissingAction.status());
            };
            if let Err(rejection) = validate_action(table, body) {
                return V6Reply::rejected(next_seq, rejection.status());
            }
        }

        let new_batch = match V6BatchExpectation::from_reply(&ticket, &reply) {
            Ok(batch) => batch,
            Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
        };
        if let Some(batch) = &new_batch
            && self.batches.contains_key(&batch.batch_id)
        {
            return V6Reply::rejected(next_seq, V6Rejection::DuplicateBatch.status());
        }

        // 到这里才提交所有单调状态;任一失败分支都不推进票据。
        self.last_ticket = Some(ticket);
        if let Some(table) = new_page {
            self.next_page_id = ticket.page_id;
            self.pages.insert(ticket.page_id, table);
            self.current_page = Some(ticket.page_id);
        }
        if let Some(privacy) = next_privacy {
            self.last_privacy = privacy;
        }
        if let Some(batch) = new_batch {
            self.batches.insert(batch.batch_id, batch);
        }

        V6Reply::accepted(next_seq, ticket, reply, self.current_actions())
    }

    /// 写回证明。逐项对照服务端原批;不信任客户端自报的批内容。
    pub fn host_ack(
        &mut self,
        previous: &V6Ticket,
        next_seq: u64,
        issued: &V6Ticket,
        batch: &V6HostAckBatch,
    ) -> V6Reply {
        let ticket = match self.check_predecessor(previous, next_seq) {
            Ok(ticket) => ticket,
            Err(rejection) => return V6Reply::rejected(next_seq, rejection.status()),
        };
        if self.acked_batches.contains(&batch.batch_id) {
            return V6Reply::rejected(next_seq, V6Rejection::DuplicateBatch.status());
        }
        let Some(expected) = self.batches.get(&batch.batch_id) else {
            return V6Reply::rejected(next_seq, V6Rejection::UnknownBatch.status());
        };
        if expected.issued_ticket != *issued {
            return V6Reply::rejected(next_seq, V6Rejection::StaleTicket.status());
        }
        if expected.items.len() != batch.proofs.len() {
            return V6Reply::rejected(next_seq, V6Rejection::BatchMismatch.status());
        }
        let mut seen = BTreeSet::new();
        for (want, got) in expected.items.iter().zip(&batch.proofs) {
            if want.commit_id != got.commit_id
                || want.ordinal != got.ordinal
                || want.utf16_len != got.utf16_len
            {
                return V6Reply::rejected(next_seq, V6Rejection::BatchMismatch.status());
            }
            if !seen.insert((got.commit_id.instance, got.commit_id.counter)) {
                return V6Reply::rejected(next_seq, V6Rejection::BatchMismatch.status());
            }
        }
        self.acked_batches.insert(batch.batch_id);
        self.last_ticket = Some(ticket);
        V6Reply::accepted(next_seq, ticket, Reply::default(), self.current_actions())
    }

    /// 同一已验连接的短时只读核实。`&self` 保证不推进任何代次、
    /// 不恢复旧学习、不签发新动作。
    pub fn query_outcome(&self, original_connection: u64, instance: u64, seq: u64) -> V6Reply {
        if !self.accepted {
            return V6Reply::rejected(seq, V6Status::Denied);
        }
        if original_connection != self.connection_id || instance != self.instance_gen {
            return V6Reply::rejected(seq, V6Status::Stale);
        }
        let Some(last) = self.last_ticket else {
            return V6Reply::rejected(seq, V6Status::Unresolved);
        };
        if seq > last.request_seq {
            return V6Reply::rejected(seq, V6Status::Unresolved);
        }
        if last.request_seq - seq > V6_QUERY_WINDOW {
            return V6Reply::rejected(seq, V6Status::Stale);
        }
        V6Reply::accepted(seq, last, Reply::default(), Vec::new())
    }

    /// 删除回执只由服务端状态生成。
    pub const fn deletion_receipt(&self) -> V6DeletionReceipt {
        V6DeletionReceipt {
            status: self.deletion_status,
            generation: self.deletion_generation,
            watermark: self.deletion_watermark,
            level: self.deletion_level,
        }
    }

    /// 服务端内部登记删除完成,不是线上请求入口。
    pub fn record_deletion(
        &mut self,
        generation: u64,
        watermark: u64,
        level: V6DeletionLevel,
    ) -> V6DeletionReceipt {
        self.deletion_status = V6DeletionStatus::Applied;
        self.deletion_generation = generation;
        self.deletion_watermark = watermark;
        self.deletion_level = level;
        self.deletion_receipt()
    }

    pub const fn wire_version(&self) -> u32 {
        self.wire_version
    }

    pub const fn is_accepted(&self) -> bool {
        self.accepted
    }

    pub const fn connection_id(&self) -> u64 {
        self.connection_id
    }

    pub const fn instance_gen(&self) -> u64 {
        self.instance_gen
    }

    pub const fn last_ticket(&self) -> Option<V6Ticket> {
        self.last_ticket
    }

    /// Drop document material without rolling back connection counters.
    pub fn forget_v1_pages(&mut self) {
        self.current_page = None;
        self.pages.clear();
        self.batches.clear();
        self.acked_batches.clear();
    }
    /// Range receipts are owned by V1 Session. Never keep a second ACK path.
    pub fn retain_current_v1_page(&mut self) {
        self.pages.retain(|id, _| Some(*id) == self.current_page);
        self.batches.clear();
        self.acked_batches.clear();
    }
    pub fn current_page(&self) -> Option<&V6PageTable> {
        self.current_page
            .and_then(|page_id| self.pages.get(&page_id))
    }

    pub fn page(&self, page_id: u64) -> Option<&V6PageTable> {
        self.pages.get(&page_id)
    }

    pub fn actions(&self) -> Vec<ActionId> {
        self.current_actions()
    }

    fn current_actions(&self) -> Vec<ActionId> {
        self.current_page()
            .map(|page| page.actions().to_vec())
            .unwrap_or_default()
    }
}

fn validate_action(table: &V6PageTable, body: &Request) -> Result<(), V6Rejection> {
    match body {
        Request::Pick { slot, .. }
        | Request::Pin { slot, .. }
        | Request::Demote { slot, .. }
        | Request::PickAt { slot, .. }
        | Request::PinAt { slot, .. }
        | Request::DemoteAt { slot, .. } => {
            table.resolve_slot(*slot)?;
        }
        Request::PickIndex { index, .. }
        | Request::PinIndex { gidx: index, .. }
        | Request::DemoteIndex { gidx: index, .. }
        | Request::PickIndexAt { index, .. }
        | Request::PinIndexAt { gidx: index, .. }
        | Request::DemoteIndexAt { gidx: index, .. } => {
            table.resolve_index(*index)?;
        }
        _ => {}
    }
    Ok(())
}

/// 服务端 v6 票据的短别名。
pub type Ticket = V6Ticket;
/// 删除回执的短别名。
pub type DeletionReceipt = V6DeletionReceipt;

/// v6 独立线协议的命名空间。
///
/// 类型同时保留在 crate 根,方便既有调用点按 `lueying_protocol::V6Request`
/// 直接引用;新代码也可以统一走 [`v6`]。
pub mod v6 {
    pub use super::{
        ActionId, DeletionReceipt, PIPE_NAME_V6, Ticket, V6_PROTOCOL_VERSION, V6_QUERY_WINDOW,
        V6_WIRE_MAGIC, V6ActionKind, V6CommitProof, V6ConsumeUnit, V6DeletionLevel,
        V6DeletionReceipt, V6DeletionStatus, V6HostAckBatch, V6Intent, V6PageTable, V6Rejection,
        V6Reply, V6Request, V6Server, V6Status, V6Ticket, pipe_name_v6, pipe_name_v6_for_suffix,
    };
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
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    /// 会话上线(会话号 = 宿主进程 id 高 32 位 + 线程 id 低 32 位;
    /// host 为宿主 exe 名,兼容性判断用)。
    Hello { session: u64, host: String },
    /// 一次按键:Server 直接给出这次的应答,由 TSF 在按键阶段应用到文档。
    Key { session: u64, key: KeyMsg },
    /// 停顿轮询:只读当前内联文本,供 TSF 定时器把异步重排后的首选写回文档。
    Sync { session: u64 },
    /// v5 双侧上下文:左右正文分别携带,附锚点、序号与三态隐私状态。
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
    /// Append-only. Older readers never receive this request.
    V1 { session: u64, op: v1::Operation },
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
            Self::V1 { .. } => "V1",
        }
    }

    /// 请求的特权层级。`TogglePunct` 等是用户按键,都归 [`Privilege::Host`]。
    pub fn privilege(&self) -> Privilege {
        match self {
            Request::V1 {
                op: v1::Operation::DeleteAuto | v1::Operation::ProfileStatus,
                ..
            } => Privilege::Manage,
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

    /// 请求在管道层需要的最小硬能力位。
    ///
    /// 打字流只要 [`CapabilitySet::BASIC_INPUT`];个人读写与学习单独授权。
    /// `Key`/`Sync` 等仍可让有授权的会话在会话内部使用个人证据,但受限宿主
    /// 只拿到基础输入时它们只完成安全打字,不会因此被整条拒绝。
    pub fn required_capabilities(&self) -> CapabilitySet {
        match self {
            Self::Context { payload, .. }
                if payload.carries_host_data()
                    || payload.privacy == WirePrivacyState::ContextOnly =>
            {
                CapabilitySet::BASIC_INPUT.union(CapabilitySet::CONTEXT_READ)
            }
            Self::V1 {
                op: v1::Operation::Snapshot { .. },
                ..
            } => CapabilitySet::BASIC_INPUT.union(CapabilitySet::CONTEXT_READ),
            Self::V1 {
                op: v1::Operation::DeleteAuto,
                ..
            } => CapabilitySet::BASIC_INPUT
                .union(CapabilitySet::PERSONAL_WRITE)
                .union(CapabilitySet::MANAGE),
            Self::V1 {
                op: v1::Operation::ProfileStatus,
                ..
            } => CapabilitySet::BASIC_INPUT.union(CapabilitySet::MANAGE),
            Self::ExportUser => CapabilitySet::BASIC_INPUT
                .union(CapabilitySet::PERSONAL_READ)
                .union(CapabilitySet::MANAGE),
            Self::ImportUser { .. } => CapabilitySet::BASIC_INPUT
                .union(CapabilitySet::PERSONAL_WRITE)
                .union(CapabilitySet::MANAGE),
            Self::FuzzyStats => CapabilitySet::BASIC_INPUT
                .union(CapabilitySet::PERSONAL_READ)
                .union(CapabilitySet::MANAGE),
            // 写回证明是学习生效的唯一入口:必须先有个人写入能力。
            Self::CommitAck(_) => CapabilitySet::BASIC_INPUT.union(CapabilitySet::PERSONAL_WRITE),
            Self::ReloadConfig | Self::Shutdown | Self::Ext { .. } => {
                CapabilitySet::BASIC_INPUT.union(CapabilitySet::MANAGE)
            }
            _ => CapabilitySet::BASIC_INPUT,
        }
    }

    /// 请求绑定的会话号;连接级管理请求返回 `None`。
    pub fn session_id(&self) -> Option<u64> {
        match self {
            Self::Hello { session, .. }
            | Self::Key { session, .. }
            | Self::Sync { session }
            | Self::Context { session, .. }
            | Self::SetMode { session, .. }
            | Self::ToggleMode { session }
            | Self::ToggleFullwidth { session }
            | Self::SetFullwidth { session, .. }
            | Self::Focus { session, .. }
            | Self::CompositionTerminated { session }
            | Self::Caret { session, .. }
            | Self::Pick { session, .. }
            | Self::Pin { session, .. }
            | Self::Demote { session, .. }
            | Self::PickIndex { session, .. }
            | Self::Finalize { session }
            | Self::SelectIndex { session, .. }
            | Self::Page { session, .. }
            | Self::UiMode { session, .. }
            | Self::Expand { session }
            | Self::SetPageSize { session, .. }
            | Self::Goodbye { session }
            | Self::ScrollTo { session, .. }
            | Self::PinIndex { session, .. }
            | Self::DemoteIndex { session, .. }
            | Self::PickAt { session, .. }
            | Self::PinAt { session, .. }
            | Self::DemoteAt { session, .. }
            | Self::PickIndexAt { session, .. }
            | Self::PinIndexAt { session, .. }
            | Self::DemoteIndexAt { session, .. } => Some(*session),
            Self::CommitAck(batch) => Some(batch.session),
            Self::V1 { session, .. } => Some(*session),
            Self::ReloadConfig
            | Self::TogglePunct
            | Self::ExportUser
            | Self::ImportUser { .. }
            | Self::FuzzyStats
            | Self::Status
            | Self::Shutdown
            | Self::Ext { .. } => None,
        }
    }
}

/// Server → DLL。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Reply {
    /// 要写进文档的上屏文本(按序)。
    pub commits: Vec<String>,
    /// 与 commits 逐项对齐的片段身份/边界;旧路径暂时是未分配身份。
    /// 只有 v5 连接看得到这个字段。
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

impl ExtReply {
    /// 只在服务实际应用配置后确认。沿用已有 JSON 字段，不改变帧布局。
    pub fn reload(result: Result<(), String>) -> Self {
        match result {
            Ok(()) => Self {
                ok: true,
                value: serde_json::json!({"reloaded":true}),
                error: String::new(),
            },
            Err(error) => Self {
                ok: false,
                value: serde_json::json!({"reloaded":false}),
                error,
            },
        }
    }

    pub fn confirms_reload(&self) -> bool {
        self.ok && self.error.is_empty() && self.value["reloaded"] == true
    }
}

#[test]
fn reload_receipt_survives_postcard_and_rejects_empty_success() {
    for result in [Ok(()), Err("读取配置失败".to_string())] {
        let success = result.is_ok();
        let frame = encode(&ExtReply::reload(result)).unwrap();
        let reply: ExtReply = decode(&frame[4..]).unwrap();
        assert_eq!(reply.confirms_reload(), success);
        assert_eq!(reply.error.is_empty(), success);
    }
    assert!(
        !ExtReply {
            ok: true,
            ..Default::default()
        }
        .confirms_reload()
    );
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
        assert_eq!(fallback, super::default_pipe_name(PIPE_NAME));
        assert_eq!(
            super::pipe_name_v6_for_suffix(""),
            super::default_pipe_name(super::PIPE_NAME_V6)
        );
        assert!(!fallback.contains(".t"));
    }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod frame_tests;

#[cfg(test)]
#[path = "compat_tests.rs"]
mod compat_tests;

/// V1 event extensions. PageTicket stays process-local.
pub mod v1 {
    /// v5 Hello has no page. A nonzero marker negotiates paired key events.
    pub const PAIRED_KEYS: u64 = 0x4c59315f4b455953;
    use super::*;
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub enum Operation {
        Snapshot {
            document: u64,
            revision: u64,
            anchor: u64,
            position: u32,
        },
        Readings,
        Key {
            test: bool,
            sequence: u64,
            vk: u16,
            scan: u16,
            modifiers: u16,
            repeat: u16,
            key: KeyMsg,
        },
        Applied {
            meta: CommitBatchMeta,
            parts: Vec<RangePart>,
        },
        CancelWrite,
        Undo(RangePart),
        DeleteAuto,
        ProfileStatus,
    }
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RangePart {
        pub id: WireCommitId,
        pub ordinal: u32,
        pub utf16_len: u32,
        pub status: WireWriteProof,
        pub document: u64,
        pub revision: u64,
        pub anchor: u64,
        pub start: u32,
        pub end: u32,
    }
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PageTicket {
        pub connection: u64,
        pub instance: u64,
        pub page_id: u64,
        pub viewport_gen: u64,
        pub index: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Origin {
        Keyboard,
        Mouse,
        Uia,
        Host,
    }
}

#[cfg(test)]
mod v1_tests {
    use super::v1::PageTicket;

    #[test]
    fn v1_identity() {
        let ticket = PageTicket {
            connection: 1,
            instance: 2,
            page_id: 3,
            viewport_gen: 4,
            index: 0,
        };
        assert_ne!(
            ticket,
            PageTicket {
                viewport_gen: 5,
                ..ticket
            }
        );
        assert_ne!(
            ticket,
            PageTicket {
                instance: 3,
                ..ticket
            }
        );
    }
}
