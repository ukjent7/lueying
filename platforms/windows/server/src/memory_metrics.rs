//! 零文本聚合观测(规格 6.5)。
//!
//! 这里只允许计数、固定枚举类别与固定分桶。任何正文、原始拼音、候选、
//! 提交内容、路径、窗口标题、聊天对象、用户记忆向量、具体作用域名称或
//! 可反推内容的稳定哈希都不进入本模块:所有接口只接受数字与固定枚举。
//!
//! [`MemoryMetrics`] 是运行期累加器;[`MemoryMetricsSnapshot`] 是可直接
//! 序列化的冻结快照。两者都按规格字段提供 `#[serde(default)]`,旧诊断
//! 日志缺字段时按 0/空桶读取,不会因为字段增加而拒绝历史数据。
//!
//! 采集与整理的计数以 [`MemoryService::stats`] 为唯一来源:
//! [`MemoryMetrics::observe_service`] 做增量同步,重复调用不会重复计数。
//! 宿主侧的 ACK、延迟、评分超时等事件不在服务统计里,由专门的
//! `record_*` 方法逐个登记;同一事实不要既走服务同步又手工加一遍。

use std::collections::BTreeMap;
use std::ops::Deref;

use serde::{Deserialize, Serialize};

use crate::memory_service::MemoryService;

/// 撤回延迟分桶上界(毫秒)。
///
/// 前七档是「小于上界」,最后一档是「大于等于 5000ms」。
pub const WITHDRAWAL_LATENCY_BOUNDS_MS: [u64; 7] = [10, 50, 100, 250, 500, 1_000, 5_000];
/// 撤回延迟固定分桶数。
pub const WITHDRAWAL_LATENCY_BUCKETS: usize = WITHDRAWAL_LATENCY_BOUNDS_MS.len() + 1;

/// 单次查询命中记忆条数的分桶上界。
///
/// 各档依次是 0、1、2、3..=4、5..=8、9 及以上。
pub const MEMORY_HIT_BOUNDS: [u64; 5] = [1, 2, 3, 5, 9];
/// 记忆命中固定分桶数。
pub const MEMORY_HIT_BUCKETS: usize = MEMORY_HIT_BOUNDS.len() + 1;

/// 索引规模分桶上界(条数)。
///
/// 各档依次是 0..=15、16..=63、64..=255、256..=1023、
/// 1024..=4095、4096..=16383、16384 及以上。
pub const INDEX_SIZE_BOUNDS: [u64; 6] = [16, 64, 256, 1_024, 4_096, 16_384];
/// 索引规模固定分桶数。
pub const INDEX_SIZE_BUCKETS: usize = INDEX_SIZE_BOUNDS.len() + 1;

/// 捕获被拒绝的固定原因。
///
/// 这些字符串是枚举常量,不是用户数据。扩散到日志时也只能出现这些名字。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureDenyReason {
    /// `Private` / `Unknown` 等受限隐私范围。
    Privacy,
    /// 敏感内容:大段文本、URL、邮箱、手机号、验证码、代码/密钥等。
    Sensitive,
    /// Inbox 达到硬上限。
    QueueOverload,
    /// 宿主没有给出写回证明:失败、取消、模糊或超过确认窗口。
    Unconfirmed,
    /// 旧代次/旧生命周期事件。
    StaleGeneration,
    /// 存储已 fail-safe 关闭。
    Closed,
    /// 同一提交的重复事件。
    Duplicate,
    /// 结构不完整或超出长度上限。
    Invalid,
    /// 应用/用户配置禁学。
    LearningDisabled,
}

impl CaptureDenyReason {
    /// 固定诊断名;与 serde 输出保持一致。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Privacy => "privacy",
            Self::Sensitive => "sensitive",
            Self::QueueOverload => "queue_overload",
            Self::Unconfirmed => "unconfirmed",
            Self::StaleGeneration => "stale_generation",
            Self::Closed => "closed",
            Self::Duplicate => "duplicate",
            Self::Invalid => "invalid",
            Self::LearningDisabled => "learning_disabled",
        }
    }
}

/// 个人记忆涉及的固定作用域类别;绝不记录具体作用域名称或标题。
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ScopeClass {
    /// 没有任何记忆条目。
    #[default]
    None,
    /// 只有全局基础词汇。
    Global,
    /// 只有分域记忆。
    Domain,
    /// 全局与分域同时存在。
    Mixed,
}

