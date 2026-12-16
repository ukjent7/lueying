//! 同步重排的聚合计数。只在服务端保存数字,不保存候选文字或用户上下文。

use std::sync::atomic::{AtomicU64, Ordering};

use lueying_dict::gram::Gram;
use lueying_protocol::RankingStatus;

/// 每次按键重排都会经过的计数;所有会话共享一份。
#[derive(Debug, Default)]
pub struct RankingMetrics {
    requests: AtomicU64,
    eligible: AtomicU64,
    submitted: AtomicU64,
    completed: AtomicU64,
    applied: AtomicU64,
    queue_replaced: AtomicU64,
    skipped_private: AtomicU64,
    skipped_expanded: AtomicU64,
    skipped_budget: AtomicU64,
    stale_results: AtomicU64,
    right_context_available: AtomicU64,
    right_context_used: AtomicU64,
}

impl RankingMetrics {
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn request(&self) {
        Self::bump(&self.requests);
    }

    pub fn eligible(&self) {
        Self::bump(&self.eligible);
    }

    pub fn submitted(&self) {
        Self::bump(&self.submitted);
    }

    pub fn completed(&self) {
        Self::bump(&self.completed);
    }

    pub fn applied(&self) {
        Self::bump(&self.applied);
    }

    pub fn queue_replaced(&self, count: u64) {
        self.queue_replaced.fetch_add(count, Ordering::Relaxed);
    }

    pub fn skipped_private(&self) {
        Self::bump(&self.skipped_private);
    }

    pub fn skipped_expanded(&self) {
        Self::bump(&self.skipped_expanded);
    }

    pub fn skipped_budget(&self) {
        Self::bump(&self.skipped_budget);
    }

    pub fn stale_result(&self) {
        Self::bump(&self.stale_results);
    }

    pub fn right_context_available(&self) {
        Self::bump(&self.right_context_available);
    }

    pub fn right_context_used(&self) {
        Self::bump(&self.right_context_used);
    }

    /// 当前快照。`timeouts` 由延迟直方图持有,这里只合并,不重复计数。
    pub fn snapshot(&self, timeouts: u64) -> RankingStatus {
        RankingStatus {
            requests: self.requests.load(Ordering::Relaxed),
            eligible: self.eligible.load(Ordering::Relaxed),
            submitted: self.submitted.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
            applied: self.applied.load(Ordering::Relaxed),
            timeouts,
            queue_replaced: self.queue_replaced.load(Ordering::Relaxed),
            skipped_private: self.skipped_private.load(Ordering::Relaxed),
            skipped_expanded: self.skipped_expanded.load(Ordering::Relaxed),
            skipped_budget: self.skipped_budget.load(Ordering::Relaxed),
            stale_results: self.stale_results.load(Ordering::Relaxed),
            right_context_available: self.right_context_available.load(Ordering::Relaxed),
            right_context_used: self.right_context_used.load(Ordering::Relaxed),
            conditional_status: String::new(),
            conditional_revision: 0,
            conditional_index: String::new(),
            dict_source: String::new(),
            degraded_level: String::new(),
            asset_bundle: String::new(),
            memory_availability: String::new(),
            assets_manifest_status: String::new(),
        }
    }
}

/// 条件模型资产的聚合状态。只有诊断数字与固定标签,不含用户文本。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConditionalSummary {
    /// `conditional.bin`:loaded / missing / corrupt。
    pub status: &'static str,
    /// 已加载条件模型的内容修订;未加载为零。
    pub revision: u64,
    /// `conditional.lyci`:loaded / missing / corrupt。
    pub index: &'static str,
}

/// 从已加载的 `Gram` 汇总条件模型与索引状态;没有搭配表时均为缺失。
pub fn conditional_summary(gram: Option<&Gram>) -> ConditionalSummary {
    let Some(gram) = gram else {
        return ConditionalSummary {
            status: "missing",
            revision: 0,
            index: "missing",
        };
    };
    ConditionalSummary {
        status: gram.conditional_status().as_str(),
        revision: gram.conditional_revision().unwrap_or(0),
        index: gram.conditional_index_status().as_str(),
    }
}

