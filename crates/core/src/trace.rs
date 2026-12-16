//! 候选生命周期追踪与丢失归因。
//!
//! Phase 0 只在 `lueying-core` 内提供观测能力,不改变任何排序或剪枝决定。
//! 诊断开启后,解码与发布各阶段把候选快照写进 [`TraceReport`];报告能回答
//! 一条目标文字在现有链路里第一次消失的位置。Phase 1 把阶段/丢失理由/模型状态
//! 的唯一定义迁到 `lueying_ranking::trace`,候选身份改用
//! `lueying_ranking::CandidateId`;报告本身仍按文字归因,阶段记录保持在引擎内。
//!
//! 关闭诊断时只有 `Option` 判空,不进入任何记录分支。追踪器从不读写分数。

use std::collections::{BTreeMap, BTreeSet};

pub use lueying_ranking::trace::{LossPoint, LossReason, ModelStatus, TraceStage};
use lueying_ranking::{
    CandidateId, InputCoverage, LanguageEvidence, PersonalEvidence, ReadingKind, Source,
};

use crate::candidate_pool::{self, LegacyView};
use crate::query::Candidate;

/// Phase 0 的候选身份:文字加消费终点。
///
/// 报告仍按文字归因(同一文本有多种切分);发布候选的池内身份见
/// `lueying_ranking::CandidateId`,由后缀 `CandidateTrace::id` 给出。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CandidateKey {
    pub text: String,
    pub consume_end: usize,
}

impl CandidateKey {
    pub(crate) fn of(cand: &Candidate) -> Self {
        Self {
            text: cand.text.clone(),
            consume_end: cand.spans.last().map_or(0, |span| span.1),
        }
    }
}

/// 单条候选在各阶段的名次与第一次丢失位置。
#[derive(Clone, Debug)]
pub struct CandidateTrace {
    pub id: CandidateId,
    pub key: CandidateKey,
    pub source: Option<Source>,
    pub coverage: InputCoverage,
    pub reading: ReadingKind,
    pub node_rank: Option<u32>,
    pub beam_rank: Option<u32>,
    pub pool_rank: Option<u32>,
    pub admission_rank: Option<u32>,
    pub fast_rank: Option<u32>,
    pub fused_rank: Option<u32>,
    pub published_rank: Option<u32>,
    pub first_loss: Option<LossPoint>,
}

/// 词图里的一条节点记录。
#[derive(Clone, Debug)]
pub struct NodeTrace {
    pub start: usize,
    pub end: usize,
    pub word: String,
    pub score: f64,
    /// 同一终点列内按分数降序的名次(1 起)。
    pub rank: Option<u32>,
    pub kept: bool,
    pub loss: Option<LossReason>,
}

/// 一个终点列的束。`texts` 已按解码分数排序。
#[derive(Clone, Debug)]
pub struct ColumnTrace {
    pub end: usize,
    pub texts: Vec<String>,
}

/// 一个阶段里某条候选的名次(1 起)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageEntry {
    pub text: String,
    pub consume_end: usize,
    pub rank: u32,
}

/// 发布候选的分数明细;字段与当前 `Candidate` 一一对应。
#[derive(Clone, Debug)]
pub struct CandidateDetail {
    pub text: String,
    pub words: Vec<String>,
    pub spans: Vec<(usize, usize)>,
    pub consume: usize,
    pub full: bool,
    pub score: f64,
    pub channel: f64,
    pub personal: f64,
    pub freq: u64,
    pub level: f64,
    pub edits: usize,
    pub trusted: bool,
    pub exact: bool,
    pub sentence: bool,
    pub learned: bool,
    pub completion: bool,
    pub correction: bool,
    pub pinned: bool,
    pub quick: bool,
    pub rejected: bool,
    pub weaker_reading: bool,
    pub needs_clause_prefix: bool,
    pub learn_key: Option<String>,
    pub source: Source,
    pub coverage: InputCoverage,
    pub reading: ReadingKind,
    /// 条件语言模型分项,与 `Candidate.language_evidence` 逐位相同。
    pub language_evidence: LanguageEvidence,
    /// 结构化个人证据。适配层按候选的拆分或批量装配缓存产生,与发布器看到的一致。
    pub personal_evidence: PersonalEvidence,
    /// 同文本/同消费终点的等价路径合并条数。
    pub merged_paths: u32,
}

