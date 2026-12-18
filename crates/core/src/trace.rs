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
    CandidateId, InputCoverage, LanguageEvidence, LearnPolicy, PersonalEvidence, ReadingKind,
    Source,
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
    /// 可选的帧级只读事件缓冲。`None` 表示本次诊断从未打开事件作用域;
    /// 生产解码从不构造它,因此关闭时没有事件、额外分配或构造闭包调用。
    pub events: Option<EventBuffer>,
    /// 当前事件作用域绑定的帧号。
    pub event_frame: Option<u64>,
    /// [`Tracer::finish`] 冻结的完整性快照。
    pub event_integrity: EventIntegrity,
    /// 四类事件的接线/完成位。`NotWired` 与 `WiredZero` 必须可区分。
    pub stage_completion: StageCompletion,
    /// 解码阶段同文本/同消费终点的等价路径合并摘要。
    pub(crate) merge_summary: Option<crate::decoder::MergeSummary>,
}

impl TraceReport {
    /// 输入结束位置(不含末尾隔音符)。
    pub fn input_end(&self) -> usize {
        self.raw.trim_end_matches('\'').len()
    }

    /// 当前事件作用域的帧号;未打开事件作用域时为 `None`。
    pub fn frame_id(&self) -> Option<u64> {
        self.event_frame
    }

    /// [`Tracer::finish`] 冻结的完整性快照;未完成事件作用域时全为默认值。
    pub fn integrity(&self) -> EventIntegrity {
        self.event_integrity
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

    /// 解码等价重组摘要的只读计数:`(full_merged, equivalent_merged,
    /// independent_whole, alternate_splits)`。没有解码主路径摘要时返回 `None`。
    ///
    /// 只读诊断入口;不暴露内部类型,也不改变任何候选或排序。
    pub fn merge_counts(&self) -> Option<(usize, usize, usize, usize)> {
        self.merge_summary.as_ref().map(|summary| {
            (
                summary.full_merged,
                summary.equivalent_merged,
                summary.independent_whole,
                summary.alternate_splits,
            )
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
        if let Some(events) = self.events.as_ref() {
            if events.overflowed() {
                notes.push("event_overflow".to_string());
            }
            if events.duplicate_state_id() {
                notes.push("event_duplicate_state_id".to_string());
            }
            if events.duplicate_variant_id() {
                notes.push("event_duplicate_variant_id".to_string());
            }
            if events.broken_chain() {
                notes.push("event_broken_chain".to_string());
            }
            if events.foreign_frame() {
                notes.push("event_foreign_frame".to_string());
            }
            if events.is_closed() {
                notes.push("event_stream_closed".to_string());
            }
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

    /// 打开帧级只读事件作用域。
    ///
    /// `enable_trace()` 仍然只构造一个空 [`Tracer`];只有诊断调用方显式打开
    /// 作用域时才分配 [`EventBuffer`]。未调用时事件缓冲保持 `None`,关闭路径
    /// 没有额外分配、没有事件,也不会调用惰性构造闭包。
    pub fn begin_frame(&mut self, frame_id: u64) {
        match self.report.events.as_mut() {
            Some(buffer) => buffer.reset_for_frame(frame_id),
            None => self.report.events = Some(EventBuffer::for_frame(frame_id)),
        }
        self.report.event_frame = Some(frame_id);
        self.report.event_integrity = EventIntegrity {
            frame: Some(frame_id),
            ..EventIntegrity::default()
        };
        self.report.stage_completion = StageCompletion::default();
    }

    /// 结束当前事件作用域并冻结完整性快照。
    ///
    /// 一旦计数或动态载荷溢出,缓冲已经关闭;这里只做只读冻结,绝不调用
    /// 搜索、解码、排序或发布补救路径。
    pub fn finish(&mut self) -> EventIntegrity {
        let integrity = self
            .report
            .events
            .as_mut()
            .map(EventBuffer::finish)
            .unwrap_or_default();
        if let Some(buffer) = self.report.events.as_ref() {
            let summary = buffer.summary();
            self.report.stage_completion =
                self.report.stage_completion.with_emitted_summary(summary);
        }
        self.report.event_integrity = integrity;
        integrity
    }

    /// 标记某类事件入口已接线,但不产生事件。
    ///
    /// 与 [`Self::lazy_channel`] 等入口配合,报告可以区分「未接线」与
    /// 「已接线但本帧零事件」。
    pub fn wire_stage(&mut self, kind: EventKind) {
        if self.report.events.is_some() {
            self.report.stage_completion.mark_wired(kind);
        }
    }

    /// 当前帧的事件缓冲;未打开作用域时为 `None`。
    pub fn event_buffer(&self) -> Option<&EventBuffer> {
        self.report.events.as_ref()
    }

    /// 21a lookup 入口:记录真实 fuzzy、typo、变体与 scan 完整性。
    ///
    /// 只有事件作用域已打开时才会构造事件;否则立即返回,不做任何分配。
    pub fn lookup(&mut self, spec: LookupSpec<'_>) -> Option<u32> {
        let frame = self.report.event_frame?;
        let TraceReport {
            events,
            stage_completion,
            ..
        } = &mut self.report;
        let buffer = events.as_mut()?;
        stage_completion.mark_wired(EventKind::Channel);
        let scan_complete = !(spec.scan_truncated || spec.cap_hit);
        let mut key = EventStateKey::new(frame, spec.raw_start, spec.raw_end, spec.syllable);
        key.source = spec.source;
        key.variant = spec.variant;
        buffer.push_tracked(ReadEvent::Channel(ChannelLookupEvent {
            key,
            typo: spec.typo,
            fuzzy: spec.fuzzy,
            boundary_swap: false,
            raw_start: spec.raw_start,
            raw_end: spec.raw_end,
            syllable: spec.syllable.to_string(),
            units: Vec::new(),
            cost: 0.0,
            query: spec.query,
            access: spec.access,
            scanned: spec.scanned,
            cap: spec.cap,
            scan_truncated: spec.scan_truncated,
            cap_hit: spec.cap_hit,
            scan_complete,
            complete: spec.complete,
            negative: spec.negative,
        }))
    }

    /// 惰性记录一条 channel 事件;关闭事件作用域时不调用 `build`。
    pub fn lazy_channel<F>(&mut self, build: F) -> Option<u32>
    where
        F: FnOnce(u64) -> ChannelLookupEvent,
    {
        let frame = self.report.event_frame?;
        let TraceReport {
            events,
            stage_completion,
            ..
        } = &mut self.report;
        let buffer = events.as_mut()?;
        stage_completion.mark_wired(EventKind::Channel);
        buffer.push_tracked(ReadEvent::Channel(build(frame)))
    }

    /// 22a root 惰性构造入口;关闭事件作用域时不调用 `build`。
    pub fn lazy_root<F>(&mut self, build: F) -> Option<u32>
    where
        F: FnOnce(u64) -> RootNodeEvent,
    {
        let frame = self.report.event_frame?;
        let TraceReport {
            events,
            stage_completion,
            ..
        } = &mut self.report;
        let buffer = events.as_mut()?;
        stage_completion.mark_wired(EventKind::Root);
        buffer.push_tracked(ReadEvent::Root(build(frame)))
    }

    /// 22a column/beam 惰性构造入口;关闭事件作用域时不调用 `build`。
    pub fn lazy_column<F>(&mut self, build: F) -> Option<u32>
    where
        F: FnOnce(u64) -> ColumnBeamEvent,
    {
        let frame = self.report.event_frame?;
        let TraceReport {
            events,
            stage_completion,
            ..
        } = &mut self.report;
        let buffer = events.as_mut()?;
        stage_completion.mark_wired(EventKind::Column);
        buffer.push_tracked(ReadEvent::Column(build(frame)))
    }

    /// 物化/发布惰性构造入口;关闭事件作用域时不调用 `build`。
    pub fn lazy_materialize<F>(&mut self, build: F) -> Option<u32>
    where
        F: FnOnce(u64) -> MaterializePublishEvent,
    {
        let frame = self.report.event_frame?;
        let TraceReport {
            events,
            stage_completion,
            ..
        } = &mut self.report;
        let buffer = events.as_mut()?;
        stage_completion.mark_wired(EventKind::Materialize);
        buffer.push_tracked(ReadEvent::Materialize(build(frame)))
    }

    pub(crate) fn report(&self) -> &TraceReport {
        &self.report
    }
}

// ---------------------------------------------------------------------------
// Read-only first-loss event contract (PKG-20)
// ---------------------------------------------------------------------------
//
// The values below are the stable, read-only event contract that the channel,
// decoder, pool and publisher expose to diagnostics.  They are deliberately
// value objects: no event owns engine state, no event can feed back into a
// search/ranking decision, and an event is only produced when a diagnostic
// caller explicitly passes an [`EventSink`].  Production decode never builds a
// sink, so the gate is a single `Option` check and allocates nothing.
//
// The contract is intentionally forward compatible: `21a` (lexicon query
// evidence), `22a` (root/node/column/recombination), `24a` (competition plan)
// and `25a` (publication) only fill the fields that already exist here.  They
// must not change the meaning of an existing field; adding a new variant to an
// enum is additive, changing the key layout is not.

/// Hard cap on the number of events one frame may retain.
///
/// The buffer never grows past this limit.  The first dropped event turns
/// [`EventBuffer::overflowed`] on; attribution must then report `Unknown`
/// rather than silently reasoning over a truncated event set.
pub const EVENT_LIMIT: usize = 131_072;

/// Hard cap on the dynamic payload one frame may retain (strings, paths and
/// event-owned vectors).  The event-count cap and this cap are independent;
/// hitting either closes the stream and sets [`EventBuffer::overflowed`].
pub const EVENT_PAYLOAD_LIMIT: usize = 16 * 1024 * 1024;

/// Where a channel/lookup fact came from.  This is the `来源` component of the
/// state key and also the `访问范围` of a channel/lookup event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventSource {
    /// Literal full-pinyin edge (`ni` -> `ni`).
    #[default]
    Literal,
    /// Literal abbreviation edge (`n` -> `ni`, `zh` -> `zhong`).
    Abbreviation,
    /// Fuzzy expansion of a literal syllable (`zi` -> `zhi`).
    Fuzzy,
    /// Typo correction edge (`hoa` -> `hao`).
    Typo,
    /// Cross-boundary letter swap (`hoa` -> `hao` split over two syllables).
    BoundarySwap,
    /// Last-syllable completion.
    Completion,
    /// User dictionary / learned word.
    User,
    /// Module supplied candidate (English, quick, emoji, address, action).
    Module,
    /// Quick trigger slot.
    Quick,
    /// Action command candidate.
    Action,
    /// Verbatim English output.
    English,
    /// Source is not observable in the current stage.
    Unknown,
}

impl EventSource {
    /// Stable wire name.  Reports and future packages must use this spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Literal => "literal",
            Self::Abbreviation => "abbreviation",
            Self::Fuzzy => "fuzzy",
            Self::Typo => "typo",
            Self::BoundarySwap => "boundary_swap",
            Self::Completion => "completion",
            Self::User => "user",
            Self::Module => "module",
            Self::Quick => "quick",
            Self::Action => "action",
            Self::English => "english",
            Self::Unknown => "unknown",
        }
    }
}

/// What a channel/lookup event was allowed to read.  `Channel` is a lattice
/// edge, `Lexicon` is a dictionary query, `Pool`/`Publish` are materialization
/// queries.  Future packages may add variants; the existing names are frozen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventAccess {
    /// Public or private lattice edge (literal, fuzzy, abbreviation).
    #[default]
    Channel,
    /// Main dictionary lookup.
    Lexicon,
    /// User dictionary lookup.
    UserLexicon,
    /// Pool materialization lookup.
    Pool,
    /// Publication decision.
    Publish,
}

impl EventAccess {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Lexicon => "lexicon",
            Self::UserLexicon => "user_lexicon",
            Self::Pool => "pool",
            Self::Publish => "publish",
        }
    }
}

