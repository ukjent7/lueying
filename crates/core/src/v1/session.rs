use super::*;
pub use lueying_protocol::v1::{Origin, PageTicket};
use std::{collections::VecDeque, sync::Arc};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;
type Result<T> = std::result::Result<T, Stale>;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Intent {
    Type(char),
    Backspace,
    Move(usize),
    Delete,
    SegmentBackspace,
    SegmentDelete,
    SegmentLeft,
    SegmentRight,
    Literal,
    Flush {
        suffix: String,
        restart: Option<char>,
    },
    Readings,
    Cancel,
    View(PageTicket),
    Scroll(PageTicket, usize),
    Select(PageTicket),
    SelectAndSpace(PageTicket),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub request: RequestId,
    pub vk: u16,
    pub scan: u16,
    pub modifiers: u16,
    pub repeat: u16,
    pub origin: Origin,
    pub intent: Intent,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanToken {
    pub(crate) connection: ConnectionId,
    pub(crate) instance: InstanceId,
    pub(crate) generation: u64,
    pub(crate) request: RequestId,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effects {
    Edit,
    View,
    Write(Box<Batch>),
    Passthrough,
}
#[derive(Debug)]
pub struct Plan {
    pub token: PlanToken,
    event: Event,
    before: InputStamp,
    next: InputStamp,
    pub effects: Effects,
}
// A previous slice is outside this slice's local index space.
const PREVIOUS_SLICE: usize = usize::MAX;
struct PreviousSlice {
    after: Option<Cursor>,
    last_page: usize,
}
pub struct Session {
    pub(super) stamp: InputStamp,
    generation: u64,
    request: RequestId,
    page_id: PageId,
    viewport: ViewportGen,
    highlight: usize,
    window: std::ops::Range<usize>,
    reset_gen: u64,
    page: Option<FrozenPage>,
    previous: Vec<PreviousSlice>,
    land_at_end: bool,
    pub(super) pending: Option<Batch>,
    pub(super) chain: AnchorChain,
    pub(super) recovering: bool,
}
impl Session {
    pub fn new(stamp: InputStamp) -> Result<Self> {
        Self::with_watermark(stamp, 0)
    }
    /// Replay adapters seed the generation from the existing publication.
    pub fn with_watermark(stamp: InputStamp, watermark: u64) -> Result<Self> {
        RawPos::new(&stamp.raw, stamp.cursor).ok_or(Stale)?;
        Ok(Self {
            stamp,
            generation: watermark,
            request: RequestId(0),
            page_id: PageId(0),
            viewport: ViewportGen(0),
            highlight: 0,
            window: 0..0,
            reset_gen: 0,
            page: None,
            previous: Vec::new(),
            land_at_end: false,
            pending: None,
            chain: Default::default(),
            recovering: false,
        })
    }
    pub fn stamp(&self) -> &InputStamp {
        &self.stamp
    }
    pub fn next_request(&self) -> Option<RequestId> {
        self.request.0.checked_add(1).map(RequestId)
    }
    pub fn pending(&self) -> Option<&Batch> {
        self.pending.as_ref()
    }
    pub fn recovering(&self) -> bool {
        self.recovering
    }
    /// Compact only after an authorized snapshot proves which segments echoed.
    pub fn context(&mut self, snapshot: Snapshot) -> Option<String> {
        if !self.stamp.grant.context
            || self.recovering
            || snapshot.document != self.stamp.document
            || snapshot.anchor != self.stamp.anchor
        {
            return None;
        }
        if self.chain.is_empty()
            && (snapshot.end != self.stamp.utf16_pos || snapshot.revision != self.stamp.revision)
        {
            return None;
        }
        self.chain.context(snapshot)
    }
    /// Absolute selected index. Paging moves only the window, so the
    /// highlight may sit outside it until the user returns or navigates.
    pub fn highlight(&self) -> Option<usize> {
        self.page.as_ref()?.items.get(self.highlight)?;
        Some(self.highlight)
    }
    pub fn install(&mut self, page: FrozenPage) -> Result<()> {
        if self.pending.is_some()
            || self.recovering
            || page.stamp != self.stamp
            || !self.stamp.grant.select
        {
            return Err(Stale);
        }
        self.bump()?;
        self.page_id = PageId(self.generation);
        self.viewport = ViewportGen(self.generation);
        let start = if self.land_at_end && page.items.len() > page.first_len {
            page.first_len + (page.items.len() - page.first_len - 1) / 5 * 5
        } else {
            0
        };
        self.land_at_end = false;
        self.highlight = start;
        self.window = if start == 0 {
            0..page.first_len
        } else {
            start..page.items.len()
        };
        self.page = Some(page);
        Ok(())
    }
    fn bump(&mut self) -> Result<()> {
        self.generation = self.generation.checked_add(1).ok_or(Stale)?;
        Ok(())
    }
    pub fn ticket(&self, index: usize) -> Option<PageTicket> {
        if !self.window.contains(&index) {
            return None;
        }
        self.page.as_ref()?.items.get(index)?;
        Some(self.viewport_ticket(index))
    }
    fn viewport_ticket(&self, index: usize) -> PageTicket {
        PageTicket {
            connection: self.stamp.connection.0,
            instance: self.stamp.instance.0,
            page_id: self.page_id.0,
            viewport_gen: self.viewport.0,
            index,
        }
    }
    pub fn window(&self) -> std::ops::Range<usize> {
        if self.page.is_some() {
            self.window.clone()
        } else {
            0..0
        }
    }
    pub fn visible_actions(&self) -> &[Action] {
        self.page
            .as_ref()
            .map_or(&[], |p| &p.items[self.window.clone()])
    }
    /// Same slots as visible_actions. For competing cuts, also expose the
    /// exact remainder after selection (including "" for a complete write).
    /// Compare across windows: the other cut may be on a later page.
    pub fn visible_with_cut_hints(&self) -> impl Iterator<Item = (&Action, Option<&str>)> {
        let all = self.page.as_ref().map_or(&[][..], FrozenPage::items);
        self.visible_actions().iter().map(move |a| {
            let hint = a.rest(&self.stamp.raw).filter(|_| {
                all.iter()
                    .any(|b| b.display == a.display && b.cut().is_some() && b.cut() != a.cut())
            });
            (a, hint)
        })
    }
    /// One-based visible page across scan boundaries. An empty scan occupies
    /// one page, so consecutive empty windows still show progress.
    pub fn reading_page(&self) -> Option<usize> {
        if !matches!(self.stamp.goal, Goal::Readings { .. }) {
            return None;
        }
        let page = self.page.as_ref()?;
        let local = if self.window.start == 0 {
            1
        } else {
            2 + (self.window.start - page.first_len) / 5
        };
        Some(self.previous.last().map_or(0, |p| p.last_page) + local)
    }
    /// Scroll tickets bind to the viewport even for an empty scan. Only
    /// ticket() can authorize a candidate selection or highlight.
    pub fn scroll(&self, forward: bool) -> Option<Intent> {
        let page = self.page.as_ref()?;
        let start = if forward {
            if self.window.end == page.items.len() && page.next.is_none() {
                return None;
            }
            self.window.end
        } else if self.window.start == 0 {
            if self.previous.is_empty() {
                return None;
            }
            PREVIOUS_SLICE
        } else if self.window.start <= page.first_len {
            0
        } else {
            self.window.start.saturating_sub(5).max(page.first_len)
        };
        Some(Intent::Scroll(
            self.viewport_ticket(self.window.start),
            start,
        ))
    }
    fn lookup(&self, t: PageTicket) -> Result<&Action> {
        if self.ticket(t.index) != Some(t) {
            return Err(Stale);
        }
        let a = &self.page.as_ref().ok_or(Stale)?.items[t.index];
        a.valid(&self.stamp).then_some(a).ok_or(Stale)
    }
    /// Trusted resnapshot after a document change, privacy fence or recovery.
    pub fn reset(&mut self, stamp: InputStamp) -> Result<()> {
        if stamp.instance != self.stamp.instance
            || stamp.connection != self.stamp.connection
            || stamp.grant.epoch < self.stamp.grant.epoch
            || stamp.deletion < self.stamp.deletion
            || !stamp.raw.is_char_boundary(stamp.cursor)
        {
            return Err(Stale);
        }
        self.bump()?;
        self.reset_gen = self.generation;
        self.stamp = stamp;
        self.page = None;
        self.previous.clear();
        self.land_at_end = false;
        self.pending = None;
        self.chain = Default::default();
        self.recovering = false;
        Ok(())
    }
}
pub fn reduce(s: &Session, event: Event, grant: Grant) -> Result<Plan> {
    if event.origin != Origin::Keyboard
        && !matches!(
            event.intent,
            Intent::Select(_) | Intent::View(_) | Intent::Scroll(..)
        )
    {
        return Err(Stale);
    }
    if grant != s.stamp.grant
        || !grant.select
        || s.pending.is_some()
        || s.recovering
        || event.request <= s.request
    {
        return Err(Stale);
    }
    let mut next = s.stamp.clone();
    let token = PlanToken {
        connection: next.connection,
        instance: next.instance,
        generation: s.generation.checked_add(1).ok_or(Stale)?,
        request: event.request,
    };
    let effects = match event.intent {
        Intent::Scroll(t, start) => {
            let page = s.page.as_ref().ok_or(Stale)?;
            if start == PREVIOUS_SLICE || start == page.items.len() {
                if s.scroll(start != PREVIOUS_SLICE) != Some(event.intent.clone()) {
                    return Err(Stale);
                }
                let Goal::Readings { after, .. } = &mut next.goal else {
                    return Err(Stale);
                };
                *after = if start == PREVIOUS_SLICE {
                    s.previous.last().ok_or(Stale)?.after
                } else {
                    Some(page.next.ok_or(Stale)?)
                };
                Effects::Edit
            } else {
                s.lookup(t)?;
                if start >= page.items.len() || start != 0 && start < page.first_len {
                    return Err(Stale);
                }
                Effects::View
            }
        }
        Intent::View(t) => {
            s.lookup(t)?;
            Effects::View
        }
        Intent::Select(t) | Intent::SelectAndSpace(t) => {
            let a = s.lookup(t)?;
            let (out, cut) = match &a.effect {
                Effect::Write { out, cut } => (out.clone(), cut.byte()),
                Effect::InsertPrediction(out) => (out.clone(), 0),
                Effect::Literal => (next.raw.clone(), next.raw.len()),
                _ => return Err(Stale),
            };
            next.raw = next.raw[cut..].into();
            next.cursor = next.cursor.saturating_sub(cut);
            next.goal = Goal::Compose;
            Effects::Write(Box::new(Batch::build(
                &s.stamp,
                token,
                Some(a),
                out,
                matches!(event.intent, Intent::SelectAndSpace(_)),
            )?))
        }
        Intent::Flush {
            ref suffix,
            restart,
        } => {
            let out = format!("{}{suffix}", next.raw);
            if out.is_empty() || suffix.len() > 16 || restart.is_some_and(|c| !c.is_ascii_graphic())
            {
                return Err(Stale);
            }
            next.raw = restart.into_iter().collect::<String>().into();
            next.cursor = next.raw.len();
            next.goal = Goal::Compose;
            Effects::Write(Box::new(Batch::build(
                &s.stamp,
                token,
                None,
                out.into(),
                false,
            )?))
        }
        Intent::Literal => {
            if next.raw.is_empty() {
                return Err(Stale);
            }
            let out = std::mem::take(&mut next.raw);
            next.cursor = 0;
            next.goal = Goal::Compose;
            Effects::Write(Box::new(Batch::build(&s.stamp, token, None, out, false)?))
        }
        Intent::Readings => {
            next.goal = Goal::Readings {
                span: RawRange::new(&next.raw, 0, next.raw.len()).ok_or(Stale)?,
                split: SplitConstraint::Any,
                after: None,
            };
            Effects::Edit
        }
        Intent::Backspace | Intent::SegmentBackspace if next.cursor == 0 => Effects::Passthrough,
        Intent::Delete | Intent::SegmentDelete if next.cursor == next.raw.len() => {
            Effects::Passthrough
        }
        Intent::SegmentLeft if next.cursor == 0 => Effects::Passthrough,
        Intent::SegmentRight if next.cursor == next.raw.len() => Effects::Passthrough,
        Intent::Move(i) if i == next.cursor => Effects::Passthrough,
        Intent::Cancel if next.raw.is_empty() => Effects::Passthrough,
        _ => {
            let mut raw = next.raw.to_string();
            match event.intent {
                Intent::Move(i) => {
                    if !raw.is_char_boundary(i) {
                        return Err(Stale);
                    }
                    next.cursor = i;
                }
                Intent::Delete => {
                    if next.cursor < raw.len() {
                        raw.remove(next.cursor);
                    }
                }
                Intent::Type(c) => {
                    raw.insert(next.cursor, c);
                    next.cursor += c.len_utf8()
                }
                Intent::Backspace => {
                    let i = raw[..next.cursor]
                        .char_indices()
                        .next_back()
                        .ok_or(Stale)?
                        .0;
                    raw.remove(i);
                    next.cursor = i
                }
                Intent::SegmentBackspace => {
                    let start =
                        lueying_dict::syllables::previous_segment_boundary(&raw, next.cursor);
                    raw.replace_range(start..next.cursor, "");
                    next.cursor = start;
                }
                Intent::SegmentDelete => {
                    let end = lueying_dict::syllables::next_segment_boundary(&raw, next.cursor);
                    raw.replace_range(next.cursor..end, "");
                }
                Intent::SegmentLeft => {
                    next.cursor =
                        lueying_dict::syllables::previous_segment_boundary(&raw, next.cursor);
                }
                Intent::SegmentRight => {
                    next.cursor = lueying_dict::syllables::next_segment_boundary(&raw, next.cursor);
                }
                Intent::Cancel => {
                    raw.clear();
                    next.cursor = 0
                }
                _ => unreachable!(),
            }
            next.raw = raw.into();
            next.goal = Goal::Compose;
            Effects::Edit
        }
    };
    Ok(Plan {
        token,
        event,
        before: s.stamp.clone(),
        next,
        effects,
    })
}
/// Test cache lives outside the committed state. Only the matching key-down
/// can consume it. Queued events share one FIFO across all input sources.
#[derive(Default)]
pub struct Dispatcher {
    draft: Option<Arc<Plan>>,
    queue: VecDeque<(ConnectionId, InstanceId, u64, Event)>,
    last: u64,
}
impl Dispatcher {
    pub fn test(&mut self, s: &Session, e: Event) -> Result<Arc<Plan>> {
        if let Some(p) = &self.draft
            && p.event == e
            && p.before == s.stamp
            && p.token.instance == s.stamp.instance
            && Some(p.token.generation) == s.generation.checked_add(1)
            && !s.recovering
        {
            return Ok(p.clone());
        }
        if self
            .draft
            .as_ref()
            .is_some_and(|p| p.event.request == e.request && p.event != e)
        {
            return Err(Stale);
        }
        self.last = self.last.max(e.request.0);
        let p = Arc::new(reduce(s, e, s.stamp.grant)?);
        self.draft = Some(p.clone());
        Ok(p)
    }
    pub fn enqueue(&mut self, s: &Session, mut event: Event) -> Result<RequestId> {
        self.last = self.last.max(s.request.0).checked_add(1).ok_or(Stale)?;
        event.request = RequestId(self.last);
        self.queue
            .push_back((s.stamp.connection, s.stamp.instance, s.reset_gen, event));
        Ok(RequestId(self.last))
    }
    pub fn next(&mut self, s: &mut Session) -> Option<Result<Effects>> {
        if s.pending.is_some() || s.recovering {
            return None;
        }
        let (connection, instance, reset_gen, e) = self.queue.pop_front()?;
        if connection != s.stamp.connection
            || instance != s.stamp.instance
            || reset_gen != s.reset_gen
        {
            return Some(Err(Stale));
        }
        Some(
            self.test(s, e.clone())
                .and_then(|p| self.accept(s, p.token, &e)),
        )
    }
    pub fn discard(&mut self) {
        self.draft = None;
        self.queue.clear()
    }
    pub fn accept(&mut self, s: &mut Session, token: PlanToken, event: &Event) -> Result<Effects> {
        let p = self.draft.as_ref().ok_or(Stale)?;
        if p.token != token
            || p.before != s.stamp
            || &p.event != event
            || s.stamp.instance != token.instance
            || s.generation.checked_add(1) != Some(token.generation)
            || s.pending.is_some()
            || s.recovering
        {
            return Err(Stale);
        }
        s.bump()?;
        s.request = token.request;
        if let Intent::Scroll(_, start) = event.intent
            && p.effects == Effects::Edit
        {
            s.land_at_end = start == PREVIOUS_SLICE;
            if s.land_at_end {
                s.previous.pop();
            } else if let Goal::Readings { after, .. } = s.stamp.goal {
                s.previous.push(PreviousSlice {
                    after,
                    last_page: s.reading_page().expect("validated readings scroll"),
                });
            }
            s.page = None;
            s.stamp = p.next.clone();
        } else if let Intent::Scroll(_, start) = event.intent {
            let page = s.page.as_ref().expect("validated page");
            s.window = if start == 0 {
                0..page.first_len
            } else {
                start..page.items.len().min(start.saturating_add(5))
            };
            // Paging is view-only: keep the absolute highlight unless it
            // no longer names an item on this page.
            if page.items.get(s.highlight).is_none() {
                s.highlight = start;
            }
            s.viewport = ViewportGen(s.generation);
        } else if let Intent::View(t) = event.intent {
            s.highlight = t.index;
            s.viewport = ViewportGen(s.generation)
        } else if p.effects != Effects::Passthrough {
            // A passthrough key changed nothing: keep stamp, page and view.
            s.page = None;
            s.previous.clear();
            s.land_at_end = false;
            s.stamp = p.next.clone()
        }
        if let Effects::Write(b) = &p.effects {
            s.pending = Some((**b).clone())
        }
        let result = p.effects.clone();
        self.draft = None;
        Ok(result)
    }
}
