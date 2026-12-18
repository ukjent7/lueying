//! 重排器:用语言模型给引擎候选重新排序。
//!
//! 可比集的判定与提位阈值在这里;每轮的续跑状态与批式评分计划也归它持有,
//! 前向算术交给 [`crate::lm::forward`]。

use std::sync::{Arc, OnceLock};

use crate::lm::forward::{
    BatchContext, BatchRow, BatchScratch, BatchStates, HiddenState, Prefix, TailRun, TerminalState,
};
use crate::lm::model::SentenceModel;
use crate::lm::{CandidateFacts, DICTIONARY_SOURCES, continuation};
/// How many comparable candidates are scored. The engine rarely returns more than a handful that
/// answer the same key — two in almost every real case — so this is a ceiling on the worst case
/// rather than a limit that normally binds.
pub(crate) const COMPARED: usize = 9;

/// The bounded set of candidate indices that answer the current key. Keeping the ceiling in the
/// type avoids allocating a temporary `Vec` before every reranking call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Compared {
    pub(crate) indices: [usize; COMPARED],
    pub(crate) len: usize,
}

impl Compared {
    fn new() -> Self {
        Self {
            indices: [0; COMPARED],
            len: 0,
        }
    }

    fn push(&mut self, index: usize) {
        self.indices[self.len] = index;
        self.len += 1;
    }

    pub(crate) fn as_slice(&self) -> &[usize] {
        &self.indices[..self.len]
    }
}

impl std::fmt::Debug for Reranker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Reranker")
            .field("model", &self.model)
            .field("prefix_cached", &self.cached.is_some())
            .finish()
    }
}

/// 重排工作量计数,只在 `LY_RERANK_STATS=1` 时累加。
///
/// 用来回答一个具体问题:跨按键的前缀缓存到底有没有命中。前缀是**已上屏**的
/// 上下文,不是正在打的拼音,所以同一个词在几个按键之间反复打分时,前缀应当
/// 逐 token 复用;命不中就意味着每次决策都在重跑 19 个字符的上下文。
pub mod stats {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub static CALLS: AtomicU64 = AtomicU64::new(0);
    /// 前缀整段重算(未命中)。
    pub static PREFIX_FRESH: AtomicU64 = AtomicU64::new(0);
    /// 前缀 token 完全相同,整段复用。
    pub static PREFIX_SAME: AtomicU64 = AtomicU64::new(0);
    /// 新前缀以旧前缀开头,只补算新增位置。
    pub static PREFIX_EXTEND: AtomicU64 = AtomicU64::new(0);
    /// 前缀新算 / 复用掉的 token 数。
    pub static PREFIX_TOKENS_RUN: AtomicU64 = AtomicU64::new(0);
    pub static PREFIX_TOKENS_REUSED: AtomicU64 = AtomicU64::new(0);
    /// 候选:条数、尾音新跑的字符、接上上一次决策省掉的字符。
    pub static CANDIDATES: AtomicU64 = AtomicU64::new(0);
    pub static TAIL_CHARS: AtomicU64 = AtomicU64::new(0);
    pub static TAIL_SPLICED: AtomicU64 = AtomicU64::new(0);

    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("LY_RERANK_STATS").is_ok_and(|value| value == "1"))
    }

    pub fn bump(counter: &AtomicU64, by: u64) {
        if on() {
            counter.fetch_add(by, Ordering::Relaxed);
        }
    }

    pub fn report() {
        if !on() {
            return;
        }
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        eprintln!(
            "重排工作量:调用 {}  前缀[新算 {} / 复用 {} / 补算 {}]  token[新算 {} / 复用 {}]  候选 {} 条  尾音[新跑 {} / 接续 {}]",
            get(&CALLS),
            get(&PREFIX_FRESH),
            get(&PREFIX_SAME),
            get(&PREFIX_EXTEND),
            get(&PREFIX_TOKENS_RUN),
            get(&PREFIX_TOKENS_REUSED),
            get(&CANDIDATES),
            get(&TAIL_CHARS),
            get(&TAIL_SPLICED),
        );
    }
}

/// A model plus the prefix it last ran, so that typing does not re-run the committed text.
///
/// The prefix is the expensive half of a short decision — nineteen characters of context cost about
/// as much as the candidates themselves — and it only changes when something is committed, not on
/// every keystroke. Holding it across keystrokes is what puts the decision inside a frame.
pub struct Reranker {
    /// Shared, because the weights are read-only and a host opens a session per focus change.
    /// Only the cached prefix belongs to one session.
    pub(crate) model: Arc<SentenceModel>,
    pub(crate) cached: Option<(Vec<u32>, Prefix<'static>)>,
    /// What the previous decision ended up knowing, one entry per candidate it scored: the tokens
    /// it ran, the state it left the model in, and the log-probability accumulated over them.
    ///
    /// A keystroke rescores candidates that are mostly the previous keystroke's candidates with a
    /// character added, so most of each candidate has already been run. Measured on the sentence
    /// eval driven through the real runtime, 61% of the characters scored are a prefix of
    /// something the previous keystroke scored. Keeping only the previous decision bounds this to
    /// one entry per candidate; keeping more would grow without a ceiling for reuse that was not
    /// measured to be there.
    pub(crate) resume: Vec<(Vec<u32>, Arc<TailRun>)>,
    /// A spare vector whose allocation is reused while the previous decision remains available
    /// for prefix matching.
    pub(crate) resume_scratch: Vec<(Vec<u32>, Arc<TailRun>)>,
    /// `best_where` only needs scores until it has chosen an index; keep that short result buffer
    /// between keystrokes instead of allocating it for every decision.
    pub(crate) scores_scratch: Vec<f32>,
    scratch: BatchScratch,
    neural_cache: Option<crate::neural_cache::NeuralCache>,
}

impl Drop for Reranker {
    fn drop(&mut self) {
        stats::report();
    }
}

impl Reranker {
    pub fn new(model: Arc<SentenceModel>) -> Self {
        Self {
            model,
            cached: None,
            resume: Vec::new(),
            resume_scratch: Vec::new(),
            scores_scratch: Vec::new(),
            scratch: BatchScratch::default(),
            neural_cache: None,
        }
    }

    pub(crate) fn clear_history(&mut self) {
        self.clear_prefix();
        if let Some(cache) = &mut self.neural_cache {
            cache.clear();
        }
    }

    fn clear_prefix(&mut self) {
        self.cached = None;
        self.clear_resume();
    }

