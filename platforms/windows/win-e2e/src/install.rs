//! 在 Windows 上验证安装、覆盖更新及卸载。

use std::ffi::OsString;
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::IsUserAnAdmin;
use windows::Win32::UI::TextServices::{
    CLSID_TF_InputProcessorProfiles, ITfInputProcessorProfiles,
};
use windows::core::{GUID, PWSTR, create_instance, init_sta};

const CLSID: &str = "{8FFECD5B-DBA4-480C-9749-FECDCAA8FA17}";
const CLSID_IME: GUID = GUID::from_u128(0x8ffecd5b_dba4_480c_9749_fecdcaa8fa17);
const GUID_PROFILE: GUID = GUID::from_u128(0x76f58072_ab35_4aa7_ba2d_324f994587db);
const LANGID_ZH_CN: u16 = 0x0804;
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Inno 的卸载项;AppId 与 installer/lueying.iss 必须一致。
const INNO_UNINSTALL_KEY: &str = r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\{5F0C8C3E-9B7A-4E2D-9A6B-2C1D8E4F7A10}_is1";

struct Candidate {
    setup: PathBuf,
    version: String,
    previous: Option<PathBuf>,
}

pub fn run(mut args: impl Iterator<Item = OsString>) {
    let result = (|| {
        let candidate = match args.next() {
            Some(setup) => Some(Candidate {
                setup: std::fs::canonicalize(setup)
                    .map_err(|error| format!("查找待发布安装包：{error}"))?,
                version: args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .ok_or("缺少待发布版本")?,
                previous: args
                    .next()
                    .map(std::fs::canonicalize)
                    .transpose()
                    .map_err(|error| format!("查找上一个版本安装包：{error}"))?,
            }),
            None => None,
        };
        if args.next().is_some() {
            return Err("用法：install [候选安装包 版本 [上一个版本的安装包]]".into());
        }
        real_run(candidate.as_ref())
    })();
    let (passed, report) = match result {
        Ok(body) => (true, format!("# 安装/卸载 E2E\n\nPASS\n\n{body}\n")),
        Err(error) => (false, format!("# 安装/卸载 E2E\n\nFAIL\n\n{error}\n")),
    };
    println!("{report}");
    let saved = std::fs::create_dir_all("target")
        .and_then(|()| std::fs::write("target/install-e2e-report.md", &report));
    if let Err(error) = saved {
        eprintln!("无法保存 E2E 报告: {error}");
        std::process::exit(1);
    }
    if !passed {
        std::process::exit(1);
    }
}

/// 阶段标记:CI 卡住时日志里最后一行就是卡住的位置。
fn phase(text: &str) {
    println!("[install-e2e] {text}");
    let _ = std::io::stdout().flush();
}

/// 安装包和辅助程序共用的阶段跟踪文件;随 artifact 上传。
fn trace_path() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("target/install-e2e-trace.log")
}

/// 跑子进程并限时。超时就杀掉并返回错误,避免整步被 CI 的超时静默终结。
///
/// 输出写文件而不是管道:Windows 会把调用方所有可继承句柄复制给子进程,
/// 被拉起的常驻服务若持有管道写端,父进程就永远读不到 EOF。
fn run_command(name: &str, command: &mut Command, limit: Duration) -> Result<Output, String> {
    phase(&format!("{name}: 启动"));
    let logs = Path::new("target/install-e2e-logs");
    let _ = std::fs::create_dir_all(logs);
    let slug: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let out_path = logs.join(format!("{slug}.out"));
    let err_path = logs.join(format!("{slug}.err"));
    let out = std::fs::File::create(&out_path).map_err(|e| format!("创建{name}输出文件: {e}"))?;
    let err = std::fs::File::create(&err_path).map_err(|e| format!("创建{name}错误文件: {e}"))?;
    command.stdin(Stdio::null()).stdout(out).stderr(err);
    let mut child = command.spawn().map_err(|e| format!("启动{name}: {e}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} 超过 {} 秒未退出", limit.as_secs()));
            }
            Err(error) => return Err(format!("等待{name}: {error}")),
        }
    };
    phase(&format!("{name}: 退出 {:?}", status.code()));
    let stdout = std::fs::read(&out_path).unwrap_or_default();
    let stderr = std::fs::read(&err_path).unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// 安装包与卸载器共用的隔离环境。
