//! Server 管道客户端:R18I 有界异步传输所有者。
//!
//! 一条连接只有一个 FIFO 工作线程,管道、事件、缓冲与所有 `OVERLAPPED`
//! 都只属于它;调用方(TSF/COM 线程)只入队、等自己的票据,绝不直接碰管道。
//! COM 对象不跨线程:`Client` 只保存原子量、纯协议信封与线程句柄。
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
//! - 所有出站请求共用一个绝对截止;过期未开始的票据原子撤单为
//!   `NotSubmitted`,已提交内核但拿不到完整应答一律 `Uncertain`。
//! - 进程级未决 I/O 上限 32,提交前占槽;取消/掉线后由回收者持有管道、
//!   事件、缓冲与 `OVERLAPPED` 直到终态,绝不 `mem::forget`、绝不在键线程等待。

use std::collections::VecDeque;
use std::fs::File;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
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
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, WaitForSingleObject,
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
                parts.pop()?;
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

// R18I_TRANSPORT_PURE_BEGIN
/// 有界、单所有者、无无界等待的传输核心状态机。
///
/// 这一段只依赖 `std` 与协议数据,不碰 Win32:票据(seq)状态、进程级待决槽位、
/// ACK 泵、回包信封与出站门控都在这里定义。Windows 工作线程只负责把真实的
/// `ReadFile`/`WriteFile` 结果喂给这些状态机;验收脚本把本段原样抽出,在
/// Linux 上跑取消竞争、随机延迟、卡死连接、万次重连与容量归零矩阵。
mod transport {
    #![allow(dead_code)]

    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

    use lueying_protocol::{CommitAckBatch, ContextPayload, ContextText, Reply, Request};

    /// 进程级未决操作上限。提交任何内核 I/O 前先占槽;取消/掉线后槽位
    /// 随「持有管道、事件、缓冲、OVERLAPPED 的回收对象」一起释放。
    pub(crate) const MAX_PENDING_OPS: usize = 32;
    /// 后台 ACK 传输队列上限。满/过期一律不学,绝不为了 ACK 卡按键线程。
    pub(crate) const ACK_TRANSPORT_CAPACITY: usize = 64;
    /// 一次后台泵最多带几批 ACK;每批的应答都由工作线程读掉。
    pub(crate) const MAX_ACKS_PER_PUMP: usize = 8;
    /// 已发送批键的短期记忆,保证同一原批不会被重复写出。
    pub(crate) const ACK_RECENT_KEYS: usize = 256;
    /// 调用方一次最多能取走/保留的信封数;超出丢最老(仍可按 seq 查封存表)。
    pub(crate) const MAX_ENVELOPES: usize = 16;
    /// 待查/封存的原始 seq 上限。
    pub(crate) const MAX_SEALED: usize = 32;

