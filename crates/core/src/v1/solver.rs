#[cfg(feature = "e1-export")]
pub mod e1;
mod initials;
#[path = "policy.rs"]
pub(crate) mod policy;
mod spelling;
mod surface;
use self::policy::V1Policy;
use super::{
    brain_stat::{Proposer, initial, token},
    channel::*,
    incremental::{Snapshot, reusable},
    *,
};
use lueying_dict::v1 as dict;
use std::{cell::RefCell, cmp::Reverse, collections::HashMap};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ends {
    All,
    Short,
    Calibrated,
    Margin,
}

impl Ends {
    #[inline]
    fn emits_terminals(self) -> bool {
        !matches!(self, Self::All)
    }

    #[inline]
    fn protects_short(self) -> bool {
        matches!(self, Self::Short | Self::Margin)
    }

    #[inline]
    fn measures_margin(self) -> bool {
        matches!(self, Self::Margin)
    }

    #[inline]
    fn calibrated(self) -> bool {
        matches!(self, Self::Calibrated)
    }
}

#[allow(clippy::too_many_arguments)] // flat bucket features; keep hot-path positional signature
pub(super) fn bucket(
    q: &Query,
    width: usize,
    source: u64,
    complete: bool,
    approx: bool,
    edited: bool,
    alias: bool,
    english: bool,
    more: bool,
) -> BucketId {
    policy::bucket(
        q, width, source, complete, approx, edited, alias, english, more,
    )
}

// Each of these scalars contributes one independent visible grapheme.
fn plain_han(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x9fff | 0x20000..=0x2a6df | 0x2a700..=0x2b81e | 0x2b820..=0x2cead)
}
#[derive(Clone, Default)]
struct Path {
    han_len: Option<usize>,
    text: String,
    ev: Vec<Evidence>,
    g: i64,
    h: StateRef,
    brain_state: BrainState,
    hint: i32,
    conflict: dict::ConflictState,
    alias: bool,
    edited: bool,
    approx: bool,
    spelling: Option<initials::Spelling>,
    aux: usize,
    source: u64,
    pin: Option<u32>,
    english: bool,
}
#[derive(Clone)]
enum EdgeText {
    Inline([u8; 22], u8),
    Heap(String),
}
impl EdgeText {
    #[inline]
    fn from_char(c: char) -> Self {
        let mut buf = [0u8; 22];
        let len = c.encode_utf8(&mut buf).len() as u8;
        Self::Inline(buf, len)
    }
    #[inline]
    fn from_str(s: &str) -> Self {
        if s.len() <= 22 {
            let mut buf = [0u8; 22];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self::Inline(buf, s.len() as u8)
        } else {
            Self::Heap(s.to_owned())
        }
    }
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Inline(buf, len) => std::str::from_utf8(&buf[..*len as usize]).unwrap(),
            Self::Heap(s) => s.as_str(),
        }
    }
}
impl std::ops::Deref for EdgeText {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}
#[derive(Clone)]
enum EdgeIds {
    Inline([u16; 8], u8),
    Heap(Vec<u16>),
}
impl EdgeIds {
    #[inline]
    fn empty() -> Self {
        Self::Inline([0; 8], 0)
    }
    #[inline]
    fn one(id: u16) -> Self {
        Self::Inline([id, 0, 0, 0, 0, 0, 0, 0], 1)
    }
    #[inline]
    fn from_slice(s: &[u16]) -> Self {
        if s.len() <= 8 {
            let mut buf = [0u16; 8];
            buf[..s.len()].copy_from_slice(s);
            Self::Inline(buf, s.len() as u8)
        } else {
            Self::Heap(s.to_vec())
        }
    }
}
impl std::ops::Deref for EdgeIds {
    type Target = [u16];
    #[inline]
    fn deref(&self) -> &[u16] {
        match self {
            Self::Inline(buf, len) => &buf[..*len as usize],
            Self::Heap(v) => v.as_slice(),
        }
    }
}
#[derive(Clone)]
struct ArcEdge {
    start: usize,
    end: usize,
    text: EdgeText,
    ids: EdgeIds,
    prior: Option<u16>,
    cost: i32,
    kind: ChannelKind,
    source: u64,
    pin: Option<u32>,
    /// Absolute raw end of every character's own reading, when the channel
    /// knows it (exact and abbreviated syllable walks). Zero
    /// means unknown: that character is attributed to the whole edge end.
    /// Learned per-character scores are conditioned on this position, which
    /// is the position the GPU exporter trains each character at.
    ends: [u8; 8],
}
const NO_ENDS: [u8; 8] = [0; 8];
fn reading_id(ids: &[u16]) -> ReadingSeqId {
    ReadingSeqId(
        ids.iter()
            .fold(0u64, |h, &s| h.wrapping_mul(521) + u64::from(s)),
    )
}

impl ArcEdge {
    fn evidence(&self, q: &Query, lex: &Lexicon) -> Option<Evidence> {
        let span = self.span(q.raw);
        let typed = KeySeqId(id(span.slice(q.raw)?));
        let reading = (!self.ids.is_empty()).then(|| ReadingEvidence {
            id: reading_id(&self.ids),
            aligned: self.alignment(q, lex, typed).map(Into::into),
        });
        let tier = if self.source == 4 {
            Tier::Manual
        } else {
            Tier::Regular
        };
        let mut ev = evidence(span, q.stamp.scope, tier, self.source, reading);
        ev.typed = typed;
        Some(ev)
    }

    fn alignment(&self, q: &Query, lex: &Lexicon, typed: KeySeqId) -> Option<AlignedReading> {
        if !q.grant.learn
            || !matches!(self.source, 1 | 2)
            || self.kind != ChannelKind::Exact
            || self.cost != 0
            || self.ids.len() != self.text.chars().count()
        {
            return None;
        }
        let mut start = self.start;
        let mut rows = Vec::with_capacity(self.ids.len());
        for (i, (ch, &syl)) in self.text.chars().zip(self.ids.iter()).enumerate() {
            // Single-character edges prove their own end. Multi-character
            // edges need every walk endpoint, never char_end's scoring fallback.
            let end = if self.ids.len() == 1 {
                u8::try_from(self.end).ok()?
            } else {
                *self.ends.get(i)?
            };
            let syllable = lex.canonical.get(usize::from(syl))?;
            if usize::from(end) <= start || syllable.is_empty() {
                return None;
            }
            rows.push(AlignedChar {
                ch,
                syllable: syllable.clone(),
                end,
            });
            start = usize::from(end);
        }
        if start != self.end {
            return None;
        }
        Some(AlignedReading {
            scheme: q.scheme,
            typed,
            rows: rows.into_boxed_slice(),
        })
    }
    #[inline]
    fn char_end(&self, i: usize) -> usize {
        match self.ends.get(i) {
            Some(&v) if v != 0 => v as usize,
            _ => self.end,
        }
    }
    // PYD4 stores 255 * ln(freq) / ln(max_freq). In clean LYM units
    // (512/nat) the historical unigram log prior is ~36*q - 10800.
    fn log_prior(q: u16) -> i64 {
        36 * i64::from(q) - 10800
    }

    // Shrink a backed-off word toward that prior once, never add both
    // likelihoods or penalize stronger contextual evidence.
    fn lexical_gain(&self, local: i64) -> i64 {
        self.prior
            .map_or(0, |q| (Self::log_prior(q) - local).max(0) / 2)
    }

    const CHARACTER_HEAD: usize = 16;

    fn unconditional_chars(&self, initial: usize) -> usize {
        if self.start == 0 && self.kind == ChannelKind::Abbreviation {
            initial
        } else {
            Self::CHARACTER_HEAD
        }
    }

    // Bound phrase proposals separately from character successors.
    fn parent_limit(&self) -> usize {
        if self.source == 2 && self.kind == ChannelKind::Abbreviation {
            V1Policy::ABBREVIATION_PARENT_LIMIT
        } else {
            usize::MAX
        }
    }
    fn span(&self, raw: &str) -> RawRange {
        RawRange::new(raw, self.start, self.end).unwrap()
    }
}

type Column = Vec<Path>;

// One extra batch of *already scored* rows may replace dominated walks.
// Never expand extra edges or grow the state budget to fill duplicate slots.
// Both traversals still protect the first member of every class past this cut.
fn scan_limit(beam: usize, merge: bool) -> usize {
    if merge { 2 * beam } else { beam }
}

struct Cached {
    key: Snapshot,
    raw: String,
    cols: Vec<Column>,
    abbr: Vec<Vec<ArcEdge>>,
}
#[derive(Clone, PartialEq, Eq)]
enum Resume {
    Personal(usize),
    Installed(Option<dict::Cursor>),
}
const TICKETS_MAX_ENTRIES: usize = 8192;
const TICKETS_SHRINK_THRESHOLD: usize = 1024;
#[derive(Default)]
struct Tickets {
    key: Option<(InputStamp, Epoch, Option<ProfileId>)>,
    seq: u64,
    map: HashMap<Cursor, Resume>,
    // Replaying a slice (PageUp) returns the same successor without a
    // linear search through every earlier dictionary position.
    steps: HashMap<(Option<Cursor>, u32), Cursor>,
    // Insertion order of map keys, for bounded FIFO eviction.
    order: std::collections::VecDeque<Cursor>,
}
impl Tickets {
    fn clear(&mut self) {
        self.key = None;
        self.map.clear();
        self.steps.clear();
        self.order.clear();
        if self.map.capacity() > TICKETS_SHRINK_THRESHOLD {
            self.map = HashMap::new();
        }
        if self.steps.capacity() > TICKETS_SHRINK_THRESHOLD {
            self.steps = HashMap::new();
        }
        if self.order.capacity() > TICKETS_SHRINK_THRESHOLD {
            self.order = std::collections::VecDeque::new();
        }
    }
    fn insert(&mut self, step: (Option<Cursor>, u32), resume: Resume) -> Cursor {
        if let Some(&k) = self.steps.get(&step) {
            return k;
        }
        self.seq = self.seq.checked_add(1).unwrap();
        let k = Cursor(self.seq);
        self.steps.insert(step, k);
        self.map.insert(k, resume);
        self.order.push_back(k);
        while self.map.len() > TICKETS_MAX_ENTRIES {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&old);
            self.steps.retain(|_, v| *v != old);
        }
        k
    }
}
#[derive(Default)]
struct LmStampCache {
    bi_stamps: Vec<u16>,
    bi_vals: Vec<i16>,
    bi_epoch: u16,
    hi_stamps: Vec<u16>,
    hi_vals: Vec<i32>,
    hi_epoch: u16,
}
const LM_SLOTS: usize = 6 + (0x9fff - 0x3400 + 1);
#[inline(always)]
fn tok_slot(t: u16) -> usize {
    if (0x3400..=0x9fff).contains(&t) {
        6 + (t as usize - 0x3400)
    } else if t <= 5 {
        t as usize
    } else {
        0
    }
}
#[derive(Clone, Copy)]
struct FastEdge {
    idx: usize,
    one_char: bool,
    first_tok: u16,
    first_char: char,
    first_syl: u16,
    unigram: i32,
    delta: i64,
    hint: i32,
    parent_limit: usize,
    len: usize,
    cost_pos: bool,
    has_prior: bool,
    is_alias_src: bool,
    source: u64,
}
#[derive(Default)]
struct StartGroup {
    uncond: Vec<FastEdge>,
    cond_toks: Vec<u16>,
    cond_edges: Vec<FastEdge>,
    max_limit: usize,
}
type RankRow = (bool, Reverse<i64>, bool, usize, usize, u8);
type WalkStack = std::collections::BinaryHeap<Reverse<(usize, Vec<u16>, Vec<u8>)>>;
type EndRow = (
    (bool, Reverse<i64>, bool),
    std::ops::Range<usize>,
    (u64, usize, usize),
    bool,
);
const SUCC_WORDS: usize = 1024;
const SUCC_POOL_MAX: usize = 256;
#[derive(Default)]
struct SolverScratch {
    succ_pool: Vec<Vec<u64>>,
    succ_slots: Vec<Vec<Option<usize>>>,
    succ_used: usize,
    counts: HashMap<(usize, i32, u64), usize>,
    possible: Vec<bool>,
    possible_touched: Vec<u16>,
    groups: Vec<StartGroup>,
    edge_bonus: Vec<(i64, i32)>,
    parent_order: Vec<usize>,
    ranks: Vec<RankRow>,
    ranks_compact: Vec<RankRow>,
    ends: Vec<EndRow>,
    neural_ends: Vec<(usize, usize, i64, i32)>,
    texts: String,
    exact: Vec<Vec<(usize, u16)>>,
    walk_stack: WalkStack,
    prop_scores: Vec<i32>,
    prop_order: Vec<usize>,
    proposals: Vec<Edge>,
}
struct CachedSoundGroup {
    cost: i32,
    kind: ChannelKind,
    rows: Vec<(char, u16)>,
    single_syl: bool,
    tail_tokens: Vec<u16>,
    tail_first_pos: Vec<u16>,
}
struct CachedSpell {
    exact_syls: Vec<u16>,
    groups: Vec<CachedSoundGroup>,
}
pub struct CandidateEngine<'a, B> {
    lex: std::sync::Arc<Lexicon<'a>>,
    brain: std::sync::Arc<B>,
    opt: Settings,
    limits: Vec<Threshold>,
    spell_cache: std::sync::Arc<HashMap<String, CachedSpell>>,
    cache: RefCell<Option<Cached>>,
    encode_cache: RefCell<EncodeCache>,
    lm_scores: RefCell<LmStampCache>,
    tickets: RefCell<Tickets>,
    scratch: RefCell<SolverScratch>,
    #[cfg(test)]
    pub(super) scalar_check: std::cell::Cell<bool>,
    #[cfg(test)]
    pub(crate) reused: std::cell::Cell<usize>,
}
fn blank() -> Next {
    Next {
        state: StateRef(0),
        brain_state: BrainState::default(),
        delta: Parts {
            channel: 0,
            local: 0,
            personal: 0,
            learned: 0,
        },
        keep_hint: 0,
    }
}
fn missing() -> Quality {
    Quality {
        estimate: None,
        route: Route::Abstain,
        reason: Reason::Missing,
    }
}
fn write(text: &str, cut: RawPos, ev: Vec<Evidence>, score: i64) -> Action {
    let text: TextId = text.into();
    Action {
        effect: Effect::Write {
            cut,
            out: text.clone(),
        },
        display: text.clone(),
        canonical: Some(text),
        learn: vec![LearnPolicy::None; ev.len()],
        evidence: ev,
        flags: Flags::default(),
        quality: missing(),
        score,
    }
}
// Let the best regular continuation inform a short action only if the
// latter was independently generated at that cut. No long text, confidence,
// learning policy or automatic eligibility is copied to the prefix.
fn support_prefixes(q: &Query, actions: &mut [Action], prefix: Option<[char; 2]>) {
    let Some(best) = actions
        .iter()
        .filter(|a| !a.alias() && a.rest(q.raw) == Some(""))
        .min_by_key(|a| (Reverse(a.score), !a.flags.exact, &a.display))
    else {
        return;
    };
    let text = best.display.clone();
    let limit = best.score - 1;
    for a in actions {
        if a.alias()
            || !a.flags.continuable
            || a.rest(q.raw) == Some("")
            // Keep the original support too. Withdrawing it can expose a
            // long dictionary prefix at space without any new evidence.
            || !(text.starts_with(&*a.display) && text != a.display
                || prefix.is_some_and(|pair| a.display.chars().eq(pair)))
        {
            continue;
        }
        if visible(&a.display) == 2 {
            a.score = a
                .score
                .max((a.score + V1Policy::PREFIX_PROTECTION).min(limit));
        }
    }
}
/// Convert once at the profile boundary; round signed adjustments symmetrically.
fn profile_delta(scale: &ScoreScale, score: f64) -> i64 {
    (f64::from(scale.0) * score).round() as i64
}

struct PersonalHit {
    // Installed syllables with their own raw ends (before separators).
    reading: Vec<(u16, usize)>,
    abbreviated: bool,
    delta: i64,
}

impl PersonalHit {
    fn matches(&self, path: &Path) -> bool {
        if path.alias
            || path.approx != self.abbreviated
            || self.abbreviated && (path.ev.len() != 1 || path.source != 2 || path.edited)
        {
            return false;
        }
        if self.reading.is_empty() {
            return path.source == 3;
        }
        // Match an already verified reading edge by edge. ReadingSeqId alone
        // cannot recover a spelling or authorize a new profile record.
        let mut rest = self.reading.as_slice();
        for ev in &path.ev {
            let n = rest.partition_point(|&(_, end)| end <= ev.raw.end().byte());
            if n == 0 || !matches!(ev.source, SourceId(1 | 2)) {
                return false;
            }
            let id = rest[..n]
                .iter()
                .fold(0u64, |h, &(s, _)| h.wrapping_mul(521) + u64::from(s));
            if ev.reading.as_ref().map(|r| r.id) != Some(ReadingSeqId(id)) {
                return false;
            }
            rest = &rest[n..];
        }
        rest.is_empty()
    }
}

