//! 解码热路径的基准计数器。默认构建完全编译掉;`perf-metrics` 打开后只做
//! relaxed 原子累加,不参与任何排序或发布决定。
//!
//! 热循环不直接做原子累加:尾增益、证据查询与枚举计数先在局部 `u64` 里累加,
//! 每列、每个 DFS 根或每次解码结束才用 [`Evidence::flush`]、[`Enumerate::flush`]
//! 与 [`counts`] 汇总一次。
#![doc(hidden)]

/// 单元数分档数组的长度:下标 `1..=8` 对应单元数(与 `decoder::MAX_WORD_SYL` 一致),
/// 0 号位不用。
pub const LENGTH_BINS: usize = 9;

/// 09A 前端分段耗时下标。所有阶段互斥;总墙钟减各阶段之和就是未归属时间。
pub const STAGE_SCHEME_EXPAND: usize = 0;
pub const STAGE_SYLLABLE_GRAPH: usize = 1;
pub const STAGE_WORD_GRAPH_ENUM: usize = 2;
pub const STAGE_CONDITIONAL_GAIN: usize = 3;
pub const STAGE_BEAM_SELECT: usize = 4;
pub const STAGE_CANDIDATE_CONSTRUCTION: usize = 5;
pub const STAGE_MODULES: usize = 6;
pub const STAGE_MIXED: usize = 7;
pub const STAGE_DEDUP: usize = 8;
pub const STAGE_PERSONALIZATION: usize = 9;
pub const STAGE_POOL_ADAPT: usize = 10;
pub const STAGE_BASE_PUBLISH: usize = 11;
pub const STAGE_FRAME_FETCH: usize = 12;
pub const STAGE_ADMISSION: usize = 13;
pub const STAGE_MODEL: usize = 14;
pub const STAGE_FUSION: usize = 15;
pub const STAGE_FINAL_PUBLISH: usize = 16;
pub const STAGE_COUNT: usize = 17;
pub const STAGE_NAMES: [&str; STAGE_COUNT] = [
    "scheme_expand",
    "syllable_graph",
    "word_graph_enum",
    "conditional_gain",
    "beam_select",
    "candidate_construction",
    "modules",
    "mixed",
    "dedup",
    "personalization",
    "pool_adapt",
    "base_publish",
    "frame_fetch",
    "admission",
    "model",
    "fusion",
    "final_publish",
];

/// 只读首损事件的计数快照(PKG-20)。
///
/// 默认构建不产生任何原子操作、侧表或额外分配:只有诊断显式构造
/// [`crate::trace::EventBuffer`] 时才有事件计数。这里只做只读搬运,不参与
/// 解码、排序或发布决定。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventCounts {
    /// 保留的事件条数。
    pub recorded: u64,
    /// 因硬上限被丢弃的事件条数。
    pub dropped: u64,
    /// 是否发生过溢出;为真时首损必须回落 `Unknown`。
    pub overflow: bool,
}

impl EventCounts {
    /// 读取一个有界事件缓冲的计数,不改变缓冲。
    pub fn of(buffer: &crate::trace::EventBuffer) -> Self {
        Self {
            recorded: buffer.len() as u64,
            dropped: buffer.dropped(),
            overflow: buffer.overflowed(),
        }
    }
}

/// 候选构造与混输内部的粗粒度子项(非互斥细节,只用于定位,不参与总账)。
pub const DETAIL_CAND_LITERAL_SINGLE: usize = 0;
pub const DETAIL_CAND_FULL_BUILD: usize = 1;
pub const DETAIL_CAND_RAW_WORDS: usize = 2;
pub const DETAIL_CAND_COMPLETION: usize = 3;
pub const DETAIL_CAND_SORT_DEDUP_FULL: usize = 4;
pub const DETAIL_CAND_PREFIX_WORDS: usize = 5;
pub const DETAIL_CAND_MERGE_DEDUP_EQUIVALENT: usize = 6;
pub const DETAIL_CAND_MARKS_PROTECT: usize = 7;
pub const DETAIL_CAND_CACHE_STORE: usize = 8;
pub const DETAIL_MIXED_SYLLABLES: usize = 9;
pub const DETAIL_MIXED_EDGES: usize = 10;
pub const DETAIL_MIXED_DP: usize = 11;
pub const DETAIL_MIXED_CANDIDATES: usize = 12;
pub const DETAIL_COUNT: usize = 13;
pub const DETAIL_NAMES: [&str; DETAIL_COUNT] = [
    "cand_literal_single",
    "cand_full_build",
    "cand_raw_words",
    "cand_completion",
    "cand_sort_dedup_full",
    "cand_prefix_words",
    "cand_merge_dedup_equivalent",
    "cand_marks_protect",
    "cand_cache_store",
    "mixed_syllables",
    "mixed_edges",
    "mixed_dp",
    "mixed_candidates",
];

