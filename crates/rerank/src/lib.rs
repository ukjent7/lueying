//! 本地神经重排:把引擎候选交给字符级语言模型重新排序。
//!
//! 采用 metasequoia 参考实现的门控:词典整键精确命中不覆盖、只比较回答整个
//! 按键的候选、最多九条。8M 走同步按键路径,25M 只在下文 [`debounce`] 的停顿
//! 槽位运行;两者共用同一套 [`Fact`] 契约。

pub mod bidirectional;
pub mod bidirectional_transformer;
pub mod decision;
pub mod lm;
pub mod scorer;

pub mod debounce;
pub mod metrics;
pub mod neural_cache;

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod metrics_tests;

#[cfg(test)]
#[path = "rerank_tests.rs"]
mod rerank_tests;

#[cfg(test)]
#[path = "gate_tests.rs"]
mod gate_tests;

use std::sync::Arc;
use std::time::Instant;

use decision::MondrianThresholds;
#[cfg(any(test, feature = "bench-api"))]
use decision::{ChannelMeta, DecisionCandidate, DecisionHead, diversify_tail};
#[cfg(any(test, feature = "bench-api"))]
use lm::CandidateFacts;
pub use lm::ModelError;
use lm::{Reranker, SentenceModel};

pub use metrics::{LatencyMetrics, LatencySnapshot};
pub use scorer::NeuralScorer;

pub use bidirectional::{
    BidirectionalInput, BidirectionalModel, BidirectionalModelError, BidirectionalScore,
    BidirectionalScorer, DEFAULT_FEATURE_BUCKETS, DEFAULT_INTERACTION_BUCKETS, INTENT_CLASSES,
    INTENT_FEATURES, MAX_FEATURE_BUCKETS, MAX_INTERACTION_BUCKETS, MAX_VOCABULARY,
    MODEL_FORMAT_VERSION, MODEL_MAGIC,
};
pub use bidirectional_transformer::{
    BidirectionalConfig, BidirectionalTransformer, BidirectionalTransformerScorer,
    FORMAT as BIDIRECTIONAL_TRANSFORMER_FORMAT, FORMAT_V2 as BIDIRECTIONAL_TRANSFORMER_FORMAT_V2,
};

/// Production unified zero-settle admission budget `(max_candidates, max_nodes)`.
///
/// Verified on the Wave 3 frozen matrix (`holdout-387`, `v30-test-320`, `user-v4-50`):
/// `trie-512` with the Mondrian thresholds below beats the 39.25 MB `both`
/// baseline KySS on all three sets (0.2987 / 0.3557 / 0.2672) with zero gold pruned.
pub const UNIFIED_BUDGET: (usize, usize) = (384, 512);

/// Production Mondrian CRC prune thresholds (`alpha = 0.01`) calibrated in Wave 3.
///
/// Frozen-set audit of `deepup9l + SetDecisionHeadV2` at [`UNIFIED_BUDGET`]: 0/757 gold
/// candidates pruned against 3,159 junk pruned; `empty_short` sits above 1.0 so empty
/// context short input is never pruned.
pub const UNIFIED_MONDRIAN_DEFAULT: MondrianThresholds = MondrianThresholds {
    ctx_short: 0.470,
    ctx_long: 0.627,
    empty_short: 1.000001,
    empty_long: 0.418,
};

/// 加载后的模型。权重只读,克隆只增加引用计数,多个会话共享一份。
#[derive(Clone)]
pub struct Model {
    inner: Arc<SentenceModel>,
}

impl Model {
    pub fn load(bytes: &[u8]) -> Result<Self, ModelError> {
        Ok(Self {
            inner: Arc::new(SentenceModel::load(bytes)?),
        })
    }

    /// Compiles the existing ORT execution weights to a self-contained safetensors file.
    pub fn pack_keystroke_dir(
        dir: &std::path::Path,
        stem: &str,
        out: &mut impl std::io::Write,
    ) -> Result<(), String> {
        let model = Self::load_keystroke_dir(dir, stem)?;
        let vocab = std::fs::read_to_string(dir.join(format!("{stem}.vocab.json")))
            .map_err(|error| error.to_string())?;
        #[derive(serde::Deserialize)]
        struct Vocabulary {
            tokens: Vec<String>,
        }
        let vocab: Vocabulary = serde_json::from_str(&vocab).map_err(|error| error.to_string())?;
        model
            .inner
            .pack(&vocab.tokens, out)
            .map_err(|error| error.to_string())
    }

    /// Maps an immutable, locally prepacked keystroke model directly into inference.
    #[cfg(windows)]
    pub fn load_packed_file(path: &std::path::Path) -> Result<Self, String> {
        use lm::weights::{Mapping, PACKED_FORMAT, Weights};
        let map = Mapping::open(path).map_err(|error| error.to_string())?;
        let weights = Weights::parse_mapped(&map).map_err(|error| error.to_string())?;
        if weights.metadata("format").ok() != Some(PACKED_FORMAT) {
            return Err("not a Lueying prepacked keystroke model".into());
        }
        let model = SentenceModel::load_weights(weights).map_err(|error| error.to_string())?;
        Mapping::warm(&map);
        Ok(Self {
            inner: Arc::new(model),
        })
    }

    /// Reads the same prepacked keystroke model into memory where no memory mapping exists.
    #[cfg(not(windows))]
    pub fn load_packed_file(path: &std::path::Path) -> Result<Self, String> {
        use lm::weights::{PACKED_FORMAT, Weights};
        let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let weights = Weights::parse(&bytes).map_err(|error| error.to_string())?;
        if weights.metadata("format").ok() != Some(PACKED_FORMAT) {
            return Err("not a Lueying prepacked keystroke model".into());
        }
        let model = SentenceModel::load_weights(weights).map_err(|error| error.to_string())?;
        Ok(Self {
            inner: Arc::new(model),
        })
    }

    /// 加载上游按键重排模型:`.ort` 图加同目录的 `model.json`、`vocab.json`。
    pub fn load_keystroke(
        ort: &[u8],
        manifest: &str,
        vocabulary: &str,
    ) -> Result<Self, ModelError> {
        Ok(Self {
            inner: Arc::new(SentenceModel::load_keystroke(ort, manifest, vocabulary)?),
        })
    }

    /// 从目录加载一组按键重排模型文件,`stem` 形如 `rerank-8m`。
    pub fn load_keystroke_dir(dir: &std::path::Path, stem: &str) -> Result<Self, String> {
        let read = |suffix: &str| {
            let path = dir.join(format!("{stem}{suffix}"));
            std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))
        };
        let ort = read(".ort")?;
        let manifest = read(".model.json")?;
        let vocabulary = read(".vocab.json")?;
        let manifest =
            String::from_utf8(manifest).map_err(|error| format!("{stem}.model.json: {error}"))?;
        let vocabulary =
            String::from_utf8(vocabulary).map_err(|error| format!("{stem}.vocab.json: {error}"))?;
        Self::load_keystroke(&ort, &manifest, &vocabulary)
            .map_err(|error| format!("{stem}: {error}"))
    }

    /// 模型能接受的上下文窗口(字符数)。
    pub fn context_length(&self) -> usize {
        self.inner.context_length()
    }

    /// 权重许可(SPDX)。空串表示文件没有声明。
    pub fn license(&self) -> &str {
        self.inner.license()
    }

    /// 为一个会话建立纯评分服务。`model_revision` 必须非 0。
    pub fn scorer(&self, model_revision: u64) -> NeuralScorer {
        NeuralScorer::new(Arc::clone(&self.inner), model_revision)
    }

    /// 训练语料署名。
    pub fn attribution(&self) -> &str {
        self.inner.attribution()
    }
}

/// 一条候选相对当前按键的事实。两者都只有引擎知道,不能从候选文本推断。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fact {
    /// 候选按可自动比较的读法覆盖整个组合输入,而非前缀、补全或被更明确读法支配的切分。
    pub answers_key: bool,
    /// 词典对用户实际键入的整键给出的精确命中,没有上文时值得让模型让位。
    pub trusted_dictionary_hit: bool,
    /// 引擎总分(语言分减读法代价,含个人上下文)。
    pub score: f32,
    /// 这种读法的代价(nat)。模型只看文字,看不到用户实际打的键。
    pub channel: f32,
    /// 引擎总分里来自用户学习的部分。
    pub personal: f32,
    /// 用户在这个键下稳定选过这个词,或词典确认它能与刚上屏的词接成整词;任何模型都不改。
    pub locked: bool,
    /// 经模糊音或手误改动过读音。
    pub edited: bool,
    /// 候选由两个及以上词条拼成(词典里没有一整条,没有自己的词频);
    /// `false` 表示候选本身是单个词条(含用户词与改动过读法的词条)。
    pub composed: bool,
    /// 拼合路径且每个成员词条都是单字:模型最容易偏爱的「常见字拼装」。
    pub charwise: bool,
    /// Whole reading backed by the dictionary or every internal boundary.
    pub lexical_evidence: bool,
    /// Original head of this result set.
    pub evidence_anchor: bool,
}

