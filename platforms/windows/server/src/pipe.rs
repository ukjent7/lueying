//! 命名管道监听:多实例阻塞模式,每连接一个线程,长度前缀帧请求-应答。
//! 建法与青简 server 相同:CreateNamedPipeW + ConnectNamedPipe,句柄交给 `File` 管。
//!
//! 特权请求的授权边界在本文件:
//! - 安全描述符必须显式构造成功;失败直接拒绝建管道,绝不回退默认 DACL。
//! - 身份查询任何一步失败都按未验证处理,`Read` / `Manage` 一律拒绝。
//! - 能力位分三条独立授权线:基础输入、个人读写/学习、管理。受限宿主、
//!   低完整性、AppContainer、旧协议(v3/v4)只拿到基础输入位,**不能**
//!   借「打字流不设限」的 Host 例外读个人证据、学习或管理。
//! - `Read` / `Manage` 与个人读写都必须满足同用户、同登录会话、完整性
//!   >= Medium、非 AppContainer/受限令牌、规范映像路径位于可信安装目录,
//!   且绑定到已采集身份的这一条连接;`Manage` 另要求映像名在工具白名单中。
//! - 先完成对端身份与能力位验证,再更新连接表/会话表;未验证连接不能替换
//!   已有会话。
//! - 纯决策逻辑集中在 `policy` 模块,不依赖 Win32,可单独做完整失败矩阵。
//! - 同用户任意代码仍在本机信任边界之内;这里不声称可抵抗本机完全失陷,
//!   最终文件身份/可信路径校验留了显式替换点。

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader, Write};
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_CONNECTED, FILETIME, HANDLE, HLOCAL, LocalFree,
};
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
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{HRESULT, HSTRING, PWSTR};

use lueying_protocol::{
    LEGACY_PROTOCOL_VERSION, MANAGE_CLIENTS, PIPE_NAME_V6, PROTOCOL_VERSION, Privilege, Reply,
    Request, V4_PROTOCOL_VERSION, V6_PROTOCOL_VERSION, V6Reply, V6Request, V6Server, V6Status,
};

use crate::imp::State;

// PKG11_SERVER_PURE_BEGIN
/// 平台无关的授权决策核心。这里只依赖 `std`,不出现任何 Win32 类型,
/// 因此 Linux 上也能把本段原样抽出跑完整身份/失败矩阵。
pub(crate) mod policy {
    use std::collections::{HashMap, HashSet};

    use lueying_protocol::CapabilitySet;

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
        /// 内核核实的客户端 PID 与进程创建时间(FILETIME)。
        /// 两者一起构成进程实例身份,重连时必须完全相同。
        pub(crate) process_pid: Option<u32>,
        pub(crate) process_creation: Option<u64>,
        /// 最终身份已核:同一进程句柄、同一 PID 与创建时间,映像路径可规范。
        /// 管理请求必须另过这一项;未证实一律关闭。
        pub(crate) final_identity_ok: bool,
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