    /// Enable session memory on demand. Disabling it discards all recorded events.
    pub fn set_neural_cache_enabled(&mut self, enabled: bool) {
        if enabled {
            self.neural_cache.get_or_insert_with(Default::default);
        } else {
            self.neural_cache = None;
        }
    }

    pub(crate) fn has_neural_memory(&self) -> bool {
        self.neural_cache
            .as_ref()
            .is_some_and(|cache| !cache.is_empty())
    }

    pub(crate) fn release_workspace(&mut self) {
        let mut idle = Self::new(Arc::clone(&self.model));
        idle.neural_cache = self.neural_cache.take();
        *self = idle;
    }

    /// Record a confirmation using the left context as it stood before the commit.
    pub fn record_neural_commit(
        &mut self,
        event_id: u64,
        context: &str,
        word: &str,
        key_prefix: &str,
        now: std::time::Instant,
        weight: f32,
    ) -> bool {
        if self.neural_cache.is_none() {
            return false;
        }
        let hidden = self.neural_context(context);
        self.neural_cache.as_mut().unwrap().record(
            event_id,
            word,
            key_prefix,
            &hidden.values,
            now,
            weight,
        )
    }

    pub fn withdraw_neural_commit(&mut self, event_id: u64) {
        if let Some(cache) = &mut self.neural_cache {
            cache.withdraw(event_id);
        }
    }

    /// Return cache boosts for a normalized key prefix, or `None` if memory is inactive.
    pub fn neural_cache_scores(
        &self,
        context: &str,
        key_prefix: &str,
        candidates: &[&str],
        now: std::time::Instant,
    ) -> Option<Vec<f32>> {
        self.neural_boosts(context, key_prefix, candidates.iter().copied(), now)
    }

    pub(crate) fn neural_boosts<'a>(
        &self,
        context: &str,
        key_prefix: &str,
        candidates: impl ExactSizeIterator<Item = &'a str> + Clone,
        now: std::time::Instant,
    ) -> Option<Vec<f32>> {
        let cache = self
            .neural_cache
            .as_ref()
            .filter(|cache| !cache.is_empty())?;
        let hidden = self.neural_context(context);
        Some(cache.score_iter(&hidden.values, key_prefix, candidates, now))
    }

    pub(crate) fn neural_context(&self, context: &str) -> Arc<HiddenState> {
        // The window used for memory is independent of the lengths of the candidates.
        let tokens = self.model.prefix_tokens(context, 0);
        if let Some((cached, prefix)) = &self.cached
            && *cached == tokens
        {
            return Arc::clone(&prefix.last_hidden);
        }
        self.model.run_prefix(&tokens).last_hidden
    }

    /// Candidate states describe runs that started after the old prefix. A longer context
    /// changes what those runs should have attended to, so only the prefix itself survives.
    fn clear_resume(&mut self) {
        self.resume.clear();
        self.resume_scratch.clear();
    }

    pub fn model(&self) -> &SentenceModel {
        &self.model
    }

    /// The index of the candidate the model prefers over the engine's leader, or `None` to leave the
    /// order alone. Both slices are the engine's candidate list in its own order, and the returned
    /// index refers to that list.
    ///
    /// **This infers comparability from character count, which is only a proxy, and it is the wrong
    /// proxy as soon as the engine corrects what was typed.** Candidates of the leader's length are
    /// assumed to have answered the same key. That holds while one key has one segmentation, and
    /// breaks when it does not: `xian` reads as 现 or as 西安, both consuming the whole key, and this
    /// method compares only whichever of the two matches the leader. Fuzzy pinyin also makes the
    /// dictionary test wrong here, because `sources` cannot say whether a dictionary hit landed on
    /// the key the user typed or on a fuzz-expanded variant of it.
    ///
    /// Kept because it is the one call an engine using the same source numbering can make without
    /// supplying anything else. An engine that corrects input should use [`Reranker::best_where`],
    /// which asks for both facts instead of guessing at them.
    pub fn best(&mut self, context: &str, texts: &[&str], sources: &[u8]) -> Option<usize> {
        let width = texts.first().map_or(0, |text| text.chars().count());
        self.best_where(context, texts, |index| CandidateFacts {
            answers_key: texts
                .get(index)
                .is_some_and(|text| text.chars().count() == width),
            trusted_dictionary_hit: sources
                .get(index)
                .is_some_and(|source| DICTIONARY_SOURCES.contains(source)),
        })
    }

    /// The same decision with the caller supplying what only the engine knows about each candidate.
    ///
    /// See [`CandidateFacts`] for what the two fields mean and why neither can be derived from the
    /// candidate strings. The comparable set is every candidate that answers the key, capped at nine;
    /// the decision is declined when the leader is an exact dictionary hit on the typed key, when the
    /// leader does not itself answer the key, or when fewer than two candidates do.
    ///
    /// **Candidates that answer the key are compared even when they are different numbers of
    /// characters.** The scores are per-character means for exactly this reason. A summed
    /// log-probability would rank the shortest candidate first regardless of quality, which is what
    /// makes a mixed-length list dangerous — but "mixed length" was never the thing to exclude.
    /// Prefixes and predictive completions have to be excluded because they answer a different key,
    /// not because of their length, and `answers_key` says so directly.
    pub fn best_where(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: impl Fn(usize) -> CandidateFacts,
    ) -> Option<usize> {
        self.best_where_margin(context, texts, facts, 0.0)
    }

    /// [`Reranker::best_where`] with a minimum lead. A promotion is declined unless the model's
    /// preferred candidate beats the engine's leader by at least `min_margin` in mean
    /// log-probability per character. A zero margin reproduces `best_where`.
    ///
    /// Small score gaps are noise: the shared benchmark showed the 8M model lowering top-1 when it
    /// was allowed to act on them, while clear leads still help. The caller picks the margin because
    /// it knows which model and latency budget the decision belongs to.
    pub fn best_where_margin(
        &mut self,
        context: &str,
        texts: &[&str],
        facts: impl Fn(usize) -> CandidateFacts,
        min_margin: f32,
    ) -> Option<usize> {
        if texts.is_empty() || !self.known_text(texts[0]) {
            return None;
        }
        let considered = comparable(texts.len(), &facts)?;
        // The model has no token for these characters. Their shared <unk> score is not evidence
        // about the candidate, so they must stay in engine order rather than compete with words
        // the model can actually read.
        let mut readable = Compared::new();
        for &index in considered.as_slice() {
            if self.known_text(texts[index]) {
                readable.push(index);
            }
        }
        if readable.len < 2 {
            return None;
        }
        let considered = readable;
        let mut scores = std::mem::take(&mut self.scores_scratch);
        self.score_indices_into(
            context,
            texts,
            considered.as_slice().iter().copied(),
            &mut scores,
        );
        let mut best = 0;
        for (index, score) in scores.iter().enumerate() {
            if *score > scores[best] {
                best = index;
            }
        }
        let promoted = (best != 0 && scores[best] - scores[0] >= min_margin)
            .then_some(considered.as_slice()[best]);
        self.scores_scratch = scores;
        promoted
    }

