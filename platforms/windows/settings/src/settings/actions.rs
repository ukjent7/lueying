//! 设置窗的平台侧动作:管道、文件对话框、备份与自动更新。
//!
//! 页面与配置改动在 [`crate::settings::view`];这里只做「要动文件系统、
//! 要问常驻服务」的事,以及那些离不开 Windows API 的对话框。

use std::path::PathBuf;

use crate::dict_import;
use crate::ext_install::{MAX_PACKAGE_BYTES, install_luext_bytes};
use crate::settings::view::{ConsentState, Notice, ScriptEntry, Settings, status_detail};
use crate::update;
use lueying_ext::host::{ConsentBook, ConsentCheck};
use lueying_ext::manifest::metrics::ExtMetrics;
use lueying_protocol::{Reply, Request};
use lueying_server::config::{self, AppConfig, AppOverride};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
    OPENFILENAMEW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

/// 一次导入的分块大小(字节);管道单帧上限 1 MiB,留一半给协议开销。
const IMPORT_CHUNK: usize = 512 * 1024;

mod backup;
mod pipe;

pub use backup::{backup_export, backup_import, choose_backup_file};
pub use pipe::call;

/// 通知常驻 Server 重读配置。
pub fn reload() -> std::io::Result<()> {
    call(&Request::ReloadConfig).map(|_| ())
}

pub(crate) fn reload_notice(message: String, result: std::io::Result<()>) -> (Notice, String) {
    match result {
        Ok(()) => (Notice::Success, message),
        Err(error) => (Notice::Info, format!("{message}，尚未确认生效。{error}")),
    }
}

/// 打开按应用配置文件。
pub fn open_apps(settings: &mut Settings) {
    open_text_file(
        settings,
        config::apps_path(),
        config::APPS_TEMPLATE,
        "没有可写的应用配置路径",
    );
}

/// 正在运行、有可见窗口且尚未配置的应用:exe 名 → 窗口标题。
pub fn running_apps(
    configured: &std::collections::BTreeMap<String, AppOverride>,
) -> Vec<(String, String)> {
    struct Found {
        configured: *const std::collections::BTreeMap<String, AppOverride>,
        apps: Vec<(String, String)>,
    }
    unsafe extern "system" fn visit(window: HWND, state: LPARAM) -> BOOL {
        let found = unsafe { &mut *(state.0 as *mut Found) };
        if !unsafe { IsWindowVisible(window) }.as_bool() {
            return BOOL(1);
        }
        let length = unsafe { GetWindowTextLengthW(window) };
        if length <= 0 {
            return BOOL(1);
        }
        let mut title = vec![0u16; length as usize + 1];
        let read = unsafe { GetWindowTextW(window, &mut title) };
        let title = String::from_utf16_lossy(&title[..read.max(0) as usize]);
        if title.trim().is_empty() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
        else {
            return BOOL(1);
        };
        let mut path = [0u16; 1024];
        let mut size = path.len() as u32;
        let ok = unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut size,
            )
        }
        .is_ok();
        let _ = unsafe { CloseHandle(process) };
        if !ok {
            return BOOL(1);
        }
        let image = String::from_utf16_lossy(&path[..size as usize]);
        let Some(exe) = std::path::Path::new(&image)
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
        else {
            return BOOL(1);
        };
        if exe == "explorer.exe" || exe == "lueying-settings.exe" {
            return BOOL(1);
        }
        if unsafe { &*found.configured }.contains_key(&exe)
            || found.apps.iter().any(|(known, _)| *known == exe)
        {
            return BOOL(1);
        }
        found.apps.push((exe, title));
        BOOL(1)
    }
    let mut found = Found {
        configured,
        apps: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut found as *mut Found as isize));
    }
    found.apps.sort_by_key(|app| app.1.to_lowercase());
    found.apps.truncate(40);
    found.apps
}

