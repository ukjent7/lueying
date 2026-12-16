//! UI Automation 读取。TSF 在 Office/自绘宿主上常读不到文本,由一条 MTA 线程
//! 用 TextPattern 取光标前 128 字;扩展的「选中文字」也在它上面读。查询不占管道与
//! 界面线程,UIA 自身带连接/事务超时,失败只丢本次结果。

use std::ffi::c_void;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use lueying_core::CONTEXT_KEEP;
use lueying_ext::host::Done;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationTextPattern2, IUIAutomationTextRange, TextPatternRangeEndpoint_End,
    TextPatternRangeEndpoint_Start, TextUnit_Character, UIA_EditControlTypeId, UIA_TextPattern2Id,
    UIA_TextPatternId,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
use windows::core::{Interface, create_instance};

use crate::imp::State;

/// 右侧正文保留字符数;与蓝图 9.1 的 64 字窗口一致。
const RIGHT_KEEP: usize = 64;

/// TSF 没读到的侧;UIA 只补这些侧,不覆盖已经成功的读数。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct MissingSides {
    pub(super) left: bool,
    pub(super) right: bool,
}

impl MissingSides {
    pub(super) fn any(self) -> bool {
        self.left || self.right
    }
}

pub(super) struct Job {
    pub(super) session: u64,
    /// 发起查询时的会话实例;同线程号重连后旧结果不能落到新会话上。
    pub(super) incarnation: u64,
    pub(super) hwnd: u64,
    pub(super) epoch: u64,
    /// 发起查询时的 Context 序号;同一焦点代次里的新 Context 也会作废旧查询。
    pub(super) seq: u64,
    /// Server 侧锚点版本;光标/选区/局部提交变化后旧结果作废。
    pub(super) anchor_revision: u64,
    /// 发起查询时的引擎锚点;局部提交会在这里留下差异。
    pub(super) engine_anchor: u64,
    pub(super) missing: MissingSides,
}

/// 进程是 GUI 子系统,生产环境的 stdout 没人收;调试与 E2E 统一写临时
/// 目录里的追加日志——runner 与 TSF 懒拉起的实例共享同一个 TEMP,stdout
/// 重定向只覆盖 runner 亲手拉起的那一份。
pub(crate) fn say(message: &str) {
    println!("{message}");
    if std::env::var_os("LUEYING_DEBUG_UIA").is_some()
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::env::temp_dir().join("lueying-uia.log"))
    {
        let _ = writeln!(file, "{message}");
    }
}

/// 交给 UIA 线程的工作:TSF 读不到左邻文本时的回退、扩展要的选中文字。
pub(super) enum Work {
    Caret(Job),
    Selection(Done),
}

/// 回落宿主的光标查询:工作项很小,走独立线程,不排在 Chrome 的
/// UIA 上下文读取后面。
pub(super) struct AnchorJob {
    pub(super) pid: u32,
    pub(super) hwnd: u64,
    pub(super) delay_ms: u64,
    pub(super) insertion_only: bool,
    pub(super) reply: Box<dyn FnOnce(Option<(i32, i32, i32, i32)>) + Send>,
}

/// 最多等一次已预热的跨进程插入点查询。
pub(super) const ANCHOR_WAIT: Duration = Duration::from_millis(120);

pub(super) fn spawn_anchor(rx: mpsc::Receiver<AnchorJob>) {
    let spawned = std::thread::Builder::new()
        .name("lueying-anchor".into())
        .spawn(move || anchor_worker(&rx));
    if spawned.is_err() {
        say("光标锚点线程启动失败,候选窗位置可能滞后");
    }
}

fn anchor_worker(rx: &mpsc::Receiver<AnchorJob>) {
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        say("锚点线程 COM 初始化失败");
        return;
    }
    let automation: IUIAutomation = match create_instance(&CUIAutomation8) {
        Ok(automation) => automation,
        Err(error) => {
            say(&format!("锚点 UIA 创建失败: {error}"));
            unsafe { CoUninitialize() };
            return;
        }
    };
    if let Ok(automation2) = automation.cast::<IUIAutomation2>() {
        let _ = unsafe { automation2.SetConnectionTimeout(1000) };
        let _ = unsafe { automation2.SetTransactionTimeout(1000) };
    }
    // 预热一次跨进程查询:首次要 60ms 左右,别让起句的第一个键等它。
    let _ = unsafe { automation.GetFocusedElement() };
    while let Ok(job) = rx.recv() {
        if job.delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(job.delay_ms));
        }
        let rect = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            anchor(&automation, job.pid, job.hwnd, job.insertion_only)
        }))
        .unwrap_or(None);
        (job.reply)(rect);
    }
    drop(automation);
    unsafe { CoUninitialize() };
}

