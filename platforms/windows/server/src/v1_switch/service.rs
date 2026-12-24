//! One session gate per pipe incarnation. Only verified commits reach the writer.
use super::*;
use lueying_protocol::{
    CommitBatchMeta, CommitPart, KeyMsg as K, Reply, Request, WirePrivacyState, WireWriteProof,
    v1::{Operation as Op, RangePart},
};
use profile::ConfirmContext;

/// UI-only navigation, published together with the corresponding candidate window.
/// A scan with zero matches can still have rows to visit in either direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadingNavigation {
    pub page: usize,
    pub next: bool,
}
impl ReadingNavigation {
    pub fn empty_hint(self) -> String {
        if self.next {
            format!("查音 · 第 {} 页无结果，向下滚动继续", self.page)
        } else if self.page > 1 {
            format!("查音 · 第 {} 页已是末页，向上滚动返回", self.page)
        } else {
            "查音 · 未找到匹配读音".into()
        }
    }

    pub fn wheel(self, session: u64, step: i32) -> Option<Request> {
        ((step < 0 && self.page > 1) || (step > 0 && self.next)).then_some(Request::Page {
            session,
            delta: step,
        })
    }
}

pub struct Service {
    id: u64,
    publication: u64,
    accepted: u64,
    deferred: std::collections::VecDeque<Request>,
    version: u64,
    nonce: u64,
    full: bool,
    chinese_punct: bool,
    chinese: bool,
    quotes: (bool, bool),
    domain: Scope,
    releases: std::sync::Arc<Releases>,
    c: Composition<'static>,
    bridge: ProfileBridge,
    left: String,
    context: (u64, u64),
    ranges: bool,
    pending: Option<(CommitBatchMeta, ConfirmContext)>,
    last: Option<RangePart>,
    draft: Option<(u64, PlanToken, Event)>,
}
impl Service {
    pub fn new(g: &std::sync::Arc<Releases>, id: u64, connection: u64, instance: u64) -> Self {
        let stamp = InputStamp {
            connection: ConnectionId(connection),
            instance: InstanceId(instance),
            grant: Grant {
                select: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let nonce = getrandom::u64().expect("V1 session nonce") >> 2;
        let mut c = g.current().begin(stamp.clone());
        c.active = Some(Session::with_watermark(c.stamp().unwrap().clone(), nonce).unwrap());
        c.engine = Engine::Idle;
        c.lease = None;
        Self {
            version: 0,
            nonce,
            full: false,
            chinese_punct: true,
            chinese: true,
            quotes: (false, false),
            domain: Scope(0),
            id,
            publication: 0,
            accepted: 0,
            deferred: Default::default(),
            bridge: ProfileBridge::isolated_volatile(&stamp),
            releases: g.clone(),
            c,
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
    pub fn output_mode(&mut self, full: bool, chinese_punct: bool, chinese: bool, host: &str) {
        self.full = full;
        self.chinese_punct = chinese_punct;
        self.chinese = chinese;
        let domain = Scope(
            u64::from_le_bytes(
                sha(&[self.releases.personal.salt.as_slice(), host.as_bytes()].concat())[..8]
                    .try_into()
                    .unwrap(),
            )
            .max(1),
        );
        if self.domain != domain {
            if self.ranges || self.stamp().grant.context {
                self.fence();
            }
            self.domain = domain;
        }
    }
    fn refresh(&mut self, st: &mut InputStamp) {
        use profile::ProfileStateKind as Kind;
        let kind = self.releases.profile_status().0;
        if !kind.allows_projection() || self.nonce == 0 {
            st.grant.personal = false;
            st.grant.learn = false;
        }
        if st.grant.personal && kind == Kind::Ready {
            let (version, data) = self.releases.personal.snapshot();
            self.version = version;
            self.bridge = ProfileBridge::projection(st, kind);
            if let Some(b) = data {
                st.grant.epoch.0 = st.grant.epoch.0.max(b.permission_epoch.0 + 1);
                st.deletion = b.deletion_watermark;
                let mut view = (*b).clone();
                for fact in &mut view.auto_facts {
                    if fact.sessions.contains(&self.nonce)
                        && fact.kind != profile::AutoFactKind::Phrase
                    {
                        fact.explicit_reselect = true;
                    }
                }
                if self
                    .bridge
                    .restore_from_backup(&view, None, now_secs())
                    .is_err()
                {
                    st.grant.personal = false;
                    st.grant.learn = false;
                }
            }
        }
        st.scope = self.domain;
        self.bridge.rebind_session_gate(st).unwrap();
    }
    fn persist(&mut self, purge: bool) -> bool {
        match self.releases.profile_status().0 {
            profile::ProfileStateKind::Ready => self.releases.personal.publish(
                &mut self.version,
                self.bridge.export_backup(),
                purge,
            ),
            profile::ProfileStateKind::Volatile => true,
            _ => false,
        }
    }
    pub fn scheme(&mut self, scheme: crate::shuangpin::SchemeId) {
        use crate::shuangpin::SchemeId::*;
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
    /// The connection ticket follows the session even when a passthrough
    /// reply does not carry a visible candidate window.
    pub fn publication_revision(&self) -> u64 {
        self.publication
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
        s.profile_revision = self.bridge.revision();
        s.deletion = self.bridge.durable_deletion_watermark();
        self.c
            .active
            .as_mut()
            .unwrap()
            .reset(s)
            .expect("monotonic local reset");
        match &self.c.engine {
            Engine::Idle => (),
            Engine::Stat(e) => e.clear(),
            Engine::Neural(e) => e.clear(),
            Engine::Phrase(e) => e.clear(),
        }
    }
    #[cfg(debug_assertions)]
    pub fn facts(&self) -> usize {
        self.bridge.writer().auto_fact_count()
    }
    pub fn watermark(&self) -> u64 {
        self.stamp().deletion.0
    }
    pub fn delete_auto(&mut self) -> bool {
        let mut st = self.stamp();
        st.grant.personal = true;
        self.refresh(&mut st);
        self.reset(st);
        let ok = self.bridge.delete_all_auto().is_ok() && self.persist(true);
        self.fence();
        ok
    }
    pub fn fence(&mut self) {
        let mut s = self.stamp();
        s.grant = Grant {
            select: true,
            epoch: Epoch(s.grant.epoch.0 + 1),
            ..Default::default()
        };
        self.bridge.revoke_permission(s.grant).expect("fresh epoch");
        s.deletion = self.bridge.durable_deletion_watermark();
        s.raw = Default::default();
        s.cursor = 0;
        s.goal = Goal::Compose;
        s.context = [0; 32];
        s.anchor = AnchorId(0);
        s.document = DocumentId(0);
        s.revision = Revision(0);
        s.utf16_pos = 0;
        if self.stamp().grant.personal
            && self.releases.profile_status().0 != profile::ProfileStateKind::Volatile
        {
            self.releases.personal.barrier();
            self.bridge = ProfileBridge::isolated_volatile(&s);
        }
        self.deferred.clear();
        self.last = None;
        self.ranges = false;
        self.left.clear();
        self.c.privacy = PrivacyState::Unknown;
        self.reset(s);
        self.c.engine = Engine::Idle;
        self.c.lease = None;
    }
    fn solve(&mut self) {
        self.publish();
        if self.c.lease.is_none() && !self.stamp().raw.is_empty() {
            self.fence();
            return;
        }
        let s = self.stamp();
        if !s.raw.is_empty() {
            self.c
                .page(&s, &mut self.bridge, &self.left, now_secs())
                .expect("live session");
        }
    }
    fn view(&self) -> Reply {
        let mut r = Reply {
            publication_revision: self.publication,
            chinese: true,
            preedit: self.session().stamp().raw.to_string(),
            ..Default::default()
        };
        let session = self.session();
        r.candidates = session
            .visible_with_cut_hints()
            // Reply labels serve both the candidate window and TSF readers.
            // Keep complete writes plain. Only the ticket authorizes a write.
            .map(|(a, hint)| match hint {
                Some(rest) if !rest.is_empty() => {
                    format!("{}〔余{}键〕", a.display, rest.chars().count())
                }
                _ => a.display.to_string(),
            })
            .collect();
        r.page_size = r.candidates.len().max(1);
        let window = session.window();
        r.highlight = session
            .highlight()
            .filter(|h| window.contains(h))
            .map_or(0, |h| h - window.start);
        r
    }
    pub fn reading_navigation(&self) -> Option<ReadingNavigation> {
        let s = self.session();
        Some(ReadingNavigation {
            page: s.reading_page()?,
            next: s.scroll(true).is_some(),
        })
    }
    fn scroll(&self, delta: i32) -> Option<Intent> {
        self.session().scroll(delta > 0)
    }
    fn key(&self, k: K) -> Option<Intent> {
        let s = self.session().stamp();
        // While paging away, the absolute highlight is off-window; the
        // visible selection (Reply local 0) anchors Space/Up/Down instead.
        let window = self.session().window();
        let h = self
            .session()
            .highlight()
            .filter(|h| window.contains(h))
            .unwrap_or(window.start);
        let flush = |suffix: String| Intent::Flush {
            suffix,
            restart: None,
        };
        if s.raw.is_empty() && self.full {
            let c = match k {
                K::Space => Some(' '),
                K::Digit(d) => char::from_digit(d as u32, 10),
                K::Punct(c) => Some(c),
                // 英文模式下字母直接输出,全角时转全角;中文模式字母仍组拼音。
                K::Letter(c) if !self.chinese => Some(c),
                _ => None,
            };
            if let Some(w) = c.and_then(lueying_core::v1::punct::fullwidth) {
                return Some(flush(w.to_string()));
            }
        }
        if let K::Punct(c) = k
            && (s.raw.is_empty() || !(c == '\'' || c == ';' && s.scheme.0 != 0))
        {
            let (mut dq, mut sq) = self.quotes;
            let mut digit = self.left.ends_with(|c: char| c.is_ascii_digit());
            if self.chinese_punct
                && let Some(text) = lueying_core::v1::punct::map(c, &mut dq, &mut sq, &mut digit)
            {
                return Some(flush(text.into()));
            }
            if !s.raw.is_empty() && !self.chinese_punct {
                return Some(flush(c.to_string()));
            }
        }
        Some(match k {
            K::Letter(c) | K::Punct(c)
                if c.is_ascii_graphic() && s.raw.len() == 80 && s.cursor == 80 =>
            {
                Intent::Flush {
                    suffix: String::new(),
                    restart: Some(c),
                }
            }
            K::Letter(c) | K::Punct(c)
                if c.is_ascii_graphic()
                    && s.raw.len() < 80
                    && (!s.raw.is_empty() || c.is_ascii_alphabetic()) =>
            {
                Intent::Type(c)
            }
            K::Digit(n @ 1..=9) => Intent::Select(
                self.c
                    .ticket(self.session().window().start + n as usize - 1)?,
            ),
            K::Space => Intent::Select(self.c.ticket(h)?),
            K::Enter if !s.raw.is_empty() => Intent::Literal,
            K::Esc if !s.raw.is_empty() => Intent::Cancel,
            K::Backspace if !s.raw.is_empty() => Intent::Backspace,
            K::SegmentBackspace if !s.raw.is_empty() => Intent::SegmentBackspace,
            K::Delete if !s.raw.is_empty() => Intent::Delete,
            K::SegmentDelete if !s.raw.is_empty() => Intent::SegmentDelete,
            K::Left if !s.raw.is_empty() => Intent::Move(s.cursor.saturating_sub(1)),
            K::SegmentLeft if !s.raw.is_empty() => Intent::SegmentLeft,
            K::Right if !s.raw.is_empty() => Intent::Move((s.cursor + 1).min(s.raw.len())),
            K::SegmentRight if !s.raw.is_empty() => Intent::SegmentRight,
            K::Home if !s.raw.is_empty() => Intent::Move(0),
            K::End if !s.raw.is_empty() => Intent::Move(s.raw.len()),
            K::Down => Intent::View(self.c.ticket(h + 1)?),
            K::Up => Intent::View(self.c.ticket(h.checked_sub(1)?)?),
            // TSF sends bare Tab through the paired Key test/accept path.
            K::Tab if !s.raw.is_empty() && s.goal == Goal::Compose => Intent::Readings,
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
        let mut s = self.stamp();
        if grant.learn
            && grant.personal
            && grant.context
            && !self.c.privacy.is_restricted()
            && before.scope == self.domain
            && ctx.explicit_selection
            && self
                .bridge
                .apply_confirmed(batch, ctx)
                .is_ok_and(|o| o.applied_facts > 0)
        {
            if self.persist(false) {
                self.last = parts.first().cloned();
            } else {
                // A full queue or concurrent writer may drop weak evidence.
                // Host text is already verified. Preserve the tail and queued input.
                s.grant.epoch.0 += 1;
                s.grant.learn = false;
                s.grant.personal = false;
                self.bridge = ProfileBridge::isolated_volatile(&s);
            }
        }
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
        if self.stamp().raw.is_empty() && self.draft.is_none() && self.pending.is_none() {
            let current = self.releases.current();
            if !self
                .c
                .lease
                .as_ref()
                .is_some_and(|g| std::sync::Arc::ptr_eq(g, &current))
            {
                let mut next = current.begin(self.stamp());
                let mut session = self.c.active.take().unwrap();
                session.reset(next.stamp().unwrap().clone()).unwrap();
                next.active = Some(session);
                next.privacy = self.c.privacy;
                self.c = next;
            }
        }
        let r = self.process(req, access);
        if self.stamp().raw.is_empty() && self.draft.is_none() && self.pending.is_none() {
            self.c.engine = Engine::Idle;
            self.c.lease = None;
        }
        r
    }
    fn process(&mut self, req: &Request, access: Grant) -> Reply {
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
        let revoked = (s.grant.personal && !access.personal)
            || (s.grant.learn && !access.learn)
            || (s.grant.context && !access.context)
            || (!access.select
                && (self.pending.is_some() || s.grant.context || self.draft.is_some()));
        match req {
            Request::Focus { focused, .. } => {
                self.quotes = (false, false);
                // Reject even higher sequence numbers from the previous document.
                if self.context != (0, 0) {
                    self.context.1 = u64::MAX;
                }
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
                let prefix = p
                    .privacy
                    .left_limit()
                    .zip(p.left.text())
                    .filter(|_| !p.fallback_left);
                if seq <= self.context && prefix.is_some() {
                    if revoked {
                        self.fence();
                    }
                    return self.view();
                }
                let same_epoch = p.epoch == self.context.0;
                let first_key = s.raw.is_empty() && self.draft.is_some();
                // The first asynchronous probe can establish the epoch after
                // TestKeyDown. Keep the context-free draft under its original
                // grant; once an epoch is known, a change always fences it.
                let initial_probe = first_key
                    && self.context == (0, 0)
                    && !s.grant.context
                    && p.privacy == WirePrivacyState::Normal;
                self.context = self.context.max(seq);
                if !revoked
                    && (same_epoch || initial_probe)
                    && (!s.raw.is_empty() || first_key)
                    && self.pending.is_none()
                    && prefix.is_some()
                    && p.privacy == WirePrivacyState::Normal
                    && self.c.privacy != PrivacyState::Private
                    && (!s.grant.context
                        || (access.context && (s.anchor.0 == p.anchor_revision || first_key)))
                {
                    return self.view();
                }
                if !same_epoch || p.privacy != WirePrivacyState::Normal {
                    self.quotes = (false, false);
                }
                self.fence();
                self.c.privacy = match p.privacy {
                    WirePrivacyState::Private => PrivacyState::Private,
                    WirePrivacyState::Unknown | WirePrivacyState::ContextOnly => {
                        PrivacyState::Unknown
                    }
                    WirePrivacyState::Normal => PrivacyState::Normal,
                };
                // Only an observed prefix (including a confirmed empty one) can
                // seed the solver. ContextOnly keeps the profile gate closed.
                if access.select
                    && access.context
                    && let Some((limit, left)) = prefix
                {
                    // TSF bounds by UTF-16 units. Never split a surrogate pair.
                    let mut remaining = limit;
                    let mut start = left.len();
                    for (index, ch) in left.char_indices().rev() {
                        let Some(rest) = remaining.checked_sub(ch.len_utf16()) else {
                            break;
                        };
                        remaining = rest;
                        start = index;
                    }
                    self.left.push_str(&left[start..]);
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
        if revoked {
            self.fence();
        }
        if self.c.privacy == PrivacyState::Private || !access.select {
            return Reply {
                passthrough: true,
                chinese: true,
                ..Default::default()
            };
        }
        if revoked {
            return self.view();
        }
        if s.grant.personal
            && (!self.releases.profile_status().0.allows_projection()
                || self
                    .releases
                    .personal
                    .snapshot()
                    .1
                    .is_some_and(|b| b.deletion_watermark > s.deletion))
        {
            self.fence();
            return self.view();
        }
        match op {
            Some(Op::Snapshot { .. }) if self.pending.is_some() => {
                // A new host observation cannot authorize a previous range.
                self.fence();
                return self.view();
            }
            Some(Op::Snapshot {
                document,
                revision,
                anchor,
                position,
            }) if access.context
                && !self.c.privacy.is_restricted()
                && s.grant.context
                && *anchor == s.anchor.0
                && s.raw.is_empty()
                && self.draft.is_none()
                && self.pending.is_none() =>
            {
                let mut st = s;
                st.document = DocumentId(*document);
                st.revision = Revision(*revision);
                st.utf16_pos = *position;
                st.grant.epoch.0 += 1;
                st.grant.personal = access.personal;
                st.grant.learn = access.personal && access.learn;
                self.refresh(&mut st);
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
                    reply = self.handle(&key, access);
                    if !reply.commits.is_empty() {
                        break;
                    }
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
                if self.version != self.releases.personal.snapshot().0 {
                    let mut st = s.clone();
                    self.refresh(&mut st);
                    self.reset(st);
                }
                self.bridge.revoke_commit(CommitId(p.id.counter));
                self.persist(true);
                self.fence();
                return self.view();
            }
            _ => {}
        }
        if self.pending.is_some() {
            if matches!(
                req,
                Request::Key { .. }
                    | Request::V1 {
                        op: Op::Key { .. } | Op::Readings,
                        ..
                    }
                    | Request::PickAt { .. }
                    | Request::PickIndexAt { .. }
                    | Request::SelectIndex { .. }
                    | Request::Page { .. }
                    | Request::Expand { .. }
                    | Request::Finalize { .. }
            ) {
                let reserved = usize::from(matches!(op, Some(Op::Key { test: true, .. })));
                if self.deferred.len() + reserved >= 160 {
                    let mut r = self.view();
                    r.passthrough = matches!(
                        req,
                        Request::Key { .. }
                            | Request::V1 {
                                op: Op::Key { .. },
                                ..
                            }
                    );
                    return r;
                }
                self.deferred.push_back(req.clone());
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
                self.session()
                    .window()
                    .start
                    .checked_add(*slot)
                    .and_then(|i| self.c.ticket(i))
                    .filter(|_| self.publication == *publication_revision)
                    .map(Intent::Select)
            }
            Request::SelectIndex { index, .. } => self
                .session()
                .window()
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
            if !test
                && s.raw.len() == 80
                && s.cursor < 80
                && matches!(
                    req,
                    Request::Key {
                        key: K::Letter(_) | K::Punct(_),
                        ..
                    } | Request::V1 {
                        op: Op::Key {
                            key: K::Letter(_) | K::Punct(_),
                            ..
                        },
                        ..
                    }
                )
            {
                r.ext = Some(lueying_protocol::ExtReply {
                    ok: false,
                    error: "v1-input-limit".into(),
                    value: serde_json::Value::Null,
                });
            }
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
        let quote = match &intent {
            Intent::Flush { suffix, .. } => suffix.clone(),
            _ => String::new(),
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
            Ok(Effects::View) => self.publish(),
            Ok(Effects::Passthrough) => {
                let mut r = self.view();
                r.passthrough = true;
                return r;
            }
            Ok(Effects::Write(b)) => {
                match quote.as_str() {
                    "“" | "”" => self.quotes.0 = !self.quotes.0,
                    "‘" | "’" => self.quotes.1 = !self.quotes.1,
                    _ => {}
                }
                self.publish();
                self.last = None;
                let receipt = b.expected();
                let meta = CommitBatchMeta {
                    session: self.id,
                    incarnation: s.instance.0,
                    focus_epoch: s.focus.0,
                    batch_id: receipt.batch.0,
                };
                if self.ranges {
                    // The verified batch owns the selected reading and alignment.
                    // Session metadata must never supply a spelling from raw keys.
                    let mut ctx = ConfirmContext::explicit_word("", self.nonce, now_secs());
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

#[cfg(test)]
mod paired_tests;

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use lueying_protocol::ContextPayload;
    #[test]
    #[ignore = "V1_READINGS_FIXTURE=signed generation with test.pub"]
    fn cut_hints_real() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_READINGS_FIXTURE").unwrap());
        let g = Releases::test_fixture(&path).unwrap();
        let access = Grant {
            select: true,
            ..Default::default()
        };
        let key = |key| Request::Key { session: 1, key };
        for (raw, word, labels) in [
            (
                "nimenzhexie",
                "你们",
                [("你们〔余6键〕", 5), ("你们〔余8键〕", 3)],
            ),
            ("zheme", "这么", [("这么", 5), ("这么〔余1键〕", 4)]),
            ("haha", "哈哈", [("哈哈", 4), ("哈哈〔余1键〕", 3)]),
            ("he", "和", [("和", 2), ("和〔余1键〕", 1)]),
        ] {
            for (i, (label, cut)) in labels.into_iter().enumerate() {
                let mut h = Service::new(&g, 1, 2, 3);
                for c in raw.chars() {
                    h.handle(&key(K::Letter(c)), access);
                }
                let mut page = h.view();
                let slot = loop {
                    if let Some(slot) = page.candidates.iter().position(|t| t == label) {
                        break slot;
                    }
                    assert!(h.session().scroll(true).is_some(), "{raw}: missing {label}");
                    let next = h.handle(&key(K::PageDown), access);
                    assert_ne!(next.publication_revision, page.publication_revision);
                    page = next;
                };
                let a = &h.session().visible_actions()[slot];
                assert_eq!(&*a.display, word);
                assert_eq!(a.cut().unwrap().byte(), cut);
                let pick = |publication_revision| Request::PickAt {
                    session: 1,
                    slot,
                    publication_revision,
                };
                assert!(h.handle(&pick(0), access).commits.is_empty());
                let req = if i == 0 {
                    key(K::Digit(slot as u8 + 1))
                } else {
                    pick(page.publication_revision)
                };
                let write = h.handle(&req, access);
                assert_eq!(write.commits, [word]);
                assert_eq!(write.commit_parts.len(), 1);
                assert_eq!(write.commit_parts[0].text, word);
                assert_eq!(write.preedit, &raw[cut..]);
            }
        }
    }
    #[test]
    fn readings_wheel_directions_and_empty_hints() {
        let first = ReadingNavigation {
            page: 1,
            next: true,
        };
        let last = ReadingNavigation {
            page: 2,
            next: false,
        };
        let only = ReadingNavigation {
            page: 1,
            next: false,
        };
        assert!(first.empty_hint().contains("继续"));
        assert!(last.empty_hint().contains("末页"));
        assert!(only.empty_hint().contains("未找到"));
        assert!(first.wheel(1, -1).is_none());
        assert!(last.wheel(1, 1).is_none());
        assert!(only.wheel(1, 1).is_none());
        assert!(matches!(
            first.wheel(7, 1),
            Some(Request::Page {
                session: 7,
                delta: 1
            })
        ));
        assert!(matches!(
            last.wheel(7, -1),
            Some(Request::Page {
                session: 7,
                delta: -1
            })
        ));
    }

    // Force a one-scan boundary; the production index may otherwise finish in
    // one pass. Exercise both a one-item slice and a filtered empty slice with
    // the same valid continuation through the normal Service::handle path.
    #[test]
    #[ignore = "V1_READINGS_FIXTURE=signed generation with test.pub"]
    fn readings_wheel_across_sparse_slices() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_READINGS_FIXTURE").unwrap());
        let g = Releases::test_fixture(&path).unwrap();
        let mut h = Service::new(&g, 1, 2, 3);
        let access = Grant {
            select: true,
            ..Default::default()
        };
        for c in "xian".chars() {
            h.handle(
                &Request::Key {
                    session: 1,
                    key: K::Letter(c),
                },
                access,
            );
        }
        assert!(h.reading_navigation().is_none());
        let start = Request::V1 {
            session: 1,
            op: Op::Readings,
        };
        for filtered in [false, true] {
            h.handle(&start, access);
            let stamp = h.stamp();
            // Backward navigation solves with the normal 128-scan budget.
            // Record its last window before substituting the one-scan slice.
            let normal = h.c.page(&stamp, &mut h.bridge, "", 0).unwrap();
            let last_page = normal.items().len().div_ceil(5).max(1);
            let snapshot = h.bridge.project(
                ProfileScope::from_v1_scope(stamp.scope),
                stamp.grant,
                h.c.privacy,
            );
            let query = Query {
                raw: &stamp.raw,
                cursor: RawPos::new(&stamp.raw, stamp.cursor).unwrap(),
                goal: stamp.goal.clone(),
                scheme: stamp.scheme,
                context: AuthorizedContext {
                    left: "",
                    right: "",
                },
                options: &Options {
                    digest: stamp.options,
                },
                grant: stamp.grant,
                assets: &h.c.assets,
                profile: snapshot.contract_view(),
                stamp: stamp.clone(),
            };
            let index: &dyn ReadingIndex = match &h.c.engine {
                Engine::Idle => unreachable!(),
                Engine::Stat(e) => e,
                Engine::Phrase(e) => e,
                Engine::Neural(e) => e,
            };
            let mut slice = index.enumerate(&query, None, ScanLimit(1));
            for _ in 0..100_000 {
                if !slice.items.items().is_empty() {
                    break;
                }
                assert!(slice.next.is_some());
                slice = index.enumerate(&query, slice.next, ScanLimit(1));
            }
            assert_eq!(slice.items.items().len(), 1);
            let cursor = slice.next.expect("at least two different readings");
            if filtered {
                slice.items = project(stamp.clone(), [], &[]);
            }
            h.c.active
                .as_mut()
                .unwrap()
                .install(slice.into_page())
                .unwrap();
            h.publish();
            let r = h.view();
            assert_eq!(r.preedit, "xian");
            assert_eq!(r.candidates.len(), usize::from(!filtered));
            assert!(r.commits.is_empty());
            let nav = h.reading_navigation().unwrap();
            assert!(nav.next);
            assert_eq!(nav.page, 1);
            if filtered {
                assert!(
                    h.handle(
                        &Request::PickAt {
                            session: 1,
                            slot: 0,
                            publication_revision: r.publication_revision,
                        },
                        access
                    )
                    .commits
                    .is_empty()
                );
            }
            let next = h.handle(&nav.wheel(1, 1).unwrap(), access);
            assert_ne!(next.publication_revision, r.publication_revision);
            assert!(matches!(h.stamp().goal, Goal::Readings { after: Some(k), .. } if k == cursor));
            assert_eq!(next.preedit, "xian");
            assert!(next.commits.is_empty());
            if filtered {
                // Also exercise an empty last page: the wheel can still go back.
                let terminal = project(h.stamp(), [], &[]);
                h.c.active.as_mut().unwrap().install(terminal).unwrap();
                h.publish();
                assert!(h.view().candidates.is_empty());
                assert!(
                    h.reading_navigation()
                        .unwrap()
                        .empty_hint()
                        .contains("末页")
                );
            }
            let nav = h.reading_navigation().unwrap();
            assert_eq!(nav.page, 2);
            let back = nav.wheel(1, -1).unwrap();
            let back = h.handle(&back, access);
            assert_eq!(h.stamp(), stamp);
            assert_eq!(h.reading_navigation().unwrap().page, last_page);
            assert_eq!(
                h.session().visible_actions(),
                &normal.items()[(last_page - 1) * 5..]
            );
            assert_eq!(back.preedit, "xian");
            assert!(back.commits.is_empty());
        }
    }

    #[test]
    #[ignore = "V1_READINGS_FIXTURE=signed generation with test.pub"]
    fn readings_paired_scroll() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_READINGS_FIXTURE").unwrap());
        let g = Releases::test_fixture(&path).unwrap();
        let mut h = Service::new(&g, 1, 2, 3);
        let access = Grant {
            select: true,
            ..Default::default()
        };
        let mut sequence = 0;
        let mut press = |h: &mut Service, key| {
            sequence += 1;
            let op = |test| Request::V1 {
                session: 1,
                op: Op::Key {
                    test,
                    sequence,
                    vk: match key {
                        K::Tab => 9,
                        K::PageDown => 34,
                        K::PageUp => 33,
                        K::Esc => 27,
                        K::Letter(c) => c.to_ascii_uppercase() as u16,
                        _ => unreachable!(),
                    },
                    scan: 1,
                    modifiers: 0,
                    repeat: 1,
                    key,
                },
            };
            let old = h.view();
            let preview = h.handle(&op(true), access);
            assert_eq!(preview.publication_revision, old.publication_revision);
            assert_eq!(preview.candidates, old.candidates);
            assert!(!preview.passthrough, "{key:?}");
            h.handle(&op(false), access)
        };
        for c in "nihaoma".chars() {
            press(&mut h, K::Letter(c));
        }
        // Ordinary typing must still publish the solver's original first window.
        let ordinary = h.view();
        let actions = h.session().visible_actions().to_vec();
        let stamp = h.stamp();
        let page =
            h.c.page(&stamp, &mut h.bridge, &h.left, now_secs())
                .unwrap();
        assert_eq!(actions, page.first_window());
        assert_eq!(ordinary.candidates, h.view().candidates);
        eprintln!("nihaoma first window: {:?}", ordinary.candidates);
        press(&mut h, K::Esc);
        for raw in ["hang", "xing"] {
            for c in raw.chars() {
                press(&mut h, K::Letter(c));
            }
            let mut r = press(&mut h, K::Tab);
            for _ in 0..10000 {
                if r.candidates.iter().any(|word| word == "行") {
                    break;
                }
                assert!(h.session().scroll(true).is_some(), "{raw} missing 行");
                r = press(&mut h, K::PageDown);
            }
            assert!(r.candidates.iter().any(|word| word == "行"));
            press(&mut h, K::Esc);
        }
        for c in "xian".chars() {
            press(&mut h, K::Letter(c));
        }
        assert_eq!(h.stamp().goal, Goal::Compose);
        let mut r = press(&mut h, K::Tab);
        assert!(matches!(h.stamp().goal, Goal::Readings { after: None, .. }));
        let mut seen = std::collections::HashSet::new();
        let mut reversed = false;
        for page in 1..=10000 {
            assert_eq!(h.reading_navigation().unwrap().page, page);
            for word in &r.candidates {
                assert!(seen.insert(word.clone()), "{word} repeated");
            }
            if h.session().scroll(true).is_none() {
                break;
            }
            let previous = r;
            let before = h.stamp();
            r = press(&mut h, K::PageDown);
            assert_ne!(r.publication_revision, previous.publication_revision);
            assert!(
                h.handle(
                    &Request::PickAt {
                        session: 1,
                        slot: 0,
                        publication_revision: previous.publication_revision,
                    },
                    access
                )
                .commits
                .is_empty()
            );
            if !reversed && before != h.stamp() {
                let back = press(&mut h, K::PageUp);
                assert_eq!(back.candidates, previous.candidates);
                assert_eq!(h.reading_navigation().unwrap().page, page);
                assert_eq!(before, h.stamp());
                assert_eq!(press(&mut h, K::Tab).candidates, r.candidates);
                reversed = true;
            }
        }
        assert!(h.session().scroll(true).is_none());
        assert!(seen.contains("西安"));
        let revision = h.view().publication_revision;
        assert_eq!(
            h.handle(
                &Request::Page {
                    session: 1,
                    delta: 1
                },
                access
            )
            .publication_revision,
            revision
        );
        let restart = Request::V1 {
            session: 1,
            op: Op::Readings,
        };
        let mut r = h.handle(&restart, access);
        assert!(h.reading_navigation().is_some());
        assert!(press(&mut h, K::Esc).preedit.is_empty());
        assert!(h.reading_navigation().is_none());
        for c in "xian".chars() {
            press(&mut h, K::Letter(c));
        }
        let old = r.publication_revision;
        r = h.handle(&restart, access);
        assert_ne!(old, r.publication_revision);
        for _ in 0..10000 {
            if let Some(slot) = r.candidates.iter().position(|word| word == "西安") {
                let pick = |publication_revision| Request::PickAt {
                    session: 1,
                    slot,
                    publication_revision,
                };
                assert!(h.handle(&pick(old), access).commits.is_empty());
                assert_eq!(
                    h.handle(&pick(r.publication_revision), access).commits,
                    ["西安"]
                );
                return;
            }
            let next = h.handle(
                &Request::Page {
                    session: 1,
                    delta: 1,
                },
                access,
            );
            assert_ne!(next.publication_revision, r.publication_revision);
            r = next;
        }
        panic!("西安 unreachable via Request::Page");
    }
    #[test]
    #[ignore = "V1_READINGS_FIXTURE=signed generation with test.pub"]
    fn selected_reading_requires_current_range_and_permission() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_READINGS_FIXTURE").unwrap());
        let g = Releases::test_fixture(&path).unwrap();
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
                left: lueying_protocol::ContextText::Known(String::new()),
                sequence,
                epoch: 1,
                anchor_revision: 9,
                ..Default::default()
            },
        };
        let snapshot = op(Op::Snapshot {
            document: 8,
            anchor: 9,
            position: 11,
            revision: 20,
        });
        for case in [
            "accepted", "word", "phrase", "space", "partial", "cancel", "focus", "learn",
            "personal", "stale", "unknown", "private", "reprobe", "domain",
        ] {
            let mut h = Service::new(&g, 1, 2, 3);
            h.output_mode(false, true, true, "one");
            h.handle(&context(WirePrivacyState::Normal, 1), access);
            h.handle(&snapshot, access);
            let (raw, text, reading) = if case == "phrase" {
                (
                    "jintiantianqihenhao",
                    "今天天气很好",
                    "jin'tian'tian'qi'hen'hao",
                )
            } else if case == "word" {
                ("nihaoma", "你好吗", "ni'hao'ma")
            } else {
                ("nihao", "你好", "ni'hao")
            };
            for c in raw.chars() {
                h.handle(&key(K::Letter(c)), access);
            }
            let slot = h
                .view()
                .candidates
                .iter()
                .position(|s| s == text)
                .unwrap_or_else(|| panic!("{raw}: {:?}", h.view().candidates));
            if case == "phrase" {
                let a = &h.session().visible_actions()[slot];
                assert!(a.evidence.len() > 1, "{a:?}");
            }
            let len = text.encode_utf16().count() as u32;
            let choose = if case == "space" {
                K::Space
            } else {
                K::Digit(slot as u8 + 1)
            };
            let r = h.handle(&key(choose), access);
            assert_eq!(r.commits, [text]);
            assert_eq!(h.facts(), 0);
            let part = RangePart {
                id: r.commit_parts[0].commit_id,
                ordinal: 0,
                utf16_len: len,
                status: if case == "partial" {
                    WireWriteProof::AppliedPartial
                } else {
                    WireWriteProof::Applied
                },
                document: 8,
                revision: 21,
                anchor: 9,
                start: 11,
                end: 11 + len,
            };
            let ack = op(Op::Applied {
                meta: r.commit_batch.unwrap(),
                parts: vec![part.clone()],
            });
            let mut live = access;
            match case {
                "focus" => live.select = false,
                "learn" => live.learn = false,
                "personal" => live.personal = false,
                "stale" => {
                    h.handle(
                        &context(WirePrivacyState::Normal, 1),
                        Grant {
                            learn: false,
                            ..access
                        },
                    );
                }
                "cancel" => {
                    h.handle(&op(Op::CancelWrite), access);
                }
                "unknown" => {
                    h.handle(&context(WirePrivacyState::Unknown, 2), access);
                }
                "private" => {
                    h.handle(&context(WirePrivacyState::Private, 2), access);
                }
                "reprobe" => {
                    h.handle(&snapshot, access);
                }
                "domain" => h.output_mode(false, true, true, "two"),
                _ => {}
            }
            h.handle(&ack, live);
            h.handle(&ack, access);
            assert!(h.pending.is_none());
            let accepted = matches!(case, "accepted" | "word" | "phrase");
            assert_eq!(h.facts(), usize::from(accepted), "{case}");
            if accepted {
                let backup = h.bridge.export_backup();
                assert_eq!(backup.auto_facts[0].canonical_key, reading);
                assert_eq!(
                    backup.auto_facts[0].kind == profile::AutoFactKind::Phrase,
                    case == "phrase"
                );
                assert_eq!(backup.auto_facts[0].count, 1);
                let mut foreign = part.clone();
                foreign.anchor += 1;
                h.handle(&op(Op::Undo(foreign)), access);
                assert_eq!(h.facts(), 1);
                h.handle(&op(Op::Undo(part)), access);
                h.handle(&ack, access);
                assert_eq!(h.facts(), 0);
            }
        }
    }
    #[test]
    #[ignore = "signed local fixture"]
    fn service_matrix() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("stat");
        let g = Releases::test_fixture(&path).unwrap();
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
                left: lueying_protocol::ContextText::Known(String::new()),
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
        let actions = h.session().visible_actions();
        assert!(actions.iter().all(|a| a.display.chars().count() <= 2
            || matches!(
                a.quality.reason,
                lueying_core::v1::Reason::Dictionary | lueying_core::v1::Reason::DictionaryLater
            )));
        let slot = actions.iter().position(|a| &*a.display == "你好").unwrap();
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

    #[test]
    #[ignore = "local fixtures and isolated subprocess"]
    fn restart_matrix() {
        if std::env::var_os("V1_CHILD_DB").is_none() {
            let tmp = tempfile::tempdir().unwrap();
            for phase in ["first", "second", "undo", "delete", "empty"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["restart_matrix", "--ignored", "--nocapture"])
                    .env_remove("LUEYING_V1_IMPORT")
                    .env("V1_CHILD_DB", tmp.path().join("db"))
                    .env("V1_PHASE", phase)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{phase}: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }
        use crate::memory_store::MemoryStore;
        let path = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("stat");
        let mut mgr = Releases::test_fixture(&path).unwrap();
        let db = std::path::PathBuf::from(std::env::var_os("V1_CHILD_DB").unwrap());
        #[cfg(windows)]
        let store = MemoryStore::new(db);
        #[cfg(not(windows))]
        let store = MemoryStore::with_protector(
            db,
            Box::new(crate::memory_store::test_support::envelope(9)),
        );
        std::sync::Arc::get_mut(&mut mgr).unwrap().personal =
            personal::Personal::open(store).unwrap();
        let phase = std::env::var("V1_PHASE").unwrap();
        let mut h = Service::new(&mgr, 1, 2, 3);
        let access = Grant {
            select: true,
            personal: true,
            learn: true,
            context: true,
            ..Default::default()
        };
        let key = |key| Request::Key { session: 1, key };
        let op = |op| Request::V1 { session: 1, op };
        h.output_mode(
            false,
            true,
            true,
            if phase == "undo" { "other" } else { "app" },
        );
        h.handle(
            &Request::Context {
                session: 1,
                payload: ContextPayload {
                    epoch: 1,
                    sequence: 1,
                    privacy: WirePrivacyState::Normal,
                    left: lueying_protocol::ContextText::Known(String::new()),
                    anchor_revision: 1,
                    ..Default::default()
                },
            },
            access,
        );
        h.handle(
            &op(Op::Snapshot {
                document: 1,
                revision: 2,
                anchor: 1,
                position: 10,
            }),
            access,
        );
        let before = h.bridge.export_backup();
        match phase.as_str() {
            "first" => assert!(before.auto_facts.is_empty()),
            "second" => assert!(!before.auto_facts[0].promoted),
            "undo" => assert!(before.auto_facts[0].promoted),
            "delete" => {
                assert_eq!(before.recent_commits.len(), 2);
                h.delete_auto();
                return;
            }
            "empty" => {
                assert!(before.auto_facts.is_empty() && before.deletion_watermark.0 > 0);
                return;
            }
            _ => panic!(),
        }
        h.handle(&key(K::Letter('n')), access);
        let page = h.handle(&key(K::Letter('i')), access);
        let i = page.candidates.iter().position(|s| s == "你").unwrap();
        let write = h.handle(&key(K::Digit(i as u8 + 1)), access);
        let part = RangePart {
            id: write.commit_parts[0].commit_id,
            ordinal: 0,
            utf16_len: 1,
            status: WireWriteProof::Applied,
            document: 1,
            revision: 3,
            anchor: 1,
            start: 10,
            end: 11,
        };
        for k in [
            K::Letter('n'),
            K::PageDown,
            K::Backspace,
            K::Esc,
            K::Letter('i'),
        ] {
            h.handle(&key(k), access);
        }
        assert_eq!(h.deferred.len(), 5);
        let r = h.handle(
            &op(Op::Applied {
                meta: write.commit_batch.unwrap(),
                parts: vec![part.clone()],
            }),
            access,
        );
        assert_eq!(r.preedit, "i");
        assert!(
            h.last.is_some(),
            "missing confirmed write {:?} {}",
            mgr.profile_status(),
            h.bridge.writer().recent_commit_count()
        );
        if phase == "undo" {
            h.handle(&op(Op::Undo(part)), access);
        }
        h.fence();
        mgr.personal.barrier();
        assert!(mgr.profile_status().1.is_process_crash_safe());
    }

    #[test]
    #[ignore = "signed fixture"]
    fn interaction_matrix() {
        let path = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("stat");
        let mgr = Releases::test_fixture(&path).unwrap();
        let mut h = Service::new(&mgr, 1, 2, 3);
        let press = |h: &mut Service, key| {
            h.handle(
                &Request::Key { session: 1, key },
                Grant {
                    select: true,
                    ..Default::default()
                },
            )
        };
        for (c, out) in [(',', "，"), ('"', "“"), ('"', "”")] {
            assert_eq!(press(&mut h, K::Punct(c)).commits, [out]);
        }
        h.output_mode(true, true, true, "app");
        assert_eq!(press(&mut h, K::Digit(3)).commits, ["３"]);
        assert_eq!(press(&mut h, K::Space).commits, ["　"]);
        h.output_mode(false, true, true, "app");
        let mut st = h.stamp();
        st.raw = "x".repeat(79).into();
        st.cursor = 79;
        h.reset(st);
        h.c = mgr.current().begin(h.stamp());
        assert_eq!(press(&mut h, K::Letter('x')).preedit.len(), 80);
        press(&mut h, K::Left);
        let refused = press(&mut h, K::Letter('z'));
        assert_eq!(refused.preedit, "x".repeat(80));
        assert_eq!(refused.ext.unwrap().error, "v1-input-limit");
        press(&mut h, K::End);
        let r = press(&mut h, K::Letter('z'));
        assert_eq!(r.commits, ["x".repeat(80)]);
        assert_eq!(r.preedit, "z");
    }
}

#[cfg(all(test, debug_assertions))]
mod c3_tests;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