/// 可直接落盘/上报的零文本聚合快照。
///
/// 所有字段都带 `#[serde(default)]`;反序列化历史日志时缺失字段按默认值处理。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryMetricsSnapshot {
    /// 成功进入稳定队列的捕获事件数。
    #[serde(default)]
    pub capture_accepted: u64,
    /// 按固定原因分类的捕获拒绝数。
    #[serde(default)]
    pub capture_denied_by_reason: BTreeMap<CaptureDenyReason, u64>,
    /// 宿主确认写回并只执行一次的 ACK 数。
    #[serde(default)]
    pub ack_applied: u64,
    /// 写回失败、取消或过期的 ACK 数。
    #[serde(default)]
    pub ack_failed: u64,
    /// 同一写回被多路径确认、无法判断哪一份生效的 ACK 数。
    #[serde(default)]
    pub ack_ambiguous: u64,
    /// 撤回/删除/清空控制命令数(由服务统计同步)。
    #[serde(default)]
    pub withdraw_count: u64,
    /// 撤回从发出到生效的固定延迟分桶。
    #[serde(default)]
    pub withdrawal_latency_buckets: [u64; WITHDRAWAL_LATENCY_BUCKETS],
    /// 采样时刻的稳定 Inbox 深度。
    #[serde(default)]
    pub inbox_depth: u64,
    /// 被丢弃的捕获事件总数,恒等于各拒绝原因计数之和。
    #[serde(default)]
    pub dropped_events: u64,
    /// 索引规模固定分桶,见 [`INDEX_SIZE_BOUNDS`]。
    #[serde(default)]
    pub index_size_bucket: u8,
    /// 采样时刻的不可变记忆修订号。
    #[serde(default)]
    pub snapshot_revision: u64,
    /// 每次查询命中记忆条数的固定分桶,见 [`MEMORY_HIT_BOUNDS`]。
    #[serde(default)]
    pub memory_hit_buckets: [u64; MEMORY_HIT_BUCKETS],
    /// 记忆涉及的作用域类别,不含任何名称。
    #[serde(default)]
    pub scope_class: ScopeClass,
    /// 评分超过预算而放弃的次数。
    #[serde(default)]
    pub score_timeout: u64,
    /// 过期结果被丢弃的次数。
    #[serde(default)]
    pub stale_result: u64,
    /// 隐私切换导致个人记忆重置的次数。
    #[serde(default)]
    pub privacy_reset: u64,
    /// 采样时刻是否允许暴露个人记忆。
    #[serde(default)]
    pub expose_enabled: bool,
    /// 采样时刻存储是否仍可写。
    #[serde(default)]
    pub storage_enabled: bool,
}

impl MemoryMetricsSnapshot {
    /// 指定原因的拒绝数。
    pub fn denied_by(&self, reason: CaptureDenyReason) -> u64 {
        self.capture_denied_by_reason
            .get(&reason)
            .copied()
            .unwrap_or(0)
    }

    /// 所有拒绝原因的总数。
    pub fn denied_total(&self) -> u64 {
        self.capture_denied_by_reason.values().copied().sum()
    }

    /// 撤回延迟样本总数。
    pub fn withdrawal_latency_total(&self) -> u64 {
        self.withdrawal_latency_buckets.iter().copied().sum()
    }

    /// 查询样本总数。
    pub fn memory_hit_total(&self) -> u64 {
        self.memory_hit_buckets.iter().copied().sum()
    }
}

/// 运行期零文本聚合累加器。
///
/// 序列化时与 [`MemoryMetricsSnapshot`] 完全同形;内部同步游标不落盘。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct MemoryMetrics {
    /// 与 [`MemoryMetricsSnapshot`] 同形的全部计数与分桶。
    #[serde(flatten)]
    counts: MemoryMetricsSnapshot,
    /// 服务累计值同步游标;只在本进程内有效,不落盘。
    #[serde(skip)]
    synced: ServiceCursor,
}

impl Deref for MemoryMetrics {
    type Target = MemoryMetricsSnapshot;

    fn deref(&self) -> &Self::Target {
        &self.counts
    }
}

impl MemoryMetrics {
    /// 空累加器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从服务当前累计值构造一份完整快照,不保留历史宿主侧计数。
    pub fn from_service(service: &MemoryService) -> Self {
        let mut metrics = Self::new();
        metrics.observe_service(service);
        metrics
    }