#[derive(Default)]
struct PersonalTarget {
    variants: Vec<PersonalHit>,
    proposal: Option<Action>,
}

type Personal = std::collections::BTreeMap<String, PersonalTarget>;

/// An existing explanation keeps its lexical prior, quality and provenance.
/// Each path receives at most one adjustment, regardless of equivalent keys.
fn apply_personal(mut hits: Personal, row: &mut Column, proposals: &mut Vec<Action>) -> bool {
    let mut changed = false;
    row.retain_mut(|path| {
        let Some(target) = hits.get_mut(&path.text) else {
            return true;
        };
        if target
            .proposal
            .as_ref()
            .is_some_and(|a| a.evidence[0].tier == Tier::Manual)
        {
            return false;
        }
        if let Some(delta) = target
            .variants
            .iter()
            .filter(|h| h.matches(path))
            .map(|h| h.delta)
            .max()
        {
            target.proposal = None;
            if delta != 0
                && let Some(score) = path.g.checked_add(delta)
            {
                path.g = score;
                changed = true;
            }
        }
        true
    });
    proposals.extend(hits.into_values().filter_map(|target| target.proposal));
    changed || !proposals.is_empty()
}
fn empty(q: &Query) -> Draft {
    project(q.stamp.clone(), [], &[])
}
fn valid(q: &Query) -> bool {
    let s = &q.stamp;
    q.raw.len() <= 80
        && q.raw.is_ascii()
        && q.grant.select
        && s.raw.as_ref() == q.raw
        && s.cursor == q.cursor.byte()
        && s.cursor <= q.raw.len()
        && s.goal == q.goal
        && s.grant == q.grant
        && s.scheme == q.scheme
        && s.options == q.options.digest
        && s.assets == q.assets.digest
        && s.scope == q.profile.scope
        && s.profile_revision == q.profile.revision
}
impl<'a, B: Proposer> CandidateEngine<'a, B> {
    pub fn new(mut lex: Lexicon<'a>, brain: B, opt: Settings) -> Self {
        for cs in lex.chars.values_mut() {
            cs.sort_by_key(|&c| (Reverse(brain.stat().score(0, token(c))), c));
            cs.dedup();
        }
        lex.index_initials();
        // Pre-sort multi-syllable pinyin keys (e.g. a..z, zh, ch, sh) once so
        // graph() never rebuilds or re-sorts 2,500-char abbreviation lists per key.
        let mut spell_cache = HashMap::new();
        for (key, sounds) in &lex.spell {
            if sounds.len() <= 1 {
                continue;
            }
            let mut sorted_sounds = sounds.clone();
            sorted_sounds.sort_by_key(|a| (a.cost, a.syl));
            let mut exact_syls = Vec::new();
            let mut map: HashMap<i32, Vec<(char, Sound)>> = HashMap::new();
            for a in sorted_sounds {
                if a.cost == 0 {
                    exact_syls.push(a.syl);
                }
                for &c in lex.chars.get(&a.syl).into_iter().flatten() {
                    map.entry(a.cost).or_default().push((c, a));
                }
            }
            let mut groups: Vec<_> = map.into_iter().collect();
            groups.sort_by_key(|r| r.0);
            let mut cached_groups = Vec::with_capacity(groups.len());
            for (cost, mut rows) in groups {
                let single_syl = rows.len() == lex.chars[&rows[0].1.syl].len();
                if !single_syl {
                    rows.sort_by_key(|&(c, a)| {
                        (Reverse(brain.stat().score(0, token(c))), c, a.syl)
                    });
                }
                let kind = rows[0].1.kind;
                let mut tail_tokens = Vec::new();
                let mut tail_first_pos = Vec::new();
                if rows.len() > 16 {
                    tail_tokens.reserve(rows.len() - 8);
                    for &(c, _) in &rows[8..] {
                        tail_tokens.push(token(c));
                    }
                    if !single_syl {
                        let mut first = HashMap::with_capacity(rows.len());
                        for (idx, &(c, _)) in rows.iter().enumerate() {
                            first.entry(token(c)).or_insert(idx);
                        }
                        tail_first_pos.reserve(rows.len() - 8);
                        for &t in &tail_tokens {
                            tail_first_pos.push(first[&t] as u16);
                        }
                    }
                }
                let compact_rows: Vec<(char, u16)> =
                    rows.into_iter().map(|(c, a)| (c, a.syl)).collect();
                cached_groups.push(CachedSoundGroup {
                    cost,
                    kind,
                    rows: compact_rows,
                    single_syl,
                    tail_tokens,
                    tail_first_pos,
                });
            }
            spell_cache.insert(
                key.clone(),
                CachedSpell {
                    exact_syls,
                    groups: cached_groups,
                },
            );
        }
        let limits = brain.stat().calibration.thresholds();
        Self {
            lex: lex.into(),
            brain: brain.into(),
            opt,
            limits,
            spell_cache: spell_cache.into(),
            cache: Default::default(),
            encode_cache: RefCell::new(EncodeCache(Vec::new())),
            lm_scores: Default::default(),
            tickets: Default::default(),
            scratch: Default::default(),
            #[cfg(test)]
            scalar_check: Default::default(),
            #[cfg(test)]
            reused: Default::default(),
        }
    }
    pub fn contract(&self) -> Contract {
        self.brain.contract()
    }
    /// Share sorted immutable tables, never session caches or cursors.
    pub fn fork(&self) -> Self {
        Self {
            lex: self.lex.clone(),
            brain: self.brain.clone(),
            opt: self.opt.clone(),
            limits: self.brain.stat().calibration.thresholds(),
            spell_cache: self.spell_cache.clone(),
            cache: Default::default(),
            encode_cache: RefCell::new(EncodeCache(Vec::new())),
            lm_scores: Default::default(),
            tickets: Default::default(),
            scratch: Default::default(),
            #[cfg(test)]
            scalar_check: Default::default(),
            #[cfg(test)]
            reused: Default::default(),
        }
    }
    pub fn clear(&self) {
        self.cache.replace(None);
        self.encode_cache.borrow_mut().0.clear();
        self.tickets.borrow_mut().clear();
    }
    fn take_scratch(&self) -> SolverScratch {
        std::mem::take(&mut *self.scratch.borrow_mut())
    }
    fn put_scratch(&self, scratch: SolverScratch) {
        *self.scratch.borrow_mut() = scratch;
    }
    pub fn literal_action(&self, q: &Query) -> Option<Action> {
        if !valid(q) || q.raw.is_empty() || q.goal != Goal::Compose {
            return None;
        }
        let r = RawRange::new(q.raw, 0, q.raw.len())?;
        let mut a = write(
            q.raw,
            r.end(),
            vec![evidence(r, q.stamp.scope, Tier::Direct, 0, None)],
            0,
        );
        a.effect = Effect::Literal;
        a.quality.route = Route::Outside;
        a.quality.reason = Reason::Direct;
        Some(a)
    }
    fn fast_paths(&self) -> bool {
        #[cfg(test)]
        let result = !self.scalar_check.get();
        #[cfg(not(test))]
        let result = true;
        result
    }
    fn graph(
        &self,
        q: &Query,
        p: &Prepared,
        raw: &str,
        exhaustive: bool,
        sealed: usize,
    ) -> Vec<Vec<ArcEdge>> {
        self.graph_inner(q, p, raw, exhaustive, sealed, None)
    }
    fn graph_inner(
        &self,
        q: &Query,
        p: &Prepared,
        raw: &str,
        exhaustive: bool,
        sealed: usize,
        mut abbr_cache: Option<(&mut Vec<Vec<ArcEdge>>, usize)>,
    ) -> Vec<Vec<ArcEdge>> {
        let mut scratch = self.take_scratch();
        let g = self.graph_inner_inner(
            q,
            p,
            raw,
            exhaustive,
            sealed,
            abbr_cache.as_mut().map(|(v, valid)| (&mut **v, *valid)),
            &mut scratch,
        );
        self.put_scratch(scratch);
        g
    }
    #[allow(clippy::too_many_arguments)]
    fn graph_inner_inner(
        &self,
        q: &Query,
        p: &Prepared,
        raw: &str,
        exhaustive: bool,
        sealed: usize,
        mut abbr_cache: Option<(&mut Vec<Vec<ArcEdge>>, usize)>,
        scratch: &mut SolverScratch,
    ) -> Vec<Vec<ArcEdge>> {
        let n = raw.len();
        let mut g = vec![vec![]; n + 1];
        scratch.exact.truncate(n + 1);
        for sylls in &mut scratch.exact {
            sylls.clear();
        }
        scratch.exact.resize_with(n + 1, Vec::new);
        let exact = &mut scratch.exact;
        scratch.prop_scores.clear();
        let prop_scores = &mut scratch.prop_scores;
        scratch.prop_order.clear();
        let prop_order = &mut scratch.prop_order;
        scratch.proposals.clear();
        let proposals = &mut scratch.proposals;
        let mut options = Settings {
            edits: self.opt.edits,
            resync: self.opt.resync,
            fuzzy: self.opt.fuzzy,
            ..Default::default()
        };
        if q.raw.contains('`') {
            options.edits = false;
            options.resync = false
        }
        for i in 0..n {
            if raw.as_bytes()[i] == b'\'' {
                continue;
            }
            let direct_spell = q.scheme.0 == 0 && !options.edits && !options.fuzzy.contains(&true);
            for j in i + 1..=n.min(i + 8) {
                let s = &raw[i..j];
                if !s.bytes().all(|b| b.is_ascii_lowercase() || b == b';') {
                    break;
                }
                if self.fast_paths() && direct_spell && !(j == n && s.len() > 1) {
                    if let Some(cached) = self.spell_cache.get(s) {
                        for &syl in &cached.exact_syls {
                            exact[i].push((j, syl));
                        }
                        if j <= sealed {
                            for cg in &cached.groups {
                                if !g[j]
                                    .iter()
                                    .any(|e: &ArcEdge| e.start == i && e.cost == cg.cost)
                                    && let Some(&(c, syl)) = cg.rows.first()
                                {
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: EdgeText::from_char(c),
                                        ids: EdgeIds::one(syl),
                                        prior: None,
                                        cost: cg.cost,
                                        kind: cg.kind,
                                        source: 1,
                                        pin: None,
                                        ends: NO_ENDS,
                                    });
                                }
                            }
                            continue;
                        }
                        for cg in &cached.groups {
                            if !self.brain.statistical_only()
                                && cg.rows.len() > 16
                                && !exhaustive
                                && self.brain.has_neural_fast_path()
                            {
                                for &(c, syl) in &cg.rows[..8] {
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: EdgeText::from_char(c),
                                        ids: EdgeIds::one(syl),
                                        prior: None,
                                        cost: cg.cost,
                                        kind: cg.kind,
                                        source: 1,
                                        pin: None,
                                        ends: NO_ENDS,
                                    });
                                }
                                if self.brain.neural_propose_scores(
                                    p,
                                    j,
                                    &cg.tail_tokens,
                                    &mut *prop_scores,
                                ) {
                                    prop_order.clear();
                                    prop_order.extend(0..prop_scores.len());
                                    let take_tail = 504usize.min(prop_order.len());
                                    if cg.single_syl {
                                        if take_tail < prop_order.len() {
                                            prop_order
                                                .select_nth_unstable_by_key(take_tail, |&k| {
                                                    (Reverse(prop_scores[k]), k)
                                                });
                                            prop_order.truncate(take_tail);
                                        }
                                        prop_order.sort_unstable_by_key(|&k| {
                                            (Reverse(prop_scores[k]), k)
                                        });
                                    } else {
                                        if take_tail < prop_order.len() {
                                            prop_order.select_nth_unstable_by_key(
                                                take_tail,
                                                |&k| {
                                                    (
                                                        Reverse(prop_scores[k]),
                                                        cg.tail_first_pos[k],
                                                        k,
                                                    )
                                                },
                                            );
                                            prop_order.truncate(take_tail);
                                        }
                                        prop_order.sort_unstable_by_key(|&k| {
                                            (Reverse(prop_scores[k]), cg.tail_first_pos[k], k)
                                        });
                                    }
                                    for &k in prop_order.iter() {
                                        let (c, syl) = cg.rows[8 + k];
                                        g[j].push(ArcEdge {
                                            start: i,
                                            end: j,
                                            text: EdgeText::from_char(c),
                                            ids: EdgeIds::one(syl),
                                            prior: None,
                                            cost: cg.cost,
                                            kind: cg.kind,
                                            source: 1,
                                            pin: None,
                                            ends: NO_ENDS,
                                        });
                                    }
                                    continue;
                                }
                            }
                            for &(c, syl) in cg.rows.iter().take(if exhaustive {
                                usize::MAX
                            } else {
                                V1Policy::COLUMN_EXPANSION_LIMIT
                            }) {
                                g[j].push(ArcEdge {
                                    start: i,
                                    end: j,
                                    text: EdgeText::from_char(c),
                                    ids: EdgeIds::one(syl),
                                    prior: None,
                                    cost: cg.cost,
                                    kind: cg.kind,
                                    source: 1,
                                    pin: None,
                                    ends: NO_ENDS,
                                });
                            }
                        }
                        continue;
                    }
                    let Some(sounds) = self.lex.spell.get(s) else {
                        continue;
                    };
                    if sounds.len() == 1 {
                        let a = sounds[0];
                        if a.cost == 0 {
                            exact[i].push((j, a.syl));
                        }
                        let Some(chars) = self.lex.chars.get(&a.syl) else {
                            continue;
                        };
                        if j <= sealed {
                            if !g[j]
                                .iter()
                                .any(|e: &ArcEdge| e.start == i && e.cost == a.cost)
                                && let Some(&c) = chars.first()
                            {
                                g[j].push(ArcEdge {
                                    start: i,
                                    end: j,
                                    text: EdgeText::from_char(c),
                                    ids: EdgeIds::one(a.syl),
                                    prior: None,
                                    cost: a.cost,
                                    kind: a.kind,
                                    source: 1,
                                    pin: None,
                                    ends: NO_ENDS,
                                });
                            }
                            continue;
                        }
                        if !self.brain.statistical_only()
                            && chars.len() > 16
                            && !exhaustive
                            && self.brain.has_neural_fast_path()
                        {
                            for &c in &chars[..8] {
                                g[j].push(ArcEdge {
                                    start: i,
                                    end: j,
                                    text: EdgeText::from_char(c),
                                    ids: EdgeIds::one(a.syl),
                                    prior: None,
                                    cost: a.cost,
                                    kind: a.kind,
                                    source: 1,
                                    pin: None,
                                    ends: NO_ENDS,
                                });
                            }
                            let tokens: Vec<u16> = chars[8..].iter().map(|&c| token(c)).collect();
                            let mut scores = Vec::with_capacity(tokens.len());
                            if self.brain.neural_propose_scores(p, j, &tokens, &mut scores) {
                                let mut order: Vec<usize> = (0..scores.len()).collect();
                                let take_tail = 504usize.min(order.len());
                                if take_tail < order.len() {
                                    order.select_nth_unstable_by_key(take_tail, |&k| {
                                        (Reverse(scores[k]), k)
                                    });
                                    order.truncate(take_tail);
                                }
                                order.sort_unstable_by_key(|&k| (Reverse(scores[k]), k));
                                for k in order {
                                    let c = chars[8 + k];
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: EdgeText::from_char(c),
                                        ids: EdgeIds::one(a.syl),
                                        prior: None,
                                        cost: a.cost,
                                        kind: a.kind,
                                        source: 1,
                                        pin: None,
                                        ends: NO_ENDS,
                                    });
                                }
                                continue;
                            }
                        }
                        for &c in chars.iter().take(if exhaustive {
                            usize::MAX
                        } else {
                            V1Policy::COLUMN_EXPANSION_LIMIT
                        }) {
                            g[j].push(ArcEdge {
                                start: i,
                                end: j,
                                text: EdgeText::from_char(c),
                                ids: EdgeIds::one(a.syl),
                                prior: None,
                                cost: a.cost,
                                kind: a.kind,
                                source: 1,
                                pin: None,
                                ends: NO_ENDS,
                            });
                        }
                        continue;
                    }
                }
                // An explicit layout cut cannot split a pair on the
                // full-input walk, even when the next key could start a pair.
                if q.scheme.0 != 0 && matches!(q.goal, Goal::ToCut(_)) && s.len() == 1 && j < n {
                    continue;
                }
                let row = self.lex.sounds(s, q.scheme.0, j == n, &options);
                let mut groups: HashMap<i32, Vec<_>> = HashMap::new();
                for a in row {
                    if a.cost == 0 {
                        exact[i].push((j, a.syl))
                    }
                    // A sealed column needs only exact connectivity for continuation.
                    if j <= sealed
                        && (groups.contains_key(&a.cost)
                            || g[j]
                                .iter()
                                .any(|e: &ArcEdge| e.start == i && e.cost == a.cost))
                    {
                        continue;
                    }
                    for &c in self.lex.chars.get(&a.syl).into_iter().flatten() {
                        groups.entry(a.cost).or_default().push((c, a));
                        if j <= sealed {
                            break;
                        }
                    }
                }
                let mut groups: Vec<_> = groups.into_iter().collect();
                groups.sort_by_key(|r| r.0);
                for (cost, mut row) in groups {
                    // A single syllable already follows unigram order.
                    if row.len() != self.lex.chars[&row[0].1.syl].len() {
                        row.sort_by_key(|&(c, a)| {
                            (Reverse(self.brain.stat().score(0, token(c))), c, a.syl)
                        });
                    }
                    if !self.brain.statistical_only() && row.len() > 16 && !exhaustive {
                        if self.fast_paths() && self.brain.has_neural_fast_path() {
                            let single_syl = row.len() == self.lex.chars[&row[0].1.syl].len();
                            let tokens: Vec<u16> =
                                row[8..].iter().map(|&(c, _)| token(c)).collect();
                            if self
                                .brain
                                .neural_propose_scores(p, j, &tokens, &mut *prop_scores)
                            {
                                prop_order.clear();
                                prop_order.extend(0..prop_scores.len());
                                let take_tail = 504usize.min(prop_order.len());
                                if single_syl {
                                    if take_tail < prop_order.len() {
                                        prop_order.select_nth_unstable_by_key(take_tail, |&k| {
                                            (Reverse(prop_scores[k]), k)
                                        });
                                        prop_order.truncate(take_tail);
                                    }
                                    prop_order
                                        .sort_unstable_by_key(|&k| (Reverse(prop_scores[k]), k));
                                } else {
                                    let mut first_pos = HashMap::with_capacity(row.len());
                                    for (idx, &(c, _)) in row.iter().enumerate() {
                                        first_pos.entry(token(c)).or_insert(idx);
                                    }
                                    if take_tail < prop_order.len() {
                                        prop_order.select_nth_unstable_by_key(take_tail, |&k| {
                                            (Reverse(prop_scores[k]), first_pos[&tokens[k]], k)
                                        });
                                        prop_order.truncate(take_tail);
                                    }
                                    prop_order.sort_unstable_by_key(|&k| {
                                        (Reverse(prop_scores[k]), first_pos[&tokens[k]], k)
                                    });
                                }
                                for &(c, a) in &row[..8] {
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: EdgeText::from_char(c),
                                        ids: EdgeIds::one(a.syl),
                                        prior: None,
                                        cost,
                                        kind: a.kind,
                                        source: 1,
                                        pin: None,
                                        ends: NO_ENDS,
                                    });
                                }
                                for &k in prop_order.iter() {
                                    let (c, a) = row[8 + k];
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: EdgeText::from_char(c),
                                        ids: EdgeIds::one(a.syl),
                                        prior: None,
                                        cost,
                                        kind: a.kind,
                                        source: 1,
                                        pin: None,
                                        ends: NO_ENDS,
                                    });
                                }
                                continue;
                            }
                        } else {
                            let span = RawRange::new(raw, i, j).unwrap();
                            let mut proposals: Vec<_> = row
                                .iter()
                                .map(|&(c, a)| Edge {
                                    span,
                                    label: Label::Emit(PieceId(token(c) as u64)),
                                    kind: a.kind,
                                    cost,
                                    evidence: evidence(span, q.stamp.scope, Tier::Regular, 1, None),
                                    legal_cuts: vec![span.end()],
                                })
                                .collect();
                            self.brain.propose(p, span, &mut proposals);
                            let mut order = HashMap::new();
                            for (idx, e) in proposals.iter().enumerate() {
                                if let Label::Emit(PieceId(t)) = e.label {
                                    order.entry(t).or_insert(idx);
                                }
                            }
                            // Retain half the hot list independently of learned priority.
                            row[8..].sort_by_key(|(c, _)| {
                                order
                                    .get(&(token(*c) as u64))
                                    .copied()
                                    .unwrap_or(usize::MAX)
                            });
                        }
                    }
                    for (c, a) in row.into_iter().take(if exhaustive {
                        usize::MAX
                    } else {
                        V1Policy::COLUMN_EXPANSION_LIMIT
                    }) {
                        g[j].push(ArcEdge {
                            start: i,
                            end: j,
                            text: EdgeText::from_char(c),
                            ids: EdgeIds::one(a.syl),
                            prior: None,
                            cost,
                            kind: a.kind,
                            source: 1,
                            pin: None,
                            ends: NO_ENDS,
                        });
                    }
                }
            }
            for name in NAMES
                .iter()
                .copied()
                .chain(self.opt.names.iter().map(String::as_str))
            {
                if name.is_empty() || !name.is_ascii() {
                    continue;
                }
                let j = (i + name.len()).min(n);
                let s = &raw[i..j];
                if !name[..s.len()].eq_ignore_ascii_case(s)
                    || s.len() < 2
                    || (i != 0 || j < n) && !s.bytes().any(|c| c.is_ascii_uppercase())
                {
                    continue;
                }
                proposals.clear();
                self.brain
                    .propose(p, RawRange::new(raw, i, j).unwrap(), &mut *proposals);
                let full = s.len() == name.len();
                if full
                    && NAMES.contains(&name)
                    && !proposals
                        .iter()
                        .any(|a| matches!(a.label,Label::Emit(PieceId(k)) if k==id(name)))
                {
                    continue;
                }
                g[j].push(ArcEdge {
                    start: i,
                    end: j,
                    text: EdgeText::from_str(name),
                    ids: EdgeIds::empty(),
                    prior: None,
                    cost: if full { 0 } else { 1300 },
                    kind: if full {
                        ChannelKind::Exact
                    } else {
                        ChannelKind::Completion
                    },
                    source: 3,
                    pin: None,
                    ends: NO_ENDS,
                });
            }
        }
        // Intersect exact syllable walks with the sorted installed key prefix ranges.
        for i in 0..n {
            // Visit earlier endpoints first so future keys cannot spend a
            // prefix's traversal allowance before it has been sealed.
            let stack = &mut scratch.walk_stack;
            stack.clear();
            stack.push(Reverse((i, Vec::new(), Vec::<u8>::new())));
            let mut visits = 0;
            while let Some(Reverse((at, key, cuts))) = stack.pop() {
                visits += 1;
                if !exhaustive && visits > V1Policy::GRAPH_VISIT_LIMIT {
                    break;
                }
                for &(j, t) in &exact[at] {
                    let mut k = key.clone();
                    k.push(t);
                    let mut c = cuts.clone();
                    c.push(j as u8);
                    let Some(rows) = self.lex.word_matches(&k) else {
                        continue;
                    };
                    if j > sealed {
                        let mut budgets = [0; 2];
                        for row in rows {
                            let src = word_src(row);
                            let budget = &mut budgets[(src == 2) as usize];
                            if !exhaustive && *budget >= 64 {
                                continue;
                            }
                            *budget += 1;
                            let surface = self.lex.surface(word_id(row));
                            let mut ends = NO_ENDS;
                            if surface.chars().count() == c.len() && c.len() <= 8 {
                                ends[..c.len()].copy_from_slice(&c);
                            }
                            g[j].push(ArcEdge {
                                start: i,
                                end: j,
                                text: EdgeText::from_str(surface),
                                ids: EdgeIds::from_slice(&k),
                                prior: (src != 2).then_some(word_prior(row)),
                                cost: 0,
                                kind: ChannelKind::Exact,
                                source: if src == 2 { 5 } else { 2 },
                                pin: None,
                                ends,
                            })
                        }
                    }
                    let next = j + raw[j..].bytes().take_while(|&b| b == b'\'').count();
                    if next < n && k.len() < 8 {
                        stack.push(Reverse((next, k, c)))
                    }
                }
            }
        }
        // Intersect a run of initials directly with whole readings. Never
        // enumerate the Cartesian product of possible syllables. Charge the
        // same channel cost as the corresponding character-by-character walk.
        if q.scheme.0 == 0 && self.lex.base.is_some() {
            if let Some((ref mut cache, _)) = abbr_cache
                && cache.len() <= n
            {
                cache.resize_with(n + 1, Vec::new);
            }
            for j in sealed + 1..=n {
                if let Some((ref cache, valid_up_to)) = abbr_cache
                    && !exhaustive
                    && j <= valid_up_to
                {
                    g[j].extend(cache[j].iter().cloned());
                    continue;
                }
                let start_len = g[j].len();
                for len in 2..=j.min(8) {
                    let start = j - len;
                    let letters = &raw.as_bytes()[start..j];
                    if !letters.iter().all(u8::is_ascii_lowercase) {
                        break;
                    }
                    let limit = if exhaustive {
                        usize::MAX
                    } else {
                        V1Policy::INITIAL_READINGS
                    };
                    for (row, cost) in self.lex.abbreviated(letters).take(limit) {
                        let surface = self.lex.surface(word_id(row));
                        let mut ends = NO_ENDS;
                        if surface.chars().count() == len {
                            for (x, e) in ends[..len].iter_mut().enumerate() {
                                *e = (start + x + 1) as u8;
                            }
                        }
                        g[j].push(ArcEdge {
                            start,
                            end: j,
                            text: EdgeText::from_str(surface),
                            ids: EdgeIds::from_slice(&self.lex.reading(row)[..len]),
                            prior: (word_src(row) != 2).then_some(word_prior(row)),
                            cost,
                            kind: ChannelKind::Abbreviation,
                            source: 2,
                            pin: None,
                            ends,
                        });
                    }
                }
                if let Some((ref mut cache, _)) = abbr_cache
                    && !exhaustive
                {
                    cache[j].clear();
                    cache[j].extend_from_slice(&g[j][start_len..]);
                }
            }
        }
        // Only a complete dictionary action can use an abbreviated long
        // reading. Keep this intersection out of reusable prefix columns.
        spelling::propose(&self.lex, raw, q.scheme.0, exhaustive, &mut g[n]);
        // Swap the two keys straddling a syllable boundary in one indivisible edge.
        if options.edits
            && q.scheme.0 == 0
            && let Some(base) = &self.lex.base
        {
            for i in 0..n {
                for j in i + 2..=n.min(i + 12) {
                    if raw[i..j].contains('\'') {
                        break;
                    }
                    let mut b = raw.as_bytes()[i..j].to_vec();
                    for split in 1..b.len() {
                        if b[split] == b[split - 1] {
                            continue;
                        }
                        b.swap(split - 1, split);
                        let s = std::str::from_utf8(&b).unwrap();
                        if let (Some(a), Some(z)) =
                            (base.syllable(&s[..split]), base.syllable(&s[split..]))
                        {
                            let k = vec![a, z];
                            for row in self.lex.word_matches(&k).into_iter().flatten().take(16) {
                                g[j].push(ArcEdge {
                                    start: i,
                                    end: j,
                                    text: EdgeText::from_str(self.lex.surface(word_id(row))),
                                    ids: EdgeIds::from_slice(&k),
                                    prior: None,
                                    cost: 1900,
                                    kind: ChannelKind::Correction,
                                    source: 2,
                                    pin: None,
                                    ends: NO_ENDS,
                                })
                            }
                        }
                        b.swap(split - 1, split);
                    }
                }
            }
        }
        for b in &self.opt.bindings {
            if b.authorized(q) && !b.raw.is_empty() && raw.starts_with(&b.raw) && !b.text.is_empty()
            {
                let j = b.raw.len();
                g[j].push(ArcEdge {
                    start: 0,
                    end: j,
                    text: EdgeText::from_str(&b.text),
                    ids: EdgeIds::empty(),
                    prior: None,
                    cost: 0,
                    kind: ChannelKind::Exact,
                    source: 4,
                    pin: b.pin,
                    ends: NO_ENDS,
                });
            }
        }
        g
    }
    fn extend(
        &self,
        q: &Query,
        p: &Prepared,
        parent: &Path,
        e: &ArcEdge,
        aux: &str,
    ) -> Option<Path> {
        let edit = e.kind == ChannelKind::Correction;
        if edit && parent.edited {
            return None;
        }
        let mut path = parent.clone();
        if let Some(prev) = path.ev.last_mut() {
            prev.raw = RawRange::new(q.raw, prev.raw.start().byte(), e.start)?;
        }
        path.edited |= edit;
        path.approx |= e.cost > 0;
        path.spelling = initials::Spelling::from_edge(q, &self.lex, e);
        let mut ev = e.evidence(q, &self.lex)?;
        let span = ev.raw;
        path.alias |= e.source == 5;
        let mut local = 0i64;
        for (i, c) in e.text.chars().enumerate() {
            if let (Some(base), Some(&t)) = (&self.lex.base, e.ids.get(i)) {
                path.alias |= base.advance(&mut path.conflict, c, t)
            } else {
                path.conflict = Default::default()
            }
            if let Some(code) = self.opt.codes.get(&c) {
                path.aux = aux_step(path.aux, aux, code)
            }
            // The brain sees each character at its own reading end.
            let own = RawRange::new(q.raw, span.start().byte(), e.char_end(i)).unwrap_or(span);
            let edge = Edge {
                span: own,
                label: Label::Emit(PieceId(token(c) as u64)),
                kind: e.kind,
                cost: if i == 0 { e.cost } else { 0 },
                evidence: ev.clone(),
                legal_cuts: vec![span.end()],
            };
            let mut next = blank();
            self.brain.advance_batch(
                p,
                &[ParentEdge {
                    parent: path.h,
                    brain_state: path.brain_state,
                    edge,
                }],
                std::slice::from_mut(&mut next),
            );
            path.h = next.state;
            path.brain_state = next.brain_state;
            path.hint = next.keep_hint;
            let d = next.delta;
            local += i64::from(d.local);
            for delta in [d.channel, d.local, d.learned, d.personal] {
                path.g = path.g.checked_add(i64::from(delta))?
            }
        }
        path.g = path.g.checked_add(e.lexical_gain(local))?;
        if path.alias {
            ev.tier = Tier::AuditedAlias
        }
        ev.may_auto_commit = !path.alias && !path.approx && e.source <= 2;
        path.english |= e.source == 3;
        path.pin = e.pin;
        path.source = if path.ev.is_empty() { e.source } else { 0 };
        path.han_len = parent
            .han_len
            .filter(|_| e.text.chars().all(plain_han))
            .map(|v| v + e.text.chars().count());
        path.text.push_str(&e.text);
        path.ev.push(ev);
        Some(path)
    }
    fn finish(&self, q: &Query, p: &Prepared, path: &Path, cut: usize, more: bool) -> Action {
        let cut = RawPos::new(q.raw, cut).unwrap();
        let complete = cut.byte() == q.raw.len();
        let mut ev = path.ev.clone();
        let last = ev.last_mut().unwrap();
        last.raw = RawRange::new(q.raw, last.raw.start().byte(), cut.byte()).unwrap();
        let mut a = write(&path.text, cut, ev, path.g);
        let bucket = bucket(
            q,
            path.han_len.unwrap_or_else(|| visible(&path.text)),
            path.source,
            complete,
            path.approx,
            path.edited,
            path.alias,
            path.english,
            more,
        );
        let mut f = Finish {
            terminal: 0,
            estimate: None,
            reason: Reason::Missing,
        };
        self.brain.finish_batch(
            p,
            &[Terminal {
                text: a.display.clone(),
                state: path.h,
                cut,
                bucket,
                complete,
                continuable: more,
            }],
            std::slice::from_mut(&mut f),
        );
        a.score = a.score.checked_add(i64::from(f.terminal)).unwrap();
        a.flags = Flags {
            exact: !path.approx,
            automatic: true,
            continuable: more,
            pin: path.pin,
            lexical_dictionary: path.source == 2 && path.ev.len() == 1 && !path.alias,
        };
        a.quality.estimate = f.estimate;
        a.quality.reason = f.reason;
        if q.grant.learn && !path.approx && !path.alias && path.source != 4 {
            for (l, e) in a.learn.iter_mut().zip(&a.evidence) {
                *l = match e.source.0 {
                    1 | 2 => LearnPolicy::Chinese,
                    3 => LearnPolicy::EnglishExplicit,
                    _ => LearnPolicy::None,
                }
            }
        }
        a
    }
    // The conditional tail needs an observed successor. At a neutral
    // statistical root there is no history to look up: every abbreviation
    // after the unconditional head would be unreachable. These rows are
    // already in unigram order, so one column's worth is sufficient.
    fn initial_chars(&self, q: &Query, cols: &[Column]) -> usize {
        if q.scheme.0 == 0
            && q.goal == Goal::Compose
            && self.brain.statistical_only()
            && self.brain.stat().lm.is_some()
            && cols[0][0].h.0 == brain_stat::NEUTRAL_HISTORY
        {
            self.brain.contract().limits.states as usize
        } else {
            ArcEdge::CHARACTER_HEAD
        }
    }

    // Only approximate multi-edge Han continuations are interchangeable.
    // They cannot be learned or supply a lexical or exact composition proof.
    // Equal text alone is insufficient: the last reading affects future
    // conflicts. Never merge terminal explanations, shorts, or exact paths.
    fn merge_continuations(&self, q: &Query) -> bool {
        self.surface_index(q).is_some()
            && self.opt.codes.is_empty()
            && !self.opt.edits
            && !self.opt.fuzzy.contains(&true)
    }

    fn dominated(kept: &[Path], path: &Path) -> bool {
        path.approx
            && path.source == 0
            && path.han_len.is_some_and(|n| n > 2)
            && !path.english
            && kept.iter().any(|p| {
                p.h == path.h
                    && p.alias == path.alias
                    && p.approx
                    && p.source == 0
                    && !p.english
                    && p.conflict == path.conflict
                    && p.text == path.text
            })
    }

    /// Materialize a surviving Han edge whose score and hint are already computed.
    fn fast_extend(
        &self,
        q: &Query,
        parent: &Path,
        e: &ArcEdge,
        score: i64,
        hint: i32,
    ) -> Option<Path> {
        let mut path = parent.clone();
        if let Some(prev) = path.ev.last_mut() {
            prev.raw = RawRange::new(q.raw, prev.raw.start().byte(), e.start)?;
        }
        path.approx |= e.cost > 0;
        path.spelling = initials::Spelling::from_edge(q, &self.lex, e);
        let mut ev = e.evidence(q, &self.lex)?;
        path.alias |= e.source == 5;
        let mut h = path.h.0;
        for (i, c) in e.text.chars().enumerate() {
            if let (Some(base), Some(&t)) = (&self.lex.base, e.ids.get(i)) {
                path.alias |= base.advance(&mut path.conflict, c, t);
            } else {
                path.conflict = Default::default();
            }
            h = (h << 16) | token(c) as u64;
        }
        path.h = StateRef(h);
        path.hint = hint;
        path.g = score;
        if path.alias {
            ev.tier = Tier::AuditedAlias;
        }
        ev.may_auto_commit = !path.alias && !path.approx && e.source <= 2;
        path.pin = e.pin;
        path.source = if path.ev.is_empty() { e.source } else { 0 };
        path.han_len = parent.han_len.map(|v| v + e.ids.len());
        path.text.push_str(&e.text);
        path.ev.push(ev);
        Some(path)
    }
    // Return None for unsupported edges or a possible work-limit overflow.
    // The caller then uses the ordinary edge-major path with separate budgets.
    // Score before allocating strings or copying evidence. The final tie breakers
    // restore edge-major, parent-minor traversal even though LM rows run parent-first.
    fn statistical_column(
        &self,
        q: &Query,
        p: &Prepared,
        cols: &[Column],
        edges: &[ArcEdge],
        mode: Ends,
        guidance: &mut Option<surface::Guidance>,
    ) -> Option<Column> {
        let mut scratch = self.take_scratch();
        let column = self.statistical_column_inner(q, p, cols, edges, mode, guidance, &mut scratch);
        self.put_scratch(scratch);
        column
    }
    #[allow(clippy::too_many_arguments)]
    fn statistical_column_inner(
        &self,
        q: &Query,
        p: &Prepared,
        cols: &[Column],
        edges: &[ArcEdge],
        mode: Ends,
        guidance: &mut Option<surface::Guidance>,
        scratch: &mut SolverScratch,
    ) -> Option<Column> {
        let terminal = mode.emits_terminals();
        let lm = self.brain.stat().lm.as_ref()?;
        let stat_only = self.brain.statistical_only();
        let neural_fast = !stat_only && self.brain.has_neural_fast_path();
        if (!stat_only && !neural_fast) || !self.opt.codes.is_empty() {
            return None;
        }
        if edges.is_empty() {
            return Some(vec![]);
        }
        for e in edges {
            if !matches!(e.source, 1 | 2 | 5) || e.kind == ChannelKind::Correction {
                return None;
            }
            let mut cnt = 0usize;
            for c in e.text.chars() {
                if !plain_han(c) {
                    return None;
                }
                cnt += 1;
            }
            if cnt != e.ids.len() {
                return None;
            }
        }
        scratch.edge_bonus.clear();
        let edge_bonus = &mut scratch.edge_bonus;
        if neural_fast {
            let specs: Vec<_> = edges
                .iter()
                .map(|e| (e.cost, e.kind, e.text.as_str(), e.ends))
                .collect();
            if !self
                .brain
                .neural_score_edges(p, edges[0].end, &specs, &mut *edge_bonus)
            {
                return None;
            }
        }
        let mut min_start = usize::MAX;
        let mut max_start = 0usize;
        for e in edges {
            min_start = min_start.min(e.start);
            max_start = max_start.max(e.start);
        }
        let groups = &mut scratch.groups;
        let width = max_start - min_start + 1;
        groups.truncate(width);
        for group in groups.iter_mut() {
            group.uncond.clear();
            group.cond_toks.clear();
            group.cond_edges.clear();
            group.max_limit = 0;
        }
        groups.resize_with(width, StartGroup::default);
        // Count source==1 edges per (start, cost) in a tiny stack array (zero HashMap!).
        let mut s1_counts: [(usize, i32, u16); 32] = [(0, 0, 0); 32];
        let mut s1_len = 0usize;
        let initial = self.initial_chars(q, cols);
        for (i, e) in edges.iter().enumerate() {
            let conditional = if e.source == 1 {
                let mut found = None;
                for slot in &mut s1_counts[..s1_len] {
                    if slot.0 == e.start && slot.1 == e.cost {
                        slot.2 = slot.2.saturating_add(1);
                        found = Some(slot.2);
                        break;
                    }
                }
                let cnt = if let Some(c) = found {
                    c
                } else if s1_len < s1_counts.len() {
                    s1_counts[s1_len] = (e.start, e.cost, 1);
                    s1_len += 1;
                    1
                } else {
                    // Untracked groups use the same edge order as the scalar path.
                    return None;
                };
                usize::from(cnt) > e.unconditional_chars(initial)
            } else {
                false
            };
            let first_char = e.text.chars().next()?;
            let first_tok = token(first_char);
            let (learned, hint) = if neural_fast { edge_bonus[i] } else { (0, 0) };
            let pl = e.parent_limit();
            let fe = FastEdge {
                idx: i,
                one_char: e.ids.len() == 1,
                first_tok,
                first_char,
                first_syl: e.ids[0],
                unigram: lm.score(0, first_tok),
                delta: learned - i64::from(e.cost),
                hint,
                parent_limit: pl,
                len: e.ids.len(),
                cost_pos: e.cost > 0,
                has_prior: e.prior.is_some(),
                is_alias_src: e.source == 5,
                source: e.source,
            };
            let g = &mut groups[e.start - min_start];
            g.max_limit = g.max_limit.max(pl);
            if conditional {
                g.cond_toks.push(first_tok);
                g.cond_edges.push(fe);
            } else {
                g.uncond.push(fe);
            }
        }
        // When long approximate writes have no support, only score those
        // that could duplicate an exact write. Hash the concatenation, not
        // the segmentation. Collisions only cause extra work. Include even
        // conditional edges here so this filter is a strict superset.
        fn fingerprint(seed: u16, text: &str) -> u16 {
            text.bytes()
                .fold(seed, |h, b| h.wrapping_mul(131).wrapping_add(b as u16))
        }
        let complete_supported =
            !terminal || mode.measures_margin() || self.limits.iter().any(|t| t.bucket.0 & 4 == 0);
        let short_only = matches!(mode, Ends::Short) || (terminal && !complete_supported);
        let exact_only =
            !short_only && mode.calibrated() && !self.limits.iter().any(|t| t.bucket.0 & 8 != 0);
        // Dictionary admission is independent of calibration and the short
        // queue. Keep every explanation of these complete effects: projection
        // ranks by the best explanation, then prefers dictionary evidence.
        let mut lexical = std::collections::HashSet::new();
        if terminal {
            for e in edges {
                if e.start == 0 && e.source == 2 && e.ids.len() > 2 {
                    lexical.insert(e.text.as_str());
                }
            }
        }
        let possible = &mut scratch.possible;
        if exact_only {
            if possible.len() < 65536 {
                possible.resize(65536, false);
            }
            for &idx in &scratch.possible_touched {
                possible[idx as usize] = false;
            }
            scratch.possible_touched.clear();
            for text in &lexical {
                let idx = fingerprint(0, text);
                if !possible[idx as usize] {
                    possible[idx as usize] = true;
                    scratch.possible_touched.push(idx);
                }
            }
            for e in edges.iter().filter(|e| e.cost <= 0) {
                for parent in cols[e.start].iter().filter(|p| !p.approx) {
                    let idx = fingerprint(fingerprint(0, &parent.text), &e.text);
                    if !possible[idx as usize] {
                        possible[idx as usize] = true;
                        scratch.possible_touched.push(idx);
                    }
                }
            }
        }
        scratch.ranks.clear();
        let ranks = &mut scratch.ranks;
        // One backing buffer for canonical tie breaks and exact effect
        // equality. No per-terminal string or evidence allocation.
        scratch.texts.clear();
        let texts = &mut scratch.texts;
        scratch.ends.clear();
        let ends = &mut scratch.ends;
        scratch.neural_ends.clear();
        let neural_ends = &mut scratch.neural_ends;
        let mut work = 0;
        let bounded = edges.iter().map(|e| cols[e.start].len()).sum::<usize>()
            <= self.brain.contract().limits.edges as usize;
        // Two-level stamp cache: bigram (order 0) is shared across all parents
        // ending in the same token c0; higher orders (1..=3) are tiny per history.
        let mut lm_cache = self.lm_scores.borrow_mut();
        if lm_cache.bi_stamps.is_empty() {
            lm_cache.bi_stamps.resize(LM_SLOTS, 0u16);
            lm_cache.bi_vals.resize(LM_SLOTS, 0i16);
            lm_cache.hi_stamps.resize(LM_SLOTS, 0u16);
            lm_cache.hi_vals.resize(LM_SLOTS, 0i32);
        }
        let LmStampCache {
            bi_stamps,
            bi_vals,
            bi_epoch,
            hi_stamps,
            hi_vals,
            hi_epoch,
        } = &mut *lm_cache;
        let limits = self.brain.contract().limits;
        let neural_needs_all_ends =
            neural_fast && terminal && !self.brain.stat().calibration.margin();
        scratch.parent_order.clear();
        let parent_order = &mut scratch.parent_order;
        for (offset, group) in groups
            .iter()
            .enumerate()
            .filter(|(_, g)| !g.uncond.is_empty() || !g.cond_toks.is_empty())
        {
            let start = min_start + offset;
            let limit = group.max_limit.min(cols[start].len());
            parent_order.clear();
            parent_order.extend(0..limit);
            // Group by last token c0 first (shares 90% of LM arcs!), then full history.
            parent_order.sort_unstable_by_key(|&j| {
                let h = cols[start][j].h.0;
                (h as u16, h)
            });
            let small_direct = group.cond_toks.is_empty() && group.uncond.len() <= 24;
            let mut last_bi: Option<(u16, u16, i32)> = None;
            let mut last_hi: Option<(u64, u16, i32, bool)> = None;
            let mut last_rows: Option<(u64, [(u32, i16); 4])> = None;
            for &j in parent_order.iter() {
                let parent = &cols[start][j];
                let n = parent.han_len?;
                if bounded && short_only && n >= 2 {
                    continue;
                }
                let seed = if exact_only {
                    fingerprint(0, &parent.text)
                } else {
                    0
                };
                let parent_may_conflict = self
                    .lex
                    .base
                    .as_ref()
                    .is_some_and(|b| b.may_conflict(&parent.conflict));

                macro_rules! eval_edge {
                    ($fe:expr, $raw_local:expr) => {{
                        let fe = $fe;
                        if j >= fe.parent_limit {
                            continue;
                        }
                        work += 1;
                        if work > limits.edges {
                            return None;
                        }
                        let width = n + fe.len;
                        if short_only && width > 2 && !(start == 0 && fe.source == 2) {
                            continue;
                        }
                        let approx = parent.approx || fe.cost_pos;
                        if exact_only
                            && approx
                            && width > 2
                            && !possible[fingerprint(seed, &edges[fe.idx].text) as usize]
                        {
                            continue;
                        }
                        let mut local = i64::from(brain_stat::StatBrain::scalar_score(
                            fe.first_tok,
                            $raw_local,
                        ));
                        if neural_needs_all_ends {
                            if !fe.one_char {
                                let e = &edges[fe.idx];
                                let mut history = (parent.h.0 << 16) | fe.first_tok as u64;
                                for c in e.text.chars().skip(1) {
                                    let tok = token(c);
                                    local += self.brain.stat().score(history, tok) as i64;
                                    history = (history << 16) | tok as u64;
                                }
                            }
                            let gain = if fe.has_prior {
                                edges[fe.idx].lexical_gain(local)
                            } else {
                                0
                            };
                            let score = parent.g + local + gain + fe.delta;
                            neural_ends.push((fe.idx, j, score, fe.hint));
                            continue;
                        }
                        let alias = if fe.one_char {
                            parent.alias
                                || fe.is_alias_src
                                || (parent_may_conflict
                                    && self.lex.base.as_ref().is_some_and(|b| {
                                        let mut c = parent.conflict.clone();
                                        b.advance(&mut c, fe.first_char, fe.first_syl)
                                    }))
                        } else {
                            let e = &edges[fe.idx];
                            let mut history = parent.h.0;
                            let mut conflict = parent.conflict.clone();
                            let mut alias = parent.alias || fe.is_alias_src;
                            for (pos, c) in e.text.chars().enumerate() {
                                if let Some(base) = &self.lex.base {
                                    alias |= base.advance(&mut conflict, c, e.ids[pos]);
                                }
                                let tok = token(c);
                                if pos > 0 {
                                    local += self.brain.stat().score(history, tok) as i64;
                                }
                                history = (history << 16) | tok as u64;
                            }
                            alias
                        };
                        let gain = if fe.has_prior {
                            edges[fe.idx].lexical_gain(local)
                        } else {
                            0
                        };
                        let score = parent.g + local + gain + fe.delta;
                        let i = fe.idx;
                        if terminal {
                            let e = &edges[i];
                            let first = parent.ev.first().map_or(fe.source, |ev| ev.source.0);
                            let pass = width <= 2
                                || !mode.measures_margin() && {
                                    let id = bucket(
                                        q,
                                        width,
                                        if n == 0 { fe.source } else { 0 },
                                        true,
                                        approx,
                                        parent.edited,
                                        alias,
                                        parent.english,
                                        true,
                                    );
                                    self.brain
                                        .stat()
                                        .calibration
                                        .estimate(id)
                                        .is_some_and(|est| {
                                            action::admission(est, &self.limits).0 == Route::Pass
                                        })
                                };
                            let offset = texts.len();
                            texts.push_str(&parent.text);
                            texts.push_str(&e.text);
                            ends.push((
                                (alias, Reverse(score), approx),
                                offset..texts.len(),
                                (first, i, j),
                                pass,
                            ));
                            continue;
                        }
                        let source = if n == 0 { fe.source } else { 0 };
                        ranks.push((
                            alias,
                            Reverse(score + i64::from(fe.hint)),
                            approx,
                            i,
                            j,
                            (source as u8) * 4 + width.min(3) as u8,
                        ));
                    }};
                }

                if small_direct {
                    let rows = if let Some((h, r)) = last_rows
                        && h == parent.h.0
                    {
                        r
                    } else {
                        let r = lm.prepare_rows(parent.h.0);
                        last_rows = Some((parent.h.0, r));
                        r
                    };
                    for fe in &group.uncond {
                        let raw_local = lm.score_prepared(&rows, fe.first_tok);
                        eval_edge!(fe, raw_local);
                    }
                    for (k, &tok) in group.cond_toks.iter().enumerate() {
                        let (raw_local, hit) = lm.score_prepared_cond(&rows, tok);
                        if !hit {
                            continue;
                        }
                        let fe = &group.cond_edges[k];
                        eval_edge!(fe, raw_local);
                    }
                    continue;
                }

                let c0 = parent.h.0 as u16;
                let (bi_gs, bi_back) = if let Some((prev_c0, gs, bk)) = last_bi
                    && prev_c0 == c0
                {
                    (gs, bk)
                } else {
                    *bi_epoch = bi_epoch.wrapping_add(1);
                    if *bi_epoch == 0 {
                        bi_stamps.fill(0);
                        *bi_epoch = 1;
                    }
                    let gs = *bi_epoch;
                    let bk = if parent.h.0 == 0 {
                        0
                    } else {
                        lm.scatter_bigram(c0, |t, v| {
                            let idx = tok_slot(t);
                            bi_stamps[idx] = gs;
                            bi_vals[idx] = v as i16;
                        })
                    };
                    last_bi = Some((c0, gs, bk));
                    (gs, bk)
                };
                let (hi_gs, hi_back, hi_any) = if let Some((prev_h, gs, bk, any)) = last_hi
                    && prev_h == parent.h.0
                {
                    (gs, bk, any)
                } else {
                    *hi_epoch = hi_epoch.wrapping_add(1);
                    if *hi_epoch == 0 {
                        hi_stamps.fill(0);
                        *hi_epoch = 1;
                    }
                    let gs = *hi_epoch;
                    let mut any = false;
                    let bk = lm.scatter_higher_orders(parent.h.0, |t, v| {
                        let idx = tok_slot(t);
                        hi_stamps[idx] = gs;
                        hi_vals[idx] = v;
                        any = true;
                    });
                    last_hi = Some((parent.h.0, gs, bk, any));
                    (gs, bk, any)
                };
                let total_back = hi_back + bi_back;
                if !hi_any {
                    for fe in &group.uncond {
                        let t_idx = tok_slot(fe.first_tok);
                        let raw_local = if bi_stamps[t_idx] == bi_gs {
                            i32::from(bi_vals[t_idx]) + hi_back
                        } else {
                            fe.unigram + total_back
                        };
                        eval_edge!(fe, raw_local);
                    }
                    for (k, &tok) in group.cond_toks.iter().enumerate() {
                        let t_idx = tok_slot(tok);
                        if bi_stamps[t_idx] != bi_gs {
                            continue;
                        }
                        let fe = &group.cond_edges[k];
                        eval_edge!(fe, i32::from(bi_vals[t_idx]) + hi_back);
                    }
                } else {
                    for fe in &group.uncond {
                        let t_idx = tok_slot(fe.first_tok);
                        let raw_local = if hi_stamps[t_idx] == hi_gs {
                            hi_vals[t_idx]
                        } else if bi_stamps[t_idx] == bi_gs {
                            i32::from(bi_vals[t_idx]) + hi_back
                        } else {
                            fe.unigram + total_back
                        };
                        eval_edge!(fe, raw_local);
                    }
                    for (k, &tok) in group.cond_toks.iter().enumerate() {
                        let t_idx = tok_slot(tok);
                        let raw_local = if hi_stamps[t_idx] == hi_gs {
                            hi_vals[t_idx]
                        } else if bi_stamps[t_idx] == bi_gs {
                            i32::from(bi_vals[t_idx]) + hi_back
                        } else {
                            continue;
                        };
                        let fe = &group.cond_edges[k];
                        eval_edge!(fe, raw_local);
                    }
                }
            }
        }
        drop(lm_cache);
        if neural_fast && terminal && !self.brain.stat().calibration.margin() {
            let mut kept = Vec::with_capacity(neural_ends.len());
            for (i, j, score, hint) in neural_ends.drain(..) {
                let e = &edges[i];
                kept.push(self.fast_extend(q, &cols[e.start][j], e, score, hint)?);
            }
            return Some(kept);
        }
        if terminal {
            // Only complete effects compete here. Prefix reservations use other cuts.
            // Keep a full page per queue, including every competing explanation
            // of a retained effect so projection still detects ambiguous learning.
            if mode.measures_margin() {
                if let Some(base) = self.surface_index(q) {
                    let top =
                        surface::shortlist(ends.iter().filter(|&((alias, ..), ..)| !alias).map(
                            |((_, Reverse(score), _), range, _, _)| (*score, &texts[range.clone()]),
                        ));
                    *guidance = Some(surface::rank(&top, |text| base.contains_surface(text)));
                }
                // Retain the original raw tie break (exact before text).
                // The runner needs a third distinct effect for its own margin.
                // Keep *all* their explanations (including losing aliases) so
                // ambiguity, learning and the winning evidence stay unchanged.
                let best = |except: &[Option<&str>]| {
                    ends.iter()
                        .filter(|(rank, range, _, _)| {
                            !rank.0 && !except.contains(&Some(&texts[range.clone()]))
                        })
                        .min_by_key(|(rank, range, _, _)| (*rank, &texts[range.clone()]))
                        .map(|(_, range, _, _)| &texts[range.clone()])
                };
                let winner = best(&[]);
                let runner = best(&[winner]);
                let third = best(&[winner, runner]);
                ends.retain(|(_, range, _, short)| {
                    let text = &texts[range.clone()];
                    *short
                        || [winner, runner, third].contains(&Some(text))
                        || lexical.contains(text)
                });
            }
            ends.sort_unstable_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| texts[a.1.clone()].cmp(&texts[b.1.clone()]))
                    .then_with(|| a.2.cmp(&b.2))
            });
            let mut seen = HashMap::with_capacity(ends.len());
            let mut counts = [0; 2];
            let mut selected = vec![];
            let mut competitors = 0;
            for ((alias, Reverse(score), _), range, (_, i, j), pass) in ends.drain(..) {
                // Record a losing gate decision too: a weaker explanation
                // may not rescue this effect. Keep all duplicates of winners.
                let text = &texts[range];
                let take = *seen.entry(text).or_insert_with(|| {
                    if lexical.contains(text) {
                        return true;
                    }
                    let count = &mut counts[alias as usize];
                    // Keep short effects independently of both score gaps.
                    let compete = mode.measures_margin() && !alias && competitors < 3;
                    competitors += usize::from(compete);
                    let take = pass && *count < V1Policy::PAGE_LIMIT;
                    *count += usize::from(take);
                    compete || take
                });
                if take {
                    selected.push((i, j, score));
                }
            }
            // The abbreviation cap breaks score ties in graph order.
            if lexical.len() > 1 {
                selected.sort_unstable_by_key(|&(i, j, _)| (i, j));
            }
            let mut kept = Vec::with_capacity(selected.len());
            for (i, j, score) in selected {
                let e = &edges[i];
                let hint = if neural_fast { edge_bonus[i].1 } else { 0 };
                kept.push(self.fast_extend(q, &cols[e.start][j], e, score, hint)?);
            }
            return Some(kept);
        }
        // Protection is independent of the ordinary beam. Partition regular and
        // alias queues so both use O(N) select_nth instead of sorting 30k+ rows.
        let beam = limits.states as usize;
        let merge = self.merge_continuations(q);
        let scan = scan_limit(beam, merge);
        let shrink = |slice: &mut [RankRow], out: &mut Vec<RankRow>| {
            if slice.len() > scan {
                slice.select_nth_unstable(scan);
                let mut protected = [None; 48];
                for &rank in &slice[scan..] {
                    let key = rank.2 as usize * 24 + usize::from(rank.5);
                    let best = &mut protected[key];
                    if best.is_none_or(|old| rank < old) {
                        *best = Some(rank);
                    }
                }
                out.extend_from_slice(&slice[..scan]);
                out.extend(protected.into_iter().flatten());
            } else {
                out.extend_from_slice(slice);
            }
        };
        if scratch.ranks.len() > scan {
            let mut mid = 0;
            for idx in 0..scratch.ranks.len() {
                if !scratch.ranks[idx].0 {
                    scratch.ranks.swap(mid, idx);
                    mid += 1;
                }
            }
            scratch.ranks_compact.clear();
            let (reg, ali) = scratch.ranks.split_at_mut(mid);
            shrink(reg, &mut scratch.ranks_compact);
            shrink(ali, &mut scratch.ranks_compact);
            std::mem::swap(&mut scratch.ranks, &mut scratch.ranks_compact);
        }
        scratch.ranks.sort_unstable();
        let mut seen = [false; 96];
        let mut counts = [0; 2];
        let mut scanned = [0; 2];
        let mut kept = Vec::with_capacity(beam.min(scratch.ranks.len()));
        for (alias, Reverse(rank_score), approx, i, j, class) in scratch.ranks.drain(..) {
            let n = &mut counts[alias as usize];
            let key = (alias as usize * 2 + approx as usize) * 24 + usize::from(class);
            let first = !seen[key];
            seen[key] = true;
            scanned[alias as usize] += 1;
            if first || (*n < limits.states && scanned[alias as usize] <= scan) {
                let e = &edges[i];
                let hint = if neural_fast { edge_bonus[i].1 } else { 0 };
                let path =
                    self.fast_extend(q, &cols[e.start][j], e, rank_score - i64::from(hint), hint)?;
                if !merge || !Self::dominated(&kept, &path) {
                    *n += 1;
                    kept.push(path);
                }
            }
        }
        Some(kept)
    }
    fn column(
        &self,
        q: &Query,
        p: &Prepared,
        cols: &[Column],
        edges: &[ArcEdge],
        aux: &str,
        short_end: bool,
    ) -> Column {
        let mut scratch = self.take_scratch();
        let row = self.column_inner(q, p, cols, edges, aux, short_end, &mut scratch);
        self.put_scratch(scratch);
        row
    }
    #[allow(clippy::too_many_arguments)]
    fn column_inner(
        &self,
        q: &Query,
        p: &Prepared,
        cols: &[Column],
        edges: &[ArcEdge],
        aux: &str,
        short_end: bool,
        scratch: &mut SolverScratch,
    ) -> Column {
        let mut row = vec![];
        scratch.counts.clear();
        scratch.succ_used = 0;
        scratch.succ_slots.resize_with(cols.len(), Vec::new);
        for slots in &mut scratch.succ_slots {
            slots.clear();
        }
        let mut work = [0u32; 2];
        // Skipping rejected terminals must never free edge budget for a later path.
        let short_end = short_end
            && edges.iter().map(|e| cols[e.start].len()).sum::<usize>()
                <= self.brain.contract().limits.edges as usize;
        let initial = self.initial_chars(q, cols);
        for e in edges {
            let count = scratch
                .counts
                .entry((e.start, e.cost, e.source))
                .or_insert(0);
            *count += 1;
            let parents = &cols[e.start];
            if scratch.succ_slots[e.start].len() < parents.len() {
                scratch.succ_slots[e.start].resize(parents.len(), None);
            }
            let han = e.text.chars().all(plain_han);
            let width = e.text.chars().count();
            let conditional = e.source == 1 && *count > e.unconditional_chars(initial);
            for (pi, parent) in parents.iter().take(e.parent_limit()).enumerate() {
                if short_end
                    && han
                    && !(e.start == 0 && e.source == 2)
                    && parent.han_len.is_some_and(|v| v + width > 2)
                {
                    continue;
                }
                if conditional {
                    let t = token(e.text.chars().next().unwrap());
                    let Some(lm) = &self.brain.stat().lm else {
                        continue;
                    };
                    let hit = match scratch.succ_slots[e.start][pi] {
                        Some(idx) => {
                            let bits = &scratch.succ_pool[idx];
                            bits[t as usize / 64] & (1 << (t % 64)) != 0
                        }
                        None if scratch.succ_used < SUCC_POOL_MAX => {
                            let idx = scratch.succ_used;
                            scratch.succ_used += 1;
                            if idx == scratch.succ_pool.len() {
                                scratch.succ_pool.push(vec![0u64; SUCC_WORDS]);
                            } else {
                                scratch.succ_pool[idx].fill(0);
                            }
                            let hit = {
                                let bits = &mut scratch.succ_pool[idx];
                                lm.successors(parent.h.0, |v| {
                                    bits[v as usize / 64] |= 1 << (v % 64)
                                });
                                bits[t as usize / 64] & (1 << (t % 64)) != 0
                            };
                            scratch.succ_slots[e.start][pi] = Some(idx);
                            hit
                        }
                        None => {
                            let mut found = false;
                            lm.successors(parent.h.0, |v| {
                                if v == t {
                                    found = true;
                                }
                            });
                            found
                        }
                    };
                    if !hit {
                        continue;
                    }
                }
                if let Some(path) = self.extend(q, p, parent, e, aux) {
                    let used = &mut work[path.alias as usize];
                    if e.source != 4 && *used >= self.brain.contract().limits.edges {
                        continue;
                    }
                    *used += 1;
                    row.push(path)
                }
            }
        }
        row
    }
    fn prune(&self, q: &Query, mut row: Column) -> Column {
        let merge = self.merge_continuations(q);
        let beam = self.brain.contract().limits.states;
        let scan = scan_limit(beam as usize, merge);
        row.sort_by_key(|a| (a.alias, Reverse(a.g + a.hint as i64), a.approx));
        let mut kept = vec![];
        let mut count = [0, 0];
        let mut scanned = [0, 0];
        let mut protected = std::collections::HashSet::new();
        for path in row {
            let n = &mut count[path.alias as usize];
            let class = (
                path.alias,
                path.approx,
                path.aux,
                path.source,
                path.han_len.unwrap_or_else(|| visible(&path.text)).min(3),
            );
            scanned[path.alias as usize] += 1;
            let is_protected = protected.insert(class);
            let is_pin = path.pin.is_some();
            if is_protected || is_pin || (*n < beam && scanned[path.alias as usize] <= scan) {
                if merge && !is_protected && !is_pin && Self::dominated(&kept, &path) {
                    continue;
                }
                *n += 1;
                kept.push(path)
            }
        }
        kept
    }
    fn surface_index(&self, q: &Query) -> Option<&dict::ReadingIndex<'_>> {
        if q.goal == Goal::Compose
            && q.scheme.0 == 0
            && !q.raw.contains('`')
            && self.brain.statistical_only()
            && self.brain.stat().lm.is_some()
            && self.opt.bindings.is_empty()
        {
            self.lex.base.as_ref()
        } else {
            None
        }
    }

    pub(super) fn search(
        &self,
        q: &Query,
        raw: &str,
        aux: &str,
        reuse: bool,
        reference: bool,
        mode: Ends,
    ) -> Vec<Action> {
        self.search_ranked(q, raw, aux, reuse, reference, mode).0
    }

    pub(super) fn search_ranked(
        &self,
        q: &Query,
        raw: &str,
        aux: &str,
        reuse: bool,
        reference: bool,
        mode: Ends,
    ) -> (Vec<Action>, Option<surface::Guidance>) {
        self.search_with_profile(q, raw, aux, reuse, reference, mode, None)
    }

    #[allow(clippy::too_many_arguments)] // keeps the established search entry signature
    fn search_with_profile(
        &self,
        q: &Query,
        raw: &str,
        aux: &str,
        reuse: bool,
        reference: bool,
        mode: Ends,
        snapshot: Option<(&profile::ProfileSnapshot, u64)>,
    ) -> (Vec<Action>, Option<surface::Guidance>) {
        let mut guidance = None;
        let p = if raw.len() < q.raw.len() && matches!(q.goal, Goal::ToCut(_)) {
            let mut sub = q.clone();
            sub.raw = raw;
            sub.cursor = RawPos::new(raw, q.cursor.byte().min(raw.len())).unwrap();
            sub.stamp.raw = raw.into();
            sub.stamp.cursor = sub.cursor.byte();
            self.brain.prepare(&sub, &mut EncodeCache(vec![]))
        } else if reuse && self.fast_paths() {
            self.brain.prepare(q, &mut self.encode_cache.borrow_mut())
        } else {
            self.brain.prepare(q, &mut EncodeCache(vec![]))
        };
        let n = raw.len();
        let key = Snapshot::new(q);
        let mut cols = vec![vec![Path {
            han_len: Some(0),
            h: self.graph_history(q, &p),
            brain_state: self.brain.initial_state(q),
            ..Default::default()
        }]];
        let mut abbr = Vec::new();
        let mut abbr_valid = 0usize;
        if reuse
            && let Some(old) = self.cache.take()
            && old.key == key
            // A complete abbreviation can change the prior of every prefix.
            && old.cols.first().and_then(|c| c.first()).is_some_and(|root| root.h == cols[0][0].h)
        {
            let common = old
                .raw
                .bytes()
                .zip(raw.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            let safe = reusable(&old.raw, raw, self.brain.contract().dependency)
                .min(old.raw.len().saturating_sub(1))
                .min(n.saturating_sub(1));
            cols = old.cols;
            cols.truncate(safe + 1);
            abbr = old.abbr;
            abbr_valid = common.min(abbr.len().saturating_sub(1));
            abbr.truncate(abbr_valid + 1);
            #[cfg(test)]
            self.reused.set(self.reused.get() + safe);
        }
        let g = if reuse && !reference {
            self.graph_inner(
                q,
                &p,
                raw,
                reference,
                cols.len() - 1,
                Some((&mut abbr, abbr_valid)),
            )
        } else {
            self.graph(q, &p, raw, reference, cols.len() - 1)
        };
        let mut continuation = vec![false; n + 1];
        continuation[n] = true;
        // Compare a prefix to a complete write by charging for the remaining
        // keys. A cheap, text-independent syllable walk avoids making a bad
        // split look good just because it consumes many bytes. Charge an
        // unparseable byte (such as a split-syllable vowel) at least as much as
        // an abbreviated syllable so non-continuable mid-syllable cuts never
        // bypass the suffix charge. Never charge a made-up EOS to an open
        // prefix. A full write pays zero, including personal hits added outside
        // this graph.
        const SUFFIX_STEP: i64 = V1Policy::SUFFIX_STEP;
        const SUFFIX_SKIP: i64 = V1Policy::SUFFIX_SKIP;
        let mut suffix = vec![i64::MAX; n + 1];
        suffix[n] = 0;
        // Channel-only distance, independent of LM rank and beam survival.
        // An implicit Chinese cut must lie on a least-loss spelling. Explicit
        // ToCut, manual bindings and literal/English paths remain independent.
        // Retain the union of cuts on equally cheap parses. A one-letter
        // syllable such as m and an abbreviation of men license the same
        // boundary even though their reading costs in the LM graph differ.
        let mut cuts = [0u128; 81];
        let mut loss = [i32::MAX; 81];
        loss[n] = 0;
        for j in (1..=n).rev() {
            if raw.as_bytes()[j - 1] == b'\'' {
                loss[j - 1] = loss[j];
                cuts[j - 1] = cuts[j] | (1 << j);
                suffix[j - 1] = suffix[j];
                continuation[j - 1] = continuation[j];
            } else {
                suffix[j - 1] = suffix[j - 1].min(suffix[j].saturating_add(SUFFIX_SKIP));
            }
            for e in &g[j] {
                if e.source == 1 && matches!(e.kind, ChannelKind::Exact | ChannelKind::Abbreviation)
                {
                    let cost = loss[j].saturating_add(e.cost);
                    if cost < loss[e.start] {
                        loss[e.start] = cost;
                        cuts[e.start] = cuts[j] | (1 << j);
                    } else if cost == loss[e.start] {
                        cuts[e.start] |= cuts[j] | (1 << j);
                    }
                }
                // Count the underlying character arcs once. They are
                // available even on sealed columns.
                if e.source == 2 && e.kind == ChannelKind::Abbreviation {
                    continue;
                }
                let cost = SUFFIX_STEP * e.ids.len().max(1) as i64 + i64::from(e.cost);
                suffix[e.start] = suffix[e.start].min(suffix[j].saturating_add(cost));
                if continuation[j] && (e.cost == 0 || e.kind == ChannelKind::Abbreviation) {
                    continuation[e.start] = true;
                }
            }
        }
        let mut actions = vec![];
        if reference {
            // Independent depth-first traversal over every incoming alignment, with
            // no proposal shortlist, open-state merge or beam.
            let mut stack = vec![(0, cols[0][0].clone())];
            cols.resize(n + 1, vec![]);
            while let Some((i, parent)) = stack.pop() {
                if i > 0 {
                    cols[i].push(parent.clone())
                }
                if raw.as_bytes().get(i) == Some(&b'\'') {
                    if i > 0 {
                        stack.push((i + 1, parent))
                    }
                    continue;
                }
                for e in g.iter().flatten().filter(|e| e.start == i) {
                    if let Some(path) = self.extend(q, &p, &parent, e, aux) {
                        stack.push((e.end, path))
                    }
                }
            }
        } else {
            for j in cols.len()..=n {
                // Margin and calibrated queues discard losers. If a verified
                // adjustment participates, score the open terminal once before
                // choosing competitors, surface guidance or prefix support.
                // A miss must retain the original fast queue and its tie order.
                let full_row = || {
                    if raw.as_bytes()[j - 1] == b'\'' {
                        let mut row = if j == 1 { vec![] } else { cols[j - 1].clone() };
                        // Terminal whole-word proposals can span a final separator.
                        if j == n {
                            row.extend(
                                g[j].iter()
                                    .filter(|e| e.kind == ChannelKind::Abbreviation)
                                    .filter_map(|e| self.extend(q, &p, &cols[0][0], e, aux)),
                            );
                        }
                        row
                    } else {
                        self.column(
                            q,
                            &p,
                            &cols,
                            &g[j],
                            aux,
                            matches!(mode, Ends::Short) && j == n,
                        )
                    }
                };
                let mut open = None;
                if j == n
                    && let Some((snap, now)) = snapshot
                {
                    let mut hits = self.personal(q, &p, &cols[0][0], raw, snap, now);
                    if aux.is_empty() {
                        self.abbreviated_hits(snap, now, &g[n], &mut hits);
                    }
                    if !hits.is_empty() {
                        let mut row = full_row();
                        if apply_personal(hits, &mut row, &mut actions) {
                            cols.push(row);
                            continue;
                        }
                        open = Some(row);
                    }
                }
                if self.fast_paths()
                    && (j < n || mode.emits_terminals())
                    && raw.as_bytes()[j - 1] != b'\''
                    && aux.is_empty()
                    && let Some(row) = self.statistical_column(
                        q,
                        &p,
                        &cols,
                        &g[j],
                        if j == n { mode } else { Ends::All },
                        &mut guidance,
                    )
                {
                    cols.push(row);
                    continue;
                }
                let row = open.unwrap_or_else(full_row);
                cols.push(if j == n { row } else { self.prune(q, row) })
            }
        }
        let mut proofs = Vec::new();
        // Exact dictionary prefixes do not need a calibration bucket.
        // Approximate dictionary words must consume the whole input.
        let short_prefix = mode.protects_short()
            || mode.calibrated() && !self.limits.iter().any(|t| t.bucket.0 & 4 != 0);
        for j in 1..=n {
            if raw[j..].starts_with('\'') || (!aux.is_empty() && j != n) {
                continue;
            }
            for path in &cols[j] {
                let lexical = path.ev.len() == 1
                    && path.ev[0].source == SourceId(2)
                    && (j == n || !path.approx)
                    && !path.alias
                    && path.ev[0].raw.start().byte() == 0;
                if ((matches!(mode, Ends::Short) || j < n && short_prefix)
                    && path.han_len.is_some_and(|v| v > 2)
                    && !lexical)
                    || path.aux != aux.len()
                {
                    continue;
                }
                if j < n
                    && q.goal == Goal::Compose
                    && loss[0] != i32::MAX
                    && !path.english
                    && !path.alias
                    && path.ev.iter().all(|e| matches!(e.source, SourceId(1 | 2)))
                    && cuts[0] & (1 << j) == 0
                {
                    continue;
                }
                let cut = if aux.is_empty() { j } else { q.raw.len() };
                if let Goal::ToCut(k) = q.goal {
                    let x = k.byte();
                    if cut != x + q.raw[x..].bytes().take_while(|&b| b == 39).count() {
                        continue;
                    }
                }
                // A full-composition prefix must also occur on a surviving complete walk.
                if matches!(q.goal, Goal::ToCut(_))
                    && j < n
                    && !cols[n].iter().any(|end| {
                        end.text.starts_with(&path.text)
                            && end.ev.len() > path.ev.len()
                            && end.ev[path.ev.len()].raw.start().byte() == cut
                            && path
                                .ev
                                .iter()
                                .zip(&end.ev)
                                .all(|(x, y)| x.align == y.align && x.reading == y.reading)
                    })
                {
                    continue;
                }
                let mut a = self.finish(q, &p, path, cut, continuation[j]);
                if q.goal == Goal::Compose {
                    a.score -= suffix[j];
                }
                if j == n
                    && let Some(proof) = path.spelling
                {
                    proofs.push((actions.len(), proof));
                }
                actions.push(a)
            }
        }
        if q.goal == Goal::Compose
            && !(matches!(mode, Ends::Short) || mode.calibrated())
            && self.brain.statistical_only()
            && self.brain.stat().lm.is_some()
        {
            if guidance.is_none()
                && let Some(base) = self.surface_index(q)
            {
                let top = surface::shortlist(
                    actions
                        .iter()
                        .filter(|a| !a.alias() && a.rest(raw) == Some(""))
                        .map(|a| (a.score, a.display.as_ref())),
                );
                guidance = Some(surface::rank(&top, |text| base.contains_surface(text)));
            }
            support_prefixes(q, &mut actions, guidance.as_ref().and_then(|g| g.prefix));
        }
        initials::restrict(
            q,
            &self.lex,
            self.brain.stat(),
            &proofs,
            loss[0] == 0,
            &mut actions,
        );
        if reuse {
            cols.pop();
            self.cache.replace(Some(Cached {
                key,
                raw: raw.to_string(),
                cols,
                abbr,
            }));
        }
        (actions, guidance)
    }
    /// Snapshot is borrowed for this solve only. Personal edges bypass beam
    /// truncation but use the ordinary scoring, classification and slot path.
    pub fn solve_snapshot<'q>(
        &self,
        mut q: Query<'q>,
        snap: &'q profile::ProfileSnapshot,
        now: u64,
    ) -> Draft {
        use profile::ProfileView as _;
        q.profile = snap.contract_view();
        if !q.grant.personal
            || q.profile.permission_epoch != q.grant.epoch
            || snap.deletion_watermark() != q.stamp.deletion
            || !q.profile.index.is_some_and(|i| i.id == q.stamp.profile)
        {
            q.profile.index = None;
            // run_inner invalidates reading tickets on every ordinary solve.
            // Public readings retain only their own stamp-bound continuation.
            self.cache.take();
            self.encode_cache.borrow_mut().0.clear();
            return self.run(&q, false, false, true);
        }
        self.run_inner(
            &q,
            true,
            false,
            true,
            Some((snap, now)),
            #[cfg(feature = "e1-export")]
            None,
        )
    }
    /// Resolve whole, exact pairs through the selected layout, intersecting
    /// ambiguous pairs with the stored canonical readings. No tail completion,
    /// edit, resynchronization or inferred segmentation can authorize a hit.
    fn personal_keys(
        &self,
        snap: &profile::ProfileSnapshot,
        raw: &str,
        scheme: u64,
    ) -> std::collections::BTreeSet<String> {
        let mut keys = snap.exact_keys(raw);
        if scheme != 0 {
            // Latin spelling remains available in every layout.
            keys.retain(|k| k.is_ascii() && k.eq_ignore_ascii_case(raw));
            let mut rows = vec![];
            let mut rest = raw;
            while !rest.is_empty() {
                let Some(pair) = rest.get(..2) else {
                    return keys;
                };
                let row: Vec<_> = self
                    .lex
                    .sounds(pair, scheme, false, &self.opt)
                    .into_iter()
                    .filter(|s| s.cost == 0)
                    .filter_map(|s| {
                        self.lex
                            .canonical
                            .get(usize::from(s.syl))
                            .map(|s| s.as_ref())
                    })
                    .collect();
                if row.is_empty() {
                    return keys;
                }
                rows.push(row);
                rest = rest[2..].trim_start_matches('\'');
            }
            keys.extend(snap.reading_keys(&rows));
        }
        keys
    }

    fn personal_reading(&self, raw: &str, key: &str, scheme: u64) -> Option<Vec<(u16, usize)>> {
        let mut rest = raw;
        let mut reading = Vec::new();
        for syllable in key.split('\'') {
            let sound = self.lex.spell.get(syllable)?.iter().find(|s| s.cost == 0)?;
            if scheme == 0 {
                rest = rest.strip_prefix(syllable)?;
            } else {
                // The same two letters could also have come from the Latin
                // index. They confer no authority as an unmapped pair.
                if !self
                    .lex
                    .sounds(rest.get(..2)?, scheme, false, &self.opt)
                    .iter()
                    .any(|s| s.cost == 0 && s.syl == sound.syl)
                {
                    return None;
                }
                rest = rest.get(2..)?;
            }
            reading.push((sound.syl, raw.len() - rest.len()));
            rest = rest.trim_start_matches('\'');
        }
        rest.is_empty().then_some(reading)
    }

    fn verified_surface(&self, text: &str, ids: &[u16]) -> bool {
        if self.lex.word_matches(ids).is_some_and(|mut rows| {
            rows.any(|w| word_src(w) != 2 && self.lex.surface(word_id(w)) == text)
        }) {
            return true;
        }
        text.chars().count() == ids.len()
            && text
                .chars()
                .zip(ids)
                .all(|(ch, id)| self.lex.chars.get(id).is_some_and(|cs| cs.contains(&ch)))
    }

    // Only the installed reading can retrieve a canonical adjustment. Never
    // transfer a literal binding/pin or promote a paid path to exact learning.
    fn abbreviated_hits(
        &self,
        snap: &profile::ProfileSnapshot,
        now: u64,
        edges: &[ArcEdge],
        hits: &mut Personal,
    ) {
        let scale = self.brain.contract().scale;
        for edge in edges
            .iter()
            .filter(|e| e.start == 0 && e.source == 2 && e.kind == ChannelKind::Abbreviation)
        {
            let key = edge
                .ids
                .iter()
                .map(|&id| self.lex.canonical[id as usize].as_ref())
                .collect::<Vec<_>>()
                .join("'");
            let Some(score) = snap
                .ordinary_scores(&key, now)
                .get(edge.text.as_str())
                .copied()
            else {
                continue;
            };
            let delta = profile_delta(&scale, score.net_score);
            if delta != 0 && score.pin_order.is_none() && !score.manual_binding {
                hits.entry(edge.text.as_str().into())
                    .or_default()
                    .variants
                    .push(PersonalHit {
                        reading: edge
                            .ids
                            .iter()
                            .zip(edge.ends)
                            .map(|(&id, end)| (id, end as usize))
                            .collect(),
                        abbreviated: true,
                        delta,
                    });
            }
        }
    }

    /// Only verified adjustments or admissible new edges can change the
    /// terminal pool. Prepare once, using the independent ToCut input too.
    fn personal(
        &self,
        q: &Query,
        p: &Prepared,
        root: &Path,
        raw: &str,
        snap: &profile::ProfileSnapshot,
        now: u64,
    ) -> Personal {
        let mut hits = Personal::new();
        let end = raw.len();
        let raw = raw.trim_end_matches('\'');
        if raw.is_empty() || raw.starts_with('\'') || q.raw.contains('`') {
            return hits;
        }
        let scale = self.brain.contract().scale;
        for key in self.personal_keys(snap, raw, q.scheme.0) {
            let reading = self
                .personal_reading(raw, &key, q.scheme.0)
                .unwrap_or_default();
            let ids: Vec<_> = reading.iter().map(|&(id, _)| id).collect();
            for (text, score) in snap.ordinary_scores(&key, now) {
                let explicit = score.pin_order.is_some() || score.manual_binding;
                let english = text.is_ascii()
                    && text.eq_ignore_ascii_case(raw)
                    && key.eq_ignore_ascii_case(raw);
                if explicit {
                    // A user's literal same-key binding is itself authority.
                    // Cross-layout use still requires a canonical pair walk.
                    if !english
                        && reading.is_empty()
                        && !(q.scheme.0 == 0 && key.eq_ignore_ascii_case(raw))
                    {
                        continue;
                    }
                } else if !english && (reading.is_empty() || !self.verified_surface(text, &ids)) {
                    continue;
                }
                let delta = profile_delta(&scale, score.net_score);
                let propose =
                    explicit || score.manual_phrase || profile_delta(&scale, score.auto_score) > 0;
                if !propose && delta == 0 {
                    continue;
                }
                let target = hits.entry(text.into()).or_default();
                if !explicit {
                    target.variants.push(PersonalHit {
                        abbreviated: false,
                        reading: if english { vec![] } else { reading.clone() },
                        delta,
                    });
                }
                if !propose {
                    continue;
                }
                let mut ends = NO_ENDS;
                if !explicit && !english && text.chars().count() == reading.len() {
                    for (slot, &(_, at)) in ends.iter_mut().zip(&reading) {
                        *slot = at as u8;
                    }
                }
                let edge = ArcEdge {
                    start: 0,
                    end,
                    text: EdgeText::from_str(text),
                    ids: if explicit || english {
                        EdgeIds::empty()
                    } else {
                        EdgeIds::from_slice(&ids)
                    },
                    prior: None,
                    cost: 0,
                    kind: ChannelKind::Exact,
                    source: 4,
                    pin: score.pin_order,
                    ends,
                };
                let Some(mut path) = self.extend(q, p, root, &edge, "") else {
                    continue;
                };
                if path.alias {
                    continue;
                }
                // An ordinary personal proposal never borrows a dictionary
                // word's calibration or the explicit route of a user binding.
                path.english = english;
                path.g = match path.g.checked_add(delta) {
                    Some(g) => g,
                    None => continue,
                };
                if !explicit {
                    path.ev[0].tier = Tier::Regular;
                }
                let mut a = self.finish(q, p, &path, end, end == q.raw.len());
                a.flags.automatic = false;
                if !explicit
                    && visible(text) > 2
                    && (self.brain.stat().calibration.margin()
                        || !a
                            .quality
                            .estimate
                            .is_some_and(|e| action::admission(e, &self.limits).0 == Route::Pass))
                {
                    continue;
                }
                let rank = |a: &Action| {
                    (
                        a.flags.pin.is_none(),
                        a.flags.pin,
                        a.evidence[0].tier != Tier::Manual,
                        Reverse(a.score),
                    )
                };
                if target
                    .proposal
                    .as_ref()
                    .is_none_or(|old| rank(&a) < rank(old))
                {
                    target.proposal = Some(a);
                }
            }
        }
        hits.retain(|_, target| {
            target.proposal.is_some() || target.variants.iter().any(|v| v.delta != 0)
        });
        hits
    }
    fn run(&self, q: &Query, reuse: bool, reference: bool, gate: bool) -> Draft {
        self.run_inner(
            q,
            reuse,
            reference,
            gate,
            None,
            #[cfg(feature = "e1-export")]
            None,
        )
    }
    #[cfg_attr(feature = "e1-export", allow(clippy::too_many_arguments))]
    fn run_inner(
        &self,
        q: &Query,
        reuse: bool,
        reference: bool,
        gate: bool,
        snapshot: Option<(&profile::ProfileSnapshot, u64)>,
        #[cfg(feature = "e1-export")] trace: Option<&mut e1::Trace>,
    ) -> Draft {
        if !valid(q) {
            self.clear();
            return empty(q);
        }
        if matches!(q.goal, Goal::Readings { .. }) {
            return self
                .enumerate(
                    q,
                    match q.goal {
                        Goal::Readings { after, .. } => after,
                        _ => None,
                    },
                    ScanLimit(128),
                )
                .into_page();
        }
        self.tickets.borrow_mut().clear();
        if !reuse {
            self.cache.take();
        }
        if q.goal == Goal::Code && !q.raw.is_empty() {
            self.cache.take();
            let span = RawRange::new(q.raw, 0, q.raw.len()).unwrap();
            return project(
                q.stamp.clone(),
                self.opt
                    .codes
                    .iter()
                    .filter(|(_, code)| code.starts_with(q.raw))
                    .map(|(c, code)| {
                        let mut ev = evidence(span, q.stamp.scope, Tier::Direct, 6, None);
                        ev.typed = KeySeqId(id(q.raw));
                        let mut a = write(&c.to_string(), span.end(), vec![ev], 0);
                        a.flags.exact = code == q.raw;
                        a
                    }),
                &[],
            );
        }
        if !matches!(q.goal, Goal::Compose | Goal::ToCut(_))
            || literal(q.raw)
            || q.raw.is_empty()
            || q.scheme.0 > 4
        {
            self.cache.take();
            return empty(q);
        }
        let (raw, aux) = q.raw.split_once('`').unwrap_or((q.raw, ""));
        if raw != q.raw
            && (!(1..=2).contains(&aux.len()) || !aux.bytes().all(|b| b.is_ascii_lowercase()))
        {
            self.clear();
            return empty(q);
        }
        let stamp = q.stamp.clone();
        let mut distinct = vec![];
        let mut surface_lead = 0;
        let mut actions = if let Goal::ToCut(k) = q.goal {
            self.cache.take();
            if k.byte() == 0 || k.byte() > q.raw.len() || !aux.is_empty() {
                return empty(q);
            }
            let cut = k.byte() + raw[k.byte()..].bytes().take_while(|&b| b == b'\'').count();

            let mut all = if cut < raw.len() {
                self.search(q, raw, "", false, reference, Ends::All)
            } else {
                vec![]
            };
            let mut independent = self
                .search_with_profile(q, &raw[..cut], "", false, reference, Ends::All, snapshot)
                .0;
            if q.scheme.0 != 0 {
                // Only the trailing incomplete pair is forbidden. A prior English
                // segment or a paid resync can change raw parity.
                independent.retain(|a| {
                    a.evidence.last().is_some_and(|e| {
                        e.source != SourceId(1)
                            || e.raw.slice(raw).unwrap().trim_end_matches('\'').len() >= 2
                    })
                });
            }
            // Independent answers win shared effects. Keep a distinct full-path
            // prefix in the first window when there is one.
            all.retain(|x| !independent.iter().any(|y| x.effect == y.effect));
            if let Some(best) = independent
                .iter()
                .filter(|a| !a.alias())
                .map(|a| a.score)
                .max()
            {
                for a in &mut all {
                    a.score = a.score.min(best - 1)
                }
            }
            distinct.extend(all.iter().map(|a| a.effect.clone()));
            independent.append(&mut all);
            independent
        } else {
            if !aux.is_empty() {
                self.cache.take();
            }
            // Keep all intermediate paths for competition, continuation and reuse.
            // Margin calibration needs competing complete effects before admission.
            let mode = if !self.fast_paths()
                || !gate
                || !aux.is_empty()
                || reference
                || !self.opt.bindings.is_empty()
            {
                Ends::All
            } else if self.limits.is_empty() {
                if self.brain.statistical_only() && self.brain.stat().lm.is_some() {
                    Ends::Margin
                } else {
                    Ends::Short
                }
            } else if (self.brain.statistical_only() || self.brain.has_neural_fast_path())
                && raw == q.raw
            {
                if self.brain.stat().calibration.margin() {
                    Ends::Margin
                } else {
                    Ends::Calibrated
                }
            } else {
                Ends::All
            };
            let (actions, guidance) = self.search_with_profile(
                q,
                raw,
                aux,
                reuse && aux.is_empty(),
                reference,
                mode,
                snapshot,
            );
            surface_lead = guidance.map_or(0, |g| g.lead);
            actions
        };
        if self.brain.stat().calibration.margin() {
            brain_stat::restrict_margin(q, &mut actions, &self.brain.stat().calibration);
        }
        let stat = self.brain.stat();
        let phrase_stat = (self.brain.statistical_only()
            && q.goal == Goal::Compose
            && q.scheme.0 == 0
            && (self.limits.is_empty() || stat.calibration.margin()))
        .then_some(stat.lm.as_ref())
        .flatten()
        .map(|lm| (lm, self.lex.as_ref()));
        #[cfg(feature = "e1-export")]
        let before = trace
            .as_ref()
            .map(|_| actions.iter().map(|a| a.quality.reason).collect::<Vec<_>>());
        let plain = snapshot.is_none() && !self.opt.edits && !self.opt.fuzzy.contains(&true);
        brain_stat::admit_compositions(q, &mut actions, phrase_stat, surface_lead, plain);
        #[cfg(feature = "e1-export")]
        if let Some((trace, before)) = trace.zip(before) {
            trace.capture(&stamp, &self.limits, &actions, before, surface_lead);
        }
        let mut page = action::project_inner(stamp, actions.drain(..), &self.limits, gate);
        if !distinct.is_empty()
            && page.first_len == 5
            && !page
                .first_window()
                .iter()
                .any(|a| distinct.contains(&a.effect))
            && let Some(i) = page
                .items
                .iter()
                .position(|a| !a.alias() && distinct.contains(&a.effect))
            && let Some(j) = page
                .first_window()
                .iter()
                .rposition(|a| a.flags.pin.is_none() && !a.alias())
            && j > 0
        {
            std::sync::Arc::make_mut(&mut page.items).swap(i, j);
        }
        if !reference && page.items.len() > V1Policy::PAGE_LIMIT {
            let count = page
                .items
                .iter()
                .take_while(|a| a.flags.pin.is_some())
                .count()
                .max(V1Policy::PAGE_LIMIT);
            page.items = page.items[..count].into()
        }
        page
    }
    pub fn reference(&self, q: &Query) -> Draft {
        assert!(q.raw.len() <= 6);
        self.run(q, false, true, true)
    }
    #[cfg(test)]
    pub(crate) fn offline(&self, q: &Query, reuse: bool, gate: bool) -> Draft {
        self.run(q, reuse, false, gate)
    }
}
impl<B: Proposer> Solver for CandidateEngine<'_, B> {
    fn solve(&self, q: Query, _: &mut Scratch, reuse: Option<&mut Frontier>) -> Draft {
        let page = self.run(&q, reuse.is_some(), false, true);
        if let Some(f) = reuse {
            f.stamp = page.stamp.clone();
            f.states = self
                .cache
                .borrow()
                .as_ref()
                .and_then(|c| c.cols.last())
                .map(|r| r.iter().map(|p| p.h).collect())
                .unwrap_or_default()
        }
        page
    }
}
impl<B: Proposer> ReadingIndex for CandidateEngine<'_, B> {
    fn enumerate(&self, q: &Query, after: Option<Cursor>, work: ScanLimit) -> SlicePage {
        let stop = || SlicePage {
            items: empty(q),
            next: None,
            scanned: 0,
        };
        self.cache.take();
        if !valid(q) || work.0 == 0 {
            self.clear();
            return stop();
        }
        let Goal::Readings {
            span, ref split, ..
        } = q.goal
        else {
            return stop();
        };
        let Some(raw) = span.slice(q.raw) else {
            return stop();
        };
        let mut stamp = q.stamp.clone();
        if let Goal::Readings { after, .. } = &mut stamp.goal {
            *after = None
        }
        let mut tickets = self.tickets.borrow_mut();
        let key = (
            stamp,
            q.profile.permission_epoch,
            q.profile.index.map(|i| i.id),
        );
        if tickets.key.as_ref() != Some(&key) {
            tickets.clear();
            tickets.key = Some(key)
        }
        let resume = match after {
            None => Resume::Personal(0),
            Some(k) => match tickets.map.get(&k) {
                Some(c) => c.clone(),
                None => return stop(),
            },
        };
        let mut actions = vec![];
        let mut scanned = 0;
        let mut names = Vec::new();
        for b in &self.opt.bindings {
            if b.authorized(q)
                && b.raw == raw
                && !b.text.is_empty()
                && !names.contains(&b.text.as_str())
            {
                names.push(b.text.as_str())
            }
        }
        let mut pending = None;
        let mut installed = None;
        match resume {
            Resume::Personal(i) => {
                for &name in names.iter().skip(i).take(work.0 as usize) {
                    actions.push((name, Tier::Manual, 4));
                    scanned += 1
                }
                if i + scanned < names.len() {
                    pending = Some(Resume::Personal(i + scanned))
                } else if scanned == work.0 as usize && self.lex.base.is_some() {
                    pending = Some(Resume::Installed(None))
                }
            }
            Resume::Installed(c) => installed = c,
        }
        if pending.is_none()
            && let Some(base) = &self.lex.base
        {
            let range = span.start().byte()..span.end().byte();
            let query = if q.scheme.0 == 0 && *split == SplitConstraint::Any {
                base.query(0, range, raw.trim_end_matches('\''))
            } else {
                let mut ids = vec![];
                let mut start = span.start().byte();
                let mut ends = match split {
                    SplitConstraint::Exact(v) => v.iter().map(|x| x.byte()).collect::<Vec<_>>(),
                    _ => vec![],
                };
                if ends.last() != Some(&span.end().byte()) {
                    ends.push(span.end().byte())
                }
                for end in ends {
                    if end <= start || end > span.end().byte() {
                        return stop();
                    }
                    for s in q.raw[start..end].trim_matches('\'').split('\'') {
                        if q.scheme.0 == 0 {
                            let Some(t) = base.syllable(s) else {
                                return stop();
                            };
                            ids.push(t)
                        } else if q.scheme.0 <= 4 && s.len() % 2 == 0 {
                            for k in s.as_bytes().as_chunks::<2>().0.iter() {
                                let Some(t) = base.pair(q.scheme.0 as u8 - 1, [k[0], k[1]]) else {
                                    return stop();
                                };
                                ids.push(t)
                            }
                        } else {
                            return stop();
                        }
                    }
                    start = end;
                }
                base.by_ids(0, range, ids)
            };
            if let Ok(query) = query {
                let budget = work.0 as usize - scanned;
                let Ok(slice) = base.enumerate(
                    &query,
                    installed.as_ref(),
                    dict::ScanLimit {
                        scans: budget,
                        items: budget,
                    },
                ) else {
                    return stop();
                };
                scanned += slice.scanned;
                for (w, layer, src) in slice.items {
                    if !names.contains(&w) {
                        actions.push((
                            w,
                            if layer == 1 {
                                Tier::AuditedAlias
                            } else {
                                Tier::Direct
                            },
                            src.into(),
                        ))
                    }
                }
                pending = slice.next.map(|c| Resume::Installed(Some(c)));
            }
        }
        let mut rendered = vec![];
        let mut end = span.end().byte();
        while q.raw.as_bytes().get(end) == Some(&39) {
            end += 1
        }
        let consumed = RawRange::new(q.raw, 0, end).unwrap();
        for (w, tier, src) in actions {
            let mut ev = evidence(consumed, q.stamp.scope, tier, src, None);
            ev.typed = KeySeqId(id(raw));
            let mut a = write(w, consumed.end(), vec![ev], 0);
            a.quality.route = Route::Explicit;
            a.quality.reason = Reason::Protected;
            if span.start().byte() != 0 {
                a.effect = Effect::ChangeView(ViewOp::Expand)
            }
            rendered.push(a)
        }
        let next = pending.map(|c| tickets.insert((after, work.0), c));
        let items = FrozenPage {
            stamp: q.stamp.clone(),
            next: None,
            first_len: rendered.len().min(5),
            items: rendered.into(),
        };
        SlicePage {
            items,
            next,
            scanned: scanned as u32,
        }
    }
}
#[cfg(test)]
impl<'a, B: Proposer> CandidateEngine<'a, B> {
    pub(super) fn restore(&mut self, aliases: Vec<Word>) {
        let lex = std::sync::Arc::get_mut(&mut self.lex).unwrap();
        lex.words.extend(aliases);
        lex.sort_words();
        lex.index_initials();
        self.clear()
    }
}
#[cfg(test)]
impl<B: Proposer> CandidateEngine<'_, B> {
    pub(super) fn stat_calibration(&self) -> &brain_stat::Calibration {
        &self.brain.stat().calibration
    }
    pub(super) fn cold_check(&self, q: &Query) -> Draft {
        let saved = self.cache.take();
        self.scalar_check.set(true);
        let page = self.offline(q, false, true);
        self.scalar_check.set(false);
        self.cache.replace(saved);
        page
    }
}

