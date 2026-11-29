//! 候选锚点的纯状态策略。输入已经是屏幕物理坐标;这里不认识宿主名,
//! 只按来源可信度、编辑/布局因果与视口几何决定是否发布移动。

pub type Bounds = (i32, i32, i32, i32);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    View,
    Line,
    Caret,
    TerminalCell,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cause {
    Layout,
    Edit,
}

/// 三次 range 查询对插入点的实际判定。Ambiguous 不是精确光标:首帧可以
/// 用作受守卫锚点,后续布局不能把它提升成 Caret。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Precise(Bounds),
    EndpointOnly(Bounds),
    Ambiguous(Bounds),
    Missing,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sample {
    pub rect: Bounds,
    pub source: Source,
    pub viewport: Option<Bounds>,
    /// 显式 IMM 候选位置允许在布局回调里升级弱 View 锚点;终端输出光标不允许。
    pub layout_seed: bool,
}

impl Sample {
    pub fn new(rect: Bounds, source: Source, viewport: Option<Bounds>) -> Self {
        Self {
            rect,
            source,
            viewport,
            layout_seed: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    sample: Sample,
}

/// 当前组合/焦点作用域内已接受锚点与一次待 corroborate 的远跳。
#[derive(Default, Debug)]
pub struct Anchor {
    accepted: Option<Sample>,
    pending: Option<Pending>,
    /// 本组合已见过 positive range-aware 几何;之后普通连续光标可只量终点。
    range_aware: bool,
    /// guarded pin 因 resize/不可译平移失效;弱几何不能在真实编辑前抢位。
    guard_invalidated: bool,
}

fn width(rect: Bounds) -> i64 {
    i64::from(rect.2) - i64::from(rect.0)
}

fn height(rect: Bounds) -> i64 {
    i64::from(rect.3) - i64::from(rect.1)
}

fn center_x(rect: Bounds) -> i64 {
    i64::from(rect.0) + width(rect) / 2
}

fn valid_viewport(rect: Bounds) -> bool {
    width(rect) > 0 && height(rect) > 0
}

pub fn inside_viewport(rect: Bounds, viewport: Bounds) -> bool {
    valid_viewport(viewport)
        && i64::from(rect.0) >= i64::from(viewport.0)
        && i64::from(rect.2) <= i64::from(viewport.2)
        && i64::from(rect.1) >= i64::from(viewport.1)
        && i64::from(rect.3) <= i64::from(viewport.3)
}

fn translate(rect: Bounds, dx: i64, dy: i64) -> Option<Bounds> {
    Some((
        i32::try_from(i64::from(rect.0) + dx).ok()?,
        i32::try_from(i64::from(rect.1) + dy).ok()?,
        i32::try_from(i64::from(rect.2) + dx).ok()?,
        i32::try_from(i64::from(rect.3) + dy).ok()?,
    ))
}

fn same_row(a: Bounds, b: Bounds) -> bool {
    let row = height(a).max(height(b)).max(1);
    (i64::from(a.1) - i64::from(b.1)).abs() <= row / 2
}

fn cell_width(rect: Bounds) -> i64 {
    // IMM 插入线宽常是 0/1,不是字符格宽;等宽终端的字符宽约为行高一半。
    width(rect).max(height(rect) / 2).max(1)
}

fn nearby(a: Bounds, b: Bounds) -> bool {
    if !same_row(a, b) {
        return false;
    }
    let cell = cell_width(a).max(cell_width(b));
    (center_x(a) - center_x(b)).abs() <= cell * 2
}

fn plausible_wrap(old: Bounds, new: Bounds, viewport: Option<Bounds>) -> bool {
    let Some(viewport) = viewport.filter(|v| valid_viewport(*v)) else {
        return false;
    };
    let cell = cell_width(old);
    let row = height(old).max(height(new)).max(1);
    let dy = i64::from(new.1) - i64::from(old.1);
    if dy.abs() < row / 2 || dy.abs() > row * 3 / 2 {
        return false;
    }
    let old_x = center_x(old);
    let new_x = center_x(new);
    let left = i64::from(viewport.0);
    let right = i64::from(viewport.2);
    let forward = dy > 0 && old_x >= right - cell * 2 && new_x <= left + cell * 2;
    let backward = dy < 0 && old_x <= left + cell * 2 && new_x >= right - cell * 2;
    forward || backward
}

fn usable_sample(sample: Sample) -> bool {
    if sample.source == Source::TerminalCell
        && let Some(viewport) = sample.viewport
    {
        return inside_viewport(sample.rect, viewport);
    }
    true
}

impl Anchor {
    pub fn reset(&mut self) {
        self.accepted = None;
        self.pending = None;
        self.range_aware = false;
        self.guard_invalidated = false;
    }

    pub fn note_range_aware(&mut self) {
        self.range_aware = true;
    }

    pub fn range_aware(&self) -> bool {
        self.range_aware && !self.guarded()
    }

    /// 已接受锚点周边或一次合理折行内的终点;只用于减少 confirmed
    /// range-aware 宿主的额外 COM 探测,不代表这个大跳一定合法。
    pub fn continuous_caret(&self, rect: Bounds, viewport: Option<Bounds>) -> bool {
        self.accepted.is_some_and(|accepted| {
            accepted.rect == rect
                || nearby(accepted.rect, rect)
                || plausible_wrap(accepted.rect, rect, viewport)
        })
    }

    pub fn accepted_rect(&self) -> Option<Bounds> {
        self.accepted.map(|sample| sample.rect)
    }

    pub fn guarded(&self) -> bool {
        self.guard_invalidated
            || self
                .accepted
                .is_some_and(|sample| sample.source == Source::TerminalCell)
    }

    #[cfg(test)]
    pub fn accepted(&self) -> Option<Bounds> {
        self.accepted_rect()
    }

    /// 观察一份宿主报告。`None` 表示继续沿用旧位置;被拒报告绝不覆盖基线。
    pub fn observe(&mut self, cause: Cause, sample: Sample) -> Option<Bounds> {
        if !usable_sample(sample) {
            return None;
        }

        // 终端/显式 IMM 锚点相对视口固定。视口平移(窗口移动、 pane 移动)
        // 不是文本滚动:按同一平移量搬 accepted,不看这一帧输出光标在哪里。
        // 绝对 precise caret 不受这个守卫影响——窗口移动同一帧里的真实
        // range-aware 光标仍然立即生效。
        let mut viewport_move = None;
        if sample.source != Source::Caret
            && let Some(accepted) = self.accepted
            && accepted.source == Source::TerminalCell
            && let (Some(old_view), Some(new_view)) = (accepted.viewport, sample.viewport)
            && valid_viewport(old_view)
            && valid_viewport(new_view)
        {
            let old_shape = (width(old_view), height(old_view));
            let new_shape = (width(new_view), height(new_view));
            if old_shape == new_shape && old_view != new_view {
                let dx = i64::from(new_view.0) - i64::from(old_view.0);
                let dy = i64::from(new_view.1) - i64::from(old_view.1);
                if let Some(rect) = translate(accepted.rect, dx, dy)
                    && inside_viewport(rect, new_view)
                {
                    self.accepted = Some(Sample {
                        rect,
                        viewport: Some(new_view),
                        ..accepted
                    });
                    self.pending = None;
                    viewport_move = Some(rect);
                } else {
                    self.accepted = None;
                    self.pending = None;
                    self.guard_invalidated = true;
                    return None;
                }
            } else if old_shape != new_shape {
                // 尺寸或 DPI 变了,旧 cell 宽高的含义已经失效。这里不能继续
                // 走弱视口左下 fallback,否则 resize 一帧会把 pin 错换成 View。
                self.accepted = None;
                self.pending = None;
                self.guard_invalidated = true;
                return None;
            }
        }

        if self.guard_invalidated && matches!(sample.source, Source::View | Source::Line) {
            return None;
        }
        let result = match sample.source {
            Source::View => match self.accepted.map(|accepted| accepted.source) {
                None => {
                    self.accepted = Some(sample);
                    Some(sample.rect)
                }
                // View 本身没有文本几何;视口平移/尺寸变化时只能跟着视口左下
                // 重新估算。更好的 Line/Caret/TerminalCell 一旦出现就不再被它覆盖。
                Some(Source::View)
                    if self
                        .accepted
                        .is_some_and(|accepted| sample.rect != accepted.rect) =>
                {
                    self.accepted = Some(sample);
                    Some(sample.rect)
                }
                _ => None,
            },
            Source::Line => match self.accepted.map(|accepted| accepted.source) {
                None | Some(Source::View) => {
                    self.accepted = Some(sample);
                    Some(sample.rect)
                }
                Some(Source::Line) => {
                    if sample.rect == self.accepted?.rect {
                        None
                    } else {
                        self.accepted = Some(sample);
                        Some(sample.rect)
                    }
                }
                _ => None,
            },
            Source::Caret => {
                self.pending = None;
                if self.accepted.map(|accepted| accepted.rect) == Some(sample.rect) {
                    self.accepted = Some(sample);
                    None
                } else {
                    self.accepted = Some(sample);
                    Some(sample.rect)
                }
            }
            Source::TerminalCell => self.observe_cell(cause, sample),
        };
        if result.is_some()
            && (sample.source == Source::Caret
                || cause == Cause::Edit
                || (sample.source == Source::TerminalCell && sample.layout_seed))
        {
            self.guard_invalidated = false;
        }
        result.or(viewport_move)
    }

    fn observe_cell(&mut self, cause: Cause, sample: Sample) -> Option<Bounds> {
        let Some(accepted) = self.accepted else {
            // 滚动/重绘的布局事件不能播种新 pin;显式 IMM 的 layout_seed 只
            // 允许升级已有弱锚点,不能凭空认定第一处输出光标。
            if cause == Cause::Edit {
                self.accepted = Some(sample);
                self.pending = None;
                return Some(sample.rect);
            }
            return None;
        };

        match accepted.source {
            Source::View | Source::Line => {
                if cause == Cause::Edit || sample.layout_seed {
                    self.accepted = Some(sample);
                    self.pending = None;
                    return Some(sample.rect);
                }
                None
            }
            Source::Caret => {
                // 一个字符时 range-blind 与真实光标不可区分;先在第一次编辑
                // 采信准确原点。等更长组合暴露同格指纹后,保留这个原点但把
                // 它改成受守卫的终端锚点,后续布局/输出光标不能把它拖走。
                if cause == Cause::Edit {
                    self.accepted = Some(Sample {
                        source: Source::TerminalCell,
                        viewport: sample.viewport.or(accepted.viewport),
                        ..accepted
                    });
                    self.pending = None;
                }
                None
            }
            Source::TerminalCell => {
                if cause == Cause::Layout {
                    // 输出光标回到已接受输入点,说明上一次远跳没有被稳定
                    // 复核;A→far→A→far 不能算作两次独立确认。
                    if sample.rect == accepted.rect {
                        self.pending = None;
                    }
                    return None;
                }
                if nearby(accepted.rect, sample.rect)
                    || plausible_wrap(accepted.rect, sample.rect, sample.viewport)
                {
                    self.accepted = Some(sample);
                    self.pending = None;
                    return (sample.rect != accepted.rect).then_some(sample.rect);
                }
                if let Some(pending) = self.pending
                    && nearby(pending.sample.rect, sample.rect)
                {
                    self.accepted = Some(sample);
                    self.pending = None;
                    return Some(sample.rect);
                }
                self.pending = Some(Pending { sample });
                None
            }
        }
    }
}

/// 非裁剪、可用作插入符的矩形。允许零宽插入线,拒绝零高与明显是整行/
/// 整视口的宽矩形;宽高比较用 i64,副屏负坐标不会溢出。
pub fn usable_caret_rect(rect: Bounds, clipped: bool) -> Option<Bounds> {
    if clipped || height(rect) <= 0 || width(rect) < 0 {
        return None;
    }
    (width(rect) <= height(rect) * 2).then_some(rect)
}

fn endpoint_shape(rect: Bounds) -> bool {
    height(rect) > 0 && width(rect) >= 0 && width(rect) <= height(rect) * 2
}

fn vertical_overlap(a: Bounds, b: Bounds) -> bool {
    i64::from(a.1) < i64::from(b.3) && i64::from(a.3) > i64::from(b.1)
}

/// 三次查询是不是 positive range-aware 证据:起点/终点是未裁剪插入线,
/// 整段是有面积的组合矩形;三者不能只是同一个会移动的原色 cell。
fn positive_range_aware(caret: Bounds, start: Bounds, whole: Bounds) -> bool {
    if !endpoint_shape(caret)
        || !endpoint_shape(start)
        || width(whole) <= 0
        || height(whole) <= 0
        || caret == start
        || caret == whole
        || start == whole
    {
        return false;
    }
    let endpoint_w = width(caret).max(width(start));
    let endpoint_h = height(caret).max(height(start));
    if width(whole) <= endpoint_w && height(whole) <= endpoint_h {
        return false;
    }
    let whole_h = height(whole);
    if !vertical_overlap(caret, whole)
        || !vertical_overlap(start, whole)
        || height(caret) > whole_h * 2
        || height(start) > whole_h * 2
    {
        return false;
    }
    let tolerance = cell_width(caret).max(cell_width(start)).max(1);
    let within = |point: Bounds| {
        let x = center_x(point);
        x >= i64::from(whole.0) - tolerance && x <= i64::from(whole.2) + tolerance
    };
    within(caret) && within(start)
}

/// 生产与测试共用的 range 端点判定。`guarded` 表示当前组合已经采信过
/// terminal/range-blind/显式 IMM 锚点;此后串行查询缺失或不一致不能反向
/// 提升成 precise,只有 positive range-aware 几何可以。
#[allow(clippy::too_many_arguments)]
pub fn classify_end(
    caret: Option<(Bounds, bool)>,
    start: Option<(Bounds, bool)>,
    whole: Option<(Bounds, bool)>,
    viewport: Option<Bounds>,
    utf16_len: usize,
    transitory: bool,
    guarded: bool,
    caret_on_screen: bool,
) -> End {
    if utf16_len == 0 || !caret_on_screen {
        return End::Missing;
    }
    let Some((caret, caret_clipped)) = caret else {
        return End::Missing;
    };
    if caret_clipped || !endpoint_shape(caret) {
        return End::Missing;
    }
    if let Some(viewport) = viewport.filter(|rect| valid_viewport(*rect)) {
        if !inside_viewport(caret, viewport) {
            return End::Missing;
        }
    } else if guarded {
        // 没有视口就无法证明这个点仍在原输入区域;已受守卫的锚点不能
        // 被一份无容器证据升级成 precise。
        return End::Ambiguous(caret);
    }

    let secondary = match (start, whole) {
        (Some((start, start_clipped)), Some((whole, whole_clipped)))
            if !start_clipped && !whole_clipped =>
        {
            Some((start, whole))
        }
        _ => None,
    };
    let Some((start, whole)) = secondary else {
        return if guarded || transitory {
            End::Ambiguous(caret)
        } else {
            // Some editors implement only the insertion endpoint. A valid endpoint
            // still beats a viewport corner, but is not proof of range awareness.
            End::EndpointOnly(caret)
        };
    };

    if caret == start && caret == whole {
        // 任意非空同格三元组都只是 ambiguous,包括未标记 transitory 的
        // 一个 UTF-16 单元。它可播种,但永远不能自己晋升成 Caret。
        return if viewport.is_some_and(|viewport| inside_viewport(caret, viewport)) {
            End::Ambiguous(caret)
        } else {
            End::Missing
        };
    }
    if positive_range_aware(caret, start, whole) {
        return End::Precise(caret);
    }
    if guarded {
        End::Ambiguous(caret)
    } else {
        End::Missing
    }
}

/// 测量证据与 fallback 的统一优先级。显式 CANDIDATEFORM 在 TSF 缺失或
/// ambiguous 时先于 GUI caret;已确认 range-aware 的 TSF precise 永远第一。
pub fn select_sample(
    end: End,
    imm: Option<Bounds>,
    native: Option<Bounds>,
    line: Option<Bounds>,
    viewport: Option<Bounds>,
    guarded: bool,
) -> Option<Sample> {
    let terminal = |rect, layout_seed| {
        let mut sample = Sample::new(rect, Source::TerminalCell, viewport);
        sample.layout_seed = layout_seed;
        sample
    };
    match end {
        End::Precise(rect) => Some(Sample::new(rect, Source::Caret, viewport)),
        End::EndpointOnly(rect) => Some(imm.map_or_else(
            || Sample::new(rect, Source::Caret, viewport),
            |rect| terminal(rect, true),
        )),
        End::Ambiguous(rect) => Some(match imm {
            Some(imm) => terminal(imm, true),
            None => terminal(rect, false),
        }),
        End::Missing => {
            if let Some(rect) = imm {
                Some(terminal(rect, true))
            } else if !guarded && let Some(rect) = native {
                Some(Sample::new(rect, Source::Caret, viewport))
            } else if let Some(rect) = line {
                Some(Sample::new(rect, Source::Line, viewport))
            } else {
                viewport.map(|viewport| {
                    Sample::new(
                        (viewport.0, viewport.3, viewport.0, viewport.3),
                        Source::View,
                        Some(viewport),
                    )
                })
            }
        }
    }
}

/// accepted 与成功送达分别记账。首次发送失败时,下一份实际测量即便被
/// 守卫拒绝,也要重试同一个 accepted 坐标。
pub fn delivery_target(accepted: Option<Bounds>, delivered: Option<Bounds>) -> Option<Bounds> {
    accepted.filter(|rect| Some(*rect) != delivered)
}