/// Pipeline stage named by an event.  This is the same vocabulary the first-loss
/// ledger uses; it is not a ranking decision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventStage {
    #[default]
    Input,
    Frame,
    Channel,
    Lexicon,
    Root,
    Node,
    Column,
    Recombine,
    Pool,
    Plan,
    Publish,
    Unknown,
}

impl EventStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Frame => "frame",
            Self::Channel => "channel",
            Self::Lexicon => "lexicon",
            Self::Root => "root",
            Self::Node => "node",
            Self::Column => "column",
            Self::Recombine => "recombine",
            Self::Pool => "pool",
            Self::Plan => "plan",
            Self::Publish => "publish",
            Self::Unknown => "unknown",
        }
    }
}

/// Why an edge, node, column or candidate was dropped.  `Other` lets later
/// packages add a stable reason without changing the numeric layout; the
/// string must be a compile-time literal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventReason {
    #[default]
    None,
    Literal,
    Abbreviation,
    Fuzzy,
    Typo,
    BoundarySwap,
    /// The per-column 48/80/96 node cap rejected the node.
    NodeCap,
    /// An equivalent node with the same `(start, word)` was kept.
    MergedEquivalent,
    /// The root walker exhausted its 4096 visit budget.
    EnumerationBudget,
    /// The lexicon signature scan hit `SCAN_VISIT_CAP`.
    LexiconScanCap,
    /// The column beam cutoff rejected the path.
    BeamCap,
    /// The recombination representative disappeared before the beam.
    RecombineLost,
    /// The path only materialized as a prefix candidate.
    PrefixOnly,
    /// A surviving last-column path did not become a whole candidate.
    WholePathMissing,
    /// The publication composition sentence budget hid the candidate.
    CompositionBudget,
    /// The publication family budget hid the candidate.
    FamilyBudget,
    /// The publication English-prefix budget hid the candidate.
    EnglishPrefixBudget,
    /// A module filter hid the candidate.
    ModuleFiltered,
    /// Export-pipeline admission rejected the candidate.
    ModelAdmission,
    /// The candidate was admitted but ranked below the cutoff.
    LowerUtility,
    /// A lookup explicitly returned no dictionary hit.
    NegativeLookup,
    /// The dictionary word exists but no typed channel edge reads it.
    ReadingMismatch,
    /// A future package supplied reason, frozen by its literal.
    Other(&'static str),
}

impl EventReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Literal => "literal",
            Self::Abbreviation => "abbreviation",
            Self::Fuzzy => "fuzzy",
            Self::Typo => "typo",
            Self::BoundarySwap => "boundary_swap",
            Self::NodeCap => "node_cap",
            Self::MergedEquivalent => "merged_equivalent",
            Self::EnumerationBudget => "enumeration_budget",
            Self::LexiconScanCap => "lexicon_scan_cap",
            Self::BeamCap => "beam_cap",
            Self::RecombineLost => "recombine_lost",
            Self::PrefixOnly => "prefix_only",
            Self::WholePathMissing => "whole_path_missing",
            Self::CompositionBudget => "composition_budget",
            Self::FamilyBudget => "family_budget",
            Self::EnglishPrefixBudget => "english_prefix_budget",
            Self::ModuleFiltered => "module_filtered",
            Self::ModelAdmission => "model_admission",
            Self::LowerUtility => "lower_utility",
            Self::NegativeLookup => "negative_lookup",
            Self::ReadingMismatch => "reading_mismatch",
            Self::Other(reason) => reason,
        }
    }
}

/// The state key every read-only event carries.
///
/// Field set is frozen by PKG-20: frame id, raw byte range, canonical syllable,
/// consumption end, word id, parent state, history, source, variant, score bits
/// and stable order.  R20E adds the explicit identities below so attribution no
/// longer has to overload the word id or a per-candidate ordinal:
///
/// * `state_id` is frame-unique and never reused;
/// * `parent_id` points at the parent `state_id` in the same frame (`0` means
///   the initial state);
/// * `variant_id` is frame-unique and never reused, while the legacy `variant`
///   keeps the small per-group ordinal for wire compatibility.
///
/// `score_bits` is the IEEE-754 bit pattern, so two events compare bit-exactly
/// and the key stays `Eq`/`Ord` without float caveats.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EventStateKey {
    /// Frame identity inside the diagnostic session.
    pub frame: u64,
    /// Raw input byte start (inclusive).
    pub raw_start: usize,
    /// Raw input byte end (exclusive).
    pub raw_end: usize,
    /// Canonical syllable (or joined syllables for a boundary swap).
    pub syllable: String,
    /// Consumption end in raw bytes.
    pub consume_end: usize,
    /// Word identity; `0` means no word has been bound yet.
    pub word: u32,
    /// Parent state identity; `0` means the initial state.
    pub parent: u32,
    /// Frame-unique, never-reused state identity; `0` is assigned on push.
    pub state_id: u32,
    /// Parent state identity in the same frame; `0` means the initial state.
    pub parent_id: u32,
    /// Frame-unique, never-reused variant identity; `0` is assigned on push.
    pub variant_id: u32,
    /// History identity; `0` means no left history.
    pub history: u64,
    /// Reading/source family.
    pub source: EventSource,
    /// Variant ordinal inside the same `(raw, syllable, source)` group.
    pub variant: u16,
    /// Score bit pattern (`f64::to_bits`), never the float itself.
    pub score_bits: u64,
    /// Stable order inside the frame (monotone recording order).
    pub order: u32,
}

