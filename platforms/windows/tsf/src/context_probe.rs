//! 读光标两侧文本,组合开始时上报给 Server。
//!
//! 只用异步只读编辑会话:沉浸式应用的文本存区跨进程,同步会话会卡宿主。
//! 左文与右文从同一个原始 Range 独立 Clone 后分别读取;左侧为空或失败
//! 不终止右侧。组合开始前的预采集让首键尽量带着上下文。
//!
//! 编辑锚点固定为「左文取 `TF_ANCHOR_START` 往前、右文取 `TF_ANCHOR_END`
//! 往后」:选区存在时,两个锚点之间的文本就是**即将被替换的选区**。它既不
//! 属于左文也不属于右文,永远不进 `right`。选区是否非空只作为一个布尔位
//! (`selection_non_empty`)上报,被选中的正文本身绝不过管道。

use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use lueying_protocol::{ContextPayload, ContextText, Request};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VT_UNKNOWN;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, IS_ALPHANUMERIC_PIN, IS_NUMERIC_PASSWORD, IS_NUMERIC_PIN, IS_PASSWORD,
    IS_PRIVATE, ITfContext, ITfEditSession, ITfEditSession_Impl, ITfInputScope, ITfRange,
    InputScope, TF_ANCHOR_END, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_ES_READ, TF_SELECTION,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::{IUnknown, Interface, Result, implement};

use crate::apartment::ApartmentState;
use crate::log;
use crate::privacy::ProbePrivacy;
use crate::service::{Shared, SharedClient};

/// 左文保留字符数;与蓝图 9.1 的 128 字窗口一致。
const KEEP_LEFT: usize = 128;
/// 右文保留字符数;与蓝图 9.1 的 64 字窗口一致。
const KEEP_RIGHT: usize = 64;

/// 在当前文档上排一次左邻文本读取;已有读取在途时跳过。
pub(crate) fn request(
    context: &ITfContext,
    client_id: u32,
    session: u64,
    shared: Rc<Shared>,
    client: SharedClient,
) {
    if shared.composing() || shared.probing.replace(true) {
        return;
    }
    let epoch = shared.context_epoch.get();
    let sequence = shared.next_context_sequence();
    let edit: ITfEditSession = ContextProbe {
        state: ApartmentState::new(ContextProbeState {
            context: context.clone(),
            shared: shared.clone(),
            client,
            session,
            epoch,
            sequence,
        }),
    }
    .into();
    let requested =
        unsafe { context.RequestEditSession(client_id, &edit, TF_ES_READ) }.and_then(|hr| hr.ok());
    if requested.is_err() {
        shared.probing.set(false);
    }
}

#[implement(ITfEditSession, Agile = false)]
struct ContextProbe {
    state: ApartmentState<ContextProbeState>,
}

struct ContextProbeState {
    context: ITfContext,
    shared: Rc<Shared>,
    client: SharedClient,
    session: u64,
    epoch: u64,
    sequence: u64,
}