fn apply_env(command: &mut Command, local: &Path, appdata: &Path, target: &Path, trace: &Path) {
    command
        .env("LOCALAPPDATA", local)
        .env("APPDATA", appdata)
        .env("LUEYING_INSTALL_DIR", target)
        // 与真实安装/其他 E2E 的常驻服务隔离。
        .env("LUEYING_PIPE_SUFFIX", install_suffix())
        // 测试只验证安装/注册/卸载;候选窗在无桌面 CI 上不启动。
        .env("LUEYING_SERVER_NO_UI", "1")
        .env("LUEYING_INSTALL_TRACE", trace);
}

/// 安装 E2E 的管道后缀。父进程与子进程必须用同一个值才能看到同一根管道。
fn install_suffix() -> String {
    format!("install{}", std::process::id())
}

/// 卸载时要确认已退出的 EXE;顺序与安装器静默流程一致。
const INSTALLED_IMAGES: [&str; 3] = [
    "lueying-server.exe",
    "lueying-ext-host.exe",
    "lueying-settings.exe",
];

/// 等服务端管道出现;重启后第一次启动要读词典与模型,CI 上给 10 秒。
///
/// 管道名字本身可能被同机其它安装/测试占用;打开后核对管道服务进程的
/// 规范化映像,确认是本安装目录的 `lueying-server.exe` 才算就绪,并把
/// 实际端点和 PID 记进阶段日志。
///
/// 返回 `true` 表示服务在测试后缀管道上,`false` 表示在默认管道上。
fn wait_for_install_pipe(
    suffixed: &str,
    default: &str,
    target: &Path,
    limit: Duration,
) -> Option<bool> {
    let expected = target.join("lueying-server.exe").canonicalize().ok()?;
    let deadline = Instant::now() + limit;
    loop {
        for (pipe, use_suffix) in [(suffixed, true), (default, false)] {
            let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe)
            else {
                continue;
            };
            let mut pid = 0u32;
            let queried =
                unsafe { GetNamedPipeServerProcessId(HANDLE(file.as_raw_handle()), &mut pid) };
            let image = queried.ok().and_then(|()| process_image(pid));
            let running = image.as_ref().and_then(|path| path.canonicalize().ok());
            if running.as_ref() == Some(&expected) {
                phase(&format!(
                    "服务管道 {pipe} 已就绪 (pid={pid}, {})",
                    expected.display()
                ));
                return Some(use_suffix);
            }
            phase(&format!(
                "管道 {pipe} 对端不是目标服务 (pid={pid}, 映像={})，继续等待",
                image
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "未知".into())
            ));
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn process_image(pid: u32) -> Option<PathBuf> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let process = unsafe { OwnedHandle::from_raw_handle(process.0 as RawHandle) };
    let mut image = [0u16; 32_768];
    let mut length = image.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            HANDLE(process.as_raw_handle()),
            PROCESS_NAME_WIN32,
            PWSTR(image.as_mut_ptr()),
            &mut length,
        )
    }
    .ok()?;
    Some(PathBuf::from(OsString::from_wide(
        &image[..length as usize],
    )))
}

/// 卸载后仍从本次安装目录运行的三个 EXE。按映像完整路径比对,所以文件
/// 已被 POSIX 语义删除但进程还没退出的情况也能抓到。
fn running_target_processes(target: &Path) -> Result<Vec<String>, String> {
    let target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    let prefix = format!("{}\\", target.to_string_lossy().to_ascii_lowercase());
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|error| format!("枚举进程: {error}"))?;
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot.0 as RawHandle) };
    let snapshot = HANDLE(snapshot.as_raw_handle());
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = Vec::new();
    let mut next = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while next {
        let end = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if INSTALLED_IMAGES
            .iter()
            .any(|image| name.eq_ignore_ascii_case(image))
        {
            let pid = entry.th32ProcessID;
            // 快照与查询之间退出的进程不可能是残留,跳过即可。
            let Some(image) = process_image(pid) else {
                continue;
            };
            let path = image.to_string_lossy().to_ascii_lowercase();
            if path.starts_with(&prefix) {
                found.push(format!("{name} (pid={pid})"));
            }
        }
        next = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    Ok(found)
}

