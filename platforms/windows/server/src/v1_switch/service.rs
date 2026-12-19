//! One owner per pipe incarnation. No persistent writer or legacy selection path.
use super::*;
use lueying_protocol::{
    CommitBatchMeta, CommitPart, KeyMsg as K, Reply, Request, WirePrivacyState, WireWriteProof,
    v1::{Operation as Op, RangePart},
};
use profile::ConfirmContext;

pub struct Service<'a> {
    id: u64,
    publication: u64,
    accepted: u64,
    deferred: std::collections::VecDeque<K>,
    c: Composition<'a>,
    bridge: ProfileBridge,
    page: Option<FrozenPage>,
    start: usize,
    left: String,
    context: (u64, u64),
    ranges: bool,
    pending: Option<(CommitBatchMeta, ConfirmContext)>,
    last: Option<RangePart>,
    draft: Option<(u64, PlanToken, Event)>,
}
impl<'a> Service<'a> {
    pub fn new(g: &Generation<'a>, id: u64, connection: u64, instance: u64) -> Self {
        let stamp = InputStamp {
            connection: ConnectionId(connection),
            instance: InstanceId(instance),
            grant: Grant {
                select: true,
                ..Default::default()
            },
            ..Default::default()
        };
        Self {
            id,
            publication: 0,
            accepted: 0,
            deferred: Default::default(),
            bridge: ProfileBridge::isolated_volatile(&stamp),
            c: g.begin(stamp),
            page: None,
            start: 0,
            left: String::new(),
            context: (0, 0),
            ranges: false,
            pending: None,
            last: None,
            draft: None,
        }
    }
    fn session(&self) -> &Session {
        self.c.active.as_ref().unwrap()
    }
    fn stamp(&self) -> InputStamp {
        self.session().stamp().clone()
    }
    pub fn scheme(&mut self, scheme: lueying_core::schemes::SchemeId) {
        use lueying_core::schemes::SchemeId::*;
        let mut s = self.stamp();
        let layout = match scheme {
            Full => 0,
            Mspy => 1,
            Sogou => 2,
            Xiaohe => 3,
            Ziranma => 4,
        };
        if s.raw.is_empty() && self.pending.is_none() && s.scheme.0 != layout {
            s.scheme = SchemeId(layout);
            self.reset(s);
        }
    }
    pub fn private(&self) -> bool {
        self.c.privacy.is_restricted() || !self.session().stamp().grant.context
    }
    fn publish(&mut self) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.publication = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    fn reset(&mut self, mut s: InputStamp) {
        self.publish();
        self.c.dispatch.discard();
        self.draft = None;
        self.pending = None;
        self.page = None;
        self.start = 0;
        s.profile_revision = self.bridge.revision();
        s.deletion = self.bridge.durable_deletion_watermark();
        self.c
            .active
            .as_mut()
            .unwrap()
            .reset(s)
            .expect("monotonic local reset");
        match &self.c.engine {
            Engine::Stat(e) => e.clear(),
            Engine::Neural(e) => e.clear(),
        }
    }
    #[cfg(debug_assertions)]
    pub fn facts(&self) -> usize {
        self.bridge.writer().auto_fact_count()
    }
    pub fn delete_auto(&mut self) {
        self.bridge.delete_all_auto().expect("volatile profile");
        self.fence();
    }
    pub fn fence(&mut self) {
        let mut s = self.stamp();
        s.grant = Grant {
            select: true,
            epoch: Epoch(s.grant.epoch.0 + 1),
            ..Default::default()
        };
        self.bridge.revoke_permission(s.grant).expect("fresh epoch");
        s.raw = Default::default();
        s.cursor = 0;
        s.goal = Goal::Compose;
        s.context = [0; 32];
        self.deferred.clear();
        self.last = None;
        self.ranges = false;
        self.left.clear();
        self.c.privacy = PrivacyState::Unknown;
        self.reset(s);
    }
    fn solve(&mut self) {
        self.publish();
        let s = self.stamp();
        self.start = 0;
        self.page = if s.raw.is_empty() {
            None
        } else {
            Some(
                self.c
                    .page(
                        &s,
                        &mut self.bridge,
                        &self.left,
                        crate::commit_coordinator::now_secs(),
                    )
                    .expect("live session"),
            )
        };
    }
    fn view(&self) -> Reply {
        let mut r = Reply {
            publication_revision: self.publication,
            chinese: true,
            preedit: self.session().stamp().raw.to_string(),
            ..Default::default()
        };
        if let Some(p) = &self.page {
            r.candidates = p
                .items()
                .iter()
                .enumerate()
                .skip(self.start)
                .take_while(|(i, _)| self.c.ticket(*i).is_some())
                .map(|(_, a)| a.display.to_string())
                .collect();
            r.page_size = r.candidates.len().max(1);
            r.highlight = self.session().highlight().unwrap_or(self.start) - self.start;
        }
        r
    }
    fn scroll(&self, delta: i32) -> Option<Intent> {
        let p = self.page.as_ref()?;
        let first = p.first_window().len();
        let next = if delta > 0 {
            if self.start == 0 {
                first
            } else {
                self.start + 5
            }
        } else if self.start <= first {
            0
        } else {
            self.start - 5
        };
        (next < p.items().len()).then_some(Intent::Scroll(self.c.ticket(self.start)?, next))
    }
    fn key(&self, k: K) -> Option<Intent> {
        let s = self.session().stamp();
        let h = self.session().highlight();
        Some(match k {
            K::Letter(c) | K::Punct(c)
                if c.is_ascii_graphic()
                    && s.raw.len() < 80
                    && (!s.raw.is_empty() || c.is_ascii_alphabetic()) =>
            {
                Intent::Type(c)
            }
            K::Digit(n @ 1..=9) => Intent::Select(self.c.ticket(self.start + n as usize - 1)?),
            K::Space => Intent::Select(self.c.ticket(h?)?),
            K::Enter if !s.raw.is_empty() => Intent::Literal,
            K::Esc if !s.raw.is_empty() => Intent::Cancel,
            K::Backspace if !s.raw.is_empty() => Intent::Backspace,
            K::Delete if !s.raw.is_empty() => Intent::Delete,
            K::Left if !s.raw.is_empty() => Intent::Move(s.cursor.saturating_sub(1)),
            K::Right if !s.raw.is_empty() => Intent::Move((s.cursor + 1).min(s.raw.len())),
            K::Home if !s.raw.is_empty() => Intent::Move(0),
            K::End if !s.raw.is_empty() => Intent::Move(s.raw.len()),
            K::Down => Intent::View(self.c.ticket(h? + 1)?),
            K::Up => Intent::View(self.c.ticket(h?.checked_sub(1)?)?),
            K::PageDown | K::Tab => self.scroll(1)?,
            K::PageUp => self.scroll(-1)?,
            _ => return None,
        })
    }
    fn ack(&mut self, meta: CommitBatchMeta, parts: &[RangePart]) {
        let Some((expected, ctx)) = self.pending.take() else {
            return;
        };
        if meta != expected {
            self.fence();
            return;
        }
        let mut receipt = self.session().pending().unwrap().expected().clone();
        if parts
            .iter()
            .any(|p| p.status != WireWriteProof::Applied || p.id.instance != meta.incarnation)
        {
            self.fence();
            return;
        }
        receipt.parts = parts
            .iter()
            .map(|p| AppliedPart {
                ordinal: p.ordinal,
                commit_id: CommitId(p.id.counter),
                utf16_len: p.utf16_len,
                proof: Proof {
                    document: DocumentId(p.document),
                    revision: Revision(p.revision),
                    anchor: AnchorId(p.anchor),
                    start: p.start,
                    end: p.end,
                },
            })
            .collect();
        let before = self.stamp();
        let grant = before.grant;
        let Ok(batch) = verify(
            self.c.active.as_mut().unwrap(),
            HostResult::Applied(receipt),
            grant,
        ) else {
            self.fence();
            return;
        };
        if grant.learn
            && ctx.explicit_selection
            && self
                .bridge
                .apply_confirmed(batch, ctx)
                .is_ok_and(|o| o.applied_facts > 0)
        {
            self.last = parts.first().cloned();
        }
        let mut s = self.stamp();
        if grant.context {
            let Some(left) = self.c.active.as_mut().unwrap().context(Snapshot {
                document: before.document,
                anchor: before.anchor,
                revision: before.revision,
                end: before.utf16_pos,
                left: &self.left,
            }) else {
                self.fence();
                return;
            };
            self.left = left
                .chars()
                .rev()
                .take(128)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            s.context = sha(self.left.as_bytes());
        }
        self.reset(s);
        self.solve();
    }
    /// The adapter computes access from the verified connection, focus and app policy.
    pub fn handle(&mut self, req: &Request, access: Grant) -> Reply {
        let op = match req {
            Request::V1 { op, .. } => Some(op),
            _ => None,
        };
        let mut event = Event {
            request: RequestId(0),
            vk: 0,
            scan: 0,
            modifiers: 0,
            repeat: 1,
            origin: Origin::Keyboard,
            intent: Intent::Cancel,
        };
        let mut test = false;
        let mut wire_sequence = 0;
        let mut weak = false;
        let s = self.stamp();
        match req {
            Request::Focus { focused, .. } => {
                self.fence();
                if *focused {
                    let mut s = self.stamp();
                    s.focus.0 += 1;
                    self.reset(s);
                }
                return self.view();
            }
            Request::CompositionTerminated { .. } | Request::Goodbye { .. } => {
                self.fence();
                return self.view();
            }
            Request::Context { payload: p, .. } => {
                let seq = (p.epoch, p.sequence);
                if seq <= self.context && p.privacy == WirePrivacyState::Normal {
                    return self.view();
                }
                let same_epoch = p.epoch == self.context.0;
                self.context = self.context.max(seq);
                // A late non-sensitive probe cannot replace a draft already owned
                // by this composition. Never widen its original grant.
                if same_epoch
                    && (!s.raw.is_empty() || self.draft.is_some())
                    && self.pending.is_none()
                    && p.privacy != WirePrivacyState::Private
                    && self.c.privacy != PrivacyState::Private
                    && (!s.grant.context
                        || (p.privacy == WirePrivacyState::Normal
                            && access.context
                            && s.anchor.0 == p.anchor_revision))
                {
                    return self.view();
                }
                self.fence();
                self.c.privacy = match p.privacy {
                    WirePrivacyState::Private => PrivacyState::Private,
                    WirePrivacyState::Unknown => PrivacyState::Unknown,
                    WirePrivacyState::Normal => PrivacyState::Normal,
                };
                if !self.c.privacy.is_restricted() && access.context {
                    self.left = p
                        .left
                        .text()
                        .unwrap_or("")
                        .chars()
                        .rev()
                        .take(128)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    let mut st = self.stamp();
                    st.grant.context = true;
                    st.context = sha(self.left.as_bytes());
                    st.anchor = AnchorId(p.anchor_revision);
                    self.reset(st);
                }
                return self.view();
            }
            _ => {}
        }
        if self.c.privacy == PrivacyState::Private || !access.select {
            return Reply {
                passthrough: true,
                chinese: true,
                ..Default::default()
            };
        }
        if (s.grant.personal && !access.personal)
            || (s.grant.learn && !access.learn)
            || (s.grant.context && !access.context)
        {
            self.fence();
            return self.view();
        }
        match op {
            Some(Op::Snapshot {
                document,
                revision,
                anchor,
                position,
            }) if access.context
                && s.grant.context
                && *anchor == s.anchor.0
                && s.raw.is_empty()
                && self.pending.is_none() =>
            {
                let mut st = s;
                st.document = DocumentId(*document);
                st.revision = Revision(*revision);
                st.utf16_pos = *position;
                st.grant.epoch.0 += 1;
                st.grant.personal = access.personal;
                st.grant.learn = access.personal && access.learn;
                self.bridge.revoke_permission(st.grant).unwrap();
                self.ranges = true;
                self.last = None;
                self.reset(st);
                return self.view();
            }
            Some(Op::Applied { meta, parts }) => {
                self.ack(*meta, parts);
                let mut reply = self.view();
                while self.pending.is_none()
                    && let Some(key) = self.deferred.pop_front()
                {
                    reply = self.handle(
                        &Request::Key {
                            session: self.id,
                            key,
                        },
                        access,
                    );
                }
                return reply;
            }
            Some(Op::CancelWrite) => {
                self.fence();
                return self.view();
            }
            Some(Op::Undo(p))
                if self.pending.is_none() && self.last.as_ref() == Some(p) && s.grant.learn =>
            {
                self.bridge.revoke_commit(CommitId(p.id.counter));
                self.fence();
                return self.view();
            }
            _ => {}
        }
        if self.pending.is_some() {
            if let Request::Key { key, .. } = req
                && self.deferred.len() < 80
            {
                self.deferred.push_back(*key);
            }
            return self.view();
        }
        let intent = match req {
            Request::Key { key, .. } => {
                weak = *key == K::Space;
                self.key(*key)
            }
            Request::V1 {
                op:
                    Op::Key {
                        test: t,
                        sequence,
                        vk,
                        scan,
                        modifiers,
                        repeat,
                        key,
                    },
                ..
            } => {
                if *sequence <= self.accepted || *sequence == u64::MAX {
                    return self.view();
                }
                test = *t;
                weak = *key == K::Space;
                wire_sequence = *sequence;
                event.request = self.session().next_request().unwrap();
                event.vk = *vk;
                event.scan = *scan;
                event.modifiers = *modifiers;
                event.repeat = *repeat;
                self.key(*key)
            }
            Request::V1 {
                op: Op::Readings, ..
            } if !s.raw.is_empty() => Some(Intent::Readings),
            Request::PickAt {
                slot,
                publication_revision,
                ..
            }
            | Request::PickIndexAt {
                index: slot,
                publication_revision,
                ..
            } => {
                event.origin = Origin::Mouse;
                self.start
                    .checked_add(*slot)
                    .and_then(|i| self.c.ticket(i))
                    .filter(|_| self.publication == *publication_revision)
                    .map(Intent::Select)
            }
            Request::SelectIndex { index, .. } => self
                .start
                .checked_add(*index)
                .and_then(|i| self.c.ticket(i))
                .map(Intent::View),
            Request::Page { delta, .. } => self.scroll(*delta),
            Request::Expand { .. } => self.scroll(1),
            Request::Finalize { .. } => self.key(K::Enter),
            _ => return self.view(),
        };
        let Some(intent) = intent else {
            let mut r = self.view();
            r.passthrough = s.raw.is_empty()
                && matches!(
                    req,
                    Request::Key { .. }
                        | Request::V1 {
                            op: Op::Key { .. },
                            ..
                        }
                );
            return r;
        };
        event.intent = intent;
        let active = self.c.active.as_mut().unwrap();
        let d = &mut self.c.dispatch;
        if test {
            if self
                .draft
                .as_ref()
                .is_some_and(|(seq, _, _)| *seq != wire_sequence)
            {
                d.discard();
            }
            let plan = d.test(active, event.clone()).ok();
            let pass = plan
                .as_ref()
                .is_none_or(|p| p.effects == Effects::Passthrough);
            self.draft = plan.map(|p| (wire_sequence, p.token, event));
            let mut r = self.view();
            r.passthrough = pass;
            return r;
        }
        let result = if event.request.0 != 0 {
            let Some((seq, token, ref original)) = self.draft.take() else {
                return self.view();
            };
            if seq != wire_sequence || original != &event {
                return self.view();
            }
            self.accepted = wire_sequence;
            d.accept(active, token, &event)
        } else {
            self.draft = None;
            d.discard();
            d.enqueue(active, event)
                .and_then(|_| d.next(active).ok_or(Stale)?)
        };
        match result {
            Ok(Effects::Edit) => self.solve(),
            Ok(Effects::View) => {
                self.publish();
                let mut i = self.session().highlight().unwrap();
                while i > 0 && self.c.ticket(i - 1).is_some() {
                    i -= 1
                }
                self.start = i;
            }
            Ok(Effects::Passthrough) => {
                let mut r = self.view();
                r.passthrough = true;
                return r;
            }
            Ok(Effects::Write(b)) => {
                self.publish();
                self.page = None;
                self.start = 0;
                self.last = None;
                let receipt = b.expected();
                let meta = CommitBatchMeta {
                    session: self.id,
                    incarnation: s.instance.0,
                    focus_epoch: s.focus.0,
                    batch_id: receipt.batch.0,
                };
                if self.ranges {
                    let cut = s.raw.len() - self.stamp().raw.len();
                    let mut ctx = ConfirmContext::explicit_word(
                        &s.raw[..cut],
                        s.instance.0,
                        crate::commit_coordinator::now_secs(),
                    );
                    ctx.explicit_selection = !weak;
                    self.pending = Some((meta, ctx));
                } else {
                    // A legacy host cannot prove ranges. Keep only the editable remainder.
                    let st = self.stamp();
                    self.reset(st);
                    self.solve();
                }
                let mut r = self.view();
                r.commit_batch = Some(meta);
                for (text, p) in b.outputs().iter().zip(&receipt.parts) {
                    r.commits.push(text.to_string());
                    r.commit_parts.push(CommitPart::new(
                        (s.instance.0, p.commit_id.0).into(),
                        text.to_string(),
                        p.ordinal,
                    ));
                }
                return r;
            }
            Err(_) => {}
        }
        self.view()
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use lueying_protocol::ContextPayload;
    #[test]
    #[ignore = "signed local fixture"]
    fn service_matrix() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("stat");
        let g = Generation::test_fixture(&path).unwrap();
        let mut h = Service::new(&g, 1, 2, 3);
        let access = Grant {
            select: true,
            context: true,
            personal: true,
            learn: true,
            ..Default::default()
        };
        let key = |key| Request::Key { session: 1, key };
        let op = |op| Request::V1 { session: 1, op };
        let context = |privacy, sequence| Request::Context {
            session: 1,
            payload: ContextPayload {
                privacy,
                sequence,
                epoch: 1,
                anchor_revision: 9,
                ..Default::default()
            },
        };
        let input = |h: &mut Service, raw: &str| {
            raw.chars()
                .map(|c| h.handle(&key(K::Letter(c)), access))
                .last()
                .unwrap()
        };
        let test = |test| {
            op(Op::Key {
                test,
                sequence: 1,
                vk: 78,
                scan: 1,
                modifiers: 0,
                repeat: 1,
                key: K::Letter('n'),
            })
        };
        for _ in 0..2 {
            assert!(h.handle(&test(true), access).preedit.is_empty())
        }
        assert_eq!(h.handle(&test(false), access).preedit, "n");
        assert_eq!(h.handle(&test(false), access).preedit, "n");
        let page = input(&mut h, "ihaoma");
        assert!(page.candidates.iter().all(|t| t.chars().count() <= 2));
        let slot = page.candidates.iter().position(|t| t == "你好").unwrap();
        let pick = |publication_revision| Request::PickAt {
            session: 1,
            slot,
            publication_revision,
        };
        assert!(h.handle(&pick(0), access).commits.is_empty());
        let r = h.handle(&pick(page.publication_revision), access);
        assert_eq!(r.commits, ["你好"]);
        assert_eq!(r.preedit, "ma");
        assert_eq!(h.bridge.storage_probes(), 0);
        h.handle(&context(WirePrivacyState::Private, 1), access);
        assert!(input(&mut h, "ni").passthrough);
        assert_eq!(h.bridge.storage_probes(), 0);
        for (seq, raw, target) in [(2, "hang", "行"), (3, "xing", "行")] {
            h.handle(&context(WirePrivacyState::Normal, seq), access);
            input(&mut h, raw);
            let mut r = h.handle(&op(Op::Readings), access);
            for _ in 0..80 {
                if r.candidates.iter().any(|s| s == target) {
                    break;
                }
                let next = h.handle(&key(K::PageDown), access);
                if next.publication_revision == r.publication_revision {
                    break;
                }
                r = next;
            }
            assert!(
                r.candidates.iter().any(|s| s == target),
                "{raw} {:?}",
                r.candidates
            );
            h.handle(&key(K::Esc), access);
        }
        for bad in [true, false] {
            h.handle(
                &context(WirePrivacyState::Normal, if bad { 4 } else { 5 }),
                access,
            );
            h.handle(
                &op(Op::Snapshot {
                    document: 8,
                    anchor: 9,
                    position: 11,
                    revision: 20,
                }),
                access,
            );
            let r = input(&mut h, "ni");
            let i = r.candidates.iter().position(|t| t == "你").unwrap();
            let r = h.handle(&key(K::Digit(i as u8 + 1)), access);
            let p = &r.commit_parts[0];
            let part = RangePart {
                id: p.commit_id,
                ordinal: 0,
                utf16_len: 1,
                status: WireWriteProof::Applied,
                document: 8,
                revision: 21,
                anchor: 9,
                start: 11,
                end: if bad { 13 } else { 12 },
            };
            let ack = op(Op::Applied {
                meta: r.commit_batch.unwrap(),
                parts: vec![part.clone()],
            });
            h.handle(&ack, access);
            h.handle(&ack, access);
            assert_eq!(h.bridge.writer().recent_commit_count(), usize::from(!bad));
            h.handle(&op(Op::Undo(part)), access);
            assert_eq!(h.bridge.writer().auto_fact_count(), 0);
        }
        // An unacknowledged write cannot cross a privacy fence.
        h.handle(&context(WirePrivacyState::Normal, 6), access);
        h.handle(
            &op(Op::Snapshot {
                document: 8,
                anchor: 9,
                position: 11,
                revision: 20,
            }),
            access,
        );
        input(&mut h, "ni");
        let write = h.handle(&key(K::Digit(1)), access);
        assert!(write.commit_batch.is_some());
        assert!(input(&mut h, "hao").preedit.is_empty());
        h.handle(&context(WirePrivacyState::Private, 7), access);
        assert!(h.pending.is_none() && h.deferred.is_empty());
        assert!(
            h.handle(&context(WirePrivacyState::Normal, 6), access)
                .preedit
                .is_empty()
        );
        assert!(input(&mut h, "ni").passthrough);
        let before = h.stamp().deletion;
        h.delete_auto();
        assert!(h.stamp().deletion > before);
    }
}
