use std::time::Duration;

use super::*;
use crate::metrics::{BOUNDS_US, percentile_from};

#[test]
fn empty_snapshot_is_zero() {
    let metrics = LatencyMetrics::default();
    assert_eq!(metrics.snapshot(), LatencySnapshot::default());
}

#[test]
fn buckets_land_in_expected_percentiles() {
    let metrics = LatencyMetrics::default();
    for _ in 0..90 {
        metrics.record(Duration::from_micros(800));
    }
    for _ in 0..10 {
        metrics.record(Duration::from_micros(10_000));
    }
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.count, 100);
    assert_eq!(snapshot.p50_us, 1_000);
    assert_eq!(snapshot.p95_us, 10_000);
    assert_eq!(snapshot.max_us, 10_000);
}

#[test]
fn slow_calls_have_bounded_bucket() {
    let metrics = LatencyMetrics::default();
    metrics.record(Duration::from_secs(2));
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.count, 1);
    assert_eq!(snapshot.max_us, 2_000_000);
    assert_eq!(snapshot.p99_us, 2_000_000);
}

/// A tiny deterministic stream, so the property cases are reproducible.
struct Stream(u64);

impl Stream {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Wide-integer oracle: exact target and exact cumulative count, independent of the bucket loop.
fn oracle(counts: &[u64], count: u64, percent: u64, max_us: u64) -> u64 {
    let target = (u128::from(count) * u128::from(percent)).div_ceil(100);
    let mut seen = 0u128;
    for (index, &bucket) in counts.iter().enumerate() {
        seen += u128::from(bucket);
        if seen >= target {
            return BOUNDS_US[index].min(max_us.max(1));
        }
    }
    max_us
}

#[test]
fn synthetic_histograms_match_the_wide_integer_oracle() {
    let mut stream = Stream(0x9e37_79b9_7f4a_7c15);
    // Random histograms, including ones whose total is close to `u64::MAX` in a single bucket and
    // across it, where `count * percent` no longer fits in `u64`.
    let mut cases: Vec<([u64; BOUNDS_US.len()], u64, u64)> = Vec::new();
    for _ in 0..64 {
        let mut counts = [0u64; BOUNDS_US.len()];
        for bucket in &mut counts {
            *bucket = match stream.next() % 4 {
                0 => 0,
                1 => stream.next() % 1_000,
                2 => u64::MAX / 32 + stream.next() % 7,
                _ => stream.next(),
            };
        }
        let total = counts
            .iter()
            .fold(0u64, |sum, &bucket| sum.saturating_add(bucket));
        let percent = stream.next() % 101;
        let max_us = match stream.next() % 3 {
            0 => 0,
            1 => stream.next() % 1_000_000,
            _ => u64::MAX,
        };
        cases.push((counts, percent, max_us));
        for target_count in [
            total,
            total.saturating_sub(1),
            total.saturating_add(1),
            total / 2,
        ] {
            for percent in [0, 1, 50, 95, 99, 100] {
                for max_us in [0, 1, 4_000, 2_000_000, u64::MAX] {
                    let expected = oracle(&counts, target_count, percent, max_us);
                    assert_eq!(
                        percentile_from(&counts, target_count, percent, max_us),
                        expected,
                        "counts={counts:?} count={target_count} percent={percent} max_us={max_us}"
                    );
                }
            }
        }
    }

    // The specific shape that a saturating `u64` product gets wrong: every sample sits below the
    // exact 99th-percentile target, so the answer is the last bucket rather than the first.
    let half = u64::MAX / 2;
    let counts = [half, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, half + 1];
    assert_eq!(percentile_from(&counts, u64::MAX, 99, u64::MAX), u64::MAX);
    assert_eq!(oracle(&counts, u64::MAX, 99, u64::MAX), u64::MAX);
    // The same histogram answers the first bucket once the target fits below the half-way pile.
    assert_eq!(percentile_from(&counts, u64::MAX, 49, u64::MAX), 100);
    assert_eq!(oracle(&counts, u64::MAX, 49, u64::MAX), 100);
}

#[test]
fn recorded_durations_match_a_sorted_oracle() {
    let mut stream = Stream(0x2545_f491_4f6c_dd1d);
    for _ in 0..16 {
        let metrics = LatencyMetrics::default();
        let mut samples = Vec::new();
        for _ in 0..(stream.next() % 40 + 1) {
            let micros = match stream.next() % 4 {
                0 => stream.next() % 200,
                1 => stream.next() % 20_000,
                2 => stream.next() % 300_000,
                _ => u64::MAX,
            };
            metrics.record(Duration::from_micros(micros));
            samples.push(micros);
        }
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.count, samples.len() as u64);
        assert_eq!(snapshot.max_us, samples.iter().copied().max().unwrap());
        let mut counts = [0u64; BOUNDS_US.len()];
        for &micros in &samples {
            let index = BOUNDS_US.iter().position(|&bound| micros <= bound).unwrap();
            counts[index] += 1;
        }
        for (field, percent) in [
            (snapshot.p50_us, 50),
            (snapshot.p95_us, 95),
            (snapshot.p99_us, 99),
        ] {
            assert_eq!(
                field,
                oracle(&counts, samples.len() as u64, percent, snapshot.max_us)
            );
        }
    }
}