/// 服务日志末尾。uiAccess 服务可能不继承测试的 LOCALAPPDATA,
/// 所以测试目录与当前用户目录都看。
fn install_server_logs(local: &Path) -> String {
    let mut out = String::new();
    let mut paths = vec![local.join("lueying/logs/server.log")];
    if let Some(base) = std::env::var_os("LOCALAPPDATA") {
        paths.push(PathBuf::from(base).join("lueying/logs/server.log"));
    }
    for path in paths {
        match std::fs::read(&path) {
            Ok(bytes) => out.push_str(&format!("\n{}:\n{}", path.display(), tail(&bytes))),
            Err(_) => out.push_str(&format!("\n{}:不存在", path.display())),
        }
    }
    out
}

fn real_run(candidate: Option<&Candidate>) -> Result<String, String> {
    if !unsafe { IsUserAnAdmin() }.as_bool() {
        return Err("当前进程不是管理员，无法验证安装和 TSF 注册".into());
    }
    if reg_query(INNO_UNINSTALL_KEY, None) {
        return Err("当前机器已安装掠影，安装测试需要干净的 Windows 环境".into());
    }
    let trace = trace_path();
    let _ = std::fs::remove_file(&trace);
    phase(&format!("trace={}", trace.display()));
    // 输入法列表查询走 TSF profile 管理器;已是别的套间模式时也能继续查。
    let _apartment = init_sta().ok();
    let bin = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("无父目录")?
        .to_path_buf();
    let root = std::env::temp_dir().join(format!("lueying-install-e2e-{}", std::process::id()));
    let payload = root.join("payload");
    let dist = root.join("dist");
    let local = root.join("local");
    let appdata = root.join("appdata");
    // uiAccess 进程必须从真正的 Program Files 启动。
    let program = if candidate.is_some() {
        PathBuf::from(std::env::var_os("ProgramFiles").ok_or("缺少 ProgramFiles")?)
            .join(format!("lueying-install-e2e-{}", std::process::id()))
    } else {
        root.join("program-files")
    };
    std::fs::create_dir_all(&payload).map_err(|e| format!("创建 payload: {e}"))?;
    std::fs::create_dir_all(&local).map_err(|e| format!("创建 LOCALAPPDATA: {e}"))?;
    std::fs::create_dir_all(&appdata).map_err(|e| format!("创建 APPDATA: {e}"))?;
    std::fs::create_dir_all(&program).map_err(|e| format!("创建 Program Files: {e}"))?;

    let version = env!("CARGO_PKG_VERSION");
    let target = if candidate.is_some() {
        program
    } else {
        program.join("lueying")
    };
    let result = (|| -> Result<String, String> {
        let setup = if let Some(candidate) = candidate {
            candidate
                .previous
                .as_ref()
                .unwrap_or(&candidate.setup)
                .clone()
        } else {
            phase("编译首次安装包");
            stage_payload(&bin, &payload, version)?;
            compile_setup(&payload, version, &dist)?
        };

        let fresh_candidate = candidate.filter(|candidate| candidate.previous.is_none());
        let user_dict = local.join("lueying/user.tsv");
        let user_entry = "p\ttest\t掠影升级测试";
        if fresh_candidate.is_none() {
            std::fs::create_dir_all(local.join("lueying"))
                .and_then(|()| std::fs::write(&user_dict, format!("{user_entry}\n")))
                .map_err(|error| format!("写入升级测试词库：{error}"))?;
        }
        phase("首次安装");
        run_setup(
            "首次安装",
            &setup,
            &target,
            &root.join("install.log"),
            &local,
            &appdata,
            &trace,
        )?;
        phase("首次安装: 完成");
        let inproc64 = format!(r"HKCR\CLSID\{CLSID}\InprocServer32");
        let mut checks = Vec::new();
        if let Some(candidate) = fresh_candidate {
            verify_version(&target, &candidate.version)?;
            checks.extend(verify_installation(&target, &inproc64)?);
            check_installed_typing(&local, &appdata, &target, &trace)?;
            checks.push("首次安装后可输入中文".into());
        } else {
            let config = appdata.join("lueying/config.toml");
            let config_contents = "chinese_punct = false\n";
            std::fs::create_dir_all(config.parent().ok_or("配置路径缺少父目录")?)
                .and_then(|()| std::fs::write(&config, config_contents))
                .map_err(|e| format!("写更新测试配置: {e}"))?;
            let (upgrade, upgrade_setup) = if let Some(candidate) = candidate {
                (candidate.version.as_str(), candidate.setup.clone())
            } else {
                // 冒烟测试用第二个测试包验证版本文件和用户配置。
                let upgrade = "9.9.9";
                std::fs::write(payload.join("version.txt"), format!("{upgrade}\n"))
                    .map_err(|e| format!("写更新包版本: {e}"))?;
                (upgrade, compile_setup(&payload, upgrade, &dist)?)
            };
            run_setup(
                "覆盖更新",
                &upgrade_setup,
                &target,
                &root.join("upgrade.log"),
                &local,
                &appdata,
                &trace,
            )?;
            verify_version(&target, upgrade)?;
            let retained =
                std::fs::read_to_string(&config).map_err(|e| format!("读更新后的配置: {e}"))?;
            if retained != config_contents {
                return Err("覆盖更新改动了用户配置".into());
            }
            checks.extend(verify_installation(&target, &inproc64)?);
            let user = std::fs::read_to_string(&user_dict)
                .map_err(|error| format!("读取覆盖更新后的词库：{error}"))?;
            if !user.lines().any(|line| line == user_entry) {
                return Err("覆盖更新未保留用户词库".into());
            }
            checks.push("已覆盖更新并保留用户配置和词库".into());

            if candidate.is_some() {
                check_installed_typing(&local, &appdata, &target, &trace)?;
                checks.push("覆盖更新后可输入中文".into());
            }
        }

        phase("卸载");
        uninstall(&target, &root, &local, &appdata, &trace)?;
        // 静默流程的契约:三个 EXE 在卸载器返回时已经消失、进程已经退出。
        // TSF DLL 可以留给重启删除,EXE 不允许残留。
        for image in INSTALLED_IMAGES {
            if target.join(image).exists() {
                return Err(format!("卸载后 {image} 仍在,静默流程没有完成删除"));
            }
        }
        let running = running_target_processes(&target)?;
        if !running.is_empty() {
            return Err(format!(
                "卸载后目标目录的进程仍在运行: {}",
                running.join(", ")
            ));
        }
        checks.push("卸载后服务、扩展宿主与设置窗已退出并删除".into());
        phase("等待卸载清理");
        // 卸载器逐文件删除后删目录。TSF DLL 常被 ctfmon 等宿主加载,
        // Inno 的 uninsrestartdelete 会把它排进重启删除队列,目录只能
        // 留到重启;其它任何残留都说明卸载不完整。
        let deadline = Instant::now() + Duration::from_secs(15);
        while target.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let mut reboot_pending = Vec::new();
        if target.exists() {
            let mut leftovers = Vec::new();
            collect_files(&target, &mut leftovers)?;
            let mut unexpected = Vec::new();
            for file in leftovers {
                let name = file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                // Inno 卸载器自己会留下 is-*.tmp 临时文件；不是产品残留。
                if name.starts_with("is-") && name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(&file);
                    if file.exists() {
                        unexpected.push(file.display().to_string());
                    }
                    continue;
                }
                if !is_tsf_dll_leftover(&name) {
                    unexpected.push(file.display().to_string());
                    continue;
                }
                // 宿主已经放开的文件直接删掉;仍被占用的必须确认
                // Inno 已安排重启删除,否则就是卸载器漏删。
                if std::fs::remove_file(&file).is_ok() {
                    continue;
                }
                if !pending_delete(&file, &root.join("uninstall.log")) {
                    return Err(format!(
                        "卸载后 {} 仍在,且没有安排重启删除。重启删除队列现状:\n{}",
                        file.display(),
                        pending_queue_dump()
                    ));
                }
                reboot_pending.push(name);
            }
            if !unexpected.is_empty() {
                return Err(format!(
                    "卸载后目录仍有非 TSF-DLL 残留: {}",
                    unexpected.join(", ")
                ));
            }
            if reboot_pending.is_empty() {
                let _ = std::fs::remove_dir_all(&target);
                if target.exists() {
                    return Err(format!("卸载后目录仍在: {}", target.display()));
                }
            }
        }
        if reg_query(INNO_UNINSTALL_KEY, None) {
            return Err("卸载后卸载项仍在".into());
        }
        if reg_query(RUN_KEY, Some("Lueying")) {
            return Err("卸载后自启动项仍在".into());
        }
        if reg_query(&inproc64, Some("")) {
            return Err("卸载后 TSF CLSID 仍在".into());
        }
        // profile 已注销时查询本身可能失败;只有明确仍启用才算清理失败。
        if profile_enabled().unwrap_or(false) {
            return Err("卸载后「掠影」仍在当前用户输入法列表".into());
        }
        checks.push("注册项与输入法列表已清理".into());
        if !reboot_pending.is_empty() {
            checks.push(format!(
                "TSF DLL 被宿主加载,已安排重启删除: {}",
                reboot_pending.join(", ")
            ));
        }
        Ok(checks.join("\n- "))
    })();

    // 失败时尽力卸载,别把 runner 的注册表/目录留脏。
    if result.is_err() {
        phase("清理: 尝试卸载");
        cleanup_install(&target, &root, &local, &appdata, &trace);
    }
    let logs = Path::new("target/install-e2e-logs");
    let _ = std::fs::create_dir_all(logs);
    for name in ["install.log", "upgrade.log", "uninstall.log"] {
        if root.join(name).is_file() {
            let _ = std::fs::copy(root.join(name), logs.join(name));
        }
    }
    let _ = std::fs::remove_dir_all(&root);
    result.map(|checks| format!("- {checks}\n"))
}