/// 打开一份用户数据文件;缺失时先写模板。保存后由 Server 在下次
/// 重载配置时读回。
fn open_text_file(settings: &mut Settings, path: Option<PathBuf>, template: &str, empty: &str) {
    let Some(path) = path else {
        settings.say(Notice::Error, empty);
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if !path.exists() {
        let _ = std::fs::write(&path, template);
    }
    match std::process::Command::new("notepad.exe").arg(&path).spawn() {
        Ok(_) => settings.say(Notice::Info, format!("已打开 {}", path.display())),
        Err(e) => settings.say(Notice::Error, format!("打开失败: {e}")),
    }
}

/// PP-OCRv6 原生扩展是否齐全;设置页据此写「可用 / 未安装」。
pub fn ppocr_ready() -> bool {
    config::ppocr_dir().is_some()
}

/// 打开 PP-OCRv6 原生扩展目录:没有就建,并放一份文件名与下载说明。
pub fn open_ocr_models(settings: &mut Settings) {
    let Some(dir) = config::extensions_dir().map(|root| root.join("ppocr")) else {
        settings.say(Notice::Error, "没有可写的扩展目录");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        settings.say(Notice::Error, format!("建目录失败: {e}"));
        return;
    }
    let readme = dir.join("README.txt");
    if !readme.exists() {
        let _ = std::fs::write(&readme, PPOCR_README);
    }
    match std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        Ok(_) => settings.say(Notice::Info, format!("已打开 {}", dir.display())),
        Err(e) => settings.say(Notice::Error, format!("打开失败: {e}")),
    }
}

const PPOCR_README: &str = "\
掠影 PP-OCRv6 识别引擎(原生扩展)目录

需要五个文件,放好五件即视为已装:
  manifest.json  扩展清单
  ppocr.exe      识别引擎(独立进程,模型常驻)
  det.onnx       文字检测模型
  rec.onnx       文字识别模型
  dict.txt       词表,一行一个字

模型下载:
  https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx
  https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx
  dict.txt 从 rec 仓库的 inference.yml 里提取 character_dict,共 18708 行。

放好后在设置页把「截图识别」切到 PP-OCRv6,并在「运行期扩展」里同意;
首次识别会拉起引擎进程。
";

/// 打开打字记录目录:没有就建,再拉起资源管理器。
pub fn open_typing_log(settings: &mut Settings) {
    let Some(dir) = lueying_server::typing_store::dir() else {
        settings.say(Notice::Error, "没有可写的本地数据目录");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        settings.say(Notice::Error, format!("建目录失败: {e}"));
        return;
    }
    match std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        Ok(_) => settings.say(Notice::Info, format!("已打开 {}", dir.display())),
        Err(e) => settings.say(Notice::Error, format!("打开失败: {e}")),
    }
}

/// 清空打字记录:只删评测用的记录文件,学习数据与词库不动。
pub fn clear_typing_log(settings: &mut Settings) {
    let Some(dir) = lueying_server::typing_store::dir() else {
        settings.say(Notice::Error, "没有可写的本地数据目录");
        return;
    };
    match lueying_server::typing_store::clear(&dir) {
        Ok(()) => settings.say(Notice::Info, "已清空打字记录"),
        Err(e) => settings.say(Notice::Error, format!("清空失败: {e}")),
    }
}

/// 打开运行期扩展目录:没有就建,再拉起资源管理器。每个包一个子
/// 目录,启用哪个由配置里的 `script` 决定。
pub fn open_scripts(settings: &mut Settings) {
    let Some(dir) = config::extensions_dir() else {
        settings.say(Notice::Error, "没有可写的扩展目录");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        settings.say(Notice::Error, format!("建目录失败: {e}"));
        return;
    }
    match std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        Ok(_) => settings.say(Notice::Info, format!("已打开 {}", dir.display())),
        Err(e) => settings.say(Notice::Error, format!("打开失败: {e}")),
    }
}