/// 有上文时的决策目标:模型整段对数概率 + 引擎语言分 × [`ENGINE_WEIGHT`]
/// − 读法代价 × [`CHANNEL_WEIGHT`] + 用户学习分 × [`PERSONAL_WEIGHT`],引擎首位再加
/// [`LEADER_BONUS`]。前三个系数在 v4 开发集有上文的样本上拟合,两半交叉验证差异在 0.5 点内。
/// 基准里学习是关着的,学习分恒为零,这些数字不受 [`PERSONAL_WEIGHT`] 影响。
///
/// 有上文时这个目标在所有打法上都胜过词频(词级全拼 79 → 83,分段全拼 48 → 76);
/// 没有上文时模型只能比字频,孤立词上反而低十几点,仍走词频优先的旧门控。
#[cfg(any(test, feature = "bench-api"))]
const CHANNEL_WEIGHT: f32 = 1.5;
#[cfg(any(test, feature = "bench-api"))]
const ENGINE_WEIGHT: f32 = 0.1;
#[cfg(any(test, feature = "bench-api"))]
const PERSONAL_WEIGHT: f32 = 1.0;
#[cfg(any(test, feature = "bench-api"))]
const LEADER_BONUS: f32 = 0.5;
/// 一次比较的候选数与总字数上限。短段的正确字常排在十几名开外,要看得足够深;
/// 总字数上限等于整句时九条候选的工作量,不比原来贵。
#[cfg(any(test, feature = "bench-api"))]
const COMPARED_MAX: usize = 32;
#[cfg(any(test, feature = "bench-api"))]
const COMPARED_CHARS: usize = 144;
/// 停顿重排在静默期跑,延迟预算宽得多:比选窗口可以放深三倍,够到引擎序里
/// 几十名开外的正确文本(深度救援在 32 条窗口里物理上不可达)。
#[cfg(any(test, feature = "bench-api"))]
const SETTLE_COMPARED_MAX: usize = 96;
#[cfg(any(test, feature = "bench-api"))]
const SETTLE_COMPARED_CHARS: usize = 384;

/// 停顿比选窗口的 (条数, 总字数)。
///
/// 默认 96 条 / 384 字。`LY_SETTLE_MAX` 与 `LY_SETTLE_CHARS` 可在不改代码的
/// 前提下放大，用来量「把窗口放大到预筛池深度」的模型侧代价；两个都要给，
/// 否则字数上限会先截断、条数上限形同虚设。
#[cfg(any(test, feature = "bench-api"))]
fn settle_budget() -> (usize, usize) {
    static BUDGET: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let knob = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        (
            knob("LY_SETTLE_MAX", SETTLE_COMPARED_MAX),
            knob("LY_SETTLE_CHARS", SETTLE_COMPARED_CHARS),
        )
    })
}
/// 预筛检索池深度:停顿决策先用小模型给引擎序前这么多条整键候选打分,
/// 比选窗口只装它认为最有希望的前 [`SETTLE_COMPARED_MAX`] 名。便宜模型
/// 做检索、贵模型做裁决——引擎序 96~384 名的正确文本由此够得着,
/// 而大模型的比选工作量不变。
#[cfg(any(test, feature = "bench-api"))]
const PREFILTER_POOL: usize = 384;

/// 预筛检索池深度。`LY_PREFILTER_POOL` 可覆盖，用来量「深池」自己的代价。
#[cfg(any(test, feature = "bench-api"))]
fn prefilter_pool() -> usize {
    static POOL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *POOL.get_or_init(|| {
        std::env::var("LY_PREFILTER_POOL")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(PREFILTER_POOL)
    })
}

/// 词典真词保证金旋钮(exp/lexicon-margin 推荐档落地,环境变量仍可覆盖):
/// `LY_LEX_MARGIN`:固定保证金(nat)。首位是可信整键词典命中时,
/// 拼合挑战者的融合分先扣这么多再比选——等价于「须在首位之上再领先
/// margin 才放行」。默认 0。
/// `LY_LEX_MARGIN_K`:缩放保证金系数。保证金 = K × 首位引擎语言分
/// 领先幅度(引擎分领先越多的真词,门槛越高)。默认 0.75;置 0 即回滚
/// 到基线行为,与其他系数组合可调参。
/// `LY_LEX_PRIOR`:单词条候选(非拼合路径)融合分加固定先验。默认 0。
/// 未设置、解析失败或不是有限值时取默认值。
#[cfg(any(test, feature = "bench-api"))]
fn env_knob(name: &str, default: f32) -> f32 {
    parse_knob(std::env::var(name).ok().as_deref(), default)
}

/// Parse one tuning override, rejecting values that cannot be a coefficient.
///
/// `inf`, `NaN` and values that overflow `f32` would otherwise enter the fused score and poison
/// every comparison they touch.
#[cfg(any(test, feature = "bench-api"))]
fn parse_knob(value: Option<&str>, default: f32) -> f32 {
    value
        .and_then(|value| value.trim().parse::<f32>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(default)
}

/// Fold overflow and `NaN` back into the finite range, so a head delta added to an already extreme
/// fused score cannot turn a ranking into infinities.
#[cfg(any(test, feature = "bench-api"))]
fn finite(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(-f32::MAX, f32::MAX)
    }
}

/// 实验开关:关掉 promote 的手工否决层,用来量它的净代价(LY_NO_VETO=1)。
#[cfg(any(test, feature = "bench-api"))]
fn no_veto() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("LY_NO_VETO").is_ok_and(|value| value == "1"))
}

#[cfg(any(test, feature = "bench-api"))]
fn lexicon_margin() -> f32 {
    static MARGIN: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *MARGIN.get_or_init(|| env_knob("LY_LEX_MARGIN", 0.0))
}

#[cfg(any(test, feature = "bench-api"))]
fn lexicon_margin_scale() -> f32 {
    static SCALE: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *SCALE.get_or_init(|| env_knob("LY_LEX_MARGIN_K", 0.75))
}

/// 融合目标的引擎语言分项(去读法代价、去学习分)。
#[cfg(any(test, feature = "bench-api"))]
fn engine_term(fact: &Fact) -> f32 {
    fact.score + fact.channel - fact.personal
}

#[cfg(any(test, feature = "bench-api"))]
fn lexicon_prior() -> f32 {
    static PRIOR: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *PRIOR.get_or_init(|| env_knob("LY_LEX_PRIOR", 0.0))
}

/// 词典真词与拼合路径的不对称调整量(加到融合分上):单词条候选拿
/// `LY_LEX_PRIOR` 先验;首位是可信整键词典命中时,拼合挑战者再扣
/// 保证金(固定 + 随引擎领先缩放)。词条对词条不干预。
#[cfg(any(test, feature = "bench-api"))]
fn lexicon_adjust(facts: &[Fact], index: usize) -> f32 {
    let mut adjust = 0.0;
    if !facts[index].composed {
        adjust += lexicon_prior();
    }
    if index != 0 && facts[0].trusted_dictionary_hit && facts[index].composed {
        adjust -= lexicon_margin()
            + lexicon_margin_scale()
                * (engine_term(&facts[0]) - engine_term(&facts[index])).max(0.0);
    }
    adjust
}
/// 空上文的停顿窗口:没有上文时预筛层无从谈起(小模型同样只能比字频),
/// 但融合目标下更深的引擎序窗仍能再救几条,单独给一份更深的预算。
#[cfg(any(test, feature = "bench-api"))]
const EMPTY_SETTLE_BUDGET: (usize, usize) = (192, 768);

/// 8M 同步重排的最小领先幅度(每字符平均对数概率)。
///
/// 8M 比 25M 小,分数更容易被噪声拉平;共享语料上它在小分差时改首选,
/// top-1 反而低于引擎原序。只让模型明确领先的候选越过首位,把即时排序
/// 留给词频与语法模型,停顿后再由 25M 做更细的判断。
pub const SYNC_PROMOTE_MARGIN: f32 = 0.05;