/// 统一降级等级,与蓝图 17.5 的五个等级同名。
///
/// 保留旧的 `no_gram` 语义(搭配表缺失、重排仍在)以兼容既有调用与快照;
/// 新代码用 [`degraded_level_with_conditional`] 的 5 级标签。
pub fn degraded_level(dict_source: &str, gram: bool, rerank: bool) -> &'static str {
    if dict_source == "builtin" {
        "emergency"
    } else if !gram && !rerank {
        "dictionary_only"
    } else if !rerank {
        "no_neural"
    } else if !gram {
        "no_gram"
    } else {
        "full"
    }
}

/// 统一的 5 级生产降级标签(带有条件模型维度):
/// `full / no_neural / no_conditional / dictionary_only / emergency`。
///
/// 搭配表缺失时条件模型必然不可用,所以归入 `no_conditional`,不再单列
/// `no_gram`。
pub fn degraded_level_with_conditional(
    dict_source: &str,
    gram: bool,
    conditional_loaded: bool,
    rerank: bool,
) -> &'static str {
    crate::asset_manifest::ProductionDegradeLevel::from_availability(
        dict_source,
        gram,
        conditional_loaded,
        rerank,
    )
    .as_str()
}

/// 实际资产组合名,便于诊断时区分「缺搭配表」与「缺神经模型」。
pub fn asset_bundle(dict_source: &str, gram: bool, rerank: bool) -> &'static str {
    if dict_source == "builtin" {
        "emergency"
    } else if gram && rerank {
        "full"
    } else if !gram && !rerank {
        "dictionary_only"
    } else if !gram {
        "no_gram"
    } else {
        "no_rerank"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_and_levels_are_reported_without_text() {
        let metrics = RankingMetrics::default();
        metrics.request();
        metrics.eligible();
        metrics.submitted();
        metrics.completed();
        metrics.applied();
        metrics.queue_replaced(2);
        metrics.skipped_private();
        metrics.skipped_expanded();
        metrics.skipped_budget();
        metrics.stale_result();
        metrics.right_context_available();
        metrics.right_context_used();
        let status = metrics.snapshot(3);
        assert_eq!(status.requests, 1);
        assert_eq!(status.eligible, 1);
        assert_eq!(status.submitted, 1);
        assert_eq!(status.completed, 1);
        assert_eq!(status.applied, 1);
        assert_eq!(status.timeouts, 3);
        assert_eq!(status.queue_replaced, 2);
        assert_eq!(status.skipped_private, 1);
        assert_eq!(status.skipped_expanded, 1);
        assert_eq!(status.skipped_budget, 1);
        assert_eq!(status.stale_results, 1);
        assert_eq!(status.right_context_available, 1);
        assert_eq!(status.right_context_used, 1);
    }

    #[test]
    fn degradation_levels_follow_the_asset_matrix() {
        assert_eq!(degraded_level("pyd4", true, true), "full");
        assert_eq!(degraded_level("pyd4", false, true), "no_gram");
        assert_eq!(degraded_level("pyd4", true, false), "no_neural");
        assert_eq!(degraded_level("pyd4", false, false), "dictionary_only");
        assert_eq!(degraded_level("builtin", true, true), "emergency");
        assert_eq!(asset_bundle("pyd4", true, true), "full");
        assert_eq!(asset_bundle("pyd4", false, true), "no_gram");
        assert_eq!(asset_bundle("pyd4", true, false), "no_rerank");
        assert_eq!(asset_bundle("pyd4", false, false), "dictionary_only");
        assert_eq!(asset_bundle("builtin", true, true), "emergency");
    }

    /// 新的 5 级标签必须覆盖全矩阵;旧的 `no_gram` 不再出现在上报里。
    #[test]
    fn conditional_degradation_reports_five_levels() {
        assert_eq!(
            degraded_level_with_conditional("pyd4", true, true, true),
            "full"
        );
        assert_eq!(
            degraded_level_with_conditional("pyd4", true, true, false),
            "no_neural"
        );
        // 条件模型缺失但搭配表与重排都在。
        assert_eq!(
            degraded_level_with_conditional("pyd4", true, false, true),
            "no_conditional"
        );
        // 搭配表缺失、重排在:统一归入 no_conditional。
        assert_eq!(
            degraded_level_with_conditional("pyd4", false, false, true),
            "no_conditional"
        );
        assert_eq!(
            degraded_level_with_conditional("pyd4", false, false, false),
            "dictionary_only"
        );
        assert_eq!(
            degraded_level_with_conditional("tsv", true, true, false),
            "no_neural"
        );
        assert_eq!(
            degraded_level_with_conditional("builtin", true, true, true),
            "emergency"
        );
        assert_eq!(
            degraded_level_with_conditional("builtin", false, false, false),
            "emergency"
        );
        for (dict, gram, conditional, rerank) in [
            ("pyd4", true, true, true),
            ("pyd4", true, true, false),
            ("pyd4", true, false, true),
            ("pyd4", false, false, false),
            ("builtin", true, true, true),
        ] {
            let label = degraded_level_with_conditional(dict, gram, conditional, rerank);
            assert!(
                crate::asset_manifest::ProductionDegradeLevel::parse(label).is_some(),
                "{label} 不是统一 5 级标签"
            );
        }
    }

    fn temp_asset_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lueying-ranking-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn collocation_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"LYCL");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes
    }

    fn write_conditional(path: &std::path::Path) {
        use lueying_dict::conditional::{MAGIC, SLOT, char_key, checksum, slot};
        let key = char_key(&['一' as u16]);
        let slots = 9;
        let mut body = vec![0u8; slots * SLOT];
        let mut at = slot(key, slots);
        while body[at * SLOT..at * SLOT + 8] != [0; 8] {
            at = (at + 1) % slots;
        }
        body[at * SLOT..at * SLOT + 8].copy_from_slice(&key.to_le_bytes());
        body[at * SLOT + 8..at * SLOT + 10].copy_from_slice(&100i16.to_le_bytes());
        body[at * SLOT + 10..at * SLOT + 12].copy_from_slice(&0i16.to_le_bytes());
        let mut bytes = Vec::with_capacity(24 + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(slots as u64).to_le_bytes());
        bytes.extend_from_slice(&checksum(&body).to_le_bytes());
        bytes.extend_from_slice(&body);
        std::fs::write(path, &bytes).unwrap();
    }

    /// 条件模型与索引的缺失/损坏/加载状态都要汇总成稳定标签。
    #[test]
    fn conditional_summary_reports_model_and_index_states() {
        let dir = temp_asset_dir("conditional");
        let collocation = dir.join("collocation.bin");
        std::fs::write(&collocation, collocation_bytes()).unwrap();

        assert_eq!(
            conditional_summary(None),
            ConditionalSummary {
                status: "missing",
                revision: 0,
                index: "missing",
            }
        );

        let gram = Gram::open(&collocation).expect("open collocation");
        let missing = conditional_summary(Some(&gram));
        assert_eq!(missing.status, "missing");
        assert_eq!(missing.revision, 0);
        assert_eq!(missing.index, "missing");

        // 有 conditional.bin、没有 lyci。
        write_conditional(&dir.join("conditional.bin"));
        let gram = Gram::open(&collocation).expect("open collocation");
        let scalar = conditional_summary(Some(&gram));
        assert_eq!(scalar.status, "loaded");
        assert_ne!(scalar.revision, 0);
        assert_eq!(scalar.index, "missing");

        // 合法 lyci。
        let index = {
            let model = gram.conditional().expect("conditional");
            lueying_dict::conditional::index::build(model)
                .expect("build index")
                .0
        };
        std::fs::write(dir.join("conditional.lyci"), index).unwrap();
        let gram = Gram::open(&collocation).expect("open collocation");
        let indexed = conditional_summary(Some(&gram));
        assert_eq!(indexed.status, "loaded");
        assert_eq!(indexed.index, "loaded");

        // 损坏的 lyci:条件模型仍加载,索引降级。
        std::fs::write(dir.join("conditional.lyci"), b"LYCI\x01\x05\x00\x00").unwrap();
        let gram = Gram::open(&collocation).expect("open collocation");
        let corrupt_index = conditional_summary(Some(&gram));
        assert_eq!(corrupt_index.status, "loaded");
        assert_eq!(corrupt_index.index, "corrupt");

        // 损坏的 conditional.bin:整个条件模型降级,不 panic。
        let conditional = dir.join("conditional.bin");
        let mut bytes = std::fs::read(&conditional).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&conditional, bytes).unwrap();
        let gram = Gram::open(&collocation).expect("open collocation");
        let corrupt_model = conditional_summary(Some(&gram));
        assert_eq!(corrupt_model.status, "corrupt");
        assert_eq!(corrupt_model.revision, 0);
        assert_eq!(corrupt_model.index, "missing");

        let _ = std::fs::remove_dir_all(dir);
    }
}