#[cfg(test)]
mod diagnose;

#[cfg(test)]
mod personal_tests {
    use super::*;
    use brain_stat::StatBrain;
    use profile::{
        ConfirmContext, LanguageTag, ManualKind, ManualRecord, PrivacyState, ProfileScope,
        ProfileWriter,
    };
    use stage3::{assets, query, tiny_assets};

    #[test]
    fn profile_points_are_half_an_asset_nat() {
        let (_, mut lm) = stage3::tiny_assets(100);
        let units = u32::from_le_bytes(lm[104..108].try_into().unwrap());
        assert_eq!(units, 512);
        let brain = StatBrain::load(&lm).unwrap();
        // The fixture's quantized 笑 → 哈 edge is exactly -32 native units.
        assert_eq!(brain.score(u64::from(token('笑')), token('哈')), -32);
        let scale = brain.contract().scale;
        assert_eq!(profile_delta(&scale, 1.), i64::from(units) / 2);
        assert_eq!(profile_delta(&scale, -1.), -256);
        assert_eq!(profile_delta(&scale, 4.), 1024);
        lm[104..108].copy_from_slice(&256u32.to_le_bytes());
        assert!(StatBrain::load(&lm).is_err());
    }

    fn request<'a>(raw: &'a str, a: &'a Assets, scheme: u64) -> Query<'a> {
        let mut q = query(raw, a);
        q.grant.personal = true;
        q.stamp.grant = q.grant;
        q.scheme = SchemeId(scheme);
        q.stamp.scheme = q.scheme;
        q
    }