/// 解码诊断计数的名字。下标即 [`Snapshot::counters`] 的位置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Counter {
    /// 本列处理的源列(词起点)组数。
    SourceGroups,
    /// 源列组里的词数。
    WordGroups,
    /// 源列组里的首字组数。
    FirstCharGroups,
    /// 源列组的原始尾历史数(未按字符史/后缀/上一词去重)。
    RawCharHistories,
    /// 第 5 章批量路径的活动字符状态数;标量路径恒为零。
    ActiveCharStates,
    /// 第 5 章批量路径的活动状态词对数;标量路径恒为零。
    ActiveStateWordPairs,
    /// 第 5 章批量路径的直接字符边数;标量路径恒为零。
    DirectCharEdges,
    /// 第 5 章批量路径从父状态继承的字符分;标量路径恒为零。
    InheritedCharScores,
    /// 第 5 章批量路径的续打分次数;标量路径恒为零。
    ContinuationScores,
    /// 右边界字符分次数;字符自动机(第 4 章)上线前恒为零。
    RightCharScores,
    /// 左搭配(尾后缀)查询次数。
    LeftSuffixQueries,
    /// LYCM 词对查询次数。
    WordPairQueries,
    /// 物化的完整尾增益数。
    GainMaterialized,
    /// 枚举的 DFS 根数。
    WalkerRoots,
    /// 因隔音符或读不完而跳过的 DFS 根数。
    WalkerRootsSkipped,
    /// DFS 里读到词尾的访问次数。
    WalkerVisits,
    /// DFS 产出尝试次数(含被 `first_end` 挡掉的)。
    WalkerEmits,
    /// 枚举预算耗尽次数。
    WalkerTruncated,
    /// 前缀列复用的命中次数(按解码计)。
    PrefixCacheHits,
    /// 前缀列复用的未命中次数(按解码计)。
    PrefixCacheMisses,
    /// 词表命中缓存的命中次数(按查询计)。
    LookupCacheHits,
    /// 词表命中缓存的未命中次数(按查询计)。
    LookupCacheMisses,
    /// 词典查询返回的原始记录数。
    DictRawMatches,
    /// 过滤、并表后交给解码器的命中数。
    DictHitsMaterialized,
}

impl Counter {
    /// 全部计数,顺序即 [`Snapshot::counters`] 的下标。
    pub const ALL: [Counter; 24] = [
        Counter::SourceGroups,
        Counter::WordGroups,
        Counter::FirstCharGroups,
        Counter::RawCharHistories,
        Counter::ActiveCharStates,
        Counter::ActiveStateWordPairs,
        Counter::DirectCharEdges,
        Counter::InheritedCharScores,
        Counter::ContinuationScores,
        Counter::RightCharScores,
        Counter::LeftSuffixQueries,
        Counter::WordPairQueries,
        Counter::GainMaterialized,
        Counter::WalkerRoots,
        Counter::WalkerRootsSkipped,
        Counter::WalkerVisits,
        Counter::WalkerEmits,
        Counter::WalkerTruncated,
        Counter::PrefixCacheHits,
        Counter::PrefixCacheMisses,
        Counter::LookupCacheHits,
        Counter::LookupCacheMisses,
        Counter::DictRawMatches,
        Counter::DictHitsMaterialized,
    ];

    /// 报告用的短名。
    pub fn name(self) -> &'static str {
        match self {
            Counter::SourceGroups => "源列组",
            Counter::WordGroups => "词组",
            Counter::FirstCharGroups => "首字组",
            Counter::RawCharHistories => "原始尾历史",
            Counter::ActiveCharStates => "活动字符状态",
            Counter::ActiveStateWordPairs => "活动状态词对",
            Counter::DirectCharEdges => "直接字符边",
            Counter::InheritedCharScores => "继承字符分",
            Counter::ContinuationScores => "续打分",
            Counter::RightCharScores => "右字符分",
            Counter::LeftSuffixQueries => "左后缀查询",
            Counter::WordPairQueries => "词对查询",
            Counter::GainMaterialized => "增益物化",
            Counter::WalkerRoots => "Walker 根",
            Counter::WalkerRootsSkipped => "跳过根",
            Counter::WalkerVisits => "Walker 访问",
            Counter::WalkerEmits => "Walker 产出",
            Counter::WalkerTruncated => "预算耗尽",
            Counter::PrefixCacheHits => "前缀命中",
            Counter::PrefixCacheMisses => "前缀未命中",
            Counter::LookupCacheHits => "词表缓存命中",
            Counter::LookupCacheMisses => "词表缓存未命中",
            Counter::DictRawMatches => "词典原始命中",
            Counter::DictHitsMaterialized => "命中物化",
        }
    }
}

/// 枚举子阶段的累计值。下标 `1..=8` 对应单元数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EnumerateSnapshot {
    /// DFS 调用数。
    pub walk: u64,
    /// 单元准入判断次数。
    pub admits: u64,
    /// 建图剪枝(还能不能接更长的词)查询次数。
    pub extend: u64,
    /// DFS 里 `Lexicon::lookup` 调用次数。
    pub lookup: u64,
    /// 查词有命中的次数。
    pub hits: u64,
    /// 写进终点列的节点数。
    pub node: u64,
    /// 按单元数分档的剪枝查询次数。
    pub extension_calls_by_length: [u64; LENGTH_BINS],
    /// 按单元数分档的查词次数。
    pub lookup_calls_by_length: [u64; LENGTH_BINS],
    /// 按单元数分档、剪枝时扫过的词典记录数。
    pub extension_records_by_length: [u64; LENGTH_BINS],
    /// 按单元数分档、查词时扫过的词典记录数。
    pub lookup_records_by_length: [u64; LENGTH_BINS],
}