impl CandidateDetail {
    pub(crate) fn of(cand: &Candidate, view: &LegacyView<'_>) -> Self {
        let adapted = candidate_pool::adapt(cand, view);
        Self {
            text: cand.text.clone(),
            words: cand.words.clone(),
            spans: cand.spans.clone(),
            consume: cand.consume,
            full: cand.full,
            score: cand.score,
            channel: cand.channel,
            personal: cand.personal,
            freq: cand.freq,
            level: cand.level,
            edits: cand.edits,
            trusted: cand.trusted,
            exact: cand.exact,
            sentence: cand.sentence,
            learned: cand.learned,
            completion: cand.completion,
            correction: cand.correction,
            pinned: cand.pinned,
            quick: cand.quick,
            rejected: cand.rejected,
            weaker_reading: cand.weaker_reading,
            needs_clause_prefix: cand.needs_clause_prefix,
            learn_key: cand.learn_key.clone(),
            source: adapted.source,
            coverage: adapted.coverage,
            reading: adapted.reading.kind,
            language_evidence: cand.language_evidence,
            personal_evidence: adapted.personal,
            merged_paths: cand.merged_paths,
        }
    }
}

/// 一条目标文字的归因结果。
#[derive(Clone, Debug)]
pub struct TargetTrace {
    pub text: String,
    pub found: bool,
    /// 第一次丢失的位置;发布列表里仍存在时为 `None`。
    pub first_loss: Option<LossPoint>,
    /// 各阶段名次。
    pub ranks: BTreeMap<TraceStage, u32>,
    /// 目标各词的词图召回情况。
    pub words: Vec<WordTrace>,
    /// 发布列表里的分数明细。
    pub detail: Option<CandidateDetail>,
    /// 诊断说明(例如右文尚未接入)。
    pub notes: Vec<String>,
}

/// 发布候选里一个词覆盖的原始输入区间。解码时从词图节点直接记录,
/// 不靠 `words` 与 `spans` 的平行关系猜测(两者长度并不相等)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordSpan {
    pub word: String,
    pub start: usize,
    pub end: usize,
}

/// 目标中的一个词在词图里的召回情况。
#[derive(Clone, Debug)]
pub struct WordTrace {
    pub word: String,
    pub start: usize,
    pub end: usize,
    pub kept: bool,
    pub rank: Option<u32>,
    pub loss: Option<LossReason>,
}

/// 一次诊断的完整报告。
#[derive(Clone, Debug, Default)]
pub struct TraceReport {
    pub raw: String,
    pub keystrokes: String,
    pub context: String,
    /// 右文;`None` 表示这一侧未知,`Some("")` 表示确认右侧为空。
    pub right_context: Option<String>,
    pub complete: bool,
    pub abbrev_sequence: bool,
    pub long_input: bool,
    pub traversal_truncated: bool,
    pub masked: Vec<String>,
    pub nodes: Vec<NodeTrace>,
    pub columns: Vec<ColumnTrace>,
    /// 候选文字 → 逐词覆盖区间。只在解码主路径上记录。
    pub word_spans: BTreeMap<String, Vec<WordSpan>>,
    pub stages: BTreeMap<TraceStage, Vec<StageEntry>>,
    pub details: Vec<CandidateDetail>,
    /// 解码内部布局后的文字;用于区分「布局后丢失」与「引擎模块过滤」。
    pub laid_out: BTreeSet<String>,
    pub model_status: ModelStatus,
    pub model_compared: BTreeSet<String>,
    pub model_pruned: BTreeSet<String>,
    /// 唯一发布器隐藏的候选及理由(组合整句预算、家族预算等)。
    pub publication_hidden: BTreeMap<String, LossReason>,
    /// 解码阶段同文本/同消费终点的等价路径合并摘要。
    pub(crate) merge_summary: Option<crate::decoder::MergeSummary>,
}