    fn manual(key: &str, text: &str, kind: ManualKind) -> ManualRecord {
        ManualRecord {
            canonical_key: key.into(),
            canonical_text: text.into(),
            kind,
            language: LanguageTag::Chinese,
            scope: ProfileScope::Global,
            layout: None,
            stable_order: 0,
            deletion_epoch: Epoch(0),
        }
    }

    fn snapshot(q: &mut Query, writer: &ProfileWriter) -> profile::ProfileSnapshot {
        q.stamp.profile_revision = writer.revision();
        q.stamp.deletion = writer.deletion_watermark();
        writer.project(ProfileScope::Global, q.grant, PrivacyState::Normal)
    }

    fn score(page: &FrozenPage, text: &str) -> i64 {
        page.items()
            .iter()
            .find(|a| &*a.display == text)
            .unwrap()
            .score
    }

    fn engine() -> CandidateEngine<'static, StatBrain<'static>> {
        let mut lex = Lexicon::small(&[("ni", "伱你"), ("hao", "好"), ("ma", "吗")]);
        for layout in 0..4 {
            lex.add_pair(layout, *b"ab", 3);
            lex.add_pair(layout, *b"ab", 1);
            lex.add_pair(layout, *b"c;", 2);
        }
        CandidateEngine::new(
            lex,
            StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            Default::default(),
        )
    }

