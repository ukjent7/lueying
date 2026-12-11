//! 候选发布前的决策。推理线程只计算结果,由持有会话锁的请求应用结果并发布。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use lueying_core::session;
use lueying_rerank::decision::DecisionHead;
use lueying_rerank::{LatencyMetrics, Model, Rerank, UNIFIED_MONDRIAN_DEFAULT, UnifiedDecision};
use lueying_server::session_instance::{Gate, Lease, Live};

use crate::imp::{Session, State};

pub(super) struct Job {
    lease: Lease,
    snapshot: session::Snapshot,
    result: mpsc::Sender<UnifiedDecision>,
}

/// 每个推理线程最多保留一个会话的历史和一份工作区,不是每个宿主线程各留一份。
struct Worker<'a> {
    model: Model,
    metrics: &'a Arc<LatencyMetrics>,
    cached: Option<(u64, Rerank)>,
    last_used: Instant,
}

impl<'a> Worker<'a> {
    fn new(model: Model, metrics: &'a Arc<LatencyMetrics>) -> Self {
        Self {
            model,
            metrics,
            cached: None,
            last_used: Instant::now(),
        }
    }

    fn rerank(&mut self, session: u64) -> &mut Rerank {
        let (owner, rerank) = self.cached.get_or_insert_with(|| {
            (
                session,
                Rerank::with_metrics(&self.model, Arc::clone(self.metrics)),
            )
        });
        if *owner != session {
            rerank.clear_history();
            *owner = session;
        }
        self.last_used = Instant::now();
        rerank
    }

    fn idle_wait(&mut self) -> Option<Duration> {
        self.cached.as_ref()?;
        if let Some(wait) = Duration::from_secs(5).checked_sub(self.last_used.elapsed()) {
            return Some(wait);
        }
        self.cached = None;
        // 工作区在本线程分配和释放;空闲时再归还空闲页,不碰按键线程。
        unsafe { libmimalloc_sys::mi_collect(true) };
        None
    }
}

/// 候选重算后、构造应答前调用。会话在等待时仍由当前请求独占。
pub(super) fn apply(state: &State, session: u64, s: &mut Session) {
    let Some(tx) = state.sync_tx.as_ref() else {
        return;
    };
    if s.expanded
        || s.engine.page() != 0
        || s.engine.highlight() != 0
        || session::pinned_candidates(&s.engine)
    {
        return;
    }
    let Some(snapshot) = session::snapshot(&s.engine) else {
        return;
    };
    // 发起时那个会话实例与输入范围;等待期间重连/换输入框就作废这份结果。
    let lease = Lease::new(session, s.incarnation);
    let gate = Gate::new(lease, s.context_seq, snapshot.revision);
    let (result, rx) = mpsc::channel();
    if tx
        .send(Job {
            lease,
            snapshot,
            result,
        })
        .is_ok()
        && let Ok(decision) = rx.recv()
        && gate.applies(Live {
            session,
            incarnation: s.incarnation,
            expanded: s.expanded,
            context_seq: s.context_seq,
            engine: &s.engine,
        })
    {
        s.engine
            .apply_unified_decision(&decision.order, &decision.pruned, decision.promote);
    }
}

pub(super) fn spawn(
    model: Model,
    head: Option<Arc<DecisionHead>>,
    metrics: Arc<LatencyMetrics>,
) -> mpsc::SyncSender<Job> {
    let (tx, rx) = mpsc::sync_channel::<Job>(1);
    std::thread::Builder::new()
        .name("lueying-sync-rerank".into())
        .spawn(move || {
            let pool = rayon::ThreadPoolBuilder::new().build();
            if let Err(error) = &pool {
                eprintln!("候选推理线程池不可用，使用单线程: {error}");
            }
            let mut worker = Worker::new(model, &metrics);
            loop {
                let job = match worker.idle_wait() {
                    Some(wait) => rx.recv_timeout(wait),
                    None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                match job {
                    Ok(job) => {
                        match catch_unwind(AssertUnwindSafe(|| {
                            let mut decide = || {
                                session::decide_unified(
                                    worker.rerank(job.lease.session()),
                                    head.as_deref(),
                                    &job.snapshot,
                                    UNIFIED_MONDRIAN_DEFAULT,
                                )
                            };
                            match &pool {
                                Ok(pool) => pool.install(decide),
                                Err(_) => decide(),
                            }
                        })) {
                            Ok(decision) => {
                                let _ = job.result.send(decision);
                            }
                            Err(_) => worker.cached = None,
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("启动按键重排线程失败");
    tx
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use std::sync::atomic::Ordering;

    use lueying_dict::Dictionary;
    use lueying_protocol::{KeyMsg, Request};

    use super::*;
    use crate::imp::{request::dispatch, visual_state};

    #[test]
    fn key_publishes_only_the_decision_and_space_picks_it() {
        let mut state = visual_state();
        let (tx, jobs) = mpsc::sync_channel::<Job>(1);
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
                let first = jobs.recv().unwrap();
                assert_eq!(first.snapshot.raw, "n");
                first.result.send(UnifiedDecision::default()).ok().unwrap();

                let second = jobs.recv().unwrap();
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
}