    /// Whether every character in `text` has a model token. Candidates containing an unknown
    /// character must not be ranked by the model: all of them share one `<unk>` score, which is a
    /// statement about the fallback token rather than about the candidate.
    pub(crate) fn known_text(&self, text: &str) -> bool {
        text.chars().all(|c| self.model.token(c).is_some())
    }

    /// Mean log-probability per character for each candidate, in the order given.
    ///
    /// Exposed because the model's opinion is only one term in the decision: combining it with the
    /// evidence the engine already has is a different question from letting it decide alone, and
    /// answering that question needs the numbers rather than the verdict.
    pub fn log_probabilities(&mut self, context: &str, candidates: &[&str]) -> Vec<f32> {
        self.score(context, candidates)
    }

    pub fn log_probabilities_with_options(
        &mut self,
        context: &str,
        candidates: &[&str],
        longest_override: Option<usize>,
        resume_cap: Option<usize>,
    ) -> Vec<f32> {
        let mut scores = Vec::new();
        self.score_indices_with_options(
            context,
            candidates,
            0..candidates.len(),
            &mut scores,
            longest_override,
            resume_cap,
            None,
            None,
        );
        scores
    }

    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn prefilter_scores(&self, context: &str, words: &[&str]) -> Vec<f32> {
        const BLOCK: usize = 16;
        let longest = words.iter().map(|s| s.chars().count()).max().unwrap_or(0);
        let prefix = self
            .model
            .run_prefix(&self.model.prefix_tokens(context, longest));
        let mut out = Vec::with_capacity(words.len());
        for chunk in words.chunks(BLOCK) {
            out.extend(self.model.score_from_prefix(&prefix, chunk, None));
        }
        out
    }

    /// Test whether the scored left context actually changes the model's preference.
    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn context_reverses(
        &self,
        anchor: &str,
        challenger: &str,
        conditioned: [f32; 2],
    ) -> bool {
        let Some((_, prefix)) = &self.cached else {
            return false;
        };
        let width = anchor.chars().count();
        if prefix.length <= 1
            || width == 0
            || challenger.chars().count() != width
            || width > self.model.config.context.saturating_sub(prefix.length)
            || !conditioned.into_iter().all(f32::is_finite)
            || conditioned[1] <= conditioned[0]
        {
            return false;
        }
        let plain = self.model.score("", &[anchor, challenger]);
        matches!(plain.as_slice(), [a, b] if a.is_finite() && b.is_finite() && a > b)
    }

    /// Compare connecting the last committed word with starting a new sentence after it.
    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn adjacency_contradicts(&self, left: &str, leader: &str, challenger: &str) -> bool {
        let width = leader.chars().count();
        if left.is_empty()
            || width == 0
            || challenger.chars().count() != width
            || !left
                .chars()
                .chain(leader.chars())
                .chain(challenger.chars())
                .chain(['。'])
                .all(|c| self.model.token(c).is_some())
        {
            return false;
        }
        let detached = format!("{left}。");
        let prefix_len = 1 + detached.chars().count();
        // If either half is truncated, this is not a comparison of the same junction.
        if self.model.prefix_tokens(&detached, width).len() != prefix_len
            || prefix_len + width > self.model.config.context
        {
            return false;
        }
        // Independent short probes leave the full-context prefix and tail cache intact.
        let words = [leader, challenger];
        let adjacent = self.model.score(left, &words);
        let detached = self.model.score(&detached, &words);
        opposing_boundary_evidence(&adjacent, &detached)
    }

    /// Confirm a local veto against the actual prefix and candidates just scored.
    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn full_context_confirms_veto(
        &self,
        left: &str,
        leader: &str,
        challenger: &str,
    ) -> bool {
        let Some((tokens, prefix)) = &self.cached else {
            return false;
        };
        if left
            .chars()
            .map(|c| self.model.token(c))
            .eq(tokens[1..].iter().copied().map(Some))
        {
            // The model saw no additional context; the local comparison already used this prefix.
            return true;
        }
        let width = leader.chars().count();
        if prefix.length + 1 + width > self.model.config.context {
            return false;
        }
        let words = [leader, challenger];
        let adjacent = words.map(|word| {
            let tokens = self.model.encode_limited(word, width);
            self.resume
                .iter()
                .find(|(scored, _)| *scored == tokens)
                .and_then(|(_, run)| run.cumulative.last())
                .map_or(f32::NAN, |total| total / width as f32)
        });
        if !adjacent.iter().all(|score| score.is_finite()) {
            return false;
        }
        let Some(boundary) = self.model.token('。') else {
            return false;
        };
        // Score only the counterfactual tail; it shares the same full-context KV.
        let detached = self.model.score_from_prefix(prefix, &words, Some(boundary));
        opposing_boundary_evidence(&adjacent, &detached)
    }

    fn score(&mut self, context: &str, candidates: &[&str]) -> Vec<f32> {
        let mut scores = Vec::new();
        self.score_indices_into(context, candidates, 0..candidates.len(), &mut scores);
        scores
    }

    /// The accumulated log-probability and the token count of each candidate, in the order given.
    ///
    /// [`Self::log_probabilities`] divides this sum by its token count. The scoring service needs
    /// the sum itself, because a candidate the model cannot read must come back as missing rather
    /// than as a zero. Both outputs come from the same runs, in the same accumulation order, so the
    /// mean recovered from a sum matches the old call on a fresh workspace.
    pub(crate) fn log_probability_totals(
        &mut self,
        context: &str,
        candidates: &[&str],
    ) -> Vec<(f32, u32)> {
        self.totals_until(context, candidates, None)
    }

