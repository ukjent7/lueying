//! 候选发布前的决策。推理线程只计算结果,由持有会话锁的请求应用结果并发布。

use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EnhanceMode {
    Base,
    Static,
    Predict,
}
impl EnhanceMode {
    pub(crate) fn parse(value: Option<&str>) -> Self {
        match value {
            Some("static") => Self::Static,
            None | Some("predict") => Self::Predict,
            _ => Self::Base,
        }
    }
    #[cfg(windows)]
    pub(crate) fn host() -> Self {
        #[cfg(all(test, debug_assertions))]
        if let Some(mode) = TEST_MODE.get() {
            return mode;
        }
        static MODE: OnceLock<EnhanceMode> = OnceLock::new();
        *MODE
            .get_or_init(|| Self::parse(std::env::var("LUEYING_W3_SERVER_ENHANCE").ok().as_deref()))
    }
}

#[cfg(windows)]
#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Process,
    Freeze,
    Normal,
    Reduced,
    Small,
    Queue,
    Score,
    Fusion,
    Publish,
    Fallback,
    Seal,
    Reply,
}
#[cfg(windows)]
static ELAPSED: [(AtomicU64, AtomicU64); Stage::Reply as usize + 1] =
    [const { (AtomicU64::new(0), AtomicU64::new(0)) }; Stage::Reply as usize + 1];
#[cfg(windows)]
pub(crate) struct Timer(Stage, Instant);
#[cfg(windows)]
impl Stage {
    pub(crate) fn start(self) -> Option<Timer> {
        (EnhanceMode::host() != EnhanceMode::Base).then(|| Timer(self, Instant::now()))
    }
    /// 匿名诊断只读累计次数与总纳秒。
    #[allow(dead_code)]
    pub(crate) fn snapshot(self) -> (u64, u64) {
        let (count, total_ns) = &ELAPSED[self as usize];
        (
            count.load(Ordering::Relaxed),
            total_ns.load(Ordering::Relaxed),
        )
    }
    fn record(self, started: Instant) {
        let (count, total_ns) = &ELAPSED[self as usize];
        count.fetch_add(1, Ordering::Relaxed);
        total_ns.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}
#[cfg(windows)]
impl Drop for Timer {
    fn drop(&mut self) {
        self.0.record(self.1);
    }
}

#[cfg(all(windows, test, debug_assertions))]
thread_local! {
    pub(crate) static TEST_MODE: Cell<Option<EnhanceMode>> = const { Cell::new(None) };
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn install_test_worker(
    state: &mut State,
) -> impl FnOnce() -> ScoreBudget + Send + use<> {
    let (tx, rx) = latest_channel::<Job>();
    state.sync_tx = Some(tx);
    move || {
        let job = rx.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
        assert!(job.pending.is_pending());
        let batch = ScoreBatch {
            frame_identity: job.request.frame_identity,
            model_revision: RANK_MODEL_REVISION,
            scores: job
                .request
                .candidates
                .iter()
                .map(|c| {
                    (
                        c.id,
                        lueying_ranking::ModelEvidence::left_context(-1.0, 1, 1.0),
                    )
                })
                .collect(),
            completion_status: lueying_ranking::CompletionStatus::Complete,
        };
        job.result.send(batch).unwrap();
        job.request.budget
    }
}

struct Slot<T> {
    pending: AtomicPtr<T>,
    clear_generation: AtomicU64,
    // A slot owns its pointee and may transfer it between threads.
    item: std::marker::PhantomData<std::sync::Mutex<T>>,
}

impl<T> Slot<T> {
    fn replace(&self, next: Option<Box<T>>) -> Option<Box<T>> {
        let next = next.map_or(ptr::null_mut(), Box::into_raw);
        let previous = self.pending.swap(next, Ordering::AcqRel);
        // Each swap transfers ownership of the previous pointer to exactly one caller.
        (!previous.is_null()).then(|| unsafe { Box::from_raw(previous) })
    }
}

impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        self.replace(None);
    }
}

pub(crate) struct LatestSender<T> {
    slot: Arc<Slot<T>>,
    wake: mpsc::SyncSender<()>,
    /// 提交时替换掉尚未执行的旧任务的次数;只做聚合计数。
    replaced: AtomicU64,
    #[cfg(windows)]
    cache: Option<mpsc::SyncSender<memory::Message>>,
}

struct LatestReceiver<T> {
    slot: Arc<Slot<T>>,
    wake: mpsc::Receiver<()>,
}

fn latest_channel<T: Send>() -> (LatestSender<T>, LatestReceiver<T>) {
    let slot = Arc::new(Slot {
        pending: AtomicPtr::new(ptr::null_mut()),
        clear_generation: AtomicU64::new(0),
        item: std::marker::PhantomData,
    });
    let (tx, rx) = mpsc::sync_channel(1);
    (
        LatestSender {
            slot: Arc::clone(&slot),
            wake: tx,
            replaced: AtomicU64::new(0),
            #[cfg(windows)]
            cache: None,
        },
        LatestReceiver { slot, wake: rx },
    )
}

impl<T> LatestSender<T> {
    fn submit(&self, job: T) -> bool {
        self.submit_counted(job).0
    }

    fn submit_counted(&self, job: T) -> (bool, bool) {
        // Dropping the displaced job disconnects its sole reply sender immediately.
        let replaced = self.slot.replace(Some(Box::new(job))).is_some();
        if replaced {
            self.replaced.fetch_add(1, Ordering::Relaxed);
        }
        (self.notify(), replaced)
    }

    /// 提交时替换待处理任务的累计次数。
    pub(crate) fn replaced(&self) -> u64 {
        self.replaced.load(Ordering::Relaxed)
    }

    fn notify(&self) -> bool {
        !matches!(
            self.wake.try_send(()),
            Err(mpsc::TrySendError::Disconnected(()))
        )
    }

    pub(crate) fn clear_history(&self) {
        self.slot.clear_generation.fetch_add(1, Ordering::Release);
        self.notify();
    }
}

impl<T> LatestReceiver<T> {
    fn recv(&self, wait: Option<Duration>) -> Result<Option<Box<T>>, mpsc::RecvTimeoutError> {
        match wait {
            Some(wait) => self.wake.recv_timeout(wait)?,
            None => self
                .wake
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)?,
        }
        Ok(self.slot.replace(None))
    }

    fn clear_generation(&self) -> u64 {
        self.slot.clear_generation.load(Ordering::Acquire)
    }
}

fn recv_deadline<T>(
    rx: &mpsc::Receiver<T>,
    deadline: Instant,
) -> Result<T, mpsc::RecvTimeoutError> {
    let remaining = deadline.saturating_duration_since(now());
    if remaining.is_zero() {
        return Err(mpsc::RecvTimeoutError::Timeout);
    }
    let result = rx.recv_timeout(remaining);
    if now() >= deadline {
        return Err(mpsc::RecvTimeoutError::Timeout);
    }
    result
}

#[cfg(windows)]
use std::cell::Cell;
#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(windows)]
use std::sync::OnceLock;

#[cfg(windows)]
use lueying_core::input_frame::{
    CancelToken, DraftAbort, MaterializedPage, PreparedPage, SealAudit, SealContextToken,
    SealFallback, SealGenerations, SealSlot, SealSwap, SealTarget, SealVerdict,
};
#[cfg(windows)]
use lueying_protocol::Reply;
#[cfg(windows)]
use lueying_ranking::admission::{
    CancelReason, CommitOutcome, CostBudgetConfig, DeadlineResolution, DeadlineSource, SealKind,
    TransactionAudit, TransactionKey, TransactionPhase, TransactionRegistry,
    admit_candidates_until, budget_for_cost_remaining_us, resolve_sync_deadline_ms,
};
#[cfg(windows)]
use lueying_ranking::{
    CandidateId, ModelCapabilities, ScoreBatch, ScoreBudget, ScoreCandidate, ScoreRequest,
};
#[cfg(windows)]
use lueying_rerank::{LatencyMetrics, Model, NeuralScorer, Rerank};
#[cfg(windows)]
use lueying_server::session_instance::{Gate, Lease, Live, freezes_reordering};

#[cfg(windows)]
use crate::imp::{FinishRejection, PreparedRequest, Published, Session, State};

#[cfg(windows)]
mod memory;
#[cfg(windows)]
pub(crate) use memory::{SessionMemory, page_index};

#[cfg(windows)]
impl LatestSender<Job> {
    pub(crate) fn memory_enabled(&self) -> bool {
        self.cache.is_some()
    }

    pub(crate) fn session_memory(&self, lease: Lease) -> Option<SessionMemory> {
        let cache = self.cache.as_ref()?;
        Some(SessionMemory::new(lease, self.wake.clone(), cache.clone()))
    }
}

/// 生产默认窗口;环境变量覆盖只经 `resolve_sync_deadline_ms` 的安全护栏。
#[cfg(windows)]
const SYNC_RERANK_DEADLINE: Duration = Duration::from_millis(12);
#[cfg(windows)]
static TIMEOUT: OnceLock<Duration> = OnceLock::new();
#[cfg(windows)]
static DEADLINE_RESOLUTION: OnceLock<DeadlineResolution> = OnceLock::new();

/// 截止窗口覆盖的匿名审计计数;只留来源与次数,不含任何用户数据。
#[cfg(windows)]
struct DeadlineAudit {
    default: AtomicU64,
    accepted: AtomicU64,
    clamped_low: AtomicU64,
    clamped_high: AtomicU64,
    invalid: AtomicU64,
}

#[cfg(windows)]
impl DeadlineAudit {
    const fn new() -> Self {
        Self {
            default: AtomicU64::new(0),
            accepted: AtomicU64::new(0),
            clamped_low: AtomicU64::new(0),
            clamped_high: AtomicU64::new(0),
            invalid: AtomicU64::new(0),
        }
    }

    fn record(&self, source: DeadlineSource) {
        let counter = match source {
            DeadlineSource::Default => &self.default,
            DeadlineSource::Accepted => &self.accepted,
            DeadlineSource::ClampedLow => &self.clamped_low,
            DeadlineSource::ClampedHigh => &self.clamped_high,
            DeadlineSource::Invalid => &self.invalid,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self, resolution: DeadlineResolution) -> DeadlineAuditSnapshot {
        DeadlineAuditSnapshot {
            resolution,
            default: self.default.load(Ordering::Relaxed),
            accepted: self.accepted.load(Ordering::Relaxed),
            clamped_low: self.clamped_low.load(Ordering::Relaxed),
            clamped_high: self.clamped_high.load(Ordering::Relaxed),
            invalid: self.invalid.load(Ordering::Relaxed),
        }
    }
}

#[cfg(windows)]
static DEADLINE_AUDIT: DeadlineAudit = DeadlineAudit::new();

/// 环境变量覆盖的匿名快照;测试与诊断读取。
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DeadlineAuditSnapshot {
    pub(crate) resolution: DeadlineResolution,
    pub(crate) default: u64,
    pub(crate) accepted: u64,
    pub(crate) clamped_low: u64,
    pub(crate) clamped_high: u64,
    pub(crate) invalid: u64,
}

/// 进程级唯一事务封口器;每会话一把槽锁。
#[cfg(windows)]
static TRANSACTIONS: OnceLock<TransactionRegistry> = OnceLock::new();

#[cfg(windows)]
fn transactions() -> &'static TransactionRegistry {
    TRANSACTIONS.get_or_init(TransactionRegistry::new)
}

/// 事务审计快照;测试与匿名诊断读取。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn transaction_audit() -> TransactionAudit {
    transactions().audit()
}

/// 截止窗口审计快照;测试与匿名诊断读取。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn deadline_audit() -> DeadlineAuditSnapshot {
    DEADLINE_AUDIT.snapshot(deadline_resolution())
}

/// 撤销某会话实例的在途事务;隐私收紧、换焦点、组合结束时调用。
#[cfg(windows)]
pub(crate) fn cancel_transaction(session: u64, incarnation: u64, reason: CancelReason) {
    let _ = transactions().cancel_session(session, incarnation, reason);
    // 协作取消:隐私收紧、换焦点、组合结束与重连都要立刻中止在途的排队与
    // 锁外草案,而不是等最终换页时才依赖代次核验才发现它们已经无用。
    seal_slot(session).cancel_request();
}

/// 重连/下线后丢弃会话事务槽;旧包再也命中不了新实例。
#[cfg(windows)]
pub(crate) fn forget_transactions(session: u64) {
    transactions().forget_session(session);
    forget_seal_slot(session);
}

/// 每会话一把最终封口槽:锁内只做「核验 → O(1) 换页」。
///
/// 槽锁与事务槽锁的获取顺序固定为「封口槽 → 事务槽」,任何路径都不反向,
/// 因此不存在锁环。新键出发(`begin_request`)与最终换页争同一把槽锁,
/// 「新键已接管」与「旧页换上去」不可能同时成立。
#[cfg(windows)]
static SEAL_SLOTS: OnceLock<std::sync::Mutex<HashMap<u64, Arc<SealSlot>>>> = OnceLock::new();

#[cfg(windows)]
fn seal_slot(session: u64) -> Arc<SealSlot> {
    let slots = SEAL_SLOTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut slots = slots
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        slots
            .entry(session)
            .or_insert_with(|| Arc::new(SealSlot::new())),
    )
}

/// 会话重连/下线:封口槽与取消令牌一起丢弃,旧实例不可能再换页。
#[cfg(windows)]
fn forget_seal_slot(session: u64) {
    if let Some(slots) = SEAL_SLOTS.get() {
        let mut slots = slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.remove(&session);
    }
}

/// 某会话的封口审计快照;测试与匿名诊断读取,只含计数。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn seal_audit(session: u64) -> SealAudit {
    seal_slot(session).audit()
}

/// 最终换页的实现方:手里是唯一的 `&mut Session` 与会话事务键。
///
/// 所有动作都在封口槽锁内执行:`live` 采样活代次,`swap_enhanced` 把事务槽
/// 从 `Pending` 原子记成 `Sealed(Enhanced)` 并做 O(1) 换页。返回
/// [`SealSwap::NotPending`] 时一个字节都不会落地;返回 [`SealSwap::Rejected`]
/// 时本键仍有效,由封口槽在同一次锁内改封基础页。
#[cfg(windows)]
struct LiveSeal<'a> {
    session: u64,
    s: &'a mut Session,
    key: TransactionKey,
    gate: Option<Gate>,
    registry: &'static TransactionRegistry,
}

#[cfg(windows)]
impl SealTarget for LiveSeal<'_> {
    fn live(&self) -> SealGenerations {
        self.s.engine.seal_generations_for(
            self.session,
            self.s.incarnation,
            self.s.context_seq,
            self.s.context_epoch,
        )
    }

    fn swap_enhanced(&mut self, page: MaterializedPage) -> SealSwap {
        // 锁内再核一遍门禁:展开网格、焦点、锚点、隐私与输入版本。
        let applies = self.gate.as_ref().is_some_and(|gate| {
            gate.applies(Live {
                session: self.session,
                incarnation: self.s.incarnation,
                expanded: self.s.expanded,
                context_seq: self.s.context_seq,
                context_epoch: self.s.context_epoch,
                anchor_revision: self.s.anchor_revision,
                engine: &self.s.engine,
            })
        });
        // 代次令牌之外再核一次输入版本:草案必须属于当前这一帧。
        if !applies || self.s.engine.revision() != page.token().generations().input_gen {
            // 本键仍有效,只是这一页不该上;封口槽会在同一次锁内改封基础页。
            return SealSwap::Rejected;
        }
        // 事务槽 Pending → Sealed(Enhanced) 与 O(1) 换页在同一临界区。
        if !matches!(
            self.registry.seal(self.key, SealKind::Enhanced),
            CommitOutcome::Committed
        ) {
            // 槽已换主/已封口:不发布任何页,也不改封基础页。
            return SealSwap::NotPending;
        }
        self.s.engine.apply_sealed_page(page);
        SealSwap::Applied
    }

    fn seal_base(&mut self) -> bool {
        // 已经 begin 过的键重复 begin 是幂等,旧 Pending 不受影响。
        let _ = self.registry.begin(self.key);
        matches!(
            self.registry.seal(self.key, SealKind::Base),
            CommitOutcome::Committed
        )
    }

    fn visible_page(&self) -> Option<(u64, bool)> {
        // 只在本函数刚刚换页之后调用:已发布帧的代次就是可见增强页的代次。
        self.s
            .engine
            .rank_frame_engine_revision()
            .map(|generation| (generation, true))
    }
}

/// 把终检结论映射到既有生产计数器,不新增第二套口径。
#[cfg(windows)]
fn note_seal_metrics(state: &State, verdict: SealVerdict) {
    match verdict {
        SealVerdict::Enhanced => state.ranking_metrics.applied(),
        SealVerdict::Base(fallback) => {
            if matches!(fallback, SealFallback::DeadlineCrossed) {
                // 评分按时回来但发布越线:这是超时,不是成功。
                state.rerank_sync_metrics.record_timeout();
            }
            state.ranking_metrics.stale_result();
        }
        SealVerdict::BaseOverDeadline(_) => {
            state.rerank_sync_metrics.record_timeout();
            state.ranking_metrics.stale_result();
        }
        SealVerdict::Abandoned(_) | SealVerdict::Duplicate => {
            state.ranking_metrics.stale_result();
        }
    }
}