fn verify_installation(target: &Path, inproc64: &str) -> Result<Vec<String>, String> {
    let mut checks = Vec::new();
    for name in [
        "lueying-user.exe",
        "lueying-server.exe",
        "lueying-ext-host.exe",
        "lueying-settings.exe",
        "version.txt",
        "licenses/README.md",
    ] {
        if !target.join(name).exists() {
            return Err(format!("安装目录缺少 {name}"));
        }
        checks.push(format!("文件 {name}"));
    }
    let dll64 = "lueying_tsf.dll";
    if !target.join(dll64).is_file() {
        return Err(format!("安装目录缺少 {dll64}"));
    }
    checks.push(format!("TSF DLL {dll64}"));

    if !reg_query(RUN_KEY, Some("Lueying")) {
        return Err("缺少 HKCU 自启动项".into());
    }
    checks.push("自启动项".into());
    if !reg_query(INNO_UNINSTALL_KEY, None) {
        return Err("缺少 Inno 卸载项".into());
    }
    checks.push("卸载项".into());
    let target_text = target.to_string_lossy().to_ascii_lowercase();
    let value = reg_read(inproc64, Some(""))
        .ok_or_else(|| "缺少 x64 TSF CLSID InprocServer32".to_string())?;
    if !value.to_ascii_lowercase().contains(&target_text) {
        return Err(format!("x64 TSF 注册指向了错误路径: {value}"));
    }
    checks.push("x64 TSF 注册指向安装目录".into());
    // 注册 profile 不等于进入用户输入法列表;辅助程序必须显式启用,
    // 否则装完按 Win+空格 找不到「掠影」。profile 管理器有缓存,短暂重试。
    let mut enabled = false;
    for _ in 0..10 {
        enabled = profile_enabled()?;
        if enabled {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !enabled {
        return Err("安装后「掠影」未加入当前用户输入法列表".into());
    }
    checks.push("已加入当前用户输入法列表".into());

    Ok(checks)
}

fn verify_version(target: &Path, expected: &str) -> Result<(), String> {
    let installed = std::fs::read_to_string(target.join("version.txt"))
        .map_err(|error| format!("读安装版本：{error}"))?;
    if installed.trim() != expected {
        return Err(format!(
            "安装版本应为 {expected}，实际是 {}",
            installed.trim()
        ));
    }
    Ok(())
}

/// 复制构建产物与许可文件。发布目录的 DLL 用原名,由 Inno 在安装时改名。
fn stage_payload(bin: &Path, payload: &Path, version: &str) -> Result<(), String> {
    for name in [
        "lueying-user.exe",
        "lueying-server.exe",
        "lueying-ext-host.exe",
        "lueying-settings.exe",
        "lueying_tsf.dll",
    ] {
        std::fs::copy(bin.join(name), payload.join(name))
            .map_err(|e| format!("复制 {name}: {e}"))?;
    }
    std::fs::write(payload.join("version.txt"), version)
        .map_err(|e| format!("写 version.txt: {e}"))?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let license = root.join("LICENSE");
    std::fs::copy(&license, payload.join("LICENSE")).map_err(|e| format!("复制 LICENSE: {e}"))?;
    let licenses = payload.join("licenses");
    std::fs::create_dir_all(&licenses).map_err(|e| format!("创建 licenses: {e}"))?;
    std::fs::write(licenses.join("README.md"), "第三方许可见此处。\n")
        .map_err(|e| format!("写 licenses/README.md: {e}"))?;
    Ok(())
}

fn compile_setup(payload: &Path, version: &str, out: &Path) -> Result<PathBuf, String> {
    let iscc = iscc_path()?;
    std::fs::create_dir_all(out).map_err(|e| format!("创建 {}: {e}", out.display()))?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../installer/lueying.iss");
    let setup = out.join(format!("lueying-{version}-setup.exe"));
    let _ = std::fs::remove_file(&setup);
    let mut command = Command::new(iscc);
    command
        .arg(format!("/DPayloadDir={}", payload.display()))
        .arg(format!("/DOutDir={}", out.display()))
        .arg(format!("/DVersion={version}"))
        .arg(format!("/DVersionInfo={}", version_info(version)))
        .arg(&script);
    let output = run_command("ISCC", &mut command, Duration::from_secs(180))?;
    if !output.status.success() {
        return Err(format!(
            "ISCC 退出码 {:?}: {}{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if !setup.is_file() {
        return Err(format!("ISCC 没有产出 {}", setup.display()));
    }
    Ok(setup)
}

/// CI 通过 `LUEYING_ISCC` 指定;本地默认 Inno Setup 7 的安装位置。
fn iscc_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("LUEYING_ISCC").map(PathBuf::from) {
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("LUEYING_ISCC 指向的 {} 不存在", path.display()));
    }
    [
        PathBuf::from(r"C:\Program Files\Inno Setup 7\ISCC.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Inno Setup 7\ISCC.exe"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .ok_or_else(|| "找不到 ISCC.exe;安装 Inno Setup 7 或设置 LUEYING_ISCC".to_string())
}

fn version_info(version: &str) -> String {
    let core = version.split('-').next().unwrap_or(version);
    let mut parts = core
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect::<Vec<_>>();
    parts.resize(4, 0);
    format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3])
}

fn run_setup(
    name: &str,
    setup: &Path,
    target: &Path,
    log: &Path,
    local: &Path,
    appdata: &Path,
    trace: &Path,
) -> Result<(), String> {
    let mut command = Command::new(setup);
    command
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/LANG=chinesesimplified",
        ])
        .arg(format!("/DIR={}", target.display()))
        .arg(format!("/LOG={}", log.display()));
    apply_env(&mut command, local, appdata, target, trace);
    let output = run_command(name, &mut command, Duration::from_secs(150))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = std::fs::read(log)
        .map(|bytes| tail(&bytes))
        .unwrap_or_default();
    Err(format!(
        "{name} 退出码 {:?}: {detail}",
        output.status.code()
    ))
}

