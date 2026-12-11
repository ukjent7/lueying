//! Win32 侧的键盘查询:修饰键实时状态、Caps Lock、按当前布局翻译字符键。
//!
//! 这里的每个函数都要在输入法进程里跑(键汇与钩子线程),不能分配、
//! 不能等锁;纯逻辑在 `keys` 模块,判错也只影响一个按键。

use lueying_protocol::KeyMsg;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, GetKeyboardState, MAPVK_VK_TO_VSC,
    MapVirtualKeyExW, ToUnicodeEx, VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

use crate::keys::{KeyTap, VK_CAPITAL_CODE, VK_SHIFT_CODE, vk_to_key_with};

// 固定的 VK 码与 Win32 定义必须一致:不一致会让 Shift/Caps 判定错位,
// 而纯逻辑模块在非 Windows 构建里只能用固定值。
const _: () = assert!(VK_SHIFT_CODE as u16 == VK_SHIFT.0 && VK_CAPITAL_CODE as u16 == VK_CAPITAL.0);

/// 高位为 1(返回值为负)表示按下。
pub fn shift_down() -> bool {
    unsafe { GetKeyState(VK_SHIFT.0 as i32) < 0 }
}

/// 低位为 1 表示 Caps Lock 亮着(锁定键看 toggle 位,不是按住位)。
pub fn caps_on() -> bool {
    unsafe { GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0 }
}

pub fn ctrl_down() -> bool {
    unsafe { GetKeyState(VK_CONTROL.0 as i32) < 0 }
}

pub fn alt_down() -> bool {
    unsafe { GetKeyState(VK_MENU.0 as i32) < 0 }
}

/// Win 键按住时组合(含 Win+Space 输入法切换)归系统;钩子线程没有输入
/// 队列,`GetKeyState` 读不到,这里直接查实时状态。
pub fn win_down() -> bool {
    unsafe {
        (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000 != 0)
            || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000 != 0)
    }
}

/// 带 Ctrl/Alt 的组合键归应用(快捷键)。
pub fn command_mods() -> bool {
    ctrl_down() || alt_down()
}

/// VK → 协议键;`None` 表示不归输入法。
///
/// 字符层按当前键盘布局翻译(AZERTY/QWERTZ/Dvorak 等),不能把 VK 当 US
/// 布局的字母。`scan` 来自按键消息,`ToUnicodeEx` 需要它区分同一 VK 的
/// 不同物理键。布局查询失败时退回 US 映射,输入法仍可用。
pub fn vk_to_key(vk: u32, scan: u32, shift: bool, ctrl: bool) -> Option<KeyMsg> {
    vk_to_key_with(vk, scan, shift, ctrl, layout_key)
}

impl KeyTap {
    /// 每个键的按下都要报告;Ctrl/Alt+Shift 是系统或应用快捷键,
    /// 不算单击切中英。
    pub fn note_down(&self, vk: u32) {
        self.note_down_with(vk, command_mods());
    }
}

/// 用当前线程的键盘布局翻译字符键。
///
/// `Err` 只在系统调用失败时返回,调用方可以退回 US 映射;死键返回
/// `Ok(None)`,这时必须直通,否则会把别的布局的键位当成 US 标点。
fn layout_key(vk: u32, scan: u32) -> Result<Option<KeyMsg>, ()> {
    let mut state = [0u8; 256];
    unsafe { GetKeyboardState(&mut state) }.map_err(|_| ())?;
    let layout = unsafe { GetKeyboardLayout(0) };
    // SendInput 注入的按键可能没有扫描码;按当前布局补一个,否则字符翻译会失败。
    let scan = if scan == 0 {
        unsafe { MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC, Some(layout)) }
    } else {
        scan
    };
    let mut buf = [0u16; 8];
    // bit 2:不修改内核键盘状态。查字符时不能吃掉待组合的死键或连字,
    // 否则应用随后的 TranslateMessage 会得到错误结果。
    const NO_STATE_CHANGE: u32 = 0x4;
    let count = unsafe { ToUnicodeEx(vk, scan, &state, &mut buf, NO_STATE_CHANGE, Some(layout)) };
    // 负数是死键,0 是无可输入字符,多字符是连字;都交给应用。
    if count != 1 {
        return Ok(None);
    }
    let Some(c) = char::from_u32(u32::from(buf[0])) else {
        return Ok(None);
    };
    Ok(match c {
        // Shift+字母在组合中要先把拼音原样落定再上大写,不能直接直通。
        'a'..='z' | 'A'..='Z' => Some(KeyMsg::Letter(c)),
        '0'..='9' => Some(KeyMsg::Digit(c as u8 - b'0')),
        _ if c.is_ascii_punctuation() => Some(KeyMsg::Punct(c)),
        _ => None,
    })
}