impl TraceReport {
    /// 输入结束位置(不含末尾隔音符)。
    pub fn input_end(&self) -> usize {
        self.raw.trim_end_matches('\'').len()
    }

    /// 某阶段里目标文字的最靠前名次。
    pub fn stage_rank(&self, stage: TraceStage, text: &str) -> Option<u32> {
        self.stages.get(&stage).and_then(|entries| {
            entries
                .iter()
                .filter(|entry| entry.text == text)
                .map(|entry| entry.rank)
                .min()
        })
    }

    /// 发布列表中的分数明细。
    pub fn detail(&self, text: &str) -> Option<&CandidateDetail> {
        self.details.iter().find(|detail| detail.text == text)
    }

    /// 某条候选的完整追踪。
    pub fn candidate(&self, text: &str) -> Option<CandidateTrace> {
        let detail = self.detail(text);
        let key = detail
            .map(|detail| CandidateKey {
                text: detail.text.clone(),
                consume_end: detail.spans.last().map_or(0, |span| span.1),
            })
            .or_else(|| {
                self.stages.values().flatten().find_map(|entry| {
                    (entry.text == text).then(|| CandidateKey {
                        text: entry.text.clone(),
                        consume_end: entry.consume_end,
                    })
                })
            })?;
        let target = self.explain(text);
        let id = self
            .details
            .iter()
            .position(|detail| detail.text == text)
            .and_then(|index| u32::try_from(index).ok())
            .map_or(CandidateId::UNASSIGNED, CandidateId);
        Some(CandidateTrace {
            id,
            key,
            source: detail.map(|detail| detail.source),
            coverage: detail.map_or(InputCoverage::default(), |detail| detail.coverage),
            reading: detail.map_or(ReadingKind::None, |detail| detail.reading),
            node_rank: self.node_rank_for(text, detail),
            beam_rank: self.stage_rank(TraceStage::BeamPrune, text),
            pool_rank: self.stage_rank(TraceStage::PoolMerge, text),
            admission_rank: self.stage_rank(TraceStage::ModelAdmission, text),
            fast_rank: self.stage_rank(TraceStage::FastRank, text),
            fused_rank: self.stage_rank(TraceStage::Fusion, text),
            published_rank: self.stage_rank(TraceStage::Publication, text),
            first_loss: target.first_loss,
        })
    }

    /// 目标文字第一次丢失的位置与各阶段名次。
    pub fn explain(&self, text: &str) -> TargetTrace {
        let detail = self.detail(text).cloned();
        let mut ranks = BTreeMap::new();
        for stage in [
            TraceStage::DictionaryLookup,
            TraceStage::NodePrune,
            TraceStage::BeamPrune,
            TraceStage::PathRecombine,
            TraceStage::PoolMerge,
            TraceStage::FastRank,
            TraceStage::ModelAdmission,
            TraceStage::ModelScore,
            TraceStage::Fusion,
            TraceStage::Publication,
        ] {
            if let Some(rank) = self.stage_rank(stage, text) {
                ranks.insert(stage, rank);
            }
        }
        if let Some(rank) = self.node_rank_for(text, detail.as_ref()) {
            ranks.insert(TraceStage::DictionaryLookup, rank);
        }
        let published = self.stage_rank(TraceStage::Publication, text).is_some();
        let first_loss = if published {
            None
        } else {
            self.locate_first_loss(text, detail.as_ref())
        };
        let words = self.word_recall(text, detail.as_ref());
        let mut notes = Vec::new();
        if self.right_context.is_none() {
            notes.push("right_context_not_collected".to_string());
        }
        if self.traversal_truncated {
            notes.push("node_traversal_budget_exhausted".to_string());
        }
        TargetTrace {
            text: text.to_string(),
            found: published,
            first_loss,
            ranks,
            words,
            detail,
            notes,
        }
    }

