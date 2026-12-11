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
            #[cfg(windows)]
            cache: None,
        },
        LatestReceiver { slot, wake: rx },
    )
}

impl<T> LatestSender<T> {
    fn submit(&self, job: T) -> bool {
        self.slot.replace(Some(Box::new(job)));
        self.notify()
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
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(mpsc::RecvTimeoutError::Timeout);
    }
    let result = rx.recv_timeout(remaining);
    if Instant::now() >= deadline {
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
use lueying_core::session;
#[cfg(windows)]
use lueying_rerank::decision::DecisionHead;
#[cfg(windows)]
use lueying_rerank::{LatencyMetrics, Model, Rerank, UNIFIED_MONDRIAN_DEFAULT, UnifiedDecision};
#[cfg(windows)]
use lueying_server::session_instance::{Gate, Lease, Live};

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

#[cfg(windows)]
const SYNC_RERANK_DEADLINE: Duration = Duration::from_millis(12);
#[cfg(windows)]
static TIMEOUT: OnceLock<Duration> = OnceLock::new();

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
        REQUEST_START.set(Some(Instant::now()));
    }
    RequestStart(previous)
}

#[cfg(windows)]
impl Drop for RequestStart {
    fn drop(&mut self) {
        REQUEST_START.set(self.0);
    }
}

#[cfg(windows)]
fn timeout() -> Duration {
    *TIMEOUT.get_or_init(|| {
        std::env::var("LUEYING_SYNC_RERANK_DEADLINE_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .map(Duration::from_millis)
            .unwrap_or(SYNC_RERANK_DEADLINE)
    })
}

#[cfg(windows)]
pub(crate) struct Job {
    lease: Lease,
    domain: Option<Arc<memory::Domain>>,
    deadline: Instant,
    snapshot: session::Snapshot,
    result: mpsc::Sender<UnifiedDecision>,
}

/// 每个推理线程最多保留一个会话的历史和一份工作区,不是每个宿主线程各留一份。
#[cfg(windows)]
struct Worker<'a> {
    model: Model,
    metrics: &'a Arc<LatencyMetrics>,
    cached: Option<(Lease, Rerank)>,
    domain: Option<Arc<memory::Domain>>,
    last_used: Option<Instant>,
}

#[cfg(windows)]
impl<'a> Worker<'a> {
    fn new(model: Model, metrics: &'a Arc<LatencyMetrics>) -> Self {
        Self {
            model,
            metrics,
            cached: None,
            domain: None,
            last_used: None,
        }
    }

    fn rerank(&mut self, session: Lease, domain: Option<&Arc<memory::Domain>>) -> &mut Rerank {
        let (owner, rerank) = self.cached.get_or_insert_with(|| {
            (
                session,
                Rerank::with_metrics(&self.model, Arc::clone(self.metrics)),
            )
        });
        let same_domain = match (&self.domain, domain) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if *owner != session || !same_domain {
            rerank.clear_history();
            *owner = session;
            self.domain = domain.cloned();
        }
        self.last_used = Some(Instant::now());
        rerank
    }

    fn discard_revoked(&mut self) {
        if self.domain.as_ref().is_some_and(|domain| !domain.live()) {
            if let Some((_, rerank)) = &mut self.cached {
                rerank.clear_history();
                rerank.set_neural_cache_enabled(false);
            }
            self.domain = None;
        }
    }