fn uninstall(
    target: &Path,
    root: &Path,
    local: &Path,
    appdata: &Path,
    trace: &Path,
) -> Result<(), String> {
    let uninstaller = target.join("unins000.exe");
    if !uninstaller.is_file() {
        return Err("安装目录缺少 unins000.exe".into());
    }
    let log = root.join("uninstall.log");
    let mut command = Command::new(&uninstaller);
    command
        .arg("/VERYSILENT")
        .arg("/SUPPRESSMSGBOXES")
        .arg("/NORESTART")
        .arg(format!("/LOG={}", log.display()));
    apply_env(&mut command, local, appdata, target, trace);
    let output = run_command("卸载器", &mut command, Duration::from_secs(120))?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = std::fs::read(&log)
            .map(|bytes| tail(&bytes))
            .unwrap_or_default();
        Err(format!("卸载器退出码 {:?}: {detail}", output.status.code()))
    }
}

fn check_installed_typing(
    local: &Path,
    appdata: &Path,
    target: &Path,
    trace: &Path,
) -> Result<(), String> {
    let root = target.join("v1");
    let generation = std::fs::read_dir(&root)
        .map_err(|e| format!("无法读取 V1 发布目录: {e}"))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let n = name.to_str()?.parse::<u64>().ok()?;
            (n > 0
                && name == std::ffi::OsStr::new(&n.to_string())
                && entry.file_type().ok()?.is_dir())
            .then_some(n)
        })
        .max()
        .ok_or("安装包缺少 V1 发布代")?;
    for name in ["manifest.json", "base.lyb", "language.lym"] {
        if !root.join(generation.to_string()).join(name).is_file() {
            return Err(format!("V1 发布代 {generation} 缺少 {name}"));
        }
    }
    // 正常使用时 TSF 在第一次按键时懒拉起服务；这里先走安装器的同一路径，
    // 否则测试在按键前等管道会一直等到超时。uiAccess 必须经 ShellExecuteEx。
    let mut helper = Command::new(target.join("lueying-user.exe"));
    helper.arg("--start-server");
    apply_env(&mut helper, local, appdata, target, trace);
    let started = helper
        .output()
        .map_err(|error| format!("启动已安装服务：{error}"))?;
    if !started.status.success() {
        return Err(format!(
            "启动已安装服务失败：{}",
            String::from_utf8_lossy(&started.stderr).trim()
        ));
    }

    // uiAccess 进程可能由 AppInfo/Shell 拉起,不继承测试的 LUEYING_PIPE_SUFFIX,
    // 于是服务落在默认管道上。等两根管道里的任意一根,再让被测进程用同一根。
    let suffixed_pipe = lueying_protocol::pipe_name_for_suffix(&install_suffix());
    let default_pipe = lueying_protocol::pipe_name_for_suffix("");
    let Some(use_suffix) = wait_for_install_pipe(
        &suffixed_pipe,
        &default_pipe,
        target,
        Duration::from_secs(10),
    ) else {
        return Err(format!(
            "已安装的输入法服务没有启动(等待 {suffixed_pipe} / {default_pipe}){}",
            install_server_logs(local)
        ));
    };

    let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
    command
        .arg("installed-typing")
        .env("LUEYING_TSF_LOG", trace);
    apply_env(&mut command, local, appdata, target, trace);
    if !use_suffix {
        // TSF DLL 在被测进程里连同一根管道;服务在默认管道时不能给客户端后缀。
        command.env_remove("LUEYING_PIPE_SUFFIX");
    }
    let output = run_command("已安装输入法打字", &mut command, Duration::from_secs(30))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "已安装输入法打字失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn cleanup_install(target: &Path, root: &Path, local: &Path, appdata: &Path, trace: &Path) {
    if target.join("unins000.exe").is_file() {
        let _ = uninstall(target, root, local, appdata, trace);
    }
    let _ = std::fs::remove_dir_all(target);
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(800);
    String::from_utf8_lossy(&bytes[start..]).trim().to_string()
}