    /// 对端身份校验(不含能力位)。`require_tool` 为真是 `Manage` 的额外
    /// 工具映像名条件;个人读写与只读只要完整身份。
    fn identity_reason(
        peer: Option<&PeerFacts>,
        connection: u64,
        require_install_dir: bool,
        require_tool: bool,
        manage_names: &[&str],
    ) -> Option<&'static str> {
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
        // Read/Manage 绑定产品安装身份;个人读写只要求同用户、同登录会话、
        // 完整性 >= Medium、非容器/受限令牌与规范映像路径。TSF 宿主进程通常
        // 是普通应用(如 notepad.exe),不能被误判成「非产品工具」而丢掉个人
        // 通道;低完整性/AppContainer/受限令牌已经在上面的检查里被拒。
        if require_install_dir {
            let Some(dir) = peer.trusted_dir.as_deref() else {
                return Some("可信安装目录不可验证");
            };
            if !image_identity_is_trusted(image, dir) {
                return Some("映像不在可信安装目录");
            }
        }
        if require_tool && !peer.final_identity_ok {
            return Some("最终进程身份未证实");
        }
        if require_tool && !manage_name_allowed(image, manage_names) {
            return Some("映像不是本产品工具");
        }
        None
    }

    /// 最终文件身份/可信安装路径的预留接口。
    ///
    /// 当前实现仍只做规范路径的父目录校验:Windows 原生落地时应在这里
    /// 换成按最终句柄核卷序列号、文件 ID、所有者与重解析点后的可信对象。
    /// 在此之前,**同用户任意代码**仍在这条路径的能力边界之外;本模块不
    /// 声称可抵抗本机完全失陷,只阻止未验证/低信任对端拿到个人与管理能力。
    pub(crate) fn image_identity_is_trusted(image: &str, dir: &str) -> bool {
        path_under(image, dir)
    }

    /// 对端身份分类。完全未知的连接不入表;已识别的受限宿主只拿基础输入。
    ///
    /// * `Unknown`:任何一项关键事实缺失/不一致,或没有内核核实的 PID +
    ///   进程创建时间。调用方必须拒绝 Hello,绝不把失败折叠成正常。
    /// * `Restricted`:身份完整但低完整性/AppContainer/受限令牌;安全打字。
    /// * `Verified`:同用户、同登录会话、Medium+、非容器/受限令牌,
    ///   且映像路径可规范。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum PeerClass {
        Unknown,
        Restricted,
        Verified,
    }

    pub(crate) fn peer_class(peer: Option<&PeerFacts>, connection: u64) -> PeerClass {
        let Some(peer) = peer else {
            return PeerClass::Unknown;
        };
        if !peer.security_descriptor_ok
            || peer.bound_conn != Some(connection)
            || connection == 0
            || !peer.process_opened
            || !peer.token_opened
            || !peer.image_ok
            || peer.user_sid.is_none()
            || peer.service_user_sid.is_none()
            || !same_sid(&peer.user_sid, &peer.service_user_sid)
            || peer.logon_session.is_none()
            || peer.service_logon_session.is_none()
            || peer.logon_session != peer.service_logon_session
            || peer.logon_sid.is_none()
            || peer.service_logon_sid.is_none()
            || !same_sid(&peer.logon_sid, &peer.service_logon_sid)
            || peer.integrity_rid.is_none()
            || peer.app_container.is_none()
            || peer.restricted.is_none()
            || peer.process_pid.is_none()
            || peer.process_creation.is_none()
            || peer.process_creation == Some(0)
            || peer
                .image_path
                .as_deref()
                .is_none_or(|image| normalize_windows_path(image).is_none())
        {
            return PeerClass::Unknown;
        }
        if peer.app_container == Some(true)
            || peer.restricted == Some(true)
            || peer
                .integrity_rid
                .is_some_and(|rid| rid < MEDIUM_INTEGRITY_RID)
        {
            PeerClass::Restricted
        } else {
            PeerClass::Verified
        }
    }

    /// 内核进程实例身份;同 PID 不同创建时间视为不同进程。
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
    pub(crate) struct ProcessIdentity {
        pub(crate) pid: u32,
        pub(crate) creation: u64,
    }

    /// 一条连接的会话所有权记录。
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct OwnerRecord {
        pub(crate) session: u64,
        pub(crate) connection: u64,
        /// 会话实例代次(服务进程内单调)。
        pub(crate) instance: u64,
        /// 内核核实的客户端进程实例身份。
        pub(crate) process: ProcessIdentity,
        pub(crate) wire_version: u32,
        /// v6 服务端签发的连接/实例号;旧协议为 0。
        pub(crate) v6_connection: u64,
        pub(crate) v6_instance: u64,
    }

    /// 所有权安装失败原因;只进日志。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum OwnerError {
        /// 这条连接已经绑定另一个会话(一连接一会话)。
        ConnectionBusy,
        /// 旧会话仍由存活连接持有。
        OwnerAlive,
        /// 同会话号但进程实例身份不同。
        ProcessMismatch,
        /// 实例代次没有前进,或目标由进程内/回落会话持有。
        Stale,
    }

    impl OwnerError {
        pub(crate) const fn as_str(self) -> &'static str {
            match self {
                Self::ConnectionBusy => "连接已绑定其它会话",
                Self::OwnerAlive => "会话仍由存活连接持有",
                Self::ProcessMismatch => "进程实例身份不一致",
                Self::Stale => "实例代次未前进或会话由进程内持有",
            }
        }
    }

    /// 会话所有权表。Hello 一次临界区安装 owner 与句柄;替换/断线/Goodbye
    /// 都只按 `(session, connection, instance)` 三元组条件更新。
    #[derive(Clone, Debug, Default)]
    pub(crate) struct OwnerTable {
        by_session: HashMap<u64, OwnerRecord>,
        by_connection: HashMap<u64, u64>,
        live: HashSet<u64>,
    }

    impl OwnerTable {
        pub(crate) fn register(&mut self, connection: u64) {
            self.live.insert(connection);
        }

        pub(crate) fn resolve(&self, session: u64) -> Option<OwnerRecord> {
            self.by_session.get(&session).copied()
        }

        /// 只检查不修改。调用方在构造会话/签发票之前先过这里。
        pub(crate) fn check_install(&self, owner: &OwnerRecord) -> Result<(), OwnerError> {
            if owner.connection == 0
                || owner.session == 0
                || owner.instance == 0
                || owner.process.pid == 0
                || owner.process.creation == 0
            {
                return Err(OwnerError::Stale);
            }
            if let Some(bound) = self.by_connection.get(&owner.connection)
                && *bound != owner.session
            {
                return Err(OwnerError::ConnectionBusy);
            }
            let Some(previous) = self.by_session.get(&owner.session) else {
                return Ok(());
            };
            if previous.connection == owner.connection {
                // 同一连接重复 Hello:进程实例必须一致,实例代次必须前进。
                if previous.process != owner.process {
                    return Err(OwnerError::ProcessMismatch);
                }
            } else {
                // 换连接只允许同一进程实例,且旧连接已确认断开。
                // **连接号大小本身不构成任何理由。**
                if previous.process != owner.process {
                    return Err(OwnerError::ProcessMismatch);
                }
                if self.live.contains(&previous.connection) {
                    return Err(OwnerError::OwnerAlive);
                }
            }
            if owner.instance <= previous.instance {
                return Err(OwnerError::Stale);
            }
            Ok(())
        }

        /// 安装 owner;返回被替换的旧记录。调用前必须已 `check_install`。
        pub(crate) fn install(
            &mut self,
            owner: OwnerRecord,
        ) -> Result<Option<OwnerRecord>, OwnerError> {
            self.check_install(&owner)?;
            if let Some(previous) = self.by_session.get(&owner.session)
                && previous.connection != owner.connection
            {
                self.by_connection.remove(&previous.connection);
            }
            self.by_connection.insert(owner.connection, owner.session);
            Ok(self.by_session.insert(owner.session, owner))
        }

        /// 只移除三元组完全匹配的 owner。
        pub(crate) fn remove_if(
            &mut self,
            session: u64,
            connection: u64,
            instance: u64,
        ) -> Option<OwnerRecord> {
            let owner = self.by_session.get(&session).copied()?;
            if owner.connection != connection || owner.instance != instance {
                return None;
            }
            self.by_session.remove(&session);
            if self.by_connection.get(&connection) == Some(&session) {
                self.by_connection.remove(&connection);
            }
            Some(owner)
        }

        /// 连接断开:只清理仍归这条连接所有的会话;已被新连接接管的会话
        /// 不会被旧连接的断线回调误删。
        pub(crate) fn release(&mut self, connection: u64) -> Option<OwnerRecord> {
            self.live.remove(&connection);
            let session = self.by_connection.get(&connection).copied()?;
            let owner = self.by_session.get(&session).copied()?;
            if owner.connection != connection {
                self.by_connection.remove(&connection);
                return None;
            }
            self.by_connection.remove(&connection);
            self.by_session.remove(&session);
            Some(owner)
        }
    }

    /// 内核对端事实 → 进程实例身份。未知身份返回 `None`。
    pub(crate) fn process_identity(peer: Option<&PeerFacts>) -> Option<ProcessIdentity> {
        let peer = peer?;
        match (peer.process_pid, peer.process_creation) {
            (Some(pid), Some(creation)) if pid != 0 && creation != 0 => {
                Some(ProcessIdentity { pid, creation })
            }
            _ => None,
        }
    }

    /// 完整身份校验是否通过(不看线上版本)。受限宿主也不算 Verified。
    pub(crate) fn peer_verified(
        peer: Option<&PeerFacts>,
        connection: u64,
        _manage_names: &[&str],
    ) -> bool {
        peer_class(peer, connection) == PeerClass::Verified
    }

    /// 这条连接实际获得的能力位。
    ///
    /// * 完全未知:不入表,返回 `None`。
    /// * 已识别受限宿主:只有基础输入。
    /// * 已验证身份:v6 才有个人读写上限;管理位不由版本上限直接下发,
    ///   必须工具名、可信目录与最终进程身份三项全部核验通过才追加。
    /// v3/v4/v5 的上限由显式白名单固定为基础输入。
    pub(crate) fn admission_capabilities(
        peer: Option<&PeerFacts>,
        connection: u64,
        wire_version: u32,
        manage_names: &[&str],
    ) -> Option<CapabilitySet> {
        match peer_class(peer, connection) {
            PeerClass::Unknown => None,
            PeerClass::Restricted => Some(CapabilitySet::BASIC_INPUT),
            PeerClass::Verified => {
                let ceiling = lueying_protocol::version::negotiate_v6(wire_version).ok()?;
                // 从基础输入正向加权:版本协商只决定「这套报文开通了哪些
                // 通道」,其 v6 上限是服务进程内部的 SERVER_INTERNAL,其中
                // 管理位不能原样发给管道对端。这里先只追加个人读写,管理位
                // 留给下面三项校验通过后单独签发,普通宿主拿不到。
                let mut caps = CapabilitySet::BASIC_INPUT.union(ceiling.intersection(
                    CapabilitySet::PERSONAL_READ.union(CapabilitySet::PERSONAL_WRITE),
                ));
                if lueying_protocol::version::can_claim_management(wire_version)
                    && ceiling.contains(CapabilitySet::MANAGE)
                    && identity_reason(peer, connection, true, true, manage_names).is_none()
                {
                    caps = caps.union(CapabilitySet::MANAGE);
                }
                Some(caps)
            }
        }
    }

    /// 兼容旧测试/诊断入口:未知身份返回空集,不再折叠成基础输入。
    pub(crate) fn granted_capabilities(
        peer: Option<&PeerFacts>,
        connection: u64,
        wire_version: u32,
        manage_names: &[&str],
    ) -> CapabilitySet {
        admission_capabilities(peer, connection, wire_version, manage_names)
            .unwrap_or(CapabilitySet::NONE)
    }

    /// 旧协议(v3–v5)上个人/管理通道未迁移:明确报不支持。
    pub(crate) fn legacy_channel_unsupported(
        wire_version: u32,
        required: CapabilitySet,
        tier: AccessTier,
    ) -> Option<&'static str> {
        if wire_version >= lueying_protocol::V6_PROTOCOL_VERSION {
            return None;
        }
        if tier == AccessTier::Manage
            || required.intersects(
                CapabilitySet::PERSONAL_READ
                    .union(CapabilitySet::PERSONAL_WRITE)
                    .union(CapabilitySet::MANAGE),
            )
        {
            Some("旧协议未迁移:个人/管理通道不支持,只保留基础输入")
        } else {
            None
        }
    }

    /// 自报宿主名/内核映像名都先规范化:只允许单段 exe 名,不能带路径、
    /// 控制字符或尾点/尾空格。自报名称只用于展示,不能放宽应用策略。
    pub(crate) fn host_policy_name(host: &str) -> Option<String> {
        let name = host.trim();
        if name.is_empty()
            || name.len() > 260
            || name == "."
            || name == ".."
            || name.ends_with('.')
            || name.contains(['\\', '/', ':', '\0'])
            || name
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return None;
        }
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ' '))
        {
            return None;
        }
        Some(name.to_ascii_lowercase())
    }

    /// 内核核实的映像路径 → 应用策略键。应用禁学取这个值,不取 Host 自报。
    pub(crate) fn app_host_name(image: &str) -> Option<String> {
        let path = normalize_windows_path(image)?;
        let name = path.rsplit('\\').next()?;
        host_policy_name(name)
    }

    /// 本地明文记录的三道实时闸门;配置总开关由调用方另乘。
    pub(crate) fn recording_authorized(
        can_write_personal: bool,
        focused: bool,
        privacy_normal: bool,
    ) -> bool {
        can_write_personal && focused && privacy_normal
    }

    /// 返回拒绝原因;`None` 才表示允许。
    ///
    /// 顺序很重要:先看这条连接的能力位是否覆盖请求所需,再看特权层级。
    /// 这样 `Host` 层级的个人写入(写回证明)与旧协议管理请求不会借
    /// 「打字流不设限」的旧例外直接放行。
    pub(crate) fn deny_reason(
        peer: Option<&PeerFacts>,
        tier: AccessTier,
        required: CapabilitySet,
        connection: u64,
        manage_names: &[&str],
        wire_version: u32,
    ) -> Option<&'static str> {
        let caps = granted_capabilities(peer, connection, wire_version, manage_names);
        if !caps.contains(required) {
            return Some("请求能力未获连接授权");
        }
        if tier == AccessTier::Host {
            return None;
        }
        identity_reason(
            peer,
            connection,
            true,
            tier == AccessTier::Manage,
            manage_names,
        )
    }

    /// 一条已受理 v6 连接的本地身份。
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct V6Owner {
        pub(crate) session: u64,
        pub(crate) v6_connection: u64,
        pub(crate) v6_instance: u64,
    }

    /// v6 Dispatch 的无副作用预检。
    ///
    /// 真正求值引擎前先按服务端票、序号、意图、能力与同页动作表逐项核对;
    /// 任何失败都不推进票据、不改会话。求值后由 R15P 的 `V6Server`
    /// 再按同一套规则复核并签发下一张票。
    pub(crate) fn v6_precheck_dispatch(
        server: &lueying_protocol::V6Server,
        owner: &V6Owner,
        wire_version: u32,
        request: &lueying_protocol::V6Request,
    ) -> Result<lueying_protocol::V6Ticket, lueying_protocol::V6Rejection> {
        use lueying_protocol::{V6_PROTOCOL_VERSION, V6Intent, V6Rejection, V6Request};

        if wire_version != V6_PROTOCOL_VERSION {
            return Err(V6Rejection::UnknownWireVersion);
        }
        if !server.is_accepted() {
            return Err(V6Rejection::UnissuedTicket);
        }
        let V6Request::Dispatch {
            previous,
            next_seq,
            intent,
            body,
        } = request
        else {
            return Err(V6Rejection::InvalidHello);
        };
        let last = check_predecessor(server, owner, previous, *next_seq)?;
        let actual = V6Intent::classify(body)?;
        if actual != *intent {
            return Err(V6Rejection::IntentMismatch);
        }
        // 写回证明必须走 HostAck;不能伪装成 Dispatch 绕过逐项核对。
        if *intent == V6Intent::Commit {
            return Err(V6Rejection::IntentMismatch);
        }
        if let Some(session) = body.session_id()
            && session != owner.session
        {
            return Err(V6Rejection::SessionMismatch);
        }
        if !last.allows(body.required_capabilities()) {
            return Err(V6Rejection::CapabilityMissing);
        }
        if *intent == V6Intent::Manage && !last.capability_mask.contains(CapabilitySet::MANAGE) {
            return Err(V6Rejection::CapabilityMissing);
        }
        if intent.requires_action() {
            let page = server.current_page().ok_or(V6Rejection::MissingAction)?;
            match body {
                lueying_protocol::Request::Pick { slot, .. }
                | lueying_protocol::Request::Pin { slot, .. }
                | lueying_protocol::Request::Demote { slot, .. }
                | lueying_protocol::Request::PickAt { slot, .. }
                | lueying_protocol::Request::PinAt { slot, .. }
                | lueying_protocol::Request::DemoteAt { slot, .. } => {
                    page.resolve_slot(*slot)?;
                }
                lueying_protocol::Request::PickIndex { index, .. }
                | lueying_protocol::Request::PinIndex { gidx: index, .. }
                | lueying_protocol::Request::DemoteIndex { gidx: index, .. }
                | lueying_protocol::Request::PickIndexAt { index, .. }
                | lueying_protocol::Request::PinIndexAt { gidx: index, .. }
                | lueying_protocol::Request::DemoteIndexAt { gidx: index, .. } => {
                    page.resolve_index(*index)?;
                }
                _ => {}
            }
        }
        Ok(last)
    }

    /// v6 HostAck 的无副作用预检;批次逐项内容由 `V6Server::host_ack` 复核。
    pub(crate) fn v6_precheck_host_ack(
        server: &lueying_protocol::V6Server,
        owner: &V6Owner,
        wire_version: u32,
        request: &lueying_protocol::V6Request,
    ) -> Result<lueying_protocol::V6Ticket, lueying_protocol::V6Rejection> {
        use lueying_protocol::{V6_PROTOCOL_VERSION, V6Rejection, V6Request};
        if wire_version != V6_PROTOCOL_VERSION {
            return Err(V6Rejection::UnknownWireVersion);
        }
        if !server.is_accepted() {
            return Err(V6Rejection::UnissuedTicket);
        }
        let V6Request::HostAck {
            previous,
            next_seq,
            issued,
            batch,
        } = request
        else {
            return Err(V6Rejection::InvalidHello);
        };
        let last = check_predecessor(server, owner, previous, *next_seq)?;
        // 写回证明是学习入口:没有个人写入位的票据不能确认任何批次,
        // 否则 v6 会先回答 Accepted,再由会话层静默丢弃学习。
        if !last.capability_mask.contains(CapabilitySet::PERSONAL_WRITE) {
            return Err(V6Rejection::CapabilityMissing);
        }
        if batch.batch_id == 0 || batch.proofs.is_empty() {
            return Err(V6Rejection::UnknownBatch);
        }
        let _ = issued;
        Ok(last)
    }

    fn check_predecessor(
        server: &lueying_protocol::V6Server,
        owner: &V6Owner,
        previous: &lueying_protocol::V6Ticket,
        next_seq: u64,
    ) -> Result<lueying_protocol::V6Ticket, lueying_protocol::V6Rejection> {
        use lueying_protocol::V6Rejection;
        let last = server.last_ticket().ok_or(V6Rejection::UnissuedTicket)?;
        if !previous.is_issued() {
            return Err(V6Rejection::UnissuedTicket);
        }
        if previous.connection_id != owner.v6_connection
            || previous.connection_id != last.connection_id
        {
            return Err(V6Rejection::ConnectionMismatch);
        }
        if previous.session_id != owner.session || previous.session_id != last.session_id {
            return Err(V6Rejection::SessionMismatch);
        }
        if previous.instance_gen != owner.v6_instance || previous.instance_gen != last.instance_gen
        {
            return Err(V6Rejection::InstanceMismatch);
        }
        if previous != &last {
            return Err(if previous.request_seq < last.request_seq {
                V6Rejection::DuplicateSequence
            } else {
                V6Rejection::StaleTicket
            });
        }
        if next_seq == last.request_seq {
            return Err(V6Rejection::DuplicateSequence);
        }
        if next_seq < last.request_seq {
            return Err(V6Rejection::StaleTicket);
        }
        last.checked_next(next_seq).ok_or(V6Rejection::SequenceGap)
    }

    /// 应答字段完整性:动作表只能从当前候选/提交片段的真实字段构造。
    /// 缺提交身份、顺序不连续、长度不符或空文本一律拒绝,不能发布半张表。
    pub(crate) fn v6_reply_complete(
        reply: &lueying_protocol::Reply,
        session: u64,
        instance: u64,
    ) -> Result<(), &'static str> {
        if reply.candidates.iter().any(String::is_empty) {
            return Err("候选为空串");
        }
        if let Some(meta) = reply.commit_batch {
            if meta.session != session || meta.incarnation != instance || meta.batch_id == 0 {
                return Err("提交批次元数据不匹配");
            }
            if reply.commit_parts.is_empty() {
                return Err("提交批次缺少逐项片段");
            }
        } else if !reply.commit_parts.is_empty() {
            return Err("提交片段缺少批次元数据");
        }
        for (index, part) in reply.commit_parts.iter().enumerate() {
            if !part.commit_id.is_assigned()
                || part.ordinal as usize != index
                || part.text.is_empty()
                || part.utf16_len as usize != part.text.encode_utf16().count()
            {
                return Err("提交片段字段不完整");
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod pure_tests {
        use super::*;
        use lueying_protocol::{CapabilitySet, V6_PROTOCOL_VERSION, V6_PROTOCOL_VERSION as V6};

        fn sid(authority: [u8; 6], subs: &[u32]) -> Vec<u8> {
            let mut bytes = vec![1, subs.len() as u8];
            bytes.extend_from_slice(&authority);
            for sub in subs {
                bytes.extend_from_slice(&sub.to_le_bytes());
            }
            bytes
        }

        fn peer() -> PeerFacts {
            PeerFacts {
                bound_conn: Some(7),
                security_descriptor_ok: true,
                process_opened: true,
                token_opened: true,
                image_ok: true,
                user_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 1001])),
                service_user_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 1001])),
                logon_session: Some(0x1234_5678),
                service_logon_session: Some(0x1234_5678),
                logon_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001])),
                service_logon_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001])),
                integrity_rid: Some(MEDIUM_INTEGRITY_RID),
                app_container: Some(false),
                restricted: Some(false),
                image_path: Some(r"C:\Program Files\Lueying\lueying-settings.exe".into()),
                trusted_dir: Some(r"C:\Program Files\Lueying".into()),
                process_pid: Some(4242),
                process_creation: Some(0x0102_0304_0506_0708),
                final_identity_ok: true,
            }
        }

        const MANAGE: &[&str] = &["lueying-settings.exe"];

        #[test]
        fn four_versions_three_privacy_restricted_and_unknown_are_fail_closed() {
            // 四版本 × 普通/低完整性/容器/未知 × 三态隐私:基础输入只在
            // 已识别(普通/低完整性/容器)连接上成立;完全未知不入表。
            let mut allowed_keys = 0usize;
            let mut denied_unknown = 0usize;
            let mut denied_privileged = 0usize;
            for wire in [3u32, 4, 5, V6_PROTOCOL_VERSION] {
                for class in ["normal", "low", "container", "unknown"] {
                    for privacy in ["normal", "private", "unknown"] {
                        let mut facts = peer();
                        match class {
                            "normal" => {}
                            "low" => {
                                facts.integrity_rid = Some(0x1000);
                                facts.app_container = Some(false);
                                facts.restricted = Some(false);
                            }
                            "container" => {
                                facts.app_container = Some(true);
                                facts.integrity_rid = Some(0x1000);
                            }
                            _ => {
                                facts.process_creation = None;
                            }
                        }
                        let key = deny_reason(
                            Some(&facts),
                            AccessTier::Host,
                            CapabilitySet::BASIC_INPUT,
                            7,
                            MANAGE,
                            wire,
                        );
                        if class == "unknown" {
                            assert!(key.is_some(), "未知身份不得获得基础输入");
                            denied_unknown += 1;
                        } else {
                            assert!(key.is_none(), "{class}/{privacy}/{wire} 必须能安全打字");
                            allowed_keys += 1;
                        }
                        let privileged = deny_reason(
                            Some(&facts),
                            AccessTier::Manage,
                            CapabilitySet::MANAGE,
                            7,
                            MANAGE,
                            wire,
                        );
                        if wire != V6 || class != "normal" {
                            assert!(privileged.is_some());
                            denied_privileged += 1;
                        } else {
                            assert!(privileged.is_none());
                        }
                        let recording = recording_authorized(
                            class == "normal" && wire == V6,
                            true,
                            privacy == "normal",
                        );
                        if privacy != "normal" {
                            assert!(!recording, "Private/Unknown 不得记录明文");
                        }
                    }
                }
            }
            println!(
                "PKG15_MATRIX versions=4 classes=4 privacy=3 keys_allowed={allowed_keys} unknown_denied={denied_unknown} privilege_denied={denied_privileged}"
            );
            assert_eq!(allowed_keys, 36);
            assert_eq!(denied_unknown, 12);
            assert_eq!(denied_privileged, 45);
        }

        #[test]
        fn restricted_host_gets_only_basic_input_even_on_v6() {
            let mut facts = peer();
            facts.restricted = Some(true);
            facts.integrity_rid = Some(0x1000);
            let caps = admission_capabilities(Some(&facts), 7, V6, MANAGE).unwrap();
            assert_eq!(caps, CapabilitySet::BASIC_INPUT);
            assert!(
                deny_reason(
                    Some(&facts),
                    AccessTier::Host,
                    CapabilitySet::BASIC_INPUT,
                    7,
                    MANAGE,
                    V6
                )
                .is_none()
            );
            for required in [
                CapabilitySet::PERSONAL_READ,
                CapabilitySet::PERSONAL_WRITE,
                CapabilitySet::MANAGE,
            ] {
                assert!(
                    deny_reason(Some(&facts), AccessTier::Host, required, 7, MANAGE, V6).is_some()
                );
            }
        }

        #[test]
        fn legacy_channels_report_unsupported_and_never_grant_personal() {
            for wire in [3u32, 4, 5] {
                assert!(
                    legacy_channel_unsupported(
                        wire,
                        CapabilitySet::PERSONAL_READ,
                        AccessTier::Host
                    )
                    .is_some()
                );
                assert!(
                    legacy_channel_unsupported(wire, CapabilitySet::BASIC_INPUT, AccessTier::Host)
                        .is_none()
                );
                let caps = admission_capabilities(Some(&peer()), 7, wire, MANAGE).unwrap();
                assert_eq!(caps, CapabilitySet::BASIC_INPUT, "v{wire} 只能基础输入");
            }
        }

        #[test]
        fn owner_replacement_requires_same_process_and_dead_old_connection_100x() {
            for iteration in 0..128usize {
                let mut table = OwnerTable::default();
                table.register(10);
                let first = OwnerRecord {
                    session: 1,
                    connection: 10,
                    instance: 1,
                    process: ProcessIdentity {
                        pid: 42,
                        creation: 7,
                    },
                    wire_version: 6,
                    v6_connection: 1,
                    v6_instance: 1,
                };
                table.install(first).unwrap();
                // 更大连接号但不同进程:任何情况下都不能接管。
                let intruder = OwnerRecord {
                    connection: 99 + iteration as u64,
                    instance: 99 + iteration as u64,
                    process: ProcessIdentity {
                        pid: 43,
                        creation: 8,
                    },
                    ..first
                };
                assert_eq!(
                    table.check_install(&intruder),
                    Err(OwnerError::ProcessMismatch)
                );
                // 同进程但旧连接仍存活:仍不允许。
                let alive = OwnerRecord {
                    connection: 98 + iteration as u64,
                    instance: 2 + iteration as u64,
                    ..first
                };
                assert_eq!(table.check_install(&alive), Err(OwnerError::OwnerAlive));
                // 同连接换进程实例:拒绝。
                let mut same_conn = first;
                same_conn.instance = 2 + iteration as u64;
                same_conn.process = ProcessIdentity {
                    pid: 44,
                    creation: 9,
                };
                assert_eq!(
                    table.check_install(&same_conn),
                    Err(OwnerError::ProcessMismatch)
                );
                // 同进程、同连接、实例前进:允许。
                let mut rehello = first;
                rehello.instance = 2 + iteration as u64;
                assert!(table.check_install(&rehello).is_ok());
                // 旧连接断线后,同进程新连接可以接管。
                table.release(10);
                let takeover = OwnerRecord {
                    connection: 98 + iteration as u64,
                    instance: 2 + iteration as u64,
                    ..first
                };
                assert!(table.check_install(&takeover).is_ok());
            }
        }

        #[test]
        fn v6_replay_and_gap_are_rejected_100x_without_state_change() {
            use lueying_protocol::{KeyMsg, Request as WireRequest, V6Request, V6Server};
            let mut replay_rejected = 0usize;
            let mut gap_rejected = 0usize;
            for _ in 0..128usize {
                let mut server = V6Server::default();
                let hello = server.accept(V6, 9, "notepad.exe", CapabilitySet::SERVER_INTERNAL);
                let ticket = hello.ticket.unwrap();
                let owner = V6Owner {
                    session: 9,
                    v6_connection: ticket.connection_id,
                    v6_instance: ticket.instance_gen,
                };
                let body = WireRequest::Key {
                    session: 9,
                    key: KeyMsg::Letter('n'),
                };
                // 跳号:next_seq 直接跳到 2。
                let gap = V6Request::dispatch(ticket, 2, lueying_protocol::V6Intent::Input, body);
                if v6_precheck_dispatch(&server, &owner, V6, &gap).is_err() {
                    gap_rejected += 1;
                }
                // 重放首票(序号 0)只能是重复,不是新请求。
                let replay = V6Request::dispatch(
                    ticket,
                    0,
                    lueying_protocol::V6Intent::Input,
                    WireRequest::Sync { session: 9 },
                );
                if v6_precheck_dispatch(&server, &owner, V6, &replay).is_err() {
                    replay_rejected += 1;
                }
                // 正确后继可以通过预检(尚未推进票)。
                let ok = V6Request::dispatch(
                    ticket,
                    1,
                    lueying_protocol::V6Intent::Input,
                    WireRequest::Key {
                        session: 9,
                        key: KeyMsg::Letter('n'),
                    },
                );
                assert!(v6_precheck_dispatch(&server, &owner, V6, &ok).is_ok());
                assert_eq!(server.last_ticket().unwrap(), ticket);
            }
            println!(
                "PKG15_REPLAY replay_rejected={replay_rejected} gap_rejected={gap_rejected} state_changes=0"
            );
            assert_eq!(replay_rejected, 128);
            assert_eq!(gap_rejected, 128);
        }

        #[test]
        fn incomplete_action_fields_are_rejected() {
            use lueying_protocol::v6::{ActionId, V6ActionKind, V6ConsumeUnit, V6PageTable};
            let source = b"ni\0\x01";
            let action = ActionId::from_source(
                0,
                V6ActionKind::Pick,
                source,
                0,
                2,
                V6ConsumeUnit::Utf16,
                2,
                "ni",
            )
            .unwrap();
            let mut forged = action.clone();
            forged.text = "n".into();
            let table = V6PageTable::build(1, 1, &lueying_protocol::Reply::default()).unwrap();
            assert!(table.resolve(&forged).is_err());
            let reply = lueying_protocol::Reply {
                candidates: vec![String::new()],
                ..Default::default()
            };
            assert!(v6_reply_complete(&reply, 1, 1).is_err());
        }

        #[test]
        fn double_hello_and_old_disconnect_interleave_100x() {
            let mut wrong_replacements = 0usize;
            let mut old_disconnect_damage = 0usize;
            let mut double_hello_ok = 0usize;
            for iteration in 0..128u64 {
                let mut table = OwnerTable::default();
                table.register(10);
                table.register(11);
                let first = OwnerRecord {
                    session: 1,
                    connection: 10,
                    instance: 1,
                    process: ProcessIdentity {
                        pid: 77,
                        creation: 0xabc,
                    },
                    wire_version: 6,
                    v6_connection: 1,
                    v6_instance: 1,
                };
                table.install(first).unwrap();
                // 同连接双 Hello:同会话、同进程、实例前进 -> 允许。
                let rehello = OwnerRecord {
                    instance: 2 + iteration,
                    v6_instance: 2 + iteration,
                    ..first
                };
                if table.check_install(&rehello).is_ok() && table.install(rehello).is_ok() {
                    double_hello_ok += 1;
                }
                // 同连接双 Hello 但不能换会话。
                let other_session = OwnerRecord {
                    session: 2,
                    instance: 500 + iteration,
                    ..rehello
                };
                if table.check_install(&other_session).is_ok() {
                    wrong_replacements += 1;
                }
                // 旧连接仍存活时,新连接不能同进程接管。
                let new_conn = OwnerRecord {
                    connection: 11,
                    instance: 900 + iteration,
                    ..first
                };
                if table.check_install(&new_conn).is_ok() {
                    wrong_replacements += 1;
                }
                // 旧连接断线后再接管;随后旧连接重复断线不得删新会话。
                table.release(10);
                if table.check_install(&new_conn).is_err() || table.install(new_conn).is_err() {
                    old_disconnect_damage += 1;
                }
                if table.release(10).is_some() {
                    old_disconnect_damage += 1;
                }
                if table.resolve(1) != Some(new_conn) {
                    old_disconnect_damage += 1;
                }
            }
            println!(
                "PKG15_OWNER double_hello_ok={double_hello_ok} wrong_replacements={wrong_replacements} old_disconnect_damage={old_disconnect_damage}"
            );
            assert_eq!(wrong_replacements, 0);
            assert_eq!(old_disconnect_damage, 0);
            assert_eq!(double_hello_ok, 128);
        }

        #[test]
        fn restricted_legal_keys_succeed_and_escalation_stays_zero_100x() {
            let mut restricted_keys = 0usize;
            let mut escalations = 0usize;
            let mut legacy_unsupported = 0usize;
            for iteration in 0..128usize {
                let mut facts = peer();
                facts.restricted = Some(true);
                facts.integrity_rid = Some(0x1000);
                assert!(
                    deny_reason(
                        Some(&facts),
                        AccessTier::Host,
                        CapabilitySet::BASIC_INPUT,
                        7,
                        MANAGE,
                        6,
                    )
                    .is_none()
                );
                restricted_keys += 1;
                for required in [
                    CapabilitySet::PERSONAL_READ,
                    CapabilitySet::PERSONAL_WRITE,
                    CapabilitySet::MANAGE,
                ] {
                    if deny_reason(Some(&facts), AccessTier::Host, required, 7, MANAGE, 6).is_none()
                    {
                        escalations += 1;
                    }
                }
                for wire in [3u32, 4, 5] {
                    if legacy_channel_unsupported(
                        wire,
                        CapabilitySet::PERSONAL_WRITE,
                        AccessTier::Host,
                    )
                    .is_some()
                    {
                        legacy_unsupported += 1;
                    }
                }
                let _ = iteration;
            }
            println!(
                "PKG15_RESTRICTED keys={restricted_keys} escalations={escalations} legacy_unsupported={legacy_unsupported}"
            );
            assert_eq!(restricted_keys, 128);
            assert_eq!(escalations, 0);
            assert_eq!(legacy_unsupported, 128 * 3);
        }

        #[test]
        fn host_name_cannot_carry_paths_or_control_policy() {
            assert_eq!(
                host_policy_name("Notepad.EXE").as_deref(),
                Some("notepad.exe")
            );
            assert!(host_policy_name(r"C:\evil\notepad.exe").is_none());
            assert!(host_policy_name("..").is_none());
            assert!(host_policy_name("bad\nexe").is_none());
            assert_eq!(
                app_host_name(r"C:\Windows\notepad.exe").as_deref(),
                Some("notepad.exe")
            );
        }
    }
}
// PKG11_SERVER_PURE_END