    pub(crate) fn totals_until(
        &mut self,
        context: &str,
        candidates: &[&str],
        stop: Option<&mut dyn FnMut() -> bool>,
    ) -> Vec<(f32, u32)> {
        let mut totals = Vec::with_capacity(candidates.len());
        let mut scores = Vec::new();
        self.score_indices_with_options(
            context,
            candidates,
            0..candidates.len(),
            &mut scores,
            None,
            None,
            Some(&mut totals),
            stop,
        );
        totals
    }

    /// 右文续写评分:共享左文 KV,`log P(R|L)` 只算一次。
    ///
    /// `longest` 必须与主体评分用的一致:[`SentenceModel::prefix_tokens`] 按最长候选裁
    /// 左文窗口,同一个值才能命中同一份左文 KV,也才不会为了右文挤掉左文。
    ///
    /// 右文分支只借用前缀:它的 KV、终态与累计分留在
    /// [`continuation::score`] 的局部变量里,不进入 `cached` 或 `resume`。缺匹配前缀时
    /// 本方法会重建前缀(主体候选是在旧前缀之后算的,所以一并清掉续跑记录),恢复
    /// 的是「只按左文评分也会得到的那份前缀」,右文永远不会写进下一键的缓存。
    pub(crate) fn right_continuation_totals(
        &mut self,
        context: &str,
        longest: usize,
        candidates: &[&str],
        right: &[u32],
    ) -> Option<continuation::RightContinuationTotals> {
        let tokens = self.model.prefix_tokens(context, longest);
        let matched = self
            .cached
            .as_ref()
            .is_some_and(|(cached, _)| *cached == tokens);
        if !matched {
            self.clear_prefix();
            let prefix = self
                .model
                .run_prefix_reusing(&tokens, &mut self.scratch.feed_forward);
            self.cached = Some((tokens, prefix));
        }
        let (_, prefix) = self.cached.as_ref()?;
        continuation::score(
            &self.model,
            prefix,
            longest,
            candidates,
            right,
            &mut self.scratch,
        )
    }

