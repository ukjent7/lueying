//! 服务端侧的扩展宿主连接:拉起 `lueying-ext-host`,经标准输入输出交换行协议。
//!
//! 调用方永远不等待宿主:外观、上下文、候选快照都只保留最新值,命令与配置进有序队列,
//! 写与读各在自己的线程上跑。宿主卡死或崩溃时,补丁不再到达,超时的补丁一律丢弃,
//! 候选窗照常工作;监督线程发现宿主退出后重拉,并重发当前配置。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lueying_ext::proto::candidate::CandidateState;
use lueying_ext::proto::link::{Context, PATCH_TIMEOUT, ToHost, ToServer, decode, encode};
use lueying_ext::proto::{SceneIn, ScenePatch};

/// 重拉宿主前的等待,避免宿主反复起不来时打满 CPU。
const RESTART: Duration = Duration::from_millis(500);

/// 宿主请求的一次服务调用。
pub struct Request {
    /// 发起调用的扩展 id。
    pub caller: String,
    /// 服务名:`output`、`panel` 或 `context`。
    pub service: String,
    /// 方法名。
    pub method: String,
    /// 方法参数 JSON。
    pub args: String,
}

/// 回填一次请求的结果;消耗它即回送 [`ToHost::Reply`]。
pub struct Replier {
    shared: Arc<Shared>,
    id: u64,
}

impl Replier {
    /// 回送结果。
    pub fn send(self, result: Result<String, String>) {
        self.shared.push_ctrl(ToHost::Reply {
            id: self.id,
            result,
        });
    }
}

/// 请求处理函数:在服务端线程上调用,结果经 [`Replier`] 异步回送。
pub type Handler = Arc<dyn Fn(u64, Request, Replier) + Send + Sync>;

/// 宿主连接句柄。克隆便宜。
pub struct ExtLink {
    shared: Arc<Shared>,
    wake: SyncSender<()>,
}

/// 线程之间共享的状态。
struct Shared {
    queue: Mutex<Queue>,
    /// 私密场景的收件人:不联网的扩展与已确认私密使用的联网扩展。私密场景只送给它们。
    private_to: Mutex<Vec<String>>,
    /// 最近一次采纳的补丁:序号与内容。
    patch: Mutex<Option<(u64, Option<ScenePatch>)>>,
    /// 最近一次提交的外观序号与提交时刻,用来判断补丁是否超时。
    submitted: Mutex<(u64, Instant)>,
    titles: Mutex<Vec<(String, String)>>,
    /// 补丁到达时调用:服务端据此叫醒候选窗重绘。
    on_patch: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    handler: Handler,
    /// 宿主生命周期锁:子进程创建、可等待句柄发布与退出收尾互斥。
    /// Shutdown 取这把锁之后,不可能再和重拉线程抢着拉起新宿主。
    lifecycle: Mutex<Lifecycle>,
    /// 置位后监督线程不再拉起新宿主;只增不减。
    shutdown: AtomicBool,
}

/// 监督线程发布的宿主句柄;退出时由 `terminate_host` 或监督线程取走。
#[derive(Default)]
struct Lifecycle {
    host: Option<host::Wait>,
}

impl Shared {
    fn new(handler: Handler) -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            private_to: Mutex::new(Vec::new()),
            patch: Mutex::new(None),
            submitted: Mutex::new((0, Instant::now())),
            titles: Mutex::new(Vec::new()),
            on_patch: Mutex::new(None),
            handler,
            lifecycle: Mutex::new(Lifecycle::default()),
            shutdown: AtomicBool::new(false),
        }
    }

    fn push_ctrl(&self, message: ToHost) {
        self.queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ctrl
            .push_back(message);
    }
}

/// 待写出的消息。最新值槽只保留最后一条;配置有代数,重拉宿主后会整份重发。
#[derive(Default)]
struct Queue {
    ctrl: VecDeque<ToHost>,
    config: Option<(u64, ToHost)>,
    config_gen: u64,
    restricted: bool,
    context: Option<ToHost>,
    candidates: Option<ToHost>,
    scene: Option<ToHost>,
}

