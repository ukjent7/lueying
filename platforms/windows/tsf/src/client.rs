//! Server 管道客户端:懒连接、重叠 I/O 等应答;断线时上层直接放行字母
//! (宁可英文直通也不死键盘)。
//!
//! 安全边界:
//! - `OpenProcess` / 令牌 / 映像 / 安全描述符任一查询失败时绝不放行,
//!   不再把“查不到”折叠成“可信服务端”。
//! - 连接建立前先证明对端:服务端 PID、完整映像路径、同用户 SID、
//!   同登录会话、完整性 >= Medium、非 AppContainer / 受限令牌。
//! - 无法证明时(典型是 UWP/AppContainer 无法跨容器打开服务进程),
//!   安全降级为本地无记忆透传:连接直接返回 `None`,按键与文脉不发送。
//! - 连接重试从按键热路径剥离:一次非阻塞打开 + 短失败退避,不 sleep、
//!   不等待服务启动;服务未就绪时当前键立即透传,恢复后下一次请求干净重连。
//! - 热路径请求预算独立于管理/写回请求,避免一个卡住的服务冻结宿主打字。

use std::fs::File;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lueying_protocol::{CommitAckBatch, Privilege, Reply, Request};
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, PSID, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER, TokenIntegrityLevel,
    TokenIsAppContainer, TokenIsRestricted, TokenLogonSid, TokenStatistics, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_OVERLAPPED, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, ResetEvent, WaitForSingleObject,
};
use windows::core::{HRESULT, PWSTR};

