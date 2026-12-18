//! 旧 `lueying_core::Candidate` 与新 `lueying_ranking` 候选模型的适配。
//!
//! Phase 2 起生产发布直接消费这个池:召回、发布与诊断共用同一份候选证据,
//! 本模块负责把旧候选无损翻译成新模型,再翻译回来。任何字段的语义都只在
//! 一边定义:
//!
//! * 旧 `full` 拆成 [`InputCoverage`] + `legacy_full` 兼容位;
//! * 旧 `trusted` 只进词典证据;
//! * 旧 `personal`/`level`/`relief` 只进个人证据;
//! * 旧 `quick`/`pinned`/`action` 只进发布位置;
//! * 旧 `no_learn` 只进学习行为。
//!
//! 旧候选没有记录的来源区分(邮箱/网址/自定义短语/表情/码表/近期选择)由召回
//! 方在 Phase 2 直接写新字段;本适配层按旧事实能确定的部分标注来源,并保留全部
//! 旧字段以便回放。

use lueying_dict::syllables;
use lueying_ranking::{
    Candidate as RankedCandidate, CandidatePool, Coverage, DictionaryEvidence, Eligibility,
    InputCoverage, Language, LearnPolicy, Learning, LexicalEvidence, LexicalForm, Placement,
    PoolRevision, Protection, Reading, ReadingKind, Source, Split,
};

use crate::channel;
use crate::input_frame::InputFrame;
use crate::query::Candidate;
use crate::trace;

/// 适配旧候选所需的输入位置证据。
///
/// `raw` 是用户击键串(旧 `Candidate.spans` 的坐标系),`query` 是方案展开后的
/// 规范串(读法分析的坐标系)。双拼下两者不同。
#[derive(Clone, Copy)]
pub struct LegacyView<'a> {
    pub revision: PoolRevision,
    pub raw: &'a str,
    pub query: &'a str,
    pub raw_to_query: &'a [usize],
}

impl<'a> LegacyView<'a> {
    /// 从输入证据视图构造适配视图;诊断与池事件复用同一份位置映射。
    pub fn of_frame(frame: &'a InputFrame) -> Self {
        frame.view()
    }
}

impl LegacyView<'_> {
    /// 原始输入有效结束位置(不含末尾隔音符)。
    fn raw_input_end(&self) -> usize {
        self.raw.trim_end_matches('\'').len()
    }

    /// 原始击键边界映射到查询串边界。
    fn query_end(&self, raw_end: usize) -> usize {
        self.raw_to_query
            .get(raw_end)
            .copied()
            .unwrap_or(raw_end)
            .min(self.query.len())
    }
}

impl InputFrame {
    /// 本次输入证据对应的旧候选适配视图。
    pub(crate) fn view(&self) -> LegacyView<'_> {
        LegacyView {
            revision: self.revision,
            raw: &self.raw,
            query: &self.query,
            raw_to_query: self.raw_to_query(),
        }
    }
}

/// 把一批旧候选翻译成候选池。ID 按旧候选顺序分配。
pub fn adapt_pool(cands: &[Candidate], view: &LegacyView<'_>) -> CandidatePool {
    CandidatePool::with_candidates(view.revision, cands.iter().map(|cand| adapt(cand, view)))
}

/// 把一个旧候选翻译成新模型。
pub fn adapt(cand: &Candidate, view: &LegacyView<'_>) -> RankedCandidate {
    let source = source_of(cand);
    let reading = reading_kind_of(cand, view);
    let coverage = coverage_of(cand, view);
    let policy = learn_policy_of(cand);
    let mut ranked = RankedCandidate::new(cand.text.clone(), source);
    ranked.language = language_of(cand, source);
    ranked.coverage = coverage;
    ranked.reading = Reading {
        kind: reading,
        exact: cand.exact,
        edits: u16::try_from(cand.edits).unwrap_or(u16::MAX),
        groups: cand.groups,
        channel_cost: cand.channel,
        weaker: cand.weaker_reading,
    };
    ranked.split = Split {
        words: cand.words.clone(),
        syllables: cand.spans.clone(),
    };
    ranked.lexical = lexical_of(cand, source, reading);
    ranked.language_evidence = cand.language_evidence;
    ranked.merged_paths = cand.merged_paths;
    ranked.dictionary = DictionaryEvidence {
        trusted_reading: cand.trusted,
        freq: cand.freq,
        sentence: cand.sentence,
        lexical_backed: cand.lexical_evidence,
        attested_context: cand.attested_context,
    };
    ranked.personal = cand
        .personal_evidence
        .unwrap_or_else(|| crate::personalization::legacy_evidence(cand));
    ranked.placement = placement_of(cand);
    ranked.protection = Protection {
        suppress_promotion: cand.suppress_promotion,
        needs_clause_prefix: cand.needs_clause_prefix,
    };
    ranked.eligibility = Eligibility {
        can_learn: policy.learns(),
        // 快捷触发项默认保留可信中文首位;只有显式触发(无强中文首位)才越过。
        can_lead: !matches!(ranked.placement, Placement::QuickPriority) || cand.quick_before_head,
        ..Eligibility::default()
    };
    ranked.learning = Learning {
        policy,
        key: cand.learn_key.clone(),
        canonical_text: cand.learn_text.clone(),
        learned: cand.learned,
        correction: cand.correction,
        completion: cand.completion,
    };
    ranked.hint = cand.hint.clone();
    ranked.action = cand.action.clone();
    ranked.evidence_anchor = cand.evidence_anchor;
    ranked.legacy_full = cand.full;
    ranked.legacy_score = cand.score;
    ranked
}