impl EventStateKey {
    /// Build a minimal key.  Diagnostic callers fill the remaining fields.
    pub fn new(frame: u64, raw_start: usize, raw_end: usize, syllable: &str) -> Self {
        Self {
            frame,
            raw_start,
            raw_end,
            syllable: syllable.to_string(),
            consume_end: raw_end,
            ..Self::default()
        }
    }

    /// True when the key has the identity fields attribution needs.
    pub fn is_identified(&self) -> bool {
        self.raw_end >= self.raw_start && self.consume_end >= self.raw_start
    }
}

/// One canonical unit inside a channel edge.  A normal edge has one unit; a
/// boundary swap has two (the two swapped halves are atomic).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelUnit {
    /// Canonical syllable text.
    pub syllable: String,
    /// The unit is an abbreviation (one letter or `zh`/`ch`/`sh`).
    pub abbrev: bool,
    /// The unit came from a typo correction.
    pub typo: bool,
    /// Raw byte span of this unit.
    pub raw_start: usize,
    pub raw_end: usize,
}

/// A real channel edge, including the private typo and boundary-swap edges.
///
/// This is the read-only evidence `PKG-08` was missing: `channel_no_edge` and
/// `dictionary_reading_mismatch` can now be decided from the actual lattice
/// instead of being guessed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelLookupEvent {
    /// State key (frame/raw span/syllable/variant/order...).
    pub key: EventStateKey,
    /// The edge is a typo correction.
    pub typo: bool,
    /// The edge came from an actual fuzzy expansion, not an inference.
    pub fuzzy: bool,
    /// The edge is a cross-boundary swap (two atomic units).
    pub boundary_swap: bool,
    /// Raw byte span of the whole edge (inclusive start, exclusive end).
    pub raw_start: usize,
    pub raw_end: usize,
    /// Canonical primary syllable (joined with `+` for a boundary swap).
    pub syllable: String,
    /// One unit for a normal edge, two for a boundary swap.
    pub units: Vec<ChannelUnit>,
    /// Channel cost in nat.
    pub cost: f64,
    /// Frame-local lookup query id.
    pub query: u64,
    /// Access scope (`channel` for lattice edges, `lexicon` for lookups).
    pub access: EventAccess,
    /// Records scanned by the query (`0` when the query is not a lexicon scan).
    pub scanned: u32,
    /// Effective cap (`0` when uncapped).
    pub cap: u32,
    /// The query hit the scan cap.
    pub scan_truncated: bool,
    /// The query hit its result cap.
    pub cap_hit: bool,
    /// The scan reached a complete answer (`!scan_truncated && !cap_hit`).
    pub scan_complete: bool,
    /// The whole raw input is readable by full syllables.
    pub complete: bool,
    /// The lookup is a negative example (`no hit`), not a positive edge.
    pub negative: bool,
}

/// A word-graph root/node visit.  Filled by `22a` from the decoder; PKG-20
/// freezes the shape and the 4096 / 48 / 80 / 96 fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RootNodeEvent {
    /// State key.
    pub key: EventStateKey,
    /// DFS root raw position.
    pub root: usize,
    /// Node end raw position.
    pub end: usize,
    /// Visit ordinal inside the root (1-based).
    pub visit: u32,
    /// Exact visit at which the 4096 budget was exhausted.
    pub budget_exhausted_at: Option<u32>,
    /// Effective node cap (48/80/96) for this node group.
    pub cap: Option<u16>,
    /// Rank among all enumerated nodes before the cap (1-based).
    pub rank_before_cap: Option<u32>,
    /// Rank among kept nodes after the cap (1-based).
    pub rank_after_cap: Option<u32>,
    /// The node survived the cap.
    pub kept: bool,
    /// Rejection reason when `kept == false`.
    pub reject: Option<EventReason>,
    /// Human-readable detail for the report.
    pub detail: String,
}

/// Gain breakdown of a column state.  All values are additive parts of the
/// path score; the field set is frozen, later packages fill zeros for parts
/// that do not exist yet.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GainBreakdown {
    pub word: f64,
    pub transition: f64,
    pub language: f64,
    pub fuzzy_relief: f64,
    pub channel: f64,
    pub completion: f64,
    pub personal: f64,
    pub bonus: f64,
}

impl GainBreakdown {
    /// Sum of every part, in the fixed field order.
    pub fn total(self) -> f64 {
        self.word
            + self.transition
            + self.language
            + self.fuzzy_relief
            + self.channel
            + self.completion
            + self.personal
            + self.bonus
    }
}

/// Provenance of a reconstructed diagnostic value.
///
/// A value that was not observed in the live pipeline must be `Unavailable`;
/// diagnosis must never fabricate a zero and present it as measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventValue {
    /// Read from the live pipeline.
    Observed,
    /// Reconstructed from another observable event and explicitly marked.
    Reconstructed,
    /// Not observable in this stage; the numeric field is not a measurement.
    #[default]
    Unavailable,
}

impl EventValue {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Reconstructed => "reconstructed",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A column beam decision.  Filled by `22a`; PKG-20 freezes the shape.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnBeamEvent {
    /// State key.
    pub key: EventStateKey,
    /// Column raw end.
    pub end: usize,
    /// Effective beam width (`200` internal, `300` last column).
    pub beam_width: u16,
    /// Parent chain before entering the beam (same-frame `state_id`s).
    pub before: Vec<u32>,
    /// Parent chain after the beam cut (same-frame `state_id`s).
    pub after: Vec<u32>,
    /// Equivalent recombination representative (same-frame `state_id`).
    pub representative: Option<u32>,
    /// Ancestor states preserved by the representative mapping (same-frame
    /// `state_id`s).
    pub ancestors: Vec<u32>,
    /// Gain breakdown of the state.
    pub gains: GainBreakdown,
    /// Provenance of [`Self::gains`].  Reconstructed/speculative breakdowns
    /// must stay `EventValue::Unavailable`.
    pub gains_value: EventValue,
    /// Provenance of `key.score_bits`; reconstructed speculative values are
    /// `EventValue::Unavailable`.
    pub score_value: EventValue,
    /// Provenance of the representative/ancestor reconstruction.  A value that
    /// was guessed or back-filled is `EventValue::Unavailable`.
    pub reconstructed: EventValue,
    /// Cutoff score bits (the lowest kept score).
    pub cutoff_bits: Option<u64>,
    /// Reserved (保底) slot index, when the state used one.
    pub reserve_slot: Option<u16>,
    /// The state survived the beam.
    pub kept: bool,
    /// Rejection reason when `kept == false`.
    pub reject: Option<EventReason>,
    /// Human-readable detail.
    pub detail: String,
}

/// Last-column path -> action -> pool -> family -> C/N/R -> publication.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlanSlot {
    /// Competition plan slot (C), `None` when no plan was built.
    pub competition: Option<u16>,
    /// Neural slot (N), `None` when the model did not score the candidate.
    pub neural: Option<u16>,
    /// Right-context slot (R), `None` when no complete right group existed.
    pub right: Option<u16>,
}

/// Which kind of action the materialized candidate carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventAction {
    /// Ordinary text candidate.
    #[default]
    Text,
    /// Action command (does not commit text).
    Command,
    /// Verbatim English output.
    VerbatimEnglish,
    /// Quick slot (date/time/number/symbol).
    Quick,
    /// Module supplied fixed candidate.
    Module,
}

impl EventAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Command => "command",
            Self::VerbatimEnglish => "verbatim_english",
            Self::Quick => "quick",
            Self::Module => "module",
        }
    }
}

/// Pool materialization disposition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventPool {
    /// Accepted as a distinct pool candidate.
    #[default]
    Accepted,
    /// Equivalent paths were merged into this representative.
    Merged,
    /// Dropped before publication.
    Dropped,
}

impl EventPool {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Merged => "merged",
            Self::Dropped => "dropped",
        }
    }
}

/// Complete action carried by a materialized candidate.
///
/// `MaterializePublishEvent::action` and `action_id` remain the stable short
/// form; this record adds every side flag and the learn policy so the action is
/// not reconstructed from unrelated fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventActionDetail {
    /// Action kind.
    pub kind: EventAction,
    /// Action command id, when `kind == Command`.
    pub action_id: Option<String>,
    /// Quick-slot candidate.
    pub quick: bool,
    /// Verbatim English output.
    pub verbatim_english: bool,
    /// Module supplied fixed candidate.
    pub module: bool,
    /// The candidate must never be learned.
    pub no_learn: bool,
    /// Learning space for this candidate.
    pub learn_policy: LearnPolicy,
    /// Learning key, when the candidate carries one.
    pub learn_key: Option<String>,
}

impl EventActionDetail {
    /// True for a command action that does not commit text.
    pub fn is_command(&self) -> bool {
        self.kind == EventAction::Command
    }
}

