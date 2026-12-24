//! All graph coordinates are raw byte boundaries. 0 = pinyin, 1..4 follow
//! the layout order of base.lyb. A backtick introduces auxiliary keys.
use super::solver::policy::V1Policy;
use super::*;
use lueying_dict::v1::ReadingIndex as Base;
use std::collections::HashMap;
pub const NAMES: &[&str] = &["GitHub", "AI", "C++", "amen", "Rust", "Python", "OpenAI"];
#[derive(Default, Clone)]
pub struct Settings {
    pub fuzzy: [bool; 7],
    pub edits: bool,
    pub resync: bool,
    pub codes: HashMap<char, String>,
    pub names: Vec<String>,
    pub bindings: Vec<Binding>,
}
#[derive(Clone)]
pub struct Binding {
    pub profile: ProfileId,
    pub revision: Revision,
    pub scope: Scope,
    pub scheme: SchemeId,
    pub raw: String,
    pub text: String,
    pub pin: Option<u32>,
}
impl Binding {
    pub fn authorized(&self, q: &Query) -> bool {
        q.grant.personal
            && q.profile.permission_epoch == q.grant.epoch
            && q.profile
                .index
                .is_some_and(|i| i.id == self.profile && i.id == q.stamp.profile)
            && self.scope == q.profile.scope
            && self.revision == q.profile.revision
            && self.scheme == q.scheme
    }
}
pub(crate) fn id(s: &str) -> u64 {
    s.bytes()
        .fold(0, |a, c| a.wrapping_mul(257).wrapping_add(c as u64 + 1))
}
pub(crate) fn evidence(
    raw: RawRange,
    scope: Scope,
    tier: Tier,
    source: u64,
    reading: Option<ReadingEvidence>,
) -> Evidence {
    Evidence {
        raw,
        align: AlignId((raw.start().byte() * 81 + raw.end().byte()) as u64),
        typed: KeySeqId(0),
        reading,
        scope,
        source: SourceId(source),
        tier,
        ambiguous: false,
        may_auto_commit: false,
    }
}
pub fn literal(s: &str) -> bool {
    s.contains(['@', '/', '\\', '_', ':', '.']) || s.bytes().any(|b| b.is_ascii_digit())
}
pub fn aux_step(mut state: usize, keys: &str, code: &str) -> usize {
    for c in code.bytes() {
        if keys.as_bytes().get(state) == Some(&c) {
            state += 1
        }
    }
    state
}
pub fn fuzzy(a: &str, b: &str, enabled: [bool; 7]) -> bool {
    for (i, (x, y)) in [
        ("z", "zh"),
        ("c", "ch"),
        ("s", "sh"),
        ("l", "n"),
        ("f", "h"),
        ("r", "l"),
        ("an", "ang"),
        ("en", "eng"),
        ("in", "ing"),
    ]
    .iter()
    .enumerate()
    {
        if !enabled[i.saturating_sub(2)] {
            continue;
        }
        for (p, q) in [(*x, *y), (*y, *x)] {
            let strip = |s: &str, k: &str| {
                if i < 6 {
                    s.strip_prefix(k).map(str::len)
                } else {
                    s.strip_suffix(k).map(str::len)
                }
            };
            if let (Some(m), Some(n)) = (strip(a, p), strip(b, q))
                && m == n
                && if i < 6 {
                    a[p.len()..] == b[q.len()..]
                } else {
                    a[..m] == b[..n]
                }
            {
                return true;
            }
        }
    }
    false
}
/// One edit per path. Separate costs for adjacent keys, reversal, repeat,
/// omitted and extra keys. Hard separators never enter this function.
pub fn edit(a: &[u8], b: &[u8]) -> Option<i32> {
    let k = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    if a.len() == b.len() {
        if k == a.len() {
            return None;
        }
        if a[k + 1..] == b[k + 1..] {
            let pos = |c| b"qwertyuiopasdfghjkl;zxcvbnm".iter().position(|&x| x == c);
            return pos(a[k])
                .zip(pos(b[k]))
                .filter(|(x, y)| matches!(x.abs_diff(*y), 1 | 9 | 10 | 11))
                .map(|_| 2100);
        }
        if k + 1 < a.len() && a[k] == b[k + 1] && a[k + 1] == b[k] && a[k + 2..] == b[k + 2..] {
            return Some(1900);
        }
    } else if a.len() == b.len() + 1 && a[k + 1..] == b[k..] {
        return Some(if k > 0 && a[k] == a[k - 1] {
            V1Policy::EDIT_OMISSION
        } else {
            V1Policy::EDIT_EXTRA
        });
    } else if b.len() == a.len() + 1 && a[k..] == b[k + 1..] {
        return Some(2200);
    }
    None
}
#[derive(Clone, Copy)]
pub(crate) struct Sound {
    pub syl: u16,
    pub cost: i32,
    pub kind: ChannelKind,
}
// LYB1 IDs are nonzero. Inline up to four full-width IDs; a zero first
// slot instead denotes an index into the sparse table of longer readings.
// The second field is always the original packed metadata.
#[derive(Clone, Copy)]
pub(crate) struct Word([u16; 4], u32);

