//! 命名管道监听:多实例阻塞模式,每连接一个线程,长度前缀帧请求-应答。
//! 建法与青简 server 相同:CreateNamedPipeW + ConnectNamedPipe,句柄交给 `File` 管。
//!
//! 特权请求的授权边界在本文件:
//! - 安全描述符必须显式构造成功;失败直接拒绝建管道,绝不回退默认 DACL。
//! - 身份查询任何一步失败都按未验证处理,`Read` / `Manage` 一律拒绝。
//! - `Read` / `Manage` 都必须满足同用户、同登录会话、完整性 >= Medium、
//!   非 AppContainer/受限令牌、规范映像路径位于可信安装目录,且绑定到
//!   已采集身份的这一条连接;`Manage` 另要求映像名在工具白名单中。
//! - 纯决策逻辑集中在 `policy` 模块,不依赖 Win32,可单独做完整失败矩阵。

use std::fs::File;
use std::io::{self, BufReader, Write};
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_STATISTICS,
    TOKEN_USER, TokenIntegrityLevel, TokenIsAppContainer, TokenIsRestricted, TokenLogonSid,
    TokenStatistics, TokenUser,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{HRESULT, HSTRING, PWSTR};

use lueying_protocol::{
    LEGACY_PROTOCOL_VERSION, MANAGE_CLIENTS, PROTOCOL_VERSION, Privilege, Request,
    V4_PROTOCOL_VERSION,
};

use crate::imp::State;

