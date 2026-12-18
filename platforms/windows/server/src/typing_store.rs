//! 本地打字记录的落盘:按键路径只把收齐的句子交给**有界**通道,写盘在独立
//! 线程里做。记录目录是 `%LOCALAPPDATA%\lueying\typing`,只存本机、从不上传。
//!
//! 安全边界(规格 4.9 / Codex 终审 §5.2 / Phase 2 §2 第 (10) 条 / 授权屏障 R17L):
//!
//! * **默认关闭且单独显式授权**:没有设置里的显式开关时 [`TypingSender::send`]
//!   直接丢弃并计数,后台线程也不会创建任何文件——磁盘零明文写入。这个授权
//!   与学习开关、隐私开关相互独立,任何一项关闭都立即停收。
//! * **授权代绑定**:每次撤销都推进 [`TypingSender::epoch`]。投递(`send`/
//!   `deliver`)在入队前把当前代写进队列条目;后台线程在**写盘前再核一次代**。
//!   旧代批次即使已经被取出也只会被丢弃,绝不可能落进撤销后重新打开的文件。
//! * **撤销即停收、清队、等写屏障**:[`TypingSender::revoke`] 先在一个极短的
//!   状态锁里停收并推进代次,让所有已排队批次立即作废;再发一个**写屏障**消息,
//!   后台线程把屏障之前的批次全部排空(写完或按旧代丢弃)后才回 ACK。ACK 到达
//!   即证明撤销返回后不会再有新的明文字节。屏障超时/断连一律按失败处理。
//! * **有界队列**:通道容量固定,`send` 只用 `try_send`,绝不在按键线程等待
//!   通道或磁盘;满载按批丢弃并计数,不会无界积压。
//! * **有界扩批**:后台线程每次最多合并 [`MAX_BATCH_SENTENCES`] 句与
//!   [`MAX_DRAIN_ROUNDS`] 批,持续灌入时批量仍然严格受限。
//! * **失败锁闭**:写盘失败、屏障无法确认或后台线程断开时,发送端进入
//!   [`TypingSender::locked`] 状态:停止一切写入、拒绝重新授权,并留下
//!   [`TypingSender::failure_reason`] 日志。锁闭不可由 `set_enabled(true)` 解除。
//! * **隐私/密码永不进入**:核心侧敏感分类器与隐私开关还会再挡一次,疑似
//!   密码/密钥的句子、`Private`/`Unknown` 范围的句子永远不写明文。
//! * **保留期**:启动时按 [`lueying_core::typing_log::RETENTION_DAYS`] 清理
//!   过期记录文件,只动本模块自己的两份文件。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};

use lueying_core::typing_log::{self, Sentence};

/// 热路径与后台线程之间的批次数上限。满载安全丢弃,`try_send` 永不阻塞。
pub const TYPING_QUEUE_CAPACITY: usize = 16;
/// 单次落盘最多合并的句子数:持续灌入时也绝不无限扩批。
pub const MAX_BATCH_SENTENCES: usize = 256;
/// 一轮最多从通道取几批;剩下的留到下一轮,保证单轮工作量有界。
const MAX_DRAIN_ROUNDS: usize = 8;
/// 等写屏障的上限。只在显式撤销授权时阻塞,不在按键线程。
pub const BARRIER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 记录目录;没有 LOCALAPPDATA 时为 None。只算路径,不建目录。
pub fn dir() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("lueying")
            .join("typing"),
    )
}

/// 热路径与后台线程之间的一条工作项。
///
/// 批次自己带着授权代:入队时的代就是这批句子的“身份证”。后台线程写盘前
/// 拿它和当前代逐字比对,不等就整批丢弃并计入 [`TypingSender::stale_sentences`]。
enum Work {
    /// 一批已收齐的句子,绑定入队时的授权代。
    Batch {
        epoch: u64,
        sentences: Vec<Sentence>,
    },
    /// 写屏障:处理到这里的批次都已写完或丢弃,回 ACK。
    ///
    /// `epoch` 是撤销授权的代次;ACK 带回同一个值与失败标志,调用方据此确认
    /// 「撤销之后不再有明文字节」以及「是否有写盘失败」。
    Barrier {
        epoch: u64,
        ack: mpsc::SyncSender<BarrierAck>,
    },
}

/// 后台线程对写屏障的确认。`failed` 为真表示屏障之前有写盘失败或已锁闭。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct BarrierAck {
    epoch: u64,
    failed: bool,
}

/// 一次授权切换的回执。只含聚合数字,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AuthReceipt {
    /// 切换后是否允许收句。
    pub enabled: bool,
    /// 切换后的授权代次(撤销时自增,打开不推进)。
    pub epoch: u64,
    /// 是否处于失败锁闭。锁闭时 `enabled` 恒为 `false`。
    pub locked: bool,
    /// 本次打开是否因失败锁闭被拒绝。
    pub rejected: bool,
}

/// 一次投递的回执。只含聚合数字,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeliveryReceipt {
    /// 调用方声称/入队使用的授权代。
    pub epoch: u64,
    /// 本批句子数。
    pub sentences: usize,
    /// 是否进入有界队列。`false` 表示被丢弃。
    pub accepted: bool,
    /// 是否因为代次过期被拒。
    pub stale: bool,
    /// 是否因为失败锁闭被拒。
    pub locked: bool,
}