    fn node_rank_for(&self, text: &str, detail: Option<&CandidateDetail>) -> Option<u32> {
        if let Some(spans) = self.word_spans.get(text) {
            return spans
                .iter()
                .map(|span| {
                    self.nodes
                        .iter()
                        .filter(|node| {
                            node.kept
                                && node.word == span.word
                                && node.start == span.start
                                && node.end == span.end
                        })
                        .filter_map(|node| node.rank)
                        .min()
                })
                .collect::<Option<Vec<_>>>()
                .and_then(|ranks| ranks.into_iter().max());
        }
        if let Some(detail) = detail {
            return detail
                .words
                .iter()
                .map(|word| {
                    self.nodes
                        .iter()
                        .filter(|node| node.kept && node.word == *word)
                        .filter_map(|node| node.rank)
                        .min()
                })
                .collect::<Option<Vec<_>>>()
                .and_then(|ranks| ranks.into_iter().max());
        }
        self.nodes
            .iter()
            .filter(|node| node.kept && node.word == text)
            .filter_map(|node| node.rank)
            .min()
    }

    fn word_recall(&self, text: &str, detail: Option<&CandidateDetail>) -> Vec<WordTrace> {
        if let Some(spans) = self.word_spans.get(text) {
            return spans
                .iter()
                .map(|span| {
                    let node = self
                        .nodes
                        .iter()
                        .find(|node| {
                            node.kept
                                && node.word == span.word
                                && node.start == span.start
                                && node.end == span.end
                        })
                        .or_else(|| {
                            self.nodes.iter().find(|node| {
                                node.word == span.word
                                    && node.start == span.start
                                    && node.end == span.end
                            })
                        });
                    WordTrace {
                        word: span.word.clone(),
                        start: span.start,
                        end: span.end,
                        kept: node.is_some_and(|node| node.kept),
                        rank: node.and_then(|node| node.rank),
                        loss: node.and_then(|node| node.loss),
                    }
                })
                .collect();
        }
        if let Some(detail) = detail {
            return detail
                .words
                .iter()
                .map(|word| {
                    let node = self
                        .nodes
                        .iter()
                        .filter(|node| node.kept && node.word == *word)
                        .min_by_key(|node| node.start);
                    WordTrace {
                        word: word.clone(),
                        start: node.map_or(0, |node| node.start),
                        end: node.map_or(0, |node| node.end),
                        kept: node.is_some(),
                        rank: node.and_then(|node| node.rank),
                        loss: None,
                    }
                })
                .collect();
        }
        // 目标不在发布列表里:按「能作为目标前缀的节点」列出已召回的片段。
        let mut words = Vec::new();
        let mut at = 0;
        while at < text.len() && at < self.input_end() {
            let Some(rest) = text.get(at..) else {
                break;
            };
            let mut best: Option<&NodeTrace> = None;
            for node in self.nodes.iter().filter(|node| node.start == at) {
                if rest.starts_with(&node.word)
                    && node.word.chars().count() > 1
                    && best.is_none_or(|best| node.word.chars().count() > best.word.chars().count())
                {
                    best = Some(node);
                }
            }
            let Some(node) = best else {
                break;
            };
            words.push(WordTrace {
                word: node.word.clone(),
                start: node.start,
                end: node.end,
                kept: node.kept,
                rank: node.rank,
                loss: node.loss,
            });
            at = node.end;
        }
        words
    }