    fn score_indices_into(
        &mut self,
        context: &str,
        candidates: &[&str],
        indices: impl Iterator<Item = usize> + Clone,
        scores: &mut Vec<f32>,
    ) {
        self.score_indices_with_options(
            context, candidates, indices, scores, None, None, None, None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn score_indices_with_options(
        &mut self,
        context: &str,
        candidates: &[&str],
        indices: impl Iterator<Item = usize> + Clone,
        scores: &mut Vec<f32>,
        longest_override: Option<usize>,
        resume_cap: Option<usize>,
        mut totals: Option<&mut Vec<(f32, u32)>>,
        mut stop: Option<&mut dyn FnMut() -> bool>,
    ) {
        let longest = longest_override.unwrap_or_else(|| {
            indices
                .clone()
                .map(|index| candidates[index].chars().count())
                .max()
                .unwrap_or(0)
        });
        // Keyed on the tokens rather than the context string, because two different contexts that
        // truncate to the same window are the same prefix and must not invalidate each other.
        let tokens = self.model.prefix_tokens(context, longest);
        stats::bump(&stats::CALLS, 1);
        stats::bump(&stats::CANDIDATES, indices.clone().count() as u64);
        let matched = self
            .cached
            .as_ref()
            .is_some_and(|(cached, _)| *cached == tokens);
        if matched {
            stats::bump(&stats::PREFIX_SAME, 1);
            stats::bump(&stats::PREFIX_TOKENS_REUSED, tokens.len() as u64);
        }
        if !matched {
            // 上屏让上下文变长时,旧前缀仍逐 token 是新前缀的开始:只补算新增的
            // 位置,旧 KV 与末行隐藏状态都留着。候选续跑仍要清空,它们是在旧
            // 前缀之后算的,不能带着错误的可见上下文复用。
            let extends = self.cached.as_ref().is_some_and(|(cached, _)| {
                cached.len() < tokens.len() && tokens.starts_with(cached)
            });
            if extends {
                let reused = self.cached.as_ref().map_or(0, |(cached, _)| cached.len());
                let (_, old) = self.cached.take().expect("extend checked above");
                let prefix = self.model.extend_prefix(&old, &tokens);
                self.clear_resume();
                stats::bump(&stats::PREFIX_EXTEND, 1);
                stats::bump(
                    &stats::PREFIX_TOKENS_RUN,
                    tokens.len().saturating_sub(reused) as u64,
                );
                stats::bump(&stats::PREFIX_TOKENS_REUSED, reused as u64);
                self.cached = Some((tokens, prefix));
            } else {
                self.clear_prefix();
                let prefix = self
                    .model
                    .run_prefix_reusing(&tokens, &mut self.scratch.feed_forward);
                stats::bump(&stats::PREFIX_FRESH, 1);
                stats::bump(&stats::PREFIX_TOKENS_RUN, tokens.len() as u64);
                self.cached = Some((tokens, prefix));
            }
        }
        let (_, prefix) = self.cached.as_ref().expect("prefix was just computed");
        let capacity = indices.size_hint().0;
        let mut previous =
            std::mem::replace(&mut self.resume, std::mem::take(&mut self.resume_scratch));
        self.resume.clear();
        scores.clear();
        scores.reserve_exact(capacity);
        let limit = self
            .model
            .config
            .context
            .saturating_sub(prefix.length)
            .max(1);
        // Plan first, with tokens alone: which earlier run each candidate borrows from and how far,
        // by the same rules and the same tie-breaking as when every candidate was run on its own
        // in turn. Then run every new position of the decision in one batch, and only then put the
        // runs together. A position's state depends only on the tokens before it, so the states are
        // the ones the one-at-a-time loop computed; the cumulative sums are rebuilt in the order it
        // added them, so the scores are the same f32.
        let mut planned: Vec<(Vec<u32>, Known)> = Vec::with_capacity(capacity);
        let mut candidates_planned: Vec<bool> = Vec::with_capacity(capacity);
        let mut runs: Vec<PlannedRun> = Vec::new();
        for index in indices {
            let tail = self.model.encode_limited(candidates[index], limit);
            stats::bump(&stats::TAIL_CHARS, tail.len() as u64);
            if tail.is_empty() {
                candidates_planned.push(false);
                continue;
            }
            // An exact match keeps the previous decision's run first, then this decision's.
            let exact = previous
                .iter()
                .enumerate()
                .map(|(index, (tokens, _))| (tokens, Known::Previous(index)))
                .chain(planned.iter().map(|(tokens, known)| (tokens, *known)))
                .find(|(tokens, _)| **tokens == tail)
                .map(|(_, known)| known);
            let known = exact.unwrap_or_else(|| {
                // The longest shared prefix across both decisions; `max_by_key` keeps the last of
                // equal lengths, so the previous decision's runs win ties, as they always have.
                let shared = planned
                    .iter()
                    .map(|(tokens, known)| (tokens, *known))
                    .chain(
                        previous
                            .iter()
                            .enumerate()
                            .map(|(index, (tokens, _))| (tokens, Known::Previous(index))),
                    )
                    .map(|(tokens, known)| {
                        let agreed = tokens
                            .iter()
                            .zip(&tail)
                            .take_while(|(left, right)| left == right)
                            .count();
                        (known, agreed.min(tail.len() - 1))
                    })
                    .max_by_key(|(_, agreed)| *agreed);
                stats::bump(
                    &stats::TAIL_SPLICED,
                    shared.map_or(0, |(_, agreed)| agreed as u64),
                );
                runs.push(PlannedRun {
                    entry: planned.len(),
                    from: shared.filter(|(_, agreed)| *agreed > 0),
                    anchor: (0, None, 0),
                    rows: Vec::new(),
                    terminal: None,
                });
                Known::Computed(runs.len() - 1)
            });
            candidates_planned.push(true);
            planned.push((tail, known));
        }

        let model = &*self.model;
        let mut batch = Batch {
            contexts: vec![BatchContext::default()],
            rows: Vec::new(),
            runs,
            previous_terminals: vec![None; previous.len()],
        };
        for run in 0..batch.runs.len() {
            let (tail, _) = &planned[batch.runs[run].entry];
            let (anchor, agreed) = match batch.runs[run].from {
                Some((known, agreed)) => (batch.anchor(&previous, &planned, known, agreed), agreed),
                None => ((0, None, 0), 0),
            };
            batch.runs[run].anchor = anchor;
            let (context, mut parent, mut depth) = anchor;
            for &token in &tail[agreed..tail.len() - 1] {
                batch.rows.push(BatchRow {
                    token,
                    parent,
                    depth,
                    context,
                });
                parent = Some(batch.rows.len() - 1);
                depth += 1;
                batch.runs[run].rows.push(batch.rows.len() - 1);
            }
        }
        let interrupted =
            |stop: &mut Option<&mut dyn FnMut() -> bool>| stop.as_mut().is_some_and(|f| f());
        if interrupted(&mut stop) {
            return;
        }
        let combined;
        let states = if batch.rows.len() > NODE_BATCH
            && let Some(check) = stop.as_mut()
        {
            let Some(all) = bounded_forward(
                model,
                prefix,
                &batch.contexts,
                &batch.rows,
                &mut self.scratch,
                *check,
            ) else {
                return;
            };
            combined = all;
            &combined
        } else {
            model.run_batch_reusing(prefix, &batch.contexts, &batch.rows, &mut self.scratch)
        };
        if interrupted(&mut stop) {
            return;
        }
        let kv_w = model.config.n_embd;
        let hid_w = kv_w;
        let hidden: Vec<Arc<HiddenState>> = states
            .hidden
            .chunks_exact(hid_w)
            .map(|row| Arc::new(HiddenState::new(row.to_vec())))
            .collect();
        let terminal_of = |row: usize| TerminalState {
            keys: states
                .keys
                .iter()
                .map(|layer| layer[row * kv_w..(row + 1) * kv_w].to_vec())
                .collect(),
            values: states
                .values
                .iter()
                .map(|layer| layer[row * kv_w..(row + 1) * kv_w].to_vec())
                .collect(),
            hidden: Arc::clone(&hidden[row]),
        };

        // Every state a log-probability is about to be read from, normalized together.
        let mut pending: Vec<&Arc<HiddenState>> = Vec::new();
        let starts: Vec<Arc<HiddenState>> = batch
            .runs
            .iter()
            .map(|run| match run.from {
                Some((known, agreed)) => {
                    batch.state(&previous, &planned, &hidden, prefix, known, agreed)
                }
                None => Arc::clone(&prefix.last_hidden),
            })
            .collect();
        for state in hidden.iter().chain(&starts) {
            if state.log_normalizer.get().is_none()
                && !pending.iter().any(|seen| Arc::ptr_eq(seen, state))
            {
                pending.push(state);
            }
        }
        if !pending.is_empty() && !model.variant.self_normalized {
            for pending in pending.chunks(if stop.is_some() {
                NODE_BATCH
            } else {
                pending.len()
            }) {
                if interrupted(&mut stop) {
                    return;
                }
                let mut gathered = Vec::with_capacity(pending.len() * hid_w);
                for state in pending {
                    gathered.extend_from_slice(&state.values);
                }
                let mut normalizers = Vec::with_capacity(pending.len());
                model.log_normalizers_into(&gathered, &mut normalizers);
                for (state, normalizer) in pending.iter().zip(normalizers) {
                    // Unset a moment ago, and nothing else holds this decision's states.
                    let _ = state.log_normalizer.set(normalizer);
                }
            }
        }

        for (index, terminal) in batch.previous_terminals.iter().enumerate() {
            if let Some(row) = *terminal {
                let _ = previous[index].1.terminal.set(terminal_of(row));
            }
        }
        let mut run_cumulatives: Vec<Vec<f32>> = Vec::with_capacity(batch.runs.len());
        for (run, start) in batch.runs.iter().zip(&starts) {
            let (tail, _) = &planned[run.entry];
            let own = run.rows.iter().map(|&row| &hidden[row]);
            let shared = match run.from {
                Some((Known::Previous(index), agreed)) => &previous[index].1.cumulative[..agreed],
                Some((Known::Computed(earlier), agreed)) => &run_cumulatives[earlier][..agreed],
                None => &[][..],
            };
            let cumulative = accumulate_tail(model, shared, tail, start, own);
            run_cumulatives.push(cumulative);
        }

        let mut planned_scores: Vec<f32> = Vec::with_capacity(planned.len());
        {
            let mut entries = planned.iter();
            for &scored in &candidates_planned {
                if !scored {
                    scores.push(f32::NEG_INFINITY);
                    if let Some(totals) = totals.as_deref_mut() {
                        totals.push((f32::NEG_INFINITY, 0));
                    }
                    continue;
                }
                let (tail, known) = entries.next().expect("one entry per scored candidate");
                let total = match *known {
                    Known::Previous(index) => previous[index].1.cumulative[tail.len() - 1],
                    Known::Computed(index) => run_cumulatives[index][tail.len() - 1],
                };
                let avg = total / tail.len() as f32;
                scores.push(avg);
                planned_scores.push(avg);
                if let Some(totals) = totals.as_deref_mut() {
                    totals.push((total, tail.len() as u32));
                }
            }
        }

        let keep_planned: Vec<bool> = match resume_cap {
            Some(cap) if planned.len() > cap => {
                let mut order: Vec<usize> = (0..planned.len()).collect();
                order.sort_unstable_by(|&a, &b| {
                    planned_scores[b]
                        .total_cmp(&planned_scores[a])
                        .then_with(|| a.cmp(&b))
                });
                let mut mask = vec![false; planned.len()];
                if !mask.is_empty() {
                    mask[0] = true;
                }
                let mut kept = usize::from(!mask.is_empty());
                for idx in order {
                    if kept >= cap {
                        break;
                    }
                    if !mask[idx] {
                        mask[idx] = true;
                        kept += 1;
                    }
                }
                mask
            }
            _ => vec![true; planned.len()],
        };
        let mut keep_run = vec![false; batch.runs.len()];
        for (pidx, (_, known)) in planned.iter().enumerate() {
            if keep_planned[pidx]
                && let Known::Computed(ridx) = *known
            {
                keep_run[ridx] = true;
            }
        }
        for ridx in (0..batch.runs.len()).rev() {
            if keep_run[ridx]
                && let Some((Known::Computed(earlier), _)) = batch.runs[ridx].from
            {
                keep_run[earlier] = true;
            }
        }

        let mut built: Vec<Option<Arc<TailRun>>> = Vec::with_capacity(batch.runs.len());
        for (ridx, ((run, _start), cumulative)) in batch
            .runs
            .iter()
            .zip(&starts)
            .zip(run_cumulatives)
            .enumerate()
        {
            if !keep_run[ridx] {
                built.push(None);
                continue;
            }
            let (tail, _) = &planned[run.entry];
            let (context, parent, _) = run.anchor;
            let context = batch.contexts[context];
            let chain = match (run.rows.last(), parent) {
                (Some(&last), _) | (None, Some(last)) => states.chains[last].as_slice(),
                (None, None) => &[],
            };
            let width = (context.length() + chain.len()) * kv_w;
            let copy = |stored: &[Vec<f32>], computed: &[Vec<f32>], last: Option<&[Vec<f32>]>| {
                computed
                    .iter()
                    .enumerate()
                    .map(|(layer, computed)| {
                        let mut out = Vec::with_capacity(width);
                        if context.stored != 0 {
                            out.extend_from_slice(&stored[layer][..context.stored * kv_w]);
                        }
                        if let Some(last) = last {
                            out.extend_from_slice(&last[layer]);
                        }
                        for &row in chain {
                            out.extend_from_slice(&computed[row * kv_w..(row + 1) * kv_w]);
                        }
                        out
                    })
                    .collect::<Vec<_>>()
            };
            let keys = copy(
                context.keys,
                &states.keys,
                context.terminal.map(|last| last.keys.as_slice()),
            );
            let values = copy(
                context.values,
                &states.values,
                context.terminal.map(|last| last.values.as_slice()),
            );
            let own = run.rows.iter().map(|&row| &hidden[row]);
            let (agreed, source) = match run.from {
                Some((known, agreed)) => (
                    agreed,
                    Some(match known {
                        Known::Previous(index) => Arc::clone(&previous[index].1),
                        Known::Computed(earlier) => {
                            Arc::clone(built[earlier].as_ref().expect("kept parent run was built"))
                        }
                    }),
                ),
                None => (0, None),
            };
            let tail_run = match source {
                None => TailRun {
                    #[cfg(test)]
                    base: prefix.length,
                    keys,
                    values,
                    hidden: own.cloned().collect(),
                    cumulative,
                    pending: tail[tail.len() - 1],
                    terminal: OnceLock::new(),
                },
                Some(source) => {
                    let terminal = (agreed > source.hidden.len()).then(|| {
                        Arc::clone(
                            &source
                                .terminal
                                .get()
                                .expect("a run continued past its last state has its terminal")
                                .hidden,
                        )
                    });
                    TailRun {
                        #[cfg(test)]
                        base: source.base,
                        keys,
                        values,
                        hidden: source
                            .hidden
                            .iter()
                            .take(agreed)
                            .cloned()
                            .chain(terminal)
                            .chain(own.cloned())
                            .collect(),
                        cumulative,
                        pending: tail[tail.len() - 1],
                        terminal: OnceLock::new(),
                    }
                }
            };
            if let Some(row) = run.terminal {
                let _ = tail_run.terminal.set(terminal_of(row));
            }
            built.push(Some(Arc::new(tail_run)));
        }

        for (pidx, (tail, known)) in planned.into_iter().enumerate() {
            if !keep_planned[pidx] {
                continue;
            }
            let run = match known {
                Known::Previous(index) => Arc::clone(&previous[index].1),
                Known::Computed(index) => {
                    Arc::clone(built[index].as_ref().expect("kept computed run was built"))
                }
            };
            self.resume.push((tail, run));
        }
        // KV reuse may select a longer prefix from the previous decision than a
        // cold batch would. Recreate only the cold arithmetic for service evidence.
        // Totals always retain the entire batch, in order, excluding empty tails.
        if !previous.is_empty()
            && let Some(totals) = totals
        {
            debug_assert!(resume_cap.is_none());
            let mut cold: Vec<Vec<f32>> = Vec::with_capacity(self.resume.len());
            let mut valid = totals.iter_mut().filter(|(_, count)| *count != 0);
            for (i, (tail, run)) in self.resume.iter().enumerate() {
                let prior = &self.resume[..i];
                let sums = if let Some(j) = prior.iter().position(|(tokens, _)| tokens == tail) {
                    cold[j].clone()
                } else {
                    let shared = prior
                        .iter()
                        .zip(&cold)
                        .map(|((tokens, _), sums)| {
                            let n = tokens
                                .iter()
                                .zip(tail)
                                .take(tail.len() - 1)
                                .take_while(|(a, b)| a == b)
                                .count();
                            &sums[..n]
                        })
                        .max_by_key(|sums| sums.len())
                        .unwrap_or_default();
                    let n = shared.len();
                    let start = if n == 0 {
                        &prefix.last_hidden
                    } else {
                        &run.hidden[n - 1]
                    };
                    accumulate_tail(model, shared, tail, start, run.hidden[n..].iter())
                };
                valid.next().expect("one total per retained tail").0 = sums[tail.len() - 1];
                cold.push(sums);
            }
        }
        previous.clear();
        self.resume_scratch = previous;
    }
}

/// Which candidates may be compared, or `None` when the decision should be declined.
///
/// Separate from scoring and free of the model, because this is the part that decides what the
/// measurements mean: every published accuracy number for this crate is a consequence of which
/// candidates were allowed into the comparison, so it is worth being able to test on its own.
pub(crate) fn comparable(
    count: usize,
    facts: &impl Fn(usize) -> CandidateFacts,
) -> Option<Compared> {
    if count == 0 {
        return None;
    }
    let leader = facts(0);
    // An exact hit on the typed key carries frequency evidence the model does not have. A leader
    // that does not answer the key leaves nothing to promote it over: the comparison would be
    // between readings of different keys.
    if leader.trusted_dictionary_hit || !leader.answers_key {
        return None;
    }
    let mut considered = Compared::new();
    for index in (0..count).filter(|&index| facts(index).answers_key) {
        if considered.len == COMPARED {
            break;
        }
        considered.push(index);
    }
    (considered.len >= 2).then_some(considered)
}

/// Whether the model should be consulted at all, given the sources the engine reported in order.
///
/// Only the leading candidate matters. When it is an exact dictionary hit on the whole key it
/// carries corpus frequency the model does not have, and reranking measurably loses accuracy.
///
/// **Sources alone cannot answer this for an engine that corrects input.** A hit on a fuzz-expanded
/// key reports the same source as a hit on the typed key while carrying frequency for a word the
/// user did not ask for. Such an engine should decide with [`CandidateFacts::trusted_dictionary_hit`]
/// instead, which asks the question this function can only approximate.
pub fn should_rerank(sources: &[u8]) -> bool {
    match sources.first() {
        Some(source) => !DICTIONARY_SOURCES.contains(source),
        None => false,
    }
}

/// A run a candidate can be scored from: one the previous decision left, or one this decision
/// computes.
#[derive(Clone, Copy)]
enum Known {
    Previous(usize),
    Computed(usize),
}

/// A candidate this decision runs: its entry among the decision's candidates, the run it continues
/// and after how many tokens (`None` to start from the prefix), and where its rows went.
struct PlannedRun {
    entry: usize,
    from: Option<(Known, usize)>,
    /// The context, the batch row and the depth the run's first own row continues.
    anchor: (usize, Option<usize>, usize),
    rows: Vec<usize>,
    /// The batch row that runs this candidate's last token, when a later candidate continues past it.
    terminal: Option<usize>,
}

/// A decision's positions being laid out as one batch.
struct Batch<'a> {
    contexts: Vec<BatchContext<'a>>,
    rows: Vec<BatchRow>,
    runs: Vec<PlannedRun>,
    /// The batch row that runs a previous run's last token, for previous runs continued past it.
    previous_terminals: Vec<Option<usize>>,
}

impl<'a> Batch<'a> {
    /// Where a row continuing `known` after `agreed` tokens hangs: its context, its parent row and
    /// its depth. Adds the context, or the row that runs a terminal token, when it is not there yet.
    fn anchor(
        &mut self,
        previous: &'a [(Vec<u32>, Arc<TailRun>)],
        planned: &[(Vec<u32>, Known)],
        known: Known,
        agreed: usize,
    ) -> (usize, Option<usize>, usize) {
        match known {
            Known::Previous(index) => {
                let run = &*previous[index].1;
                let context = |stored, terminal| BatchContext {
                    keys: &run.keys,
                    values: &run.values,
                    stored,
                    terminal,
                };
                if agreed <= run.hidden.len() {
                    self.contexts.push(context(agreed, None));
                    return (self.contexts.len() - 1, None, 0);
                }
                if let Some(terminal) = run.terminal.get() {
                    self.contexts
                        .push(context(run.hidden.len(), Some(terminal)));
                    return (self.contexts.len() - 1, None, 0);
                }
                let row = match self.previous_terminals[index] {
                    Some(row) => row,
                    None => {
                        self.contexts.push(context(run.hidden.len(), None));
                        self.rows.push(BatchRow {
                            token: run.pending,
                            parent: None,
                            depth: 0,
                            context: self.contexts.len() - 1,
                        });
                        self.previous_terminals[index] = Some(self.rows.len() - 1);
                        self.rows.len() - 1
                    }
                };
                (self.rows[row].context, Some(row), 1)
            }
            Known::Computed(index) => {
                let length = planned[self.runs[index].entry].0.len();
                let start = self.runs[index].from.map_or(0, |(_, agreed)| agreed);
                if agreed <= start {
                    return match self.runs[index].from {
                        Some((known, _)) => self.anchor(previous, planned, known, agreed),
                        None => (0, None, 0),
                    };
                }
                if agreed < length {
                    let row = self.runs[index].rows[agreed - start - 1];
                    return (self.rows[row].context, Some(row), self.rows[row].depth + 1);
                }
                let row = match self.runs[index].terminal {
                    Some(row) => row,
                    None => {
                        let (context, parent, depth) =
                            self.anchor(previous, planned, known, length - 1);
                        self.rows.push(BatchRow {
                            token: planned[self.runs[index].entry].0[length - 1],
                            parent,
                            depth,
                            context,
                        });
                        self.runs[index].terminal = Some(self.rows.len() - 1);
                        self.rows.len() - 1
                    }
                };
                (self.rows[row].context, Some(row), self.rows[row].depth + 1)
            }
        }
    }