impl ExtLink {
    /// 拉起宿主并启动监督线程。`args` 是宿主的本机目录参数;宿主的诊断写进 `log`(没有则丢弃);
    /// `handler` 处理宿主的服务请求。
    pub fn spawn(exe: PathBuf, args: Vec<String>, log: Option<PathBuf>, handler: Handler) -> Self {
        let shared = Arc::new(Shared::new(handler));
        let (wake, wake_rx) = mpsc::sync_channel(1);
        let supervisor_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("ext-host-link".into())
            .spawn(move || supervise(&supervisor_shared, &exe, &args, log.as_deref(), &wake_rx));
        if let Err(error) = spawned {
            println!("扩展宿主连接线程启动失败: {error}");
        }
        Self { shared, wake }
    }

    /// 调试快照专用的空连接:不拉起宿主、不起线程,只保留与 [`ExtLink::spawn`]
    /// 同形的共享槽和唤醒端。
    #[cfg(any(test, debug_assertions))]
    pub fn disconnected() -> Self {
        let shared = Arc::new(Shared::new(Arc::new(|_, _, _| {})));
        let (wake, _) = mpsc::sync_channel(1);
        Self { shared, wake }
    }

    fn kick(&self) {
        let _ = self.wake.try_send(());
    }

    /// 装补丁到达回调。
    pub fn on_patch(&self, callback: impl Fn() + Send + Sync + 'static) {
        *self
            .shared
            .on_patch
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(callback));
    }

    /// 设置生效配置。`private_to` 是私密场景的收件人(见 `Shared` 的同名字段)。
    /// 宿主重拉后会自动重发。
    pub fn set_config(
        &self,
        extensions: Vec<String>,
        bindings: Vec<(String, String)>,
        ppocr: bool,
        private_to: Vec<String>,
    ) {
        *self
            .shared
            .private_to
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = private_to;
        {
            let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
            queue.config_gen += 1;
            let generation = queue.config_gen;
            queue.config = Some((
                generation,
                ToHost::Config {
                    extensions,
                    bindings,
                    ppocr,
                },
            ));
        }
        self.kick();
    }

    /// 输入上下文变了:只保留最新一份。
    pub fn set_context(&self, context: Context) {
        let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
        queue.restricted = context.private;
        // 只通知宿主关闭服务和热键，不派发组句事件或遗留的候选、外观与命令。
        let context = if context.private {
            queue.candidates = None;
            queue.scene = None;
            queue.ctrl.retain(|m| !matches!(m, ToHost::Invoke { .. }));
            Context {
                private: true,
                ..Default::default()
            }
        } else {
            context
        };
        queue.context = Some(ToHost::Context(context));
        drop(queue);
        self.kick();
    }

    /// 候选窗快照:只保留最新一份,转给订阅了候选窗事件的扩展。
    pub fn publish_candidates(&self, state: CandidateState) {
        let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.restricted || state.private {
            return;
        }
        queue.candidates = Some(ToHost::Candidates { state });
        drop(queue);
        self.kick();
    }

    /// 提交一帧外观状态,返回它的序号;宿主忙时只保留最后一帧。
    /// 私密场景在这里就按收件人过滤:宿主只会派发给名单里的扩展,名单外的扩展收不到。
    pub fn submit_scene(&self, scene: SceneIn) -> u64 {
        let to = scene.private.then(|| {
            self.shared
                .private_to
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        });
        let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.restricted {
            return self.scene_seq();
        }
        let seq = {
            let mut submitted = self
                .shared
                .submitted
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            submitted.0 += 1;
            submitted.1 = Instant::now();
            submitted.0
        };
        queue.scene = Some(ToHost::Scene { seq, scene, to });
        drop(queue);
        self.kick();
        seq
    }

    /// 最近一次提交的外观序号。
    pub fn scene_seq(&self) -> u64 {
        self.shared
            .submitted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .0
    }

    /// 取走最新补丁;没有新补丁返回 `None`。补丁在到达时已按序号与超时过滤。
    pub fn take_patch(&self) -> Option<(u64, Option<ScenePatch>)> {
        self.shared
            .patch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 动作候选与外部启动器用的命令标题表(宿主上报的最新版本)。
    pub fn titles(&self) -> Vec<(String, String)> {
        self.shared
            .titles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 投递一条外部触发的命令;宿主不在线时消息留在队列里。
    pub fn invoke(&self, command: &str, source: &str) {
        let mut queue = self.shared.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.restricted {
            return;
        }
        queue.ctrl.push_back(ToHost::Invoke {
            command: command.to_string(),
            source: source.to_string(),
        });
        drop(queue);
        self.kick();
    }

    /// 停止重拉宿主。返回后监督线程不会再创建新进程,已发布的宿主留给
    /// [`ExtLink::terminate_host`] 终止。与创建/发布共用生命周期锁,
    /// 所以不会出现「刚判定要退出、重拉线程又拉了一个」的窗口。
    pub fn stop_respawn(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        drop(self.shared.lock_lifecycle());
        self.kick();
    }

    /// 终止当前宿主 Job 并等到进程句柄有信号。持有生命周期锁完成收尾:
    /// 监督线程若先拿到宿主,也会在释放锁前完成同样的等待,本函数不会
    /// 在子进程还活着时提前返回。
    pub fn terminate_host(&self) {
        let mut lifecycle = self.shared.lock_lifecycle();
        self.shared.shutdown.store(true, Ordering::Release);
        if let Some(host) = lifecycle.host.take() {
            host.terminate_and_wait();
        }
    }
}

impl Shared {
    fn lock_lifecycle(&self) -> std::sync::MutexGuard<'_, Lifecycle> {
        self.lifecycle.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

/// 监督线程:拉起宿主,读写各自跑;宿主退出就重拉。
fn supervise(
    shared: &Arc<Shared>,
    exe: &Path,
    args: &[String],
    log: Option<&std::path::Path>,
    wake: &Receiver<()>,
) {
    loop {
        // 创建、读线程启动与句柄发布都在生命周期锁内完成:发布前退出请求
        // 只能等这次创建结束,发布后一定能取到句柄终止它。
        let started = {
            let mut lifecycle = shared.lock_lifecycle();
            if shared.is_shutting_down() {
                return;
            }
            let started = match host::spawn(exe, args, log) {
                Ok(started) => started,
                Err(error) => {
                    drop(lifecycle);
                    println!("扩展宿主启动失败: {error}");
                    std::thread::sleep(RESTART);
                    continue;
                }
            };
            let reader_shared = Arc::clone(shared);
            let reader = std::thread::Builder::new()
                .name("ext-host-read".into())
                .spawn(move || read_loop(started.stdout, &reader_shared));
            match reader {
                Ok(reader) => {
                    lifecycle.host = Some(started.wait);
                    (started.stdin, reader)
                }
                Err(error) => {
                    println!("扩展宿主读线程启动失败: {error}");
                    started.wait.terminate_and_wait();
                    drop(lifecycle);
                    std::thread::sleep(RESTART);
                    continue;
                }
            }
        };
        let (stdin, reader) = started;
        write_loop(stdin, shared, wake);
        // 宿主退出或退出请求已到:终止 Job 并等到进程句柄有信号。
        if let Some(host) = shared.lock_lifecycle().host.take() {
            host.terminate_and_wait();
        }
        let _ = reader.join();
        if shared.is_shutting_down() {
            return;
        }
        println!(
            "扩展宿主退出,{} 秒后重拉",
            RESTART.as_millis() as f64 / 1000.0
        );
        std::thread::sleep(RESTART);
    }
}

/// 写线程:每次唤醒把队列里的消息按顺序写出;写失败即返回,交给监督线程重拉。
fn write_loop<W: Write>(mut stdin: W, shared: &Shared, wake: &Receiver<()>) {
    let mut sent_config = 0;
    loop {
        match wake.recv_timeout(Duration::from_millis(250)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if shared.is_shutting_down() {
            return;
        }
        let batch = {
            let mut queue = shared.queue.lock().unwrap_or_else(|p| p.into_inner());
            let mut batch = Vec::new();
            if let Some((generation, message)) = &queue.config
                && *generation > sent_config
            {
                sent_config = *generation;
                batch.push(message.clone());
            }
            batch.extend(queue.ctrl.drain(..));
            batch.extend(queue.context.take());
            batch.extend(queue.candidates.take());
            batch.extend(queue.scene.take());
            batch
        };
        for message in batch {
            let Ok(line) = encode(&message) else {
                continue;
            };
            if writeln!(stdin, "{line}")
                .and_then(|()| stdin.flush())
                .is_err()
            {
                return;
            }
        }
    }
}

/// 读线程:逐行解码宿主消息。补丁与标题直接入槽;服务请求交给处理函数。
fn read_loop<R: std::io::Read>(stdout: R, shared: &Arc<Shared>) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else {
            return;
        };
        match decode::<ToServer>(&line) {
            Ok(ToServer::Patch { seq, patch }) => {
                // 只采纳当前序号、且在超时窗口内回来的补丁;其余是过期结果,丢弃。
                let fresh = {
                    let submitted = shared.submitted.lock().unwrap_or_else(|p| p.into_inner());
                    seq == submitted.0 && submitted.1.elapsed() <= PATCH_TIMEOUT
                };
                if !fresh {
                    continue;
                }
                *shared.patch.lock().unwrap_or_else(|p| p.into_inner()) = Some((seq, patch));
                let callback = shared
                    .on_patch
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(callback) = callback {
                    callback();
                }
            }
            Ok(ToServer::Titles { commands }) => {
                *shared.titles.lock().unwrap_or_else(|p| p.into_inner()) = commands;
            }
            Ok(ToServer::Request {
                id,
                caller,
                service,
                method,
                args,
            }) => {
                let replier = Replier {
                    shared: Arc::clone(shared),
                    id,
                };
                (shared.handler)(
                    id,
                    Request {
                        caller,
                        service,
                        method,
                        args,
                    },
                    replier,
                );
            }
            Err(error) => println!("扩展宿主消息坏行: {error}"),
        }
    }
}

/// 拉起的宿主进程,以及退出时需要的可等待句柄。
///
/// Windows 上宿主在创建时直接进匿名 Job(见 [`host`]):`KILL_ON_JOB_CLOSE`
/// 覆盖服务端崩溃、强杀和漏掉清理的情况;服务端正常退出时先显式终止 Job,
/// 再等待宿主进程句柄,安装器以服务端进程句柄作为完成信号。
#[cfg(windows)]
mod host {
    use std::fs::File;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle, RawHandle};
    use std::path::Path;

    use windows::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    /// 终止 Job 后等待宿主进程句柄的上限。宿主是单进程,退出不会超过这个量级。
    const JOB_WAIT_MS: u32 = 5_000;

    pub(super) struct Started {
        pub(super) stdin: File,
        pub(super) stdout: File,
        pub(super) wait: Wait,
    }

    /// 已发布给生命周期锁的宿主:进程句柄 + Job 句柄。
    pub(super) struct Wait {
        process: OwnedHandle,
        job: OwnedHandle,
    }

    impl Wait {
        /// 终止 Job 里的所有进程并等到宿主进程句柄有信号。Job 句柄随本值
        /// 释放关闭,`KILL_ON_JOB_CLOSE` 再兜底一次。
        pub(super) fn terminate_and_wait(self) {
            unsafe {
                if let Err(error) = TerminateJobObject(HANDLE(self.job.as_raw_handle()), 0) {
                    // 宿主可能已经自行退出;继续等待句柄拿确定结果。
                    println!("终止扩展宿主 Job: {error}");
                }
                let waited = WaitForSingleObject(HANDLE(self.process.as_raw_handle()), JOB_WAIT_MS);
                if waited != WAIT_OBJECT_0 {
                    println!("等待扩展宿主退出: {waited:?}");
                }
            }
        }
    }

    /// 创建宿主并用 `PROC_THREAD_ATTRIBUTE_JOB_LIST` 在进程创建时入 Job:
    /// 子进程的第一条用户指令执行前就已经在内核 Job 里,不存在先跑后绑的窗口。
    /// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 只放行 stdin/stdout/stderr 三个句柄,
    /// 服务端其它可继承句柄不会泄给宿主。
    pub(super) fn spawn(
        exe: &Path,
        args: &[String],
        log: Option<&Path>,
    ) -> Result<Started, String> {
        let job = create_job()?;
        let (stdin_read, stdin_write) = inheritable_pipe()?;
        let (stdout_read, stdout_write) = inheritable_pipe()?;
        // 父进程端留在服务端,不能让子进程继承;子进程端由 CreatePipe 建为可继承。
        set_inherit(&stdin_write, false)?;
        set_inherit(&stdout_read, false)?;
        let stderr = open_stderr(log)?;
        set_inherit(&stderr, true)?;

        let handles = [
            HANDLE(stdin_read.as_raw_handle()),
            HANDLE(stdout_write.as_raw_handle()),
            HANDLE(stderr.as_raw_handle()),
        ];
        let job_value = HANDLE(job.as_raw_handle());
        let attributes = AttributeList::new(2)?;
        unsafe {
            UpdateProcThreadAttribute(
                attributes.pointer,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                Some(&job_value as *const HANDLE as *const core::ffi::c_void),
                size_of::<HANDLE>(),
                None,
                None,
            )
            .map_err(|error| format!("创建扩展宿主时绑定 Job: {error}"))?;
            UpdateProcThreadAttribute(
                attributes.pointer,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr() as *const core::ffi::c_void),
                size_of::<HANDLE>() * handles.len(),
                None,
                None,
            )
            .map_err(|error| format!("限定扩展宿主继承的句柄: {error}"))?;
        }

        let exe_wide = wide(exe);
        let mut command_line = command_line(exe, args);
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        startup.StartupInfo.hStdError = handles[2];
        startup.lpAttributeList = attributes.pointer;
        let mut information = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                PCWSTR(exe_wide.as_ptr()),
                Some(PWSTR(command_line.as_mut_ptr())),
                None,
                None,
                true,
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR::null(),
                &startup as *const STARTUPINFOEXW as *const STARTUPINFOW,
                &mut information,
            )
        }
        .map_err(|error| format!("创建扩展宿主进程 {}: {error}", exe.display()))?;

        // 主线程句柄不参与等待;进程句柄与 Job 句柄交给退出收尾。
        drop(unsafe { OwnedHandle::from_raw_handle(information.hThread.0 as RawHandle) });
        let process = unsafe { OwnedHandle::from_raw_handle(information.hProcess.0 as RawHandle) };
        Ok(Started {
            stdin: unsafe { File::from_raw_handle(stdin_write.into_raw_handle()) },
            stdout: unsafe { File::from_raw_handle(stdout_read.into_raw_handle()) },
            wait: Wait { process, job },
        })
    }

    fn create_job() -> Result<OwnedHandle, String> {
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }
            .map_err(|error| format!("创建扩展宿主 Job 对象: {error}"))?;
        let job = unsafe { OwnedHandle::from_raw_handle(job.0 as RawHandle) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                HANDLE(job.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const core::ffi::c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(|error| format!("设置扩展宿主 Job 回收规则: {error}"))?;
        Ok(job)
    }

    fn inheritable_pipe() -> Result<(OwnedHandle, OwnedHandle), String> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let mut read = HANDLE::default();
        let mut write = HANDLE::default();
        unsafe { CreatePipe(&mut read, &mut write, Some(&attributes), 0) }
            .map_err(|error| format!("创建扩展宿主管道: {error}"))?;
        Ok((
            unsafe { OwnedHandle::from_raw_handle(read.0 as RawHandle) },
            unsafe { OwnedHandle::from_raw_handle(write.0 as RawHandle) },
        ))
    }

    fn set_inherit(handle: &impl AsRawHandle, inherit: bool) -> Result<(), String> {
        let flags = if inherit {
            HANDLE_FLAG_INHERIT
        } else {
            HANDLE_FLAGS(0)
        };
        unsafe {
            SetHandleInformation(HANDLE(handle.as_raw_handle()), HANDLE_FLAG_INHERIT.0, flags)
        }
        .map_err(|error| format!("设置扩展宿主句柄继承: {error}"))
    }

    fn open_stderr(log: Option<&Path>) -> Result<File, String> {
        let Some(path) = log else {
            return std::fs::OpenOptions::new()
                .write(true)
                .open("NUL")
                .map_err(|error| format!("打开空设备: {error}"));
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| format!("打开扩展宿主日志 {}: {error}", path.display()))
    }

    /// 进程创建属性列表的存储。缓冲区跟随 `AttributeList` 生命周期,
    /// `DeleteProcThreadAttributeList` 在释放前调用。
    struct AttributeList {
        _storage: Vec<usize>,
        pointer: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl AttributeList {
        fn new(count: u32) -> Result<Self, String> {
            let mut size = 0usize;
            // 第一次只问所需大小;ERROR_INSUFFICIENT_BUFFER 是预期结果。
            let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &mut size) };
            let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
            let pointer = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast());
            unsafe { InitializeProcThreadAttributeList(Some(pointer), count, None, &mut size) }
                .map_err(|error| format!("初始化进程创建属性: {error}"))?;
            Ok(Self {
                _storage: storage,
                pointer,
            })
        }
    }

    impl Drop for AttributeList {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.pointer) }
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn command_line(exe: &Path, args: &[String]) -> Vec<u16> {
        let mut line = Vec::new();
        quote_into(&mut line, exe.as_os_str());
        for arg in args {
            line.push(u16::from(b' '));
            quote_into(&mut line, std::ffi::OsStr::new(arg));
        }
        line.push(0);
        line
    }

    /// 按 `CreateProcessW` 的引用规则拼一个参数:空白或引号触发整体加引号,
    /// 反斜杠只在引号前与结尾处按 2n+1 / 2n 规则加倍。
    fn quote_into(line: &mut Vec<u16>, arg: &std::ffi::OsStr) {
        const QUOTE: u16 = b'"' as u16;
        const BACKSLASH: u16 = b'\\' as u16;
        let units: Vec<u16> = arg.encode_wide().collect();
        let quoted = units.is_empty()
            || units
                .iter()
                .any(|&unit| unit == u16::from(b' ') || unit == u16::from(b'\t') || unit == QUOTE);
        if quoted {
            line.push(QUOTE);
        }
        let mut backslashes = 0;
        for unit in units {
            if unit == BACKSLASH {
                backslashes += 1;
                continue;
            }
            if unit == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
                line.push(QUOTE);
            } else {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                line.push(unit);
            }
            backslashes = 0;
        }
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
        if quoted {
            line.push(QUOTE);
        }
    }
}

