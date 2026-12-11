//! 组句光标测量与锚点守卫。COM 读取只在编辑会话内发生;纯锚点策略独立测试。

pub(crate) mod anchor;
#[cfg(test)]
mod anchor_tests;

use super::*;
use anchor::Sample;

struct Measurement {
    sample: Option<Sample>,
    viewport: Option<anchor::Bounds>,
    clipped: bool,
    range_aware: bool,
}

/// 量组句的屏幕矩形,报给 Server 摆候选窗。
pub(super) fn report_caret(
    shared: &Shared,
    client: &SharedClient,
    session: u64,
    context: &ITfContext,
    ec: u32,
    cause: Cause,
) {
    // COM 查询可能重入布局/组句回调。先记代次, Anchor 变更与投递前都复核,
    // 防止串行测量里的旧数据改写新组合。
    let generation = shared.caret_generation.get();
    let Some(measured) = measure_sample(shared, context, ec) else {
        return;
    };
    if generation != shared.caret_generation.get() {
        return;
    }
    let accepted = {
        let mut anchor = shared.caret_anchor.borrow_mut();
        if measured.range_aware {
            anchor.note_range_aware();
        }
        if let Some(sample) = measured.sample {
            anchor.observe(cause, sample);
        } else {
            anchor.observe_missing(measured.viewport, measured.clipped);
        }
        anchor.accepted_rect()
    };
    let Some(next) = anchor::delivery_target(accepted, shared.caret_delivered.get()) else {
        return;
    };
    // 协议暂无「光标已不可用」请求:清掉本机投递记录，下一份测量再报。
    let Some((left, top, right, bottom)) = next else {
        shared.caret_delivered.set(None);
        return;
    };
    let request = Request::Caret {
        session,
        left,
        top,
        right,
        bottom,
    };
    let mut guard = client.borrow_mut();
    if let Some(c) = guard.as_mut()
        && c.round_trip(&request).is_some()
    {
        shared.caret_delivered.set(next);
    }
}

