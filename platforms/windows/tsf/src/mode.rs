//! 中/英模式与系统状态同步:中英与全/半角写「转换模式」,激活时把
//! 「输入法开/关」打开;反向变化经 [`ITfCompartmentEventSink`] 回到
//! Server,成为全局模式。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use lueying_protocol::Request;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    ITfCompartment, ITfCompartmentEventSink, ITfCompartmentEventSink_Impl, ITfCompartmentMgr,
    ITfSource, ITfThreadMgr, TF_CONVERSIONMODE_NATIVE,
};
use windows::core::{GUID, Interface, Result, implement};

use crate::apartment::ApartmentState;
use crate::log;
use crate::service::{Shared, SharedClient, apply_reply, request_with};

const NATIVE: i32 = TF_CONVERSIONMODE_NATIVE as i32;
/// TF_CONVERSIONMODE_FULLSHAPE。直接写位值,避免依赖只在部分 SDK 版本声明的常量。
const FULLSHAPE: i32 = 0x20;

pub(crate) type Advice = Vec<(ITfSource, u32)>;

/// 监听系统侧的模式 compartment;一条挂不上只记日志,另一条照常。
pub(crate) fn advise(
    thread_mgr: &ITfThreadMgr,
    shared: Rc<Shared>,
    client: SharedClient,
) -> Advice {
    let sink: ITfCompartmentEventSink = ModeSink {
        state: ApartmentState::new(ModeSinkState {
            thread_mgr: thread_mgr.clone(),
            shared,
            client,
        }),
    }
    .into();
    let mut advice = Vec::new();
    for (name, compartment) in [
        ("转换模式", conversion_compartment(thread_mgr)),
        ("输入法开关", openclose_compartment(thread_mgr)),
    ] {
        match compartment.and_then(|compartment| advise_one(&compartment, &sink)) {
            Ok(item) => advice.push(item),
            Err(error) => log(&format!("监听{name}失败: {error}")),
        }
    }
    advice
}

pub(crate) fn unadvise(advice: Advice) {
    for (source, cookie) in advice {
        let _ = unsafe { source.UnadviseSink(cookie) };
    }
}

/// 写系统状态:中文 = 转换模式 NATIVE 位亮,全角 = FULLSHAPE 位亮。
/// 只碰转换模式;「输入法开/关」不随中英写——TSF 对关闭状态的输入法
/// 不再派键,一旦把英文态写进开关,Shift 与语言栏都收不到键,输入法
/// 会被锁死在英文。开关只在激活时打开(见 [`open_keyboard`]),此后
/// 归系统 Ctrl+Space 管,变化经事件汇同步回全局模式。
/// 已经是目标值时不写,避免触发无意义的 OnChange。
pub(crate) fn write_indicator(thread_mgr: &ITfThreadMgr, tid: u32, chinese: bool, fullwidth: bool) {
    let Ok(manager) = thread_mgr.cast::<ITfCompartmentMgr>() else {
        return;
    };
    if let Ok(compartment) =
        unsafe { manager.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION) }
    {
        let current = read_i32(&compartment);
        let mut next = current.unwrap_or(NATIVE);
        if chinese {
            next |= NATIVE;
        } else {
            next &= !NATIVE;
        }
        if fullwidth {
            next |= FULLSHAPE;
        } else {
            next &= !FULLSHAPE;
        }
        if current != Some(next) {
            let _ = unsafe { compartment.SetValue(tid, &VARIANT::from(next)) };
        }
    }
}

/// 激活时把「输入法开/关」写为开:选了这个输入法就是想打字。
pub(crate) fn open_keyboard(thread_mgr: &ITfThreadMgr, tid: u32) {
    let Ok(manager) = thread_mgr.cast::<ITfCompartmentMgr>() else {
        return;
    };
    let compartment = unsafe { manager.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) };
    let Ok(compartment) = compartment else {
        return;
    };
    if read_i32(&compartment) != Some(1) {
        let _ = unsafe { compartment.SetValue(tid, &VARIANT::from(1)) };
    }
}