    /// 冻结当前计数。
    pub fn snapshot(&self) -> MemoryMetricsSnapshot {
        self.counts.clone()
    }

    /// 消费累加器并返回快照。
    pub fn into_snapshot(self) -> MemoryMetricsSnapshot {
        self.counts
    }

    /// 增量同步 [`MemoryService`] 的累计统计。
    ///
    /// 服务侧只有累计值,这里保存上次看到的游标并只加差值;因此可以按
    /// 任意频率调用,重复调用不会重复计数。
    pub fn observe_service(&mut self, service: &MemoryService) {
        let stats = service.stats();

        let accepted = take_delta(&mut self.synced.stable_enqueued, stats.stable_enqueued);
        self.counts.capture_accepted = self.counts.capture_accepted.saturating_add(accepted);

        let overload = take_delta(
            &mut self.synced.stable_dropped_overload,
            stats.stable_dropped_overload,
        );
        let sensitive = take_delta(&mut self.synced.sensitive_dropped, stats.sensitive_dropped);
        let duplicate = take_delta(&mut self.synced.duplicate_dropped, stats.duplicate_dropped);
        let invalid = take_delta(&mut self.synced.invalid_dropped, stats.invalid_dropped);
        let closed = take_delta(&mut self.synced.closed_rejections, stats.closed_rejections);
        for (reason, delta) in [
            (CaptureDenyReason::QueueOverload, overload),
            (CaptureDenyReason::Sensitive, sensitive),
            (CaptureDenyReason::Duplicate, duplicate),
            (CaptureDenyReason::Invalid, invalid),
            (CaptureDenyReason::Closed, closed),
        ] {
            self.add_denied(reason, delta);
        }

        let revocations = take_delta(&mut self.synced.revocations, stats.revocations);
        let deletions = take_delta(&mut self.synced.word_deletions, stats.word_deletions);
        let scopes = take_delta(&mut self.synced.scope_deletions, stats.scope_deletions);
        let clears = take_delta(&mut self.synced.clears, stats.clears);
        self.counts.withdraw_count = self
            .counts
            .withdraw_count
            .saturating_add(revocations)
            .saturating_add(deletions)
            .saturating_add(scopes)
            .saturating_add(clears);

        let snapshots = service.snapshots();
        self.counts.inbox_depth = service.inbox_depth() as u64;
        self.counts.index_size_bucket = index_size_bucket(snapshots.entry_count() as u64);
        self.counts.snapshot_revision = service.memory_revision().0;
        self.counts.scope_class = scope_class(&snapshots);
        self.counts.expose_enabled = service.exposed();
        self.counts.storage_enabled = service.storage_enabled();
    }

    /// 登记一次宿主侧捕获拒绝。同时累加 `dropped_events`。
    pub fn record_capture_denied(&mut self, reason: CaptureDenyReason) {
        self.add_denied(reason, 1);
    }

    /// 登记一次成功写回确认。
    pub fn record_ack_applied(&mut self) {
        self.counts.ack_applied = self.counts.ack_applied.saturating_add(1);
    }

    /// 登记一次写回失败/取消/过期。
    pub fn record_ack_failed(&mut self) {
        self.counts.ack_failed = self.counts.ack_failed.saturating_add(1);
    }

    /// 登记一次无法判定归属的写回确认。
    pub fn record_ack_ambiguous(&mut self) {
        self.counts.ack_ambiguous = self.counts.ack_ambiguous.saturating_add(1);
    }

    /// 登记一次撤回延迟;撤回次数本身由服务统计同步。
    pub fn record_withdrawal_latency_ms(&mut self, latency_ms: u64) {
        let bucket = withdrawal_latency_bucket(latency_ms);
        if let Some(slot) = self.counts.withdrawal_latency_buckets.get_mut(bucket) {
            *slot = slot.saturating_add(1);
        }
    }

    /// 登记一次查询命中的记忆条数。
    pub fn record_memory_hits(&mut self, hits: u64) {
        let bucket = memory_hit_bucket(hits);
        if let Some(slot) = self.counts.memory_hit_buckets.get_mut(bucket) {
            *slot = slot.saturating_add(1);
        }
    }

    /// 登记一次评分超时。
    pub fn record_score_timeout(&mut self) {
        self.counts.score_timeout = self.counts.score_timeout.saturating_add(1);
    }