/// 一次撤销授权的结果。只含聚合数字,不含正文。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RevokeReport {
    /// 撤销后的授权状态(恒为 `false`)。
    pub enabled: bool,
    /// 本次撤销前后被丢弃的句子数增量(含屏障前排队批次)。
    pub dropped_sentences: u64,
    /// 写屏障是否确认(ACK 到达且没有失败)。未确认时不得宣称「零明文」。
    pub barrier_acked: bool,
    /// 撤销前已成功写入的句子数。
    pub written_before_revoke: u64,
    /// 本次撤销的授权代次。
    pub epoch: u64,
    /// 撤销后是否处于失败锁闭。
    pub locked: bool,
    /// 屏障排空时按旧代丢弃的句子数(撤销清队的直接证据)。
    pub stale_dropped: u64,
}

/// 发送端与后台线程共享的全部聚合状态。
///
/// 除两把只保护状态转换/低频动作的短锁外没有锁:计数全是原子量,不含正文。
struct Shared {
    enabled: AtomicBool,
    epoch: AtomicU64,
    locked: AtomicBool,
    queued: AtomicUsize,
    dropped_batches: AtomicU64,
    dropped_sentences: AtomicU64,
    stale_sentences: AtomicU64,
    written_sentences: AtomicU64,
    max_batch: AtomicUsize,
    revoked_batches: AtomicU64,
    revoked_sentences: AtomicU64,
    barrier_acks: AtomicU64,
    failures: AtomicU64,
    failure_reason: Mutex<Option<String>>,
    /// 授权状态转换:停收/开收 + 代次。只覆盖两条原子写,绝不覆盖通道或磁盘。
    state: Mutex<()>,
    /// 串行化授权/撤销这类低频显式动作;按键路径不碰。
    ops: Mutex<()>,
}

impl Shared {
    fn new(opt_in: bool) -> Self {
        Self {
            enabled: AtomicBool::new(opt_in),
            epoch: AtomicU64::new(0),
            locked: AtomicBool::new(false),
            queued: AtomicUsize::new(0),
            dropped_batches: AtomicU64::new(0),
            dropped_sentences: AtomicU64::new(0),
            stale_sentences: AtomicU64::new(0),
            written_sentences: AtomicU64::new(0),
            max_batch: AtomicUsize::new(0),
            revoked_batches: AtomicU64::new(0),
            revoked_sentences: AtomicU64::new(0),
            barrier_acks: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            failure_reason: Mutex::new(None),
            state: Mutex::new(()),
            ops: Mutex::new(()),
        }
    }

    fn state_guard(&self) -> MutexGuard<'_, ()> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn ops_guard(&self) -> MutexGuard<'_, ()> {
        self.ops.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// 整批丢弃:批次数 +1,句子数按实际长度累计。
    fn count_dropped(&self, sentences: usize) {
        self.dropped_batches.fetch_add(1, Ordering::Relaxed);
        self.dropped_sentences
            .fetch_add(sentences as u64, Ordering::Relaxed);
    }

    /// 旧代批次:整批丢弃,并单独累计“旧代”计数。
    fn count_stale(&self, sentences: usize) {
        self.stale_sentences
            .fetch_add(sentences as u64, Ordering::Relaxed);
        self.count_dropped(sentences);
    }

    fn dequeue(&self) {
        let _ = self
            .queued
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |depth| {
                Some(depth.saturating_sub(1))
            });
    }

    /// 失败锁闭:第一次失败时留日志并置位,之后只保持锁闭。
    fn fail(&self, reason: &str) {
        self.enabled.store(false, Ordering::Release);
        if !self.locked.swap(true, Ordering::AcqRel) {
            self.failures.fetch_add(1, Ordering::Relaxed);
            let mut slot = self
                .failure_reason
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *slot = Some(reason.to_string());
            println!("打字记录失败锁闭: {reason}");
        }
        // 与并发的 authorize(true) 赛跑时也保持“锁闭即停收”:即使对方刚刚
        // 把 enabled 置真,这里也把它按回去。
        self.enabled.store(false, Ordering::Release);
    }
}

/// 非阻塞的句子发送端。
///
/// 这是按键线程唯一能碰到的落盘接口:没有磁盘 I/O,通道满或功能关闭时只做
/// 一次计数就返回;唯一的一把状态锁只覆盖两条原子读写与一次 `try_send`,
/// 绝不等待后台线程或磁盘。
pub struct TypingSender {
    tx: Option<mpsc::SyncSender<Work>>,
    shared: Arc<Shared>,
}

impl TypingSender {
    /// 完全不落盘的发送端(功能关闭或没有可写目录)。
    pub fn disabled() -> Self {
        Self {
            tx: None,
            shared: Arc::new(Shared::new(false)),
        }
    }

    /// 提交一批句子(使用当前授权代)。空批次不产生任何动作。
    ///
    /// 返回 `Err(())` 只表示「这批没有进入队列」:功能关闭、代次过期、失败
    /// 锁闭、通道满或后台线程已经退出。调用方可以安全忽略结果,热路径绝不等待。
    pub fn send(&self, sentences: Vec<Sentence>) -> Result<(), ()> {
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        if self.deliver(epoch, sentences).accepted {
            Ok(())
        } else {
            Err(())
        }
    }

