use super::*;
use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
};

const MAX_WORD: usize = 8;
type PostingKey = (usize, u16);
#[derive(Clone, Debug, PartialEq, Eq)]
enum Input {
    Any(std::sync::Arc<str>),
    Exact(std::sync::Arc<[u16]>),
}
// Sorted by surface row, split into 64K blocks. Store each second reading
// once, independent of how many readings the initial character has.
#[derive(Default)]
struct SecondIndex {
    by_id: Vec<Vec<RowBlock>>,
    ends: [usize; MAX_WORD + 1],
}
struct RowBlock {
    number: usize,
    offsets: Vec<u16>,
}
impl SecondIndex {
    fn push(&mut self, id: u16, row: usize) {
        let number = row >> 16;
        let blocks = &mut self.by_id[id as usize];
        if blocks.last().is_none_or(|b| b.number != number) {
            blocks.push(RowBlock {
                number,
                offsets: vec![],
            });
        }
        let offsets = &mut blocks.last_mut().unwrap().offsets;
        if offsets.last() != Some(&(row as u16)) {
            offsets.push(row as u16);
        }
    }
    fn seek(&self, id: u16, row: usize) -> usize {
        let blocks = &self.by_id[id as usize];
        let number = row >> 16;
        let i = blocks.partition_point(|b| b.number < number);
        let Some(block) = blocks.get(i) else {
            return usize::MAX;
        };
        if block.number == number {
            let j = block.offsets.partition_point(|&o| o < (row as u16));
            if let Some(&offset) = block.offsets.get(j) {
                return (number << 16) + offset as usize;
            }
            return blocks
                .get(i + 1)
                .map_or(usize::MAX, |b| (b.number << 16) + b.offsets[0] as usize);
        }
        (block.number << 16) + block.offsets[0] as usize
    }
}
pub struct ReadingIndex<'a> {
    s: Sections<'a>,
    generation: [u8; 16],
    syllables: HashMap<&'a str, u16>,
    transitions: HashMap<(u16, u8), (u16, u16)>,
    forward: HashMap<char, Vec<u16>>,
    inverse: HashMap<u16, Vec<char>>,
    primary: Vec<u16>,
    explicit: std::collections::HashMap<usize, (&'a [u8], usize)>,
    aliases: Vec<(u16, u16)>,
    seconds: SecondIndex,
    postings: HashMap<PostingKey, Vec<Range<usize>>>,
    segments: HashMap<(usize, char), Range<usize>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    generation: [u8; 16],
    snapshot: u64,
    span: Range<usize>,
    input: Input,
    layer: u8,
    row: usize,
    // Progress within the union of second-syllable lists for this length.
    probe: usize,
    nearest: usize,
    // Only revisit layers and row intervals that actually had later hits.
    bounds: [Range<usize>; 3],
}
pub struct Query {
    start: Cursor,
    edges: Vec<Vec<(u16, usize)>>,
    lists: Vec<PostingKey>,
    seconds: [Vec<u16>; MAX_WORD + 1],
}
pub struct ScanLimit {
    /// One step per second-list seek or surface classification.
    pub scans: usize,
    pub items: usize,
}
#[derive(PartialEq, Eq, Debug)]
pub struct Page<'a> {
    /// Surface, evidence layer (0 exact, 1 conflict alias, 2 other), source mask (1 PYD4, 2 colloquial, 4 full).
    pub items: Vec<(&'a str, u8, u8)>,
    pub scanned: usize,
    /// Only `None` means exhausted. A scan can yield zero items.
    pub next: Option<Cursor>,
}
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ConflictState {
    previous: Option<(char, u16)>,
}
fn scalar(b: &[u8], i: usize) -> Result<char> {
    char::from_u32(u(b, i) as u32).ok_or("scalar")
}
impl<'a> ReadingIndex<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let s = Sections::parse(b, true)?;
        let mut m = Self {
            s,
            generation: b[24..40].try_into().unwrap(),
            syllables: HashMap::new(),
            transitions: HashMap::new(),
            forward: HashMap::new(),
            inverse: HashMap::new(),
            primary: vec![0; 65536],
            explicit: Default::default(),
            aliases: vec![],
            seconds: SecondIndex::default(),
            postings: HashMap::new(),
            segments: HashMap::new(),
        };
        let d = m.s.0;
        let n = d[2].len() / 4;
        require(
            n >= 2 && d[9].len() == n - 1 && u(d[2], 0) == 0 && u(d[2], 4 * n - 4) == d[1].len(),
        )?;
        require(d[7] == include_bytes!("../../../../extensions/shuangpin/layouts.json"))?;
        for (i, v) in d[4].as_chunks::<8>().0.iter().enumerate() {
            let name = std::str::from_utf8(v)
                .map_err(|_| "syllable")?
                .trim_end_matches('\0');
            require(
                i < 65535
                    && !name.is_empty()
                    && name.bytes().all(|c| c.is_ascii_lowercase())
                    && m.syllables.insert(name, i as u16 + 1).is_none(),
            )?;
        }
        for (i, v) in d[14].as_chunks::<8>().0.iter().enumerate() {
            let (parent, label, next, id) = (h(v, 0), h(v, 2), h(v, 4), h(v, 6));
            require(
                next as usize == i + 1
                    && parent < next
                    && (97..=122).contains(&label)
                    && id as usize <= m.syllables.len()
                    && m.transitions
                        .insert((parent, label as u8), (next, id))
                        .is_none(),
            )?;
        }
        require(
            m.syllables
                .iter()
                .all(|(name, &id)| m.raw_syllable(name) == Some(id))
                && m.transitions.values().filter(|(_, v)| *v != 0).count() == m.syllables.len(),
        )?;
        m.init_seconds();
        let valid = |x: u16| x != 0 && x as usize <= m.syllables.len();
        let mut chars = BTreeSet::new();
        for v in d[3].as_chunks::<8>().0.iter() {
            let c = scalar(v, 0)?;
            require(chars.insert(c) && u(v, 4) == u16::try_from(c as u32).unwrap_or(3) as usize)?;
        }
        let mut seen = BTreeSet::new();
        for v in d[5].as_chunks::<8>().0.iter() {
            let c = scalar(v, 0)?;
            let k = h(v, 4);
            require(
                chars.contains(&c)
                    && valid(k)
                    && (1..=3).contains(&h(v, 6))
                    && seen.insert((c, k, h(v, 6))),
            )?;
            if h(v, 6) & 2 != 0 {
                if let Some(slot) = m.primary.get_mut(c as usize)
                    && *slot == 0
                {
                    *slot = k;
                }
                m.forward.entry(c).or_default().push(k);
            }
        }
        for v in d[6].as_chunks::<8>().0.iter() {
            let c = scalar(v, 0)?;
            let k = h(v, 4);
            require(seen.remove(&(c, k, h(v, 6))))?;
            if h(v, 6) & 2 != 0 {
                m.inverse.entry(k).or_default().push(c);
            }
        }
        require(seen.is_empty())?;
        let mut pairs = BTreeSet::new();
        for v in d[13].as_chunks::<6>().0.iter() {
            require(
                v[0] < 4
                    && v[1] == 0
                    && valid(h(v, 2))
                    && v[4].is_ascii_lowercase()
                    && (v[5].is_ascii_lowercase() || v[5] == b';')
                    && pairs.insert((v[0], v[4], v[5])),
            )?;
        }
        for v in d[12].as_chunks::<16>().0.iter() {
            for off in [0, 8] {
                require(
                    chars.contains(&scalar(v, off)?) && valid(h(v, off + 4)) && h(v, off + 6) == 0,
                )?;
            }
        }
        let mut stream = d[8];
        let mut end = 0;
        let mut exceptions = vec![];
        let mut prev = (0, "");
        for v in d[10].as_chunks::<16>().0.iter() {
            let len = u(v, 0);
            let first = scalar(v, 4)?;
            let r = u(v, 8)..u(v, 12);
            require(
                (1..=MAX_WORD).contains(&len)
                    && r.start == end
                    && r.end < n
                    && !r.is_empty()
                    && m.segments.insert((len, first), r.clone()).is_none(),
            )?;
            end = r.end;
            m.seconds.ends[len] = end;
            for i in r {
                let a = u(d[2], 4 * i);
                let z = u(d[2], 4 * i + 4);
                let w = std::str::from_utf8(d[1].get(a..z).ok_or("offset")?).map_err(|_| "utf8")?;
                require(
                    w.starts_with(first)
                        && w.chars().count() == len
                        && (len, w) > prev
                        && w.chars().all(|c| chars.contains(&c)),
                )?;
                prev = (len, w);
                if let Some(c) = w.chars().nth(1) {
                    for &id in m.forward.get(&c).into_iter().flatten() {
                        m.seconds.push(m.normalized(id), i);
                    }
                }
                if d[9][i] != 255 {
                    require(w.chars().all(|c| m.first(c) != 0))?;
                    continue;
                }
                require(stream.len() >= 2)?;
                let count = h(stream, 0) as usize;
                let stride = 2 + 2 * len;
                stream = &stream[2..];
                let (records, rest) = stream.split_at_checked(count * stride).ok_or("key count")?;
                stream = rest;
                m.explicit.insert(i, (records, stride));
                let mut outside = false;
                for k in records.chunks_exact(stride) {
                    require((1..=2).contains(&k[0]))?;
                    for (j, c) in w.chars().enumerate() {
                        let t = h(k, 2 + 2 * j);
                        require(valid(t))?;
                        outside |= !m.has(c, t);
                    }
                }
                if outside {
                    if len > 1 {
                        for k in records.chunks_exact(stride) {
                            m.seconds.push(m.normalized(h(k, 4)), i);
                        }
                    }
                    exceptions.push(i)
                }
            }
        }
        require(
            stream.is_empty()
                && end == n - 1
                && exceptions
                    .into_iter()
                    .eq(d[11].as_chunks::<4>().0.iter().map(|v| u(v, 0))),
        )?;
        for block in m.seconds.by_id.iter_mut().flatten() {
            block.offsets.shrink_to_fit();
        }
        m.index_segments();
        Ok(m)
    }
    pub fn len(&self) -> usize {
        self.s.0[2].len() / 4 - 1
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn word(&self, i: usize) -> Option<&'a str> {
        if i >= self.len() {
            return None;
        }
        let d = &self.s.0;
        std::str::from_utf8(&d[1][u(d[2], 4 * i)..u(d[2], 4 * i + 4)]).ok()
    }
    /// Surface evidence only. Membership says nothing about the legality
    /// or evidence tier of a particular reading.
    pub fn contains_surface(&self, text: &str) -> bool {
        let Some(first) = text.chars().next() else {
            return false;
        };
        let Some(range) = self.segments.get(&(text.chars().count(), first)) else {
            return false;
        };
        // Parsing validated UTF-8, offsets and strict (length, text) order.
        let d = &self.s.0;
        let bytes = |i| &d[1][u(d[2], 4 * i)..u(d[2], 4 * i + 4)];
        let mut lo = range.start;
        let mut hi = range.end;
        while lo < hi {
            let mid = (lo + hi) / 2;
            match bytes(mid).cmp(text.as_bytes()) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }
    fn first(&self, c: char) -> u16 {
        self.primary.get(c as usize).copied().unwrap_or_else(|| {
            self.forward
                .get(&c)
                .and_then(|v| v.first())
                .copied()
                .unwrap_or(0)
        })
    }
    fn keys(&self, i: usize) -> std::slice::ChunksExact<'a, u8> {
        let (bytes, stride) = self.explicit[&i];
        bytes.chunks_exact(stride)
    }
    fn has(&self, c: char, id: u16) -> bool {
        self.first(c) == id || self.forward.get(&c).is_some_and(|a| a.contains(&id))
    }
    pub fn syllable(&self, s: &str) -> Option<u16> {
        self.raw_syllable(s).or_else(|| {
            self.raw_syllable(match s {
                "lue" => "lve",
                "nue" => "nve",
                "lve" => "lue",
                "nve" => "nue",
                _ => return None,
            })
        })
    }
    fn raw_syllable(&self, s: &str) -> Option<u16> {
        let mut state = (0, 0);
        for c in s.bytes() {
            state = *self.transitions.get(&(state.0, c))?;
        }
        (state.1 != 0).then_some(state.1)
    }
    pub fn pair(&self, layout: u8, keys: [u8; 2]) -> Option<u16> {
        self.s.0[13]
            .as_chunks::<6>()
            .0
            .iter()
            .find(|v| v[0] == layout && v[4..] == keys)
            .map(|v| h(v, 2))
    }
    #[inline]
    pub fn may_conflict(&self, state: &ConflictState) -> bool {
        let Some((pc, pid)) = state.previous else {
            return false;
        };
        let pu = pc as u32 as usize;
        self.s.0[12]
            .as_chunks::<16>()
            .0
            .iter()
            .any(|v| u(v, 0) == pu && h(v, 4) == pid)
    }
    #[inline]
    pub fn advance(&self, state: &mut ConflictState, c: char, id: u16) -> bool {
        let Some((pc, pid)) = state.previous.replace((c, id)) else {
            return false;
        };
        let pu = pc as u32 as usize;
        let cu = c as u32 as usize;
        self.s.0[12]
            .as_chunks::<16>()
            .0
            .iter()
            .any(|v| u(v, 0) == pu && h(v, 4) == pid && u(v, 8) == cu && h(v, 12) == id)
    }
    // Keep raw asset IDs for generation checks and audits. Both spellings
    // may have their own IDs, including in explicit keys and layout pairs.
    fn normalized(&self, id: u16) -> u16 {
        self.aliases
            .iter()
            .find(|&&(a, _)| a == id)
            .map_or(id, |&(_, b)| b)
    }
    fn init_seconds(&mut self) {
        for (a, b) in [("lue", "lve"), ("nue", "nve")] {
            if let (Some(&x), Some(&y)) = (self.syllables.get(a), self.syllables.get(b)) {
                self.aliases.push((x, y));
            }
        }

        self.seconds
            .by_id
            .resize_with(self.syllables.len() + 1, Vec::new);
    }
    fn index_segments(&mut self) {
        for (&(len, first), range) in &self.segments {
            for &id in self.forward.get(&first).into_iter().flatten() {
                let key = (len, self.normalized(id));
                self.postings.entry(key).or_default().push(range.clone());
            }
        }
        // A direct reading may be absent from the first character's full
        // table. No per-query sweep of the exception section.
        for row in self.s.0[11].as_chunks::<4>().0.iter() {
            let i = u(row, 0);
            let w = self.word(i).unwrap();
            for k in self.keys(i) {
                let id = h(k, 2);
                if !self.has(w.chars().next().unwrap(), id) {
                    let key = (w.chars().count(), self.normalized(id));
                    self.postings.entry(key).or_default().push(i..i + 1);
                }
            }
        }
        for ranges in self.postings.values_mut() {
            ranges.sort_unstable_by_key(|r| (r.start, r.end));
            let mut end = 0;
            ranges.retain(|r| {
                if r.end <= end {
                    return false;
                }
                end = r.end;
                true
            });
        }
    }
    /// Build a DAG of all viable cuts. Apostrophes force boundaries. Each
    /// suffix mask records possible lengths, saturating above the LYB1 limit.
    pub fn query(&self, snapshot: u64, span: Range<usize>, raw: &str) -> Result<Query> {
        require(!span.is_empty() && raw.is_ascii() && !raw.is_empty() && !raw.ends_with('\''))?;
        let n = raw.len();
        let mut masks = vec![0u16; n + 1];
        masks[n] = 1;
        let mut edges = if n <= MAX_WORD * 9 {
            vec![vec![]; n]
        } else {
            vec![]
        };
        for i in (0..n).rev() {
            for j in i + 1..=n.min(i + 8) {
                if raw.as_bytes()[j - 1] == b'\'' {
                    break;
                }
                let end = j + usize::from(raw.as_bytes().get(j) == Some(&b'\''));
                if masks[end] == 0 {
                    continue;
                }
                if let Some(id) = self.syllable(&raw[i..j]) {
                    const OVERFLOW: u16 = 1 << (MAX_WORD + 1);
                    masks[i] |= ((masks[end] & (OVERFLOW - 1)) << 1) | (masks[end] & OVERFLOW);
                    if !edges.is_empty() {
                        edges[i].push((self.normalized(id), end));
                    }
                }
            }
        }
        if masks[0] == 0 {
            return Err("split");
        }
        Ok(self.plan(snapshot, span, Input::Any(raw.into()), edges, &masks))
    }
    pub fn by_ids(&self, snapshot: u64, span: Range<usize>, split: Vec<u16>) -> Result<Query> {
        require(
            !span.is_empty()
                && !split.is_empty()
                && split
                    .iter()
                    .all(|&v| v > 0 && v as usize <= self.syllables.len()),
        )?;
        let n = split.len();
        let mut edges = vec![];
        let mut masks = [0; MAX_WORD + 1];
        if n <= MAX_WORD {
            for (i, &id) in split.iter().enumerate() {
                edges.push(vec![(self.normalized(id), i + 1)]);
                masks[i + 1] = 1 << (n - i - 1);
            }
        }
        Ok(self.plan(snapshot, span, Input::Exact(split.into()), edges, &masks))
    }
    fn plan(
        &self,
        snapshot: u64,
        span: Range<usize>,
        input: Input,
        edges: Vec<Vec<(u16, usize)>>,
        masks: &[u16],
    ) -> Query {
        let mut lists = vec![];
        let mut seconds: [Vec<u16>; MAX_WORD + 1] = Default::default();
        for &(id, end) in edges.first().into_iter().flatten() {
            for (len, seconds_len) in seconds.iter_mut().enumerate().skip(1) {
                if masks[end] & (1 << (len - 1)) != 0 && self.postings.contains_key(&(len, id)) {
                    lists.push((len, id));
                    if len > 1 {
                        for &(second, z) in &edges[end] {
                            if masks[z] & (1 << (len - 2)) != 0 && !seconds_len.contains(&second) {
                                seconds_len.push(second);
                            }
                        }
                    }
                }
            }
        }
        Query {
            start: Cursor {
                generation: self.generation,
                snapshot,
                span,
                input,
                layer: 0,
                row: 0,
                probe: 0,
                nearest: usize::MAX,
                bounds: [0..self.len(), 0..0, 0..0],
            },
            edges,
            lists,
            seconds,
        }
    }
    // Absolute row watermark merges overlapping lists for polyphonic initials.
    fn next_range(&self, q: &Query, row: usize) -> Option<(usize, Range<usize>)> {
        q.lists
            .iter()
            .filter_map(|key| {
                let ranges = self.postings.get(key)?;
                let r = ranges.get(ranges.partition_point(|r| r.end <= row))?;
                Some((key.0, row.max(r.start)..r.end))
            })
            .min_by_key(|(_, r)| r.start)
    }
    fn direct(&self, i: usize, split: &[u16]) -> u8 {
        if self.s.0[9][i] != 255 {
            return u8::from(
                self.word(i)
                    .unwrap()
                    .chars()
                    .map(|c| self.first(c))
                    .eq(split.iter().copied()),
            );
        }
        self.keys(i)
            .filter(|k| {
                k.len() == 2 + 2 * split.len()
                    && split.iter().enumerate().all(|(j, &x)| h(k, 2 + j * 2) == x)
            })
            .fold(0, |mask, k| mask | k[0])
    }
    // Emit a surface once, at its strongest layer, combining source masks
    // only among matches in that layer.
    fn classify(&self, i: usize, q: &Query) -> Option<(u8, u8)> {
        let w = self.word(i)?;
        let mut best = None;
        let record = |best: &mut Option<(u8, u8)>, layer: u8, src: u8| match best {
            Some((old, mask)) if *old == layer => *mask |= src,
            Some((old, _)) if *old < layer => (),
            _ => *best = Some((layer, src)),
        };
        // Direct keys have a unique walk: aliases consume the same bytes.
        let mut direct = |key: Option<&[u8]>| {
            let mut pos = 0;
            let mut state = ConflictState::default();
            let mut conflict = false;
            let mut full = true;
            for (j, c) in w.chars().enumerate() {
                let id = key.map_or_else(|| self.first(c), |k| h(k, 2 + 2 * j));
                let t = self.normalized(id);
                let Some(&(_, end)) = q
                    .edges
                    .get(pos)
                    .into_iter()
                    .flatten()
                    .find(|&&(x, _)| x == t)
                else {
                    return;
                };
                pos = end;
                full &= self.supports(c, t);
                conflict |= self.advance(&mut state, c, t);
            }
            if pos == q.edges.len() {
                record(
                    &mut best,
                    u8::from(conflict),
                    key.map_or(1, |k| k[0]) | if full { 4 } else { 0 },
                );
            }
        };
        if self.s.0[9][i] == 255 {
            for key in self.keys(i) {
                direct(Some(key));
            }
        } else {
            direct(None);
        }
        if matches!(best, Some((0, _))) {
            return best;
        }
        // Full-table paths with the same end, last ID and conflict flag
        // have identical futures. Merge them at each character.
        let mut paths = vec![(0, None, false)];
        let mut next = vec![];
        for c in w.chars() {
            next.clear();
            for &(pos, previous, conflict) in &paths {
                let Some(edges) = q.edges.get(pos) else {
                    continue;
                };
                for &(t, end) in edges {
                    if self.supports(c, t) {
                        let hit = conflict || self.advance(&mut ConflictState { previous }, c, t);
                        let path = (end, Some((c, t)), hit);
                        if !next.contains(&path) {
                            next.push(path);
                        }
                    }
                }
            }
            if next.is_empty() {
                return best;
            }
            std::mem::swap(&mut paths, &mut next);
        }
        for (end, _, conflict) in paths {
            if end == q.edges.len() {
                record(&mut best, if conflict { 1 } else { 2 }, 4);
            }
        }
        best
    }
    fn supports(&self, c: char, t: u16) -> bool {
        self.forward
            .get(&c)
            .is_some_and(|ids| ids.iter().any(|&id| self.normalized(id) == t))
    }
    pub fn enumerate(
        &self,
        q: &Query,
        after: Option<&Cursor>,
        limit: ScanLimit,
    ) -> Result<Page<'a>> {
        require(limit.scans > 0 && limit.items > 0)?;
        let mut c = after.unwrap_or(&q.start).clone();
        if self.generation != q.start.generation
            || c.generation != self.generation
            || c.snapshot != q.start.snapshot
            || c.span != q.start.span
            || c.input != q.start.input
        {
            return Err("Stale");
        }
        let mut items = vec![];
        let mut scanned = 0;
        loop {
            let bound = &c.bounds[c.layer as usize];
            if c.row >= bound.end {
                if c.layer == 2 {
                    return Ok(Page {
                        items,
                        scanned,
                        next: None,
                    });
                }
                c.layer += 1;
                c.probe = 0;
                c.nearest = usize::MAX;
                c.row = c.bounds[c.layer as usize].start;
                continue;
            }
            let Some((len, r)) = self.next_range(q, c.row) else {
                c.row = bound.end;
                continue;
            };
            let i = r.start;
            if i >= bound.end {
                c.row = bound.end;
                continue;
            }
            if scanned == limit.scans || items.len() == limit.items {
                return Ok(Page {
                    items,
                    scanned,
                    next: Some(c),
                });
            }
            scanned += 1;
            let ids = &q.seconds[len];
            // The first hit in each deferred layer has already passed this filter.
            let known_hit = c.layer > 0 && i == bound.start;
            if !known_hit && c.probe < ids.len() {
                // A single binary seek, including when the entire interval
                // misses. The cursor can stop between two alternative cuts.
                c.nearest = c.nearest.min(self.seconds.seek(ids[c.probe], i));
                c.probe += 1;
                if c.nearest == i {
                    c.probe = ids.len();
                } else if c.probe == ids.len() {
                    // All lists agree that every intervening row can be skipped,
                    // even across first-character segments of this length.
                    c.row = c.nearest.min(self.seconds.ends[len]);
                    if c.row >= r.end {
                        c.probe = 0;
                        c.nearest = usize::MAX;
                    }
                }
                continue;
            }
            if let Some((layer, src)) = self.classify(i, q) {
                if layer == c.layer {
                    items.push((self.word(i).unwrap(), layer, src));
                } else if c.layer == 0 {
                    let later = &mut c.bounds[layer as usize];
                    if later.end == 0 {
                        later.start = i;
                    }
                    later.end = i + 1;
                }
            }
            c.row = i + 1;
            c.probe = 0;
            c.nearest = usize::MAX;
        }
    }
}