/// 读扩展目录里的包清单与同意状态;坏包跳过,按显示名排序。设置页只读
/// 清单与哈希,不加载 Wasm,所以坏包也能先选上,由服务端记失败原因。
pub fn installed_scripts() -> Vec<ScriptEntry> {
    let Some(root) = config::extensions_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let book = config::extensions_consent_path()
        .as_deref()
        .map(ConsentBook::load)
        .unwrap_or_default();
    let mut scripts = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest_path = path.join("manifest.json");
        let Ok(meta) = std::fs::metadata(&manifest_path) else {
            continue;
        };
        if meta.len() > lueying_ext::host::MAX_MANIFEST_BYTES as u64 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = lueying_ext::host::Manifest::parse(&bytes) else {
            continue;
        };
        if entry.file_name().to_str() != Some(manifest.id.as_str()) {
            continue;
        }
        if manifest.kind == lueying_ext::manifest::Kind::Shuangpin
            && lueying_server::shuangpin::load(&path, lueying_server::shuangpin::SchemeId::Xiaohe)
                .is_none()
        {
            continue;
        }
        let (consent, items) = match book.check(&path, &manifest) {
            Ok(check) => {
                let state = if check.approved {
                    ConsentState::Approved
                } else if check.changed {
                    ConsentState::Changed { added: check.added }
                } else {
                    ConsentState::Missing
                };
                (state, check.items)
            }
            Err(_) => (ConsentState::Missing, Vec::new()),
        };
        let native = manifest.is_native();
        scripts.push(ScriptEntry {
            id: manifest.id,
            name: manifest.name,
            native,
            items,
            consent,
            settings: manifest.settings,
            category: manifest.category,
        });
    }
    scripts.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    scripts
}

/// 同意配置里启用的扩展;单项列表与多项有序列表用同一条路径。
pub fn approve_extensions(ids: &[String]) -> (Notice, String) {
    if ids.is_empty() {
        return (Notice::Error, "先在「运行期扩展」选择要启用的扩展".into());
    }
    let mut approved = 0usize;
    let mut failed = Vec::new();
    for id in ids {
        match approve_package(id) {
            Ok(check) if check.required && !check.approved => approved += 1,
            Ok(_) => {}
            Err(error) => failed.push(format!("{id}: {error}")),
        }
    }
    let reload = if approved > 0 { Some(reload()) } else { None };
    if failed.is_empty() {
        reload_notice(
            format!("已同意 {approved} 个扩展（共启用 {} 个）", ids.len()),
            reload.unwrap_or(Ok(())),
        )
    } else {
        let mut message = format!("部分扩展授权失败：{}", failed.join("。"));
        if let Some(Err(error)) = reload {
            message.push_str(&format!("；配置重载失败：{error}"));
        }
        (Notice::Error, message)
    }
}

/// 同意一个包:清单、哈希与能力写进记录;服务端下一拍重建运行期。
pub fn approve_package(id: &str) -> Result<ConsentCheck, String> {
    let root = config::extensions_dir().ok_or("没有扩展目录")?;
    let dir = root.join(id);
    let manifest = lueying_ext::host::manifest_at(&dir)?;
    let path = config::extensions_consent_path().ok_or("没有同意记录路径")?;
    let mut book = ConsentBook::load(&path);
    let check = book.check(&dir, &manifest)?;
    if check.required && !check.approved {
        book.approve(&dir, &manifest, now_ms())?;
        book.save(&path)?;
    }
    Ok(check)
}