    /// 按指定授权代提交一批句子,并返回投递回执。
    ///
    /// 中间批联编的调用方应把授权回执里的 `epoch` 原样带回来:代次在撤销后
    /// 自增,旧代的迟到批次会被直接拒绝,绝不写进撤销后重新打开的文件。
    pub fn deliver(&self, epoch: u64, sentences: Vec<Sentence>) -> DeliveryReceipt {
        let count = sentences.len();
        if count == 0 {
            return DeliveryReceipt {
                epoch,
                sentences: 0,
                accepted: true,
                stale: false,
                locked: false,
            };
        }
        // 与撤销的状态转换互斥:撤销拿到这把锁之后,不可能再有批次入队。
        let _state = self.shared.state_guard();
        let current = self.shared.epoch.load(Ordering::Acquire);
        let stale = epoch != current;
        let locked = self.shared.locked.load(Ordering::Acquire);
        if stale {
            self.shared.count_stale(count);
            return DeliveryReceipt {
                epoch,
                sentences: count,
                accepted: false,
                stale: true,
                locked,
            };
        }
        if locked || !self.shared.enabled.load(Ordering::Acquire) {
            self.shared.count_dropped(count);
            return DeliveryReceipt {
                epoch,
                sentences: count,
                accepted: false,
                stale: false,
                locked,
            };
        }
        let Some(tx) = &self.tx else {
            self.shared.count_dropped(count);
            return DeliveryReceipt {
                epoch,
                sentences: count,
                accepted: false,
                stale: false,
                locked: false,
            };
        };
        // 先加深再入队:后台线程可以立刻取走并减一,不会把计数永久留成 1。
        self.shared.queued.fetch_add(1, Ordering::Relaxed);
        match tx.try_send(Work::Batch { epoch, sentences }) {
            Ok(()) => DeliveryReceipt {
                epoch,
                sentences: count,
                accepted: true,
                stale: false,
                locked: false,
            },
            Err(mpsc::TrySendError::Full(_)) => {
                self.shared.dequeue();
                // 满载/断开:整批安全丢弃,绝不在热路径重试或阻塞。
                self.shared.count_dropped(count);
                DeliveryReceipt {
                    epoch,
                    sentences: count,
                    accepted: false,
                    stale: false,
                    locked: false,
                }
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.shared.dequeue();
                self.shared.count_dropped(count);
                self.shared.fail("落盘通道断开");
                DeliveryReceipt {
                    epoch,
                    sentences: count,
                    accepted: false,
                    stale: false,
                    locked: true,
                }
            }
        }
    }

    /// 设置里的开关变化,返回授权回执。
    ///
    /// 关闭走 [`Self::revoke`]:立即停收、作废已排队批次并等写屏障;开启只是
    /// 重新允许收句。失败锁闭后开启会被拒绝,`rejected == true`。
    ///
    /// 这个函数最多阻塞 [`BARRIER_TIMEOUT`],只由显式用户动作(设置页开关/
    /// 退出)调用,不在按键线程。
    pub fn authorize(&self, on: bool) -> AuthReceipt {
        let _ops = self.shared.ops_guard();
        if !on {
            let report = self.revoke_locked();
            return AuthReceipt {
                enabled: report.enabled,
                epoch: report.epoch,
                locked: report.locked,
                rejected: false,
            };
        }
        let _state = self.shared.state_guard();
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        if self.shared.locked.load(Ordering::Acquire) {
            println!("打字记录失败锁闭: 拒绝重新授权(epoch {epoch})");
            return AuthReceipt {
                enabled: false,
                epoch,
                locked: true,
                rejected: true,
            };
        }
        self.shared.enabled.store(true, Ordering::Release);
        if self.shared.locked.load(Ordering::Acquire) {
            // 在拿锁与置真之间发生了写盘失败:不能留下 enabled=true。
            self.shared.enabled.store(false, Ordering::Release);
            return AuthReceipt {
                enabled: false,
                epoch,
                locked: true,
                rejected: true,
            };
        }
        AuthReceipt {
            enabled: true,
            epoch,
            locked: false,
            rejected: false,
        }
    }

    /// 旧接口:开关变化。等价于 [`Self::authorize`],保留签名供中间批联编。
    pub fn set_enabled(&self, on: bool) {
        let _ = self.authorize(on);
    }

    /// 撤销授权:停收 → 推进代次(旧队列立即作废) → 等写屏障。
    ///
    /// 返回的报告是撤销全部完成之后的真实状态;`barrier_acked == false` 表示
    /// 后台线程没有在 [`BARRIER_TIMEOUT`] 内确认,或者屏障之前已有写盘失败,
    /// 调用方必须按「未确认」处理并停止宣称零明文,绝不能默认乐观。任何未确认
    /// 都会触发失败锁闭,之后不得重新打开。
    pub fn revoke(&self) -> RevokeReport {
        let _ops = self.shared.ops_guard();
        self.revoke_locked()
    }