impl ITfEditSession_Impl for ContextProbe_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        self.state.call(|state| {
            state.shared.probing.set(false);
            if state.shared.context_epoch.get() != state.epoch {
                return Ok(());
            }
            // v6 授权与本地焦点隐私必须在读正文之前核实:未授权的连接、
            // 已切换的焦点/文档一律按 Unknown 只发状态,绝不读左右文。
            let authorized = match state.client.try_borrow() {
                Ok(guard) => guard.as_ref().is_some_and(|client| {
                    client.can_probe() && client.authorization().permits_outbound()
                }),
                Err(_) => false,
            };
            // 焦点代已在上面的 epoch 检查里;这里只要求当前上下文仍有
            // 活的焦点窗口(活跃视图/线程焦点/前台窗口三者之一)。
            let focus_alive = state.focus_target().is_some();
            // 探测失败、返回异常或 panic 一律按 Unknown(fail-closed):
            // 不读宿主正文,也不把它当成普通范围放行。
            let privacy = if authorized && focus_alive {
                match catch_unwind(AssertUnwindSafe(|| state.privacy(ec))) {
                    Ok(privacy) => privacy,
                    Err(_) => {
                        log("输入范围读取 panic(已兜住)");
                        ProbePrivacy::Unknown
                    }
                }
            } else {
                ProbePrivacy::Unknown
            };
            state.shared.privacy.set(privacy);
            // 私密/未知范围不读两侧正文,也不让它们进入重排上下文。
            let reads_host = authorized && focus_alive && privacy.reads_host();
            let (left, right) = if reads_host {
                let left = match catch_unwind(AssertUnwindSafe(|| state.read_side(ec, false))) {
                    Ok(side) => side,
                    Err(_) => {
                        log("左邻文本读取 panic(已兜住)");
                        None
                    }
                };
                // 左侧为空不允许终止右侧读取。右侧独立 Clone、独立失败。
                let right = match catch_unwind(AssertUnwindSafe(|| state.read_side(ec, true))) {
                    Ok(side) => side,
                    Err(_) => {
                        log("右邻文本读取 panic(已兜住)");
                        None
                    }
                };
                (left, right)
            } else {
                (None, None)
            };
            let fallback_left = reads_host && left.is_none();
            let fallback_right = reads_host && right.is_none();
            // 选区是否非空:只回答一个布尔位,不读选区正文。私密/未知范围、
            // 拿不到选区或 `IsEmpty` 失败一律按「没有选区」处理(fail-closed)。
            let selection_non_empty = reads_host
                && match catch_unwind(AssertUnwindSafe(|| state.selection_non_empty(ec))) {
                    Ok(non_empty) => non_empty,
                    Err(_) => {
                        log("选区探测 panic(已兜住)");
                        false
                    }
                };
            let hwnd = if fallback_left || fallback_right {
                state.focus_hwnd()
            } else {
                0
            };
            if reads_host
                && (!state.shared.receipts.borrow().is_empty()
                    || (state.shared.anchor.get().is_some() && state.shared.composing()))
            {
                return Ok(());
            }
            let anchor = if reads_host
                && crate::client::v6_enabled()
                && state.shared.paired_keys.get()
                && !state.shared.composing()
            {
                crate::edit::caret_acp(&state.context, ec).map(|position| crate::ranges::Anchor {
                    context: state.context.as_raw() as usize,
                    document: state.epoch.wrapping_add(1),
                    revision: state.shared.revision.get(),
                    anchor: state.sequence,
                    position,
                })
            } else {
                None
            };
            state.shared.clear_ranges();
            let mut guard = state.client.borrow_mut();
            if let Some(client) = guard.as_mut() {
                let context_reply = client.round_trip(&Request::Context {
                    session: state.session,
                    payload: ContextPayload {
                        left: ContextText::from_known(left),
                        right: ContextText::from_known(right),
                        // v5 三态原样上报;Unknown 不再被伪装成普通范围。
                        privacy: privacy.wire(),
                        hwnd,
                        epoch: state.epoch,
                        sequence: state.sequence,
                        anchor_revision: state.sequence,
                        fallback_left,
                        fallback_right,
                        selection_non_empty,
                    },
                });
                if context_reply.is_some_and(|r| r.preedit.is_empty())
                    && let Some(a) = anchor
                    && client
                        .round_trip(&Request::V1 {
                            session: state.session,
                            op: lueying_protocol::v1::Operation::Snapshot {
                                document: a.document,
                                revision: a.revision,
                                anchor: a.anchor,
                                position: a.position,
                            },
                        })
                        .is_some()
                {
                    state.shared.anchor.set(Some(a));
                }
            }
            Ok(())
        })
    }
}

impl ContextProbeState {
    /// 当前选区/组句所在的 range;输入范围属性挂在这段文本上。
    fn range(&self, ec: u32) -> Option<ITfRange> {
        match self.shared.composition.borrow().clone() {
            Some(composition) => unsafe { composition.GetRange().ok() },
            None => self.selection_range(ec),
        }
    }

    /// 宿主当前选区本身(不看组句)。没有选区或读取失败时返回 `None`。
    fn selection_range(&self, ec: u32) -> Option<ITfRange> {
        let mut selection = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        unsafe {
            self.context
                .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
                .ok()?;
        }
        if fetched == 0 {
            return None;
        }
        // `TF_SELECTION::range` 是 `ManuallyDrop<Option<ITfRange>>`;拿走之后
        // 由调用方释放。
        let range = unsafe { ManuallyDrop::take(&mut selection[0].range) }?;
        Some(range)
    }

    /// 当前宿主选区是否非空。
    ///
    /// 只回答一个布尔位,**绝不**读选区正文:被替换的选区文本在上屏后不再
    /// 存在,不能当成仍然存在的右文。组句自己的范围不算宿主选区(组句期间
    /// 直接报 `false`),拿不到选区或 `IsEmpty` 失败也一律按「空」处理
    /// (fail-closed)。
    fn selection_non_empty(&self, ec: u32) -> bool {
        // 本 IME 的组句占着选区:那不是用户选的待替换正文。
        if self.shared.composition.borrow().is_some() {
            return false;
        }
        let Some(range) = self.selection_range(ec) else {
            return false;
        };
        unsafe { range.IsEmpty(ec) }
            .map(|is_empty| !is_empty.as_bool())
            .unwrap_or(false)
    }

    fn privacy(&self, ec: u32) -> ProbePrivacy {
        let Some(range) = self.range(ec) else {
            // 拿不到输入范围就无从证明是普通范围。
            return ProbePrivacy::Unknown;
        };
        ProbePrivacy::from_scope(input_scope_private(&self.context, ec, &range))
    }