// PKG11_SERVER_PURE_BEGIN
/// 平台无关的授权决策核心。这里只依赖 `std`,不出现任何 Win32 类型,
/// 因此 Linux 上也能把本段原样抽出跑完整身份/失败矩阵。
mod policy {
    /// 请求对应的最小授权层级。`Host` 是打字流,低完整性宿主也必须能打中文。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum AccessTier {
        Host,
        Read,
        Manage,
    }

    /// 一次连接上采集到的对端事实。`None` 表示该项查询失败或不可验证;
    /// 决策函数绝不把 `None` 折叠成“正常”。
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(crate) struct PeerFacts {
        /// 采集身份时的连接号;与当前连接不一致说明身份被错误复用。
        pub(crate) bound_conn: Option<u64>,
        /// 管道是否由显式安全描述符成功创建。失败时服务根本不会建管道,
        /// 这里仍保留字段,便于决策层对“描述符异常”做统一拒绝。
        pub(crate) security_descriptor_ok: bool,
        pub(crate) process_opened: bool,
        pub(crate) token_opened: bool,
        pub(crate) image_ok: bool,
        pub(crate) user_sid: Option<Vec<u8>>,
        pub(crate) service_user_sid: Option<Vec<u8>>,
        pub(crate) logon_session: Option<u64>,
        pub(crate) service_logon_session: Option<u64>,
        pub(crate) logon_sid: Option<Vec<u8>>,
        pub(crate) service_logon_sid: Option<Vec<u8>>,
        pub(crate) integrity_rid: Option<u32>,
        pub(crate) app_container: Option<bool>,
        pub(crate) restricted: Option<bool>,
        pub(crate) image_path: Option<String>,
        pub(crate) trusted_dir: Option<String>,
    }

    /// Windows 完整性级别 RID:Medium = 0x2000。
    pub(crate) const MEDIUM_INTEGRITY_RID: u32 = 0x2000;

    /// 管道显式 DACL。`P` = SE_DACL_PROTECTED(阻断继承 ACE)。
    /// 低信任允许位 `0x0012019B` 不含 `FILE_APPEND_DATA`(在管道上等于
    /// `FILE_CREATE_PIPE_INSTANCE`);deny ACE 再显式挡住 `0x4`。
    pub(crate) const PIPE_SDDL: &str = concat!(
        "D:P",
        "(D;;0x00000004;;;AC)",
        "(D;;0x00000004;;;S-1-15-2-2)",
        "(A;;0x0012019F;;;OW)",
        "(A;;0x0012019B;;;SY)",
        "(A;;0x0012019B;;;AC)",
        "(A;;0x0012019B;;;S-1-15-2-2)",
        "S:(ML;;NW;;;LW)"
    );

    /// 从 SID 原始字节取最后一个子权威。完整性级别 SID 的最后一个
    /// 子权威就是 RID;这里不调用 Win32,Linux 单测可覆盖。
    pub(crate) fn sid_last_subauthority(sid: &[u8]) -> Option<u32> {
        if sid.len() < 8 {
            return None;
        }
        let count = sid[1] as usize;
        let end = 8usize.checked_add(count.checked_mul(4)?)?;
        if count == 0 || sid.len() < end {
            return None;
        }
        let offset = 8 + (count - 1) * 4;
        Some(u32::from_le_bytes(sid[offset..offset + 4].try_into().ok()?))
    }

    /// SID → `S-1-...` 文本;只用于测试与诊断,生产决策比较原始字节。
    #[cfg(test)]
    pub(crate) fn sid_to_string(sid: &[u8]) -> Option<String> {
        if sid.len() < 8 {
            return None;
        }
        let revision = sid[0];
        let count = sid[1] as usize;
        let end = 8usize.checked_add(count.checked_mul(4)?)?;
        if sid.len() < end {
            return None;
        }
        let authority = u64::from_be_bytes([0, 0, sid[2], sid[3], sid[4], sid[5], sid[6], sid[7]]);
        let mut out = format!("S-{revision}-{authority}");
        for index in 0..count {
            let offset = 8 + index * 4;
            let sub = u32::from_le_bytes(sid[offset..offset + 4].try_into().ok()?);
            out.push('-');
            out.push_str(&sub.to_string());
        }
        Some(out)
    }

    /// 规范化 Windows 完整路径:去掉 `\\?\` 扩展前缀,统一分隔符,
    /// 逐段折叠 `.` / `..`,拒绝越根、ADS、控制字符、尾点/尾空格。
    /// 任何无法确定的结果都返回 `None`(调用方 fail-closed)。
    pub(crate) fn normalize_windows_path(path: &str) -> Option<String> {
        if path.is_empty() || path.contains('\0') {
            return None;
        }
        let mut text = path.replace('/', "\\");
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            // UNC 安装位置无法仅靠本机目录 ACL 证明可信,拒绝。
            let _ = rest;
            return None;
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            text = rest.to_string();
        }
        if text.starts_with(r"\\") {
            // UNC 远程路径:可信安装目录必须是本机盘符路径。
            return None;
        }
        let bytes = text.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
        {
            return None;
        }
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let mut parts: Vec<&str> = Vec::new();
        for part in text[3..].split('\\') {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." {
                if parts.pop().is_none() {
                    return None;
                }
                continue;
            }
            if part
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
            {
                return None;
            }
            if part.ends_with(' ') || part.ends_with('.') {
                return None;
            }
            parts.push(part);
        }
        if parts.is_empty() {
            Some(format!("{drive}:\\"))
        } else {
            Some(format!("{drive}:\\{}", parts.join("\\")))
        }
    }

    /// 规范完整路径是否位于可信目录之下(同目录不算)。
    pub(crate) fn path_under(image: &str, dir: &str) -> bool {
        let (Some(image), Some(dir)) = (normalize_windows_path(image), normalize_windows_path(dir))
        else {
            return false;
        };
        if dir.ends_with(":\\") {
            // 盘符根目录:image 只需同盘且多出至少一个分量。
            return image.len() > dir.len()
                && image[..2].eq_ignore_ascii_case(&dir[..2])
                && image.as_bytes()[2] == b'\\';
        }
        let dir = dir.trim_end_matches('\\');
        if dir.is_empty() || image.len() <= dir.len() {
            return false;
        }
        image.as_bytes()[dir.len()] == b'\\' && image[..dir.len()].eq_ignore_ascii_case(dir)
    }

    fn same_sid(left: &Option<Vec<u8>>, right: &Option<Vec<u8>>) -> bool {
        match (left, right) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        }
    }

    /// `Manage` 的允许映像名。名字只是绑定条件之一,不是授权依据。
    fn manage_name_allowed(image: &str, allowed: &[&str]) -> bool {
        let Some(path) = normalize_windows_path(image) else {
            return false;
        };
        let Some(name) = path.rsplit('\\').next() else {
            return false;
        };
        !name.is_empty() && allowed.iter().any(|tool| name.eq_ignore_ascii_case(tool))
    }

    /// 返回拒绝原因;`None` 才表示允许。`Host` 永不设限。
    pub(crate) fn deny_reason(
        peer: Option<&PeerFacts>,
        tier: AccessTier,
        connection: u64,
        manage_names: &[&str],
    ) -> Option<&'static str> {
        if tier == AccessTier::Host {
            return None;
        }
        let Some(peer) = peer else {
            return Some("客户端身份缺失");
        };
        if !peer.security_descriptor_ok {
            return Some("安全描述符未验证");
        }
        if peer.bound_conn != Some(connection) || connection == 0 {
            return Some("身份未绑定到当前连接");
        }
        if !peer.process_opened {
            return Some("无法打开客户端进程");
        }
        if !peer.token_opened {
            return Some("无法打开客户端令牌");
        }
        if !peer.image_ok {
            return Some("无法取得客户端映像路径");
        }
        if peer.user_sid.is_none() {
            return Some("客户端用户 SID 不可验证");
        }
        if peer.service_user_sid.is_none() {
            return Some("服务用户 SID 不可验证");
        }
        if !same_sid(&peer.user_sid, &peer.service_user_sid) {
            return Some("客户端与服务用户不一致");
        }
        if peer.logon_session.is_none() {
            return Some("客户端登录会话不可验证");
        }
        if peer.service_logon_session.is_none() {
            return Some("服务登录会话不可验证");
        }
        if peer.logon_session != peer.service_logon_session {
            return Some("客户端登录会话不一致");
        }
        if peer.logon_sid.is_none() {
            return Some("客户端登录会话 SID 不可验证");
        }
        if peer.service_logon_sid.is_none() {
            return Some("服务登录会话 SID 不可验证");
        }
        if !same_sid(&peer.logon_sid, &peer.service_logon_sid) {
            return Some("客户端登录会话 SID 不一致");
        }
        if peer.app_container.is_none() {
            return Some("客户端容器属性不可验证");
        }
        if peer.app_container == Some(true) {
            return Some("AppContainer 客户端");
        }
        if peer.restricted.is_none() {
            return Some("客户端受限属性不可验证");
        }
        if peer.restricted == Some(true) {
            return Some("受限令牌客户端");
        }
        let Some(integrity) = peer.integrity_rid else {
            return Some("完整性级别不可验证");
        };
        if integrity < MEDIUM_INTEGRITY_RID {
            return Some("完整性级别低于 Medium");
        }
        let Some(image) = peer.image_path.as_deref() else {
            return Some("规范映像路径不可验证");
        };
        if normalize_windows_path(image).is_none() {
            return Some("规范映像路径不可验证");
        }
        // Read 与 Manage 都绑定安装身份;仅 Manage 再要求工具名。
        let Some(dir) = peer.trusted_dir.as_deref() else {
            return Some("可信安装目录不可验证");
        };
        if !path_under(image, dir) {
            return Some("映像不在可信安装目录");
        }
        if tier == AccessTier::Manage && !manage_name_allowed(image, manage_names) {
            return Some("映像不是本产品工具");
        }
        None
    }
}
// PKG11_SERVER_PURE_END

