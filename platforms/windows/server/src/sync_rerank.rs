//! 候选发布前的决策。推理线程只计算结果,由持有会话锁的请求应用结果并发布。

use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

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
        if self.slot.replace(Some(Box::new(job))).is_some() {
            self.replaced.fetch_add(1, Ordering::Relaxed);
        }
        self.notify()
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
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(windows)]
use std::sync::OnceLock;

#[cfg(windows)]
use lueying_ranking::admission::{
    CancelReason, CommitOutcome, CostBudgetConfig, DeadlineResolution, DeadlineSource, SealKind,
    TransactionAudit, TransactionKey, TransactionPhase, TransactionRegistry,
    admit_candidates_until, budget_for_cost_remaining_us, resolve_sync_deadline_ms,
};
#[cfg(windows)]
use lueying_ranking::{ModelCapabilities, ScoreBatch, ScoreCandidate, ScoreRequest};
#[cfg(windows)]
use lueying_rerank::{LatencyMetrics, Model, NeuralScorer, Rerank};
#[cfg(windows)]
use lueying_server::session_instance::{Gate, Lease, Live, freezes_reordering};

#[cfg(windows)]
use crate::imp::{Session, State};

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
}

/// 重连/下线后丢弃会话事务槽;旧包再也命中不了新实例。
#[cfg(windows)]
pub(crate) fn forget_transactions(session: u64) {
    transactions().forget_session(session);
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

/// 没有启动评分时把当前帧封为基础页;任何迟到增强包从此再无落点。
#[cfg(windows)]
fn seal_base_page(
    state: &State,
    session: &Session,
    session_id: u64,
    request_seq: u64,
) -> TransactionKey {
    let key = transaction_key(
        state,
        session,
        session_id,
        request_seq,
        session.engine.revision(),
        session.engine.revision(),
        0,
    );
    let registry = transactions();
    let _ = registry.begin(key);
    let _ = registry.seal(key, SealKind::Base);
    key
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
    /// 本帧的完整事务键;回包前后都据此核对是否仍是当前 Pending。
    key: TransactionKey,
    deadline: Instant,
    /// 准入之后的纯评分请求。
    request: ScoreRequest,
    /// 原子地回传带身份的评分批次;帧在这个通道之外。
    result: mpsc::Sender<ScoreBatch>,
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
    let metrics = &state.ranking_metrics;
    metrics.request();
    let registry = transactions();
    // 新键/新请求先把上一笔 Pending 原子撤销,不等旧结果排队。
    registry.cancel_session(session, s.incarnation, CancelReason::NewKey);
    if s.private {
        metrics.skipped_private();
        return;
    }
    // 只有用户已经开始翻页/移动高亮或展开网格时才整帧冻结。置顶/快捷首位
    // 不在冻结条件里:它们只保护展示位置,竞争候选仍要参与模型评分。
    if freezes_reordering(s.expanded, s.engine.page(), s.engine.highlight()) {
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
        seal_base_page(state, s, session, request_seq);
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
    // 造帧也花时间:提交前按真正剩余时间重算一次预算。
    let Some(budget) = budget_for_cost_remaining_us(request_budget.remaining_us(), &cost_cfg)
    else {
        let _ = registry.seal(key, SealKind::Base);
        metrics.skipped_budget();
        state.rerank_sync_metrics.record_timeout();
        return;
    };
    // 5B.3 准入:看的是发布前的完整池;展示预算不参与筛谁值得评分。
    // 取消检查在批/档边界进行:超时或新键到来时不再展开更深的桶。
    let plan = admit_candidates_until(&frame.pool, &frame.base_scores, &budget, || {
        !registry.is_current(key)
            || request_budget.expired()
            || request_budget.remaining_us() < cost_cfg.minimum_viable_us()
    });
    if plan.is_empty() {
        let _ = registry.seal(key, SealKind::Base);
        return;
    }
    if plan.is_cancelled() {
        let _ = registry.seal(key, SealKind::Base);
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
        let _ = registry.seal(key, SealKind::Base);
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
    // 窗口执行 apply_score_batch 而不穿透 12ms 截止线。
    let score_deadline = request_budget.score_deadline(&cost_cfg);
    let replaced = tx.replaced();
    let submitted = tx.submit(Job {
        lease,
        domain: s.neural_memory.as_ref().and_then(SessionMemory::domain),
        key,
        deadline: score_deadline,
        request,
        result,
    });
    metrics.queue_replaced(tx.replaced().saturating_sub(replaced));
    if !submitted {
        let _ = registry.seal(key, SealKind::Base);
        return;
    }
    metrics.submitted();
    // 帧始终留在请求线程:评分通道只带纯请求,回包只带纯批次。
    match recv_deadline(&rx, score_deadline) {
        Ok(batch) => {
            metrics.completed();
            // 唯一一次提交点:门禁核对会话/作用域/锚点,引擎核对帧版本;
            // 事务槽再原子核对完整键与未封口状态。任一项不符都不落地,
            // 且一旦回退到基础页,迟到增强包也不能再改写。
            let outcome = registry.commit_with(key, SealKind::Enhanced, || {
                gate.applies(Live {
                    session,
                    incarnation: s.incarnation,
                    expanded: s.expanded,
                    context_seq: s.context_seq,
                    context_epoch: s.context_epoch,
                    anchor_revision: s.anchor_revision,
                    engine: &s.engine,
                }) && frame.accepts_batch(&batch)
                    && s.engine
                        .apply_score_batch(frame, Some(&batch), &state.rank_fusion)
            });
            match outcome {
                CommitOutcome::Committed => metrics.applied(),
                CommitOutcome::FellBackToBase
                | CommitOutcome::RejectedLate
                | CommitOutcome::RejectedStale
                | CommitOutcome::RejectedDuplicate => metrics.stale_result(),
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = registry.seal(key, SealKind::Base);
            state.rerank_sync_metrics.record_timeout();
        }
        _ => {
            let _ = registry.seal(key, SealKind::Base);
        }
    }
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
                let run = || {
                    worker.discard_revoked();
                    if let Some(events) = cache_rx.as_mut() {
                        // Jobs can be replaced; confirmations and withdrawals must stay ordered.
                        for event in events.try_iter().take(memory::QUEUE_CAPACITY) {
                            worker.memory_event(event);
                        }
                        worker.discard_revoked();
                    }
                    let job = job.filter(|job| {
                        Instant::now() < job.deadline
                            && transactions().is_current(job.key)
                            && job.domain.as_ref().is_none_or(|domain| domain.live())
                    })?;
                    let scorer = worker.scorer(job.lease, job.domain.as_ref());
                    let started = Instant::now();
                    let batch = scorer.score_request(&job.request);
                    worker.metrics.record(started.elapsed());
                    // 推理期间可能换了键/超时:旧结果不再属于当前 Pending,
                    // 连同同一帧的重复回包一起丢弃。
                    if Instant::now() >= job.deadline
                        || !transactions().is_current(job.key)
                        || job.domain.as_ref().is_some_and(|domain| !domain.live())
                    {
                        return None;
                    }
                    Some((job, batch))
                };
                match catch_unwind(AssertUnwindSafe(|| match &pool {
                    Ok(pool) => pool.install(run),
                    Err(_) => run(),
                })) {
                    Ok(Some((job, batch)))
                        if Instant::now() < job.deadline
                            && transactions().is_current(job.key)
                            && job.domain.as_ref().is_none_or(|domain| domain.live()) =>
                    {
                        let _ = job.result.send(batch);
                    }
                    Err(_) => {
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
    use std::sync::Mutex;
    use std::sync::atomic::Ordering;

    use lueying_dict::Dictionary;
    use lueying_protocol::{KeyMsg, Request};
    use lueying_ranking::{CompletionStatus, FrameIdentity, ModelEvidence};

    use super::*;
    use crate::imp::{request::dispatch, visual_state};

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
    fn score_request_batch_and_apply_close_the_only_ranking_loop() {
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
            assert_eq!(reply.candidates[0], "尼");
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
            assert!(snapshot.applied >= 1, "{snapshot:?}");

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
            assert_eq!(key(KeyMsg::Space).commits, ["尼"]);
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

    /// 身份不符的批次只能作废:同一份证据换成本帧身份就必须生效。
    #[test]
    fn a_stale_frame_identity_batch_never_pollutes_the_next_request() {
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
        // 「尼」最强、「你」最差的左文证据;只有帧身份对得上才会被接受。
        let favor_nie = |request: &ScoreRequest, identity: FrameIdentity| {
            let scores = request
                .candidates
                .iter()
                .map(|candidate| {
                    let left = if candidate.text == "尼" { 4.0 } else { -4.0 };
                    (candidate.id, ModelEvidence::left_context(left, 1, 1.0))
                })
                .collect();
            ScoreBatch {
                frame_identity: identity,
                model_revision: RANK_MODEL_REVISION,
                scores,
                completion_status: CompletionStatus::Complete,
            }
        };
        // 后台线程在回包之前登记本批身份,主线程读到的因此一定是这一批。
        let identities = Mutex::new(Vec::new());

        std::thread::scope(|scope| {
            let _clock = FrozenClock::at(Instant::now());
            let (ready, worker_ready) = mpsc::channel();
            let identities = &identities;
            let worker = scope.spawn(move || {
                ready.send(()).unwrap();
                let first = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                let stale = first.request.frame_identity;
                identities.lock().unwrap().push(stale);
                first
                    .result
                    .send(ScoreBatch {
                        frame_identity: stale,
                        ..ScoreBatch::default()
                    })
                    .ok()
                    .unwrap();

                // 第二次请求:「尼」的最强证据,但身份是上一帧的 → 整批作废。
                let second = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                assert_eq!(second.request.input_raw, "ni");
                assert_ne!(second.request.frame_identity, stale);
                identities
                    .lock()
                    .unwrap()
                    .push(second.request.frame_identity);
                second
                    .result
                    .send(favor_nie(&second.request, stale))
                    .ok()
                    .unwrap();

                // 回到同一输入再来一次:身份对得上时同一份证据必须落地。
                let third = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                assert_eq!(third.request.input_raw, "n");
                third
                    .result
                    .send(ScoreBatch {
                        frame_identity: third.request.frame_identity,
                        ..ScoreBatch::default()
                    })
                    .ok()
                    .unwrap();
                let fourth = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                assert_eq!(fourth.request.input_raw, "ni");
                assert_ne!(fourth.request.frame_identity, stale);
                identities
                    .lock()
                    .unwrap()
                    .push(fourth.request.frame_identity);
                fourth
                    .result
                    .send(favor_nie(&fourth.request, fourth.request.frame_identity))
                    .ok()
                    .unwrap();
            });

            worker_ready.recv_timeout(Duration::from_secs(2)).unwrap();
            key(KeyMsg::Letter('n'));
            let stale_reply = key(KeyMsg::Letter('i'));
            // 错误身份的回包没有换掉任何候选:仍是基础路径的「你」第一。
            assert_eq!(stale_reply.candidates[0], "你");
            assert_eq!(
                state.active_published().unwrap().view.candidates,
                stale_reply.candidates
            );
            // 引擎帧身份属于第二次请求,与作废的那一帧不同。
            let stale_identity = identities.lock().unwrap()[0];
            let second_identity = identities.lock().unwrap()[1];
            assert_ne!(second_identity, stale_identity);
            assert_eq!(
                engine_frame_identity(&state, session),
                Some(second_identity),
                "错误批次不能把引擎帧身份带走"
            );
            // 同一份证据换成本帧身份:立刻生效,证明上面不是「证据不够」。
            key(KeyMsg::Backspace);
            let fresh_reply = key(KeyMsg::Letter('i'));
            assert_eq!(fresh_reply.candidates[0], "尼");
            worker.join().unwrap();
            assert_eq!(
                engine_frame_identity(&state, session),
                Some(identities.lock().unwrap()[2]),
                "生效批次的身份必须就是引擎帧身份"
            );
            assert_eq!(key(KeyMsg::Space).commits, ["尼"]);
        });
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
}

#[cfg(test)]
mod scheduling_tests {
    use super::*;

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