fn advise_one(
    compartment: &ITfCompartment,
    sink: &ITfCompartmentEventSink,
) -> Result<(ITfSource, u32)> {
    let source: ITfSource = compartment.cast()?;
    let cookie = unsafe { source.AdviseSink(&ITfCompartmentEventSink::IID, sink)? };
    Ok((source, cookie))
}

fn conversion_compartment(thread_mgr: &ITfThreadMgr) -> Result<ITfCompartment> {
    let manager: ITfCompartmentMgr = thread_mgr.cast()?;
    unsafe { manager.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION) }
}

fn openclose_compartment(thread_mgr: &ITfThreadMgr) -> Result<ITfCompartment> {
    let manager: ITfCompartmentMgr = thread_mgr.cast()?;
    unsafe { manager.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) }
}

/// 转换模式里 NATIVE 位 = 中文,FULLSHAPE 位 = 全角;读不到返回 None。
fn conversion_mode(thread_mgr: &ITfThreadMgr) -> Option<(bool, bool)> {
    let compartment = conversion_compartment(thread_mgr).ok()?;
    let value = read_i32(&compartment)?;
    Some((value & NATIVE != 0, value & FULLSHAPE != 0))
}

/// 「输入法开/关」:开 = 中文。系统 Ctrl+Space 翻的就是它。
fn openclose_chinese(thread_mgr: &ITfThreadMgr) -> Option<bool> {
    let compartment = openclose_compartment(thread_mgr).ok()?;
    read_i32(&compartment).map(|value| value != 0)
}

fn read_i32(compartment: &ITfCompartment) -> Option<i32> {
    unsafe { compartment.GetValue() }
        .ok()
        .and_then(|variant| i32::try_from(&variant).ok())
}

#[implement(ITfCompartmentEventSink, Agile = false)]
struct ModeSink {
    state: ApartmentState<ModeSinkState>,
}

struct ModeSinkState {
    thread_mgr: ITfThreadMgr,
    shared: Rc<Shared>,
    client: SharedClient,
}

impl ITfCompartmentEventSink_Impl for ModeSink_Impl {
    fn OnChange(&self, rguid: *const GUID) -> Result<()> {
        self.state.call(|state| {
            if rguid.is_null() {
                return Ok(());
            }
            let guid = unsafe { *rguid };
            // COM 回调不能把 panic 带回 msctf。
            let _ = catch_unwind(AssertUnwindSafe(|| state.sync(guid)));
            Ok(())
        })
    }
}

impl ModeSinkState {
    fn sync(&self, guid: GUID) {
        // compartment 是全系统共用的:微信输入法们切中英也会写进来。
        // 掠影不是当前线程的激活输入法时,那个变化是别人的模式,不采纳,
        // 否则主用别的输入法期间,掠影会被一路带着切到英文。
        if crate::active::active_now() != Some(true) {
            return;
        }
        // 自己写 compartment 触发的那次读回与当前一致,直接忽略,避免回环。
        if self.shared.mode_writing.get() {
            return;
        }
        let (chinese, fullwidth) = if guid == GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION {
            let Some((chinese, fullwidth)) = conversion_mode(&self.thread_mgr) else {
                return;
            };
            (chinese, Some(fullwidth))
        } else if guid == GUID_COMPARTMENT_KEYBOARD_OPENCLOSE {
            let Some(chinese) = openclose_chinese(&self.thread_mgr) else {
                return;
            };
            (chinese, None)
        } else {
            return;
        };
        if chinese != self.shared.chinese.get() {
            let Some(reply) = request_with(
                &self.client,
                &self.shared,
                Request::SetMode {
                    session: self.shared.session,
                    chinese,
                },
            ) else {
                return;
            };
            apply_reply(&self.shared, &self.client, &reply);
        }
        if let Some(fullwidth) = fullwidth
            && fullwidth != self.shared.fullwidth.get()
            && let Some(reply) = request_with(
                &self.client,
                &self.shared,
                Request::SetFullwidth {
                    session: self.shared.session,
                    fullwidth,
                },
            )
        {
            apply_reply(&self.shared, &self.client, &reply);
        }
    }
}
