//! 全局活动会话:所有写入都走这里,失焦只清自己。
//!
//! 聚焦抢占、失焦清理、会话下线是三条竞态路径。失焦通知可能晚于新窗口的
//! 聚焦通知;「读到是自己、再写 0」的两步写法会把刚激活的新会话清掉,所以
//! 清理走比较交换:值仍是自己才写 0,值已经换成别人就原样保留。

use std::sync::atomic::{AtomicU64, Ordering};

/// 最近收到按键/光标上报的会话;0 表示没有活动会话。
#[derive(Debug, Default)]
pub struct ActiveSession(AtomicU64);

impl ActiveSession {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// 当前活动会话;0 表示没有。
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// 聚焦抢占活动会话;返回是否真的换了会话。
    pub fn activate(&self, session: u64) -> bool {
        self.0.swap(session, Ordering::Relaxed) != session
    }

    /// 失焦/下线只清自己:值仍是 `session` 才写 0。
    ///
    /// 返回是否真的清了。值已经换成别的会话时返回 false——那条失焦通知
    /// 属于切走的旧窗口,不能把新会话一起清掉。
    pub fn blur(&self, session: u64) -> bool {
        session != 0
            && self
                .0
                .compare_exchange(session, 0, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 0x1010;
    const B: u64 = 0x2020;

    #[test]
    fn a_late_blur_never_clears_a_newly_activated_session() {
        let active = ActiveSession::new();
        active.activate(A);
        // 失焦(A) 已经读到「活动是 A」,此时聚焦(B) 插进来。
        let seen = active.get();
        active.activate(B);
        assert_eq!(seen, A, "两步写法会拿这份过期的读去写 0");
        assert!(!active.blur(A), "比较交换失败:值已经不是 A");
        assert_eq!(active.get(), B, "B 不能被 A 的迟到失焦清掉");
    }

    #[test]
    fn blur_clears_only_its_own_session() {
        let active = ActiveSession::new();
        assert!(!active.blur(A), "没有活动会话时什么也不做");
        active.activate(A);
        assert!(active.blur(A));
        assert_eq!(active.get(), 0);
        assert!(!active.blur(A), "已经清了就不再算一次");
        // 0 不是会话号:不能拿它当通配去「清空」。
        active.activate(A);
        assert!(!active.blur(0));
        assert_eq!(active.get(), A);
    }

    #[test]
    fn activate_reports_only_real_switches() {
        let active = ActiveSession::new();
        assert!(active.activate(A));
        assert!(!active.activate(A), "同一会话重复聚焦不算换");
        assert!(active.activate(B));
        assert!(active.activate(0), "下线后回到「没有活动会话」");
    }

    #[test]
    fn interleaved_activate_and_blur_never_resurrects_a_stale_session() {
        let active = ActiveSession::new();
        // 旧窗口的失焦与新窗口的聚焦反复交错,活动会话只能是自己写进去的那个。
        for _ in 0..64 {
            active.activate(A);
            assert!(active.blur(A));
            active.activate(B);
            assert!(!active.blur(A));
            assert_eq!(active.get(), B);
            active.activate(A);
            assert!(!active.blur(B));
            assert_eq!(active.get(), A);
        }
    }
}