/// 做一次真实测量并选出来源。返回布尔表示本次见过 positive range-aware
/// 几何(或 confirmed range-aware 宿主的一份连续终点),用于后续 fast path。
fn measure_sample(shared: &Shared, context: &ITfContext, ec: u32) -> Option<Measurement> {
    let composition = composition_for(shared, context)?;
    let range = unsafe { composition.GetRange() }.ok();
    // `GetRange` 可能返回组合内部持有的活范围;先克隆再折叠,避免把组句
    // 本身收到串尾,后续内联文本写入就会丢掉整段。
    let caret = range.as_ref().and_then(|range| {
        let caret = unsafe { range.Clone().ok()? };
        unsafe { caret.Collapse(ec, TF_ANCHOR_END).ok()? };
        Some(caret)
    });
    let view = unsafe { context.GetActiveView().ok() };
    // DPI 换算的 HWND 每次测量只取一回;per-monitor 宿主无需换算时
    // 不为每个 range 反复查询 GetWnd/DPI。
    let conversion_hwnd = view.as_ref().map(|view| {
        if per_monitor_aware() {
            HWND::default()
        } else {
            unsafe { view.GetWnd() }.unwrap_or_else(|_| unsafe { GetForegroundWindow() })
        }
    });

    let screen_ext = view
        .as_ref()
        .and_then(|view| unsafe { view.GetScreenExt() }.ok());
    let viewport = view.as_ref().and_then(|view| {
        screen_ext
            .and_then(|rect| physical_viewport(conversion_hwnd, rect))
            .or_else(|| client_viewport(view))
    });

    let caret_ext = view
        .as_ref()
        .zip(caret.as_ref())
        .and_then(|(view, caret)| text_ext(view, ec, caret));
    let physical = |extent: Extent| {
        conversion_hwnd.map(|hwnd| {
            let mut rect = extent.rect;
            if !hwnd.is_invalid() {
                to_physical_hwnd(hwnd, &mut rect);
            }
            (
                (rect.left, rect.top, rect.right, rect.bottom),
                extent.clipped,
            )
        })
    };
    let caret_physical = caret_ext.and_then(physical);
    let caret_on_screen = caret_physical
        .map(|(rect, _)| on_screen_bounds(rect))
        .unwrap_or(false);

    // confirmed range-aware 宿主在连续编辑/滚动附近只量终点。大跳、缺失、
    // 出视口或裁剪都要回到 start/whole 取证,避免把偶然同形 cell 当精确证据。
    let mut fast_end = None;
    if shared.caret_anchor.borrow().range_aware()
        && let Some((rect, clipped)) = caret_physical
        && anchor::usable_caret_rect(rect, clipped).is_some()
        && caret_on_screen
        && viewport.is_none_or(|viewport| anchor::inside_viewport(rect, viewport))
        && shared
            .caret_anchor
            .borrow()
            .continuous_caret(rect, viewport)
    {
        fast_end = Some(anchor::End::Precise(rect));
    }

    let mut start_ext = None;
    let mut comp_ext = None;
    if fast_end.is_none()
        && let Some(view) = view.as_ref()
        && let Some(range) = range.as_ref()
    {
        start_ext = unsafe { range.Clone() }.ok().and_then(|start| {
            unsafe { start.Collapse(ec, TF_ANCHOR_START) }.ok()?;
            text_ext(view, ec, &start)
        });
        comp_ext = text_ext(view, ec, range);
    }
    let start_physical = start_ext.and_then(physical);
    let comp_physical = comp_ext.and_then(physical);

    if fast_end.is_none() {
        let caret_raw = caret_ext.map(|extent| extent.rect);
        let start_raw = start_ext.map(|extent| extent.rect);
        let comp_raw = comp_ext.map(|extent| extent.rect);
        // Java AWT/Swing 这类走 CUAS 的宿主,对选区、组句起点、组句整体三次
        // 查询给出同一个退化角点。三者全同且高度为零才是「没有插入点可报」。
        let host_default = is_host_default_position(caret_raw, start_raw, comp_raw);
        if host_default {
            note_host_default_position();
        } else if shows_laid_out_composition(caret_raw, comp_raw) {
            note_laid_out_composition();
        }
    }

    let utf16_len = shared.preedit.borrow().encode_utf16().count();
    let guarded = shared.caret_anchor.borrow().guarded();
    let end = fast_end.unwrap_or_else(|| {
        anchor::classify_end(
            caret_physical,
            start_physical,
            comp_physical,
            viewport,
            utf16_len,
            shared.context_transitory.get(),
            guarded,
            caret_on_screen,
        )
    });
    let positive_range_aware = matches!(end, anchor::End::Precise(_));

    // 好 TSF precise 不需要任何 IMM/GUI 额外探测。ambiguous/missing 时先
    // 取显式 CANDIDATEFORM;只有它也不可用才看原生插入符。
    let imm_viewport = viewport.map(|rect| RECT {
        left: rect.0,
        top: rect.1,
        right: rect.2,
        bottom: rect.3,
    });
    let imm = if positive_range_aware {
        None
    } else {
        view.as_ref()
            .and_then(|view| imm_candidate_for_view(view, imm_viewport))
    };
    // 已确认 range-blind/guarded 时,Win32 GUI caret 往往只是同一个输出
    // 光标的另一种读法;只有显式 IMM 或 positive TSF 证据能移动 pin。
    let native = if matches!(end, anchor::End::Missing)
        && imm.is_none()
        && !guarded
        && !gui_caret_unreliable()
    {
        gui_caret()
            .filter(|rect| viewport.is_none_or(|viewport| anchor::inside_viewport(*rect, viewport)))
    } else {
        None
    };
    let line = if matches!(end, anchor::End::Missing) && imm.is_none() && native.is_none() {
        plausible_line(start_physical, comp_physical).filter(|rect| {
            on_screen_bounds(*rect)
                && viewport.is_none_or(|viewport| anchor::inside_viewport(*rect, viewport))
        })
    } else {
        None
    };
    let clipped = caret_physical.is_some_and(|(rect, clipped)| {
        clipped
            || !caret_on_screen
            || viewport.is_some_and(|viewport| !anchor::inside_viewport(rect, viewport))
    });
    Some(Measurement {
        sample: anchor::select_sample(end, imm, native, line, viewport, guarded),
        viewport,
        clipped,
        range_aware: positive_range_aware,
    })
}

#[derive(Clone, Copy, PartialEq)]
struct Extent {
    rect: RECT,
    clipped: bool,
}

fn physical_viewport(hwnd: Option<HWND>, rect: RECT) -> Option<anchor::Bounds> {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    let mut rect = rect;
    if let Some(hwnd) = hwnd.filter(|hwnd| !hwnd.is_invalid()) {
        to_physical_hwnd(hwnd, &mut rect);
    }
    on_screen(&rect).then_some((rect.left, rect.top, rect.right, rect.bottom))
}

/// `GetScreenExt` 不可用时用 active view 的客户区作显式 IMM 落点的容器;
/// 只在同一坐标换算后返回物理屏幕矩形。
fn client_viewport(view: &ITfContextView) -> Option<anchor::Bounds> {
    let hwnd = unsafe { view.GetWnd() }.ok()?;
    if hwnd.is_invalid() {
        return None;
    }
    let mut client = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err()
        || client.right <= client.left
        || client.bottom <= client.top
    {
        return None;
    }
    let mut origin = POINT {
        x: client.left,
        y: client.top,
    };
    if !unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool() {
        return None;
    }
    let mut rect = RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x.checked_add(client.right - client.left)?,
        bottom: origin.y.checked_add(client.bottom - client.top)?,
    };
    to_physical_hwnd(hwnd, &mut rect);
    on_screen(&rect).then_some((rect.left, rect.top, rect.right, rect.bottom))
}