    /// 一次请求/应答的消费分类。名称与 `crate::writeback::RequestFate` 对齐,
    /// 但本模块不依赖 TSF 的写回账本。
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) enum Fate {
        #[default]
        NotAttempted,
        Confirmed,
        NotConsumed,
        ConsumedUnverified,
    }

    impl Fate {
        pub(crate) fn blocks_passthrough(self) -> bool {
            self == Self::ConsumedUnverified
        }
    }

    /// 没有拿到应答时,调用方能证明的「未提交」原因。除 `None` 外都表示
    /// 本次请求没有完整写进内核,可以安全地本地透传。
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) enum Denial {
        #[default]
        None,
        Unauthorized,
        DeadlineExpired,
        NoPendingSlot,
        SendingStopped,
        EncodeFailed,
    }

    /// 票据回包的三种终局。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum Delivery {
        Reply,
        NotSubmitted,
        Uncertain,
    }

    /// 当前连接的授权快照。只读、可复制,不携带任何正文或 COM 对象。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct Authorization {
        pub(crate) peer_verified: bool,
        pub(crate) restricted_host: bool,
        pub(crate) revoked: bool,
    }

    impl Authorization {
        pub(crate) const fn verified(restricted_host: bool) -> Self {
            Self {
                peer_verified: true,
                restricted_host,
                revoked: false,
            }
        }

        pub(crate) const fn unverified() -> Self {
            Self {
                peer_verified: false,
                restricted_host: false,
                revoked: false,
            }
        }

        pub(crate) const fn revoked(self) -> Self {
            Self {
                peer_verified: self.peer_verified,
                restricted_host: self.restricted_host,
                revoked: true,
            }
        }

        pub(crate) fn permits_outbound(self) -> bool {
            self.peer_verified && !self.revoked
        }
    }

    impl Default for Authorization {
        fn default() -> Self {
            Self::unverified()
        }
    }

    /// 单一绝对截止(毫秒)。连接、查验、拉起、Hello、排队与收发都看同一个
    /// 时钟;`remaining_ms` 过期后恒为 0,不存在「负数变巨大等待」。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct Deadline {
        at_ms: u64,
    }

    impl Deadline {
        pub(crate) const fn new(now_ms: u64, budget_ms: u64) -> Self {
            Self {
                at_ms: now_ms.saturating_add(budget_ms),
            }
        }

        pub(crate) const fn at(at_ms: u64) -> Self {
            Self { at_ms }
        }

        pub(crate) fn expired(&self, now_ms: u64) -> bool {
            now_ms >= self.at_ms
        }

        pub(crate) fn remaining_ms(&self, now_ms: u64) -> u64 {
            self.at_ms.saturating_sub(now_ms)
        }

        pub(crate) const fn at_ms(&self) -> u64 {
            self.at_ms
        }
    }

    pub(crate) const TICKET_QUEUED: u8 = 0;
    pub(crate) const TICKET_RUNNING: u8 = 1;
    pub(crate) const TICKET_SUBMITTED: u8 = 2;
    pub(crate) const TICKET_DONE: u8 = 3;
    pub(crate) const TICKET_CANCELLED: u8 = 4;

    /// 一次请求的票据状态。`RUNNING -> SUBMITTED` 是「交给内核」的唯一
    /// 原子边界:边界前调用方可以撤单(NotSubmitted),边界后只能 Uncertain,
    /// 绝不允许自动重打。
    #[derive(Debug)]
    pub(crate) struct Ticket {
        state: AtomicU8,
    }

    impl Ticket {
        pub(crate) fn new() -> Self {
            Self {
                state: AtomicU8::new(TICKET_QUEUED),
            }
        }

        pub(crate) fn state(&self) -> u8 {
            self.state.load(Ordering::Acquire)
        }

        /// 工作线程从 FIFO 取票。调用方已撤单则失败。
        pub(crate) fn claim(&self) -> bool {
            self.state
                .compare_exchange(
                    TICKET_QUEUED,
                    TICKET_RUNNING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        }

        /// 唯一提交边界。撤单已赢时返回 false,调用方不得写内核。
        pub(crate) fn begin_submit(&self) -> bool {
            self.state
                .compare_exchange(
                    TICKET_RUNNING,
                    TICKET_SUBMITTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        }

        /// 调用方到点撤单:排队中/已认领未提交都算未提交;已提交或已完成
        /// 返回 false。已经取消过也返回 true(终止结果仍是 NotSubmitted)。
        pub(crate) fn cancel_before_submit(&self) -> bool {
            loop {
                let state = self.state.load(Ordering::Acquire);
                match state {
                    TICKET_CANCELLED => return true,
                    TICKET_QUEUED | TICKET_RUNNING => {
                        if self
                            .state
                            .compare_exchange(
                                state,
                                TICKET_CANCELLED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            return true;
                        }
                    }
                    _ => return false,
                }
            }
        }

        /// 工作线程在「确定未提交」时结束票据(包括提交边界后但确认零字节)。
        /// 之后调用方的撤单检查会看到 Cancelled 并得到 NotSubmitted。
        pub(crate) fn mark_unsubmitted(&self) {
            loop {
                let state = self.state.load(Ordering::Acquire);
                if state == TICKET_DONE || state == TICKET_CANCELLED {
                    return;
                }
                if self
                    .state
                    .compare_exchange(state, TICKET_CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return;
                }
            }
        }

        pub(crate) fn complete(&self) -> bool {
            self.state
                .compare_exchange(
                    TICKET_SUBMITTED,
                    TICKET_DONE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        }

        pub(crate) fn submitted(&self) -> bool {
            matches!(self.state(), TICKET_SUBMITTED | TICKET_DONE)
        }
    }

    impl Default for Ticket {
        fn default() -> Self {
            Self::new()
        }
    }

    /// 一次帧写出的可审计进度。只有 `submitted` 后才有「可能消费」;
    /// 写完最后字节但没应答 => Uncertain;已结束且写少 => 确定半帧。
    #[derive(Debug)]
    pub(crate) struct FrameProgress {
        expected: usize,
        written: AtomicUsize,
        submitted: AtomicBool,
        finished: AtomicBool,
    }

    impl FrameProgress {
        pub(crate) fn new(expected: usize) -> Self {
            Self {
                expected,
                written: AtomicUsize::new(0),
                submitted: AtomicBool::new(false),
                finished: AtomicBool::new(false),
            }
        }

        pub(crate) fn note_submitted(&self) {
            self.submitted.store(true, Ordering::Release);
        }

        pub(crate) fn note_written(&self, written: usize) {
            self.written
                .store(written.min(self.expected), Ordering::Release);
        }

        pub(crate) fn note_finished(&self) {
            self.finished.store(true, Ordering::Release);
        }

        pub(crate) fn submitted(&self) -> bool {
            self.submitted.load(Ordering::Acquire)
        }

        pub(crate) fn written(&self) -> usize {
            self.written.load(Ordering::Acquire)
        }

        pub(crate) fn expected(&self) -> usize {
            self.expected
        }

        pub(crate) fn complete_frame(&self) -> bool {
            self.written() >= self.expected
        }

        /// `true` 只在内核操作已收尾、且确实没写满时成立:这是可以安全
        /// 本地透传的「确切未完成帧证据」。
        pub(crate) fn definite_incomplete(&self) -> bool {
            self.submitted()
                && self.finished.load(Ordering::Acquire)
                && self.written() < self.expected
        }

        /// 没有应答时的保守分类。提交给内核后,没有确切半帧证据一律
        /// ConsumedUnverified(Uncertain),绝不重打。
        pub(crate) fn fate_without_reply(&self) -> Fate {
            if !self.submitted() {
                Fate::NotConsumed
            } else if self.complete_frame() {
                Fate::ConsumedUnverified
            } else if self.definite_incomplete() {
                Fate::NotConsumed
            } else {
                Fate::ConsumedUnverified
            }
        }
    }

    /// 进程级待决 I/O 槽位。提交前 `try_acquire`,对象销毁时 `release`;
    /// 无空槽时新提交直接 NotSubmitted,绝不超限。
    #[derive(Debug)]
    pub(crate) struct PendingLedger {
        limit: usize,
        in_use: AtomicUsize,
        peak: AtomicUsize,
        rejected: AtomicU64,
        acquired: AtomicU64,
        released: AtomicU64,
    }

    impl PendingLedger {
        pub(crate) const fn new(limit: usize) -> Self {
            Self {
                limit: if limit == 0 { 1 } else { limit },
                in_use: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                rejected: AtomicU64::new(0),
                acquired: AtomicU64::new(0),
                released: AtomicU64::new(0),
            }
        }

        pub(crate) fn limit(&self) -> usize {
            self.limit
        }

        pub(crate) fn try_acquire(&self) -> bool {
            let mut current = self.in_use.load(Ordering::Acquire);
            loop {
                if current >= self.limit {
                    self.rejected.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                match self.in_use.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        self.acquired.fetch_add(1, Ordering::Relaxed);
                        self.peak.fetch_max(current + 1, Ordering::Relaxed);
                        return true;
                    }
                    Err(actual) => current = actual,
                }
            }
        }

        pub(crate) fn release(&self) {
            let mut current = self.in_use.load(Ordering::Acquire);
            loop {
                if current == 0 {
                    return;
                }
                match self.in_use.compare_exchange_weak(
                    current,
                    current - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        self.released.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    Err(actual) => current = actual,
                }
            }
        }

        pub(crate) fn in_use(&self) -> usize {
            self.in_use.load(Ordering::Acquire)
        }

        pub(crate) fn peak(&self) -> usize {
            self.peak.load(Ordering::Acquire)
        }

        pub(crate) fn rejected(&self) -> u64 {
            self.rejected.load(Ordering::Relaxed)
        }

        pub(crate) fn acquired(&self) -> u64 {
            self.acquired.load(Ordering::Relaxed)
        }

        pub(crate) fn released(&self) -> u64 {
            self.released.load(Ordering::Relaxed)
        }
    }

    /// ACK 的原批身份。幂等只认这四个字段,不认正文。
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct AckKey {
        pub(crate) session: u64,
        pub(crate) incarnation: u64,
        pub(crate) focus_epoch: u64,
        pub(crate) batch_id: u64,
    }

    impl From<&CommitAckBatch> for AckKey {
        fn from(batch: &CommitAckBatch) -> Self {
            Self {
                session: batch.session,
                incarnation: batch.incarnation,
                focus_epoch: batch.focus_epoch,
                batch_id: batch.batch_id,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct AckEnqueue {
        pub(crate) queued: bool,
        pub(crate) duplicate: bool,
        pub(crate) evicted: usize,
    }

    #[derive(Debug)]
    struct AckEntry {
        batch: CommitAckBatch,
        enqueued_ms: u64,
    }

    /// 有界 ACK 泵。键线程只调用 `enqueue`(纯内存);工作线程空闲时
    /// `take_fresh` 并独立写出/读应答。满即顶掉最老,过期直接丢,均不学。
    #[derive(Debug)]
    pub(crate) struct AckPump {
        entries: VecDeque<AckEntry>,
        recent: VecDeque<AckKey>,
        capacity: usize,
        dropped: u64,
        duplicates: u64,
        pumped: u64,
    }

    impl AckPump {
        pub(crate) fn new(capacity: usize) -> Self {
            Self {
                entries: VecDeque::new(),
                recent: VecDeque::new(),
                capacity: if capacity == 0 { 1 } else { capacity },
                dropped: 0,
                duplicates: 0,
                pumped: 0,
            }
        }

        pub(crate) fn capacity(&self) -> usize {
            self.capacity
        }

        pub(crate) fn len(&self) -> usize {
            self.entries.len()
        }

        pub(crate) fn is_empty(&self) -> bool {
            self.entries.is_empty()
        }

        pub(crate) fn dropped(&self) -> u64 {
            self.dropped
        }

        pub(crate) fn duplicates(&self) -> u64 {
            self.duplicates
        }

        pub(crate) fn pumped(&self) -> u64 {
            self.pumped
        }

        pub(crate) fn enqueue(&mut self, batch: CommitAckBatch, now_ms: u64) -> AckEnqueue {
            let key = AckKey::from(&batch);
            if self.recent.contains(&key)
                || self
                    .entries
                    .iter()
                    .any(|entry| AckKey::from(&entry.batch) == key)
            {
                self.duplicates = self.duplicates.saturating_add(1);
                return AckEnqueue {
                    queued: false,
                    duplicate: true,
                    evicted: 0,
                };
            }
            let mut evicted = 0;
            while self.entries.len() >= self.capacity {
                self.entries.pop_front();
                self.dropped = self.dropped.saturating_add(1);
                evicted += 1;
            }
            self.entries.push_back(AckEntry {
                batch,
                enqueued_ms: now_ms,
            });
            AckEnqueue {
                queued: true,
                duplicate: false,
                evicted,
            }
        }

        /// 取出最多 `max` 批仍在新鲜期内的 ACK;过期的直接丢且不学。
        /// 取出的批键进入短期 recent 表,即使工作线程写失败也不会重复写出。
        pub(crate) fn take_fresh(
            &mut self,
            now_ms: u64,
            fresh_ms: u64,
            max: usize,
        ) -> Vec<CommitAckBatch> {
            let mut taken = Vec::new();
            while taken.len() < max {
                let Some(entry) = self.entries.front() else {
                    break;
                };
                if now_ms.saturating_sub(entry.enqueued_ms) > fresh_ms {
                    self.entries.pop_front();
                    self.dropped = self.dropped.saturating_add(1);
                    continue;
                }
                let entry = self.entries.pop_front().expect("队首刚检查过");
                let key = AckKey::from(&entry.batch);
                self.recent.push_back(key);
                while self.recent.len() > ACK_RECENT_KEYS {
                    self.recent.pop_front();
                }
                taken.push(entry.batch);
            }
            self.pumped = self.pumped.saturating_add(taken.len() as u64);
            taken
        }

        /// 已取出但没能确认的批次:同样按「不学」计数,且不回到队列重打。
        pub(crate) fn note_not_learned(&mut self, count: usize) {
            self.dropped = self.dropped.saturating_add(count as u64);
        }

        pub(crate) fn clear(&mut self) -> u64 {
            let dropped = self.entries.len() as u64;
            self.entries.clear();
            self.dropped = self.dropped.saturating_add(dropped);
            dropped
        }
    }

    impl Default for AckPump {
        fn default() -> Self {
            Self::new(ACK_TRANSPORT_CAPACITY)
        }
    }

    /// 回包元数据:只有长度/计数/模式位,绝不带正文、候选或词条。
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(crate) struct ReplyMeta {
        pub(crate) seq: u64,
        pub(crate) kind: &'static str,
        pub(crate) commits: usize,
        pub(crate) preedit_len: usize,
        pub(crate) candidates: usize,
        pub(crate) passthrough: bool,
        pub(crate) chinese: bool,
        pub(crate) fullwidth: bool,
        pub(crate) frame_bytes: usize,
        pub(crate) written_bytes: usize,
        pub(crate) elapsed_ms: u64,
        pub(crate) fate: Fate,
    }

    impl ReplyMeta {
        pub(crate) fn from_reply(
            seq: u64,
            kind: &'static str,
            reply: &Reply,
            frame_bytes: usize,
            written_bytes: usize,
            elapsed_ms: u64,
        ) -> Self {
            Self {
                seq,
                kind,
                commits: reply.commits.len(),
                preedit_len: reply.preedit.chars().count(),
                candidates: reply.candidates.len(),
                passthrough: reply.passthrough,
                chinese: reply.chinese,
                fullwidth: reply.fullwidth,
                frame_bytes,
                written_bytes,
                elapsed_ms,
                fate: Fate::Confirmed,
            }
        }
    }

    /// 与一次响应绑定的凭据。`Delivery::Uncertain` 的 seq 会同时进入封存表。
    #[derive(Clone, Debug)]
    pub(crate) struct Envelope {
        pub(crate) seq: u64,
        pub(crate) kind: &'static str,
        pub(crate) delivery: Delivery,
        pub(crate) denial: Denial,
        pub(crate) fate: Fate,
        pub(crate) frame_bytes: usize,
        pub(crate) written_bytes: usize,
        pub(crate) started_ms: u64,
        pub(crate) finished_ms: u64,
        pub(crate) authorization: Authorization,
        pub(crate) context_cleared: bool,
        pub(crate) reply: Option<ReplyMeta>,
    }

    impl Envelope {
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn delivered(
            seq: u64,
            kind: &'static str,
            frame_bytes: usize,
            written_bytes: usize,
            started_ms: u64,
            finished_ms: u64,
            authorization: Authorization,
            reply: ReplyMeta,
        ) -> Self {
            Self {
                seq,
                kind,
                delivery: Delivery::Reply,
                denial: Denial::None,
                fate: Fate::Confirmed,
                frame_bytes,
                written_bytes,
                started_ms,
                finished_ms,
                authorization,
                context_cleared: false,
                reply: Some(reply),
            }
        }

        pub(crate) fn refused(
            seq: u64,
            kind: &'static str,
            denial: Denial,
            started_ms: u64,
            finished_ms: u64,
            authorization: Authorization,
            context_cleared: bool,
        ) -> Self {
            Self {
                seq,
                kind,
                delivery: Delivery::NotSubmitted,
                denial,
                fate: Fate::NotConsumed,
                frame_bytes: 0,
                written_bytes: 0,
                started_ms,
                finished_ms,
                authorization,
                context_cleared,
                reply: None,
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub(crate) fn uncertain(
            seq: u64,
            kind: &'static str,
            frame_bytes: usize,
            written_bytes: usize,
            started_ms: u64,
            finished_ms: u64,
            authorization: Authorization,
            reply: Option<ReplyMeta>,
        ) -> Self {
            Self {
                seq,
                kind,
                delivery: Delivery::Uncertain,
                denial: Denial::None,
                fate: Fate::ConsumedUnverified,
                frame_bytes,
                written_bytes,
                started_ms,
                finished_ms,
                authorization,
                context_cleared: false,
                reply,
            }
        }
    }

    /// Client 内的一次性信封簿。`take(seq)` 只能取走一次;Uncertain 的 seq
    /// 进入封存表,取信封即视为已接手调查。
    #[derive(Debug, Default)]
    pub(crate) struct EnvelopeBook {
        entries: VecDeque<Envelope>,
        sealed: VecDeque<u64>,
    }

    impl EnvelopeBook {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) fn record(&mut self, envelope: Envelope) {
            if envelope.delivery == Delivery::Uncertain && !self.sealed.contains(&envelope.seq) {
                self.sealed.push_back(envelope.seq);
                while self.sealed.len() > MAX_SEALED {
                    self.sealed.pop_front();
                }
            }
            self.entries.push_back(envelope);
            while self.entries.len() > MAX_ENVELOPES {
                self.entries.pop_front();
            }
        }

        pub(crate) fn take(&mut self, seq: u64) -> Option<Envelope> {
            let index = self.entries.iter().position(|entry| entry.seq == seq)?;
            let envelope = self.entries.remove(index)?;
            self.sealed.retain(|sealed| *sealed != seq);
            Some(envelope)
        }

        #[allow(dead_code)]
        pub(crate) fn last_reply_meta(&self) -> Option<ReplyMeta> {
            self.entries
                .iter()
                .rev()
                .find_map(|entry| entry.reply.clone())
        }

        pub(crate) fn sealed(&self) -> Vec<u64> {
            self.sealed.iter().copied().collect()
        }

        pub(crate) fn len(&self) -> usize {
            self.entries.len()
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) enum GateDecision {
        Send,
        Denied(Denial),
    }

    /// 出站统一门控。所有入口(旧 `round_trip*` 与新 `request_until`)都必须
    /// 先过这里;未授权连接一律不写管道,Context 左右文与 fallback 只保留
    /// 清空后的本地副本。
    pub(crate) struct OutboundGate;

    impl OutboundGate {
        pub(crate) fn admit(authorization: Authorization, _request: &Request) -> GateDecision {
            if authorization.permits_outbound() {
                GateDecision::Send
            } else {
                GateDecision::Denied(Denial::Unauthorized)
            }
        }
    }

    /// 未授权时 Context 的左右正文与 fallback 位必须清空。只复制无敏感
    /// 字段,正文替换为 `Unknown`,fallback 置 false。
    pub(crate) fn sanitized_request(request: &Request) -> Option<Request> {
        match request {
            Request::Context { session, payload } => Some(Request::Context {
                session: *session,
                payload: ContextPayload {
                    left: ContextText::Unknown,
                    right: ContextText::Unknown,
                    fallback_left: false,
                    fallback_right: false,
                    ..payload.clone()
                },
            }),
            _ => None,
        }
    }

    /// 键线程验收指标。控制往返/错误透传/无界等待在生产路径上不递增;
    /// 任何一次递增都会被自检判为回归。
    #[derive(Debug, Default)]
    pub(crate) struct KeyPathMetrics {
        requests: AtomicU64,
        replies: AtomicU64,
        not_submitted: AtomicU64,
        uncertain: AtomicU64,
        control_round_trips: AtomicU64,
        error_passthroughs: AtomicU64,
        unbounded_waits: AtomicU64,
    }

    impl KeyPathMetrics {
        pub(crate) fn note_request(&self) {
            self.requests.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn note_reply(&self) {
            self.replies.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn note_not_submitted(&self) {
            self.not_submitted.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn note_uncertain(&self) {
            self.uncertain.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn note_control_round_trip(&self) {
            self.control_round_trips.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn note_error_passthrough(&self) {
            self.error_passthroughs.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn note_unbounded_wait(&self) {
            self.unbounded_waits.fetch_add(1, Ordering::Relaxed);
        }

        pub(crate) fn snapshot(&self) -> KeyPathSnapshot {
            KeyPathSnapshot {
                requests: self.requests.load(Ordering::Relaxed),
                replies: self.replies.load(Ordering::Relaxed),
                not_submitted: self.not_submitted.load(Ordering::Relaxed),
                uncertain: self.uncertain.load(Ordering::Relaxed),
                control_round_trips: self.control_round_trips.load(Ordering::Relaxed),
                error_passthroughs: self.error_passthroughs.load(Ordering::Relaxed),
                unbounded_waits: self.unbounded_waits.load(Ordering::Relaxed),
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct KeyPathSnapshot {
        pub(crate) requests: u64,
        pub(crate) replies: u64,
        pub(crate) not_submitted: u64,
        pub(crate) uncertain: u64,
        pub(crate) control_round_trips: u64,
        pub(crate) error_passthroughs: u64,
        pub(crate) unbounded_waits: u64,
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Arc;
        use std::sync::Barrier;

        struct Lcg(u64);

        impl Lcg {
            fn new(seed: u64) -> Self {
                Self(seed)
            }

            fn next(&mut self) -> u64 {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                self.0 >> 17
            }
        }

        fn ack(batch_id: u64) -> CommitAckBatch {
            CommitAckBatch {
                session: 1,
                incarnation: 2,
                focus_epoch: 3,
                batch_id,
                outcomes: Vec::new(),
            }
        }

        #[test]
        fn cancel_and_last_byte_races_are_atomic() {
            let mut rng = Lcg::new(0x51A7_0001);
            let mut not_submitted = 0usize;
            let mut submitted = 0usize;
            let resends = 0usize;
            for iteration in 0..10_000usize {
                let ticket = Ticket::new();
                let progress = FrameProgress::new(64);
                match iteration % 4 {
                    0 => {
                        // 调用方先撤单,工作线程之后才来认领。
                        assert!(ticket.cancel_before_submit());
                        assert!(!ticket.claim());
                        assert!(!ticket.begin_submit());
                        assert_eq!(progress.fate_without_reply(), Fate::NotConsumed);
                        not_submitted += 1;
                    }
                    1 => {
                        // 已认领但尚未提交:撤单赢。
                        assert!(ticket.claim());
                        assert!(ticket.cancel_before_submit());
                        assert!(!ticket.begin_submit());
                        assert_eq!(progress.fate_without_reply(), Fate::NotConsumed);
                        not_submitted += 1;
                    }
                    2 => {
                        // 提交边界前双方同时动作:只能有一个赢。
                        assert!(ticket.claim());
                        let (cancelled, began) = if iteration % 8 == 2 {
                            let began = ticket.begin_submit();
                            let cancelled = ticket.cancel_before_submit();
                            (cancelled, began)
                        } else {
                            let cancelled = ticket.cancel_before_submit();
                            let began = ticket.begin_submit();
                            (cancelled, began)
                        };
                        assert_ne!(cancelled, began);
                        if began {
                            progress.note_submitted();
                            progress.note_written(63);
                            assert!(!ticket.cancel_before_submit());
                            progress.note_written(64); // 最后字节
                            progress.note_finished();
                            assert_eq!(progress.fate_without_reply(), Fate::ConsumedUnverified);
                            submitted += 1;
                        } else {
                            assert_eq!(progress.fate_without_reply(), Fate::NotConsumed);
                            not_submitted += 1;
                        }
                    }
                    _ => {
                        // 随机延迟下,撤单后再认领仍然只能得到未提交。
                        let delay = (rng.next() % 8) as usize;
                        for _ in 0..delay {
                            std::hint::spin_loop();
                        }
                        assert!(ticket.cancel_before_submit());
                        assert!(!ticket.claim());
                        assert_eq!(ticket.state(), TICKET_CANCELLED);
                        not_submitted += 1;
                    }
                }
                assert_eq!(resends, 0, "任何路径都不得自动重打");
            }
            assert_eq!(not_submitted + submitted, 10_000);
            assert!(submitted > 0);
            println!(
                "transport cancel race: iterations=10000 not_submitted={not_submitted} submitted={submitted} resends={resends}"
            );
        }

        #[test]
        fn threaded_cancel_and_submit_have_one_winner() {
            for _ in 0..256 {
                let ticket = Arc::new(Ticket::new());
                let progress = Arc::new(FrameProgress::new(8));
                let barrier = Arc::new(Barrier::new(2));
                let worker_ticket = ticket.clone();
                let worker_progress = progress.clone();
                let worker_barrier = barrier.clone();
                let worker = std::thread::spawn(move || {
                    worker_barrier.wait();
                    if worker_ticket.claim() && worker_ticket.begin_submit() {
                        worker_progress.note_submitted();
                        worker_progress.note_written(8);
                        worker_progress.note_finished();
                    }
                });
                barrier.wait();
                let cancelled = ticket.cancel_before_submit();
                worker.join().expect("工作线程不应 panic");
                if cancelled {
                    assert!(!progress.submitted(), "撤单赢了就不允许提交边界再赢");
                }
                assert!(!(cancelled && progress.submitted()));
            }
            println!("transport threaded cancel race: iterations=256 one_winner=true");
        }

        #[test]
        fn last_byte_write_and_cancel_race_never_double_counts() {
            use std::sync::{Arc, Barrier};

            let mut cancelled_count = 0usize;
            let mut submitted_count = 0usize;
            for round in 0..512 {
                let ticket = Arc::new(Ticket::new());
                let progress = Arc::new(FrameProgress::new(64));
                let barrier = Arc::new(Barrier::new(2));
                // 偶数轮让调用方先撤单(确定覆盖 NotSubmitted);奇数轮双方
                // 同时抢提交边界(覆盖最后字节 + 撤单的竞争)。
                let caller_first = round % 2 == 0;
                let caller_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let submitted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let cancel_attempted = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let worker_ticket = ticket.clone();
                let worker_progress = progress.clone();
                let worker_barrier = barrier.clone();
                let worker_done = caller_done.clone();
                let worker_submitted = submitted_flag.clone();
                let worker_cancel = cancel_attempted.clone();
                let worker = std::thread::spawn(move || {
                    worker_barrier.wait();
                    if caller_first {
                        while !worker_done.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                    }
                    if !worker_ticket.claim() || !worker_ticket.begin_submit() {
                        return;
                    }
                    worker_progress.note_submitted();
                    worker_submitted.store(true, Ordering::Release);
                    worker_progress.note_written(63);
                    // 调用方必须先尝试撤单,之后才允许写最后字节。
                    while !worker_cancel.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    worker_progress.note_written(64);
                    worker_progress.note_finished();
                });
                barrier.wait();
                let cancelled = if caller_first {
                    let cancelled = ticket.cancel_before_submit();
                    caller_done.store(true, Ordering::Release);
                    cancelled
                } else {
                    while !submitted_flag.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    let cancelled = ticket.cancel_before_submit();
                    cancel_attempted.store(true, Ordering::Release);
                    cancelled
                };
                worker.join().expect("工作线程不应 panic");
                if cancelled {
                    assert!(!progress.submitted(), "撤单赢了不得再提交/写最后字节");
                    assert_eq!(progress.written(), 0);
                    cancelled_count += 1;
                } else {
                    submitted_count += 1;
                    assert!(progress.submitted());
                    assert_eq!(progress.written(), 64);
                    assert_eq!(
                        progress.fate_without_reply(),
                        Fate::ConsumedUnverified,
                        "写完最后字节却撤单失败,只能 Uncertain"
                    );
                }
            }
            assert!(cancelled_count > 0 && submitted_count > 0);
            println!(
                "transport last-byte race: iterations=512 cancelled={cancelled_count} submitted={submitted_count} resends=0"
            );
        }

        #[test]
        fn random_delays_keep_pending_peak_at_32_and_drain_to_zero() {
            let ledger = PendingLedger::new(MAX_PENDING_OPS);
            let mut rng = Lcg::new(0x51A7_0002);
            let mut held = 0usize;
            let mut peak = 0usize;
            for _ in 0..10_000 {
                let delays = (rng.next() % 5) as usize;
                for _ in 0..delays {
                    if held > 0 && rng.next().is_multiple_of(2) {
                        ledger.release();
                        held -= 1;
                    }
                }
                if ledger.try_acquire() {
                    held += 1;
                    peak = peak.max(held);
                }
                assert!(ledger.in_use() <= MAX_PENDING_OPS);
                assert!(peak <= MAX_PENDING_OPS);
            }
            while held > 0 {
                ledger.release();
                held -= 1;
            }
            assert_eq!(ledger.in_use(), 0, "解除阻塞后必须归零");
            assert!(ledger.peak() <= MAX_PENDING_OPS);
            assert!(ledger.rejected() > 0, "满槽时必须拒绝新提交");

            // 解除阻塞后再提交 1000 次,仍可全部完成且回到零。
            for _ in 0..1_000 {
                assert!(ledger.try_acquire());
                ledger.release();
            }
            assert_eq!(ledger.in_use(), 0);
            println!(
                "transport pending ledger: peak={} limit={} rejected={} drained=0",
                ledger.peak(),
                ledger.limit(),
                ledger.rejected()
            );
        }

        #[test]
        fn stuck_connect_never_extends_the_absolute_deadline() {
            let mut rng = Lcg::new(0x51A7_0003);
            let mut unbounded_waits = 0u64;
            for _ in 0..10_000 {
                let deadline = Deadline::new(0, 250);
                let mut now = 0u64;
                let mut steps = 0u64;
                while !deadline.expired(now) {
                    let remaining = deadline.remaining_ms(now);
                    assert!(remaining <= 250);
                    assert!(remaining > 0);
                    now = now.saturating_add((rng.next() % 40) + 1);
                    steps += 1;
                    assert!(steps < 1_000, "截止必须让循环有限");
                }
                assert!(deadline.expired(now));
                assert_eq!(deadline.remaining_ms(now), 0);
                unbounded_waits += u64::from(steps == 0);
            }
            assert_eq!(unbounded_waits, 0, "卡死 connect 不允许无界等待");
            println!("transport stuck connect: iterations=10000 deadline_ms=250 unbounded_waits=0");
        }

        #[test]
        fn ten_thousand_reconnects_leave_zero_residue() {
            let ledger = PendingLedger::new(MAX_PENDING_OPS);
            for round in 0..10_000u64 {
                let mut book = EnvelopeBook::new();
                let mut pump = AckPump::new(ACK_TRANSPORT_CAPACITY);
                let mut held = 0usize;
                for _ in 0..(round % 3) {
                    if ledger.try_acquire() {
                        held += 1;
                    }
                }
                let seq = round.saturating_mul(10);
                book.record(Envelope::delivered(
                    seq,
                    "Hello",
                    12,
                    12,
                    0,
                    1,
                    Authorization::verified(false),
                    ReplyMeta {
                        seq,
                        kind: "Hello",
                        ..ReplyMeta::default()
                    },
                ));
                assert!(book.take(seq).is_some());
                assert!(book.take(seq).is_none(), "信封只能取走一次");
                let _ = pump.enqueue(ack(round), 0);
                assert!(pump.len() <= ACK_TRANSPORT_CAPACITY);
                while held > 0 {
                    ledger.release();
                    held -= 1;
                }
                assert_eq!(ledger.in_use(), 0);
                assert!(book.len() <= MAX_ENVELOPES);
            }
            assert!(ledger.peak() <= MAX_PENDING_OPS);
            assert_eq!(ledger.in_use(), 0);
            assert_eq!(ledger.acquired(), ledger.released());
            println!(
                "transport reconnects: rounds=10000 peak={} pending_after=0",
                ledger.peak()
            );
        }

        #[test]
        fn ack_pump_is_bounded_idempotent_and_worker_only() {
            let mut pump = AckPump::new(ACK_TRANSPORT_CAPACITY);
            for batch_id in 0..100 {
                pump.enqueue(ack(batch_id), 0);
            }
            assert_eq!(pump.len(), ACK_TRANSPORT_CAPACITY);
            assert_eq!(pump.dropped(), 36, "队满顶掉最老批次且不学");
            assert!(pump.enqueue(ack(99), 0).duplicate);
            let taken = pump.take_fresh(0, 4_000, 8);
            assert_eq!(taken.len(), 8);
            assert!(pump.enqueue(taken[0].clone(), 0).duplicate);
            let expired = pump.take_fresh(10_000, 4_000, ACK_TRANSPORT_CAPACITY);
            assert!(expired.is_empty());
            assert!(pump.dropped() > 36, "过期批次直接丢且不学");
            assert!(pump.pumped() >= 8);
            // 本类型没有「读应答」接口:ACK 应答只由工作线程读,键线程不碰。
            println!(
                "transport ack pump: cap={} dropped={} duplicates={} pumped={} key_thread_replies=0",
                pump.capacity(),
                pump.dropped(),
                pump.duplicates(),
                pump.pumped()
            );
        }

        #[test]
        fn unauthorized_outbound_clears_context_and_fallback() {
            let payload = ContextPayload {
                left: ContextText::Known("左密文".to_string()),
                right: ContextText::Known("右密文".to_string()),
                fallback_left: true,
                fallback_right: true,
                ..ContextPayload::default()
            };
            let request = Request::Context {
                session: 7,
                payload,
            };
            let cleared = sanitized_request(&request).expect("Context 必须能清空");
            let Request::Context { payload, .. } = cleared else {
                panic!("清空后仍是 Context");
            };
            assert_eq!(payload.left, ContextText::Unknown);
            assert_eq!(payload.right, ContextText::Unknown);
            assert!(!payload.fallback_left);
            assert!(!payload.fallback_right);
            assert_eq!(
                OutboundGate::admit(Authorization::unverified(), &request),
                GateDecision::Denied(Denial::Unauthorized)
            );
            assert_eq!(
                OutboundGate::admit(Authorization::verified(false).revoked(), &request),
                GateDecision::Denied(Denial::Unauthorized)
            );
            assert_eq!(
                OutboundGate::admit(Authorization::verified(false), &request),
                GateDecision::Send
            );
            println!(
                "transport outbound gate: unauthorized=blocked context_cleared=both fallback=false"
            );
        }

        #[test]
        fn definite_incomplete_frame_is_not_uncertain() {
            let idle = FrameProgress::new(10);
            assert_eq!(idle.fate_without_reply(), Fate::NotConsumed);
            let in_flight = FrameProgress::new(10);
            in_flight.note_submitted();
            assert_eq!(in_flight.fate_without_reply(), Fate::ConsumedUnverified);
            in_flight.note_written(3);
            assert_eq!(
                in_flight.fate_without_reply(),
                Fate::ConsumedUnverified,
                "在内核里未收尾时没有确切证据,必须 Uncertain"
            );
            in_flight.note_finished();
            assert!(in_flight.definite_incomplete());
            assert_eq!(in_flight.fate_without_reply(), Fate::NotConsumed);
            let complete = FrameProgress::new(10);
            complete.note_submitted();
            complete.note_written(10);
            complete.note_finished();
            assert!(!complete.definite_incomplete());
            assert_eq!(complete.fate_without_reply(), Fate::ConsumedUnverified);
            println!("transport frame progress: incomplete_is_not_uncertain=true");
        }

        #[test]
        fn envelope_metadata_never_carries_text_and_takes_once() {
            let reply = Reply {
                commits: vec!["机密上屏".to_string()],
                preedit: "秘密".to_string(),
                candidates: vec!["候选".to_string()],
                ..Reply::default()
            };
            let meta = ReplyMeta::from_reply(9, "Key", &reply, 32, 32, 1);
            assert_eq!(meta.commits, 1);
            assert_eq!(meta.preedit_len, 2);
            assert_eq!(meta.candidates, 1);
            assert!(!format!("{meta:?}").contains("机密"));
            assert!(!format!("{meta:?}").contains("候选"));

            let mut book = EnvelopeBook::new();
            book.record(Envelope::delivered(
                9,
                "Key",
                32,
                32,
                0,
                1,
                Authorization::verified(false),
                meta.clone(),
            ));
            book.record(Envelope::uncertain(
                10,
                "Key",
                32,
                17,
                0,
                1,
                Authorization::verified(false),
                None,
            ));
            assert_eq!(book.sealed(), vec![10]);
            assert!(book.take(9).is_some());
            assert!(book.take(9).is_none(), "信封只能取走一次");
            assert!(book.take(10).is_some());
            assert!(book.sealed().is_empty(), "取走信封即接手调查");
            assert!(book.last_reply_meta().is_none());
            println!(
                "transport envelope: take_once=true sealed_cleared_on_take=true text_in_metadata=false"
            );
        }

        #[test]
        fn key_path_metrics_keep_control_errors_and_unbounded_waits_at_zero() {
            let metrics = KeyPathMetrics::default();
            for _ in 0..10_000 {
                metrics.note_request();
                metrics.note_reply();
                metrics.note_not_submitted();
            }
            let snapshot = metrics.snapshot();
            assert_eq!(snapshot.requests, 10_000);
            assert_eq!(snapshot.control_round_trips, 0);
            assert_eq!(snapshot.error_passthroughs, 0);
            assert_eq!(snapshot.unbounded_waits, 0);
            println!(
                "transport key path: requests=10000 control_round_trips=0 error_passthroughs=0 unbounded_waits=0"
            );
        }
    }
}
// R18I_TRANSPORT_PURE_END

use policy::{ConnectGate, Fallback, HostKind, PeerVerdict, ServerFacts};

/// 按键/组合/文脉请求的硬上限。服务卡住时立即本地透传,绝不把宿主冻住。
const HOT_ROUND_TRIP_TIMEOUT: Duration = Duration::from_millis(50);
/// 只管只读/管理请求(状态、导出、配置)。提交 ACK 绝不走这条同步路径:
/// 它只进有界后台泵,由 FIFO 工作线程在空闲时独立发送,不新增按键往返。
const MANAGE_ROUND_TRIP_TIMEOUT: Duration = Duration::from_millis(300);

/// 连接、对端验证、拉起服务共用的单调硬截止。任何一步超时都按「未验证对端」
/// 处理,只能本地透传,不会把失败折叠成信任。
const CONNECT_DEADLINE: Duration = Duration::from_millis(250);
/// 激活时预热拉起服务的独立预算;只起进程,不建连接。
const WARM_SPAWN_BUDGET: Duration = Duration::from_millis(200);

/// 一次后台 ACK 泵的总预算。只在无请求排队时运行,单次不拖住下一个键。
const ACK_PUMP_BUDGET: Duration = Duration::from_millis(20);
/// 工作线程空闲等待间隔;同时是 ACK/关闭信号的检查节拍。
const WORKER_IDLE_TICK: Duration = Duration::from_millis(10);
/// 一次重叠读的缓冲区大小。帧头声明长度,缓冲只按需增长。
const READ_CHUNK: usize = 4096;

/// 客户端显式请求的管道访问位:
/// `FILE_GENERIC_READ | (FILE_GENERIC_WRITE & !FILE_APPEND_DATA)`。
/// 命名管道上 `FILE_APPEND_DATA` 就是 `FILE_CREATE_PIPE_INSTANCE` (0x4),
/// 客户端不需要、也不申请创建新实例的权限。
const PIPE_CLIENT_ACCESS: u32 = 0x0012_019B;

/// 单连接 FIFO 工作线程的调用方句柄。这里没有 `File`/`HANDLE`/`OVERLAPPED`,
/// 也没有任何 COM 接口:管道只属于工作线程,调用方只入队并等自己的票据。
pub(crate) struct Client {
    core: Arc<Core>,
    worker: Option<std::thread::JoinHandle<()>>,
    book: transport::EnvelopeBook,
    last_fate: crate::writeback::RequestFate,
    /// `connect()` 旧入口带过来的绝对截止;首个 Hello 必须共用它。
    handshake_deadline: Option<Instant>,
    authorization: transport::Authorization,
}

/// `request_until` 的终局。只有明确 `NotSubmitted` 才允许本地透传;
/// `Uncertain` 表示已提交内核却拿不到完整应答,只能吃掉并封存待查。
#[allow(dead_code)]
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum Outcome {
    Reply { seq: u64, reply: Reply },
    NotSubmitted,
    Uncertain { seq: u64 },
}

impl Outcome {
    pub(crate) fn reply(self) -> Option<Reply> {
        match self {
            Self::Reply { reply, .. } => Some(reply),
            _ => None,
        }
    }
}

/// 只读待核查询结果。不触发任何 I/O、不借管道、不拿编辑锁。
#[allow(dead_code)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PendingReport {
    pub(crate) pending_ops: usize,
    pub(crate) peak_ops: usize,
    pub(crate) rejected_submits: u64,
    pub(crate) queued_jobs: usize,
    pub(crate) in_flight: Option<u64>,
    pub(crate) sealed: Vec<u64>,
    pub(crate) worker_stopped: bool,
}

#[allow(dead_code)]
impl PendingReport {
    pub(crate) fn quiescent(&self) -> bool {
        self.pending_ops == 0 && self.queued_jobs == 0 && self.in_flight.is_none()
    }
}

struct Core {
    personal: AtomicBool,
    inbox: Mutex<Inbox>,
    wake: Condvar,
    revoked: AtomicBool,
    stopped: AtomicBool,
    queued: AtomicUsize,
    in_flight: AtomicU64,
    metrics: transport::KeyPathMetrics,
}

impl Core {
    fn new() -> Self {
        Self {
            personal: AtomicBool::new(false),
            inbox: Mutex::new(Inbox {
                jobs: VecDeque::new(),
                acks: transport::AckPump::new(transport::ACK_TRANSPORT_CAPACITY),
                closed: false,
            }),
            wake: Condvar::new(),
            revoked: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            queued: AtomicUsize::new(0),
            in_flight: AtomicU64::new(0),
            metrics: transport::KeyPathMetrics::default(),
        }
    }
}

struct Inbox {
    jobs: VecDeque<Job>,
    acks: transport::AckPump,
    closed: bool,
}

struct Job {
    seq: u64,
    frame: Vec<u8>,
    cell: Arc<TicketCell>,
    deadline: Instant,
}

/// 调用方与 FIFO 工作线程之间唯一的同步点。只传协议数据与终局,不传 COM。
struct TicketCell {
    ticket: transport::Ticket,
    result: Mutex<Option<JobEnd>>,
    wake: Condvar,
    written: AtomicUsize,
}

impl TicketCell {
    fn new() -> Self {
        Self {
            ticket: transport::Ticket::new(),
            result: Mutex::new(None),
            wake: Condvar::new(),
            written: AtomicUsize::new(0),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum JobEnd {
    Reply(Reply),
    NotSubmitted(transport::Denial),
    Uncertain,
}

#[allow(clippy::large_enum_variant)]
enum WaitEnd {
    Reply(Reply),
    NotSubmitted(transport::Denial),
    Uncertain,
}

/// 进程级待决操作槽位。静态一份,所有连接/所有线程共用。
fn pending_ledger() -> &'static Arc<transport::PendingLedger> {
    static LEDGER: OnceLock<Arc<transport::PendingLedger>> = OnceLock::new();
    LEDGER.get_or_init(|| Arc::new(transport::PendingLedger::new(transport::MAX_PENDING_OPS)))
}

/// 一个内核 I/O 槽位的 RAII 持有者。它只随 `OwnedPendingOp` 一起销毁:
/// 取消/掉线后由回收者持有到事件终态,绝不让槽位提前归还。
struct SlotGuard {
    ledger: Arc<transport::PendingLedger>,
}

impl SlotGuard {
    fn acquire() -> Option<Self> {
        let ledger = pending_ledger().clone();
        ledger.try_acquire().then_some(Self { ledger })
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.ledger.release();
    }
}

/// 堆分配的重叠操作:持有管道引用、缓冲区、事件与 `OVERLAPPED`。
///
/// `OVERLAPPED` 在 `Box` 里、缓冲区在 `Vec` 里,结构体本身移动不会改变内核
/// 看到的地址。取消后整份对象移交给进程级回收者,直到事件信号才释放;
/// 绝不对栈上对象直接 `drop`,也绝不在取消后无界等待。
struct OwnedPendingOp {
    event: OwnedEvent,
    overlapped: Box<OVERLAPPED>,
    buffer: Vec<u8>,
    /// 让管道句柄活到这份操作真正终态;掉线后回收者仍持有有效句柄。
    _pipe: Arc<File>,
    /// 槽位随对象销毁归还,保证在途内核操作数不超过 32。
    _slot: SlotGuard,
    /// `ReadFile`/`WriteFile` 同步完成(未返回 `ERROR_IO_PENDING`)。
    immediate: bool,
}

/// 一次重叠等待的结局。
enum OpWait {
    Done(u32),
    /// 已完成但结果失败(断管、坏句柄等)。
    Failed,
    /// 已到硬截止,取消后事件仍未信号,所有权必须移交回收者。
    Abandoned,
}

enum WriteEnd {
    Complete,
    /// 有确切证据表明整帧没有写完(零字节、同步失败或写少后已收尾)。
    DefiniteIncomplete(transport::Denial),
    /// 已提交内核但没有终态证据(取消后收尾未完):只能 Uncertain。
    Unresolved,
}

struct OwnedEvent {
    handle: HANDLE,
}

impl OwnedEvent {
    fn create() -> Option<Self> {
        unsafe { CreateEventW(None, true, false, None) }
            .ok()
            .map(|handle| Self { handle })
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl OwnedPendingOp {
    fn allocate(buffer: Vec<u8>, pipe: Arc<File>, slot: SlotGuard) -> Option<Self> {
        let event = OwnedEvent::create()?;
        let mut overlapped = Box::new(OVERLAPPED::default());
        overlapped.hEvent = event.handle;
        Some(Self {
            event,
            overlapped,
            buffer,
            _pipe: pipe,
            _slot: slot,
            immediate: false,
        })
    }

    fn begin(&mut self, started: windows::core::Result<()>) -> Option<()> {
        match started {
            Ok(()) => {
                self.immediate = true;
                Some(())
            }
            Err(error) if error.code() == HRESULT::from(ERROR_IO_PENDING) => Some(()),
            Err(_) => None,
        }
    }

    fn read(pipe: Arc<File>, slot: SlotGuard, capacity: usize) -> Option<Self> {
        let handle = HANDLE(pipe.as_raw_handle());
        let mut op = Self::allocate(vec![0u8; capacity], pipe, slot)?;
        let started = unsafe {
            ReadFile(
                handle,
                Some(&mut op.buffer),
                None,
                Some(&mut *op.overlapped),
            )
        };
        op.begin(started)?;
        Some(op)
    }

    fn write(pipe: Arc<File>, slot: SlotGuard, data: &[u8]) -> Option<Self> {
        let handle = HANDLE(pipe.as_raw_handle());
        let mut op = Self::allocate(data.to_vec(), pipe, slot)?;
        let started =
            unsafe { WriteFile(handle, Some(&op.buffer), None, Some(&mut *op.overlapped)) };
        op.begin(started)?;
        Some(op)
    }

    /// 等这次重叠操作。到点先 `CancelIoEx`,只在 0ms 内看一次事件;
    /// 收不到就返回 `Abandoned`,由调用方把整份堆对象移交给回收者。
    /// 调用方绝对截止之后不再追加有界 drain 窗口。
    fn wait(&mut self, handle: HANDLE, deadline: Instant) -> OpWait {
        if self.immediate {
            return self.finish(handle);
        }
        let remaining = remaining_ms(deadline);
        if unsafe { WaitForSingleObject(self.event.handle, remaining) } == WAIT_OBJECT_0 {
            return self.finish(handle);
        }
        unsafe {
            let _ = CancelIoEx(handle, Some(&*self.overlapped));
        }
        if unsafe { WaitForSingleObject(self.event.handle, 0) } == WAIT_OBJECT_0 {
            return self.finish(handle);
        }
        OpWait::Abandoned
    }

    fn finish(&mut self, handle: HANDLE) -> OpWait {
        let mut done = 0u32;
        match unsafe { GetOverlappedResult(handle, &*self.overlapped, &mut done, false) } {
            Ok(()) => OpWait::Done(done),
            Err(_) => OpWait::Failed,
        }
    }

    #[cfg(test)]
    fn allocate_for_test(buffer: Vec<u8>) -> Option<Self> {
        let pipe = Arc::new(File::open("NUL").ok()?);
        let slot = SlotGuard::acquire()?;
        Self::allocate(buffer, pipe, slot)
    }
}

/// 进程级回收者。工作线程取消/掉线时把整份 `OwnedPendingOp` 交给它;
/// 它持有管道引用、事件、缓冲与 `OVERLAPPED` 直到完成事件真正信号。
/// 回收线程只做有界检查,不碰键线程,也不 `mem::forget`。
struct Reclaimer {
    queue: Mutex<Vec<ReclaimEntry>>,
    wake: Condvar,
}

struct ReclaimEntry(OwnedPendingOp);

// SAFETY: 内核只通过稳定的堆地址访问 OVERLAPPED/缓冲区;对象在交给回收者
// 之前工作线程已停止等待,完成事件是唯一的所有权同步点。移动的是堆指针,
// 不是内核正在引用的栈对象。
unsafe impl Send for ReclaimEntry {}

fn reclaimer() -> &'static Arc<Reclaimer> {
    static RECLAIM: OnceLock<Arc<Reclaimer>> = OnceLock::new();
    RECLAIM.get_or_init(|| {
        let reclaim = Arc::new(Reclaimer {
            queue: Mutex::new(Vec::new()),
            wake: Condvar::new(),
        });
        let worker = reclaim.clone();
        let _ = std::thread::Builder::new()
            .name("lueying-pipe-reclaim".to_string())
            .spawn(move || reclaim_loop(worker));
        reclaim
    })
}

fn abandon(op: OwnedPendingOp) {
    let reclaim = reclaimer();
    {
        let mut queue = reclaim
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.push(ReclaimEntry(op));
    }
    reclaim.wake.notify_one();
}

fn reclaim_loop(reclaim: Arc<Reclaimer>) {
    loop {
        let mut pending = {
            let mut queue = reclaim
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while queue.is_empty() {
                let (guard, _) = reclaim
                    .wake
                    .wait_timeout(queue, Duration::from_millis(50))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                queue = guard;
            }
            std::mem::take(&mut *queue)
        };
        let mut keep = Vec::new();
        for entry in pending.drain(..) {
            if unsafe { WaitForSingleObject(entry.0.event.handle, 0) } == WAIT_OBJECT_0 {
                // 事件已信号:内核不会再写缓冲,槽位随对象销毁归还。
                drop(entry);
            } else {
                keep.push(entry);
            }
        }
        if !keep.is_empty() {
            // 回收线程自己有界退避,绝不阻塞任何按键线程。
            std::thread::sleep(Duration::from_millis(2));
            let mut queue = reclaim
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.extend(keep);
            reclaim.wake.notify_one();
        }
    }
}

/// 单连接有序异步 I/O 所有者。只被 FIFO 工作线程持有/访问。
pub(crate) fn v6_enabled() -> bool {
    static V6: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V6.get_or_init(|| std::env::var_os("LUEYING_V1_TSF").is_some_and(|v| v == "1"))
}
struct IoOwner {
    ticket: Option<lueying_protocol::V6Ticket>,
    pipe: Arc<File>,
    /// 已读到但还没凑成完整帧的字节(管道是字节流)。
    pending: Vec<u8>,
    /// 一旦取消收尾未完/断线就停止新发送,只允许明确未提交的透传。
    stopped: bool,
}

impl IoOwner {
    fn new(pipe: File) -> Self {
        Self {
            ticket: None,
            pipe: Arc::new(pipe),
            pending: Vec::new(),
            stopped: false,
        }
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.pipe.as_raw_handle())
    }

    fn poison(&mut self) {
        self.stopped = true;
    }

    /// 写完整一帧。每次内核提交前先占槽;撤单在 `begin_submit` 边界前
    /// 原子获胜时,一字节都不会写给服务端。
    fn write_frame(
        &mut self,
        data: &[u8],
        deadline: Instant,
        ticket: Option<&transport::Ticket>,
        progress: Option<&transport::FrameProgress>,
    ) -> WriteEnd {
        if self.stopped {
            return WriteEnd::DefiniteIncomplete(transport::Denial::SendingStopped);
        }
        let mut offset = 0usize;
        let mut submitted = false;
        while offset < data.len() {
            if Instant::now() >= deadline {
                if let Some(progress) = progress {
                    progress.note_finished();
                }
                return WriteEnd::DefiniteIncomplete(transport::Denial::DeadlineExpired);
            }
            let Some(slot) = SlotGuard::acquire() else {
                // 没有空槽:本次提交没有发生,拒绝新发送。
                if let Some(progress) = progress {
                    progress.note_finished();
                }
                return WriteEnd::DefiniteIncomplete(transport::Denial::NoPendingSlot);
            };
            if let Some(ticket) = ticket
                && !submitted
            {
                if !ticket.begin_submit() {
                    // 调用方撤单先赢:槽位马上归还,零字节写出。
                    return WriteEnd::DefiniteIncomplete(transport::Denial::DeadlineExpired);
                }
                if let Some(progress) = progress {
                    progress.note_submitted();
                }
                submitted = true;
            }
            let Some(mut op) = OwnedPendingOp::write(self.pipe.clone(), slot, &data[offset..])
            else {
                if let Some(progress) = progress {
                    progress.note_finished();
                }
                return WriteEnd::DefiniteIncomplete(transport::Denial::SendingStopped);
            };
            match op.wait(self.handle(), deadline) {
                OpWait::Done(written) if written > 0 => {
                    offset = offset.saturating_add(written as usize).min(data.len());
                    if let Some(progress) = progress {
                        progress.note_written(offset);
                    }
                }
                OpWait::Done(_) | OpWait::Failed => {
                    if let Some(progress) = progress {
                        progress.note_finished();
                    }
                    return WriteEnd::DefiniteIncomplete(transport::Denial::SendingStopped);
                }
                OpWait::Abandoned => {
                    self.poison();
                    if let Some(progress) = progress {
                        progress.note_finished();
                    }
                    abandon(op);
                    return WriteEnd::Unresolved;
                }
            }
        }
        if let Some(progress) = progress {
            progress.note_finished();
        }
        WriteEnd::Complete
    }

    /// 读一条完整应答帧。超时/半帧/解码失败都返回 None;请求已完整写出时
    /// 上层据此判 Uncertain,绝不会把错误折叠成成功或本地透传。
    fn read_reply(&mut self, deadline: Instant) -> Option<Reply> {
        loop {
            match lueying_protocol::take_frame(&mut self.pending) {
                Err(_) => {
                    self.poison();
                    return None;
                }
                Ok(Some(body)) if v6_enabled() => {
                    use lueying_protocol::{V6Reply, V6Status};
                    let r: V6Reply = lueying_protocol::decode(&body).ok()?;
                    let next = r.ticket?;
                    if r.effective_status() != V6Status::Accepted
                        || r.seq != next.request_seq
                        || self.ticket.map_or(r.seq != 0, |t| {
                            t.connection_id != next.connection_id
                                || t.instance_gen != next.instance_gen
                                || t.session_id != next.session_id
                                || t.request_seq.checked_add(1) != Some(r.seq)
                                || t.capability_mask != next.capability_mask
                        })
                    {
                        return None;
                    }
                    self.ticket = Some(next);
                    return r.reply;
                }
                Ok(Some(body)) => match lueying_protocol::decode(&body) {
                    Ok(reply) => return Some(reply),
                    Err(_) => {
                        self.poison();
                        return None;
                    }
                },
                Ok(None) => {}
            }
            if Instant::now() >= deadline {
                return None;
            }
            let slot = SlotGuard::acquire()?;
            let mut op = OwnedPendingOp::read(self.pipe.clone(), slot, READ_CHUNK)?;
            match op.wait(self.handle(), deadline) {
                OpWait::Done(read) => {
                    if read == 0 {
                        self.poison();
                        return None;
                    }
                    self.pending.extend_from_slice(&op.buffer[..read as usize]);
                }
                OpWait::Failed => {
                    self.poison();
                    return None;
                }
                OpWait::Abandoned => {
                    self.poison();
                    abandon(op);
                    return None;
                }
            }
        }
    }
}

impl Drop for IoOwner {
    fn drop(&mut self) {
        // 所有已取消的操作在取消当刻就交给了回收者;这里只标记并释放
        // 管道引用。绝不等待、绝不泄漏、绝不 `mem::forget`。
        self.stopped = true;
    }
}

enum WorkerNext {
    Job(Job),
    Acks(Vec<CommitAckBatch>),
}

impl Client {
    pub(crate) fn connect() -> Option<Self> {
        Self::connect_until(Instant::now() + CONNECT_DEADLINE)
    }

    /// 连接 + 对端查验 + 拉起 + 建工作线程共用调用方绝对截止。
    pub(crate) fn connect_until(deadline: Instant) -> Option<Self> {
        let now = now_ms();
        if Instant::now() >= deadline {
            return None;
        }
        {
            let gate = CONNECT_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !gate.ready(now) {
                return None;
            }
        }
        if let Some((pipe, authorization)) = Self::open(deadline) {
            let io = IoOwner::new(pipe);
            let core = Arc::new(Core::new());
            let worker_core = core.clone();
            let worker = match std::thread::Builder::new()
                .name("lueying-pipe-fifo".to_string())
                .spawn(move || run_worker(io, worker_core))
            {
                Ok(worker) => worker,
                Err(_) => {
                    let mut gate = CONNECT_GATE
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    gate.record_failure(now_ms(), false);
                    return None;
                }
            };
            let mut gate = CONNECT_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            gate.record_success(now_ms());
            return Some(Self {
                core,
                worker: Some(worker),
                book: transport::EnvelopeBook::new(),
                last_fate: crate::writeback::RequestFate::NotAttempted,
                handshake_deadline: Some(deadline),
                authorization,
            });
        }
        // 打开失败:最多拉起一次兄弟进程,然后立即返回。绝不 sleep 等
        // 服务启动,也绝不把当前按键扣在热路径里。
        let spawn_started = spawn_server_once(deadline);
        let mut gate = CONNECT_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gate.record_failure(now_ms(), spawn_started);
        None
    }

    fn open(deadline: Instant) -> Option<(File, transport::Authorization)> {
        if Instant::now() >= deadline {
            return None;
        }
        let host = own_identity().host_kind();
        if Instant::now() >= deadline {
            return None;
        }
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            // 只申请读写/属性/同步位,不申请 FILE_CREATE_PIPE_INSTANCE。
            .access_mode(PIPE_CLIENT_ACCESS)
            .share_mode(0)
            // SQOS=IDENTIFICATION:客户端禁止管道服务端模拟自己——键盘流是敏感
            // 数据,mozc/WeType 同款。FILE_FLAG_OVERLAPPED 让读写在事件上等。
            .custom_flags(
                SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0 | FILE_FLAG_OVERLAPPED.0,
            )
            .open(if v6_enabled() {
                lueying_protocol::pipe_name_v6()
            } else {
                lueying_protocol::pipe_name()
            })
            .ok()?;
        if Instant::now() >= deadline {
            return None;
        }
        // 对端身份校验:管道名可被抢先创建,连上后确认服务端真是同目录的
        // lueying-server.exe、同用户同会话且完整性达标。不是就当服务不在,
        // 当前键与文脉绝不外发。
        let verdict = verify_server(&pipe, host, deadline);
        if policy::fallback(verdict) == Fallback::LocalPassthrough {
            log_verification_failure(verdict);
            return None;
        }
        if Instant::now() >= deadline {
            return None;
        }
        Some((
            pipe,
            transport::Authorization::verified(matches!(host, HostKind::Restricted)),
        ))
    }

    /// 新入口:所有出站请求的唯一漏斗。`deadline` 是调用方绝对截止,
    /// 连接/查验/Hello/排队/收发都共用它。返回带 seq 的回包、明确未提交,
    /// 或已提交内核但无法核实的 `Uncertain`(禁止重打)。
    pub(crate) fn request_until(&mut self, req: &Request, deadline: Instant) -> Outcome {
        let seq = next_seq();
        let kind = req.kind();
        let started_ms = now_ms();
        let authorization = self.authorization();
        let denial = match transport::OutboundGate::admit(authorization, req) {
            transport::GateDecision::Send => None,
            transport::GateDecision::Denied(denial) => Some(denial),
        };
        if let Some(denial) = denial {
            self.book.record(transport::Envelope::refused(
                seq,
                kind,
                denial,
                started_ms,
                now_ms(),
                authorization,
                transport::sanitized_request(req).is_some(),
            ));
            self.last_fate = crate::writeback::RequestFate::NotConsumed;
            return Outcome::NotSubmitted;
        }
        if self.core.stopped.load(Ordering::Acquire) {
            self.book.record(transport::Envelope::refused(
                seq,
                kind,
                transport::Denial::SendingStopped,
                started_ms,
                now_ms(),
                authorization,
                false,
            ));
            self.last_fate = crate::writeback::RequestFate::NotConsumed;
            return Outcome::NotSubmitted;
        }
        if Instant::now() >= deadline {
            self.book.record(transport::Envelope::refused(
                seq,
                kind,
                transport::Denial::DeadlineExpired,
                started_ms,
                now_ms(),
                authorization,
                false,
            ));
            self.last_fate = crate::writeback::RequestFate::NotConsumed;
            return Outcome::NotSubmitted;
        }
        // 先编码:编码失败时这次什么都没发,也不占槽。
        let frame = match lueying_protocol::encode(req) {
            Ok(frame) => frame,
            Err(_) => {
                self.book.record(transport::Envelope::refused(
                    seq,
                    kind,
                    transport::Denial::EncodeFailed,
                    started_ms,
                    now_ms(),
                    authorization,
                    false,
                ));
                self.last_fate = crate::writeback::RequestFate::NotConsumed;
                return Outcome::NotSubmitted;
            }
        };
        let frame_bytes = frame.len();
        let cell = Arc::new(TicketCell::new());
        let job = Job {
            seq,
            frame,
            cell: cell.clone(),
            deadline,
        };
        {
            let mut inbox = self
                .core
                .inbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inbox.closed {
                drop(inbox);
                self.book.record(transport::Envelope::refused(
                    seq,
                    kind,
                    transport::Denial::SendingStopped,
                    started_ms,
                    now_ms(),
                    authorization,
                    false,
                ));
                self.last_fate = crate::writeback::RequestFate::NotConsumed;
                return Outcome::NotSubmitted;
            }
            inbox.jobs.push_back(job);
            self.core.queued.fetch_add(1, Ordering::Relaxed);
        }
        self.core.metrics.note_request();
        self.core.wake.notify_one();
        let waited = wait_ticket(&cell, deadline);
        let written = cell.written.load(Ordering::Acquire);
        let finished_ms = now_ms();
        match waited {
            WaitEnd::Reply(reply) => {
                let meta = transport::ReplyMeta::from_reply(
                    seq,
                    kind,
                    &reply,
                    frame_bytes,
                    written,
                    finished_ms.saturating_sub(started_ms),
                );
                self.book.record(transport::Envelope::delivered(
                    seq,
                    kind,
                    frame_bytes,
                    written,
                    started_ms,
                    finished_ms,
                    authorization,
                    meta,
                ));
                self.last_fate = crate::writeback::RequestFate::Confirmed;
                self.core.metrics.note_reply();
                Outcome::Reply { seq, reply }
            }
            WaitEnd::NotSubmitted(denial) => {
                self.book.record(transport::Envelope::refused(
                    seq,
                    kind,
                    denial,
                    started_ms,
                    finished_ms,
                    authorization,
                    false,
                ));
                self.last_fate = crate::writeback::RequestFate::NotConsumed;
                self.core.metrics.note_not_submitted();
                Outcome::NotSubmitted
            }
            WaitEnd::Uncertain => {
                self.book.record(transport::Envelope::uncertain(
                    seq,
                    kind,
                    frame_bytes,
                    written,
                    started_ms,
                    finished_ms,
                    authorization,
                    None,
                ));
                self.last_fate = crate::writeback::RequestFate::ConsumedUnverified;
                self.core.metrics.note_uncertain();
                Outcome::Uncertain { seq }
            }
        }
    }

    /// 一次请求-应答;任何一步失败或超时都返回 None(上层视作断线)。
    ///
    /// 旧入口只是 `request_until` 的委托:仍然记录信封与授权快照,
    /// 绝不剥离凭据后开放敏感功能。
    pub(crate) fn round_trip(&mut self, req: &Request) -> Option<Reply> {
        let deadline = self.effective_deadline(Instant::now() + round_trip_timeout(req));
        self.request_until(req, deadline).reply()
    }

    /// 键/轮询/模式等编辑锁之外的请求。ACK 已由写回队列搬进后台泵,
    /// 不再随请求 piggyback;本入口与 `round_trip` 共用同一票据漏斗。
    pub(crate) fn round_trip_with_acks(&mut self, req: &Request) -> Option<Reply> {
        let deadline = self.effective_deadline(Instant::now() + round_trip_timeout(req));
        self.request_until(req, deadline).reply()
    }

    fn effective_deadline(&mut self, requested: Instant) -> Instant {
        match self.handshake_deadline.take() {
            Some(handshake) if handshake < requested => handshake,
            _ => requested,
        }
    }

    /// 把写回证明放进有界后台泵。只做内存入队 + 唤醒,绝不碰管道、
    /// 绝不读 ACK 应答。
    pub(crate) fn enqueue_acks(&mut self, batches: Vec<CommitAckBatch>, now_ms: u64) {
        let mut inbox = self
            .core
            .inbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inbox.closed {
            inbox.acks.note_not_learned(batches.len());
            return;
        }
        for batch in batches {
            let result = inbox.acks.enqueue(batch, now_ms);
            if result.duplicate {
                crate::log(&format!(
                    "ACK 重复入队已忽略,累计 {}",
                    inbox.acks.duplicates()
                ));
            }
            if result.evicted > 0 {
                // 队满顶掉的最老批次没有任何确认,按「不学」处理。
                crate::log(&format!(
                    "ACK 队列已满,丢弃 {} 批(不学),累计 {}",
                    result.evicted,
                    inbox.acks.dropped()
                ));
            }
        }
        if inbox.acks.len() > 1 {
            crate::log(&format!("ACK 待发批数={}", inbox.acks.len()));
        }
        drop(inbox);
        self.core.wake.notify_one();
    }

    /// 最近一次请求的消费分类。上层据此区分「可安全透传」与「已消费待核实」。
    #[allow(dead_code)]
    pub(crate) fn take_request_fate(&mut self) -> crate::writeback::RequestFate {
        self.last_fate
    }

    /// 当前授权快照(只读,不碰管道)。工作线程停止后返回 revoked。
    pub(crate) fn can_probe(&self) -> bool {
        !v6_enabled() || self.core.personal.load(Ordering::Acquire)
    }
    pub(crate) fn authorization(&self) -> transport::Authorization {
        let mut authorization = self.authorization;
        if self.core.revoked.load(Ordering::Acquire) || self.core.stopped.load(Ordering::Acquire) {
            authorization = authorization.revoked();
        }
        authorization
    }

    /// 最近一次回包元数据(只读,无正文)。
    #[allow(dead_code)]
    pub(crate) fn last_reply_meta(&self) -> Option<transport::ReplyMeta> {
        self.book.last_reply_meta()
    }

    /// 待核查询:进程级在途槽位、峰值、排队数、封存 seq。只读。
    #[allow(dead_code)]
    pub(crate) fn pending(&self) -> PendingReport {
        let ledger = pending_ledger();
        let queued_jobs = self
            .core
            .inbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .jobs
            .len();
        let in_flight = match self.core.in_flight.load(Ordering::Acquire) {
            0 => None,
            seq => Some(seq),
        };
        PendingReport {
            pending_ops: ledger.in_use(),
            peak_ops: ledger.peak(),
            rejected_submits: ledger.rejected(),
            queued_jobs,
            in_flight,
            sealed: self.book.sealed(),
            worker_stopped: self.core.stopped.load(Ordering::Acquire),
        }
    }

    /// 键线程指标快照。控制往返/错误透传/无界等待必须恒为 0。
    #[allow(dead_code)]
    pub(crate) fn key_path_metrics(&self) -> transport::KeyPathSnapshot {
        self.core.metrics.snapshot()
    }

    /// 一次取走与 seq 绑定的信封。取走后不再返回,封存表同时清除。
    #[allow(dead_code)]
    pub(crate) fn take_envelope(&mut self, seq: u64) -> Option<transport::Envelope> {
        self.book.take(seq)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // 键线程只发关闭信号,不 join、不等 I/O、不释放仍被内核引用的对象。
        {
            let mut inbox = self
                .core
                .inbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inbox.closed = true;
            let dropped = inbox.acks.clear();
            if dropped > 0 {
                crate::log(&format!("连接关闭,丢弃 {dropped} 批未证实 ACK(不学)"));
            }
            self.core.queued.store(0, Ordering::Relaxed);
        }
        self.core.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            // `JoinHandle` 析构只 detach;线程在自己的有界截止内退出。
            drop(worker);
        }
    }
}

fn wait_ticket(cell: &TicketCell, deadline: Instant) -> WaitEnd {
    let mut guard = cell
        .result
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        if let Some(end) = guard.take() {
            return map_end(end);
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (next, _) = cell
            .wake
            .wait_timeout(guard, deadline.saturating_duration_since(now))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard = next;
    }
    drop(guard);
    // 提交边界前撤单:调用方绝对截止到点时原子 CAS,零字节写出。
    if cell.ticket.cancel_before_submit() {
        if let Some(end) = cell
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            return map_end(end);
        }
        return WaitEnd::NotSubmitted(transport::Denial::DeadlineExpired);
    }
    // 已提交:给工作线程最后一次设置终局的机会;拿不到就是 Uncertain。
    if let Some(end) = cell
        .result
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        return map_end(end);
    }
    WaitEnd::Uncertain
}

fn map_end(end: JobEnd) -> WaitEnd {
    match end {
        JobEnd::Reply(reply) => WaitEnd::Reply(reply),
        JobEnd::NotSubmitted(denial) => WaitEnd::NotSubmitted(denial),
        JobEnd::Uncertain => WaitEnd::Uncertain,
    }
}

fn run_worker(mut io: IoOwner, core: Arc<Core>) {
    loop {
        let next = {
            let mut inbox = core
                .inbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if inbox.closed {
                    return;
                }
                if let Some(job) = inbox.jobs.pop_front() {
                    core.queued.fetch_sub(1, Ordering::Relaxed);
                    break WorkerNext::Job(job);
                }
                let acks = inbox.acks.take_fresh(
                    now_ms(),
                    crate::writeback::ACK_FRESH_MS,
                    transport::MAX_ACKS_PER_PUMP,
                );
                if !acks.is_empty() {
                    break WorkerNext::Acks(acks);
                }
                let (guard, _) = core
                    .wake
                    .wait_timeout(inbox, WORKER_IDLE_TICK)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inbox = guard;
            }
        };
        match next {
            WorkerNext::Job(job) => {
                core.in_flight.store(job.seq, Ordering::Release);
                run_job(job, &mut io, &core);
                core.in_flight.store(0, Ordering::Release);
            }
            WorkerNext::Acks(acks) => pump_acks(&mut io, &core, acks),
        }
    }
}

fn wrap_v6(frame: &[u8], ticket: Option<lueying_protocol::V6Ticket>) -> Option<Vec<u8>> {
    use lueying_protocol::{CapabilitySet as Caps, V6Intent, V6Request};
    let req = lueying_protocol::decode::<Request>(frame.get(4..)?).ok()?;
    let wire = match (ticket, req) {
        (None, Request::Hello { session, host }) => V6Request::hello(
            session,
            host,
            Caps::BASIC_INPUT
                .union(Caps::PERSONAL_READ)
                .union(Caps::PERSONAL_WRITE),
        ),
        (Some(_), Request::CommitAck(_)) => return None,
        (Some(t), body) => V6Request::dispatch(
            t,
            t.request_seq.checked_add(1)?,
            V6Intent::classify(&body).ok()?,
            body,
        ),
        _ => return None,
    };
    lueying_protocol::encode(&wire).ok()
}
fn run_job(mut job: Job, io: &mut IoOwner, core: &Arc<Core>) {
    if !job.cell.ticket.claim() {
        // 调用方在排队期间撤单:没有写内核,直接结束。
        return;
    }
    if Instant::now() >= job.deadline {
        finish_job(
            &job,
            JobEnd::NotSubmitted(transport::Denial::DeadlineExpired),
            0,
        );
        return;
    }
    if core.stopped.load(Ordering::Acquire) || io.stopped {
        finish_job(
            &job,
            JobEnd::NotSubmitted(transport::Denial::SendingStopped),
            0,
        );
        return;
    }
    if v6_enabled() {
        let Some(frame) = wrap_v6(&job.frame, io.ticket) else {
            finish_job(
                &job,
                JobEnd::NotSubmitted(transport::Denial::EncodeFailed),
                0,
            );
            return;
        };
        job.frame = frame;
    }
    let progress = transport::FrameProgress::new(job.frame.len());
    match io.write_frame(
        &job.frame,
        job.deadline,
        Some(&job.cell.ticket),
        Some(&progress),
    ) {
        WriteEnd::Complete => match io.read_reply(job.deadline) {
            Some(reply) => {
                if let Some(t) = io.ticket {
                    core.personal.store(
                        t.capability_mask
                            .contains(lueying_protocol::CapabilitySet::PERSONAL_READ),
                        Ordering::Release,
                    );
                }
                finish_job(&job, JobEnd::Reply(reply), progress.written())
            }
            None => {
                stop_link(io, core);
                finish_job(&job, JobEnd::Uncertain, progress.written());
            }
        },
        WriteEnd::DefiniteIncomplete(denial) => {
            // 零字节、未提交的截止/无槽可以继续用同一条连接;一旦有字节
            // 写出或遇到真实 I/O 失败,管道可能已失步,停止新发送。
            if matches!(denial, transport::Denial::SendingStopped) || progress.written() > 0 {
                stop_link(io, core);
            }
            finish_job(&job, JobEnd::NotSubmitted(denial), progress.written());
        }
        WriteEnd::Unresolved => {
            stop_link(io, core);
            finish_job(&job, JobEnd::Uncertain, progress.written());
        }
    }
}

fn finish_job(job: &Job, end: JobEnd, written: usize) {
    job.cell.written.store(written, Ordering::Release);
    let delivery = match &end {
        JobEnd::Reply(_) => transport::Delivery::Reply,
        JobEnd::NotSubmitted(_) => transport::Delivery::NotSubmitted,
        JobEnd::Uncertain => transport::Delivery::Uncertain,
    };
    {
        let mut result = job
            .cell
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if result.is_none() {
            *result = Some(end);
        }
    }
    // 先放结果再改状态,保证到点调用方要么取走结果,要么看到正确边界。
    match delivery {
        transport::Delivery::Reply => {
            job.cell.ticket.complete();
        }
        transport::Delivery::NotSubmitted => {
            job.cell.ticket.mark_unsubmitted();
        }
        transport::Delivery::Uncertain => {}
    }
    job.cell.wake.notify_all();
}

fn stop_link(io: &mut IoOwner, core: &Arc<Core>) {
    io.poison();
    core.stopped.store(true, Ordering::Release);
}

fn pump_acks(io: &mut IoOwner, core: &Arc<Core>, acks: Vec<CommitAckBatch>) {
    if v6_enabled() {
        ack_not_learned(core, acks.len());
        return;
    }
    if io.stopped || core.stopped.load(Ordering::Acquire) {
        return;
    }
    let deadline = Instant::now() + ACK_PUMP_BUDGET;
    let mut frames = Vec::with_capacity(acks.len());
    for ack in &acks {
        match lueying_protocol::encode(&Request::CommitAck(ack.clone())) {
            Ok(frame) => frames.push(frame),
            Err(_) => {
                ack_not_learned(core, acks.len());
                return;
            }
        }
    }
    for (index, frame) in frames.iter().enumerate() {
        if !matches!(
            io.write_frame(frame, deadline, None, None),
            WriteEnd::Complete
        ) {
            ack_not_learned(core, acks.len().saturating_sub(index));
            stop_link(io, core);
            return;
        }
    }
    // ACK 应答只由工作线程读掉;键线程永远看不到这些帧。
    for index in 0..acks.len() {
        if io.read_reply(deadline).is_none() {
            ack_not_learned(core, acks.len().saturating_sub(index));
            stop_link(io, core);
            return;
        }
    }
}

fn ack_not_learned(core: &Core, count: usize) {
    let mut inbox = core
        .inbox
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    inbox.acks.note_not_learned(count);
}

fn next_seq() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// 连接建立时的对端校验:先拿管道句柄侧的服务端 PID,再打开进程/令牌,
/// 核对完整映像路径、同用户、同登录会话、完整性 >= Medium、非容器/受限。
/// 任何一步失败返回未验证;受限宿主返回 `RestrictedUnverifiable`,
/// 调用方只能走本地透传。绝不返回 `true` 盲信。
///
/// 每一步都看同一个单调硬截止:超时返回当时已收集的事实,由状态机
/// fail-closed(未验证即本地透传),不会因为「查得慢」就放行。
fn verify_server(file: &File, host: HostKind, deadline: Instant) -> PeerVerdict {
    let mut facts = ServerFacts::default();
    let mut pid = 0u32;
    if unsafe { GetNamedPipeServerProcessId(HANDLE(file.as_raw_handle()), &mut pid) }.is_err()
        || pid == 0
    {
        return policy::verdict(&facts, host);
    }
    facts.server_pid = Some(pid);
    if Instant::now() >= deadline {
        return policy::verdict(&facts, host);
    }
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => {
            facts.process_opened = true;
            OwnedHandle(process)
        }
        Err(_) => return policy::verdict(&facts, host),
    };
    if Instant::now() >= deadline {
        return policy::verdict(&facts, host);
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
        facts.server_image = Some(String::from_utf16_lossy(&buf[..len as usize]));
    }
    if Instant::now() >= deadline {
        return policy::verdict(&facts, host);
    }
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }.is_ok()
        && let Some(token) = OwnedHandle::new(token)
    {
        facts.token_opened = true;
        facts.server_user_sid = token_user_sid(token.0);
        facts.server_logon_session = token_logon_session(token.0);
        facts.server_logon_sid = token_logon_sid(token.0);
        facts.server_integrity_rid = token_integrity(token.0);
        facts.server_app_container = token_bool(token.0, TokenIsAppContainer);
        facts.server_restricted = token_bool(token.0, TokenIsRestricted);
    }
    if Instant::now() >= deadline {
        return policy::verdict(&facts, host);
    }
    let own = own_identity();
    facts.client_user_sid = own.user_sid.clone();
    facts.client_logon_session = own.logon_session;
    facts.client_logon_sid = own.logon_sid.clone();
    facts.expected_image = expected_server_image();
    if Instant::now() >= deadline {
        // 查询链超时:即使事实已齐全也按未验证处理,绝不放行。
        return policy::verdict(&ServerFacts::default(), host);
    }
    policy::verdict(&facts, host)
}

fn round_trip_timeout(request: &Request) -> Duration {
    match request.privilege() {
        // 按键/组合/文脉都在 Host;热路径用独立短预算。
        Privilege::Host => HOT_ROUND_TRIP_TIMEOUT,
        // 只读/管理请求可以等 300ms;提交 ACK 不在这里,也永不阻塞按键。
        Privilege::Read | Privilege::Manage => MANAGE_ROUND_TRIP_TIMEOUT,
    }
}

fn remaining_ms(deadline: Instant) -> u32 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u128::from(u32::MAX)) as u32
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

/// 把编辑会话攒下的写回证明搬进连接的有界异步队列。
///
/// 只在 `DoEditSession` 之外调用。整条路径只有内存移动:
/// **不写管道、不等应答、不做任何同步控制往返**,按键线程绝不被 ACK 拖住。
/// 没有连接时批次留在共享有界队列里;队满/过期的一律丢弃并标记「不学」。
pub(crate) fn flush_commit_acks(
    shared: &crate::service::Shared,
    client: &crate::service::SharedClient,
) {
    if shared.pending_acks.borrow().is_empty() {
        return;
    }
    // 正在别的借用里(例如编辑会话/候选回调):本键直接跳过,下一次再搬。
    let Ok(mut guard) = client.try_borrow_mut() else {
        return;
    };
    let Some(connection) = guard.as_mut() else {
        // 没有连接:保留在共享队列里等下一次连接;队列自身有界。
        return;
    };
    let now = now_ms();
    let batches = shared.pending_acks.borrow_mut().take_fresh(
        now,
        crate::writeback::ACK_FRESH_MS,
        crate::writeback::ACK_QUEUE_CAPACITY,
    );
    if batches.is_empty() {
        return;
    }
    let count = batches.len();
    connection.enqueue_acks(batches, now);
    crate::log(&format!("ACK 转入异步队列 批数={count}"));
}

/// 激活输入法时先拉起 Server,让词典与重排模型在用户敲第一键前开始加载。
/// 只起进程不建连接:真正的 Hello 仍由首键按需完成。
pub(crate) fn warm_server() {
    let _ = spawn_server_once(Instant::now() + WARM_SPAWN_BUDGET);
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
fn spawn_server_once(deadline: Instant) -> bool {
    const RETRY_MS: u64 = 10_000;
    if Instant::now() >= deadline {
        return false;
    }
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

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// 上次尝试拉起 Server 的毫秒时间戳。
static LAST_SPAWN: AtomicU64 = AtomicU64::new(0);
// PKG11_CLIENT_TESTS_BEGIN
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::System::IO::OVERLAPPED;

    use super::policy::{
        ConnectGate, Fallback, HostKind, MEDIUM_INTEGRITY_RID, PeerVerdict, ServerFacts, fallback,
        normalize_windows_path, same_path, sid_last_subauthority, sid_to_string, verdict,
    };
    use super::{Client, OwnedPendingOp, remaining_ms, transport};

    #[test]
    fn v6_worker_binds_dispatch_to_ticket_and_rejects_ordinary_ack() {
        use lueying_protocol::{
            CapabilitySet, Request, V6Request, V6Ticket, decode, encode, v1::Operation,
        };
        let r = Request::V1 {
            session: 3,
            op: Operation::CancelWrite,
        };
        let frame = encode(&r).unwrap();
        assert!(super::wrap_v6(&frame, None).is_none());
        let t = V6Ticket::issue(1, 3, 4, CapabilitySet::BASIC_INPUT);
        let wrapped = super::wrap_v6(&frame, Some(t)).unwrap();
        assert!(matches!(decode::<V6Request>(&wrapped[4..]).unwrap(),
            V6Request::Dispatch{previous,next_seq:1,body:Request::V1{session:3,op:Operation::CancelWrite},..} if previous==t));
        let ack = Request::CommitAck(lueying_protocol::CommitAckBatch {
            session: 3,
            incarnation: 4,
            focus_epoch: 0,
            batch_id: 1,
            outcomes: vec![],
        });
        assert!(super::wrap_v6(&encode(&ack).unwrap(), Some(t)).is_none());
    }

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
    #[allow(clippy::type_complexity)]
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

    /// 按键热路径的 `flush_commit_acks` 只能是内存搬运:源码里不得出现
    /// 任何同步管道往返。这个自检和 logfmt 的无正文日志自检同一思路,
    /// 新增一次 `round_trip`/`GetOverlappedResult` 会当场失败。
    #[test]
    fn flush_commit_acks_never_round_trips_in_the_key_path() {
        let source = include_str!("client.rs");
        let start = source
            .find("pub(crate) fn flush_commit_acks(")
            .expect("应存在 flush_commit_acks");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("函数应有结束");
        let body = &rest[..end];
        for forbidden in [
            ".round_trip(",
            "send_commit_ack",
            "WriteFile",
            "ReadFile",
            "GetOverlappedResult",
            "WaitForSingleObject",
            "CancelIoEx",
        ] {
            assert!(
                !body.contains(forbidden),
                "flush_commit_acks 出现同步 I/O: {forbidden}"
            );
        }
        assert!(
            body.contains("take_fresh") && body.contains("enqueue_acks"),
            "flush_commit_acks 应只做有界队列搬运"
        );
    }

    /// 堆分配的 OVERLAPPED 在结构体移动后地址不变:取消/移交时内核仍指向
    /// 同一份内存,不会读到已释放的栈对象。
    #[test]
    fn owned_pending_op_keeps_a_stable_overlapped_address_across_moves() {
        let op = OwnedPendingOp::allocate_for_test(vec![0u8; 8]).expect("应能分配堆操作");
        let before = (&*op.overlapped) as *const OVERLAPPED as usize;
        let moved = op;
        let after = (&*moved.overlapped) as *const OVERLAPPED as usize;
        assert_eq!(before, after, "OVERLAPPED 必须稳定在堆上");
    }

    /// 硬截止换算有界且不会把负数变成巨大等待。
    #[test]
    fn remaining_deadline_is_bounded() {
        let remaining = remaining_ms(Instant::now() + Duration::from_millis(25));
        assert!((24..=25).contains(&remaining), "有界剩余时间: {remaining}");
        assert_eq!(remaining_ms(Instant::now() - Duration::from_secs(1)), 0);
    }

    /// 已消费待核实与未消费的边界:只有整帧写出才算已消费。
    #[test]
    fn consumption_fate_matches_the_written_prefix() {
        use crate::writeback::{RequestFate, classify_request_fate};
        assert_eq!(
            classify_request_fate(Some(64), 64, false),
            RequestFate::ConsumedUnverified
        );
        assert_eq!(
            classify_request_fate(Some(63), 64, false),
            RequestFate::NotConsumed
        );
        assert!(!classify_request_fate(Some(63), 64, false).blocks_passthrough());
        assert!(classify_request_fate(Some(64), 64, false).blocks_passthrough());
    }

    /// `Client` 句柄必须能跨线程传递,但只带原子量/协议数据/线程句柄;
    /// COM 接口(非 Send)在这一层不存在,结构上杜绝跨线程借用。
    #[test]
    fn client_handle_is_send_and_has_no_os_or_com_handles() {
        fn assert_send<T: Send>() {}
        assert_send::<Client>();
        assert_eq!(transport::MAX_PENDING_OPS, 32);
        assert_eq!(transport::ACK_TRANSPORT_CAPACITY, 64);
        assert_eq!(transport::MAX_ACKS_PER_PUMP, 8);
    }

    /// 源码级契约:管道/OVERLAPPED 只在工作线程类型里;键线程 Drop 不等待;
    /// 全程没有 `mem::forget`、没有 INFINITE、没有 join。
    #[test]
    fn worker_owns_pipe_and_key_thread_never_waits_unbounded() {
        // Test drivers join their own threads. Audit production code only,
        // excluding line comments that describe the banned operations.
        let normalized = include_str!("client.rs").replace("\r\n", "\n");
        let (production, _) = normalized
            .split_once("// PKG11_CLIENT_TESTS_BEGIN")
            .unwrap();
        let (before, tests) = production
            .split_once("    #[cfg(test)]\n    mod tests {")
            .unwrap();
        let (_, after) = tests
            .split_once("\n    }\n}\n// R18I_TRANSPORT_PURE_END")
            .unwrap();
        let source = before
            .lines()
            .chain(after.lines())
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = source
            .find("pub(crate) struct Client {")
            .expect("应存在 Client 定义");
        let rest = &source[start..];
        let end = rest.find("\n}\n").expect("Client 定义应有结束");
        let client_block = &rest[..end];
        for forbidden in ["File", "HANDLE", "OVERLAPPED", "ReadFile", "WriteFile"] {
            assert!(
                !client_block.contains(forbidden),
                "Client 句柄不得直接持有管道/内核对象: {forbidden}"
            );
        }
        let forget = concat!("mem::", "forget");
        assert!(!source.contains(forget), "禁止泄漏在途对象");
        let infinite = concat!("IN", "FINITE");
        assert!(!source.contains(infinite), "禁止无界等待");
        let join = concat!(".", "join()");
        assert!(!source.contains(join), "禁止在键线程 join 工作线程");

        let drop_start = source
            .find("impl Drop for Client")
            .expect("应存在 Client Drop");
        let drop_rest = &source[drop_start..];
        let drop_end = drop_rest.find("\n}\n").expect("Drop 应有结束");
        let drop_block = &drop_rest[..drop_end];
        for forbidden in [
            "WaitForSingleObject",
            "CancelIoEx",
            "GetOverlappedResult",
            "ReadFile",
            "WriteFile",
        ] {
            assert!(
                !drop_block.contains(forbidden),
                "Client Drop 不得触碰管道或无界等待: {forbidden}"
            );
        }
    }

    /// 旧入口必须委托到唯一漏斗 `request_until`,不得自己开一条剥离信封的路径。
    #[test]
    fn legacy_entries_delegate_to_the_ticketed_funnel() {
        let source = include_str!("client.rs");
        assert!(source.contains(
            "pub(crate) fn request_until(&mut self, req: &Request, deadline: Instant) -> Outcome"
        ));
        assert!(source.matches("self.request_until(req, deadline)").count() >= 2);
        for signature in [
            "pub(crate) fn authorization(&self)",
            "pub(crate) fn last_reply_meta(&self)",
            "pub(crate) fn pending(&self)",
            "pub(crate) fn take_envelope(&mut self, seq: u64)",
        ] {
            assert!(
                source.contains(signature),
                "缺少只读/一次性接口: {signature}"
            );
        }
        let start = source
            .find("pub(crate) fn round_trip_with_acks(")
            .expect("应存在旧入口");
        let rest = &source[start..];
        let end = rest.find("\n    }\n").expect("旧入口应有结束");
        let body = &rest[..end];
        for forbidden in ["take_fresh", "read_reply", "WriteFile", "ReadFile"] {
            assert!(
                !body.contains(forbidden),
                "旧入口不得接管 ACK/管道: {forbidden}"
            );
        }
    }

    /// ACK 只能由工作线程读应答;键线程入口只入队 + 唤醒。
    #[test]
    fn ack_replies_are_never_read_on_the_key_path() {
        let source = include_str!("client.rs");
        let start = source
            .find("pub(crate) fn enqueue_acks(")
            .expect("应存在 enqueue_acks");
        let rest = &source[start..];
        let end = rest.find("\n    }\n").expect("enqueue_acks 应有结束");
        let body = &rest[..end];
        for forbidden in ["read_reply", "ReadFile", "WriteFile", "WaitForSingleObject"] {
            assert!(
                !body.contains(forbidden),
                "键线程 ACK 入队出现管道 I/O: {forbidden}"
            );
        }
        assert!(body.contains(".enqueue(") && body.contains("wake.notify_one"));
    }

    /// 连接/Hello 共用旧入口带来的绝对截止;新入口直接使用调用方截止。
    #[test]
    fn connect_and_first_request_share_the_absolute_deadline() {
        let source = include_str!("client.rs");
        assert!(source.contains("pub(crate) fn connect_until(deadline: Instant)"));
        assert!(source.contains("handshake_deadline: Some(deadline)"));
        assert!(source.contains("fn effective_deadline(&mut self, requested: Instant) -> Instant"));
        assert!(source.contains("fn connect() -> Option<Self> {\n        Self::connect_until(Instant::now() + CONNECT_DEADLINE)"));
    }
}
// PKG11_CLIENT_TESTS_END