use policy::{AccessTier, PeerFacts};

const BUFFER_SIZE: u32 = 64 * 1024;
/// 处理耗时超过这个值的请求记进服务日志。键入路径的常态是 10 ms 上下;
/// 超过通常是 8M/25M 推理或词典冷页,排障时拿它对齐宿主卡顿。
const SLOW_REQUEST_MS: u128 = 100;
/// 连接号只增不减;用于区分同一会话的重连与旧连接断开。
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// 线上版本。v5 正常服务;v4/v3 兼容监听器只在升级过渡期存在。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wire {
    V5,
    V4,
    V3,
}

impl Wire {
    /// 传给会话的协议版本标记;T05/T06 据此判断客户端是否支持写回证明。
    const fn version(self) -> u32 {
        match self {
            Self::V5 => PROTOCOL_VERSION,
            Self::V4 => V4_PROTOCOL_VERSION,
            Self::V3 => LEGACY_PROTOCOL_VERSION,
        }
    }
}

/// 阻塞主线程:循环建 v5 管道实例并等待连接。永不返回。
pub(super) fn listen(name: &str, state: Arc<State>) -> ! {
    listen_wire(name, state, Wire::V5, true)
}

/// 过渡期 v4 兼容监听器。旧 DLL 按 v4 结构编解码,内部统一转成 v5 请求。
pub(super) fn listen_v4(name: &str, state: Arc<State>) -> ! {
    // 兼容监听器抢不到名字(旧 Server 仍在跑)不能拖垮 v5 主服务。
    listen_wire(name, state, Wire::V4, false)
}

/// 过渡期 v3 兼容监听器。旧 DLL 按 v3 结构编解码,内部统一转成 v5 请求。
pub(super) fn listen_v3(name: &str, state: Arc<State>) -> ! {
    // 兼容监听器抢不到名字(旧 Server 仍在跑)不能拖垮 v5 主服务。
    listen_wire(name, state, Wire::V3, false)
}

fn listen_wire(name: &str, state: Arc<State>, wire: Wire, fatal_first: bool) -> ! {
    let wide: HSTRING = name.into();
    let mut first = true;
    loop {
        match create_instance(&wide, first) {
            Ok(stream) => {
                first = false;
                // 客户端在等待中消失;句柄随 File 释放,循环重建实例。
                if let Ok(file) = wait_client(stream) {
                    let state = Arc::clone(&state);
                    std::thread::spawn(move || serve(file, state, wire));
                }
            }
            Err(error) if first && fatal_first => {
                // 首实例要求独占创建:失败说明名字已被占用,或显式安全描述符
                // 构造失败。两种都必须退出——宁可服务不可用,也不把按键送进
                // 可疑对端,更不能用默认宽松 DACL 回退。
                eprintln!(
                    "管道首实例建立失败: {error}。同名管道已被占用或安全描述符构造失败,退出。"
                );
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!("管道实例建立失败: {error},5 秒后重试");
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }
    }
}

/// 建一个实例。句柄交给 `File` 管:对端关闭时 std 把 `ERROR_BROKEN_PIPE` 当 EOF。
/// `first` 要求独占创建(`FILE_FLAG_FIRST_PIPE_INSTANCE`),首实例抢不到名字即失败。
fn create_instance(name: &HSTRING, first: bool) -> io::Result<File> {
    // 显式最小 DACL,失败直接返回错误,绝不回退到默认宽松安全描述符。
    let (attributes, descriptor) = security_attributes()?;
    // 首实例独占创建:名字被占即失败;后续实例按普通方式补位。
    let open_mode = if first {
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        PIPE_ACCESS_DUPLEX
    };
    let handle = unsafe {
        CreateNamedPipeW(
            name,
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER_SIZE,
            BUFFER_SIZE,
            0,
            Some(&attributes),
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// `SECURITY_ATTRIBUTES` 与它指向的描述符要一起返回,调用方建完管道再释放。
///
/// DACL 设计(按最小权限):
/// - `OW`(对象所有者,即当前服务用户)给 `0x0012019F`:与低信任读写位
///   相同,仅多 `FILE_CREATE_PIPE_INSTANCE`,不含 `WRITE_DAC` / `WRITE_OWNER`。
///   服务本身要靠实例创建权建后续实例,这是唯一保留该权限的主体;去掉
///   改 DACL 的位,防止同用户低信任进程拿到写权限后重写 ACL。
/// - `SY` 只读写,不建实例。
/// - `AC`(所有应用包)与 `S-1-15-2-2`(所有受限应用包)只给
///   `0x0012019B` = 泛读 + 泛写去掉 `FILE_APPEND_DATA`;
///   在命名管道上 `FILE_APPEND_DATA` 就是 `FILE_CREATE_PIPE_INSTANCE`,
///   因此低信任客户端绝不能创建新实例。
/// - 额外用 deny ACE 对 `AC` / 受限应用包显式拒绝 `0x4`,即使它们同时
///   命中所有者 ACE,也拿不到实例创建权。
/// - 不给 Everyone / Authenticated Users 任何权限;非所有者用户完全连不上。
/// - 低完整性标签 `LW` + `NW`:非特权系统宿主(UWP/搜索)能读写,
///   但不能借完整性提升访问更高标签对象。
///
/// 残余边界:非 AppContainer 的同用户 Low IL 进程仍持有用户 SID,会命中
/// 所有者 ACE;Win32 DACL 没有可按完整性级别逐权限拒绝的主体。该情形已
/// 超出“同用户任意代码”信任边界,且 TSF 客户端会再核对服务端完整性/映像,
/// 低 IL 伪造实例拿不到按键。彻底隔离需要新端点/协议钩子(报告已列出)。
fn security_attributes() -> io::Result<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    let sddl = HSTRING::from(policy::PIPE_SDDL);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    };
    if let Err(error) = converted {
        if !descriptor.is_invalid() && descriptor.0 != std::ptr::null_mut() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(descriptor.0)));
            }
        }
        // 关键:P0 fail-closed。这里返回错误,调用方拒绝创建管道,
        // 不提供任何“默认安全描述符”降级路径。
        return Err(io::Error::other(format!(
            "构造管道安全描述符失败,拒绝创建管道: {error}"
        )));
    }
    if descriptor.is_invalid() || descriptor.0 == std::ptr::null_mut() {
        return Err(io::Error::other(
            "构造管道安全描述符失败: 返回空描述符,拒绝创建管道",
        ));
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    Ok((attributes, descriptor))
}