    /// 登记一次过期结果丢弃。
    pub fn record_stale_result(&mut self) {
        self.counts.stale_result = self.counts.stale_result.saturating_add(1);
    }

    /// 登记一次隐私切换导致的记忆重置。
    pub fn record_privacy_reset(&mut self) {
        self.counts.privacy_reset = self.counts.privacy_reset.saturating_add(1);
    }

    fn add_denied(&mut self, reason: CaptureDenyReason, delta: u64) {
        if delta == 0 {
            return;
        }
        let slot = self
            .counts
            .capture_denied_by_reason
            .entry(reason)
            .or_insert(0);
        *slot = slot.saturating_add(delta);
        self.counts.dropped_events = self.counts.dropped_events.saturating_add(delta);
    }
}

/// 服务累计值游标;只用于增量同步,不序列化。
#[derive(Clone, Copy, Debug, Default)]
struct ServiceCursor {
    stable_enqueued: u64,
    stable_dropped_overload: u64,
    sensitive_dropped: u64,
    duplicate_dropped: u64,
    invalid_dropped: u64,
    closed_rejections: u64,
    revocations: u64,
    word_deletions: u64,
    scope_deletions: u64,
    clears: u64,
}

fn take_delta(cursor: &mut u64, now: u64) -> u64 {
    let delta = now.saturating_sub(*cursor);
    *cursor = now;
    delta
}

/// 撤回延迟(毫秒)落到哪个固定桶。
pub fn withdrawal_latency_bucket(latency_ms: u64) -> usize {
    WITHDRAWAL_LATENCY_BOUNDS_MS
        .iter()
        .position(|&bound| latency_ms < bound)
        .unwrap_or(WITHDRAWAL_LATENCY_BOUNDS_MS.len())
}

/// 单次查询命中数落到哪个固定桶。
pub fn memory_hit_bucket(hits: u64) -> usize {
    match hits {
        0 => 0,
        1 => 1,
        2 => 2,
        3..=4 => 3,
        5..=8 => 4,
        _ => 5,
    }
}

/// 索引条数落到哪个固定桶。
pub fn index_size_bucket(entries: u64) -> u8 {
    INDEX_SIZE_BOUNDS
        .iter()
        .position(|&bound| entries < bound)
        .unwrap_or(INDEX_SIZE_BOUNDS.len()) as u8
}