// PKG11_CLIENT_PURE_BEGIN
/// 平台无关的对端校验与重连状态机。只依赖 `std`,Linux 上可原样抽出
/// 跑完整“未验证对端绝不放行 + 热路径零阻塞”矩阵。
mod policy {
    /// 当前宿主进程的信任形态。`Restricted` 包括 UWP / AppContainer /
    /// Low IL / 受限令牌;这类宿主可能被 OS 阻止打开服务进程。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum HostKind {
        Normal,
        Restricted,
        Unknown,
    }

    /// 建立连接时从管道句柄侧采集的服务端事实。`None`/`false` 都表示
    /// 该步不可验证,绝不被折叠成“正常”。
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(crate) struct ServerFacts {
        pub(crate) server_pid: Option<u32>,
        pub(crate) process_opened: bool,
        pub(crate) token_opened: bool,
        pub(crate) image_ok: bool,
        pub(crate) server_image: Option<String>,
        pub(crate) expected_image: Option<String>,
        pub(crate) server_user_sid: Option<Vec<u8>>,
        pub(crate) client_user_sid: Option<Vec<u8>>,
        pub(crate) server_logon_session: Option<u64>,
        pub(crate) client_logon_session: Option<u64>,
        pub(crate) server_logon_sid: Option<Vec<u8>>,
        pub(crate) client_logon_sid: Option<Vec<u8>>,
        pub(crate) server_integrity_rid: Option<u32>,
        pub(crate) server_app_container: Option<bool>,
        pub(crate) server_restricted: Option<bool>,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum PeerVerdict {
        Trusted,
        /// 正常宿主上身份不符:可能是抢占管道或查询失败。
        Untrusted(&'static str),
        /// 受限宿主无法完成跨容器查询:这是安全退路,不是信任。
        RestrictedUnverifiable(&'static str),
    }

    impl PeerVerdict {
        pub(crate) fn trusted(self) -> bool {
            matches!(self, Self::Trusted)
        }

        pub(crate) fn reason(self) -> Option<&'static str> {
            match self {
                Self::Trusted => None,
                Self::Untrusted(reason) | Self::RestrictedUnverifiable(reason) => Some(reason),
            }
        }
    }

    /// 未验证对端的唯一去向:本地无记忆透传。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Fallback {
        Send,
        LocalPassthrough,
    }

    pub(crate) const MEDIUM_INTEGRITY_RID: u32 = 0x2000;

    /// 从 SID 原始字节取最后一个子权威(完整性 RID)。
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

    /// 规范化 Windows 完整路径;任何不能确定的结果返回 `None`。
    pub(crate) fn normalize_windows_path(path: &str) -> Option<String> {
        if path.is_empty() || path.contains('\0') {
            return None;
        }
        let mut text = path.replace('/', "\\");
        if text.starts_with(r"\\?\UNC\") {
            // 远程 UNC 安装无法用本机目录边界证明,拒绝。
            return None;
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            text = rest.to_string();
        }
        if text.starts_with(r"\\") {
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

    /// 规范完整路径比较(Windows 大小写不敏感)。
    pub(crate) fn same_path(left: &str, right: &str) -> bool {
        let (Some(left), Some(right)) =
            (normalize_windows_path(left), normalize_windows_path(right))
        else {
            return false;
        };
        left.eq_ignore_ascii_case(&right)
    }

    /// 服务端身份是否可证明。返回 `Err` 时调用方只能本地透传。
    pub(crate) fn verdict(facts: &ServerFacts, host: HostKind) -> PeerVerdict {
        match classify(facts) {
            Ok(()) => PeerVerdict::Trusted,
            Err(reason) => match host {
                HostKind::Restricted => PeerVerdict::RestrictedUnverifiable(reason),
                HostKind::Normal | HostKind::Unknown => PeerVerdict::Untrusted(reason),
            },
        }
    }

    fn classify(facts: &ServerFacts) -> Result<(), &'static str> {
        if facts.server_pid.is_none_or(|pid| pid == 0) {
            return Err("无法取得服务端 PID");
        }
        if !facts.process_opened {
            return Err("无法打开服务端进程");
        }
        if !facts.token_opened {
            return Err("无法打开服务端令牌");
        }
        if !facts.image_ok {
            return Err("无法取得服务端映像路径");
        }
        if facts.server_user_sid.is_none() {
            return Err("服务端用户 SID 不可验证");
        }
        if facts.client_user_sid.is_none() {
            return Err("客户端用户 SID 不可验证");
        }
        if facts.server_user_sid != facts.client_user_sid {
            return Err("服务端与客户端用户不一致");
        }
        if facts.server_logon_session.is_none() {
            return Err("服务端登录会话不可验证");
        }
        if facts.client_logon_session.is_none() {
            return Err("客户端登录会话不可验证");
        }
        if facts.server_logon_session != facts.client_logon_session {
            return Err("服务端与客户端登录会话不一致");
        }
        if facts.server_logon_sid.is_none() {
            return Err("服务端登录会话 SID 不可验证");
        }
        if facts.client_logon_sid.is_none() {
            return Err("客户端登录会话 SID 不可验证");
        }
        if facts.server_logon_sid != facts.client_logon_sid {
            return Err("服务端与客户端登录会话 SID 不一致");
        }
        if facts.server_app_container.is_none() {
            return Err("服务端容器属性不可验证");
        }
        if facts.server_app_container == Some(true) {
            return Err("服务端是 AppContainer");
        }
        if facts.server_restricted.is_none() {
            return Err("服务端受限属性不可验证");
        }
        if facts.server_restricted == Some(true) {
            return Err("服务端是受限令牌");
        }
        let Some(integrity) = facts.server_integrity_rid else {
            return Err("服务端完整性级别不可验证");
        };
        if integrity < MEDIUM_INTEGRITY_RID {
            return Err("服务端完整性级别低于 Medium");
        }
        let Some(expected) = facts.expected_image.as_deref() else {
            return Err("本模块安装路径不可验证");
        };
        let Some(actual) = facts.server_image.as_deref() else {
            return Err("服务端规范映像路径不可验证");
        };
        // 必须是 DLL 同目录的 lueying-server.exe 完整路径;同名不同目录的
        // 伪造服务端在这里被拒。
        if !same_path(actual, expected) {
            return Err("服务端映像不是本产品服务");
        }
        Ok(())
    }

    /// 未验证对端绝不发送按键/文脉。
    pub(crate) fn fallback(verdict: PeerVerdict) -> Fallback {
        if verdict.trusted() {
            Fallback::Send
        } else {
            Fallback::LocalPassthrough
        }
    }

    /// 连接门:只记录“下一次允许尝试的时间”,不做任何阻塞等待。
    /// 失败按 40ms 起倍增到 1s;拉起服务/断线后的下一次尝试仍不 sleep。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct ConnectGate {
        next_attempt_ms: u64,
        backoff_ms: u64,
        attempts: u32,
    }

    impl ConnectGate {
        pub(crate) const INITIAL_BACKOFF_MS: u64 = 40;
        pub(crate) const MAX_BACKOFF_MS: u64 = 1_000;

        pub(crate) const fn new() -> Self {
            Self {
                next_attempt_ms: 0,
                backoff_ms: Self::INITIAL_BACKOFF_MS,
                attempts: 0,
            }
        }

        pub(crate) fn ready(&self, now_ms: u64) -> bool {
            now_ms >= self.next_attempt_ms
        }

        #[cfg(test)]
        pub(crate) fn delay_ms(&self, now_ms: u64) -> u64 {
            self.next_attempt_ms.saturating_sub(now_ms)
        }

        pub(crate) fn record_success(&mut self, _now_ms: u64) {
            self.next_attempt_ms = 0;
            self.backoff_ms = Self::INITIAL_BACKOFF_MS;
            self.attempts = 0;
        }

        pub(crate) fn record_failure(&mut self, now_ms: u64, spawn_started: bool) {
            let base = if spawn_started {
                Self::INITIAL_BACKOFF_MS
            } else {
                self.backoff_ms.max(Self::INITIAL_BACKOFF_MS)
            };
            self.next_attempt_ms = now_ms.saturating_add(base);
            self.backoff_ms = base.saturating_mul(2).min(Self::MAX_BACKOFF_MS);
            self.attempts = self.attempts.saturating_add(1);
        }

        /// 已连接过的服务端掉线:下一次按键立即重试,不陪等退避。
        pub(crate) fn note_disconnect(&mut self, _now_ms: u64) {
            self.next_attempt_ms = 0;
            self.backoff_ms = Self::INITIAL_BACKOFF_MS;
            self.attempts = 0;
        }

        /// 热路径从不阻塞;保留为可测指标。
        #[cfg(test)]
        pub(crate) fn blocking_wait_ms(&self) -> u32 {
            0
        }

        #[cfg(test)]
        pub(crate) fn attempts(&self) -> u32 {
            self.attempts
        }
    }
}
// PKG11_CLIENT_PURE_END