pub(super) fn spawn(state: Arc<State>, rx: mpsc::Receiver<Work>) {
    let spawned = std::thread::Builder::new()
        .name("lueying-uia".into())
        .spawn(move || worker(&state, &rx));
    if spawned.is_err() {
        say("UIA 线程启动失败,左邻文本回退与选中文字停用");
    }
}

fn worker(state: &Arc<State>, rx: &mpsc::Receiver<Work>) {
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        say("UIA 线程 COM 初始化失败");
        return;
    }
    let automation: IUIAutomation = match create_instance(&CUIAutomation8) {
        Ok(automation) => automation,
        Err(error) => {
            say(&format!("UIA 创建失败: {error}"));
            unsafe { CoUninitialize() };
            return;
        }
    };
    if let Ok(automation2) = automation.cast::<IUIAutomation2>() {
        // 提供方卡死时不要无限期占住回退线程。
        let _ = unsafe { automation2.SetConnectionTimeout(1000) };
        let _ = unsafe { automation2.SetTransactionTimeout(1000) };
    }
    // 预热一次跨进程查询:首次要 60ms 左右,别让起句的第一个键等它。
    let _ = unsafe { automation.GetFocusedElement() };
    while let Ok(work) = rx.recv() {
        match work {
            Work::Caret(job) => {
                say(&format!("UIA: 收到任务 hwnd={:x}", job.hwnd));
                let sides = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    read_sides(&automation, &job)
                }))
                .unwrap_or_else(|error| {
                    let message = error
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| error.downcast_ref::<&str>().map(|s| (*s).to_string()))
                        .unwrap_or_else(|| "非字符串 panic".into());
                    say(&format!("UIA 读取 panic: {message}"));
                    None
                });
                if let Some((left, right)) = sides {
                    crate::imp::apply_uia_context(state, &job, left.as_deref(), right.as_deref());
                }
            }
            Work::Selection(done) => {
                let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    selection(&automation)
                }))
                .unwrap_or(None);
                done.complete(match text {
                    Some(text) => Ok(serde_json::json!({ "text": text }).to_string()),
                    None => Err("读不到选中文字(没有焦点元素或被系统拒绝)".to_string()),
                });
            }
        }
    }
    drop(automation);
    unsafe { CoUninitialize() };
}

fn read_sides(automation: &IUIAutomation, job: &Job) -> Option<(Option<String>, Option<String>)> {
    let host_pid = (job.session >> 32) as u32;
    let hwnd = HWND(job.hwnd as usize as *mut c_void);
    debug(&format!("读取开始 host_pid={host_pid} hwnd={:x}", job.hwnd));
    // 先看真正的焦点元素,自绘宿主常把 TextPattern 挂在它上面。
    let focused = unsafe { automation.GetFocusedElement() }.ok();
    if let Some(element) = focused.as_ref()
        && pid(element) == Some(host_pid)
        && password(element)
    {
        // 焦点本身就是密码框,不再从窗口层找文本。
        debug("焦点是密码框,跳过");
        return None;
    }
    let mut pattern = focused
        .as_ref()
        .and_then(|element| editable_text_pattern(element, host_pid));
    // 焦点元素没有 TextPattern 时再按窗口句柄找一次。
    if pattern.is_none()
        && !hwnd.is_invalid()
        && let Ok(element) = unsafe { automation.ElementFromHandle(hwnd) }
    {
        pattern = editable_text_pattern(&element, host_pid);
    }
    let Some(pattern) = pattern else {
        debug("焦点不是可编辑文本控件,跳过 UIA 上下文");
        return None;
    };
    let ranges = unsafe { pattern.GetSelection() }.ok()?;
    if unsafe { ranges.Length() }.ok()? <= 0 {
        return None;
    }
    let caret = unsafe { ranges.GetElement(0) }.ok()?;
    // 两个方向独立读取:左侧为空或失败不终止右侧。
    let left = if job.missing.left {
        read_before(&caret)
    } else {
        None
    };
    let right = if job.missing.right {
        read_after(&caret)
    } else {
        None
    };
    Some((left, right))
}

