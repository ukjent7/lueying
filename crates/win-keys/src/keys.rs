//! 与键盘布局无关的键映射:固定键表、Shift 单击判定、US 布局兜底。
//!
//! 平台层只负责把字符键按当前布局翻成字符([`vk_to_key_with`] 的
//! `translate` 参数),其余判定都在这里,不碰 Win32,Linux 上也能穷举测试。
//! TSF 宿主的键汇与常驻 Server 的低层钩子回落通道共用这一份映射,
//! 两条路对同一个按键必须得出同一个协议键。

use std::cell::Cell;

use lueying_protocol::KeyMsg;

/// `VK_SHIFT` 的数值。Win32 常量在非 Windows 构建里不存在,这里固定下来,
/// Windows 侧在 `win32.rs` 里编译期核对两边一致。
pub const VK_SHIFT_CODE: u32 = 0x10;
/// `VK_CAPITAL` 的数值;同上。
pub const VK_CAPITAL_CODE: u32 = 0x14;

/// 组合中由 Ctrl 改写的编辑键:`(VK, 裸键, Ctrl 改写后的键)`。
/// [`is_segment_key`] 与固定键映射都从这一张表取,两处不会走样。
const SEGMENT_KEYS: [(u32, KeyMsg, KeyMsg); 4] = [
    (0x08, KeyMsg::Backspace, KeyMsg::SegmentBackspace),
    (0x2E, KeyMsg::Delete, KeyMsg::SegmentDelete),
    (0x25, KeyMsg::Left, KeyMsg::SegmentLeft),
    (0x27, KeyMsg::Right, KeyMsg::SegmentRight),
];

/// US 布局标点兜底:`(VK, 无 Shift, 有 Shift)`。布局查询失败时用它,
/// 免得把别的布局的键位猜成 US 标点——只在系统调用失败时才会走到。
const US_PUNCT: [(u32, char, char); 11] = [
    (0xBA, ';', ':'),
    (0xBB, '=', '+'),
    (0xBC, ',', '<'),
    (0xBD, '-', '_'),
    (0xBE, '.', '>'),
    (0xBF, '/', '?'),
    (0xC0, '`', '~'),
    (0xDB, '[', '{'),
    (0xDC, '\\', '|'),
    (0xDD, ']', '}'),
    (0xDE, '\'', '"'),
];

/// US 布局数字行 Shift 后的符号,按 `0..=9` 排列(`0` 键是右括号)。
const US_SHIFTED_DIGITS: [char; 10] = [')', '!', '@', '#', '$', '%', '^', '&', '*', '('];

/// 组合中由 Ctrl 改写的编辑键。其余 Ctrl 组合仍归应用。
pub fn is_segment_key(vk: u32) -> bool {
    SEGMENT_KEYS.iter().any(|&(code, ..)| code == vk)
}

pub fn is_shift(vk: u32) -> bool {
    vk == VK_SHIFT_CODE
}

pub fn is_caps(vk: u32) -> bool {
    vk == VK_CAPITAL_CODE
}

/// 固定键的归类:直接给出协议键、明确直通(组合键不归输入法),或交给
/// 布局翻译的字符键。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fixed {
    Key(KeyMsg),
    Pass,
    Layout,
}

/// VK + 修饰键 → 固定归类。字符键回 [`Fixed::Layout`],由平台层按当前
/// 键盘布局翻译。
fn fixed_key(vk: u32, shift: bool, ctrl: bool) -> Fixed {
    if let Some(&(_, plain, segment)) = SEGMENT_KEYS.iter().find(|&&(code, ..)| code == vk) {
        return Fixed::Key(if ctrl { segment } else { plain });
    }
    match vk {
        // 小键盘数字同样可以选词;主键区数字走布局翻译,Shift 时是符号。
        0x60..=0x69 => Fixed::Key(KeyMsg::Digit(vk as u8 - 0x60)),
        0x20 => Fixed::Key(KeyMsg::Space),
        0x0D => Fixed::Key(KeyMsg::Enter),
        // 只有裸 Tab 归输入法;Shift+Tab 等组合键原样交给应用。
        0x09 if !shift && !ctrl => Fixed::Key(KeyMsg::Tab),
        0x09 => Fixed::Pass,
        0x1B => Fixed::Key(KeyMsg::Esc),
        0x26 => Fixed::Key(KeyMsg::Up),
        0x28 => Fixed::Key(KeyMsg::Down),
        0x24 => Fixed::Key(KeyMsg::Home),
        0x23 => Fixed::Key(KeyMsg::End),
        0x21 => Fixed::Key(KeyMsg::PageUp),
        0x22 => Fixed::Key(KeyMsg::PageDown),
        _ => Fixed::Layout,
    }
}