/// 一个会话独享的推理状态:跨按键前缀缓存和候选续算都放在这里。
pub struct Rerank {
    inner: Reranker,
    metrics: Arc<LatencyMetrics>,
    neural_query_key: Option<String>,
}

#[derive(Clone, Copy)]
#[cfg(any(test, feature = "bench-api"))]
struct ContextScore {
    index: usize,
    fused: f32,
    conditioned: f32,
}

#[doc(hidden)]
pub struct ContextReplayCandidate {
    pub index: usize,
    pub fused: f32,
    pub protected_head: usize,
}

#[doc(hidden)]
#[derive(Default)]
pub struct AdmissionReplay {
    pub scored: Vec<(usize, f32)>,
    pub order: Vec<usize>,
    pub promote: Option<usize>,
    pub swaps: Vec<(usize, usize)>,
}

#[cfg(any(test, feature = "bench-api"))]
fn needs_context_evidence(anchor: &Fact, challenger: &Fact) -> bool {
    // A fuzzy anchor can protect one correction from another guess, but does not
    // take precedence over the literally typed reading.
    !challenger.lexical_evidence && (!anchor.edited || challenger.edited)
}

/// The scored candidate slots and the score gap between the first two.
#[derive(Default)]
pub struct ContextRank {
    pub order: Vec<usize>,
    pub gap: Option<f32>,
}

/// Experimental one-pass ordering for benchmark replays.
///
/// `order` is the full reorder of scored slots. `promote` is the head-only decision
/// for empty context, including the evidence-anchor fast path that has no scored window.
#[doc(hidden)]
#[derive(Default)]
pub struct RealtimeRank {
    pub order: Vec<usize>,
    pub promote: Option<usize>,
}

/// One exactly scored realtime candidate for benchmark feature export.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct RealtimeScore {
    pub slot: usize,
    pub index: usize,
    pub lp: f32,
    pub fused: f32,
}

/// Realtime ordering plus the exact scored window behind it.
#[doc(hidden)]
#[derive(Default)]
pub struct RealtimeDetailed {
    pub order: Vec<usize>,
    pub promote: Option<usize>,
    pub scores: Vec<RealtimeScore>,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TriePruneConfig {
    pub prefix_depth: usize,
    pub keep_top_k: usize,
    pub eps_per_char: f32,
    pub resume_cap: Option<usize>,
    pub diversity_lambda: f32,
}

/// Experimental unified zero-settle output: scored ordering, optional empty-context
/// head promotion, and original pool indices selected for pruning.
#[doc(hidden)]
#[derive(Default)]
pub struct UnifiedDecision {
    pub order: Vec<usize>,
    pub promote: Option<usize>,
    pub pruned: Vec<usize>,
    /// Benchmark-only `(candidate index, removal probability)` pairs before thresholding.
    pub remove_probs: Vec<(usize, f32)>,
    /// Indices actually admitted into the scored model window, in admission order.
    /// Attribution uses this to separate "not admitted" from "ranked low".
    pub compared: Vec<usize>,
    pub admitted: usize,
    pub trie_nodes: usize,
    pub lm_ms: f64,
    pub head_ms: f64,
}

#[cfg(any(test, feature = "bench-api"))]
fn detailed_scores(scores: &[ContextScore]) -> Vec<RealtimeScore> {
    scores
        .iter()
        .enumerate()
        .map(|(slot, score)| RealtimeScore {
            slot,
            index: score.index,
            lp: score.conditioned,
            fused: score.fused,
        })
        .collect()
}

impl Rerank {
    pub fn new(model: &Model) -> Self {
        Self::with_metrics(model, Arc::new(LatencyMetrics::default()))
    }

    /// 会话共享一份延迟直方图;8M 与 25M 各传各的。
    pub fn with_metrics(model: &Model, metrics: Arc<LatencyMetrics>) -> Self {
        Self {
            inner: Reranker::new(Arc::clone(&model.inner)),
            metrics,
            neural_query_key: None,
        }
    }

    /// 当前会话上报的延迟分布。
    pub fn metrics(&self) -> Arc<LatencyMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Forget the previous session without reallocating the inference workspace.
    pub fn clear_history(&mut self) {
        self.inner.clear_history();
    }

    /// Enable session memory on demand. Disabling it discards all recorded events.
    pub fn set_neural_cache_enabled(&mut self, enabled: bool) {
        self.inner.set_neural_cache_enabled(enabled);
    }