/// 光标/选区起点之前的文本,最多 [`CONTEXT_KEEP`] 字。
fn read_before(caret: &IUIAutomationTextRange) -> Option<String> {
    let before = unsafe { caret.Clone() }.ok()?;
    unsafe {
        before
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_End,
                caret,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
    }
    let moved = unsafe {
        before
            .MoveEndpointByUnit(
                TextPatternRangeEndpoint_Start,
                TextUnit_Character,
                -(CONTEXT_KEEP as i32),
            )
            .ok()?
    };
    if moved == 0 {
        return Some(String::new());
    }
    let text = unsafe { before.GetText((CONTEXT_KEEP * 2) as i32) }.ok()?;
    Some(sanitize(&decode_utf16_clean(&text), CONTEXT_KEEP, false))
}

/// 光标/选区终点之后的文本,最多 64 字。右侧读取失败只影响这一侧。
fn read_after(caret: &IUIAutomationTextRange) -> Option<String> {
    let after = unsafe { caret.Clone() }.ok()?;
    unsafe {
        after
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                caret,
                TextPatternRangeEndpoint_End,
            )
            .ok()?;
    }
    let moved = unsafe {
        after
            .MoveEndpointByUnit(
                TextPatternRangeEndpoint_End,
                TextUnit_Character,
                RIGHT_KEEP as i32,
            )
            .ok()?
    };
    if moved == 0 {
        return Some(String::new());
    }
    let text = unsafe { after.GetText((RIGHT_KEEP * 2) as i32) }.ok()?;
    Some(sanitize(&decode_utf16_clean(&text), RIGHT_KEEP, true))
}

/// 回落宿主的候选窗锚点:焦点元素的文本光标矩形。XAML 的 RichEditBox
/// 不建 Win32 光标(`GetGUIThreadInfo` 拿不到),UIA 的 TextPattern 才有。
fn anchor(
    automation: &IUIAutomation,
    host_pid: u32,
    hwnd: u64,
    insertion_only: bool,
) -> Option<(i32, i32, i32, i32)> {
    let window = HWND(hwnd as usize as *mut c_void);
    let (element, pattern) = if insertion_only {
        insertion_source(automation, host_pid, window)?
    } else {
        let element = unsafe { automation.GetFocusedElement() }.ok()?;
        if pid(&element) != Some(host_pid) {
            return None;
        }
        let pattern = text_pattern(&element, host_pid)?;
        (element, pattern)
    };
    let rect = if insertion_only {
        insertion_rect(&element, &pattern)?
    } else {
        caret_rect(&pattern)?
    };
    // 光标必须落在焦点元素与前台窗口里:动画中的中间位置、别的控件
    // 报上来的矩形都不采纳,候选窗不会跳到奇怪的地方。
    let bounds = unsafe { element.CurrentBoundingRectangle() }.ok()?;
    inside(rect, (bounds.left, bounds.top, bounds.right, bounds.bottom))?;
    let mut window_rect = RECT::default();
    unsafe { GetWindowRect(window, &mut window_rect) }.ok()?;
    inside(
        rect,
        (
            window_rect.left,
            window_rect.top,
            window_rect.right,
            window_rect.bottom,
        ),
    )?;
    Some(rect)
}

/// 徽标要的插入点。焦点常常落在文本控件里面的一层，TextPattern 在父级；
/// 浏览器的焦点元素还可能属于渲染进程，进程号和前台窗口对不上。
fn insertion_source(
    automation: &IUIAutomation,
    host_pid: u32,
    window: HWND,
) -> Option<(IUIAutomationElement, IUIAutomationTextPattern)> {
    let mut window_rect = RECT::default();
    unsafe { GetWindowRect(window, &mut window_rect) }.ok()?;
    let window_box = (
        window_rect.left,
        window_rect.top,
        window_rect.right,
        window_rect.bottom,
    );
    if let Some(focused) = unsafe { automation.GetFocusedElement() }.ok() {
        if password(&focused) {
            return None;
        }
        let same_host = pid(&focused) == Some(host_pid);
        let on_window =
            focused_box(&focused).is_some_and(|bounds| element_meets(bounds, window_box));
        if (same_host || on_window)
            && let Some(found) = pattern_up(automation, focused, window_box)
        {
            return Some(found);
        }
    }
    let element = unsafe { automation.ElementFromHandle(window) }.ok()?;
    let pattern = text_pattern(&element, host_pid)?;
    Some((element, pattern))
}

fn focused_box(element: &IUIAutomationElement) -> Option<(i32, i32, i32, i32)> {
    let bounds = unsafe { element.CurrentBoundingRectangle() }.ok()?;
    Some((bounds.left, bounds.top, bounds.right, bounds.bottom))
}

