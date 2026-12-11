//! Bounded, in-memory associations between confirmed words and pre-commit LM context.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::time::Instant;

pub const CAPACITY: usize = 1024;
pub const DIMENSIONS: usize = 64;

// Two standard deviations of the cosine between independent isotropic unit vectors in 64D.
const SIMILARITY_FLOOR: f32 = 2.0 / 8.0;
// Match the engine's recent-pick time scale.
const HALF_LIFE_SECS: f32 = 1800.0;

#[derive(Clone, Copy)]
struct Projection {
    values: [i8; DIMENSIONS],
    inv_norm: f32,
}

impl Projection {
    fn new(hidden: &[f32]) -> Option<Self> {
        // Disjoint, signed buckets give 64 orthogonal rows of equal norm at width 256.
        let mut projected = [0.0f32; DIMENSIONS];
        for (i, &value) in hidden.iter().enumerate() {
            // SplitMix64 finalizer supplies deterministic signs without model weights.
            let mut bits = (i as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
            bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            let signed = if bits >> 63 == 0 { value } else { -value };
            projected[i % DIMENSIONS] += signed;
        }
        let peak = projected.iter().fold(0.0f32, |peak, x| peak.max(x.abs()));
        if peak == 0.0 || !peak.is_finite() || projected.iter().any(|x| !x.is_finite()) {
            return None;
        }
        let values = projected.map(|value| (value / peak * 127.0).round() as i8);
        let norm_sq: i32 = values.iter().map(|&value| i32::from(value).pow(2)).sum();
        Some(Self {
            values,
            inv_norm: (norm_sq as f32).sqrt().recip(),
        })
    }

    fn cosine(&self, other: &Self) -> f32 {
        let dot: i32 = self
            .values
            .iter()
            .zip(&other.values)
            .map(|(&a, &b)| i32::from(a) * i32::from(b))
            .sum();
        (dot as f32 * self.inv_norm * other.inv_norm).clamp(-1.0, 1.0)
    }
}

struct Entry {
    event_id: u64,
    word_key: u64,
    projected: Projection,
    timestamp: u32,
    weight: f32,
}

const _: () = assert!(std::mem::size_of::<Entry>() * CAPACITY <= 96 * 1024);

/// Fixed-capacity session memory. Word and key pairs are stored as keyed fingerprints
/// so long strings cannot increase the memory footprint.
pub struct NeuralCache {
    entries: VecDeque<Entry>,
    fingerprints: RandomState,
    origin: Option<Instant>,
}

impl Default for NeuralCache {
    fn default() -> Self {
        Self {
            entries: VecDeque::with_capacity(CAPACITY),
            fingerprints: RandomState::new(),
            origin: None,
        }
    }
}

impl NeuralCache {
    /// Record the confirmed word with its normalized input prefix and pre-commit hidden state.
    pub fn record(
        &mut self,
        event_id: u64,
        word: &str,
        key_prefix: &str,
        hidden: &[f32],
        now: Instant,
        weight: f32,
    ) -> bool {
        if word.is_empty() || key_prefix.is_empty() || !weight.is_finite() || weight <= 0.0 {
            return false;
        }
        let Some(projected) = Projection::new(hidden) else {
            return false;
        };
        let word_key = self.fingerprints.hash_one((key_prefix, word));
        self.withdraw(event_id);
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
        }
        let origin = *self.origin.get_or_insert(now);
        self.entries.push_back(Entry {
            event_id,
            word_key,
            projected,
            timestamp: seconds_since(origin, now),
            weight: weight.min(1.0),
        });
        true
    }

