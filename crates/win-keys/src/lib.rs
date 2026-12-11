//! 键盘映射:VK → 协议键(按当前键盘布局取字符)、修饰键检测、
//! Shift 单击判定、Caps 同步。
//!
//! TSF 宿主的键汇与常驻 Server 的低层钩子回落通道共用这一份映射,
//! 两条路对同一个按键必须得出同一个协议键。
//!
//! 与键盘布局无关的部分在 `keys` 模块里:固定键表、Shift 单击状态机与
//! US 兜底都不碰 Win32,Linux 上也能穷举测试。这里只放 Win32 的实时
//! 状态查询与字符翻译。

mod keys;

pub use keys::{
    KeyTap, VK_CAPITAL_CODE, VK_SHIFT_CODE, is_caps, is_segment_key, is_shift, us_key,
    vk_to_key_with,
};

#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub use win32::{alt_down, caps_on, command_mods, ctrl_down, shift_down, vk_to_key, win_down};
