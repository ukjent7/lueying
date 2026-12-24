//! 卸载/更新前的静默流程:先封住安装目录里可执行文件的打开入口,等目标
//! 进程真正退出,再用同一批句柄提交删除。
//!
//! 只接受「文件明确不存在」作为已卸载;其它打开失败都在删除前报错。
//! 管道与进程清理尽量都走可验证的路径:管道对端要核对规范化映像,
//! 强停要等进程句柄有信号,超时/枚举/权限错误向上返回。
//!
//! 纯逻辑(管道候选、顺序、回滚状态机)与 Windows 调用分开,Linux 单测覆盖。

/// 卸载顺序:先服务端,再扩展宿主,最后设置窗。服务端退出会带走它拉起的
/// 扩展宿主 Job;设置窗不依赖前两者,但放在最后让日志更容易读。
pub(crate) const INSTALLED_IMAGES: [&str; 3] = [
    "lueying-server.exe",
    "lueying-ext-host.exe",
    "lueying-settings.exe",
];

/// 管道候选:当前环境的管道优先,默认管道兜底;同名只试一次。
///
/// 安装 E2E 给卸载器设了 `LUEYING_PIPE_SUFFIX`,而 uiAccess 服务可能经
/// Shell/AppInfo 起在默认管道;两个名字都要试,否则会静默跳过退服请求。
pub(crate) fn pipe_candidates(current: &str, default: &str) -> Vec<String> {
    let mut candidates = Vec::with_capacity(2);
    for name in [current, default] {
        if !candidates.iter().any(|seen| seen == name) {
            candidates.push(name.to_string());
        }
    }
    candidates
}

/// 已提交删除标记的句柄顺序;失败时按相反顺序撤销。
#[derive(Default)]
pub(crate) struct DispositionMarks {
    marked: Vec<usize>,
}

impl DispositionMarks {
    pub(crate) fn mark(&mut self, index: usize) {
        self.marked.push(index);
    }

    /// 后标记的先撤销(逆序),让回滚与提交对称。
    pub(crate) fn rollback(&self) -> impl Iterator<Item = usize> + '_ {
        self.marked.iter().rev().copied()
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::mem::size_of;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND,
        ERROR_SHARING_VIOLATION, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_DO_NOT_DELETE, FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK,
        FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX,
        FILE_DISPOSITION_INFO_EX_FLAGS, FILE_READ_ATTRIBUTES, FILE_SHARE_MODE,
        FileDispositionInfoEx, OPEN_EXISTING, SetFileInformationByHandle,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows::core::PWSTR;

    use lueying_protocol::{Request, client, pipe_name_v6, pipe_name_v6_for_suffix};

    use super::{DispositionMarks, INSTALLED_IMAGES, pipe_candidates};

    /// 正常退服的等待上限:服务端要先落盘词库、终止扩展宿主 Job 并写回应答。
    const SHUTDOWN_WAIT_MS: u32 = 10_000;
    /// 强停后的退出等待上限;TerminateProcess 异步完成,必须等到句柄有信号。
    const TERMINATE_WAIT_MS: u32 = 5_000;
    /// 文件占用与安装 E2E 的就绪检查用同一轮询间隔。
    const FILE_RELEASE_POLL: Duration = Duration::from_millis(100);

    /// 卸载前入口:独占打开三个可执行文件,停止进程,提交删除并确认路径消失。
    ///
    /// 打开分两轮:先封住当前没被占用的 EXE,再停进程,最后封住仍在运行的
    /// 那几个。已加载的映像以读权限占着文件,共享模式 0 在第一轮必然被拒
    /// (`ERROR_SHARING_VIOLATION`),那不是错误;停进程后重开即可。已封住的
    /// 文件在停进程期间也没人能再拉起。
    pub(crate) fn quiesce(dir: &Path) -> Result<(), String> {
        let mut files = Vec::with_capacity(INSTALLED_IMAGES.len());
        let mut deferred = Vec::new();
        for image in INSTALLED_IMAGES {
            let path = dir.join(image);
            match open_exclusive(&path)? {
                Opened::Held(handle) => files.push(Exclusive { path, handle }),
                Opened::Missing => {
                    crate::imp::trace(&format!("quiesce: {} 已不存在", path.display()));
                }
                Opened::Busy => deferred.push(path),
            }
        }
        stop_installed_processes(dir)?;
        let deadline = Instant::now() + Duration::from_millis(u64::from(TERMINATE_WAIT_MS));
        for path in deferred {
            match wait_for_exclusive(&path, deadline)? {
                Some(handle) => files.push(Exclusive { path, handle }),
                // 停进程期间文件自己消失(或目标已被别处删掉):同样算已缺席。
                None => {
                    crate::imp::trace(&format!("quiesce: {} 在停进程后已不存在", path.display()))
                }
            }
        }
        mark_for_delete(&files)?;
        // POSIX 语义下标记成功即从目录里移除名字,关句柄释放内容。
        // 名字已经消失,这里再确认一次三个路径都不在了。
        drop(files);
        let mut remaining = Vec::new();
        for image in INSTALLED_IMAGES {
            let path = dir.join(image);
            if path.exists() {
                remaining.push(path.display().to_string());
            }
        }
        if !remaining.is_empty() {
            return Err(format!("标记删除后仍存在: {}", remaining.join(", ")));
        }
        Ok(())
    }