    fn revoke_locked(&self) -> RevokeReport {
        // 基线在读取消/推进代次之前取:撤销窗口内后台线程与热路径的丢弃
        // 都会完整计入本次报告。
        let dropped_before = self.shared.dropped_sentences.load(Ordering::Relaxed);
        let dropped_batches_before = self.shared.dropped_batches.load(Ordering::Relaxed);
        let stale_before = self.shared.stale_sentences.load(Ordering::Relaxed);
        let epoch = {
            // 极短的状态锁:先停收,再推进代次。拿锁之前已经入队的批次仍然
            // 排在屏障之前;拿锁之后的投递一律被 `enabled == false` 拒绝。
            let _state = self.shared.state_guard();
            self.shared.enabled.store(false, Ordering::Release);
            self.shared
                .epoch
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1)
        };

        let Some(tx) = &self.tx else {
            // 没有通道就没有在途写盘;除既有锁闭外可以诚实地确认屏障。
            let locked = self.shared.locked.load(Ordering::Acquire);
            return RevokeReport {
                enabled: false,
                dropped_sentences: self
                    .shared
                    .dropped_sentences
                    .load(Ordering::Relaxed)
                    .saturating_sub(dropped_before),
                barrier_acked: !locked,
                written_before_revoke: self.shared.written_sentences.load(Ordering::Relaxed),
                epoch,
                locked,
                stale_dropped: self
                    .shared
                    .stale_sentences
                    .load(Ordering::Relaxed)
                    .saturating_sub(stale_before),
            };
        };

        let (ack, wait) = mpsc::sync_channel(1);
        let started = std::time::Instant::now();
        let mut barrier_queued = false;
        loop {
            match tx.try_send(Work::Barrier {
                epoch,
                ack: ack.clone(),
            }) {
                Ok(()) => {
                    barrier_queued = true;
                    break;
                }
                Err(mpsc::TrySendError::Full(_)) if started.elapsed() < BARRIER_TIMEOUT => {
                    // 队列满:后台线程正从另一端取;短暂退让后重试,
                    // 绝不在满载时丢掉屏障。
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        let mut acked = false;
        if barrier_queued {
            match wait.recv_timeout(BARRIER_TIMEOUT) {
                Ok(reply) => {
                    acked = reply.epoch == epoch && !reply.failed;
                    if !acked {
                        // 回执失败/代次不匹配:后台线程可能已锁闭,或者回执
                        // 本身不可信。无论哪种都不得宣称成功。
                        self.shared.fail("撤销写屏障未确认");
                    }
                }
                Err(_) => self.shared.fail("撤销写屏障未确认"),
            }
        } else {
            self.shared.fail("撤销写屏障无法入队(通道断开)");
        }
        if acked {
            self.shared.barrier_acks.fetch_add(1, Ordering::Relaxed);
        }
        let dropped = self
            .shared
            .dropped_sentences
            .load(Ordering::Relaxed)
            .saturating_sub(dropped_before);
        let dropped_batches = self
            .shared
            .dropped_batches
            .load(Ordering::Relaxed)
            .saturating_sub(dropped_batches_before);
        let stale = self
            .shared
            .stale_sentences
            .load(Ordering::Relaxed)
            .saturating_sub(stale_before);
        self.shared
            .revoked_sentences
            .fetch_add(dropped, Ordering::Relaxed);
        self.shared
            .revoked_batches
            .fetch_add(dropped_batches, Ordering::Relaxed);
        RevokeReport {
            enabled: false,
            dropped_sentences: dropped,
            barrier_acked: acked,
            written_before_revoke: self.shared.written_sentences.load(Ordering::Relaxed),
            epoch,
            locked: self.shared.locked.load(Ordering::Acquire),
            stale_dropped: stale,
        }
    }

    /// 当前是否允许明文落盘。
    pub fn enabled(&self) -> bool {
        self.shared.enabled.load(Ordering::Acquire)
    }

    /// 是否因写盘/屏障失败进入不可重开的锁闭状态。
    pub fn locked(&self) -> bool {
        self.shared.locked.load(Ordering::Acquire)
    }

    /// 失败锁闭的原因(只在第一次失败时记录)。返回克隆,便于日志展示。
    pub fn failure_reason(&self) -> Option<String> {
        self.shared
            .failure_reason
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// 通道中尚未被后台线程取走的批次数(只读聚合值)。
    pub fn queued(&self) -> usize {
        self.shared.queued.load(Ordering::Relaxed)
    }

    /// 队列容量。
    pub const fn capacity(&self) -> usize {
        TYPING_QUEUE_CAPACITY
    }

    /// 被丢弃的批次数(关闭/满载/断开/旧代/失败)。
    pub fn dropped_batches(&self) -> u64 {
        self.shared.dropped_batches.load(Ordering::Relaxed)
    }

    /// 被丢弃的句子数。
    pub fn dropped_sentences(&self) -> u64 {
        self.shared.dropped_sentences.load(Ordering::Relaxed)
    }

    /// 因授权代过期被丢弃的句子数。
    pub fn stale_sentences(&self) -> u64 {
        self.shared.stale_sentences.load(Ordering::Relaxed)
    }

    /// 成功写入的句子数(写盘失败不计)。
    pub fn written_sentences(&self) -> u64 {
        self.shared.written_sentences.load(Ordering::Relaxed)
    }

    /// 单次落盘出现过的最大批量;压力测试据此断言严格有界。
    pub fn max_batch(&self) -> usize {
        self.shared.max_batch.load(Ordering::Relaxed)
    }

    /// 撤销授权时被丢弃的批次数。
    pub fn revoked_batches(&self) -> u64 {
        self.shared.revoked_batches.load(Ordering::Relaxed)
    }

    /// 撤销授权时被丢弃的句子数。
    pub fn revoked_sentences(&self) -> u64 {
        self.shared.revoked_sentences.load(Ordering::Relaxed)
    }

    /// 成功确认过的写屏障次数。
    pub fn barrier_acks(&self) -> u64 {
        self.shared.barrier_acks.load(Ordering::Relaxed)
    }

    /// 失败锁闭次数(0 或 1;锁闭不可解除)。
    pub fn failures(&self) -> u64 {
        self.shared.failures.load(Ordering::Relaxed)
    }

    /// 当前授权代次:每次撤销自增。
    pub fn epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::Relaxed)
    }
}

impl Default for TypingSender {
    fn default() -> Self {
        Self::disabled()
    }
}

/// 启动落盘线程并返回发送端。
///
/// `opt_in` 是设置里的开关初值:为假时线程照常存在(支持之后热开启),
/// 但不会写任何文件。通道关闭(进程退出)时线程随之结束。
pub fn spawn(opt_in: bool) -> TypingSender {
    spawn_with_root(dir(), opt_in)
}

/// 指定记录目录的启动入口。`None` 表示只丢弃、不建目录、不写文件。
fn spawn_with_root(root: Option<PathBuf>, opt_in: bool) -> TypingSender {
    let shared = Arc::new(Shared::new(opt_in));
    let (tx, rx) = mpsc::sync_channel::<Work>(TYPING_QUEUE_CAPACITY);
    let worker = Worker {
        shared: Arc::clone(&shared),
        root,
    };
    if std::thread::Builder::new()
        .name("lueying-typing".into())
        .spawn(move || worker.run(rx))
        .is_err()
    {
        // 线程起不来就彻底不落盘,绝不退回同步写;也不能允许之后重开。
        shared.fail("落盘线程启动失败");
    }
    TypingSender {
        tx: Some(tx),
        shared,
    }
}

/// 后台落盘器。独占接收端,热路径不取任何锁。
struct Worker {
    shared: Arc<Shared>,
    root: Option<PathBuf>,
}

impl Worker {
    /// 写盘前核代:代次必须仍是当前代,并且授权仍然打开。
    fn is_current(&self, epoch: u64) -> bool {
        epoch == self.shared.epoch.load(Ordering::Acquire)
            && self.shared.enabled.load(Ordering::Acquire)
    }