fn on_screen_bounds(rect: anchor::Bounds) -> bool {
    on_screen(&RECT {
        left: rect.0,
        top: rect.1,
        right: rect.2,
        bottom: rect.3,
    })
}

/// 整段组合矩形只有在能证明它与插入点同一行时才提供右缘线锚;多行组合的
/// 右下角落不是光标。起点本身必须是未裁剪、相近高度且垂直相交的行。
fn plausible_line(
    start: Option<(anchor::Bounds, bool)>,
    whole: Option<(anchor::Bounds, bool)>,
) -> Option<anchor::Bounds> {
    let (start, start_clipped) = start?;
    let (whole, whole_clipped) = whole?;
    if start_clipped || whole_clipped {
        return None;
    }
    let start_h = i64::from(start.3) - i64::from(start.1);
    let whole_h = i64::from(whole.3) - i64::from(whole.1);
    let whole_w = i64::from(whole.2) - i64::from(whole.0);
    if start_h <= 0 || whole_h <= 0 || whole_w <= 0 {
        return None;
    }
    let overlap =
        i64::from(start.1) < i64::from(whole.3) && i64::from(start.3) > i64::from(whole.1);
    if !overlap || whole_h > start_h * 2 || whole_h < start_h / 2 {
        return None;
    }
    Some((whole.2, whole.1, whole.2, whole.3))
}

/// IMM CANDIDATEFORM 属于焦点窗口;只有焦点与 active view 属于同一顶层
/// 窗口时才允许用 focus HWND。不同根的 focus 直接拒绝,但仍尝试 view 自己
/// 的 HWND;同一根 focus 没有显式 form 时再查 view,跳过重复句柄。
fn imm_hwnds_for_view(view: &ITfContextView) -> [Option<HWND>; 2] {
    let Ok(view_hwnd) = (unsafe { view.GetWnd() }) else {
        return [None, None];
    };
    if view_hwnd.is_invalid() {
        return [None, None];
    }
    let focus = unsafe { GetFocus() };
    if focus.is_invalid() || focus == view_hwnd {
        return [Some(view_hwnd), None];
    }
    let focus_root = unsafe { GetAncestor(focus, GA_ROOT) };
    let view_root = unsafe { GetAncestor(view_hwnd, GA_ROOT) };
    if focus_root.is_invalid() || view_root.is_invalid() || focus_root != view_root {
        return [Some(view_hwnd), None];
    }
    [Some(focus), Some(view_hwnd)]
}

fn imm_candidate_for_view(
    view: &ITfContextView,
    viewport: Option<RECT>,
) -> Option<(i32, i32, i32, i32)> {
    let mut seen = None;
    for hwnd in imm_hwnds_for_view(view).into_iter().flatten() {
        if seen == Some(hwnd) {
            continue;
        }
        seen = Some(hwnd);
        if let Some(rect) = imm_candidate_rect(hwnd, viewport) {
            return Some(rect);
        }
    }
    None
}

/// 量一个 range 的屏幕矩形;宿主不实现 `GetTextExt` 时返回 `None`。
/// 退化矩形也原样返回,指纹判据需要看它是否三次完全一致。
fn text_ext(view: &ITfContextView, ec: u32, range: &ITfRange) -> Option<Extent> {
    let mut rect = RECT::default();
    let mut clipped = BOOL::default();
    unsafe { view.GetTextExt(ec, range, &mut rect, &mut clipped) }.ok()?;
    Some(Extent {
        rect,
        clipped: clipped.as_bool(),
    })
}

/// 选区、组句起点、组句整体三次查询是否给了同一个高度为零的矩形。
/// 缺任何一维都无法判断,按「不是」处理。
fn is_host_default_position(caret: Option<RECT>, start: Option<RECT>, comp: Option<RECT>) -> bool {
    let (Some(caret), Some(start), Some(comp)) = (caret, start, comp) else {
        return false;
    };
    caret.bottom <= caret.top && caret == start && caret == comp
}

/// 这一帧是不是宿主「确实在排版」的证据:选区有高度,组合矩形有宽有高,
/// 两者不同且水平、垂直都相交。用来解除 IMM32 宿主判定。
fn shows_laid_out_composition(caret: Option<RECT>, comp: Option<RECT>) -> bool {
    let (Some(caret), Some(comp)) = (caret, comp) else {
        return false;
    };
    caret.bottom > caret.top
        && comp.right > comp.left
        && comp.bottom > comp.top
        && caret != comp
        && caret.left >= comp.left
        && caret.left <= comp.right
        && caret.top < comp.bottom
        && caret.bottom > comp.top
}
