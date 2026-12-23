use super::*;
use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
};

pub struct ReadingIndex<'a> {
    s: Sections<'a>,
    generation: [u8; 16],
    syllables: HashMap<&'a str, u16>,
    transitions: HashMap<(u16, u8), (u16, u16)>,
    forward: HashMap<char, Vec<u16>>,
    inverse: HashMap<u16, Vec<char>>,
    primary: Vec<u16>,
    explicit: std::collections::HashMap<usize, (&'a [u8], usize)>,
    segments: HashMap<(usize, char), Range<usize>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    generation: [u8; 16],
    snapshot: u64,
    span: Range<usize>,
    split: Vec<u16>,
    layer: u8,
    segment: usize,
    offset: usize,
}
pub struct Query {
    start: Cursor,
    ranges: Vec<Range<usize>>,
}
pub struct ScanLimit {
    pub scans: usize,
    pub items: usize,
}
#[derive(PartialEq, Eq, Debug)]
pub struct Page<'a> {
    /// Surface, evidence layer (0 exact, 1 conflict alias, 2 other), source mask (1 PYD4, 2 colloquial, 4 full).
    pub items: Vec<(&'a str, u8, u8)>,
    pub scanned: usize,
    pub next: Option<Cursor>,
}
#[derive(Clone, Default)]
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
            segments: HashMap::new(),
        };
        let d = &m.s.0;
        let n = d[2].len() / 4;
        require(
            n >= 2 && d[9].len() == n - 1 && u(d[2], 0) == 0 && u(d[2], 4 * n - 4) == d[1].len(),
        )?;
        require(d[7] == include_bytes!("../../../../extensions/shuangpin/layouts.json"))?;
        for (i, v) in d[4].chunks_exact(8).enumerate() {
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
        for (i, v) in d[14].chunks_exact(8).enumerate() {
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
                .all(|(name, &id)| m.syllable(name) == Some(id))
                && m.transitions.values().filter(|(_, v)| *v != 0).count() == m.syllables.len(),
        )?;
        let valid = |x: u16| x != 0 && x as usize <= m.syllables.len();
        let mut chars = BTreeSet::new();
        for v in d[3].chunks_exact(8) {
            let c = scalar(v, 0)?;
            require(chars.insert(c) && u(v, 4) == u16::try_from(c as u32).unwrap_or(3) as usize)?;
        }
        let mut seen = BTreeSet::new();
        for v in d[5].chunks_exact(8) {
            let c = scalar(v, 0)?;
            let k = h(v, 4);
            require(
                chars.contains(&c)
                    && valid(k)
                    && (1..=3).contains(&h(v, 6))
                    && seen.insert((c, k, h(v, 6))),
            )?;
            if h(v, 6) & 2 != 0 {
                if let Some(slot) = m.primary.get_mut(c as usize) {
                    if *slot == 0 {
                        *slot = k;
                    }
                }
                m.forward.entry(c).or_default().push(k);
            }
        }
        for v in d[6].chunks_exact(8) {
            let c = scalar(v, 0)?;
            let k = h(v, 4);
            require(seen.remove(&(c, k, h(v, 6))))?;
            if h(v, 6) & 2 != 0 {
                m.inverse.entry(k).or_default().push(c);
            }
        }
        require(seen.is_empty())?;
        let mut pairs = BTreeSet::new();
        for v in d[13].chunks_exact(6) {
            require(
                v[0] < 4
                    && v[1] == 0
                    && valid(h(v, 2))
                    && v[4].is_ascii_lowercase()
                    && (v[5].is_ascii_lowercase() || v[5] == b';')
                    && pairs.insert((v[0], v[4], v[5])),
            )?;
        }
        for v in d[12].chunks_exact(16) {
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
        for v in d[10].chunks_exact(16) {
            let len = u(v, 0);
            let first = scalar(v, 4)?;
            let r = u(v, 8)..u(v, 12);
            require(
                (1..=8).contains(&len)
                    && r.start == end
                    && r.end < n
                    && !r.is_empty()
                    && m.segments.insert((len, first), r.clone()).is_none(),
            )?;
            end = r.end;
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
                    exceptions.push(i)
                }
            }
        }
        require(
            stream.is_empty()
                && end == n - 1
                && exceptions
                    .into_iter()
                    .eq(d[11].chunks_exact(4).map(|v| u(v, 0))),
        )?;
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
        let mut state = (0, 0);
        for c in s.bytes() {
            state = *self.transitions.get(&(state.0, c))?;
        }
        (state.1 != 0).then_some(state.1)
    }
    pub fn pair(&self, layout: u8, keys: [u8; 2]) -> Option<u16> {
        self.s.0[13]
            .chunks_exact(6)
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
            .chunks_exact(16)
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
            .chunks_exact(16)
            .any(|v| u(v, 0) == pu && h(v, 4) == pid && u(v, 8) == cu && h(v, 12) == id)
    }
    // Longest viable cut by default. Explicit apostrophes always delimit a cut.
    pub fn query(&self, snapshot: u64, span: Range<usize>, raw: &str) -> Result<Query> {
        require(!span.is_empty() && raw.is_ascii())?;
        let mut split = vec![];
        for part in raw.split('\'') {
            require(!part.is_empty())?;
            let mut cuts = vec![None; part.len() + 1];
            cuts[part.len()] = Some((0, 0));
            for i in (0..part.len()).rev() {
                for j in (i + 1..=part.len().min(i + 8)).rev() {
                    if let Some(id) = self.syllable(&part[i..j]) {
                        if cuts[j].is_some() {
                            cuts[i] = Some((j, id));
                            break;
                        }
                    }
                }
            }
            let mut i = 0;
            while i < part.len() {
                let (j, id) = cuts[i].ok_or("split")?;
                split.push(id);
                i = j;
            }
        }
        self.by_ids(snapshot, span, split)
    }
    pub fn by_ids(&self, snapshot: u64, span: Range<usize>, split: Vec<u16>) -> Result<Query> {
        require(
            !span.is_empty()
                && !split.is_empty()
                && split
                    .iter()
                    .all(|&v| v > 0 && v as usize <= self.syllables.len()),
        )?;
        let mut ranges = vec![];
        for &c in self.inverse.get(&split[0]).into_iter().flatten() {
            if let Some(r) = self.segments.get(&(split.len(), c)) {
                ranges.push(r.clone())
            }
        }
        for v in self.s.0[11].chunks_exact(4) {
            let i = u(v, 0);
            let w = self.word(i).unwrap();
            if w.chars().count() == split.len()
                && !self.has(w.chars().next().unwrap(), split[0])
                && self.direct(i, &split) != 0
            {
                ranges.push(i..i + 1)
            }
        }
        ranges.sort_by_key(|r| r.start);
        Ok(Query {
            start: Cursor {
                generation: self.generation,
                snapshot,
                span,
                split,
                layer: 0,
                segment: 0,
                offset: 0,
            },
            ranges,
        })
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
    fn classify(&self, i: usize, split: &[u16]) -> Option<(u8, u8)> {
        let w = self.word(i)?;
        let implicit = self.s.0[9][i] != 255;
        let mut direct = if implicit { 1 } else { self.direct(i, split) };
        let mut state = ConflictState::default();
        let mut conflict = false;
        let mut full = true;
        for (c, &t) in w.chars().zip(split) {
            if implicit && self.first(c) != t {
                direct = 0;
            }
            full &= self.has(c, t);
            if !full && direct == 0 {
                return None;
            }
            conflict |= self.advance(&mut state, c, t);
        }
        Some((
            if conflict {
                1
            } else if direct != 0 {
                0
            } else {
                2
            },
            direct | if full { 4 } else { 0 },
        ))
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
            || c.split != q.start.split
        {
            return Err("Stale");
        }
        let mut items = vec![];
        let mut scanned = 0;
        while c.layer < 3
            && !q.ranges.is_empty()
            && scanned < limit.scans
            && items.len() < limit.items
        {
            let r = &q.ranges[c.segment];
            let i = r.start + c.offset;
            if let Some((layer, src)) = self.classify(i, &c.split) {
                if layer == c.layer {
                    items.push((self.word(i).unwrap(), layer, src))
                }
            }
            scanned += 1;
            c.offset += 1;
            if i + 1 == r.end {
                c.offset = 0;
                c.segment += 1;
                if c.segment == q.ranges.len() {
                    c.segment = 0;
                    c.layer += 1;
                }
            }
        }
        Ok(Page {
            items,
            scanned,
            next: (c.layer < 3 && !q.ranges.is_empty()).then_some(c),
        })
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
                .map(|v| self.syllable(v).ok_or("syllable"))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny() -> ReadingIndex<'static> {
        // One word, no direct keys. Its two full readings only qualify in layer 2.
        let mut s = Sections([&[]; 33]);
        s.0[1] = "银行".as_bytes();
        s.0[2] = &[0, 0, 0, 0, 6, 0, 0, 0];
        s.0[9] = &[255];
        ReadingIndex {
            s,
            generation: [1; 16],
            syllables: HashMap::from([("yin", 1), ("xing", 2)]),
            transitions: HashMap::new(),
            forward: HashMap::from([('银', vec![1]), ('行', vec![2])]),
            inverse: HashMap::from([(1, vec!['银']), (2, vec!['行'])]),
            primary: vec![0; 65536],
            explicit: std::collections::HashMap::from([(0, (&[][..], 6))]),
            segments: HashMap::from([((2, '银'), 0..1)]),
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
        assert_eq!(m.classify(0, &[1, 2]), Some((1, 4)));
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
            .chunks_exact(8)
            .filter(|r| h(r, 6) & 1 != 0)
            .map(|r| (scalar(r, 0).unwrap(), h(r, 4)))
    }
    pub fn pairs(&self) -> impl Iterator<Item = (u8, [u8; 2], u16)> + '_ {
        self.s.0[13]
            .chunks_exact(6)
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
                        k[2..].chunks_exact(2).map(|v| h(v, 0)).collect(),
                        k[0],
                        k[1] as u16,
                    )
                }),
        )
    }
}