    fn memory_event(&mut self, message: memory::Message) {
        if !message.domain.live() {
            return;
        }
        match message.event {
            memory::MemoryEvent::Record(id, commit, now) => {
                let rerank = self.rerank(message.lease, Some(&message.domain));
                rerank.set_neural_cache_enabled(true);
                commit.record(rerank, id, now);
            }
            memory::MemoryEvent::Withdraw(id) => {
                if self
                    .domain
                    .as_ref()
                    .is_some_and(|domain| Arc::ptr_eq(domain, &message.domain))
                    && let Some((_, rerank)) = &mut self.cached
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
        if let Some((_, rerank)) = &mut self.cached
            && rerank.has_neural_memory()
        {
            rerank.release_inference_workspace();
        } else {
            self.cached = None;
            self.domain = None;
        }
        // 工作区在本线程分配和释放;空闲时再归还空闲页,不碰按键线程。
        unsafe { libmimalloc_sys::mi_collect(true) };
        None
    }
}

/// 候选重算后、构造应答前调用。会话在等待时仍由当前请求独占。
#[cfg(windows)]
pub(crate) fn apply(state: &State, session: u64, s: &mut Session) {
    let started = REQUEST_START.get().unwrap_or_else(Instant::now);
    let Some(tx) = state.sync_tx.as_ref() else {
        return;
    };
    if s.private
        || s.expanded
        || s.engine.page() != 0
        || s.engine.highlight() != 0
        || session::pinned_candidates(&s.engine)
        || s.engine.composition().is_none()
    {
        return;
    }
    let deadline = started
        .checked_add(timeout())
        .unwrap_or(started + SYNC_RERANK_DEADLINE);
    if Instant::now() >= deadline {
        state.rerank_sync_metrics.record_timeout();
        return;
    }
    let Some(snapshot) = session::snapshot(&s.engine) else {
        return;
    };
    let lease = Lease::new(session, s.incarnation);
    let gate = Gate::new(lease, s.context_seq, snapshot.revision);
    let (result, rx) = mpsc::channel();
    if Instant::now() >= deadline {
        state.rerank_sync_metrics.record_timeout();
        return;
    }
    if !tx.submit(Job {
        lease,
        domain: s.neural_memory.as_ref().and_then(SessionMemory::domain),
        deadline,
        snapshot,
        result,
    }) {
        return;
    }
    match recv_deadline(&rx, deadline) {
        Ok(decision)
            if gate.applies(Live {
                session,
                incarnation: s.incarnation,
                expanded: s.expanded,
                context_seq: s.context_seq,
                engine: &s.engine,
            }) =>
        {
            s.engine
                .apply_unified_decision(&decision.order, &decision.pruned, decision.promote);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => state.rerank_sync_metrics.record_timeout(),
        _ => {}
    }
}

#[cfg(windows)]
pub(crate) fn spawn(
    model: Model,
    head: Option<Arc<DecisionHead>>,
    metrics: Arc<LatencyMetrics>,
) -> LatestSender<Job> {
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
                    if let Some((_, rerank)) = &mut worker.cached {
                        rerank.clear_history();
                    }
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
                            && job.domain.as_ref().is_none_or(|domain| domain.live())
                    })?;
                    let rerank = worker.rerank(job.lease, job.domain.as_ref());
                    let decide = |rerank: &mut Rerank| {
                        session::decide_unified(
                            rerank,
                            head.as_deref(),
                            &job.snapshot,
                            UNIFIED_MONDRIAN_DEFAULT,
                        )
                    };
                    let decision = if job.domain.is_some() && rerank.has_neural_memory() {
                        rerank
                            .with_neural_query_key(memory::normalize_key(&job.snapshot.raw), decide)
                    } else {
                        decide(rerank)
                    };
                    Some((job, decision))
                };
                match catch_unwind(AssertUnwindSafe(|| match &pool {
                    Ok(pool) => pool.install(run),
                    Err(_) => run(),
                })) {
                    Ok(Some((job, decision)))
                        if Instant::now() < job.deadline
                            && job.domain.as_ref().is_none_or(|domain| domain.live()) =>
                    {
                        let _ = job.result.send(decision);
                    }
                    Err(_) => {
                        worker.cached = None;
                        worker.domain = None;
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
    use std::sync::atomic::Ordering;

    use lueying_dict::Dictionary;
    use lueying_protocol::{KeyMsg, Request};

    use super::*;
    use crate::imp::{request::dispatch, visual_state};

    #[test]
    fn key_publishes_only_the_decision_and_space_picks_it() {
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

        std::thread::scope(|scope| {
            let published = &state;
            let worker = scope.spawn(move || {
                let first = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                assert_eq!(first.snapshot.raw, "n");
                first.result.send(UnifiedDecision::default()).ok().unwrap();

                let second = jobs.recv(Some(Duration::from_secs(2))).unwrap().unwrap();
                assert_eq!(second.snapshot.raw, "ni");
                assert_eq!(published.active_published().unwrap().view.raw, "n");
                assert_eq!(second.snapshot.texts[0], "你");
                let promote = second.snapshot.texts.iter().position(|text| text == "尼");
                assert!(promote.is_some());
                second
                    .result
                    .send(UnifiedDecision {
                        promote,
                        ..UnifiedDecision::default()
                    })
                    .ok()
                    .unwrap();
            });

            key(KeyMsg::Letter('n'));
            let previous_version = state.version.load(Ordering::Acquire);
            let reply = key(KeyMsg::Letter('i'));
            worker.join().unwrap();
            assert_eq!(state.version.load(Ordering::Acquire), previous_version + 1);
            assert_eq!(reply.candidates[0], "尼");
            assert_eq!(
                state.active_published().unwrap().view.candidates,
                reply.candidates
            );

            dispatch(
                &state,
                Request::Context {
                    session,
                    text: "这是".into(),
                    private: false,
                    fallback: false,
                    hwnd: 0,
                    epoch: 0,
                },
            );
            assert_eq!(state.version.load(Ordering::Acquire), previous_version + 1);
            assert_eq!(key(KeyMsg::Space).commits, ["尼"]);
        });
    }

    #[test]
    fn expired_request_publishes_engine_candidates_and_counts_the_timeout() {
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
        let budget = timeout();
        let expired = Instant::now()
            .checked_sub(budget)
            .unwrap_or_else(|| Instant::now() - SYNC_RERANK_DEADLINE);
        let _started = RequestStart(REQUEST_START.replace(Some(expired)));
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