/// 递归列出目录下的文件;目录本身不作为残留,空目录可以整体删除。
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("读取 {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取 {}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("查看 {}: {e}", path.display()))?;
        if kind.is_dir() {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// 卸载时允许因宿主仍加载而留到重启的 TSF 组件:稳定名本体、升级时
fn is_tsf_dll_leftover(name: &str) -> bool {
    name.eq_ignore_ascii_case("lueying_tsf.dll")
}

/// 文件是否已排进 Windows 的重启删除队列。Inno 对 `uninsrestartdelete`
/// 文件调用 MoveFileEx(MOVEFILE_DELAY_UNTIL_REBOOT);队列过长时系统会
/// 溢出到 `PendingFileRenameOperations2`,两处都要查。卸载日志里的
/// 「Will delete on restart」是同一动作的兜底证据。
fn pending_delete(path: &Path, uninstall_log: &Path) -> bool {
    let needle = path.to_string_lossy().to_ascii_lowercase();
    // 重启删除队列存的是长名,而安装目录可能以 8.3 短名(RUNNER~1)给出;
    // 展开成长名再比一次。卸载日志用的是安装时的写法,仍按原样比。
    let long = std::fs::canonicalize(path)
        .map(|path| {
            path.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_ascii_lowercase()
        })
        .unwrap_or_else(|_| needle.clone());
    [
        "PendingFileRenameOperations",
        "PendingFileRenameOperations2",
    ]
    .iter()
    .any(|value| registry_value_contains(value, &needle) || registry_value_contains(value, &long))
        || log_schedules_delete(uninstall_log, &needle)
}

fn registry_value_contains(value: &str, needle: &str) -> bool {
    reg_query_value(value).is_some_and(|text| text.to_ascii_lowercase().contains(needle))
}

/// 读重启删除队列的原始输出;失败诊断用,读不到就注明。
fn reg_query_value(value: &str) -> Option<String> {
    let mut command = Command::new("reg");
    command.args([
        "query",
        r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager",
        "/v",
        value,
    ]);
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 断言失败时把两个队列值都打出来:路径形式(短名/长名/`\??\` 前缀)与
/// 队列是否被后续写入覆盖,只有原文能分辨。
fn pending_queue_dump() -> String {
    let mut text = String::new();
    for value in [
        "PendingFileRenameOperations",
        "PendingFileRenameOperations2",
    ] {
        text.push_str(&format!(
            "--- {value} ---\n{}\n",
            reg_query_value(value).unwrap_or_else(|| "(读不到)".into())
        ));
    }
    text
}

fn log_schedules_delete(log: &Path, needle: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(log) else {
        return false;
    };
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some((_, rest)) = line.split_once("Deleting file: ") else {
            continue;
        };
        if rest.trim().to_ascii_lowercase() != needle {
            continue;
        }
        if lines
            .next()
            .is_some_and(|next| next.contains("Will delete on restart"))
        {
            return true;
        }
    }
    false
}

/// TSF profile 是否在当前用户的输入法列表里。profile 管理器在 CI 会话里
/// 可能一直不返回,限时查询,别把 E2E 拖住。
fn profile_enabled() -> Result<bool, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(profile_enabled_blocking());
    });
    rx.recv_timeout(Duration::from_secs(3))
        .map_err(|_| "查询输入法列表超过 3 秒".to_string())?
}

fn profile_enabled_blocking() -> Result<bool, String> {
    let _apartment = init_sta().map_err(|e| format!("初始化 TSF 查询线程的 COM: {e}"))?;
    let profiles: ITfInputProcessorProfiles = create_instance(&CLSID_TF_InputProcessorProfiles)
        .map_err(|e| format!("打开 TSF profile 管理器: {e}"))?;
    let enabled =
        unsafe { profiles.IsEnabledLanguageProfile(&CLSID_IME, LANGID_ZH_CN, &GUID_PROFILE) }
            .map_err(|e| format!("查询当前用户输入法列表: {e}"))?;
    Ok(enabled.as_bool())
}

/// `reg query` 是否成功;空值名用 `/ve` 查默认值。
fn reg_query(key: &str, value: Option<&str>) -> bool {
    reg_read(key, value).is_some()
}

fn reg_read(key: &str, value: Option<&str>) -> Option<String> {
    let mut command = Command::new("reg");
    command.args(["query", key]);
    match value {
        Some("") => {
            command.arg("/ve");
        }
        Some(name) => {
            command.args(["/v", name]);
        }
        None => {}
    }
    let output = run_command("reg query", &mut command, Duration::from_secs(15)).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
