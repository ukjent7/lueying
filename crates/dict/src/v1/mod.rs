//! Structural views over immutable bytes. The signed generation loader verifies
//! the file hashes before passing those same bytes to these readers.
mod language;
mod reading;
pub use language::*;
pub use reading::*;
/// LYB1 / LYM1 header field at byte 104 (little-endian u32).
pub const UNITS_PER_NAT: u32 = 512;
type Result<T> = std::result::Result<T, &'static str>;
fn require(x: bool) -> Result<()> {
    if x { Ok(()) } else { Err("invalid asset") }
}
fn h(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
fn u(b: &[u8], i: usize) -> usize {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize
}
fn wide(b: &[u8], i: usize) -> Result<usize> {
    usize::try_from(u64::from_le_bytes(b[i..i + 8].try_into().unwrap())).map_err(|_| "overflow")
}
struct Sections<'a>([&'a [u8]; 33]);
impl<'a> Sections<'a> {
    fn parse(b: &'a [u8], base: bool) -> Result<Self> {
        require(
            b.len() >= 112
                && b[..4] == *if base { b"LYB1" } else { b"LYM1" }
                && u(b, 4) == if base { 0x10001 } else { 1 }
                && u(b, 8) == 0x01020304
                && wide(b, 16)? == b.len()
                && u(b, 104) == UNITS_PER_NAT as usize
                && u(b, 108) == 0,
        )?;
        let n = u(b, 12);
        require(n < 1024 && 112 + n * 32 <= b.len())?;
        let mut s = Self([&[]; 33]);
        let mut seen = std::collections::BTreeSet::new();
        let mut spans = vec![];
        let mut strides = [None; 33];
        for line in include_str!("../../../../dict/v1/schema").lines() {
            let mut t = line.split_whitespace();
            let k: usize = t.next().unwrap().parse().unwrap();
            if (k < 20) == base {
                strides[k] = Some(t.nth(1).unwrap().parse::<usize>().unwrap());
            }
        }
        for d in b[112..112 + n * 32].as_chunks::<32>().0.iter() {
            let (k, f, a, l, count, stride) = (
                u(d, 0),
                u(d, 4),
                wide(d, 8)?,
                wide(d, 16)?,
                u(d, 24),
                u(d, 28),
            );
            let z = a.checked_add(l).ok_or("overflow")?;
            require(
                seen.insert(k)
                    && f <= 1
                    && a % 8 == 0
                    && a >= 112 + n * 32
                    && z <= b.len()
                    && (stride == 0 || count.checked_mul(stride) == Some(l)),
            )?;
            if l > 0 {
                spans.push((a, z));
            }
            if let Some(Some(st)) = strides.get(k) {
                require(*st == stride && f == 1 && (stride != 0 || count == l))?;
                s.0[k] = &b[a..z];
            } else {
                require(f == 0)?;
                if (28..=32).contains(&k) && !base {
                    require(l > 0 && stride == 0 && count == l)?;
                    s.0[k] = &b[a..z];
                }
            }
        }
        spans.sort_unstable();
        require(
            spans.windows(2).all(|w| w[0].1 <= w[1].0)
                && strides
                    .iter()
                    .enumerate()
                    .all(|(i, x)| x.is_none() || seen.contains(&i)),
        )?;
        Ok(s)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_headers() {
        for n in 0..113 {
            assert!(Sections::parse(&vec![0; n], true).is_err());
        }
    }
}