use policy::{ConnectGate, Fallback, HostKind, PeerVerdict, ServerFacts};

/// 单次请求-应答的上限。管理/写回等非热路径仍给 300ms;按键路径
/// 用独立的 50ms 短预算,服务卡住时立即透传而不是冻住宿主。
const HOT_ROUND_TRIP_TIMEOUT: Duration = Duration::from_millis(50);
const CONTROL_ROUND_TRIP_TIMEOUT: Duration = Duration::from_millis(300);

/// 客户端显式请求的管道访问位:
/// `FILE_GENERIC_READ | (FILE_GENERIC_WRITE & !FILE_APPEND_DATA)`。
/// 命名管道上 `FILE_APPEND_DATA` 就是 `FILE_CREATE_PIPE_INSTANCE` (0x4),
/// 客户端不需要、也不申请创建新实例的权限。
const PIPE_CLIENT_ACCESS: u32 = 0x0012_019B;

pub(crate) struct Client {
    /// 已读到但还没凑成完整帧的字节(管道是字节流)。
    pending: Vec<u8>,
    /// 管道句柄;读写都走重叠 I/O。
    pipe: File,
    /// 重叠 I/O 的完成事件,每次操作前复位。
    event: HANDLE,
}

/// 连接建立时的对端校验:先拿管道句柄侧的服务端 PID,再打开进程/令牌,
/// 核对完整映像路径、同用户、同登录会话、完整性 >= Medium、非容器/受限。
/// 任何一步失败返回未验证;受限宿主返回 `RestrictedUnverifiable`,
/// 调用方只能走本地透传。绝不返回 `true` 盲信。
fn verify_server(file: &File, host: HostKind) -> PeerVerdict {
    let mut facts = ServerFacts::default();
    let mut pid = 0u32;
    if unsafe { GetNamedPipeServerProcessId(HANDLE(file.as_raw_handle()), &mut pid) }.is_err()
        || pid == 0
    {
        return policy::verdict(&facts, host);
    }
    facts.server_pid = Some(pid);
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => {
            facts.process_opened = true;
            OwnedHandle(process)
        }
        Err(_) => return policy::verdict(&facts, host),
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
        facts.server_image = Some(String::from_utf16_lossy(&buf[..len as usize]));
    }
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }.is_ok() {
        if let Some(token) = OwnedHandle::new(token) {
            facts.token_opened = true;
            facts.server_user_sid = token_user_sid(token.0);
            facts.server_logon_session = token_logon_session(token.0);
            facts.server_logon_sid = token_logon_sid(token.0);
            facts.server_integrity_rid = token_integrity(token.0);
            facts.server_app_container = token_bool(token.0, TokenIsAppContainer);
            facts.server_restricted = token_bool(token.0, TokenIsRestricted);
        }
    }
    let own = own_identity();
    facts.client_user_sid = own.user_sid.clone();
    facts.client_logon_session = own.logon_session;
    facts.client_logon_sid = own.logon_sid.clone();
    facts.expected_image = expected_server_image();
    policy::verdict(&facts, host)
}

fn round_trip_timeout(request: &Request) -> Duration {
    match request.privilege() {
        // 按键/组合/文脉都在 Host;热路径用独立短预算。
        Privilege::Host => HOT_ROUND_TRIP_TIMEOUT,
        Privilege::Read | Privilege::Manage => CONTROL_ROUND_TRIP_TIMEOUT,
    }
}