/// VK → 协议键的纯逻辑;`None` 表示不归输入法。
///
/// `translate` 把字符键按当前键盘布局翻成协议键:`Err` 表示系统调用失败,
/// 这时退回 US 映射;`Ok(None)` 表示布局能翻译但结果不是可输入的 ASCII
/// (死键、非拉丁布局),必须直通,不能按 US 布局猜一个标点。
pub fn vk_to_key_with(
    vk: u32,
    scan: u32,
    shift: bool,
    ctrl: bool,
    translate: impl FnOnce(u32, u32) -> Result<Option<KeyMsg>, ()>,
) -> Option<KeyMsg> {
    match fixed_key(vk, shift, ctrl) {
        Fixed::Key(key) => Some(key),
        Fixed::Pass => None,
        Fixed::Layout => match translate(vk, scan) {
            Ok(Some(key)) => Some(key),
            Ok(None) => None,
            Err(()) => us_key(vk, shift),
        },
    }
}

/// 布局翻译失败时的 US 布局兜底:字母、数字行与标点。表只写一遍,
/// Shift 与非 Shift 两个方向都从同一份数据取。
pub fn us_key(vk: u32, shift: bool) -> Option<KeyMsg> {
    let key = match vk {
        0x41..=0x5A => {
            let lower = (vk as u8 - b'A' + b'a') as char;
            let letter = if shift {
                lower.to_ascii_uppercase()
            } else {
                lower
            };
            return Some(KeyMsg::Letter(letter));
        }
        0x30..=0x39 => {
            let digit = (vk - 0x30) as usize;
            if shift {
                KeyMsg::Punct(US_SHIFTED_DIGITS[digit])
            } else {
                KeyMsg::Digit(digit as u8)
            }
        }
        _ => {
            let &(_, plain, shifted) = US_PUNCT.iter().find(|&&(code, ..)| code == vk)?;
            KeyMsg::Punct(if shift { shifted } else { plain })
        }
    };
    Some(key)
}

/// Shift 单击判定:按下到抬起之间没有别的键,才算单击切中英。
#[derive(Default)]
pub struct KeyTap {
    armed: Cell<bool>,
}

impl KeyTap {
    /// 可直接放在 `static` 里(钩子线程与键汇各持一份)。
    pub const fn new() -> Self {
        Self {
            armed: Cell::new(false),
        }
    }

    /// 每个键的按下都要报告。`command_mods` 是 Ctrl/Alt 是否按住:
    /// Ctrl/Alt+Shift 是系统或应用快捷键,不能算单击切中英。
    pub fn note_down_with(&self, vk: u32, command_mods: bool) {
        self.armed.set(is_shift(vk) && !command_mods);
    }

