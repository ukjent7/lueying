//! 只在按键回调中同步读。锁内只返回本次观测，锁外才发 Context 和 Snapshot。
use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::{Duration, Instant};

use lueying_protocol::{CapabilitySet, ContextPayload, ContextText, Request, v1::Operation};
use windows::Win32::Foundation::{E_NOTIMPL, HWND, S_OK};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::Variant::{VT_EMPTY, VT_UNKNOWN};
use windows::Win32::UI::Controls::EM_GETPASSWORDCHAR;
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, ITfContext, ITfEditSession, ITfEditSession_Impl, ITfInputScope, ITfRange,
    InputScope, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_E_NOPROVIDER, TF_ES_READ, TF_ES_SYNC,
    TF_SELECTION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetWindowLongW, GetWindowThreadProcessId, SendMessageW,
};
use windows::core::{IUnknown, Interface, Result, implement};

use crate::apartment::ApartmentState;
use crate::privacy::{Field, Focus, ProbeId, ProbePrivacy, Scope, left_limit, permits_proof};
use crate::service::{Shared, SharedClient};

/// 前台窗口本身不能证明焦点。要求同线程、TSF 顶层上下文一致、视图属于焦点窗口树。
pub(crate) fn focused(context: &ITfContext, shared: &Shared) -> Option<Focus> {
    let mgr = shared.thread_mgr.borrow().clone()?;
    let top = unsafe { mgr.GetFocus().ok()?.GetTop().ok()? };
    if top.as_raw() != context.as_raw() {
        return None;
    }
    let view = unsafe { context.GetActiveView().ok()?.GetWnd().ok()? };
    let hwnd = unsafe { GetFocus() };
    if hwnd.is_invalid()
        || view.is_invalid()
        || unsafe {
            GetWindowThreadProcessId(hwnd, None) != GetCurrentThreadId()
                || GetAncestor(hwnd, GA_ROOT) != GetForegroundWindow()
                || (view != hwnd
                    && !windows::Win32::UI::WindowsAndMessaging::IsChild(view, hwnd).as_bool())
        }
    {
        return None;
    }
    Some(Focus {
        context: context.as_raw() as usize,
        hwnd: hwnd.0 as usize,
    })
}

fn identity(context: &ITfContext, shared: &Shared) -> Option<ProbeId> {
    Some(ProbeId {
        focus: focused(context, shared)?,
        epoch: shared.context_epoch.get(),
        connection: shared.connection_epoch.get(),
        revision: shared.revision.get(),
    })
}

fn caps(client: &SharedClient) -> CapabilitySet {
    client
        .try_borrow()
        .ok()
        .and_then(|c| c.as_ref().map(|c| c.capabilities()))
        .unwrap_or_default()
}

#[derive(Default)]
struct Sample {
    privacy: ProbePrivacy,
    left: Option<String>,
    position: Option<u32>,
    selection_non_empty: bool,
}

#[implement(ITfEditSession, Agile = false)]
struct ContextProbe {
    state: ApartmentState<ContextProbeState>,
}

struct ContextProbeState {
    context: ITfContext,
    shared: Rc<Shared>,
    client: SharedClient,
    id: ProbeId,
    prefix: bool,
    open: Rc<Cell<bool>>,
    sample: Rc<Cell<Option<Sample>>>,
}

impl ITfEditSession_Impl for ContextProbe_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        self.state.call(|state| {
            if state.open.replace(false) {
                state.sample.set(
                    catch_unwind(AssertUnwindSafe(|| state.observe(ec)))
                        .ok()
                        .flatten(),
                );
            }
            Ok(())
        })
    }
}

impl ContextProbeState {
    fn observe(&self, ec: u32) -> Option<Sample> {
        let context = &self.context;
        if identity(context, &self.shared)? != self.id {
            return None;
        }
        let range = selection(context, ec);
        let privacy = field_privacy(context, ec, range.as_ref());
        let mut sample = Sample {
            privacy,
            ..Default::default()
        };
        if !self.prefix {
            return Some(sample);
        }
        let grant = caps(&self.client);
        if let Some(limit) = left_limit(privacy, grant) {
            let range = range?;
            let left = unsafe { range.Clone().ok()? };
            let mut shifted = 0;
            unsafe {
                left.Collapse(ec, TF_ANCHOR_START).ok()?;
                left.ShiftStart(ec, -(limit as i32), &mut shifted, std::ptr::null())
                    .ok()?;
            }
            // COM 可重入。扩展范围后再次核验，禁止旧文档/连接读取 GetText。
            if field_privacy(context, ec, Some(&left)) != privacy
                || identity(context, &self.shared)? != self.id
                || caps(&self.client) != grant
            {
                return None;
            }
            let mut buf = [0u16; 128];
            let mut n = 0;
            if unsafe { left.GetText(ec, 0, &mut buf[..limit], &mut n) }.is_ok()
                && n as usize <= limit
            {
                sample.left = Some(normalize_left(&buf[..n as usize], limit));
                if privacy == ProbePrivacy::Normal {
                    sample.selection_non_empty =
                        unsafe { range.IsEmpty(ec) }.is_ok_and(|v| !v.as_bool());
                    if permits_proof(privacy, grant)
                        && self.shared.paired_keys.get()
                        && let Some((start, 0)) = crate::ranges::extent(&range)
                    {
                        sample.position = Some(start);
                    }
                }
            }
        }
        Some(sample)
    }
}