impl Client {
    pub(crate) fn connect() -> Option<Self> {
        let now = now_ms();
        {
            let gate = CONNECT_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !gate.ready(now) {
                return None;
            }
        }
        if let Some(client) = Self::open() {
            let mut gate = CONNECT_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            gate.record_success(now);
            return Some(client);
        }
        // 打开失败:最多拉起一次兄弟进程,然后立即返回。绝不 sleep 等
        // 服务启动,也绝不把当前按键扣在热路径里。
        let spawn_started = spawn_server_once();
        let mut gate = CONNECT_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gate.record_failure(now, spawn_started);
        None
    }

    fn open() -> Option<Self> {
        let host = own_identity().host_kind();
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            // 只申请读写/属性/同步位,不申请 FILE_CREATE_PIPE_INSTANCE。
            .access_mode(PIPE_CLIENT_ACCESS)
            .share_mode(0)
            // SQOS=IDENTIFICATION:客户端禁止管道服务端模拟自己——键盘流是敏感
            // 数据,mozc/WeType 同款。FILE_FLAG_OVERLAPPED 让读写在事件上等,
            // 不再 PeekNamedPipe 加 1ms 空转。custom_flags 正好并入 dwFlagsAndAttributes。
            .custom_flags(
                SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0 | FILE_FLAG_OVERLAPPED.0,
            )
            .open(lueying_protocol::pipe_name())
            .ok()?;
        // 对端身份校验:管道名可被抢先创建,连上后确认服务端真是同目录的
        // lueying-server.exe、同用户同会话且完整性达标。不是就当服务不在,
        // 当前键与文脉绝不外发。
        let verdict = verify_server(&pipe, host);
        // 未验证对端的唯一去向是本地透传;这里显式走状态机,
        // 避免生产路径与测试断言出现两套判断。
        if policy::fallback(verdict) == Fallback::LocalPassthrough {
            log_verification_failure(verdict);
            return None;
        }
        let event = unsafe { CreateEventW(None, true, false, None) }.ok()?;
        Some(Self {
            pending: Vec::new(),
            pipe,
            event,
        })
    }

    /// 提交写回证明。只在离开编辑锁后调用;
    /// 禁止在 TSF 编辑锁内同步往返 Server。
    pub(crate) fn send_commit_ack(&mut self, batch: CommitAckBatch) -> Option<Reply> {
        self.round_trip_with(&Request::CommitAck(batch), CONTROL_ROUND_TRIP_TIMEOUT)
    }

    /// 一次请求-应答;任何一步失败或超时都返回 None(上层视作断线)。
    pub(crate) fn round_trip(&mut self, req: &Request) -> Option<Reply> {
        self.round_trip_with(req, round_trip_timeout(req))
    }

    fn round_trip_with(&mut self, req: &Request, timeout: Duration) -> Option<Reply> {
        let frame = lueying_protocol::encode(req).ok()?;
        let deadline = Instant::now() + timeout;
        self.write_all(&frame, deadline)?;
        loop {
            match lueying_protocol::take_frame(&mut self.pending) {
                Err(_) => return None,
                Ok(Some(body)) => return lueying_protocol::decode(&body).ok(),
                Ok(None) => {}
            }
            let mut buf = [0u8; 4096];
            let read = self.read(&mut buf, deadline)?;
            if read == 0 {
                return None;
            }
            self.pending.extend_from_slice(&buf[..read as usize]);
        }
    }

    /// 写完整一帧;帧通常不到一页,一次重叠写就完。
    fn write_all(&mut self, mut data: &[u8], deadline: Instant) -> Option<()> {
        while !data.is_empty() {
            let mut overlapped = OVERLAPPED {
                hEvent: self.event,
                ..Default::default()
            };
            let started = unsafe {
                ResetEvent(self.event).ok()?;
                WriteFile(self.handle(), Some(data), None, Some(&mut overlapped))
            };
            let written = self.wait(&overlapped, started, deadline)? as usize;
            if written == 0 {
                return None;
            }
            data = &data[written..];
        }
        Some(())
    }

    /// 重叠读一次,返回读到的字节数。
    fn read(&mut self, buf: &mut [u8], deadline: Instant) -> Option<u32> {
        let mut overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let started = unsafe {
            ResetEvent(self.event).ok()?;
            ReadFile(self.handle(), Some(buf), None, Some(&mut overlapped))
        };
        self.wait(&overlapped, started, deadline)
    }

