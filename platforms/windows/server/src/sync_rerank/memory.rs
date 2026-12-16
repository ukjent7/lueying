//! 短期神经记忆:把一个**真正发生**的提交绑到神经缓存事件上。
//!
//! 这里不再猜「这个键会选哪条候选」:选词、消费区间、规范词面、学习键、是否
//! 明确选中与提交前左文都由 [`lueying_core::CommitSummary`] 一次给出。Server
//! 只做两件事:把摘要转成神经缓存事件,以及在改选/降级/撤回时按
//! [`NeuralBindings`] 精确撤回同一条事件。

use std::sync::atomic::AtomicBool;

use lueying_core::{CommitSummary, Engine, Event};
use lueying_memory::event::CommitId;

use super::*;
use lueying_server::commit_coordinator::NeuralBindings;

pub(super) const QUEUE_CAPACITY: usize = 16;

pub(super) struct Domain(AtomicBool);

impl Domain {
    pub(super) fn live(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(super) struct Message {
    pub(super) lease: Lease,
    pub(super) domain: Arc<Domain>,
    pub(super) event: MemoryEvent,
}

pub(super) enum MemoryEvent {
    Record(u64, Confirmation, Instant),
    Withdraw(u64),
}

/// 一条已经交给神经缓存的短期记忆。
///
/// 字段全部来自 Core 的提交摘要:`word` 是规范词面,`key` 是用户实际敲下的
/// 前缀,`context` 是提交前的左邻上下文,`weight` 是明确性权重。
#[derive(Clone)]
pub(crate) struct Confirmation {
    context: String,
    word: String,
    key: String,
    weight: f32,
}

impl Confirmation {
    /// 从 Core 的只读提交摘要构造;没有摘要就没有绑定。
    fn of(summary: &CommitSummary) -> Option<Self> {
        Some(Self {
            context: summary.left_context.clone(),
            word: summary.canonical_text.clone(),
            key: normalize_key(summary.learning_key.as_deref()?),
            weight: summary.weight(),
        })
    }

    pub(super) fn record(self, rerank: &mut Rerank, id: u64, now: Instant) {
        rerank.record_neural_commit(id, &self.context, &self.word, &self.key, now, self.weight);
    }
}

/// 已经记进缓存的那一次上屏:只用于立刻改选时撤回自己。
struct Recorded {
    word: String,
    key: String,
    context: String,
}

pub(super) fn normalize_key(raw: &str) -> String {
    raw.to_ascii_lowercase()
}

pub(crate) struct SessionMemory {
    lease: Lease,
    wake: mpsc::SyncSender<()>,
    tx: mpsc::SyncSender<Message>,
    domain: Option<Arc<Domain>>,
    next_id: u64,
    last: Option<(u64, Recorded, Instant)>,
    /// `CommitId` ↔ 神经事件号;撤回词库时同步撤回神经记忆。
    bindings: NeuralBindings,
}

impl SessionMemory {
    pub(super) fn new(
        lease: Lease,
        wake: mpsc::SyncSender<()>,
        tx: mpsc::SyncSender<Message>,
    ) -> Self {
        Self {
            lease,
            wake,
            tx,
            domain: None,
            next_id: 0,
            last: None,
            bindings: NeuralBindings::new(),
        }
    }

    pub(crate) fn open(&mut self) {
        self.domain
            .get_or_insert_with(|| Arc::new(Domain(AtomicBool::new(true))));
    }

    pub(crate) fn reset(&mut self) {
        self.last = None;
        self.bindings.clear();
        if let Some(domain) = self.domain.take() {
            domain.0.store(false, Ordering::Release);
            let _ = self.wake.try_send(());
        }
    }

    pub(super) fn domain(&self) -> Option<Arc<Domain>> {
        self.domain.clone()
    }

    fn send(&mut self, event: MemoryEvent) -> bool {
        let Some(domain) = self.domain() else {
            return false;
        };
        if self
            .tx
            .try_send(Message {
                lease: self.lease,
                domain,
                event,
            })
            .is_err()
        {
            // A lost withdrawal must not leave a boost visible to a later decision.
            self.reset();
            self.open();
            return false;
        }
        let _ = self.wake.try_send(());
        true
    }

    /// 上屏之后按 Core 的提交摘要绑定一次短期记忆。
    ///
    /// 只有唯一上屏片段才与提交身份成对出现;原文、动作与多段上屏不绑定。
    /// 摘要里的显示文本必须就是这次上屏的文本,否则说明缓存记的是另一条。
    pub(crate) fn confirm(&mut self, engine: &Engine, events: &[Event]) {
        if self.domain.is_none() {
            return;
        }
        let Some(Event::Commit(text)) = events.first() else {
            if events
                .iter()
                .any(|event| matches!(event, Event::Passthrough(_) | Event::Action(_)))
            {
                self.forget_adjacent_commit();
            }
            return;
        };
        let Some(summary) = engine
            .last_commit_summary()
            .filter(|summary| summary.committed_text == *text)
        else {
            self.last = None;
            return;
        };
        let Some(confirmation) = Confirmation::of(&summary) else {
            self.last = None;
            return;
        };
        let now = Instant::now();
        // 同一串输入下立刻改选:上一次的上屏不算数,先撤回它的加分。
        if self.last.as_ref().is_some_and(|(_, last, at)| {
            now.duration_since(*at) <= Duration::from_secs(60)
                && last.key == confirmation.key
                && last.context == confirmation.context
                && last.word != confirmation.word
        }) {
            self.withdraw_last();
        }
        self.next_id += 1;
        let id = self.next_id;
        let recorded = Recorded {
            word: confirmation.word.clone(),
            key: confirmation.key.clone(),
            context: confirmation.context.clone(),
        };
        if self.send(MemoryEvent::Record(id, confirmation, now)) && events.len() == 1 {
            if let Some(commit_id) = engine.last_commit_id() {
                // 只有唯一上屏片段且学习真的生效时才绑定,避免把神经事件
                // 绑到上一次按键的提交上。
                self.bindings.bind(commit_id, id);
            }
            self.last = Some((id, recorded, now));
        } else {
            self.last = None;
        }
    }

    pub(crate) fn withdraw_last(&mut self) {
        if let Some((id, _, _)) = self.last.take() {
            self.bindings.forget_event(id);
            self.send(MemoryEvent::Withdraw(id));
        }
    }

    /// 词库侧撤回了某次提交:同步撤回它绑定的神经缓存事件。
    ///
    /// 事件可能已被 `withdraw_last` 的启发式路径取走,重复调用幂等;
    /// 已撤回的 `CommitId` 不会被旧 ACK/重连回放重新绑定。
    pub(crate) fn withdraw_commit(&mut self, commit_id: CommitId) {
        let Some(event) = self.bindings.withdraw(commit_id) else {
            return;
        };
        if self.last.as_ref().is_some_and(|(id, _, _)| *id == event) {
            self.last = None;
        }
        self.send(MemoryEvent::Withdraw(event));
    }

    /// 用户降级/置顶了一条候选:如果它正是刚记下的那条,撤回它的加分。
    pub(crate) fn withdraw_pick(&mut self, engine: &Engine, index: usize) {
        let Some(candidate) = engine.candidates_detailed().get(index) else {
            return;
        };
        // 规范词面:与提交摘要里的 `canonical_text` 同一口径。
        let text = candidate.learn_text.as_deref().unwrap_or(&candidate.text);
        if self
            .last
            .as_ref()
            .is_some_and(|(_, last, _)| last.word == text)
        {
            self.withdraw_last();
        }
    }

    pub(crate) fn forget_adjacent_commit(&mut self) {
        self.last = None;
    }

    pub(crate) fn observe_context(&mut self, before: &str, after: &str) {
        if self.last.as_ref().is_some_and(|(_, last, _)| {
            let Some(previous) = before.strip_suffix(&last.word) else {
                return false;
            };
            after
                .strip_prefix(&last.context)
                .or_else(|| after.strip_prefix(previous))
                .is_some_and(|remaining| remaining != last.word && last.word.starts_with(remaining))
        }) {
            self.withdraw_last();
        }
    }
}

impl Drop for SessionMemory {
    fn drop(&mut self) {
        self.reset();
    }
}

pub(crate) fn page_index(engine: &Engine, slot: usize) -> Option<usize> {
    let size = engine.page_size().max(1);
    let index = engine.page().saturating_mul(size).saturating_add(slot);
    (slot < size && index < engine.candidates_detailed().len()).then_some(index)
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use lueying_dict::Dictionary;
    use lueying_protocol::{KeyMsg, Request};

    use super::*;
    use crate::imp::{request::dispatch, visual_state};

    #[test]
    fn dispatch_records_before_commit_and_revokes_queued_events() {
        let mut state = visual_state();
        let (mut tx, _jobs) = latest_channel::<Job>();
        let (sender, events) = mpsc::sync_channel(QUEUE_CAPACITY);
        tx.cache = Some(sender);
        let (dict, bad) = Dictionary::from_text("你\t1000\tni\n");
        assert_eq!(bad, 0);
        let init = Arc::get_mut(&mut state).unwrap();
        init.dict = Arc::new(dict);
        init.sync_tx = Some(tx);
        let session = 1;
        let send = |request| dispatch(&state, request);
        send(Request::Hello {
            session,
            host: "test".into(),
        });
        send(Request::SetMode {
            session,
            chinese: true,
        });
        let context = |text: &str, private| {
            send(Request::Context {
                session,
                payload: lueying_protocol::ContextPayload {
                    left: lueying_protocol::ContextText::Known(text.into()),
                    right: lueying_protocol::ContextText::Unknown,
                    privacy: lueying_protocol::WirePrivacyState::from_legacy_private(private),
                    hwnd: 0,
                    epoch: 1,
                    ..lueying_protocol::ContextPayload::default()
                },
            })
        };
        let key = |key| send(Request::Key { session, key });
        let type_ni = || {
            key(KeyMsg::Letter('n'));
            key(KeyMsg::Letter('i'));
        };

        context("这是", false);
        type_ni();
        assert_eq!(
            send(Request::PickIndex { session, index: 0 }).commits,
            ["你"]
        );
        let first = events.try_recv().unwrap();
        let MemoryEvent::Record(id, commit, _) = first.event else {
            panic!("missing confirmation");
        };
        // 摘要来自 Core 的真实提交:规范词面、学习键与提交前左文都对得上。
        assert_eq!(
            (
                commit.context.as_str(),
                commit.key.as_str(),
                commit.word.as_str()
            ),
            ("这是", "ni", "你")
        );
        assert!(commit.weight > 0.0);
        send(Request::Sync { session });
        key(KeyMsg::Backspace);
        assert!(
            matches!(events.try_recv().unwrap().event, MemoryEvent::Withdraw(removed) if removed == id)
        );

        context("这是", false);
        type_ni();
        assert_eq!(key(KeyMsg::Space).commits, ["你"]);
        let snapshot = || {
            let timeouts = state.rerank_sync_metrics.snapshot().timeouts;
            state.ranking_metrics.snapshot(timeouts)
        };
        let public_before = snapshot();
        context("secret", true);
        assert!(!first.domain.live());
        assert!(!events.try_recv().unwrap().domain.live());
        type_ni();
        key(KeyMsg::Space);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let private_after = snapshot();
        // 私密输入一律禁评分:没有新增提交,只累加跳过计数。
        assert_eq!(
            private_after.submitted, public_before.submitted,
            "私密输入不得提交评分请求"
        );
        assert!(private_after.skipped_private > public_before.skipped_private);

        context("公开", false);
        type_ni();
        key(KeyMsg::Space);
        let public = events.try_recv().unwrap();
        assert!(public.domain.live());
        assert!(!Arc::ptr_eq(&first.domain, &public.domain));
        send(Request::CompositionTerminated { session });
        assert!(!public.domain.live());
    }

    /// 协议默认的 Unknown 与显式 Private 一样关闭神经域:不建域、不记录、
    /// 不得提交评分;回到正常态后必须是全新域。
    #[test]
    fn unknown_and_private_never_open_a_neural_domain() {
        use lueying_protocol::WirePrivacyState;

        let mut state = visual_state();
        let (mut tx, _jobs) = latest_channel::<Job>();
        let (sender, events) = mpsc::sync_channel(QUEUE_CAPACITY);
        tx.cache = Some(sender);
        let (dict, bad) = Dictionary::from_text("你\t1000\tni\n");
        assert_eq!(bad, 0);
        let init = Arc::get_mut(&mut state).unwrap();
        init.dict = Arc::new(dict);
        init.sync_tx = Some(tx);
        let session = 1;
        let send = |request| dispatch(&state, request);
        send(Request::Hello {
            session,
            host: "test".into(),
        });
        send(Request::SetMode {
            session,
            chinese: true,
        });
        let context = |privacy, epoch| {
            send(Request::Context {
                session,
                payload: lueying_protocol::ContextPayload {
                    left: lueying_protocol::ContextText::Known("这是".into()),
                    right: lueying_protocol::ContextText::Unknown,
                    privacy,
                    hwnd: 0,
                    epoch,
                    ..lueying_protocol::ContextPayload::default()
                },
            })
        };
        let key = |key| send(Request::Key { session, key });
        let type_ni = || {
            key(KeyMsg::Letter('n'));
            key(KeyMsg::Letter('i'));
        };
        let snapshot = || {
            let timeouts = state.rerank_sync_metrics.snapshot().timeouts;
            state.ranking_metrics.snapshot(timeouts)
        };

        context(WirePrivacyState::Normal, 1);
        type_ni();
        key(KeyMsg::Space);
        let first = events.try_recv().unwrap();
        assert!(first.domain.live());
        let normal = snapshot();
        assert!(normal.submitted >= 1);

        // Unknown 是协议默认值:与 Private 一样不能建域,也不能评分。
        context(WirePrivacyState::Unknown, 2);
        assert!(!first.domain.live());
        type_ni();
        key(KeyMsg::Space);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let unknown = snapshot();
        assert_eq!(
            unknown.submitted, normal.submitted,
            "Unknown 不得提交评分请求"
        );
        assert!(unknown.skipped_private > normal.skipped_private);

        // 显式 Private 同样保持关闭,回到 Normal 才重建并记录到全新域。
        context(WirePrivacyState::Private, 3);
        type_ni();
        key(KeyMsg::Space);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));
        context(WirePrivacyState::Normal, 4);
        type_ni();
        key(KeyMsg::Space);
        let public = events.try_recv().unwrap();
        assert!(public.domain.live());
        assert!(!Arc::ptr_eq(&first.domain, &public.domain));
        send(Request::CompositionTerminated { session });
        assert!(!public.domain.live());
    }
}