/// 从文件导入一个 .luext 扩展包;文件对话框外壳,落盘在纯函数里。
pub fn import_luext(settings: &mut Settings) {
    let Some(path) = choose_file(
        false,
        "",
        "导入扩展包",
        "掠影扩展包 (*.luext)\0*.luext\0所有文件 (*.*)\0*.*\0\0",
        "luext",
    ) else {
        return;
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            settings.say(
                Notice::Error,
                format!("读 {} 失败: {error}", path.display()),
            );
            return;
        }
    };
    if bytes.len() as u64 > MAX_PACKAGE_BYTES {
        settings.say(Notice::Error, "扩展包超过 128 MiB 上限");
        return;
    }
    let Some(root) = config::extensions_dir() else {
        settings.say(Notice::Error, "没有可写的扩展目录");
        return;
    };
    match install_luext_bytes(&bytes, &root) {
        Ok(message) => {
            settings.scripts = installed_scripts();
            settings.say(Notice::Success, message);
        }
        Err(error) => settings.say(Notice::Error, error),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 读服务端写下的运行指标;服务还没写就返回 `None`。
pub fn read_ext_metrics() -> Option<ExtMetrics> {
    let path = config::ext_metrics_path()?;
    path.exists().then(|| ExtMetrics::load(&path))
}

/// 刷新设置页的扩展运行摘要;数据在服务端每秒更新。
pub fn refresh_ext_metrics(settings: &mut Settings) {
    match read_ext_metrics() {
        Some(metrics) => {
            let count = metrics.extensions.len();
            settings.ext_metrics = Some(metrics);
            settings.say(Notice::Success, format!("已刷新 {count} 个扩展的运行数据"));
        }
        None => settings.say(Notice::Info, "服务还没有写入运行数据"),
    }
}

/// 导出用户词库到文件。
pub fn export_user(path: &std::path::Path) -> Result<String, String> {
    let reply = call(&Request::ExportUser).map_err(|error| error.to_string())?;
    std::fs::write(path, reply.user).map_err(|error| format!("导出失败：{error}"))?;
    Ok(format!("已导出到 {}", path.display()))
}

/// 从文件导入用户词库:本机导出的原生格式、标准 TSV 词表与纯汉字词表都能读。
pub fn import_user(path: &std::path::Path) -> Result<(Option<Reply>, Notice, String), String> {
    let bytes = std::fs::read(path).map_err(|error| format!("读取失败：{error}"))?;
    let mut report = dict_import::parse(&dict_import::decode(&bytes));
    // 纯汉字词表没有读音,主词典能查到就并入,查不到整条跳过。
    let dict = report
        .needs_dict()
        .then(dict_import::open_main_dict)
        .flatten();
    report.resolve(dict.as_ref());
    let (reply, failure) = import_user_chunks(&report.text);
    let mut text = format!("已导入 {} 词", report.imported);
    if report.no_pinyin > 0 {
        text.push_str(&format!("，{} 行查不到读音", report.no_pinyin));
    }
    if report.skipped > report.no_pinyin {
        text.push_str(&format!("，跳过 {} 行", report.skipped - report.no_pinyin));
    }
    if let Some(error) = failure {
        let message = if reply.is_some() {
            format!("已确认部分词条导入，剩余结果未确认。{error}")
        } else {
            format!("未确认导入结果。{error}")
        };
        return Ok((reply, Notice::Error, message));
    }
    if let Some(reply) = &reply
        && reply.user_entries != report.imported
    {
        text.push_str(&format!("，词库现有 {} 条", reply.user_entries));
    }
    Ok((reply, Notice::Success, text))
}

fn import_user_chunks(text: &str) -> (Option<Reply>, Option<std::io::Error>) {
    let mut last = None;
    for chunk in dict_import::split(text, IMPORT_CHUNK) {
        match call(&Request::ImportUser {
            text: chunk.to_string(),
        }) {
            Ok(reply) => last = Some(reply),
            Err(error) => return (last, Some(error)),
        }
    }
    (last, None)
}

/// 导出诊断报告:版本、配置、模糊组统计与服务日志末尾。
pub fn export_diagnostics(
    path: &std::path::Path,
    current: &str,
    cfg: &AppConfig,
    groups: &[(String, u32)],
) -> Result<String, String> {
    let log = config::log_path().and_then(|path| std::fs::read(path).ok());
    let (note, tail) = match &log {
        Some(bytes) => ("", tail_text(bytes, 64 * 1024)),
        None => ("(没有找到服务日志)\n", String::new()),
    };
    let groups = groups
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| format!("{name} {count}"))
        .collect::<Vec<_>>();
    let status = call(&Request::Status);
    let (status, detail) = match status {
        Ok(reply) => {
            let detail = status_detail(&reply.status);
            (reply.status, detail)
        }
        Err(error) => (None, error.to_string()),
    };
    let server_version = status
        .as_ref()
        .map_or("未知", |s| s.server_version.as_str());
    let report = format!(
        "掠影诊断报告\n\
         生成时间: {}\n\
         设置窗版本: {current}\n\
         服务版本: {server_version}\n\
         资源: {detail}\n\
         系统: {} / {}\n\
         模糊组: {}\n\
         配置: {cfg:?}\n\
         --- 服务日志(末尾 64 KB)---\n\
         {note}{tail}\n",
        local_stamp(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        if groups.is_empty() {
            "(无)".to_string()
        } else {
            groups.join(", ")
        },
    );
    std::fs::write(path, report).map_err(|error| format!("导出失败：{error}"))?;
    Ok(format!("已导出到 {}", path.display()))
}

/// 后台下载并验证安装包，再以 Windows 安装程序的权限启动。
pub fn download_and_run_installer(release: &update::Release) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{init_sta, w};

    let (dir, path) = update::download_installer(release)?;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let _apartment = init_sta().map_err(|error| format!("连接 Windows Shell: {error}"))?;
    let mut start = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(path.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut start) }.map_err(|error| format!("启动安装程序: {error}"))?;
    // 安装程序还会读取安装包，启动成功后交给 Windows 临时文件清理。
    let _ = dir.keep();
    Ok(())
}