impl ReadingIndex<'_> {
    /// Validate the forward/inverse membership invariant without rescanning
    /// a segment for each of millions of possible combinations.
    pub fn audit(&self, facts: &str) -> Result<(usize, usize)> {
        let mut i = 0;
        let mut old = 0;
        let mut last = "";
        let mut record = 0;
        for line in facts.lines().skip(1) {
            let mut fields = line.split('\t');
            let word = fields.next().ok_or("word")?;
            if last != word {
                if i > 0 {
                    require(record == self.readings(i - 1).count())?;
                }
                record = 0;
                last = word;
                i += 1;
            }
            require(self.word(i - 1) == Some(word))?;
            let key = fields.nth(2).ok_or("key")?;
            let src = fields.nth(3).ok_or("source")?;
            let split = key
                .split('\'')
                .map(|v| self.raw_syllable(v).ok_or("syllable"))
                .collect::<Result<Vec<_>>>()?;
            if src == "readings.tsv" {
                let c = word.chars().next().ok_or("char")?;
                require(self.has(c, split[0]) && self.inverse[&split[0]].contains(&c))?;
            } else {
                let flag = if src == "main.pyd4" {
                    old += 1;
                    1
                } else {
                    2
                };
                let prior = fields
                    .nth(2)
                    .ok_or("prior")?
                    .parse::<u16>()
                    .map_err(|_| "prior")?;
                require(self.direct(i - 1, &split) & flag != 0)?;
                require(self.readings(i - 1).nth(record) == Some((split, flag, prior)))?;
                record += 1;
            }
        }
        require(i == self.len() && (i == 0 || record == self.readings(i - 1).count()))?;
        // Each Cartesian product is disjoint by surface. Subtract precisely
        // those inherited keys already represented by the full columns.
        let mut extra = 0usize;
        for i in 0..self.len() {
            let w = self.word(i).ok_or("surface")?;
            let count = w
                .chars()
                .try_fold(1usize, |n, c| n.checked_mul(self.forward.get(&c)?.len()))
                .ok_or("full")?;
            let covered = if self.s.0[9][i] != 255 {
                1
            } else {
                self.keys(i)
                    .filter(|k| {
                        k[0] == 1
                            && w.chars()
                                .enumerate()
                                .all(|(j, c)| self.has(c, h(k, 2 + 2 * j)))
                    })
                    .count()
            };
            extra = extra
                .checked_add(count.checked_sub(covered).ok_or("keys")?)
                .ok_or("extra")?;
        }
        Ok((old, extra))
    }
}