/// 元素和窗口有重叠。整页文档会比窗口大，不能要求它完全落在窗口里。
fn element_meets(element: (i32, i32, i32, i32), window: (i32, i32, i32, i32)) -> bool {
    element.0 < window.2 && element.2 > window.0 && element.1 < window.3 && element.3 > window.1
}

fn pattern_up(
    automation: &IUIAutomation,
    mut element: IUIAutomationElement,
    window: (i32, i32, i32, i32),
) -> Option<(IUIAutomationElement, IUIAutomationTextPattern)> {
    let walker = unsafe { automation.ControlViewWalker() }.ok();
    // 父链成环时停住，避免锚点线程死循环。正常控件走到文档只有几层。
    let mut stepped_out = false;
    for _ in 0..16 {
        if let Ok(pattern) =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        {
            if password(&element) {
                return None;
            }
            return Some((element, pattern));
        }
        let walker = walker.as_ref()?;
        let parent = unsafe { walker.GetParentElement(&element) }.ok()?;
        let bounds = focused_box(&parent)?;
        if !element_meets(bounds, window) {
            return None;
        }
        // 只允许走上第一个包住整窗的父级（多半是文档），再往上就是桌面。
        let encloses_window = bounds.0 <= window.0
            && bounds.1 <= window.1
            && bounds.2 >= window.2
            && bounds.3 >= window.3
            && (bounds.2 - bounds.0 > window.2 - window.0
                || bounds.3 - bounds.1 > window.3 - window.1);
        if encloses_window && stepped_out {
            return None;
        }
        stepped_out |= encloses_window;
        element = parent;
    }
    None
}

/// 矩形是否落在外框内;留 4px 余量给光标下缘的字体下沉。
fn inside(rect: (i32, i32, i32, i32), outer: (i32, i32, i32, i32)) -> Option<()> {
    let (left, top, right, bottom) = rect;
    let (outer_left, outer_top, outer_right, outer_bottom) = outer;
    (left >= outer_left - 4
        && top >= outer_top - 4
        && right <= outer_right + 4
        && bottom <= outer_bottom + 4)
        .then_some(())
}

fn caret_rect(pattern: &IUIAutomationTextPattern) -> Option<(i32, i32, i32, i32)> {
    let ranges = unsafe { pattern.GetSelection() }.ok()?;
    if unsafe { ranges.Length() }.ok()? <= 0 {
        return None;
    }
    let range = unsafe { ranges.GetElement(0) }.ok()?;
    let array = unsafe { range.GetBoundingRectangles() }.ok()?;
    first_rect(array)
}

fn insertion_rect(
    element: &IUIAutomationElement,
    text: &IUIAutomationTextPattern,
) -> Option<(i32, i32, i32, i32)> {
    // GetCaretRange 在有选区时仍是插入点那一端。isActive 为假只表示它
    // 可能和系统光标不是同一个（见 MSDN）；这条路径已经没有系统光标。
    let mut inactive = None;
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
    {
        let mut active = windows::core::BOOL::default();
        if let Ok(range) = unsafe { pattern.GetCaretRange(&mut active) }
            && let Ok(array) = unsafe { range.GetBoundingRectangles() }
            && let Some(rect) = first_rect(array)
        {
            if active.as_bool() {
                return Some(rect);
            }
            inactive = Some(rect);
        }
    }
    collapsed_selection(text).or(inactive)
}

fn collapsed_selection(text: &IUIAutomationTextPattern) -> Option<(i32, i32, i32, i32)> {
    let ranges = unsafe { text.GetSelection() }.ok()?;
    if unsafe { ranges.Length() }.ok()? != 1 {
        return None;
    }
    let range = unsafe { ranges.GetElement(0) }.ok()?;
    let length = unsafe {
        range.CompareEndpoints(
            TextPatternRangeEndpoint_Start,
            &range,
            TextPatternRangeEndpoint_End,
        )
    }
    .ok()?;
    if length != 0 {
        return None;
    }
    first_rect(unsafe { range.GetBoundingRectangles() }.ok()?)
}

/// `GetBoundingRectangles` 返回 [left, top, width, height, …] 的 double 数组,
/// 调用方负责销毁;只取第一块,光标是退化区间时它就是插入点。
fn first_rect(array: *mut SAFEARRAY) -> Option<(i32, i32, i32, i32)> {
    let mut rect = None;
    unsafe {
        if let (Ok(lower), Ok(upper)) = (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1))
            && upper - lower + 1 >= 4
        {
            let mut data = std::ptr::null_mut();
            if SafeArrayAccessData(array, &mut data).is_ok() {
                let values = std::slice::from_raw_parts(data as *const f64, 4);
                rect = normalize((
                    values[0].round() as i32,
                    values[1].round() as i32,
                    (values[0] + values[2]).round() as i32,
                    (values[1] + values[3]).round() as i32,
                ));
                let _ = SafeArrayUnaccessData(array);
            }
        }
        let _ = SafeArrayDestroy(array);
    }
    rect
}