/// 服务进程自己的 SID 与登录会话。查询失败保持 `None`,特权请求 fail-closed。
#[derive(Clone, Default)]
struct ServiceIdentity {
    user_sid: Option<Vec<u8>>,
    logon_session: Option<u64>,
    logon_sid: Option<Vec<u8>>,
}

static SERVICE_IDENTITY: OnceLock<ServiceIdentity> = OnceLock::new();
static TRUSTED_DIR: OnceLock<Option<String>> = OnceLock::new();

fn service_identity() -> &'static ServiceIdentity {
    SERVICE_IDENTITY.get_or_init(|| {
        let mut token = HANDLE::default();
        let process = unsafe { GetCurrentProcess() };
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.is_err() {
            return ServiceIdentity::default();
        }
        let token = OwnedHandle::new(token);
        let Some(token) = token else {
            return ServiceIdentity::default();
        };
        ServiceIdentity {
            user_sid: token_user_sid(token.0),
            logon_session: token_logon_session(token.0),
            logon_sid: token_logon_sid(token.0),
        }
    })
}

/// 可信安装目录:服务端可执行文件所在目录。`Manage` 的规范映像路径
/// 必须位于该目录下;无法解析时保持 `None`,所有 `Manage` 被拒。
fn trusted_install_dir() -> Option<&'static str> {
    TRUSTED_DIR
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let parent = exe.parent()?;
            let canonical = parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf());
            Some(canonical.to_string_lossy().into_owned())
        })
        .as_deref()
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        (!handle.is_invalid()).then_some(Self(handle))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn token_buffer(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u8>> {
    let mut length = 0u32;
    // 第一次只取所需长度;失败(INSUFFICIENT_BUFFER)是预期路径。
    let _ = unsafe { GetTokenInformation(token, class, None, 0, &mut length) };
    if length == 0 || length > 64 * 1024 {
        return None;
    }
    let mut buffer = vec![0u8; length as usize];
    unsafe {
        GetTokenInformation(
            token,
            class,
            Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
            length,
            &mut length,
        )
    }
    .ok()?;
    buffer.truncate(length as usize);
    Some(buffer)
}

fn copy_sid(buffer: &[u8], sid: PSID) -> Option<Vec<u8>> {
    if sid.is_invalid() {
        return None;
    }
    let length = unsafe { GetLengthSid(sid) } as usize;
    if length == 0 || length > 1024 {
        return None;
    }
    // 防御性校验:SID 必须完整落在 GetTokenInformation 返回的缓冲区内。
    let base = buffer.as_ptr() as usize;
    let start = sid.0 as usize;
    let end = start.checked_add(length)?;
    if start < base || end > base.checked_add(buffer.len())? {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(sid.0 as *const u8, length) }.to_vec())
}

fn token_user_sid(token: HANDLE) -> Option<Vec<u8>> {
    let buffer = token_buffer(token, TokenUser)?;
    if buffer.len() < size_of::<TOKEN_USER>() {
        return None;
    }
    let user = unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER) };
    copy_sid(&buffer, user.User.Sid)
}

fn token_logon_session(token: HANDLE) -> Option<u64> {
    let buffer = token_buffer(token, TokenStatistics)?;
    if buffer.len() < size_of::<TOKEN_STATISTICS>() {
        return None;
    }
    let statistics =
        unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_STATISTICS) };
    let luid = statistics.AuthenticationId;
    Some(((luid.HighPart as u32 as u64) << 32) | u64::from(luid.LowPart))
}

/// 登录会话 SID(`TokenLogonSid`)是会话内唯一的服务登录 SID;
/// 与 AuthenticationId 一起校验,避免只换 LUID 或只换 SID 的伪造。
fn token_logon_sid(token: HANDLE) -> Option<Vec<u8>> {
    let buffer = token_buffer(token, TokenLogonSid)?;
    if buffer.len() < size_of::<TOKEN_GROUPS>() {
        return None;
    }
    let groups = unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_GROUPS) };
    if groups.GroupCount == 0 {
        return None;
    }
    copy_sid(&buffer, groups.Groups[0].Sid)
}