    /// 读一侧正文。`right` 为真时从 Range 终点向后读,否则从起点向前读。
    /// 返回 `None` 表示这一侧读取失败,`Some("")` 表示确认该侧为空。
    ///
    /// 锚点固定:左文`Collapse(TF_ANCHOR_START)` 后向前扩 `KEEP_LEFT` 字,
    /// 右文`Collapse(TF_ANCHOR_END)` 后向后扩 `KEEP_RIGHT` 字。选区存在时
    /// Range 本身就是选区,因此**选区内部的文本永远不会进入 `right`**:右文
    /// 只能从选区终点之后开始读。
    fn read_side(&self, ec: u32, right: bool) -> Option<String> {
        let range = self.range(ec)?;
        let range = unsafe { range.Clone().ok()? };
        let keep = if right { KEEP_RIGHT } else { KEEP_LEFT };
        if right {
            unsafe { range.Collapse(ec, TF_ANCHOR_END).ok()? };
            let mut shifted = 0i32;
            unsafe {
                range
                    .ShiftEnd(ec, keep as i32, &mut shifted, std::ptr::null())
                    .ok()?;
            }
        } else {
            unsafe { range.Collapse(ec, TF_ANCHOR_START).ok()? };
            let mut shifted = 0i32;
            unsafe {
                range
                    .ShiftStart(ec, -(keep as i32), &mut shifted, std::ptr::null())
                    .ok()?;
            }
        }
        let mut buf = vec![0u16; keep.saturating_mul(2)];
        let mut count = 0u32;
        unsafe { range.GetText(ec, 0, &mut buf, &mut count).ok()? };
        let count = (count as usize).min(buf.len());
        Some(normalize_side(&buf[..count], keep, right))
    }

    /// 焦点窗口句柄。活跃视图拿不到时退回线程焦点,再退回前台窗口;
    /// Server 端还会按会话进程号与焦点代次过滤,避免读到别的应用。
    fn focus_target(&self) -> Option<u64> {
        let hwnd = unsafe { self.context.GetActiveView() }
            .and_then(|view| unsafe { view.GetWnd() })
            .ok()
            .filter(|hwnd| !hwnd.is_invalid())
            .or_else(|| {
                let focus = unsafe { GetFocus() };
                if focus.is_invalid() {
                    let foreground = unsafe { GetForegroundWindow() };
                    (!foreground.is_invalid()).then_some(foreground)
                } else {
                    Some(focus)
                }
            })?;
        Some(hwnd.0 as usize as u64)
    }

    fn focus_hwnd(&self) -> u64 {
        self.focus_target().unwrap_or(0)
    }
}

/// 控制字符归一化为空格;换行、制表、中文/英文标点与合法 Unicode 保留。
/// 左侧留末尾 `keep` 字,右侧留开头 `keep` 字。
fn normalize_side(units: &[u16], keep: usize, from_start: bool) -> String {
    let decoded = decode_utf16_clean(units);
    let text: String = decoded
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let count = text.chars().count();
    if count <= keep {
        return text;
    }
    if from_start {
        text.chars().take(keep).collect()
    } else {
        text.chars().skip(count - keep).collect()
    }
}

/// 只解码完整的 UTF-16 标量;Range 截断产生的孤立代理项直接剥离,
/// 避免向语言模型注入 U+FFFD。
fn decode_utf16_clean(units: &[u16]) -> String {
    let mut out = String::with_capacity(units.len());
    let mut at = 0;
    while at < units.len() {
        let unit = units[at];
        if (0xD800..=0xDBFF).contains(&unit) {
            if let Some(&low) = units.get(at + 1)
                && (0xDC00..=0xDFFF).contains(&low)
            {
                if let Some(ch) = char::from_u32(
                    0x10000 + ((u32::from(unit) - 0xD800) << 10) + (u32::from(low) - 0xDC00),
                ) {
                    out.push(ch);
                }
                at += 2;
                continue;
            }
            at += 1;
            continue;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            at += 1;
            continue;
        }
        if let Some(ch) = char::from_u32(u32::from(unit)) {
            out.push(ch);
        }
        at += 1;
    }
    out
}

/// `GUID_PROP_INPUTSCOPE` 是否包含 `IS_PRIVATE`。
/// 读取失败或返回类型异常时返回 `None`,由调用方按 `Unknown` fail-closed。
fn input_scope_private(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<bool> {
    const SECRET_SCOPES: [InputScope; 5] = [
        IS_PASSWORD,
        IS_PRIVATE,
        IS_NUMERIC_PASSWORD,
        IS_NUMERIC_PIN,
        IS_ALPHANUMERIC_PIN,
    ];
    // 输入范围是应用设置的属性;Chromium 用 IS_PRIVATE 标记密码框与无痕窗口。
    let property = unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE) }.ok()?;
    let value = unsafe { property.GetValue(ec, range) }.ok()?;
    if value.vt() != VT_UNKNOWN {
        // 属性存在但类型异常:不能据此证明是普通范围。
        return None;
    }
    let scope: ITfInputScope = IUnknown::try_from(&value).ok()?.cast().ok()?;
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe { scope.GetInputScopes(&mut scopes, &mut count) }.ok()?;
    // 拿不到任何 scope 标签时无法证明是普通范围,按 Unknown 处理。
    let private = if scopes.is_null() || count == 0 {
        None
    } else {
        let list = unsafe { std::slice::from_raw_parts(scopes, count as usize) };
        Some(list.iter().any(|scope| SECRET_SCOPES.contains(scope)))
    };
    if !scopes.is_null() {
        unsafe { CoTaskMemFree(Some(scopes as *const core::ffi::c_void)) };
    }
    private
}