    #[test]
    fn mixed_word_uses_only_authorized_canonical_adjustments() {
        let (base, lm) = tiny_assets(160);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let assets = assets();
        let mut q = request("ha'h'ge", &assets, 0);
        let mut writer = ProfileWriter::new(&q.stamp);
        let initial = score(&e.offline(&q, false, true), "哈哈蛤");
        writer
            .upsert_manual(manual(
                "ha'ha'ha",
                "哈哈蛤",
                ManualKind::Demote { strength: 1 },
            ))
            .unwrap();
        let snap = snapshot(&mut q, &writer);
        assert_eq!(
            score(&e.solve_snapshot(q.clone(), &snap, 100), "哈哈蛤"),
            initial
        );
        writer
            .upsert_manual(manual(
                "ha'ha'ge",
                "哈哈蛤",
                ManualKind::Demote { strength: 1 },
            ))
            .unwrap();
        let snap = snapshot(&mut q, &writer);
        let page = e.solve_snapshot(q.clone(), &snap, 100);
        assert!(score(&page, "哈哈蛤") < initial);
        q.grant.personal = false;
        q.stamp.grant = q.grant;
        assert_eq!(score(&e.solve_snapshot(q, &snap, 100), "哈哈蛤"), initial);
    }

    #[test]
    fn confirmed_word_reranks_exact_readings_and_obeys_revocation() {
        let e = engine();
        let a = assets();
        let q = request("nihao", &a, 0);
        let mut writer = ProfileWriter::new(&q.stamp);
        let page = e.offline(&q, false, true);
        let index = page
            .first_window()
            .iter()
            .position(|a| &*a.display == "你好")
            .unwrap();
        assert_ne!(index, 0);
        let mut session = Session::new(q.stamp.clone()).unwrap();
        session.install(page).unwrap();
        let mut dispatcher = Dispatcher::default();
        dispatcher
            .enqueue(
                &session,
                Event {
                    request: RequestId(1),
                    origin: Origin::Keyboard,
                    vk: 0,
                    scan: 0,
                    modifiers: 0,
                    repeat: 1,
                    intent: Intent::Select(session.ticket(index).unwrap()),
                },
            )
            .unwrap();
        dispatcher.next(&mut session).unwrap().unwrap();
        let receipt = session.pending().unwrap().expected().clone();
        let commit = receipt.parts[0].commit_id;
        let batch = verify(&mut session, HostResult::Applied(receipt), q.grant).unwrap();
        writer
            .apply_confirmed(batch, ConfirmContext::explicit_word("", 1, 100))
            .unwrap();
        let backup = writer.export_backup();
        assert_eq!(backup.auto_facts[0].canonical_key, "ni'hao");
        writer
            .upsert_manual(ManualRecord {
                layout: Some("other".into()),
                ..manual("ni'hao", "你好", ManualKind::Demote { strength: 8 })
            })
            .unwrap();

        for (raw, layout) in [
            ("nihao", 0),
            ("ni'hao", 0),
            ("abc;", 1),
            ("ab'c;", 2),
            ("abc;", 3),
            ("abc;", 4),
        ] {
            let mut q = request(raw, &a, layout);
            q.grant.learn = false;
            q.stamp.grant = q.grant;
            let snap = snapshot(&mut q, &writer);
            let page = e.solve_snapshot(q.clone(), &snap, 100);
            assert_eq!(&*page.first_window()[0].display, "你好", "{raw}");
            assert_eq!(score(&page, "你好") - score(&page, "伱好"), 177);
            assert_eq!(page.items()[0].quality.route, Route::Short);
        }

        let mut cut = request("nihao'ma", &a, 0);
        cut.goal = Goal::ToCut(RawPos::new(cut.raw, 5).unwrap());
        cut.stamp.goal = cut.goal.clone();
        let snap = snapshot(&mut cut, &writer);
        let page = e.solve_snapshot(cut, &snap, 100);
        assert_eq!(&*page.items()[0].display, "你好");
        assert_eq!(page.rest(0), Some("ma"));

        let mut q = q;
        let snap = snapshot(&mut q, &writer);
        for privacy in [PrivacyState::Unknown, PrivacyState::Private] {
            let denied = writer.project(ProfileScope::Global, q.grant, privacy);
            let page = e.solve_snapshot(q.clone(), &denied, 100);
            assert_eq!(score(&page, "你好"), score(&page, "伱好"));
        }
        let mut denied = q.clone();
        denied.grant.personal = false;
        denied.stamp.grant = denied.grant;
        let page = e.solve_snapshot(denied, &snap, 100);
        assert_eq!(score(&page, "你好"), score(&page, "伱好"));
        writer.revoke_commit(commit);
        let revoked = snapshot(&mut q, &writer);
        let page = e.solve_snapshot(q.clone(), &revoked, 100);
        assert_eq!(score(&page, "你好"), score(&page, "伱好"));
        let mut writer = ProfileWriter::new(&q.stamp);
        writer
            .restore_from_backup(&backup, Epoch(0), None, 100)
            .unwrap();
        let before = snapshot(&mut q, &writer);
        assert_eq!(
            &*e.solve_snapshot(q.clone(), &before, 100).items()[0].display,
            "你好"
        );
        writer.delete_word(ProfileScope::Global, "你好").unwrap();
        let deleted = snapshot(&mut q, &writer);
        let page = e.solve_snapshot(q, &deleted, 100);
        assert_eq!(score(&page, "你好"), score(&page, "伱好"));
    }