fn token_integrity(token: HANDLE) -> Option<u32> {
    let buffer = token_buffer(token, TokenIntegrityLevel)?;
    if buffer.len() < size_of::<TOKEN_MANDATORY_LABEL>() {
        return None;
    }
    let label =
        unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
    let sid = copy_sid(&buffer, label.Label.Sid)?;
    policy::sid_last_subauthority(&sid)
}

fn token_bool(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<bool> {
    let buffer = token_buffer(token, class)?;
    if buffer.len() < 4 {
        return None;
    }
    Some(u32::from_ne_bytes(buffer[..4].try_into().ok()?) != 0)
}

/// 读取客户端身份。PID/PID 句柄/token 任意一步失败都保留为 `None` 或
/// `false`,由 `policy::deny_reason` 对 `Read` / `Manage` 明确拒绝;
/// 绝不把查询失败折叠成“非 AppContainer / 正常进程”。
fn client_identity(file: &File, conn: u64) -> Option<PeerFacts> {
    let mut pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(HANDLE(file.as_raw_handle()), &mut pid) }.is_err()
        || pid == 0
    {
        return None;
    }
    let service = service_identity();
    let mut facts = PeerFacts {
        bound_conn: Some(conn),
        // 能走到 serve 说明 CreateNamedPipeW 已用显式安全描述符成功创建。
        security_descriptor_ok: true,
        service_user_sid: service.user_sid.clone(),
        service_logon_session: service.logon_session,
        service_logon_sid: service.logon_sid.clone(),
        trusted_dir: trusted_install_dir().map(str::to_owned),
        ..PeerFacts::default()
    };
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => {
            facts.process_opened = true;
            OwnedHandle(process)
        }
        Err(_) => return Some(facts),
    };
    let mut buf = [0u16; 32_768];
    let mut len = buf.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok()
        && len > 0
        && len as usize <= buf.len()
    {
        facts.image_ok = true;
        facts.image_path = Some(String::from_utf16_lossy(&buf[..len as usize]));
    }
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }.is_ok() {
        if let Some(token) = OwnedHandle::new(token) {
            facts.token_opened = true;
            facts.user_sid = token_user_sid(token.0);
            facts.logon_session = token_logon_session(token.0);
            facts.logon_sid = token_logon_sid(token.0);
            facts.integrity_rid = token_integrity(token.0);
            facts.app_container = token_bool(token.0, TokenIsAppContainer);
            facts.restricted = token_bool(token.0, TokenIsRestricted);
        }
    }
    Some(facts)
}

fn access_tier(privilege: Privilege) -> AccessTier {
    match privilege {
        Privilege::Host => AccessTier::Host,
        Privilege::Read => AccessTier::Read,
        Privilege::Manage => AccessTier::Manage,
    }
}

/// 阻塞等一个客户端连上这个实例。
fn wait_client(stream: File) -> io::Result<File> {
    let handle = HANDLE(stream.as_raw_handle());
    // 客户端在建实例与 ConnectNamedPipe 之间就连上了也算成功。
    if let Err(error) = unsafe { ConnectNamedPipe(handle, None) }
        && error.code() != HRESULT::from(ERROR_PIPE_CONNECTED)
    {
        return Err(io::Error::other(error));
    }
    Ok(stream)
}