/// 每键解码复用/重建工作量。只在解码结束汇总一次,不进入热循环。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkSnapshot {
    /// 解码次数。
    pub decodes: u64,
    /// 实际复用的前缀列数。
    pub reused_columns: u64,
    /// 实际重建的列数(含末列,不含复用的前缀列)。
    pub rebuilt_columns: u64,
    /// 预算耗尽后整串重枚举次数。
    pub truncated_reenumerations: u64,
    /// 末列快照命中次数。
    pub last_column_hits: u64,
    /// 末列快照未命中次数。
    pub last_column_misses: u64,
}

/// 一次解码过程的累计扩展量。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// 建过的内部列数(不含末列)。
    pub columns: u64,
    /// 末列数。
    pub last_columns: u64,
    /// 参与竞争的词节点数。
    pub nodes: u64,
    /// 写入 `next` 的候选扩展数。
    pub expansions: u64,
    /// 单列最大扩展数。
    pub max_expansion: u64,
    /// 不同文本数之和。
    pub distinct: u64,
    /// 束内保留状态数之和(含同文本的次级读法)。
    pub kept: u64,
    /// 除主文本外额外保留的切分数。
    pub extra_splits: u64,
    /// 排序次数与因宽度不足而加倍重试的次数。
    pub sorts: u64,
    pub retries: u64,
    /// 束状态数与去重后的尾历史数。
    pub tail_states: u64,
    pub tails: u64,
    /// 尾历史里不同字符历史、左文后缀、上一词的个数。
    pub tail_chars: u64,
    pub tail_suffix: u64,
    pub tail_last: u64,
    /// 粗粒度阶段耗时(ns):enumerate / cap_nodes / column_new / gain / push / top_beam。
    pub phase_ns: [u64; 6],
    /// `gain` 内部的四个子项耗时(ns):batch_fill / prepare_left / prepare_pairs / assemble_loop。
    pub gain_phase_ns: [u64; 4],
    /// 尾增益组装次数,以及其中真正做字符打分的次数与字符数。
    pub gain_calls: u64,
    pub score_calls: u64,
    pub score_chars: u64,
    /// 第 3.4 章的 decoder 计数,下标见 [`Counter::ALL`]。
    pub counters: [u64; Counter::ALL.len()],
    /// 枚举子阶段计数。
    pub enumerate: EnumerateSnapshot,
    /// 09A 前端互斥阶段耗时(ns),下标见 [`STAGE_NAMES`]。
    pub stage_ns: [u64; STAGE_COUNT],
    /// 候选构造/混输内部粗粒度子项耗时(ns),下标见 [`DETAIL_NAMES`]。
    pub detail_ns: [u64; DETAIL_COUNT],
    /// 每键复用/重建工作量。
    pub work: WorkSnapshot,
}

impl Snapshot {
    /// 某条 [`Counter`] 的累计值。
    pub fn counter(&self, counter: Counter) -> u64 {
        self.counters[counter as usize]
    }

    /// 场景差分:累加字段相减。峰值字段不能相减,取场景内的值
    /// (调用方在场景开始时用 [`reset_peak`] 清零)。
    pub fn delta_since(self, before: Self) -> Self {
        let sub = |a: u64, b: u64| a.saturating_sub(b);
        let mut counters = [0u64; Counter::ALL.len()];
        for (at, slot) in counters.iter_mut().enumerate() {
            *slot = sub(self.counters[at], before.counters[at]);
        }
        let bins = |a: [u64; LENGTH_BINS], b: [u64; LENGTH_BINS]| {
            let mut out = [0u64; LENGTH_BINS];
            for (at, slot) in out.iter_mut().enumerate() {
                *slot = sub(a[at], b[at]);
            }
            out
        };
        Self {
            columns: sub(self.columns, before.columns),
            last_columns: sub(self.last_columns, before.last_columns),
            nodes: sub(self.nodes, before.nodes),
            expansions: sub(self.expansions, before.expansions),
            max_expansion: self.max_expansion,
            distinct: sub(self.distinct, before.distinct),
            kept: sub(self.kept, before.kept),
            extra_splits: sub(self.extra_splits, before.extra_splits),
            sorts: sub(self.sorts, before.sorts),
            retries: sub(self.retries, before.retries),
            tail_states: sub(self.tail_states, before.tail_states),
            tails: sub(self.tails, before.tails),
            tail_chars: sub(self.tail_chars, before.tail_chars),
            tail_suffix: sub(self.tail_suffix, before.tail_suffix),
            tail_last: sub(self.tail_last, before.tail_last),
            phase_ns: std::array::from_fn(|at| sub(self.phase_ns[at], before.phase_ns[at])),
            gain_phase_ns: std::array::from_fn(|at| {
                sub(self.gain_phase_ns[at], before.gain_phase_ns[at])
            }),
            gain_calls: sub(self.gain_calls, before.gain_calls),
            score_calls: sub(self.score_calls, before.score_calls),
            score_chars: sub(self.score_chars, before.score_chars),
            counters,
            enumerate: EnumerateSnapshot {
                walk: sub(self.enumerate.walk, before.enumerate.walk),
                admits: sub(self.enumerate.admits, before.enumerate.admits),
                extend: sub(self.enumerate.extend, before.enumerate.extend),
                lookup: sub(self.enumerate.lookup, before.enumerate.lookup),
                hits: sub(self.enumerate.hits, before.enumerate.hits),
                node: sub(self.enumerate.node, before.enumerate.node),
                extension_calls_by_length: bins(
                    self.enumerate.extension_calls_by_length,
                    before.enumerate.extension_calls_by_length,
                ),
                lookup_calls_by_length: bins(
                    self.enumerate.lookup_calls_by_length,
                    before.enumerate.lookup_calls_by_length,
                ),
                extension_records_by_length: bins(
                    self.enumerate.extension_records_by_length,
                    before.enumerate.extension_records_by_length,
                ),
                lookup_records_by_length: bins(
                    self.enumerate.lookup_records_by_length,
                    before.enumerate.lookup_records_by_length,
                ),
            },
            stage_ns: std::array::from_fn(|at| sub(self.stage_ns[at], before.stage_ns[at])),
            detail_ns: std::array::from_fn(|at| sub(self.detail_ns[at], before.detail_ns[at])),
            work: WorkSnapshot {
                decodes: sub(self.work.decodes, before.work.decodes),
                reused_columns: sub(self.work.reused_columns, before.work.reused_columns),
                rebuilt_columns: sub(self.work.rebuilt_columns, before.work.rebuilt_columns),
                truncated_reenumerations: sub(
                    self.work.truncated_reenumerations,
                    before.work.truncated_reenumerations,
                ),
                last_column_hits: sub(self.work.last_column_hits, before.work.last_column_hits),
                last_column_misses: sub(
                    self.work.last_column_misses,
                    before.work.last_column_misses,
                ),
            },
        }
    }