use policy::{
    AccessTier, OwnerRecord, PeerClass, PeerFacts, V6Owner, admission_capabilities, app_host_name,
    legacy_channel_unsupported, peer_class, process_identity, v6_precheck_dispatch,
    v6_precheck_host_ack, v6_reply_complete,
};

const BUFFER_SIZE: u32 = 64 * 1024;
/// 处理耗时超过这个值的请求记进服务日志。键入路径的常态是 10 ms 上下;
/// 超过通常是 8M/25M 推理或词典冷页,排障时拿它对齐宿主卡顿。
const SLOW_REQUEST_MS: u128 = 100;
/// 连接号只增不减;用于区分同一会话的重连与旧连接断开。
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

/// 线上版本。v6 是独立监听器;v5 正常服务;v4/v3 兼容监听器只在升级
/// 过渡期存在,三者都只拿基础输入。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Wire {
    V6,
    V5,
    V4,
    V3,
}

impl Wire {
    /// 传给会话的协议版本标记;T05/T06 据此判断客户端是否支持写回证明。
    const fn version(self) -> u32 {
        match self {
            Self::V6 => V6_PROTOCOL_VERSION,
            Self::V5 => PROTOCOL_VERSION,
            Self::V4 => V4_PROTOCOL_VERSION,
            Self::V3 => LEGACY_PROTOCOL_VERSION,
        }
    }