/// 把新模型还原成旧候选。用于行为回放与 Phase 0 对照。
pub fn to_legacy(cand: &RankedCandidate) -> Candidate {
    // 结构化证据能还原出四项拆分;旧适配层保持空拆分,总分仍在 `personal`。
    let personal_split = if cand.personal.structured_assembled {
        crate::personalization::PersonalSplit {
            word: cand.personal.component_gain,
            transition: cand.personal.transition_gain,
            raw: cand.personal.raw_memory_gain,
            recent: cand.personal.recent_pick_gain,
        }
    } else {
        crate::personalization::PersonalSplit::default()
    };
    Candidate {
        text: cand.text.clone(),
        words: cand.split.words.clone(),
        consume: cand.coverage.consumed_units,
        score: cand.legacy_score,
        spans: cand.split.syllables.clone(),
        full: cand.legacy_full,
        trusted: cand.dictionary.trusted_reading,
        exact: cand.reading.exact,
        sentence: cand.dictionary.sentence,
        edits: usize::from(cand.reading.edits),
        freq: cand.dictionary.freq,
        level: cand.personal.whole_level,
        learned: cand.learning.learned,
        groups: cand.reading.groups,
        hint: cand.hint.clone(),
        learn_key: cand.learning.key.clone(),
        correction: cand.learning.correction,
        channel: cand.reading.channel_cost,
        personal: cand.personal.effective_personal_total(),
        language_evidence: cand.language_evidence,
        merged_paths: cand.merged_paths,
        quick: matches!(
            cand.placement,
            Placement::QuickPriority | Placement::CustomPriority
        ),
        rejected: cand.personal.is_rejected(),
        learn_text: cand.learning.canonical_text.clone(),
        no_learn: cand.learning.suppresses_learning(),
        verbatim_english: cand.source.is_english(),
        completion: cand.learning.completion,
        pinned: matches!(cand.placement, Placement::Pinned),
        attested_context: cand.dictionary.attested_context,
        weaker_reading: cand.reading.weaker,
        needs_clause_prefix: cand.protection.needs_clause_prefix,
        suppress_promotion: cand.protection.suppress_promotion,
        relief: cand.personal.fuzzy_relief,
        lexical_evidence: cand.dictionary.lexical_backed,
        evidence_anchor: cand.evidence_anchor,
        action: cand.action.clone(),
        source: Some(cand.source),
        recent_pick: cand.personal.recent_pick,
        quick_before_head: matches!(cand.placement, Placement::QuickPriority)
            && cand.eligibility.can_lead,
        personal_split,
        // 回放时不携带批量装配缓存的副本,下一次适配会按旧事实重新装配。
        personal_evidence: None,
    }
}

/// 旧候选的来源分类。
///
/// 旧候选没有记录来源细分:邮箱/网址、自定义短语、表情、形码、近期选择、原样
/// 输入记忆和真正的混合路径在旧结构里都没有独立标记。适配层按旧事实能确定的
/// 部分标注,其余保留 `Quick`/`Literal`/`UserWord`/`Prediction` 等最接近的
/// 来源;Phase 2 的召回器在生成候选时直接写精确来源。这不影响无损还原:
/// 上屏、学习、保护与模型事实都落在各自的独立字段上。
pub(crate) fn source_of(cand: &Candidate) -> Source {
    if let Some(source) = cand.source {
        return source;
    }
    if cand.action.is_some() {
        Source::Action
    } else if cand.pinned {
        Source::UserWord
    } else if cand.quick {
        Source::Quick
    } else if cand.verbatim_english {
        if cand.learned {
            Source::EnglishMemory
        } else {
            Source::EnglishDictionary
        }
    } else if cand.completion {
        Source::Prediction
    } else if cand.full && cand.words.len() > 1 && !cand.trusted {
        Source::Composition
    } else if cand.learned {
        Source::UserWord
    } else if cand.full {
        Source::Dictionary
    } else if cand.no_learn && cand.words.is_empty() {
        Source::Literal
    } else {
        Source::Dictionary
    }
}

/// 读法类型。旧候选没有直接记录这张表,由学习键与逐音节区间还原。
pub(crate) fn reading_kind_of(cand: &Candidate, view: &LegacyView<'_>) -> ReadingKind {
    let source = source_of(cand);
    if matches!(source, Source::Action) {
        return ReadingKind::None;
    }
    if matches!(
        source,
        Source::Quick | Source::Address | Source::Emoji | Source::CustomPhrase | Source::Literal
    ) {
        return ReadingKind::Literal;
    }
    if source.is_english() {
        let typed = view.raw.replace('\'', "").to_ascii_lowercase();
        let key = cand
            .learn_key
            .as_deref()
            .unwrap_or(&cand.text)
            .replace('\'', "")
            .to_ascii_lowercase();
        return if key == typed {
            ReadingKind::EnglishExact
        } else {
            ReadingKind::EnglishPrefix
        };
    }
    if cand.completion {
        return ReadingKind::SyllableCompletion;
    }
    if cand.correction {
        return ReadingKind::Typo;
    }
    if cand.edits > 0 {
        return ReadingKind::Fuzzy;
    }
    if cand.spans.is_empty() {
        return key_reading_kind(cand.learn_key.as_deref());
    }
    typed_reading_kind(&cand.spans, view)
}

/// 按旧候选吃掉的逐音节原文判断全拼/简拼/混合。
///
/// 候选区间在原始击键上;双拼等方案先用 `raw_to_query` 映射回展开串,再按音节
/// 形态分类。
fn typed_reading_kind(spans: &[(usize, usize)], view: &LegacyView<'_>) -> ReadingKind {
    let mut full = 0usize;
    let mut abbrev = 0usize;
    let mut other = 0usize;
    // 双拼等方案:区间先映射到展开串,再按展开后的音节分类。全拼直接用原文。
    let mapped = !view.raw_to_query.is_empty();
    for &(start, end) in spans {
        let (start, end) = if mapped {
            (
                view.raw_to_query.get(start).copied().unwrap_or(start),
                view.raw_to_query.get(end).copied().unwrap_or(end),
            )
        } else {
            (start, end)
        };
        let text = if mapped { view.query } else { view.raw };
        let Some(typed) = text.get(start..end) else {
            other += 1;
            continue;
        };
        let typed = typed.trim_matches('\'');
        if typed.is_empty() || !typed.bytes().all(|byte| byte.is_ascii_lowercase()) {
            other += 1;
        } else if syllables::is_syllable(syllables::canonical(typed)) {
            full += 1;
        } else if channel::is_initial(typed) {
            abbrev += 1;
        } else {
            other += 1;
        }
    }
    if other == 0 && abbrev == 0 {
        ReadingKind::FullPinyin
    } else if other == 0 && full == 0 {
        ReadingKind::Abbreviation
    } else {
        ReadingKind::MixedPinyin
    }
}

/// 没有逐音节区间时,从学习键猜读法形态。
fn key_reading_kind(key: Option<&str>) -> ReadingKind {
    let Some(key) = key else {
        return ReadingKind::None;
    };
    let parts: Vec<&str> = key.split('\'').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return ReadingKind::None;
    }
    let full = parts
        .iter()
        .filter(|part| syllables::is_syllable(syllables::canonical(part)))
        .count();
    let abbrev = parts
        .iter()
        .filter(|part| channel::is_initial(part))
        .count();
    if full == parts.len() {
        ReadingKind::FullPinyin
    } else if abbrev == parts.len() {
        ReadingKind::Abbreviation
    } else {
        ReadingKind::MixedPinyin
    }
}

/// 输入覆盖。
pub(crate) fn coverage_of(cand: &Candidate, view: &LegacyView<'_>) -> InputCoverage {
    let raw_end = cand.spans.last().map_or(0, |span| span.1);
    let kind = if cand.action.is_some() {
        Coverage::Command
    } else if source_of(cand) == Source::Prediction {
        Coverage::Prediction
    } else if raw_end >= view.raw_input_end() {
        Coverage::Whole
    } else {
        Coverage::Prefix
    };
    InputCoverage {
        kind,
        raw_end,
        query_end: view.query_end(raw_end),
        consumed_units: cand.consume,
        remaining_raw: view.raw.len().saturating_sub(raw_end),
    }
}