/// One materialization / publication decision per pre-publication candidate.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaterializePublishEvent {
    /// State key of the materialized candidate.
    pub key: EventStateKey,
    /// Path states that produced the candidate (last-column path).
    pub path: Vec<EventStateKey>,
    /// Candidate display text.
    pub text: String,
    /// Display text char count (cheap length check without re-scanning).
    pub text_chars: u16,
    /// Action kind.
    pub action: EventAction,
    /// Action command id, when `action == Command`.
    pub action_id: Option<String>,
    /// Complete action, including side flags and learn policy.  `action` and
    /// `action_id` above remain the stable short form.
    pub action_detail: EventActionDetail,
    /// Pool disposition.
    pub pool: EventPool,
    /// Number of equivalent paths absorbed by this representative.
    pub merged_paths: u32,
    /// Representative text when `pool == Merged`.
    pub representative: Option<String>,
    /// Publication family/source label.
    pub family: String,
    /// C/N/R plan slots.
    pub plan: PlanSlot,
    /// 0-based publication position, `None` when hidden.
    pub publish: Option<u32>,
    /// Every rejection reason, in stage order.
    pub rejects: Vec<(EventStage, EventReason)>,
    /// Human-readable detail.
    pub detail: String,
}

/// 21a lookup 入口的只读参数。
///
/// `access` 区分主词典、用户词典与信道边;`fuzzy`/`typo` 是实际读法事实,
/// `variant` 是同一 `(raw, syllable, source)` 组内的小序号。`scanned`/`cap`
/// 与两个 truncated 位共同给出 scan 完整性。
#[derive(Clone, Copy, Debug, Default)]
pub struct LookupSpec<'a> {
    pub raw_start: usize,
    pub raw_end: usize,
    pub syllable: &'a str,
    pub access: EventAccess,
    pub source: EventSource,
    pub fuzzy: bool,
    pub typo: bool,
    pub variant: u16,
    pub query: u64,
    pub scanned: u32,
    pub cap: u32,
    pub scan_truncated: bool,
    pub cap_hit: bool,
    pub complete: bool,
    pub negative: bool,
}

impl<'a> LookupSpec<'a> {
    /// Minimal lookup spec for a main-dictionary hit.
    pub fn new(raw_start: usize, raw_end: usize, syllable: &'a str) -> Self {
        Self {
            raw_start,
            raw_end,
            syllable,
            access: EventAccess::Lexicon,
            ..Self::default()
        }
    }
}

/// One buffered read-only event.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadEvent {
    Channel(ChannelLookupEvent),
    Root(RootNodeEvent),
    Column(ColumnBeamEvent),
    Materialize(MaterializePublishEvent),
}

impl ReadEvent {
    /// Stable event kind name.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Channel(_) => "channel",
            Self::Root(_) => "root",
            Self::Column(_) => "column",
            Self::Materialize(_) => "materialize",
        }
    }

    /// Typed event kind.
    pub const fn event_kind(&self) -> EventKind {
        match self {
            Self::Channel(_) => EventKind::Channel,
            Self::Root(_) => EventKind::Root,
            Self::Column(_) => EventKind::Column,
            Self::Materialize(_) => EventKind::Materialize,
        }
    }

    /// The carried state key.
    pub fn key(&self) -> &EventStateKey {
        match self {
            Self::Channel(event) => &event.key,
            Self::Root(event) => &event.key,
            Self::Column(event) => &event.key,
            Self::Materialize(event) => &event.key,
        }
    }

    /// The carried state key, mutable for frame-local identity assignment.
    fn key_mut(&mut self) -> &mut EventStateKey {
        match self {
            Self::Channel(event) => &mut event.key,
            Self::Root(event) => &mut event.key,
            Self::Column(event) => &mut event.key,
            Self::Materialize(event) => &mut event.key,
        }
    }

    /// Dynamic payload retained by one event (heap strings plus the element
    /// storage of owned paths/unit/ancestor/reject vectors).  Fixed-size event
    /// slots are deliberately not counted: the 16 MiB cap is about the frame's
    /// dynamic payload, not the enum discriminant.
    pub fn payload_bytes(&self) -> usize {
        match self {
            Self::Channel(event) => {
                event.key.dynamic_bytes()
                    + event.syllable.len()
                    + event.units.len() * std::mem::size_of::<ChannelUnit>()
                    + event
                        .units
                        .iter()
                        .map(|unit| unit.syllable.len())
                        .sum::<usize>()
            }
            Self::Root(event) => event.key.dynamic_bytes() + event.detail.len(),
            Self::Column(event) => {
                event.key.dynamic_bytes()
                    + event.detail.len()
                    + (event.before.len() + event.after.len() + event.ancestors.len())
                        * std::mem::size_of::<u32>()
            }
            Self::Materialize(event) => {
                event.key.dynamic_bytes()
                    + event
                        .path
                        .iter()
                        .map(|state| state.dynamic_bytes() + std::mem::size_of::<EventStateKey>())
                        .sum::<usize>()
                    + event.text.len()
                    + event.family.len()
                    + event.detail.len()
                    + event.action_detail.payload_bytes()
                    + event.representative.as_ref().map_or(0, String::len)
                    + event.rejects.len()
                        * (std::mem::size_of::<EventStage>() + std::mem::size_of::<EventReason>())
            }
        }
    }
}

impl EventStateKey {
    /// Heap bytes owned by the key itself (the key slot lives inline).
    fn dynamic_bytes(&self) -> usize {
        self.syllable.len()
    }
}

impl EventActionDetail {
    /// Heap bytes owned by the action detail (the record itself lives inline).
    fn payload_bytes(&self) -> usize {
        self.action_id.as_ref().map_or(0, String::len)
            + self.learn_key.as_ref().map_or(0, String::len)
    }
}

/// The four read-only event kinds.  The bit layout is stable and is used by
/// [`StageCompletion`] so reports can distinguish "hook not wired" from
/// "hook wired, zero events this frame".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventKind {
    Channel,
    Root,
    Column,
    Materialize,
}

impl EventKind {
    pub const fn bit(self) -> u8 {
        match self {
            Self::Channel => 1,
            Self::Root => 2,
            Self::Column => 4,
            Self::Materialize => 8,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Root => "root",
            Self::Column => "column",
            Self::Materialize => "materialize",
        }
    }
}

/// Stage wiring state for one event kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StageWiring {
    /// No diagnostic hook ran for this kind in the frame.
    #[default]
    NotWired,
    /// The hook ran but produced zero retained events.
    WiredZero,
    /// At least one event of this kind was retained.
    WiredWithEvents,
}

/// Per-kind wiring and completion bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageCompletion {
    wired_bits: u8,
    emitted_bits: u8,
}

impl StageCompletion {
    /// Bits set by event entry points, including hooks that produced no event.
    pub const fn wired_bits(self) -> u8 {
        self.wired_bits
    }

    /// Bits with at least one retained event.
    pub const fn emitted_bits(self) -> u8 {
        self.emitted_bits
    }

    pub fn status(self, kind: EventKind) -> StageWiring {
        let bit = kind.bit();
        if self.emitted_bits & bit != 0 {
            StageWiring::WiredWithEvents
        } else if self.wired_bits & bit != 0 {
            StageWiring::WiredZero
        } else {
            StageWiring::NotWired
        }
    }

    pub fn is_not_wired(self, kind: EventKind) -> bool {
        self.status(kind) == StageWiring::NotWired
    }

    pub fn is_wired_zero(self, kind: EventKind) -> bool {
        self.status(kind) == StageWiring::WiredZero
    }

    pub fn is_wired(self, kind: EventKind) -> bool {
        self.wired_bits & kind.bit() != 0
    }

    pub(crate) fn mark_wired(&mut self, kind: EventKind) {
        self.wired_bits |= kind.bit();
    }

    pub(crate) fn with_emitted_summary(mut self, summary: EventSummary) -> Self {
        if summary.channel > 0 {
            self.emitted_bits |= EventKind::Channel.bit();
        }
        if summary.root > 0 {
            self.emitted_bits |= EventKind::Root.bit();
        }
        if summary.column > 0 {
            self.emitted_bits |= EventKind::Column.bit();
        }
        if summary.materialize > 0 {
            self.emitted_bits |= EventKind::Materialize.bit();
        }
        self
    }
}

/// Frozen integrity snapshot of one frame event buffer.
///
/// `overflow`, `duplicate_state_id`, `duplicate_variant_id`, `broken_chain`
/// and `foreign_frame` are independent flags.  An overflowing buffer is closed:
/// later events are dropped and attribution must degrade to `Unknown` instead of
/// pretending the retained set is complete.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventIntegrity {
    pub frame: Option<u64>,
    pub recorded: usize,
    pub payload_bytes: usize,
    pub count_limit: usize,
    pub payload_limit: usize,
    pub overflow: bool,
    pub count_overflow: bool,
    pub payload_overflow: bool,
    pub duplicate_state_id: bool,
    pub duplicate_variant_id: bool,
    pub broken_chain: bool,
    pub foreign_frame: bool,
    pub closed: bool,
    pub finished: bool,
}

