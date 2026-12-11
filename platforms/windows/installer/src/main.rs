//! 当前用户辅助程序。机器级安装(复制文件、注册 TSF、卸载项)由 Inno Setup
//! 完成;uiAccess 本体的机器级签名由本程序的提权路径(`--sign-server`)完成。
//! 这里还处理必须落在发起安装的用户名下的状态:输入法列表、自启动项,
//! 以及卸载前停止常驻服务。
//!
//! 安装包提权调用 `--sign-server`，以原用户身份调用 `--install`。
//! 程序没有控制台输出,失败信息写入 `LUEYING_INSTALL_TRACE`。

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, test))]
mod status;

fn main() {
    #[cfg(windows)]
    imp::run();
    #[cfg(not(windows))]
    println!("lueying-user 仅支持 Windows");
}

#[cfg(windows)]
mod imp {
    use std::io::Write;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use lueying_protocol::{Request, pipe_name};
    use windows::Win32::Foundation::{FreeLibrary, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    use windows::Win32::System::Threading::{
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        QueryFullProcessImageNameW, WaitForSingleObject,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
    use windows::Win32::UI::TextServices::{
        CLSID_TF_InputProcessorProfiles, ITfInputProcessorProfileMgr, ITfInputProcessorProfiles,
        TF_IPPMF_DISABLEPROFILE, TF_IPPMF_FORSESSION, TF_PROFILETYPE_INPUTPROCESSOR,
    };
    use windows::core::{GUID, Interface, PCSTR, PWSTR, create_instance, init_sta, w};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "Lueying";
    const CLSID_IME: GUID = GUID::from_u128(0x8ffecd5b_dba4_480c_9749_fecdcaa8fa17);
    const GUID_PROFILE: GUID = GUID::from_u128(0x76f58072_ab35_4aa7_ba2d_324f994587db);
    const LANGID_ZH_CN: u16 = 0x0804;
    /// `InstallLayoutOrTip` 的字符串格式:
    /// `<LANGID>:<TIP CLSID><PROFILE GUID>`。
    const PROFILE_ID: &str =
        "0804:{8FFECD5B-DBA4-480C-9749-FECDCAA8FA17}{76F58072-AB35-4AA7-BA2D-324F994587DB}";
    const PROCESS_EXIT_WAIT_MS: u32 = 800;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// 自签名代码签名证书主题，用于签名及卸载清理。
    const CERT_SUBJECT: &str = "CN=lueying dev";

    /// 安装包与更新器都看不到控制台输出;设置 `LUEYING_INSTALL_TRACE` 后把
    /// 阶段追加到该文件,CI 卡住时仍能定位。
    fn trace(text: &str) {
        let Some(path) = std::env::var_os("LUEYING_INSTALL_TRACE") else {
            return;
        };
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{text}");
        }
    }

    pub(super) fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some("--install") => {
                if let Err(error) = install() {
                    trace(&format!("install: 失败: {error}"));
                    std::process::exit(1);
                }
            }
            Some("--sign-server") => {
                if let Err(error) = sign_server() {
                    trace(&format!("sign_server: 失败: {error}"));
                    std::process::exit(1);
                }
                trace("sign_server: done");
            }
            Some("--uninstall") => {
                uninstall(args.get(1).is_some_and(|flag| flag == "--dev-signing"))
            }
            Some("--prepare-update") => {
                let result = args
                    .get(1)
                    .ok_or("缺少待更新的服务路径".to_string())
                    .and_then(|target| {
                        let target = Path::new(target);
                        let dir = target.parent().ok_or("服务路径缺少父目录")?;
                        // 先请求正常退出；仍占用安装目录的进程按路径强制停掉。
                        stop_installed_processes(dir)
                    });
                if let Err(error) = result {
                    trace(&format!("prepare_update: {error}"));
                    std::process::exit(1);
                }
            }
            Some("--start-server") => {
                // ShellExecuteEx 是 uiAccess 程序的正常拉起路径；普通过滤令牌
                // 直接 CreateProcess 会被 740 拒绝。
                let result = app_dir().and_then(|dir| {
                    lueying_protocol::spawn_detached(&dir.join("lueying-server.exe"), Some(&dir))
                });
                if let Err(error) = &result {
                    trace(&format!("start_server: 失败: {error}"));
                }
                let code = crate::status::start_server_exit_code(&result);
                if code != 0 {
                    std::process::exit(code);
                }
                trace("start_server: done");
            }
            _ => {
                trace(&format!("helper: 未知参数 {args:?}"));
                std::process::exit(2);
            }
        }
    }

    /// 当前用户状态。输入法列表加入失败不算安装失败:系统可能还没装中文语言,
    /// 提示由设置窗负责;自启动写不进去才返回错误。
    fn install() -> Result<(), String> {
        let target = app_dir()?;
        trace(&format!("install: {}", target.display()));
        let listed = set_profile_enabled(true).is_ok();
        trace(&format!("install: profile listed={listed}"));
        set_run_key(&target.join("lueying-server.exe"))?;
        // 扩展不再由安装器自动复制:设置窗的「官方扩展」按需安装并走同意流程。
        // 不在这里拉起服务:本程序可能随安装器提权运行,拉起来的服务会带管理员
        // 令牌,普通应用里的 TSF 查不到它的映像名,按假服务拒连,所有键直通。
        // 服务由 TSF 在激活/首次按键时按宿主自己的权限拉起。
        trace("install: done");
        Ok(())
    }

    fn uninstall(dev_signing: bool) {
        if let Err(error) = app_dir().and_then(|target| stop_installed_processes(&target)) {
            trace(&format!("uninstall: 停止安装目录内的进程失败: {error}"));
        }
        trace("uninstall: profile");
        let _ = set_profile_enabled(false);
        trace("uninstall: registry");
        if let Ok(key) = windows_registry::CURRENT_USER
            .options()
            .write()
            .open(RUN_KEY)
        {
            let _ = key.remove_value(RUN_VALUE);
        }
        if dev_signing {
            trace("uninstall: cert");
            remove_code_sign_cert();
        }
        trace("uninstall: done");
    }

    fn app_dir() -> Result<PathBuf, String> {
        std::env::current_exe()
            .map_err(|e| format!("定位程序目录: {e}"))?
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "程序路径异常".into())
    }

    /// 把已注册的 TSF profile 加进/移出当前用户的输入法列表。
    ///
    /// profile 管理器在无桌面/CI 会话里可能一直不返回;这不是安装的硬前提,
    /// 放到独立线程里限时等待,超时就当失败继续,别把安装器拖住。
    fn set_profile_enabled(enabled: bool) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(set_profile_enabled_blocking(enabled));
        });
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .map_err(|_| "输入法列表操作超过 3 秒".to_string())?
    }

    fn set_profile_enabled_blocking(enabled: bool) -> Result<(), String> {
        let _apartment = init_sta().ok();
        let result = (|| -> windows::core::Result<()> {
            let profiles: ITfInputProcessorProfiles =
                create_instance(&CLSID_TF_InputProcessorProfiles)?;
            if enabled {
                unsafe {
                    profiles.EnableLanguageProfile(
                        &CLSID_IME,
                        LANGID_ZH_CN,
                        &GUID_PROFILE,
                        true,
                    )?;
                }
                // EnableLanguageProfile 只写 HKLM 下的 Enable 标志，不会把 profile
                // 追加到当前用户的输入法列表；InstallLayoutOrTip 才写 HKCU\User Profile。
                // 只加入列表，不碰默认/会话激活：任务栏搜索等 shell 宿主跟的是
                // 会话默认输入法，安装器抢默认会让这些宿主再也切不走。
                let listed = call_input_dll(b"InstallLayoutOrTip\0", PROFILE_ID);
                trace(&format!("profile: listed={listed} default untouched"));
                return Ok(());
            }
            // Win10/11 上 DeactivateProfile 比 EnableLanguageProfile(false) 可靠,
            // 老接口作兜底。
            let deactivated = match profiles.cast::<ITfInputProcessorProfileMgr>() {
                Ok(manager) => unsafe {
                    manager.DeactivateProfile(
                        TF_PROFILETYPE_INPUTPROCESSOR,
                        LANGID_ZH_CN,
                        &CLSID_IME,
                        &GUID_PROFILE,
                        HKL::default(),
                        TF_IPPMF_FORSESSION | TF_IPPMF_DISABLEPROFILE,
                    )
                }
                .is_ok(),
                Err(_) => false,
            };
            if deactivated {
                Ok(())
            } else {
                unsafe {
                    profiles.EnableLanguageProfile(&CLSID_IME, LANGID_ZH_CN, &GUID_PROFILE, false)
                }
            }
        })();
        result.map_err(|e| {
            format!(
                "{}输入法列表失败: {e}",
                if enabled { "加入" } else { "移出" }
            )
        })
    }

    /// 调 `input.dll` 里的布局/文本服务安装函数。Windows 没有为它们提供
    /// 稳定的链接库导入项，只能按名字取地址；缺失时返回 false 由安装流程继续。
    fn call_input_dll(procedure: &[u8], profile: &str) -> bool {
        type Proc = unsafe extern "system" fn(*const u16, u32) -> i32;
        unsafe {
            let Ok(module) = LoadLibraryW(w!("input.dll")) else {
                return false;
            };
            let Some(address) = GetProcAddress(module, PCSTR(procedure.as_ptr())) else {
                let _ = FreeLibrary(module);
                return false;
            };
            let function: Proc = std::mem::transmute(address);
            let wide: Vec<u16> = profile.encode_utf16().chain(std::iter::once(0)).collect();
            let ok = function(wide.as_ptr(), 0) != 0;
            let _ = FreeLibrary(module);
            ok
        }
    }

    /// 机器级签名资格:建/复用自签名代码签名证书(进机器受信任根与
    /// 受信任发布者),给 `lueying-server.exe` 盖上签名。带 uiAccess 清单的
    /// 本体没有受信任根下的签名时,进程创建会被系统直接拒绝——签名失败
    /// 等于装出一个打不了字的服务,所以这一步失败按安装失败处理。
    fn sign_server() -> Result<(), String> {
        let target = app_dir()?.join("lueying-server.exe");
        let script = SIGN_SCRIPT
            .replace("{cn}", CERT_SUBJECT)
            .replace("{target}", &ps_single_quoted(&target.display().to_string()));
        let output = run_script(&script)?;
        if output.trim() != "Valid" {
            return Err(format!("签名验证未通过: {output}"));
        }
        Ok(())
    }

    /// 卸载收回机器信任:三处证书存储里按主题清掉自签名证书。
    /// 失败不拦卸载,痕迹进 trace。
    fn remove_code_sign_cert() {
        let script = REMOVE_CERT_SCRIPT.replace("{cn}", CERT_SUBJECT);
        match run_script(&script) {
            Ok(_) => trace("uninstall: 证书已移除"),
            Err(error) => trace(&format!("uninstall: 证书移除失败: {error}")),
        }
    }

    /// 用系统 PowerShell 5.1 跑一段脚本,返回 stdout。脚本临时落盘再 -File:
    /// -Command 的引号嵌套不可靠;UTF-8 BOM 让 5.1 按 UTF-8 读,中文路径不乱。
    fn run_script(script: &str) -> Result<String, String> {
        let path = std::env::temp_dir().join(format!("lueying-script-{}.ps1", std::process::id()));
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend_from_slice(script.as_bytes());
        std::fs::write(&path, bytes).map_err(|e| format!("写脚本临时文件: {e}"))?;
        let output = Command::new(system32(r"WindowsPowerShell\v1.0\powershell.exe"))
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&path)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("运行 PowerShell: {e}"));
        let _ = std::fs::remove_file(&path);
        let output = output?;
        if !output.status.success() {
            return Err(format!(
                "PowerShell 退出码 {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// PowerShell 单引号字面量:' 是唯一要转义的字符。
    fn ps_single_quoted(text: &str) -> String {
        text.replace('\'', "''")
    }

    const SIGN_SCRIPT: &str = r#"$ErrorActionPreference = 'Stop'
Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Security\Microsoft.PowerShell.Security.psd1" -Force
$cn = '{cn}'
$target = '{target}'
$cert = Get-ChildItem Cert:\LocalMachine\My |
  Where-Object { $_.Subject -eq $cn -and $_.HasPrivateKey } |
  Sort-Object NotAfter -Descending | Select-Object -First 1
if (-not $cert) {
  $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $cn `
    -KeyUsage DigitalSignature -KeySpec Signature -KeyLength 3072 `
    -CertStoreLocation Cert:\LocalMachine\My -NotAfter (Get-Date).AddYears(10)
  $cer = Join-Path $env:TEMP 'lueying-dev.cer'
  Export-Certificate -Cert $cert -FilePath $cer | Out-Null
  Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
  Import-Certificate -FilePath $cer -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null
  Remove-Item $cer -Force
}
Set-AuthenticodeSignature -FilePath $target -Certificate $cert | Out-Null
Write-Output (Get-AuthenticodeSignature -FilePath $target).Status
"#;

    const REMOVE_CERT_SCRIPT: &str = r#"Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Security\Microsoft.PowerShell.Security.psd1" -Force
$cn = '{cn}'
Get-ChildItem Cert:\LocalMachine\My, Cert:\LocalMachine\Root, Cert:\LocalMachine\TrustedPublisher |
  Where-Object { $_.Subject -eq $cn } | Remove-Item
"#;

    /// 只向将被替换的服务请求退出。Windows 安装器处理剩余的文件占用。
    fn request_update_shutdown(target: &Path) -> Result<(), String> {
        let Ok(mut pipe) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_name())
        else {
            return Ok(());
        };
        let mut pid = 0;
        unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }
            .map_err(|error| format!("获取服务 PID: {error}"))?;
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .map_err(|error| format!("打开服务进程: {error}"))?;
        let owned = unsafe { OwnedHandle::from_raw_handle(process.0) };

        if process_image(process)?
            .canonicalize()
            .map_err(|error| error.to_string())?
            != target.canonicalize().map_err(|error| error.to_string())?
        {
            return Ok(());
        }

        let frame =
            lueying_protocol::encode(&Request::Shutdown).map_err(|error| error.to_string())?;
        pipe.write_all(&frame).map_err(|error| error.to_string())?;
        trace("prepare_update: requested server shutdown");
        let _ = unsafe { WaitForSingleObject(HANDLE(owned.as_raw_handle()), PROCESS_EXIT_WAIT_MS) };
        Ok(())
    }

    fn process_image(process: HANDLE) -> Result<PathBuf, String> {
        let mut image = [0u16; 1024];
        let mut length = image.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(image.as_mut_ptr()),
                &mut length,
            )
        }
        .map_err(|error| format!("查询服务程序路径: {error}"))?;
        Ok(PathBuf::from(std::ffi::OsString::from_wide(
            &image[..length as usize],
        )))
    }

    /// 先让服务正常退出，再处理仍在占用本次卸载目录的本项目进程。
    fn stop_installed_processes(target: &Path) -> Result<(), String> {
        if let Err(error) = request_update_shutdown(&target.join("lueying-server.exe")) {
            trace(&format!("uninstall: 请求服务退出失败: {error}"));
        }
        let images = [
            "lueying-server.exe",
            "lueying-ext-host.exe",
            "lueying-settings.exe",
        ];
        let paths = images.map(|name| target.join(name).canonicalize().ok());
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map_err(|error| format!("枚举进程: {error}"))?;
        let _snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot.0) };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = unsafe { Process32FirstW(snapshot, &mut entry) };
        while next.is_ok() {
            let end = entry
                .szExeFile
                .iter()
                .position(|&ch| ch == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            if let Some(index) = images
                .iter()
                .position(|image| name.eq_ignore_ascii_case(image))
                && let Some(expected) = &paths[index]
                && let Ok(process) = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                        false,
                        entry.th32ProcessID,
                    )
                }
            {
                let _process = unsafe { OwnedHandle::from_raw_handle(process.0) };
                let running = process_image(process)
                    .ok()
                    .and_then(|path| path.canonicalize().ok());
                if running.as_ref() == Some(expected) {
                    trace(&format!("uninstall: 停止 {}", expected.display()));
                    if unsafe { TerminateProcess(process, 0) }.is_ok() {
                        let _ = unsafe { WaitForSingleObject(process, PROCESS_EXIT_WAIT_MS) };
                    }
                }
            }
            next = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        Ok(())
    }

    fn system32(name: &str) -> PathBuf {
        std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join(name)
    }

    fn set_run_key(server: &Path) -> Result<(), String> {
        let key = windows_registry::CURRENT_USER
            .options()
            .write()
            .create()
            .open(RUN_KEY)
            .map_err(|error| format!("打开自启动注册表: {error}"))?;
        let mut command = std::ffi::OsString::from("\"");
        command.push(server);
        command.push("\"");
        key.set_hstring(
            RUN_VALUE,
            &windows_registry::HSTRING::from(command.as_os_str()),
        )
        .map_err(|error| format!("写自启动: {error}"))
    }
}
