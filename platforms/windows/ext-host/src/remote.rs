//! 需要服务端完成的服务(输出、选择面板、上下文):请求经行协议发出,应答由读线程按 id 回填。
//!
//! 每条请求都必须在所有出口从等待表里移除:应答、写失败、超时、取消。等待表
//! 只在两处结算——读线程的 [`PendingMap::reply`]、主循环的 [`PendingMap::expire`]/
//! [`PendingMap::cancel_all`]——所以服务端不回话时条目也有上限寿命,不会随着
//! 用户操作一直涨。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lueying_ext::host::{Done, Provider};
use lueying_ext::proto::link::ToServer;

use crate::channel::Outbound;

/// 等待应答的调用:请求 id → 完成句柄与截止时刻。
pub type Pending = Arc<PendingMap>;

/// 服务端应答的最晚等待。Registry 自己按服务限时(面板 600 秒最长,识别 120,
/// 其余 10–40),这里只取最长档:调用方早已超时/取消、应答再也不会来的条目
/// 才会被清掉,绝不抢在正常调用前面。
const PENDING_TTL: Duration = Duration::from_secs(600);

/// 关于「谁在等」的最小记录。
struct Waiting {
    done: Done,
    deadline: Instant,
}

/// 等待应答的请求表。`Done` 移出表即代表这次调用已经结算,之后重复的
/// 应答/超时/取消都是无操作。
#[derive(Default)]
pub struct PendingMap {
    entries: Mutex<HashMap<u64, Waiting>>,
}

impl PendingMap {
    /// 登记一次请求;超过 [`PENDING_TTL`] 后由 [`Self::expire`] 清掉。
    pub fn register(&self, id: u64, done: Done) {
        self.register_until(id, done, Instant::now() + PENDING_TTL);
    }

    /// 带显式截止时刻的登记;测试用它跨越超时,不用真的睡。
    pub(crate) fn register_until(&self, id: u64, done: Done, deadline: Instant) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, Waiting { done, deadline });
    }

    /// 应答到达:移除并回传结果。重复应答返回 `false`。
    pub fn reply(&self, id: u64, result: Result<String, String>) -> bool {
        let Some(waiting) = self.take(id) else {
            return false;
        };
        waiting.done.complete(result);
        true
    }

    /// 写失败:移除并让仍在等的调用拿到错误。`Remote::call` 同时会把错误
    /// 返回给派发方,两边都能看到失败。
    pub fn fail(&self, id: u64, error: String) -> bool {
        self.reply(id, Err(error))
    }

    /// 取消:扩展运行期重建或宿主退出,等不到应答了。
    #[cfg(test)]
    pub fn cancel(&self, id: u64, reason: &str) -> bool {
        self.reply(id, Err(reason.to_string()))
    }

    /// 清掉所有 `deadline` 已过的条目;返回清理数量。
    pub fn expire(&self, now: Instant) -> usize {
        let expired: Vec<Waiting> = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ids: Vec<u64> = entries
                .iter()
                .filter(|(_, waiting)| waiting.deadline <= now)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| entries.remove(&id))
                .collect()
        };
        for waiting in &expired {
            waiting.done.complete(Err("服务端应答超时".to_string()));
        }
        expired.len()
    }

    /// 取消全部在等请求(运行期重建、宿主关闭)。
    pub fn cancel_all(&self, reason: &str) -> usize {
        let drained: Vec<Waiting> = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            entries.drain().map(|(_, waiting)| waiting).collect()
        };
        for waiting in &drained {
            waiting.done.complete(Err(reason.to_string()));
        }
        drained.len()
    }

    /// 当前在等的请求数。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    fn take(&self, id: u64) -> Option<Waiting> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id)
    }
}

/// 转给服务端的服务提供者。
pub struct Remote {
    service: &'static str,
    out: Outbound,
    pending: Pending,
    next: Arc<AtomicU64>,
}

impl Remote {
    pub fn new(
        service: &'static str,
        out: Outbound,
        pending: Pending,
        next: Arc<AtomicU64>,
    ) -> Self {
        Self {
            service,
            out,
            pending,
            next,
        }
    }
}

impl Provider for Remote {
    fn call(&self, caller: &str, method: &str, args: &str, done: Done) -> Result<(), String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        self.pending.register(id, done);
        let message = ToServer::Request {
            id,
            caller: caller.to_string(),
            service: self.service.to_string(),
            method: method.to_string(),
            args: args.to_string(),
        };
        match self.out.send(&message) {
            Ok(()) => Ok(()),
            Err(error) => {
                // 写不出去就没有应答会来;当场结算,别把条目留在表里。
                self.pending.fail(id, format!("发送服务请求失败: {error}"));
                Err(format!("发送服务请求失败: {error}"))
            }
        }
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