    /// 更新前置:只停进程、不碰文件,复用与卸载相同的双管道与验证逻辑。
    pub(crate) fn stop_installed_processes(dir: &Path) -> Result<(), String> {
        let server = dir.join(INSTALLED_IMAGES[0]);
        if server.exists()
            && let Err(error) = request_update_shutdown(&server)
        {
            // 退服请求是尽力而为;枚举强停是最终判定,错误留在 trace。
            crate::imp::trace(&format!("请求服务退出失败: {error}"));
        }
        for image in INSTALLED_IMAGES {
            terminate_installed(dir, image)?;
        }
        Ok(())
    }

    struct Exclusive {
        path: PathBuf,
        handle: OwnedHandle,
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// 独占打开的结果。`Busy` 是运行中的映像占着文件,停进程后可以重开。
    enum Opened {
        Held(OwnedHandle),
        Missing,
        Busy,
    }

    /// `DELETE | FILE_READ_ATTRIBUTES` + 共享模式 0:持有期间其它进程不能再
    /// 以执行方式打开这些文件。只把「文件不存在」当作已缺席。
    fn open_exclusive(path: &Path) -> Result<Opened, String> {
        let name = wide(path);
        let access = DELETE.0 | FILE_READ_ATTRIBUTES.0;
        match unsafe {
            CreateFileW(
                windows::core::PCWSTR(name.as_ptr()),
                access,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        } {
            Ok(handle) => Ok(Opened::Held(unsafe {
                OwnedHandle::from_raw_handle(handle.0 as RawHandle)
            })),
            Err(error) => match WIN32_ERROR::from_error(&error) {
                Some(code) if code == ERROR_FILE_NOT_FOUND || code == ERROR_PATH_NOT_FOUND => {
                    Ok(Opened::Missing)
                }
                // 映像已映射:加载器持有读权限句柄,共享模式 0 打开被拒。
                Some(code) if code == ERROR_SHARING_VIOLATION || code == ERROR_LOCK_VIOLATION => {
                    Ok(Opened::Busy)
                }
                _ => Err(format!("独占打开 {}: {error}", path.display())),
            },
        }
    }

    fn wait_for_exclusive(path: &Path, deadline: Instant) -> Result<Option<OwnedHandle>, String> {
        // 进程已退出时，扫描器等仍可能短暂持有文件。只重试共享/锁冲突。
        loop {
            match open_exclusive(path)? {
                Opened::Held(handle) => return Ok(Some(handle)),
                Opened::Missing => return Ok(None),
                Opened::Busy => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!("停进程后 {} 仍被占用,放弃删除", path.display()));
            }
            std::thread::sleep(FILE_RELEASE_POLL.min(remaining));
        }
    }

