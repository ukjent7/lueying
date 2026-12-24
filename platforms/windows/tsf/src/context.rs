//! 上下文级开关:TSF 键盘类文本服务必须看 `GUID_COMPARTMENT_KEYBOARD_DISABLED`
//! (非零 = 所有键原样放行、不组句)。密码框走的就是它——微软文档明说密码框
//! 应当禁用文本服务(`IS_PASSWORD` 只是标注不提供保护),Chromium 系浏览器给
//! 密码框上下文设的也是它;`GUID_COMPARTMENT_EMPTYCONTEXT` 一并查(SampleIME
//! 同款)。仅未设置或明确为零放行，查询失败和异常类型禁用。

use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_EMPTYCONTEXT, GUID_COMPARTMENT_KEYBOARD_DISABLED, ITfCompartmentMgr,
    ITfContext,
};
use windows::core::{GUID, Interface};

/// 这个上下文禁了键盘(密码框、空上下文):所有键放行。
pub(crate) fn keyboard_disabled(context: &ITfContext) -> bool {
    let Ok(manager) = context.cast::<ITfCompartmentMgr>() else {
        return true;
    };
    flag(&manager, &GUID_COMPARTMENT_KEYBOARD_DISABLED)
        || flag(&manager, &GUID_COMPARTMENT_EMPTYCONTEXT)
}

/// 未设置的 compartment 返回 VT_EMPTY。
fn flag(manager: &ITfCompartmentMgr, guid: &GUID) -> bool {
    !unsafe { manager.GetCompartment(guid) }
        .and_then(|compartment| unsafe { compartment.GetValue() })
        .is_ok_and(|variant| {
            variant.vt() == windows::Win32::System::Variant::VT_EMPTY
                || matches!(i32::try_from(&variant), Ok(0))
        })
}