/// 系统文件对话框;取消或失败时返回 None。
pub fn choose_user_file(save: bool) -> Option<PathBuf> {
    if save {
        choose_file(
            true,
            "lueying-user.tsv",
            "导出用户词库",
            "用户词库 (*.tsv)\0*.tsv\0所有文件 (*.*)\0*.*\0\0",
            "tsv",
        )
    } else {
        choose_file(
            false,
            "",
            "导入词库",
            "词表文件 (*.txt;*.tsv)\0*.txt;*.tsv\0所有文件 (*.*)\0*.*\0\0",
            "txt",
        )
    }
}

/// 诊断报告的另存对话框。
pub fn choose_diag_file() -> Option<PathBuf> {
    choose_file(
        true,
        "lueying-diag.txt",
        "导出诊断",
        "文本文件 (*.txt)\0*.txt\0所有文件 (*.*)\0*.*\0\0",
        "txt",
    )
}

/// `filter` 自带双 NUL 结尾;标题与扩展名由这里补结尾 NUL。
fn choose_file(
    save: bool,
    name: &str,
    title: &str,
    filter: &str,
    extension: &str,
) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    for (slot, ch) in buf.iter_mut().zip(name.encode_utf16()) {
        *slot = ch;
    }
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let extension: Vec<u16> = extension.encode_utf16().chain(std::iter::once(0)).collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_PATHMUSTEXIST
            | if save {
                OFN_OVERWRITEPROMPT
            } else {
                OFN_FILEMUSTEXIST
            },
        lpstrDefExt: PCWSTR(extension.as_ptr()),
        ..Default::default()
    };
    let picked = unsafe {
        if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if !picked.as_bool() {
        return None;
    }
    let len = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// 诊断报告抬头的本地时间。
fn local_stamp() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// 日志只取末尾一段;截断处可能切在字符中间,按替换字符解码。
fn tail_text(bytes: &[u8], limit: usize) -> String {
    let start = bytes.len().saturating_sub(limit);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

#[cfg(test)]
mod tests;
