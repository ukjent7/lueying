use std::sync::atomic::AtomicBool;

use lueying_core::{Engine, Event, Key, Mode};

use super::*;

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

pub(crate) struct SessionMemory {
    lease: Lease,
    wake: mpsc::SyncSender<()>,
    tx: mpsc::SyncSender<Message>,
    domain: Option<Arc<Domain>>,
    next_id: u64,
    last: Option<(u64, Confirmation, Instant)>,
}

#[derive(Clone)]
pub(crate) struct Confirmation {
    context: String,
    word: String,
    key: String,
    weight: f32,
}

impl Confirmation {
    fn capture(engine: &Engine, index: usize, weight: f32) -> Option<Self> {
        let raw = &engine.composition()?.raw;
        let candidate = engine.candidates_detailed().get(index)?;
        if candidate.no_learn || candidate.quick || candidate.action.is_some() {
            return None;
        }
        let end = candidate.spans.get(candidate.consume.checked_sub(1)?)?.1;
        if end == 0 {
            return None;
        }
        let prefix = if raw.get(end..)?.trim_start_matches('\'').is_empty() {
            raw
        } else {
            raw.get(..end)?
        };
        Some(Self {
            context: engine.context().to_owned(),
            word: candidate.text.clone(),
            key: normalize_key(prefix),
            weight,
        })
    }

    pub(super) fn record(self, rerank: &mut Rerank, id: u64, now: Instant) {
        rerank.record_neural_commit(id, &self.context, &self.word, &self.key, now, self.weight);
    }
}

pub(super) fn normalize_key(raw: &str) -> String {
    raw.to_ascii_lowercase()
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
        }
    }

    pub(crate) fn open(&mut self) {
        self.domain
            .get_or_insert_with(|| Arc::new(Domain(AtomicBool::new(true))));
    }

    pub(crate) fn reset(&mut self) {
        self.last = None;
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

    pub(crate) fn capture_pick(&self, engine: &Engine, index: usize) -> Option<Confirmation> {
        self.domain.as_ref()?;
        Confirmation::capture(engine, index, 1.0)
    }

    pub(crate) fn capture_key(&self, engine: &Engine, key: Key) -> Option<Confirmation> {
        self.domain.as_ref()?;
        if engine.mode() != Mode::Chinese || engine.composition().is_none() {
            return None;
        }
        let cands = engine.candidates_detailed();
        let highlighted = engine.highlight().min(cands.len().saturating_sub(1));
        let fallback = || {
            if cands.get(highlighted).is_some_and(|c| c.action.is_some()) {
                cands
                    .iter()
                    .position(|c| c.action.is_none())
                    .unwrap_or(highlighted)
            } else {
                highlighted
            }
        };
        let (index, weight) = match key {
            Key::Space => (highlighted, if highlighted == 0 { 0.5 } else { 1.0 }),
            Key::Digit(d) => match d
                .checked_sub(1)
                .and_then(|slot| page_index(engine, slot.into()))
            {
                Some(index) => (index, 1.0),
                None => (fallback(), 0.5),
            },
            Key::Punct(_) => (fallback(), 0.5),
            Key::Letter(c) if c.is_ascii_lowercase() || c.is_ascii_hexdigit() => {
                // At the raw limit a letter can settle the previous composition.
                if engine.composition()?.raw.len() < lueying_core::MAX_RAW {
                    return None;
                }
                (fallback(), 0.5)
            }
            _ => return None,
        };
        Confirmation::capture(engine, index, weight)
    }

    pub(crate) fn confirm(
        &mut self,
        confirmation: Option<Confirmation>,
        events: &[Event],
        definite_pick: bool,
    ) {
        let Some(Event::Commit(text)) = events.first() else {
            if events
                .iter()
                .any(|event| matches!(event, Event::Passthrough(_) | Event::Action(_)))
            {
                self.forget_adjacent_commit();
            }
            return;
        };
        let Some(confirmation) = confirmation.filter(|c| definite_pick || c.word == *text) else {
            self.last = None;
            return;
        };
        let now = Instant::now();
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
        let last = confirmation.clone();
        if self.send(MemoryEvent::Record(id, confirmation, now)) && events.len() == 1 {
            self.last = Some((id, last, now));
        } else {
            self.last = None;
        }
    }

    pub(crate) fn withdraw_last(&mut self) {
        if let Some((id, _, _)) = self.last.take() {
            self.send(MemoryEvent::Withdraw(id));
        }
    }

    pub(crate) fn withdraw_pick(&mut self, engine: &Engine, index: usize) {
        if let Some(pick) = self.capture_pick(engine, index)
            && self
                .last
                .as_ref()
                .is_some_and(|(_, last, _)| last.word == pick.word && last.key == pick.key)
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
                text: text.into(),
                private,
                fallback: false,
                hwnd: 0,
                epoch: 1,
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
        assert_eq!(
            (
                commit.context.as_str(),
                commit.key.as_str(),
                commit.word.as_str()
            ),
            ("这是", "ni", "你")
        );
        send(Request::Sync { session });
        key(KeyMsg::Backspace);
        assert!(
            matches!(events.try_recv().unwrap().event, MemoryEvent::Withdraw(removed) if removed == id)
        );

        context("这是", false);
        type_ni();
        assert_eq!(key(KeyMsg::Space).commits, ["你"]);
        context("secret", true);
        assert!(!first.domain.live());
        assert!(!events.try_recv().unwrap().domain.live());
        type_ni();
        key(KeyMsg::Space);
        assert!(matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)));

        context("公开", false);
        type_ni();
        key(KeyMsg::Space);
        let public = events.try_recv().unwrap();
        assert!(public.domain.live());
        assert!(!Arc::ptr_eq(&first.domain, &public.domain));
        send(Request::CompositionTerminated { session });
        assert!(!public.domain.live());
    }
}
