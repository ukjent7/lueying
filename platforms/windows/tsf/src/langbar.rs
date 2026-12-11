//! `GUID_LBI_INPUTMODE` 语言栏按钮:显示中/英(大写锁定显示 A),左键切模式,
//! 右键菜单打开设置。Win10/11 的输入指示器只认这个按钮,写好转换模式
//! compartment 不会自动出现中英状态。

use std::rc::Rc;

use lueying_protocol::Request;
use windows::Win32::Foundation::{COLORREF, E_FAIL, E_INVALIDARG, E_NOINTERFACE, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACKNESS, CLIP_DEFAULT_PRECIS,
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
    DrawTextW, FW_BOLD, GdiFlush, HDC, OUT_DEFAULT_PRECIS, PatBlt, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::TextServices::{
    GUID_LBI_INPUTMODE, ITfLangBarItem_Impl, ITfLangBarItemButton, ITfLangBarItemButton_Impl,
    ITfLangBarItemMgr, ITfLangBarItemSink, ITfMenu, ITfSource, ITfSource_Impl, ITfThreadMgr,
    TF_LANGBARITEMINFO, TF_LBI_CLK_RIGHT, TF_LBI_STYLE_BTN_BUTTON, TfLBIClick,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyMenu, GetForegroundWindow, HICON,
    ICONINFO, MB_ICONINFORMATION, MB_OK, MF_SEPARATOR, MF_STRING, MessageBoxW, TPM_NONOTIFY,
    TPM_RETURNCMD, TrackPopupMenu,
};
use windows::core::{BOOL, BSTR, GUID, HSTRING, Interface, PCWSTR, Ref, Result, implement, w};

use crate::apartment::ApartmentState;
use crate::log;
use crate::service::{Shared, SharedClient, request_with};
use lueying_win_keys as keys;

const MENU_TOGGLE: u32 = 1;
const MENU_PUNCT: u32 = 2;
const MENU_SETTINGS: u32 = 3;
const MENU_ABOUT: u32 = 4;

/// 登记语言栏按钮;拿不到管理器时返回 `None`(不影响打字)。
pub(crate) fn add(
    shared: Rc<Shared>,
    client: SharedClient,
    thread_mgr: &ITfThreadMgr,
) -> Option<ITfLangBarItemButton> {
    let button: ITfLangBarItemButton = ModeButton {
        state: ApartmentState::new(ModeButtonState { shared, client }),
    }
    .into();
    let manager: ITfLangBarItemMgr = thread_mgr.cast().ok()?;
    if let Err(error) = unsafe { manager.AddItem(&button) } {
        log(&format!("登记中英指示器失败: {error}"));
        return None;
    }
    Some(button)
}

pub(crate) fn remove(button: &ITfLangBarItemButton, thread_mgr: Option<&ITfThreadMgr>) {
    let Some(thread_mgr) = thread_mgr else {
        return;
    };
    if let Ok(manager) = thread_mgr.cast::<ITfLangBarItemMgr>() {
        let _ = unsafe { manager.RemoveItem(button) };
    }
}

#[implement(ITfLangBarItemButton, ITfSource, Agile = false)]
struct ModeButton {
    state: ApartmentState<ModeButtonState>,
}

struct ModeButtonState {
    shared: Rc<Shared>,
    client: SharedClient,
}

impl ModeButtonState {
    fn label(&self) -> &'static str {
        if keys::caps_on() {
            "A"
        } else if self.shared.chinese.get() {
            "中"
        } else {
            "英"
        }
    }

    fn toggle(&self) {
        // 语言栏按钮不受「Shift 单击切换」开关限制。
        let Some(reply) = request_with(
            &self.client,
            &self.shared,
            Request::ToggleMode {
                session: self.shared.session,
            },
        ) else {
            return;
        };
        // 组合中切模式会先原样上屏拼音;点语言栏时也要写进文档。
        crate::service::apply_reply(&self.shared, &self.client, &reply);
    }

    fn open_settings() {
        let Some(dir) =
            crate::module_path_file().and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        else {
            return;
        };
        let exe = dir.join("lueying-settings.exe");
        if let Err(error) = std::process::Command::new(&exe).spawn() {
            log(&format!("启动设置失败 {}: {error}", exe.display()));
        }
    }

    fn about() {
        let text = HSTRING::from(format!(
            "掠影 {}\nGPL-3.0-or-later\n\n词典:掠影词典",
            Self::installed_version()
        ));
        let caption = HSTRING::from("关于掠影");
        let owner = unsafe { GetForegroundWindow() };
        unsafe {
            MessageBoxW(
                (!owner.is_invalid()).then_some(owner),
                &text,
                &caption,
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    /// 发布版本以安装目录的 `version.txt` 为准;tag 构建不要求同步改 Cargo 包版本。
    fn installed_version() -> String {
        crate::module_path_file()
            .and_then(|path| path.parent().map(|dir| dir.join("version.txt")))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
    }

    /// 右键自己弹菜单;不依赖语言栏是否转发 `InitMenu`。
    fn popup(&self, point: POINT) {
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let toggle = HSTRING::from("切换中/英");
        let punct = HSTRING::from("切换中文标点(Ctrl+.)");
        let settings = HSTRING::from("设置…");
        let about = HSTRING::from("关于掠影…");
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE as usize, &toggle);
            let _ = AppendMenuW(menu, MF_STRING, MENU_PUNCT as usize, &punct);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS as usize, &settings);
            let _ = AppendMenuW(menu, MF_STRING, MENU_ABOUT as usize, &about);
        }
        let command = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                None,
                GetForegroundWindow(),
                None,
            )
        };
        unsafe {
            let _ = DestroyMenu(menu);
        }
        match command.0 as u32 {
            MENU_TOGGLE => self.toggle(),
            MENU_PUNCT => {
                let _ = request_with(&self.client, &self.shared, Request::TogglePunct);
            }
            MENU_SETTINGS => Self::open_settings(),
            MENU_ABOUT => Self::about(),
            _ => {}
        }
    }
}