    #[test]
    fn layout_records_neither_override_nor_hide_ordinary_records() {
        let e = engine();
        let a = assets();
        let mut w = ProfileWriter::new(&request("nihao", &a, 0).stamp);
        let pin = |order| manual("ni'hao", "你好", ManualKind::Pin { order });
        w.upsert_manual(pin(7)).unwrap();
        w.upsert_manual(ManualRecord {
            layout: Some("other".into()),
            ..pin(1)
        })
        .unwrap();
        w.upsert_manual(ManualRecord {
            layout: Some("other".into()),
            ..manual("ni'hao", "不应入榜", ManualKind::Binding)
        })
        .unwrap();
        assert_eq!(w.manual_record_count(), 3);
        for (raw, scheme, enabled) in [
            ("nihao", 0, true),
            ("ni'hao", 0, true),
            ("n'ihao", 0, false),
            ("abc;", 1, true),
            ("a'bc;", 1, false),
            ("abc", 1, false),
        ] {
            let mut q = request(raw, &a, scheme);
            let snap = snapshot(&mut q, &w);
            let page = e.solve_snapshot(q, &snap, 100);
            assert_eq!(
                page.items().iter().find_map(|a| a.flags.pin),
                enabled.then_some(7),
                "{raw}"
            );
            assert!(page.items().iter().all(|a| &*a.display != "不应入榜"));
        }
    }