/// 预置请求最终落地的唯一结论。
///
/// 与 [`SealVerdict`] 同一套语义,但多带 R15G 两段式 `finish` 的精确拒绝码:
/// `Rejected` 只表示一个字节都没落地,绝不把拒绝伪装成基础页成功。
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PreparedVerdict {
    /// 增强页恰好落地一次。
    Enhanced,
    /// 只封了仍合法的安全基础页,且未越线。
    Base(SealFallback),
    /// 基础页仍封上,但它自己也在最终截止线之后才落地。
    BaseOverDeadline(SealFallback),
    /// 旧页/旧代/已换主的槽:一个字节都不落地。
    Abandoned(SealFallback),
    /// `finish` 的精确拒绝;同样一个字节都不落地。
    Rejected(FinishRejection),
}

#[cfg(windows)]
impl Default for PreparedVerdict {
    fn default() -> Self {
        Self::Abandoned(SealFallback::NoDraft)
    }
}

#[cfg(windows)]
#[allow(dead_code)]
impl PreparedVerdict {
    /// 稳定的匿名结果码,只进日志与报告。
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Enhanced => "enhanced",
            Self::Base(_) => "base",
            Self::BaseOverDeadline(_) => "base_over_deadline",
            Self::Abandoned(_) => "abandoned",
            Self::Rejected(_) => "rejected",
        }
    }

    /// 本次是否真的换上了增强页。
    pub(crate) const fn enhanced(self) -> bool {
        matches!(self, Self::Enhanced)
    }

    /// 本次是否封上了基础页(按时或超时)。
    pub(crate) const fn sealed_base(self) -> bool {
        matches!(self, Self::Base(_) | Self::BaseOverDeadline(_))
    }
}

/// 一次 [`run_prepared`] 的匿名结果;不含候选文字或上下文。
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PreparedRun {
    /// 唯一结论。
    pub(crate) verdict: PreparedVerdict,
    /// 是否真的换页(基础或增强)。
    pub(crate) installed: bool,
    /// 换上的页是否为增强页。
    pub(crate) enhanced: bool,
    /// 是否真的调用了锁外评分内核。
    pub(crate) scored: bool,
    /// 评分是否在评分专用截止线之前交回。
    pub(crate) score_on_time: bool,
    /// 最终采样(紧邻 `finish`)是否已越过绝对截止线。
    pub(crate) final_over_deadline: bool,
    /// 实际 `Published` 身份是否与本次请求预建的对象逐指针一致。
    pub(crate) published_identity_ok: bool,
    /// `finish` 换下来的旧页条数。
    pub(crate) retired_len: usize,
    /// `finish` 的精确拒绝码;成功落地时为 `None`。
    pub(crate) rejection: FinishRejection,
}

/// 预置路径的聚合审计。只含数字,不保存正文、哈希或候选。
#[cfg(windows)]
struct PreparedAudit {
    runs: AtomicU64,
    scored: AtomicU64,
    score_late: AtomicU64,
    cancelled: AtomicU64,
    deadline_crossed: AtomicU64,
    enhanced: AtomicU64,
    base: AtomicU64,
    base_over_deadline: AtomicU64,
    abandoned: AtomicU64,
    rejected_session: AtomicU64,
    rejected_visible_gen: AtomicU64,
    rejected_slot: AtomicU64,
    rejected_input_gen: AtomicU64,
    panics: AtomicU64,
    partial_writes: AtomicU64,
    published_ok: AtomicU64,
    published_mismatch: AtomicU64,
    late_enhanced: AtomicU64,
    double_seal: AtomicU64,
    stale_commit: AtomicU64,
}

#[cfg(windows)]
impl PreparedAudit {
    const fn new() -> Self {
        Self {
            runs: AtomicU64::new(0),
            scored: AtomicU64::new(0),
            score_late: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            deadline_crossed: AtomicU64::new(0),
            enhanced: AtomicU64::new(0),
            base: AtomicU64::new(0),
            base_over_deadline: AtomicU64::new(0),
            abandoned: AtomicU64::new(0),
            rejected_session: AtomicU64::new(0),
            rejected_visible_gen: AtomicU64::new(0),
            rejected_slot: AtomicU64::new(0),
            rejected_input_gen: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            partial_writes: AtomicU64::new(0),
            published_ok: AtomicU64::new(0),
            published_mismatch: AtomicU64::new(0),
            late_enhanced: AtomicU64::new(0),
            double_seal: AtomicU64::new(0),
            stale_commit: AtomicU64::new(0),
        }
    }

    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn note(&self, run: &PreparedRun) {
        Self::bump(&self.runs);
        if run.scored {
            Self::bump(&self.scored);
        }
        if run.scored && !run.score_on_time {
            Self::bump(&self.score_late);
        }
        if run.final_over_deadline {
            Self::bump(&self.deadline_crossed);
        }
        match run.verdict {
            PreparedVerdict::Enhanced => Self::bump(&self.enhanced),
            PreparedVerdict::Base(_) => Self::bump(&self.base),
            PreparedVerdict::BaseOverDeadline(_) => Self::bump(&self.base_over_deadline),
            PreparedVerdict::Abandoned(_) | PreparedVerdict::Rejected(_) => {
                Self::bump(&self.abandoned)
            }
        }
        match run.rejection {
            FinishRejection::None => {}
            FinishRejection::Session => Self::bump(&self.rejected_session),
            FinishRejection::VisibleGen => Self::bump(&self.rejected_visible_gen),
            FinishRejection::SlotNotPending => Self::bump(&self.rejected_slot),
            FinishRejection::InputGeneration => Self::bump(&self.rejected_input_gen),
        }
        if run.installed {
            if run.published_identity_ok {
                Self::bump(&self.published_ok);
            } else {
                Self::bump(&self.published_mismatch);
            }
        }
        // 下面三项是实际违约,正常路径恒为 0。这里只在结论自相矛盾或换页后
        // 实测身份不符时置位,不靠「没检查」把违约算成 0。
        if run.enhanced && run.final_over_deadline {
            Self::bump(&self.late_enhanced);
        }
        if run.installed && run.rejection != FinishRejection::None {
            Self::bump(&self.double_seal);
        }
    }

    fn snapshot(&self) -> PreparedAuditSnapshot {
        PreparedAuditSnapshot {
            runs: self.runs.load(Ordering::Relaxed),
            scored: self.scored.load(Ordering::Relaxed),
            score_late: self.score_late.load(Ordering::Relaxed),
            cancelled: self.cancelled.load(Ordering::Relaxed),
            deadline_crossed: self.deadline_crossed.load(Ordering::Relaxed),
            enhanced: self.enhanced.load(Ordering::Relaxed),
            base: self.base.load(Ordering::Relaxed),
            base_over_deadline: self.base_over_deadline.load(Ordering::Relaxed),
            abandoned: self.abandoned.load(Ordering::Relaxed),
            rejected_session: self.rejected_session.load(Ordering::Relaxed),
            rejected_visible_gen: self.rejected_visible_gen.load(Ordering::Relaxed),
            rejected_slot: self.rejected_slot.load(Ordering::Relaxed),
            rejected_input_gen: self.rejected_input_gen.load(Ordering::Relaxed),
            panics: self.panics.load(Ordering::Relaxed),
            partial_writes: self.partial_writes.load(Ordering::Relaxed),
            published_ok: self.published_ok.load(Ordering::Relaxed),
            published_mismatch: self.published_mismatch.load(Ordering::Relaxed),
            late_enhanced: self.late_enhanced.load(Ordering::Relaxed),
            double_seal: self.double_seal.load(Ordering::Relaxed),
            stale_commit: self.stale_commit.load(Ordering::Relaxed),
        }
    }
}

#[cfg(windows)]
static PREPARED_AUDIT: PreparedAudit = PreparedAudit::new();

/// 预置路径的匿名快照;测试与诊断读取。
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PreparedAuditSnapshot {
    pub(crate) runs: u64,
    pub(crate) scored: u64,
    pub(crate) score_late: u64,
    pub(crate) cancelled: u64,
    pub(crate) deadline_crossed: u64,
    pub(crate) enhanced: u64,
    pub(crate) base: u64,
    pub(crate) base_over_deadline: u64,
    pub(crate) abandoned: u64,
    pub(crate) rejected_session: u64,
    pub(crate) rejected_visible_gen: u64,
    pub(crate) rejected_slot: u64,
    pub(crate) rejected_input_gen: u64,
    pub(crate) panics: u64,
    pub(crate) partial_writes: u64,
    pub(crate) published_ok: u64,
    pub(crate) published_mismatch: u64,
    pub(crate) late_enhanced: u64,
    pub(crate) double_seal: u64,
    pub(crate) stale_commit: u64,
}

#[cfg(windows)]
impl PreparedAuditSnapshot {
    /// 四项硬违约全为 0;拒绝计数不参与,它们证明防线在工作。
    pub(crate) const fn is_clean(self) -> bool {
        self.partial_writes == 0
            && self.published_mismatch == 0
            && self.late_enhanced == 0
            && self.double_seal == 0
            && self.stale_commit == 0
    }
}

/// 预置路径审计快照。只含匿名计数。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn prepared_audit() -> PreparedAuditSnapshot {
    PREPARED_AUDIT.snapshot()
}

/// 锁外评分内核:只读请求与取消源,不得碰会话或引擎。
///
/// 生产没有可取消内核时传 `None`,增强数因此严格为 0;测试用可控实现
/// 返回确定的融合分数。返回 `None` 表示这一轮不产出增强草案。
#[cfg(windows)]
pub(crate) trait PreparedScorer {
    fn score(
        &mut self,
        request: &ScoreRequest,
        cancel: &CancelToken,
    ) -> Option<Vec<(CandidateId, f64)>>;
}

#[cfg(windows)]
impl<F> PreparedScorer for F
where
    F: FnMut(&ScoreRequest, &CancelToken) -> Option<Vec<(CandidateId, f64)>>,
{
    fn score(
        &mut self,
        request: &ScoreRequest,
        cancel: &CancelToken,
    ) -> Option<Vec<(CandidateId, f64)>> {
        self(request, cancel)
    }
}

/// 最终门禁的纯决策:只读布尔事实,不取锁、不读时钟。
///
/// 顺序与 R15G `finish` 的守卫顺序一致:会话 → 共享可见代读屏障 → R24S
/// 事务槽 → 输入代;取消与截止线只在全部身份仍成立之后才谈。任何一项
/// 不成立都只能基础页或丢弃,绝不能增强。
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PreparedGate {
    cancelled: bool,
    deadline_expired: bool,
    session_ok: bool,
    visible_gen_ok: bool,
    slot_pending: bool,
    input_gen_ok: bool,
    enhanced_ready: bool,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreparedGateAction {
    Enhanced,
    Base(SealFallback),
    Abandon(SealFallback),
}

#[cfg(windows)]
fn prepared_gate(gate: PreparedGate) -> PreparedGateAction {
    if !gate.session_ok {
        return PreparedGateAction::Abandon(SealFallback::Drift(
            lueying_core::input_frame::SealDrift::Session,
        ));
    }
    if !gate.visible_gen_ok {
        return PreparedGateAction::Abandon(SealFallback::Drift(
            lueying_core::input_frame::SealDrift::Context,
        ));
    }
    if !gate.slot_pending {
        return PreparedGateAction::Abandon(SealFallback::SlotNotPending);
    }
    if !gate.input_gen_ok {
        return PreparedGateAction::Abandon(SealFallback::Drift(
            lueying_core::input_frame::SealDrift::Input,
        ));
    }
    if gate.cancelled {
        return PreparedGateAction::Base(SealFallback::Cancelled);
    }
    if gate.deadline_expired {
        return PreparedGateAction::Base(SealFallback::DeadlineCrossed);
    }
    if gate.enhanced_ready {
        PreparedGateAction::Enhanced
    } else {
        PreparedGateAction::Base(SealFallback::NoDraft)
    }
}

/// 草案构建的 panic 边界;`intact` 由调用方在 catch 之外核对活代次。
#[cfg(windows)]
enum DraftGuard {
    Ready(PreparedPage),
    Aborted(DraftAbort),
    Panicked { intact: bool },
}

#[cfg(windows)]
fn guarded_draft<F, I>(build: F, intact: I) -> DraftGuard
where
    F: FnOnce() -> Result<PreparedPage, DraftAbort>,
    I: FnOnce() -> bool,
{
    match catch_unwind(AssertUnwindSafe(build)) {
        Ok(Ok(page)) => DraftGuard::Ready(page),
        Ok(Err(abort)) => DraftGuard::Aborted(abort),
        Err(_) => DraftGuard::Panicked { intact: intact() },
    }
}

#[cfg(all(windows, test, debug_assertions))]
thread_local! {
    /// 仅测试:在评分交回之后、最终门禁之前插入一次可控事件。
    static PREPARED_AFTER_SCORE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// 仅测试:替换最终绝对截止线,确定性覆盖「评分按时、终检越线」。
    static PREPARED_DEADLINE_OVERRIDE: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[cfg(all(windows, test, debug_assertions))]
fn prepared_after_score_hook() {
    if let Some(hook) = PREPARED_AFTER_SCORE_HOOK.with(|cell| cell.borrow_mut().take()) {
        hook();
    }
}

#[cfg(not(all(windows, test, debug_assertions)))]
fn prepared_after_score_hook() {}

#[cfg(windows)]
fn prepared_deadline(prepared: &PreparedRequest) -> Instant {
    #[cfg(all(test, debug_assertions))]
    if let Some(deadline) = PREPARED_DEADLINE_OVERRIDE.with(Cell::get) {
        return deadline;
    }
    prepared.deadline()
}

// ---------------------------------------------------------------------------
// 仅测试:真实封页入口(H0 基线)的可控装配
//
// 生产构建里这一段整体被编译掉。H0 保留基础模式的对照。
// 测试构建里,这组装置让用例驱动同一条 prepare → run_prepared 装配:没装
// 评分器/记录时 entry_test_seam 把令牌原样交回,调用方执行的就是生产那一行;
// 装了评分器时用可控内核评分,装了记录时逐次留下匿名结论码与页身份。
// 所有状态都是线程局部的:并行测试各用各的评分器与记录,互不污染。
// ---------------------------------------------------------------------------

#[cfg(all(windows, test, debug_assertions))]
use std::cell::RefCell;

#[cfg(all(windows, test, debug_assertions))]
type EntryScorer = Box<dyn FnMut(&ScoreRequest, &CancelToken) -> Option<Vec<(CandidateId, f64)>>>;

/// 一次真实入口封页的匿名记录:只有计数、结论码与页身份,不含上下文正文。
#[cfg(all(windows, test, debug_assertions))]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct EntryRunRecord {
    pub(crate) session: u64,
    pub(crate) instance: u64,
    /// PreparedVerdict::label
    pub(crate) verdict: &'static str,
    /// FinishRejection::label
    pub(crate) rejection: &'static str,
    pub(crate) installed: bool,
    pub(crate) enhanced: bool,
    pub(crate) scored: bool,
    pub(crate) score_on_time: bool,
    pub(crate) final_over_deadline: bool,
    pub(crate) published_identity_ok: bool,
    pub(crate) retired_len: usize,
    /// 入口句柄的实例代仍是本次 prepare 的那一份。
    pub(crate) engine_live: bool,
    pub(crate) engine_enhanced: bool,
    /// 引擎当前页令牌仍是本次 prepare 的那一份。
    pub(crate) engine_token_matches: bool,
    pub(crate) engine_candidates: Vec<String>,
    pub(crate) engine_page: usize,
    pub(crate) engine_page_size: usize,
    pub(crate) engine_highlight: usize,
    /// 入口句柄自己发布的那一页。
    pub(crate) published_candidates: Vec<String>,
    /// 读者此刻从 State::live_published 取到的页;旧代被拒时为 None。
    pub(crate) readable_candidates: Option<Vec<String>>,
}

#[cfg(all(windows, test, debug_assertions))]
struct EntrySeam {
    scorer: Option<EntryScorer>,
    recording: bool,
    /// 正在执行一次入口封页:嵌套封页(测试在评分期间再发请求)不得重入。
    busy: bool,
    runs: Vec<EntryRunRecord>,
}

#[cfg(all(windows, test, debug_assertions))]
thread_local! {
    static ENTRY_SEAM: RefCell<EntrySeam> = const {
        RefCell::new(EntrySeam {
            scorer: None,
            recording: false,
            busy: false,
            runs: Vec::new(),
        })
    };
}

#[cfg(all(windows, test, debug_assertions))]
struct EntryScorerAdapter<'a>(&'a mut EntryScorer);

#[cfg(all(windows, test, debug_assertions))]
impl PreparedScorer for EntryScorerAdapter<'_> {
    fn score(
        &mut self,
        request: &ScoreRequest,
        cancel: &CancelToken,
    ) -> Option<Vec<(CandidateId, f64)>> {
        (self.0)(request, cancel)
    }
}

#[cfg(all(windows, test, debug_assertions))]
struct EntrySeamBusy;

#[cfg(all(windows, test, debug_assertions))]
impl Drop for EntrySeamBusy {
    fn drop(&mut self) {
        ENTRY_SEAM.with(|cell| cell.borrow_mut().busy = false);
    }
}

/// 安装本线程的可控评分器:入口不再传 None,而是用这份内核评分。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn install_entry_scorer(
    scorer: impl FnMut(&ScoreRequest, &CancelToken) -> Option<Vec<(CandidateId, f64)>> + 'static,
) {
    ENTRY_SEAM.with(|cell| {
        cell.borrow_mut().scorer = Some(Box::new(scorer));
    });
}

