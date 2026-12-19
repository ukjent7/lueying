//! The single production quality contract.
//!
//! Quality features used to be assembled as anonymous array offsets in the
//! solver, neural brain and GPU-kit exporter.  That made a harmless feature
//! addition capable of silently changing the meaning of every calibration
//! bucket.  This module is the narrow boundary shared by candidate generation,
//! model heads and admission.

use super::{BucketId, Estimate, Reason, Route, Threshold};

pub const FEATURE_SCHEMA_VERSION: u32 = 2;
pub const FEATURE_COUNT: usize = 16;

/// Stable feature order for the quality head.  Keep this list in sync with
/// `gpu-kit/v1_contract.py`, and bump `FEATURE_SCHEMA_VERSION` when changing
/// it.  The margin slot is intentionally reserved and must remain neutral
/// until a real competitor summary is available at inference time.
pub const FEATURE_NAMES: [&str; FEATURE_COUNT] = [
    "mean_logp",
    "min_logp",
    "bigram_coverage",
    "max_backoff_run",
    "source",
    "exact_ratio",
    "abbreviation_ratio",
    "edit_rate",
    "competitor_margin",
    "visible_length",
    "incomplete",
    "authorized_context",
    "continuable",
    "polyphone_ratio",
    "key_density",
    "audited_alias",
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features(pub [f32; FEATURE_COUNT]);

macro_rules! feature_setters {
    ($($name:ident, $index:literal);+ $(;)?) => {
        $(
            pub fn $name(&mut self, v: f32) {
                assert!(v.is_finite(), "quality feature must be finite");
                self.0[$index] = v;
            }
        )+
    };
}

impl Default for Features {
    fn default() -> Self {
        Self([0.0; FEATURE_COUNT])
    }
}

impl Features {
    pub fn set(&mut self, name: &str, value: f32) {
        let Some(i) = FEATURE_NAMES.iter().position(|n| *n == name) else {
            panic!("unknown quality feature {name}")
        };
        assert!(value.is_finite(), "quality feature {name} must be finite");
        self.0[i] = value;
    }

    feature_setters!(
        set_mean_logp, 0;
        set_min_logp, 1;
        set_bigram_coverage, 2;
        set_max_backoff_run, 3;
        set_source, 4;
        set_exact_ratio, 5;
        set_abbreviation_ratio, 6;
        set_edit_rate, 7;
        set_competitor_margin, 8;
        set_visible_length, 9;
        set_incomplete, 10;
        set_authorized_context, 11;
        set_continuable, 12;
        set_polyphone_ratio, 13;
        set_key_density, 14;
        set_audited_alias, 15;
    );
}

/// One admission implementation for every Brain implementation.
pub fn admit(est: Estimate, limits: &[Threshold]) -> (Route, Reason) {
    match limits
        .iter()
        .find(|t| t.bucket == est.bucket && t.calibration == est.calibration)
    {
        None => (Route::Abstain, Reason::OutOfDomain),
        Some(t) if est.good_bp() < t.min_good.max(9500) => (Route::Abstain, Reason::LowGood),
        Some(t) if est.junk_bp() > t.max_junk.min(100) => (Route::Abstain, Reason::HighJunk),
        _ => (Route::Pass, Reason::Calibrated),
    }
}

/// Typed bucket input.  `continuable` is independent from `complete`.
/// Complete terminals are continuable whenever the raw composition has no
/// remaining bytes, which is the bit-256 rule used by the exporter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BucketFeatures {
    pub width: usize,
    pub source: u64,
    pub complete: bool,
    pub approx: bool,
    pub edited: bool,
    pub alias: bool,
    pub context: bool,
    pub english: bool,
    pub continuable: bool,
}

pub fn bucket_id(f: BucketFeatures) -> BucketId {
    let length = match f.width {
        0..=4 => 0,
        5..=8 => 1,
        _ => 2,
    };
    BucketId(
        f.source * 1024
            + length
            + 4 * (!f.complete as u64)
            + 8 * f.approx as u64
            + 16 * f.edited as u64
            + 32 * f.alias as u64
            + 64 * f.context as u64
            + 128 * f.english as u64
            + 256 * f.continuable as u64,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_is_named_and_finite() {
        assert_eq!(FEATURE_NAMES.len(), FEATURE_COUNT);
        let mut f = Features::default();
        f.set_mean_logp(-1.0);
        f.set_competitor_margin(0.0);
        assert_eq!(f.0[0], -1.0);
        assert_eq!(f.0[8], 0.0);
    }

    #[test]
    fn complete_terminal_keeps_continuation_bit() {
        let base = BucketFeatures {
            width: 5,
            complete: true,
            ..Default::default()
        };
        assert_eq!(bucket_id(base).0, 1);
        assert_eq!(
            bucket_id(BucketFeatures {
                continuable: true,
                ..base
            })
            .0,
            257
        );
    }

    #[test]
    fn admission_is_fail_closed_and_strict() {
        let calibration = [7; 32];
        let limits = [Threshold {
            bucket: BucketId(257),
            calibration,
            min_good: 9500,
            max_junk: 100,
        }];
        let good = Estimate::new(9500, 100, BucketId(257), calibration).unwrap();
        assert_eq!(admit(good, &limits), (Route::Pass, Reason::Calibrated));
        let missing = Estimate::new(9999, 0, BucketId(999), calibration).unwrap();
        assert_eq!(admit(missing, &limits).0, Route::Abstain);
        let unsafe_estimate = Estimate::new(9499, 0, BucketId(257), calibration).unwrap();
        assert_eq!(admit(unsafe_estimate, &limits).1, Reason::LowGood);
    }
}