    #[test]
    fn compact_collisions_and_unmapped_pairs_cannot_supply_evidence() {
        let e = engine();
        let a = assets();
        let mut w = ProfileWriter::new(&request("nihao", &a, 0).stamp);
        w.upsert_manual(manual("nihao", "你好", ManualKind::Demote { strength: 8 }))
            .unwrap();
        w.upsert_manual(manual("ni'hao", "错词", ManualKind::Phrase))
            .unwrap();
        w.upsert_manual(manual("ni", "你", ManualKind::Pin { order: 1 }))
            .unwrap();
        for (raw, layout) in [("nihao", 0), ("ni'hao", 0), ("abc;", 1), ("ni", 1)] {
            let mut q = request(raw, &a, layout);
            let snap = snapshot(&mut q, &w);
            q.profile = snap.contract_view();
            assert_eq!(
                e.solve_snapshot(q.clone(), &snap, 100),
                e.offline(&q, false, true),
                "{raw}"
            );
        }
    }

    #[test]
    fn skipped_hits_preserve_surface_lead_and_entire_page() {
        let (base, lm) = tiny_assets(100);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let a = assets();
        let mut q = request("hahaha", &a, 0);
        let mut w = ProfileWriter::new(&q.stamp);
        w.upsert_manual(manual("ha'ha'ha", "无依据", ManualKind::Phrase))
            .unwrap();
        w.upsert_manual(manual(
            "hahaha",
            "哈哈蛤",
            ManualKind::Demote { strength: 8 },
        ))
        .unwrap();
        w.upsert_manual(manual("ha'ha'ha", "哈蛤哈", ManualKind::Phrase))
            .unwrap();
        let snap = snapshot(&mut q, &w);
        q.profile = snap.contract_view();
        let (_, base) = e.search_ranked(&q, q.raw, "", false, false, Ends::Margin);
        let base = base.unwrap();
        assert!(base.lead > 0);
        let (_, actual) = e.search_with_profile(
            &q,
            q.raw,
            "",
            false,
            false,
            Ends::Margin,
            Some((&snap, 100)),
        );
        assert_eq!(actual.unwrap().lead, base.lead);
        assert_eq!(
            e.solve_snapshot(q.clone(), &snap, 100),
            e.offline(&q, false, true)
        );
        w.upsert_manual(manual(
            "ha'ha'ha",
            "哈哈蛤",
            ManualKind::Demote { strength: 8 },
        ))
        .unwrap();
        let next = snapshot(&mut q, &w);
        let (_, changed) = e.search_with_profile(
            &q,
            q.raw,
            "",
            false,
            false,
            Ends::Margin,
            Some((&next, 100)),
        );
        assert_eq!(changed.unwrap().lead, 1024 - base.lead);
    }