type Reading = [u16; 8];

impl Word {
    fn new(key: &[u16], meta: u32, long: &mut Vec<Reading>) -> Result<Self, &'static str> {
        let mut slots = [0; 4];
        match key.len() {
            2..=4 => slots[..key.len()].copy_from_slice(key),
            5..=8 => {
                let i = u32::try_from(long.len()).map_err(|_| "long reading index")?;
                slots = [0, 0, i as u16, (i >> 16) as u16];
                long.push(padded(key));
            }
            _ => return Err("word reading length"),
        }
        Ok(Self(slots, meta))
    }

    #[inline]
    fn key(&self, long: &[Reading]) -> Reading {
        let [a, b, c, d] = self.0;
        if a == 0 {
            long[c as usize | ((d as usize) << 16)]
        } else {
            [a, b, c, d, 0, 0, 0, 0]
        }
    }
}

const WORD_ID_MASK: u32 = (1 << 22) - 1;
#[inline]
pub(crate) fn word_id(w: &Word) -> u32 {
    w.1 & WORD_ID_MASK
}
#[inline]
pub(crate) fn word_src(w: &Word) -> u8 {
    ((w.1 >> 22) & 3) as u8
}
#[inline]
pub(crate) fn word_prior(w: &Word) -> u16 {
    (w.1 >> 24) as u16
}
#[inline]
fn pack_word(id: u32, src: u8, prior: u16) -> Option<u32> {
    (id <= WORD_ID_MASK && src < 4 && prior < 256)
        .then_some(id | (u32::from(src) << 22) | (u32::from(prior) << 24))
}
fn padded(key: &[u16]) -> Reading {
    let mut ids = [0; 8];
    ids[..key.len()].copy_from_slice(key);
    ids
}
pub struct Lexicon<'a> {
    pub base: Option<Base<'a>>,
    pub(crate) chars: HashMap<u16, Vec<char>>,
    pub(crate) spell: HashMap<String, Vec<Sound>>,
    // Indexed by the installed syllable ID; alternate spellings never overwrite it.
    pub(super) canonical: Vec<TextId>,
    pairs: [HashMap<String, Vec<Sound>>; 4],
    pub(crate) words: Vec<Word>,
    long: Vec<Reading>,
    // Permutation of regular whole readings, grouped by first-letter sequence.
    initials: Vec<u32>,
    letters: Vec<u8>,
    single: Vec<bool>,
}
impl<'a> Lexicon<'a> {
    pub fn small(rows: &[(&str, &str)]) -> Self {
        let mut l = Self {
            base: None,
            chars: HashMap::new(),
            spell: HashMap::new(),
            canonical: vec!["".into()],
            pairs: Default::default(),
            words: vec![],
            long: vec![],
            initials: vec![],
            letters: vec![],
            single: vec![],
        };
        for (i, &(s, cs)) in rows.iter().enumerate() {
            l.canonical.push(s.into());
            l.add(s, i as u16 + 1);
            l.chars.insert(i as u16 + 1, cs.chars().collect());
        }
        l
    }
    /// Extend a layout with an audited alternate pair, preserving all readings.
    pub fn add_pair(&mut self, layout: u8, pair: [u8; 2], syl: u16) {
        assert!(
            layout < 4
                && pair[0].is_ascii_lowercase()
                && (pair[1].is_ascii_lowercase() || pair[1] == b';')
        );
        let s = std::str::from_utf8(&pair).unwrap();
        for key in [s, &s[..1]] {
            let row = self.pairs[layout as usize].entry(key.into()).or_default();
            if !row.iter().any(|a| a.syl == syl) {
                row.push(if key.len() == 2 {
                    Sound {
                        syl,
                        cost: 0,
                        kind: ChannelKind::Exact,
                    }
                } else {
                    Sound {
                        syl,
                        cost: V1Policy::ABBREVIATION_COST,
                        kind: ChannelKind::Abbreviation,
                    }
                });
            }
        }
    }
    fn add(&mut self, s: &str, syl: u16) {
        self.spell.entry(s.into()).or_default().push(Sound {
            syl,
            cost: 0,
            kind: ChannelKind::Exact,
        });
        for n in [1, 2] {
            if s.len() > n && (n == 1 || matches!(&s[..2], "zh" | "ch" | "sh")) {
                self.spell.entry(s[..n].into()).or_default().push(Sound {
                    syl,
                    cost: V1Policy::ABBREVIATION_COST,
                    kind: ChannelKind::Abbreviation,
                })
            }
        }
    }
    pub fn load(bytes: &'a [u8]) -> Result<Self, &'static str> {
        let base = Base::parse(bytes)?;
        let mut l = Self::small(&[]);
        l.canonical.resize(base.syllables().count() + 1, "".into());
        for (s, t) in base.syllables() {
            l.canonical[t as usize] = s.into();
            l.add(s, t)
        }
        for (s, a) in [("lve", "lue"), ("nve", "nue")] {
            if let Some(t) = base.syllable(s) {
                l.add(a, t)
            }
        }
        for (c, t) in base.regular() {
            l.chars.entry(t).or_default().push(c)
        }
        for (layout, k, t) in base.pairs() {
            l.add_pair(layout, k, t)
        }
        let mut word_count = 0usize;
        let mut long_count = 0usize;
        for i in 0..base.len() {
            for (key, _, _) in base.readings(i) {
                if key.len() > 1 {
                    word_count += 1;
                    long_count += usize::from(key.len() > 4);
                }
            }
        }
        u32::try_from(word_count).map_err(|_| "word index")?;
        l.words.reserve_exact(word_count);
        l.long.reserve_exact(long_count);
        for i in 0..base.len() {
            for (key, src, prior) in base.readings(i) {
                if key.len() > 1 {
                    let meta = pack_word(i as u32, src, prior).ok_or("word metadata")?;
                    l.words.push(Word::new(&key, meta, &mut l.long)?);
                }
            }
        }
        l.sort_words();
        l.base = Some(base);
        Ok(l)
    }

    pub(super) fn sort_words(&mut self) {
        self.words.sort_unstable_by(|a, b| {
            a.key(&self.long)
                .cmp(&b.key(&self.long))
                .then(word_prior(b).cmp(&word_prior(a)))
                .then(word_id(a).cmp(&word_id(b)))
        });
    }

    #[inline]
    pub(super) fn reading(&self, row: &Word) -> Reading {
        row.key(&self.long)
    }

    // None prunes the prefix walk. A live prefix may have no exact rows yet.
    pub(super) fn word_matches(
        &self,
        ids: &[u16],
    ) -> Option<impl Iterator<Item = &Word> + use<'_, 'a>> {
        if ids.len() > 8 {
            return None;
        }
        let key = padded(ids);
        let first = self.words.partition_point(|r| self.reading(r) < key);
        self.reading(self.words.get(first)?)
            .starts_with(ids)
            .then(|| {
                self.words[first..]
                    .iter()
                    .take_while(move |r| self.reading(r) == key)
            })
    }

    fn initial_key(&self, i: u32) -> [u8; 8] {
        self.reading(&self.words[i as usize])
            .map(|id| self.letters[id as usize])
    }
    pub(super) fn index_initials(&mut self) {
        let Some(base) = &self.base else { return };
        let n = base.syllables().count() + 1;
        self.letters = vec![0; n];
        self.single = vec![false; n];
        for (s, id) in base.syllables() {
            self.letters[id as usize] = s.as_bytes()[0];
            self.single[id as usize] = s.len() == 1;
        }
        self.sort_initials();
    }

    fn sort_initials(&mut self) {
        let mut ids = Vec::with_capacity(self.words.len());
        ids.extend(
            (0..self.words.len() as u32).filter(|&i| word_src(&self.words[i as usize]) != 2),
        );
        ids.sort_unstable_by_key(|&i| {
            let row = &self.words[i as usize];
            (
                self.initial_key(i),
                std::cmp::Reverse(word_prior(row)),
                word_id(row),
                i,
            )
        });
        ids.shrink_to_fit();
        self.initials = ids;
    }
    fn initial_tail(&self, raw: &[u8]) -> ([u8; 8], &[u32]) {
        let mut key = [0; 8];
        key[..raw.len()].copy_from_slice(raw);
        let first = self
            .initials
            .partition_point(|&i| self.initial_key(i) < key);
        (key, &self.initials[first..])
    }
    // Admission needs the size before beam truncation. Pay for the upper
    // bound only on the complete input, never for every span in the graph.
    pub(super) fn initial_readings(&self, raw: &[u8]) -> impl ExactSizeIterator<Item = &Word> {
        let (key, tail) = self.initial_tail(raw);
        let end = tail.partition_point(|&i| self.initial_key(i) == key);
        tail[..end].iter().map(|&i| &self.words[i as usize])
    }
    pub(super) fn abbreviated(&self, raw: &[u8]) -> impl Iterator<Item = (&Word, i32)> {
        let (key, tail) = self.initial_tail(raw);
        tail.iter()
            .take_while(move |&&i| self.initial_key(i) == key)
            .filter_map(move |&i| {
                let row = &self.words[i as usize];
                let cost = self.reading(row)[..raw.len()]
                    .iter()
                    .filter(|&&s| !self.single[s as usize])
                    .count() as i32
                    * V1Policy::ABBREVIATION_COST;
                (cost > 0).then_some((row, cost))
            })
    }
    pub(crate) fn surface(&self, id: u32) -> &'a str {
        self.base.as_ref().unwrap().word(id as usize).unwrap()
    }
    /// The regular word channel excludes completion, fuzzy and edit arcs.
    pub(super) fn spellings(&self, s: &str, layout: u64) -> &[Sound] {
        let row = match layout {
            0 => self.spell.get(s),
            1..=4 => self.pairs[layout as usize - 1].get(s),
            _ => None,
        };
        row.map_or(&[], Vec::as_slice)
    }

