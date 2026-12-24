use super::*;
pub struct Language<'a> {
    s: Sections<'a>,
    pub tokenizer: [u8; 32],
}
fn hist(row: &[u8]) -> u64 {
    u(row, 0) as u64 | ((h(row, 4) as u64) << 32)
}
fn valid(t: u16) -> bool {
    matches!(t,1..=5|0x3400..=0x9fff)
}
pub fn quantize(q: i16) -> std::result::Result<u8, i16> {
    if !(-8160..=0).contains(&q) {
        return Err(q);
    }
    Ok((-(q as f32) / 32.).round_ties_even() as u8)
}
impl<'a> Language<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let m = Self {
            s: Sections::parse(b, false)?,
            tokenizer: b[40..72].try_into().unwrap(),
        };
        let s = &m.s.0;
        let n = s[22].len() / 12;
        let e = s[23].len() / 2;
        require(
            s[21].len() == 65537 * 4
                && n >= 2
                && u(s[21], 0) == 0
                && u(s[21], 4) == 1
                && u(s[21], 65536 * 4) == n - 1
                && u(s[22], 8) == 0
                && s[22][12 * n - 12..12 * n - 4] == [0; 8]
                && u(s[22], 12 * n - 4) == e
                && ((s[24].len() == e && s[27].is_empty())
                    || (s[27].len() == 2 * e && s[24].is_empty()))
                && s[25].len() == 131072
                && s[26] == [0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0],
        )?;
        let mut uni = vec![-10240; 65536];
        for t in 0..65536 {
            let r = m.shard(t);
            require(r.start <= r.end && r.end < n && (r.is_empty() || t == 0 || valid(t as u16)))?;
            let mut prev = None;
            for i in r {
                let k = hist(&s[22][12 * i..]);
                require(prev.is_none_or(|p| p < k) && (t != 0 || k == 0))?;
                prev = Some(k);
                let mut x = k;
                while x != 0 {
                    require(valid(x as u16))?;
                    x >>= 16;
                }
                let a = m.range(i);
                require(a.start <= a.end && a.end <= e && a.len() <= 65535)?;
                let mut last = 0;
                for j in a {
                    let v = h(s[23], 2 * j);
                    require(valid(v) && v > last)?;
                    last = v;
                    if i == 0 {
                        uni[v as usize] = m.value(j);
                    }
                }
            }
        }
        require(
            uni.iter()
                .enumerate()
                .all(|(i, q)| *q == h(s[25], 2 * i) as i16),
        )?;
        Ok(m)
    }
    fn shard(&self, t: usize) -> std::ops::Range<usize> {
        let b = self.s.0[21];
        u(b, 4 * t)..u(b, 4 * t + 4)
    }
    fn range(&self, i: usize) -> std::ops::Range<usize> {
        let b = self.s.0[22];
        u(b, 12 * i + 8)..u(b, 12 * i + 20)
    }
    fn value(&self, j: usize) -> i16 {
        if self.s.0[27].is_empty() {
            -32 * self.s.0[24][j] as i16
        } else {
            h(self.s.0[27], 2 * j) as i16
        }
    }
    fn row(&self, key: u64) -> Option<usize> {
        let b = self.s.0[22];
        let mut r = self.shard(key as u16 as usize);
        while r.start < r.end {
            let i = r.start + r.len() / 2;
            let v = hist(&b[12 * i..]);
            if v < key >> 16 {
                r.start = i + 1;
            } else if v > key >> 16 {
                r.end = i;
            } else {
                return Some(i);
            }
        }
        None
    }
    /// Conditional proposals only. Do not expand the unigram row.
    pub fn successors(&self, history: u64, mut emit: impl FnMut(u16)) {
        for order in 0..4 {
            if history >> (16 * order) == 0 {
                break;
            }
            if let Some(i) = self.row(history & (u64::MAX >> (48 - 16 * order))) {
                for j in self.range(i) {
                    emit(h(self.s.0[23], 2 * j))
                }
            }
        }
    }
    /// Scatter conditional scores in increasing order. Higher orders overwrite
    /// lower ones. Include the backoffs of all later rows in each emitted score.
    /// The return value is the backoff to add to an untouched unigram.
    pub fn conditional_scores(&self, history: u64, mut emit: impl FnMut(u16, i32)) -> i32 {
        let mut rows = [None; 4];
        let mut back = 0;
        for order in (0..4).rev() {
            if history >> (16 * order) == 0 {
                continue;
            }
            if let Some(i) = self.row(history & (u64::MAX >> (48 - 16 * order))) {
                rows[order] = Some((i, back));
                back += h(self.s.0[22], 12 * i + 6) as i16 as i32;
            }
        }
        let keys = self.s.0[23];
        if self.s.0[27].is_empty() {
            let vals = self.s.0[24];
            for (i, delta) in rows.into_iter().flatten() {
                let r = self.range(i);
                for (k, &v) in keys[2 * r.start..2 * r.end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(&vals[r.start..r.end])
                {
                    emit(u16::from_le_bytes([k[0], k[1]]), delta - 32 * i32::from(v));
                }
            }
        } else {
            let vals = self.s.0[27];
            for (i, delta) in rows.into_iter().flatten() {
                let r = self.range(i);
                for (k, v) in keys[2 * r.start..2 * r.end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(vals[2 * r.start..2 * r.end].as_chunks::<2>().0.iter())
                {
                    emit(
                        u16::from_le_bytes([k[0], k[1]]),
                        delta + i16::from_le_bytes([v[0], v[1]]) as i32,
                    );
                }
            }
        }
        back
    }
    /// Scatter only order-0 (bigram) scores for last token `c0` (raw values without
    /// higher-order backoff). Returns order-0 backoff (`0` if `c0 == 0` or missing).
    pub fn scatter_bigram(&self, c0: u16, mut emit: impl FnMut(u16, i32)) -> i32 {
        if c0 == 0 {
            return 0;
        }
        let Some(i) = self.row(u64::from(c0)) else {
            return 0;
        };
        let back = h(self.s.0[22], 12 * i + 6) as i16 as i32;
        let keys = self.s.0[23];
        let r = self.range(i);
        if self.s.0[27].is_empty() {
            let vals = self.s.0[24];
            for (k, &v) in keys[2 * r.start..2 * r.end]
                .as_chunks::<2>()
                .0
                .iter()
                .zip(&vals[r.start..r.end])
            {
                emit(u16::from_le_bytes([k[0], k[1]]), -32 * i32::from(v));
            }
        } else {
            let vals = self.s.0[27];
            for (k, v) in keys[2 * r.start..2 * r.end]
                .as_chunks::<2>()
                .0
                .iter()
                .zip(vals[2 * r.start..2 * r.end].as_chunks::<2>().0.iter())
            {
                emit(
                    u16::from_le_bytes([k[0], k[1]]),
                    i16::from_le_bytes([v[0], v[1]]) as i32,
                );
            }
        }
        back
    }
    /// Scatter only orders 1..=3 (trigram..5-gram) in increasing order with their
    /// accumulated higher-order backoffs. Returns total backoff of orders 1..=3.
    pub fn scatter_higher_orders(&self, history: u64, mut emit: impl FnMut(u16, i32)) -> i32 {
        if history >> 16 == 0 {
            return 0;
        }
        let mut rows = [None; 3];
        let mut back = 0;
        for order in (1..4).rev() {
            if history >> (16 * order) == 0 {
                continue;
            }
            if let Some(i) = self.row(history & (u64::MAX >> (48 - 16 * order))) {
                rows[order - 1] = Some((i, back));
                back += h(self.s.0[22], 12 * i + 6) as i16 as i32;
            }
        }
        let keys = self.s.0[23];
        if self.s.0[27].is_empty() {
            let vals = self.s.0[24];
            for (i, delta) in rows.into_iter().flatten() {
                let r = self.range(i);
                for (k, &v) in keys[2 * r.start..2 * r.end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(&vals[r.start..r.end])
                {
                    emit(u16::from_le_bytes([k[0], k[1]]), delta - 32 * i32::from(v));
                }
            }
        } else {
            let vals = self.s.0[27];
            for (i, delta) in rows.into_iter().flatten() {
                let r = self.range(i);
                for (k, v) in keys[2 * r.start..2 * r.end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(vals[2 * r.start..2 * r.end].as_chunks::<2>().0.iter())
                {
                    emit(
                        u16::from_le_bytes([k[0], k[1]]),
                        delta + i16::from_le_bytes([v[0], v[1]]) as i32,
                    );
                }
            }
        }
        back
    }
    pub fn lookup(&self, key: u64, t: u16) -> Option<(i16, Option<i16>)> {
        let b = self.s.0[22];
        let i = self.row(key)?;
        let mut a = self.range(i);
        let back = h(b, 12 * i + 6) as i16;
        while a.start < a.end {
            let j = a.start + a.len() / 2;
            let c = h(self.s.0[23], 2 * j);
            if c < t {
                a.start = j + 1;
            } else if c > t {
                a.end = j;
            } else {
                return Some((back, Some(self.value(j))));
            }
        }
        Some((back, None))
    }
    #[inline]
    pub fn score(&self, key: u64, t: u16) -> i32 {
        self.score_with_match(key, t).0
    }
    /// Return the usual backed-off score and the longest *explicitly stored*
    /// matching history length (0 for unigram only). A backoff is not a hit.
    #[inline]
    pub fn score_with_match(&self, key: u64, t: u16) -> (i32, usize) {
        let mut matched = 0;
        let mut q = h(self.s.0[25], 2 * t as usize) as i16 as i32;
        for i in 0..4 {
            if key >> (16 * i) == 0 {
                break;
            }
            if let Some((back, val)) = self.lookup(key & (u64::MAX >> (48 - 16 * i)), t) {
                if let Some(v) = val {
                    q = i32::from(v);
                    matched = i + 1;
                } else {
                    q += i32::from(back);
                }
            }
        }
        (q, matched)
    }
    /// Pre-resolve the up-to-4 history rows once so small edge groups can score
    /// individual tokens without scattering every outgoing arc.
    pub fn prepare_rows(&self, key: u64) -> [(u32, i16); 4] {
        let mut out = [(u32::MAX, 0i16); 4];
        let b = self.s.0[22];
        for (i, slot) in out.iter_mut().enumerate() {
            if key >> (16 * i) == 0 {
                break;
            }
            if let Some(row) = self.row(key & (u64::MAX >> (48 - 16 * i))) {
                *slot = (row as u32, h(b, 12 * row + 6) as i16);
            }
        }
        out
    }
    #[inline]
    pub fn score_prepared(&self, rows: &[(u32, i16); 4], t: u16) -> i32 {
        self.score_prepared_cond(rows, t).0
    }
    #[inline]
    pub fn score_prepared_cond(&self, rows: &[(u32, i16); 4], t: u16) -> (i32, bool) {
        let mut q = h(self.s.0[25], 2 * t as usize) as i16 as i32;
        let mut hit = false;
        for &(row, back) in rows {
            if row == u32::MAX {
                continue;
            }
            let mut a = self.range(row as usize);
            let mut found = None;
            while a.start < a.end {
                let j = a.start + a.len() / 2;
                let c = h(self.s.0[23], 2 * j);
                if c < t {
                    a.start = j + 1;
                } else if c > t {
                    a.end = j;
                } else {
                    found = Some(self.value(j));
                    break;
                }
            }
            if let Some(v) = found {
                q = i32::from(v);
                hit = true;
            } else {
                q += back as i32;
            }
        }
        (q, hit)
    }
    /// Same score as `score(key, t)` plus whether `lookup(key & 65535, t)` matched.
    pub fn score_and_bigram(&self, key: u64, t: u16) -> (i32, bool) {
        let mut q = h(self.s.0[25], 2 * t as usize) as i16 as i32;
        if key == 0 {
            let bi = self.lookup(0, t).and_then(|r| r.1).is_some();
            return (q, bi);
        }
        let mut bi = false;
        for i in 0..4 {
            if key >> (16 * i) == 0 {
                break;
            }
            if let Some((back, val)) = self.lookup(key & (u64::MAX >> (48 - 16 * i)), t) {
                if i == 0 {
                    bi = val.is_some();
                }
                q = val.map_or(q + back as i32, i32::from)
            }
        }
        (q, bi)
    }
    /// 28 probe, 29 LYC1, 30 LYN1, 31 vocabulary, 32 neural inputs or statistical PGR1.
    pub fn components(&self) -> [&'a [u8]; 5] {
        std::array::from_fn(|i| self.s.0[28 + i])
    }
    pub fn probe(&self, ops: u32, calibration: u32) -> bool {
        Self::probe_bytes(self.s.0[28], ops, calibration)
    }
    pub fn probe_bytes(b: &[u8], ops: u32, calibration: u32) -> bool {
        if b.len() != 20 {
            return false;
        }
        let scale = f32::from_le_bytes(b[4..8].try_into().unwrap());
        let x = u(b, 8) as i32;
        u(b, 0) == 1
            && ops & 1 != 0
            && scale.is_finite()
            && scale > 0.
            && i16::try_from(x).is_ok()
            && (x as f32 * scale).is_finite()
            && (x as f32 * scale).to_bits() == u(b, 12) as u32
            && u(b, 16) == calibration as usize
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_saturation() {
        assert_eq!(quantize(-8161), Err(-8161));
        assert_eq!(quantize(-8160), Ok(255));
        assert_eq!(quantize(-48), Ok(2));
        assert_eq!(quantize(1), Err(1));
    }

    #[test]
    fn wide_scores_and_invalid_probes() {
        let mut s = Sections([&[]; 33]);
        let wide = (-8161i16).to_le_bytes();
        s.0[27] = &wide;
        let m = Language {
            s,
            tokenizer: [0; 32],
        };
        assert_eq!(m.value(0), -8161);
        assert!(!m.probe(1, 42));
        let mut probe = [0u8; 20];
        probe[0] = 1;
        probe[16] = 42;
        for scale in [f32::NAN, f32::INFINITY, -1., 0.] {
            probe[4..8].copy_from_slice(&scale.to_le_bytes());
            let mut s = Sections([&[]; 33]);
            s.0[28] = &probe;
            assert!(
                !Language {
                    s,
                    tokenizer: [0; 32]
                }
                .probe(1, 42)
            );
        }
    }
}
// Offsets are ABI. The last file newline is not a token.
pub const PUNCTUATION: &str = include!("../../../../dict/v1/punctuation.txt");
pub const EOS: u16 = 1;
pub const BOS: u16 = 2;
pub fn token(c: char) -> u16 {
    match c {
        '0'..='9' | '０'..='９' => 4,
        'a'..='z' | 'A'..='Z' | 'Ａ'..='Ｚ' | 'ａ'..='ｚ' => 5,
        '㐀'..='䶿' | '一'..='鿿' => c as u16,
        _ => {
            if let Some(i) = PUNCTUATION.chars().position(|v| v == c) {
                0x4dc0 + i as u16
            } else if c.is_whitespace() {
                token(' ')
            } else if c.is_ascii_punctuation()
                || matches!(c,
                    '\u{3001}'..='\u{303f}' | '\u{ff01}'..='\u{ff65}' | '\u{2010}'..='\u{2027}'
                )
            {
                0x4dff
            } else {
                3
            }
        }
    }
}
/// Emit (history, prediction). A truncated document has no implicit EOS.
pub fn language_history(text: &str, mut emit: impl FnMut(u64, u16)) -> u64 {
    let mut h = BOS as u64;
    let mut end = false;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        let t = token(c);
        emit(h, t);
        h = h << 16 | t as u64;
        end = "。！？!?".contains(c)
            || (c == '.' && it.peek().is_none_or(|v| v.is_whitespace()))
            || (end && "”’」』）\"".contains(c));
        if end && it.peek().is_none_or(|v| !"”’」』）\"！？!?。".contains(*v)) {
            emit(h, EOS);
            h = BOS as u64;
            end = false;
        }
        if c == '\n' {
            h = BOS as u64
        }
    }
    h
}
#[test]
fn clean_tokens() {
    let p = PUNCTUATION.trim_end();
    assert_eq!(p.chars().count(), 60);
    for (i, c) in p.chars().enumerate() {
        assert_eq!(token(c), 0x4dc0 + i as u16)
    }
    assert_eq!(
        "1９aＺ𠀀䷀、％".chars().map(token).collect::<Vec<_>>(),
        [4, 4, 5, 5, 3, 3, 0x4dc4, 0x4dff]
    );
    assert_eq!(token('\r'), token(' '));
    let mut e = vec![];
    assert_eq!(
        language_history("甲！？”.a. \n乙", |h, t| e.push((h, t))),
        2 << 16 | '乙' as u64
    );
    assert_eq!(e.iter().filter(|x| x.1 == EOS).count(), 2);
    assert_eq!(e.last(), Some(&(2, '乙' as u16)));
}