/// 去掉空矩形与明显越界的坐标;零宽/零高补到 1,后续摆位只认正尺寸。
fn normalize(rect: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let (left, top, right, bottom) = rect;
    if !(-1_000_000..=1_000_000).contains(&left)
        || !(-1_000_000..=1_000_000).contains(&top)
        || !(-1_000_000..=1_000_000).contains(&right)
        || !(-1_000_000..=1_000_000).contains(&bottom)
        || right < left
        || bottom < top
    {
        return None;
    }
    Some((left, top, right.max(left + 1), bottom.max(top + 1)))
}

fn pid(element: &IUIAutomationElement) -> Option<u32> {
    unsafe { element.CurrentProcessId() }
        .ok()
        .map(|pid| pid as u32)
}

/// IsPassword 读不到时按私密处理;宁可少读一次上下文。
fn password(element: &IUIAutomationElement) -> bool {
    match unsafe { element.CurrentIsPassword() } {
        Ok(value) => value.as_bool(),
        Err(_) => true,
    }
}

/// 只接受本会话宿主进程里的非密码元素,避免读到别的窗口或密码框。
fn text_pattern(element: &IUIAutomationElement, host_pid: u32) -> Option<IUIAutomationTextPattern> {
    if pid(element)? != host_pid || password(element) {
        return None;
    }
    let pattern: IUIAutomationTextPattern =
        unsafe { element.GetCurrentPatternAs(UIA_TextPatternId) }.ok()?;
    Some(pattern)
}

/// Context fallback is only for real text-entry controls. A browser exposes its whole page as a
/// Document with a TextPattern; reading that document's DOM selection produced page UI and the
/// current preedit as "left context", which then hijacked neural reranking.
fn editable_text_pattern(
    element: &IUIAutomationElement,
    host_pid: u32,
) -> Option<IUIAutomationTextPattern> {
    let kind = unsafe { element.CurrentControlType() }.ok()?;
    if kind != UIA_EditControlTypeId {
        return None;
    }
    text_pattern(element, host_pid)
}

/// 控制字符归一化为空格,换行/制表/中文标点/英文标点保留。左侧留尾部,
/// 右侧留开头;字符按 Unicode 标量值计数。
fn sanitize(text: &str, keep: usize, from_start: bool) -> String {
    let text: String = text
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

/// 只解码完整的 UTF-16 标量:截断产生的孤立代理项直接剥离,避免把
/// U+FFFD 注入语言模型。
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
            // 孤立高位代理项:丢掉受影响的远端字符。
            at += 1;
            continue;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            // 孤立低位代理项。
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

fn debug(message: &str) {
    if std::env::var_os("LUEYING_DEBUG_UIA").is_some() {
        say(&format!("UIA: {message}"));
    }
}

/// 选中文字的上限(字符);够用,又不至于把整篇文档塞进扩展。
const SELECTION_LIMIT: usize = 8192;

/// 取焦点元素里选中的文字;密码框与自家进程一律不读。
fn selection(automation: &IUIAutomation) -> Option<String> {
    let element = unsafe { automation.GetFocusedElement() }.ok()?;
    if password(&element) {
        return None;
    }
    if pid(&element) == Some(std::process::id()) {
        return None;
    }
    let pattern: IUIAutomationTextPattern =
        unsafe { element.GetCurrentPatternAs(UIA_TextPatternId) }.ok()?;
    let ranges = unsafe { pattern.GetSelection() }.ok()?;
    let mut text = String::new();
    // 选区一般是一段;少数宿主会报多段,取前几段就够,多了也不给。
    for index in 0..8 {
        let Ok(range) = (unsafe { ranges.GetElement(index) }) else {
            break;
        };
        let Ok(chunk) = (unsafe { range.GetText(-1) }) else {
            break;
        };
        text.push_str(&String::from_utf16_lossy(&chunk));
    }
    Some(trim_selection(&text))
}

/// 选中文字里的控制字符换成空格;换行与制表保留,再截到上限。
fn trim_selection(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let count = out.chars().count();
    if count > SELECTION_LIMIT {
        out = out.chars().skip(count - SELECTION_LIMIT).collect();
    }
    out
}
