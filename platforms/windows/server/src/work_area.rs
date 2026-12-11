//! 屏幕矩形与显示器工作区的夹取。
//!
//! 候选窗/徽标按光标摆位后必须整块落在工作区里。宽和高都要夹:只夹宽时,
//! 比工作区更高的窗口(横排恒高棋盘、大字号、竖屏缩放)下缘会溢出屏幕。

/// 屏幕物理像素矩形,右/下开区间。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    pub const fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    /// 整块落在自己里面(含边界)。
    pub const fn contains(self, other: Self) -> bool {
        other.left >= self.left
            && other.top >= self.top
            && other.right <= self.right
            && other.bottom <= self.bottom
    }
}

/// 把宽高夹进工作区;至少留 1px,空工作区也能算出正尺寸。
pub fn clamp_size(width: i32, height: i32, work: Rect) -> (i32, i32) {
    (
        width.clamp(1, work.width().max(1)),
        height.clamp(1, work.height().max(1)),
    )
}

/// 把原点夹进工作区,使 `size` 的窗口整块落在里面。
/// 宽高要先过 [`clamp_size`],否则原点夹住了尺寸仍会越界。
pub fn clamp_origin(x: i32, y: i32, size: (i32, i32), work: Rect) -> (i32, i32) {
    let (width, height) = size;
    (
        x.clamp(work.left, work.right.saturating_sub(width).max(work.left)),
        y.clamp(work.top, work.bottom.saturating_sub(height).max(work.top)),
    )
}

/// 把 `(x, y, w, h)` 摆成工作区内的矩形:先夹尺寸,再夹原点。
pub fn contain(x: i32, y: i32, width: i32, height: i32, work: Rect) -> Rect {
    let (width, height) = clamp_size(width, height, work);
    let (left, top) = clamp_origin(x, y, (width, height), work);
    Rect::new(left, top, left + width, top + height)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 摆位会遇到的真实工作区:主屏、负坐标副屏、比候选窗还小的屏。
    const WORK_AREAS: [Rect; 4] = [
        Rect::new(0, 0, 1920, 1080),
        // 副屏可以在主屏上方/左侧,原点是负数。
        Rect::new(-2560, -400, 0, 680),
        Rect::new(0, 0, 320, 200),
        Rect::new(3840, 100, 5120, 1540),
    ];

    const WINDOWS: [(i32, i32); 6] = [(480, 210), (2000, 300), (7, 4000), (1, 1), (0, 0), (-5, 40)];

    const ORIGINS: [(i32, i32); 5] = [
        (-3000, -3000),
        (0, 0),
        (500, 600),
        (2500, 2000),
        (i32::MAX / 2, i32::MIN / 2),
    ];

    #[test]
    fn every_window_ends_up_contained_in_the_work_area() {
        for work in WORK_AREAS {
            for (width, height) in WINDOWS {
                for (x, y) in ORIGINS {
                    let rect = contain(x, y, width, height, work);
                    assert!(rect.width() >= 1 && rect.height() >= 1, "{rect:?}");
                    assert!(
                        work.contains(rect),
                        "工作区 {work:?} 里的窗口 {rect:?} 越界(请求 {x},{y} {width}x{height})"
                    );
                }
            }
        }
    }

    #[test]
    fn a_window_taller_than_the_work_area_is_clamped_like_its_width() {
        // 横排窗口恒为棋盘高度 210,遇到只有 200 高的工作区。
        let work = Rect::new(0, 0, 1920, 200);
        let rect = contain(100, 0, 480, 210, work);
        assert_eq!(rect.height(), 200, "高度也要夹,不只夹宽");
        assert!(rect.bottom <= work.bottom);
        assert!(work.contains(rect));
        // 同理:比工作区更宽的窗口也只能占满宽度。
        let narrow = Rect::new(0, 0, 300, 900);
        let rect = contain(10, 10, 480, 210, narrow);
        assert_eq!(rect.width(), 300);
        assert!(work.contains(rect) || narrow.contains(rect));
    }

    #[test]
    fn clamping_keeps_the_window_on_the_requested_side_when_it_fits() {
        let work = Rect::new(0, 0, 1920, 1080);
        assert_eq!(
            contain(100, 200, 480, 210, work),
            Rect::new(100, 200, 580, 410)
        );
        // 光标贴右下缘:窗口整体推回工作区,尺寸不变。
        assert_eq!(
            contain(1900, 1070, 480, 210, work),
            Rect::new(1440, 870, 1920, 1080)
        );
        // 光标在副屏上方(负 y):原点可以落在负坐标。
        let above = Rect::new(-2560, -400, 0, 680);
        assert_eq!(
            contain(-100, -380, 480, 210, above),
            Rect::new(-480, -380, 0, -170)
        );
    }

    #[test]
    fn a_degenerate_work_area_still_returns_a_positive_rect() {
        let rect = contain(50, 50, 0, 0, Rect::new(10, 10, 10, 10));
        assert_eq!(rect, Rect::new(10, 10, 11, 11));
    }
}
