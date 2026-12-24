//! TSF 文本服务 DLL:加载进每个应用进程,拦截按键交给拼音引擎,
//! 经异步编辑会话写组句/上屏。激活流程、按键模式参考青简(qingjian)验证过的写法。
//!
//! Linux 上只编译不依赖 Win32 的纯状态机(Caps 切换),让这些分支能直接单测。

#[cfg(any(windows, test))]
mod caps;

#[cfg(windows)]
mod active;
#[cfg(windows)]
mod apartment;
#[cfg(windows)]
mod attr;
#[cfg(windows)]
mod client;
#[cfg(windows)]
mod context;
#[cfg(windows)]
mod context_probe;
// 隐私探测的三态映射只依赖标准库,Linux 上也能单测 fail-closed。
#[cfg(windows)]
mod edit;
#[cfg(windows)]
mod factory;
#[cfg(windows)]
mod keyfeed;
#[cfg(windows)]
mod langbar;
// 日志只记结构化事件与长度;纯格式辅助在 Linux 上也能单测。
#[cfg(any(windows, test))]
mod logfmt;
#[cfg(windows)]
mod mode;
#[cfg(any(windows, test))]
mod paired;
#[cfg(windows)]
mod poll;
#[cfg(any(windows, test))]
mod privacy;
#[cfg(windows)]
mod registry;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod touch;
#[cfg(windows)]
mod ui_element;

// 写回证明归集只依赖协议类型,Linux 上也能单测。
#[cfg(any(windows, test))]
mod ranges;
#[cfg(any(windows, test))]
mod writeback;

#[cfg(windows)]
use core::ffi::c_void;
#[cfg(windows)]
use core::sync::atomic::{AtomicIsize, AtomicPtr, Ordering};
#[cfg(windows)]
use std::io::Write as _;

#[cfg(windows)]
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, E_FAIL, HINSTANCE, HMODULE, S_FALSE, S_OK,
};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
#[cfg(windows)]
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
#[cfg(windows)]
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
#[cfg(windows)]
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR};

/// 文本服务 CLSID(注册表 InprocServer32、TSF profile、DllGetClassObject 三处一致)。
#[cfg(windows)]
pub(crate) const CLSID_IME: GUID = GUID::from_u128(0x8ffecd5b_dba4_480c_9749_fecdcaa8fa17);

#[cfg(windows)]
pub(crate) const CLSID_STR: &str = "{8FFECD5B-DBA4-480C-9749-FECDCAA8FA17}";

/// 语言 profile GUID。
#[cfg(windows)]
pub(crate) const GUID_PROFILE: GUID = GUID::from_u128(0x76f58072_ab35_4aa7_ba2d_324f994587db);

/// zh-CN。
#[cfg(windows)]
pub(crate) const LANGID_ZH_CN: u16 = 0x0804;

/// 系统里显示的输入法名。
#[cfg(windows)]
pub(crate) const NAME: &str = "掠影";

/// 存活 COM 对象计数,DllCanUnloadNow 依据。
#[cfg(windows)]
static DLL_REFERENCES: AtomicIsize = AtomicIsize::new(0);

/// DllMain 记下的模块句柄。
#[cfg(windows)]
pub(crate) static DLL_MODULE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

#[cfg(windows)]
pub(crate) fn lock_module() {
    DLL_REFERENCES.fetch_add(1, Ordering::SeqCst);
}

#[cfg(windows)]
pub(crate) fn unlock_module() {
    DLL_REFERENCES.fetch_sub(1, Ordering::SeqCst);
}

/// DLL 完整路径(注册 InprocServer32、找词典用)。
#[cfg(windows)]
pub(crate) fn module_path_file() -> Option<std::path::PathBuf> {
    let module = HMODULE(DLL_MODULE.load(Ordering::SeqCst));
    let mut buf = [0u16; 512];
    let len = unsafe { GetModuleFileNameW(Some(module), &mut buf) } as usize;
    if len == 0 || len >= buf.len() {
        None
    } else {
        Some(std::path::PathBuf::from(String::from_utf16_lossy(
            &buf[..len],
        )))
    }
}

/// 日志走 OutputDebugString(DebugView / VS 调试器可见)。
/// E2E 设 `LUEYING_TSF_LOG` 时另写文件,CI 里能拿到宿主进程内的按键/编辑轨迹。
#[cfg(windows)]
pub(crate) fn log(msg: &str) {
    let text: Vec<u16> = format!("[lueying] {msg}\n")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe { OutputDebugStringW(PCWSTR(text.as_ptr())) };
    if let Some(path) = std::env::var_os("LUEYING_TSF_LOG")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{msg}");
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    active::start_once();
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_FAIL;
    }
    if unsafe { *rclsid } != CLSID_IME {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: windows::Win32::System::Com::IClassFactory = factory::ClassFactory::new().into();
    unsafe { factory.query(riid, ppv) }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    if DLL_REFERENCES.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "system" fn DllRegisterServer() -> HRESULT {
    match registry::register() {
        Ok(()) => S_OK,
        Err(error) => {
            log(&format!("DllRegisterServer 失败: {error}"));
            error.code()
        }
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "system" fn DllUnregisterServer() -> HRESULT {
    match registry::unregister() {
        Ok(()) => S_OK,
        Err(error) => {
            log(&format!("DllUnregisterServer 失败: {error}"));
            error.code()
        }
    }
}

#[cfg(windows)]
#[unsafe(no_mangle)]
extern "system" fn DllMain(hinst: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        DLL_MODULE.store(hinst.0, Ordering::SeqCst);
    }
    true.into()
}