    /// The state that predicts token `agreed` of a candidate continuing `known`.
    fn state(
        &self,
        previous: &[(Vec<u32>, Arc<TailRun>)],
        planned: &[(Vec<u32>, Known)],
        hidden: &[Arc<HiddenState>],
        prefix: &Prefix<'_>,
        known: Known,
        agreed: usize,
    ) -> Arc<HiddenState> {
        match known {
            Known::Previous(index) => {
                let run = &previous[index].1;
                if agreed <= run.hidden.len() {
                    return Arc::clone(&run.hidden[agreed - 1]);
                }
                match run.terminal.get() {
                    Some(terminal) => Arc::clone(&terminal.hidden),
                    None => Arc::clone(
                        &hidden[self.previous_terminals[index].expect("terminal row was planned")],
                    ),
                }
            }
            Known::Computed(index) => {
                let run = &self.runs[index];
                let length = planned[run.entry].0.len();
                let start = run.from.map_or(0, |(_, agreed)| agreed);
                if agreed <= start {
                    return match run.from {
                        Some((known, _)) => {
                            self.state(previous, planned, hidden, prefix, known, agreed)
                        }
                        None => Arc::clone(&prefix.last_hidden),
                    };
                }
                if agreed < length {
                    return Arc::clone(&hidden[run.rows[agreed - start - 1]]);
                }
                Arc::clone(&hidden[run.terminal.expect("terminal row was planned")])
            }
        }
    }
}

#[cfg(any(test, feature = "bench-api"))]
fn opposing_boundary_evidence(adjacent: &[f32], detached: &[f32]) -> bool {
    let ([head, next], [head_detached, next_detached]) = (adjacent, detached) else {
        return false;
    };
    [head, next, head_detached, next_detached]
        .into_iter()
        .all(|p| p.is_finite())
        && head > head_detached
        && next < next_detached
}

#[cfg(test)]
mod adjacency_tests {
    #[test]
    fn adjacency_only_overrules_a_clear_local_contradiction() {
        use super::opposing_boundary_evidence as disagrees;
        assert!(disagrees(&[-6.30, -5.66], &[-6.62, -5.08]));
        assert!(!disagrees(&[-5.37, -4.23], &[-6.21, -5.12]));
        assert!(!disagrees(&[-6.62, -5.66], &[-6.62, -5.08]));
        assert!(!disagrees(&[-6.7, -5.66], &[-6.62, -5.08]));
        assert!(!disagrees(&[-6.30, f32::NEG_INFINITY], &[-6.62, -5.08]));
        assert!(!disagrees(&[-6.30], &[-6.62, -5.08]));
    }
}

// Preserve the sequential reference's grouping: left-fold the suffix, then
// add the shared total to each partial sum without feeding it back.
fn accumulate_tail<'a>(
    model: &SentenceModel,
    shared: &[f32],
    tail: &[u32],
    start: &HiddenState,
    states: impl Iterator<Item = &'a Arc<HiddenState>>,
) -> Vec<f32> {
    let mut cumulative = Vec::with_capacity(tail.len());
    cumulative.extend_from_slice(shared);
    let mut running = model.log_probability(start, tail[shared.len()]);
    cumulative.push(running);
    for (state, &next) in states.zip(&tail[shared.len() + 1..]) {
        running += model.log_probability(state, next);
        cumulative.push(running);
    }
    if let Some(&total) = shared.last() {
        for value in &mut cumulative[shared.len()..] {
            *value = total + *value;
        }
    }
    cumulative
}