impl EventIntegrity {
    /// No attribution-relevant defect was observed.
    pub fn intact(self) -> bool {
        !self.overflow
            && !self.duplicate_state_id
            && !self.duplicate_variant_id
            && !self.broken_chain
            && !self.foreign_frame
    }

    /// Finished and intact.
    pub fn clean(self) -> bool {
        self.finished && self.intact()
    }
}

/// Bounded, append-only event buffer.
///
/// The buffer is only constructed by diagnostics.  It enforces two independent
/// per-frame caps: event count ([`EVENT_LIMIT`]) and dynamic payload
/// ([`EVENT_PAYLOAD_LIMIT`]).  Once either cap is hit the stream is closed:
/// later events are counted as dropped and `overflowed()` becomes true, so
/// attribution degrades to `Unknown` instead of silently truncating.
#[derive(Clone, Debug)]
pub struct EventBuffer {
    events: Vec<ReadEvent>,
    limit: usize,
    payload_limit: usize,
    payload_bytes: usize,
    frame: Option<u64>,
    next_state_id: u32,
    next_variant_id: u32,
    state_ids: BTreeSet<u32>,
    variant_ids: BTreeSet<u32>,
    overflow: bool,
    count_overflow: bool,
    payload_overflow: bool,
    duplicate_state_id: bool,
    duplicate_variant_id: bool,
    broken_chain: bool,
    foreign_frame: bool,
    closed: bool,
    finished: bool,
    dropped: u64,
}

impl Default for EventBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBuffer {
    /// Empty buffer with the contract hard caps.
    pub fn new() -> Self {
        Self::with_limits(EVENT_LIMIT, EVENT_PAYLOAD_LIMIT)
    }

    /// Empty buffer with an explicit event-count cap (tests use small caps).
    pub fn with_limit(limit: usize) -> Self {
        Self::with_limits(limit, EVENT_PAYLOAD_LIMIT)
    }

    /// Empty buffer with explicit event-count and dynamic-payload caps.
    pub fn with_limits(limit: usize, payload_limit: usize) -> Self {
        Self {
            events: Vec::new(),
            limit,
            payload_limit,
            payload_bytes: 0,
            frame: None,
            next_state_id: 1,
            next_variant_id: 1,
            state_ids: BTreeSet::new(),
            variant_ids: BTreeSet::new(),
            overflow: false,
            count_overflow: false,
            payload_overflow: false,
            duplicate_state_id: false,
            duplicate_variant_id: false,
            broken_chain: false,
            foreign_frame: false,
            closed: false,
            finished: false,
            dropped: 0,
        }
    }

    /// Empty buffer already bound to one frame.
    pub fn for_frame(frame: u64) -> Self {
        let mut buffer = Self::new();
        buffer.frame = Some(frame);
        buffer
    }

    /// Reuse the buffer for a new frame.
    ///
    /// Events, flags and payload accounting are cleared.  Identities are only
    /// reset when the frame id changes; clearing inside the same frame keeps
    /// allocating fresh `state_id`/`variant_id` values so no identity is ever
    /// reused.
    pub fn reset_for_frame(&mut self, frame: u64) {
        let same_frame = self.frame == Some(frame);
        self.clear();
        if !same_frame {
            self.next_state_id = 1;
            self.next_variant_id = 1;
            self.state_ids.clear();
            self.variant_ids.clear();
        }
        self.frame = Some(frame);
    }

    /// Drop every event and reset overflow/dropped counters.
    ///
    /// The frame binding, caps and identity watermark are kept, so identities
    /// are never reused inside one frame.  Use [`Self::reset_for_frame`] to
    /// start a different frame.
    pub fn clear(&mut self) {
        self.events.clear();
        self.payload_bytes = 0;
        self.overflow = false;
        self.count_overflow = false;
        self.payload_overflow = false;
        self.duplicate_state_id = false;
        self.duplicate_variant_id = false;
        self.broken_chain = false;
        self.foreign_frame = false;
        self.closed = false;
        self.finished = false;
        self.dropped = 0;
    }

    /// Frame the buffer is bound to, if any.
    pub fn frame(&self) -> Option<u64> {
        self.frame
    }

    /// Retained events.
    pub fn events(&self) -> &[ReadEvent] {
        &self.events
    }

    /// Retained event count.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Event-count hard cap.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Dynamic-payload hard cap in bytes.
    pub fn payload_limit(&self) -> usize {
        self.payload_limit
    }

    /// Retained dynamic payload in bytes.
    pub fn payload_bytes(&self) -> usize {
        self.payload_bytes
    }

    /// True once either hard cap closed the stream.
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    pub fn count_overflowed(&self) -> bool {
        self.count_overflow
    }

    pub fn payload_overflowed(&self) -> bool {
        self.payload_overflow
    }

    pub fn duplicate_state_id(&self) -> bool {
        self.duplicate_state_id
    }

    pub fn duplicate_variant_id(&self) -> bool {
        self.duplicate_variant_id
    }

    pub fn broken_chain(&self) -> bool {
        self.broken_chain
    }

    pub fn foreign_frame(&self) -> bool {
        self.foreign_frame
    }

    /// True once overflow closed the stream; no later event is retained.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Number of events dropped by a cap or a closed stream.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Append one event, respecting both hard caps.
    pub fn push(&mut self, event: ReadEvent) {
        let _ = self.push_tracked(event);
    }

    /// Append one event and return its frame-unique `state_id` when retained.
    ///
    /// The buffer assigns missing `frame`, `state_id` and `variant_id` values,
    /// links materialization paths, and records duplicate IDs or dangling
    /// parent/representative references as flags instead of silently reusing
    /// identities.
    pub fn push_tracked(&mut self, mut event: ReadEvent) -> Option<u32> {
        if self.closed || self.finished {
            self.dropped = self.dropped.saturating_add(1);
            return None;
        }
        let bytes = event.payload_bytes();
        let count_hit = self.events.len() >= self.limit;
        let payload_hit = self.payload_bytes.saturating_add(bytes) > self.payload_limit;
        if count_hit || payload_hit {
            self.count_overflow |= count_hit;
            self.payload_overflow |= payload_hit;
            self.overflow = true;
            self.closed = true;
            self.dropped = self.dropped.saturating_add(1);
            return None;
        }
        self.normalize_event(&mut event);
        let state_id = event.key().state_id;
        self.payload_bytes = self.payload_bytes.saturating_add(bytes);
        self.events.push(event);
        Some(state_id)
    }

    fn resolve_frame(&mut self, key: &mut EventStateKey) -> u64 {
        match (self.frame, key.frame) {
            (None, 0) => 0,
            (None, frame) => {
                self.frame = Some(frame);
                frame
            }
            (Some(frame), 0) => {
                key.frame = frame;
                frame
            }
            (Some(expected), frame) if frame != expected => {
                self.foreign_frame = true;
                key.frame = expected;
                expected
            }
            (Some(frame), _) => frame,
        }
    }

    fn assign_key(&mut self, key: &mut EventStateKey, frame: u64) {
        if key.frame == 0 {
            key.frame = frame;
        }
        if key.state_id == 0 {
            let id = self.next_state_id.max(1);
            key.state_id = id;
            if !self.state_ids.insert(id) {
                self.duplicate_state_id = true;
            }
            self.next_state_id = id.saturating_add(1).max(1);
        } else {
            if !self.state_ids.insert(key.state_id) {
                self.duplicate_state_id = true;
            }
            self.next_state_id = self.next_state_id.max(key.state_id.saturating_add(1));
        }
        if key.variant_id == 0 {
            let id = self.next_variant_id.max(1);
            key.variant_id = id;
            if !self.variant_ids.insert(id) {
                self.duplicate_variant_id = true;
            }
            self.next_variant_id = id.saturating_add(1).max(1);
        } else {
            if !self.variant_ids.insert(key.variant_id) {
                self.duplicate_variant_id = true;
            }
            self.next_variant_id = self.next_variant_id.max(key.variant_id.saturating_add(1));
        }
    }

    fn check_parent(&mut self, id: u32) {
        if id != 0 && !self.state_ids.contains(&id) {
            self.broken_chain = true;
        }
    }