    pub fn withdraw(&mut self, event_id: u64) {
        self.entries.retain(|entry| entry.event_id != event_id);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.origin = None;
        self.fingerprints = RandomState::new();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return additive log-score boosts, in candidate order, for this normalized input prefix.
    pub fn score_candidates(
        &self,
        query_hidden: &[f32],
        key_prefix: &str,
        candidates: &[&str],
        now: Instant,
    ) -> Vec<f32> {
        self.score_iter(query_hidden, key_prefix, candidates.iter().copied(), now)
    }

    pub(crate) fn score_iter<'a>(
        &self,
        query_hidden: &[f32],
        key_prefix: &str,
        candidates: impl ExactSizeIterator<Item = &'a str> + Clone,
        now: Instant,
    ) -> Vec<f32> {
        let mut boosts = vec![0.0; candidates.len()];
        let Some(origin) = self
            .origin
            .filter(|_| !self.is_empty() && !key_prefix.is_empty())
        else {
            return boosts;
        };
        let Some(query) = Projection::new(query_hidden) else {
            return boosts;
        };
        let mut matches = HashMap::with_capacity(candidates.len());
        for word in candidates.clone() {
            matches.insert(self.fingerprints.hash_one((key_prefix, word)), 0.0f32);
        }
        let timestamp = seconds_since(origin, now);
        for entry in &self.entries {
            if let Some(mass) = matches.get_mut(&entry.word_key) {
                let similarity = query.cosine(&entry.projected);
                if similarity > SIMILARITY_FLOOR {
                    let age = timestamp.saturating_sub(entry.timestamp) as f32;
                    let decay = (-age / HALF_LIFE_SECS).exp2();
                    *mass += entry.weight * decay * (similarity - SIMILARITY_FLOOR).exp_m1();
                }
            }
        }
        for (boost, word) in boosts.iter_mut().zip(candidates) {
            *boost = matches[&self.fingerprints.hash_one((key_prefix, word))].ln_1p();
        }
        boosts
    }
}