fn sample_sync(
    context: &ITfContext,
    shared: &Rc<Shared>,
    client: &SharedClient,
    id: ProbeId,
    prefix: bool,
) -> Option<Sample> {
    let open = Rc::new(Cell::new(true));
    let sample = Rc::new(Cell::new(None));
    let edit: ITfEditSession = ContextProbe {
        state: ApartmentState::new(ContextProbeState {
            context: context.clone(),
            shared: shared.clone(),
            client: client.clone(),
            id,
            prefix,
            open: open.clone(),
            sample: sample.clone(),
        }),
    }
    .into();
    let success =
        unsafe { context.RequestEditSession(shared.tid.get(), &edit, TF_ES_SYNC | TF_ES_READ) }
            .is_ok_and(|hr| hr == S_OK);
    open.set(false);
    id.finish(identity(context, shared), success, sample.take())
}

/// 模式快捷键也要核对密码范围，但不需要读取任何正文。
pub(crate) fn shortcut_privacy(
    context: &ITfContext,
    shared: &Rc<Shared>,
    client: &SharedClient,
) -> Option<ProbePrivacy> {
    let id = identity(context, shared)?;
    let privacy = sample_sync(context, shared, client, id, false)?.privacy;
    if shared
        .input_focus
        .get()
        .is_some_and(|previous| previous != id.focus || shared.privacy.get() != privacy)
    {
        return None;
    }
    Some(privacy)
}

/// 失败时没有异步补读，也不会复用上一个光标的左文。
pub(crate) fn before_key(
    context: &ITfContext,
    shared: &Rc<Shared>,
    client: &SharedClient,
) -> std::result::Result<(), ProbePrivacy> {
    let denied = ProbePrivacy::Unknown;
    let id = identity(context, shared).ok_or(denied)?;
    let grant = caps(client);
    if !grant.contains(CapabilitySet::BASIC_INPUT) {
        return Err(denied);
    }
    let ticket = shared.begin_callback(
        crate::writeback::CallbackKind::Key,
        crate::writeback::KEY_CALLBACK_BUDGET_MS,
    );
    let deadline =
        Instant::now() + Duration::from_millis(ticket.remaining_ms(crate::client::now_ms()));
    if !shared.receipts.borrow().is_empty() {
        // 证明属于上一批。先核实仍是原焦点的普通范围，严禁借新窗口确认。
        let privacy = sample_sync(context, shared, client, id, false)
            .ok_or(denied)?
            .privacy;
        if privacy != ProbePrivacy::Normal || shared.input_focus.get() != Some(id.focus) {
            return Err(if privacy == ProbePrivacy::Private {
                privacy
            } else {
                denied
            });
        }
        crate::poll::flush_receipts(shared, client, deadline);
        if !shared.receipts.borrow().is_empty()
            || identity(context, shared) != Some(id)
            || caps(client) != grant
            || Instant::now() >= deadline
        {
            return Err(denied);
        }
    }
    let continuing = shared.input_in_progress();
    let observed = sample_sync(context, shared, client, id, !continuing).ok_or(denied)?;
    if !observed.privacy.allows_composition() {
        return Err(observed.privacy);
    }
    if caps(client) != grant
        || continuing != shared.input_in_progress()
        || Instant::now() >= deadline
    {
        return Err(denied);
    }
    if continuing {
        // 连击只核验范围，不能覆盖未完成的上屏证明或改变正在求解的前缀。
        return (shared.input_focus.get() == Some(id.focus)
            && shared.privacy.get() == observed.privacy)
            .then_some(())
            .ok_or(denied);
    }
    let sequence = shared.next_context_sequence();
    let session = shared.session;
    shared.clear_ranges();
    let mut guard = client.borrow_mut();
    let connection = guard.as_mut().ok_or(denied)?;
    let privacy = if observed.privacy == ProbePrivacy::ContextOnly && observed.left.is_none() {
        ProbePrivacy::Unknown
    } else {
        observed.privacy
    };
    let request = Request::Context {
        session,
        payload: ContextPayload {
            left: ContextText::from_known(observed.left),
            privacy,
            epoch: id.epoch,
            sequence,
            anchor_revision: sequence,
            selection_non_empty: observed.selection_non_empty,
            ..Default::default()
        },
    };
    // 从提交 Context 开始，后续任一失败都必须通知服务端清除本次观测。
    shared.input_focus.set(Some(id.focus));
    let reply = connection
        .request_until(&request, deadline)
        .reply()
        .ok_or(denied)?;
    if !reply.preedit.is_empty() || Instant::now() >= deadline {
        return Err(denied);
    }
    if let Some(position) = observed.position
        && reply.chinese
    {
        let document = id.epoch.wrapping_add(1);
        connection
            .request_until(
                &Request::V1 {
                    session,
                    op: Operation::Snapshot {
                        document,
                        revision: id.revision,
                        anchor: sequence,
                        position,
                    },
                },
                deadline,
            )
            .reply()
            .ok_or(denied)?;
        shared.anchor.set(Some(crate::ranges::Anchor {
            context: id.focus.context,
            document,
            revision: id.revision,
            anchor: sequence,
            position,
        }));
    }
    drop(guard);
    if identity(context, shared) != Some(id) || caps(client) != grant || Instant::now() >= deadline
    {
        return Err(denied);
    }
    shared.privacy.set(observed.privacy);
    Ok(())
}