    /// 合并同一场景的多个片段:累加字段相加,峰值取较大者。
    ///
    /// 场景按用例切开测量时(退格先重打一遍再回删),片段各自从峰值清零开始,
    /// 合并后的峰值就是各片段的最大值。
    pub fn merge(self, other: Self) -> Self {
        let add = |a: u64, b: u64| a.saturating_add(b);
        let mut counters = [0u64; Counter::ALL.len()];
        for (at, slot) in counters.iter_mut().enumerate() {
            *slot = add(self.counters[at], other.counters[at]);
        }
        let bins = |a: [u64; LENGTH_BINS], b: [u64; LENGTH_BINS]| {
            let mut out = [0u64; LENGTH_BINS];
            for (at, slot) in out.iter_mut().enumerate() {
                *slot = add(a[at], b[at]);
            }
            out
        };
        Self {
            columns: add(self.columns, other.columns),
            last_columns: add(self.last_columns, other.last_columns),
            nodes: add(self.nodes, other.nodes),
            expansions: add(self.expansions, other.expansions),
            max_expansion: self.max_expansion.max(other.max_expansion),
            distinct: add(self.distinct, other.distinct),
            kept: add(self.kept, other.kept),
            extra_splits: add(self.extra_splits, other.extra_splits),
            sorts: add(self.sorts, other.sorts),
            retries: add(self.retries, other.retries),
            tail_states: add(self.tail_states, other.tail_states),
            tails: add(self.tails, other.tails),
            tail_chars: add(self.tail_chars, other.tail_chars),
            tail_suffix: add(self.tail_suffix, other.tail_suffix),
            tail_last: add(self.tail_last, other.tail_last),
            phase_ns: std::array::from_fn(|at| add(self.phase_ns[at], other.phase_ns[at])),
            gain_phase_ns: std::array::from_fn(|at| {
                add(self.gain_phase_ns[at], other.gain_phase_ns[at])
            }),
            gain_calls: add(self.gain_calls, other.gain_calls),
            score_calls: add(self.score_calls, other.score_calls),
            score_chars: add(self.score_chars, other.score_chars),
            counters,
            enumerate: EnumerateSnapshot {
                walk: add(self.enumerate.walk, other.enumerate.walk),
                admits: add(self.enumerate.admits, other.enumerate.admits),
                extend: add(self.enumerate.extend, other.enumerate.extend),
                lookup: add(self.enumerate.lookup, other.enumerate.lookup),
                hits: add(self.enumerate.hits, other.enumerate.hits),
                node: add(self.enumerate.node, other.enumerate.node),
                extension_calls_by_length: bins(
                    self.enumerate.extension_calls_by_length,
                    other.enumerate.extension_calls_by_length,
                ),
                lookup_calls_by_length: bins(
                    self.enumerate.lookup_calls_by_length,
                    other.enumerate.lookup_calls_by_length,
                ),
                extension_records_by_length: bins(
                    self.enumerate.extension_records_by_length,
                    other.enumerate.extension_records_by_length,
                ),
                lookup_records_by_length: bins(
                    self.enumerate.lookup_records_by_length,
                    other.enumerate.lookup_records_by_length,
                ),
            },
            stage_ns: std::array::from_fn(|at| add(self.stage_ns[at], other.stage_ns[at])),
            detail_ns: std::array::from_fn(|at| add(self.detail_ns[at], other.detail_ns[at])),
            work: WorkSnapshot {
                decodes: add(self.work.decodes, other.work.decodes),
                reused_columns: add(self.work.reused_columns, other.work.reused_columns),
                rebuilt_columns: add(self.work.rebuilt_columns, other.work.rebuilt_columns),
                truncated_reenumerations: add(
                    self.work.truncated_reenumerations,
                    other.work.truncated_reenumerations,
                ),
                last_column_hits: add(self.work.last_column_hits, other.work.last_column_hits),
                last_column_misses: add(
                    self.work.last_column_misses,
                    other.work.last_column_misses,
                ),
            },
        }
    }
}