impl<'a> ReadingIndex<'a> {
    pub fn token_table(&self) -> &'a [u8] {
        self.s.0[3]
    }
    pub fn syllables(&self) -> impl Iterator<Item = (&'a str, u16)> + '_ {
        self.syllables.iter().map(|(&s, &id)| (s, id))
    }
    pub fn regular(&self) -> impl Iterator<Item = (char, u16)> + '_ {
        self.s.0[5]
            .as_chunks::<8>()
            .0
            .iter()
            .filter(|r| h(*r, 6) & 1 != 0)
            .map(|r| (scalar(r, 0).unwrap(), h(r, 4)))
    }
    pub fn pairs(&self) -> impl Iterator<Item = (u8, [u8; 2], u16)> + '_ {
        self.s.0[13]
            .as_chunks::<6>()
            .0
            .iter()
            .map(|r| (r[0], [r[4], r[5]], h(r, 2)))
    }
    /// Installed whole readings, source mask and historical prior.
    pub fn readings(&self, i: usize) -> impl Iterator<Item = (Vec<u16>, u8, u16)> + '_ {
        let prior = self.s.0[9].get(i).copied();
        let implicit = prior.filter(|&v| v != 255).map(|v| {
            (
                self.word(i)
                    .unwrap()
                    .chars()
                    .map(|c| self.first(c))
                    .collect(),
                1,
                v as u16,
            )
        });
        implicit.into_iter().chain(
            (prior == Some(255))
                .then(|| self.keys(i))
                .into_iter()
                .flatten()
                .map(|k| {
                    (
                        k[2..].as_chunks::<2>().0.iter().map(|v| h(v, 0)).collect(),
                        k[0],
                        k[1] as u16,
                    )
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare(m: &mut ReadingIndex<'_>) {
        m.postings.clear();
        m.aliases.clear();
        m.seconds = SecondIndex::default();
        m.init_seconds();
        for i in 0..m.len() {
            let w = m.word(i).unwrap();
            m.seconds.ends[w.chars().count()] = i + 1;
            if let Some(c) = w.chars().nth(1) {
                for &id in m.forward.get(&c).into_iter().flatten() {
                    m.seconds.push(m.normalized(id), i);
                }
                for (key, _, _) in m.readings(i).collect::<Vec<_>>() {
                    m.seconds.push(m.normalized(key[1]), i);
                }
            }
        }
        m.index_segments();
    }
    fn tiny() -> ReadingIndex<'static> {
        // One word, no direct keys. Its two full readings only qualify in layer 2.
        let mut s = Sections([&[]; 33]);
        s.0[1] = "银行".as_bytes();
        s.0[2] = &[0, 0, 0, 0, 6, 0, 0, 0];
        s.0[9] = &[255];
        let mut index = ReadingIndex {
            s,
            generation: [1; 16],
            syllables: HashMap::from([("yin", 1), ("xing", 2)]),
            transitions: HashMap::new(),
            forward: HashMap::from([('银', vec![1]), ('行', vec![2])]),
            inverse: HashMap::from([(1, vec!['银']), (2, vec!['行'])]),
            primary: vec![0; 65536],
            explicit: std::collections::HashMap::from([(0, (&[][..], 6))]),
            aliases: vec![],
            seconds: SecondIndex::default(),
            postings: HashMap::new(),
            segments: HashMap::from([((2, '银'), 0..1)]),
        };
        prepare(&mut index);
        index
    }
    fn ambiguous() -> ReadingIndex<'static> {
        let mut m = tiny();
        m.syllables.clear();
        for (i, name) in ["xian", "xi", "an", "xia", "n", "lue", "lve", "nue", "nve"]
            .into_iter()
            .enumerate()
        {
            let id = i as u16 + 1;
            m.syllables.insert(name, id);
            let mut parent = 0;
            for (j, b) in name.bytes().enumerate() {
                let state = m.transitions.len() as u16 + 1;
                let entry = m.transitions.entry((parent, b)).or_insert((state, 0));
                if j + 1 == name.len() {
                    entry.1 = id;
                }
                parent = entry.0;
            }
        }
        m.s.0[1] = "先略虐西安西岸".as_bytes();
        m.s.0[2] = &[
            0, 0, 0, 0, 3, 0, 0, 0, 6, 0, 0, 0, 9, 0, 0, 0, 15, 0, 0, 0, 21, 0, 0, 0,
        ];
        m.s.0[9] = &[0, 0, 255, 255, 255];
        m.s.0[11] = &[2, 0, 0, 0];
        m.forward = HashMap::from([
            ('先', vec![1]),
            ('略', vec![7]),
            ('虐', vec![1]),
            ('西', vec![2, 4]),
            ('安', vec![3, 5]),
            ('岸', vec![3]),
        ]);
        m.primary['先' as usize] = 1;
        m.primary['略' as usize] = 7;
        m.segments = HashMap::from([
            ((1, '先'), 0..1),
            ((1, '略'), 1..2),
            ((1, '虐'), 2..3),
            ((2, '西'), 3..5),
        ]);
        m.explicit = HashMap::from([
            (2, (&[2, 0, 8, 0][..], 4)),
            (3, (&[1, 0, 2, 0, 3, 0, 2, 0, 4, 0, 5, 0][..], 6)),
            (4, (&[][..], 6)),
        ]);
        prepare(&mut m);
        m
    }

    #[test]
    fn all_cuts_merge_by_surface_and_resume_across_rebuilt_queries() {
        let m = ambiguous();
        let all = ScanLimit {
            scans: 100,
            items: 100,
        };
        let q = m.query(0, 0..4, "xian").unwrap();
        let full = m.enumerate(&q, None, all).unwrap();
        assert_eq!(
            full.items,
            [("先", 0, 5), ("西安", 0, 7), ("虐", 2, 4), ("西岸", 2, 4)]
        );
        assert_eq!(full.scanned, 11);
        for (scans, items) in [(1, 1), (5, 1), (2, 4)] {
            let mut cursor = None;
            let mut out = vec![];
            let mut total = 0;
            loop {
                let rebuilt = m.query(0, 0..4, "xian").unwrap();
                let p = m
                    .enumerate(&rebuilt, cursor.as_ref(), ScanLimit { scans, items })
                    .unwrap();
                assert!((1..=scans).contains(&p.scanned) && p.items.len() <= items);
                total += p.scanned;
                assert!(total <= full.scanned);
                out.extend(p.items);
                cursor = p.next;
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!(out, full.items);
            assert_eq!(total, full.scanned);
        }
        let exact = m.by_ids(0, 0..4, vec![1]).unwrap();
        let a = m.enumerate(&q, None, one()).unwrap();
        assert_eq!(m.enumerate(&exact, a.next.as_ref(), one()), Err("Stale"));
        for (raw, expected) in [
            ("xi'an", vec![("西安", 0, 5), ("西岸", 2, 4)]),
            ("xia'n", vec![("西安", 0, 6)]),
        ] {
            let q = m.query(0, 0..raw.len(), raw).unwrap();
            assert_eq!(
                m.enumerate(
                    &q,
                    None,
                    ScanLimit {
                        scans: 20,
                        items: 20
                    }
                )
                .unwrap()
                .items,
                expected
            );
        }
    }
    #[test]
    fn symmetric_alias_ids_for_full_and_exception_keys() {
        let m = ambiguous();
        for (s, expected) in [
            ("lue", ("略", 0, 5)),
            ("lve", ("略", 0, 5)),
            ("nue", ("虐", 0, 2)),
            ("nve", ("虐", 0, 2)),
        ] {
            for q in [
                m.query(0, 0..3, s).unwrap(),
                m.by_ids(0, 0..3, vec![m.syllable(s).unwrap()]).unwrap(),
            ] {
                assert_eq!(m.enumerate(&q, None, one()).unwrap().items, [expected]);
            }
        }
    }
    #[test]
    fn long_ambiguous_input_and_invalid_boundaries() {
        let m = ambiguous();
        let raw = "xian".repeat(1024);
        let q = m.query(0, 0..raw.len(), &raw).unwrap();
        assert!(q.edges.is_empty());
        assert_eq!(
            m.enumerate(&q, None, one()).unwrap(),
            Page {
                items: vec![],
                scanned: 0,
                next: None
            }
        );
        for raw in ["'xian", "xi''an", "xian'", "xian!"] {
            assert!(m.query(0, 0..raw.len(), raw).is_err());
        }
    }
    #[test]
    fn longest_installed_word_can_require_non_greedy_cuts() {
        let mut m = ambiguous();
        m.s.0[1] = "西安西安西安西安".as_bytes();
        m.s.0[2] = &[0, 0, 0, 0, 24, 0, 0, 0];
        m.s.0[9] = &[255];
        m.s.0[11] = &[];
        m.explicit = HashMap::from([(0, (&[][..], 18))]);
        m.segments = HashMap::from([((8, '西'), 0..1)]);
        prepare(&mut m);
        for raw in [
            "xianxianxianxian",
            "xi'anxi'anxi'anxi'an",
            "xi'an'xi'an'xi'an'xi'an",
        ] {
            let q = m.query(1, 0..raw.len(), raw).unwrap();
            let page = m
                .enumerate(&q, None, ScanLimit { scans: 3, items: 1 })
                .unwrap();
            assert_eq!(page.items, [("西安西安西安西安", 2, 4)]);
            assert_eq!(page.scanned, 3);
            assert!(page.next.is_none());
        }
    }
    #[test]
    #[ignore = "V1_BASE=/path/to/base.lyb"]
    fn installed_index_matches_unfiltered_scan() {
        let bytes = std::fs::read(std::env::var_os("V1_BASE").unwrap()).unwrap();
        let m = ReadingIndex::parse(&bytes).unwrap();
        let index_bytes = m.seconds.by_id.capacity() * size_of::<Vec<RowBlock>>()
            + m.seconds
                .by_id
                .iter()
                .map(|blocks| {
                    blocks.capacity() * size_of::<RowBlock>()
                        + blocks
                            .iter()
                            .map(|block| block.offsets.capacity() * size_of::<u16>())
                            .sum::<usize>()
                })
                .sum::<usize>();
        eprintln!("Second index vector capacities: {index_bytes} bytes");
        for raw in [
            "lue",
            "nue",
            "xian",
            "younidi",
            "yijinghuilailiao",
            "xiangyubingsishimo",
            "xi'an",
            "lve",
            "nve",
            "yinhang",
            "yinxing",
        ] {
            let q = m.query(0, 0..raw.len(), raw).unwrap();
            let mut cursor = None;
            let mut out = vec![];
            let mut steps = 0;
            let mut empty = 0;
            loop {
                let page = m
                    .enumerate(
                        &q,
                        cursor.as_ref(),
                        ScanLimit {
                            scans: 128,
                            items: 128,
                        },
                    )
                    .unwrap();
                assert!(page.scanned <= 128);
                steps += page.scanned;
                empty += usize::from(page.items.is_empty() && page.next.is_some());
                out.extend(page.items);
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
            eprintln!("{raw}: {} items {steps} steps {empty} empty", out.len());
            let mut expected = vec![];
            let mut row = 0;
            while let Some((_, r)) = m.next_range(&q, row) {
                row = r.end;
                for i in r {
                    if let Some((layer, src)) = m.classify(i, &q) {
                        expected.push((m.word(i).unwrap(), layer, src));
                    }
                }
            }
            expected.sort_by_key(|x| x.1);
            assert_eq!(out, expected, "{raw}");
            if raw == "lue" {
                assert!(out.iter().any(|x| x.0 == "略"));
            }
        }
    }
    #[test]
    fn seek_across_sparse_blocks() {
        let mut index = SecondIndex::default();
        index.by_id.resize_with(2, Vec::new);
        for i in [1, 1, 65535, 65536, 65538, 3 << 16] {
            index.push(1, i);
        }
        assert_eq!(index.by_id[1][0].offsets, [1, 65535]);
        for (from, want) in [
            (0, 1),
            (2, 65535),
            (65536, 65536),
            (65537, 65538),
            (65539, 3 << 16),
            (2 << 16, 3 << 16),
            ((3 << 16) + 1, usize::MAX),
        ] {
            assert_eq!(index.seek(1, from), want);
        }
    }
    #[test]
    fn direct_second_outside_character_table_survives_filter() {
        let mut m = tiny();
        m.syllables.insert("hang", 3);
        m.s.0[11] = &[0, 0, 0, 0];
        m.explicit.insert(0, (&[1, 0, 1, 0, 3, 0], 6));
        prepare(&mut m);
        for (id, expected) in [(3, ("银行", 0, 1)), (2, ("银行", 2, 4))] {
            let q = m.by_ids(0, 0..7, vec![1, id]).unwrap();
            let p = m
                .enumerate(&q, None, ScanLimit { scans: 3, items: 1 })
                .unwrap();
            assert_eq!(p.items, [expected]);
            assert!(p.next.is_none());
        }
    }
    fn one() -> ScanLimit {
        ScanLimit { scans: 1, items: 1 }
    }
    #[test]
    fn empty_page_replay_and_exhaustion() {
        let m = tiny();
        let q = m.by_ids(1, 0..7, vec![1, 2]).unwrap();
        let a = m.enumerate(&q, None, one()).unwrap();
        assert!(a.items.is_empty());
        let b = m.enumerate(&q, a.next.as_ref(), one()).unwrap();
        assert_eq!(b, m.enumerate(&q, a.next.as_ref(), one()).unwrap());
        assert_ne!(a.next, b.next);
        let c = m.enumerate(&q, b.next.as_ref(), one()).unwrap();
        assert_eq!(c.items, [("银行", 2, 4)]);
        assert!(c.next.is_none());
    }
    #[test]
    fn stale_and_bad_limits() {
        let m = tiny();
        let q = m.by_ids(1, 0..7, vec![1, 2]).unwrap();
        let after = m.enumerate(&q, None, one()).unwrap().next.unwrap();
        for other in [
            m.by_ids(2, 0..7, vec![1, 2]),
            m.by_ids(1, 1..7, vec![1, 2]),
            m.by_ids(1, 0..7, vec![2, 1]),
        ] {
            assert_eq!(
                m.enumerate(&other.unwrap(), Some(&after), one()),
                Err("Stale")
            );
        }
        assert!(
            m.enumerate(&q, None, ScanLimit { scans: 0, items: 1 })
                .is_err()
        );
        assert!(
            m.enumerate(&q, None, ScanLimit { scans: 1, items: 0 })
                .is_err()
        );
        assert!(m.by_ids(1, 0..1, vec![0]).is_err());
        assert!(m.word(usize::MAX).is_none());
    }
    #[test]
    fn conflict_depends_on_aligned_predecessor() {
        let mut m = tiny();
        m.s.0[12] = &[0xf6, 0x94, 0, 0, 1, 0, 0, 0, 0x4c, 0x88, 0, 0, 2, 0, 0, 0];
        let mut state = ConflictState::default();
        assert!(!m.advance(&mut state, '行', 2));
        assert!(!m.advance(&mut state, '银', 1));
        assert!(m.advance(&mut state, '行', 2));
        assert!(!m.advance(&mut state, '行', 2));
        assert_eq!(
            m.classify(0, &m.by_ids(1, 0..7, vec![1, 2]).unwrap()),
            Some((1, 4))
        );
    }
}