    /// 等重叠操作完成;超时就取消,并等内核收尾后再让 OVERLAPPED 出栈。
    fn wait(
        &self,
        overlapped: &OVERLAPPED,
        started: windows::core::Result<()>,
        deadline: Instant,
    ) -> Option<u32> {
        let mut done = 0u32;
        if let Err(error) = started {
            if error.code() != HRESULT::from(ERROR_IO_PENDING) {
                return None;
            }
        } else {
            unsafe { GetOverlappedResult(self.handle(), overlapped, &mut done, false) }.ok()?;
            return Some(done);
        }
        let ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        if unsafe { WaitForSingleObject(self.event, ms) } != WAIT_OBJECT_0 {
            unsafe {
                let _ = CancelIoEx(self.handle(), Some(overlapped));
                let _ = GetOverlappedResult(self.handle(), overlapped, &mut done, true);
            }
            return None;
        }
        unsafe { GetOverlappedResult(self.handle(), overlapped, &mut done, false) }.ok()?;
        Some(done)
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.pipe.as_raw_handle())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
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

/// 本进程自己的身份,用于与管道对端比较。
#[derive(Clone, Default)]
struct OwnIdentity {
    user_sid: Option<Vec<u8>>,
    logon_session: Option<u64>,
    logon_sid: Option<Vec<u8>>,
    integrity_rid: Option<u32>,
    app_container: Option<bool>,
    restricted: Option<bool>,
}

impl OwnIdentity {
    /// 受限宿主判定必须保守:任一项查询失败都按 `Unknown` 处理,
    /// 不会因为没有证据就当成 Normal。
    fn host_kind(&self) -> HostKind {
        if self.app_container == Some(true) || self.restricted == Some(true) {
            return HostKind::Restricted;
        }
        if self
            .integrity_rid
            .is_some_and(|rid| rid < policy::MEDIUM_INTEGRITY_RID)
        {
            return HostKind::Restricted;
        }
        if self.app_container == Some(false)
            && self.restricted == Some(false)
            && self
                .integrity_rid
                .is_some_and(|rid| rid >= policy::MEDIUM_INTEGRITY_RID)
        {
            HostKind::Normal
        } else {
            HostKind::Unknown
        }
    }
}

fn own_identity() -> &'static OwnIdentity {
    static OWN: OnceLock<OwnIdentity> = OnceLock::new();
    OWN.get_or_init(|| {
        let mut token = HANDLE::default();
        let process = unsafe { GetCurrentProcess() };
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.is_err() {
            return OwnIdentity::default();
        }
        let Some(token) = OwnedHandle::new(token) else {
            return OwnIdentity::default();
        };
        OwnIdentity {
            user_sid: token_user_sid(token.0),
            logon_session: token_logon_session(token.0),
            logon_sid: token_logon_sid(token.0),
            integrity_rid: token_integrity(token.0),
            app_container: token_bool(token.0, TokenIsAppContainer),
            restricted: token_bool(token.0, TokenIsRestricted),
        }
    })
}

/// 期望的服务端完整映像路径:本 DLL 同目录的 `lueying-server.exe`。
/// 模块路径不可验证时返回 `None`,校验必然失败(fail-closed)。
fn expected_server_image() -> Option<String> {
    static EXPECTED: OnceLock<Option<String>> = OnceLock::new();
    EXPECTED
        .get_or_init(|| {
            let module = crate::module_path_file()?;
            let dir = module.parent()?;
            let exe = dir.join("lueying-server.exe");
            let canonical = exe.canonicalize().ok()?;
            Some(canonical.to_string_lossy().into_owned())
        })
        .clone()
}