    fn locate_first_loss(&self, text: &str, detail: Option<&CandidateDetail>) -> Option<LossPoint> {
        // 唯一发布器的可见预算发生在 FastRank 之后、模型之前:先如实报出
        // 「进入召回但未进入发布名单」的理由,避免误报成模块过滤。
        if let Some(reason) = self.publication_hidden.get(text) {
            return Some(LossPoint {
                stage: TraceStage::Publication,
                reason: *reason,
                detail: "hidden by the publication budget".to_string(),
            });
        }
        // 模型阶段在 FastRank 之后:先判断模型是否把目标剪掉/排除,再看更早的阶段
        // 是否还保留它。否则一条被剪枝的候选会误报成「发布模块过滤」。
        if self.model_status == ModelStatus::Applied {
            if self.model_pruned.contains(text) {
                return Some(LossPoint {
                    stage: TraceStage::Fusion,
                    reason: LossReason::ModelRejected,
                    detail: "decision head pruned the candidate".to_string(),
                });
            }
            if !self.model_compared.contains(text) {
                return Some(LossPoint {
                    stage: TraceStage::ModelAdmission,
                    reason: LossReason::ModelBudget,
                    detail: "not in the admitted model window".to_string(),
                });
            }
            if self.stage_rank(TraceStage::ModelScore, text).is_none() {
                return Some(LossPoint {
                    stage: TraceStage::ModelScore,
                    reason: LossReason::LowerUtility,
                    detail: "admitted but not scored".to_string(),
                });
            }
        }
        // 逆着链路找最后一个仍含目标的阶段,下一阶段就是第一次丢失处。
        let ordered = [
            TraceStage::BeamPrune,
            TraceStage::PathRecombine,
            TraceStage::PoolMerge,
            TraceStage::FastRank,
        ];
        let mut last_seen: Option<TraceStage> = None;
        for stage in ordered {
            if self.stage_rank(stage, text).is_some() {
                last_seen = Some(stage);
            }
        }
        if let Some(last) = last_seen {
            let (stage, reason) = match last {
                TraceStage::BeamPrune => (TraceStage::PathRecombine, LossReason::MergedEquivalent),
                TraceStage::PathRecombine => (TraceStage::PoolMerge, LossReason::CompositionBudget),
                TraceStage::PoolMerge => (TraceStage::FastRank, LossReason::LowerUtility),
                TraceStage::FastRank => (TraceStage::Publication, LossReason::ModuleFiltered),
                _ => (TraceStage::Publication, LossReason::LowerUtility),
            };
            return Some(LossPoint {
                stage,
                reason,
                detail: format!("text present at {}", last.as_str()),
            });
        }
        // 从未进入末束:先看输入是否可读,再看节点召回与裁剪。
        if self.input_end() == 0 || text.is_empty() {
            return Some(LossPoint {
                stage: TraceStage::InputAnalysis,
                reason: LossReason::InvalidCoverage,
                detail: "empty input or target".to_string(),
            });
        }
        if self.masked.iter().any(|word| word == text) {
            return Some(LossPoint {
                stage: TraceStage::DictionaryLookup,
                reason: LossReason::MaskedWord,
                detail: "target is hidden by the diagnostic word mask".to_string(),
            });
        }
        if self.traversal_truncated {
            return Some(LossPoint {
                stage: TraceStage::DictionaryLookup,
                reason: LossReason::TraversalBudget,
                detail: "node traversal budget exhausted".to_string(),
            });
        }
        if let Some(node) = self.dropped_node_for(text) {
            return Some(LossPoint {
                stage: TraceStage::NodePrune,
                reason: node.loss.unwrap_or(LossReason::NodeCap),
                detail: format!("node {} [{}..{}] dropped", node.word, node.start, node.end),
            });
        }
        if self.node_starts_text(text) {
            return Some(LossPoint {
                stage: TraceStage::BeamPrune,
                reason: LossReason::BeamCap,
                detail: "word graph has the prefix but no path reached the last beam".to_string(),
            });
        }
        if detail.is_some() {
            return Some(LossPoint {
                stage: TraceStage::Publication,
                reason: LossReason::LowerUtility,
                detail: "candidate detail exists but publication rank is missing".to_string(),
            });
        }
        if text.chars().any(|ch| ch.is_ascii_alphabetic()) {
            // 英文整词/补全由模块在核心词图之后插入;没有进入发布列表时,
            // 第一次丢失发生在模块插入边界,而不是中文词典查询。
            return Some(LossPoint {
                stage: TraceStage::Publication,
                reason: LossReason::EnglishPrefixBudget,
                detail: "english candidate was not inserted into publication".to_string(),
            });
        }
        Some(LossPoint {
            stage: TraceStage::DictionaryLookup,
            reason: LossReason::NoDictionaryHit,
            detail: "no kept node covers the target prefix".to_string(),
        })
    }