    pub(crate) fn sounds(&self, s: &str, layout: u64, tail: bool, opt: &Settings) -> Vec<Sound> {
        let mut v = self.spellings(s, layout).to_vec();
        if layout != 0 {
            if opt.resync && s.len() == 3 {
                for sound in self.spellings(&s[1..], layout) {
                    v.push(Sound {
                        syl: sound.syl,
                        cost: 2600,
                        kind: ChannelKind::Correction,
                    });
                }
            }
            return v;
        }
        if opt.edits || opt.fuzzy.contains(&true) || tail && s.len() > 1 {
            for (name, row) in &self.spell {
                let change = if opt.fuzzy.contains(&true) && fuzzy(s, name, opt.fuzzy) {
                    Some((900, ChannelKind::Fuzzy))
                } else if tail && s.len() > 1 && name.starts_with(s) && name != s {
                    Some((1500, ChannelKind::Completion))
                } else if opt.edits && s.len() > 1 {
                    edit(s.as_bytes(), name.as_bytes()).map(|c| (c, ChannelKind::Correction))
                } else {
                    None
                };
                if let Some((cost, kind)) = change {
                    for a in row.iter().filter(|a| a.cost == 0) {
                        v.push(Sound {
                            syl: a.syl,
                            cost,
                            kind,
                        })
                    }
                }
            }
        }
        v.sort_by_key(|a| (a.cost, a.syl));
        v
    }
}

