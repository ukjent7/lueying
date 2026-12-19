//! UAX #29 extended grapheme boundaries. Track only the suffix needed by
//! GB9c, GB11 and GB12/13. Count a cluster once if it has a visible base.
include!("unicode_data.rs");
const CR: u16 = 1;
const LF: u16 = 2;
const CONTROL: u16 = 3;
const EXTEND: u16 = 4;
const ZWJ: u16 = 5;
const RI: u16 = 6;
const PREPEND: u16 = 7;
const SPACING: u16 = 8;
const L: u16 = 9;
const V: u16 = 10;
const T: u16 = 11;
const LV: u16 = 12;
const LVT: u16 = 13;

pub fn visible(text: &str) -> usize {
    let (mut prev, mut ri, mut pict, mut joined, mut indic, mut counted, mut n) =
        (CONTROL, false, false, false, false, false, 0);
    for c in text.chars() {
        let cp = c as u32;
        let bits = RUNS[RUNS.partition_point(|r| r.0 <= cp) - 1].1;
        let g = if (0xac00..=0xd7a3).contains(&cp) {
            if (cp - 0xac00).is_multiple_of(28) {
                LV
            } else {
                LVT
            }
        } else {
            bits & 15
        };
        let ep = bits & 16 != 0;
        let consonant = bits & 32 != 0;
        let link = match (prev, g) {
            (CR, LF) => true,
            (CR | LF | CONTROL, _) | (_, CR | LF | CONTROL) => false,
            (L, L | V | LV | LVT) | (LV | V, V | T) | (LVT | T, T) => true,
            (_, EXTEND | ZWJ | SPACING) | (PREPEND, _) => true,
            _ => indic && consonant || joined && ep || g == RI && ri,
        };
        if !link {
            counted = false
        }
        if !counted && bits & 256 != 0 {
            counted = true;
            n += 1
        }
        joined = pict && g == ZWJ;
        pict = ep || pict && g == EXTEND;
        ri = g == RI && !ri;
        indic = bits & 64 != 0 || indic && bits & 128 != 0;
        prev = g;
    }
    n
}