#[cfg(feature = "perf-metrics")]
macro_rules! counter {
    ($name:ident) => {
        pub static $name: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    };
}
#[cfg(feature = "perf-metrics")]
counter!(COLUMNS);
#[cfg(feature = "perf-metrics")]
counter!(LAST_COLUMNS);
#[cfg(feature = "perf-metrics")]
counter!(NODES);
#[cfg(feature = "perf-metrics")]
counter!(EXPANSIONS);
#[cfg(feature = "perf-metrics")]
counter!(MAX_EXPANSION);
#[cfg(feature = "perf-metrics")]
counter!(DISTINCT);
#[cfg(feature = "perf-metrics")]
counter!(KEPT);
#[cfg(feature = "perf-metrics")]
counter!(EXTRA_SPLITS);
#[cfg(feature = "perf-metrics")]
counter!(SORTS);
#[cfg(feature = "perf-metrics")]
counter!(RETRIES);
#[cfg(feature = "perf-metrics")]
counter!(TAIL_STATES);
#[cfg(feature = "perf-metrics")]
counter!(TAILS);
#[cfg(feature = "perf-metrics")]
counter!(TAIL_CHARS);
#[cfg(feature = "perf-metrics")]
counter!(TAIL_SUFFIX);
#[cfg(feature = "perf-metrics")]
counter!(TAIL_LAST);
#[cfg(feature = "perf-metrics")]
counter!(GAIN_CALLS);
#[cfg(feature = "perf-metrics")]
counter!(SCORE_CALLS);
#[cfg(feature = "perf-metrics")]
counter!(SCORE_CHARS);
#[cfg(feature = "perf-metrics")]
pub static PHASES: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];
/// `gain` 内部四个子项:batch_fill / prepare_left / prepare_pairs / assemble_loop。
#[cfg(feature = "perf-metrics")]
pub static GAIN_PHASES: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];
/// 09A 互斥前端阶段。
#[cfg(feature = "perf-metrics")]
static STAGES: [std::sync::atomic::AtomicU64; STAGE_COUNT] =
    [const { std::sync::atomic::AtomicU64::new(0) }; STAGE_COUNT];
/// 09A 候选构造/混输内部细节。
#[cfg(feature = "perf-metrics")]
static DETAILS: [std::sync::atomic::AtomicU64; DETAIL_COUNT] =
    [const { std::sync::atomic::AtomicU64::new(0) }; DETAIL_COUNT];
/// 每键复用/重建工作量:decodes / reused / rebuilt / reenumerated / last_hit / last_miss。
#[cfg(feature = "perf-metrics")]
static WORK: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];
/// 第 3.4 章的 decoder 计数。
#[cfg(feature = "perf-metrics")]
static EVENTS: [std::sync::atomic::AtomicU64; Counter::ALL.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; Counter::ALL.len()];
/// 枚举子阶段计数:前六项与 [`EnumerateSnapshot`] 同序。
#[cfg(feature = "perf-metrics")]
static WALK: [std::sync::atomic::AtomicU64; 6] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 6];
#[cfg(feature = "perf-metrics")]
static EXTENSION_CALLS_BY_LENGTH: [std::sync::atomic::AtomicU64; LENGTH_BINS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; LENGTH_BINS];
#[cfg(feature = "perf-metrics")]
static LOOKUP_CALLS_BY_LENGTH: [std::sync::atomic::AtomicU64; LENGTH_BINS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; LENGTH_BINS];

#[cfg(feature = "perf-metrics")]
macro_rules! add {
    ($name:ident, $n:expr) => {
        $name.fetch_add($n, std::sync::atomic::Ordering::Relaxed);
    };
}

/// 汇总一条计数。只在阶段边界调用。
#[inline]
pub(crate) fn count(counter: Counter, n: u64) {
    #[cfg(feature = "perf-metrics")]
    if n != 0 {
        EVENTS[counter as usize].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(feature = "perf-metrics"))]
    let _ = (counter, n);
}

/// 一次汇总多条计数。只在阶段边界调用。
// 只有 `perf-metrics` 构建里的调用点会引用它。
#[allow(dead_code)]
#[inline]
pub(crate) fn counts(events: &[(Counter, u64)]) {
    #[cfg(feature = "perf-metrics")]
    for &(counter, n) in events {
        count(counter, n);
    }
    #[cfg(not(feature = "perf-metrics"))]
    let _ = events;
}

/// 尾增益与证据查询的局部计数:热循环只做普通 `u64` 加法,列结束时 [`Self::flush`]。
///
/// 未开 `perf-metrics` 时是 ZST,方法全部编译成空,热循环没有额外指令。
#[derive(Default)]
pub(crate) struct Evidence {
    #[cfg(feature = "perf-metrics")]
    gain: u64,
    #[cfg(feature = "perf-metrics")]
    scores: u64,
    #[cfg(feature = "perf-metrics")]
    chars: u64,
    #[cfg(feature = "perf-metrics")]
    left: u64,
    #[cfg(feature = "perf-metrics")]
    pairs: u64,
    #[cfg(feature = "perf-metrics")]
    char_states: u64,
    #[cfg(feature = "perf-metrics")]
    state_word_pairs: u64,
    #[cfg(feature = "perf-metrics")]
    direct_edges: u64,
    #[cfg(feature = "perf-metrics")]
    inherited: u64,
    #[cfg(feature = "perf-metrics")]
    continuations: u64,
    #[cfg(feature = "perf-metrics")]
    right_chars: u64,
}