    /// 依次尝试当前后缀管道与默认管道;核对管道服务进程的规范化映像后才发
    /// `Shutdown`,并等待该进程句柄退出。端点、PID、映像与等待结果都写 trace。
    fn request_update_shutdown(target: &Path) -> Result<(), String> {
        let expected = match target.canonicalize() {
            Ok(path) => path,
            // 没有服务文件就没有可退的服务;让调用方继续枚举进程。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("定位 {}: {error}", target.display())),
        };
        for name in pipe_candidates(&pipe_name_v6(), &pipe_name_v6_for_suffix("")) {
            let pipe = match client::open_pipe(&name) {
                Ok(pipe) => pipe,
                Err(error) => {
                    crate::imp::trace(&format!("退服: 管道 {name} 不可用: {error}"));
                    continue;
                }
            };
            let mut pid = 0u32;
            if let Err(error) =
                unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }
            {
                crate::imp::trace(&format!("退服: 管道 {name} 取服务端 PID: {error}"));
                continue;
            }
            let process = match unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            } {
                Ok(process) => unsafe { OwnedHandle::from_raw_handle(process.0 as RawHandle) },
                Err(error) => {
                    crate::imp::trace(&format!("退服: 打开管道服务端 pid={pid}: {error}"));
                    continue;
                }
            };
            let image = match process_image(HANDLE(process.as_raw_handle()))
                .and_then(|path| path.canonicalize().map_err(|error| error.to_string()))
            {
                Ok(image) => image,
                Err(error) => {
                    crate::imp::trace(&format!("退服: 查询管道服务端 pid={pid} 映像: {error}"));
                    continue;
                }
            };
            if image != expected {
                crate::imp::trace(&format!(
                    "退服: 管道 {name} 对端 pid={pid} 映像={} 不是目标服务",
                    image.display()
                ));
                continue;
            }
            // Even a verified server cannot authorize a helper outside its installation.
            // Bound both blocking exchanges; enumeration below still checks the full image.
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .spawn(move || {
                    let result = client::Client::hello(
                        pipe,
                        "lueying-user.exe",
                        Request::Shutdown.required_capabilities(),
                    )
                    .and_then(|mut c| c.dispatch(Request::Shutdown));
                    let _ = tx.send(result);
                })
                .map_err(|e| e.to_string())?;
            match rx.recv_timeout(Duration::from_millis(SHUTDOWN_WAIT_MS.into())) {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    crate::imp::trace(&format!("退服: 管道 {name} pid={pid} 未确认: {error}"));
                    continue;
                }
                Err(error) => return Err(format!("退服: pid={pid} 等待回执失败: {error}")),
            }
            crate::imp::trace(&format!(
                "退服: 已请求 {name} 退出 (pid={pid}, {})",
                image.display()
            ));
            let waited =
                unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), SHUTDOWN_WAIT_MS) };
            crate::imp::trace(&format!("退服: pid={pid} 等待结果 {waited:?}"));
            return Ok(());
        }
        Ok(())
    }

    fn process_image(process: HANDLE) -> Result<PathBuf, String> {
        let mut image = [0u16; 32_768];
        let mut length = image.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(image.as_mut_ptr()),
                &mut length,
            )
        }
        .map_err(|error| format!("查询进程映像: {error}"))?;
        Ok(PathBuf::from(OsString::from_wide(
            &image[..length as usize],
        )))
    }

    /// 枚举指定映像的进程:先用查询权限核对规范化映像,再单独申请终止与
    /// 同步权限。目标在枚举途中退出按已退出处理,权限/超时/枚举错误返回。
    fn terminate_installed(dir: &Path, image: &str) -> Result<(), String> {
        let path = dir.join(image);
        let expected = match path.canonicalize() {
            Ok(path) => path,
            // 文件已经不在了:没有可停的目标,把「明确不存在」当作已退出。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::imp::trace(&format!("强停: {} 已不存在", path.display()));
                return Ok(());
            }
            Err(error) => return Err(format!("定位 {}: {error}", path.display())),
        };
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map_err(|error| format!("枚举进程: {error}"))?;
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot.0 as RawHandle) };
        let snapshot_handle = HANDLE(snapshot.as_raw_handle());
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Process32FirstW(snapshot_handle, &mut entry) }.is_ok();
        while found {
            let end = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            let pid = entry.th32ProcessID;
            if name.eq_ignore_ascii_case(image) {
                terminate_matching(pid, &name, &expected)?;
            }
            found = unsafe { Process32NextW(snapshot_handle, &mut entry) }.is_ok();
        }
        Ok(())
    }

    fn terminate_matching(pid: u32, name: &str, expected: &Path) -> Result<(), String> {
        let query = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(process) => unsafe { OwnedHandle::from_raw_handle(process.0 as RawHandle) },
            Err(error) if gone(&error) => {
                crate::imp::trace(&format!("强停: {name} (pid={pid}) 已退出"));
                return Ok(());
            }
            Err(error) => return Err(format!("打开进程 {name} ({pid}) 查询映像: {error}")),
        };
        let running = process_image(HANDLE(query.as_raw_handle()))
            .map_err(|error| format!("查询 {name} ({pid}) 的映像: {error}"))?;
        drop(query);
        // 映像文件已经不在(旧版本被覆盖后仍在运行):没法与目标比对,
        // 按「不是本次安装的目标」跳过,不把无关进程算成卸载失败。
        let Ok(running) = running.canonicalize() else {
            crate::imp::trace(&format!(
                "强停: {} (pid={pid}) 的映像文件已不在,跳过",
                running.display()
            ));
            return Ok(());
        };
        if running != expected {
            return Ok(());
        }
        let process =
            match unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) } {
                Ok(process) => unsafe { OwnedHandle::from_raw_handle(process.0 as RawHandle) },
                Err(error) if gone(&error) => {
                    crate::imp::trace(&format!("强停: {name} (pid={pid}) 在打开前已退出"));
                    return Ok(());
                }
                Err(error) => return Err(format!("打开进程 {name} ({pid}) 终止权限: {error}")),
            };
        let handle = HANDLE(process.as_raw_handle());
        crate::imp::trace(&format!("强停: 终止 {} (pid={pid})", running.display()));
        if let Err(error) = unsafe { TerminateProcess(handle, 0) } {
            // 目标可能刚好自己退出:已结束的进程再 TerminateProcess 会报错,
            // 以句柄有信号为准,别把正常退出当成失败。
            if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
                return Ok(());
            }
            return Err(format!("终止 {name} ({pid}): {error}"));
        }
        match unsafe { WaitForSingleObject(handle, TERMINATE_WAIT_MS) } {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => Err(format!(
                "等待 {name} ({pid}) 退出超过 {TERMINATE_WAIT_MS} ms"
            )),
            WAIT_FAILED => Err(format!(
                "等待 {name} ({pid}) 退出失败: {}",
                WIN32_ERROR::from_thread()
            )),
            other => Err(format!("等待 {name} ({pid}) 退出返回 {other:?}")),
        }
    }

    /// 进程在枚举与打开之间消失:ERROR_INVALID_PARAMETER 即没有这个 PID。
    fn gone(error: &windows::core::Error) -> bool {
        WIN32_ERROR::from_error(error) == Some(ERROR_INVALID_PARAMETER)
    }

    fn mark_for_delete(files: &[Exclusive]) -> Result<(), String> {
        let mut marks = DispositionMarks::default();
        for (index, file) in files.iter().enumerate() {
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
                    FILE_DISPOSITION_FLAG_DELETE.0
                        | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0
                        | FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK.0,
                ),
            };
            if let Err(error) = set_disposition(&file.handle, &info) {
                let rollback = rollback_deletes(files, &marks);
                return Err(format!(
                    "标记删除 {}: {error}{rollback}",
                    file.path.display()
                ));
            }
            marks.mark(index);
            crate::imp::trace(&format!("quiesce: 已标记删除 {}", file.path.display()));
        }
        Ok(())
    }

    /// 撤销已经提交的删除标记;仍持有句柄,回滚发生在关闭之前。
    fn rollback_deletes(files: &[Exclusive], marks: &DispositionMarks) -> String {
        let mut failures = Vec::new();
        for index in marks.rollback() {
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DO_NOT_DELETE,
            };
            if let Err(error) = set_disposition(&files[index].handle, &info) {
                failures.push(format!("{}: {error}", files[index].path.display()));
            }
        }
        if failures.is_empty() {
            String::new()
        } else {
            format!("; 撤销删除标记失败: {}", failures.join(", "))
        }
    }

    fn set_disposition(
        handle: &OwnedHandle,
        info: &FILE_DISPOSITION_INFO_EX,
    ) -> windows::core::Result<()> {
        unsafe {
            SetFileInformationByHandle(
                HANDLE(handle.as_raw_handle()),
                FileDispositionInfoEx,
                info as *const FILE_DISPOSITION_INFO_EX as *const core::ffi::c_void,
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            )
        }
    }
}