    fn ack(&self, epoch: u64, ack: mpsc::SyncSender<BarrierAck>) {
        let failed = self.shared.locked.load(Ordering::Acquire);
        let _ = ack.send(BarrierAck { epoch, failed });
    }

    fn run(self, rx: mpsc::Receiver<Work>) {
        let Some(dir) = self.root.clone() else {
            // 没有可写目录:只丢弃,不建目录、不写文件。
            while let Ok(work) = rx.recv() {
                match work {
                    Work::Batch { sentences, .. } => {
                        self.shared.dequeue();
                        self.shared.count_dropped(sentences.len());
                    }
                    Work::Barrier { epoch, ack } => {
                        let _ = ack.send(BarrierAck {
                            epoch,
                            failed: false,
                        });
                    }
                }
            }
            return;
        };
        let _ = typing_log::prune(&dir, typing_log::RETENTION_DAYS);
        while let Ok(first) = rx.recv() {
            if self.shared.locked.load(Ordering::Acquire) {
                // 失败锁闭后只排空:批次丢弃,屏障如实回 failed,绝不写盘。
                match first {
                    Work::Batch { sentences, .. } => {
                        self.shared.dequeue();
                        self.shared.count_dropped(sentences.len());
                    }
                    Work::Barrier { epoch, ack } => {
                        let _ = ack.send(BarrierAck {
                            epoch,
                            failed: true,
                        });
                    }
                }
                continue;
            }
            let (batch_epoch, mut batch) = match first {
                Work::Batch { epoch, sentences } => {
                    self.shared.dequeue();
                    (epoch, sentences)
                }
                Work::Barrier { epoch, ack } => {
                    self.ack(epoch, ack);
                    continue;
                }
            };
            if !self.is_current(batch_epoch) {
                self.shared.count_stale(batch.len());
                continue;
            }
            let mut rounds = 1usize;
            let mut barrier = None;
            while rounds < MAX_DRAIN_ROUNDS && batch.len() < MAX_BATCH_SENTENCES {
                match rx.try_recv() {
                    Ok(Work::Batch { epoch, sentences }) => {
                        self.shared.dequeue();
                        rounds += 1;
                        if epoch != batch_epoch || !self.is_current(epoch) {
                            // 同一轮里混入旧代:整批丢弃,绝不并入待写批次。
                            self.shared.count_stale(sentences.len());
                            continue;
                        }
                        batch.extend(sentences);
                    }
                    Ok(Work::Barrier { epoch, ack }) => {
                        barrier = Some((epoch, ack));
                        break;
                    }
                    Err(_) => break,
                }
            }
            // 严格有界:超出的句子直接丢弃并计数,不让批量随灌入无限增长。
            let overflow = batch.len().saturating_sub(MAX_BATCH_SENTENCES);
            if overflow > 0 {
                batch.truncate(MAX_BATCH_SENTENCES);
                self.shared.count_dropped(overflow);
            }
            self.shared
                .max_batch
                .fetch_max(batch.len(), Ordering::Relaxed);
            // 写前核代:即使批次已经取出,撤权后也绝不落盘。
            if self.shared.locked.load(Ordering::Acquire) {
                self.shared.count_dropped(batch.len());
                if let Some((epoch, ack)) = barrier {
                    let _ = ack.send(BarrierAck {
                        epoch,
                        failed: true,
                    });
                }
                continue;
            }
            if batch_epoch != self.shared.epoch.load(Ordering::Acquire) {
                self.shared.count_stale(batch.len());
                if let Some((epoch, ack)) = barrier {
                    self.ack(epoch, ack);
                }
                continue;
            }
            if !self.shared.enabled.load(Ordering::Acquire) {
                self.shared.count_dropped(batch.len());
                if let Some((epoch, ack)) = barrier {
                    self.ack(epoch, ack);
                }
                continue;
            }
            if let Err(error) = typing_log::append(&dir, &batch) {
                self.shared.count_dropped(batch.len());
                self.shared.fail(&format!("落盘写入失败: {error}"));
            } else {
                self.shared
                    .written_sentences
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
            }
            // 写完之后才确认屏障:ACK 即「之前的批次都不再有在途写盘」。
            if let Some((epoch, ack)) = barrier {
                self.ack(epoch, ack);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentence(text: &str) -> Sentence {
        Sentence {
            clean: true,
            line: format!("user-live\tuser\tni\t{text}\t"),
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if condition() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        false
    }

    fn sender_with_queue(tx: mpsc::SyncSender<Work>, enabled: bool) -> TypingSender {
        TypingSender {
            tx: Some(tx),
            shared: Arc::new(Shared::new(enabled)),
        }
    }

    #[test]
    fn disabled_sender_never_enqueues_or_writes() {
        let sender = TypingSender::disabled();
        assert!(!sender.enabled());
        assert!(sender.send(vec![sentence("你")]).is_err());
        assert_eq!(sender.queued(), 0);
        assert_eq!(sender.dropped_batches(), 1);
        assert_eq!(sender.dropped_sentences(), 1);
    }

    #[test]
    fn a_full_bounded_queue_drops_new_batches_and_never_blocks() {
        // 不启动后台线程,直接观察满载行为:容量满后 try_send 立即失败。
        let (tx, _rx) = mpsc::sync_channel::<Work>(TYPING_QUEUE_CAPACITY);
        let sender = sender_with_queue(tx, true);
        for index in 0..TYPING_QUEUE_CAPACITY * 4 {
            let _ = sender.send(vec![sentence("你")]);
            assert!(
                sender.queued() <= TYPING_QUEUE_CAPACITY,
                "第 {index} 次提交后队列越界"
            );
        }
        assert_eq!(sender.queued(), TYPING_QUEUE_CAPACITY);
        assert_eq!(sender.dropped_batches(), (TYPING_QUEUE_CAPACITY * 3) as u64);
    }

    #[test]
    fn concurrent_senders_fill_the_bounded_queue_without_growth_or_blocking() {
        // 并发满队:4 个线程同时灌入,队列严格有界,发送端从不阻塞。
        let (tx, _rx) = mpsc::sync_channel::<Work>(TYPING_QUEUE_CAPACITY);
        let sender = Arc::new(sender_with_queue(tx, true));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let sender = Arc::clone(&sender);
            handles.push(std::thread::spawn(move || {
                for _ in 0..2_000 {
                    let _ = sender.send(vec![sentence("并")]);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("并发发送线程不得 panic");
        }
        let total = 4 * 2_000;
        assert_eq!(sender.queued(), TYPING_QUEUE_CAPACITY);
        assert_eq!(
            sender.dropped_batches(),
            (total - TYPING_QUEUE_CAPACITY) as u64
        );
        assert_eq!(sender.dropped_sentences(), sender.dropped_batches());
        println!(
            "PKG17_QUEUE_CONCURRENT queued={} capacity={} dropped_batches={} unbounded_growth=0",
            sender.queued(),
            TYPING_QUEUE_CAPACITY,
            sender.dropped_batches()
        );
    }

    #[test]
    fn opt_in_off_writes_no_plaintext_and_on_writes_bounded_batches() {
        let dir = tempfile::tempdir().unwrap();
        let sender = spawn_with_root(Some(dir.path().to_path_buf()), false);
        // 关闭状态下灌入远超容量的批次:磁盘必须为零文件。
        for _ in 0..TYPING_QUEUE_CAPACITY * 2 {
            let _ = sender.send(vec![sentence("你"); MAX_BATCH_SENTENCES]);
        }
        assert!(wait_until(|| sender.queued() == 0));
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "关闭时不得写任何明文文件"
        );
        assert!(sender.dropped_sentences() > 0);

        assert!(sender.authorize(true).enabled);
        for _ in 0..4 {
            let _ = sender.send(vec![sentence("你"); MAX_BATCH_SENTENCES]);
        }
        assert!(wait_until(|| sender.queued() == 0));
        assert!(wait_until(|| sender.written_sentences() > 0));
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_some());
        assert!(sender.max_batch() <= MAX_BATCH_SENTENCES);
    }

    #[test]
    fn a_ten_thousand_sentence_flood_never_grows_the_queue_or_batch_without_bound() {
        // 模拟磁盘卡死:消费端完全不读,发送端仍然只能塞满有界队列。
        let (tx, _rx) = mpsc::sync_channel::<Work>(TYPING_QUEUE_CAPACITY);
        let sender = sender_with_queue(tx, true);
        for _ in 0..10_000 {
            let _ = sender.send(vec![sentence("你")]);
            assert!(
                sender.queued() <= TYPING_QUEUE_CAPACITY,
                "压力灌入后队列必须严格有界"
            );
        }
        assert_eq!(sender.queued(), TYPING_QUEUE_CAPACITY);
        assert_eq!(
            sender.dropped_batches(),
            (10_000 - TYPING_QUEUE_CAPACITY) as u64
        );
        assert!(sender.dropped_sentences() > 0);
        println!(
            "PKG17_TYPING queued={} capacity={} dropped_batches={} unbounded_growth=0",
            sender.queued(),
            TYPING_QUEUE_CAPACITY,
            sender.dropped_batches()
        );
    }

    #[test]
    fn retention_prunes_only_old_record_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        typing_log::append(root, &[sentence("你")]).unwrap();
        let path = root.join("typing-log.tsv");
        assert!(path.exists());
        // 把修改时间调到 30 天前:超过 7 天保留期。
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
        file.set_modified(old).unwrap();
        drop(file);
        assert_eq!(
            typing_log::prune(root, typing_log::RETENTION_DAYS).unwrap(),
            1
        );
        assert!(!path.exists(), "超过保留期的记录必须清理");
        // 新文件不受影响。
        typing_log::append(root, &[sentence("你")]).unwrap();
        assert_eq!(
            typing_log::prune(root, typing_log::RETENTION_DAYS).unwrap(),
            0
        );
        assert!(path.exists());
    }

    // ---- PKG-17 / R17L:撤销授权 + 代次绑定 + 写屏障 + 失败锁闭 ----

    #[test]
    fn revoke_stops_collection_immediately_and_acks_a_write_barrier() {
        let dir = tempfile::tempdir().unwrap();
        let sender = spawn_with_root(Some(dir.path().to_path_buf()), true);
        // 关闭授权之前先写进一批。
        assert!(sender.send(vec![sentence("先")]).is_ok());
        assert!(wait_until(|| sender.written_sentences() == 1));

        // 再塞满队列,然后撤销:撤销必须等到屏障 ACK。
        for _ in 0..TYPING_QUEUE_CAPACITY {
            let _ = sender.send(vec![sentence("后")]);
        }
        let report = sender.revoke();
        assert!(!sender.enabled());
        assert!(report.barrier_acked, "撤销必须等到写屏障 ACK");
        assert!(!report.enabled);
        assert!(!report.locked);
        assert_eq!(report.epoch, 1);
        assert_eq!(sender.queued(), 0, "屏障之后队列必须清空");

        // 撤销之后:热路径直接丢弃,绝不再入队。
        let before = sender.written_sentences();
        assert!(sender.send(vec![sentence("停")]).is_err());
        assert_eq!(sender.written_sentences(), before);
        assert!(sender.barrier_acks() >= 1);
        println!(
            "PKG17_REVOKE epoch={} barrier_acked={} stale_dropped={} written={} fake_success=0",
            report.epoch, report.barrier_acked, report.stale_dropped, report.written_before_revoke
        );
    }

    #[test]
    fn revoke_on_a_disabled_sender_is_idempotent_and_never_claims_false_success() {
        let sender = TypingSender::disabled();
        let report = sender.revoke();
        assert!(!report.enabled);
        assert!(report.barrier_acked);
        assert!(!report.locked);
        assert_eq!(report.written_before_revoke, 0);
        assert_eq!(sender.epoch(), 1, "撤销必须推进授权代次");
        assert_eq!(sender.revoke().epoch, 2);
    }

    #[test]
    fn a_disconnected_barrier_locks_closed_and_refuses_reopen() {
        let (tx, rx) = mpsc::sync_channel::<Work>(TYPING_QUEUE_CAPACITY);
        let sender = sender_with_queue(tx, true);
        // 后台线程/接收端消失:屏障不可能确认。
        drop(rx);
        let report = sender.revoke();
        assert!(!report.enabled);
        assert!(!report.barrier_acked, "断连不得报告屏障成功");
        assert!(report.locked, "断连必须锁闭");
        assert_eq!(report.epoch, 1);
        let reason = sender.failure_reason().unwrap_or_default();
        assert!(
            reason.contains("屏障") || reason.contains("断开"),
            "需留失败锁闭日志: {reason}"
        );

        let receipt = sender.authorize(true);
        assert!(receipt.rejected, "失败锁闭禁止重开");
        assert!(!receipt.enabled && receipt.locked);
        assert!(sender.send(vec![sentence("你")]).is_err());
        println!(
            "PKG17_DISCONNECT barrier_acked={} locked={} reopen_rejected={} fake_success=0",
            report.barrier_acked, report.locked, receipt.rejected
        );
    }

    #[test]
    fn a_write_failure_locks_closed_and_never_claims_success() {
        let dir = tempfile::tempdir().unwrap();
        // 记录目录的位置是一个普通文件:create_dir_all/append 必然失败。
        let blocked = dir.path().join("not-a-directory");
        std::fs::write(&blocked, b"x").unwrap();
        let sender = spawn_with_root(Some(blocked), true);
        assert!(sender.send(vec![sentence("你")]).is_ok());
        assert!(wait_until(|| sender.locked()), "写入失败必须锁闭");
        assert!(!sender.enabled());
        let reason = sender.failure_reason().unwrap_or_default();
        assert!(reason.contains("落盘"), "失败锁闭需留原因日志: {reason}");
        assert_eq!(sender.failures(), 1);

        let receipt = sender.authorize(true);
        assert!(receipt.rejected && !receipt.enabled && receipt.locked);
        assert!(sender.send(vec![sentence("你")]).is_err());

        let report = sender.revoke();
        assert!(!report.barrier_acked, "失败后不得报告屏障成功");
        assert!(report.locked);
        assert_eq!(report.epoch, 1);
        println!(
            "PKG17_WRITE_FAIL locked={} barrier_acked={} reason={:?} fake_success=0",
            report.locked, report.barrier_acked, reason
        );
    }

    /// 用 FIFO 制造一个真实的「写盘进行中」:worker 打开 `typing-log.tsv` 会
    /// 阻塞到有读者。撤销必须等这个在途写完成;屏障之后的旧代批次全部丢弃。
    #[cfg(unix)]
    #[test]
    fn revoke_during_an_inflight_write_waits_and_reopen_never_gets_the_old_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("typing-log.tsv");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("需要 mkfifo 来制造在途写");
        assert!(status.success());

        let sender = spawn_with_root(Some(dir.path().to_path_buf()), true);
        assert!(sender.send(vec![sentence("旧0")]).is_ok());
        // worker 取走批次并阻塞在 FIFO 的 open(没有读者):写已在途。
        assert!(wait_until(|| sender.queued() == 0), "worker 未取走在途批次");
        // 再排两批旧代:撤销时必须清队作废。
        assert!(sender.send(vec![sentence("旧1")]).is_ok());
        assert!(sender.send(vec![sentence("旧2")]).is_ok());

        let (report_tx, report_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let sender_ref = &sender;
            scope.spawn(move || {
                report_tx.send(sender_ref.revoke()).unwrap();
            });
            // 在途写还卡在 FIFO open:撤销绝不能提前返回。
            assert!(
                report_rx
                    .recv_timeout(std::time::Duration::from_millis(150))
                    .is_err(),
                "撤销在在途写完成前就返回了"
            );
            // 放行读者:worker 完成在途写,再按旧代丢弃排队的批次并确认屏障。
            let text = std::fs::read_to_string(&fifo).unwrap();
            assert!(text.contains("旧0"), "在途写必须在撤销返回前完成");
            assert!(
                !text.contains("旧1") && !text.contains("旧2"),
                "排队中的旧代不得在撤销后落盘"
            );
        });
        let report = report_rx.recv().unwrap();
        assert!(report.barrier_acked, "屏障必须确认");
        assert!(!report.locked, "正常撤销不得锁闭");
        assert_eq!(report.epoch, 1);
        assert!(
            report.stale_dropped >= 2,
            "撤销必须清掉排队中的旧代,实际 {}",
            report.stale_dropped
        );
        assert_eq!(sender.queued(), 0);

        // 立即重开:FIFO 换成普通文件,新代只写新文件。
        std::fs::remove_file(&fifo).unwrap();
        let reopened = sender.authorize(true);
        assert!(reopened.enabled && !reopened.rejected);
        assert_eq!(reopened.epoch, 1);
        assert!(sender.send(vec![sentence("新0")]).is_ok());
        assert!(
            wait_until(|| sender.written_sentences() >= 2),
            "新代句子未落盘"
        );
        let path = dir.path().join("typing-log.tsv");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("新0"));
        assert!(
            !text.contains("旧0") && !text.contains("旧1") && !text.contains("旧2"),
            "旧代落入新文件必须为 0"
        );

        // 旧代投递回执:stale=true / accepted=false;文件不再增长。
        let before = std::fs::metadata(&path).unwrap().len();
        let receipt = sender.deliver(0, vec![sentence("旧3")]);
        assert!(!receipt.accepted && receipt.stale && receipt.sentences == 1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let after = std::fs::metadata(&path).unwrap().len();
        assert_eq!(before, after, "旧代投递不得改变文件");
        assert!(sender.stale_sentences() >= 3);
        println!(
            "PKG17_BARRIER epoch={} barrier_acked={} stale_dropped={} reopen_epoch={} old_epoch_in_new_file=0 fake_success=0",
            report.epoch, report.barrier_acked, report.stale_dropped, reopened.epoch
        );
    }
}