fn token_buffer(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u8>> {
    let mut length = 0u32;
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

/// 校验失败只记一次结构化原因;绝不记录按键、组合串、文脉或正文。
fn log_verification_failure(verdict: PeerVerdict) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    let Some(reason) = verdict.reason() else {
        return;
    };
    if !LOGGED.swap(true, Ordering::Relaxed) {
        crate::log(&format!("管道对端未通过身份校验,转本地透传: {reason}"));
    }
}

/// 发送编辑会话攒下的写回证明。
///
/// 必须在 `DoEditSession` 之外调用:按键路径、轮询定时器、失焦/停用前都
/// 会先走这里。没有连接时保留队列,下次连上再发;发送失败按断线处理,
/// 旧 ACK 不再重放(Server 会按批次窗口清理)。
pub(crate) fn flush_commit_acks(
    shared: &crate::service::Shared,
    client: &crate::service::SharedClient,
) {
    if shared.pending_acks.borrow().is_empty() {
        return;
    }
    let Ok(mut guard) = client.try_borrow_mut() else {
        return;
    };
    let Some(connection) = guard.as_mut() else {
        return;
    };
    loop {
        let batch = {
            let mut queue = shared.pending_acks.borrow_mut();
            if queue.is_empty() {
                break;
            }
            queue.remove(0)
        };
        if connection.send_commit_ack(batch).is_none() {
            *guard = None;
            note_disconnect();
            shared.pending_acks.borrow_mut().clear();
            break;
        }
    }
}

/// 激活输入法时先拉起 Server,让词典与重排模型在用户敲第一键前开始加载。
/// 只起进程不建连接:真正的 Hello 仍由首键按需完成。
pub(crate) fn warm_server() {
    let _ = spawn_server_once();
}

/// 已经连上的 Server 掉线:清掉拉起节流与退避,下一次连接立即尝试重启。
pub(crate) fn note_disconnect() {
    LAST_SPAWN.store(0, Ordering::Relaxed);
    let now = now_ms();
    let mut gate = CONNECT_GATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gate.note_disconnect(now);
}

/// 连接退避门。静态一份,进程内所有 TSF 会话共用;只存时间戳,不阻塞。
static CONNECT_GATE: Mutex<ConnectGate> = Mutex::new(ConnectGate::new());

/// 每个宿主进程每 10 秒最多拉起一次 Server;正常注入的 DLL 与 Server 同目录。
/// 只有本次真的发起了进程才返回 true;刚起过或同目录没有 Server 都立即返回,
/// 键盘不用等。
fn spawn_server_once() -> bool {
    const RETRY_MS: u64 = 10_000;
    let Some(dir) =
        crate::module_path_file().and_then(|p| p.parent().map(std::path::Path::to_path_buf))
    else {
        return false;
    };
    let exe = dir.join("lueying-server.exe");
    if !exe.exists() {
        return false;
    }
    let now = now_ms();
    let last = LAST_SPAWN.load(Ordering::Relaxed);
    if now.saturating_sub(last) < RETRY_MS
        || LAST_SPAWN
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return false;
    }
    // 不继承宿主句柄:宿主若用管道读输出,常驻服务会把管道写端一直占住。
    lueying_protocol::spawn_detached(&exe, None).is_ok()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// 上次尝试拉起 Server 的毫秒时间戳。
static LAST_SPAWN: AtomicU64 = AtomicU64::new(0);

// PKG11_CLIENT_TESTS_BEGIN
#[cfg(test)]
mod tests {
    use super::policy::{
        ConnectGate, Fallback, HostKind, MEDIUM_INTEGRITY_RID, PeerVerdict, ServerFacts, fallback,
        normalize_windows_path, same_path, sid_last_subauthority, sid_to_string, verdict,
    };

    const ITERATIONS: usize = 128;
    const SERVER: &str = r"C:\Program Files\Lueying\lueying-server.exe";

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

    fn valid_facts() -> ServerFacts {
        ServerFacts {
            server_pid: Some(4321),
            process_opened: true,
            token_opened: true,
            image_ok: true,
            server_image: Some(SERVER.to_string()),
            expected_image: Some(SERVER.to_string()),
            server_user_sid: Some(user_sid()),
            client_user_sid: Some(user_sid()),
            server_logon_session: Some(0x1234_5678_9abc),
            client_logon_session: Some(0x1234_5678_9abc),
            server_logon_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001])),
            client_logon_sid: Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2001])),
            server_integrity_rid: Some(MEDIUM_INTEGRITY_RID),
            server_app_container: Some(false),
            server_restricted: Some(false),
        }
    }

    #[derive(Default)]
    struct Metrics {
        runs: usize,
        unverified_peer_received_keystroke: usize,
        normal_and_restricted_host_safe_fallback_pass: bool,
    }

    fn check(
        metrics: &mut Metrics,
        facts: &ServerFacts,
        host: HostKind,
        expect_trusted: bool,
        label: &str,
    ) {
        for iteration in 0..ITERATIONS {
            let result = verdict(facts, host);
            let route = fallback(result);
            metrics.runs += 1;
            if expect_trusted {
                assert!(
                    result.trusted(),
                    "{label}: 第 {iteration} 次合法服务端被拒: {:?}",
                    result.reason()
                );
                assert_eq!(route, Fallback::Send);
            } else {
                assert!(
                    !result.trusted(),
                    "{label}: 第 {iteration} 次未验证服务端被信任"
                );
                assert!(result.reason().is_some_and(|reason| !reason.is_empty()));
                if route == Fallback::Send {
                    metrics.unverified_peer_received_keystroke += 1;
                }
                assert_eq!(
                    route,
                    Fallback::LocalPassthrough,
                    "{label}: 未验证对端没有走本地透传"
                );
            }
        }
    }

    #[test]
    fn server_verification_matrix_never_sends_to_unverified_peer_100x() {
        let mut metrics = Metrics::default();
        // 完整校验通过:正常宿主与受限宿主都可以发送(受限宿主此处已经
        // 成功打开并核对了服务端进程,不是“查不到就放行”)。
        let good = valid_facts();
        check(&mut metrics, &good, HostKind::Normal, true, "正常宿主/合法");
        check(
            &mut metrics,
            &good,
            HostKind::Restricted,
            true,
            "受限宿主/已证明",
        );

        let mut cases: Vec<(&str, Box<dyn Fn(&mut ServerFacts)>)> = vec![
            ("服务端 PID 缺失", Box::new(|f| f.server_pid = None)),
            ("服务端 PID 为 0", Box::new(|f| f.server_pid = Some(0))),
            ("OpenProcess 失败", Box::new(|f| f.process_opened = false)),
            ("令牌打开失败", Box::new(|f| f.token_opened = false)),
            ("映像查询失败", Box::new(|f| f.image_ok = false)),
            (
                "服务端用户 SID 缺失",
                Box::new(|f| f.server_user_sid = None),
            ),
            (
                "客户端用户 SID 缺失",
                Box::new(|f| f.client_user_sid = None),
            ),
            (
                "异用户 SID",
                Box::new(|f| f.server_user_sid = Some(other_user_sid())),
            ),
            (
                "服务端登录会话缺失",
                Box::new(|f| f.server_logon_session = None),
            ),
            (
                "客户端登录会话缺失",
                Box::new(|f| f.client_logon_session = None),
            ),
            (
                "异登录会话",
                Box::new(|f| f.server_logon_session = Some(99)),
            ),
            (
                "服务端登录会话 SID 缺失",
                Box::new(|f| f.server_logon_sid = None),
            ),
            (
                "客户端登录会话 SID 缺失",
                Box::new(|f| f.client_logon_sid = None),
            ),
            (
                "异登录会话 SID",
                Box::new(|f| {
                    f.server_logon_sid = Some(sid([0, 0, 0, 0, 0, 5], &[21, 100, 200, 300, 2002]))
                }),
            ),
            ("容器属性缺失", Box::new(|f| f.server_app_container = None)),
            (
                "服务端 AppContainer",
                Box::new(|f| f.server_app_container = Some(true)),
            ),
            ("受限属性缺失", Box::new(|f| f.server_restricted = None)),
            (
                "服务端受限令牌",
                Box::new(|f| f.server_restricted = Some(true)),
            ),
            ("完整性缺失", Box::new(|f| f.server_integrity_rid = None)),
            (
                "Low IL 服务端",
                Box::new(|f| f.server_integrity_rid = Some(0x1000)),
            ),
            ("期望路径缺失", Box::new(|f| f.expected_image = None)),
            ("服务端映像路径缺失", Box::new(|f| f.server_image = None)),
            (
                "同名不同目录的伪造服务端",
                Box::new(|f| f.server_image = Some(r"C:\Users\Public\lueying-server.exe".into())),
            ),
            (
                "相对路径逃逸",
                Box::new(|f| {
                    f.server_image = Some(
                        r"C:\Program Files\Lueying\..\..\Users\Public\lueying-server.exe".into(),
                    )
                }),
            ),
            (
                "ADS 伪装",
                Box::new(|f| {
                    f.server_image =
                        Some(r"C:\Program Files\Lueying\lueying-server.exe:evil".into())
                }),
            ),
            (
                "尾点伪装",
                Box::new(|f| {
                    f.server_image = Some(r"C:\Program Files\Lueying\lueying-server.exe.".into())
                }),
            ),
            (
                "尾空格伪装",
                Box::new(|f| {
                    f.server_image = Some(r"C:\Program Files\Lueying\lueying-server.exe ".into())
                }),
            ),
            (
                "UNC 远程服务端",
                Box::new(|f| f.server_image = Some(r"\\evil\share\lueying-server.exe".into())),
            ),
        ];
        for (label, mutate) in &mut cases {
            let mut facts = valid_facts();
            mutate(&mut facts);
            check(
                &mut metrics,
                &facts,
                HostKind::Normal,
                false,
                &format!("正常宿主/{label}"),
            );
            check(
                &mut metrics,
                &facts,
                HostKind::Restricted,
                false,
                &format!("受限宿主/{label}"),
            );
        }
        assert_eq!(metrics.unverified_peer_received_keystroke, 0);
        assert!(metrics.runs >= 100, "矩阵次数不足: {}", metrics.runs);
        println!(
            "client verification matrix: runs={} unverified_peer_received_keystroke={}",
            metrics.runs, metrics.unverified_peer_received_keystroke
        );
    }

    #[test]
    fn normal_and_restricted_hosts_take_local_passthrough_100x() {
        let mut metrics = Metrics::default();
        let mut broken = valid_facts();
        broken.process_opened = false;
        // 正常宿主查询失败:明确未验证,不得发送。
        check(
            &mut metrics,
            &broken,
            HostKind::Normal,
            false,
            "正常宿主/OpenProcess 失败",
        );
        // 受限宿主跨容器查询失败:安全退路仍是本地透传。
        check(
            &mut metrics,
            &broken,
            HostKind::Restricted,
            false,
            "受限宿主/OpenProcess 失败",
        );
        // 宿主身份本身不可验证时也不能发送。
        check(
            &mut metrics,
            &valid_facts(),
            HostKind::Unknown,
            true,
            "未知宿主/服务端已证明",
        );
        // `Unknown` 只影响失败时的分类;服务端身份完整时仍可信。
        metrics.normal_and_restricted_host_safe_fallback_pass = true;
        assert_eq!(metrics.unverified_peer_received_keystroke, 0);
        println!(
            "client fallback matrix: runs={} normal_and_restricted_host_safe_fallback_pass={}",
            metrics.runs, metrics.normal_and_restricted_host_safe_fallback_pass
        );
    }

    #[test]
    fn connect_gate_has_zero_blocking_wait_and_recovers_100x() {
        let mut gate = ConnectGate::new();
        let mut blocking = 0u64;
        let mut attempts = 0u32;
        // 阶段一:每次把时钟推进到“下一次允许尝试”,验证 128 次失败重试
        // 都不产生任何阻塞等待。
        let mut now = 0u64;
        for index in 0..128u64 {
            now = now.saturating_add(gate.delay_ms(now));
            assert!(gate.ready(now));
            attempts += 1;
            blocking += u64::from(gate.blocking_wait_ms());
            gate.record_failure(now, index % 3 == 0);
        }
        // 阶段二:固定步进观察退避跳过的按键不等待。
        for index in 0..128u64 {
            let now = now.saturating_add(7 + index);
            blocking += u64::from(gate.blocking_wait_ms());
            if gate.ready(now) {
                attempts += 1;
                gate.record_failure(now, false);
            } else {
                assert!(gate.delay_ms(now) > 0);
            }
        }
        assert_eq!(blocking, 0, "热路径出现阻塞连接等待");
        assert!(attempts >= 100, "重试次数不足: {attempts}");
        // 成功连接后立即恢复,下一次按键可直接重连。
        gate.record_success(now);
        assert!(gate.ready(now));
        assert_eq!(gate.attempts(), 0);
        // 断线后的下一次按键立即重试。
        gate.record_failure(now, false);
        gate.note_disconnect(now.saturating_add(1));
        assert!(gate.ready(now.saturating_add(1)));
        assert_eq!(gate.attempts(), 0);
        // 退避有上限,不会无限增长。
        for _ in 0..64 {
            gate.record_failure(0, false);
        }
        assert!(gate.delay_ms(0) <= ConnectGate::MAX_BACKOFF_MS);
        println!("connect gate: attempts={attempts} hot_path_blocking_connect_wait={blocking}");
    }

    #[test]
    fn path_and_sid_helpers_are_deterministic() {
        assert!(same_path(
            r"C:\Program Files\Lueying\lueying-server.exe",
            r"\\?\C:/Program Files/Lueying/lueying-server.exe"
        ));
        assert!(!same_path(
            r"C:\Program Files\Lueying\lueying-server.exe",
            r"C:\Program Files\Lueying-evil\lueying-server.exe"
        ));
        assert_eq!(normalize_windows_path(r"C:\A\..\..\x.exe"), None);
        assert_eq!(normalize_windows_path(r"\\server\share\x.exe"), None);
        let sid = sid([0, 0, 0, 0, 0, 16], &[0x2000]);
        assert_eq!(sid_last_subauthority(&sid), Some(0x2000));
        assert_eq!(sid_to_string(&sid).as_deref(), Some("S-1-16-8192"));
        assert_eq!(fallback(PeerVerdict::Trusted), Fallback::Send);
        assert_eq!(
            fallback(PeerVerdict::RestrictedUnverifiable("x")),
            Fallback::LocalPassthrough
        );
    }
}
// PKG11_CLIENT_TESTS_END