#[test]
fn warm_totals_match_cold_batch_after_partial_tail_reuse() {
    let model = crate::lm::fixtures::rerank_model();
    let mut warm = Reranker::new(model.clone());
    warm.log_probability_totals("我", &["你好", "你吗", "很好", "你很好"]);
    for words in [
        &["你很好", "", "你很吗我好", "你很好"],
        &["你很吗我好", "你好吗", "你很", "你很好"],
    ] {
        let cold = Reranker::new(model.clone()).log_probability_totals("我", words);
        let hot = warm.log_probability_totals("我", words);
        assert_eq!(hot.len(), cold.len());
        for ((sum, count), (expected, tokens)) in hot.into_iter().zip(cold) {
            assert_eq!((sum.to_bits(), count), (expected.to_bits(), tokens));
        }
    }
}

// Preserve the original row order and attention order. A parent in a previous
// chunk becomes stored KV, exactly as for a resumed candidate.
const NODE_BATCH: usize = 32;
fn bounded_forward(
    model: &SentenceModel,
    prefix: &Prefix<'_>,
    contexts: &[BatchContext<'_>],
    rows: &[BatchRow],
    scratch: &mut BatchScratch,
    stop: &mut dyn FnMut() -> bool,
) -> Option<BatchStates> {
    let mut all = BatchStates::default();
    let w = model.config.n_embd;
    for (part, chunk) in rows.chunks(NODE_BATCH).enumerate() {
        if stop() {
            return None;
        }
        let offset = part * NODE_BATCH;
        let mut storage = Vec::new();
        let mut local: Vec<BatchRow> = Vec::new();
        for row in chunk {
            let mut chain = row
                .parent
                .map(|p| all.chains[p].clone())
                .unwrap_or_default();
            chain.push(all.chains.len());
            all.chains.push(chain);
            let mut context = row.context;
            let mut depth = row.depth;
            let parent = if let Some(p) = row.parent {
                if p >= offset {
                    context = local[p - offset].context;
                    depth = local[p - offset].depth + 1;
                    Some(p - offset)
                } else {
                    let base = contexts[context];
                    let collect =
                        |stored: &[Vec<f32>], terminal: Option<&[Vec<f32>]>, prior: &[Vec<f32>]| {
                            prior
                                .iter()
                                .enumerate()
                                .map(|(layer, data)| {
                                    let mut kv = Vec::new();
                                    if base.stored > 0 {
                                        kv.extend_from_slice(&stored[layer][..base.stored * w]);
                                    }
                                    if let Some(t) = terminal {
                                        kv.extend_from_slice(&t[layer]);
                                    }
                                    for &i in &all.chains[p] {
                                        kv.extend_from_slice(&data[i * w..(i + 1) * w]);
                                    }
                                    kv
                                })
                                .collect::<Vec<_>>()
                        };
                    context = contexts.len() + storage.len();
                    storage.push((
                        collect(
                            base.keys,
                            base.terminal.map(|t| t.keys.as_slice()),
                            &all.keys,
                        ),
                        collect(
                            base.values,
                            base.terminal.map(|t| t.values.as_slice()),
                            &all.values,
                        ),
                        base.length() + row.depth,
                    ));
                    depth = 0;
                    None
                }
            } else {
                None
            };
            local.push(BatchRow {
                token: row.token,
                parent,
                depth,
                context,
            });
        }
        let mut ctx = contexts.to_vec();
        ctx.extend(storage.iter().map(|(keys, values, n)| BatchContext {
            keys,
            values,
            stored: *n,
            terminal: None,
        }));
        let result = model.run_batch_reusing(prefix, &ctx, &local, scratch);
        for (out, src) in [
            (&mut all.keys, &result.keys),
            (&mut all.values, &result.values),
        ] {
            out.resize_with(src.len(), Vec::new);
            for (dst, layer) in out.iter_mut().zip(src) {
                dst.extend_from_slice(layer);
            }
        }
        all.hidden.extend_from_slice(&result.hidden);
    }
    Some(all)
}