#[cfg(test)]
mod word_tests {
    use super::*;

    #[test]
    fn full_width_readings_and_metadata_at_boundaries() {
        assert_eq!(size_of::<Word>(), 12);
        let key = [u16::MAX, 512, 511, 1, 65534, 513, 2, 600];
        let meta = pack_word(WORD_ID_MASK, 2, 255).unwrap();
        let mut long = Vec::new();
        for len in 2..=8 {
            let row = Word::new(&key[..len], meta, &mut long).unwrap();
            assert_eq!(row.key(&long), padded(&key[..len]));
            assert_eq!(
                (word_id(&row), word_src(&row), word_prior(&row)),
                (WORD_ID_MASK, 2, 255)
            );
        }
        assert_eq!(long.len(), 4);
        // Exercise both halves of the side-table index.
        long.resize(65536, [0; 8]);
        let row = Word::new(&[512; 5], meta, &mut long).unwrap();
        assert_eq!(row.key(&long), padded(&[512; 5]));
        assert!(Word::new(&[1; 9], meta, &mut long).is_err());
        assert!(pack_word(WORD_ID_MASK + 1, 1, 0).is_none());
        assert!(pack_word(1, 4, 0).is_none());
        assert!(pack_word(1, 1, 256).is_none());
    }

    #[test]
    fn prefix_and_initial_order_across_inline_and_long_keys() {
        let mut lex = Lexicon::small(&[]);
        let key = [1, 512, 2, 1, 512];
        let other = [1, 512, 2, 1, 2];
        for (ids, id, src, prior) in [
            (&key[..], 7, 1, 30),
            (&key[..4], 8, 1, 30),
            (&key, 4, 2, 40),
            (&other, 7, 1, 30),
            (&key, 3, 1, 30),
            (&key, 9, 1, 35),
        ] {
            lex.words
                .push(Word::new(ids, pack_word(id, src, prior).unwrap(), &mut lex.long).unwrap());
        }
        lex.sort_words();
        assert_eq!(lex.word_matches(&key[..3]).unwrap().count(), 0);
        assert!(lex.word_matches(&[1, 512, 3]).is_none());
        assert!(lex.word_matches(&[1; 9]).is_none());
        assert_eq!(
            lex.word_matches(&key[..4])
                .unwrap()
                .map(word_id)
                .collect::<Vec<_>>(),
            [8]
        );
        assert_eq!(
            lex.word_matches(&key)
                .unwrap()
                .map(word_id)
                .collect::<Vec<_>>(),
            [4, 9, 3, 7]
        );

        lex.letters = vec![b'b'; 513];
        lex.letters[0] = 0;
        lex.letters[1] = b'a';
        lex.single = vec![false; 513];
        lex.sort_initials();
        let rows = lex.initial_readings(b"abbab");
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.map(|r| (word_id(r), lex.reading(r)[4]))
                .collect::<Vec<_>>(),
            [(9, 512), (3, 512), (7, 2), (7, 512)]
        );
        assert_eq!(
            lex.abbreviated(b"abba")
                .next()
                .map(|(r, cost)| (word_id(r), cost)),
            Some((8, 4 * V1Policy::ABBREVIATION_COST))
        );
    }
}