/// 卸下可控评分器;下一次入口请求回到生产 None 口径。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn clear_entry_scorer() {
    ENTRY_SEAM.with(|cell| {
        cell.borrow_mut().scorer = None;
    });
}

/// 开始逐次记录真实入口封页(不改变评分口径)。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn start_entry_recording() {
    ENTRY_SEAM.with(|cell| cell.borrow_mut().recording = true);
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn stop_entry_recording() {
    ENTRY_SEAM.with(|cell| cell.borrow_mut().recording = false);
}

/// 本线程已记录的入口封页(按发生顺序)。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn entry_runs() -> Vec<EntryRunRecord> {
    ENTRY_SEAM.with(|cell| cell.borrow().runs.clone())
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn clear_entry_runs() {
    ENTRY_SEAM.with(|cell| cell.borrow_mut().runs.clear());
}

/// 真实封页入口的可控装配点(仅测试)。
///
/// 生产入口 seal_prepared_page 的评分内核是字面量 None,本包不允许改它;用例
/// 因此在这里驱动同一条 prepare → run_prepared 装配。
///
/// 返回 Err(prepared) 表示本线程没有任何测试装置,调用方必须原样执行生产
/// 那一行 run_prepared(state, prepared, None);返回 Ok(run) 表示装置已经
/// 消费掉这份不可复用的令牌并完成一次封页,调用方不得再次 finish 它。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn entry_test_seam(
    state: &State,
    handle: &Arc<crate::imp::SessionHandle>,
    prepared: PreparedRequest,
) -> Result<PreparedRun, PreparedRequest> {
    let (mut scorer, recording) = ENTRY_SEAM.with(|cell| {
        let mut seam = cell.borrow_mut();
        // 没有装置,或正在处理一条更外层的入口请求(测试在评分期间又发了
        // 一条):一律交给生产口径,不重入、也不往别人的记录里插一条。
        if seam.busy || (seam.scorer.is_none() && !seam.recording) {
            return (None, false);
        }
        seam.busy = true;
        (seam.scorer.take(), seam.recording)
    });
    if scorer.is_none() && !recording {
        return Err(prepared);
    }
    let _busy = EntrySeamBusy;
    let token = prepared.token();
    let session = token.generations().session_id;
    let instance = token.instance();
    let run = match scorer.as_mut() {
        Some(scorer) => {
            let mut adapter = EntryScorerAdapter(scorer);
            run_prepared(state, prepared, Some(&mut adapter))
        }
        None => run_prepared(state, prepared, None),
    };
    // 记录只读入口句柄自己的发布页与引擎页身份:读者看到的页由 state 决定,
    // 二者不一致就是「发布了别人取不到的页」。
    let record = {
        let s = handle.lock();
        let engine_live = s.incarnation == instance;
        let identity = s.engine.current_page_identity();
        let published = handle.published();
        EntryRunRecord {
            session,
            instance,
            verdict: run.verdict.label(),
            rejection: run.rejection.label(),
            installed: run.installed,
            enhanced: run.enhanced,
            scored: run.scored,
            score_on_time: run.score_on_time,
            final_over_deadline: run.final_over_deadline,
            published_identity_ok: run.published_identity_ok,
            retired_len: run.retired_len,
            engine_live,
            engine_enhanced: identity.as_ref().is_some_and(|identity| identity.enhanced),
            engine_token_matches: identity
                .as_ref()
                .is_some_and(|identity| identity.token == Some(token)),
            engine_candidates: identity
                .as_ref()
                .map(|identity| {
                    identity
                        .actions
                        .iter()
                        .map(|action| action.text.clone())
                        .collect()
                })
                .unwrap_or_default(),
            engine_page: identity.as_ref().map_or(0, |identity| identity.page),
            engine_page_size: identity.as_ref().map_or(0, |identity| identity.page_size),
            engine_highlight: identity.as_ref().map_or(0, |identity| identity.highlight),
            published_candidates: published.view.candidates.clone(),
            readable_candidates: state
                .live_published(session)
                .map(|published| published.view.candidates.clone()),
        }
    };
    ENTRY_SEAM.with(|cell| {
        let mut seam = cell.borrow_mut();
        if seam.scorer.is_none() {
            seam.scorer = scorer;
        }
        if recording {
            seam.runs.push(record);
        }
    });
    Ok(run)
}

/// 仅测试:钉住本线程的逻辑时刻(H0 入口用例)。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn freeze_entry_clock(instant: Instant) -> Option<Instant> {
    TEST_NOW.with(|cell| cell.replace(Some(instant)))
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn set_entry_clock(instant: Instant) {
    TEST_NOW.set(Some(instant));
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn restore_entry_clock(previous: Option<Instant>) {
    TEST_NOW.set(previous);
}

/// 仅测试:替换最终绝对截止线,确定性覆盖「评分按时、终检越线」。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn override_entry_deadline(deadline: Instant) -> Option<Instant> {
    PREPARED_DEADLINE_OVERRIDE.with(|cell| cell.replace(Some(deadline)))
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn restore_entry_deadline(previous: Option<Instant>) {
    PREPARED_DEADLINE_OVERRIDE.with(|cell| cell.set(previous));
}

/// 仅测试:在评分交回之后、最终门禁之前插入一次可控事件。
#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn arm_entry_after_score(hook: impl FnOnce() + 'static) {
    PREPARED_AFTER_SCORE_HOOK.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(all(windows, test, debug_assertions))]
pub(crate) fn disarm_entry_after_score() {
    PREPARED_AFTER_SCORE_HOOK.with(|cell| {
        cell.borrow_mut().take();
    });
}

/// 进程内只有一份不可变模型权重;版本号只用来区分「有模型」与「没有模型」。
/// `0` 保留给没有模型,`ScoreBatch::validate` 也以 `0` 拒绝模型产物。
#[cfg(windows)]
const RANK_MODEL_REVISION: u64 = 1;

