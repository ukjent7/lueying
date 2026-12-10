//! 自注册:COM InprocServer32(HKCR,regsvr32 要管理员)+ TSF profile 与能力类别。
//! 缺少沉浸式等能力声明时,Win10/11 的输入切换器会把这个输入法过滤掉(装上又消失)。

use windows::Win32::Foundation::{ERROR_SUCCESS, RPC_E_CHANGED_MODE};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, CLSID_TF_InputProcessorProfiles, GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
    GUID_TFCAT_TIP_KEYBOARD, GUID_TFCAT_TIPCAP_COMLESS, GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT, GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED, ITfCategoryMgr, ITfInputProcessorProfileMgr,
    ITfInputProcessorProfiles, TF_INPUTPROCESSORPROFILE, TF_PROFILETYPE_INPUTPROCESSOR,
};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, Result, create_instance, init_sta};

use crate::{CLSID_IME, CLSID_STR, GUID_PROFILE, LANGID_ZH_CN, NAME};

const CATEGORIES: &[GUID] = &[
    GUID_TFCAT_TIP_KEYBOARD,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
    GUID_TFCAT_TIPCAP_COMLESS,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
    GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
];

struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn clsid_key() -> String {
    format!("CLSID\\{CLSID_STR}")
}

pub(crate) fn register() -> Result<()> {
    let module = crate::module_path_file()
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    com_scope(|| {
        let profiles: ITfInputProcessorProfiles =
            create_instance(&CLSID_TF_InputProcessorProfiles)?;
        let manager: ITfInputProcessorProfileMgr = profiles.cast()?;
        // 同一个 profile 可以跨更新继续使用，保留用户的启用状态。
        let exists = unsafe {
            manager.GetProfile(
                TF_PROFILETYPE_INPUTPROCESSOR,
                LANGID_ZH_CN,
                &CLSID_IME,
                &GUID_PROFILE,
                HKL::default(),
                &mut TF_INPUTPROCESSORPROFILE::default(),
            )
        }
        .is_ok();
        let result = (|| {
            write_registry(&module)?;
            if !exists {
                let description = wide_z(NAME);
                let icon = wide_z(&module.to_string_lossy());
                unsafe {
                    manager.RegisterProfile(
                        &CLSID_IME,
                        LANGID_ZH_CN,
                        &GUID_PROFILE,
                        &description,
                        &icon,
                        0,
                        HKL::default(),
                        0,
                        true,
                        0,
                    )?;
                }
            }
            let category: ITfCategoryMgr = create_instance(&CLSID_TF_CategoryMgr)?;
            for catid in CATEGORIES {
                unsafe { category.RegisterCategory(&CLSID_IME, catid, &CLSID_IME)? };
            }
            Ok(())
        })();
        if result.is_err() && !exists {
            let _ = unregister();
        }
        result
    })
}

fn write_registry(module: &std::path::Path) -> Result<()> {
    let base = create_key(HKEY_CLASSES_ROOT, &clsid_key())?;
    set_string(base.0, "", NAME)?;
    let inproc = create_key(base.0, "InprocServer32")?;
    set_string(inproc.0, "", &module.to_string_lossy())?;
    set_string(inproc.0, "ThreadingModel", "Apartment")?;
    Ok(())
}

fn create_key(parent: HKEY, subkey: &str) -> Result<RegistryKey> {
    let subkey = HSTRING::from(subkey);
    let mut key = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            parent,
            &subkey,
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if err == ERROR_SUCCESS {
        Ok(RegistryKey(key))
    } else {
        Err(err.into())
    }
}

fn set_string(key: HKEY, name: &str, value: &str) -> Result<()> {
    let name = HSTRING::from(name);
    let data = wide_z(value);
    let err = unsafe {
        RegSetValueExW(
            key,
            &name,
            Some(0),
            REG_SZ,
            Some(std::slice::from_raw_parts(
                data.as_ptr().cast::<u8>(),
                data.len() * 2,
            )),
        )
    };
    if err == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(err.into())
    }
}

pub(crate) fn unregister() -> Result<()> {
    let _ = unregister_profile();
    let clsid = HSTRING::from(clsid_key());
    let _ = unsafe { RegDeleteTreeW(HKEY_CLASSES_ROOT, &clsid) };
    Ok(())
}

fn unregister_profile() -> Result<()> {
    com_scope(|| {
        if let Ok(category) = create_instance::<ITfCategoryMgr>(&CLSID_TF_CategoryMgr) {
            for catid in CATEGORIES {
                let _ = unsafe { category.UnregisterCategory(&CLSID_IME, catid, &CLSID_IME) };
            }
        }
        if let Ok(profiles) =
            create_instance::<ITfInputProcessorProfiles>(&CLSID_TF_InputProcessorProfiles)
        {
            unsafe {
                if let Ok(manager) = profiles.cast::<ITfInputProcessorProfileMgr>() {
                    let _ = manager.UnregisterProfile(&CLSID_IME, LANGID_ZH_CN, &GUID_PROFILE, 0);
                }
                let _ = profiles.Unregister(&CLSID_IME);
            }
        }
        Ok(())
    })
}

/// regsvr32 一般已初始化过 COM;已是别的套间模式(RPC_E_CHANGED_MODE)就不配对反初始化。
fn com_scope<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    let _apartment = match init_sta() {
        Ok(apartment) => Some(apartment),
        Err(error) if error.code() == RPC_E_CHANGED_MODE => None,
        Err(error) => return Err(error),
    };
    body()
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
