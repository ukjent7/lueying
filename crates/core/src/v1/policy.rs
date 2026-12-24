//! Frozen V1 score units, budgets, and the cross-language bucket contract.
use super::quality::{BucketFeatures, bucket_id};
use crate::v1::{BucketId, Query};

/// Policy values are part of the V1 ranking contract. LM scores enter the graph unchanged.
pub struct V1Policy;
impl V1Policy {
    pub const LM_UNITS_PER_NAT: i32 = lueying_dict::v1::UNITS_PER_NAT as i32;
    /// Frozen relative weight: one personal point contributes half an LM nat.
    pub const PERSONAL_UNITS_PER_POINT: i32 = Self::LM_UNITS_PER_NAT / 2;
    pub const PAGE_LIMIT: usize = 128;
    pub const INITIAL_READINGS: usize = 16;
    // PYD4 prior codes. 10 steps approximately double historical frequency.
    // On short keys require this much extra evidence per doubling for space.
    pub const INITIAL_PRIOR: u16 = 100;
    pub const INITIAL_PRIOR_DOUBLING: u16 = 10;
    pub const INITIAL_FAMILIAR: u16 = Self::INITIAL_PRIOR + 3 * Self::INITIAL_PRIOR_DOUBLING;
    pub const INITIAL_PRIOR_FIVE_PLUS: u16 = 82;
    pub const INITIAL_CONTEXT_GAIN: i64 = 2048;
    // Compare distinct complete effects in graph units. On three keys,
    // only a familiar near tie can use the weaker reserve route.
    pub const INITIAL_THREE_LEAD: i64 = 512;
    pub const INITIAL_FOUR_DEFICIT: i64 = 1024;
    pub const INITIAL_FIRST_MARGIN: i64 = 1024;
    // Protect the leading group of shorts at the same cut.
    pub const INITIAL_SHORT_GAP: i64 = 512;
    pub const INITIAL_RESERVE_GAP: i64 = 1536;
    pub const ABBREVIATION_PARENT_LIMIT: usize = 4;
    pub const COLUMN_EXPANSION_LIMIT: usize = 512;
    pub const GRAPH_VISIT_LIMIT: usize = 256;
    // Rerank distinct complete texts, never partial beam states.
    pub const SURFACE_CANDIDATES: usize = 16;
    pub const SURFACE_BOUNDARY: i64 = 1024;
    pub const SURFACE_MAX_CUTS: u8 = 4;
    pub const PREFIX_PROTECTION: i64 = 2048;
    // Statistical full spelling, in native LYM score units. These are
    // selection thresholds, not estimates of semantic acceptability.
    pub const COMPOSED_MARGIN: i64 = 1024;
    // A single missing span or weak transition needs a larger combined
    // lead over both the runner and the best independent split.
    pub const COMPOSED_WEAK_MARGIN: i64 = 1792;
    pub const COMPOSED_JOIN_STEP: i32 = 256;
    pub const COMPOSED_CONTEXT_CAP: i32 = 1024;
    pub const COMPOSED_FIRST_MARGIN: i64 = 2560;
    pub const COMPOSED_MIN_TRANSITION: i32 = -3840;
    pub const COMPOSED_MIN_MEAN: i32 = -2560;
    // Preserve the previous dictionary-edge rule for other score profiles.
    pub const LEGACY_COMPOSED_MARGIN: i64 = 4096;
    pub const ABBREVIATION_COST: i32 = 1450;
    pub const EDIT_OMISSION: i32 = 1700;
    pub const EDIT_EXTRA: i32 = 2300;
    pub const UNK_FLOOR: i32 = -10240;
    pub const TERMINAL_COMPLETE: i32 = 3072;
    pub const TERMINAL_INCOMPLETE: i32 = -6000;
    pub const SUFFIX_STEP: i64 = 4096;
    pub const SUFFIX_SKIP: i64 = Self::SUFFIX_STEP + Self::ABBREVIATION_COST as i64;
    /// LYC1 margin-ladder profile: temperature, eligibility margin, ladder
    /// step and ladder levels.  Must match `tools/spec_v1_clean.py` LADDER.
    pub const MARGIN_PROFILE: [f32; 4] = [1., 2048., 256., 16.];
    pub const MARGIN_STEP: i64 = 256;
    pub const MARGIN_LEVELS: u64 = 16;
    /// Ladder level bits of a margin (bit 512) calibration bucket.
    pub const MARGIN_LEVEL_SHIFT: u64 = 13;
    /// Quality bounds in basis points.
    pub const MIN_GOOD_FLOOR_BP: u16 = 9500;
    pub const MAX_JUNK_CEIL_BP: u16 = 100;
}

/// Canonical bucket bit layout shared with `redesign/gpu-kit/v1_contract.py`.
#[inline]
// Flat bucket feature layout shared with the gpu-kit contract; keep the positional signature.
#[allow(clippy::too_many_arguments)]
pub fn bucket(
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
    bucket_with_context(
        q.grant.context,
        width,
        source,
        complete,
        approx,
        edited,
        alias,
        english,
        more,
    )
}

#[inline]
// Flat bucket feature layout shared with the gpu-kit contract; keep the positional signature.
#[allow(clippy::too_many_arguments)]
pub fn bucket_with_context(
    context: bool,
    width: usize,
    source: u64,
    complete: bool,
    approx: bool,
    edited: bool,
    alias: bool,
    english: bool,
    more: bool,
) -> BucketId {
    bucket_id(BucketFeatures {
        width,
        source,
        complete,
        approx,
        edited,
        alias,
        context,
        english,
        continuable: more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bucket_golden_vectors() {
        assert_eq!(
            bucket_with_context(false, 3, 0, true, false, false, false, false, false).0,
            0
        );
        assert_eq!(
            bucket_with_context(false, 5, 1, false, true, false, false, true, true).0,
            1421
        );
        assert_eq!(
            bucket_with_context(true, 9, 3, true, false, true, true, false, false).0,
            3186
        );
    }
}