fn serve(file: File, state: Arc<State>, wire: Wire) {
    let conn = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
    // 识别客户端:键盘数据的来源进程,日志排查与特权请求分级用。
    let mut pid = 0u32;
    if unsafe { GetNamedPipeClientProcessId(HANDLE(file.as_raw_handle()), &mut pid) }.is_ok() {
        println!("管道客户端 pid={pid}");
    }
    // 身份在本连接建立时采集一次,并绑定 conn;后续请求复用同一份事实。
    let identity = client_identity(&file, conn);
    let mut writer = match file.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut reader = BufReader::new(file);
    let mut session = None;
    // 单帧上限:对端不发完整帧也不能把内存撑爆;半帧不能当成下一条
    // 请求,直接断线。
    while let Ok(body) = lueying_protocol::read_frame(&mut reader) {
        let request = match wire {
            Wire::V5 => lueying_protocol::decode::<Request>(&body).ok(),
            // v4 体先按冻结结构解码,再转换;新 DLL 不会把 v5 报文写进这条连接。
            Wire::V4 => lueying_protocol::decode::<lueying_protocol::v4::V4Request>(&body)
                .ok()
                .map(Request::from),
            // v3 体先按旧结构解码,再转换;新 DLL 不会把 v5 报文写进这条连接。
            Wire::V3 => lueying_protocol::decode::<lueying_protocol::v3::V3Request>(&body)
                .ok()
                .map(lueying_protocol::v3::V3Request::into_current),
        };
        // 变体名留作慢请求日志;request 马上要被 handle 消费掉。
        let kind = request.as_ref().map(|req| req.kind());
        // Hello 处理后会话才建立,之后把连接使用的线上版本记到会话上。
        let hello_session = match request.as_ref() {
            Some(Request::Hello { session, .. }) => Some(*session),
            _ => None,
        };
        // Hello 与连接绑定:同一会话重连后,旧连接断开不能删掉新会话。
        if let Some(Request::Hello {
            session: hello_session,
            ..
        }) = request.as_ref()
        {
            state
                .conns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(*hello_session, conn);
            session = Some(*hello_session);
        }
        // 正常下线立即解除连接绑定;旧连接的断开回调不能再清理已重连的会话。
        if let Some(Request::Goodbye {
            session: gone_session,
        }) = request.as_ref()
        {
            let mut conns = state.conns.lock().unwrap_or_else(|p| p.into_inner());
            if conns.get(gone_session) == Some(&conn) {
                conns.remove(gone_session);
            }
        }
        let started = std::time::Instant::now();
        // 铁律:身份缺失/查询失败/描述符异常对 Read 与 Manage 一律拒绝;
        // Host(打字流)不设限,低完整性系统宿主必须能打中文。
        let denied = request.as_ref().and_then(|req| {
            policy::deny_reason(
                identity.as_ref(),
                access_tier(req.privilege()),
                conn,
                MANAGE_CLIENTS,
            )
        });
        let mut reply = if let Some(reason) = denied {
            let privilege = request
                .as_ref()
                .map(|req| format!("{:?}", req.privilege()))
                .unwrap_or_default();
            println!("拒绝 {privilege} 请求({reason}):pid={pid}");
            crate::imp::neutral(&state)
        } else {
            request
                .map(|req| {
                    // 单个坏请求不能带崩常驻服务;回一个不改文档、不改模式的中性应答。
                    catch_unwind(AssertUnwindSafe(|| crate::imp::handle(&state, req)))
                        .unwrap_or_else(|payload| {
                            // 服务日志已接到文件,panic 内容要落盘,否则只剩一句「出错了」。
                            let msg = payload
                                .downcast_ref::<&str>()
                                .copied()
                                .or(payload.downcast_ref::<String>().map(String::as_str))
                                .unwrap_or("<非字符串 panic>");
                            eprintln!("请求处理 panic,已回中性应答:{msg}");
                            crate::imp::neutral(&state)
                        })
                })
                .unwrap_or_else(|| crate::imp::neutral(&state))
        };
        let elapsed = started.elapsed().as_millis();
        if elapsed >= SLOW_REQUEST_MS {
            // 只留变体名,别把整条按键灌进日志。
            println!("慢请求 {} 用了 {elapsed} ms", kind.unwrap_or("?"));
        }
        // 会话拿到连接版本;后续请求(T05/T06)据此判断客户端是否支持写回证明。
        if let Some(hello_session) = hello_session
            && let Some(handle) = state.session(hello_session)
        {
            handle.lock().set_wire_version(wire.version());
        }
        // 坏帧不中断连接:回中性应答,帧界由长度前缀保证,后续帧照常解。
        // v3/v4 连接只写旧结构,不能把 v5 新增字段塞给旧客户端。
        let sent = match wire {
            Wire::V5 => {
                // v5 应答的片段元数据必须与 commits 逐项对齐;旧路径只填了
                // commits 时在这里补齐未分配身份,T05 之后换成真实提交 ID。
                reply.align_commit_parts();
                lueying_protocol::encode(&reply)
            }
            Wire::V4 => lueying_protocol::encode(&lueying_protocol::v4::V4Reply::from(reply)),
            Wire::V3 => lueying_protocol::encode(&lueying_protocol::v3::V3Reply::from(reply)),
        }
        .is_ok_and(|frame| writer.write_all(&frame).is_ok() && writer.flush().is_ok());
        // Shutdown 的收尾已经完成:应答写出(或对端已断开写不出去)后立即
        // 退出,不再睡固定时长赌管道把字节送出去;helper 等的是本进程句柄。
        if crate::imp::request::shutdown_ready() {
            std::process::exit(0);
        }
        if !sent {
            break;
        }
    }
    // 宿主崩溃/被结束不会发 Goodbye;连接断开即清理会话,词典与重排缓存不常驻。
    if let Some(session) = session {
        let mut conns = state.conns.lock().unwrap_or_else(|p| p.into_inner());
        if conns.get(&session) == Some(&conn) {
            conns.remove(&session);
            drop(conns);
            println!("会话 {session} 连接断开,清理");
            let _ = crate::imp::handle(&state, Request::Goodbye { session });
        }
    }
}

// PKG11_SERVER_TESTS_BEGIN
#[cfg(test)]
mod tests {
    use super::policy::{
        AccessTier, MEDIUM_INTEGRITY_RID, PIPE_SDDL, PeerFacts, deny_reason,
        normalize_windows_path, path_under, sid_last_subauthority, sid_to_string,
    };

    const ITERATIONS: usize = 128;
    const MANAGE: &[&str] = &["lueying-settings.exe", "lueying.exe", "lueying-user.exe"];
    const TRUSTED: &str = r"C:\Program Files\Lueying";
    const SETTINGS: &str = r"C:\Program Files\Lueying\lueying-settings.exe";

    fn sid(authority: [u8; 6], subs: &[u32]) -> Vec<u8> {
        let mut bytes = vec![1, subs.len() as u8];
        bytes.extend_from_slice(&authority);
        for sub in subs {
            bytes.extend_from_slice(&sub.to_le_bytes());
        }
        bytes
    }