impl ITfLangBarItem_Impl for ModeButton_Impl {
    fn GetInfo(&self, pinfo: *mut TF_LANGBARITEMINFO) -> Result<()> {
        if pinfo.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let info = unsafe { &mut *pinfo };
        info.clsidService = crate::CLSID_IME;
        info.guidItem = GUID_LBI_INPUTMODE;
        info.dwStyle = TF_LBI_STYLE_BTN_BUTTON;
        info.ulSort = 0;
        // 结构体由系统分配,没写的字节可能是垃圾;先清零再拷描述。
        info.szDescription = [0; 32];
        let description: Vec<u16> = "掠影中英模式".encode_utf16().collect();
        let len = description.len().min(info.szDescription.len());
        info.szDescription[..len].copy_from_slice(&description[..len]);
        Ok(())
    }

    fn GetStatus(&self) -> Result<u32> {
        Ok(0)
    }

    fn Show(&self, _fshow: BOOL) -> Result<()> {
        Ok(())
    }

    fn GetTooltipString(&self) -> Result<BSTR> {
        Ok(BSTR::from("掠影(Shift 切换中/英)"))
    }
}

impl ITfLangBarItemButton_Impl for ModeButton_Impl {
    fn OnClick(&self, click: TfLBIClick, pt: &POINT, _prcarea: *const RECT) -> Result<()> {
        self.state.call(|state| {
            if click == TF_LBI_CLK_RIGHT {
                state.popup(*pt);
            } else {
                state.toggle();
            }
            Ok(())
        })
    }

    fn InitMenu(&self, _pmenu: Ref<ITfMenu>) -> Result<()> {
        Ok(())
    }

    fn OnMenuSelect(&self, _wid: u32) -> Result<()> {
        Ok(())
    }

    fn GetIcon(&self) -> Result<HICON> {
        self.state
            .call(|state| icon(state.label()).ok_or_else(|| windows::core::Error::from(E_FAIL)))
    }