    fn dropped_node_for(&self, text: &str) -> Option<&NodeTrace> {
        // 合并去重不丢候选(同一词形还有 kept 节点);只有节点上限裁掉的词
        // 才是真正的第一次丢失。前缀必须对齐目标文字的实际字节位置。
        self.nodes.iter().find(|node| {
            !node.kept
                && node.loss == Some(LossReason::NodeCap)
                && node.word.len() > 1
                && !self.nodes.iter().any(|kept| {
                    kept.kept
                        && kept.word == node.word
                        && kept.start == node.start
                        && kept.end == node.end
                })
                && text
                    .get(node.start..)
                    .is_some_and(|rest| rest.starts_with(&node.word))
        })
    }

    fn node_starts_text(&self, text: &str) -> bool {
        self.nodes.iter().any(|node| {
            node.kept
                && node.word.len() > 1
                && text
                    .get(node.start..)
                    .is_some_and(|rest| rest.starts_with(&node.word))
        })
    }
}

/// 解码期间的记录器。只在 `Engine` 显式开启追踪时存在。
#[derive(Debug, Default)]
pub struct Tracer {
    report: TraceReport,
}

impl Tracer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin(
        &mut self,
        raw: &str,
        keystrokes: &str,
        context: &str,
        right_context: Option<&str>,
        complete: bool,
        abbrev_sequence: bool,
        long_input: bool,
    ) {
        self.report.raw.clear();
        self.report.raw.push_str(raw);
        self.report.keystrokes.clear();
        self.report.keystrokes.push_str(keystrokes);
        self.report.context.clear();
        self.report.context.push_str(context);
        self.report.right_context = right_context.map(str::to_owned);
        self.report.complete = complete;
        self.report.abbrev_sequence = abbrev_sequence;
        self.report.long_input = long_input;
        self.report.traversal_truncated = false;
        self.report.nodes.clear();
        self.report.columns.clear();
        self.report.stages.clear();
        self.report.details.clear();
        self.report.laid_out.clear();
        self.report.word_spans.clear();
        self.report.model_status = ModelStatus::NotRun;
        self.report.model_compared.clear();
        self.report.model_pruned.clear();
        self.report.masked.clear();
        self.report.merge_summary = None;
    }

    pub(crate) fn set_truncated(&mut self, truncated: bool) {
        self.report.traversal_truncated = truncated;
    }

    pub(crate) fn set_masked<'a>(&mut self, words: impl IntoIterator<Item = &'a str>) {
        self.report.masked = words.into_iter().map(str::to_owned).collect();
        self.report.masked.sort();
    }

    pub(crate) fn merge_summary(&mut self, summary: crate::decoder::MergeSummary) {
        self.report.merge_summary = Some(summary);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn node(
        &mut self,
        start: usize,
        end: usize,
        word: &str,
        score: f64,
        rank: u32,
        kept: bool,
        loss: Option<LossReason>,
    ) {
        self.report.nodes.push(NodeTrace {
            start,
            end,
            word: word.to_string(),
            score,
            rank: kept.then_some(rank),
            kept,
            loss,
        });
    }

    pub(crate) fn dropped_node(
        &mut self,
        start: usize,
        end: usize,
        word: &str,
        score: f64,
        loss: LossReason,
    ) {
        self.node(start, end, word, score, 0, false, Some(loss));
    }

    /// 记录一个候选由哪些词覆盖了哪段原始输入。
    pub(crate) fn candidate_words<I>(&mut self, text: &str, words: I)
    where
        I: IntoIterator<Item = (String, usize, usize)>,
    {
        // 同文本可能有多种切分;保留最高分路径(先到者)的逐词边界。
        if self.report.word_spans.contains_key(text) {
            return;
        }
        let words = words
            .into_iter()
            .map(|(word, start, end)| WordSpan { word, start, end })
            .collect();
        self.report.word_spans.insert(text.to_string(), words);
    }

    pub(crate) fn column(&mut self, end: usize, texts: impl Iterator<Item = String>) {
        self.report.columns.push(ColumnTrace {
            end,
            texts: texts.collect(),
        });
    }

    pub(crate) fn stage(&mut self, stage: TraceStage, cands: &[Candidate]) {
        let entries = cands
            .iter()
            .enumerate()
            .map(|(index, cand)| {
                let key = CandidateKey::of(cand);
                StageEntry {
                    text: key.text,
                    consume_end: key.consume_end,
                    rank: u32::try_from(index + 1).unwrap_or(u32::MAX),
                }
            })
            .collect();
        self.report.stages.insert(stage, entries);
        if stage == TraceStage::Publication {
            self.record_details(cands);
            self.report.laid_out = cands.iter().map(|cand| cand.text.clone()).collect();
        }
    }

    /// 记录发布候选的明细。候选区间在原始击键上,视图因此直接用击键串。
    fn record_details(&mut self, cands: &[Candidate]) {
        let view = LegacyView {
            revision: lueying_ranking::PoolRevision(0),
            raw: &self.report.keystrokes,
            query: &self.report.keystrokes,
            raw_to_query: &[],
        };
        let details: Vec<CandidateDetail> = cands
            .iter()
            .map(|cand| CandidateDetail::of(cand, &view))
            .collect();
        self.report.details = details;
    }

    /// 只有文字与消费终点的阶段(末束等)。
    pub(crate) fn stage_texts(
        &mut self,
        stage: TraceStage,
        entries: impl Iterator<Item = (String, usize)>,
    ) {
        let entries = entries
            .enumerate()
            .map(|(index, (text, consume_end))| StageEntry {
                text,
                consume_end,
                rank: u32::try_from(index + 1).unwrap_or(u32::MAX),
            })
            .collect();
        self.report.stages.insert(stage, entries);
    }

    /// 发布候选在引擎模块与摘要重排之后的最终顺序。
    /// 记录发布器隐藏的候选与理由。只保留第一次出现的理由,便于按文字归因。
    pub(crate) fn publication_hidden(
        &mut self,
        published: &[Candidate],
        hidden: &[Candidate],
        reasons: &[LossReason],
    ) {
        self.report.publication_hidden.clear();
        let published: BTreeSet<&str> = published.iter().map(|cand| cand.text.as_str()).collect();
        for (cand, reason) in hidden.iter().zip(reasons) {
            if published.contains(cand.text.as_str()) {
                continue;
            }
            self.report
                .publication_hidden
                .entry(cand.text.clone())
                .or_insert(*reason);
        }
    }

    pub(crate) fn published(&mut self, cands: &[Candidate]) {
        self.report.stages.insert(
            TraceStage::Publication,
            cands
                .iter()
                .enumerate()
                .map(|(index, cand)| StageEntry {
                    text: cand.text.clone(),
                    consume_end: cand.spans.last().map_or(0, |span| span.1),
                    rank: u32::try_from(index + 1).unwrap_or(u32::MAX),
                })
                .collect(),
        );
        self.record_details(cands);
    }

    /// 记录同步重排的准入窗口、最终顺序与剪枝。
    pub(crate) fn model_decision(
        &mut self,
        texts: &[String],
        compared: &[usize],
        order: &[usize],
        pruned: &[usize],
    ) {
        if compared.is_empty() && order.is_empty() {
            self.report.model_status = ModelStatus::Declined;
            return;
        }
        self.report.model_status = ModelStatus::Applied;
        let entries = |indices: &[usize]| -> Vec<StageEntry> {
            indices
                .iter()
                .enumerate()
                .filter_map(|(rank, &index)| {
                    Some(StageEntry {
                        text: texts.get(index)?.clone(),
                        consume_end: 0,
                        rank: u32::try_from(rank + 1).ok()?,
                    })
                })
                .collect()
        };
        self.report.model_compared = compared
            .iter()
            .filter_map(|&index| texts.get(index).cloned())
            .collect();
        self.report.model_pruned = pruned
            .iter()
            .filter_map(|&index| texts.get(index).cloned())
            .collect();
        self.report
            .stages
            .insert(TraceStage::ModelAdmission, entries(compared));
        self.report
            .stages
            .insert(TraceStage::ModelScore, entries(order));
        self.report
            .stages
            .insert(TraceStage::Fusion, entries(order));
    }

    #[cfg(any(test, feature = "bench-api"))]
    pub(crate) fn model_status(&mut self, status: ModelStatus) {
        self.report.model_status = status;
    }

    pub(crate) fn report(&self) -> &TraceReport {
        &self.report
    }
}