    #[test]
    fn margin_demotions_recover_fourth_long_end_before_prefix_support() {
        let (_, lm) = tiny_assets(100);
        let lex = Lexicon::small(&[("ha", "丁丙乙甲"), ("ba", "笑"), ("ma", "哈")]);
        let e = CandidateEngine::new(lex, StatBrain::load(&lm).unwrap(), Default::default());
        let a = assets();
        let mut q = request("habama", &a, 0);
        let mut w = ProfileWriter::new(&q.stamp);
        let raw = q.raw;
        let (before, _) = e.search_ranked(&q, raw, "", false, false, Ends::Margin);
        assert!(before.iter().any(|a| &*a.display == "乙笑哈"));
        assert!(!before.iter().any(|a| &*a.display == "甲笑哈"));
        for text in ["丁笑哈", "丙笑哈", "乙笑哈"] {
            w.upsert_manual(manual("ha'ba'ma", text, ManualKind::Demote { strength: 8 }))
                .unwrap();
        }
        let snap = snapshot(&mut q, &w);
        q.profile = snap.contract_view();
        let (after, _) =
            e.search_with_profile(&q, raw, "", false, false, Ends::Margin, Some((&snap, 100)));
        let best = after
            .iter()
            .filter(|a| a.rest(raw) == Some(""))
            .max_by_key(|a| a.score)
            .unwrap();
        assert_eq!(&*best.display, "甲笑哈");
        let prefix = |rows: &[Action], text: &str| {
            rows.iter()
                .filter(|a| &*a.display == text && a.rest(raw) == Some("ma"))
                .map(|a| a.score)
                .max()
                .unwrap()
        };
        assert_eq!(
            prefix(&before, "丁笑") - prefix(&after, "丁笑"),
            V1Policy::PREFIX_PROTECTION
        );
        assert_eq!(
            prefix(&after, "甲笑") - prefix(&before, "甲笑"),
            V1Policy::PREFIX_PROTECTION
        );
        let page = e.solve_snapshot(q, &snap, 100);
        assert!(page.items().iter().all(|a| visible(&a.display) <= 2));
    }
}

#[cfg(test)]
mod recall_tests {
    use super::*;
    use brain_stat::StatBrain;

    #[test]
    fn a_neutral_initial_can_fill_the_column_without_conditional_hits() {
        let (_, lm) = stage3::tiny_assets(160);
        // Every unigram is tied; this history has no LM successors.
        let chars: String = (0x4e00..0x4e50).filter_map(char::from_u32).collect();
        let e = CandidateEngine::new(
            Lexicon::small(&[("ha", &chars), ("ge", "个")]),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let assets = stage3::assets();
        let beam = e.contract().limits.states as usize;
        let last = chars.chars().nth(beam - 1).unwrap();
        let mut with_history = stage3::query("h", &assets);
        with_history.context.left = "笑";
        assert_eq!(
            e.offline(&with_history, false, true).items().len(),
            ArcEdge::CHARACTER_HEAD
        );
        for raw in ["h", "hg", "hge", "hg", "h", "hg"] {
            let q = stage3::query(raw, &assets);
            let page = e.offline(&q, true, true);
            assert_eq!(page, e.cold_check(&q), "{raw}");
            let expected = if raw.len() == 1 {
                last.to_string()
            } else {
                format!("{last}个")
            };
            let a = page
                .items()
                .iter()
                .find(|a| *a.display == expected && a.rest(raw) == Some(""))
                .unwrap();
            assert!(!a.flags.automatic && !a.flags.exact);
            assert!(a.learn.iter().all(|l| *l == LearnPolicy::None));
        }
    }

    #[test]
    fn repeated_mixed_walks_leave_room_for_the_next_distinct_continuation() {
        let (base, lm) = stage3::tiny_assets(160);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let assets = stage3::assets();
        let q = stage3::query("hhha", &assets);
        let p = e.brain.prepare(&q, &mut EncodeCache(vec![]));
        let g = e.graph(&q, &p, q.raw, false, 0);
        let root = Path {
            han_len: Some(0),
            ..Default::default()
        };
        let extend = |parent: &Path, pos: usize, c: char| {
            let edge = g[pos + 1]
                .iter()
                .find(|a| a.start == pos && a.source == 1 && a.text.starts_with(c))
                .unwrap();
            e.extend(&q, &p, parent, edge, "").unwrap()
        };
        let first = extend(&root, 0, '哈');
        let parent = extend(&first, 1, '哈');
        let beam = e.contract().limits.states as usize;
        let mut parents = vec![parent; beam - 1];
        parents.push(extend(&first, 1, '蛤'));
        let cols = vec![vec![root], vec![first], parents];
        let edges: Vec<_> = g[3]
            .iter()
            .filter(|a| a.start == 2 && a.source == 1)
            .cloned()
            .collect();
        let fast = e
            .statistical_column(&q, &p, &cols, &edges, Ends::All, &mut None)
            .unwrap();
        let slow = e.prune(&q, e.column(&q, &p, &cols, &edges, "", false));
        for row in [&fast, &slow] {
            assert_eq!(
                row.iter()
                    .map(|path| path.text.as_str())
                    .collect::<Vec<_>>(),
                ["哈哈哈", "哈蛤哈", "哈哈蛤", "哈蛤蛤"]
            );
        }
        // Same text, different final reading: the conflict automaton can
        // distinguish them on the next key. Keep both, plus exact evidence.
        let path = fast.last().unwrap();
        let mut other = path.clone();
        e.lex
            .base
            .as_ref()
            .unwrap()
            .advance(&mut other.conflict, '蛤', 2);
        let mut exact = path.clone();
        exact.approx = false;
        assert_eq!(e.prune(&q, vec![path.clone(), other, exact]).len(), 3);
    }

    #[test]
    fn prune_keeps_pin_path_dominated_by_a_kept_path() {
        let (base, lm) = stage3::tiny_assets(160);
        let e = CandidateEngine::new(
            Lexicon::load(&base).unwrap(),
            StatBrain::load(&lm).unwrap(),
            Default::default(),
        );
        let assets = stage3::assets();
        let q = stage3::query("hhha", &assets);
        assert!(e.merge_continuations(&q));
        let kept = Path {
            text: "哈哈哈".to_owned(),
            han_len: Some(3),
            approx: true,
            source: 0,
            ..Default::default()
        };
        let mut pinned = kept.clone();
        pinned.pin = Some(7);
        let pruned = e.prune(&q, vec![kept, pinned]);
        assert_eq!(pruned.len(), 2);
        assert!(pruned.iter().any(|p| p.pin.is_some()));
    }
}

#[cfg(test)]
mod tickets_tests {
    use super::*;

    #[test]
    fn tickets_are_bounded_and_replay_same_cursor() {
        let mut t = Tickets::default();
        let first = t.insert((None, 128), Resume::Personal(0));
        assert_eq!(t.insert((None, 128), Resume::Personal(99)), first);
        assert_eq!(t.map.len(), 1);
        let mut last = first;
        for i in 1..=(TICKETS_MAX_ENTRIES + 16) {
            last = t.insert((Some(Cursor(i as u64)), 128), Resume::Personal(i));
        }
        assert_eq!(t.map.len(), TICKETS_MAX_ENTRIES);
        assert_eq!(t.steps.len(), TICKETS_MAX_ENTRIES);
        assert_eq!(t.order.len(), t.map.len());
        assert!(!t.map.contains_key(&first));
        assert!(t.map.contains_key(&last));
        assert!(t.steps.values().all(|k| t.map.contains_key(k)));
    }

    #[test]
    fn tickets_clear_releases_excess_capacity() {
        let mut t = Tickets::default();
        for i in 0..(TICKETS_SHRINK_THRESHOLD * 4) {
            t.insert((Some(Cursor(i as u64)), 128), Resume::Personal(i));
        }
        assert!(t.map.capacity() > TICKETS_SHRINK_THRESHOLD);
        t.clear();
        assert!(t.map.is_empty() && t.steps.is_empty() && t.order.is_empty());
        assert!(t.map.capacity() <= TICKETS_SHRINK_THRESHOLD);
        assert!(t.steps.capacity() <= TICKETS_SHRINK_THRESHOLD);
        assert!(t.order.capacity() <= TICKETS_SHRINK_THRESHOLD);
    }
}