    fn user_sid() -> Vec<u8> {
        sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 1001])
    }

    fn other_user_sid() -> Vec<u8> {
        sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 1002])
    }

    fn valid_peer() -> PeerFacts {
        PeerFacts {
            bound_conn: Some(7),
            security_descriptor_ok: true,
            process_opened: true,
            token_opened: true,
            image_ok: true,
            user_sid: Some(user_sid()),
            service_user_sid: Some(user_sid()),
            logon_session: Some(0x1234_5678_9abc),
            service_logon_session: Some(0x1234_5678_9abc),
            logon_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001])),
            service_logon_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001])),
            integrity_rid: Some(MEDIUM_INTEGRITY_RID),
            app_container: Some(false),
            restricted: Some(false),
            image_path: Some(SETTINGS.to_string()),
            trusted_dir: Some(TRUSTED.to_string()),
        }
    }

    #[derive(Default)]
    struct Metrics {
        runs: usize,
        unauthorized_privilege_success: usize,
        denied_without_reason: usize,
    }

    /// 每个组合连跑 ITERATIONS 次;期望拒绝的组合只要有一次被放行就失败。
    fn check(
        metrics: &mut Metrics,
        tier: AccessTier,
        peer: Option<&PeerFacts>,
        expect_denied: bool,
        label: &str,
    ) {
        for iteration in 0..ITERATIONS {
            let reason = deny_reason(peer, tier, 7, MANAGE);
            metrics.runs += 1;
            if expect_denied {
                if reason.is_none() {
                    metrics.unauthorized_privilege_success += 1;
                    panic!("{label}: 第 {iteration} 次未授权请求被放行");
                }
                if reason.is_none_or(str::is_empty) {
                    metrics.denied_without_reason += 1;
                    panic!("{label}: 第 {iteration} 次拒绝没有明确原因");
                }
            } else if reason.is_some() {
                panic!("{label}: 第 {iteration} 次合法请求被拒绝: {reason:?}");
            }
        }
    }

    #[test]
    fn identity_failure_matrix_is_fail_closed_100x() {
        let mut metrics = Metrics::default();
        // 打字流永不设限:身份缺失、身份异常、受限宿主都必须能直通。
        check(&mut metrics, AccessTier::Host, None, false, "Host/无身份");
        let mut broken = valid_peer();
        broken.app_container = Some(true);
        broken.restricted = Some(true);
        broken.integrity_rid = Some(0x1000);
        check(
            &mut metrics,
            AccessTier::Host,
            Some(&broken),
            false,
            "Host/低信任身份",
        );

        // identity == None 曾因 `identity.as_ref()?` 被当成“无拒绝原因”。
        check(&mut metrics, AccessTier::Read, None, true, "Read/身份缺失");
        check(
            &mut metrics,
            AccessTier::Manage,
            None,
            true,
            "Manage/身份缺失",
        );

        let mut cases: Vec<(&str, Box<dyn Fn(&mut PeerFacts)>)> = vec![
            ("描述符异常", Box::new(|p| p.security_descriptor_ok = false)),
            ("连接绑定错误", Box::new(|p| p.bound_conn = Some(8))),
            ("连接绑定缺失", Box::new(|p| p.bound_conn = None)),
            ("进程打不开", Box::new(|p| p.process_opened = false)),
            ("令牌打不开", Box::new(|p| p.token_opened = false)),
            ("映像查询失败", Box::new(|p| p.image_ok = false)),
            ("用户 SID 缺失", Box::new(|p| p.user_sid = None)),
            ("服务 SID 缺失", Box::new(|p| p.service_user_sid = None)),
            (
                "异用户 SID",
                Box::new(|p| p.user_sid = Some(other_user_sid())),
            ),
            ("登录会话缺失", Box::new(|p| p.logon_session = None)),
            ("服务会话缺失", Box::new(|p| p.service_logon_session = None)),
            ("异登录会话", Box::new(|p| p.logon_session = Some(99))),
            ("登录会话 SID 缺失", Box::new(|p| p.logon_sid = None)),
            (
                "服务会话 SID 缺失",
                Box::new(|p| p.service_logon_sid = None),
            ),
            (
                "异登录会话 SID",
                Box::new(|p| {
                    p.logon_sid = Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2002]))
                }),
            ),
            ("容器属性缺失", Box::new(|p| p.app_container = None)),
            ("AppContainer", Box::new(|p| p.app_container = Some(true))),
            ("受限属性缺失", Box::new(|p| p.restricted = None)),
            ("受限令牌", Box::new(|p| p.restricted = Some(true))),
            ("完整性缺失", Box::new(|p| p.integrity_rid = None)),
            ("Low IL", Box::new(|p| p.integrity_rid = Some(0x1000))),
            ("Untrusted IL", Box::new(|p| p.integrity_rid = Some(0x0000))),
            ("映像路径缺失", Box::new(|p| p.image_path = None)),
            (
                "映像路径不可规范",
                Box::new(|p| p.image_path = Some(r"\\?\UNC\evil\share\x.exe".into())),
            ),
            ("可信安装目录缺失", Box::new(|p| p.trusted_dir = None)),
            (
                "映像在可信安装目录外",
                Box::new(|p| p.image_path = Some(r"C:\Users\Public\tool.exe".into())),
            ),
        ];
        for (label, mutate) in &mut cases {
            let mut peer = valid_peer();
            mutate(&mut peer);
            check(
                &mut metrics,
                AccessTier::Read,
                Some(&peer),
                true,
                &format!("Read/{label}"),
            );
            check(
                &mut metrics,
                AccessTier::Manage,
                Some(&peer),
                true,
                &format!("Manage/{label}"),
            );
        }

        // 合法身份:Read/Manage 放行;Manage 还要求工具名。
        let good = valid_peer();
        check(
            &mut metrics,
            AccessTier::Read,
            Some(&good),
            false,
            "Read/合法",
        );
        check(
            &mut metrics,
            AccessTier::Manage,
            Some(&good),
            false,
            "Manage/合法",
        );
        assert_eq!(metrics.unauthorized_privilege_success, 0);
        assert_eq!(metrics.denied_without_reason, 0);
        assert!(metrics.runs >= 100, "矩阵次数不足: {}", metrics.runs);
        println!(
            "server identity matrix: runs={} unauthorized_privilege_success={} denied_without_reason={}",
            metrics.runs, metrics.unauthorized_privilege_success, metrics.denied_without_reason
        );
    }

    #[test]
    fn forged_basename_and_traversal_can_never_manage_100x() {
        let mut metrics = Metrics::default();
        let forged = [
            (
                "同用户伪造同名 basename",
                r"C:\Users\Public\lueying-settings.exe",
            ),
            (
                "相对路径逃逸",
                r"C:\Program Files\Lueying\..\..\Users\Public\lueying-settings.exe",
            ),
            (
                "ADS 伪装",
                r"C:\Program Files\Lueying\lueying-settings.exe:evil",
            ),
            (
                "尾点伪装",
                r"C:\Program Files\Lueying\lueying-settings.exe.",
            ),
            (
                "尾空格伪装",
                r"C:\Program Files\Lueying\lueying-settings.exe ",
            ),
            (
                "可信目录前缀伪装",
                r"C:\Program Files\Lueying-evil\lueying-settings.exe",
            ),
            ("UNC 远程安装位", r"\\evil\share\lueying-settings.exe"),
            ("非工具名", r"C:\Program Files\Lueying\notepad.exe"),
        ];
        for (label, image) in forged {
            let mut peer = valid_peer();
            peer.image_path = Some(image.to_string());
            check(&mut metrics, AccessTier::Manage, Some(&peer), true, label);
        }
        // 可信目录内多一级子目录仍可;`..` 折回可信根也可以。
        let mut nested = valid_peer();
        nested.image_path = Some(r"C:\Program Files\Lueying\bin\..\lueying-settings.exe".into());
        check(
            &mut metrics,
            AccessTier::Manage,
            Some(&nested),
            false,
            "可信目录规范化",
        );
        let mut extended = valid_peer();
        extended.image_path = Some(r"\\?\C:\Program Files\Lueying\lueying-settings.exe".into());
        check(
            &mut metrics,
            AccessTier::Manage,
            Some(&extended),
            false,
            "扩展前缀规范化",
        );
        assert_eq!(metrics.unauthorized_privilege_success, 0);
        assert!(metrics.runs >= 100);
        println!(
            "server path matrix: runs={} unauthorized_privilege_success={}",
            metrics.runs, metrics.unauthorized_privilege_success
        );
    }

    #[test]
    fn pipe_acl_policy_stays_minimal_100x() {
        for _ in 0..ITERATIONS {
            assert!(PIPE_SDDL.starts_with("D:P"), "DACL 必须受保护,阻断继承");
            for broad in [
                "(A;;GA;;;AC)",
                "(A;;GA;;;S-1-15-2-2)",
                "(A;;FA;;;AC)",
                "(A;;FA;;;S-1-15-2-2)",
                "(A;;GA;;;WD)",
                "(A;;GA;;;AU)",
                "(A;;0x001201FF;;;AC)",
                "(A;;0x001201FF;;;S-1-15-2-2)",
            ] {
                assert!(!PIPE_SDDL.contains(broad), "DACL 过宽: {broad}");
            }
            assert!(PIPE_SDDL.contains("(D;;0x00000004;;;AC)"));
            assert!(PIPE_SDDL.contains("(D;;0x00000004;;;S-1-15-2-2)"));
            assert!(PIPE_SDDL.contains("(A;;0x0012019B;;;AC)"));
            assert!(PIPE_SDDL.contains("(A;;0x0012019B;;;S-1-15-2-2)"));
            // 所有者保留实例创建位,但不含 WRITE_DAC/WRITE_OWNER。
            assert!(PIPE_SDDL.contains("(A;;0x0012019F;;;OW)"));
        }
    }

    #[test]
    fn path_and_sid_helpers_are_deterministic() {
        assert_eq!(
            normalize_windows_path(r"C:\A\B\..\C\file.exe").as_deref(),
            Some(r"C:\A\C\file.exe")
        );
        assert_eq!(
            normalize_windows_path(r"\\?\C:/A/file.exe").as_deref(),
            Some(r"C:\A\file.exe")
        );
        assert_eq!(normalize_windows_path(r"C:\A\..\..\file.exe"), None);
        assert_eq!(normalize_windows_path(r"\\?\UNC\server\share\x.exe"), None);
        assert!(path_under(r"C:\A\B\x.exe", r"C:\A"));
        assert!(!path_under(r"C:\AB\x.exe", r"C:\A"));
        assert!(!path_under(r"C:\A", r"C:\A"));
        assert!(path_under(r"C:\x.exe", r"C:\"));
        let sid = sid([0, 0, 0, 0, 0, 16], &[0x2000]);
        assert_eq!(sid_last_subauthority(&sid), Some(0x2000));
        assert_eq!(sid_to_string(&sid).as_deref(), Some("S-1-16-8192"));
    }
}
// PKG11_SERVER_TESTS_END