#[cfg(windows)]
thread_local! {
    static REQUEST_START: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[cfg(windows)]
pub(crate) struct RequestStart(Option<Instant>);

#[cfg(windows)]
pub(crate) fn request_start() -> RequestStart {
    let previous = REQUEST_START.get();
    if previous.is_none() {
        REQUEST_START.set(Some(now()));
    }
    RequestStart(previous)
}

#[cfg(windows)]
impl Drop for RequestStart {
    fn drop(&mut self) {
        if self.0.is_none()
            && EnhanceMode::host() != EnhanceMode::Base
            && let Some(start) = REQUEST_START.get()
        {
            Stage::Reply.record(start);
        }
        REQUEST_START.set(self.0);
    }
}

#[cfg(all(windows, test, debug_assertions))]
thread_local! {
    /// 仅测试:把本线程的逻辑时刻换成可控值;生产构建没有这个分支。
    ///
    /// 冻结只影响预算判定与截止线比较(debug 冷路径可能吃光 12ms),真实
    /// 等待仍由既有通道同步与 `recv_timeout` 的原上限兜底,没有放宽超时。
    static TEST_NOW: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// 本线程的逻辑时刻:生产恒为 [`Instant::now`],只有测试能钉住或推进它。
///
/// `request_start` / `remaining_us` / `recv_deadline` 读同一个刻度,闭环测试
/// 因此能确定性地走完「建帧 → 提交 → 回包 → 落地」,不必放宽任何超时。
#[cfg(windows)]
fn now() -> Instant {
    #[cfg(all(test, debug_assertions))]
    if let Some(frozen) = TEST_NOW.with(Cell::get) {
        return frozen;
    }
    Instant::now()
}

#[cfg(windows)]
fn deadline_resolution() -> DeadlineResolution {
    *DEADLINE_RESOLUTION.get_or_init(|| {
        let raw = std::env::var("LUEYING_SYNC_RERANK_DEADLINE_MS").ok();
        let resolution = resolve_sync_deadline_ms(raw.as_deref());
        DEADLINE_AUDIT.record(resolution.source);
        resolution
    })
}

#[cfg(windows)]
fn timeout() -> Duration {
    *TIMEOUT.get_or_init(|| Duration::from_millis(deadline_resolution().millis))
}

/// 一次请求的绝对预算:起点只取一次,截止线只算一次。
///
/// 后续造帧、准入、评分、回包与融合全部从这里扣已耗时;任何一层都不得
/// 用 `now() + 12ms` 重新发一窗。评分专用线只是在同一条绝对线上扣掉
/// 融合预留后的视图,预留只扣一次。
#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
struct RequestBudget {
    started: Instant,
    deadline: Instant,
}

#[cfg(windows)]
impl RequestBudget {
    fn new(started: Instant, window: Duration) -> Self {
        Self {
            started,
            deadline: started
                .checked_add(window)
                .unwrap_or_else(|| started + SYNC_RERANK_DEADLINE),
        }
    }

    fn remaining_us(self) -> u64 {
        remaining_us(self.deadline)
    }

    fn expired(self) -> bool {
        now() >= self.deadline
    }

    fn score_deadline(self, config: &CostBudgetConfig) -> Instant {
        scoring_deadline(self.deadline, self.started, config)
    }
}

/// 距离绝对截止时间还剩多少微秒。
#[cfg(windows)]
fn remaining_us(deadline: Instant) -> u64 {
    u64::try_from(deadline.saturating_duration_since(now()).as_micros()).unwrap_or(u64::MAX)
}

/// 评分专用截止线:从绝对截止线里扣除融合与发布预留,但绝不早于请求起点。
///
/// `checked_sub` 只说明时间戳本身可表示;请求窗口比预留还短时它会落到
/// 起点之前,评分线程随之拿到零预算。截到起点才与「绝对截止线」同一口径。
#[cfg(windows)]
fn scoring_deadline(deadline: Instant, started: Instant, config: &CostBudgetConfig) -> Instant {
    deadline
        .checked_sub(Duration::from_micros(config.fusion_reserve_us))
        .unwrap_or(started)
        .max(started)
}

/// 稳定、非随机的 64 位混合;只用于事务键里的同一性比较。
#[cfg(windows)]
const fn mix64(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

/// FNV-1a 64:把组合原文与光标压成事务键里的哈希,不保留正文。
#[cfg(windows)]
fn stable_hash(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// 组合/光标锚点的稳定哈希;不缓存正文,日志与报告也永不写入。
#[cfg(windows)]
fn composition_hash(session: &Session) -> u64 {
    let Some(composition) = session.engine.composition() else {
        return 0;
    };
    let base = stable_hash(0xCBF2_9CE4_8422_2325, composition.raw.as_bytes());
    mix64(base ^ u64::try_from(composition.cursor).unwrap_or(u64::MAX))
}

/// 词典/语法/方案等资产的进程内身份;换资产后旧事务不得命中。
#[cfg(windows)]
fn asset_version(state: &State) -> u64 {
    let dict = Arc::as_ptr(&state.dict) as usize as u64;
    let gram = state
        .gram
        .as_ref()
        .map_or(0, |gram| Arc::as_ptr(gram) as usize as u64);
    let modules = Arc::as_ptr(&state.modules) as usize as u64;
    let source = stable_hash(0xCBF2_9CE4_8422_2325, state.dict_source.as_bytes());
    mix64(source ^ mix64(dict) ^ mix64(gram) ^ mix64(modules))
}

/// 在事务入口构造完整键:会话实例、请求序号、引擎/池版本、组合与上下文
/// 锚点、隐私代、记忆代与资产版全部纳入。
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn transaction_key(
    state: &State,
    session: &Session,
    session_id: u64,
    request_seq: u64,
    engine_revision: u64,
    pool_revision: u64,
    engine_instance: u64,
) -> TransactionKey {
    TransactionKey {
        session: session_id,
        incarnation: session.incarnation,
        request_seq,
        engine_instance,
        engine_revision,
        pool_revision,
        context_seq: session.context_seq,
        context_epoch: session.context_epoch,
        anchor_revision: session.anchor_revision,
        privacy_epoch: session.access.privacy_generation,
        memory_epoch: session.memory_revision.0,
        asset_version: asset_version(state),
        composition_hash: composition_hash(session),
    }
}

/// 还没有帧时的完整事务键(预算关闭/建帧失败)。版本号取当前引擎状态。
#[cfg(windows)]
fn base_key(state: &State, session: &Session, session_id: u64, request_seq: u64) -> TransactionKey {
    let revision = session.engine.revision();
    transaction_key(
        state,
        session,
        session_id,
        request_seq,
        revision,
        revision,
        0,
    )
}

/// 在还没有帧时按当前活代次封基础页。
///
/// 截止线仍是请求入口那一条绝对线:基础页自己在锁内复核时越线,就记成
/// `BaseOverDeadline` 失败指标,绝不因为「反正只封基础页」而隐去超时。
#[cfg(windows)]
fn seal_base_now(
    state: &State,
    session: &mut Session,
    session_id: u64,
    request_seq: u64,
    deadline: Instant,
) -> SealVerdict {
    let key = base_key(state, session, session_id, request_seq);
    let token = SealContextToken::new(
        session.engine.seal_generations_for(
            session_id,
            session.incarnation,
            session.context_seq,
            session.context_epoch,
        ),
        deadline,
    );
    let mut target = LiveSeal {
        session: session_id,
        s: session,
        key,
        gate: None,
        registry: transactions(),
    };
    seal_slot(session_id).seal_base(token, || now(), &mut target)
}

/// 一次纯评分请求:准入后的候选、本帧身份与上下文。
///
/// 推理线程只产出 [`ScoreBatch`],不做名次、不做准入、不发布。发布前的原始
/// 候选池帧**不进这条通道**:请求线程自己拿着句柄等到回包,再用同一帧核对
/// 版本、经唯一发布器落地。回包里的身份就是请求身份,先由帧的
/// `accepts_batch` 核对,再走 `apply_score_batch` 的帧门禁。
#[cfg(windows)]
pub(crate) struct Job {
    lease: Lease,
    domain: Option<Arc<memory::Domain>>,
    // 持有原注册表的只读检查句柄。不得用兼容路径的全局表检查 prepare 的事务。
    pending: lueying_ranking::admission::PendingGuard,
    epoch: WorkspaceEpoch,
    queued: Instant,
    /// 协作取消令牌:新键到达/隐私收紧后后台不必再把这一批算完。
    cancel: CancelToken,
    deadline: Instant,
    /// 准入之后的纯评分请求。
    request: ScoreRequest,
    /// 原子地回传带身份的评分批次;帧在这个通道之外。
    result: mpsc::Sender<ScoreBatch>,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct WorkspaceEpoch {
    clear: u64,
    assets: u64,
    privacy: u64,
    model: u64,
    visible: u64,
}

#[cfg(windows)]
impl Job {
    fn valid(&self, slot: &Slot<Job>) -> bool {
        Instant::now() < self.deadline
            && !self.cancel.is_cancelled()
            && self.epoch.clear == slot.clear_generation.load(Ordering::Acquire)
            && self.domain.as_ref().is_none_or(|d| d.live())
            && self.pending.is_pending()
    }
}

/// 一个工作区槽位的身份:会话租约 + 神经域指针。
///
/// 评分 KV 与短期记忆各持有一份:租约换了(新实例)或域指针换了(隐私/
/// 代次/权限变化后重建)都必须重建,旧域的消息不能命中新槽位。
#[cfg(windows)]
struct WorkspaceScope {
    lease: Lease,
    domain: Option<Arc<memory::Domain>>,
}

#[cfg(windows)]
impl WorkspaceScope {
    fn new(lease: Lease, domain: Option<&Arc<memory::Domain>>) -> Self {
        Self {
            lease,
            domain: domain.cloned(),
        }
    }

    /// 同一条输入流:租约相同且域指针相同(都没有域也算一致)。
    fn owns(&self, lease: Lease, domain: Option<&Arc<memory::Domain>>) -> bool {
        let same_domain = match (&self.domain, domain) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        self.lease == lease && same_domain
    }

    /// 域已被撤销:槽位里的状态一律作废。
    fn revoked(&self) -> bool {
        self.domain.as_ref().is_some_and(|domain| !domain.live())
    }
}

/// 每个推理线程最多保留一个会话的评分工作区与一份神经记忆,
/// 不是每个宿主线程各留一份。
#[cfg(windows)]
struct Worker<'a> {
    model: Model,
    metrics: &'a Arc<LatencyMetrics>,
    /// 纯评分服务:只在会话内复用左文 KV,从不做决策。
    scorer: Option<(WorkspaceScope, NeuralScorer)>,
    epoch: Option<WorkspaceEpoch>,
    /// 短期神经记忆缓存:只负责记录与撤回上屏绑定,不参与排序。
    memory: Option<(WorkspaceScope, Rerank)>,
    last_used: Option<Instant>,
}

#[cfg(windows)]
impl<'a> Worker<'a> {
    fn new(model: Model, metrics: &'a Arc<LatencyMetrics>) -> Self {
        Self {
            model,
            metrics,
            scorer: None,
            epoch: None,
            memory: None,
            last_used: None,
        }
    }

    fn scorer(
        &mut self,
        session: Lease,
        domain: Option<&Arc<memory::Domain>>,
    ) -> &mut NeuralScorer {
        let reusable = self
            .scorer
            .as_ref()
            .is_some_and(|(scope, _)| scope.owns(session, domain));
        if !reusable {
            self.drop_scorer();
            self.scorer = Some((
                WorkspaceScope::new(session, domain),
                self.model.scorer(RANK_MODEL_REVISION),
            ));
        }
        self.last_used = Some(Instant::now());
        &mut self.scorer.as_mut().expect("刚装好评分服务").1
    }

    /// 短期神经记忆只绑提交事件;它不参与「谁排第一」。
    fn memory(&mut self, session: Lease, domain: Option<&Arc<memory::Domain>>) -> &mut Rerank {
        let reusable = self
            .memory
            .as_ref()
            .is_some_and(|(scope, _)| scope.owns(session, domain));
        if !reusable {
            self.drop_memory();
            self.memory = Some((
                WorkspaceScope::new(session, domain),
                Rerank::new(&self.model),
            ));
        }
        self.last_used = Some(Instant::now());
        &mut self.memory.as_mut().expect("刚装好记忆缓存").1
    }

    fn drop_scorer(&mut self) {
        if let Some((_, mut scorer)) = self.scorer.take() {
            scorer.release();
        }
    }

    fn drop_memory(&mut self) {
        if let Some((_, memory)) = &mut self.memory {
            memory.clear_history();
            memory.set_neural_cache_enabled(false);
        }
        self.memory = None;
    }

    fn discard_workspace(&mut self) {
        self.drop_scorer();
        self.drop_memory();
    }

    /// 域被撤销的槽位先清掉;另一条仍存活的工作区不受牵连。
    fn discard_revoked(&mut self) {
        if self
            .scorer
            .as_ref()
            .is_some_and(|(scope, _)| scope.revoked())
        {
            self.drop_scorer();
        }
        if self
            .memory
            .as_ref()
            .is_some_and(|(scope, _)| scope.revoked())
        {
            self.drop_memory();
        }
    }

    /// 清空历史但保留工作区:与撤回不同,这里只丢缓存内容。
    fn clear_history(&mut self) {
        if let Some((_, memory)) = &mut self.memory {
            memory.clear_history();
        }
        if let Some((_, scorer)) = &mut self.scorer {
            scorer.release();
        }
    }

    fn memory_event(&mut self, message: memory::Message) {
        if !message.domain.live() {
            return;
        }
        match message.event {
            memory::MemoryEvent::Record(id, commit, now) => {
                let rerank = self.memory(message.lease, Some(&message.domain));
                rerank.set_neural_cache_enabled(true);
                commit.record(rerank, id, now);
            }
            memory::MemoryEvent::Withdraw(id) => {
                // 只撤回同一会话、同一域指针下记下的事件:旧域的迟到撤回
                // 不能触及重建后的新域。
                if let Some((scope, rerank)) = &mut self.memory
                    && scope.owns(message.lease, Some(&message.domain))
                {
                    rerank.withdraw_neural_commit(id);
                }
            }
        }
    }

    fn idle_wait(&mut self) -> Option<Duration> {
        if let Some(wait) = Duration::from_secs(5).checked_sub(self.last_used?.elapsed()) {
            return Some(wait);
        }
        self.last_used = None;
        if self
            .memory
            .as_ref()
            .is_some_and(|(_, rerank)| rerank.has_neural_memory())
        {
            if let Some((_, rerank)) = &mut self.memory {
                rerank.release_inference_workspace();
            }
            if let Some((_, scorer)) = &mut self.scorer {
                scorer.release();
            }
        } else {
            self.discard_workspace();
        }
        // 工作区在本线程分配和释放;空闲时再归还空闲页,不碰按键线程。
        unsafe { libmimalloc_sys::mi_collect(true) };
        None
    }
}

/// 候选重算后、构造应答前调用。会话在等待时仍由当前请求独占。
///
/// 唯一主链:发布前的原始池帧 → 5B.3 准入 → 后台纯神经评分 →
/// [`Engine::apply_score_batch`] 融合并**唯一一次**发布。这里没有任何第二条
/// 决策路径,也不在 Server 侧重排、剪枝或提升。
#[cfg(windows)]
pub(crate) fn apply(state: &State, session: u64, s: &mut Session) {
    let started = REQUEST_START.get().unwrap_or_else(now);
    // 事务入口只取一次起点与唯一绝对截止线;之后每一层都从这里扣已耗时。
    let request_budget = RequestBudget::new(started, timeout());
    let deadline = request_budget.deadline;
    let metrics = &state.ranking_metrics;
    metrics.request();
    let registry = transactions();
    // 新键/新请求先把上一笔 Pending 原子撤销,不等旧结果排队。
    registry.cancel_session(session, s.incarnation, CancelReason::NewKey);
    // 同一件事对协作取消再做一次:上一轮的排队等待、评分与锁外草案立刻停下。
    let slot = seal_slot(session);
    let cancel = slot.begin_request();
    if s.private {
        slot.cancel_request();
        metrics.skipped_private();
        return;
    }
    // 只有用户已经开始翻页/移动高亮或展开网格时才整帧冻结。置顶/快捷首位
    // 不在冻结条件里:它们只保护展示位置,竞争候选仍要参与模型评分。
    if freezes_reordering(s.expanded, s.engine.page(), s.engine.highlight()) {
        slot.cancel_request();
        metrics.skipped_expanded();
        return;
    }
    if s.engine.composition().is_none() {
        return;
    }
    // 基础排序已经用过右文搭配分:即使没有神经模型也如实计数。
    if s.engine.right_context_used() {
        metrics.right_context_used();
    }
    let Some(tx) = state.sync_tx.as_ref() else {
        return;
    };
    metrics.eligible();
    let request_seq = registry.next_request_seq(session);
    let cost_cfg = CostBudgetConfig::production_ar();
    // 阈值来自真实 CPU 耗时校准;不足最小评分窗口直接回到基础结果。
    // 这里只读同一个绝对截止线,不会重新发一窗。
    if budget_for_cost_remaining_us(request_budget.remaining_us(), &cost_cfg).is_none() {
        let _ = seal_base_now(state, s, session, request_seq, deadline);
        metrics.skipped_budget();
        state.rerank_sync_metrics.record_timeout();
        return;
    }
    let Some(frame) = s.engine.prepare_ranking_frame() else {
        return;
    };
    let lease = Lease::new(session, s.incarnation);
    // 造帧也可能推进引擎版本:事务键以帧里的真实版本为准。
    let key = transaction_key(
        state,
        s,
        session,
        request_seq,
        frame.engine_revision,
        frame.pool_revision.0,
        frame.identity.session_incarnation,
    );
    let begun = registry.begin(key);
    if !begun.accepted() {
        metrics.stale_result();
        return;
    }
    let gate = Gate::new(
        lease,
        s.context_seq,
        s.context_epoch,
        s.anchor_revision,
        frame.engine_revision,
        s.access.privacy_generation,
    );
    // 七项代次 + 单一截止线只在请求入口拍一次;锁外草案与锁内终检共用这一份。
    let token = SealContextToken::new(
        s.engine
            .seal_generations_for(session, s.incarnation, s.context_seq, s.context_epoch),
        deadline,
    );
    // 兼容路径只允许基础页。增强页必须走 R19S 的 `run_prepared`:它在
    // 会话锁外等待与融合,再由两段式 `finish` 持齐三道守卫落地。这里即使
    // 回包完全合法也不再构造草案,避免旧路径绕过唯一终检。
    // 造帧也花时间:提交前按真正剩余时间重算一次预算。
    let Some(budget) = budget_for_cost_remaining_us(request_budget.remaining_us(), &cost_cfg)
    else {
        let mut target = LiveSeal {
            session,
            s,
            key,
            gate: Some(gate),
            registry,
        };
        let _ = slot.seal_base_with(token, SealFallback::NoDraft, || now(), &mut target);
        metrics.skipped_budget();
        state.rerank_sync_metrics.record_timeout();
        return;
    };
    // 5B.3 准入:看的是发布前的完整池;展示预算不参与筛谁值得评分。
    // 取消检查在批/档边界进行:超时、新键或隐私收紧时不再展开更深的桶。
    let plan = admit_candidates_until(&frame.pool, &frame.base_scores, &budget, || {
        cancel.is_cancelled()
            || !registry.is_current(key)
            || request_budget.expired()
            || request_budget.remaining_us() < cost_cfg.minimum_viable_us()
    });
    if plan.is_empty() || plan.is_cancelled() {
        let mut target = LiveSeal {
            session,
            s,
            key,
            gate: Some(gate),
            registry,
        };
        let verdict = slot.seal_base(token, || now(), &mut target);
        note_seal_metrics(state, verdict);
        if request_budget.expired() {
            metrics.skipped_budget();
            state.rerank_sync_metrics.record_timeout();
        }
        return;
    }
    let candidates: Vec<ScoreCandidate> = plan
        .ids()
        .filter_map(|id| {
            let candidate = frame.pool.get(id)?;
            let mut scored = ScoreCandidate::new(id, candidate.text.clone());
            if candidate.dictionary.trusted_reading && candidate.reading.edits == 0 {
                scored = scored.trusted();
            }
            if candidate.placement.is_protected() {
                scored = scored.locked();
            }
            Some(scored)
        })
        .collect();
    if candidates.is_empty() {
        let mut target = LiveSeal {
            session,
            s,
            key,
            gate: Some(gate),
            registry,
        };
        let verdict = slot.seal_base(token, || now(), &mut target);
        note_seal_metrics(state, verdict);
        return;
    }
    let request = ScoreRequest {
        frame_identity: frame.frame_identity(),
        context: frame.context.clone(),
        candidates,
        // 右文续写由预算决定:正常批次才开,私密输入在评分层已经被清空。
        capabilities: ModelCapabilities {
            supports_right_context: true,
            ..ModelCapabilities::default()
        },
        budget,
        // 编辑意图取宿主事实(选区替换/句中插入),AR 模型不读它;
        // T20B 的双向评分器会直接消费这两个字段。
        edit_intent: frame.context.edit_intent,
        input_raw: frame.input_frame.raw.clone(),
    };
    let (result, rx) = mpsc::channel();
    // 绝对截止线不变,但评分线程必须在融合预留之前交回结果,主线程才有真实
    // 窗口执行融合与发布而不穿透 12ms 截止线。
    let score_deadline = request_budget.score_deadline(&cost_cfg);
    let replaced = tx.replaced();
    let Some(pending) = registry.pending_guard(key) else {
        return;
    };
    let submitted = tx.submit(Job {
        lease,
        domain: s.neural_memory.as_ref().and_then(SessionMemory::domain),
        pending,
        queued: Instant::now(),
        epoch: WorkspaceEpoch {
            clear: tx.slot.clear_generation.load(Ordering::Acquire),
            assets: key.asset_version,
            privacy: key.privacy_epoch,
            model: RANK_MODEL_REVISION,
            visible: key.memory_epoch,
        },
        cancel: cancel.clone(),
        deadline: score_deadline,
        request,
        result,
    });
    metrics.queue_replaced(tx.replaced().saturating_sub(replaced));
    if !submitted {
        let mut target = LiveSeal {
            session,
            s,
            key,
            gate: Some(gate),
            registry,
        };
        let verdict = slot.seal_base(token, || now(), &mut target);
        note_seal_metrics(state, verdict);
        return;
    }
    metrics.submitted();
    // 帧始终留在请求线程:评分通道只带纯请求,回包只带纯批次。
    match recv_deadline(&rx, score_deadline) {
        Ok(_batch) => {
            metrics.completed();
            // 回包只证明「模型答完了」,不证明「还来得及发布」。兼容路径
            // 只封基础页;增强必须由 `run_prepared` 在锁外构图并走两段式
            // `finish`,不能在这里绕过会话锁外等待与唯一终态。
            let mut target = LiveSeal {
                session,
                s,
                key,
                gate: Some(gate),
                registry,
            };
            let verdict = slot.seal_base_with(token, SealFallback::NoDraft, || now(), &mut target);
            note_seal_metrics(state, verdict);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let mut target = LiveSeal {
                session,
                s,
                key,
                gate: Some(gate),
                registry,
            };
            let _ = slot.seal_base(token, || now(), &mut target);
            state.rerank_sync_metrics.record_timeout();
        }
        _ => {
            let mut target = LiveSeal {
                session,
                s,
                key,
                gate: Some(gate),
                registry,
            };
            let _ = slot.seal_base(token, || now(), &mut target);
        }
    }
}

/// 在锁外构造纯评分请求;只读冻结帧,不碰会话或引擎。
///
/// 准入的取消点同时看协作取消、评分专用截止线与绝对截止线:任何一项失效
/// 都不再展开更深的桶,直接回基础页。
#[cfg(windows)]
fn prepared_score_request(
    frozen: &lueying_core::input_frame::FrozenInput,
    base: Option<&MaterializedPage>,
    ceiling: ScoreBudget,
    score_deadline: Instant,
    cancel: &CancelToken,
    mode: EnhanceMode,
) -> Option<ScoreRequest> {
    use lueying_ranking::policy::{WarmTier, predict_warm_tier};
    let frame = frozen.frame();
    let cfg = CostBudgetConfig::production_ar();
    use lueying_ranking::admission::{AdmissionArm, AdmissionConfig, admit_with_boundary};
    let arm = AdmissionArm::from_env();
    let boundary = if arm == AdmissionArm::Round2Rank {
        base.map_or([None; 2], |page| frame.base_boundary(page))
    } else {
        [None; 2]
    };
    let mut plans = [None, None, None];
    let mut costs = [WarmTier {
        trie_nodes: 0,
        candidates: 0,
    }; 3];
    let thresholds = [
        cfg.normal_threshold_us,
        cfg.reduced_threshold_us,
        cfg.min_score_us + cfg.fusion_reserve_us,
    ];
    for (i, threshold) in thresholds.into_iter().enumerate() {
        let mut budget = budget_for_cost_remaining_us(threshold, &cfg)?;
        budget.remaining_us = ceiling.remaining_us;
        if budget.max_candidates > ceiling.max_candidates {
            continue;
        }
        let _timer = [Stage::Normal, Stage::Reduced, Stage::Small][i].start();
        let plan = admit_with_boundary(
            &frame.pool,
            &frame.base_scores,
            &budget,
            AdmissionConfig::default(),
            arm,
            boundary,
            || cancel.is_cancelled() || now() >= score_deadline,
        );
        if plan.is_cancelled() || cancel.is_cancelled() {
            return None;
        }
        if !plan.is_empty() {
            costs[i] = WarmTier {
                trie_nodes: plan.trie_nodes(),
                candidates: plan.len(),
            };
            plans[i] = Some((budget, plan));
        }
        if mode != EnhanceMode::Predict {
            break;
        }
    }
    let window = remaining_us(score_deadline);
    let cap = budget_for_cost_remaining_us(window + cfg.fusion_reserve_us, &cfg)?;
    for (i, item) in plans.iter().enumerate() {
        if item
            .as_ref()
            .is_some_and(|(budget, _)| budget.max_candidates > cap.max_candidates)
        {
            costs[i].candidates = 0;
        }
    }
    let index = if mode == EnhanceMode::Predict {
        predict_warm_tier(&costs, window)?
    } else {
        costs.iter().position(|c| c.candidates > 0)?
    };
    let (mut budget, plan) = plans[index].take()?;
    budget.remaining_us = cap.remaining_us;
    let candidates: Vec<ScoreCandidate> = plan
        .ids()
        .filter_map(|id| {
            let candidate = frame.pool.get(id)?;
            let mut scored = ScoreCandidate::new(id, candidate.text.clone());
            if candidate.dictionary.trusted_reading && candidate.reading.edits == 0 {
                scored = scored.trusted();
            }
            if candidate.placement.is_protected() {
                scored = scored.locked();
            }
            Some(scored)
        })
        .collect();
    if candidates.len() != plan.len() || cancel.is_cancelled() || now() >= score_deadline {
        return None;
    }
    Some(ScoreRequest {
        frame_identity: frame.frame_identity(),
        context: frame.context.clone(),
        candidates,
        capabilities: ModelCapabilities {
            supports_right_context: true,
            ..ModelCapabilities::default()
        },
        budget,
        edit_intent: frame.context.edit_intent,
        input_raw: frame.input_frame.raw.clone(),
    })
}

/// 增强页的锁外发布快照。只读预建页,不写会话;`finish` 只交换 Arc 指针。
#[cfg(windows)]
fn enhanced_snapshot(
    prepared: &PreparedRequest,
    page: &MaterializedPage,
) -> (Arc<Published>, Reply) {
    let mut published = (*prepared.published()).clone();
    let mut reply = prepared.reply();
    let page_size = published.view.page_size.max(1);
    let identity = page.page_identity(0, page_size, 0);
    published.view.candidates = page
        .candidates()
        .iter()
        .map(|candidate| candidate.text.clone())
        .collect();
    published.view.hints = page
        .candidates()
        .iter()
        .map(|candidate| candidate.hint.clone().unwrap_or_default())
        .collect();
    published.view.candidate_ids = (0..published.view.candidates.len())
        .map(|index| u32::try_from(index).unwrap_or(u32::MAX))
        .collect();
    published.view.page = identity.page;
    published.view.page_size = identity.page_size;
    published.view.highlight = identity.highlight;
    published.view.grid_scroll = 0;
    published.view.publication_revision = identity.action_version;
    reply.candidates = published.view.candidates.clone();
    reply.page = identity.page;
    reply.page_size = identity.page_size;
    reply.highlight = identity.highlight;
    reply.publication_revision = identity.action_version;
    (Arc::new(published), reply)
}

/// 唯一的最终落地:先把预建快照交给 `finish`,再在释放全部守卫之后做
/// 旧页析构、独立身份对照与指标采集。
///
/// 这里绝不重试第二次 `finish`:`PreparedRequest` 被消费一次,同一个令牌
/// 不存在第二终态。拒绝就是一个字节都不落地,由审计逐项计数。
#[cfg(windows)]
fn finish_prepared(
    state: &State,
    prepared: PreparedRequest,
    token: SealContextToken,
    effective_deadline: Instant,
    selected: Option<MaterializedPage>,
    mut fallback: SealFallback,
    mut run: PreparedRun,
) -> PreparedRun {
    let session = token.generations().session_id;
    let cancel = prepared.cancel().clone();
    let _publish = Stage::Publish.start();
    let mut selected = selected;
    // 先把两种发布快照都预建好,再在紧邻 `finish` 的位置做最后一次采样。
    // 快照构建是纯锁外分配,不改变任何身份;采样之后只剩选择与一次 `finish`。
    let base_expected = prepared.published();
    let base_reply = prepared.reply();
    let enhanced_expected = selected
        .as_ref()
        .map(|page| enhanced_snapshot(&prepared, page));
    let final_now = now();
    let final_visible =
        state.shared_memory.read_stamp().visible_gen == token.generations().visible_gen;
    let final_pending = state
        .transactions
        .guard_for(
            token.generations().session_id,
            token.generations().incarnation,
            token.seq(),
        )
        .is_some_and(|guard| guard.is_pending());
    let gate = PreparedGate {
        cancelled: cancel.is_cancelled(),
        deadline_expired: final_now > effective_deadline,
        // 会话与输入代的权威复核在 `finish` 的同一临界区:这里只让纯门禁
        // 决定「能不能尝试增强」,不把任何未复核事实当成通过。
        session_ok: true,
        visible_gen_ok: final_visible,
        slot_pending: final_pending,
        input_gen_ok: true,
        enhanced_ready: selected.is_some(),
    };
    if gate.cancelled {
        PreparedAudit::bump(&PREPARED_AUDIT.cancelled);
    }
    if gate.deadline_expired {
        run.final_over_deadline = true;
    }
    if selected.is_some() {
        match prepared_gate(gate) {
            PreparedGateAction::Enhanced => {}
            PreparedGateAction::Base(reason) => {
                // 过期/取消:增强草案整份丢弃,基础页仍是安全页。
                selected = None;
                fallback = reason;
            }
            PreparedGateAction::Abandon(reason) => {
                // 代次失效/槽已换主:一个字节都不落地。
                selected = None;
                fallback = reason;
            }
        }
    }
    let enhanced_requested = selected.is_some();
    let (expected, reply) = if enhanced_requested {
        enhanced_expected.expect("增强页已预建发布快照")
    } else {
        (base_expected, base_reply)
    };
    let _fallback = (!enhanced_requested).then(|| Stage::Fallback.start());
    let mut finished = prepared.finish(state, selected, Arc::clone(&expected), reply);
    if EnhanceMode::host() != EnhanceMode::Base
        && let Some(start) = REQUEST_START.get()
    {
        Stage::Seal.record(start);
    }
    let installed = finished.installed;
    let rejection = finished.rejection;
    let retired_len = finished.retired_len();
    let mut retired = finished.take_retired();
    // 到这里 `finish` 已经释放会话锁、共享可见代读屏障与 R24S 事务槽。
    let post_now = now();
    let post_over = post_now > effective_deadline;
    let actual = state.live_published(session);
    let published_identity_ok = if installed {
        actual
            .as_ref()
            .is_some_and(|published| Arc::ptr_eq(published, &expected))
    } else {
        true
    };
    // 独立对照实际 `Published` 身份:不只相信本地布尔值。换页成功却读到
    // 别的对象/别的页,就必须记违约,而不是把不一致算成 0。
    let stale_commit = if installed {
        match state.session(session) {
            Some(handle) => {
                let identity = handle.lock().engine.current_page_identity();
                identity.is_none_or(|identity| {
                    identity.token != Some(token)
                        || identity.enhanced != enhanced_requested
                        || identity.generations.input_gen != token.generations().input_gen
                })
            }
            None => true,
        }
    } else {
        false
    };
    if stale_commit {
        PreparedAudit::bump(&PREPARED_AUDIT.stale_commit);
    }
    run.installed = installed;
    run.enhanced = installed && enhanced_requested;
    run.final_over_deadline |= post_over;
    run.published_identity_ok = published_identity_ok && !stale_commit;
    run.retired_len = retired_len;
    run.rejection = rejection;
    run.verdict = if installed {
        if enhanced_requested {
            PreparedVerdict::Enhanced
        } else if run.final_over_deadline {
            PreparedVerdict::BaseOverDeadline(fallback)
        } else {
            PreparedVerdict::Base(fallback)
        }
    } else if rejection != FinishRejection::None {
        PreparedVerdict::Rejected(rejection)
    } else {
        PreparedVerdict::Abandoned(fallback)
    };
    // 指标采集与旧页析构都在守卫释放之后;换下来的旧页最后才让 Vec 深释放
    // 进入析构器,不占任何临界区。
    match run.verdict {
        PreparedVerdict::Enhanced => state.ranking_metrics.applied(),
        PreparedVerdict::Base(reason) => {
            if matches!(reason, SealFallback::DeadlineCrossed) {
                state.rerank_sync_metrics.record_timeout();
            }
            state.ranking_metrics.stale_result();
        }
        PreparedVerdict::BaseOverDeadline(_) => {
            state.rerank_sync_metrics.record_timeout();
            state.ranking_metrics.stale_result();
        }
        PreparedVerdict::Abandoned(_) | PreparedVerdict::Rejected(_) => {
            state.ranking_metrics.stale_result();
        }
    }
    PREPARED_AUDIT.note(&run);
    drop(retired.take());
    run
}

/// 锁内只取权限、工作区身份与融合策略值。模型和冻结帧留在调用线程。
#[cfg(windows)]
pub(crate) fn run_worker(
    state: &State,
    handle: &Arc<crate::imp::SessionHandle>,
    prepared: PreparedRequest,
    mode: EnhanceMode,
) -> PreparedRun {
    let token = prepared.token();
    let g = token.generations();
    // 两次短锁持有相同的准入条件。最终事务终态仍只由 finish 写入。
    let permitted = |session: &Session| {
        !session.private
            && !session.access.is_restricted()
            && session.access.can_read_host
            && session
                .verify_ticket(lueying_protocol::CapabilitySet::BASIC_INPUT)
                .is_ok()
            && !freezes_reordering(
                session.expanded,
                session.engine.page(),
                session.engine.highlight(),
            )
            && session.engine.seal_generations_with_page(
                g.session_id,
                g.incarnation,
                g.instance,
                g.seq,
                g.visible_gen,
                session.context_seq,
                session.context_epoch,
            ) == g
    };
    let snapshot = (|| {
        let frozen = prepared.frozen()?.clone();
        if mode == EnhanceMode::Base
            || frozen.frame().context.private
            || REQUEST_START.get().is_none()
        {
            return None;
        }
        let guard = state
            .transactions
            .guard_for(g.session_id, g.incarnation, token.seq())?;
        let session = handle.lock_live(g.incarnation)?;
        if !permitted(&session) {
            return None;
        }
        let domain = session
            .neural_memory
            .as_ref()
            .and_then(SessionMemory::domain);
        let fusion = session.engine.freeze_fusion();
        let privacy = session.access.privacy_generation;
        let tx = state.sync_tx.as_ref();
        let epoch = WorkspaceEpoch {
            clear: tx.map_or(0, |tx| tx.slot.clear_generation.load(Ordering::Acquire)),
            assets: asset_version(state),
            privacy,
            model: RANK_MODEL_REVISION,
            visible: g.visible_gen,
        };
        Some((tx, frozen, guard, domain, epoch, fusion))
    })();
    let Some((tx, frozen, guard, domain, epoch, fusion)) = snapshot else {
        return run_prepared(state, prepared, None);
    };
    let mut pending = Some(guard);
    let cfg = CostBudgetConfig::production_ar();
    let deadline = prepared_deadline(&prepared);
    let line = scoring_deadline(
        deadline,
        deadline.checked_sub(timeout()).unwrap_or(deadline),
        &cfg,
    );
    let valid = || {
        tx.is_none_or(|tx| epoch.clear == tx.slot.clear_generation.load(Ordering::Acquire))
            && domain.as_ref().is_none_or(|d| d.live())
    };
    // 仅在无档或等待超时时放行 L1。坏批次、撤销和队列替换不重试。
    let retry_fast = Cell::new(false);
    let mut adapter = |request: &ScoreRequest, cancel: &CancelToken| {
        let tx = tx?;
        let ids: Vec<_> = request.candidates.iter().map(|c| c.id).collect();
        let (result, rx) = mpsc::channel();
        let mut job = Job {
            lease: Lease::new(g.session_id, g.incarnation),
            domain: domain.clone(),
            pending: pending.take()?,
            epoch,
            queued: Instant::now(),
            cancel: cancel.clone(),
            deadline: line,
            request: request.clone(),
            result,
        };
        if !job.valid(&tx.slot) {
            return None;
        }
        let Some(cap) = budget_for_cost_remaining_us(remaining_us(deadline), &cfg) else {
            retry_fast.set(true);
            return None;
        };
        if request.budget.max_candidates > cap.max_candidates {
            retry_fast.set(true);
            return None;
        }
        job.request.budget.remaining_us = cap.remaining_us;
        job.queued = Instant::now();
        let (sent, replaced) = tx.submit_counted(job);
        state.ranking_metrics.queue_replaced(u64::from(replaced));
        if !sent {
            return None;
        }
        state.ranking_metrics.submitted();
        let batch = match recv_deadline(&rx, line) {
            Ok(batch) => batch,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                retry_fast.set(true);
                state.rerank_sync_metrics.record_timeout();
                return None;
            }
            Err(_) => return None,
        };
        if cancel.is_cancelled()
            || !valid()
            || !state
                .transactions
                .guard_for(g.session_id, g.incarnation, token.seq())?
                .is_pending()
        {
            return None;
        }
        let _timer = Stage::Fusion.start();
        let scores = fusion.scores(
            &frozen.frame(),
            &batch,
            epoch.model,
            &ids,
            &state.rank_fusion,
        )?;
        state.ranking_metrics.completed();
        valid().then_some(scores)
    };
    let authorized = || {
        valid()
            && handle.lock_live(g.incarnation).is_some_and(|session| {
                permitted(&session) && session.access.privacy_generation == epoch.privacy
            })
    };
    let fast = |attempted: bool, cancel: &CancelToken| {
        if (attempted && !retry_fast.get())
            || !state.rank_fusion.fast_ranker().has_model()
            || !authorized()
            || !state.transactions.guard_for(g.session_id, g.incarnation, token.seq())?.is_pending()
            || cancel.is_cancelled()
            // 等待超时醒来已消耗部分预留，授权复核后至少保留半窗给快排和构页。
            || remaining_us(deadline) < cfg.fusion_reserve_us / 2
        {
            return None;
        }
        let _timer = Stage::Fusion.start();
        fusion.fast_scores(&frozen.frame(), &state.rank_fusion)
    };
    let scorer = tx.map(|_| &mut adapter as &mut dyn PreparedScorer);
    run_prepared_mode(state, prepared, scorer, mode, authorized, fast)
}

/// R19S 唯一锁外入口:消费 R15G 的 [`PreparedRequest`],在会话锁外等待与
/// 融合,再由两段式 `finish` 持齐三道守卫落地一次。
///
/// * 生产没有可取消内核时传 `None`:不评分、不构草案,增强数严格为 0。
/// * 取消贯穿提交前、等待后、草案前中后与最终门禁;取消只会封仍合法的
///   基础页,绝不升级增强。
/// * 最终采样紧邻 `finish`;过期只封基础页,基础自己也越线时如实记
///   `BaseOverDeadline`。失效的旧页/旧槽一个字节都不落地。
#[cfg(windows)]
pub(crate) fn run_prepared(
    state: &State,
    prepared: PreparedRequest,
    scorer: Option<&mut dyn PreparedScorer>,
) -> PreparedRun {
    run_prepared_mode(
        state,
        prepared,
        scorer,
        EnhanceMode::Base,
        || true,
        |_, _| None,
    )
}

#[cfg(windows)]
fn run_prepared_mode(
    state: &State,
    prepared: PreparedRequest,
    mut scorer: Option<&mut dyn PreparedScorer>,
    mode: EnhanceMode,
    authorized: impl FnOnce() -> bool,
    fast: impl FnOnce(bool, &CancelToken) -> Option<Vec<(CandidateId, f64)>>,
) -> PreparedRun {
    let token = prepared.token();
    let session = token.generations().session_id;
    let deadline = prepared_deadline(&prepared);
    let cancel = prepared.cancel().clone();
    let mut run = PreparedRun::default();
    state.ranking_metrics.request();

    // 排队之前先看取消与绝对截止线:不再提交注定无用的评分。
    if cancel.is_cancelled() {
        PreparedAudit::bump(&PREPARED_AUDIT.cancelled);
        run.final_over_deadline = now() > deadline;
        return finish_prepared(
            state,
            prepared,
            token,
            deadline,
            None,
            SealFallback::Cancelled,
            run,
        );
    }
    if now() > deadline {
        run.final_over_deadline = true;
        return finish_prepared(
            state,
            prepared,
            token,
            deadline,
            None,
            SealFallback::DeadlineCrossed,
            run,
        );
    }

    let mut fallback = SealFallback::NoDraft;
    let mut scores: Option<Vec<(CandidateId, f64)>> = None;
    let frozen = prepared.frozen().cloned();
    if scorer.is_none() || frozen.is_none() {
        state.ranking_metrics.skipped_budget();
    } else if let Some(scorer) = scorer.as_deref_mut() {
        let frozen = frozen.as_ref().expect("上面已判空");
        let cfg = CostBudgetConfig::production_ar();
        match budget_for_cost_remaining_us(remaining_us(deadline), &cfg) {
            None => state.ranking_metrics.skipped_budget(),
            Some(budget) => {
                // 绝对截止线只发一次;评分专用线只是同一条线扣掉唯一一次
                // 融合预留后的视图,不重新发一窗。
                let started = deadline.checked_sub(timeout()).unwrap_or(deadline);
                let score_deadline = scoring_deadline(deadline, started, &cfg);
                if now() > score_deadline {
                    state.ranking_metrics.skipped_budget();
                } else if let Some(request) = catch_unwind(AssertUnwindSafe(|| {
                    prepared_score_request(
                        frozen,
                        prepared.base(),
                        budget,
                        score_deadline,
                        &cancel,
                        mode,
                    )
                }))
                .unwrap_or_else(|_| {
                    PreparedAudit::bump(&PREPARED_AUDIT.panics);
                    fallback = SealFallback::DraftPanicked;
                    None
                }) {
                    state.ranking_metrics.eligible();
                    run.scored = true;
                    let result = catch_unwind(AssertUnwindSafe(|| scorer.score(&request, &cancel)));
                    match result {
                        Ok(Some(scored)) if !scored.is_empty() => {
                            if mode == EnhanceMode::Base {
                                state.ranking_metrics.submitted();
                                state.ranking_metrics.completed();
                            }
                            // Worker 模式的 recv_deadline 已验证原始回包时刻，融合可以使用预留。
                            run.score_on_time =
                                mode != EnhanceMode::Base || now() <= score_deadline;
                            if run.score_on_time && !cancel.is_cancelled() {
                                scores = Some(scored);
                            } else if cancel.is_cancelled() {
                                PreparedAudit::bump(&PREPARED_AUDIT.cancelled);
                                fallback = SealFallback::Cancelled;
                            }
                        }
                        Ok(_) => {
                            if mode == EnhanceMode::Base {
                                state.ranking_metrics.submitted();
                                state.ranking_metrics.completed();
                            }
                            if cancel.is_cancelled() {
                                PreparedAudit::bump(&PREPARED_AUDIT.cancelled);
                                fallback = SealFallback::Cancelled;
                            }
                        }
                        Err(_) => {
                            // 评分内核 panic:没有写入引擎,仍然只封基础页。
                            // Worker 模式的 recv_deadline 已验证原始回包时刻，融合可以使用预留。
                            run.score_on_time = false;
                            PreparedAudit::bump(&PREPARED_AUDIT.panics);
                            fallback = SealFallback::DraftPanicked;
                        }
                    }
                } else if cancel.is_cancelled() {
                    PreparedAudit::bump(&PREPARED_AUDIT.cancelled);
                    fallback = SealFallback::Cancelled;
                } else {
                    state.ranking_metrics.skipped_budget();
                }
            }
        }
    }

    // 不延长绝对截止线，最终仍由 finish_prepared 决定是否只能封基页。
    if mode != EnhanceMode::Base
        && scores.is_none()
        && frozen.is_some()
        && fallback == SealFallback::NoDraft
        && !cancel.is_cancelled()
    {
        match catch_unwind(AssertUnwindSafe(|| fast(run.scored, &cancel))) {
            Ok(result) => scores = result,
            Err(_) => {
                PreparedAudit::bump(&PREPARED_AUDIT.panics);
                fallback = SealFallback::DraftPanicked;
            }
        }
    }

    // 测试注入点只在 debug 测试构建存在;生产没有这个分支。
    prepared_after_score_hook();

    let mut selected = None;
    if let Some(scores) = scores.filter(|scores| !scores.is_empty()) {
        let frozen = frozen.as_ref().expect("有分数时必有冻结输入");
        let handle = state.session(session);
        let input_gen = token.generations().input_gen;
        let draft = guarded_draft(
            || frozen.build_draft(Some(&scores), &cancel),
            || {
                handle
                    .as_ref()
                    .is_none_or(|handle| handle.lock().engine.revision() == input_gen)
            },
        );
        match draft {
            DraftGuard::Ready(page) => {
                let (base, enhanced) = page.split_enhanced();
                // 未选中的基础页在锁外析构,不进入任何临界区。
                drop(base);
                selected = enhanced;
                fallback = SealFallback::NoDraft;
            }
            DraftGuard::Aborted(abort) => {
                fallback = if matches!(abort, DraftAbort::Cancelled) {
                    SealFallback::Cancelled
                } else {
                    SealFallback::NoDraft
                };
            }
            DraftGuard::Panicked { intact } => {
                PreparedAudit::bump(&PREPARED_AUDIT.panics);
                if !intact {
                    PreparedAudit::bump(&PREPARED_AUDIT.partial_writes);
                }
                seal_slot(session).note_draft_panic(intact);
                fallback = SealFallback::DraftPanicked;
            }
        }
    }

    if selected.is_some() && !authorized() {
        cancel.cancel();
        PreparedAudit::bump(&PREPARED_AUDIT.cancelled);
        selected = None;
        fallback = SealFallback::Cancelled;
    }
    // 最后一次采样与门禁在 `finish_prepared` 内紧邻 `finish` 完成。
    finish_prepared(state, prepared, token, deadline, selected, fallback, run)
}

#[cfg(windows)]
pub(crate) fn spawn(model: Model, metrics: Arc<LatencyMetrics>) -> LatestSender<Job> {
    let _ = timeout();
    let (mut tx, rx) = latest_channel::<Job>();
    let mut cache_rx = if std::env::var("LUEYING_NEURAL_CACHE").is_ok_and(|value| value == "1") {
        let (cache_tx, cache_rx) = mpsc::sync_channel(memory::QUEUE_CAPACITY);
        tx.cache = Some(cache_tx);
        Some(cache_rx)
    } else {
        None
    };
    std::thread::Builder::new()
        .name("lueying-sync-rerank".into())
        .spawn(move || {
            let pool = rayon::ThreadPoolBuilder::new().build();
            if let Err(error) = &pool {
                eprintln!("候选推理线程池不可用，使用单线程: {error}");
            }
            let mut worker = Worker::new(model, &metrics);
            let mut clear_generation = 0;
            loop {
                let wake = rx.recv(worker.idle_wait());
                let generation = rx.clear_generation();
                if generation != clear_generation {
                    worker.clear_history();
                    clear_generation = generation;
                }
                let job = match wake {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if cache_rx.is_none()
                    && job
                        .as_ref()
                        .is_none_or(|job| Instant::now() >= job.deadline)
                {
                    continue;
                }
                let slot = &*rx.slot;
                let run = || {
                    worker.discard_revoked();
                    if let Some(events) = cache_rx.as_mut() {
                        // Jobs can be replaced; confirmations and withdrawals must stay ordered.
                        for event in events.try_iter().take(memory::QUEUE_CAPACITY) {
                            worker.memory_event(event);
                        }
                        worker.discard_revoked();
                    }
                    let job = job.filter(|job| job.valid(slot))?;
                    Stage::Queue.record(job.queued);
                    if worker.epoch != Some(job.epoch) || job.domain.is_none() {
                        worker.drop_scorer();
                        worker.epoch = Some(job.epoch);
                    }
                    let scorer = worker.scorer(job.lease, job.domain.as_ref());
                    let started = Instant::now();
                    let batch = scorer.score_request_until(&job.request, || {
                        !job.valid(slot) || !slot.pending.load(Ordering::Acquire).is_null()
                    });
                    worker.metrics.record(started.elapsed());
                    Stage::Score.record(started);
                    if job.domain.is_none() || batch.is_none() || !job.valid(slot) {
                        worker.drop_scorer();
                    }
                    let batch = batch?;
                    Some((job, batch))
                };
                match catch_unwind(AssertUnwindSafe(|| match &pool {
                    Ok(pool) => pool.install(run),
                    Err(_) => run(),
                })) {
                    Ok(Some((job, batch))) if job.valid(slot) => {
                        let _ = job.result.send(batch);
                    }
                    Err(_) => {
                        PreparedAudit::bump(&PREPARED_AUDIT.panics);
                        worker.scorer = None;
                        worker.memory = None;
                    }
                    Ok(_) => {}
                }
            }
        })
        .expect("启动按键重排线程失败");
    tx
}

#[cfg(all(windows, test, debug_assertions))]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Barrier, Mutex};

    use lueying_dict::Dictionary;
    use lueying_protocol::{CapabilitySet, KeyMsg, Request};
    use lueying_ranking::{CompletionStatus, FrameIdentity, ModelEvidence};

    use super::*;
    use crate::imp::{SessionHandle, request::dispatch, visual_state};

    /// 测试专属逻辑时刻:只钉住当前线程的预算刻度,离开作用域立刻恢复真实时钟。
    struct FrozenClock(Option<Instant>);

    impl FrozenClock {
        fn at(instant: Instant) -> Self {
            Self(TEST_NOW.with(|cell| cell.replace(Some(instant))))
        }

        /// 显式推进逻辑时刻;真实超时与各层等待上限一律不动。
        fn advance_to(&self, instant: Instant) {
            assert!(TEST_NOW.with(Cell::get).is_some(), "冻结时钟必须先安装");
            TEST_NOW.set(Some(instant));
        }
    }

    impl Drop for FrozenClock {
        fn drop(&mut self) {
            TEST_NOW.set(self.0);
        }
    }

    /// 引擎此刻的待发布帧身份。请求返回后才读:会话锁已释放,不会与
    /// 「等评分回包」排成锁环。
    fn engine_frame_identity(state: &State, session: u64) -> Option<FrameIdentity> {
        state
            .with_session(session, |s| {
                s.engine
                    .prepare_ranking_frame()
                    .map(|frame| frame.frame_identity())
            })
            .flatten()
    }

    /// 后台线程看到的只有纯评分请求:它不发决策,只回一批神经证据。
    #[test]
    fn apply_compatibility_only_seals_base_even_with_a_valid_batch() {
        let mut state = visual_state();
        let (tx, jobs) = latest_channel::<Job>();
        let (dict, bad) = Dictionary::from_text("你\t1000\tni\n尼\t100\tni\n");
        assert_eq!(bad, 0);
        let init = Arc::get_mut(&mut state).unwrap();
        init.dict = Arc::new(dict);
        init.sync_tx = Some(tx);
        let session = 1;
        dispatch(
            &state,
            Request::Hello {
                session,
                host: "test".into(),
            },
        );
        dispatch(
            &state,
            Request::SetMode {
                session,
                chinese: true,
            },
        );
        let key = |key| dispatch(&state, Request::Key { session, key });

        // 后台线程在回包之前登记本批身份,主线程读到的因此一定是这一批。
        let identities = Mutex::new(Vec::new());

        std::thread::scope(|scope| {
            // 冻结本线程的逻辑时刻:debug 冷路径再慢也吃不掉 12ms 预算,
            // 而真实等待仍由既有通道同步与原有防死锁上限兜底,超时一个没放宽。
            let _clock = FrozenClock::at(Instant::now());
            let (ready, worker_ready) = mpsc::channel();
            let published = &state;
            let identities = &identities;
            let worker = scope.spawn(move || {
                ready.send(()).unwrap();
                let first = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                // 推理线程看到的只有纯评分请求:身份在请求里,帧不跟过来。
                assert!(!first.request.candidates.is_empty());
                assert_eq!(first.request.candidates[0].text, "你");
                let first_identity = first.request.frame_identity;
                identities.lock().unwrap().push(first_identity);
                // 空批次:一律安全回退到无模型路径。
                let empty = ScoreBatch {
                    frame_identity: first_identity,
                    ..ScoreBatch::default()
                };
                first.result.send(empty).ok().unwrap();

                let second = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                assert_eq!(second.request.input_raw, "ni");
                assert_eq!(second.request.candidates[0].text, "你");
                assert_eq!(published.active_published().unwrap().view.raw, "n");
                // 帧随输入推进:第二次请求必须换一份身份,不能复用第一帧。
                assert_ne!(second.request.frame_identity, first_identity);
                identities
                    .lock()
                    .unwrap()
                    .push(second.request.frame_identity);
                // 纯数据回传:给「尼」最好的左文证据,给「你」最差的。
                let scores = second
                    .request
                    .candidates
                    .iter()
                    .map(|candidate| {
                        let left = if candidate.text == "尼" { 4.0 } else { -4.0 };
                        (candidate.id, ModelEvidence::left_context(left, 1, 1.0))
                    })
                    .collect();
                let batch = ScoreBatch {
                    frame_identity: second.request.frame_identity,
                    model_revision: RANK_MODEL_REVISION,
                    scores,
                    completion_status: CompletionStatus::Complete,
                };
                second.result.send(batch).ok().unwrap();
            });

            worker_ready.recv_timeout(Duration::from_secs(2)).unwrap();
            key(KeyMsg::Letter('n'));
            // 首次请求的 ScoreRequest 身份必须就是引擎当时那一帧的身份。
            assert_eq!(
                engine_frame_identity(&state, session),
                Some(identities.lock().unwrap()[0]),
                "首次评分请求的身份与引擎帧身份不一致"
            );
            let previous_version = state.version.load(Ordering::Acquire);
            let reply = key(KeyMsg::Letter('i'));
            worker.join().unwrap();
            assert_eq!(state.version.load(Ordering::Acquire), previous_version + 1);
            // 兼容路径只封基础页:即使回包完全合法,也不得升级为增强页。
            assert_eq!(reply.candidates[0], "你");
            // 第二次往返同样对上当时的引擎帧身份,且与第一次不同:旧身份不复用。
            let first_identity = identities.lock().unwrap()[0];
            let second_identity = identities.lock().unwrap()[1];
            assert_ne!(second_identity, first_identity);
            assert_eq!(
                engine_frame_identity(&state, session),
                Some(second_identity),
                "第二次评分请求的身份与引擎帧身份不一致"
            );
            assert_eq!(
                state.active_published().unwrap().view.candidates,
                reply.candidates
            );
            // 计数器定证:预算门禁没有拦下任何一次,每个提交都收到了回包。
            let snapshot = state
                .ranking_metrics
                .snapshot(state.rerank_sync_metrics.snapshot().timeouts);
            assert_eq!(snapshot.skipped_budget, 0, "{snapshot:?}");
            assert_eq!(snapshot.timeouts, 0, "{snapshot:?}");
            assert!(snapshot.submitted >= 2, "{snapshot:?}");
            assert_eq!(snapshot.completed, snapshot.submitted, "{snapshot:?}");
            assert_eq!(snapshot.applied, 0, "兼容路径不得伪造增强: {snapshot:?}");
            assert!(snapshot.stale_results >= 2, "{snapshot:?}");
            // 封口审计:兼容路径只封基础页,四项硬指标仍然全 0。
            let seal = seal_audit(session);
            assert_eq!(seal.sealed_enhanced, 0, "{seal:?}");
            assert!(seal.sealed_base >= 2, "{seal:?}");
            assert!(seal.is_clean(), "{seal:?}");
            assert_eq!(seal.late_reorder, 0);
            assert_eq!(seal.stale_apply, 0);
            assert_eq!(seal.duplicate_commit, 0);
            assert_eq!(seal.partial_mutation_on_panic, 0);

            dispatch(
                &state,
                Request::Context {
                    session,
                    payload: lueying_protocol::ContextPayload {
                        left: lueying_protocol::ContextText::Known("这是".into()),
                        right: lueying_protocol::ContextText::Unknown,
                        // 协议默认值是 Unknown(禁采/禁评分);普通上下文必须显式
                        // 声明正常态,否则会当成隐私切换并改变已发布结果。
                        privacy: lueying_protocol::WirePrivacyState::Normal,
                        epoch: 1,
                        ..lueying_protocol::ContextPayload::default()
                    },
                },
            );
            assert_eq!(state.version.load(Ordering::Acquire), previous_version + 1);
            assert_eq!(key(KeyMsg::Space).commits, ["你"]);
        });
    }

    /// 评分截止线严格早于绝对截止线,并完整保留融合与发布预留。
    #[test]
    fn scoring_deadline_keeps_the_fusion_reserve_before_the_absolute_deadline() {
        let config = CostBudgetConfig::production_ar();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(12);
        let score_deadline = scoring_deadline(deadline, started, &config);
        assert!(
            score_deadline < deadline,
            "评分截止线必须严格早于绝对截止线"
        );
        assert_eq!(
            deadline.duration_since(score_deadline),
            Duration::from_micros(config.fusion_reserve_us),
            "评分线程必须留出完整的融合与发布窗口"
        );
        // 不足预留窗口时退回请求起点,绝不越过绝对截止线。
        let early = started + Duration::from_micros(500);
        assert_eq!(scoring_deadline(early, started, &config), started);
    }

    /// 预算边界:窗口小于、等于、大于融合预留时评分线都不得早于请求起点。
    #[test]
    fn scoring_deadline_clamps_to_the_request_start_at_every_budget_edge() {
        let config = CostBudgetConfig::production_ar();
        let reserve = Duration::from_micros(config.fusion_reserve_us);
        let started = Instant::now();
        // 窗口大于预留:完整保留融合窗口。
        let roomy = started + reserve + Duration::from_micros(1);
        assert_eq!(
            scoring_deadline(roomy, started, &config),
            started + Duration::from_micros(1)
        );
        // 窗口恰好等于预留:评分线落在请求起点。
        let exact = started + reserve;
        assert_eq!(scoring_deadline(exact, started, &config), started);
        // 窗口小于预留:同样钳在起点。
        let tight = started + reserve / 2;
        assert_eq!(scoring_deadline(tight, started, &config), started);
        // 截止线本身早于起点:仍然不能倒着走。
        if let Some(past) = started.checked_sub(reserve) {
            assert_eq!(scoring_deadline(past, started, &config), started);
        }
    }

    #[test]
    fn expired_request_never_submits_a_score_request_and_counts_the_timeout() {
        let mut state = visual_state();
        let (tx, jobs) = latest_channel::<Job>();
        let (dict, _) = Dictionary::from_text("你\t1000\tni\n尼\t100\tni\n");
        let init = Arc::get_mut(&mut state).unwrap();
        init.dict = Arc::new(dict);
        init.sync_tx = Some(tx);
        let session = 1;
        dispatch(
            &state,
            Request::Hello {
                session,
                host: "test".into(),
            },
        );
        dispatch(
            &state,
            Request::SetMode {
                session,
                chinese: true,
            },
        );
        // 冻结本线程的逻辑时刻,再把刻度显式推到「请求起点 + 生产超时」的
        // 截止线上:过期判定与 debug 冷路径的真实耗时彻底解耦。
        let clock = FrozenClock::at(Instant::now());
        let started = now();
        let deadline = started + timeout();
        let _started = RequestStart(REQUEST_START.replace(Some(started)));
        clock.advance_to(deadline);
        for letter in ['n', 'i'] {
            let reply = dispatch(
                &state,
                Request::Key {
                    session,
                    key: KeyMsg::Letter(letter),
                },
            );
            assert_eq!(
                state.active_published().unwrap().view.candidates,
                reply.candidates
            );
        }
        assert_eq!(state.active_published().unwrap().view.candidates[0], "你");
        assert_eq!(state.rerank_sync_metrics.snapshot().timeouts, 2);
        assert!(matches!(
            jobs.recv(Some(Duration::ZERO)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
    }

    /// 冻结时钟显式越过截止线:已在通道里的回包也不能取胜,等待上限不变。
    #[test]
    fn a_frozen_clock_past_the_deadline_rejects_an_already_queued_reply() {
        let clock = FrozenClock::at(Instant::now());
        let deadline = now() + timeout();
        let (result, reply) = mpsc::channel();
        result.send(()).unwrap();
        // 截止线之前:回包可用。
        assert_eq!(recv_deadline(&reply, deadline), Ok(()));
        result.send(()).unwrap();
        // 显式推进逻辑时刻到截止线:同一份回包不再算数。
        clock.advance_to(deadline);
        assert_eq!(
            recv_deadline(&reply, deadline),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        assert_eq!(remaining_us(deadline), 0);
        // 越过截止线后仍然拒绝,且没有把通道里那份回包消费成成功。
        clock.advance_to(deadline + Duration::from_millis(1));
        assert_eq!(
            recv_deadline(&reply, deadline),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }

    /// 工作区身份按「租约 + 域指针」判定:同会话换域、跨会话交错都必须重建;
    /// 旧域的迟到撤回不能命中新域缓存。
    #[test]
    fn worker_workspace_scope_never_mixes_sessions_or_domains() {
        fn scoped_memory(
            session: u64,
            incarnation: u64,
        ) -> (
            SessionMemory,
            Arc<memory::Domain>,
            mpsc::Receiver<()>,
            mpsc::Receiver<memory::Message>,
        ) {
            let (wake, wake_rx) = mpsc::sync_channel(1);
            let (tx, events) = mpsc::sync_channel(memory::QUEUE_CAPACITY);
            let mut memory = SessionMemory::new(Lease::new(session, incarnation), wake, tx);
            memory.open();
            let domain = memory.domain().expect("刚打开的神经域");
            (memory, domain, wake_rx, events)
        }

        let lease_a = Lease::new(1, 1);
        let lease_b = Lease::new(2, 1);
        let (mut memory_a, domain_a, _wake_a, _events_a) = scoped_memory(1, 1);
        let (_memory_b, domain_b, _wake_b, _events_b) = scoped_memory(2, 1);
        let scope_a = WorkspaceScope::new(lease_a, Some(&domain_a));
        assert!(scope_a.owns(lease_a, Some(&domain_a)));
        assert!(!scope_a.revoked());
        // 跨会话交错:两条输入流的身份不能互相命中。
        assert!(!scope_a.owns(lease_b, Some(&domain_b)));
        assert!(!WorkspaceScope::new(lease_b, Some(&domain_b)).owns(lease_a, Some(&domain_a)));
        // 同一会话同一实例换域(隐私/代次/权限重建):旧身份不再命中。
        memory_a.reset();
        assert!(!domain_a.live());
        memory_a.open();
        let domain_c = memory_a.domain().expect("重建后的神经域");
        assert!(!Arc::ptr_eq(&domain_a, &domain_c));
        assert!(!scope_a.owns(lease_a, Some(&domain_c)));
        let new_scope = WorkspaceScope::new(lease_a, Some(&domain_c));
        assert!(new_scope.owns(lease_a, Some(&domain_c)));
        // 旧域的撤回消息只能命中旧域;新域槽位必须拒收。
        let old_withdraw = memory::Message {
            lease: lease_a,
            domain: Arc::clone(&domain_a),
            event: memory::MemoryEvent::Withdraw(7),
        };
        assert!(!new_scope.owns(old_withdraw.lease, Some(&old_withdraw.domain)));
        assert!(scope_a.owns(old_withdraw.lease, Some(&old_withdraw.domain)));
        // 没有神经域(未开放/已关闭)是独立身份,不会与有域槽位互串。
        let bare = WorkspaceScope::new(lease_a, None);
        assert!(bare.owns(lease_a, None));
        assert!(!bare.revoked());
        assert!(!bare.owns(lease_a, Some(&domain_c)));
        assert!(!new_scope.owns(lease_a, None));
        // 被撤销的域必须让槽位失效。
        memory_a.reset();
        assert!(new_scope.revoked());
    }

    fn test_key(seq: u64, engine_revision: u64, privacy: u64) -> TransactionKey {
        TransactionKey {
            session: 7,
            incarnation: 3,
            request_seq: seq,
            engine_instance: 11,
            engine_revision,
            pool_revision: engine_revision,
            context_seq: 5,
            context_epoch: 2,
            anchor_revision: 9,
            privacy_epoch: privacy,
            memory_epoch: 4,
            asset_version: 13,
            composition_hash: 0xABCD,
        }
    }

    /// 绝对截止线只算一次:造帧、准入与评分都从同一个起点扣已耗时,
    /// 3500/5000/8000µs 的边界不会因为重算而重新发一窗。
    #[test]
    fn request_budget_never_reissues_the_window_at_any_band_edge() {
        let _clock = FrozenClock::at(Instant::now());
        let started = now();
        let budget = RequestBudget::new(started, Duration::from_millis(12));
        let config = CostBudgetConfig::production_ar();
        assert_eq!(budget.remaining_us(), 12_000);
        // 8000µs:正常批次;7999µs:缩减批次。
        _clock.advance_to(started + Duration::from_micros(4_000));
        assert_eq!(budget.remaining_us(), 8_000);
        assert!(
            budget_for_cost_remaining_us(budget.remaining_us(), &config)
                .is_some_and(|budget| budget.allow_right_context)
        );
        _clock.advance_to(started + Duration::from_micros(4_001));
        assert_eq!(budget.remaining_us(), 7_999);
        assert!(
            !budget_for_cost_remaining_us(budget.remaining_us(), &config)
                .unwrap()
                .allow_right_context
        );
        // 3500µs:最小可评分窗口;3499µs:关闭。
        _clock.advance_to(started + Duration::from_micros(8_500));
        assert_eq!(budget.remaining_us(), 3_500);
        assert!(budget_for_cost_remaining_us(budget.remaining_us(), &config).is_some());
        _clock.advance_to(started + Duration::from_micros(8_501));
        assert_eq!(budget.remaining_us(), 3_499);
        assert!(budget_for_cost_remaining_us(budget.remaining_us(), &config).is_none());
        // 负余量:截止线之前/之后再取都饱和为 0,绝不回退成更大预算。
        _clock.advance_to(started + Duration::from_millis(12));
        assert_eq!(budget.remaining_us(), 0);
        assert!(budget.expired());
        _clock.advance_to(started + Duration::from_millis(20));
        assert_eq!(budget.remaining_us(), 0);
        assert!(budget.expired());
        // 评分线始终是绝对截止线减去唯一一次 2ms 融合预留。
        assert_eq!(
            budget.score_deadline(&config),
            started + Duration::from_millis(10)
        );
    }

    /// 事务封口严格单调:基础页之后迟到增强只被拒,不会二次提交;
    /// 隐私代收紧立即撤销 Pending,四项违约计数保持 0。
    #[test]
    fn transaction_seal_is_single_write_and_privacy_cancel_is_terminal() {
        let registry = TransactionRegistry::new();
        let base = test_key(1, 1, 1);
        assert!(registry.begin(base).accepted());
        assert_eq!(
            registry.seal(base, SealKind::Base),
            CommitOutcome::Committed
        );
        assert_eq!(
            registry.seal(base, SealKind::Enhanced),
            CommitOutcome::RejectedLate,
            "已见基础页后迟到增强不得升级"
        );
        assert_eq!(
            registry.seal(base, SealKind::Base),
            CommitOutcome::RejectedDuplicate,
            "同版本重复响应不得二次提交"
        );
        assert!(!registry.is_current(base));

        let enhanced = test_key(3, 2, 1);
        assert!(registry.begin(enhanced).accepted());
        assert_eq!(
            registry.commit_with(enhanced, SealKind::Enhanced, || false),
            CommitOutcome::FellBackToBase,
            "门禁/融合失败必须回基础页"
        );
        assert_eq!(
            registry.seal(enhanced, SealKind::Enhanced),
            CommitOutcome::RejectedLate
        );

        let private = test_key(5, 3, 2);
        assert!(registry.begin(private).accepted());
        assert!(registry.cancel_session(7, 3, CancelReason::PrivacyChanged));
        assert_eq!(registry.phase(private), Some(TransactionPhase::Cancelled));
        assert_eq!(
            registry.seal(private, SealKind::Base),
            CommitOutcome::RejectedStale
        );

        let audit = registry.audit();
        assert!(audit.is_clean(), "硬指标必须全 0: {audit:?}");
        assert_eq!(audit.late_reorder, 0);
        assert_eq!(audit.stale_apply, 0);
        assert_eq!(audit.duplicate_commit, 0);
        assert_eq!(audit.unbounded_wait, 0);
        assert_eq!(audit.sealed_base, 2);
        assert_eq!(audit.sealed_enhanced, 0);
        assert!(audit.rejected_late >= 2);
        assert!(audit.rejected_duplicate >= 1);
        assert!(audit.cancelled >= 1);
    }

    /// 充裕预算下的合法增强批次必须真的封成 Enhanced,且只能封一次;
    /// 不能靠默认关评分来伪造零违约。
    #[test]
    fn a_valid_enhanced_batch_seals_enhanced_exactly_once() {
        let registry = TransactionRegistry::new();
        let key = test_key(8, 8, 1);
        assert!(registry.begin(key).accepted());
        assert_eq!(
            registry.commit_with(key, SealKind::Enhanced, || true),
            CommitOutcome::Committed
        );
        assert_eq!(registry.phase(key), Some(TransactionPhase::SealedEnhanced));
        assert_eq!(
            registry.commit_with(key, SealKind::Enhanced, || true),
            CommitOutcome::RejectedDuplicate
        );
        let audit = registry.audit();
        assert_eq!(audit.sealed_enhanced, 1);
        assert_eq!(audit.sealed_base, 0);
        assert!(audit.is_clean(), "正常增强路径不得产生违约: {audit:?}");
    }

    // ---- R19S:锁外等待/融合、两段式 finish 与唯一终态 ----

    fn tiny_state() -> Arc<State> {
        let mut state = visual_state();
        let (dict, bad) = Dictionary::from_text("你\t1000\tni\n尼\t100\tni\n");
        assert_eq!(bad, 0);
        Arc::get_mut(&mut state).unwrap().dict = Arc::new(dict);
        state
    }

    fn normal_context(session: u64, epoch: u64) -> Request {
        Request::Context {
            session,
            payload: lueying_protocol::ContextPayload {
                left: lueying_protocol::ContextText::Unknown,
                right: lueying_protocol::ContextText::Unknown,
                privacy: lueying_protocol::WirePrivacyState::Normal,
                hwnd: 0,
                epoch,
                sequence: epoch,
                anchor_revision: epoch,
                fallback_left: false,
                fallback_right: false,
                selection_non_empty: false,
            },
        }
    }

    fn prepared_session(state: &Arc<State>, session: u64) -> (Arc<SessionHandle>, PreparedRequest) {
        dispatch(
            state,
            Request::Hello {
                session,
                host: "prepared-run.exe".into(),
            },
        );
        dispatch(
            state,
            Request::SetMode {
                session,
                chinese: true,
            },
        );
        dispatch(state, normal_context(session, 1));
        for key in ['n', 'i'] {
            dispatch(
                state,
                Request::Key {
                    session,
                    key: KeyMsg::Letter(key),
                },
            );
        }
        let handle = state.session(session).expect("会话");
        let instance = handle.lock().incarnation;
        let prepared = handle
            .prepare(state, instance, CapabilitySet::BASIC_INPUT)
            .expect("活页上 prepare 必须成功");
        (handle, prepared)
    }

    #[test]
    fn predictive_planning_rechecks_the_cap_after_admission() {
        let state = tiny_state();
        let (_handle, prepared) = prepared_session(&state, 9301);
        let frozen = prepared.frozen().unwrap();
        let start = Instant::now();
        let _clock = FrozenClock::at(start);
        let ceiling =
            budget_for_cost_remaining_us(12000, &CostBudgetConfig::production_ar()).unwrap();
        let plan = |us, mode| {
            prepared_score_request(
                frozen,
                prepared.base(),
                ceiling,
                start + Duration::from_micros(us),
                prepared.cancel(),
                mode,
            )
        };
        for (window, cap, nodes) in [(10000, 32, 512), (5999, 20, 256), (2999, 12, 128)] {
            let req = plan(window, EnhanceMode::Predict).unwrap();
            assert_eq!(req.budget.max_candidates, cap);
            assert_eq!(req.budget.max_trie_nodes, nodes);
            assert_eq!(req.budget.allow_right_context, cap == 32);
            assert_eq!(req.budget.remaining_us as u64, window);
        }
        assert!(plan(1499, EnhanceMode::Predict).is_none());
        assert!(plan(2999, EnhanceMode::Static).is_none());
        prepared.cancel().cancel();
        assert!(plan(10000, EnhanceMode::Predict).is_none());
    }

    fn favor_nie(request: &ScoreRequest) -> Option<Vec<(CandidateId, f64)>> {
        Some(
            request
                .candidates
                .iter()
                .map(|candidate| {
                    let score = match candidate.text.as_str() {
                        "尼" => 1_000.0,
                        "你" => -1_000.0,
                        _ => 0.0,
                    };
                    (candidate.id, score)
                })
                .collect(),
        )
    }

    struct FavorNie {
        calls: Arc<AtomicU64>,
    }

    impl PreparedScorer for FavorNie {
        fn score(
            &mut self,
            request: &ScoreRequest,
            cancel: &CancelToken,
        ) -> Option<Vec<(CandidateId, f64)>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if cancel.is_cancelled() {
                return None;
            }
            favor_nie(request)
        }
    }

    struct BlockingScorer {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl PreparedScorer for BlockingScorer {
        fn score(
            &mut self,
            request: &ScoreRequest,
            _cancel: &CancelToken,
        ) -> Option<Vec<(CandidateId, f64)>> {
            self.entered.send(()).unwrap();
            self.release
                .recv_timeout(Duration::from_secs(2))
                .expect("测试必须放开等待中的评分");
            favor_nie(request)
        }
    }

    struct PanicScorer;

    impl PreparedScorer for PanicScorer {
        fn score(
            &mut self,
            _request: &ScoreRequest,
            _cancel: &CancelToken,
        ) -> Option<Vec<(CandidateId, f64)>> {
            panic!("注入:锁外评分内核 panic");
        }
    }

    /// 仅测试:替换最终截止线并注入「评分之后」的确定性事件。
    struct PreparedTestHooks {
        previous: Option<Instant>,
    }

    impl PreparedTestHooks {
        fn set(deadline: Instant) -> Self {
            let previous = PREPARED_DEADLINE_OVERRIDE.with(|cell| cell.replace(Some(deadline)));
            PREPARED_AFTER_SCORE_HOOK.with(|cell| {
                cell.borrow_mut().take();
            });
            Self { previous }
        }

        fn after_score(hook: impl FnOnce() + 'static) {
            PREPARED_AFTER_SCORE_HOOK.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(hook));
            });
        }
    }

    impl Drop for PreparedTestHooks {
        fn drop(&mut self) {
            PREPARED_DEADLINE_OVERRIDE.with(|cell| cell.set(self.previous));
            PREPARED_AFTER_SCORE_HOOK.with(|cell| {
                cell.borrow_mut().take();
            });
        }
    }

    fn revoke_once(state: &State, counter: u64) -> u64 {
        let before = state.shared_memory.read_stamp().visible_gen;
        let control = state
            .shared_memory
            .enqueue_revoke(lueying_memory::event::CommitId {
                instance: 0x5eed,
                counter,
            });
        assert!(
            !matches!(
                control,
                lueying_server::memory_service::ServiceControl::FailedSafe
            ),
            "测试撤回必须走普通控制通路"
        );
        let after = state.shared_memory.read_stamp();
        assert!(after.visible_gen > before, "撤回首步必须推进可见代");
        after.visible_gen
    }

    /// 10 万轮确定性交错:任何一项守卫不成立都不得返回增强,且三类结论
    /// 必须恰好覆盖全部轮次。纯布尔决策与生产 `run_prepared` 共用同一函数。
    #[test]
    fn one_hundred_thousand_deterministic_interleavings_keep_the_final_gate_total() {
        let mut enhanced = 0u64;
        let mut base = 0u64;
        let mut abandoned = 0u64;
        for round in 0..100_000u64 {
            let bits = mix64(round ^ 0x9E37_79B9_7F4A_7C15);
            let gate = PreparedGate {
                cancelled: bits & 1 != 0,
                deadline_expired: bits & 2 != 0,
                session_ok: bits & 4 != 0,
                visible_gen_ok: bits & 8 != 0,
                slot_pending: bits & 16 != 0,
                input_gen_ok: bits & 32 != 0,
                enhanced_ready: bits & 64 != 0,
            };
            let all_ok =
                gate.session_ok && gate.visible_gen_ok && gate.slot_pending && gate.input_gen_ok;
            match prepared_gate(gate) {
                PreparedGateAction::Enhanced => {
                    assert!(
                        gate.enhanced_ready && !gate.cancelled && !gate.deadline_expired && all_ok,
                        "round {round}: 只有全部守卫成立才允许增强"
                    );
                    enhanced += 1;
                }
                PreparedGateAction::Base(reason) => {
                    assert!(all_ok, "round {round}: 身份失效不得改封基础页");
                    assert!(
                        !gate.enhanced_ready || gate.cancelled || gate.deadline_expired,
                        "round {round}: 基础页原因必须是没草案/取消/越线"
                    );
                    assert!(matches!(
                        reason,
                        SealFallback::NoDraft
                            | SealFallback::Cancelled
                            | SealFallback::DeadlineCrossed
                    ));
                    base += 1;
                }
                PreparedGateAction::Abandon(reason) => {
                    assert!(!all_ok, "round {round}: 全部成立时不得丢弃");
                    assert!(matches!(
                        reason,
                        SealFallback::SlotNotPending | SealFallback::Drift(_)
                    ));
                    abandoned += 1;
                }
            }
        }
        assert_eq!(enhanced + base + abandoned, 100_000);
        assert!(enhanced > 0 && base > 0 && abandoned > 0);
    }

    /// 1000 次草案 panic:捕获后必须报告引擎仍未半改,不得留下任何
    /// `partial_writes`。每次走的就是 `run_prepared` 使用的 panic 边界。
    #[test]
    fn a_thousand_draft_panics_fail_closed_without_partial_writes() {
        let token = SealContextToken::new(
            SealGenerations::default(),
            Instant::now() + Duration::from_secs(1),
        );
        let mut panics = 0u64;
        for round in 0..1_000u64 {
            let outcome = guarded_draft::<_, _>(
                || -> Result<PreparedPage, DraftAbort> {
                    panic!("注入:草案第 {round} 轮 panic")
                },
                || true,
            );
            match outcome {
                DraftGuard::Panicked { intact } => {
                    assert!(intact, "round {round}: 引擎必须逐位不变");
                    panics += 1;
                }
                _ => panic!("round {round}: 注入的 panic 必须被捕获"),
            }
        }
        assert_eq!(panics, 1_000);
        assert!(token.deadline() > Instant::now());
        assert!(prepared_audit().is_clean(), "{:?}", prepared_audit());
    }

    /// 200 个真实线程争用同一事务槽:增强与基础同时抢,恰好一个终态。
    #[test]
    fn two_hundred_real_threads_race_the_only_terminal_state() {
        let registry = TransactionRegistry::new();
        let mut completed = 0u64;
        for round in 1..=100u64 {
            let key = test_key(round, round, 1);
            assert!(registry.begin(key).accepted());
            let guard = registry.pending_guard(key).expect("本轮守卫");
            let barrier = Barrier::new(2);
            let wins = AtomicU64::new(0);
            std::thread::scope(|scope| {
                let guard = &guard;
                let barrier = &barrier;
                let wins = &wins;
                scope.spawn(move || {
                    barrier.wait();
                    if guard.finish_enhanced() {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                });
                scope.spawn(move || {
                    barrier.wait();
                    if guard.finish_base() {
                        wins.fetch_add(1, Ordering::Relaxed);
                    }
                });
            });
            assert_eq!(wins.load(Ordering::Relaxed), 1, "round {round}");
            completed += 1;
        }
        assert_eq!(completed, 100);
        let audit = registry.audit();
        assert_eq!(audit.sealed_base + audit.sealed_enhanced, 100);
        assert_eq!(audit.duplicate_commit, 0);
        assert_eq!(audit.late_reorder, 0);
        assert_eq!(audit.stale_apply, 0);
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 成功增强正例:评分按时、草案有效、最终门禁全通过,增强页只落地
    /// 一次;随后独立读实际 `Published` 与引擎页身份逐项对照。
    #[test]
    fn a_valid_prepared_batch_installs_enhanced_once_and_matches_published_identity() {
        let state = tiny_state();
        let session = 11;
        let (handle, prepared) = prepared_session(&state, session);
        let token = prepared.token();
        let _clock = FrozenClock::at(Instant::now());
        let calls = Arc::new(AtomicU64::new(0));
        let mut scorer = FavorNie {
            calls: Arc::clone(&calls),
        };
        let run = run_prepared(&state, prepared, Some(&mut scorer));
        assert_eq!(run.verdict, PreparedVerdict::Enhanced, "{run:?}");
        assert!(run.installed && run.enhanced, "{run:?}");
        assert!(run.published_identity_ok, "{run:?}");
        assert!(run.score_on_time && run.scored, "{run:?}");
        assert_eq!(run.rejection, FinishRejection::None);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        let published = state.live_published(session).expect("活增强页");
        assert_eq!(published.view.candidates[0], "尼");
        assert_eq!(published.view.page, 0);
        assert_eq!(published.view.highlight, 0);
        let identity = handle
            .lock()
            .engine
            .current_page_identity()
            .expect("引擎当前页身份");
        assert!(identity.enhanced, "引擎必须真的换到增强页");
        assert_eq!(identity.token, Some(token));
        assert_eq!(
            identity.generations.input_gen,
            token.generations().input_gen
        );
        assert_eq!(
            identity
                .actions
                .iter()
                .map(|action| action.text.clone())
                .collect::<Vec<_>>(),
            published.view.candidates,
            "独立对照动作表与 Published 候选"
        );
        let txn = state.transactions.audit();
        assert!(txn.sealed_enhanced >= 1, "{txn:?}");
        assert_eq!(txn.duplicate_commit, 0);
        assert_eq!(txn.late_reorder, 0);
        assert_eq!(txn.stale_apply, 0);
        let audit = prepared_audit();
        assert!(audit.enhanced >= 1, "{audit:?}");
        assert!(audit.published_ok >= 1, "{audit:?}");
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 没有可取消内核时生产 N=0:不评分、不构草案,只封基础安全页。
    #[test]
    fn no_cancelable_kernel_production_seals_base_only() {
        let state = tiny_state();
        let session = 12;
        let (handle, prepared) = prepared_session(&state, session);
        let token = prepared.token();
        let run = run_prepared(&state, prepared, None);
        assert_eq!(run.verdict, PreparedVerdict::Base(SealFallback::NoDraft));
        assert!(run.installed && !run.enhanced, "{run:?}");
        assert!(!run.scored, "{run:?}");
        assert!(run.published_identity_ok, "{run:?}");
        let identity = handle
            .lock()
            .engine
            .current_page_identity()
            .expect("基础页身份");
        assert!(!identity.enhanced);
        assert_eq!(identity.token, Some(token));
        let snapshot = state
            .ranking_metrics
            .snapshot(state.rerank_sync_metrics.snapshot().timeouts);
        assert!(snapshot.skipped_budget >= 1, "{snapshot:?}");
        assert!(prepared_audit().base >= 1, "{:?}", prepared_audit());
    }

    /// 评分按时交回,但等到最终事务门禁时已越线:增强草案整份丢弃,
    /// 基础页仍合法落地,并如实记 `BaseOverDeadline`,绝不迟增强。
    #[test]
    fn score_on_time_but_the_final_gate_crosses_the_deadline_seals_base() {
        let state = tiny_state();
        let session = 13;
        let (_, prepared) = prepared_session(&state, session);
        let start = Instant::now();
        let deadline = start + Duration::from_secs(30);
        let _hooks = PreparedTestHooks::set(deadline);
        let _clock = FrozenClock::at(start);
        PreparedTestHooks::after_score(move || {
            TEST_NOW.set(Some(deadline + Duration::from_millis(1)));
        });
        let calls = Arc::new(AtomicU64::new(0));
        let mut scorer = FavorNie {
            calls: Arc::clone(&calls),
        };
        let run = run_prepared(&state, prepared, Some(&mut scorer));
        assert_eq!(
            run.verdict,
            PreparedVerdict::BaseOverDeadline(SealFallback::DeadlineCrossed),
            "{run:?}"
        );
        assert!(run.installed && !run.enhanced, "{run:?}");
        assert!(run.scored && run.score_on_time, "{run:?}");
        assert!(run.final_over_deadline, "{run:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(run.rejection, FinishRejection::None);
        let audit = prepared_audit();
        assert!(audit.base_over_deadline >= 1, "{audit:?}");
        assert_eq!(audit.late_enhanced, 0, "{audit:?}");
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// 排队之前已取消:评分内核一次都不调用,只封仍合法的基础页。
    #[test]
    fn a_cancelled_request_never_reaches_the_scorer() {
        let state = tiny_state();
        let session = 19;
        let (_, prepared) = prepared_session(&state, session);
        let _clock = FrozenClock::at(Instant::now());
        prepared.cancel().cancel();
        let calls = Arc::new(AtomicU64::new(0));
        let mut scorer = FavorNie {
            calls: Arc::clone(&calls),
        };
        let run = run_prepared(&state, prepared, Some(&mut scorer));
        assert_eq!(run.verdict, PreparedVerdict::Base(SealFallback::Cancelled));
        assert!(run.installed && !run.enhanced, "{run:?}");
        assert!(!run.scored, "{run:?}");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(prepared_audit().cancelled >= 1, "{:?}", prepared_audit());
    }

    /// 取消贯穿锁外等待:评分阻塞期间被取消,回包再合法也不得构造/发布
    /// 增强,只封仍合法的基础页。
    #[test]
    fn cancel_during_the_lock_free_wait_never_installs_enhanced() {
        let state = tiny_state();
        let session = 14;
        let (_, prepared) = prepared_session(&state, session);
        let _clock = FrozenClock::at(Instant::now());
        let cancel = prepared.cancel().clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut scorer = BlockingScorer {
            entered: entered_tx,
            release: release_rx,
        };
        let canceller = std::thread::spawn(move || {
            entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("评分必须真的进入等待");
            cancel.cancel();
            release_tx.send(()).unwrap();
        });
        let run = run_prepared(&state, prepared, Some(&mut scorer));
        canceller.join().unwrap();
        assert_eq!(run.verdict, PreparedVerdict::Base(SealFallback::Cancelled));
        assert!(run.installed && !run.enhanced, "{run:?}");
        assert_eq!(run.rejection, FinishRejection::None);
        assert!(prepared_audit().cancelled >= 1, "{:?}", prepared_audit());
        assert_eq!(prepared_audit().late_enhanced, 0);
    }

    /// 事务槽被新键替换:最终门禁看到 Pending 已不再属于本键,一个字节
    /// 都不落地,`Published` 与引擎页保持原样。
    #[test]
    fn a_replaced_transaction_slot_rejects_the_prepared_page_without_installing() {
        let state = tiny_state();
        let session = 15;
        let (_, prepared) = prepared_session(&state, session);
        let token = prepared.token();
        let baseline = state
            .live_published(session)
            .expect("按键后的活页")
            .view
            .candidates
            .clone();
        assert!(state.transactions.cancel_session(
            session,
            token.generations().incarnation,
            CancelReason::NewKey
        ));
        let calls = Arc::new(AtomicU64::new(0));
        let mut scorer = FavorNie {
            calls: Arc::clone(&calls),
        };
        let run = run_prepared(&state, prepared, Some(&mut scorer));
        assert!(!run.installed, "{run:?}");
        assert_eq!(run.rejection, FinishRejection::SlotNotPending);
        assert_eq!(
            state
                .live_published(session)
                .expect("旧页仍在")
                .view
                .candidates,
            baseline,
            "槽已换主时不得换任何页"
        );
        assert!(
            prepared_audit().rejected_slot >= 1,
            "{:?}",
            prepared_audit()
        );
        assert!(prepared_audit().is_clean(), "{:?}", prepared_audit());
    }

    /// 共享可见代漂移:旧 `prepare` 的页必须被 `finish` 拒绝,读结果同时为 0。
    #[test]
    fn a_visibility_generation_drift_discards_the_prepared_page() {
        let state = tiny_state();
        let session = 16;
        let (_, prepared) = prepared_session(&state, session);
        let before = prepared.visible_gen();
        let after = revoke_once(&state, 1);
        assert!(after > before);
        let run = run_prepared(&state, prepared, None);
        assert!(!run.installed, "{run:?}");
        assert_eq!(run.rejection, FinishRejection::VisibleGen);
        assert!(state.active_published().is_none(), "旧页读取必须为 0");
        assert!(
            prepared_audit().rejected_visible_gen >= 1,
            "{:?}",
            prepared_audit()
        );
        assert!(prepared_audit().is_clean(), "{:?}", prepared_audit());
    }

    /// 评分内核 panic:捕获后不构草案,只封基础页,引擎不得半改。
    #[test]
    fn a_panicking_scorer_leaves_the_engine_on_the_base_page() {
        let state = tiny_state();
        let session = 17;
        let (handle, prepared) = prepared_session(&state, session);
        let token = prepared.token();
        let mut scorer = PanicScorer;
        let run = run_prepared(&state, prepared, Some(&mut scorer));
        assert_eq!(
            run.verdict,
            PreparedVerdict::Base(SealFallback::DraftPanicked)
        );
        assert!(run.installed && !run.enhanced, "{run:?}");
        let identity = handle
            .lock()
            .engine
            .current_page_identity()
            .expect("基础页身份");
        assert!(!identity.enhanced);
        assert_eq!(identity.token, Some(token));
        let audit = prepared_audit();
        assert!(audit.panics >= 1, "{audit:?}");
        assert_eq!(audit.partial_writes, 0, "{audit:?}");
        assert!(audit.is_clean(), "{audit:?}");
    }

    /// H0:入口测试装置默认完全不存在;开启记录后接管的口径与生产 None 逐项相同。
    ///
    /// 这条用例守住两件事:没有装置时 `entry_test_seam` 必须把令牌原样交回
    /// 生产那一行;有装置时它用的仍是同一个 `run_prepared`、同一份结论码。
    #[test]
    fn the_entry_seam_stays_out_of_the_way_until_a_test_installs_it() {
        let state = tiny_state();
        let session = 20;
        let (handle, prepared) = prepared_session(&state, session);
        clear_entry_runs();
        let bound = prepared.token().generations().session_id;
        assert_eq!(bound, session);
        // 没有装置:必须把令牌原样交回生产那一行。
        let prepared = match entry_test_seam(&state, &handle, prepared) {
            Err(prepared) => prepared,
            Ok(run) => panic!("未安装装置时不得接管入口: {run:?}"),
        };
        assert!(entry_runs().is_empty(), "{:?}", entry_runs());
        // 只开记录:接管,但评分口径仍是生产 None。
        start_entry_recording();
        let run = entry_test_seam(&state, &handle, prepared)
            .ok()
            .expect("记录模式必须接管入口");
        stop_entry_recording();
        let runs = entry_runs();
        clear_entry_runs();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(
            run.verdict,
            PreparedVerdict::Base(SealFallback::NoDraft),
            "{run:?}"
        );
        let record = &runs[0];
        assert_eq!(record.session, session);
        assert_eq!(record.verdict, "base", "{record:?}");
        assert_eq!(record.rejection, "none", "{record:?}");
        assert!(
            record.installed && !record.enhanced && !record.scored,
            "{record:?}"
        );
        assert!(
            record.published_identity_ok && record.engine_live,
            "{record:?}"
        );
        assert!(record.engine_token_matches, "{record:?}");
        assert!(!record.engine_enhanced, "{record:?}");
        assert_eq!(record.engine_candidates, record.published_candidates);
        assert_eq!(
            record.readable_candidates.as_deref(),
            Some(record.published_candidates.as_slice()),
            "{record:?}"
        );
        assert!(record.retired_len > 0, "{record:?}");
        assert!(prepared_audit().is_clean(), "{:?}", prepared_audit());
        let txn = state.transactions.audit();
        assert_eq!(txn.sealed_enhanced, 0, "{txn:?}");
        assert!(txn.is_clean(), "{txn:?}");
    }

    /// 同一帧的两份 `prepare` 不能双封:第一份落地后,第二份在会话
    /// 发布序号/事务槽两处被拒,只允许一个终态。
    #[test]
    fn two_prepared_handles_cannot_double_seal_the_same_frame() {
        let state = tiny_state();
        let session = 18;
        let (handle, first) = prepared_session(&state, session);
        let instance = handle.lock().incarnation;
        let second = handle
            .prepare(&state, instance, CapabilitySet::BASIC_INPUT)
            .expect("同一帧第二份 prepare");
        let mut first_scorer = FavorNie {
            calls: Arc::new(AtomicU64::new(0)),
        };
        let first_run = run_prepared(&state, first, Some(&mut first_scorer));
        let mut second_scorer = FavorNie {
            calls: Arc::new(AtomicU64::new(0)),
        };
        let second_run = run_prepared(&state, second, Some(&mut second_scorer));
        assert!(first_run.installed && first_run.enhanced, "{first_run:?}");
        assert!(!second_run.installed, "{second_run:?}");
        assert!(
            matches!(second_run.verdict, PreparedVerdict::Rejected(_)),
            "{second_run:?}"
        );
        let txn = state.transactions.audit();
        assert_eq!(txn.duplicate_commit, 0);
        assert!(txn.is_clean(), "{txn:?}");
        let audit = prepared_audit();
        assert_eq!(audit.double_seal, 0, "{audit:?}");
        assert!(audit.is_clean(), "{audit:?}");
    }
}

#[cfg(test)]
mod scheduling_tests {
    use super::*;

    #[test]
    fn replacing_a_pending_reply_disconnects_the_waiter() {
        let (tx, _jobs) = latest_channel();
        let (first, waiting) = mpsc::channel::<()>();
        assert!(tx.submit(first));
        assert!(tx.submit(mpsc::channel().0));
        assert_eq!(waiting.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(tx.replaced(), 1);
    }

    #[test]
    fn a_busy_worker_does_not_extend_the_callers_deadline() {
        let (tx, jobs) = latest_channel();
        let (result, reply) = mpsc::channel::<()>();
        let (release, held) = mpsc::channel();
        let (started, running) = mpsc::channel();
        assert!(tx.submit(result));
        let worker = std::thread::spawn(move || {
            let result = jobs.recv(None).unwrap().unwrap();
            started.send(()).unwrap();
            held.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(result.send(()).is_err());
        });
        running.recv_timeout(Duration::from_secs(2)).unwrap();

        let start = Instant::now();
        let reply_result = recv_deadline(&reply, start + Duration::from_millis(12));
        let elapsed = start.elapsed();
        drop(reply);
        release.send(()).unwrap();
        worker.join().unwrap();

        assert_eq!(reply_result, Err(mpsc::RecvTimeoutError::Timeout));
        assert!(elapsed < Duration::from_millis(250), "elapsed: {elapsed:?}");
    }

    #[test]
    fn a_burst_replaces_the_pending_job_while_the_worker_is_busy() {
        let (tx, jobs) = latest_channel();
        let (taken, first) = mpsc::channel();
        let (release, held) = mpsc::channel();
        assert!(tx.submit(0));
        let worker = std::thread::spawn(move || {
            taken.send(*jobs.recv(None).unwrap().unwrap()).unwrap();
            held.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(*jobs.recv(None).unwrap().unwrap(), 128);
            assert_eq!(jobs.clear_generation(), 1);
            assert_eq!(
                jobs.recv(Some(Duration::ZERO)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
        });
        assert_eq!(first.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
        tx.clear_history();
        for job in 1..=128 {
            assert!(tx.submit(job));
        }
        release.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn a_queued_result_cannot_win_after_the_deadline() {
        let (result, reply) = mpsc::channel();
        result.send(()).unwrap();
        assert_eq!(
            recv_deadline(&reply, Instant::now()),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }
}
