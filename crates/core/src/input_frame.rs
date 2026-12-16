//! 输入证据视图:原始击键、方案展开、音节图分析与输入意图信号。
//!
//! 蓝图 6.1 的 `InputFrame` 是候选池之前的唯一输入证据入口。同一次按键的音节图
//! 只建一次:英文判断、中文解码和纠错共用同一份 `channel::Lattice`(6.2),
//! 本类型只保留分析结论与位置映射,不在按键之间持有整份音节图。
//!
//! 双拼等方案先展开成规范全拼:中文读法分析用 `query`,英文召回仍用 `raw`
//! (见 6.2 的小鹤 `code → 错的 / code` 用例)。两侧上下文分别保存,右文在
//! Phase 1 还没有采集入口,固定为 `None`。
//!
//! 候选池建立后由 [`InputFrame::observe_pool`] 补齐词典与英文命中类信号;
//! Phase 2 起每次发布前都会调用它,供确定性语言仲裁与诊断共用。

use lueying_ranking::{
    CandidatePool, Language, PoolRevision, ReadingKind, Source, SurroundingContext,
};

use crate::channel::Lattice;

/// 一次按键的输入证据快照。
#[derive(Clone, Debug)]
pub struct InputFrame {
    /// 用户实际敲下的原始输入(小写字母、隔音符与方案符号键)。
    pub raw: String,
    /// 方案展开后的规范全拼;全拼方案与 `raw` 相同。
    pub query: String,
    /// 当前输入方案 id(如 `full`、`xiaohe`)。
    pub scheme_id: String,
    /// 查询串每个字节边界对应的原始击键边界。
    pub raw_at: Vec<usize>,
    /// 规范音节边界,口径与 `channel::canonical_bounds` 相同。
    pub canonical_bounds: Vec<bool>,
    /// 与具体候选无关的输入级信号。
    pub signals: InputSignals,
    /// 光标两侧正文。左文与右文分别保存,右文未知与确认为空严格区分。
    pub context: SurroundingContext,
    /// 本次输入对应的候选池版本。
    pub revision: PoolRevision,
    /// 原始击键边界 → 查询串边界;把候选消费位置映射回规范串。
    raw_to_query: Vec<usize>,
}

/// 与具体候选无关的输入信号。
///
/// 分析阶段能确定的字段在这里直接给出;需要完整候选池的字段(词典命中与英文
/// 命中)由 [`InputFrame::observe_pool`] 写入,默认值表示「尚未观察」。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InputSignals {
    /// 整串能按完整拼音读完。
    pub complete_full_pinyin: bool,
    /// 整串恰好是一个完整音节。
    pub single_full_syllable: bool,
    /// 只用完整音节读完整串的路径数(饱和到 `u16::MAX`)。
    pub full_pinyin_paths: u16,

    /// 存在一条含简拼单元的完整读法。
    pub has_abbreviation_path: bool,
    /// 字面全拼/简拼读法拿到词典命中(不含模糊、手误、补全)。
    pub has_literal_chinese_hit: bool,
    /// 存在有词典依据的整词读法。
    pub has_backed_chinese_word: bool,

    /// 精确中文读法里最高的词典词频。
    pub best_exact_chinese_freq: u64,
    /// 精确中文读法的条数(饱和到 `u16::MAX`)。
    pub exact_chinese_count: u16,

    /// 英文整词精确命中。
    pub has_english_exact: bool,
    /// 英文前缀补全命中。
    pub has_english_prefix: bool,

    /// 当前串命中快捷模块触发。
    pub quick_trigger: bool,
    /// 当前串正在使用辅助码过滤。
    pub auxiliary_active: bool,
    /// 词典资产处于降级状态。核心当前没有降级标志;由资产层在 Phase 3/7 写入。
    pub dictionary_degraded: bool,
}

/// 构建输入证据所需的全部原始参数。
pub(crate) struct FrameInput<'a> {
    pub raw: &'a str,
    pub query: &'a str,
    pub scheme: &'a str,
    pub raw_at: &'a [usize],
    pub raw_to_query: &'a [usize],
    pub context: &'a SurroundingContext,
    pub revision: PoolRevision,
    pub quick_trigger: bool,
}