fn selection(context: &ITfContext, ec: u32) -> Option<ITfRange> {
    let mut selected = [TF_SELECTION::default()];
    let mut fetched = 0;
    unsafe {
        context
            .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selected, &mut fetched)
            .ok()?
    };
    let range = unsafe { ManuallyDrop::take(&mut selected[0].range) }?;
    (fetched == 1).then_some(range)
}

pub(crate) fn current_privacy(context: &ITfContext, ec: u32) -> ProbePrivacy {
    field_privacy(context, ec, selection(context, ec).as_ref())
}

fn field_privacy(context: &ITfContext, ec: u32, range: Option<&ITfRange>) -> ProbePrivacy {
    let keyboard = crate::context::keyboard(context);
    if keyboard == crate::privacy::Keyboard::Disabled {
        return ProbePrivacy::Private;
    }
    let scope = range
        .and_then(|r| input_scope(context, ec, r))
        .unwrap_or(Scope::Invalid);
    if scope == Scope::Private {
        return ProbePrivacy::Private;
    }
    let view = unsafe { context.GetActiveView().and_then(|view| view.GetWnd()) }.ok();
    let field = native_field(unsafe { GetFocus() }, view);
    if view.is_none() && field != Field::Password {
        return ProbePrivacy::Unknown;
    }
    keyboard.restrict(scope.privacy(field))
}

fn native_field(hwnd: HWND, view: Option<HWND>) -> Field {
    let mut name = [0; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut name) };
    if len <= 0 {
        return Field::Unverified;
    }
    let class = String::from_utf16_lossy(&name[..len as usize]);
    let edit = class.eq_ignore_ascii_case("Edit");
    if !edit && !class.to_ascii_lowercase().starts_with("richedit") {
        return Field::Other;
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
    // 掩码独立于样式查询。只有精确匹配焦点的标准 Edit 能补证。
    Field::edit(
        style & ES_PASSWORD != 0,
        unsafe { SendMessageW(hwnd, EM_GETPASSWORDCHAR, None, None) }.0 != 0,
        style != 0,
        edit && view == Some(hwnd),
    )
}

fn input_scope(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<Scope> {
    let value = match unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE) }
        .and_then(|property| unsafe { property.GetValue(ec, range) })
    {
        Ok(value) => value,
        Err(e) if matches!(e.code(), E_NOTIMPL | TF_E_NOPROVIDER) => return Some(Scope::Missing),
        Err(_) => return None,
    };
    match value.vt() {
        VT_EMPTY => return Some(Scope::Missing),
        VT_UNKNOWN => {}
        _ => return None,
    }
    let scope: ITfInputScope = IUnknown::try_from(&value).ok()?.cast().ok()?;
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0;
    unsafe { scope.GetInputScopes(&mut scopes, &mut count) }.ok()?;
    let result = if count == 0 {
        Scope::Missing
    } else if scopes.is_null() || count > 256 {
        Scope::Invalid
    } else {
        let list = unsafe { std::slice::from_raw_parts(scopes, count as usize) };
        Scope::classify(list.iter().map(|scope| scope.0))
    };
    unsafe { CoTaskMemFree(Some(scopes.cast())) };
    Some(result)
}

/// 控制字符归一化为空格;换行、制表、中文/英文标点与合法 Unicode 保留。
fn normalize_left(units: &[u16], keep: usize) -> String {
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
    text.chars().skip(count - keep).collect()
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

pub(crate) fn can_read(shared: &Shared, client: &SharedClient) -> bool {
    left_limit(shared.privacy.get(), caps(client)).is_some()
}

pub(crate) fn write_allowed(
    context: &ITfContext,
    shared: &Shared,
    client: &SharedClient,
    ec: u32,
    epoch: u64,
) -> bool {
    let privacy = shared.privacy.get();
    if epoch != shared.context_epoch.get() || !privacy.allows_composition() {
        return false;
    }
    let Some(focus) = shared.input_focus.get() else {
        return false;
    };
    let Some(id) = identity(context, shared) else {
        return false;
    };
    id.focus == focus
        && id.epoch == epoch
        && current_privacy(context, ec) == privacy
        && identity(context, shared) == Some(id)
        && shared.privacy.get() == privacy
        && caps(client).contains(CapabilitySet::BASIC_INPUT)
}