    /// Supply a key while using a caller's existing unified decision pipeline.
    pub fn with_neural_query_key<T>(
        &mut self,
        key: String,
        decide: impl FnOnce(&mut Self) -> T,
    ) -> T {
        struct Restore<'a>(&'a mut Rerank, Option<String>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.neural_query_key = self.1.take();
            }
        }
        let previous = self.neural_query_key.replace(key);
        let scope = Restore(self, previous);
        decide(scope.0)
    }

    /// Release idle inference allocations without discarding session memory.
    pub fn release_inference_workspace(&mut self) {
        self.inner.release_workspace();
    }

    pub fn has_neural_memory(&self) -> bool {
        self.inner.has_neural_memory()
    }

    /// Record a confirmation using the left context as it stood before the commit.
    pub fn record_neural_commit(
        &mut self,
        event_id: u64,
        context: &str,
        word: &str,
        key_prefix: &str,
        now: Instant,
        weight: f32,
    ) -> bool {
        self.inner
            .record_neural_commit(event_id, context, word, key_prefix, now, weight)
    }

    pub fn withdraw_neural_commit(&mut self, event_id: u64) {
        self.inner.withdraw_neural_commit(event_id);
    }

    pub fn neural_cache_scores(
        &self,
        context: &str,
        key_prefix: &str,
        candidates: &[&str],
        now: Instant,
    ) -> Option<Vec<f32>> {
        self.inner
            .neural_cache_scores(context, key_prefix, candidates, now)
    }

    /// 返回模型建议移到首位的候选下标;`None` 表示保持引擎顺序。
    ///
    /// `texts` 与 `facts` 必须一一对应,长度不一致时放弃决策。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide(&mut self, context: &str, texts: &[&str], facts: &[Fact]) -> Option<usize> {
        let started = Instant::now();
        let result = self.decide_inner(context, texts, facts);
        self.metrics.record(started.elapsed());
        result
    }

    /// 返回模型建议移到首位的候选下标;`None` 表示保持引擎顺序。
    /// 指定最小领先幅度(`min_margin`),传入 `0.0` 即为原始 `best_where`。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_with_margin(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        min_margin: f32,
    ) -> Option<usize> {
        let started = Instant::now();
        let result = self.decide_inner_with_margin(context, texts, facts, min_margin);
        self.metrics.record(started.elapsed());
        result
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn decide_inner(&mut self, context: &str, texts: &[&str], facts: &[Fact]) -> Option<usize> {
        if !context.is_empty() {
            return self.decide_in_context(
                context,
                texts,
                facts,
                None,
                (COMPARED_MAX, COMPARED_CHARS),
                None,
            );
        }
        let margin = edited_margin();
        let allow = edited_allow().unwrap_or(if margin.is_some() {
            EditedAllow::All
        } else {
            EditedAllow::None
        });
        let sync = same_reading_with(facts, allow);
        self.decide_inner_with_margin(context, texts, &sync, margin.unwrap_or(SYNC_PROMOTE_MARGIN))
    }

    /// 有上文时的决策,见 [`CHANNEL_WEIGHT`]。`budget` 是比选窗口的
    /// (条数, 总字数) 上限;每键同步路径用紧预算,停顿路径用 [`SETTLE_COMPARED_MAX`]。
    /// `prefilter` 给一个小模型检索器:窗口内容改由它从更深的候选池里挑,
    /// 见 [`prefiltered_order`];`None` 退回引擎序窗口。
    #[cfg(any(test, feature = "bench-api"))]
    fn decide_in_context(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        budget: (usize, usize),
        prefilter: Option<&mut Rerank>,
    ) -> Option<usize> {
        let scores = self.context_scores(context, texts, facts, false, budget, prefilter)?;
        self.pick_scored(context, texts, facts, left, &scores)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn pick_scored(
        &self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        scores: &[ContextScore],
    ) -> Option<usize> {
        let mut winner = scores.iter().max_by(|a, b| a.fused.total_cmp(&b.fused))?;
        if !no_veto() && self.local_disagrees(left, texts, facts, winner.index) {
            winner = scores.iter().find(|score| score.index == 0)?;
        }
        let index = if no_veto() {
            winner.index
        } else {
            self.restore_evidence_anchor(texts, facts, scores, winner)
                .unwrap_or(winner.index)
        };
        let leader = &facts[0];
        let challenger = &facts[index];
        // After the existing vetoes, a literal but unattested join still needs
        // left context to dislodge an established whole-word correction.
        let index = if !no_veto()
            && context.is_empty()
            && index != 0
            && leader.evidence_anchor
            && leader.lexical_evidence
            && leader.edited
            && !leader.composed
            && challenger.composed
            && !challenger.lexical_evidence
        {
            scores
                .iter()
                .filter(|score| {
                    let fact = &facts[score.index];
                    !fact.composed || fact.lexical_evidence
                })
                .max_by(|a, b| a.fused.total_cmp(&b.fused))?
                .index
        } else {
            index
        };
        (index != 0).then_some(index)
    }

    /// Experimental zero-settle ordering with an explicit comparison budget.
    ///
    /// With left context this is `rank_with_local_context` with `budget` replacing the
    /// settled window. Without context it uses the same fusion inputs as
    /// `decide_settled`: the evidence-anchor fast path, trusted-head guard,
    /// `EditedAllow::None` masking, and the unchanged fused score; unlike the settled
    /// production path it also exposes the full scored ordering for candidate reordering.
    /// This entry point is benchmark-only and does not change production defaults.
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn rank_realtime_budget(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        budget: (usize, usize),
        prefilter: Option<&mut Rerank>,
    ) -> RealtimeRank {
        let detailed = self.rank_realtime_detailed(context, texts, facts, left, budget, prefilter);
        RealtimeRank {
            order: detailed.order,
            promote: detailed.promote,
        }
    }

    /// Detailed form of [`Self::rank_realtime_budget`] for benchmark-only feature export.
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn rank_realtime_detailed(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        budget: (usize, usize),
        prefilter: Option<&mut Rerank>,
    ) -> RealtimeDetailed {
        let started = Instant::now();
        let result = if !context.is_empty() {
            self.context_scores(context, texts, facts, true, budget, prefilter)
                .map_or_else(RealtimeDetailed::default, |scores| {
                    let rank = self.rank_scored(texts, facts, left, scores.clone());
                    RealtimeDetailed {
                        order: rank.order,
                        promote: None,
                        scores: detailed_scores(&scores),
                    }
                })
        } else {
            self.rank_empty_realtime_detailed(context, texts, facts, left, budget)
        };
        self.metrics.record(started.elapsed());
        result
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn rank_empty_realtime_detailed(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        budget: (usize, usize),
    ) -> RealtimeDetailed {
        let Some(leader) = facts.first() else {
            return RealtimeDetailed::default();
        };
        if texts.len() != facts.len() {
            return RealtimeDetailed::default();
        }
        if leader.answers_key
            && !leader.locked
            && let Some(index) = facts
                .iter()
                .position(|fact| fact.evidence_anchor && fact.answers_key && !fact.locked)
            && index != 0
            && needs_context_evidence(&facts[index], leader)
        {
            return RealtimeDetailed {
                order: Vec::new(),
                promote: Some(index),
                scores: Vec::new(),
            };
        }
        if leader.trusted_dictionary_hit || !leader.answers_key {
            return RealtimeDetailed::default();
        }
        let masked = same_reading_with(facts, EditedAllow::None);
        let Some(scores) = self.context_scores(context, texts, &masked, false, budget, None) else {
            return RealtimeDetailed::default();
        };
        let promote = self.pick_scored(context, texts, &masked, left, &scores);
        let order = self.rank_scored(texts, &masked, left, scores.clone()).order;
        RealtimeDetailed {
            order,
            promote,
            scores: detailed_scores(&scores),
        }
    }

    /// Reorder the scored slots using the same batch and objective as head-only promotion.
    /// Returns their original candidate indices in descending score order.
    #[cfg(any(test, feature = "bench-api"))]
    pub fn rank_in_context(&mut self, context: &str, texts: &[&str], facts: &[Fact]) -> Vec<usize> {
        self.rank_in_context_with_gap(context, texts, facts).order
    }

    /// Expose the top gap from the same pass, without running the model again.
    /// The gap is absent when local adjacency evidence puts a candidate other than
    /// the model's top-scoring one first.
    #[cfg(any(test, feature = "bench-api"))]
    pub fn rank_in_context_with_gap(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
    ) -> ContextRank {
        self.rank_with_local_context(context, texts, facts, None)
    }

    /// 有上文时重排;知道相邻上屏词时,用连接与断句的对照检验首选替换。
    /// The gap is absent when the returned order's top is not the model score order.
    #[cfg(any(test, feature = "bench-api"))]
    pub fn rank_with_local_context(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
    ) -> ContextRank {
        self.rank_with_local_context_prefiltered(context, texts, facts, left, None)
    }

    /// `rank_with_local_context` 的预筛版:比选窗口内容由小模型从
    /// `PREFILTER_POOL` 深的候选池里挑,见 `prefiltered_order`。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn rank_with_local_context_prefiltered(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        prefilter: Option<&mut Rerank>,
    ) -> ContextRank {
        if context.is_empty() {
            return ContextRank::default();
        }
        let started = Instant::now();
        let result = self
            .context_scores(context, texts, facts, true, settle_budget(), prefilter)
            .map_or_else(ContextRank::default, |order| {
                self.rank_scored(texts, facts, left, order)
            });
        self.metrics.record(started.elapsed());
        result
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn rank_scored(
        &self,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        mut order: Vec<ContextScore>,
    ) -> ContextRank {
        order.sort_unstable_by(|a, b| {
            b.fused
                .total_cmp(&a.fused)
                .then_with(|| b.index.cmp(&a.index))
        });
        let mut vetoed = false;
        if self.local_disagrees(left, texts, facts, order[0].index) {
            // 句末/独立位置更适合挑战者,不要拿它替换直连证据更强的首位。
            let head = order
                .iter()
                .position(|score| score.index == 0)
                .expect("leader was scored");
            order[..=head].rotate_right(1);
            vetoed = true;
        }
        if let Some(anchor) = self.restore_evidence_anchor(texts, facts, &order, &order[0]) {
            let at = order
                .iter()
                .position(|score| score.index == anchor)
                .expect("anchor was scored");
            order[..=at].rotate_right(1);
            vetoed = true;
        }
        let gap = (!vetoed)
            .then(|| order.get(1).map(|second| order[0].fused - second.fused))
            .flatten()
            .filter(|gap| gap.is_finite());
        ContextRank {
            order: order.into_iter().map(|score| score.index).collect(),
            gap,
        }
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn local_disagrees(
        &self,
        left: Option<&str>,
        texts: &[&str],
        facts: &[Fact],
        winner: usize,
    ) -> bool {
        winner != 0
            && facts[0].trusted_dictionary_hit
            && !facts[0].edited
            && (facts[winner].trusted_dictionary_hit || facts[winner].edited)
            && left.is_some_and(|left| {
                let (leader, challenger) = (texts[0], texts[winner]);
                self.inner
                    .adjacency_contradicts(left, leader, challenger)
                    // 跨读音纠错已经由完整上文打分;仅短窗口反对,不足以否决。
                    && (!facts[winner].edited
                        || self
                            .inner
                            .full_context_confirms_veto(left, leader, challenger))
            })
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn context_scores(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        keep_locked: bool,
        (max_cand, max_chars): (usize, usize),
        prefilter: Option<&mut Rerank>,
    ) -> Option<Vec<ContextScore>> {
        if texts.len() != facts.len() {
            return None;
        }
        let leader = facts.first()?;
        if leader.locked || !leader.answers_key || !self.known_text(texts[0]) {
            return None;
        }
        let anchor = facts.iter().position(|fact| fact.evidence_anchor);
        if anchor
            .is_some_and(|i| facts[i].locked || !facts[i].answers_key || !self.known_text(texts[i]))
        {
            return None;
        }
        let indices: Box<dyn Iterator<Item = usize>> = match prefilter {
            Some(filter) => Box::new(prefiltered_order(context, texts, facts, filter).into_iter()),
            None => Box::new(0..texts.len()),
        };
        let compared =
            self.window_indices(texts, facts, keep_locked, (max_cand, max_chars), indices)?;
        self.score_indices(context, texts, facts, compared)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn window_indices(
        &self,
        texts: &[&str],
        facts: &[Fact],
        keep_locked: bool,
        (max_cand, max_chars): (usize, usize),
        indices: impl Iterator<Item = usize>,
    ) -> Option<Vec<usize>> {
        let mut budget = max_chars;
        let mut compared = Vec::with_capacity(max_cand);
        let forced = facts
            .iter()
            .position(|fact| fact.evidence_anchor)
            .filter(|&i| i != 0);
        let indices = std::iter::once(0)
            .chain(forced)
            .chain(indices.filter(move |&i| i != 0 && Some(i) != forced));
        for index in indices {
            let fact = &facts[index];
            if !fact.answers_key || (keep_locked && fact.locked) || !self.known_text(texts[index]) {
                continue;
            }
            let chars = texts[index].chars().count();
            if compared.len() == max_cand || (chars > budget && compared.len() >= 2) {
                break;
            }
            budget = budget.saturating_sub(chars);
            compared.push(index);
        }
        (compared.len() >= 2).then_some(compared)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn score_indices(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        compared: Vec<usize>,
    ) -> Option<Vec<ContextScore>> {
        self.score_indices_with_options(context, texts, facts, compared, None)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn score_indices_with_options(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        compared: Vec<usize>,
        prune: Option<TriePruneConfig>,
    ) -> Option<Vec<ContextScore>> {
        let resume_cap = prune.and_then(|cfg| cfg.resume_cap);
        if let Some(cfg) = prune
            && cfg.prefix_depth > 0
            && cfg.keep_top_k > 0
            && compared.len() > cfg.keep_top_k
        {
            return self.score_indices_two_pass(context, texts, facts, compared, cfg);
        }
        let batch: Vec<&str> = compared.iter().map(|&index| texts[index]).collect();
        let scores = self
            .inner
            .log_probabilities_with_options(context, &batch, None, resume_cap);
        if scores.len() != compared.len() {
            return None;
        }
        let mut ranked = Vec::with_capacity(compared.len());
        for (at, (index, conditioned)) in compared.into_iter().zip(scores).enumerate() {
            let fact = &facts[index];
            let total = conditioned * batch[at].chars().count() as f32;
            let leading = if at == 0 { LEADER_BONUS } else { 0.0 };
            let fused = total + ENGINE_WEIGHT * (fact.score + fact.channel - fact.personal)
                - CHANNEL_WEIGHT * fact.channel
                + PERSONAL_WEIGHT * fact.personal
                + leading
                + lexicon_adjust(facts, index);
            // A non-finite model score or arithmetic overflow cannot rank anything: `total_cmp`
            // would place the `NaN` somewhere and the comparison would silently propagate.
            if !conditioned.is_finite() || !fused.is_finite() {
                return None;
            }
            ranked.push(ContextScore {
                index,
                fused,
                conditioned,
            });
        }
        Some(ranked)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn score_indices_two_pass(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        compared: Vec<usize>,
        cfg: TriePruneConfig,
    ) -> Option<Vec<ContextScore>> {
        use std::collections::HashMap;
        let full_longest = compared
            .iter()
            .map(|&index| texts[index].chars().count())
            .max()
            .unwrap_or(0);
        let mut unique_prefixes: Vec<&str> = Vec::new();
        let mut prefix_lens: Vec<usize> = Vec::new();
        let mut prefix_map: HashMap<&str, usize> = HashMap::new();
        let mut cand_prefix: Vec<(usize, usize, usize)> = Vec::with_capacity(compared.len());
        for &index in &compared {
            let text = texts[index];
            let mut chars = 0usize;
            let mut cut_byte = text.len();
            for (byte_pos, _) in text.char_indices() {
                if chars == cfg.prefix_depth {
                    cut_byte = byte_pos;
                }
                chars += 1;
            }
            let d = chars.min(cfg.prefix_depth);
            let slice = if chars <= cfg.prefix_depth {
                text
            } else {
                &text[..cut_byte]
            };
            let pidx = if let Some(&existing) = prefix_map.get(slice) {
                existing
            } else {
                let next = unique_prefixes.len();
                unique_prefixes.push(slice);
                prefix_lens.push(d);
                prefix_map.insert(slice, next);
                next
            };
            cand_prefix.push((pidx, d, chars));
        }

        let p1_scores = self.inner.log_probabilities_with_options(
            context,
            &unique_prefixes,
            Some(full_longest),
            None,
        );
        if p1_scores.len() != unique_prefixes.len() {
            return None;
        }

        let mut upper_bounds: Vec<(usize, f32)> = Vec::with_capacity(compared.len());
        let mut eng_terms: Vec<f32> = Vec::with_capacity(compared.len());
        for (at, (&index, &(pidx, d, chars))) in compared.iter().zip(&cand_prefix).enumerate() {
            let fact = &facts[index];
            let leading = if at == 0 { LEADER_BONUS } else { 0.0 };
            let eng = ENGINE_WEIGHT * (fact.score + fact.channel - fact.personal)
                - CHANNEL_WEIGHT * fact.channel
                + PERSONAL_WEIGHT * fact.personal
                + leading
                + lexicon_adjust(facts, index);
            eng_terms.push(eng);
            let rem = chars.saturating_sub(d);
            let prefix_total = p1_scores[pidx] * d as f32;
            let ub = prefix_total + (rem as f32) * cfg.eps_per_char + eng;
            upper_bounds.push((at, ub));
        }

        let mut pass2_positions: Vec<usize> = Vec::with_capacity(cfg.keep_top_k + 2);
        let mut selected = vec![false; compared.len()];
        let force_pos = |pos: usize, sel: &mut [bool], out: &mut Vec<usize>| {
            let (_, d, chars) = cand_prefix[pos];
            if chars > d && !sel[pos] {
                sel[pos] = true;
                out.push(pos);
            }
        };
        if !compared.is_empty() {
            force_pos(0, &mut selected, &mut pass2_positions);
        }
        if let Some(anchor_pos) = compared.iter().position(|&idx| facts[idx].evidence_anchor) {
            force_pos(anchor_pos, &mut selected, &mut pass2_positions);
        }
        let mut ranked_ub = upper_bounds.clone();
        ranked_ub.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (pos, _) in ranked_ub {
            if pass2_positions.len() >= cfg.keep_top_k {
                break;
            }
            let (_, d, chars) = cand_prefix[pos];
            if chars > d && !selected[pos] {
                selected[pos] = true;
                pass2_positions.push(pos);
            }
        }

        let mut pass2_lp: Vec<Option<f32>> = vec![None; compared.len()];
        if !pass2_positions.is_empty() {
            let pass2_texts: Vec<&str> = pass2_positions
                .iter()
                .map(|&pos| texts[compared[pos]])
                .collect();
            let p2_scores = self.inner.log_probabilities_with_options(
                context,
                &pass2_texts,
                Some(full_longest),
                cfg.resume_cap,
            );
            if p2_scores.len() != pass2_positions.len() {
                return None;
            }
            for (&pos, lp) in pass2_positions.iter().zip(p2_scores) {
                pass2_lp[pos] = Some(lp);
            }
        }

        let mut out = Vec::with_capacity(compared.len());
        for (at, &index) in compared.iter().enumerate() {
            let (pidx, d, chars) = cand_prefix[at];
            let conditioned = if chars <= d {
                p1_scores[pidx]
            } else if let Some(conditioned) = pass2_lp[at] {
                conditioned
            } else {
                continue;
            };
            let total = conditioned * chars as f32;
            let fused = total + eng_terms[at];
            if !conditioned.is_finite() || !fused.is_finite() {
                return None;
            }
            out.push(ContextScore {
                index,
                fused,
                conditioned,
            });
        }
        Some(out)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn restore_evidence_anchor(
        &self,
        texts: &[&str],
        facts: &[Fact],
        scores: &[ContextScore],
        winner: &ContextScore,
    ) -> Option<usize> {
        let anchor = scores
            .iter()
            .find(|score| facts[score.index].evidence_anchor)?;
        if !needs_context_evidence(&facts[anchor.index], &facts[winner.index]) {
            return None;
        }
        (!self.inner.context_reverses(
            texts[anchor.index],
            texts[winner.index],
            [anchor.conditioned, winner.conditioned],
        ))
        .then_some(anchor.index)
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn window_indices_trie_budget(
        &self,
        texts: &[&str],
        facts: &[Fact],
        keep_locked: bool,
        (max_cand, max_nodes): (usize, usize),
        indices: impl Iterator<Item = usize>,
    ) -> Option<(Vec<usize>, usize)> {
        use std::collections::HashMap;
        let mut nodes = 1usize;
        let mut children: HashMap<(usize, char), usize> = HashMap::new();
        let mut compared = Vec::with_capacity(max_cand);
        let forced = facts
            .iter()
            .position(|fact| fact.evidence_anchor)
            .filter(|&i| i != 0);
        let indices = std::iter::once(0)
            .chain(forced)
            .chain(indices.filter(move |&i| i != 0 && Some(i) != forced));
        'candidates: for index in indices {
            if compared.len() == max_cand {
                break;
            }
            let fact = &facts[index];
            if !fact.answers_key || (keep_locked && fact.locked) {
                continue;
            }
            let remaining = max_nodes.saturating_sub(nodes);
            let mut node = 0usize;
            let mut fresh = 0usize;
            let mut additions = Vec::new();
            for ch in texts[index].chars() {
                if let Some(&next) = children.get(&(node, ch)) {
                    node = next;
                } else {
                    if (fresh == remaining && compared.len() >= 2)
                        || self.inner.model().token(ch).is_none()
                    {
                        continue 'candidates;
                    }
                    let next = nodes + fresh;
                    fresh += 1;
                    additions.push((node, ch, next));
                    node = next;
                }
            }
            for (parent, ch, next) in additions {
                children.insert((parent, ch), next);
            }
            nodes += fresh;
            compared.push(index);
        }
        (compared.len() >= 2).then_some((compared, nodes))
    }

    /// Experimental unified single-pass zero-settle decision. This benchmark-only path
    /// scores one trie-node-budgeted window, applies the Set-Transformer residual head,
    /// and reports pruning decisions under the strict production guardrails.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_unified_realtime(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        budget: (usize, usize),
        full: &[bool],
        head: Option<&DecisionHead>,
        prune_threshold: f32,
    ) -> UnifiedDecision {
        self.decide_unified_realtime_with_config(
            context,
            texts,
            facts,
            left,
            budget,
            full,
            head,
            prune_threshold,
            None,
        )
    }

    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_unified_realtime_with_config(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        budget: (usize, usize),
        full: &[bool],
        head: Option<&DecisionHead>,
        prune_threshold: f32,
        trie_prune: Option<TriePruneConfig>,
    ) -> UnifiedDecision {
        self.decide_unified_realtime_v2(
            context,
            texts,
            facts,
            None,
            left,
            budget,
            full,
            head,
            MondrianThresholds::uniform(prune_threshold),
            trie_prune,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_unified_realtime_v2(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        meta: Option<&[ChannelMeta]>,
        left: Option<&str>,
        budget: (usize, usize),
        full: &[bool],
        head: Option<&DecisionHead>,
        thresholds: MondrianThresholds,
        trie_prune: Option<TriePruneConfig>,
    ) -> UnifiedDecision {
        let key = self.neural_query_key.take();
        let decision = self.decide_unified_realtime_keyed(
            context,
            texts,
            facts,
            meta,
            left,
            budget,
            full,
            head,
            thresholds,
            trie_prune,
            key.as_deref(),
        );
        self.neural_query_key = key;
        decision
    }

    /// Unified decision with optional session-memory fusion for a normalized input prefix.
    #[allow(clippy::too_many_arguments)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_unified_realtime_keyed(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        meta: Option<&[ChannelMeta]>,
        left: Option<&str>,
        budget: (usize, usize),
        full: &[bool],
        head: Option<&DecisionHead>,
        thresholds: MondrianThresholds,
        trie_prune: Option<TriePruneConfig>,
        key_prefix: Option<&str>,
    ) -> UnifiedDecision {
        let started = Instant::now();
        let result = self.decide_unified_inner(
            context,
            texts,
            facts,
            meta,
            left,
            budget,
            full,
            head,
            thresholds,
            trie_prune,
            key_prefix.map(|key| (key, started)),
        );
        self.metrics.record(started.elapsed());
        result
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(any(test, feature = "bench-api"))]
    fn decide_unified_inner(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        meta: Option<&[ChannelMeta]>,
        left: Option<&str>,
        budget: (usize, usize),
        full: &[bool],
        head: Option<&DecisionHead>,
        thresholds: MondrianThresholds,
        trie_prune: Option<TriePruneConfig>,
        cache_query: Option<(&str, Instant)>,
    ) -> UnifiedDecision {
        if texts.len() != facts.len() || full.len() != texts.len() {
            return UnifiedDecision::default();
        }
        let blank = context.is_empty();
        let original_facts = facts;
        let masked;
        let facts = if blank {
            masked = same_reading_with(facts, EditedAllow::None);
            if let Some(leader) = masked.first() {
                if leader.answers_key
                    && !leader.locked
                    && let Some(index) = masked
                        .iter()
                        .position(|fact| fact.evidence_anchor && fact.answers_key && !fact.locked)
                    && index != 0
                    && needs_context_evidence(&masked[index], leader)
                {
                    return UnifiedDecision {
                        promote: Some(index),
                        ..UnifiedDecision::default()
                    };
                }
                if leader.trusted_dictionary_hit || !leader.answers_key {
                    return UnifiedDecision::default();
                }
            }
            &masked
        } else {
            facts
        };
        let leader = match facts.first() {
            Some(leader) => leader,
            None => return UnifiedDecision::default(),
        };
        if leader.locked || !leader.answers_key || !self.known_text(texts[0]) {
            return UnifiedDecision::default();
        }
        let anchor = facts.iter().position(|fact| fact.evidence_anchor);
        if anchor
            .is_some_and(|i| facts[i].locked || !facts[i].answers_key || !self.known_text(texts[i]))
        {
            return UnifiedDecision::default();
        }
        let lm_start = Instant::now();
        let Some((compared, trie_nodes)) =
            self.window_indices_trie_budget(texts, facts, !blank, budget, 0..texts.len())
        else {
            return UnifiedDecision::default();
        };
        let admitted = compared.len();
        let Some(scores) =
            self.score_indices_with_options(context, texts, facts, compared.clone(), trie_prune)
        else {
            return UnifiedDecision::default();
        };
        let cache_boosts = cache_query.and_then(|(key, now)| {
            self.inner.neural_boosts(
                context,
                key,
                scores.iter().map(|score| texts[score.index]),
                now,
            )
        });
        let lm_ms = lm_start.elapsed().as_secs_f64() * 1000.0;
        if scores.len() < 2 {
            return UnifiedDecision::default();
        }
        let mut fused_order = scores.clone();
        fused_order.sort_unstable_by(|a, b| {
            b.fused
                .total_cmp(&a.fused)
                .then_with(|| b.index.cmp(&a.index))
        });
        let head_count = head.map(|_| fused_order.len().min(96)).unwrap_or(0);
        let mut effective = scores.clone();
        let mut remove_probs = vec![0.0f32; scores.len()];
        let mut head_indices = Vec::new();
        let mut head_ms = 0.0;
        let selected_storage: Vec<ContextScore>;
        if let Some(head) = head {
            let mut chosen: std::collections::HashSet<usize> = fused_order[..head_count]
                .iter()
                .map(|score| score.index)
                .collect();
            // The head was trained on the admission-order window whose first row is the
            // engine leader; keep that row even when depth-384 scoring pushes it outside
            // the fused-score top 96.
            if !chosen.contains(&0)
                && let Some(last) = fused_order.get(head_count.saturating_sub(1))
            {
                chosen.remove(&last.index);
            }
            chosen.insert(0);
            selected_storage = scores
                .iter()
                .filter(|score| chosen.contains(&score.index))
                .copied()
                .collect();
            let selected = &selected_storage[..];
            let input: Vec<DecisionCandidate> = selected
                .iter()
                .map(|score| {
                    let fact = &facts[score.index];
                    DecisionCandidate {
                        lp: score.conditioned,
                        fused: score.fused,
                        score: fact.score,
                        channel: fact.channel,
                        personal: fact.personal,
                        edited: fact.edited,
                        composed: fact.composed,
                        charwise: fact.charwise,
                        trusted: fact.trusted_dictionary_hit,
                        lexical_evidence: fact.lexical_evidence,
                        len: texts[score.index].chars().count(),
                        meta: meta
                            .and_then(|m| m.get(score.index).copied())
                            .unwrap_or_default(),
                    }
                })
                .collect();
            let head_start = Instant::now();
            let (delta, remove) = head.score_candidates(&input, context);
            head_ms = head_start.elapsed().as_secs_f64() * 1000.0;
            for ((score, delta), prob) in selected.iter().zip(delta).zip(remove) {
                if let Some(slot) = effective.iter_mut().find(|item| item.index == score.index) {
                    slot.fused = finite(slot.fused + delta);
                }
                if let Some(pos) = scores.iter().position(|item| item.index == score.index) {
                    remove_probs[pos] = prob;
                }
                head_indices.push(score.index);
            }
        }
        if let Some(boosts) = cache_boosts {
            for (score, boost) in effective.iter_mut().zip(boosts) {
                score.fused += boost;
            }
            if head_count != 0 {
                fused_order.clone_from(&effective);
                fused_order.sort_unstable_by(|a, b| {
                    b.fused
                        .total_cmp(&a.fused)
                        .then_with(|| b.index.cmp(&a.index))
                });
            }
        }
        let ranked_top = if head_count != 0 {
            let top_effective: Vec<ContextScore> = effective
                .iter()
                .filter(|score| head_indices.contains(&score.index))
                .copied()
                .collect();
            self.rank_scored(texts, facts, left, top_effective).order
        } else {
            self.rank_scored(texts, facts, left, effective.clone())
                .order
        };
        let mut order = ranked_top.clone();
        if head_count != 0 {
            let mut rest: Vec<_> = fused_order
                .iter()
                .map(|score| score.index)
                .filter(|index| !order.contains(index))
                .collect();
            order.append(&mut rest);
        }
        let div_lambda = trie_prune.map_or(0.0, |cfg| cfg.diversity_lambda);
        if div_lambda > 0.0 && order.len() > 4 {
            let score_map: std::collections::HashMap<usize, f32> =
                effective.iter().map(|s| (s.index, s.fused)).collect();
            diversify_tail(&mut order, &score_map, texts, div_lambda);
        }
        let promote = if blank {
            self.pick_scored(context, texts, facts, left, &effective)
        } else {
            None
        };
        let top = order.first().copied();
        let mut pruned = Vec::new();
        let mut probs_out = Vec::new();
        if head_count != 0 {
            for (pos, score) in scores.iter().enumerate() {
                let index = score.index;
                if !head_indices.contains(&index) {
                    continue;
                }
                let fact = original_facts[index];
                if Some(index) == top
                    || fact.trusted_dictionary_hit
                    || fact.locked
                    || fact.personal > 0.0
                    || !full[index]
                {
                    continue;
                }
                probs_out.push((index, remove_probs[pos]));
                let thr = thresholds.for_candidate(!blank, texts[index].chars().count());
                if remove_probs[pos] >= thr {
                    pruned.push(index);
                }
            }
        }
        UnifiedDecision {
            order,
            promote,
            pruned,
            remove_probs: probs_out,
            compared,
            admitted,
            trie_nodes,
            lm_ms,
            head_ms,
        }
    }

    /// Offline only: change the compared candidates while reusing settled scoring and display decisions.
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn admission_replay(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        prefilter: &mut Rerank,
        families: Option<&[Option<&str>]>,
    ) -> AdmissionReplay {
        let Some(leader) = facts.first() else {
            return AdmissionReplay::default();
        };
        let blank = context.is_empty();
        if blank {
            if leader.answers_key
                && !leader.locked
                && let Some(index) = facts
                    .iter()
                    .position(|f| f.evidence_anchor && f.answers_key && !f.locked)
                && index != 0
                && needs_context_evidence(&facts[index], leader)
            {
                return AdmissionReplay {
                    promote: Some(index),
                    ..AdmissionReplay::default()
                };
            }
            if leader.trusted_dictionary_hit || !leader.answers_key {
                return AdmissionReplay::default();
            }
        }
        let masked;
        let facts = if blank {
            masked = same_reading(facts);
            &masked
        } else {
            facts
        };
        if texts.len() != facts.len()
            || facts[0].locked
            || !facts[0].answers_key
            || !self.known_text(texts[0])
            || facts
                .iter()
                .find(|f| f.evidence_anchor)
                .is_some_and(|f| f.locked || !f.answers_key)
            || facts
                .iter()
                .position(|f| f.evidence_anchor)
                .is_some_and(|i| !self.known_text(texts[i]))
        {
            return AdmissionReplay::default();
        }
        let priority = if blank {
            (0..texts.len()).collect()
        } else {
            prefiltered_order(context, texts, facts, prefilter)
        };
        let budget = if blank {
            EMPTY_SETTLE_BUDGET
        } else {
            settle_budget()
        };
        let Some(mut compared) =
            self.window_indices(texts, facts, !blank, budget, priority.iter().copied())
        else {
            return AdmissionReplay::default();
        };
        let mut swaps = Vec::new();
        if let Some(families) = families {
            use std::collections::{HashMap, HashSet, VecDeque};
            assert_eq!(families.len(), texts.len());
            let mut groups: HashSet<_> = compared.iter().filter_map(|&i| families[i]).collect();
            let mut seen_groups = HashSet::new();
            let mut seen_texts: HashSet<_> = compared.iter().map(|&i| texts[i]).collect();
            let admitted: HashSet<_> = compared.iter().copied().collect();
            let class = |i: usize| (texts[i].chars().count(), facts[i].edited);
            let mut choices: HashMap<_, VecDeque<usize>> = HashMap::new();
            for i in priority.into_iter().filter(|i| !admitted.contains(i)) {
                let f = &facts[i];
                if families[i].is_some()
                    && f.answers_key
                    && !f.locked
                    && !f.evidence_anchor
                    && !f.trusted_dictionary_hit
                    && self.known_text(texts[i])
                {
                    choices.entry(class(i)).or_default().push_back(i);
                }
            }
            for i in &mut compared {
                let Some(group) = families[*i] else { continue };
                if seen_groups.insert(group)
                    || *i == 0
                    || facts[*i].evidence_anchor
                    || facts[*i].locked
                    || facts[*i].trusted_dictionary_hit
                {
                    continue;
                }
                let Some(queue) = choices.get_mut(&class(*i)) else {
                    continue;
                };
                while let Some(j) = queue.pop_front() {
                    if groups.contains(families[j].unwrap()) || !seen_texts.insert(texts[j]) {
                        continue;
                    }
                    groups.insert(families[j].unwrap());
                    swaps.push((*i, j));
                    *i = j;
                    break;
                }
            }
        }
        let Some(scores) = self.score_indices(context, texts, facts, compared) else {
            return AdmissionReplay::default();
        };
        let scored = scores.iter().map(|s| (s.index, s.fused)).collect();
        let (order, promote) = if blank {
            (
                Vec::new(),
                self.pick_scored(context, texts, facts, left, &scores),
            )
        } else {
            (self.rank_scored(texts, facts, left, scores).order, None)
        };
        AdmissionReplay {
            scored,
            order,
            promote,
            swaps,
        }
    }

    /// Export each possible fused-score winner and the head after production vetoes.
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn context_replay(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        prefilter: &mut Rerank,
    ) -> Vec<ContextReplayCandidate> {
        if context.is_empty() {
            return Vec::new();
        }
        let Some(scores) = self.context_scores(
            context,
            texts,
            facts,
            true,
            settle_budget(),
            Some(prefilter),
        ) else {
            return Vec::new();
        };
        let leader = &scores[0];
        scores
            .iter()
            .map(|score| {
                let winner = if self.local_disagrees(left, texts, facts, score.index) {
                    leader
                } else {
                    score
                };
                let protected_head = self
                    .restore_evidence_anchor(texts, facts, &scores, winner)
                    .unwrap_or(winner.index);
                ContextReplayCandidate {
                    index: score.index,
                    fused: score.fused,
                    protected_head,
                }
            })
            .collect()
    }

    /// 比选窗口内各候选的混合目标得分,按降序返回 `(候选下标, 得分)`。
    /// 诊断用;不改变 `decide` 的门控语义(local_disagrees 等在调用方之外)。
    #[doc(hidden)]
    #[cfg(any(test, feature = "bench-api"))]
    pub fn context_scored(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
    ) -> Vec<(usize, f32)> {
        let Some(scores) = self.context_scores(context, texts, facts, false, settle_budget(), None)
        else {
            return Vec::new();
        };
        let mut order: Vec<_> = scores
            .into_iter()
            .map(|score| (score.index, score.fused))
            .collect();
        order.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        order
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn decide_inner_with_margin(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        min_margin: f32,
    ) -> Option<usize> {
        if texts.len() != facts.len() {
            return None;
        }
        self.inner.best_where_margin(
            context,
            texts,
            |index| CandidateFacts {
                answers_key: facts[index].answers_key,
                trusted_dictionary_hit: facts[index].trusted_dictionary_hit,
            },
            min_margin,
        )
    }

    /// 停顿重排。有上文时与 8M 用同一个目标,只是模型更大;没有上文时用同一个
    /// 融合目标裁决,精确可信首位不动,也不让给改动过的读法(开发呢 → 开发了)。
    /// 调用方只应在静默停顿、未翻页、未移动高亮且组合仍活跃时使用。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_settled(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
    ) -> Option<usize> {
        self.decide_settled_with_local_context(context, texts, facts, None)
    }

    /// 带相邻上屏词的停顿决策。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_settled_with_local_context(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
    ) -> Option<usize> {
        self.decide_settled_prefiltered(context, texts, facts, left, None)
    }

    /// 停顿决策的预筛版:有上文时比选窗口由小模型从 `PREFILTER_POOL` 深的
    /// 候选池里挑(便宜模型检索、贵模型裁决);无上文时预筛不起作用。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn decide_settled_prefiltered(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        prefilter: Option<&mut Rerank>,
    ) -> Option<usize> {
        let started = Instant::now();
        let result = self.decide_settled_inner(context, texts, facts, left, prefilter);
        self.metrics.record(started.elapsed());
        result
    }

    #[cfg(any(test, feature = "bench-api"))]
    fn decide_settled_inner(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: &[Fact],
        left: Option<&str>,
        prefilter: Option<&mut Rerank>,
    ) -> Option<usize> {
        if !context.is_empty() {
            return self.decide_in_context(context, texts, facts, left, settle_budget(), prefilter);
        }
        let leader = facts.first()?;
        if texts.len() != facts.len() {
            return None;
        }
        if leader.answers_key
            && !leader.locked
            && let Some(index) = facts
                .iter()
                .position(|fact| fact.evidence_anchor && fact.answers_key && !fact.locked)
            && index != 0
            && needs_context_evidence(&facts[index], leader)
        {
            return Some(index);
        }
        if leader.trusted_dictionary_hit || !leader.answers_key {
            return None;
        }
        // 空上文用与有上文完全相同的融合裁决:模型整段对数概率 + 引擎分 − 读法
        // 代价,首位照常拿 LEADER_BONUS。same_reading 仍然把「未改动首位换成
        // 改动读法」(开发呢→开发了)挡在比选集合之外;可信整键命中依然不动。
        // `LY_EDITED_ALLOW` 是实验开关:默认 `None` 与旧行为逐位相同。
        let masked = same_reading_with(facts, edited_allow().unwrap_or(EditedAllow::None));
        self.decide_in_context(context, texts, &masked, left, EMPTY_SETTLE_BUDGET, None)
    }

    /// 每条候选的每字符平均对数概率,按输入顺序返回。评测与诊断用。
    #[cfg(any(test, feature = "bench-api"))]
    pub fn scores(&mut self, context: &str, texts: &[&str]) -> Vec<f32> {
        self.inner.log_probabilities(context, texts)
    }

    /// Whether every character in `text` has a token in this model. Candidates containing an
    /// unknown character share one `<unk>` score, which says nothing about the candidate itself.
    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn known_text(&self, text: &str) -> bool {
        self.inner.known_text(text)
    }

    /// Test-only constructor around a synthetic model; production callers load a [`Model`].
    #[cfg(test)]
    pub(crate) fn for_test(inner: Reranker) -> Self {
        Self {
            inner,
            metrics: Arc::new(LatencyMetrics::default()),
            neural_query_key: None,
        }
    }
}

/// 预筛窗口序:首位候选固定领头,其余整键候选按小模型的混合分
/// (整段对数概率 + 引擎分 − 读法代价,与裁决目标同源、不含首位加成)
/// 降序排列。小模型只决定「谁值得进窗」,窗口内的先后仍由裁决模型说了算。
#[cfg(any(test, feature = "bench-api"))]
fn prefiltered_order(
    context: &str,
    texts: &[&str],
    facts: &[Fact],
    filter: &mut Rerank,
) -> Vec<usize> {
    let indices: Vec<usize> = (0..texts.len())
        .filter(|&index| facts[index].answers_key && filter.known_text(texts[index]))
        .take(prefilter_pool())
        .collect();
    if indices.len() <= 1 {
        return indices;
    }
    let batch: Vec<&str> = indices.iter().map(|&index| texts[index]).collect();
    let scores = filter.inner.prefilter_scores(context, &batch);
    if scores.len() != indices.len() || scores.iter().any(|score| !score.is_finite()) {
        return indices;
    }
    let mut keyed: Vec<(usize, f32)> = indices
        .iter()
        .copied()
        .zip(scores)
        .map(|(index, score)| {
            let fact = &facts[index];
            let total = score * texts[index].chars().count() as f32;
            (
                index,
                total + ENGINE_WEIGHT * (fact.score + fact.channel - fact.personal)
                    - CHANNEL_WEIGHT * fact.channel
                    + PERSONAL_WEIGHT * fact.personal,
            )
        })
        .collect();
    keyed[1..].sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
    keyed.into_iter().map(|(index, _)| index).collect()
}

/// 没有上文时模型只能比字频,不凭它把没改动过的首位换成改动过的读法。
/// `LY_EDITED_MARGIN` 设成非负值后放开这条限制,并要求修正读法多领先这么多才换。
#[cfg(any(test, feature = "bench-api"))]
fn edited_margin() -> Option<f32> {
    static M: std::sync::OnceLock<Option<f32>> = std::sync::OnceLock::new();
    *M.get_or_init(|| {
        std::env::var("LY_EDITED_MARGIN")
            .ok()
            .and_then(|value| value.parse().ok())
    })
}

#[cfg(any(test, feature = "bench-api"))]
fn same_reading(facts: &[Fact]) -> Vec<Fact> {
    same_reading_with(facts, EditedAllow::None)
}

/// 空上文时「放开改动读法」的实验条件,默认 [`EditedAllow::None`]。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg(any(test, feature = "bench-api"))]
enum EditedAllow {
    /// 改动过的读法不能被顶上(旧默认)。
    None,
    /// 无条件放开(= 旧 `LY_EDITED_MARGIN` 的行为)。
    All,
    /// 只有整池没有「未改动且词典可证」的读法时才放开:字面读不通 ⇒ 当作手误。
    Scope,
    /// 只放开本身有词典证据的改动读法。
    Evidenced,
    /// 只放开代价高于「一次廉价修正」的改动读法:单价读法有歧义时让引擎首位站着。
    Costly,
}

/// 一次模糊音/手误修正的代价(`core` 的 `FUZZY_COST`,同为 ln 2)。
/// 改动代价严格高于它,说明这个读法不是「换一个近邻键」级别的歧义。
#[cfg(any(test, feature = "bench-api"))]
const ONE_EDIT_COST: f32 = std::f32::consts::LN_2;

#[cfg(any(test, feature = "bench-api"))]
fn edited_allow() -> Option<EditedAllow> {
    static A: std::sync::OnceLock<Option<EditedAllow>> = std::sync::OnceLock::new();
    *A.get_or_init(|| match std::env::var("LY_EDITED_ALLOW").ok().as_deref() {
        Some("all") => Some(EditedAllow::All),
        Some("scope") => Some(EditedAllow::Scope),
        Some("evidenced") => Some(EditedAllow::Evidenced),
        Some("costly") => Some(EditedAllow::Costly),
        _ => None,
    })
}

/// 决定哪些候选可以和首位一起比选。
#[cfg(any(test, feature = "bench-api"))]
fn same_reading_with(facts: &[Fact], allow: EditedAllow) -> Vec<Fact> {
    let edited = facts.first().is_some_and(|fact| fact.edited);
    let scope = !facts
        .iter()
        .any(|fact| !fact.edited && fact.lexical_evidence);
    facts
        .iter()
        .map(|fact| {
            let editable = match allow {
                EditedAllow::None => !fact.edited,
                EditedAllow::All => true,
                EditedAllow::Scope => !fact.edited || scope,
                EditedAllow::Evidenced => !fact.edited || fact.lexical_evidence,
                EditedAllow::Costly => !fact.edited || fact.channel > ONE_EDIT_COST,
            };
            Fact {
                answers_key: fact.answers_key && (edited || editable),
                ..*fact
            }
        })
        .collect()
}

pub mod settle {
    /// 停顿结果能否落地:输入没变、还在一页的首行、组合仍在。
    pub fn result_is_current(
        engine_revision: u64,
        result_revision: u64,
        page: usize,
        highlight: usize,
        composing: bool,
    ) -> bool {
        engine_revision == result_revision && page == 0 && highlight == 0 && composing
    }
}