fn seconds_since(origin: Instant, now: Instant) -> u32 {
    now.saturating_duration_since(origin)
        .as_secs()
        .min(u64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn frozen_model_memory_ablation() {
        use crate::lm::{Reranker, fixtures::topic_model};
        let model = Reranker::new(topic_model());
        let key = "shi";
        let candidates = ["是", "式", "事"];
        let now = Instant::now();
        let confirmations = [
            ("你你", key, "式", now),
            ("吗吗", key, "事", now + Duration::from_secs(30)),
            ("很很", "hen", "很", now + Duration::from_secs(60)),
            ("很好很", "hen", "很好", now + Duration::from_secs(90)),
        ];
        let vectors = confirmations.map(|(context, _, _, _)| model.neural_context(context));
        let mut full = NeuralCache::default();
        let mut placebo = NeuralCache::default();
        let replay = |cache: &NeuralCache, placebo: &NeuralCache, visible: usize, context, base| {
            let at = now + Duration::from_secs(if visible == 0 { 0 } else { 120 });
            let query = model.neural_context(context);
            let mut recent = [0.0; 3];
            for (i, word) in candidates.iter().enumerate() {
                let mass: f32 = confirmations[..visible]
                    .iter()
                    .filter(|(_, typed, confirmed, _)| *typed == key && confirmed == word)
                    .map(|(_, _, _, time)| {
                        let age = at.duration_since(*time).as_secs_f32();
                        (-age / HALF_LIFE_SECS).exp2() * (1.0 - SIMILARITY_FLOOR).exp_m1()
                    })
                    .sum();
                recent[i] = mass.ln_1p();
            }
            [
                winner(base, &[0.0; 3]),
                winner(base, &recent),
                winner(
                    base,
                    &cache.score_candidates(&query.values, key, &candidates, at),
                ),
                winner(
                    base,
                    &placebo.score_candidates(&query.values, key, &candidates, at),
                ),
            ]
        };
        let close = [0.0, -0.30, -0.30];
        assert_eq!(replay(&full, &placebo, 0, "你好", close), [0; 4]);
        for (id, (_, key, word, at)) in confirmations.into_iter().enumerate() {
            // Swap stored vectors, not coordinates, queries, event labels, keys or timestamps.
            assert!(full.record(id as u64, word, key, &vectors[id].values, at, 1.0));
            assert!(placebo.record(id as u64, word, key, &vectors[id ^ 2].values, at, 1.0));
        }
        let first = replay(&full, &placebo, 4, "你好", close);
        let second = replay(&full, &placebo, 4, "吗我", close);
        assert_eq!(first, [0, 2, 1, 0]);
        assert_eq!(second, [0, 2, 2, 0]);
        let correct = std::array::from_fn::<_, 4, _>(|arm| {
            usize::from(first[arm] == 1) + usize::from(second[arm] == 2)
        });
        assert_eq!(correct, [0, 1, 2, 0]);

        let unrelated = replay(&full, &placebo, 4, "很很", close);
        assert_eq!(unrelated[2], 0);
        assert_eq!(
            replay(&full, &placebo, 4, "你好", [0.0, -1.0, -1.0]),
            [0; 4]
        );
        let query = model.neural_context("你好");
        let at = now + Duration::from_secs(120);
        assert_eq!(
            placebo.score_candidates(&query.values, key, &candidates, at),
            [0.0; 3]
        );
        assert_eq!(
            full.score_candidates(&model.neural_context("很很").values, key, &candidates, at),
            [0.0; 3]
        );
        full.withdraw(0);
        assert_eq!(
            full.score_candidates(&query.values, key, &candidates, at),
            [0.0; 3]
        );
        assert!(!full.is_empty());
        full.clear();
        let second_query = model.neural_context("吗我");
        assert_eq!(
            full.score_candidates(&second_query.values, key, &candidates, at),
            [0.0; 3]
        );
    }

    fn winner(base: [f32; 3], boost: &[f32]) -> usize {
        base.into_iter()
            .zip(boost)
            .enumerate()
            .max_by(|(_, (a, x)), (_, (b, y))| (a + *x).total_cmp(&(b + *y)))
            .unwrap()
            .0
    }

    #[test]
    fn context_similarity_and_key_gate_the_decaying_boost() {
        let mut hidden = [0.0; 256];
        for (index, value) in hidden.iter_mut().take(32).enumerate() {
            *value = index as f32 + 1.0;
        }
        let mut shuffled = hidden;
        shuffled.rotate_right(32);
        let now = Instant::now();
        let mut cache = NeuralCache::default();
        assert!(cache.record(1, "公司", "gongsi", &hidden, now, 1.0));
        let score =
            |hidden, key, time| cache.score_candidates(hidden, key, &["公司", "公私"], time);
        let hit = score(&hidden, "gongsi", now);
        assert!(hit[0] > 0.5);
        assert_eq!(hit[1], 0.0);
        assert_eq!(score(&shuffled, "gongsi", now), [0.0, 0.0]);
        assert_eq!(score(&hidden, "gongshi", now), [0.0, 0.0]);
        let later = score(&hidden, "gongsi", now + Duration::from_secs(1800));
        assert!(later[0] > 0.0 && later[0] < hit[0]);
        cache.withdraw(1);
        assert_eq!(
            cache.score_candidates(&hidden, "gongsi", &["公司"], now),
            [0.0]
        );
        assert!(cache.record(2, "公司", "gongsi", &hidden, now, 1.0));
        cache.clear();
        assert_eq!(
            cache.score_candidates(&hidden, "gongsi", &["公司"], now),
            [0.0]
        );
    }

    #[test]
    fn evicts_oldest_event_without_growing_and_preserves_duplicates() {
        let now = Instant::now();
        let hidden = [1.0; 256];
        let mut cache = NeuralCache::default();
        for event_id in 0..=CAPACITY as u64 {
            let word = if event_id == 0 { "old" } else { "new" };
            assert!(cache.record(event_id, word, "key", &hidden, now, 1.0));
        }
        assert_eq!(cache.entries.len(), CAPACITY);
        assert_eq!(
            cache.entries.capacity() * std::mem::size_of::<Entry>(),
            96 * 1024
        );
        assert_eq!(cache.entries.front().unwrap().event_id, 1);
        cache.withdraw(1);
        let scores = cache.score_candidates(&hidden, "key", &["old", "new", "new"], now);
        assert_eq!(scores[0], 0.0);
        assert!(scores[1] > 0.0);
        assert_eq!(scores[1], scores[2]);
    }
}