    fn normalize_event(&mut self, event: &mut ReadEvent) {
        let frame = self.resolve_frame(event.key_mut());
        self.assign_key(event.key_mut(), frame);
        match event {
            ReadEvent::Channel(_) => {}
            ReadEvent::Root(root) => {
                self.check_parent(root.key.parent_id);
            }
            ReadEvent::Column(column) => {
                self.check_parent(column.key.parent_id);
                for id in column.before.iter().chain(column.after.iter()).copied() {
                    self.check_parent(id);
                }
                if let Some(id) = column.representative {
                    self.check_parent(id);
                }
                for id in &column.ancestors {
                    self.check_parent(*id);
                }
            }
            ReadEvent::Materialize(materialize) => {
                let mut previous = 0u32;
                for state in &mut materialize.path {
                    self.resolve_frame(state);
                    self.assign_key(state, frame);
                    if state.parent_id == 0 {
                        state.parent_id = previous;
                    } else {
                        self.check_parent(state.parent_id);
                    }
                    previous = state.state_id;
                }
                if materialize.key.parent_id == 0 {
                    materialize.key.parent_id = previous;
                } else {
                    self.check_parent(materialize.key.parent_id);
                }
            }
        }
    }

    fn validate_links(&mut self) {
        let known = self.state_ids.clone();
        for event in &self.events {
            match event {
                ReadEvent::Channel(_) => {}
                ReadEvent::Root(root) => {
                    if root.key.parent_id != 0 && !known.contains(&root.key.parent_id) {
                        self.broken_chain = true;
                    }
                }
                ReadEvent::Column(column) => {
                    if column.key.parent_id != 0 && !known.contains(&column.key.parent_id) {
                        self.broken_chain = true;
                    }
                    for id in column
                        .before
                        .iter()
                        .chain(column.after.iter())
                        .chain(column.ancestors.iter())
                        .copied()
                        .chain(column.representative)
                    {
                        if id != 0 && !known.contains(&id) {
                            self.broken_chain = true;
                        }
                    }
                }
                ReadEvent::Materialize(materialize) => {
                    let mut previous = 0u32;
                    for state in &materialize.path {
                        if state.parent_id != 0 && !known.contains(&state.parent_id) {
                            self.broken_chain = true;
                        }
                        if previous != 0 && state.parent_id != previous {
                            self.broken_chain = true;
                        }
                        previous = state.state_id;
                    }
                    if materialize.key.parent_id != 0 && !known.contains(&materialize.key.parent_id)
                    {
                        self.broken_chain = true;
                    }
                    if !materialize.path.is_empty() && materialize.key.parent_id != previous {
                        self.broken_chain = true;
                    }
                }
            }
        }
    }

    /// Freeze the frame and return its integrity snapshot.
    pub fn finish(&mut self) -> EventIntegrity {
        self.validate_links();
        self.finished = true;
        self.integrity()
    }

    /// Current integrity snapshot without changing the buffer.
    pub fn integrity(&self) -> EventIntegrity {
        EventIntegrity {
            frame: self.frame,
            recorded: self.events.len(),
            payload_bytes: self.payload_bytes,
            count_limit: self.limit,
            payload_limit: self.payload_limit,
            overflow: self.overflow,
            count_overflow: self.count_overflow,
            payload_overflow: self.payload_overflow,
            duplicate_state_id: self.duplicate_state_id,
            duplicate_variant_id: self.duplicate_variant_id,
            broken_chain: self.broken_chain,
            foreign_frame: self.foreign_frame,
            closed: self.closed,
            finished: self.finished,
        }
    }

    /// Read-only accounting summary for reports.
    pub fn summary(&self) -> EventSummary {
        let mut summary = EventSummary {
            limit: self.limit,
            payload_limit: self.payload_limit,
            recorded: self.events.len(),
            payload_bytes: self.payload_bytes,
            dropped: self.dropped,
            overflow: self.overflow,
            count_overflow: self.count_overflow,
            payload_overflow: self.payload_overflow,
            duplicate_state_id: self.duplicate_state_id,
            duplicate_variant_id: self.duplicate_variant_id,
            broken_chain: self.broken_chain,
            foreign_frame: self.foreign_frame,
            closed: self.closed,
            finished: self.finished,
            ..EventSummary::default()
        };
        for event in &self.events {
            match event {
                ReadEvent::Channel(_) => summary.channel += 1,
                ReadEvent::Root(_) => summary.root += 1,
                ReadEvent::Column(_) => summary.column += 1,
                ReadEvent::Materialize(_) => summary.materialize += 1,
            }
        }
        summary
    }
}

/// Zero-cost accounting snapshot of an [`EventBuffer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EventSummary {
    pub limit: usize,
    pub payload_limit: usize,
    pub recorded: usize,
    pub payload_bytes: usize,
    pub dropped: u64,
    pub overflow: bool,
    pub count_overflow: bool,
    pub payload_overflow: bool,
    pub duplicate_state_id: bool,
    pub duplicate_variant_id: bool,
    pub broken_chain: bool,
    pub foreign_frame: bool,
    pub closed: bool,
    pub finished: bool,
    pub channel: usize,
    pub root: usize,
    pub column: usize,
    pub materialize: usize,
}

/// The only recording gate.  `None` means "no diagnostics"; callers do not
/// allocate, branch into a recording path, or touch a sink.
#[derive(Debug)]
pub struct EventSink<'a> {
    buffer: &'a mut EventBuffer,
}

impl<'a> EventSink<'a> {
    /// Wrap a buffer.  Only diagnostics construct this.
    pub fn new(buffer: &'a mut EventBuffer) -> Self {
        Self { buffer }
    }

    /// Record a channel/lookup event.
    pub fn channel(&mut self, event: ChannelLookupEvent) {
        self.buffer.push(ReadEvent::Channel(event));
    }

    /// Record a root/node event.
    pub fn root(&mut self, event: RootNodeEvent) {
        self.buffer.push(ReadEvent::Root(event));
    }

    /// Record a column/beam/recombination event.
    pub fn column(&mut self, event: ColumnBeamEvent) {
        self.buffer.push(ReadEvent::Column(event));
    }

    /// Record a materialization/publication event.
    pub fn materialize(&mut self, event: MaterializePublishEvent) {
        self.buffer.push(ReadEvent::Materialize(event));
    }

    /// Record a pre-built event.
    pub fn record(&mut self, event: ReadEvent) {
        self.buffer.push(event);
    }

    /// True once the backing buffer dropped an event.
    pub fn overflowed(&self) -> bool {
        self.buffer.overflowed()
    }

    /// Number of retained events.
    pub fn recorded(&self) -> usize {
        self.buffer.len()
    }

    /// Read-only summary of the backing buffer.
    pub fn summary(&self) -> EventSummary {
        self.buffer.summary()
    }
}

#[cfg(test)]
mod event_contract_tests {
    use super::*;

    fn channel_event(raw_start: usize, raw_end: usize, syllable: &str) -> ChannelLookupEvent {
        ChannelLookupEvent {
            key: EventStateKey::new(7, raw_start, raw_end, syllable),
            raw_start,
            raw_end,
            syllable: syllable.to_string(),
            units: vec![ChannelUnit {
                syllable: syllable.to_string(),
                abbrev: false,
                typo: false,
                raw_start,
                raw_end,
            }],
            cost: 0.0,
            query: raw_start as u64,
            access: EventAccess::Channel,
            complete: true,
            ..ChannelLookupEvent::default()
        }
    }

    #[test]
    fn state_key_carries_every_frozen_field() {
        let mut key = EventStateKey::new(3, 1, 5, "hao");
        key.consume_end = 5;
        key.word = 9;
        key.parent = 4;
        key.history = 11;
        key.source = EventSource::Typo;
        key.variant = 2;
        key.score_bits = 0x3ff0_0000_0000_0000;
        key.order = 17;
        let copy = key.clone();
        assert_eq!(key, copy);
        assert!(key.is_identified());
        assert!(key.score_bits > 0);
        assert_eq!(key.source.as_str(), "typo");
    }

    #[test]
    fn buffer_respects_hard_cap_and_marks_overflow() {
        let mut buffer = EventBuffer::with_limit(2);
        buffer.push(ReadEvent::Channel(channel_event(0, 2, "ni")));
        buffer.push(ReadEvent::Channel(channel_event(2, 5, "hao")));
        assert!(!buffer.overflowed());
        buffer.push(ReadEvent::Channel(channel_event(5, 7, "ma")));
        assert!(buffer.overflowed());
        assert_eq!(buffer.dropped(), 1);
        assert_eq!(buffer.len(), 2);
        let summary = buffer.summary();
        assert_eq!(summary.recorded, 2);
        assert_eq!(summary.dropped, 1);
        assert_eq!(summary.channel, 2);
        assert_eq!(summary.materialize, 0);
        buffer.clear();
        assert!(!buffer.overflowed());
        assert!(buffer.is_empty());
    }

