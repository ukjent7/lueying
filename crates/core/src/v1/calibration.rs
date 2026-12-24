use super::solver::policy::V1Policy;
use super::*;
use sha2::{Digest as _, Sha256};
pub fn sha(bytes: &[u8]) -> Digest {
    Sha256::digest(bytes).into()
}
pub(super) fn u(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
pub(super) fn h(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
impl brain_stat::Calibration {
    /// Both expected digests must come from a trusted generation. The LYC1
    /// logical calibration ID is not a checksum of the binary table.
    pub fn parse(b: &[u8], file: Digest, id: Digest) -> Result<Self, &'static str> {
        if b.len() < 60
            || &b[..4] != b"LYC1"
            || u(b, 4) != 1
            || b[8..40] != id
            || id == [0; 32]
            || sha(b) != file
            || 60 + 20 * u(b, 56) as u64 != b.len() as u64
        {
            return Err("LYC1 header");
        }
        let params = std::array::from_fn(|i| f32::from_bits(u(b, 40 + 4 * i)));
        if !params.iter().all(|v| v.is_finite()) || params[0] <= 0. {
            return Err("LYC1 temperature");
        }
        // A direct LYC1 consumer must not interpret the obsolete margin
        // profile as an unrestricted table after the solver upgrade.
        if params == [1., 2048., 0., 0.] {
            return Err("obsolete statistical calibration");
        }
        let mut c = Self {
            digest: id,
            params,
            ..Default::default()
        };
        for r in b[60..].as_chunks::<20>().0.iter() {
            let key = BucketId(u(r, 0).into());
            let (g, j) = (h(r, 4), h(r, 6));
            let counts = std::array::from_fn(|i| u(r, 8 + i * 4));
            if !(9500..=10000).contains(&g)
                || j > 100
                || counts == [0; 3]
                || key.0 & 3 == 3
                || key.0 & 512 != 0 && (!c.margin() || key.0 & (3 | 4 | 8 | 16 | 32) != 0)
                || key.0 & 512 == 0 && key.0 >> V1Policy::MARGIN_LEVEL_SHIFT != 0
                || key.0 >> 10 & 7 > 5
                || key.0 >> V1Policy::MARGIN_LEVEL_SHIFT >= V1Policy::MARGIN_LEVELS
                || c.validated
                    .last_key_value()
                    .is_some_and(|(&prev, _)| prev >= key)
            {
                return Err("LYC1 bucket");
            }
            c.validated.insert(key, counts);
            c.bounds.insert(key, (g, j));
        }
        Ok(c)
    }
    pub(super) fn neural(&self, b: BucketId, logits: &[f32]) -> Option<Estimate> {
        self.bounds.get(&b)?;
        let z: [f32; 3] = std::array::from_fn(|i| logits[i] / self.params[0] + self.params[i + 1]);
        let max = z.into_iter().reduce(f32::max)?;
        let p = z.map(|v| (v - max).exp());
        let sum: f32 = p.iter().sum();
        if !sum.is_finite() {
            return None;
        }
        // Contract rounds against admission on both sides of the gate.
        let junk = (p[2] / sum * 10000.).ceil() as u16;
        let good = (p[0] / sum * 10000.).floor() as u16;
        Estimate::new(good.min(10000 - junk), junk, b, self.digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brain_stat::Calibration;

    #[test]
    fn strict_lyc1() {
        let mut b = [0u8; 80];
        b[..4].copy_from_slice(b"LYC1");
        b[4] = 1;
        b[8..40].fill(7);
        b[40..44].copy_from_slice(&1f32.to_le_bytes());
        b[56] = 1;
        b[64..66].copy_from_slice(&9900u16.to_le_bytes());
        b[66] = 5;
        b[68] = 100;
        let parse = |bytes: &[u8]| Calibration::parse(bytes, sha(bytes), [7; 32]);
        for i in 0..80 {
            assert!(parse(&b[..i]).is_err())
        }
        assert!(Calibration::parse(&b, [0; 32], [7; 32]).is_err());
        let mut old = b;
        old[44..48].copy_from_slice(&2048f32.to_le_bytes());
        assert!(parse(&old).is_err());
        // The single-threshold v2 margin profile is obsolete: its bit-512
        // cells are not ladder tails and must not load.
        let mut v2 = old;
        v2[48..52].copy_from_slice(&4096f32.to_le_bytes());
        v2[52..56].copy_from_slice(&2f32.to_le_bytes());
        v2[60..64].copy_from_slice(&832u32.to_le_bytes());
        assert!(parse(&v2).is_err());
        let mut revised = old;
        revised[48..52].copy_from_slice(&256f32.to_le_bytes());
        revised[52..56].copy_from_slice(&16f32.to_le_bytes());
        revised[60..64].copy_from_slice(&832u32.to_le_bytes());
        assert!(parse(&revised).unwrap().margin());
        revised[60..64].copy_from_slice(&(832u32 | 15 << 13).to_le_bytes());
        assert!(parse(&revised).unwrap().margin());
        for bad in [840u32, 833, 832 | 16 << 13, 320 | 1 << 13, 832 | 6 << 10] {
            revised[60..64].copy_from_slice(&bad.to_le_bytes());
            assert!(parse(&revised).is_err(), "{bad}");
        }
        let c = parse(&b).unwrap();
        let t = c.thresholds();
        assert_eq!((t[0].min_good, t[0].max_junk), (9900, 5));
        let est = c.neural(BucketId(0), &[0.; 3]).unwrap();
        assert_eq!((est.good_bp(), est.junk_bp()), (3333, 3334));
        assert!(c.neural(BucketId(1), &[10., 0., 0.]).is_none());
        for (offset, value) in [
            (0, 0),
            (4, 2),
            (6, 1),
            (8, 0),
            (43, 255),
            (56, 2),
            (60, 3),
            (65, 0),
            (66, 101),
            (68, 0),
        ] {
            let mut bad = b;
            bad[offset] = value;
            assert!(parse(&bad).is_err(), "{offset}");
        }
    }
}
