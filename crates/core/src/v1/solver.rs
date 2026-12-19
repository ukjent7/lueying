use super::{
    brain_stat::{Proposer, initial, token},
    channel::*,
    incremental::{Snapshot, reusable},
    *,
};
use lueying_dict::v1 as dict;
use std::{cell::RefCell, cmp::Reverse, collections::HashMap};

#[derive(Clone, Default)]
struct Path {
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
    cost: i32,
    kind: ChannelKind,
    source: u64,
    pin: Option<u32>,
}
impl ArcEdge {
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
    lex: Lexicon<'a>,
    brain: B,
    opt: Settings,
    limits: Vec<Threshold>,
    cache: RefCell<Option<Cached>>,
    tickets: RefCell<Tickets>,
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
    Action {
        effect: Effect::Write {
            cut,
            out: text.into(),
        },
        display: text.into(),
        canonical: Some(text.into()),
        learn: vec![LearnPolicy::None; ev.len()],
        evidence: ev,
        flags: Flags::default(),
        quality: missing(),
        score,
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
        let limits = brain.stat().calibration.thresholds();
        Self {
            lex,
            brain,
            opt,
            limits,
            cache: Default::default(),
            tickets: Default::default(),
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
    fn graph(&self, q: &Query, p: &Prepared, raw: &str, exhaustive: bool) -> Vec<Vec<ArcEdge>> {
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
                    for &c in self.lex.chars.get(&a.syl).into_iter().flatten() {
                        groups.entry(a.cost).or_default().push((c, a));
                    }
                }
                let mut groups: Vec<_> = groups.into_iter().collect();
                groups.sort_by_key(|r| r.0);
                for (cost, mut row) in groups {
                    row.sort_by_key(|&(c, a)| {
                        (Reverse(self.brain.stat().score(0, token(c))), c, a.syl)
                    });
                    for (c, a) in row
                        .into_iter()
                        .take(if exhaustive { usize::MAX } else { 512 })
                    {
                        g[j].push(ArcEdge {
                            start: i,
                            end: j,
                            text: c.to_string(),
                            ids: vec![a.syl],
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
                    let first = words.partition_point(|r| r.0 < k);
                    if !words.get(first).is_some_and(|r| r.0.starts_with(&k)) {
                        continue;
                    }
                    let mut budgets = [0; 2];
                    for (_, w, src, _) in words[first..].iter().take_while(|r| r.0 == k) {
                        let budget = &mut budgets[(*src == 2) as usize];
                        if !exhaustive && *budget >= 64 {
                            continue;
                        }
                        *budget += 1;
                        g[j].push(ArcEdge {
                            start: i,
                            end: j,
                            text: w.to_string(),
                            ids: k.clone(),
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
                                let first = self.lex.words.partition_point(|r| r.0 < k);
                                for (_, w, _, _) in self.lex.words[first..]
                                    .iter()
                                    .take_while(|r| r.0 == k)
                                    .take(16)
                                {
                                    g[j].push(ArcEdge {
                                        start: i,
                                        end: j,
                                        text: w.to_string(),
                                        ids: k.clone(),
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
        for (i, c) in e.text.chars().enumerate() {
            if let (Some(base), Some(&t)) = (&self.lex.base, e.ids.get(i)) {
                path.alias |= base.advance(&mut path.conflict, c, t)
            } else {
                path.conflict = Default::default()
            }
            if let Some(code) = self.opt.codes.get(&c) {
                path.aux = aux_step(path.aux, aux, code)
            }
            if e.source == 3 && i > 0 {
                continue;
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
            for delta in [d.channel, d.local, d.learned, d.personal] {
                path.g = path.g.checked_add(i64::from(delta))?
            }
        }
        if path.alias {
            ev.tier = Tier::AuditedAlias
        }
        ev.may_auto_commit = !path.alias && !path.approx && e.source <= 2;
        path.english |= e.source == 3;
        path.pin = e.pin;
        path.source = if path.ev.is_empty() { e.source } else { 0 };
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
        let length = match visible(&path.text) {
            0..=4 => 0,
            5..=8 => 1,
            _ => 2,
        };
        let bucket = BucketId(
            path.source * 1024
                + length
                + 4 * (!complete as u64)
                + 8 * (path.approx as u64)
                + 16 * (path.edited as u64)
                + 32 * (path.alias as u64)
                + 64 * (q.grant.context as u64)
                + 128 * (path.english as u64)
                + 256 * (more as u64),
        );
        let mut f = Finish {
            terminal: 0,
            estimate: None,
            reason: Reason::Missing,
        };
        self.brain.finish_batch(
            p,
            &[Terminal {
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
    fn column(
        &self,
        q: &Query,
        p: &Prepared,
        cols: &[Column],
        edges: &[ArcEdge],
        aux: &str,
    ) -> Column {
        let mut row = vec![];
        let mut counts = HashMap::new();
        let mut work = [0u32; 2];
        let mut successors = HashMap::new();
        for e in edges {
            let count = counts.entry((e.start, e.cost, e.source)).or_insert(0);
            *count += 1;
            for parent in &cols[e.start] {
                if e.source == 1 && *count > 16 {
                    let t = token(e.text.chars().next().unwrap());
                    let Some(lm) = &self.brain.stat().lm else {
                        continue;
                    };
                    let bits = successors.entry(parent.h).or_insert_with(|| {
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
                visible(&path.text).min(3),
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
        let g = self.graph(q, &p, raw, reference);
        let n = raw.len();
        let mut continuation = vec![false; n + 1];
        continuation[n] = true;
        for j in (1..=n).rev() {
            if continuation[j] {
                if raw.as_bytes()[j - 1] == b'\'' {
                    continuation[j - 1] = true
                }
                for e in &g[j] {
                    if e.cost == 0 {
                        continuation[e.start] = true
                    }
                }
            }
        }
        let key = Snapshot::new(q);
        let mut cols = vec![vec![Path {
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
                let row = if raw.as_bytes()[j - 1] == b'\'' {
                    if j == 1 { vec![] } else { cols[j - 1].clone() }
                } else {
                    self.column(q, &p, &cols, &g[j], aux)
                };
                cols.push(if j == n { row } else { self.prune(row) })
            }
        }
        let mut actions = vec![];
        for j in 1..=n {
            if raw[j..].starts_with('\'') || (!aux.is_empty() && j != n) {
                continue;
            }
            for path in &cols[j] {
                if path.aux != aux.len() {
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
                let a = self.finish(q, &p, path, cut, continuation[j]);
                actions.push(a)
            }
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
    fn run(&self, q: &Query, reuse: bool, reference: bool, gate: bool) -> Draft {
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
                self.search(q, raw, "", false, reference)
            } else {
                vec![]
            };
            let mut independent = self.search(q, &raw[..cut], "", false, reference);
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
            self.search(q, raw, aux, reuse && aux.is_empty(), reference)
        };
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
        if !reference && page.items.len() > 128 {
            let count = page
                .items
                .iter()
                .take_while(|a| a.flags.pin.is_some())
                .count()
                .max(128);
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
    pub(super) fn restore(&mut self, aliases: Vec<(Vec<u16>, &'a str, u8, u16)>) {
        self.lex.words.extend(aliases);
        self.lex
            .words
            .sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.3.cmp(&a.3)).then(a.1.cmp(b.1)));
        self.clear()
    }
}
#[cfg(test)]
impl<B: Proposer> CandidateEngine<'_, B> {
    pub(super) fn cold_check(&self, q: &Query) -> Draft {
        let saved = self.cache.take();
        let page = self.offline(q, false, true);
        self.cache.replace(saved);
        page
    }
}