    fn GetText(&self) -> Result<BSTR> {
        self.state.call(|state| Ok(BSTR::from(state.label())))
    }
}

impl ITfSource_Impl for ModeButton_Impl {
    fn AdviseSink(&self, riid: *const GUID, punk: Ref<windows::core::IUnknown>) -> Result<u32> {
        self.state.call(|state| {
            if riid.is_null() {
                return Err(E_INVALIDARG.into());
            }
            if unsafe { *riid } != ITfLangBarItemSink::IID {
                return Err(E_NOINTERFACE.into());
            }
            let sink: ITfLangBarItemSink = punk.ok()?.cast()?;
            *state.shared.langbar_sink.borrow_mut() = Some(sink);
            Ok(1)
        })
    }

    fn UnadviseSink(&self, _cookie: u32) -> Result<()> {
        self.state.call(|state| {
            state.shared.langbar_sink.borrow_mut().take();
            Ok(())
        })
    }
}

const ICON_SIZE: i32 = 16;

/// 任务栏跟随 Windows 模式,而不是应用模式。
fn taskbar_is_dark() -> bool {
    let mut light = 0u32;
    let mut size = std::mem::size_of_val(&light) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::addr_of_mut!(light).cast()),
            Some(&mut size),
        )
    };
    !status.is_ok() || light == 0
}

/// 透明模式图标,只显示「中 / 英 / A」。
fn icon(label: &str) -> Option<HICON> {
    unsafe {
        let memory = CreateCompatibleDC(None);
        if memory.is_invalid() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: ICON_SIZE,
                biHeight: -ICON_SIZE,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(color) = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0)
        else {
            let _ = DeleteDC(memory);
            return None;
        };
        let old_bitmap = SelectObject(memory, color.into());
        let drawn = !old_bitmap.is_invalid() && draw_glyph(memory, label);
        let _ = DeleteDC(memory);
        let result = if drawn {
            let pixels = std::slice::from_raw_parts_mut(
                bits.cast::<[u8; 4]>(),
                (ICON_SIZE * ICON_SIZE) as usize,
            );
            let white_text = taskbar_is_dark();
            // GDI 的灰度是字形覆盖率。用它作 alpha,背景像素就完全透明。
            for pixel in pixels {
                let alpha = pixel[0];
                let shade = if white_text { alpha } else { 0 };
                *pixel = [shade, shade, shade, alpha];
            }

            // 32 位图标用 alpha 合成。CreateBitmap 仍需要 1bpp 掩码,16 像素每行一个 u16。
            let mask_bits = [0u16; ICON_SIZE as usize];
            let mask = CreateBitmap(ICON_SIZE, ICON_SIZE, 1, 1, Some(mask_bits.as_ptr().cast()));
            let result = CreateIconIndirect(&ICONINFO {
                fIcon: BOOL(1),
                hbmMask: mask,
                hbmColor: color,
                ..Default::default()
            })
            .ok();
            let _ = DeleteObject(mask.into());
            result
        } else {
            None
        };
        let _ = DeleteObject(color.into());
        result
    }
}

fn draw_glyph(memory: HDC, label: &str) -> bool {
    unsafe {
        if !PatBlt(memory, 0, 0, ICON_SIZE, ICON_SIZE, BLACKNESS).as_bool() {
            return false;
        }
        let font = CreateFontW(
            -12,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            u32::from(DEFAULT_PITCH.0),
            w!("Microsoft YaHei"),
        );
        if font.is_invalid() {
            return false;
        }
        let old_font = SelectObject(memory, font.into());
        SetBkMode(memory, TRANSPARENT);
        SetTextColor(memory, COLORREF(0x00ff_ffff));
        let mut text: Vec<u16> = label.encode_utf16().collect();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: ICON_SIZE,
            bottom: ICON_SIZE,
        };
        let drawn = DrawTextW(
            memory,
            &mut text,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        ) != 0;
        SelectObject(memory, old_font);
        let _ = DeleteObject(font.into());
        GdiFlush().as_bool() && drawn
    }
}