    #[test]
    fn sink_dispatches_all_four_event_kinds() {
        let mut buffer = EventBuffer::with_limit(16);
        {
            let mut sink = EventSink::new(&mut buffer);
            sink.channel(channel_event(0, 2, "ni"));
            sink.root(RootNodeEvent {
                key: EventStateKey::new(1, 0, 2, "ni"),
                root: 0,
                end: 2,
                visit: 1,
                cap: Some(48),
                kept: true,
                ..RootNodeEvent::default()
            });
            sink.column(ColumnBeamEvent {
                key: EventStateKey::new(1, 0, 2, "ni"),
                end: 2,
                beam_width: 200,
                kept: true,
                gains: GainBreakdown {
                    word: -1.5,
                    ..GainBreakdown::default()
                },
                ..ColumnBeamEvent::default()
            });
            sink.materialize(MaterializePublishEvent {
                key: EventStateKey::new(1, 0, 2, "ni"),
                text: "你".to_string(),
                pool: EventPool::Accepted,
                ..MaterializePublishEvent::default()
            });
        }
        let summary = buffer.summary();
        assert_eq!(summary.channel, 1);
        assert_eq!(summary.root, 1);
        assert_eq!(summary.column, 1);
        assert_eq!(summary.materialize, 1);
        assert_eq!(buffer.events()[0].kind(), "channel");
        assert_eq!(buffer.events()[1].kind(), "root");
        assert_eq!(buffer.events()[2].kind(), "column");
        assert_eq!(buffer.events()[3].kind(), "materialize");
    }

    #[test]
    fn boundary_swap_key_names_both_units() {
        let mut event = channel_event(0, 3, "hao+h");
        event.boundary_swap = true;
        event.typo = true;
        event.units = vec![
            ChannelUnit {
                syllable: "hao".to_string(),
                abbrev: false,
                typo: true,
                raw_start: 0,
                raw_end: 2,
            },
            ChannelUnit {
                syllable: "h".to_string(),
                abbrev: true,
                typo: true,
                raw_start: 2,
                raw_end: 3,
            },
        ];
        assert_eq!(event.units.len(), 2);
        assert!(event.boundary_swap);
        assert_eq!(event.key.syllable, "hao+h");
    }

    #[test]
    fn gain_breakdown_sums_in_frozen_order() {
        let gains = GainBreakdown {
            word: 1.0,
            transition: 2.0,
            language: 3.0,
            fuzzy_relief: -4.0,
            channel: 0.5,
            completion: 0.25,
            personal: 0.125,
            bonus: 0.0625,
        };
        assert!((gains.total() - 2.9375).abs() < 1e-12);
    }

    #[test]
    fn event_reasons_and_actions_have_stable_names() {
        assert_eq!(EventReason::NodeCap.as_str(), "node_cap");
        assert_eq!(
            EventReason::Other("future_reason").as_str(),
            "future_reason"
        );
        assert_eq!(EventAction::VerbatimEnglish.as_str(), "verbatim_english");
        assert_eq!(EventPool::Merged.as_str(), "merged");
        assert_eq!(EventStage::Publish.as_str(), "publish");
    }
}

#[cfg(test)]
mod frame_event_tests {
    use super::*;
    use crate::phase0_tests::common;
    use crate::{Config, Engine, Script};
    use std::sync::Arc;

    fn channel(syllable: &str) -> ChannelLookupEvent {
        ChannelLookupEvent {
            key: EventStateKey::new(0, 0, 2, syllable),
            raw_start: 0,
            raw_end: 2,
            syllable: syllable.to_string(),
            units: Vec::new(),
            ..ChannelLookupEvent::default()
        }
    }

    #[test]
    fn four_event_kinds_share_one_frame_and_link_state_ids() {
        let mut tracer = Tracer::default();
        tracer.begin_frame(42);
        assert_eq!(tracer.report().frame_id(), Some(42));

        let mut lookup = LookupSpec::new(0, 2, "ni");
        lookup.source = EventSource::Fuzzy;
        lookup.fuzzy = true;
        lookup.variant = 2;
        lookup.scanned = 12;
        lookup.cap = 64;
        let lookup_id = tracer.lookup(lookup).expect("lookup event");
        assert_ne!(lookup_id, 0);

        let root_id = tracer
            .lazy_root(|frame| RootNodeEvent {
                key: EventStateKey::new(frame, 0, 2, "ni"),
                root: 0,
                end: 2,
                visit: 1,
                cap: Some(48),
                kept: true,
                ..RootNodeEvent::default()
            })
            .expect("root event");
        assert_ne!(root_id, lookup_id);

        let column_id = tracer
            .lazy_column(|frame| {
                let mut key = EventStateKey::new(frame, 0, 2, "ni");
                key.parent_id = root_id;
                ColumnBeamEvent {
                    key,
                    end: 2,
                    beam_width: 200,
                    before: vec![root_id],
                    after: vec![root_id],
                    representative: Some(root_id),
                    ancestors: vec![root_id],
                    gains: GainBreakdown::default(),
                    gains_value: EventValue::Unavailable,
                    score_value: EventValue::Unavailable,
                    reconstructed: EventValue::Unavailable,
                    kept: true,
                    ..ColumnBeamEvent::default()
                }
            })
            .expect("column event");
        assert_ne!(column_id, root_id);

        let mut path = vec![
            EventStateKey::new(42, 0, 1, "n"),
            EventStateKey::new(42, 1, 2, "i"),
        ];
        path[0].parent_id = column_id;
        let materialize_id = tracer
            .lazy_materialize(|frame| {
                let mut key = EventStateKey::new(frame, 0, 2, "ni");
                key.consume_end = 2;
                MaterializePublishEvent {
                    key,
                    path,
                    text: "你".to_string(),
                    text_chars: 1,
                    action: EventAction::Text,
                    action_detail: EventActionDetail {
                        kind: EventAction::Text,
                        ..EventActionDetail::default()
                    },
                    pool: EventPool::Accepted,
                    family: "dictionary".to_string(),
                    publish: Some(0),
                    ..MaterializePublishEvent::default()
                }
            })
            .expect("materialize event");
        assert_ne!(materialize_id, column_id);

        let integrity = tracer.finish();
        assert!(integrity.clean(), "{integrity:?}");
        assert_eq!(integrity.frame, Some(42));
        assert_eq!(integrity.recorded, 4);
        assert!(!integrity.overflow);
        assert!(!integrity.broken_chain);
        assert!(!integrity.duplicate_state_id);
        assert!(!integrity.foreign_frame);

        let report = tracer.report();
        let buffer = report.events.as_ref().expect("event buffer");
        let summary = buffer.summary();
        assert_eq!(summary.channel, 1, "{summary:?}");
        assert_eq!(summary.root, 1, "{summary:?}");
        assert_eq!(summary.column, 1, "{summary:?}");
        assert_eq!(summary.materialize, 1, "{summary:?}");
        for event in buffer.events() {
            assert_eq!(event.key().frame, 42, "{event:?}");
            assert_ne!(event.key().state_id, 0, "{event:?}");
            assert_ne!(event.key().variant_id, 0, "{event:?}");
        }
        let mut ids = BTreeSet::new();
        for event in buffer.events() {
            assert!(ids.insert(event.key().state_id), "{event:?}");
        }
        for kind in [
            EventKind::Channel,
            EventKind::Root,
            EventKind::Column,
            EventKind::Materialize,
        ] {
            assert_eq!(
                report.stage_completion.status(kind),
                StageWiring::WiredWithEvents,
                "{kind:?}"
            );
        }

        let channel = buffer
            .events()
            .iter()
            .find_map(|event| match event {
                ReadEvent::Channel(channel) => Some(channel),
                _ => None,
            })
            .expect("channel");
        assert_eq!(channel.key.state_id, lookup_id);
        assert_eq!(channel.key.frame, 42);
        assert_eq!(channel.access, EventAccess::Lexicon);
        assert!(channel.fuzzy);
        assert!(!channel.typo);
        assert_eq!(channel.key.variant, 2);
        assert_ne!(channel.key.variant_id, 0);
        assert_eq!(channel.scanned, 12);
        assert_eq!(channel.cap, 64);
        assert!(!channel.scan_truncated);
        assert!(!channel.cap_hit);
        assert!(channel.scan_complete);

        let column = buffer
            .events()
            .iter()
            .find_map(|event| match event {
                ReadEvent::Column(column) => Some(column),
                _ => None,
            })
            .expect("column");
        assert_eq!(column.key.state_id, column_id);
        assert_eq!(column.key.parent_id, root_id);
        assert_eq!(column.representative, Some(root_id));
        assert_eq!(column.ancestors, [root_id]);
        assert_eq!(column.gains_value, EventValue::Unavailable);
        assert_eq!(column.score_value, EventValue::Unavailable);
        assert_eq!(column.reconstructed, EventValue::Unavailable);

        let materialize = buffer
            .events()
            .iter()
            .find_map(|event| match event {
                ReadEvent::Materialize(materialize) => Some(materialize),
                _ => None,
            })
            .expect("materialize");
        assert_eq!(materialize.key.state_id, materialize_id);
        assert_eq!(materialize.path.len(), 2);
        assert_eq!(materialize.path[0].parent_id, column_id);
        assert_eq!(materialize.path[1].parent_id, materialize.path[0].state_id);
        assert_eq!(materialize.key.parent_id, materialize.path[1].state_id);
        assert_eq!(materialize.action_detail.kind, EventAction::Text);
    }