impl Evidence {
    /// 一次左搭配(尾后缀)查询。
    #[inline(always)]
    pub(crate) fn left(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.left += 1;
        }
    }

    /// 批量左搭配查询:一次汇总 `n` 次。
    #[inline(always)]
    pub(crate) fn left_many(&mut self, n: u64) {
        #[cfg(feature = "perf-metrics")]
        {
            self.left += n;
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = n;
    }

    /// 一次 LYCM 词对查询。
    #[inline(always)]
    pub(crate) fn pair(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.pairs += 1;
        }
    }

    /// 批量词对查询:一次汇总 `n` 次。
    #[inline(always)]
    pub(crate) fn pair_many(&mut self, n: u64) {
        #[cfg(feature = "perf-metrics")]
        {
            self.pairs += n;
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = n;
    }

    /// 批量路径激活的字符状态数与状态词对数。
    #[inline(always)]
    pub(crate) fn char_matrix(&mut self, states: u64, words: u64) {
        #[cfg(feature = "perf-metrics")]
        {
            self.char_states += states;
            self.state_word_pairs += states * words;
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = (states, words);
    }

    /// 一次直接字符边命中。
    #[inline(always)]
    pub(crate) fn direct_edges(&mut self, n: u64) {
        #[cfg(feature = "perf-metrics")]
        {
            self.direct_edges += n;
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = n;
    }

    /// 一个从父状态继承的字符分。
    #[inline(always)]
    pub(crate) fn inherited(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.inherited += 1;
        }
    }

    /// 一次词内续打字符分。
    #[inline(always)]
    pub(crate) fn continuation(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.continuations += 1;
        }
    }

    /// 一次右文字符边界分(去重表未命中时才算)。
    #[inline(always)]
    pub(crate) fn right_char(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.right_chars += 1;
        }
    }

    /// 一次字符打分(计入打分次数与字符数)。
    #[inline(always)]
    pub(crate) fn score(&mut self, chars: usize) {
        #[cfg(feature = "perf-metrics")]
        {
            self.scores += 1;
            self.chars += chars as u64;
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = chars;
    }

    /// 一次尾增益组装。
    #[inline(always)]
    pub(crate) fn gain(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.gain += 1;
        }
    }

    /// 一列结束:汇总并清零。
    #[inline]
    pub(crate) fn flush(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            let Self {
                gain,
                scores,
                chars,
                left,
                pairs,
                char_states,
                state_word_pairs,
                direct_edges,
                inherited,
                continuations,
                right_chars,
            } = *self;
            add!(GAIN_CALLS, gain);
            add!(SCORE_CALLS, scores);
            add!(SCORE_CHARS, chars);
            count(Counter::LeftSuffixQueries, left);
            count(Counter::WordPairQueries, pairs);
            count(Counter::GainMaterialized, gain);
            count(Counter::ActiveCharStates, char_states);
            count(Counter::ActiveStateWordPairs, state_word_pairs);
            count(Counter::DirectCharEdges, direct_edges);
            count(Counter::InheritedCharScores, inherited);
            count(Counter::ContinuationScores, continuations);
            count(Counter::RightCharScores, right_chars);
            *self = Self::default();
        }
    }
}

/// 枚举(DFS)期的局部计数:每次 `enumerate` 只做普通 `u64` 加法,阶段结束 [`Self::flush`]。
///
/// 未开 `perf-metrics` 时是 ZST,方法全部编译成空。
#[derive(Default)]
pub(crate) struct Enumerate {
    #[cfg(feature = "perf-metrics")]
    walk: u64,
    #[cfg(feature = "perf-metrics")]
    admits: u64,
    #[cfg(feature = "perf-metrics")]
    extend: u64,
    #[cfg(feature = "perf-metrics")]
    lookup: u64,
    #[cfg(feature = "perf-metrics")]
    hits: u64,
    #[cfg(feature = "perf-metrics")]
    node: u64,
    #[cfg(feature = "perf-metrics")]
    extension_calls: [u64; LENGTH_BINS],
}

impl Enumerate {
    /// 一次 DFS 调用。
    #[inline(always)]
    pub(crate) fn walk(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.walk += 1;
        }
    }

    /// 一次单元准入判断。
    #[inline(always)]
    pub(crate) fn admit(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.admits += 1;
        }
    }

    /// 一次建图剪枝查询。`units` 是当前已有单元数。
    #[inline(always)]
    pub(crate) fn extend(&mut self, units: usize) {
        #[cfg(feature = "perf-metrics")]
        {
            self.extend += 1;
            self.extension_calls[units.min(LENGTH_BINS - 1)] += 1;
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = units;
    }

    /// 一次 `Lexicon::lookup`。
    #[inline(always)]
    pub(crate) fn lookup(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            self.lookup += 1;
        }
    }

    /// 一次查词结果:命中与否、写了几个节点。
    #[inline(always)]
    pub(crate) fn found(&mut self, nodes: usize) {
        #[cfg(feature = "perf-metrics")]
        {
            if nodes != 0 {
                self.hits += 1;
                self.node += nodes as u64;
            }
        }
        #[cfg(not(feature = "perf-metrics"))]
        let _ = nodes;
    }

    /// 阶段结束:汇总并清零。
    #[inline]
    pub(crate) fn flush(&mut self) {
        #[cfg(feature = "perf-metrics")]
        {
            let Self {
                walk,
                admits,
                extend,
                lookup,
                hits,
                node,
                extension_calls,
            } = *self;
            for (at, &n) in [walk, admits, extend, lookup, hits, node]
                .iter()
                .enumerate()
            {
                if n != 0 {
                    WALK[at].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                }
            }
            for (at, &n) in extension_calls.iter().enumerate() {
                if n != 0 {
                    EXTENSION_CALLS_BY_LENGTH[at]
                        .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                }
            }
            *self = Self::default();
        }
    }
}

