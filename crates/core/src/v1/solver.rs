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
    let length = match width {
        0..=4 => 0,
        5..=8 => 1,
        _ => 2,
    };
    BucketId(
        source * 1024
            + length
            + 4 * (!complete as u64)
            + 8 * (approx as u64)
            + 16 * (edited as u64)
            + 32 * (alias as u64)
            + 64 * (q.grant.context as u64)
            + 128 * (english as u64)
            + 256 * (more as u64),
    )
}

const PAGE_LIMIT: usize = 128;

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
    hint: i32,
    conflict: dict::ConflictState,
    alias: bool,
    edited: bool,
    approx: bool,
    aux: usize,
    source: u64,
    pin: Option<u32>,
    english: bool,
}
#[derive(Clone)]
struct ArcEdge {
    start: usize,
    end: usize,
    text: String,
    ids: Vec<u16>,
    prior: Option<u16>,
    cost: i32,
    kind: ChannelKind,
    source: u64,
    pin: Option<u32>,
}
impl ArcEdge {
    // PYD4 stores 255 * ln(freq) / ln(max_freq). In clean LYM units
    // (512/nat) the historical unigram log prior is ~36*q - 10800.
    // Shrink a backed-off word toward that prior once, never add both
    // likelihoods or penalize stronger contextual evidence.
    fn lexical_gain(&self, local: i64) -> i64 {
        self.prior
            .map_or(0, |q| (36 * i64::from(q) - 10800 - local).max(0) / 2)
    }

