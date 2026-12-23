//! 每次重连都分配一个新世代号，避免同一线程号的过期请求影响新会话。

use std::sync::atomic::{AtomicU64, Ordering};

/// 单调世代号发号器;只增不减,进程生命周期内不回收。
#[derive(Debug, Default)]
pub struct Incarnations(AtomicU64);

impl Incarnations {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// 给一个新会话实例发号;从 1 开始,0 保留给「没有实例」。
    pub fn issue(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}