    const fn expected_pipe(self) -> &'static str {
        match self {
            Self::V6 => PIPE_NAME_V6,
            Self::V5 => lueying_protocol::PIPE_NAME,
            Self::V4 => lueying_protocol::PIPE_NAME_V4,
            Self::V3 => lueying_protocol::PIPE_NAME_V3,
        }
    }

    /// 管名必须与监听器声明的版本显式匹配。只允许原型或 `.t<测试后缀>`。
    fn pipe_matches(self, name: &str) -> bool {
        let expected = self.expected_pipe();
        name == expected
            || name
                .strip_prefix(expected)
                .is_some_and(|suffix| suffix.starts_with(".t") && suffix.len() > 2)
    }
}

/// R15S 独立 v6 监听器:管名与版本显式匹配,不再复用 v5 解码结构。
pub(super) fn listen_v6(name: &str, state: Arc<State>) -> ! {
    if !Wire::V6.pipe_matches(name) {
        eprintln!("v6 监听器管名与版本不匹配: {name};拒绝启动");
        std::process::exit(1);
    }
    listen_wire(name, state, Wire::V6, false)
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
        process_pid: Some(pid),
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
    // 进程创建时间与 PID 一起构成进程实例身份;只比 PID 会被 PID 复用绕过。
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(process.0, &mut creation, &mut exit, &mut kernel, &mut user) }
        .is_ok()
    {
        let created =
            (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        if created != 0 {
            facts.process_creation = Some(created);
        }
    }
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
    // 最终身份复核:同一管道连接仍指向同一 PID,进程创建时间与映像路径
    // 都已由内核核到。管理请求稍后还要另过工具名与可信目录。
    let mut verify_pid = 0u32;
    let same_pid =
        unsafe { GetNamedPipeClientProcessId(HANDLE(file.as_raw_handle()), &mut verify_pid) }
            .is_ok()
            && verify_pid == pid;
    facts.final_identity_ok = same_pid
        && facts.process_creation.is_some_and(|created| created != 0)
        && facts.image_ok
        && facts.image_path.is_some();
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

/// QueryOutcome 的短时原回包缓存。
///
/// 只保存「同一已验进程、同一文档」已经交付的那一份原回包:每会话最多
/// [`OutcomeCache::MAX_ENTRIES`] 条、最长 [`OutcomeCache::TTL`] 存活;隐私
/// 切换、失焦、下线与重连立即清空。重连后的新连接/新实例命中不了旧条目,
/// 因此只可能核实原写回,绝不恢复授权或未证学习;没有原回包就是
/// `Unresolved`,绝不拿一张新票冒充「写回已证实」。
pub(crate) struct OutcomeCache {
    session: u64,
    entries: VecDeque<OutcomeEntry>,
}

struct OutcomeEntry {
    connection: u64,
    instance: u64,
    seq: u64,
    /// 记录时同一文档的焦点代次;换文档后旧条目一律不命中。
    document: u64,
    at: Instant,
    reply: V6Reply,
}

impl OutcomeCache {
    /// 每会话上限(条)。
    pub(crate) const MAX_ENTRIES: usize = 32;
    /// 条目存活上限。
    pub(crate) const TTL: Duration = Duration::from_secs(2);

    pub(crate) const fn new() -> Self {
        Self {
            session: 0,
            entries: VecDeque::new(),
        }
    }

    /// 绑定的会话变了(新 Hello):旧条目一个都不留。
    pub(crate) fn bind(&mut self, session: u64) {
        if self.session != session {
            self.session = session;
            self.entries.clear();
        }
    }

    /// 隐私切换/失焦/下线/重连:立即清空。
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    /// 当前缓存条数;测试与匿名诊断读取。
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// 记录一份已经交付的原回包,并挤掉过期与超上限的旧条目。
    pub(crate) fn record_at(
        &mut self,
        now: Instant,
        connection: u64,
        instance: u64,
        seq: u64,
        document: u64,
        reply: V6Reply,
    ) {
        self.expire(now);
        // 同一 (连接,实例,序号) 只保留最新一份,不重复占额度。
        self.entries.retain(|entry| {
            !(entry.connection == connection && entry.instance == instance && entry.seq == seq)
        });
        while self.entries.len() >= Self::MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(OutcomeEntry {
            connection,
            instance,
            seq,
            document,
            at: now,
            reply,
        });
    }

    /// 按原身份核实:同一连接、同一实例、同一文档且未过期的原回包才算证据。
    pub(crate) fn query_at(
        &mut self,
        now: Instant,
        connection: u64,
        instance: u64,
        seq: u64,
        document: u64,
    ) -> Option<V6Reply> {
        self.expire(now);
        self.entries
            .iter()
            .find(|entry| {
                entry.connection == connection
                    && entry.instance == instance
                    && entry.seq == seq
                    && entry.document == document
                    && now.saturating_duration_since(entry.at) <= Self::TTL
            })
            .map(|entry| entry.reply.clone())
    }

    fn expire(&mut self, now: Instant) {
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.at) <= Self::TTL);
    }
}

/// 哪些请求代表「用户又给了一个新意图」,必须先撤在途增强。
///
/// 只看会重算候选/改变组合的请求;轮询、翻页与状态查询不在此列,避免把
/// 用户正在看的页撤掉。
fn supersedes_enhancement(request: &Request) -> bool {
    matches!(
        request,
        Request::Key { .. }
            | Request::Pick { .. }
            | Request::PickIndex { .. }
            | Request::PickAt { .. }
            | Request::PickIndexAt { .. }
            | Request::SetMode { .. }
            | Request::ToggleMode { .. }
            | Request::CompositionTerminated { .. }
    )
}

/// 新意图在等会话锁之前先撤在途增强。
///
/// 只撤增强事务(协作取消源 + 事务槽):基础键照常进入会话,已经写回的
/// 批次证明在协调器里,与事务槽无关,不会被吞。
fn preempt_inflight_enhancement(state: &State, owner: &OwnerRecord, request: &Request) {
    if !supersedes_enhancement(request) || state.session(owner.session).is_none() {
        return;
    }
    crate::sync_rerank::cancel_transaction(
        owner.session,
        owner.instance,
        lueying_ranking::admission::CancelReason::NewKey,
    );
}