/// 发布位置。保护顺序见 [`Placement::priority`]。
pub(crate) fn placement_of(cand: &Candidate) -> Placement {
    if cand.pinned {
        Placement::Pinned
    } else if source_of(cand) == Source::CustomPhrase {
        Placement::CustomPriority
    } else if cand.action.is_some() {
        Placement::ActionSlot
    } else if cand.quick {
        Placement::QuickPriority
    } else {
        Placement::Competitive
    }
}

/// 语言分类。英文模块的候选直接标英文,命令与符号按文本判为中性。
pub(crate) fn language_of(cand: &Candidate, source: Source) -> Language {
    if source.is_english() {
        Language::English
    } else if matches!(source, Source::Action) {
        Language::Neutral
    } else {
        Language::of_text(&cand.text)
    }
}

/// 词法身份。整词与组合路径可以同时成立;显示文本的最优切分决定主身份。
pub(crate) fn lexical_of(
    cand: &Candidate,
    source: Source,
    reading: ReadingKind,
) -> LexicalEvidence {
    let non_lexical = source.is_quick_slot()
        || matches!(
            source,
            Source::Action | Source::Emoji | Source::Literal | Source::Address
        )
        || (source.is_english() && reading == ReadingKind::EnglishPrefix);
    let primary_form = if non_lexical {
        LexicalForm::NonLexical
    } else if cand.learned && cand.words.len() > 1 && !cand.trusted {
        LexicalForm::LearnedPhrase
    } else if cand.words.len() > 1 {
        LexicalForm::Composed {
            word_count: u16::try_from(cand.words.len()).unwrap_or(u16::MAX),
            single_char_count: u16::try_from(
                cand.words
                    .iter()
                    .filter(|word| word.chars().count() == 1)
                    .count(),
            )
            .unwrap_or(u16::MAX),
        }
    } else {
        LexicalForm::WholeLexeme
    };
    LexicalEvidence {
        has_dictionary_whole: cand.trusted && cand.words.len() <= 1,
        has_composition: cand.words.len() > 1,
        primary_form,
    }
}

/// 学习策略。旧 `no_learn` 是唯一的禁止学习标记。
///
/// 真正的中英混合跨度只允许明确确认:
/// 既不能落回普通中文自动学习,也不能靠英文模块的前缀召回反推英文偏好。
pub(crate) fn learn_policy_of(cand: &Candidate) -> LearnPolicy {
    if cand.no_learn {
        LearnPolicy::None
    } else if matches!(source_of(cand), Source::MixedComposition) {
        LearnPolicy::MixedExplicit
    } else if cand.verbatim_english {
        LearnPolicy::EnglishExplicit
    } else {
        LearnPolicy::Chinese
    }
}

/// 稳定的来源标签,供只读事件与报告使用。
fn source_label(source: Source) -> &'static str {
    match source {
        Source::Dictionary => "dictionary",
        Source::Composition => "composition",
        Source::UserWord => "user_word",
        Source::RawMemory => "raw_memory",
        Source::RecentPick => "recent_pick",
        Source::EnglishDictionary => "english_dictionary",
        Source::EnglishMemory => "english_memory",
        Source::MixedComposition => "mixed_composition",
        Source::CustomPhrase => "custom_phrase",
        Source::Quick => "quick",
        Source::Prediction => "prediction",
        Source::Emoji => "emoji",
        Source::Address => "address",
        Source::Action => "action",
        Source::Literal => "literal",
        Source::CodeTable => "code_table",
    }
}

/// 把发布器的隐藏理由映射成事件理由。
fn event_reason(reason: lueying_ranking::trace::LossReason) -> trace::EventReason {
    use lueying_ranking::trace::LossReason;
    match reason {
        LossReason::NoDictionaryHit => trace::EventReason::NegativeLookup,
        LossReason::TraversalBudget => trace::EventReason::EnumerationBudget,
        LossReason::NodeCap => trace::EventReason::NodeCap,
        LossReason::BeamCap => trace::EventReason::BeamCap,
        LossReason::MergedEquivalent => trace::EventReason::MergedEquivalent,
        LossReason::InvalidCoverage => trace::EventReason::Other("invalid_coverage"),
        LossReason::ModelBudget => trace::EventReason::ModelAdmission,
        LossReason::ModelUnknownToken => trace::EventReason::Other("model_unknown_token"),
        LossReason::ModelUnavailable => trace::EventReason::Other("model_unavailable"),
        LossReason::ModelTimeout => trace::EventReason::Other("model_timeout"),
        LossReason::ModelRejected => trace::EventReason::Other("model_rejected"),
        LossReason::LowerUtility => trace::EventReason::LowerUtility,
        LossReason::CompositionBudget => trace::EventReason::CompositionBudget,
        LossReason::FamilyBudget => trace::EventReason::FamilyBudget,
        LossReason::EnglishPrefixBudget => trace::EventReason::EnglishPrefixBudget,
        LossReason::UserRejected => trace::EventReason::Other("user_rejected"),
        LossReason::SupersededRevision => trace::EventReason::Other("superseded_revision"),
        LossReason::MaskedWord => trace::EventReason::Other("masked_word"),
        LossReason::ModuleFiltered => trace::EventReason::ModuleFiltered,
    }
}