    /// Shift 抬起时消费判定结果;非 Shift 返回 false。
    pub fn take_shift_tap(&self, vk: u32) -> bool {
        is_shift(vk) && self.armed.replace(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 允许出现的虚拟键:1..=0xFE 是真实键码,0xFF 是 `VK_PACKET`,不是键。
    const VKS: std::ops::RangeInclusive<u32> = 0x01..=0xFE;

    /// 假的 US 布局翻译:字母、数字按 US 给键,0xBA 起给标点,其余没有字符。
    /// 真布局靠 Win32,这里只验证纯逻辑的归类与顺序。
    fn us_layout(vk: u32, _scan: u32) -> Result<Option<KeyMsg>, ()> {
        Ok(match vk {
            0x41..=0x5A => Some(KeyMsg::Letter((vk as u8 - b'A' + b'a') as char)),
            0x30..=0x39 => Some(KeyMsg::Digit((vk - 0x30) as u8)),
            0xBA..=0xDE => Some(KeyMsg::Punct(';')),
            _ => None,
        })
    }

    fn segment_variant(key: KeyMsg) -> bool {
        matches!(
            key,
            KeyMsg::SegmentBackspace
                | KeyMsg::SegmentDelete
                | KeyMsg::SegmentLeft
                | KeyMsg::SegmentRight
        )
    }

    #[test]
    fn vk_to_key_is_deterministic_for_every_vk_and_modifier() {
        for vk in VKS {
            for shift in [false, true] {
                for ctrl in [false, true] {
                    let first = vk_to_key_with(vk, 0x1E, shift, ctrl, us_layout);
                    let second = vk_to_key_with(vk, 0x1E, shift, ctrl, us_layout);
                    assert_eq!(
                        first, second,
                        "vk={vk:#04x} shift={shift} ctrl={ctrl} 两次结果必须一样"
                    );
                    // 布局翻译失败时退回 US 表,同样确定。
                    let fallback = vk_to_key_with(vk, 0x1E, shift, ctrl, |_, _| Err(()));
                    let via_us = match fixed_key(vk, shift, ctrl) {
                        Fixed::Key(key) => Some(key),
                        Fixed::Pass => None,
                        Fixed::Layout => us_key(vk, shift),
                    };
                    assert_eq!(
                        fallback, via_us,
                        "vk={vk:#04x} shift={shift} ctrl={ctrl} 失败兜底要走 US 表"
                    );
                    // 布局明确回报「没有可输入字符」时直通,不再猜 US。
                    let dead = vk_to_key_with(vk, 0x1E, shift, ctrl, |_, _| Ok(None));
                    if matches!(fixed_key(vk, shift, ctrl), Fixed::Layout) {
                        assert_eq!(dead, None, "vk={vk:#04x} 死键要直通");
                    } else {
                        assert_eq!(dead, first, "固定键不该问布局");
                    }
                }
            }
        }
    }

    #[test]
    fn fixed_keys_never_consult_the_keyboard_layout() {
        let calls = Cell::new(0);
        let counting = |vk: u32, scan: u32| {
            calls.set(calls.get() + 1);
            us_layout(vk, scan)
        };
        for vk in VKS {
            for shift in [false, true] {
                for ctrl in [false, true] {
                    calls.set(0);
                    let got = vk_to_key_with(vk, 0x1E, shift, ctrl, counting);
                    let fixed = fixed_key(vk, shift, ctrl);
                    if fixed == Fixed::Layout {
                        assert_eq!(calls.get(), 1, "vk={vk:#04x} 字符键要问一次布局");
                    } else {
                        assert_eq!(calls.get(), 0, "vk={vk:#04x} 固定键不该问布局");
                        assert_eq!(
                            got,
                            match fixed {
                                Fixed::Key(key) => Some(key),
                                _ => None,
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_fixed_table_matches_the_documented_keys() {
        // 字母与数字行走布局,固定表里没有它们。
        for vk in [0x41u32, 0x5A, 0x30, 0x39] {
            assert_eq!(fixed_key(vk, false, false), Fixed::Layout, "vk={vk:#04x}");
        }
        // 小键盘数字、空格、回车、Esc、方向与翻页、Home/End 都是固定键。
        assert_eq!(
            vk_to_key_with(0x60, 0, false, false, us_layout),
            Some(KeyMsg::Digit(0))
        );
        assert_eq!(
            vk_to_key_with(0x69, 0, false, false, us_layout),
            Some(KeyMsg::Digit(9))
        );
        assert_eq!(
            vk_to_key_with(0x20, 0, false, false, us_layout),
            Some(KeyMsg::Space)
        );
        assert_eq!(
            vk_to_key_with(0x0D, 0, false, false, us_layout),
            Some(KeyMsg::Enter)
        );
        assert_eq!(
            vk_to_key_with(0x1B, 0, false, false, us_layout),
            Some(KeyMsg::Esc)
        );
        assert_eq!(
            vk_to_key_with(0x26, 0, false, false, us_layout),
            Some(KeyMsg::Up)
        );
        assert_eq!(
            vk_to_key_with(0x28, 0, false, false, us_layout),
            Some(KeyMsg::Down)
        );
        assert_eq!(
            vk_to_key_with(0x24, 0, false, false, us_layout),
            Some(KeyMsg::Home)
        );
        assert_eq!(
            vk_to_key_with(0x23, 0, false, false, us_layout),
            Some(KeyMsg::End)
        );
        assert_eq!(
            vk_to_key_with(0x21, 0, false, false, us_layout),
            Some(KeyMsg::PageUp)
        );
        assert_eq!(
            vk_to_key_with(0x22, 0, false, false, us_layout),
            Some(KeyMsg::PageDown)
        );
        // 方向键与翻页键不受 Shift/Ctrl 影响(除段编辑)。
        for vk in [0x26u32, 0x28, 0x24, 0x23, 0x21, 0x22] {
            assert_eq!(
                vk_to_key_with(vk, 0, false, false, us_layout),
                vk_to_key_with(vk, 0, true, true, us_layout),
                "vk={vk:#04x} 不该被修饰键改写"
            );
        }
        // 只有裸 Tab 归输入法。
        assert_eq!(
            vk_to_key_with(0x09, 0, false, false, us_layout),
            Some(KeyMsg::Tab)
        );
        for (shift, ctrl) in [(true, false), (false, true), (true, true)] {
            assert_eq!(vk_to_key_with(0x09, 0, shift, ctrl, us_layout), None);
        }
        // Shift 交给布局翻译,固定表不参与。
        assert_eq!(
            vk_to_key_with(0x41, 0, true, false, us_layout),
            Some(KeyMsg::Letter('a')),
            "Shift 后的字母由布局给,平台层再按需大写"
        );
    }

    #[test]
    fn segment_keys_are_exactly_the_ctrl_rewrites() {
        for vk in VKS {
            let plain = fixed_key(vk, false, false);
            let with_ctrl = fixed_key(vk, false, true);
            if is_segment_key(vk) {
                assert_ne!(plain, with_ctrl, "vk={vk:#04x} 段编辑键要被 Ctrl 改写");
                assert!(
                    matches!(with_ctrl, Fixed::Key(key) if segment_variant(key)),
                    "vk={vk:#04x} 改写后要是段编辑键"
                );
                // Shift 不影响编辑键的归类。
                assert_eq!(fixed_key(vk, true, false), plain);
                assert_eq!(fixed_key(vk, true, true), with_ctrl);
            } else {
                // 除了段编辑键,Ctrl 只会把 Tab 改成直通;其余键的归类不动。
                assert!(
                    plain == with_ctrl || vk == 0x09,
                    "vk={vk:#04x} 不该被 Ctrl 改写"
                );
            }
        }
        assert!(is_segment_key(0x08));
        assert!(is_segment_key(0x2E));
        assert!(is_segment_key(0x25));
        assert!(is_segment_key(0x27));
        assert!(!is_segment_key(0x26));
        assert!(!is_segment_key(0x41));
    }

    #[test]
    fn us_fallback_covers_letters_digits_and_punctuation() {
        for vk in VKS {
            for shift in [false, true] {
                let key = us_key(vk, shift);
                assert_eq!(key, us_key(vk, shift), "vk={vk:#04x} 要确定");
                if (0x41..=0x5A).contains(&vk) {
                    let lower = (vk as u8 - b'A' + b'a') as char;
                    let expected = if shift {
                        lower.to_ascii_uppercase()
                    } else {
                        lower
                    };
                    assert_eq!(key, Some(KeyMsg::Letter(expected)), "vk={vk:#04x}");
                    continue;
                }
                if (0x30..=0x39).contains(&vk) {
                    let digit = (vk - 0x30) as u8;
                    let expected = if shift {
                        KeyMsg::Punct(US_SHIFTED_DIGITS[digit as usize])
                    } else {
                        KeyMsg::Digit(digit)
                    };
                    assert_eq!(key, Some(expected), "vk={vk:#04x}");
                    continue;
                }
                assert_eq!(
                    key,
                    US_PUNCT
                        .iter()
                        .find(|&&(code, ..)| code == vk)
                        .map(|&(_, plain, shifted)| KeyMsg::Punct(if shift {
                            shifted
                        } else {
                            plain
                        })),
                    "vk={vk:#04x} 标点表要一一对应"
                );
            }
        }
        // 标点表的两个方向都覆盖到了,不能只有一半。
        for &(vk, plain, shifted) in &US_PUNCT {
            assert_eq!(us_key(vk, false), Some(KeyMsg::Punct(plain)));
            assert_eq!(us_key(vk, true), Some(KeyMsg::Punct(shifted)));
        }
        assert_eq!(us_key(0x30, true), Some(KeyMsg::Punct(')')));
        assert_eq!(us_key(0x31, true), Some(KeyMsg::Punct('!')));
        assert_eq!(us_key(0x39, true), Some(KeyMsg::Punct('(')));
    }

    /// 参考模型:两个状态,直接写规则,不与实现共享代码。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Reference {
        armed: bool,
    }

    impl Reference {
        fn new() -> Self {
            Self { armed: false }
        }

        fn down(&mut self, vk: u32, command_mods: bool) {
            self.armed = vk == VK_SHIFT_CODE && !command_mods;
        }

        fn up(&mut self, vk: u32) -> bool {
            if vk == VK_SHIFT_CODE && self.armed {
                self.armed = false;
                true
            } else {
                false
            }
        }
    }

    /// `(按下, vk, command_mods)` / `(抬起, vk, _)`。
    #[derive(Clone, Copy, Debug)]
    enum Event {
        Down(u32, bool),
        Up(u32),
    }

    fn alphabet() -> [Event; 6] {
        [
            Event::Down(VK_SHIFT_CODE, false),
            Event::Down(VK_SHIFT_CODE, true),
            Event::Down(0x41, false),
            Event::Down(VK_CAPITAL_CODE, false),
            Event::Up(VK_SHIFT_CODE),
            Event::Up(0x41),
        ]
    }

    #[test]
    fn key_tap_matches_the_reference_for_every_short_sequence() {
        let events = alphabet();
        let base = events.len();
        let mut checked = 0usize;
        // 长度 0..=4 的所有序列(6 个事件):两个状态的完整覆盖。
        for len in 0..=4u32 {
            for code in 0..base.pow(len) {
                let mut rest = code;
                let mut picks = Vec::with_capacity(len as usize);
                for _ in 0..len {
                    picks.push(rest % base);
                    rest /= base;
                }
                picks.reverse();
                let tap = KeyTap::new();
                let mut reference = Reference::new();
                for &pick in &picks {
                    match events[pick] {
                        Event::Down(vk, command_mods) => {
                            tap.note_down_with(vk, command_mods);
                            reference.down(vk, command_mods);
                        }
                        Event::Up(vk) => {
                            assert_eq!(
                                tap.take_shift_tap(vk),
                                reference.up(vk),
                                "序列 {picks:?} 在抬起 vk={vk:#04x} 时不一致"
                            );
                        }
                    }
                    assert_eq!(
                        tap.armed.get(),
                        reference.armed,
                        "序列 {picks:?} 的内部状态跑偏"
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 1 + 6 + 36 + 216 + 1296, "长度 0..=4 穷举完");
    }

    #[test]
    fn key_tap_needs_an_unbroken_shift_press() {
        let tap = KeyTap::new();
        assert!(!tap.take_shift_tap(VK_SHIFT_CODE), "没按过就不算单击");
        tap.note_down_with(VK_SHIFT_CODE, false);
        tap.note_down_with(0x41, false);
        assert!(!tap.take_shift_tap(VK_SHIFT_CODE), "中间按过别的键");
        tap.note_down_with(VK_SHIFT_CODE, true);
        assert!(!tap.take_shift_tap(VK_SHIFT_CODE), "Ctrl+Shift 是快捷键");
        tap.note_down_with(VK_SHIFT_CODE, false);
        assert!(tap.take_shift_tap(VK_SHIFT_CODE), "干净的一次单击");
        assert!(!tap.take_shift_tap(VK_SHIFT_CODE), "同一按只算一次");
        // 非 Shift 抬起不会消费掉状态。
        tap.note_down_with(VK_SHIFT_CODE, false);
        assert!(!tap.take_shift_tap(0x41));
        assert!(tap.take_shift_tap(VK_SHIFT_CODE));
    }

    #[test]
    fn key_tap_can_be_a_thread_local_global() {
        // 与钩子线程、键汇的实际用法一致:`const` 构造放进 `thread_local!`。
        thread_local! {
            static TAP: KeyTap = const { KeyTap::new() };
        }
        TAP.with(|tap| {
            tap.note_down_with(VK_SHIFT_CODE, false);
            assert!(tap.take_shift_tap(VK_SHIFT_CODE));
            assert!(!tap.take_shift_tap(VK_SHIFT_CODE));
        });
    }
}