#[cfg(windows)]
pub(crate) use windows::{quiesce, stop_installed_processes};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_candidates_try_current_then_default_once() {
        assert_eq!(
            pipe_candidates(r"\\.\pipe\a.t1", r"\\.\pipe\a"),
            vec![r"\\.\pipe\a.t1", r"\\.\pipe\a"]
        );
        // 默认环境没有后缀时两个名字相同,只尝试一次。
        assert_eq!(
            pipe_candidates(r"\\.\pipe\a", r"\\.\pipe\a"),
            vec![r"\\.\pipe\a"]
        );
    }

    #[test]
    fn install_images_stop_server_before_children() {
        assert_eq!(INSTALLED_IMAGES[0], "lueying-server.exe");
        assert_eq!(INSTALLED_IMAGES[1], "lueying-ext-host.exe");
        assert_eq!(INSTALLED_IMAGES[2], "lueying-settings.exe");
    }

    #[test]
    fn rollback_unwinds_in_reverse_mark_order() {
        let mut marks = DispositionMarks::default();
        marks.mark(0);
        marks.mark(2);
        marks.mark(5);
        assert_eq!(marks.rollback().collect::<Vec<_>>(), vec![5, 2, 0]);
        // 回滚可重复读取,不会消耗状态。
        assert_eq!(marks.rollback().collect::<Vec<_>>(), vec![5, 2, 0]);
    }
}