/// 只按「是否有全局条目 / 是否有分域条目」归类,不读取任何名称。
fn scope_class(snapshots: &lueying_memory::consolidate::IndexSnapshot) -> ScopeClass {
    let global = !snapshots.global().is_empty();
    let domain = snapshots
        .domain_ids()
        .any(|id| snapshots.domain(id).is_some_and(|index| !index.is_empty()));
    match (global, domain) {
        (false, false) => ScopeClass::None,
        (true, false) => ScopeClass::Global,
        (false, true) => ScopeClass::Domain,
        (true, true) => ScopeClass::Mixed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lueying_memory::consolidate::{MemoryFact, StableEvent};
    use lueying_memory::event::{CommitId, MemoryScope};

    const NOW: u64 = 1_900_000_000;

    fn commit(counter: u64) -> CommitId {
        CommitId {
            instance: 0x5eed,
            counter,
        }
    }

    fn word_event(counter: u64, key: &str, word: &str) -> StableEvent {
        StableEvent::new(
            commit(counter),
            1,
            MemoryScope::Global,
            NOW + counter,
            vec![MemoryFact::Word {
                key: key.to_owned(),
                word: word.to_owned(),
            }],
        )
    }

    /// 递归检查 JSON:除固定枚举值外不允许任何字符串叶子。
    fn assert_numeric_shape(value: &serde_json::Value, path: &str) {
        match value {
            serde_json::Value::Object(map) => {
                if path.ends_with("capture_denied_by_reason") {
                    let allowed = [
                        "privacy",
                        "sensitive",
                        "queue_overload",
                        "unconfirmed",
                        "stale_generation",
                        "closed",
                        "duplicate",
                        "invalid",
                        "learning_disabled",
                    ];
                    for (key, value) in map {
                        assert!(allowed.contains(&key.as_str()), "未知拒绝原因 {key}");
                        assert!(value.is_u64(), "拒绝计数必须是整数");
                    }
                } else {
                    for (key, value) in map {
                        assert!(!key.is_empty());
                        assert_numeric_shape(value, key);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    assert!(item.is_u64(), "分桶数组只能是整数");
                }
            }
            serde_json::Value::String(text) => {
                let allowed = ["none", "global", "domain", "mixed"];
                assert!(
                    allowed.contains(&text.as_str()),
                    "只允许固定作用域枚举,出现文本字段 {text:?}"
                );
            }
            serde_json::Value::Number(_) | serde_json::Value::Bool(_) | serde_json::Value::Null => {
            }
        }
    }

    #[test]
    fn snapshot_json_has_no_text_payload() {
        let mut metrics = MemoryMetrics::new();
        metrics.record_capture_denied(CaptureDenyReason::Privacy);
        metrics.record_capture_denied(CaptureDenyReason::Sensitive);
        metrics.record_ack_applied();
        metrics.record_ack_failed();
        metrics.record_ack_ambiguous();
        metrics.record_withdrawal_latency_ms(7);
        metrics.record_memory_hits(3);
        metrics.record_score_timeout();
        metrics.record_stale_result();
        metrics.record_privacy_reset();

        let text = serde_json::to_string(&metrics.snapshot()).unwrap();
        for forbidden in ["你好", "nihao", "C:\\", "http", "user@", "候选", "标题"] {
            assert!(
                !text.contains(forbidden),
                "诊断 JSON 不得包含 {forbidden:?}"
            );
        }
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_numeric_shape(&value, "root");
    }

    #[test]
    fn json_defaults_and_roundtrip() {
        let snapshot: MemoryMetricsSnapshot = serde_json::from_str("{}").unwrap();
        assert_eq!(snapshot, MemoryMetricsSnapshot::default());
        assert!(snapshot.capture_denied_by_reason.is_empty());
        assert_eq!(snapshot.scope_class, ScopeClass::None);

        let metrics: MemoryMetrics = serde_json::from_str("{}").unwrap();
        assert_eq!(metrics.snapshot(), MemoryMetricsSnapshot::default());

        let mut metrics = MemoryMetrics::new();
        metrics.record_capture_denied(CaptureDenyReason::QueueOverload);
        metrics.record_memory_hits(9);
        metrics.record_withdrawal_latency_ms(5_000);
        let text = serde_json::to_string(&metrics).unwrap();
        let decoded: MemoryMetrics = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded.snapshot(), metrics.snapshot());
        // 同步游标不落盘,反序列化后从 0 开始;重新观察服务仍按累计值补齐。
        assert_eq!(decoded.synced.stable_enqueued, 0);
    }

    #[test]
    fn fixed_buckets_cover_every_boundary() {
        let latency = [
            (0, 0),
            (9, 0),
            (10, 1),
            (49, 1),
            (50, 2),
            (99, 2),
            (100, 3),
            (249, 3),
            (250, 4),
            (499, 4),
            (500, 5),
            (999, 5),
            (1_000, 6),
            (4_999, 6),
            (5_000, 7),
            (u64::MAX, 7),
        ];
        for (ms, bucket) in latency {
            assert_eq!(withdrawal_latency_bucket(ms), bucket, "{ms}ms");
        }

        let hits = [
            (0, 0),
            (1, 1),
            (2, 2),
            (3, 3),
            (4, 3),
            (5, 4),
            (8, 4),
            (9, 5),
            (100, 5),
        ];
        for (count, bucket) in hits {
            assert_eq!(memory_hit_bucket(count), bucket, "{count} 次命中");
        }

        let sizes = [
            (0, 0),
            (15, 0),
            (16, 1),
            (63, 1),
            (64, 2),
            (255, 2),
            (256, 3),
            (1_023, 3),
            (1_024, 4),
            (4_095, 4),
            (4_096, 5),
            (16_383, 5),
            (16_384, 6),
            (1_000_000, 6),
        ];
        for (entries, bucket) in sizes {
            assert_eq!(index_size_bucket(entries), bucket, "{entries} 条");
        }
    }

    #[test]
    fn bucket_counters_are_accurate() {
        let mut metrics = MemoryMetrics::new();
        for (ms, expected) in [
            (0u64, [1u64, 0, 0, 0, 0, 0, 0, 0]),
            (10, [1, 1, 0, 0, 0, 0, 0, 0]),
            (5_000, [1, 1, 0, 0, 0, 0, 0, 1]),
        ] {
            metrics.record_withdrawal_latency_ms(ms);
            assert_eq!(metrics.withdrawal_latency_buckets, expected);
        }
        for hits in [0u64, 1, 3, 4, 5, 8, 9, 20] {
            metrics.record_memory_hits(hits);
        }
        assert_eq!(metrics.memory_hit_buckets, [1, 1, 0, 2, 2, 2]);
        assert_eq!(metrics.memory_hit_total(), 8);

        metrics.record_capture_denied(CaptureDenyReason::Privacy);
        metrics.record_capture_denied(CaptureDenyReason::Privacy);
        metrics.record_capture_denied(CaptureDenyReason::LearningDisabled);
        assert_eq!(metrics.denied_by(CaptureDenyReason::Privacy), 2);
        assert_eq!(metrics.denied_total(), 3);
        assert_eq!(metrics.dropped_events, 3);
    }

    #[test]
    fn observing_service_is_incremental_and_maps_reasons() {
        let mut service = MemoryService::new();
        assert_eq!(
            service.enqueue_stable(word_event(1, "ni", "你")),
            lueying_memory::consolidate::EnqueueOutcome::Queued
        );
        assert_eq!(
            service.enqueue_stable(word_event(1, "ni", "你")),
            lueying_memory::consolidate::EnqueueOutcome::Duplicate
        );
        let mut sensitive = word_event(2, "ni", "user@example.com");
        sensitive.facts = vec![MemoryFact::Word {
            key: "ni".to_owned(),
            word: "user@example.com".to_owned(),
        }];
        assert_eq!(
            service.enqueue_stable(sensitive),
            lueying_memory::consolidate::EnqueueOutcome::Sensitive
        );
        service.step_consolidation(lueying_memory::consolidate::MAX_STABLE_QUEUE);

        let mut metrics = MemoryMetrics::from_service(&service);
        assert_eq!(metrics.capture_accepted, 1);
        assert_eq!(metrics.denied_by(CaptureDenyReason::Duplicate), 1);
        assert_eq!(metrics.denied_by(CaptureDenyReason::Sensitive), 1);
        assert_eq!(metrics.dropped_events, 2);
        assert_eq!(metrics.scope_class, ScopeClass::Global);
        assert_eq!(metrics.index_size_bucket, index_size_bucket(1));
        assert_eq!(metrics.snapshot_revision, service.memory_revision().0);
        assert!(metrics.expose_enabled);
        assert!(metrics.storage_enabled);
        assert_eq!(metrics.inbox_depth, 0);

        // 重复同步不重复计数;只有新发生的控制命令才进入撤回计数。
        metrics.observe_service(&service);
        assert_eq!(metrics.capture_accepted, 1);
        assert_eq!(metrics.dropped_events, 2);
        assert_eq!(metrics.withdraw_count, 0);

        service.enqueue_revoke(commit(1));
        service.step_consolidation(lueying_memory::consolidate::MAX_STABLE_QUEUE);
        metrics.observe_service(&service);
        assert_eq!(metrics.withdraw_count, 1);
        assert_eq!(metrics.snapshot_revision, service.memory_revision().0);
        assert_eq!(metrics.scope_class, ScopeClass::None);
    }

    #[test]
    fn scope_class_never_names_a_scope() {
        let mut service = MemoryService::new();
        service.enqueue_stable(StableEvent::new(
            commit(1),
            1,
            MemoryScope::Global,
            NOW,
            vec![MemoryFact::Word {
                key: "ni".to_owned(),
                word: "你".to_owned(),
            }],
        ));
        service.step_consolidation(lueying_memory::consolidate::MAX_STABLE_QUEUE);
        assert_eq!(
            MemoryMetrics::from_service(&service).scope_class,
            ScopeClass::Global
        );

        let mut service = MemoryService::new();
        service.enqueue_stable(StableEvent::new(
            commit(2),
            1,
            MemoryScope::Domain(lueying_memory::event::ScopeId(0x0d)),
            NOW,
            vec![MemoryFact::Word {
                key: "ni".to_owned(),
                word: "你".to_owned(),
            }],
        ));
        service.step_consolidation(lueying_memory::consolidate::MAX_STABLE_QUEUE);
        let metrics = MemoryMetrics::from_service(&service);
        assert_eq!(metrics.scope_class, ScopeClass::Domain);
        let text = serde_json::to_string(&metrics).unwrap();
        assert!(!text.contains("0d"), "不得出现具体作用域标识");
    }
}