/// 一次 v6 请求是否要立刻清空 QueryOutcome 的短时缓存。
fn clears_outcome_cache(request: &Request) -> bool {
    match request {
        Request::Context { payload, .. } => {
            payload.privacy != lueying_protocol::WirePrivacyState::Normal
        }
        Request::Focus { focused, .. } => !*focused,
        Request::Goodbye { .. } => true,
        _ => false,
    }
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
    let class = peer_class(identity.as_ref(), conn);
    // 能力位在任何请求处理之前一次算清:未知身份不入表,受限宿主只有基础输入。
    let admitted = admission_capabilities(identity.as_ref(), conn, wire.version(), MANAGE_CLIENTS);
    let grant = crate::imp::SessionGrant::new(
        conn,
        wire.version(),
        admitted.unwrap_or(lueying_protocol::CapabilitySet::NONE),
    );
    let app_host = identity
        .as_ref()
        .and_then(|facts| facts.image_path.as_deref())
        .and_then(app_host_name);
    state.register_connection(conn);
    let mut writer = match file.try_clone() {
        Ok(w) => w,
        Err(_) => {
            let _ = state.release_connection(conn);
            return;
        }
    };
    let mut reader = BufReader::new(file);
    let mut owner: Option<OwnerRecord> = None;
    let mut v6 = (wire == Wire::V6).then(V6Server::default);
    // QueryOutcome 的短时原回包只留在本条连接里:重连换了 v6 连接/实例,
    // 旧条目既不在内存里也不命中身份,只能核实原写回。
    let mut outcomes = OutcomeCache::new();
    // 有界接收、按序分派:单帧长度由 `read_frame` 的帧头上限封顶,半帧或
    // 超长帧直接断线;同一连接严格按到达顺序处理上一条再读下一条,因此
    // 「新意图」永远在旧请求处理完之后才进入会话,不会乱序改写页。
    while let Ok(body) = lueying_protocol::read_frame(&mut reader) {
        let started = std::time::Instant::now();
        if wire == Wire::V6 {
            let Some(server) = v6.as_mut() else {
                break;
            };
            let Ok(request) = lueying_protocol::decode::<V6Request>(&body) else {
                let reply = V6Reply::rejected(0, V6Status::Denied);
                let sent = lueying_protocol::encode(&reply)
                    .is_ok_and(|frame| writer.write_all(&frame).is_ok() && writer.flush().is_ok());
                if !sent {
                    break;
                }
                continue;
            };
            let (reply, close) = handle_v6(
                &state,
                wire,
                conn,
                pid,
                identity.as_ref(),
                class,
                admitted,
                app_host.as_deref(),
                grant,
                server,
                &mut outcomes,
                &mut owner,
                request,
            );
            let elapsed = started.elapsed().as_millis();
            if elapsed >= SLOW_REQUEST_MS {
                println!("慢请求 {} 用了 {elapsed} ms", reply.status as u8);
            }
            let sent = lueying_protocol::encode(&reply)
                .is_ok_and(|frame| writer.write_all(&frame).is_ok() && writer.flush().is_ok());
            if crate::imp::request::shutdown_ready() {
                std::process::exit(0);
            }
            if close || !sent {
                break;
            }
            continue;
        }
        let request = match wire {
            Wire::V6 => unreachable!("v6 分支已在上方处理"),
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
        let Some(request) = request else {
            break;
        };
        let kind = request.kind();
        let mut reply = handle_legacy(
            &state,
            wire,
            conn,
            pid,
            identity.as_ref(),
            admitted,
            app_host.as_deref(),
            grant,
            &mut owner,
            request,
        );
        let elapsed = started.elapsed().as_millis();
        if elapsed >= SLOW_REQUEST_MS {
            // 只留变体名,别把整条按键灌进日志。
            println!("慢请求 {kind} 用了 {elapsed} ms");
        }
        // v3/v4 连接只写旧结构,不能把 v5 新增字段塞给旧客户端。
        let sent = match wire {
            Wire::V6 => unreachable!("v6 分支已在上方处理"),
            Wire::V5 => {
                // v5 应答的片段元数据必须与 commits 逐项对齐。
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
    // 只清理仍归这条连接所有的会话;已被新连接接管的旧连接不会误删新会话。
    if let Some((owner, handle)) = state.release_connection(conn) {
        cleanup_session(&state, owner, handle, "连接断开");
    }
}

/// 旧连接/旧实例的条件清理。只有句柄里的活代仍等于 owner 时才动状态。
fn cleanup_session(
    state: &State,
    owner: OwnerRecord,
    handle: Arc<crate::imp::SessionHandle>,
    why: &str,
) {
    if handle.lock().incarnation != owner.instance {
        return;
    }
    crate::sync_rerank::cancel_transaction(
        owner.session,
        owner.instance,
        lueying_ranking::admission::CancelReason::CompositionEnded,
    );
    handle
        .lock()
        .clear_pending_batches(lueying_memory::event::DiscardReason::Cancelled);
    if state.sync_tx.as_ref().is_some_and(|tx| tx.memory_enabled()) {
        handle.close_memory();
    }
    crate::sync_rerank::forget_transactions(owner.session);
    println!("会话 {} {why},清理", owner.session);
}

/// 旧协议(v3–v5)请求处理。个人/管理通道未迁移时明确报不支持;
/// 其余请求按连接能力位与会话所有权转发,不再二次按裸会话号找新会话。
#[allow(clippy::too_many_arguments)]
fn handle_legacy(
    state: &State,
    wire: Wire,
    conn: u64,
    pid: u32,
    identity: Option<&PeerFacts>,
    admitted: Option<lueying_protocol::CapabilitySet>,
    app_host: Option<&str>,
    grant: crate::imp::SessionGrant,
    owner: &mut Option<OwnerRecord>,
    request: Request,
) -> Reply {
    let is_key = matches!(request, Request::Key { .. });
    if let Request::Hello { session, host } = &request {
        let session = *session;
        if let Some(current) = *owner
            && current.session != session
        {
            println!("拒绝 Hello(连接已绑定其它会话):pid={pid}");
            return denied_reply(state, is_key);
        }
        let Some(caps) = admitted else {
            println!("拒绝 Hello(身份完全未知,不入表):pid={pid}");
            return denied_reply(state, is_key);
        };
        let Some(process) = process_identity(identity) else {
            println!("拒绝 Hello(缺少内核进程实例身份):pid={pid}");
            return denied_reply(state, is_key);
        };
        let mut record = OwnerRecord {
            session,
            connection: conn,
            instance: state.incarnations.issue(),
            process,
            wire_version: wire.version(),
            v6_connection: 0,
            v6_instance: 0,
        };
        if let Err(error) = state.check_owner(&record) {
            println!("拒绝 Hello({}):pid={pid}", error.as_str());
            return denied_reply(state, is_key);
        }
        let hello_grant = crate::imp::SessionGrant::new(conn, wire.version(), caps);
        match crate::imp::request::dispatch_hello_verified(
            state,
            session,
            host.clone(),
            app_host.map(str::to_owned),
            hello_grant,
            record.instance,
            Some(record),
        ) {
            Ok(_) => {
                record.v6_connection = 0;
                *owner = Some(record);
                println!(
                    "会话 {session} 上线({host}, 连接={conn}, 线上版本={}, 能力位={:#x})",
                    wire.version(),
                    caps.bits()
                );
                let mut hello = crate::imp::neutral(state);
                if state.v1.is_some() && wire.version() == PROTOCOL_VERSION {
                    hello.publication_revision = lueying_protocol::v1::PAIRED_KEYS;
                }
                hello
            }
            Err(error) => {
                println!("拒绝 Hello({}):pid={pid}", error.as_str());
                denied_reply(state, is_key)
            }
        }
    } else {
        let Some(current) = *owner else {
            println!("拒绝请求(连接尚未完成 Hello):pid={pid}");
            return denied_reply(state, is_key);
        };
        // 会话请求必须与连接绑定一致;连接级管理/状态请求没有 session_id,
        // 由后续旧协议白名单明确报不支持或按能力位处理。
        if let Some(session) = request.session_id()
            && session != current.session
        {
            println!("拒绝请求(会话号与连接所有权不一致):pid={pid}");
            return denied_reply(state, is_key);
        }
        if let Some(reason) = legacy_channel_unsupported(
            wire.version(),
            request.required_capabilities(),
            access_tier(request.privilege()),
        ) {
            println!("拒绝旧协议请求({reason}):pid={pid}");
            return unsupported_reply(state, reason);
        }
        if let Some(reason) = policy::deny_reason(
            identity,
            access_tier(request.privilege()),
            request.required_capabilities(),
            conn,
            MANAGE_CLIENTS,
            wire.version(),
        ) {
            println!("拒绝请求({reason}):pid={pid}");
            return denied_reply(state, is_key);
        }
        // 新意图在等会话锁之前先撤在途增强:慢评分不会占着槽把新键排在
        // 后面,基础键与已经写回的批次都不受影响。
        preempt_inflight_enhancement(state, &current, &request);
        let Some(pinned) = state.pin_owned(current.session, conn, current.instance) else {
            println!("拒绝请求(会话活代已失效):pid={pid}");
            return denied_reply(state, is_key);
        };
        let goodbye = matches!(request, Request::Goodbye { .. });
        let reply = crate::imp::handle_with_grant_pinned(state, request, Some(grant), pinned);
        if goodbye {
            if let Some(handle) =
                state.remove_session_owned(current.session, conn, current.instance)
            {
                cleanup_session(state, current, handle, "下线");
            }
            *owner = None;
        }
        reply
    }
}

/// v6 请求处理:先做无副作用预检,求值后由 R15P 状态机复核并签发新票。
#[allow(clippy::too_many_arguments)]
fn handle_v6(
    state: &State,
    wire: Wire,
    conn: u64,
    pid: u32,
    identity: Option<&PeerFacts>,
    class: PeerClass,
    admitted: Option<lueying_protocol::CapabilitySet>,
    app_host: Option<&str>,
    grant: crate::imp::SessionGrant,
    server: &mut V6Server,
    outcomes: &mut OutcomeCache,
    owner: &mut Option<OwnerRecord>,
    request: V6Request,
) -> (V6Reply, bool) {
    if wire != Wire::V6 {
        return (
            V6Reply::rejected(v6_request_seq(&request), V6Status::Denied),
            true,
        );
    }
    match request {
        V6Request::Hello {
            session,
            host,
            requested,
        } => {
            if let Some(current) = *owner
                && current.session != session
            {
                println!("拒绝 v6 Hello(连接已绑定其它会话):pid={pid}");
                return (V6Reply::rejected(0, V6Status::Denied), false);
            }
            if host.trim().is_empty() {
                return (V6Reply::rejected(0, V6Status::Denied), false);
            }
            let Some(caps) = admitted else {
                println!("拒绝 v6 Hello(身份完全未知,不入表):pid={pid}");
                return (V6Reply::rejected(0, V6Status::Denied), false);
            };
            if class == PeerClass::Unknown {
                return (V6Reply::rejected(0, V6Status::Denied), false);
            }
            let Some(process) = process_identity(identity) else {
                return (V6Reply::rejected(0, V6Status::Denied), false);
            };
            let mut record = OwnerRecord {
                session,
                connection: conn,
                instance: state.incarnations.issue(),
                process,
                wire_version: V6_PROTOCOL_VERSION,
                v6_connection: 0,
                v6_instance: 0,
            };
            if let Err(error) = state.check_owner(&record) {
                println!("拒绝 v6 Hello({}):pid={pid}", error.as_str());
                return (V6Reply::rejected(0, V6Status::Denied), false);
            }
            let mut reply = server.accept(
                V6_PROTOCOL_VERSION,
                session,
                &host,
                requested.intersection(caps),
            );
            if reply.effective_status() != V6Status::Accepted {
                return (reply, false);
            }
            let Some(ticket) = reply.ticket else {
                return (V6Reply::rejected(0, V6Status::Unresolved), false);
            };
            record.v6_connection = ticket.connection_id;
            record.v6_instance = ticket.instance_gen;
            match crate::imp::request::dispatch_hello_verified(
                state,
                session,
                host,
                app_host.map(str::to_owned),
                crate::imp::SessionGrant::new(conn, V6_PROTOCOL_VERSION, ticket.capability_mask),
                record.instance,
                Some(record),
            ) {
                Ok(mut hello) => {
                    if state.v1.is_some() {
                        hello.publication_revision = lueying_protocol::v1::PAIRED_KEYS;
                        reply.reply = Some(hello);
                    }
                    *owner = Some(record);
                    // 新会话/重连:旧会话的原回包一条都不留。
                    outcomes.bind(session);
                    outcomes.clear();
                    println!(
                        "v6 会话 {session} 上线(连接={conn}, v6 连接={}, 实例={}, 能力位={:#x})",
                        record.v6_connection,
                        record.v6_instance,
                        ticket.capability_mask.bits()
                    );
                    (reply, false)
                }
                Err(error) => {
                    println!("拒绝 v6 Hello({}):pid={pid}", error.as_str());
                    *server = V6Server::default();
                    (V6Reply::rejected(0, V6Status::Denied), false)
                }
            }
        }
        V6Request::Dispatch {
            previous,
            next_seq,
            intent,
            body,
        } => {
            let Some(current) = *owner else {
                return (V6Reply::rejected(next_seq, V6Status::Denied), false);
            };
            let v6_owner = V6Owner {
                session: current.session,
                v6_connection: current.v6_connection,
                v6_instance: current.v6_instance,
            };
            let check = V6Request::dispatch(previous, next_seq, intent, body);
            if let Err(rejection) =
                v6_precheck_dispatch(server, &v6_owner, V6_PROTOCOL_VERSION, &check)
            {
                println!("拒绝 v6 {}: {}", check.kind(), rejection.as_str());
                return (V6Reply::rejected(next_seq, rejection.status()), false);
            }
            let V6Request::Dispatch { body, .. } = check else {
                unreachable!()
            };
            // 新意图先撤在途增强,再排队等会话锁;只撤增强,不吞基础键。
            preempt_inflight_enhancement(state, &current, &body);
            // 隐私切换/失焦/下线在求值前就把短时原回包清掉,旧文档的写回
            // 之后再也核实不了。
            if state.v1.is_some()
                && matches!(
                    body,
                    Request::Context { .. }
                        | Request::Focus { .. }
                        | Request::CompositionTerminated { .. }
                        | Request::Goodbye { .. }
                        | Request::V1 {
                            op: lueying_protocol::v1::Operation::Snapshot { .. }
                                | lueying_protocol::v1::Operation::Undo(_)
                                | lueying_protocol::v1::Operation::DeleteAuto
                                | lueying_protocol::v1::Operation::CancelWrite,
                            ..
                        }
                )
            {
                outcomes.clear();
                server.forget_v1_pages();
            }
            if clears_outcome_cache(&body) {
                outcomes.clear();
            }
            let Some(pinned) = state.pin_owned(current.session, conn, current.instance) else {
                return (V6Reply::rejected(next_seq, V6Status::Stale), false);
            };
            let goodbye = matches!(&body, Request::Goodbye { .. });
            // R15P 的 `dispatch` 需要原请求做意图/能力/动作复核;处理路径
            // 消耗 Request,先留一份规范编码,处理后再解码给状态机复核。
            let Some(body_bytes) = lueying_protocol::encode(&body).ok() else {
                return (V6Reply::rejected(next_seq, V6Status::Denied), false);
            };
            let mut reply =
                crate::imp::handle_with_grant_pinned(state, body, Some(grant), Arc::clone(&pinned));
            reply.align_commit_parts();
            // 合并待写回队列后 ordinal 可能重复;v6 的逐项顺序必须重新编号,
            // 让宿主证明与同页动作表使用同一份连续顺序。
            for (index, part) in reply.commit_parts.iter_mut().enumerate() {
                part.ordinal = index as u32;
            }
            if let Err(reason) = v6_reply_complete(&reply, current.session, current.instance) {
                println!("拒绝 v6 应答(动作表字段不全:{reason})");
                return (V6Reply::rejected(next_seq, V6Status::Unresolved), true);
            }
            // 本批自行从当前候选构造动作表;字段不全时 R15P 会拒绝并
            // 不推进票据,这里把失败连接关闭,避免旧页继续可用。
            // `encode` 自带 4 字节长度头:复核必须按同一条帧协议取帧体,
            // 直接把整帧交给 `decode` 会把长度头当成正文,意图/能力/动作
            // 全部错位(R15X 端到端用例暴露的正是这一条)。
            let mut frame = body_bytes;
            let Some(body_for_v6) = lueying_protocol::take_frame(&mut frame)
                .ok()
                .flatten()
                .and_then(|body| lueying_protocol::decode::<Request>(&body).ok())
            else {
                return (V6Reply::rejected(next_seq, V6Status::Unresolved), true);
            };
            let mut out = server.dispatch(&previous, next_seq, intent, &body_for_v6, reply);
            if matches!(
                body_for_v6,
                Request::V1 {
                    op: lueying_protocol::v1::Operation::DeleteAuto,
                    ..
                }
            ) {
                use lueying_protocol::{V6DeletionLevel, V6DeletionReceipt, V6DeletionStatus};
                let watermark = out
                    .reply
                    .as_ref()
                    .and_then(|r| r.ext.as_ref())
                    .filter(|e| e.ok)
                    .and_then(|e| e.value["watermark"].as_u64())
                    .filter(|v| *v != 0);
                out.deletion = Some(V6DeletionReceipt {
                    status: if watermark.is_some() {
                        V6DeletionStatus::Applied
                    } else {
                        V6DeletionStatus::Rejected
                    },
                    level: if watermark.is_some() {
                        V6DeletionLevel::Logical
                    } else {
                        V6DeletionLevel::None
                    },
                    generation: out.ticket.map_or(0, |t| t.policy_gen),
                    watermark: watermark.unwrap_or(0),
                });
            }
            if state.v1.is_some() {
                server.retain_current_v1_page();
            }
            let status = out.effective_status();
            let close = status == V6Status::Unresolved;
            if status == V6Status::Accepted {
                // 只保留同一已验进程、同一文档的原回包;私密文档一个字节
                // 都不进缓存。上限 32 条/2 秒由缓存自己把关。
                let document = {
                    let s = pinned.lock();
                    (s.context_epoch, s.private)
                };
                if !document.1 {
                    outcomes.record_at(
                        Instant::now(),
                        current.v6_connection,
                        current.v6_instance,
                        next_seq,
                        document.0,
                        out.clone(),
                    );
                }
            } else {
                println!(
                    "v6 状态机拒绝 {}: seq={next_seq}, status={status:?}",
                    intent_name(intent)
                );
            }
            if status == V6Status::Accepted
                && goodbye
                && let Some(handle) =
                    state.remove_session_owned(current.session, conn, current.instance)
            {
                cleanup_session(state, current, handle, "v6 下线");
                *owner = None;
            }
            (out, close)
        }
        V6Request::HostAck {
            previous,
            next_seq,
            issued,
            batch,
        } => {
            let Some(current) = *owner else {
                return (V6Reply::rejected(next_seq, V6Status::Denied), false);
            };
            let v6_owner = V6Owner {
                session: current.session,
                v6_connection: current.v6_connection,
                v6_instance: current.v6_instance,
            };
            let check = V6Request::host_ack(previous, next_seq, issued, batch);
            if let Err(rejection) =
                v6_precheck_host_ack(server, &v6_owner, V6_PROTOCOL_VERSION, &check)
            {
                println!("拒绝 v6 HostAck: {}", rejection.as_str());
                return (V6Reply::rejected(next_seq, rejection.status()), false);
            }
            let V6Request::HostAck { issued, batch, .. } = check else {
                unreachable!()
            };
            let Some(pinned) = state.pin_owned(current.session, conn, current.instance) else {
                return (V6Reply::rejected(next_seq, V6Status::Stale), false);
            };
            let focus_epoch = pinned.lock().context_epoch;
            let out = server.host_ack(&previous, next_seq, &issued, &batch);
            let status = out.effective_status();
            if status != V6Status::Accepted {
                return (out, status == V6Status::Unresolved);
            }
            let ack = lueying_protocol::CommitAckBatch {
                session: current.session,
                incarnation: current.instance,
                focus_epoch,
                batch_id: batch.batch_id,
                outcomes: batch
                    .proofs
                    .iter()
                    .map(|proof| (proof.commit_id, proof.proof))
                    .collect(),
            };
            let _ = crate::imp::handle_with_grant_pinned(
                state,
                Request::CommitAck(ack),
                Some(grant),
                pinned,
            );
            (out, false)
        }
        V6Request::QueryOutcome {
            original_connection,
            instance,
            seq,
        } => {
            let Some(current) = *owner else {
                return (V6Reply::rejected(seq, V6Status::Denied), false);
            };
            if Some(current.v6_connection) != Some(original_connection)
                || Some(current.v6_instance) != Some(instance)
            {
                return (V6Reply::rejected(seq, V6Status::Stale), false);
            }
            let out = server.query_outcome(original_connection, instance, seq);
            if out.effective_status() != V6Status::Accepted {
                return (out, false);
            }
            // 协议层只证明「序号在窗口内」;能不能给出原写回还要看这里有没有
            // 同一连接、同一实例、同一文档的实际原回包。没有证据就是
            // `Unresolved`,绝不拿一张新票冒充写回已证实,更不恢复授权或学习。
            let Some(pinned) = state.pin_owned(current.session, conn, current.instance) else {
                return (V6Reply::rejected(seq, V6Status::Unresolved), false);
            };
            let document = {
                let s = pinned.lock();
                if s.v1.is_some()
                    && (s.private
                        || state.shared_memory.read_stamp().visible_gen != s.memory_visible_gen)
                {
                    return (V6Reply::rejected(seq, V6Status::Unresolved), false);
                }
                s.context_epoch
            };
            match outcomes.query_at(Instant::now(), original_connection, instance, seq, document) {
                Some(original) => (original, false),
                None => (V6Reply::rejected(seq, V6Status::Unresolved), false),
            }
        }
    }
}

fn v6_request_seq(request: &V6Request) -> u64 {
    match request {
        V6Request::Hello { .. } => 0,
        V6Request::Dispatch { next_seq, .. } | V6Request::HostAck { next_seq, .. } => *next_seq,
        V6Request::QueryOutcome { seq, .. } => *seq,
    }
}

fn intent_name(intent: lueying_protocol::V6Intent) -> &'static str {
    match intent {
        lueying_protocol::V6Intent::Input => "Input",
        lueying_protocol::V6Intent::Sync => "Sync",
        lueying_protocol::V6Intent::Context => "Context",
        lueying_protocol::V6Intent::Action => "Action",
        lueying_protocol::V6Intent::Page => "Page",
        lueying_protocol::V6Intent::Control => "Control",
        lueying_protocol::V6Intent::Commit => "Commit",
        lueying_protocol::V6Intent::Manage => "Manage",
    }
}

fn denied_reply(state: &State, is_key: bool) -> Reply {
    let mut reply = crate::imp::neutral(state);
    if is_key {
        reply.passthrough = true;
    }
    reply
}

fn unsupported_reply(state: &State, reason: &str) -> Reply {
    let mut reply = crate::imp::neutral(state);
    reply.ext = Some(lueying_protocol::ExtReply {
        ok: false,
        value: serde_json::Value::Null,
        error: reason.to_string(),
    });
    reply
}

// PKG11_SERVER_TESTS_BEGIN
#[cfg(test)]
mod tests {
    use super::policy::{
        AccessTier, MEDIUM_INTEGRITY_RID, PIPE_SDDL, PeerFacts, deny_reason, granted_capabilities,
        image_identity_is_trusted, normalize_windows_path, path_under, peer_verified,
        sid_last_subauthority, sid_to_string,
    };
    use lueying_protocol::CapabilitySet;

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
            process_pid: Some(4242),
            process_creation: Some(0x0102_0304_0506_0708),
            final_identity_ok: true,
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
        check_caps(
            metrics,
            tier,
            CapabilitySet::BASIC_INPUT,
            peer,
            expect_denied,
            label,
            lueying_protocol::V6_PROTOCOL_VERSION,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn check_caps(
        metrics: &mut Metrics,
        tier: AccessTier,
        required: CapabilitySet,
        peer: Option<&PeerFacts>,
        expect_denied: bool,
        label: &str,
        wire_version: u32,
    ) {
        for iteration in 0..ITERATIONS {
            let reason = deny_reason(peer, tier, required, 7, MANAGE, wire_version);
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
        // R15S:身份完全未知不入表,连基础输入也不放行;已识别受限宿主
        // (低完整性/AppContainer/受限令牌)仍可安全打字。
        check(&mut metrics, AccessTier::Host, None, true, "Host/无身份");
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
        let mut low = valid_peer();
        low.integrity_rid = Some(0x1000);
        check(
            &mut metrics,
            AccessTier::Host,
            Some(&low),
            false,
            "Host/低完整性",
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

    /// 基础输入、个人读写与学习、管理是三条独立授权线。
    /// 受限宿主/未验证对端可以安全打字,但不能借 Host 例外拿到个人或管理能力。
    #[test]
    fn capability_gate_never_widens_basic_input_into_personal_or_manage_100x() {
        use lueying_protocol::{PROTOCOL_VERSION, V4_PROTOCOL_VERSION, V6_PROTOCOL_VERSION};

        let mut metrics = Metrics::default();
        let basic = CapabilitySet::BASIC_INPUT;
        let personal_read = CapabilitySet::PERSONAL_READ;
        let personal_write = CapabilitySet::PERSONAL_WRITE;
        let manage = CapabilitySet::MANAGE;

        // R15S:身份完全未知不入表,连基础输入也不放行;个人/管理更拒绝。
        check_caps(
            &mut metrics,
            AccessTier::Host,
            basic,
            None,
            true,
            "未验证/基础输入",
            PROTOCOL_VERSION,
        );
        for (required, label) in [
            (personal_read, "未验证/个人读"),
            (personal_write, "未验证/个人写"),
            (manage, "未验证/管理"),
            (basic.union(personal_write), "未验证/基础+个人写"),
        ] {
            check_caps(
                &mut metrics,
                AccessTier::Host,
                required,
                None,
                true,
                label,
                PROTOCOL_VERSION,
            );
        }

        // 低完整性/AppContainer/受限令牌:同样只拿到基础打字。
        let mut broken = valid_peer();
        broken.app_container = Some(true);
        broken.restricted = Some(true);
        broken.integrity_rid = Some(0x1000);
        check_caps(
            &mut metrics,
            AccessTier::Host,
            basic,
            Some(&broken),
            false,
            "受限宿主/基础输入",
            PROTOCOL_VERSION,
        );
        check_caps(
            &mut metrics,
            AccessTier::Host,
            personal_write,
            Some(&broken),
            true,
            "受限宿主/个人写",
            PROTOCOL_VERSION,
        );
        check_caps(
            &mut metrics,
            AccessTier::Host,
            manage,
            Some(&broken),
            true,
            "受限宿主/管理",
            PROTOCOL_VERSION,
        );

        // 完整同用户身份当前协议:个人读写放行;管理仍要求工具映像名。
        let good = valid_peer();
        check_caps(
            &mut metrics,
            AccessTier::Host,
            basic.union(personal_read).union(personal_write),
            Some(&good),
            false,
            "验证身份/基础+个人读写",
            V6_PROTOCOL_VERSION,
        );
        check_caps(
            &mut metrics,
            AccessTier::Manage,
            manage,
            Some(&good),
            false,
            "验证身份/工具管理",
            V6_PROTOCOL_VERSION,
        );
        let mut non_tool = valid_peer();
        non_tool.image_path = Some(r"C:\Program Files\Lueying\notepad.exe".into());
        check_caps(
            &mut metrics,
            AccessTier::Host,
            personal_read,
            Some(&non_tool),
            false,
            "同目录非工具/个人读",
            V6_PROTOCOL_VERSION,
        );
        check_caps(
            &mut metrics,
            AccessTier::Host,
            manage,
            Some(&non_tool),
            true,
            "同目录非工具/管理",
            V6_PROTOCOL_VERSION,
        );

        // 普通 TSF 宿主(notepad.exe 等)不在产品安装目录,但同用户、同会话、
        // Medium 完整性:个人读写必须继续可用,管理仍被工具名拒绝。
        let mut normal_host = valid_peer();
        normal_host.image_path = Some(r"C:\Windows\notepad.exe".into());
        check_caps(
            &mut metrics,
            AccessTier::Host,
            personal_read,
            Some(&normal_host),
            false,
            "普通宿主/个人读",
            V6_PROTOCOL_VERSION,
        );
        check_caps(
            &mut metrics,
            AccessTier::Host,
            manage,
            Some(&normal_host),
            true,
            "普通宿主/管理",
            V6_PROTOCOL_VERSION,
        );
        check_caps(
            &mut metrics,
            AccessTier::Read,
            basic,
            Some(&normal_host),
            true,
            "普通宿主/只读状态",
            V6_PROTOCOL_VERSION,
        );
        assert!(peer_verified(Some(&normal_host), 7, MANAGE));
        let normal_caps = granted_capabilities(Some(&normal_host), 7, V6_PROTOCOL_VERSION, MANAGE);
        assert!(normal_caps.contains(personal_read));
        assert!(normal_caps.contains(personal_write));
        assert!(!normal_caps.contains(manage));

        // 旧协议即使身份完整也只拿基础输入:不给学习与管理权限。
        for wire_version in [
            lueying_protocol::LEGACY_PROTOCOL_VERSION,
            V4_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
        ] {
            check_caps(
                &mut metrics,
                AccessTier::Host,
                basic,
                Some(&good),
                false,
                "旧协议/基础输入",
                wire_version,
            );
            check_caps(
                &mut metrics,
                AccessTier::Host,
                personal_read,
                Some(&good),
                true,
                "旧协议/个人读",
                wire_version,
            );
            check_caps(
                &mut metrics,
                AccessTier::Host,
                personal_write,
                Some(&good),
                true,
                "旧协议/个人写",
                wire_version,
            );
            check_caps(
                &mut metrics,
                AccessTier::Host,
                manage,
                Some(&good),
                true,
                "旧协议/管理",
                wire_version,
            );
        }

        assert!(peer_verified(Some(&good), 7, MANAGE));
        assert!(!peer_verified(None, 7, MANAGE));
        assert!(!peer_verified(Some(&broken), 7, MANAGE));
        let verified_caps = granted_capabilities(
            Some(&good),
            7,
            lueying_protocol::V6_PROTOCOL_VERSION,
            MANAGE,
        );
        assert!(verified_caps.contains(personal_read));
        assert!(verified_caps.contains(personal_write));
        assert!(verified_caps.contains(manage));
        let legacy_caps = granted_capabilities(Some(&good), 7, V4_PROTOCOL_VERSION, MANAGE);
        assert_eq!(legacy_caps, CapabilitySet::BASIC_INPUT);
        let v5_caps = granted_capabilities(Some(&good), 7, PROTOCOL_VERSION, MANAGE);
        assert_eq!(v5_caps, CapabilitySet::BASIC_INPUT, "v5 只保留基础输入");
        let unverified_caps = granted_capabilities(None, 7, PROTOCOL_VERSION, MANAGE);
        assert_eq!(unverified_caps, CapabilitySet::NONE, "未知身份不入表");
        assert_eq!(metrics.unauthorized_privilege_success, 0);
        assert_eq!(metrics.denied_without_reason, 0);
        assert!(metrics.runs >= 100, "矩阵次数不足: {}", metrics.runs);
    }

    #[test]
    fn owner_replacement_never_keys_on_a_larger_connection_number_100x() {
        use super::policy::{OwnerError, OwnerRecord, OwnerTable, ProcessIdentity};

        for iteration in 0..ITERATIONS {
            let mut table = OwnerTable::default();
            table.register(7);
            let first = OwnerRecord {
                session: 1,
                connection: 7,
                instance: 1,
                process: ProcessIdentity {
                    pid: 100,
                    creation: 0x1234,
                },
                wire_version: lueying_protocol::V6_PROTOCOL_VERSION,
                v6_connection: 1,
                v6_instance: 1,
            };
            table.install(first).unwrap();
            // 更大连接号但不同进程:永远不能接管。
            let intruder = OwnerRecord {
                connection: 1000 + iteration as u64,
                instance: 1000 + iteration as u64,
                process: ProcessIdentity {
                    pid: 101,
                    creation: 0x5678,
                },
                ..first
            };
            assert_eq!(
                table.check_install(&intruder),
                Err(OwnerError::ProcessMismatch)
            );
            // 同进程但旧连接仍存活:更大的连接号也不能抢。
            let alive = OwnerRecord {
                connection: 2000 + iteration as u64,
                instance: 2000 + iteration as u64,
                ..first
            };
            assert_eq!(table.check_install(&alive), Err(OwnerError::OwnerAlive));
            // 旧连接断线后,同进程新连接才能接管。
            assert!(table.release(7).is_some());
            assert!(table.check_install(&alive).is_ok());
        }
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
        assert!(image_identity_is_trusted(r"C:\A\B\x.exe", r"C:\A"));
        assert!(!image_identity_is_trusted(r"C:\AB\x.exe", r"C:\A"));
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

// PKG11_SERVER_WIRE_E2E_BEGIN
/// R15X 的 v6 生产入口端到端:真实 wire 编解码 → `handle_v6` → 会话/协调器/
/// 封口/ACK,并验证 QueryOutcome 的短时原回包缓存。
#[cfg(test)]
mod wire_e2e_tests {
    use super::*;
    use lueying_protocol::{CapabilitySet, KeyMsg};
    use policy::MEDIUM_INTEGRITY_RID;

    const CONN: u64 = 7;
    const PID: u32 = 4242;
    const SESSION: u64 = 51;

    fn sid(authority: [u8; 6], subs: &[u32]) -> Vec<u8> {
        let mut bytes = vec![1, subs.len() as u8];
        bytes.extend_from_slice(&authority);
        for sub in subs {
            bytes.extend_from_slice(&sub.to_le_bytes());
        }
        bytes
    }

    /// 一个已核 v6 对端:同用户、同登录会话、Medium 完整性、可信目录工具。
    fn verified_peer() -> PeerFacts {
        let user = sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 1001]);
        let logon = sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001]);
        PeerFacts {
            bound_conn: Some(CONN),
            security_descriptor_ok: true,
            process_opened: true,
            token_opened: true,
            image_ok: true,
            user_sid: Some(user.clone()),
            service_user_sid: Some(user),
            logon_session: Some(0x1234_5678_9abc),
            service_logon_session: Some(0x1234_5678_9abc),
            logon_sid: Some(logon.clone()),
            service_logon_sid: Some(logon),
            integrity_rid: Some(MEDIUM_INTEGRITY_RID),
            app_container: Some(false),
            restricted: Some(false),
            image_path: Some(r"C:\Program Files\Lueying\lueying.exe".to_string()),
            trusted_dir: Some(r"C:\Program Files\Lueying".to_string()),
            process_pid: Some(PID),
            process_creation: Some(0x0102_0304_0506_0708),
            final_identity_ok: true,
        }
    }

    fn wire_request(request: V6Request) -> V6Request {
        let frame = lueying_protocol::encode(&request).expect("v6 编码");
        let mut reader = std::io::Cursor::new(frame);
        let body = lueying_protocol::read_frame(&mut reader).expect("v6 读帧");
        lueying_protocol::decode::<V6Request>(&body).expect("v6 解码")
    }

    fn wire_reply(reply: &V6Reply) -> V6Reply {
        let frame = lueying_protocol::encode(reply).expect("v6 应答编码");
        let mut reader = std::io::Cursor::new(frame);
        let body = lueying_protocol::read_frame(&mut reader).expect("v6 应答读帧");
        lueying_protocol::decode::<V6Reply>(&body).expect("v6 应答解码")
    }

    /// 一条生产 v6 连接:和 `serve` 里的状态一一对应。
    struct Harness {
        state: Arc<State>,
        peer: PeerFacts,
        admitted: CapabilitySet,
        grant: crate::imp::SessionGrant,
        server: V6Server,
        outcomes: OutcomeCache,
        owner: Option<OwnerRecord>,
        ticket: Option<lueying_protocol::V6Ticket>,
        seq: u64,
    }

    impl Harness {
        fn open() -> Self {
            let state = crate::imp::visual_state();
            let peer = verified_peer();
            let admitted = policy::admission_capabilities(
                Some(&peer),
                CONN,
                V6_PROTOCOL_VERSION,
                MANAGE_CLIENTS,
            )
            .expect("已核身份必须入表");
            let grant = crate::imp::SessionGrant::new(CONN, V6_PROTOCOL_VERSION, admitted);
            Self {
                state,
                peer,
                admitted,
                grant,
                server: V6Server::default(),
                outcomes: OutcomeCache::new(),
                owner: None,
                ticket: None,
                seq: 0,
            }
        }

        fn send(&mut self, request: V6Request) -> V6Reply {
            let request = wire_request(request);
            let Self {
                state,
                peer,
                admitted,
                grant,
                server,
                outcomes,
                owner,
                ..
            } = self;
            let (reply, close) = handle_v6(
                state,
                Wire::V6,
                CONN,
                PID,
                Some(peer),
                PeerClass::Verified,
                Some(*admitted),
                Some("lueying.exe"),
                *grant,
                server,
                outcomes,
                owner,
                request,
            );
            assert!(!close, "合法 v6 连接不得被关闭:{reply:?}");
            let reply = wire_reply(&reply);
            if let Some(ticket) = reply.ticket {
                self.ticket = Some(ticket);
            }
            reply
        }

        fn hello(&mut self) -> V6Reply {
            let reply = self.send(V6Request::hello(
                SESSION,
                "lueying.exe",
                CapabilitySet::SERVER_INTERNAL,
            ));
            assert_eq!(reply.status, V6Status::Accepted, "{reply:?}");
            assert!(self.ticket.is_some());
            reply
        }

        fn dispatch(&mut self, body: Request) -> V6Reply {
            let intent = lueying_protocol::V6Intent::classify(&body).expect("意图");
            let previous = self.ticket.expect("上一张票");
            self.seq += 1;
            self.send(V6Request::dispatch(previous, self.seq, intent, body))
        }

        fn query(&mut self, seq: u64) -> V6Reply {
            let ticket = self.ticket.expect("票");
            self.send(V6Request::query_outcome(
                ticket.connection_id,
                ticket.instance_gen,
                seq,
            ))
        }
    }

    #[test]
    #[ignore = "signed local fixture"]
    fn stage5_wire() {
        use lueying_protocol::v1::{Operation, RangePart};
        let mut h = Harness::open();
        let dir = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap());
        Arc::get_mut(&mut h.state).unwrap().v1 =
            Some(lueying_server::v1_switch::Releases::test_fixture(&dir).unwrap());
        assert_eq!(
            h.hello().reply.unwrap().publication_revision,
            lueying_protocol::v1::PAIRED_KEYS
        );
        let session = SESSION;
        let op = |op| Request::V1 { session, op };
        h.dispatch(Request::Focus {
            session,
            focused: true,
        });
        h.dispatch(normal(session, 1));
        h.dispatch(op(Operation::Snapshot {
            document: 8,
            revision: 4,
            anchor: 1,
            position: 10,
        }));
        let mut page = Reply::default();
        for (i, c) in "nihao".chars().enumerate() {
            let paired = |test| {
                op(Operation::Key {
                    test,
                    sequence: i as u64 + 1,
                    vk: c as u16,
                    scan: 1,
                    repeat: 1,
                    modifiers: 0,
                    key: KeyMsg::Letter(c),
                })
            };
            assert_eq!(
                h.dispatch(paired(true)).reply.unwrap().preedit,
                page.preedit
            );
            page = h.dispatch(paired(false)).reply.unwrap();
        }
        let slot = page.candidates.iter().position(|s| s == "你好").unwrap();
        let pick = |publication_revision| Request::PickAt {
            session,
            slot,
            publication_revision,
        };
        let stale = h.dispatch(pick(0)).reply.unwrap();
        assert!(stale.commits.is_empty());
        let write = h.dispatch(pick(page.publication_revision)).reply.unwrap();
        assert_eq!(write.commits, ["你好"]);
        assert_eq!(h.query(h.seq).reply.unwrap().commits, write.commits);
        let p = &write.commit_parts[0];
        let part = RangePart {
            id: p.commit_id,
            ordinal: 0,
            utf16_len: 2,
            status: lueying_protocol::WireWriteProof::Applied,
            document: 8,
            anchor: 1,
            revision: 5,
            start: 10,
            end: 12,
        };
        let ack = h.dispatch(op(Operation::Applied {
            meta: write.commit_batch.unwrap(),
            parts: vec![part.clone()],
        }));
        assert_eq!(ack.status, V6Status::Accepted);
        let facts = |h: &Harness| {
            h.state
                .session(session)
                .unwrap()
                .lock()
                .v1
                .as_ref()
                .unwrap()
                .facts()
        };
        // Multiple segmentations of 你好 carry no unique learning policy.
        assert_eq!(facts(&h), 0);
        for c in "ni".chars() {
            page = h
                .dispatch(Request::Key {
                    session,
                    key: KeyMsg::Letter(c),
                })
                .reply
                .unwrap();
        }
        let slot = page.candidates.iter().position(|s| s == "你").unwrap();
        let write = h
            .dispatch(Request::PickAt {
                session,
                slot,
                publication_revision: page.publication_revision,
            })
            .reply
            .unwrap();
        let part = RangePart {
            id: write.commit_parts[0].commit_id,
            utf16_len: 1,
            revision: 6,
            start: 12,
            end: 13,
            ..part
        };
        for _ in 0..2 {
            let ack = h.dispatch(op(Operation::Applied {
                meta: write.commit_batch.unwrap(),
                parts: vec![part.clone()],
            }));
            assert_eq!(ack.status, V6Status::Accepted);
            assert_eq!(facts(&h), 1);
        }
        h.dispatch(op(Operation::Undo(part)));
        assert_eq!(facts(&h), 0);
        h.dispatch(Request::Context {
            session,
            payload: lueying_protocol::ContextPayload {
                epoch: 2,
                sequence: 2,
                privacy: lueying_protocol::WirePrivacyState::Private,
                ..Default::default()
            },
        });
        assert!(
            h.dispatch(Request::Key {
                session,
                key: KeyMsg::Letter('n')
            })
            .reply
            .unwrap()
            .passthrough
        );
        assert!(
            h.state
                .session(session)
                .unwrap()
                .lock()
                .view
                .candidates
                .is_empty()
        );
        let status = h
            .dispatch(op(Operation::ProfileStatus))
            .reply
            .unwrap()
            .ext
            .unwrap();
        assert_eq!(status.value["state"], "Volatile");
        let deleted = h.dispatch(op(Operation::DeleteAuto)).deletion.unwrap();
        assert_eq!(deleted.level, lueying_protocol::V6DeletionLevel::Logical);
        assert!(deleted.watermark > 0);
        // Real v5 negotiation and paired key route; basic-only even with Normal.
        let mut owner = None;
        let session = SESSION + 1;
        let conn = CONN + 1;
        h.peer.bound_conn = Some(conn);
        let mut send = |req| {
            let mut frame = lueying_protocol::encode(&req).unwrap();
            let req = lueying_protocol::decode(
                &lueying_protocol::take_frame(&mut frame).unwrap().unwrap(),
            )
            .unwrap();
            handle_legacy(
                &h.state,
                Wire::V5,
                conn,
                PID,
                Some(&h.peer),
                Some(CapabilitySet::BASIC_INPUT),
                Some("lueying.exe"),
                crate::imp::SessionGrant::basic_only(conn, PROTOCOL_VERSION),
                &mut owner,
                req,
            )
        };
        assert_eq!(
            send(Request::Hello {
                session,
                host: "lueying.exe".into()
            })
            .publication_revision,
            lueying_protocol::v1::PAIRED_KEYS
        );
        send(normal(session, 1));
        let key = |test, sequence, key| Request::V1 {
            session,
            op: Operation::Key {
                test,
                sequence,
                key,
                vk: 78,
                scan: 1,
                repeat: 1,
                modifiers: 0,
            },
        };
        let mut raw = String::new();
        for (i, c) in "nihao".chars().enumerate() {
            let k = KeyMsg::Letter(c);
            let seq = i as u64 + 1;
            assert_eq!(send(key(true, seq, k)).preedit, raw);
            raw.push(c);
            page = send(key(false, seq, k));
            assert_eq!(page.preedit, raw);
        }
        let slot = page.candidates.iter().position(|s| s == "你好").unwrap();
        crate::imp::handle(
            &h.state,
            Request::PickAt {
                session,
                slot,
                publication_revision: page.publication_revision,
            },
        );
        let sync = send(Request::Sync { session });
        assert_eq!(sync.commits, ["你好"]);
        assert!(sync.publication_revision > page.publication_revision);
        assert!(send(Request::Sync { session }).commits.is_empty());
        let (record, handle) = h.state.release_connection(conn).unwrap();
        cleanup_session(&h.state, record, handle, "test");
        assert!(h.state.session(session).is_none());
    }

    fn normal(session: u64, epoch: u64) -> Request {
        Request::Context {
            session,
            payload: lueying_protocol::ContextPayload {
                privacy: lueying_protocol::WirePrivacyState::Normal,
                epoch,
                sequence: epoch,
                anchor_revision: epoch,
                ..lueying_protocol::ContextPayload::default()
            },
        }
    }

    /// wire 往返不得改变原请求:意图、能力位、会话号与帧体逐项一致。
    #[test]
    fn wire_dispatch_roundtrip_keeps_the_original_request() {
        let body = normal(SESSION, 1);
        let ticket =
            lueying_protocol::V6Ticket::issue(1, SESSION, 1, CapabilitySet::SERVER_INTERNAL);
        let request = V6Request::dispatch(ticket, 1, lueying_protocol::V6Intent::Context, body);
        let V6Request::Dispatch {
            previous,
            next_seq,
            intent,
            body,
        } = wire_request(request)
        else {
            panic!("解码必须仍是一条 Dispatch");
        };
        assert_eq!(previous, ticket);
        assert_eq!(next_seq, 1);
        assert_eq!(intent, lueying_protocol::V6Intent::Context);
        assert_eq!(body.kind(), "Context");
        assert_eq!(body.session_id(), Some(SESSION));
        assert_eq!(
            body.required_capabilities(),
            CapabilitySet::BASIC_INPUT,
            "Context 只需要基础输入位"
        );
    }

    #[test]
    fn v6_query_outcome_only_replays_the_original_reply_of_the_same_document() {
        let mut harness = Harness::open();
        harness.hello();
        let context = harness.dispatch(normal(SESSION, 1));
        assert_eq!(context.status, V6Status::Accepted, "{context:?}");
        let key = harness.dispatch(Request::Key {
            session: SESSION,
            key: KeyMsg::Letter('n'),
        });
        assert_eq!(key.status, V6Status::Accepted, "{key:?}");
        let key_seq = harness.seq;

        // 同一连接、同一实例、同一文档:必须原样回放原回包。
        let replayed = harness.query(key_seq);
        assert_eq!(replayed.status, V6Status::Accepted, "{replayed:?}");
        let original = key.reply.expect("原回包");
        let replayed_reply = replayed.reply.expect("回放回包");
        assert_eq!(replayed_reply.preedit, original.preedit);
        assert_eq!(replayed_reply.candidates, original.candidates);
        assert_eq!(replayed_reply.commits, original.commits);
        assert_eq!(replayed.seq, key_seq);

        // 隐私切换:缓存立刻清空,同一序号再也核实不了。
        let mut payload = lueying_protocol::ContextPayload::default();
        payload.privacy = lueying_protocol::WirePrivacyState::Private;
        payload.epoch = 2;
        let private = harness.dispatch(Request::Context {
            session: SESSION,
            payload,
        });
        assert_eq!(private.status, V6Status::Accepted, "{private:?}");
        assert_eq!(harness.outcomes.len(), 0, "隐私切换必须清空原回包");
        let lost = harness.query(key_seq);
        assert_eq!(
            lost.effective_status(),
            V6Status::Unresolved,
            "没有原回包只能 Unresolved:{lost:?}"
        );
        assert!(lost.reply.is_none());
    }

    /// HostAck 走真实协调器:确认一次后,迟到的同批 ACK 不再学习。
    #[test]
    fn v6_host_ack_confirms_exactly_once_through_the_real_coordinator() {
        let mut harness = Harness::open();
        harness.hello();
        // 真实 TSF 顺序:先报焦点,再报上下文;v6 的 focus_epoch 与提交
        // 批次的 focus_epoch 必须同源,否则批次证明会被状态机拒绝。
        let focus = harness.dispatch(Request::Focus {
            session: SESSION,
            focused: true,
        });
        assert_eq!(focus.status, V6Status::Accepted, "{focus:?}");
        let context = harness.dispatch(normal(SESSION, 1));
        assert_eq!(context.status, V6Status::Accepted, "{context:?}");
        let mut page: Option<V6Reply> = None;
        for key in ['n', 'i'] {
            let reply = harness.dispatch(Request::Key {
                session: SESSION,
                key: KeyMsg::Letter(key),
            });
            assert_eq!(reply.status, V6Status::Accepted, "{reply:?}");
            page = Some(reply);
        }
        // 动作表由这一条应答构造,序号必须取自同一份候选名单。
        let index = page
            .expect("最后一条按键应答")
            .reply
            .expect("按键回包")
            .candidates
            .iter()
            .position(|text| text == "你")
            .expect("候选“你”");
        let picked = harness.dispatch(Request::PickIndex {
            session: SESSION,
            index,
        });
        assert_eq!(picked.status, V6Status::Accepted, "{picked:?}");
        let issued = picked.ticket.expect("签发批次的票");
        let reply = picked.reply.expect("点选回包");
        let batch = lueying_protocol::V6HostAckBatch {
            batch_id: reply.commit_batch.expect("提交批次").batch_id,
            proofs: reply
                .commit_parts
                .iter()
                .filter(|part| part.commit_id.is_assigned())
                .map(|part| lueying_protocol::V6CommitProof {
                    commit_id: part.commit_id,
                    ordinal: part.ordinal,
                    utf16_len: part.utf16_len,
                    proof: lueying_protocol::WireWriteProof::Applied,
                })
                .collect(),
        };
        assert!(!batch.proofs.is_empty(), "真实提交必须带写回身份");
        // 生产模式只推进确认账与长期记忆,绝不把输入衍生增量写进共享明文
        // 词库:写回证明生效的证据是事件流与确认账,不是 user.tsv。
        let learned = harness
            .state
            .user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .revision();
        let events = harness
            .state
            .memory_service
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .event_count();
        let previous = harness.ticket.expect("票");
        harness.seq += 1;
        let ack_seq = harness.seq;
        let ack = harness.send(V6Request::host_ack(
            previous,
            ack_seq,
            issued,
            batch.clone(),
        ));
        assert_eq!(ack.status, V6Status::Accepted, "{ack:?}");
        harness.state.shared_memory.step_and_wait(64);
        assert_eq!(
            harness
                .state
                .memory_service
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .event_count(),
            events + 1,
            "写回证明必须恰好确认一次"
        );
        assert_eq!(
            harness
                .state
                .user
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .revision(),
            learned,
            "生产模式不得把自动学习写进共享明文词库"
        );
        // 同一批次第二次确认:状态机直接按重复批次拒绝,不再二次学习。
        let previous = harness.ticket.expect("票");
        harness.seq += 1;
        let again = harness.send(V6Request::host_ack(previous, harness.seq, issued, batch));
        assert_eq!(
            again.status,
            V6Status::Duplicate,
            "同一批次只能确认一次:{again:?}"
        );
        harness.state.shared_memory.step_and_wait(64);
        assert_eq!(
            harness
                .state
                .memory_service
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .event_count(),
            events + 1,
            "重复确认不得二次进入长期记忆"
        );
    }
}

/// QueryOutcome 缓存的硬上限:每会话 32 条、2 秒,换文档/换实例都不命中。
#[cfg(test)]
mod outcome_cache_tests {
    use super::*;
    use lueying_protocol::KeyMsg;

    fn reply(marker: u64) -> V6Reply {
        V6Reply {
            seq: marker,
            ..V6Reply::default()
        }
    }

    #[test]
    fn cache_is_bounded_to_32_entries_and_expires_after_two_seconds() {
        let mut cache = OutcomeCache::new();
        let now = Instant::now();
        for seq in 1..=40u64 {
            cache.record_at(now, 7, 1, seq, 0, reply(seq));
        }
        assert_eq!(cache.len(), OutcomeCache::MAX_ENTRIES);
        // 最旧的 8 条已经被挤掉。
        assert!(cache.query_at(now, 7, 1, 1, 0).is_none());
        assert!(cache.query_at(now, 7, 1, 40, 0).is_some());
        // 2 秒是硬上限:1.9 秒还命中,2.1 秒必失效。
        let almost = now + Duration::from_millis(1_900);
        assert!(cache.query_at(almost, 7, 1, 40, 0).is_some());
        let late = now + Duration::from_millis(2_100);
        assert!(cache.query_at(late, 7, 1, 40, 0).is_none());
        assert_eq!(cache.len(), 0, "过期条目必须被清掉");
    }

    #[test]
    fn cache_never_answers_a_different_instance_or_document() {
        let mut cache = OutcomeCache::new();
        let now = Instant::now();
        cache.record_at(now, 7, 3, 9, 11, reply(9));
        assert!(cache.query_at(now, 7, 3, 9, 11).is_some());
        assert!(cache.query_at(now, 8, 3, 9, 11).is_none(), "换连接号不命中");
        assert!(cache.query_at(now, 7, 4, 9, 11).is_none(), "换实例不命中");
        assert!(cache.query_at(now, 7, 3, 10, 11).is_none(), "换序号不命中");
        assert!(cache.query_at(now, 7, 3, 9, 12).is_none(), "换文档不命中");
        // 重连/隐私切换/失焦:整份清空。
        cache.bind(52);
        assert_eq!(cache.len(), 0);
        cache.record_at(now, 7, 3, 9, 11, reply(9));
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn only_new_intents_preempt_and_only_privacy_or_blur_clears() {
        use lueying_protocol::WirePrivacyState;
        for request in [
            Request::Key {
                session: 1,
                key: KeyMsg::Letter('n'),
            },
            Request::Pick {
                session: 1,
                slot: 0,
            },
            Request::PickIndex {
                session: 1,
                index: 0,
            },
            Request::SetMode {
                session: 1,
                chinese: true,
            },
            Request::CompositionTerminated { session: 1 },
        ] {
            assert!(supersedes_enhancement(&request), "{request:?}");
            assert!(!clears_outcome_cache(&request), "{request:?}");
        }
        for request in [
            Request::Sync { session: 1 },
            Request::Page {
                session: 1,
                delta: 1,
            },
            Request::Caret {
                session: 1,
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
        ] {
            assert!(!supersedes_enhancement(&request), "{request:?}");
        }
        let context = |privacy| Request::Context {
            session: 1,
            payload: lueying_protocol::ContextPayload {
                privacy,
                ..lueying_protocol::ContextPayload::default()
            },
        };
        assert!(!clears_outcome_cache(&context(WirePrivacyState::Normal)));
        assert!(clears_outcome_cache(&context(WirePrivacyState::Private)));
        assert!(clears_outcome_cache(&context(WirePrivacyState::Unknown)));
        assert!(clears_outcome_cache(&Request::Focus {
            session: 1,
            focused: false,
        }));
        assert!(!clears_outcome_cache(&Request::Focus {
            session: 1,
            focused: true,
        }));
        assert!(clears_outcome_cache(&Request::Goodbye { session: 1 }));
    }
}