    #[test]
    fn broken_chain_duplicate_ids_and_both_overflows_have_flags() {
        assert_eq!(EVENT_LIMIT, 131_072);
        assert_eq!(EVENT_PAYLOAD_LIMIT, 16 * 1024 * 1024);

        let mut buffer = EventBuffer::with_limit(16);
        let mut first = EventStateKey::new(9, 0, 2, "ni");
        first.state_id = 7;
        first.variant_id = 3;
        buffer.push(ReadEvent::Channel(ChannelLookupEvent {
            key: first,
            ..ChannelLookupEvent::default()
        }));
        let mut second = EventStateKey::new(9, 2, 4, "hao");
        second.state_id = 7;
        second.variant_id = 3;
        second.parent_id = 99;
        buffer.push(ReadEvent::Root(RootNodeEvent {
            key: second,
            ..RootNodeEvent::default()
        }));
        let integrity = buffer.finish();
        assert!(integrity.duplicate_state_id, "{integrity:?}");
        assert!(integrity.duplicate_variant_id, "{integrity:?}");
        assert!(integrity.broken_chain, "{integrity:?}");
        assert!(!integrity.overflow, "{integrity:?}");
        assert!(!integrity.intact(), "{integrity:?}");

        let mut count_capped = EventBuffer::with_limit(1);
        count_capped.push(ReadEvent::Channel(channel("ni")));
        count_capped.push(ReadEvent::Channel(channel("hao")));
        assert!(count_capped.count_overflowed());
        assert!(count_capped.overflowed());
        assert!(count_capped.is_closed());
        assert_eq!(count_capped.dropped(), 1);
        assert_eq!(count_capped.len(), 1);
        assert!(count_capped.finish().overflow);
        // A failed event stream is closed: diagnostics never fall back to a
        // search/decode call to repair the missing evidence.
        assert!(count_capped.is_closed());

        let mut payload_capped = EventBuffer::with_limits(10, 1);
        payload_capped.push(ReadEvent::Channel(channel("ni")));
        assert!(payload_capped.payload_overflowed());
        assert!(payload_capped.overflowed());
        assert!(payload_capped.is_closed());
        assert_eq!(payload_capped.len(), 0);
        let summary = payload_capped.summary();
        assert_eq!(summary.payload_bytes, 0);
        assert!(summary.payload_overflow);
        assert!(payload_capped.finish().payload_overflow);

        let mut reset = EventBuffer::for_frame(1);
        reset.push(ReadEvent::Channel(channel("ni")));
        reset.reset_for_frame(2);
        assert!(!reset.overflowed());
        assert!(reset.is_empty());
        assert_eq!(reset.frame(), Some(2));

        let mut same_frame = EventBuffer::for_frame(3);
        let first_id = same_frame
            .push_tracked(ReadEvent::Channel(channel("ni")))
            .expect("first event");
        same_frame.clear();
        let second_id = same_frame
            .push_tracked(ReadEvent::Channel(channel("ni")))
            .expect("second event");
        assert_ne!(first_id, second_id, "state ids must not be reused");
    }

    #[test]
    fn disabled_scope_calls_no_builder_and_creates_no_buffer() {
        let mut tracer = Tracer::default();
        let calls = std::cell::Cell::new(0);
        let _ = tracer.lazy_channel(|_| {
            calls.set(calls.get() + 1);
            ChannelLookupEvent::default()
        });
        let _ = tracer.lazy_root(|_| {
            calls.set(calls.get() + 1);
            RootNodeEvent::default()
        });
        let _ = tracer.lazy_column(|_| {
            calls.set(calls.get() + 1);
            ColumnBeamEvent::default()
        });
        let _ = tracer.lazy_materialize(|_| {
            calls.set(calls.get() + 1);
            MaterializePublishEvent::default()
        });
        assert!(tracer.lookup(LookupSpec::new(0, 2, "ni")).is_none());
        tracer.wire_stage(EventKind::Channel);
        let integrity = tracer.finish();
        assert_eq!(calls.get(), 0);
        assert!(tracer.event_buffer().is_none());
        assert!(tracer.report().events.is_none());
        assert_eq!(integrity.recorded, 0);
        assert!(!integrity.finished);
        assert_eq!(tracer.report().stage_completion.wired_bits(), 0);
        assert_eq!(integrity.payload_bytes, 0);
    }

    #[test]
    fn stage_completion_distinguishes_not_wired_from_wired_zero() {
        let mut tracer = Tracer::default();
        tracer.begin_frame(1);
        tracer.wire_stage(EventKind::Root);
        let integrity = tracer.finish();
        assert!(integrity.clean(), "{integrity:?}");
        let stages = tracer.report().stage_completion;
        assert_eq!(stages.status(EventKind::Root), StageWiring::WiredZero);
        assert_eq!(stages.status(EventKind::Channel), StageWiring::NotWired);
        assert_eq!(stages.status(EventKind::Column), StageWiring::NotWired);
        assert_eq!(stages.status(EventKind::Materialize), StageWiring::NotWired);
        assert_eq!(stages.wired_bits(), EventKind::Root.bit());
        assert_eq!(stages.emitted_bits(), 0);
    }

    fn build_engine(trace: bool) -> Engine {
        let mut engine = Engine::new(common::dict(), Config::default())
            .with_modules(Arc::new(crate::features::builtins(Script::Simplified)));
        if trace {
            engine.enable_trace();
        }
        engine
    }

    #[test]
    fn trace_and_events_never_change_candidate_order_bits() {
        let mut plain = build_engine(false);
        let mut traced = build_engine(true);
        common::type_into(&mut plain, "ba");
        common::type_into(&mut traced, "ba");
        let left = plain.candidates_detailed();
        let right = traced.candidates_detailed();
        assert_eq!(left.len(), right.len());
        for (a, b) in left.iter().zip(right) {
            assert_eq!(a.text, b.text);
            assert_eq!(a.words, b.words);
            assert_eq!(a.spans, b.spans);
            assert_eq!(a.consume, b.consume);
            assert_eq!(a.score.to_bits(), b.score.to_bits(), "score: {}", a.text);
            assert_eq!(a.channel.to_bits(), b.channel.to_bits(), "channel");
            assert_eq!(a.personal.to_bits(), b.personal.to_bits(), "personal");
            assert_eq!(a.language_evidence, b.language_evidence, "language");
            assert_eq!(a.merged_paths, b.merged_paths, "merged_paths");
            assert_eq!(a.full, b.full, "full");
            assert_eq!(a.exact, b.exact, "exact");
        }
    }

    #[test]
    fn materialization_events_carry_path_and_complete_action() {
        let view = crate::candidate_pool::LegacyView {
            revision: lueying_ranking::PoolRevision(0),
            raw: "ba",
            query: "ba",
            raw_to_query: &[],
        };
        let mut cand = Candidate::whole(2, "吧", -1.0);
        cand.action = Some("command.test".to_string());
        cand.no_learn = true;
        let published = vec![cand.clone()];
        let mut buffer = EventBuffer::for_frame(5);
        {
            let mut sink = EventSink::new(&mut buffer);
            crate::candidate_pool::materialization_events(
                5,
                std::slice::from_ref(&cand),
                &view,
                &published,
                &[],
                &[],
                &mut sink,
            );
        }
        let integrity = buffer.finish();
        assert!(integrity.intact(), "{integrity:?}");
        let event = buffer
            .events()
            .iter()
            .find_map(|event| match event {
                ReadEvent::Materialize(event) => Some(event),
                _ => None,
            })
            .expect("materialize event");
        assert_eq!(event.key.frame, 5);
        assert_eq!(event.action, EventAction::Command);
        assert_eq!(event.action_id.as_deref(), Some("command.test"));
        assert_eq!(event.action_detail.kind, EventAction::Command);
        assert_eq!(
            event.action_detail.action_id.as_deref(),
            Some("command.test")
        );
        assert!(event.action_detail.is_command());
        assert!(event.action_detail.no_learn);
        assert_eq!(event.action_detail.learn_policy, LearnPolicy::None);
        assert_eq!(event.path.len(), cand.words.len());
        assert_eq!(event.key.parent_id, event.path.last().unwrap().state_id);
        assert_eq!(event.publish, Some(0));
    }
}