    // Bound phrase proposals separately from character successors.
    fn parent_limit(&self) -> usize {
        if self.source == 2 && self.kind == ChannelKind::Abbreviation {
            4
        } else {
            usize::MAX
        }
    }
    fn span(&self, raw: &str) -> RawRange {
        RawRange::new(raw, self.start, self.end).unwrap()
    }
}
type Column = Vec<Path>;
struct Cached {
    key: Snapshot,
    raw: String,
    cols: Vec<Column>,
}
#[derive(Clone, PartialEq, Eq)]
enum Resume {
    Personal(usize),
    Installed(Option<dict::Cursor>),
}
#[derive(Default)]
struct Tickets {
    key: Option<InputStamp>,
    seq: u64,
    map: HashMap<Cursor, Resume>,
}
pub struct CandidateEngine<'a, B> {
    lex: std::sync::Arc<Lexicon<'a>>,
    brain: std::sync::Arc<B>,
    opt: Settings,
    limits: Vec<Threshold>,
    cache: RefCell<Option<Cached>>,
    tickets: RefCell<Tickets>,
    #[cfg(test)]
    pub(super) scalar_check: std::cell::Cell<bool>,
    #[cfg(test)]
    pub(crate) reused: std::cell::Cell<usize>,
}
fn blank() -> Next {
    Next {
        state: StateRef(0),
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
fn support_prefixes(q: &Query, actions: &mut [Action]) {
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
            || !text.starts_with(&*a.display)
            || text == a.display
            || a.rest(q.raw) == Some("")
        {
            continue;
        }
        if visible(&a.display) == 2 {
            a.score = a.score.max((a.score + 2048).min(limit));
        }
    }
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
        let limits = brain.stat().calibration.thresholds();
        Self {
            lex: lex.into(),
            brain: brain.into(),
            opt,
            limits,
            cache: Default::default(),
            tickets: Default::default(),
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
            cache: Default::default(),
            tickets: Default::default(),
            #[cfg(test)]
            scalar_check: Default::default(),
            #[cfg(test)]
            reused: Default::default(),
        }
    }
    pub fn clear(&self) {
        self.cache.replace(None);
        let mut t = self.tickets.borrow_mut();
        t.map.clear();
        t.key = None;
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
        if self.scalar_check.get() {
            return false;
        }
        true
    }
    fn graph(
        &self,
        q: &Query,
        p: &Prepared,
        raw: &str,
        exhaustive: bool,
        sealed: usize,
    ) -> Vec<Vec<ArcEdge>> {
        let n = raw.len();
        let mut g = vec![vec![]; n + 1];
        let mut exact = vec![vec![]; n + 1];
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
            for j in i + 1..=n.min(i + 8) {
                let s = &raw[i..j];
                if !s.bytes().all(|b| b.is_ascii_lowercase() || b == b';') {
                    break;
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
                    for (c, a) in row
                        .into_iter()
                        .take(if exhaustive { usize::MAX } else { 512 })
                    {
                        g[j].push(ArcEdge {
                            start: i,
                            end: j,
                            text: c.to_string(),
                            ids: vec![a.syl],
                            prior: None,
                            cost,
                            kind: a.kind,
                            source: 1,
                            pin: None,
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
                let mut proposals = vec![];
                self.brain
                    .propose(p, RawRange::new(raw, i, j).unwrap(), &mut proposals);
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
                    text: name.into(),
                    ids: vec![],
                    prior: None,
                    cost: if full { 0 } else { 1300 },
                    kind: if full {
                        ChannelKind::Exact
                    } else {
                        ChannelKind::Completion
                    },
                    source: 3,
                    pin: None,
                });
            }
        }
        // Intersect exact syllable walks with the sorted installed key prefix ranges.
        for i in 0..n {
            // Visit earlier endpoints first so future keys cannot spend a
            // prefix's traversal allowance before it has been sealed.
            let mut stack = std::collections::BinaryHeap::from([Reverse((i, Vec::new()))]);
            let mut visits = 0;
            while let Some(Reverse((at, key))) = stack.pop() {
                visits += 1;
                if !exhaustive && visits > 256 {
                    break;
                }
                for &(j, t) in &exact[at] {
                    let mut k = key.clone();
                    k.push(t);
                    let words = &self.lex.words;
                    let packed = padded(&k);
                    let first = words.partition_point(|r| r.0 < packed);
                    if !words.get(first).is_some_and(|r| r.0.starts_with(&k)) {
                        continue;
                    }
                    let mut budgets = [0; 2];
                    for (_, w, src, prior) in words[first..].iter().take_while(|r| r.0 == packed) {
                        let budget = &mut budgets[(*src == 2) as usize];
                        if !exhaustive && *budget >= 64 {
                            continue;
                        }
                        *budget += 1;
                        g[j].push(ArcEdge {
                            start: i,
                            end: j,
                            text: self.lex.surface(*w).to_string(),
                            ids: k.clone(),
                            prior: (*src != 2).then_some(*prior),
                            cost: 0,
                            kind: ChannelKind::Exact,
                            source: if *src == 2 { 5 } else { 2 },
                            pin: None,
                        })
                    }
                    let next = j + raw[j..].bytes().take_while(|&b| b == b'\'').count();
                    if next < n && k.len() < 8 {
                        stack.push(Reverse((next, k)))
                    }
                }
            }
        }
        // Intersect a run of initials directly with whole readings. Never
        // enumerate the Cartesian product of possible syllables. Charge the
        // same channel cost as the corresponding character-by-character walk.
        if q.scheme.0 == 0 && self.lex.base.is_some() {
            for j in sealed + 1..=n {
                for len in 2..=j.min(8) {
                    let start = j - len;
                    let letters = &raw.as_bytes()[start..j];
                    if !letters.iter().all(u8::is_ascii_lowercase) {
                        break;
                    }
                    let limit = if exhaustive { usize::MAX } else { 16 };
                    for ((key, w, _, prior), cost) in self.lex.abbreviated(letters).take(limit) {
                        g[j].push(ArcEdge {
                            start,
                            end: j,
                            text: self.lex.surface(*w).into(),
                            ids: key[..len].to_vec(),
                            prior: Some(*prior),
                            cost,
                            kind: ChannelKind::Abbreviation,
                            source: 2,
                            pin: None,
                        });
                    }
                }
            }
        }
        // Swap the two keys straddling a syllable boundary in one indivisible edge.
        if options.edits && q.scheme.0 == 0 {
            if let Some(base) = &self.lex.base {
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
                                let packed = padded(&k);
                                let first = self.lex.words.partition_point(|r| r.0 < packed);
                                for (_, w, _, _) in self.lex.words[first..]
                                    .iter()
                                    .take_while(|r| r.0 == packed)
                                    .take(16)
                                {
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: self.lex.surface(*w).to_string(),
                                        ids: k.clone(),
                                        prior: None,
                                        cost: 1900,
                                        kind: ChannelKind::Correction,
                                        source: 2,
                                        pin: None,
                                    })
                                }
                            }
                            b.swap(split - 1, split);
                        }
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
                    text: b.text.clone(),
                    ids: vec![],
                    prior: None,
                    cost: 0,
                    kind: ChannelKind::Exact,
                    source: 4,
                    pin: b.pin,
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
        let span = e.span(q.raw);
        let mut ev = evidence(
            span,
            q.stamp.scope,
            if e.source == 4 {
                Tier::Manual
            } else {
                Tier::Regular
            },
            e.source,
            (!e.ids.is_empty()).then(|| {
                ReadingSeqId(
                    e.ids
                        .iter()
                        .fold(0u64, |h, &s| h.wrapping_mul(521) + s as u64),
                )
            }),
        );
        ev.typed = KeySeqId(id(span.slice(q.raw)?));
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
            let edge = Edge {
                span,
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
                    edge,
                }],
                std::slice::from_mut(&mut next),
            );
            path.h = next.state;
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
    ) -> Option<Column> {
        let terminal = mode != Ends::All;
        let lm = self.brain.stat().lm.as_ref()?;
        if !self.brain.statistical_only()
            || !self.opt.codes.is_empty()
            || edges.iter().any(|e| {
                !matches!(e.source, 1 | 2 | 5)
                    || e.kind == ChannelKind::Correction
                    || e.text.chars().count() != e.ids.len()
                    || !e.text.chars().all(plain_han)
            })
        {
            return None;
        }
        let mut groups: Vec<Vec<_>> = vec![vec![]; cols.len()];
        let mut counts = HashMap::new();
        for (i, e) in edges.iter().enumerate() {
            let count = counts.entry((e.start, e.cost, e.source)).or_insert(0);
            *count += 1;
            groups[e.start].push((
                i,
                e.source == 1 && *count > 16,
                token(e.text.chars().next()?),
            ));
        }
        // When long approximate writes have no support, only score those
        // that could duplicate an exact write. Hash the concatenation, not
        // the segmentation. Collisions only cause extra work. Include even
        // conditional edges here so this filter is a strict superset.
        fn fingerprint(seed: u16, text: &str) -> u16 {
            text.bytes()
                .fold(seed, |h, b| h.wrapping_mul(131).wrapping_add(b as u16))
        }
        let exact_only =
            mode == Ends::Calibrated && !self.limits.iter().any(|t| t.bucket.0 & 8 != 0);
        let mut possible = vec![false; if exact_only { 65536 } else { 0 }];
        if exact_only {
            for e in edges.iter().filter(|e| e.cost <= 0) {
                for parent in cols[e.start].iter().filter(|p| !p.approx) {
                    possible[fingerprint(fingerprint(0, &parent.text), &e.text) as usize] = true;
                }
            }
        }
        let mut ranks = vec![];
        // One backing buffer for canonical tie breaks and exact effect
        // equality. No per-terminal string or evidence allocation.
        let mut texts = String::new();
        let mut ends = vec![];
        let mut work = 0;
        let bounded = edges.iter().map(|e| cols[e.start].len()).sum::<usize>()
            <= self.brain.contract().limits.edges as usize;
        // Stamp each token with its parent to avoid clearing the table per history.
        let mut scores = vec![(0u32, 0i32); 65536];
        let mut generation = 0;
        let limits = self.brain.contract().limits;
        for (start, group) in groups.iter().enumerate().filter(|(_, g)| !g.is_empty()) {
            let limit = group
                .iter()
                .map(|&(i, _, _)| edges[i].parent_limit())
                .max()?;
            for (j, parent) in cols[start].iter().take(limit).enumerate() {
                let n = parent.han_len?;
                if bounded && mode == Ends::Short && n >= 2 {
                    continue;
                }
                let seed = if exact_only {
                    fingerprint(0, &parent.text)
                } else {
                    0
                };
                generation += 1;
                let back =
                    lm.conditional_scores(parent.h.0, |t, v| scores[t as usize] = (generation, v));
                for &(i, conditional, t) in group {
                    let (stamp, value) = scores[t as usize];
                    if conditional && stamp != generation {
                        continue;
                    }
                    let e = &edges[i];
                    if j >= e.parent_limit() {
                        continue;
                    }
                    work += 1;
                    if work > limits.edges {
                        return None;
                    }
                    if mode == Ends::Short && n + e.ids.len() > 2 {
                        continue;
                    }
                    if exact_only
                        && (parent.approx || e.cost > 0)
                        && n + e.ids.len() > 2
                        && !possible[fingerprint(seed, &e.text) as usize]
                    {
                        continue;
                    }
                    let local = if stamp == generation {
                        value
                    } else {
                        lm.score(0, t) + back
                    };
                    let mut local = i64::from(brain_stat::StatBrain::scalar_score(t, local));
                    let mut history = parent.h.0;
                    let mut conflict = parent.conflict.clone();
                    let mut alias = parent.alias || e.source == 5;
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
                    let score = parent.g + local + e.lexical_gain(local) - i64::from(e.cost);
                    if terminal {
                        let first = parent.ev.first().map_or(e.source, |ev| ev.source.0);
                        let width = n + e.ids.len();
                        let approx = parent.approx || e.cost > 0;
                        let pass = width <= 2
                            || mode != Ends::Margin && {
                                let id = bucket(
                                    q,
                                    width,
                                    if n == 0 { e.source } else { 0 },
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
                    let source = if n == 0 { e.source } else { 0 };
                    ranks.push((
                        alias,
                        Reverse(score),
                        parent.approx || e.cost > 0,
                        i,
                        j,
                        source,
                        (n + e.ids.len()).min(3),
                    ));
                }
            }
        }
        if terminal {
            // Only complete effects compete here. Prefix reservations use other cuts.
            // Keep a full page per queue, including every competing explanation
            // of a retained effect so projection still detects ambiguous learning.
            if mode == Ends::Margin {
                // Two linear scans find the two best distinct regular effects.
                // Keep *all* their explanations (including losing aliases) so
                // ambiguity, learning and the winning evidence stay unchanged.
                let best = |except: Option<&str>| {
                    ends.iter()
                        .filter(|(rank, range, _, _)| {
                            !rank.0 && Some(&texts[range.clone()]) != except
                        })
                        .min_by_key(|(rank, range, _, _)| (*rank, &texts[range.clone()]))
                        .map(|(_, range, _, _)| &texts[range.clone()])
                };
                let winner = best(None);
                let runner = best(winner);
                ends.retain(|(_, range, _, short)| {
                    *short || [winner, runner].contains(&Some(&texts[range.clone()]))
                });
            }
            ends.sort_unstable_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| texts[a.1.clone()].cmp(&texts[b.1.clone()]))
                    .then_with(|| a.2.cmp(&b.2))
            });
            let mut seen = HashMap::with_capacity(ends.len());
            let mut counts = [0; 2];
            let mut kept = vec![];
            let mut competitors = 0;
            for ((alias, _, _), range, (_, i, j), pass) in ends {
                // Record a losing gate decision too: a weaker explanation
                // may not rescue this effect. Keep all duplicates of winners.
                let take = *seen.entry(&texts[range]).or_insert_with(|| {
                    let count = &mut counts[alias as usize];
                    // Two distinct non-alias winners suffice to measure the
                    // score gap. Keep short effects independently of that gap.
                    let compete = mode == Ends::Margin && !alias && competitors < 2;
                    competitors += usize::from(compete);
                    let take = pass && *count < PAGE_LIMIT;
                    *count += usize::from(take);
                    compete || take
                });
                if !take {
                    continue;
                }
                let e = &edges[i];
                kept.push(self.extend(q, p, &cols[e.start][j], e, "")?);
            }
            return Some(kept);
        }
        // Protection is independent of the ordinary beam. Only sort the
        // beam and class winners, preserving the full scalar tie order.
        let beam = limits.states as usize;
        if ranks.len() > beam && !ranks.iter().any(|r| r.0) {
            ranks.select_nth_unstable(beam);
            let mut protected = [None; 48];
            for &rank in &ranks[beam..] {
                let key = (rank.2 as usize * 6 + rank.5 as usize) * 4 + rank.6;
                let best = &mut protected[key];
                if best.is_none_or(|old| rank < old) {
                    *best = Some(rank);
                }
            }
            ranks.truncate(beam);
            ranks.extend(protected.into_iter().flatten());
        }
        ranks.sort_unstable();
        let mut seen = std::collections::HashSet::new();
        let mut counts = [0; 2];
        let mut kept = vec![];
        for (alias, _, approx, i, j, source, width) in ranks {
            let n = &mut counts[alias as usize];
            if seen.insert((alias, approx, source, width)) || *n < limits.states {
                *n += 1;
                let e = &edges[i];
                kept.push(self.extend(q, p, &cols[e.start][j], e, "")?);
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
        let mut row = vec![];
        let mut counts = HashMap::new();
        let mut work = [0u32; 2];
        let mut successors: Vec<Vec<Option<Vec<u64>>>> = (0..cols.len()).map(|_| vec![]).collect();
        // Skipping rejected terminals must never free edge budget for a later path.
        let short_end = short_end
            && edges.iter().map(|e| cols[e.start].len()).sum::<usize>()
                <= self.brain.contract().limits.edges as usize;
        for e in edges {
            let count = counts.entry((e.start, e.cost, e.source)).or_insert(0);
            *count += 1;
            let parents = &cols[e.start];
            let masks = &mut successors[e.start];
            if masks.is_empty() {
                masks.resize_with(parents.len(), || None);
            }
            let han = e.text.chars().all(plain_han);
            let width = e.text.chars().count();
            for (parent, mask) in parents.iter().take(e.parent_limit()).zip(masks) {
                if short_end && han && parent.han_len.is_some_and(|v| v + width > 2) {
                    continue;
                }
                if e.source == 1 && *count > 16 {
                    let t = token(e.text.chars().next().unwrap());
                    let Some(lm) = &self.brain.stat().lm else {
                        continue;
                    };
                    let bits = mask.get_or_insert_with(|| {
                        let mut bits = vec![0u64; 1024];
                        lm.successors(parent.h.0, |v| bits[v as usize / 64] |= 1 << (v % 64));
                        bits
                    });
                    if bits[t as usize / 64] & (1 << (t % 64)) == 0 {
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
    fn prune(&self, mut row: Column) -> Column {
        row.sort_by_key(|a| (a.alias, Reverse(a.g + a.hint as i64), a.approx));
        let mut kept = vec![];
        let mut count = [0, 0];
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
            if protected.insert(class)
                || path.pin.is_some()
                || *n < self.brain.contract().limits.states
            {
                *n += 1;
                kept.push(path)
            }
        }
        kept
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
        let p = if raw.len() < q.raw.len() && matches!(q.goal, Goal::ToCut(_)) {
            let mut sub = q.clone();
            sub.raw = raw;
            sub.cursor = RawPos::new(raw, q.cursor.byte().min(raw.len())).unwrap();
            sub.stamp.raw = raw.into();
            sub.stamp.cursor = sub.cursor.byte();
            self.brain.prepare(&sub, &mut EncodeCache(vec![]))
        } else {
            self.brain.prepare(q, &mut EncodeCache(vec![]))
        };
        let n = raw.len();
        let key = Snapshot::new(q);
        let mut cols = vec![vec![Path {
            han_len: Some(0),
            h: initial(&p),
            ..Default::default()
        }]];
        if reuse
            && let Some(old) = self.cache.take()
            && old.key == key
        {
            let safe = reusable(&old.raw, raw, self.brain.contract().dependency)
                .min(old.raw.len().saturating_sub(1))
                .min(n.saturating_sub(1));
            cols = old.cols;
            cols.truncate(safe + 1);
            #[cfg(test)]
            self.reused.set(self.reused.get() + safe);
        }
        let g = self.graph(q, &p, raw, reference, cols.len() - 1);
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
        const SUFFIX_STEP: i64 = 4096;
        const SUFFIX_SKIP: i64 = SUFFIX_STEP + 1450;
        let mut suffix = vec![i64::MAX; n + 1];
        suffix[n] = 0;
        for j in (1..=n).rev() {
            if raw.as_bytes()[j - 1] == b'\'' {
                suffix[j - 1] = suffix[j];
                continuation[j - 1] = continuation[j];
            } else {
                suffix[j - 1] = suffix[j - 1].min(suffix[j].saturating_add(SUFFIX_SKIP));
            }
            for e in &g[j] {
                // An abbreviation word represents the same sequence of
                // one-key arcs. Those are available even on sealed columns.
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
                if self.fast_paths()
                    && (j < n || mode != Ends::All)
                    && raw.as_bytes()[j - 1] != b'\''
                    && aux.is_empty()
                    && let Some(row) = self.statistical_column(
                        q,
                        &p,
                        &cols,
                        &g[j],
                        if j == n { mode } else { Ends::All },
                    )
                {
                    cols.push(row);
                    continue;
                }
                let row = if raw.as_bytes()[j - 1] == b'\'' {
                    if j == 1 { vec![] } else { cols[j - 1].clone() }
                } else {
                    self.column(q, &p, &cols, &g[j], aux, mode == Ends::Short && j == n)
                };
                cols.push(if j == n { row } else { self.prune(row) })
            }
        }
        // If no prefix bucket exists, no explanation of a long Han
        // prefix can pass. Keep the open paths intact for later keys.
        let short_prefix = matches!(mode, Ends::Short | Ends::Margin)
            || mode == Ends::Calibrated && !self.limits.iter().any(|t| t.bucket.0 & 4 != 0);
        let mut actions = vec![];
        for j in 1..=n {
            if raw[j..].starts_with('\'') || (!aux.is_empty() && j != n) {
                continue;
            }
            for path in &cols[j] {
                if ((mode == Ends::Short || j < n && short_prefix)
                    && path.han_len.is_some_and(|v| v > 2))
                    || path.aux != aux.len()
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
                actions.push(a)
            }
        }
        if q.goal == Goal::Compose
            && !matches!(mode, Ends::Short | Ends::Calibrated)
            && self.brain.statistical_only()
            && self.brain.stat().lm.is_some()
        {
            support_prefixes(q, &mut actions);
        }
        if reuse {
            cols.pop();
            self.cache.replace(Some(Cached {
                key,
                raw: raw.to_string(),
                cols,
            }));
        }
        actions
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
            self.clear();
            return self.run(&q, false, false, true);
        }
        self.run_inner(&q, true, false, true, Some((snap, now)))
    }
    fn personal(
        &self,
        q: &Query,
        snap: &profile::ProfileSnapshot,
        now: u64,
        actions: &mut Vec<Action>,
    ) {
        use profile::{AutoFactKind, ManualKind, ProfileView as _};
        if q.scheme.0 != 0 || q.raw.contains('`') {
            return;
        }
        let end = match q.goal {
            Goal::Compose => q.raw.len(),
            Goal::ToCut(k) => k.byte(),
            _ => return,
        };
        let Some(raw) = q.raw.get(..end) else { return };
        let mut seen = std::collections::HashSet::new();
        let mut prepared = None;
        for key in snap.exact_keys(raw) {
            let manual = snap.lookup_manual(&key);
            // Layout-specific records need their own verified key transducer.
            if manual.iter().any(|m| m.layout.is_some()) {
                continue;
            }
            for m in &manual {
                if matches!(m.kind, ManualKind::Demote { .. })
                    && seen.insert((m.canonical_text.clone(), false))
                {
                    let delta = snap
                        .score_candidate(&key, &m.canonical_text, now)
                        .demotion_penalty;
                    for a in actions.iter_mut().filter(|a| {
                        a.cut().is_some_and(|c| c.byte() == end)
                            && a.display.as_ref() == m.canonical_text
                    }) {
                        a.score += (256. * delta).round() as i64;
                    }
                }
            }
            for hit in snap.exact_hits(&key, now) {
                let text = hit.canonical_text;
                let explicit = hit.score.pin_order.is_some() || hit.score.manual_binding;
                let english = text.is_ascii() && text.eq_ignore_ascii_case(raw);
                if hit.auto_kind == Some(AutoFactKind::Alias) && !explicit {
                    continue;
                }
                let mut ids = Vec::new();
                if !explicit && !english {
                    let mut chars = text.chars();
                    if !key.split('\'').all(|s| {
                        let Some(c) = chars.next() else { return false };
                        let Some(sound) = self.lex.spell.get(s).and_then(|row| {
                            row.iter().find(|x| {
                                x.cost == 0
                                    && self.lex.chars.get(&x.syl).is_some_and(|cs| cs.contains(&c))
                            })
                        }) else {
                            return false;
                        };
                        ids.push(sound.syl);
                        true
                    }) || chars.next().is_some()
                    {
                        continue;
                    }
                }
                if !seen.insert((text.clone(), true)) && !explicit {
                    continue;
                }
                let p =
                    prepared.get_or_insert_with(|| self.brain.prepare(q, &mut EncodeCache(vec![])));
                let edge = ArcEdge {
                    start: 0,
                    end,
                    text,
                    ids,
                    prior: None,
                    cost: 0,
                    kind: ChannelKind::Exact,
                    source: if explicit {
                        4
                    } else if english {
                        3
                    } else {
                        2
                    },
                    pin: hit.score.pin_order,
                };
                let parent = Path {
                    h: initial(p),
                    ..Default::default()
                };
                if let Some(mut path) = self.extend(q, p, &parent, &edge, "") {
                    // Personal phrases have their own calibration bucket. Only an
                    // exact pin/binding carries Tier::Manual and bypasses the gate.
                    path.source = 4;
                    path.g += (hit.score.net_score * 256.).round() as i64;
                    let mut a = self.finish(q, p, &path, end, end == q.raw.len());
                    a.flags.automatic = false;
                    a.learn.fill(LearnPolicy::None);
                    if explicit {
                        actions.retain(|old| old.effect != a.effect);
                    }
                    actions.push(a);
                }
            }
        }
    }
    fn run(&self, q: &Query, reuse: bool, reference: bool, gate: bool) -> Draft {
        self.run_inner(q, reuse, reference, gate, None)
    }
    fn run_inner(
        &self,
        q: &Query,
        reuse: bool,
        reference: bool,
        gate: bool,
        snapshot: Option<(&profile::ProfileSnapshot, u64)>,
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
                .items;
        }
        {
            let mut tickets = self.tickets.borrow_mut();
            tickets.map.clear();
            tickets.key = None;
        }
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
            let mut independent = self.search(q, &raw[..cut], "", false, reference, Ends::All);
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
            // Personal hits and demotions can change winners after search.
            // Use the full calibrated pool whenever they can participate.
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
            } else if self.brain.statistical_only()
                && raw == q.raw
                && snapshot.is_none_or(|(snap, _)| snap.exact_keys(raw).is_empty())
            {
                if self.brain.stat().calibration.margin() {
                    Ends::Margin
                } else {
                    Ends::Calibrated
                }
            } else {
                Ends::All
            };
            self.search(q, raw, aux, reuse && aux.is_empty(), reference, mode)
        };
        if let Some((snap, now)) = snapshot {
            self.personal(q, snap, now, &mut actions)
        }
        if self.brain.statistical_only() && self.brain.stat().calibration.margin() {
            brain_stat::restrict_margin(q, &mut actions, &self.brain.stat().calibration);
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
        if !reference && page.items.len() > PAGE_LIMIT {
            let count = page
                .items
                .iter()
                .take_while(|a| a.flags.pin.is_some())
                .count()
                .max(PAGE_LIMIT);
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
        if tickets.key.as_ref() != Some(&stamp) {
            tickets.map.clear();
            tickets.key = Some(stamp)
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
                            for k in s.as_bytes().chunks_exact(2) {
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
        let next = pending.map(|c| {
            if let Some((&k, _)) = tickets.map.iter().find(|(_, v)| **v == c) {
                return k;
            }
            tickets.seq = tickets.seq.checked_add(1).unwrap();
            let k = Cursor(tickets.seq);
            tickets.map.insert(k, c);
            k
        });
        let items = FrozenPage {
            stamp: q.stamp.clone(),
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
        lex.words
            .sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.3.cmp(&a.3)).then(a.1.cmp(&b.1)));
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