/// 汇总一次查词调用。由 [`crate::lexicon`] 在阶段边界汇总调用。
///
/// 剪枝调用由 [`Enumerate::extend`] 在枚举阶段局部累加;扫过的记录数由
/// `lueying_dict` 侧按同一分档记账。
// 只有 `perf-metrics` 构建里的调用点会引用它。
#[allow(dead_code)]
#[inline]
pub(crate) fn lookup_calls(calls_by_length: &[u64; LENGTH_BINS]) {
    #[cfg(feature = "perf-metrics")]
    for (at, &n) in calls_by_length.iter().enumerate() {
        if n != 0 {
            LOOKUP_CALLS_BY_LENGTH[at].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
    }
    #[cfg(not(feature = "perf-metrics"))]
    let _ = calls_by_length;
}

#[inline(always)]
pub(crate) fn column(last: bool, nodes: usize, expansions: usize, distinct: usize, kept: usize) {
    #[cfg(feature = "perf-metrics")]
    {
        add!(COLUMNS, u64::from(!last));
        add!(LAST_COLUMNS, u64::from(last));
        add!(NODES, nodes as u64);
        add!(EXPANSIONS, expansions as u64);
        add!(DISTINCT, distinct as u64);
        add!(KEPT, kept as u64);
        add!(EXTRA_SPLITS, kept.saturating_sub(distinct) as u64);
        MAX_EXPANSION.fetch_max(expansions as u64, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(feature = "perf-metrics"))]
    let _ = (last, nodes, expansions, distinct, kept);
}

#[inline(always)]
pub(crate) fn sort() {
    #[cfg(feature = "perf-metrics")]
    add!(SORTS, 1);
}

#[inline(always)]
pub(crate) fn retry() {
    #[cfg(feature = "perf-metrics")]
    add!(RETRIES, 1);
}

pub(crate) const ENUMERATE: usize = 0;
pub(crate) const CAP_NODES: usize = 1;
pub(crate) const COLUMN_NEW: usize = 2;
pub(crate) const GAIN: usize = 3;
pub(crate) const PUSH: usize = 4;
pub(crate) const TOP_BEAM: usize = 5;

/// `gain` 内部子项,下标对应 `GAIN_PHASES`。
pub(crate) const BATCH_FILL: usize = 0;
pub(crate) const PREPARE_LEFT: usize = 1;
pub(crate) const PREPARE_PAIRS: usize = 2;
pub(crate) const ASSEMBLE_LOOP: usize = 3;

/// 编译期可消除的阶段计时器;未开 `perf-metrics` 时是 ZST,不读时钟。
pub struct Phase {
    #[cfg(feature = "perf-metrics")]
    at: std::time::Instant,
}
impl Phase {
    #[inline(always)]
    pub fn start() -> Self {
        Self {
            #[cfg(feature = "perf-metrics")]
            at: std::time::Instant::now(),
        }
    }
    #[inline(always)]
    pub(crate) fn done(self, index: usize) {
        #[cfg(feature = "perf-metrics")]
        PHASES[index].fetch_add(
            self.at.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        #[cfg(not(feature = "perf-metrics"))]
        let _ = index;
    }
    /// `gain` 内部子项计时。
    #[inline(always)]
    pub(crate) fn done_gain(self, index: usize) {
        #[cfg(feature = "perf-metrics")]
        GAIN_PHASES[index].fetch_add(
            self.at.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        #[cfg(not(feature = "perf-metrics"))]
        let _ = index;
    }
    /// 09A 互斥前端阶段计时。
    #[inline(always)]
    pub fn done_stage(self, index: usize) {
        #[cfg(feature = "perf-metrics")]
        STAGES[index].fetch_add(
            self.at.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        #[cfg(not(feature = "perf-metrics"))]
        let _ = index;
    }
    /// 09A 内部粗粒度细节计时。
    #[inline(always)]
    pub fn done_detail(self, index: usize) {
        #[cfg(feature = "perf-metrics")]
        DETAILS[index].fetch_add(
            self.at.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        #[cfg(not(feature = "perf-metrics"))]
        let _ = index;
    }
}

/// 一次解码结束汇总复用/重建工作量;不在热循环里累加原子。
#[inline]
pub(crate) fn work_decode(
    reused_columns: usize,
    rebuilt_columns: usize,
    truncated_reenumerations: bool,
    last_hit: bool,
    last_miss: bool,
) {
    #[cfg(feature = "perf-metrics")]
    {
        use std::sync::atomic::Ordering::Relaxed;
        WORK[0].fetch_add(1, Relaxed);
        WORK[1].fetch_add(reused_columns as u64, Relaxed);
        WORK[2].fetch_add(rebuilt_columns as u64, Relaxed);
        WORK[3].fetch_add(u64::from(truncated_reenumerations), Relaxed);
        WORK[4].fetch_add(u64::from(last_hit), Relaxed);
        WORK[5].fetch_add(u64::from(last_miss), Relaxed);
    }
    #[cfg(not(feature = "perf-metrics"))]
    let _ = (
        reused_columns,
        rebuilt_columns,
        truncated_reenumerations,
        last_hit,
        last_miss,
    );
}

#[inline(always)]
pub(crate) fn tails(states: usize, tails: usize, chars: usize, suffix: usize, last: usize) {
    #[cfg(feature = "perf-metrics")]
    {
        add!(TAIL_STATES, states as u64);
        add!(TAILS, tails as u64);
        add!(TAIL_CHARS, chars as u64);
        add!(TAIL_SUFFIX, suffix as u64);
        add!(TAIL_LAST, last as u64);
    }
    #[cfg(not(feature = "perf-metrics"))]
    let _ = (states, tails, chars, suffix, last);
}

/// 读取累计值;未开 `perf-metrics` 时全为零。
#[cfg(feature = "perf-metrics")]
pub fn snapshot() -> Snapshot {
    use std::sync::atomic::Ordering::Relaxed;
    let (extension_records_by_length, lookup_records_by_length) =
        lueying_dict::lib3::ext_stats::records_by_len();
    Snapshot {
        columns: COLUMNS.load(Relaxed),
        last_columns: LAST_COLUMNS.load(Relaxed),
        nodes: NODES.load(Relaxed),
        expansions: EXPANSIONS.load(Relaxed),
        max_expansion: MAX_EXPANSION.load(Relaxed),
        distinct: DISTINCT.load(Relaxed),
        kept: KEPT.load(Relaxed),
        extra_splits: EXTRA_SPLITS.load(Relaxed),
        sorts: SORTS.load(Relaxed),
        retries: RETRIES.load(Relaxed),
        tail_states: TAIL_STATES.load(Relaxed),
        tails: TAILS.load(Relaxed),
        tail_chars: TAIL_CHARS.load(Relaxed),
        tail_suffix: TAIL_SUFFIX.load(Relaxed),
        tail_last: TAIL_LAST.load(Relaxed),
        phase_ns: std::array::from_fn(|i| PHASES[i].load(Relaxed)),
        gain_phase_ns: std::array::from_fn(|i| GAIN_PHASES[i].load(Relaxed)),
        gain_calls: GAIN_CALLS.load(Relaxed),
        score_calls: SCORE_CALLS.load(Relaxed),
        score_chars: SCORE_CHARS.load(Relaxed),
        counters: std::array::from_fn(|i| EVENTS[i].load(Relaxed)),
        enumerate: EnumerateSnapshot {
            walk: WALK[0].load(Relaxed),
            admits: WALK[1].load(Relaxed),
            extend: WALK[2].load(Relaxed),
            lookup: WALK[3].load(Relaxed),
            hits: WALK[4].load(Relaxed),
            node: WALK[5].load(Relaxed),
            extension_calls_by_length: std::array::from_fn(|i| {
                EXTENSION_CALLS_BY_LENGTH[i].load(Relaxed)
            }),
            lookup_calls_by_length: std::array::from_fn(|i| {
                LOOKUP_CALLS_BY_LENGTH[i].load(Relaxed)
            }),
            extension_records_by_length,
            lookup_records_by_length,
        },
        stage_ns: std::array::from_fn(|i| STAGES[i].load(Relaxed)),
        detail_ns: std::array::from_fn(|i| DETAILS[i].load(Relaxed)),
        work: WorkSnapshot {
            decodes: WORK[0].load(Relaxed),
            reused_columns: WORK[1].load(Relaxed),
            rebuilt_columns: WORK[2].load(Relaxed),
            truncated_reenumerations: WORK[3].load(Relaxed),
            last_column_hits: WORK[4].load(Relaxed),
            last_column_misses: WORK[5].load(Relaxed),
        },
    }
}

/// 读取累计值;未开 `perf-metrics` 时全为零。
#[cfg(not(feature = "perf-metrics"))]
pub fn snapshot() -> Snapshot {
    Snapshot::default()
}

/// 每个场景开始时清零单列最大扩展:峰值不能相减。
pub fn reset_peak() {
    #[cfg(feature = "perf-metrics")]
    MAX_EXPANSION.store(0, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "perf-metrics")]
pub fn reset() {
    use std::sync::atomic::Ordering::Relaxed;
    for c in [
        &COLUMNS,
        &LAST_COLUMNS,
        &NODES,
        &EXPANSIONS,
        &MAX_EXPANSION,
        &DISTINCT,
        &KEPT,
        &EXTRA_SPLITS,
        &SORTS,
        &RETRIES,
        &TAIL_STATES,
        &TAILS,
        &TAIL_CHARS,
        &TAIL_SUFFIX,
        &TAIL_LAST,
        &GAIN_CALLS,
        &SCORE_CALLS,
        &SCORE_CHARS,
    ] {
        c.store(0, Relaxed);
    }
    for c in &PHASES {
        c.store(0, Relaxed);
    }
    for c in &GAIN_PHASES {
        c.store(0, Relaxed);
    }
    for c in &STAGES {
        c.store(0, Relaxed);
    }
    for c in &DETAILS {
        c.store(0, Relaxed);
    }
    for c in &WORK {
        c.store(0, Relaxed);
    }
    for c in &EVENTS {
        c.store(0, Relaxed);
    }
    for c in &WALK {
        c.store(0, Relaxed);
    }
    for c in EXTENSION_CALLS_BY_LENGTH
        .iter()
        .chain(LOOKUP_CALLS_BY_LENGTH.iter())
    {
        c.store(0, Relaxed);
    }
    lueying_dict::lib3::ext_stats::reset_by_len();
}

#[cfg(not(feature = "perf-metrics"))]
pub fn reset() {}