impl InputFrame {
    /// 从一次音节图分析建立输入证据。音节图由调用方持有并交给解码复用。
    pub(crate) fn analyze(lattice: &Lattice, input: FrameInput<'_>) -> Self {
        let signals = InputSignals {
            complete_full_pinyin: lattice.complete,
            single_full_syllable: lattice.single_syllable,
            full_pinyin_paths: lattice.full_path_count,
            has_abbreviation_path: lattice.has_abbreviation_path(input.query),
            quick_trigger: input.quick_trigger,
            auxiliary_active: input.raw.contains('`') || input.query.contains('`'),
            ..InputSignals::default()
        };
        let canonical_bounds = lattice.literal_bounds.clone();
        Self {
            raw: input.raw.to_string(),
            query: input.query.to_string(),
            scheme_id: input.scheme.to_string(),
            raw_at: input.raw_at.to_vec(),
            canonical_bounds,
            signals,
            context: input.context.clone(),
            revision: input.revision,
            raw_to_query: input.raw_to_query.to_vec(),
        }
    }

    /// 形码等不吃音节的方案的输入帧:没有拼音分析,原始串原样作为查询串。
    pub(crate) fn opaque(
        raw: &str,
        scheme: &str,
        context: &SurroundingContext,
        revision: PoolRevision,
    ) -> Self {
        let mut literal_bounds = vec![false; raw.len() + 1];
        if let Some(last) = literal_bounds.last_mut() {
            *last = true;
        }
        Self {
            raw: raw.to_string(),
            query: raw.to_string(),
            scheme_id: scheme.to_string(),
            raw_at: (0..=raw.len()).collect(),
            canonical_bounds: literal_bounds,
            signals: InputSignals::default(),
            context: context.clone(),
            revision,
            raw_to_query: (0..=raw.len()).collect(),
        }
    }

    /// 原始击键边界 → 查询串边界。
    pub(crate) fn raw_to_query(&self) -> &[usize] {
        &self.raw_to_query
    }

    /// 从当前候选池补齐词典与英文命中信号。
    ///
    /// 只读候选池,不改任何候选。`no_learn`、`trusted`、`personal` 都不参与这里的
    /// 判断;只看召回来源、读法类型与词典证据。
    pub fn observe_pool(&mut self, pool: &CandidatePool) {
        let mut exact_count = 0u16;
        let mut best_exact_freq = 0u64;
        let mut literal_hit = false;
        let mut backed = false;
        let mut english_exact = false;
        let mut english_prefix = false;
        for candidate in pool.iter() {
            if candidate.source.is_english() || candidate.language == Language::English {
                match candidate.reading.kind {
                    ReadingKind::EnglishExact => english_exact = true,
                    ReadingKind::EnglishPrefix => english_prefix = true,
                    _ => {}
                }
                continue;
            }
            if !matches!(
                candidate.source,
                Source::Dictionary
                    | Source::Composition
                    | Source::UserWord
                    | Source::RawMemory
                    | Source::RecentPick
                    | Source::Prediction
            ) {
                continue;
            }
            if candidate.reading.exact && candidate.dictionary.trusted_reading {
                exact_count = exact_count.saturating_add(1);
                best_exact_freq = best_exact_freq.max(candidate.dictionary.freq);
            }
            backed |= candidate.dictionary.lexical_backed;
            literal_hit |= matches!(
                candidate.reading.kind,
                ReadingKind::FullPinyin | ReadingKind::Abbreviation | ReadingKind::MixedPinyin
            ) && candidate.reading.edits == 0
                && !candidate.learning.correction
                && !candidate.learning.completion
                && candidate.dictionary.freq > 0;
        }
        self.signals.exact_chinese_count = exact_count;
        self.signals.best_exact_chinese_freq = best_exact_freq;
        self.signals.has_literal_chinese_hit = literal_hit;
        self.signals.has_backed_chinese_word = backed;
        self.signals.has_english_exact = english_exact;
        self.signals.has_english_prefix = english_prefix;
    }
}