/// 只读导出末列 path -> action -> pool -> 家族 -> 发布位置与每次拒因。
///
/// `raw_candidates` 是唯一发布器之前的完整召回池(`PendingRankingFrame::
/// raw_candidates`),`published` 是发布名单,`hidden`/`hidden_reasons` 是发布器
/// 明确隐藏的候选及理由。函数只读这些切片,不排序、不去重、不改任何候选。
/// 只有诊断调用方显式传入 [`trace::EventSink`] 时才会记录。
pub fn materialization_events(
    frame_id: u64,
    raw_candidates: &[Candidate],
    view: &LegacyView<'_>,
    published: &[Candidate],
    hidden: &[Candidate],
    hidden_reasons: &[lueying_ranking::trace::LossReason],
    sink: &mut trace::EventSink<'_>,
) {
    let published_position: std::collections::HashMap<&str, u32> = published
        .iter()
        .enumerate()
        .map(|(index, cand)| (cand.text.as_str(), u32::try_from(index).unwrap_or(u32::MAX)))
        .collect();
    let hidden_reason: std::collections::HashMap<&str, lueying_ranking::trace::LossReason> = hidden
        .iter()
        .zip(hidden_reasons)
        .map(|(cand, reason)| (cand.text.as_str(), *reason))
        .collect();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (order, cand) in raw_candidates.iter().enumerate() {
        seen.insert(cand.text.as_str());
        let source = source_of(cand);
        let raw_end = cand.spans.last().map_or(0, |span| span.1);
        let mut key = trace::EventStateKey::new(frame_id, 0, raw_end, &cand.text);
        key.consume_end = raw_end;
        key.source = match source {
            Source::Dictionary => trace::EventSource::Literal,
            Source::Composition => trace::EventSource::Literal,
            Source::UserWord | Source::RawMemory | Source::RecentPick => trace::EventSource::User,
            Source::Quick | Source::CustomPhrase | Source::Address => trace::EventSource::Quick,
            Source::Action => trace::EventSource::Action,
            Source::EnglishDictionary | Source::EnglishMemory => trace::EventSource::English,
            _ => trace::EventSource::Module,
        };
        key.variant = u16::try_from(order).unwrap_or(u16::MAX);
        key.score_bits = cand.score.to_bits();
        key.order = u32::try_from(order).unwrap_or(u32::MAX);
        let mut path = Vec::with_capacity(cand.spans.len().max(cand.words.len()));
        let mut parent = 0u32;
        let mut previous_end = 0usize;
        for (index, &(start, end)) in cand.spans.iter().enumerate() {
            let word = cand.words.get(index).cloned().unwrap_or_default();
            let mut state = trace::EventStateKey::new(frame_id, start, end, &word);
            state.consume_end = end;
            state.word = u32::try_from(index + 1).unwrap_or(u32::MAX);
            state.parent = parent;
            state.source = key.source;
            state.variant = key.variant;
            state.score_bits = key.score_bits;
            state.order = u32::try_from(index).unwrap_or(u32::MAX);
            parent = state.word;
            previous_end = end;
            path.push(state);
        }
        // `words` and `spans` are not required to have the same length; append
        // words without a span after the last consumed byte so no path state is
        // silently lost.
        for (index, word) in cand.words.iter().enumerate().skip(cand.spans.len()) {
            let mut state = trace::EventStateKey::new(frame_id, previous_end, previous_end, word);
            state.consume_end = previous_end;
            state.word = u32::try_from(index + 1).unwrap_or(u32::MAX);
            state.parent = parent;
            state.source = key.source;
            state.variant = key.variant;
            state.score_bits = key.score_bits;
            state.order = u32::try_from(index).unwrap_or(u32::MAX);
            parent = state.word;
            path.push(state);
        }
        let action_detail = cand.event_action_detail();
        let action = action_detail.kind;
        let action_id = action_detail.action_id.clone();
        let publish = published_position.get(cand.text.as_str()).copied();
        let mut rejects = Vec::new();
        if publish.is_none()
            && let Some(reason) = hidden_reason.get(cand.text.as_str())
        {
            rejects.push((trace::EventStage::Publish, event_reason(*reason)));
        }
        let pool = if cand.merged_paths > 0 {
            trace::EventPool::Merged
        } else {
            trace::EventPool::Accepted
        };
        sink.materialize(trace::MaterializePublishEvent {
            key,
            path,
            text: cand.text.clone(),
            text_chars: cand.event_text_chars(),
            action,
            action_id,
            action_detail,
            pool,
            merged_paths: cand.merged_paths,
            representative: (pool == trace::EventPool::Merged).then(|| cand.text.clone()),
            family: source_label(source).to_string(),
            plan: trace::PlanSlot::default(),
            publish,
            rejects,
            detail: if publish.is_some() {
                "published".to_string()
            } else if hidden_reason.contains_key(cand.text.as_str()) {
                "hidden by the publication budget".to_string()
            } else {
                "in the pre-publication pool but not published; reason not exposed".to_string()
            },
        });
    }
    // Published/hidden candidates outside the frame pool must still appear as
    // dropped events instead of vanishing from the evidence set.
    for (index, cand) in published
        .iter()
        .chain(hidden.iter())
        .enumerate()
        .filter(|(_, cand)| !seen.contains(cand.text.as_str()))
    {
        let source = source_of(cand);
        let raw_end = cand.spans.last().map_or(0, |span| span.1);
        let mut key = trace::EventStateKey::new(frame_id, 0, raw_end, &cand.text);
        key.consume_end = raw_end;
        key.source = trace::EventSource::Unknown;
        key.variant = u16::try_from(index).unwrap_or(u16::MAX);
        key.score_bits = cand.score.to_bits();
        key.order = u32::try_from(index).unwrap_or(u32::MAX);
        let action_detail = cand.event_action_detail();
        let action = action_detail.kind;
        let action_id = action_detail.action_id.clone();
        let publish = published_position.get(cand.text.as_str()).copied();
        let mut rejects = Vec::new();
        if publish.is_none()
            && let Some(reason) = hidden_reason.get(cand.text.as_str())
        {
            rejects.push((trace::EventStage::Publish, event_reason(*reason)));
        }
        sink.materialize(trace::MaterializePublishEvent {
            key,
            path: Vec::new(),
            text: cand.text.clone(),
            text_chars: cand.event_text_chars(),
            action,
            action_id,
            action_detail,
            pool: trace::EventPool::Dropped,
            merged_paths: cand.merged_paths,
            representative: None,
            family: source_label(source).to_string(),
            plan: trace::PlanSlot::default(),
            publish,
            rejects,
            detail: "candidate is outside the pre-publication pool".to_string(),
        });
    }
    let _ = view;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lueying_ranking::LanguageEvidence;

    fn view<'a>(revision: u64, raw: &'a str, query: &'a str) -> LegacyView<'a> {
        LegacyView {
            revision: PoolRevision(revision),
            raw,
            query,
            raw_to_query: &[],
        }
    }

    fn assert_same_f64(left: f64, right: f64, field: &str) {
        assert_eq!(
            left.to_bits(),
            right.to_bits(),
            "{field}: {left:?} != {right:?}"
        );
    }

    fn assert_same_language(left: LanguageEvidence, right: LanguageEvidence) {
        assert_same_f64(left.char_score, right.char_score, "language.char_score");
        assert_same_f64(left.lexical, right.lexical, "language.lexical");
        assert_same_f64(left.word_gain, right.word_gain, "language.word_gain");
        assert_same_f64(left.left_gram, right.left_gram, "language.left_gram");
        assert_same_f64(left.word_pair, right.word_pair, "language.word_pair");
        assert_same_f64(
            left.virtual_delta,
            right.virtual_delta,
            "language.virtual_delta",
        );
        assert_same_f64(left.full_cover, right.full_cover, "language.full_cover");
        assert_same_f64(left.boundary, right.boundary, "language.boundary");
        assert_same_f64(left.right_word, right.right_word, "language.right_word");
        assert_same_f64(left.right_char, right.right_char, "language.right_char");
        assert_same_f64(
            left.end_of_clause,
            right.end_of_clause,
            "language.end_of_clause",
        );
    }

    /// 逐字段比较旧候选;任何一个上屏、学习、保护或模型事实丢失都会失败。
    fn assert_same_candidate(left: &Candidate, right: &Candidate) {
        assert_eq!(left.text, right.text, "text");
        assert_eq!(left.words, right.words, "words");
        assert_eq!(left.consume, right.consume, "consume");
        assert_same_f64(left.score, right.score, "score");
        assert_eq!(left.spans, right.spans, "spans");
        assert_eq!(left.full, right.full, "full");
        assert_eq!(left.trusted, right.trusted, "trusted");
        assert_eq!(left.exact, right.exact, "exact");
        assert_eq!(left.sentence, right.sentence, "sentence");
        assert_eq!(left.edits, right.edits, "edits");
        assert_eq!(left.freq, right.freq, "freq");
        assert_same_f64(left.level, right.level, "level");
        assert_eq!(left.learned, right.learned, "learned");
        assert_eq!(left.groups, right.groups, "groups");
        assert_eq!(left.hint, right.hint, "hint");
        assert_eq!(left.learn_key, right.learn_key, "learn_key");
        assert_eq!(left.correction, right.correction, "correction");
        assert_same_f64(left.channel, right.channel, "channel");
        assert_same_f64(left.personal, right.personal, "personal");
        assert_same_language(left.language_evidence, right.language_evidence);
        assert_eq!(left.merged_paths, right.merged_paths, "merged_paths");
        assert_eq!(left.quick, right.quick, "quick");
        assert_eq!(left.rejected, right.rejected, "rejected");
        assert_eq!(left.learn_text, right.learn_text, "learn_text");
        assert_eq!(left.no_learn, right.no_learn, "no_learn");
        assert_eq!(
            left.verbatim_english, right.verbatim_english,
            "verbatim_english"
        );
        assert_eq!(left.completion, right.completion, "completion");
        assert_eq!(left.pinned, right.pinned, "pinned");
        assert_eq!(
            left.attested_context, right.attested_context,
            "attested_context"
        );
        assert_eq!(left.weaker_reading, right.weaker_reading, "weaker_reading");
        assert_eq!(
            left.needs_clause_prefix, right.needs_clause_prefix,
            "needs_clause_prefix"
        );
        assert_eq!(
            left.suppress_promotion, right.suppress_promotion,
            "suppress_promotion"
        );
        assert_same_f64(left.relief, right.relief, "relief");
        assert_eq!(
            left.lexical_evidence, right.lexical_evidence,
            "lexical_evidence"
        );
        assert_eq!(
            left.evidence_anchor, right.evidence_anchor,
            "evidence_anchor"
        );
        assert_eq!(left.action, right.action, "action");
    }

    fn sample_candidates() -> Vec<Candidate> {
        let mut dictionary = Candidate::whole(5, "今天", -12.5);
        dictionary.words = vec!["今天".to_string()];
        dictionary.consume = 2;
        dictionary.spans = vec![(0, 3), (3, 5)];
        dictionary.trusted = true;
        dictionary.exact = true;
        dictionary.freq = 500_000;
        dictionary.lexical_evidence = true;
        dictionary.evidence_anchor = true;
        dictionary.learn_key = Some("jin'tian".to_string());
        dictionary.language_evidence = LanguageEvidence {
            char_score: -1.5,
            lexical: -2.25,
            word_gain: 0.75,
            left_gram: 0.5,
            word_pair: 0.25,
            virtual_delta: 0.125,
            full_cover: 0.0625,
            boundary: 0.375,
            right_word: 0.25,
            right_char: 0.125,
            end_of_clause: 0.0625,
        };
        dictionary.merged_paths = 3;

        let mut composed = Candidate::whole(5, "今天天气", -20.25);
        composed.words = vec!["今天".to_string(), "天气".to_string()];
        composed.consume = 4;
        composed.spans = vec![(0, 3), (3, 5), (5, 8), (8, 11)];
        composed.sentence = true;
        composed.trusted = true;
        composed.exact = true;
        composed.personal = 0.75;
        composed.level = 0.4;
        composed.learned = true;
        composed.learn_text = Some("今天天气".to_string());
        composed.learn_key = Some("jin'tian'tian'qi".to_string());
        composed.suppress_promotion = true;

        let mut fuzzy = Candidate::whole(2, "吧", 1.25);
        fuzzy.words = vec!["吧".to_string()];
        fuzzy.spans = vec![(0, 2)];
        fuzzy.edits = 1;
        fuzzy.groups = 0b100;
        fuzzy.channel = std::f64::consts::LN_2;
        fuzzy.hint = Some("ba".to_string());
        fuzzy.weaker_reading = true;
        fuzzy.relief = 0.5;
        fuzzy.rejected = true;
        fuzzy.learn_key = Some("ba".to_string());

        let mut prefix = Candidate::whole(11, "今天", -3.5);
        prefix.words = vec!["今天".to_string()];
        prefix.consume = 2;
        prefix.spans = vec![(0, 3), (3, 5)];
        prefix.full = false;
        prefix.trusted = true;
        prefix.exact = true;
        prefix.freq = 500_000;
        prefix.attested_context = true;
        prefix.needs_clause_prefix = true;
        prefix.learn_key = Some("jin'tian".to_string());

        let mut quick = Candidate::quick(2, "12:30", 1.0e9);
        quick.hint = Some("时间".to_string());

        let mut pinned = Candidate::whole(2, "把", 1.0e12);
        pinned.pinned = true;

        let mut action = Candidate::whole(4, "打开设置", 1.0e12);
        action.words.clear();
        action.no_learn = true;
        action.action = Some("open-settings".to_string());
        action.hint = Some("命令".to_string());

        // 手误纠正:纠正标记、误选惩罚、保护位与减价都必须原样还原。
        let mut typo = Candidate::whole(3, "和", -1.0);
        typo.spans = vec![(0, 3)];
        typo.exact = false;
        typo.correction = true;
        typo.hint = Some("纠自 hoa".to_string());
        typo.learn_key = Some("he".to_string());
        typo.relief = 0.25;
        typo.rejected = true;
        typo.needs_clause_prefix = true;
        typo.suppress_promotion = true;
        typo.evidence_anchor = true;

        // 原样输入记忆:只吃掉一部分输入,旧 `full` 仍然为真。
        let mut recent = Candidate::whole(11, "今天天气", -5.0);
        recent.text = "今天天氣".to_string();
        recent.learn_text = Some("今天天气".to_string());
        recent.consume = 4;
        recent.spans = vec![(0, 3), (3, 5), (5, 8), (8, 11)];
        recent.groups = 0;
        recent.freq = 300_000;
        recent.trusted = true;
        recent.learned = true;
        recent.learn_key = Some("jin'tian'tian'qi".to_string());

        let mut english = Candidate::whole(2, "bad", 4.53);
        english.words.clear();
        english.full = false;
        english.verbatim_english = true;
        english.hint = Some("英文".to_string());
        english.learn_key = Some("bad".to_string());

        vec![
            dictionary, composed, fuzzy, prefix, quick, pinned, action, typo, recent, english,
        ]
    }

    #[test]
    fn every_legacy_field_round_trips() {
        let input = view(9, "ba", "ba");
        for original in sample_candidates() {
            let adapted = adapt(&original, &input);
            let restored = to_legacy(&adapted);
            assert_same_candidate(&original, &restored);
        }
    }

    /// T13:解码器拆开的四项与旧总分互斥,来回适配后逐位一致。
    #[test]
    fn structured_personal_evidence_round_trips_without_double_counting() {
        let input = view(4, "ni", "ni");
        let mut original = Candidate::whole(2, "你", 1.0);
        original.learn_key = Some("ni".to_string());
        original.personal = 1.5;
        original.personal_split.word = 0.5;
        original.personal_split.transition = 0.375;
        original.personal_split.raw = 0.625;

        let adapted = adapt(&original, &input);
        assert!(adapted.personal.structured_assembled);
        assert_eq!(adapted.personal.component_gain.to_bits(), 0.5f64.to_bits());
        assert_eq!(
            adapted.personal.transition_gain.to_bits(),
            0.375f64.to_bits()
        );
        assert_eq!(
            adapted.personal.raw_memory_gain.to_bits(),
            0.625f64.to_bits()
        );
        assert_eq!(adapted.personal.recent_pick_gain.to_bits(), 0f64.to_bits());
        assert_eq!(
            adapted.personal.legacy_gain.to_bits(),
            0f64.to_bits(),
            "结构化分量不得再叠 legacy 总分"
        );
        assert_eq!(
            adapted.personal.effective_personal_total().to_bits(),
            original.personal.to_bits()
        );
        assert_same_candidate(&original, &to_legacy(&adapted));
    }

    /// 没有拆分记录的旧候选整体落在 `legacy_gain`,分量全为 0。
    #[test]
    fn unattributed_legacy_total_stays_in_legacy_gain() {
        let input = view(1, "ba", "ba");
        let mut original = Candidate::whole(2, "把", 1.0);
        original.personal = 1.25;
        let adapted = adapt(&original, &input);
        assert!(!adapted.personal.structured_assembled);
        assert_eq!(adapted.personal.legacy_gain.to_bits(), 1.25f64.to_bits());
        for component in [
            adapted.personal.component_gain,
            adapted.personal.transition_gain,
            adapted.personal.raw_memory_gain,
            adapted.personal.recent_pick_gain,
        ] {
            assert_eq!(component.to_bits(), 0f64.to_bits());
        }
        assert_eq!(
            adapted.personal.effective_personal_total().to_bits(),
            1.25f64.to_bits()
        );
    }

    /// 批量装配好的证据优先于适配层现算的拆分。
    #[test]
    fn attached_evidence_is_authoritative() {
        use lueying_ranking::PersonalEvidence;

        let input = view(1, "ni", "ni");
        let mut original = Candidate::whole(2, "你", 1.0);
        original.personal = 3.0;
        original.personal_split.word = 3.0;
        original.personal_evidence = Some(PersonalEvidence {
            component_gain: 2.0,
            whole_uses: 4,
            index_memory_gain: 5.0,
            domain_gain: 1.0,
            structured_assembled: true,
            ..PersonalEvidence::default()
        });

        let adapted = adapt(&original, &input);
        assert_eq!(adapted.personal.component_gain.to_bits(), 2f64.to_bits());
        assert_eq!(adapted.personal.whole_uses, 4);
        assert_eq!(adapted.personal.index_memory_gain.to_bits(), 5f64.to_bits());
        assert_eq!(adapted.personal.legacy_gain.to_bits(), 0f64.to_bits());
        assert_eq!(
            adapted.personal.effective_personal_total().to_bits(),
            2f64.to_bits(),
            "索引影子证据不得进入有效总分"
        );
    }

    #[test]
    fn language_evidence_round_trips_through_the_ranked_record() {
        let mut original = Candidate::whole(4, "计算", -2.0);
        original.language_evidence = LanguageEvidence {
            char_score: -0.75,
            lexical: -1.25,
            word_gain: 0.5,
            left_gram: 0.25,
            word_pair: 0.125,
            virtual_delta: 0.0625,
            full_cover: 0.03125,
            boundary: 0.375,
            right_word: 0.25,
            right_char: 0.125,
            end_of_clause: 0.5,
        };
        original.merged_paths = 2;
        let input = view(4, "jisuan", "ji'suan");
        let adapted = adapt(&original, &input);
        assert_same_language(original.language_evidence, adapted.language_evidence);
        assert_same_candidate(&original, &to_legacy(&adapted));
    }

    #[test]
    fn adapted_pool_keeps_order_and_identity() {
        let input = view(3, "jintiantianqi", "jin'tian'tian'qi");
        let cands = sample_candidates();
        let pool = adapt_pool(&cands, &input);
        assert_eq!(pool.revision(), PoolRevision(3));
        for (index, original) in cands.iter().enumerate() {
            let candidate = pool
                .get(lueying_ranking::CandidateId(index as u32))
                .expect("candidate by id");
            assert_eq!(&candidate.text, &original.text);
            assert_same_candidate(original, &to_legacy(candidate));
        }
        assert_eq!(pool.len(), cands.len());
    }

    #[test]
    fn old_flags_land_on_their_own_new_fields() {
        let input = view(1, "jintian", "jin'tian");
        let cands = sample_candidates();
        let dictionary = adapt(&cands[0], &input);
        assert!(dictionary.dictionary.trusted_reading);
        assert_eq!(dictionary.reading.kind, ReadingKind::FullPinyin);
        assert!(!dictionary.personal.has_whole_confirmation());
        assert!(dictionary.eligibility.neural_score);
        assert_eq!(dictionary.learning.policy, LearnPolicy::Chinese);

        let fuzzy = adapt(&cands[2], &input);
        assert_eq!(fuzzy.reading.kind, ReadingKind::Fuzzy);
        assert_eq!(fuzzy.reading.edits, 1);
        assert_eq!(fuzzy.reading.groups, 0b100);
        assert!(fuzzy.reading.weaker);
        assert!(!fuzzy.dictionary.trusted_reading);

        let prefix = adapt(&cands[3], &input);
        assert_eq!(prefix.coverage.kind, Coverage::Prefix);
        assert!(!prefix.legacy_full, "旧 full=false 必须单独保留");
        assert!(prefix.dictionary.attested_context);

        let quick = adapt(&cands[4], &input);
        assert_eq!(quick.placement, Placement::QuickPriority);
        assert_eq!(quick.reading.kind, ReadingKind::Literal);
        assert_eq!(quick.language, Language::Neutral);

        let pinned = adapt(&cands[5], &input);
        assert_eq!(pinned.placement, Placement::Pinned);
        assert!(pinned.personal.pinned);

        let action = adapt(&cands[6], &input);
        assert_eq!(action.source, Source::Action);
        assert_eq!(action.placement, Placement::ActionSlot);
        assert_eq!(action.coverage.kind, Coverage::Command);
        assert_eq!(action.reading.kind, ReadingKind::None);
        assert_eq!(action.learning.policy, LearnPolicy::None);

        let typo = adapt(&cands[7], &input);
        assert_eq!(typo.reading.kind, ReadingKind::Typo);
        assert!(!typo.reading.exact);
        assert!(typo.protection.suppress_promotion);
        assert!(typo.protection.needs_clause_prefix);
        assert!(typo.personal.is_rejected());
        assert!(typo.personal.fuzzy_relief > 0.0);
        assert!(typo.evidence_anchor);

        let recent = adapt(&cands[8], &input);
        assert_eq!(recent.coverage.kind, Coverage::Whole);
        assert!(
            recent.legacy_full,
            "旧 full 与覆盖语义各自独立,不能互相推导"
        );
        assert_eq!(recent.learning.canonical_text.as_deref(), Some("今天天气"));

        let english = adapt(&cands[9], &input);
        assert_eq!(english.source, Source::EnglishDictionary);
        assert_eq!(english.language, Language::English);
        assert_eq!(english.reading.kind, ReadingKind::EnglishPrefix);
        assert_eq!(english.learning.policy, LearnPolicy::EnglishExplicit);
        assert!(!english.legacy_full);
    }

    #[test]
    fn english_exact_and_prefix_are_distinguished_by_the_typed_key() {
        let mut whole = Candidate::whole(3, "bad", 0.0);
        whole.words.clear();
        whole.full = false;
        whole.verbatim_english = true;
        whole.learn_key = Some("bad".to_string());
        let exact = adapt(&whole, &view(1, "bad", "bad"));
        assert_eq!(exact.reading.kind, ReadingKind::EnglishExact);
        let prefix = adapt(&whole, &view(1, "ba", "ba"));
        assert_eq!(prefix.reading.kind, ReadingKind::EnglishPrefix);
    }

    fn find<'a>(pool: &'a CandidatePool, text: &str) -> &'a RankedCandidate {
        pool.iter()
            .find(|candidate| candidate.text == text)
            .unwrap_or_else(|| panic!("{text} 不在候选池: {:?}", pool.texts().collect::<Vec<_>>()))
    }

    /// 蓝图 5.2 的覆盖 × 读法表:每一行都由真实候选还原。
    #[test]
    fn blueprint_coverage_and_reading_table_holds() {
        let mut ba = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut ba, "ba");
        let pool = ba.candidate_pool();
        let head = ba.candidates()[0].clone();
        let candidate = find(&pool, &head);
        assert_eq!(candidate.coverage.kind, Coverage::Whole, "{head}");
        assert_eq!(candidate.reading.kind, ReadingKind::FullPinyin, "{head}");

        let mut abbrev = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut abbrev, "zmb");
        let pool = abbrev.candidate_pool();
        let candidate = find(&pool, "怎么办");
        assert_eq!(candidate.coverage.kind, Coverage::Whole);
        assert_eq!(candidate.reading.kind, ReadingKind::Abbreviation);

        let mut mixed = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut mixed, "zenmeb");
        let pool = mixed.candidate_pool();
        let candidate = find(&pool, "怎么办");
        assert_eq!(candidate.coverage.kind, Coverage::Whole);
        assert_eq!(candidate.reading.kind, ReadingKind::MixedPinyin);

        let mut prefix = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut prefix, "jintianwomen");
        let pool = prefix.candidate_pool();
        let candidate = find(&pool, "今天");
        assert_eq!(candidate.coverage.kind, Coverage::Prefix);
        assert_eq!(candidate.coverage.raw_end, 7);
        assert_eq!(candidate.reading.kind, ReadingKind::FullPinyin);

        let mut english_prefix = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_in(&mut english_prefix, "I ", "ba");
        let pool = english_prefix.candidate_pool();
        let candidate = find(&pool, "bad");
        assert_eq!(candidate.coverage.kind, Coverage::Whole);
        assert_eq!(candidate.reading.kind, ReadingKind::EnglishPrefix);

        let mut english_exact = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_in(&mut english_exact, "I ", "bad");
        let pool = english_exact.candidate_pool();
        let candidate = find(&pool, "bad");
        assert_eq!(candidate.coverage.kind, Coverage::Whole);
        assert_eq!(candidate.reading.kind, ReadingKind::EnglishExact);

        let mut quick = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut quick, "rq");
        let pool = quick.candidate_pool();
        let candidate = pool
            .iter()
            .find(|candidate| candidate.placement == Placement::QuickPriority)
            .expect("快捷候选");
        assert_eq!(candidate.coverage.kind, Coverage::Whole);
        assert_eq!(candidate.reading.kind, ReadingKind::Literal);
    }

    #[test]
    fn prediction_and_command_coverage_are_not_whole_readings() {
        let input = view(1, "lianxiang", "lian'xiang");
        let mut predicted = Candidate::whole(8, "联想", 0.0);
        predicted.completion = true;
        predicted.learn_key = Some("lian'xiang".to_string());
        let adapted = adapt(&predicted, &input);
        assert_eq!(adapted.source, Source::Prediction);
        assert_eq!(adapted.coverage.kind, Coverage::Prediction);
        assert_eq!(adapted.reading.kind, ReadingKind::SyllableCompletion);
        assert_same_candidate(&predicted, &to_legacy(&adapted));

        let mut command = Candidate::whole(8, "打开设置", 1.0e12);
        command.words.clear();
        command.no_learn = true;
        command.action = Some("open-settings".to_string());
        let adapted = adapt(&command, &input);
        assert_eq!(adapted.coverage.kind, Coverage::Command);
        assert_eq!(adapted.reading.kind, ReadingKind::None);
        assert_eq!(adapted.placement, Placement::ActionSlot);
        assert_same_candidate(&command, &to_legacy(&adapted));
    }

    #[test]
    fn candidate_pool_revision_follows_engine_revision() {
        let mut engine = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut engine, "ba");
        let before = engine.revision();
        assert_eq!(engine.candidate_pool().revision(), PoolRevision(before));
        // 模型重排、删除等路径只换版本、不重建输入证据;池版本必须跟着走。
        engine.bump_revision();
        assert_ne!(engine.revision(), before);
        assert_eq!(
            engine.candidate_pool().revision(),
            PoolRevision(engine.revision())
        );
    }

    #[test]
    fn input_frame_disappears_with_the_composition() {
        let mut engine = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut engine, "ba");
        assert!(engine.input_frame().is_some());
        // 候选池是完整召回集合;发布名单是它的可见投影,不能反过来截断池。
        assert!(engine.candidate_pool().len() >= engine.candidates().len());
        let _ = engine.process(crate::Key::Space);
        assert!(engine.composition().is_none());
        assert!(engine.input_frame().is_none());
        assert!(engine.candidate_pool().is_empty());
    }

    /// 引擎真实候选逐字段回放:新结构必须完整表达旧候选,且顺序/分数不变。
    #[test]
    fn engine_candidates_round_trip_through_the_new_model() {
        let cases = [
            ("", "ba"),
            ("", "zmb"),
            ("", "zenmeb"),
            ("", "zenmeban"),
            ("", "haoyangmaozhendehaoshuang"),
            ("", "wojintiantianqihenbucuo"),
            ("", "rq"),
            ("", "sj"),
            ("", "vjt"),
            ("I ", "ba"),
            ("I ", "went"),
            ("我使用 GitHub ", "went"),
            ("我们走", "ba"),
        ];
        for (context, raw) in cases {
            let mut engine = crate::phase0_tests::common::engine();
            crate::phase0_tests::common::type_in(&mut engine, context, raw);
            let frame = engine.input_frame().expect("input frame");
            assert_eq!(frame.raw, raw, "{raw}");
            let pool = engine.candidate_pool();
            let cands = engine.candidates_detailed();
            assert_eq!(pool.revision(), PoolRevision(engine.revision()), "{raw}");
            assert!(pool.len() >= cands.len(), "{raw}");
            // 发布名单是池的前缀;发布器隐藏的组合整句接在后面。
            assert_eq!(
                pool.iter()
                    .take(cands.len())
                    .map(|cand| cand.text.as_str())
                    .collect::<Vec<_>>(),
                cands
                    .iter()
                    .map(|cand| cand.text.as_str())
                    .collect::<Vec<_>>(),
                "{raw}"
            );
            assert_eq!(
                pool.len(),
                cands.len() + engine.hidden_candidates().len(),
                "{raw}"
            );
            for (index, original) in cands.iter().enumerate() {
                let id = lueying_ranking::CandidateId(u32::try_from(index).unwrap());
                let candidate = pool.get(id).expect("candidate in pool");
                assert_eq!(candidate.id, id, "{raw}");
                assert_eq!(candidate.text, original.text, "{raw}");
                assert_same_candidate(original, &to_legacy(candidate));
            }
        }
    }

    #[test]
    fn input_frame_reports_analysis_and_pool_signals() {
        let mut full = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut full, "ba");
        let frame = full.input_frame().expect("frame");
        assert_eq!(frame.raw, "ba");
        assert_eq!(frame.query, "ba");
        assert_eq!(frame.scheme_id, "full");
        assert!(frame.signals.complete_full_pinyin);
        assert!(frame.signals.single_full_syllable);
        assert_eq!(frame.signals.full_pinyin_paths, 1);
        assert!(!frame.signals.auxiliary_active);
        assert!(!frame.signals.dictionary_degraded);
        // 候选池建立后补齐的词典信号。
        assert!(frame.signals.has_literal_chinese_hit);
        assert!(frame.signals.has_backed_chinese_word);
        assert!(frame.signals.exact_chinese_count > 0);
        assert!(frame.signals.best_exact_chinese_freq > 0);
        // 没有宿主右侧读数时右文保持 Unknown,不能伪造成已确认为空。
        assert!(!frame.context.has_right());

        let mut abbrev = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_into(&mut abbrev, "zmb");
        let frame = abbrev.input_frame().expect("frame");
        assert!(!frame.signals.complete_full_pinyin);
        assert!(frame.signals.has_abbreviation_path);
        assert!(frame.signals.has_literal_chinese_hit);
    }

    #[test]
    fn input_frame_keeps_english_prefix_signals_separate_from_chinese() {
        let mut engine = crate::phase0_tests::common::engine();
        crate::phase0_tests::common::type_in(&mut engine, "I ", "ba");
        let frame = engine.input_frame().expect("frame");
        assert!(
            frame.signals.has_english_prefix || frame.signals.has_english_exact,
            "english candidates were not observed: {frame:?}"
        );
        assert!(frame.signals.has_literal_chinese_hit);
        let pool = engine.candidate_pool();
        let english = pool
            .iter()
            .find(|cand| cand.source.is_english())
            .expect("english candidate");
        assert_eq!(english.language, Language::English);
        assert!(matches!(
            english.reading.kind,
            ReadingKind::EnglishPrefix | ReadingKind::EnglishExact
        ));
        assert_eq!(english.learning.policy, LearnPolicy::EnglishExplicit);
    }

    #[test]
    fn input_frame_analyzes_the_expanded_query_for_shuangpin() {
        let mut engine = crate::phase0_tests::common::engine();
        engine.set_scheme(crate::schemes::scheme(
            crate::schemes::SchemeId::Xiaohe,
            false,
        ));
        crate::phase0_tests::common::type_into(&mut engine, "code");
        let frame = engine.input_frame().expect("frame");
        assert_eq!(frame.raw, "code");
        assert_eq!(frame.query, "cuo'de");
        assert_eq!(frame.scheme_id, "xiaohe");
        assert!(frame.signals.complete_full_pinyin);
        assert_eq!(frame.raw_at.len(), frame.query.len() + 1);
        let texts = engine.candidates();
        assert!(texts.iter().any(|text| text == "错的"), "{texts:?}");
        let pool = engine.candidate_pool();
        for candidate in pool.iter() {
            let cut = candidate.coverage.raw_end;
            assert_same_candidate(
                engine
                    .candidates_detailed()
                    .iter()
                    .chain(engine.hidden_candidates())
                    .find(|legacy| {
                        legacy.text == candidate.text
                            && legacy.spans.last().map_or(0, |span| span.1) == cut
                    })
                    .expect("legacy candidate"),
                &to_legacy(candidate),
            );
        }
    }

    #[test]
    fn shuangpin_query_maps_back_to_keystrokes() {
        // 小鹤 `code` 展开成 `cuo'de`:候选区间在击键串上,读法分析在展开串上。
        let input = LegacyView {
            revision: PoolRevision(2),
            raw: "code",
            query: "cuo'de",
            raw_to_query: &[0, 1, 3, 4, 6],
        };
        let mut cand = Candidate::whole(4, "错的", 0.0);
        cand.spans = vec![(0, 2), (2, 4)];
        cand.trusted = true;
        cand.exact = true;
        cand.learn_key = Some("cuo'de".to_string());
        let adapted = adapt(&cand, &input);
        assert_eq!(adapted.coverage.kind, Coverage::Whole);
        assert_eq!(adapted.coverage.raw_end, 4);
        assert_eq!(adapted.coverage.query_end, 6);
        assert_eq!(adapted.reading.kind, ReadingKind::FullPinyin);
        assert_same_candidate(&cand, &to_legacy(&adapted));
    }
}