/// 非 Windows 构建只用于单测编译;保持与旧实现相同的 stdio 管道语义。
#[cfg(not(windows))]
mod host {
    use std::path::Path;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    pub(super) struct Started {
        pub(super) stdin: ChildStdin,
        pub(super) stdout: ChildStdout,
        pub(super) wait: Wait,
    }

    pub(super) struct Wait {
        child: Child,
    }

    impl Wait {
        pub(super) fn terminate_and_wait(mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    pub(super) fn spawn(
        exe: &Path,
        args: &[String],
        log: Option<&Path>,
    ) -> Result<Started, String> {
        let stderr = log
            .and_then(|path| {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .ok()
            })
            .map_or_else(Stdio::null, Stdio::from);
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .map_err(|error| format!("创建扩展宿主进程: {error}"))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("扩展宿主缺少标准输入/输出管道".into());
        };
        Ok(Started {
            stdin,
            stdout,
            wait: Wait { child },
        })
    }
}

#[cfg(test)]
mod privacy_tests {
    use super::*;

    #[test]
    fn restricted_input_clears_queued_events_and_blocks_new_dispatch() {
        let link = ExtLink::disconnected();
        let publish = || {
            link.publish_candidates(CandidateState::default());
            link.submit_scene(SceneIn::default());
            link.invoke("test", "test");
        };
        publish();
        assert_eq!(link.scene_seq(), 1);
        link.set_context(Context {
            private: true,
            composing: true,
            editable: true,
        });
        publish();
        assert_eq!(link.scene_seq(), 1);
        let q = link.shared.queue.lock().unwrap();
        assert!(q.scene.is_none() && q.candidates.is_none() && q.ctrl.is_empty());
        assert_eq!(
            q.context,
            Some(ToHost::Context(Context {
                private: true,
                ..Default::default()
            }))
        );
    }
}
